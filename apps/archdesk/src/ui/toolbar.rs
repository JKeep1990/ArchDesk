//! Session toolbar (D): a translucent pill centred at the top of the viewer,
//! drawn with Direct2D into a per-pixel-alpha layered popup. Icon buttons on
//! one 32 px grid with equal 4 px gaps, connection quality + RTT on the left,
//! Disconnect on the right, tooltips under the pill. Slides in/out (180 ms)
//! and auto-hides unless pinned. Runs on the viewer thread, whose loop pumps
//! messages anyway; frames are rendered only while something changes.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, ClientToScreen};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_LBUTTON,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{self, Surface};
use super::host::{self, MenuItem};
use super::icons::Icon;
use super::layout::{Rect, Row, Scale};
use super::scene::{Align, Btn, HitKind, Id, Scene, Ui};
use super::theme::{Color, Theme, dur, ease, gap, radius, size, sp, ts};
use super::wide;
use crate::strings::{S, tr, trf};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_choices_follow_the_display() {
        assert_eq!(fps_steps_for(60), vec![15, 24, 30, 48, 60]);
        assert_eq!(fps_steps_for(144), vec![15, 24, 30, 48, 60, 90, 120]);
        assert_eq!(fps_steps_for(100), vec![15, 24, 30, 48, 60, 90]);
    }

    #[test]
    fn popup_toggle_open_close_switch_guard() {
        let t0 = Instant::now();
        let mut t = PopupToggle::default();
        assert!(t.click(QUALITY, t0), "first click opens");
        assert_eq!(t.open, Some(QUALITY));
        // The popup closes because the user clicked its icon again; the same
        // click then reaches the icon: it must not re-open.
        t.closed(QUALITY, t0);
        assert!(!t.click(QUALITY, t0 + Duration::from_millis(50)));
        assert_eq!(t.open, None);
        // Later, the icon opens again.
        assert!(t.click(QUALITY, t0 + Duration::from_secs(1)));
        // Clicking another icon while open switches directly.
        t.closed(QUALITY, t0 + Duration::from_secs(2));
        assert!(t.click(KEYS, t0 + Duration::from_secs(2)));
        assert_eq!(t.open, Some(KEYS));
        // Toggle closed without a popup round trip (e.g. keyboard).
        assert!(!t.click(KEYS, t0 + Duration::from_secs(3)));
        assert_eq!(t.open, None);
        assert!(is_popup(SOUND) && !is_popup(CHAT));
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BarAction {
    Preset(usize),
    Bitrate(u32),
    Fps(usize),
    Scale(usize),
    Monitor(usize),
    View(usize),
    ViewOnly(bool),
    Capture(bool),
    /// Send PrtScr / Win+Shift+S to the remote (default: local screenshot).
    ShotKeys(bool),
    Key(usize),
    Dot(bool),
    Screenshot,
    Fullscreen,
    Pin(bool),
    Disconnect,
    Chat,
    Files,
    Sound(bool),
    Mic(bool),
    Volume(u32),
    MuteToggle,
}

pub const KEY_CAD: usize = 1;
pub const KEY_WIN: usize = 2;
pub const KEY_ALTTAB: usize = 3;
pub const KEY_ESC: usize = 4;
pub const KEY_TASKMGR: usize = 5;
pub const KEY_PRINT: usize = 6;
/// Frame rates offered everywhere (toolbar, settings).
pub const FPS_BASE: [u32; 5] = [15, 24, 30, 48, 60];

/// [`FPS_BASE`] plus 90 / 120 when this PC's display runs at 90+ Hz (the
/// host still caps to its own display refresh and encoder speed).
pub fn fps_steps() -> Vec<u32> {
    fps_steps_for(display_refresh())
}

pub fn fps_steps_for(hz: u32) -> Vec<u32> {
    let mut v = FPS_BASE.to_vec();
    v.extend([90u32, 120].into_iter().filter(|f| *f <= hz));
    v
}

/// Refresh rate of the primary display (Hz), 60 if unknown.
pub fn display_refresh() -> u32 {
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, VREFRESH};
    // SAFETY: screen DC, released below.
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        let hz = GetDeviceCaps(dc, VREFRESH as i32);
        ReleaseDC(std::ptr::null_mut(), dc);
        if hz > 1 { hz as u32 } else { 60 }
    }
}
pub const SCALES: [u32; 3] = [100, 75, 50];
const BITRATES: [u32; 7] = [500, 1000, 2000, 4000, 8000, 12_000, 20_000];

