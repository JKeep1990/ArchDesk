//! UDP endpoint: the session sockets (IPv4 for rendezvous, P2P and the UDP
//! relay; IPv6 for direct paths), candidate gathering, NAT behaviour discovery
//! (binding requests to two server ports, ARCHITECTURE §4.1) and the
//! WebSocket relay link abstraction.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use archdesk_proto::peer::{NatInfo, nat_info};
use archdesk_proto::relay as rw;
use archdesk_proto::signaling::{Candidate, candidate};

/// The WebSocket relay transport (WinHTTP on Windows, tungstenite in tests).
/// One binary message = one datagram.
pub trait WsLink: Send + Sync {
    fn send(&self, b: &[u8]) -> Result<(), String>;
    /// Next message; `Ok(None)` when closed.
    fn recv(&self) -> Result<Option<Vec<u8>>, String>;
    fn close(&self);
}

pub type WsConnect = Arc<dyn Fn(&str) -> Result<Arc<dyn WsLink>, String> + Send + Sync>;

/// A datagram socket: `std::net::UdpSocket`, or a simulated one in tests.
pub trait Datagram: Send + Sync {
    fn send_to(&self, b: &[u8], to: SocketAddr) -> io::Result<usize>;
    /// Must return (data or a timeout error) within the read timeout.
    fn recv_from(&self, b: &mut [u8]) -> io::Result<(usize, SocketAddr)>;
    fn local_addr(&self) -> io::Result<SocketAddr>;
    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()>;
}

impl Datagram for UdpSocket {
    fn send_to(&self, b: &[u8], to: SocketAddr) -> io::Result<usize> {
        UdpSocket::send_to(self, b, to)
    }
    fn recv_from(&self, b: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        UdpSocket::recv_from(self, b)
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        UdpSocket::local_addr(self)
    }
    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        UdpSocket::set_read_timeout(self, d)
    }
}

pub type Sock = Arc<dyn Datagram>;
/// Opens one more IPv4 socket like the main one (birthday probing behind a symmetric NAT).
pub type Binder = Arc<dyn Fn() -> io::Result<Sock> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Direct,
    RelayUdp,
    RelayWs,
}

impl PathKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PathKind::Direct => "p2p",
            PathKind::RelayUdp => "relay-udp",
            PathKind::RelayWs => "relay-wss",
        }
    }

    pub fn parse(s: &str) -> Option<PathKind> {
        match s {
            "p2p" | "lan" | "direct" => Some(PathKind::Direct),
            "relay-udp" | "relay" => Some(PathKind::RelayUdp),
            "relay-wss" | "relay-ws" | "wss" => Some(PathKind::RelayWs),
            _ => None,
        }
    }
}

/// Server binding ports: the relay port and the binding-only second port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rendezvous {
    pub main: SocketAddr,
    pub alt: Option<SocketAddr>,
}

