//! Settings window (B): left navigation (7 tabs), right content built from
//! one row template (label + description left, control right in a fixed
//! column, so every control shares the same right edge), section headers,
//! disabled "soon" rows, footer with Cancel / Apply / OK and an unsaved
//! indicator. Bound to `ArchDesk.toml` exactly like the v1 dialog.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Instant;

use archdesk_config::config::ClientConfig;
use archdesk_proto::DeviceId;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, MenuItem, Spec, View};
use super::icons::Icon;
use super::layout::{Col, Rect, Row};
use super::main_win::{SVC_POLL_MS, Svc, svc_of, ua_toggle_on};
use super::message_box;
use super::scene::{Align, Btn, HitKind, Id, Ui};
use super::theme::{Accent, Color, RISE_DY, Theme, dur, ease, gap, icon, radius, size, ts};
use crate::strings::{S, tr, trf};

const LANGS: [&str; 3] = ["auto", "en", "ru"];
const THEMES: [&str; 3] = ["auto", "light", "dark"];
const LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];
const MODES: [&str; 5] = ["auto", "speed", "balance", "quality", "manual"];
const RES: [u32; 6] = [0, 2160, 1440, 1080, 720, 540];
const CODECS: [&str; 3] = ["auto", "h264", "tile"];
const ENCODERS: [&str; 3] = ["auto", "hw", "sw"];
const POLICIES: [&str; 3] = ["allow", "ask", "deny"];
const CONFLICTS: [&str; 5] = ["ask", "rename", "overwrite", "skip", "resume"];

const AUDIO_KBPS: [u32; 6] = [24, 32, 48, 64, 96, 128];
/// Bitrate slider range (kbit/s), logarithmic.
const BR_MIN: f32 = 500.0;
const BR_MAX: f32 = 50_000.0;

// ids
const NAV: Id = 1;
const OK: Id = 20;
/// Debounced auto-save after a change.
const T_APPLY: u32 = 1;
/// Level meter repaint while the Audio tab is open.
const T_METER: u32 = 2;
/// Audio tab index.
const TAB_AUDIO: usize = 2;

thread_local! {
    static METERING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Camera preview shown on the Audio tab.
    static PREVIEWING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DEVICES: std::cell::RefCell<crate::devices::Debounce> = std::cell::RefCell::new(crate::devices::Debounce::default());
}
const F_SERVER: Id = 30;
const F_PERM_PW: Id = 31;
const F_CLIP_MAX: Id = 32;
const F_DOWNLOAD: Id = 33;
const F_SPEED: Id = 34;
const F_BITRATE: Id = 35;
const F_SHOTDIR: Id = 36;
const F_SHOTKEY: Id = 37;
const SHOT_CLIP: Id = 224;
/// Per trusted device: connect without password (index = offset).
const TRUST_KEY: Id = 3000;
const G_UI: Id = 230;
const G_ADAPTER: Id = 231;
const G_DECODE: Id = 232;
const G_PRESENT: Id = 233;
const G_COPY: Id = 234;
const G_RESET: Id = 235;
const G_VULKAN: Id = 236;
const G_ENCODER: Id = 237;
const G_UI_V: [&str; 2] = ["software", "hardware"];
const G_DECODE_V: [&str; 4] = ["auto", "software", "dxva2", "d3d11va"];
const G_PRESENT_V: [&str; 3] = ["auto", "software", "hardware"];
/// Hover areas over row labels (tooltips).
const LABEL: Id = 2000;
const LANG: Id = 100;
const THEME: Id = 110;
const ACCENT: Id = 120;
const AUTOSTART: Id = 130;
const TRAY: Id = 131;
const UPDATES: Id = 132;
/// `[updates] auto_check`.
const UPD_AUTO: Id = 240;
/// Retry the service update after an in-app update (UAC).
const UPD_SVC: Id = 241;
const LOGLEVEL: Id = 133;
const MODE: Id = 140;
pub(crate) const BITRATE: Id = 141;
pub(crate) const FPS_ID: Id = 142;
const RES_ID: Id = 143;
const CODEC: Id = 144;
const ENCODER: Id = 145;
const P2P: Id = 146;
/// `[network] relay_node`: automatic or one relay node (1.9).
const RELAY_NODE: Id = 147;
/// `[ui] presence_visible`.
const PRESENCE: Id = 148;
const A_SHARE: Id = 150;
const A_RECV: Id = 151;
const A_MIC: Id = 152;
pub(crate) const A_KBPS: Id = 153;
const A_PLAY: Id = 154;
const A_MICDEV: Id = 155;
const A_CAMDEV: Id = 156;
const A_CAMPREV: Id = 157;
const A_CAMPRIV: Id = 158;
const C_RING: Id = 170;
const C_DND: Id = 171;
const C_MUTED: Id = 172;
const C_NOTIFIER: Id = 173;
const A_CAMREFRESH: Id = 159;
/// Debounced device refresh after WM_DEVICECHANGE.
const T_DEV: u32 = 3;
/// Service state poll while the window is visible (like the main window).
const T_SVC: u32 = 4;
const PERM: Id = 160;
pub(crate) const UA_ENABLE: Id = 190;
pub(crate) const UA_DISABLE: Id = 191;
pub(crate) const UA_REVOKE: Id = 192;
pub(crate) const UA_AUDIT: Id = 193;
const UA_ALLOW: Id = 194;
const UA_NOTIFY: Id = 195;
pub(crate) const UA_CURTAIN: Id = 196;
const UA_RDP: Id = 197;
const LOCKOUT: Id = 198;
const UA_FILES: Id = 220;
const UA_CLIP: Id = 221;
const UA_CHAT: Id = 222;
const UA_PW_ONLY: Id = 226;
const HIDE_CAP: Id = 223;
const HIDE_CALLS: Id = 225;
const CLIP_SYNC: Id = 200;
const CLIP_SEND: Id = 201;
const CLIP_RECV: Id = 202;
const CONFLICT: Id = 203;
const F_STRONG: Id = 204;
const LICENSES: Id = 210;
const DIAG: Id = 211;
const NETCHECK: Id = 212;

pub const TABS: [(S, Icon); 7] = [
    (S::TabGeneral, Icon::Gear),
    (S::TabQuality, Icon::Chart),
    (S::TabAudio, Icon::Speaker),
    (S::TabPermissions, Icon::Person),
    (S::TabSecurity, Icon::Shield),
    (S::TabFiles, Icon::Folder),
    (S::TabAbout, Icon::Info),
];

fn idx(list: &[&str], v: &str) -> usize {
    list.iter()
        .position(|x| x.eq_ignore_ascii_case(v))
        .unwrap_or(0)
}

/// Bitrate a non-manual quality mode uses (same presets as the toolbar).
fn preset_kbps(mode: &str) -> u32 {
    match mode {
        "speed" => 1500,
        "balance" => 4000,
        "quality" => 10_000,
        _ => 8000,
    }
}

fn kbps_frac(k: u32) -> f32 {
    ((k as f32).clamp(BR_MIN, BR_MAX) / BR_MIN).ln() / (BR_MAX / BR_MIN).ln()
}

fn frac_kbps(f: f32) -> u32 {
    let k = BR_MIN * (BR_MAX / BR_MIN).powf(f.clamp(0.0, 1.0));
    let step = if k < 10_000.0 { 100.0 } else { 500.0 };
    ((k / step).round() * step) as u32
}

pub(crate) fn mbps(k: u32) -> String {
    let v = k as f32 / 1000.0;
    if v < 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

// ------------------------------------------------- unattended service row

/// Service row of Settings > Security (2026-11-29): the toggle follows the
/// same rule as the main window (`main_win::ua_toggle_on`); Remove only
/// while the service is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UaRow {
    pub on: bool,
    pub status: S,
    pub remove: bool,
}

pub(crate) fn ua_row(svc: Svc, stopping: bool, allowed: Option<bool>) -> UaRow {
    let on = ua_toggle_on(svc, allowed);
    let status = match svc {
        Svc::NotInstalled => S::SvcRowNotInstalled,
        Svc::Running if on => S::SvcRowRunning,
        Svc::Running => S::SvcRowRunningOff,
        Svc::Stopped => S::SvcRowStopped,
        Svc::Starting if stopping => S::SvcRowStopping,
        Svc::Starting => S::SvcRowStarting,
    };
    UaRow {
        on,
        status,
        remove: svc != Svc::NotInstalled,
    }
}

/// What a click on the service toggle does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UaToggle {
    /// Off -> on: install / update and start (`service_cli::install_run`).
    Enable,
    /// On -> off: stop, manual start, stays installed (`service_cli::stop_run`).
    Stop,
}

/// None while a start / stop is pending (the click waits for the result).
pub(crate) fn ua_toggle_action(svc: Svc, allowed: Option<bool>) -> Option<UaToggle> {
    match svc {
        Svc::Starting => None,
        _ if ua_toggle_on(svc, allowed) => Some(UaToggle::Stop),
        _ => Some(UaToggle::Enable),
    }
}

/// Install folder from the SCM command line (`"C:\..\ArchDesk.exe" --service ...`).
pub(crate) fn install_dir(image: &str) -> Option<String> {
    let s = image.trim();
    let exe = match s.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => s.split(' ').next()?,
    };
    let dir = Path::new(exe).parent()?.to_str()?;
    (!dir.is_empty()).then(|| dir.to_owned())
}

// ---------------------------------------------------------------- model

pub struct SettingsModel {
    pub tab: usize,
    pub base: ClientConfig,
    pub cfg: ClientConfig,
    pub server: String,
    pub perm_pw: String,
    pub clip_max: String,
    pub download: String,
    pub speed: String,
    pub shot_dir: String,
    pub shot_key: String,
    pub dirty: bool,
    /// A text field changed: saved when it loses focus / Enter.
    pub dirty_text: bool,
    pub bitrate_text: String,
    pub saved_at: Option<Instant>,
    /// Row label -> (enabled, when it last flipped): subtle fade on change.
    pub deps: std::collections::HashMap<String, (bool, Instant)>,
    /// Short service row text ("Running · C:\Program Files\ArchDesk").
    pub ua_status: String,
    /// Real service state (same rule as the main window's toggle).
    pub svc: Svc,
    /// Pending state is a stop (text "Stopping…").
    pub svc_stopping: bool,
    /// `[unattended] allow` of the service's own config (None = unreadable).
    pub svc_allow: Option<bool>,
    /// SCM command line of the service (row tooltip only).
    pub svc_image: String,
    pub play: Vec<(String, String)>,
    pub mic: Vec<(String, String)>,
    pub cams: Vec<(String, String)>,
    /// What Windows reports about the camera (Settings > Audio).
    pub cam_status: Option<crate::devices::CamStatus>,
    pub my_id: String,
    pub data_dir: String,
    pub scroll: i32,
    pub tab_at: Option<Instant>,
    pub toggle_at: Option<(Id, Instant)>,
    content_h: i32,
    view_h: i32,
    edit_focus: Option<Id>,
}

impl SettingsModel {
    pub fn new(
        cfg: &ClientConfig,
        my_id: Option<DeviceId>,
        data_dir: &Path,
        devices: bool,
    ) -> SettingsModel {
        let list = |capture: bool, current: &str| audio_list(capture, current, devices);
        SettingsModel {
            tab: 0,
            base: cfg.clone(),
            cfg: cfg.clone(),
            server: cfg.server.url.clone(),
            perm_pw: String::new(),
            clip_max: cfg.files.clipboard_max_mb.to_string(),
            download: cfg.files.download_dir.clone(),
            speed: cfg.files.speed_limit_kbps.to_string(),
            shot_dir: cfg.files.screenshot_dir.clone(),
            shot_key: cfg.files.screenshot_hotkey.clone(),
            dirty: false,
            dirty_text: false,
            bitrate_text: mbps(cfg.media.bitrate_kbps),
            saved_at: None,
            deps: std::collections::HashMap::new(),
            ua_status: tr(S::SvcRowNotInstalled).to_owned(),
            svc: Svc::NotInstalled,
            svc_stopping: false,
            svc_allow: None,
            svc_image: String::new(),
            play: list(false, &cfg.audio.playback_device),
            mic: list(true, &cfg.audio.mic_device),
            cams: if devices {
                cam_list()
            } else {
                vec![(String::new(), tr(S::FirstCamera).to_owned())]
            },
            cam_status: devices.then(|| cam_status(&cfg.audio.camera_device)),
            my_id: my_id.map_or_else(|| tr(S::NoId).to_owned(), |i| i.to_string()),
            data_dir: data_dir.display().to_string(),
            scroll: 0,
            tab_at: None,
            toggle_at: None,
            content_h: 0,
            view_h: 0,
            edit_focus: None,
        }
    }

