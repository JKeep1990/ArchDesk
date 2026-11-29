//! HTTP(S) and WebSocket client over WinHTTP (ARCHITECTURE §2.3: no TLS
//! stack in the exe; SChannel and the system proxy settings come for free).
//! Synchronous API; one `recv` and one `send` may run concurrently on a
//! WebSocket (WinHTTP allows one outstanding operation of each kind).

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::*;

/// Upper bound of an HTTP response body / WebSocket message we accept.
const MAX_BODY: usize = 1024 * 1024;
const MAX_WS_MSG: usize = 64 * 1024;

struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle returned by WinHTTP, closed exactly once.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

// SAFETY: WinHTTP handles may be used from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fail(what: &str) -> String {
    // SAFETY: trivial FFI call.
    let code = unsafe { GetLastError() };
    format!("{what} failed (WinHTTP error {code})")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Plain http/ws allowed: loopback hosts, or `ARCHDESK_ALLOW_INSECURE=1`.
pub fn insecure_ok(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).to_ascii_lowercase();
    h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
        || std::env::var("ARCHDESK_ALLOW_INSECURE").is_ok_and(|v| v == "1")
}

/// Parses `http(s)://` and `ws(s)://` URLs (`host[:port][/path]`, `[v6]` hosts).
pub fn parse_url(s: &str) -> Result<Url, String> {
    let (scheme, rest) = s
        .split_once("://")
        .ok_or_else(|| format!("'{s}' is not a URL"))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => true,
        "http" | "ws" => false,
        other => return Err(format!("unsupported URL scheme '{other}'")),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(h) = authority.strip_prefix('[') {
        let (h, tail) = h.split_once(']').ok_or("bad IPv6 host")?;
        (h, tail.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    // L12: unencrypted signaling only to this PC (tests, local server);
    // elsewhere it would expose metadata and allow tampering on the way.
    if !secure && !insecure_ok(host) {
        return Err(format!(
            "'{s}': plain {scheme}:// is allowed only for localhost; use {}s:// (or set ARCHDESK_ALLOW_INSECURE=1 for a test network)",
            scheme.trim_end_matches('s')
        ));
    }
    let port = match port {
        Some(p) => p.parse().map_err(|_| format!("bad port in '{s}'"))?,
        None if secure => 443,
        None => 80,
    };
    if host.is_empty() {
        return Err(format!("no host in '{s}'"));
    }
    Ok(Url {
        secure,
        host: host.to_owned(),
        port,
        path: path.to_owned(),
    })
}

struct Request {
    req: Handle,
    connect: Handle,
    session: Handle,
}

fn open(url: &Url, method: &str, websocket: bool) -> Result<Request, String> {
    let agent = wide(concat!("ArchDesk/", env!("CARGO_PKG_VERSION")));
    // SAFETY: valid NUL-terminated strings; null proxy strings with AUTOMATIC_PROXY.
    let session = Handle(unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err(fail("WinHttpOpen"));
    }
    // Resolve/connect/send 10 s; receive 60 s = two missed 25 s heartbeats (ARCHITECTURE §4.5).
    // SAFETY: valid session handle.
    unsafe { WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 60_000) };
    let host = wide(&url.host);
    // SAFETY: valid handle and string.
    let connect = Handle(unsafe { WinHttpConnect(session.0, host.as_ptr(), url.port, 0) });
    if connect.0.is_null() {
        return Err(fail("WinHttpConnect"));
    }
    let verb = wide(method);
    let path = wide(&url.path);
    let flags = if url.secure { WINHTTP_FLAG_SECURE } else { 0 };
    // SAFETY: valid handle and strings; null version/referrer/accept types are allowed.
    let req = Handle(unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        )
    });
    if req.0.is_null() {
        return Err(fail("WinHttpOpenRequest"));
    }
    if websocket {
        // SAFETY: option without a buffer.
        let ok =
            unsafe { WinHttpSetOption(req.0, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, null(), 0) };
        if ok == 0 {
            return Err(fail("WinHttpSetOption(UPGRADE_TO_WEB_SOCKET)"));
        }
    }
    Ok(Request {
        req,
        connect,
        session,
    })
}