impl Rendezvous {
    /// `alt_port` 0 = relay port + 1 (the server default 8953/8954).
    pub fn new(main: SocketAddr, alt_port: u16) -> Rendezvous {
        let p = if alt_port == 0 {
            main.port().checked_add(1)
        } else {
            Some(alt_port)
        };
        Rendezvous {
            main,
            alt: p.map(|p| SocketAddr::new(main.ip(), p)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mapping {
    #[default]
    Unknown,
    /// The socket's own address is public (no NAT).
    Open,
    /// Same public ip:port towards both server ports (full/restricted/port-restricted cone).
    Independent,
    /// A new public port per destination ("symmetric").
    Dependent,
    /// No binding response at all (UDP blocked).
    NoUdp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filtering {
    #[default]
    Unknown,
    /// A reply from the other server port arrived (endpoint-independent or address-dependent).
    Open,
    /// Only the exact destination ip:port may answer.
    PortDependent,
}

/// What binding requests from one socket revealed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NatReport {
    pub local: Option<SocketAddr>,
    /// Mapped address seen by the relay port / by the second port.
    pub mapped: Option<SocketAddr>,
    pub mapped_alt: Option<SocketAddr>,
    pub mapping: Mapping,
    pub filtering: Filtering,
    pub rtt_ms: u32,
    pub ipv6: Option<SocketAddr>,
}

impl NatReport {
    /// Short label for logs, reports and metrics: open | eim | edm | no-udp | unknown.
    pub fn label(&self) -> &'static str {
        mapping_label(self.mapping)
    }

    /// mapped(port 2) - mapped(port 1): the allocation step of a symmetric NAT.
    pub fn port_delta(&self) -> i32 {
        match (self.mapped, self.mapped_alt) {
            (Some(a), Some(b)) => i32::from(b.port()) - i32::from(a.port()),
            _ => 0,
        }
    }

    pub fn port_preserved(&self) -> bool {
        matches!((self.local, self.mapped), (Some(l), Some(m)) if l.port() == m.port())
    }

    pub fn summary(&self) -> NatSummary {
        NatSummary {
            mapping: self.mapping,
            delta: self.port_delta(),
            ports: [self.mapped, self.mapped_alt]
                .iter()
                .flatten()
                .map(SocketAddr::port)
                .collect(),
        }
    }

    pub fn to_proto(&self) -> NatInfo {
        NatInfo {
            mapping: match self.mapping {
                Mapping::Unknown => nat_info::Mapping::Unknown,
                Mapping::Open => nat_info::Mapping::Open,
                Mapping::Independent => nat_info::Mapping::EndpointIndependent,
                Mapping::Dependent => nat_info::Mapping::EndpointDependent,
                Mapping::NoUdp => nat_info::Mapping::NoUdp,
            } as i32,
            filtering: match self.filtering {
                Filtering::Unknown => nat_info::Filtering::Unknown,
                Filtering::Open => nat_info::Filtering::Open,
                Filtering::PortDependent => nat_info::Filtering::PortDependent,
            } as i32,
            port_delta: self.port_delta(),
            port_preserved: self.port_preserved(),
            ipv6: self.ipv6.is_some(),
            mapped_ports: self.summary().ports.into_iter().map(u32::from).collect(),
        }
    }

    /// Multi-line human description (`--nat-probe`).
    pub fn describe(&self) -> String {
        let o = |a: Option<SocketAddr>| a.map_or_else(|| "-".to_string(), |a| a.to_string());
        format!(
            "local address      {}\nmapped (port 1)    {}\nmapped (port 2)    {}\nmapping            {} ({})\nfiltering          {}\nport preservation  {}\nport delta         {}\nIPv6 global        {}\nserver RTT         {} ms",
            o(self.local),
            o(self.mapped),
            o(self.mapped_alt),
            self.label(),
            match self.mapping {
                Mapping::Unknown => "unknown: second port did not answer",
                Mapping::Open => "public address, no NAT",
                Mapping::Independent => "endpoint-independent (cone): P2P usually works",
                Mapping::Dependent => "endpoint-dependent (symmetric): port prediction needed",
                Mapping::NoUdp => "no UDP binding response",
            },
            match self.filtering {
                Filtering::Unknown => "unknown",
                Filtering::Open => "open (reply from another server port arrived)",
                Filtering::PortDependent => "address-and-port-dependent",
            },
            if self.port_preserved() { "yes" } else { "no" },
            self.port_delta(),
            o(self.ipv6),
            self.rtt_ms
        )
    }
}

pub fn mapping_label(m: Mapping) -> &'static str {
    match m {
        Mapping::Unknown => "unknown",
        Mapping::Open => "open",
        Mapping::Independent => "eim",
        Mapping::Dependent => "edm",
        Mapping::NoUdp => "no-udp",
    }
}

/// The part of a NAT report the peer needs for port prediction.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NatSummary {
    pub mapping: Mapping,
    pub delta: i32,
    pub ports: Vec<u16>,
}

impl NatSummary {
    pub fn from_proto(n: &NatInfo) -> NatSummary {
        let mapping = match nat_info::Mapping::try_from(n.mapping) {
            Ok(nat_info::Mapping::Open) => Mapping::Open,
            Ok(nat_info::Mapping::EndpointIndependent) => Mapping::Independent,
            Ok(nat_info::Mapping::EndpointDependent) => Mapping::Dependent,
            Ok(nat_info::Mapping::NoUdp) => Mapping::NoUdp,
            _ => Mapping::Unknown,
        };
        NatSummary {
            mapping,
            delta: n.port_delta.clamp(-30_000, 30_000),
            ports: n
                .mapped_ports
                .iter()
                .take(4)
                .filter_map(|p| u16::try_from(*p).ok())
                .collect(),
        }
    }
}

pub struct Endpoint {
    /// IPv4 socket: rendezvous, UDP relay, IPv4 P2P.
    pub sock: Sock,
    /// IPv6 socket when the machine has a global IPv6 address.
    pub sock6: Option<Sock>,
    /// Host (IPv4 + IPv6) and server-reflexive candidates.
    pub candidates: Vec<SocketAddr>,
    pub srflx: Option<SocketAddr>,
    pub nat: NatReport,
    pub rendezvous: Option<Rendezvous>,
    pub binder: Option<Binder>,
    /// Physical LAN addresses ([`Endpoint::apply_interfaces`]); `None` = not
    /// classified (every IPv4 host candidate counts as LAN).
    pub lan_ips: Option<Vec<IpAddr>>,
    /// Every local interface address (classified or not).
    pub own_ips: Vec<IpAddr>,
}

/// The primary local address of a family (no packet is sent).
fn primary_ip(v6: bool) -> Option<IpAddr> {
    let (bind, probe) = if v6 {
        ("[::]:0", "[2001:4860:4860::8888]:9")
    } else {
        ("0.0.0.0:0", "192.0.2.1:9")
    };
    let s = UdpSocket::bind(bind).ok()?;
    s.connect(probe).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// Globally routable unicast IPv6 (2000::/3) that is useful for a direct path:
/// not documentation, Teredo (2001::/32) or 6to4 (2002::/16) tunnels. ULA
/// (fc00::/7) and link-local (fe80::/10) are excluded by the 2000::/3 test.
/// Temporary (privacy) addresses are fine: they live for hours, longer than a session.
pub fn ipv6_global(a: &Ipv6Addr) -> bool {
    let s = a.segments();
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] == 0x0db8)
        && !(s[0] == 0x2001 && s[1] == 0)
        && s[0] != 0x2002
}

