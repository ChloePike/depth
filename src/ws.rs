//! WebSocket session loop (reconnect, app-level ping, idle timeout) and REST polling.
use anyhow::{bail, Result};
use futures_util::{FutureExt, SinkExt, StreamExt};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::{interval, sleep, timeout};
use yawc::{frame::{Frame as WsFrame, OpCode}, Options, WebSocket};
use crate::budget;
pub use crate::budget::{with_prio, Prio};

pub enum Frame<'a> { Text(&'a str), Binary(&'a [u8]) }

pub struct Spec {
    pub name: String,
    pub url: String,
    /// messages sent in order right after connecting
    pub subs: Vec<String>,
    /// app-level heartbeat: (interval, message)
    pub ping: Option<(Duration, String)>,
    /// reconnect if nothing arrives for this long
    pub idle: Duration,
    /// send `subs[0]` (a login), wait for the server's first reply, then send the rest:
    /// venues reject subscriptions that arrive before the login is acknowledged
    pub login_first: bool,
    /// with `login_first`: build extra messages from the first reply (e.g. sign a challenge);
    /// they are sent before the remaining `subs`
    pub on_login: Option<Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>>,
    /// subscriptions that change while connected: `.0` gives the ones in force at (re)connect,
    /// sent after `subs`; messages on `.1` (unsubscribe / subscribe) go out mid-session. The channel is drained on
    /// reconnect, so `.0` is the source of truth: an addition goes into its list AND is sent on `.1`
    pub dynamic: Option<(Arc<dyn Fn() -> Vec<String> + Send + Sync>, Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>>)>,
    /// wait for a per-host connect permit before every connect (spawn_all connectors only)
    pub paced: bool,
    /// `true` once `subs` and `dynamic` were sent, `false` when the session ends
    pub state: Option<tokio::sync::mpsc::UnboundedSender<bool>>,
    /// minimum spacing of outbound login / subscribe messages (pings are never held back)
    pub send_gap: Duration,
    /// governor priority of this socket's open and subscribe sends (A18): P0 market streams, P2 order-level extras
    pub prio: Prio,
    /// an account / trading stream: while the A20 tunnel is on it goes through it (and only through it)
    pub account: bool,
}

impl Spec {
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Spec { name: name.into(), url: url.into(), subs: vec![], ping: None, idle: Duration::from_secs(60), login_first: false, on_login: None, dynamic: None,
            paced: false, state: None, send_gap: Duration::ZERO, prio: Prio::P0, account: false }
    }
    pub fn sub(mut self, s: impl Into<String>) -> Self { self.subs.push(s.into()); self }
    pub fn ping(mut self, every: Duration, msg: impl Into<String>) -> Self { self.ping = Some((every, msg.into())); self }
    pub fn login_first(mut self) -> Self { self.login_first = true; self }
    /// An account stream (A20): through the trading tunnel while it is on.
    pub fn account(mut self) -> Self { self.account = true; self }
    /// login_first + messages derived from the first reply (challenge / response handshakes)
    pub fn on_login(mut self, f: impl Fn(&str) -> Vec<String> + Send + Sync + 'static) -> Self { self.login_first = true; self.on_login = Some(Arc::new(f)); self }
    /// subscriptions swapped on the live connection (see `dynamic`)
    pub fn dynamic(mut self, current: impl Fn() -> Vec<String> + Send + Sync + 'static, rx: tokio::sync::mpsc::UnboundedReceiver<String>) -> Self {
        self.dynamic = Some((Arc::new(current), Arc::new(tokio::sync::Mutex::new(rx)))); self
    }
    /// Opt in to the per-host connect permit (token bucket); only spawn_all connectors call this.
    pub fn paced(mut self) -> Self { self.paced = true; self }
    /// Connection state for `ConnEvent` (see `state`).
    pub fn state(mut self, tx: tokio::sync::mpsc::UnboundedSender<bool>) -> Self { self.state = Some(tx); self }
    pub fn send_gap(mut self, gap: Duration) -> Self { self.send_gap = gap; self }
    /// Governor priority (default P0); order-level and microstructure sockets say `Prio::P2`.
    pub fn prio(mut self, p: Prio) -> Self { self.prio = p; self }
}

/// Runs forever, reconnecting with jittered exponential backoff. The same handler is reused across
/// reconnects; connectors with state must reset it when a new snapshot arrives.
/// Replay never reports `state` (the bench has no ConnEvent consumer).
pub async fn run(spec: Spec, mut handler: impl FnMut(Frame) + Send) {
    if replaying() { loop { replay(&spec, &mut |f| { handler(f); true }).await } }
    let mut backoff = 1u64;
    loop {
        // before `started`: a long permit wait must not count as a long session
        let conn = budget::open(&host_of(&spec.url), spec.prio, spec.paced).await;
        let started = Instant::now();
        match session(&spec, &mut |f| { handler(f); true }).await {
            Ok(()) => eprintln!("[{}] connection closed, reconnecting", spec.name),
            Err(e) => {
                if let Some(yawc::WebSocketError::InvalidStatusCode(c)) = e.downcast_ref() { note_geo(&spec.url, *c) }
                eprintln!("[{}] {e:#}, reconnecting", spec.name);
                // ponytail: the handshake status is only in the error text; a typed yawc error would be exact
                let e = format!("{e:#}");
                if e.contains(" 429") || e.contains("Too Many Requests") || e.contains(" 418") { budget::limited(&host_of(&spec.url), e.contains(" 418"), None); }
            }
        }
        if let Some(s) = &spec.state { let _ = s.send(false); }
        drop(conn);
        if started.elapsed() > Duration::from_secs(60) { backoff = 1; }
        sleep(jitter(Duration::from_secs(backoff))).await;
        backoff = (backoff * 2).min(30);
    }
}

/// `d` +-50%: sockets that died together must not reconnect together.
fn jitter(d: Duration) -> Duration {
    use std::hash::BuildHasher;
    let r = std::collections::hash_map::RandomState::new().hash_one(0u8) % 1001;
    d.mul_f64(0.5 + r as f64 / 1000.0)
}

/// Spaces outbound messages `gap` apart (a zero gap never waits) and draws each from the host's per-IP message
/// budget (A18; hosts without one return at once).
struct Pacer { next: tokio::time::Instant, gap: Duration, host: String, prio: Prio }
impl Pacer {
    async fn pace(&mut self) {
        budget::send(&self.host, self.prio).await;
        if self.gap.is_zero() { return }
        tokio::time::sleep_until(self.next).await;
        self.next = tokio::time::Instant::now() + self.gap;
    }
}

/// Offers permessage-deflate unless `set_deflate(false)`; servers that do not support it simply decline
/// (measured on Binance depth: ~3x fewer bytes on the wire).
/// Message limit is 64 MiB: full-book snapshots (e.g. Coinbase BTC-USD level2) exceed yawc's 1 MiB default.
/// One connection: returns when the server closes or the handler returns false; the caller
/// decides whether and how to reconnect (private streams re-snapshot first).
pub async fn once(spec: &Spec, mut handler: impl FnMut(Frame) -> bool + Send) -> Result<()> {
    if replaying() { replay(spec, &mut handler).await; return Ok(()) }
    let _conn = budget::open(&host_of(&spec.url), spec.prio, spec.paced).await;
    session(spec, &mut handler).await
}

/// T1_CAPTURE=<file>: every frame a session receives is appended as
/// `recv i64 LE | name_len u16 | name | opcode u8 | payload_len u32 | payload` (name = `Spec.name`, opcode as on the
/// wire); REST bodies go in too with opcode 0 and name "GET <url>", so a replay can take its snapshots from the file.
/// It holds whatever the process receives, private streams included: a dev tool, never ship a capture.
/// Frames and bytes received per socket name since the last `take_traffic` (the core server logs the top ones a minute)
static TRAFFIC: std::sync::Mutex<Option<std::collections::HashMap<String, (u64, u64)>>> = std::sync::Mutex::new(None);

/// The per-socket counts since the previous call, busiest first; socket numbers are folded ("binance perp public 3" -> "binance perp public")
pub fn take_traffic() -> Vec<(String, u64, u64)> {
    let mut by: std::collections::HashMap<String, (u64, u64)> = Default::default();
    for (k, (n, b)) in TRAFFIC.lock().unwrap().take().unwrap_or_default() {
        let e = by.entry(k.trim_end_matches(|c: char| c.is_ascii_digit() || c == ' ').to_string()).or_default();
        (e.0, e.1) = (e.0 + n, e.1 + b);
    }
    let mut v: Vec<_> = by.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.2));
    v
}

