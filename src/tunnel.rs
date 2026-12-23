//! A20: trading and account traffic through the core server as an encrypted tunnel. A SOCKS5 listener on
//! 127.0.0.1 (random port) is the proxy of `ws::trade_http` and of the account WebSockets. A small pool of
//! authenticated relay WebSockets (`Request.tunnel_mux`) stays open, pinged and reconnected while the switch is on;
//! each connection the listener accepts becomes one stream on the pool socket with the fewest streams (OPEN
//! "host:443", OK, DATA both ways, CLOSE), so an order pays no relay connect, auth or venue dial, and with the pooled
//! HTTPS connection kept warm (`warm`) one app -> server -> venue round trip. This side's TLS to the venue runs inside
//! the stream, so the server copies ciphertext: it never sees keys, signatures, orders or positions. The venue sees
//! the server's IP (the API key's IP whitelist names it). Never a direct fallback: when no socket is up the
//! connection fails with that reason, so an order never leaves from an address the key does not allow.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use yawc::frame::{Frame as WsFrame, OpCode};

use crate::Exchange;
use crate::relay::{self, Credential};

/// Mux message kinds (depth.proto `Request.tunnel_mux`): a binary message is [stream id: u32 BE][kind: u8][payload].
const OPEN: u8 = 0;
const OK: u8 = 1;
const ERR: u8 = 2;
const DATA: u8 = 3;
const CLOSE: u8 = 4;
/// Relay sockets kept open (DEPTH_TUNNEL_POOL overrides). Two: a lost socket leaves one carrying every new stream
/// while its replacement opens; the streams it carried end with it (TCP bytes cannot move to another socket).
const POOL: usize = 2;
/// A new connection waits this long for any pool socket when none is up, then fails (never a direct fallback).
const WAIT: Duration = Duration::from_secs(3);
/// The server pings every 20 s: a socket silent this long is dead (an edge that lost its origin says nothing).
const SILENT: Duration = Duration::from_secs(60);
/// Server -> local messages a stream holds for a local peer that is not reading; full = that stream closes alone.
const INBOX: usize = 256;

fn pool_size() -> usize { std::env::var("DEPTH_TUNNEL_POOL").ok().and_then(|s| s.parse().ok()).filter(|n| *n > 0).unwrap_or(POOL) }

struct On { port: u16, endpoint: String, tasks: Vec<JoinHandle<()>>, #[cfg_attr(not(test), allow(dead_code))] pool: Arc<Pool> }
static ON: Mutex<Option<On>> = Mutex::new(None);

/// Its own small runtime: the switch is flipped from Settings (UI thread) and outlives every engine runtime.
fn rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("tunnel").enable_all().build().expect("tunnel runtime"))
}

/// The proxy URL while the tunnel is on (`socks5h`: the venue's name goes to the server, never a local lookup).
pub fn proxy() -> Option<String> { ON.lock().unwrap().as_ref().map(|o| format!("socks5h://127.0.0.1:{}", o.port)) }

/// Settings: Some(endpoint) = trade through the core server at `endpoint`, None = from this machine. The port is
/// bound before this returns, so from the switch on no trading request can leave directly; the credential loads
/// from the Keychain when the pool connects (a missing one keeps every socket down, so connections are refused
/// until it is saved).
pub fn set(endpoint: Option<&str>) {
    let mut on = ON.lock().unwrap();
    if on.as_ref().map(|o| o.endpoint.as_str()) == endpoint { return }
    if let Some(o) = on.take() { for t in o.tasks { t.abort() } }
    let Some(e) = endpoint else { return };
    match bind(e, None, pool_size()) {
        Ok(o) => *on = Some(o),
        Err(err) => eprintln!("[tunnel] {err:#}: trading stays off the tunnel"),
    }
}

/// Trading goes back to the venues directly from this machine.
pub fn stop() { set(None) }

/// The tunnel with a given credential instead of the Keychain's (tests, CLI tools).
pub fn set_with(endpoint: &str, cred: Credential) -> Result<()> {
    let o = bind(endpoint, Some(Arc::new(cred)), pool_size())?;
    if let Some(old) = ON.lock().unwrap().replace(o) { for t in old.tasks { t.abort() } }
    Ok(())
}