pub fn ipv4_private(a: &Ipv4Addr) -> bool {
    let o = a.octets();
    a.is_private() || a.is_link_local() || (o[0] == 100 && (o[1] & 0xc0) == 64)
}

/// What kind of network adapter a local address lives on (host candidates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfClass {
    /// Wi-Fi / Ethernet / mobile broadband: a real LAN path.
    Physical,
    /// Host-only virtual switch (Hyper-V, WSL, Docker, VirtualBox, VMware):
    /// the same subnet exists on many PCs, never a path to the peer.
    Virtual,
    /// VPN / tunnel / point-to-point (Wintun, WireGuard, OpenVPN TAP,
    /// sing-box/v2ray TUN, PPP): reaches the peer only through the VPN.
    Tunnel,
}

/// One local IPv4 interface address as the platform enumerates it.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalIf {
    pub name: String,
    pub ip: Ipv4Addr,
    pub prefix: u8,
    pub class: IfClass,
    /// The adapter has a default gateway (a VPN may take it away from Wi-Fi).
    pub gateway: bool,
    pub metric: u32,
}

/// `IfType` values (ipifcons.h).
pub const IF_TYPE_ETHERNET: u32 = 6;
pub const IF_TYPE_PPP: u32 = 23;
pub const IF_TYPE_PROP_VIRTUAL: u32 = 53;
pub const IF_TYPE_WIFI: u32 = 71;
pub const IF_TYPE_TUNNEL: u32 = 131;

const TUNNEL_WORDS: [&str; 34] = [
    "wintun",
    "wireguard",
    "openvpn",
    "tap-windows",
    "tap-",
    "vpn",
    "tunnel",
    " tun",
    "tun ",
    "_tun",
    "tun_",
    "tailscale",
    "zerotier",
    "hamachi",
    "radmin",
    "amnezia",
    "outline",
    "sing-box",
    "singbox",
    "clash",
    "v2ray",
    "xray",
    "hiddify",
    "nekoray",
    "mullvad",
    "cloudflare warp",
    "wan miniport",
    "l2tp",
    "pptp",
    "sstp",
    "anyconnect",
    "globalprotect",
    "forti",
    "softether",
];

const VIRTUAL_WORDS: [&str; 12] = [
    "hyper-v",
    "vethernet",
    "wsl",
    "docker",
    "virtualbox",
    "vmware",
    "vmnet",
    "virtual ethernet",
    "virtual adapter",
    "npcap",
    "loopback",
    "default switch",
];

/// Classifies an adapter by `IfType`, tunnel type, prefix length and its
/// friendly name / description (Windows gives no "is a VPN" flag).
pub fn classify_if(if_type: u32, tunnel_type: u32, prefix: u8, name: &str, desc: &str) -> IfClass {
    let s = format!(" {name} {desc} ").to_ascii_lowercase();
    // Windows mobile hotspot / Wi-Fi Direct: a real one-hop LAN.
    if s.contains("wi-fi direct") {
        return IfClass::Physical;
    }
    if if_type == IF_TYPE_TUNNEL
        || if_type == IF_TYPE_PPP
        || tunnel_type != 0
        || prefix >= 31
        || TUNNEL_WORDS.iter().any(|w| s.contains(w))
    {
        return IfClass::Tunnel;
    }
    if VIRTUAL_WORDS.iter().any(|w| s.contains(w)) {
        return IfClass::Virtual;
    }
    if if_type == IF_TYPE_PROP_VIRTUAL {
        // Unnamed NDIS virtual miniports are almost always VPN drivers.
        return IfClass::Tunnel;
    }
    IfClass::Physical
}

