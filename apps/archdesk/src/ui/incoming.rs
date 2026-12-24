//! Incoming call (1.11): a toast bottom-right (caller, Join / Decline;
//! click the text for the full card) and the full "Incoming call" window
//! (caller, who is in the call, mute-my-mic option, Join / Join with camera
//! off / Decline). Optional ring; do-not-disturb lists it as missed; after
//! 30 s without an answer it closes and counts as missed. Works with the
//! main window hidden in the tray and next to remote sessions (own topmost
//! windows on the UI thread).

use std::cell::RefCell;
use std::time::Instant;

use archdesk_proto::signaling::CallInvited;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, Spec, View};
use super::layout::{Col, Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Ui};
use super::theme::{gap, radius, size, ts};
use crate::strings::{S, tr, trf};

const JOIN: Id = 1;
const JOIN_NOCAM: Id = 2;
const DECLINE: Id = 3;
const BODY: Id = 4;
const MUTE: Id = 5;
const T_EXPIRE: u32 = 1;
/// The invitation shows this long (server-side expiry is the same).
pub const RING_MS: u32 = 30_000;

struct Pending {
    invite: CallInvited,
    who: String,
    main: HWND,
    toast: HWND,
    full: HWND,
    at: Instant,
}

thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
}

/// Missed / waiting invitations since the Calls page was last looked at.
static MISSED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn missed() -> u32 {
    MISSED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn clear_missed() {
    MISSED.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// An invitation is on screen (header badge).
pub fn ringing() -> bool {
    PENDING.with(|p| p.borrow().is_some())
}

fn ring(on: bool) {
    use windows_sys::Win32::Media::Audio::{
        PlaySoundW, SND_ALIAS, SND_ASYNC, SND_LOOP, SND_NODEFAULT,
    };
    // SAFETY: a system sound alias, or NULL to stop.
    unsafe {
        if on {
            let a: Vec<u16> = "Notification.Looping.Call\0".encode_utf16().collect();
            PlaySoundW(
                a.as_ptr(),
                std::ptr::null_mut(),
                SND_ALIAS | SND_ASYNC | SND_LOOP | SND_NODEFAULT,
            );
        } else {
            PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0);
        }
    }
}

fn cfg() -> archdesk_config::config::ClientConfig {
    archdesk_config::config::ClientConfig::load_or_create(&super::config_path()).unwrap_or_default()
}

fn record_missed(who: &str) {
    MISSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::call_history::add(crate::call_history::Entry {
        start_ms: archdesk_config::now_ms(),
        duration_s: 0,
        count: 0,
        names: who.to_owned(),
    });
}

/// Closes both windows (posted: never destroyed inside a handler).
fn close_all() {
    ring(false);
    let p = PENDING.with(|p| p.borrow_mut().take());
    if let Some(p) = p {
        for h in [p.toast, p.full] {
            if !h.is_null() {
                // SAFETY: our windows.
                unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
            }
        }
        // The main window refreshes its badges / history.
        // SAFETY: plain post.
        unsafe { PostMessageW(p.main, crate::call::WM_APP_CALL, 0, 0) };
    }
}

/// The server withdrew / expired the invitation `call_id`.
pub fn withdraw(call_id: &[u8]) {
    let who = PENDING.with(|p| {
        p.borrow()
            .as_ref()
            .filter(|p| p.invite.call_id == call_id)
            .map(|p| p.who.clone())
    });
    if let Some(w) = who {
        record_missed(&w);
        close_all();
    }
}

/// Answered on another login of this ID (window vs. notifier agent):
/// close without a missed entry.
pub fn settled(call_id: &[u8]) {
    if PENDING.with(|p| {
        p.borrow()
            .as_ref()
            .is_some_and(|p| p.invite.call_id == call_id)
    }) {
        tracing::info!("[calls] invite closed: answered elsewhere");
        close_all();
    }
}

/// Notifier agent (`--tray-agent`): Join hands the invitation to a new
/// window process (`--answer-call`) instead of joining here.
static AGENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_agent_mode() {
    AGENT.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `--answer-call` argument: `<call id hex>:<inviter>:<muted 0|1>:<camera 0|1>`.
pub fn answer_spec(call_id: &[u8], inviter: u32, muted: bool, camera: bool) -> String {
    let hex: String = call_id.iter().map(|b| format!("{b:02x}")).collect();
    format!("{hex}:{inviter}:{}:{}", u8::from(muted), u8::from(camera))
}

/// Parses [`answer_spec`].
pub fn parse_answer_spec(s: &str) -> Option<(Vec<u8>, u32, bool, bool)> {
    let mut it = s.split(':');
    let hex = it.next()?;
    if hex.is_empty() || hex.len() % 2 != 0 || hex.len() > 64 {
        return None;
    }
    let id = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let inviter = it.next()?.parse().ok()?;
    let muted = it.next()? == "1";
    let camera = it.next()? == "1";
    Some((id, inviter, muted, camera))
}

/// A window started by the notifier for an accepted invitation
/// (`--answer-call`) never hangs silently: no server URL, no login within
/// [`ANSWER_LOGIN`] or no join within [`ANSWER_JOIN`] -> a readable error.
pub const ANSWER_LOGIN: std::time::Duration = std::time::Duration::from_secs(8);
pub const ANSWER_JOIN: std::time::Duration = std::time::Duration::from_secs(25);
/// The process exits by itself if it never joined by then (no zombie).
pub const ANSWER_ZOMBIE: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct AnswerWatch {
    pub started: Instant,
    online: bool,
    joined: bool,
    last_err: String,
    done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerStep {
    Wait,
    /// Show the error (reason) once.
    Fail(String),
}

impl AnswerWatch {
    pub fn new(now: Instant) -> AnswerWatch {
        AnswerWatch {
            started: now,
            online: false,
            joined: false,
            last_err: String::new(),
            done: false,
        }
    }

    pub fn on_net(&mut self, online: bool, err: Option<&str>) {
        self.online = online;
        if let Some(e) = err {
            e.clone_into(&mut self.last_err);
        }
    }

    pub fn on_joined(&mut self) {
        self.joined = true;
        self.done = true;
    }

    /// Retry: start over.
    pub fn restart(&mut self, now: Instant) {
        *self = AnswerWatch::new(now);
    }

    pub fn tick(&mut self, now: Instant, has_server: bool) -> AnswerStep {
        if self.done {
            return AnswerStep::Wait;
        }
        let e = now.saturating_duration_since(self.started);
        let fail = if !has_server {
            Some(tr(S::AnswerNoServer).to_owned())
        } else if !self.online && e >= ANSWER_LOGIN {
            let why = if self.last_err.is_empty() {
                tr(S::CallJoinNotOnline).to_owned()
            } else {
                self.last_err.clone()
            };
            Some(trf(S::AnswerOfflineN, &[&why]))
        } else if self.online && e >= ANSWER_JOIN {
            Some(trf(S::CallJoinFailedN, &[tr(S::CallJoinNoAnswer)]))
        } else {
            None
        };
        match fail {
            Some(f) => {
                self.done = true;
                AnswerStep::Fail(f)
            }
            None => AnswerStep::Wait,
        }
    }
}

thread_local! {
    static ANSWER: RefCell<Option<AnswerWatch>> = const { RefCell::new(None) };
}

/// Process-wide: the answer-call process joined (the zombie guard reads it).
pub static ANSWER_JOINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--answer-call` start: begin watching (and the zombie guard).
pub fn answer_begin() {
    ANSWER.with(|a| *a.borrow_mut() = Some(AnswerWatch::new(Instant::now())));
    super::agent::write_answer_status("starting");
    let _ = std::thread::Builder::new()
        .name("answer-guard".into())
        .spawn(|| {
            std::thread::sleep(ANSWER_ZOMBIE);
            if !ANSWER_JOINED.load(std::sync::atomic::Ordering::Relaxed)
                && !crate::call::snapshot().active
            {
                tracing::warn!("[calls] answer-call: never joined, exiting");
                super::agent::write_answer_status("failed: timeout");
                std::process::exit(0);
            }
        });
}

/// The invitation was handed over to a window that already ran (a second
/// launch with `--answer-call`, ui/instance.rs): same watch, but no zombie
/// guard and the window stays open on failure.
static ANSWER_HANDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts watching a handed-over invitation (see [`ANSWER_HANDED`]).
pub fn answer_handoff() {
    ANSWER.with(|a| *a.borrow_mut() = Some(AnswerWatch::new(Instant::now())));
    ANSWER_HANDED.store(true, std::sync::atomic::Ordering::Relaxed);
    ANSWER_JOINED.store(false, std::sync::atomic::Ordering::Relaxed);
    super::agent::write_answer_status("starting");
}

/// The current answer watch belongs to a handed-over invitation.
pub fn answer_handed() -> bool {
    ANSWER_HANDED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn answer_net(online: bool, err: Option<&str>) {
    ANSWER.with(|a| {
        if let Some(w) = a.borrow_mut().as_mut() {
            w.on_net(online, err);
            if online {
                super::agent::write_answer_status("online");
            }
        }
    });
}

pub fn answer_joined() {
    ANSWER.with(|a| {
        if let Some(w) = a.borrow_mut().as_mut()
            && !w.joined
        {
            w.on_joined();
            ANSWER_JOINED.store(true, std::sync::atomic::Ordering::Relaxed);
            super::agent::write_answer_status("joined");
            tracing::info!("[calls] answer-call: joined");
        }
    });
}

/// One second tick of the answer watch: the error to show, if any.
pub fn answer_tick(has_server: bool) -> Option<String> {
    ANSWER.with(
        |a| match a.borrow_mut().as_mut()?.tick(Instant::now(), has_server) {
            AnswerStep::Fail(f) => {
                tracing::warn!(reason = %f, "[calls] answer-call: login failed / no server");
                super::agent::write_answer_status(&format!("failed: {f}"));
                Some(f)
            }
            AnswerStep::Wait => None,
        },
    )
}

pub fn answer_retry() {
    ANSWER.with(|a| {
        if let Some(w) = a.borrow_mut().as_mut() {
            w.restart(Instant::now());
        }
    });
    super::agent::write_answer_status("starting");
}

pub fn answering() -> bool {
    ANSWER.with(|a| a.borrow().is_some())
}

/// Joins an invitation from this (window) process: consent, answer, call window.
pub fn join(owner: HWND, main: HWND, call_id: Vec<u8>, inviter: u32, muted: bool, camera: bool) {
    if !super::main_win::prepare_call(owner) {
        return;
    }
    let camera = camera && super::call_win::camera_consent(owner);
    crate::call::listen(0, main as isize);
    crate::call::command(crate::call::Cmd::Answer {
        call_id,
        inviter,
        accept: true,
        muted,
        camera,
    });
    // SAFETY: plain post: the main window opens the call window.
    unsafe { PostMessageW(main, super::main_win::OPEN_CALL_MSG, 0, 0) };
}

/// Answer: decline, or join (optionally camera on, mic muted).
fn answer(accept: bool, camera: bool, muted: bool) {
    let p = PENDING.with(|p| {
        p.borrow()
            .as_ref()
            .map(|p| (p.invite.clone(), p.main, p.toast))
    });
    let Some((inv, main, toast)) = p else { return };
    ring(false);
    if accept && AGENT.load(std::sync::atomic::Ordering::Relaxed) {
        let spec = answer_spec(&inv.call_id, inv.from_id, muted, camera);
        tracing::info!("[calls] invite accepted in the notifier: starting the window");
        match super::agent::spawn_window(&["--answer-call".to_owned(), spec]) {
            Ok(_) => super::agent::watch_answer(),
            Err(e) => tracing::warn!(error = %e, "[calls] window start failed"),
        }
    } else if accept {
        join(toast, main, inv.call_id.clone(), inv.from_id, muted, camera);
    } else {
        crate::call::command(crate::call::Cmd::Answer {
            call_id: inv.call_id,
            inviter: inv.from_id,
            accept: false,
            muted: false,
            camera: false,
        });
    }
    close_all();
}

fn initials(name: &str) -> String {
    let i: String = name
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect();
    if i.is_empty() {
        "?".into()
    } else {
        i.to_uppercase()
    }
}

pub struct ToastView {
    who: String,
    members: u32,
}

impl View for ToastView {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let r = Rect::new(0, 0, ui.w, ui.h);
        ui.fill(r, p.surface, 0);
        ui.stroke(r, p.accent, 0);
        let pad = ui.px(gap::CONTROL_X);
        let inner = r.inset(pad);
        let bh = ui.px(size::COMPACT);
        let top = Rect::new(inner.x, inner.y, inner.w, inner.h - bh - ui.px(gap::INLINE));
        let mut row = Row::new(top, ui.px(gap::CONTROL_X));
        let a = ui.px(size::AVATAR_LG);
        ui.avatar(row.left_item(a, a), &initials(&self.who), p.accent);
        let mut c = Col::new(
            row.rest
                .vcenter(ui.line(ts::BODY_STRONG) + ui.line(ts::SMALL)),
            0,
        );
        ui.text_clip(
            c.next(ui.line(ts::BODY_STRONG)),
            &self.who,
            ts::BODY_STRONG,
            p.text,
            Align::Left,
        );
        ui.text_clip(
            c.next(ui.line(ts::SMALL)),
            &trf(S::IncomingCalling, &[&self.members.to_string()]),
            ts::SMALL,
            p.text4,
            Align::Left,
        );
        ui.hit_tip(
            BODY,
            top,
            HitKind::Button,
            true,
            Some(tr(S::TipIncomingOpen)),
        );
        let br = Rect::new(inner.x, inner.bottom() - bh, inner.w, bh);
        let mut b = Row::new(br, ui.px(gap::INLINE));
        let jl = tr(S::IncomingJoin);
        let jw = ui.button_w(jl, None, ts::SMALL_STRONG);
        ui.button(
            JOIN,
            b.right(jw),
            jl,
            Btn::Primary,
            None,
            ts::SMALL_STRONG,
            true,
        );
        let dl = tr(S::IncomingDecline);
        let dw = ui.button_w(dl, None, ts::SMALL_STRONG);
        ui.button(
            DECLINE,
            b.right(dw),
            dl,
            Btn::Danger,
            None,
            ts::SMALL_STRONG,
            true,
        );
        ui.tip(JOIN, tr(S::TipIncomingJoin));
        ui.tip(DECLINE, tr(S::TipIncomingDecline));
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(JOIN) => answer(true, false, cfg().calls.join_muted),
            Ev::Click(DECLINE) => answer(false, false, false),
            Ev::Click(BODY) => open_full(),
            Ev::Timer(T_EXPIRE) => {
                let who = PENDING.with(|p| p.borrow().as_ref().map(|p| p.who.clone()));
                if let Some(w) = who {
                    record_missed(&w);
                }
                close_all();
            }
            Ev::Close => return true,
            Ev::Destroy => {}
            _ => return false,
        }
        let _ = h;
        true
    }
}

pub struct FullView {
    who: String,
    id: String,
    names: Vec<String>,
    muted: bool,
}

impl View for FullView {
    fn title(&self) -> Option<String> {
        Some(tr(S::IncomingTitle).into())
    }

    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let pad = ui.px(gap::WINDOW);
        let inner = Rect::new(0, 0, ui.w, ui.h).inset(pad);
        let mut c = Col::new(inner, ui.px(gap::INLINE));
        let a = ui.px(size::AVATAR_LG) * 2;
        let ar = c.next_gap(a, ui.px(gap::FIELD));
        ui.avatar(ar.center(a, a), &initials(&self.who), p.accent);
        ui.text(
            c.next(ui.line(ts::TITLE)),
            &self.who,
            ts::TITLE,
            p.text,
            Align::Center,
        );
        ui.text(
            c.next(ui.line(ts::MONO_SM)),
            &self.id,
            ts::MONO_SM,
            p.text4,
            Align::Center,
        );
        let list = if self.names.is_empty() {
            "\u{2014}".to_owned()
        } else {
            self.names.join(", ")
        };
        let lr = c.next_gap(ui.line(ts::SMALL), ui.px(gap::FIELD));
        ui.text_clip(
            lr,
            &trf(S::IncomingInCall, &[&list]),
            ts::SMALL,
            p.text3,
            Align::Center,
        );
        let tr_row = c.next_gap(ui.px(size::TOGGLE_H), ui.px(gap::FIELD));
        let mut t = Row::new(tr_row, ui.px(gap::INLINE));
        ui.toggle(
            MUTE,
            t.left(ui.px(size::TOGGLE_W)),
            if self.muted { 1.0 } else { 0.0 },
            true,
        );
        ui.text_mid(t.rest, tr(S::IncomingMute), ts::SMALL, p.text3, Align::Left);
        ui.tip(MUTE, tr(S::TipIncomingMute));
        let bh = ui.px(size::DEFAULT);
        let mut b = Row::new(
            Rect::new(inner.x, inner.bottom() - bh, inner.w, bh),
            ui.px(gap::INLINE),
        );
        for (id, s, kind, tip) in [
            (
                JOIN,
                S::IncomingJoinCam,
                Btn::Primary,
                S::TipIncomingJoinCam,
            ),
            (
                JOIN_NOCAM,
                S::IncomingJoinNoCam,
                Btn::Secondary,
                S::TipIncomingJoin,
            ),
            (
                DECLINE,
                S::IncomingDecline,
                Btn::Danger,
                S::TipIncomingDecline,
            ),
        ] {
            let l = tr(s);
            let w = ui.button_w(l, None, ts::SMALL_STRONG);
            ui.button(id, b.right(w), l, kind, None, ts::SMALL_STRONG, true);
            ui.tip(id, tr(tip));
        }
        let _ = radius::MD;
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(JOIN) => answer(true, true, self.muted),
            Ev::Click(JOIN_NOCAM) => answer(true, false, self.muted),
            Ev::Click(DECLINE) => answer(false, false, false),
            Ev::Click(MUTE) => {
                self.muted = !self.muted;
                h.invalidate();
            }
            Ev::Close => {
                // Closed without an answer: back to the small card, it still
                // rings and must stay answerable.
                let toast = PENDING.with(|p| {
                    p.borrow_mut().as_mut().map(|p| {
                        p.full = std::ptr::null_mut();
                        p.toast
                    })
                });
                if let Some(t) = toast {
                    // SAFETY: our window.
                    unsafe { ShowWindow(t, SW_SHOWNOACTIVATE) };
                }
                return true;
            }
            _ => return false,
        }
        true
    }
}

fn open_full() {
    let info = PENDING.with(|p| {
        p.borrow().as_ref().map(|p| {
            (
                p.who.clone(),
                p.invite.from_id,
                p.invite.names.clone(),
                p.full,
                p.toast,
            )
        })
    });
    let Some((who, id, names, full, toast)) = info else {
        return;
    };
    if !full.is_null() {
        // SAFETY: our window.
        unsafe { SetForegroundWindow(full) };
        return;
    }
    let spec = Spec {
        class: "ArchDeskIncoming",
        title: tr(S::IncomingTitle),
        style: WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        ex: WS_EX_TOPMOST,
        size: (440, 420),
        owner: std::ptr::null_mut(),
        drop_shadow: false,
        center: true,
    };
    let view = FullView {
        who,
        id: super::main_win::format_id(&id.to_string()),
        names,
        muted: cfg().calls.join_muted,
    };
    let h = host::create(&spec, Box::new(view));
    super::call_win::apply_capture_policy(h);
    if h.is_null() {
        return;
    }
    PENDING.with(|p| {
        if let Some(p) = p.borrow_mut().as_mut() {
            p.full = h;
        }
    });
    // SAFETY: our windows; the toast gives way to the full card.
    unsafe {
        ShowWindow(h, SW_SHOW);
        SetForegroundWindow(h);
        ShowWindow(toast, SW_HIDE);
    }
}

/// What to do with an invitation while this PC is already in a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    /// Not in a call: the normal toast.
    Free,
    /// Toast marked "you are in a call"; Join switches calls.
    Ask,
    /// Declined automatically, listed as missed.
    Decline,
}

pub fn busy_action(in_call: bool, policy: &str) -> Busy {
    match (in_call, policy) {
        (false, _) => Busy::Free,
        (true, "decline") => Busy::Decline,
        (true, _) => Busy::Ask,
    }
}

/// Shows the invitation (toast + ring), or lists it as missed (DND). It
/// never depends on the call engine: a stuck or failed call does not block
/// invitations (they come over the signaling connection).
pub fn show(main: HWND, invite: CallInvited, who: String) {
    let c = cfg();
    let in_call =
        !AGENT.load(std::sync::atomic::Ordering::Relaxed) && crate::call::snapshot().active;
    let who = match busy_action(in_call, &c.calls.busy_policy) {
        Busy::Free => who,
        Busy::Ask => format!("{who} \u{00b7} {}", tr(S::IncomingWhileInCall)),
        Busy::Decline => {
            tracing::info!("[calls] invite declined automatically (busy)");
            crate::call::command(crate::call::Cmd::Answer {
                call_id: invite.call_id,
                inviter: invite.from_id,
                accept: false,
                muted: false,
                camera: false,
            });
            record_missed(&who);
            return;
        }
    };
    if c.calls.do_not_disturb {
        tracing::info!("[calls] invite dropped (do not disturb): listed as missed");
        record_missed(&who);
        return;
    }
    // Another caller was still ringing: that call is listed as missed.
    let other = PENDING.with(|p| {
        p.borrow()
            .as_ref()
            .filter(|p| p.invite.call_id != invite.call_id)
            .map(|p| p.who.clone())
    });
    if let Some(w) = other {
        record_missed(&w);
    }
    close_all();
    let spec = Spec {
        class: "ArchDeskCallToast",
        title: tr(S::IncomingTitle),
        style: WS_POPUP,
        ex: WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        size: (360, 128),
        owner: std::ptr::null_mut(),
        drop_shadow: true,
        center: false,
    };
    let members = invite.members;
    let toast = host::create(
        &spec,
        Box::new(ToastView {
            who: who.clone(),
            members,
        }),
    );
    if !toast.is_null() {
        super::call_win::apply_capture_policy(toast);
    }
    if toast.is_null() {
        tracing::warn!("[calls] invite dropped (toast window failed)");
        return;
    }
    tracing::info!("[calls] invite shown (toast)");
    // The inviter's chip says "ringing" only now (1.13).
    crate::call::command(crate::call::Cmd::Ringing {
        call_id: invite.call_id.clone(),
        inviter: invite.from_id,
    });
    // Bottom-right of the work area.
    // SAFETY: plain queries / positioning of our window.
    unsafe {
        let mut wa = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut wa).cast(), 0);
        let mut r = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        GetWindowRect(toast, &mut r);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let m = 16;
        SetWindowPos(
            toast,
            HWND_TOPMOST,
            wa.right - w - m,
            wa.bottom - h - m,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        );
        ShowWindow(toast, SW_SHOWNOACTIVATE);
    }
    host::with(toast, |h, _| h.after(T_EXPIRE, RING_MS));
    PENDING.with(|p| {
        *p.borrow_mut() = Some(Pending {
            invite,
            who,
            main,
            toast,
            full: std::ptr::null_mut(),
            at: Instant::now(),
        });
    });
    if c.calls.ring {
        ring(true);
    }
    let _ = PENDING.with(|p| p.borrow().as_ref().map(|p| p.at));
}

pub fn demo_toast() -> ToastView {
    ToastView {
        who: crate::strings::demo_name("Anna Petrova").into(),
        members: 2,
    }
}

pub fn demo_full() -> FullView {
    FullView {
        who: crate::strings::demo_name("Anna Petrova").into(),
        id: "123 456 782".into(),
        names: vec![
            crate::strings::demo_name("Anna Petrova").into(),
            crate::strings::demo_name("Bob").into(),
        ],
        muted: false,
    }
}

#[cfg(test)]
mod answer_tests {
    use super::*;
    use std::time::Duration;

    /// `--answer-call` never hangs: no server -> error at once; no login in
    /// 8 s -> error with the reason; online but no join in 25 s -> error;
    /// joined -> nothing; Retry starts over.
    #[test]
    fn answer_call_watch() {
        let t0 = Instant::now();
        let mut w = AnswerWatch::new(t0);
        assert!(
            matches!(w.tick(t0, false), AnswerStep::Fail(_)),
            "no server URL"
        );
        let mut w = AnswerWatch::new(t0);
        w.on_net(false, Some("connection refused"));
        assert_eq!(w.tick(t0 + Duration::from_secs(7), true), AnswerStep::Wait);
        match w.tick(t0 + ANSWER_LOGIN, true) {
            AnswerStep::Fail(f) => assert!(f.contains("connection refused"), "{f}"),
            AnswerStep::Wait => panic!("must fail"),
        }
        assert_eq!(
            w.tick(t0 + ANSWER_LOGIN * 2, true),
            AnswerStep::Wait,
            "once"
        );
        w.restart(t0 + ANSWER_LOGIN * 2);
        w.on_net(true, None);
        assert_eq!(w.tick(t0 + ANSWER_LOGIN * 3, true), AnswerStep::Wait);
        assert!(matches!(
            w.tick(t0 + ANSWER_LOGIN * 2 + ANSWER_JOIN, true),
            AnswerStep::Fail(_)
        ));
        let mut w = AnswerWatch::new(t0);
        w.on_net(true, None);
        w.on_joined();
        assert_eq!(w.tick(t0 + ANSWER_ZOMBIE, true), AnswerStep::Wait);
    }
}

#[cfg(test)]
mod busy_tests {
    use super::{Busy, busy_action};

    /// Invitations while in / connecting to a call: toast (switch) or decline.
    #[test]
    fn busy_policy() {
        assert_eq!(busy_action(false, "decline"), Busy::Free);
        assert_eq!(busy_action(true, "ask"), Busy::Ask);
        assert_eq!(busy_action(true, ""), Busy::Ask);
        assert_eq!(busy_action(true, "decline"), Busy::Decline);
    }
}

#[cfg(test)]
mod spec_tests {
    #[test]
    fn answer_spec_round_trips() {
        let s = super::answer_spec(&[0xab, 0x01, 0xff], 123_456_782, true, false);
        assert_eq!(s, "ab01ff:123456782:1:0");
        assert_eq!(
            super::parse_answer_spec(&s),
            Some((vec![0xab, 1, 0xff], 123_456_782, true, false))
        );
        assert_eq!(super::parse_answer_spec("zz:1:0:0"), None);
        assert_eq!(super::parse_answer_spec("ab:x:0:0"), None);
        assert_eq!(super::parse_answer_spec(""), None);
    }
}
