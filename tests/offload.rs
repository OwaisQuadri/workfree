use std::{ffi::OsStr, io::Write, os::unix::{ffi::OsStrExt, fs::PermissionsExt}, path::{Path, PathBuf}, process::{Command, Output}};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Res<T> = Result<T, Box<dyn std::error::Error>>;

struct Scratch {
    root: PathBuf,
    repo: PathBuf,
    origin: PathBuf,
}

impl Scratch {
    fn new(name: &str, is_with_origin: bool) -> Res<Scratch> {
        let root = std::env::temp_dir().join(format!("wf-test-offload-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo"))?;
        let root = root.canonicalize()?;
        let scratch = Scratch { repo: root.join("repo"), origin: root.join("origin.git"), root };
        scratch.git(&scratch.repo, &["init", "-q", "-b", "main"])?;
        scratch.git(&scratch.repo, &["config", "user.name", "a"])?;
        scratch.git(&scratch.repo, &["config", "user.email", "a@b"])?;
        std::fs::write(scratch.repo.join("a"), "a")?;
        scratch.git(&scratch.repo, &["add", "."])?;
        scratch.git(&scratch.repo, &["commit", "-qm", "base"])?;
        if is_with_origin {
            scratch.git(&scratch.root, &["init", "-q", "--bare", "-b", "main", "origin.git"])?;
            scratch.git(&scratch.repo, &["remote", "add", "origin", &scratch.origin.display().to_string()])?;
            scratch.git(&scratch.repo, &["push", "-q", "origin", "main"])?;
            scratch.git(&scratch.repo, &["fetch", "-q", "origin"])?;
            scratch.git(&scratch.repo, &["remote", "set-head", "origin", "main"])?;
        }
        Ok(scratch)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Res<String> {
        let out = Command::new("git").current_dir(dir).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("GIT_CONFIG").args(args).output()?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
        }
        Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
    }

    fn sha(&self, dir: &Path, name: &str) -> Option<String> {
        self.git(dir, &["rev-parse", "--verify", "-q", name]).ok()
    }

    fn is_present(&self, sha: &str) -> bool {
        self.git(&self.repo, &["cat-file", "-e", sha]).is_ok()
    }

    fn worktree(&self, branch: &str) -> Res<PathBuf> {
        let wt = self.root.join(branch);
        self.git(&self.repo, &["worktree", "add", "-q", "-b", branch, &wt.display().to_string()])?;
        Ok(wt)
    }

    fn commit_file(&self, dir: &Path, name: &str, content: &str) -> Res<String> {
        std::fs::write(dir.join(name), content)?;
        self.git(dir, &["add", name])?;
        self.git(dir, &["commit", "-qm", name])?;
        self.git(dir, &["rev-parse", "HEAD"])
    }

    fn hook(&self, name: &str, body: &str) -> Res<()> {
        let hook = self.repo.join(".git/hooks").join(name);
        std::fs::write(&hook, format!("#!/bin/sh\n{body}\n"))?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    fn wf(&self, args: &[&str]) -> Res<(Output, String)> {
        let out = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(&self.repo).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env("WF_NO_AUTO_CLOSE", "1").args(args).output()?;
        let stderr = String::from_utf8(out.stderr.clone())?;
        assert!(out.status.success(), "{stderr}");
        Ok((out, stderr))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn offload_pushes_checkpoint_and_deletes_branch_tracking_ref_and_config() -> TestResult {
    let s = Scratch::new("checkpoint", true)?;
    let wt = s.worktree("feat")?;
    s.git(&s.repo, &["config", "branch.feat.remote", "origin"])?;
    s.git(&s.repo, &["config", "branch.feat.merge", "refs/heads/feat"])?;
    std::fs::write(wt.join("a"), "edited")?;
    let (out, stderr) = s.wf(&["close", "-o", "feat"])?;
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines[0], "wf: pushing feat to origin…", "{stderr}");
    assert!(lines.len() == 2 && lines[1].starts_with("wf: closed feat (checkpoint ") && lines[1].contains(") · pushed to origin · "), "{stderr}");
    assert!(out.stdout.is_empty());
    assert_eq!(s.git(&s.origin, &["log", "-1", "--format=%B", "feat"])?, "wf: checkpoint");
    assert_eq!(s.git(&s.origin, &["show", "feat:a"])?, "edited");
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), None);
    assert_eq!(s.sha(&s.repo, "refs/remotes/origin/feat"), None);
    assert!(s.git(&s.repo, &["config", "--get-regexp", "^branch\\.feat\\."]).is_err());
    Ok(())
}

