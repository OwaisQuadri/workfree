use std::{collections::{HashMap, HashSet}, ffi::{CString, OsStr, OsString}, fs::create_dir_all, io::{Read, Seek, SeekFrom, Write}, os::unix::{ffi::{OsStrExt, OsStringExt}, process::CommandExt}, path::{Component, Path, PathBuf}, process::{Command, Output, Stdio}, sync::{atomic::{AtomicUsize, Ordering}, mpsc::{RecvTimeoutError, Sender}}, time::{Duration, Instant}};

mod wf_ignore;

pub use wf_ignore::DefaultWfIgnoreErr;
use wf_ignore::WfIgnore;
use std::{fs::FileType, os::unix::fs::FileTypeExt};

use dispatch2::DispatchQueue;
use libc::{c_void, uuid_t};
use objc2_core_foundation::{CFArray, CFString};
use objc2_core_services::{FSEventsGetCurrentEventId, ConstFSEventStreamRef, FSEventStreamContext, FSEventStreamCreate, FSEventStreamEventFlags, FSEventStreamEventId, FSEventStreamInvalidate, FSEventStreamRelease, FSEventStreamSetDispatchQueue, FSEventStreamStart, FSEventStreamStop, kFSEventStreamCreateFlagNone, kFSEventStreamEventFlagHistoryDone};
use serde::{Deserialize, Serialize};
use std::{ptr::NonNull, fs::metadata, os::unix::fs::{MetadataExt, PermissionsExt}, time::SystemTime};

use thiserror::Error;
use std::io::ErrorKind;

const CHECKPOINT_MESSAGE: &str = "wf: checkpoint";

pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    is_main: bool,
    is_locked: bool,
}

pub struct Created {
    pub worktree: Worktree,
    pub is_cloned: bool,
    pub discarded: Vec<String>,
}

pub struct Closed {
    pub checkpoint: Option<String>,
    pub nested_checkpoints: Vec<NestedCheckpoint>,
    pub storage: Option<WorktreeStorage>,
    pub offload: Option<Offload>,
    pub objects_freed: i64,
}

pub struct PreparedClose<'a> {
    main: &'a Worktree,
    checkpoint: Option<String>,
    nested_checkpoints: Vec<NestedCheckpoint>,
    objects_before: Option<u64>,
}

impl PreparedClose<'_> {
    pub fn into_closed(self, storage: Option<WorktreeStorage>, offload: Option<Offload>) -> Closed {
        let objects_freed = self.objects_before.zip(loose_objects_size(&self.main.path)).map_or(0, |(before, after)| i64::try_from(i128::from(before) - i128::from(after)).unwrap_or(0));
        Closed { checkpoint: self.checkpoint, nested_checkpoints: self.nested_checkpoints, storage, offload, objects_freed }
    }
}

pub enum Offload {
    Deleted { remote: OsString, is_pushed: bool },
    Kept { pushed_to: Option<OsString>, reason: KeptReason },
}

#[derive(Error, Debug)]
pub enum KeptReason {
    #[error("no upstream and no origin remote")]
    NoRemote,

    #[error("it is the default branch of {}", .0.display())]
    DefaultBranch(OsString),

    #[error("it is checked out in {}", .0.display())]
    CheckedOut(PathBuf),

    #[error("{}/{branch} has commits that {branch} does not have", .remote.display())]
    Diverged { remote: OsString, branch: String },

    #[error("could not push to {}: {reason}", .remote.display())]
    PushFailed { remote: OsString, reason: String },

    #[error("talking to {} took longer than 30 s", .0.display())]
    RemoteTimedOut(OsString),

    #[error("pushed to {}, but could not delete it: {error}", .remote.display())]
    DeleteAfterPushFailed { remote: OsString, error: Box<WorktreeErr> },

    #[error("{} already has it, but could not delete it: {error}", .remote.display())]
    DeleteFailed { remote: OsString, error: Box<WorktreeErr> },

    #[error(transparent)]
    Local(Box<WorktreeErr>),
}

const REMOTE_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Error, Debug)]
enum RunErr {
    #[error("the command took too long")]
    TimedOut,

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

fn run_with_deadline(mut cmd: Command, deadline: Duration) -> Result<Output, RunErr> {
    let mut stdout = unlinked_temp_file()?;
    let mut stderr = unlinked_temp_file()?;
    cmd.stdin(Stdio::null()).stdout(stdout.try_clone()?).stderr(stderr.try_clone()?).env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never").env("WF_HOOK_OFF", "false");
    // SAFETY: the closure runs in the forked child before exec and only calls setsid, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = cmd.spawn()?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? { break status }
        if started.elapsed() >= deadline {
            if let Ok(group) = libc::pid_t::try_from(child.id()) {
                // SAFETY: setsid made the child the leader of its own process group, so group names only the child and its descendants.
                unsafe { libc::killpg(group, libc::SIGKILL) };
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(RunErr::TimedOut)
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let read_back = |file: &mut std::fs::File| -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    Ok(Output { status, stdout: read_back(&mut stdout)?, stderr: read_back(&mut stderr)? })
}

fn unlinked_temp_file() -> std::io::Result<std::fs::File> {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!("wf-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
    let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

fn loose_objects_size(dir: &Path) -> Option<u64> {
    let counted = git(dir, &["count-objects", "-v"]).ok()?;
    let kib = counted.split(|b| *b == b'\n').find_map(|line| line.strip_prefix(b"size: "))?;
    std::str::from_utf8(kib).ok()?.parse::<u64>().ok()?.checked_mul(1024)
}

pub struct NestedCheckpoint {
    pub path: PathBuf,
    pub sha: String,
    pub branch: String,
}

struct Checkpoint {
    commit: String,
    head: Option<String>,
}

struct NestedCheckpointPlan {
    repo: Worktree,
    relative: PathBuf,
    matching: PathBuf,
    no_hooks: Vec<OsString>,
    matching_no_hooks: Vec<OsString>,
    head: Option<String>,
    is_head_in_matching: bool,
}

impl NestedCheckpointPlan {
    fn checkpoint_commit(&self, branch: &str) -> Result<Option<(String, Option<String>)>, WorktreeErr> {
        let (commit, is_wf_checkpoint) = match (self.repo.checkpoint(&self.no_hooks)?, &self.head) {
            (Some(checkpoint), _) => (checkpoint.commit, true),
            (None, Some(head)) if !self.is_head_in_matching => (head.clone(), false),
            (None, _) => return Ok(None),
        };
        let existing = git(&self.matching, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")]).ok();
        let existing = existing.map(String::from_utf8).transpose().map_err(|_| WorktreeErr::DecodeError)?.map(|existing| existing.trim_end().to_owned());
        let existing = match existing {
            None => return Ok(Some((commit, None))),
            Some(existing) if existing == commit => return Ok(Some((commit, Some(existing)))),
            Some(existing) => existing,
        };
        let tree_and_parents = |dir: &Path, commit: &str| git(dir, &["log", "-1", "--no-show-signature", "--format=%T %P", commit]);
        let is_same_tree_and_parents = tree_and_parents(&self.matching, &existing)? == tree_and_parents(&self.repo.path, &commit)?;
        if is_same_tree_and_parents && is_wf_checkpoint {
            return Ok(Some((existing.clone(), Some(existing))))
        }
        let is_existing_wf_checkpoint = is_same_tree_and_parents && git(&self.matching, &without_hooks(&self.matching_no_hooks, &["--no-lazy-fetch", "log", "-1", "--no-show-signature", "--format=%B", &existing]))?.trim_ascii_end() == CHECKPOINT_MESSAGE.as_bytes();
        if !is_existing_wf_checkpoint && git(&self.repo.path, &without_hooks(&self.no_hooks, &["merge-base", "--is-ancestor", &existing, &commit])).is_err() {
            return Err(WorktreeErr::CheckpointBranchDiverged { nested: self.repo.path.clone(), matching: self.matching.clone(), branch: branch.to_owned() })
        }
        Ok(Some((commit, Some(existing))))
    }

    fn refuse_unwritable_branch(&self, branch: &str, existing: Option<&str>) -> Result<(), WorktreeErr> {
        let inner = format!("refs/heads/{branch}/");
        let components: Vec<&str> = branch.split('/').collect();
        let folders: Vec<String> = (1..components.len()).map(|count| format!("refs/heads/{}", components[..count].join("/"))).collect();
        let mut for_each_ref = vec!["for-each-ref", "--format=%(refname)", inner.as_str()];
        for_each_ref.extend(folders.iter().map(String::as_str));
        let refs = String::from_utf8(git(&self.matching, &for_each_ref)?).map_err(|_| WorktreeErr::DecodeError)?;
        if let Some(blocking) = refs.lines().find(|refname| refname.starts_with(&inner) || folders.iter().any(|folder| folder == refname)) {
            return Err(WorktreeErr::CheckpointBranchBlocked { nested: self.repo.path.clone(), matching: self.matching.clone(), branch: branch.to_owned(), existing: blocking.to_owned() })
        }
        if let Some(worktree) = Worktree::list(Some(&self.matching))?.into_iter().find(|wt| wt.branch.as_deref() == Some(branch)) {
            return Err(WorktreeErr::CheckpointBranchCheckedOut { nested: self.repo.path.clone(), worktree: worktree.path, branch: branch.to_owned() })
        }
        let verify = match existing {
            Some(existing) => format!("verify refs/heads/{branch} {existing}"),
            None => format!("verify refs/heads/{branch}"),
        };
        let transaction = [b"start".as_slice(), verify.as_bytes(), b"prepare", b"abort"];
        git_with_stdin(&self.matching, None, &without_hooks(&self.matching_no_hooks, &["update-ref", "--stdin"]), &transaction, b'\n').map_err(|e| match e {
            WorktreeErr::GitFailed(reason) => WorktreeErr::CheckpointBranchUnwritable { nested: self.repo.path.clone(), matching: self.matching.clone(), branch: branch.to_owned(), reason },
            e => e,
        })?;
        Ok(())
    }

    fn copy_checkpoint(&self, commit: &str) -> Result<(), WorktreeErr> {
        let copy_failed = |reason: String| WorktreeErr::CheckpointCopyFailed { nested: self.repo.path.clone(), matching: self.matching.clone(), reason };
        let is_shallow = || git(&self.matching, &without_hooks(&self.matching_no_hooks, &["rev-parse", "--is-shallow-repository"]));
        let was_shallow = is_shallow()?;
        let mut fetch: Vec<&OsStr> = self.matching_no_hooks.iter().map(OsString::as_os_str).collect();
        fetch.extend(["--no-lazy-fetch", "-c", "protocol.version=2", "fetch", "--quiet", "--no-write-fetch-head", "--no-tags", "--no-recurse-submodules", "--no-auto-maintenance"].map(OsStr::new));
        fetch.extend([self.repo.path.as_os_str(), OsStr::new(commit)]);
        git(&self.matching, &fetch).map_err(|e| match e {
            WorktreeErr::GitFailed(reason) => copy_failed(reason),
            e => e,
        })?;
        if is_shallow()? != was_shallow {
            return Err(copy_failed("the fetch made it a shallow repository".to_owned()))
        }
        if git(&self.matching, &without_hooks(&self.matching_no_hooks, &["--no-lazy-fetch", "rev-list", "--quiet", "--objects", commit, "--not", "--all"])).is_err() {
            return Err(copy_failed("it lacks commits that the checkpoint builds on".to_owned()))
        }
        Ok(())
    }

    fn move_branch(&self, commit: &str, existing: Option<&str>, branch: &str) -> Result<NestedCheckpoint, WorktreeErr> {
        if existing != Some(commit) {
            git(&self.matching, &without_hooks(&self.matching_no_hooks, &["update-ref", "-m", "wf: checkpoint", &format!("refs/heads/{branch}"), commit, existing.unwrap_or("")]))?;
        }
        Ok(NestedCheckpoint { path: self.relative.clone(), sha: short_sha(&self.matching, &[], commit)?, branch: branch.to_owned() })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct WorktreeStorage{
    pub allocated: u64,
    pub private: u64,
}
impl WorktreeStorage {
    fn new(allocated: u64, private: u64) -> Self {
        Self { allocated, private }
    }
    pub fn storage_saved(&self) -> u64 { self.allocated.saturating_sub(self.private) }
}

impl Worktree {

    fn new(path: PathBuf, branch: Option<String>, is_main: bool, is_locked: bool) -> Self {
        Self { path, branch, is_main, is_locked }
    }

    pub fn storage_used(&self, nested: &[&Path]) -> Result<WorktreeStorage, WorktreeErr> {
        let mut wt_storage = WorktreeStorage::new(0, 0);
        let mut skip: HashSet<(u64, u64)> = HashSet::new();

        fn walk_macos(dir: &Path, nested: &[&Path], usage: &mut WorktreeStorage, skip: &mut HashSet<(u64, u64)>, buf: &mut [u8]) -> Result<(), WorktreeErr> {


            trait ReadableFromBuffer {
                fn read(pos: usize, buf: &[u8]) -> Self;
            }
            impl ReadableFromBuffer for i32 {
                fn read(pos: usize, buf: &[u8]) -> Self {
                    Self::from_ne_bytes(buf[pos .. pos + size_of::<Self>()].try_into().unwrap())
                }
            }
            impl ReadableFromBuffer for u32 {
                fn read(pos: usize, buf: &[u8]) -> Self {
                    Self::from_ne_bytes(buf[pos .. pos + size_of::<Self>()].try_into().unwrap())
                }
            }
            impl ReadableFromBuffer for i64 {
                fn read(pos: usize, buf: &[u8]) -> Self {
                    Self::from_ne_bytes(buf[pos .. pos + size_of::<Self>()].try_into().unwrap())
                }
            }
            impl ReadableFromBuffer for u64 {
                fn read(pos: usize, buf: &[u8]) -> Self {
                    Self::from_ne_bytes(buf[pos .. pos + size_of::<Self>()].try_into().unwrap())
                }
            }

            const FILE: u32 = 1;
            const DIR: u32 = 2;
            const LINK: u32 = 5;

            let dir_file = std::fs::File::open(dir).map_err(|e| WorktreeErr::StorageMeasurementError { path: dir.to_path_buf(), source: e })?;
            let mut attrlist = libc::attrlist {
                bitmapcount: libc::ATTR_BIT_MAP_COUNT,
                reserved: 0,
                commonattr: libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_NAME | libc::ATTR_CMN_DEVID | libc::ATTR_CMN_OBJTYPE |
                libc::ATTR_CMN_FILEID,
                volattr: 0,
                dirattr: 0,
                fileattr: libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE,
                forkattr: libc::ATTR_CMNEXT_PRIVATESIZE
            };

            let mut subdirs: Vec<PathBuf> = Vec::new();


            loop {
                let options = libc::FSOPT_ATTR_CMN_EXTENDED as u64;
                let mut n = unsafe {
                    use std::os::fd::AsRawFd;

                    libc::getattrlistbulk(
                        dir_file.as_raw_fd(),
                        &mut attrlist as *mut _ as *mut libc::c_void,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                        options
                    )
                };

                if n == -1 {
                    return Err(WorktreeErr::StorageMeasurementError { path: dir.to_path_buf(), source: std::io::Error::last_os_error() });
                }

                if n == 0 { break }

                let mut position: usize = 0;
                while n > 0 {
                    let pos = position;

                    let len = u32::read(pos, buf) as usize;
                    let objtype_pos: usize = pos + 36;
                    let obj_type = u32::read(objtype_pos, buf);

                    position += len;
                    n -= 1;

                    match obj_type {
                        FILE | LINK => {
                            // check link count
                            let linkcount_pos = pos + 48;
                            let link_count = u32::read(linkcount_pos, buf);
                            if link_count > 1 { 
                                let dev_pos = pos + 32;
                                let dev = i32::read(dev_pos, buf) as u64;
                                let ino_pos = pos + 40;
                                let ino = u64::read(ino_pos, buf);
                                if !skip.insert((dev, ino)) { continue }
                            }
                            let allocated_pos = pos + 52;
                            let allocated = i64::read(allocated_pos, buf);
                            usage.allocated += u64::try_from(allocated).unwrap();
                            let private_attr_word = u32::read(pos + 20, buf);
                            let private_value: i64 = if private_attr_word & libc::ATTR_CMNEXT_PRIVATESIZE == 0 {
                                allocated
                            } else {
                                let private_pos = pos + 60;
                                i64::read(private_pos, buf)
                            };
                            usage.private += u64::try_from(private_value).unwrap();
                        },
                        DIR => {
                            use std::os::unix::ffi::OsStrExt;
                            use std::ffi::OsStr;

                            let nameoffset_pos = pos + 24;
                            let name_offset = i32::read(nameoffset_pos, buf);
                            let namelen_pos = pos + 28;
                            let name_len = u32::read(namelen_pos, buf);
                            let name_start = nameoffset_pos + name_offset as usize;
                            let name_end = name_start + name_len as usize - 1;
                            let name = OsStr::from_bytes(&buf[name_start .. name_end]);
                            subdirs.push(dir.join(name));

                        }
                        _ => {}
                    }
                }
            }
            for subdir in subdirs.iter().filter(|subdir| !nested.contains(&subdir.as_path())) {
                walk_macos(subdir, nested, usage, skip, buf)?;
            }
            Ok(())
        }

        let mut buf = vec![0u8; 64 * 1024];
        walk_macos(&self.path, nested, &mut wt_storage, &mut skip, &mut buf)?;
        Ok(wt_storage)
    }

    pub fn is_main(&self) -> bool { self.is_main }

    pub fn is_locked(&self) -> bool { self.is_locked }

    pub fn xcslot_number(&self) -> Option<&str> {
        let slot = self.path.parent()?;
        let number = slot.file_name()?.to_str()?;
        let is_slot = self.path.file_name()? == "src"
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && slot.parent()?.join("repo.json").is_file();
        is_slot.then_some(number)
    }

    pub fn containing<'a>(wts: &'a [Worktree], dir: &Path) -> Option<&'a Worktree> {
        let by_identity: HashMap<(u64, u64), &Worktree> = wts.iter()
            .filter_map(|wt| std::fs::metadata(&wt.path).ok().map(|m| ((m.dev(), m.ino()), wt)))
            .collect();
        dir.ancestors().find_map(|ancestor| {
            let m = std::fs::metadata(ancestor).ok()?;
            by_identity.get(&(m.dev(), m.ino())).copied()
        })
    }

    pub fn copy_source<'a>(wts: &'a [Worktree], dir: &Path) -> Option<&'a Worktree> {
        Worktree::containing(wts, dir).or_else(|| wts.iter().find(|wt| wt.is_main()))
    }

    pub fn find<'a>(wts: &'a [Worktree], id: &str) -> Option<&'a Worktree> {
        let existing = || wts.iter().filter(|wt| wt.path.is_dir());
        existing().find(|wt| wt.branch.as_deref() == Some(id))
            .or_else(|| existing().find(|wt| wt.path.file_name().is_some_and(|name| name == id)))
    }

    pub fn create(dir: &Path, name: Option<&str>, from: Option<&str>, is_keeping_changes: bool) -> Result<Created, WorktreeErr> {
        let wts = Worktree::list(Some(dir))?;
        let main = wts.iter().find(|wt| wt.is_main()).ok_or(WorktreeErr::NotGitRepo)?;
        if let Some(name) = name
            && let Some(wt) = wts.iter().find(|wt| wt.branch.as_deref() == Some(name))
        {
            return Err(WorktreeErr::BranchCheckedOut(name.to_owned(), wt.path.clone()));
        }
        let source = Worktree::copy_source(&wts, dir).ok_or(WorktreeErr::NotGitRepo)?;
        let (branch, target) = main.new_location(name)?;
        source.add(&branch, &target, &wts, from, is_keeping_changes)
    }

    pub fn list(path: Option<&Path>) -> Result<Vec<Worktree>, WorktreeErr> {
        let mut cmd = Command::new("git");
        cmd.args(["worktree", "list", "--porcelain"]);
        if let Some(dir) = path {
            if !dir.is_dir() {
                return Result::Err(WorktreeErr::InvalidPath)
            }
            cmd.current_dir(dir);
        }
        let out = cmd.output().map_err(|e| match e.kind() {
            ErrorKind::NotFound => WorktreeErr::GitDoesNotExist,
            _ => WorktreeErr::GitError,
        })?;

        if out.status.success() {
            // parse
            let git_output = String::from_utf8(out.stdout).map_err(|_| WorktreeErr::DecodeError)?;
            let mut wts: Vec<Worktree> = Vec::new();

            for (i, block) in git_output.split("\n\n").enumerate() {

                let mut path = None;
                let mut branch = None;
                let mut is_locked = false;
                let is_main = i == 0;

                for line in block.lines() {
                    if let Some(_path) = line.strip_prefix("worktree ") {
                        path = Some(PathBuf::from(_path));
                    }
                    if let Some(_branch) = line.strip_prefix("branch refs/heads/") {
                        branch = Some(String::from(_branch)); 
                    }
                    if line == "locked" || line.starts_with("locked ") {
                        is_locked = true;
                    }
                }
                let Some(path) = path else { continue };

                let wt = Worktree::new(path, branch, is_main, is_locked);
                wts.push(wt);

            }
            Ok(wts)
        } else {
            Err(WorktreeErr::NotGitRepo)
        }
    }

    pub fn new_location(&self, name: Option<&str>) -> Result<(String, PathBuf), WorktreeErr> {
        let (branch, folder) = match name {
            Some(name) => (name.to_owned(), name.replace('/', "-")),
            None => {
                let id = format!("{:06x}", unsafe { libc::arc4random() } & 0xff_ffff);
                (format!("wf/{id}"), id)
            }
        };
        let target = self.worktrees_folder().ok_or(WorktreeErr::InvalidPath)?.join(folder);
        if target.exists() { return Err(WorktreeErr::TargetExists(target)) }
        Ok((branch, target))
    }

    pub fn worktrees_folder(&self) -> Option<PathBuf> {
        if let Ok(configured) = git(&self.path, &["config", "--type=path", "--get", "wf.worktreeDir"])
            && !configured.trim_ascii_end().is_empty()
        {
            let mut folder = PathBuf::new();
            for component in self.path.join(OsStr::from_bytes(configured.trim_ascii_end())).components() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir if matches!(folder.components().next_back(), Some(Component::Normal(_))) => { folder.pop(); }
                    Component::ParentDir if matches!(folder.components().next_back(), Some(Component::RootDir)) => {}
                    component => folder.push(component),
                }
            }
            return Some(folder)
        }
        let repo = self.path.file_name()?.to_string_lossy();
        Some(self.path.parent()?.join(format!("{repo}.worktrees")))
    }