/// What the toolbar shows.
#[derive(Clone, Debug, PartialEq)]
pub struct BarModel {
    pub rtt: Option<u32>,
    /// Tooltip of the indicator: base RTT, effective target, measured output.
    pub stats: String,
    /// Screenshot hotkey shown in the tooltip ("F12").
    pub shot_key: String,
    /// (queueing delay ms, loss %) for the quality colour.
    pub link: Option<(u32, u32)>,
    pub preset: usize,
    pub kbps: u32,
    pub fps: u32,
    pub scale: u32,
    pub view_mode: usize,
    pub view_only: bool,
    pub capture: bool,
    pub shot_keys: bool,
    pub dot: bool,
    pub pinned: bool,
    pub sound_on: bool,
    pub muted: bool,
    /// Speaker volume (%).
    pub volume: u32,
    pub mic_on: bool,
    pub speaker_ok: bool,
    pub mic_ok: bool,
    pub chat_ok: bool,
    pub files_ok: bool,
    pub unread: u32,
    pub monitors: Vec<String>,
    pub monitor: usize,
    /// Toolbar item whose popup is open (pressed look).
    pub open: Option<u32>,
    pub chat_open: bool,
    pub files_open: bool,
}

impl Default for BarModel {
    fn default() -> Self {
        BarModel {
            rtt: None,
            stats: String::new(),
            shot_key: String::new(),
            link: None,
            preset: 0,
            kbps: 8000,
            fps: 30,
            scale: 100,
            view_mode: 0,
            view_only: false,
            capture: true,
            shot_keys: false,
            dot: false,
            pinned: false,
            sound_on: true,
            muted: false,
            volume: 100,
            mic_on: false,
            speaker_ok: false,
            mic_ok: false,
            chat_ok: true,
            files_ok: true,
            unread: 0,
            monitors: Vec::new(),
            monitor: 0,
            open: None,
            chat_open: false,
            files_open: false,
        }
    }
}

const QUALITY: Id = 1;
const MONITOR: Id = 2;
const VIEW: Id = 3;
const KEYS: Id = 4;
const SOUND: Id = 5;
const MIC: Id = 6;
pub(crate) const CHAT: Id = 7;
const FILES: Id = 8;
const SHOT: Id = 9;
const FULL: Id = 10;
const PIN: Id = 11;
const DISC: Id = 12;
/// The RTT indicator (tooltip: effective target, encoder output, reason).
const STATS: Id = 13;

/// Toolbar items that open a popup.
fn is_popup(id: Id) -> bool {
    matches!(id, QUALITY | MONITOR | KEYS | SOUND)
}

/// Toggle state of the toolbar popups: a second click on the same icon
/// closes, a click on another icon switches. The click that dismisses a
/// popup must not re-open it (guard window after the dismissal).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PopupToggle {
    pub open: Option<Id>,
    closed: Option<(Id, Instant)>,
}

/// Clicks on the icon that just closed its popup are ignored this long.
pub const REOPEN_GUARD: Duration = Duration::from_millis(400);

impl PopupToggle {
    /// A click on `id`: true = open its popup now.
    pub fn click(&mut self, id: Id, now: Instant) -> bool {
        if let Some((c, t)) = self.closed.take()
            && c == id
            && now.saturating_duration_since(t) < REOPEN_GUARD
        {
            return false;
        }
        if self.open == Some(id) {
            self.open = None;
            return false;
        }
        self.open = Some(id);
        true
    }

    /// The popup of `id` closed (selection, Esc or outside click).
    pub fn closed(&mut self, id: Id, now: Instant) {
        if self.open == Some(id) {
            self.open = None;
        }
        self.closed = Some((id, now));
    }
}

/// RTT -> 0 (none) .. 3 (excellent).
/// Link quality 0..=3 from what the user feels: the queueing delay (RTT
/// above its baseline) and loss. A slow but steady relay (500 ms RTT, no
/// queue, no loss) is "good"; `rtt` alone only matters before the first stats.
pub fn quality_level(rtt: Option<u32>, link: Option<(u32, u32)>) -> u8 {
    match (rtt, link) {
        (None, _) => 0,
        (Some(_), Some((queue_ms, loss_pct))) => {
            if queue_ms > 250 || loss_pct > 10 {
                1
            } else if queue_ms > 80 || loss_pct > 2 {
                2
            } else {
                3
            }
        }
        (Some(r), None) if r <= 150 => 3,
        (Some(_), None) => 2,
    }
}