#[test]
fn offload_without_checkpoint_and_with_force_pushes_branch_tip() -> TestResult {
    let s = Scratch::new("tip", true)?;
    let clean = s.worktree("clean")?;
    let clean_tip = s.commit_file(&clean, "b", "b")?;
    s.wf(&["close", "-o", "clean"])?;
    let forced = s.worktree("forced")?;
    let forced_tip = s.commit_file(&forced, "c", "c")?;
    std::fs::write(forced.join("c"), "uncommitted")?;
    s.wf(&["close", "-o", "-f", "forced"])?;
    assert_eq!(s.sha(&s.origin, "clean"), Some(clean_tip));
    assert_eq!(s.sha(&s.origin, "forced"), Some(forced_tip));
    assert_eq!((s.sha(&s.repo, "refs/heads/clean"), s.sha(&s.repo, "refs/heads/forced")), (None, None));
    Ok(())
}

#[test]
fn offload_without_remote_keeps_branch_with_one_extra_line() -> TestResult {
    let s = Scratch::new("no-remote", false)?;
    let wt = s.worktree("feat")?;
    std::fs::write(wt.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    let lines: Vec<&str> = stderr.lines().collect();
    assert!(lines.len() == 2 && lines[0].starts_with("wf: closed feat (checkpoint ") && !lines[0].contains("pushed"), "{stderr}");
    assert_eq!(lines[1], "wf: kept branch feat: no upstream and no origin remote");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%B", "feat"])?, "wf: checkpoint");
    Ok(())
}

#[test]
fn offload_keeps_branch_when_server_diverged_or_unreachable() -> TestResult {
    let s = Scratch::new("diverged", true)?;
    let wt = s.worktree("feat")?;
    let other = s.git(&s.repo, &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "other"])?;
    s.git(&s.repo, &["push", "-q", "origin", &format!("{other}:refs/heads/feat")])?;
    std::fs::write(wt.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert_eq!(stderr.lines().last(), Some("wf: kept branch feat: origin/feat has commits that feat does not have"), "{stderr}");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%B", "feat"])?, "wf: checkpoint");
    assert_eq!(s.sha(&s.origin, "feat"), Some(other));
    let lost = s.worktree("lost")?;
    std::fs::write(lost.join("a"), "edited")?;
    s.git(&s.repo, &["remote", "set-url", "origin", &s.root.join("missing.git").display().to_string()])?;
    let (_, stderr) = s.wf(&["close", "-o", "lost"])?;
    assert!(stderr.lines().last().is_some_and(|line| line.starts_with("wf: kept branch lost: could not push to origin: ")), "{stderr}");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%B", "lost"])?, "wf: checkpoint");
    Ok(())
}

#[test]
fn offload_pushes_to_same_branch_name_and_to_branch_remote() -> TestResult {
    let s = Scratch::new("upstream", true)?;
    let main_before = s.sha(&s.origin, "main");
    let x = s.root.join("x");
    s.git(&s.repo, &["worktree", "add", "-q", "--track", "-b", "x", &x.display().to_string(), "origin/main"])?;
    std::fs::write(x.join("a"), "edited")?;
    s.wf(&["close", "-o", "x"])?;
    assert_eq!(s.git(&s.origin, &["show", "x:a"])?, "edited");
    assert_eq!(s.sha(&s.origin, "main"), main_before);
    s.git(&s.root, &["init", "-q", "--bare", "-b", "main", "backup.git"])?;
    s.git(&s.repo, &["remote", "add", "backup", &s.root.join("backup.git").display().to_string()])?;
    let y = s.worktree("y")?;
    s.git(&s.repo, &["config", "branch.y.remote", "backup"])?;
    std::fs::write(y.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "-o", "y"])?;
    assert!(stderr.contains("· pushed to backup"), "{stderr}");
    assert_eq!(s.git(&s.root.join("backup.git"), &["show", "y:a"])?, "edited");
    assert_eq!(s.sha(&s.origin, "y"), None);
    Ok(())
}

