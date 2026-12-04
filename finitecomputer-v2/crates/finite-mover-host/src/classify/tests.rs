use super::*;

fn of(path: &str) -> (Class, Why) {
    let parts: Vec<&[u8]> = path.split('/').map(str::as_bytes).collect();
    let verdict = classify(&parts, EntryKind::File, None);
    (verdict.class, verdict.why)
}

fn depth(path: &str) -> usize {
    let parts: Vec<&[u8]> = path.split('/').map(str::as_bytes).collect();
    classify(&parts, EntryKind::File, None).depth
}

/// Every secret path the design lists (FIN-463 §4), and each rule's
/// neighbours.
#[test]
fn every_secret_path_is_secret() {
    let cases = [
        ("agent/identity/identity.json", Why::NostrIdentity),
        ("agent/identity/.identity.json.tmp.42", Why::NostrIdentity),
        ("agent/hermes-home/.env", Why::HermesEnv),
        ("agent/hermes-home/config.yaml", Why::HermesConfig),
        ("agent/hermes-home/config.yaml.bak", Why::HermesConfig),
        ("agent/hermes-home/.config.yaml.tmp", Why::HermesConfig),
        ("agent/agentd/agentd.sqlite3", Why::Agentd),
        ("agent/agentd/agentd.sqlite3-wal", Why::Agentd),
        ("agent/agentd/google-workspace.json", Why::Agentd),
        ("agent/agentd/status.json", Why::Agentd),
        (
            "workspace/bots/pairing/telegram-approved.json",
            Why::Pairing,
        ),
        ("agent/client.sqlite3", Why::ChatClientStore),
        ("agent/client.sqlite3-wal", Why::ChatClientStore),
        ("agent/client.sqlite3.writer-lease", Why::ChatClientStore),
        (
            "agent/hermes-home/google_token.json",
            Why::GoogleCredentials,
        ),
        (
            "agent/hermes-home/google_client_secret.json",
            Why::GoogleCredentials,
        ),
        (
            "agent/hermes-home/google_oauth_pending.json",
            Why::GoogleCredentials,
        ),
        ("workspace/old/google_token.json", Why::GoogleCredentials),
        (
            "agent/hermes-home/gws/credentials.json",
            Why::GoogleWorkspaceCli,
        ),
        ("agent/simplex/identity_chat.db", Why::Simplex),
        ("agent/simplex/address.json", Why::Simplex),
        (
            "agent/hermes-home/pairing/telegram-approved.json",
            Why::Pairing,
        ),
        (
            "agent/hermes-home/pairing/telegram-pending.json",
            Why::Pairing,
        ),
        (
            "agent/hermes-home/platforms/pairing/simplex-approved.json",
            Why::Pairing,
        ),
        ("workspace/app/.env", Why::CredentialName),
        ("workspace/app/.env.local", Why::CredentialName),
        ("workspace/app/prod.env", Why::CredentialName),
        ("workspace/app/.envrc", Why::CredentialName),
        ("agent/hermes-home/auth.json", Why::CredentialName),
        ("workspace/.git-credentials", Why::CredentialName),
        ("workspace/git-credentials", Why::CredentialName),
        ("workspace/.netrc", Why::CredentialName),
        ("workspace/.npmrc", Why::CredentialName),
        ("workspace/.pypirc", Why::CredentialName),
        ("workspace/.pgpass", Why::CredentialName),
        ("workspace/keys/id_rsa", Why::CredentialName),
        ("workspace/keys/id_ed25519", Why::CredentialName),
        ("workspace/keys/id_ecdsa", Why::CredentialName),
        ("workspace/tls/server.pem", Why::CredentialName),
        ("workspace/tls/server.KEY", Why::CredentialName),
        ("workspace/tls/cert.p12", Why::CredentialName),
        ("workspace/tls/cert.pfx", Why::CredentialName),
        ("workspace/app/release.keystore", Why::CredentialName),
        (
            "workspace/gcp/client_secret_1234.apps.json",
            Why::CredentialName,
        ),
        (
            "workspace/gcp/service-account-prod.json",
            Why::CredentialName,
        ),
        ("workspace/gcp/Service_Account.json", Why::CredentialName),
        ("workspace/gcp/serviceaccount.json", Why::CredentialName),
        ("workspace/gcp/credentials.json", Why::CredentialName),
        ("workspace/gcp/token.json", Why::CredentialName),
        ("workspace/k8s/secrets.yaml", Why::CredentialName),
        ("workspace/k8s/secrets.yml", Why::CredentialName),
        ("workspace/k8s/secrets.json", Why::CredentialName),
        ("workspace/some/identity.json", Why::CredentialName),
        ("workspace/.ssh/config", Why::CredentialName),
        ("workspace/.ssh/known_hosts", Why::CredentialName),
        ("workspace/.aws/config", Why::CredentialName),
        ("workspace/.gnupg/pubring.kbx", Why::CredentialName),
        // Secret rules come before the cache rule.
        ("workspace/app/node_modules/pkg/.env", Why::CredentialName),
        ("agent/hermes-home/skills/x/.env", Why::CredentialName),
    ];
    for (path, why) in cases {
        assert_eq!(of(path), (Class::Secret, why), "{path}");
    }
}

