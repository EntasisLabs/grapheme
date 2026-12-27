//! Pure-Rust user-mode network stack (`kwnet`) and fail-closed Grapheme policy proxy.
//!
//! Security & correctness invariants:
//! - Fail-closed `http:<domain>` enforcement: NEVER trusts guest-chosen IP for `http:`
//!   grants; resolves the sniffed HTTP `Host` / TLS ClientHello SNI on the host and
//!   rejects all non-global IPv4 ranges (`0.0.0.0/8`, RFC1918, loopback, link-local,
//!   CGNAT `100.64.0.0/10`, benchmark `198.18.0.0/15`, multicast, reserved).
//! - Fail-closed DNS: refuses ungranted domains (`NXDOMAIN`), strips all non-global IPs
//!   from external DNS responses (prevents DNS rebinding to `127.0.0.1` / `169.254.169.254`).
//! - Fail-closed `tcp:<host>:<port>` parsing: malformed ports are dropped, never widened.
//! - Non-blocking VM thread: outbound writes flow through bounded per-connection writer
//!   channels (strict FIFO ordering across `held` flush + live writes; zero VM thread blocking).
//! - Bounded resources: caps concurrent DNS workers, active TCP connections, `to_guest`
//!   queue, and `Connecting { held }` buffers; reaps closed connections on clean FIN/FIN.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde::Serialize;

pub const IRQ_NET: u32 = 1 << 2;

pub const GUEST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
const HOST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const BROADCAST_MAC: [u8; 6] = [0xff; 6];

const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);

const ETH_TYPE_IPV4: u16 = 0x0800;
const ETH_TYPE_ARP: u16 = 0x0806;

const IP_PROTO_ICMP: u8 = 1;
const IP_PROTO_TCP: u8 = 6;
const IP_PROTO_UDP: u8 = 17;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

const TCP_MSS: usize = 1440;
const HOST_RECV_WINDOW: u16 = 65535;
const MAX_SNIFF_BYTES: usize = 16 * 1024;
const MAX_HELD_BYTES: usize = 64 * 1024;
const MAX_TCP_CONNS: usize = 128;
const MAX_TX_QUEUE: usize = 1024;
const MAX_DNS_WORKERS: usize = 16;
const MAX_DNS_CACHE: usize = 4096;

#[derive(Debug, Clone, Default)]
pub struct NetPolicy {
    pub http_domains: Vec<String>,
    pub tcp_targets: Vec<(String, Option<u16>)>,
    pub listen_addrs: Vec<String>,
    pub disabled: bool,
}

impl NetPolicy {
    pub fn from_grants(grants: &[String], no_net: bool) -> Self {
        let mut policy = Self {
            disabled: no_net,
            ..Self::default()
        };
        for raw in grants {
            let trimmed = raw.trim();
            if let Some(domain) = trimmed.strip_prefix("http:") {
                let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
                if !d.is_empty() {
                    policy.http_domains.push(d);
                }
            } else if let Some(target) = trimmed.strip_prefix("tcp:") {
                let t = target.trim().to_ascii_lowercase();
                // Fail-closed: drop malformed port grants instead of treating them as wildcard.
                if let Some(parsed) = parse_tcp_target(&t) {
                    policy.tcp_targets.push(parsed);
                }
            } else if trimmed == "net.listen" {
                policy.listen_addrs.push("127.0.0.1:*".to_string());
                policy.listen_addrs.push("localhost:*".to_string());
            } else if let Some(pat) = trimmed.strip_prefix("net.listen:") {
                let p = pat.trim().to_ascii_lowercase();
                if !p.is_empty() {
                    policy.listen_addrs.push(p);
                }
            }
        }
        policy
    }

    pub fn is_guest_net_enabled(&self) -> bool {
        !self.disabled && (!self.http_domains.is_empty() || !self.tcp_targets.is_empty())
    }

    pub fn check_listen_grant(&self, bind_addr: &str) -> Result<(), String> {
        if self.listen_addrs.is_empty() {
            return Err(format!(
                "policy refused daemon bind '{bind_addr}': add \"net.listen:{bind_addr}\" under [capabilities.unkernel].allow"
            ));
        }
        let norm = bind_addr.trim().to_ascii_lowercase();
        let (host, port) = split_host_port(&norm);
        for pat in &self.listen_addrs {
            if pat == "*" || pat == &norm {
                return Ok(());
            }
            let (ph, pp) = split_host_port(pat);
            let host_ok = ph == "*"
                || ph == host
                || (ph == "localhost" && host == "127.0.0.1")
                || (ph == "127.0.0.1" && host == "localhost");
            let port_ok = pp.is_none() || pp == Some("*") || pp == port;
            if host_ok && port_ok {
                return Ok(());
            }
        }
        Err(format!(
            "policy refused daemon bind '{bind_addr}': not matched by net.listen grants ({:?})",
            self.listen_addrs
        ))
    }

    pub fn allows_loopback_tcp(&self) -> bool {
        self.tcp_targets
            .iter()
            .any(|(h, _)| h == "localhost" || h == "127.0.0.1")
    }

    pub fn is_dns_allowed(&self, domain: &str) -> bool {
        let name = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        if name.is_empty() {
            return false;
        }
        if name == "localhost" {
            return self.allows_loopback_tcp();
        }
        if self.http_domains.iter().any(|p| match_domain(&name, p)) {
            return true;
        }
        self.tcp_targets
            .iter()
            .any(|(host_pat, _)| match_domain(&name, host_pat))
    }

