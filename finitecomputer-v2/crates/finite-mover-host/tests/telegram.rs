//! Sealing Telegram on the old agent during a move (FIN-484): once the
//! bot's token has been handed off to finite.chat, `stream --stage <id>
//! --seal-telegram` turns Telegram off on the old agent (`config.yaml`
//! `gateway.platforms.telegram.enabled: false`, and any active
//! `TELEGRAM_BOT_TOKEN=` line in `.env` renamed to
//! `FINITE_MOVED_TELEGRAM_BOT_TOKEN=`) so restarting the old agent cannot
//! take the bot's webhook back.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::PathBuf;

use finite_mover_host::command::{parse, run};
use finite_mover_host::notice::{self, NoticeId};
use finite_mover_host::stage::SUMMARY_ENTRY;
use finite_mover_host::tree::{DurableId, Tree as HostTree};
use serde_json::{Value, json};
use zip::ZipArchive;

const ID: &str = "runtime_tg";
const STAGE: &str = "proj_tg.p1.1";
const CONFIG: &str = "agent/hermes-home/config.yaml";
const ENV: &str = "agent/hermes-home/.env";
const TOKEN: &str = "123456789:abcdefghijklmnopqrstuvwxyzABCDEFGH";

const CONFIG_TRICKY: &str = "# Hermes, by finite-agentd\n\
model:\n  default: \"off\"\n\
timezone: \"yes\"\n\
agent:\n  personality: 'on'\n\
gateway:\n  platforms:\n    simplex:\n      enabled: true\n    telegram:\n      enabled: true   # connected\n      token: '123456789:abcdefghijklmnopqrstuvwxyzABCDEFGH'\n      extra:\n        notes: |\n          enabled: true\n";

struct Fixture {
    _dir: tempfile::TempDir,
    work_root: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work_root = dir.path().to_path_buf();
        let root = work_root.join("kata").join(ID);
        std::fs::create_dir_all(&root).unwrap();
        let this = Self {
            _dir: dir,
            work_root,
            root,
        };
        this.write("agent/hermes-home/SOUL.md", b"hello\n");
        this
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn read(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.root.join(rel)).unwrap()
    }

    fn stream(&self, seal_telegram: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let words = if seal_telegram {
            format!("stream {ID} --stage {STAGE} --seal-telegram")
        } else {
            format!("stream {ID} --stage {STAGE}")
        };
        run(
            &self.work_root,
            parse(words.split_ascii_whitespace()).unwrap(),
            &mut out,
        )
        .unwrap();
        out
    }

    fn secrets(&self) -> Value {
        let mut out = Vec::new();
        run(
            &self.work_root,
            parse(["secrets", ID, "telegram_bot_token"]).unwrap(),
            &mut out,
        )
        .unwrap();
        serde_json::from_slice(&out).unwrap()
    }
}

fn entries(zip: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(zip)).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        out.insert(entry.name().to_owned(), bytes);
    }
    out
}

/// Goal: `--seal-telegram` flips `gateway.platforms.telegram.enabled` to
/// `false` while keeping every other YAML token, comment, quote, SimpleX
/// setting, and the bot token itself intact; `config.public.yaml` staged in
/// the same run still reflects the pre-seal `enabled: true`; retries can
/// still read the token via `secrets`; `owner-telegram-notice` refuses once
/// sealed; and a second `--seal-telegram` run is an idempotent no-op.
#[test]
fn seal_telegram_turns_off_config_yaml_and_is_idempotent() {
    use std::os::unix::fs::MetadataExt;

    let tree = Fixture::new();
    tree.write(CONFIG, CONFIG_TRICKY.as_bytes());
    tree.write(
        "agent/hermes-home/platforms/pairing/telegram-approved.json",
        br#"{"42": {"user_name": "Owner", "approved_at": 1}}"#,
    );

    let first = entries(&tree.stream(true));
    let summary: Value = serde_json::from_slice(&first[SUMMARY_ENTRY]).unwrap();
    assert_eq!(summary["telegram_sealed"], true);
    // The staged sanitized copy was built before the seal ran.
    let public_cfg = std::str::from_utf8(&first["agent/hermes-home/config.public.yaml"]).unwrap();
    assert!(public_cfg.contains("enabled: true"), "{public_cfg}");

    // Only `gateway.platforms.telegram.enabled` changed: quotes, comments,
    // multiline `notes`, `simplex.enabled`, and `token` all stayed intact.
    let after = String::from_utf8(tree.read(CONFIG)).unwrap();
    let expected = CONFIG_TRICKY.replacen(
        "telegram:\n      enabled: true",
        "telegram:\n      enabled: false",
        1,
    );
    assert_eq!(after, expected);

    // Retries can still hand off the token from `config.yaml`.
    assert_eq!(
        tree.secrets()["items"],
        json!([{"kind": "telegram_bot_token", "value": TOKEN}])
    );

    // Owner notice refuses a sealed Telegram (enabled: false).
    let log = tempfile::tempdir().unwrap();
    let host_tree = HostTree::open(&tree.work_root, DurableId::parse(ID).unwrap()).unwrap();
    let answer = notice::send(
        &host_tree,
        log.path(),
        "http://127.0.0.1:1",
        &NoticeId::parse("after-seal").unwrap(),
        "hello",
        100,
    )
    .unwrap();
    assert_eq!(answer.result, notice::Outcome::NoTelegram);

    // Replay: a second seal does not rewrite `config.yaml` again.
    let ino = std::fs::metadata(tree.root.join(CONFIG)).unwrap().ino();
    let second = entries(&tree.stream(true));
    let summary2: Value = serde_json::from_slice(&second[SUMMARY_ENTRY]).unwrap();
    assert_eq!(summary2["telegram_sealed"], true);
    assert_eq!(
        std::fs::metadata(tree.root.join(CONFIG)).unwrap().ino(),
        ino
    );
}

