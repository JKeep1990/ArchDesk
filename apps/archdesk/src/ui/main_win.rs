//! Main window (A): "my PC" column (ID, one-time password, server status,
//! unattended access) and the connect column (ID/password form, options,
//! address book / recents). Custom-drawn on the shared token grid; all
//! behaviour (worker, address book, settings) is kept from the v1 window.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_config::addressbook::{AddressBook, EntryEdit};
use archdesk_config::config::ClientConfig;
use archdesk_config::now_ms;
use archdesk_proto::DeviceId;
use archdesk_session::{Role, Status};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::PostQuitMessage;

use super::conn;
use super::host::{Ev, Host, MenuItem, View, popup_menu};
use super::icons::Icon;
use super::layout::{Col, Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Ui, avatar_color, initials};
use super::theme::{Color, RISE_DY, SHAKE_DX, Theme, dur, ease, gap, icon, radius, size, ts};
use super::worker::{Cmd, NetState, Note, Worker};
use super::{Paths, WM_APP_NOTE, copy_to_clipboard, message_box};
use crate::strings::{self, S, tr, trf};

// ----------------------------------------------------------------- ids

pub(crate) const COPY: Id = 1;
const PW_EYE: Id = 2;
const PW_NEW: Id = 3;
pub(crate) const UA_TOGGLE: Id = 4;
const UA_LINK: Id = 5;
pub(crate) const SETTINGS: Id = 6;
pub(crate) const F_REMOTE: Id = 10;
pub(crate) const F_PW: Id = 11;
pub(crate) const CONNECT: Id = 12;
pub(crate) const VIEW_ONLY: Id = 13;
pub(crate) const QUALITY: Id = 14;
pub(crate) const TAB_BOOK: Id = 15;
const TAB_RECENT: Id = 16;
pub(crate) const ADD: Id = 17;
const F_RENAME: Id = 18;
pub(crate) const CARD: Id = 100;
const CARD_GO: Id = 1000;
/// Star toggle on a card (favorite).
const CARD_STAR: Id = 1500;

const T_COPIED: u32 = 1;
const T_TICK: u32 = 2;
/// Presence of address-book contacts (once a minute while online).
const T_PRESENCE: u32 = 3;
/// `--answer-call`: watch login / join (1 s).
pub(crate) const T_ANSWER: u32 = 9;
/// Service state poll (only while visible).
const T_SVC: u32 = 10;
/// Background update check (30 s after start, then every 24 h).
pub(crate) const T_UPDATE: u32 = 11;
/// After an update: does the service need this exe too (once, ~2 s after start).
pub(crate) const T_UPD_SVC: u32 = 12;
/// A second launch handed an intent over (`instance::take_inbox`).
pub(crate) const T_HANDOFF: u32 = 13;
const RETRY: Id = 19;
const RECONNECT: Id = 20;
const THEME_TOGGLE: Id = 21;
/// Accepted call invitation: open the call window (from the dialog thread).
pub(crate) const OPEN_CALL_MSG: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x241;
const STATUS: Id = 22;
/// Top navigation bar.
pub(crate) const NAV_REMOTE: Id = 30;
pub(crate) const NAV_CALLS: Id = 31;
pub(crate) const NAV_START: Id = 32;
pub(crate) const NAV_INCALL: Id = 33;
pub(crate) const NAV_BOOK: Id = 34;

const MENU_CONNECT: u32 = 1;
const MENU_VIEW: u32 = 2;
const MENU_RENAME: u32 = 3;
const MENU_REMOVE: u32 = 4;
const MENU_FAV: u32 = 5;

/// Quality presets offered before connecting (same order as the toolbar).
const QUALITIES: [S; 4] = [S::ModeAuto, S::ModeSpeed, S::ModeBalance, S::ModeQuality];

// --------------------------------------------------------------- model

#[derive(Clone, Debug, PartialEq)]
pub struct Contact {
    pub uid: String,
    pub name: String,
    pub id: String,
    pub last: Option<u64>,
    pub favorite: bool,
    /// Identity key state of that PC (badge on the card).
    pub host: crate::host_keys::HostState,
    /// Online (the contact chose to be visible and is connected).
    pub online: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Book,
    Recent,
}

/// Top-level sections of the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Remote,
    Calls,
}

/// Unattended service state for the toggle row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Svc {
    NotInstalled,
    Running,
    Stopped,
    /// Start / stop pending.
    Starting,
}

/// Service state from the SCM query (`state`: "starting" / "stopping" =
/// pending).
pub fn svc_of(installed: bool, running: bool, state: &str) -> Svc {
    match (installed, running) {
        (false, _) => Svc::NotInstalled,
        (true, true) => Svc::Running,
        _ if matches!(state, "starting" | "stopping") => Svc::Starting,
        (true, false) => Svc::Stopped,
    }
}

/// The unattended-access toggle shows the REAL state (fix 2026-11-28): on =
/// installed AND running AND allowed by the service's own config; `allowed`
/// None = that config cannot be read here (installed + running decides).
pub fn ua_toggle_on(svc: Svc, allowed: Option<bool>) -> bool {
    svc == Svc::Running && allowed.unwrap_or(true)
}

/// `[unattended] allow` of the service's config (None = not readable from
/// this account, e.g. a protected %ProgramData% file). Never creates it.
pub(crate) fn service_allows() -> Option<bool> {
    let text = std::fs::read_to_string(crate::service_win::service_config()).ok()?;
    archdesk_config::config::ClientConfig::from_toml(&text)
        .ok()
        .map(|c| c.unattended.allow)
}

/// Service state is polled this often, only while the window is visible.
pub(crate) const SVC_POLL_MS: u32 = 3000;

/// Everything the window shows (pure data: snapshots build it directly).
pub struct MainModel {
    pub my_id: Option<String>,
    pub password: String,
    pub show_pw: bool,
    pub net: NetState,
    /// Message line under the form (text, is error).
    pub event: Option<(String, bool)>,
    pub remote: String,
    pub remote_pw: String,
    /// The running attempt was started with a password (else key-only).
    pub tried_pw: bool,
    /// Online contact IDs (presence replies).
    pub online: Vec<u32>,
    pub id_error: Option<String>,
    pub pw_error: Option<String>,
    pub view_only: bool,
    pub quality: usize,
    pub tab: Tab,
    pub book: Vec<Contact>,
    pub recent: Vec<Contact>,
    pub selected: Option<String>,
    pub renaming: Option<String>,
    pub rename_text: String,
    pub svc: Svc,
    pub ua_allow: bool,
    pub flow: conn::Flow,
    /// Next automatic server login (None while offline = retries stopped).
    pub net_retry: Option<Instant>,
    pub scroll: i32,
    pub now_ms: u64,
    // animation clocks
    pub opened: Instant,
    pub copied_at: Option<Instant>,
    pub rot_at: Option<Instant>,
    pub shake: Option<(Id, Instant)>,
    pub banner_at: Option<Instant>,
    pub tab_at: Option<(Instant, Tab)>,
    pub pulse_from: Instant,
    /// Right column content height of the last build (scroll range).
    content_h: i32,
    view_h: i32,
    edit_focus: Option<Id>,
    /// Calls tab.
    pub call: crate::call::Snapshot,
    pub call_code: String,
    pub call_code_err: bool,
    pub call_history: Vec<crate::call_history::Entry>,
    pub section: Section,
    /// Snapshot demos: fixed (missed, ringing) header badge.
    pub badge_demo: Option<(u32, bool)>,
    /// In-app update (copy of `updates::state()`).
    pub upd: crate::updates::State,
    /// Remote sessions running in this process: (peer id, host role).
    pub sessions: Vec<(u32, bool)>,
    /// "Update" was clicked: install as soon as the download is verified.
    pub upd_go: bool,
}

impl MainModel {
    pub fn new(password: String) -> MainModel {
        let now = Instant::now();
        MainModel {
            my_id: None,
            password,
            show_pw: false,
            net: NetState::NoServer,
            event: None,
            remote: String::new(),
            remote_pw: String::new(),
            tried_pw: false,
            online: Vec::new(),
            id_error: None,
            pw_error: None,
            view_only: false,
            quality: 0,
            tab: Tab::Book,
            book: Vec::new(),
            recent: Vec::new(),
            selected: None,
            renaming: None,
            rename_text: String::new(),
            svc: Svc::NotInstalled,
            ua_allow: false,
            flow: conn::Flow::default(),
            net_retry: None,
            scroll: 0,
            now_ms: now_ms(),
            opened: now,
            copied_at: None,
            rot_at: None,
            shake: None,
            banner_at: None,
            tab_at: None,
            pulse_from: now,
            content_h: 0,
            view_h: 0,
            edit_focus: None,
            call: crate::call::Snapshot::default(),
            call_code: String::new(),
            call_code_err: false,
            call_history: Vec::new(),
            section: Section::Remote,
            badge_demo: None,
            upd: crate::updates::State::default(),
            sessions: Vec::new(),
            upd_go: false,
        }
    }

    /// A remote session (either role) or a call runs: no update restart.
    pub fn update_busy(&self) -> bool {
        self.call.active || !self.sessions.is_empty()
    }

    /// Finishes every entry animation (snapshots, reduced motion).
    pub fn settle(&mut self) {
        let past = Instant::now() - Duration::from_secs(10);
        self.opened = past;
        self.banner_at = None;
        self.tab_at = None;
        self.rot_at = None;
        self.shake = None;
    }

    /// (text, warning, retries stopped) of the top banner.
    fn banner(&self, now: Instant) -> Option<(String, bool, bool)> {
        match &self.net {
            NetState::Offline(e) if e == tr(S::ServiceOwnsId) => Some((e.clone(), false, false)),
            NetState::Offline(e) => {
                let head = match conn::classify(e) {
                    conn::ConnErr::Other(s) => s,
                    k => format!("{}.", k.texts(None).0),
                };
                Some(match self.net_retry {
                    // A long pause offers "Retry" as well.
                    Some(t) => (
                        trf(S::BannerRetrying, &[&head, &secs_until(now, t).to_string()]),
                        true,
                        secs_until(now, t) > 60,
                    ),
                    None => (trf(S::BannerGaveUp, &[&head]), true, true),
                })
            }
            NetState::NoServer => Some((tr(S::StatusNoServer).into(), true, false)),
            _ => None,
        }
    }

    fn list(&self) -> &[Contact] {
        match self.tab {
            Tab::Book => &self.book,
            Tab::Recent => &self.recent,
        }
    }

    /// Section captions of the address book: (index of the first card, text).
    /// Favorites come first (the book is sorted that way).
    pub fn captions(&self) -> Vec<(usize, S)> {
        if self.tab != Tab::Book || !self.book.iter().any(|c| c.favorite) {
            return Vec::new();
        }
        let mut v = vec![(0, S::Favorites)];
        if let Some(i) = self.book.iter().position(|c| !c.favorite) {
            v.push((i, S::AllPcs));
        }
        v
    }

    /// Favorites in display order (Ctrl+1..9).
    pub fn favorites(&self) -> Vec<usize> {
        (0..self.book.len())
            .filter(|i| self.book[*i].favorite)
            .collect()
    }
}

/// Whole seconds until `t` (at least 1 while in the future).
fn secs_until(now: Instant, t: Instant) -> u64 {
    let d = t.saturating_duration_since(now);
    d.as_secs() + u64::from(d.subsec_millis() > 0)
}

/// Progress of a clock started at `t` over `ms` (1.0 when absent or done).
fn prog(now: Instant, t: Option<Instant>, ms: u32, motion: bool) -> f32 {
    match t {
        Some(t) if motion && ms > 0 => {
            (now.saturating_duration_since(t).as_secs_f32() * 1000.0 / ms as f32).min(1.0)
        }
        _ => 1.0,
    }
}

fn running(now: Instant, t: Option<Instant>, ms: u32) -> bool {
    t.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(u64::from(ms)))
}

// ---------------------------------------------------------------- view

/// Side effects of the real window (absent in snapshots).
pub struct Runtime {
    pub paths: Paths,
    pub cfg: ClientConfig,
    pub book: AddressBook,
    pub worker: Worker,
    pub notes: Arc<Mutex<VecDeque<Note>>>,
    pub host_pw: Arc<Mutex<String>>,
    pub my_id: Option<DeviceId>,
}

impl Runtime {
    /// Changes a setting in the file as it is now (others write it too: a
    /// device allowed in a session, the call window) and in this copy.
    fn edit_cfg(
        &mut self,
        f: impl Fn(&mut ClientConfig),
    ) -> Result<(), archdesk_config::config::ConfigError> {
        f(&mut self.cfg);
        self.cfg = ClientConfig::edit(&self.paths.config, f)?;
        Ok(())
    }
}

