//! `archdesk-server [--config <file>] [--check-config] [--version]`

use std::path::PathBuf;
use std::process::ExitCode;

use archdesk_server::{ServerConfig, run, shutdown_signal};
use tracing_subscriber::filter::LevelFilter;

fn usage() -> &'static str {
    "usage: archdesk-server [--config <archdesk-server.toml>] [--relay-only] [--check-config] [--version] [--gen-node-secret [key id]]\n\
     admin (server stopped, root): --admin-rebind-id <ID> --to-key <ed25519 hex> [--to-x25519 <hex>] [--force] [--yes]\n\
     \x20                              --admin-add-device --to-key <ed25519 hex> --to-x25519 <hex>\n\
     anti-abuse (root; live while the server runs): --admin-abuse-list\n\
     \x20                              --admin-ban <key> [--ttl-secs N (0 = permanent, default 86400)] [--reason <text>]\n\
     \x20                              --admin-unban <key> | --admin-allow <key> [--reason <text>] | --admin-unallow <key>\n\
     \x20                              keys: hw:<64 hex> | ip:<address> | net:<address>/<prefix>\n\
     alerts: --alerts-test (sends one Telegram test message with the [alerts] config)\n\
     env overrides: ARCHDESK_LISTEN, ARCHDESK_LOG_LEVEL, ARCHDESK_MAX_CONNECTIONS, ARCHDESK_WORKER_THREADS, ARCHDESK_DATABASE"
}

fn level(s: &str) -> LevelFilter {
    s.parse().unwrap_or(LevelFilter::INFO)
}

/// Audit A3: a config with relay-node secrets must not be readable by every
/// local user (the primary runs on a shared host).
#[cfg(unix)]
fn warn_if_secrets_readable(path: &std::path::Path, cfg: &ServerConfig) {
    use std::os::unix::fs::PermissionsExt;
    if !cfg.has_secrets() {
        return;
    }
    if let Ok(m) = std::fs::metadata(path)
        && m.permissions().mode() & 0o007 != 0
    {
        eprintln!(
            "WARNING: {} holds relay-node secrets and is readable by other users; run: chmod 0640 {} && chgrp archdesk {} (then rotate the node secrets)",
            path.display(),
            path.display(),
            path.display()
        );
    }
}