fn capture(name: &str, op: u8, payload: &[u8]) {
    use std::io::Write;
    {
        let mut t = TRAFFIC.lock().unwrap();
        let t = t.get_or_insert_with(Default::default);
        // the name is borrowed on a hit: one hash per frame, no allocation
        match t.get_mut(name) { Some(e) => { e.0 += 1; e.1 += payload.len() as u64 } None => { t.insert(name.to_string(), (1, payload.len() as u64)); } }
    }
    static FILE: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let Some(f) = FILE.get_or_init(|| {
        let p = std::env::var("T1_CAPTURE").ok()?;
        std::fs::OpenOptions::new().create(true).append(true).open(&p).map_err(|e| eprintln!("[capture] {p}: {e}")).ok().map(std::sync::Mutex::new)
    }) else { return };
    // one write per record: a killed capture ends in at most one partial record, which the replay ignores
    let _ = f.lock().unwrap().write_all(&record(crate::now_ms(), name, op, payload));
}

fn record(recv: i64, name: &str, op: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(15 + name.len() + payload.len());
    b.extend(recv.to_le_bytes());
    b.extend((name.len() as u16).to_le_bytes());
    b.extend(name.as_bytes());
    b.push(op);
    b.extend((payload.len() as u32).to_le_bytes());
    b.extend(payload);
    b
}

thread_local! { static RECV: std::cell::Cell<i64> = const { std::cell::Cell::new(0) }; }

/// `Msg.recv` for `Emit`: the capture time of the frame being replayed (T1_REPLAY), else now.
/// ponytail: a thread-local, so a connector that hands frames to another task (Binance diff books) gets the
/// latest replayed recv only on a one-thread runtime (the bench's); a per-message recv would need `Emit::send_at`.
pub fn recv_ms() -> i64 { match RECV.get() { 0 => crate::now_ms(), r => r } }

/// Replay only: a connector that forwards frames to another task restores the frame's capture time before emitting;
/// a no-op outside replay (RECV stays 0 there).
pub fn restamp(recv: i64) { if RECV.get() != 0 { RECV.set(recv) } }

fn replaying() -> bool { std::env::var_os("T1_REPLAY").is_some() }

/// A capture file indexed by name; each name's queue is consumed in file order across sessions.
struct Replay { path: String, data: Arc<Vec<u8>>, by_name: std::collections::HashMap<String, std::collections::VecDeque<(i64, u8, std::ops::Range<usize>)>> }
static REPLAY: std::sync::Mutex<Option<Replay>> = std::sync::Mutex::new(None);

/// The next record captured under `name` in the T1_REPLAY file (loaded on first use, again when the variable changes).
fn replay_next(name: &str) -> Option<(i64, u8, Arc<Vec<u8>>, std::ops::Range<usize>)> {
    let path = std::env::var("T1_REPLAY").ok()?;
    let mut g = REPLAY.lock().unwrap();
    if g.as_ref().is_none_or(|r| r.path != path) { *g = Some(load_replay(path)) }
    let r = g.as_mut()?;
    let (recv, op, at) = r.by_name.get_mut(name)?.pop_front()?;
    Some((recv, op, r.data.clone(), at))
}

