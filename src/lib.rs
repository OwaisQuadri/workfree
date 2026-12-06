use std::{collections::{HashMap, HashSet}, fs::create_dir_all, path::{Path, PathBuf}, process::Command, sync::mpsc::Sender, time::Duration};

use dispatch2::DispatchQueue;
use libc::{c_void, uuid_t};
use objc2_core_foundation::{CFArray, CFString};
use objc2_core_services::{ConstFSEventStreamRef, FSEventStreamContext, FSEventStreamCreate, FSEventStreamEventFlags, FSEventStreamEventId, FSEventStreamInvalidate, FSEventStreamRelease, FSEventStreamSetDispatchQueue, FSEventStreamStart, FSEventStreamStop, kFSEventStreamCreateFlagNone, kFSEventStreamEventFlagHistoryDone};
use serde::{Deserialize, Serialize};
use std::{ptr::NonNull, fs::metadata, os::unix::fs::MetadataExt, time::SystemTime};

use thiserror::Error;
use std::io::ErrorKind;

pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    is_main: bool,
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

    fn new(path: PathBuf, branch: Option<String>, is_main: bool) -> Self {
        Self { path, branch, is_main }
    }

    pub fn storage_used(&self) -> Result<WorktreeStorage, WorktreeErr> { 
        let mut wt_storage = WorktreeStorage::new(0, 0);
        let mut skip: HashSet<(u64, u64)> = HashSet::new();

        fn walk_macos(dir: &Path, usage: &mut WorktreeStorage, skip: &mut HashSet<(u64, u64)>, buf: &mut [u8]) -> Result<(), WorktreeErr> {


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
            for subdir in subdirs {
                walk_macos(&subdir, usage, skip, buf)?;
            }
            Ok(())
        }

        let mut buf = vec![0u8; 64 * 1024];
        walk_macos(&self.path, &mut wt_storage, &mut skip, &mut buf)?;
        Ok(wt_storage)
    }

    pub fn is_main(&self) -> bool { self.is_main }

    pub fn containing<'a>(wts: &'a [Worktree], dir: &Path) -> Option<&'a Worktree> {
        wts.iter()
            .filter(|wt| dir.starts_with(&wt.path))
            .max_by_key(|wt| wt.path.as_os_str().len())
    }

    pub fn create(dir: &Path, name: Option<&str>) -> Result<Worktree, WorktreeErr> {
        let wts = Worktree::list(Some(dir))?;
        let main = wts.iter().find(|wt| wt.is_main()).ok_or(WorktreeErr::NotGitRepo)?;
        if let Some(name) = name
            && let Some(wt) = wts.iter().find(|wt| wt.branch.as_deref() == Some(name))
        {
            return Err(WorktreeErr::BranchCheckedOut(name.to_owned(), wt.path.clone()));
        }
        let source = Worktree::containing(&wts, dir).unwrap_or(main);
        let (branch, target) = main.new_location(name)?;
        source.add(&branch, &target)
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
                let is_main = i == 0;

                for line in block.lines() {
                    if let Some(_path) = line.strip_prefix("worktree ") {
                        path = Some(PathBuf::from(_path));
                    }
                    if let Some(_branch) = line.strip_prefix("branch refs/heads/") {
                        branch = Some(String::from(_branch)); 
                    }
                }
                let Some(path) = path else { continue };

                let wt = Worktree::new(path, branch, is_main);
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
        let repo = self.path.file_name().ok_or(WorktreeErr::InvalidPath)?.to_string_lossy();
        let parent = self.path.parent().ok_or(WorktreeErr::InvalidPath)?;
        let target = parent.join(format!("{repo}.worktrees")).join(folder);
        if target.exists() { return Err(WorktreeErr::TargetExists(target)) }
        Ok((branch, target))
    }

    pub fn add(&self, branch: &str, target: &Path) -> Result<Worktree, WorktreeErr> {
        let is_existing_branch = Command::new("git")
            .current_dir(&self.path)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .status()
            .map_err(|_| WorktreeErr::GitError)?
            .success();
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.path).args(["worktree", "add", "--no-checkout"]);
        if is_existing_branch {
            cmd.arg(target).arg(branch);
        } else {
            cmd.arg("-b").arg(branch).arg(target);
        }
        let out = cmd.output().map_err(|_| WorktreeErr::GitError)?;
        if !out.status.success() {
            return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&out.stderr).trim().to_owned()))
        }
        Ok(Worktree::new(target.to_path_buf(), Some(branch.to_owned()), false))
    }
}

#[derive(Error, Debug)]
pub enum WorktreeErr {

    #[error("{} already exists", .0.display())]
    TargetExists(PathBuf),

    #[error("{0} is already checked out at {path}", path = .1.display())]
    BranchCheckedOut(String, PathBuf),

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

    #[error("could not measure {path}")]
    StorageMeasurementError {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Serialize, Deserialize)]
pub struct WorktreeStorageCacheEntry {
    pub cached_at: SystemTime,
    pub since_event_id: u64,
    pub storage: WorktreeStorage,
    pub db_uuid: uuid_t
}

pub fn load_cache() -> HashMap<PathBuf, WorktreeStorageCacheEntry> {
    use std::fs::File;

    let Some(home) = std::env::home_dir() else { return HashMap::new(); };
    let path = home.join("Library/Caches/workfree/WorktreeStorageCacheEntries.json");
    File::open(&path).ok().and_then(|f| {
        serde_json::from_reader(f).ok()
    }).unwrap_or_default()
}

pub fn is_valid(path: &Path, cache: &WorktreeStorageCacheEntry) -> bool {
    let Some(elapsed) = cache.cached_at.elapsed().ok() else { return false; };
    let Some(uuid) = volume_uuid(path) else {return false;};
    elapsed < Duration::from_hours(24) && uuid == cache.db_uuid && !has_events_since(path, cache.since_event_id)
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

fn has_events_since(path: &Path, since: u64) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let info = &tx as *const Sender<bool> as *mut libc::c_void;
    let Some(path_str) = path.to_str() else {return true};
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
    if stream.is_null() { return true; }
    let queue = DispatchQueue::new("workfree.fsevents", None);
    let is_started = unsafe {
        FSEventStreamSetDispatchQueue(stream, Some(&queue));
        FSEventStreamStart(stream)
    };
    let has_events = if is_started { rx.recv().unwrap_or(true) } else { true };
    unsafe {
        FSEventStreamStop(stream);
        FSEventStreamInvalidate(stream);
    }
    queue.exec_sync(|| {});
    unsafe { FSEventStreamRelease(stream); }
    has_events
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

pub fn save(cache: &HashMap<PathBuf, WorktreeStorageCacheEntry>) {
    use std::fs::File;

    let Some(home) = std::env::home_dir() else { return };
    let folder_path = home.join("Library/Caches/workfree/");
    let path = folder_path.join("WorktreeStorageCacheEntries.json");
    _= create_dir_all(folder_path);
    _= File::create(&path).ok().and_then(|f| {
        serde_json::ser::to_writer(f, cache).ok()
    })
}