    pub fn add(&self, branch: &str, target: &Path, wts: &[Worktree], from: Option<&str>, is_keeping_changes: bool) -> Result<Created, WorktreeErr> {
        let is_existing_branch = Command::new("git")
            .current_dir(&self.path)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .status()
            .map_err(|_| WorktreeErr::GitError)?
            .success();
        if is_existing_branch && from.is_some() { return Err(WorktreeErr::FromExistingBranch(branch.to_owned())) }
        let from_commit = from.map(|from| {
            let commit = git(&self.path, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{from}^{{commit}}")]).map_err(|_| WorktreeErr::FromNotCommit(from.to_owned()))?;
            String::from_utf8(commit).map(|commit| commit.trim_end().to_owned()).map_err(|_| WorktreeErr::DecodeError)
        }).transpose()?;
        let is_parent_new = target.parent().is_some_and(|parent| std::fs::symlink_metadata(parent).is_err());
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.path).args(["worktree", "add", "--no-checkout"]);
        match (is_existing_branch, from_commit) {
            (true, _) => { cmd.arg(target).arg(branch); }
            (false, Some(from)) => { cmd.args(["--no-track", "-b", branch]).arg(target).arg(from); }
            (false, None) => { cmd.arg("-b").arg(branch).arg(target); }
        }
        let out = cmd.output().map_err(|_| WorktreeErr::GitError)?;
        if !out.status.success() {
            return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&out.stderr).trim().to_owned()))
        }
        let filled = if is_existing_branch || from.is_some() { self.check_out_branch(target, wts) } else { self.replicate(target, wts) };
        let filled = filled.and_then(|is_cloned| {
            self.remove_empty_worktree_folders(target, wts);
            let discarded = if is_existing_branch || is_keeping_changes { Vec::new() } else { discard_changes(target)? };
            Ok((is_cloned, discarded))
        });
        match filled {
            Ok((is_cloned, discarded)) => Ok(Created { worktree: Worktree::new(target.to_path_buf(), Some(branch.to_owned()), false, false), is_cloned, discarded }),
            Err(e) => {
                make_dirs_owner_writable(target);
                let _ = Command::new("git").current_dir(&self.path).args(["worktree", "remove", "--force"]).arg(target).output();
                if std::fs::symlink_metadata(target).is_ok() {
                    let _ = std::fs::remove_dir_all(target);
                }
                if is_parent_new && let Some(parent) = target.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
                if !is_existing_branch {
                    let _ = Command::new("git").current_dir(&self.path).args(["branch", "-D", branch]).output();
                }
                Err(e)
            }
        }
    }

    pub fn name(&self) -> String {
        match &self.branch {
            Some(branch) => branch.clone(),
            None => self.path.file_name().unwrap_or(self.path.as_os_str()).to_string_lossy().into_owned(),
        }
    }

    pub fn moved_to(&self, path: PathBuf) -> Worktree {
        Worktree::new(path, self.branch.clone(), self.is_main, self.is_locked)
    }

    pub fn admin_folder(&self, main: &Path) -> Option<PathBuf> {
        let link = std::fs::read_to_string(self.path.join(".git")).ok()?;
        let admin = PathBuf::from(link.strip_prefix("gitdir: ")?.trim_end());
        let is_owned = admin.parent() == Some(main.join(".git/worktrees").as_path())
            && admin.file_name().is_some()
            && std::fs::read_to_string(admin.join("gitdir")).is_ok_and(|gitdir| Path::new(gitdir.trim_end()) == self.path.join(".git"));
        is_owned.then_some(admin)
    }

    pub fn head_commit(&self) -> Option<String> {
        let head = git(&self.path, &["rev-parse", "--verify", "-q", "HEAD"]).ok()?;
        String::from_utf8(head).ok().map(|head| head.trim_end().to_owned())
    }

    pub fn lock(&self, main: &Path, reason: &str) -> Result<(), WorktreeErr> {
        let no_hooks = no_hooks(main)?;
        let mut args = without_hooks(&no_hooks, &["worktree", "lock", "--reason", reason]);
        args.push(self.path.as_os_str());
        git(main, &args)?;
        Ok(())
    }

    pub fn close(&self, worktrees: &[Worktree], is_forced: bool, offload_progress: Option<&mut dyn FnMut(&str)>) -> Result<Closed, WorktreeErr> {
        let prepared = self.prepare_close(worktrees, is_forced)?;
        self.finish_close(prepared, offload_progress)
    }

    pub fn prepare_close<'a>(&self, worktrees: &'a [Worktree], is_forced: bool) -> Result<PreparedClose<'a>, WorktreeErr> {
        if self.is_main { return Err(WorktreeErr::CannotCloseMain) }
        if let Some(number) = self.xcslot_number() { return Err(WorktreeErr::XcslotSlot { path: self.path.clone(), number: number.to_owned() }) }
        if self.is_locked { return Err(WorktreeErr::Locked(self.path.clone())) }
        let main = worktrees.iter().find(|wt| wt.is_main).ok_or(WorktreeErr::NotGitRepo)?;
        if std::fs::symlink_metadata(self.path.join(git_path(&self.path, "index.lock")?)).is_ok() {
            return Err(WorktreeErr::IndexLocked(self.path.clone()))
        }
        let (repositories, folders) = self.nested_repositories()?;
        let registered: HashSet<(u64, u64)> = worktrees.iter()
            .filter_map(|wt| std::fs::metadata(&wt.path).ok())
            .map(|m| (m.dev(), m.ino()))
            .collect();
        if let Some(inner) = repositories.iter().chain(&folders).find(|dir| std::fs::metadata(dir).is_ok_and(|m| registered.contains(&(m.dev(), m.ino())))) {
            return Err(WorktreeErr::ContainsWorktree { path: self.path.clone(), inner: inner.clone() })
        }
        let objects_before = loose_objects_size(&main.path);
        if is_forced {
            return Ok(PreparedClose { main, checkpoint: None, nested_checkpoints: Vec::new(), objects_before })
        }
        if let Some(first) = folders.first() {
            return Err(WorktreeErr::NestedRepository { path: self.path.clone(), nested: first.clone() })
        }
        self.refuse_operation_in_progress()?;
        let no_hooks = no_hooks(&self.path)?;
        if self.branch.is_none() && git(&self.path, &without_hooks(&no_hooks, &["for-each-ref", "--contains", "HEAD"]))?.is_empty() {
            return Err(WorktreeErr::DetachedUnreachable(self.path.clone()))
        }
        let checkpoint_branch = format!("wf/checkpoint/{}", self.name());
        if !repositories.is_empty() && git(&self.path, &["check-ref-format", &format!("refs/heads/{checkpoint_branch}")]).is_err() {
            return Err(WorktreeErr::CheckpointBranchInvalid { path: self.path.clone(), branch: checkpoint_branch })
        }
        let plans = repositories.iter().rev().map(|dir| self.plan_nested_checkpoint(main, dir)).collect::<Result<Vec<_>, _>>()?;
        let mut branch_moves = Vec::new();
        for plan in plans.into_iter().flatten() {
            if let Some((commit, existing)) = plan.checkpoint_commit(&checkpoint_branch)? { branch_moves.push((plan, commit, existing)) }
        }
        let mut matching_repositories: HashMap<(u64, u64), &Path> = HashMap::new();
        for (plan, _, _) in &branch_moves {
            let Some(identity) = common_dir_identity(&plan.matching) else { continue };
            if let Some(first) = matching_repositories.insert(identity, &plan.repo.path) {
                return Err(WorktreeErr::CheckpointRepositoryShared { first: first.to_path_buf(), second: plan.repo.path.clone(), matching: plan.matching.clone(), branch: checkpoint_branch })
            }
        }
        for (plan, commit, existing) in &branch_moves {
            if existing.as_ref() != Some(commit) { plan.refuse_unwritable_branch(&checkpoint_branch, existing.as_deref())? }
        }
        let checkpoint = match (self.checkpoint(&no_hooks)?, &self.branch) {
            (None, _) => None,
            (Some(_), None) => return Err(WorktreeErr::DetachedWithChanges(self.path.clone())),
            (Some(checkpoint), Some(branch)) => Some((checkpoint, branch)),
        };
        for (plan, commit, existing) in &branch_moves {
            if existing.as_ref() != Some(commit) { plan.copy_checkpoint(commit)? }
        }
        let nested_checkpoints = branch_moves.iter().map(|(plan, commit, existing)| plan.move_branch(commit, existing.as_deref(), &checkpoint_branch)).collect::<Result<Vec<_>, _>>()?;
        let checkpoint = checkpoint.map(|(checkpoint, branch)| {
            git(&self.path, &without_hooks(&no_hooks, &["update-ref", "-m", "wf: checkpoint", &format!("refs/heads/{branch}"), &checkpoint.commit, checkpoint.head.as_deref().unwrap_or("")]))?;
            short_sha(&self.path, &no_hooks, &checkpoint.commit)
        }).transpose()?;
        Ok(PreparedClose { main, checkpoint, nested_checkpoints, objects_before })
    }

    fn finish_close(&self, prepared: PreparedClose<'_>, offload_progress: Option<&mut dyn FnMut(&str)>) -> Result<Closed, WorktreeErr> {
        let storage = self.storage_used(&[]).ok();
        self.remove(prepared.main).map_err(|e| match &prepared.checkpoint {
            Some(sha) => WorktreeErr::RemoveAfterCheckpoint { sha: sha.clone(), source: Box::new(e) },
            None => e,
        })?;
        let offload = match (offload_progress, &self.branch) {
            (Some(progress), Some(branch)) => prepared.main.offload(branch, progress, REMOTE_DEADLINE).unwrap_or_else(|e| Some(Offload::Kept { pushed_to: None, reason: KeptReason::Local(Box::new(e)) })),
            _ => None,
        };
        Ok(prepared.into_closed(storage, offload))
    }

    fn offload(&self, branch: &str, progress: &mut dyn FnMut(&str), budget: Duration) -> Result<Option<Offload>, WorktreeErr> {
        let deadline = Instant::now() + budget;
        let no_hooks = no_hooks(&self.path)?;
        let branch_ref = format!("refs/heads/{branch}");
        let Ok(tip) = git(&self.path, &without_hooks(&no_hooks, &["--no-lazy-fetch", "rev-parse", "--verify", "-q", &format!("{branch_ref}^{{commit}}")])) else { return Ok(None) };
        let tip = String::from_utf8(tip).map_err(|_| WorktreeErr::DecodeError)?.trim_end().to_owned();
        let kept = |pushed_to: Option<OsString>, reason: KeptReason| Ok(Some(Offload::Kept { pushed_to, reason }));
        let remotes: Vec<OsString> = git(&self.path, &without_hooks(&no_hooks, &["remote"]))?
            .split(|b| *b == b'\n').filter(|remote| !remote.is_empty()).map(|remote| OsStr::from_bytes(remote).to_owned()).collect();
        let Some(remote) = self.push_remote(&no_hooks, &branch_ref, &remotes)? else { return kept(None, KeptReason::NoRemote) };
        if let Some(default_remote) = self.default_branch_remote(&no_hooks, &remotes, &remote, branch)? { return kept(None, KeptReason::DefaultBranch(default_remote)) }
        let tracking_ref = remotes.contains(&remote).then(|| remote_ref(&remote, branch));
        let is_tracked = tracking_ref.as_deref().is_some_and(|tracking_ref| {
            let mut merge_base = without_hooks(&no_hooks, &["--no-lazy-fetch", "merge-base", "--is-ancestor", &tip]);
            merge_base.push(tracking_ref);
            git(&self.path, &merge_base).is_ok()
        });
        let is_on_remote = is_tracked && {
            progress(&format!("checking {}…", remote.display()));
            match self.is_on_remote(&no_hooks, &remote, &branch_ref, &tip, deadline) {
                Ok(is_on_remote) => is_on_remote,
                Err(reason) => return kept(None, reason),
            }
        };
        if !is_on_remote {
            progress(&format!("pushing {branch} to {}…", remote.display()));
            if let Err(reason) = self.push_branch(&remote, branch, &tip, deadline) { return kept(None, reason) }
        }
        let pushed_to = (!is_on_remote).then(|| remote.clone());
        if let Some(wt) = Worktree::list(Some(&self.path)).unwrap_or_default().into_iter().find(|wt| wt.branch.as_deref() == Some(branch)) {
            return kept(pushed_to, KeptReason::CheckedOut(wt.path))
        }
        if let Err(error) = self.delete_offloaded(&no_hooks, &branch_ref, &tip, tracking_ref.as_deref()).map_err(Box::new) {
            let reason = if is_on_remote { KeptReason::DeleteFailed { remote, error } } else { KeptReason::DeleteAfterPushFailed { remote, error } };
            return kept(pushed_to, reason)
        }
        Ok(Some(Offload::Deleted { remote, is_pushed: !is_on_remote }))
    }

    fn push_remote(&self, no_hooks: &[OsString], branch_ref: &str, remotes: &[OsString]) -> Result<Option<OsString>, WorktreeErr> {
        let out = git(&self.path, &without_hooks(no_hooks, &["for-each-ref", "--format=%(push:remotename)", branch_ref]))?;
        let remote = out.strip_suffix(b"\n").unwrap_or(&out);
        if !remote.is_empty() && remote != b"." { return Ok(Some(OsStr::from_bytes(remote).to_owned())) }
        let origin = OsString::from("origin");
        Ok(remotes.contains(&origin).then_some(origin))
    }

    fn default_branch_remote(&self, no_hooks: &[OsString], remotes: &[OsString], push_remote: &OsStr, branch: &str) -> Result<Option<OsString>, WorktreeErr> {
        let mut is_any_head = false;
        for remote in remotes {
            let head_ref = remote_ref(remote, "HEAD");
            let mut symbolic_ref = without_hooks(no_hooks, &["symbolic-ref", "-q"]);
            symbolic_ref.push(&head_ref);
            let head = Command::new("git").current_dir(&self.path).env("WF_HOOK_OFF", "false").env_remove("GIT_CONFIG")
                .args(symbolic_ref)
                .output().map_err(|_| WorktreeErr::GitError)?;
            match head.status.code() {
                Some(0) => is_any_head = true,
                Some(1) => continue,
                _ if !self.is_broken_ref(no_hooks, &head_ref)? => continue,
                _ => return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&head.stderr).trim().to_owned())),
            }
            let target = head.stdout.strip_suffix(b"\n").unwrap_or(&head.stdout);
            if target == remote_ref(remote, branch).as_bytes() { return Ok(Some(remote.clone())) }
        }
        Ok((!is_any_head && (branch == "main" || branch == "master")).then(|| push_remote.to_owned()))
    }

    fn is_broken_ref(&self, no_hooks: &[OsString], refname: &OsStr) -> Result<bool, WorktreeErr> {
        let listing = Command::new("git").current_dir(&self.path).env("WF_HOOK_OFF", "false").env("LC_ALL", "C").env_remove("GIT_CONFIG")
            .args(without_hooks(no_hooks, &["for-each-ref", "--format=%(refname)", "refs/remotes/"]))
            .output().map_err(|_| WorktreeErr::GitError)?;
        if !listing.status.success() { return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&listing.stderr).trim().to_owned())) }
        let warning = [b"warning: ignoring broken ref ".as_slice(), refname.as_bytes()].concat();
        Ok(listing.stderr.split(|b| *b == b'\n').any(|line| line == warning))
    }

    fn is_on_remote(&self, no_hooks: &[OsString], remote: &OsStr, branch_ref: &str, tip: &str, deadline: Instant) -> Result<bool, KeptReason> {
        let mut ls_remote = Command::new("git");
        ls_remote.current_dir(&self.path).env_remove("GIT_CONFIG").args(no_hooks).args(["ls-remote", "--"]).arg(remote).arg(branch_ref);
        let listed = match run_with_deadline(ls_remote, deadline.saturating_duration_since(Instant::now())) {
            Ok(listed) => listed,
            Err(RunErr::TimedOut) => return Err(KeptReason::RemoteTimedOut(remote.to_owned())),
            Err(RunErr::Io(_)) => return Ok(false),
        };
        let suffix = format!("\t{branch_ref}");
        let server_tip = listed.status.success().then(|| String::from_utf8_lossy(&listed.stdout).lines().find_map(|line| line.strip_suffix(&suffix).map(str::to_owned))).flatten();
        Ok(server_tip.is_some_and(|server_tip| git(&self.path, &without_hooks(no_hooks, &["--no-lazy-fetch", "merge-base", "--is-ancestor", tip, &server_tip])).is_ok()))
    }

    fn push_branch(&self, remote: &OsStr, branch: &str, tip: &str, deadline: Instant) -> Result<(), KeptReason> {
        let mut push = Command::new("git");
        push.current_dir(&self.path).env_remove("GIT_CONFIG").args(["push", "--porcelain", "--recurse-submodules=no", "--no-follow-tags", "--"]).arg(remote).arg(format!("{tip}:refs/heads/{branch}"));
        let out = run_with_deadline(push, deadline.saturating_duration_since(Instant::now())).map_err(|e| match e {
            RunErr::TimedOut => KeptReason::RemoteTimedOut(remote.to_owned()),
            RunErr::Io(e) => KeptReason::PushFailed { remote: remote.to_owned(), reason: e.to_string() },
        })?;
        if out.status.success() { return Ok(()) }
        let is_rejected = String::from_utf8_lossy(&out.stdout).lines().any(|line| line.starts_with('!') && (line.ends_with("(non-fast-forward)") || line.ends_with("(fetch first)")));
        if is_rejected { return Err(KeptReason::Diverged { remote: remote.to_owned(), branch: branch.to_owned() }) }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let reason = stderr.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("git push failed").to_owned();
        Err(KeptReason::PushFailed { remote: remote.to_owned(), reason })
    }

    fn delete_offloaded(&self, no_hooks: &[OsString], branch_ref: &str, tip: &str, tracking_ref: Option<&OsStr>) -> Result<(), WorktreeErr> {
        let current = git(&self.path, &without_hooks(no_hooks, &["rev-parse", "--verify", "-q", branch_ref]))?;
        if current.trim_ascii_end() != tip.as_bytes() { return Err(WorktreeErr::BranchMoved(branch_ref.to_owned())) }
        let present_tracking_ref = tracking_ref.filter(|tracking_ref| {
            let mut rev_parse = without_hooks(no_hooks, &["rev-parse", "--verify", "-q"]);
            rev_parse.push(tracking_ref);
            git(&self.path, &rev_parse).is_ok()
        });
        if let Some(tracking_ref) = present_tracking_ref {
            let mut update_ref = without_hooks(no_hooks, &["update-ref", "-d"]);
            update_ref.push(tracking_ref);
            git(&self.path, &update_ref)?;
        }
        let branch = branch_ref.trim_start_matches("refs/heads/");
        git(&self.path, &without_hooks(no_hooks, &["--no-lazy-fetch", "branch", "-D", branch]))?;
        Ok(())
    }

    fn plan_nested_checkpoint(&self, main: &Worktree, dir: &Path) -> Result<Option<NestedCheckpointPlan>, WorktreeErr> {
        let relative = dir.strip_prefix(&self.path).map_err(|_| WorktreeErr::InvalidPath)?.to_path_buf();
        let matching = main.path.join(&relative);
        if !is_toplevel(dir) || is_linked_worktree(dir)? {
            return Err(WorktreeErr::NestedRepository { path: self.path.clone(), nested: dir.to_path_buf() })
        }
        let no_hooks = no_hooks(dir)?;
        let head = git(dir, &without_hooks(&no_hooks, &["rev-parse", "--verify", "-q", "HEAD"])).ok();
        let head = head.map(String::from_utf8).transpose().map_err(|_| WorktreeErr::DecodeError)?.map(|head| head.trim_end().to_owned());
        if head.is_none() && !is_ignored_by_containing_repository(dir) {
            return Err(WorktreeErr::NestedRepository { path: self.path.clone(), nested: dir.to_path_buf() })
        }
        let is_behind_symlink = relative.ancestors()
            .filter(|folder| !folder.as_os_str().is_empty())
            .any(|folder| std::fs::symlink_metadata(main.path.join(folder)).is_ok_and(|m| m.is_symlink()));
        let is_main_repository = common_dir_identity(&matching).is_some_and(|identity| Some(identity) == common_dir_identity(&main.path));
        let repo = Worktree::new(dir.to_path_buf(), None, false, false);
        if is_behind_symlink || !is_toplevel(&matching) || is_main_repository {
            if repo.is_clean_and_held_by_remote_tracking_refs(&no_hooks, head.as_deref()) { return Ok(None) }
            return Err(WorktreeErr::NoMatchingRepository { path: self.path.clone(), nested: dir.to_path_buf(), matching })
        }
        if std::fs::symlink_metadata(dir.join(git_path(dir, "index.lock")?)).is_ok() {
            return Err(WorktreeErr::IndexLocked(dir.to_path_buf()))
        }
        repo.refuse_operation_in_progress()?;
        let head_ref = git(dir, &without_hooks(&no_hooks, &["symbolic-ref", "-q", "HEAD"])).ok();
        let head_ref = head_ref.as_deref().map(<[u8]>::trim_ascii_end);
        let refs = git(dir, &without_hooks(&no_hooks, &["for-each-ref", "--format=%(objectname) %(refname)"]))?;
        let mut tips: Vec<(&[u8], Vec<u8>)> = refs.split(|b| *b == b'\n')
            .filter_map(|line| line.iter().position(|b| *b == b' ').map(|space| (&line[..space], line[space + 1..].to_vec())))
            .filter(|(_, refname)| !refname.starts_with(b"refs/remotes/") && Some(refname.as_slice()) != head_ref)
            .collect();
        let is_stash_present = tips.iter().any(|(_, refname)| refname == b"refs/stash");
        let stashes = if is_stash_present { git(dir, &without_hooks(&no_hooks, &["rev-list", "-g", "refs/stash"]))? } else { Vec::new() };
        tips.extend(stashes.split(|b| *b == b'\n').filter(|sha| !sha.is_empty()).enumerate().map(|(index, sha)| (sha, format!("refs/stash@{{{index}}}").into_bytes())));
        let mut objects: Vec<&[u8]> = tips.iter().map(|(sha, _)| *sha).collect();
        objects.extend(head.as_deref().map(str::as_bytes));
        let mut is_present = is_each_in_repository(&matching, &objects)?.into_iter();
        for (_, refname) in &tips {
            if is_present.next() != Some(true) {
                if repo.is_clean_and_held_by_remote_tracking_refs(&no_hooks, head.as_deref()) { return Ok(None) }
                return Err(WorktreeErr::NestedReferenceMissing { nested: dir.to_path_buf(), reference: String::from_utf8_lossy(refname).into_owned(), matching })
            }
        }
        let is_head_in_matching = is_present.next() == Some(true);
        let matching_no_hooks = crate::no_hooks(&matching)?;
        Ok(Some(NestedCheckpointPlan { repo, relative, matching, no_hooks, matching_no_hooks, head, is_head_in_matching }))
    }

    fn is_clean_and_held_by_remote_tracking_refs(&self, no_hooks: &[OsString], head: Option<&str>) -> bool {
        let Some(head) = head else { return false };
        let is_index_locked = git_path(&self.path, "index.lock").map_or(true, |lock| std::fs::symlink_metadata(self.path.join(lock)).is_ok());
        if is_index_locked || self.refuse_operation_in_progress().is_err() { return false }
        let Ok(refs) = git(&self.path, &without_hooks(no_hooks, &["for-each-ref", "--format=%(objectname) %(refname)"])) else { return false };
        let mut commits: Vec<&[u8]> = refs.split(|b| *b == b'\n')
            .filter_map(|line| line.iter().position(|b| *b == b' ').map(|space| (&line[..space], &line[space + 1..])))
            .filter(|(_, refname)| !refname.starts_with(b"refs/remotes/") && !refname.starts_with(b"refs/tags/"))
            .map(|(sha, _)| sha)
            .collect();
        commits.push(head.as_bytes());
        let rev_list = without_hooks(no_hooks, &["--no-lazy-fetch", "rev-list", "--not", "--remotes", "--stdin"]);
        let is_held = git_with_stdin(&self.path, None, &rev_list, &commits, b'\n').is_ok_and(|unheld| unheld.is_empty());
        is_held && matches!(self.checkpoint(no_hooks), Ok(None))
    }

    pub fn first_with_uncommitted_work(&self) -> Result<Option<PathBuf>, WorktreeErr> {
        let (repositories, _) = self.nested_repositories()?;
        for repo in std::iter::once(&self.path).chain(&repositories) {
            if !git(repo, &["--no-optional-locks", "status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=none"])?.is_empty() { return Ok(Some(repo.clone())) }
        }
        Ok(None)
    }

    fn nested_repositories(&self) -> Result<(Vec<PathBuf>, Vec<PathBuf>), WorktreeErr> {
        let device = std::fs::metadata(&self.path).map_err(|e| WorktreeErr::Unreadable { path: self.path.clone(), source: e })?.dev();
        let mut repositories = Vec::new();
        find_git_entries(&self.path, device, true, &mut repositories)?;
        let mut found = Vec::new();
        let is_index_missing = std::fs::symlink_metadata(self.path.join(git_path(&self.path, "index")?)).is_err();
        let entries = if !is_index_missing {
            git(&self.path, &["ls-files", "-s", "-z"])?
        } else if git(&self.path, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok() {
            git(&self.path, &["ls-tree", "-r", "-z", "HEAD"])?
        } else {
            Vec::new()
        };
        for (_, gitlink) in index_entries(&entries).filter(|(meta, _)| meta.starts_with(b"160000 ")) {
            let relative = Path::new(OsStr::from_bytes(gitlink));
            let is_behind_symlink = relative.ancestors()
                .skip(1)
                .filter(|folder| !folder.as_os_str().is_empty())
                .any(|folder| std::fs::symlink_metadata(self.path.join(folder)).is_ok_and(|m| m.is_symlink()));
            if is_behind_symlink { continue }
            let dir = self.path.join(relative);
            if repositories.contains(&dir) || !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) { continue }
            if !is_empty_except_ds_store(&dir)? { found.push(dir) }
        }
        let modules = self.path.join(git_path(&self.path, "modules")?);
        if std::fs::symlink_metadata(&modules).is_ok() && !is_every_module_checked_out(&modules, &repositories)? { found.push(modules) }
        Ok((repositories, found))
    }

    fn remove(&self, main: &Worktree) -> Result<(), WorktreeErr> {
        make_dirs_owner_writable(&self.path);
        let out = Command::new("git")
            .current_dir(&main.path)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output()
            .map_err(|_| WorktreeErr::GitError)?;
        if !out.status.success() && Worktree::list(Some(&main.path))?.iter().any(|wt| wt.path == self.path) {
            return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&out.stderr).trim().to_owned()))
        }
        if std::fs::symlink_metadata(&self.path).is_ok() {
            std::fs::remove_dir_all(&self.path).map_err(|e| WorktreeErr::RemoveFailed { path: self.path.clone(), source: e })?;
        }
        Ok(())
    }

    fn refuse_operation_in_progress(&self) -> Result<(), WorktreeErr> {
        let operations = [
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("BISECT_LOG", "bisect"),
        ];
        for (name, operation) in operations {
            if std::fs::symlink_metadata(self.path.join(git_path(&self.path, name)?)).is_ok() {
                return Err(WorktreeErr::OperationInProgress { path: self.path.clone(), operation })
            }
        }
        Ok(())
    }

    fn checkpoint(&self, no_hooks: &[OsString]) -> Result<Option<Checkpoint>, WorktreeErr> {
        let index = self.path.join(git_path(&self.path, "index")?);
        let checkpoint_index = self.path.join(git_path(&self.path, "wf-checkpoint-index")?);
        let _ = std::fs::remove_file(&checkpoint_index);
        let is_index_missing = std::fs::symlink_metadata(&index).is_err();
        let copied = if is_index_missing {
            Ok(())
        } else {
            std::fs::copy(&index, &checkpoint_index).map(|_| ()).map_err(|e| WorktreeErr::CopyFailed { path: index, source: e })
        };
        let checkpoint = copied.and_then(|_| self.commit_checkpoint(&checkpoint_index, is_index_missing, no_hooks));
        let _ = std::fs::remove_file(&checkpoint_index);
        checkpoint
    }

    fn commit_checkpoint(&self, checkpoint_index: &Path, is_index_missing: bool, no_hooks: &[OsString]) -> Result<Option<Checkpoint>, WorktreeErr> {
        let index = Some(checkpoint_index);
        let head = git(&self.path, &without_hooks(no_hooks, &["rev-parse", "--verify", "-q", "HEAD"])).ok();
        let head = head.map(String::from_utf8).transpose().map_err(|_| WorktreeErr::DecodeError)?;
        let head = head.as_deref().map(str::trim_end);
        if is_index_missing && let Some(head) = head {
            git_with_stdin(&self.path, index, &without_hooks(no_hooks, &["read-tree", head]), &[], b'\0')?;
        }
        let flagged_entries = git(&self.path, &without_hooks(no_hooks, &["ls-files", "-v", "-z"]))?;
        let flagged: Vec<&[u8]> = flagged_entries.split(|b| *b == 0)
            .filter_map(|entry| entry.split_first())
            .filter(|(tag, _)| tag.is_ascii_lowercase() || **tag == b'S')
            .filter_map(|(tag, rest)| Some((tag, rest.strip_prefix(b" ")?)))
            .filter(|(tag, path)| !tag.eq_ignore_ascii_case(&b's') || std::fs::symlink_metadata(self.path.join(OsStr::from_bytes(path))).is_ok())
            .map(|(_, path)| path)
            .collect();
        let flagged_files: Vec<&[u8]> = flagged.iter()
            .copied()
            .filter(|path| std::fs::symlink_metadata(self.path.join(OsStr::from_bytes(path))).is_ok_and(|m| !m.is_dir()))
            .collect();
        if !flagged.is_empty() {
            git_with_stdin(&self.path, index, &without_hooks(no_hooks, &["update-index", "--force-remove", "-z", "--stdin"]), &flagged, b'\0')?;
        }
        if !flagged_files.is_empty() {
            git_with_stdin(&self.path, index, &without_hooks(no_hooks, &["update-index", "--add", "-z", "--stdin"]), &flagged_files, b'\0')?;
        }
        let add = if is_index_missing { ["add", "--ignore-removal", "--sparse", "."].as_slice() } else { ["add", "-A", "--sparse"].as_slice() };
        git_with_stdin(&self.path, index, &without_hooks(no_hooks, add), &[], b'\0')?;
        let tree = git_with_stdin(&self.path, index, &without_hooks(no_hooks, &["write-tree"]), &[], b'\0')?;
        let tree = String::from_utf8(tree).map_err(|_| WorktreeErr::DecodeError)?;
        let tree = tree.trim_end();
        let head_tree = match head {
            Some(head) => git(&self.path, &without_hooks(no_hooks, &["rev-parse", &format!("{head}^{{tree}}")]))?,
            None => git(&self.path, &without_hooks(no_hooks, &["hash-object", "-t", "tree", "/dev/null"]))?,
        };
        if head_tree.trim_ascii_end() == tree.as_bytes() { return Ok(None) }
        let mut commit_tree = vec!["commit-tree", tree];
        if let Some(head) = head {
            commit_tree.extend(["-p", head]);
        }
        commit_tree.extend(["-m", CHECKPOINT_MESSAGE]);
        let commit = git(&self.path, &without_hooks(no_hooks, &commit_tree))?;
        let commit = String::from_utf8(commit).map_err(|_| WorktreeErr::DecodeError)?;
        Ok(Some(Checkpoint { commit: commit.trim_end().to_owned(), head: head.map(str::to_owned) }))
    }

    fn remove_empty_worktree_folders(&self, target: &Path, wts: &[Worktree]) {
        let mut nested = self.nested(wts);
        nested.push(target);
        for relative in nested.iter().filter_map(|path| path.strip_prefix(&self.path).ok()) {
            for folder in relative.ancestors().skip(1).take_while(|folder| !folder.as_os_str().is_empty()) {
                if std::fs::remove_dir(target.join(folder)).is_err() { break }
            }
        }
    }

    fn nested<'a>(&self, wts: &'a [Worktree]) -> Vec<&'a Path> {
        wts.iter()
            .map(|wt| wt.path.as_path())
            .filter(|path| path.starts_with(&self.path) && *path != self.path)
            .collect()
    }

    fn replicate(&self, target: &Path, wts: &[Worktree]) -> Result<bool, WorktreeErr> {
        let wf_ignore = WfIgnore::load(&self.path)?;
        let ls_files = git(&self.path, &["ls-files", "-s", "-z"])?;
        let submodules: Vec<&Path> = index_entries(&ls_files)
            .filter(|(meta, _)| meta.starts_with(b"160000 "))
            .map(|(_, path)| Path::new(OsStr::from_bytes(path)))
            .collect();
        let submodule_sources: Vec<PathBuf> = submodules.iter().map(|rel| self.path.join(rel)).collect();
        let mut nested = self.nested(wts);
        nested.push(target);
        nested.extend(submodule_sources.iter().map(PathBuf::as_path));
        let mut is_cloned = true;
        replicate_dir(&self.path, target, &wf_ignore, &nested, true, &mut is_cloned)?;
        for (rel, src) in submodules.iter().zip(&submodule_sources) {
            if !src.is_dir() { continue }
            let dst = target.join(rel);
            create_dir_all(&dst).map_err(|e| WorktreeErr::CopyFailed { path: dst, source: e })?;
        }
        let source_index = self.path.join(git_path(&self.path, "index")?);
        let target_index = target.join(git_path(target, "index")?);
        std::fs::copy(&source_index, &target_index).map_err(|e| WorktreeErr::CopyFailed { path: source_index, source: e })?;
        let shared_index = git(&self.path, &["rev-parse", "--shared-index-path"])?;
        let shared_index = Path::new(OsStr::from_bytes(shared_index.trim_ascii_end()));
        if let Some(name) = shared_index.file_name() {
            let source_shared_index = self.path.join(shared_index);
            std::fs::copy(&source_shared_index, target_index.with_file_name(name)).map_err(|e| WorktreeErr::CopyFailed { path: source_shared_index, source: e })?;
        }
        git(target, &["update-index", "-q", "--refresh"])?;
        Ok(is_cloned)
    }

    fn check_out_branch(&self, target: &Path, wts: &[Worktree]) -> Result<bool, WorktreeErr> {
        let wf_ignore = WfIgnore::load(&self.path)?;
        let mut nested = self.nested(wts);
        nested.push(target);
        git(target, &["read-tree", "HEAD"])?;
        git(target, &["read-tree", "-m", "-u", "HEAD"])?;
        let target_index = git(target, &["ls-files", "-s", "-v", "-z"])?;
        let source_index = git(&self.path, &["ls-files", "-s", "-v", "-z"])?;
        let source_edits = git(&self.path, &["diff", "--name-only", "-z"])?;
        let source_entries: HashMap<&[u8], &[u8]> = index_entries(&source_index).map(|(meta, path)| (path, meta)).collect();
        let edited: HashSet<&[u8]> = source_edits.split(|b| *b == 0).filter(|p| !p.is_empty()).collect();
        let (clonable, mut from_git) = split_clonable(index_entries(&target_index), &source_entries, &edited);
        let target_attributes = git_with_stdin(target, None, &[["check-attr", "--cached", "-z", "--stdin"].as_slice(), &CHECKOUT_ATTRIBUTES].concat(), &clonable, b'\0')?;
        let target_fields: Vec<&[u8]> = target_attributes.split(|b| *b == 0).collect();
        let mut target_records = target_fields.as_chunks::<{ 3 * CHECKOUT_ATTRIBUTES.len() }>().0.iter();
        let is_autocrlf = git(target, &["config", "--type=bool", "--get", "core.autocrlf"]).is_ok_and(|out| out.trim_ascii_end() == b"true");
        let is_core_eol_crlf = git(target, &["config", "--get", "core.eol"]).is_ok_and(|out| out.trim_ascii_end().eq_ignore_ascii_case(b"crlf"));
        let is_crlf_config = is_autocrlf || is_core_eol_crlf;
        let (hashable, unhashable): (Vec<&[u8]>, Vec<&[u8]>) = clonable.into_iter().partition(|path| {
            let Some(record) = target_records.next() else { return false };
            let attributes = record.as_chunks::<3>().0;
            let is_eol_lf = attributes.iter().any(|[_, attribute, value]| *attribute == b"eol" && *value == b"lf");
            let is_written_unchanged = attributes.iter().all(|[record_path, attribute, value]| {
                record_path == path
                    && match (*attribute, *value) {
                        (b"filter" | b"ident" | b"working-tree-encoding" | b"crlf", b"unspecified" | b"unset") | (b"eol", b"unspecified" | b"lf") => true,
                        (b"text", text) => text == b"unset" || is_eol_lf || !is_crlf_config,
                        _ => false,
                    }
            });
            let is_regular_file = source_entries.get(path).is_some_and(|meta| !meta.starts_with(b"H 120000 "));
            let is_line_safe = !path.contains(&b'\n') && !path.ends_with(b"\r") && !path.starts_with(b"\"");
            is_written_unchanged && is_regular_file && is_line_safe
        });
        from_git.extend(unhashable);
        let source_hashes = git_with_stdin(&self.path, None, &["hash-object", "--no-filters", "--stdin-paths"], &hashable, b'\n')?;
        let mut source_hashes = source_hashes.split(|b| *b == b'\n');
        let (clonable, changed): (Vec<&[u8]>, Vec<&[u8]>) = hashable.into_iter().partition(|path| {
            let source_hash = source_hashes.next();
            let target_hash = source_entries.get(path).and_then(|meta| meta.split(|b| *b == b' ').nth(2));
            source_hash.is_some() && source_hash == target_hash
        });
        from_git.extend(changed);
        let mut is_cloned = true;

        let mut made_dirs: HashSet<PathBuf> = HashSet::new();
        for path in clonable {
            let rel = Path::new(OsStr::from_bytes(path));
            let dst = target.join(rel);
            if let Some(parent) = dst.parent()
                && !made_dirs.contains(parent)
            {
                create_dir_all(parent).map_err(|e| WorktreeErr::CopyFailed { path: parent.to_path_buf(), source: e })?;
                made_dirs.insert(parent.to_path_buf());
            }
            match clone_file(&self.path.join(rel), &dst) {
                Ok(()) => {}
                Err(e) if is_clone_unsupported(&e) => {
                    is_cloned = false;
                    from_git.push(path);
                }
                Err(e) => return Err(WorktreeErr::CopyFailed { path: dst, source: e }),
            }
        }

        if !from_git.is_empty() {
            git_with_stdin(target, None, &["checkout-index", "-f", "-z", "--stdin"], &from_git, b'\0')?;
        }
        git(target, &["update-index", "-q", "--refresh"])?;

        let untracked = git(&self.path, &["ls-files", "--others", "--directory", "-z"])?;
        for path in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let rel = Path::new(OsStr::from_bytes(path.strip_suffix(b"/").unwrap_or(path)));
            let src = self.path.join(rel);
            let file_type = std::fs::symlink_metadata(&src).map_err(|e| WorktreeErr::CopyFailed { path: src.clone(), source: e })?.file_type();
            if wf_ignore.matcher.matched_path_or_any_parents(&src, file_type.is_dir()).is_ignore() || nested.iter().any(|wt| src.starts_with(wt)) { continue }
            let is_parent_blocked = rel.ancestors()
                .skip(1)
                .filter(|ancestor| !ancestor.as_os_str().is_empty())
                .any(|ancestor| std::fs::symlink_metadata(target.join(ancestor)).is_ok_and(|m| !m.is_dir()));
            if is_parent_blocked { continue }
            let dst = target.join(rel);
            if let Some(parent) = dst.parent() {
                create_dir_all(parent).map_err(|e| WorktreeErr::CopyFailed { path: parent.to_path_buf(), source: e })?;
            }
            replicate_entry(&src, &dst, file_type, &wf_ignore, &nested, &mut is_cloned)?;
        }
        Ok(is_cloned)
    }
}

