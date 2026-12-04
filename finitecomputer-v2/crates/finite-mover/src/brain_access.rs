//! Organization Brain folder-access metadata (FIN-902).
//!
//! On old Finite, an Organization Brain could restrict individual folders to
//! a subset of the Brain's members (`folders.access` + `folder_access` vs.
//! `brain_members` in `/var/lib/private/finitebrain/finite-brain.sqlite3`).
//! On finite.chat, everyone invited to a Brain reads all of it.
//!
//! Right on `lat-2` — without touching Runner hosts or `finite-mover-host` —
//! the mover inspects the staged zip's `workspace/finitebrain/<brain_id>`
//! entries, reads folder audience from the old Brain SQLite database (read-only),
//! resolves reader `user_id`s to emails via Core Postgres, and emits any
//! restricted folders in `manifest.json` (`restricted_folders`).
//!
//! A folder in an organization Brain is **restricted** when:
//! - `folders.access` is `admin_only` or `owner`, OR
//! - `folders.access` is `restricted` AND its `folder_access` reader set is a
//!   strict subset of `brain_members` (some Brain member cannot read it).
//!
//! Folders with `access = 'all_members'` — or `access = 'restricted'` where
//! every member of `brain_members` is in `folder_access` — are team-wide and
//! omitted. Personal Brains and internal `vault_ops` folders are omitted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::child::run_within;
use crate::zip_tail;

/// Bounds for manifest-carried Brain access metadata.
pub const BRAINS_MAX: usize = 64;
pub const FOLDERS_MAX: usize = 500;
pub const READERS_MAX: usize = 100;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// One organization Brain's restricted folders, carried in `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictedBrain {
    /// The old Brain id (`workspace/finitebrain/<brain>/`).
    pub brain: String,
    /// Total members of this organization Brain.
    pub members: u32,
    /// Folders whose reader set is narrower than the Brain's members.
    pub folders: Vec<RestrictedFolder>,
}

/// One restricted folder of an organization Brain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictedFolder {
    /// Folder path in the Brain working tree (e.g. `Field Notes`, `Ops/Private`).
    pub path: String,
    /// Its old access mode (`restricted`, `admin_only`, `owner`).
    pub access: String,
    /// People who could read this folder (emails from Core, or user ids if absent).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BrainAccessError {
    #[error("reading Brain database {}: {why}", .path.display())]
    Sqlite { path: PathBuf, why: String },
    #[error("brain-access helper failed: {0}")]
    Helper(String),
}

/// Source of organization Brain restricted-folder metadata.
pub trait BrainAccess {
    /// Restricted folders for the staged `brain_ids`, with raw `user_id`s in
    /// `readers` (resolved to emails by the mover via Core Postgres).
    fn restricted(&self, brain_ids: &[String]) -> Result<Vec<RestrictedBrain>, BrainAccessError>;
}

/// Default when no Brain database is configured (tests, hosts without Brain).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoBrainAccess;

impl BrainAccess for NoBrainAccess {
    fn restricted(&self, _brain_ids: &[String]) -> Result<Vec<RestrictedBrain>, BrainAccessError> {
        Ok(Vec::new())
    }
}

/// Direct read-only SQLite reader (tests and local runs).
#[derive(Clone, Debug)]
pub struct SqliteBrainAccess {
    pub db: PathBuf,
}

impl BrainAccess for SqliteBrainAccess {
    fn restricted(&self, brain_ids: &[String]) -> Result<Vec<RestrictedBrain>, BrainAccessError> {
        read_db(&self.db, brain_ids)
    }
}

/// Narrow root-wrapped helper on `lat-2` (`sudo -n finite-mover-brain-access <ids...>`).
#[derive(Clone, Debug)]
pub struct CommandBrainAccess {
    pub program: Vec<String>,
}

