//! Last-resort token source: rebuild token counts from local plaintext HTTP
//! traffic by sniffing packets with `AF_PACKET` (Linux).
//!
//! Only plaintext HTTP can be parsed. HTTPS payloads are encrypted and are
//! refused up front, never silently ignored: a backend URL that uses
//! `https://` is rejected before the sniffing thread starts.
//!
//! Requires root or `CAP_NET_RAW`; callers must check [`capture_available`]
//! and surface the error to the user.

use std::net::IpAddr;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Cumulative counters reconstructed from captured packets.
#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureCounts {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
}

/// True when a raw packet socket can be opened (root or CAP_NET_RAW).
pub fn capture_available() -> bool {
    open_packet_socket("lo").is_some()
}

/// Start sniffing traffic to one backend port. Only connections whose TCP
/// destination port is `port` (responses) or source port `port` (requests)
/// are counted; every other flow is ignored.
pub struct Sniffer {
    rx: mpsc::Receiver<CaptureCounts>,
    stop_tx: mpsc::Sender<()>,
}

impl Sniffer {
    /// `host` is the backend host (used to pick the interface); the URL must
    /// be `http://`, not `https://`.
    pub fn spawn(host: &str, port: u16) -> Result<Self, String> {
        let ifname = interface_for(host);
        let sock = match open_packet_socket(&ifname) {
            Some(sock) => sock,
            None => {
                let err = std::io::Error::last_os_error();
                return Err(format!(
                    "packet capture failed: {err} (needs root or CAP_NET_RAW)"
                ));
            }
        };
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (tx, rx) = mpsc::channel::<CaptureCounts>();

        std::thread::spawn(move || {
            let mut buf = [0u8; 65_535];
            let mut counts = CaptureCounts::default();
            let mut last_send = Instant::now();
            loop {
                match recv_packet(sock, &mut buf) {
                    Some(n) => parse_packet(&buf[..n], port, &mut counts),
                    None => break,
                }
                let now = Instant::now();
                if now - last_send >= Duration::from_millis(500) {
                    last_send = now;
                    if tx.send(counts).is_err() {
                        break;
                    }
                }
                if stop_rx.try_recv().is_ok() {
                    let _ = tx.send(counts);
                    break;
                }
            }
        });

        Ok(Self { rx, stop_tx })
    }

    /// One poll: latest cumulative counters, if any.
    pub fn poll(&self) -> Option<CaptureCounts> {
        self.rx.try_recv().ok()
    }

    pub fn stop(&mut self) {
        let _ = self.stop_tx.send(());
    }
}

impl Drop for Sniffer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Interface the backend traffic flows through: `lo` for loopback hosts,
/// otherwise the default route's interface (`lo` as a fallback).
fn interface_for(host: &str) -> String {
    let is_loopback = match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => host == "localhost",
    };
    if is_loopback {
        return "lo".to_string();
    }
    if let Some(out) = Command::new("ip").args(["route", "get", host]).output().ok() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let tokens: Vec<&str> = text.split_whitespace().collect();
            if let Some(pos) = tokens.iter().position(|token| *token == "dev") {
                if let Some(dev) = tokens.get(pos + 1) {
                    return (*dev).to_string();
                }
            }
        }
    }
    "lo".to_string()
}

/// Resolve an interface name to its index with `SIOCGIFINDEX`.
fn if_index(name: &str) -> u32 {
    let Ok(c_name) = std::ffi::CString::new(name) else {
        return 0;
    };
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return 0;
    }
    let mut index: i32 = 0;
    unsafe {
        let mut ifr: libc::ifreq = std::mem::zeroed();
        let bytes = c_name.as_bytes();
        let len = bytes.len().min(ifr.ifr_name.len() - 1);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ifr.ifr_name.as_mut_ptr() as *mut u8, len);
        if libc::ioctl(fd, libc::SIOCGIFINDEX, &ifr) == 0 {
            index = ifr.ifr_ifru.ifru_ifindex;
        }
        libc::close(fd);
    }
    index.max(0) as u32
}

