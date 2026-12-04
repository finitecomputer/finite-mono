//! The stage's pure parts. Uploads, resumes, stale attempts and refusals
//! run against a fake finite.chat in `tests/finite_chat.rs`.

use super::*;

#[test]
fn a_long_left_list_is_cut_to_fit_the_manifest() {
    let mut manifest = Manifest {
        format: MANIFEST_FORMAT.to_string(),
        old: "proj_old1".to_string(),
        phase: Phase::P1,
        attempt: 1,
        layout: LAYOUT.to_string(),
        zip_bytes: 1,
        zip_sha256: String::new(),
        bytes: 1,
        files: 1,
        left: (0..MANIFEST_LEFT_MAX)
            .map(|index| LeftBehind {
                path: format!("workspace/{}/{index}", "deep/".repeat(80)),
                bytes: 1,
                why: "runtime".to_string(),
            })
            .collect(),
        left_more: Some(5),
        simplex: false,
        restricted_folders: Vec::new(),
    };
    fit_manifest(&mut manifest, vec![3; MANIFEST_LEFT_MAX]);
    let body = serde_json::to_vec(&manifest).unwrap();
    assert!(body.len() <= MANIFEST_MAX_BYTES);
    let cut = MANIFEST_LEFT_MAX - manifest.left.len();
    assert!(cut > 0);
    assert_eq!(manifest.left_more, Some(5 + 3 * cut as u64));
}

#[test]
fn nothing_left_behind_has_no_left_fields() {
    let manifest = Manifest {
        format: MANIFEST_FORMAT.to_string(),
        old: "proj_old1".to_string(),
        phase: Phase::P2,
        attempt: 2,
        layout: LAYOUT.to_string(),
        zip_bytes: 1,
        zip_sha256: "00".to_string(),
        bytes: 1,
        files: 1,
        left: Vec::new(),
        left_more: None,
        simplex: false,
        restricted_folders: Vec::new(),
    };
    assert_eq!(
        serde_json::to_value(&manifest).unwrap(),
        serde_json::json!({
            "format": "finite-stage/1", "old": "proj_old1", "phase": "p2", "attempt": 2,
            "layout": "finite-computer", "zip_bytes": 1, "zip_sha256": "00",
            "bytes": 1, "files": 1,
        })
    );
}

#[test]
fn targets_are_validated() {
    assert!(StageTarget::new(Phase::P1, "proj_1", 1).is_ok());
    let long = "p".repeat(65);
    for (old, attempt) in [
        (long.as_str(), 1),
        ("", 1),
        ("proj/1", 1),
        ("proj.1", 1),
        ("../x", 1),
        ("proj 1", 1),
        ("proj_1", 0),
    ] {
        assert!(
            StageTarget::new(Phase::P1, old, attempt).is_err(),
            "{old} {attempt}"
        );
    }
    assert_eq!(
        StageTarget::new(Phase::P2, "proj_1", 3).unwrap().stage_id(),
        "proj_1.p2.3"
    );
}

/// A stage whose central directory renames an entry the tail no longer
/// holds: only the comparison with what streamed past can see it.
#[test]
fn a_directory_that_renames_an_entry_beyond_the_tail_is_refused() {
    use finite_mover_host::zip64::ZipStream;

    let big = vec![7u8; 64 * 1024];
    let summary = br#"{"left":[],"left_more":{"files":0,"bytes":0}}"#;
    let mut stream = ZipStream::new(Vec::new());
    stream
        .entry(
            "workspace/big.bin",
            0o644,
            0,
            big.len() as u64,
            &mut &big[..],
        )
        .unwrap();
    stream
        .entry(
            SUMMARY_ENTRY,
            0o644,
            0,
            summary.len() as u64,
            &mut &summary[..],
        )
        .unwrap();
    let good = stream.finish().unwrap();
    let directory = good.len()
        - good
            .windows(4)
            .rev()
            .position(|window| window == 0x0201_4b50u32.to_le_bytes())
            .unwrap();
    // The last directory record is the summary's; the one before it names
    // the big entry.
    let name = good[..directory]
        .windows(17)
        .rposition(|window| window == b"workspace/big.bin")
        .unwrap();
    let mut renamed = good.clone();
    renamed[name..name + 17].copy_from_slice(b"workspace/big.env");
    let sent = |bytes: &[u8]| {
        let mut scanner = Scanner::default();
        scanner.feed(bytes).unwrap();
        let mut tail = Tail::new(4 * 1024);
        tail.push(bytes);
        Sent {
            scanned: scanner.finish().unwrap().0,
            tail,
            sha256: String::new(),
        }
    };
    assert!(check(&sent(&good)).is_ok());
    assert!(matches!(
        check(&sent(&renamed)),
        Err(StageError::DirectoryMismatch)
    ));
}

/// A finite.chat that takes each part and completes a different size.
struct Lies {
    part_bytes: u64,
}

impl StageSink for Lies {
    fn parts(&self, _: &str) -> Result<Vec<crate::sink::Part>, SinkError> {
        Ok(Vec::new())
    }