/// Quality panel: Mode (segmented), Bitrate (Manual only), FPS, Resolution,
/// View (each a short dropdown row).
pub fn quality_sections(m: &BarModel) -> Vec<super::barpanel::Section> {
    use super::barpanel::Section;
    let modes = [
        S::ModeAuto,
        S::ModeSpeed,
        S::ModeBalance,
        S::ModeQuality,
        S::ModeManual,
    ];
    let mut v = vec![Section::Seg {
        title: tr(S::QualityLabel).to_owned(),
        items: modes
            .iter()
            .enumerate()
            .map(|(i, s)| MenuItem::new(100 + i as u32, tr(*s)).check(i == m.preset))
            .collect(),
    }];
    // Presets set the bitrate; it is free only in Manual.
    v.push(Section::Pick {
        title: tr(S::BarBitrate).to_owned(),
        items: BITRATES
            .iter()
            .map(|k| {
                MenuItem::new(200 + k / 100, trf(S::Mbps, &[&super::settings_mbps(*k)]))
                    .check(*k == m.kbps)
                    .enable(m.preset == 4)
            })
            .collect(),
    });
    v.push(Section::Pick {
        title: tr(S::BarFps).to_owned(),
        items: fps_steps()
            .iter()
            .enumerate()
            .map(|(i, f)| MenuItem::new(500 + i as u32, format!("{f} fps")).check(*f == m.fps))
            .collect(),
    });
    v.push(Section::Pick {
        title: tr(S::BarResolution).to_owned(),
        items: SCALES
            .iter()
            .enumerate()
            .map(|(i, s)| MenuItem::new(600 + i as u32, format!("{s} %")).check(*s == m.scale))
            .collect(),
    });
    v.push(Section::Seg {
        title: tr(S::ViewMode).to_owned(),
        items: [tr(S::ViewFit), "100 %", tr(S::ViewFill)]
            .iter()
            .enumerate()
            .map(|(i, s)| MenuItem::new(700 + i as u32, *s).check(i == m.view_mode))
            .collect(),
    });
    v
}

/// Keys panel: System / Windows shortcuts and capture options.
pub fn keys_sections(m: &BarModel) -> Vec<super::barpanel::Section> {
    use super::barpanel::Section;
    let item = |k: usize, t: &str| MenuItem::new(k as u32, t);
    vec![
        Section::Actions {
            title: tr(S::BarKeysSystem).to_owned(),
            items: vec![
                item(KEY_CAD, "Ctrl+Alt+Del"),
                item(KEY_TASKMGR, "Ctrl+Shift+Esc"),
                item(KEY_PRINT, "PrtScr"),
            ],
        },
        Section::Actions {
            title: tr(S::BarKeysWindows).to_owned(),
            items: vec![
                item(KEY_WIN, "Win"),
                item(KEY_ALTTAB, "Alt+Tab"),
                item(KEY_ESC, "Esc"),
            ],
        },
        Section::Checks {
            title: tr(S::BarKeysCapture).to_owned(),
            items: vec![
                MenuItem::new(50, tr(S::KeyCapture)).check(m.capture),
                MenuItem::new(52, tr(S::ShotKeysSend))
                    .check(m.shot_keys)
                    .enable(m.capture),
                MenuItem::new(51, tr(S::DotCursorLong)).check(m.dot),
            ],
        },
    ]
}

/// Sound panel: speakers (on, mute, volume) and microphone.
pub fn sound_sections(m: &BarModel) -> Vec<super::barpanel::Section> {
    use super::barpanel::Section;
    vec![
        Section::Checks {
            title: tr(S::Speakers).to_owned(),
            items: vec![
                MenuItem::new(1, tr(S::SoundTip))
                    .check(m.sound_on)
                    .enable(m.speaker_ok),
                MenuItem::new(2, tr(S::Mute))
                    .check(m.muted)
                    .enable(m.sound_on),
            ],
        },
        Section::Seg {
            title: tr(S::BarVolume).to_owned(),
            items: [25u32, 50, 75, 100]
                .iter()
                .map(|v| {
                    MenuItem::new(1000 + v, format!("{v} %"))
                        .check(m.volume == *v)
                        .enable(m.sound_on)
                })
                .collect(),
        },
        Section::Checks {
            title: tr(S::BarMic).to_owned(),
            items: vec![
                MenuItem::new(3, tr(S::MicTip))
                    .check(m.mic_on)
                    .enable(m.mic_ok),
            ],
        },
    ]
}

/// Shadow margin around the pill and the gap from the viewer's top edge (DIP).
const MARGIN: i32 = sp::S16;
const TOP: i32 = sp::S12;

fn indicator_w(ui: &Ui) -> i32 {
    ui.grid_up(ui.px(sp::S16) + ui.px(gap::INLINE) + ui.text_w("000 ms", ts::MONO_STRONG))
}