/// Open a packet socket bound to the interface carrying the backend traffic.
/// `None` when the kernel refuses the socket (no root / CAP_NET_RAW).
fn open_packet_socket(ifname: &str) -> Option<i32> {
    let sock = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            (0x0003u16).to_be() as i32, // htons(ETH_P_ALL)
        )
    };
    if sock < 0 {
        return None;
    }
    let mut ifindex = if_index(ifname);
    if ifindex == 0 {
        ifindex = if_index("lo");
    }
    if ifindex == 0 {
        ifindex = 1;
    }
    let mut sa: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    sa.sll_family = libc::AF_PACKET as u16;
    sa.sll_ifindex = ifindex as i32;
    let ok = unsafe {
        libc::bind(
            sock,
            &sa as *const libc::sockaddr_ll as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_ll>() as u32,
        )
    };
    if ok < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(sock);
        }
        if err.raw_os_error() == Some(libc::EPERM) {
            let _ = std::io::Error::from_raw_os_error(libc::EPERM);
        }
        return None;
    }
    Some(sock)
}

/// Safe wrapper around a single `recvfrom`.
fn recv_packet(sock: i32, buf: &mut [u8]) -> Option<usize> {
    let n = unsafe {
        libc::recvfrom(
            sock,
            buf.as_mut_ptr() as *mut _,
            buf.len(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if n > 0 {
        Some(n as usize)
    } else {
        None
    }
}

/// Inspect one frame; update `counts` for matching flows only.
fn parse_packet(data: &[u8], port: u16, counts: &mut CaptureCounts) {
    if data.len() < 14 {
        return;
    }
    let Some((src_port, dst_port, payload)) = (match data[12] {
        0x08 => parse_ipv4(&data[14..]),
        0x86 => parse_ipv6(&data[14..]),
        _ => None,
    }) else {
        return;
    };
    if dst_port == port {
        count_sse_output(payload, counts);
    } else if src_port == port {
        count_request(payload, counts);
    }
}

/// Split an IPv4 datagram into TCP ports and the TCP payload.
fn parse_ipv4(data: &[u8]) -> Option<(u16, u16, &[u8])> {
    if data.len() < 20 || (data[0] >> 4) != 4 {
        return None;
    }
    let ihl = (data[0] as usize & 0x0f) * 4;
    if ihl < 20 || data.len() <= ihl + 4 || data[9] != 6 {
        return None;
    }
    tcp_ports_payload(&data[ihl..])
}

/// Split an IPv6 datagram into TCP ports and the TCP payload.
fn parse_ipv6(data: &[u8]) -> Option<(u16, u16, &[u8])> {
    if data.len() < 40 || data[6] != 6 {
        return None;
    }
    tcp_ports_payload(&data[40..])
}

fn tcp_ports_payload(tcp: &[u8]) -> Option<(u16, u16, &[u8])> {
    if tcp.len() < 20 {
        return None;
    }
    let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
    let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
    let mut dataoff = (tcp[12] >> 4) as usize * 4;
    if dataoff < 20 {
        dataoff = 20;
    }
    if tcp.len() < dataoff {
        return None;
    }
    Some((src_port, dst_port, &tcp[dataoff..]))
}

/// Output: SSE `data:` lines. A `usage` object is exact when the client sent
/// `stream_options.include_usage`; otherwise the visible content text is
/// estimated.
fn count_sse_output(payload: &[u8], counts: &mut CaptureCounts) {
    let Ok(text) = std::str::from_utf8(payload) else {
        return;
    };
    for line in text.lines() {
        let Some(body) = line.strip_prefix("data:").map(|rest| rest.trim()) else {
            continue;
        };
        if body == "[DONE]" || body.is_empty() {
            continue;
        }
        if body.contains("\"completion_tokens\"") {
            let value = parse_completion_tokens(body);
            if let Some(value) = value {
                counts.output_tokens = counts.output_tokens.saturating_add(value);
                continue;
            }
        }
        if body.contains("\"content\"") {
            counts.output_tokens =
                counts.output_tokens.saturating_add(crate::proxy::estimate_tokens(body));
        }
    }
}

fn parse_completion_tokens(body: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let usage = value.get("usage")?;
    usage.get("completion_tokens")?.as_u64()
}

/// Input: the first request segment of one POST carries the headers and (for
/// a local client) the whole body; estimate the body text once per request.
fn count_request(payload: &[u8], counts: &mut CaptureCounts) {
    let Ok(text) = std::str::from_utf8(payload) else {
        return;
    };
    if !text.starts_with("POST ") || !text.contains("\r\n\r\n") {
        return;
    }
    let first_line = text.lines().next().unwrap_or("");
    if !first_line.contains("/completions") {
        return;
    }
    let Some(pos) = text.find("\r\n\r\n") else {
        return;
    };
    counts.requests = counts.requests.saturating_add(1);
    counts.input_tokens =
        counts.input_tokens.saturating_add(crate::proxy::estimate_tokens(&text[pos + 4..]));
}
