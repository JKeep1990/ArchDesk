//! Command-line interface (hand-written parser: no extra dependency, small exe).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use archdesk_config::addressbook::AddressBook;
use archdesk_config::config::ClientConfig;
use archdesk_config::{logging, now_ms, paths};
use archdesk_proto::DeviceId;

/// DPAPI-protected device identity, next to the config.
pub const IDENTITY_FILE: &str = "identity.bin";

/// The one rule for the effective server URL: a non-empty `--server` wins.
pub fn apply_server_override(cfg: &mut ClientConfig, server: Option<&str>) {
    if let Some(s) = server.map(str::trim).filter(|s| !s.is_empty()) {
        cfg.server.url = s.to_owned();
    }
}

pub const USAGE: &str = "\
ArchDesk {VERSION} (protocol {PROTO}) - M2 UI shell + M3 signaling

USAGE:
  ArchDesk.exe                 open the window
  ArchDesk.exe [--config <file>] [--server <wss-url>] [--verbose] <command>

COMMANDS:
  --bench-loopback [options]   capture -> encode -> decode -> show in one process
      --seconds <n>            run time (default 30)
      --output <n>             monitor index (default 0, see --list-devices)
      --capture dxgi|gdi       force a capture backend (default: DXGI, GDI fallback)
      --synthetic <WxH>        synthetic scrolling source instead of the desktop
      --adapter <n>            GPU for the synthetic source (default 0, see --list-devices)
      --static-after <s>       synthetic source stops changing after s seconds (idle test)
      --codec h264|tile        (default from config: auto = h264)
      --encoder auto|hw|sw     (default from config: auto)
      --fps <n>                frame-rate cap (default 60; software encoder 15)
      --bitrate <kbps>         (default from config: 4000)
      --max-height <px>        downscale to this height (default native; software 720)
      --no-window              decode only, do not present
      --metrics-csv <file>     1 Hz CSV: CPU, RAM, GPU engines, frames, kbit/s, latency
      --no-gpu-metrics         skip the PDH GPU counters
      --switch-test            change bitrate in place at 1/3, switch codec at 2/3
  --list-devices               GPUs, monitors and H.264 encoders found on this PC
  --aec-test [seconds]         echo cancellation check: plays noise, prints the echo return loss of the raw
                               microphone and of the call (echo-cancelled) path (default 5 s; speakers + mic)
  --gpu-report                 graphics capabilities (adapters, D3D11/12 levels, decode, encoders, Vulkan) and the backends in use
  --address-book list
  --address-book add <ID> <name> [notes]
  --address-book remove <ID>
  --my-id                      register with the server if needed and print this PC's ID
  --listen [--seconds <n>] [--password <p>]
                               host: accept remote sessions (prints a one-time password if none given)
  --connect <ID> --password <p> [--force-path p2p|relay-udp|relay-wss] [--view-only] [--seconds <n>]
                               open a remote session to a PC that is --listen'ing or has the window open
      --server <url>           signaling URL (default: [server] url in ArchDesk.toml, else the
                               official build's built-in server; e.g. wss://example.org/archdesk/ws)
      --stats                  print per-second session statistics (path, relay node, RTT, kbit/s, fps, dropped, queue)
      --nodes                  relay nodes announced by the server, with RTT and load
      --p2p-diag               print the candidate pair check table and why there is no direct path
  --nat-probe                  local addresses, mapped address per server port, NAT mapping/filtering, IPv6
  --trust add <ID> [name] | --trust list | --trust remove <ID>
                               trusted devices: connect without the consent dialog after proving the password
  --set-password <pw>          permanent password for trusted devices (>= 10 chars, DPAPI-protected)
  --clear-password
  --install-service [--sas]    unattended access: install/update the Windows service (UAC prompt);
                               --sas also allows Ctrl+Alt+Del from the controller (SoftwareSASGeneration);
                               an update keeps the service's ID; --reset-identity replaces an unreadable one (NEW ID)
  --reset-identity             move this account's unreadable identity.bin aside (identity.bin.bad-<ms>): NEW ID next start
  --collect-logs [out.zip]     all readable logs (window, agent, service, helper; secrets redacted) + diagnostics.txt
  --show-identity [--service-identity]   ID and PUBLIC keys (+ fingerprints) of this account's / the service's identity
  --adopt-id <ID> [--yes] [--service-identity]   store an ID the server admin re-bound to this identity key (.bak kept)
  --uninstall-service          remove the service, its files and the SAS policy (UAC prompt)
  --stop-service               stop the service and set it to manual start; it stays installed (UAC prompt)
  --service-status             is the service installed/running, which exe, ID, last note
  --revoke-all                 remove all trusted devices (also from the service; UAC if installed)
  --audit                      show the last connection attempts / sessions (audit log)
  --paths                      show where config, log, identity and address book live
  --check-update               ask the update server (built-in key) whether a newer version exists
  --gen-update-key <file>      owner: write a NEW Ed25519 update signing seed (owner-only file, never
                               overwritten); prints only the public key for apps/archdesk/update_key.pub
  --sign-update --key <file> --file <exe> --url <https url> [--version v] [--out manifest.txt]
                               owner: print (or write) the signed update manifest; the version defaults
                               to the exe's ProductVersion resource
  --version
";

fn usage() -> String {
    USAGE
        .replace("{VERSION}", env!("CARGO_PKG_VERSION"))
        .replace("{PROTO}", &archdesk_proto::PROTO_VERSION.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct BenchArgs {
    pub seconds: u64,
    pub output: usize,
    pub capture: Option<String>,
    pub synthetic: Option<(u32, u32)>,
    pub adapter: Option<u32>,
    pub static_after: Option<u64>,
    pub codec: Option<String>,
    pub encoder: Option<String>,
    pub fps: Option<u32>,
    pub bitrate: Option<u32>,
    pub max_height: Option<u32>,
    pub no_window: bool,
    pub csv: Option<PathBuf>,
    pub gpu_metrics: bool,
    pub switch_test: bool,
}

impl Default for BenchArgs {
    fn default() -> Self {
        BenchArgs {
            seconds: 30,
            output: 0,
            capture: None,
            synthetic: None,
            adapter: None,
            static_after: None,
            codec: None,
            encoder: None,
            fps: None,
            bitrate: None,
            max_height: None,
            no_window: false,
            csv: None,
            gpu_metrics: true,
            switch_test: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// No arguments: the window (Windows).
    Ui,
    Help,
    Version,
    Paths,
    ListDevices,
    /// `--gpu-report`: graphics capabilities and the backends that would be used.
    GpuReport,
    Bench(BenchArgs),
    BookList,
    BookAdd {
        id: DeviceId,
        name: String,
        notes: String,
    },
    BookRemove {
        id: DeviceId,
    },
    MyId,
    /// `--nodes`: relay nodes of the server with RTT and load.
    Nodes,
    /// `--mem-report`: memory per media subsystem for a 1080p session.
    MemReport,
    /// `--mem-report-role host|viewer <file>` (internal): one half of it.
    MemRole(String, PathBuf),
    /// `--camera-test [seconds]`: open the default camera, encode 640x360 H.264.
    CameraTest(u32),
    /// `--share-test [title words]`: list windows, capture one 3 s (WGC + H.264).
    ShareTest(String),
    /// `--collect-logs [out.zip]`: every readable log (secrets redacted) + diagnostics.
    CollectLogs(Option<PathBuf>),
    /// `--aec-test [seconds]`: echo return loss, raw microphone vs the DSP path.
    AecTest(u32),
    /// `--app-audio-test <pid> [seconds]`: process-loopback capture, peak per second.
    AppAudioTest(u32, u32),
    /// `--tray-agent` (started by the service): call notifier in the user session.
    TrayAgent,
    /// `--answer-call <spec>` (started by the notifier): window that joins.
    AnswerCall(String),
    /// `--gpu-probe-wire` (internal): the GPU probe for [crate::graphics::report].
    GpuProbeWire,
    TrustAdd {
        id: DeviceId,
        name: String,
        /// `--no-password`: the device connects with its key alone.
        no_password: bool,
    },
    TrustList,
    TrustRemove {
        id: DeviceId,
    },
    /// `Some` = set the permanent password, `None` = clear it.
    SetPassword(Option<Secret>),
    Listen {
        seconds: Option<u64>,
    },
    Connect {
        id: DeviceId,
        seconds: Option<u64>,
    },
    /// stage: elevated second step (hidden).
    InstallService {
        sas: bool,
        stage: Option<PathBuf>,
        /// `--reset-identity`: replace an unreadable service identity (new ID).
        reset: bool,
    },
    /// `--reset-identity`: move this account's unreadable identity aside.
    ResetIdentity,
    /// `--show-identity [--service-identity]`: ID + public keys.
    ShowIdentity {
        service: bool,
    },
    /// `--adopt-id <ID> [--yes] [--service-identity]`: store a re-bound ID.
    AdoptId {
        id: String,
        yes: bool,
        service: bool,
    },
    UninstallService {
        result: Option<PathBuf>,
    },
    /// `--stop-service [--result f]`: stop, manual start, stays installed.
    StopService {
        result: Option<PathBuf>,
    },
    ServiceStatus,
    RevokeAll {
        result: Option<PathBuf>,
    },
    Audit,
    /// Run under the SCM (hidden).
    Service,
    /// Capture/input helper started by the service (hidden).
    Helper {
        ipc: String,
    },
    /// `--nat-probe`: NAT behaviour towards the server's two binding ports.
    NatProbe,
    /// `--check-update`: one manifest check (built-in key), result printed.
    CheckUpdate,
    /// `--gen-update-key <file>` (owner): new signing seed, public key printed.
    GenUpdateKey(PathBuf),
    /// `--sign-update ...` (owner): signed manifest of an exe.
    SignUpdate {
        key: Option<PathBuf>,
        file: Option<PathBuf>,
        url: Option<String>,
        version: Option<String>,
        out: Option<PathBuf>,
    },
}

/// A password from the command line: never printed by `Debug` (logs,
/// crash reports, panic messages).
#[derive(Clone, PartialEq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl std::ops::Deref for Secret {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub config: Option<PathBuf>,
    pub server: Option<String>,
    pub password: Option<Secret>,
    pub force_path: Option<String>,
    pub view_only: bool,
    pub stats: bool,
    /// `--memory-saver` (`--mem-report`): measure the lean host setup.
    pub memory_saver: bool,
    pub p2p_diag: bool,
    pub verbose: bool,
    /// Hidden `--stage-owner <SID>` of the elevated `--install-service
    /// --stage` step: the installing user (audit finding #3).
    pub stage_owner: Option<String>,
    /// Hidden `--crash-test panic|seh|crt`: crash on purpose after the crash
    /// reporter is installed (self-test of crash reporting on release builds).
    pub crash_test: Option<String>,
    /// Hidden `--updated-from <version>`: started by an in-app update.
    pub updated_from: Option<String>,
    /// Hidden `--update-ack <event>`: set once the main window is up.
    pub update_ack: Option<String>,
    pub command: Command,
}

/// Kinds of the hidden `--crash-test` flag (crash::self_test).
const CRASH_TEST_KINDS: [&str; 3] = ["panic", "seh", "crt"];

fn take<'a>(it: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<&'a String, String> {
    it.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn num<T: std::str::FromStr>(v: &str, flag: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("{flag}: '{v}' is not a valid number"))
}

fn one_of(v: &str, flag: &str, allowed: &[&str]) -> Result<String, String> {
    let l = v.to_ascii_lowercase();
    if allowed.contains(&l.as_str()) {
        Ok(l)
    } else {
        Err(format!("{flag}: expected one of {}", allowed.join("|")))
    }
}

pub fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut config = None;
    let mut server = None;
    let mut password = None;
    let mut force_path = None;
    let mut view_only = false;
    let mut stats = false;
    let mut memory_saver = false;
    let mut p2p_diag = false;
    let mut verbose = false;
    let mut stage_owner = None;
    let mut crash_test = None;
    let mut updated_from = None;
    let mut update_ack = None;
    let mut command: Option<Command> = None;
    let mut it = args.iter();
    let set = |cmd: &mut Option<Command>, c: Command| -> Result<(), String> {
        if cmd.is_some() {
            return Err("only one command may be given".into());
        }
        *cmd = Some(c);
        Ok(())
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => config = Some(PathBuf::from(take(&mut it, a)?)),
            "--server" => server = Some(take(&mut it, a)?.clone()),
            "--password" => password = Some(Secret(take(&mut it, a)?.clone())),
            "--force-path" => force_path = Some(take(&mut it, a)?.clone()),
            "--view-only" => view_only = true,
            "--stats" => stats = true,
            "--memory-saver" => memory_saver = true,
            "--p2p-diag" => p2p_diag = true,
            "--crash-test" => crash_test = Some(one_of(take(&mut it, a)?, a, &CRASH_TEST_KINDS)?),
            "--nat-probe" => set(&mut command, Command::NatProbe)?,
            "--set-password" => set(
                &mut command,
                Command::SetPassword(Some(Secret(take(&mut it, a)?.clone()))),
            )?,
            "--clear-password" => set(&mut command, Command::SetPassword(None))?,
            "--install-service" => set(
                &mut command,
                Command::InstallService {
                    sas: false,
                    stage: None,
                    reset: false,
                },
            )?,
            "--show-identity" => set(&mut command, Command::ShowIdentity { service: false })?,
            "--adopt-id" => {
                let id = take(&mut it, a)?.clone();
                set(
                    &mut command,
                    Command::AdoptId {
                        id,
                        yes: false,
                        service: false,
                    },
                )?
            }
            "--yes" => match command.as_mut() {
                Some(Command::AdoptId { yes, .. }) => *yes = true,
                _ => return Err("--yes belongs to --adopt-id".into()),
            },
            "--service-identity" => match command.as_mut() {
                Some(Command::AdoptId { service, .. } | Command::ShowIdentity { service }) => {
                    *service = true
                }
                _ => {
                    return Err("--service-identity belongs to --show-identity / --adopt-id".into());
                }
            },
            "--reset-identity" => match command.as_mut() {
                Some(Command::InstallService { reset, .. }) => *reset = true,
                _ => set(&mut command, Command::ResetIdentity)?,
            },
            "--sas" => match command.as_mut() {
                Some(Command::InstallService { sas, .. }) => *sas = true,
                _ => return Err("--sas belongs to --install-service".into()),
            },
            "--stage-owner" => match command.as_mut() {
                Some(Command::InstallService { .. }) => {
                    stage_owner = Some(take(&mut it, a)?.clone())
                }
                _ => return Err("--stage-owner belongs to --install-service".into()),
            },
            "--stage" => match command.as_mut() {
                Some(Command::InstallService { stage, .. }) => {
                    *stage = Some(PathBuf::from(take(&mut it, a)?))
                }
                _ => return Err("--stage belongs to --install-service".into()),
            },
            "--uninstall-service" => set(&mut command, Command::UninstallService { result: None })?,
            "--stop-service" => set(&mut command, Command::StopService { result: None })?,
            "--revoke-all" => set(&mut command, Command::RevokeAll { result: None })?,
            "--result" => match command.as_mut() {
                Some(
                    Command::UninstallService { result }
                    | Command::StopService { result }
                    | Command::RevokeAll { result },
                ) => *result = Some(PathBuf::from(take(&mut it, a)?)),
                _ => return Err("--result: unexpected".into()),
            },
            "--service-status" => set(&mut command, Command::ServiceStatus)?,
            "--audit" => set(&mut command, Command::Audit)?,
            "--service" => set(&mut command, Command::Service)?,
            "--helper" => set(&mut command, Command::Helper { ipc: String::new() })?,
            "--ipc" => match command.as_mut() {
                Some(Command::Helper { ipc }) => *ipc = take(&mut it, a)?.clone(),
                _ => return Err("--ipc belongs to --helper".into()),
            },
            "--trust" => {
                let sub = take(&mut it, a)?;
                let id_of = |s: &String| {
                    s.parse::<DeviceId>()
                        .map_err(|e| format!("invalid ID: {e}"))
                };
                let c = match sub.as_str() {
                    "add" => {
                        let id = id_of(take(&mut it, "--trust add <ID>")?)?;
                        let name = match it.clone().next() {
                            Some(n) if !n.starts_with("--") => {
                                it.next();
                                n.clone()
                            }
                            _ => String::new(),
                        };
                        Command::TrustAdd {
                            id,
                            name,
                            no_password: false,
                        }
                    }
                    "list" => Command::TrustList,
                    "remove" => Command::TrustRemove {
                        id: id_of(take(&mut it, "--trust remove <ID>")?)?,
                    },
                    other => {
                        return Err(format!(
                            "unknown --trust command '{other}' (add|list|remove)"
                        ));
                    }
                };
                set(&mut command, c)?;
            }
            "--no-password" if matches!(command, Some(Command::TrustAdd { .. })) => {
                if let Some(Command::TrustAdd { no_password, .. }) = command.as_mut() {
                    *no_password = true;
                }
            }
            "--seconds" if matches!(command, Some(Command::Connect { .. })) => {
                if let Some(Command::Connect { seconds, .. }) = command.as_mut() {
                    *seconds = Some(num(take(&mut it, a)?, a)?);
                }
            }
            "--verbose" | "-v" => verbose = true,
            "--my-id" => set(&mut command, Command::MyId)?,
            "--nodes" => set(&mut command, Command::Nodes)?,
            "--mem-report" => set(&mut command, Command::MemReport)?,
            "--mem-report-role" => {
                let role = take(&mut it, a)?;
                let file = take(&mut it, a)?;
                set(
                    &mut command,
                    Command::MemRole(role.clone(), PathBuf::from(file)),
                )?
            }
            "--tray-agent" => set(&mut command, Command::TrayAgent)?,
            "--collect-logs" => {
                let out = it
                    .as_slice()
                    .first()
                    .filter(|s| !s.starts_with("--"))
                    .map(PathBuf::from);
                if out.is_some() {
                    it.next();
                }
                set(&mut command, Command::CollectLogs(out))?
            }
            "--app-audio-test" => {
                let pid = take(&mut it, a)?
                    .parse()
                    .map_err(|_| "--app-audio-test needs a process id".to_string())?;
                let secs = it
                    .as_slice()
                    .first()
                    .and_then(|s| s.parse().ok())
                    .inspect(|_| {
                        it.next();
                    })
                    .unwrap_or(3);
                set(&mut command, Command::AppAudioTest(pid, secs))?
            }
            "--answer-call" => {
                let s = take(&mut it, a)?.clone();
                set(&mut command, Command::AnswerCall(s))?
            }
            "--share-test" => {
                let q = it
                    .as_slice()
                    .first()
                    .filter(|s| !s.starts_with("--"))
                    .cloned()
                    .unwrap_or_default();
                if !q.is_empty() {
                    it.next();
                }
                set(&mut command, Command::ShareTest(q))?
            }
            "--aec-test" => {
                let secs = it
                    .as_slice()
                    .first()
                    .and_then(|s| s.parse::<u32>().ok())
                    .inspect(|_| {
                        it.next();
                    })
                    .unwrap_or(5);
                set(&mut command, Command::AecTest(secs.clamp(2, 60)))?
            }
            "--camera-test" => {
                let secs = it
                    .as_slice()
                    .first()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(5);
                if it
                    .as_slice()
                    .first()
                    .is_some_and(|s| s.parse::<u32>().is_ok())
                {
                    it.next();
                }
                set(&mut command, Command::CameraTest(secs))?
            }
            "--gpu-probe-wire" => set(&mut command, Command::GpuProbeWire)?,
            "--listen" => set(&mut command, Command::Listen { seconds: None })?,
            "--connect" => {
                let id = take(&mut it, a)?
                    .parse()
                    .map_err(|e| format!("invalid ID: {e}"))?;
                set(&mut command, Command::Connect { id, seconds: None })?
            }
            "--updated-from" => updated_from = Some(take(&mut it, a)?.clone()),
            "--update-ack" => update_ack = Some(take(&mut it, a)?.clone()),
            "--check-update" => set(&mut command, Command::CheckUpdate)?,
            "--gen-update-key" => set(
                &mut command,
                Command::GenUpdateKey(PathBuf::from(take(&mut it, a)?)),
            )?,
            "--sign-update" => set(
                &mut command,
                Command::SignUpdate {
                    key: None,
                    file: None,
                    url: None,
                    version: None,
                    out: None,
                },
            )?,
            flag @ ("--key" | "--file" | "--url" | "--version" | "--out")
                if matches!(command, Some(Command::SignUpdate { .. })) =>
            {
                let v = take(&mut it, flag)?.clone();
                if let Some(Command::SignUpdate {
                    key,
                    file,
                    url,
                    version,
                    out,
                }) = command.as_mut()
                {
                    match flag {
                        "--key" => *key = Some(PathBuf::from(v)),
                        "--file" => *file = Some(PathBuf::from(v)),
                        "--url" => *url = Some(v),
                        "--version" => *version = Some(v),
                        _ => *out = Some(PathBuf::from(v)),
                    }
                }
            }
            "--help" | "-h" | "/?" => set(&mut command, Command::Help)?,
            "--version" | "-V" => set(&mut command, Command::Version)?,
            "--paths" => set(&mut command, Command::Paths)?,
            "--list-devices" => set(&mut command, Command::ListDevices)?,
            "--gpu-report" => set(&mut command, Command::GpuReport)?,
            "--bench-loopback" => set(&mut command, Command::Bench(BenchArgs::default()))?,
            "--address-book" => {
                let sub = take(&mut it, a)?;
                let c = match sub.as_str() {
                    "list" => Command::BookList,
                    "add" => {
                        let id = take(&mut it, "add")?
                            .parse()
                            .map_err(|e| format!("invalid ID: {e}"))?;
                        let name = take(&mut it, "add <ID> <name>")?.clone();
                        let notes = it.next().cloned().unwrap_or_default();
                        Command::BookAdd { id, name, notes }
                    }
                    "remove" => {
                        let id = take(&mut it, "remove")?
                            .parse()
                            .map_err(|e| format!("invalid ID: {e}"))?;
                        Command::BookRemove { id }
                    }
                    other => return Err(format!("unknown --address-book command '{other}'")),
                };
                set(&mut command, c)?;
            }
            "--seconds" if matches!(command, Some(Command::Listen { .. })) => {
                command = Some(Command::Listen {
                    seconds: Some(num(take(&mut it, a)?, a)?),
                });
            }
            flag => {
                let Some(Command::Bench(b)) = command.as_mut() else {
                    return Err(format!("unknown argument '{flag}' (see --help)"));
                };
                match flag {
                    "--seconds" => b.seconds = num(take(&mut it, flag)?, flag)?,
                    "--output" => b.output = num(take(&mut it, flag)?, flag)?,
                    "--adapter" => b.adapter = Some(num(take(&mut it, flag)?, flag)?),
                    "--static-after" => b.static_after = Some(num(take(&mut it, flag)?, flag)?),
                    "--capture" => {
                        b.capture = Some(one_of(take(&mut it, flag)?, flag, &["dxgi", "gdi"])?)
                    }
                    "--codec" => {
                        b.codec = Some(one_of(
                            take(&mut it, flag)?,
                            flag,
                            &["auto", "h264", "tile"],
                        )?)
                    }
                    "--encoder" => {
                        b.encoder = Some(one_of(take(&mut it, flag)?, flag, &["auto", "hw", "sw"])?)
                    }
                    "--fps" => b.fps = Some(num(take(&mut it, flag)?, flag)?),
                    "--bitrate" => b.bitrate = Some(num(take(&mut it, flag)?, flag)?),
                    "--max-height" => b.max_height = Some(num(take(&mut it, flag)?, flag)?),
                    "--no-window" => b.no_window = true,
                    "--no-gpu-metrics" => b.gpu_metrics = false,
                    "--switch-test" => b.switch_test = true,
                    "--metrics-csv" => b.csv = Some(PathBuf::from(take(&mut it, flag)?)),
                    "--synthetic" => {
                        let v = take(&mut it, flag)?;
                        let (w, h) = v
                            .split_once(['x', 'X'])
                            .ok_or_else(|| format!("{flag}: expected WxH, e.g. 1920x1080"))?;
                        let (w, h): (u32, u32) = (num(w, flag)?, num(h, flag)?);
                        if !(64..=7680).contains(&w) || !(64..=4320).contains(&h) {
                            return Err(format!("{flag}: size out of range"));
                        }
                        b.synthetic = Some((w & !1, h & !1));
                    }
                    _ => return Err(format!("unknown argument '{flag}' (see --help)")),
                }
            }
        }
    }
    Ok(Parsed {
        config,
        server,
        password,
        force_path,
        view_only,
        stats,
        memory_saver,
        p2p_diag,
        verbose,
        stage_owner,
        crash_test,
        updated_from,
        update_ack,
        command: command.unwrap_or(Command::Ui),
    })
}

/// How a launch uses a console (ArchDesk.exe is a GUI-subsystem exe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleUse {
    /// Window and background modes: never attach or allocate a console
    /// (an allocated one is a visible cmd window the user can close).
    None,
    /// Attach to the parent's console when there is one, never allocate.
    Parent,
    /// CLI commands that print or prompt: the parent's console, else a new
    /// one (started from Explorer / Run: `--set-password -` must prompt).
    ParentOrNew,
}

/// The console decision for `args` (fix 2026-11-28: the notifier started by
/// the service allocated a console window that came back after closing).
pub fn console_use(args: &[String]) -> ConsoleUse {
    if args.first().map(String::as_str) == Some("--ui-snapshot") {
        return ConsoleUse::Parent;
    }
    // A parse error is printed: it needs a console.
    let Ok(p) = parse(args) else {
        return ConsoleUse::ParentOrNew;
    };
    match p.command {
        Command::Ui
        | Command::Service
        | Command::Helper { .. }
        | Command::TrayAgent
        | Command::AnswerCall(_)
        // Elevated hidden second steps (results go to a file).
        | Command::InstallService { stage: Some(_), .. }
        | Command::UninstallService { result: Some(_) }
        | Command::StopService { result: Some(_) }
        | Command::RevokeAll { result: Some(_) } => ConsoleUse::None,
        _ => ConsoleUse::ParentOrNew,
    }
}

/// Reads one line from stdin; on an interactive Windows console without
/// echo (L8: passwords never on the command line or the screen).
pub fn read_secret(prompt: &str) -> Result<String, String> {
    use std::io::Write;
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    #[cfg(windows)]
    let restore = {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };
        // SAFETY: console mode query/update on our own stdin handle.
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode = 0u32;
            (GetConsoleMode(h, &mut mode) != 0 && SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT) != 0)
                .then_some((h, mode))
        }
    };
    let line = read_line(&mut std::io::stdin().lock());
    #[cfg(windows)]
    if let Some((h, mode)) = restore {
        // SAFETY: restores the mode read above.
        unsafe { windows_sys::Win32::System::Console::SetConsoleMode(h, mode) };
        eprintln!();
    }
    line
}

