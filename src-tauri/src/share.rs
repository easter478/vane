//! Read-only stats over HTTP for the home network, so the Proxmox "PC Stats" page and the Lian Li
//! Universal Screen (plugged into the Proxmox mini PC) can show this PC's FPS, frame times and
//! temperatures. Nothing can be changed through it.
//!
//! - `GET /stats?since=<ms>`: every friendly reading, the game in front, and the frame times sampled
//!   ten times a second since `since` (Unix ms, at most 2 minutes back).
//! - `GET /ping`: just this PC's clock, for measuring the network round trip.
//!
//! Only addresses in `share_allow` (default 192.168.88.0/24) and this PC itself get an answer.

use crate::engine::Engine;
use crate::sensors::{self, SMART};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 2 minutes of frame-time samples at 10 per second
const KEEP: usize = 1200;

type Frames = Arc<Mutex<VecDeque<(u64, f32)>>>;

pub fn start(e: Arc<Engine>) {
    let frames: Frames = Arc::new(Mutex::new(VecDeque::with_capacity(KEEP)));
    {
        let (e, frames) = (e.clone(), frames.clone());
        std::thread::Builder::new().name("share-frames".into()).spawn(move || sampler(e, frames)).ok();
    }
    std::thread::Builder::new().name("share".into()).spawn(move || server(e, frames)).ok();
}

