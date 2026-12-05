//! 1.16 anti-abuse hardware hint (`RegisterRequest.hw_hint`, `Hello.hw_hint`).
//!
//! `archdesk_proto::auth::hw_hint(server host, MachineGuid)`: a salted
//! SHA-256 of the Windows `MachineGuid` (set at install, survives reboots and
//! user changes). The raw GUID never leaves the PC, and no MAC address or
//! serial number is read. The server host is part of the salt, so different
//! servers see unrelated values. Nothing is sent to a loopback server
//! (development / tests). The server treats it as a soft signal only.

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid` (64-bit view).
fn machine_guid() -> Option<String> {
    let (k, v) = (
        wide(r"SOFTWARE\Microsoft\Cryptography"),
        wide("MachineGuid"),
    );
    let mut buf = vec![0u16; 128];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: valid NUL-terminated strings and a buffer of `len` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let n = buf.iter().position(|c| *c == 0).unwrap_or(0);
    let s = String::from_utf16_lossy(&buf[..n]);
    (!s.trim().is_empty()).then_some(s)
}

/// Host part of a server URL (`wss://Host:443/archdesk/ws` -> `host`).
pub fn server_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let hostport = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match hostport.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => hostport.rsplit_once(':').map_or(hostport, |(h, _)| h),
    };
    host.trim().to_ascii_lowercase()
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The hint for `server_url` (empty: unavailable or a loopback server).
pub fn for_server(server_url: &str) -> Vec<u8> {
    let host = server_host(server_url);
    if host.is_empty() || is_loopback(&host) {
        return Vec::new();
    }
    machine_guid()
        .map(|g| archdesk_proto::auth::hw_hint(&host, &g).to_vec())
        .unwrap_or_default()
}

/// Lowercase hex (`GET /api/v1/register?hw=`).
#[allow(dead_code)] // the same encoding lives in archdesk_signal::hex (registration)
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_extraction_and_loopback_skip() {
        assert_eq!(server_host("wss://Example.org/archdesk/ws"), "example.org");
        assert_eq!(server_host("wss://example.org:8443/ws"), "example.org");
        assert_eq!(server_host("ws://[::1]:9000/ws"), "::1");
        assert_eq!(server_host("https://h?x=1"), "h");
        assert!(for_server("ws://127.0.0.1:5000/ws").is_empty());
        assert!(for_server("ws://localhost:5000/ws").is_empty());
        assert!(for_server("ws://[::1]:5000/ws").is_empty());
        // A real host: 32 bytes when the machine has a MachineGuid, stable,
        // different per server.
        let a = for_server("wss://example.org/ws");
        if machine_guid().is_some() {
            assert_eq!(a.len(), 32);
            assert_eq!(a, for_server("wss://EXAMPLE.org:443/archdesk/ws"));
            assert_ne!(a, for_server("wss://example.net/ws"));
            let g = machine_guid().unwrap();
            assert!(!hex(&a).contains(&g.replace('-', "").to_ascii_lowercase()));
        }
        assert_eq!(hex(&[0xab, 1]), "ab01");
    }
}
