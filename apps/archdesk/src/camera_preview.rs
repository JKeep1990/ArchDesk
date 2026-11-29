//! Settings > Audio camera preview: the selected camera, small, only while
//! the user shows it on the Audio tab (Windows shows its camera light).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::call_video::VideoFrame;

#[cfg_attr(test, allow(dead_code))]
struct Running {
    stop: Arc<AtomicBool>,
    dev: String,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
/// Latest picture, or the error text.
static LATEST: Mutex<Option<Result<VideoFrame, String>>> = Mutex::new(None);

/// Runs the preview of `dev` ("" = first camera); restarts on a change.
#[cfg_attr(test, allow(dead_code))]
pub fn ensure(dev: &str) {
    let Ok(mut g) = RUNNING.lock() else { return };
    if g.as_ref().is_some_and(|r| r.dev == dev) {
        return;
    }
    if let Some(r) = g.take() {
        r.stop.store(true, Ordering::Relaxed);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (s2, d2) = (Arc::clone(&stop), dev.to_owned());
    let _ = std::thread::Builder::new()
        .name("camera-preview".into())
        .spawn(move || {
            let src = (crate::call_video::camera_factory())(&d2, 320, 180, 15);
            let mut src = match src {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut l) = LATEST.lock() {
                        *l = Some(Err(e));
                    }
                    return;
                }
            };
            let (w, h) = src.size();
            while !s2.load(Ordering::Relaxed) {
                match src.read() {
                    Ok(Some(f)) => {
                        let (pw, ph, px) = archdesk_media_win::win::camera::nv12_to_bgra(
                            &f, w as usize, h as usize, w as usize, h as usize, 192, 108,
                        );
                        if let Ok(mut l) = LATEST.lock() {
                            *l = Some(Ok(VideoFrame {
                                w: pw as u32,
                                h: ph as u32,
                                px: Arc::new(px),
                            }));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if let Ok(mut l) = LATEST.lock() {
                            *l = Some(Err(e));
                        }
                        return;
                    }
                }
            }
        });
    *g = Some(Running {
        stop,
        dev: dev.to_owned(),
    });
}

/// Stops the preview (the camera is released).
pub fn stop() {
    if let Ok(mut g) = RUNNING.lock()
        && let Some(r) = g.take()
    {
        r.stop.store(true, Ordering::Relaxed);
    }
    if let Ok(mut l) = LATEST.lock() {
        *l = None;
    }
}

/// Latest preview picture or error.
pub fn latest() -> Option<Result<VideoFrame, String>> {
    LATEST.lock().ok()?.clone()
}
