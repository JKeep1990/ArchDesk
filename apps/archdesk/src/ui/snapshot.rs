//! Hidden `--ui-snapshot <screen|all> <dark|light|auto> <out.png|dir> [en|ru] [scale % ...]`
//! (scales 50..400, e.g. `ru 250` for video; default 100 and 150):
//! renders screens/states offscreen with the real views and painter at
//! 100 % and 150 % DPI to PNG (self-check without a human). `<out>` gets the
//! 100 % image and `<out>@150.png` the 150 % one; with `all`, `<out>` is a
//! directory (e.g. `target\ui-snapshots`).

use std::path::{Path, PathBuf};

use super::gfx::{self, Surface};
use super::host::View;
use super::layout::Scale;
use super::scene::Ui;
use super::theme::{Accent, Color, Theme, win};
use super::{consent, main_win, overlay, settings, toolbar};
use crate::session_ui::Overlay;
use crate::strings::{self, Lang};

/// Every screen/state the CLI knows.
pub const SCREENS: &[&str] = &[
    "main",
    "main-offline",
    "main-service",
    "main-connecting",
    "main-error",
    "main-ratelimit",
    "main-offline-final",
    "main-empty",
    "main-recent",
    "main-calls",
    "main-badges",
    "main-update",
    "main-update-busy",
    "main-update-download",
    "main-update-verify",
    "main-update-install",
    "main-update-error",
    "main-update-readonly",
    "main-update-done",
    "main-update-service",
    "call",
    "call-four",
    "call-spotlight",
    "call-people",
    "call-screen",
    "call-presenting",
    "call-devices",
    "share-screens",
    "share-windows",
    "invite",
    "incoming",
    "incoming-toast",
    "main-long",
    "main-min",
    "settings-general",
    "settings-quality",
    "settings-audio",
    "settings-permissions",
    "settings-security",
    "settings-files",
    "settings-about",
    "consent",
    "files",
    "files-state",
    "dialog",
    "host-chat",
    "bar-quality",
    "bar-keys",
    "bar-sound",
    "toasts",
    "toolbar",
    "dropdown",
    "session-chat",
    "main-dropdown",
    "overlay-connecting",
    "overlay-reconnecting",
    "overlay-problem",
    "overlay-ended",
];

const SETTINGS_TABS: [&str; 7] = [
    "general",
    "quality",
    "audio",
    "permissions",
    "security",
    "files",
    "about",
];

/// Renders a view at `size` DIP.
pub fn render_view(
    view: &mut dyn View,
    size: (i32, i32),
    th: Theme,
    dpi: u32,
) -> Result<(Surface, Scale), String> {
    let s = Scale::new(dpi);
    let tx = gfx::text()?;
    let mut ui = Ui::new(s, th, s.px(size.0), s.px(size.1), &tx);
    ui.motion = false;
    view.build(&mut ui);
    let mut surf = Surface::new();
    gfx::paint(&mut surf, &ui.scene, s, view.background(&th), false)?;
    Ok((surf, s))
}

/// Builds the scene of a screen (layout tests).
#[cfg(test)]
pub fn scene_of(
    name: &str,
    th: Theme,
    dpi: u32,
    size: Option<(i32, i32)>,
) -> Result<super::scene::Scene, String> {
    let s = Scale::new(dpi);
    let tx = gfx::text()?;
    let (mut view, def) = view_of(name)?;
    let size = size.unwrap_or(def);
    let mut ui = Ui::new(s, th, s.px(size.0), s.px(size.1), &tx);
    ui.motion = false;
    view.build(&mut ui);
    // Second pass: scroll ranges and measured content are settled.
    let mut ui2 = Ui::new(s, th, s.px(size.0), s.px(size.1), &tx);
    ui2.motion = false;
    view.build(&mut ui2);
    Ok(ui2.scene)
}

/// A view and its default size (DIP).
type SizedView = (Box<dyn View>, (i32, i32));