/// One authenticated mux socket. Streams write through `tx` (`session`, its owner task, is the only writer) and
/// read their inbox, where the owner routes inbound (kind, payload). `streams` empties when the socket ends.
struct Conn { tx: mpsc::Sender<Vec<u8>>, streams: Mutex<HashMap<u32, mpsc::Sender<(u8, Bytes)>>>, next: AtomicU32 }

impl Conn {
    fn add(&self) -> (u32, mpsc::Receiver<(u8, Bytes)>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(INBOX);
        self.streams.lock().unwrap().insert(id, tx);
        (id, rx)
    }

    async fn send(&self, id: u32, kind: u8, payload: &[u8]) -> Result<()> {
        self.tx.send(message(id, kind, payload)).await.map_err(|_| anyhow!("the relay socket closed"))
    }

    fn streams(&self) -> usize { self.streams.lock().unwrap().len() }
}

fn message(id: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(5 + payload.len());
    m.extend(id.to_be_bytes());
    m.push(kind);
    m.extend_from_slice(payload);
    m
}

/// The pool: a slot holds its socket while it is up.
struct Pool { slots: Vec<Mutex<Option<Arc<Conn>>>> }

impl Pool {
    /// The live socket with the fewest streams (the lowest slot on a tie).
    fn pick(&self) -> Option<Arc<Conn>> { self.slots.iter().filter_map(|s| s.lock().unwrap().clone()).min_by_key(|c| c.streams()) }

    #[cfg(test)]
    fn live(&self) -> usize { self.slots.iter().filter(|s| s.lock().unwrap().is_some()).count() }

