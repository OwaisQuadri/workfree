use std::{ffi::CString, fs::{File, OpenOptions}, io::Write, os::{fd::AsRawFd, unix::fs::{OpenOptionsExt, PermissionsExt}}, path::{Path, PathBuf}, process::{Child, Command, Output}, time::{Duration, Instant, SystemTime}};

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
        scratch.init_repo(&scratch.repo, limit)?;
        Ok(scratch)
    }

    fn init_repo(&self, repo: &Path, limit: &str) -> Res<()> {
        self.git(repo, &["init", "-q", "-b", "main"])?;
        self.git(repo, &["config", "user.name", "a"])?;
        self.git(repo, &["config", "user.email", "a@b"])?;
        self.git(repo, &["config", "wf.autoClose", limit])?;
        std::fs::write(repo.join(".gitignore"), "target/\n")?;
        self.git(repo, &["add", "."])?;
        self.git(repo, &["commit", "-qm", "base"])?;
        Ok(())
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

    fn wait_for_empty_trash(&self) -> Res<()> {
        let trash = self.repo.join(".git/wf-trash");
        let started = Instant::now();
        while std::fs::read_dir(&trash).is_ok_and(|mut entries| entries.next().is_some()) {
            if started.elapsed() > Duration::from_secs(10) { return Err("the trash was not emptied".into()) }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.wait_for_helper_end()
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
        let _ = Command::new("chflags").args(["-R", "nouchg"]).arg(&self.root).output();
        let _ = Command::new("chmod").args(["-R", "u+rwx"]).arg(&self.root).output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn wait_past(limit: Duration) {
    std::thread::sleep(limit + Duration::from_millis(1500));
}

fn hold_git_in(s: &Scratch, worktree: &Path) -> Res<PathBuf> {
    let hold = s.root.join("hold");
    assert!(Command::new("mkfifo").arg(&hold).status()?.success());
    let git_folder = s.git(worktree, &["rev-parse", "--absolute-git-dir"])?;
    s.git(&s.repo, &["config", "extensions.worktreeConfig", "true"])?;
    std::fs::write(Path::new(&git_folder).join("config.worktree"), format!("[include]\n\tpath = {}\n", hold.display()))?;
    Ok(hold)
}

fn git_wrapper(s: &Scratch, body: &str) -> Res<String> {
    let real_git = Command::new("/bin/sh").args(["-c", "command -v git"]).output()?;
    let real_git = String::from_utf8(real_git.stdout)?.trim_end().to_owned();
    let bin = s.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::write(bin.join("git"), format!("#!/bin/sh\nreal_git='{real_git}'\n{body}\nexec \"$real_git\" \"$@\"\n"))?;
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755))?;
    Ok(format!("{}:{}", bin.display(), std::env::var("PATH")?))
}

fn pause_git(s: &Scratch, dir: &Path, args: &str) -> Res<String> {
    let root = s.root.display();
    git_wrapper(s, &format!("if [ \"$(pwd -P)\" = '{}' ] && [ \"$*\" = '{args}' ]; then touch '{root}/paused'; i=0; while [ ! -e '{root}/resume' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; fi", dir.display()))
}

fn wait_for_pause(s: &Scratch, helper: &mut Child) -> Res<()> {
    let started = Instant::now();
    while !s.root.join("paused").exists() {
        if started.elapsed() > Duration::from_secs(20) || helper.try_wait()?.is_some() {
            let _ = helper.kill();
            let _ = helper.wait();
            return Err("git did not pause".into())
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn resume(s: &Scratch) -> Res<()> {
    File::create(s.root.join("resume"))?;
    Ok(())
}

fn release_hold(s: &Scratch, hold: &Path) -> Res<()> {
    let empty = s.root.join("empty");
    File::create(&empty)?;
    std::fs::rename(&empty, hold)?;
    Ok(())
}

fn open_when_git_reads(hold: &Path, helper: &mut Child) -> Res<File> {
    let started = Instant::now();
    loop {
        match OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(hold) {
            Ok(writer) => return Ok(writer),
            Err(_) if started.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                let _ = helper.kill();
                let _ = helper.wait();
                return Err(e.into())
            }
        }
    }
}

fn fill_with_ignored_files(target: &Path) -> Res<()> {
    for folder in 0..200 {
        let folder = target.join(folder.to_string());
        std::fs::create_dir_all(&folder)?;
        for file in 0..500 {
            File::create(folder.join(file.to_string()))?;
        }
    }
    Ok(())
}

fn during_the_checkpoint(s: &Scratch, wt: &Path, action: impl FnOnce() -> TestResult) -> TestResult {
    let hold = hold_git_in(s, wt)?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).spawn()?;
    let started = Instant::now();
    let mut action = Some(action);
    let mut outcome = None;
    while helper.try_wait()?.is_none() {
        if started.elapsed() > Duration::from_secs(60) {
            helper.kill()?;
            helper.wait()?;
            return Err("the auto-close helper did not finish".into())
        }
        let Ok(writer) = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&hold) else {
            std::thread::sleep(Duration::from_millis(2));
            continue
        };
        if !wt.exists() && let Some(action) = action.take() {
            outcome = Some(action());
        }
        drop(writer);
    }
    release_hold(s, &hold)?;
    outcome.unwrap_or_else(|| Err("git never ran while the worktree was moved".into()))
}

fn move_into_trash(s: &Scratch, wt: &Path, folder: &str, head: &str) -> Res<PathBuf> {
    let name = wt.file_name().ok_or("no name")?;
    let entry = s.repo.join(".git/wf-trash").join(name);
    std::fs::create_dir_all(&entry)?;
    let record = serde_json::json!({ "original": wt, "admin": s.repo.join(".git/worktrees").join(name), "head": head });
    std::fs::write(entry.join("close.json"), serde_json::to_vec(&record)?)?;
    std::fs::rename(wt, entry.join(folder))?;
    Ok(entry)
}

fn commit_notes(s: &Scratch, wt: &Path) -> Res<()> {
    std::fs::write(wt.join("notes.txt"), "work")?;
    s.git(wt, &["add", "notes.txt"])?;
    s.git(wt, &["commit", "-qm", "notes"])?;
    Ok(())
}

fn write_state(s: &Scratch, pending: &[&str], deleting: &[&Path]) -> Res<()> {
    let state = serde_json::json!({ "repos": { s.repo.to_str().ok_or("path is not UTF-8")?: { "checked_at": 0, "pending": pending, "deleting": deleting } } });
    std::fs::create_dir_all(s.support(""))?;
    std::fs::write(s.support("auto-close.json"), serde_json::to_vec(&state)?)?;
    Ok(())
}

#[test]
fn idle_clean_worktree_auto_closes_and_next_command_prints_it() -> TestResult {
    let s = Scratch::new("idle", "2s")?;
    let wt = s.new_worktree("feat")?;
    commit_notes(&s, &wt)?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    assert!(!wt.exists());
    assert!(std::fs::read_dir(s.root.join("repo.worktrees")).map_or(true, |mut entries| entries.next().is_none()));
    assert_eq!(s.git(&s.repo, &["worktree", "list", "--porcelain"])?.lines().filter(|line| line.starts_with("worktree ")).count(), 1);
    assert_eq!(s.git(&s.repo, &["show", "feat:notes.txt"])?, "work");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%s", "feat"])?, "notes");
    let next = s.wf(&["status"], true)?;
    let stderr = String::from_utf8(next.stderr)?;
    let line = stderr.lines().next().ok_or("no line")?;
    assert!(line.starts_with("wf: auto-closed feat · ") && line.contains(" of disk freed") && line.contains(" · idle ") && line.ends_with(" seconds"), "{stderr}");
    assert!(String::from_utf8(next.stdout)?.contains("1 worktree closed"));
    let after = s.wf(&["status"], true)?;
    assert!(!String::from_utf8(after.stderr)?.contains("auto-closed"));
    Ok(())
}

#[test]
fn idle_worktree_with_uncommitted_work_is_skipped_and_reported_without_a_commit() -> TestResult {
    let s = Scratch::new("uncommitted", "2s")?;
    let wt = s.new_worktree("feat")?;
    let tip = s.git(&s.repo, &["rev-parse", "feat"])?;
    std::fs::write(wt.join("notes.txt"), "work")?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    assert!(wt.exists());
    assert_eq!(s.git(&s.repo, &["rev-parse", "feat"])?, tip);
    assert_eq!(s.git(&wt, &["status", "--porcelain"])?, "?? notes.txt");
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(lines.starts_with(&format!("wf: auto-close skipped feat: ~/{} has uncommitted changes", wt.strip_prefix(&s.root)?.display())), "{lines}");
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
fn wf_open_keeps_the_idle_worktree_it_opens_from_the_helper_it_starts() -> TestResult {
    let s = Scratch::new("open", "2s")?;
    let wt = s.new_worktree("feat")?;
    wait_past(Duration::from_secs(2));
    let out = s.check(&["open", "feat"])?;
    assert_eq!(String::from_utf8(out.stdout)?.trim_end(), wt.to_str().ok_or("path is not UTF-8")?);
    assert!(wt.exists());
    Ok(())
}

#[test]
fn killed_helper_keeps_the_result_of_a_worktree_it_already_closed() -> TestResult {
    let s = Scratch::new("killed", "2s")?;
    s.new_worktree("one")?;
    s.new_worktree("two")?;
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    let linked: Vec<PathBuf> = listed.lines().filter_map(|line| line.strip_prefix("worktree ")).skip(1).map(PathBuf::from).collect();
    let [first, second] = linked.as_slice() else { return Err("expected two linked worktrees".into()) };
    let first_name = first.file_name().ok_or("no name")?.to_str().ok_or("name is not UTF-8")?;
    let hold = hold_git_in(&s, second)?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).spawn()?;
    let writer = open_when_git_reads(&hold, &mut helper)?;
    helper.kill()?;
    helper.wait()?;
    drop(writer);
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(s.support("auto-close.json"))?)?;
    let pending = state["repos"][s.repo.to_str().ok_or("path is not UTF-8")?]["pending"].as_array().cloned().unwrap_or_default();
    assert!(pending.iter().any(|line| line.as_str().is_some_and(|line| line.contains(&format!("auto-closed {first_name} ")))), "{state}");
    assert!(!first.exists());
    Ok(())
}