    /// True if `dst_ip:port` is explicitly authorized via a `tcp:` grant.
    /// Non-global IPs are ONLY allowed when explicitly named as a literal IP (or
    /// `localhost`/`127.0.0.1` for `GATEWAY_IP`) — never via external domain DNS rebinding.
    pub fn allows_tcp_direct(
        &self,
        dst_ip: Ipv4Addr,
        dns_names: Option<&HashSet<String>>,
        port: u16,
    ) -> bool {
        let ip_str = dst_ip.to_string();
        let effective_ip = if dst_ip == GATEWAY_IP {
            "127.0.0.1"
        } else {
            ip_str.as_str()
        };
        let is_non_global = dst_ip == GATEWAY_IP || is_non_global_ipv4(dst_ip);
        for (host_pat, port_pat) in &self.tcp_targets {
            if let Some(p) = port_pat
                && *p != port
            {
                continue;
            }
            if host_pat == effective_ip || host_pat == &ip_str {
                return true;
            }
            if dst_ip == GATEWAY_IP && (host_pat == "localhost" || host_pat == "127.0.0.1") {
                return true;
            }
            if !is_non_global {
                if host_pat == "*" {
                    return true;
                }
                if let Some(names) = dns_names
                    && names.iter().any(|n| match_domain(n, host_pat))
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn allows_http_host(&self, sniffed_name: &str, port: u16) -> bool {
        if port != 80 && port != 443 {
            return false;
        }
        let clean = sniffed_name
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if clean.is_empty() || clean.parse::<IpAddr>().is_ok() {
            return false;
        }
        self.http_domains.iter().any(|p| match_domain(&clean, p))
    }

    pub fn needs_http_sniff(
        &self,
        dst_ip: Ipv4Addr,
        dns_names: Option<&HashSet<String>>,
        port: u16,
    ) -> bool {
        if self.allows_tcp_direct(dst_ip, dns_names, port) {
            return false;
        }
        if dst_ip == GATEWAY_IP || is_non_global_ipv4(dst_ip) {
            return false;
        }
        if (port != 80 && port != 443) || self.http_domains.is_empty() {
            return false;
        }
        // Only allow HTTP/TLS sniffing on IPs that the guest legitimately resolved
        // through our policy-gated DNS server for an allowed `http:` domain.
        dns_names.is_some_and(|names| {
            names
                .iter()
                .any(|n| self.http_domains.iter().any(|p| match_domain(n, p)))
        })
    }
}

fn parse_tcp_target(raw: &str) -> Option<(String, Option<u16>)> {
    if raw.is_empty() || raw.contains('[') || raw.contains(']') {
        return None;
    }
    if let Some((host, port_s)) = raw.rsplit_once(':') {
        let host = host.trim();
        let port_s = port_s.trim();
        if host.is_empty() || port_s.is_empty() {
            return None;
        }
        if port_s == "*" {
            return Some((host.to_string(), None));
        }
        let port = port_s.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some((host.to_string(), Some(port)))
    } else {
        Some((raw.to_string(), None))
    }
}

fn split_host_port(s: &str) -> (&str, Option<&str>) {
    match s.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (s, None),
    }
}

pub fn match_domain(hostname: &str, pattern: &str) -> bool {
    let host = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || pat.is_empty() {
        return false;
    }
    if pat == "*" {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        return host.ends_with(&format!(".{suffix}")) && host.len() > suffix.len() + 1;
    }
    host == pat
}

/// Comprehensive non-global IPv4 check blocking loopback, RFC1918, link-local,
/// CGNAT/cloud-VPC (`100.64.0.0/10`), `0.0.0.0/8`, IETF protocol (`192.0.0.0/24`),
/// benchmark (`198.18.0.0/15`), multicast, and reserved (`240.0.0.0/4`).
pub fn is_non_global_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0 // 0.0.0.0/8 ("this network" / Linux loopback alias)
        || a == 10 // 10.0.0.0/8 RFC1918
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT / Tailscale / cloud metadata
        || a == 127 // 127.0.0.0/8 loopback
        || (a == 169 && b == 254) // 169.254.0.0/16 link-local / AWS+GCP IMDS
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 RFC1918
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF protocol assignments
        || (a == 192 && b == 168) // 192.168.0.0/16 RFC1918
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmark
        || a >= 224 // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved + broadcast
}

/// Extract HTTP/1.x `Host` header (without `:port`) from initial request bytes.
/// Rejects duplicate `Host:` headers and mismatched absolute-form request targets.
/// Returns `Ok(Some(host))` when parsed, `Ok(None)` if incomplete, `Err(())` if invalid/not HTTP.
pub fn sniff_http_host(buf: &[u8]) -> Result<Option<String>, ()> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
    let head = match header_end {
        Some(pos) => &buf[..pos],
        None => {
            if buf.len() >= MAX_SNIFF_BYTES {
                return Err(());
            }
            return Ok(None);
        }
    };
    let text = std::str::from_utf8(head).map_err(|_| ())?;
    let mut lines = text.split("\r\n");
    let req_line = lines.next().ok_or(())?;
    let mut parts = req_line.split_whitespace();
    let _method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    let version = parts.next().ok_or(())?;
    if !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return Err(());
    }

    // Extract optional host from absolute-form request target (`http://host/path`).
    let target_host = if let Some(rest) = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"))
    {
        let authority = rest.split('/').next().unwrap_or("");
        let h = authority.split(':').next().unwrap_or("").trim();
        if h.is_empty() {
            return Err(());
        }
        Some(h.to_ascii_lowercase())
    } else if target.starts_with('/') || target == "*" {
        None
    } else {
        return Err(());
    };

    let mut found_host: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            // Reject duplicate Host headers (HTTP request smuggling).
            if found_host.is_some() {
                return Err(());
            }
            let raw = v.trim();
            if raw.is_empty() || raw.contains(char::is_whitespace) || raw.contains('@') {
                return Err(());
            }
            let host = raw
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if host.is_empty() {
                return Err(());
            }
            found_host = Some(host);
        }
    }

    let host = found_host.ok_or(())?;
    if let Some(th) = target_host
        && th.trim_end_matches('.') != host
    {
        return Err(());
    }
    Ok(Some(host))
}

