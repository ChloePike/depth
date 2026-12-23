//! A minimal core server (docs/SERVER.md): the live spot and perp data of one base, nothing stored, no tunnel.
//!   cargo run --release --example server -- key NAME                      prints a credential (the first one makes the root key)
//!   cargo run --release --example server -- run BTC binance okx bybit     serves ws://127.0.0.1:7100
//! It listens on this machine only: for other machines put a reverse proxy with a TLS certificate in front.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use base64::Engine;
use depth::{Book, Event, Exchange, Market, Msg, Side, Sub, ex, now_ms, relay};
use depth_proto::frame::{self, Framer, Header};
use depth_proto::{self as p, Cert, Ev, Record, Request, Symbol};
use futures_util::SinkExt;
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use yawc::{Options, Role, WebSocket, frame::{Frame as WsFrame, OpCode}};

const ADDR: &str = "127.0.0.1:7100";
/// `root.key` (whoever has it can issue credentials) and `revoked` (one key id per line, read at every connection)
const DIR: &str = "server-data";
/// how far a Request's ts_ms may be from this clock
const WINDOW_MS: i64 = 30_000;
const SOCKETS: usize = 256;
/// frames a client may be behind before it is dropped
const QUEUE: usize = 8192;
const BATCH: usize = 256 << 10;

type Ws = WebSocket<TcpStream>;

// ---------------------------------------------------------------- credentials

fn root(dir: &Path) -> Result<Ed25519KeyPair> {
    let path = dir.join("root.key");
    if !path.exists() {
        std::fs::create_dir_all(dir)?;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let key = Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).map_err(|_| anyhow!("key generation"))?;
        std::io::Write::write_all(&mut o.open(&path)?, key.as_ref())?;
    }
    Ed25519KeyPair::from_pkcs8(&std::fs::read(&path)?).map_err(|_| anyhow!("{}: not an Ed25519 PKCS#8 key", path.display()))
}

/// A new user key and its cert as the line the app takes. Nothing of the private key stays here.
fn issue(root: &Ed25519KeyPair, user: &str, days: i64) -> Result<String> {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).map_err(|_| anyhow!("key generation"))?;
    let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| anyhow!("key generation"))?;
    let mut id = [0; 8];
    getrandom::fill(&mut id).map_err(|e| anyhow!("random key id: {e}"))?;
    let (now, id) = (now_ms(), hex::encode(id));
    eprintln!("key id {id} for {user}, valid {days} days");
    let cert = Cert { key_id: id, user: user.into(), pubkey: key.public_key().as_ref().to_vec(), issued_ms: now, expires_ms: now + days * 86_400_000 }.encode_to_vec();
    Ok(relay::Credential::encode(&cert, root.sign(&cert).as_ref(), pkcs8.as_ref()))
}

// ---------------------------------------------------------------- market data

/// What `push` and `join` change together, so a client's queue starts exactly at the cuts it is told.
struct Live {
    z: Framer,
    /// topic -> seq of its last frame
    heads: HashMap<u16, u32>,
    /// symbol id -> its book and the (ts, recv) of the last change
    books: HashMap<u32, (Book, i64, i64)>,
    clients: Vec<(HashSet<u16>, mpsc::Sender<Arc<Vec<u8>>>)>,
}

struct Hub {
    dir: PathBuf,
    root: Vec<u8>,
    /// higher at every start, so a client can tell a restart from lost frames
    epoch: u32,
    dict: Vec<Symbol>,
    ids: HashMap<(Exchange, Market, Arc<str>), u32>,
    live: Mutex<Live>,
    /// accepted nonces and their ts_ms
    nonces: Mutex<HashMap<Vec<u8>, i64>>,
}

impl Hub {
    fn new(dir: &Path, dict: Vec<Symbol>) -> Result<Hub> {
        let ids = dict.iter().map(|s| {
            let ex = *Exchange::ALL.get(s.ex as usize).context("venue")?;
            Ok(((ex, [Market::Spot, Market::Margin, Market::Perp, Market::Option][s.market as usize], Arc::from(s.symbol.as_str())), s.id))
        }).collect::<Result<_>>()?;
        Ok(Hub {
            dir: dir.into(), root: root(dir)?.public_key().as_ref().to_vec(), epoch: (now_ms() / 1000) as u32, dict, ids, nonces: Mutex::default(),
            live: Mutex::new(Live { z: Framer::new(None)?, heads: HashMap::new(), books: HashMap::new(), clients: vec![] }),
        })
    }

