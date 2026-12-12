use std::{collections::HashMap, ffi::{CStr, OsStr}, fs::{File, OpenOptions, create_dir_all}, os::unix::{ffi::OsStrExt, process::CommandExt}, path::{Path, PathBuf}, process::{Command, Stdio}, time::{Duration, SystemTime}};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use workfree_rust::{MOVED_ASIDE_PREFIX, ReadErr, Worktree, newest_change};

use crate::{describe_close, record_close, support_file};

const CHECK_INTERVAL_SECONDS: u64 = 60 * 60;
const DEFAULT_LIMIT: Duration = Duration::from_secs(3 * 24 * 60 * 60);
const OFF_VARIABLE: &str = "WF_NO_AUTO_CLOSE";
const OPENED_FILE: &str = "wf-opened";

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

pub fn repo_due_for_check() -> Option<PathBuf> {
    if std::env::var_os(OFF_VARIABLE).is_some() || std::env::var_os("GIT_DIR").is_some() { return None }
    let file = support_file("auto-close.json")?;
    let repo = std::env::current_dir().ok().and_then(|dir| main_checkout_of(&dir));
    let state = State::load(&file);
    if state.repos.values().any(|repo_state| !repo_state.pending.is_empty()) {
        print_pending(repo.as_deref(), &file);
    }
    let repo = repo?;
    state.repos.get(&repo).is_none_or(|repo_state| now().saturating_sub(repo_state.checked_at) >= CHECK_INTERVAL_SECONDS).then_some(repo)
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

fn is_opened_since(git_folder: &Path, since: i64) -> bool {
    std::fs::metadata(git_folder.join(OPENED_FILE)).and_then(|metadata| metadata.modified()).ok()
        .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|modified| i64::try_from(modified.as_secs()).ok())
        .is_some_and(|modified| modified >= since)
}

