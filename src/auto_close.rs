use std::{collections::{HashMap, HashSet}, ffi::{CStr, OsStr}, fs::{File, OpenOptions, create_dir_all}, os::unix::{ffi::OsStrExt, process::CommandExt}, path::{Path, PathBuf}, process::{Command, Stdio}, time::{Duration, SystemTime}};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use workfree_rust::{ReadErr, Worktree, WorktreeErr, known_repositories, make_dirs_owner_writable, newest_change, remember_repository, reset_index_after_checkpoint};

use crate::{describe_close, record_close, support_file};

const CHECK_INTERVAL_SECONDS: u64 = 60 * 60;
const DEFAULT_LIMIT: Duration = Duration::from_secs(3 * 24 * 60 * 60);
const OFF_VARIABLE: &str = "WF_NO_AUTO_CLOSE";
const OPENED_FILE: &str = "wf-opened";
const TRASH_FOLDER: &str = ".git/wf-trash";
const CLOSE_FILE: &str = "close.json";
const CLOSE_TEMP_FILE: &str = "close.json.tmp";
const DELETE_FOLDER: &str = ".delete";
const LOCKED_FILE: &str = "locked";
const LOCK_REASON: &str = "wf auto-close in progress";
const MODULES_FOLDER: &str = "modules";
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
const FWRITE: u32 = 2;
const VDIR: libc::c_int = 2;

