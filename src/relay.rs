//! Relay mode: one signed `Request` to the user's own Depth core server over a WebSocket (A14: `wss://` through
//! Cloudflare, or `ws://127.0.0.1` on this machine); its frames -> `depth_proto` Records -> `Msg` into the same `Tx`
//! the connectors feed, so `Agg` cannot tell the two apart. The endpoint is the user's (Settings), the credential lives
//! in the Keychain item `relay-credential`; nothing about any server is in this source.
//! History still comes from the venues' REST (`ex::history`) until the server serves it. A26: a session outlives a
//! base switch: the engine sends the new `Target` down a `watch`, the session resubscribes on its socket (an unsigned
//! filter-only Request), the server answers `Resubscribed`, the new topics' handoff and `ReplayDone`; a server without
//! `Hello.resub` gets today's reconnect instead.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use depth_proto::frame::{self, Header, Unframer};
use depth_proto::{Ev, Record, Request};
use futures_util::SinkExt;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use yawc::{Options, WebSocket, frame::{Frame as WsFrame, OpCode}};

use crate::{Event, Exchange, LsKind, Market, Msg, Side, Tx};

/// Keychain item of the credential `depth-core-server key issue` prints (A14).
pub const CREDENTIAL_ITEM: &str = "relay-credential";

/// What Settings holds: `wss://host[/path]` (a bare host means wss://) or `ws://127.0.0.1:port` (this machine only).
#[derive(Clone, Debug, PartialEq)]
pub struct Config { pub endpoint: String }

static CONFIG: Mutex<Option<Config>> = Mutex::new(None);
/// Relay mode on (Some) or off; read by the engine at its next start.
pub fn set(c: Option<Config>) { *CONFIG.lock().unwrap() = c }
pub fn config() -> Option<Config> { CONFIG.lock().unwrap().clone() }

/// The credential from the Keychain (spawns `security` on macOS: call it off the UI thread).
pub fn credential() -> Option<Credential> {
    // read once: every history load asks, and a Keychain read blocks its thread (two dozen at a base switch held the
    // one-thread history runtime for 10 s, 2026-11-04); `set_credential` replaces it
    let mut g = CRED.lock().unwrap();
    if g.is_none() { *g = crate::sys::secret_get(CREDENTIAL_ITEM) }
    g.as_deref().and_then(|s| Credential::parse(s).ok())
}
static CRED: Mutex<Option<String>> = Mutex::new(None);

/// Stores the credential in the Keychain and in `credential`'s copy.
pub fn set_credential(s: &str) -> Result<()> {
    crate::sys::secret_set(CREDENTIAL_ITEM, s)?;
    *CRED.lock().unwrap() = Some(s.to_string());
    Ok(())
}

/// A user key (A14): the encoded `Cert` the operator's root key signed, that signature, and the user's own Ed25519
/// key (PKCS#8). One paste-able line: `<cert>.<cert_sig>.<pkcs8>`, each base64url without padding.
pub struct Credential { pub key_id: String, pub user: String, pub expires_ms: i64, cert: Vec<u8>, cert_sig: Vec<u8>, key: Ed25519KeyPair }

impl Credential {
    pub fn encode(cert: &[u8], cert_sig: &[u8], pkcs8: &[u8]) -> String { [cert, cert_sig, pkcs8].map(|b| B64.encode(b)).join(".") }

    /// Shape, and the key being the cert's own (a paste error); only the server can check the root signature.
    pub fn parse(s: &str) -> Result<Credential> {
        let parts = s.trim().split('.').map(|p| B64.decode(p)).collect::<Result<Vec<_>, _>>().map_err(|_| anyhow!("the credential is not base64url"))?;
        let [cert, cert_sig, pkcs8] = <[Vec<u8>; 3]>::try_from(parts).map_err(|_| anyhow!("the credential has three parts"))?;
        let c = depth_proto::Cert::decode(&cert[..]).map_err(|_| anyhow!("the credential's cert does not decode"))?;
        let key = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| anyhow!("the credential's key is not an Ed25519 PKCS#8 key"))?;
        if key.public_key().as_ref() != c.pubkey.as_slice() { bail!("the credential's key is not its cert's") }
        Ok(Credential { key_id: c.key_id, user: c.user, expires_ms: c.expires_ms, cert, cert_sig, key })
    }

    /// Ed25519(user key, `signed_text`): what the server checks against the cert's pubkey.
    pub fn sign(&self, ts_ms: i64, nonce: &[u8]) -> Vec<u8> { self.key.sign(signed_text(&self.key_id, ts_ms, nonce).as_bytes()).as_ref().to_vec() }
}