fn buttons(m: &BarModel) -> Vec<(Id, Icon, Btn, bool, S)> {
    let act = |on: bool| if on { Btn::HudActive } else { Btn::Hud };
    let pop = |id: Id| act(m.open == Some(id));
    let sound_icon = if m.sound_on && !m.muted {
        Icon::Speaker
    } else {
        Icon::SpeakerOff
    };
    vec![
        (QUALITY, Icon::Chart, pop(QUALITY), true, S::QualityLabel),
        (
            MONITOR,
            Icon::Monitor,
            pop(MONITOR),
            m.monitors.len() > 1,
            S::MonitorTip,
        ),
        (VIEW, Icon::Eye, act(m.view_only), true, S::ViewOnly),
        (KEYS, Icon::Keyboard, pop(KEYS), true, S::KeysTip),
        (SOUND, sound_icon, pop(SOUND), m.speaker_ok, S::SoundTip),
        (
            MIC,
            if m.mic_on { Icon::Mic } else { Icon::MicOff },
            act(m.mic_on),
            m.mic_ok,
            S::MicTip,
        ),
        (
            CHAT,
            Icon::Chat,
            act(m.chat_open),
            m.chat_ok,
            if m.chat_open {
                S::ChatHide
            } else {
                S::ChatShow
            },
        ),
        (
            FILES,
            Icon::Folder,
            act(m.files_open),
            m.files_ok,
            if m.files_open {
                S::FilesHide
            } else {
                S::FileManager
            },
        ),
        (SHOT, Icon::Camera, Btn::Hud, true, S::ScreenshotTip),
        (FULL, Icon::Fullscreen, Btn::Hud, true, S::FullscreenTip),
        (PIN, Icon::Pin, act(m.pinned), true, S::PinTip),
    ]
}

/// Pill width in px for the model.
pub fn pill_w(ui: &Ui, m: &BarModel) -> i32 {
    let b = ui.px(size::COMPACT);
    let g = ui.px(gap::TIGHT);
    let n = buttons(m).len() as i32 + 1;
    let pad = ui.px(gap::INLINE);
    let div = ui.px(sp::S16);
    pad + indicator_w(ui) + div + n * b + (n - 2) * g + div + pad
}

/// Window size (px) for the model.
pub fn window_size(ui: &Ui, m: &BarModel) -> (i32, i32) {
    let w = pill_w(ui, m) + 2 * ui.px(MARGIN);
    let h =
        ui.px(TOP) + ui.px(size::PILL) + ui.px(gap::INLINE) + ui.px(size::TOOLTIP) + ui.px(MARGIN);
    (w, h)
}

/// Builds the pill (`t` = appear progress 0..1).
pub fn build(ui: &mut Ui, m: &BarModel, t: f32) {
    let p = ui.th.p;
    let pw = pill_w(ui, m);
    let ph = ui.px(size::PILL);
    let x = (ui.w - pw) / 2;
    let slide = ((1.0 - t) * -(ph + ui.px(TOP)) as f32).round();
    let pill = Rect::new(x, ui.px(TOP), pw, ph);
    ui.alpha(t);
    ui.xform(0.0, slide, 1.0, pill);
    ui.shadow(
        pill,
        ph / 2,
        ui.px(sp::S12),
        ui.px(sp::S4),
        Color {
            a: 0.35,
            ..p.shadow
        },
    );
    ui.fill(pill, p.hud, radius::FULL);
    ui.stroke(pill, p.hud_border, radius::FULL);
    let mut row = Row::new(pill.pad(ui.px(gap::INLINE), 0, ui.px(gap::INLINE), 0), 0);
    // Quality indicator: 4 bars + RTT.
    let ind = row.left(indicator_w(ui));
    let lvl = quality_level(m.rtt, m.link);
    let qc = match lvl {
        3 | 2 => p.success,
        1 => p.warning,
        _ => p.danger,
    };
    let bw = ui.px(2);
    let bg = ui.px(2);
    let bars = ui.px(sp::S16);
    let base = ind.cy() + bars / 2;
    for i in 0..4 {
        let bh = ui.px(4 * (i + 1));
        let bx = ind.x + i * (bw + bg);
        let c = if (i as u8) < lvl.max(1) {
            qc
        } else {
            p.hud_border
        };
        ui.fill(Rect::new(bx, base - bh, bw, bh), c, ui.px(1));
    }
    let rtt = m
        .rtt
        .map_or_else(|| "\u{2014}".to_owned(), |r| format!("{r} ms"));
    let tr_ = Rect::new(
        ind.x + bars + ui.px(gap::INLINE),
        ind.y,
        ind.w - bars - ui.px(gap::INLINE),
        ind.h,
    );
    ui.text_mid(tr_, &rtt, ts::MONO_STRONG, qc, Align::Left);
    if !m.stats.is_empty() {
        ui.hit_tip(STATS, ind, HitKind::Area, true, Some(&m.stats));
    }
    let stats_tip = (ui.hovered(STATS) && !m.stats.is_empty()).then(|| (ind, m.stats.clone()));
    let div = |ui: &mut Ui, r: Rect| {
        let h = ui.px(sp::S24);
        ui.vline(r.cx(), r.cy() - h / 2, h, ui.th.p.hud_border);
    };
    let d1 = row.left(ui.px(sp::S16));
    div(ui, d1);
    let b = ui.px(size::COMPACT);
    let mut tip: Option<(Rect, String)> = stats_tip;
    for (i, (id, ic, kind, en, s)) in buttons(m).into_iter().enumerate() {
        if i > 0 {
            row.skip_left(ui.px(gap::TIGHT));
        }
        let r = row.left(b).vcenter(b);
        ui.icon_button(id, r, ic, kind, en, Some(tr(s)), 0.0);
        if id == CHAT && m.unread > 0 {
            let d = ui.px(size::DOT);
            ui.dot(r.right() - d, r.y + d, d + ui.px(2), p.hud);
            ui.dot(r.right() - d, r.y + d, d, p.accent);
        }
        if ui.hovered(id) {
            let label = if id == CHAT && m.unread > 0 {
                format!("{} ({})", tr(s), m.unread)
            } else if id == SHOT && !m.shot_key.is_empty() {
                format!("{} ({})", tr(s), m.shot_key)
            } else {
                tr(s).to_owned()
            };
            tip = Some((r, label));
        }
    }
    let d2 = row.left(ui.px(sp::S16));
    div(ui, d2);
    let r = row.left(b).vcenter(b);
    ui.icon_button(
        DISC,
        r,
        Icon::Disconnect,
        Btn::HudDanger,
        true,
        Some(tr(S::Disconnect)),
        0.0,
    );
    if ui.hovered(DISC) {
        tip = Some((r, tr(S::Disconnect).to_owned()));
    }
    if let Some((r, label)) = tip {
        let th = ui.px(size::TOOLTIP);
        // Never wider than the window (`clamp` would panic -> abort).
        let tw = ui
            .grid_up(ui.text_w(&label, ts::SMALL) + 2 * ui.px(gap::CONTROL_X))
            .min(ui.w);
        let tx = (r.cx() - tw / 2).min(ui.w - tw).max(0);
        let tr2 = Rect::new(tx, pill.bottom() + ui.px(gap::INLINE), tw, th);
        ui.fill(tr2, p.hud_tip, ui.px(radius::SM));
        ui.stroke(tr2, p.hud_border, ui.px(radius::SM));
        ui.text_mid(tr2, &label, ts::SMALL, p.hud_text, Align::Center);
    }
    ui.unxform();
    ui.unalpha();
}

