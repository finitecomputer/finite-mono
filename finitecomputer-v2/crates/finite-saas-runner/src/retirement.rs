//! Provider-independent Runtime Retirement recovery artifacts.
//!
//! The archive is deliberately a boring ZIP containing a versioned manifest
//! and an exact `data/` tree. Extraction never delegates path handling to the
//! ZIP library: every member is matched against the verified manifest first.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use time::OffsetDateTime;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const RECOVERY_ZIP_SCHEMA: &str = "finite.agent-runtime-recovery-zip.v1";
const MANIFEST_NAME: &str = "manifest.json";
const DATA_PREFIX: &str = "data/";

#[derive(Debug, thiserror::Error)]
pub enum RecoveryZipError {
    #[error("invalid recovery artifact: {0}")]
    Invalid(String),
    #[error("recovery artifact I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("recovery artifact JSON failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("recovery artifact ZIP failed: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("recovery artifact tree walk failed: {0}")]
    Walk(#[from] walkdir::Error),
}

pub type RecoveryZipResult<T> = Result<T, RecoveryZipError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryEntryKind {
    Directory,
    File,
    Symlink,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryManifestEntry {
    /// UTF-8, slash-separated path relative to `/data`.
    pub path: String,
    pub kind: RecoveryEntryKind,
    /// Unix permission bits only (setuid/setgid/sticky included).
    pub mode: u32,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryManifest {
    pub schema: String,
    pub request_id: String,
    pub project_id: String,
    pub agent_runtime_id: String,
    pub durable_state_id: String,
    pub runtime_artifact_id: String,
    pub runtime_image_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_principal: Option<String>,
    pub created_at: String,
    pub file_count: u64,
    pub total_file_bytes: u64,
    pub entries: Vec<RecoveryManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryArtifactContext {
    pub request_id: String,
    pub project_id: String,
    pub agent_runtime_id: String,
    pub durable_state_id: String,
    pub runtime_artifact_id: String,
    pub runtime_image_digest: String,
    pub agent_principal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRecoveryZip {
    pub manifest: RecoveryManifest,
    pub zip_bytes: u64,
    pub zip_sha256: String,
    pub manifest_sha256: String,
}

/// Produce the content-bearing portion of the manifest used as the quiescence
/// fence. Two consecutive results must be exactly equal before archival.
///
/// Known Hermes sockets ([`is_ephemeral_hermes_socket_path`]) are omitted, so
/// the archive and its restore never contain them. Any other special file is
/// a hard failure.
pub fn source_manifest(data_root: &Path) -> RecoveryZipResult<Vec<RecoveryManifestEntry>> {
    let metadata = fs::symlink_metadata(data_root)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid("data root is not a directory"));
    }

    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut symlinks: HashSet<String> = HashSet::new();
    for item in WalkDir::new(data_root).follow_links(false).min_depth(1) {
        let item = item?;
        let relative = item
            .path()
            .strip_prefix(data_root)
            .map_err(|_| invalid("walked path escaped data root"))?;
        let path = normalized_relative_path(relative)?;
        if !seen.insert(path.clone()) {
            return Err(invalid(format!("duplicate source path {path}")));
        }
        reject_path_below_symlink(&path, &symlinks)?;

        let metadata = fs::symlink_metadata(item.path())?;
        #[cfg(unix)]
        if metadata.file_type().is_socket() && is_ephemeral_hermes_socket_path(relative) {
            continue;
        }
        let mode = unix_mode(&metadata);
        let entry = if metadata.file_type().is_dir() {
            RecoveryManifestEntry {
                path,
                kind: RecoveryEntryKind::Directory,
                mode,
                size: 0,
                sha256: None,
                symlink_target: None,
            }
        } else if metadata.file_type().is_file() {
            let (size, sha256) = hash_file(item.path())?;
            RecoveryManifestEntry {
                path,
                kind: RecoveryEntryKind::File,
                mode,
                size,
                sha256: Some(sha256),
                symlink_target: None,
            }
        } else if metadata.file_type().is_symlink() {
            let target = fs::read_link(item.path())?;
            let target = target
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 symlink target"))?
                .to_string();
            validate_symlink_target(relative, &target)?;
            symlinks.insert(path.clone());
            RecoveryManifestEntry {
                path,
                kind: RecoveryEntryKind::Symlink,
                mode,
                size: target.len() as u64,
                sha256: None,
                symlink_target: Some(target),
            }
        } else {
            return Err(invalid(format!(
                "unsupported source file kind at {}",
                item.path().display()
            )));
        };
        entries.push(entry);
    }
    if !symlinks.is_empty() {
        for entry in &entries {
            reject_path_below_symlink(&entry.path, &symlinks)?;
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Hermes' control socket and per-process loop-liveness sockets. Hermes
/// recreates them on startup and they carry no durable state, so both the
/// retirement manifest and the cold-relocation state manifest omit them.
/// Regular files or symlinks at these paths are still recorded.
#[cfg(unix)]
pub(crate) fn is_ephemeral_hermes_socket_path(path: &Path) -> bool {
    if path == Path::new("agent/hermes-home/gateway.sock") {
        return true;
    }
    if path.parent() != Some(Path::new("agent/hermes-home/state")) {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("gateway.loop-tick."))
        .and_then(|name| name.strip_suffix(".sock"))
        .is_some_and(|pid| {
            !pid.is_empty()
                && pid.bytes().all(|byte| byte.is_ascii_digit())
                && pid.parse::<u32>().is_ok_and(|pid| pid > 0)
        })
}

pub fn create_recovery_zip(
    data_root: &Path,
    destination: &Path,
    context: &RecoveryArtifactContext,
) -> RecoveryZipResult<VerifiedRecoveryZip> {
    validate_context(context)?;
    let entries = source_manifest(data_root)?;
    let manifest = RecoveryManifest {
        schema: RECOVERY_ZIP_SCHEMA.to_string(),
        request_id: context.request_id.clone(),
        project_id: context.project_id.clone(),
        agent_runtime_id: context.agent_runtime_id.clone(),
        durable_state_id: context.durable_state_id.clone(),
        runtime_artifact_id: context.runtime_artifact_id.clone(),
        runtime_image_digest: context.runtime_image_digest.clone(),
        agent_principal: context.agent_principal.clone(),
        created_at: OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|error| invalid(format!("could not format creation time: {error}")))?,
        file_count: entries
            .iter()
            .filter(|entry| entry.kind == RecoveryEntryKind::File)
            .count() as u64,
        total_file_bytes: entries
            .iter()
            .filter(|entry| entry.kind == RecoveryEntryKind::File)
            .map(|entry| entry.size)
            .sum(),
        entries,
    };
    validate_manifest(&manifest, Some(context))?;

    let parent = destination
        .parent()
        .ok_or_else(|| invalid("recovery ZIP has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("recovery ZIP filename must be UTF-8"))?;
    let temporary = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    if temporary.exists() {
        return Err(invalid("recovery ZIP staging path already exists"));
    }

    let result = (|| -> RecoveryZipResult<()> {
        let output = root_only_create_new(&temporary)?;
        let mut zip = ZipWriter::new(output);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        zip.start_file(MANIFEST_NAME, options.unix_permissions(0o600))?;
        zip.write_all(&manifest_bytes)?;

        for entry in &manifest.entries {
            let archive_name = format!("{DATA_PREFIX}{}", entry.path);
            match entry.kind {
                RecoveryEntryKind::Directory => {
                    zip.add_directory(
                        format!("{archive_name}/"),
                        options.unix_permissions(entry.mode),
                    )?;
                }
                RecoveryEntryKind::File => {
                    zip.start_file(
                        archive_name,
                        options
                            .unix_permissions(entry.mode)
                            .large_file(needs_zip64_file(entry.size)),
                    )?;
                    let mut input = File::open(data_root.join(path_from_manifest(&entry.path)?))?;
                    std::io::copy(&mut input, &mut zip)?;
                }
                RecoveryEntryKind::Symlink => {
                    let target = entry
                        .symlink_target
                        .as_deref()
                        .ok_or_else(|| invalid("symlink entry has no target"))?;
                    zip.start_file(archive_name, options.unix_permissions(0o120777))?;
                    zip.write_all(target.as_bytes())?;
                }
            }
        }
        let mut output = zip.finish()?;
        output.flush()?;
        output.sync_all()?;
        fs::rename(&temporary, destination)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    verify_recovery_zip(destination, Some(context))
}

pub fn verify_recovery_zip(
    path: &Path,
    expected: Option<&RecoveryArtifactContext>,
) -> RecoveryZipResult<VerifiedRecoveryZip> {
    let (zip_bytes, zip_sha256) = hash_file(path)?;
    let file = File::open(path)?;
    let mut zip = ZipArchive::new(file)?;
    let mut names = BTreeSet::new();
    for index in 0..zip.len() {
        let member = zip.by_index(index)?;
        let name = member.name().to_string();
        validate_archive_name(&name)?;
        if !names.insert(name.clone()) {
            return Err(invalid(format!("duplicate ZIP member {name}")));
        }
    }
    if !names.contains(MANIFEST_NAME) {
        return Err(invalid("ZIP has no manifest.json"));
    }

    let mut manifest_bytes = Vec::new();
    zip.by_name(MANIFEST_NAME)?
        .read_to_end(&mut manifest_bytes)?;
    let manifest_sha256 = hash_bytes(&manifest_bytes);
    let manifest: RecoveryManifest = serde_json::from_slice(&manifest_bytes)?;
    validate_manifest(&manifest, expected)?;

    let expected_names = manifest
        .entries
        .iter()
        .map(|entry| match entry.kind {
            RecoveryEntryKind::Directory => format!("{DATA_PREFIX}{}/", entry.path),
            RecoveryEntryKind::File | RecoveryEntryKind::Symlink => {
                format!("{DATA_PREFIX}{}", entry.path)
            }
        })
        .chain(std::iter::once(MANIFEST_NAME.to_string()))
        .collect::<BTreeSet<_>>();
    if names != expected_names {
        return Err(invalid("ZIP members do not exactly match manifest"));
    }

    for entry in &manifest.entries {
        let name = match entry.kind {
            RecoveryEntryKind::Directory => format!("{DATA_PREFIX}{}/", entry.path),
            RecoveryEntryKind::File | RecoveryEntryKind::Symlink => {
                format!("{DATA_PREFIX}{}", entry.path)
            }
        };
        let mut member = zip.by_name(&name)?;
        match entry.kind {
            RecoveryEntryKind::Directory => {
                if !member.is_dir() || member.size() != 0 {
                    return Err(invalid(format!("invalid directory member {name}")));
                }
            }
            RecoveryEntryKind::File => {
                let (size, sha256) = hash_reader(&mut member)?;
                if size != entry.size || Some(sha256.as_str()) != entry.sha256.as_deref() {
                    return Err(invalid(format!("file content mismatch for {name}")));
                }
            }
            RecoveryEntryKind::Symlink => {
                let mut target = String::new();
                member.read_to_string(&mut target)?;
                if target.len() as u64 != entry.size
                    || Some(target.as_str()) != entry.symlink_target.as_deref()
                {
                    return Err(invalid(format!("symlink target mismatch for {name}")));
                }
                validate_symlink_target(Path::new(&entry.path), &target)?;
            }
        }
    }

    Ok(VerifiedRecoveryZip {
        manifest,
        zip_bytes,
        zip_sha256,
        manifest_sha256,
    })
}

/// Restore a verified archive into `target`, an absent or empty directory.
///
/// The restore stays inside `target` whatever its symlinks name. The
/// verified manifest nests nothing below a symlink. Directories and files
/// are created first, files with O_EXCL so never through an existing link,
/// and symlinks last, from their recorded target strings, unresolved. So no
/// restore write passes through a link, absolute or relative.
pub fn restore_recovery_zip(
    archive: &Path,
    target: &Path,
    expected: Option<&RecoveryArtifactContext>,
) -> RecoveryZipResult<VerifiedRecoveryZip> {
    let verified = verify_recovery_zip(archive, expected)?;
    if target.exists() {
        let metadata = fs::symlink_metadata(target)?;
        if !metadata.file_type().is_dir() || fs::read_dir(target)?.next().is_some() {
            return Err(invalid("restore target must be an empty directory"));
        }
    } else {
        fs::create_dir(target)?;
    }

    let file = File::open(archive)?;
    let mut zip = ZipArchive::new(file)?;
    for entry in verified
        .manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == RecoveryEntryKind::Directory)
    {
        let output = target.join(path_from_manifest(&entry.path)?);
        fs::create_dir(&output)?;
        set_mode(&output, entry.mode)?;
    }
    for entry in verified
        .manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == RecoveryEntryKind::File)
    {
        let output = target.join(path_from_manifest(&entry.path)?);
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let name = format!("{DATA_PREFIX}{}", entry.path);
        let mut member = zip.by_name(&name)?;
        let mut file = root_only_create_new(&output)?;
        std::io::copy(&mut member, &mut file)?;
        file.flush()?;
        file.sync_all()?;
        set_mode(&output, entry.mode)?;
    }
    for entry in verified
        .manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == RecoveryEntryKind::Symlink)
    {
        let output = target.join(path_from_manifest(&entry.path)?);
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let target_value = entry
            .symlink_target
            .as_deref()
            .ok_or_else(|| invalid("symlink entry has no target"))?;
        create_symlink(target_value, &output)?;
    }
    File::open(target)?.sync_all()?;
    Ok(verified)
}

/// Files at or above the 32-bit ZIP size limit require ZIP64 local headers
/// (`SimpleFileOptions::large_file(true)`), or `zip::ZipWriter` aborts with
/// `"Large file option has not been set"`.
fn needs_zip64_file(size: u64) -> bool {
    size >= u64::from(u32::MAX)
}

fn validate_manifest(
    manifest: &RecoveryManifest,
    expected: Option<&RecoveryArtifactContext>,
) -> RecoveryZipResult<()> {
    if manifest.schema != RECOVERY_ZIP_SCHEMA {
        return Err(invalid("unsupported recovery manifest schema"));
    }
    let context = RecoveryArtifactContext {
        request_id: manifest.request_id.clone(),
        project_id: manifest.project_id.clone(),
        agent_runtime_id: manifest.agent_runtime_id.clone(),
        durable_state_id: manifest.durable_state_id.clone(),
        runtime_artifact_id: manifest.runtime_artifact_id.clone(),
        runtime_image_digest: manifest.runtime_image_digest.clone(),
        agent_principal: manifest.agent_principal.clone(),
    };
    validate_context(&context)?;
    if expected.is_some_and(|expected| expected != &context) {
        return Err(invalid("recovery manifest identity mismatch"));
    }

    let mut seen = HashSet::with_capacity(manifest.entries.len());
    let mut symlinks = HashSet::new();
    let mut file_count = 0_u64;
    let mut total_file_bytes = 0_u64;
    for entry in &manifest.entries {
        let normalized = normalized_relative_path(Path::new(&entry.path))?;
        if normalized != entry.path || !seen.insert(entry.path.as_str()) {
            return Err(invalid(format!(
                "invalid or duplicate manifest path {}",
                entry.path
            )));
        }
        if entry.mode > 0o7777 {
            return Err(invalid(format!("invalid mode for {}", entry.path)));
        }
        match entry.kind {
            RecoveryEntryKind::Directory => {
                if entry.size != 0 || entry.sha256.is_some() || entry.symlink_target.is_some() {
                    return Err(invalid(format!(
                        "invalid directory metadata for {}",
                        entry.path
                    )));
                }
            }
            RecoveryEntryKind::File => {
                if entry.sha256.as_deref().is_none_or(|hash| !is_sha256(hash))
                    || entry.symlink_target.is_some()
                {
                    return Err(invalid(format!("invalid file metadata for {}", entry.path)));
                }
                file_count += 1;
                total_file_bytes = total_file_bytes
                    .checked_add(entry.size)
                    .ok_or_else(|| invalid("manifest file size overflow"))?;
            }
            RecoveryEntryKind::Symlink => {
                let target = entry
                    .symlink_target
                    .as_deref()
                    .ok_or_else(|| invalid(format!("missing symlink target for {}", entry.path)))?;
                if entry.sha256.is_some() || entry.size != target.len() as u64 {
                    return Err(invalid(format!(
                        "invalid symlink metadata for {}",
                        entry.path
                    )));
                }
                validate_symlink_target(Path::new(&entry.path), target)?;
                symlinks.insert(entry.path.as_str());
            }
        }
    }
    if !symlinks.is_empty() {
        for entry in &manifest.entries {
            reject_path_below_symlink(&entry.path, &symlinks)?;
        }
    }
    if file_count != manifest.file_count || total_file_bytes != manifest.total_file_bytes {
        return Err(invalid("manifest totals do not match entries"));
    }
    Ok(())
}

fn validate_context(context: &RecoveryArtifactContext) -> RecoveryZipResult<()> {
    for (name, value) in [
        ("request_id", context.request_id.as_str()),
        ("project_id", context.project_id.as_str()),
        ("agent_runtime_id", context.agent_runtime_id.as_str()),
        ("durable_state_id", context.durable_state_id.as_str()),
        ("runtime_artifact_id", context.runtime_artifact_id.as_str()),
        (
            "runtime_image_digest",
            context.runtime_image_digest.as_str(),
        ),
    ] {
        if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
            return Err(invalid(format!("invalid {name}")));
        }
    }
    if context.agent_principal.as_deref().is_some_and(|value| {
        value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)
    }) {
        return Err(invalid("invalid agent_principal"));
    }
    let Some((repository, digest)) = context.runtime_image_digest.rsplit_once("@sha256:") else {
        return Err(invalid("runtime_image_digest is not immutable"));
    };
    if repository.is_empty()
        || digest.len() != 64
        || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid("runtime_image_digest is not immutable"));
    }
    Ok(())
}

fn normalized_relative_path(path: &Path) -> RecoveryZipResult<String> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(invalid("path must be non-empty and relative"));
    }
    let mut values = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => values.push(
                value
                    .to_str()
                    .ok_or_else(|| invalid("non-UTF-8 path"))?
                    .to_string(),
            ),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(invalid("path contains an unsafe component"));
            }
        }
    }
    if values.is_empty() {
        return Err(invalid("path has no normal components"));
    }
    Ok(values.join("/"))
}