/// Host candidates chosen from the local interfaces.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostChoice {
    /// In priority order, at most [`MAX_HOST_V4`].
    pub ips: Vec<Ipv4Addr>,
    /// Physical (LAN) addresses: the /24s that make a remote address a LAN pair.
    pub lan: Vec<Ipv4Addr>,
    /// Every local address (a remote candidate equal to one of them is us).
    pub own: Vec<Ipv4Addr>,
    /// (address, adapter, why) for the log.
    pub dropped: Vec<(Ipv4Addr, String, &'static str)>,
}

pub const MAX_HOST_V4: usize = 4;

/// Picks the IPv4 host candidates: every UP physical adapter (with or
/// without a default gateway: a full-tunnel VPN takes the default route
/// away from Wi-Fi, a patch cord has none), gateway adapters first, then by
/// metric; link-local 169.254 only on an adapter that has nothing else (the
/// patch-cord case). Host-only virtual switches are dropped; VPN/tunnel
/// addresses only when there is no physical adapter at all.
pub fn host_candidate_ips(ifs: &[LocalIf]) -> HostChoice {
    let mut c = HostChoice::default();
    let usable = |ip: &Ipv4Addr| !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast();
    for i in ifs.iter().filter(|i| usable(&i.ip)) {
        if !c.own.contains(&i.ip) {
            c.own.push(i.ip);
        }
    }
    let mut phys: Vec<&LocalIf> = ifs
        .iter()
        .filter(|i| i.class == IfClass::Physical && usable(&i.ip))
        .filter(|i| {
            !i.ip.is_link_local()
                || !ifs
                    .iter()
                    .any(|o| o.name == i.name && usable(&o.ip) && !o.ip.is_link_local())
        })
        .collect();
    phys.sort_by_key(|i| (i.ip.is_link_local(), !i.gateway, i.metric));
    let mut tunnels: Vec<&LocalIf> = ifs
        .iter()
        .filter(|i| i.class == IfClass::Tunnel && usable(&i.ip) && !i.ip.is_link_local())
        .collect();
    tunnels.sort_by_key(|i| (!i.gateway, i.metric));
    for i in ifs.iter().filter(|i| usable(&i.ip)) {
        if i.class == IfClass::Virtual {
            c.dropped.push((
                i.ip,
                i.name.clone(),
                "virtual adapter (Hyper-V/WSL/Docker/VM)",
            ));
        } else if i.class == IfClass::Physical && !phys.iter().any(|p| p.ip == i.ip) {
            c.dropped.push((
                i.ip,
                i.name.clone(),
                "link-local, adapter has another address",
            ));
        } else if i.class == IfClass::Tunnel && !phys.is_empty() {
            c.dropped.push((
                i.ip,
                i.name.clone(),
                "VPN/tunnel adapter (a LAN adapter exists)",
            ));
        }
    }
    let chosen = if phys.is_empty() { tunnels } else { phys };
    for i in chosen {
        if c.ips.contains(&i.ip) {
            continue;
        }
        if c.ips.len() >= MAX_HOST_V4 {
            c.dropped
                .push((i.ip, i.name.clone(), "more than 4 host candidates"));
            continue;
        }
        c.ips.push(i.ip);
        if i.class == IfClass::Physical {
            c.lan.push(i.ip);
        }
    }
    c
}

/// Kernel buffers of a session socket. The defaults (64 KB on Windows) are
/// less than one keyframe or one bulk window: a burst that arrives while
/// the reader thread waits for the CPU would be dropped.
const SOCK_BUF: usize = 1024 * 1024;

/// Best effort: a smaller buffer still works.
fn grow_buffers(s: &UdpSocket) {
    let r = socket2::SockRef::from(s);
    let _ = r.set_recv_buffer_size(SOCK_BUF);
    let _ = r.set_send_buffer_size(SOCK_BUF);
}

fn real_sock(addr: &str) -> io::Result<Sock> {
    let s = UdpSocket::bind(addr)?;
    grow_buffers(&s);
    s.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(Arc::new(s))
}

impl Endpoint {
    /// Binds the session sockets on all interfaces and gathers candidates:
    /// primary IPv4 host address, global IPv6 address (own socket) and the
    /// srflx address plus NAT behaviour from the rendezvous server.
    pub fn bind(rendezvous: Option<SocketAddr>) -> io::Result<Endpoint> {
        Self::bind_with(rendezvous.map(|r| Rendezvous::new(r, 0)), true)
    }

