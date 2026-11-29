//! Log locations and `ArchDesk.exe --collect-logs [out.zip]`.
//!
//! Where a process logs: the service and the helper (SYSTEM) next to the
//! service data (`%ProgramData%\ArchDesk`); a portable copy next to its exe;
//! everything else (installed copy in Program Files, notifier agent,
//! answer-call window, per-user installs) in
//! `%LOCALAPPDATA%\ArchDesk\logs\<process>.log`, never in Program Files.
//! The collector bundles every log it can read (secrets redacted: keys,
//! tokens, tickets, passwords) plus a diagnostics.txt into a plain zip.

use std::path::{Path, PathBuf};

/// Which process a log belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proc {
    Window,
    AnswerCall,
    Agent,
    Cli,
    Service,
    Helper,
}

impl Proc {
    pub fn name(self) -> &'static str {
        match self {
            Proc::Window => "window",
            Proc::AnswerCall => "answer-call",
            Proc::Agent => "agent",
            Proc::Cli => "cli",
            Proc::Service => "service",
            Proc::Helper => "helper",
        }
    }
}

/// `%LOCALAPPDATA%\ArchDesk\logs`.
pub fn user_logs() -> PathBuf {
    crate::ui::agent::local_dir().join("logs")
}

/// The log file of `proc`. `data_dir` = this run's data directory,
/// `portable` = it is a portable folder (not an installed copy).
pub fn log_path(proc: Proc, data_dir: &Path, portable: bool, user_logs: &Path) -> PathBuf {
    match proc {
        Proc::Service => data_dir.join("ArchDesk-service.log"),
        Proc::Helper => data_dir.join("ArchDesk-helper.log"),
        Proc::Window if portable => data_dir.join(archdesk_config::paths::LOG_FILE),
        p if portable => data_dir.join(format!("ArchDesk-{}.log", p.name())),
        p => user_logs.join(format!("{}.log", p.name())),
    }
}

/// The data dir is the installed copy (its config next to the exe in
/// Program Files): logs must not go there.
pub fn is_installed_dir(dir: &Path) -> bool {
    let dir = dir.to_string_lossy().to_ascii_lowercase();
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .any(|p| !p.is_empty() && dir.starts_with(&p.to_ascii_lowercase()))
}

