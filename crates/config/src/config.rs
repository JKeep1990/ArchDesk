//! `ArchDesk.toml` — client configuration.
//!
//! Every field has a default; unknown keys are ignored so that an older
//! client can read a config written by a newer one.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub log: LogConfig,
    pub server: ServerConfig,
    pub media: MediaConfig,
    pub ui: UiConfig,
    pub audio: AudioConfig,
    pub permissions: Permissions,
    pub files: FilesConfig,
    pub security: SecurityConfig,
    pub unattended: UnattendedConfig,
    pub network: NetworkConfig,
    pub graphics: GraphicsConfig,
    pub updates: UpdatesConfig,
    pub calls: CallsConfig,
}

/// Calls (1.11): incoming invitations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallsConfig {
    /// Ring (looping Windows "incoming call" sound) while an invitation shows.
    pub ring: bool,
    /// Do not disturb: invitations are not shown, only listed as missed.
    pub do_not_disturb: bool,
    /// Join invitations with the microphone muted.
    pub join_muted: bool,
    /// 1.12: keep the notifier agent (`--tray-agent`) running in this
    /// user's session while the unattended service runs, so invitations ring
    /// with the window closed.
    pub notifier: bool,
    /// An invitation while already in (or connecting to) a call: "ask" =
    /// toast with Join (switches calls) / Decline; "decline" = declined
    /// automatically and listed as missed.
    pub busy_policy: String,
    /// Share picker checkbox "Share computer sound" (off by default): PC
    /// sound is sent only while a share runs AND this is on (a window: that
    /// app's sound; a screen: all sound except ArchDesk's own).
    pub share_sound: bool,
}

/// Installer: puts `url` into the `[server]` section of a config text whose
/// server URL is missing or empty; every other line stays as it is. `None` =
/// already set (nothing to do).
pub fn fill_empty_server_url(text: &str, url: &str) -> Option<String> {
    let quoted = format!("url = {}", toml_quote(url));
    let mut out = Vec::new();
    let (mut in_server, mut seen_server, mut done) = (false, false, false);
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            if in_server && !done {
                out.push(quoted.clone());
                done = true;
            }
            in_server = t == "[server]";
            seen_server |= in_server;
        } else if in_server && !done && t.starts_with("url") && t[3..].trim_start().starts_with('=')
        {
            let v = t.split_once('=').map(|(_, v)| v.trim()).unwrap_or("");
            if v != "\"\"" && v != "''" && !v.is_empty() {
                return None;
            }
            out.push(quoted.clone());
            done = true;
            continue;
        }
        out.push(line.to_owned());
    }
    if in_server && !done {
        out.push(quoted.clone());
        done = true;
    }
    if !seen_server {
        out.push(String::new());
        out.push("[server]".into());
        out.push(quoted);
    } else if !done {
        return None;
    }
    Some(out.join("\n") + "\n")
}

fn toml_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Default for CallsConfig {
    fn default() -> Self {
        CallsConfig {
            ring: true,
            do_not_disturb: false,
            join_muted: false,
            notifier: true,
            busy_policy: "ask".into(),
            share_sound: false,
        }
    }
}

/// In-app updates (apps/archdesk/src/updates.rs). The manifest comes from
/// our own server: `[server] url` `wss://H/archdesk/ws` ->
/// `https://H/archdesk/dl/updates/manifest.txt` unless `manifest_url` is
/// set; the effective server URL is used ([`ServerConfig::effective_url`]);
/// no server URL = no update source (source builds contact nothing).
/// The trust key is compiled into the exe and can NOT be changed here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    /// Override of the derived manifest URL (https). Its host is the one the
    /// download URL must use.
    pub manifest_url: String,
    /// Ignored (a warning is logged): the update key is built into the exe.
    /// Kept so older configs that set it still load.
    pub public_key: String,
    /// Silent check ~30 s after start and every 24 h while the window runs;
    /// false = only the "Check for updates" button in Settings > About.
    pub auto_check: bool,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        UpdatesConfig {
            manifest_url: String::new(),
            public_key: String::new(),
            auto_check: true,
        }
    }
}

/// Graphics backends (Settings > General > Graphics & performance). The
/// UI renders in software by default (safe everywhere); hardware is opt-in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraphicsConfig {
    /// software | hardware
    pub ui_renderer: String,
    /// Adapter name for hardware paths; empty = pick the best automatically.
    pub adapter: String,
    /// auto | software | dxva2 | d3d11va
    pub video_decode: String,
    /// auto | software (WARP) | hardware (flip swap chain)
    pub presentation: String,
}