fn read_line(r: &mut dyn std::io::BufRead) -> Result<String, String> {
    let mut s = String::new();
    r.read_line(&mut s).map_err(|e| e.to_string())?;
    let s = s.trim_end_matches(['\r', '\n']).to_owned();
    if s.is_empty() {
        return Err("no password entered".into());
    }
    Ok(s)
}
/// The process has an interactive console or none (not redirected to a
/// pipe/file): set by `main` before [`run`].
pub static INTERACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn run(args: &[String]) -> Result<ExitCode, String> {
    // Hidden: offscreen UI snapshots (ui::snapshot).
    #[cfg(windows)]
    if args.first().map(String::as_str) == Some("--ui-snapshot") {
        for f in crate::ui::snapshot::run(&args[1..])? {
            println!("{}", f.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    let p = parse(args)?;
    match &p.command {
        Command::Help => {
            println!("{}", usage());
            return Ok(ExitCode::SUCCESS);
        }
        Command::Version => {
            println!(
                "ArchDesk {} (protocol {})",
                env!("CARGO_PKG_VERSION"),
                archdesk_proto::PROTO_VERSION
            );
            return Ok(ExitCode::SUCCESS);
        }
        // Owner tools: no config, no log, no data folder.
        #[cfg(windows)]
        Command::GenUpdateKey(path) => {
            let public = crate::updates::publish::gen_key(path)?;
            eprintln!(
                "new update signing key written to {} (owner-only file; keep it private, never commit it)",
                path.display()
            );
            eprintln!("public key (put this line into apps/archdesk/update_key.pub):");
            println!("{public}");
            return Ok(ExitCode::SUCCESS);
        }
        #[cfg(windows)]
        Command::SignUpdate {
            key,
            file,
            url,
            version,
            out,
        } => {
            let (Some(key), Some(file), Some(url)) = (key, file, url) else {
                return Err(
                    "--sign-update needs --key <file> --file <exe> --url <https url>".into(),
                );
            };
            let m =
                crate::updates::publish::sign(key, file, url, version.as_deref(), out.as_deref())?;
            match out {
                Some(o) => eprintln!("manifest written to {}", o.display()),
                None => print!("{m}"),
            }
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    if (p.updated_from.is_some() || p.update_ack.is_some()) && p.command != Command::Ui {
        return Err("--updated-from / --update-ack belong to the window".into());
    }

    let exe_dir = paths::exe_dir();
    let data =
        paths::resolve(p.config.as_deref(), exe_dir.as_deref()).map_err(|e| e.to_string())?;
    let mut cfg = ClientConfig::load_or_create(&data.config_file).map_err(|e| e.to_string())?;
    // `--server` (e.g. from the service / notifier) wins over the config's
    // URL (an installed copy's config may have none).
    apply_server_override(&mut cfg, p.server.as_deref());
    #[cfg(windows)]
    {
        // SAFETY: trivial call.
        let sys = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
        crate::strings::set_lang(crate::strings::resolve(
            &cfg.ui.language,
            sys & 0x3ff == 0x19,
        ));
    }
    let max_log = if matches!(p.command, Command::TrayAgent) {
        1024 * 1024
    } else {
        u64::from(cfg.log.max_file_mb.clamp(1, 100)) * 1024 * 1024
    };
    let log_file = match p.command {
        #[cfg(windows)]
        ref c => {
            use crate::collect::{Proc, is_installed_dir, log_path, user_logs};
            let proc = match c {
                Command::Service => Proc::Service,
                Command::Helper { .. } => Proc::Helper,
                Command::TrayAgent => Proc::Agent,
                Command::AnswerCall(_) => Proc::AnswerCall,
                Command::Ui => Proc::Window,
                _ => Proc::Cli,
            };
            // Portable folders keep their logs; an installed copy (Program
            // Files) or a per-user install logs under %LOCALAPPDATA%.
            let portable =
                data.kind != paths::DataDirKind::UserProfile && !is_installed_dir(&data.dir);
            let p = log_path(proc, &data.dir, portable, &user_logs());
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            p
        }
        #[cfg(not(windows))]
        _ => data.log_file(),
    };
    if let Err(e) = logging::init(&cfg.log.level, Some((&log_file, max_log)), p.verbose) {
        eprintln!("warning: {e}");
    }
    #[cfg(windows)]
    crate::crash::install(
        &data.dir,
        Some(&log_file),
        format!(
            "command={:?} theme={} lang={} quality={} kbps={} codec={} p2p={}",
            std::mem::discriminant(&p.command),
            cfg.ui.theme,
            cfg.ui.language,
            cfg.media.quality_mode,
            cfg.media.bitrate_kbps,
            cfg.media.codec,
            cfg.network.p2p
        ),
    );
    tracing::info!(version = env!("CARGO_PKG_VERSION"), dir = %data.dir.display(), "ArchDesk started");
    #[cfg(windows)]
    crate::host_keys::init(&data.dir);
    #[cfg(windows)]
    crate::call_history::init(&data.dir);
    #[cfg(windows)]
    crate::call_people::init(&data.dir);
    #[cfg(windows)]
    crate::call_consent::init(&data.dir);
    #[cfg(windows)]
    crate::relay_nodes::set_preference(&cfg.network.relay_node);
    #[cfg(windows)]
    crate::signal::PRESENCE_VISIBLE.store(
        cfg.ui.presence_visible,
        std::sync::atomic::Ordering::Relaxed,
    );
    // `[files] strong_verify`: BLAKE3 on outgoing files.
    archdesk_session::xfer::STRONG_VERIFY.store(
        cfg.files.strong_verify,
        std::sync::atomic::Ordering::Relaxed,
    );
    // `[media] memory_saver`: lean NV12 pool for this process (host / helper).
    #[cfg(windows)]
    archdesk_media_win::win::bench::LEAN_POOL
        .store(cfg.media.memory_saver, std::sync::atomic::Ordering::Relaxed);
    #[cfg(windows)]
    if matches!(p.command, Command::Ui | Command::TrayAgent) {
        let _ = std::thread::Builder::new()
            .name("clean-temp".into())
            .spawn(crate::clipboard_win::clean_temp);
    }
    #[cfg(windows)]
    if let Some(k) = p.crash_test.as_deref() {
        crate::crash::self_test(k);
    }

    match p.command {
        Command::Help | Command::Version => unreachable!(),
        #[cfg(windows)]
        Command::GenUpdateKey(_) | Command::SignUpdate { .. } => unreachable!(),
        #[cfg(windows)]
        Command::Ui => {
            crate::updates::set_startup(crate::updates::Startup {
                updated_from: p.updated_from.clone(),
                ack: p.update_ack.clone(),
            });
            platform::ui(&data, cfg)
        }
        #[cfg(not(windows))]
        Command::Ui => platform::ui(&data, cfg),
        #[cfg(windows)]
        Command::CheckUpdate => {
            println!("ArchDesk {}", env!("CARGO_PKG_VERSION"));
            crate::updates::warn_config_key(&cfg.updates);
            let key = crate::updates::builtin_key().map_err(|e| e.text())?;
            let src = crate::updates::source(&cfg.updates, &cfg.server.effective_url())
                .map_err(|e| e.text())?;
            println!("manifest: {}", src.manifest_url);
            match crate::updates::check(&src.manifest_url, key) {
                Ok(Some(u)) => {
                    println!(
                        "update available: {} ({}, sha256 {}, {} bytes)",
                        u.version,
                        u.url,
                        u.sha256,
                        u.size.map_or_else(|| "?".to_owned(), |n| n.to_string())
                    );
                    Ok(ExitCode::SUCCESS)
                }
                Ok(None) => {
                    println!("up to date");
                    Ok(ExitCode::SUCCESS)
                }
                Err(e) => Err(e),
            }
        }
        #[cfg(windows)]
        Command::AnswerCall(s) => {
            if let Ok(mut p) = crate::ui::PENDING_ANSWER.lock() {
                *p = Some(s);
            }
            platform::ui(&data, cfg)
        }
        #[cfg(windows)]
        Command::CollectLogs(out) => {
            let out = out.unwrap_or_else(|| {
                std::env::temp_dir()
                    .join(format!("ArchDesk-logs-{}.zip", archdesk_config::now_ms()))
            });
            let mut diag = crate::diag::report(&cfg, &data.log_file());
            diag.push_str("\n[service status]\n");
            diag.push_str(&crate::service_cli::status_text());
            let names = crate::collect::collect(&out, &data.dir, diag)?;
            println!(
                "{} file(s) + diagnostics.txt -> {}",
                names.len(),
                out.display()
            );
            for n in names {
                println!("  {n}");
            }
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::AppAudioTest(pid, secs) => {
            use archdesk_audio::Capture;
            let mut c = archdesk_media_win::win::audio::WasapiCapture::open(
                archdesk_audio::Source::Process(pid),
                "",
            )
            .map_err(|e| e.to_string())?;
            println!("process {pid}: capturing {:?}", c.format());
            let mut buf = Vec::new();
            for s in 0..secs {
                buf.clear();
                let end = std::time::Instant::now() + std::time::Duration::from_secs(1);
                while std::time::Instant::now() < end {
                    c.read(std::time::Duration::from_millis(100), &mut buf)?;
                }
                let peak = buf.iter().fold(0f32, |m, v| m.max(v.abs()));
                println!("  {s}s: {} samples, peak {peak:.3}", buf.len());
            }
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::AecTest(secs) => {
            use archdesk_media_win::win::aec;
            let (mic, spk) = (&cfg.audio.mic_device, &cfg.audio.playback_device);
            println!(
                "echo test: 2 s silence, then {secs} s of noise on the {} speakers (turn the volume up, no headphones)",
                if spk.is_empty() { "default" } else { "chosen" }
            );
            let r = aec::echo_test(secs, mic, spk).map_err(|e| e.to_string())?;
            println!("played:        {:6.1} dBFS", r.played_dbfs);
            let line = |name: &str, l: &aec::PathLevels| {
                println!(
                    "{name}  floor {:6.1} dBFS, during playback {:6.1} dBFS -> echo return loss {:5.1} dB",
                    l.floor_dbfs,
                    l.during_dbfs,
                    l.erl_db(r.played_dbfs)
                );
            };
            line("raw mic: ", &r.raw);
            match &r.aec {
                Ok(a) => {
                    line("AEC path:", a);
                    println!(
                        "echo cancellation removes {:.1} dB more than the raw path",
                        a.erl_db(r.played_dbfs) - r.raw.erl_db(r.played_dbfs)
                    );
                }
                Err(e) => println!("AEC path:  unavailable: {e}"),
            }
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::TrayAgent => crate::ui::agent::run(
            p.server.clone(),
            crate::ui::Paths {
                data_dir: data.dir.clone(),
                config: data.config_file.clone(),
                book: data.address_book(),
                identity: data.dir.join(IDENTITY_FILE),
            },
            cfg,
        ),
        #[cfg(windows)]
        Command::ShareTest(q) => {
            use archdesk_media_win::win::wgc::{Target, WindowCapture, supported};
            let wins = crate::share_sources::windows();
            for (h, t, app) in &wins {
                println!("  window {h:#x} {t} ({app})");
            }
            println!("window capture supported: {}", supported());
            let pick = wins.iter().find(|w| {
                let s = crate::share_sources::Source {
                    kind: crate::share_sources::Kind::Window(w.0),
                    title: w.1.clone(),
                    app: w.2.clone(),
                    thumb: None,
                    icon: None,
                };
                crate::share_sources::matches(&s, &q)
            });
            let Some((h, t, _)) = pick else {
                return Err("no matching window".into());
            };
            let mut wc = WindowCapture::open(Target::Window(*h), true, 8, 800, 1280, 720)
                .map_err(|e| e.to_string())?;
            let t0 = std::time::Instant::now();
            let (mut frames, mut bytes) = (0u32, 0usize);
            while t0.elapsed().as_secs() < 3 {
                for f in wc
                    .next(std::time::Duration::from_millis(100))
                    .map_err(|e| e.to_string())?
                {
                    frames += 1;
                    bytes += f.data.len();
                }
            }
            println!(
                "shared '{t}' at {:?}: {frames} frames, {} KB, state {:?}",
                wc.config(),
                bytes / 1024,
                wc.state
            );
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::CameraTest(secs) => {
            use archdesk_media_win::win::camera::{Camera, CameraError};
            use archdesk_media_win::win::encoder::{
                EncInput, EncoderParams, EncoderPref, H264Encoder,
            };
            let mut cam = match Camera::open("", 640, 360, 30) {
                Ok(c) => c,
                Err(CameraError::Blocked) => {
                    return Err("camera blocked by Windows privacy settings".into());
                }
                Err(CameraError::None) => return Err("no camera".into()),
                Err(CameraError::Busy) => return Err("camera busy (used by another app)".into()),
                Err(CameraError::Other(e)) => return Err(e),
            };
            let (w, h) = cam.size();
            let mut enc = H264Encoder::create(
                EncoderPref::Auto,
                None,
                EncoderParams {
                    width: w,
                    height: h,
                    fps: 30,
                    bitrate_kbps: 600,
                },
            )
            .map_err(|e| e.to_string())?;
            println!("camera: {} {w}x{h}, encoder: {}", cam.name, enc.info.name);
            let t0 = std::time::Instant::now();
            let (mut frames, mut bytes, mut n) = (0u32, 0usize, 0i64);
            while t0.elapsed().as_secs() < u64::from(secs) {
                if let Some(f) = cam.read().map_err(|e| e.to_string())? {
                    frames += 1;
                    let out = enc
                        .encode(EncInput::Nv12(&f), n * 333_333, n == 0)
                        .map_err(|e| e.to_string())?;
                    n += 1;
                    bytes += out.iter().map(|o| o.data.len()).sum::<usize>();
                }
            }
            let s = t0.elapsed().as_secs_f64();
            println!(
                "{frames} frames in {s:.1} s = {:.1} fps, H.264 {:.0} kbit/s",
                f64::from(frames) / s,
                bytes as f64 * 8.0 / s / 1000.0
            );
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::GpuProbeWire => {
            let _com = archdesk_media_win::win::ComGuard::init_mta();
            let _mf = archdesk_media_win::win::MfGuard::start().ok();
            print!("{}", archdesk_media_win::win::gpuinfo::probe().to_wire());
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::MemReport => {
            // Two processes, like a real session: the host encodes, the
            // controller decodes and presents.
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let file =
                std::env::temp_dir().join(format!("archdesk-mem-{}.h264", std::process::id()));
            let roles = if p.memory_saver {
                ["host-saver", "viewer-saver"]
            } else {
                ["host", "viewer"]
            };
            for role in roles {
                let st = std::process::Command::new(&exe)
                    .args(["--mem-report-role", role])
                    .arg(&file)
                    .status()
                    .map_err(|e| e.to_string())?;
                if !st.success() {
                    let _ = std::fs::remove_file(&file);
                    return Err(format!("{role} half failed"));
                }
            }
            let _ = std::fs::remove_file(&file);
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::MemRole(role, file) => {
            use archdesk_media_win::win::bench;
            // Memory saver: software encoder, 720p, two NV12 textures.
            let saver = role.ends_with("-saver");
            let (w, h) = if saver { (1280, 720) } else { (1920, 1080) };
            bench::LEAN_POOL.store(saver, std::sync::atomic::Ordering::Relaxed);
            let rows = if role.starts_with("host") {
                let pref = if saver {
                    archdesk_media_win::win::encoder::EncoderPref::Software
                } else {
                    archdesk_media_win::win::encoder::EncoderPref::Auto
                };
                bench::mem_report_host(w, h, pref, &file)
            } else {
                bench::mem_report_viewer(w, h, &file)
            }
            .map_err(|e| e.to_string())?;
            let (pm, wm) = archdesk_media_win::win::metrics::memory();
            let (ws, private) = (wm as f64 / 1048576.0, pm as f64 / 1048576.0);
            let mut prev = 0.0;
            println!("\n{role} process ({w}x{h})              private MB     delta");
            for (name, mb) in rows {
                println!("  {name:<40} {mb:>8.1} {:>+9.1}", mb - prev);
                prev = mb;
            }
            println!("  process now: working set {ws:.1} MB, private {private:.1} MB");
            Ok(ExitCode::SUCCESS)
        }
        Command::Paths => {
            println!("data dir     : {} ({:?})", data.dir.display(), data.kind);
            println!("config       : {}", data.config_file.display());
            println!("address book : {}", data.address_book().display());
            println!("log          : {}", data.log_file().display());
            println!("identity     : {}", data.dir.join(IDENTITY_FILE).display());
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        Command::ShowIdentity { service } => {
            let p = if service {
                crate::service_win::data_dir().join(IDENTITY_FILE)
            } else {
                data.dir.join(IDENTITY_FILE)
            };
            match crate::identity::Identity::load(&p) {
                Ok(Some(i)) => {
                    println!("file        : {}", p.display());
                    println!("{}", crate::identity::describe(&i));
                    Ok(ExitCode::SUCCESS)
                }
                Ok(None) => Err(format!("{}: no identity", p.display())),
                Err(e) if service && !crate::service_win::is_elevated() => Err(format!(
                    "{e}\n(the service identity needs an elevated prompt or SYSTEM)"
                )),
                Err(e) => Err(e),
            }
        }
        #[cfg(windows)]
        Command::AdoptId { id, yes, service } => {
            let target: archdesk_proto::DeviceId =
                id.parse().map_err(|e| format!("ID {id}: {e}"))?;
            let p = if service {
                crate::service_win::data_dir().join(IDENTITY_FILE)
            } else {
                data.dir.join(IDENTITY_FILE)
            };
            let cur = crate::identity::Identity::load(&p)?
                .ok_or_else(|| format!("{}: no identity", p.display()))?;
            println!("file        : {}", p.display());
            println!("{}", crate::identity::describe(&cur));
            println!("new ID      : {target} (same keys)");
            if !yes {
                println!(
                    "\nOnly after the server admin re-bound {target} to the identity key above\n(archdesk-server --admin-rebind-id {} --to-key <identity key>).\nRe-run with --yes to write it (a .bak copy of the file is kept).",
                    target.get()
                );
                return Ok(ExitCode::from(2));
            }
            let bak = crate::identity::adopt_id(&p, target, service)?;
            println!("written; backup: {}", bak.display());
            if service {
                println!("restart the service: sc stop ArchDeskSvc && sc start ArchDeskSvc");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::ResetIdentity => {
            let p = data.dir.join(IDENTITY_FILE);
            if let Ok(Some(i)) = crate::identity::Identity::load(&p) {
                return Err(format!(
                    "{} is readable (ID {}); nothing to reset",
                    p.display(),
                    i.device_id
                        .map_or_else(|| "not registered".into(), |d| d.to_string())
                ));
            }
            match crate::identity::reset(&p)? {
                Some(a) => println!(
                    "moved aside: {}\na new identity and a NEW ID are created at the next start",
                    a.display()
                ),
                None => println!("no identity file at {}", p.display()),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::BookList => {
            let book = AddressBook::load(&data.address_book()).map_err(|e| e.to_string())?;
            let list = book.list();
            if list.is_empty() {
                println!("(address book is empty)");
            }
            for e in list {
                println!(
                    "{}  {}{}{}",
                    e.device_id,
                    if e.favorite { "* " } else { "" },
                    e.name,
                    if e.notes.is_empty() {
                        String::new()
                    } else {
                        format!("  -- {}", e.notes.replace('\n', " / "))
                    }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::BookAdd { id, name, notes } => {
            let path = data.address_book();
            let mut book = AddressBook::load(&path).map_err(|e| e.to_string())?;
            book.add(id, &name, &notes, now_ms())
                .map_err(|e| e.to_string())?;
            book.save(&path).map_err(|e| e.to_string())?;
            println!("added {id} \"{name}\"");
            Ok(ExitCode::SUCCESS)
        }
        Command::BookRemove { id } => {
            let path = data.address_book();
            let mut book = AddressBook::load(&path).map_err(|e| e.to_string())?;
            let uid = book
                .find_by_device(id)
                .map(|e| e.uid.clone())
                .ok_or_else(|| format!("{id} is not in the address book"))?;
            book.remove(&uid, now_ms()).map_err(|e| e.to_string())?;
            book.save(&path).map_err(|e| e.to_string())?;
            println!("removed {id}");
            Ok(ExitCode::SUCCESS)
        }
        Command::TrustAdd { .. }
        | Command::TrustList
        | Command::TrustRemove { .. }
        | Command::SetPassword(_) => platform::trust(&p.command, &data.config_file),
        Command::NatProbe => {
            let server = p
                .server
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| cfg.server.effective_url());
            nat_probe(&server)
        }
        Command::MyId | Command::Nodes | Command::Listen { .. } | Command::Connect { .. } => {
            let server = p
                .server
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| Some(cfg.server.effective_url()).filter(|s| !s.trim().is_empty()))
                .ok_or(
                    "no signaling server: pass --server <url> or set [server] url in ArchDesk.toml",
                )?;
            let r = platform::signaling(
                &p,
                &cfg,
                &data.config_file,
                &server,
                &data.dir.join(IDENTITY_FILE),
            );
            // `--connect` started interactively (not scripted): when the
            // session is over, continue in the main window (reason shown,
            // Connect = reconnect) instead of just exiting.
            #[cfg(windows)]
            if let Command::Connect { id, seconds: None } = &p.command
                && !p.stats
                && INTERACTIVE.load(std::sync::atomic::Ordering::Relaxed)
            {
                if let Err(e) = &r {
                    crate::session_ui::remember_end(&id.to_string(), e);
                }
                return platform::ui(&data, cfg);
            }
            r
        }
        Command::ListDevices => platform::list_devices(),
        #[cfg(windows)]
        Command::GpuReport => {
            let _com = archdesk_media_win::win::ComGuard::init_mta();
            let _mf = archdesk_media_win::win::MfGuard::start().ok();
            let r = crate::graphics::report();
            println!("{}", r.text());
            let e = crate::graphics::choose(r, &cfg.graphics, false);
            println!("backends with [graphics] settings: {}", e.summary(r));
            for n in &e.notes {
                println!("  note: {n}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Bench(b) => platform::bench(&b, &cfg),
        Command::InstallService { sas, stage, reset } => platform::install_service(
            &data,
            sas,
            stage.as_deref(),
            reset,
            p.stage_owner.as_deref(),
        ),
        c @ (Command::UninstallService { .. }
        | Command::StopService { .. }
        | Command::ServiceStatus
        | Command::RevokeAll { .. }
        | Command::Audit
        | Command::Service
        | Command::Helper { .. }) => platform::service_cmd(&data, &c),
    }
}

/// `--nat-probe`: binding requests from one socket to both server ports.
fn nat_probe(server: &str) -> Result<ExitCode, String> {
    use archdesk_session::net::{Endpoint, Mapping, Rendezvous, relay_udp_addr};
    let rv = relay_udp_addr("", server)
        .ok_or("no server: pass --server <url> or set [server] url in ArchDesk.toml")?;
    let rendezvous = Rendezvous::new(rv, 0);
    println!(
        "server binding ports {} and {}",
        rv,
        rendezvous.alt.map_or("-".into(), |a| a.to_string())
    );
    let mut ep = Endpoint::bind_with(Some(rendezvous), true).map_err(|e| e.to_string())?;
    let ifs = crate::net_win::local_interfaces();
    ep.apply_interfaces(&ifs);
    println!("{}", ep.nat.describe());
    for i in &ifs {
        println!(
            "interface          {} /{} {:?}{} metric {} ({})",
            i.ip,
            i.prefix,
            i.class,
            if i.gateway { " gateway" } else { "" },
            i.metric,
            i.name
        );
    }
    // A second socket shows how the public port follows the local one.
    if let Ok(ep2) = Endpoint::bind_with(
        Some(Rendezvous {
            main: rv,
            alt: None,
        }),
        false,
    ) {
        println!(
            "second socket      local {} -> mapped {}",
            ep2.nat.local.map_or("-".into(), |a| a.to_string()),
            ep2.nat.mapped.map_or("-".into(), |a| a.to_string())
        );
    }
    println!(
        "candidates         {}",
        ep.candidates
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let verdict = match (ep.nat.mapping, ep.nat.ipv6.is_some()) {
        (_, true) => "direct IPv6 path possible when the peer has IPv6 too",
        (Mapping::Open | Mapping::Independent, _) => "direct IPv4 path likely (cone NAT)",
        (Mapping::Dependent, _) => {
            "direct IPv4 path only if the peer is not endpoint-dependent too; otherwise relay"
        }
        (Mapping::NoUdp, _) => "no UDP answer: WebSocket relay only",
        (Mapping::Unknown, _) => "unknown (the second server port did not answer)",
    };
    println!("verdict            {verdict}");
    Ok(ExitCode::SUCCESS)
}

/// One `[path]` line per transport report; `diag` adds the candidate pair table.
pub fn transport_lines(r: &archdesk_session::TransportReport, diag: bool) -> String {
    let mut s = format!(
        "[path] {} path={} direct={} nat={}/{} time-to-direct={} switches={} probes={} round={}",
        now_ms() / 1000,
        r.path.as_str(),
        r.direct.map_or("-".into(), |(a, k)| format!("{a} ({k})")),
        r.nat_local,
        r.nat_remote,
        r.direct_ms.map_or("-".into(), |m| format!("{m}ms")),
        r.switches,
        r.probes,
        r.round
    );
    if !r.fail.is_empty() {
        s.push_str(&format!(" reason=\"{}\"", r.fail));
    }
    if diag {
        s.push('\n');
        s.push_str(&r.table);
    }
    s
}

#[cfg(windows)]
mod platform;

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub fn service_cmd(_: &paths::DataDir, _: &Command) -> Result<ExitCode, String> {
        Err("the Windows service is available on Windows only".into())
    }
    pub fn install_service(
        _: &paths::DataDir,
        _: bool,
        _: Option<&std::path::Path>,
        _: bool,
        _: Option<&str>,
    ) -> Result<ExitCode, String> {
        Err("the Windows service is available on Windows only".into())
    }
    pub fn list_devices() -> Result<ExitCode, String> {
        Err("--list-devices is only available on Windows".into())
    }

    pub fn bench(_: &BenchArgs, _: &ClientConfig) -> Result<ExitCode, String> {
        Err("--bench-loopback is only available on Windows".into())
    }

    pub fn ui(_: &paths::DataDir, _: ClientConfig) -> Result<ExitCode, String> {
        Err("the window is only available on Windows (see --help)".into())
    }

    pub fn trust(_: &Command, _: &std::path::Path) -> Result<ExitCode, String> {
        Err("trusted devices are only available on Windows".into())
    }

    pub fn signaling(
        _: &Parsed,
        _: &ClientConfig,
        _: &std::path::Path,
        _: &str,
        _: &std::path::Path,
    ) -> Result<ExitCode, String> {
        Err("signaling commands are only available on Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn default_is_ui() {
        assert_eq!(parse(&[]).unwrap().command, Command::Ui);
    }

    /// #19: the crash self-test is an explicit hidden flag, not an env var.
    #[test]
    fn crash_test_flag() {
        assert_eq!(parse(&[]).unwrap().crash_test, None);
        for k in ["panic", "seh", "crt", "SEH"] {
            let p = parse(&args(&format!("--crash-test {k}"))).unwrap();
            assert_eq!(
                p.crash_test.as_deref(),
                Some(k.to_ascii_lowercase().as_str())
            );
            assert_eq!(p.command, Command::Ui);
        }
        assert!(parse(&args("--crash-test boom")).is_err());
        assert!(parse(&args("--crash-test")).is_err());
    }

    #[test]
    fn bench_options() {
        let p = parse(&args(
            "--config c.toml --bench-loopback --seconds 5 --synthetic 1920x1080 --codec tile --encoder sw --fps 15 --bitrate 2000 --no-window --metrics-csv m.csv --switch-test",
        ))
        .unwrap();
        assert_eq!(p.config, Some(PathBuf::from("c.toml")));
        let Command::Bench(b) = p.command else {
            panic!()
        };
        assert_eq!(b.seconds, 5);
        assert_eq!(b.synthetic, Some((1920, 1080)));
        assert_eq!(b.codec.as_deref(), Some("tile"));
        assert_eq!(b.encoder.as_deref(), Some("sw"));
        assert_eq!((b.fps, b.bitrate), (Some(15), Some(2000)));
        assert!(b.no_window && b.switch_test);
        assert_eq!(b.csv, Some(PathBuf::from("m.csv")));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(
            parse(&args("--seconds 5")).is_err(),
            "bench flag without --bench-loopback"
        );
        assert!(parse(&args("--bench-loopback --codec vp9")).is_err());
        assert!(parse(&args("--bench-loopback --fps fast")).is_err());
        assert!(parse(&args("--bench-loopback --synthetic 10x10")).is_err());
        assert!(parse(&args("--version --paths")).is_err());
        assert!(
            parse(&args("--address-book add 123456789 x")).is_err(),
            "bad checksum"
        );
        assert!(parse(&args("--frobnicate")).is_err());
    }

    #[test]
    fn address_book_commands() {
        let id = DeviceId::from_payload(12_345_678).unwrap();
        let s = id.get().to_string();
        let p = parse(&[
            "--address-book".into(),
            "add".into(),
            s.clone(),
            "Office PC".into(),
            "2nd floor".into(),
        ])
        .unwrap();
        assert_eq!(
            p.command,
            Command::BookAdd {
                id,
                name: "Office PC".into(),
                notes: "2nd floor".into()
            }
        );
        let p = parse(&["--address-book".into(), "remove".into(), s]).unwrap();
        assert_eq!(p.command, Command::BookRemove { id });
    }

    #[test]
    fn signaling_commands() {
        let p = parse(&args(
            "--server ws://127.0.0.1:8950/ws --listen --seconds 9",
        ))
        .unwrap();
        assert_eq!(p.server.as_deref(), Some("ws://127.0.0.1:8950/ws"));
        assert_eq!(p.command, Command::Listen { seconds: Some(9) });
        let id = DeviceId::from_payload(12_345_678).unwrap();
        let p = parse(&["--connect".into(), id.to_string()]).unwrap();
        assert_eq!(p.command, Command::Connect { id, seconds: None });
        assert_eq!(parse(&args("--my-id")).unwrap().command, Command::MyId);
        assert!(parse(&args("--connect 123456789")).is_err(), "bad checksum");
        assert!(parse(&args("--my-id --seconds 3")).is_err());
    }

    #[test]
    fn trust_commands() {
        let id = DeviceId::from_payload(12_345_678).unwrap();
        let s = id.to_string().replace(' ', "");
        let p = parse(&args(&format!("--trust add {s} office --stats"))).unwrap();
        assert_eq!(
            p.command,
            Command::TrustAdd {
                id,
                name: "office".into(),
                no_password: false,
            }
        );
        assert!(p.stats);
        let p = parse(&args(&format!("--trust add {s} --stats"))).unwrap();
        assert_eq!(
            p.command,
            Command::TrustAdd {
                id,
                name: String::new(),
                no_password: false,
            }
        );
        let p = parse(&args(&format!("--trust add {s} laptop --no-password"))).unwrap();
        assert_eq!(
            p.command,
            Command::TrustAdd {
                id,
                name: "laptop".into(),
                no_password: true,
            }
        );
        assert!(parse(&args("--no-password")).is_err());
        assert_eq!(
            parse(&args("--trust list")).unwrap().command,
            Command::TrustList
        );
        assert_eq!(
            parse(&args(&format!("--trust remove {s}")))
                .unwrap()
                .command,
            Command::TrustRemove { id }
        );
        assert!(parse(&args("--trust frob")).is_err());
        assert_eq!(
            parse(&args("--set-password abcdefghijk")).unwrap().command,
            Command::SetPassword(Some(Secret("abcdefghijk".into())))
        );
    }

    #[test]
    fn secret_line_reading() {
        let mut c = std::io::Cursor::new(b"Sup3r-Secret-1\r\nrest".to_vec());
        assert_eq!(read_line(&mut c).unwrap(), "Sup3r-Secret-1");
        assert!(read_line(&mut std::io::Cursor::new(Vec::new())).is_err());
        assert_eq!(
            parse(&args("--set-password -")).unwrap().command,
            Command::SetPassword(Some(Secret("-".into())))
        );
    }

    /// Passwords given on the command line never show up in `Debug` output
    /// (logs, crash reports, panic messages).
    #[test]
    fn cli_passwords_are_redacted() {
        for s in [
            "--set-password Sup3r-Secret-1",
            "--password Sup3r-Secret-1 --my-id",
        ] {
            let p = parse(&args(s)).unwrap();
            let dbg = format!("{p:?}");
            assert!(!dbg.contains("Sup3r-Secret-1"), "{dbg}");
        }
    }

    /// Security review M5: DLLs are never loaded by bare name through the
    /// default search order (exe folder, current dir, %PATH%).
    #[test]
    fn dlls_load_from_system32_only() {
        for (name, src) in [
            (
                "gpuinfo.rs",
                include_str!("../../../crates/media-win/src/win/gpuinfo.rs"),
            ),
            ("service_win.rs", include_str!("service_win.rs")),
            ("ui/host.rs", include_str!("ui/host.rs")),
            (
                "win/mod.rs",
                include_str!("../../../crates/media-win/src/win/mod.rs"),
            ),
        ] {
            assert!(
                !src.contains(&["LoadLibrary", "W("].concat()),
                "{name}: bare LoadLibraryW"
            );
        }
        assert!(include_str!("main.rs").contains("SetDefaultDllDirectories"));
        assert!(include_str!("../build.rs").contains("DEPENDENTLOADFLAG:0x800"));
    }

    /// One rule for the effective server: a non-empty `--server` wins over
    /// the config (also an empty one); blank / missing keeps the config's.
    #[test]
    fn server_override_rule() {
        let mut c = ClientConfig::default();
        c.server.url = String::new();
        apply_server_override(&mut c, Some(" wss://a/ws "));
        assert_eq!(c.server.url, "wss://a/ws");
        apply_server_override(&mut c, Some("  "));
        apply_server_override(&mut c, None);
        assert_eq!(c.server.url, "wss://a/ws");
        apply_server_override(&mut c, Some("wss://b/ws"));
        assert_eq!(c.server.url, "wss://b/ws");
    }

    #[test]
    fn service_commands() {
        let p = |s: &str| parse(&args(s)).map(|p| p.command);
        assert_eq!(
            p("--install-service --sas").unwrap(),
            Command::InstallService {
                sas: true,
                stage: None,
                reset: false
            }
        );
        assert_eq!(
            p("--install-service --stage C:\\x").unwrap(),
            Command::InstallService {
                sas: false,
                stage: Some(PathBuf::from("C:\\x")),
                reset: false
            }
        );
        assert_eq!(
            p("--install-service --reset-identity").unwrap(),
            Command::InstallService {
                sas: false,
                stage: None,
                reset: true
            }
        );
        assert_eq!(p("--reset-identity").unwrap(), Command::ResetIdentity);
        assert_eq!(
            p("--adopt-id 123456782 --yes --service-identity").unwrap(),
            Command::AdoptId {
                id: "123456782".into(),
                yes: true,
                service: true
            }
        );
        assert_eq!(
            p("--show-identity --service-identity").unwrap(),
            Command::ShowIdentity { service: true }
        );
        assert!(p("--yes").is_err());
        assert_eq!(
            p("--uninstall-service").unwrap(),
            Command::UninstallService { result: None }
        );
        assert_eq!(p("--service-status").unwrap(), Command::ServiceStatus);
        assert_eq!(
            p("--revoke-all --result r.txt").unwrap(),
            Command::RevokeAll {
                result: Some(PathBuf::from("r.txt"))
            }
        );
        assert_eq!(p("--audit").unwrap(), Command::Audit);
        assert_eq!(p("--service --config c.toml").unwrap(), Command::Service);
        assert_eq!(
            p("--helper --ipc 12,34").unwrap(),
            Command::Helper {
                ipc: "12,34".into()
            }
        );
        assert!(p("--sas").is_err());
        assert!(p("--ipc 1,2").is_err());
        assert!(p("--install-service --uninstall-service").is_err());
    }
    #[test]
    fn usage_mentions_every_command() {
        let u = usage();
        for c in [
            "--bench-loopback",
            "--list-devices",
            "--address-book",
            "--metrics-csv",
            "--paths",
            "--my-id",
            "--listen",
            "--connect",
            "--server",
        ] {
            assert!(u.contains(c), "{c}");
        }
    }

    #[test]
    fn stop_service_parses_and_its_elevated_step_has_no_console() {
        let p = |s: &str| parse(&args(s)).map(|p| p.command);
        assert_eq!(
            p("--stop-service").unwrap(),
            Command::StopService { result: None }
        );
        assert_eq!(
            p("--stop-service --result r.txt").unwrap(),
            Command::StopService {
                result: Some(PathBuf::from("r.txt"))
            }
        );
        assert!(p("--stop-service --uninstall-service").is_err());
        assert!(usage().contains("--stop-service"));
        assert_eq!(
            console_use(&args("--stop-service --result C:\\r.txt")),
            ConsoleUse::None
        );
        assert_eq!(
            console_use(&args("--stop-service")),
            ConsoleUse::ParentOrNew
        );
    }
}

#[cfg(test)]
mod update_cli_tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn update_commands_parse() {
        let p = parse(&args(
            "--sign-update --key k.key --file ArchDesk.exe --url https://h.example/a.exe --version 1.2.3 --out m.txt",
        ))
        .unwrap();
        assert_eq!(
            p.command,
            Command::SignUpdate {
                key: Some(PathBuf::from("k.key")),
                file: Some(PathBuf::from("ArchDesk.exe")),
                url: Some("https://h.example/a.exe".into()),
                version: Some("1.2.3".into()),
                out: Some(PathBuf::from("m.txt")),
            }
        );
        // `--version` alone is still the version command.
        assert_eq!(parse(&args("--version")).unwrap().command, Command::Version);
        assert!(parse(&args("--key k.key")).is_err());
        assert_eq!(
            parse(&args("--gen-update-key C:\\keys\\update.key"))
                .unwrap()
                .command,
            Command::GenUpdateKey(PathBuf::from("C:\\keys\\update.key"))
        );
        assert!(parse(&args("--gen-update-key")).is_err());
        assert_eq!(
            parse(&args("--check-update")).unwrap().command,
            Command::CheckUpdate
        );
        // The new process of an update: still the window, no console.
        let a = args("--updated-from 1.0.0 --update-ack Local\\ArchDesk-update-ack-1-ab");
        let p = parse(&a).unwrap();
        assert_eq!(p.command, Command::Ui);
        assert_eq!(p.updated_from.as_deref(), Some("1.0.0"));
        assert_eq!(
            p.update_ack.as_deref(),
            Some("Local\\ArchDesk-update-ack-1-ab")
        );
        assert_eq!(console_use(&a), ConsoleUse::None);
        for c in ["--gen-update-key x", "--check-update"] {
            assert_eq!(console_use(&args(c)), ConsoleUse::ParentOrNew, "{c}");
        }
        let u = usage();
        for f in ["--check-update", "--gen-update-key", "--sign-update"] {
            assert!(u.contains(f), "{f}");
        }
    }
}