/// The bytes a Request signs (A10 text, A14 Ed25519): "<key_id>\n<ts_ms>\n<hex(nonce)>".
pub fn signed_text(key_id: &str, ts_ms: i64, nonce: &[u8]) -> String { format!("{key_id}\n{ts_ms}\n{}", hex::encode(nonce)) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State { #[default] Off, Connecting, Replaying, Live, Failed }

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: State,
    /// (venue, market) the server streams for this base, from its Hello
    pub venues: Vec<(Exchange, Market)>,
    pub frames: u64,
    pub bytes: u64,
    /// Msgs handed to the Tx (records of other symbols in the same topics are skipped)
    pub records: u64,
    /// data frames before ReplayDone
    pub replayed: u64,
    /// frames missing in a topic's (epoch, seq) order (the session ends at the first)
    pub seq_gaps: u64,
    /// frames the server dropped because this client read too slowly (CONTROL Gap; the session ends)
    pub server_dropped: u64,
    /// WebSocket messages (each a batch of whole frames)
    pub messages: u64,
    pub epoch: u32,
    pub error: Option<String>,
    /// A26: the server takes resubscribes on the socket (Hello.resub)
    pub resub: bool,
    /// A26: base switches done on open sockets
    pub switches: u64,
    /// A29: the server's latest market snapshot per (venue, market) it streams: (local ms received, rows with their
    /// names from the Hello dictionary). The picker (`all_tickers`) and the Hunter scanner read these instead of REST.
    pub tickers: HashMap<(Exchange, Market), (i64, Vec<ServerTicker>)>,
    /// A40: the server's latest Earn scan (local ms received), asked for on the first session of a `run`
    pub earn: Option<(i64, depth_proto::Earn)>,
    /// A41: the server's X25519 key from its Hello (empty: an older server, no key hosting)
    pub seal_pub: Vec<u8>,
    /// A41: KeyAcks of a keys socket, in order
    pub key_acks: Vec<depth_proto::KeyAck>,
}

/// A29: one `Tickers` row with its symbol resolved.
#[derive(Clone, Debug)]
pub struct ServerTicker { pub symbol: Arc<str>, pub base: Arc<str>, pub quote: Arc<str>, pub row: depth_proto::TickerRow }

/// A26: what a running `run` streams and where it delivers; the engine sends a new one on a base switch (its `tx` and
/// `rt` are the new engine's: the direct connectors of what the relay lacks spawn there and die with it), and every
/// session resubscribes on its socket instead of reconnecting.
#[derive(Clone, Debug)]
pub struct Target { pub base: String, pub from_ms: Option<i64>, pub tx: Tx, pub rt: tokio::runtime::Handle }

impl Status {
    /// Adds one decode step's counts (`d` starts at default per step): sessions decode on their own threads, each
    /// locks the shared status once per message, never while decoding.
    fn merge(&mut self, d: &Status) {
        (self.frames, self.bytes, self.records, self.messages) = (self.frames + d.frames, self.bytes + d.bytes, self.records + d.records, self.messages + d.messages);
        (self.replayed, self.seq_gaps, self.server_dropped) = (self.replayed + d.replayed, self.seq_gaps + d.seq_gaps, self.server_dropped + d.server_dropped);
        if matches!(d.state, State::Replaying | State::Live) && self.state != State::Live { self.state = d.state }
        if d.epoch > 0 { self.epoch = d.epoch }
        self.resub |= d.resub;
        self.venues.extend(&d.venues);
        self.venues.sort_by_key(|(e, m)| (*e, *m as u8));
        self.venues.dedup();
    }
}

/// A signed request for `base` on these venues and markets: live, after a replay from `from_ms` when given.
pub fn request(cred: &Credential, base: &str, markets: &[Market], exchanges: &[Exchange], from_ms: Option<i64>) -> Result<Request> {
    let mut nonce = vec![0; 16];
    getrandom::fill(&mut nonce).map_err(|e| anyhow!("random nonce: {e}"))?;
    let ts_ms = crate::now_ms();
    Ok(Request {
        exchanges: exchanges.iter().filter_map(|e| Exchange::ALL.iter().position(|x| x == e)).map(|i| i as i32).collect(),
        markets: markets.iter().map(|m| *m as i32).collect(),
        bases: bases(base), from_ms, live: true,
        sig: cred.sign(ts_ms, &nonce), key_id: cred.key_id.clone(), cert: cred.cert.clone(), cert_sig: cred.cert_sig.clone(), ts_ms, nonce,
        ..Default::default()
    })
}

/// base "*" (or empty): the full market of the request's venues and markets.
fn bases(base: &str) -> Vec<String> { if base.is_empty() || base == "*" { vec![] } else { vec![base.to_uppercase()] } }

/// A26: the unsigned resubscribe riding an authenticated socket: `req`'s venues and markets, the target's base and replay.
fn resubscribe(req: &Request, t: &Target) -> Request {
    Request { exchanges: req.exchanges.clone(), markets: req.markets.clone(), bases: bases(&t.base), from_ms: t.from_ms, live: true, ..Default::default() }
}

/// A13: the links of the server's built history days of `base` (symbol-days starting in [from, to)) on these venues
/// and markets, the symbol each (venue, market) streams, and (A15) the base-days (market, day, url): a Request without
/// live data or replay, read up to its ReplayDone. A34: the socket stays open (the server answers more links requests
/// on it until 60 s idle), so a fetch after the first costs one round trip, not a WebSocket to the edge (2.5 s from a
/// far one, 2026-11-04); a socket that failed or was closed is replaced once.
#[allow(clippy::type_complexity)]
pub async fn history_links(cfg: &Config, cred: &Credential, base: &str, markets: &[Market], exchanges: &[Exchange], from: i64, to: i64)
    -> Result<(Vec<(Exchange, Market, Arc<str>, i64, String)>, Vec<(Market, i64, String)>)> {
    // two sockets: a base's past days and its today ask at once (one socket queued the second behind the first: 3.45 s
    // for links that take about 1, 2026-11-04)
    type Links = tokio::sync::Mutex<Option<(yawc::TcpWebSocket, Decoder)>>;
    static LINKS: [Links; 2] = [Links::const_new(None), Links::const_new(None)];
    let mut g = tokio::select! { g = LINKS[0].lock() => g, g = LINKS[1].lock() => g };
    for fresh in [g.is_none(), true] {
        let r = async {
            let req = Request { live: false, files_from_ms: Some(from), files_to_ms: Some(to), ..request(cred, base, markets, exchanges, None)? };
            if fresh {
                let mut ws = connect(&endpoint(&cfg.endpoint)?).await?;
                ws.send(WsFrame::binary(req.encode_to_vec())).await?;
                *g = Some((ws, Decoder::new(&req)?));
            } else if let Some((ws, _)) = g.as_mut() {
                // unsigned on the open socket: auth was per socket
                let sub = Request { exchanges: req.exchanges.clone(), markets: req.markets.clone(), bases: req.bases.clone(), files_from_ms: req.files_from_ms, files_to_ms: req.files_to_ms, ..Default::default() };
                ws.send(WsFrame::binary(sub.encode_to_vec())).await?;
            }
            let (ws, dec) = g.as_mut().ok_or_else(|| anyhow!("no links socket"))?;
            let mut st = Status::default();
            (dec.want, dec.live) = ((req.exchanges.clone(), req.markets.clone()), false);
            dec.files.clear();
            dec.base_files.clear();
            if !fresh { dec.switch(base, &mut st) }
            let mut out = vec![];
            while st.state != State::Live {
                match tokio::time::timeout(Duration::from_secs(20), ws.next_frame()).await {
                    Ok(Ok(f)) if f.opcode() == OpCode::Binary => dec.feed(&f.into_payload(), &mut out, &mut st)?,
                    Ok(Ok(f)) if f.opcode() != OpCode::Close => {}
                    Ok(_) => bail!("the server closed before its ReplayDone"),
                    Err(_) => bail!("no history links within 20 s"),
                }
            }
            anyhow::Ok((std::mem::take(&mut dec.files), std::mem::take(&mut dec.base_files)))
        }.await;
        match r {
            Ok(x) => return Ok(x),
            Err(e) if fresh => { *g = None; return Err(e) }
            Err(_) => *g = None,
        }
    }
    unreachable!("the second try is always fresh")
}

/// The recorded heatmap minutes of `base` since `from` (ms), replayed from the server's store on a socket of their
/// own (no live data), read up to its ReplayDone. Fills the minutes between the last build of today's files and this
/// start, which neither held (a hole of 10-15 minutes in the heatmap after every start, 2026-11-11).
pub async fn replay_heat(cfg: &Config, cred: &Credential, base: &str, markets: &[Market], exchanges: &[Exchange], from: i64) -> Result<Vec<Msg>> {
    let req = Request { live: false, kinds: vec!["heat".into()], from_ms: Some(from), ..request(cred, base, markets, exchanges, None)? };
    let mut ws = connect(&endpoint(&cfg.endpoint)?).await?;
    ws.send(WsFrame::binary(req.encode_to_vec())).await?;
    let mut dec = Decoder::new(&req)?;
    dec.live = false;
    let (mut st, mut out) = (Status::default(), vec![]);
    while st.state != State::Live {
        match tokio::time::timeout(Duration::from_secs(20), ws.next_frame()).await {
            Ok(Ok(f)) if f.opcode() == OpCode::Binary => dec.feed(&f.into_payload(), &mut out, &mut st)?,
            Ok(Ok(f)) if f.opcode() != OpCode::Close => {}
            Ok(_) => bail!("the server closed before its ReplayDone"),
            Err(_) => bail!("no heat replay within 20 s"),
        }
    }
    out.retain(|m| matches!(m.ev, crate::Event::Heat { .. }));
    Ok(out)
}

/// A20: a signed Request opening a byte tunnel to `to` ("host:443"), nothing else asked.
pub fn tunnel_request(cred: &Credential, to: &str) -> Result<Request> {
    Ok(Request { tunnel: to.into(), live: false, bases: vec![], ..request(cred, "", &[], &[], None)? })
}

/// A20 mux: a signed Request making the session a mux of tunnel streams (`tunnel::Pool`), nothing else asked.
pub fn mux_request(cred: &Credential) -> Result<Request> {
    Ok(Request { tunnel_mux: true, live: false, bases: vec![], ..request(cred, "", &[], &[], None)? })
}

// ---------------------------------------------------------------- A41: hosted venue keys

/// Domain separation of the sealing key derivation.
const SEAL_LABEL: &[u8] = b"depth A41 key seal v1";

/// The sealing key and nonce of one message: SHA-256(label | shared | ephemeral public | server public); the key is
/// used once (a fresh ephemeral key per message), so the nonce can be fixed.
fn seal_key_of(shared: &[u8], eph: &[u8], server: &[u8]) -> aws_lc_rs::aead::LessSafeKey {
    let mut c = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    for part in [SEAL_LABEL, shared, eph, server] { c.update(part) }
    let k = c.finish();
    aws_lc_rs::aead::LessSafeKey::new(aws_lc_rs::aead::UnboundKey::new(&aws_lc_rs::aead::CHACHA20_POLY1305, k.as_ref()).expect("32-byte key"))
}

/// A venue key sealed to the core server's X25519 key (`Hello.seal_pub`): ephemeral public key (32) | ChaCha20-Poly1305
/// of the key as JSON. Only the server's private key opens it; Cloudflare, which ends the TLS, sees ciphertext.
pub fn seal_key(server_pub: &[u8], k: &crate::trade::Keys) -> Result<Vec<u8>> {
    use aws_lc_rs::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
    if server_pub.len() != 32 { bail!("the server sent no sealing key (an older server: no key hosting)") }
    let rng = aws_lc_rs::rand::SystemRandom::new();
    let eph = EphemeralPrivateKey::generate(&X25519, &rng).map_err(|_| anyhow!("ephemeral key"))?;
    let eph_pub = eph.compute_public_key().map_err(|_| anyhow!("ephemeral public key"))?.as_ref().to_vec();
    let key = agree_ephemeral(eph, UnparsedPublicKey::new(&X25519, server_pub), anyhow!("key agreement"), |shared| Ok(seal_key_of(shared, &eph_pub, server_pub)))?;
    let mut buf = serde_json::json!({"key": k.key, "secret": k.secret, "extra": k.extra}).to_string().into_bytes();
    key.seal_in_place_append_tag(aws_lc_rs::aead::Nonce::assume_unique_for_key([0; 12]), aws_lc_rs::aead::Aad::from(eph_pub.as_slice()), &mut buf)
        .map_err(|_| anyhow!("seal"))?;
    Ok([eph_pub, buf].concat())
}

/// A new X25519 key pair for the server: (private key, public key), 32 bytes each.
pub fn new_seal_key() -> Result<(Vec<u8>, Vec<u8>)> {
    use aws_lc_rs::agreement::{PrivateKey, X25519};
    use aws_lc_rs::encoding::{AsBigEndian, Curve25519SeedBin};
    let sk = PrivateKey::generate(&X25519).map_err(|_| anyhow!("X25519 key"))?;
    let seed: Curve25519SeedBin = sk.as_be_bytes().map_err(|_| anyhow!("X25519 key bytes"))?;
    Ok((seed.as_ref().to_vec(), sk.compute_public_key().map_err(|_| anyhow!("X25519 public key"))?.as_ref().to_vec()))
}

/// The public half of a server private key from `new_seal_key`.
pub fn seal_public(secret: &[u8]) -> Result<Vec<u8>> {
    use aws_lc_rs::agreement::{PrivateKey, X25519};
    let sk = PrivateKey::from_private_key(&X25519, secret).map_err(|_| anyhow!("bad server key"))?;
    Ok(sk.compute_public_key().map_err(|_| anyhow!("X25519 public key"))?.as_ref().to_vec())
}

/// The server side of `seal_key`: `secret` = its X25519 private key (32 bytes), `public` = the key it published.
pub fn open_key(secret: &[u8], public: &[u8], sealed: &[u8]) -> Result<crate::trade::Keys> {
    use aws_lc_rs::agreement::{agree, PrivateKey, UnparsedPublicKey, X25519};
    if sealed.len() < 32 + 16 { bail!("sealed key too short") }
    let (eph, ct) = sealed.split_at(32);
    let sk = PrivateKey::from_private_key(&X25519, secret).map_err(|_| anyhow!("bad server key"))?;
    let key = agree(&sk, UnparsedPublicKey::new(&X25519, eph), anyhow!("key agreement"), |shared| Ok(seal_key_of(shared, eph, public)))?;
    let mut buf = ct.to_vec();
    let pt = key.open_in_place(aws_lc_rs::aead::Nonce::assume_unique_for_key([0; 12]), aws_lc_rs::aead::Aad::from(eph), &mut buf)
        .map_err(|_| anyhow!("the sealed key does not open (sealed to another server key?)"))?;
    let v: serde_json::Value = serde_json::from_slice(pt).context("sealed key: not JSON")?;
    let s = |f: &str| v[f].as_str().map(String::from);
    Ok(crate::trade::Keys { key: s("key").context("no key")?, secret: s("secret").context("no secret")?, extra: s("extra"), demo: false })
}

/// A41: a keys socket. `ops` = (venue, Some(key) to host / None to delete); empty = only list. Returns the venues the
/// server holds keys of (after the ops) and one KeyAck per op, in order. The keys are sealed to the server's Hello key.
pub async fn keys(cfg: &Config, cred: &Credential, ops: &[(Exchange, Option<crate::trade::Keys>)]) -> Result<(Vec<Exchange>, Vec<depth_proto::KeyAck>)> {
    let req = Request { keys: true, live: false, bases: vec![], ..request(cred, "", &[], &[], None)? };
    let mut ws = connect(&endpoint(&cfg.endpoint)?).await?;
    ws.send(WsFrame::binary(req.encode_to_vec())).await?;
    let mut dec = Decoder::new(&req)?;
    let (mut st, mut out) = (Status::default(), vec![]);
    let ex_id = |e: Exchange| Exchange::ALL.iter().position(|x| *x == e).unwrap_or(0) as i32;
    let mut read = async |ws: &mut yawc::TcpWebSocket, st: &mut Status, n: usize| -> Result<()> {
        while st.key_acks.len() < n {
            match tokio::time::timeout(Duration::from_secs(20), ws.next_frame()).await {
                Ok(Ok(f)) if f.opcode() == OpCode::Binary => dec.feed(&f.into_payload(), &mut out, st)?,
                Ok(Ok(f)) if f.opcode() != OpCode::Close => {}
                Ok(_) => bail!("the server closed the keys socket (credential refused, clock off, or an older server)"),
                Err(_) => bail!("no answer from the server within 20 s"),
            }
        }
        Ok(())
    };
    read(&mut ws, &mut st, 1).await?;
    for (i, (e, k)) in ops.iter().enumerate() {
        let sealed = match k { Some(k) => seal_key(&st.seal_pub, k)?, None => vec![] };
        let put = Request { key_put: Some(depth_proto::KeyPut { venue: ex_id(*e), sealed }), ..Default::default() };
        ws.send(WsFrame::binary(put.encode_to_vec())).await?;
        read(&mut ws, &mut st, i + 2).await?;
    }
    let _ = ws.send(WsFrame::close(yawc::close::CloseCode::Normal, b"")).await;
    let last = st.key_acks.last().map(|a| a.hosted.clone()).unwrap_or_default();
    let hosted = last.iter().filter_map(|i| Exchange::ALL.get(*i as usize).copied()).collect();
    Ok((hosted, st.key_acks.split_off(1)))
}

/// `wss://host[:port][/path]` or a bare host (TLS, Cloudflare in front of the server); `ws://ip:port` = plaintext,
/// refused unless loopback (a local server or a test).
pub fn endpoint(s: &str) -> Result<String> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("ws://") {
        let a: SocketAddr = rest.split('/').next().unwrap_or_default().parse().with_context(|| format!("{s}: ws:// takes ip:port"))?;
        if !a.ip().is_loopback() { bail!("plaintext only to this machine (ws://127.0.0.1:port); a remote server takes wss://host") }
        return Ok(s.into());
    }
    let host = s.strip_prefix("wss://").unwrap_or(s);
    if host.is_empty() || host.contains("://") || host.starts_with('/') || host.starts_with(':') { bail!("the endpoint is wss://host") }
    Ok(format!("wss://{host}"))
}

