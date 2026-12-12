#![forbid(unsafe_code)]
#![deny(clippy::all)]
#![deny(unreachable_pub)]
#![deny(clippy::correctness)]
#![deny(clippy::suspicious)]
#![deny(clippy::style)]
#![deny(clippy::complexity)]
#![deny(clippy::perf)]
#![deny(clippy::pedantic)]
#![deny(clippy::std_instead_of_core)]
#![allow(clippy::unreadable_literal)]

use std::fs::{File, TryLockError};
use std::path::PathBuf;

use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Singularity Ingest — uploads Deadlock match salts from Steam's HTTP cache.
#[derive(Parser)]
#[command(version)]
#[allow(clippy::struct_excessive_bools)] // independent command-line switches
struct Args {
    /// Keep Steam Game Coordinator recovery disabled (compatibility flag).
    #[arg(long)]
    no_gc: bool,

    /// Ingest once and exit (no file watching)
    #[arg(long)]
    once: bool,

    /// Add -condebug to Deadlock's Steam launch options and exit. Close Steam
    /// first: Steam rewrites its config when it exits.
    #[arg(long)]
    enable_console_log: bool,

    /// Exit 0 if Deadlock's launch options include -condebug, 3 if not.
    #[arg(long)]
    check_console_log: bool,

    /// Game command to wrap (launch wrapper mode).
    /// When provided, the watcher runs in the background while the game
    /// runs as a child process, and exits when the game exits.
    /// Usage: singularity-ingest -- %command%
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

mod error;
mod game;
mod heartbeat;
mod ingestion_cache;
mod launch_options;
mod live;
mod scan_cache;
mod steam_user;
mod utils;

/// Returns the directory for log files.
/// - Linux: `~/.local/share/deadlock-api-ingest/logs/`
/// - macOS: `~/Library/Application Support/deadlock-api-ingest/logs/`
/// - Windows: `C:\Users\<User>\AppData\Roaming\deadlock-api-ingest\logs\`
fn get_log_dir() -> Option<PathBuf> {
    let log_dir = dirs::data_dir()?.join("deadlock-api-ingest").join("logs");
    std::fs::create_dir_all(&log_dir).ok()?;
    Some(log_dir)
}

fn init_tracing() {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or(EnvFilter::new("debug,reqwest=warn,rustls=warn"));
    let stdout_layer = tracing_subscriber::fmt::layer();

    let file_layer = get_log_dir().and_then(|log_dir| {
        tracing_appender::rolling::RollingFileAppender::builder()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("deadlock-api-ingest")
            .filename_suffix("log")
            .max_log_files(7)
            .build(&log_dir)
            .ok()
            .map(|appender| {
                tracing_subscriber::fmt::layer()
                    .with_writer(appender)
                    .with_ansi(false)
            })
    });

    tracing_subscriber::registry()
        .with(stdout_layer)
        .with(file_layer)
        .with(env_filter)
        .init();
}

/// Takes an exclusive lock so only one long-running watcher exists per user. Without it,
/// every `Start-ScheduledTask` (or a manual launch next to the autostart) adds another
/// copy. Exits if another instance holds it;
/// returns `None` (and runs unlocked) if the lock file itself can't be set up.
fn acquire_instance_lock() -> Option<File> {
    let dir = dirs::data_dir()?.join("deadlock-api-ingest");
    let lock = std::fs::create_dir_all(&dir)
        .and_then(|()| File::create(dir.join("instance.lock")))
        .inspect_err(|e| warn!("Cannot create instance lock, running without it: {e}"))
        .ok()?;
    match lock.try_lock() {
        Ok(()) => Some(lock),
        Err(TryLockError::WouldBlock) => {
            info!("Another deadlock-api-ingest instance is already running, exiting.");
            std::process::exit(0);
        }
        Err(TryLockError::Error(e)) => {
            warn!("Cannot acquire instance lock, running without it: {e}");
            None
        }
    }
}

fn run_launch_wrapper<F: FnOnce() + Send + 'static>(background_work: F, command: &[String]) -> i32 {
    std::thread::spawn(background_work);
    info!("Launching game: {}", command.join(" "));
    match std::process::Command::new(&command[0])
        .args(&command[1..])
        .status()
    {
        Ok(s) => {
            info!("Game exited with status: {s}");
            s.code().unwrap_or(0)
        }
        Err(e) => {
            error!("Failed to launch game command '{}': {e}", command[0]);
            1
        }
    }
}