fn send_and_status(r: &Request, headers: &str, body: &[u8]) -> Result<u16, String> {
    let h = wide(headers);
    let len = u32::try_from(body.len()).map_err(|_| "body too large")?;
    // SAFETY: the header string is NUL-terminated (length -1 = auto), the body
    // pointer/length describe a live slice for the duration of the call.
    let ok = unsafe {
        WinHttpSendRequest(
            r.req.0,
            if headers.is_empty() {
                null()
            } else {
                h.as_ptr()
            },
            if headers.is_empty() { 0 } else { u32::MAX },
            if body.is_empty() {
                null()
            } else {
                body.as_ptr().cast()
            },
            len,
            len,
            0,
        )
    };
    if ok == 0 {
        return Err(fail("WinHttpSendRequest"));
    }
    // SAFETY: valid request handle.
    if unsafe { WinHttpReceiveResponse(r.req.0, null_mut()) } == 0 {
        return Err(fail("WinHttpReceiveResponse"));
    }
    let mut status: u32 = 0;
    let mut size = 4u32;
    // SAFETY: a u32 buffer of the declared size.
    let ok = unsafe {
        WinHttpQueryHeaders(
            r.req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &mut size,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(fail("WinHttpQueryHeaders"));
    }
    u16::try_from(status).map_err(|_| "bad status".into())
}

/// One HTTP request; returns (status, body).
pub fn http(
    url: &str,
    method: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let u = parse_url(url)?;
    let r = open(&u, method, false)?;
    let headers = if content_type.is_empty() {
        String::new()
    } else {
        format!("Content-Type: {content_type}\r\n")
    };
    let status = send_and_status(&r, &headers, body)?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 8192];
    loop {
        let mut n = 0u32;
        // SAFETY: buf is writable for its length.
        let ok =
            unsafe { WinHttpReadData(r.req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n) };
        if ok == 0 {
            return Err(fail("WinHttpReadData"));
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() > MAX_BODY {
            return Err("response too large".into());
        }
    }
    Ok((status, out))
}

/// Error text of [`download`] when the body exceeds the cap.
pub const TOO_LARGE: &str = "download too large";

/// GET `url` into `out` (in-app update downloads): status 200 only, at most
/// `max` bytes (checked against Content-Length first and while reading),
/// `progress(done, total)` after each chunk. Same User-Agent and timeouts as
/// [`http`]; no other headers.
pub fn download(
    url: &str,
    max: u64,
    out: &mut dyn std::io::Write,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<u64, String> {
    let u = parse_url(url)?;
    let r = open(&u, "GET", false)?;
    let status = send_and_status(&r, "", &[])?;
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let mut len: u32 = 0;
    let mut size = 4u32;
    // SAFETY: a u32 buffer of the declared size.
    let has_len = unsafe {
        WinHttpQueryHeaders(
            r.req.0,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut len).cast(),
            &mut size,
            null_mut(),
        )
    } != 0;
    let total = has_len.then_some(u64::from(len));
    if total.is_some_and(|t| t > max) {
        return Err(TOO_LARGE.into());
    }
    let mut done = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut n = 0u32;
        // SAFETY: buf is writable for its length.
        let ok =
            unsafe { WinHttpReadData(r.req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n) };
        if ok == 0 {
            return Err(fail("WinHttpReadData"));
        }
        if n == 0 {
            break;
        }
        done += u64::from(n);
        if done > max {
            return Err(TOO_LARGE.into());
        }
        out.write_all(&buf[..n as usize])
            .map_err(|e| e.to_string())?;
        progress(done, total);
    }
    if total.is_some_and(|t| t != done) {
        return Err(format!(
            "download incomplete ({done} of {} bytes)",
            total.unwrap_or(0)
        ));
    }
    Ok(done)
}

/// A connected WebSocket (binary messages only).
pub struct WebSocket {
    ws: Handle,
    _connect: Handle,
    _session: Handle,
}

/// Result of a WebSocket connect attempt that the server refused at the HTTP level.
#[derive(Debug)]
pub enum WsError {
    Http(u16),
    Other(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsError::Http(s) => write!(f, "server answered HTTP {s} to the WebSocket upgrade"),
            WsError::Other(e) => f.write_str(e),
        }
    }
}

impl WebSocket {
    pub fn connect(url: &str) -> Result<WebSocket, WsError> {
        let u = parse_url(url).map_err(WsError::Other)?;
        let r = open(&u, "GET", true).map_err(WsError::Other)?;
        let status = send_and_status(&r, "", &[]).map_err(WsError::Other)?;
        if status != 101 {
            return Err(WsError::Http(status));
        }
        // SAFETY: valid request handle after a 101 response.
        let ws = Handle(unsafe { WinHttpWebSocketCompleteUpgrade(r.req.0, 0) });
        if ws.0.is_null() {
            return Err(WsError::Other(fail("WinHttpWebSocketCompleteUpgrade")));
        }
        let Request {
            req,
            connect,
            session,
        } = r;
        drop(req);
        Ok(WebSocket {
            ws,
            _connect: connect,
            _session: session,
        })
    }

    pub fn send(&self, data: &[u8]) -> Result<(), String> {
        // SAFETY: valid websocket handle; the slice is live for the call.
        let rc = unsafe {
            WinHttpWebSocketSend(
                self.ws.0,
                WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE,
                data.as_ptr().cast(),
                data.len() as u32,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!("WebSocket send failed (error {rc})"))
        }
    }

