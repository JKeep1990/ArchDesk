//! Device lists and camera state for calls and Settings: which camera to
//! use (the remembered one, else the next usable), a clear status when there
//! is none / it is busy / privacy blocks it, the Windows privacy page, and a
//! debounce for hot-plug notifications. Pure logic is tested with fake lists.

use std::time::{Duration, Instant};

use archdesk_media_win::win::camera::{CameraError, CameraInfo, Privacy};

use crate::strings::{S, tr, trf};

/// What the UI says about the camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CamStatus {
    Ready(String),
    /// Windows reports no camera at all.
    NoDevice,
    /// Only DirectShow-only (virtual) cameras: listed, not usable.
    NotUsable(String),
    Blocked(Privacy),
    Busy(String),
    Error(String),
}

/// The remembered camera when present and usable, else the next usable one.
pub fn pick<'a>(list: &'a [CameraInfo], saved: &str) -> Option<&'a CameraInfo> {
    list.iter()
        .find(|c| c.usable && !saved.is_empty() && c.id == saved)
        .or_else(|| list.iter().find(|c| c.usable))
}

/// Status from the device list, the privacy settings and the last open error.
pub fn status(
    list: &[CameraInfo],
    saved: &str,
    privacy: Privacy,
    open: Option<&CameraError>,
) -> CamStatus {
    if privacy != Privacy::Allowed {
        return CamStatus::Blocked(privacy);
    }
    match open {
        Some(CameraError::Blocked) => return CamStatus::Blocked(Privacy::DesktopAppsDenied),
        Some(CameraError::Busy) => {
            return CamStatus::Busy(
                pick(list, saved)
                    .map(|c| c.name.clone())
                    .unwrap_or_default(),
            );
        }
        Some(CameraError::Other(e)) => return CamStatus::Error(e.clone()),
        Some(CameraError::None) | None => {}
    }
    match pick(list, saved) {
        Some(c) => CamStatus::Ready(c.name.clone()),
        None if list.is_empty() => CamStatus::NoDevice,
        None => CamStatus::NotUsable(
            list.iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
    }
}

pub fn status_text(s: &CamStatus) -> String {
    match s {
        CamStatus::Ready(n) => trf(S::CamReady, &[n]),
        CamStatus::NoDevice => tr(S::CamNoDevice).into(),
        CamStatus::NotUsable(n) => trf(S::CamNotUsable, &[n]),
        CamStatus::Blocked(Privacy::Policy) => tr(S::CamPolicy).into(),
        CamStatus::Blocked(Privacy::DeviceOff) => tr(S::CamDeviceOff).into(),
        CamStatus::Blocked(_) => tr(S::CamBlocked).into(),
        CamStatus::Busy(n) => trf(S::CamBusy, &[n]),
        CamStatus::Error(e) => e.clone(),
    }
}

/// Windows Settings > Privacy > Camera.
pub fn open_privacy_settings() {
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let uri: Vec<u16> = "ms-settings:privacy-webcam\0".encode_utf16().collect();
    // SAFETY: NUL-terminated strings; no window needed.
    unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            uri.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
    }
}

/// Hot-plug storms (several notifications per device): refresh once.
#[derive(Debug, Default)]
pub struct Debounce {
    at: Option<Instant>,
}

pub const DEBOUNCE: Duration = Duration::from_millis(600);

impl Debounce {
    pub fn poke(&mut self, now: Instant) {
        self.at = Some(now);
    }
    /// True once, `DEBOUNCE` after the last poke.
    pub fn due(&mut self, now: Instant) -> bool {
        match self.at {
            Some(t) if now.saturating_duration_since(t) >= DEBOUNCE => {
                self.at = None;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cam(id: &str, usable: bool) -> CameraInfo {
        CameraInfo {
            name: format!("Cam {id}"),
            id: id.into(),
            usable,
            ..Default::default()
        }
    }

    #[test]
    fn picks_and_statuses_with_fake_lists() {
        let none: Vec<CameraInfo> = Vec::new();
        assert_eq!(
            status(&none, "", Privacy::Allowed, None),
            CamStatus::NoDevice
        );
        let one = vec![cam("a", true)];
        assert_eq!(
            status(&one, "", Privacy::Allowed, None),
            CamStatus::Ready("Cam a".into())
        );
        let two = vec![cam("a", true), cam("b", true)];
        assert_eq!(pick(&two, "b").unwrap().id, "b");
        // Hot-plug: the saved camera is gone -> the next one; back -> it again.
        let unplugged = vec![cam("a", true)];
        assert_eq!(pick(&unplugged, "b").unwrap().id, "a");
        assert_eq!(pick(&two, "b").unwrap().id, "b");
        assert_eq!(
            status(&two, "b", Privacy::Allowed, Some(&CameraError::Busy)),
            CamStatus::Busy("Cam b".into())
        );
        assert_eq!(
            status(&two, "", Privacy::DesktopAppsDenied, None),
            CamStatus::Blocked(Privacy::DesktopAppsDenied)
        );
        assert_eq!(
            status(&two, "", Privacy::Allowed, Some(&CameraError::Blocked)),
            CamStatus::Blocked(Privacy::DesktopAppsDenied)
        );
        let virt = vec![cam("obs", false)];
        assert_eq!(pick(&virt, "obs"), None);
        assert!(matches!(
            status(&virt, "", Privacy::Allowed, None),
            CamStatus::NotUsable(_)
        ));
        let mut d = Debounce::default();
        let t = Instant::now();
        assert!(!d.due(t));
        d.poke(t);
        d.poke(t + Duration::from_millis(100));
        assert!(!d.due(t + Duration::from_millis(500)));
        assert!(d.due(t + Duration::from_millis(800)));
        assert!(!d.due(t + Duration::from_secs(2)));
    }
}
