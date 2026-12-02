use std::{collections::HashSet, path::{Path, PathBuf}, process::Command};

use thiserror::Error;
use std::io::ErrorKind;

pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    is_main: bool,
}

pub struct WorktreeStorage{
    pub allocated: u64,
    pub private: u64,
}
impl WorktreeStorage {
    fn new(allocated: u64, private: u64) -> Self {
        Self { allocated, private }
    }
    pub fn storage_saved(&self) -> u64 { self.allocated - self.private }
}

impl Worktree {

    fn new(path: PathBuf, branch: Option<String>, is_main: bool) -> Self {
        Self { path, branch, is_main }
    }

    pub fn storage_used(&self) -> Result<WorktreeStorage, WorktreeErr> { 
        let mut wt_storage = WorktreeStorage::new(0, 0);
        let mut skip: HashSet<(u64, u64)> = HashSet::new();

        #[cfg(target_os = "macos")]
        fn walk_macos(dir: &Path, usage: &mut WorktreeStorage, skip: &mut HashSet<(u64, u64)>, buf: &mut [u8]) -> Result<(), WorktreeErr> {

            use std::{io, os::fd::AsRawFd};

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
                    libc::getattrlistbulk(
                        dir_file.as_raw_fd(),
                        &mut attrlist as *mut _ as *mut libc::c_void,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                        options
                        )
                };

                if n == -1 {
                    return Err(WorktreeErr::StorageMeasurementError { path: dir.to_path_buf(), source: io::Error::last_os_error() });
                }

                if n == 0 { break }

                let mut position: usize = 0;
                // println!("n = {n}");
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

        #[cfg(not(target_os = "macos"))]
        fn walk(dir: &Path, usage: &mut WorktreeStorage, skip: &mut HashSet<(u64, u64)>) -> Result<(), WorktreeErr> {

            use std::os::unix::fs::MetadataExt;

            for entry in std::fs::read_dir(dir).map_err(|e| WorktreeErr::StorageMeasurementError {path: dir.to_path_buf(), source: e})? {
                let entry = entry.map_err(|e| WorktreeErr::StorageMeasurementError {path: dir.to_path_buf(), source: e})?;
                let meta = entry.metadata().map_err(|e| WorktreeErr::StorageMeasurementError {path: entry.path(), source: e})?;

                if meta.is_dir() {
                    walk(&entry.path(), usage, skip)?;
                } else if meta.is_file() || meta.is_symlink() {
                    if meta.nlink() > 1 {
                        let id = (meta.dev(), meta.ino());
                        if !skip.insert(id) { continue }
                    }

                    usage.allocated += meta.blocks() * 512;
                } 
            }
            Ok(())
        }
        #[cfg(target_os = "macos")]
        {
            let mut buf = vec![0u8; 64 * 1024]; // 64 KiB buffer per thread
            walk_macos(&self.path, &mut wt_storage, &mut skip, &mut buf)?;
        }

        #[cfg(not(target_os = "macos"))]
        {
            walk(&self.path, &mut wt_storage, &mut skip)?;
        }
        Ok(wt_storage)
    }

    pub fn is_main(&self) -> bool { self.is_main }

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
}

#[derive(Error, Debug)]
pub enum WorktreeErr {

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