fn view_of(name: &str) -> Result<SizedView, String> {
    if name == "main-min" {
        return Ok((Box::new(main_win::demo("")), win::MAIN_MIN));
    }
    if let Some(state) = name.strip_prefix("main") {
        let state = state.trim_start_matches('-');
        return Ok((Box::new(main_win::demo(state)), win::MAIN));
    }
    if let Some(tab) = name.strip_prefix("settings-") {
        let i = SETTINGS_TABS
            .iter()
            .position(|t| *t == tab)
            .or_else(|| tab.parse().ok())
            .ok_or_else(|| format!("unknown settings tab '{tab}'"))?;
        return Ok((Box::new(settings::demo(i)), win::SETTINGS));
    }
    if name == "files" {
        return Ok((Box::new(crate::fileman::demo()), (1000, 640)));
    }
    if name == "files-state" {
        return Ok((Box::new(crate::fileman::demo_state()), (760, 520)));
    }
    if name == "incoming" {
        return Ok((Box::new(super::incoming::demo_full()), (440, 420)));
    }
    if name == "incoming-toast" {
        return Ok((Box::new(super::incoming::demo_toast()), (360, 128)));
    }
    if name == "invite" {
        return Ok((Box::new(super::invite_picker::demo()), (440, 520)));
    }
    if let Some(tab) = name.strip_prefix("share-") {
        return Ok((
            Box::new(super::share_picker::demo(tab == "windows")),
            (840, 600),
        ));
    }
    if let Some(state) = name.strip_prefix("call") {
        let state = state.trim_start_matches('-');
        return Ok((Box::new(super::call_win::demo(state)), (880, 600)));
    }
    if name == "dialog" {
        return Ok((Box::new(super::dialog::demo()), (520, 168)));
    }
    if let Some(w) = name.strip_prefix("bar-")
        && let Some((v, size)) = super::barpanel::demo(w)
    {
        return Ok((Box::new(v), size));
    }
    if name == "host-chat" {
        return Ok((
            Box::new(super::chat::demo_host(crate::strings::demo_name(
                "Office PC",
            ))),
            (320, 440),
        ));
    }
    if name == "consent" {
        return Ok((Box::new(consent::demo(22)), win::CONSENT));
    }
    Err(format!(
        "unknown screen '{name}' (try: {})",
        SCREENS.join(", ")
    ))
}