/// Goal: legacy agents that configured `TELEGRAM_BOT_TOKEN` in `.env` have
/// that key renamed to `FINITE_MOVED_TELEGRAM_BOT_TOKEN` so Hermes cannot
/// start Telegram on restart, while `secrets` still reads it for retries and
/// `owner-telegram-notice` treats it as disconnected.
#[test]
fn seal_telegram_renames_legacy_dotenv_token_and_keeps_retries_working() {
    use std::os::unix::fs::MetadataExt;

    let tree = Fixture::new();
    let env_before = format!(
        "# keep comment\nOPENROUTER_API_KEY=sk-or-v1-keep\n# TELEGRAM_BOT_TOKEN=commented\nMY_TELEGRAM_BOT_TOKEN=unrelated\nexport TELEGRAM_BOT_TOKEN='{TOKEN}'\n"
    );
    tree.write(ENV, env_before.as_bytes());
    tree.write(
        "agent/hermes-home/platforms/pairing/telegram-approved.json",
        br#"{"42": {"user_name": "Owner", "approved_at": 1}}"#,
    );

    let stage = entries(&tree.stream(true));
    let summary: Value = serde_json::from_slice(&stage[SUMMARY_ENTRY]).unwrap();
    assert_eq!(summary["telegram_sealed"], true);

    let env_after = String::from_utf8(tree.read(ENV)).unwrap();
    let env_expected = env_before.replace(
        &format!("export TELEGRAM_BOT_TOKEN='{TOKEN}'"),
        &format!("export FINITE_MOVED_TELEGRAM_BOT_TOKEN='{TOKEN}'"),
    );
    assert_eq!(env_after, env_expected);

    // Retries still find the sealed token via `secrets`.
    assert_eq!(
        tree.secrets()["items"],
        json!([{"kind": "telegram_bot_token", "value": TOKEN}])
    );

    // Owner notice does not send using a sealed `.env` token.
    let log = tempfile::tempdir().unwrap();
    let host_tree = HostTree::open(&tree.work_root, DurableId::parse(ID).unwrap()).unwrap();
    let answer = notice::send(
        &host_tree,
        log.path(),
        "http://127.0.0.1:1",
        &NoticeId::parse("after-env-seal").unwrap(),
        "hello",
        100,
    )
    .unwrap();
    assert_eq!(answer.result, notice::Outcome::NoTelegram);

    // Replay: idempotent, does not rewrite `.env`.
    let ino = std::fs::metadata(tree.root.join(ENV)).unwrap().ino();
    let _ = tree.stream(true);
    assert_eq!(std::fs::metadata(tree.root.join(ENV)).unwrap().ino(), ino);
}

/// Invalid / no-op: without `--seal-telegram`, neither `config.yaml` nor
/// `.env` is touched and `telegram_sealed` is omitted from the summary.
#[test]
fn without_flag_telegram_is_untouched() {
    let tree = Fixture::new();
    tree.write(CONFIG, CONFIG_TRICKY.as_bytes());
    let env_before = format!("TELEGRAM_BOT_TOKEN={TOKEN}\n");
    tree.write(ENV, env_before.as_bytes());

    let stage = entries(&tree.stream(false));
    let summary: Value = serde_json::from_slice(&stage[SUMMARY_ENTRY]).unwrap();
    assert!(summary.get("telegram_sealed").is_none(), "{summary}");
    assert_eq!(tree.read(CONFIG), CONFIG_TRICKY.as_bytes());
    assert_eq!(tree.read(ENV), env_before.as_bytes());
}