/// Extract TLS ClientHello SNI `host_name` from initial record bytes.
/// Returns `Ok(Some(sni))` when parsed, `Ok(None)` if incomplete, `Err(())` if not TLS ClientHello.
pub fn sniff_tls_sni(buf: &[u8]) -> Result<Option<String>, ()> {
    if buf.len() < 5 {
        return Ok(None);
    }
    if buf[0] != 0x16 || buf[1] != 0x03 {
        return Err(());
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if rec_len > 18_432 {
        return Err(());
    }
    if buf.len() < 5 + rec_len {
        return Ok(None);
    }
    let hs = &buf[5..5 + rec_len];
    if hs.len() < 4 || hs[0] != 0x01 {
        return Err(());
    }
    let hs_len = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | (hs[3] as usize);
    if hs.len() < 4 + hs_len {
        return Ok(None);
    }
    let body = &hs[4..4 + hs_len];
    let mut p = 0usize;
    if body.len() < p + 34 {
        return Err(());
    }
    p += 34;
    if body.len() < p + 1 {
        return Err(());
    }
    let sid_len = body[p] as usize;
    p += 1 + sid_len;
    if body.len() < p + 2 {
        return Err(());
    }
    let cs_len = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
    p += 2 + cs_len;
    if body.len() < p + 1 {
        return Err(());
    }
    let comp_len = body[p] as usize;
    p += 1 + comp_len;
    if body.len() < p + 2 {
        return Err(());
    }
    let ext_total = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
    p += 2;
    let ext_end = (p + ext_total).min(body.len());
    while p + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([body[p], body[p + 1]]);
        let ext_len = u16::from_be_bytes([body[p + 2], body[p + 3]]) as usize;
        p += 4;
        if p + ext_len > ext_end {
            break;
        }
        if ext_type == 0x0000 {
            let mut ep = p;
            if ep + 2 <= p + ext_len {
                let list_len = u16::from_be_bytes([body[ep], body[ep + 1]]) as usize;
                ep += 2;
                let list_end = (ep + list_len).min(p + ext_len);
                while ep + 3 <= list_end {
                    let name_type = body[ep];
                    let name_len = u16::from_be_bytes([body[ep + 1], body[ep + 2]]) as usize;
                    ep += 3;
                    if ep + name_len > list_end {
                        break;
                    }
                    if name_type == 0 {
                        if let Ok(s) = std::str::from_utf8(&body[ep..ep + name_len]) {
                            return Ok(Some(s.trim_end_matches('.').to_ascii_lowercase()));
                        }
                        return Err(());
                    }
                    ep += name_len;
                }
            }
        }
        p += ext_len;
    }
    Err(())
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NetStatsSnapshot {
    pub enabled: bool,
    pub tx_frames: u64,
    pub rx_frames: u64,
    pub dns_allowed: u64,
    pub dns_blocked: u64,
    pub tcp_allowed: u64,
    pub tcp_blocked: u64,
}

#[derive(Default)]
struct NetStats {
    tx_frames: AtomicU64,
    rx_frames: AtomicU64,
    dns_allowed: AtomicU64,
    dns_blocked: AtomicU64,
    tcp_allowed: AtomicU64,
    tcp_blocked: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TcpKey {
    guest_port: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
}

enum OutboundMsg {
    Data(Vec<u8>),
    Fin,
}

enum UpstreamTarget {
    DirectIp(Ipv4Addr),
    VerifiedHost(String),
}

enum TcpPhase {
    Sniffing { held: Vec<u8> },
    Open { tx: mpsc::SyncSender<OutboundMsg> },
    Closed,
}

struct TcpConn {
    key: TcpKey,
    host_seq: u32,
    guest_next_seq: u32,
    guest_fin_received: bool,
    host_fin_sent: bool,
    phase: TcpPhase,
}

struct TcpConnHandle {
    state: Mutex<TcpConn>,
}

struct NetInner {
    to_guest: VecDeque<Vec<u8>>,
    dns_reverse: HashMap<Ipv4Addr, HashSet<String>>,
    conns: HashMap<TcpKey, Arc<TcpConnHandle>>,
    next_ip_id: u16,
    next_isn: u32,
}

pub struct NetHost {
    policy: NetPolicy,
    inner: Mutex<NetInner>,
    stats: NetStats,
    active_dns: AtomicUsize,
    closed: AtomicBool,
    raise_irq: Arc<dyn Fn() + Send + Sync>,
}

impl NetHost {
    pub fn new(policy: NetPolicy, raise_irq: Arc<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            policy,
            inner: Mutex::new(NetInner {
                to_guest: VecDeque::new(),
                dns_reverse: HashMap::new(),
                conns: HashMap::new(),
                next_ip_id: 1,
                next_isn: 0x1000_0001,
            }),
            stats: NetStats::default(),
            active_dns: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            raise_irq,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.policy.is_guest_net_enabled()
    }

    pub fn stats_snapshot(&self) -> NetStatsSnapshot {
        NetStatsSnapshot {
            enabled: self.is_enabled(),
            tx_frames: self.stats.tx_frames.load(Ordering::Relaxed),
            rx_frames: self.stats.rx_frames.load(Ordering::Relaxed),
            dns_allowed: self.stats.dns_allowed.load(Ordering::Relaxed),
            dns_blocked: self.stats.dns_blocked.load(Ordering::Relaxed),
            tcp_allowed: self.stats.tcp_allowed.load(Ordering::Relaxed),
            tcp_blocked: self.stats.tcp_blocked.load(Ordering::Relaxed),
        }
    }

    pub fn next_to_guest_len(&self) -> i64 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.to_guest.front().map(|f| f.len() as i64).unwrap_or(0)
    }

    pub fn pop_to_guest(&self, dst: Option<&mut [u8]>) -> i64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(frame) = g.to_guest.pop_front() else {
            return 0;
        };
        let n = frame.len();
        if let Some(buf) = dst {
            let copy = n.min(buf.len());
            buf[..copy].copy_from_slice(&frame[..copy]);
        }
        self.stats.rx_frames.fetch_add(1, Ordering::Relaxed);
        n as i64
    }

    pub fn close_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let handles: Vec<Arc<TcpConnHandle>> = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.conns.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            let mut st = h.state.lock().unwrap_or_else(|e| e.into_inner());
            st.phase = TcpPhase::Closed;
        }
    }

    fn enqueue_frame(&self, frame: Vec<u8>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.to_guest.len() >= MAX_TX_QUEUE {
                return;
            }
            g.to_guest.push_back(frame);
        }
        (self.raise_irq)();
    }

    fn alloc_ip_id(&self) -> u16 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = g.next_ip_id;
        g.next_ip_id = g.next_ip_id.wrapping_add(1);
        id
    }

    fn alloc_isn(&self) -> u32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let isn = g.next_isn;
        g.next_isn = g.next_isn.wrapping_add(64_001);
        isn
    }

    pub fn on_guest_frame(self: &Arc<Self>, frame: &[u8]) {
        if !self.is_enabled() || frame.len() < 14 {
            return;
        }
        self.stats.tx_frames.fetch_add(1, Ordering::Relaxed);
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        let payload = &frame[14..];
        match ethertype {
            ETH_TYPE_ARP => self.handle_arp(payload),
            ETH_TYPE_IPV4 => self.handle_ipv4(payload),
            _ => {}
        }
    }

    fn handle_arp(&self, pkt: &[u8]) {
        if pkt.len() < 28 {
            return;
        }
        let htype = u16::from_be_bytes([pkt[0], pkt[1]]);
        let ptype = u16::from_be_bytes([pkt[2], pkt[3]]);
        let oper = u16::from_be_bytes([pkt[6], pkt[7]]);
        if htype != 1 || ptype != ETH_TYPE_IPV4 || oper != 1 {
            return;
        }
        let sender_mac: [u8; 6] = pkt[8..14].try_into().unwrap();
        let sender_ip: [u8; 4] = pkt[14..18].try_into().unwrap();
        let target_ip = Ipv4Addr::new(pkt[24], pkt[25], pkt[26], pkt[27]);
        if target_ip == GUEST_IP {
            return;
        }
        let mut reply = Vec::with_capacity(42);
        reply.extend_from_slice(&sender_mac);
        reply.extend_from_slice(&HOST_MAC);
        reply.extend_from_slice(&ETH_TYPE_ARP.to_be_bytes());
        reply.extend_from_slice(&1u16.to_be_bytes());
        reply.extend_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        reply.push(6);
        reply.push(4);
        reply.extend_from_slice(&2u16.to_be_bytes());
        reply.extend_from_slice(&HOST_MAC);
        reply.extend_from_slice(&target_ip.octets());
        reply.extend_from_slice(&sender_mac);
        reply.extend_from_slice(&sender_ip);
        self.enqueue_frame(reply);
    }

    fn handle_ipv4(self: &Arc<Self>, pkt: &[u8]) {
        if pkt.len() < 20 || (pkt[0] >> 4) != 4 {
            return;
        }
        let ihl = ((pkt[0] & 0x0f) as usize) * 4;
        let total_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
        let flags_frag = u16::from_be_bytes([pkt[6], pkt[7]]);
        // Reject fragmented IPv4 packets (MF flag or non-zero fragment offset).
        if (flags_frag & 0x3fff) != 0 {
            return;
        }
        if ihl < 20 || total_len < ihl || total_len > pkt.len() {
            return;
        }
        let proto = pkt[9];
        let src_ip = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
        let dst_ip = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
        let body = &pkt[ihl..total_len];

        match proto {
            IP_PROTO_ICMP => self.handle_icmp(src_ip, dst_ip, body),
            IP_PROTO_UDP => self.handle_udp(src_ip, dst_ip, body),
            IP_PROTO_TCP => self.handle_tcp(src_ip, dst_ip, body),
            _ => {}
        }
    }

    fn handle_icmp(&self, src_ip: Ipv4Addr, dst_ip: Ipv4Addr, body: &[u8]) {
        if body.len() < 8 || body[0] != 8 {
            return;
        }
        if dst_ip != GATEWAY_IP && dst_ip != DNS_IP {
            return;
        }
        let mut reply = body.to_vec();
        reply[0] = 0;
        reply[2] = 0;
        reply[3] = 0;
        let csum = internet_checksum(&reply);
        reply[2..4].copy_from_slice(&csum.to_be_bytes());
        self.send_ipv4(dst_ip, src_ip, IP_PROTO_ICMP, &reply, GUEST_MAC);
    }

    fn handle_udp(self: &Arc<Self>, src_ip: Ipv4Addr, dst_ip: Ipv4Addr, body: &[u8]) {
        if body.len() < 8 {
            return;
        }
        let src_port = u16::from_be_bytes([body[0], body[1]]);
        let dst_port = u16::from_be_bytes([body[2], body[3]]);
        let udp_len = u16::from_be_bytes([body[4], body[5]]) as usize;
        if udp_len < 8 || udp_len > body.len() {
            return;
        }
        let payload = &body[8..udp_len];

        if src_port == 68 && dst_port == 67 {
            self.handle_dhcp(payload);
        } else if dst_ip == DNS_IP && dst_port == 53 {
            self.handle_dns(src_ip, src_port, payload.to_vec());
        }
    }

    fn handle_dhcp(&self, req: &[u8]) {
        if req.len() < 240 || req[0] != 1 {
            return;
        }
        if req[236..240] != [99, 130, 83, 99] {
            return;
        }
        let xid = &req[4..8];
        let chaddr = &req[28..34];
        let mut msg_type = 0u8;
        let mut p = 240usize;
        while p < req.len() {
            let opt = req[p];
            p += 1;
            if opt == 255 {
                break;
            }
            if opt == 0 {
                continue;
            }
            if p >= req.len() {
                break;
            }
            let len = req[p] as usize;
            p += 1;
            if p + len > req.len() {
                break;
            }
            if opt == 53 && len == 1 {
                msg_type = req[p];
            }
            p += len;
        }
        let reply_type = match msg_type {
            1 => 2u8,
            3 => 5u8,
            _ => return,
        };

        let mut resp = vec![0u8; 300];
        resp[0] = 2;
        resp[1] = 1;
        resp[2] = 6;
        resp[4..8].copy_from_slice(xid);
        resp[16..20].copy_from_slice(&GUEST_IP.octets());
        resp[20..24].copy_from_slice(&GATEWAY_IP.octets());
        resp[28..34].copy_from_slice(chaddr);
        resp[236..240].copy_from_slice(&[99, 130, 83, 99]);
        let mut o = 240usize;
        resp[o..o + 3].copy_from_slice(&[53, 1, reply_type]);
        o += 3;
        resp[o] = 54;
        resp[o + 1] = 4;
        resp[o + 2..o + 6].copy_from_slice(&GATEWAY_IP.octets());
        o += 6;
        resp[o] = 51;
        resp[o + 1] = 4;
        resp[o + 2..o + 6].copy_from_slice(&86_400u32.to_be_bytes());
        o += 6;
        resp[o] = 1;
        resp[o + 1] = 4;
        resp[o + 2..o + 6].copy_from_slice(&NETMASK.octets());
        o += 6;
        resp[o] = 3;
        resp[o + 1] = 4;
        resp[o + 2..o + 6].copy_from_slice(&GATEWAY_IP.octets());
        o += 6;
        resp[o] = 6;
        resp[o + 1] = 4;
        resp[o + 2..o + 6].copy_from_slice(&DNS_IP.octets());
        o += 6;
        resp[o] = 255;
        o += 1;
        resp.truncate(o.max(272));

        self.send_udp(
            GATEWAY_IP,
            67,
            Ipv4Addr::BROADCAST,
            68,
            &resp,
            BROADCAST_MAC,
        );
    }

    fn handle_dns(self: &Arc<Self>, guest_ip: Ipv4Addr, guest_port: u16, req: Vec<u8>) {
        let Some((qname, qtype, qend)) = parse_dns_question(&req) else {
            return;
        };
        if !self.policy.is_dns_allowed(&qname) {
            self.stats.dns_blocked.fetch_add(1, Ordering::Relaxed);
            let resp = build_dns_response(&req, qend, 3, &[]);
            self.send_udp(DNS_IP, 53, guest_ip, guest_port, &resp, GUEST_MAC);
            return;
        }
        self.stats.dns_allowed.fetch_add(1, Ordering::Relaxed);
        if qtype != 1 {
            let resp = build_dns_response(&req, qend, 0, &[]);
            self.send_udp(DNS_IP, 53, guest_ip, guest_port, &resp, GUEST_MAC);
            return;
        }
        let lower = qname.trim_end_matches('.').to_ascii_lowercase();
        if lower == "localhost" {
            let addrs = if self.policy.allows_loopback_tcp() {
                vec![GATEWAY_IP]
            } else {
                Vec::new()
            };
            let rcode = if addrs.is_empty() { 3 } else { 0 };
            let resp = build_dns_response(&req, qend, rcode, &addrs);
            self.send_udp(DNS_IP, 53, guest_ip, guest_port, &resp, GUEST_MAC);
            return;
        }

        // Bound concurrent DNS resolution threads.
        if self.active_dns.fetch_add(1, Ordering::SeqCst) >= MAX_DNS_WORKERS {
            self.active_dns.fetch_sub(1, Ordering::SeqCst);
            let resp = build_dns_response(&req, qend, 2, &[]); // SERVFAIL
            self.send_udp(DNS_IP, 53, guest_ip, guest_port, &resp, GUEST_MAC);
            return;
        }

        let host = Arc::clone(self);
        thread::spawn(move || {
            let addrs: Vec<Ipv4Addr> = match (lower.as_str(), 0u16).to_socket_addrs() {
                Ok(iter) => iter
                    .filter_map(|sa| match sa.ip() {
                        // Filter out ALL non-global IPv4s so DNS rebinding cannot target
                        // host loopback, cloud IMDS, CGNAT, or RFC1918 LAN services.
                        IpAddr::V4(v4) if !is_non_global_ipv4(v4) => Some(v4),
                        _ => None,
                    })
                    .take(4)
                    .collect(),
                Err(_) => Vec::new(),
            };
            if addrs.is_empty() {
                let resp = build_dns_response(&req, qend, 3, &[]);
                host.send_udp(DNS_IP, 53, guest_ip, guest_port, &resp, GUEST_MAC);
            } else {
                {
                    let mut g = host.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.dns_reverse.len() >= MAX_DNS_CACHE {
                        g.dns_reverse.clear();
                    }
                    for ip in &addrs {
                        g.dns_reverse.entry(*ip).or_default().insert(lower.clone());
                    }
                }
                let resp = build_dns_response(&req, qend, 0, &addrs);
                host.send_udp(DNS_IP, 53, guest_ip, guest_port, &resp, GUEST_MAC);
            }
            host.active_dns.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn handle_tcp(self: &Arc<Self>, _src_ip: Ipv4Addr, dst_ip: Ipv4Addr, body: &[u8]) {
        if body.len() < 20 {
            return;
        }
        let guest_port = u16::from_be_bytes([body[0], body[1]]);
        let remote_port = u16::from_be_bytes([body[2], body[3]]);
        let seq = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
        let ack = u32::from_be_bytes([body[8], body[9], body[10], body[11]]);
        let data_off = ((body[12] >> 4) as usize) * 4;
        let flags = body[13];
        if data_off < 20 || data_off > body.len() {
            return;
        }
        let payload = &body[data_off..];
        let key = TcpKey {
            guest_port,
            remote_ip: dst_ip,
            remote_port,
        };

        // Handle new connection SYN.
        if (flags & TCP_SYN) != 0 && (flags & TCP_ACK) == 0 {
            let (existing, active_count, dns_names) = {
                let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                (
                    g.conns.contains_key(&key),
                    g.conns.len(),
                    g.dns_reverse.get(&dst_ip).cloned(),
                )
            };
            if existing {
                // Ignore retransmitted SYN for an already tracked connection.
                return;
            }
            if active_count >= MAX_TCP_CONNS {
                self.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                self.send_tcp(key, 0, seq.wrapping_add(1), TCP_RST | TCP_ACK, &[]);
                return;
            }

            let direct_ok = self
                .policy
                .allows_tcp_direct(dst_ip, dns_names.as_ref(), remote_port);
            let sniff_needed =
                self.policy
                    .needs_http_sniff(dst_ip, dns_names.as_ref(), remote_port);

            if !direct_ok && !sniff_needed {
                self.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                self.send_tcp(key, 0, seq.wrapping_add(1), TCP_RST | TCP_ACK, &[]);
                return;
            }

            let isn = self.alloc_isn();
            let guest_next = seq.wrapping_add(1);
            if sniff_needed {
                let handle = Arc::new(TcpConnHandle {
                    state: Mutex::new(TcpConn {
                        key,
                        host_seq: isn.wrapping_add(1),
                        guest_next_seq: guest_next,
                        guest_fin_received: false,
                        host_fin_sent: false,
                        phase: TcpPhase::Sniffing { held: Vec::new() },
                    }),
                });
                {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.conns.insert(key, handle);
                }
                self.send_tcp_synack(key, isn, guest_next);
            } else {
                let (tx, rx) = mpsc::sync_channel::<OutboundMsg>(64);
                let handle = Arc::new(TcpConnHandle {
                    state: Mutex::new(TcpConn {
                        key,
                        host_seq: isn.wrapping_add(1),
                        guest_next_seq: guest_next,
                        guest_fin_received: false,
                        host_fin_sent: false,
                        phase: TcpPhase::Open { tx },
                    }),
                });
                {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.conns.insert(key, Arc::clone(&handle));
                }
                self.send_tcp_synack(key, isn, guest_next);
                self.spawn_upstream_bridge(
                    handle,
                    UpstreamTarget::DirectIp(dst_ip),
                    remote_port,
                    Vec::new(),
                    false,
                    rx,
                );
            }
            return;
        }

        let handle = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.conns.get(&key).cloned()
        };
        let Some(handle) = handle else {
            if (flags & TCP_RST) == 0 {
                let rst_seq = if (flags & TCP_ACK) != 0 { ack } else { 0 };
                self.send_tcp(
                    key,
                    rst_seq,
                    seq.wrapping_add(payload.len() as u32),
                    TCP_RST,
                    &[],
                );
            }
            return;
        };

        if (flags & TCP_RST) != 0 {
            self.drop_conn(&handle);
            return;
        }

        let mut start_verified_connect: Option<(
            String,
            Vec<u8>,
            bool,
            mpsc::Receiver<OutboundMsg>,
        )> = None;
        let mut send_rst = false;
        let mut ack_to_send: Option<(u32, u32)> = None;
        let mut cleanup_both_closed = false;

        {
            let mut st = handle.state.lock().unwrap_or_else(|e| e.into_inner());

            if seq == st.guest_next_seq {
                let mut advanced = false;
                if !payload.is_empty() {
                    st.guest_next_seq = st.guest_next_seq.wrapping_add(payload.len() as u32);
                    advanced = true;
                }
                let fin = (flags & TCP_FIN) != 0;
                if fin && !st.guest_fin_received {
                    st.guest_fin_received = true;
                    st.guest_next_seq = st.guest_next_seq.wrapping_add(1);
                    advanced = true;
                }
                if advanced {
                    ack_to_send = Some((st.host_seq, st.guest_next_seq));
                }

                match &mut st.phase {
                    TcpPhase::Sniffing { held } => {
                        if held.len().saturating_add(payload.len()) > MAX_HELD_BYTES {
                            self.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                            send_rst = true;
                        } else {
                            held.extend_from_slice(payload);
                            let sniff = if key.remote_port == 443 {
                                sniff_tls_sni(held)
                            } else {
                                sniff_http_host(held)
                            };
                            match sniff {
                                Ok(Some(name)) => {
                                    if self.policy.allows_http_host(&name, key.remote_port) {
                                        let buf = std::mem::take(held);
                                        let (tx, rx) = mpsc::sync_channel::<OutboundMsg>(64);
                                        st.phase = TcpPhase::Open { tx };
                                        start_verified_connect =
                                            Some((name, buf, st.guest_fin_received, rx));
                                    } else {
                                        self.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                                        send_rst = true;
                                    }
                                }
                                Ok(None) => {
                                    if fin || held.len() >= MAX_SNIFF_BYTES {
                                        self.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                                        send_rst = true;
                                    }
                                }
                                Err(()) => {
                                    self.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                                    send_rst = true;
                                }
                            }
                        }
                    }
                    TcpPhase::Open { tx } => {
                        if !payload.is_empty()
                            && tx.try_send(OutboundMsg::Data(payload.to_vec())).is_err()
                        {
                            send_rst = true;
                        }
                        if fin && !send_rst {
                            let _ = tx.try_send(OutboundMsg::Fin);
                        }
                    }
                    TcpPhase::Closed => {}
                }

                if st.guest_fin_received && st.host_fin_sent {
                    cleanup_both_closed = true;
                }
            } else {
                // Out-of-order or retransmitted packet: emit duplicate ACK for expected seq.
                ack_to_send = Some((st.host_seq, st.guest_next_seq));
            }
        }

        if send_rst {
            let (hseq, gnext) = {
                let st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.host_seq, st.guest_next_seq)
            };
            self.drop_conn(&handle);
            self.send_tcp(key, hseq, gnext, TCP_RST | TCP_ACK, &[]);
            return;
        }

        if let Some((hseq, gnext)) = ack_to_send {
            self.send_tcp(key, hseq, gnext, TCP_ACK, &[]);
        }

        if let Some((verified_name, initial_bytes, initial_fin, rx)) = start_verified_connect {
            self.spawn_upstream_bridge(
                handle,
                UpstreamTarget::VerifiedHost(verified_name),
                key.remote_port,
                initial_bytes,
                initial_fin,
                rx,
            );
            return;
        }

        if cleanup_both_closed {
            self.drop_conn(&handle);
        }
    }

    fn spawn_upstream_bridge(
        self: &Arc<Self>,
        handle: Arc<TcpConnHandle>,
        target: UpstreamTarget,
        dst_port: u16,
        initial_bytes: Vec<u8>,
        initial_fin: bool,
        rx: mpsc::Receiver<OutboundMsg>,
    ) {
        let host = Arc::clone(self);
        thread::spawn(move || {
            let connect_ip = match target {
                UpstreamTarget::DirectIp(ip) => {
                    if ip == GATEWAY_IP {
                        Ipv4Addr::LOCALHOST
                    } else {
                        ip
                    }
                }
                UpstreamTarget::VerifiedHost(ref hostname) => {
                    // Resolve the policy-approved Host/SNI on the host and reject ALL non-global IPs.
                    match (hostname.as_str(), dst_port).to_socket_addrs() {
                        Ok(iter) => match iter
                            .filter_map(|sa| match sa.ip() {
                                IpAddr::V4(v4) if !is_non_global_ipv4(v4) => Some(v4),
                                _ => None,
                            })
                            .next()
                        {
                            Some(ip) => ip,
                            None => {
                                host.stats.tcp_blocked.fetch_add(1, Ordering::Relaxed);
                                host.reset_and_drop(&handle);
                                return;
                            }
                        },
                        Err(_) => {
                            host.reset_and_drop(&handle);
                            return;
                        }
                    }
                }
            };

            let addr = SocketAddr::new(IpAddr::V4(connect_ip), dst_port);
            let stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
                Ok(s) => s,
                Err(_) => {
                    host.reset_and_drop(&handle);
                    return;
                }
            };
            let _ = stream.set_nodelay(true);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
            let Ok(mut reader) = stream.try_clone() else {
                host.reset_and_drop(&handle);
                return;
            };
            let mut writer = stream;
            host.stats.tcp_allowed.fetch_add(1, Ordering::Relaxed);

            // Spawn dedicated writer thread that strictly flushes `initial_bytes` FIRST,
            // then drains `rx` in FIFO order (never blocking the VM thread).
            let host_w = Arc::clone(&host);
            let handle_w = Arc::clone(&handle);
            thread::spawn(move || {
                if !initial_bytes.is_empty() && writer.write_all(&initial_bytes).is_err() {
                    host_w.reset_and_drop(&handle_w);
                    return;
                }
                if initial_fin {
                    let _ = writer.shutdown(Shutdown::Write);
                    return;
                }
                while let Ok(msg) = rx.recv() {
                    match msg {
                        OutboundMsg::Data(bytes) => {
                            if writer.write_all(&bytes).is_err() {
                                host_w.reset_and_drop(&handle_w);
                                return;
                            }
                        }
                        OutboundMsg::Fin => {
                            let _ = writer.shutdown(Shutdown::Write);
                            break;
                        }
                    }
                }
            });

            // Pump upstream -> guest TCP segments.
            let mut buf = [0u8; TCP_MSS];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let (key, hseq, gnext, should_fin, both_done) = {
                            let mut st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                            if matches!(st.phase, TcpPhase::Closed) || st.host_fin_sent {
                                (st.key, st.host_seq, st.guest_next_seq, false, false)
                            } else {
                                st.host_fin_sent = true;
                                let seq = st.host_seq;
                                st.host_seq = st.host_seq.wrapping_add(1);
                                (st.key, seq, st.guest_next_seq, true, st.guest_fin_received)
                            }
                        };
                        if should_fin {
                            host.send_tcp(key, hseq, gnext, TCP_FIN | TCP_ACK, &[]);
                        }
                        if both_done {
                            host.drop_conn(&handle);
                        }
                        break;
                    }
                    Ok(n) => {
                        let (key, hseq, gnext) = {
                            let mut st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                            if matches!(st.phase, TcpPhase::Closed) {
                                break;
                            }
                            let seq = st.host_seq;
                            st.host_seq = st.host_seq.wrapping_add(n as u32);
                            (st.key, seq, st.guest_next_seq)
                        };
                        host.send_tcp(key, hseq, gnext, TCP_PSH | TCP_ACK, &buf[..n]);
                    }
                    Err(_) => {
                        host.reset_and_drop(&handle);
                        break;
                    }
                }
            }
        });
    }

    fn reset_and_drop(&self, handle: &Arc<TcpConnHandle>) {
        let (key, hseq, gnext, was_open) = {
            let st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.key,
                st.host_seq,
                st.guest_next_seq,
                !matches!(st.phase, TcpPhase::Closed),
            )
        };
        self.drop_conn(handle);
        if was_open {
            self.send_tcp(key, hseq, gnext, TCP_RST | TCP_ACK, &[]);
        }
    }

    fn drop_conn(&self, handle: &Arc<TcpConnHandle>) {
        let key = {
            let mut st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
            st.phase = TcpPhase::Closed;
            st.key
        };
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.conns.remove(&key);
    }

    fn send_tcp_synack(&self, key: TcpKey, seq: u32, ack: u32) {
        let mut tcp = vec![0u8; 24];
        tcp[0..2].copy_from_slice(&key.remote_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&key.guest_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&seq.to_be_bytes());
        tcp[8..12].copy_from_slice(&ack.to_be_bytes());
        tcp[12] = 6 << 4;
        tcp[13] = TCP_SYN | TCP_ACK;
        tcp[14..16].copy_from_slice(&HOST_RECV_WINDOW.to_be_bytes());
        tcp[20] = 2;
        tcp[21] = 4;
        tcp[22..24].copy_from_slice(&(TCP_MSS as u16).to_be_bytes());
        let csum = transport_checksum(key.remote_ip, GUEST_IP, IP_PROTO_TCP, &tcp);
        tcp[16..18].copy_from_slice(&csum.to_be_bytes());
        self.send_ipv4(key.remote_ip, GUEST_IP, IP_PROTO_TCP, &tcp, GUEST_MAC);
    }

    fn send_tcp(&self, key: TcpKey, seq: u32, ack: u32, flags: u8, payload: &[u8]) {
        if 20 + payload.len() > 65_515 {
            return;
        }
        let mut tcp = vec![0u8; 20 + payload.len()];
        tcp[0..2].copy_from_slice(&key.remote_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&key.guest_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&seq.to_be_bytes());
        tcp[8..12].copy_from_slice(&ack.to_be_bytes());
        tcp[12] = 5 << 4;
        tcp[13] = flags;
        tcp[14..16].copy_from_slice(&HOST_RECV_WINDOW.to_be_bytes());
        if !payload.is_empty() {
            tcp[20..].copy_from_slice(payload);
        }
        let csum = transport_checksum(key.remote_ip, GUEST_IP, IP_PROTO_TCP, &tcp);
        tcp[16..18].copy_from_slice(&csum.to_be_bytes());
        self.send_ipv4(key.remote_ip, GUEST_IP, IP_PROTO_TCP, &tcp, GUEST_MAC);
    }

    fn send_udp(
        &self,
        src_ip: Ipv4Addr,
        src_port: u16,
        dst_ip: Ipv4Addr,
        dst_port: u16,
        payload: &[u8],
        dst_mac: [u8; 6],
    ) {
        if 8 + payload.len() > 65_515 {
            return;
        }
        let len = (8 + payload.len()) as u16;
        let mut udp = vec![0u8; 8 + payload.len()];
        udp[0..2].copy_from_slice(&src_port.to_be_bytes());
        udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        udp[4..6].copy_from_slice(&len.to_be_bytes());
        udp[8..].copy_from_slice(payload);
        let csum = transport_checksum(src_ip, dst_ip, IP_PROTO_UDP, &udp);
        udp[6..8].copy_from_slice(&(if csum == 0 { 0xffff } else { csum }).to_be_bytes());
        self.send_ipv4(src_ip, dst_ip, IP_PROTO_UDP, &udp, dst_mac);
    }

    fn send_ipv4(
        &self,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        proto: u8,
        payload: &[u8],
        dst_mac: [u8; 6],
    ) {
        if 20 + payload.len() > 65_535 {
            return;
        }
        let total_len = (20 + payload.len()) as u16;
        let ip_id = self.alloc_ip_id();
        let mut frame = vec![0u8; 14 + 20 + payload.len()];
        frame[0..6].copy_from_slice(&dst_mac);
        frame[6..12].copy_from_slice(&HOST_MAC);
        frame[12..14].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());

        let ip = &mut frame[14..34];
        ip[0] = 0x45;
        ip[1] = 0;
        ip[2..4].copy_from_slice(&total_len.to_be_bytes());
        ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = proto;
        ip[12..16].copy_from_slice(&src_ip.octets());
        ip[16..20].copy_from_slice(&dst_ip.octets());
        let csum = internet_checksum(ip);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());

        frame[34..].copy_from_slice(payload);
        self.enqueue_frame(frame);
    }
}