#[test]
fn wf_open_during_the_scan_of_a_running_helper_keeps_the_worktree() -> TestResult {
    let s = Scratch::new("open-during-scan", "2s")?;
    let big = s.new_worktree("big")?;
    fill_with_ignored_files(&big.join("target"))?;
    let tip = s.git(&s.repo, &["rev-parse", "big"])?;
    let hold = hold_git_in(&s, &big)?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).spawn()?;
    let writer = open_when_git_reads(&hold, &mut helper)?;
    release_hold(&s, &hold)?;
    drop(writer);
    let opened = s.wf(&["open", "big"], false)?;
    let is_helper_running = helper.try_wait()?.is_none();
    helper.wait()?;
    assert!(opened.status.success(), "{}", String::from_utf8_lossy(&opened.stderr));
    assert!(is_helper_running);
    assert!(big.exists());
    assert_eq!(s.git(&s.repo, &["rev-parse", "big"])?, tip);
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!lines.contains("auto-close"), "{lines}");
    Ok(())
}

#[test]
fn edit_of_a_deep_tracked_file_after_the_scan_passed_its_folder_keeps_the_worktree() -> TestResult {
    let s = Scratch::new("deep-edit", "2s")?;
    let wt = s.new_worktree("deep")?;
    let deep = wt.join("src/a/b");
    std::fs::create_dir_all(&deep)?;
    std::fs::write(deep.join("deep.txt"), "base")?;
    s.git(&wt, &["add", "."])?;
    s.git(&wt, &["commit", "-qm", "deep"])?;
    let path = pause_git(&s, &wt, "rev-parse --verify -q HEAD")?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).env("PATH", &path).spawn()?;
    wait_for_pause(&s, &mut helper)?;
    std::fs::write(deep.join("deep.txt"), "edited")?;
    resume(&s)?;
    helper.wait()?;
    assert!(wt.exists());
    assert_eq!(std::fs::read_to_string(deep.join("deep.txt"))?, "edited");
    Ok(())
}

