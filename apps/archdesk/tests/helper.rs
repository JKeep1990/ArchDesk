//! Smoke test of the service helper process (M5) as a normal user: inherited
//! anonymous pipes, Open -> VideoConfig + screens + video, End -> exit.
//! Needs an interactive desktop: `cargo test -p archdesk --test helper -- --ignored`.
#![cfg(windows)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::FromRawHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Pipes::CreatePipe;

fn pipe() -> (HANDLE, HANDLE) {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: valid out-params.
    assert_ne!(unsafe { CreatePipe(&mut r, &mut w, &sa, 1 << 20) }, 0);
    (r, w)
}

fn send(w: &mut File, ty: u8, payload: &[u8]) {
    let mut m = ((payload.len() + 1) as u32).to_le_bytes().to_vec();
    m.push(ty);
    m.extend_from_slice(payload);
    w.write_all(&m).unwrap();
}

fn recv(r: &mut File) -> Option<(u8, Vec<u8>)> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).ok()?;
    let mut b = vec![0u8; u32::from_le_bytes(len) as usize];
    r.read_exact(&mut b).ok()?;
    let ty = b.remove(0);
    Some((ty, b))
}

#[test]
#[ignore = "needs an interactive desktop (screen capture)"]
fn helper_captures_and_exits_on_end() {
    let (down_r, down_w) = pipe();
    let (up_r, up_w) = pipe();
    // SAFETY: our ends must not be inherited.
    unsafe {
        SetHandleInformation(down_w, HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(up_r, HANDLE_FLAG_INHERIT, 0);
    }
    let dir = std::env::temp_dir().join(format!("archdesk-helper-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ArchDesk"))
        .arg("--config")
        .arg(dir.join("ArchDesk.toml"))
        .arg("--helper")
        .arg("--ipc")
        .arg(format!("{},{}", down_r as usize, up_w as usize))
        .spawn()
        .unwrap();
    // SAFETY: handles owned here; the child has its own copies.
    let (mut w, mut r) = unsafe {
        windows_sys::Win32::Foundation::CloseHandle(down_r);
        windows_sys::Win32::Foundation::CloseHandle(up_w);
        (
            File::from_raw_handle(down_w as _),
            File::from_raw_handle(up_r as _),
        )
    };
    // Open: tile codec, auto encoder, 15 fps, 2000 kbit/s, 720p.
    let mut open = vec![1u8, 0];
    for v in [15u32, 2000, 720] {
        open.extend_from_slice(&v.to_le_bytes());
    }
    send(&mut w, 1, &open);
    let t = Instant::now();
    let (mut config, mut screens, mut video) = (false, false, false);
    while t.elapsed() < Duration::from_secs(20) && !(config && screens && video) {
        let Some((ty, _)) = recv(&mut r) else { break };
        match ty {
            1 => config = true,
            2 => screens = true,
            3 => video = true,
            _ => {}
        }
    }
    send(&mut w, 12, &[]); // End
    drop(w);
    let t = Instant::now();
    let mut exited = false;
    while t.elapsed() < Duration::from_secs(5) {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !exited {
        let _ = child.kill();
    }
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        config && screens && video,
        "config {config} screens {screens} video {video}"
    );
    assert!(exited, "helper must exit when the service closes the pipe");
}
