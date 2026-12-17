use std::{os::unix::fs::FileTypeExt, path::{Path, PathBuf}, process::{Command, Output}};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const WROTE: &str = "wf: wrote .wf-ignore (edit or delete it)";

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
    }
    Ok(out.stdout)
}

fn repo(name: &str, tracked: &[(&str, &str)]) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("wf-test-wf-ignore-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("repo"))?;
    let root = root.canonicalize()?;
    let repo = root.join("repo");
    git(&repo, &["init", "-q"])?;
    for (path, content) in tracked {
        write(&repo, path, content)?;
    }
    git(&repo, &["add", "-A"])?;
    git(&repo, &["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-q", "--allow-empty", "-m", "c"])?;
    Ok((root, repo))
}

fn write(dir: &Path, path: &str, content: &str) -> std::io::Result<()> {
    let path = dir.join(path);
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)? }
    std::fs::write(path, content)
}

fn wf_new(root: &Path, repo: &Path, name: &str) -> Result<(Output, PathBuf), Box<dyn std::error::Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(repo).env("HOME", root).env("WF_NO_AUTO_CLOSE", "1").args(["new", name, "--keep-changes"]).output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
    }
    Ok((out, root.join("repo.worktrees").join(name)))
}

fn wrote(out: &Output) -> bool {
    String::from_utf8_lossy(&out.stderr).lines().any(|line| line == WROTE)
}

