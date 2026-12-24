//! CLI side of unattended access (M5): `--install-service`, `--uninstall-service`,
//! `--service-status`, `--revoke-all`, `--audit`, and the hidden `--service` /
//! `--helper` entry points. Self-elevates through UAC where needed; the
//! elevated child reports back through a result file.

use std::path::Path;
use std::process::ExitCode;

use archdesk_config::config::ClientConfig;
use archdesk_config::paths::DataDir;

use crate::cli::IDENTITY_FILE;
use crate::identity::{self, Identity};
use crate::service_win as svc;
use crate::session_win::{hex, unhex};
use crate::svc_stage as stage;
use crate::unattended;

fn code(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn quote(p: &Path) -> String {
    format!("\"{}\"", p.display())
}

/// Runs `args` elevated (one UAC prompt) and returns the child's result text.
fn elevated(args: &str, result: &Path) -> Result<String, String> {
    let _ = std::fs::remove_file(result);
    let rc = svc::run_elevated(args)?;
    let text = std::fs::read_to_string(result).unwrap_or_default();
    let _ = std::fs::remove_file(result);
    let text = text.trim_end().to_owned();
    if rc == 0 {
        Ok(text)
    } else if text.is_empty() && rc == u32::from(stage::STAGE_REJECTED_EXIT) {
        Err("the elevated step refused the staging folder (owner, permissions or a link were not safe); nothing was installed. See the ArchDesk entry in the Application event log.".into())
    } else if text.is_empty() {
        Err(format!("the elevated step failed (exit code {rc})"))
    } else {
        Err(text)
    }
}

/// Elevated child: writes the result for the parent.
fn finish(r: Result<String, String>, result: &Path) -> Result<ExitCode, String> {
    let ok = r.is_ok();
    let text = r.unwrap_or_else(|e| format!("error: {e}"));
    let _ = std::fs::write(result, &text);
    Ok(code(ok))
}

fn print(r: Result<String, String>) -> Result<ExitCode, String> {
    match r {
        Ok(s) => {
            println!("{s}");
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => Err(e),
    }
}

/// Prepares the service config + identity (machine-scope DPAPI) in `stage`;
/// returns warnings for the user.
fn stage_files(
    data: &DataDir,
    sas: bool,
    stage: &Path,
    reset: bool,
) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let mut cfg = ClientConfig::load_or_create(&data.config_file).map_err(|e| e.to_string())?;
    // Empty `[server] url` in an official build = the built-in server (the
    // service is the same exe and resolves it itself; nothing is written).
    let server = cfg.server.effective_url();
    if server.is_empty() {
        return Err("no signaling server configured ([server] url / Settings)".into());
    }
    let pw = unhex(&cfg.security.permanent_password)
        .and_then(|b| identity::unprotect(&b))
        .filter(|p| !p.is_empty())
        .ok_or("set a permanent password first (Settings > Security or --set-password <pw>, >= 10 chars)")?;
    let ident_path = data.dir.join(IDENTITY_FILE);
    // An installed service keeps its own identity (the elevated step never
    // replaces it); this account's identity only seeds a FIRST install. So an
    // update never creates or registers a new ID here.
    let installed = svc::query().installed;
    let ident = match Identity::load(&ident_path) {
        Ok(Some(i)) => Some(i),
        Ok(None) | Err(_) if installed => {
            notes.push("update: the service keeps its existing ID".into());
            None
        }
        Ok(None) => Some(Identity::load_or_create(&ident_path)?.0),
        Err(e) => return Err(e),
    };
    let mut ident = ident;
    if !installed
        && let Some(i) = ident.as_mut()
        && i.device_id.is_none()
    {
        match crate::signal::ensure_registered(&server, i, &ident_path) {
            Ok(id) => notes.push(format!("registered this PC as {id}")),
            Err(e) => notes.push(format!(
                "warning: not registered yet ({e}); the service will register"
            )),
        }
    }
    if cfg.unattended.allow_password_only {
        notes.push(
            "warning: anyone who knows this PC's ID and the permanent password can connect ([unattended] allow_password_only)."
                .into(),
        );
    } else if unattended::pinned_devices(&cfg) == 0 {
        notes.push(
            "warning: no trusted device with a pinned key yet. Connect once from the controller and tick \"Always allow this device\", then enable again (updates the service)."
                .into(),
        );
    }
    cfg.unattended.allow_sas = sas;
    // `stage` was created by `svc_stage::create_stage` (protected DACL);
    // files written here inherit it.
    if reset {
        std::fs::write(stage.join(identity::RESET_MARKER), b"1").map_err(|e| e.to_string())?;
    }
    identity::set_machine_scope(true);
    let r = (|| {
        cfg.security.permanent_password = hex(&identity::protect(&pw)?);
        cfg.save(&stage.join(archdesk_config::paths::CONFIG_FILE))
            .map_err(|e| e.to_string())?;
        match &ident {
            Some(i) => i.save(&stage.join(IDENTITY_FILE)),
            None => Ok(()),
        }
    })();
    identity::set_machine_scope(false);
    r.map(|()| notes)
}

/// Install or update the service (UAC when not elevated). Used by CLI and Settings.
/// Audit finding #3: the stage lives in the installing user's own
/// `%LOCALAPPDATA%` (not the portable data dir, which may be shared), with a
/// fresh random name and a protected DACL (user, SYSTEM, Administrators);
/// the elevated step gets the user's SID (`--stage-owner`) and checks the
/// folder and every file before it reads them. The stage is always deleted
/// afterwards; a failed delete is logged and reported.
pub fn install_run(data: &DataDir, sas: bool, reset: bool) -> Result<String, String> {
    let sid = stage::current_user_sid()?;
    let st = stage::create_stage(&stage::stage_parent(), &sid)?;
    let r = stage_files(data, sas, &st, reset).and_then(|notes| {
        let out = if svc::is_elevated() {
            stage::VerifiedStage::open(&st, &sid).and_then(|v| svc::install_from_stage(&v))
        } else {
            elevated(
                &format!(
                    "--install-service --stage {} --stage-owner {sid}",
                    quote(&st)
                ),
                &st.join("result.txt"),
            )
        }?;
        Ok(notes
            .into_iter()
            .chain([out])
            .collect::<Vec<_>>()
            .join("\n"))
    });
    match stage::remove_stage(&st) {
        Ok(()) => r,
        Err(e) => {
            tracing::error!(error = %e, "staging folder (encrypted service secrets) not deleted");
            let w = format!(
                "warning: the staging folder could not be deleted ({e}); it holds encrypted service secrets: delete it by hand"
            );
            match r {
                Ok(s) => Ok(format!("{s}\n{w}")),
                Err(s) => Err(format!("{s}\n{w}")),
            }
        }
    }
}

/// Elevated child: checks the stage before anything is read; a rejected
/// stage gets no result file (it is not trusted) and exit code
/// [`stage::STAGE_REJECTED_EXIT`].
fn install_staged(st: &Path, owner: Option<&str>) -> Result<ExitCode, String> {
    let checked = owner
        .ok_or_else(|| "--stage needs --stage-owner <SID>".to_owned())
        .and_then(|sid| stage::VerifiedStage::open(st, sid));
    match checked {
        Ok(v) => {
            let result = v.child("result.txt");
            finish(svc::install_from_stage(&v), &result)
        }
        Err(e) => {
            tracing::error!(error = %e, "install-service: staging folder rejected");
            svc::event_log(&format!(
                "ArchDesk install refused: staging folder rejected: {e}"
            ));
            eprintln!("error: staging folder rejected: {e}");
            Ok(ExitCode::from(stage::STAGE_REJECTED_EXIT))
        }
    }
}

pub fn install(
    data: &DataDir,
    sas: bool,
    stage: Option<&Path>,
    reset: bool,
    stage_owner: Option<&str>,
) -> Result<ExitCode, String> {
    match stage {
        Some(st) => install_staged(st, stage_owner),
        None => {
            println!("installing the service (UAC prompt)...");
            print(install_run(data, sas, reset))
        }
    }
}

fn temp_result(what: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("archdesk-{what}-{}.txt", std::process::id()))
}