fn load_replay(path: String) -> Replay {
    let data = std::fs::read(&path).unwrap_or_else(|e| { eprintln!("[replay] {path}: {e}"); vec![] });
    let mut by_name: std::collections::HashMap<String, std::collections::VecDeque<_>> = Default::default();
    let mut i = 0;
    // a truncated last record (capture killed mid-write) ends the file
    while let Some(h) = data.get(i..i + 10) {
        let recv = i64::from_le_bytes(h[..8].try_into().unwrap());
        let n = u16::from_le_bytes(h[8..10].try_into().unwrap()) as usize;
        let Some(t) = data.get(i + 10 + n..i + 15 + n) else { break };
        let (op, at) = (t[0], i + 15 + n);
        let end = at + u32::from_le_bytes(t[1..5].try_into().unwrap()) as usize;
        if end > data.len() { break }
        let name = std::str::from_utf8(&data[i + 10..i + 10 + n]).unwrap_or("");
        match by_name.get_mut(name) {
            Some(q) => q.push_back((recv, op, at..end)),
            None => { by_name.insert(name.into(), [(recv, op, at..end)].into()); }
        }
        i = end;
    }
    Replay { path, data: Arc::new(data), by_name }
}

/// T1_REPLAY: feeds the frames captured under `spec.name` instead of connecting, from where the previous session of
/// that name stopped, as fast as the handler takes them. Returns at a captured Close or when the handler stops;
/// once the name is used up it never returns (a returning session would make the caller reconnect).
async fn replay(spec: &Spec, handler: &mut (impl FnMut(Frame) -> bool + Send)) {
    loop {
        let Some((recv, op, data, at)) = replay_next(&spec.name) else { return std::future::pending().await };
        RECV.set(recv);
        let keep = match op {
            1 => handler(Frame::Text(std::str::from_utf8(&data[at]).unwrap_or(""))),
            2 => handler(Frame::Binary(&data[at])),
            8 => return,
            _ => true,
        };
        if !keep { return }
        tokio::task::yield_now().await;
    }
}

static DEFLATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Whether new sessions offer permessage-deflate. The app keeps it (home bandwidth); the core server turns it off
/// where inbound bytes are free and inflating every message is CPU it needs elsewhere.
pub fn set_deflate(on: bool) { DEFLATE.store(on, std::sync::atomic::Ordering::Relaxed) }

