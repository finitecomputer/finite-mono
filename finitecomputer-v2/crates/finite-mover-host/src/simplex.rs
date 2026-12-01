//! The SimpleX carry (FIN-463): the old agent's SimpleX conversation with
//! its owner goes to the bound agent, so the owner's phone keeps talking
//! to it with no rescan. The old core (simplex-chat v7.0.2) and the new
//! (v7.0.3) share the database format, so its two databases are the whole
//! conversation (`finite-agentd/simplex_runtime.py`: `-d agent/simplex/identity`).
//!
//! `stream` stages, besides the tree's own paths:
//!
//! - `.finite-stage/simplex/chat.db`: `agent/simplex/identity_chat.db`;
//! - `.finite-stage/simplex/agent.db`: `agent/simplex/identity_agent.db`;
//! - `.finite-stage/simplex/owner.json`: `{"contact": <id>}`, the one
//!   contact Hermes approved.
//!
//! It does so only when every one of these holds; otherwise it stages
//! nothing of SimpleX, and the summary says why ([`Refused`]):
//!
//! - Hermes approved exactly one contact, by a single decimal id;
//! - both databases are there, plain files with one name on the tree's
//!   filesystem, and plain SQLite (their header, so not encrypted); the
//!   folder and the pairing files are on it too, as the walk requires;
//! - neither has a `-journal` or `-wal` beside it, so both are settled;
//! - together they are at most [`SIMPLEX_MAX_BYTES`].
//!
//! Nothing else of `agent/simplex/` goes: not its address, its files or
//! its relay settings.
//!
//! ## Writers: the hold, then the seal
//!
//! The agent's lease doesn't hold SimpleX's own writers. What excludes them
//! is Core's hold (FIN-463): the mover streams only once Core's
//! `runtime-stop-exact` has stopped the runtime, and from that stop Core
//! starts it again for nothing but the mover's own restart. So no SimpleX
//! core runs from before `stream` starts until the move is done. The reader
//! can't see Core: the stage id is its word for that hold, since the mover
//! names the stage only after that stop. Without one nothing is carried
//! (`no-stage-id`), whatever the tree looks like.
//!
//! The seal keeps the old core from the databases for good: a core opens
//! them by `agent/simplex`'s path, and SQLite opens a database's `-wal` and
//! `-journal` by its path too. The checks after the rename then hold: the
//! folder renamed is the one checked and copied, both databases are
//! settled, and each is as it was copied. Otherwise the folder goes back
//! where it was, unsealed, and the stage fails as a changed tree.
//!
//! ## The seal: the reader's one write in an agent's tree
//!
//! If the old core ever ran again on its copy, the conversation would fork:
//! messages lost, and the old bot able to talk to the owner. So once the
//! carried entries are staged, still holding the stopped agent's lease,
//! `stream` seals SimpleX where every later start of the old agent sees
//! it ([`seal`]):
//!
//! - `agent/simplex` is renamed
//!   `agent/simplex.moved-<stage id>.owner-<contact>`, never over
//!   anything, never deleted, so it can be undone by hand. It goes there by
//!   way of `simplex.sealing-…`, where its last checks run, so a sealed name
//!   only ever holds a folder that passed; a seal cut short stays pending,
//!   and a later stage refuses it (`seal-unfinished`). Its name keeps
//!   the owner it was carried for, so a retry never takes another from a
//!   pairing made since. With its identity gone, `simplex_runtime.py`'s
//!   `supervise()` fails closed;
//! - managed SimpleX is turned off in `agent/hermes-home/config.yaml`
//!   (`gateway.platforms.simplex.enabled: false`), only if it was on: one
//!   token changed and every other byte as it was, written by a rename
//!   that keeps its owner and mode.
//!
//! Restarting the old agent brings back everything else, never SimpleX.
//! A stage after that carries from the sealed folder again and seals
//! nothing more; an `agent/simplex` made again after the seal stays behind
//! and never takes the sealed conversation's place, nor does a pairing
//! made since. Without a stage id there is nothing to name the seal by,
//! so an unsealed conversation is not carried at all. The summary records
//! the sealed folder.

