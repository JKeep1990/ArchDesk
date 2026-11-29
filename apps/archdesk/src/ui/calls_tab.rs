//! "Calls" tab of the main window (1.11): start a call, join by code,
//! the running call (open / leave), devices, short local history.

use super::layout::{Col, Rect, Row};
use super::main_win::MainModel;
use super::scene::{Align, Btn, Id, Ui};
use super::theme::{gap, radius, size, ts};
use crate::strings::{S, tr, trf};

pub const CALL_START: Id = 24;
pub const F_CODE: Id = 25;
pub const CALL_JOIN: Id = 26;
pub const CALL_DEVICES: Id = 27;
pub const CALL_OPEN: Id = 28;
pub const CALL_LEAVE: Id = 29;
/// History rows shown.
const ROWS: usize = 8;

/// Tooltips of this tab's controls.
pub const TIPS: [(Id, S); 6] = [
    (CALL_START, S::TipCallStart),
    (F_CODE, S::TipCallCode),
    (CALL_JOIN, S::TipCallJoin),
    (CALL_DEVICES, S::TipCallDevices),
    (CALL_OPEN, S::TipCallOpen),
    (CALL_LEAVE, S::TipCallLeaveMain),
];

fn card_h(ui: &Ui) -> i32 {
    // Start row + hint + label + field row, padded.
    2 * ui.px(gap::CONTROL_X)
        + ui.px(size::DEFAULT)
        + ui.px(gap::INLINE)
        + ui.line(ts::CAPTION)
        + ui.px(gap::FIELD)
        + ui.line(ts::SMALL)
        + ui.px(gap::LABEL)
        + ui.px(size::DEFAULT)
}

pub fn height(ui: &Ui, m: &MainModel) -> i32 {
    let g = ui.px(gap::FIELD);
    let active = if m.call.active {
        ui.px(size::ROW) + g
    } else {
        0
    };
    let rows = m.call_history.len().clamp(1, ROWS) as i32;
    card_h(ui)
        + g
        + active
        + ui.line(ts::OVERLINE)
        + ui.px(gap::TIGHT)
        + rows * (ui.line(ts::SMALL) + ui.px(gap::INLINE))
}