async fn session(spec: &Spec, handler: &mut (impl FnMut(Frame) -> bool + Send)) -> Result<()> {
    let opts = Options::default().with_limits(64 << 20, 64 << 20);
    let opts = if DEFLATE.load(std::sync::atomic::Ordering::Relaxed) { opts.with_low_latency_compression() } else { opts };
    let mut b = WebSocket::connect(spec.url.parse()?).with_options(opts);
    // A20 / A28: an account stream (tunnel on) or any venue stream (Relay mode) takes the tunnel, never the venue directly
    let proxy = tunnel_for(&spec.url, spec.account).or_else(ws_proxy);
    if let Some(p) = proxy { b = b.with_proxy(yawc::Proxy::socks5(p.parse()?)?); }
    let mut ws = timeout(Duration::from_secs(15), b).await??;
    // ponytail: the gap sleeps inline, so inbound frames wait in the socket buffer up to send_gap per message;
    // a venue that needs seconds between subscribes should batch instead
    let mut pacer = Pacer { next: tokio::time::Instant::now(), gap: spec.send_gap, host: host_of(&spec.url), prio: spec.prio };
    let mut rest = &spec.subs[..];
    if spec.login_first && !rest.is_empty() {
        pacer.pace().await;
        ws.send(WsFrame::text(rest[0].clone())).await?;
        rest = &rest[1..];
        // the login reply goes to the handler too (it reports auth failures)
        loop {
            let f = timeout(Duration::from_secs(10), ws.next()).await.map_err(|_| anyhow::anyhow!("no login reply"))?.ok_or_else(|| anyhow::anyhow!("closed during login"))?;
            capture(&spec.name, f.opcode().into(), f.payload());
            match f.opcode() {
                OpCode::Text => {
                    // with on_login, replies that produce nothing (greetings like Kraken's
                    // {"event":"info"}) are passed on and the wait continues
                    let out = spec.on_login.as_ref().map(|cb| cb(f.as_str()));
                    if !handler(Frame::Text(f.as_str())) { return Ok(()); }
                    match out {
                        Some(msgs) if msgs.is_empty() => continue,
                        Some(msgs) => { for m in msgs { pacer.pace().await; ws.send(WsFrame::text(m)).await?; } break; }
                        None => break,
                    }
                }
                OpCode::Binary => { if !handler(Frame::Binary(f.payload())) { return Ok(()); } break; }
                OpCode::Close => return Ok(()),
                _ => {}
            }
        }
    }
    for s in rest { pacer.pace().await; ws.send(WsFrame::text(s.clone())).await?; }
    let mut out = match &spec.dynamic {
        Some((current, rx)) => {
            let mut rx = rx.clone().lock_owned().await;
            // swaps queued while disconnected are already reflected in `current`
            while rx.try_recv().is_ok() {}
            for s in current() { pacer.pace().await; ws.send(WsFrame::text(s)).await?; }
            Some(rx)
        }
        None => None,
    };
    if let Some(s) = &spec.state { let _ = s.send(true); }
    let (every, ping) = spec.ping.clone().unwrap_or((Duration::from_secs(3600), String::new()));
    let mut tick = interval(every);
    tick.tick().await;
    let gap = read_gap();
    loop {
        let f = tokio::select! {
            m = async { if !gap.is_zero() { tokio::time::sleep(gap).await } timeout(spec.idle, ws.next()).await } => {
                let Ok(m) = m else { bail!("no data for {}s", spec.idle.as_secs()) };
                let Some(f) = m else { return Ok(()) };
                f
            }
            _ = tick.tick(), if !ping.is_empty() => { ws.send(WsFrame::text(ping.clone())).await?; continue }
            Some(m) = async { match out.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => { pacer.pace().await; ws.send(WsFrame::text(m)).await?; continue }
        };
        let mut next = Some(f);
        while let Some(f) = next {
            capture(&spec.name, f.opcode().into(), f.payload());
            let keep = match f.opcode() {
                OpCode::Text => handler(Frame::Text(f.as_str())),
                OpCode::Binary => handler(Frame::Binary(f.payload())),
                OpCode::Close => { eprintln!("[{}] closed by server", spec.name); return Ok(()) }
                _ => true, // pings are answered by yawc
            };
            if !keep { return Ok(()) }
            // A36: with a read gap, whatever is readable now is taken at once; once drained, the next read waits `gap`
            next = if gap.is_zero() { None } else {
                match ws.next().now_or_never() { Some(Some(f)) => Some(f), Some(None) => return Ok(()), None => None }
            };
        }
    }
}

/// A36: the pause after a market socket is drained before it is read again (0 = read as soon as data arrives, the
/// app's default). Linux acks at each read that drains a queue holding a pushed segment, so a socket read per small
/// WebSocket message sent one ACK per message: about 6% of the core server's CPU, most of it the virtual NIC's
/// notify per packet (2026-11-04). The core server sets a few ms (DCS_READ_GAP_MS): one drain and one ACK per
/// gap per busy socket, at most that much later.
static READ_GAP_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn set_read_gap(d: Duration) { READ_GAP_US.store(d.as_micros() as u64, std::sync::atomic::Ordering::Relaxed) }
fn read_gap() -> Duration { Duration::from_micros(READ_GAP_US.load(std::sync::atomic::Ordering::Relaxed)) }

/// Outbound proxy for every REST call and WebSocket. WebSockets tunnel through SOCKS5 only (yawc),
/// so a custom proxy must be `socks5://` / `socks5h://` (Clash / v2ray mixed ports speak it).
#[derive(Clone, Copy, Default, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode { #[default] None, System, Custom }

struct Net { mode: ProxyMode, url: String, ws: Option<String>, http: Option<reqwest::Client> }
static NET: std::sync::Mutex<Net> = std::sync::Mutex::new(Net { mode: ProxyMode::None, url: String::new(), ws: None, http: None });

/// Checks a custom proxy URL; `Err` is shown to the user.
pub fn check_proxy(url: &str) -> Result<(), String> {
    let s = url.split("://").next().unwrap_or("");
    if !url.contains("://") || !matches!(s, "socks5" | "socks5h") { return Err("socks5://host:port".into()); }
    reqwest::Proxy::all(url).map(|_| ()).map_err(|e| e.to_string())
}

/// Takes effect for new requests and new WebSocket sessions; callers restart streams.
/// An invalid custom URL falls back to no proxy.
pub fn set_proxy(mode: ProxyMode, url: &str) -> bool {
    let mut n = NET.lock().unwrap();
    if n.mode == mode && n.url == url { return false; }
    let mode = if mode == ProxyMode::Custom && check_proxy(url).is_err() { ProxyMode::None } else { mode };
    n.ws = match mode { ProxyMode::None => None, ProxyMode::System => system_socks(), ProxyMode::Custom => Some(url.to_string()) }.map(|u| remote_dns(&u));
    (n.mode, n.url, n.http) = (mode, url.to_string(), None);
    true
}

/// Hostnames are always resolved by the proxy: a local resolver behind a fake-ip TUN (Clash, sing-box)
/// returns 198.18.x.x addresses that only mean something on this machine, and local lookups leak.
fn remote_dns(url: &str) -> String {
    url.strip_prefix("socks5://").map_or_else(|| url.to_string(), |r| format!("socks5h://{r}"))
}

fn ws_proxy() -> Option<String> { NET.lock().unwrap().ws.clone() }

/// CLI tools: ALL_PROXY when set (an explicit choice beats the OS settings), else the system proxy.
pub fn cli_proxy() {
    match ["ALL_PROXY", "all_proxy"].iter().find_map(|k| std::env::var(k).ok()) {
        Some(u) => {
            // set_proxy falls back to no proxy on a URL check_proxy rejects: say so instead of going direct silently
            if check_proxy(&u).is_err() { eprintln!("[net] ALL_PROXY={u} ignored, connecting direct: use socks5://host:port"); }
            set_proxy(ProxyMode::Custom, &u);
        }
        None => { set_proxy(ProxyMode::System, ""); }
    }
}

/// The system SOCKS proxy: macOS network settings, else ALL_PROXY.
/// ponytail: a system with only an HTTP proxy leaves WebSockets direct; add HTTP CONNECT if that matters.
fn system_socks() -> Option<String> {
    #[cfg(target_os = "macos")]
    if let Ok(o) = std::process::Command::new("scutil").arg("--proxy").output() {
        let o = String::from_utf8_lossy(&o.stdout);
        let get = |k: &str| o.lines().find_map(|l| l.trim().strip_prefix(k)?.trim_start().strip_prefix(':').map(|v| v.trim().to_string()));
        if get("SOCKSEnable").as_deref() == Some("1") {
            if let (Some(h), Some(p)) = (get("SOCKSProxy"), get("SOCKSPort")) { return Some(format!("socks5h://{h}:{p}")); }
        }
    }
    ["ALL_PROXY", "all_proxy"].iter().filter_map(|k| std::env::var(k).ok()).find(|u| u.starts_with("socks5"))
}

pub fn http() -> reqwest::Client {
    let mut n = NET.lock().unwrap();
    if let Some(c) = &n.http { return c.clone(); }
    let c = client(n.mode, n.ws.as_deref());
    n.http = Some(c.clone());
    c
}

/// The venues' domains (a host is one of them or a subdomain): what the core server's tunnel may reach and what
/// Relay mode sends through it (A28). The server's allowlist (`crates/relay/src/tunnel.rs`) reads this list, so a new
/// venue host is added here once; `venue_hosts_are_all_listed` checks every URL in this repo against it. Venues only:
/// no CDN, no third party (Polymarket, alternative.me, Flowscan stay direct; the server would refuse them anyway).
pub const VENUE_DOMAINS: &[&str] = &["binance.com", "binancefuture.com", "binance.vision", "bybit.com", "okx.com", "bitget.com", "gateio.ws",
    "gateio.live", "gate.io", "gate.com", "mexc.com", "hyperliquid.xyz", "hyperliquid-testnet.xyz", "elliot.ai", "kraken.com", "coinbase.com",
    "deribit.com", "bitfinex.com", "bitstamp.net", "hyperunit.xyz"];

/// `host` belongs to a venue (`VENUE_DOMAINS`).
pub fn venue_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    VENUE_DOMAINS.iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
}