use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;

use rustix::fs::{
    AtFlags, Dir, FileType, Gid, Mode, OFlags, RenameFlags, Stat, Uid, fchmod, fchown, fsync,
    openat, renameat, renameat_with, unlinkat,
};
use rustix::io::Errno;
use rustix::thread::{CapabilitySet, capabilities, set_capabilities};
use serde::Serialize;

use crate::config_copy::CONFIG_MAX_BYTES;
use crate::error::HostError;
use crate::pairing::{Approved, approved};
use crate::tree::{Tree, open_directory, open_regular, stat_entry};
use crate::walk::same_file;

pub const CHAT_ENTRY: &str = ".finite-stage/simplex/chat.db";
pub const AGENT_ENTRY: &str = ".finite-stage/simplex/agent.db";
pub const OWNER_ENTRY: &str = ".finite-stage/simplex/owner.json";
/// The most the two databases may hold together. A bot with one contact
/// holds a few megabytes; its files stay behind.
pub const SIMPLEX_MAX_BYTES: u64 = 256 * 1024 * 1024;

const AGENT: &str = "agent";
const FOLDER: &str = "simplex";
/// A sealed folder: `simplex.moved-<stage id>.owner-<contact>`, beside
/// where it was.
const SEALED_PREFIX: &str = "simplex.moved-";
/// A seal under way: renamed to this before its last checks, and to the
/// sealed name only once they pass. Never taken for a seal.
const PENDING_PREFIX: &str = "simplex.sealing-";
const OWNER_MARK: &str = ".owner-";
/// The Hermes config and env, and the temporary files they are rewritten through.
const HERMES_HOME: &str = "hermes-home";
const CONFIG: &str = "config.yaml";
const CONFIG_REWRITE: &str = ".config.yaml.finite-mover-seal";
const ENV: &str = ".env";
const ENV_REWRITE: &str = "..env.finite-mover-seal";
const ENV_MAX_BYTES: u64 = 1024 * 1024;
const TELEGRAM_ENV: &str = "TELEGRAM_BOT_TOKEN";
const MOVED_TELEGRAM_ENV: &str = "FINITE_MOVED_TELEGRAM_BOT_TOKEN";
/// Each database, and the stage entry it becomes.
const DATABASES: [(&str, &str); 2] = [
    ("identity_chat.db", CHAT_ENTRY),
    ("identity_agent.db", AGENT_ENTRY),
];
/// What SQLite leaves beside a database it hasn't settled.
const UNSETTLED: [&str; 2] = ["-journal", "-wal"];
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// Why the conversation stayed behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Refused {
    /// Neither database: the agent never used SimpleX.
    NoSimplex,
    /// One database without the other.
    DatabaseMissing,
    /// Hermes approved no contact.
    NoOwner,
    /// Hermes approved more than one: whose conversation is it?
    SeveralContacts,
    /// A pairing file isn't a plain file of ids, or a sealed folder's name
    /// doesn't name its owner.
    PairingUnreadable,
    /// A database is a link, has a second name, or isn't a regular file.
    DatabaseUnreadable,
    /// A database isn't plain SQLite (encrypted, or not a database).
    DatabaseNotPlainSqlite,
    /// A `-journal` or `-wal` beside a database.
    JournalPresent,
    /// Over [`SIMPLEX_MAX_BYTES`].
    TooLarge,
    /// No stage id: nothing says the runtime is held stopped for its move.
    NoStageId,
    /// More than one sealed folder and no `agent/simplex`: which is it?
    SeveralSealed,
    /// A seal was cut short before its last checks passed (the reader
    /// killed, or its folder not put back): what it renamed may not be the
    /// conversation that was checked, so it is left for a person.
    SealUnfinished,
}

/// The summary's record of the carry (`stream` only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Carry {
    pub carried: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<Refused>,
    /// The folder the old SimpleX is sealed in, `agent/simplex.moved-<id>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sealed: Option<String>,
}

impl Carry {
    pub fn carried(sealed: String) -> Self {
        Self {
            carried: true,
            why: None,
            sealed: Some(sealed),
        }
    }