    fn put_part(
        &self,
        _: &str,
        n: u32,
        body: &[u8],
        sha256: &str,
    ) -> Result<crate::sink::Part, SinkError> {
        Ok(crate::sink::Part {
            n,
            bytes: self.part_bytes.min(body.len() as u64),
            sha256: sha256.to_string(),
            etag: String::new(),
        })
    }

    fn complete(&self, _: &str, manifest: &Manifest) -> Result<Completed, SinkError> {
        Ok(Completed {
            manifest_sha256: String::new(),
            zip_bytes: manifest.zip_bytes + 1,
        })
    }
}

#[test]
fn an_answer_that_does_not_match_what_was_sent_is_an_error() {
    use finite_mover_host::zip64::ZipStream;

    let summary = br#"{"left":[],"left_more":{"files":0,"bytes":0}}"#;
    let mut stream = ZipStream::new(Vec::new());
    stream
        .entry(
            SUMMARY_ENTRY,
            0o644,
            0,
            summary.len() as u64,
            &mut &summary[..],
        )
        .unwrap();
    let bytes = stream.finish().unwrap();
    let locks = tempfile::tempdir().unwrap();
    let target = StageTarget::new(Phase::P1, "proj_1", 1).unwrap();
    let error = upload_stage(
        &Lies { part_bytes: 1 },
        &target,
        &bytes[..],
        PART_BYTES_MIN,
        locks.path(),
    )
    .unwrap_err();
    assert!(
        matches!(error, StageError::Sink(SinkError::Unreadable { .. })),
        "{error}"
    );
    let error = upload_stage(
        &Lies {
            part_bytes: u64::MAX,
        },
        &target,
        &bytes[..],
        PART_BYTES_MIN,
        locks.path(),
    )
    .unwrap_err();
    assert!(
        matches!(error, StageError::CompletedMismatch { .. }),
        "{error}"
    );
}

/// A finite.chat that takes each part whole and keeps the manifest.
#[derive(Default)]
struct Keeps {
    manifest: std::sync::Mutex<Option<Manifest>>,
}

impl StageSink for Keeps {
    fn parts(&self, _: &str) -> Result<Vec<crate::sink::Part>, SinkError> {
        Ok(Vec::new())
    }

    fn put_part(
        &self,
        _: &str,
        n: u32,
        body: &[u8],
        sha256: &str,
    ) -> Result<crate::sink::Part, SinkError> {
        Ok(crate::sink::Part {
            n,
            bytes: body.len() as u64,
            sha256: sha256.to_string(),
            etag: String::new(),
        })
    }

    fn complete(&self, _: &str, manifest: &Manifest) -> Result<Completed, SinkError> {
        *self.manifest.lock().unwrap() = Some(manifest.clone());
        Ok(Completed {
            manifest_sha256: String::new(),
            zip_bytes: manifest.zip_bytes,
        })
    }
}

/// The manifest `upload_stage` completes for a zip of `entries` and the
/// host's summary.
fn manifest_of(entries: &[(&str, &[u8])]) -> Manifest {
    use finite_mover_host::zip64::ZipStream;

    let summary = br#"{"left":[],"left_more":{"files":0,"bytes":0}}"#;
    let mut stream = ZipStream::new(Vec::new());
    for (name, bytes) in entries {
        stream
            .entry(name, 0o644, 0, bytes.len() as u64, &mut &bytes[..])
            .unwrap();
    }
    stream
        .entry(
            SUMMARY_ENTRY,
            0o644,
            0,
            summary.len() as u64,
            &mut &summary[..],
        )
        .unwrap();
    let bytes = stream.finish().unwrap();
    let locks = tempfile::tempdir().unwrap();
    let target = StageTarget::new(Phase::P1, "proj_1", 1).unwrap();
    let sink = Keeps::default();
    upload_stage(&sink, &target, &bytes[..], PART_BYTES_MIN, locks.path()).unwrap();
    sink.manifest.lock().unwrap().take().unwrap()
}