/// The one routing decision (A28): the A20 tunnel's SOCKS URL when a connection to `url` must leave from the core
/// server, else None (the user's own proxy setting, `ws_proxy`, direct by default). Through the tunnel: an account /
/// trading connection while the tunnel is on (A20); in Relay mode every venue host, market WebSockets and REST alike
/// (the app behaves as if it sat beside the server: nothing reaches a venue from here); in Auto mode a venue host that refused
/// this region (451 / 403, `note_geo`). Direct mode talks to the venues itself. A host that is no venue's never takes
/// the tunnel (the server refuses it).
pub fn tunnel_for(url: &str, account: bool) -> Option<String> { tunnel_for_host(&host_of(url), account) }

/// `tunnel_for` by host (the budget asks per host: a tunneled call shares the core server's IP, A28 / `budget::TUNNEL_SHARE`).
pub fn tunnel_for_host(host: &str, account: bool) -> Option<String> {
    let t = crate::tunnel::proxy()?;
    let geo = || GEO.lock().unwrap().iter().any(|(g, _)| g == host);
    route(account, venue_host(host), crate::source::mode(), geo).then_some(t)
}

/// `tunnel_for`'s rule on plain values (`geo` is read only when it decides).
fn route(account: bool, venue: bool, mode: crate::source::Mode, geo: impl Fn() -> bool) -> bool {
    use crate::source::Mode;
    account || (venue && match mode { Mode::Relay => true, Mode::Auto => geo(), Mode::Direct => false })
}

/// The REST client for `url`: the tunneled one when `tunnel_for` routes the host through the core server (Relay
/// mode, or a geo-refused host in Auto mode), else `http()`.
pub fn http_for(url: &str) -> reqwest::Client {
    if tunnel_for(url, false).is_some() { trade_http() } else { http() }
}

/// The client for signed trading and account REST calls, and for every venue's market REST in Relay mode (`http_for`):
/// through the A20 tunnel while it is on (and then only
/// through it: a tunnel that cannot open fails the call), else `http()`. A pooled connection is a warm tunnel stream
/// plus a finished TLS handshake, so it is kept well past `http()`'s 30 s: `tunnel::warm` touches each trading host
/// every 20 s, and a connection the venue closed meanwhile is seen as EOF and dropped by hyper before reuse.
pub fn trade_http() -> reqwest::Client {
    static TUNNELED: std::sync::Mutex<Option<(String, reqwest::Client)>> = std::sync::Mutex::new(None);
    let Some(p) = crate::tunnel::proxy() else { return http() };
    let mut t = TUNNELED.lock().unwrap();
    if let Some((u, c)) = t.as_ref() && *u == p { return c.clone() }
    let c = reqwest::Client::builder().timeout(Duration::from_secs(10)).pool_idle_timeout(Duration::from_secs(90)).user_agent("depth/0.1")
        .proxy(reqwest::Proxy::all(&p).expect("a socks5h URL of our own")).build().unwrap();
    *t = Some((p, c.clone()));
    c
}

/// The REST client for a proxy mode and the SOCKS URL `set_proxy` resolved (Custom always has one).
/// A URL reqwest rejects connects direct with a warning: this runs under the NET lock, and a panic
/// there would poison it for every later request.
fn client(mode: ProxyMode, socks: Option<&str>) -> reqwest::Client {
    let b = reqwest::Client::builder().timeout(Duration::from_secs(10))
        // proxies drop idle connections silently; reusing one stalls a request until timeout
        .pool_idle_timeout(Duration::from_secs(30)).tcp_keepalive(Duration::from_secs(15)).user_agent("depth/0.1");
    let b = match (mode, socks) {
        (ProxyMode::None, _) => b.no_proxy(),
        // System without a SOCKS proxy: reqwest reads the OS settings and *_PROXY
        (_, None) => b,
        (_, Some(u)) => match reqwest::Proxy::all(u) {
            Ok(p) => b.proxy(p),
            Err(e) => { eprintln!("[net] proxy {u} rejected, connecting direct: {e}"); b.no_proxy() }
        },
    };
    b.build().unwrap()
}

fn host_of(url: &str) -> String { reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default() }

/// Fails fast while `url`'s host is paused after a rate-limit answer.
/// Requests during a Binance IP ban extend the ban (2 minutes, doubling, up to 3 days): nothing leaves meanwhile.
pub fn check_paused(url: &str) -> Result<()> {
    let h = host_of(url);
    let left = budget::paused(&h);
    if left > 0 { tally_add(Tally { limits: 1, ..Tally::default() }); bail!("{h}: rate limited, paused for {}s more", left / 1000 + 1) }
    Ok(())
}

