//! In-app update: the main window banner (pure model + drawing) and the
//! background steps (check, download, install) that drive
//! [`crate::updates::State`]. Every step ends with `WM_APP_UPDATE` to the
//! main window, which copies the state and decides the next step.

use crate::strings::{S, tr, trf};
use crate::updates::{self, Phase, State, UpdErr, Update};

use super::icons::Icon;
use super::layout::{Col, Rect, Row};
use super::scene::{Align, Btn, Id, Ui};
use super::theme::{gap, icon, radius, size, ts};

/// Main window -> "an update step finished".
pub(crate) const WM_APP_UPDATE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 63;

/// Banner buttons (main window ids).
pub const UPD_GO: Id = 40;
pub const UPD_CLOSE: Id = 41;
pub const UPD_SETTINGS: Id = 42;

/// First background check after start, then every 24 h.
pub const FIRST_CHECK_MS: u32 = 30_000;
pub const CHECK_EVERY_MS: u32 = 24 * 60 * 60 * 1000;
/// After an update: the service check runs this long after the window is up.
pub const SERVICE_CHECK_MS: u32 = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warn,
    Success,
    Error,
}

/// What the banner shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Banner {
    pub text: String,
    pub tone: Tone,
    /// (id, label, enabled)
    pub action: Option<(Id, String, bool)>,
    /// Tooltip of a disabled action.
    pub hint: Option<String>,
    /// Download progress 0..1 (None = no bar).
    pub progress: Option<f32>,
    /// A "Hide" button.
    pub close: bool,
}

fn busy_text(base: String, busy: bool) -> String {
    if busy {
        format!("{base} \u{00b7} {}", tr(S::UpdBusy))
    } else {
        base
    }
}

/// The banner for `s`; `busy` = a remote session (either role) or a call
/// runs: "Update" / "Restart" is disabled with a hint.
pub fn banner(s: &State, busy: bool) -> Option<Banner> {
    let b = |text: String, tone: Tone| Banner {
        text,
        tone,
        action: None,
        hint: None,
        progress: None,
        close: false,
    };
    let go = |label: S| Some((UPD_GO, tr(label).to_owned(), !busy));
    let hint = busy.then(|| tr(S::TipUpdBusy).to_owned());
    if s.service_stale.is_some() && !s.dismissed && !s.phase.working() {
        return Some(Banner {
            action: Some((UPD_SETTINGS, tr(S::UpdOpenSettings).to_owned(), true)),
            close: true,
            ..b(tr(S::UpdSvcOld).to_owned(), Tone::Warn)
        });
    }
    Some(match &s.phase {
        Phase::Idle | Phase::Checking | Phase::UpToDate | Phase::CheckFailed(_) => return None,
        Phase::Available(u) => Banner {
            action: go(S::UpdGo),
            hint,
            ..b(
                busy_text(trf(S::UpdBannerAvailable, &[&u.version]), busy),
                Tone::Info,
            )
        },
        Phase::Downloading {
            version,
            done,
            total,
        } => {
            let frac = total
                .filter(|t| *t > 0)
                .map(|t| (*done as f64 / t as f64).clamp(0.0, 1.0) as f32);
            let text = match frac {
                Some(f) => trf(
                    S::UpdDownloading,
                    &[version, &((f * 100.0).floor() as u32).to_string()],
                ),
                None => trf(S::UpdDownloadingN, &[version]),
            };
            Banner {
                progress: Some(frac.unwrap_or(0.0)),
                ..b(text, Tone::Info)
            }
        }
        Phase::Verifying(v) => b(trf(S::UpdVerifying, &[v]), Tone::Info),
        Phase::Ready(u, _) => Banner {
            action: go(S::UpdRestart),
            hint,
            ..b(busy_text(trf(S::UpdReady, &[&u.version]), busy), Tone::Info)
        },
        Phase::Installing(v) | Phase::Restarting(v) => b(trf(S::UpdInstalling, &[v]), Tone::Info),
        Phase::Failed { err, retry } => Banner {
            action: retry.as_ref().and(go(S::RetryBtn)),
            hint: retry.as_ref().and(hint),
            close: true,
            ..b(trf(S::UpdFailed, &[&err.text()]), Tone::Error)
        },
        Phase::Updated(v) if !s.dismissed => Banner {
            close: true,
            ..b(trf(S::UpdDone, &[v]), Tone::Success)
        },
        Phase::Updated(_) => return None,
    })
}