pub struct MainWin {
    pub m: MainModel,
    pub rt: Option<Runtime>,
    /// Quit chosen in the tray menu: close for real.
    pub quitting: bool,
}

/// Before a call: microphone consent (once per device) and the call
/// preferences (name, devices) from the saved config. False = do not start.
pub(crate) fn prepare_call(owner: windows_sys::Win32::Foundation::HWND) -> bool {
    let cfg = archdesk_config::config::ClientConfig::load_or_create(&super::config_path())
        .unwrap_or_default();
    let mic = &cfg.audio.mic_device;
    let name = archdesk_media_win::win::audio::devices(true)
        .into_iter()
        .find(|(i, _)| i == mic)
        .map_or_else(|| tr(S::DefaultDevice).to_owned(), |(_, n)| n);
    if !crate::call_consent::ask(owner, "mic", mic, &trf(S::CallMicAsk, &[&name])) {
        return false;
    }
    let me = std::env::var("COMPUTERNAME").unwrap_or_default();
    crate::call::set_prefs(
        &me,
        &cfg.audio.mic_device,
        &cfg.audio.playback_device,
        &cfg.audio.camera_device,
    );
    true
}

/// Ctrl and Shift are both held.
fn ctrl_shift() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
    // SAFETY: trivial queries.
    unsafe { GetKeyState(0x11) < 0 && GetKeyState(0x10) < 0 }
}

/// Calls > "Call contacts": usable with contacts and a server connection
/// (also during a call: then it invites into it); else the reason.
pub fn call_contacts_state(has_contacts: bool, online: bool) -> Result<(), S> {
    match (has_contacts, online) {
        (false, _) => Err(S::TipCallContactsNone),
        (_, false) => Err(S::TipCallContactsOffline),
        _ => Ok(()),
    }
}

/// Height of the top navigation bar.
pub fn header_h(ui: &Ui) -> i32 {
    ui.px(size::PILL)
}

impl MainWin {
    /// Top navigation: sections Remote desktop / Calls (badge for missed or
    /// ringing invitations), the running call (time, mic; click = back to
    /// it) and "Start a call".
    fn header(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let hh = header_h(ui);
        let bar = Rect::new(0, 0, ui.w, hh);
        ui.fill(bar, p.window, 0);
        ui.hline(0, hh - ui.s.hair(), ui.w, p.divider);
        let pad = ui.px(gap::WINDOW);
        let mut row = Row::new(bar.pad(pad, 0, pad, 0), ui.px(gap::INLINE));
        let bh = ui.px(size::DEFAULT);
        for (id, icon, label, on) in [
            (
                NAV_REMOTE,
                Icon::Monitor,
                tr(S::NavRemote),
                self.m.section == Section::Remote,
            ),
            (
                NAV_CALLS,
                Icon::Mic,
                tr(S::NavCalls),
                self.m.section == Section::Calls,
            ),
        ] {
            let w = ui.button_w(label, Some(icon), ts::SMALL_STRONG);
            let r = row.left_item(w, bh);
            ui.button(
                id,
                r,
                label,
                if on { Btn::Primary } else { Btn::Ghost },
                Some(icon),
                ts::SMALL_STRONG,
                true,
            );
            if id == NAV_CALLS {
                let (n, live) = self
                    .m
                    .badge_demo
                    .unwrap_or_else(|| (super::incoming::missed(), super::incoming::ringing()));
                if n > 0 || live {
                    let d = ui.px(size::BADGE_H);
                    let text = if live {
                        "\u{2022}".to_owned()
                    } else {
                        n.min(99).to_string()
                    };
                    let bw = ui
                        .grid_up(ui.text_w(&text, ts::CAPTION_STRONG) + ui.px(gap::INLINE))
                        .max(d);
                    let br = Rect::new(r.right() - bw / 2, r.y - ui.px(gap::TIGHT), bw, d);
                    ui.fill(br, p.danger, ui.px(radius::FULL));
                    ui.text_mid(
                        br,
                        &text,
                        ts::CAPTION_STRONG,
                        super::theme::Color::WHITE,
                        Align::Center,
                    );
                }
            }
        }
        let sl = tr(S::CallStart);
        let sw = ui.button_w(sl, Some(Icon::Mic), ts::SMALL_STRONG);
        let sr = row.right_item(sw, bh);
        ui.button(
            NAV_START,
            sr,
            sl,
            Btn::Secondary,
            Some(Icon::Mic),
            ts::SMALL_STRONG,
            !self.m.call.active,
        );
        if self.m.call.active {
            let dur = self
                .m
                .call
                .since
                .map(|s| {
                    let x = ui.now.saturating_duration_since(s).as_secs();
                    format!("{:02}:{:02}", x / 60, x % 60)
                })
                .unwrap_or_default();
            let text = format!("{} \u{00b7} {dur}", tr(S::NavInCall));
            let iw = ui.grid_up(ui.text_w(&text, ts::SMALL_STRONG))
                + ui.px(icon::S)
                + 3 * ui.px(gap::INLINE);
            let ir = row.right_item(iw, bh);
            let rad = ui.px(radius::FULL);
            ui.fill(
                ir,
                if ui.hovered(NAV_INCALL) {
                    p.success.mix(p.surface, 0.2)
                } else {
                    p.success.alpha(0.18)
                },
                rad,
            );
            let mut r2 = Row::new(
                ir.pad(ui.px(gap::INLINE), 0, ui.px(gap::INLINE), 0),
                ui.px(gap::TIGHT),
            );
            let isz = ui.px(icon::S);
            ui.icon(
                r2.left_item(isz, isz),
                if self.m.call.muted {
                    Icon::MicOff
                } else {
                    Icon::Mic
                },
                if self.m.call.muted {
                    p.danger
                } else {
                    p.success
                },
            );
            ui.text_mid(r2.rest, &text, ts::SMALL_STRONG, p.text, Align::Left);
            ui.hit_tip(
                NAV_INCALL,
                ir,
                HitKind::Button,
                true,
                Some(tr(S::TipNavInCall)),
            );
        }
        ui.tip(NAV_REMOTE, tr(S::TipNavRemote));
        ui.tip(NAV_CALLS, tr(S::TipNavCalls));
        ui.tip(NAV_START, tr(S::TipNavStart));
    }

    /// The Calls section: title + the calls page (start, join, running call,
    /// devices, history) in the right pane.
    fn calls_page(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let x0 = ui.px(size::LEFT_COL);
        let hh = header_h(ui);
        let view = Rect::new(x0, hh, ui.w - x0, ui.h - hh);
        ui.fill(view, p.canvas, 0);
        let pad = ui.px(gap::WINDOW);
        let inner = view.inset(pad);
        let tr_ = inner.with_h(ui.line(ts::TITLE));
        ui.text(tr_, tr(S::NavCalls), ts::TITLE, p.text, Align::Left);
        let bl = tr(S::CallContacts);
        let bw = ui.button_w(bl, Some(Icon::Plus), ts::SMALL_STRONG);
        let bh = ui.px(size::DEFAULT);
        let br = Rect::new(inner.right() - bw, tr_.y + (tr_.h - bh) / 2, bw, bh);
        ui.button(
            NAV_BOOK,
            br,
            bl,
            Btn::Secondary,
            Some(Icon::Plus),
            ts::SMALL_STRONG,
            call_contacts_state(!self.m.book.is_empty(), self.m.net == NetState::Online).is_ok(),
        );
        ui.tip(
            NAV_BOOK,
            tr(
                call_contacts_state(!self.m.book.is_empty(), self.m.net == NetState::Online)
                    .err()
                    .unwrap_or(if self.m.call.active {
                        S::TipCallContactsAdd
                    } else {
                        S::TipCallContacts
                    }),
            ),
        );
        // Where invitations can arrive (service notifier vs. a running window).
        let hint = if self.m.svc == Svc::Running {
            tr(S::CallNotifierDesc)
        } else {
            tr(S::CallsOnlyRunning)
        };
        let hr = Rect::new(
            inner.x,
            tr_.bottom() + ui.px(gap::TIGHT),
            inner.w,
            ui.line(ts::CAPTION),
        );
        ui.text(hr, hint, ts::CAPTION, p.text4, Align::Left);
        let top = hr.bottom() + ui.px(gap::FIELD);
        let h = super::calls_tab::height(ui, &self.m);
        let r = Rect::new(inner.x, top, inner.w, h.min(inner.bottom() - top));
        let ef = self.m.edit_focus;
        ui.clip(view);
        super::calls_tab::draw(ui, r, &self.m, ef);
        ui.unclip();
    }

    fn set_section(&mut self, h: &mut Host, s: Section) {
        if self.m.section != s {
            self.m.section = s;
            if s == Section::Calls {
                self.m.call_history = crate::call_history::load();
                super::incoming::clear_missed();
            }
            h.invalidate();
        }
    }

    /// Starts a call (None) or joins one by code; opens the call window.
    fn call_start(&mut self, h: &mut Host, code: Option<String>) {
        if !prepare_call(h.hwnd) {
            return;
        }
        crate::call::listen(0, h.hwnd as isize);
        crate::call::command(match code {
            None => crate::call::Cmd::Create,
            Some(c) => crate::call::Cmd::Join(c),
        });
        self.open_call_window(h);
    }

    /// Address-book contacts for the call window's Invite menu.
    fn call_contacts(&self) -> Vec<(String, u32, bool)> {
        self.m
            .book
            .iter()
            .filter_map(|c| {
                let id: u32 =
                    c.id.chars()
                        .filter(char::is_ascii_digit)
                        .collect::<String>()
                        .parse()
                        .ok()?;
                Some((
                    if c.name.is_empty() {
                        format_id(&c.id)
                    } else {
                        c.name.clone()
                    },
                    id,
                    c.online,
                ))
            })
            .collect()
    }

    /// Calls > "Call contacts...": the address book as a multi-select
    /// flyout; a new call is created and the picked contacts are invited.
    fn call_with_contacts(&mut self, h: &mut Host) {
        let Some(picked) = super::invite_picker::pick(h.hwnd, self.call_contacts()) else {
            return;
        };
        let list: Vec<(archdesk_proto::DeviceId, String)> = picked
            .into_iter()
            .filter_map(|(n, id, _)| archdesk_proto::DeviceId::from_u32(id).ok().map(|d| (d, n)))
            .collect();
        if list.is_empty() {
            return;
        }
        // In a call: invite them into it; else one step: call + invite.
        if self.m.call.active {
            crate::call::command(crate::call::Cmd::InviteMany(list));
            self.open_call_window(h);
            return;
        }
        if !prepare_call(h.hwnd) {
            return;
        }
        crate::call::listen(0, h.hwnd as isize);
        crate::call::command(crate::call::Cmd::CreateInvite(list));
        self.open_call_window(h);
    }

    fn open_call_window(&mut self, h: &mut Host) {
        super::call_win::open(h.hwnd, self.call_contacts());
    }

