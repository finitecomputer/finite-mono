//! Uploading one old agent's stage: the zip `finite-mover-host stream`
//! writes, sent in parts to finite.chat, which writes it to its stage
//! bucket ([`crate::sink`]). The stage's id is `<old>.<phase>.<attempt>`;
//! `<old>` is Core's opaque project id, so no id holds a name or an email.
//!
//! - **The refusal, at the source.** The stream is read as it goes
//!   ([`crate::zip_scan`]): every entry's name goes through the host
//!   reader's own classifier before the part holding it is sent. One secret
//!   path refuses the whole stage: none of that file's bytes, nor anything
//!   after it, leaves the mover. Parts already sent hold only entries that
//!   passed (and at most the start of the refused one's header), and the
//!   stage is never completed. The same goes for an entry whose bytes
//!   hold a credential-shaped string: none of the bytes it could be part
//!   of leave before the host reader's own scan has passed them, and its
//!   finding refuses the stage.
//! - **Resume.** `GET …/parts` lists what finite.chat holds. Each part is
//!   re-read from the new stream and skipped when its size and SHA-256
//!   match; a part that differs is sent again in its place.
//! - **Stale attempts.** finite.chat takes parts only for the stage its
//!   current command names, while it stages: any other is refused
//!   (403 or 409), and the run stops.
//! - **One run at a time.** A run holds a lock on its old agent from its
//!   first call to its complete, so two runs never interleave their parts.
//! - **Only decided bytes leave.** A part is sent only once the scanner has
//!   decided every byte in it ([`Scanner::decided`]). A header still
//!   arriving at a part's end holds that part back until the next part
//!   completes it. From the central directory on, which the scanner doesn't
//!   read, parts wait until the directory lists exactly the entries that
//!   streamed past. So a forged directory signature carries nothing
//!   unread out, wherever it falls. Then `complete` makes the zip whole and
//!   writes `manifest.json` last.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use finite_mover_host::simplex::OWNER_ENTRY as SIMPLEX_ENTRY;
use finite_mover_host::stage::SUMMARY_ENTRY;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::brain_access::{
    BrainAccess, BrainAccessError, NoBrainAccess, RestrictedBrain, brain_folders_in_entries,
    brain_ids_in_entries, filter_staged_folders, reader_ids, resolve_readers,
};
use crate::sink::{Completed, Part, SinkError, StageSink};
use crate::zip_scan::{ScanError, Scanned, Scanner};
use crate::zip_tail::{self, Tail, TailError};

pub const MANIFEST_FORMAT: &str = "finite-stage/1";
/// The design's layout name for a finite.computer agent's tree.
pub const LAYOUT: &str = "finite-computer";
/// R2's least part, every part but the last (fragment's `PART_MIN_BYTES`).
pub const PART_BYTES_MIN: usize = 5 * 1024 * 1024;
/// Every part but the last has this size (R2 requires equal parts). It is
/// fragment's `PART_MAX_BYTES`, under a request's body limit.
pub const PART_BYTES: usize = 64 * 1024 * 1024;
/// R2's limit; 640 GiB of 64 MiB parts (fragment's `PARTS_MAX`).
pub const PARTS_MAX: u32 = 10_000;
/// How much of the stream's end is kept to read its central directory:
/// about 300,000 entries.
pub const TAIL_BYTES: usize = 64 * 1024 * 1024;
/// The longest old agent id (fragment's `OLD_ID_MAX_BYTES`; Core's
/// project ids are 28 bytes).
const OLD_MAX: usize = 64;
/// `manifest.json` is read whole: at most this, and at most this many
/// `left` lines (fragment's `MANIFEST_MAX_BYTES`, `MANIFEST_LEFT_MAX`).
pub const MANIFEST_MAX_BYTES: usize = 256 * 1024;
pub const MANIFEST_LEFT_MAX: usize = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// The person said yes.
    P1,
    /// Archived at the cutoff.
    P2,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::P1 => "p1",
            Phase::P2 => "p2",
        }
    }
}