#[test]
fn write_by_path_during_the_checkpoint_cannot_reach_the_worktree() -> TestResult {
    let s = Scratch::new("late-write", "2s")?;
    let wt = s.new_worktree("late")?;
    commit_notes(&s, &wt)?;
    during_the_checkpoint(&s, &wt, || {
        let written = std::fs::write(wt.join("notes.txt"), "late");
        assert_eq!(written.map_err(|e| e.kind()), Err(std::io::ErrorKind::NotFound));
        Ok(())
    })?;
    assert!(!wt.exists());
    assert_eq!(s.git(&s.repo, &["show", "late:notes.txt"])?, "work");
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(lines.starts_with("wf: auto-closed late "), "{lines}");
    Ok(())
}

#[test]
fn process_inside_before_the_move_keeps_the_worktree_without_a_checkpoint() -> TestResult {
    let s = Scratch::new("inside", "2s")?;
    let wt = s.new_worktree("inside")?;
    commit_notes(&s, &wt)?;
    let tip = s.git(&s.repo, &["rev-parse", "inside"])?;
    let hold = hold_git_in(&s, &wt)?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).spawn()?;
    let writer = open_when_git_reads(&hold, &mut helper)?;
    let mut shell = Command::new("sleep").arg("60").current_dir(&wt).spawn()?;
    release_hold(&s, &hold)?;
    drop(writer);
    let finished = helper.wait();
    let _ = shell.kill();
    let _ = shell.wait();
    finished?;
    assert_eq!(std::fs::read_to_string(wt.join("notes.txt"))?, "work");
    assert_eq!(s.git(&s.repo, &["rev-parse", "inside"])?, tip);
    assert_eq!(s.git(&wt, &["status", "--porcelain"])?, "");
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!lines.contains("auto-close"), "{lines}");
    Ok(())
}

