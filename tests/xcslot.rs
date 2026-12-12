use std::{path::{Path, PathBuf}, process::{Command, Output}};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
    }
    Ok(out.stdout)
}

fn wf(root: &Path, args: &[&str]) -> std::io::Result<Output> {
    wf_in(root, &root.join("repo"), args)
}

fn wf_in(root: &Path, dir: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(dir).env("HOME", root.join("home")).env("WF_NO_AUTO_CLOSE", "1").args(args).output()
}

fn slot_and_plain_worktrees(name: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    slot_and_plain_worktrees_with_slot(name, "1")
}

fn slot_and_plain_worktrees_with_slot(name: &str, slot: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("wf-test-slot-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("repo"))?;
    let root = root.canonicalize()?;
    let repo = root.join("repo");
    git(&repo, &["init", "-q"])?;
    git(&repo, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "c"])?;
    let repo_dir = root.join("xcslot/repo-1234abcd");
    std::fs::create_dir_all(repo_dir.join(slot))?;
    std::fs::write(repo_dir.join("repo.json"), format!("{{\"main\":\"{}\"}}", repo.display()))?;
    git(&repo, &["worktree", "add", "-q", "-f", "--detach", &repo_dir.join(slot).join("src").display().to_string(), "HEAD"])?;
    git(&repo, &["worktree", "add", "-q", "--detach", &root.join("plain").display().to_string(), "HEAD"])?;
    Ok(root)
}

fn list_row(list: &str, path_suffix: &str) -> Option<String> {
    list.lines().find(|line| line.split_whitespace().any(|word| word.ends_with(path_suffix))).map(str::to_owned)
}

#[test]
fn list_marks_xcslot_slot() -> TestResult {
    let root = slot_and_plain_worktrees("list")?;
    let list = wf(&root, &["list"])?;
    std::fs::remove_dir_all(&root)?;
    let list = String::from_utf8(list.stdout)?;
    assert!(list_row(&list, "/xcslot/repo-1234abcd/1/src").is_some_and(|row| row.contains(" xcslot ") && !row.contains("(detached)")), "{list}");
    Ok(())
}

#[test]
fn close_refuses_xcslot_slot_with_and_without_force_or_offload() -> TestResult {
    let root = slot_and_plain_worktrees("close")?;
    let closes = [wf(&root, &["close", "src"])?, wf(&root, &["close", "--force", "src"])?, wf(&root, &["close", "--offload", "src"])?];
    let registered = git(&root.join("repo"), &["worktree", "list", "--porcelain"]);
    let slot = root.join("xcslot/repo-1234abcd/1/src");
    let is_slot_present = slot.join(".git").exists();
    std::fs::remove_dir_all(&root)?;
    for close in closes {
        let stderr = String::from_utf8(close.stderr)?;
        assert!(!close.status.success());
        assert!(stderr.contains("xcslot slots remove 1 --yes"), "{stderr}");
    }
    assert!(String::from_utf8(registered?)?.contains(&format!("worktree {}\n", slot.display())));
    assert!(is_slot_present);
    Ok(())
}

#[test]
fn slot_number_above_u32_max_is_listed_xcslot_and_close_refuses() -> TestResult {
    let root = slot_and_plain_worktrees_with_slot("big", "4294967296")?;
    let list = wf(&root, &["list"])?;
    let close = wf(&root, &["close", "src"])?;
    let is_slot_present = root.join("xcslot/repo-1234abcd/4294967296/src/.git").exists();
    std::fs::remove_dir_all(&root)?;
    let list = String::from_utf8(list.stdout)?;
    assert!(list_row(&list, "/xcslot/repo-1234abcd/4294967296/src").is_some_and(|row| row.contains(" xcslot ") && !row.contains("(detached)")), "{list}");
    let stderr = String::from_utf8(close.stderr)?;
    assert!(!close.status.success());
    assert!(stderr.contains("xcslot slots remove 4294967296 --yes"), "{stderr}");
    assert!(is_slot_present);
    Ok(())
}

#[test]
fn slot_lookalikes_without_repo_json_are_listed_detached_and_close() -> TestResult {
    let root = slot_and_plain_worktrees("lookalike")?;
    let repo = root.join("repo");
    let named_lookalike = root.join("xcslot-ish/9/src");
    let unregistered_slot = root.join("xcslot/repo-5678abcd/7/src");
    for lookalike in [&named_lookalike, &unregistered_slot] {
        git(&repo, &["worktree", "add", "-q", "--detach", &lookalike.display().to_string(), "HEAD"])?;
    }
    let list = wf(&root, &["list"])?;
    let closes = [wf_in(&root, &named_lookalike, &["close"])?, wf_in(&root, &unregistered_slot, &["close"])?];
    std::fs::remove_dir_all(&root)?;
    let list = String::from_utf8(list.stdout)?;
    for suffix in ["/xcslot-ish/9/src", "/xcslot/repo-5678abcd/7/src"] {
        assert!(list_row(&list, suffix).is_some_and(|row| row.contains("(detached)") && !row.contains(" xcslot ")), "{list}");
    }
    for close in closes {
        assert!(close.status.success(), "{}", String::from_utf8_lossy(&close.stderr));
    }
    Ok(())
}

#[test]
fn plain_detached_worktree_is_listed_detached_and_closes() -> TestResult {
    let root = slot_and_plain_worktrees("plain")?;
    let list = wf(&root, &["list"])?;
    let close = wf(&root, &["close", "plain"])?;
    std::fs::remove_dir_all(&root)?;
    let list = String::from_utf8(list.stdout)?;
    assert!(list_row(&list, "/plain").is_some_and(|row| row.contains("(detached)") && !row.contains("xcslot")), "{list}");
    assert!(close.status.success(), "{}", String::from_utf8_lossy(&close.stderr));
    Ok(())
}
