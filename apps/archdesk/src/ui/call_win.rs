//! Call window (1.11): participant grid (1-4, grid or spotlight), speaking
//! rings, mute states, per-participant volume, invite from the address book,
//! mic toggle (Ctrl+M), stats overlay, fullscreen, leave. Separate from
//! remote-desktop session windows; both can run at once. It shows
//! [`crate::call::snapshot`] and repaints on `WM_APP_CALL`.

use std::cell::{Cell, RefCell};
use std::time::Instant;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, MenuItem, Spec, View};
use super::icons::Icon;
use super::layout::{Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Ui};
use super::theme::{gap, icon, radius, size, sp, ts};
use crate::call::{self, Cmd, KeyState, Snapshot, Tile};
use crate::strings::{S, tr, trf};

const MIC: Id = 1;
const CAMERA: Id = 2;
const SCREEN: Id = 3;
const INVITE: Id = 4;
const LAYOUT: Id = 5;
const STATS: Id = 6;
const FULL: Id = 7;
const LEAVE: Id = 8;
const COPY_CODE: Id = 9;
const TILE: Id = 100;
const STOP_SHARE: Id = 10;
const PIP: Id = 11;
const PIP_TOGGLE: Id = 12;
const RETRY: Id = 13;
const CANCEL: Id = 14;
/// "Audio settings": microphone / speakers popup (`call_devices`).
pub const DEVICES: Id = 20;
const T_CLOCK: u32 = 1;

const MENU_VOL: u32 = 10;
const MENU_KICK: u32 = 20;
const MENU_SPOT: u32 = 21;
const MENU_MUTE_ME: u32 = 30;
const MENU_VIDEO_ME: u32 = 31;
const MENU_RESET: u32 = 32;
const MENU_H_MUTE: u32 = 40;
const MENU_H_HARD: u32 = 41;
const MENU_H_ALLOW: u32 = 42;
const MENU_H_CAM: u32 = 43;
const MENU_H_SCREEN: u32 = 44;
const MENU_H_HOST: u32 = 45;
const MENU_H_BAN: u32 = 46;
/// Participants panel (Discord-like): toggle and its controls.
const PEOPLE: Id = 15;
const P_DEAFEN: Id = 16;
const P_MUTE_OTHERS: Id = 17;
const P_MUTE_ALL: Id = 18;
const P_LOCK: Id = 19;
const P_SLIDER: Id = 300;
const P_MUTE: Id = 310;
const P_MORE: Id = 320;
/// Hover overlay of a tile: "more" (same menu as a right click).
const TILE_MORE: Id = 330;
const VOLUMES: [u32; 6] = [200, 150, 100, 75, 50, 25];

thread_local! {
    static WIN: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    /// Address-book contacts offered by Invite: (name, device id, online).
    static CONTACTS: RefCell<Vec<(String, u32, bool)>> = const { RefCell::new(Vec::new()) };
}

pub struct CallWin {
    pub snap: Snapshot,
    pub stats: bool,
    pub spotlight: Option<u8>,
    pub full: bool,
    /// Participants panel open.
    pub people: bool,
    /// Sharer's preview: corner 0..3 (top-left clockwise), hidden.
    pip_corner: u8,
    pip_hidden: bool,
    /// WDA_EXCLUDEFROMCAPTURE applied (whole-screen share).
    excluded: bool,
    now: Instant,
    /// Snapshots: pictures instead of the live call (sender 0 = own preview).
    demo_frames: Option<std::collections::HashMap<u8, crate::call_video::VideoFrame>>,
}

impl CallWin {
    pub fn new(snap: Snapshot) -> CallWin {
        CallWin {
            snap,
            stats: false,
            spotlight: None,
            full: false,
            people: false,
            pip_corner: 2,
            pip_hidden: false,
            excluded: false,
            now: Instant::now(),
            demo_frames: None,
        }
    }
}

/// Opens (or brings back) the call window.
pub fn open(owner: HWND, contacts: Vec<(String, u32, bool)>) {
    CONTACTS.with(|c| *c.borrow_mut() = contacts);
    let existing = WIN.with(Cell::get);
    if !existing.is_null() {
        // SAFETY: our window.
        unsafe {
            ShowWindow(existing, SW_SHOW);
            SetForegroundWindow(existing);
        }
        return;
    }
    let spec = Spec {
        class: "ArchDeskCall",
        title: tr(S::CallTitle),
        style: WS_OVERLAPPEDWINDOW,
        ex: 0,
        size: (880, 600),
        owner,
        drop_shadow: false,
        center: true,
    };
    let hwnd = host::create(&spec, Box::new(CallWin::new(call::snapshot())));
    if hwnd.is_null() {
        return;
    }
    WIN.with(|w| w.set(hwnd));
    apply_capture_policy(hwnd);
    call::listen(1, hwnd as isize);
    // SAFETY: our window.
    unsafe { ShowWindow(hwnd, SW_SHOW) };
}