#[test]
fn process_cannot_enter_after_the_move() -> TestResult {
    let s = Scratch::new("enter", "2s")?;
    let wt = s.new_worktree("enter")?;
    during_the_checkpoint(&s, &wt, || {
        let entered = Command::new("sleep").arg("60").current_dir(&wt).spawn();
        assert_eq!(entered.map(|_| ()).map_err(|e| e.kind()), Err(std::io::ErrorKind::NotFound));
        Ok(())
    })?;
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn writer_with_an_open_file_keeps_the_worktree() -> TestResult {
    let s = Scratch::new("writer", "2s")?;
    let wt = s.new_worktree("writer")?;
    commit_notes(&s, &wt)?;
    let tip = s.git(&s.repo, &["rev-parse", "writer"])?;
    let hold = hold_git_in(&s, &wt)?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).spawn()?;
    let writer = open_when_git_reads(&hold, &mut helper)?;
    let mut notes = OpenOptions::new().append(true).open(wt.join("notes.txt"))?;
    release_hold(&s, &hold)?;
    drop(writer);
    helper.wait()?;
    notes.write_all(b" more")?;
    drop(notes);
    assert_eq!(std::fs::read_to_string(wt.join("notes.txt"))?, "work more");
    assert_eq!(s.git(&s.repo, &["rev-parse", "writer"])?, tip);
    Ok(())
}

#[test]
fn wf_open_during_the_close_finds_no_worktree() -> TestResult {
    let s = Scratch::new("open-during-close", "2s")?;
    let wt = s.new_worktree("z")?;
    during_the_checkpoint(&s, &wt, || {
        let opened = s.wf(&["open", "z"], false)?;
        assert_eq!(opened.status.code(), Some(1));
        assert_eq!(String::from_utf8(opened.stderr)?, "wf: no worktree matches z\n");
        let listed = String::from_utf8(s.wf(&["list"], false)?.stdout)?;
        assert!(!listed.contains("repo.worktrees/z"), "{listed}");
        Ok(())
    })?;
    assert!(!wt.exists());
    Ok(())
}

#[test]
fn stopped_close_after_the_commit_point_finishes_the_deletion() -> TestResult {
    let s = Scratch::new("after-commit", "1d")?;
    let wt = s.new_worktree("z")?;
    std::fs::write(wt.join("notes.txt"), "work")?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    let entry = move_into_trash(&s, &wt, ".delete", &tip)?;
    std::fs::remove_file(entry.join(".delete/notes.txt"))?;
    write_state(&s, &["auto-closed z (checkpoint abc1234) · 1 KB reclaimed · idle 3 days"], &[&entry])?;
    let out = s.check(&["list"])?;
    let printed = String::from_utf8(out.stderr)?;
    assert_eq!(printed.matches("wf: auto-closed z ").count(), 1, "{printed}");
    assert!(!entry.exists());
    assert!(!wt.exists());
    assert!(!s.repo.join(".git/worktrees/z").exists());
    assert_eq!(s.git(&s.repo, &["worktree", "list", "--porcelain"])?.lines().filter(|line| line.starts_with("worktree ")).count(), 1);
    assert_eq!(s.git(&s.repo, &["rev-parse", "z"])?, tip);
    let next = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!next.contains("auto-close"), "{next}");
    Ok(())
}