    /// Invitation from a contact: accept / decline (themed dialog, own thread).
    fn on_invite(&mut self, h: &mut Host, i: archdesk_proto::signaling::CallInvited) {
        let who = self
            .m
            .book
            .iter()
            .find(|c| {
                c.id.chars()
                    .filter(char::is_ascii_digit)
                    .collect::<String>()
                    == i.from_id.to_string()
            })
            .map(|c| c.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                if i.from_name.is_empty() {
                    format_id(&i.from_id.to_string())
                } else {
                    i.from_name.clone()
                }
            });
        crate::call::listen(0, h.hwnd as isize);
        super::incoming::show(h.hwnd, i, who);
        h.invalidate();
    }

    /// `[ui] tray` as saved (Settings writes the file).
    fn tray_mode(&self) -> bool {
        self.rt.as_ref().is_some_and(|rt| {
            archdesk_config::config::ClientConfig::load_or_create(&rt.paths.config)
                .is_ok_and(|c| c.ui.tray)
        })
    }

    /// Favorite names for the tray menu (display order).
    fn favorite_names(&self) -> Vec<String> {
        self.m
            .favorites()
            .iter()
            .map(|&i| {
                let c = &self.m.book[i];
                if c.name.is_empty() {
                    c.id.clone()
                } else {
                    c.name.clone()
                }
            })
            .collect()
    }

    fn block<F: FnOnce(&mut Ui, &mut MainModel)>(&mut self, ui: &mut Ui, i: u32, f: F) {
        // Launch cascade: fade + rise per block.
        let t0 = self.m.opened + Duration::from_millis(u64::from(i * dur::CASCADE_STEP));
        let p = ease::out(prog(ui.now, Some(t0), dur::SLOW, ui.motion));
        let anim = p < 1.0;
        if anim {
            let dy = ui.s.fx(RISE_DY as f32) * (1.0 - p);
            ui.alpha(p);
            ui.xform(0.0, dy, 1.0, ui.bounds());
            ui.scene.hide_edits = true;
        }
        f(ui, &mut self.m);
        if anim {
            ui.unxform();
            ui.unalpha();
        }
    }

    fn left(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let s = ui.s;
        let col_w = ui.px(size::LEFT_COL);
        let hh = header_h(ui);
        let col = Rect::new(0, hh, col_w, ui.h - hh);
        ui.fill(col, p.window, 0);
        ui.vline(col.right() - s.hair(), hh, ui.h - hh, p.divider);
        let inner = col.inset(ui.px(gap::WINDOW));
        let mut c = Col::new(inner, 0);

        // My ID
        let ov = ui.line(ts::OVERLINE);
        let card_h = ui.px(size::ROW);
        let r_ov = c.next_gap(ov, ui.px(gap::LABEL));
        let r_card = c.next_gap(card_h, ui.px(gap::LABEL));
        let r_hint = c.next_gap(ui.line(ts::CAPTION), ui.px(gap::BLOCK));
        self.block(ui, 0, |ui, m| {
            ui.text(r_ov, tr(S::YourId), ts::OVERLINE, p.accent, Align::Left);
            let hov = ui.hovered(COPY);
            ui.fill(r_card, p.surface, ui.px(radius::MD));
            ui.stroke(
                r_card,
                if hov { p.accent_soft_border } else { p.border },
                ui.px(radius::MD),
            );
            let pad = ui.px(gap::CONTROL_X);
            let ib = ui.px(size::COMPACT);
            let mut row = Row::new(
                r_card.pad(pad + ui.px(sp4()), 0, pad, 0),
                ui.px(gap::INLINE),
            );
            let ir = row.right_item(ib, ib);
            let id = m.my_id.clone().unwrap_or_else(|| tr(S::NoId).into());
            ui.text_mid(row.rest, &id, ts::DISPLAY, p.text, Align::Left);
            let copied = running(ui.now, m.copied_at, dur::COPIED);
            let isz = ui.px(icon::S);
            if copied {
                let pop = ease::out(prog(ui.now, m.copied_at, dur::BASE, ui.motion));
                ui.xform(0.0, 0.0, 0.6 + 0.4 * pop, ir);
                ui.icon(ir.center(isz, isz), Icon::Check, p.success);
                ui.unxform();
            } else {
                if hov {
                    ui.fill(ir, p.control, ui.px(radius::MD));
                }
                ui.icon(
                    ir.center(isz, isz),
                    Icon::Copy,
                    if hov { p.text2 } else { p.text5 },
                );
            }
            ui.hit_tip(
                COPY,
                r_card,
                HitKind::Button,
                m.my_id.is_some(),
                Some(tr(S::Copy)),
            );
            if ui.focused(COPY) {
                ui.stroke(
                    r_card.inset(-ui.px(2)),
                    p.accent,
                    ui.px(radius::MD) + ui.px(2),
                );
            }
            let (hint, hc) = if copied {
                (format!("\u{2713} {}", tr(S::CopiedShort)), p.success)
            } else {
                (tr(S::CopyHint).to_owned(), p.text5)
            };
            ui.text(r_hint, &hint, ts::CAPTION, hc, Align::Center);
        });

        // One-time password
        let r_ov = c.next_gap(ov, ui.px(gap::LABEL));
        let r_card = c.next_gap(card_h, ui.px(gap::BLOCK));
        self.block(ui, 1, |ui, m| {
            ui.text(
                r_ov,
                tr(S::TempPassword),
                ts::OVERLINE,
                p.text4,
                Align::Left,
            );
            ui.fill(r_card, p.surface, ui.px(radius::MD));
            ui.stroke(r_card, p.border, ui.px(radius::MD));
            let pad = ui.px(gap::CONTROL_X);
            let ib = ui.px(size::COMPACT);
            let mut row = Row::new(r_card.pad(pad + ui.px(sp4()), 0, pad, 0), ui.px(gap::TIGHT));
            let r_new = row.right_item(ib, ib);
            let r_eye = row.right_item(ib, ib);
            let shown = if m.show_pw {
                m.password.clone()
            } else {
                "\u{2022}".repeat(m.password.chars().count())
            };
            ui.text_mid(row.rest, &shown, ts::MONO_MD, p.text2, Align::Left);
            let tip = tr(if m.show_pw {
                S::HidePassword
            } else {
                S::ShowPassword
            });
            ui.icon_button(PW_EYE, r_eye, Icon::Eye, Btn::Ghost, true, Some(tip), 0.0);
            let rot = if running(ui.now, m.rot_at, dur::ROTATE) && ui.motion {
                180.0 * ease::out(prog(ui.now, m.rot_at, dur::ROTATE, true))
            } else {
                0.0
            };
            ui.icon_button(
                PW_NEW,
                r_new,
                Icon::Refresh,
                Btn::Ghost,
                true,
                Some(tr(S::NewPassword)),
                rot,
            );
        });

        // Server status pill
        let r_pill = c.next_gap(ui.px(size::DEFAULT), ui.px(gap::BLOCK));
        self.block(ui, 2, |ui, m| {
            ui.fill(r_pill, p.sunken, ui.px(radius::MD));
            ui.stroke(r_pill, p.divider, ui.px(radius::MD));
            let service = matches!(&m.net, NetState::Offline(e) if e == tr(S::ServiceOwnsId));
            let (dotc, text) = match &m.net {
                NetState::Online => (p.success, tr(S::StatusOnline)),
                NetState::Connecting => (p.warning, tr(S::StatusConnectingShort)),
                NetState::NoServer => (p.text5, tr(S::StatusNoServerShort)),
                NetState::Offline(_) if service => (p.accent, tr(S::StatusService)),
                NetState::Offline(_) => (p.danger, tr(S::StatusOfflineShort)),
            };
            let pad = ui.px(gap::CONTROL_X);
            let d = ui.px(size::DOT);
            let mut row = Row::new(r_pill.pad(pad, 0, pad, 0), ui.px(gap::INLINE));
            let dr = row.left_item(d, d);
            let (cx, cy) = (dr.x + d / 2, dr.y + d / 2);
            if m.net == NetState::Connecting && ui.motion {
                let t =
                    ui.now.saturating_duration_since(m.pulse_from).as_millis() as u32 % dur::PULSE;
                let k = t as f32 / dur::PULSE as f32;
                ui.dot(
                    cx,
                    cy,
                    d + (d as f32 * 1.5 * k) as i32,
                    dotc.alpha(0.35 * (1.0 - k)),
                );
            } else {
                ui.dot(cx, cy, d + ui.px(sp4()), dotc.alpha(0.2));
            }
            ui.dot(cx, cy, d, dotc);
            ui.hit(STATUS, r_pill, HitKind::Area, true);
            let retry;
            let text = match (&m.net, m.net_retry) {
                (NetState::Offline(_), Some(t)) if !service => {
                    retry = trf(S::StatusRetrying, &[&secs_until(ui.now, t).to_string()]);
                    retry.as_str()
                }
                (NetState::Offline(_), None) if !service => tr(S::StatusGaveUp),
                _ => text,
            };
            ui.text_mid_clip(row.rest, text, ts::SMALL, p.text4, Align::Left);
        });

        // Unattended access
        let r_ua = c.next_gap(ui.px(size::DEFAULT), 0);
        self.block(ui, 3, |ui, m| {
            let mut row = Row::new(r_ua, ui.px(gap::CONTROL_X));
            let tg = row.left_item(ui.px(size::TOGGLE_W), ui.px(size::TOGGLE_H));
            let on = ua_toggle_on(m.svc, Some(m.ua_allow));
            ui.toggle(UA_TOGGLE, tg, if on { 1.0 } else { 0.0 }, true);
            let mut tc = Col::new(row.rest, ui.px(gap::TIGHT));
            let r1 = tc.next(ui.line(ts::SMALL_STRONG));
            let r2 = tc.next(ui.line(ts::CAPTION));
            ui.text(
                r1,
                tr(S::Unattended),
                ts::SMALL_STRONG,
                p.text2,
                Align::Left,
            );
            let st = tr(match m.svc {
                Svc::NotInstalled => S::SvcNotInstalled,
                Svc::Running => S::SvcRunning,
                Svc::Stopped => S::SvcStopped,
                Svc::Starting => S::SvcStatusStarting,
            });
            let lead = format!("{st} \u{00b7} ");
            let lw = ui.text_w(&lead, ts::CAPTION).min(r2.w);
            ui.text(r2.with_w(lw), &lead, ts::CAPTION, p.text5, Align::Left);
            let link = tr(S::Configure);
            let kw = ui.text_w(link, ts::CAPTION).min((r2.w - lw).max(0));
            let lr = Rect::new(r2.x + lw, r2.y, kw, r2.h);
            let lc = if ui.hovered(UA_LINK) {
                p.accent.mix(Color::WHITE, 0.15)
            } else {
                p.accent
            };
            ui.text(lr, link, ts::CAPTION, lc, Align::Left);
            ui.hit(UA_LINK, lr, HitKind::Link, true);
        });

        // Bottom bar
        let ib = ui.px(size::COMPACT);
        let r_bar = c.bottom(ib);
        ui.hline(inner.x, r_bar.y - ui.px(gap::FIELD), inner.w, p.divider);
        let mut row = Row::new(r_bar, ui.px(gap::INLINE));
        let gear = row.left_item(ib, ib);
        ui.icon_button(
            SETTINGS,
            gear,
            Icon::Gear,
            Btn::Ghost,
            true,
            Some(tr(S::SettingsTip)),
            0.0,
        );
        let moon = row.left_item(ib, ib);
        ui.icon_button(
            THEME_TOGGLE,
            moon,
            Icon::Moon,
            Btn::Ghost,
            true,
            Some(tr(S::ThemeToggle)),
            0.0,
        );
        let lang = tr(S::LangCode);
        let lw = ui.text_w(lang, ts::CAPTION);
        let lr = row.right(lw);
        ui.text_mid(lr, lang, ts::CAPTION, p.text5, Align::Right);
        ui.text_mid(
            row.rest,
            &format!("v{}", env!("CARGO_PKG_VERSION")),
            ts::CAPTION,
            p.disabled,
            Align::Left,
        );
    }

    fn right(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let x0 = ui.px(size::LEFT_COL);
        let hh = header_h(ui);
        let view = Rect::new(x0, hh, ui.w - x0, ui.h - hh);
        ui.fill(view, p.canvas, 0);
        self.m.view_h = view.h;
        let max_scroll = (self.m.content_h - view.h).max(0);
        self.m.scroll = self.m.scroll.clamp(0, max_scroll);
        ui.clip(view);
        let pad = ui.px(gap::WINDOW);
        let top = view.y + pad - self.m.scroll;
        let inner = Rect::new(view.x + pad, top, view.w - 2 * pad, i32::MAX / 4);
        let mut c = Col::new(inner, 0);

        // Banner (offline / service / no server), slides down.
        if let Some((text, warn, stopped)) = self.m.banner(ui.now) {
            let t = ease::out(prog(ui.now, self.m.banner_at, dur::BASE, ui.motion));
            let bh = ui.px(size::LARGE);
            let full = bh + ui.px(gap::FIELD);
            let shown = (full as f32 * t).round() as i32;
            let r = Rect::new(inner.x, c.y() - full + shown, inner.w, bh);
            c.skip(shown);
            ui.alpha(t);
            let (bg, fg, ic) = if warn {
                (p.warning_soft, p.warning, Icon::Alert)
            } else {
                (p.accent_soft, p.accent, Icon::Server)
            };
            ui.fill(r, bg, ui.px(radius::MD));
            let mut row = Row::new(
                r.pad(ui.px(gap::CONTROL_X), 0, ui.px(gap::CONTROL_X), 0),
                ui.px(gap::INLINE),
            );
            let isz = ui.px(icon::S);
            let ir = row.left_item(isz, isz);
            ui.icon(ir, ic, fg);
            if stopped {
                let l = tr(S::RetryBtn);
                let bw = ui.button_w(l, None, ts::SMALL_STRONG);
                let br = row.right_item(bw, ui.px(size::SMALL));
                ui.button(
                    RECONNECT,
                    br,
                    l,
                    Btn::Secondary,
                    None,
                    ts::SMALL_STRONG,
                    true,
                );
            }
            ui.text_mid_clip(row.rest, &text, ts::SMALL, fg, Align::Left);
            ui.unalpha();
        }
        let busy = self.busy();
        if let Some(bn) = super::update_banner::banner(&self.m.upd, busy) {
            super::update_banner::draw(ui, &mut c, inner.x, inner.w, &bn);
        }

        let lab = ui.line(ts::SMALL);
        let r_ov = c.next_gap(ui.line(ts::OVERLINE), ui.px(gap::FIELD));
        let r_l1 = c.next_gap(lab, ui.px(gap::LABEL));
        let r_f1 = c.next_gap(ui.px(size::LARGE), ui.px(gap::FIELD));
        let r_l2 = c.next_gap(lab, ui.px(gap::LABEL));
        let r_f2 = c.next_gap(ui.px(size::LARGE), ui.px(gap::BLOCK));
        let r_btn = c.next_gap(ui.px(size::LARGE), ui.px(gap::FIELD));
        let r_opt = c.next_gap(ui.px(size::COMPACT), ui.px(gap::INLINE));
        let failed = match &self.m.flow.phase {
            conn::Phase::Failed { err, .. } if *err != conn::ConnErr::Cancelled => {
                Some(err.clone())
            }
            _ => None,
        };
        let ev_h = if failed.is_some() {
            ui.px(size::ROW)
        } else {
            ui.line(ts::CAPTION)
        };
        let r_ev = c.next_gap(ev_h, ui.px(gap::BLOCK));
        let shake = |id: Id, m: &MainModel, ui: &Ui| -> i32 {
            match m.shake {
                Some((sid, t)) if sid == id && ui.motion => {
                    let k = prog(ui.now, Some(t), dur::SHAKE, true);
                    (ui.s.fx(SHAKE_DX as f32) * ease::shake(k)).round() as i32
                }
                _ => 0,
            }
        };
        let ef = self.m.edit_focus;
        self.block(ui, 1, |ui, m| {
            ui.text(r_ov, tr(S::Connect), ts::OVERLINE, p.text4, Align::Left);
            label_row(ui, r_l1, tr(S::RemoteId), m.id_error.as_deref());
            let dx = shake(F_REMOTE, m, ui);
            ui.field(
                F_REMOTE,
                r_f1.offset(dx, 0),
                &m.remote,
                "000 000 000",
                ts::MONO_LG,
                false,
                m.id_error.is_some(),
                false,
                true,
                ef == Some(F_REMOTE),
                0,
            );
            label_row(ui, r_l2, tr(S::Password), m.pw_error.as_deref());
            let dx = shake(F_PW, m, ui);
            ui.field(
                F_PW,
                r_f2.offset(dx, 0),
                &m.remote_pw,
                tr(S::PasswordPlaceholder),
                ts::BODY,
                true,
                m.pw_error.is_some(),
                false,
                true,
                ef == Some(F_PW),
                0,
            );
        });
        self.block(ui, 2, |ui, m| {
            let wait = m.flow.wait_secs(ui.now);
            if m.flow.connecting() {
                // Pulsing while the connection is being set up; click = cancel.
                let t =
                    ui.now.saturating_duration_since(m.pulse_from).as_millis() as u32 % dur::PULSE;
                let k = (t as f32 / dur::PULSE as f32 * std::f32::consts::TAU).sin() * 0.5 + 0.5;
                ui.alpha(if ui.motion { 0.7 + 0.3 * k } else { 0.85 });
                ui.button(
                    CONNECT,
                    r_btn,
                    tr(S::CancelConnecting),
                    Btn::Secondary,
                    None,
                    ts::BUTTON_LG,
                    true,
                );
                ui.unalpha();
            } else if let Some(n) = wait {
                ui.button(
                    CONNECT,
                    r_btn,
                    &trf(S::TryAgainIn, &[&n.to_string()]),
                    Btn::Primary,
                    None,
                    ts::BUTTON_LG,
                    false,
                );
            } else {
                ui.button(
                    CONNECT,
                    r_btn,
                    tr(S::Connect),
                    Btn::Primary,
                    Some(Icon::Arrow),
                    ts::BUTTON_LG,
                    true,
                );
            }
            // Options: view only + quality.
            let mut row = Row::new(r_opt, ui.px(gap::INLINE));
            let vo = tr(S::ViewOnly);
            let vw = ui.checkbox_w(vo);
            let vr = row.left(vw);
            ui.checkbox(VIEW_ONLY, vr, vo, m.view_only, true);
            let opts: Vec<&str> = QUALITIES.iter().map(|q| tr(*q)).collect();
            let sw = select_w(ui, &opts);
            let sr = row.right(sw);
            ui.select(
                QUALITY,
                sr,
                opts[m.quality.min(opts.len() - 1)],
                true,
                false,
            );
            let ql = tr(S::QualityLabel);
            let qw = ui.text_w(ql, ts::SMALL);
            let qr = row.right(qw);
            ui.text_mid(qr, ql, ts::SMALL, p.text4, Align::Right);
            if let Some(err) = &failed {
                error_card(ui, r_ev, err, wait);
            } else if let Some((t, err)) = &m.event {
                ui.text_clip(
                    r_ev,
                    t,
                    ts::CAPTION,
                    if *err { p.danger } else { p.text4 },
                    Align::Left,
                );
            }
        });

        // Tabs
        let tab_h = ui.px(size::COMPACT);
        let r_tabs = c.next_gap(tab_h, ui.px(gap::FIELD));
        let list_top = c.y();
        let n = self.m.list().len();
        let card_h = ui.px(size::ROW);
        let g = ui.px(gap::INLINE);
        // Address book: "Favorites" pinned at the top, then "All PCs".
        let captions = self.m.captions();
        let cap_h = ui.line(ts::OVERLINE) + ui.px(gap::TIGHT);
        let list_h = if n == 0 {
            ui.px(size::ROW) * 3
        } else {
            n as i32 * card_h + (n as i32 - 1) * g + captions.len() as i32 * (cap_h + g)
        };
        self.block(ui, 3, |ui, m| {
            ui.hline(r_tabs.x, r_tabs.bottom() - ui.s.hair(), r_tabs.w, p.divider);
            let mut row = Row::new(r_tabs, ui.px(gap::BLOCK));
            let mut xs = [(0, 0); 2];
            for (i, (id, label, tab)) in [
                (TAB_BOOK, tr(S::AddressBook), Tab::Book),
                (TAB_RECENT, tr(S::ShowRecent), Tab::Recent),
            ]
            .into_iter()
            .enumerate()
            {
                let active = m.tab == tab;
                let st = if active { ts::BODY_STRONG } else { ts::BODY };
                let w = ui.grid_up(ui.text_w(label, ts::BODY_STRONG));
                let r = row.left(w);
                let c = if active {
                    p.text
                } else if ui.hovered(id) {
                    p.text2
                } else {
                    p.text5
                };
                ui.text_mid(
                    r.pad(0, 0, 0, ui.px(size::TAB_UNDERLINE)),
                    label,
                    st,
                    c,
                    Align::Left,
                );
                ui.hit(id, r, HitKind::Button, true);
                if ui.focused(id) {
                    ui.stroke(r.inset(-ui.px(2)), p.accent, ui.px(radius::SM));
                }
                xs[i] = (r.x, r.w);
            }
            let ix = |t: Tab| match t {
                Tab::Book => 0,
                Tab::Recent => 1,
            };
            let to = xs[ix(m.tab)];
            let from = match m.tab_at {
                Some((_, prev)) => xs[ix(prev)],
                None => to,
            };
            let t = match m.tab_at {
                Some((at, prev)) if prev != m.tab => {
                    ease::out(prog(ui.now, Some(at), dur::BASE, ui.motion))
                }
                _ => 1.0,
            };
            let lx = from.0 as f32 + (to.0 - from.0) as f32 * t;
            let lw = from.1 as f32 + (to.1 - from.1) as f32 * t;
            let uh = ui.px(size::TAB_UNDERLINE);
            ui.fill(
                Rect::new(
                    lx.round() as i32,
                    r_tabs.bottom() - uh,
                    lw.round() as i32,
                    uh,
                ),
                p.accent,
                0,
            );
            if m.tab == Tab::Book {
                let ib = ui.px(size::COMPACT);
                let ar = row.right_item(ib, ib);
                ui.icon_button(
                    ADD,
                    ar,
                    Icon::Plus,
                    Btn::Ghost,
                    true,
                    Some(tr(S::AddToBook)),
                    0.0,
                );
            }
        });

        // List
        let r_list = Rect::new(inner.x, list_top, inner.w, list_h);
        self.block(ui, 4, |ui, m| {
            if n == 0 {
                empty_state(ui, r_list, m.tab);
            }
            let mut lc = Col::new(r_list, g);
            for i in 0..n {
                if let Some((_, s)) = captions.iter().find(|(at, _)| *at == i) {
                    let cr = lc.next(cap_h);
                    if cr.bottom() >= view.y && cr.y <= view.bottom() {
                        ui.text(cr, tr(*s), ts::OVERLINE, ui.th.p.text5, Align::Left);
                    }
                }
                let r = lc.next(card_h);
                if r.bottom() < view.y || r.y > view.bottom() {
                    continue;
                }
                let ct = m.list()[i].clone();
                contact_card(ui, r, i, &ct, m);
            }
        });
        ui.unclip();
        self.m.content_h = (list_top + list_h + pad) - top;
        ui.scrollbar(view, self.m.content_h, self.m.scroll);
    }
}