pub fn start_helper(repo: &Path) {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut helper = Command::new(exe);
    helper.arg("auto-close").arg(repo).current_dir(repo).env(OFF_VARIABLE, "1").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: the closure runs in the forked child before exec and only calls setsid, which is async-signal-safe.
    unsafe {
        helper.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let _ = helper.spawn();
}

pub fn run_helper(repo: &Path) {
    let (Some(_lock), Some(file)) = (lock(), support_file("auto-close.json")) else { return };
    let mut state = State::load(&file);
    let now = now();
    let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
    if now.saturating_sub(repo_state.checked_at) < CHECK_INTERVAL_SECONDS { return }
    repo_state.checked_at = now;
    if state.save(&file).is_err() { return }
    close_idle(repo, &mut state, &file, now);
    let _ = state.save(&file);
}

fn limit(repo: &Path) -> Result<Option<Duration>, AutoCloseErr> {
    let Ok(out) = Command::new("git").current_dir(repo).env_remove("GIT_CONFIG").args(["config", "--get", "wf.autoClose"]).output() else { return Ok(None) };
    if !out.status.success() { return Ok(Some(DEFAULT_LIMIT)) }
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

fn restore_stopped_closes(main: &Worktree, folder: &Path, repo: &Path, state: &mut State, file: &Path, now: u64) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut restored = Vec::new();
    for moved in entries.filter_map(Result::ok).map(|entry| entry.path()) {
        if state.repos.get(repo).is_some_and(|repo_state| repo_state.skipped.contains_key(&moved)) { continue }
        let Some((name, path, reason)) = main.restore_stopped_close(&moved) else { continue };
        if path == moved {
            state.repos.entry(repo.to_path_buf()).or_default().skipped.insert(moved, now);
        } else {
            restored.push(path);
        }
        state.add_pending(file, repo, format!("auto-close skipped {name}: {reason}"));
    }
    restored
}

fn close_idle(repo: &Path, state: &mut State, file: &Path, now: u64) {
    let Ok(wts) = Worktree::list(Some(repo)) else { return };
    let Some(main) = wts.iter().find(|wt| wt.is_main()) else { return };
    let Some(folder) = main.worktrees_folder().and_then(|folder| folder.canonicalize().ok()) else { return };
    let restored = restore_stopped_closes(main, &folder, repo, state, file, now);
    let limit = match limit(repo) {
        Ok(Some(limit)) => limit.as_secs().max(1),
        Ok(None) => return,
        Err(e) => return state.add_pending(file, repo, format!("auto-close is off: {e}")),
    };
    let wts = if restored.is_empty() { wts } else {
        let Ok(wts) = Worktree::list(Some(repo)) else { return };
        wts
    };
    let Some(cwds) = process_cwds() else { return };
    let cutoff = i64::try_from(now.saturating_sub(limit)).unwrap_or(i64::MAX);
    state.repos.entry(repo.to_path_buf()).or_default().skipped.retain(|path, skipped_at| path.exists() && now.saturating_sub(*skipped_at) < limit);
    for wt in &wts {
        if wt.is_main() || wt.is_locked() || state.repos.get(repo).is_some_and(|repo_state| repo_state.skipped.contains_key(&wt.path)) { continue }
        let Ok(path) = wt.path.canonicalize() else { continue };
        let is_busy = |cwds: &[PathBuf]| cwds.iter().any(|cwd| cwd.starts_with(&path));
        if path.parent() != Some(folder.as_path()) || path.file_name().is_some_and(|name| name.as_bytes().starts_with(MOVED_ASIDE_PREFIX.as_bytes())) || restored.contains(&path) || is_busy(&cwds) { continue }
        let walk_started = i64::try_from(self::now()).unwrap_or(i64::MAX);
        let refused = match idle_seconds(&path, now, cutoff) {
            Ok((idle, _)) if idle < limit => continue,
            Ok((idle, roots)) => {
                if process_cwds().is_none_or(|cwds| is_busy(&cwds)) || !newest_change(&roots, walk_started, false).is_ok_and(|newest| newest < walk_started) || is_opened_since(&roots[1], walk_started) { continue }
                let is_opened = |moved: &Path| {
                    let moved = moved.canonicalize().unwrap_or_else(|_| moved.to_path_buf());
                    process_cwds().is_none_or(|cwds| cwds.iter().any(|cwd| cwd.starts_with(&moved) || cwd.starts_with(&path))) || is_opened_since(&roots[1], walk_started)
                };
                match wt.auto_close(&wts, &is_opened) {
                    Ok(closed) => {
                        state.add_pending(file, repo, format!("auto-closed {} · idle {}", describe_close(&wt.name(), &closed), format_idle(idle)));
                        if let Err(e) = record_close(repo.to_path_buf(), wt.path.clone(), wt.branch.clone(), &closed, false) {
                            state.add_pending(file, repo, format!("warning: {e}"));
                        }
                        continue
                    }
                    Err(e) => e.to_string(),
                }
            }
            Err(e) => e.to_string(),
        };
        state.repos.entry(repo.to_path_buf()).or_default().skipped.insert(wt.path.clone(), now);
        state.add_pending(file, repo, format!("auto-close skipped {}: {refused}", wt.name()));
    }
}

fn idle_seconds(worktree: &Path, now: u64, cutoff: i64) -> Result<(u64, [PathBuf; 2]), AutoCloseErr> {
    let git_folder = git_folder(worktree).ok_or_else(|| AutoCloseErr::NoGitFolder(worktree.to_path_buf()))?;
    let roots = [worktree.to_path_buf(), git_folder];
    let newest = newest_change(&roots, cutoff, false)?;
    Ok((u64::try_from(newest).map_or(now, |newest| now.saturating_sub(newest)), roots))
}

fn git_folder(worktree: &Path) -> Option<PathBuf> {
    let out = Command::new("git").current_dir(worktree).env_remove("GIT_CONFIG").args(["rev-parse", "--absolute-git-dir"]).output().ok()?;
    out.status.success().then(|| PathBuf::from(OsStr::from_bytes(out.stdout.trim_ascii_end())))
}

fn process_cwds() -> Option<Vec<PathBuf>> {
    // SAFETY: a null buffer with size 0 only asks for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let capacity = usize::try_from(count).ok()? + 64;
    let mut pids: Vec<libc::pid_t> = vec![0; capacity];
    let size = libc::c_int::try_from(capacity * size_of::<libc::pid_t>()).ok()?;
    // SAFETY: pids owns size bytes of writable pid_t storage.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(listed).ok()?);
    let own = libc::pid_t::try_from(std::process::id()).ok()?;
    Some(pids.into_iter().filter(|&pid| pid > 0 && pid != own).filter_map(process_cwd).collect())
}

fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    // SAFETY: proc_vnodepathinfo is plain old data, so all zero bytes is a valid value.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: info is a proc_vnodepathinfo of exactly size bytes.
    let written = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut info).cast(), size) };
    if written != size { return None }
    let bytes: Vec<u8> = info.pvi_cdir.vip_path.as_flattened().iter().map(|byte| byte.cast_unsigned()).collect();
    let path = CStr::from_bytes_until_nul(&bytes).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

fn format_idle(seconds: u64) -> String {
    let (count, unit) = [(24 * 60 * 60, "day"), (60 * 60, "hour"), (60, "minute")].into_iter()
        .find(|(unit_seconds, _)| seconds >= *unit_seconds)
        .map_or((seconds, "second"), |(unit_seconds, unit)| (seconds / unit_seconds, unit));
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}
