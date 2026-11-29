//! Call window device switcher (2026-11-28): the "audio settings" bar
//! button opens a themed popup (the dropdown framework; two captioned lists
//! "Microphone" / "Speakers", "System default" first, the current device
//! checked). The lists are re-read every time the popup opens (hot-plug). A
//! choice is saved to `[audio] mic_device` / `playback_device` (what
//! `start_audio` reads at the next call) and switches the running call live
//! (`call::Cmd::Devices`: only the stream that changed restarts).

use super::host::MenuItem;
use crate::call::Cmd;
use crate::strings::{S, tr};

/// Menu ids: microphones from `MIC_BASE`, speakers from `SPK_BASE`
/// (+0 = system default, +1.. = the listed devices).
const MIC_BASE: u32 = 1000;
const SPK_BASE: u32 = 2000;

/// Devices as the panel shows them: (id, friendly name).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lists {
    pub mics: Vec<(String, String)>,
    pub speakers: Vec<(String, String)>,
}

impl Lists {
    /// The active endpoints of this PC (read on every open: hot-plug).
    pub fn read() -> Lists {
        Lists {
            mics: archdesk_media_win::win::audio::devices(true),
            speakers: archdesk_media_win::win::audio::devices(false),
        }
    }
}

/// What the call uses now ("" = system default).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Current {
    pub mic: String,
    pub speakers: String,
}

fn section(base: u32, list: &[(String, String)], cur: &str) -> Vec<MenuItem> {
    let mut v = vec![MenuItem::new(base, tr(S::CallDevicesDefault)).check(cur.is_empty())];
    for (i, (id, name)) in list.iter().enumerate() {
        v.push(MenuItem::new(base + 1 + i as u32, name.clone()).check(*id == cur));
    }
    if list.is_empty() {
        v.push(MenuItem::new(base + 999, tr(S::CallDevicesNone)).enable(false));
    }
    v
}

/// The popup: "Microphone" and "Speakers" captions with their lists.
pub fn menu(l: &Lists, cur: &Current) -> Vec<MenuItem> {
    vec![
        MenuItem::submenu(tr(S::CallDevicesMic), section(MIC_BASE, &l.mics, &cur.mic)),
        MenuItem::submenu(
            tr(S::CallDevicesSpeakers),
            section(SPK_BASE, &l.speakers, &cur.speakers),
        ),
    ]
}

/// The devices after choosing menu item `id` (None = nothing changed).
pub fn choose(l: &Lists, cur: &Current, id: u32) -> Option<Current> {
    let pick = |base: u32, list: &[(String, String)]| -> Option<String> {
        match id.checked_sub(base)? {
            0 => Some(String::new()),
            k => list.get(k as usize - 1).map(|d| d.0.clone()),
        }
    };
    let mut next = cur.clone();
    if (MIC_BASE..SPK_BASE).contains(&id) {
        next.mic = pick(MIC_BASE, &l.mics)?;
    } else if id >= SPK_BASE {
        next.speakers = pick(SPK_BASE, &l.speakers)?;
    } else {
        return None;
    }
    (next != *cur).then_some(next)
}

/// The command that switches the running call to `next`.
pub fn command(next: &Current) -> Cmd {
    Cmd::Devices {
        mic: next.mic.clone(),
        speakers: next.speakers.clone(),
    }
}

/// Stores the choice in `[audio]` (read by `start_audio` at the next call).
pub fn persist(cfg: &mut archdesk_config::config::ClientConfig, next: &Current) -> bool {
    let changed = cfg.audio.mic_device != next.mic || cfg.audio.playback_device != next.speakers;
    cfg.audio.mic_device.clone_from(&next.mic);
    cfg.audio.playback_device.clone_from(&next.speakers);
    changed
}

/// Choice `id` from the popup: saves it and switches the call live.
pub fn apply(l: &Lists, cur: &Current, id: u32) {
    let Some(next) = choose(l, cur, id) else {
        return;
    };
    let path = super::config_path();
    if !path.as_os_str().is_empty() {
        match archdesk_config::config::ClientConfig::load_or_create(&path) {
            Ok(mut cfg) => {
                if persist(&mut cfg, &next)
                    && let Err(e) = cfg.save(&path)
                {
                    tracing::warn!(error = %e, "[calls] device choice not saved");
                }
            }
            Err(e) => tracing::warn!(error = %e, "[calls] device choice not saved"),
        }
    }
    crate::call::command(command(&next));
}