/// `--alerts-test`: one message through the configured `[alerts]` (the
/// token never appears in the output).
fn alerts_test_cmd(cfg: &ServerConfig) -> ExitCode {
    if !cfg.alerts.enabled() {
        eprintln!("[alerts] telegram_chat_id is empty: alerts are disabled");
        return ExitCode::from(2);
    }
    let label = if cfg.node.name.trim().is_empty() {
        "main"
    } else {
        cfg.node.name.as_str()
    };
    let sender = match archdesk_server::alerts::Sender::new(&cfg.alerts, label) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime init failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let text = archdesk_server::alerts::Event::Test.text();
    match rt.block_on(sender.deliver(&text)) {
        Ok(()) => {
            println!("test message sent");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("not sent: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let mut config_path: Option<PathBuf> = None;
    let mut check_only = false;
    let mut relay_only = false;
    // --admin-rebind-id <ID> --to-key <hex> [--to-x25519 <hex>] [--force] [--yes]
    let mut rebind: Option<String> = None;
    let (mut to_key, mut to_x): (Option<String>, Option<String>) = (None, None);
    let (mut force, mut yes) = (false, false);
    let mut add_device = false;
    // Anti-abuse admin: (verb, key), --ttl-secs, --reason; --admin-abuse-list; --alerts-test.
    let mut abuse_op: Option<(&'static str, String)> = None;
    let mut ttl_secs: u64 = 86_400;
    let mut reason = String::new();
    let (mut abuse_list, mut alerts_test) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" => match args.next() {
                Some(p) => config_path = Some(PathBuf::from(p)),
                None => {
                    eprintln!("--config needs a path\n{}", usage());
                    return ExitCode::from(2);
                }
            },
            "--check-config" => check_only = true,
            "--admin-rebind-id" => rebind = args.next(),
            "--admin-add-device" => add_device = true,
            "--to-key" => to_key = args.next(),
            "--to-x25519" => to_x = args.next(),
            "--force" => force = true,
            "--yes" => yes = true,
            "--relay-only" => relay_only = true,
            v @ ("--admin-ban" | "--admin-unban" | "--admin-allow" | "--admin-unallow") => {
                let verb = match v {
                    "--admin-ban" => "ban",
                    "--admin-unban" => "unban",
                    "--admin-allow" => "allow",
                    _ => "unallow",
                };
                let Some(k) = args.next() else {
                    eprintln!("{v} needs a key\n{}", usage());
                    return ExitCode::from(2);
                };
                abuse_op = Some((verb, k));
            }
            "--ttl-secs" => match args.next().and_then(|s| s.parse().ok()) {
                Some(s) => ttl_secs = s,
                None => {
                    eprintln!("--ttl-secs needs a number of seconds\n{}", usage());
                    return ExitCode::from(2);
                }
            },
            "--reason" => reason = args.next().unwrap_or_default(),
            "--admin-abuse-list" => abuse_list = true,
            "--alerts-test" => alerts_test = true,
            "--gen-node-secret" => {
                // A fresh shared secret for one relay node: the same line goes
                // into the node's [node] secrets and the primary's [[nodes]].
                let kid = args.next().and_then(|k| k.parse::<u8>().ok()).unwrap_or(1);
                let mut b = [0u8; 32];
                if getrandom::fill(&mut b).is_err() {
                    eprintln!("OS random generator unavailable");
                    return ExitCode::FAILURE;
                }
                let hex = archdesk_proto::nodes::secret_hex(&b);
                println!("# relay node (/etc/archdesk/relay.toml), [node]:");
                println!("secrets = [\"{kid}:{hex}\"]");
                println!("# primary (archdesk-server.toml), the matching [[nodes]] entry:");
                println!("key_id = {kid}");
                println!("secret = \"{hex}\"");
                return ExitCode::SUCCESS;
            }
            "--version" | "-V" => {
                println!(
                    "archdesk-server {} (protocol {})",
                    archdesk_server::SERVER_VERSION,
                    archdesk_proto::PROTO_VERSION
                );
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument {other}\n{}", usage());
                return ExitCode::from(2);
            }
        }
    }

    let cfg = match ServerConfig::load(config_path.as_deref()) {
        Ok(mut c) => {
            if relay_only {
                c.role = "relay".into();
                if let Err(e) = c.validate() {
                    eprintln!("configuration error: {e}");
                    return ExitCode::from(2);
                }
            }
            c
        }
        Err(e) => {
            eprintln!("configuration error: {e}");
            return ExitCode::from(2);
        }
    };
    #[cfg(unix)]
    if let Some(p) = config_path.as_deref() {
        warn_if_secrets_readable(p, &cfg);
    }
    let who = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".into());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    if add_device {
        let (Some(key), Some(x)) = (to_key.as_deref(), to_x.as_deref()) else {
            eprintln!(
                "--admin-add-device needs --to-key <hex> and --to-x25519 <hex>\n{}",
                usage()
            );
            return ExitCode::from(2);
        };
        return match archdesk_server::admin::add_device(&cfg.database, key, x, &who, now_ms) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("refused: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(id) = rebind {
        let Some(key) = to_key else {
            eprintln!("--admin-rebind-id needs --to-key <hex>\n{}", usage());
            return ExitCode::from(2);
        };
        let a = archdesk_server::admin::RebindArgs {
            id: &id,
            to_key: &key,
            to_x25519: to_x.as_deref(),
            force,
            yes,
            who: &who,
            now_ms,
        };
        return match archdesk_server::admin::rebind(&cfg.database, &a) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("refused: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some((verb, key)) = abuse_op {
        let key: archdesk_server::abuse::Key = match key.parse() {
            Ok(k) => k,
            Err(e) => {
                eprintln!("bad key {key}: {e}\n{}", usage());
                return ExitCode::from(2);
            }
        };
        use archdesk_server::admin::AbuseCmd;
        let cmd = match verb {
            "ban" => AbuseCmd::Ban {
                key,
                secs: ttl_secs,
                reason: if reason.is_empty() {
                    "admin".into()
                } else {
                    reason.clone()
                },
            },
            "unban" => AbuseCmd::Unban(key),
            "allow" => AbuseCmd::Allow {
                key,
                note: reason.clone(),
            },
            _ => AbuseCmd::Unallow(key),
        };
        return match archdesk_server::admin::abuse_cmd(&cfg.database, &cmd, &who, now_ms) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("refused: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if abuse_list {
        return match archdesk_server::admin::abuse_list(&cfg.database, now_ms) {
            Ok(s) => {
                print!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    if alerts_test {
        return alerts_test_cmd(&cfg);
    }
    // Audit finding #2: proxy headers only with a usable shared secret.
    if let Err(e) = cfg.proxy_secret() {
        eprintln!("configuration error: {e}");
        return ExitCode::from(2);
    }
    // Audit finding #9: configured alerts need a readable, non-empty token
    // file; the server refuses to start (and --check-config fails) otherwise.
    if let Err(e) = archdesk_server::alerts::Alerts::check(&cfg.alerts) {
        eprintln!("configuration error: {e}");
        return ExitCode::from(2);
    }
    if check_only {
        println!("configuration OK");
        return ExitCode::SUCCESS;
    }

    // Under systemd stdout goes to journald, which timestamps lines itself.
    let under_journald = std::env::var_os("JOURNAL_STREAM").is_some();
    let sub = tracing_subscriber::fmt()
        .with_max_level(level(&cfg.log_level))
        .with_target(false);
    let init = if under_journald {
        sub.without_time().try_init()
    } else {
        sub.try_init()
    };
    if let Err(e) = init {
        eprintln!("logging init failed: {e}");
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cfg.worker_threads)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime init failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    if cfg.relay_only() {
        return match rt.block_on(archdesk_server::run_relay_node(cfg, shutdown_signal())) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("relay node failed: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let result = rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
        tracing::info!(
            version = archdesk_server::SERVER_VERSION,
            proto = %archdesk_proto::PROTO_VERSION,
            "archdesk-server starting"
        );
        run(cfg, listener, shutdown_signal()).await
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "server failed");
            eprintln!("server failed: {e}");
            ExitCode::FAILURE
        }
    }
}