/// Log lines with secrets masked (diag::redact plus base64-like runs, which
/// covers relay tickets, bind keys, resume tokens).
pub fn redact(line: &str) -> String {
    let base = crate::diag::redact(line);
    let mut out = String::with_capacity(base.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        let letters = run.chars().filter(char::is_ascii_alphabetic).count();
        let digits = run.chars().filter(char::is_ascii_digit).count();
        if run.len() >= 32 && letters > 0 && digits > 0 {
            out.push_str("<redacted>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '_' | '-') {
            run.push(ch);
        } else {
            flush(&mut run, &mut out);
            out.push(ch);
        }
    }
    flush(&mut run, &mut out);
    crate::diag::mask_values(out, &["ticket", "bind_key", "resume_token"])
}

// ------------------------------------------------------------- tiny zip

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for b in data {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// A stored (uncompressed) zip of `(name, bytes)`.
pub fn zip(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let crc = crc32(data);
        let off = out.len() as u32;
        let n = name.as_bytes();
        let len = data.len() as u32;
        let mut h = Vec::with_capacity(30 + n.len());
        h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        h.extend_from_slice(&20u16.to_le_bytes()); // version needed
        h.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        h.extend_from_slice(&0u16.to_le_bytes()); // stored
        h.extend_from_slice(&[0, 0, 0x21, 0]); // time / date (1980-01-01)
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&len.to_le_bytes());
        h.extend_from_slice(&len.to_le_bytes());
        h.extend_from_slice(&(n.len() as u16).to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        h.extend_from_slice(n);
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&h[4..30]);
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(n);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Every log this account can read, newest first per folder.
pub fn candidate_logs(data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![
        user_logs(),
        data_dir.to_path_buf(),
        crate::ui::agent::local_dir(),
    ];
    #[cfg(windows)]
    {
        dirs.push(crate::service_win::data_dir());
        dirs.push(crate::service_win::public_dir());
    }
    let mut v = Vec::new();
    for d in dirs {
        if let Ok(r) = std::fs::read_dir(&d) {
            for e in r.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                let wanted = name.ends_with(".log")
                    || name.contains(".log.")
                    || name.ends_with("status.txt");
                if wanted && p.is_file() && !v.contains(&p) {
                    v.push(p);
                }
            }
        }
    }
    v
}

/// `--collect-logs`: writes the zip, returns what it contains.
pub fn collect(out: &Path, data_dir: &Path, diagnostics: String) -> Result<Vec<String>, String> {
    let mut files = Vec::new();
    let mut names = Vec::new();
    for (i, p) in candidate_logs(data_dir).into_iter().enumerate() {
        let Ok(bytes) = std::fs::read(&p) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let clean: String = text.lines().map(|l| redact(l) + "\n").collect();
        let base = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = format!("{i:02}-{base}");
        names.push(format!("{name} <- {}", p.display()));
        files.push((name, clean.into_bytes()));
    }
    let crash = crate::crash::dir_of(data_dir);
    let reports: Vec<String> = std::fs::read_dir(&crash)
        .map(|r| {
            r.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let mut diag = diagnostics;
    diag.push_str(&format!(
        "\n[crash reports in {}]\n{}\n\n[files]\n{}\n",
        crash.display(),
        if reports.is_empty() {
            "(none)".to_owned()
        } else {
            reports.join("\n")
        },
        names.join("\n")
    ));
    let diag: String = diag.lines().map(|l| redact(l) + "\n").collect();
    files.push(("diagnostics.txt".into(), diag.into_bytes()));
    std::fs::write(out, zip(&files)).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_never_go_to_an_installed_copy() {
        let users = Path::new("C:\\Users\\a\\AppData\\Local\\ArchDesk\\logs");
        let pf = Path::new("C:\\Program Files\\ArchDesk");
        assert_eq!(
            log_path(Proc::Window, pf, false, users),
            users.join("window.log")
        );
        assert_eq!(
            log_path(Proc::AnswerCall, pf, false, users),
            users.join("answer-call.log")
        );
        assert_eq!(
            log_path(Proc::Agent, pf, false, users),
            users.join("agent.log")
        );
        let portable = Path::new("C:\\AD");
        assert_eq!(
            log_path(Proc::Window, portable, true, users),
            portable.join("ArchDesk.log")
        );
        assert_eq!(
            log_path(Proc::Agent, portable, true, users),
            portable.join("ArchDesk-agent.log")
        );
        let sd = Path::new("C:\\ProgramData\\ArchDesk");
        assert_eq!(
            log_path(Proc::Service, sd, false, users),
            sd.join("ArchDesk-service.log")
        );
        assert_eq!(
            log_path(Proc::Helper, sd, false, users),
            sd.join("ArchDesk-helper.log")
        );
    }

    #[test]
    fn collected_logs_hide_secrets() {
        let cases = [
            "login password=hunter2hunter2 ok",
            "ticket=QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo0NTY3ODkw rest",
            "key 0123456789abcdef0123456789abcdef0123",
            "resume_token: Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MDEyMzQ1Ng==",
            "token=abc.def.ghi",
        ];
        for c in cases {
            let r = redact(c);
            for secret in [
                "hunter2",
                "QUJDREVG",
                "0123456789abcdef0123",
                "Zm9vYmFy",
                "abc.def",
            ] {
                assert!(!r.contains(secret), "{c} -> {r}");
            }
        }
        // Ordinary lines stay readable.
        let plain = "2026-10-23 INFO [calls] call summary duration_s=93 node=NL moves=0";
        assert_eq!(redact(plain), plain);
    }

    #[test]
    fn every_occurrence_of_a_key_is_masked() {
        // Two values of the same key on one line (short, so only the key rule hides them).
        let r = redact("ticket=AAAA1111 then ticket=BBBB2222 end");
        assert!(!r.contains("AAAA1111") && !r.contains("BBBB2222"), "{r}");
        assert_eq!(r, "ticket=*** then ticket=*** end");
        // Two different keys on one line.
        let r = redact("bind_key=KKKK3333, resume_token: RRRR4444 ok");
        assert!(!r.contains("KKKK3333") && !r.contains("RRRR4444"), "{r}");
        // diag::redact names, too: password and token both masked.
        let r = redact("password=Pw111 token=Tk222 password=Pw333");
        for secret in ["Pw111", "Tk222", "Pw333"] {
            assert!(!r.contains(secret), "{r}");
        }
    }

    #[test]
    fn zip_is_readable() {
        let z = zip(&[
            ("a.txt".into(), b"hello".to_vec()),
            ("b.log".into(), vec![1, 2, 3]),
        ]);
        assert_eq!(&z[..4], &[0x50, 0x4b, 3, 4]);
        // End of central directory: 2 entries.
        let eocd = z.len() - 22;
        assert_eq!(&z[eocd..eocd + 4], &[0x50, 0x4b, 5, 6]);
        assert_eq!(u16::from_le_bytes([z[eocd + 10], z[eocd + 11]]), 2);
        assert_eq!(crc32(b"hello"), 0x3610_a686);
    }
}
