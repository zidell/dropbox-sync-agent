#![cfg_attr(
    all(windows, feature = "windows-service"),
    windows_subsystem = "windows"
)]

mod config;
mod daemon;
mod dropbox;
mod engine;
mod model;
mod scanner;
mod store;

use anyhow::{Context, Result, bail};
use config::{Config, default_config_dir};
use dropbox::authorize_pkce;
use engine::{Engine, hide_child_window};
use fs2::FileExt;
use scanner::scan;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use store::Store;

struct Arguments {
    command: String,
    config: PathBuf,
    state: PathBuf,
    quiet: bool,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("cloud-storage-sync: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("authorize") {
        return authorize_command();
    }
    let arguments = parse_arguments()?;
    let config = Config::load(&arguments.config)?;
    match arguments.command.as_str() {
        "doctor" => doctor(&config),
        "scan" => scan_command(&config),
        "run" | "daemon" => {
            let lock_path = arguments.state.with_extension("lock");
            if let Some(parent) = lock_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let lock = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)?;
            if lock.try_lock_exclusive().is_err() {
                if !arguments.quiet {
                    println!("{{\"skipped\":true}}");
                }
                return Ok(());
            }
            let store = Store::open(&arguments.state)?;
            let engine = Engine::new(config, store)?;
            if arguments.command == "run" {
                let mut engine = engine;
                let result = engine.full_cycle()?;
                if !arguments.quiet {
                    println!("{}", serde_json::to_string(&result)?);
                }
                return Ok(());
            }
            let stop = Arc::new(AtomicBool::new(false));
            let stop_signal = Arc::clone(&stop);
            ctrlc::set_handler(move || stop_signal.store(true, Ordering::Release))?;
            daemon::run(engine, stop)
        }
        _ => bail!("usage: cloud-storage-sync <authorize|daemon|run|scan|doctor> [options]"),
    }
}

fn authorize_command() -> Result<()> {
    let mut values = std::env::args().skip(2);
    let mut app_key = None;
    let mut token_path = None;
    while let Some(value) = values.next() {
        match value.as_str() {
            "--app-key" => app_key = Some(values.next().context("--app-key requires a value")?),
            "--token" => {
                token_path = Some(PathBuf::from(
                    values.next().context("--token requires a path")?,
                ))
            }
            _ => bail!("unknown authorize argument {value:?}"),
        }
    }
    let app_key = app_key.context("authorize requires --app-key")?;
    let token_path = token_path.context("authorize requires --token")?;
    if !token_path.is_absolute() {
        bail!("--token must be an absolute path");
    }
    authorize_pkce(&app_key, &token_path)
}

fn parse_arguments() -> Result<Arguments> {
    let mut values = std::env::args().skip(1);
    let command = values.next().context("missing command")?;
    let directory = default_config_dir()?;
    let mut config = directory.join("config.json");
    let mut state = directory.join("dropbox-state.sqlite");
    let mut quiet = false;
    while let Some(value) = values.next() {
        match value.as_str() {
            "--config" => {
                config = PathBuf::from(values.next().context("--config requires a path")?)
            }
            "--state" => state = PathBuf::from(values.next().context("--state requires a path")?),
            "--quiet" => quiet = true,
            _ => bail!("unknown argument {value:?}"),
        }
    }
    Ok(Arguments {
        command,
        config,
        state,
        quiet,
    })
}

fn doctor(config: &Config) -> Result<()> {
    let metadata = fs::symlink_metadata(&config.root)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("root must be a real directory, not a symlink");
    }
    let mut command = Command::new(&config.rclone_path);
    command.arg("version");
    hide_child_window(&mut command);
    let status = command.status().context("run rclone version")?;
    if !status.success() {
        bail!("rclone version failed");
    }
    println!(
        "{}",
        serde_json::json!({
            "ok": true,
            "root": config.root,
            "rclone_found": true,
            "device_id": config.device_id,
        })
    );
    Ok(())
}

fn scan_command(config: &Config) -> Result<()> {
    let started = Instant::now();
    let entries = scan(config)?;
    let directories = entries
        .values()
        .filter(|entry| entry.is_directory())
        .count();
    println!(
        "{}",
        serde_json::json!({
            "files": entries.len() - directories,
            "directories": directories,
            "elapsed_ms": started.elapsed().as_millis(),
        })
    );
    Ok(())
}