impl Default for GraphicsConfig {
    fn default() -> Self {
        GraphicsConfig {
            ui_renderer: "software".into(),
            adapter: String::new(),
            video_decode: "auto".into(),
            presentation: "auto".into(),
        }
    }
}

/// Trusted devices and the permanent password (ARCHITECTURE §5.6, minimal M5 slice).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// DPAPI-protected permanent password (hex); empty = none.
    pub permanent_password: String,
    #[serde(rename = "trusted")]
    pub trusted: Vec<TrustedDevice>,
    /// Controller: hide the session window from local screen capture
    /// (`WDA_EXCLUDEFROMCAPTURE`; Snipping Tool, recorders). Off by default.
    pub hide_from_capture: bool,
    /// Hide the call windows (call, incoming card / toast, share picker)
    /// from local screen capture too. Off by default; a whole-screen share
    /// always excludes the call window while it lasts (no mirror tunnel).
    pub hide_call_windows: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrustedDevice {
    /// 9-digit device ID.
    pub id: u32,
    /// Noise static key of the device (hex); empty = pinned on the first accepted connection.
    pub key: String,
    pub name: String,
    pub added_ms: u64,
    /// Connects with its pinned key alone: no password, no dialog.
    pub no_password: bool,
}

/// Unattended access through the Windows service (ARCHITECTURE §5.6, §7.1).
/// Edited in the user's config; `--install-service` copies it to the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnattendedConfig {
    /// Master switch: the service accepts trusted devices without consent.
    pub allow: bool,
    /// Balloon notification for the logged-on user when a session starts
    /// (the tray indicator is always shown while a user is present).
    pub notify_user: bool,
    /// Black the local monitors during unattended sessions (excluded from capture).
    pub privacy_curtain: bool,
    /// If the user's session is a disconnected RDP session, move it to the
    /// console so it can be captured (off: the controller sees the console).
    pub reconnect_rdp_to_console: bool,
    /// Ctrl+Alt+Del from the controller (SendSAS + SoftwareSASGeneration policy);
    /// set only through the consented wizard step / `--install-service --sas`.
    pub allow_sas: bool,
    /// Wrong permanent passwords per trusted device per 24 h before it is suspended.
    pub max_failures_per_day: u32,
    /// Opt-in: a device without a pinned key gets in by proving the permanent
    /// password alone (nobody is asked); its key is then pinned. Off: only
    /// devices with a pinned key are let in.
    pub allow_password_only: bool,
    /// Trusted devices may use the file manager / clipboard / chat in
    /// unattended sessions (still subject to `[permissions]`).
    pub allow_files: bool,
    pub allow_clipboard: bool,
    pub allow_chat: bool,
}

impl Default for UnattendedConfig {
    fn default() -> Self {
        UnattendedConfig {
            allow: true,
            notify_user: true,
            privacy_curtain: false,
            reconnect_rdp_to_console: false,
            allow_sas: false,
            max_failures_per_day: 20,
            allow_password_only: false,
            allow_files: true,
            allow_clipboard: true,
            allow_chat: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// auto | en | ru (`auto` follows the Windows UI language).
    pub language: String,
    /// auto | dark | light (`auto` follows the Windows app theme).
    pub theme: String,
    /// Accent colour: blue | green | amber | pink | violet.
    pub accent: String,
    /// Width of the session chat panel (DIP), remembered between launches.
    pub chat_width: u32,
    /// Show this PC as online to people who have it in their address book
    /// (presence lookups). Off by default.
    pub presence_visible: bool,
    /// Closing / minimising the main window keeps ArchDesk in the tray.
    pub tray: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        UiConfig {
            language: "auto".into(),
            theme: "auto".into(),
            accent: "blue".into(),
            chat_width: 320,
            presence_visible: false,
            tray: false,
        }
    }
}

/// Audio (ARCHITECTURE §7.2, milestone M8). Who may do what is decided by
/// `permissions.audio_out` / `permissions.microphone`; these are the defaults
/// and devices. (`send_speaker` / `allow_microphone` of older files are ignored.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Host: send this PC's sound to the controller (when `audio_out` is not `deny`).
    pub share_speaker: bool,
    /// Controller: ask for the remote sound when a session starts.
    pub receive_speaker: bool,
    /// Opus bitrate of the host sound, 24..128 kbit/s.
    pub bitrate_kbps: u32,
    /// Controller playback / microphone device id ("" = Windows default).
    pub playback_device: String,
    pub mic_device: String,
    /// Camera for calls (symbolic link; "" = the first camera).
    pub camera_device: String,
}