#[derive(Error, Debug)]
enum AutoCloseErr {
    #[error("could not write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not encode the auto-close state: {0}")]
    Encode(#[from] serde_json::Error),

    #[error(transparent)]
    Read(#[from] ReadErr),

    #[error("could not find the git folder of {}", .0.display())]
    NoGitFolder(PathBuf),

    #[error("wf.autoClose is {0:?}; use false or a duration such as 3d or 12h")]
    InvalidSetting(String),

    #[error("not a worktree of this repository")]
    NotOwned,

    #[error("it has submodules; close it with wf close")]
    HasSubmodules,

    #[error("{} has uncommitted changes; auto-close never commits them. Commit them, or close it with wf close", crate::format_path(.0))]
    UncommittedWork(PathBuf),

    #[error("could not lock it: {0}")]
    LockFailed(WorktreeErr),

    #[error("could not move it aside: {0}")]
    MoveFailed(std::io::Error),

    #[error("{0}")]
    Refused(String),

    #[error("used during the close")]
    UsedDuringClose,

    #[error("a check stopped during the close{}{}", checkpoint.as_ref().map_or(String::new(), |sha| format!("; checkpoint {sha} kept")), if *is_unlinked { "; it is no longer a git worktree" } else { "" })]
    StoppedDuringClose { checkpoint: Option<String>, is_unlinked: bool },

    #[error("{reason}; it stays at {}", path.display())]
    KeptInTrash { reason: Box<AutoCloseErr>, path: PathBuf },
}

#[derive(Serialize, Deserialize)]
struct CloseRecord {
    original: PathBuf,
    admin: PathBuf,
    head: Option<String>,
}

#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    repos: HashMap<PathBuf, RepoState>,
}

#[derive(Serialize, Deserialize, Default)]
struct RepoState {
    checked_at: u64,
    #[serde(default)]
    skipped: HashMap<PathBuf, u64>,
    #[serde(default)]
    pending: Vec<String>,
    #[serde(default)]
    deleting: Vec<PathBuf>,
}

impl State {
    fn load(file: &Path) -> State {
        std::fs::read(file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    fn save(&self, file: &Path) -> Result<(), AutoCloseErr> {
        let write_failed = |source: std::io::Error| AutoCloseErr::Write { path: file.to_path_buf(), source };
        let temp = file.with_extension(format!("{}.tmp", std::process::id()));
        if let Some(folder) = file.parent() {
            create_dir_all(folder).map_err(write_failed)?;
        }
        std::fs::write(&temp, serde_json::to_vec(self)?).map_err(write_failed)?;
        std::fs::rename(&temp, file).map_err(write_failed)
    }

    fn add_pending(&mut self, file: &Path, repo: &Path, line: String) {
        self.repos.entry(repo.to_path_buf()).or_default().pending.push(line);
        let _ = self.save(file);
    }
}

impl CloseRecord {
    fn load(entry: &Path) -> Option<CloseRecord> {
        serde_json::from_slice(&std::fs::read(entry.join(CLOSE_FILE)).ok()?).ok()
    }

    fn save(&self, entry: &Path) -> Result<(), AutoCloseErr> {
        let file = entry.join(CLOSE_FILE);
        let temp = entry.join(CLOSE_TEMP_FILE);
        std::fs::write(&temp, serde_json::to_vec(self)?).and_then(|()| std::fs::rename(&temp, &file)).map_err(|source| AutoCloseErr::Write { path: file, source })
    }

    fn moved(&self, entry: &Path) -> Option<PathBuf> {
        Some(entry.join(self.original.file_name()?))
    }

    fn is_admin_of_original(&self) -> bool {
        std::fs::read_to_string(self.admin.join("gitdir")).is_ok_and(|gitdir| Path::new(gitdir.trim_end()) == self.original.join(".git"))
    }

    fn restore(&self, entry: &Path, moved: &Path) -> (Option<String>, Option<PathBuf>) {
        let is_linked = std::fs::read_to_string(moved.join(".git")).is_ok_and(|link| link.strip_prefix("gitdir: ").is_some_and(|admin| Path::new(admin.trim_end()) == self.admin));
        let checkpoint = if is_linked && self.is_admin_of_original() { reset_index_after_checkpoint(moved, self.head.as_deref()) } else { None };
        if std::fs::symlink_metadata(&self.original).is_ok() || std::fs::rename(moved, &self.original).is_err() {
            return (checkpoint, Some(moved.to_path_buf()))
        }
        remove_wf_lock(&self.admin);
        let _ = std::fs::remove_dir_all(entry);
        (checkpoint, None)
    }

    fn restore_or_keep(&self, entry: &Path, moved: &Path, reason: AutoCloseErr) -> AutoCloseErr {
        match self.restore(entry, moved) {
            (_, Some(path)) => AutoCloseErr::KeptInTrash { reason: Box::new(reason), path },
            (_, None) => reason,
        }
    }
}

fn remove_wf_lock(admin: &Path) {
    let locked = admin.join(LOCKED_FILE);
    if std::fs::read_to_string(&locked).is_ok_and(|reason| reason.strip_suffix('\n') == Some(LOCK_REASON)) {
        let _ = std::fs::remove_file(&locked);
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs())
}

fn lock() -> Option<File> {
    let path = support_file("auto-close.lock")?;
    create_dir_all(path.parent()?).ok()?;
    let file = OpenOptions::new().create(true).write(true).truncate(false).open(path).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn main_checkout_of(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.ancestors().map(|folder| folder.join(".git")).find(|path| path.symlink_metadata().is_ok())?;
    let common = if dot_git.is_dir() { dot_git } else {
        let link = std::fs::read_to_string(&dot_git).ok()?;
        let git_folder = dot_git.parent()?.join(link.strip_prefix("gitdir: ")?.trim_end());
        match std::fs::read_to_string(git_folder.join("commondir")) {
            Ok(common) => git_folder.join(common.trim_end()),
            Err(_) => git_folder,
        }
    };
    let common = common.canonicalize().ok()?;
    if common.file_name()? != ".git" { return None }
    common.parent().map(Path::to_path_buf)
}

pub fn repos_due_for_check() -> Vec<PathBuf> {
    if std::env::var_os("GIT_DIR").is_some() { return Vec::new() }
    let current = std::env::current_dir().ok().and_then(|dir| main_checkout_of(&dir));
    let repositories = support_file("repositories");
    if let (Some(repo), Some(repositories)) = (&current, &repositories) {
        let _ = remember_repository(repositories, repo);
    }
    if std::env::var_os(OFF_VARIABLE).is_some() { return Vec::new() }
    let Some(file) = support_file("auto-close.json") else { return Vec::new() };
    let state = State::load(&file);
    if state.repos.values().any(|repo_state| !repo_state.pending.is_empty()) {
        print_pending(current.as_deref(), &file);
    }
    let known = repositories.map(|file| known_repositories(&file)).unwrap_or_default();
    let mut repos: Vec<PathBuf> = current.iter().cloned()
        .chain(known.iter().filter(|repo| repo.join(".git").is_dir()).filter_map(|repo| main_checkout_of(repo)))
        .collect();
    let mut seen = HashSet::new();
    repos.retain(|repo| seen.insert(repo.clone()));
    repos.retain(|repo| {
        let is_current_trash_used = current.as_ref() == Some(repo) && std::fs::read_dir(repo.join(TRASH_FOLDER)).is_ok_and(|mut entries| entries.next().is_some());
        is_current_trash_used || state.repos.get(repo).is_none_or(|repo_state| now().saturating_sub(repo_state.checked_at) >= CHECK_INTERVAL_SECONDS)
    });
    repos
}

fn print_pending(current: Option<&Path>, file: &Path) {
    let Some(_lock) = lock() else { return };
    let mut state = State::load(file);
    let mut pending: Vec<(PathBuf, Vec<String>)> = state.repos.iter_mut()
        .filter(|(_, repo_state)| !repo_state.pending.is_empty())
        .map(|(repo, repo_state)| (repo.clone(), std::mem::take(&mut repo_state.pending)))
        .collect();
    if state.save(file).is_err() { return }
    pending.sort_by(|(a, _), (b, _)| (Some(a.as_path()) != current, a).cmp(&(Some(b.as_path()) != current, b)));
    for (repo, lines) in pending {
        let prefix = match repo.file_name() {
            Some(name) if Some(repo.as_path()) != current => format!("[{}] ", name.to_string_lossy()),
            _ => String::new(),
        };
        for line in lines {
            eprintln!("wf: {prefix}{line}");
        }
    }
}

pub fn mark_active(worktree: &Path) {
    let Some(git_folder) = git_folder(worktree) else { return };
    if let Ok(folder) = File::open(&git_folder) {
        let _ = folder.set_modified(SystemTime::now());
    }
    if let Ok(opened) = OpenOptions::new().create(true).append(true).open(git_folder.join(OPENED_FILE)) {
        let _ = opened.set_modified(SystemTime::now());
    }
}

pub fn start_helper(repos: &[PathBuf]) {
    let (Ok(exe), Some(first)) = (std::env::current_exe(), repos.first()) else { return };
    let mut helper = Command::new(exe);
    helper.arg("auto-close").args(repos).current_dir(first).env(OFF_VARIABLE, "1").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: the closure runs in the forked child before exec and only calls setsid, which is async-signal-safe.
    unsafe {
        helper.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let _ = helper.spawn();
}

pub fn run_helper(repos: &[PathBuf]) {
    let (Some(_lock), Some(file)) = (lock(), support_file("auto-close.json")) else { return };
    for repo in repos {
        check_repo(repo, &file);
    }
}

fn check_repo(repo: &Path, file: &Path) {
    let mut state = State::load(file);
    let now = now();
    let Ok(wts) = Worktree::list(Some(repo)) else { return };
    recover(repo, &wts, &mut state, file, now);
    let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
    if now.saturating_sub(repo_state.checked_at) < CHECK_INTERVAL_SECONDS { return }
    repo_state.checked_at = now;
    if state.save(file).is_err() { return }
    close_idle(repo, &mut state, file, now);
    let _ = state.save(file);
}

fn limit(repo: &Path) -> Result<Option<Duration>, AutoCloseErr> {
    let Ok(out) = Command::new("git").current_dir(repo).env_remove("GIT_CONFIG").args(["config", "--get", "wf.autoClose"]).output() else { return Ok(None) };
    if !out.status.success() { return Ok(None) }
    let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    match value.to_ascii_lowercase().as_str() {
        "false" | "no" | "off" | "0" => Ok(None),
        "true" | "yes" | "on" | "1" => Ok(Some(DEFAULT_LIMIT)),
        _ => match humantime::parse_duration(&value) {
            Ok(limit) if !limit.is_zero() => Ok(Some(limit)),
            _ => Err(AutoCloseErr::InvalidSetting(value)),
        },
    }
}

fn finish_deletion(entry: &Path, record: Option<&CloseRecord>, repo: &Path, state: &mut State, file: &Path) -> std::io::Result<()> {
    if let Some(record) = record
        && record.admin.parent() == Some(repo.join(".git/worktrees").as_path())
        && record.is_admin_of_original()
        && std::fs::symlink_metadata(&record.original).is_err()
    {
        let _ = std::fs::remove_dir_all(&record.admin);
    }
    make_dirs_owner_writable(entry);
    std::fs::remove_dir_all(entry)?;
    state.repos.entry(repo.to_path_buf()).or_default().deleting.retain(|deleting| deleting != entry);
    let _ = state.save(file);
    Ok(())
}

fn recover(repo: &Path, wts: &[Worktree], state: &mut State, file: &Path, now: u64) {
    recover_trash(repo, wts, state, file, now);
    remove_stale_locks(repo, wts);
}

fn remove_stale_locks(repo: &Path, wts: &[Worktree]) {
    let closing: Vec<PathBuf> = std::fs::read_dir(repo.join(TRASH_FOLDER)).into_iter().flatten()
        .filter_map(|entry| CloseRecord::load(&entry.ok()?.path()))
        .map(|record| record.admin)
        .collect();
    for admin in wts.iter().filter_map(|wt| wt.admin_folder(repo)) {
        if !closing.contains(&admin) {
            remove_wf_lock(&admin);
        }
    }
}

fn recover_trash(repo: &Path, wts: &[Worktree], state: &mut State, file: &Path, now: u64) {
    let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
    let deleting_count = repo_state.deleting.len();
    repo_state.deleting.retain(|entry| std::fs::symlink_metadata(entry).is_ok());
    if repo_state.deleting.len() != deleting_count {
        let _ = state.save(file);
    }
    let Ok(entries) = std::fs::read_dir(repo.join(TRASH_FOLDER)) else { return };
    for entry in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        let record = CloseRecord::load(&entry);
        let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
        if repo_state.deleting.contains(&entry) || std::fs::symlink_metadata(entry.join(DELETE_FOLDER)).is_ok() {
            let _ = finish_deletion(&entry, record.as_ref(), repo, state, file);
            continue
        }
        if repo_state.skipped.contains_key(&entry) || record.as_ref().is_some_and(|record| repo_state.skipped.contains_key(&record.original)) { continue }
        let moved = record.as_ref().and_then(|record| record.moved(&entry)).filter(|moved| std::fs::symlink_metadata(moved).is_ok());
        let (name, reason) = match (record, moved) {
            (Some(record), Some(moved)) => {
                let is_unlinked = !record.is_admin_of_original();
                let (checkpoint, kept_at) = record.restore(&entry, &moved);
                let name = wts.iter().find(|wt| wt.path == record.original).map_or_else(|| record.original.file_name().unwrap_or_default().to_string_lossy().into_owned(), Worktree::name);
                let reason = AutoCloseErr::StoppedDuringClose { checkpoint, is_unlinked };
                let reason = match kept_at {
                    Some(path) => AutoCloseErr::KeptInTrash { reason: Box::new(reason), path },
                    None => reason,
                };
                repo_state.skipped.insert(record.original, now);
                (name, reason)
            }
            (record, _) if std::fs::read_dir(&entry).is_ok_and(|mut files| files.all(|file| file.is_ok_and(|file| file.file_name() == CLOSE_FILE || file.file_name() == CLOSE_TEMP_FILE))) => {
                if let Some(record) = record && std::fs::symlink_metadata(&record.original).is_ok() && record.is_admin_of_original() {
                    remove_wf_lock(&record.admin);
                }
                let _ = std::fs::remove_dir_all(&entry);
                continue
            }
            _ => {
                repo_state.skipped.insert(entry.clone(), now);
                let name = entry.file_name().unwrap_or_default().to_string_lossy().into_owned();
                (name, AutoCloseErr::KeptInTrash { reason: Box::new(AutoCloseErr::StoppedDuringClose { checkpoint: None, is_unlinked: false }), path: entry })
            }
        };
        state.add_pending(file, repo, format!("auto-close skipped {name}: {reason}"));
    }
}

fn close_idle(repo: &Path, state: &mut State, file: &Path, now: u64) {
    let Ok(wts) = Worktree::list(Some(repo)) else { return };
    let Some(main) = wts.iter().find(|wt| wt.is_main()) else { return };
    let Some(folder) = main.worktrees_folder().and_then(|folder| folder.canonicalize().ok()) else { return };
    let limit = match limit(repo) {
        Ok(Some(limit)) => limit.as_secs().max(1),
        Ok(None) => return,
        Err(e) => return state.add_pending(file, repo, format!("auto-close is off: {e}")),
    };
    let Some(busy) = process_paths() else { return };
    let cutoff = i64::try_from(now.saturating_sub(limit)).unwrap_or(i64::MAX);
    state.repos.entry(repo.to_path_buf()).or_default().skipped.retain(|path, skipped_at| path.exists() && now.saturating_sub(*skipped_at) < limit);
    for wt in &wts {
        if wt.is_main() || wt.is_locked() || state.repos.get(repo).is_some_and(|repo_state| repo_state.skipped.contains_key(&wt.path)) { continue }
        let Ok(path) = wt.path.canonicalize() else { continue };
        if path.parent() != Some(folder.as_path()) || busy.iter().any(|busy| busy.starts_with(&path)) { continue }
        let walk_started = i64::try_from(self::now()).unwrap_or(i64::MAX);
        let refused = match idle_seconds(&path, now, cutoff) {
            Ok(idle) if idle < limit => continue,
            Ok(idle) => match wts.iter().find(|other| other.path != wt.path && other.path.starts_with(&wt.path)) {
                Some(inner) => WorktreeErr::ContainsWorktree { path: wt.path.clone(), inner: inner.path.clone() }.to_string(),
                None => match close_one(wt, &wts, repo, idle, walk_started, state, file) {
                    Ok(()) => continue,
                    Err(e) => e.to_string(),
                },
            },
            Err(e) => e.to_string(),
        };
        state.repos.entry(repo.to_path_buf()).or_default().skipped.insert(wt.path.clone(), now);
        state.add_pending(file, repo, format!("auto-close skipped {}: {refused}", wt.name()));
    }
}

fn close_one(wt: &Worktree, wts: &[Worktree], repo: &Path, idle: u64, walk_started: i64, state: &mut State, file: &Path) -> Result<(), AutoCloseErr> {
    let admin = wt.admin_folder(repo).ok_or(AutoCloseErr::NotOwned)?;
    let (Some(admin_name), Some(name)) = (admin.file_name(), wt.path.file_name()) else { return Err(AutoCloseErr::NotOwned) };
    if admin.join(MODULES_FOLDER).is_dir() { return Err(AutoCloseErr::HasSubmodules) }
    match wt.first_with_uncommitted_work() {
        Ok(None) => {},
        Ok(Some(path)) => return Err(AutoCloseErr::UncommittedWork(path)),
        Err(e) => return Err(AutoCloseErr::Refused(e.to_string())),
    }
    let record = CloseRecord { original: wt.path.clone(), admin: admin.clone(), head: wt.head_commit() };
    let trash = repo.join(TRASH_FOLDER);
    let mut entry_name = admin_name.to_os_string();
    entry_name.push(format!("-{}-{}", std::process::id(), now()));
    let entry = trash.join(entry_name);
    create_dir_all(&trash).and_then(|()| std::fs::create_dir(&entry)).map_err(|source| AutoCloseErr::Write { path: entry.clone(), source })?;
    if let Err(e) = record.save(&entry) {
        let _ = std::fs::remove_dir_all(&entry);
        return Err(e)
    }
    if let Err(e) = wt.lock(repo, LOCK_REASON) {
        let _ = std::fs::remove_dir_all(&entry);
        return Err(AutoCloseErr::LockFailed(e))
    }
    let moved = entry.join(name);
    if let Err(source) = std::fs::rename(&wt.path, &moved) {
        remove_wf_lock(&record.admin);
        let _ = std::fs::remove_dir_all(&entry);
        return Err(AutoCloseErr::MoveFailed(source))
    }
    let roots: Option<Vec<PathBuf>> = std::fs::read_dir(&admin).ok().map(|entries| std::iter::once(moved.clone())
        .chain(entries.filter_map(Result::ok).map(|entry| entry.path()).filter(|path| path.file_name() != Some(OsStr::new(LOCKED_FILE))))
        .collect());
    let is_used = process_paths().is_none_or(|paths| paths.iter().any(|path| path.starts_with(&moved)))
        || !roots.is_some_and(|roots| newest_change(&roots, walk_started, true).is_ok_and(|newest| newest < walk_started));
    if is_used {
        return match record.restore_or_keep(&entry, &moved, AutoCloseErr::UsedDuringClose) {
            AutoCloseErr::UsedDuringClose => Ok(()),
            kept => Err(kept),
        }
    }
    let moved_wt = wt.moved_to(moved.clone());
    let prepared = match moved_wt.prepare_close(wts, false) {
        Ok(prepared) => prepared,
        Err(e) => {
            let reason = AutoCloseErr::Refused(e.to_string().replace(&*moved.to_string_lossy(), &wt.path.to_string_lossy()));
            return Err(record.restore_or_keep(&entry, &moved, reason))
        }
    };
    let closed = prepared.into_closed(moved_wt.storage_used(&[]).ok(), None);
    let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
    repo_state.pending.push(format!("auto-closed {} · idle {}", describe_close(&wt.name(), &closed), format_idle(idle)));
    repo_state.deleting.push(entry.clone());
    if let Err(e) = state.save(file) {
        let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
        repo_state.pending.pop();
        repo_state.deleting.pop();
        return Err(record.restore_or_keep(&entry, &moved, e))
    }
    if let Err(e) = record_close(repo.to_path_buf(), wt.path.clone(), wt.branch.clone(), &closed, false) {
        state.add_pending(file, repo, format!("warning: {e}"));
    }
    let _ = std::fs::rename(&moved, entry.join(DELETE_FOLDER));
    if let Err(e) = finish_deletion(&entry, Some(&record), repo, state, file) {
        state.add_pending(file, repo, format!("warning: could not delete {}: {e}", entry.display()));
    }
    Ok(())
}

fn idle_seconds(worktree: &Path, now: u64, cutoff: i64) -> Result<u64, AutoCloseErr> {
    let git_folder = git_folder(worktree).ok_or_else(|| AutoCloseErr::NoGitFolder(worktree.to_path_buf()))?;
    let newest = newest_change(&[worktree.to_path_buf(), git_folder], cutoff, false)?;
    Ok(u64::try_from(newest).map_or(now, |newest| now.saturating_sub(newest)))
}

fn git_folder(worktree: &Path) -> Option<PathBuf> {
    let out = Command::new("git").current_dir(worktree).env_remove("GIT_CONFIG").args(["rev-parse", "--absolute-git-dir"]).output().ok()?;
    out.status.success().then(|| PathBuf::from(OsStr::from_bytes(out.stdout.trim_ascii_end())))
}

fn process_paths() -> Option<Vec<PathBuf>> {
    // SAFETY: a null buffer with size 0 only asks for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let capacity = usize::try_from(count).ok()? + 64;
    let mut pids: Vec<libc::pid_t> = vec![0; capacity];
    let size = libc::c_int::try_from(capacity * size_of::<libc::pid_t>()).ok()?;
    // SAFETY: pids owns size bytes of writable pid_t storage.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(listed).ok()?);
    let own = libc::pid_t::try_from(std::process::id()).ok()?;
    Some(pids.into_iter().filter(|&pid| pid > 0 && pid != own).flat_map(|pid| process_cwd(pid).into_iter().chain(files_in_use(pid))).collect())
}

fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    // SAFETY: proc_vnodepathinfo is plain old data, so all zero bytes is a valid value.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: info is a proc_vnodepathinfo of exactly size bytes.
    let written = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut info).cast(), size) };
    if written != size { return None }
    vnode_path(&info.pvi_cdir)
}