fn changed_paths(checkout: &Path) -> Result<Vec<String>, WorktreeErr> {
    let status = git(checkout, &["status", "--porcelain", "-z", "--no-renames", "--untracked-files=normal", "--ignore-submodules=all"])?;
    Ok(status.split(|b| *b == 0)
        .filter_map(|entry| entry.get(3..))
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

fn discard_changes(checkout: &Path) -> Result<Vec<String>, WorktreeErr> {
    let changed = changed_paths(checkout)?;
    if changed.is_empty() { return Ok(changed) }
    make_checkout_dirs_owner_writable(checkout);
    if git(checkout, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok() {
        git(checkout, &["reset", "-q", "--hard", "HEAD"])?;
    }
    git(checkout, &["clean", "-q", "-ffd"])?;
    let left = changed_paths(checkout)?;
    Ok(changed.into_iter().filter(|path| !left.contains(path)).collect())
}

fn make_checkout_dirs_owner_writable(dir: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(dir) else { return };
    if !metadata.is_dir() { return }
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name() != ".git" && entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            make_checkout_dirs_owner_writable(&entry.path());
        }
    }
}

fn replicate_dir(src_dir: &Path, dst_dir: &Path, wf_ignore: &WfIgnore, nested: &[&Path], is_root: bool, is_cloned: &mut bool) -> Result<(), WorktreeErr> {
    let copy_failed = |path: &Path, e: std::io::Error| WorktreeErr::CopyFailed { path: path.to_path_buf(), source: e };
    for entry in std::fs::read_dir(src_dir).map_err(|e| copy_failed(src_dir, e))? {
        let entry = entry.map_err(|e| copy_failed(src_dir, e))?;
        let src = entry.path();
        if is_root && entry.file_name() == ".git" { continue }
        let file_type = entry.file_type().map_err(|e| copy_failed(&src, e))?;
        if wf_ignore.matcher.matched(&src, file_type.is_dir()).is_ignore() || nested.contains(&src.as_path()) { continue }
        replicate_entry(&src, &dst_dir.join(entry.file_name()), file_type, wf_ignore, nested, is_cloned)?;
    }
    Ok(())
}

fn replicate_entry(src: &Path, dst: &Path, file_type: FileType, wf_ignore: &WfIgnore, nested: &[&Path], is_cloned: &mut bool) -> Result<(), WorktreeErr> {
    let copy_failed = |path: &Path, e: std::io::Error| WorktreeErr::CopyFailed { path: path.to_path_buf(), source: e };
    if file_type.is_dir() {
        let is_whole_clonable = !nested.iter().any(|path| path.starts_with(src)) && !wf_ignore.may_match_below(src);
        if is_whole_clonable {
            match clone_file(src, dst) {
                Ok(()) => return Ok(()),
                Err(e) if is_clone_unsupported(&e) => *is_cloned = false,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) if std::fs::symlink_metadata(dst).is_ok() => return Err(copy_failed(dst, e)),
                Err(_) => {}
            }
        }
        let is_created = match std::fs::create_dir(dst) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists && std::fs::symlink_metadata(dst).is_ok_and(|m| m.is_dir()) => false,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(()),
            Err(e) => return Err(copy_failed(dst, e)),
        };
        replicate_dir(src, dst, wf_ignore, nested, false, is_cloned)?;
        if is_created {
            let permissions = std::fs::symlink_metadata(src).map_err(|e| copy_failed(src, e))?.permissions();
            std::fs::set_permissions(dst, permissions).map_err(|e| copy_failed(dst, e))?;
        }
    } else if file_type.is_file() || file_type.is_symlink() {
        match clone_file(src, dst) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) if is_clone_unsupported(&e) => {
                *is_cloned = false;
                if std::fs::symlink_metadata(dst).is_ok() { return Ok(()) }
                let copied = if file_type.is_symlink() {
                    std::fs::read_link(src).and_then(|link| std::os::unix::fs::symlink(link, dst))
                } else {
                    std::fs::copy(src, dst).map(|_| ())
                };
                copied.map_err(|e| copy_failed(dst, e))?;
            }
            Err(e) => return Err(copy_failed(dst, e)),
        }
    } else if file_type.is_fifo() {
        let _ = make_fifo(src, dst);
    }
    Ok(())
}