    /// Next binary message; `Ok(None)` when the server closed the socket.
    pub fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        let mut msg: Vec<u8> = Vec::with_capacity(1024);
        let mut chunk = vec![0u8; 8192];
        loop {
            let mut n = 0u32;
            let mut ty: WINHTTP_WEB_SOCKET_BUFFER_TYPE = 0;
            // SAFETY: chunk is writable for its length.
            let rc = unsafe {
                WinHttpWebSocketReceive(
                    self.ws.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut n,
                    &mut ty,
                )
            };
            if rc != 0 {
                return Err(format!("WebSocket receive failed (error {rc})"));
            }
            match ty {
                WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE => return Ok(None),
                WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE
                | WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE => {
                    msg.extend_from_slice(&chunk[..n as usize]);
                    if msg.len() > MAX_WS_MSG {
                        return Err("WebSocket message too large".into());
                    }
                    if ty == WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE {
                        return Ok(Some(msg));
                    }
                }
                // Text messages are not part of the protocol: skip them.
                _ => msg.clear(),
            }
        }
    }

    pub fn close(&self) {
        // SAFETY: valid websocket handle.
        unsafe {
            WinHttpWebSocketClose(
                self.ws.0,
                WINHTTP_WEB_SOCKET_SUCCESS_CLOSE_STATUS as u16,
                null(),
                0,
            )
        };
    }
}

/// Host-candidate IPv4 addresses ([`archdesk_session::net::host_candidate_ips`]
/// over [`local_interfaces`]): physical LAN adapters first, also when a VPN
/// took their default gateway; virtual / VPN adapters dropped.
pub fn local_ipv4s() -> Vec<std::net::Ipv4Addr> {
    archdesk_session::net::host_candidate_ips(&local_interfaces()).ips
}

/// UTF-16 C string from the OS (adapter names).
///
/// # Safety
/// `p` is null or points to a NUL-terminated UTF-16 string.
unsafe fn wstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0usize;
    // SAFETY: NUL-terminated per the caller; bounded to 512 units.
    while n < 512 && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` units were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

/// Every IPv4 address of the adapters that are up (no loopback adapter),
/// classified physical / virtual / tunnel by type, tunnel type, prefix
/// length and name (Bug 2026-10-28: requiring a default gateway dropped
/// the Wi-Fi LAN address while a full-tunnel VPN held the default route).
pub fn local_interfaces() -> Vec<archdesk_session::net::LocalIf> {
    use archdesk_session::net::{LocalIf, classify_if};
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut len: u32 = 16 * 1024;
    let mut buf: Vec<u64> = vec![0; len as usize / 8 + 1];
    // SAFETY: buffer of `len` bytes (u64-aligned); retried once if too small.
    let r = unsafe {
        let mut r = GetAdaptersAddresses(
            u32::from(AF_INET),
            flags,
            std::ptr::null(),
            buf.as_mut_ptr().cast(),
            &mut len,
        );
        if r == ERROR_BUFFER_OVERFLOW {
            buf = vec![0; len as usize / 8 + 1];
            r = GetAdaptersAddresses(
                u32::from(AF_INET),
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut len,
            );
        }
        r
    };
    if r != 0 {
        return Vec::new();
    }
    let mut out: Vec<LocalIf> = Vec::new();
    // SAFETY: linked lists inside `buf`, filled by the OS.
    unsafe {
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let ad = &*a;
            if ad.OperStatus == 1 /* IfOperStatusUp */ && ad.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                let name = wstr(ad.FriendlyName);
                let desc = wstr(ad.Description);
                let mut u = ad.FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let ip = std::net::Ipv4Addr::from(sin.sin_addr.S_un.S_addr.to_ne_bytes());
                        let prefix = (*u).OnLinkPrefixLength;
                        if !ip.is_loopback() && !ip.is_unspecified() {
                            out.push(LocalIf {
                                name: name.clone(),
                                ip,
                                prefix,
                                class: classify_if(
                                    ad.IfType,
                                    u32::try_from(ad.TunnelType).unwrap_or(1),
                                    prefix,
                                    &name,
                                    &desc,
                                ),
                                gateway: !ad.FirstGatewayAddress.is_null(),
                                metric: ad.Ipv4Metric,
                            });
                        }
                    }
                    u = (*u).Next;
                }
            }
            a = ad.Next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L12: plain ws:// / http:// only to this PC.
    #[test]
    fn plain_urls_only_for_loopback() {
        for ok in [
            "ws://127.0.0.1:8950/ws",
            "http://localhost/x",
            "ws://[::1]:9/ws",
            "wss://example.org/ws",
        ] {
            assert!(parse_url(ok).is_ok(), "{ok}");
        }
        if std::env::var("ARCHDESK_ALLOW_INSECURE").is_err() {
            for bad in ["ws://example.org/archdesk/ws", "http://203.0.113.5/api"] {
                assert!(parse_url(bad).is_err(), "{bad}");
            }
        }
    }
    #[test]
    fn urls() {
        let u = parse_url("wss://example.org/archdesk/ws").unwrap();
        assert_eq!(
            (u.secure, u.host.as_str(), u.port, u.path.as_str()),
            (true, "example.org", 443, "/archdesk/ws")
        );
        let u = parse_url("http://127.0.0.1:8950").unwrap();
        assert_eq!((u.secure, u.port, u.path.as_str()), (false, 8950, "/"));
        let u = parse_url("ws://[::1]:9/x").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("::1", 9));
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("nonsense").is_err());
        assert!(parse_url("ws://h:port/").is_err());
    }
}