#[test]
fn delete_marker_without_state_is_finished_not_restored() -> TestResult {
    let s = Scratch::new("delete-marker", "1d")?;
    let wt = s.new_worktree("z")?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    let entry = move_into_trash(&s, &wt, ".delete", &tip)?;
    s.check(&["list"])?;
    assert!(!entry.exists());
    assert!(!wt.exists());
    assert!(!s.repo.join(".git/worktrees/z").exists());
    let next = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!next.contains("auto-close"), "{next}");
    Ok(())
}

#[test]
fn stopped_close_before_the_commit_point_is_restored() -> TestResult {
    let s = Scratch::new("before-commit", "1d")?;
    let plain = s.new_worktree("plain")?;
    std::fs::write(plain.join("notes.txt"), "plain")?;
    let plain_head = s.git(&plain, &["rev-parse", "HEAD"])?;
    move_into_trash(&s, &plain, "plain", &plain_head)?;
    let checkpointed = s.new_worktree("checkpointed")?;
    std::fs::write(checkpointed.join("notes.txt"), "checkpointed")?;
    let checkpointed_head = s.git(&checkpointed, &["rev-parse", "HEAD"])?;
    s.git(&checkpointed, &["add", "-A"])?;
    s.git(&checkpointed, &["commit", "-qm", "wf: checkpoint"])?;
    s.git(&checkpointed, &["read-tree", "HEAD~1"])?;
    let sha = s.git(&checkpointed, &["rev-parse", "--short", "HEAD"])?;
    move_into_trash(&s, &checkpointed, "checkpointed", &checkpointed_head)?;
    s.check(&["list"])?;
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert_eq!(std::fs::read_to_string(plain.join("notes.txt"))?, "plain");
    assert_eq!(s.git(&plain, &["status", "--porcelain"])?, "?? notes.txt");
    assert_eq!(std::fs::read_to_string(checkpointed.join("notes.txt"))?, "checkpointed");
    assert_eq!(s.git(&checkpointed, &["status", "--porcelain"])?, "");
    assert_eq!(lines.matches("wf: auto-close skipped plain: a check stopped during the close\n").count(), 1, "{lines}");
    assert_eq!(lines.matches(&format!("wf: auto-close skipped checkpointed: a check stopped during the close; checkpoint {sha} kept\n")).count(), 1, "{lines}");
    assert!(!listed.contains("prunable"), "{listed}");
    assert!(!s.repo.join(".git/wf-trash/plain").exists() && !s.repo.join(".git/wf-trash/checkpointed").exists());
    Ok(())
}

#[test]
fn recovery_keeps_a_new_worktree_at_the_same_path() -> TestResult {
    let s = Scratch::new("same-path", "1d")?;
    let wt = s.new_worktree("z")?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    let entry = move_into_trash(&s, &wt, ".delete", &tip)?;
    std::fs::remove_dir_all(s.repo.join(".git/worktrees/z"))?;
    write_state(&s, &[], &[&entry])?;
    s.new_worktree("z")?;
    std::fs::write(wt.join("new.txt"), "new")?;
    s.check(&["list"])?;
    assert!(!entry.exists());
    assert_eq!(std::fs::read_to_string(wt.join("new.txt"))?, "new");
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    assert!(listed.contains(&format!("worktree {}\n", wt.display())) && !listed.contains("prunable"), "{listed}");
    assert_eq!(s.git(&wt, &["status", "--porcelain"])?, "?? new.txt");
    Ok(())
}

#[test]
fn folder_named_like_a_wf_temp_folder_is_untouched() -> TestResult {
    let s = Scratch::new("temp-name", "2s")?;
    s.new_worktree("feat")?;
    let notes = s.root.join("repo.worktrees/.wf-removing-my-notes");
    std::fs::create_dir(&notes)?;
    std::fs::write(notes.join("n.txt"), "mine")?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    assert_eq!(std::fs::read_to_string(notes.join("n.txt"))?, "mine");
    assert!(!s.root.join("repo.worktrees/my").exists());
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!lines.contains("skipped"), "{lines}");
    Ok(())
}

#[test]
fn stopped_close_whose_path_is_taken_stays_in_trash_and_reports_once() -> TestResult {
    let s = Scratch::new("taken", "1d")?;
    let wt = s.new_worktree("z")?;
    std::fs::write(wt.join("notes.txt"), "work")?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    let entry = move_into_trash(&s, &wt, "z", &tip)?;
    std::fs::create_dir(&wt)?;
    std::fs::write(wt.join("other.txt"), "other")?;
    s.check(&["list"])?;
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert_eq!(lines, format!("wf: auto-close skipped z: a check stopped during the close; it stays at {}\n", entry.join("z").display()));
    assert_eq!(std::fs::read_to_string(entry.join("z/notes.txt"))?, "work");
    assert_eq!(std::fs::read_to_string(wt.join("other.txt"))?, "other");
    s.reset_check()?;
    s.check(&["list"])?;
    let again = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(!again.contains("auto-close"), "{again}");
    assert!(entry.join("z/notes.txt").exists());
    Ok(())
}

