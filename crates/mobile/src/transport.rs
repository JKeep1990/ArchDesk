//! Portable signaling transport: HTTP/1.1 and WebSocket over `std::net`
//! TCP, TLS by rustls (ring provider, Mozilla roots from webpki-roots: no
//! Play Services, no JNI). Implements `archdesk_signal::Transport` for
//! signaling and `archdesk_session::WsLink` for the WSS relay.
//!
//! Plain `ws://` / `http://` only to loopback hosts, or when the app allows
//! it (debug builds: the emulator reaches the PC as 10.0.2.2).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use archdesk_signal::{Transport, WsConn, WsConnectError};
use rustls::pki_types::ServerName;
use tungstenite::protocol::WebSocket;
use tungstenite::{Message, client::IntoClientRequest};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per address while others are left (a network with broken IPv6 must not cost 10 s).
const NEXT_ADDR_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest read while the socket is locked (a TLS record arriving in pieces):
/// a sender waits at most this long.
const POLL: Duration = Duration::from_millis(5);
/// An idle reader waits for data outside the lock and looks up this often
/// (`close` shuts the socket down, which ends the wait at once).
const IDLE_WAIT: Duration = Duration::from_secs(5);
/// Extra flushes of a queued WebSocket frame before the send fails.
const FLUSH_RETRIES: u32 = 3;
const MAX_HTTP_BODY: usize = 1 << 20;
const MAX_WS_MESSAGE: usize = 4 << 20;

pub struct Url {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    /// Path + query, starting with '/'.
    pub path: String,
}

impl Url {
    /// `Host` header: brackets around IPv6, the port unless it is the default.
    fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == if self.secure { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

/// Loopback hosts may use plain http/ws.
fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn parse_url(s: &str, allow_insecure: bool) -> Result<Url, String> {
    let (scheme, rest) = s
        .split_once("://")
        .ok_or_else(|| format!("'{s}' is not a URL"))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => true,
        "http" | "ws" => false,
        o => return Err(format!("unsupported scheme '{o}'")),
    };
    let (auth, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match auth.strip_prefix('[') {
        Some(v6) => {
            let (h, p) = v6.split_once(']').ok_or("bad IPv6 host")?;
            (h.to_string(), p.strip_prefix(':'))
        }
        None => match auth.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (auth.to_string(), None),
        },
    };
    let port = match port {
        Some(p) => p.parse().map_err(|_| format!("bad port in '{s}'"))?,
        None if secure => 443,
        None => 80,
    };
    if host.is_empty() {
        return Err(format!("no host in '{s}'"));
    }
    if !secure && !allow_insecure && !loopback(&host) {
        return Err("plain http/ws is allowed only to this device (use wss://)".into());
    }
    Ok(Url {
        secure,
        host,
        port,
        path,
    })
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(CFG.get_or_init(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
        Arc::new(cfg)
    }))
}

/// A TCP stream, optionally inside TLS.
pub enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(t) => &t.sock,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(b),
            Stream::Tls(t) => t.read(b),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(b),
            Stream::Tls(t) => t.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(t) => t.flush(),
        }
    }
}

fn open(u: &Url) -> Result<Stream, String> {
    let addrs: Vec<_> = (u.host.as_str(), u.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {e}", u.host))?
        .collect();
    let mut last = format!("no address for {}", u.host);
    let mut tcp = None;
    let mut left = addrs.len();
    for a in addrs {
        left -= 1;
        let wait = if left > 0 {
            NEXT_ADDR_TIMEOUT
        } else {
            CONNECT_TIMEOUT
        };
        match TcpStream::connect_timeout(&a, wait) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = format!("cannot connect to {a}: {e}"),
        }
    }
    let tcp = tcp.ok_or(last)?;
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    if !u.secure {
        return Ok(Stream::Plain(tcp));
    }
    let name = ServerName::try_from(u.host.clone()).map_err(|e| format!("bad host name: {e}"))?;
    let conn = rustls::ClientConnection::new(tls_config(), name).map_err(|e| e.to_string())?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    // Handshake now: certificate errors show up here, not on the first read.
    while s.conn.is_handshaking() {
        s.conn
            .complete_io(&mut s.sock)
            .map_err(|e| format!("TLS with {}: {e}", u.host))?;
    }
    Ok(Stream::Tls(Box::new(s)))
}