// ------------------------------------------------------------- window

thread_local! {
    static ACTIONS: RefCell<Vec<BarAction>> = const { RefCell::new(Vec::new()) };
    static BAR: RefCell<Option<BarState>> = const { RefCell::new(None) };
}

fn push(a: BarAction) {
    ACTIONS.with(|q| q.borrow_mut().push(a));
}

/// Actions clicked since the last call.
pub fn take_actions() -> Vec<BarAction> {
    ACTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

/// Tests: the toolbar window and the screen-relative rectangle of `id`.
#[cfg(test)]
pub fn test_hit(id: Id) -> Option<(HWND, Rect)> {
    BAR.with(|b| {
        let b = b.borrow();
        let s = b.as_ref()?;
        s.scene.hit(id).map(|h| (s.hwnd, h.r))
    })
}

/// All interactive toolbar ids (tests).
#[cfg(test)]
pub const ALL_IDS: [Id; 13] = [
    QUALITY, MONITOR, VIEW, KEYS, SOUND, MIC, CHAT, FILES, SHOT, FULL, PIN, DISC, STATS,
];

struct BarState {
    hwnd: HWND,
    owner: HWND,
    surf: Surface,
    scene: Scene,
    hover: Option<Id>,
    pressed: Option<Id>,
    tracking: bool,
    m: BarModel,
    /// Visibility target and animation.
    target: bool,
    t: f32,
    t_from: f32,
    anim_at: Option<Instant>,
    dirty: bool,
    last_activity: Instant,
    pos: (i32, i32, i32, i32),
    toggle: PopupToggle,
    /// The open (non-modal) section panel: its toolbar icon and window.
    panel: Option<(Id, HWND)>,
    /// ThemeManager generation last painted with.
    theme_gen: u32,
}

/// The open panel window (tests).
#[cfg(test)]
pub fn test_panel() -> Option<HWND> {
    BAR.with(|b| {
        b.borrow()
            .as_ref()?
            .panel
            .map(|p| p.1)
            .filter(|h| super::barpanel::is_open(*h))
    })
}

/// Sections and pick handler of a toolbar panel. The handler turns a panel
/// item into a [`BarAction`]; key combos are one-shot (they close the panel),
/// everything else keeps it open for the next change.
fn panel_for(
    id: Id,
    m: &BarModel,
) -> Option<(
    &'static str,
    Vec<super::barpanel::Section>,
    super::barpanel::OnPick,
)> {
    Some(match id {
        QUALITY => (
            "quality",
            quality_sections(m),
            Box::new(|c, _| {
                match c {
                    100..=104 => push(BarAction::Preset((c - 100) as usize)),
                    200..=499 => push(BarAction::Bitrate((c - 200) * 100)),
                    500..=599 => push(BarAction::Fps((c - 500) as usize)),
                    600..=699 => push(BarAction::Scale((c - 600) as usize)),
                    700..=799 => push(BarAction::View((c - 700) as usize)),
                    _ => {}
                }
                false
            }),
        ),
        KEYS => (
            "keys",
            keys_sections(m),
            Box::new(|c, on| match c {
                50 => {
                    push(BarAction::Capture(on));
                    false
                }
                51 => {
                    push(BarAction::Dot(on));
                    false
                }
                52 => {
                    push(BarAction::ShotKeys(on));
                    false
                }
                1..=6 => {
                    push(BarAction::Key(c as usize));
                    true
                }
                _ => false,
            }),
        ),
        SOUND => (
            "sound",
            sound_sections(m),
            Box::new(|c, on| {
                match c {
                    1 => push(BarAction::Sound(on)),
                    2 => push(BarAction::MuteToggle),
                    3 => push(BarAction::Mic(on)),
                    1000..=1100 => push(BarAction::Volume(c - 1000)),
                    _ => {}
                }
                false
            }),
        ),
        _ => return None,
    })
}

/// Handle owned by the viewer.
pub struct Toolbar;

impl Toolbar {
    pub fn create(owner: HWND, m: BarModel) -> Option<Toolbar> {
        let class = "ArchDeskSessionBar";
        super::register_class(class, Some(bar_proc));
        let c = wide(class);
        // SAFETY: valid class/owner; the popup is owned by the viewer window.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                c.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                owner,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        BAR.with(|b| {
            *b.borrow_mut() = Some(BarState {
                hwnd,
                owner,
                surf: Surface::new(),
                scene: Scene::default(),
                hover: None,
                pressed: None,
                tracking: false,
                m,
                target: false,
                t: 0.0,
                t_from: 0.0,
                anim_at: None,
                dirty: true,
                last_activity: Instant::now(),
                pos: (i32::MIN, 0, 0, 0),
                toggle: PopupToggle::default(),
                panel: None,
                theme_gen: super::theme_mgr::generation(),
            });
        });
        Some(Toolbar)
    }

    /// Changes the model (re-rendered on the next update).
    pub fn model(&self, f: impl FnOnce(&mut BarModel)) {
        BAR.with(|b| {
            if let Ok(mut b) = b.try_borrow_mut()
                && let Some(s) = b.as_mut()
            {
                let before = s.m.clone();
                f(&mut s.m);
                if s.m != before {
                    s.dirty = true;
                    // The open panel's controls follow the model live.
                    if let Some((id, p)) = s.panel
                        && let Some((_, secs, _)) = panel_for(id, &s.m)
                    {
                        super::barpanel::update(p, secs);
                    }
                }
            }
        });
    }

    /// Mouse near the top edge / toolbar used: keep it visible a while.
    pub fn activity(&self, now: Instant) {
        BAR.with(|b| {
            if let Ok(mut b) = b.try_borrow_mut()
                && let Some(s) = b.as_mut()
            {
                s.last_activity = now;
            }
        });
    }

    /// Follows the viewer, auto-hides, animates, renders when needed.
    pub fn update(&self, now: Instant) {
        BAR.with(|b| {
            let Ok(mut b) = b.try_borrow_mut() else {
                return;
            };
            let Some(s) = b.as_mut() else { return };
            s.update(now);
        });
    }
}