#[test]
fn history_is_the_allow_listed_hermes_home() {
    for path in [
        "agent/hermes-home/state.db",
        "agent/hermes-home/state.db-wal",
        "agent/hermes-home/state.db-shm",
        "agent/hermes-home/memory_store.db",
        "agent/hermes-home/memory_store.db-wal",
        "agent/hermes-home/SOUL.md",
        "agent/hermes-home/memories/MEMORY.md",
        "agent/hermes-home/memories/USER.md",
        "agent/hermes-home/skills/notes/SKILL.md",
        "agent/hermes-home/cron/jobs.json",
        "agent/hermes-home/cron/output/job/2026.md",
        "agent/hermes-home/scripts/fetch.py",
        "agent/managed-skills/finite/current/productivity/x/SKILL.md",
    ] {
        assert_eq!(of(path), (Class::History, Why::History), "{path}");
    }
}

#[test]
fn the_runtime_is_everything_else() {
    for path in [
        "agent/hermes-home/state.dbx",
        "agent/hermes-home/state.db.bak",
        "agent/hermes-home/logs/gateway.log",
        "agent/hermes-home/sessions/s.json",
        "agent/hermes-home/gateway.pid",
        "agent/hermes-home/memories",
        "agent/hermes-home/skills",
        "agent/managed-skills/finite/.sync.lock",
        "agent/managed-skills/finite/.skills-sync-x/baseline/SKILL.md",
        "agent/managed-skills/other/current/x.md",
        "agent/exports/agent.zip",
        "agent/fbrain/sync-locks/a",
        "agent/allowed-users",
        "migration/old.tar",
        ".finite-durable-state-root-migration.json",
        "workspace",
    ] {
        assert_eq!(of(path), (Class::Runtime, Why::Runtime), "{path}");
    }
    assert_eq!(
        of("agent/hermes-home/config.public.yaml"),
        (Class::Runtime, Why::ReplacedByCopy)
    );
    for (path, why, decided) in [
        ("workspace/.config/gh/hosts.yml", Why::HiddenFolder, 2),
        ("workspace/app/.docker/config.json", Why::HiddenFolder, 3),
        (
            "workspace/finite-export/finite-export-agent.zip",
            Why::EarlierExport,
            2,
        ),
        ("workspace/project-backup.zip", Why::Archive, 2),
        ("workspace/backups/site.tar.gz", Why::Archive, 3),
        ("workspace/backups/BACKUP.ZIP", Why::Archive, 3),
        ("workspace/installers/app.dmg", Why::Archive, 3),
        ("workspace/dist-pkg/lib.whl", Why::Archive, 3),
    ] {
        assert_eq!(of(path), (Class::Runtime, why), "{path}");
        assert_eq!(depth(path), decided, "{path}");
    }
    // Secret and cache rules still take precedence over archive rules, and
    // non-workspace files (sites, history databases) are unaffected.
    assert_eq!(
        of("workspace/.ssh/keys.zip"),
        (Class::Secret, Why::CredentialName)
    );
    assert_eq!(
        of("workspace/app/node_modules/pkg/a.tgz"),
        (Class::Cache, Why::CacheDir)
    );
    assert_eq!(
        of("workspace/.config/backup.zip"),
        (Class::Runtime, Why::HiddenFolder)
    );
    assert_eq!(of("sites/garden/download.zip"), (Class::Work, Why::Site));
    assert_eq!(
        of("agent/hermes-home/state.db"),
        (Class::History, Why::History)
    );
    assert_eq!(
        of("agent/hermes-home/memory_store.db"),
        (Class::History, Why::History)
    );
    // Hidden files stay: a `.gitignore` tells the import what to leave.
    assert_eq!(
        of("workspace/app/.gitignore"),
        (Class::Work, Why::Workspace)
    );
    assert_eq!(
        of("workspace/notes/pairing/notes.md"),
        (Class::Work, Why::Workspace)
    );
}

#[test]
fn work_is_the_workspace_less_caches() {
    for path in [
        "workspace/notes.md",
        "workspace/photos/2026/a.jpg",
        "workspace/app/build/out.js",
    ] {
        assert_eq!(of(path), (Class::Work, Why::Workspace), "{path}");
    }
    assert_eq!(of("sites/garden/index.html"), (Class::Work, Why::Site));
    assert_eq!(of("sites/garden.json"), (Class::Runtime, Why::Runtime));
    assert_eq!(of("sites/garden/.git/HEAD"), (Class::Cache, Why::CacheDir));
    for path in [
        "workspace/app/node_modules/pkg/index.js",
        "workspace/app/.git/HEAD",
        "workspace/py/.venv/bin/python3",
        "workspace/py/__pycache__/a.pyc",
        "workspace/.cache/pip/x",
        "workspace/finitebrain/b1/.finitebrain/encrypted-sync/x",
        "agent/hermes-home/skills/x/node_modules/y.js",
    ] {
        assert_eq!(of(path), (Class::Cache, Why::CacheDir), "{path}");
    }
    // A file named like a cache directory is not a directory.
    assert_eq!(of("workspace/notes/.cache"), (Class::Work, Why::Workspace));
}

