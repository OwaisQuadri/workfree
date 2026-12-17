mod auto_close;
mod commands;
mod shell_hook;

use commands::*;
use shell_hook::{Shell, ShellHookErr};
use std::process::ExitCode;
use std::{collections::HashSet, error::Error, io::IsTerminal, path::{Path, PathBuf}, time::{Duration, Instant, SystemTime}};
use clap::Parser;
use workfree_rust::{ Closed, Created, LedgerErr, Offload, ReclaimRecord, Reclaimed, Worktree, WorktreeErr, WorktreeStorage, is_force_warning_on, known_repositories, load_cache, measure_all, refresh_cache, remember_repository, update_cache };

fn peak_rss_kb() -> u64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    u.ru_maxrss as u64 / 1024 // B -> KB
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    let digits = bytes.checked_ilog10().unwrap_or(0) + 1;
    if digits <= 3 { return format!("{bytes} B") }
    let mut dropped = digits - 3;
    let divisor = 10u64.pow(dropped);
    let mut figures = bytes / divisor + u64::from(bytes % divisor >= divisor / 2);
    if figures == 1000 {
        figures = 100;
        dropped += 1;
    }
    let exponent = dropped + 2;
    let figures = figures.to_string();
    let (whole, fraction) = figures.split_at((exponent % 3 + 1) as usize);
    let separator = if fraction.is_empty() { "" } else { "." };
    format!("{whole}{separator}{fraction} {}", UNITS[(exponent / 3) as usize])
}

fn format_path(path: &Path) -> String {
    if
        let Some(home_dir) = std::env::home_dir() &&
        let Ok(tilde_home_path) = path.strip_prefix(&home_dir)
    {
        let joined_path = Path::new("~/").join(tilde_home_path);
        format!("{}", joined_path.display())
    } else {
        format!("{}", path.display())
    }
}

fn format_date(unix_seconds: u64) -> String {
    let time = libc::time_t::try_from(unix_seconds).unwrap_or(libc::time_t::MAX);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() { return unix_seconds.to_string() }
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

fn support_file(name: &str) -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join("Library/Application Support/workfree").join(name))
}

fn main_checkout(wts: &[Worktree]) -> Option<PathBuf> {
    let main = wts.iter().find(|wt| wt.is_main())?;
    Some(main.path.canonicalize().unwrap_or_else(|_| main.path.clone()))
}

fn remember(wts: &[Worktree]) {
    if let Some(repo) = main_checkout(wts) && let Some(file) = support_file("repositories") {
        let _ = remember_repository(&file, &repo);
    }
}

fn describe_close(name: &str, closed: &Closed) -> String {
    let mut saved: Vec<String> = closed.checkpoint.iter().map(|sha| format!("checkpoint {sha}")).collect();
    saved.extend(closed.nested_checkpoints.iter().map(|nested| format!("{} checkpoint {} -> {}", nested.path.display(), nested.sha, nested.branch)));
    let saved = if saved.is_empty() { String::new() } else { format!(" ({})", saved.join("; ")) };
    let offloaded = match &closed.offload {
        Some(Offload::Deleted { remote, is_pushed: true } | Offload::Kept { pushed_to: Some(remote), .. }) => format!(" · pushed to {}", remote.display()),
        Some(Offload::Deleted { remote, is_pushed: false }) => format!(" · already on {}", remote.display()),
        _ => String::new(),
    };
    let reclaimed = closed.storage.map(|storage| {
        let mut freed = format!(" · {} removed, {} of disk freed", format_bytes(storage.allocated), format_bytes(storage.private.saturating_add_signed(closed.objects_freed)));
        if closed.objects_freed < 0 && (closed.checkpoint.is_some() || !closed.nested_checkpoints.is_empty()) {
            freed.push_str(&format!(", {} kept in the repository by the checkpoint", format_bytes(closed.objects_freed.unsigned_abs())));
        }
        if storage.storage_saved() == 0 { freed } else { format!("{freed} ({} was shared with other checkouts by copy-on-write)", format_bytes(storage.storage_saved())) }
    }).unwrap_or_default();
    format!("{name}{saved}{offloaded}{reclaimed}")
}