/// The largest message the server sends: it batches whole frames, and a frame is at most `frame::MAX_BODY`.
const MAX_MESSAGE: usize = 2 * frame::MAX_BODY as usize;

/// The WebSocket (TLS against the public web roots for wss://), 10 s; no compression (frames are zstd already).
/// ponytail: direct, never through Settings > Proxy; yawc's `with_proxy` (SOCKS5) when a user's network needs it
pub async fn connect(endpoint: &str) -> Result<yawc::TcpWebSocket> {
    let opts = Options::default().with_no_delay().with_limits(MAX_MESSAGE, MAX_MESSAGE);
    let b = WebSocket::connect(endpoint.parse().with_context(|| format!("{endpoint}: not a URL"))?).with_options(opts);
    tokio::time::timeout(Duration::from_secs(10), b).await.context("connect timed out")?.context("WebSocket")
}

pub(crate) const MARKETS: [Market; 4] = [Market::Spot, Market::Margin, Market::Perp, Market::Option];

/// The quotes direct mode maps `BASE/USDT` to (CLAUDE.md quote mapping), best first.
fn quotes(ex: Exchange) -> &'static [&'static str] {
    match ex {
        Exchange::Coinbase | Exchange::Kraken | Exchange::Bitstamp => &["USD", "USDT", "USDC"],
        Exchange::Hyperliquid | Exchange::Lighter => &["USDC", "USD", "USDT"],
        _ => &["USDT", "USD", "USDC"],
    }
}

/// One symbol per (venue, market) for `base`, the one direct mode streams: by quote preference, then the shortest
/// name. ponytail: a name heuristic (BTC over a HIP-3 "xyz:BTC"; scaled "1000X" contracts are not mapped); the
/// connectors' own per-base symbol choice as a function when the two disagree
pub fn pick(dict: &[depth_proto::Symbol], base: &str) -> HashMap<u32, (Exchange, Market, Arc<str>)> {
    let mut best: HashMap<(Exchange, Market), (usize, usize, &depth_proto::Symbol)> = HashMap::new();
    for s in dict.iter().filter(|s| s.base.eq_ignore_ascii_case(base)) {
        let (Some(&ex), Some(&m)) = (Exchange::ALL.get(s.ex as usize), MARKETS.get(s.market as usize)) else { continue };
        let Some(q) = quotes(ex).iter().position(|q| s.quote.eq_ignore_ascii_case(q)) else { continue };
        let rank = (q, s.symbol.len(), s);
        best.entry((ex, m)).and_modify(|b| if (rank.0, rank.1) < (b.0, b.1) { *b = rank }).or_insert(rank);
    }
    best.into_iter().map(|((ex, m), (_, _, s))| (s.id, (ex, m, Arc::from(s.symbol.as_str())))).collect()
}

fn side(buy: bool) -> Side { if buy { Side::Buy } else { Side::Sell } }
fn pairs(px: &[f64], qty: &[f64]) -> Vec<(f64, f64)> { px.iter().copied().zip(qty.iter().copied()).collect() }
fn resting(v: &[depth_proto::Resting]) -> Vec<crate::l3::Resting> {
    v.iter().map(|r| crate::l3::Resting { id: r.id, px: r.px, qty: r.qty, initial: r.initial, seq: r.seq }).collect()
}