    /// Stores a service query result; true = the row changed.
    pub fn set_service(
        &mut self,
        svc: Svc,
        stopping: bool,
        allowed: Option<bool>,
        image: &str,
    ) -> bool {
        let before = (self.svc, self.svc_stopping, self.svc_allow);
        self.svc = svc;
        self.svc_stopping = stopping && svc == Svc::Starting;
        self.svc_allow = allowed;
        self.svc_image = image.to_owned();
        let r = ua_row(svc, self.svc_stopping, allowed);
        self.ua_status = match install_dir(image).filter(|_| svc != Svc::NotInstalled) {
            Some(d) => format!("{} \u{00b7} {d}", tr(r.status)),
            None => tr(r.status).to_owned(),
        };
        before != (self.svc, self.svc_stopping, self.svc_allow)
    }

    /// Opacity factor of a row whose enabled state may just have flipped.
    fn dep_fade(&mut self, key: &str, enabled: bool, now: Instant, motion: bool) -> f32 {
        let e = self
            .deps
            .entry(key.to_owned())
            .or_insert((enabled, now - std::time::Duration::from_secs(1)));
        if e.0 != enabled {
            *e = (enabled, now);
        }
        if !motion {
            return 1.0;
        }
        let t =
            (now.saturating_duration_since(e.1).as_secs_f32() * 1000.0 / dur::BASE as f32).min(1.0);
        0.6 + 0.4 * ease::out(t)
    }

    /// Validated config from the draft.
    pub fn collect(&self) -> Result<ClientConfig, String> {
        let num = |v: &str, what: S, range: std::ops::RangeInclusive<u32>| {
            v.trim()
                .parse::<u32>()
                .ok()
                .filter(|v| range.contains(v))
                .ok_or_else(|| trf(S::BadNumber, &[tr(what)]))
        };
        let mut c = self.cfg.clone();
        c.server.url = self.server.trim().to_owned();
        c.files.clipboard_max_mb = num(&self.clip_max, S::ClipMax, 1..=1024)?;
        c.files.download_dir = self.download.trim().to_owned();
        c.files.screenshot_dir = self.shot_dir.trim().to_owned();
        let k = self.shot_key.trim();
        if !k.is_empty() && archdesk_media_win::win::render::parse_hotkey(k).is_none() {
            return Err(trf(S::BadHotkey, &[k]));
        }
        c.files.screenshot_hotkey = k.to_owned();
        c.files.speed_limit_kbps = num(&self.speed, S::SpeedLimit, 0..=10_000_000)?;
        if !self.perm_pw.is_empty() {
            let n = archdesk_session::crypto::normalize_password(&self.perm_pw);
            if n.chars().count() < crate::unattended::PERMANENT_PW_MIN {
                return Err(tr(S::UaNoPassword).into());
            }
            let blob = crate::identity::protect(n.as_bytes())?;
            c.security.permanent_password = crate::session_win::hex(&blob);
        }
        Ok(c)
    }

    fn perm(&self, i: usize) -> &str {
        let p = &self.cfg.permissions;
        match i {
            0 => &p.input,
            1 => &p.clipboard,
            2 => &p.files,
            3 => &p.audio_out,
            4 => &p.microphone,
            _ => &p.chat,
        }
    }

    fn set_perm(&mut self, i: usize, v: &str) {
        let p = &mut self.cfg.permissions;
        let slot = match i {
            0 => &mut p.input,
            1 => &mut p.clipboard,
            2 => &mut p.files,
            3 => &mut p.audio_out,
            4 => &mut p.microphone,
            _ => &mut p.chat,
        };
        *slot = v.to_owned();
    }

    fn toggle_value(&self, id: Id) -> bool {
        let c = &self.cfg;
        match id {
            A_SHARE => c.audio.share_speaker,
            A_RECV => c.audio.receive_speaker,
            A_MIC => !c.permissions.microphone.eq_ignore_ascii_case("deny"),
            UA_ALLOW => c.unattended.allow,
            UA_NOTIFY => c.unattended.notify_user,
            UA_CURTAIN => c.unattended.privacy_curtain,
            UA_RDP => c.unattended.reconnect_rdp_to_console,
            UA_FILES => c.unattended.allow_files,
            UA_CLIP => c.unattended.allow_clipboard,
            UA_CHAT => c.unattended.allow_chat,
            UA_PW_ONLY => c.unattended.allow_password_only,
            HIDE_CAP => c.security.hide_from_capture,
            HIDE_CALLS => c.security.hide_call_windows,
            AUTOSTART => crate::autostart::enabled(),
            PRESENCE => c.ui.presence_visible,
            TRAY => c.ui.tray,
            C_RING => c.calls.ring,
            C_DND => c.calls.do_not_disturb,
            C_MUTED => c.calls.join_muted,
            C_NOTIFIER => c.calls.notifier,
            UPD_AUTO => c.updates.auto_check,
            SHOT_CLIP => c.files.screenshot_clipboard,
            CLIP_SYNC => c.files.clipboard_sync,
            CLIP_SEND => c.files.clipboard_send,
            CLIP_RECV => c.files.clipboard_receive,
            F_STRONG => c.files.strong_verify,
            k if (TRUST_KEY..TRUST_KEY + 100).contains(&k) => c
                .security
                .trusted
                .get((k - TRUST_KEY) as usize)
                .is_some_and(|d| d.no_password),
            _ => false,
        }
    }

    fn flip(&mut self, id: Id) {
        let on = !self.toggle_value(id);
        let c = &mut self.cfg;
        if (TRUST_KEY..TRUST_KEY + 100).contains(&id) {
            if let Some(d) = c.security.trusted.get_mut((id - TRUST_KEY) as usize) {
                d.no_password = on;
            }
            self.dirty = true;
            return;
        }
        match id {
            A_SHARE => c.audio.share_speaker = on,
            A_RECV => c.audio.receive_speaker = on,
            A_MIC => c.permissions.microphone = if on { "ask" } else { "deny" }.into(),
            UA_ALLOW => c.unattended.allow = on,
            UA_NOTIFY => c.unattended.notify_user = on,
            UA_CURTAIN => c.unattended.privacy_curtain = on,
            UA_RDP => c.unattended.reconnect_rdp_to_console = on,
            UA_FILES => c.unattended.allow_files = on,
            UA_CLIP => c.unattended.allow_clipboard = on,
            UA_CHAT => c.unattended.allow_chat = on,
            UA_PW_ONLY => c.unattended.allow_password_only = on,
            HIDE_CAP => c.security.hide_from_capture = on,
            HIDE_CALLS => c.security.hide_call_windows = on,
            PRESENCE => c.ui.presence_visible = on,
            TRAY => c.ui.tray = on,
            C_RING => c.calls.ring = on,
            C_DND => c.calls.do_not_disturb = on,
            C_MUTED => c.calls.join_muted = on,
            C_NOTIFIER => c.calls.notifier = on,
            UPD_AUTO => c.updates.auto_check = on,
            AUTOSTART => {
                // Applied at once (per-user Run key), not part of ArchDesk.toml.
                if let Err(e) = crate::autostart::set(on) {
                    tracing::warn!(error = %e, "autostart");
                }
                return;
            }
            SHOT_CLIP => c.files.screenshot_clipboard = on,
            CLIP_SYNC => c.files.clipboard_sync = on,
            CLIP_SEND => c.files.clipboard_send = on,
            CLIP_RECV => c.files.clipboard_receive = on,
            F_STRONG => c.files.strong_verify = on,
            _ => return,
        }
        self.dirty = true;
    }
}

// --------------------------------------------------------- row template

enum Ctl {
    Toggle(Id, bool),
    Select(Id, String),
    Seg(Id, Vec<String>, usize),
    Field(Id, String, String, bool),
    Button(Id, String, Btn),
    /// Slider + numeric field (Mbit/s).
    SliderField(Id, f32, Id, String),
    Swatches(Id, usize),
    Value(String),
    /// Level bars (label, 0..1), e.g. microphone and speakers.
    Meters(Vec<(String, f32)>),
    /// Several buttons right-aligned (last item rightmost).
    Buttons(Vec<(Id, String, Btn)>),
    /// Camera preview: Show/Hide button and the picture (or an error).
    Preview(
        Id,
        bool,
        Option<Result<crate::call_video::VideoFrame, String>>,
    ),
}

struct RowSpec {
    label: String,
    desc: Option<(String, bool)>,
    icon: Option<Icon>,
    ctl: Ctl,
    enabled: bool,
    soon: bool,
    /// Hover / focus tooltip (or why the row is disabled).
    tip: Option<String>,
}

fn row(label: impl Into<String>, ctl: Ctl) -> RowSpec {
    RowSpec {
        label: label.into(),
        desc: None,
        icon: None,
        ctl,
        enabled: true,
        soon: false,
        tip: None,
    }
}

impl RowSpec {
    fn desc(mut self, d: impl Into<String>) -> RowSpec {
        self.desc = Some((d.into(), false));
        self
    }
    fn value_desc(mut self, d: impl Into<String>) -> RowSpec {
        self.desc = Some((d.into(), true));
        self
    }
    fn icon(mut self, i: Icon) -> RowSpec {
        self.icon = Some(i);
        self
    }
    fn soon(mut self) -> RowSpec {
        self.soon = true;
        self.enabled = false;
        self.tip = Some(tr(S::TipSoon).to_owned());
        self
    }
    fn tip(mut self, s: S) -> RowSpec {
        self.tip = Some(tr(s).to_owned());
        self
    }
    fn tip_text(mut self, s: String) -> RowSpec {
        self.tip = Some(s);
        self
    }
    /// Disabled while `on` is false; the tooltip then says why.
    fn dep(mut self, on: bool, why: S) -> RowSpec {
        if !on {
            self.enabled = false;
            self.tip = Some(tr(why).to_owned());
        }
        self
    }
}

/// Geometry shared by every row of a card.
struct RowGeo {
    pad: i32,
    ctl_w: i32,
    gap: i32,
}

fn geo(ui: &Ui) -> RowGeo {
    RowGeo {
        pad: ui.px(gap::ROW_X),
        ctl_w: ui.px(size::CONTROL_COL),
        gap: ui.px(gap::FIELD),
    }
}

/// Label column rectangle of a row (text start .. control column).
fn label_w(ui: &Ui, card_w: i32, has_icon: bool) -> i32 {
    let g = geo(ui);
    let mut w = card_w - 2 * g.pad - g.ctl_w - g.gap;
    if has_icon {
        w -= ui.px(icon::S) + ui.px(gap::CONTROL_X);
    }
    w
}

/// Buttons that do not fit the control column go below the text, one per
/// line, right-aligned (long localized labels never draw over the text).
fn stacked(ui: &Ui, r: &RowSpec) -> Option<usize> {
    let Ctl::Buttons(list) = &r.ctl else {
        return None;
    };
    let total: i32 = list
        .iter()
        .map(|(_, l, _)| ui.button_w(l, None, ts::SMALL_STRONG))
        .sum::<i32>()
        + ui.px(gap::INLINE) * (list.len() as i32 - 1).max(0);
    (total > geo(ui).ctl_w).then_some(list.len())
}

/// Text block height (label + description) at width `lw`.
fn text_block_h(ui: &Ui, r: &RowSpec, lw: i32) -> i32 {
    let mut h = ui.text_h(&r.label, ts::BODY, lw);
    if let Some((d, _)) = &r.desc {
        h += ui.px(gap::TIGHT) + ui.text_h(d, ts::CAPTION, lw);
    }
    h
}

fn row_h(ui: &Ui, r: &RowSpec, card_w: i32) -> i32 {
    let pad_y = 2 * ui.px(super::theme::sp::S8);
    if let Some(n) = stacked(ui, r) {
        let mut lw = card_w - 2 * geo(ui).pad;
        if r.icon.is_some() {
            lw -= ui.px(icon::S) + ui.px(gap::CONTROL_X);
        }
        let n = n as i32;
        let buttons = n * ui.px(size::COMPACT) + (n - 1) * ui.px(gap::INLINE);
        return text_block_h(ui, r, lw) + ui.px(gap::FIELD) + buttons + pad_y;
    }
    let lw = label_w(ui, card_w, r.icon.is_some());
    (text_block_h(ui, r, lw) + pad_y).max(ui.px(size::ROW))
}

fn draw_row(ui: &mut Ui, r: Rect, spec: &RowSpec, m: &SettingsModel, last: bool, label_id: Id) {
    let first_hit = ui.scene.hits.len();
    draw_row_inner(ui, r, spec, m, last);
    if let Some(tip) = &spec.tip {
        for h in &mut ui.scene.hits[first_hit..] {
            if h.tip.is_none() {
                h.tip = Some(tip.clone());
            }
        }
        // The label area explains the setting too (stacked rows: the text
        // block above the buttons).
        let g = geo(ui);
        let lr = if stacked(ui, spec).is_some() {
            let top = ui.px(super::theme::sp::S8);
            let full = r.pad(g.pad, top, g.pad, 0);
            full.with_h(text_block_h(ui, spec, full.w))
        } else {
            r.pad(g.pad, 0, g.pad + g.ctl_w + g.gap, 0)
        };
        ui.hit(label_id, lr, HitKind::Area, true);
        ui.tip(label_id, tip);
    }
}

