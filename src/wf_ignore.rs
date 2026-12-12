use std::{io::{ErrorKind, Write}, os::unix::ffi::OsStrExt, path::Path, process::Command};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use thiserror::Error;

use crate::{Worktree, WorktreeErr, git};

const HEADER: &str = "# wf: paths not copied into new worktrees. Edit freely; an empty file copies everything.\n# If you delete this file, the next wf new writes it again.\n";
const TEMP_NAME_ATTEMPTS: u32 = 16;

pub(crate) struct WfIgnore {
    pub(crate) matcher: Gitignore,
    anchored: Vec<Vec<String>>,
    is_unanchored: bool,
}

impl WfIgnore {
    pub(crate) fn load(root: &Path) -> Result<WfIgnore, WorktreeErr> {
        let path = root.join(".wf-ignore");
        let mut wf_ignore = WfIgnore { matcher: Gitignore::empty(), anchored: Vec::new(), is_unanchored: false };
        if !path.exists() { return Ok(wf_ignore) }
        let mut builder = GitignoreBuilder::new(root);
        if let Some(e) = builder.add(&path) { return Err(WorktreeErr::WfIgnoreInvalid(e)) }
        wf_ignore.matcher = builder.build().map_err(WorktreeErr::WfIgnoreInvalid)?;
        let text = std::fs::read_to_string(&path).map_err(|e| WorktreeErr::WfIgnoreInvalid(ignore::Error::Io(e)))?;
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim_end_matches(' ');
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') { continue }
            if line.contains(['\\', '[', '{']) {
                wf_ignore.is_unanchored = true;
                continue
            }
            let is_rooted = line.starts_with('/');
            let pattern = line.trim_start_matches('/').trim_end_matches('/');
            if pattern.is_empty() { continue }
            if (!is_rooted && !pattern.contains('/')) || pattern.starts_with("**") {
                wf_ignore.is_unanchored = true;
            } else {
                wf_ignore.anchored.push(pattern.split('/').map(str::to_owned).collect());
            }
        }
        Ok(wf_ignore)
    }

    pub(crate) fn may_match_below(&self, dir: &Path) -> bool {
        if self.matcher.is_empty() { return false }
        let Ok(rel) = dir.strip_prefix(self.matcher.path()) else { return true };
        let rel: Vec<&[u8]> = rel.iter().map(OsStrExt::as_bytes).collect();
        let is_anchored_reachable = self.anchored.iter().any(|pattern| {
            for (i, component) in pattern.iter().enumerate() {
                if component.contains("**") || i >= rel.len() { return true }
                if !component.contains(['*', '?']) && component.as_bytes() != rel[i] { return false }
            }
            false
        });
        is_anchored_reachable || (self.is_unanchored && self.has_ignored_below(dir))
    }

    fn has_ignored_below(&self, dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else { return true };
        for entry in entries {
            let Ok(entry) = entry else { return true };
            let Ok(file_type) = entry.file_type() else { return true };
            let path = entry.path();
            if self.matcher.matched(&path, file_type.is_dir()).is_ignore() { return true }
            if file_type.is_dir() && self.has_ignored_below(&path) { return true }
        }
        false
    }
}

#[derive(Debug, Error)]
pub enum DefaultWfIgnoreErr {
    #[error("{0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Git(#[from] WorktreeErr),
}

impl Worktree {
    pub fn write_default_wf_ignore(&self) -> Result<bool, DefaultWfIgnoreErr> {
        let target = self.path.join(".wf-ignore");
        if std::fs::symlink_metadata(&target).is_ok() { return Ok(false) }
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.path)? {
            names.push(entry?.file_name());
        }
        let is_present = |name: &str| names.iter().any(|n| n == name);
        let mut content = String::from(HEADER);
        let is_python = ["pyproject.toml", "setup.py", "uv.lock"].iter().any(|name| is_present(name))
            || names.iter().any(|n| n.to_str().is_some_and(|n| n.starts_with("requirements") && n.ends_with(".txt")));
        if is_python {
            content.push_str("\n# Python: the venv's scripts point at the main checkout\n.venv/\nvenv/\n");
        }
        if is_present(".envrc") {
            content.push_str("\n# direnv: the cached environment points at the main checkout\n.direnv/\n");
        }
        if is_present("CMakeLists.txt") {
            content.push_str("\n# CMake: the build cache records the main checkout's path\nCMakeCache.txt\nCMakeFiles/\n");
        }
        if !git(&self.path, &["ls-files", "-z", "--", ":(glob)**/pubspec.yaml"])?.is_empty() {
            content.push_str("\n# Flutter: the generated settings point at the main checkout\n**/ios/Flutter/Generated.xcconfig\n**/ios/Flutter/flutter_export_environment.sh\n");
        }
        if is_present("MODULE.bazel") || is_present("WORKSPACE") {
            content.push_str("\n# Bazel: the bazel-* links point at the main checkout's build output\n/bazel-*\n");
        }
        if is_present("Cargo.toml") {
            let grep = Command::new("git")
                .current_dir(&self.path)
                .args(["grep", "--text", "-h", "--no-line-number", "--no-column", "--no-color", "--no-recurse-submodules", "-F", "-e", "env!(\"CARGO_BIN_EXE_", "-e", "env!(\"CARGO_MANIFEST_DIR\")", "--", "*.rs"])
                .output()?;
            match grep.status.code() {
                Some(0 | 1) => {
                    if grep.stdout.split(|byte| *byte == b'\n').any(|line| !line.is_empty() && !line.trim_ascii_start().starts_with(b"//")) {
                        content.push_str("\n# Rust: the build bakes in the main checkout's path through env!\n/target/\n");
                    }
                }
                _ => return Err(WorktreeErr::GitFailed(String::from_utf8_lossy(&grep.stderr).trim().to_owned()).into()),
            }
        }
        if content.len() == HEADER.len() { return Ok(false) }
        let pid = std::process::id();
        let temp_names = std::iter::once(format!(".wf-ignore.{pid}.tmp")).chain((1..TEMP_NAME_ATTEMPTS).map(|attempt| format!(".wf-ignore.{pid}.{attempt}.tmp")));
        let mut written = Err(std::io::Error::from(ErrorKind::AlreadyExists));
        for temp_name in temp_names {
            let temp = self.path.join(temp_name);
            let mut file = match std::fs::File::create_new(&temp) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    written = Err(e);
                    break
                }
            };
            written = file.write_all(content.as_bytes()).and_then(|()| std::fs::hard_link(&temp, &target));
            drop(file);
            let _ = std::fs::remove_file(&temp);
            break
        }
        match written {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && std::fs::symlink_metadata(&target).is_ok() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}