#[test]
fn offload_pushes_to_push_remote_given_as_path_and_deletes_branch() -> TestResult {
    let s = Scratch::new("push-url", true)?;
    let origin = s.origin.display().to_string();
    for (branch, key) in [("url1", "branch.url1.pushRemote"), ("url2", "remote.pushDefault")] {
        let wt = s.worktree(branch)?;
        let tip = s.commit_file(&wt, branch, branch)?;
        s.git(&s.repo, &["config", key, &origin])?;
        let (_, stderr) = s.wf(&["close", "-o", branch])?;
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 2, "{stderr}");
        assert_eq!(lines[0], format!("wf: pushing {branch} to {origin}…"));
        assert!(lines[1].starts_with(&format!("wf: closed {branch} · pushed to {origin} · ")), "{stderr}");
        assert_eq!(s.sha(&s.origin, branch), Some(tip));
        assert_eq!(s.sha(&s.repo, &format!("refs/heads/{branch}")), None);
    }
    Ok(())
}

#[test]
fn offload_skips_default_branch_and_detached_head_and_keeps_branch_checked_out_elsewhere() -> TestResult {
    let s = Scratch::new("skips", true)?;
    let main_before = s.sha(&s.origin, "main");
    s.git(&s.repo, &["switch", "-q", "-c", "dev"])?;
    let main_wt = s.root.join("main-wt");
    s.git(&s.repo, &["worktree", "add", "-q", &main_wt.display().to_string(), "main"])?;
    std::fs::write(main_wt.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "-o", "main"])?;
    assert_eq!(stderr.lines().last(), Some("wf: kept branch main: it is the default branch of origin"), "{stderr}");
    assert_eq!(s.sha(&s.origin, "main"), main_before);
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%B", "main"])?, "wf: checkpoint");

    let detached = s.root.join("detached");
    s.git(&s.repo, &["worktree", "add", "-q", "--detach", &detached.display().to_string()])?;
    let refs_before = s.git(&s.origin, &["for-each-ref"])?;
    let (_, stderr) = s.wf(&["close", "-o", "detached"])?;
    assert_eq!(stderr.lines().collect::<Vec<_>>().len(), 1, "{stderr}");
    assert!(!stderr.contains("pushed"), "{stderr}");
    assert_eq!(s.git(&s.origin, &["for-each-ref"])?, refs_before);

    let feat_a = s.worktree("feat")?;
    let feat_b = s.root.join("feat-b");
    s.git(&s.repo, &["worktree", "add", "-q", "-f", &feat_b.display().to_string(), "feat"])?;
    std::fs::write(feat_a.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(!feat_a.exists() && feat_b.exists());
    assert!(stderr.contains("· pushed to origin"), "{stderr}");
    assert_eq!(stderr.lines().last(), Some(format!("wf: kept branch feat: it is checked out in {}", feat_b.display()).as_str()), "{stderr}");
    assert_eq!(s.sha(&s.origin, "feat"), s.sha(&s.repo, "refs/heads/feat"));
    assert_eq!(s.git(&s.origin, &["log", "-1", "--format=%B", "feat"])?, "wf: checkpoint");
    Ok(())
}

#[test]
fn offload_keeps_default_branch_of_origin_when_push_default_is_a_fork() -> TestResult {
    let s = Scratch::new("fork", true)?;
    let develop = s.worktree("develop")?;
    let tip = s.commit_file(&develop, "d", "d")?;
    s.git(&s.repo, &["push", "-q", "origin", "develop"])?;
    s.git(&s.repo, &["remote", "set-head", "origin", "develop"])?;
    s.git(&s.root, &["init", "-q", "--bare", "-b", "main", "fork.git"])?;
    let fork = s.root.join("fork.git");
    s.git(&s.repo, &["config", "remote.pushDefault", &fork.display().to_string()])?;
    let (_, stderr) = s.wf(&["close", "-o", "develop"])?;
    assert_eq!(stderr.lines().last(), Some("wf: kept branch develop: it is the default branch of origin"), "{stderr}");
    assert_eq!(s.sha(&s.repo, "refs/heads/develop"), Some(tip));
    assert_eq!(s.git(&fork, &["for-each-ref"])?, "");
    Ok(())
}