/// Reads RivaTuner's last frame time every 100 ms while a game is running.
fn sampler(e: Arc<Engine>, frames: Frames) {
    loop {
        if e.cfg.read().share_stats {
            if let Some((Some(_), fps, ft)) = sensors::rtss_now() {
                if fps > 0.0 && ft > 0.0 {
                    let mut f = frames.lock();
                    if f.len() >= KEEP {
                        f.pop_front();
                    }
                    f.push_back((sensors::now_ms(), ft as f32));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn server(e: Arc<Engine>, frames: Frames) {
    let mut listener: Option<(TcpListener, u16)> = None;
    let mut last: Option<(IpAddr, Instant)> = None;
    let mut err: Option<(String, Instant)> = None;
    let mut said = Instant::now() - Duration::from_secs(5);
    loop {
        let (on, port, allow) = {
            let c = e.cfg.read();
            (c.share_stats, c.share_port, c.share_allow.clone())
        };
        if !on {
            listener = None;
        } else if listener.as_ref().map_or(true, |(_, p)| *p != port) && err.as_ref().map_or(true, |(_, t)| t.elapsed() > Duration::from_secs(10)) {
            listener = None;
            match TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))).and_then(|l| l.set_nonblocking(true).map(|_| l)) {
                Ok(l) => {
                    listener = Some((l, port));
                    err = None;
                }
                Err(x) => err = Some((format!("Couldn't open port {port}: {x}"), Instant::now())),
            }
        }
        if said.elapsed() >= Duration::from_secs(1) {
            said = Instant::now();
            let text = if !on {
                "Off".to_string()
            } else if let Some((m, _)) = &err {
                m.clone()
            } else {
                let who = match &last {
                    Some((ip, t)) if t.elapsed() < Duration::from_secs(30) => format!(" · read by {ip} {} s ago", t.elapsed().as_secs()),
                    Some((ip, t)) => format!(" · last read by {ip} {} min ago", t.elapsed().as_secs() / 60),
                    None => " · nobody has read it yet".to_string(),
                };
                format!("Sharing on port {port}{who}")
            };
            e.status.write().share = text;
        }
        let Some((l, _)) = &listener else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        match l.accept() {
            Ok((s, peer)) => {
                let ip = peer.ip();
                if allowed(&ip, &allow) {
                    if handle(s, &e, &frames) {
                        if !ip.is_loopback() {
                            last = Some((ip, Instant::now()));
                        }
                    }
                } else {
                    let _ = reply(s, "403 Forbidden", "{\"error\":\"not allowed\"}");
                }
            }
            Err(x) if x.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(3)),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// `allow` is a comma-separated list of IPv4 addresses and ranges (a.b.c.d/nn). This PC always may.
fn allowed(ip: &IpAddr, allow: &str) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let IpAddr::V4(v4) = ip else {
        return match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(false, |m| allowed(&IpAddr::V4(m), allow)),
            _ => false,
        };
    };
    let a = u32::from(*v4);
    allow.split(',').map(str::trim).filter(|s| !s.is_empty()).any(|rule| {
        let (net, bits) = rule.split_once('/').unwrap_or((rule, "32"));
        let (Ok(net), Ok(bits)) = (net.trim().parse::<Ipv4Addr>(), bits.trim().parse::<u32>()) else { return false };
        let bits = bits.min(32);
        let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
        a & mask == u32::from(net) & mask
    })
}

/// Answers one request; true when it was a stats/ping request that got an answer.
fn handle(mut s: TcpStream, e: &Engine, frames: &Frames) -> bool {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_nodelay(true);
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
    if method != "GET" {
        let _ = reply(s, "405 Method Not Allowed", "{\"error\":\"read only\"}");
        return false;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match path {
        "/ping" => reply(s, "200 OK", &json!({ "t": sensors::now_ms() }).to_string()).is_ok(),
        "/stats" => {
            let since = query.split('&').find_map(|kv| kv.strip_prefix("since=")).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            reply(s, "200 OK", &stats(e, frames, since).to_string()).is_ok()
        }
        "/healthz" => {
            let _ = reply(s, "200 OK", "{\"ok\":true}");
            false
        }
        _ => {
            let _ = reply(s, "404 Not Found", "{\"error\":\"not found\"}");
            false
        }
    }
}

fn stats(e: &Engine, frames: &Frames, since: u64) -> Value {
    let st = e.sensors.read();
    let mut readings = Map::new();
    for (id, ..) in SMART {
        if let Some(r) = st.get(id) {
            if r.value.is_finite() {
                readings.insert(id.to_string(), json!({ "v": (r.value * 100.0).round() / 100.0, "u": r.unit, "l": r.label }));
            }
        }
    }
    let src = &st.sources;
    // FPS and frame time are read fresh from RivaTuner right now, not from the once-a-second sensor poll
    let mut game = src.game.clone();
    let live = match sensors::rtss_now() {
        Some((g, fps, ft)) => {
            if g.is_some() {
                game = g;
            }
            readings.insert("fps".into(), json!({ "v": fps, "u": "FPS", "l": "FPS" }));
            readings.insert("frametime".into(), json!({ "v": ft, "u": "ms", "l": "Frame time" }));
            true
        }
        None => false,
    };
    let oldest = sensors::now_ms().saturating_sub(120_000);
    let f: Vec<Value> = frames.lock().iter().filter(|(t, _)| *t > since.max(oldest)).map(|(t, ft)| json!([t, (*ft * 100.0).round() / 100.0])).collect();
    let mut out = Map::new();
    out.insert("app".into(), json!("vane"));
    out.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    out.insert("host".into(), json!(std::env::var("COMPUTERNAME").unwrap_or_default()));
    out.insert("t".into(), json!(sensors::now_ms()));
    out.insert("at".into(), json!(st.at_ms));
    out.insert("game".into(), json!(game));
    out.insert("live_fps".into(), json!(live));
    out.insert("gpu".into(), json!(src.nvidia));
    out.insert("sources".into(), json!({ "rtss": src.rtss, "afterburner": src.afterburner_cpu, "hwinfo": src.hwinfo_shared_memory || src.hwinfo_gadget > 0, "nvidia": src.nvidia.is_some() }));
    out.insert("readings".into(), Value::Object(readings));
    out.insert("frames".into(), Value::Array(f));
    Value::Object(out)
}

fn reply(mut s: TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body.as_bytes())?;
    s.flush()
}

#[cfg(test)]
mod tests {
    use super::allowed;
    #[test]
    fn ranges() {
        let ip = |s: &str| s.parse().unwrap();
        assert!(allowed(&ip("192.168.88.85"), "192.168.88.0/24"));
        assert!(!allowed(&ip("192.168.1.5"), "192.168.88.0/24"));
        assert!(allowed(&ip("10.0.0.7"), "192.168.88.0/24, 10.0.0.7"));
        assert!(allowed(&ip("127.0.0.1"), ""));
        assert!(!allowed(&ip("8.8.8.8"), "garbage"));
    }
}
