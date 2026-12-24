//! Windows implementations of the CLI commands (service, devices, bench, UI,
//! trust store, signaling); the non-Windows stubs stay in `cli.rs`.

use super::*;
use archdesk_media_win::win::bench::{self, BenchOptions, Codec, Source};
use archdesk_media_win::win::capture::{self, CaptureKind};
use archdesk_media_win::win::encoder::{self, EncoderPref};
use archdesk_media_win::win::{ComGuard, MfGuard, d3d};

/// One `--stats` line per second.
fn stats_line(s: &archdesk_session::Status) -> String {
    match s {
        archdesk_session::Status::Active {
            path,
            rtt_ms,
            kbps,
            fps,
            dropped,
            queue_ms,
            loop_ms,
            target_kbps,
            net,
        } => format!(
            "[stats] {} path={}{} rtt={rtt_ms}ms srtt={}ms min_rtt={}ms kbit/s={kbps} fps={}/{fps} dropped={dropped} queue={queue_ms}ms loop={loop_ms}ms target={target_kbps}kbit/s enc={}kbit/s alive={}ms reason=\"{}\" gfx=[{}]",
            archdesk_config::now_ms() / 1000,
            path.as_str(),
            if net.relay_node.is_empty() || *path == archdesk_session::PathKind::Direct {
                String::new()
            } else {
                format!(" node={}", net.relay_node)
            },
            net.srtt_ms,
            net.min_rtt_ms,
            net.fps_target,
            net.enc_kbps,
            net.alive_ms,
            net.rate_reason,
            crate::graphics::summary()
        ),
        other => format!("[stats] {other:?}"),
    }
}

/// The window. A console created just for this process (double-click
/// from Explorer) is released first; a parent terminal keeps its console.
pub fn ui(data: &paths::DataDir, cfg: ClientConfig) -> Result<ExitCode, String> {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut pids = [0u32; 2];
    // SAFETY: valid buffer of the given length.
    if unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 2) } == 1 {
        // SAFETY: trivial.
        unsafe { FreeConsole() };
    }
    crate::ui::run(
        crate::ui::Paths {
            data_dir: data.dir.clone(),
            config: data.config_file.clone(),
            book: data.address_book(),
            identity: data.dir.join(IDENTITY_FILE),
        },
        cfg,
    )
}

