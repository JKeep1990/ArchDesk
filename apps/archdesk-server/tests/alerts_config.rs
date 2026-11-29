//! Audit #9: a configured `[alerts]` whose bot token file is missing or empty
//! refuses the start (`run`, `run_relay_node`) and fails `--check-config`
//! with an error naming `alerts.telegram_bot_token_file`. Temp files only.

use std::path::{Path, PathBuf};
use std::process::Command;

use archdesk_server::{ServerConfig, run, run_relay_node};
use tokio::net::TcpListener;

/// Test-only value in the bot token shape (not a real token).
const TEST_TOKEN: &str = "123456:test-only-token";

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("archdesk-alerts-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The refused token files: one that does not exist, one empty after trimming.
fn cases(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    let missing = dir.join("missing.token");
    let empty = dir.join("empty.token");
    std::fs::write(&empty, "  \n").unwrap();
    vec![("missing", missing), ("empty", empty)]
}

fn check_config(dir: &Path, token_file: &Path) -> std::process::Output {
    // TOML literal strings: Windows backslashes stay as they are.
    let toml = format!(
        "trust_proxy_headers = false\ndatabase = '{}'\n[alerts]\ntelegram_chat_id = \"-100123\"\ntelegram_bot_token_file = '{}'\n",
        dir.join("db.redb").display(),
        token_file.display()
    );
    let cfg = dir.join("server.toml");
    std::fs::write(&cfg, toml).unwrap();
    Command::new(env!("CARGO_BIN_EXE_archdesk-server"))
        .arg("--config")
        .arg(&cfg)
        .arg("--check-config")
        .env_remove("ARCHDESK_LISTEN")
        .env_remove("ARCHDESK_DATABASE")
        .output()
        .unwrap()
}

#[test]
fn check_config_refuses_missing_or_empty_token_file() {
    let dir = temp_dir("check");
    for (what, token_file) in cases(&dir) {
        let out = check_config(&dir, &token_file);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{what}: {err}");
        assert!(
            err.contains("configuration error: alerts.telegram_bot_token_file"),
            "{what}: {err}"
        );
        assert!(!String::from_utf8_lossy(&out.stdout).contains("configuration OK"));
    }
    // A usable token file passes, and the token is never printed.
    let ok = dir.join("ok.token");
    std::fs::write(&ok, format!("{TEST_TOKEN}\n")).unwrap();
    let out = check_config(&dir, &ok);
    let (o, e) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{e}");
    assert!(o.contains("configuration OK"), "{o}");
    assert!(!o.contains(TEST_TOKEN) && !e.contains(TEST_TOKEN));
    let _ = std::fs::remove_dir_all(&dir);
}

fn alerts_on(cfg: &mut ServerConfig, token_file: &Path) {
    cfg.alerts.telegram_chat_id = "-100123".into();
    cfg.alerts.telegram_bot_token_file = token_file.to_string_lossy().into_owned();
}

#[tokio::test]
async fn server_refuses_to_start_with_missing_or_empty_token_file() {
    let dir = temp_dir("run");
    for (what, token_file) in cases(&dir) {
        let mut cfg = ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: String::new(),
            database: dir.join(format!("{what}.redb")),
            ..ServerConfig::default()
        };
        cfg.relay.udp_listen = String::new();
        alerts_on(&mut cfg, &token_file);
        cfg.validate().unwrap();
        let db = cfg.database.clone();
        let listener = TcpListener::bind(cfg.listen).await.unwrap();
        let e = run(cfg, listener, std::future::pending())
            .await
            .expect_err(what)
            .to_string();
        assert!(
            e.contains("configuration error: alerts.telegram_bot_token_file"),
            "{what}: {e}"
        );
        assert!(!db.exists(), "{what}: refused before the database opens");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_node_refuses_to_start_with_missing_or_empty_token_file() {
    let dir = temp_dir("relay");
    let hex = archdesk_proto::nodes::secret_hex(&[7; 32]);
    for (what, token_file) in cases(&dir) {
        let mut cfg = ServerConfig {
            role: "relay".into(),
            ..ServerConfig::default()
        };
        cfg.node.id = 1;
        cfg.node.secrets = vec![format!("1:{hex}")];
        cfg.relay.udp_listen = "127.0.0.1:0".into();
        cfg.relay.probe_listen = String::new();
        alerts_on(&mut cfg, &token_file);
        cfg.validate().unwrap();
        let e = run_relay_node(cfg, std::future::pending())
            .await
            .expect_err(what)
            .to_string();
        assert!(
            e.contains("configuration error: alerts.telegram_bot_token_file"),
            "{what}: {e}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