/// The inverse of the server's `convert::ev`: a market record -> `Msg`, plus the server's own series of the symbol
/// (A5 Bar, A15 Flow / Heat / Liqs / Algo, HIST Funding: `Agg` takes a closed minute's record over its own sum).
/// None for the dictionary, control, and what the app has no view for: Micro (no spread / depth pane); the per-base
/// records go through `to_base_msg`.
pub fn to_msg(r: &Record, ex: Exchange, market: Market, symbol: &Arc<str>) -> Option<Msg> {
    let ev = match r.ev.as_ref()? {
        Ev::Trade(t) => Event::Trade { px: t.px, qty: t.qty, side: side(t.buy) },
        Ev::Liq(t) => Event::Liquidation { px: t.px, qty: t.qty, side: side(t.buy) },
        Ev::Book(b) => Event::Book { snapshot: b.snapshot, bids: pairs(&b.bid_px, &b.bid_qty), asks: pairs(&b.ask_px, &b.ask_qty) },
        Ev::Counts(b) => {
            let n = |px: &[f64], q: &[f64], n: &[u32]| px.iter().zip(q).zip(n).map(|((p, q), n)| (*p, *q, *n)).collect();
            Event::Counts { snapshot: b.snapshot, bids: n(&b.bid_px, &b.bid_qty, &b.bid_n), asks: n(&b.ask_px, &b.ask_qty, &b.ask_n) }
        }
        Ev::Bbo(b) => Event::Bbo { bid: b.bid, bid_qty: b.bid_qty, ask: b.ask, ask_qty: b.ask_qty },
        Ev::Mark(m) => Event::Mark { mark: m.mark, index: m.index, funding: m.funding, next_funding_ms: m.next_funding_ms },
        Ev::Forward(f) => Event::Forward { px: f.px },
        Ev::Oi(o) => Event::OpenInterest { oi: o.oi, oi_usd: o.oi_usd },
        Ev::Ls(l) => Event::LongShort {
            kind: [LsKind::Accounts, LsKind::TopAccounts, LsKind::TopPositions, LsKind::TakerVolume].get(l.kind as usize).copied()?,
            ratio: l.ratio, long_pct: l.long_pct,
        },
        Ev::Greeks(g) => Event::Greeks { mark_iv: g.mark_iv, bid_iv: g.bid_iv, ask_iv: g.ask_iv, delta: g.delta, gamma: g.gamma, vega: g.vega, theta: g.theta },
        Ev::Optinfo(o) => Event::OptionInfo { underlying: o.underlying.clone(), expiry_ms: o.expiry_ms, strike: o.strike, call: o.call },
        Ev::Borrow(b) => Event::BorrowRate { asset: b.asset.clone(), apr: b.apr },
        Ev::Orders(o) => Event::Orders { bids: resting(&o.bids), asks: resting(&o.asks) },
        Ev::Orderfill(f) => Event::OrderFill { id: f.id, qty: f.qty },
        Ev::Flow(f) => Event::Flow { flow: crate::agg::Flow { add_bid: f.add_bid, add_ask: f.add_ask, rm_bid: f.rm_bid, rm_ask: f.rm_ask, ofi: f.ofi } },
        Ev::Heat(h) => Event::Heat { bin: h.bin, lo: h.lo, qty: h.qty.clone() },
        Ev::Bar(b) => Event::Bar { o: b.o, h: b.h, l: b.l, c: b.c, vol: b.vol, buy: b.buy_vol },
        Ev::Funding(f) => Event::FundingSettled { rate: f.rate },
        Ev::Liqs(l) => Event::Liqs { ts: l.ts.clone(), px: l.px.clone(), qty: l.qty.clone(), buy: l.buy.clone() },
        Ev::Algo(a) => Event::Algo(algo_hist(a)),
        Ev::Ticker(t) => Event::Ticker { last: t.last, open24h: t.open24h, high: t.high, low: t.low, vol: t.vol, quote_vol: t.quote_vol },
        Ev::Dict(_) | Ev::File(_) | Ev::Opt(_) | Ev::Agg(_) | Ev::Signal(_) | Ev::Micro(_) | Ev::Pairs(_) | Ev::Term(_) | Ev::Surface(_) | Ev::Cal(_) | Ev::Hello(_) | Ev::ReplayDone(_) | Ev::ReplayDoneV2(_) | Ev::Gap(_) | Ev::Resub(_) | Ev::Tickers(_) | Ev::Earn(_) | Ev::KeyAck(_) => return None,
    };
    let by = match &r.ev {
        Some(Ev::Trade(t)) => t.buyer.as_slice().try_into().ok().zip(t.seller.as_slice().try_into().ok()).map(|(b, s)| Box::new([b, s])),
        _ => None,
    };
    Some(Msg { ex, market, symbol: symbol.clone(), ts: r.ts, recv: r.recv, ev, by })
}

pub fn algo_hist(a: &depth_proto::Algo) -> crate::algoscan::AlgoHist {
    crate::algoscan::AlgoHist { clip: a.clip, buy: a.buy, px: a.px, qty: a.qty, count: a.count, period_ms: a.period_ms, shown_max: a.shown_max, first: a.first, last: a.last }
}

/// A per-base record (sym 0, `Record.base`) of the request's base -> `Msg` with the base as symbol and a placeholder
/// venue (`Event::per_base`): the option stats and signals the app shows. None for Agg (the app's composite bars are
/// rebuilt from the venue bars these same sessions carry), Pairs / Term / Surface (no pane draws them) and Cal (the
/// app runs no `signals::Engine`; the server's fired `Signal`s are what it would produce).
pub fn to_base_msg(r: &Record, market: Market) -> Option<Msg> {
    let ev = match r.ev.as_ref()? {
        Ev::Opt(o) => Event::OptStat { iv30: o.iv30, rr25: o.rr25 },
        Ev::Signal(s) => Event::Signal { kind: s.kind.clone(), severity: s.severity as u8, dir: s.dir as i8, title: s.title.clone(), detail: s.detail.clone() },
        _ => return None,
    };
    Some(Msg { ex: Exchange::ALL[0], market, symbol: Arc::from(r.base.as_str()), ts: r.ts, recv: r.recv, ev, by: None })
}

/// Frame bytes in, Msgs and status out (no socket, so tests feed it sealed frames).
pub struct Decoder {
    z: Unframer,
    buf: Vec<u8>,
    base: String,
    /// the request's venues / markets (proto indices; empty = all): Hello's dictionary covers the whole server
    want: (Vec<i32>, Vec<i32>),
    /// the Hello's whole dictionary, kept for the next base (A26: `switch` picks from it without a round trip)
    all: Vec<depth_proto::Symbol>,
    /// id -> index in `all` (A29: Tickers rows name ids of every symbol, not just the picked base's)
    by_id: HashMap<u32, usize>,
    /// id -> the picked symbol of its (venue, market); every other id of a topic is skipped
    dict: HashMap<u32, (Exchange, Market, Arc<str>)>,
    /// last (epoch, seq) per topic
    last: HashMap<u16, (u32, u32)>,
    live: bool,
    /// A13: the HistoryFile links of picked symbols (a request with files_from_ms): (venue, market, symbol, day, url)
    pub files: Vec<(Exchange, Market, Arc<str>, i64, String)>,
    /// A15: the base-day links (`history/base/...`, sym 0, Record.market): (market, day, url)
    pub base_files: Vec<(Market, i64, String)>,
}

impl Decoder {
    pub fn new(req: &Request) -> Result<Decoder> {
        let base = req.bases.first().cloned().unwrap_or_default().to_uppercase();
        Ok(Decoder { z: Unframer::new()?, buf: vec![], base, want: (req.exchanges.clone(), req.markets.clone()), all: vec![], by_id: HashMap::new(), dict: HashMap::new(), last: HashMap::new(), live: false, files: vec![], base_files: vec![] })
    }

    /// The ids this decoder resolves: full market (base "" or "*"): every id of the request's venues / markets; else the
    /// one symbol per (venue, market) direct mode streams. `st.venues` = their (venue, market)s.
    fn pick_all(&mut self, st: &mut Status) {
        let (ex, mk) = &self.want;
        self.dict = if self.base.is_empty() || self.base == "*" {
            self.all.iter().filter_map(|s| Some((s.id, (*Exchange::ALL.get(s.ex as usize)?, *MARKETS.get(s.market as usize)?, Arc::from(s.symbol.as_str()))))).collect()
        } else { pick(&self.all, &self.base) };
        self.dict.retain(|_, (e, m, _)| {
            let e = Exchange::ALL.iter().position(|x| x == e).unwrap_or(0) as i32;
            (ex.is_empty() || ex.contains(&e)) && (mk.is_empty() || mk.contains(&(*m as i32)))
        });
        st.venues = self.dict.values().map(|(e, m, _)| (*e, *m)).collect();
        st.venues.sort_by_key(|(e, m)| (*e, *m as u8));
        st.venues.dedup();
    }

    /// A26: the next base, picked from the Hello's dictionary. Records of the old base stop here at once (a frame of a
    /// shared topic may carry both); the seq state changes only where the server's `Resubscribed` says so.
    pub fn switch(&mut self, base: &str, st: &mut Status) {
        self.base = base.to_uppercase();
        self.pick_all(st);
    }