/// One HTTP/1.1 request: `(status, body)`. The body is read by its
/// Content-Length (or chunked) and the client closes first: with
/// `Connection: close` the server closed right after the response and the
/// emulator's NAT (and some mobile middleboxes) lost the tail of the body.
pub fn http(
    url: &str,
    method: &str,
    content_type: &str,
    body: &[u8],
    allow_insecure: bool,
) -> Result<(u16, Vec<u8>), String> {
    let u = parse_url(url, allow_insecure)?;
    let mut s = open(&u)?;
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ArchDesk-Android\r\nContent-Length: {}\r\n",
        u.path,
        u.authority(),
        body.len()
    );
    if !content_type.is_empty() {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())
        .and_then(|_| s.write_all(body))
        .and_then(|_| s.flush())
        .map_err(|e| format!("HTTP send: {e}"))?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line)
        .map_err(|e| format!("HTTP read: {e}"))?;
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("bad HTTP status line '{}'", line.trim()))?;
    let (mut len, mut chunked) = (None, false);
    loop {
        line.clear();
        r.read_line(&mut line)
            .map_err(|e| format!("HTTP read: {e}"))?;
        let l = line.trim();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            let (k, v) = (k.trim(), v.trim());
            if k.eq_ignore_ascii_case("content-length") {
                len = v.parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.to_ascii_lowercase().contains("chunked");
            }
        }
    }
    let mut out = Vec::new();
    if chunked {
        loop {
            line.clear();
            r.read_line(&mut line)
                .map_err(|e| format!("HTTP read: {e}"))?;
            let n = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)
                .map_err(|_| "bad chunk size".to_string())?;
            if n == 0 {
                break;
            }
            if out.len() + n > MAX_HTTP_BODY {
                return Err("HTTP body too large".into());
            }
            let at = out.len();
            out.resize(at + n, 0);
            r.read_exact(&mut out[at..])
                .map_err(|e| format!("HTTP read: {e}"))?;
            line.clear();
            r.read_line(&mut line)
                .map_err(|e| format!("HTTP read: {e}"))?;
        }
    } else if let Some(n) = len {
        if n > MAX_HTTP_BODY {
            return Err("HTTP body too large".into());
        }
        out.resize(n, 0);
        r.read_exact(&mut out)
            .map_err(|e| format!("HTTP read: {e}"))?;
    } else {
        r.take(MAX_HTTP_BODY as u64)
            .read_to_end(&mut out)
            .map_err(|e| format!("HTTP read: {e}"))?;
    }
    Ok((status, out))
}

/// Waits until `s` has data, was closed, or `timeout` passed. No wake-ups
/// while the connection is idle (the app stays logged in on the home screen).
#[cfg(unix)]
fn wait_readable(s: &TcpStream, timeout: Duration) {
    use std::os::fd::AsRawFd;
    let mut p = libc::pollfd {
        fd: s.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one valid pollfd for a descriptor `s` keeps open.
    unsafe { libc::poll(&mut p, 1, ms) };
}

/// PC builds (unit tests only): the short read timeout does the waiting.
#[cfg(not(unix))]
fn wait_readable(_s: &TcpStream, _timeout: Duration) {
    std::thread::yield_now();
}

/// A WebSocket shared by a blocking reader and concurrent senders. The reader
/// waits for data without the lock and reads with a short timeout ([`POLL`]).
pub struct Ws {
    ws: Mutex<WebSocket<Stream>>,
    /// The same socket, to wait on without the lock.
    sock: TcpStream,
    closed: std::sync::atomic::AtomicBool,
}

#[derive(Debug)]
pub enum WsOpenError {
    Http(u16),
    Other(String),
}

impl std::fmt::Display for WsOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsOpenError::Http(s) => write!(f, "server answered HTTP {s} to the WebSocket upgrade"),
            WsOpenError::Other(e) => f.write_str(e),
        }
    }
}

fn would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(io) if matches!(io.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}