    /// `pick`, waiting up to WAIT for a reconnect when nothing is up.
    /// ponytail: polled every 100 ms; a Notify when the wait shows in an order's latency
    async fn wait(&self) -> Option<Arc<Conn>> {
        let t0 = Instant::now();
        loop {
            if let Some(c) = self.pick() { return Some(c) }
            if t0.elapsed() >= WAIT { return None }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// `cred` None = the Keychain's, loaded by the pool on its first attempt; `n` sockets.
fn bind(endpoint: &str, cred: Option<Arc<Credential>>, n: usize) -> Result<On> {
    let url = relay::endpoint(endpoint)?;
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    l.set_nonblocking(true)?;
    let port = l.local_addr()?.port();
    let pool = Arc::new(Pool { slots: (0..n).map(|_| Mutex::new(None)).collect() });
    // kept once found; looked up again per attempt until then (the user may save it after the switch)
    let cred = Arc::new(tokio::sync::Mutex::new(cred));
    let mut tasks: Vec<_> = (0..n).map(|i| rt().spawn(keep(pool.clone(), i, url.clone(), cred.clone()))).collect();
    tasks.push(rt().spawn(warm()));
    let p = pool.clone();
    tasks.push(rt().spawn(async move {
        let Ok(l) = TcpListener::from_std(l) else { return };
        loop {
            let Ok((s, _)) = l.accept().await else { continue };
            let p = p.clone();
            tokio::spawn(async move { if let Err(err) = serve(s, &p).await { eprintln!("[tunnel] {err:#}") } });
        }
    }));
    Ok(On { port, endpoint: endpoint.to_string(), tasks, pool })
}

/// Slot `i` of the pool: its socket, reopened at once when it drops after a while up, with backoff while attempts fail.
async fn keep(pool: Arc<Pool>, i: usize, url: String, cred: Arc<tokio::sync::Mutex<Option<Arc<Credential>>>>) {
    let mut backoff = 0u64;
    loop {
        let c = {
            let mut g = cred.lock().await;
            if g.is_none() { *g = tokio::task::spawn_blocking(relay::credential).await.ok().flatten().map(Arc::new) }
            g.clone()
        };
        let t0 = Instant::now();
        match c {
            None => eprintln!("[tunnel] no relay credential in the Keychain: trading through the core server waits for one"),
            Some(c) => match session(&pool, i, &url, &c).await {
                Ok(()) => eprintln!("[tunnel] relay socket {i} closed, reconnecting"),
                Err(e) => eprintln!("[tunnel] relay socket {i}: {e:#}, reconnecting"),
            },
        }
        *pool.slots[i].lock().unwrap() = None;
        backoff = if t0.elapsed() > Duration::from_secs(30) { 0 } else { (backoff * 2).clamp(1, 30) };
        if backoff > 0 { tokio::time::sleep(Duration::from_secs(backoff)).await }
    }
}

/// One mux socket: connect, the signed Request, the server's empty message (authenticated, mux open), then the slot
/// holds it until it ends; its streams end with it.
async fn session(pool: &Pool, i: usize, url: &str, cred: &Credential) -> Result<()> {
    let mut ws = relay::connect(url).await?;
    ws.send(WsFrame::binary(relay::mux_request(cred)?.encode_to_vec())).await?;
    match tokio::time::timeout(Duration::from_secs(15), ws.next()).await.context("the server did not open the mux in 15 s")? {
        Some(f) if f.opcode() == OpCode::Binary && f.payload().is_empty() => {}
        Some(f) => bail!("the server answered {:?} instead of opening the mux", f.opcode()),
        None => bail!("the server refused the mux (bad credential, key revoked, or a server without the A20 mux)"),
    }
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
    let conn = Arc::new(Conn { tx, streams: Mutex::default(), next: AtomicU32::new(1) });
    *pool.slots[i].lock().unwrap() = Some(conn.clone());
    eprintln!("[tunnel] relay socket {i} up");
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    ping.tick().await;
    let r: Result<()> = async {
        loop {
            tokio::select! {
                m = tokio::time::timeout(SILENT, ws.next()) => {
                    let Some(f) = m.map_err(|_| anyhow!("silent for {} s", SILENT.as_secs()))? else { return Ok(()) };
                    match f.opcode() {
                        OpCode::Binary => {
                            let b = f.into_payload();
                            if b.len() < 5 { bail!("mux message shorter than its header") }
                            let id = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                            // an unknown id is a close race; a full inbox (the local peer stopped reading) ends that stream alone
                            let full = conn.streams.lock().unwrap().get(&id).is_some_and(|s| s.try_send((b[4], b.slice(5..))).is_err());
                            if full {
                                conn.streams.lock().unwrap().remove(&id);
                                ws.send(WsFrame::binary(message(id, CLOSE, &[]))).await?;
                            }
                        }
                        OpCode::Close => return Ok(()),
                        _ => {} // pings are answered by yawc
                    }
                }
                Some(m) = rx.recv() => ws.send(WsFrame::binary(m)).await?,
                _ = ping.tick() => ws.send(WsFrame::ping(Vec::new())).await?,
            }
        }
    }.await;
    *pool.slots[i].lock().unwrap() = None;
    // the streams rode this socket's TCP bytes: they end now, so a retry or reconnect lands on a live socket at once
    conn.streams.lock().unwrap().clear();
    r
}

/// SOCKS5 reply codes: 0 ok, 1 general failure, 2 not allowed (the server refused the host), 4 host unreachable.
async fn reply(s: &mut TcpStream, code: u8) -> Result<()> { Ok(s.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await?) }

/// The SOCKS5 CONNECT target as "host:port" (no auth, CONNECT only; this listener only talks to this process).
async fn handshake(s: &mut TcpStream) -> Result<String> {
    let mut h = [0u8; 2];
    s.read_exact(&mut h).await?;
    if h[0] != 5 { bail!("not SOCKS5") }
    let mut methods = vec![0u8; h[1] as usize];
    s.read_exact(&mut methods).await?;
    s.write_all(&[5, 0]).await?;
    let mut r = [0u8; 4];
    s.read_exact(&mut r).await?;
    if r[1] != 1 { reply(s, 7).await?; bail!("SOCKS5 command {} (CONNECT only)", r[1]) }
    let host = match r[3] {
        3 => { let n = s.read_u8().await? as usize; let mut b = vec![0u8; n]; s.read_exact(&mut b).await?; String::from_utf8(b)? }
        1 => { let mut b = [0u8; 4]; s.read_exact(&mut b).await?; std::net::Ipv4Addr::from(b).to_string() }
        4 => { let mut b = [0u8; 16]; s.read_exact(&mut b).await?; format!("[{}]", std::net::Ipv6Addr::from(b)) }
        t => bail!("SOCKS5 address type {t}"),
    };
    Ok(format!("{host}:{}", s.read_u16().await?))
}

async fn serve(mut s: TcpStream, pool: &Pool) -> Result<()> {
    s.set_nodelay(true)?;
    let to = handshake(&mut s).await?;
    let (conn, id, mut rx) = match open(pool, &to).await {
        Ok(x) => x,
        Err(e) => { reply(&mut s, 2).await?; return Err(e.context(format!("{to}: trading tunnel unavailable (no direct fallback)"))) }
    };
    reply(&mut s, 0).await?;
    let r = pump(&mut s, &conn, id, &mut rx).await;
    conn.streams.lock().unwrap().remove(&id);
    r
}

/// A stream to `to` on the least loaded socket: OPEN, then the server's OK (ERR carries the refusal; a socket lost
/// meanwhile fails too, and the caller's retry lands on a live one).
async fn open(pool: &Pool, to: &str) -> Result<(Arc<Conn>, u32, mpsc::Receiver<(u8, Bytes)>)> {
    let conn = pool.wait().await.context("no relay socket is up (reconnecting, or no credential in the Keychain)")?;
    let (id, mut rx) = conn.add();
    let r: Result<()> = async {
        conn.send(id, OPEN, to.as_bytes()).await?;
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.context("the server did not open the stream in 15 s")? {
            Some((OK, _)) => Ok(()),
            Some((ERR, why)) => bail!("the server refused: {}", String::from_utf8_lossy(&why)),
            Some((k, _)) => bail!("the server answered kind {k} before OK"),
            None => bail!("the relay socket closed"),
        }
    }.await;
    if r.is_err() { conn.streams.lock().unwrap().remove(&id); }
    r.map(|()| (conn, id, rx))
}

/// Bytes both ways until the local side, the server or the socket ends the stream.
async fn pump(s: &mut TcpStream, conn: &Conn, id: u32, rx: &mut mpsc::Receiver<(u8, Bytes)>) -> Result<()> {
    let mut buf = vec![0u8; 32 << 10]; // under the server's 64 KB message cap
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Some((DATA, b)) => s.write_all(&b).await?,
                Some(_) => return Ok(()), // CLOSE, or ERR after OK: the venue side is gone
                None => bail!("the relay socket closed, stream {id} ended"),
            },
            n = s.read(&mut buf) => {
                let n = n?;
                if n == 0 { let _ = conn.send(id, CLOSE, &[]).await; return Ok(()) }
                conn.send(id, DATA, &buf[..n]).await?;
            }
        }
    }
}