fn draw_row_inner(ui: &mut Ui, r: Rect, spec: &RowSpec, m: &SettingsModel, last: bool) {
    let p = ui.th.p;
    let g = geo(ui);
    if !last {
        ui.hline(r.x, r.bottom() - ui.s.hair(), r.w, p.divider);
    }
    let inner = r.pad(g.pad, 0, g.pad, 0);
    let ctl = inner.right_part(g.ctl_w);
    let stack = stacked(ui, spec);
    let mut lr = if stack.is_some() {
        // Full width, from the top; the buttons follow below.
        let top = ui.px(super::theme::sp::S8);
        inner.pad(0, top, 0, top)
    } else {
        inner.pad(0, 0, g.ctl_w + g.gap, 0)
    };
    if let Some(i) = spec.icon {
        let isz = ui.px(icon::S);
        let ir = lr.left_part(isz).vcenter(isz);
        ui.icon(ir, i, if spec.enabled { p.text4 } else { p.disabled });
        lr = lr.pad(isz + ui.px(gap::CONTROL_X), 0, 0, 0);
    }
    let lh = ui.text_h(&spec.label, ts::BODY, lr.w);
    let dh = spec.desc.as_ref().map_or(0, |(d, _)| {
        ui.px(gap::TIGHT) + ui.text_h(d, ts::CAPTION, lr.w)
    });
    let tb = if stack.is_some() {
        lr.with_h(lh + dh)
    } else {
        lr.vcenter(lh + dh)
    };
    let lc = if spec.enabled { p.text2 } else { p.disabled };
    ui.text_wrap(tb.with_h(lh), &spec.label, ts::BODY, lc);
    if spec.soon {
        let tw = ui.text_w(&spec.label, ts::BODY).min(tb.w);
        let bw = ui.badge_w(tr(S::Soon));
        let bh = ui.px(size::BADGE_H);
        let br = Rect::new(tb.x + tw + ui.px(gap::INLINE), tb.y, bw, ui.line(ts::BODY)).vcenter(bh);
        if br.right() <= lr.right() {
            ui.badge(br, tr(S::Soon));
        }
    }
    if let Some((d, accent)) = &spec.desc {
        let dr = Rect::new(
            tb.x,
            tb.y + lh + ui.px(gap::TIGHT),
            tb.w,
            dh - ui.px(gap::TIGHT),
        );
        let dc = if *accent {
            p.accent
        } else if spec.enabled {
            p.text5
        } else {
            p.disabled
        };
        let st = if *accent {
            ts::CAPTION_STRONG
        } else {
            ts::CAPTION
        };
        ui.text_wrap(dr, d, st, dc);
    }
    let ch = ui.px(size::COMPACT);
    let en = spec.enabled;
    match &spec.ctl {
        Ctl::Toggle(id, on) => {
            let tr_ = ctl
                .right_part(ui.px(size::TOGGLE_W))
                .vcenter(ui.px(size::TOGGLE_H));
            let t = match m.toggle_at {
                Some((tid, at)) if tid == *id && ui.motion => {
                    let k = ease::out(
                        ((ui.now - at).as_secs_f32() * 1000.0 / dur::BASE as f32).min(1.0),
                    );
                    if *on { k } else { 1.0 - k }
                }
                _ => f32::from(u8::from(*on)),
            };
            ui.toggle(*id, tr_, t, en);
        }
        Ctl::Select(id, text) => ui.select(*id, ctl.vcenter(ch), text, en, true),
        Ctl::Seg(id, labels, sel) => {
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            ui.segmented(*id, ctl.vcenter(ch), &refs, *sel, en);
        }
        Ctl::Field(id, value, ph, pw) => {
            let focus = m.edit_focus == Some(*id);
            ui.field(
                *id,
                ctl.vcenter(ch),
                value,
                ph,
                ts::SMALL,
                *pw,
                false,
                true,
                en,
                focus,
                0,
            );
        }
        Ctl::Button(id, label, kind) => {
            let bw = ui.button_w(label, None, ts::SMALL_STRONG);
            ui.button(
                *id,
                ctl.right_part(bw).vcenter(ch),
                label,
                *kind,
                None,
                ts::SMALL_STRONG,
                en,
            );
        }
        Ctl::SliderField(id, f, fid, text) => {
            let fw = ui.px(super::theme::sp::S48 + super::theme::sp::S24);
            let fr = ctl.right_part(fw).vcenter(ch);
            let sr = ctl.pad(0, 0, fw + ui.px(gap::INLINE), 0).vcenter(ch);
            ui.slider(*id, sr, *f, en);
            let focus = m.edit_focus == Some(*fid);
            ui.field(
                *fid,
                fr,
                text,
                "Mbit/s",
                ts::SMALL,
                false,
                false,
                true,
                en,
                focus,
                0,
            );
        }
        Ctl::Swatches(base, sel) => {
            let d = ui.px(size::SWATCH);
            let gg = ui.px(gap::INLINE);
            let n = Accent::ALL.len() as i32;
            let mut x = ctl.right() - (n * d + (n - 1) * gg);
            for (i, a) in Accent::ALL.iter().enumerate() {
                let sr = Rect::new(x, ctl.cy() - d / 2, d, d);
                let (c, _) = a.colors(ui.th.dark);
                let id = base + i as Id;
                if i == *sel {
                    let o = ui.px(super::theme::sp::S4);
                    ui.push(super::scene::Prim::Stroke {
                        r: sr.inset(-o),
                        c,
                        rad: radius::FULL,
                        w: ui.px(2),
                    });
                }
                let k = if ui.hovered(id) { 0.85 } else { 1.0 };
                ui.dot(sr.cx(), sr.cy(), d, c.alpha(k));
                if ui.focused(id) {
                    ui.stroke(sr.inset(-ui.px(6)), p.accent, radius::FULL);
                }
                ui.hit_tip(id, sr, HitKind::Button, en, Some(a.as_str()));
                x += d + gg;
            }
        }
        Ctl::Value(v) => {
            let vr = ctl.vcenter(ui.line(ts::SMALL));
            ui.text_clip(vr, v, ts::SMALL, p.text, Align::Right);
        }
        Ctl::Buttons(list) if stack.is_some() => {
            // One per line under the text, right-aligned, clipped to the row.
            let mut y = tb.bottom() + ui.px(gap::FIELD);
            for (id, label, kind) in list {
                let bw = ui.button_w(label, None, ts::SMALL_STRONG).min(inner.w);
                let r = Rect::new(inner.right() - bw, y, bw, ch);
                ui.button(*id, r, label, *kind, None, ts::SMALL_STRONG, en);
                y += ch + ui.px(gap::INLINE);
            }
        }
        Ctl::Buttons(list) => {
            let mut right = ctl.right();
            for (id, label, kind) in list.iter().rev() {
                let bw = ui.button_w(label, None, ts::SMALL_STRONG);
                let r = Rect::new(right - bw, ctl.y, bw, ctl.h).vcenter(ch);
                ui.button(*id, r, label, *kind, None, ts::SMALL_STRONG, en);
                right -= bw + ui.px(gap::INLINE);
            }
        }
        Ctl::Preview(id, on, frame) => {
            let label = tr(if *on { S::PreviewHide } else { S::PreviewShow });
            let bw = ui.button_w(label, None, ts::SMALL_STRONG);
            let br = ctl.right_part(bw).vcenter(ch);
            ui.button(*id, br, label, Btn::Secondary, None, ts::SMALL_STRONG, en);
            let ih = ui.px(super::theme::sp::S48);
            let iw = ih * 16 / 9 / ui.px(4) * ui.px(4);
            let ir = Rect::new(br.x - ui.px(gap::INLINE) - iw, ctl.cy() - ih / 2, iw, ih);
            match frame {
                Some(Ok(f)) if *on => {
                    ui.fill(ir, p.sunken, ui.px(radius::SM));
                    ui.image(ir, f.w, f.h, std::sync::Arc::clone(&f.px));
                }
                Some(Err(e)) if *on => {
                    let tr_ = Rect::new(
                        ctl.x,
                        ctl.cy() - ui.line(ts::CAPTION) / 2,
                        br.x - ctl.x - ui.px(gap::INLINE),
                        ui.line(ts::CAPTION),
                    );
                    ui.text_clip(tr_, e, ts::CAPTION, p.danger, Align::Right);
                }
                _ if *on => ui.fill(ir, p.sunken, ui.px(radius::SM)),
                _ => {}
            }
        }
        Ctl::Meters(bars) => {
            let lh = ui.line(ts::CAPTION);
            let gg = ui.px(gap::TIGHT);
            let n = bars.len().max(1) as i32;
            let total = n * lh + (n - 1) * gg;
            let mut col = ctl.vcenter(total);
            let lw = ui.px(super::theme::sp::S48 + super::theme::sp::S24);
            let th = ui.px(size::SLIDER_TRACK);
            for (label, v) in bars {
                let mut r = col.cut_top(lh, gg);
                let lr = r.cut_left(lw, ui.px(gap::INLINE));
                ui.text_clip(lr, label, ts::CAPTION, p.text5, Align::Left);
                let track = r.vcenter(th);
                ui.fill(track, p.control, radius::FULL);
                let w = (track.w as f32 * v.clamp(0.0, 1.0)) as i32;
                if w > 0 {
                    // Near full scale (> -6 dBFS) the bar warns of clipping.
                    let c = if *v > 0.9 { p.warning } else { p.success };
                    ui.fill(track.with_w(w), c, radius::FULL);
                }
            }
        }
    }
}

// ---------------------------------------------------------------- view

pub struct SettingsWin {
    pub m: SettingsModel,
    pub path: PathBuf,
    pub data_dir: PathBuf,
    pub live: bool,
}

fn pol_labels() -> Vec<String> {
    [S::AllowShort, S::AskShort, S::DenyShort]
        .iter()
        .map(|s| tr(*s).to_owned())
        .collect()
}

fn select_text(opts: &[String], i: usize) -> String {
    opts.get(i).cloned().unwrap_or_default()
}

