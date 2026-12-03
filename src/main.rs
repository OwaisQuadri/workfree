mod commands;

use commands::*;
use objc2_core_services::FSEventsGetCurrentEventId;
use std::{collections::HashMap, error::Error, path::{Path, PathBuf}, time::{Instant, SystemTime}};
use clap::Parser;
use workfree_rust::{ Worktree, WorktreeErr, WorktreeStorage, WorktreeStorageCacheEntry, is_valid, load_cache, save, volume_uuid };

fn peak_rss_kb() -> u64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    u.ru_maxrss as u64 / 1024 // B -> KB
}

fn main() {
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

                    for (i, wt) in wts.iter().enumerate() {
                        if !wt.path.exists() { continue }
                        let is_main: bool = wt.is_main();
                        let main_tag = if is_main { "(MAIN)" } else { "" };
                        let branch_display = wt.branch.as_deref().unwrap_or("(DETACHED)");

                        let Some(wt_storage_used) = wts_storage_used.get(i) else { continue };

                        let allocated_storage = match wt_storage_used {
                            (Ok(storage), _) => {
                                let saved_storage = storage.allocated - storage.private;
                                let percent_saved: f64 = saved_storage as f64 / storage.allocated as f64;
                                let saved_txt = if is_main { "".to_owned() } else { format!(", saved {} bytes ({})", saved_storage, percent_saved)};
                                format!("allocated {} bytes, private {} bytes{}", storage.allocated, storage.private, saved_txt)
                            },
                            (Err(e), _) => {
                                if let Some(source) = e.source() {
                                    format!("size unknown: {}", source)
                                } else {
                                    "size unknown".to_string()
                                }
                            },
                        };
                        println!(
                            "branch {} at `{}` {} - {}",
                            branch_display,
                            wt.path.display(),
                            main_tag,
                            allocated_storage
                        );
                    }
                    let mut cache = cached_storage;
                    for (wt, (_, entry)) in wts.iter().zip(wts_storage_used) {
                        if let Some(entry) = entry {
                            cache.insert(wt.path.clone(), entry);
                        }
                    }
                    save(&cache);
                },
                Err(e) => eprintln!("{e}")
            }
        }

        Command::New { open: _ } => {

        }

        Command::Close { force: _ } => {

        }

        Command::Open { id: _ } => {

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

    // debug output
    println!("\n--------------------------------------");
    println!("this command took {} seconds", elapsed_seconds);
    println!("this command used {} MB of memory", ram_in_mb);
}