const fn sp4() -> i32 {
    super::theme::sp::S4
}

/// Error card: icon, title + hint (or countdown), Retry.
fn error_card(ui: &mut Ui, r: Rect, err: &conn::ConnErr, wait: Option<u64>) {
    let p = ui.th.p;
    let rad = ui.px(radius::MD);
    ui.fill(r, p.danger_soft, rad);
    ui.stroke(r, p.danger_soft_border, rad);
    let pad = ui.px(gap::CONTROL_X);
    let mut row = Row::new(r.pad(pad, 0, pad, 0), ui.px(gap::CONTROL_X));
    let isz = ui.px(icon::S);
    let ir = row.left_item(isz, isz);
    ui.icon(ir, Icon::Alert, p.danger);
    let l = tr(S::RetryBtn);
    let bw = ui.button_w(l, None, ts::SMALL_STRONG);
    let br = row.right_item(bw, ui.px(size::COMPACT));
    ui.button(
        RETRY,
        br,
        l,
        Btn::Secondary,
        None,
        ts::SMALL_STRONG,
        wait.is_none(),
    );
    let (title, hint) = err.texts(wait);
    let (h1, h2) = (ui.line(ts::SMALL_STRONG), ui.line(ts::CAPTION));
    let tb = row.rest.vcenter(h1 + h2);
    ui.text_clip(
        tb.with_h(h1),
        &title,
        ts::SMALL_STRONG,
        p.danger,
        Align::Left,
    );
    ui.text_clip(
        Rect::new(tb.x, tb.y + h1, tb.w, h2),
        &hint,
        ts::CAPTION,
        p.text4,
        Align::Left,
    );
}

/// Field label with an optional error on the right of the same line.
fn label_row(ui: &mut Ui, r: Rect, label: &str, err: Option<&str>) {
    let p = ui.th.p;
    ui.text(r, label, ts::SMALL, p.text4, Align::Left);
    if let Some(e) = err {
        let lw = ui.text_w(label, ts::SMALL) + ui.px(gap::FIELD);
        ui.text_clip(r.pad(lw, 0, 0, 0), e, ts::SMALL, p.danger, Align::Right);
    }
}

/// Width of a select fitting its longest option.
pub fn select_w(ui: &Ui, opts: &[&str]) -> i32 {
    let tw = opts
        .iter()
        .map(|o| ui.text_w(o, ts::SMALL))
        .max()
        .unwrap_or(0);
    ui.grid_up(tw + 2 * ui.px(gap::CONTROL_X) + ui.px(icon::S) + ui.px(gap::TIGHT))
}