pub fn uninstall_run() -> Result<String, String> {
    if svc::is_elevated() {
        return svc::uninstall();
    }
    let r = temp_result("uninstall");
    elevated(&format!("--uninstall-service --result {}", quote(&r)), &r)
}

pub fn uninstall(result: Option<&Path>) -> Result<ExitCode, String> {
    match result {
        Some(r) => finish(svc::uninstall(), r),
        None => print(uninstall_run()),
    }
}

/// Stop the service and set it to manual start, keeping it installed (UAC
/// when not elevated). Settings > Security toggle off.
pub fn stop_run() -> Result<String, String> {
    if svc::is_elevated() {
        return svc::stop_service();
    }
    let r = temp_result("stop");
    elevated(&format!("--stop-service --result {}", quote(&r)), &r)
}

pub fn stop(result: Option<&Path>) -> Result<ExitCode, String> {
    match result {
        Some(r) => finish(svc::stop_service(), r),
        None => print(stop_run()),
    }
}

fn revoke_service() -> Result<String, String> {
    svc::revoke_all_service().map(|n| format!("service: {n} trusted device(s) revoked"))
}

/// Revoke all trusted devices: the user's list and, if installed, the service's (UAC).
pub fn revoke_run(data: &DataDir) -> Result<String, String> {
    let mut cfg = ClientConfig::load_or_create(&data.config_file).map_err(|e| e.to_string())?;
    let n = unattended::revoke_all(&mut cfg);
    cfg.save(&data.config_file).map_err(|e| e.to_string())?;
    unattended::Audit::new(data.dir.join(unattended::AUDIT_FILE)).write(
        &unattended::AuditEntry::new(
            0,
            "service",
            "",
            &format!("all trusted devices revoked ({n})"),
        ),
    );
    let mine = format!(
        "{n} trusted device(s) removed from {}",
        data.config_file.display()
    );
    if !svc::query().installed {
        return Ok(mine);
    }
    let s = if svc::is_elevated() {
        revoke_service()?
    } else {
        let r = temp_result("revoke");
        elevated(&format!("--revoke-all --result {}", quote(&r)), &r)?
    };
    Ok(format!("{mine}\n{s}"))
}