/// `[security] hide_call_windows` (set at start / when Settings change).
static HIDE_CALL_WINDOWS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_hide_call_windows(on: bool) {
    HIDE_CALL_WINDOWS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Display affinity of a call-related window: WDA_NONE (captured, the
/// default), WDA_EXCLUDEFROMCAPTURE (0x11) only for the call window during
/// a whole-screen share, or for every call window with the option on.
pub fn capture_affinity(call_window_sharing_full_screen: bool, hide_option: bool) -> u32 {
    if call_window_sharing_full_screen || hide_option {
        0x11
    } else {
        0
    }
}

/// Applies [`capture_affinity`] to a call-related window (not the call
/// window's share state: that one calls it with its own flag).
pub fn apply_capture_policy(hwnd: HWND) {
    let a = capture_affinity(
        false,
        HIDE_CALL_WINDOWS.load(std::sync::atomic::Ordering::Relaxed),
    );
    if a != 0 {
        // SAFETY: our window.
        unsafe { SetWindowDisplayAffinity(hwnd, a) };
    }
}

fn initials(name: &str, id: u32) -> String {
    let i: String = name
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if i.is_empty() {
        format!("{}", id % 100)
    } else {
        i
    }
}

fn fmt_dur(s: u64) -> String {
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// Tile rectangles for `n` participants in `r` (grid; spotlight = first big).
/// `unit`: grid step in pixels (sizes snap down to it).
pub fn layout(r: Rect, n: usize, g: i32, spotlight: bool, unit: i32) -> Vec<Rect> {
    let n = n.clamp(1, 4);
    let u = unit.max(1);
    let snap = |v: i32| v / u * u;
    if spotlight && n > 1 {
        let strip = snap((r.h / 5).max(g * 8));
        let big = Rect::new(r.x, r.y, r.w, snap(r.h - strip - g));
        let k = (n - 1) as i32;
        let w = snap((r.w - (k - 1) * g) / k);
        let mut v = vec![big];
        for i in 0..k {
            v.push(Rect::new(r.x + i * (w + g), big.bottom() + g, w, strip));
        }
        return v;
    }
    let (cols, rows) = match n {
        1 => (1, 1),
        2 => (2, 1),
        _ => (2, 2),
    };
    let w = snap((r.w - (cols - 1) * g) / cols);
    let h = snap((r.h - (rows - 1) * g) / rows);
    (0..n as i32)
        .map(|i| Rect::new(r.x + (i % cols) * (w + g), r.y + (i / cols) * (h + g), w, h))
        .collect()
}

impl CallWin {
    /// Me first, then the others in sender order.
    fn tiles(&self) -> Vec<Tile> {
        let mut v = vec![Tile {
            sender: self.snap.me,
            name: tr(S::CallYou).into(),
            muted: self.snap.muted,
            camera: self.snap.camera,
            speaking: self.snap.speaking,
            volume: 100,
            ..Tile::default()
        }];
        let mut others = self.snap.tiles.clone();
        others.sort_by_key(|t| t.sender);
        if let Some(s) = self.spotlight
            && let Some(i) = others.iter().position(|t| t.sender == s)
        {
            let t = others.remove(i);
            v.insert(0, t);
        }
        v.extend(others);
        // Shared screens come first, as their own (big) tiles.
        let screens: Vec<Tile> = self
            .snap
            .tiles
            .iter()
            .filter(|t| t.screen)
            .map(|t| Tile {
                name: trf(
                    S::CallScreenOf,
                    &[&if t.name.is_empty() {
                        t.device_id.to_string()
                    } else {
                        t.name.clone()
                    }],
                ),
                camera: true,
                muted: false,
                speaking: false,
                volume: 100,
                ..t.clone()
            })
            .collect();
        let mut all = screens;
        all.extend(v);
        all.truncate(4);
        all
    }

    /// The picture for a tile: own preview or that participant's video.
    fn frame_of(
        &self,
        sender: u8,
        me: bool,
        camera: bool,
        screen: bool,
    ) -> Option<crate::call_video::VideoFrame> {
        if !camera {
            return None;
        }
        match &self.demo_frames {
            Some(d) => d
                .get(&if screen {
                    sender + 16
                } else if me {
                    0
                } else {
                    sender
                })
                .cloned(),
            None if screen => call::screen(sender),
            None if me => call::preview(),
            None => call::frame(sender),
        }
    }

    /// The Participants panel: everyone with name, ID, host badge, speaking,
    /// mic / camera / screen, connection; my personal volume (0-200 %) and
    /// mute-for-me per person; deafen / mute everyone else for me; host
    /// controls (mute all, lock) for the host only.
    fn draw_people(&self, ui: &mut Ui, r: Rect) {
        let p = ui.th.p;
        let rad = ui.px(radius::MD);
        ui.fill(r, p.surface, rad);
        ui.stroke(r, p.border, rad);
        let inner = r.inset(ui.px(gap::INLINE));
        let ch = ui.px(size::SMALL);
        let g = ui.px(gap::TIGHT);
        let mut y = inner.y;
        let title = trf(S::CallPeopleN, &[&(self.snap.tiles.len() + 1).to_string()]);
        ui.text(
            inner.with_h(ui.line(ts::BODY_STRONG)),
            &title,
            ts::BODY_STRONG,
            p.text,
            Align::Left,
        );
        y += ui.line(ts::BODY_STRONG) + g;
        // Personal: deafen, mute everyone else for me.
        let mut row = Row::new(Rect::new(inner.x, y, inner.w, ch), g);
        let dl = tr(if self.snap.deafened {
            S::CallUndeafen
        } else {
            S::CallDeafen
        });
        let dw = ui.button_w(dl, None, ts::CAPTION_STRONG);
        ui.button(
            P_DEAFEN,
            row.left_item(dw, ch),
            dl,
            if self.snap.deafened {
                Btn::DangerSoft
            } else {
                Btn::Secondary
            },
            None,
            ts::CAPTION_STRONG,
            true,
        );
        ui.tip(P_DEAFEN, tr(S::TipCallDeafen));
        let ml = tr(S::CallMuteOthersForMe);
        let mw = ui.button_w(ml, None, ts::CAPTION_STRONG).min(row.rest.w);
        ui.button(
            P_MUTE_OTHERS,
            row.left_item(mw, ch),
            ml,
            Btn::Secondary,
            None,
            ts::CAPTION_STRONG,
            true,
        );
        ui.tip(P_MUTE_OTHERS, tr(S::TipCallMuteOthersForMe));
        y += ch + g;
        // Host: mute everyone, lock the call.
        if self.snap.am_host {
            let mut row = Row::new(Rect::new(inner.x, y, inner.w, ch), g);
            let al = tr(S::CallMuteAll);
            let aw = ui.button_w(al, None, ts::CAPTION_STRONG);
            ui.button(
                P_MUTE_ALL,
                row.left_item(aw, ch),
                al,
                Btn::Secondary,
                None,
                ts::CAPTION_STRONG,
                true,
            );
            ui.tip(P_MUTE_ALL, tr(S::TipCallMuteAll));
            let ll = tr(if self.snap.locked {
                S::CallUnlock
            } else {
                S::CallLock
            });
            let lw = ui.button_w(ll, None, ts::CAPTION_STRONG).min(row.rest.w);
            ui.button(
                P_LOCK,
                row.left_item(lw, ch),
                ll,
                if self.snap.locked {
                    Btn::Primary
                } else {
                    Btn::Secondary
                },
                None,
                ts::CAPTION_STRONG,
                true,
            );
            ui.tip(P_LOCK, tr(S::TipCallLock));
            y += ch + g;
        }
        ui.hline(inner.x, y, inner.w, p.divider);
        y += g;
        // One block per person: name line, state line, volume row.
        let line = ui.line(ts::SMALL);
        for t in &self.snap.tiles {
            if y + line * 2 + ch > inner.bottom() {
                break;
            }
            let mut name = t.name.clone();
            if t.host {
                name = format!("{name} \u{00b7} {}", tr(S::CallHost));
            }
            let nr = Rect::new(inner.x, y, inner.w, line);
            if t.speaking {
                let d = ui.px(sp::S8);
                ui.dot(nr.x + d / 2, nr.cy(), d, p.success);
            }
            let tx = nr.pad(ui.px(sp::S12), 0, 0, 0);
            ui.text_clip(tx, &name, ts::SMALL_STRONG, p.text, Align::Left);
            y += line;
            let mut state = super::main_win::format_id(&t.device_id.to_string());
            for (on, s) in [
                (t.muted && t.hard_muted, S::CallStateMicOffHost),
                (t.muted && !t.hard_muted, S::CallStateMicOff),
                (t.camera, S::CallStateCamera),
                (t.screen, S::CallStateScreen),
            ] {
                if on {
                    state.push_str(" \u{00b7} ");
                    state.push_str(tr(s));
                }
            }
            if t.loss_pct > 0.0 {
                state.push_str(&format!(" \u{00b7} {:.0}%", t.loss_pct));
            }
            ui.text_clip(
                Rect::new(tx.x, y, tx.w, line),
                &state,
                ts::CAPTION,
                p.text4,
                Align::Left,
            );
            y += line + g;
            // Volume (personal), mute for me, more.
            let ib = ch;
            let mut row = Row::new(Rect::new(inner.x, y, inner.w, ch), g);
            let more = row.right_item(ib, ib);
            ui.icon_button(
                P_MORE + Id::from(t.sender),
                more,
                Icon::Chevron,
                Btn::Ghost,
                true,
                Some(tr(S::TipCallPersonMore)),
                0.0,
            );
            let mute = row.right_item(ib, ib);
            ui.icon_button(
                P_MUTE + Id::from(t.sender),
                mute,
                if t.personal.muted {
                    Icon::SpeakerOff
                } else {
                    Icon::Speaker
                },
                if t.personal.muted {
                    Btn::DangerSoft
                } else {
                    Btn::Ghost
                },
                true,
                Some(tr(S::TipCallMuteForMe)),
                0.0,
            );
            let vt = format!("{}%", t.personal.volume);
            let vw = ui.grid_up(ui.text_w("200%", ts::CAPTION));
            ui.text_mid(
                row.right_item(vw, ch),
                &vt,
                ts::CAPTION,
                p.text4,
                Align::Right,
            );
            ui.slider(
                P_SLIDER + Id::from(t.sender),
                row.rest,
                t.personal.volume as f32 / 200.0,
                !t.personal.muted,
            );
            ui.tip(P_SLIDER + Id::from(t.sender), tr(S::TipCallVolume));
            y += ch + ui.px(gap::INLINE);
        }
    }

    /// Right click / "more" on a person: my personal settings, spotlight and
    /// (for the host) moderation.
    fn person_menu(&mut self, h: &mut Host, s: u8, x: i32, y: i32) {
        use archdesk_proto::calls as cw;
        let Some(t) = self.snap.tiles.iter().find(|t| t.sender == s).cloned() else {
            return;
        };
        let p = t.personal;
        let mut items: Vec<MenuItem> = VOLUMES
            .iter()
            .enumerate()
            .map(|(i, v)| {
                MenuItem::new(MENU_VOL + i as u32, trf(S::CallVolumeN, &[&v.to_string()]))
                    .check(p.volume == *v)
            })
            .collect();
        items.push(MenuItem::new(MENU_MUTE_ME, tr(S::CallMuteForMe)).check(p.muted));
        items.push(MenuItem::new(MENU_VIDEO_ME, tr(S::CallVideoOffForMe)).check(p.video_off));
        items.push(MenuItem::new(MENU_RESET, tr(S::CallResetPerson)));
        items.push(MenuItem::sep());
        items.push(MenuItem::new(MENU_SPOT, tr(S::CallSpotlight)).check(self.spotlight == Some(s)));
        if self.snap.am_host {
            items.push(MenuItem::sep());
            items.push(MenuItem::new(MENU_H_MUTE, tr(S::CallHostMute)));
            items.push(MenuItem::new(MENU_H_HARD, tr(S::CallHostHardMute)));
            if t.hard_muted {
                items.push(MenuItem::new(MENU_H_ALLOW, tr(S::CallHostAllowUnmute)));
            }
            items.push(MenuItem::new(MENU_H_CAM, tr(S::CallHostCameraOff)).enable(t.camera));
            items.push(MenuItem::new(MENU_H_SCREEN, tr(S::CallHostStopShare)).enable(t.screen));
            items.push(MenuItem::new(MENU_H_HOST, tr(S::CallHostMakeHost)));
            items.push(MenuItem::new(MENU_KICK, tr(S::CallRemove)));
            items.push(MenuItem::new(MENU_H_BAN, tr(S::CallHostBan)));
        }
        let moderate = |action: u32, hard: bool| {
            call::command(Cmd::Moderate {
                action,
                target: s,
                hard,
            });
        };
        match host::popup_menu(h.hwnd, &items, x, y) {
            Some(c) if (MENU_VOL..MENU_VOL + VOLUMES.len() as u32).contains(&c) => {
                let v = VOLUMES[(c - MENU_VOL) as usize];
                call::command(Cmd::Personal(
                    s,
                    crate::call_people::Personal { volume: v, ..p },
                ));
            }
            Some(MENU_MUTE_ME) => call::command(Cmd::Personal(
                s,
                crate::call_people::Personal {
                    muted: !p.muted,
                    ..p
                },
            )),
            Some(MENU_VIDEO_ME) => call::command(Cmd::Personal(
                s,
                crate::call_people::Personal {
                    video_off: !p.video_off,
                    ..p
                },
            )),
            Some(MENU_RESET) => call::command(Cmd::ResetPersonal(s)),
            Some(MENU_SPOT) => {
                self.spotlight = if self.spotlight == Some(s) {
                    None
                } else {
                    Some(s)
                };
                h.invalidate();
            }
            Some(MENU_H_MUTE) => moderate(cw::MOD_MUTE, false),
            Some(MENU_H_HARD) => moderate(cw::MOD_MUTE, true),
            Some(MENU_H_ALLOW) => moderate(cw::MOD_ALLOW_UNMUTE, false),
            Some(MENU_H_CAM) => moderate(cw::MOD_CAMERA_OFF, false),
            Some(MENU_H_SCREEN) => moderate(cw::MOD_STOP_SCREEN, false),
            Some(MENU_H_HOST) => moderate(cw::MOD_MAKE_HOST, false),
            Some(MENU_KICK) if crate::ui::dialog::confirm(h.hwnd, tr(S::CallRemoveAsk)) => {
                moderate(cw::MOD_KICK, false)
            }
            Some(MENU_H_BAN) if crate::ui::dialog::confirm(h.hwnd, tr(S::CallBanAsk)) => {
                moderate(cw::MOD_BAN, false)
            }
            _ => {}
        }
    }

    fn draw_tile(&self, ui: &mut Ui, r: Rect, t: &Tile, me: bool, screen: bool) {
        let p = ui.th.p;
        let rad = ui.px(radius::LG);
        let id = TILE + Id::from(t.sender);
        ui.fill(r, if ui.th.dark { p.sunken } else { p.surface }, rad);
        let video = self.frame_of(t.sender, me, t.camera, screen);
        if let Some(f) = &video {
            let mut ir = r.inset(ui.s.hair());
            if screen {
                // A screen is shown whole (letterboxed), never cropped.
                let s = (ir.w as f32 / f.w as f32).min(ir.h as f32 / f.h as f32);
                let (w, h) = ((f.w as f32 * s) as i32, (f.h as f32 * s) as i32);
                ir = ir.center(w, h);
                ui.fill(r.inset(ui.s.hair()), super::theme::hexa(0, 1.0), rad);
            }
            ui.clip(ir);
            ui.image(ir, f.w, f.h, std::sync::Arc::clone(&f.px));
            ui.unclip();
        }
        ui.stroke(r, p.border, rad);
        if t.speaking && !t.muted {
            ui.push(crate::ui::scene::Prim::Stroke {
                r,
                c: p.accent,
                rad,
                w: ui.px(2),
            });
        }
        let lh0 = ui.line(ts::BODY_STRONG);
        let a = ui
            .px(size::AVATAR_LG)
            .max(r.h.min(r.w) / 4)
            .min(r.h - 2 * (lh0 + ui.px(gap::CONTROL_X)));
        if video.is_none() && a >= ui.px(size::AVATAR) {
            let av = r.pad(0, 0, 0, lh0).center(a, a);
            ui.avatar(
                av,
                &initials(&t.name, t.device_id),
                p.accent.mix(p.surface, 0.25),
            );
        }
        let pad = ui.px(gap::CONTROL_X);
        let lh = ui.line(ts::BODY_STRONG);
        let name_r = Rect::new(r.x + pad, r.bottom() - pad - lh, r.w - 2 * pad, lh);
        if video.is_some() {
            // Readable name over the picture.
            let stats_h = if self.stats && !me {
                ui.line(ts::CAPTION)
            } else {
                0
            };
            let band = Rect::new(
                r.x + ui.s.hair(),
                name_r.y - ui.px(gap::TIGHT) - stats_h,
                r.w - 2 * ui.s.hair(),
                r.bottom() - name_r.y + ui.px(gap::TIGHT) + stats_h - ui.s.hair(),
            );
            ui.fill(band, super::theme::hexa(0, 0.45), 0);
        }
        let name_c = if video.is_some() {
            super::theme::Color::WHITE
        } else {
            p.text
        };
        let label = if me || t.device_id == 0 {
            t.name.clone()
        } else if t.name.is_empty() {
            super::main_win::format_id(&t.device_id.to_string())
        } else {
            format!(
                "{} \u{00b7} {}",
                t.name,
                super::main_win::format_id(&t.device_id.to_string())
            )
        };
        ui.text_clip(name_r, &label, ts::BODY_STRONG, name_c, Align::Left);
        let isz = ui.px(icon::M);
        let ir = Rect::new(r.right() - pad - isz, r.y + pad, isz, isz);
        if t.muted {
            ui.icon(ir, Icon::MicOff, p.danger);
        } else if !me && t.volume < 100 {
            ui.text_clip(
                Rect::new(r.x + pad, r.y + pad, r.w - 2 * pad, ui.line(ts::CAPTION)),
                &format!("{} %", t.volume),
                ts::CAPTION,
                p.text4,
                Align::Right,
            );
        }
        if t.key == KeyState::Changed {
            let br = Rect::new(
                r.x + pad,
                r.y + pad,
                r.w - 2 * pad - isz,
                ui.line(ts::CAPTION_STRONG),
            );
            ui.text_clip(
                br,
                tr(S::CallKeyChanged),
                ts::CAPTION_STRONG,
                p.danger,
                Align::Left,
            );
        }
        if self.stats && !me {
            let sr = Rect::new(
                r.x + pad,
                name_r.y - ui.line(ts::CAPTION),
                r.w - 2 * pad,
                ui.line(ts::CAPTION),
            );
            ui.text_clip(
                sr,
                &trf(
                    S::CallStatsLine,
                    &[
                        &format!("{:.1}", t.loss_pct),
                        &t.kbps.to_string(),
                        &t.target_ms.to_string(),
                    ],
                ),
                ts::CAPTION,
                if video.is_some() {
                    super::theme::Color::WHITE.alpha(0.8)
                } else {
                    p.text4
                },
                Align::Left,
            );
        }
        if !me {
            ui.hit_tip(id, r, HitKind::Area, true, Some(tr(S::TipCallTile)));
            // Hover overlay (others only): my volume and the person menu.
            let more = TILE_MORE + Id::from(t.sender);
            if !me && !screen && (ui.hovered(id) || ui.hovered(more)) {
                let b = ui.px(size::SMALL);
                let m = ui.px(gap::INLINE);
                let br = Rect::new(r.right() - b - m, r.y + m, b, b);
                ui.icon_button(
                    more,
                    br,
                    Icon::Chevron,
                    Btn::Secondary,
                    true,
                    Some(tr(S::TipCallPersonMore)),
                    0.0,
                );
                if t.personal.volume != 100 || t.personal.muted {
                    let txt = if t.personal.muted {
                        tr(S::CallMutedForMe).to_owned()
                    } else {
                        format!("{}%", t.personal.volume)
                    };
                    let w = ui.grid_up(ui.text_w(&txt, ts::CAPTION) + 2 * m);
                    let vr = Rect::new(br.x - w - m, br.y, w, b);
                    ui.fill(vr, p.control, ui.px(radius::FULL));
                    ui.text_mid(vr, &txt, ts::CAPTION, p.text, Align::Center);
                }
            }
        }
    }
}

impl View for CallWin {
    fn title(&self) -> Option<String> {
        Some(if self.snap.code.is_empty() {
            tr(S::CallTitle).into()
        } else {
            format!("{} \u{2014} {}", tr(S::CallTitle), self.snap.code)
        })
    }

    fn min_size(&self) -> (i32, i32) {
        (480, 360)
    }

    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        self.now = ui.now;
        let (w, h) = (ui.w, ui.h);
        let pad = ui.px(gap::WINDOW);
        let full = Rect::new(0, 0, w, h);
        let inner = full.inset(pad);
        // Header: code, node / RTT, duration.
        let hh = ui.px(size::COMPACT);
        let head = inner.with_h(hh);
        let mut row = Row::new(head, ui.px(gap::INLINE));
        use crate::call_stage::Stage;
        let failed = matches!(self.snap.stage, Stage::Failed(_));
        let code = if self.snap.code.is_empty() {
            // The current stage while connecting (never an endless spinner).
            match &self.snap.stage {
                Stage::Idle => tr(S::CallConnecting).to_owned(),
                s => crate::call_stage::stage_text(s),
            }
        } else {
            trf(S::CallCodeN, &[&self.snap.code])
        };
        let cw = ui.grid_up(ui.text_w(&code, ts::BODY_STRONG));
        ui.text_mid(row.left(cw), &code, ts::BODY_STRONG, p.text, Align::Left);
        if !self.snap.code.is_empty() {
            let ib = ui.px(size::COMPACT);
            ui.icon_button(
                COPY_CODE,
                row.left_item(ib, ib),
                Icon::Copy,
                Btn::Ghost,
                true,
                Some(tr(S::TipCallCopyCode)),
                0.0,
            );
        }
        let dur = self
            .snap
            .since
            .map(|s| fmt_dur(self.now.saturating_duration_since(s).as_secs()))
            .unwrap_or_default();
        let info = match self.snap.rtt_ms {
            _ if self.snap.direct => format!("P2P \u{00b7} {dur}"),
            Some(r) if !self.snap.node.is_empty() => {
                format!("{} \u{00b7} {r} ms \u{00b7} {dur}", self.snap.node)
            }
            _ => dur,
        };
        let iw = ui.grid_up(ui.text_w(&info, ts::SMALL));
        ui.text_mid(row.right(iw), &info, ts::SMALL, p.text4, Align::Right);
        // Note line (problems, declined invitations); joined but still
        // connecting media: the stage.
        let mut top = head.bottom() + ui.px(gap::INLINE);
        let stage_note = (!self.snap.code.is_empty()
            && !matches!(self.snap.stage, Stage::Live | Stage::Idle))
        .then(|| crate::call_stage::stage_text(&self.snap.stage));
        if let Some(n) = stage_note.filter(|_| self.snap.note.is_empty()) {
            let nr = Rect::new(inner.x, top, inner.w, ui.line(ts::SMALL));
            let c = if failed { p.danger } else { p.text4 };
            ui.text_clip(nr, &n, ts::SMALL, c, Align::Left);
            top = nr.bottom() + ui.px(gap::INLINE);
        }
        if !self.snap.note.is_empty() {
            let nr = Rect::new(inner.x, top, inner.w, ui.line(ts::SMALL));
            ui.text_clip(nr, &self.snap.note, ts::SMALL, p.warning, Align::Left);
            top = nr.bottom() + ui.px(gap::INLINE);
        }
        // No echo cancellation (the Voice Capture DSP did not open): visible.
        if self.snap.aec_off {
            let nr = Rect::new(inner.x, top, inner.w, ui.line(ts::SMALL));
            ui.text_clip(
                nr,
                tr(S::CallAecUnavailable),
                ts::SMALL,
                p.warning,
                Align::Left,
            );
            top = nr.bottom() + ui.px(gap::INLINE);
        }
        // Sharing bar: what is sent, its state, preview toggle, Stop.
        if self.snap.screen {
            let sh = ui.px(size::DEFAULT);
            let sr = Rect::new(inner.x, top, inner.w, sh);
            let rad = ui.px(radius::MD);
            ui.fill(sr, p.accent_soft, rad);
            ui.stroke(sr, p.accent_soft_border, rad);
            let mut row = Row::new(
                sr.pad(ui.px(gap::CONTROL_X), 0, ui.px(gap::TIGHT), 0),
                ui.px(gap::INLINE),
            );
            let sl = tr(S::ShareStop);
            let sw = ui.button_w(sl, None, ts::SMALL_STRONG);
            ui.button(
                STOP_SHARE,
                row.right_item(sw, ui.px(size::SMALL)),
                sl,
                Btn::Danger,
                None,
                ts::SMALL_STRONG,
                true,
            );
            let ib = ui.px(size::SMALL);
            ui.icon_button(
                PIP_TOGGLE,
                row.right_item(ib, ib),
                Icon::Eye,
                if self.pip_hidden {
                    Btn::Ghost
                } else {
                    Btn::Secondary
                },
                true,
                Some(tr(S::TipSharePreview)),
                0.0,
            );
            let mut text = trf(S::SharingN, &[&self.snap.share_title]);
            if !self.snap.share_note.is_empty() {
                text = format!("{text} \u{00b7} {}", self.snap.share_note);
            }
            ui.text_mid_clip(row.rest, &text, ts::SMALL_STRONG, p.text, Align::Left);
            top = sr.bottom() + ui.px(gap::INLINE);
        }
        // Failed to connect: the reason, Retry / Cancel (no endless spinner).
        if failed {
            let rl = tr(S::CallRetry);
            let cl = tr(S::CallCancel);
            let bh = ui.px(size::DEFAULT);
            let rw = ui.button_w(rl, None, ts::SMALL_STRONG);
            let cw = ui.button_w(cl, None, ts::SMALL_STRONG);
            let gg = ui.px(gap::INLINE);
            let y = top + ui.px(gap::FIELD);
            let x = inner.cx() - (rw + gg + cw) / 2;
            ui.button(
                RETRY,
                Rect::new(x, y, rw, bh),
                rl,
                Btn::Primary,
                None,
                ts::SMALL_STRONG,
                true,
            );
            ui.button(
                CANCEL,
                Rect::new(x + rw + gg, y, cw, bh),
                cl,
                Btn::Secondary,
                None,
                ts::SMALL_STRONG,
                true,
            );
            ui.tip(RETRY, tr(S::TipCallRetry));
            ui.tip(CANCEL, tr(S::TipCallLeave));
            top = y + bh + ui.px(gap::FIELD);
        }
        // Controls bar.
        let bh = ui.px(size::PILL);
        let bar = Rect::new(inner.x, inner.bottom() - bh, inner.w, bh);
        // Participants panel on the right (when open).
        let pw = if self.people { ui.px(sp::S48) * 6 } else { 0 };
        let grid_w = inner.w
            - if self.people {
                pw + ui.px(gap::FIELD)
            } else {
                0
            };
        let grid = Rect::new(inner.x, top, grid_w, bar.y - ui.px(gap::FIELD) - top);
        if self.people {
            let pr = Rect::new(grid.right() + ui.px(gap::FIELD), top, pw, grid.h);
            self.draw_people(ui, pr);
        }
        let tiles = self.tiles();
        let screens = self
            .snap
            .tiles
            .iter()
            .filter(|t| t.screen)
            .count()
            .min(tiles.len());
        let rects = layout(
            grid,
            tiles.len(),
            ui.px(gap::INLINE),
            self.spotlight.is_some() || screens > 0,
            ui.px(sp::S4),
        );
        for (i, (t, r)) in tiles.iter().zip(rects).enumerate() {
            let screen = i < screens;
            let me = !screen && t.sender == self.snap.me;
            self.draw_tile(ui, r, t, me, screen);
        }
        // Invitation states (not yet joined) as chips above the controls.
        let pending: Vec<&call::InviteRow> = self
            .snap
            .invites
            .iter()
            .filter(|r| r.state != call::InviteState::Joined)
            .collect();
        if !pending.is_empty() {
            let ch = ui.px(size::SMALL);
            let mut x = grid.x;
            let y = bar.y - ui.px(gap::INLINE) - ch;
            for r in pending.iter().take(6) {
                let (s, c) = match r.state {
                    call::InviteState::Invited => (S::InviteInvited, p.text4),
                    call::InviteState::Ringing => (S::InviteRinging, p.accent),
                    call::InviteState::Declined => (S::InviteDeclined, p.danger),
                    call::InviteState::Offline => (S::InviteOffline, p.text5),
                    call::InviteState::Missed => (S::InviteMissed, p.warning),
                    call::InviteState::NoApp => (S::InviteNoApp, p.warning),
                    call::InviteState::Joined => (S::InviteRinging, p.accent),
                };
                let text = format!("{} \u{00b7} {}", r.name, tr(s));
                let w = ui.grid_up(ui.text_w(&text, ts::CAPTION) + 2 * ui.px(gap::INLINE));
                let cr = Rect::new(x, y, w, ch);
                ui.fill(cr, p.control, ui.px(radius::FULL));
                ui.text_mid(cr, &text, ts::CAPTION, c, Align::Center);
                x += w + ui.px(gap::TIGHT);
            }
        }
        // Picture-in-picture: what this PC sends (sharer's preview).
        if self.snap.screen && !self.pip_hidden {
            let pw = ui.px(sp::S48) * 5;
            let ph = pw * 9 / 16 / ui.px(4) * ui.px(4);
            let m = ui.px(gap::INLINE);
            let (x, y) = match self.pip_corner {
                0 => (grid.x + m, grid.y + m),
                1 => (grid.right() - pw - m, grid.y + m),
                2 => (grid.right() - pw - m, grid.bottom() - ph - m),
                _ => (grid.x + m, grid.bottom() - ph - m),
            };
            let pr = Rect::new(x, y, pw, ph);
            let rad = ui.px(radius::MD);
            ui.fill(pr, super::theme::hexa(0, 1.0), rad);
            let preview = match &self.demo_frames {
                Some(d) => d.get(&250).cloned(),
                None => call::share_preview(),
            };
            if let Some(f) = preview {
                let s = (pr.w as f32 / f.w as f32).min(pr.h as f32 / f.h as f32);
                let ir = pr.center((f.w as f32 * s) as i32, (f.h as f32 * s) as i32);
                ui.image(ir, f.w, f.h, std::sync::Arc::clone(&f.px));
            }
            ui.stroke(pr, p.accent, rad);
            ui.hit_tip(PIP, pr, HitKind::Button, true, Some(tr(S::TipSharePreview)));
        }
        let b = ui.px(size::LARGE);
        let g = ui.px(gap::INLINE);
        // Media buttons need the media path; invite needs the call (joined).
        let media =
            self.snap.joined && matches!(self.snap.stage, Stage::Keys | Stage::Live | Stage::Idle);
        let buttons: [(Id, Icon, Btn, bool, S); 10] = [
            (
                MIC,
                if self.snap.muted {
                    Icon::MicOff
                } else {
                    Icon::Mic
                },
                if self.snap.muted {
                    Btn::DangerSoft
                } else {
                    Btn::Secondary
                },
                media,
                if self.snap.muted {
                    S::TipCallUnmute
                } else {
                    S::TipCallMute
                },
            ),
            (
                DEVICES,
                Icon::Speaker,
                Btn::Secondary,
                media,
                S::TipCallAudioDevices,
            ),
            (
                CAMERA,
                Icon::Camera,
                if self.snap.camera {
                    Btn::Primary
                } else {
                    Btn::Secondary
                },
                media,
                S::TipCallCamera,
            ),
            (
                SCREEN,
                Icon::Monitor,
                if self.snap.screen {
                    Btn::Primary
                } else {
                    Btn::Secondary
                },
                media,
                S::TipCallScreen,
            ),
            (
                INVITE,
                Icon::Plus,
                Btn::Secondary,
                self.snap.joined,
                S::TipCallInvite,
            ),
            (
                LAYOUT,
                Icon::Rows,
                Btn::Secondary,
                self.snap.tiles.len() > 1,
                S::TipCallLayout,
            ),
            (
                STATS,
                Icon::Chart,
                if self.stats {
                    Btn::Primary
                } else {
                    Btn::Secondary
                },
                true,
                S::TipCallStats,
            ),
            (
                PEOPLE,
                Icon::Person,
                if self.people {
                    Btn::Primary
                } else {
                    Btn::Secondary
                },
                true,
                S::TipCallPeople,
            ),
            (FULL, Icon::Fullscreen, Btn::Secondary, true, S::TipCallFull),
            (LEAVE, Icon::Disconnect, Btn::Danger, true, S::TipCallLeave),
        ];
        let total = buttons.len() as i32 * b + (buttons.len() as i32 - 1) * g;
        let mut x = bar.cx() - total / 2;
        for (id, ic, kind, en, tip) in buttons {
            let r = Rect::new(x, bar.cy() - b / 2, b, b);
            ui.icon_button(id, r, ic, kind, en, Some(tr(tip)), 0.0);
            x += b + g;
        }
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::App(m) if m == call::WM_APP_CALL => {
                self.snap = call::snapshot();
                // A whole-screen share must not capture this window (mirror
                // tunnel); only then, only for this window.
                let want = capture_affinity(
                    self.snap.screen && self.snap.share_screen,
                    HIDE_CALL_WINDOWS.load(std::sync::atomic::Ordering::Relaxed),
                ) != 0;
                if want != self.excluded {
                    self.excluded = want;
                    // SAFETY: our window; WDA_EXCLUDEFROMCAPTURE (0x11) / WDA_NONE.
                    unsafe { SetWindowDisplayAffinity(h.hwnd, if want { 0x11 } else { 0 }) };
                }
                if !self.snap.active {
                    // The call ended (left, kicked, gone): close the window.
                    // SAFETY: our window; closed through WM_CLOSE.
                    unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
                }
                h.after(T_CLOCK, 1000);
                h.invalidate();
            }
            Ev::Timer(T_CLOCK) => {
                if self.snap.active {
                    h.invalidate();
                    h.after(T_CLOCK, 1000);
                }
            }
            Ev::Click(MIC) => call::command(Cmd::Mute(!self.snap.muted)),
            Ev::Click(RETRY) => call::command(Cmd::Retry),
            Ev::Click(CANCEL) => call::command(Cmd::Leave),
            Ev::Click(STOP_SHARE) => call::command(Cmd::Share(None, false)),
            Ev::Click(DEVICES) => {
                // Re-read on every open: plugged / unplugged devices show up.
                let lists = super::call_devices::Lists::read();
                let cur = super::call_devices::Current {
                    mic: self.snap.mic.clone(),
                    speakers: self.snap.speakers.clone(),
                };
                let items = super::host::flatten_menu(&super::call_devices::menu(&lists, &cur));
                if let Some(id) = h.menu_below(DEVICES, &items) {
                    super::call_devices::apply(&lists, &cur, id);
                }
            }
            Ev::Click(PIP_TOGGLE) => {
                self.pip_hidden = !self.pip_hidden;
                h.invalidate();
            }
            Ev::Click(PIP) => {
                self.pip_corner = (self.pip_corner + 1) % 4;
                h.invalidate();
            }
            Ev::DoubleClick(PIP) => {
                self.pip_hidden = true;
                h.invalidate();
            }
            Ev::Click(CAMERA) => self.toggle_camera(h),
            Ev::Click(SCREEN) => {
                if self.snap.screen {
                    call::command(Cmd::Share(None, false));
                } else if let Some(t) = super::share_picker::pick(h.hwnd) {
                    call::command(Cmd::Share(Some(t.target), t.sound));
                }
            }
            // Ctrl+E: camera on / off.
            Ev::Key(0x45) if ctrl() && self.snap.joined => self.toggle_camera(h),
            Ev::Click(STATS) => {
                self.stats = !self.stats;
                h.invalidate();
            }
            Ev::Click(LAYOUT) => {
                self.spotlight = match self.spotlight {
                    None => self.snap.tiles.first().map(|t| t.sender),
                    Some(_) => None,
                };
                h.invalidate();
            }
            Ev::Click(FULL) => {
                self.full = !self.full;
                // SAFETY: our window.
                unsafe { ShowWindow(h.hwnd, if self.full { SW_MAXIMIZE } else { SW_RESTORE }) };
            }
            Ev::Click(COPY_CODE) => {
                super::copy_to_clipboard(h.hwnd, &self.snap.code.replace(' ', ""));
            }
            Ev::Click(LEAVE) => {
                call::command(Cmd::Leave);
                // SAFETY: our window; closed through WM_CLOSE.
                unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
            }
            Ev::Click(INVITE) => {
                let contacts = CONTACTS.with(|c| c.borrow().clone());
                if let Some(picked) = super::invite_picker::pick(h.hwnd, contacts) {
                    let list: Vec<(archdesk_proto::DeviceId, String)> = picked
                        .into_iter()
                        .filter_map(|(n, id, _)| {
                            archdesk_proto::DeviceId::from_u32(id).ok().map(|d| (d, n))
                        })
                        .collect();
                    call::command(Cmd::InviteMany(list));
                }
            }
            Ev::RightClick(Some(id), x, y) if id > TILE && id <= TILE + 4 => {
                self.person_menu(h, (id - TILE) as u8, x, y);
            }
            Ev::Click(id)
                if (P_MORE + 1..=P_MORE + 4).contains(&id)
                    || (TILE_MORE + 1..=TILE_MORE + 4).contains(&id) =>
            {
                let s = (id % 10) as u8;
                let (x, y) = h.scene.hit(id).map_or((0, 0), |hh| (hh.r.x, hh.r.bottom()));
                self.person_menu(h, s, x, y);
            }
            Ev::Click(id) if (P_MUTE + 1..=P_MUTE + 4).contains(&id) => {
                let s = (id - P_MUTE) as u8;
                if let Some(t) = self.snap.tiles.iter().find(|t| t.sender == s) {
                    let p = t.personal;
                    call::command(Cmd::Personal(
                        s,
                        crate::call_people::Personal {
                            muted: !p.muted,
                            ..p
                        },
                    ));
                }
            }
            Ev::Drag(id, x) if (P_SLIDER + 1..=P_SLIDER + 4).contains(&id) => {
                let s = (id - P_SLIDER) as u8;
                if let (Some(hit), Some(t)) = (
                    h.scene.hit(id),
                    self.snap.tiles.iter().find(|t| t.sender == s),
                ) {
                    let k = h.s.px(size::KNOB);
                    let f = ((x - hit.r.x - k / 2) as f32 / (hit.r.w - k).max(1) as f32)
                        .clamp(0.0, 1.0);
                    // 5 % steps, 0..200 %.
                    let v = ((f * 40.0).round() as u32) * 5;
                    if v != t.personal.volume {
                        call::command(Cmd::Personal(
                            s,
                            crate::call_people::Personal {
                                volume: v,
                                ..t.personal
                            },
                        ));
                    }
                }
            }
            Ev::Click(PEOPLE) => {
                self.people = !self.people;
                h.invalidate();
            }
            Ev::Click(P_DEAFEN) => call::command(Cmd::Deafen(!self.snap.deafened)),
            Ev::Click(P_MUTE_OTHERS) => call::command(Cmd::MuteOthersForMe),
            Ev::Click(P_MUTE_ALL) => call::command(Cmd::Moderate {
                action: archdesk_proto::calls::MOD_MUTE_ALL,
                target: 0,
                hard: false,
            }),
            Ev::Click(P_LOCK) => call::command(Cmd::Moderate {
                action: if self.snap.locked {
                    archdesk_proto::calls::MOD_UNLOCK
                } else {
                    archdesk_proto::calls::MOD_LOCK
                },
                target: 0,
                hard: false,
            }),
            // Ctrl+D: deafen / undeafen (hear nobody).
            Ev::Key(0x44) if ctrl() => call::command(Cmd::Deafen(!self.snap.deafened)),
            // Ctrl+M: mute / unmute. (Ctrl+E: camera, with video.)
            Ev::Key(0x4D) if ctrl() => call::command(Cmd::Mute(!self.snap.muted)),
            Ev::Close => {
                if self.snap.active {
                    call::command(Cmd::Leave);
                }
                return true;
            }
            Ev::Destroy => {
                WIN.with(|w| w.set(std::ptr::null_mut()));
                call::listen(1, 0);
            }
            _ => return false,
        }
        true
    }
}

/// Camera consent before turning it on from elsewhere (incoming call):
/// false when there is no usable camera or the user says no.
pub fn camera_consent(owner: HWND) -> bool {
    let dev = archdesk_config::config::ClientConfig::load_or_create(&crate::ui::config_path())
        .map(|c| c.audio.camera_device)
        .unwrap_or_default();
    let cams = archdesk_media_win::win::camera::cameras();
    let Some(c) = crate::devices::pick(&cams, &dev) else {
        return false;
    };
    crate::call_consent::ask(owner, "cam", &dev, &trf(S::CallCamAsk, &[&c.name]))
}

impl CallWin {
    /// Camera on (consent once per device) / off.
    fn toggle_camera(&mut self, h: &mut Host) {
        if self.snap.camera {
            call::command(Cmd::Camera(false));
            return;
        }
        let dev = archdesk_config::config::ClientConfig::load_or_create(&crate::ui::config_path())
            .map(|c| c.audio.camera_device)
            .unwrap_or_default();
        let cams = archdesk_media_win::win::camera::cameras();
        let st = crate::devices::status(
            &cams,
            &dev,
            archdesk_media_win::win::camera::camera_privacy(),
            None,
        );
        if !matches!(st, crate::devices::CamStatus::Ready(_)) {
            let text = format!(
                "{}

{}?",
                crate::devices::status_text(&st),
                tr(S::CamOpenPrivacy)
            );
            if crate::ui::dialog::confirm(h.hwnd, &text) {
                crate::devices::open_privacy_settings();
            }
            return;
        }
        let name = cams
            .iter()
            .find(|c| c.id == dev)
            .or_else(|| cams.first())
            .map_or_else(|| tr(S::FirstCamera).to_owned(), |c| c.name.clone());
        if crate::call_consent::ask(h.hwnd, "cam", &dev, &trf(S::CallCamAsk, &[&name])) {
            call::command(Cmd::Camera(true));
        }
        let _ = name;
    }
}

fn ctrl() -> bool {
    // SAFETY: trivial query.
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0 }
}