/// Which stage: one attempt at one old agent, in one phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageTarget {
    phase: Phase,
    old: String,
    attempt: u32,
}

impl StageTarget {
    pub fn new(phase: Phase, old: &str, attempt: u32) -> Result<Self, StageError> {
        let valid = !old.is_empty()
            && old.len() <= OLD_MAX
            && old
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            && attempt >= 1;
        if !valid {
            return Err(StageError::InvalidTarget);
        }
        Ok(Self {
            phase,
            old: old.to_string(),
            attempt,
        })
    }

    /// fragment's `stage_id`: `<old>.<phase>.<attempt>`.
    pub fn stage_id(&self) -> String {
        format!("{}.{}.{}", self.old, self.phase.as_str(), self.attempt)
    }
}

/// `manifest.json`: what a staged attempt holds. The shape is fragment's
/// `fragment_proto::migrations::Manifest`, which the platform and the
/// importer read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// `finite-stage/1`.
    pub format: String,
    pub old: String,
    pub phase: Phase,
    pub attempt: u32,
    /// How the zip's tree is laid out, for the importer.
    pub layout: String,
    pub zip_bytes: u64,
    /// The zip's SHA-256, hex.
    pub zip_sha256: String,
    /// The staged files' bytes, uncompressed, and how many there are: the
    /// zip's entries but its summary.
    pub bytes: u64,
    pub files: u64,
    /// What stayed behind, largest first, at most `MANIFEST_LEFT_MAX`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left: Vec<LeftBehind>,
    /// Files left behind past the list, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_more: Option<u64>,
    /// The zip carries its owner's SimpleX chat (`.finite-stage/simplex/`):
    /// finite.chat makes their comped seat always-on, which SimpleX needs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub simplex: bool,
    /// Restricted folders in organization Brains staged here (FIN-902),
    /// read from the old Brain database on lat-2. Omitted when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted_folders: Vec<RestrictedBrain>,
}

/// One path that stayed behind: a file, or a directory that stayed whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftBehind {
    pub path: String,
    pub bytes: u64,
    /// The classifier's class: `secret`, `cache` or `runtime`.
    pub why: String,
}