/// Handles --check-console-log and --enable-console-log, which exit when done.
fn run_console_log_command(args: &Args) {
    if args.check_console_log {
        match live::console_log_enabled() {
            Ok(true) => {
                info!("Deadlock launches with the console log enabled");
                std::process::exit(0);
            }
            Ok(false) => {
                info!("Deadlock's launch options do not enable the console log");
                std::process::exit(3);
            }
            Err(error) => {
                error!("Could not read Deadlock's launch options: {error}");
                std::process::exit(1);
            }
        }
    }

    if args.enable_console_log {
        match live::enable_console_log() {
            Ok(message) => {
                info!("{message}");
                std::process::exit(0);
            }
            Err(error) => {
                error!("Could not enable the Deadlock console log: {error}");
                std::process::exit(1);
            }
        }
    }
}

fn main() {
    init_tracing();

    let args = Args::parse();

    run_console_log_command(&args);

    if let Err(error) = utils::ingest_url() {
        error!("{error}");
        std::process::exit(2);
    }

    if let Some(log_dir) = get_log_dir() {
        info!("Log files are being written to: {}", log_dir.display());
    }

    // Cache reading is the only behavior in the Singularity baseline. Keep the
    // compatibility flag parsed so existing Windows tasks remain valid.
    if args.no_gc {
        info!("Cache-only mode explicitly requested");
    } else {
        info!("Cache-only mode active; Game Coordinator recovery is disabled");
    }

    // Only the long-running watcher is single-instance: `--once` is a short manual run, and
    // the launch wrapper must always start the game even if the autostart copy is running.
    let _instance_lock = (args.command.is_empty() && !args.once)
        .then(acquire_instance_lock)
        .flatten();

    let Ok(steam_dir) = steamlocate::SteamDir::locate() else {
        error!("Could not find Steam directory. Waiting 30s before exiting.");
        std::thread::sleep(core::time::Duration::from_secs(30));
        return;
    };
    let steam_path = steam_dir.path();
    let mut cache_dir = steam_path.join("appcache").join("httpcache");

    if !cache_dir.exists() {
        let home_dir = dirs::home_dir().unwrap_or_default();
        let appcache_search = std::ffi::OsStr::new("appcache");
        for entry in walkdir::WalkDir::new(&home_dir)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_dir())
        {
            if entry.file_name() == "httpcache"
                && entry
                    .path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|p| p == appcache_search)
            {
                cache_dir = entry.path().to_path_buf();
                break;
            }
        }
        if !cache_dir.exists() {
            error!(
                "Could not find Steam cache directory at {}. Waiting 30s before exiting.",
                cache_dir.display()
            );
            std::thread::sleep(core::time::Duration::from_secs(30));
            return;
        }
    }

    if let Some(dir) = game::install_dir() {
        info!("Deadlock install: {}", dir.display());
    } else {
        warn!("Deadlock install not found in any Steam library");
    }
    if !args.once {
        std::thread::spawn(live::watch);
        std::thread::spawn(heartbeat::watch);
    }

    if !args.command.is_empty() {
        let exit_code = run_launch_wrapper(
            move || {
                scan_cache::initial_cache_dir_ingest(&cache_dir);
                loop {
                    if let Err(e) = scan_cache::watch_cache_dir(&cache_dir) {
                        warn!("Error in cache watcher: {e:?}");
                    }
                    std::thread::sleep(core::time::Duration::from_secs(10));
                }
            },
            &args.command,
        );
        std::process::exit(exit_code);
    }

    scan_cache::initial_cache_dir_ingest(&cache_dir);

    if args.once {
        std::process::exit(0);
    }

    loop {
        if let Err(e) = scan_cache::watch_cache_dir(&cache_dir) {
            warn!("Error in cache watcher: {e:?}");
        }
        std::thread::sleep(core::time::Duration::from_secs(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn test_launch_wrapper_starts_command_promptly() {
        let marker =
            std::env::temp_dir().join(format!("deadlock-launch-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);

        let command = vec!["touch".to_string(), marker.to_str().unwrap().to_string()];

        let start = Instant::now();
        let exit_code = run_launch_wrapper(
            || std::thread::sleep(core::time::Duration::from_secs(30)),
            &command,
        );
        let elapsed = start.elapsed();

        assert_eq!(exit_code, 0, "wrapped command should exit successfully");
        assert!(
            marker.exists(),
            "wrapped command should have created marker file"
        );
        assert!(
            elapsed < core::time::Duration::from_secs(5),
            "Wrapped command took {:.1}s to complete (limit 5s). \
             The background work is blocking game launch.",
            elapsed.as_secs_f64()
        );

        let _ = std::fs::remove_file(&marker);
    }
}