fn empty_state(ui: &mut Ui, r: Rect, tab: Tab) {
    let p = ui.th.p;
    let a = ui.px(size::AVATAR_LG);
    let mut c = Col::new(r, ui.px(gap::INLINE));
    let ir = c.next(a);
    let circle = ir.center(a, a);
    ui.dot(circle.cx(), circle.cy(), a, p.control);
    let isz = ui.px(icon::M);
    ui.icon(
        circle.center(isz, isz),
        if tab == Tab::Book {
            Icon::Monitor
        } else {
            Icon::Clock
        },
        p.text5,
    );
    let (t, h) = match tab {
        Tab::Book => (S::EmptyBook, S::EmptyBookHint),
        Tab::Recent => (S::EmptyRecent, S::EmptyRecentHint),
    };
    let r1 = c.next_gap(ui.line(ts::BODY_STRONG), ui.px(gap::TIGHT));
    ui.text(r1, tr(t), ts::BODY_STRONG, p.text2, Align::Center);
    let r2 = c.next(ui.line(ts::CAPTION));
    ui.text(r2, tr(h), ts::CAPTION, p.text5, Align::Center);
}

fn contact_card(ui: &mut Ui, r: Rect, i: usize, ct: &Contact, m: &MainModel) {
    let p = ui.th.p;
    let id = CARD + i as Id;
    let sel = m.selected.as_deref() == Some(ct.uid.as_str());
    let hov = ui.hovered(id) || ui.hovered(CARD_GO + i as Id);
    let rad = ui.px(radius::MD);
    ui.fill(r, if ui.th.dark { p.sunken } else { p.surface }, rad);
    ui.stroke(
        r,
        if sel {
            p.accent_soft_border
        } else if hov {
            p.border.mix(p.text5, 0.3)
        } else {
            p.divider
        },
        rad,
    );
    ui.hit(id, r, HitKind::Area, true);
    let pad = ui.px(gap::CONTROL_X);
    let mut row = Row::new(r.pad(pad, 0, pad, 0), ui.px(gap::CONTROL_X));
    let a = ui.px(size::AVATAR);
    let ar = row.left_item(a, a);
    let recent = m.tab == Tab::Recent;
    if recent {
        let isz = ui.px(icon::S);
        ui.icon(ar.center(isz, isz), Icon::Clock, p.text5);
    } else {
        ui.avatar(ar, &initials(&ct.name), avatar_color(&ct.uid));
        if ct.online {
            // Online dot (the contact chose to be visible).
            let d = ui.px(size::DOT) + ui.px(gap::TIGHT) / 2;
            let dot = Rect::new(ar.right() - d, ar.bottom() - d, d, d);
            ui.fill(dot, p.surface, radius::FULL);
            let inner = dot.inset(ui.px(1).max(1));
            ui.fill(inner, p.success, radius::FULL);
        }
    }
    let ib = ui.px(size::COMPACT);
    let go = row.right_item(ib, ib);
    // A favorite connects in one click (key only when the host allows it).
    let go_tip = if ct.favorite && !recent {
        let n = m.favorites().iter().position(|x| *x == i);
        match n {
            Some(k) if k < 9 => format!("{} (Ctrl+{})", tr(S::Connect), k + 1),
            _ => tr(S::Connect).to_owned(),
        }
    } else {
        tr(S::Connect).to_owned()
    };
    ui.icon_button(
        CARD_GO + i as Id,
        go,
        Icon::Arrow,
        if ct.favorite && !recent {
            Btn::Primary
        } else {
            Btn::Secondary
        },
        true,
        Some(&go_tip),
        0.0,
    );
    if !recent {
        let st = row.right_item(ib, ib);
        let (icon, tip) = if ct.favorite {
            (Icon::StarFilled, S::Unfavorite)
        } else {
            (Icon::Star, S::Favorite)
        };
        ui.icon_button(
            CARD_STAR + i as Id,
            st,
            icon,
            Btn::Ghost,
            true,
            Some(tr(tip)),
            0.0,
        );
        if ct.favorite {
            // The filled star in the warm accent (drawn over the ghost icon).
            let isz = ui.px(icon::S);
            ui.icon(st.center(isz, isz), Icon::StarFilled, p.warning);
        }
    }
    let ago = strings::ago(ct.last, m.now_ms);
    let aw = ui.text_w(&ago, ts::CAPTION);
    if ct.last.is_some() && !recent {
        let r_ago = row.right(aw);
        ui.text_mid(r_ago, &ago, ts::CAPTION, p.text5, Align::Right);
    }
    let (t1, s1, t2, s2) = if recent {
        (
            format!("{} \u{2014} {}", ct.id, ct.name),
            ts::SMALL,
            ago,
            ts::CAPTION,
        )
    } else {
        (ct.name.clone(), ts::BODY_STRONG, ct.id.clone(), ts::MONO_SM)
    };
    let h1 = ui.line(s1);
    let h2 = ui.line(s2);
    let tb = row.rest.vcenter(h1 + h2);
    if m.renaming.as_deref() == Some(ct.uid.as_str()) {
        let fr = row.rest.vcenter(ui.px(size::COMPACT));
        ui.field(
            F_RENAME,
            fr,
            &m.rename_text,
            tr(S::Name),
            ts::SMALL,
            false,
            false,
            false,
            true,
            m.edit_focus == Some(F_RENAME),
            0,
        );
        return;
    }
    ui.text_clip(
        tb.with_h(h1),
        &t1,
        s1,
        if recent { p.text3 } else { p.text2 },
        Align::Left,
    );
    let r2 = Rect::new(tb.x, tb.y + h1, tb.w, h2);
    if recent {
        ui.text_clip(r2, &t2, s2, p.text5, Align::Left);
        return;
    }
    // ID, then the identity state of that PC: known / first connection
    // needs the password / key changed (warning).
    let idw = ui.text_w(&t2, s2).min(r2.w);
    ui.text_clip(r2.with_w(idw), &t2, s2, p.text5, Align::Left);
    use crate::host_keys::HostState;
    let (ic, col, label) = match ct.host {
        HostState::Known => (Icon::Check, p.success, S::HostKnown),
        HostState::NeedsPassword => (Icon::Shield, p.text5, S::HostNeedsPw),
        HostState::KeyChanged => (Icon::Alert, p.danger, S::HostKeyBad),
    };
    let isz = ui.px(icon::S).min(h2);
    let x = r2.x + idw + ui.px(gap::INLINE);
    if x + isz < r2.right() {
        ui.icon(Rect::new(x, r2.y + (h2 - isz) / 2, isz, isz), ic, col);
        let tx = x + isz + ui.px(gap::TIGHT);
        ui.text_clip(
            Rect::new(tx, r2.y, (r2.right() - tx).max(0), h2),
            tr(label),
            ts::CAPTION,
            col,
            Align::Left,
        );
    }
}

impl View for MainWin {
    fn build(&mut self, ui: &mut Ui) {
        self.m.now_ms = now_ms();
        self.header(ui);
        self.left(ui);
        if self.m.section == Section::Calls {
            self.calls_page(ui);
        } else {
            self.right(ui);
        }
        // Hover / focus descriptions.
        for (id, s) in [
            (STATUS, S::TipStatus),
            (UA_TOGGLE, S::TipUaToggle),
            (UA_LINK, S::TipUaToggle),
            (F_REMOTE, S::TipRemoteId),
            (F_PW, S::TipRemotePw),
            (CONNECT, S::TipConnect),
            (VIEW_ONLY, S::TipViewOnly),
            (QUALITY, S::TipQuality),
        ]
        .into_iter()
        .chain(super::calls_tab::TIPS)
        {
            ui.tip(id, tr(s));
        }
        let card = tr(S::TipCard);
        for h in &mut ui.scene.hits {
            if (CARD..CARD + 500).contains(&h.id) {
                h.tip = Some(card.to_owned());
            }
        }
    }

    fn animating(&self, now: Instant) -> bool {
        let m = &self.m;
        running(now, Some(m.opened), dur::SLOW + 5 * dur::CASCADE_STEP)
            || running(now, m.copied_at, dur::BASE)
            || running(now, m.rot_at, dur::ROTATE)
            || m.shake
                .is_some_and(|(_, t)| running(now, Some(t), dur::SHAKE))
            || running(now, m.banner_at, dur::BASE)
            || m.tab_at
                .is_some_and(|(t, _)| running(now, Some(t), dur::BASE))
            || m.net == NetState::Connecting
            || m.flow.connecting()
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.canvas
    }

    fn min_size(&self) -> (i32, i32) {
        super::theme::win::MAIN_MIN
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        let r = self.handle(h, ev);
        self.arm_tick(h);
        r
    }
}

impl MainWin {
    /// Presence of the address book (only contacts that opted in are ever
    /// reported); repeated once a minute while online.
    fn query_presence(&self, h: &mut Host) {
        if let Some(rt) = &self.rt {
            let ids: Vec<u32> = rt
                .book
                .list()
                .iter()
                .map(|e| e.device_id.get())
                .take(64)
                .collect();
            if !ids.is_empty() {
                rt.worker.send(Cmd::Presence(ids));
            }
        }
        h.after(T_PRESENCE, 60_000);
    }

    /// 1 s clock only while a countdown / timeout is visible.
    fn arm_tick(&self, h: &mut Host) {
        let now = Instant::now();
        let net = matches!(self.m.net, NetState::Offline(_)) && self.m.net_retry.is_some();
        if self.m.flow.needs_tick(now) || net {
            h.after(T_TICK, 1000);
        }
    }