    /// One connector message to every client that wants its topic.
    /// ponytail: one frame per message and one lock for all; collect a topic's records for ~10 ms per frame when a full market comes in
    fn push(&self, m: &Msg) -> Result<()> {
        let (Some(&id), Some(ev)) = (self.ids.get(&(m.ex, m.market, m.symbol.clone())), ev(m)) else { return Ok(()) };
        let topic = topic(&self.dict[id as usize - 1], ev.class());
        let mut g = self.live.lock().unwrap();
        if let Event::Book { snapshot, bids, asks } = &m.ev {
            let b = g.books.entry(id).or_default();
            b.0.apply(*snapshot, bids, asks);
            (b.1, b.2) = (m.ts, m.recv);
        }
        let seq = g.heads.get(&topic).map_or(0, |s| s + 1);
        g.heads.insert(topic, seq);
        let r = Record { ts: m.ts, recv: m.recv, sym: id, ev: Some(ev), ..Default::default() };
        let f = Arc::new(seal(&mut g.z, Header { topic, epoch: self.epoch, seq, first_recv: m.recv, last_recv: m.recv, ..Default::default() }, &[r])?);
        g.clients.retain(|(want, tx)| !want.contains(&topic) || tx.try_send(f.clone()).is_ok());
        Ok(())
    }

    /// The first message of a session (Hello, the current books, ReplayDone) and the queue that goes on from its cuts.
    fn join(&self, req: &Request) -> Result<(Vec<u8>, mpsc::Receiver<Arc<Vec<u8>>>)> {
        let want = if req.live { self.topics(req) } else { HashSet::new() };
        let (tx, rx) = mpsc::channel(QUEUE);
        let mut g = self.live.lock().unwrap();
        let cuts = want.iter().filter_map(|t| Some(p::TopicCut { topic: (*t).into(), epoch: self.epoch, seq: *g.heads.get(t)? })).collect();
        let books: Vec<Record> = g.books.iter().filter(|(id, _)| want.contains(&topic(&self.dict[**id as usize - 1], 1)))
            .map(|(id, (b, ts, recv))| Record { ts: *ts, recv: *recv, sym: *id, ev: Some(book(true, b.bids(), b.asks())), ..Default::default() }).collect();
        let mut out = control(&mut g.z, &[of(Ev::Hello(p::Hello { proto: 2, epoch: self.epoch, dict: self.dict.clone(), ..Default::default() }))])?;
        out.extend(control(&mut g.z, &books)?);
        out.extend(control(&mut g.z, &[of(Ev::ReplayDoneV2(p::ReplayDone { cuts }))])?);
        g.clients.push((want, tx));
        Ok((out, rx))
    }

    /// The topics a Request selects; an empty filter matches everything.
    fn topics(&self, r: &Request) -> HashSet<u16> {
        if !r.topics.is_empty() { return r.topics.iter().map(|t| *t as u16).collect() }
        self.dict.iter().filter(|s| (r.exchanges.is_empty() || r.exchanges.contains(&s.ex)) && (r.markets.is_empty() || r.markets.contains(&s.market))
                && (r.bases.is_empty() || r.bases.iter().any(|b| b.eq_ignore_ascii_case(&s.base))))
            .flat_map(|s| (0..4).filter(|c| r.kinds.is_empty() || r.kinds.iter().any(|k| p::class_of(k) == *c)).map(|c| topic(s, c))).collect()
    }

    fn auth(&self, req: &Request, now: i64) -> Result<()> {
        if now.abs_diff(req.ts_ms) > WINDOW_MS as u64 || req.nonce.len() != 16 { bail!("stale timestamp or bad nonce") }
        UnparsedPublicKey::new(&ED25519, &self.root).verify(&req.cert, &req.cert_sig).map_err(|_| anyhow!("the cert is not signed by this root key"))?;
        let cert = Cert::decode(&req.cert[..])?;
        if cert.key_id != req.key_id || cert.expires_ms <= now { bail!("expired cert, or another key's") }
        let text = relay::signed_text(&req.key_id, req.ts_ms, &req.nonce);
        UnparsedPublicKey::new(&ED25519, &cert.pubkey).verify(text.as_bytes(), &req.sig).map_err(|_| anyhow!("bad signature"))?;
        let revoked = match std::fs::read_to_string(self.dir.join("revoked")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            r => r.context("the revocation list")?,
        };
        if revoked.lines().any(|l| l.trim() == cert.key_id) { bail!("key {} is revoked", cert.key_id) }
        let mut seen = self.nonces.lock().unwrap();
        seen.retain(|_, ts| *ts >= now - WINDOW_MS);
        if seen.insert(req.nonce.clone(), req.ts_ms).is_some() { bail!("nonce used twice") }
        Ok(())
    }
}