impl BrainAccess for CommandBrainAccess {
    fn restricted(&self, brain_ids: &[String]) -> Result<Vec<RestrictedBrain>, BrainAccessError> {
        if brain_ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some((exe, base_args)) = self.program.split_first() else {
            return Err(BrainAccessError::Helper(
                "empty brain_access program".into(),
            ));
        };
        let ids: Vec<&str> = brain_ids
            .iter()
            .filter(|id| valid_brain_id(id))
            .take(BRAINS_MAX)
            .map(String::as_str)
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut cmd = Command::new(exe);
        cmd.args(base_args).args(&ids);
        let (ended, stdout, stderr) = run_within(&mut cmd, COMMAND_TIMEOUT)
            .map_err(|e| BrainAccessError::Helper(e.to_string()))?;
        if !ended.status.success() {
            let msg = String::from_utf8_lossy(&stderr).trim().to_string();
            return Err(BrainAccessError::Helper(format!(
                "exited {}: {msg}",
                ended.status
            )));
        }
        serde_json::from_slice(&stdout).map_err(|e| {
            BrainAccessError::Helper(format!("malformed JSON from brain-access helper: {e}"))
        })
    }
}

/// Whether `id` is a safe Brain folder id (no slashes, whitespace, or control chars).
pub fn valid_brain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Extract distinct Brain ids present under `workspace/finitebrain/` in a
/// stage's central directory (`workspace/finitebrain/<id>.json` or
/// `workspace/finitebrain/<id>/...`).
pub fn brain_ids_in_entries(entries: &[zip_tail::Entry]) -> Vec<String> {
    let mut ids = BTreeSet::new();
    for entry in entries {
        let Some(rest) = entry.name.strip_prefix("workspace/finitebrain/") else {
            continue;
        };
        let candidate = match rest.split_once('/') {
            Some((folder, _)) => folder,
            None => match rest.strip_suffix(".json") {
                Some(stem) => stem,
                None => continue,
            },
        };
        if valid_brain_id(candidate) {
            ids.insert(candidate.to_string());
            if ids.len() >= BRAINS_MAX {
                break;
            }
        }
    }
    ids.into_iter().collect()
}

/// Folder paths actually present in the stage under
/// `workspace/finitebrain/<brain_id>/<folder>/...`, keyed by Brain id.
/// Includes every ancestor directory prefix so nested restricted folders and
/// their parents both match.
pub fn brain_folders_in_entries(entries: &[zip_tail::Entry]) -> BTreeMap<String, BTreeSet<String>> {
    let mut folders: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in entries {
        let Some(rest) = entry.name.strip_prefix("workspace/finitebrain/") else {
            continue;
        };
        let Some((brain, inside)) = rest.split_once('/') else {
            continue;
        };
        if !valid_brain_id(brain) {
            continue;
        }
        let dirs = folders.entry(brain.to_string()).or_default();
        for (i, _) in inside.match_indices('/') {
            let dir = inside[..i].trim_matches('/');
            if !dir.is_empty() {
                dirs.insert(dir.to_string());
            }
        }
    }
    folders
}

/// Keep only restricted folders that the stage actually holds, dropping any
/// Brain left with no restricted folders present in the stage (so hidden
/// `admin_only`/`owner` folder names and reader lists are never leaked).
pub fn filter_staged_folders(
    restricted: &mut Vec<RestrictedBrain>,
    staged: &BTreeMap<String, BTreeSet<String>>,
) {
    restricted.retain_mut(|brain| {
        let Some(present) = staged.get(&brain.brain) else {
            return false;
        };
        brain
            .folders
            .retain(|folder| present.contains(folder.path.trim_matches('/')));
        !brain.folders.is_empty()
    });
}