/// Hosts that answered 451 / 403 (Binance / Bybit refuse some regions) and when, the last 64.
static GEO: std::sync::Mutex<std::collections::VecDeque<(String, i64)>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// Remembers a geo refusal (451 / 403) from `url`'s host: `source::Router` moves that venue to the relay at once.
pub fn note_geo(url: &str, status: u16) {
    if status != 451 && status != 403 { return }
    let mut g = GEO.lock().unwrap();
    g.push_back((host_of(url), crate::now_ms()));
    if g.len() > 64 { g.pop_front(); }
}

/// Hosts that refused this machine (451 / 403) since `since`.
pub fn geo_hosts(since: i64) -> Vec<String> { GEO.lock().unwrap().iter().filter(|(_, t)| *t >= since).map(|(h, _)| h.clone()).collect() }

static LIMIT_HITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Rate-limit answers (429, 418, -1003) this process got: probe --all requires zero.
pub fn limit_hits() -> u32 { LIMIT_HITS.load(std::sync::atomic::Ordering::Relaxed) }

/// Record a rate-limit answer (429, 418, Binance -1003, Bybit 403) and trip the host's breaker (`budget`): a ban
/// (418, "banned until <ms>", Bybit 403) until that time, else 10 min doubling; a 429 with jittered exponential
/// backoff, at least Retry-After.
pub fn note_limit(url: &str, status: u16, retry_after: Option<u64>, body: &str) -> bool {
    let h = host_of(url);
    // Bybit answers an IP ban with 403; its CloudFront geo-block (a US exit) is a 403 too and is not one
    let bybit_ban = status == 403 && h.ends_with("bybit.com") && !body.contains("country");
    if !(status == 429 || status == 418 || bybit_ban || body.contains("-1003")) { return false; }
    let now = crate::now_ms();
    let banned = body.split("banned until ").nth(1).and_then(|s| s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<i64>().ok());
    LIMIT_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tally_add(Tally { limits: 1, ..Tally::default() });
    budget::limited(&h, status == 418 || bybit_ban || banned.is_some(), banned.or(retry_after.map(|s| now + s as i64 * 1000)));
    true
}

/// Sends `req` and parses JSON. A 429 with a short Retry-After (startup history bursts) is
/// retried up to 3 times; the host stays paused meanwhile so other callers back off too.
/// A 418 (ban) is never retried. The headers come back for the REST meter (none in replay).
async fn send_json(url: &str, what: &str, weight: Option<u32>, req: impl Fn() -> reqwest::RequestBuilder) -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&send_text(url, what, weight, req).await?)?)
}

/// `send_json` without the parse: the body, for callers that read it into their own borrowed structs
async fn send_text(url: &str, what: &str, weight: Option<u32>, req: impl Fn() -> reqwest::RequestBuilder) -> Result<String> {
    let r = send_text_once(url, what, weight, req).await;
    if r.is_err() { tally_add(Tally { failed: 1, ..Tally::default() }) }
    r
}

async fn send_text_once(url: &str, what: &str, weight: Option<u32>, req: impl Fn() -> reqwest::RequestBuilder) -> Result<String> {
    if replaying() {
        // ponytail: keyed by method + URL only, so POSTs with different bodies to one URL (Hyperliquid info) share a queue
        let Some((recv, _, data, at)) = replay_next(what) else { bail!("{what}: not in the replay") };
        RECV.set(recv);
        return Ok(String::from_utf8(data[at].to_vec())?);
    }
    // one charge per call, not per 429 retry; queues under the budget (a P2 call is shed instead)
    let host = host_of(url);
    let t0 = std::time::Instant::now();
    let w = budget::rest(&host, weight).await?;
    let queued = t0.elapsed();
    tally_add(Tally { weight: w.into(), ..Tally::default() });
    for attempt in 0..4u32 {
        check_paused(url)?;
        // what `http_for` sends this attempt through: a region refusal of a direct call is retried through the tunnel
        let tunneled = tunnel_for(url, false).is_some();
        tally_add(Tally { requests: 1, ..Tally::default() });
        let t1 = std::time::Instant::now();
        let r = req().send().await?;
        // ponytail: diagnosis of slow chart loads (2026-11-04); drop once the tunnel's REST latency is understood
        let (sent, _) = (t1.elapsed(), ());
        let st = r.status();
        let retry_after = r.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        budget::observe(&host, r.headers());
        let body = r.text().await?;
        if t0.elapsed() > Duration::from_millis(1500) {
            crate::sys::append_log("history.log", &format!("{} REST {host}{}: budget {:.2} s, headers {:.2} s, body {:.2} s, {} B, {}\n", crate::now_ms(),
                if tunneled { " (tunnel)" } else { "" }, queued.as_secs_f64(), sent.as_secs_f64(), (t1.elapsed() - sent).as_secs_f64(), body.len(), st.as_u16()));
        }
        // a short breaker pause (startup history bursts) is waited out here; the host stays paused for everyone
        if note_limit(url, st.as_u16(), retry_after.filter(|_| st.as_u16() == 429), &body) {
            let wait = budget::paused(&host);
            if st.as_u16() == 429 && attempt < 3 && wait <= 10_000 { sleep(Duration::from_millis(wait as u64)).await; continue; }
        }
        if !st.is_success() {
            // a region refusal of a direct call: noted, then the same call once more, through the tunnel (http_for);
            // pages fetched in parallel each retry (only the first one finds the host not yet noted)
            note_geo(url, st.as_u16());
            // now noted: only when that changes the route (Auto mode with the tunnel on) is the call worth repeating
            if matches!(st.as_u16(), 403 | 451) && !tunneled && tunnel_for(url, false).is_some() { continue; }
            bail!("{what} -> {st}: {}", &body[..body.len().min(200)])
        }
        capture(what, 0, body.as_bytes());
        return Ok(body);
    }
    bail!("{what}: still rate limited after retries")
}