impl Default for AudioConfig {
    fn default() -> Self {
        AudioConfig {
            share_speaker: true,
            receive_speaker: true,
            bitrate_kbps: 40,
            playback_device: String::new(),
            mic_device: String::new(),
            camera_device: String::new(),
        }
    }
}

/// Host-side policy per feature: `allow` | `ask` | `deny` (ARCHITECTURE §7.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
    pub input: String,
    pub clipboard: String,
    pub files: String,
    pub audio_out: String,
    pub microphone: String,
    pub chat: String,
}

impl Default for Permissions {
    fn default() -> Self {
        let ask = || "ask".to_string();
        Permissions {
            input: ask(),
            clipboard: ask(),
            files: ask(),
            audio_out: ask(),
            microphone: "deny".into(),
            chat: "allow".into(),
        }
    }
}

/// Clipboard and file transfer (milestone M7). Stored now, used later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilesConfig {
    pub clipboard_sync: bool,
    /// Direction switches (both need clipboard_sync).
    pub clipboard_send: bool,
    pub clipboard_receive: bool,
    pub clipboard_max_mb: u32,
    /// Also send a BLAKE3 hash of each file (the receiver checks it besides
    /// the CRC-32). Off: packets are already authenticated end to end.
    pub strong_verify: bool,
    /// Empty = the user's Downloads folder.
    pub download_dir: String,
    /// Session screenshots; empty = Pictures\ArchDesk.
    pub screenshot_dir: String,
    /// Screenshot hotkey in the session window (F12, Ctrl+Shift+S; empty = none).
    pub screenshot_hotkey: String,
    /// Also copy each screenshot to the clipboard.
    pub screenshot_clipboard: bool,
    /// 0 = unlimited.
    pub speed_limit_kbps: u32,
    /// ask | rename | overwrite | skip | resume
    pub conflict: String,
}

impl Default for FilesConfig {
    fn default() -> Self {
        FilesConfig {
            clipboard_sync: true,
            clipboard_send: true,
            clipboard_receive: true,
            clipboard_max_mb: 32,
            strong_verify: false,
            download_dir: String::new(),
            screenshot_dir: String::new(),
            screenshot_hotkey: "F12".into(),
            screenshot_clipboard: false,
            speed_limit_kbps: 0,
            conflict: "ask".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    /// error | warn | info | debug | trace
    pub level: String,
    /// Log file rotation threshold (ARCHITECTURE §8: <= 5 MB).
    pub max_file_mb: u32,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Signaling endpoint, e.g. `wss://example.org/archdesk/ws` (used from M3).
    /// Empty = the build's built-in server ([`built_in_server`]), if any.
    /// The built-in address is never written here.
    pub url: String,
}

/// The signaling server compiled into this build: `ARCHDESK_DEFAULT_SERVER`
/// at build time (official release builds set it; source builds do not, and
/// then contact nothing until a server is configured). Trimmed; empty = none.
pub fn built_in_server() -> Option<&'static str> {
    option_env!("ARCHDESK_DEFAULT_SERVER")
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The one rule for the effective server URL: a non-empty configured URL
/// wins, otherwise the built-in default, otherwise none.
pub fn resolve_server_url(configured: &str, built_in: Option<&str>) -> Option<String> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Some(configured.to_owned());
    }
    built_in
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl ServerConfig {
    /// The URL to connect to ([`resolve_server_url`] with this build's
    /// built-in server); empty = no server. Use this for every network
    /// consumer; keep `url` itself (the user's value) for saving and for
    /// passing `--server` to child processes (same exe, same default).
    pub fn effective_url(&self) -> String {
        resolve_server_url(&self.url, built_in_server()).unwrap_or_default()
    }

    /// True when no URL is configured and the built-in server is used.
    pub fn uses_built_in(&self) -> bool {
        self.url.trim().is_empty() && built_in_server().is_some()
    }
}

/// Transport (ARCHITECTURE §4.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// auto | off. `off` = never try a direct path: relay only, our addresses
    /// are not sent to the peer.
    pub p2p: String,
    /// Debug: "" | p2p | relay-udp | relay-wss (`--force-path` overrides).
    pub force_path: String,
    /// A session without any packet from the peer stays alive this long
    /// (network change, hotspot drop) and resumes by itself; then it ends.
    pub resume_grace_secs: u32,
    /// Relay node for sessions: `auto` (lowest RTT x load, picked per
    /// session) or a node id from the server's list.
    pub relay_node: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        NetworkConfig {
            p2p: "auto".into(),
            force_path: String::new(),
            resume_grace_secs: 180,
            relay_node: "auto".into(),
        }
    }
}