impl SettingsWin {
    fn opts(&self, id: Id) -> (Vec<String>, usize) {
        let c = &self.m.cfg;
        let s = |v: &[S]| v.iter().map(|x| tr(*x).to_owned()).collect::<Vec<_>>();
        match id {
            LANG => (
                vec![tr(S::LangAuto).into(), "English".into(), "Русский".into()],
                idx(&LANGS, &c.ui.language),
            ),
            LOGLEVEL => (
                LEVELS.iter().map(|x| (*x).to_owned()).collect(),
                idx(&LEVELS, &c.log.level),
            ),
            MODE => (
                s(&[
                    S::ModeAuto,
                    S::ModeSpeed,
                    S::ModeBalance,
                    S::ModeQuality,
                    S::ModeManual,
                ]),
                idx(&MODES, &c.media.quality_mode),
            ),
            FPS_ID => {
                let mut v: Vec<u32> = super::toolbar::fps_steps();
                if !v.contains(&c.media.fps_max) {
                    v.push(c.media.fps_max);
                    v.sort_unstable();
                }
                let sel = v.iter().position(|f| *f == c.media.fps_max).unwrap_or(0);
                (v.iter().map(|f| format!("{f} fps")).collect(), sel)
            }
            RES_ID => {
                let mut v = vec![tr(S::Native).to_owned()];
                v.extend(RES[1..].iter().map(|r| format!("{r}p")));
                (
                    v,
                    RES.iter()
                        .position(|r| *r == c.media.max_height)
                        .unwrap_or(0),
                )
            }
            CODEC => (
                vec![tr(S::ModeAuto).into(), "H.264".into(), tr(S::Tiles).into()],
                idx(&CODECS, &c.media.codec),
            ),
            ENCODER => (
                s(&[S::ModeAuto, S::Hardware, S::Software]),
                idx(&ENCODERS, &c.media.encoder),
            ),
            P2P => (
                s(&[S::ModeAuto, S::P2pOff]),
                usize::from(!c.network.p2p_enabled()),
            ),
            RELAY_NODE => {
                // "Automatic (best)" + one entry per announced node with its
                // last RTT / load ("NL · 42 ms · 10 %").
                let nodes = crate::relay_nodes::nodes();
                let rtts = crate::relay_nodes::last();
                let mut v = vec![tr(S::GfxAutoBest).to_owned()];
                for n in &nodes {
                    let r = rtts.iter().find(|r| r.node_id == n.id);
                    v.push(match r {
                        Some(r) if r.unreachable => {
                            format!("{} \u{00b7} {}", n.name, tr(S::NodeDown))
                        }
                        Some(r) => format!(
                            "{} \u{00b7} {} ms \u{00b7} {} %",
                            n.name, r.rtt_ms, r.load_score
                        ),
                        None => n.name.clone(),
                    });
                }
                let sel = c
                    .network
                    .relay_node
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .and_then(|id| nodes.iter().position(|n| n.id == id))
                    .map_or(0, |i| i + 1);
                (v, sel)
            }
            A_KBPS => {
                let mut v: Vec<u32> = AUDIO_KBPS.to_vec();
                if !v.contains(&c.audio.bitrate_kbps) {
                    v.push(c.audio.bitrate_kbps);
                    v.sort_unstable();
                }
                let sel = v
                    .iter()
                    .position(|k| *k == c.audio.bitrate_kbps)
                    .unwrap_or(0);
                (v.iter().map(|k| format!("{k} kbit/s")).collect(), sel)
            }
            A_PLAY => (
                self.m.play.iter().map(|(_, n)| n.clone()).collect(),
                self.m
                    .play
                    .iter()
                    .position(|(i, _)| *i == c.audio.playback_device)
                    .unwrap_or(0),
            ),
            A_CAMDEV => (
                self.m.cams.iter().map(|(_, n)| n.clone()).collect(),
                self.m
                    .cams
                    .iter()
                    .position(|(i, _)| *i == c.audio.camera_device)
                    .unwrap_or(0),
            ),
            A_MICDEV => (
                self.m.mic.iter().map(|(_, n)| n.clone()).collect(),
                self.m
                    .mic
                    .iter()
                    .position(|(i, _)| *i == c.audio.mic_device)
                    .unwrap_or(0),
            ),
            G_UI => (
                s(&[S::GfxSoftware, S::GfxHardware]),
                idx(&G_UI_V, &c.graphics.ui_renderer),
            ),
            G_ADAPTER => {
                let mut v = vec![tr(S::GfxAutoBest).to_owned()];
                if let Some(r) = crate::graphics::report_if_ready() {
                    v.extend(
                        r.adapters
                            .iter()
                            .filter(|a| !a.software)
                            .map(|a| a.name.clone()),
                    );
                }
                let sel = v
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(&c.graphics.adapter))
                    .unwrap_or(0);
                (v, sel)
            }
            G_DECODE => (
                vec![
                    tr(S::ModeAuto).into(),
                    tr(S::Software).into(),
                    "DXVA2 (D3D9)".into(),
                    "D3D11VA".into(),
                ],
                idx(&G_DECODE_V, &c.graphics.video_decode),
            ),
            G_PRESENT => (
                s(&[S::ModeAuto, S::GfxPresentSoftware, S::GfxPresentFlip]),
                idx(&G_PRESENT_V, &c.graphics.presentation),
            ),
            CONFLICT => (
                s(&[
                    S::ConflictAsk,
                    S::ConflictRename,
                    S::ConflictOverwrite,
                    S::ConflictSkip,
                    S::ConflictResume,
                ]),
                idx(&CONFLICTS, &c.files.conflict),
            ),
            _ => (Vec::new(), 0),
        }
    }

    fn set_opt(&mut self, id: Id, i: usize) {
        let c = &mut self.m.cfg;
        match id {
            LANG => c.ui.language = LANGS[i.min(2)].into(),
            LOGLEVEL => c.log.level = LEVELS[i.min(4)].into(),
            MODE => c.media.quality_mode = MODES[i.min(4)].into(),
            FPS_ID => {
                let (v, _) = self.opts(FPS_ID);
                if let Some(f) = v.get(i).and_then(|s| s.split(' ').next()?.parse().ok()) {
                    self.m.cfg.media.fps_max = f;
                }
            }
            RES_ID => c.media.max_height = RES[i.min(5)],
            CODEC => c.media.codec = CODECS[i.min(2)].into(),
            ENCODER => c.media.encoder = ENCODERS[i.min(2)].into(),
            P2P => c.network.p2p = if i == 1 { "off" } else { "auto" }.into(),
            RELAY_NODE => {
                c.network.relay_node = match i
                    .checked_sub(1)
                    .and_then(|k| crate::relay_nodes::nodes().get(k).cloned())
                {
                    Some(n) => n.id.to_string(),
                    None => "auto".into(),
                };
                crate::relay_nodes::set_preference(&c.network.relay_node);
            }
            A_KBPS => {
                let (v, _) = self.opts(A_KBPS);
                if let Some(k) = v.get(i).and_then(|s| s.split(' ').next()?.parse().ok()) {
                    self.m.cfg.audio.bitrate_kbps = k;
                }
            }
            A_PLAY => {
                if let Some((d, _)) = self.m.play.get(i) {
                    c.audio.playback_device.clone_from(d);
                }
            }
            A_MICDEV => {
                if let Some((d, _)) = self.m.mic.get(i) {
                    c.audio.mic_device.clone_from(d);
                }
            }
            A_CAMDEV => {
                if let Some((d, _)) = self.m.cams.get(i) {
                    c.audio.camera_device.clone_from(d);
                }
            }
            CONFLICT => c.files.conflict = CONFLICTS[i.min(4)].into(),
            G_UI => c.graphics.ui_renderer = G_UI_V[i.min(1)].into(),
            G_DECODE => c.graphics.video_decode = G_DECODE_V[i.min(3)].into(),
            G_PRESENT => c.graphics.presentation = G_PRESENT_V[i.min(2)].into(),
            G_ADAPTER => {
                let (v, _) = self.opts(G_ADAPTER);
                self.m.cfg.graphics.adapter = if i == 0 {
                    String::new()
                } else {
                    v.get(i).cloned().unwrap_or_default()
                };
            }
            _ => return,
        }
        self.m.dirty = true;
    }

    /// Why option `i` of select `id` cannot be used on this PC (None = it can).
    fn opt_blocked(&self, id: Id, i: usize) -> Option<&'static str> {
        let r = crate::graphics::report_if_ready()?;
        let hw = r.adapters.iter().any(|a| !a.software && a.d3d11.is_some());
        match (id, i) {
            (G_UI | G_PRESENT, 1) if id == G_UI && r.remote_session => Some(tr(S::GfxWhyRdp)),
            (G_UI, 1) | (G_PRESENT, 2) if !hw => Some(tr(S::GfxWhyNoGpu)),
            (G_PRESENT, 2) if r.remote_session => Some(tr(S::GfxWhyRdp)),
            (G_DECODE, 2) => Some(tr(S::GfxWhyDxva2)),
            (G_DECODE, 3) if !r.adapters.iter().any(|a| a.h264_decode) => Some(tr(S::GfxWhyNoVa)),
            _ => None,
        }
    }

    fn sel(&self, id: Id) -> Ctl {
        let (o, i) = self.opts(id);
        Ctl::Select(id, select_text(&o, i))
    }

    fn toggle(&self, id: Id) -> Ctl {
        Ctl::Toggle(id, self.m.toggle_value(id))
    }

    /// Service row tooltip: what the toggle does, plus the full command
    /// line (kept out of the row text).
    fn service_tip(&self) -> String {
        let mut s = tr(S::TipUaService).to_owned();
        if self.m.svc != Svc::NotInstalled && !self.m.svc_image.is_empty() {
            s.push('\n');
            s += &trf(S::SvcImage, &[&self.m.svc_image]);
        }
        s
    }

    /// Sections of the current tab: (title, intro, rows).
    fn sections(&self) -> Vec<(Option<String>, Option<String>, Vec<RowSpec>)> {
        let m = &self.m;
        let c = &m.cfg;
        let field =
            |id: Id, v: &str, ph: &str, pw: bool| Ctl::Field(id, v.to_owned(), ph.to_owned(), pw);
        let t = |s: S| tr(s).to_owned();
        let manual = c.media.quality_mode.eq_ignore_ascii_case("manual");
        let mic_ok = !c.permissions.microphone.eq_ignore_ascii_case("deny");
        let files_ok = !c.permissions.files.eq_ignore_ascii_case("deny");
        let ua = c.unattended.allow;
        match m.tab {
            0 => vec![
                (
                    Some(t(S::SecInterface)),
                    None,
                    vec![
                        row(t(S::Language), self.sel(LANG)).tip(S::TipLanguage),
                        row(
                            t(S::Theme),
                            Ctl::Seg(
                                THEME,
                                vec![t(S::ModeAuto), t(S::ThemeLight), t(S::ThemeDark)],
                                idx(&THEMES, &c.ui.theme),
                            ),
                        )
                        .tip(S::TipTheme),
                        row(
                            t(S::AccentColor),
                            Ctl::Swatches(
                                ACCENT,
                                Accent::ALL
                                    .iter()
                                    .position(|a| *a == Accent::parse(&c.ui.accent))
                                    .unwrap_or(0),
                            ),
                        )
                        .tip(S::TipAccent),
                    ],
                ),
                (
                    Some(t(S::SecSystem)),
                    None,
                    vec![
                        row(t(S::Autostart), Ctl::Toggle(AUTOSTART, false))
                            .desc(t(S::AutostartDesc))
                            .tip(S::TipAutostart),
                        row(t(S::ToTray), Ctl::Toggle(TRAY, false))
                            .desc(t(S::ToTrayDesc))
                            .tip(S::TipTray),
                    ],
                ),
                (
                    Some(t(S::SecGraphics)),
                    Some(crate::graphics::summary_or(tr(S::GfxProbing))),
                    vec![
                        row(t(S::GfxUi), self.sel(G_UI))
                            .desc(t(S::GfxUiDesc))
                            .tip(S::TipGfxUi),
                        row(t(S::GfxAdapter), self.sel(G_ADAPTER))
                            .desc(crate::graphics::effective_for(&c.graphics).map_or_else(
                                || tr(S::GfxProbing).to_owned(),
                                |(e, r)| {
                                    crate::strings::trf(S::GfxEffective, &[&e.adapter_text(r)])
                                },
                            ))
                            .tip(S::TipGfxAdapter)
                            .dep(
                                c.graphics.ui_renderer == "hardware"
                                    || c.graphics.presentation != "software",
                                S::DepGfxHw,
                            ),
                        row(t(S::GfxDecode), self.sel(G_DECODE)).tip(S::TipGfxDecode),
                        row(t(S::GfxPresent), self.sel(G_PRESENT))
                            .desc(t(S::GfxPresentDesc))
                            .tip(S::TipGfxPresent),
                        row(
                            t(S::GfxEncoder),
                            Ctl::Button(G_ENCODER, t(S::GfxOpenQuality), Btn::Secondary),
                        )
                        .tip(S::TipGfxEncoder),
                        row(t(S::GfxVulkan), Ctl::Toggle(G_VULKAN, false)).soon(),
                        row(
                            t(S::GfxReport),
                            Ctl::Button(G_COPY, t(S::GfxCopy), Btn::Secondary),
                        )
                        .desc(crate::graphics::report_brief())
                        .tip(S::TipGfxReport),
                        row(
                            t(S::GfxResetTitle),
                            Ctl::Button(G_RESET, t(S::GfxReset), Btn::DangerSoft),
                        )
                        .tip(S::TipGfxReset),
                    ],
                ),
                (
                    Some(t(S::SecDiagnostics)),
                    None,
                    vec![row(t(S::LogLevel), self.sel(LOGLEVEL)).tip(S::TipLog)],
                ),
            ],
            1 => vec![
                (
                    Some(t(S::SecVideo)),
                    None,
                    vec![
                        row(t(S::QualityMode), self.sel(MODE)).tip(S::TipMode),
                        if manual {
                            row(
                                t(S::BitrateShort),
                                Ctl::SliderField(
                                    BITRATE,
                                    kbps_frac(c.media.bitrate_kbps),
                                    F_BITRATE,
                                    m.bitrate_text.clone(),
                                ),
                            )
                            .value_desc(trf(S::Mbps, &[&mbps(c.media.bitrate_kbps)]))
                            .tip(S::TipBitrate)
                        } else {
                            // Read-only: the value the mode uses.
                            let k = preset_kbps(&c.media.quality_mode);
                            row(
                                t(S::BitrateShort),
                                Ctl::SliderField(BITRATE, kbps_frac(k), F_BITRATE, mbps(k)),
                            )
                            .value_desc(trf(S::EffectiveValue, &[&mbps(k)]))
                            .dep(false, S::DepManual)
                        },
                        row(t(S::Fps), self.sel(FPS_ID))
                            .tip(S::TipFps)
                            .dep(manual, S::DepManual),
                        row(t(S::ResCap), self.sel(RES_ID))
                            .desc(t(S::NextSession))
                            .tip(S::TipRes)
                            .dep(manual, S::DepManual),
                        row(t(S::Codec), self.sel(CODEC))
                            .desc(t(S::NextSession))
                            .tip(S::TipCodec)
                            .dep(manual, S::DepManual),
                        row(t(S::Encoder), self.sel(ENCODER))
                            .desc(t(S::NextSession))
                            .tip(S::TipEncoder)
                            .dep(manual, S::DepManual),
                    ],
                ),
                (
                    Some(t(S::SecNetwork)),
                    None,
                    vec![
                        row(t(S::P2p), self.sel(P2P))
                            .desc(t(S::P2pDesc))
                            .tip(S::TipP2p),
                        row(t(S::Presence), Ctl::Toggle(PRESENCE, false))
                            .desc(t(S::PresenceDesc))
                            .tip(S::TipPresence),
                        row(t(S::RelayNode), self.sel(RELAY_NODE))
                            .desc(t(S::RelayNodeDesc))
                            .tip(S::TipRelayNode),
                        {
                            let (ph, desc, tip) = server_field_texts(
                                archdesk_config::config::built_in_server().is_some(),
                            );
                            row(t(S::ServerShort), field(F_SERVER, &m.server, ph, false))
                                .desc(desc.to_owned())
                                .tip(tip)
                        },
                    ],
                ),
            ],
            2 => vec![(
                None,
                None,
                vec![
                    row(t(S::TraySendSound), self.toggle(A_SHARE)).tip(S::TipShare),
                    row(t(S::RecvSoundShort), self.toggle(A_RECV))
                        .desc(t(S::RecvSoundDesc))
                        .tip(S::TipRecv),
                    row(t(S::MicAllowShort), self.toggle(A_MIC))
                        .desc(t(S::MicAllowDesc))
                        .tip(S::TipMicAllow),
                    row(t(S::AudioBitrateShort), self.sel(A_KBPS))
                        .tip(S::TipAudioKbps)
                        .dep(c.audio.share_speaker, S::DepShare),
                    row(t(S::Speakers), self.sel(A_PLAY))
                        .tip(S::TipSpeakers)
                        .dep(c.audio.receive_speaker, S::DepRecv),
                    row(t(S::MicDevice), self.sel(A_MICDEV))
                        .tip(S::TipMicDev)
                        .dep(mic_ok, S::DepMic),
                    row(
                        t(S::LevelMeter),
                        Ctl::Meters({
                            let [mic, spk] = crate::level_meter::levels();
                            vec![(t(S::MeterMic), mic), (t(S::MeterSpeakers), spk)]
                        }),
                    )
                    .desc(t(S::LevelMeterDesc))
                    .tip(S::TipLevelMeter),
                    row(t(S::CallRing), self.toggle(C_RING)).tip(S::TipCallRing),
                    row(t(S::CallDnd), self.toggle(C_DND))
                        .desc(t(S::CallDndDesc))
                        .tip(S::TipCallDnd),
                    row(t(S::CallJoinMuted), self.toggle(C_MUTED)).tip(S::TipCallJoinMuted),
                    row(t(S::CallNotifier), self.toggle(C_NOTIFIER))
                        .desc(t(if crate::service_win::is_running() {
                            S::CallNotifierDesc
                        } else {
                            S::CallsOnlyRunning
                        }))
                        .tip(S::TipCallNotifier),
                    row(t(S::CameraRow), self.sel(A_CAMDEV)).tip(S::TipCamera),
                    {
                        let st = self.m.cam_status.clone();
                        let ok = matches!(st, None | Some(crate::devices::CamStatus::Ready(_)));
                        let text = st
                            .as_ref()
                            .map_or_else(String::new, crate::devices::status_text);
                        let mut r = row(
                            t(S::CamStatusRow),
                            Ctl::Buttons(vec![
                                (A_CAMPRIV, t(S::CamOpenPrivacy), Btn::Ghost),
                                (A_CAMREFRESH, t(S::CamRefresh), Btn::Secondary),
                            ]),
                        )
                        .tip(S::TipCamStatus);
                        if !text.is_empty() {
                            r = if ok { r.desc(text) } else { r.value_desc(text) };
                        }
                        r
                    },
                    row(
                        t(S::CameraPreview),
                        Ctl::Preview(
                            A_CAMPREV,
                            PREVIEWING.with(std::cell::Cell::get),
                            crate::camera_preview::latest(),
                        ),
                    )
                    .desc(t(S::CameraPreviewDesc))
                    .tip(S::TipCameraPreview),
                ],
            )],
            3 => {
                let rows = [
                    (S::PermInput, Icon::Input),
                    (S::PermClipboard, Icon::Clipboard),
                    (S::PermFiles, Icon::Folder),
                    (S::PermAudio, Icon::Speaker),
                    (S::PermMic, Icon::Mic),
                    (S::PermChat, Icon::Chat),
                ]
                .iter()
                .enumerate()
                .map(|(i, (s, ic))| {
                    row(
                        t(*s),
                        Ctl::Seg(
                            PERM + (i as Id) * 4,
                            pol_labels(),
                            idx(&POLICIES, m.perm(i)),
                        ),
                    )
                    .icon(*ic)
                    .tip(S::TipPerm)
                })
                .collect();
                vec![
                    (None, Some(t(S::PermIntro)), rows),
                    (None, Some(t(S::PermFootnote)), Vec::new()),
                ]
            }
            4 => {
                let pinned = crate::unattended::pinned_devices(c);
                let svc_row = ua_row(m.svc, m.svc_stopping, m.svc_allow);
                vec![
                    (
                        Some(t(S::PermPassword)),
                        None,
                        vec![
                            row(
                                t(S::PermPassword),
                                field(F_PERM_PW, &m.perm_pw, "••••••••••", true),
                            )
                            .desc(t(S::UaPwHint))
                            .tip(S::TipPermPw),
                            row(t(S::HideCapture), self.toggle(HIDE_CAP))
                                .desc(t(S::HideCaptureDesc))
                                .tip(S::TipHideCapture),
                            row(t(S::HideCallWindows), self.toggle(HIDE_CALLS))
                                .desc(t(S::HideCallWindowsDesc))
                                .tip(S::TipHideCallWindows),
                        ],
                    ),
                    (
                        Some(t(S::Unattended)),
                        None,
                        vec![
                            row(t(S::UaStatus), Ctl::Toggle(UA_ENABLE, svc_row.on))
                                .desc(m.ua_status.clone())
                                .tip_text(self.service_tip()),
                            row(
                                t(S::UaRemove),
                                Ctl::Button(UA_DISABLE, t(S::RemoveBtn), Btn::DangerSoft),
                            )
                            .tip(S::TipUaRemove)
                            .dep(svc_row.remove, S::DepSvcInstalled),
                            row(t(S::UaAllowShort), self.toggle(UA_ALLOW))
                                .desc(t(S::UaAllowDesc))
                                .tip(S::TipUaAllow),
                            row(t(S::UaPwOnlyShort), self.toggle(UA_PW_ONLY))
                                .desc(t(S::UaPwOnlyDesc))
                                .tip(S::TipUaPwOnly)
                                .dep(ua, S::DepUa),
                            row(t(S::UaNotifyShort), self.toggle(UA_NOTIFY))
                                .desc(t(S::UaNotifyDesc))
                                .tip(S::TipUaNotify)
                                .dep(ua, S::DepUa),
                            row(t(S::UaCurtainShort), self.toggle(UA_CURTAIN))
                                .desc(t(S::UaCurtainDesc))
                                .tip(S::TipUaCurtain)
                                .dep(ua, S::DepUa),
                            row(t(S::UaRdpShort), self.toggle(UA_RDP))
                                .desc(t(S::UaRdpDesc))
                                .tip(S::TipUaRdp)
                                .dep(ua, S::DepUa),
                            row(t(S::UaFilesShort), self.toggle(UA_FILES))
                                .tip(S::TipUaFiles)
                                .dep(ua, S::DepUa),
                            row(t(S::UaClipShort), self.toggle(UA_CLIP))
                                .tip(S::TipUaClip)
                                .dep(ua, S::DepUa),
                            row(t(S::UaChatShort), self.toggle(UA_CHAT))
                                .tip(S::TipUaChat)
                                .dep(ua, S::DepUa),
                        ],
                    ),
                    (
                        Some(t(S::SecTrusted)),
                        None,
                        vec![
                            row(
                                t(S::TrustedDevices),
                                Ctl::Button(UA_REVOKE, t(S::RevokeAll), Btn::DangerSoft),
                            )
                            .desc(trf(S::TrustedCount, &[&pinned.to_string()]))
                            .tip(S::TipTrusted),
                            row(
                                t(S::AuditLog),
                                Ctl::Button(UA_AUDIT, t(S::Open), Btn::Secondary),
                            )
                            .tip(S::TipAudit),
                            row(t(S::Lockout), Ctl::Toggle(LOCKOUT, false)).soon(),
                        ]
                        .into_iter()
                        .chain(
                            c.security
                                .trusted
                                .iter()
                                .take(100)
                                .enumerate()
                                .map(|(i, d)| {
                                    let id = archdesk_proto::DeviceId::from_u32(d.id)
                                        .map_or_else(|_| d.id.to_string(), |x| x.to_string());
                                    let label = if d.name.is_empty() {
                                        id
                                    } else {
                                        format!("{} ({id})", d.name)
                                    };
                                    row(label, self.toggle(TRUST_KEY + i as Id))
                                        .desc(t(S::TrustedNoPassword))
                                        .tip(S::TipNoPassword)
                                }),
                        )
                        .collect(),
                    ),
                ]
            }
            5 => vec![(
                None,
                None,
                vec![
                    row(t(S::ClipSync), self.toggle(CLIP_SYNC)).tip(S::TipClipSync),
                    row(t(S::ClipSendShort), self.toggle(CLIP_SEND))
                        .tip(S::TipClipSend)
                        .dep(c.files.clipboard_sync, S::DepClip),
                    row(t(S::ClipRecvShort), self.toggle(CLIP_RECV))
                        .tip(S::TipClipRecv)
                        .dep(c.files.clipboard_sync, S::DepClip),
                    row(t(S::StrongVerify), self.toggle(F_STRONG))
                        .desc(t(S::StrongVerifyDesc))
                        .tip(S::TipStrongVerify),
                    row(t(S::ClipMax), field(F_CLIP_MAX, &m.clip_max, "", false))
                        .tip(S::TipClipMax)
                        .dep(c.files.clipboard_sync, S::DepClip),
                    row(
                        t(S::DownloadDirShort),
                        field(F_DOWNLOAD, &m.download, tr(S::DownloadsDefault), false),
                    )
                    .desc(t(S::DownloadDirDesc))
                    .tip(S::TipDownload)
                    .dep(files_ok, S::DepFiles),
                    row(t(S::SpeedShort), field(F_SPEED, &m.speed, "0", false))
                        .desc(t(S::SpeedDesc))
                        .tip(S::TipSpeed)
                        .dep(files_ok, S::DepFiles),
                    row(t(S::Conflict), self.sel(CONFLICT))
                        .tip(S::TipConflict)
                        .dep(files_ok, S::DepFiles),
                    row(
                        t(S::ShotDir),
                        field(F_SHOTDIR, &m.shot_dir, "Pictures\\ArchDesk", false),
                    )
                    .desc(t(S::ShotDirDesc))
                    .tip(S::TipShotDir),
                    row(t(S::ShotKey), field(F_SHOTKEY, &m.shot_key, "F12", false))
                        .desc(t(S::ShotKeyDesc))
                        .tip(S::TipShotKey),
                    row(t(S::ShotClip), self.toggle(SHOT_CLIP)).tip(S::TipShotClip),
                ],
            )],
            _ => vec![
                (
                    None,
                    None,
                    vec![
                        row(
                            t(S::AboutVersion),
                            Ctl::Value(env!("CARGO_PKG_VERSION").into()),
                        ),
                        row(
                            t(S::Updates),
                            Ctl::Button(UPDATES, t(S::UpdCheckBtn), Btn::Secondary),
                        )
                        .desc(update_status())
                        .tip(S::TipUpdates),
                        row(t(S::UpdAuto), self.toggle(UPD_AUTO)).desc(t(S::UpdAutoDesc)),
                    ]
                    .into_iter()
                    .chain(crate::updates::state().service_stale.map(|why| {
                        row(
                            t(S::UpdSvcRetry),
                            Ctl::Button(UPD_SVC, t(S::UpdGo), Btn::Secondary),
                        )
                        .desc(if why.is_empty() {
                            t(S::UpdSvcRetryDesc)
                        } else {
                            trf(S::UpdSvcOldWhy, &[&why])
                        })
                    }))
                    .chain([
                        row(
                            t(S::AboutProtocol),
                            Ctl::Value(archdesk_proto::PROTO_VERSION.to_string()),
                        ),
                        row(t(S::YourId), Ctl::Value(m.my_id.clone())),
                        row(t(S::AboutData), Ctl::Value(String::new()))
                            .desc(m.data_dir.clone())
                            .tip(S::TipDataDir),
                    ])
                    .collect(),
                ),
                (
                    Some(t(S::SecDiagnostics)),
                    None,
                    vec![
                        row(
                            t(S::DiagReport),
                            Ctl::Button(DIAG, t(S::Copy), Btn::Secondary),
                        )
                        .desc(t(S::DiagReportDesc))
                        .tip(S::TipDiag),
                        row(
                            t(S::NetCheck),
                            Ctl::Button(NETCHECK, t(S::Run), Btn::Secondary),
                        )
                        .soon(),
                        row(
                            t(S::Licenses),
                            Ctl::Button(LICENSES, t(S::Open), Btn::Secondary),
                        )
                        .soon(),
                    ],
                ),
            ],
        }
    }

    fn nav(&self, ui: &mut Ui, h: i32) {
        let p = ui.th.p;
        let w = ui.px(size::NAV_COL);
        let r = Rect::new(0, 0, w, h);
        ui.fill(r, p.canvas, 0);
        ui.vline(w - ui.s.hair(), 0, h, p.divider);
        let pad = ui.px(gap::CONTROL_X);
        let mut c = Col::new(r.pad(pad, ui.px(gap::WINDOW), pad, pad), ui.px(gap::TIGHT));
        for (i, (s, ic)) in TABS.iter().enumerate() {
            let id = NAV + i as Id;
            let ir = c.next(ui.px(size::NAV_ITEM));
            let on = self.m.tab == i;
            let rad = ui.px(radius::MD);
            if on {
                ui.fill(ir, p.control, rad);
            } else if ui.hovered(id) {
                ui.fill(ir, p.control.alpha(0.5), rad);
            }
            let mut row = Row::new(ir.pad(pad, 0, pad, 0), pad);
            let isz = ui.px(icon::S);
            let icr = row.left_item(isz, isz);
            ui.icon(icr, *ic, if on { p.accent } else { p.text5 });
            let st = if on { ts::BODY_STRONG } else { ts::BODY };
            ui.text_mid(
                row.rest,
                tr(*s),
                st,
                if on { p.text } else { p.text4 },
                Align::Left,
            );
            if ui.focused(id) {
                ui.stroke(ir, p.accent, rad);
            }
            ui.hit(id, ir, HitKind::Button, true);
        }
    }

    fn footer(&self, ui: &mut Ui) {
        let p = ui.th.p;
        let fh = ui.px(size::FOOTER);
        let r = Rect::new(0, ui.h - fh, ui.w, fh);
        ui.fill(r, p.canvas, 0);
        ui.hline(0, r.y, ui.w, p.divider);
        let mut row = Row::new(
            r.pad(ui.px(gap::WINDOW), 0, ui.px(gap::WINDOW), 0),
            ui.px(gap::INLINE),
        );
        let bh = ui.px(size::DEFAULT);
        let st = ts::BODY_STRONG;
        let l = tr(S::Close);
        let w = ui.button_w(l, None, st).max(ui.px(sp96()));
        let br = row.right_item(w, bh);
        ui.button(OK, br, l, Btn::Primary, None, st, true);
        // Every change applies and saves at once.
        let isz = ui.px(super::theme::icon::S);
        let ir = row.left_item(isz, isz);
        let (ic, c) = if self.m.dirty || self.m.dirty_text {
            (Icon::Refresh, p.text5)
        } else {
            (Icon::Check, p.success)
        };
        ui.icon(ir, ic, c);
        ui.text_mid_clip(row.rest, tr(S::AutoSaved), ts::SMALL, p.text4, Align::Left);
    }
}