/// Settings > About: one status line for the update row.
pub fn about_status(s: &State, now_ms: u64) -> String {
    let last = trf(
        S::UpdLastCheck,
        &[&crate::strings::ago(s.last_check_ms, now_ms)],
    );
    let what = match &s.phase {
        Phase::Checking => return tr(S::UpdChecking).to_owned(),
        Phase::CheckFailed(e) if e.is_setup() => return e.text(),
        Phase::CheckFailed(e) => trf(S::UpdFailed, &[&e.text()]),
        Phase::Idle => return last,
        Phase::UpToDate | Phase::Updated(_) => tr(S::UpdUpToDateShort).to_owned(),
        Phase::Available(u) | Phase::Ready(u, _) => trf(S::UpdAvailableShort, &[&u.version]),
        Phase::Failed { retry: Some(u), .. } => trf(S::UpdAvailableShort, &[&u.version]),
        Phase::Failed { err, .. } => trf(S::UpdFailed, &[&err.text()]),
        Phase::Downloading { version, .. }
        | Phase::Verifying(version)
        | Phase::Installing(version)
        | Phase::Restarting(version) => trf(S::UpdAvailableShort, &[version]),
    };
    format!("{last} \u{00b7} {what}")
}

/// Draws `bn` as a full-width row at the top of `c` (same shape as the
/// connection banner); a text that does not fit on one line wraps and the
/// banner grows (failure reasons stay readable).
pub fn draw(ui: &mut Ui, c: &mut Col, x: i32, w: i32, bn: &Banner) {
    let p = ui.th.p;
    let (pad, g) = (ui.px(gap::CONTROL_X), ui.px(gap::INLINE));
    let isz = ui.px(icon::S);
    let small = ui.px(size::SMALL);
    let close = bn.close.then(|| tr(S::UpdDismiss));
    let buttons_w: i32 = close
        .iter()
        .map(|l| ui.button_w(l, None, ts::SMALL_STRONG) + g)
        .chain(
            bn.action
                .iter()
                .map(|(_, l, _)| ui.button_w(l, None, ts::SMALL_STRONG) + g),
        )
        .sum();
    let text_w = (w - 2 * pad - isz - g - buttons_w).max(0);
    let one_line = ui.text_w(&bn.text, ts::SMALL) <= text_w;
    let text_h = ui.text_h(&bn.text, ts::SMALL, text_w);
    let bh = if one_line {
        ui.px(size::LARGE)
    } else {
        ui.grid_up(text_h + 2 * pad).max(ui.px(size::LARGE))
    };
    let r = c.next_gap(bh, ui.px(gap::FIELD));
    let r = Rect::new(x, r.y, w, bh);
    let (bg, fg, ic) = match bn.tone {
        Tone::Info => (p.accent_soft, p.accent, Icon::Download),
        Tone::Warn => (p.warning_soft, p.warning, Icon::Alert),
        Tone::Error => (p.danger_soft, p.danger, Icon::Alert),
        Tone::Success => (p.success.alpha(0.18), p.success, Icon::Check),
    };
    ui.fill(r, bg, ui.px(radius::MD));
    let mut row = Row::new(r.pad(pad, 0, pad, 0), g);
    let ir = row.left_item(isz, isz);
    ui.icon(ir, ic, fg);
    if let Some(l) = close {
        let bw = ui.button_w(l, None, ts::SMALL_STRONG);
        let br = row.right_item(bw, small);
        ui.button(UPD_CLOSE, br, l, Btn::Ghost, None, ts::SMALL_STRONG, true);
    }
    if let Some((id, label, enabled)) = &bn.action {
        let kind = if *id == UPD_GO {
            Btn::Primary
        } else {
            Btn::Secondary
        };
        let bw = ui.button_w(label, None, ts::SMALL_STRONG);
        let br = row.right_item(bw, small);
        ui.button(*id, br, label, kind, None, ts::SMALL_STRONG, *enabled);
        if let Some(h) = &bn.hint {
            ui.tip(*id, h);
        }
    }
    if one_line {
        ui.text_mid_clip(row.rest, &bn.text, ts::SMALL, fg, Align::Left);
    } else {
        let tr_ = Rect::new(row.rest.x, r.y + (bh - text_h) / 2, row.rest.w, text_h);
        ui.text_wrap(tr_, &bn.text, ts::SMALL, fg);
    }
    if let Some(f) = bn.progress {
        let th = ui.px(size::SLIDER_TRACK);
        let inset = ui.px(radius::MD);
        let track = Rect::new(r.x + inset, r.bottom() - th, r.w - 2 * inset, th);
        ui.fill(track, fg.alpha(0.18), ui.px(radius::FULL));
        let fw = ((track.w as f32) * f.clamp(0.0, 1.0)).round() as i32;
        if fw > 0 {
            ui.fill(Rect::new(track.x, track.y, fw, th), fg, ui.px(radius::FULL));
        }
    }
}