#[test]
fn offload_keeps_default_branch_when_remote_head_points_at_deleted_branch() -> TestResult {
    for remote in ["origin", "team/up"] {
        let s = Scratch::new(&format!("broken-head-{}", remote.replace('/', "-")), true)?;
        if remote != "origin" {
            s.git(&s.repo, &["remote", "add", remote, &s.origin.display().to_string()])?;
        }
        s.git(&s.repo, &["symbolic-ref", &format!("refs/remotes/{remote}/HEAD"), &format!("refs/remotes/{remote}/develop")])?;
        let develop = s.worktree("develop")?;
        let tip = s.commit_file(&develop, "d", "d")?;
        let (_, stderr) = s.wf(&["close", "-o", "develop"])?;
        assert_eq!(stderr.lines().last(), Some(format!("wf: kept branch develop: it is the default branch of {remote}").as_str()), "{stderr}");
        assert_eq!(s.sha(&s.repo, "refs/heads/develop"), Some(tip));
        assert_eq!(s.sha(&s.origin, "develop"), None);
    }
    Ok(())
}

#[test]
fn offload_pushes_when_a_remote_name_cannot_hold_a_ref() -> TestResult {
    let s = Scratch::new("bad-remote-name", true)?;
    for remote in ["bad name", "x..y"] {
        s.git(&s.repo, &["config", &format!("remote.{remote}.url"), &s.origin.display().to_string()])?;
    }
    let section = [&b"[remote \"caf\xe9\"]\n\turl = "[..], s.origin.as_os_str().as_bytes(), b"\n"].concat();
    std::fs::OpenOptions::new().append(true).open(s.repo.join(".git/config"))?.write_all(&section)?;
    let feat = s.worktree("feat")?;
    let tip = s.commit_file(&feat, "f", "f")?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(stderr.contains("· pushed to origin"), "{stderr}");
    assert_eq!(s.sha(&s.origin, "feat"), Some(tip));
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), None);
    Ok(())
}

#[test]
fn offload_pushes_when_an_unrelated_remote_name_is_too_long_for_a_ref_file() -> TestResult {
    let s = Scratch::new("long-remote-name", true)?;
    s.git(&s.repo, &["remote", "add", &"x".repeat(261), &s.origin.display().to_string()])?;
    let feat = s.worktree("feat")?;
    let tip = s.commit_file(&feat, "f", "f")?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(stderr.contains("· pushed to origin"), "{stderr}");
    assert_eq!(s.sha(&s.origin, "feat"), Some(tip));
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), None);
    Ok(())
}

#[test]
fn offload_pushes_to_the_exact_push_remote_name() -> TestResult {
    let s = Scratch::new("exact-push-remote", true)?;
    s.git(&s.root, &["init", "-q", "--bare", "-b", "main", "decoy.git"])?;
    let decoy = s.root.join("decoy.git");
    s.git(&s.repo, &["config", "remote.fork.url", &decoy.display().to_string()])?;
    for (branch, remote, shown) in [("feat", &b"fork "[..], "fork "), ("dash", b"-dash", "-dash"), ("cafe", b"caf\xe9", "caf\u{FFFD}")] {
        let bare = s.root.join(format!("{branch}.git"));
        s.git(&s.root, &["init", "-q", "--bare", "-b", "main", &bare.display().to_string()])?;
        let section = [&b"[remote \""[..], remote, b"\"]\n\turl = ", bare.as_os_str().as_bytes(), b"\n[branch \"", branch.as_bytes(), b"\"]\n\tpushRemote = \"", remote, b"\"\n"].concat();
        std::fs::OpenOptions::new().append(true).open(s.repo.join(".git/config"))?.write_all(&section)?;
        let wt = s.worktree(branch)?;
        let tip = s.commit_file(&wt, branch, branch)?;
        let (_, stderr) = s.wf(&["close", "-o", branch])?;
        assert_eq!(stderr.lines().next(), Some(format!("wf: pushing {branch} to {shown}…").as_str()), "{stderr}");
        assert!(stderr.contains(&format!("· pushed to {shown}")), "{stderr}");
        assert_eq!(s.sha(&bare, branch), Some(tip));
        assert_eq!(s.sha(&s.repo, &format!("refs/heads/{branch}")), None);
    }
    assert_eq!(s.git(&decoy, &["for-each-ref"])?, "");
    Ok(())
}

