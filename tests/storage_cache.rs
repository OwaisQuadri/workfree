use std::{fs::File, path::PathBuf, process::{Command, Output}, time::{Duration, Instant}};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Res<T> = Result<T, Box<dyn std::error::Error>>;

struct Scratch {
    root: PathBuf,
    repo: PathBuf,
    worktree: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Res<Scratch> {
        let root = std::env::temp_dir().join(format!("wf-test-storage-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo"))?;
        let root = root.canonicalize()?;
        let scratch = Scratch { repo: root.join("repo"), worktree: root.join("feature"), root };
        scratch.git(&["init", "-q", "-b", "main"])?;
        std::fs::write(scratch.repo.join("a"), "a")?;
        scratch.git(&["add", "a"])?;
        scratch.git(&["-c", "user.name=a", "-c", "user.email=a@b", "commit", "-qm", "base"])?;
        scratch.git(&["worktree", "add", "-q", "-b", "feature", &scratch.worktree.to_string_lossy()])?;
        Ok(scratch)
    }

    fn git(&self, args: &[&str]) -> Res<()> {
        let out = Command::new("git").current_dir(&self.repo).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("GIT_CONFIG").args(args).output()?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned().into())
        }
        Ok(())
    }

    fn wf(&self, args: &[&str]) -> Res<Output> {
        let out = Command::new(env!("CARGO_BIN_EXE_wf")).current_dir(&self.repo).env("HOME", &self.root).env("GIT_CONFIG_NOSYSTEM", "1").env("WF_NO_AUTO_CLOSE", "1").args(args).output()?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(out)
    }

    fn wf_list(&self, extra: &[&str]) -> Res<Output> {
        self.wf(&[&["list"], extra].concat())
    }

    fn cache_folder(&self) -> PathBuf {
        self.root.join("Library/Caches/workfree")
    }

    fn cache_entry(&self) -> Option<serde_json::Value> {
        let cache: serde_json::Value = serde_json::from_slice(&std::fs::read(self.cache_folder().join("WorktreeStorageCacheEntries.json")).ok()?).ok()?;
        Some(cache[self.worktree.to_str()?].clone())
    }

    fn since_event_id(&self) -> Option<u64> {
        self.cache_entry()?["since_event_id"].as_u64()
    }

    fn cached_private(&self) -> Option<u64> {
        self.cache_entry()?["storage"]["private"].as_u64()
    }

    fn remove(&self) -> std::io::Result<()> {
        std::fs::remove_dir_all(&self.root)
    }
}

fn wait_for_helper_end(scratch: &Scratch) -> Res<()> {
    File::open(scratch.cache_folder().join("refresh.lock"))?.lock()?;
    Ok(())
}