pub(super) fn render(name: &str, th: Theme, dpi: u32) -> Result<Surface, String> {
    let s = Scale::new(dpi);
    let peer = "541 209 033";
    let ov = |o: Overlay| -> Result<Surface, String> {
        let now = std::time::Instant::now();
        let m = o.model(peer, now).ok_or("no overlay")?;
        overlay::render(&m, s.px(960), s.px(600), dpi, 1.0, 0.1, Some(th))
            .ok_or_else(|| "overlay render failed".into())
    };
    match name {
        "toolbar" => {
            let tx = gfx::text()?;
            let m = toolbar::BarModel {
                rtt: Some(28),
                unread: 2,
                speaker_ok: true,
                mic_ok: true,
                monitors: vec!["1".into(), "2".into()],
                ..toolbar::BarModel::default()
            };
            let hud = th;
            let probe = Ui::new(s, hud, 0, 0, &tx);
            let (w, h) = toolbar::window_size(&probe, &m);
            let (cw, ch) = (s.px(960), h + s.px(40));
            let mut ui = Ui::new(s, hud, cw, ch, &tx);
            ui.motion = false;
            ui.hover = Some(toolbar::CHAT);
            // Stand-in for the remote picture (not app UI): neutral per theme.
            ui.fill(ui.bounds(), th.p.sunken, 0);
            let dx = (cw - w) / 2;
            ui.xform(dx as f32, 0.0, 1.0, ui.bounds());
            let mut inner = Ui::new(s, hud, w, h, &tx);
            inner.hover = Some(toolbar::CHAT);
            toolbar::build(&mut inner, &m, 1.0);
            ui.scene.prims.extend(inner.scene.prims);
            ui.unxform();
            let mut surf = Surface::new();
            gfx::paint(&mut surf, &ui.scene, s, Color::TRANSPARENT, false)?;
            Ok(surf)
        }
        "toasts" => {
            let tx = gfx::text()?;
            let (w, h) = super::toast::area(s);
            let now = std::time::Instant::now();
            let st = super::toast::demo(now);
            let mut ui = Ui::new(s, th, w, h, &tx);
            ui.now = now;
            ui.fill(ui.bounds(), th.p.sunken, 0);
            super::toast::build(&mut ui, &st, None);
            let mut surf = Surface::new();
            gfx::paint(&mut surf, &ui.scene, s, Color::TRANSPARENT, false)?;
            Ok(surf)
        }
        "session-chat" => {
            // Session window: video (left) + docked chat panel (right) + toolbar.
            let tx = gfx::text()?;
            let (ww, wh) = (s.px(1120), s.px(700));
            let pw = s.px(super::chat::DEFAULT_W);
            let mut ui = Ui::new(s, th, ww, wh, &tx);
            ui.motion = false;
            // Stand-in for the remote desktop (not app UI): neutral per theme.
            ui.fill(ui.bounds(), th.p.sunken, 0);
            let vid = super::layout::Rect::new(0, 0, ww - pw, wh);
            let win = vid.inset(s.px(48));
            ui.fill(win, th.p.surface, s.px(8));
            ui.fill(win.top_part(s.px(32)), th.p.control, s.px(8));
            for i in 0..6 {
                let r = super::layout::Rect::new(win.x + s.px(24), win.y + s.px(56 + i * 24), s.px(120 + (i * 53) % 260), s.px(12));
                ui.fill(r, th.p.control_hover, s.px(4));
            }
            let m = toolbar::BarModel {
                rtt: Some(28),
                chat_open: true,
                speaker_ok: true,
                ..toolbar::BarModel::default()
            };
            let hud = th;
            let probe = Ui::new(s, hud, 0, 0, &tx);
            let (bw, bh) = toolbar::window_size(&probe, &m);
            let mut bar = Ui::new(s, hud, bw, bh, &tx);
            bar.motion = false;
            toolbar::build(&mut bar, &m, 1.0);
            ui.xform(((vid.w - bw) / 2) as f32, 0.0, 1.0, ui.bounds());
            ui.scene.prims.extend(bar.scene.prims);
            ui.unxform();
            let mut base = Surface::new();
            gfx::paint(&mut base, &ui.scene, s, Color::TRANSPARENT, false)?;
            let mut cv = super::chat::demo("541 209 033");
            let mut cu = Ui::new(s, th, pw, wh, &tx);
            cu.motion = false;
            cv.build(&mut cu);
            let mut cs = Surface::new();
            gfx::paint(&mut cs, &cu.scene, s, cv.background(&th), false)?;
            // SAFETY: two live memory DCs.
            unsafe {
                windows_sys::Win32::Graphics::Gdi::BitBlt(
                    base.dc,
                    ww - pw,
                    0,
                    pw,
                    wh,
                    cs.dc,
                    0,
                    0,
                    windows_sys::Win32::Graphics::Gdi::SRCCOPY,
                );
            }
            Ok(base)
        }
        "dropdown" | "main-dropdown" => {
            let tx = gfx::text()?;
            let labels: Vec<String> = [
                crate::strings::S::ModeAuto,
                crate::strings::S::ModeSpeed,
                crate::strings::S::ModeBalance,
                crate::strings::S::ModeQuality,
            ]
            .iter()
            .map(|x| crate::strings::tr(*x).to_owned())
            .collect();
            let items: Vec<(&str, bool)> = labels
                .iter()
                .enumerate()
                .map(|(i, l)| (l.as_str(), i == 0))
                .collect();
            let mut dv = super::dropdown::demo(&items);
            // Main window underneath, list opened from the Quality select.
            let (mut base, anchor) = if name == "main-dropdown" {
                let (mut v, size) = view_of("main")?;
                let _ = render_view(v.as_mut(), size, th, dpi)?;
                let sc = {
                    let mut ui = Ui::new(s, th, s.px(size.0), s.px(size.1), &tx);
                    ui.motion = false;
                    v.build(&mut ui);
                    ui.scene
                };
                let q = sc.hit(super::main_win::QUALITY).map(|h| h.r).ok_or("no select")?;
                (Some(render_view(v.as_mut(), size, th, dpi)?.0), q)
            } else {
                (None, super::layout::Rect::new(0, 0, s.px(128), s.px(32)))
            };
            let probe = Ui::new(s, th, 0, 0, &tx);
            let (w, h) = dv.size(&probe, anchor.w);
            let mut ui = Ui::new(s, th, w, h, &tx);
            ui.motion = false;
            ui.hover = Some(101);
            dv.build(&mut ui);
            let mut pop = Surface::new();
            gfx::paint(&mut pop, &ui.scene, s, th.p.surface, false)?;
            match base.as_mut() {
                Some(b) => {
                    let y = anchor.bottom() + s.px(super::theme::gap::TIGHT);
                    // SAFETY: two live memory DCs.
                    unsafe {
                        windows_sys::Win32::Graphics::Gdi::BitBlt(
                            b.dc,
                            anchor.x,
                            y,
                            w,
                            h,
                            pop.dc,
                            0,
                            0,
                            windows_sys::Win32::Graphics::Gdi::SRCCOPY,
                        );
                    }
                    Ok(base.unwrap_or(pop))
                }
                None => Ok(pop),
            }
        }
        "call-devices" => {
            // Call window with the device popup opened above its bar button.
            let tx = gfx::text()?;
            let (l, cur) = super::call_devices::demo();
            let items = super::host::flatten_menu(&super::call_devices::menu(&l, &cur));
            let mut dv = super::dropdown::DropView::new(items);
            dv.opened = std::time::Instant::now() - std::time::Duration::from_secs(5);
            let (mut v, size) = view_of("call")?;
            let _ = render_view(v.as_mut(), size, th, dpi)?;
            let sc = {
                let mut ui = Ui::new(s, th, s.px(size.0), s.px(size.1), &tx);
                ui.motion = false;
                v.build(&mut ui);
                ui.scene
            };
            let a = sc
                .hit(super::call_win::DEVICES)
                .map(|h| h.r)
                .ok_or("no devices button")?;
            let base = render_view(v.as_mut(), size, th, dpi)?.0;
            let probe = Ui::new(s, th, 0, 0, &tx);
            let (w, h) = dv.size(&probe, a.w);
            let mut ui = Ui::new(s, th, w, h, &tx);
            ui.motion = false;
            ui.hover = Some(102);
            dv.build(&mut ui);
            let mut pop = Surface::new();
            gfx::paint(&mut pop, &ui.scene, s, th.p.surface, false)?;
            let x = a.x.min(s.px(size.0) - w).max(0);
            let y = (a.y - h - s.px(super::theme::gap::TIGHT)).max(0);
            // SAFETY: two live memory DCs.
            unsafe {
                windows_sys::Win32::Graphics::Gdi::BitBlt(
                    base.dc,
                    x,
                    y,
                    w,
                    h,
                    pop.dc,
                    0,
                    0,
                    windows_sys::Win32::Graphics::Gdi::SRCCOPY,
                );
            }
            Ok(base)
        }
        "overlay-connecting" => ov(Overlay::Connecting),
        "overlay-reconnecting" => ov(Overlay::Reconnecting(std::time::Instant::now() - std::time::Duration::from_secs(5))),
        "overlay-problem" => ov(Overlay::HostProblem(
            "The remote PC shows the lock screen / UAC prompt\nThe image returns after the prompt is closed.".into(),
        )),
        "overlay-ended" => ov(Overlay::Ended("the remote user declined".into())),
        _ => {
            let (mut v, size) = view_of(name)?;
            // Two passes: the first settles measured content (scroll ranges).
            let _ = render_view(v.as_mut(), size, th, dpi)?;
            Ok(render_view(v.as_mut(), size, th, dpi)?.0)
        }
    }
}