impl Drop for Toolbar {
    fn drop(&mut self) {
        if let Some(s) = BAR.with(|b| b.borrow_mut().take()) {
            // SAFETY: our windows.
            if let Some((_, p)) = s.panel
                && super::barpanel::is_open(p)
            {
                unsafe { DestroyWindow(p) };
            }
            // SAFETY: our window.
            unsafe { DestroyWindow(s.hwnd) };
        }
    }
}

fn hud_theme() -> Theme {
    // The pill follows the app theme (light or dark HUD palette).
    host::current_theme()
}

impl BarState {
    fn scale(&self) -> Scale {
        // SAFETY: plain query.
        let dpi = unsafe { GetDpiForWindow(self.owner) };
        Scale::new(if dpi == 0 { 96 } else { dpi })
    }

    fn update(&mut self, now: Instant) {
        let mut cur = POINT { x: 0, y: 0 };
        // SAFETY: plain query.
        unsafe { GetCursorPos(&mut cur) };
        let (x, y, w, h) = self.pos;
        if cur.x >= x && cur.x < x + w && cur.y >= y && cur.y < y + h && self.t > 0.5 {
            self.last_activity = now;
        }
        // An open panel keeps the toolbar shown (pointer over it / focus in
        // it); once it closed, the usual 1.5 s grace runs.
        match self.panel {
            Some((_, p)) if super::barpanel::is_open(p) => self.last_activity = now,
            Some(_) => {
                self.panel = None;
                self.m.open = None;
                self.dirty = true;
            }
            None => {}
        }
        let want = self.m.pinned
            || now.saturating_duration_since(self.last_activity) < Duration::from_millis(1500);
        if want != self.target {
            self.target = want;
            self.t_from = self.t;
            self.anim_at = Some(now);
            self.dirty = true;
        }
        let g = super::theme_mgr::generation();
        if g != self.theme_gen {
            self.theme_gen = g;
            self.dirty = true;
        }
        let motion = host::system_motion();
        if let Some(at) = self.anim_at {
            let k = if motion {
                ((now - at).as_secs_f32() * 1000.0 / dur::BASE as f32).min(1.0)
            } else {
                1.0
            };
            let goal = if self.target { 1.0 } else { 0.0 };
            self.t = self.t_from + (goal - self.t_from) * ease::out(k);
            if k >= 1.0 {
                self.anim_at = None;
                self.t = goal;
            }
            self.dirty = true;
        }
        if self.dirty {
            self.render();
        }
    }