/// Demo content for snapshots.
pub fn demo(state: &str) -> CallWin {
    let tile = |s: u8, name: &str, muted: bool, speaking: bool| Tile {
        sender: s,
        device_id: 123_456_780 + u32::from(s),
        name: name.into(),
        muted,
        speaking,
        volume: if s == 3 { 50 } else { 100 },
        loss_pct: 1.5,
        kbps: 34,
        target_ms: 80,
        ..Tile::default()
    };
    let mut snap = Snapshot {
        active: true,
        joined: true,
        code: "482 913".into(),
        me: 1,
        creator: 1,
        node: "NL".into(),
        rtt_ms: Some(38),
        since: Some(Instant::now()),
        tiles: vec![tile(
            2,
            crate::strings::demo_name("Anna Petrova"),
            false,
            true,
        )],
        ..Snapshot::default()
    };
    let mut w = CallWin::new(snap.clone());
    // A gradient stands in for a camera picture.
    let pic = |seed: u32| {
        let (fw, fh) = (64u32, 36u32);
        let mut px = Vec::with_capacity((fw * fh * 4) as usize);
        for y in 0..fh {
            for x in 0..fw {
                px.extend_from_slice(&[
                    (60 + x * 2 + seed) as u8,
                    (50 + y * 3) as u8,
                    (90 + seed / 2) as u8,
                    255,
                ]);
            }
        }
        crate::call_video::VideoFrame {
            w: fw,
            h: fh,
            px: std::sync::Arc::new(px),
        }
    };
    w.demo_frames = Some(
        [(0, pic(10)), (2, pic(80)), (4, pic(40))]
            .into_iter()
            .collect(),
    );
    match state {
        "four" => {
            snap.tiles
                .push(tile(3, crate::strings::demo_name("Bob"), true, false));
            snap.tiles.push(Tile {
                camera: true,
                ..tile(4, "", false, false)
            });
            snap.camera = true;
            snap.tiles[0].camera = true;
            w.snap = snap;
            w.stats = true;
        }
        "presenting" => {
            snap.invites = vec![
                call::InviteRow {
                    device_id: 1,
                    name: crate::strings::demo_name("Bob").into(),
                    state: call::InviteState::Ringing,
                },
                call::InviteRow {
                    device_id: 2,
                    name: crate::strings::demo_name("Office PC").into(),
                    state: call::InviteState::Offline,
                },
            ];
            snap.screen = true;
            snap.share_title = crate::strings::demo_name("Report.docx - Word").into();
            w.snap = snap;
            if let Some(d) = w.demo_frames.as_mut() {
                d.insert(250, pic(120));
            }
        }
        "screen" => {
            snap.tiles.push(Tile {
                screen: true,
                ..tile(3, crate::strings::demo_name("Bob"), false, false)
            });
            w.snap = snap;
            if let Some(d) = w.demo_frames.as_mut() {
                let (fw, fh) = (160u32, 100u32);
                let mut px = Vec::with_capacity((fw * fh * 4) as usize);
                for y in 0..fh {
                    for x in 0..fw {
                        let bar = y < 8 || (x / 40 + y / 25) % 2 == 0;
                        px.extend_from_slice(if bar {
                            &[200, 190, 180, 255]
                        } else {
                            &[250, 250, 250, 255]
                        });
                    }
                }
                d.insert(
                    3 + 16,
                    crate::call_video::VideoFrame {
                        w: fw,
                        h: fh,
                        px: std::sync::Arc::new(px),
                    },
                );
            }
        }
        "spotlight" => {
            snap.tiles
                .push(tile(3, crate::strings::demo_name("Bob"), true, false));
            w.snap = snap;
            w.spotlight = Some(2);
        }
        "people" => {
            // Host view of the Participants panel: personal volumes, a
            // person muted for me, one hard-muted by the host.
            snap.tiles
                .push(tile(3, crate::strings::demo_name("Bob"), true, false));
            snap.am_host = true;
            snap.creator = snap.me;
            if let Some(t) = snap.tiles.get_mut(0) {
                t.personal.volume = 150;
                t.speaking = true;
            }
            if let Some(t) = snap.tiles.get_mut(1) {
                t.personal.muted = true;
                t.muted = true;
                t.hard_muted = true;
            }
            w.snap = snap;
            w.people = true;
        }
        _ => w.snap = snap,
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_and_spotlight_layouts_fit() {
        let r = Rect::new(0, 0, 800, 600);
        for n in 1..=4 {
            let v = layout(r, n, 8, false, 4);
            assert_eq!(v.len(), n);
            assert!(v.iter().all(|t| r.contains_rect(t) && t.w > 0 && t.h > 0));
            for (i, a) in v.iter().enumerate() {
                for b in &v[i + 1..] {
                    assert!(!a.intersects(b), "{n}: {a:?} {b:?}");
                }
            }
        }
        let s = layout(r, 4, 8, true, 4);
        assert!(
            s.iter()
                .all(|t| t.w % 4 == 0 && t.h % 4 == 0 && r.contains_rect(t))
        );
        assert_eq!(s.len(), 4);
        assert!(s[0].h > s[1].h * 2);
        assert_eq!(initials("Anna Petrova", 1), "AP");
        assert_eq!(initials("", 123), "23");
        assert_eq!(fmt_dur(3725), "1:02:05");
    }
}