fn files_in_use(pid: libc::pid_t) -> Vec<PathBuf> {
    let needed =
        // SAFETY: a null buffer with size 0 only asks for the size of the descriptor list.
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Ok(needed) = usize::try_from(needed) else { return Vec::new() };
    let capacity = needed / size_of::<libc::proc_fdinfo>() + 16;
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; capacity];
    let Ok(size) = libc::c_int::try_from(capacity * size_of::<libc::proc_fdinfo>()) else { return Vec::new() };
    let listed =
        // SAFETY: fds owns size bytes of writable proc_fdinfo storage.
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
    let Ok(listed) = usize::try_from(listed) else { return Vec::new() };
    fds.truncate(listed / size_of::<libc::proc_fdinfo>());
    fds.into_iter().filter(|fd| i64::from(fd.proc_fdtype) == i64::from(libc::PROX_FDTYPE_VNODE)).filter_map(|fd| {
        let mut info: VnodeFdInfoWithPath =
            // SAFETY: VnodeFdInfoWithPath is plain old data, so all zero bytes is a valid value.
            unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(size_of::<VnodeFdInfoWithPath>()).ok()?;
        let written =
            // SAFETY: info is a VnodeFdInfoWithPath of exactly size bytes, laid out like struct vnode_fdinfowithpath.
            unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, (&raw mut info).cast(), size) };
        (written == size && (info.pfi.fi_openflags & FWRITE != 0 || info.pvip.vip_vi.vi_type == VDIR)).then(|| vnode_path(&info.pvip)).flatten()
    }).collect()
}