fn validate_archive_name(name: &str) -> RecoveryZipResult<()> {
    if name == MANIFEST_NAME {
        return Ok(());
    }
    let Some(relative) = name.strip_prefix(DATA_PREFIX) else {
        return Err(invalid(format!("unexpected ZIP member {name}")));
    };
    let relative = relative.strip_suffix('/').unwrap_or(relative);
    normalized_relative_path(Path::new(relative)).map(|_| ())
}

/// A symlink is archived as metadata: its target string is recorded,
/// verified and recreated byte for byte, and never resolved or followed.
///
/// The archive is untrusted input, since the guest wrote the tree. Two
/// properties keep it safe, and neither depends on what a target names:
/// - A restore never writes outside its root (see [`restore_recovery_zip`]).
/// - No host reader follows a link in a durable tree. This module and the
///   state manifest walk it with lstat and readlink. Trial restore and
///   relocation reach the identity file only through real directories, and
///   refuse the tree otherwise. A live tree already holds whatever links its
///   guest made, so a restore that recreates them gives no new reach.
///
/// Targets:
/// - Relative: must stay inside the data root, counted from the link's
///   directory, as since v1. Such a link means the same on the host and in
///   the guest; one that climbs out has no meaning in the tree.
/// - Absolute: kept as written. It names a path in the runtime's own
///   filesystem, which the runtime resolves inside its VM: an image's
///   `/usr/local/bin/python3.13`, a `/nix/store` path, or `/data/...`, which
///   is this tree at its mount point. Python venvs make these.
/// - Empty: refused. Linux cannot create an empty symlink (symlink(2) fails
///   with ENOENT), so no real tree has one and no restore could recreate it.
fn validate_symlink_target(link_path: &Path, target: &str) -> RecoveryZipResult<()> {
    if target.is_empty() {
        return Err(invalid("symlink target must be non-empty"));
    }
    let target_path = Path::new(target);
    if target_path.is_absolute() {
        return Ok(());
    }
    let mut depth = link_path.components().count().saturating_sub(1) as isize;
    for component in target_path.components() {
        match component {
            Component::Normal(value) => {
                value
                    .to_str()
                    .ok_or_else(|| invalid("non-UTF-8 symlink target"))?;
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(invalid("symlink target escapes data root"));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(invalid("symlink target escapes data root"));
            }
        }
    }
    Ok(())
}