#[test]
fn helper_killed_after_the_move_leaves_a_locked_worktree_that_the_next_command_restores() -> TestResult {
    let s = Scratch::new("killed-after-move", "2s")?;
    let wt = s.new_worktree("z")?;
    commit_notes(&s, &wt)?;
    let path = git_wrapper(&s, "case \"$(pwd -P)\" in */.git/wf-trash/*) kill -9 $PPID; exit 1 ;; esac")?;
    wait_past(Duration::from_secs(2));
    let killed = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).env("PATH", &path).status()?;
    assert!(!killed.success());
    assert!(!wt.exists());
    let locked = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    assert!(locked.lines().any(|line| line == "locked wf auto-close in progress") && !locked.contains("prunable"), "{locked}");
    s.git(&s.repo, &["worktree", "prune"])?;
    assert!(s.repo.join(".git/worktrees/z").exists());
    s.wf(&["list"], true)?;
    s.wait_for_empty_trash()?;
    assert_eq!(std::fs::read_to_string(wt.join("notes.txt"))?, "work");
    assert_eq!(s.git(&wt, &["status", "--porcelain"])?, "");
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    assert!(!listed.contains("locked") && !listed.contains("prunable"), "{listed}");
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert_eq!(lines, "wf: auto-close skipped z: a check stopped during the close\n");
    Ok(())
}

#[test]
fn helper_killed_right_after_the_lock_leaves_no_lock_after_the_next_command() -> TestResult {
    let s = Scratch::new("killed-after-lock", "2s")?;
    let wt = s.new_worktree("z")?;
    let path = git_wrapper(&s, "case \"$*\" in *'worktree lock'*) \"$real_git\" \"$@\"; kill -9 $PPID; exit 1 ;; esac")?;
    wait_past(Duration::from_secs(2));
    let killed = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).env("PATH", &path).status()?;
    assert!(!killed.success());
    assert!(wt.exists());
    assert_eq!(std::fs::read_to_string(s.repo.join(".git/worktrees/z/locked"))?, "wf auto-close in progress\n");
    s.wf(&["list"], true)?;
    s.wait_for_empty_trash()?;
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    assert!(!listed.contains("locked"), "{listed}");
    assert!(wt.exists());
    wait_past(Duration::from_secs(2));
    s.reset_check()?;
    s.check(&["list"])?;
    assert!(!wt.exists());
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(lines.starts_with("wf: auto-closed z "), "{lines}");
    Ok(())
}

#[test]
fn worktree_with_an_initialized_submodule_is_skipped_and_plain_close_still_checkpoints_it() -> TestResult {
    let s = Scratch::new("submodule", "2s")?;
    let lib = s.root.join("lib");
    std::fs::create_dir(&lib)?;
    s.git(&lib, &["init", "-q", "-b", "main"])?;
    std::fs::write(lib.join("l"), "l")?;
    s.git(&lib, &["add", "l"])?;
    s.git(&lib, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "lib"])?;
    s.git(&s.repo, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", lib.to_str().ok_or("path is not UTF-8")?, "lib"])?;
    s.git(&s.repo, &["commit", "-qm", "lib"])?;
    let wt = s.new_worktree("z")?;
    s.git(&wt, &["-c", "protocol.file.allow=always", "submodule", "update", "-q", "--init"])?;
    std::fs::write(wt.join("lib/l"), "edited")?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert_eq!(lines, "wf: auto-close skipped z: it has submodules; close it with wf close\n");
    assert_eq!(std::fs::read_to_string(wt.join("lib/l"))?, "edited");
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    assert!(!listed.contains("locked"), "{listed}");
    assert!(std::fs::read_dir(s.repo.join(".git/wf-trash")).map_or(true, |mut entries| entries.next().is_none()));
    let closed = s.wf(&["close", "z"], false)?;
    assert!(closed.status.success(), "{}", String::from_utf8_lossy(&closed.stderr));
    assert!(!wt.exists());
    assert_eq!(s.git(&s.repo.join("lib"), &["show", "wf/checkpoint/z:l"])?, "edited");
    Ok(())
}