    pub fn refused(why: Refused) -> Self {
        Self {
            carried: false,
            why: Some(why),
            sealed: None,
        }
    }
}

/// Where the conversation is, and the seal to make once it is staged.
pub struct Seal {
    agent: OwnedFd,
    /// The conversation's folder, open: the one checked and copied.
    folder: OwnedFd,
    /// Its name in `agent/`: `simplex`, or its sealed name already.
    name: String,
    /// The sealed folder's name in `agent/`.
    sealed: String,
    /// Each carried database's name in the folder, and its `fstat` once
    /// copied ([`Seal::copied`]).
    databases: Vec<(&'static str, Stat)>,
}

impl Seal {
    /// Record a database as copied, for the seal's last check.
    pub fn copied(&mut self, database: &Database, stat: Stat) {
        self.databases.push((database.name, stat));
    }
}

/// One database to stage: open, at its start, with the `fstat` it was
/// checked by.
pub struct Database {
    /// Its path in the tree.
    pub source: String,
    /// Its name in the folder.
    pub name: &'static str,
    pub entry: &'static str,
    pub file: File,
    pub stat: Stat,
}

/// What the carry stages, and the seal to make after.
pub struct Carried {
    pub contact: i64,
    pub databases: Vec<Database>,
    pub seal: Seal,
}

impl Carried {
    /// `owner.json`.
    pub fn owner(&self) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "contact": self.contact }))
            .expect("an id serializes")
    }
}

/// Decide the carry for a stopped tree, to be sealed by `stage`.
pub fn decide(tree: &Tree, stage: Option<&str>) -> Result<Result<Carried, Refused>, HostError> {
    let Some(agent) = open_in(tree, tree.root(), AGENT)? else {
        return Ok(Err(Refused::NoSimplex));
    };
    // The conversation is in `agent/simplex`, or, after a stage, in the one
    // folder it was sealed in.
    // Once sealed, the sealed folder is the conversation: an `agent/simplex`
    // made again after it (by the old dashboard, say) stays behind and never
    // takes its place.
    if !folders_named(&agent, PENDING_PREFIX)?.is_empty() {
        return Ok(Err(Refused::SealUnfinished));
    }
    let mut sealed = folders_named(&agent, SEALED_PREFIX)?;
    let name = match (sealed.pop(), sealed.pop()) {
        (Some(_), Some(_)) => return Ok(Err(Refused::SeveralSealed)),
        (Some(one), None) => one,
        (None, _) if open_in(tree, &agent, FOLDER)?.is_some() => FOLDER.to_owned(),
        (None, _) => return Ok(Err(Refused::NoSimplex)),
    };
    let Some(folder) = open_in(tree, &agent, &name)? else {
        return Ok(Err(Refused::NoSimplex));
    };
    let path = format!("{AGENT}/{name}");
    let mut present = 0;
    for (name, _) in DATABASES {
        if present_in(&folder, name)? {
            present += 1;
        }
    }
    match present {
        0 => return Ok(Err(Refused::NoSimplex)),
        1 => return Ok(Err(Refused::DatabaseMissing)),
        _ => {}
    }
    // The stage id is the reader's word for Core's hold, a sealed retry's
    // too (the module's "Writers").
    if stage.is_none() {
        return Ok(Err(Refused::NoStageId));
    }
    // Once sealed, the owner is the one it was sealed with, never the live
    // pairing: a reset clears that, and a new pairing may approve another.
    let contact = if name != FOLDER {
        match sealed_owner(&name) {
            Some(contact) => contact,
            None => return Ok(Err(Refused::PairingUnreadable)),
        }
    } else {
        match approved(tree, "simplex")? {
            Approved::Unreadable => return Ok(Err(Refused::PairingUnreadable)),
            Approved::Ids(ids) => {
                let mut ids = ids.into_iter();
                match (ids.next(), ids.next()) {
                    (None, _) => return Ok(Err(Refused::NoOwner)),
                    (Some(id), None) => id,
                    _ => return Ok(Err(Refused::SeveralContacts)),
                }
            }
        }
    };
    let sealed = match stage {
        Some(stage) if name == FOLDER => format!("{SEALED_PREFIX}{stage}{OWNER_MARK}{contact}"),
        _ => name.clone(),
    };
    let mut databases = Vec::new();
    for (name, entry_name) in DATABASES {
        let source = format!("{path}/{name}");
        let file = match open_regular(&folder, &c_name(name)?) {
            Ok(Some(file)) => file,
            Ok(None) | Err(Errno::LOOP | Errno::NOENT) => {
                return Ok(Err(Refused::DatabaseUnreadable));
            }
            Err(error) => return Err(HostError::io(source.into(), error.into())),
        };
        if !tree
            .holds(&file)
            .map_err(|error| HostError::io(source.clone().into(), error.into()))?
        {
            return Ok(Err(Refused::DatabaseUnreadable));
        }
        let stat = rustix::fs::fstat(&file)
            .map_err(|error| HostError::io(source.clone().into(), error.into()))?;
        let mut header = [0u8; 16];
        let plain = file.read_exact_at(&mut header, 0).is_ok() && &header == SQLITE_HEADER;
        if !plain {
            return Ok(Err(Refused::DatabaseNotPlainSqlite));
        }
        databases.push(Database {
            source,
            name,
            entry: entry_name,
            file,
            stat,
        });
    }
    if !settled(&folder)? {
        return Ok(Err(Refused::JournalPresent));
    }
    let total: u64 = databases
        .iter()
        .map(|database| u64::try_from(database.stat.st_size).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add);
    if total > SIMPLEX_MAX_BYTES {
        return Ok(Err(Refused::TooLarge));
    }
    Ok(Ok(Carried {
        contact,
        databases,
        seal: Seal {
            agent,
            folder,
            name,
            sealed,
            databases: Vec::new(),
        },
    }))
}