pub fn draw(ui: &mut Ui, r: Rect, m: &MainModel, edit_focus: Option<Id>) {
    let p = ui.th.p;
    let mut col = Col::new(r, ui.px(gap::FIELD));
    // Start / join card.
    let card = col.next(card_h(ui));
    ui.card(card);
    let pad = ui.px(gap::CONTROL_X);
    let mut c = Col::new(card.inset(pad), ui.px(gap::INLINE));
    let r1 = c.next(ui.px(size::DEFAULT));
    let l = tr(S::CallStart);
    let bw = ui.button_w(l, Some(super::icons::Icon::Mic), ts::SMALL_STRONG);
    ui.button(
        CALL_START,
        Rect::new(r1.x, r1.y, bw, r1.h),
        l,
        Btn::Primary,
        Some(super::icons::Icon::Mic),
        ts::SMALL_STRONG,
        !m.call.active,
    );
    let dl = tr(S::CallDevices);
    let dw = ui.button_w(dl, None, ts::SMALL_STRONG);
    ui.button(
        CALL_DEVICES,
        Rect::new(r1.right() - dw, r1.y, dw, r1.h),
        dl,
        Btn::Ghost,
        None,
        ts::SMALL_STRONG,
        true,
    );
    let hint = c.next_gap(ui.line(ts::CAPTION), ui.px(gap::FIELD));
    ui.text_clip(
        hint,
        tr(S::CallStartHint),
        ts::CAPTION,
        p.text5,
        Align::Left,
    );
    let lab = c.next_gap(ui.line(ts::SMALL), ui.px(gap::LABEL));
    ui.text(lab, tr(S::CallJoinLabel), ts::SMALL, p.text4, Align::Left);
    if m.call_code_err {
        let lw = ui.text_w(tr(S::CallJoinLabel), ts::SMALL) + ui.px(gap::FIELD);
        ui.text_clip(
            lab.pad(lw, 0, 0, 0),
            tr(S::CallBadCode),
            ts::SMALL,
            p.danger,
            Align::Right,
        );
    }
    let fr = c.next(ui.px(size::DEFAULT));
    let mut row = Row::new(fr, ui.px(gap::INLINE));
    let jl = tr(S::CallJoin);
    let jw = ui.button_w(jl, None, ts::SMALL_STRONG);
    let jr = row.right_item(jw, fr.h);
    ui.button(
        CALL_JOIN,
        jr,
        jl,
        Btn::Secondary,
        None,
        ts::SMALL_STRONG,
        !m.call_code.trim().is_empty(),
    );
    ui.field(
        F_CODE,
        row.rest,
        &m.call_code,
        "000 000",
        ts::MONO_MD,
        false,
        m.call_code_err,
        false,
        true,
        edit_focus == Some(F_CODE),
        0,
    );
    // The running call.
    if m.call.active {
        let ar = col.next(ui.px(size::ROW));
        let rad = ui.px(radius::MD);
        ui.fill(ar, p.accent_soft, rad);
        ui.stroke(ar, p.accent_soft_border, rad);
        let mut row = Row::new(ar.pad(pad, 0, pad, 0), ui.px(gap::INLINE));
        let ll = tr(S::CallLeave);
        let lw = ui.button_w(ll, None, ts::SMALL_STRONG);
        ui.button(
            CALL_LEAVE,
            row.right_item(lw, ui.px(size::COMPACT)),
            ll,
            Btn::DangerSoft,
            None,
            ts::SMALL_STRONG,
            true,
        );
        let ol = tr(S::CallOpen);
        let ow = ui.button_w(ol, None, ts::SMALL_STRONG);
        ui.button(
            CALL_OPEN,
            row.right_item(ow, ui.px(size::COMPACT)),
            ol,
            Btn::Primary,
            None,
            ts::SMALL_STRONG,
            true,
        );
        let text = if m.call.joined {
            trf(
                S::CallInCall,
                &[&m.call.code, &(m.call.tiles.len() + 1).to_string()],
            )
        } else {
            tr(S::CallConnecting).to_owned()
        };
        ui.text_mid_clip(row.rest, &text, ts::SMALL_STRONG, p.text, Align::Left);
    }
    // History.
    let cap = col.next_gap(ui.line(ts::OVERLINE), ui.px(gap::TIGHT));
    ui.text(cap, tr(S::CallHistory), ts::OVERLINE, p.text5, Align::Left);
    let mut hc = Col::new(
        Rect::new(
            r.x,
            cap.bottom() + ui.px(gap::TIGHT),
            r.w,
            r.bottom() - cap.bottom(),
        ),
        ui.px(gap::INLINE),
    );
    if m.call_history.is_empty() {
        let er = hc.next(ui.line(ts::SMALL));
        ui.text(er, tr(S::CallHistoryEmpty), ts::SMALL, p.text5, Align::Left);
    }
    for e in m.call_history.iter().take(ROWS) {
        let rr = hc.next(ui.line(ts::SMALL));
        let d = e.duration_s;
        let dur = if d >= 3600 {
            format!("{}:{:02}:{:02}", d / 3600, d / 60 % 60, d % 60)
        } else {
            format!("{:02}:{:02}", d / 60, d % 60)
        };
        let names = if e.names.is_empty() {
            "\u{2014}".to_owned()
        } else {
            e.names.clone()
        };
        let line = if e.count == 0 {
            format!(
                "{} \u{00b7} {} \u{00b7} {names}",
                crate::fileman::fmt_time(e.start_ms),
                tr(S::CallMissedRow)
            )
        } else {
            format!(
                "{} \u{00b7} {dur} \u{00b7} {names}",
                crate::fileman::fmt_time(e.start_ms)
            )
        };
        ui.text_clip(rr, &line, ts::SMALL, p.text3, Align::Left);
    }
}

/// "482913" / "482 913" / "482-913" -> "482 913"; None = not 6 digits.
pub fn normalize_code(s: &str) -> Option<String> {
    let d: String = s.chars().filter(char::is_ascii_digit).collect();
    (d.len() == 6
        && s.chars()
            .all(|c| c.is_ascii_digit() || c == ' ' || c == '-'))
    .then(|| format!("{} {}", &d[..3], &d[3..]))
}

#[cfg(test)]
mod tests {
    #[test]
    fn codes_normalize() {
        assert_eq!(
            super::normalize_code(" 482913 ").as_deref(),
            Some("482 913")
        );
        assert_eq!(super::normalize_code("482-913").as_deref(), Some("482 913"));
        assert_eq!(super::normalize_code("48291"), None);
        assert_eq!(super::normalize_code("4829x3"), None);
    }
}