    pub fn bind_with(rendezvous: Option<Rendezvous>, ipv6: bool) -> io::Result<Endpoint> {
        let sock = real_sock("0.0.0.0:0")?;
        let v6 = ipv6
            .then(|| primary_ip(true))
            .flatten()
            .filter(|ip| matches!(ip, IpAddr::V6(a) if ipv6_global(a)));
        let sock6 = v6.and_then(|_| real_sock("[::]:0").ok());
        let binder: Binder = Arc::new(|| real_sock("0.0.0.0:0"));
        Ok(Self::gather(
            sock,
            primary_ip(false),
            sock6.map(|s| (s, v6.unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED)))),
            rendezvous,
            Some(binder),
        ))
    }

    /// [Endpoint::bind] on a specific local address (tests use loopback); no IPv6.
    pub fn bind_at(local: SocketAddr, rendezvous: Option<SocketAddr>) -> io::Result<Endpoint> {
        let s = UdpSocket::bind(local)?;
        grow_buffers(&s);
        s.set_read_timeout(Some(Duration::from_millis(500)))?;
        let ip = (!local.ip().is_unspecified()).then_some(local.ip());
        let ip = ip.or_else(|| primary_ip(false));
        let rv = rendezvous.map(|main| Rendezvous { main, alt: None });
        Ok(Self::gather(Arc::new(s), ip, None, rv, None))
    }

    /// Gathers candidates on given sockets (the simulated network in tests uses this).
    /// `v6` = IPv6 socket and its global address.
    pub fn gather(
        sock: Sock,
        host_ip: Option<IpAddr>,
        v6: Option<(Sock, IpAddr)>,
        rendezvous: Option<Rendezvous>,
        binder: Option<Binder>,
    ) -> Endpoint {
        let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
        let mut candidates = Vec::new();
        let local = host_ip.map(|ip| SocketAddr::new(ip, port));
        candidates.extend(local);
        let mut sock6 = None;
        let mut v6_cand = None;
        if let Some((s, ip)) = v6
            && let Ok(a) = s.local_addr()
        {
            let c = SocketAddr::new(ip, a.port());
            candidates.push(c);
            v6_cand = Some(c);
            sock6 = Some(s);
        }
        let mut nat = match rendezvous {
            Some(rv) => discover(sock.as_ref(), rv, local),
            None => NatReport {
                local,
                ..NatReport::default()
            },
        };
        nat.ipv6 = v6_cand;
        let srflx = nat.mapped;
        if let Some(a) = srflx
            && !candidates.contains(&a)
        {
            candidates.push(a);
        }
        let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
        Endpoint {
            sock,
            sock6,
            candidates,
            srflx,
            nat,
            rendezvous,
            binder,
            lan_ips: None,
            own_ips: host_ip.into_iter().collect(),
        }
    }

    /// Replaces the IPv4 host candidates with the classified interface list
    /// ([`host_candidate_ips`]): physical LAN adapters first (also without a
    /// gateway, e.g. while a full-tunnel VPN holds the default route),
    /// virtual / VPN addresses dropped (logged once each). The primary
    /// address found by routing is dropped too when it is such an adapter.
    pub fn apply_interfaces(&mut self, ifs: &[LocalIf]) {
        if ifs.is_empty() {
            return;
        }
        let choice = host_candidate_ips(ifs);
        for (ip, name, why) in &choice.dropped {
            tracing::info!(%ip, adapter = %name, reason = why, "host candidate dropped");
        }
        let port = self.sock.local_addr().map(|a| a.port()).unwrap_or(0);
        let srflx = self.srflx;
        let known: Vec<IpAddr> = choice.own.iter().map(|a| IpAddr::V4(*a)).collect();
        // Unclassified IPv4 hosts (the routing primary not in the list) stay.
        let others: Vec<SocketAddr> = self
            .candidates
            .iter()
            .copied()
            .filter(|c| !(c.is_ipv4() && Some(*c) != srflx && known.contains(&c.ip())))
            .collect();
        let mut v: Vec<SocketAddr> = choice
            .ips
            .iter()
            .map(|ip| SocketAddr::new(IpAddr::V4(*ip), port))
            .collect();
        for c in others {
            let hosts = v
                .iter()
                .filter(|a| a.is_ipv4() && Some(**a) != srflx)
                .count();
            let host = c.is_ipv4() && Some(c) != srflx;
            if !v.contains(&c) && !(host && hosts >= MAX_HOST_V4) {
                v.push(c);
            }
        }
        self.candidates = v;
        self.lan_ips = Some(choice.lan.iter().map(|a| IpAddr::V4(*a)).collect());
        for ip in known {
            if !self.own_ips.contains(&ip) {
                self.own_ips.push(ip);
            }
        }
    }

    /// Adds host candidates for all CURRENT interface addresses (the
    /// platform enumerates them per session: a stale or wrong "primary"
    /// address must not be the only one offered on a multi-homed PC).
    /// At most 4 IPv4 host candidates; loopback / unspecified skipped.
    pub fn add_host_candidates(&mut self, ips: &[IpAddr]) {
        let port = self.sock.local_addr().map(|a| a.port()).unwrap_or(0);
        for ip in ips {
            let n = self
                .candidates
                .iter()
                .filter(|c| c.is_ipv4() && Some(**c) != self.srflx)
                .count();
            if n >= 4 {
                break;
            }
            let a = SocketAddr::new(*ip, port);
            if ip.is_ipv4()
                && !ip.is_loopback()
                && !ip.is_unspecified()
                && !self.candidates.contains(&a)
            {
                self.candidates.push(a);
            }
        }
    }

    /// Candidates for the signaling exchange.
    pub fn to_proto(&self) -> Vec<Candidate> {
        self.candidates
            .iter()
            .map(|a| {
                let srflx = Some(*a) == self.srflx;
                Candidate {
                    kind: if srflx {
                        candidate::Kind::Srflx
                    } else {
                        candidate::Kind::Host
                    } as i32,
                    addr: a.to_string(),
                    priority: match (srflx, a) {
                        (true, _) => 50,
                        (false, SocketAddr::V6(_)) => 120,
                        _ => 100,
                    },
                }
            })
            .collect()
    }
}