#[derive(Debug, thiserror::Error)]
pub enum StageError {
    #[error("a stage target is a phase, an old agent id of [A-Za-z0-9_-] and an attempt from 1")]
    InvalidTarget,
    /// A refusal of this stage (403, 409) or a failed call: the parts
    /// finite.chat took are kept for a resume.
    #[error(transparent)]
    Sink(#[from] SinkError),
    #[error("reading the stage stream failed; the parts sent are kept for a resume: {0}")]
    Read(io::Error),
    #[error("the stage stream is empty")]
    Empty,
    #[error("the stage is larger than {PARTS_MAX} parts")]
    TooLarge,
    #[error("the stage was refused whole: {path} is a secret path")]
    Refused { path: String },
    #[error("the stage was refused whole: {path} holds a credential-shaped string")]
    RefusedText { path: String },
    #[error("the stage was refused whole: {path} is not a safe name")]
    UnsafeName { path: String },
    #[error("the stage is not a stage the mover can check: {0}")]
    Malformed(ScanError),
    #[error("the stage is not a stage the mover can check: {0}")]
    Unreadable(#[from] TailError),
    #[error("the stage's central directory does not list the entries streamed")]
    DirectoryMismatch,
    #[error("the stage has no summary entry")]
    NoSummary,
    #[error("finite.chat completed {got} bytes; the stream was {sent}")]
    CompletedMismatch { sent: u64, got: u64 },
    #[error("another run is staging this old agent")]
    Busy,
    #[error("the stage lock could not be taken: {0}")]
    Lock(io::Error),
    #[error("could not read Brain folder permissions: {0}")]
    BrainAccess(String),
}

impl From<BrainAccessError> for StageError {
    fn from(error: BrainAccessError) -> Self {
        StageError::BrainAccess(error.to_string())
    }
}

impl From<ScanError> for StageError {
    fn from(error: ScanError) -> Self {
        match error {
            ScanError::Secret(path) => StageError::Refused { path },
            ScanError::SecretText(path) => StageError::RefusedText { path },
            ScanError::Unsafe(path) => StageError::UnsafeName { path },
            other => StageError::Malformed(other),
        }
    }
}

/// Send `stream` to finite.chat as `target`'s stage, in parts of
/// `part_bytes`, and complete it with its manifest. Returns the manifest
/// and finite.chat's answer, whose `manifest_sha256` the `staged` report
/// names.
///
/// `locks` is a directory only the mover writes, on the one host it runs
/// on: a run holds `<phase>-<old>.lock` there until it returns, and a
/// second run of the same old agent meanwhile is `Busy`.
pub fn upload_stage(
    sink: &impl StageSink,
    target: &StageTarget,
    stream: impl Read,
    part_bytes: usize,
    locks: &Path,
) -> Result<(Manifest, Completed), StageError> {
    upload_stage_with_progress(sink, target, stream, part_bytes, locks, &mut |_, _| {})
}

/// `upload_stage`, telling `progress` the bytes and entries read so far
/// after each part: Migrations holds a stage that makes no progress for 30
/// minutes, so a long upload says so as it goes.
pub fn upload_stage_with_progress(
    sink: &impl StageSink,
    target: &StageTarget,
    stream: impl Read,
    part_bytes: usize,
    locks: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(Manifest, Completed), StageError> {
    upload_stage_with_brain_access(
        sink,
        target,
        stream,
        part_bytes,
        locks,
        progress,
        &NoBrainAccess,
        &|_| Ok(std::collections::BTreeMap::new()),
    )
}

/// Resolves user IDs from finite-brain's `folder_access` to normalized emails.
pub type EmailResolver<'a> =
    &'a dyn Fn(&[String]) -> Result<std::collections::BTreeMap<String, String>, String>;

/// `upload_stage_with_progress`, enriching `manifest.json` with restricted
/// organization Brain folder metadata from `brain_access` and reader emails
/// from `resolve_emails` (FIN-902).
#[allow(clippy::too_many_arguments)]
pub fn upload_stage_with_brain_access(
    sink: &impl StageSink,
    target: &StageTarget,
    stream: impl Read,
    part_bytes: usize,
    locks: &Path,
    progress: &mut dyn FnMut(u64, u64),
    brain_access: &dyn BrainAccess,
    resolve_emails: EmailResolver<'_>,
) -> Result<(Manifest, Completed), StageError> {
    assert!(
        (PART_BYTES_MIN..=PART_BYTES).contains(&part_bytes),
        "parts are 5 to 64 MiB"
    );
    let _held = lock(locks, target)?;
    let stage = target.stage_id();
    let (sent, summary) = send_parts(sink, &stage, stream, part_bytes, progress)?;
    let mut restricted_folders = if summary.brains.is_empty() {
        Vec::new()
    } else {
        let mut folders = brain_access.restricted(&summary.brains)?;
        filter_staged_folders(&mut folders, &summary.brain_folders);
        folders
    };
    let uids = reader_ids(&restricted_folders);
    if !uids.is_empty() {
        let emails = resolve_emails(&uids).map_err(StageError::BrainAccess)?;
        resolve_readers(&mut restricted_folders, &emails);
    }
    let mut manifest = Manifest {
        format: MANIFEST_FORMAT.to_string(),
        old: target.old.clone(),
        phase: target.phase,
        attempt: target.attempt,
        layout: LAYOUT.to_string(),
        zip_bytes: sent.tail.total(),
        zip_sha256: sent.sha256.clone(),
        bytes: summary.bytes,
        files: summary.files,
        left: summary.left,
        left_more: (summary.left_more > 0).then_some(summary.left_more),
        simplex: summary.simplex,
        restricted_folders,
    };
    fit_manifest(&mut manifest, summary.left_files);
    let completed = sink.complete(&stage, &manifest)?;
    if completed.zip_bytes != manifest.zip_bytes {
        return Err(StageError::CompletedMismatch {
            sent: manifest.zip_bytes,
            got: completed.zip_bytes,
        });
    }
    Ok((manifest, completed))
}

/// Keep the manifest's JSON within `MANIFEST_MAX_BYTES`: the smallest
/// `left` lines move into `left_more` until it fits. `left_files` is each
/// line's file count.
fn fit_manifest(manifest: &mut Manifest, mut left_files: Vec<u64>) {
    while serde_json::to_vec(manifest)
        .expect("a manifest serializes")
        .len()
        > MANIFEST_MAX_BYTES
    {
        if manifest.left.pop().is_none() {
            return;
        }
        let more = left_files.pop().unwrap_or(1);
        manifest.left_more = Some(manifest.left_more.unwrap_or(0) + more);
    }
}

/// The old agent's lock, held while the returned file is open.
fn lock(locks: &Path, target: &StageTarget) -> Result<File, StageError> {
    let path = locks.join(format!("{}-{}.lock", target.phase.as_str(), target.old));
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(StageError::Lock)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(StageError::Busy),
        Err(std::fs::TryLockError::Error(error)) => Err(StageError::Lock(error)),
    }
}

struct Sent {
    scanned: Vec<Scanned>,
    tail: Tail,
    sha256: String,
}

/// Send the stream's parts, in order, each once the scanner has decided
/// every byte in it, and check the stage. Parts still waiting when the
/// stream ends go only once the directory lists exactly the entries that
/// streamed past.
fn send_parts(
    sink: &impl StageSink,
    stage: &str,
    mut stream: impl Read,
    part_bytes: usize,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(Sent, CheckedSummary), StageError> {
    let taken: BTreeMap<u32, Part> = sink
        .parts(stage)?
        .into_iter()
        .map(|part| (part.n, part))
        .collect();
    // Parts read but not yet decided: (n, where the part ends, its bytes).
    let mut waiting: VecDeque<(u32, u64, Vec<u8>)> = VecDeque::new();
    let mut waiting_bytes = 0usize;
    let mut read = 0u64;
    let mut scanner = Scanner::default();
    let mut tail = Tail::new(TAIL_BYTES);
    let mut hash = Sha256::new();
    let mut chunk = vec![0; part_bytes];
    let mut filled = read_full(&mut stream, &mut chunk).map_err(StageError::Read)?;
    if filled == 0 {
        return Err(StageError::Empty);
    }
    let mut n = 1u32;
    loop {
        if n > PARTS_MAX {
            return Err(StageError::TooLarge);
        }
        let body = &chunk[..filled];
        // Every name this part holds or begins is checked before it goes.
        scanner.feed(body)?;
        tail.push(body);
        hash.update(body);
        read += filled as u64;
        progress(read, scanner.entries() as u64);
        let decided = scanner.decided();
        if waiting.is_empty() && decided >= read {
            send_part(sink, stage, &taken, n, body)?;
        } else {
            waiting_bytes += filled;
            if waiting_bytes > TAIL_BYTES + part_bytes {
                return Err(TailError::OutOfReach.into());
            }
            waiting.push_back((n, read, body.to_vec()));
            while waiting.front().is_some_and(|(_, end, _)| *end <= decided) {
                let (n, _, body) = waiting.pop_front().expect("a waiting part");
                waiting_bytes -= body.len();
                send_part(sink, stage, &taken, n, &body)?;
            }
        }
        if filled < part_bytes {
            break;
        }
        filled = read_full(&mut stream, &mut chunk).map_err(StageError::Read)?;
        if filled == 0 {
            break;
        }
        n += 1;
    }
    let (scanned, _directory) = scanner.finish()?;
    let sent = Sent {
        scanned,
        tail,
        sha256: hex::encode(hash.finalize()),
    };
    let summary = check(&sent)?;
    for (n, _, body) in waiting {
        send_part(sink, stage, &taken, n, &body)?;
    }
    Ok((sent, summary))
}

/// Send part `n` unless finite.chat already holds these exact bytes, and
/// check its answer.
fn send_part(
    sink: &impl StageSink,
    stage: &str,
    taken: &BTreeMap<u32, Part>,
    n: u32,
    body: &[u8],
) -> Result<(), StageError> {
    let sha256 = hex::encode(Sha256::digest(body));
    let bytes = body.len() as u64;
    let same = taken
        .get(&n)
        .is_some_and(|part| part.bytes == bytes && part.sha256.eq_ignore_ascii_case(&sha256));
    if same {
        return Ok(());
    }
    let answer = sink.put_part(stage, n, body, &sha256)?;
    if answer.n != n || answer.bytes != bytes || !answer.sha256.eq_ignore_ascii_case(&sha256) {
        return Err(SinkError::Unreadable {
            operation: "put part",
        }
        .into());
    }
    Ok(())
}

fn read_full(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

struct CheckedSummary {
    files: u64,
    bytes: u64,
    left: Vec<LeftBehind>,
    left_files: Vec<u64>,
    left_more: u64,
    simplex: bool,
    brains: Vec<String>,
    brain_folders: BTreeMap<String, BTreeSet<String>>,
}

/// The end: the central directory lists exactly what streamed past (every
/// name of which was checked before it went), and the summary is read.
fn check(sent: &Sent) -> Result<CheckedSummary, StageError> {
    let entries = zip_tail::entries(&sent.tail)?;
    let listed: Vec<Scanned> = entries
        .iter()
        .map(|entry| Scanned {
            name: entry.name.clone(),
            offset: entry.offset,
            size: entry.size,
            crc: entry.crc,
        })
        .collect();
    if listed != sent.scanned {
        return Err(StageError::DirectoryMismatch);
    }
    let summary = entries
        .iter()
        .find(|entry| entry.name == SUMMARY_ENTRY)
        .ok_or(StageError::NoSummary)?;
    let bytes = entries
        .iter()
        .filter(|entry| entry.name != SUMMARY_ENTRY)
        .map(|entry| entry.size)
        .sum();
    let host: HostSummary = serde_json::from_slice(zip_tail::data(&sent.tail, summary)?)
        .map_err(|_| StageError::NoSummary)?;
    let listed = host.left.len().min(MANIFEST_LEFT_MAX);
    let left_more = host.left_more.files
        + host.left[listed..]
            .iter()
            .map(|line| line.files)
            .sum::<u64>();
    let (left, left_files) = host
        .left
        .into_iter()
        .take(listed)
        .map(|line| {
            let behind = LeftBehind {
                path: line.path,
                bytes: line.bytes,
                why: line.class,
            };
            (behind, line.files)
        })
        .unzip();
    Ok(CheckedSummary {
        files: entries.len() as u64 - 1,
        bytes,
        left,
        left_files,
        left_more,
        simplex: entries.iter().any(|entry| entry.name == SIMPLEX_ENTRY),
        brains: brain_ids_in_entries(&entries),
        brain_folders: brain_folders_in_entries(&entries),
    })
}

/// The parts of `finite-mover-host`'s summary the manifest carries.
#[derive(Deserialize)]
struct HostSummary {
    left: Vec<HostLeft>,
    left_more: HostTally,
}

#[derive(Deserialize)]
struct HostLeft {
    path: String,
    class: String,
    files: u64,
    bytes: u64,
}

#[derive(Deserialize)]
struct HostTally {
    files: u64,
}

#[cfg(test)]
mod tests;