/// `--my-id`, `--listen`, `--connect <ID>`: signaling + remote session from the console.
/// `--trust add|list|remove`, `--set-password`, `--clear-password`.
pub fn trust(cmd: &Command, cfg_path: &std::path::Path) -> Result<ExitCode, String> {
    use crate::session_win::set_permanent_password;
    match cmd {
        Command::SetPassword(Some(given)) => {
            // L8: `--set-password -` reads it without echo; a password on
            // the command line is visible to other local users (process list).
            let typed;
            let pw: &str = if &**given == "-" {
                typed = read_secret("permanent password: ")?;
                &typed
            } else {
                eprintln!(
                    "note: use --set-password - to type the password instead (command lines are visible to other local users)"
                );
                given
            };
            if pw.trim().chars().count() < crate::unattended::PERMANENT_PW_MIN {
                return Err("the permanent password needs at least 10 characters".into());
            }
            set_permanent_password(cfg_path, Some(pw))?;
            println!(
                "permanent password set (DPAPI-protected in {})",
                cfg_path.display()
            );
            return Ok(ExitCode::SUCCESS);
        }
        Command::SetPassword(None) => {
            set_permanent_password(cfg_path, None)?;
            println!("permanent password cleared");
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let mut c = ClientConfig::load_or_create(cfg_path).map_err(|e| e.to_string())?;
    let list = &mut c.security.trusted;
    match cmd {
        Command::TrustAdd {
            id,
            name,
            no_password,
        } => {
            match list.iter_mut().find(|d| d.id == id.get()) {
                Some(d) => {
                    if !name.is_empty() {
                        d.name.clone_from(name);
                    }
                    d.no_password = *no_password;
                }
                None => list.push(archdesk_config::config::TrustedDevice {
                    id: id.get(),
                    key: String::new(),
                    name: name.clone(),
                    added_ms: now_ms(),
                    no_password: *no_password,
                }),
            }
            if *no_password {
                println!(
                    "{id} is trusted, key only: once its key is pinned it connects without password or dialog"
                );
            } else {
                println!(
                    "{id} is trusted: it connects without the consent dialog after proving the password"
                );
            }
            println!("(its device key is pinned on the first accepted connection)");
        }
        Command::TrustRemove { id } => {
            let before = list.len();
            list.retain(|d| d.id != id.get());
            if list.len() == before {
                return Err(format!("{id} is not a trusted device"));
            }
            println!("{id} removed from trusted devices");
        }
        _ => {
            if list.is_empty() {
                println!("(no trusted devices)");
            }
            for d in list.iter() {
                let id =
                    DeviceId::from_u32(d.id).map_or_else(|_| d.id.to_string(), |x| x.to_string());
                let key = if d.key.is_empty() {
                    "key not pinned yet".to_string()
                } else {
                    format!("key {}…", &d.key[..d.key.len().min(16)])
                };
                println!(
                    "{id}  {}  {key}{}",
                    if d.name.is_empty() { "-" } else { &d.name },
                    if d.no_password {
                        "  (key only, no password)"
                    } else {
                        ""
                    }
                );
            }
            println!(
                "permanent password: {}",
                if c.security.permanent_password.is_empty() {
                    "not set (trusted devices use the one-time password)"
                } else {
                    "set"
                }
            );
            if c.unattended.allow_password_only {
                println!(
                    "unattended: NEW devices get in with the permanent password alone ([unattended] allow_password_only)"
                );
            }
            return Ok(ExitCode::SUCCESS);
        }
    }
    c.save(cfg_path).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}

pub fn signaling(
    p: &Parsed,
    cfg: &ClientConfig,
    cfg_path: &std::path::Path,
    server: &str,
    ident_path: &std::path::Path,
) -> Result<ExitCode, String> {
    use crate::identity::Identity;
    use crate::session_win::{self, SessionOpts};
    use crate::signal;
    use archdesk_session::{PathKind, Status};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Instant;

    let (mut ident, created) = Identity::load_or_create(ident_path)?;
    if created {
        println!("new device identity created");
    }
    if let Command::MyId = p.command {
        let id = signal::ensure_registered(server, &mut ident, ident_path)?;
        println!("Your ArchDesk ID: {id}");
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Nodes = p.command {
        // Log in (the node list comes with Welcome), measure, print.
        let _s = signal::login(server, &mut ident, ident_path)?;
        let _ = crate::relay_nodes::for_connect();
        print!("{}", crate::relay_nodes::table());
        return Ok(ExitCode::SUCCESS);
    }
    let mut opts = SessionOpts::from_config(cfg);
    if let Some(f) = &p.force_path {
        opts.force_path =
            Some(PathKind::parse(f).ok_or("--force-path: expected p2p|relay-udp|relay-wss")?);
    }
    // Last transport report (for the SessionReport) + console output.
    let last_transport: Arc<std::sync::Mutex<Option<archdesk_session::TransportReport>>> =
        Arc::default();
    {
        let (diag, lt) = (p.p2p_diag, Arc::clone(&last_transport));
        opts.on_transport = Some(session_win::TransportCb(Arc::new(move |r| {
            println!("{}", super::transport_lines(r, diag));
            if let Ok(mut l) = lt.lock() {
                *l = Some(r.clone());
            }
        })));
    }
    if !opts.p2p {
        println!("[network] p2p = off: relay only");
    }
    let t = Instant::now();
    let s = signal::login(server, &mut ident, ident_path)?;
    println!(
        "online as {} (login {} ms)",
        s.device_id,
        t.elapsed().as_millis()
    );
    match &p.command {
        Command::Listen { seconds } => {
            let password = p
                .password
                .as_ref()
                .map(|s| s.0.clone())
                .unwrap_or_else(crate::strings::temp_password);
            println!("ID {}  password: {password}", s.device_id);
            println!("waiting for connections (Ctrl+C to stop)...");
            let until = seconds.map(|n| Instant::now() + Duration::from_secs(n));
            let busy = Arc::new(AtomicBool::new(false));
            let show_stats = p.stats;
            let trusted = ClientConfig::load_or_create(cfg_path)
                .map(|c| c.security.trusted.len())
                .unwrap_or(0);
            if trusted > 0 {
                println!("{trusted} trusted device(s): they connect without the consent dialog");
            }
            let mut sessions = Vec::new();
            signal::serve_incoming(
                &s,
                until,
                |r| {
                    if busy.load(Ordering::Relaxed) {
                        return None;
                    }
                    let from = archdesk_proto::DeviceId::from_u32(r.from_id).ok()?;
                    let ep = match session_win::endpoint(server, r.relay.as_ref()) {
                        Ok(ep) => ep,
                        Err(e) => {
                            eprintln!("{e}");
                            return None;
                        }
                    };
                    let cands = session_win::advertised(&ep, &opts);
                    busy.store(true, Ordering::Relaxed);
                    let b = Arc::clone(&busy);
                    let h = session_win::start_host(
                        server,
                        &ident,
                        from,
                        &password,
                        ep,
                        r.session_token.clone(),
                        r.relay.as_ref(),
                        &r.candidates,
                        &opts,
                        Arc::new(move |st| match &st {
                            Status::Active { .. } => {
                                if show_stats {
                                    println!("{}", stats_line(&st));
                                }
                            }
                            Status::AutoAccepted => {
                                println!("auto-accepted trusted device {from} (no consent dialog)");
                            }
                            Status::Ended(why) => {
                                println!("session with {from} ended: {why}");
                                b.store(false, Ordering::Relaxed);
                            }
                            other => println!("session with {from}: {other:?}"),
                        }),
                        Some(session_win::ConfigTrust::new(cfg_path.to_path_buf())
                            as Arc<dyn archdesk_session::TrustStore>),
                    );
                    sessions.push(h);
                    Some(cands)
                },
                |e| println!("{e}"),
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Connect { id, seconds } => {
            // No password = key-only login, possible only to a known PC
            // (its identity key pinned after a password-proven session).
            let known = !crate::host_keys::pinned(*id).is_empty();
            let password = match (p.password.as_ref(), known) {
                (Some(s), _) => s.0.clone(),
                (None, true) => String::new(),
                (None, false) => {
                    eprintln!("{}", crate::strings::tr(crate::strings::S::FirstConnCli));
                    return Ok(ExitCode::from(2));
                }
            };
            let ep = session_win::endpoint(server, None)?;
            let out = match signal::connect_to(
                &s,
                *id,
                ident.x25519_pub().to_vec(),
                session_win::advertised(&ep, &opts),
                Duration::from_secs(30),
            ) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("connect to {id} failed: {e}");
                    crate::session_ui::remember_end(&id.to_string(), &e);
                    return Ok(ExitCode::FAILURE);
                }
            };
            println!(
                "signaling done in {} ms; remote candidates: {}",
                out.setup.as_millis(),
                out.remote_candidates
                    .iter()
                    .map(|c| c.addr.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let (tx, rx) = mpsc::channel();
            let tx = std::sync::Mutex::new(tx);
            let session_t0 = Instant::now();
            let _h = session_win::start_controller(
                server,
                &ident,
                *id,
                &password,
                ep,
                out.session_token.clone(),
                out.relay.as_ref(),
                &out.remote_candidates,
                &opts,
                Arc::new(move |st| {
                    let _ = tx.lock().map(|t| t.send(st));
                }),
            );
            if p.view_only {
                _h.send(archdesk_session::Command::ViewOnly(true));
            }
            let until = seconds.map(|n| Instant::now() + Duration::from_secs(n));
            let mut last_path: Option<PathKind> = None;
            let mut last_print = Instant::now();
            loop {
                if until.is_some_and(|u| Instant::now() >= u) {
                    _h.send(archdesk_session::Command::Close);
                }
                let st = match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(s) => s,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(path) = last_path
                            && last_print.elapsed() >= Duration::from_secs(5)
                        {
                            last_print = Instant::now();
                            println!(
                                "{}: frames shown {}",
                                path.as_str(),
                                session_win::FRAMES_SHOWN.load(Ordering::Relaxed)
                            );
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                match st {
                    Status::Active { .. } if p.stats => println!("{}", stats_line(&st)),
                    Status::Active {
                        path, rtt_ms, kbps, ..
                    } => {
                        if last_path != Some(path) || last_print.elapsed() >= Duration::from_secs(5)
                        {
                            last_print = Instant::now();
                            println!(
                                "{} rtt {rtt_ms} ms, frames shown {}",
                                path.as_str(),
                                session_win::FRAMES_SHOWN.load(Ordering::Relaxed)
                            );
                        }
                        if last_path != Some(path) {
                            println!(
                                "active via {} (rtt {rtt_ms} ms, {kbps} kbit/s)",
                                path.as_str()
                            );
                            last_path = Some(path);
                        }
                    }
                    Status::Ended(why) => {
                        println!("session ended: {why}");
                        let r = last_transport.lock().ok().and_then(|l| l.clone());
                        send_report(&s, &out.session_token, r.as_ref(), session_t0.elapsed());
                        return Ok(if why == "closed" {
                            ExitCode::SUCCESS
                        } else {
                            ExitCode::FAILURE
                        });
                    }
                    other => println!("{other:?}"),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        _ => unreachable!(),
    }
}
/// Controller: path/NAT telemetry for the server metrics (ROADMAP M3).
fn send_report(
    s: &crate::signal::Signal,
    token: &[u8],
    r: Option<&archdesk_session::TransportReport>,
    dur: Duration,
) {
    use archdesk_proto::signaling::{SessionReport, envelope::Body, session_report::Path};
    let Some(r) = r else { return };
    let path = match (r.path, r.direct.map(|d| d.1)) {
        (archdesk_session::PathKind::Direct, Some("lan")) => Path::Lan,
        (archdesk_session::PathKind::Direct, _) => Path::P2p,
        (archdesk_session::PathKind::RelayUdp, _) => Path::RelayUdp,
        (archdesk_session::PathKind::RelayWs, _) => Path::RelayWss,
    };
    let _ = s.send(Body::SessionReport(SessionReport {
        session_token: token.to_vec(),
        path: path as i32,
        duration_ms: dur.as_millis() as u64,
        bytes: 0,
        nat_local: r.nat_local.into(),
        nat_remote: r.nat_remote.into(),
        direct_ms: r.direct_ms.unwrap_or(0),
        direct_fail: r.fail.chars().take(120).collect(),
        path_switches: r.switches,
        probes_sent: u32::try_from(r.probes).unwrap_or(u32::MAX),
    }));
    // Give the WebSocket writer a moment before the process exits.
    std::thread::sleep(Duration::from_millis(200));
}

/// `--install-service [--stage dir --stage-owner SID]`.
pub fn install_service(
    data: &paths::DataDir,
    sas: bool,
    stage: Option<&std::path::Path>,
    reset: bool,
    stage_owner: Option<&str>,
) -> Result<ExitCode, String> {
    crate::service_cli::install(data, sas, stage, reset, stage_owner)
}

pub fn service_cmd(data: &paths::DataDir, c: &Command) -> Result<ExitCode, String> {
    use crate::service_cli as s;
    match c {
        Command::UninstallService { result } => s::uninstall(result.as_deref()),
        Command::StopService { result } => s::stop(result.as_deref()),
        Command::ServiceStatus => s::status(),
        Command::RevokeAll { result } => s::revoke_all(data, result.as_deref()),
        Command::Audit => s::audit(data),
        Command::Service => s::service(data),
        Command::Helper { ipc } => crate::helper_win::run(ipc, data),
        _ => unreachable!(),
    }
}
pub fn list_devices() -> Result<ExitCode, String> {
    let _com = ComGuard::init_mta();
    let _mf = MfGuard::start().map_err(|e| e.to_string())?;
    println!("GPUs:");
    for (_, a) in d3d::adapters().map_err(|e| e.to_string())? {
        println!(
            "  [{}] {} ({} {:04X}:{:04X}, {} MB VRAM{})",
            a.index,
            a.name,
            a.vendor_name(),
            a.vendor_id,
            a.device_id,
            a.dedicated_vram_mb,
            if a.software { ", software" } else { "" }
        );
    }
    use archdesk_media_win::win::camera::{Camera, CameraError, camera_privacy, cameras};
    println!("Cameras (privacy: {:?}):", camera_privacy());
    let cams = cameras();
    if cams.is_empty() {
        println!(
            "  none: {}",
            crate::strings::tr(crate::strings::S::CamNoDevice)
        );
    }
    for c in &cams {
        // State = a short open (the camera light blinks).
        let state = if c.dshow {
            match archdesk_media_win::win::dshow::DsCamera::open(&c.name, 320, 180, 15) {
                Ok(mut d) => {
                    let mut s = "ok (DirectShow)".to_owned();
                    for _ in 0..15 {
                        if let Ok(Some(_)) = d.read() {
                            s = "ok (DirectShow, frames)".into();
                            break;
                        }
                    }
                    s
                }
                Err(e) => format!("DirectShow: {e}"),
            }
        } else {
            match Camera::open(&c.id, 320, 180, 15) {
                Ok(_) => "ok".into(),
                Err(CameraError::Busy) => "busy".into(),
                Err(CameraError::Blocked) => "blocked by privacy".into(),
                Err(CameraError::None) => "gone".into(),
                Err(CameraError::Other(e)) => e,
            }
        };
        println!(
            "  {} [{:?}] {state}
      id: {}",
            c.name, c.kind, c.id
        );
    }
    for (title, capture) in [("Microphones:", true), ("Speakers:", false)] {
        println!("{title}");
        for (id, name, def) in archdesk_media_win::win::audio::devices_info(capture) {
            println!(
                "  {name}{}
      id: {id}",
                if def { " (default)" } else { "" }
            );
        }
    }
    println!("Monitors:");
    for (o, _, _) in capture::outputs().map_err(|e| e.to_string())? {
        let r = o.rect;
        println!(
            "  [{}] {} {}x{} at ({},{}) on GPU {}{}",
            o.index,
            o.device_name,
            r.right - r.left,
            r.bottom - r.top,
            r.left,
            r.top,
            o.adapter_index,
            if o.attached { "" } else { " (detached)" }
        );
    }
    println!("H.264 encoders (in preference order before vendor matching):");
    for c in encoder::enumerate(EncoderPref::Auto) {
        println!(
            "  {} [{}{}]",
            c.info.name,
            c.info.kind(),
            if c.info.vendor.is_empty() {
                String::new()
            } else {
                format!(", {}", c.info.vendor)
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}

pub fn bench(b: &BenchArgs, cfg: &ClientConfig) -> Result<ExitCode, String> {
    let codec = match b.codec.as_deref().unwrap_or(cfg.media.codec.as_str()) {
        "tile" => Codec::Tile,
        _ => Codec::H264,
    };
    let encoder = match b.encoder.as_deref().unwrap_or(cfg.media.encoder.as_str()) {
        "hw" => EncoderPref::Hardware,
        "sw" => EncoderPref::Software,
        _ => EncoderPref::Auto,
    };
    let sw = encoder == EncoderPref::Software;
    let opts = BenchOptions {
        source: match b.synthetic {
            Some((width, height)) => Source::Synthetic {
                width,
                height,
                adapter: b.adapter,
                static_after: b.static_after.map(Duration::from_secs),
            },
            None => Source::Desktop {
                output: b.output,
                capture: match b.capture.as_deref() {
                    Some("dxgi") => Some(CaptureKind::Dxgi),
                    Some("gdi") => Some(CaptureKind::Gdi),
                    _ => None,
                },
            },
        },
        codec,
        encoder,
        fps: b.fps.or(Some(if sw {
            cfg.media.sw_fps_max
        } else {
            cfg.media.fps_max
        })),
        bitrate_kbps: b.bitrate.unwrap_or(cfg.media.bitrate_kbps),
        max_height: b.max_height.or(if sw {
            Some(cfg.media.sw_max_height)
        } else {
            None
        }),
        duration: Duration::from_secs(b.seconds.max(1)),
        render: !b.no_window,
        csv: b.csv.clone(),
        switch_test: b.switch_test,
        refine_after: Duration::from_millis(300),
        gpu_metrics: b.gpu_metrics,
    };
    eprintln!(
        "running loopback benchmark for {} s{} ...",
        b.seconds,
        if opts.render {
            " (close the window to stop early)"
        } else {
            ""
        }
    );
    let report = bench::run(&opts).map_err(|e| e.to_string())?;
    println!("{report}");
    tracing::info!("{report}");
    Ok(ExitCode::SUCCESS)
}