#[test]
fn stopped_close_whose_admin_folder_is_gone_is_restored_and_reported() -> TestResult {
    let s = Scratch::new("admin-gone", "1d")?;
    let wt = s.new_worktree("z")?;
    std::fs::write(wt.join("notes.txt"), "work")?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    move_into_trash(&s, &wt, "z", &tip)?;
    std::fs::remove_dir_all(s.repo.join(".git/worktrees/z"))?;
    s.wf(&["list"], true)?;
    s.wait_for_empty_trash()?;
    assert_eq!(std::fs::read_to_string(wt.join("notes.txt"))?, "work");
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert_eq!(lines, "wf: auto-close skipped z: a check stopped during the close; it is no longer a git worktree\n");
    Ok(())
}

#[test]
fn restore_keeps_a_lock_with_another_reason() -> TestResult {
    let s = Scratch::new("user-lock", "1d")?;
    let wt = s.new_worktree("z")?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    s.git(&s.repo, &["worktree", "lock", "--reason", "mine", wt.to_str().ok_or("path is not UTF-8")?])?;
    move_into_trash(&s, &wt, "z", &tip)?;
    s.wf(&["list"], true)?;
    s.wait_for_empty_trash()?;
    assert!(wt.exists());
    assert_eq!(std::fs::read_to_string(s.repo.join(".git/worktrees/z/locked"))?, "mine\n");
    Ok(())
}

