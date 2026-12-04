//! `finite-mover --config <file> <npub | roster | mailbox | sizes>`
//!
//! - `npub`: the mover key's npub, for the deployment's `migrations.mover`.
//! - `roster`: push the roster once (a timer runs it every 10 minutes).
//! - `mailbox`: read the mailbox and do what it says (every 10 seconds).
//!   One run at a time: a second, meanwhile, does nothing.
//! - `sizes`: measure every live agent through its host's reader, from
//!   metadata alone, into the cache the roster reads (once a day). Only
//!   with Core's database as the fleet.
//!
//! It prints one JSON line per result, never a secret or a person's data.

use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use finite_mover::brain_access;
use finite_mover::config::{Config, FleetConfig, npub};
use finite_mover::fleet::{FileFleet, Fleet};
use finite_mover::fleet_pg::PgFleet;
use finite_mover::migrations::MigrationsClient;
use finite_mover::mover::Mover;
use finite_mover::sizes::{SizesCache, measure};

const USAGE: &str = "finite-mover --config <file> <npub | roster | mailbox | sizes> | finite-mover brain-access <db> [<brain_id>...]";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("finite-mover: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let first = args.next().ok_or(USAGE)?;
    if first == "brain-access" {
        let db = PathBuf::from(args.next().ok_or(USAGE)?);
        let ids: Vec<String> = args.collect();
        let restricted = brain_access::read_db(&db, &ids).map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string(&restricted).expect("restricted brains serialize")
        );
        return Ok(());
    }
    if first != "--config" {
        return Err(USAGE.into());
    }
    let path = PathBuf::from(args.next().ok_or(USAGE)?);
    let operation = args.next().ok_or(USAGE)?;
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let config = Config::read(&path).map_err(|error| error.to_string())?;
    let key = config.key().map_err(|error| error.to_string())?;
    if operation == "npub" {
        println!("{}", npub(&key).ok_or("the mover's key is not a key")?);
        return Ok(());
    }
    if operation == "sizes" {
        return sizes(&config);
    }
    let platform = MigrationsClient::new(config.finite_chat.clone(), key)
        .map_err(|error| error.to_string())?;
    let fleet: Box<dyn Fleet> = match &config.fleet {
        FleetConfig::File(file) => Box::new(FileFleet::new(file)),
        FleetConfig::Postgres {
            conninfo,
            sizes_file,
        } => Box::new(PgFleet::new(conninfo, sizes_file)),
    };
    let core = config.core();
    let hosts = config.hosts();
    let brains = config.brain_access();
    let mover = Mover::new(&platform, fleet.as_ref(), &core, &hosts, &config.locks)
        .with_brain_access(brains.as_ref());
    match operation.as_str() {
        "roster" => {
            let taken = mover.push_roster().map_err(|error| error.to_string())?;
            println!(
                "{}",
                serde_json::to_string(&taken).expect("an answer serializes")
            );
        }
        "mailbox" => {
            let Some(_held) = lock(&config, "mailbox.lock")? else {
                return Ok(());
            };
            let worked = mover.work_mailbox().map_err(|error| error.to_string())?;
            for one in worked {
                println!(
                    "{}",
                    serde_json::to_string(&one).expect("a result serializes")
                );
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

/// Measure the live agents into the sizes cache, one run at a time.
fn sizes(config: &Config) -> Result<(), String> {
    let FleetConfig::Postgres {
        conninfo,
        sizes_file,
    } = &config.fleet
    else {
        return Err("sizes reads Core's database: the fleet must be postgres".into());
    };
    let Some(_held) = lock(config, "sizes.lock")? else {
        return Ok(());
    };
    let live = PgFleet::new(conninfo, sizes_file)
        .live()
        .map_err(|error| error.to_string())?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64);
    let last = SizesCache::read(sizes_file);
    let (fresh, failed) = measure(&live, &config.hosts(), &last, now_ms);
    fresh
        .write(sizes_file)
        .map_err(|error| format!("{}: {error}", sizes_file.display()))?;
    for (old, why) in &failed {
        println!("{}", serde_json::json!({ "old": old, "unmeasured": why }));
    }
    println!(
        "{}",
        serde_json::json!({ "measured": live.len() - failed.len(), "failed": failed.len() })
    );
    Ok(())
}

/// A run lock in the locks folder, or `None` while another run holds it.
/// A lock that can't be had at all is an error, never a quiet run.
fn lock(config: &Config, name: &str) -> Result<Option<File>, String> {
    let path = config.locks.join(name);
    let unusable = |error: std::io::Error| format!("{}: {error}", path.display());
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(unusable)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(unusable(error)),
    }
}