#[test]
fn a_stage_carrying_a_simplex_chat_says_so_in_its_manifest() {
    let carried = manifest_of(&[
        ("workspace/notes.md", b"notes"),
        (".finite-stage/simplex/chat.db", b"SQLite format 3\0"),
        (".finite-stage/simplex/agent.db", b"SQLite format 3\0"),
        (SIMPLEX_ENTRY, br#"{"contact":7}"#),
    ]);
    assert!(carried.simplex);
    assert_eq!(serde_json::to_value(&carried).unwrap()["simplex"], true);
    let without = manifest_of(&[("workspace/notes.md", b"notes")]);
    assert!(!without.simplex);
    assert!(
        serde_json::to_value(&without)
            .unwrap()
            .get("simplex")
            .is_none()
    );
}

#[test]
fn a_stage_with_restricted_org_brain_folders_records_them_in_its_manifest() {
    use crate::brain_access::{RestrictedFolder, SqliteBrainAccess};
    use finite_mover_host::zip64::ZipStream;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("finite-brain.sqlite3");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE brains (id TEXT PRIMARY KEY, kind TEXT NOT NULL);
        CREATE TABLE brain_members (brain_id TEXT NOT NULL, user_id TEXT NOT NULL);
        CREATE TABLE folders (brain_id TEXT NOT NULL, id TEXT NOT NULL, path TEXT NOT NULL, role TEXT NOT NULL, access TEXT NOT NULL);
        CREATE TABLE folder_access (brain_id TEXT NOT NULL, folder_id TEXT NOT NULL, user_id TEXT NOT NULL);
        INSERT INTO brains VALUES ('brain_team', 'organization');
        INSERT INTO brain_members VALUES ('brain_team', 'u1'), ('brain_team', 'u2'), ('brain_team', 'u3');
        INSERT INTO folders VALUES ('brain_team', 'f1', 'General', 'general', 'restricted');
        INSERT INTO folder_access VALUES ('brain_team', 'f1', 'u1'), ('brain_team', 'f1', 'u2'), ('brain_team', 'f1', 'u3');
        INSERT INTO folders VALUES ('brain_team', 'f2', 'Field Notes', 'folder', 'restricted');
        INSERT INTO folder_access VALUES ('brain_team', 'f2', 'u1'), ('brain_team', 'f2', 'u2');
        INSERT INTO folders VALUES ('brain_team', 'f3', 'Board', 'folder', 'admin_only');
        INSERT INTO folder_access VALUES ('brain_team', 'f3', 'u3');
        "#,
    )
    .unwrap();

    let summary = br#"{"left":[],"left_more":{"files":0,"bytes":0}}"#;
    let mut stream = ZipStream::new(Vec::new());
    for (name, bytes) in [
        ("workspace/finitebrain/brain_team.json", b"{}" as &[u8]),
        ("workspace/finitebrain/brain_team/Field Notes/a.md", b"# a"),
        (SUMMARY_ENTRY, summary),
    ] {
        stream
            .entry(name, 0o644, 0, bytes.len() as u64, &mut &bytes[..])
            .unwrap();
    }
    let bytes = stream.finish().unwrap();
    let target = StageTarget::new(Phase::P1, "proj_1", 1).unwrap();
    let sink = Keeps::default();
    let access = SqliteBrainAccess { db: db.clone() };
    let emails = BTreeMap::from([
        ("u1".to_string(), "alice@team.test".to_string()),
        ("u2".to_string(), "bob@team.test".to_string()),
        ("u3".to_string(), "admin@team.test".to_string()),
    ]);
    let asked_uids = std::sync::Mutex::new(Vec::<String>::new());
    upload_stage_with_brain_access(
        &sink,
        &target,
        &bytes[..],
        PART_BYTES_MIN,
        dir.path(),
        &mut |_, _| {},
        &access,
        &|uids| {
            *asked_uids.lock().unwrap() = uids.to_vec();
            Ok(emails.clone())
        },
    )
    .unwrap();
    let manifest = sink.manifest.lock().unwrap().take().unwrap();
    assert_eq!(manifest.restricted_folders.len(), 1);
    assert_eq!(manifest.restricted_folders[0].brain, "brain_team");
    assert_eq!(manifest.restricted_folders[0].members, 3);
    assert_eq!(
        manifest.restricted_folders[0].folders,
        vec![RestrictedFolder {
            path: "Field Notes".into(),
            access: "restricted".into(),
            readers: vec!["alice@team.test".into(), "bob@team.test".into()],
        }]
    );
    assert_eq!(
        *asked_uids.lock().unwrap(),
        vec!["u1".to_string(), "u2".to_string()],
        "un-staged admin_only folder readers are never resolved or leaked"
    );

    // When a staged Brain holds no restricted folders at all (only an un-staged
    // admin_only folder exists in the DB), the Brain is omitted entirely.
    let mut stream2 = ZipStream::new(Vec::new());
    for (name, bytes) in [
        ("workspace/finitebrain/brain_team.json", b"{}" as &[u8]),
        ("workspace/finitebrain/brain_team/General/hi.md", b"# hi"),
        (SUMMARY_ENTRY, summary),
    ] {
        stream2
            .entry(name, 0o644, 0, bytes.len() as u64, &mut &bytes[..])
            .unwrap();
    }
    let bytes2 = stream2.finish().unwrap();
    let target2 = StageTarget::new(Phase::P1, "proj_2", 1).unwrap();
    let sink2 = Keeps::default();
    let access2 = SqliteBrainAccess { db };
    upload_stage_with_brain_access(
        &sink2,
        &target2,
        &bytes2[..],
        PART_BYTES_MIN,
        dir.path(),
        &mut |_, _| {},
        &access2,
        &|_| Ok(emails.clone()),
    )
    .unwrap();
    let manifest2 = sink2.manifest.lock().unwrap().take().unwrap();
    assert!(
        manifest2.restricted_folders.is_empty(),
        "brain with no staged restricted folders must be omitted"
    );
}