fn reject_path_below_symlink<S>(path: &str, symlinks: &HashSet<S>) -> RecoveryZipResult<()>
where
    S: Borrow<str> + Eq + std::hash::Hash,
{
    if symlinks.is_empty() {
        return Ok(());
    }
    let mut current = path;
    while let Some((parent, _)) = current.rsplit_once('/') {
        if symlinks.contains(parent) {
            return Err(invalid(format!("path {path} is nested below a symlink")));
        }
        current = parent;
    }
    Ok(())
}

fn path_from_manifest(path: &str) -> RecoveryZipResult<PathBuf> {
    normalized_relative_path(Path::new(path))?;
    Ok(path.split('/').collect())
}

fn hash_file(path: &Path) -> RecoveryZipResult<(u64, String)> {
    hash_reader(File::open(path)?)
}

fn hash_reader(mut reader: impl Read) -> RecoveryZipResult<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size = size
            .checked_add(read as u64)
            .ok_or_else(|| invalid("file size overflow"))?;
        hasher.update(&buffer[..read]);
    }
    Ok((size, hex::encode(hasher.finalize())))
}

fn hash_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn root_only_create_new(path: &Path) -> RecoveryZipResult<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    Ok(options.open(path)?)
}

#[cfg(unix)]
fn unix_mode(metadata: &fs::Metadata) -> u32 {
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn unix_mode(_metadata: &fs::Metadata) -> u32 {
    0o600
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> RecoveryZipResult<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> RecoveryZipResult<()> {
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &str, link: &Path) -> RecoveryZipResult<()> {
    symlink(target, link)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_symlink(_target: &str, _link: &Path) -> RecoveryZipResult<()> {
    Err(invalid("symlink restore is unsupported on this platform"))
}

fn invalid(message: impl Into<String>) -> RecoveryZipError {
    RecoveryZipError::Invalid(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::io::{Seek, SeekFrom, Write};
    use tempfile::tempdir;

    fn context() -> RecoveryArtifactContext {
        RecoveryArtifactContext {
            request_id: "rcr_test".to_string(),
            project_id: "project_test".to_string(),
            agent_runtime_id: "runtime_test".to_string(),
            durable_state_id: "state_test".to_string(),
            runtime_artifact_id: "artifact_test".to_string(),
            runtime_image_digest: format!("registry.example/runtime@sha256:{}", "a".repeat(64)),
            agent_principal: Some("npub1test".to_string()),
        }
    }

    fn fixture(root: &Path) {
        fs::create_dir_all(root.join("hermes/db")).unwrap();
        fs::create_dir_all(root.join("workspace")).unwrap();
        fs::write(root.join("hermes/db/chat.sqlite3"), b"sqlite-state").unwrap();
        fs::write(root.join("workspace/note.txt"), b"hello").unwrap();
        #[cfg(unix)]
        {
            fs::set_permissions(
                root.join("workspace/note.txt"),
                fs::Permissions::from_mode(0o640),
            )
            .unwrap();
            symlink("workspace/note.txt", root.join("latest-note")).unwrap();
        }
    }

    #[test]
    fn round_trip_preserves_content_modes_and_symlinks() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fixture(&source);
        let archive = temp.path().join("retirement.zip");
        let created = create_recovery_zip(&source, &archive, &context()).unwrap();
        assert_eq!(created.manifest.schema, RECOVERY_ZIP_SCHEMA);

        let restored = temp.path().join("restored");
        restore_recovery_zip(&archive, &restored, Some(&context())).unwrap();
        assert_eq!(
            fs::read(restored.join("hermes/db/chat.sqlite3")).unwrap(),
            b"sqlite-state"
        );
        #[cfg(unix)]
        {
            assert_eq!(
                fs::metadata(restored.join("workspace/note.txt"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
            assert_eq!(
                fs::read_link(restored.join("latest-note")).unwrap(),
                PathBuf::from("workspace/note.txt")
            );
        }
    }

    #[test]
    fn round_trip_preserves_sqlite_wal_state_and_accepts_new_writes() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        let database_dir = source.join("hermes/db");
        fs::create_dir_all(&database_dir).unwrap();
        let database = database_dir.join("chat.sqlite3");
        let connection = Connection::open(&database).unwrap();
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        connection
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        connection
            .execute_batch(
                "CREATE TABLE chats (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 INSERT INTO chats (body) VALUES ('before interruption'), ('during interruption');",
            )
            .unwrap();
        assert!(database.with_extension("sqlite3-wal").is_file());
        assert_eq!(
            source_manifest(&source).unwrap(),
            source_manifest(&source).unwrap()
        );

        let archive = temp.path().join("retirement.zip");
        create_recovery_zip(&source, &archive, &context()).unwrap();
        drop(connection);
        let restored = temp.path().join("restored");
        restore_recovery_zip(&archive, &restored, Some(&context())).unwrap();

        let restored_connection =
            Connection::open(restored.join("hermes/db/chat.sqlite3")).unwrap();
        let before: i64 = restored_connection
            .query_row("SELECT COUNT(*) FROM chats", [], |row| row.get(0))
            .unwrap();
        assert_eq!(before, 2);
        restored_connection
            .execute("INSERT INTO chats (body) VALUES ('after restore')", [])
            .unwrap();
        let after: i64 = restored_connection
            .query_row("SELECT COUNT(*) FROM chats", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after, 3, "restored chat state must remain writable");
    }

    #[test]
    fn rejects_corrupt_and_truncated_zip() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fixture(&source);
        let archive = temp.path().join("retirement.zip");
        create_recovery_zip(&source, &archive, &context()).unwrap();

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&archive)
            .unwrap();
        let length = file.metadata().unwrap().len();
        file.seek(SeekFrom::Start(length / 2)).unwrap();
        file.write_all(b"CORRUPT").unwrap();
        assert!(verify_recovery_zip(&archive, Some(&context())).is_err());

        file.set_len(24).unwrap();
        assert!(verify_recovery_zip(&archive, Some(&context())).is_err());
    }

    #[test]
    fn rejects_context_mismatch_and_nonempty_restore_target() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fixture(&source);
        let archive = temp.path().join("retirement.zip");
        create_recovery_zip(&source, &archive, &context()).unwrap();

        let mut wrong = context();
        wrong.request_id = "rcr_wrong".to_string();
        assert!(verify_recovery_zip(&archive, Some(&wrong)).is_err());

        let target = temp.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("existing"), b"do not overwrite").unwrap();
        assert!(restore_recovery_zip(&archive, &target, Some(&context())).is_err());
        assert_eq!(
            fs::read(target.join("existing")).unwrap(),
            b"do not overwrite"
        );
    }

    #[test]
    fn rejects_unsafe_paths_symlink_escapes_and_unsupported_types() {
        assert!(normalized_relative_path(Path::new("../escape")).is_err());
        assert!(normalized_relative_path(Path::new("/absolute")).is_err());
        assert!(validate_symlink_target(Path::new("link"), "../escape").is_err());
        assert!(validate_symlink_target(Path::new("dir/link"), "../../escape").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::net::UnixListener;
            let temp = tempdir().unwrap();
            let source = temp.path().join("source");
            fs::create_dir(&source).unwrap();
            let _listener = UnixListener::bind(source.join("socket")).unwrap();
            assert!(source_manifest(&source).is_err());
        }
    }

    /// The absolute links an ordinary agent tree holds: a Python venv's
    /// interpreter (the image's, or a Nix store path) and Hermes' LSP
    /// launchers, which name this tree by its in-guest mount point `/data`.
    #[cfg(unix)]
    const ABSOLUTE_LINKS: [(&str, &str); 3] = [
        (
            "workspace/app/.venv/bin/python",
            "/usr/local/bin/python3.13",
        ),
        (
            "workspace/tool/.venv/bin/python",
            "/nix/store/00000000000000000000000000000000-python3-3.13.1/bin/python3.13",
        ),
        (
            "agent/hermes-home/lsp/bin/pyright-langserver",
            "/data/agent/hermes-home/lsp/node_modules/.bin/pyright-langserver",
        ),
    ];

    #[cfg(unix)]
    fn venv_fixture(root: &Path) {
        fixture(root);
        for (link, target) in ABSOLUTE_LINKS {
            let link = root.join(link);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(target, link).unwrap();
        }
        symlink("python", root.join("workspace/app/.venv/bin/python3")).unwrap();
        let modules = root.join("agent/hermes-home/lsp/node_modules");
        fs::create_dir_all(modules.join("pyright")).unwrap();
        fs::create_dir_all(modules.join(".bin")).unwrap();
        fs::write(modules.join("pyright/langserver.js"), b"// lsp").unwrap();
        symlink(
            "../pyright/langserver.js",
            modules.join(".bin/pyright-langserver"),
        )
        .unwrap();
    }

    /// A ZIP written by hand, bypassing `create_recovery_zip`, so the
    /// verifier and restore see a manifest no real tree produces.
    fn crafted_zip(path: &Path, items: &[(&str, RecoveryEntryKind, &str)]) {
        let entries = items
            .iter()
            .map(|(entry_path, kind, content)| RecoveryManifestEntry {
                path: entry_path.to_string(),
                kind: kind.clone(),
                mode: match kind {
                    RecoveryEntryKind::Directory => 0o755,
                    RecoveryEntryKind::File => 0o644,
                    RecoveryEntryKind::Symlink => 0o777,
                },
                size: match kind {
                    RecoveryEntryKind::Directory => 0,
                    _ => content.len() as u64,
                },
                sha256: (*kind == RecoveryEntryKind::File).then(|| hash_bytes(content.as_bytes())),
                symlink_target: (*kind == RecoveryEntryKind::Symlink).then(|| content.to_string()),
            })
            .collect::<Vec<_>>();
        let files = entries
            .iter()
            .filter(|entry| entry.kind == RecoveryEntryKind::File);
        let context = context();
        let manifest = RecoveryManifest {
            schema: RECOVERY_ZIP_SCHEMA.to_string(),
            request_id: context.request_id,
            project_id: context.project_id,
            agent_runtime_id: context.agent_runtime_id,
            durable_state_id: context.durable_state_id,
            runtime_artifact_id: context.runtime_artifact_id,
            runtime_image_digest: context.runtime_image_digest,
            agent_principal: context.agent_principal,
            created_at: "2026-11-17T00:00:00Z".to_string(),
            file_count: files.clone().count() as u64,
            total_file_bytes: files.map(|entry| entry.size).sum(),
            entries,
        };
        let mut zip = ZipWriter::new(File::create(path).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file(MANIFEST_NAME, options).unwrap();
        zip.write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        for (entry_path, kind, content) in items {
            if *kind == RecoveryEntryKind::Directory {
                zip.add_directory(format!("{DATA_PREFIX}{entry_path}/"), options)
                    .unwrap();
            } else {
                zip.start_file(format!("{DATA_PREFIX}{entry_path}"), options)
                    .unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
        }
        zip.finish().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn absolute_symlinks_round_trip_as_literal_targets() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        venv_fixture(&source);
        let archive = temp.path().join("retirement.zip");

        let created = create_recovery_zip(&source, &archive, &context()).unwrap();
        for (link, target) in ABSOLUTE_LINKS {
            let entry = created
                .manifest
                .entries
                .iter()
                .find(|entry| entry.path == link)
                .unwrap();
            assert_eq!(entry.kind, RecoveryEntryKind::Symlink);
            assert_eq!(entry.symlink_target.as_deref(), Some(target));
        }
        verify_recovery_zip(&archive, Some(&context())).unwrap();

        let restored = temp.path().join("restored");
        restore_recovery_zip(&archive, &restored, Some(&context())).unwrap();
        for (link, target) in ABSOLUTE_LINKS {
            assert!(
                fs::symlink_metadata(restored.join(link))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::read_link(restored.join(link)).unwrap(),
                PathBuf::from(target)
            );
        }
        assert_eq!(
            source_manifest(&restored).unwrap(),
            source_manifest(&source).unwrap()
        );
        // The trial restore accepts a restored tree only on this proof.
        assert_eq!(
            crate::kata::durable_state_manifest_sha256(&restored).unwrap(),
            crate::kata::durable_state_manifest_sha256(&source).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_of_absolute_links_cannot_escape_its_root() {
        let temp = tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), b"untouched").unwrap();
        let outside_target = outside.to_str().unwrap().to_string();
        let listing = |dir: &Path| {
            WalkDir::new(dir)
                .follow_links(false)
                .into_iter()
                .map(|entry| entry.unwrap().path().to_path_buf())
                .collect::<Vec<_>>()
        };
        let before = listing(&outside);

        // Absolute links that name a real host directory and file outside
        // the tree are archived and restored as links, never followed.
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        venv_fixture(&source);
        symlink(&outside, source.join("escape")).unwrap();
        symlink(outside.join("secret"), source.join("workspace/secret")).unwrap();
        let archive = temp.path().join("retirement.zip");
        create_recovery_zip(&source, &archive, &context()).unwrap();
        let restored = temp.path().join("restored");
        restore_recovery_zip(&archive, &restored, Some(&context())).unwrap();
        assert_eq!(fs::read_link(restored.join("escape")).unwrap(), outside);
        assert!(
            fs::symlink_metadata(restored.join("workspace/secret"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            listing(&restored)
                .iter()
                .all(|path| path.starts_with(&restored))
        );

        // A crafted archive that nests an entry below such a link is
        // refused before anything is written.
        for (index, nested) in [
            ("escape/pwned", RecoveryEntryKind::File, "planted"),
            ("escape/planted-dir", RecoveryEntryKind::Directory, ""),
            ("escape/planted-link", RecoveryEntryKind::Symlink, "/etc"),
        ]
        .into_iter()
        .enumerate()
        {
            let hostile = temp.path().join(format!("hostile-{index}.zip"));
            crafted_zip(
                &hostile,
                &[
                    (
                        "escape",
                        RecoveryEntryKind::Symlink,
                        outside_target.as_str(),
                    ),
                    nested,
                ],
            );
            let error = verify_recovery_zip(&hostile, Some(&context())).unwrap_err();
            assert!(
                error.to_string().contains("nested below a symlink"),
                "{error}"
            );
            let target = temp.path().join(format!("hostile-restore-{index}"));
            assert!(restore_recovery_zip(&hostile, &target, Some(&context())).is_err());
            assert!(!target.exists());
        }

        assert_eq!(listing(&outside), before);
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"untouched");
    }

    #[cfg(unix)]
    #[test]
    fn empty_and_escaping_relative_symlink_targets_stay_refused() {
        for (link, target) in [
            ("link", ""),
            ("link", ".."),
            ("link", "../escape"),
            ("dir/link", "../../escape"),
            ("dir/link", "sub/../../../escape"),
            ("a/b/link", "./../../../escape"),
        ] {
            assert!(
                validate_symlink_target(Path::new(link), target).is_err(),
                "{link} -> {target:?}"
            );
        }
        for (link, target) in [("dir/link", "../sibling"), ("a/b/link", "../../root-file")] {
            assert!(
                validate_symlink_target(Path::new(link), target).is_ok(),
                "{link} -> {target:?}"
            );
        }

        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fixture(&source);
        symlink("../../outside", source.join("workspace/up")).unwrap();
        assert!(
            source_manifest(&source)
                .unwrap_err()
                .to_string()
                .contains("escapes data root")
        );

        // Linux cannot make an empty link, so only a crafted archive has
        // one; it and an escaping relative link are refused on restore.
        for (index, target) in ["", "../outside", "workspace/../../outside"]
            .into_iter()
            .enumerate()
        {
            let hostile = temp.path().join(format!("hostile-{index}.zip"));
            crafted_zip(
                &hostile,
                &[
                    ("workspace", RecoveryEntryKind::Directory, ""),
                    ("link", RecoveryEntryKind::Symlink, target),
                ],
            );
            assert!(verify_recovery_zip(&hostile, None).is_err(), "{target:?}");
            let restored = temp.path().join(format!("restored-{index}"));
            assert!(restore_recovery_zip(&hostile, &restored, None).is_err());
            assert!(!restored.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_omits_only_known_hermes_sockets() {
        use std::os::unix::net::UnixListener;

        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        let state = source.join("agent/hermes-home/state");
        fs::create_dir_all(&state).unwrap();
        fixture(&source);
        fs::write(state.join("gateway.heartbeat"), b"retain heartbeat").unwrap();
        let expected = source_manifest(&source).unwrap();

        // A stopped Hermes leaves both sockets behind (finite-lat-5, 2026-09-28).
        let control = source.join("agent/hermes-home/gateway.sock");
        let loop_tick = state.join("gateway.loop-tick.29.sock");
        drop(UnixListener::bind(&control).unwrap());
        drop(UnixListener::bind(&loop_tick).unwrap());
        assert_eq!(source_manifest(&source).unwrap(), expected);

        let archive = temp.path().join("retirement.zip");
        let created = create_recovery_zip(&source, &archive, &context()).unwrap();
        assert_eq!(created.manifest.entries, expected);
        let restored = temp.path().join("restored");
        restore_recovery_zip(&archive, &restored, Some(&context())).unwrap();
        assert_eq!(source_manifest(&restored).unwrap(), expected);
        assert!(!restored.join("agent/hermes-home/gateway.sock").exists());
        assert!(
            !restored
                .join("agent/hermes-home/state/gateway.loop-tick.29.sock")
                .exists()
        );
        assert!(
            fs::symlink_metadata(&loop_tick)
                .unwrap()
                .file_type()
                .is_socket()
        );

        fs::remove_file(&loop_tick).unwrap();
        fs::write(&loop_tick, b"retain regular file").unwrap();
        assert!(
            source_manifest(&source)
                .unwrap()
                .iter()
                .any(|entry| entry.path == "agent/hermes-home/state/gateway.loop-tick.29.sock")
        );
        fs::remove_file(&loop_tick).unwrap();

        let _unknown = UnixListener::bind(state.join("other.sock")).unwrap();
        assert!(
            source_manifest(&source)
                .unwrap_err()
                .to_string()
                .contains("unsupported source file kind")
        );
    }

    #[test]
    fn zip64_threshold_matches_u32_max() {
        assert!(!needs_zip64_file(0));
        assert!(!needs_zip64_file(u64::from(u32::MAX) - 1));
        assert!(needs_zip64_file(u64::from(u32::MAX)));
        assert!(needs_zip64_file(u64::from(u32::MAX) + 1));
    }

    /// A durable state containing a single file over 4 GiB (e.g. a legacy
    /// `source-home.tar`) plus a trailing file past the 4 GiB ZIP offset must
    /// archive and verify cleanly with ZIP64 enabled.
    #[test]
    #[ignore = "writes a >4 GiB recovery zip"]
    fn recovery_zip_handles_files_over_4_gib() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        let workspace = source.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let big_size = u64::from(u32::MAX) + 65_536;
        let big = File::create(workspace.join("source-home.tar")).unwrap();
        big.set_len(big_size).unwrap();
        fs::write(workspace.join("zzz-after.txt"), b"after the 4 GiB file").unwrap();

        let archive = temp.path().join("retirement.zip");
        let created = create_recovery_zip(&source, &archive, &context()).unwrap();
        assert_eq!(created.manifest.file_count, 2);
        assert_eq!(created.manifest.total_file_bytes, big_size + 20);

        let mut zip = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        assert_eq!(
            zip.by_name("data/workspace/source-home.tar")
                .unwrap()
                .size(),
            big_size
        );
        let mut after = zip.by_name("data/workspace/zzz-after.txt").unwrap();
        assert!(after.data_start() > u64::from(u32::MAX));
        let mut text = String::new();
        after.read_to_string(&mut text).unwrap();
        assert_eq!(text, "after the 4 GiB file");
    }

    #[test]
    fn validate_manifest_scales_to_large_trees_and_rejects_nested_symlink_paths() {
        let ctx = context();
        let sha = hash_bytes(b"ok");
        let mut entries = Vec::with_capacity(20_005);
        entries.push(RecoveryManifestEntry {
            path: "workspace".to_string(),
            kind: RecoveryEntryKind::Directory,
            mode: 0o755,
            size: 0,
            sha256: None,
            symlink_target: None,
        });
        entries.push(RecoveryManifestEntry {
            path: "workspace/a".to_string(),
            kind: RecoveryEntryKind::Directory,
            mode: 0o755,
            size: 0,
            sha256: None,
            symlink_target: None,
        });
        entries.push(RecoveryManifestEntry {
            path: "workspace/a/b".to_string(),
            kind: RecoveryEntryKind::Directory,
            mode: 0o755,
            size: 0,
            sha256: None,
            symlink_target: None,
        });
        for i in 0..20_000_u64 {
            entries.push(RecoveryManifestEntry {
                path: format!("workspace/a/b/file-{i:06}.txt"),
                kind: RecoveryEntryKind::File,
                mode: 0o644,
                size: 2,
                sha256: Some(sha.clone()),
                symlink_target: None,
            });
        }
        entries.push(RecoveryManifestEntry {
            path: "workspace/link".to_string(),
            kind: RecoveryEntryKind::Symlink,
            mode: 0o777,
            size: 1,
            sha256: None,
            symlink_target: Some("a".to_string()),
        });

        let mut manifest = RecoveryManifest {
            schema: RECOVERY_ZIP_SCHEMA.to_string(),
            request_id: ctx.request_id.clone(),
            project_id: ctx.project_id.clone(),
            agent_runtime_id: ctx.agent_runtime_id.clone(),
            durable_state_id: ctx.durable_state_id.clone(),
            runtime_artifact_id: ctx.runtime_artifact_id.clone(),
            runtime_image_digest: ctx.runtime_image_digest.clone(),
            agent_principal: ctx.agent_principal.clone(),
            created_at: "2026-12-08T00:00:00Z".to_string(),
            file_count: 20_000,
            total_file_bytes: 40_000,
            entries,
        };

        let start = std::time::Instant::now();
        validate_manifest(&manifest, Some(&ctx)).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "validate_manifest took {:?} for 20,004 entries",
            start.elapsed()
        );

        // A path nested below a symlink must still be rejected even when
        // inserted before the symlink entry in the manifest.
        manifest.entries.insert(
            0,
            RecoveryManifestEntry {
                path: "workspace/link/nested.txt".to_string(),
                kind: RecoveryEntryKind::File,
                mode: 0o644,
                size: 2,
                sha256: Some(sha),
                symlink_target: None,
            },
        );
        manifest.file_count += 1;
        manifest.total_file_bytes += 2;
        let err = validate_manifest(&manifest, Some(&ctx)).unwrap_err();
        assert!(
            err.to_string().contains("nested below a symlink"),
            "unexpected error: {err}"
        );
    }
}