/// Read restricted folders for `brain_ids` directly from `finite-brain.sqlite3`
/// in strict read-only mode.
pub fn read_db(db: &Path, brain_ids: &[String]) -> Result<Vec<RestrictedBrain>, BrainAccessError> {
    if brain_ids.is_empty() {
        return Ok(Vec::new());
    }
    let failed = |why: String| BrainAccessError::Sqlite {
        path: db.to_path_buf(),
        why,
    };
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| failed(e.to_string()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| failed(e.to_string()))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| failed(e.to_string()))?;

    let mut ids: Vec<&str> = brain_ids
        .iter()
        .filter(|id| valid_brain_id(id))
        .map(String::as_str)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.truncate(BRAINS_MAX);

    let mut stmt_kind = conn
        .prepare("SELECT kind FROM brains WHERE id = ?1")
        .map_err(|e| failed(e.to_string()))?;
    let mut stmt_members = conn
        .prepare("SELECT DISTINCT user_id FROM brain_members WHERE brain_id = ?1")
        .map_err(|e| failed(e.to_string()))?;
    let mut stmt_folders = conn
        .prepare(
            "SELECT id, path, access FROM folders \
             WHERE brain_id = ?1 AND role <> 'vault_ops' \
             ORDER BY path, id",
        )
        .map_err(|e| failed(e.to_string()))?;
    let mut stmt_access = conn
        .prepare("SELECT folder_id, user_id FROM folder_access WHERE brain_id = ?1")
        .map_err(|e| failed(e.to_string()))?;

    let mut out = Vec::new();
    for brain_id in ids {
        let kind: Option<String> = match stmt_kind.query_row([brain_id], |row| row.get(0)) {
            Ok(k) => Some(k),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(failed(e.to_string())),
        };
        if kind.as_deref() != Some("organization") {
            continue;
        }
        let members: BTreeSet<String> = stmt_members
            .query_map([brain_id], |row| row.get::<_, String>(0))
            .map_err(|e| failed(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| failed(e.to_string()))?;

        let mut access_by_folder: HashMap<String, BTreeSet<String>> = HashMap::new();
        let access_rows = stmt_access
            .query_map([brain_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| failed(e.to_string()))?;
        for row in access_rows {
            let (folder_id, user_id) = row.map_err(|e| failed(e.to_string()))?;
            access_by_folder
                .entry(folder_id)
                .or_default()
                .insert(user_id);
        }

        let folder_rows = stmt_folders
            .query_map([brain_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| failed(e.to_string()))?;

        let mut restricted = Vec::new();
        for row in folder_rows {
            let (folder_id, raw_path, access) = row.map_err(|e| failed(e.to_string()))?;
            let path = raw_path.trim_matches('/').to_string();
            if path.is_empty() {
                continue;
            }
            let empty = BTreeSet::new();
            let raw_readers = access_by_folder.get(&folder_id).unwrap_or(&empty);
            let is_restricted = match access.as_str() {
                "all_members" => false,
                "admin_only" | "owner" => true,
                "restricted" => {
                    // Compare folder_access against brain_members: a folder
                    // granted to every member is team-wide; a strict subset is
                    // restricted (FIN-902).
                    members.iter().any(|m| !raw_readers.contains(m))
                }
                _ => false,
            };
            if !is_restricted {
                continue;
            }
            let readers: Vec<String> = raw_readers
                .iter()
                .filter(|uid| members.is_empty() || members.contains(*uid))
                .take(READERS_MAX)
                .cloned()
                .collect();
            restricted.push(RestrictedFolder {
                path,
                access,
                readers,
            });
            if restricted.len() >= FOLDERS_MAX {
                break;
            }
        }
        restricted.sort_by(|a, b| a.path.cmp(&b.path));
        if !restricted.is_empty() {
            out.push(RestrictedBrain {
                brain: brain_id.to_string(),
                members: u32::try_from(members.len()).unwrap_or(u32::MAX),
                folders: restricted,
            });
        }
    }
    Ok(out)
}

/// Collect all unique reader `user_id`s across `brains`, for bulk email lookup.
pub fn reader_ids(brains: &[RestrictedBrain]) -> Vec<String> {
    let ids: BTreeSet<String> = brains
        .iter()
        .flat_map(|b| b.folders.iter().flat_map(|f| f.readers.iter().cloned()))
        .collect();
    ids.into_iter().collect()
}

/// Replace reader `user_id`s with emails where Core knows them, sorting and
/// deduplicating each folder's reader list.
pub fn resolve_readers(brains: &mut [RestrictedBrain], emails: &BTreeMap<String, String>) {
    for brain in brains {
        for folder in &mut brain.folders {
            let mut resolved: Vec<String> = folder
                .readers
                .iter()
                .map(|uid| emails.get(uid).cloned().unwrap_or_else(|| uid.clone()))
                .collect();
            resolved.sort();
            resolved.dedup();
            folder.readers = resolved;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE brains (id TEXT PRIMARY KEY, kind TEXT NOT NULL);
            CREATE TABLE brain_members (brain_id TEXT NOT NULL, user_id TEXT NOT NULL);
            CREATE TABLE folders (
                brain_id TEXT NOT NULL,
                id TEXT NOT NULL,
                path TEXT NOT NULL,
                role TEXT NOT NULL,
                access TEXT NOT NULL
            );
            CREATE TABLE folder_access (
                brain_id TEXT NOT NULL,
                folder_id TEXT NOT NULL,
                user_id TEXT NOT NULL
            );

            INSERT INTO brains VALUES ('brain_org', 'organization');
            INSERT INTO brains VALUES ('brain_personal', 'personal');

            -- 4 members in brain_org
            INSERT INTO brain_members VALUES ('brain_org', 'u1'), ('brain_org', 'u2'), ('brain_org', 'u3'), ('brain_org', 'u4');

            -- Folders in brain_org:
            -- 1. General: all_members -> team-wide
            INSERT INTO folders VALUES ('brain_org', 'f_gen', 'General', 'general', 'all_members');
            -- 2. Shared: access='restricted' but all 4 members have folder_access -> team-wide (TRF pattern)
            INSERT INTO folders VALUES ('brain_org', 'f_shared', 'Shared Notes', 'folder', 'restricted');
            INSERT INTO folder_access VALUES ('brain_org', 'f_shared', 'u1'), ('brain_org', 'f_shared', 'u2'), ('brain_org', 'f_shared', 'u3'), ('brain_org', 'f_shared', 'u4');
            -- 3. Field Notes: access='restricted' with only u1, u2 -> RESTRICTED
            INSERT INTO folders VALUES ('brain_org', 'f_field', 'Field Notes', 'folder', 'restricted');
            INSERT INTO folder_access VALUES ('brain_org', 'f_field', 'u1'), ('brain_org', 'f_field', 'u2');
            -- 4. Leadership: access='admin_only' with u1 -> RESTRICTED
            INSERT INTO folders VALUES ('brain_org', 'f_admin', '/Leadership/', 'folder', 'admin_only');
            INSERT INTO folder_access VALUES ('brain_org', 'f_admin', 'u1');
            -- 5. Internal ops: role='vault_ops' -> skipped
            INSERT INTO folders VALUES ('brain_org', 'f_ops', '_wiki', 'vault_ops', 'admin_only');

            -- Personal brain folder should be ignored
            INSERT INTO brain_members VALUES ('brain_personal', 'u1');
            INSERT INTO folders VALUES ('brain_personal', 'f_p', 'Private', 'folder', 'owner');
            "#,
        )
        .unwrap();
    }

    #[test]
    fn separates_team_wide_from_restricted_folders_and_resolves_emails() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("finite-brain.sqlite3");
        seed_db(&db);

        let mut got = read_db(
            &db,
            &[
                "brain_org".into(),
                "brain_personal".into(),
                "brain_missing".into(),
            ],
        )
        .unwrap();
        assert_eq!(got.len(), 1, "only the org brain with restricted folders");
        assert_eq!(got[0].brain, "brain_org");
        assert_eq!(got[0].members, 4);
        assert_eq!(
            got[0].folders,
            vec![
                RestrictedFolder {
                    path: "Field Notes".into(),
                    access: "restricted".into(),
                    readers: vec!["u1".into(), "u2".into()],
                },
                RestrictedFolder {
                    path: "Leadership".into(),
                    access: "admin_only".into(),
                    readers: vec!["u1".into()],
                },
            ]
        );
        assert_eq!(reader_ids(&got), vec!["u1".to_string(), "u2".to_string()]);
        let emails = BTreeMap::from([("u1".into(), "admin@org.test".into())]);
        resolve_readers(&mut got, &emails);
        assert_eq!(
            got[0].folders[0].readers,
            vec!["admin@org.test".to_string(), "u2".to_string()],
            "known user resolved to email, unknown kept as user_id"
        );
    }

    #[test]
    fn extracts_brain_ids_from_zip_entries() {
        let entry = |name: &str| zip_tail::Entry {
            name: name.into(),
            offset: 0,
            size: 0,
            crc: 0,
        };
        let entries = vec![
            entry("workspace/notes.md"),
            entry("workspace/finitebrain/brain_org.json"),
            entry("workspace/finitebrain/brain_org/Field Notes/a.md"),
            entry("workspace/finitebrain/brain_two/General/b.md"),
            entry("workspace/finitebrain/-bad/x.md"),
        ];
        assert_eq!(
            brain_ids_in_entries(&entries),
            vec!["brain_org".to_string(), "brain_two".to_string()]
        );
    }
}