// ------------------------------------------------------------ the steps

fn post() {
    super::post_main(WM_APP_UPDATE);
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        tracing::warn!(error = %e, "update thread not started");
    }
}

/// A check in the background (`manual`: Settings button, shows "Checking…").
pub fn start_check(cfg: archdesk_config::config::ClientConfig, manual: bool) {
    let go = updates::with_state(|s| {
        if s.phase.working() || s.phase == Phase::Checking {
            return false;
        }
        if manual {
            s.phase = Phase::Checking;
        }
        true
    });
    if !go {
        return;
    }
    if manual {
        post();
    }
    spawn("update-check", move || {
        let r = updates::check_now(&cfg);
        match &r {
            Ok(Some(u)) => tracing::info!(version = %u.version, "update available"),
            Ok(None) => tracing::info!("update check: up to date"),
            Err(e @ (UpdErr::NoKey | UpdErr::BadKey)) => {
                tracing::warn!(reason = %e.text(), "update check skipped")
            }
            Err(e) => tracing::info!(reason = %e.text(), "update check failed"),
        }
        let now = archdesk_config::now_ms();
        updates::with_state(|s| {
            // A silent check that fails keeps a notice / offer on screen.
            let shown = matches!(
                s.phase,
                Phase::Failed { .. } | Phase::Updated(_) | Phase::Available(_)
            );
            if !manual && r.is_err() && shown {
                s.last_check_ms = Some(now);
            } else {
                updates::apply_check(s, r, now);
            }
        });
        post();
    });
}

/// Download + verification of `u` (click on "Update").
pub fn start_download(u: Update) {
    updates::with_state(|s| {
        s.phase = Phase::Downloading {
            version: u.version.clone(),
            done: 0,
            total: u.size,
        };
    });
    post();
    spawn("update-download", move || {
        let base = updates::install::updates_dir();
        updates::install::prune_downloads(&base, &u.version);
        let mut last = std::time::Instant::now();
        let mut progress = |done: u64, total: Option<u64>| {
            if last.elapsed() >= std::time::Duration::from_millis(150) {
                last = std::time::Instant::now();
                updates::with_state(|s| {
                    if let Phase::Downloading {
                        done: d, total: t, ..
                    } = &mut s.phase
                    {
                        *d = done;
                        *t = total.or(*t);
                    }
                });
                post();
            }
        };
        let r = updates::install::download(&u, &base, &mut progress);
        updates::with_state(|s| {
            s.phase = match r {
                Ok(file) => {
                    tracing::info!(version = %u.version, file = %file.display(), "update downloaded and verified");
                    Phase::Ready(u.clone(), file)
                }
                Err(e) => {
                    tracing::warn!(version = %u.version, reason = %e.text(), "update download failed");
                    Phase::Failed {
                        err: e,
                        retry: Some(u.clone()),
                    }
                }
            };
        });
        post();
    });
}

