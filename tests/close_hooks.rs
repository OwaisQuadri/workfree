use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let out = Command::new("git").current_dir(dir).env_remove("GIT_CONFIG").args(args).output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
    }
    Ok(out.stdout)
}

#[test]
fn close_ignores_git_config_env_when_turning_off_hooks() -> TestResult {
    let root = std::env::temp_dir().join(format!("wf-test-close-git-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("repo"))?;
    let root = root.canonicalize()?;
    let repo = root.join("repo");
    git(&repo, &["init", "-q"])?;
    git(&repo, &["config", "user.name", "a"])?;
    git(&repo, &["config", "user.email", "a@b"])?;
    std::fs::write(repo.join("a"), "a")?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "c"])?;
    let wt = root.join("feat");
    git(&repo, &["worktree", "add", "-q", "-b", "feat", &wt.display().to_string()])?;
    let log = root.join("hooks.log");
    let script = root.join("config-hook");
    std::fs::write(&script, format!("#!/bin/sh\necho config >> '{}'\nexit 1\n", log.display()))?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    git(&repo, &["config", "hook.wf.command", &script.display().to_string()])?;
    git(&repo, &["config", "--add", "hook.wf.event", "post-index-change"])?;
    git(&repo, &["config", "--add", "hook.wf.event", "reference-transaction"])?;
    let empty_config = root.join("empty-config");
    std::fs::write(&empty_config, "")?;
    std::fs::write(wt.join("a"), "edited")?;
    let out = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(&wt).env("GIT_CONFIG", &empty_config).env("HOME", &root).env("WF_NO_AUTO_CLOSE", "1").arg("close").output()?;
    let is_success = out.status.success();
    let is_log_present = log.exists();
    let shown = git(&repo, &["show", "feat:a"]);
    std::fs::remove_dir_all(&root)?;
    assert!(is_success, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!is_log_present);
    assert_eq!(shown?, b"edited");
    Ok(())
}

#[test]
fn close_refusal_that_suggests_force_warns_force_skips_checkpoint_unless_turned_off() -> TestResult {
    let root = std::env::temp_dir().join(format!("wf-test-close-force-warning-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("repo"))?;
    let root = root.canonicalize()?;
    let repo = root.join("repo");
    git(&repo, &["init", "-q"])?;
    git(&repo, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "c"])?;
    let wt = root.join("feat");
    git(&repo, &["worktree", "add", "-q", "-b", "feat", &wt.display().to_string()])?;
    let rebase = git(&wt, &["rev-parse", "--git-path", "rebase-merge"])?;
    std::fs::create_dir_all(wt.join(String::from_utf8(rebase)?.trim_end()))?;
    let warning = "wf: --force skips the checkpoint: uncommitted work is deleted.";
    let shown = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(&repo).env("HOME", &root).env("WF_NO_AUTO_CLOSE", "1").args(["close", "feat"]).output()?;
    git(&repo, &["config", "wf.forceWarning", "false"])?;
    let hidden = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(&repo).env("HOME", &root).env("WF_NO_AUTO_CLOSE", "1").args(["close", "feat"]).output()?;
    std::fs::remove_dir_all(&root)?;
    let shown = String::from_utf8(shown.stderr)?;
    let hidden = String::from_utf8(hidden.stderr)?;
    assert!(shown.contains("--force to discard") && shown.lines().any(|line| line == warning), "{shown}");
    assert!(hidden.contains("--force to discard") && !hidden.contains(warning), "{hidden}");
    Ok(())
}