const fn sp96() -> i32 {
    super::theme::sp::S48 * 2
}

impl View for SettingsWin {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let fh = ui.px(size::FOOTER);
        let body_h = ui.h - fh;
        self.nav(ui, body_h);
        let x0 = ui.px(size::NAV_COL);
        let view = Rect::new(x0, 0, ui.w - x0, body_h);
        ui.fill(view, p.window, 0);
        self.m.view_h = view.h;
        self.m.scroll = self.m.scroll.clamp(0, (self.m.content_h - view.h).max(0));
        ui.clip(view);
        // Tab switch: fade + rise.
        let t = match self.m.tab_at {
            Some(at) if ui.motion => {
                ease::out(((ui.now - at).as_secs_f32() * 1000.0 / dur::BASE as f32).min(1.0))
            }
            _ => 1.0,
        };
        let anim = t < 1.0;
        if anim {
            ui.alpha(t);
            ui.xform(0.0, ui.s.fx(RISE_DY as f32) * (1.0 - t), 1.0, view);
            ui.scene.hide_edits = true;
        }
        let pad = ui.px(gap::WINDOW);
        let top = view.y + pad - self.m.scroll;
        let inner = Rect::new(view.x + pad, top, view.w - 2 * pad, i32::MAX / 4);
        let mut c = Col::new(inner, 0);
        let title = c.next_gap(ui.line(ts::TITLE), ui.px(gap::FIELD));
        ui.text(
            title,
            tr(TABS[self.m.tab].0),
            ts::TITLE,
            p.text,
            Align::Left,
        );
        let sections = self.sections();
        let ns = sections.len();
        let mut label_id: Id = LABEL;
        for (si, (head, intro, rows)) in sections.iter().enumerate() {
            if let Some(hd) = head {
                let r = c.next_gap(ui.line(ts::OVERLINE), ui.px(gap::LABEL));
                ui.text(r, hd, ts::OVERLINE, p.text5, Align::Left);
            }
            if let Some(it) = intro {
                let hgt = ui.text_h(it, ts::SMALL, inner.w);
                let gap_after = if rows.is_empty() {
                    0
                } else {
                    ui.px(gap::LABEL)
                };
                let r = c.next_gap(hgt, gap_after);
                ui.text_wrap(r, it, ts::SMALL, p.text4);
            }
            if !rows.is_empty() {
                let hs: Vec<i32> = rows.iter().map(|r| row_h(ui, r, inner.w)).collect();
                let total: i32 = hs.iter().sum();
                let card = c.next_gap(total, 0);
                ui.card(card);
                let mut y = card.y;
                for (i, (spec, hh)) in rows.iter().zip(&hs).enumerate() {
                    let rr = Rect::new(card.x, y, card.w, *hh);
                    let k = self
                        .m
                        .dep_fade(&spec.label, spec.enabled, ui.now, ui.motion);
                    label_id += 1;
                    if rr.bottom() >= view.y && rr.y <= view.bottom() {
                        if k < 1.0 {
                            ui.alpha(k);
                        }
                        draw_row(ui, rr, spec, &self.m, i + 1 == rows.len(), label_id);
                        if k < 1.0 {
                            ui.unalpha();
                        }
                    } else {
                        // Off-screen rows still register their hits for the
                        // keyboard order, clipped to nothing.
                        ui.hit(0, Rect::new(rr.x, rr.y, 0, 0), HitKind::Area, false);
                    }
                    y += hh;
                }
            }
            if si + 1 < ns {
                c.skip(ui.px(gap::BLOCK));
            }
        }
        if anim {
            ui.unxform();
            ui.unalpha();
        }
        ui.unclip();
        self.m.content_h = c.y() + pad - top;
        ui.scrollbar(view, self.m.content_h, self.m.scroll);
        self.footer(ui);
    }

    fn animating(&self, now: Instant) -> bool {
        let r =
            |t: Option<Instant>| t.is_some_and(|t| (now - t).as_millis() < u128::from(dur::BASE));
        r(self.m.tab_at)
            || r(self.m.toggle_at.map(|(_, t)| t))
            || self.m.deps.values().any(|(_, t)| r(Some(*t)))
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.window
    }

    fn title(&self) -> Option<String> {
        Some(tr(S::SettingsTitle).to_owned())
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        let r = self.handle(h, ev);
        // Meters only while the Audio tab is shown (the mic is opened for them).
        #[cfg(not(test))]
        {
            let on = self.m.tab == TAB_AUDIO;
            if on {
                let a = &self.m.cfg.audio;
                crate::level_meter::ensure(&a.mic_device, &a.playback_device);
                if PREVIEWING.with(std::cell::Cell::get) {
                    crate::camera_preview::ensure(&a.camera_device);
                } else {
                    crate::camera_preview::stop();
                }
            } else if PREVIEWING.with(std::cell::Cell::get) {
                PREVIEWING.with(|p| p.set(false));
                crate::camera_preview::stop();
            }
            if on != METERING.with(std::cell::Cell::get) {
                METERING.with(|m| m.set(on));
                if on {
                    h.after(T_METER, 50);
                } else {
                    crate::level_meter::stop();
                }
            }
        }
        if self.m.dirty {
            // Debounced: a dragged slider saves once it rests.
            h.after(T_APPLY, 250);
        }
        r
    }
}