/// Swap + restart (module docs of `updates::install`). On success the
/// phase becomes `Restarting` and the main window closes this process.
pub fn start_install(u: Update, file: std::path::PathBuf) {
    updates::with_state(|s| s.phase = Phase::Installing(u.version.clone()));
    post();
    spawn("update-install", move || {
        let r = (|| {
            let exe = std::env::current_exe().map_err(|e| UpdErr::Install(e.to_string()))?;
            let ack = updates::install::AckEvent::create().map_err(UpdErr::Install)?;
            let passthrough: Vec<String> = std::env::args().skip(1).collect();
            let args =
                updates::install::new_args(&passthrough, env!("CARGO_PKG_VERSION"), &ack.name);
            let mut l = updates::install::RealLauncher { ack };
            updates::install::swap(&exe, &file, &u.sha256, &args, &mut l)
        })();
        updates::with_state(|s| {
            s.phase = match r {
                Ok(()) => {
                    tracing::info!(version = %u.version, "update installed: the new version runs, exiting");
                    Phase::Restarting(u.version.clone())
                }
                Err(e) => {
                    tracing::warn!(version = %u.version, reason = %e.text(), "update install failed");
                    let retry = (!matches!(e, UpdErr::NotWritable(_))).then(|| u.clone());
                    Phase::Failed { err: e, retry }
                }
            };
        });
        post();
    });
}

/// New process started by an update: tell the old one the window is up,
/// delete `P.old`, show "Updated to". Returns true when the service check
/// should follow.
pub fn on_window_up() -> bool {
    let st = updates::startup();
    if let Some(ack) = &st.ack
        && let Err(e) = updates::install::signal_ack(ack)
    {
        tracing::warn!(error = %e, "update ack not signalled");
    }
    let Some(from) = st.updated_from else {
        return false;
    };
    tracing::info!(from = %from, to = env!("CARGO_PKG_VERSION"), "started by an update");
    updates::install::cleanup_old_exe();
    updates::with_state(|s| {
        s.phase = Phase::Updated(env!("CARGO_PKG_VERSION").into());
        s.dismissed = false;
    });
    true
}