impl Ws {
    pub fn connect(url: &str, allow_insecure: bool) -> Result<Ws, WsOpenError> {
        let u = parse_url(url, allow_insecure).map_err(WsOpenError::Other)?;
        let stream = open(&u).map_err(WsOpenError::Other)?;
        let req = url
            .into_client_request()
            .map_err(|e| WsOpenError::Other(e.to_string()))?;
        let cfg = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE))
            .max_frame_size(Some(MAX_WS_MESSAGE));
        let (ws, _) = tungstenite::client::client_with_config(req, stream, Some(cfg)).map_err(
            |e| match e {
                tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
                    WsOpenError::Http(r.status().as_u16())
                }
                e => WsOpenError::Other(format!("WebSocket handshake: {e}")),
            },
        )?;
        let tcp = ws.get_ref().tcp();
        let sock = tcp
            .set_read_timeout(Some(POLL))
            .and_then(|()| tcp.try_clone())
            .map_err(|e| WsOpenError::Other(e.to_string()))?;
        Ok(Ws {
            ws: Mutex::new(ws),
            sock,
            closed: Default::default(),
        })
    }

    pub fn send(&self, data: &[u8]) -> Result<(), String> {
        let mut ws = self.ws.lock().unwrap_or_else(|e| e.into_inner());
        let mut r = ws.send(Message::Binary(data.to_vec().into()));
        // Interrupted while flushing: the frame is queued, so only flush again
        // (sending again would duplicate it). The socket's write timeout is
        // long already: give up after a few rounds instead of holding the lock.
        for _ in 0..FLUSH_RETRIES {
            match &r {
                Err(e) if would_block(e) => r = ws.flush(),
                _ => break,
            }
        }
        r.map_err(|e| e.to_string())
    }

    pub fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        use std::sync::atomic::Ordering::Relaxed;
        loop {
            if self.closed.load(Relaxed) {
                return Ok(None);
            }
            let r = {
                let mut ws = self.ws.lock().unwrap_or_else(|e| e.into_inner());
                ws.read()
            };
            match r {
                Ok(Message::Binary(b)) => return Ok(Some(b.to_vec())),
                Ok(Message::Close(_)) => return Ok(None),
                Ok(_) => {}
                // Everything received so far is handled: wait for more.
                Err(e) if would_block(&e) => wait_readable(&self.sock, IDLE_WAIT),
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Ok(None);
                }
                Err(e) => {
                    return if self.closed.load(Relaxed) {
                        Ok(None)
                    } else {
                        Err(e.to_string())
                    };
                }
            }
        }
    }

    pub fn close(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.closed.swap(true, Relaxed) {
            return;
        }
        let mut ws = self.ws.lock().unwrap_or_else(|e| e.into_inner());
        let _ = ws.close(None);
        let _ = ws.flush();
        let _ = ws.get_ref().tcp().shutdown(std::net::Shutdown::Both);
    }
}

impl WsConn for Ws {
    fn send(&self, data: &[u8]) -> Result<(), String> {
        Ws::send(self, data)
    }
    fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        Ws::recv(self)
    }
    fn close(&self) {
        Ws::close(self)
    }
}

impl archdesk_session::WsLink for Ws {
    fn send(&self, b: &[u8]) -> Result<(), String> {
        Ws::send(self, b)
    }
    fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        Ws::recv(self)
    }
    fn close(&self) {
        Ws::close(self)
    }
}

/// `archdesk_signal::Transport` over this module.
pub struct NetTransport {
    pub allow_insecure: bool,
}

impl Transport for NetTransport {
    fn http(
        &self,
        url: &str,
        method: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), String> {
        http(url, method, content_type, body, self.allow_insecure)
    }
    fn ws_connect(&self, url: &str) -> Result<Box<dyn WsConn>, WsConnectError> {
        match Ws::connect(url, self.allow_insecure) {
            Ok(w) => Ok(Box::new(w)),
            Err(WsOpenError::Http(429)) => Err(WsConnectError::RateLimited),
            Err(e) => Err(WsConnectError::Other(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = parse_url("wss://example.org/archdesk/ws", false).unwrap();
        assert!(u.secure && u.port == 443 && u.path == "/archdesk/ws");
        let u = parse_url("ws://127.0.0.1:8950/ws", false).unwrap();
        assert!(!u.secure && u.port == 8950 && u.host == "127.0.0.1");
        assert!(parse_url("ws://10.0.2.2:8950/ws", false).is_err());
        assert!(parse_url("ws://10.0.2.2:8950/ws", true).is_ok());
        let u = parse_url("http://[::1]:80/x?y", false).unwrap();
        assert_eq!((u.host.as_str(), u.path.as_str()), ("::1", "/x?y"));
    }

    #[test]
    fn host_header() {
        let h = |s: &str| parse_url(s, true).unwrap().authority();
        assert_eq!(h("wss://example.org/x"), "example.org");
        assert_eq!(h("wss://example.org:443/x"), "example.org");
        assert_eq!(h("wss://example.org:8443/x"), "example.org:8443");
        assert_eq!(h("http://127.0.0.1:8950/x"), "127.0.0.1:8950");
        assert_eq!(h("http://[::1]:8950/x"), "[::1]:8950");
        assert_eq!(h("http://[::1]/x"), "[::1]");
    }

    /// Reader and senders at the same time over a real socket: every message
    /// arrives once and in order; `close` wakes the blocked reader.
    #[test]
    fn concurrent_send_and_recv() {
        const N: u32 = 200;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut ws = tungstenite::accept(s).unwrap();
            while let Ok(m) = ws.read() {
                if m.is_binary() && ws.send(m).is_err() {
                    break;
                }
            }
        });
        let ws = Arc::new(Ws::connect(&format!("ws://127.0.0.1:{port}/"), false).unwrap());
        let r = Arc::clone(&ws);
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            while let Ok(Some(m)) = r.recv() {
                let _ = tx.send(u32::from_le_bytes(m.try_into().unwrap()));
            }
        });
        for i in 0..N {
            ws.send(&i.to_le_bytes()).unwrap();
        }
        for i in 0..N {
            assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(i));
        }
        let t = std::time::Instant::now();
        ws.close();
        reader.join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }
}