impl SettingsWin {
    fn handle(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::DevicesChanged => {
                DEVICES.with(|d| d.borrow_mut().poke(Instant::now()));
                h.after(T_DEV, (crate::devices::DEBOUNCE.as_millis() + 50) as u32);
            }
            Ev::Timer(T_DEV) => {
                if DEVICES.with(|d| d.borrow_mut().due(Instant::now())) {
                    self.refresh_devices(h);
                } else {
                    h.after(T_DEV, 200);
                }
            }
            Ev::Timer(T_METER) => {
                if self.m.tab == TAB_AUDIO {
                    h.invalidate();
                    h.after(T_METER, 50);
                }
            }
            Ev::Timer(T_APPLY) => {
                if self.m.dirty {
                    self.save(h);
                }
            }
            // Like the main window: the real service state on activation and
            // every 3 s while visible (no timer while hidden / minimised).
            Ev::Activated | Ev::Timer(T_SVC) if self.live => {
                if self.refresh_status() {
                    self.m.toggle_at = Some((UA_ENABLE, Instant::now()));
                    h.animate();
                    h.invalidate();
                }
                self.arm_service_poll(h);
            }
            Ev::Click(id) => self.click(h, id),
            Ev::Drag(BITRATE, x) => {
                if let Some(hit) = h.scene.hit(BITRATE) {
                    let k = h.s.px(size::KNOB);
                    let f = (x - hit.r.x - k / 2) as f32 / (hit.r.w - k).max(1) as f32;
                    let kb = frac_kbps(f);
                    if kb != self.m.cfg.media.bitrate_kbps {
                        self.m.cfg.media.bitrate_kbps = kb;
                        self.m.bitrate_text = mbps(kb);
                        h.set_text(F_BITRATE, &self.m.bitrate_text);
                        self.m.dirty = true;
                        h.invalidate();
                    }
                }
            }
            Ev::EditChanged(F_BITRATE, t) => {
                if let Ok(v) = t.trim().replace(',', ".").parse::<f32>()
                    && (0.5..=50.0).contains(&v)
                {
                    self.m.cfg.media.bitrate_kbps = (v * 1000.0).round() as u32;
                    self.m.dirty_text = true;
                }
                self.m.bitrate_text = t;
                h.invalidate();
            }
            Ev::EditChanged(id, t) => {
                let slot = match id {
                    F_SERVER => &mut self.m.server,
                    F_PERM_PW => &mut self.m.perm_pw,
                    F_CLIP_MAX => &mut self.m.clip_max,
                    F_DOWNLOAD => &mut self.m.download,
                    F_SPEED => &mut self.m.speed,
                    F_SHOTDIR => &mut self.m.shot_dir,
                    F_SHOTKEY => &mut self.m.shot_key,
                    _ => return false,
                };
                if *slot != t {
                    *slot = t;
                    self.m.dirty_text = true;
                }
                h.invalidate();
            }
            Ev::EditFocus(id, on) => {
                self.m.edit_focus = if on { Some(id) } else { None };
                if !on && self.m.dirty_text {
                    self.save(h);
                }
            }
            Ev::Key(vk) if vk == u32::from(VK_ESCAPE) => {
                // SAFETY: our window.
                unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
            }
            Ev::Key(vk) if vk == u32::from(VK_RETURN) && self.m.edit_focus.is_some() => {
                self.save(h);
            }
            Ev::Wheel(delta, _) => {
                let step = h.s.px(size::ROW);
                self.m.scroll = (self.m.scroll - delta * step / 120)
                    .clamp(0, (self.m.content_h - self.m.view_h).max(0));
                h.invalidate();
            }
            Ev::Focused(id) => {
                if let Some(hit) = h.scene.hit(id) {
                    let pad = h.s.px(gap::WINDOW);
                    if hit.r.y < pad {
                        self.m.scroll -= pad - hit.r.y;
                    } else if hit.r.bottom() > self.m.view_h - pad {
                        self.m.scroll += hit.r.bottom() - (self.m.view_h - pad);
                    }
                    h.invalidate();
                }
            }
            Ev::Close => return true,
            Ev::Destroy => {
                crate::level_meter::stop();
                crate::camera_preview::stop();
                PREVIEWING.with(|p| p.set(false));
                METERING.with(|m| m.set(false));
                SETTINGS.with(|s| *s.borrow_mut() = None)
            }
            _ => return false,
        }
        true
    }
}