fn parse_dns_question(req: &[u8]) -> Option<(String, u16, usize)> {
    if req.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([req[4], req[5]]);
    if qdcount < 1 {
        return None;
    }
    let mut labels = Vec::new();
    let mut p = 12usize;
    loop {
        if p >= req.len() {
            return None;
        }
        let len = req[p] as usize;
        p += 1;
        if len == 0 {
            break;
        }
        if (len & 0xc0) != 0 || p + len > req.len() {
            return None;
        }
        let label = std::str::from_utf8(&req[p..p + len]).ok()?;
        labels.push(label.to_string());
        p += len;
    }
    if p + 4 > req.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([req[p], req[p + 1]]);
    let qend = p + 4;
    Some((labels.join("."), qtype, qend))
}

fn build_dns_response(req: &[u8], qend: usize, rcode: u8, addrs: &[Ipv4Addr]) -> Vec<u8> {
    let mut out = Vec::with_capacity(qend + addrs.len() * 16);
    out.extend_from_slice(&req[0..2]);
    let rd = req[2] & 0x01;
    out.push(0x80 | rd); // QR=1, AA=0, RD preserved faithfully
    out.push(0x80 | (rcode & 0x0f));
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(addrs.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&req[12..qend]);
    for ip in addrs {
        out.extend_from_slice(&0xc00cu16.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&60u32.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&ip.octets());
    }
    out
}

fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u32::from(u16::from_be_bytes([c[0], c[1]]));
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += u32::from(last) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn transport_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    let s = src.octets();
    let d = dst.octets();
    sum += u32::from(u16::from_be_bytes([s[0], s[1]]));
    sum += u32::from(u16::from_be_bytes([s[2], s[3]]));
    sum += u32::from(u16::from_be_bytes([d[0], d[1]]));
    sum += u32::from(u16::from_be_bytes([d[2], d[3]]));
    sum += u32::from(proto);
    sum += payload.len() as u32;

    let mut chunks = payload.chunks_exact(2);
    for c in &mut chunks {
        sum += u32::from(u16::from_be_bytes([c[0], c[1]]));
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += u32::from(last) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}