fn is_every_module_checked_out(modules: &Path, repositories: &[PathBuf]) -> Result<bool, WorktreeErr> {
    let mut module_git_dirs = Vec::new();
    find_module_git_dirs(modules, &mut module_git_dirs)?;
    let used: HashSet<(u64, u64)> = repositories.iter()
        .filter_map(|dir| git(dir, &["rev-parse", "--absolute-git-dir"]).ok())
        .filter_map(|git_dir| std::fs::metadata(OsStr::from_bytes(git_dir.trim_ascii_end())).ok())
        .map(|m| (m.dev(), m.ino()))
        .collect();
    Ok(!module_git_dirs.is_empty() && module_git_dirs.iter().all(|dir| std::fs::metadata(dir).is_ok_and(|m| used.contains(&(m.dev(), m.ino())))))
}

fn find_module_git_dirs(dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), WorktreeErr> {
    let unreadable = |e: std::io::Error| WorktreeErr::Unreadable { path: dir.to_path_buf(), source: e };
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        if !entry.file_type().map_err(unreadable)?.is_dir() { continue }
        let path = entry.path();
        let is_git_dir = path.join("HEAD").is_file() && path.join("objects").is_dir();
        if !is_git_dir {
            find_module_git_dirs(&path, found)?;
            continue
        }
        let inner_modules = path.join("modules");
        found.push(path);
        if inner_modules.is_dir() { find_module_git_dirs(&inner_modules, found)? }
    }
    Ok(())
}

fn is_toplevel(dir: &Path) -> bool {
    let Ok(dir_metadata) = std::fs::metadata(dir) else { return false };
    if !dir_metadata.is_dir() { return false }
    git(dir, &["rev-parse", "--show-toplevel"])
        .ok()
        .and_then(|toplevel| std::fs::metadata(OsStr::from_bytes(toplevel.trim_ascii_end())).ok())
        .is_some_and(|m| (m.dev(), m.ino()) == (dir_metadata.dev(), dir_metadata.ino()))
}

fn is_ignored_by_containing_repository(dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else { return false };
    git(parent, &[OsStr::new("check-ignore"), OsStr::new("-q"), OsStr::new("--"), name]).is_ok()
}

fn is_linked_worktree(dir: &Path) -> Result<bool, WorktreeErr> {
    let out = git(dir, &["rev-parse", "--absolute-git-dir", "--git-common-dir"])?;
    let mut lines = out.split(|b| *b == b'\n');
    let (Some(git_dir), Some(common_dir)) = (lines.next(), lines.next()) else { return Err(WorktreeErr::DecodeError) };
    let canonical = |path: PathBuf| path.canonicalize().map_err(|e| WorktreeErr::Unreadable { path, source: e });
    Ok(canonical(PathBuf::from(OsStr::from_bytes(git_dir)))? != canonical(dir.join(OsStr::from_bytes(common_dir)))?)
}

fn common_dir_identity(dir: &Path) -> Option<(u64, u64)> {
    let common_dir = git(dir, &["rev-parse", "--git-common-dir"]).ok()?;
    let m = std::fs::metadata(dir.join(OsStr::from_bytes(common_dir.trim_ascii_end()))).ok()?;
    Some((m.dev(), m.ino()))
}

fn is_each_in_repository(repo: &Path, objects: &[&[u8]]) -> Result<Vec<bool>, WorktreeErr> {
    let types = git_with_stdin(repo, None, &["--no-lazy-fetch", "cat-file", "--batch-check=%(objecttype)"], objects, b'\n')?;
    let commits: Vec<&[u8]> = objects.iter().zip(types.split(|b| *b == b'\n')).filter(|(_, kind)| *kind == b"commit").map(|(sha, _)| *sha).collect();
    let unreachable = git_with_stdin(repo, None, &["--no-lazy-fetch", "rev-list", "--not", "--all", "--stdin"], &commits, b'\n').ok();
    let unreachable: Option<HashSet<&[u8]>> = unreachable.as_deref().map(|out| out.split(|b| *b == b'\n').collect());
    let ref_objects = git(repo, &["for-each-ref", "--format=%(objectname)"])?;
    let ref_objects: HashSet<&[u8]> = ref_objects.split(|b| *b == b'\n').collect();
    Ok(objects.iter().map(|sha| {
        let is_reachable_commit = commits.contains(sha) && unreachable.as_ref().is_some_and(|unreachable| !unreachable.contains(sha));
        is_reachable_commit || ref_objects.contains(sha)
    }).collect())
}

fn hook_off_args(dir: &Path) -> Result<Vec<Vec<u8>>, WorktreeErr> {
    let config_keys = git(dir, &["config", "-z", "--list", "--name-only"])?;
    let hook_names: HashSet<&[u8]> = config_keys.split(|b| *b == 0)
        .filter_map(|key| key.strip_prefix(b"hook."))
        .map(|rest| rest.iter().rposition(|b| *b == b'.').map_or(b"".as_slice(), |dot| &rest[..dot]))
        .collect();
    Ok(hook_names.into_iter().map(|name| [b"--config-env=hook.", name, b".enabled=WF_HOOK_OFF"].concat()).collect())
}

fn no_hooks(dir: &Path) -> Result<Vec<OsString>, WorktreeErr> {
    let mut no_hooks: Vec<OsString> = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"].map(OsString::from).to_vec();
    no_hooks.extend(hook_off_args(dir)?.into_iter().map(OsString::from_vec));
    Ok(no_hooks)
}

fn short_sha(dir: &Path, no_hooks: &[OsString], commit: &str) -> Result<String, WorktreeErr> {
    let sha = git(dir, &without_hooks(no_hooks, &["rev-parse", "--short", commit]))?;
    let sha = String::from_utf8(sha).map_err(|_| WorktreeErr::DecodeError)?;
    Ok(sha.trim_end().to_owned())
}

fn find_git_entries(dir: &Path, device: u64, is_root: bool, found: &mut Vec<PathBuf>) -> Result<(), WorktreeErr> {
    let unreadable = |e: std::io::Error| WorktreeErr::Unreadable { path: dir.to_path_buf(), source: e };
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        if entry.file_name().as_bytes().eq_ignore_ascii_case(b".git") {
            if !is_root { found.push(dir.to_path_buf()) }
            continue
        }
        if !entry.file_type().map_err(unreadable)?.is_dir() { continue }
        let path = entry.path();
        if entry.metadata().map_err(unreadable)?.dev() != device { return Err(WorktreeErr::MountedVolume(path)) }
        find_git_entries(&path, device, false, found)?;
    }
    Ok(())
}

fn is_empty_except_ds_store(dir: &Path) -> Result<bool, WorktreeErr> {
    let unreadable = |e: std::io::Error| WorktreeErr::Unreadable { path: dir.to_path_buf(), source: e };
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let file_type = entry.file_type().map_err(unreadable)?;
        let is_named_ds_store = entry.file_name().as_bytes() == b".DS_Store";
        if is_named_ds_store && file_type.is_file() { continue }
        if is_named_ds_store || !file_type.is_dir() || !is_empty_except_ds_store(&entry.path())? { return Ok(false) }
    }
    Ok(true)
}

#[derive(Error, Debug)]
#[error("could not read {}: {source}", path.display())]
pub struct ReadErr {
    path: PathBuf,
    #[source]
    source: std::io::Error,
}

pub fn reset_index_after_checkpoint(worktree: &Path, head: Option<&str>) -> Option<String> {
    let no_hooks = no_hooks(worktree).ok()?;
    let commit_of = |name: &str| git(worktree, &without_hooks(&no_hooks, &["rev-parse", "--verify", "-q", name])).ok().and_then(|commit| String::from_utf8(commit).ok()).map(|commit| commit.trim_end().to_owned());
    let current = commit_of("HEAD")?;
    if Some(current.as_str()) == head || commit_of(&format!("{current}^")).as_deref() != head { return None }
    let message = git(worktree, &without_hooks(&no_hooks, &["--no-lazy-fetch", "log", "-1", "--no-show-signature", "--format=%B", &current])).ok()?;
    if message.trim_ascii_end() != CHECKPOINT_MESSAGE.as_bytes() { return None }
    git(worktree, &without_hooks(&no_hooks, &["reset", "-q"])).ok()?;
    short_sha(worktree, &no_hooks, &current).ok()
}

pub fn newest_change(roots: &[PathBuf], cutoff: i64, is_first_root_moved: bool) -> Result<i64, ReadErr> {
    let read_failed = |path: &Path| { let path = path.to_path_buf(); move |source| ReadErr { path, source } };
    let mut newest = i64::MIN;
    let mut folders = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let metadata = std::fs::symlink_metadata(root).map_err(read_failed(root))?;
        newest = newest.max(if is_first_root_moved && index == 0 { metadata.mtime() } else { metadata.ctime() });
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

pub fn make_dirs_owner_writable(dir: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(dir) else { return };
    if !metadata.is_dir() { return }
    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    let _ = std::fs::set_permissions(dir, permissions);
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            make_dirs_owner_writable(&entry.path());
        }
    }
}

const CHECKOUT_ATTRIBUTES: [&str; 6] = ["filter", "ident", "working-tree-encoding", "crlf", "eol", "text"];

const CLONE_NOFOLLOW: u32 = 0x0001;

fn clone_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: src and dst are NUL-terminated C strings that live until clonefile returns.
    unsafe {
        if libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) == 0 { return Ok(()) }
    }
    Err(std::io::Error::last_os_error())
}

fn make_fifo(src: &Path, dst: &Path) -> std::io::Result<()> {
    let permissions = std::fs::symlink_metadata(src)?.permissions();
    let path = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: path is a NUL-terminated C string that lives until mkfifo returns.
    if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } != 0 { return Err(std::io::Error::last_os_error()) }
    std::fs::set_permissions(dst, permissions)
}

fn is_clone_unsupported(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV))
}

fn remote_ref(remote: &OsStr, name: &str) -> OsString {
    let mut remote_ref = OsString::from("refs/remotes/");
    remote_ref.push(remote);
    remote_ref.push("/");
    remote_ref.push(name);
    remote_ref
}

fn without_hooks<'a>(no_hooks: &'a [OsString], args: &[&'a str]) -> Vec<&'a OsStr> {
    no_hooks.iter().map(OsString::as_os_str).chain(args.iter().map(|arg| OsStr::new(*arg))).collect()
}

fn git(dir: &Path, args: &[impl AsRef<OsStr>]) -> Result<Vec<u8>, WorktreeErr> {
    let out = Command::new("git").current_dir(dir).env("WF_HOOK_OFF", "false").env_remove("GIT_CONFIG").args(args).output().map_err(|_| WorktreeErr::GitError)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let message = if stderr.trim().is_empty() { stdout } else { stderr };
        return Err(WorktreeErr::GitFailed(message.trim().to_owned()))
    }
    Ok(out.stdout)
}

fn git_with_stdin(dir: &Path, index: Option<&Path>, args: &[impl AsRef<OsStr>], paths: &[&[u8]], separator: u8) -> Result<Vec<u8>, WorktreeErr> {
    let mut cmd = Command::new("git");
    cmd.env("WF_HOOK_OFF", "false").env_remove("GIT_CONFIG");
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let mut child = cmd
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| WorktreeErr::GitError)?;
    let stdin = child.stdin.take();
    let (written, out) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> std::io::Result<()> {
            let Some(mut stdin) = stdin else { return Ok(()) };
            for path in paths {
                stdin.write_all(path)?;
                stdin.write_all(&[separator])?;
            }
            Ok(())
        });
        let out = child.wait_with_output();
        (writer.join(), out)
    });
    let out = out.map_err(|_| WorktreeErr::GitError)?;
    if !out.status.success() {
        return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&out.stderr).trim().to_owned()))
    }
    written.map_err(|_| WorktreeErr::GitError)?.map_err(|_| WorktreeErr::GitError)?;
    Ok(out.stdout)
}

fn git_path(dir: &Path, name: &str) -> Result<PathBuf, WorktreeErr> {
    let out = git(dir, &["rev-parse", "--git-path", name])?;
    let path = String::from_utf8(out).map_err(|_| WorktreeErr::DecodeError)?;
    Ok(PathBuf::from(path.trim_end_matches('\n')))
}

fn index_entries(ls_files: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    ls_files.split(|b| *b == 0).filter_map(|entry| {
        let tab = entry.iter().position(|b| *b == b'\t')?;
        Some((&entry[..tab], &entry[tab + 1..]))
    })
}

fn split_clonable<'a>(
    target: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    source: &HashMap<&[u8], &[u8]>,
    edited: &HashSet<&[u8]>,
) -> (Vec<&'a [u8]>, Vec<&'a [u8]>) {
    let mut clonable = Vec::new();
    let mut from_git = Vec::new();
    for (meta, path) in target {
        if meta.starts_with(b"S ") { continue }
        let is_submodule = meta.starts_with(b"H 160000 ");
        let is_same_in_source = meta.starts_with(b"H ") && source.get(path) == Some(&meta) && !edited.contains(path);
        if is_same_in_source && !is_submodule { clonable.push(path) } else { from_git.push(path) }
    }
    (clonable, from_git)
}

#[derive(Error, Debug)]
pub enum WorktreeErr {

    #[error("{} already exists", .0.display())]
    TargetExists(PathBuf),

    #[error("{0} is already checked out at {path}", path = .1.display())]
    BranchCheckedOut(String, PathBuf),

    #[error("branch {0} already exists; --from works only for a new branch")]
    FromExistingBranch(String),

    #[error("--from {0} is not a commit, branch or tag")]
    FromNotCommit(String),

    #[error("git: {0}")]
    GitFailed(String),

    #[error("git is not installed on this system.")]
    GitDoesNotExist,

    #[error("there was an error in git.")]
    GitError,

    #[error("wf was unable to decode git command output.")]
    DecodeError,

    #[error("The path is not from a git repository.")]
    NotGitRepo,

    #[error("the path is not a valid directory")]
    InvalidPath,

    #[error("no worktree matches {0}")]
    NoWorktreeMatch(String),

    #[error("cannot close the main checkout")]
    CannotCloseMain,

    #[error("{} has a detached HEAD and uncommitted changes; check out a branch to keep them, or use --force to discard them", .0.display())]
    DetachedWithChanges(PathBuf),

    #[error("{} is xcslot build slot {number}; remove it with xcslot slots remove {number} --yes", path.display())]
    XcslotSlot { path: PathBuf, number: String },

    #[error("{} is locked; run git worktree unlock {} first", .0.display(), .0.display())]
    Locked(PathBuf),

    #[error("{} has an index.lock; another git command may be running, or remove the stale lock", .0.display())]
    IndexLocked(PathBuf),

    #[error("{source} (checkpoint {sha} was made)")]
    RemoveAfterCheckpoint {
        sha: String,
        #[source]
        source: Box<WorktreeErr>,
    },

