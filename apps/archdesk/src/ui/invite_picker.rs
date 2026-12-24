//! Invite flyout of the call window: address-book contacts with an online
//! dot, search, multi-select (click / Ctrl+click toggles, Shift+click picks
//! a range), "Select all online", "Invite N". Modal, themed.

use std::cell::RefCell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, Spec, View};
use super::layout::{Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Ui};
use super::theme::{gap, radius, size, ts};
use crate::strings::{S, tr, trf};

const F_SEARCH: Id = 1;
const ALL_ONLINE: Id = 2;
const INVITE: Id = 3;
const CANCEL: Id = 4;
const ROW: Id = 100;

/// A contact: (name, device id, online).
pub type Contact = (String, u32, bool);

type Answer = Rc<RefCell<Option<Vec<Contact>>>>;

pub struct InviteView {
    contacts: Vec<Contact>,
    picked: Vec<bool>,
    anchor: Option<usize>,
    query: String,
    scroll: i32,
    content_h: i32,
    answer: Answer,
    done: Rc<std::cell::Cell<bool>>,
    edit_focus: Option<Id>,
}

/// Contacts matching every word of `q` (name or ID digits).
pub fn filter(c: &[Contact], q: &str) -> Vec<usize> {
    let q = q.to_lowercase();
    c.iter()
        .enumerate()
        .filter(|(_, (n, id, _))| {
            let hay = format!("{} {id}", n.to_lowercase());
            q.split_whitespace()
                .all(|w| hay.contains(&w.replace(' ', "")))
        })
        .map(|(i, _)| i)
        .collect()
}

/// Selection after a click on visible row `k` (Shift = range from the anchor).
pub fn click(
    picked: &mut [bool],
    vis: &[usize],
    anchor: &mut Option<usize>,
    k: usize,
    shift: bool,
) {
    let Some(&i) = vis.get(k) else { return };
    if shift && let Some(a) = *anchor {
        let (lo, hi) = (a.min(k), a.max(k));
        for &j in &vis[lo..=hi.min(vis.len() - 1)] {
            picked[j] = true;
        }
    } else {
        picked[i] = !picked[i];
        *anchor = Some(k);
    }
}

impl InviteView {
    pub fn new(contacts: Vec<Contact>) -> InviteView {
        let n = contacts.len();
        InviteView {
            contacts,
            picked: vec![false; n],
            anchor: None,
            query: String::new(),
            scroll: 0,
            content_h: 0,
            answer: Rc::new(RefCell::new(None)),
            done: Rc::new(std::cell::Cell::new(false)),
            edit_focus: None,
        }
    }

    fn finish(&self, h: &Host, invite: bool) {
        if invite {
            let v: Vec<Contact> = self
                .contacts
                .iter()
                .zip(&self.picked)
                .filter(|(_, p)| **p)
                .map(|(c, _)| c.clone())
                .collect();
            *self.answer.borrow_mut() = Some(v);
        }
        self.done.set(true);
        // SAFETY: our window; closed through WM_CLOSE.
        unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
    }
}