#[test]
fn process_with_an_open_folder_keeps_the_worktree() -> TestResult {
    let s = Scratch::new("open-folder", "2s")?;
    let wt = s.new_worktree("z")?;
    std::fs::create_dir(wt.join("src"))?;
    let tip = s.git(&s.repo, &["rev-parse", "z"])?;
    let path = pause_git(&s, &wt, "rev-parse --verify -q HEAD")?;
    wait_past(Duration::from_secs(2));
    let mut helper = s.wf_command(&["auto-close", s.repo.to_str().ok_or("path is not UTF-8")?], true).env("PATH", &path).spawn()?;
    wait_for_pause(&s, &mut helper)?;
    let folder = File::open(wt.join("src"))?;
    resume(&s)?;
    helper.wait()?;
    let name = CString::new("late.txt")?;
    let late =
        // SAFETY: folder is an open directory descriptor and name is a NUL-terminated C string that lives until openat returns.
        unsafe { libc::openat(folder.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o644) };
    assert!(late >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: late is a descriptor that openat returned and nothing else owns.
    unsafe {
        libc::close(late);
    }
    assert!(wt.join("src/late.txt").exists());
    assert_eq!(s.git(&s.repo, &["rev-parse", "z"])?, tip);
    let listed = s.git(&s.repo, &["worktree", "list", "--porcelain"])?;
    assert!(!listed.contains("locked"), "{listed}");
    Ok(())
}

#[test]
fn undeletable_trash_entry_warns_once_and_does_not_block_a_new_close_of_the_same_name() -> TestResult {
    let s = Scratch::new("undeletable", "2s")?;
    let wt = s.new_worktree("z")?;
    commit_notes(&s, &wt)?;
    assert!(Command::new("chflags").arg("uchg").arg(wt.join("notes.txt")).status()?.success());
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    let trash = s.repo.join(".git/wf-trash");
    let entries: Vec<PathBuf> = std::fs::read_dir(&trash)?.map(|entry| entry.map(|entry| entry.path())).collect::<Result<_, _>>()?;
    let [entry] = entries.as_slice() else { return Err(format!("expected one trash entry: {entries:?}").into()) };
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(lines.starts_with("wf: auto-closed z "), "{lines}");
    assert!(lines.ends_with(&format!("\nwf: warning: could not delete {}: Operation not permitted (os error 1)\n", entry.display())), "{lines}");
    s.wait_for_helper_end()?;
    let new = s.new_worktree("z")?;
    wait_past(Duration::from_secs(2));
    s.reset_check()?;
    s.check(&["list"])?;
    assert!(!new.exists());
    let again = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(again.starts_with("wf: auto-closed z ") && again.matches("wf: ").count() == 1, "{again}");
    s.wait_for_helper_end()?;
    assert!(Command::new("chflags").arg("nouchg").arg(entry.join(".delete/notes.txt")).status()?.success());
    s.wf(&["list"], true)?;
    s.wait_for_empty_trash()?;
    Ok(())
}

#[test]
fn worktree_containing_another_worktree_is_skipped() -> TestResult {
    let s = Scratch::new("contains", "2s")?;
    let outer = s.new_worktree("outer")?;
    let inner = outer.join("inner");
    s.git(&s.repo, &["worktree", "add", "-q", "-b", "inner", inner.to_str().ok_or("path is not UTF-8")?])?;
    wait_past(Duration::from_secs(2));
    s.check(&["list"])?;
    let lines = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(lines.starts_with("wf: auto-close skipped outer: ") && lines.contains("contains the worktree"), "{lines}");
    assert!(outer.exists());
    assert!(inner.exists());
    Ok(())
}

#[test]
fn pending_lines_of_every_repository_print_once_with_the_folder_name_of_other_repositories() -> TestResult {
    let s = Scratch::new("pending", "1d")?;
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
    let other = s.root.join("app");
    let write_pending = || -> Res<()> {
        let state = serde_json::json!({ "repos": {
            s.repo.to_str().ok_or("path is not UTF-8")?: { "checked_at": now, "pending": ["auto-closed here"] },
            other.to_str().ok_or("path is not UTF-8")?: { "checked_at": now, "pending": ["auto-closed there"] },
        }});
        std::fs::create_dir_all(s.support(""))?;
        std::fs::write(s.support("auto-close.json"), serde_json::to_vec(&state)?)?;
        Ok(())
    };
    write_pending()?;
    let in_repo = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert_eq!(in_repo, "wf: auto-closed here\nwf: [app] auto-closed there\n");
    write_pending()?;
    let outside = String::from_utf8(s.wf_command(&["list"], true).current_dir(&s.root).output()?.stderr)?;
    assert!(outside.starts_with("wf: [app] auto-closed there\nwf: [repo] auto-closed here\nwf: "), "{outside}");
    let again = String::from_utf8(s.wf_command(&["list"], true).current_dir(&s.root).output()?.stderr)?;
    assert!(!again.contains("auto-closed"), "{again}");
    Ok(())
}

#[test]
fn command_in_one_repository_closes_an_idle_worktree_of_another_known_repository() -> TestResult {
    let s = Scratch::new("other-repo", "1d")?;
    let app = s.root.join("app");
    std::fs::create_dir(&app)?;
    s.init_repo(&app, "2s")?;
    let wt = s.root.join("app.worktrees/feat");
    s.git(&app, &["worktree", "add", "-q", "-b", "feat", wt.to_str().ok_or("path is not UTF-8")?])?;
    let opened = s.wf_command(&["open", "feat"], false).current_dir(&app).output()?;
    assert!(opened.status.success(), "{}", String::from_utf8_lossy(&opened.stderr));
    commit_notes(&s, &wt)?;
    let mut repositories = OpenOptions::new().append(true).open(s.support("repositories"))?;
    writeln!(repositories, "{}", s.root.join("gone").display())?;
    wait_past(Duration::from_secs(2));
    let out = s.check(&["list"])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!wt.exists());
    assert_eq!(s.git(&app, &["show", "feat:notes.txt"])?, "work");
    let next = String::from_utf8(s.wf(&["list"], true)?.stderr)?;
    assert!(next.starts_with("wf: [app] auto-closed feat "), "{next}");
    Ok(())
}

#[test]
fn trash_of_another_known_repository_waits_for_its_hourly_check() -> TestResult {
    let s = Scratch::new("other-trash", "1d")?;
    let app = s.root.join("app");
    std::fs::create_dir(&app)?;
    s.init_repo(&app, "1d")?;
    let listed = s.wf_command(&["list"], false).current_dir(&app).output()?;
    assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
    let entry = app.join(".git/wf-trash/feat");
    std::fs::create_dir_all(entry.join(".delete"))?;
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
    let state = serde_json::json!({ "repos": { app.to_str().ok_or("path is not UTF-8")?: { "checked_at": now } } });
    std::fs::write(s.support("auto-close.json"), serde_json::to_vec(&state)?)?;
    s.check(&["list"])?;
    assert!(entry.join(".delete").exists());
    Ok(())
}

#[test]
fn command_output_and_exit_code_are_unchanged_and_wf_returns_while_the_helper_runs() -> TestResult {
    let s = Scratch::new("detached", "1d")?;
    let wt = s.new_worktree("feat")?;
    let path = git_wrapper(&s, "case \"$*\" in *wf.autoClose*) sleep 5 ;; esac")?;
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