#[test]
fn offload_keeps_default_branch_of_a_remote_whose_name_is_not_utf8() -> TestResult {
    let s = Scratch::new("non-utf8-head", true)?;
    s.git(&s.repo, &["refs", "migrate", "--ref-format=reftable"])?;
    let section = [&b"[remote \"caf\xe9\"]\n\turl = "[..], s.origin.as_os_str().as_bytes(), b"\n"].concat();
    std::fs::OpenOptions::new().append(true).open(s.repo.join(".git/config"))?.write_all(&section)?;
    let status = Command::new("git").current_dir(&s.repo).env("HOME", &s.root).env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("symbolic-ref").arg(OsStr::from_bytes(b"refs/remotes/caf\xe9/HEAD")).arg(OsStr::from_bytes(b"refs/remotes/caf\xe9/develop")).status()?;
    assert!(status.success());
    let develop = s.worktree("develop")?;
    let tip = s.commit_file(&develop, "d", "d")?;
    let (_, stderr) = s.wf(&["close", "-o", "develop"])?;
    assert_eq!(stderr.lines().last(), Some("wf: kept branch develop: it is the default branch of caf\u{FFFD}"), "{stderr}");
    assert_eq!(s.sha(&s.repo, "refs/heads/develop"), Some(tip));
    assert_eq!(s.sha(&s.origin, "develop"), None);
    Ok(())
}

#[test]
fn offload_keeps_branch_when_a_remote_head_cannot_be_read() -> TestResult {
    let s = Scratch::new("unreadable-head", true)?;
    let feat = s.worktree("feat")?;
    let tip = s.commit_file(&feat, "f", "f")?;
    std::fs::write(s.repo.join(".git/refs/remotes/origin/HEAD"), "garbage\n")?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert_eq!(stderr.lines().last(), Some("wf: kept branch feat: git: fatal: No such ref: refs/remotes/origin/HEAD"), "{stderr}");
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), Some(tip));
    assert_eq!(s.sha(&s.origin, "feat"), None);
    Ok(())
}

#[test]
fn offload_deletes_tracking_ref_of_remote_with_only_pushurl() -> TestResult {
    let s = Scratch::new("pushurl", true)?;
    s.git(&s.root, &["init", "-q", "--bare", "-b", "main", "mirror.git"])?;
    let mirror = s.root.join("mirror.git");
    s.git(&s.repo, &["config", "remote.mirror.pushurl", &mirror.display().to_string()])?;
    s.git(&s.repo, &["config", "remote.mirror.fetch", "+refs/heads/*:refs/remotes/mirror/*"])?;
    let wt = s.worktree("feat")?;
    let tip = s.commit_file(&wt, "b", "b")?;
    s.git(&s.repo, &["config", "branch.feat.pushRemote", "mirror"])?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(stderr.contains("· pushed to mirror"), "{stderr}");
    assert_eq!(s.sha(&mirror, "feat"), Some(tip));
    assert_eq!(s.sha(&s.repo, "refs/remotes/mirror/feat"), None);
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), None);
    Ok(())
}

#[test]
fn offload_runs_pre_push_hook_and_keeps_branch_it_rejects() -> TestResult {
    let s = Scratch::new("hooks", true)?;
    let marker = s.root.join("pre-push-ran");
    let log = s.root.join("reference-transaction.log");
    let feat = s.worktree("feat")?;
    s.hook("pre-push", &format!("touch '{}'", marker.display()))?;
    s.hook("reference-transaction", &format!("cat >> '{}'", log.display()))?;
    std::fs::write(feat.join("a"), "edited")?;
    s.wf(&["close", "-o", "feat"])?;
    assert!(marker.exists());
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!logged.contains("refs/heads/"), "{logged}");
    assert!(s.sha(&s.origin, "feat").is_some() && s.sha(&s.repo, "refs/heads/feat").is_none());

    let blocked = s.worktree("blocked")?;
    s.hook("pre-push", "exit 1")?;
    std::fs::write(blocked.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "-o", "blocked"])?;
    assert!(stderr.lines().last().is_some_and(|line| line.starts_with("wf: kept branch blocked: could not push to origin: ")), "{stderr}");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%B", "blocked"])?, "wf: checkpoint");
    assert_eq!(s.sha(&s.origin, "blocked"), None);
    Ok(())
}