/// Requests sent (429 retries included), meter weight charged, rate-limit answers or paused-host refusals met
/// (`limits`), and calls that failed for any reason (`failed`: what an optional history extra swallows into an
/// empty Vec) by the REST calls of one task.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Tally { pub requests: u64, pub weight: u64, pub limits: u64, pub failed: u64 }

tokio::task_local! { static TALLY: std::cell::Cell<Tally>; }

/// Runs `f`, counting the REST requests it makes in this task (`join!` / `try_join_all` inside it included, spawned
/// tasks not): the server's backfill paces itself by what a history page cost.
pub async fn tally<F: std::future::Future>(f: F) -> (F::Output, Tally) {
    let c = std::cell::Cell::new(Tally::default());
    TALLY.scope(c, async { let out = f.await; (out, TALLY.with(|c| c.get())) }).await
}

fn tally_add(d: Tally) {
    let _ = TALLY.try_with(|c| { let t = c.get(); c.set(Tally { requests: t.requests + d.requests, weight: t.weight + d.weight, limits: t.limits + d.limits, failed: t.failed + d.failed }) });
}

/// GET under the host's budget at its default weight (`budget::limits`), at the task's priority.
pub async fn get_json(url: &str) -> Result<serde_json::Value> {
    send_json(url, &format!("GET {url}"), None, || http_for(url).get(url)).await
}

/// GET charged `weight` under the host's budget (A18, `budget::rest`): queues until the budget allows at the task's
/// priority (P2 is shed instead), then feeds the venue's usage headers back; same 429/418 handling as `get_json`.
/// `get_json_w`'s body unparsed (a big payload read straight into borrowed structs, no Value tree)
pub async fn get_text_w(url: &str, weight: u32) -> Result<String> {
    send_text(url, &format!("GET {url}"), Some(weight), || http_for(url).get(url)).await
}

pub async fn get_json_w(url: &str, weight: u32) -> Result<serde_json::Value> {
    send_json(url, &format!("GET {url}"), Some(weight), || http_for(url).get(url)).await
}

/// get_json for big payloads (Gate's all-contract list is 1.4 MB uncompressed, slow through a
/// proxy): `secs` instead of the client's 10 s.
pub async fn get_json_slow(url: &str, secs: u64) -> Result<serde_json::Value> {
    send_json(url, &format!("GET {url}"), None, || http_for(url).get(url).timeout(Duration::from_secs(secs))).await
}

pub async fn post_json(url: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let w = hl_weight(url, body);
    if let Some(w) = w { crate::sys::append_log("history.log", &format!("{} hl {} w{w}\n", crate::now_ms(), body["type"].as_str().unwrap_or("?"))) }
    send_json(url, &format!("POST {url}"), w, || http_for(url).post(url).json(body)).await
}

/// Hyperliquid's info weights (its rate-limit page): 2 for the light reads, 60 for userRole, 20 for the rest (candle
/// and history reads add per item returned, not known before the answer). The budget charged 20 for every call and
/// ran dry in the first seconds of a start (history waited up to 59 s, 2026-11-04). None for other hosts.
fn hl_weight(url: &str, body: &serde_json::Value) -> Option<u32> {
    if !url.contains("hyperliquid.xyz/info") { return None }
    Some(match body["type"].as_str().unwrap_or("") {
        "l2Book" | "allMids" | "clearinghouseState" | "orderStatus" | "spotClearinghouseState" | "exchangeStatus" => 2,
        "userRole" => 60,
        _ => 20,
    })
}

/// calls f every `every`; errors are logged, polling continues
pub async fn poll<F, Fut>(name: String, every: Duration, mut f: F)
where F: FnMut() -> Fut, Fut: std::future::Future<Output = Result<()>> {
    // replay: the captured responses are used up at once (there is no captured clock to wait for)
    if replaying() { while f().await.is_ok() {} return std::future::pending().await }
    let mut tick = interval(every);
    loop {
        tick.tick().await;
        // a shed P2 call (budget) is the governor working, not an error
        if let Err(e) = f().await { if e.downcast_ref::<budget::Shed>().is_none() { eprintln!("[{name}] {e:#}"); } }
    }
}

/// ws::run that drops the session and reconnects when the handler returns false (sequence gap).
pub async fn run_resync<H: FnMut(Frame) -> bool + Send>(spec: impl Fn() -> Spec, mk: impl Fn() -> H) {
    loop {
        let gap = Arc::new(tokio::sync::Notify::new());
        let (g, mut h) = (gap.clone(), mk());
        let s = spec();
        let name = s.name.clone();
        tokio::select! {
            _ = run(s, move |f| if !h(f) { g.notify_one() }) => {}
            _ = gap.notified() => eprintln!("[{name}] sequence gap, resubscribing"),
        }
    }
}

#[cfg(test)]
mod tests {

    /// Bybit: a 403 IP ban pauses the host, CloudFront's country block (a US exit) does not
    #[test]
    fn bybit_country_block_is_no_rate_limit() {
        let (geo, ban) = ("https://geo-test.bybit.com/v5/order/realtime", "https://ban-test.bybit.com/v5/order/realtime");
        assert!(!note_limit(geo, 403, None, "{ error:The Amazon CloudFront distribution is configured to block access from your country }"));
        assert_eq!(crate::budget::paused("geo-test.bybit.com"), 0);
        assert!(note_limit(ban, 403, None, "<html>403 Forbidden</html>"));
        assert!(crate::budget::paused("ban-test.bybit.com") > 0);
    }
    use super::*;