/// Speaker / microphone select entries, the system default marked.
fn audio_list(capture: bool, current: &str, devices: bool) -> Vec<(String, String)> {
    let mut v = vec![(String::new(), tr(S::DefaultDevice).to_owned())];
    if devices {
        v.extend(
            archdesk_media_win::win::audio::devices_info(capture)
                .into_iter()
                .map(|(id, n, d)| (id, if d { trf(S::DefaultMark, &[&n]) } else { n })),
        );
    }
    if !current.is_empty() && !v.iter().any(|(i, _)| i == current) {
        v.push((current.to_owned(), format!("{current} (?)")));
    }
    v
}

/// Camera select entries: "first camera" + every camera with a kind hint.
fn cam_list() -> Vec<(String, String)> {
    use archdesk_media_win::win::camera::CamKind;
    let mut v = vec![(String::new(), tr(S::FirstCamera).to_owned())];
    v.extend(
        archdesk_media_win::win::camera::cameras()
            .into_iter()
            .map(|c| {
                let k = match c.kind {
                    CamKind::BuiltIn => tr(S::CamKindBuiltIn),
                    CamKind::External => tr(S::CamKindExternal),
                    CamKind::Virtual => tr(S::CamKindVirtual),
                    CamKind::Unknown => "",
                };
                (
                    c.id,
                    if k.is_empty() {
                        c.name
                    } else {
                        format!("{} ({k})", c.name)
                    },
                )
            }),
    );
    v
}

fn cam_status(saved: &str) -> crate::devices::CamStatus {
    let list = archdesk_media_win::win::camera::cameras();
    crate::devices::status(
        &list,
        saved,
        archdesk_media_win::win::camera::camera_privacy(),
        None,
    )
}

impl SettingsWin {
    /// Device lists again (hot-plug or Refresh); the selection is kept by id.
    fn refresh_devices(&mut self, h: &mut Host) {
        let a = self.m.cfg.audio.clone();
        self.m.play = audio_list(false, &a.playback_device, true);
        self.m.mic = audio_list(true, &a.mic_device, true);
        self.m.cams = cam_list();
        self.m.cam_status = Some(cam_status(&a.camera_device));
        crate::camera_preview::stop();
        h.invalidate();
    }

    fn click(&mut self, h: &mut Host, id: Id) {
        let now = Instant::now();
        match id {
            i if (NAV..NAV + 7).contains(&i) => {
                let t = (i - NAV) as usize;
                if t != self.m.tab {
                    self.m.tab = t;
                    self.m.scroll = 0;
                    self.m.tab_at = Some(now);
                    h.animate();
                }
            }
            A_CAMPREV => {
                PREVIEWING.with(|p| p.set(!p.get()));
                h.invalidate();
            }
            A_CAMPRIV => crate::devices::open_privacy_settings(),
            A_CAMREFRESH => self.refresh_devices(h),
            OK => {
                if !(self.m.dirty || self.m.dirty_text) || self.save(h) {
                    // SAFETY: our window.
                    unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
                }
            }
            i if (THEME..THEME + 3).contains(&i) => {
                self.m.cfg.ui.theme = THEMES[(i - THEME) as usize].into();
                self.m.dirty = true;
                h.invalidate();
            }
            i if (ACCENT..ACCENT + 5).contains(&i) => {
                self.m.cfg.ui.accent = Accent::ALL[(i - ACCENT) as usize].as_str().into();
                self.m.dirty = true;
                h.invalidate();
            }
            i if (PERM..PERM + 24).contains(&i) => {
                let (row, col) = (((i - PERM) / 4) as usize, ((i - PERM) % 4) as usize);
                if col < 3 {
                    self.m.set_perm(row, POLICIES[col]);
                    self.m.dirty = true;
                    h.invalidate();
                }
            }
            A_SHARE | A_RECV | A_MIC | UA_ALLOW | UA_NOTIFY | UA_CURTAIN | UA_RDP | UA_FILES
            | UA_CLIP | UA_CHAT | UA_PW_ONLY | HIDE_CAP | HIDE_CALLS | SHOT_CLIP | CLIP_SYNC
            | CLIP_SEND | CLIP_RECV | F_STRONG | TRAY | PRESENCE | AUTOSTART | C_RING | C_DND
            | C_MUTED | C_NOTIFIER | UPD_AUTO => {
                self.m.flip(id);
                self.m.toggle_at = Some((id, now));
                h.animate();
            }
            k if (TRUST_KEY..TRUST_KEY + 100).contains(&k) => {
                self.m.flip(id);
                self.m.toggle_at = Some((id, now));
                h.animate();
            }
            UA_ENABLE | UA_DISABLE | UA_REVOKE | UA_AUDIT => self.unattended_action(h, id),
            UPDATES => {
                // Result: this row's text and, when newer, the main window banner.
                super::update_banner::start_check(self.m.cfg.clone(), true);
                h.invalidate();
            }
            UPD_SVC => {
                if self.live {
                    super::update_banner::update_service_if_needed(&self.data(), true);
                    let _ = self.refresh_status();
                    super::refresh_main_service();
                }
                h.invalidate();
            }
            DIAG => {
                let log =
                    std::path::Path::new(&self.m.data_dir).join(archdesk_config::paths::LOG_FILE);
                let text = crate::diag::report(&self.m.cfg, &log);
                if !super::copy_to_clipboard(h.hwnd, &text) {
                    message_box(h.hwnd, &text, false);
                }
            }
            G_COPY => {
                let text = crate::graphics::report().text();
                if !super::copy_to_clipboard(h.hwnd, &text) {
                    message_box(h.hwnd, &text, false);
                }
            }
            G_RESET => {
                self.m.cfg.graphics = archdesk_config::config::GraphicsConfig::default();
                self.m.dirty = true;
                h.invalidate();
            }
            G_ENCODER => {
                self.m.tab = 1;
                self.m.scroll = 0;
                h.invalidate();
            }
            _ => {
                let (opts, sel) = self.opts(id);
                if opts.is_empty() {
                    return;
                }
                // Options this PC cannot do stay visible, disabled, with the reason.
                let items: Vec<MenuItem> =
                    opts.iter()
                        .enumerate()
                        .map(|(i, o)| match self.opt_blocked(id, i) {
                            Some(why) => MenuItem::new(i as u32 + 1, format!("{o} \u{2014} {why}"))
                                .enable(false),
                            None => MenuItem::new(i as u32 + 1, o.clone()).check(i == sel),
                        })
                        .collect();
                if let Some(c) = h.menu_below(id, &items) {
                    self.set_opt(id, (c - 1) as usize);
                    h.invalidate();
                }
            }
        }
    }

    /// Validates, writes `ArchDesk.toml` and informs the main window.
    fn save(&mut self, h: &mut Host) -> bool {
        let c = match self.m.collect() {
            Ok(c) => c,
            Err(e) => {
                message_box(h.hwnd, &e, true);
                return false;
            }
        };
        let c = match ClientConfig::load_or_create(&self.path) {
            Ok(disk) if self.live => ClientConfig::merge(&self.m.base, &c, &disk),
            _ => c,
        };
        if let Err(e) = c.save(&self.path) {
            message_box(h.hwnd, &trf(S::SaveFailed, &[&e.to_string()]), true);
            return false;
        }
        self.m.base = c.clone();
        self.m.cfg = c.clone();
        if !self.m.perm_pw.is_empty() {
            self.m.perm_pw.clear();
            h.set_text(F_PERM_PW, "");
        }
        self.m.dirty = false;
        self.m.dirty_text = false;
        self.m.saved_at = Some(Instant::now());
        h.invalidate();
        if self.live {
            super::settings_saved(c);
        }
        true
    }

    fn data(&self) -> archdesk_config::paths::DataDir {
        archdesk_config::paths::DataDir {
            dir: self.data_dir.clone(),
            kind: archdesk_config::paths::DataDirKind::Explicit,
            config_file: self.path.clone(),
        }
    }

    /// Re-reads the real service state (SCM + the service's config, like
    /// `MainWin::refresh_service`); true = the row changed.
    fn refresh_status(&mut self) -> bool {
        let q = crate::service_win::query();
        let svc = svc_of(q.installed, q.running, &q.state);
        let allowed = if q.installed {
            super::main_win::service_allows()
        } else {
            None
        };
        self.m
            .set_service(svc, q.state == "stopping", allowed, &q.image)
    }

    /// Re-arms the service poll while the window is visible (no timers
    /// while hidden or minimised).
    fn arm_service_poll(&self, h: &mut Host) {
        // SAFETY: plain queries on our window.
        let visible = unsafe { IsWindowVisible(h.hwnd) != 0 && IsIconic(h.hwnd) == 0 };
        if visible {
            h.after(T_SVC, SVC_POLL_MS);
        }
    }

    /// Unattended wizard / actions (Security tab). Each elevated step = one UAC prompt.
    fn unattended_action(&mut self, h: &mut Host, id: Id) {
        let hwnd = h.hwnd;
        if id == UA_ENABLE {
            // Act on the current real state, not on a 3 s old one.
            self.refresh_status();
        }
        let r = match id {
            UA_ENABLE => match ua_toggle_action(self.m.svc, self.m.svc_allow) {
                None => return,
                Some(UaToggle::Stop) => {
                    if !ask(hwnd, tr(S::UaStopAsk)) {
                        return;
                    }
                    crate::service_cli::stop_run()
                }
                Some(UaToggle::Enable) => match self.enable_service(h) {
                    Some(r) => r,
                    None => return,
                },
            },
            UA_DISABLE => crate::service_cli::uninstall_run(),
            UA_REVOKE => {
                if !ask(hwnd, tr(S::UaRevokeAsk)) {
                    return;
                }
                let r = crate::service_cli::revoke_run(&self.data());
                if let Ok(c) = ClientConfig::load_or_create(&self.path) {
                    self.m.base.security = c.security.clone();
                    self.m.cfg.security = c.security;
                }
                r
            }
            _ => {
                let mut lines = crate::unattended::audit_tail(
                    &crate::service_win::public_dir().join(crate::unattended::AUDIT_FILE),
                    20,
                );
                lines.extend(crate::unattended::audit_tail(
                    &self.data_dir.join(crate::unattended::AUDIT_FILE),
                    10,
                ));
                let text = if lines.is_empty() {
                    tr(S::UaNoAudit).to_owned()
                } else {
                    lines.join("\r\n").replace('\t', "  ")
                };
                message_box(hwnd, &text, false);
                return;
            }
        };
        let (text, err) = match r {
            Ok(s) => (s, false),
            Err(e) => (e, true),
        };
        message_box(hwnd, &trf(S::UaDone, &[&text.replace('\n', "\r\n")]), err);
        if self.refresh_status() {
            self.m.toggle_at = Some((UA_ENABLE, Instant::now()));
            h.animate();
        }
        if refreshes_service(id) {
            // The main window's toggle follows the new real state at once.
            super::refresh_main_service();
        }
        h.invalidate();
    }

    /// Toggle off -> on: the install / update wizard (password, trusted
    /// devices, Ctrl+Alt+Del question, one UAC prompt). None = cancelled.
    fn enable_service(&mut self, h: &mut Host) -> Option<Result<String, String>> {
        let hwnd = h.hwnd;
        if !self.save(h) {
            return None;
        }
        if self.m.base.security.permanent_password.is_empty() {
            message_box(hwnd, tr(S::UaNoPassword), true);
            return None;
        }
        let n = crate::unattended::pinned_devices(&self.m.base).to_string();
        let text = if self.m.base.unattended.allow_password_only {
            S::UaDevicesPw
        } else {
            S::UaDevices
        };
        if !ask(hwnd, &trf(text, &[&n])) {
            return None;
        }
        let sas = ask(hwnd, tr(S::UaSas));
        Some(crate::service_cli::install_run(&self.data(), sas, false))
    }
}

/// Status line of Settings > About > Updates: the built-in key state first
/// (an exe without a key says so), then the last check.
fn update_status() -> String {
    match crate::updates::builtin_key() {
        Err(e) => e.text(),
        Ok(_) => {
            super::update_banner::about_status(&crate::updates::state(), archdesk_config::now_ms())
        }
    }
}

/// An update step changed: an open Settings window repaints its About tab.
pub(crate) fn refresh_updates() {
    let hwnd = SETTINGS.with(|s| *s.borrow());
    if let Some(hwnd) = hwnd {
        super::host::with(hwnd, |h, _| h.invalidate());
    }
}

/// Unattended actions whose result changes the service (install /
/// uninstall / revoke): the main window re-reads the service state.
pub(crate) fn refreshes_service(id: Id) -> bool {
    matches!(id, UA_ENABLE | UA_DISABLE | UA_REVOKE)
}

