use std::{path::{Path, PathBuf}, process::Command};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Scratch {
    root: PathBuf,
    repo: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Result<Scratch, Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("wf-test-report-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo/build"))?;
        let root = root.canonicalize()?;
        let repo = root.join("repo");
        std::fs::write(repo.join(".gitignore"), "build/\n")?;
        std::fs::write(repo.join("build/out.o"), vec![7u8; 4 << 20])?;
        let s = Scratch { root, repo };
        s.git(&["init", "-q", "-b", "main"])?;
        s.git(&["add", "-A"])?;
        s.git(&["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "base"])?;
        Ok(s)
    }

    fn git(&self, args: &[&str]) -> TestResult {
        let out = Command::new("git").current_dir(&self.repo).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").args(args).output()?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
        }
        Ok(())
    }

    fn wf(&self, dir: &Path, args: &[&str]) -> Result<(String, String), Box<dyn std::error::Error>> {
        let out = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(dir).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env("WF_NO_AUTO_CLOSE", "1").args(args).output()?;
        if !out.status.success() {
            return Err(format!("wf {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into())
        }
        Ok((String::from_utf8(out.stdout)?, String::from_utf8(out.stderr)?))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn marked_branches(list: &str) -> Vec<String> {
    list.lines().filter(|line| line.get(1..2) == Some("C")).filter_map(|line| line.split_whitespace().nth(1).map(str::to_owned)).collect()
}

#[test]
fn list_marks_checkout_that_contains_current_folder_not_main_checkout() -> TestResult {
    let s = Scratch::new("marker")?;
    s.wf(&s.repo, &["new", "feat"])?;
    let wt = s.root.join("repo.worktrees/feat");
    std::fs::create_dir_all(wt.join("sub"))?;
    assert_eq!(marked_branches(&s.wf(&wt.join("sub"), &["list"])?.0), ["feat"]);
    assert_eq!(marked_branches(&s.wf(&s.repo, &["list"])?.0), ["main"]);
    Ok(())
}

#[test]
fn close_of_clone_reports_size_removed_and_copy_on_write_share_not_only_zero_freed() -> TestResult {
    let s = Scratch::new("close-size")?;
    s.wf(&s.repo, &["new", "feat"])?;
    let (_, stderr) = s.wf(&s.repo, &["close", "feat"])?;
    let line = stderr.lines().find(|line| line.starts_with("wf: closed feat")).ok_or(stderr.clone())?;
    let removed = line.split(" · ").nth(1).and_then(|part| part.split(" removed").next()).ok_or(line)?;
    assert!(removed.ends_with(" MB"), "{line}");
    assert!(line.contains(" of disk freed ("), "{line}");
    assert!(line.ends_with(" was shared with other checkouts by copy-on-write)"), "{line}");
    Ok(())
}

#[test]
fn close_with_checkpoint_reports_data_that_the_checkpoint_keeps() -> TestResult {
    let s = Scratch::new("close-checkpoint")?;
    s.wf(&s.repo, &["new", "feat"])?;
    std::fs::write(s.root.join("repo.worktrees/feat/notes.txt"), vec![7u8; 1 << 20])?;
    let (_, stderr) = s.wf(&s.repo, &["close", "feat"])?;
    let line = stderr.lines().find(|line| line.starts_with("wf: closed feat (checkpoint ")).ok_or(stderr.clone())?;
    assert!(line.contains(" of disk freed, ") && line.contains(" kept in the repository by the checkpoint ("), "{line}");
    Ok(())
}
