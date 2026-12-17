use std::{path::{Path, PathBuf}, process::{Command, Output}};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
    }
    Ok(String::from_utf8(out.stdout)?)
}

struct Scratch {
    root: PathBuf,
    repo: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Result<Scratch, Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("wf-test-new-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo"))?;
        let root = root.canonicalize()?;
        let repo = root.join("repo");
        git(&repo, &["init", "-q", "-b", "main"])?;
        git(&repo, &["config", "user.name", "a"])?;
        git(&repo, &["config", "user.email", "a@b"])?;
        std::fs::write(repo.join("tracked.txt"), "one\n")?;
        std::fs::write(repo.join(".gitignore"), "build/\n.claude/\n")?;
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-q", "-m", "first"])?;
        Ok(Scratch { root, repo })
    }

    fn wf(&self, dir: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
        Ok(Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(dir).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env("WF_NO_AUTO_CLOSE", "1").args(args).output()?)
    }

    fn wf_ok(&self, dir: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
        let out = self.wf(dir, args)?;
        if !out.status.success() {
            return Err(format!("wf {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into())
        }
        Ok(out)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = Command::new("chmod").args(["-R", "u+w"]).arg(&self.root).output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn configured_worktree_dir_holds_new_worktree_that_list_open_and_close_find() -> TestResult {
    let s = Scratch::new("worktree-dir")?;
    git(&s.repo, &["config", "wf.worktreeDir", ".claude/worktrees"])?;
    let wt = s.repo.join(".claude/worktrees/feat");
    s.wf_ok(&s.repo, &["new", "feat"])?;
    assert!(wt.join("tracked.txt").is_file());
    assert!(!wt.join(".claude").exists());
    s.wf_ok(&s.repo, &["new", "fix", "--from", "main"])?;
    assert!(!s.repo.join(".claude/worktrees/fix/.claude").exists());
    assert!(!s.root.join("repo.worktrees").exists());
    let listed = String::from_utf8(s.wf_ok(&s.repo, &["list"])?.stdout)?;
    assert!(listed.contains("repo/.claude/worktrees/feat"), "{listed}");
    let opened = String::from_utf8(s.wf_ok(&s.repo, &["open", "feat"])?.stdout)?;
    assert_eq!(opened.trim_end(), wt.display().to_string());
    s.wf_ok(&s.repo, &["close", "feat"])?;
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn from_starts_new_branch_at_given_commit_instead_of_current_checkout() -> TestResult {
    let s = Scratch::new("from")?;
    let first = git(&s.repo, &["rev-parse", "HEAD"])?;
    std::fs::write(s.repo.join("tracked.txt"), "two\n")?;
    git(&s.repo, &["commit", "-q", "-am", "second"])?;
    s.wf_ok(&s.repo, &["new", "feat", "--from", first.trim_end()])?;
    let wt = s.root.join("repo.worktrees/feat");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"])?, first);
    assert_eq!(std::fs::read_to_string(wt.join("tracked.txt"))?, "one\n");
    assert_eq!(git(&wt, &["status", "--porcelain"])?, "");
    Ok(())
}

fn dirty(s: &Scratch) -> Result<String, Box<dyn std::error::Error>> {
    std::fs::write(s.repo.join("tracked.txt"), "edited\n")?;
    std::fs::write(s.repo.join("staged.txt"), "staged\n")?;
    git(&s.repo, &["add", "staged.txt"])?;
    std::fs::write(s.repo.join("untracked.txt"), "untracked\n")?;
    std::fs::create_dir_all(s.repo.join("build"))?;
    std::fs::write(s.repo.join("build/out.o"), "built\n")?;
    git(&s.repo, &["status", "--porcelain"])
}

#[test]
fn new_branch_starts_clean_without_source_changes_but_keeps_ignored_build_files() -> TestResult {
    let s = Scratch::new("clean-start")?;
    let source_status = dirty(&s)?;
    let out = s.wf_ok(&s.repo, &["new", "feat"])?;
    let wt = s.root.join("repo.worktrees/feat");
    let stderr = String::from_utf8(out.stderr)?;
    assert_eq!(git(&wt, &["status", "--porcelain"])?, "");
    assert_eq!(std::fs::read_to_string(wt.join("build/out.o"))?, "built\n");
    assert_eq!(std::fs::read_to_string(wt.join("tracked.txt"))?, "one\n");
    assert!(!wt.join("untracked.txt").exists());
    assert!(!wt.join("staged.txt").exists());
    assert_eq!(git(&s.repo, &["status", "--porcelain"])?, source_status);
    assert_eq!(std::fs::read_to_string(s.repo.join("tracked.txt"))?, "edited\n");
    assert!(stderr.contains("removed copies of 3 uncommitted changes or untracked files ("), "{stderr}");
    for path in ["tracked.txt", "staged.txt", "untracked.txt"] {
        assert!(stderr.contains(&format!("wf:   {path}\n")), "{stderr}");
    }
    Ok(())
}

fn modes_and_inodes(dir: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            if entry.file_name() == ".git" { continue }
            let metadata = entry.metadata()?;
            if metadata.is_dir() { folders.push(entry.path()) }
            found.push(format!("{} {:o} {}", entry.path().display(), metadata.mode(), metadata.ino()));
        }
    }
    found.sort();
    Ok(found)
}

fn read_only_tracked_folder(s: &Scratch) -> Result<PathBuf, Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;
    let folder = s.repo.join("tracked");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("a"), "one\n")?;
    std::fs::write(folder.join("keep"), "keep\n")?;
    std::fs::set_permissions(folder.join("keep"), std::fs::Permissions::from_mode(0o444))?;
    git(&s.repo, &["add", "-A"])?;
    git(&s.repo, &["commit", "-q", "-m", "tracked folder"])?;
    Ok(folder)
}