fn ask(owner: HWND, text: &str) -> bool {
    super::dialog::confirm(owner, text)
}

thread_local! {
    static SETTINGS: RefCell<Option<HWND>> = const { RefCell::new(None) };
}

/// The theme changed outside the window (moon toggle): keep an open
/// Settings in sync so its next auto-save does not write the old theme back.
pub(super) fn sync_theme(theme: &str) {
    sync_cfg(|c| c.ui.theme = theme.to_owned());
}

/// A setting changed outside Settings (moon toggle, chat width): apply it
/// to an open Settings too, so its auto-save keeps it.
pub(super) fn sync_cfg(f: impl Fn(&mut ClientConfig)) {
    if let Some(h) = SETTINGS.with(|s| *s.borrow()) {
        host::with(h, |host, v| {
            if let Some(w) = (v as &mut dyn std::any::Any).downcast_mut::<SettingsWin>() {
                f(&mut w.m.cfg);
                f(&mut w.m.base);
                host.invalidate();
            }
        });
    }
}

#[cfg(test)]
pub(super) fn is_open() -> bool {
    SETTINGS.with(|s| s.borrow().is_some())
}

pub(super) fn open(
    owner: HWND,
    cfg: &ClientConfig,
    path: PathBuf,
    my_id: Option<DeviceId>,
    data_dir: &Path,
    tab: usize,
) {
    if let Some(h) = SETTINGS.with(|s| *s.borrow()) {
        host::with(h, |_, v| {
            if let Some(w) = (v as &mut dyn std::any::Any).downcast_mut::<SettingsWin>() {
                w.m.tab = tab.min(6);
            }
        });
        // SAFETY: our window.
        unsafe {
            windows_sys::Win32::Graphics::Gdi::InvalidateRect(h, std::ptr::null(), 0);
            SetForegroundWindow(h);
        }
        return;
    }
    let mut m = SettingsModel::new(cfg, my_id, data_dir, true);
    m.tab = tab.min(6);
    let mut w = SettingsWin {
        m,
        path,
        data_dir: data_dir.to_path_buf(),
        live: true,
    };
    w.refresh_status();
    let spec = Spec {
        class: "ArchDeskSettings",
        title: tr(S::SettingsTitle),
        style: WS_POPUP | WS_CAPTION | WS_SYSMENU,
        ex: 0,
        size: super::theme::win::SETTINGS,
        owner,
        drop_shadow: false,
        center: true,
    };
    let hwnd = host::create(&spec, Box::new(w));
    if hwnd.is_null() {
        return;
    }
    SETTINGS.with(|s| *s.borrow_mut() = Some(hwnd));
    // SAFETY: our window.
    unsafe { ShowWindow(hwnd, SW_SHOW) };
}

/// Test hook: types a server URL and presses Apply.
#[cfg(test)]
pub(super) fn test_save_with_server(url: &str) {
    let h = SETTINGS.with(|s| *s.borrow()).expect("settings open");
    let ok = host::with(h, |host, v| {
        let w = (v as &mut dyn std::any::Any)
            .downcast_mut::<SettingsWin>()
            .expect("settings view");
        w.m.server = url.to_owned();
        w.m.dirty = true;
        w.save(host)
    });
    assert_eq!(ok, Some(true));
}

/// Server field (placeholder, description, tip). With a built-in server an
/// empty field means "official server" (its address is never shown); a
/// typed URL overrides it, clearing the field returns to it.
fn server_field_texts(built_in: bool) -> (&'static str, &'static str, S) {
    if built_in {
        (
            tr(S::ServerOfficial),
            tr(S::ServerOwnDesc),
            S::TipServerOfficial,
        )
    } else {
        ("wss://…/archdesk/ws", tr(S::ServerDesc), S::TipServer)
    }
}

/// Demo window for snapshots/tests (no devices, no file access).
pub fn demo(tab: usize) -> SettingsWin {
    let mut cfg = ClientConfig::default();
    // An official build shows its empty field (the "official server" hint).
    if archdesk_config::config::built_in_server().is_none() {
        cfg.server.url = "wss://desk.example.org/archdesk/ws".into();
    }
    let mut m = SettingsModel::new(
        &cfg,
        DeviceId::from_payload(776_764_714 / 10).ok(),
        Path::new("C:\\Users\\user\\AppData\\Roaming\\ArchDesk"),
        false,
    );
    m.tab = tab.min(6);
    // Security tab: an installed, running service (toggle on, Remove enabled).
    m.set_service(
        Svc::Running,
        false,
        Some(true),
        "\"C:\\Program Files\\ArchDesk\\ArchDesk.exe\" --service --config \"C:\\ProgramData\\ArchDesk\\ArchDesk.toml\"",
    );
    // Audio tab: the longest camera status (layout check in snapshots/tests).
    m.cam_status = Some(crate::devices::CamStatus::NoDevice);
    SettingsWin {
        m,
        path: PathBuf::new(),
        data_dir: PathBuf::new(),
        live: false,
    }
}

#[cfg(test)]
mod service_row_tests {
    use super::*;

    const IMAGE: &str = r#""C:\Program Files\ArchDesk\ArchDesk.exe" --service --config "C:\ProgramData\ArchDesk\ArchDesk.toml""#;

    #[test]
    fn service_row_follows_the_real_state() {
        for (svc, stopping, allowed, on, status, remove) in [
            (
                Svc::NotInstalled,
                false,
                None,
                false,
                S::SvcRowNotInstalled,
                false,
            ),
            (
                Svc::Running,
                false,
                Some(true),
                true,
                S::SvcRowRunning,
                true,
            ),
            // The service's config is not readable: installed + running.
            (Svc::Running, false, None, true, S::SvcRowRunning, true),
            (
                Svc::Running,
                false,
                Some(false),
                false,
                S::SvcRowRunningOff,
                true,
            ),
            (
                Svc::Stopped,
                false,
                Some(true),
                false,
                S::SvcRowStopped,
                true,
            ),
            (
                Svc::Starting,
                false,
                Some(true),
                false,
                S::SvcRowStarting,
                true,
            ),
            (
                Svc::Starting,
                true,
                Some(true),
                false,
                S::SvcRowStopping,
                true,
            ),
        ] {
            let r = ua_row(svc, stopping, allowed);
            assert_eq!(
                r,
                UaRow { on, status, remove },
                "{svc:?} {stopping} {allowed:?}"
            );
            // Same rule as the main window's toggle.
            assert_eq!(r.on, ua_toggle_on(svc, allowed));
        }
    }

    #[test]
    fn service_toggle_issues_the_right_action() {
        assert_eq!(
            ua_toggle_action(Svc::Running, Some(true)),
            Some(UaToggle::Stop)
        );
        assert_eq!(ua_toggle_action(Svc::Running, None), Some(UaToggle::Stop));
        for (svc, allowed) in [
            (Svc::NotInstalled, None),
            (Svc::Stopped, Some(true)),
            (Svc::Running, Some(false)),
        ] {
            assert_eq!(
                ua_toggle_action(svc, allowed),
                Some(UaToggle::Enable),
                "{svc:?}"
            );
        }
        assert_eq!(ua_toggle_action(Svc::Starting, Some(true)), None);
        // Both directions refresh Settings and the main window.
        assert!(refreshes_service(UA_ENABLE));
        assert!(refreshes_service(UA_DISABLE));
    }

    #[test]
    fn service_status_is_short() {
        assert_eq!(
            install_dir(IMAGE).as_deref(),
            Some(r"C:\Program Files\ArchDesk")
        );
        assert_eq!(
            install_dir(r"C:\AD\ArchDesk.exe --service").as_deref(),
            Some(r"C:\AD")
        );
        assert_eq!(install_dir(""), None);
        let mut m = demo(4).m;
        assert!(m.set_service(Svc::Stopped, false, Some(true), IMAGE));
        assert!(!m.set_service(Svc::Stopped, false, Some(true), IMAGE));
        assert_eq!(
            m.ua_status,
            format!(
                "{} \u{00b7} {}",
                tr(S::SvcRowStopped),
                r"C:\Program Files\ArchDesk"
            )
        );
        assert!(!m.ua_status.contains("--service"));
        m.set_service(Svc::NotInstalled, false, None, "");
        assert_eq!(m.ua_status, tr(S::SvcRowNotInstalled));
        // "stopping" only counts while pending.
        m.set_service(Svc::Running, true, Some(true), IMAGE);
        assert!(!m.svc_stopping);
    }

    /// "New devices by password": off by default, saved with the config, and
    /// disabled with the reason while unattended sessions are off.
    #[test]
    fn password_only_row_follows_the_config() {
        let state = |w: &SettingsWin| {
            w.sections()
                .into_iter()
                .flat_map(|s| s.2)
                .find_map(|r| match r.ctl {
                    Ctl::Toggle(UA_PW_ONLY, on) => Some((on, r.enabled, r.tip.clone())),
                    _ => None,
                })
                .expect("password-only row")
        };
        let mut w = demo(4);
        w.m.cfg.unattended = Default::default();
        let tip = Some(tr(S::TipUaPwOnly).to_owned());
        assert_eq!(state(&w), (false, true, tip.clone()));
        w.m.flip(UA_PW_ONLY);
        assert!(w.m.cfg.unattended.allow_password_only);
        assert_eq!(state(&w), (true, true, tip));
        w.m.cfg.unattended.allow = false;
        assert_eq!(state(&w).2, Some(tr(S::DepUa).to_owned()));
        assert!(!state(&w).1);
    }

    /// The Security tab rows: toggle state and the Remove row's enabled state.
    #[test]
    fn security_tab_service_rows() {
        let rows = |w: &SettingsWin| -> (bool, bool, Option<String>) {
            let all: Vec<RowSpec> = w.sections().into_iter().flat_map(|s| s.2).collect();
            let on = all
                .iter()
                .find_map(|r| match r.ctl {
                    Ctl::Toggle(UA_ENABLE, on) => Some(on),
                    _ => None,
                })
                .expect("service toggle row");
            let remove = all
                .iter()
                .find(|r| matches!(r.ctl, Ctl::Button(UA_DISABLE, _, _)))
                .expect("remove row");
            match &remove.ctl {
                Ctl::Button(_, label, _) => assert_eq!(label, tr(S::RemoveBtn)),
                _ => unreachable!(),
            }
            (on, remove.enabled, remove.tip.clone())
        };
        let mut w = demo(4);
        assert_eq!(rows(&w), (true, true, Some(tr(S::TipUaRemove).to_owned())));
        assert!(w.service_tip().contains("--service"));
        w.m.set_service(Svc::NotInstalled, false, None, "");
        assert_eq!(
            rows(&w),
            (false, false, Some(tr(S::DepSvcInstalled).to_owned()))
        );
        assert!(!w.service_tip().contains('\n'));
        w.m.set_service(Svc::Stopped, false, Some(true), IMAGE);
        assert!(!rows(&w).0);
        assert!(rows(&w).1);
        w.m.set_service(Svc::Starting, false, Some(true), IMAGE);
        assert!(!rows(&w).0);
        assert!(w.m.ua_status.starts_with(tr(S::SvcRowStarting)));
    }
}

#[cfg(test)]
mod server_field_tests {
    use super::*;

    /// With a built-in server the empty field reads "official server" (no
    /// address shown); without one the field is as before.
    #[test]
    fn server_field_hint_follows_the_build() {
        let (ph, desc, tip) = server_field_texts(true);
        assert_eq!(ph, tr(S::ServerOfficial));
        assert_eq!(desc, tr(S::ServerOwnDesc));
        assert_eq!(tip, S::TipServerOfficial);
        let (ph, desc, tip) = server_field_texts(false);
        assert_eq!(ph, "wss://…/archdesk/ws");
        assert_eq!(desc, tr(S::ServerDesc));
        assert_eq!(tip, S::TipServer);
    }

    /// Saving Settings with an empty server field keeps `[server] url` empty
    /// (the built-in server is never written); a typed URL is saved trimmed,
    /// and clearing it again returns to empty.
    #[test]
    fn empty_server_field_saves_empty() {
        let cfg = ClientConfig::default();
        let mut m = SettingsModel::new(&cfg, None, Path::new("C:\\x"), false);
        assert_eq!(m.server, "");
        assert_eq!(m.collect().unwrap().server.url, "");
        m.server = " wss://own.example/archdesk/ws ".into();
        assert_eq!(
            m.collect().unwrap().server.url,
            "wss://own.example/archdesk/ws"
        );
        m.server = "   ".into();
        let c = m.collect().unwrap();
        assert_eq!(c.server.url, "");
        assert_eq!(
            c.server.effective_url(),
            archdesk_config::config::built_in_server().unwrap_or("")
        );
    }
}