#[test]
fn list_after_history_wait_ends_starts_helper_that_moves_event_id_forward() -> TestResult {
    let scratch = Scratch::new("timeout")?;
    scratch.wf_list(&[])?;
    let measured = scratch.since_event_id().ok_or("wf list did not cache the worktree")?;
    scratch.wf_list(&["--history-wait-ms", "0"])?;
    let started = Instant::now();
    while scratch.since_event_id().is_none_or(|since| since <= measured) {
        if started.elapsed() > Duration::from_secs(20) { return Err("the cache refresh helper did not update the cache".into()) }
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_for_helper_end(&scratch)?;
    Ok(scratch.remove()?)
}

#[test]
fn list_after_change_prints_cached_size_and_helper_caches_new_size() -> TestResult {
    let scratch = Scratch::new("changed")?;
    let first = scratch.wf_list(&[])?;
    assert!(!scratch.cache_folder().join("refresh.lock").exists());
    let measured_at = scratch.since_event_id().ok_or("wf list did not cache the worktree")?;
    let measured = scratch.cached_private().ok_or("wf list did not cache the worktree size")?;
    std::fs::write(scratch.worktree.join("big"), vec![1u8; 1_000_000])?;
    let started = Instant::now();
    while unsafe { objc2_core_services::FSEventsGetCurrentEventId() } <= measured_at {
        if started.elapsed() > Duration::from_secs(5) { return Err("no file system event after the write".into()) }
        std::thread::sleep(Duration::from_millis(10));
    }
    let second = scratch.wf_list(&["--history-wait-ms", "10000"])?;
    assert_eq!(String::from_utf8_lossy(&second.stdout), String::from_utf8_lossy(&first.stdout));
    while scratch.cached_private().is_none_or(|private| private <= measured) {
        if started.elapsed() > Duration::from_secs(20) { return Err("the cache refresh helper did not cache the new size".into()) }
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_for_helper_end(&scratch)?;
    Ok(scratch.remove()?)
}

#[test]
fn list_with_day_old_cache_prints_cached_size_without_measuring_and_helper_measures_again() -> TestResult {
    let scratch = Scratch::new("expired")?;
    let first = scratch.wf_list(&[])?;
    assert!(first.stderr.is_empty(), "{}", String::from_utf8_lossy(&first.stderr));
    let file = scratch.cache_folder().join("WorktreeStorageCacheEntries.json");
    let mut cache: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
    let key = scratch.worktree.to_str().ok_or("worktree path is not UTF-8")?;
    let entry = &mut cache[key];
    let day_old = entry["cached_at"]["secs_since_epoch"].as_u64().ok_or("no cached_at")? - 25 * 60 * 60;
    entry["cached_at"]["secs_since_epoch"] = day_old.into();
    entry["storage"] = serde_json::json!({ "allocated": 7_000_000_000u64, "private": 7_000_000_000u64 });
    std::fs::write(&file, serde_json::to_vec(&cache)?)?;
    let second = scratch.wf_list(&[])?;
    assert!(String::from_utf8_lossy(&second.stdout).contains("7.00 GB"), "{}", String::from_utf8_lossy(&second.stdout));
    let started = Instant::now();
    while scratch.cache_entry().and_then(|entry| entry["cached_at"]["secs_since_epoch"].as_u64()).is_none_or(|secs| secs <= day_old) {
        if started.elapsed() > Duration::from_secs(20) { return Err("the cache refresh helper did not measure the day-old entry again".into()) }
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_for_helper_end(&scratch)?;
    assert!(scratch.cached_private().is_some_and(|private| private < 7_000_000_000));
    Ok(scratch.remove()?)
}

#[test]
fn status_and_list_do_not_disagree_on_worktree_count_and_sizes() -> TestResult {
    let scratch = Scratch::new("status-list")?;
    let listed = String::from_utf8(scratch.wf_list(&[])?.stdout)?;
    let status = String::from_utf8(scratch.wf(&["status"])?.stdout)?;
    let list_summary = listed.lines().next().ok_or("wf list printed nothing")?;
    assert_eq!(status.lines().next(), Some(list_summary));
    assert!(list_summary.starts_with("1 worktree · "), "{list_summary}");
    Ok(scratch.remove()?)
}

#[test]
fn status_all_prints_repositories_as_aligned_table_like_list() -> TestResult {
    let scratch = Scratch::new("status-all")?;
    let status = String::from_utf8(scratch.wf(&["status", "-a"])?.stdout)?;
    let lines: Vec<&str> = status.lines().collect();
    let blank = lines.iter().position(|line| line.is_empty()).ok_or("wf status -a printed no blank line")?;
    let (table, footer) = (&lines[..blank], &lines[blank + 1..]);
    let header = table.first().ok_or("wf status -a printed no table")?;
    assert_eq!(header.split("  ").map(str::trim).filter(|cell| !cell.is_empty()).collect::<Vec<_>>(), ["REPOSITORY", "WORKTREES", "ON DISK", "SAVED", "RECLAIMED"], "{status}");
    assert!(table[1..].iter().any(|row| row.starts_with("~/repo ")), "{status}");
    assert!(table.iter().all(|row| row.chars().count() == header.chars().count()), "{status}");
    assert_eq!(footer.len(), 2, "{status}");
    let summary = footer[0];
    assert!(summary.starts_with("1 worktree · "), "{summary}");
    assert!(summary.contains(" on disk · ") && summary.contains(" saved by copy-on-write"), "{summary}");
    assert!(!summary.contains("allocated") && !summary.contains("private"), "{summary}");
    assert_eq!(footer[1], "no worktrees closed yet");
    Ok(scratch.remove()?)
}

fn parse_bytes(cell: &str) -> Res<f64> {
    let mut parts = cell.split_whitespace();
    let number: f64 = parts.next().ok_or("empty size")?.parse()?;
    let exponent = match parts.next().ok_or("size has no unit")? {
        "B" => 0,
        "kB" => 3,
        "MB" => 6,
        "GB" => 9,
        unit => return Err(format!("unknown unit {unit}").into()),
    };
    Ok(number * 10f64.powi(exponent))
}

#[test]
fn on_disk_counts_only_blocks_a_clone_does_not_share() -> TestResult {
    let scratch = Scratch::new("on-disk")?;
    let size = 20_000_000.0;
    std::fs::write(scratch.repo.join("big"), vec![7u8; 20_000_000])?;
    let copied = Command::new("cp").arg("-c").arg(scratch.repo.join("big")).arg(scratch.worktree.join("big")).status()?;
    assert!(copied.success());
    let listed = String::from_utf8(scratch.wf_list(&[])?.stdout)?;
    let lines: Vec<&str> = listed.lines().collect();
    let header: Vec<&str> = lines.get(2).ok_or("wf list printed no table")?.split("  ").map(str::trim).filter(|cell| !cell.is_empty()).collect();
    assert_eq!(header, ["BRANCH", "PATH", "ON DISK", "SAVED"], "{listed}");
    let main_row = lines.iter().find(|line| line.starts_with('*')).ok_or("wf list printed no row for the main checkout")?;
    let main_cells: Vec<&str> = main_row.split("  ").map(str::trim).filter(|cell| !cell.is_empty()).collect();
    let [_, _, main_on_disk, _] = main_cells[..] else { return Err(format!("unexpected row: {main_row}").into()) };
    assert!(parse_bytes(main_on_disk)? > size * 0.99, "{listed}");
    let row = lines.iter().find(|line| line.contains("~/feature")).ok_or("wf list printed no row for the worktree")?;
    let cells: Vec<&str> = row.split("  ").map(str::trim).filter(|cell| !cell.is_empty()).collect();
    let [_, _, on_disk, saved] = cells[..] else { return Err(format!("unexpected row: {row}").into()) };
    let saved = saved.split(" (").next().ok_or("empty saved cell")?;
    assert!(parse_bytes(on_disk)? < size / 100.0, "{listed}");
    assert!(parse_bytes(saved)? > size * 0.99, "{listed}");
    let summary = lines.first().ok_or("wf list printed nothing")?;
    assert!(summary.starts_with(&format!("1 worktree · {on_disk} on disk · {saved} saved by copy-on-write")), "{listed}");
    Ok(scratch.remove()?)
}

#[test]
fn list_within_history_wait_starts_no_helper() -> TestResult {
    let scratch = Scratch::new("no-timeout")?;
    scratch.wf_list(&[])?;
    let measured = scratch.since_event_id().ok_or("wf list did not cache the worktree")?;
    scratch.wf_list(&["--history-wait-ms", "10000"])?;
    std::thread::sleep(Duration::from_millis(500));
    assert!(!scratch.cache_folder().join("refresh.lock").exists());
    assert!(scratch.since_event_id().is_some_and(|since| since > measured));
    Ok(scratch.remove()?)
}