    /// Every complete frame of what was buffered plus `bytes` is CRC-checked, decompressed and its records resolved.
    /// A message of whole frames (what the server sends) is decoded in place, never copied.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<Msg>, st: &mut Status) -> Result<()> {
        if self.buf.is_empty() {
            let used = self.frames(bytes, out, st)?;
            self.buf.extend_from_slice(&bytes[used..]);
        } else {
            let mut b = std::mem::take(&mut self.buf);
            b.extend_from_slice(bytes);
            let used = self.frames(&b, out, st)?;
            b.drain(..used);
            self.buf = b;
        }
        Ok(())
    }

    /// The bytes of `b` its whole frames take.
    fn frames(&mut self, b: &[u8], out: &mut Vec<Msg>, st: &mut Status) -> Result<usize> {
        let mut at = 0;
        while let Some(h) = Header::decode(&b[at..]) {
            if h.zlen > frame::MAX_BODY { bail!("frame of {} bytes", h.zlen) }
            let end = at + frame::HEADER + h.zlen as usize;
            if b.len() < end { break }
            let h = frame::check(&b[at..end]).context("frame CRC")?;
            let raw = self.z.body(&h, &b[at + frame::HEADER..end])?;
            (st.frames, st.bytes) = (st.frames + 1, st.bytes + (end - at) as u64);
            if h.flags & frame::CONTROL == 0 {
                if !self.live { st.replayed += 1 }
                // a topic runs (epoch, seq), (epoch, seq + 1), ...; a restart starts a higher epoch at 0
                if let Some((e, s)) = self.last.insert(h.topic, h.pos()) && !(h.epoch == e && h.seq == s + 1 || h.epoch > e && h.seq == 0) {
                    st.seq_gaps += 1;
                    bail!("topic {:#06x} jumped from {e}/{s} to {}/{}: frames lost, books would go wrong", h.topic, h.epoch, h.seq);
                }
            }
            for r in frame::records(&raw) { self.record(Record::decode(r)?, out, st)? }
            at = end;
        }
        if b.len() - at >= frame::HEADER && Header::decode(&b[at..]).is_none() { bail!("not a Depth core server (bad frame magic)") }
        Ok(at)
    }

    fn record(&mut self, r: Record, out: &mut Vec<Msg>, st: &mut Status) -> Result<()> {
        match &r.ev {
            Some(Ev::Hello(hi)) => {
                if hi.proto != 2 { bail!("the server speaks protocol {}, this Depth speaks 2", hi.proto) }
                self.all = hi.dict.clone();
                self.by_id = self.all.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
                self.pick_all(st);
                (st.epoch, st.state, st.resub) = (hi.epoch, State::Replaying, hi.resub);
                st.seal_pub = hi.seal_pub.clone();
            }
            // A26: the added topics' handoff follows and restarts their seq at its cut; a gone topic sends nothing more
            Some(Ev::Resub(x)) => for t in x.added.iter().chain(&x.gone) { self.last.remove(&(*t as u16)); },
            Some(Ev::ReplayDoneV2(d)) => {
                for c in &d.cuts {
                    let (t, cut) = (c.topic as u16, (c.epoch, c.seq));
                    // a replayed topic must end at its cut; one never seen continues from it
                    if self.last.get(&t).is_some_and(|l| *l < cut) { st.seq_gaps += 1; bail!("topic {t:#06x} replay ended below its cut") }
                    let l = self.last.entry(t).or_insert(cut);
                    *l = (*l).max(cut);
                }
                (self.live, st.state) = (true, State::Live);
            }
            Some(Ev::File(f)) => if let Some((ex, m, sym)) = self.dict.get(&r.sym) && f.url.contains("/history/") && !f.url.contains(".trades.") {
                self.files.push((*ex, *m, sym.clone(), f.day, f.url.clone()));
            } else if r.sym == 0 && f.url.contains("/history/base/") && r.base.eq_ignore_ascii_case(&self.base) && let Some(&m) = MARKETS.get(r.market as usize) {
                self.base_files.push((m, f.day, f.url.clone()));
            },
            // A29: the venue-market's snapshot replaces the last one; rows of ids the Hello did not name are dropped
            Some(Ev::Tickers(t)) => if let (Some(ex), Some(m)) = (Exchange::ALL.get(r.ex as usize), MARKETS.get(r.market as usize)) {
                let rows = t.rows.iter().filter_map(|row| {
                    let s = &self.all[*self.by_id.get(&row.sym)?];
                    Some(ServerTicker { symbol: Arc::from(s.symbol.as_str()), base: Arc::from(s.base.as_str()), quote: Arc::from(s.quote.as_str()), row: row.clone() })
                }).collect();
                st.tickers.insert((*ex, *m), (crate::now_ms(), rows));
            },
            Some(Ev::Earn(e)) => st.earn = Some((crate::now_ms(), e.clone())),
            Some(Ev::KeyAck(a)) => st.key_acks.push(a.clone()),
            // a lost delta stays in a book for good: end the session (the engine connects those venues directly)
            Some(Ev::Gap(g)) => { st.server_dropped += g.dropped; bail!("the server dropped {} frames (this client read too slowly)", g.dropped) }
            // Hello carries every id the server streams (sealed at its start); inline Symbol records repeat it
            _ => if let Some((ex, m, sym)) = self.dict.get(&r.sym) && let Some(msg) = to_msg(&r, *ex, *m, sym) {
                st.records += 1;
                out.push(msg);
            } else if r.sym == 0 && !self.base.is_empty() && self.base != "*" && r.base.eq_ignore_ascii_case(&self.base)
                && let Some(msg) = to_base_msg(&r, MARKETS.get(r.market as usize).copied().unwrap_or(Market::Perp)) {
                st.records += 1;
                out.push(msg);
            },
        }
        Ok(())
    }
}

/// The connectors `run`'s `direct` started for a target, per (venue, market): a later Hello that covers one stops it.
pub type Direct = Vec<(Exchange, Market, tokio::task::JoinHandle<()>)>;

/// What the session hands its decoder thread: a message's bytes, or the next target (A26).
enum In { Data(bytes::Bytes), Switch(Target) }

/// Sends `req` (one binary message, no length prefix) and streams until the socket closes or the engine drops the
/// `target` sender (Ok(false)). The messages are decoded on this session's own blocking thread (one zstd context, ids
/// resolved to shared names), so parallel sessions decode in parallel and never on the runtime's workers or the UI.
/// `on_up` gets the (venue, market)s the server covers for the target, at the Hello and after every switch (an empty
/// list at the Hello ends the session there). A seq gap or a server Gap ends it too: a book cannot be repaired from
/// inside the stream. Auth failures look like an immediate close: the server answers a bad credential with zero
/// messages. A26: a changed `target` becomes an unsigned resubscribe on this socket; on a server whose Hello lacks
/// `resub` the session ends with Ok(true) and the caller reconnects with the new target.
pub async fn session<S: AsyncRead + AsyncWrite + Unpin>(mut ws: WebSocket<S>, req: &Request, target: &mut watch::Receiver<Target>, status: &Arc<Mutex<Status>>,
    mut on_up: impl FnMut(&Target, &[(Exchange, Market)])) -> Result<bool> {
    ws.send(WsFrame::binary(req.encode_to_vec())).await?;
    let mut dec = Decoder::new(req)?;
    let (ptx, mut prx) = tokio::sync::mpsc::channel::<In>(64);
    let (utx, mut urx) = tokio::sync::mpsc::unbounded_channel::<(Target, Vec<(Exchange, Market)>)>();
    let (mut cur, shared) = (target.borrow().clone(), status.clone());
    let decoder = tokio::task::spawn_blocking(move || -> Result<()> {
        let (mut out, mut up) = (vec![], false);
        while let Some(p) = prx.blocking_recv() {
            let p = match p {
                In::Switch(t) => {
                    let mut d = Status::default();
                    dec.switch(&t.base, &mut d);
                    shared.lock().unwrap().merge(&d);
                    cur = t;
                    let _ = utx.send((cur.clone(), d.venues));
                    continue;
                }
                In::Data(p) => p,
            };
            let mut d = Status { messages: 1, ..Default::default() };
            let r = dec.feed(&p, &mut out, &mut d);
            shared.lock().unwrap().merge(&d);
            r?;
            // the Hello (it may share its message with the whole replay and ReplayDone)
            if !up && matches!(d.state, State::Replaying | State::Live) { up = true; let _ = utx.send((cur.clone(), d.venues)); }
            // blocking_send: a slow consumer slows the socket, and the server's per-client queue (8 MB, then a counted
            // Gap) absorbs it; a replay is never dropped here. A closed tx is an engine that restarted: its switch
            // follows (A26) and nothing wants these records meanwhile
            for m in out.drain(..) { if cur.tx.blocking_send(m).is_err() { break } }
        }
        Ok(())
    });
    let mut up = false;
    let r = loop {
        tokio::select! {
            u = urx.recv() => match u {
                Some((t, v)) => {
                    up = true;
                    // none of these venues for this base (or not collected at all): `on_up` handed them to the direct
                    // connectors; the socket stays, idle, for the next switch (it was a 1 s reconnect loop)
                    on_up(&t, &v);
                }
                None => break Ok(false), // the decoder ended; its result says why
            },
            c = target.changed() => {
                if c.is_err() { break Ok(false) }
                let t = target.borrow_and_update().clone();
                // an older server: today's reconnect, with the new target
                if !status.lock().unwrap().resub { break Ok(true) }
                ws.send(WsFrame::binary(resubscribe(req, &t).encode_to_vec())).await?;
                {
                    let mut st = status.lock().unwrap();
                    st.switches += 1;
                    // this session's venues are re-reported by the decoder after the switch
                    if req.exchanges.is_empty() { st.venues.clear() } else { st.venues.retain(|(e, _)| !req.exchanges.contains(&(Exchange::ALL.iter().position(|x| x == e).unwrap_or(0) as i32))) }
                }
                if ptx.send(In::Switch(t)).await.is_err() { break Ok(false) }
            }
            // the server pings an idle session every 20 s (A14: Cloudflare cuts idle sockets at ~100 s); yawc answers
            f = tokio::time::timeout(Duration::from_secs(60), ws.next_frame()) => match f {
                Err(_) => break Err(anyhow!("the server sent nothing for 60 s")),
                Ok(Ok(f)) if f.opcode() == OpCode::Binary => if ptx.send(In::Data(f.into_payload())).await.is_err() { break Ok(false) },
                Ok(Ok(f)) if f.opcode() != OpCode::Close => {}
                _ if up => break Err(anyhow!("the server closed the connection")),
                _ => break Err(anyhow!("the server closed the connection without a Hello: credential refused, clock more than 30 s off, or not a core server")),
            },
        }
    };
    drop(ptx);
    decoder.await??;
    r
}

