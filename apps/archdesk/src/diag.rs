//! Settings > About > Diagnostics: one text report to paste into a bug
//! report: versions, Windows build, graphics backends + GPU report, relay
//! nodes, network settings, and the log tail, with secrets redacted
//! (long hex strings = keys/tokens/DPAPI blobs, password-like fields).

use std::path::Path;

use archdesk_config::config::ClientConfig;

/// Lines of the log tail in the report.
const LOG_LINES: usize = 80;

/// Masks secrets in one line: hex runs of 24+ characters and the values
/// of `password` / `secret` / `token` / `key` fields.
pub fn redact(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut hex = String::new();
    let flush = |hex: &mut String, out: &mut String| {
        if hex.len() >= 24 {
            out.push_str("<redacted>");
        } else {
            out.push_str(hex);
        }
        hex.clear();
    };
    for ch in line.chars() {
        if ch.is_ascii_hexdigit() {
            hex.push(ch);
        } else {
            flush(&mut hex, &mut out);
            out.push(ch);
        }
    }
    flush(&mut hex, &mut out);
    // key=value / key: value pairs of sensitive names.
    mask_values(out, &["password", "passwd", "secret", "token", "sig="])
}

/// Replaces the value after every occurrence of each `name` (ASCII
/// case-insensitive; `name` is lowercase) with `***`, e.g. `token=abc` and
/// `token: abc` -> `token=***`. Every occurrence in the line, not just the first.
pub(crate) fn mask_values(line: String, names: &[&str]) -> String {
    let mut out = line;
    for name in names {
        let mut from = 0;
        loop {
            // Same byte layout as `out`: ASCII lowercasing keeps offsets.
            let lower = out.to_ascii_lowercase();
            let Some(i) = lower[from..].find(name).map(|i| from + i) else {
                break;
            };
            let start = i + name.len();
            let rest = &out[start..];
            let skip = rest
                .find(|c: char| c != '=' && c != ':' && c != ' ' && c != '"')
                .unwrap_or(rest.len());
            let val_end = rest[skip..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == ',')
                .map_or(rest.len(), |e| skip + e);
            if val_end > skip {
                out = format!("{}{}***{}", &out[..start], &rest[..skip], &rest[val_end..]);
                from = start + skip + "***".len();
            } else {
                from = start;
            }
        }
    }
    out
}

fn os_version() -> String {
    // RtlGetVersion is not affected by the compatibility manifest lies.
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut v = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: valid struct with its size set.
    unsafe { RtlGetVersion(&mut v) };
    format!(
        "Windows {}.{} build {}",
        v.dwMajorVersion, v.dwMinorVersion, v.dwBuildNumber
    )
}

/// The report (also usable from the CLI).
pub fn report(cfg: &ClientConfig, log_file: &Path) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "ArchDesk {} (protocol {})\n{}\n\n",
        env!("CARGO_PKG_VERSION"),
        archdesk_proto::PROTO_VERSION,
        os_version()
    ));
    s.push_str(&format!(
        "[config] server={} p2p={} relay_node={} quality={} fps_max={} codec={} encoder={} ui={} theme={}\n",
        if cfg.server.uses_built_in() {
            "built-in"
        } else if cfg.server.effective_url().is_empty() {
            "(none)"
        } else {
            "set"
        },
        cfg.network.p2p,
        cfg.network.relay_node,
        cfg.media.quality_mode,
        cfg.media.fps_max,
        cfg.media.codec,
        cfg.media.encoder,
        cfg.graphics.ui_renderer,
        cfg.ui.theme
    ));
    s.push_str(&format!(
        "[calls] notifier={} service={} notifier_enabled={} dnd={} tray={}\n",
        crate::ui::agent::notifier_state(),
        if crate::service_win::is_running() {
            "running"
        } else {
            "off"
        },
        cfg.calls.notifier,
        cfg.calls.do_not_disturb,
        cfg.ui.tray
    ));
    s.push_str(&format!("[graphics] {}\n\n", crate::graphics::summary()));
    if let Some(r) = crate::graphics::report_if_ready() {
        s.push_str(&r.text());
        s.push('\n');
    }
    s.push_str("[relay nodes]\n");
    s.push_str(&crate::relay_nodes::table());
    s.push_str("\n[log tail]\n");
    let text = std::fs::read_to_string(log_file).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    for l in &lines[lines.len().saturating_sub(LOG_LINES)..] {
        s.push_str(&redact(l));
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_redacted() {
        let key = "a3f9".repeat(16);
        let l = redact(&format!("pinned key {key} for 123 456 782"));
        assert!(
            !l.contains(&key) && l.contains("<redacted>") && l.contains("123 456 782"),
            "{l}"
        );
        let l = redact("set password=Sup3r-Secret-1 ok");
        assert!(!l.contains("Sup3r-Secret-1") && l.contains("***"), "{l}");
        let l = redact("relay token: abcdef0123456789abcdef0123456789");
        assert!(!l.contains("abcdef0123456789abcdef"), "{l}");
        assert_eq!(redact("fps=60 rtt=12ms"), "fps=60 rtt=12ms");
    }

    #[test]
    fn every_sensitive_value_is_redacted() {
        let r = redact("password=One1 x password=Two2");
        assert_eq!(r, "password=*** x password=***");
        let r = redact("secret: S3cr3t token=Tok3n");
        assert!(!r.contains("S3cr3t") && !r.contains("Tok3n"), "{r}");
    }

    #[test]
    fn report_has_the_sections() {
        let dir = std::env::temp_dir().join(format!("archdesk-diag-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log = dir.join("ArchDesk.log");
        std::fs::write(
            &log,
            format!(
                "line one\npassword=hunter22hunter\nkey {}\n",
                "b".repeat(64)
            ),
        )
        .unwrap();
        let r = report(&ClientConfig::default(), &log);
        for s in [
            "ArchDesk ",
            "Windows ",
            "[config]",
            "[relay nodes]",
            "[log tail]",
            "line one",
        ] {
            assert!(r.contains(s), "{s}");
        }
        assert!(!r.contains("hunter22hunter") && !r.contains(&"b".repeat(64)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