fn out_path(base: &Path, dpi: u32) -> PathBuf {
    if dpi == 96 {
        return base.to_path_buf();
    }
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    base.with_file_name(format!("{stem}@{}.png", dpi * 100 / 96))
}

/// CLI entry. Returns the written files.
pub fn run(args: &[String]) -> Result<Vec<PathBuf>, String> {
    const USAGE: &str =
        "usage: --ui-snapshot <screen|all> <dark|light|auto> <out.png|dir> [en|ru] [scale % ...]";
    let [screen, theme, out, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    // Optional language, then optional scales in percent (default 100 and 150).
    let mut dpis = Vec::new();
    for a in rest {
        match a.as_str() {
            "ru" => strings::set_lang(Lang::Ru),
            "en" => strings::set_lang(Lang::En),
            n => match n.parse::<u32>() {
                Ok(pct @ 50..=400) => dpis.push(96 * pct / 100),
                _ => return Err(format!("{USAGE}\nbad argument: {n} (scale 50..400)")),
            },
        }
    }
    if dpis.is_empty() {
        dpis = vec![96, 144];
    }
    let dark = super::theme::resolve_dark(theme, super::host::system_dark());
    let th = Theme::new(dark, Accent::Blue);
    let list: Vec<&str> = if screen == "all" {
        SCREENS.to_vec()
    } else {
        vec![screen.as_str()]
    };
    let mut written = Vec::new();
    for name in list {
        let base = if screen == "all" {
            let lang = if strings::lang() == Lang::Ru {
                "ru"
            } else {
                "en"
            };
            let t = if dark { "dark" } else { "light" };
            PathBuf::from(out).join(format!("{name}-{t}-{lang}.png"))
        } else {
            PathBuf::from(out)
        };
        for &dpi in &dpis {
            let surf = render(name, th, dpi)?;
            let p = out_path(&base, dpi);
            gfx::save_png(&surf, &p, false)?;
            written.push(p);
        }
    }
    Ok(written)
}