#[test]
fn offload_deletes_no_object_that_another_worktree_shares() -> TestResult {
    let s = Scratch::new("shared", true)?;
    s.git(&s.repo, &["switch", "-q", "-c", "side"])?;
    s.commit_file(&s.repo, "shared.txt", "shared-content")?;
    s.git(&s.repo, &["switch", "-q", "main"])?;
    let other = s.worktree("other")?;
    std::fs::write(other.join("shared.txt"), "shared-content")?;
    s.git(&other, &["stash", "-q", "-u"])?;
    let wt = s.worktree("feat")?;
    std::fs::write(wt.join("shared.txt"), "shared-content")?;
    std::fs::write(wt.join("unique.txt"), "unique-content")?;
    let unique = s.git(&wt, &["hash-object", "unique.txt"])?;
    s.wf(&["close", "-o", "feat"])?;
    let tree = s.git(&s.origin, &["rev-parse", "feat^{tree}"])?;
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), None);
    s.git(&s.repo, &["fsck", "--full", "--no-progress"])?;
    s.git(&other, &["fsck", "--full", "--no-progress"])?;
    s.git(&other, &["stash", "apply", "-q"])?;
    assert_eq!(std::fs::read_to_string(other.join("shared.txt"))?, "shared-content");
    assert!(s.repo.join(".git/objects").join(&unique[..2]).join(&unique[2..]).is_file());
    assert!(s.is_present(&tree));
    Ok(())
}

#[test]
fn offload_keeps_objects_an_unfinished_cherry_pick_still_needs() -> TestResult {
    let s = Scratch::new("cherry-pick", true)?;
    let wt = s.worktree("m1")?;
    s.commit_file(&wt, "a", "m1")?;
    std::fs::create_dir(wt.join("dir"))?;
    s.commit_file(&wt, "dir/d", "d")?;
    let tree = s.git(&wt, &["rev-parse", "m1^{tree}"])?;
    s.commit_file(&s.repo, "a", "main")?;
    assert!(s.git(&s.repo, &["cherry-pick", "m1~2..m1"]).is_err());
    s.wf(&["close", "-o", "m1"])?;
    assert_eq!(s.sha(&s.repo, "refs/heads/m1"), None);
    assert!(s.is_present(&tree));
    std::fs::write(s.repo.join("a"), "resolved")?;
    s.git(&s.repo, &["add", "a"])?;
    s.git(&s.repo, &["-c", "core.editor=true", "cherry-pick", "--continue"])?;
    assert_eq!(s.git(&s.repo, &["show", "HEAD:dir/d"])?, "d");
    Ok(())
}

#[test]
fn offload_pushes_no_tags_when_push_follow_tags_is_set() -> TestResult {
    let s = Scratch::new("follow-tags", true)?;
    let wt = s.worktree("feat")?;
    s.commit_file(&wt, "b", "b")?;
    s.git(&wt, &["tag", "-a", "-m", "local", "v-local"])?;
    s.git(&s.repo, &["config", "push.followTags", "true"])?;
    s.wf(&["close", "-o", "feat"])?;
    let listed = s.git(&s.repo, &["ls-remote", &s.origin.display().to_string()])?;
    assert!(listed.contains("refs/heads/feat") && !listed.contains("refs/tags/"), "{listed}");
    Ok(())
}