/// Public, unsigned, cheap GETs on the trading hosts, so the pooled HTTPS connection (and its stream) stays open and
/// the next order rides it instead of paying a cold stream and a TLS handshake.
/// ponytail: Kraken, Hyperliquid, Lighter and Deribit have no such GET listed here; add one when an order on them
/// is measured cold
fn warm_urls(ex: Exchange) -> &'static [&'static str] {
    match ex {
        Exchange::Binance => &["https://fapi.binance.com/fapi/v1/ping", "https://api.binance.com/api/v3/ping", "https://papi.binance.com/papi/v1/ping"],
        Exchange::Bybit => &["https://api.bybit.com/v5/market/time"],
        Exchange::Okx => &["https://www.okx.com/api/v5/public/time"],
        Exchange::Bitget => &["https://api.bitget.com/api/v2/public/time"],
        Exchange::Gate => &["https://api.gateio.ws/api/v4/spot/time"],
        _ => &[],
    }
}

/// Every 20 s while the tunnel is on, `ws::trade_http` GETs `warm_urls` of the venues with keys in the Keychain
/// (the Keychain is asked every 5 min: a `security` process per item). Venues keep an idle HTTP/1.1 connection for
/// a minute or more; 20 s stays well inside, and inside `trade_http`'s pool idle timeout.
async fn warm() {
    if crate::trade::testnet() { return } // testnet hosts differ: nothing here to keep warm
    let (mut urls, mut failing, mut tick) = (Vec::<&str>::new(), std::collections::HashSet::new(), 0u32);
    loop {
        // the switch is on once the listener is registered; until then `trade_http` would be the direct client
        if proxy().is_none() { tokio::time::sleep(Duration::from_secs(1)).await; continue }
        if tick % 15 == 0 {
            urls = tokio::task::spawn_blocking(|| crate::trade::KEY_VENUES.iter().filter(|e| crate::trade::keychain(**e).is_some()).flat_map(|e| warm_urls(*e)).copied().collect()).await.unwrap_or_default();
        }
        tick += 1;
        let http = crate::ws::trade_http();
        let gets = urls.iter().map(|&u| {
            let h = http.clone();
            // the body read to its end: hyper returns the connection to the pool only then
            async move { (u, async { h.get(u).send().await?.bytes().await }.await.is_ok()) }
        });
        for (u, ok) in futures_util::future::join_all(gets).await {
            if ok { if failing.remove(u) { eprintln!("[tunnel] {u}: warm again") } }
            else if failing.insert(u) { eprintln!("[tunnel] {u}: keep-warm failed (the next order there pays a cold stream)") }
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A SOCKS5 CONNECT to `host:443` through the listener on `port`: the connection and the reply code.
    async fn socks(port: u16, host: &str) -> (TcpStream, u8) {
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(&[5, 1, 0]).await.unwrap();
        let mut m = [0u8; 2];
        c.read_exact(&mut m).await.unwrap();
        let mut req = vec![5, 1, 0, 3, host.len() as u8];
        req.extend_from_slice(host.as_bytes());
        req.extend_from_slice(&443u16.to_be_bytes());
        c.write_all(&req).await.unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).await.unwrap();
        (c, r[1])
    }

    /// The SOCKS5 CONNECT a socks5h client sends for a name.
    #[tokio::test]
    async fn handshake_reads_a_named_target() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        let c = tokio::spawn(async move {
            let mut c = TcpStream::connect(a).await.unwrap();
            c.write_all(&[5, 1, 0]).await.unwrap();
            let mut m = [0u8; 2];
            c.read_exact(&mut m).await.unwrap();
            let host = b"fapi.binance.com";
            let mut req = vec![5, 1, 0, 3, host.len() as u8];
            req.extend_from_slice(host);
            req.extend_from_slice(&443u16.to_be_bytes());
            c.write_all(&req).await.unwrap();
            m
        });
        let (mut s, _) = l.accept().await.unwrap();
        assert_eq!(handshake(&mut s).await.unwrap(), "fapi.binance.com:443");
        assert_eq!(c.await.unwrap(), [5, 0]);
    }

    /// No server: after WAIT the connection is refused with SOCKS5 "not allowed", never sent anywhere else.
    #[tokio::test]
    async fn no_tunnel_means_no_connection() {
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let o = bind(&format!("ws://{dead}"), Some(Arc::new(relay::tests::vector().1)), 1).unwrap();
        let port = o.port;
        let t0 = Instant::now();
        assert_eq!(socks(port, "fapi.binance.com").await.1, 2);
        assert!(t0.elapsed() >= WAIT);
        *ON.lock().unwrap() = Some(o);
        assert_eq!(proxy(), Some(format!("socks5h://127.0.0.1:{port}")));
        stop();
        assert_eq!(proxy(), None);
    }

    /// The server side of the upgrade, by hand (what the core server does; yawc only has the client's).
    async fn accept(mut s: TcpStream) -> yawc::WebSocket<TcpStream> {
        use base64::Engine;
        let (mut head, mut n) = (vec![0u8; 8192], 0);
        while !head[..n].windows(4).any(|w| w == b"\r\n\r\n") { n += s.read(&mut head[n..]).await.unwrap() }
        let text = std::str::from_utf8(&head[..n]).unwrap();
        let key = text.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("sec-websocket-key")).map(|(_, v)| v.trim()).unwrap();
        let accept = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
        let accept = base64::engine::general_purpose::STANDARD.encode(accept.as_ref());
        s.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await.unwrap();
        yawc::WebSocket::from_stream(s, yawc::Role::Server, yawc::Options::default()).unwrap()
    }

    /// A mux server speaking only the framing: a mux Request gets the empty message, every OPEN is OK unless the
    /// host starts with "refuse" (ERR), DATA is echoed back (the venue), and `kill` closes the n-th accepted socket.
    async fn fake_mux(l: TcpListener, kill: tokio::sync::broadcast::Sender<usize>) {
        for me in 0.. {
            let (s, _) = l.accept().await.unwrap();
            let mut k = kill.subscribe();
            tokio::spawn(async move {
                let mut ws = accept(s).await;
                let req = loop {
                    let f = ws.next().await.unwrap();
                    if f.opcode() == OpCode::Binary { break depth_proto::Request::decode(f.payload().as_ref()).unwrap() }
                };
                assert!(req.tunnel_mux && req.tunnel.is_empty());
                ws.send(WsFrame::binary(Vec::new())).await.unwrap();
                loop {
                    tokio::select! {
                        f = ws.next() => {
                            let Some(f) = f else { return };
                            if f.opcode() != OpCode::Binary { continue }
                            let b = f.into_payload();
                            let (id, p) = (u32::from_be_bytes([b[0], b[1], b[2], b[3]]), &b[5..]);
                            let (kind, p) = match b[4] {
                                OPEN => if p.starts_with(b"refuse") { (ERR, &b"not a venue host"[..]) } else { (OK, &[][..]) },
                                DATA => (DATA, p),
                                _ => continue,
                            };
                            ws.send(WsFrame::binary(message(id, kind, p))).await.unwrap();
                        }
                        Ok(i) = k.recv() => if i == me { return },
                    }
                }
            });
        }
    }

    /// Writes `msg` and expects it echoed back within 2 s.
    async fn echo(c: &mut TcpStream, msg: &[u8]) -> bool {
        c.write_all(msg).await.unwrap();
        let mut b = vec![0u8; msg.len()];
        tokio::time::timeout(Duration::from_secs(2), c.read_exact(&mut b)).await.is_ok_and(|r| r.is_ok()) && b == msg
    }

    /// EOF (or an error) within 1 s: the stream ended with its socket.
    async fn dead(c: &mut TcpStream) -> bool {
        let mut b = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(1), c.read(&mut b)).await.is_ok_and(|r| r.map_or(true, |n| n == 0))
    }

    async fn settled(pool: &Pool, live: usize) -> bool {
        for _ in 0..50 {
            if pool.live() == live { return true }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// Two pool sockets, streams spread over both; a refused host fails only its connection; one socket killed:
    /// exactly one of the two streams ends, a new one opens at once on the survivor, the slot reconnects.
    #[tokio::test]
    async fn pool_survives_a_lost_socket() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (kill, _) = tokio::sync::broadcast::channel(4);
        tokio::spawn(fake_mux(l, kill.clone()));
        let o = bind(&format!("ws://{addr}"), Some(Arc::new(relay::tests::vector().1)), 2).unwrap();
        let (port, pool) = (o.port, o.pool.clone());
        *ON.lock().unwrap() = Some(o);
        assert!(settled(&pool, 2).await, "both sockets up");
        let (mut a, ra) = socks(port, "fapi.binance.com").await;
        let (mut b, rb) = socks(port, "api.bybit.com").await;
        assert_eq!((ra, rb), (0, 0));
        assert!(echo(&mut a, b"alpha").await && echo(&mut b, b"beta").await);
        assert_eq!(pool.slots.iter().map(|s| s.lock().unwrap().as_ref().unwrap().streams()).collect::<Vec<_>>(), [1, 1], "least streams first");
        assert_eq!(socks(port, "refuse.example").await.1, 2);
        assert!(echo(&mut a, b"still").await && echo(&mut b, b"here").await);
        kill.send(0).unwrap();
        assert!(settled(&pool, 1).await, "the lost socket is out of the pool");
        let t0 = Instant::now();
        let (mut c, rc) = socks(port, "www.okx.com").await;
        assert_eq!(rc, 0);
        assert!(t0.elapsed() < Duration::from_millis(500), "{:?}: a new stream waits for no reconnect", t0.elapsed());
        assert!(echo(&mut c, b"gamma").await);
        let ended = [dead(&mut a).await, dead(&mut b).await].iter().filter(|d| **d).count();
        assert_eq!(ended, 1, "the dead socket's stream ended, the other's lives");
        assert!(settled(&pool, 2).await, "the slot reconnected");
        stop();
    }
}