fn new_starts_clean_and_keeps_source(s: &Scratch, removed: usize) -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let source = modes_and_inodes(&s.repo)?;
    let source_status = git(&s.repo, &["status", "--porcelain"])?;
    let stderr = String::from_utf8(s.wf_ok(&s.repo, &["new", "feat"])?.stderr)?;
    let wt = s.root.join("repo.worktrees/feat");
    assert_eq!(git(&wt, &["status", "--porcelain"])?, "");
    assert!(stderr.contains(&format!("removed copies of {removed} ")), "{stderr}");
    assert_eq!(modes_and_inodes(&s.repo)?, source);
    assert_eq!(git(&s.repo, &["status", "--porcelain"])?, source_status);
    if wt.join("tracked/keep").exists() {
        assert_eq!(std::fs::metadata(wt.join("tracked/keep"))?.permissions().mode() & 0o777, 0o444);
    }
    Ok(())
}

#[test]
fn new_branch_drops_change_to_tracked_file_in_read_only_folder() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new("read-only-changed")?;
    let folder = read_only_tracked_folder(&s)?;
    std::fs::write(folder.join("a"), "edited\n")?;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555))?;
    new_starts_clean_and_keeps_source(&s, 1)?;
    assert_eq!(std::fs::read_to_string(s.root.join("repo.worktrees/feat/tracked/a"))?, "one\n");
    Ok(())
}

#[test]
fn new_branch_drops_untracked_file_in_read_only_tracked_folder() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new("read-only-untracked-file")?;
    let folder = read_only_tracked_folder(&s)?;
    std::fs::write(folder.join("untr"), "new\n")?;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555))?;
    new_starts_clean_and_keeps_source(&s, 1)?;
    assert!(!s.root.join("repo.worktrees/feat/tracked/untr").exists());
    Ok(())
}

#[test]
fn new_branch_removes_copy_of_nested_read_only_untracked_folders() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new("read-only-untracked")?;
    let folder = read_only_tracked_folder(&s)?;
    let gocache = folder.join("gocache");
    std::fs::create_dir_all(gocache.join("pkg/sub"))?;
    for folder in [gocache.join("pkg/sub"), gocache.join("pkg"), gocache, folder] {
        std::fs::write(folder.join("f"), "cached\n")?;
        std::fs::set_permissions(folder.join("f"), std::fs::Permissions::from_mode(0o444))?;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555))?;
    }
    new_starts_clean_and_keeps_source(&s, 2)?;
    assert!(!s.root.join("repo.worktrees/feat/tracked/gocache").exists());
    Ok(())
}

#[test]
fn new_branch_removes_copy_of_untracked_nested_repo_with_read_only_git_folder() -> TestResult {
    let s = Scratch::new("read-only-nested-git")?;
    let nested = s.repo.join("n");
    std::fs::create_dir(&nested)?;
    git(&nested, &["init", "-q"])?;
    let chmod = Command::new("chmod").args(["-R", "a-w"]).arg(nested.join(".git")).status()?;
    assert!(chmod.success());
    let nested_git = modes_and_inodes(&nested.join(".git"))?;
    new_starts_clean_and_keeps_source(&s, 1)?;
    assert!(!s.root.join("repo.worktrees/feat/n").exists());
    assert!(s.root.join("repo.worktrees/feat/.git").is_file());
    assert_eq!(modes_and_inodes(&nested.join(".git"))?, nested_git);
    Ok(())
}