/// Whether both databases in `folder` are settled: no `-journal` or
/// `-wal` beside them. A SimpleX writer that committed may leave the
/// database itself as it was, its rows in a WAL the stage doesn't hold.
fn settled(folder: &OwnedFd) -> Result<bool, HostError> {
    for (name, _) in DATABASES {
        for suffix in UNSETTLED {
            if present_in(folder, &format!("{name}{suffix}"))? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Seal the old SimpleX once its conversation is staged, and turn managed
/// SimpleX off. The folder is renamed to a pending name, checked a last
/// time there, and only then renamed to its sealed name: so a sealed name
/// only ever holds a folder that passed. One that fails goes back where it
/// was, unsealed, and the stage fails; one cut short (the reader killed,
/// or its folder not put back) keeps the pending name, which a later stage
/// refuses ([`Refused::SealUnfinished`]). A folder already sealed is checked
/// where it is. Returns the sealed folder's path.
pub fn seal(tree: &Tree, seal: Seal) -> Result<String, HostError> {
    let path = format!("{AGENT}/{}", seal.sealed);
    let failed = |error: Errno| HostError::io(path.clone().into(), error.into());
    let rename = |from: &str, to: &str| {
        with_writes(|| {
            renameat_with(&seal.agent, from, &seal.agent, to, RenameFlags::NOREPLACE)
                .and_then(|()| fsync(&seal.agent))
                .map_err(failed)
        })
    };
    let changed = |checked: Result<bool, HostError>| {
        checked
            .err()
            .unwrap_or_else(|| HostError::TreeChanged(path.clone().into()))
    };
    if seal.name == seal.sealed {
        match last_checks(tree, &seal, &seal.sealed) {
            Ok(true) => {}
            checked => return Err(changed(checked)),
        }
    } else {
        let pending = seal.sealed.replacen(SEALED_PREFIX, PENDING_PREFIX, 1);
        rename(&seal.name, &pending)?;
        match last_checks(tree, &seal, &pending) {
            Ok(true) => rename(&pending, &seal.sealed)?,
            checked => {
                rename(&pending, &seal.name)?;
                return Err(changed(checked));
            }
        }
    }
    with_writes(|| turn_off(tree))?;
    Ok(path)
}

/// The carry's last checks, on the folder now at `name` in `agent/`, once
/// renamed so no core can reach the databases (the module's "Writers"):
/// what holds now holds for good. That folder is the one checked and
/// copied; both databases are
/// settled; and each is as it was copied. Settled first, so a WAL
/// checkpointed into its database at any moment shows either there or in
/// the database, changed.
fn last_checks(tree: &Tree, seal: &Seal, name: &str) -> Result<bool, HostError> {
    let Some(sealed) = open_in(tree, &seal.agent, name)? else {
        return Ok(false);
    };
    if !same_folder(&sealed, &seal.folder) || !settled(&seal.folder)? {
        return Ok(false);
    }
    for (name, copied) in &seal.databases {
        match stat_entry(&seal.folder, &c_name(name)?) {
            Ok(now) if same_file(copied, &now) => {}
            Ok(_) | Err(Errno::NOENT) => return Ok(false),
            Err(error) => return Err(HostError::io(name.into(), error.into())),
        }
    }
    Ok(true)
}

/// Whether two open folders are the same one.
fn same_folder(a: &OwnedFd, b: &OwnedFd) -> bool {
    match (rustix::fs::fstat(a), rustix::fs::fstat(b)) {
        (Ok(a), Ok(b)) => (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino),
        _ => false,
    }
}

/// The owner a sealed folder was sealed with, from its name
/// (`simplex.moved-<stage id>.owner-<contact>`): a positive decimal id.
fn sealed_owner(name: &str) -> Option<i64> {
    let (stage, contact) = name.strip_prefix(SEALED_PREFIX)?.rsplit_once(OWNER_MARK)?;
    let id: i64 = contact.parse().ok()?;
    (!stage.is_empty() && id > 0 && id.to_string() == contact).then_some(id)
}

/// Turn managed SimpleX off in the Hermes config, if it is on, by one
/// token ([`turned_off_platform`]): written through a temporary beside it,
/// with the original's owner and mode, then renamed over it. A config that
/// can't be turned off that way is left exactly as it is; the folder renamed
/// aside already keeps the old core from starting.
fn turn_off(tree: &Tree) -> Result<(), HostError> {
    let _ = turn_off_platform(tree, "simplex")?;
    Ok(())
}

/// Turn Telegram off on the old agent once its bot token has been handed off
/// to finite.chat (FIN-484), so restarting the old agent cannot take the bot's
/// webhook back:
/// - `gateway.platforms.telegram.enabled: true` → `false` in `config.yaml`
///   (keeping the token itself for retries and backup);
/// - `TELEGRAM_BOT_TOKEN=...` → `FINITE_MOVED_TELEGRAM_BOT_TOKEN=...` in
///   `.env` (so Hermes never starts a legacy env-configured bot, while retries
///   and backup keep the value).
///
/// Returns whether either file was rewritten.
pub fn seal_telegram(tree: &Tree) -> Result<bool, HostError> {
    with_writes(|| {
        let config_changed = turn_off_platform(tree, "telegram")?;
        let env_changed = rewrite_hermes_file(
            tree,
            ENV,
            ENV_REWRITE,
            ENV_MAX_BYTES,
            disable_telegram_env,
        )?;
        Ok(config_changed || env_changed)
    })
}

fn turn_off_platform(tree: &Tree, platform: &str) -> Result<bool, HostError> {
    rewrite_hermes_file(tree, CONFIG, CONFIG_REWRITE, CONFIG_MAX_BYTES, |bytes| {
        turned_off_platform(bytes, platform)
    })
}

fn rewrite_hermes_file(
    tree: &Tree,
    name: &str,
    tmp_name: &str,
    max_bytes: u64,
    rewrite: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
) -> Result<bool, HostError> {
    let path = format!("{AGENT}/{HERMES_HOME}/{name}");
    let failed = |error: Errno| HostError::io(path.clone().into(), error.into());
    let Some(agent) = open_in(tree, tree.root(), AGENT)? else {
        return Ok(false);
    };
    let Some(home) = open_in(tree, &agent, HERMES_HOME)? else {
        return Ok(false);
    };
    let file = match open_regular(&home, &c_name(name)?) {
        Ok(Some(file)) if tree.holds(&file).map_err(failed)? => file,
        Ok(_) | Err(Errno::NOENT | Errno::LOOP) => return Ok(false),
        Err(error) => return Err(failed(error)),
    };
    let stat = rustix::fs::fstat(&file).map_err(failed)?;
    let mut original = Vec::new();
    (&file)
        .take(max_bytes + 1)
        .read_to_end(&mut original)
        .map_err(|error| HostError::io(path.clone().into(), error))?;
    if original.len() as u64 > max_bytes {
        return Ok(false);
    }
    let Some(rewritten) = rewrite(&original) else {
        return Ok(false);
    };
    let _ = unlinkat(&home, tmp_name, AtFlags::empty());
    let mut temporary = File::from(
        openat(
            &home,
            tmp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(failed)?,
    );
    let mut write = || -> Result<(), Errno> {
        temporary
            .write_all(&rewritten)
            .map_err(|error| Errno::from_io_error(&error).unwrap_or(Errno::IO))?;
        fchmod(&temporary, Mode::from_raw_mode(stat.st_mode & 0o777))?;
        fsync(&temporary)?;
        // Its owner last: once it isn't ours, its mode is no longer ours to set.
        fchown(
            &temporary,
            Some(Uid::from_raw(stat.st_uid)),
            Some(Gid::from_raw(stat.st_gid)),
        )?;
        renameat(&home, tmp_name, &home, name)?;
        fsync(&home)
    };
    if let Err(error) = write() {
        let _ = unlinkat(&home, tmp_name, AtFlags::empty());
        return Err(failed(error));
    }
    Ok(true)
}

/// `config.yaml` with `gateway.platforms.<platform>.enabled` off, every byte
/// but one token as it was, so Hermes' YAML reader (PyYAML) reads every other
/// value as before; or `None` if it isn't on, or can't be turned off that way.
///
/// The token is the plain `true` of `gateway.platforms.<platform>.enabled`,
/// on a block-mapping line of its own, the way Hermes writes its config;
/// it becomes `false`. The edit is kept only if the edited document parses
/// to the original with that one value changed, so a look-alike line
/// inside a string is never the one changed.
fn turned_off_platform(original: &[u8], platform: &str) -> Option<Vec<u8>> {
    let path: [&str; 3] = ["gateway", "platforms", platform];
    let text = std::str::from_utf8(original).ok()?;
    let mut parents: Vec<(usize, &str)> = Vec::new();
    let mut token = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let body = line.trim_end_matches(['\n', '\r']);
        let content = body.trim_start_matches(' ');
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        if content.starts_with('\t') {
            return None;
        }
        let indent = body.len() - content.len();
        while parents.last().is_some_and(|(at, _)| *at >= indent) {
            parents.pop();
        }
        let Some((key, rest)) = content.split_once(':') else {
            continue;
        };
        let plain_key = !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte));
        if !plain_key || !(rest.is_empty() || rest.starts_with(' ')) {
            continue;
        }
        let value = rest.split(" #").next().unwrap_or("").trim();
        if value.is_empty() {
            parents.push((indent, key));
            continue;
        }
        let under_platform = parents.iter().map(|(_, key)| *key).eq(path);
        if under_platform && key == "enabled" && value == "true" {
            if token.is_some() {
                return None;
            }
            let at = start + indent + key.len() + 1 + (rest.len() - rest.trim_start().len());
            token = Some(at..at + "true".len());
        }
    }
    let token = token?;
    let edited = format!("{}false{}", &text[..token.start], &text[token.end..]);
    let mut expected: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    let enabled = expected
        .get_mut("gateway")?
        .get_mut("platforms")?
        .get_mut(platform)?
        .get_mut("enabled")?;
    if *enabled != serde_yaml::Value::Bool(true) {
        return None;
    }
    *enabled = serde_yaml::Value::Bool(false);
    let parsed: serde_yaml::Value = serde_yaml::from_str(&edited).ok()?;
    (parsed == expected).then(|| edited.into_bytes())
}

/// `.env` with any active `TELEGRAM_BOT_TOKEN=` assignment renamed to
/// `FINITE_MOVED_TELEGRAM_BOT_TOKEN=`, leaving every other byte as it was;
/// or `None` if no active assignment is present.
fn disable_telegram_env(original: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(original).ok()?;
    let mut out = String::with_capacity(text.len() + 32);
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let lead = line.len() - trimmed.len();
        let after_export = trimmed
            .strip_prefix("export ")
            .map_or(trimmed, str::trim_start);
        let key_start = line.len() - after_export.len();
        if let Some((key, _)) = after_export.split_once('=')
            && key.trim() == TELEGRAM_ENV
        {
            let key_trimmed_start = key_start + (key.len() - key.trim_start().len());
            out.push_str(&line[..key_trimmed_start]);
            out.push_str(MOVED_TELEGRAM_ENV);
            out.push_str(&line[key_trimmed_start + TELEGRAM_ENV.len()..]);
            changed = true;
            continue;
        }
        let _ = lead;
        out.push_str(line);
    }
    changed.then(|| out.into_bytes())
}

