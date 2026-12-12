use std::{fs::File, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, process::{Command, Output}, time::{Duration, Instant}};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Res<T> = Result<T, Box<dyn std::error::Error>>;

struct Scratch {
    root: PathBuf,
    repo: PathBuf,
}

impl Scratch {
    fn new(name: &str, limit: &str) -> Res<Scratch> {
        let root = std::env::temp_dir().join(format!("wf-test-auto-close-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo"))?;
        let root = root.canonicalize()?;
        let scratch = Scratch { repo: root.join("repo"), root };
        scratch.git(&scratch.repo, &["init", "-q", "-b", "main"])?;
        scratch.git(&scratch.repo, &["config", "user.name", "a"])?;
        scratch.git(&scratch.repo, &["config", "user.email", "a@b"])?;
        scratch.git(&scratch.repo, &["config", "wf.autoClose", limit])?;
        std::fs::write(scratch.repo.join(".gitignore"), "target/\n")?;
        scratch.git(&scratch.repo, &["add", "."])?;
        scratch.git(&scratch.repo, &["commit", "-qm", "base"])?;
        Ok(scratch)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Res<String> {
        let out = Command::new("git").current_dir(dir).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("GIT_CONFIG").args(args).output()?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
        }
        Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
    }

    fn wf_command(&self, args: &[&str], is_auto_close_on: bool) -> Command {
        let mut wf = Command::new(env!("CARGO_BIN_EXE_wf"));
        wf.current_dir(&self.repo).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("WF_NO_AUTO_CLOSE").args(args);
        if !is_auto_close_on {
            wf.env("WF_NO_AUTO_CLOSE", "1");
        }
        wf
    }

    fn wf(&self, args: &[&str], is_auto_close_on: bool) -> Res<Output> {
        Ok(self.wf_command(args, is_auto_close_on).output()?)
    }

    fn new_worktree(&self, name: &str) -> Res<PathBuf> {
        let out = self.wf(&["new", name], false)?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(self.root.join("repo.worktrees").join(name))
    }

    fn support(&self, name: &str) -> PathBuf {
        self.root.join("Library/Application Support/workfree").join(name)
    }

    fn checked_at(&self) -> Option<u64> {
        let state: serde_json::Value = serde_json::from_slice(&std::fs::read(self.support("auto-close.json")).ok()?).ok()?;
        state["repos"][self.repo.to_str()?]["checked_at"].as_u64()
    }

    fn reset_check(&self) -> Res<()> {
        let file = self.support("auto-close.json");
        let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
        state["repos"][self.repo.to_str().ok_or("path is not UTF-8")?]["checked_at"] = 0.into();
        std::fs::write(&file, serde_json::to_vec(&state)?)?;
        Ok(())
    }