/// After an update: the service gets this exe too when it runs another
/// one (UAC; blocks like Settings > Security does). Declined / failed =
/// "the service stayed on the old version" + retry in Settings > About.
pub fn update_service_if_needed(data: &archdesk_config::paths::DataDir, ask: bool) -> bool {
    if !updates::install::service_outdated() {
        updates::with_state(|s| s.service_stale = None);
        return false;
    }
    if !ask {
        updates::with_state(|s| {
            s.service_stale.get_or_insert_with(String::new);
        });
        return true;
    }
    let r = updates::install::update_service(data);
    updates::with_state(|s| match &r {
        Ok(_) => {
            tracing::info!("service updated to this version");
            s.service_stale = None;
        }
        Err(e) => {
            tracing::warn!(error = %e, "service not updated");
            s.service_stale = Some(e.clone());
            s.dismissed = false;
        }
    });
    post();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strings::{Lang, set_lang};

    fn upd(v: &str) -> Update {
        Update {
            version: v.into(),
            url: format!("https://desk.example.org/archdesk/dl/updates/ArchDesk-{v}.exe"),
            sha256: "ab".repeat(32),
            size: Some(1000),
        }
    }

    fn st(phase: Phase) -> State {
        State {
            phase,
            ..State::default()
        }
    }

    /// Banner states; "Update" / "Restart" / "Retry" are disabled with a
    /// hint while a session or a call runs.
    #[test]
    fn banner_follows_the_phase_and_is_disabled_while_busy() {
        let _g = crate::ui::tests::ui_guard();
        set_lang(Lang::En);
        for p in [Phase::Idle, Phase::Checking, Phase::UpToDate] {
            assert_eq!(banner(&st(p), false), None);
        }
        assert_eq!(banner(&st(Phase::CheckFailed(UpdErr::NoKey)), false), None);
        let a = banner(&st(Phase::Available(upd("9.1.0"))), false).unwrap();
        assert_eq!(a.text, "Update available: 9.1.0");
        assert_eq!(a.action, Some((UPD_GO, "Update".into(), true)));
        assert_eq!(a.hint, None);
        let busy = banner(&st(Phase::Available(upd("9.1.0"))), true).unwrap();
        assert_eq!(busy.action, Some((UPD_GO, "Update".into(), false)));
        assert!(busy.hint.is_some() && busy.text.contains("finish the session"));
        let d = banner(
            &st(Phase::Downloading {
                version: "9.1.0".into(),
                done: 250,
                total: Some(1000),
            }),
            false,
        )
        .unwrap();
        assert_eq!(d.progress, Some(0.25));
        assert!(d.text.contains("25 %") && d.action.is_none());
        let v = banner(&st(Phase::Verifying("9.1.0".into())), false).unwrap();
        assert!(v.action.is_none() && v.progress.is_none());
        let i = banner(&st(Phase::Installing("9.1.0".into())), true).unwrap();
        assert!(i.action.is_none());
        let r = banner(&st(Phase::Ready(upd("9.1.0"), "x".into())), true).unwrap();
        assert_eq!(r.action, Some((UPD_GO, "Restart".into(), false)));
        let f = banner(
            &st(Phase::Failed {
                err: UpdErr::Hash,
                retry: Some(upd("9.1.0")),
            }),
            false,
        )
        .unwrap();
        assert_eq!(f.tone, Tone::Error);
        assert!(f.text.contains("checksum") && f.close);
        assert_eq!(f.action.map(|a| (a.0, a.2)), Some((UPD_GO, true)));
        let nw = banner(
            &st(Phase::Failed {
                err: UpdErr::NotWritable("C:\\Program Files\\ArchDesk".into()),
                retry: None,
            }),
            false,
        )
        .unwrap();
        assert!(nw.action.is_none() && nw.text.contains("Program Files"));
        let done = banner(&st(Phase::Updated("9.1.0".into())), false).unwrap();
        assert_eq!(
            (done.tone, done.text.as_str()),
            (Tone::Success, "Updated to 9.1.0")
        );
        let mut hidden = st(Phase::Updated("9.1.0".into()));
        hidden.dismissed = true;
        assert_eq!(banner(&hidden, false), None);
        // The service notice wins over "Updated to" and links to Settings.
        let mut svc = st(Phase::Updated("9.1.0".into()));
        svc.service_stale = Some("elevation was cancelled".into());
        let s = banner(&svc, false).unwrap();
        assert_eq!(s.text, "The service stayed on the old version");
        assert_eq!(s.action.map(|a| a.0), Some(UPD_SETTINGS));
        // Russian texts.
        set_lang(Lang::Ru);
        let ru = banner(&st(Phase::Available(upd("9.1.0"))), false).unwrap();
        assert_eq!(ru.text, "Доступно обновление 9.1.0");
        assert_eq!(ru.action.map(|a| a.1), Some("Обновить".to_owned()));
        set_lang(Lang::En);
    }

    #[test]
    fn about_status_text() {
        let _g = crate::ui::tests::ui_guard();
        set_lang(Lang::En);
        let now = 10 * 60_000;
        assert_eq!(
            about_status(&st(Phase::CheckFailed(UpdErr::NoKey)), now),
            "This build has no update key: updates are off"
        );
        assert_eq!(about_status(&st(Phase::Checking), now), "Checking…");
        let mut s = st(Phase::UpToDate);
        s.last_check_ms = Some(now - 3 * 60_000);
        assert_eq!(about_status(&s, now), "Last check: 3 min ago · up to date");
        s.phase = Phase::Available(upd("9.1.0"));
        assert!(about_status(&s, now).ends_with("version 9.1.0 is available"));
        assert_eq!(about_status(&st(Phase::Idle), now), "Last check: never");
    }

    /// A check result never replaces a running download or a ready file.
    #[test]
    fn check_results_keep_running_steps() {
        let _g = crate::ui::tests::ui_guard();
        let mut s = st(Phase::Downloading {
            version: "9.1.0".into(),
            done: 1,
            total: None,
        });
        updates::apply_check(&mut s, Ok(None), 5);
        assert!(matches!(s.phase, Phase::Downloading { .. }));
        assert_eq!(s.last_check_ms, Some(5));
        let mut s = st(Phase::Updated("9.1.0".into()));
        updates::apply_check(&mut s, Ok(None), 6);
        assert_eq!(s.phase, Phase::Updated("9.1.0".into()));
        updates::apply_check(&mut s, Ok(Some(upd("9.2.0"))), 7);
        assert_eq!(s.phase, Phase::Available(upd("9.2.0")));
        updates::apply_check(&mut s, Err(UpdErr::Net("x".into())), 8);
        assert!(matches!(s.phase, Phase::CheckFailed(UpdErr::Net(_))));
    }
}