/// Demo lists for `--ui-snapshot call-devices`.
pub fn demo() -> (Lists, Current) {
    let d = |id: &str, n: &str| (id.to_owned(), n.to_owned());
    (
        Lists {
            mics: vec![
                d("{mic-1}", "Microphone (Realtek High Definition Audio)"),
                d("{mic-2}", "Headset Microphone (USB Audio)"),
            ],
            speakers: vec![
                d("{spk-1}", "Speakers (Realtek High Definition Audio)"),
                d("{spk-2}", "Headphones (USB Audio)"),
            ],
        },
        Current {
            mic: "{mic-2}".into(),
            speakers: String::new(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(items: &[MenuItem]) -> Vec<u32> {
        super::super::host::flatten_menu(items)
            .into_iter()
            .filter(|i| i.checked)
            .map(|i| i.id)
            .collect()
    }

    #[test]
    fn menu_lists_default_first_and_checks_the_current_devices() {
        let (l, cur) = demo();
        let m = menu(&l, &cur);
        let flat = super::super::host::flatten_menu(&m);
        // Caption, default, 2 mics, caption, default, 2 speakers.
        assert_eq!(flat.len(), 8);
        assert!(!flat[0].enabled && flat[0].text == tr(S::CallDevicesMic));
        assert_eq!(flat[1].id, MIC_BASE);
        assert!(!flat[4].enabled && flat[4].text == tr(S::CallDevicesSpeakers));
        assert_eq!(flat[5].id, SPK_BASE);
        assert_eq!(checked(&m), vec![MIC_BASE + 2, SPK_BASE]);
        // No devices: a disabled "none" row, default still offered.
        let m = menu(&Lists::default(), &Current::default());
        let flat = super::super::host::flatten_menu(&m);
        assert!(
            flat.iter()
                .any(|i| !i.enabled && i.text.contains(tr(S::CallDevicesNone)))
        );
        assert_eq!(checked(&m), vec![MIC_BASE, SPK_BASE]);
    }

    #[test]
    fn choosing_updates_the_state_persists_and_restarts_only_what_changed() {
        let (l, cur) = demo();
        // Same device again: nothing to do.
        assert_eq!(choose(&l, &cur, MIC_BASE + 2), None);
        assert_eq!(choose(&l, &cur, 7), None);
        assert_eq!(choose(&l, &cur, MIC_BASE + 99), None);
        // Another microphone: only the microphone restarts.
        let next = choose(&l, &cur, MIC_BASE + 1).unwrap();
        assert_eq!(next.mic, "{mic-1}");
        assert_eq!(next.speakers, "");
        assert_eq!(
            crate::call::device_restarts((&cur.mic, &cur.speakers), (&next.mic, &next.speakers)),
            (true, false)
        );
        match command(&next) {
            Cmd::Devices { mic, speakers } => {
                assert_eq!((mic.as_str(), speakers.as_str()), ("{mic-1}", ""))
            }
            c => panic!("unexpected {c:?}"),
        }
        let mut cfg = archdesk_config::config::ClientConfig::default();
        assert!(persist(&mut cfg, &next));
        assert_eq!(cfg.audio.mic_device, "{mic-1}");
        assert!(!persist(&mut cfg, &next));
        // New speakers: playback restarts, and the microphone too (the echo
        // canceller's reference moved).
        let next = choose(&l, &cur, SPK_BASE + 2).unwrap();
        assert_eq!(next.speakers, "{spk-2}");
        assert_eq!(
            crate::call::device_restarts((&cur.mic, &cur.speakers), (&next.mic, &next.speakers)),
            (true, true)
        );
        // Back to the system default microphone.
        let next = choose(&l, &cur, MIC_BASE).unwrap();
        assert_eq!(next.mic, "");
    }
}