#[test]
fn keep_changes_keeps_source_changes_in_new_branch() -> TestResult {
    let s = Scratch::new("keep-changes")?;
    let source_status = dirty(&s)?;
    s.wf_ok(&s.repo, &["new", "feat", "--keep-changes"])?;
    let wt = s.root.join("repo.worktrees/feat");
    assert_eq!(git(&wt, &["status", "--porcelain"])?, source_status);
    Ok(())
}

#[test]
fn new_branch_removes_copy_of_untracked_nested_repository() -> TestResult {
    let s = Scratch::new("nested-repo")?;
    let nested = s.repo.join("nested");
    std::fs::create_dir_all(&nested)?;
    git(&nested, &["init", "-q"])?;
    std::fs::write(nested.join("file.txt"), "nested\n")?;
    let first = git(&s.repo, &["rev-parse", "HEAD"])?;
    for (name, from) in [("feat", Vec::new()), ("from", vec!["--from", first.trim_end()])] {
        let stderr = String::from_utf8(s.wf_ok(&s.repo, &[&["new", name][..], &from].concat())?.stderr)?;
        let wt = s.root.join("repo.worktrees").join(name);
        assert_eq!(git(&wt, &["status", "--porcelain"])?, "");
        assert!(!wt.join("nested").exists());
        assert!(stderr.contains("wf:   nested/\n"), "{stderr}");
    }
    assert!(nested.join("file.txt").is_file());
    Ok(())
}

#[test]
fn list_measures_main_checkout_without_worktrees_in_configured_dir() -> TestResult {
    let s = Scratch::new("worktree-dir-size")?;
    git(&s.repo, &["config", "wf.worktreeDir", ".claude/worktrees"])?;
    s.wf_ok(&s.repo, &["new", "feat"])?;
    std::fs::write(s.repo.join(".claude/worktrees/feat/big.bin"), vec![7u8; 4 << 20])?;
    let listed = String::from_utf8(s.wf_ok(&s.root, &["list", "--path", &s.repo.to_string_lossy()])?.stdout)?;
    let main_row: Vec<&str> = listed.lines().find(|line| line.starts_with('*')).ok_or("no main row")?.split_whitespace().collect();
    assert_eq!(main_row.get(2), Some(&"~/repo"), "{listed}");
    assert!(!matches!(main_row.get(4), Some(&("MB" | "GB"))), "{listed}");
    Ok(())
}

#[test]
fn from_new_branch_does_not_track_the_start_ref() -> TestResult {
    let s = Scratch::new("from-no-track")?;
    git(&s.repo, &["config", "branch.autoSetupMerge", "always"])?;
    s.wf_ok(&s.repo, &["new", "feat", "--from", "main"])?;
    assert!(git(&s.repo, &["config", "--get", "branch.feat.merge"]).is_err());
    Ok(())
}

#[test]
fn from_is_refused_for_existing_branch_and_for_a_value_that_is_not_a_commit() -> TestResult {
    let s = Scratch::new("from-refused")?;
    git(&s.repo, &["branch", "feat"])?;
    for (args, message) in [
        (["new", "feat", "--from=main"], "branch feat already exists; --from works only for a new branch"),
        (["new", "fix", "--from=--detach"], "--from --detach is not a commit, branch or tag"),
        (["new", "fix", "--from=missing"], "--from missing is not a commit, branch or tag"),
    ] {
        let out = s.wf(&s.repo, &args)?;
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stderr)?.contains(message), "{args:?}");
    }
    assert!(!s.root.join("repo.worktrees").exists());
    assert!(git(&s.repo, &["rev-parse", "--verify", "-q", "refs/heads/fix"]).is_err());
    Ok(())
}

#[test]
fn failed_new_removes_every_worktree_dir_folder_it_created() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new("failed-new-deep")?;
    git(&s.repo, &["config", "wf.worktreeDir", "../deep/x/y"])?;
    std::fs::create_dir(s.root.join("deep"))?;
    std::fs::write(s.repo.join("unreadable"), "secret\n")?;
    std::fs::set_permissions(s.repo.join("unreadable"), std::fs::Permissions::from_mode(0o000))?;
    assert!(!s.wf(&s.repo, &["new", "bad"])?.status.success());
    assert_eq!(std::fs::read_dir(s.root.join("deep"))?.count(), 0);
    assert!(git(&s.repo, &["rev-parse", "--verify", "-q", "refs/heads/bad"]).is_err());
    Ok(())
}

#[test]
fn relative_worktree_dir_with_parent_folders_prints_plain_path() -> TestResult {
    let s = Scratch::new("worktree-dir-parent")?;
    git(&s.repo, &["config", "wf.worktreeDir", "../x/../elsewhere"])?;
    let out = s.wf_ok(&s.repo, &["new", "feat"])?;
    assert_eq!(String::from_utf8(out.stdout)?.trim_end(), "~/elsewhere/feat");
    Ok(())
}