/// Relay sessions in parallel (A14): `exchanges` split into `sessions` groups (0 = one per venue, the server's shards),
/// each its own signed Request, Hello, replay, ReplayDone, live and per-topic seq checks. `direct` gets, for a target,
/// every (venue, market) the relay will not deliver for it: what a Hello (or a switch's coverage) does not cover, a
/// whole group that fails before its first Hello, and a group's venues when its restart does. A session that ends after
/// its Hello (seq gap, server Gap, a dropped socket) restarts alone, live only (the server's book snapshots rebuild its
/// books). A26: the sessions follow `target` (base switches) on their open sockets. Ok when the `target` sender is gone.
/// ponytail: restarts every second without a limit, and the minutes a restart misses stay missing (no replay)
#[allow(clippy::too_many_arguments)]
pub async fn run(cfg: &Config, cred: &Credential, markets: &[Market], exchanges: &[Exchange], sessions: usize, target: watch::Receiver<Target>,
    status: &Arc<Mutex<Status>>, direct: impl Fn(&Target, &[(Exchange, Market)]) -> Direct) -> Result<()> {
    status.lock().unwrap().state = State::Connecting;
    let n = if sessions == 0 { exchanges.len() } else { sessions.min(exchanges.len()) }.max(1);
    let groups: Vec<Vec<Exchange>> = (0..n).map(|i| exchanges.iter().skip(i).step_by(n).copied().collect()).collect();
    let r = match endpoint(&cfg.endpoint) {
        // ponytail: every `run` (the engine's and each pinned cell's) asks for Earn on its first session; the snapshots are small
        Ok(url) => futures_util::future::join_all(groups.iter().enumerate().map(|(i, g)| group(&url, cred, markets, g, i == 0, target.clone(), status, &direct))).await
            .into_iter().find(Result::is_err).unwrap_or(Ok(())),
        Err(e) => { let _ = direct(&*target.borrow(), &groups.iter().flatten().flat_map(|e| markets.iter().map(|m| (*e, *m))).collect::<Vec<_>>()); Err(e) }
    };
    if let Err(e) = &r { let mut st = status.lock().unwrap(); (st.state, st.error) = (State::Failed, Some(format!("{e:#}"))); }
    r
}