impl NetworkConfig {
    pub fn p2p_enabled(&self) -> bool {
        !self.p2p.trim().eq_ignore_ascii_case("off")
    }
}

/// Defaults for the media pipeline. Nothing here assumes a particular GPU:
/// `encoder = "auto"` probes hardware H.264 MFTs of any vendor (NVENC, QSV,
/// AMF via Media Foundation), then the Microsoft software MFT, then the tile codec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// auto | speed | balance | quality | manual (ARCHITECTURE §4.4)
    pub quality_mode: String,
    /// Resolution cap (output height); 0 = native.
    pub max_height: u32,
    /// auto | h264 | tile
    pub codec: String,
    /// auto | hw | sw
    pub encoder: String,
    pub fps_max: u32,
    pub bitrate_kbps: u32,
    /// Software-encoder limits for weak CPUs (ARCHITECTURE §3.5: 720p / 15 fps).
    pub sw_max_height: u32,
    pub sw_fps_max: u32,
    /// Memory saver for weak PCs (host side): software H.264 encoder (no
    /// GPU encoder driver heap), at most `sw_max_height` / `sw_fps_max`,
    /// two NV12 textures instead of four.
    pub memory_saver: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            level: "info".into(),
            max_file_mb: 5,
        }
    }
}

impl Default for MediaConfig {
    fn default() -> Self {
        MediaConfig {
            quality_mode: "auto".into(),
            max_height: 0,
            codec: "auto".into(),
            encoder: "auto".into(),
            fps_max: 60,
            bitrate_kbps: 4000,
            sw_max_height: 720,
            sw_fps_max: 15,
            memory_saver: false,
        }
    }
}