fn record_close(repo: PathBuf, path: PathBuf, branch: Option<String>, closed: &Closed, is_forced: bool) -> Result<(), LedgerErr> {
    update_cache(|cache| { cache.remove(&path); });
    let (Some(storage), Some(ledger)) = (closed.storage, support_file("reclaimed.jsonl")) else { return Ok(()) };
    let closed_at = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs());
    ReclaimRecord { closed_at, repo, path, branch, freed: storage.private, allocated: storage.allocated, is_forced, objects_freed: closed.objects_freed }.append(&ledger)
}

fn saved_percent_suffix(saved: u64, allocated: u64) -> String {
    if allocated == 0 { return String::new() }
    let percent = (saved as u128 * 100 + allocated as u128 / 2) / allocated as u128;
    format!(" ({percent}%)")
}

#[derive(Clone, Copy, Default)]
struct StorageTotal {
    count: usize,
    unmeasured: usize,
    allocated: u64,
    private: u64,
    saved: u64,
}

impl StorageTotal {
    fn add(&mut self, storage: Option<&WorktreeStorage>) {
        self.count += 1;
        match storage {
            Some(storage) => {
                self.allocated = self.allocated.saturating_add(storage.allocated);
                self.private = self.private.saturating_add(storage.private);
                self.saved = self.saved.saturating_add(storage.storage_saved());
            }
            None => self.unmeasured += 1,
        }
    }

    fn summary_line(&self) -> String {
        let noun = if self.count == 1 { "worktree" } else { "worktrees" };
        let unmeasured = if self.unmeasured == 0 { String::new() } else { format!(" · {} not measured", self.unmeasured) };
        format!("{} {noun} · {} on disk · {} saved by copy-on-write{}{unmeasured}", self.count, format_bytes(self.private), format_bytes(self.saved), saved_percent_suffix(self.saved, self.allocated))
    }

    fn storage_cells(&self) -> [String; 2] {
        if self.unmeasured > 0 { return ["?", "?"].map(String::from) }
        [format_bytes(self.private), format!("{}{}", format_bytes(self.saved), saved_percent_suffix(self.saved, self.allocated))]
    }
}

fn print_table<const N: usize>(rows: &[[String; N]], left_aligned_count: usize) {
    let widths: [usize; N] = std::array::from_fn(|column| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or(0));
    for row in rows {
        let cells: Vec<String> = row.iter().zip(widths).enumerate().map(|(column, (cell, width))| if column < left_aligned_count { format!("{cell:<width$}") } else { format!("{cell:>width$}") }).collect();
        println!("{}", cells.join("  "));
    }
}

fn reclaimed_line(reclaimed: Option<Reclaimed>) -> String {
    match reclaimed {
        Some(reclaimed) if reclaimed.count > 0 => {
            let noun = if reclaimed.count == 1 { "worktree" } else { "worktrees" };
            format!("{} {noun} closed · {} reclaimed (tracked since {})", reclaimed.count, format_bytes(reclaimed.freed), format_date(reclaimed.since))
        }
        _ => "no worktrees closed yet".to_owned(),
    }
}

fn show_measuring_progress(walked: usize, walk_count: usize) {
    if !std::io::stderr().is_terminal() { return }
    if walked < walk_count {
        eprint!("\rwf: measuring worktrees {walked}/{walk_count}");
    } else {
        eprint!("\r\x1b[2K");
    }
}

