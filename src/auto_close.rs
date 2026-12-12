use std::{collections::HashMap, ffi::{CStr, OsStr}, fs::{File, OpenOptions, create_dir_all}, os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt}, path::{Path, PathBuf}, process::{Command, Stdio}, time::{Duration, SystemTime}};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use workfree_rust::Worktree;

use crate::{describe_close, record_close, support_file};

const CHECK_INTERVAL_SECONDS: u64 = 60 * 60;
const DEFAULT_LIMIT: Duration = Duration::from_secs(3 * 24 * 60 * 60);
const OFF_VARIABLE: &str = "WF_NO_AUTO_CLOSE";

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

    #[error("could not read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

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
    let repo = main_checkout_of(&std::env::current_dir().ok()?)?;
    let file = support_file("auto-close.json")?;
    let state = State::load(&file);
    let repo_state = state.repos.get(&repo);
    if repo_state.is_some_and(|repo_state| !repo_state.pending.is_empty()) {
        print_pending(&repo, &file);
    }
    repo_state.is_none_or(|repo_state| now().saturating_sub(repo_state.checked_at) >= CHECK_INTERVAL_SECONDS).then_some(repo)
}

fn print_pending(repo: &Path, file: &Path) {
    let Some(_lock) = lock() else { return };
    let mut state = State::load(file);
    let Some(repo_state) = state.repos.get_mut(repo) else { return };
    let pending = std::mem::take(&mut repo_state.pending);
    if state.save(file).is_ok() {
        for line in pending {
            eprintln!("{line}");
        }
    }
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
    let repo_state = state.repos.entry(repo.to_path_buf()).or_default();
    let lines = close_idle(repo, &mut repo_state.skipped, now);
    repo_state.pending.extend(lines);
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

fn close_idle(repo: &Path, skipped: &mut HashMap<PathBuf, u64>, now: u64) -> Vec<String> {
    let limit = match limit(repo) {
        Ok(Some(limit)) => limit.as_secs().max(1),
        Ok(None) => return Vec::new(),
        Err(e) => return vec![format!("wf: auto-close is off: {e}")],
    };
    let Ok(wts) = Worktree::list(Some(repo)) else { return Vec::new() };
    let Some(folder) = wts.iter().find(|wt| wt.is_main()).and_then(Worktree::worktrees_folder).and_then(|folder| folder.canonicalize().ok()) else { return Vec::new() };
    let Some(cwds) = process_cwds() else { return Vec::new() };
    skipped.retain(|path, skipped_at| path.exists() && now.saturating_sub(*skipped_at) < limit);
    let mut lines = Vec::new();
    for wt in &wts {
        if wt.is_main() || wt.is_locked() || skipped.contains_key(&wt.path) { continue }
        let Ok(path) = wt.path.canonicalize() else { continue };
        if path.parent() != Some(folder.as_path()) || cwds.iter().any(|cwd| cwd.starts_with(&path)) { continue }
        let refused = match idle_seconds(&path, now, limit) {
            Ok(idle) if idle < limit => continue,
            Ok(idle) => match wt.close(&wts, false, None) {
                Ok(closed) => {
                    lines.push(format!("wf: auto-closed {} · idle {}", describe_close(&wt.name(), &closed), format_idle(idle)));
                    if let Err(e) = record_close(repo.to_path_buf(), wt.path.clone(), wt.branch.clone(), &closed, false) {
                        lines.push(format!("wf: warning: {e}"));
                    }
                    continue
                }
                Err(e) => e.to_string(),
            },
            Err(e) => e.to_string(),
        };
        lines.push(format!("wf: auto-close skipped {}: {refused}", wt.name()));
        skipped.insert(wt.path.clone(), now);
    }
    lines
}

fn idle_seconds(worktree: &Path, now: u64, limit: u64) -> Result<u64, AutoCloseErr> {
    let git_folder = git_folder(worktree).ok_or_else(|| AutoCloseErr::NoGitFolder(worktree.to_path_buf()))?;
    let cutoff = i64::try_from(now.saturating_sub(limit)).unwrap_or(i64::MAX);
    let newest = newest_change(&[worktree.to_path_buf(), git_folder], cutoff)?;
    Ok(u64::try_from(newest).map_or(now, |newest| now.saturating_sub(newest)))
}

fn git_folder(worktree: &Path) -> Option<PathBuf> {
    let out = Command::new("git").current_dir(worktree).env_remove("GIT_CONFIG").args(["rev-parse", "--absolute-git-dir"]).output().ok()?;
    out.status.success().then(|| PathBuf::from(OsStr::from_bytes(out.stdout.trim_ascii_end())))
}

fn newest_change(roots: &[PathBuf], cutoff: i64) -> Result<i64, AutoCloseErr> {
    let read_failed = |path: &Path| { let path = path.to_path_buf(); move |source| AutoCloseErr::Read { path, source } };
    let mut newest = i64::MIN;
    let mut folders = Vec::new();
    for root in roots {
        let metadata = std::fs::symlink_metadata(root).map_err(read_failed(root))?;
        newest = newest.max(metadata.ctime());
        if metadata.is_dir() { folders.push(root.clone()) }
    }
    while let Some(folder) = folders.pop() {
        if newest >= cutoff { break }
        for entry in std::fs::read_dir(&folder).map_err(read_failed(&folder))? {
            let entry = entry.map_err(read_failed(&folder))?;
            let metadata = entry.metadata().map_err(read_failed(&entry.path()))?;
            newest = newest.max(metadata.ctime());
            if metadata.is_dir() { folders.push(entry.path()) }
        }
    }
    Ok(newest)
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