/// Every symbol has topics of its own: the bucket is its id.
fn topic(s: &Symbol, class: u8) -> u16 { frame::topic(s.ex as u8, s.market as u8, class, s.id as u8) }

fn of(ev: Ev) -> Record { Record { recv: now_ms(), ev: Some(ev), ..Default::default() } }

fn seal(z: &mut Framer, h: Header, recs: &[Record]) -> Result<Vec<u8>> {
    let mut raw = vec![];
    for r in recs { r.encode_length_delimited(&mut raw)? }
    Ok(z.seal(Header { n: recs.len() as u32, ..h }, &raw)?.bytes)
}

fn control(z: &mut Framer, recs: &[Record]) -> Result<Vec<u8>> {
    seal(z, Header { flags: frame::CONTROL, topic: frame::CONTROL_TOPIC, ..Default::default() }, recs)
}

fn book(snapshot: bool, bids: impl Iterator<Item = (f64, f64)>, asks: impl Iterator<Item = (f64, f64)>) -> Ev {
    let ((bid_px, bid_qty), (ask_px, ask_qty)) = (bids.unzip(), asks.unzip());
    Ev::Book(p::Book { snapshot, bid_px, bid_qty, ask_px, ask_qty, ..Default::default() })
}

/// The inverse of `relay::to_msg` for the kinds this server sends.
fn ev(m: &Msg) -> Option<Ev> {
    Some(match &m.ev {
        Event::Trade { px, qty, side } => {
            let [buyer, seller] = m.by.as_deref().map_or([vec![], vec![]], |b| b.map(|a| a.to_vec()));
            Ev::Trade(p::Trade { px: *px, qty: *qty, buy: *side == Side::Buy, buyer, seller })
        }
        Event::Liquidation { px, qty, side } => Ev::Liq(p::Trade { px: *px, qty: *qty, buy: *side == Side::Buy, ..Default::default() }),
        Event::Book { snapshot, bids, asks } => book(*snapshot, bids.iter().copied(), asks.iter().copied()),
        Event::Bbo { bid, bid_qty, ask, ask_qty } => Ev::Bbo(p::Bbo { bid: *bid, bid_qty: *bid_qty, ask: *ask, ask_qty: *ask_qty }),
        Event::Mark { mark, index, funding, next_funding_ms } => Ev::Mark(p::Mark { mark: *mark, index: *index, funding: *funding, next_funding_ms: *next_funding_ms }),
        Event::OpenInterest { oi, oi_usd } => Ev::Oi(p::OpenInterest { oi: *oi, oi_usd: *oi_usd }),
        _ => return None,
    })
}

// ---------------------------------------------------------------- sockets

/// The WebSocket upgrade; messages from the client are at most 64 KB.
async fn upgrade(mut sock: TcpStream) -> Result<Ws> {
    let (mut head, mut b) = (vec![], [0; 2048]);
    while !head.ends_with(b"\r\n\r\n") {
        let n = sock.read(&mut b).await?;
        if n == 0 || head.len() + n > 8192 { bail!("no upgrade request") }
        head.extend_from_slice(&b[..n]);
    }
    let text = std::str::from_utf8(&head)?;
    let key = text.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key")).context("not a WebSocket upgrade")?.1.trim();
    let accept = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
    let accept = base64::engine::general_purpose::STANDARD.encode(accept);
    sock.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await?;
    Ok(WebSocket::from_stream(sock, Role::Server, Options::default().with_limits(1 << 16, 1 << 16))?)
}

/// A client that takes nothing for 30 s is closed.
async fn send(ws: &mut Ws, f: WsFrame) -> Result<()> { Ok(timeout(Duration::from_secs(30), ws.send(f)).await.context("the client stopped reading")??) }