/// Config loading failure.
#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "config I/O error: {e}"),
            ConfigError::Parse(e) => write!(f, "config parse error: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl ClientConfig {
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// `mine` with the changes others made meanwhile: every setting that is
    /// still as in `base` (what `mine` started from) comes from `disk`. So a
    /// window that saves its copy does not undo what was stored since, e.g. a
    /// device just allowed or revoked.
    pub fn merge(base: &Self, mine: &Self, disk: &Self) -> Self {
        fn go(base: &toml::Table, mine: &toml::Table, disk: &toml::Table) -> toml::Table {
            let mut out = toml::Table::new();
            for (k, m) in mine {
                let v = match (base.get(k), m, disk.get(k)) {
                    (
                        Some(toml::Value::Table(b)),
                        toml::Value::Table(m),
                        Some(toml::Value::Table(d)),
                    ) => toml::Value::Table(go(b, m, d)),
                    (b, m, Some(d)) if b == Some(m) => d.clone(),
                    // Removed meanwhile (an empty list is not written).
                    (b, m, None) if b == Some(m) => continue,
                    (_, m, _) => m.clone(),
                };
                out.insert(k.clone(), v);
            }
            for (k, d) in disk {
                if !mine.contains_key(k) && !base.contains_key(k) {
                    out.insert(k.clone(), d.clone());
                }
            }
            out
        }
        let table = |c: &Self| toml::Table::try_from(c);
        match (table(base), table(mine), table(disk)) {
            (Ok(b), Ok(m), Ok(d)) => go(&b, &m, &d).try_into().unwrap_or_else(|_| mine.clone()),
            _ => mine.clone(),
        }
    }

    /// Changes the file at `path` and returns what it holds now; an unreadable
    /// file is not touched.
    pub fn edit(path: &Path, f: impl FnOnce(&mut Self)) -> Result<Self, ConfigError> {
        let mut c = Self::load_or_create(path)?;
        f(&mut c);
        c.save(path)?;
        Ok(c)
    }

    /// Writes the config atomically (the settings window's OK/Apply).
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        crate::write_atomic(path, self.to_toml().as_bytes()).map_err(ConfigError::Io)
    }

    /// Loads the config; if the file does not exist, writes the defaults there
    /// (best effort) and returns them. A malformed file is an error and is
    /// never overwritten.
    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = ClientConfig::default();
                let _ = crate::write_atomic(path, cfg.to_toml().as_bytes());
                Ok(cfg)
            }
            Err(e) => Err(ConfigError::Io(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings opened, then a device was allowed (another thread wrote the
    /// file), then Settings saved a theme: both changes stay.
    #[test]
    fn merge_keeps_what_others_stored() {
        let dev = |id: u32| TrustedDevice {
            id,
            name: format!("pc {id}"),
            ..Default::default()
        };
        let mut base = ClientConfig::default();
        base.security.trusted = vec![dev(1), dev(2)];
        let mut mine = base.clone();
        mine.ui.theme = "dark".into();
        mine.media.bitrate_kbps = 1234;
        let mut disk = base.clone();
        disk.security.trusted.push(dev(3));
        disk.audio.mic_device = "{mic}".into();
        let m = ClientConfig::merge(&base, &mine, &disk);
        assert_eq!(m.ui.theme, "dark");
        assert_eq!(m.media.bitrate_kbps, 1234);
        assert_eq!(m.security.trusted.len(), 3);
        assert_eq!(m.audio.mic_device, "{mic}");
        // Revoked meanwhile: the old copy does not bring the devices back.
        disk.security.trusted.clear();
        let m = ClientConfig::merge(&base, &mine, &disk);
        assert!(m.security.trusted.is_empty());
        // From an empty list too.
        let empty = ClientConfig::default();
        let mut disk = empty.clone();
        disk.security.trusted.push(dev(7));
        let m = ClientConfig::merge(&empty, &empty, &disk);
        assert_eq!(m.security.trusted.len(), 1);
        // Both changed the same setting: the window's own choice wins.
        disk.ui.theme = "light".into();
        let m = ClientConfig::merge(&empty, &mine, &disk);
        assert_eq!(m.ui.theme, "dark");
        assert_eq!(ClientConfig::merge(&base, &base, &base), base);
    }

    /// Public builds contact nothing until configured (README privacy
    /// statement, CODE_SIGNING_POLICY.md): no built-in server, no update
    /// manifest, opt-in presence; a self-hoster sets `[server] url`.
    #[test]
    fn public_defaults_contact_nothing() {
        let c = ClientConfig::default();
        assert!(c.server.url.is_empty());
        assert!(c.updates.manifest_url.is_empty());
        assert!(c.updates.public_key.is_empty());
        assert!(!c.ui.presence_visible);
        let parsed: ClientConfig = toml::from_str("").unwrap();
        assert_eq!(parsed.server.url, "");
        let set: ClientConfig =
            toml::from_str("[server]\nurl = \"wss://desk.example.org/archdesk/ws\"\n").unwrap();
        assert_eq!(set.server.url, "wss://desk.example.org/archdesk/ws");
    }

    /// Password-only logins are opt-in; a file written before the key existed
    /// loads with the switch off.
    #[test]
    fn password_only_logins_are_off_by_default() {
        assert!(!ClientConfig::default().unattended.allow_password_only);
        let old: ClientConfig =
            toml::from_str("[unattended]\nallow = true\nmax_failures_per_day = 7\n").unwrap();
        assert!(!old.unattended.allow_password_only);
        assert_eq!(old.unattended.max_failures_per_day, 7);
        let on: ClientConfig =
            toml::from_str("[unattended]\nallow_password_only = true\n").unwrap();
        assert!(on.unattended.allow_password_only && on.unattended.allow);
        let back: ClientConfig = toml::from_str(&on.to_toml()).unwrap();
        assert!(back.unattended.allow_password_only);
    }

    /// Effective server: configured URL wins, else the built-in default,
    /// else none; blanks count as empty on both sides.
    #[test]
    fn server_url_resolution_rule() {
        let def = Some("wss://official.example/archdesk/ws");
        assert_eq!(resolve_server_url("", None), None);
        assert_eq!(resolve_server_url("  ", None), None);
        assert_eq!(resolve_server_url("", Some("  ")), None);
        assert_eq!(
            resolve_server_url("", def).as_deref(),
            Some("wss://official.example/archdesk/ws")
        );
        assert_eq!(
            resolve_server_url("  ", Some(" wss://official.example/archdesk/ws ")).as_deref(),
            Some("wss://official.example/archdesk/ws")
        );
        assert_eq!(
            resolve_server_url(" wss://own.example/ws ", def).as_deref(),
            Some("wss://own.example/ws")
        );
        assert_eq!(
            resolve_server_url("wss://own.example/ws", None).as_deref(),
            Some("wss://own.example/ws")
        );
    }

    /// The built-in default is resolved at use, never stored: saving a
    /// config with an empty URL keeps it empty, and the effective URL of a
    /// configured one is that URL whatever the build.
    #[test]
    fn built_in_server_is_never_written_to_the_config() {
        let dir = std::env::temp_dir().join(format!("archdesk-srvdef-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("ArchDesk.toml");
        let c = ClientConfig::default();
        let _ = c.server.effective_url();
        c.save(&p).unwrap();
        let back = ClientConfig::load_or_create(&p).unwrap();
        assert_eq!(back.server.url, "");
        let text = std::fs::read_to_string(&p).unwrap();
        if let Some(b) = built_in_server() {
            assert!(!text.contains(b), "built-in server leaked into the file");
            assert!(back.server.uses_built_in());
            assert_eq!(back.server.effective_url(), b);
        } else {
            assert!(!back.server.uses_built_in());
            assert_eq!(back.server.effective_url(), "");
        }
        let mut own = ClientConfig::default();
        own.server.url = "wss://own.example/ws".into();
        assert_eq!(own.server.effective_url(), "wss://own.example/ws");
        assert!(!own.server.uses_built_in());
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir(&dir);
    }

    /// The installer fills an empty server URL of the installed copy's
    /// config, leaving every other line alone; a set URL stays.
    #[test]
    fn installer_fills_only_an_empty_server_url() {
        let url = "wss://nl.example/archdesk/ws";
        let t = "# mine\n[ui]\ntheme = \"dark\"\n\n[server]\nurl = \"\"\ntimeout = 5\n\n[calls]\nring = false\n";
        let out = fill_empty_server_url(t, url).unwrap();
        assert!(out.contains("url = \"wss://nl.example/archdesk/ws\""));
        for keep in ["# mine", "theme = \"dark\"", "timeout = 5", "ring = false"] {
            assert!(out.contains(keep), "{keep} lost");
        }
        let c: ClientConfig = toml::from_str(&out).unwrap();
        assert_eq!(c.server.url, url);
        assert!(!c.calls.ring);
        // Already set: untouched.
        assert_eq!(
            fill_empty_server_url("[server]\nurl = \"wss://x/ws\"\n", url),
            None
        );
        // No [server] section / no url key: added.
        let a = fill_empty_server_url("[ui]\ntheme = \"light\"\n", url).unwrap();
        assert_eq!(toml::from_str::<ClientConfig>(&a).unwrap().server.url, url);
        let b = fill_empty_server_url("[server]\n[ui]\ntheme = \"light\"\n", url).unwrap();
        let cb: ClientConfig = toml::from_str(&b).unwrap();
        assert_eq!(
            (cb.server.url.as_str(), cb.ui.theme.as_str()),
            (url, "light")
        );
    }
    #[test]
    fn defaults_roundtrip() {
        let cfg = ClientConfig::default();
        let text = cfg.to_toml();
        assert_eq!(ClientConfig::from_toml(&text).unwrap(), cfg);
    }

    #[test]
    fn partial_and_unknown_keys() {
        let cfg = ClientConfig::from_toml(
            "[media]\nfps_max = 60\nfuture_key = 1\n[future_section]\nx = 2\n",
        )
        .unwrap();
        assert_eq!(cfg.media.fps_max, 60);
        assert_eq!(cfg.media.bitrate_kbps, 4000);
        assert_eq!(
            ClientConfig::default().media.fps_max,
            60,
            "60 fps by default"
        );
        assert_eq!(cfg.log.level, "info");
    }

    #[test]
    fn malformed_is_error() {
        assert!(ClientConfig::from_toml("[media\nfps_max=").is_err());
        assert!(ClientConfig::from_toml("[media]\nfps_max = \"fast\"").is_err());
    }

    #[test]
    fn load_or_create_writes_defaults_once() {
        let dir = std::env::temp_dir().join(format!("archdesk-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ArchDesk.toml");
        let cfg = ClientConfig::load_or_create(&path).unwrap();
        assert_eq!(cfg, ClientConfig::default());
        assert!(path.is_file());
        std::fs::write(&path, "[log]\nlevel = \"debug\"\n").unwrap();
        assert_eq!(
            ClientConfig::load_or_create(&path).unwrap().log.level,
            "debug"
        );
        std::fs::write(&path, "garbage = [").unwrap();
        assert!(ClientConfig::load_or_create(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "garbage = [");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