/// The capabilities only the seal uses: held permitted, effective only
/// while it writes ([`seal`]). Every operation lowers them first
/// ([`lower_writes`]), so nothing else the reader does can write.
fn writes() -> CapabilitySet {
    CapabilitySet::DAC_OVERRIDE | CapabilitySet::CHOWN
}

/// Lower the seal's capabilities from the effective set.
pub fn lower_writes() -> Result<(), HostError> {
    let mut sets = capabilities(None).map_err(capability_error)?;
    if sets.effective.intersects(writes()) {
        sets.effective.remove(writes());
        set_capabilities(None, sets).map_err(capability_error)?;
    }
    Ok(())
}

/// Run `write` with the seal's capabilities raised, and lower them after.
fn with_writes<T>(write: impl FnOnce() -> Result<T, HostError>) -> Result<T, HostError> {
    raise_writes()?;
    let written = write();
    lower_writes()?;
    written
}

/// Raise them for the seal, where they are permitted (a test run as the
/// tree's owner needs none).
fn raise_writes() -> Result<(), HostError> {
    let mut sets = capabilities(None).map_err(capability_error)?;
    if sets.permitted.contains(writes()) && !sets.effective.contains(writes()) {
        sets.effective.insert(writes());
        set_capabilities(None, sets).map_err(capability_error)?;
    }
    Ok(())
}