async fn serve(sock: TcpStream, hub: &Hub) -> Result<()> {
    let (mut ws, req) = timeout(Duration::from_secs(10), async {
        let mut ws = upgrade(sock).await?;
        loop {
            let f = ws.next_frame().await?;
            match f.opcode() {
                OpCode::Binary => break anyhow::Ok((ws, Request::decode(f.payload().as_ref())?)),
                OpCode::Close => bail!("closed before its request"),
                _ => {}
            }
        }
    }).await.context("no request within 10 s")??;
    // a refused client gets no message at all, only the close
    hub.auth(&req, now_ms())?;
    if req.tunnel_mux || !req.tunnel.is_empty() || req.keys { bail!("no tunnel and no key hosting here") }
    let (first, mut rx) = hub.join(&req)?;
    send(&mut ws, WsFrame::binary(first)).await?;
    // history links or a replay were asked for: this server has none, and the ReplayDone said so
    if !req.live { return send(&mut ws, WsFrame::close(yawc::close::CloseCode::Normal, b"")).await }
    loop {
        tokio::select! {
            // reading also answers the client's pings
            f = ws.next_frame() => if f?.opcode() == OpCode::Close { return Ok(()) },
            m = timeout(Duration::from_secs(20), rx.recv()) => match m {
                Err(_) => send(&mut ws, WsFrame::ping(Vec::new())).await?,
                Ok(None) => bail!("the client fell {QUEUE} frames behind"),
                Ok(Some(f)) => {
                    let mut b = f.to_vec();
                    while b.len() < BATCH && let Ok(f) = rx.try_recv() { b.extend_from_slice(&f) }
                    send(&mut ws, WsFrame::binary(b)).await?;
                }
            }
        }
    }
}

async fn listen(l: TcpListener, hub: Arc<Hub>) -> Result<()> {
    let slots = Arc::new(tokio::sync::Semaphore::new(SOCKETS));
    loop {
        let (sock, _) = l.accept().await?;
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let hub = hub.clone();
        tokio::spawn(async move {
            if let Err(e) = serve(sock, &hub).await { eprintln!("[server] {e:#}") }
            drop(slot);
        });
    }
}

async fn run(base: &str, venues: &[&str]) -> Result<()> {
    let mut dict = vec![];
    for v in venues {
        let e = Exchange::parse(v).with_context(|| format!("no venue {v}"))?;
        let at = Exchange::ALL.iter().position(|x| *x == e).context("venue")? as i32;
        for m in [Market::Spot, Market::Perp] {
            match ex::instruments(e, m).await {
                Ok(list) => dict.extend(list.into_iter().filter(|i| i.base.eq_ignore_ascii_case(base)).map(|i| Symbol {
                    ex: at, market: m as i32, symbol: i.symbol.to_string(), base: i.base, quote: i.quote, ct_val: i.ct_val, funding_hours: i.funding_hours.unwrap_or(0), id: 0 })),
                Err(e) => eprintln!("[server] {v} {m:?}: {e:#}"),
            }
        }
    }
    for (i, s) in dict.iter_mut().enumerate() { s.id = i as u32 + 1 }
    // the one symbol per venue and market the app shows, which is also the one `ex::spawn` streams
    let shown = relay::pick(&dict, base);
    dict.retain(|s| shown.contains_key(&s.id));
    for (i, s) in dict.iter_mut().enumerate() { s.id = i as u32 + 1; eprintln!("[server] {:?} {}", Exchange::ALL[s.ex as usize], s.symbol) }
    if dict.is_empty() { bail!("none of these venues lists {base}") }
    let (tx, mut rx) = mpsc::channel(depth::TX_CAP);
    for s in &dict {
        let market = if s.market == Market::Spot as i32 { Market::Spot } else { Market::Perp };
        ex::spawn(Exchange::ALL[s.ex as usize], &Sub { market, base: base.to_uppercase(), quote: "USDT".into() }, tx.clone());
    }
    let hub = Arc::new(Hub::new(Path::new(DIR), dict)?);
    let l = TcpListener::bind(ADDR).await.context(ADDR)?;
    eprintln!("[server] ws://{ADDR}");
    tokio::spawn(listen(l, hub.clone()));
    while let Some(m) = rx.recv().await { hub.push(&m)? }
    bail!("every connector ended")
}