fn vnode_path(info: &libc::vnode_info_path) -> Option<PathBuf> {
    let bytes: Vec<u8> = info.vip_path.as_flattened().iter().map(|byte| byte.cast_unsigned()).collect();
    let path = CStr::from_bytes_until_nul(&bytes).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

fn format_idle(seconds: u64) -> String {
    let (count, unit) = [(24 * 60 * 60, "day"), (60 * 60, "hour"), (60, "minute")].into_iter()
        .find(|(unit_seconds, _)| seconds >= *unit_seconds)
        .map_or((seconds, "second"), |(unit_seconds, unit)| (seconds / unit_seconds, unit));
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_setting_turns_auto_close_off_and_true_turns_it_on() -> Result<(), Box<dyn std::error::Error>> {
        let repo = std::env::temp_dir().join(format!("wf-test-auto-close-default-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        create_dir_all(&repo)?;
        assert!(Command::new("git").current_dir(&repo).args(["init", "-q"]).status()?.success());
        let unset = limit(&repo);
        assert!(Command::new("git").current_dir(&repo).args(["config", "wf.autoClose", "true"]).status()?.success());
        let on = limit(&repo);
        std::fs::remove_dir_all(&repo)?;
        assert!(matches!(unset, Ok(None)));
        assert!(matches!(on, Ok(Some(limit)) if limit == DEFAULT_LIMIT));
        Ok(())
    }
}