fn capability_error(error: Errno) -> HostError {
    HostError::Write(format!("the seal's capabilities: {error}"))
}

/// The folder `name` in `parent`, if it is one (never through a link) on
/// the tree's filesystem.
fn open_in(
    tree: &Tree,
    parent: impl std::os::fd::AsFd,
    name: &str,
) -> Result<Option<OwnedFd>, HostError> {
    let failed = |error: Errno| HostError::io(name.into(), error.into());
    match open_directory(parent, &c_name(name)?) {
        Ok(folder) if tree.holds(&folder).map_err(failed)? => Ok(Some(folder)),
        Ok(_) | Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(error) => Err(failed(error)),
    }
}

/// The folders in `agent/` whose names start with `prefix`.
fn folders_named(agent: &OwnedFd, prefix: &str) -> Result<Vec<String>, HostError> {
    let failed = |error: Errno| HostError::io(AGENT.into(), error.into());
    let mut sealed = Vec::new();
    for entry in Dir::read_from(agent).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name.starts_with(prefix)
            && stat_entry(agent, entry.file_name())
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
        {
            sealed.push(name.to_owned());
        }
    }
    sealed.sort();
    Ok(sealed)
}

/// Whether anything at all (of any kind) is at `name` in the folder.
fn present_in(folder: &OwnedFd, name: &str) -> Result<bool, HostError> {
    match stat_entry(folder, &c_name(name)?) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(HostError::io(name.into(), error.into())),
    }
}

fn c_name(name: &str) -> Result<CString, HostError> {
    CString::new(name).map_err(|_| HostError::BadId)
}