    fn wait_for_helper_start(&self, checked_before: Option<u64>) -> Res<()> {
        let started = Instant::now();
        while self.checked_at() == checked_before {
            if started.elapsed() > Duration::from_secs(10) { return Err("the auto-close helper did not run".into()) }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn wait_for_helper_end(&self) -> Res<()> {
        File::open(self.support("auto-close.lock"))?.lock()?;
        Ok(())
    }

    fn check(&self, args: &[&str]) -> Res<Output> {
        let checked_before = self.checked_at();
        let out = self.wf(args, true)?;
        self.wait_for_helper_start(checked_before)?;
        self.wait_for_helper_end()?;
        Ok(out)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = Command::new("chmod").args(["-R", "u+rwx"]).arg(&self.root).output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn wait_past(limit: Duration) {
    std::thread::sleep(limit + Duration::from_millis(1500));
}

#[test]
fn idle_worktree_auto_closes_with_checkpoint_and_next_command_prints_it() -> TestResult {
    let s = Scratch::new("idle", "2s")?;
    let wt = s.new_worktree("feat")?;
    std::fs::write(wt.join("notes.txt"), "work")?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    assert!(!wt.exists());
    assert_eq!(s.git(&s.repo, &["show", "feat:notes.txt"])?, "work");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%s", "feat"])?, "wf: checkpoint");
    let sha = s.git(&s.repo, &["rev-parse", "--short", "feat"])?;
    let next = s.wf(&["status"], true)?;
    let stderr = String::from_utf8(next.stderr)?;
    let line = stderr.lines().next().ok_or("no line")?;
    assert!(line.starts_with(&format!("wf: auto-closed feat (checkpoint {sha}) · ")) && line.contains(" reclaimed · idle ") && line.ends_with(" seconds"), "{stderr}");
    assert!(String::from_utf8(next.stdout)?.contains("1 worktree closed"));
    let after = s.wf(&["status"], true)?;
    assert!(!String::from_utf8(after.stderr)?.contains("auto-closed"));
    Ok(())
}

#[test]
fn worktree_with_recent_writes_in_ignored_build_output_or_its_git_folder_stays() -> TestResult {
    let s = Scratch::new("active", "2s")?;
    let built = s.new_worktree("built")?;
    let git_active = s.new_worktree("git-active")?;
    let idle = s.new_worktree("idle")?;
    std::fs::create_dir_all(built.join("target/debug"))?;
    wait_past(Duration::from_secs(2));
    std::fs::write(built.join("target/debug/out.o"), "o")?;
    std::fs::write(s.repo.join(".git/worktrees/git-active/activity"), "a")?;
    s.git(&built, &["check-ignore", "-q", "target/debug/out.o"])?;
    s.check(&["list"])?;
    assert!(!idle.exists());
    assert!(built.exists());
    assert!(git_active.exists());
    Ok(())
}

#[test]
fn worktree_outside_the_worktrees_folder_stays() -> TestResult {
    let s = Scratch::new("outside", "2s")?;
    let outside = s.root.join("outside");
    s.git(&s.repo, &["worktree", "add", "-q", "-b", "outside", outside.to_str().ok_or("path is not UTF-8")?])?;
    let inside = s.new_worktree("inside")?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    assert!(!inside.exists());
    assert!(outside.exists());
    Ok(())
}

#[test]
fn worktree_with_a_process_whose_cwd_is_inside_stays() -> TestResult {
    let s = Scratch::new("cwd", "2s")?;
    let busy = s.new_worktree("busy")?;
    let idle = s.new_worktree("idle")?;
    std::fs::create_dir(busy.join("src"))?;
    let mut shell = Command::new("sleep").arg("60").current_dir(busy.join("src")).spawn()?;
    wait_past(Duration::from_secs(2));
    let checked = s.check(&["list"]);
    let _ = shell.kill();
    let _ = shell.wait();
    checked?;
    assert!(!idle.exists());
    assert!(busy.exists());
    Ok(())
}

#[test]
fn auto_close_false_turns_it_off() -> TestResult {
    let s = Scratch::new("off", "2s")?;
    let wt = s.new_worktree("feat")?;
    wait_past(Duration::from_secs(2));
    s.git(&s.repo, &["config", "wf.autoClose", "false"])?;
    s.check(&["list"])?;
    let next = s.wf(&["list"], true)?;
    assert!(wt.exists());
    assert_eq!(String::from_utf8(next.stderr)?, "");
    s.git(&s.repo, &["config", "wf.autoClose", "2s"])?;
    s.reset_check()?;
    s.check(&["list"])?;
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn refused_close_records_skipped_line_and_is_retried_only_after_the_limit() -> TestResult {
    let s = Scratch::new("refused", "4s")?;
    let wt = s.new_worktree("feat")?;
    let rebase = s.git(&wt, &["rev-parse", "--git-path", "rebase-merge"])?;
    std::fs::create_dir_all(wt.join(rebase))?;
    wait_past(Duration::from_secs(4));
    s.check(&["list"])?;
    let skipped = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(skipped.starts_with("wf: auto-close skipped feat: ") && skipped.contains("rebase in progress"), "{skipped}");
    s.reset_check()?;
    s.check(&["list"])?;
    let within_limit = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!within_limit.contains("skipped"), "{within_limit}");
    wait_past(Duration::from_secs(4));
    s.reset_check()?;
    s.check(&["list"])?;
    let after_limit = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(after_limit.starts_with("wf: auto-close skipped feat: "), "{after_limit}");
    assert!(wt.exists());
    Ok(())
}

#[test]
fn command_output_and_exit_code_are_unchanged_and_wf_returns_while_the_helper_runs() -> TestResult {
    let s = Scratch::new("detached", "1d")?;
    let wt = s.new_worktree("feat")?;
    let real_git = Command::new("/bin/sh").args(["-c", "command -v git"]).output()?;
    let real_git = String::from_utf8(real_git.stdout)?.trim_end().to_owned();
    let bin = s.root.join("bin");
    std::fs::create_dir(&bin)?;
    std::fs::write(bin.join("git"), format!("#!/bin/sh\ncase \"$*\" in *wf.autoClose*) sleep 5 ;; esac\nexec '{real_git}' \"$@\"\n"))?;
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755))?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
    for args in [["open", "feat"], ["open", "nope"]] {
        let expected = s.wf_command(&args, false).env("PATH", &path).output()?;
        if s.checked_at().is_some() { s.reset_check()? }
        let checked_before = s.checked_at();
        let started = Instant::now();
        let out = s.wf_command(&args, true).env("PATH", &path).output()?;
        let elapsed = started.elapsed();
        s.wait_for_helper_start(checked_before)?;
        let is_helper_running = File::open(s.support("auto-close.lock"))?.try_lock().is_err();
        s.wait_for_helper_end()?;
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        assert!(is_helper_running);
        assert_eq!((out.status.code(), out.stdout, out.stderr), (expected.status.code(), expected.stdout, expected.stderr));
    }
    assert!(wt.exists());
    Ok(())
}