    fn render(&mut self) {
        self.dirty = false;
        if self.t <= 0.0 {
            // SAFETY: our window.
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            self.pos = (i32::MIN, 0, 0, 0);
            return;
        }
        let Ok(tx) = gfx::text() else { return };
        let s = self.scale();
        let th = hud_theme();
        let probe = Ui::new(s, th, 0, 0, &tx);
        let (w, h) = window_size(&probe, &self.m);
        let mut ui = Ui::new(s, th, w, h, &tx);
        ui.hover = self.hover;
        ui.pressed = self.pressed;
        build(&mut ui, &self.m, ease::out(self.t));
        self.scene = ui.scene;
        if gfx::paint(&mut self.surf, &self.scene, s, Color::TRANSPARENT, true).is_err() {
            return;
        }
        // SAFETY: plain window queries on the owner.
        let (ox, oy, ow) = unsafe {
            let mut c: RECT = std::mem::zeroed();
            GetClientRect(self.owner, &mut c);
            let mut p = POINT { x: 0, y: 0 };
            ClientToScreen(self.owner, &mut p);
            (p.x, p.y, c.right - c.left)
        };
        let x = ox + (ow - w) / 2;
        let y = oy;
        self.pos = (x, y, w, h);
        let pt = POINT { x, y };
        let sz = SIZE { cx: w, cy: h };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: our layered window and DIB DC.
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &pt,
                &sz,
                self.surf.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            if IsWindowVisible(self.hwnd) == 0 {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    /// Toggle semantics: opens a popup, a second click closes it, a click on
    /// another icon while one is open switches to it.
    fn click(&mut self, first: Id) {
        // A section panel is open: its icon again closes it, any other icon
        // closes it too (and opens its own panel / acts).
        if let Some((open, p)) = self.panel.take() {
            use super::barpanel::{PanelEvent, closes};
            let alive = super::barpanel::is_open(p);
            let same = alive && open == first;
            let ev = if same {
                PanelEvent::SameIcon
            } else {
                PanelEvent::OtherIcon
            };
            if !closes(ev) {
                self.panel = Some((open, p));
                return;
            }
            super::barpanel::close(p);
            self.m.open = None;
            self.dirty = true;
            if same {
                self.render();
                return;
            }
        }
        if panel_for(first, &self.m).is_some() {
            self.open_panel(first);
            return;
        }
        let mut id = first;
        loop {
            if !is_popup(id) {
                self.act(id);
                return;
            }
            if !self.toggle.click(id, Instant::now()) {
                return;
            }
            self.m.open = Some(id);
            self.dirty = true;
            self.render();
            self.act(id);
            self.toggle.closed(id, Instant::now());
            self.m.open = None;
            self.dirty = true;
            self.render();
            match self.dismissed_by_click() {
                Some(next) if next != id && panel_for(next, &self.m).is_some() => {
                    self.open_panel(next);
                    return;
                }
                Some(next) if next != id => id = next,
                _ => return,
            }
        }
    }

    /// After a popup closed: where did a dismissing left click land? Another
    /// toolbar icon -> that icon (switch). Outside the toolbar -> replayed to
    /// the window under the cursor, so the remote desktop still gets it.
    fn dismissed_by_click(&self) -> Option<Id> {
        // SAFETY: plain input/window queries; posting to a window of this thread.
        unsafe {
            if GetAsyncKeyState(i32::from(VK_LBUTTON)) >= 0 {
                return None;
            }
            let mut p = POINT { x: 0, y: 0 };
            GetCursorPos(&mut p);
            let under = WindowFromPoint(p);
            if under == self.hwnd {
                let mut c = p;
                ScreenToClient(self.hwnd, &mut c);
                return self
                    .scene
                    .hit_at(c.x, c.y)
                    .filter(|h| h.enabled)
                    .map(|h| h.id);
            }
            if !under.is_null()
                && GetWindowThreadProcessId(under, null_mut()) == GetCurrentThreadId()
            {
                let mut c = p;
                ScreenToClient(under, &mut c);
                let lp = ((c.y as u16 as isize) << 16) | (c.x as u16 as isize);
                PostMessageW(under, WM_LBUTTONDOWN, 1, lp);
            }
            None
        }
    }

    /// Opens the non-modal section panel of `id` under its icon.
    fn open_panel(&mut self, id: Id) {
        let Some((key, secs, on_pick)) = panel_for(id, &self.m) else {
            return;
        };
        let Some(h) = self.scene.hit(id) else { return };
        let mut p = POINT { x: h.r.x, y: h.r.y };
        // SAFETY: our window; plain query.
        let dpi = unsafe {
            ClientToScreen(self.hwnd, &mut p);
            GetDpiForWindow(self.hwnd).max(96)
        };
        let anchor = Rect::new(p.x, p.y, h.r.w, h.r.h + 4);
        let w = super::barpanel::open(self.hwnd, key, anchor, secs, Scale::new(dpi), on_pick);
        if super::barpanel::is_open(w) {
            self.panel = Some((id, w));
            self.m.open = Some(id);
            self.dirty = true;
            self.render();
        }
    }

    fn act(&mut self, id: Id) {
        let m = self.m.clone();
        let menu = |items: Vec<MenuItem>, hwnd: HWND, scene: &Scene| -> Option<u32> {
            let h = scene.hit(id)?;
            let mut p = POINT {
                x: h.r.x,
                y: h.r.bottom(),
            };
            // SAFETY: our window.
            unsafe { ClientToScreen(hwnd, &mut p) };
            host::popup_menu(hwnd, &items, p.x, p.y + 4)
        };
        match id {
            QUALITY | KEYS | SOUND => self.open_panel(id),
            MONITOR => {
                let items = m
                    .monitors
                    .iter()
                    .enumerate()
                    .map(|(i, n)| MenuItem::new(i as u32 + 1, n.clone()).check(i == m.monitor))
                    .collect();
                if let Some(c) = menu(items, self.hwnd, &self.scene) {
                    push(BarAction::Monitor((c - 1) as usize));
                }
            }
            VIEW => push(BarAction::ViewOnly(!m.view_only)),

            MIC => push(BarAction::Mic(!m.mic_on)),
            CHAT => push(BarAction::Chat),
            FILES => push(BarAction::Files),
            SHOT => push(BarAction::Screenshot),
            FULL => push(BarAction::Fullscreen),
            PIN => push(BarAction::Pin(!m.pinned)),
            DISC => push(BarAction::Disconnect),
            _ => {}
        }
    }
}

fn xy(lp: LPARAM) -> (i32, i32) {
    (
        i32::from((lp & 0xffff) as u16 as i16),
        i32::from(((lp >> 16) & 0xffff) as u16 as i16),
    )
}

extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    let handled = BAR.with(|b| {
        let Ok(mut b) = b.try_borrow_mut() else {
            return false;
        };
        let Some(s) = b.as_mut().filter(|s| s.hwnd == hwnd) else {
            return false;
        };
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = xy(lp);
                s.last_activity = Instant::now();
                let h = s.scene.hit_at(x, y).filter(|h| h.enabled).map(|h| h.id);
                if h != s.hover {
                    s.hover = h;
                    s.dirty = true;
                    s.render();
                }
                if !s.tracking {
                    s.tracking = true;
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    // SAFETY: valid struct.
                    unsafe { TrackMouseEvent(&mut t) };
                }
                true
            }
            WM_MOUSELEAVE => {
                s.tracking = false;
                if s.hover.take().is_some() {
                    s.dirty = true;
                    s.render();
                }
                true
            }
            WM_LBUTTONDOWN => {
                let (x, y) = xy(lp);
                s.pressed = s.scene.hit_at(x, y).filter(|h| h.enabled).map(|h| h.id);
                // SAFETY: our window.
                unsafe { SetCapture(hwnd) };
                s.dirty = true;
                s.render();
                true
            }
            WM_LBUTTONUP => {
                let (x, y) = xy(lp);
                // SAFETY: trivial.
                unsafe { ReleaseCapture() };
                let over = s.scene.hit_at(x, y).map(|h| h.id);
                if let Some(p) = s.pressed.take() {
                    s.dirty = true;
                    s.render();
                    if over == Some(p) {
                        s.last_activity = Instant::now();
                        s.click(p);
                        s.hover = None;
                        s.dirty = true;
                    }
                }
                true
            }
            _ => false,
        }
    });
    if handled {
        return 0;
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