    fn handle(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(id) => self.click(h, id),
            Ev::DoubleClick(id) if (CARD..CARD + 500).contains(&id) => {
                self.pick(h, (id - CARD) as usize);
                self.connect(h);
            }
            Ev::RightClick(Some(id), x, y)
                if (CARD..CARD + 500).contains(&id) || (CARD_GO..CARD_GO + 500).contains(&id) =>
            {
                let i = (if id >= CARD_GO {
                    id - CARD_GO
                } else {
                    id - CARD
                }) as usize;
                self.card_menu(h, i, x, y);
            }
            Ev::EditChanged(id, t) => self.edit_changed(h, id, t),
            Ev::EditFocus(id, on) => {
                self.m.edit_focus = if on { Some(id) } else { None };
                if id == F_RENAME && !on {
                    self.commit_rename(h);
                }
            }
            Ev::Key(vk) if vk == u32::from(VK_RETURN) => {
                if self.m.renaming.is_some() {
                    self.commit_rename(h);
                } else if matches!(h.focus, Some(F_REMOTE | F_PW)) || h.focus.is_none() {
                    self.connect(h);
                } else {
                    return false;
                }
            }
            // Ctrl+Shift+1 / 2: sections; Ctrl+Shift+N: start a call.
            Ev::Key(vk) if matches!(vk, 0x31 | 0x32 | 0x4E) && ctrl_shift() => match vk {
                0x31 => self.set_section(h, Section::Remote),
                0x32 => self.set_section(h, Section::Calls),
                _ if !self.m.call.active => self.call_start(h, None),
                _ => self.open_call_window(h),
            },
            // Ctrl+1..9 (no Shift): connect to favorite 1..9.
            Ev::Key(vk)
                if (0x31..=0x39).contains(&vk)
                    && !ctrl_shift()
                    // SAFETY: trivial query.
                    && unsafe {
                        windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11)
                    } < 0 =>
            {
                let n = (vk - 0x31) as usize;
                if let Some(&i) = self.m.favorites().get(n) {
                    if self.m.tab != Tab::Book {
                        self.m.tab = Tab::Book;
                    }
                    self.pick(h, i);
                    self.connect(h);
                }
            }
            Ev::Key(vk) if vk == u32::from(VK_ESCAPE) => {
                if self.m.renaming.take().is_some() {
                    h.invalidate();
                } else {
                    return false;
                }
            }
            Ev::Wheel(delta, x) => {
                if x >= h.s.px(size::LEFT_COL) {
                    let step = h.s.px(size::ROW) + h.s.px(gap::INLINE);
                    self.m.scroll = (self.m.scroll - delta * step / 120)
                        .clamp(0, (self.m.content_h - self.m.view_h).max(0));
                    h.invalidate();
                }
            }
            Ev::Focused(id) => self.scroll_to(h, id),
            Ev::Timer(T_ANSWER) => {
                let has_server = self
                    .rt
                    .as_ref()
                    .is_some_and(|rt| !rt.cfg.server.effective_url().is_empty());
                match super::incoming::answer_tick(has_server) {
                    None => {
                        if !super::incoming::ANSWER_JOINED
                            .load(std::sync::atomic::Ordering::Relaxed)
                        {
                            h.after(T_ANSWER, 1000);
                        }
                    }
                    Some(why) => {
                        let c = super::dialog::ask(
                            h.hwnd,
                            super::dialog::Kind::Error,
                            tr(S::IncomingTitle),
                            &why,
                            &[
                                (tr(S::CallRetry), Btn::Primary),
                                (tr(S::OpenSettings), Btn::Secondary),
                                (tr(S::Close), Btn::Secondary),
                            ],
                        );
                        match c {
                            Some(0) => {
                                super::incoming::answer_retry();
                                if let Some(rt) = &self.rt {
                                    rt.worker.send(Cmd::Reconnect);
                                }
                                h.after(T_ANSWER, 1000);
                            }
                            Some(1) => self.open_settings(h, 2),
                            // Handed over to a window the user already had open: keep it.
                            _ if super::incoming::answer_handed() => {}
                            _ => {
                                // Started only for this invitation: end it.
                                self.quitting = true;
                                // SAFETY: our window (closed through WM_CLOSE).
                                unsafe {
                                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                                        h.hwnd,
                                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                                        0,
                                        0,
                                    )
                                };
                            }
                        }
                    }
                }
            }
            Ev::Timer(T_HANDOFF) => {
                for intent in super::instance::take_inbox() {
                    self.on_handoff(h, intent);
                }
            }
            Ev::Timer(T_COPIED) => h.invalidate(),
            Ev::Timer(T_UPDATE) => {
                if let Some(rt) = &self.rt
                    && rt.cfg.updates.auto_check
                {
                    super::update_banner::start_check(rt.cfg.clone(), false);
                }
                h.after(T_UPDATE, super::update_banner::CHECK_EVERY_MS);
            }
            Ev::Timer(T_UPD_SVC) => {
                if let Some(rt) = &self.rt {
                    let data = archdesk_config::paths::DataDir {
                        dir: rt.paths.data_dir.clone(),
                        kind: archdesk_config::paths::DataDirKind::Explicit,
                        config_file: rt.paths.config.clone(),
                    };
                    if super::update_banner::update_service_if_needed(&data, true) {
                        self.refresh_service();
                    }
                }
                self.m.upd = crate::updates::state();
                h.invalidate();
            }
            Ev::App(m) if m == super::update_banner::WM_APP_UPDATE => self.on_update(h),
            Ev::Activated | Ev::Timer(T_SVC) => {
                let (svc, allow) = (self.m.svc, self.m.ua_allow);
                self.refresh_service();
                if (svc, allow) != (self.m.svc, self.m.ua_allow) {
                    h.invalidate();
                }
                self.arm_service_poll(h);
            }
            Ev::Timer(T_PRESENCE) => {
                if self.m.net == NetState::Online {
                    self.query_presence(h);
                }
                // Idle (no session, not in front): give pages back.
                #[cfg(not(test))]
                if crate::session_ui::viewers() == 0
                    // SAFETY: plain query.
                    && unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } != h.hwnd
                {
                    archdesk_media_win::win::metrics::trim_working_set();
                }
            }
            Ev::Timer(T_TICK) => {
                let was = self.m.flow.connecting();
                self.m.flow.tick(Instant::now());
                if was && !self.m.flow.connecting() {
                    // Overall timeout: abandon the request in the worker too.
                    if let Some(rt) = &self.rt {
                        rt.worker.send(Cmd::Cancel);
                    }
                    self.m.event = None;
                }
                h.invalidate();
            }
            Ev::App(m) if m == WM_APP_NOTE => self.on_notes(h),
            Ev::App(m) if m == super::WM_APP_GFX_FALLBACK => {
                if let Some(rt) = self.rt.as_mut() {
                    if let Err(e) = rt.edit_cfg(|c| {
                        c.graphics.ui_renderer = "software".into();
                        c.graphics.presentation = "software".into();
                    }) {
                        tracing::warn!(error = %e, "graphics fallback not saved");
                    }
                    let g = rt.cfg.graphics.clone();
                    super::settings::sync_cfg(move |c| c.graphics = g.clone());
                    crate::graphics::apply_fast(&rt.cfg.graphics, false);
                }
            }
            Ev::App(m) if m == super::WM_APP_SESSION_ENDED => {
                let last = crate::session_ui::LAST_ENDED
                    .lock()
                    .ok()
                    .and_then(|mut l| l.take());
                if let Some((peer, why)) = last {
                    self.session_ended(h, &peer, &why);
                }
            }
            Ev::App(m) if m == super::WM_APP_CHAT_WIDTH => {
                if let (Some(w), Some(rt)) = (super::chat::unsaved_width(), self.rt.as_mut()) {
                    if let Err(e) = rt.edit_cfg(|c| c.ui.chat_width = w) {
                        tracing::warn!(error = %e, "chat width not saved");
                    }
                    super::chat::set_saved_width(w);
                    super::settings::sync_cfg(|c| c.ui.chat_width = w);
                }
            }
            Ev::App(m) if m == crate::call::WM_APP_CALL => {
                let s = crate::call::snapshot();
                if s.joined && super::incoming::answering() {
                    super::incoming::answer_joined();
                }
                if let Some(why) = &s.ended
                    && self.m.call.ended.as_ref() != Some(why)
                {
                    self.m.event = Some((trf(S::CallEndedN, &[why]), why != "ended"));
                    self.m.call_history = crate::call_history::load();
                }
                if self.m.call.active && !s.active {
                    self.m.call_history = crate::call_history::load();
                }
                self.m.call = s;
                h.invalidate();
            }
            Ev::App(OPEN_CALL_MSG) => self.open_call_window(h),
            Ev::Close => {
                // Tray mode: closing hides the window (quit from the tray menu).
                if !self.quitting && self.tray_mode() {
                    crate::main_tray::hide_to_tray(h.hwnd, self.favorite_names());
                    return false;
                }
                return true;
            }
            Ev::Minimized => {
                if self.tray_mode() {
                    crate::main_tray::hide_to_tray(h.hwnd, self.favorite_names());
                }
            }
            Ev::App(crate::main_tray::MSG_SHOW) => crate::main_tray::restore(h.hwnd),
            Ev::App(crate::main_tray::MSG_SETTINGS) => self.open_settings(h, 0),
            Ev::App(crate::main_tray::MSG_QUIT) => {
                self.quitting = true;
                crate::main_tray::remove_icon();
                // SAFETY: our window; closes through WM_CLOSE (never inside a handler).
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        h.hwnd,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    )
                };
            }
            Ev::App(m)
                if (crate::main_tray::MSG_BASE
                    ..crate::main_tray::MSG_BASE + crate::main_tray::MAX_FAVORITES as u32)
                    .contains(&m) =>
            {
                let n = (m - crate::main_tray::MSG_BASE) as usize;
                if let Some(&i) = self.m.favorites().get(n) {
                    crate::main_tray::restore(h.hwnd);
                    self.m.tab = Tab::Book;
                    self.pick(h, i);
                    self.connect(h);
                }
            }
            Ev::Destroy => {
                crate::main_tray::remove_icon();
                // Window closed for real: the notifier keeps invitations
                // ringing when the service runs (it may have been turned
                // off and on again in Settings since logon).
                let notifier = self.rt.as_ref().is_some_and(|rt| {
                    archdesk_config::config::ClientConfig::load_or_create(&rt.paths.config)
                        .is_ok_and(|c| c.calls.notifier)
                });
                if notifier
                    && !crate::updates::EXITING_FOR_UPDATE
                        .load(std::sync::atomic::Ordering::Relaxed)
                    && crate::service_win::is_running()
                    && !super::agent::agent_running()
                {
                    tracing::info!("window closed: starting the call notifier");
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).arg("--tray-agent").spawn();
                    }
                }
                // Cancel pending attempts and end the signaling thread.
                if let Some(rt) = &self.rt {
                    rt.worker.send(Cmd::Shutdown);
                }
                // SAFETY: trivial.
                unsafe { PostQuitMessage(0) };
            }
            _ => return false,
        }
        true
    }
}

impl MainWin {
    fn scroll_to(&mut self, h: &mut Host, id: Id) {
        if let Some(hit) = h.scene.hit(id)
            && hit.r.x >= h.s.px(size::LEFT_COL)
        {
            let pad = h.s.px(gap::WINDOW);
            if hit.r.y < pad {
                self.m.scroll -= pad - hit.r.y;
            } else if hit.r.bottom() > self.m.view_h - pad {
                self.m.scroll += hit.r.bottom() - (self.m.view_h - pad);
            }
            h.invalidate();
        }
    }

    fn click(&mut self, h: &mut Host, id: Id) {
        let now = Instant::now();
        match id {
            COPY => {
                if let Some(my) = &self.m.my_id
                    && copy_to_clipboard(h.hwnd, my)
                {
                    self.m.copied_at = Some(now);
                    h.after(T_COPIED, dur::COPIED);
                    h.animate();
                }
            }
            PW_EYE => {
                self.m.show_pw = !self.m.show_pw;
                h.invalidate();
            }
            PW_NEW => {
                self.new_password();
                self.m.rot_at = Some(now);
                h.animate();
            }
            UA_TOGGLE | UA_LINK => self.open_settings(h, 4),
            SETTINGS => self.open_settings(h, 0),
            super::update_banner::UPD_GO => self.update_go(h),
            super::update_banner::UPD_CLOSE => {
                crate::updates::with_state(|s| match s.phase {
                    crate::updates::Phase::Failed { .. } => s.phase = crate::updates::Phase::Idle,
                    _ => s.dismissed = true,
                });
                self.m.upd = crate::updates::state();
                h.invalidate();
            }
            super::update_banner::UPD_SETTINGS => self.open_settings(h, ABOUT_TAB),
            CONNECT => {
                if self.m.flow.connecting() {
                    self.cancel(h);
                } else {
                    self.connect(h);
                }
            }
            RETRY => self.connect(h),
            THEME_TOGGLE => {
                // Flip light/dark (overrides "auto"), live in every window, persisted.
                let next = if h.th.dark { "light" } else { "dark" };
                if let Some(rt) = self.rt.as_mut() {
                    if let Err(e) = rt.edit_cfg(|c| c.ui.theme = next.into()) {
                        message_box(h.hwnd, &e.to_string(), true);
                    }
                    super::settings::sync_theme(next);
                    super::host::set_prefs(super::prefs_of(&rt.cfg));
                }
            }
            RECONNECT => {
                if let Some(rt) = &self.rt {
                    rt.worker.send(Cmd::Reconnect);
                }
                self.m.net_retry = Some(now);
                h.invalidate();
            }
            VIEW_ONLY => {
                self.m.view_only = !self.m.view_only;
                h.invalidate();
            }
            QUALITY => {
                let items: Vec<MenuItem> = QUALITIES
                    .iter()
                    .enumerate()
                    .map(|(i, q)| MenuItem::new(i as u32 + 1, tr(*q)).check(i == self.m.quality))
                    .collect();
                if let Some(c) = h.menu_below(QUALITY, &items) {
                    self.m.quality = (c - 1) as usize;
                    h.invalidate();
                }
            }
            super::calls_tab::CALL_START | NAV_START => self.call_start(h, None),
            NAV_REMOTE => self.set_section(h, Section::Remote),
            NAV_CALLS => self.set_section(h, Section::Calls),
            NAV_INCALL => self.open_call_window(h),
            NAV_BOOK => self.call_with_contacts(h),
            super::calls_tab::CALL_JOIN => {
                match super::calls_tab::normalize_code(&self.m.call_code) {
                    Some(c) => self.call_start(h, Some(c)),
                    None => {
                        self.m.call_code_err = true;
                        self.shake(h, super::calls_tab::F_CODE);
                    }
                }
            }
            super::calls_tab::CALL_OPEN => self.open_call_window(h),
            super::calls_tab::CALL_LEAVE => crate::call::command(crate::call::Cmd::Leave),
            super::calls_tab::CALL_DEVICES => self.open_settings(h, 2),
            TAB_BOOK | TAB_RECENT => {
                let t = if id == TAB_BOOK {
                    Tab::Book
                } else {
                    Tab::Recent
                };
                if t != self.m.tab {
                    self.m.tab_at = Some((now, self.m.tab));
                    self.m.tab = t;
                    self.m.renaming = None;
                    h.animate();
                }
            }
            ADD => self.add(h),
            i if (CARD_STAR..CARD_STAR + 500).contains(&i) => {
                self.toggle_favorite(h, (i - CARD_STAR) as usize);
            }
            i if (CARD_GO..CARD_GO + 500).contains(&i) => {
                // One click: a known PC connects key-only; an unknown one
                // shows the "enter its password once" card (no failing try).
                let k = (i - CARD_GO) as usize;
                self.pick(h, k);
                self.connect(h);
            }
            i if (CARD..CARD + 500).contains(&i) => self.pick(h, (i - CARD) as usize),
            _ => {}
        }
    }