#[test]
fn wf_new_writes_only_sections_whose_marker_exists_and_uses_them() -> TestResult {
    let (root, repo) = repo("sections", &[("pyproject.toml", ""), ("CMakeLists.txt", ""), ("Cargo.toml", ""), ("src/main.rs", "fn main() {}")])?;
    write(&repo, ".venv/bin/python", "")?;
    write(&repo, "CMakeFiles/x", "")?;
    let (out, wt) = wf_new(&root, &repo, "feat")?;
    let written = std::fs::read_to_string(repo.join(".wf-ignore"));
    let is_venv_copied = wt.join(".venv").exists();
    let is_cmake_files_copied = wt.join("CMakeFiles").exists();
    let status = git(&repo, &["status", "--porcelain", "--", ".wf-ignore"]);
    std::fs::remove_dir_all(&root)?;
    let written = written?;
    assert!(wrote(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(written.starts_with("# wf: paths not copied into new worktrees. Edit freely; an empty file copies everything.\n"), "{written}");
    let patterns: Vec<&str> = written.lines().filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    assert_eq!(patterns, [".venv/", "venv/", "CMakeCache.txt", "CMakeFiles/"]);
    assert!(!is_venv_copied);
    assert!(!is_cmake_files_copied);
    assert_eq!(status?, b"?? .wf-ignore\n");
    Ok(())
}

#[test]
fn wf_new_writes_no_wf_ignore_without_marker() -> TestResult {
    let (root, repo) = repo("no-marker", &[("README.md", "")])?;
    let (out, _) = wf_new(&root, &repo, "feat")?;
    let is_written = repo.join(".wf-ignore").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(!is_written);
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(())
}

#[test]
fn wf_new_never_overwrites_existing_wf_ignore() -> TestResult {
    let (root, repo) = repo("existing", &[("pyproject.toml", "")])?;
    write(&repo, ".wf-ignore", "/cache/\n")?;
    write(&repo, "cache/x", "")?;
    write(&repo, ".venv/bin/python", "")?;
    let (out, wt) = wf_new(&root, &repo, "feat")?;
    let kept = std::fs::read_to_string(repo.join(".wf-ignore"));
    let is_cache_copied = wt.join("cache").exists();
    let is_venv_copied = wt.join(".venv/bin/python").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(!wrote(&out));
    assert_eq!(kept?, "/cache/\n");
    assert!(!is_cache_copied);
    assert!(is_venv_copied);
    Ok(())
}

#[test]
fn wf_new_copies_everything_with_comment_only_wf_ignore_and_keeps_it() -> TestResult {
    let (root, repo) = repo("comment-only", &[("pyproject.toml", "")])?;
    write(&repo, ".wf-ignore", "# opted out\n")?;
    write(&repo, ".venv/bin/python", "")?;
    let (out, wt) = wf_new(&root, &repo, "feat")?;
    let kept = std::fs::read_to_string(repo.join(".wf-ignore"));
    let is_venv_copied = wt.join(".venv/bin/python").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(!wrote(&out));
    assert_eq!(kept?, "# opted out\n");
    assert!(is_venv_copied);
    Ok(())
}

#[test]
fn wf_new_finds_flutter_marker_in_subfolder() -> TestResult {
    let (root, repo) = repo("flutter", &[("Pillars/muslim_plus/pubspec.yaml", "")])?;
    write(&repo, "Pillars/muslim_plus/ios/Flutter/Generated.xcconfig", "")?;
    let (out, wt) = wf_new(&root, &repo, "feat")?;
    let written = std::fs::read_to_string(repo.join(".wf-ignore"));
    let is_generated_copied = wt.join("Pillars/muslim_plus/ios/Flutter/Generated.xcconfig").exists();
    std::fs::remove_dir_all(&root)?;
    let written = written?;
    assert!(wrote(&out));
    assert!(written.contains("\n**/ios/Flutter/Generated.xcconfig\n**/ios/Flutter/flutter_export_environment.sh\n"), "{written}");
    assert!(!is_generated_copied);
    Ok(())
}

#[test]
fn wf_new_writes_rust_rule_only_when_tracked_source_compiles_in_its_path() -> TestResult {
    let (root, repo) = repo("rust", &[("Cargo.toml", ""), ("src/main.rs", "fn main() {}\n    // do not use env!(\"CARGO_BIN_EXE_wf\")\n/// env!(\"CARGO_MANIFEST_DIR\")\n")])?;
    write(&repo, "tests/untracked.rs", "const BIN: &str = env!(\"CARGO_BIN_EXE_wf\");")?;
    let (first, _) = wf_new(&root, &repo, "first")?;
    let is_written_for_untracked = repo.join(".wf-ignore").exists();
    write(&repo, "build.rs", "const DIR: &str = env!(\"CARGO_MANIFEST_DIR\");")?;
    git(&repo, &["add", "build.rs"])?;
    write(&repo, "target/debug/x", "")?;
    let (second, wt) = wf_new(&root, &repo, "second")?;
    let written = std::fs::read_to_string(repo.join(".wf-ignore"));
    let is_target_copied = wt.join("target").exists();
    std::fs::remove_dir_all(&root)?;
    let written = written?;
    assert!(!wrote(&first));
    assert!(!is_written_for_untracked);
    assert!(wrote(&second));
    assert!(written.ends_with("\n/target/\n"), "{written}");
    assert!(!is_target_copied);
    Ok(())
}

#[test]
fn wf_new_skips_commented_env_use_when_git_grep_prints_line_and_column() -> TestResult {
    let (root, repo) = repo("rust-grep-config", &[("Cargo.toml", ""), ("src/main.rs", "fn main() {}\n// env!(\"CARGO_BIN_EXE_wf\")\n")])?;
    git(&repo, &["config", "grep.lineNumber", "true"])?;
    git(&repo, &["config", "grep.column", "true"])?;
    let (out, _) = wf_new(&root, &repo, "feat")?;
    let is_written = repo.join(".wf-ignore").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(!wrote(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!is_written);
    Ok(())
}

#[test]
fn wf_new_skips_commented_env_use_in_file_marked_binary() -> TestResult {
    let (root, repo) = repo("rust-binary-attribute", &[("Cargo.toml", ""), (".gitattributes", "*.rs binary\n"), ("src/main.rs", "fn main() {}\n// env!(\"CARGO_MANIFEST_DIR\")\n")])?;
    let (out, _) = wf_new(&root, &repo, "feat")?;
    let is_written = repo.join(".wf-ignore").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(!wrote(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!is_written);
    Ok(())
}

#[test]
fn wf_new_from_linked_worktree_writes_wf_ignore_there_and_uses_it() -> TestResult {
    let (root, repo) = repo("linked", &[("Cargo.toml", ""), ("build.rs", "const DIR: &str = env!(\"CARGO_MANIFEST_DIR\");")])?;
    let linked = root.join("linked");
    git(&repo, &["worktree", "add", "-q", "-b", "linked", linked.to_str().ok_or("temp path is not UTF-8")?])?;
    write(&linked, "target/debug/x", "")?;
    let (out, wt) = wf_new(&root, &linked, "feat")?;
    let written = std::fs::read_to_string(linked.join(".wf-ignore"));
    let is_written_in_main = repo.join(".wf-ignore").exists();
    let is_target_copied = wt.join("target").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(wrote(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(written?.ends_with("\n/target/\n"));
    assert!(!is_written_in_main);
    assert!(!is_target_copied);
    Ok(())
}

#[test]
fn wf_new_copies_fifos_in_whole_cloned_and_per_file_folders() -> TestResult {
    let (root, repo) = repo("fifo", &[("README.md", "")])?;
    write(&repo, ".wf-ignore", "skipme/\n")?;
    write(&repo, "per-file/skipme/x", "")?;
    std::fs::create_dir(repo.join("whole"))?;
    let made = Command::new("mkfifo").arg(repo.join("per-file/fifo")).arg(repo.join("whole/fifo")).status()?;
    let (_, wt) = wf_new(&root, &repo, "feat")?;
    let per_file = std::fs::symlink_metadata(wt.join("per-file/fifo"));
    let whole = std::fs::symlink_metadata(wt.join("whole/fifo"));
    let is_skipme_copied = wt.join("per-file/skipme").exists();
    std::fs::remove_dir_all(&root)?;
    assert!(made.success());
    assert!(per_file?.file_type().is_fifo());
    assert!(whole?.file_type().is_fifo());
    assert!(!is_skipme_copied);
    Ok(())
}

#[test]
fn wf_new_copies_folder_holding_unreadable_fifo_file_by_file_when_whole_clone_fails() -> TestResult {
    let (root, repo) = repo("unreadable-fifo", &[("README.md", "")])?;
    git(&repo, &["branch", "existing"])?;
    write(&repo, ".wf-ignore", "/ignored/\n")?;
    write(&repo, "other/a", "a")?;
    let made = Command::new("mkfifo").args(["-m", "000"]).arg(repo.join("other/p")).status()?;
    let mut copies = Vec::new();
    for name in ["fresh", "existing"] {
        let copied = wf_new(&root, &repo, name).and_then(|(_, wt)| {
            let fifo = std::fs::symlink_metadata(wt.join("other/p"))?;
            Ok((std::fs::read_to_string(wt.join("other/a"))?, fifo.file_type().is_fifo(), std::os::unix::fs::PermissionsExt::mode(&fifo.permissions()) & 0o777))
        });
        copies.push(copied);
    }
    std::fs::remove_dir_all(&root)?;
    assert!(made.success());
    for copied in copies {
        assert_eq!(copied?, ("a".to_owned(), true, 0));
    }
    Ok(())
}

#[test]
fn write_default_wf_ignore_keeps_foreign_file_with_its_temp_name() -> TestResult {
    let (root, repo) = repo("foreign-temp", &[("pyproject.toml", "")])?;
    let foreign = repo.join(format!(".wf-ignore.{}.tmp", std::process::id()));
    std::fs::write(&foreign, "foreign")?;
    let worktrees = workfree_rust::Worktree::list(Some(&repo))?;
    let is_written = worktrees.iter().find(|wt| wt.path == repo).map(workfree_rust::Worktree::write_default_wf_ignore);
    let kept = std::fs::read_to_string(&foreign);
    let written = std::fs::read_to_string(repo.join(".wf-ignore"));
    std::fs::remove_dir_all(&root)?;
    assert!(is_written.ok_or("main worktree not listed")??);
    assert_eq!(kept?, "foreign");
    assert!(written?.ends_with("\n.venv/\nvenv/\n"));
    Ok(())
}

#[test]
fn wf_ignore_that_matches_nothing_inside_folder_clones_it_whole() -> TestResult {
    let (root, repo) = repo("whole-clone", &[("README.md", "")])?;
    write(&repo, ".wf-ignore", "skipme/\n/deep/a/b/anchored.txt\n")?;
    write(&repo, "node_modules/pkg/lib/index.js", "index")?;
    let set = Command::new("xattr").args(["-w", "com.workfree.test", "whole"]).arg(repo.join("node_modules")).status()?;
    let (_, wt) = wf_new(&root, &repo, "feat")?;
    let copied = std::fs::read_to_string(wt.join("node_modules/pkg/lib/index.js"));
    let folder_attribute = Command::new("xattr").args(["-p", "com.workfree.test"]).arg(wt.join("node_modules")).output();
    std::fs::remove_dir_all(&root)?;
    assert!(set.success());
    assert_eq!(copied?, "index");
    assert_eq!(folder_attribute?.stdout, b"whole\n");
    Ok(())
}

#[test]
fn wf_ignore_skips_ignored_paths_inside_deep_folder() -> TestResult {
    let (root, repo) = repo("deep", &[("README.md", "")])?;
    write(&repo, ".wf-ignore", "skipme/\n/deep/a/b/anchored.txt\n")?;
    write(&repo, "deep/a/b/kept.txt", "kept")?;
    write(&repo, "deep/a/b/anchored.txt", "")?;
    write(&repo, "deep/a/b/c/skipme/x", "")?;
    let (_, wt) = wf_new(&root, &repo, "feat")?;
    let kept = std::fs::read_to_string(wt.join("deep/a/b/kept.txt"));
    let is_anchored_copied = wt.join("deep/a/b/anchored.txt").exists();
    let is_skipme_copied = wt.join("deep/a/b/c/skipme").exists();
    let is_c_copied = wt.join("deep/a/b/c").is_dir();
    std::fs::remove_dir_all(&root)?;
    assert_eq!(kept?, "kept");
    assert!(!is_anchored_copied);
    assert!(!is_skipme_copied);
    assert!(is_c_copied);
    Ok(())
}