/// Binding requests from `sock` to both server ports plus a change-port request.
/// Takes at most ~0.7 s (UDP blocked) and typically one server RTT + 0.25 s.
pub fn discover(sock: &dyn Datagram, rv: Rendezvous, local: Option<SocketAddr>) -> NatReport {
    let mut r = NatReport {
        local,
        ..NatReport::default()
    };
    let base = u64::from_le_bytes(rand8()) & !3;
    // (nonce, destination, flags)
    let mut asks: Vec<(u64, SocketAddr, u8)> = vec![(base, rv.main, 0)];
    if let Some(alt) = rv.alt {
        asks.push((base + 1, alt, 0));
        asks.push((base + 2, rv.main, rw::PROBE_CHANGE_PORT));
    }
    let mut got = [false; 3];
    let t0 = Instant::now();
    let end = t0 + Duration::from_millis(1000);
    let mut main_at: Option<Instant> = None;
    let mut alt_sent = false;
    let mut last_send: Option<Instant> = None;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(30)));
    let mut buf = [0u8; 128];
    while Instant::now() < end {
        let now = Instant::now();
        // Phase 1: relay port + change-port request. Phase 2 (the second port)
        // only afterwards: talking to it first would open a port-restricted
        // filter and make the filtering test meaningless.
        let phase2 = asks.len() == 1
            || got[2]
            || main_at
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(250));
        if phase2 && asks.len() > 1 && got[1] {
            break;
        }
        if asks.len() == 1 && got[0] {
            break;
        }
        if last_send.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(150))
        {
            last_send = Some(now);
            for (i, (n, to, f)) in asks.iter().enumerate() {
                if !got[i] && (i != 1 || (phase2 && got[0])) {
                    alt_sent |= i == 1;
                    let _ = sock.send_to(&rw::probe_flags(*n, *f), *to);
                }
            }
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf)
            && let Some((nonce, mapped, _)) = rw::parse_probe_reply(&buf[..n])
            && let Some(i) = asks.iter().position(|a| a.0 == nonce)
            && !got[i]
        {
            got[i] = true;
            match i {
                0 => {
                    r.mapped = Some(mapped);
                    r.rtt_ms = t0.elapsed().as_millis() as u32;
                    main_at = Some(Instant::now());
                    last_send = None; // phase 2 may start right away
                }
                1 => r.mapped_alt = Some(mapped),
                // The change-port reply must really come from the other port.
                _ => {
                    if from != rv.main && !alt_sent {
                        r.filtering = Filtering::Open;
                    }
                }
            }
        }
    }
    r.mapping = match (r.mapped, r.mapped_alt) {
        (None, _) => Mapping::NoUdp,
        (Some(m), _) if local.is_some_and(|l| l == m) => Mapping::Open,
        (Some(_), None) => Mapping::Unknown,
        (Some(a), Some(b)) if a == b => Mapping::Independent,
        _ => Mapping::Dependent,
    };
    if r.filtering == Filtering::Unknown && r.mapped_alt.is_some() {
        r.filtering = Filtering::PortDependent;
    }
    r
}

pub fn rand8() -> [u8; 8] {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    b
}