fn status(is_all: bool, history_wait: Duration) -> Result<(), WorktreeErr> {
    let cwd = std::env::current_dir().map_err(|_| WorktreeErr::InvalidPath)?;
    let current = Worktree::list(Some(&cwd)).and_then(|wts| {
        remember(&wts);
        let repo = main_checkout(&wts).ok_or(WorktreeErr::NotGitRepo)?;
        Ok((repo, wts))
    });
    let ledger = support_file("reclaimed.jsonl");
    let reclaimed = ledger.as_deref().map(ReclaimRecord::reclaimed_by_repo).transpose().unwrap_or_else(|e| {
        eprintln!("wf: warning: {e}");
        None
    }).unwrap_or_default();
    let mut repos: Vec<(PathBuf, Vec<Worktree>)> = Vec::new();
    if is_all {
        let mut candidates: Vec<PathBuf> = reclaimed.keys().cloned().collect();
        candidates.extend(load_cache().into_keys());
        candidates.extend(support_file("repositories").map(|file| known_repositories(&file)).unwrap_or_default());
        let mut seen: HashSet<PathBuf> = HashSet::new();
        if let Ok((repo, wts)) = current {
            seen.extend(wts.iter().map(|wt| wt.path.clone()));
            repos.push((repo, wts));
        }
        for candidate in candidates {
            if seen.contains(&candidate) || !candidate.is_dir() { continue }
            let Ok(wts) = Worktree::list(Some(&candidate)) else { continue };
            seen.insert(candidate);
            seen.extend(wts.iter().map(|wt| wt.path.clone()));
            let Some(repo) = main_checkout(&wts) else { continue };
            if repos.iter().any(|(known, _)| *known == repo) { continue }
            repos.push((repo, wts));
        }
        repos.sort_by(|a, b| a.0.cmp(&b.0));
    } else {
        repos.push(current?);
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    let mut linked: Vec<Worktree> = Vec::new();
    let mut owners: Vec<usize> = Vec::new();
    for (index, (repo, wts)) in repos.into_iter().enumerate() {
        paths.push(repo);
        for wt in wts.into_iter().filter(|wt| !wt.is_main() && wt.path.exists()) {
            linked.push(wt);
            owners.push(index);
        }
    }
    let mut totals = vec![StorageTotal::default(); paths.len()];
    let mut total = StorageTotal::default();
    for (storage, &owner) in measure_all(&linked, history_wait, &show_measuring_progress).into_iter().zip(&owners) {
        if let Err(e) = &storage {
            eprintln!("wf: {}", match e.source() { Some(source) => format!("{e}: {source}"), None => e.to_string() });
        }
        totals[owner].add(storage.as_ref().ok());
        total.add(storage.as_ref().ok());
    }

    if is_all && !paths.is_empty() {
        let mut rows = vec![["REPOSITORY", "WORKTREES", "ON DISK", "SAVED", "RECLAIMED"].map(String::from)];
        for (repo, repo_total) in paths.iter().zip(&totals) {
            let [on_disk, saved] = repo_total.storage_cells();
            let freed = reclaimed.get(repo).map_or(0, |reclaimed| reclaimed.freed);
            rows.push([format_path(repo), repo_total.count.to_string(), on_disk, saved, format_bytes(freed)]);
        }
        print_table(&rows, 1);
        println!();
    }
    let counted_reclaimed: Vec<Reclaimed> = if is_all { reclaimed.values().copied().collect() } else { paths.iter().filter_map(|repo| reclaimed.get(repo)).copied().collect() };
    let total_reclaimed = counted_reclaimed.into_iter().reduce(|total, reclaimed| Reclaimed { count: total.count + reclaimed.count, freed: total.freed.saturating_add(reclaimed.freed), since: total.since.min(reclaimed.since) });
    println!("{}", total.summary_line());
    println!("{}", reclaimed_line(total_reclaimed));
    Ok(())
}

fn main() -> ExitCode {
    let mut code = ExitCode::SUCCESS;
    // scratch
    //

    //
    // command
    let cli = Cli::parse();
    // time measurement start
    let now = Instant::now();
    let history_wait = Duration::from_millis(cli.history_wait_ms);
    let auto_close_repos = if matches!(cli.command, Command::AutoClose { .. } | Command::RefreshCache { .. }) { Vec::new() } else { auto_close::repos_due_for_check() };

    match &cli.command {

        Command::Status { is_all } => {
            if let Err(e) = status(*is_all, history_wait) {
                eprintln!("wf: {e}");
                code = ExitCode::FAILURE;
            }
        }

        Command::List { path } => {
            match Worktree::list(path.as_deref().map(Path::new)) {
                Ok(wts) => {
                    remember(&wts);
                    let wts_storage_used = measure_all(&wts, history_wait, &show_measuring_progress);

                    let mut rows = vec![["   BRANCH", "PATH", "ON DISK", "SAVED"].map(String::from)];
                    let mut errors: Vec<String> = Vec::new();
                    let mut total = StorageTotal::default();
                    let cwd = std::env::current_dir().ok();
                    let current = cwd.as_deref().and_then(|dir| Worktree::containing(&wts, dir));
                    for (wt, storage) in wts.iter().zip(&wts_storage_used) {
                        if !wt.path.exists() { continue }
                        let is_current = current.is_some_and(|c| c.path == wt.path);
                        let mut branch = String::new();
                        branch.push(if wt.is_main() { '*' } else { ' ' });
                        branch.push(if is_current { 'C' } else { ' ' });
                        branch.push(' ');
                        branch.push_str(if wt.xcslot_number().is_some() { "xcslot" } else { wt.branch.as_deref().unwrap_or("(detached)") });
                        let path = format_path(&wt.path);
                        if !wt.is_main() {
                            total.add(storage.as_ref().ok());
                        }
                        let row = match storage {
                            Ok(storage) => {
                                if wt.is_main() {
                                    [branch, path, format_bytes(storage.allocated), "—".to_owned()]
                                } else {
                                    [branch, path, format_bytes(storage.private), format!("{}{}", format_bytes(storage.storage_saved()), saved_percent_suffix(storage.storage_saved(), storage.allocated))]
                                }
                            },
                            Err(e) => {
                                errors.push(match e.source() { Some(source) => format!("{e}: {source}"), None => e.to_string() });
                                [branch, path, "?".to_owned(), "?".to_owned()]
                            },
                        };
                        rows.push(row);
                    }

                    println!("{}\n", total.summary_line());
                    print_table(&rows, 2);
                    for error in &errors {
                        eprintln!("wf: {error}");
                    }
                },
                Err(e) => {
                    eprintln!("wf: {e}");
                    code = ExitCode::FAILURE;
                }
            }
        }

        Command::New { name, is_opening, from, is_keeping_changes } => {
            let created = std::env::current_dir()
                .map_err(|_| WorktreeErr::InvalidPath)
                .and_then(|cwd| {
                    if let Some(source) = Worktree::copy_source(&Worktree::list(Some(&cwd))?, &cwd) {
                        match source.write_default_wf_ignore() {
                            Ok(true) => eprintln!("wf: wrote .wf-ignore (edit or delete it)"),
                            Ok(false) => {}
                            Err(e) => eprintln!("wf: could not write .wf-ignore: {e}"),
                        }
                    }
                    Worktree::create(&cwd, name.as_deref(), from.as_deref(), *is_keeping_changes)
                });
            match created {
                Ok(Created { worktree: wt, is_cloned, discarded }) => {
                    auto_close::mark_active(&wt.path);
                    if !discarded.is_empty() {
                        eprintln!("wf: the new branch starts clean; removed copies of {} uncommitted change{s} or untracked file{s} (the source checkout keeps them; --keep-changes keeps the copies):", discarded.len(), s = if discarded.len() == 1 { "" } else { "s" });
                        for path in discarded.iter().take(10) {
                            eprintln!("wf:   {path}");
                        }
                        if discarded.len() > 10 {
                            eprintln!("wf:   and {} more", discarded.len() - 10);
                        }
                    }
                    if let Ok(wts) = Worktree::list(Some(&wt.path)) {
                        remember(&wts);
                    }
                    if !is_cloned {
                        eprintln!("wf: warning: this disk cannot make copy-on-write clones; the new worktree uses full disk space");
                    }
                    if *is_opening {
                        println!("{}", wt.path.display());
                    } else {
                        println!("{}", format_path(&wt.path));
                    }
                }
                Err(e) => {
                    eprintln!("wf: {e}");
                    code = ExitCode::FAILURE;
                }
            }
        }

        Command::Close { id, is_forced, is_offloading } => {
            let mut main_path = None;
            let mut progress = |message: &str| eprintln!("wf: {message}");
            let closed = std::env::current_dir()
                .map_err(|_| WorktreeErr::InvalidPath)
                .and_then(|cwd| {
                    let wts = Worktree::list(Some(&cwd))?;
                    let main = wts.iter().find(|wt| wt.is_main()).ok_or(WorktreeErr::NotGitRepo)?;
                    main_path = Some(main.path.clone());
                    let target = match id {
                        Some(id) => Worktree::find(&wts, id).ok_or_else(|| WorktreeErr::NoWorktreeMatch(id.clone()))?,
                        None => Worktree::containing(&wts, &cwd).ok_or(WorktreeErr::NotGitRepo)?,
                    };
                    let name = target.name();
                    let return_dir = Worktree::containing(&wts, &cwd).is_some_and(|wt| wt.path == target.path).then(|| main.path.clone());
                    let repo = main_checkout(&wts).ok_or(WorktreeErr::NotGitRepo)?;
                    let closed = target.close(&wts, *is_forced, is_offloading.then_some(&mut progress as &mut dyn FnMut(&str)))?;
                    Ok((name, closed, return_dir, repo, target.path.clone(), target.branch.clone()))
                });
            match closed {
                Ok((name, closed, return_dir, repo, path, branch)) => {
                    eprintln!("wf: closed {}", describe_close(&name, &closed));
                    if let Some(Offload::Kept { reason, .. }) = &closed.offload {
                        eprintln!("wf: kept branch {name}: {reason}");
                    }
                    if let Err(e) = record_close(repo, path, branch, &closed, *is_forced) {
                        eprintln!("wf: warning: {e}");
                    }
                    if let Some(dir) = return_dir {
                        println!("{}", dir.display());
                    }
                }
                Err(e) => {
                    eprintln!("wf: {e}");
                    if e.is_force_hint() && main_path.as_deref().is_some_and(is_force_warning_on) {
                        eprintln!("wf: --force skips the checkpoint: uncommitted work is deleted.");
                    }
                    code = ExitCode::FAILURE;
                }
            }
        }

        Command::Open { id } => {
            let found = std::env::current_dir()
                .map_err(|_| WorktreeErr::InvalidPath)
                .and_then(|cwd| Worktree::list(Some(&cwd)))
                .and_then(|wts| Worktree::find(&wts, id)
                    .map(|wt| wt.path.clone())
                    .ok_or_else(|| WorktreeErr::NoWorktreeMatch(id.clone())));
            match found {
                Ok(path) => {
                    auto_close::mark_active(&path);
                    if path.is_dir() {
                        println!("{}", path.display());
                    } else {
                        eprintln!("wf: {}", WorktreeErr::NoWorktreeMatch(id.clone()));
                        code = ExitCode::FAILURE;
                    }
                }
                Err(e) => {
                    eprintln!("wf: {e}");
                    code = ExitCode::FAILURE;
                }
            }
        }

        Command::Init { shell, is_installing } => {
            let result = shell.map_or_else(Shell::from_env, Ok).and_then(|shell| {
                if !*is_installing {
                    print!("{}", shell.hook());
                    return Ok(())
                }
                let file = shell.startup_file()?;
                if shell.install(&file)? {
                    eprintln!("wf: added the shell hook to {}. Open a new terminal to use it.", format_path(&file));
                } else {
                    eprintln!("wf: the shell hook is already in {}", format_path(&file));
                }
                Ok::<(), ShellHookErr>(())
            });
            if let Err(e) = result {
                eprintln!("wf: {e}");
                code = ExitCode::FAILURE;
            }
        }

        Command::AutoClose { repos } => auto_close::run_helper(repos),

        Command::RefreshCache { paths } => refresh_cache(paths),
    }

    if !auto_close_repos.is_empty() {
        auto_close::start_helper(&auto_close_repos);
    }

    // time measurement end
    let elapsed_seconds: f64 = (now.elapsed().as_nanos() as f64) / 1_000_000_000.0;

    // ram measurement
    let ram_in_mb = (peak_rss_kb() as f32) / 1_000.0;

    if cli.debug {
        // debug output
        println!("\n--------------------------------------");
        println!("this command took {} seconds", elapsed_seconds);
        println!("this command used {} MB of memory", ram_in_mb);
    }

    code
}