#[tokio::main]
async fn main() -> Result<()> {
    depth::ws::cli_proxy();
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["key", name] => println!("{}", issue(&root(Path::new(DIR))?, name, 365)?),
        ["run", base, ref venues @ ..] if !venues.is_empty() => run(base, venues).await?,
        _ => bail!("usage: server key NAME | server run BASE VENUE..."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(symbol: &str, ts: i64, ev: Event) -> Msg { Msg { ex: Exchange::Binance, market: Market::Perp, symbol: symbol.into(), ts, recv: ts + 5, ev, by: None } }
    fn trade(ts: i64) -> Msg { msg("BTCUSDT", ts, Event::Trade { px: 100.0, qty: 1.0, side: Side::Sell }) }

    /// The app's own relay client against this server: a refused credential gets no byte, a good one gets the book as
    /// it stands, then every live message once and in order; the history request is answered with nothing.
    #[tokio::test]
    async fn the_client_streams_from_it() {
        let dir = std::env::temp_dir().join(format!("depth-example-server-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sym = |id, symbol: &str, base: &str| Symbol { id, ex: 0, market: 2, symbol: symbol.into(), base: base.into(), quote: "USDT".into(), ct_val: 1.0, funding_hours: 8 };
        let hub = Arc::new(Hub::new(&dir, vec![sym(1, "BTCUSDT", "BTC"), sym(2, "ETHUSDT", "ETH")]).unwrap());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = relay::Config { endpoint: format!("ws://{}", l.local_addr().unwrap()) };
        tokio::spawn(listen(l, hub.clone()));
        let new = |days| relay::Credential::parse(&issue(&root(&dir).unwrap(), "test", days).unwrap()).unwrap();
        let cred = new(1);
        let good = || relay::request(&cred, "BTC", &[Market::Perp], &[], None).unwrap();

        let other = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).unwrap().as_ref()).unwrap();
        let foreign = relay::Credential::parse(&issue(&other, "test", 1).unwrap()).unwrap();
        let (used, gone) = (good(), new(1));
        hub.auth(&used, now_ms()).unwrap();
        std::fs::write(dir.join("revoked"), format!("{}\n", gone.key_id)).unwrap();
        let of = |c: &relay::Credential| relay::request(c, "BTC", &[], &[], None).unwrap();
        for bad in [Request { sig: good().sig, ..good() }, Request { ts_ms: now_ms() - WINDOW_MS - 1000, ..good() }, of(&foreign), of(&new(0)), of(&gone), used] {
            let mut ws = relay::connect(&cfg.endpoint).await.unwrap();
            ws.send(WsFrame::binary(bad.encode_to_vec())).await.unwrap();
            let f = timeout(Duration::from_secs(5), ws.next_frame()).await.expect("the server closes at once");
            assert!(f.map_or(true, |f| f.opcode() == OpCode::Close));
        }

        let level = |snapshot, bid: (f64, f64)| Event::Book { snapshot, bids: vec![bid], asks: vec![] };
        for m in [msg("BTCUSDT", 1, level(true, (99.0, 1.0))), msg("BTCUSDT", 2, level(false, (98.0, 2.0))), trade(3)] { hub.push(&m).unwrap() }
        let (tx, mut rx) = mpsc::channel(64);
        let (_hold, target) = tokio::sync::watch::channel(relay::Target { base: "BTC".into(), from_ms: None, tx, rt: tokio::runtime::Handle::current() });
        let status = Arc::new(Mutex::new(relay::Status::default()));
        let (c, st) = (cfg.clone(), status.clone());
        let line = issue(&root(&dir).unwrap(), "test", 1).unwrap();
        tokio::spawn(async move { relay::run(&c, &relay::Credential::parse(&line).unwrap(), &[Market::Perp], &[Exchange::Binance], 0, target, &st, |_, _| vec![]).await });
        let mut next = async || timeout(Duration::from_secs(5), rx.recv()).await.expect("a message").unwrap();
        let first = next().await;
        assert!(matches!(&first.ev, Event::Book { snapshot: true, bids, .. } if *bids == [(99.0, 1.0), (98.0, 2.0)]), "{first:?}");
        hub.push(&msg("ETHUSDT", 4, Event::Trade { px: 1.0, qty: 1.0, side: Side::Buy })).unwrap();
        for m in [msg("BTCUSDT", 5, level(false, (99.0, 0.0))), trade(6), trade(7)] { hub.push(&m).unwrap() }
        let mut got = vec![];
        for _ in 0..3 { let m = next().await; got.push((m.ts, m.recv, m.symbol.to_string(), m.ev.kind())); }
        got.sort();
        assert_eq!(got, [(5, 10, "BTCUSDT".to_string(), "book"), (6, 11, "BTCUSDT".into(), "trade"), (7, 12, "BTCUSDT".into(), "trade")]);
        let s = status.lock().unwrap().clone();
        assert_eq!((s.state, s.seq_gaps, s.server_dropped, s.error), (relay::State::Live, 0, 0, None));
        assert_eq!(s.venues, [(Exchange::Binance, Market::Perp)]);

        let (days, bases) = relay::history_links(&cfg, &cred, "BTC", &[Market::Perp], &[], 0, now_ms()).await.unwrap();
        assert!(days.is_empty() && bases.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