/// Parses candidates received through signaling (bad entries are skipped).
pub fn parse_candidates(c: &[Candidate]) -> Vec<SocketAddr> {
    parse_addrs(c.iter().map(|c| c.addr.as_str()))
}

/// Parses "ip:port" strings (signaling or `PathOffer`), at most 16.
pub fn parse_addrs<'a>(c: impl Iterator<Item = &'a str>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for a in c.filter_map(|a| a.parse::<SocketAddr>().ok()) {
        if a.port() != 0 && !a.ip().is_unspecified() && !a.ip().is_multicast() && !out.contains(&a)
        {
            out.push(a);
        }
        if out.len() >= 16 {
            break;
        }
    }
    out
}

/// UDP relay address: the advertised one, else `<signaling host>:8953`.
pub fn relay_udp_addr(advertised: &str, signaling_url: &str) -> Option<SocketAddr> {
    if !advertised.trim().is_empty() {
        return advertised.to_socket_addrs().ok()?.next();
    }
    let rest = signaling_url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split(']').next()?.to_string()
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(h, _)| h)
            .to_string()
    };
    (host.as_str(), 8953)
        .to_socket_addrs()
        .ok()?
        .find(SocketAddr::is_ipv4)
}

/// WebSocket relay URL: signaling base + `wss_path` + side.
pub fn relay_ws_url(signaling_url: &str, wss_path: &str, side: u8) -> Option<String> {
    if wss_path.is_empty() {
        return None;
    }
    let base = signaling_url.trim_end_matches('/');
    let base = base.strip_suffix("/ws").unwrap_or(base);
    Some(format!(
        "{base}/{}?side={side}",
        wss_path.trim_start_matches('/')
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            relay_ws_url("wss://ex.org/archdesk/ws", "relay/abcd", 1).unwrap(),
            "wss://ex.org/archdesk/relay/abcd?side=1"
        );
        assert_eq!(
            relay_udp_addr("", "ws://127.0.0.1:8950/ws"),
            Some("127.0.0.1:8953".parse().unwrap())
        );
        assert_eq!(
            relay_udp_addr("127.0.0.1:9000", "wss://x/ws"),
            Some("127.0.0.1:9000".parse().unwrap())
        );
        let c = vec![Candidate {
            kind: 1,
            addr: "10.0.0.1:0".into(),
            priority: 1,
        }];
        assert!(parse_candidates(&c).is_empty());
        assert_eq!(PathKind::parse("relay-wss"), Some(PathKind::RelayWs));
        let rv = Rendezvous::new("1.2.3.4:8953".parse().unwrap(), 0);
        assert_eq!(rv.alt, Some("1.2.3.4:8954".parse().unwrap()));
    }

    #[test]
    fn address_classes() {
        let g = |s: &str| ipv6_global(&s.parse().unwrap());
        assert!(g("2a00:1450:4001:80b::200e"));
        assert!(g("2405:4802:1:2:3:4:5:6"));
        assert!(!g("fe80::1"));
        assert!(!g("fd12::1"));
        assert!(!g("2001:db8::1"));
        assert!(!g("2001:0:1::1"));
        assert!(!g("2002:c000:204::1"));
        assert!(!g("::1"));
        let p = |s: &str| ipv4_private(&s.parse().unwrap());
        assert!(p("10.82.1.2") && p("192.168.1.5") && p("100.64.3.4"));
        assert!(!p("203.0.113.9"));
    }

    fn lif(name: &str, ip: &str, class: IfClass, gateway: bool, metric: u32) -> LocalIf {
        LocalIf {
            name: name.into(),
            ip: ip.parse().unwrap(),
            prefix: 24,
            class,
            gateway,
            metric,
        }
    }

    #[test]
    fn adapter_classes() {
        use IfClass::*;
        let c = |t, n: &str, d: &str| classify_if(t, 0, 24, n, d);
        assert_eq!(
            c(IF_TYPE_WIFI, "Wi-Fi", "Intel(R) Wi-Fi 6 AX201 160MHz"),
            Physical
        );
        assert_eq!(
            c(
                IF_TYPE_ETHERNET,
                "Ethernet",
                "Realtek PCIe GbE Family Controller"
            ),
            Physical
        );
        assert_eq!(
            c(
                IF_TYPE_ETHERNET,
                "vEthernet (WSL)",
                "Hyper-V Virtual Ethernet Adapter"
            ),
            Virtual
        );
        assert_eq!(
            c(
                IF_TYPE_ETHERNET,
                "VirtualBox Host-Only Network",
                "VirtualBox Host-Only Ethernet Adapter"
            ),
            Virtual
        );
        assert_eq!(
            c(IF_TYPE_PROP_VIRTUAL, "singbox_tun", "sing-box Tunnel"),
            Tunnel
        );
        assert_eq!(c(IF_TYPE_PROP_VIRTUAL, "wg0", "WireGuard Tunnel"), Tunnel);
        assert_eq!(
            c(IF_TYPE_ETHERNET, "OpenVPN TAP", "TAP-Windows Adapter V9"),
            Tunnel
        );
        assert_eq!(c(IF_TYPE_PROP_VIRTUAL, "x", "y"), Tunnel);
        assert_eq!(c(IF_TYPE_TUNNEL, "x", "y"), Tunnel);
        assert_eq!(
            classify_if(IF_TYPE_ETHERNET, 0, 32, "Ethernet 3", "Unknown NIC"),
            Tunnel
        );
        assert_eq!(
            c(
                IF_TYPE_WIFI,
                "Local Area Connection* 10",
                "Microsoft Wi-Fi Direct Virtual Adapter #2"
            ),
            Physical
        );
    }

    /// Bug 2026-10-28: with a full-tunnel VPN the Wi-Fi adapter lost its
    /// default gateway and was not offered; the TUN and VPN addresses were.
    /// Now the LAN address is the first candidate and the others are dropped.
    #[test]
    fn lan_candidate_survives_a_fake_vpn_adapter_list() {
        use IfClass::*;
        let ifs = [
            lif("singbox_tun", "172.18.0.1", Tunnel, true, 0),
            lif("Amnezia", "10.118.167.40", Tunnel, true, 1),
            lif("vEthernet (WSL)", "172.29.16.1", Virtual, false, 5000),
            lif("Wi-Fi", "192.168.0.23", Physical, false, 35),
        ];
        let c = host_candidate_ips(&ifs);
        assert_eq!(c.ips, vec!["192.168.0.23".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(c.lan, c.ips);
        assert_eq!(c.own.len(), 4);
        assert_eq!(c.dropped.len(), 3, "{:?}", c.dropped);
        // Only an overlay network: tunnels are offered as the last resort.
        let c = host_candidate_ips(&ifs[..2]);
        assert_eq!(c.ips.len(), 2);
        assert!(c.lan.is_empty(), "a tunnel address never makes a LAN pair");
        // Gateway adapters first, then metric; link-local only when alone.
        let ifs = [
            lif("Ethernet 2", "169.254.10.2", Physical, false, 5),
            lif("Wi-Fi", "192.168.0.23", Physical, true, 50),
            lif("Ethernet", "10.0.0.5", Physical, false, 10),
            lif("Wi-Fi", "169.254.3.3", Physical, false, 50),
        ];
        let c = host_candidate_ips(&ifs);
        let s: Vec<String> = c.ips.iter().map(ToString::to_string).collect();
        assert_eq!(
            s,
            ["192.168.0.23", "10.0.0.5", "169.254.10.2"],
            "patch cord kept"
        );
    }

    #[test]
    fn apply_interfaces_replaces_vpn_primary() {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = s.local_addr().unwrap().port();
        let mut ep = Endpoint::gather(
            Arc::new(s),
            Some("172.18.0.1".parse().unwrap()),
            None,
            None,
            None,
        );
        ep.srflx = Some("203.0.113.10:4000".parse().unwrap());
        ep.candidates.push("203.0.113.10:4000".parse().unwrap());
        ep.apply_interfaces(&[
            lif("tun", "172.18.0.1", IfClass::Tunnel, true, 0),
            lif("Wi-Fi", "192.168.0.23", IfClass::Physical, false, 35),
        ]);
        let want: Vec<SocketAddr> = vec![
            SocketAddr::new("192.168.0.23".parse().unwrap(), port),
            "203.0.113.10:4000".parse().unwrap(),
        ];
        assert_eq!(ep.candidates, want);
        assert_eq!(ep.lan_ips, Some(vec!["192.168.0.23".parse().unwrap()]));
        assert!(ep.own_ips.contains(&"172.18.0.1".parse().unwrap()));
    }

    #[test]
    fn nat_report_proto() {
        let r = NatReport {
            local: Some("10.0.0.2:5000".parse().unwrap()),
            mapped: Some("203.0.113.1:6000".parse().unwrap()),
            mapped_alt: Some("203.0.113.1:6004".parse().unwrap()),
            mapping: Mapping::Dependent,
            filtering: Filtering::PortDependent,
            ..NatReport::default()
        };
        assert_eq!(r.port_delta(), 4);
        assert!(!r.port_preserved());
        let s = NatSummary::from_proto(&r.to_proto());
        assert_eq!(s, r.summary());
        assert_eq!(s.ports, vec![6000, 6004]);
        assert!(r.describe().contains("edm"));
    }
}