pub fn revoke_all(data: &DataDir, result: Option<&Path>) -> Result<ExitCode, String> {
    match result {
        Some(r) => finish(revoke_service(), r),
        None => print(revoke_run(data)),
    }
}
/// Localized service state word.
fn state_word(s: &str) -> &'static str {
    use crate::strings::{S, tr};
    tr(match s {
        "running" => S::SvcStateRunning,
        "stopped" => S::SvcStateStopped,
        "starting" => S::SvcStateStarting,
        "stopping" => S::SvcStateStopping,
        _ => S::SvcStateUnknown,
    })
}

/// Human-readable status lines (CLI and Settings), in the UI language.
pub fn status_text() -> String {
    use crate::strings::{S, tr, trf};
    let q = svc::query();
    if !q.installed {
        return tr(S::SvcStatusNotInstalled).into();
    }
    let mut s = trf(S::SvcStatusLine, &[svc::SERVICE_NAME, state_word(&q.state)]);
    s.push('\n');
    s += &trf(S::SvcImage, &[&q.image]);
    s.push('\n');
    let exe = svc::installed_exe();
    if !exe.exists() {
        s += &trf(S::SvcMissing, &[&exe.display().to_string()]);
        s.push('\n');
    } else if let (Ok(a), Ok(b)) = (
        std::fs::metadata(&exe),
        std::env::current_exe().and_then(std::fs::metadata),
    ) && a.len() != b.len()
    {
        s += tr(S::SvcDiffers);
        s.push('\n');
    }
    for (k, v) in svc::read_public_status() {
        if !v.is_empty() {
            s += &format!("{k}: {v}\n");
        }
    }
    // Who shows call invitations in this session (window / agent / none).
    s += &format!(
        "notifier (this session): {}\n",
        crate::ui::agent::notifier_state()
    );
    s += &format!("{}\n", crate::ui::agent::login_status());
    // The installed copy's own config (windows started from Program Files).
    let ic = svc::program_dir().join(archdesk_config::paths::CONFIG_FILE);
    s += &format!(
        "server url (installed copy): {}\n",
        match std::fs::read_to_string(&ic) {
            Err(_) => "no config (uses the user's)",
            Ok(t) if archdesk_config::config::fill_empty_server_url(&t, "x").is_some() => {
                if archdesk_config::config::built_in_server().is_some() {
                    "empty (built-in server)"
                } else {
                    "EMPTY"
                }
            }
            Ok(_) => "set",
        }
    );
    let sas = svc::sas_policy().map_or_else(|| tr(S::SvcNotSet).to_owned(), |v| v.to_string());
    s += &trf(S::SvcSasPolicy, &[&sas]);
    s.push('\n');
    s
}
pub fn status() -> Result<ExitCode, String> {
    println!("{}", status_text().trim_end());
    Ok(ExitCode::SUCCESS)
}

pub fn audit(data: &DataDir) -> Result<ExitCode, String> {
    let svc_log = svc::public_dir().join(unattended::AUDIT_FILE);
    let local = data.dir.join(unattended::AUDIT_FILE);
    for (title, p) in [("service", svc_log), ("this app", local)] {
        let lines = unattended::audit_tail(&p, 50);
        if lines.is_empty() {
            continue;
        }
        println!("== audit log ({title}): {}", p.display());
        for l in lines {
            println!("{l}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn service(data: &DataDir) -> Result<ExitCode, String> {
    let cfg = data.config_file.clone();
    svc::dispatch(Box::new(move |rx| {
        crate::service_host::run(cfg.clone(), rx)
    }))?;
    Ok(ExitCode::SUCCESS)
}