    #[test]
    fn replay_reads_the_capture_format_and_stops_at_a_torn_tail() {
        let mut f = [record(5, "a", 1, b"x"), record(6, "b", 2, b"yz"), record(7, "a", 8, b"")].concat();
        f.extend(&record(8, "a", 1, b"torn")[..14]);
        let path = std::env::temp_dir().join(format!("depth-replay-test-{}", std::process::id()));
        std::fs::write(&path, &f).unwrap();
        let r = load_replay(path.to_string_lossy().into());
        let _ = std::fs::remove_file(&path);
        let a: Vec<_> = r.by_name["a"].iter().map(|(t, op, at)| (*t, *op, &r.data[at.clone()])).collect();
        assert_eq!(a, [(5, 1, &b"x"[..]), (7, 8, &b""[..])]);
        assert_eq!(&r.data[r.by_name["b"][0].2.clone()], b"yz");
    }

    #[test]
    fn recv_ms_and_restamp_follow_the_replay_stamp_only() {
        RECV.set(0);
        restamp(9);
        assert!(recv_ms() > 1_700_000_000_000);
        RECV.set(5);
        assert_eq!(recv_ms(), 5);
        restamp(9);
        assert_eq!(recv_ms(), 9);
    }

    #[test]
    fn host_of_urls() { assert_eq!(host_of("wss://fstream.binance.com/public/stream?streams=x"), "fstream.binance.com"); }

    /// A28: Relay mode sends every venue host through the tunnel, Auto only a geo-refused one, Direct none; an account
    /// connection takes it in every mode (A20); a host that is no venue's never does.
    #[test]
    fn relay_mode_routes_every_venue_host_through_the_tunnel() {
        use crate::source::Mode::{Auto, Direct, Relay};
        let (venue, other) = (venue_host("fapi.binance.com"), venue_host("gamma-api.polymarket.com"));
        assert!(venue && !other && venue_host("WWW.OKX.COM") && !venue_host("binance.com.evil.net"));
        assert!(route(false, true, Relay, || false));
        assert!(!route(false, true, Auto, || false) && route(false, true, Auto, || true));
        assert!(!route(false, true, Direct, || true));
        assert!(!route(false, false, Relay, || true));
        assert!(route(true, false, Direct, || false));
        // (without the tunnel nothing is routed: not asserted here, `tunnel::ON` is global and other tests turn it on)
    }

    /// Every URL host in this repo (connectors, trading, UI) is a venue's, or one of the few third parties that stay
    /// direct: a venue host missing from `VENUE_DOMAINS` would be refused by the server's tunnel in Relay mode.
    #[test]
    fn venue_hosts_are_all_listed() {
        const DIRECT: &[&str] = &["gamma-api.polymarket.com", "api.alternative.me", "www.flowscan.xyz", "api.flossington.com", "bin.bnbstatic.com", "data.depth.mtf.exchange",
            "api.example.net", "hyperliquid.gitbook.io", "bybit-exchange.github.io", "127.0.0.1", "localhost", "1.2.3.4"];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = vec![];
        for d in ["src", "src/ex", "src/trade", "ui/src", "ui/src/chart"] {
            for e in std::fs::read_dir(root.join(d)).unwrap().flatten() {
                if e.path().extension().is_some_and(|x| x == "rs") { files.push(e.path()) }
            }
        }
        assert!(files.len() > 40);
        let mut bad = vec![];
        for f in files {
            let s = std::fs::read_to_string(&f).unwrap();
            for (i, _) in s.match_indices("://") {
                let host: String = s[i + 3..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect();
                // placeholders ("{host}", "host:port") and docs hosts in comments carry no dot or are listed above
                if !host.contains('.') || DIRECT.contains(&host.as_str()) || venue_host(&host) { continue }
                bad.push(format!("{}: {host}", f.display()));
            }
        }
        assert!(bad.is_empty(), "hosts outside VENUE_DOMAINS: {bad:?}");
    }

    #[test]
    fn jitter_stays_within_half() {
        let v: Vec<_> = (0..1000).map(|_| jitter(Duration::from_secs(2))).collect();
        assert!(v.iter().all(|d| (Duration::from_secs(1)..=Duration::from_secs(3)).contains(d)));
        assert!(v.iter().any(|d| *d != v[0]));
    }

    #[tokio::test]
    async fn tally_counts_in_scope_only() {
        fn d(requests: u64, weight: u64, limits: u64) -> Tally { Tally { requests, weight, limits, failed: 0 } }
        tally_add(d(5, 5, 5));
        let ((), t) = tally(async { tally_add(d(1, 0, 0)); tokio::join!(async { tally_add(d(1, 3, 0)) }, async { tally_add(d(0, 2, 1)) }); }).await;
        assert_eq!(t, d(2, 5, 1));
        let (_, t) = tally(async { tokio::spawn(async { tally_add(d(1, 1, 1)) }).await }).await;
        assert_eq!(t, Tally::default());
        // nothing listens on port 1: one request sent, one failed
        let (r, t) = tally(get_json("http://127.0.0.1:1/x")).await;
        assert!(r.is_err());
        assert_eq!((t.requests, t.failed), (1, 1));
    }

    #[tokio::test]
    async fn send_gap_paces_sends() {
        let ms = Duration::from_millis;
        for (gap, lo, hi) in [(40, 120, 1000), (0, 0, 20)] {
            let start = tokio::time::Instant::now();
            let mut p = Pacer { next: start, gap: ms(gap), host: "x".into(), prio: Prio::P0 };
            // the first send goes at once, each later one a gap after the previous
            for _ in 0..4 { p.pace().await }
            let t = start.elapsed();
            assert!(t >= ms(lo) && t < ms(hi), "gap {gap}: {t:?}");
        }
    }

    #[test]
    fn a_proxy_url_reqwest_rejects_connects_direct() {
        // client() runs under the NET lock: a panic there would poison it for every later request
        assert!(reqwest::Proxy::all("not a url").is_err());
        client(ProxyMode::System, Some("not a url"));
        client(ProxyMode::Custom, Some("not a url"));
        client(ProxyMode::System, None);
    }
}