    fn edit_changed(&mut self, h: &mut Host, id: Id, t: String) {
        match id {
            F_REMOTE => {
                let f = format_id(&t);
                self.m.id_error = None;
                // A new ID clears the last error card.
                if f != self.m.remote {
                    self.m.flow.dismiss();
                }
                if f != t {
                    self.m.remote = f.clone();
                    h.set_text(F_REMOTE, &f);
                } else {
                    self.m.remote = t;
                }
            }
            F_PW => {
                self.m.pw_error = None;
                self.m.remote_pw = t;
            }
            F_RENAME => self.m.rename_text = t,
            super::calls_tab::F_CODE => {
                self.m.call_code_err = false;
                self.m.call_code = t;
            }
            _ => return,
        }
        h.invalidate();
    }

    fn pick(&mut self, h: &mut Host, i: usize) {
        let Some(ct) = self.m.list().get(i).cloned() else {
            return;
        };
        self.m.selected = Some(ct.uid.clone());
        self.m.remote = ct.id.clone();
        self.m.id_error = None;
        h.set_text(F_REMOTE, &ct.id);
        h.invalidate();
    }

    fn shake(&mut self, h: &mut Host, id: Id) {
        self.m.shake = Some((id, Instant::now()));
        h.animate();
    }

    fn cancel(&mut self, h: &mut Host) {
        if self.m.flow.cancel(Instant::now()) {
            if let Some(rt) = &self.rt {
                rt.worker.send(Cmd::Cancel);
            }
            self.m.event = None;
            h.invalidate();
        }
    }

    fn connect(&mut self, h: &mut Host) {
        let target = match self.m.remote.parse::<DeviceId>() {
            Ok(t) => t,
            Err(e) => {
                self.m.id_error = Some(if self.m.remote.trim().is_empty() {
                    tr(S::NeedId).into()
                } else {
                    trf(S::InvalidId, &[&e.to_string()])
                });
                self.shake(h, F_REMOTE);
                return;
            }
        };
        // A known PC (identity key pinned) may be tried key-only (empty
        // password): the host lets it in when it trusts this device "without
        // password", otherwise the "password required" card appears. An
        // unknown PC needs its password once: card, no failing attempt.
        let known = crate::host_keys::state(target) == crate::host_keys::HostState::Known;
        if let Some(e) = conn::precheck(&self.m.remote_pw, known) {
            self.m.flow.refuse(&target.to_string(), e);
            self.m.pw_error = Some(tr(S::NeedPasswordOnce).into());
            self.shake(h, F_PW);
            h.focus_id(F_PW);
            h.invalidate();
            return;
        }
        self.m.tried_pw = !self.m.remote_pw.trim().is_empty();
        if !self.m.flow.start(&target.to_string(), Instant::now()) {
            return;
        }
        crate::session_ui::set_next_session(self.m.view_only, self.m.quality);
        self.m.event = Some((trf(S::Connecting, &[&target.to_string()]), false));
        self.m.pulse_from = Instant::now();
        if let Some(rt) = &self.rt {
            rt.worker
                .send(Cmd::Connect(target, self.m.remote_pw.clone()));
        }
        h.animate();
    }

    /// A failed attempt: the card, and the password field focused when the
    /// card asks for the password (first connection / password required).
    fn fail_attempt(&mut self, h: &mut Host, e: conn::ConnErr, now: Instant) {
        let field = if e.wants_password() { F_PW } else { F_REMOTE };
        if e.wants_password() {
            self.m.pw_error = Some(tr(S::NeedPasswordOnce).into());
            h.focus_id(F_PW);
        }
        self.m.shake = Some((field, now));
        self.m.flow.fail(e, now);
        self.m.event = None;
    }

    fn new_password(&mut self) {
        let pw = strings::temp_password();
        self.m.password.clone_from(&pw);
        if let Some(rt) = &self.rt
            && let Ok(mut p) = rt.host_pw.lock()
        {
            *p = pw;
        }
    }

    fn open_settings(&mut self, h: &mut Host, tab: usize) {
        if let Some(rt) = self.rt.as_mut() {
            // What was stored since the start (allowed devices, call devices).
            if let Ok(c) = ClientConfig::load_or_create(&rt.paths.config) {
                rt.cfg = c;
            }
            super::settings::open(
                h.hwnd,
                &rt.cfg,
                rt.paths.config.clone(),
                rt.my_id,
                &rt.paths.data_dir,
                tab,
            );
        }
    }

    fn add(&mut self, h: &mut Host) {
        let target = match self.m.remote.parse::<DeviceId>() {
            Ok(t) => t,
            Err(_) => {
                self.m.id_error = Some(tr(S::NeedId).into());
                self.shake(h, F_REMOTE);
                return;
            }
        };
        let Some(rt) = self.rt.as_mut() else { return };
        match rt.book.add(target, &target.to_string(), "", now_ms()) {
            Ok(uid) => {
                self.save_book(h);
                self.start_rename(h, &uid);
            }
            Err(e) => message_box(h.hwnd, &e.to_string(), true),
        }
    }

    fn start_rename(&mut self, h: &mut Host, uid: &str) {
        let name = self
            .m
            .book
            .iter()
            .find(|c| c.uid == uid)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        self.m.renaming = Some(uid.to_owned());
        self.m.rename_text.clone_from(&name);
        self.m.tab = Tab::Book;
        h.set_text(F_RENAME, &name);
        h.focus_id(F_RENAME);
    }

    fn commit_rename(&mut self, h: &mut Host) {
        let Some(uid) = self.m.renaming.take() else {
            return;
        };
        let name = self.m.rename_text.trim().to_owned();
        if let Some(rt) = self.rt.as_mut()
            && !name.is_empty()
        {
            let edit = EntryEdit {
                name: Some(name),
                ..Default::default()
            };
            if let Err(e) = rt.book.edit(&uid, edit, now_ms()) {
                message_box(h.hwnd, &e.to_string(), true);
            }
            self.save_book(h);
        }
        h.invalidate();
    }

    fn card_menu(&mut self, h: &mut Host, i: usize, x: i32, y: i32) {
        let Some(ct) = self.m.list().get(i).cloned() else {
            return;
        };
        let fav = if ct.favorite {
            S::Unfavorite
        } else {
            S::Favorite
        };
        let items = [
            MenuItem::new(MENU_CONNECT, tr(S::Connect)),
            MenuItem::new(MENU_VIEW, tr(S::ConnectViewOnly)),
            MenuItem::sep(),
            MenuItem::new(MENU_FAV, tr(fav)),
            MenuItem::new(MENU_RENAME, tr(S::Rename)),
            MenuItem::new(MENU_REMOVE, tr(S::Remove)),
        ];
        let Some(c) = popup_menu(h.hwnd, &items, x, y) else {
            return;
        };
        self.pick(h, i);
        match c {
            MENU_CONNECT => self.connect(h),
            MENU_VIEW => {
                let vo = self.m.view_only;
                self.m.view_only = true;
                self.connect(h);
                self.m.view_only = vo;
            }
            MENU_RENAME => self.start_rename(h, &ct.uid),
            MENU_FAV | MENU_REMOVE => {
                let Some(rt) = self.rt.as_mut() else { return };
                let r = if c == MENU_FAV {
                    let edit = EntryEdit {
                        favorite: Some(!ct.favorite),
                        ..Default::default()
                    };
                    rt.book.edit(&ct.uid, edit, now_ms())
                } else {
                    rt.book.remove(&ct.uid, now_ms())
                };
                match r {
                    Ok(()) => self.save_book(h),
                    Err(e) => message_box(h.hwnd, &e.to_string(), true),
                }
            }
            _ => {}
        }
    }

    fn toggle_favorite(&mut self, h: &mut Host, i: usize) {
        let Some(ct) = self.m.list().get(i).cloned() else {
            return;
        };
        let Some(rt) = self.rt.as_mut() else { return };
        let edit = EntryEdit {
            favorite: Some(!ct.favorite),
            ..Default::default()
        };
        match rt.book.edit(&ct.uid, edit, now_ms()) {
            Ok(()) => self.save_book(h),
            Err(e) => message_box(h.hwnd, &e.to_string(), true),
        }
    }

    pub fn refresh_lists(&mut self) {
        let Some(rt) = &self.rt else { return };
        let online = self.m.online.clone();
        let conv = |e: &archdesk_config::addressbook::Entry| Contact {
            uid: e.uid.clone(),
            name: e.name.clone(),
            id: e.device_id.to_string(),
            last: e.last_connected_ms,
            favorite: e.favorite,
            host: crate::host_keys::state(e.device_id),
            online: online.contains(&e.device_id.get()),
        };
        self.m.book = rt.book.list().into_iter().map(conv).collect();
        self.m.recent = rt.book.recent(50).into_iter().map(conv).collect();
    }

    fn save_book(&mut self, h: &mut Host) {
        if let Some(rt) = &self.rt
            && let Err(e) = rt.book.save(&rt.paths.book)
        {
            message_box(h.hwnd, &e.to_string(), true);
        }
        self.refresh_lists();
        h.invalidate();
    }

    /// Reads the real service state (SCM + the service's config). Called at
    /// start, after Settings saves, after any install / uninstall / revoke
    /// result, on activation and every 3 s while the window is visible.
    pub fn refresh_service(&mut self) {
        let q = crate::service_win::query();
        self.m.svc = svc_of(q.installed, q.running, &q.state);
        // The window's own copy of `[unattended] allow` may be stale; the
        // service's config decides (unreadable: installed + running).
        self.m.ua_allow = q.installed && service_allows().unwrap_or(true);
    }

    /// Re-arms the service poll while the window is visible (no timers
    /// while hidden or minimised).
    fn arm_service_poll(&self, h: &mut Host) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
        // SAFETY: plain queries on our window.
        let visible = unsafe { IsWindowVisible(h.hwnd) != 0 && IsIconic(h.hwnd) == 0 };
        if visible {
            h.after(T_SVC, SVC_POLL_MS);
        }
    }

    fn on_notes(&mut self, h: &mut Host) {
        let Some(rt) = self.rt.as_mut() else { return };
        let notes: Vec<Note> = rt
            .notes
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default();
        let now = Instant::now();
        for n in notes {
            match n {
                Note::Presence(v) => {
                    self.m.online = v;
                    self.refresh_lists();
                }
                Note::Net(s) => {
                    match &s {
                        NetState::Online => super::incoming::answer_net(true, None),
                        NetState::Offline(e) => super::incoming::answer_net(false, Some(e)),
                        _ => {}
                    }
                    if s == NetState::Online {
                        self.query_presence(h);
                        self.join_pending(h);
                    }
                    let had = self.m.banner(now).is_some();
                    if s == NetState::Online {
                        self.m.net_retry = None;
                    }
                    if s == NetState::Connecting && self.m.net != NetState::Connecting {
                        self.m.pulse_from = now;
                    }
                    self.m.net = s;
                    if self.m.banner(now).is_some() != had {
                        self.m.banner_at = Some(now);
                    }
                }
                Note::NetRetry(t) => self.m.net_retry = t,
                Note::CallInvited(i) => self.on_invite(h, i),
                Note::CallInviteGone(id) => super::incoming::withdraw(&id),
                Note::CallInviteSettled(id) => super::incoming::settled(&id),
                Note::MyId(id) => {
                    if let Some(rt) = self.rt.as_mut() {
                        rt.my_id = Some(id);
                    }
                    self.m.my_id = Some(id.to_string());
                }
                Note::ConnectFailed { id, err } => {
                    // Late answers for an attempt that already ended are ignored.
                    if self.m.flow.connecting() {
                        let e = conn::after_attempt(conn::classify(&err), self.m.tried_pw);
                        tracing::info!(%id, error = err, "connect failed");
                        self.fail_attempt(h, e, now);
                    }
                }
                Note::Controller { id, handle } => {
                    self.m.flow.progress(now);
                    let stamp = now_ms();
                    if let Some(rt) = self.rt.as_mut() {
                        if rt.book.find_by_device(id).is_none() {
                            let _ = rt.book.add(id, &id.to_string(), "", stamp);
                        }
                        rt.book.touch_connected(id, stamp);
                    }
                    self.save_book(h);
                    let _ = handle; // the session window has its own toolbar
                }
                Note::Session { id, role, status } => {
                    let key = (id.get(), role == Role::Host);
                    match &status {
                        Status::Active { .. } => {
                            if !self.m.sessions.contains(&key) {
                                self.m.sessions.push(key);
                            }
                        }
                        Status::Ended(_) => self.m.sessions.retain(|k| *k != key),
                        _ => {}
                    }
                    let text = match status {
                        Status::Active {
                            path, rtt_ms, kbps, ..
                        } => match role {
                            Role::Controller => {
                                self.m.flow.succeed();
                                trf(
                                    S::SessionActive,
                                    &[
                                        &id.to_string(),
                                        &format!(
                                            "{} \u{00b7} {rtt_ms} ms \u{00b7} {kbps} kbit/s",
                                            path.as_str()
                                        ),
                                    ],
                                )
                            }
                            Role::Host => trf(S::IncomingSession, &[&id.to_string()]),
                        },
                        Status::Ended(why) => {
                            if role == Role::Controller && self.m.flow.connecting() {
                                // Ended before it became active: a connect error.
                                let e = conn::after_attempt(conn::classify(&why), self.m.tried_pw);
                                self.fail_attempt(h, e, now);
                                self.refresh_lists();
                                continue;
                            }
                            if role == Role::Host {
                                // One-time password: rotate after every incoming session.
                                self.new_password();
                            }
                            trf(
                                S::SessionEnded,
                                &[&id.to_string(), &crate::strings::end_reason(&why)],
                            )
                        }
                        other => trf(S::SessionActive, &[&id.to_string(), &format!("{other:?}")]),
                    };
                    self.m.event = Some((text, false));
                }
            }
        }
        h.animate();
    }
}