    #[error("{} has a {operation} in progress; finish or abort it, or use --force to discard it", path.display())]
    OperationInProgress { path: PathBuf, operation: &'static str },

    #[error("{} has a detached HEAD on commits no branch contains; create a branch to keep them, or use --force to discard them", .0.display())]
    DetachedUnreachable(PathBuf),

    #[error("{} contains the git repository {}; its own commits and changes would be lost, use --force to discard them", path.display(), nested.display())]
    NestedRepository { path: PathBuf, nested: PathBuf },

    #[error("{} contains the git repository {}, but the main checkout has no git repository at {} to checkpoint it into; use --force to discard its commits and changes", path.display(), nested.display(), matching.display())]
    NoMatchingRepository { path: PathBuf, nested: PathBuf, matching: PathBuf },

    #[error("{} has {reference} with commits that {} does not have; push or delete it, or use --force to discard it", nested.display(), matching.display())]
    NestedReferenceMissing { nested: PathBuf, reference: String, matching: PathBuf },

    #[error("{} already has branch {branch}, and the checkpoint of {} does not build on it; rename or delete that branch, or use --force to discard the changes in {}", matching.display(), nested.display(), nested.display())]
    CheckpointBranchDiverged { nested: PathBuf, matching: PathBuf, branch: String },

    #[error("{branch} is not a valid branch name for the checkpoint of the git repositories in {}; rename the worktree folder or create a branch, or use --force to discard their changes", path.display())]
    CheckpointBranchInvalid { path: PathBuf, branch: String },

    #[error("{} has {existing}, so it cannot also have branch {branch} for the checkpoint of {}; rename or delete {existing}, or use --force to discard the changes in {}", matching.display(), nested.display(), nested.display())]
    CheckpointBranchBlocked { nested: PathBuf, matching: PathBuf, branch: String, existing: String },

    #[error("{} has branch {branch} checked out, so the checkpoint of {} cannot move it; switch that checkout to another branch, or use --force to discard the changes in {}", worktree.display(), nested.display(), nested.display())]
    CheckpointBranchCheckedOut { nested: PathBuf, worktree: PathBuf, branch: String },

    #[error("{} cannot take branch {branch} for the checkpoint of {}: {reason}; rename or delete the branch in the way, or use --force to discard the changes in {}", matching.display(), nested.display(), nested.display())]
    CheckpointBranchUnwritable { nested: PathBuf, matching: PathBuf, branch: String, reason: String },

    #[error("{} and {} both checkpoint into the git repository {}, so they cannot share branch {branch}; make them separate repositories in the main checkout, or use --force to discard their changes", first.display(), second.display(), matching.display())]
    CheckpointRepositoryShared { first: PathBuf, second: PathBuf, matching: PathBuf, branch: String },

    #[error("{} could not receive the checkpoint of {}: {reason}; if {} is a shallow clone, run git fetch --unshallow in it, or use --force to discard its changes", matching.display(), nested.display(), nested.display())]
    CheckpointCopyFailed { nested: PathBuf, matching: PathBuf, reason: String },

    #[error("{} contains the worktree {}; close that one first", path.display(), inner.display())]
    ContainsWorktree { path: PathBuf, inner: PathBuf },

    #[error("could not read {}: {source}; close must check every folder", path.display())]
    Unreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{} is a mounted volume; unmount it before closing", .0.display())]
    MountedVolume(PathBuf),

    #[error("could not remove {}: {source}", path.display())]
    RemoveFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not copy {}: {source}", path.display())]
    CopyFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid .wf-ignore: {0}")]
    WfIgnoreInvalid(ignore::Error),

    #[error("{0} moved during the close")]
    BranchMoved(String),

    #[error("could not measure {path}")]
    StorageMeasurementError {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl WorktreeErr {
    pub fn is_force_hint(&self) -> bool {
        matches!(self,
            Self::DetachedWithChanges(_)
            | Self::OperationInProgress { .. }
            | Self::DetachedUnreachable(_)
            | Self::NestedRepository { .. }
            | Self::NoMatchingRepository { .. }
            | Self::NestedReferenceMissing { .. }
            | Self::CheckpointBranchDiverged { .. }
            | Self::CheckpointBranchInvalid { .. }
            | Self::CheckpointBranchBlocked { .. }
            | Self::CheckpointBranchCheckedOut { .. }
            | Self::CheckpointBranchUnwritable { .. }
            | Self::CheckpointCopyFailed { .. }
            | Self::CheckpointRepositoryShared { .. })
    }
}

pub fn is_force_warning_on(main: &Path) -> bool {
    git(main, &["config", "--type=bool", "--get", "wf.forceWarning"]).map_or(true, |out| out.trim_ascii_end() != b"false")
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct WorktreeStorageCacheEntry {
    pub cached_at: SystemTime,
    pub since_event_id: u64,
    pub storage: WorktreeStorage,
    pub db_uuid: uuid_t
}

const CACHE_FILE: &str = "WorktreeStorageCacheEntries.json";
const CACHE_LOCK_FILE: &str = "WorktreeStorageCacheEntries.lock";
const REFRESH_LOCK_FILE: &str = "refresh.lock";

fn cache_folder() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join("Library/Caches/workfree"))
}

fn read_cache(file: &Path) -> HashMap<PathBuf, WorktreeStorageCacheEntry> {
    std::fs::read(file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

pub fn load_cache() -> HashMap<PathBuf, WorktreeStorageCacheEntry> {
    cache_folder().map(|folder| read_cache(&folder.join(CACHE_FILE))).unwrap_or_default()
}

fn lock_file(path: &Path) -> Option<std::fs::File> {
    create_dir_all(path.parent()?).ok()?;
    std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(path).ok()
}

pub fn update_cache(change: impl FnOnce(&mut HashMap<PathBuf, WorktreeStorageCacheEntry>)) {
    let Some(folder) = cache_folder() else { return };
    let Some(lock) = lock_file(&folder.join(CACHE_LOCK_FILE)) else { return };
    if lock.lock().is_err() { return }
    let file = folder.join(CACHE_FILE);
    let mut cache = read_cache(&file);
    change(&mut cache);
    let Ok(bytes) = serde_json::to_vec(&cache) else { return };
    let temp = folder.join(format!("{CACHE_FILE}.{}.tmp", std::process::id()));
    if std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, &file)).is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

struct CacheUpdate {
    path: PathBuf,
    read_cached_at: Option<SystemTime>,
    entry: Option<WorktreeStorageCacheEntry>,
}

impl CacheUpdate {
    fn apply(self, cache: &mut HashMap<PathBuf, WorktreeStorageCacheEntry>) {
        let current = cache.get(&self.path);
        if current.map(|entry| entry.cached_at) != self.read_cached_at { return }
        let Some(new_entry) = self.entry else {
            cache.remove(&self.path);
            return
        };
        if current.is_some_and(|entry| entry.cached_at == new_entry.cached_at && entry.since_event_id >= new_entry.since_event_id) { return }
        cache.insert(self.path, new_entry);
    }
}

#[derive(Clone, Copy)]
pub enum FolderHistory {
    Untrusted,
    Expired,
    Changed,
    Unchanged { checked_through: u64 },
    Unfinished,
}

impl WorktreeStorageCacheEntry {
    pub fn revalidate(&mut self, path: &Path, history_wait: Duration) -> FolderHistory {
        let Some(elapsed) = self.cached_at.elapsed().ok() else { return FolderHistory::Untrusted };
        if volume_uuid(path) != Some(self.db_uuid) { return FolderHistory::Untrusted }
        if elapsed >= Duration::from_hours(24) { return FolderHistory::Expired }
        let history = folder_history(path, self.since_event_id, history_wait);
        if let FolderHistory::Unchanged { checked_through } = history {
            self.since_event_id = checked_through;
        }
        history
    }
}

unsafe extern "C-unwind" fn on_events(
    _stream: ConstFSEventStreamRef,
    info: *mut c_void,
    num_events: usize,
    _paths: NonNull<c_void>,
    flags: NonNull<FSEventStreamEventFlags>,
    _ids: NonNull<FSEventStreamEventId>,
) {
    let tx = unsafe { &*(info as *const
        Sender<bool>) };
    let flags = unsafe {
        std::slice::from_raw_parts(flags.as_ptr(),
            num_events) };
    for flag in flags {
        let _ = tx.send(flag & kFSEventStreamEventFlagHistoryDone == 0); // checking if any file
        // system events are in the path
    }
}

fn folder_history(path: &Path, since: u64, history_wait: Duration) -> FolderHistory {
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let info = &tx as *const Sender<bool> as *mut libc::c_void;
    let Some(path_str) = path.to_str() else { return FolderHistory::Changed };
    let checked_through = unsafe { FSEventsGetCurrentEventId() };
    let path_cfstring = CFString::from_str(path_str);
    let paths_to_watch = CFArray::from_objects(&[&*path_cfstring]);
    let mut context = FSEventStreamContext {
        version: 0,
        info,
        retain: None,
        release: None,
        copyDescription: None,
    };
    let stream = unsafe {
        FSEventStreamCreate(None, Some(on_events), &mut context, paths_to_watch.as_opaque(), since, 0.0, kFSEventStreamCreateFlagNone)
    };
    if stream.is_null() { return FolderHistory::Changed; }
    let queue = DispatchQueue::new("workfree.fsevents", None);
    let is_started = unsafe {
        FSEventStreamSetDispatchQueue(stream, Some(&queue));
        FSEventStreamStart(stream)
    };
    let history = if is_started {
        match rx.recv_timeout(history_wait) {
            Ok(false) => FolderHistory::Unchanged { checked_through },
            Ok(true) | Err(RecvTimeoutError::Disconnected) => FolderHistory::Changed,
            Err(RecvTimeoutError::Timeout) => FolderHistory::Unfinished,
        }
    } else {
        FolderHistory::Changed
    };
    unsafe {
        FSEventStreamStop(stream);
        FSEventStreamInvalidate(stream);
    }
    queue.exec_sync(|| {});
    unsafe { FSEventStreamRelease(stream); }
    history
}

pub fn volume_uuid(path: &Path) -> Option<uuid_t> {
    use objc2_core_services::FSEventsCopyUUIDForDevice;

    let dev: libc::dev_t = metadata(path).ok()?.dev().try_into().ok()?;
    let uuid = unsafe { FSEventsCopyUUIDForDevice(dev) }?;
    let b = uuid.uuid_bytes();
    Some([
        b.byte0, b.byte1, b.byte2, b.byte3, b.byte4, b.byte5, b.byte6, b.byte7,
        b.byte8, b.byte9, b.byte10, b.byte11, b.byte12, b.byte13, b.byte14, b.byte15,
    ])
}

fn measure_for_cache(w: &Worktree, nested: &[&Path], read_cached_at: Option<SystemTime>) -> (Result<WorktreeStorage, WorktreeErr>, Option<CacheUpdate>) {
    let event_id = unsafe {
        FSEventsGetCurrentEventId()
    };
    let storage_result = w.storage_used(nested);
    let update = match (&storage_result, volume_uuid(&w.path)) {
        (Ok(storage), Some(uuid)) => Some(CacheUpdate {
            path: w.path.clone(),
            read_cached_at,
            entry: Some(WorktreeStorageCacheEntry {
                since_event_id: event_id,
                cached_at: SystemTime::now(),
                storage: *storage,
                db_uuid: uuid
            }),
        }),
        (Err(_), _) => Some(CacheUpdate { path: w.path.clone(), read_cached_at, entry: None }),
        (Ok(_), None) => None
    };
    (storage_result, update)
}

const MIN_WALK_THREADS: usize = 4;
const MAX_WALK_THREADS: usize = 8;

fn walk_thread_limit() -> usize {
    std::thread::available_parallelism().map_or(MIN_WALK_THREADS, std::num::NonZero::get).clamp(MIN_WALK_THREADS, MAX_WALK_THREADS)
}

fn map_with_walk_limit<T: Sync, R: Send>(items: &[T], each: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..walk_thread_limit().min(items.len())).map(|_| s.spawn(|| {
            let mut done = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else { return done };
                done.push((index, each(item)));
            }
        })).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

fn revalidate_all<'a>(cache: &HashMap<PathBuf, WorktreeStorageCacheEntry>, paths: impl Iterator<Item = &'a PathBuf>, history_wait: Duration) -> Vec<Option<(WorktreeStorageCacheEntry, FolderHistory)>> {
    std::thread::scope(|s| {
        let handles: Vec<_> = paths.map(|p| cache.get(p).copied().map(|mut cached| s.spawn(move || {
            let history = cached.revalidate(p, history_wait);
            (cached, history)
        }))).collect();
        handles.into_iter().map(|h| h.map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))).collect()
    })
}

pub fn measure_all(wts: &[Worktree], history_wait: Duration, progress: &(dyn Fn(usize, usize) + Sync)) -> Vec<Result<WorktreeStorage, WorktreeErr>> {
    let cache = load_cache();
    let revalidated: Vec<(&Worktree, Option<(WorktreeStorageCacheEntry, FolderHistory)>)> = wts.iter().zip(revalidate_all(&cache, wts.iter().map(|w| &w.path), history_wait)).collect();
    let walk_count = revalidated.iter().filter(|(_, checked)| matches!(checked, None | Some((_, FolderHistory::Untrusted)))).count();
    let walked = std::sync::Mutex::new(0);
    if walk_count > 0 {
        progress(0, walk_count);
    }
    let walk = |w: &Worktree, read_cached_at: Option<SystemTime>| {
        let (storage_result, update) = measure_for_cache(w, &w.nested(wts), read_cached_at);
        if let Ok(mut walked) = walked.lock() {
            *walked += 1;
            progress(*walked, walk_count);
        }
        (storage_result, update, false)
    };
    let checked: Vec<(Result<WorktreeStorage, WorktreeErr>, Option<CacheUpdate>, bool)> = map_with_walk_limit(&revalidated, |&(w, checked)| match checked {
        None => walk(w, None),
        Some((cached, FolderHistory::Untrusted)) => walk(w, Some(cached.cached_at)),
        Some((cached, FolderHistory::Unchanged { .. })) => (Ok(cached.storage), Some(CacheUpdate { path: w.path.clone(), read_cached_at: Some(cached.cached_at), entry: Some(cached) }), false),
        Some((cached, FolderHistory::Expired | FolderHistory::Changed | FolderHistory::Unfinished)) => (Ok(cached.storage), None, true),
    });
    let mut storages = Vec::with_capacity(checked.len());
    let mut updates = Vec::new();
    let mut stale = Vec::new();
    for (wt, (storage, update, is_stale)) in wts.iter().zip(checked) {
        updates.extend(update);
        if is_stale {
            stale.push(wt.path.clone());
        }
        storages.push(storage);
    }
    if !updates.is_empty() {
        update_cache(|cache| updates.into_iter().for_each(|update| update.apply(cache)));
    }
    if !stale.is_empty() {
        start_cache_refresh(&stale);
    }
    storages
}

fn start_cache_refresh(paths: &[PathBuf]) {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut helper = Command::new(exe);
    helper.arg("refresh-cache").args(paths).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: the closure runs in the forked child before exec and only calls setsid, which is async-signal-safe.
    unsafe {
        helper.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let _ = helper.spawn();
}

pub fn refresh_cache(paths: &[PathBuf]) {
    let Some(lock) = cache_folder().and_then(|folder| lock_file(&folder.join(REFRESH_LOCK_FILE))) else { return };
    if lock.try_lock().is_err() { return }
    let cache = load_cache();
    let revalidated: Vec<(&PathBuf, (WorktreeStorageCacheEntry, FolderHistory))> = paths.iter().zip(revalidate_all(&cache, paths.iter(), Duration::MAX)).filter_map(|(p, checked)| Some((p, checked?))).collect();
    let updates: Vec<CacheUpdate> = map_with_walk_limit(&revalidated, |&(p, (cached, history))| match history {
        FolderHistory::Unchanged { .. } => Some(CacheUpdate { path: p.clone(), read_cached_at: Some(cached.cached_at), entry: Some(cached) }),
        FolderHistory::Untrusted | FolderHistory::Expired | FolderHistory::Changed | FolderHistory::Unfinished => {
            let wts = Worktree::list(Some(p)).unwrap_or_default();
            let w = Worktree::new(p.clone(), None, false, false);
            measure_for_cache(&w, &w.nested(&wts), Some(cached.cached_at)).1
        }
    }).into_iter().flatten().collect();
    if !updates.is_empty() {
        update_cache(|cache| updates.into_iter().for_each(|update| update.apply(cache)));
    }
}

#[derive(Serialize, Deserialize)]
pub struct ReclaimRecord {
    pub closed_at: u64,
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub freed: u64,
    pub allocated: u64,
    pub is_forced: bool,
    #[serde(default)]
    pub objects_freed: i64,
}

#[derive(Clone, Copy)]
pub struct Reclaimed {
    pub count: usize,
    pub freed: u64,
    pub since: u64,
}

#[derive(Error, Debug)]
pub enum LedgerErr {
    #[error("could not write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not encode the reclaimed record: {0}")]
    Encode(#[from] serde_json::Error),
}

impl ReclaimRecord {
    pub fn append(&self, ledger: &Path) -> Result<(), LedgerErr> {
        let mut line = vec![b'\n'];
        serde_json::to_writer(&mut line, self)?;
        line.push(b'\n');
        let write_failed = |source: std::io::Error| LedgerErr::Write { path: ledger.to_path_buf(), source };
        if let Some(folder) = ledger.parent() {
            create_dir_all(folder).map_err(write_failed)?;
        }
        std::fs::OpenOptions::new().append(true).create(true).open(ledger)
            .and_then(|mut file| file.write_all(&line))
            .map_err(write_failed)
    }

    pub fn reclaimed_by_repo(ledger: &Path) -> Result<HashMap<PathBuf, Reclaimed>, LedgerErr> {
        let bytes = match std::fs::read(ledger) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(source) => return Err(LedgerErr::Read { path: ledger.to_path_buf(), source }),
        };
        let mut by_repo: HashMap<PathBuf, Reclaimed> = HashMap::new();
        for record in bytes.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice::<ReclaimRecord>(line).ok()) {
            let repo = record.repo.canonicalize().unwrap_or(record.repo);
            let reclaimed = by_repo.entry(repo).or_insert(Reclaimed { count: 0, freed: 0, since: record.closed_at });
            reclaimed.count += 1;
            reclaimed.freed = reclaimed.freed.saturating_add(record.freed.saturating_add_signed(record.objects_freed));
            reclaimed.since = reclaimed.since.min(record.closed_at);
        }
        Ok(by_repo)
    }
}

pub fn known_repositories(file: &Path) -> Vec<PathBuf> {
    let Ok(bytes) = std::fs::read(file) else { return Vec::new() };
    let mut seen = HashSet::new();
    bytes.split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| PathBuf::from(OsStr::from_bytes(line)))
        .filter(|repo| seen.insert(repo.clone()))
        .collect()
}