/// The chat attachment store comes whole, as the person's own files
/// (FIN-789): a secret's name in it is still secret, and the folder
/// itself, or a file beside it, is the runtime's.
#[test]
fn the_chat_attachment_store_is_work() {
    let sha = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae";
    for name in ["report.docx", "voice_note.ogg", "a.b", "tmp.pdf"] {
        let path = format!("agent/attachments/{sha}/{name}");
        assert_eq!(of(&path), (Class::Work, Why::ChatAttachment), "{path}");
        assert_eq!(depth(&path), 2, "{path}");
    }
    assert_eq!(
        of("agent/attachments/loose.pdf"),
        (Class::Work, Why::ChatAttachment)
    );
    for (name, why) in [
        (".env", Why::CredentialName),
        ("server.key", Why::CredentialName),
        ("google_token.json", Why::GoogleCredentials),
        // as the client keeps `.env`, `.npmrc`, `.env.local`: dots trimmed
        ("env", Why::CredentialName),
        ("npmrc", Why::CredentialName),
        ("env.local", Why::CredentialName),
    ] {
        let path = format!("agent/attachments/{sha}/{name}");
        assert_eq!(of(&path), (Class::Secret, why), "{path}");
    }
    assert_eq!(
        of(&format!("agent/attachments/{sha}/.ssh/config")).0,
        Class::Secret
    );
    assert_eq!(
        of(&format!("agent/attachments/{sha}/node_modules/x.js")),
        (Class::Cache, Why::CacheDir)
    );
    // a write the client never finished: its name may hide what it is
    for name in [".client.p12.tmp", "client.tmp", ".report.docx.tmp"] {
        let path = format!("agent/attachments/{sha}/{name}");
        assert_eq!(of(&path), (Class::Runtime, Why::PartialWrite), "{path}");
        assert_eq!(depth(&path), 4, "{path}");
    }
    // a name the client may have cut: its extension may be gone
    let cut = format!("{}.p", "a".repeat(124));
    for name in [cut.as_str(), &"b".repeat(120)] {
        let path = format!("agent/attachments/{sha}/{name}");
        assert_eq!(of(&path), (Class::Runtime, Why::CutName), "{path}");
    }
    let path = format!("agent/attachments/{sha}/{}.pdf", "c".repeat(115));
    assert_eq!(of(&path), (Class::Work, Why::ChatAttachment), "{path}");
    // a name with its dot back is a secret's only in the store
    assert_eq!(of("workspace/notes/env"), (Class::Work, Why::Workspace));
    assert_eq!(of("agent/attachments"), (Class::Runtime, Why::Runtime));
    assert_eq!(of("agent/attachments.json"), (Class::Runtime, Why::Runtime));
}

#[test]
fn links_and_odd_names_stay_behind_and_every_brain_is_work() {
    let parts: Vec<&[u8]> = vec![b"workspace", b"link"];
    let link = classify(&parts, EntryKind::Other, None);
    assert_eq!((link.class, link.why), (Class::Runtime, Why::NotAFile));

    // Whoever owns it: a brain's pages are the workspace's.
    assert_eq!(
        of("workspace/finitebrain/b1/page.md"),
        (Class::Work, Why::Workspace)
    );
    assert_eq!(
        of("workspace/finitebrain/b1/.finitebrain/brain-directory.json"),
        (Class::Cache, Why::CacheDir)
    );

    for name in [&b"bad\xffname"[..], b"new\nline", b"back\\slash"] {
        let parts: Vec<&[u8]> = vec![b"workspace", name, b"x.md"];
        let verdict = classify(&parts, EntryKind::File, None);
        assert_eq!(
            (verdict.class, verdict.why, verdict.depth),
            (Class::Runtime, Why::UncarriedName, 2)
        );
    }
}

#[test]
fn build_output_is_cache_where_the_walk_found_it() {
    let parts: Vec<&[u8]> = vec![b"workspace", b"app", b"dist", b"bundle.js"];
    let scope = Some(3);
    let verdict = classify(&parts, EntryKind::File, scope);
    assert_eq!(
        (verdict.class, verdict.why, verdict.depth),
        (Class::Cache, Why::BuildOutput, 3)
    );
    // Secrets still come first.
    let parts: Vec<&[u8]> = vec![b"workspace", b"app", b"dist", b".env"];
    assert_eq!(
        classify(&parts, EntryKind::File, scope).class,
        Class::Secret
    );
    assert!(
        project_file(b"package.json") && project_file(b"App.csproj") && !project_file(b"notes.md")
    );
}

#[test]
fn a_verdict_names_the_directory_that_decided_it() {
    assert_eq!(depth("workspace/app/node_modules/a/b/c.js"), 3);
    assert_eq!(depth("agent/hermes-home/logs/a/b.log"), 3);
    assert_eq!(depth("agent/simplex/a/b.db"), 2);
    assert_eq!(depth("migration/a/b"), 1);
    assert_eq!(depth("workspace/app/.env"), 3);
    assert_eq!(depth("agent/fbrain/x/y"), 2);
}
