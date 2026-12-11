mod commands;

use commands::*;
use std::process::ExitCode;
use objc2_core_services::FSEventsGetCurrentEventId;
use std::{collections::HashMap, error::Error, path::{Path, PathBuf}, time::{Instant, SystemTime}};
use clap::Parser;
use workfree_rust::{ Worktree, WorktreeErr, WorktreeStorage, WorktreeStorageCacheEntry, is_force_warning_on, is_valid, load_cache, save, volume_uuid };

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
        path.starts_with(&home_dir) 
    {
        let tilde_home_path = path.trim_prefix(home_dir);
        let joined_path = Path::new("~/").join(tilde_home_path);
        format!("{}", joined_path.display())
    } else {
        format!("{}", path.display())
    }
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

    match &cli.command {

        Command::Status => {
            println!("just like git status!")
        }

        Command::List { path } => {
            match Worktree::list(path.as_deref().map(Path::new)) {
                Ok(wts) => {
                    let cached_storage: HashMap<PathBuf, WorktreeStorageCacheEntry> = load_cache();
                    let wts_storage_used: Vec<(Result<WorktreeStorage, WorktreeErr>, Option<WorktreeStorageCacheEntry>)> = std::thread::scope(|s| {
                        let cache = &cached_storage;
                        let handles: Vec<_> = wts.iter().map(|w| s.spawn(move || {
                            let p = &w.path;
                            if let Some(cached) = cache.get(p) && is_valid(p, cached) {
                                (Ok(cached.storage), None)
                            } else {
                                let event_id = unsafe {
                                    FSEventsGetCurrentEventId()
                                };
                                let storage_result = w.storage_used();
                                let entry =  match (&storage_result, volume_uuid(p)) {
                                    (Ok(storage), Some(uuid)) => Some(WorktreeStorageCacheEntry{
                                        since_event_id: event_id,
                                        cached_at: SystemTime::now(),
                                        storage: *storage,
                                        db_uuid: uuid
                                    }),
                                    _ => None
                                };
                                (storage_result, entry)
                            }
                        })).collect();
                        handles.into_iter().map(|h| h.join().unwrap()).collect()
                    });

                    let mut row_items: Vec<[String; 5]> = Vec::new();
                    let mut errors: Vec<String> = Vec::new();
                    let (mut total_allocated, mut total_saved) = (0u64, 0u64);
                    let cwd = std::env::current_dir().ok();
                    let current = cwd.as_deref().and_then(|dir| Worktree::containing(&wts, dir));
                    for (wt, (storage, _)) in wts.iter().zip(&wts_storage_used) {
                        if !wt.path.exists() { continue }
                        let is_current = current.is_some_and(|c| c.path == wt.path);
                        let mut branch = String::new();
                        branch.push(if wt.is_main() { '*' } else { ' ' });
                        branch.push(if is_current { 'C' } else { ' ' });
                        branch.push(' ');
                        branch.push_str(wt.branch.as_deref().unwrap_or("(detached)"));
                        let path = format_path(&wt.path);
                        let row = match storage {
                            Ok(storage) => {
                                total_allocated += storage.allocated;
                                let saved = if wt.is_main() { "—".to_owned() } else {
                                    let saved = storage.storage_saved();
                                    total_saved += saved;
                                    let percent = (saved as u128 * 100 + storage.allocated as u128 / 2) / (storage.allocated as u128).max(1);
                                    format!("{} ({percent}%)", format_bytes(saved))
                                };
                                [branch, path, format_bytes(storage.allocated), format_bytes(storage.private), saved]
                            },
                            Err(e) => {
                                errors.push(match e.source() { Some(source) => format!("{e}: {source}"), None => e.to_string() });
                                [branch, path, "?".to_owned(), "?".to_owned(), "?".to_owned()]
                            },
                        };
                        row_items.push(row);
                    }

                    let header = ["   BRANCH", "PATH", "ALLOCATED", "PRIVATE", "SAVED"].map(String::from);
                    let width = |column: usize| row_items.iter().chain([&header]).map(|row| row[column].chars().count()).max().unwrap_or(0);
                    let (w0, w1, w2, w3, w4) = (width(0), width(1), width(2), width(3), width(4));
                    let noun = if row_items.len() == 1 { "worktree" } else { "worktrees" };
                    println!("{} {noun} · {} allocated · {} saved by copy-on-write\n", row_items.len(), format_bytes(total_allocated), format_bytes(total_saved));
                    for row in std::iter::once(&header).chain(&row_items) {
                        println!("{:<w0$}  {:<w1$}  {:>w2$}  {:>w3$}  {:>w4$}", row[0], row[1], row[2], row[3], row[4]);
                    }
                    for error in &errors {
                        eprintln!("wf: {error}");
                    }
                    let mut cache = cached_storage;
                    for (wt, (_, entry)) in wts.iter().zip(wts_storage_used) {
                        if let Some(entry) = entry {
                            cache.insert(wt.path.clone(), entry);
                        }
                    }
                    save(&cache);
                },
                Err(e) => {
                    eprintln!("wf: {e}");
                    code = ExitCode::FAILURE;
                }
            }
        }

        Command::New { name, is_opening } => {
            let created = std::env::current_dir()
                .map_err(|_| WorktreeErr::InvalidPath)
                .and_then(|cwd| Worktree::create(&cwd, name.as_deref()));
            match created {
                Ok((wt, is_cloned)) => {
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

        Command::Close { id, is_forced } => {
            let mut main_path = None;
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
                    let closed = target.close(&wts, *is_forced)?;
                    Ok((name, closed, return_dir))
                });
            match closed {
                Ok((name, closed, return_dir)) => {
                    let mut saved: Vec<String> = closed.checkpoint.iter().map(|sha| format!("checkpoint {sha}")).collect();
                    saved.extend(closed.nested_checkpoints.iter().map(|nested| format!("{} checkpoint {} -> {}", nested.path.display(), nested.sha, nested.branch)));
                    if saved.is_empty() {
                        eprintln!("wf: closed {name}");
                    } else {
                        eprintln!("wf: closed {name} ({})", saved.join("; "));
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
                Ok(path) => println!("{}", path.display()),
                Err(e) => {
                    eprintln!("wf: {e}");
                    code = ExitCode::FAILURE;
                }
            }
        }

        Command::Init => {
            print!("{}", include_str!("init.zsh"));
        }

        Command::Watch { command } => {
            match command {
                WatchSubcommand::On => {

                }
                WatchSubcommand::Off => {

                }
                WatchSubcommand::Status => {

                }
            }

        }

        Command::Config { command } => {
            match command {
                ConfigSubcommand::Set { key: _, value: _ } => {

                }
                ConfigSubcommand::Get { key: _ } => {

                }
                ConfigSubcommand::Open => {

                }
            }

        }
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