pub fn remember_repository(file: &Path, repo: &Path) -> std::io::Result<()> {
    if known_repositories(file).iter().any(|known| known == repo) { return Ok(()) }
    if let Some(folder) = file.parent() {
        create_dir_all(folder)?;
    }
    let mut line = repo.as_os_str().as_bytes().to_vec();
    line.push(b'\n');
    std::fs::OpenOptions::new().append(true).create(true).open(file)?.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_clonable_keeps_source_edits_and_other_commit_content_out_of_clones() {
        let target = b"H 100644 aaa 0\tsame\0H 100644 bbb 0\tedited\0H 100755 ccc 0\tother commit\0H 160000 ddd 0\tsub\0".to_vec();
        let source_index = b"H 100644 aaa 0\tsame\0H 100644 bbb 0\tedited\0H 100755 ccf 0\tother commit\0H 160000 ddd 0\tsub\0".to_vec();
        let source: HashMap<&[u8], &[u8]> = index_entries(&source_index).map(|(meta, path)| (path, meta)).collect();
        let edited: HashSet<&[u8]> = HashSet::from([b"edited".as_slice()]);
        let (clonable, from_git) = split_clonable(index_entries(&target), &source, &edited);
        assert_eq!(clonable, vec![b"same".as_slice()]);
        assert_eq!(from_git, vec![b"edited".as_slice(), b"other commit".as_slice(), b"sub".as_slice()]);
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp_repo(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("wf-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        create_dir_all(root.join("repo"))?;
        let repo = root.join("repo").canonicalize()?;
        git(&repo, &["init", "-q"])?;
        Ok(repo)
    }

    fn commit(repo: &Path) -> Result<Vec<u8>, WorktreeErr> {
        git(repo, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "c"])
    }

    fn remove_temp(repo: &Path) -> std::io::Result<()> {
        repo.parent().map_or(Ok(()), std::fs::remove_dir_all)
    }

    #[test]
    fn find_does_not_pick_folder_named_like_another_worktrees_branch() -> TestResult {
        let root = std::env::temp_dir().join(format!("wf-test-find-{}", std::process::id()));
        let folder_named_feat = root.join("feat");
        let branch_feat = root.join("other");
        create_dir_all(&folder_named_feat)?;
        create_dir_all(&branch_feat)?;
        let wts = [
            Worktree { path: folder_named_feat, branch: Some("main".to_owned()), is_main: true, is_locked: false },
            Worktree { path: branch_feat.clone(), branch: Some("feat".to_owned()), is_main: false, is_locked: false },
        ];
        let found = Worktree::find(&wts, "feat").map(|wt| wt.path.clone());
        std::fs::remove_dir_all(&root)?;
        assert_eq!(found, Some(branch_feat));
        Ok(())
    }

    #[test]
    fn create_new_branch_from_split_index_finds_shared_index() -> TestResult {
        let repo = temp_repo("split-index")?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "a"])?;
        commit(&repo)?;
        git(&repo, &["update-index", "--split-index"])?;
        std::fs::write(repo.join("b"), "b")?;
        git(&repo, &["add", "b"])?;
        let wt = Worktree::create(&repo, Some("f2"), None, true)?.worktree;
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, git(&repo, &["status", "--porcelain"])?);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_new_branch_leaves_submodule_uninitialized() -> TestResult {
        let sub = temp_repo("submodule-sub")?;
        std::fs::write(sub.join("s"), "s")?;
        git(&sub, &["add", "s"])?;
        commit(&sub)?;
        let repo = temp_repo("submodule")?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "a"])?;
        commit(&repo)?;
        git(&repo, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &sub.to_string_lossy(), "sm"])?;
        commit(&repo)?;
        let wt = Worktree::create(&repo, Some("f3"), None, false)?.worktree;
        assert_eq!(std::fs::read_dir(wt.path.join("sm"))?.count(), 0);
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    fn uninitialized_submodule_worktree(name: &str) -> Result<(PathBuf, PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let sub = temp_repo(&format!("{name}-sub"))?;
        std::fs::write(sub.join("s"), "s")?;
        git(&sub, &["add", "s"])?;
        commit(&sub)?;
        let repo = temp_repo(name)?;
        git(&repo, &["config", "user.name", "a"])?;
        git(&repo, &["config", "user.email", "a@b"])?;
        git(&repo, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &sub.to_string_lossy(), "sm"])?;
        commit(&repo)?;
        let wt = Worktree::create(&repo, Some("feat"), None, false)?.worktree;
        Ok((sub, repo, wt.path))
    }

    #[test]
    fn close_refuses_file_in_uninitialized_submodule_folder() -> TestResult {
        let (sub, repo, wt) = uninitialized_submodule_worktree("close-uninitialized-submodule-file")?;
        std::fs::write(wt.join("sm/notes.txt"), "important")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedRepository { nested, .. }) if nested == wt.join("sm")));
        assert_eq!(std::fs::read(wt.join("sm/notes.txt"))?, b"important");
        close(&repo, &wt, true)?;
        assert!(!wt.exists());
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_ignores_empty_uninitialized_submodule_folder() -> TestResult {
        let (sub, repo, wt) = uninitialized_submodule_worktree("close-uninitialized-submodule-empty")?;
        close(&repo, &wt, false)?;
        assert!(!wt.exists());
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_ignores_ds_store_in_uninitialized_submodule_folder() -> TestResult {
        let (sub, repo, wt) = uninitialized_submodule_worktree("close-uninitialized-submodule-ds-store")?;
        std::fs::write(wt.join("sm/.DS_Store"), "finder")?;
        close(&repo, &wt, false)?;
        assert!(!wt.exists());
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_ignores_empty_folders_in_uninitialized_submodule_folder() -> TestResult {
        let (sub, repo, wt) = uninitialized_submodule_worktree("close-uninitialized-submodule-empty-folders")?;
        create_dir_all(wt.join("sm/a/b"))?;
        create_dir_all(wt.join("sm/c"))?;
        std::fs::write(wt.join("sm/a/.DS_Store"), "finder")?;
        close(&repo, &wt, false)?;
        assert!(!wt.exists());
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_file_beside_ds_store_in_uninitialized_submodule_folder() -> TestResult {
        let (sub, repo, wt) = uninitialized_submodule_worktree("close-uninitialized-submodule-ds-store-file")?;
        std::fs::write(wt.join("sm/.DS_Store"), "finder")?;
        std::fs::write(wt.join("sm/notes.txt"), "important")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedRepository { nested, .. }) if nested == wt.join("sm")));
        assert_eq!(std::fs::read(wt.join("sm/notes.txt"))?, b"important");
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_folder_named_ds_store_in_uninitialized_submodule_folder() -> TestResult {
        let (sub, repo, wt) = uninitialized_submodule_worktree("close-uninitialized-submodule-ds-store-folder")?;
        create_dir_all(wt.join("sm/.DS_Store"))?;
        std::fs::write(wt.join("sm/.DS_Store/.DS_Store"), "finder")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedRepository { nested, .. }) if nested == wt.join("sm")));
        assert_eq!(std::fs::read(wt.join("sm/.DS_Store/.DS_Store"))?, b"finder");
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_ignores_gitlink_behind_symlinked_folder() -> TestResult {
        let sub = temp_repo("close-symlinked-gitlink-sub")?;
        std::fs::write(sub.join("s"), "s")?;
        git(&sub, &["add", "s"])?;
        commit(&sub)?;
        let repo = temp_repo("close-symlinked-gitlink")?;
        git(&repo, &["config", "user.name", "a"])?;
        git(&repo, &["config", "user.email", "a@b"])?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "a"])?;
        git(&repo, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &sub.to_string_lossy(), "d/sm"])?;
        commit(&repo)?;
        let wt = Worktree::create(&repo, Some("feat"), None, false)?.worktree;
        let outside = repo.with_file_name("outside");
        create_dir_all(outside.join("sm"))?;
        std::fs::write(outside.join("sm/file"), "outside")?;
        std::fs::remove_dir_all(wt.path.join("d"))?;
        std::os::unix::fs::symlink(&outside, wt.path.join("d"))?;
        std::fs::write(wt.path.join("a"), "edited")?;
        assert!(close(&repo, &wt.path, false)?.is_some());
        assert_eq!(git(&repo, &["show", "feat:a"])?, b"edited");
        assert_eq!(std::fs::read(outside.join("sm/file"))?, b"outside");
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_keeps_sparse_checkout() -> TestResult {
        let repo = temp_repo("sparse")?;
        create_dir_all(repo.join("x"))?;
        create_dir_all(repo.join("y"))?;
        std::fs::write(repo.join("x/f"), "x")?;
        std::fs::write(repo.join("y/f"), "y")?;
        git(&repo, &["add", "."])?;
        commit(&repo)?;
        git(&repo, &["branch", "old"])?;
        git(&repo, &["sparse-checkout", "set", "x"])?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert_eq!(git(&wt.path, &["ls-files", "-t"])?, b"H x/f\nS y/f\n");
        assert!(!wt.path.join("y").exists());
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_does_not_clone_assume_unchanged_edit() -> TestResult {
        let repo = temp_repo("assume-unchanged")?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "a"])?;
        commit(&repo)?;
        git(&repo, &["branch", "old"])?;
        git(&repo, &["update-index", "--assume-unchanged", "a"])?;
        std::fs::write(repo.join("a"), "EDIT")?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert_eq!(std::fs::read(wt.path.join("a"))?, b"a");
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_does_not_copy_untracked_file_through_symlink() -> TestResult {
        let repo = temp_repo("symlink")?;
        let outside = repo.with_file_name("outside");
        create_dir_all(&outside)?;
        std::os::unix::fs::symlink(&outside, repo.join("d"))?;
        git(&repo, &["add", "d"])?;
        commit(&repo)?;
        git(&repo, &["branch", "old"])?;
        git(&repo, &["rm", "-q", "d"])?;
        create_dir_all(repo.join("d"))?;
        std::fs::write(repo.join("d/t"), "t")?;
        git(&repo, &["add", "d/t"])?;
        commit(&repo)?;
        std::fs::write(repo.join("d/u"), "secret")?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert!(!outside.join("u").exists());
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_checks_out_file_whose_branch_attributes_differ() -> TestResult {
        let repo = temp_repo("attributes")?;
        std::fs::write(repo.join("a.txt"), "l1\nl2\n")?;
        git(&repo, &["add", "a.txt"])?;
        commit(&repo)?;
        git(&repo, &["checkout", "-q", "-b", "old"])?;
        std::fs::write(repo.join(".gitattributes"), "*.txt eol=crlf\n")?;
        git(&repo, &["add", ".gitattributes"])?;
        commit(&repo)?;
        git(&repo, &["checkout", "-q", "-"])?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert_eq!(std::fs::read(wt.path.join("a.txt"))?, b"l1\r\nl2\r\n");
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_checks_out_file_whose_source_bytes_differ_under_same_attributes() -> TestResult {
        let repo = temp_repo("same-attributes")?;
        std::fs::write(repo.join("a.txt"), "l1\nl2\n")?;
        git(&repo, &["add", "a.txt"])?;
        commit(&repo)?;
        git(&repo, &["checkout", "-q", "-b", "old"])?;
        std::fs::write(repo.join(".gitattributes"), "*.txt eol=crlf\n")?;
        git(&repo, &["add", ".gitattributes"])?;
        commit(&repo)?;
        git(&repo, &["checkout", "-q", "-"])?;
        std::fs::write(repo.join(".gitattributes"), "*.txt eol=crlf\n")?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert_eq!(std::fs::read(wt.path.join("a.txt"))?, b"l1\r\nl2\r\n");
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_opens_branch_with_crlf_blob_under_text_attribute() -> TestResult {
        let repo = temp_repo("crlf-blob")?;
        std::fs::write(repo.join("w.txt"), "a\r\n")?;
        git(&repo, &["add", "w.txt"])?;
        commit(&repo)?;
        std::fs::write(repo.join(".gitattributes"), "*.txt text\n")?;
        git(&repo, &["add", ".gitattributes"])?;
        commit(&repo)?;
        git(&repo, &["branch", "old"])?;
        git(&repo, &["checkout", "-q", "-b", "other"])?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b" M w.txt\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_existing_branch_checks_out_text_file_under_core_eol_crlf() -> TestResult {
        let repo = temp_repo("core-eol-crlf")?;
        git(&repo, &["config", "core.eol", "crlf"])?;
        std::fs::write(repo.join("a.txt"), "l1\nl2\n")?;
        git(&repo, &["add", "a.txt"])?;
        commit(&repo)?;
        git(&repo, &["checkout", "-q", "-b", "old"])?;
        std::fs::write(repo.join(".gitattributes"), "*.txt text\n")?;
        git(&repo, &["add", ".gitattributes"])?;
        commit(&repo)?;
        git(&repo, &["checkout", "-q", "-"])?;
        let wt = Worktree::create(&repo, Some("old"), None, false)?.worktree;
        assert_eq!(std::fs::read(wt.path.join("a.txt"))?, b"l1\r\nl2\r\n");
        assert_eq!(git(&wt.path, &["status", "--porcelain"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_does_not_lose_edited_and_untracked_files() -> TestResult {
        let repo = temp_repo("close")?;
        git(&repo, &["config", "user.name", "a"])?;
        git(&repo, &["config", "user.email", "a@b"])?;
        std::fs::write(repo.join("a"), "a")?;
        std::fs::write(repo.join(".gitignore"), "*.log\n")?;
        git(&repo, &["add", "."])?;
        commit(&repo)?;
        let wt = Worktree::create(&repo, Some("feat"), None, false)?.worktree;
        std::fs::write(wt.path.join("a"), "edited")?;
        std::fs::write(wt.path.join("new"), "untracked")?;
        std::fs::write(wt.path.join("build.log"), "ignored")?;
        let checkpoint = wt.close(&Worktree::list(Some(&repo))?, false, None)?.checkpoint;
        assert!(checkpoint.is_some());
        assert!(!wt.path.exists());
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"wf: checkpoint\n");
        assert_eq!(git(&repo, &["reflog", "-1", "--format=%gs", "feat"])?, b"wf: checkpoint\n");
        assert_eq!(git(&repo, &["show", "feat:a"])?, b"edited");
        assert_eq!(git(&repo, &["show", "feat:new"])?, b"untracked");
        assert!(git(&repo, &["cat-file", "-e", "feat:build.log"]).is_err());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn worktree_dir_drops_parent_folders_past_the_root() -> TestResult {
        let repo = temp_repo("worktree-dir-root")?;
        let up = "../".repeat(repo.components().count() + 2);
        git(&repo, &["config", "wf.worktreeDir", &format!("{up}wts")])?;
        let folder = Worktree::new(repo.clone(), None, true, false).worktrees_folder();
        remove_temp(&repo)?;
        assert_eq!(folder, Some(PathBuf::from("/wts")));
        Ok(())
    }

    fn feat_worktree(name: &str) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let repo = temp_repo(name)?;
        git(&repo, &["config", "user.name", "a"])?;
        git(&repo, &["config", "user.email", "a@b"])?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "."])?;
        commit(&repo)?;
        let wt = Worktree::create(&repo, Some("feat"), None, false)?.worktree;
        Ok((repo, wt.path))
    }

    fn close(repo: &Path, path: &Path, is_forced: bool) -> Result<Option<String>, WorktreeErr> {
        let wts = Worktree::list(Some(repo))?;
        let wt = wts.iter().find(|wt| wt.path == path).ok_or(WorktreeErr::InvalidPath)?;
        wt.close(&wts, is_forced, None).map(|closed| closed.checkpoint)
    }

    #[test]
    fn close_returns_storage_measured_before_removal() -> TestResult {
        let (repo, checkpointed) = feat_worktree("close-storage")?;
        std::fs::write(checkpointed.join("new"), vec![1u8; 8192])?;
        let forced = Worktree::create(&repo, Some("forced"), None, false)?.worktree;
        std::fs::write(forced.path.join("new"), vec![1u8; 16384])?;
        for (path, is_forced) in [(checkpointed, false), (forced.path, true)] {
            let wts = Worktree::list(Some(&repo))?;
            let wt = wts.iter().find(|wt| wt.path == path).ok_or(WorktreeErr::InvalidPath)?;
            let before = wt.storage_used(&[])?;
            let closed = wt.close(&wts, is_forced, None)?;
            assert!(!path.exists());
            assert_eq!(closed.storage.map(|storage| (storage.allocated, storage.private)), Some((before.allocated, before.private)));
        }
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn storage_saved_is_allocated_minus_private_for_partly_rewritten_clone() -> TestResult {
        let root = std::env::temp_dir().join(format!("wf-test-clone-saved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        create_dir_all(root.join("wt"))?;
        std::fs::write(root.join("source"), vec![7u8; 1 << 20])?;
        clone_file(&root.join("source"), &root.join("wt/clone"))?;
        let mut clone = std::fs::OpenOptions::new().write(true).open(root.join("wt/clone"))?;
        clone.write_all(&[9u8; 64 << 10])?;
        clone.sync_all()?;
        let storage = Worktree::new(root.join("wt"), None, false, false).storage_used(&[])?;
        std::fs::remove_dir_all(&root)?;
        assert_eq!((storage.allocated, storage.private, storage.storage_saved()), (1 << 20, 64 << 10, (1 << 20) - (64 << 10)));
        Ok(())
    }

    #[test]
    fn reclaimed_by_repo_totals_each_repository_and_skips_malformed_lines() -> TestResult {
        let root = std::env::temp_dir().join(format!("wf-test-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ledger = root.join("workfree/reclaimed.jsonl");
        let record = |repo: &str, closed_at: u64, freed: u64| ReclaimRecord { closed_at, repo: PathBuf::from(repo), path: Path::new(repo).join("feat"), branch: Some("feat".to_owned()), freed, allocated: freed * 4, is_forced: false, objects_freed: 0 };
        record("/nonexistent/a", 20, 100).append(&ledger)?;
        std::fs::OpenOptions::new().append(true).open(&ledger)?.write_all(b"{\"closed_at\": oops\n\xff\n")?;
        record("/nonexistent/a", 10, 50).append(&ledger)?;
        record("/nonexistent/b", 30, 7).append(&ledger)?;
        let by_repo = ReclaimRecord::reclaimed_by_repo(&ledger)?;
        std::fs::remove_dir_all(&root)?;
        let totals = |repo: &str| by_repo.get(Path::new(repo)).map(|reclaimed| (reclaimed.count, reclaimed.freed, reclaimed.since));
        assert_eq!(by_repo.len(), 2);
        assert_eq!(totals("/nonexistent/a"), Some((2, 150, 10)));
        assert_eq!(totals("/nonexistent/b"), Some((1, 7, 30)));
        Ok(())
    }

    #[test]
    fn reclaim_record_append_after_cut_short_line_keeps_record_whole() -> TestResult {
        let root = std::env::temp_dir().join(format!("wf-test-ledger-cut-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let ledger = root.join("reclaimed.jsonl");
        std::fs::write(&ledger, b"{\"closed_at\":17970")?;
        ReclaimRecord { closed_at: 40, repo: PathBuf::from("/nonexistent/a"), path: PathBuf::from("/nonexistent/a/feat"), branch: None, freed: 9, allocated: 9, is_forced: false, objects_freed: 0 }.append(&ledger)?;
        let by_repo = ReclaimRecord::reclaimed_by_repo(&ledger)?;
        std::fs::remove_dir_all(&root)?;
        let totals = by_repo.get(Path::new("/nonexistent/a")).map(|reclaimed| (reclaimed.count, reclaimed.freed, reclaimed.since));
        assert_eq!(totals, Some((1, 9, 40)));
        Ok(())
    }

    #[test]
    fn reclaimed_by_repo_caps_freed_total_at_max() -> TestResult {
        let root = std::env::temp_dir().join(format!("wf-test-ledger-overflow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ledger = root.join("reclaimed.jsonl");
        let record = |freed: u64| ReclaimRecord { closed_at: 10, repo: PathBuf::from("/nonexistent/a"), path: PathBuf::from("/nonexistent/a/feat"), branch: None, freed, allocated: freed, is_forced: false, objects_freed: 0 };
        record(u64::MAX).append(&ledger)?;
        record(1).append(&ledger)?;
        let by_repo = ReclaimRecord::reclaimed_by_repo(&ledger)?;
        std::fs::remove_dir_all(&root)?;
        assert_eq!(by_repo.get(Path::new("/nonexistent/a")).map(|reclaimed| reclaimed.freed), Some(u64::MAX));
        Ok(())
    }

    #[test]
    fn reclaimed_by_repo_reads_record_without_objects_freed_and_nets_objects_freed() -> TestResult {
        let root = std::env::temp_dir().join(format!("wf-test-ledger-objects-freed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let ledger = root.join("reclaimed.jsonl");
        std::fs::write(&ledger, b"{\"closed_at\":10,\"repo\":\"/nonexistent/a\",\"path\":\"/nonexistent/a/feat\",\"branch\":null,\"freed\":100,\"allocated\":100,\"is_forced\":false}\n")?;
        ReclaimRecord { closed_at: 20, repo: PathBuf::from("/nonexistent/a"), path: PathBuf::from("/nonexistent/a/feat"), branch: None, freed: 50, allocated: 50, is_forced: false, objects_freed: -30 }.append(&ledger)?;
        let by_repo = ReclaimRecord::reclaimed_by_repo(&ledger)?;
        std::fs::remove_dir_all(&root)?;
        assert_eq!(by_repo.get(Path::new("/nonexistent/a")).map(|reclaimed| (reclaimed.count, reclaimed.freed)), Some((2, 120)));
        Ok(())
    }

    fn storage_cache_folders(name: &str) -> Result<(PathBuf, WorktreeStorageCacheEntry), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("wf-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        create_dir_all(root.join("watched"))?;
        create_dir_all(root.join("other"))?;
        let root = root.canonicalize()?;
        std::thread::sleep(Duration::from_millis(200));
        let db_uuid = volume_uuid(&root).ok_or("no volume UUID")?;
        let entry = WorktreeStorageCacheEntry { cached_at: SystemTime::now(), since_event_id: unsafe { FSEventsGetCurrentEventId() }, storage: WorktreeStorage::new(1, 1), db_uuid };
        Ok((root, entry))
    }

    fn write_and_wait_for_event_id_after(file: &Path, event_id: u64) -> std::io::Result<()> {
        std::fs::write(file, "x")?;
        for _ in 0..500 {
            if unsafe { FSEventsGetCurrentEventId() } > event_id { break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn revalidate_moves_event_id_forward_and_keeps_cached_at_when_folder_is_unchanged() -> TestResult {
        let (root, mut entry) = storage_cache_folders("cache-unchanged")?;
        let before = entry;
        write_and_wait_for_event_id_after(&root.join("other/file"), before.since_event_id)?;
        assert!(matches!(entry.revalidate(&root.join("watched"), Duration::from_secs(10)), FolderHistory::Unchanged { .. }));
        assert!(entry.since_event_id > before.since_event_id);
        assert_eq!(entry.cached_at, before.cached_at);
        Ok(std::fs::remove_dir_all(&root)?)
    }

    #[test]
    fn revalidate_rejects_entry_after_change_in_folder() -> TestResult {
        let (root, mut entry) = storage_cache_folders("cache-changed")?;
        write_and_wait_for_event_id_after(&root.join("watched/file"), entry.since_event_id)?;
        assert!(matches!(entry.revalidate(&root.join("watched"), Duration::from_secs(10)), FolderHistory::Changed));
        Ok(std::fs::remove_dir_all(&root)?)
    }

    #[test]
    fn revalidate_keeps_entry_and_event_id_when_history_wait_ends() -> TestResult {
        let (root, mut entry) = storage_cache_folders("cache-wait")?;
        entry.since_event_id = 0;
        let started = Instant::now();
        assert!(matches!(entry.revalidate(&root.join("watched"), Duration::ZERO), FolderHistory::Unfinished));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(entry.since_event_id, 0);
        Ok(std::fs::remove_dir_all(&root)?)
    }

    #[test]
    fn revalidate_lets_day_old_entry_show_while_entry_from_other_volume_is_measured_again() -> TestResult {
        let (root, mut entry) = storage_cache_folders("cache-expired")?;
        let watched = root.join("watched");
        entry.cached_at = SystemTime::now() - Duration::from_hours(25);
        assert!(matches!(entry.revalidate(&watched, Duration::from_secs(10)), FolderHistory::Expired));
        entry.db_uuid = [0; 16];
        assert!(matches!(entry.revalidate(&watched, Duration::from_secs(10)), FolderHistory::Untrusted));
        Ok(std::fs::remove_dir_all(&root)?)
    }

    #[test]
    fn map_with_walk_limit_keeps_order_and_never_runs_more_walks_than_the_limit_at_once() {
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let items: Vec<usize> = (0..40).collect();
        let results = map_with_walk_limit(&items, |&item| {
            peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(10));
            running.fetch_sub(1, Ordering::SeqCst);
            item * 2
        });
        assert_eq!(results, items.iter().map(|item| item * 2).collect::<Vec<_>>());
        let peak = peak.load(Ordering::SeqCst);
        assert!(peak > 1 && peak <= walk_thread_limit(), "peak {peak} walks at once, limit {}", walk_thread_limit());
    }

    fn literal_cache_entry(cached_at: SystemTime) -> WorktreeStorageCacheEntry {
        WorktreeStorageCacheEntry { cached_at, since_event_id: 1, storage: WorktreeStorage { allocated: 10, private: 5 }, db_uuid: [0; 16] }
    }

    #[test]
    fn cache_update_does_not_restore_entry_removed_after_it_was_read() {
        let entry = literal_cache_entry(SystemTime::UNIX_EPOCH);
        let mut cache = HashMap::new();
        CacheUpdate { path: PathBuf::from("/wt"), read_cached_at: Some(entry.cached_at), entry: Some(entry) }.apply(&mut cache);
        assert!(cache.is_empty());
    }

    #[test]
    fn failed_measure_removes_cache_entry_only_when_cached_at_matches_read() {
        let path = PathBuf::from("/wt");
        let read = literal_cache_entry(SystemTime::UNIX_EPOCH);
        let newer = literal_cache_entry(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        let mut cache = HashMap::from([(path.clone(), newer)]);
        CacheUpdate { path: path.clone(), read_cached_at: Some(read.cached_at), entry: None }.apply(&mut cache);
        assert!(cache.contains_key(&path));
        CacheUpdate { path: path.clone(), read_cached_at: Some(newer.cached_at), entry: None }.apply(&mut cache);
        assert!(cache.is_empty());
    }

    #[test]
    fn run_with_deadline_kills_command_past_deadline() -> TestResult {
        let mut sleep = Command::new("sleep");
        sleep.arg("5");
        let started = Instant::now();
        let ran = run_with_deadline(sleep, Duration::from_millis(100));
        assert!(matches!(ran, Err(RunErr::TimedOut)));
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    }

    #[test]
    fn offload_spends_one_budget_on_slow_remote_and_skips_push_after_check_times_out() -> TestResult {
        let (repo, wt) = feat_worktree("offload-budget")?;
        let origin = repo.with_file_name("origin.git");
        git(&repo, &["init", "-q", "--bare", &origin.to_string_lossy()])?;
        git(&repo, &["remote", "add", "origin", &origin.to_string_lossy()])?;
        git(&repo, &["push", "-q", "origin", "feat"])?;
        git(&repo, &["fetch", "-q", "origin"])?;
        git(&repo, &["config", "remote.origin.uploadpack", "sleep 3; git-upload-pack"])?;
        git(&repo, &["config", "remote.origin.receivepack", "sleep 3; git-receive-pack"])?;
        let marker = repo.with_file_name("pre-push-ran");
        let hook = repo.join(".git/hooks/pre-push");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        git(&repo, &["worktree", "remove", &wt.to_string_lossy()])?;
        let wts = Worktree::list(Some(&repo))?;
        let main = wts.iter().find(|wt| wt.is_main).ok_or(WorktreeErr::NotGitRepo)?;
        let mut lines = Vec::new();
        let started = Instant::now();
        let offload = main.offload("feat", &mut |line| lines.push(line.to_owned()), Duration::from_millis(800))?;
        let elapsed = started.elapsed();
        let is_kept_for_timeout = matches!(offload, Some(Offload::Kept { pushed_to: None, reason: KeptReason::RemoteTimedOut(_) }));
        let is_marker_present = marker.exists();
        let is_branch_present = git(&repo, &["rev-parse", "--verify", "-q", "refs/heads/feat"]).is_ok();
        remove_temp(&repo)?;
        assert!(elapsed < Duration::from_millis(1400), "{elapsed:?}");
        assert!(is_kept_for_timeout && is_branch_present && !is_marker_present);
        assert_eq!(lines, ["checking origin…"]);
        Ok(())
    }

    #[test]
    fn close_refuses_worktree_containing_ignored_worktree() -> TestResult {
        let (repo, wt) = feat_worktree("close-contains-worktree")?;
        std::fs::write(repo.join(".git/info/exclude"), ".wt/\n")?;
        let inner = wt.join(".wt/inner");
        git(&repo, &["worktree", "add", "-q", "-b", "inner", &inner.to_string_lossy()])?;
        std::fs::write(inner.join("a"), "inner work")?;
        let tip = git(&repo, &["rev-parse", "feat"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::ContainsWorktree { .. })));
        assert!(matches!(close(&repo, &wt, true), Err(WorktreeErr::ContainsWorktree { .. })));
        assert!(wt.exists());
        assert_eq!(std::fs::read(inner.join("a"))?, b"inner work");
        assert_eq!(git(&repo, &["rev-parse", "feat"])?, tip);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_keeps_untracked_file_when_status_hides_untracked_files() -> TestResult {
        let (repo, wt) = feat_worktree("close-hidden-untracked")?;
        git(&repo, &["config", "status.showUntrackedFiles", "no"])?;
        std::fs::write(wt.join("new"), "untracked")?;
        assert!(close(&repo, &wt, false)?.is_some());
        assert_eq!(git(&repo, &["show", "feat:new"])?, b"untracked");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_checkpoint_runs_no_hooks() -> TestResult {
        let (repo, wt) = feat_worktree("close-no-hooks")?;
        let log = repo.with_file_name("hooks.log");
        for hook in ["reference-transaction", "post-index-change"] {
            let script = repo.join(".git/hooks").join(hook);
            std::fs::write(&script, format!("#!/bin/sh\necho {hook} >> '{}'\nexit 1\n", log.display()))?;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        }
        let script = repo.with_file_name("config-hook");
        std::fs::write(&script, format!("#!/bin/sh\necho config >> '{}'\nexit 1\n", log.display()))?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        git(&repo, &["config", "hook.wf.log.command", &script.display().to_string()])?;
        git(&repo, &["config", "--add", "hook.wf.log.event", "post-index-change"])?;
        git(&repo, &["config", "--add", "hook.wf.log.event", "reference-transaction"])?;
        let mut config = std::fs::read(repo.join(".git/config"))?;
        for section in [b"[hook \"a=b\"]".as_slice(), b"[hook \"n\xff\"]", b"[hook]"] {
            config.extend_from_slice(section);
            config.extend_from_slice(format!("\n\tcommand = \"{}\"\n\tevent = post-index-change\n\tevent = reference-transaction\n", script.display()).as_bytes());
        }
        std::fs::write(repo.join(".git/config"), config)?;
        std::fs::write(wt.join("a"), "edited")?;
        assert!(close(&repo, &wt, false)?.is_some());
        assert_eq!(git(&repo, &["show", "feat:a"])?, b"edited");
        assert!(!log.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_rebase_in_progress() -> TestResult {
        let (repo, wt) = feat_worktree("close-rebase")?;
        create_dir_all(wt.join(git_path(&wt, "rebase-merge")?))?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::OperationInProgress { operation: "rebase", .. })));
        assert!(wt.exists());
        assert_eq!(Worktree::list(Some(&repo))?.len(), 2);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_repository_missing_from_main_checkout() -> TestResult {
        let (repo, wt) = feat_worktree("close-nested")?;
        let nested = wt.join("nested");
        create_dir_all(&nested)?;
        git(&nested, &["init", "-q"])?;
        std::fs::write(nested.join("n"), "n")?;
        git(&nested, &["add", "n"])?;
        commit(&nested)?;
        std::fs::write(wt.join("a"), "edited")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { matching, .. }) if matching == repo.join("nested")));
        assert!(git(&nested, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok());
        assert_eq!(std::fs::read(wt.join("a"))?, b"edited");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"c\n");
        Ok(remove_temp(&repo)?)
    }

    fn push_to_new_remote(nested: &Path, origin: &Path) -> Result<(), WorktreeErr> {
        git(nested, &["init", "-q", "--bare", &origin.to_string_lossy()])?;
        git(nested, &["remote", "add", "origin", &origin.to_string_lossy()])?;
        git(nested, &["push", "-q", "origin", "--all"])?;
        Ok(())
    }

    fn nested_repository_with_remote(name: &str) -> Result<(PathBuf, PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let (repo, wt) = feat_worktree(name)?;
        std::fs::write(repo.join(".git/info/exclude"), ".build/\n")?;
        let nested = wt.join(".build/checkouts/pkg");
        create_dir_all(&nested)?;
        git(&nested, &["init", "-q"])?;
        std::fs::write(nested.join("n"), "n")?;
        git(&nested, &["add", "n"])?;
        commit(&nested)?;
        push_to_new_remote(&nested, &repo.with_file_name("pkg-origin.git"))?;
        Ok((repo, wt, nested))
    }

    #[test]
    fn close_removes_nested_repository_its_remote_tracking_refs_hold_without_main_checkout_copy() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-remote-held")?;
        git(&nested, &["checkout", "-q", "--detach"])?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert!(!wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_removes_nested_repository_its_remote_tracking_refs_hold_despite_unpushed_tag() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-remote-held-tag")?;
        let off_branch = git(&nested, &["-c", "user.name=a", "-c", "user.email=a@b", "commit-tree", "HEAD^{tree}", "-m", "off-branch"])?;
        git(&nested, &["tag", "v1", String::from_utf8(off_branch)?.trim_end()])?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert!(!wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_commit_no_remote_tracking_ref_holds() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-unpushed")?;
        git(&nested, &["commit", "-q", "--allow-empty", "-m", "unpushed"])?;
        let head = git(&nested, &["rev-parse", "HEAD"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { matching, .. }) if matching == repo.join(".build/checkouts/pkg")));
        assert_eq!(git(&nested, &["rev-parse", "HEAD"])?, head);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_unpushed_branch_although_remote_tracking_refs_hold_head() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-unpushed-branch")?;
        git(&nested, &["checkout", "-q", "-b", "wip"])?;
        git(&nested, &["commit", "-q", "--allow-empty", "-m", "wip"])?;
        git(&nested, &["checkout", "-q", "-"])?;
        let wip = git(&nested, &["rev-parse", "wip"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { matching, .. }) if matching == repo.join(".build/checkouts/pkg")));
        assert!(wt.exists());
        assert_eq!(git(&nested, &["rev-parse", "wip"])?, wip);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_detached_unpushed_head_although_remote_tracking_refs_hold_its_parent() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-detached-unpushed")?;
        git(&nested, &["checkout", "-q", "--detach"])?;
        git(&nested, &["commit", "-q", "--allow-empty", "-m", "detached-unpushed"])?;
        let head = git(&nested, &["rev-parse", "HEAD"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { matching, .. }) if matching == repo.join(".build/checkouts/pkg")));
        assert!(wt.exists());
        assert_eq!(git(&nested, &["rev-parse", "HEAD"])?, head);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_stash_although_remote_tracking_refs_hold_head() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-remote-held-stash")?;
        std::fs::write(nested.join("n"), "edited")?;
        git(&nested, &["stash", "-q"])?;
        let stash = git(&nested, &["rev-parse", "refs/stash"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { matching, .. }) if matching == repo.join(".build/checkouts/pkg")));
        assert!(wt.exists());
        assert_eq!(git(&nested, &["rev-parse", "refs/stash"])?, stash);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_changes_although_remote_tracking_refs_hold_its_commits() -> TestResult {
        let (repo, wt, nested) = nested_repository_with_remote("close-nested-remote-held-changes")?;
        std::fs::write(nested.join("n"), "edited")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { .. })));
        assert_eq!(std::fs::read(nested.join("n"))?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    fn nested_copy_worktree(name: &str) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let repo = temp_repo(name)?;
        git(&repo, &["config", "user.name", "a"])?;
        git(&repo, &["config", "user.email", "a@b"])?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "a"])?;
        commit(&repo)?;
        std::fs::write(repo.join(".git/info/exclude"), "vendor/\n")?;
        let main_copy = repo.join("vendor/x");
        create_dir_all(&main_copy)?;
        git(&main_copy, &["init", "-q"])?;
        git(&main_copy, &["config", "user.name", "a"])?;
        git(&main_copy, &["config", "user.email", "a@b"])?;
        std::fs::write(main_copy.join("n"), "n")?;
        git(&main_copy, &["add", "n"])?;
        commit(&main_copy)?;
        let wt = Worktree::create(&repo, Some("feat"), None, false)?.worktree.path;
        Ok((repo, main_copy, wt, PathBuf::from("vendor/x")))
    }

    #[test]
    fn close_skips_nested_repository_with_nothing_main_checkout_lacks() -> TestResult {
        let (repo, main_copy, wt, _) = nested_copy_worktree("close-nested-clean")?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert!(!wt.exists());
        assert_eq!(git(&main_copy, &["for-each-ref", "refs/heads/wf"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_checkpoints_nested_changes_into_main_checkout_copy() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-changes")?;
        let copy = wt.join(&relative);
        std::fs::write(copy.join("n"), "edited")?;
        std::fs::write(copy.join("u"), "untracked")?;
        let branches = git(&main_copy, &["for-each-ref"])?;
        let wts = Worktree::list(Some(&repo))?;
        let closed = Worktree::find(&wts, "feat").ok_or("no feat worktree")?.close(&wts, false, None)?;
        assert!(!wt.exists());
        assert_eq!(closed.nested_checkpoints.iter().map(|n| (n.path.clone(), n.branch.clone())).collect::<Vec<_>>(), vec![(relative, "wf/checkpoint/feat".to_owned())]);
        assert_eq!(git(&main_copy, &["show", "wf/checkpoint/feat:n"])?, b"edited");
        assert_eq!(git(&main_copy, &["show", "wf/checkpoint/feat:u"])?, b"untracked");
        assert_eq!(git(&main_copy, &["for-each-ref", "--exclude=refs/heads/wf/checkpoint/feat"])?, branches);
        assert_eq!(git(&main_copy, &["status", "--porcelain"])?, b"");
        assert_eq!(std::fs::read(main_copy.join("n"))?, b"n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_sends_new_nested_commit_to_main_checkout_copy() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-commit")?;
        let copy = wt.join(relative);
        std::fs::write(copy.join("n"), "committed")?;
        git(&copy, &["add", "n"])?;
        commit(&copy)?;
        let head = git(&copy, &["rev-parse", "HEAD"])?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert_eq!(git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?, head);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_branch_main_checkout_copy_lacks() -> TestResult {
        let (repo, _, wt, relative) = nested_copy_worktree("close-nested-other-branch")?;
        let copy = wt.join(relative);
        git(&copy, &["checkout", "-q", "-b", "side"])?;
        git(&copy, &["commit", "-q", "--allow-empty", "-m", "side"])?;
        git(&copy, &["checkout", "-q", "-"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedReferenceMissing { reference, .. }) if reference == "refs/heads/side"));
        assert!(git(&copy, &["rev-parse", "--verify", "-q", "side"]).is_ok());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_removes_nested_branch_main_checkout_copy_lacks_when_remote_tracking_ref_holds_it() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-other-branch-pushed")?;
        let copy = wt.join(relative);
        git(&copy, &["checkout", "-q", "-b", "side"])?;
        git(&copy, &["commit", "-q", "--allow-empty", "-m", "side"])?;
        push_to_new_remote(&copy, &repo.with_file_name("x-origin.git"))?;
        git(&copy, &["checkout", "-q", "-"])?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert!(!wt.exists());
        assert_eq!(git(&main_copy, &["for-each-ref", "refs/heads/wf"])?, b"");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_stash_entry_main_checkout_copy_lacks() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-stash")?;
        let copy = wt.join(relative);
        std::fs::write(copy.join("n"), "precious")?;
        git(&copy, &["stash", "-q"])?;
        std::fs::write(copy.join("n"), "newer")?;
        git(&copy, &["stash", "-q"])?;
        git(&main_copy, &["fetch", "-q", &copy.display().to_string(), "refs/stash:refs/tags/newer"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedReferenceMissing { reference, .. }) if reference == "refs/stash@{1}"));
        assert_eq!(git(&copy, &["show", "stash@{1}:n"])?, b"precious");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_sends_nested_head_main_checkout_copy_has_only_as_dangling_commit() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-dangling")?;
        let copy = wt.join(relative);
        git(&copy, &["commit", "-q", "--allow-empty", "-m", "dangling"])?;
        git(&main_copy, &["fetch", "-q", &copy.display().to_string(), "HEAD:refs/heads/fetched"])?;
        git(&main_copy, &["branch", "-q", "-D", "fetched"])?;
        let head = git(&copy, &["rev-parse", "HEAD"])?;
        assert_eq!(git(&main_copy, &["cat-file", "-t", String::from_utf8(head.clone())?.trim_end()])?, b"commit\n");
        assert_eq!(close(&repo, &wt, false)?, None);
        assert_eq!(git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?, head);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_matching_path_that_resolves_to_main_repository() -> TestResult {
        let (repo, wt) = feat_worktree("close-nested-matching-main")?;
        std::fs::write(repo.join(".git/info/exclude"), "vendor/\n")?;
        let nested = wt.join("vendor/x");
        create_dir_all(&nested)?;
        git(&nested, &["init", "-q"])?;
        std::fs::write(nested.join("n"), "n")?;
        git(&nested, &["add", "n"])?;
        commit(&nested)?;
        create_dir_all(repo.join("vendor"))?;
        std::os::unix::fs::symlink(&repo, repo.join("vendor/x"))?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { .. })));
        std::fs::remove_file(repo.join("vendor/x"))?;
        git(&repo, &["worktree", "add", "-q", "-b", "other", &repo.join("vendor/x").display().to_string()])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { .. })));
        assert_eq!(git(&repo, &["for-each-ref", "refs/heads/wf"])?, b"");
        assert!(wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_unborn_nested_repository_that_is_not_ignored() -> TestResult {
        let (repo, wt) = feat_worktree("close-nested-unborn")?;
        let nested = wt.join("lib");
        create_dir_all(&nested)?;
        git(&nested, &["init", "-q"])?;
        std::fs::write(nested.join("u"), "untracked")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedRepository { nested: refused, .. }) if refused == nested));
        assert_eq!(std::fs::read(nested.join("u"))?, b"untracked");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_checkpoint_branch_name_git_rejects_or_main_checkout_copy_blocks() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-branch-name")?;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        git(&main_copy, &["branch", "wf/checkpoint/feat/old"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::CheckpointBranchBlocked { existing, .. }) if existing == "refs/heads/wf/checkpoint/feat/old"));
        let spaced = repo.with_file_name("a b");
        git(&repo, &["worktree", "add", "-q", "--detach", &spaced.display().to_string()])?;
        git(&repo, &["clone", "-q", &main_copy.display().to_string(), &spaced.join(&relative).display().to_string()])?;
        std::fs::write(spaced.join(&relative).join("n"), "edited")?;
        assert!(matches!(close(&repo, &spaced, false), Err(WorktreeErr::CheckpointBranchInvalid { branch, .. }) if branch == "wf/checkpoint/a b"));
        assert_eq!(std::fs::read(spaced.join(&relative).join("n"))?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_checkpoint_branch_the_nested_checkpoint_does_not_build_on() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-diverged")?;
        git(&main_copy, &["commit", "-q", "--allow-empty", "-m", "other"])?;
        git(&main_copy, &["branch", "wf/checkpoint/feat"])?;
        let other = git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        std::fs::write(wt.join("a"), "edited")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::CheckpointBranchDiverged { branch, .. }) if branch == "wf/checkpoint/feat"));
        assert_eq!(git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?, other);
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"c\n");
        assert_eq!(std::fs::read(wt.join(&relative).join("n"))?, b"edited");
        assert_eq!(std::fs::read(wt.join("a"))?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    fn second_nested_copy(repo: &Path, main_copy: &Path, wt: &Path) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let main_other = repo.join("vendor/y");
        git(repo, &["clone", "-q", &main_copy.display().to_string(), &main_other.display().to_string()])?;
        let other = wt.join("vendor/y");
        git(repo, &["clone", "-q", &main_other.display().to_string(), &other.display().to_string()])?;
        Ok((main_other, other))
    }

    fn all_refs(repos: &[&Path]) -> Result<Vec<Vec<u8>>, WorktreeErr> {
        repos.iter().map(|repo| git(repo, &["for-each-ref"])).collect()
    }

    #[test]
    fn close_refuses_checkpoint_branch_checked_out_in_main_checkout_copy_before_any_push() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-checked-out")?;
        let (main_other, other) = second_nested_copy(&repo, &main_copy, &wt)?;
        let checkout = repo.with_file_name("checkout");
        git(&main_copy, &["worktree", "add", "-q", "-b", "wf/checkpoint/feat", &checkout.display().to_string()])?;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        std::fs::write(other.join("n"), "edited")?;
        std::fs::write(wt.join("a"), "edited")?;
        let refs = all_refs(&[&repo, &main_copy, &main_other])?;
        let closed = close(&repo, &wt, false);
        assert_eq!(all_refs(&[&repo, &main_copy, &main_other])?, refs);
        assert!(matches!(closed, Err(WorktreeErr::CheckpointBranchCheckedOut { worktree, .. }) if worktree == checkout));
        assert_eq!(std::fs::read(other.join("n"))?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_checkpoint_branch_blocked_by_other_case_branch_before_any_push() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-other-case")?;
        let (main_other, other) = second_nested_copy(&repo, &main_copy, &wt)?;
        git(&main_copy, &["branch", "Wf"])?;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        std::fs::write(other.join("n"), "edited")?;
        std::fs::write(wt.join("a"), "edited")?;
        let refs = all_refs(&[&repo, &main_copy, &main_other])?;
        let closed = close(&repo, &wt, false);
        if main_copy.join(".GIT").exists() {
            assert_eq!(all_refs(&[&repo, &main_copy, &main_other])?, refs);
            assert!(matches!(closed, Err(WorktreeErr::CheckpointBranchUnwritable { matching, .. }) if matching == main_copy));
            assert_eq!(std::fs::read(other.join("n"))?, b"edited");
        } else {
            closed?;
            assert_eq!(git(&main_copy, &["show", "wf/checkpoint/feat:n"])?, b"edited");
        }
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_reuses_earlier_nested_checkpoint_with_same_tree_and_parents() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-retry")?;
        let copy = wt.join(&relative);
        std::fs::write(copy.join("n"), "edited")?;
        git(&copy, &["add", "n"])?;
        let tree = String::from_utf8(git(&copy, &["write-tree"])?)?;
        let earlier = String::from_utf8(git(&copy, &["-c", "user.name=a", "-c", "user.email=a@b", "commit-tree", tree.trim_end(), "-p", "HEAD", "-m", "earlier"])?)?;
        let earlier = earlier.trim_end();
        git(&copy, &["push", "-q", &main_copy.display().to_string(), &format!("{earlier}:refs/heads/wf/checkpoint/feat")])?;
        let wts = Worktree::list(Some(&repo))?;
        let closed = Worktree::find(&wts, "feat").ok_or("no feat worktree")?.close(&wts, false, None)?;
        assert_eq!(git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?, format!("{earlier}\n").into_bytes());
        assert_eq!(closed.nested_checkpoints.iter().map(|n| format!("{}\n", n.sha).into_bytes()).collect::<Vec<_>>(), vec![git(&main_copy, &["rev-parse", "--short", earlier])?]);
        assert!(!wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_moves_checkpoint_branch_from_earlier_checkpoint_to_nested_commit_with_same_tree_and_parents() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-user-commit")?;
        let copy = wt.join(&relative);
        std::fs::write(copy.join("n"), "edited")?;
        git(&copy, &["add", "n"])?;
        let tree = String::from_utf8(git(&copy, &["write-tree"])?)?;
        let earlier = String::from_utf8(git(&copy, &["-c", "user.name=a", "-c", "user.email=a@b", "commit-tree", tree.trim_end(), "-p", "HEAD", "-m", "wf: checkpoint"])?)?;
        git(&copy, &["push", "-q", &main_copy.display().to_string(), &format!("{}:refs/heads/wf/checkpoint/feat", earlier.trim_end())])?;
        git(&copy, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "user"])?;
        let head = git(&copy, &["rev-parse", "HEAD"])?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert_eq!(git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?, head);
        assert_eq!(git(&main_copy, &["log", "-1", "--format=%s", "wf/checkpoint/feat"])?, b"user\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_moving_checkpoint_branch_off_user_commit_with_same_tree_and_parents() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-user-branch-commit")?;
        let copy = wt.join(&relative);
        std::fs::write(copy.join("n"), "edited")?;
        git(&copy, &["add", "n"])?;
        git(&copy, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "release notes v2"])?;
        git(&copy, &["push", "-q", &main_copy.display().to_string(), "HEAD:refs/heads/wf/checkpoint/feat"])?;
        let release_notes = git(&copy, &["rev-parse", "HEAD"])?;
        git(&copy, &["reset", "-q", "--soft", "HEAD~1"])?;
        git(&copy, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "wip"])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::CheckpointBranchDiverged { branch, .. }) if branch == "wf/checkpoint/feat"));
        assert_eq!(git(&main_copy, &["rev-parse", "wf/checkpoint/feat"])?, release_notes);
        assert!(wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_two_nested_repositories_checkpointing_into_one_repository_before_any_branch_moves() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-shared-repository")?;
        git(&main_copy, &["worktree", "add", "-q", "-b", "ybr", &repo.join("vendor/y").display().to_string()])?;
        let other = wt.join("vendor/y");
        let _ = std::fs::remove_dir_all(&other);
        git(&repo, &["clone", "-q", &main_copy.display().to_string(), &other.display().to_string()])?;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        std::fs::write(other.join("n"), "edited")?;
        let refs = all_refs(&[&repo, &main_copy])?;
        let closed = close(&repo, &wt, false);
        assert_eq!(all_refs(&[&repo, &main_copy])?, refs);
        assert!(matches!(&closed, Err(e @ WorktreeErr::CheckpointRepositoryShared { .. }) if e.is_force_hint()), "{:?}", closed.err());
        assert!(wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_shallow_nested_repository_whose_history_main_checkout_copy_lacks_before_any_branch_moves() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-shallow")?;
        let (main_other, other) = second_nested_copy(&repo, &main_copy, &wt)?;
        let upstream = repo.with_file_name("upstream");
        git(&repo, &["clone", "-q", &main_copy.display().to_string(), &upstream.display().to_string()])?;
        git(&upstream, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "boundary parent"])?;
        git(&upstream, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "boundary"])?;
        let shallow = wt.join(&relative);
        std::fs::remove_dir_all(&shallow)?;
        git(&repo, &["clone", "-q", "--depth", "1", &format!("file://{}", upstream.display()), &shallow.display().to_string()])?;
        std::fs::write(shallow.join("n"), "edited")?;
        std::fs::write(other.join("n"), "edited")?;
        std::fs::write(wt.join("a"), "edited")?;
        let refs = all_refs(&[&repo, &main_copy, &main_other])?;
        let closed = close(&repo, &wt, false);
        assert_eq!(all_refs(&[&repo, &main_copy, &main_other])?, refs);
        assert!(matches!(&closed, Err(e @ WorktreeErr::CheckpointCopyFailed { matching, .. }) if *matching == main_copy && e.is_force_hint()), "{:?}", closed.err());
        assert!(!main_copy.join(".git/shallow").exists());
        assert_eq!(std::fs::read(shallow.join("n"))?, b"edited");
        assert_eq!(std::fs::read(wt.join("a"))?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_moves_checkpoint_branch_hidden_from_receive_pack() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-hidden")?;
        git(&main_copy, &["config", "receive.hideRefs", "refs/heads/wf"])?;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        close(&repo, &wt, false)?;
        assert_eq!(git(&main_copy, &["show", "wf/checkpoint/feat:n"])?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_skips_blocked_checkpoint_branch_of_clean_nested_repository() -> TestResult {
        let (repo, main_copy, wt, _) = nested_copy_worktree("close-nested-clean-blocked")?;
        git(&main_copy, &["branch", "wf/checkpoint/feat/old"])?;
        let refs = all_refs(&[&repo, &main_copy])?;
        assert_eq!(close(&repo, &wt, false)?, None);
        assert!(!wt.exists());
        assert_eq!(all_refs(&[&repo, &main_copy])?, refs);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_nested_linked_worktree_of_main_checkout_copy() -> TestResult {
        let (repo, main_copy, wt, relative) = nested_copy_worktree("close-nested-linked")?;
        let nested = wt.join(&relative);
        std::fs::remove_dir_all(&nested)?;
        git(&main_copy, &["worktree", "add", "-q", "-b", "side", &nested.display().to_string()])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedRepository { nested: refused, .. }) if refused == nested));
        assert!(wt.exists());
        assert_eq!(Worktree::list(Some(&main_copy))?.len(), 2);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_nested_checkpoint_runs_no_hooks_in_main_checkout_copy() -> TestResult {
        let (repo, main_copy, _, relative) = nested_copy_worktree("close-nested-hooks")?;
        let log = repo.with_file_name("hooks.log");
        for hook in ["pre-receive", "update", "post-receive", "post-update", "reference-transaction"] {
            let script = main_copy.join(".git/hooks").join(hook);
            std::fs::write(&script, format!("#!/bin/sh\necho {hook} >> '{}'\nexit 1\n", log.display()))?;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        }
        let script = repo.with_file_name("config-hook");
        std::fs::write(&script, format!("#!/bin/sh\necho config >> '{}'\nexit 1\n", log.display()))?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        git(&main_copy, &["config", "hook.wf.command", &script.display().to_string()])?;
        for event in ["pre-receive", "update", "post-receive", "reference-transaction"] {
            git(&main_copy, &["config", "--add", "hook.wf.event", event])?;
        }
        let wt = Worktree::create(&repo, Some("hooked"), None, false)?.worktree.path;
        std::fs::write(wt.join(&relative).join("n"), "edited")?;
        close(&repo, &wt, false)?;
        assert_eq!(git(&main_copy, &["show", "wf/checkpoint/hooked:n"])?, b"edited");
        assert!(!log.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_failed_checkpoint_leaves_index_unchanged() -> TestResult {
        let (repo, wt) = feat_worktree("close-failed")?;
        git(&repo, &["config", "user.name", ""])?;
        std::fs::write(wt.join("a"), "staged")?;
        git(&wt, &["add", "a"])?;
        std::fs::write(wt.join("a"), "unstaged")?;
        std::fs::write(wt.join("new"), "untracked")?;
        let status = git(&wt, &["status", "--porcelain"])?;
        assert!(close(&repo, &wt, false).is_err());
        assert_eq!(git(&wt, &["status", "--porcelain"])?, status);
        assert_eq!(status, b"MM a\n?? new\n");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"c\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_checkpoints_edits_hidden_by_skip_worktree_and_assume_unchanged() -> TestResult {
        let (repo, wt) = feat_worktree("close-flagged")?;
        std::fs::write(wt.join("b"), "b")?;
        git(&wt, &["add", "b"])?;
        commit(&wt)?;
        git(&wt, &["update-index", "--skip-worktree", "a"])?;
        git(&wt, &["update-index", "--assume-unchanged", "b"])?;
        std::fs::write(wt.join("a"), "A")?;
        std::fs::write(wt.join("b"), "B")?;
        git(&wt, &["update-index", "-q", "--refresh"])?;
        assert!(close(&repo, &wt, false)?.is_some());
        assert_eq!(git(&repo, &["show", "feat:a"])?, b"A");
        assert_eq!(git(&repo, &["show", "feat:b"])?, b"B");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_drops_deleted_assume_unchanged_file_from_checkpoint() -> TestResult {
        let (repo, wt) = feat_worktree("close-assumed-deleted")?;
        std::fs::write(wt.join("b"), "b")?;
        git(&wt, &["add", "b"])?;
        commit(&wt)?;
        git(&wt, &["update-index", "--assume-unchanged", "a"])?;
        std::fs::remove_file(wt.join("a"))?;
        assert!(close(&repo, &wt, false)?.is_some());
        assert_eq!(git(&repo, &["ls-tree", "--name-only", "feat"])?, b"b\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_checkpoints_folder_replacing_skip_worktree_file() -> TestResult {
        let (repo, wt) = feat_worktree("close-flagged-folder")?;
        git(&wt, &["update-index", "--skip-worktree", "a"])?;
        std::fs::remove_file(wt.join("a"))?;
        create_dir_all(wt.join("a"))?;
        std::fs::write(wt.join("a/inner"), "inner")?;
        assert!(close(&repo, &wt, false)?.is_some());
        assert_eq!(git(&repo, &["ls-tree", "-r", "--name-only", "feat"])?, b"a/inner\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_unborn_branch_checkpoints_only_when_changed() -> TestResult {
        let (repo, _) = feat_worktree("close-unborn")?;
        let worktrees = repo.with_file_name("repo.worktrees");
        let clean = worktrees.join("clean");
        let changed = worktrees.join("changed");
        git(&repo, &["worktree", "add", "-q", "--orphan", "-b", "clean", &clean.to_string_lossy()])?;
        git(&repo, &["worktree", "add", "-q", "--orphan", "-b", "changed", &changed.to_string_lossy()])?;
        std::fs::write(changed.join("new"), "new")?;
        assert_eq!(close(&repo, &clean, false)?, None);
        assert!(!clean.exists());
        assert!(git(&repo, &["rev-parse", "--verify", "-q", "clean"]).is_err());
        assert!(close(&repo, &changed, false)?.is_some());
        assert_eq!(git(&repo, &["ls-tree", "--name-only", "changed"])?, b"new\n");
        assert!(git(&repo, &["rev-parse", "--verify", "-q", "changed^"]).is_err());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_empty_no_checkout_worktree_makes_no_checkpoint() -> TestResult {
        let (repo, _) = feat_worktree("close-no-checkout")?;
        let path = repo.with_file_name("repo.worktrees").join("noco");
        git(&repo, &["worktree", "add", "-q", "--no-checkout", "-b", "noco", &path.to_string_lossy()])?;
        let tip = git(&repo, &["rev-parse", "noco"])?;
        assert_eq!(close(&repo, &path, false)?, None);
        assert!(!path.exists());
        assert_eq!(git(&repo, &["rev-parse", "noco"])?, tip);
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_no_checkout_worktree_with_index_follows_git_staged_deletions() -> TestResult {
        let (repo, _) = feat_worktree("close-no-checkout-index")?;
        let path = repo.with_file_name("repo.worktrees").join("noco");
        git(&repo, &["worktree", "add", "-q", "--no-checkout", "-b", "noco", &path.to_string_lossy()])?;
        std::fs::write(path.join("new"), "new")?;
        git(&path, &["add", "new"])?;
        assert!(close(&repo, &path, false)?.is_some());
        assert_eq!(git(&repo, &["ls-tree", "-r", "--name-only", "noco"])?, b"new\n");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "noco"])?, b"wf: checkpoint\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_index_lock_with_and_without_force() -> TestResult {
        let (repo, wt) = feat_worktree("close-index-lock")?;
        std::fs::write(wt.join("a"), "edited")?;
        std::fs::write(wt.join(git_path(&wt, "index.lock")?), "")?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::IndexLocked(_))));
        assert!(matches!(close(&repo, &wt, true), Err(WorktreeErr::IndexLocked(_))));
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"c\n");
        assert_eq!(std::fs::read(wt.join("a"))?, b"edited");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_reports_checkpoint_when_removal_fails() -> TestResult {
        let (repo, wt) = feat_worktree("close-remove-fails")?;
        std::fs::write(wt.join("a"), "edited")?;
        assert!(Command::new("chflags").arg("uchg").arg(wt.join("a")).status()?.success());
        let closed = close(&repo, &wt, false);
        assert!(Command::new("chflags").arg("nouchg").arg(wt.join("a")).status()?.success());
        let Err(WorktreeErr::RemoveAfterCheckpoint { sha, .. }) = closed else { return Err("expected RemoveAfterCheckpoint".into()) };
        assert_eq!(git(&repo, &["rev-parse", "--short", "feat"])?, format!("{sha}\n").into_bytes());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_locked_worktree_with_and_without_force() -> TestResult {
        let (repo, wt) = feat_worktree("close-locked")?;
        std::fs::write(wt.join("a"), "edited")?;
        git(&repo, &["worktree", "lock", &wt.to_string_lossy()])?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::Locked(_))));
        assert!(matches!(close(&repo, &wt, true), Err(WorktreeErr::Locked(_))));
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"c\n");
        assert_eq!(std::fs::read(wt.join("a"))?, b"edited");
        git(&repo, &["worktree", "unlock", &wt.to_string_lossy()])?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_inner_worktree_registered_with_other_case() -> TestResult {
        let (repo, wt) = feat_worktree("close-inner-other-case")?;
        std::fs::write(repo.join(".git/info/exclude"), ".wt/\n")?;
        let inner = wt.with_file_name("FEAT").join(".wt/inner");
        git(&repo, &["worktree", "add", "-q", "-b", "inner", &inner.to_string_lossy()])?;
        std::fs::write(inner.join("a"), "inner work")?;
        assert!(Worktree::list(Some(&repo))?.iter().any(|w| w.path == inner));
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::ContainsWorktree { .. })));
        assert!(matches!(close(&repo, &wt, true), Err(WorktreeErr::ContainsWorktree { .. })));
        assert_eq!(std::fs::read(inner.join("a"))?, b"inner work");
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "feat"])?, b"c\n");
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_force_removes_worktree_with_prunable_inner_worktree() -> TestResult {
        let (repo, wt) = feat_worktree("close-prunable-inner")?;
        std::fs::write(repo.join(".git/info/exclude"), ".wt/\n")?;
        let inner = wt.join(".wt/inner");
        git(&repo, &["worktree", "add", "-q", "-b", "inner", &inner.to_string_lossy()])?;
        std::fs::remove_dir_all(&inner)?;
        close(&repo, &wt, true)?;
        assert!(!wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_submodule_repository_left_in_worktree_git_dir() -> TestResult {
        let sub = temp_repo("close-modules-sub")?;
        std::fs::write(sub.join("s"), "s")?;
        git(&sub, &["add", "s"])?;
        commit(&sub)?;
        let (repo, wt) = feat_worktree("close-modules")?;
        git(&wt, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &sub.to_string_lossy(), "sm"])?;
        commit(&wt)?;
        std::fs::write(wt.join("sm/t"), "t")?;
        git(&wt.join("sm"), &["add", "t"])?;
        commit(&wt.join("sm"))?;
        let unpushed = git(&wt.join("sm"), &["rev-parse", "HEAD"])?;
        git(&wt, &["submodule", "deinit", "-q", "-f", "sm"])?;
        let modules = wt.join(git_path(&wt, "modules")?);
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NestedRepository { nested, .. }) if nested == modules));
        assert_eq!(git(&modules.join("sm"), &["rev-parse", "HEAD"])?, unpushed);
        remove_temp(&sub)?;
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_unreadable_folder() -> TestResult {
        let (repo, wt) = feat_worktree("close-unreadable")?;
        create_dir_all(wt.join("locked"))?;
        std::fs::set_permissions(wt.join("locked"), std::fs::Permissions::from_mode(0o000))?;
        let closed = close(&repo, &wt, false);
        let forced = close(&repo, &wt, true);
        std::fs::set_permissions(wt.join("locked"), std::fs::Permissions::from_mode(0o755))?;
        assert!(matches!(closed, Err(WorktreeErr::Unreadable { .. })));
        assert!(matches!(forced, Err(WorktreeErr::Unreadable { .. })));
        assert!(wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_refuses_plain_repository_in_ignored_folder_without_force() -> TestResult {
        let (repo, wt) = feat_worktree("close-ignored-repository")?;
        std::fs::write(repo.join(".git/info/exclude"), "ignored/\n")?;
        let nested = wt.join("ignored/repo");
        create_dir_all(&nested)?;
        git(&nested, &["init", "-q"])?;
        std::fs::write(nested.join("n"), "n")?;
        git(&nested, &["add", "n"])?;
        commit(&nested)?;
        assert!(matches!(close(&repo, &wt, false), Err(WorktreeErr::NoMatchingRepository { .. })));
        assert!(git(&nested, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok());
        assert_eq!(close(&repo, &wt, true)?, None);
        assert!(!wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn close_from_current_directory_with_other_case() -> TestResult {
        let (repo, wt) = feat_worktree("close-current-other-case")?;
        create_dir_all(wt.join("sub"))?;
        let wts = Worktree::list(Some(&repo))?;
        let current = Worktree::containing(&wts, &wt.with_file_name("FEAT").join("sub")).ok_or("no worktree contains the other-case path")?;
        assert_eq!(current.path, wt);
        current.close(&wts, false, None)?;
        assert!(!wt.exists());
        Ok(remove_temp(&repo)?)
    }

    #[test]
    fn create_failure_removes_worktree_holding_read_only_copied_directories() -> TestResult {
        let repo = temp_repo("failure")?;
        std::fs::write(repo.join("a"), "a")?;
        git(&repo, &["add", "a"])?;
        commit(&repo)?;
        let read_only = ["r1", "r3", "r4", "r5"];
        for name in read_only {
            create_dir_all(repo.join(name))?;
            std::fs::write(repo.join(name).join("f"), "f")?;
            std::fs::set_permissions(repo.join(name), std::fs::Permissions::from_mode(0o555))?;
        }
        create_dir_all(repo.join("r2/locked"))?;
        std::fs::set_permissions(repo.join("r2/locked"), std::fs::Permissions::from_mode(0o000))?;
        let created = Worktree::create(&repo, Some("bad"), None, false);
        std::fs::set_permissions(repo.join("r2/locked"), std::fs::Permissions::from_mode(0o755))?;
        for name in read_only {
            std::fs::set_permissions(repo.join(name), std::fs::Permissions::from_mode(0o755))?;
        }
        assert!(matches!(created, Err(WorktreeErr::CopyFailed { .. })));
        assert!(!repo.with_file_name("repo.worktrees").exists());
        assert_eq!(Worktree::list(Some(&repo))?.len(), 1);
        assert!(git(&repo, &["show-ref", "--verify", "--quiet", "refs/heads/bad"]).is_err());
        Ok(remove_temp(&repo)?)
    }
}