impl View for InviteView {
    fn title(&self) -> Option<String> {
        Some(tr(S::InviteTitle).into())
    }

    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let pad = ui.px(gap::WINDOW);
        let inner = Rect::new(0, 0, ui.w, ui.h).inset(pad);
        let fh = ui.px(size::DEFAULT);
        let mut row = Row::new(inner.with_h(fh), ui.px(gap::INLINE));
        let al = tr(S::InviteAllOnline);
        let aw = ui.button_w(al, None, ts::SMALL_STRONG);
        ui.button(
            ALL_ONLINE,
            row.right(aw),
            al,
            Btn::Secondary,
            None,
            ts::SMALL_STRONG,
            self.contacts.iter().any(|c| c.2),
        );
        ui.field(
            F_SEARCH,
            row.rest,
            &self.query,
            tr(S::InviteSearch),
            ts::SMALL,
            false,
            false,
            false,
            true,
            self.edit_focus == Some(F_SEARCH),
            0,
        );
        let foot = Rect::new(inner.x, inner.bottom() - fh, inner.w, fh);
        let mut frow = Row::new(foot, ui.px(gap::INLINE));
        let n = self.picked.iter().filter(|p| **p).count();
        let il = trf(S::InviteN, &[&n.to_string()]);
        let iw = ui.button_w(&il, None, ts::SMALL_STRONG);
        ui.button(
            INVITE,
            frow.right(iw),
            &il,
            Btn::Primary,
            None,
            ts::SMALL_STRONG,
            n > 0,
        );
        let cl = tr(S::Cancel);
        let cw = ui.button_w(cl, None, ts::SMALL_STRONG);
        ui.button(
            CANCEL,
            frow.right(cw),
            cl,
            Btn::Secondary,
            None,
            ts::SMALL_STRONG,
            true,
        );
        let top = inner.y + fh + ui.px(gap::FIELD);
        let area = Rect::new(inner.x, top, inner.w, foot.y - ui.px(gap::FIELD) - top);
        let rh = ui.px(size::DEFAULT) + ui.px(gap::TIGHT);
        let vis = filter(&self.contacts, &self.query);
        ui.clip(area);
        if vis.is_empty() {
            ui.text(
                area.with_h(ui.line(ts::SMALL)),
                tr(S::CallNoContacts),
                ts::SMALL,
                p.text5,
                Align::Center,
            );
        }
        for (k, &i) in vis.iter().enumerate() {
            let r = Rect::new(
                area.x,
                area.y + k as i32 * rh - self.scroll,
                area.w,
                rh - ui.px(gap::TIGHT),
            );
            if r.bottom() < area.y || r.y > area.bottom() {
                continue;
            }
            let (name, id, online) = &self.contacts[i];
            let on = self.picked[i];
            let rid = ROW + k as Id;
            let rad = ui.px(radius::SM);
            ui.fill(
                r,
                if on {
                    p.accent_soft
                } else if ui.hovered(rid) {
                    p.control
                } else {
                    p.surface
                },
                rad,
            );
            let mut rr = Row::new(
                r.pad(ui.px(gap::CONTROL_X), 0, ui.px(gap::CONTROL_X), 0),
                ui.px(gap::INLINE),
            );
            let cb = ui.px(size::CHECK);
            let cr = rr.left_item(cb, cb);
            ui.fill(cr, if on { p.accent } else { p.input }, ui.px(radius::SM));
            ui.stroke(cr, if on { p.accent } else { p.border }, ui.px(radius::SM));
            if on {
                ui.icon(cr, super::icons::Icon::Check, p.on_accent);
            }
            let d = ui.px(size::DOT);
            let dr = rr.left_item(d, d);
            ui.dot(
                dr.cx(),
                dr.cy(),
                d,
                if *online { p.success } else { p.disabled },
            );
            let idt = super::main_win::format_id(&id.to_string());
            let iw = ui.grid_up(ui.text_w(&idt, ts::MONO_SM));
            ui.text_mid(rr.right(iw), &idt, ts::MONO_SM, p.text4, Align::Right);
            ui.text_mid_clip(rr.rest, name, ts::SMALL, p.text, Align::Left);
            ui.hit_tip(
                rid,
                r,
                HitKind::Button,
                true,
                Some(tr(if *online {
                    S::TipInviteOnline
                } else {
                    S::TipInviteOffline
                })),
            );
        }
        self.content_h = vis.len() as i32 * rh;
        ui.unclip();
        ui.tip(F_SEARCH, tr(S::TipInviteSearch));
        ui.tip(ALL_ONLINE, tr(S::TipInviteAllOnline));
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(INVITE) => self.finish(h, true),
            Ev::Click(CANCEL) => self.finish(h, false),
            Ev::Click(ALL_ONLINE) => {
                for (i, c) in self.contacts.iter().enumerate() {
                    if c.2 {
                        self.picked[i] = true;
                    }
                }
            }
            Ev::Click(id) if id >= ROW => {
                let vis = filter(&self.contacts, &self.query);
                // SAFETY: plain query.
                let shift = unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
                click(
                    &mut self.picked,
                    &vis,
                    &mut self.anchor,
                    (id - ROW) as usize,
                    shift,
                );
            }
            Ev::EditChanged(F_SEARCH, t) => {
                self.query = t;
                self.anchor = None;
                self.scroll = 0;
            }
            Ev::EditFocus(id, on) => self.edit_focus = on.then_some(id),
            Ev::Wheel(delta, _) => {
                let max = (self.content_h - h.client_size().1 / 2).max(0);
                let step = h.s.px(size::ROW) * 2;
                self.scroll = (self.scroll - delta * step / 120).clamp(0, max);
            }
            Ev::Key(k)
                if k == u32::from(windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE) =>
            {
                self.finish(h, false)
            }
            Ev::Close => {
                self.done.set(true);
                return true;
            }
            _ => return false,
        }
        h.invalidate();
        true
    }
}

/// Modal over `owner`: the chosen contacts (empty / None = cancelled).
pub fn pick(owner: HWND, contacts: Vec<Contact>) -> Option<Vec<Contact>> {
    let view = InviteView::new(contacts);
    let (answer, done) = (Rc::clone(&view.answer), Rc::clone(&view.done));
    let spec = Spec {
        class: "ArchDeskInvite",
        title: tr(S::InviteTitle),
        style: WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME,
        ex: 0,
        size: (440, 520),
        owner,
        drop_shadow: false,
        center: true,
    };
    let hwnd = host::create(&spec, Box::new(view));
    if hwnd.is_null() {
        return None;
    }
    // Modal loop like the themed dialogs; owner re-enabled after.
    super::dialog::run_modal(hwnd, owner, || done.get());
    answer.borrow_mut().take().filter(|v| !v.is_empty())
}

pub fn demo() -> InviteView {
    let mut v = InviteView::new(vec![
        (
            crate::strings::demo_name("Anna Petrova").into(),
            123_456_782,
            true,
        ),
        (
            crate::strings::demo_name("Office PC").into(),
            987_654_321,
            false,
        ),
        (crate::strings::demo_name("Bob").into(), 555_000_111, true),
    ]);
    v.picked[0] = true;
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_select_and_filter() {
        let c: Vec<Contact> = vec![
            ("Anna".into(), 1, true),
            ("Bob".into(), 22, false),
            ("Ann B".into(), 333, true),
        ];
        assert_eq!(filter(&c, "ann"), vec![0, 2]);
        assert_eq!(filter(&c, "22"), vec![1]);
        assert_eq!(filter(&c, ""), vec![0, 1, 2]);
        let vis = filter(&c, "");
        let (mut picked, mut anchor) = (vec![false; 3], None);
        click(&mut picked, &vis, &mut anchor, 0, false);
        click(&mut picked, &vis, &mut anchor, 2, true);
        assert_eq!(picked, vec![true, true, true], "shift range");
        click(&mut picked, &vis, &mut anchor, 1, false);
        assert_eq!(picked, vec![true, false, true], "toggle");
    }
}