#[allow(clippy::too_many_arguments)]
async fn group(url: &str, cred: &Credential, markets: &[Market], g: &[Exchange], earn: bool, mut target: watch::Receiver<Target>,
    status: &Arc<Mutex<Status>>, direct: &impl Fn(&Target, &[(Exchange, Market)]) -> Direct) -> Result<()> {
    let asked: Vec<(Exchange, Market)> = g.iter().flat_map(|e| markets.iter().map(move |m| (*e, *m))).collect();
    // the engine (its Tx) the direct connectors run for, and those connectors: a switch (a new engine) spawns the new
    // base's; a restart under the same engine reconciles them with its Hello: what the relay covers now stops going
    // direct (they ran side by side and counted every message twice until the app restarted, 2026-11-04), what it
    // no longer covers starts
    let mut running: Option<(Tx, Direct)> = None;
    // the target's replay goes out once per target; a restart after a failure is live only
    let mut replay = true;
    let mut fails = 0u32;
    loop {
        let mut hello = false;
        let t = target.borrow_and_update().clone();
        let r = async {
            let ws = connect(url).await?;
            session(ws, &Request { earn, ..request(cred, &t.base, markets, g, if replay { t.from_ms } else { None })? }, &mut target, status, |t, v| {
                hello = true;
                match running.as_mut() {
                    Some((tx, hs)) if tx.same_channel(&t.tx) => {
                        hs.retain(|(e, m, h)| { let keep = !v.contains(&(*e, *m)); if !keep { h.abort() } keep });
                        let missing: Vec<_> = asked.iter().copied().filter(|a| !v.contains(a) && !hs.iter().any(|(e, m, _)| (*e, *m) == *a)).collect();
                        if !missing.is_empty() { hs.extend(direct(t, &missing)) }
                    }
                    _ => {
                        if let Some((_, hs)) = running.take() { for (_, _, h) in hs { h.abort() } }
                        running = Some((t.tx.clone(), direct(t, &asked.iter().copied().filter(|a| !v.contains(a)).collect::<Vec<_>>())));
                    }
                }
            }).await
        }.await;
        let e = match r {
            Ok(false) => return Ok(()),
            // A26 fallback: an older server, the new target needs a connection of its own
            Ok(true) => { replay = true; continue }
            Err(e) => e,
        };
        replay = false;
        // no Hello yet (the server restarting, the network down): keep trying, 1 s doubling to 30 s. Handing the venues
        // to direct here stranded them: geo-refused from the US, and never back on the relay (a later relay
        // session beside running direct connectors would double count)
        if !hello { fails = (fails + 1).min(5) } else { fails = 0 }
        let wait = Duration::from_secs(1 << fails).min(Duration::from_secs(30));
        eprintln!("[relay] session {g:?}: {e:#}; reconnecting in {wait:?}");
        status.lock().unwrap().error = Some(format!("{g:?}: {e:#}; reconnecting"));
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use depth_proto as p;
    use depth_proto::frame::Framer;

    /// A14 test vector: fixed keys, so every signature is fixed (Ed25519 is deterministic). The server's
    /// `serve::tests::credential_vector` checks the same credential with its own verifier.
    pub fn vector() -> (Vec<u8>, Credential) {
        let root = Ed25519KeyPair::from_seed_unchecked(&[1; 32]).unwrap();
        let user = Ed25519KeyPair::from_seed_unchecked(&[2; 32]).unwrap();
        let cert = depth_proto::Cert { key_id: "0123456789abcdef".into(), user: "mac".into(), pubkey: user.public_key().as_ref().to_vec(),
            issued_ms: 1_700_000_000_000, expires_ms: 1_800_000_000_000 }.encode_to_vec();
        let cred = Credential::encode(&cert, root.sign(&cert).as_ref(), user.to_pkcs8().unwrap().as_ref());
        (root.public_key().as_ref().to_vec(), Credential::parse(&cred).unwrap())
    }
    pub const ROOT_PUB: &str = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c";
    pub const CERT_SIG: &str = "f423899e637795df9023c0fbbe56f77fc4cd85bda5c8bbba40cfadde3781d7e7929510ec78538ed22874f257c948689da85badb2fae0de4bd70e271ac26b4900";
    pub const REQ_SIG: &str = "f1b9792ef5ef5f7000973fd47b4800c1b77d64761b362bd256290bc9857e21afa78a0dac9a2541d753095f33d1e070a8f2b0ffd12870e589457e09141a28540c";

    #[test]
    fn credential_vector() {
        let (root, c) = vector();
        let nonce: Vec<u8> = (0..16).collect();
        assert_eq!((hex::encode(root), c.key_id.as_str(), c.user.as_str()), (ROOT_PUB.to_string(), "0123456789abcdef", "mac"));
        assert_eq!(hex::encode(&c.cert_sig), CERT_SIG);
        assert_eq!(hex::encode(c.sign(1_700_000_000_000, &nonce)), REQ_SIG);
        assert_eq!(signed_text("k1", 5, &[0xab, 1]), "k1\n5\nab01");
    }

    #[test]
    fn endpoint_rule() {
        assert!(endpoint("ws://1.2.3.4:7100").is_err() && endpoint("ws://localhost:7100").is_err());
        assert_eq!(endpoint("ws://127.0.0.1:7100").unwrap(), "ws://127.0.0.1:7100");
        assert_eq!(endpoint(" api.example.net ").unwrap(), "wss://api.example.net");
        assert_eq!(endpoint("wss://api.example.net/relay").unwrap(), "wss://api.example.net/relay");
        assert!(endpoint("").is_err() && endpoint(":7100").is_err() && endpoint("https://x").is_err());
        // a credential with a foreign key, a missing part or junk is refused before any connection
        let (_, c) = vector();
        let other = Ed25519KeyPair::from_seed_unchecked(&[3; 32]).unwrap();
        assert!(Credential::parse(&Credential::encode(&c.cert, &c.cert_sig, other.to_pkcs8().unwrap().as_ref())).is_err());
        assert!(Credential::parse("abc.def").is_err() && Credential::parse("!!.!!.!!").is_err());
    }

    fn sym(id: u32, ex: Exchange, m: Market, symbol: &str, base: &str, quote: &str) -> p::Symbol {
        let ex = Exchange::ALL.iter().position(|e| *e == ex).unwrap() as i32;
        p::Symbol { id, ex, market: m as i32, symbol: symbol.into(), base: base.into(), quote: quote.into(), ..Default::default() }
    }

    #[test]
    fn pick_prefers_direct_mode_quote() {
        use Exchange::*;
        let dict = [
            sym(1, Binance, Market::Spot, "BTCUSDC", "BTC", "USDC"), sym(2, Binance, Market::Spot, "BTCUSDT", "BTC", "USDT"),
            sym(3, Binance, Market::Spot, "BTCFDUSD", "BTC", "FDUSD"), sym(4, Kraken, Market::Spot, "BTC/USDT", "BTC", "USDT"),
            sym(5, Kraken, Market::Spot, "BTC/USD", "BTC", "USD"), sym(6, Hyperliquid, Market::Perp, "xyz:BTC", "BTC", "USDC"),
            sym(7, Hyperliquid, Market::Perp, "BTC", "BTC", "USDC"), sym(8, Coinbase, Market::Perp, "BIP-20DEC30-CDE", "BTC", "USD"),
            sym(9, Binance, Market::Perp, "ETHUSDT", "ETH", "USDT"), sym(10, Binance, Market::Perp, "BTCUSDT", "btc", "USDT"),
        ];
        let mut got: Vec<(u32, String)> = pick(&dict, "BTC").into_iter().map(|(id, (_, _, s))| (id, s.to_string())).collect();
        got.sort();
        assert_eq!(got, [(2, "BTCUSDT".into()), (5, "BTC/USD".into()), (7, "BTC".into()), (8, "BIP-20DEC30-CDE".into()), (10, "BTCUSDT".into())]);
    }

    fn rec(sym: u32, ts: i64, ev: Ev) -> Record { Record { ts, recv: ts + 5, ex: 3, market: 2, sym, ev: Some(ev), ..Default::default() } }

    #[test]
    fn to_msg_fields() {
        let s: Arc<str> = "BTC-USDT-SWAP".into();
        let m = |e: Ev| to_msg(&rec(1, 10, e), Exchange::Okx, Market::Perp, &s).map(|m| { assert_eq!((m.ts, m.recv, &*m.symbol), (10, 15, "BTC-USDT-SWAP")); format!("{:?}", m.ev) });
        assert_eq!(m(Ev::Trade(p::Trade { px: 1.5, qty: 2.0, buy: false, ..Default::default() })).unwrap(), "Trade { px: 1.5, qty: 2.0, side: Sell }");
        let book = p::Book { snapshot: true, bid_px: vec![1.0, 0.5], bid_qty: vec![2.0, 3.0], ask_px: vec![1.5], ask_qty: vec![4.0], bid_n: vec![7, 8], ask_n: vec![9] };
        assert_eq!(m(Ev::Book(book.clone())).unwrap(), "Book { snapshot: true, bids: [(1.0, 2.0), (0.5, 3.0)], asks: [(1.5, 4.0)] }");
        assert_eq!(m(Ev::Counts(book)).unwrap(), "Counts { snapshot: true, bids: [(1.0, 2.0, 7), (0.5, 3.0, 8)], asks: [(1.5, 4.0, 9)] }");
        assert_eq!(m(Ev::Mark(p::Mark { mark: 1.0, index: None, funding: Some(0.1), next_funding_ms: None })).unwrap(),
            "Mark { mark: 1.0, index: None, funding: Some(0.1), next_funding_ms: None }");
        assert_eq!(m(Ev::Ls(p::LongShort { kind: 2, ratio: 1.2, long_pct: None })).unwrap(), "LongShort { kind: TopPositions, ratio: 1.2, long_pct: None }");
        assert!(m(Ev::Ls(p::LongShort { kind: 9, ratio: 1.0, long_pct: None })).is_none());
        assert!(m(Ev::Dict(p::Symbol::default())).is_none());
        // A15: the server's minute series the app shows; the ones it has no place for stay out
        assert_eq!(m(Ev::Flow(p::Flow { add_bid: 1.0, add_ask: 2.0, rm_bid: 3.0, rm_ask: 4.0, ofi: -0.5 })).unwrap(),
            "Flow { flow: Flow { add_bid: 1.0, add_ask: 2.0, rm_bid: 3.0, rm_ask: 4.0, ofi: -0.5 } }");
        assert_eq!(m(Ev::Heat(p::Heat { bin: 0.5, lo: 10, qty: vec![1.0, 0.0, 2.5] })).unwrap(), "Heat { bin: 0.5, lo: 10, qty: [1.0, 0.0, 2.5] }");
        assert_eq!(m(Ev::Bar(p::Bar { t: 0, o: 1.0, h: 2.0, l: 0.5, c: 1.5, vol: 10.0, buy_vol: 4.0 })).unwrap(), "Bar { o: 1.0, h: 2.0, l: 0.5, c: 1.5, vol: 10.0, buy: 4.0 }");
        assert_eq!(m(Ev::Funding(p::Funding { rate: 1e-5 })).unwrap(), "FundingSettled { rate: 1e-5 }");
        assert_eq!(m(Ev::Liqs(p::LiqBatch { ts: vec![1], px: vec![2.0], qty: vec![3.0], buy: vec![true] })).unwrap(), "Liqs { ts: [1], px: [2.0], qty: [3.0], buy: [true] }");
        assert_eq!(m(Ev::Algo(p::Algo { clip: true, buy: false, px: 9.0, qty: 0.5, count: 7, period_ms: 3000.0, shown_max: 0.0, first: 1, last: 20 })).unwrap(),
            "Algo(AlgoHist { clip: true, buy: false, px: 9.0, qty: 0.5, count: 7, period_ms: 3000.0, shown_max: 0.0, first: 1, last: 20 })");
        assert!(m(Ev::Micro(p::Micro::default())).is_none() && m(Ev::Agg(p::BaseMin::default())).is_none());
        // per-base records: the base is the symbol, the venue a placeholder
        let base = |e: Ev| to_base_msg(&Record { base: "BTC".into(), ts: 10, recv: 15, ev: Some(e), ..Default::default() }, Market::Perp).map(|m| { assert_eq!(&*m.symbol, "BTC"); format!("{:?}", m.ev) });
        assert_eq!(base(Ev::Opt(p::OptStat { iv30: Some(0.5), rr25: None })).unwrap(), "OptStat { iv30: Some(0.5), rr25: None }");
        assert_eq!(base(Ev::Signal(p::Signal { kind: "oi_spike".into(), severity: 2, dir: -1, title: "OI spike".into(), detail: "d".into(), ..Default::default() })).unwrap(),
            "Signal { kind: \"oi_spike\", severity: 2, dir: -1, title: \"OI spike\", detail: \"d\" }");
        assert!(base(Ev::Agg(p::BaseMin::default())).is_none() && base(Ev::Pairs(p::Pairs::default())).is_none() && base(Ev::Cal(p::SignalCal::default())).is_none());
    }

    fn control(z: &mut Framer, ev: Ev) -> Vec<u8> {
        let raw = Record { ev: Some(ev), ..Default::default() }.encode_length_delimited_to_vec();
        z.seal(Header { flags: frame::CONTROL, topic: frame::CONTROL_TOPIC, n: 1, ..Default::default() }, &raw).unwrap().bytes
    }
    fn data(z: &mut Framer, topic: u16, epoch: u32, seq: u32, recs: &[Record]) -> Vec<u8> {
        let mut raw = vec![];
        for r in recs { r.encode_length_delimited(&mut raw).unwrap() }
        z.seal(Header { topic, epoch, seq, n: recs.len() as u32, ..Default::default() }, &raw).unwrap().bytes
    }

    #[test]
    fn decoder_resolves_and_counts_gaps() {
        let mut z = Framer::new(None).unwrap();
        let t = frame::topic(3, 2, 0, 1);
        let trade = |sym, ts| rec(sym, ts, Ev::Trade(p::Trade { px: 1.0, qty: 1.0, buy: true, ..Default::default() }));
        let dict = vec![sym(1, Exchange::Okx, Market::Perp, "BTC-USDT-SWAP", "BTC", "USDT"), sym(2, Exchange::Okx, Market::Perp, "ETH-USDT-SWAP", "ETH", "USDT")];
        let mut bytes = control(&mut z, Ev::Hello(p::Hello { proto: 2, epoch: 1, dict, ..Default::default() }));
        for (seq, ts) in [(0, 1), (1, 2), (2, 3)] { bytes.extend(data(&mut z, t, 1, seq, &[trade(1, ts), trade(2, ts)])) }
        bytes.extend(control(&mut z, Ev::ReplayDoneV2(p::ReplayDone { cuts: vec![p::TopicCut { topic: t.into(), epoch: 1, seq: 2 }] })));
        bytes.extend(data(&mut z, t, 1, 3, &[trade(1, 4)]));
        bytes.extend(data(&mut z, t, 2, 0, &[trade(1, 5)]));
        let req = Request { bases: vec!["btc".into()], exchanges: vec![3], ..Default::default() };
        let (mut d, mut out, mut st) = (Decoder::new(&req).unwrap(), vec![], Status::default());
        let cut = bytes.len() / 3 + 7;
        d.feed(&bytes[..cut], &mut out, &mut st).unwrap();
        assert_eq!(st.state, State::Replaying);
        d.feed(&bytes[cut..], &mut out, &mut st).unwrap();
        assert_eq!(out.iter().map(|m| m.ts).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
        assert!(out.iter().all(|m| &*m.symbol == "BTC-USDT-SWAP" && m.ex == Exchange::Okx && m.market == Market::Perp));
        assert_eq!((st.state, st.replayed, st.seq_gaps, st.server_dropped, st.records, st.epoch), (State::Live, 3, 0, 0, 5, 1));
        assert_eq!(st.venues, [(Exchange::Okx, Market::Perp)]);
        assert!(d.buf.is_empty());
        // a skipped seq or a server Gap ends the session
        let (mut gap, mut st2) = (Decoder::new(&req).unwrap(), Status::default());
        gap.feed(&bytes, &mut vec![], &mut st2).unwrap();
        assert!(gap.feed(&data(&mut z, t, 2, 2, &[trade(1, 6)]), &mut vec![], &mut st2).is_err() && st2.seq_gaps == 1);
        let (mut gap, mut st2) = (Decoder::new(&req).unwrap(), Status::default());
        gap.feed(&bytes, &mut vec![], &mut st2).unwrap();
        assert!(gap.feed(&control(&mut z, Ev::Gap(p::Gap { dropped: 3 })), &mut vec![], &mut st2).is_err() && st2.server_dropped == 3);
        assert!(Decoder::new(&req).unwrap().feed(&[0; 64], &mut out, &mut st).is_err());
        // a venue the request left out is not covered, even though the Hello lists it
        let mut d = Decoder::new(&Request { exchanges: vec![0], ..req }).unwrap();
        d.feed(&bytes, &mut out, &mut st).unwrap();
        assert!(d.dict.is_empty());
    }

    /// A41: what seal_key seals only the server's key opens, intact; a tampered byte or another key fails.
    #[test]
    fn sealed_keys_open_only_on_the_server() {
        let (secret, public) = new_seal_key().unwrap();
        assert_eq!(seal_public(&secret).unwrap(), public);
        let k = crate::trade::Keys { key: "AK".into(), secret: "SK".into(), extra: Some("pass".into()), demo: false };
        let sealed = seal_key(&public, &k).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("SK"));
        let back = open_key(&secret, &public, &sealed).unwrap();
        assert_eq!((back.key.as_str(), back.secret.as_str(), back.extra.as_deref()), ("AK", "SK", Some("pass")));
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open_key(&secret, &public, &bad).is_err());
        let (other, _) = new_seal_key().unwrap();
        assert!(open_key(&other, &public, &sealed).is_err());
    }

    /// A29: a CONTROL `Tickers` of a venue-market lands in `Status.tickers` with every row named from the Hello (not just
    /// the picked base), the newest snapshot replacing the last; an id the Hello lacks is dropped; a per-symbol
    /// `Ticker` record of the base comes out as `Event::Ticker`.
    #[test]
    fn decoder_keeps_the_servers_tickers() {
        let mut z = Framer::new(None).unwrap();
        let dict = vec![sym(1, Exchange::Okx, Market::Perp, "BTC-USDT-SWAP", "BTC", "USDT"), sym(2, Exchange::Okx, Market::Perp, "ETH-USDT-SWAP", "ETH", "USDT")];
        let mut bytes = control(&mut z, Ev::Hello(p::Hello { proto: 2, epoch: 1, dict, ..Default::default() }));
        let row = |sym, last| p::TickerRow { sym, last, open24h: 90.0, quote_vol: 5.0, funding: 0.0001, funding_hours: 8, ..Default::default() };
        let snap = |z: &mut Framer, rows: Vec<p::TickerRow>| {
            let raw = Record { ex: 3, market: 2, ev: Some(Ev::Tickers(p::Tickers { rows })), ..Default::default() }.encode_length_delimited_to_vec();
            z.seal(Header { flags: frame::CONTROL, topic: frame::CONTROL_TOPIC, n: 1, ..Default::default() }, &raw).unwrap().bytes
        };
        bytes.extend(snap(&mut z, vec![row(1, 100.0), row(2, 10.0), row(9, 1.0)]));
        bytes.extend(data(&mut z, frame::topic(3, 2, 3, 1), 1, 0, &[rec(1, 7, Ev::Ticker(row(1, 101.0)))]));
        bytes.extend(snap(&mut z, vec![row(1, 102.0)]));
        let req = Request { bases: vec!["btc".into()], exchanges: vec![3], ..Default::default() };
        let (mut d, mut out, mut st) = (Decoder::new(&req).unwrap(), vec![], Status::default());
        d.feed(&bytes, &mut out, &mut st).unwrap();
        let (at, rows) = &st.tickers[&(Exchange::Okx, Market::Perp)];
        assert!(*at > 1_700_000_000_000 && rows.len() == 1);
        assert_eq!((&*rows[0].symbol, &*rows[0].base, &*rows[0].quote, rows[0].row.last), ("BTC-USDT-SWAP", "BTC", "USDT", 102.0));
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].ev, Event::Ticker { last, open24h, .. } if last == 101.0 && open24h == 90.0));
    }

    /// A26: BTC -> ETH -> BTC on one decoder. The shared topic's seq runs on unbroken while its ETH records (skipped
    /// before) come out and its BTC records stop; the added topic starts at the server's cut, the gone topic is
    /// forgotten so its old seq is no error when it comes back; the state stays Live.
    #[test]
    fn decoder_switches_base_without_a_gap() {
        let mut z = Framer::new(None).unwrap();
        let (shared, btc, eth) = (frame::topic(3, 2, 0, 1), frame::topic(3, 2, 1, 1), frame::topic(3, 2, 0, 2));
        let trade = |sym, ts| rec(sym, ts, Ev::Trade(p::Trade { px: 1.0, qty: 1.0, buy: true, ..Default::default() }));
        let dict = vec![sym(1, Exchange::Okx, Market::Perp, "BTC-USDT-SWAP", "BTC", "USDT"), sym(2, Exchange::Okx, Market::Perp, "ETH-USDT-SWAP", "ETH", "USDT"),
            sym(3, Exchange::Okx, Market::Perp, "ETH-USD-SWAP", "ETH", "USD")];
        let cuts = |v: &[(u16, u32)]| control(&mut Framer::new(None).unwrap(), Ev::ReplayDoneV2(p::ReplayDone { cuts: v.iter().map(|(t, s)| p::TopicCut { topic: (*t).into(), epoch: 1, seq: *s }).collect() }));
        let req = Request { bases: vec!["BTC".into()], exchanges: vec![3], ..Default::default() };
        let (mut d, mut out, mut st) = (Decoder::new(&req).unwrap(), vec![], Status::default());
        let mut bytes = control(&mut z, Ev::Hello(p::Hello { proto: 2, epoch: 1, dict, resub: true, ..Default::default() }));
        bytes.extend(data(&mut z, shared, 1, 0, &[trade(1, 1), trade(2, 1)]));
        bytes.extend(data(&mut z, btc, 1, 0, &[trade(1, 2)]));
        bytes.extend(cuts(&[(shared, 0), (btc, 0)]));
        d.feed(&bytes, &mut out, &mut st).unwrap();
        assert!(st.resub && st.state == State::Live && out.len() == 2);
        // the switch is the engine's; frames already in flight carry both bases
        d.switch("ETH", &mut st);
        assert_eq!(st.venues, [(Exchange::Okx, Market::Perp)]);
        let mut bytes = data(&mut z, shared, 1, 1, &[trade(1, 3), trade(2, 3)]);
        bytes.extend(data(&mut z, btc, 1, 1, &[trade(1, 4)]));
        bytes.extend(control(&mut z, Ev::Resub(p::Resubscribed { added: vec![eth.into()], gone: vec![btc.into()] })));
        bytes.extend(data(&mut z, eth, 1, 40, &[trade(3, 5)]));
        bytes.extend(cuts(&[(eth, 40)]));
        bytes.extend(data(&mut z, shared, 1, 2, &[trade(1, 6), trade(2, 6)]));
        bytes.extend(data(&mut z, eth, 1, 41, &[trade(3, 7)]));
        out.clear();
        d.feed(&bytes, &mut out, &mut st).unwrap();
        // ETH-USDT-SWAP is the pick (USDT first); id 3's records are skipped
        assert_eq!(out.iter().map(|m| (m.ts, &*m.symbol)).collect::<Vec<_>>(), [(3, "ETH-USDT-SWAP"), (6, "ETH-USDT-SWAP")]);
        assert_eq!((st.state, st.seq_gaps), (State::Live, 0));
        // back to BTC: the gone topic was forgotten, so its seq 9 (not 2) is no gap; the shared topic is still checked
        d.switch("BTC", &mut st);
        let mut bytes = control(&mut z, Ev::Resub(p::Resubscribed { added: vec![btc.into()], gone: vec![eth.into()] }));
        bytes.extend(data(&mut z, btc, 1, 9, &[trade(1, 8)]));
        bytes.extend(cuts(&[(btc, 9)]));
        out.clear();
        d.feed(&bytes, &mut out, &mut st).unwrap();
        assert_eq!(out.iter().map(|m| (m.ts, &*m.symbol)).collect::<Vec<_>>(), [(8, "BTC-USDT-SWAP")]);
        assert!(d.feed(&data(&mut z, shared, 1, 4, &[trade(1, 9)]), &mut out, &mut st).is_err() && st.seq_gaps == 1);
    }
}