#[test]
fn close_without_offload_keeps_branch_and_pushes_nothing() -> TestResult {
    let s = Scratch::new("plain", true)?;
    let marker = s.root.join("pre-push-ran");
    s.hook("pre-push", &format!("touch '{}'", marker.display()))?;
    let wt = s.worktree("feat")?;
    std::fs::write(wt.join("a"), "edited")?;
    let (_, stderr) = s.wf(&["close", "feat"])?;
    assert!(stderr.lines().count() == 1 && !stderr.contains("pushed"), "{stderr}");
    assert_eq!(s.git(&s.repo, &["log", "-1", "--format=%B", "feat"])?, "wf: checkpoint");
    assert_eq!(s.sha(&s.origin, "feat"), None);
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn offload_deletes_branch_server_already_has_without_pushing() -> TestResult {
    let s = Scratch::new("on-server", true)?;
    let wt = s.worktree("feat")?;
    s.commit_file(&wt, "b", "b")?;
    s.git(&wt, &["push", "-q", "-u", "origin", "feat"])?;
    let server_before = s.sha(&s.origin, "feat");
    let marker = s.root.join("pre-push-ran");
    s.hook("pre-push", &format!("touch '{}'", marker.display()))?;
    let config_marker = s.root.join("config-hook-ran");
    s.git(&s.repo, &["config", "hook.log.event", "pre-push"])?;
    s.git(&s.repo, &["config", "hook.log.command", &format!("touch '{}'", config_marker.display())])?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(!marker.exists() && !config_marker.exists() && !stderr.contains("pushing"), "{stderr}");
    assert!(stderr.contains("wf: closed feat · already on origin"), "{stderr}");
    assert_eq!(s.sha(&s.origin, "feat"), server_before);
    assert_eq!((s.sha(&s.repo, "refs/heads/feat"), s.sha(&s.repo, "refs/remotes/origin/feat")), (None, None));
    Ok(())
}

#[test]
fn offload_cleanup_in_partial_clone_fetches_nothing_from_server() -> TestResult {
    let s = Scratch::new("partial", true)?;
    s.git(&s.origin, &["config", "uploadpack.allowFilter", "true"])?;
    s.git(&s.repo, &["switch", "-q", "-c", "feat"])?;
    s.commit_file(&s.repo, "old.txt", "old-content")?;
    s.git(&s.repo, &["rm", "-q", "old.txt"])?;
    s.git(&s.repo, &["commit", "-qm", "drop old"])?;
    s.git(&s.repo, &["push", "-q", "origin", "feat"])?;
    std::fs::remove_dir_all(&s.repo)?;
    s.git(&s.root, &["clone", "-q", "--filter=tree:0", &format!("file://{}", s.origin.display()), "repo"])?;
    s.git(&s.repo, &["config", "user.name", "a"])?;
    s.git(&s.repo, &["config", "user.email", "a@b"])?;
    let wt = s.root.join("feat");
    s.git(&s.repo, &["worktree", "add", "-q", &wt.display().to_string(), "feat"])?;
    let tip = s.commit_file(&wt, "b", "b")?;
    let marker = s.root.join("upload-pack-ran");
    s.git(&s.repo, &["config", "remote.origin.uploadpack", &format!("touch '{}'; git-upload-pack", marker.display())])?;
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(stderr.contains("· pushed to origin"), "{stderr}");
    assert!(!marker.exists(), "{stderr}");
    assert_eq!(s.sha(&s.origin, "feat"), Some(tip));
    s.git(&s.repo, &["fsck", "--no-progress"])?;
    Ok(())
}

#[test]
fn offload_server_ahead_in_partial_clone_fetches_nothing() -> TestResult {
    let s = Scratch::new("partial-ahead", true)?;
    s.git(&s.origin, &["config", "uploadpack.allowFilter", "true"])?;
    s.git(&s.repo, &["switch", "-q", "-c", "feat"])?;
    let tip = s.commit_file(&s.repo, "b", "b")?;
    s.git(&s.repo, &["push", "-q", "origin", "feat"])?;
    let ahead = s.git(&s.repo, &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "ahead"])?;
    let seed = s.root.join("seed");
    std::fs::rename(&s.repo, &seed)?;
    s.git(&s.root, &["clone", "-q", "--filter=blob:none", &format!("file://{}", s.origin.display()), "repo"])?;
    s.git(&seed, &["push", "-q", "origin", &format!("{ahead}:refs/heads/feat")])?;
    let wt = s.root.join("feat");
    s.git(&s.repo, &["worktree", "add", "-q", &wt.display().to_string(), "feat"])?;
    let calls = s.root.join("upload-pack-calls");
    let upload_pack = format!("echo call >> '{0}'; test $(wc -l < '{0}') -gt 1 && sleep 30; git-upload-pack", calls.display());
    s.git(&s.repo, &["config", "remote.origin.uploadpack", &upload_pack])?;
    let started = std::time::Instant::now();
    let (_, stderr) = s.wf(&["close", "-o", "feat"])?;
    assert!(started.elapsed() < std::time::Duration::from_secs(15), "{stderr}");
    assert_eq!(std::fs::read_to_string(&calls)?.lines().count(), 1, "{stderr}");
    assert_eq!(stderr.lines().last(), Some("wf: kept branch feat: origin/feat has commits that feat does not have"), "{stderr}");
    assert_eq!(s.sha(&s.repo, "refs/heads/feat"), Some(tip));
    assert_eq!(s.sha(&s.origin, "feat").as_deref(), Some(ahead.as_str()));
    assert!(s.git(&s.repo, &["--no-lazy-fetch", "cat-file", "-e", &ahead]).is_err());
    Ok(())
}