/// Settings tab "About".
const ABOUT_TAB: usize = 6;

impl MainWin {
    /// Update banner: sessions and calls block the restart.
    fn busy(&self) -> bool {
        self.m.update_busy() || (self.rt.is_some() && crate::session_ui::viewers() > 0)
    }

    /// "Update" / "Restart" / "Retry" in the banner.
    fn update_go(&mut self, h: &mut Host) {
        if self.busy() {
            return;
        }
        use crate::updates::Phase;
        match crate::updates::state().phase {
            Phase::Available(u) | Phase::Failed { retry: Some(u), .. } => {
                self.m.upd_go = true;
                super::update_banner::start_download(u);
            }
            Phase::Ready(u, f) => {
                self.m.upd_go = false;
                super::update_banner::start_install(u, f);
            }
            _ => {}
        }
        self.m.upd = crate::updates::state();
        h.invalidate();
    }

    /// An update step finished: show it, continue or exit.
    fn on_update(&mut self, h: &mut Host) {
        use crate::updates::Phase;
        let s = crate::updates::state();
        match &s.phase {
            Phase::Ready(u, f) if self.m.upd_go && !self.busy() => {
                self.m.upd_go = false;
                super::update_banner::start_install(u.clone(), f.clone());
            }
            Phase::Restarting(_) => {
                // The new version's window is up: close this process
                // (WM_CLOSE, never DestroyWindow inside a handler).
                crate::updates::EXITING_FOR_UPDATE
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.quitting = true;
                crate::main_tray::remove_icon();
                // SAFETY: our window.
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        h.hwnd,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    )
                };
            }
            Phase::Failed { .. } => self.m.upd_go = false,
            _ => {}
        }
        self.m.upd = crate::updates::state();
        super::settings::refresh_updates();
        h.invalidate();
    }

    /// Joins the invitation accepted in the notifier (`--answer-call`, or
    /// handed over by one), once online.
    fn join_pending(&mut self, h: &mut Host) {
        let spec = super::PENDING_ANSWER.lock().ok().and_then(|mut p| p.take());
        if let Some((id, inviter, muted, camera)) =
            spec.as_deref().and_then(super::incoming::parse_answer_spec)
        {
            tracing::info!("[calls] joining the invitation accepted in the notifier");
            super::incoming::join(h.hwnd, h.hwnd, id, inviter, muted, camera);
        }
    }

    /// An intent handed over by a second launch (the window is already in
    /// front: `instance::on_copydata`).
    fn on_handoff(&mut self, h: &mut Host, intent: super::instance::Intent) {
        use super::instance::Intent;
        match intent {
            Intent::Show => {}
            Intent::Answer(spec) => {
                if super::incoming::parse_answer_spec(&spec).is_none() {
                    return;
                }
                if let Ok(mut p) = super::PENDING_ANSWER.lock() {
                    *p = Some(spec);
                }
                super::incoming::answer_handoff();
                if self.m.net == NetState::Online {
                    super::incoming::answer_net(true, None);
                    self.join_pending(h);
                }
                h.after(T_ANSWER, 1000);
            }
            Intent::Ended { peer, why } => self.session_ended(h, &peer, &why),
        }
    }

    /// Back from a session: the main window comes forward (restored if
    /// minimised), says why it ended and keeps the ID ready: Connect =
    /// reconnect to the same PC.
    fn session_ended(&mut self, h: &mut Host, peer: &str, why: &str) {
        #[cfg(not(test))]
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        let id = format_id(peer);
        self.m.remote = id.clone();
        h.set_text(F_REMOTE, &id);
        #[cfg(not(test))]
        archdesk_media_win::win::metrics::trim_working_set();
        let err = why != "closed";
        self.m.event = Some((
            trf(S::SessionEnded, &[&id, &crate::strings::end_reason(why)]),
            err,
        ));
        // SAFETY: our window. (Not in tests: activation would move the
        // keyboard focus of windows other tests drive in parallel.)
        #[cfg(not(test))]
        unsafe {
            if IsIconic(h.hwnd) != 0 {
                ShowWindow(h.hwnd, SW_RESTORE);
            } else {
                ShowWindow(h.hwnd, SW_SHOW);
            }
            SetForegroundWindow(h.hwnd);
        }
        h.focus_id(CONNECT);
        h.invalidate();
    }
}

/// Remote ID mask: digits only, grouped "000 000 000" (paste-friendly).
pub fn format_id(s: &str) -> String {
    let d: String = s.chars().filter(char::is_ascii_digit).take(9).collect();
    let mut out = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// Demo model for snapshots/tests.
pub fn demo(state: &str) -> MainWin {
    let mut m = MainModel::new("kx7mp9qa".into());
    m.my_id = Some("123 456 782".into());
    m.net = NetState::Online;
    m.svc = Svc::NotInstalled;
    let now = now_ms();
    let c = |uid: &str, name: &str, id: &str, ago_min: u64| Contact {
        uid: uid.into(),
        name: name.into(),
        id: id.into(),
        last: (ago_min > 0).then(|| now - ago_min * 60_000),
        favorite: false,
        host: crate::host_keys::HostState::NeedsPassword,
        online: false,
    };
    // Demo names follow the UI language (no Russian names in English snapshots).
    let ru = crate::strings::lang() == crate::strings::Lang::Ru;
    let pick = |r: &'static str, e: &'static str| if ru { r } else { e };
    m.book = vec![
        c(
            "a",
            pick("Архив-Клиент", "Archive client"),
            "541 209 033",
            12,
        ),
        c(
            "b",
            pick("Сервер виртуальный", "Virtual server"),
            "887 012 445",
            60 * 26,
        ),
        c("c", pick("Домашний ноут", "Home laptop"), "220 558 791", 0),
    ];
    m.book[0].favorite = true;
    m.book[0].host = crate::host_keys::HostState::Known;
    m.book[0].online = true;
    m.book[1].host = crate::host_keys::HostState::KeyChanged;
    m.recent = vec![m.book[0].clone(), m.book[1].clone()];
    match state {
        "offline" => {
            m.net = NetState::Offline("WinHTTP error 12007 (name not resolved)".into());
            m.net_retry = Some(Instant::now() + Duration::from_millis(8500));
        }
        "service" => {
            m.net = NetState::Offline(tr(S::ServiceOwnsId).into());
            m.svc = Svc::Running;
            m.ua_allow = true;
        }
        "connecting" => {
            m.net = NetState::Connecting;
        }
        "ratelimit" => {
            m.flow.attempts = 1;
            m.flow.phase = conn::Phase::Connecting {
                since: Instant::now(),
                target: "541 209 033".into(),
            };
            m.flow.fail(conn::ConnErr::RateLimited(42), Instant::now());
        }
        "offline-final" => {
            m.net = NetState::Offline("rate limited by the server, try again later".into());
            m.net_retry = None;
        }
        "error" => {
            m.flow.phase = conn::Phase::Failed {
                err: conn::ConnErr::Offline,
                target: "541 209 033".into(),
            };
            m.remote = "123 45".into();
            m.id_error = Some(trf(S::InvalidId, &["9 digits"]));
            m.event = Some((
                trf(S::ConnectFailed, &["541 209 033", "device is offline"]),
                true,
            ));
        }
        "empty" => {
            m.book.clear();
            m.recent.clear();
        }
        "recent" => m.tab = Tab::Recent,
        "badges" => m.badge_demo = Some((3, false)),
        u if u.starts_with("update") => {
            use crate::updates::{Phase, UpdErr, Update};
            let v = "1.13.0";
            let upd = Update {
                version: v.into(),
                url: format!("https://desk.example.org/archdesk/dl/updates/ArchDesk-{v}.exe"),
                sha256: "ab".repeat(32),
                size: Some(9_400_000),
            };
            m.upd.phase = match u {
                "update-busy" => {
                    m.sessions.push((541_209_033, false));
                    Phase::Available(upd)
                }
                "update-download" => Phase::Downloading {
                    version: v.into(),
                    done: 3_900_000,
                    total: Some(9_400_000),
                },
                "update-verify" => Phase::Verifying(v.into()),
                "update-install" => Phase::Installing(v.into()),
                "update-error" => Phase::Failed {
                    err: UpdErr::Hash,
                    retry: Some(upd),
                },
                "update-readonly" => Phase::Failed {
                    err: UpdErr::NotWritable("C:\\Program Files\\ArchDesk".into()),
                    retry: None,
                },
                "update-done" => Phase::Updated(v.into()),
                "update-service" => {
                    m.upd.service_stale = Some("elevation was cancelled".into());
                    Phase::Updated(v.into())
                }
                _ => Phase::Available(upd),
            };
        }
        "calls" => {
            m.section = Section::Calls;
            m.call = crate::call::Snapshot {
                active: true,
                since: std::time::Instant::now().checked_sub(std::time::Duration::from_secs(754)),
                joined: true,
                code: "482 913".into(),
                tiles: vec![crate::call::Tile::default(), crate::call::Tile::default()],
                ..Default::default()
            };
            m.call_code = "517 204".into();
            m.call_history = vec![
                crate::call_history::Entry {
                    start_ms: 1_760_000_000_000,
                    duration_s: 754,
                    count: 3,
                    names: crate::strings::demo_name("Anna, Bob").into(),
                },
                crate::call_history::Entry {
                    start_ms: 1_759_900_000_000,
                    duration_s: 65,
                    count: 2,
                    names: crate::strings::demo_name("Office PC").into(),
                },
            ];
        }
        "long" => {
            m.book.push(c(
                "d",
                pick(
                    "Очень длинное имя компьютера бухгалтерии на третьем этаже",
                    "A very long name of the accounting computer on the third floor",
                ),
                "100 200 300",
                3,
            ));
            m.event = Some((
                trf(
                    S::ConnectFailed,
                    &[
                        "541 209 033",
                        "the remote side did not answer within the timeout window",
                    ],
                ),
                true,
            ));
        }
        _ => {}
    }
    m.settle();
    MainWin {
        m,
        rt: None,
        quitting: false,
    }
}

#[cfg(test)]
mod service_state_tests {
    use super::*;

    #[test]
    fn unattended_toggle_follows_installed_running_and_allowed() {
        for (installed, running, state, allowed, want_svc, on) in [
            (false, false, "", None, Svc::NotInstalled, false),
            (false, false, "", Some(true), Svc::NotInstalled, false),
            (true, false, "stopped", Some(true), Svc::Stopped, false),
            (true, false, "starting", Some(true), Svc::Starting, false),
            (true, false, "stopping", None, Svc::Starting, false),
            (true, true, "running", Some(false), Svc::Running, false),
            (true, true, "running", Some(true), Svc::Running, true),
            // The service's config is not readable: installed + running.
            (true, true, "running", None, Svc::Running, true),
        ] {
            let svc = svc_of(installed, running, state);
            assert_eq!(svc, want_svc, "{installed} {running} {state}");
            assert_eq!(ua_toggle_on(svc, allowed), on, "{svc:?} {allowed:?}");
        }
    }

    #[test]
    fn unattended_results_refresh_the_main_window() {
        use super::super::settings::refreshes_service;
        assert!(refreshes_service(super::super::settings::UA_ENABLE));
        assert!(refreshes_service(super::super::settings::UA_DISABLE));
        assert!(refreshes_service(super::super::settings::UA_REVOKE));
        assert!(!refreshes_service(super::super::settings::UA_AUDIT));
    }
}
