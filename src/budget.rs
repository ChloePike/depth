//! A18 rate-limit governor: one budget per venue host for the whole process. Every socket open (`ws::run` /
//! `ws::once`), every subscribe send (`ws::session`) and every REST call (`ws::get_json*`, `post_json`) draws from
//! it, whoever makes it: full-market connectors, per-base app connectors, order-level extras, the server's backfill.
//!
//! - Table (`limits`): the venue's published per-IP limits with their doc links; REST is used up to a 50% target.
//! - Priorities (`Prio`): P0 market streams, P1 mark / OI / funding polls (REST default), P2 order-level and
//!   microstructure extras, P3 backfill / history. A lower priority never takes budget while a higher one waits;
//!   P2 REST is shed (`Shed` error) when it cannot go at once, P3 waits, P0 / P1 wait and are never shed.
//! - AIMD per host: a usage header above 70% or a 429 halves the P2 / P3 rate (at most once per 5 s), every clean
//!   minute gives back 0.1.
//! - Ladder per host, `level` 0..4: 1 = P3 paused (rate <= 0.5), 2 = P2 shrinks (connectors read `allowance`),
//!   3 = conflate tail bbo (the shard reads `level`), 4 = breaker open (host paused or venue banned). P0 is never
//!   shed by the governor.
//! - Breaker: a 429 pauses the host with jittered exponential backoff (5 s x 2^strikes, x1..1.5, <= 15 min, at least
//!   what the venue said); a ban (418, "banned until", Bybit 403) stops the host and the venue's paced socket opens
//!   until the stated time or 10 min x 2^bans, persisted in rate-pauses.json, never retried meanwhile; 8 disconnects of
//!   one venue inside 10 s pause its paced socket opens for 30 s (jittered).
//! - Connections are counted per venue across every connector of the process; paced opens stop at 80% of a published
//!   per-IP cap (P0) or 50% (P2+).
//!
//! The core (`State`) takes the clock as an argument (epoch ms) so tests run on a fake clock.
use std::collections::{HashMap, VecDeque};

/// Who is asking. Sockets default to P0 (`ws::Spec::prio`), REST to P1 (`with_prio`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub enum Prio { P0, P1, P2, P3 }

tokio::task_local! { static PRIO: Prio; }

/// Runs `f` with its REST calls at priority `p` (this task only: `join!` inside it included, spawned tasks not).
/// `ws::with_prio(Prio::P2, ws::poll(..))` tags a poller, the backfill wraps its pages in P3.
pub async fn with_prio<F: std::future::Future>(p: Prio, f: F) -> F::Output { PRIO.scope(p, f).await }

/// The REST priority of the current task (P1 outside `with_prio`).
pub fn prio() -> Prio { PRIO.try_with(|p| *p).unwrap_or(Prio::P1) }

/// A P2 REST call refused because its host has no budget for it right now; `ws::poll` does not log it.
#[derive(Debug)]
pub struct Shed(pub String);
impl std::fmt::Display for Shed { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "{}: shed (P2 over budget)", self.0) } }
impl std::error::Error for Shed {}

/// Published per-IP limits of one host. Windows in ms.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub venue: &'static str,
    /// REST weight per window
    pub rest: (u32, i64),
    /// weight of a call that names none (`get_json`, `post_json`)
    pub weight: u32,
    /// socket-open token bucket: (burst, ms per token); design 3.2, well under the published connect rates
    pub open: (u32, i64),
    /// WebSocket connections per IP (venue-wide)
    pub conns: Option<u32>,
    /// outbound WebSocket messages per IP: (count, window)
    pub sends: Option<(u32, i64)>,
    /// subscriptions per connection, for connectors sizing their sockets
    pub subs: Option<u32>,
    pub doc: &'static str,
}

const BASE: Limits = Limits { venue: "other", rest: (10, 1_000), weight: 1, open: (1, 2_000), conns: None, sends: None, subs: None, doc: "" };

/// The table. Per-connection limits (Binance 5-10 inbound msg/s, OKX 480 subscribes/h, Bitget 10 msg/s) are the
/// connector's `send_gap`; only per-IP limits are here.
pub fn limits(host: &str) -> Limits {
    let h = host;
    match () {
        _ if h == "fapi.binance.com" => Limits { venue: "binance", rest: (2_400, 60_000), open: (20, 15_000), subs: Some(1_024),
            doc: "https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info", ..BASE },
        _ if h.ends_with("binance.com") => Limits { venue: "binance", rest: (6_000, 60_000), open: (20, 15_000), subs: Some(1_024),
            doc: "https://developers.binance.com/docs/binance-spot-api-docs/rest-api/limits", ..BASE },
        _ if h.ends_with("bybit.com") => Limits { venue: "bybit", rest: (600, 5_000), open: (30, 10_000),
            doc: "https://bybit-exchange.github.io/docs/v5/rate-limit", ..BASE },
        _ if h.ends_with("okx.com") => Limits { venue: "okx", rest: (20, 2_000), open: (1, 1_000),
            doc: "https://www.okx.com/docs-v5/en/#overview-rate-limits", ..BASE },
        _ if h.ends_with("bitget.com") => Limits { venue: "bitget", rest: (20, 1_000), open: (20, 15_000), conns: Some(100), subs: Some(1_000),
            doc: "https://www.bitget.com/api-doc/classic/quickStart/websocket-intro", ..BASE },
        _ if h.contains("gateio") || h.ends_with("gate.io") || h.ends_with("gate.com") => Limits { venue: "gate", rest: (200, 10_000), open: (20, 15_000), conns: Some(100),
            doc: "https://www.gate.com/docs/developers/apiv4/en/#frequency-limit-rule", ..BASE },
        _ if h.ends_with("mexc.com") => Limits { venue: "mexc", rest: (20, 2_000), open: (1, 3_000), subs: Some(30),
            doc: "https://www.mexc.com/api-docs/spot-v3/websocket-market-streams", ..BASE },
        _ if h.ends_with("kraken.com") => Limits { venue: "kraken", rest: (1, 1_000), open: (10, 60_000),
            doc: "https://docs.kraken.com/api/docs/guides/spot-ws-intro", ..BASE },
        _ if h.ends_with("deribit.com") => Limits { venue: "deribit", rest: (20, 1_000), open: (4, 15_000), conns: Some(32),
            doc: "https://docs.deribit.com/articles/rate-limits", ..BASE },
        // info requests weigh 2-20; 20 is the common case (candleSnapshot, metaAndAssetCtxs)
        _ if h.contains("hyperliquid") => Limits { venue: "hyperliquid", rest: (1_200, 60_000), weight: 20, open: (4, 15_000), conns: Some(10),
            sends: Some((2_000, 60_000)), subs: Some(1_000),
            doc: "https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits", ..BASE },
        _ if h.ends_with("coinbase.com") => Limits { venue: "coinbase", rest: (10, 1_000), sends: Some((8, 1_000)),
            doc: "https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/websocket/websocket-rate-limits", ..BASE },
        // 60 weighted requests a minute per IP (standard account); orderBookOrders and candles weigh 1 here
        _ if h.contains("lighter") || h.ends_with("elliot.ai") => Limits { venue: "lighter", rest: (60, 60_000), ..BASE },
        // REST 10-90 / min per endpoint, candles 30 (the tightest one used); WS on api-pub 20 opens / min (this
        // bucket allows 10), 25 channels per connection (ws-general says 30; the lower one counts)
        _ if h.ends_with("bitfinex.com") => Limits { venue: "bitfinex", rest: (30, 60_000), open: (5, 12_000), subs: Some(25),
            doc: "https://docs.bitfinex.com/docs/requirements-and-limitations", ..BASE },
        // REST 400 / s and 10,000 / 10 min; WS 1,024 channels per connection, no stated connect or message rate
        _ if h.ends_with("bitstamp.net") => Limits { venue: "bitstamp", rest: (10_000, 600_000), subs: Some(1_024),
            doc: "https://www.bitstamp.net/api/", ..BASE },
        _ if h.contains("flowscan") => Limits { venue: "flowscan", ..BASE },
        _ => BASE,
    }
}

/// REST share of the published limit each priority may fill (P2 / P3 scaled by the AIMD rate).
const SHARE: [f64; 4] = [0.70, 0.50, 0.45, 0.40];
/// A28: the share of a host's limit this app may fill when its calls go through the core server's tunnel (`ws::tunnel_for_host`),
/// whatever the priority. The venue then counts them against the server's IP, where the collector's own governor runs
/// (P1 50%, its backfill 40% x rate): 25% + 50% stays under the limit with no coordination, and on the venues that
/// answer usage headers (Binance, Bybit, OKX, Gate, Bitget) `observe` counts the collector's calls too, so this share
/// is of the IP's total. The collector is never starved: it never waits on this app, only this app waits.
/// ponytail: a constant, not a per-key quota the server hands out; the server cannot see weights inside TLS anyway
pub const TUNNEL_SHARE: f64 = 0.25;
/// what a user waits on (P0 / P1: a base switch's history) gets twice that: at 25% a relay-mode switch queued 6-12 s
/// on OKX (20 / 2 s per host here, per endpoint at OKX) and 25-44 s on Hyperliquid (300 weight a minute = 15 candle
/// calls), 2026-11-05. The collector's own P1 is mostly Binance resyncs (usage headers count them) and the
/// Lighter / Hyperliquid backfill (~27 of Lighter's 60 a minute with its L3 polls: 30 + 27 stays under).
pub const TUNNEL_SHARE_USER: f64 = 0.50;
const MIN_RATE: f64 = 1.0 / 16.0;
/// usage-header fraction above which the host slows down
const HOT: f64 = 0.70;
const STORM: (usize, i64, i64) = (8, 10_000, 30_000); // closes, inside ms, pause ms

struct Host {
    lim: Limits,
    /// REST window
    used: u32, limit: u32, reset: i64,
    /// socket-open and send token buckets
    tokens: f64, last: i64, sends: f64, sends_last: i64,
    /// AIMD: `rate` as of `bad` (the last slowdown); +0.1 per whole minute since
    rate: f64, bad: Option<i64>,
    strikes: u32, strike_at: i64,
    waiting: [u32; 4],
    n429: u64, bans: u64, hot: u64, shed: u64, waits: u64,
    /// A28: this host's calls ride the core server's tunnel (set per call by `rest`): TUNNEL_SHARE caps every priority
    tunneled: bool,
}

impl Host {
    fn new(lim: Limits, now: i64) -> Self {
        Host { lim, used: 0, limit: lim.rest.0, reset: now + lim.rest.1, tokens: lim.open.0 as f64, last: now,
            sends: lim.sends.map_or(0.0, |(n, _)| (n / 10).max(1) as f64), sends_last: now,
            rate: 1.0, bad: None, strikes: 0, strike_at: i64::MIN / 2, waiting: [0; 4], n429: 0, bans: 0, hot: 0, shed: 0, waits: 0, tunneled: false }
    }
    fn rate(&self, now: i64) -> f64 {
        match self.bad { None => 1.0, Some(b) => (self.rate + 0.1 * ((now - b) / 60_000) as f64).min(1.0) }
    }
    /// Multiplicative decrease, once per 5 s burst; any bad event restarts the clean-minute clock.
    fn slow(&mut self, now: i64) {
        let r = self.rate(now);
        self.rate = if self.bad.is_some_and(|b| now - b < 5_000) { r } else { (r / 2.0).max(MIN_RATE) };
        self.bad = Some(now);
    }
    /// A higher priority is waiting on this host.
    fn behind(&self, p: Prio) -> bool { self.waiting[..p as usize].iter().any(|n| *n > 0) }
    /// Token cost of one open / send: P2 / P3 pay 1 / rate, so a halved rate halves their throughput.
    fn cost(&self, p: Prio, now: i64) -> f64 { if p >= Prio::P2 { 1.0 / self.rate(now) } else { 1.0 } }
}

/// Takes `cost` from a bucket `(burst, ms per token)`, or says how many ms until one token exists.
fn take(tokens: &mut f64, last: &mut i64, (burst, per): (u32, i64), cost: f64, now: i64) -> Result<(), i64> {
    *tokens = (*tokens + (now - *last).max(0) as f64 / per as f64).min(burst as f64);
    *last = now;
    if *tokens >= 1.0 { *tokens -= cost; Ok(()) } else { Err((((1.0 - *tokens) * per as f64).ceil() as i64).max(1)) }
}

#[derive(Default)]
struct Venue { open: u32, closes: VecDeque<i64>, opens_paused: i64, ban_until: i64, storms: u64 }

#[derive(Default)]
struct State { hosts: HashMap<String, Host>, venues: HashMap<&'static str, Venue>, pauses: HashMap<String, i64> }

impl State {
    fn host(&mut self, h: &str, now: i64) -> &mut Host {
        if !self.hosts.contains_key(h) { self.hosts.insert(h.to_string(), Host::new(limits(h), now)); }
        self.hosts.get_mut(h).unwrap()
    }

    fn paused(&self, h: &str, now: i64) -> i64 { self.pauses.get(h).map_or(0, |u| (u - now).max(0)) }

    /// 0 normal, 1 P3 paused, 2 P2 shrinks, 3 conflate tail bbo, 4 breaker open.
    fn level(&self, h: &str, now: i64) -> u8 {
        let Some(x) = self.hosts.get(h) else { return 0 };
        if self.paused(h, now) > 0 || self.venues.get(x.lim.venue).is_some_and(|v| v.ban_until > now) { return 4 }
        match x.rate(now) { r if r > 0.5 => 0, r if r > 0.25 => 1, r if r > 0.125 => 2, _ => 3 }
    }

    /// Charges a REST call, or says how many ms to wait. `used == 0` takes any call (a weight above the share would
    /// otherwise never go), except for a priority the ladder has stopped.
    fn rest(&mut self, h: &str, w: u32, p: Prio, now: i64) -> Result<(), i64> {
        let x = self.host(h, now);
        if now >= x.reset { (x.used, x.reset) = (0, now + x.lim.rest.1) }
        if x.behind(p) { return Err((x.reset - now).min(50)) }
        let r = x.rate(now);
        let share = match p { Prio::P0 | Prio::P1 => SHARE[p as usize], Prio::P2 => SHARE[2] * r, Prio::P3 if r <= 0.5 => 0.0, Prio::P3 => SHARE[3] * r };
        let share = if x.tunneled { share.min(if p <= Prio::P1 { TUNNEL_SHARE_USER } else { TUNNEL_SHARE }) } else { share };
        if share > 0.0 && (x.used == 0 || (x.used + w) as f64 <= x.limit as f64 * share) { x.used += w; return Ok(()) }
        Err(if share > 0.0 { x.reset - now } else { 1_000 })
    }

    /// A venue usage header: `used` of `limit` this window (other processes on the IP included).
    fn observe(&mut self, h: &str, used: u32, limit: u32, now: i64) {
        let x = self.host(h, now);
        (x.used, x.limit) = (x.used.max(used), limit.max(1));
        if used as f64 > HOT * x.limit as f64 { x.hot += 1; x.slow(now) }
    }

    /// A rate-limit answer: slows the host and returns when it may be asked again (epoch ms). `jit` in 0..1.
    fn limited(&mut self, h: &str, ban: bool, stated: Option<i64>, now: i64, jit: f64) -> i64 {
        let x = self.host(h, now);
        x.slow(now);
        let until = if ban {
            x.bans += 1;
            stated.unwrap_or(now + (600_000i64 << (x.bans - 1).min(7)))
        } else {
            x.n429 += 1;
            x.strikes = if now - x.strike_at < 600_000 { x.strikes + 1 } else { 0 };
            x.strike_at = now;
            let back = ((5_000i64 << x.strikes.min(10)).min(900_000) as f64 * (1.0 + jit / 2.0)) as i64;
            stated.unwrap_or(0).max(now + back)
        };
        let venue = x.lim.venue;
        if ban { let v = self.venues.entry(venue).or_default(); v.ban_until = v.ban_until.max(until) }
        let e = self.pauses.entry(h.to_string()).or_insert(0);
        *e = (*e).max(until);
        self.pauses.retain(|_, t| *t > now);
        until
    }

    /// A socket open. `force` (unpaced connectors: direct mode) never waits but still takes its token and its slot.
    fn open(&mut self, h: &str, p: Prio, force: bool, now: i64) -> Result<(), i64> {
        let lim = self.host(h, now).lim;
        if !force {
            let paused = self.paused(h, now);
            let v = self.venues.entry(lim.venue).or_default();
            let until = (v.ban_until - now).max(v.opens_paused - now).max(paused);
            if until > 0 { return Err(until) }
            if let Some(c) = lim.conns {
                if v.open >= if p == Prio::P0 { c * 8 / 10 } else { c / 2 }.max(1) { return Err(1_000) }
            }
        }
        let x = self.host(h, now);
        if force { x.tokens -= 1.0 } else {
            if x.behind(p) { return Err(50) }
            let cost = x.cost(p, now);
            take(&mut x.tokens, &mut x.last, lim.open, cost, now)?;
        }
        self.venues.entry(lim.venue).or_default().open += 1;
        Ok(())
    }

    /// A socket's session ended (or never connected). Returns the opens pause when this close made a storm.
    fn close(&mut self, h: &str, now: i64, jit: f64) -> Option<i64> {
        let venue = self.host(h, now).lim.venue;
        let v = self.venues.entry(venue).or_default();
        v.open = v.open.saturating_sub(1);
        v.closes.push_back(now);
        while v.closes.front().is_some_and(|t| *t <= now - STORM.1) { v.closes.pop_front(); }
        if v.closes.len() < STORM.0 || v.opens_paused > now { return None }
        v.storms += 1;
        v.opens_paused = now + (STORM.2 as f64 * (0.5 + jit)) as i64;
        Some(v.opens_paused - now)
    }

    /// An outbound WebSocket message, for hosts with a per-IP message limit (used at half its rate).
    fn send(&mut self, h: &str, p: Prio, now: i64) -> Result<(), i64> {
        let x = self.host(h, now);
        let Some((n, win)) = x.lim.sends else { return Ok(()) };
        if x.behind(p) { return Err(50) }
        let cost = x.cost(p, now);
        take(&mut x.sends, &mut x.sends_last, ((n / 10).max(1), win * 2 / n as i64), cost, now)
    }

    fn stats(&self, now: i64) -> Stats {
        let mut hosts: Vec<HostStat> = self.hosts.iter().map(|(h, x)| HostStat {
            host: h.clone(), venue: x.lim.venue, level: self.level(h, now), rate: x.rate(now),
            used_pct: if now < x.reset { 100.0 * x.used as f64 / x.limit as f64 } else { 0.0 },
            http429: x.n429, bans: x.bans, hot: x.hot, shed: x.shed, waits: x.waits, paused_s: self.paused(h, now) / 1000,
        }).collect();
        hosts.sort_by(|a, b| a.host.cmp(&b.host));
        let mut venues: Vec<VenueStat> = self.venues.iter().map(|(name, v)| VenueStat {
            venue: name, conns: v.open, conn_cap: hosts.iter().find(|h| h.venue == *name).and_then(|h| limits(&h.host).conns),
            level: hosts.iter().filter(|h| h.venue == *name).map(|h| h.level).max().unwrap_or(0).max(if v.ban_until > now { 4 } else { 0 }),
            storms: v.storms, opens_paused_s: (v.opens_paused - now).max(0) / 1000,
        }).collect();
        venues.sort_by(|a, b| a.venue.cmp(b.venue));
        Stats { hosts, venues }
    }
}

/// Counters for status.json: per host and per venue.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Stats { pub hosts: Vec<HostStat>, pub venues: Vec<VenueStat> }

#[derive(Clone, Debug, serde::Serialize)]
pub struct HostStat {
    pub host: String, pub venue: &'static str,
    /// share of the REST window used (header-corrected)
    pub used_pct: f64,
    /// AIMD rate of P2 / P3 (1 = full)
    pub rate: f64, pub level: u8,
    pub http429: u64, pub bans: u64,
    /// usage headers above 70%
    pub hot: u64,
    /// P2 calls refused, calls that waited
    pub shed: u64, pub waits: u64,
    pub paused_s: i64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct VenueStat { pub venue: &'static str, pub level: u8, pub conns: u32, pub conn_cap: Option<u32>, pub storms: u64, pub opens_paused_s: i64 }

// ---- the process-wide governor ----

static GOV: std::sync::Mutex<Option<State>> = std::sync::Mutex::new(None);

fn gov<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut g = GOV.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| State { pauses: load_pauses(), ..State::default() }))
}

/// Pauses are persisted so a restarted process (or the CLI tools) respects a ban too.
fn pauses_path() -> Option<std::path::PathBuf> { Some(crate::sys::cache_dir()?.join("rate-pauses.json")) }
fn load_pauses() -> HashMap<String, i64> {
    pauses_path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// 0..1, uniform enough for jitter.
fn jit() -> f64 {
    use std::hash::BuildHasher;
    (std::collections::hash_map::RandomState::new().hash_one(0u8) % 1001) as f64 / 1000.0
}

fn ms(d: i64) -> std::time::Duration { std::time::Duration::from_millis(d.max(1) as u64) }

/// Marks a task waiting at `p` so lower priorities on the host hold back; counted once per wait.
struct Waiter { host: String, p: Prio }
impl Waiter {
    fn new(host: &str, p: Prio, d: i64, what: &str) -> Self {
        gov(|s| { let x = s.host(host, crate::now_ms()); x.waiting[p as usize] += 1; x.waits += 1 });
        if d >= 5_000 {
            eprintln!("[budget] {host}: {what} at {p:?} waits {}s", d / 1000);
            crate::sys::append_log("history.log", &format!("{} budget {host}: {what} at {p:?} waits {} s\n", crate::now_ms(), d / 1000));
        }
        Waiter { host: host.into(), p }
    }
}
impl Drop for Waiter {
    fn drop(&mut self) { gov(|s| { let x = s.host(&self.host, crate::now_ms()); x.waiting[self.p as usize] -= 1 }) }
}

/// Charges one REST call to `host` at the task's priority (`weight` None = the host's default). Waits for budget;
/// a P2 call that cannot go now fails with `Shed`. Returns the weight charged.
pub(crate) async fn rest(host: &str, weight: Option<u32>) -> anyhow::Result<u32> {
    let p = prio();
    let mut waiting = None;
    loop {
        let tunneled = crate::ws::tunnel_for_host(host, false).is_some();
        let r = gov(|s| { let now = crate::now_ms(); let x = s.host(host, now); x.tunneled = tunneled; let w = weight.unwrap_or(x.lim.weight); s.rest(host, w, p, now).map(|_| w) });
        match r {
            Ok(w) => return Ok(w),
            Err(_) if p == Prio::P2 => { gov(|s| s.host(host, crate::now_ms()).shed += 1); return Err(Shed(host.into()).into()) }
            Err(d) => { waiting.get_or_insert_with(|| Waiter::new(host, p, d, "REST")); tokio::time::sleep(ms(d)).await }
        }
    }
}

/// Venue usage headers -> `(used, limit)`: Binance `x-mbx-used-weight-1m` (limit from the table), Bybit
/// `x-bapi-limit-status` (remaining) + `x-bapi-limit`, OKX `ratelimit-remaining` + `ratelimit-limit`, Gate
/// `x-gate-ratelimit-requests-remain` + `x-gate-ratelimit-limit`, Bitget `x-mbx-used-remain-limit` (remaining, limit
/// from the table). None (most public endpoints of Bybit / OKX, MEXC, Kraken, Hyperliquid): the own count stands.
pub(crate) fn parse_usage(get: impl Fn(&str) -> Option<u32>, limit: u32) -> Option<(u32, u32)> {
    if let Some(u) = get("x-mbx-used-weight-1m") { return Some((u, limit)) }
    if let Some(rem) = get("x-mbx-used-remain-limit") { return Some((limit.saturating_sub(rem), limit)) }
    [("x-bapi-limit-status", "x-bapi-limit"), ("ratelimit-remaining", "ratelimit-limit"), ("x-gate-ratelimit-requests-remain", "x-gate-ratelimit-limit")].into_iter()
        .find_map(|(rem, lim)| Some((get(lim)?.saturating_sub(get(rem)?), get(lim)?)))
}

/// Feeds a response's usage headers to the host's meter and AIMD.
pub(crate) fn observe(host: &str, headers: &reqwest::header::HeaderMap) {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()?.trim().parse().ok());
    if let Some((used, limit)) = parse_usage(get, limits(host).rest.0) { gov(|s| s.observe(host, used, limit, crate::now_ms())) }
}

/// A rate-limit answer from `host`: breaker + AIMD; returns the pause end (epoch ms) and persists it.
pub(crate) fn limited(host: &str, ban: bool, stated: Option<i64>) -> i64 {
    let now = crate::now_ms();
    let (until, pauses) = gov(|s| { let u = s.limited(host, ban, stated, now, jit()); (u, s.pauses.clone()) });
    if ban {
        eprintln!("[rate limit] {host}: BANNED until {until} (epoch ms, {} min from now); nothing goes to this host and no paced socket \
            opens on its venue before then, restarts included (rate-pauses.json)", (until - now) / 60_000 + 1);
    } else {
        eprintln!("[rate limit] {host}: 429, paused {}s", (until - now) / 1000);
    }
    if let Some(p) = pauses_path() {
        if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
        let _ = std::fs::write(p, serde_json::to_vec(&pauses).unwrap_or_default());
    }
    until
}

/// ms left on `host`'s breaker pause (0 = open).
pub(crate) fn paused(host: &str) -> i64 { gov(|s| s.paused(host, crate::now_ms())) }

/// A socket slot; dropping it ends the session for the accounting and the storm detector.
pub(crate) struct Conn(String);
impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(p) = gov(|s| s.close(&self.0, crate::now_ms(), jit())) {
            eprintln!("[budget] {}: disconnect burst, new socket opens of its venue wait {}s", self.0, p / 1000)
        }
    }
}

/// Waits for a socket open on `host` (`paced`), else takes it at once; the slot is held as long as the `Conn`.
pub(crate) async fn open(host: &str, p: Prio, paced: bool) -> Conn {
    let mut waiting = None;
    loop {
        match gov(|s| s.open(host, p, !paced, crate::now_ms())) {
            Ok(()) => return Conn(host.into()),
            Err(d) => { waiting.get_or_insert_with(|| Waiter::new(host, p, d, "socket open")); tokio::time::sleep(ms(d)).await }
        }
    }
}

/// Waits until `host`'s per-IP message limit allows one more subscribe-type send.
pub(crate) async fn send(host: &str, p: Prio) {
    let mut waiting = None;
    while let Err(d) = gov(|s| s.send(host, p, crate::now_ms())) {
        waiting.get_or_insert_with(|| Waiter::new(host, p, d, "send"));
        tokio::time::sleep(ms(d)).await
    }
}

fn venue_hosts<T>(ex: crate::Exchange, f: impl FnOnce(&State, &mut dyn Iterator<Item = &str>, i64) -> T) -> T {
    let v = format!("{ex:?}").to_lowercase();
    gov(|s| { let (s, now) = (&*s, crate::now_ms()); let mut it = s.hosts.iter().filter(|(_, x)| x.lim.venue == v).map(|(h, _)| h.as_str()); f(s, &mut it, now) })
}

/// The venue's ladder level (max over its hosts): 0 normal, 1 P3 paused, 2 P2 shrinks, 3 conflate tail bbo,
/// 4 breaker open.
pub fn level(ex: crate::Exchange) -> u8 { venue_hosts(ex, |s, hs, now| hs.map(|h| s.level(h, now)).max().unwrap_or(0)) }

/// What a P2 extra of the venue may use now, 0..1: multiply its symbol count and divide its cadence by it
/// (0 while the venue's breaker is open).
pub fn allowance(ex: crate::Exchange) -> f64 {
    venue_hosts(ex, |s, hs, now| hs.map(|h| if s.level(h, now) == 4 { 0.0 } else { s.hosts[h].rate(now) }).fold(1.0, f64::min))
}

/// Snapshot of every counter (status.json).
pub fn stats() -> Stats { gov(|s| s.stats(crate::now_ms())) }

#[cfg(test)]
mod tests {
    use super::*;
    use Prio::*;

    const T: i64 = 1_000_000_000_000;
    const FAPI: &str = "fapi.binance.com";

    #[test]
    fn table_by_host() {
        assert_eq!(limits("fstream.binance.com").open, (20, 15_000));
        assert_eq!(limits("api-ui.hyperliquid.xyz").open, (4, 15_000));
        assert_eq!(limits("fx-ws.gateio.ws").venue, "gate");
        assert_eq!(limits("wbs-api.mexc.com").open, (1, 3_000));
        assert_eq!(limits("").open, (1, 2_000));
        assert_eq!((limits("api-pub.bitfinex.com").venue, limits("api-pub.bitfinex.com").open, limits("www.bitstamp.net").rest), ("bitfinex", (5, 12_000), (10_000, 600_000)));
        assert_eq!(limits(FAPI).rest, (2_400, 60_000));
        assert_eq!(limits("api.binance.com").rest, (6_000, 60_000));
        assert_eq!(limits("api.hyperliquid.xyz").weight, 20);
        assert_eq!(limits("x").rest, (10, 1_000));
    }

    #[test]
    fn usage_headers_parse_and_fall_back() {
        let h = |kv: &'static [(&'static str, &'static str)]| move |k: &str| kv.iter().find(|p| p.0 == k).and_then(|p| p.1.parse().ok());
        assert_eq!(parse_usage(h(&[("x-mbx-used-weight-1m", "1234")]), 2400), Some((1234, 2400)));
        assert_eq!(parse_usage(h(&[("x-bapi-limit-status", "590"), ("x-bapi-limit", "600")]), 600), Some((10, 600)));
        assert_eq!(parse_usage(h(&[("ratelimit-remaining", "18"), ("ratelimit-limit", "20")]), 20), Some((2, 20)));
        assert_eq!(parse_usage(h(&[("x-gate-ratelimit-requests-remain", "150"), ("x-gate-ratelimit-limit", "200")]), 200), Some((50, 200)));
        assert_eq!(parse_usage(h(&[("x-mbx-used-remain-limit", "15")]), 20), Some((5, 20)));
        assert_eq!(parse_usage(h(&[("ratelimit-remaining", "18")]), 20), None);
        assert_eq!(parse_usage(h(&[("x-mbx-used-weight-1m", "abc")]), 2400), None);
        assert_eq!(parse_usage(h(&[]), 10), None);
    }

    #[test]
    fn rest_window_shares_by_priority() {
        let mut s = State::default();
        // fapi 2,400 / min: P3 stops at 40% (960), P2 at 45%, P1 at 50%, P0 at 70%
        assert_eq!(s.rest(FAPI, 950, P3, T), Ok(()));
        assert!(s.rest(FAPI, 20, P3, T).is_err());
        assert_eq!(s.rest(FAPI, 100, P2, T), Ok(()));
        assert!(s.rest(FAPI, 100, P2, T).is_err());
        assert_eq!(s.rest(FAPI, 150, P1, T), Ok(()));
        assert!(s.rest(FAPI, 1, P1, T).is_err());
        assert_eq!(s.rest(FAPI, 480, P0, T), Ok(()));
        assert_eq!(s.rest(FAPI, 1, P0, T + 1_000), Err(59_000));
        // a new window takes everyone again
        assert_eq!(s.rest(FAPI, 1, P3, T + 60_000), Ok(()));
        // an empty window takes an oversized call
        assert_eq!(s.rest("x", 50, P1, T), Ok(()));
        assert!(s.rest("x", 1, P1, T).is_err());
    }

    /// A28: through the tunnel P0 / P1 stop at TUNNEL_SHARE_USER (50% of fapi's 2,400 = 1,200), P2 / P3 at
    /// TUNNEL_SHARE (600), P3's own 40% x rate still applies below it; off the tunnel the shares are the table's again.
    #[test]
    fn tunneled_calls_take_a_quarter_at_most() {
        let mut s = State::default();
        s.host(FAPI, T).tunneled = true;
        assert_eq!(s.rest(FAPI, 590, P2, T), Ok(()));
        assert!(s.rest(FAPI, 20, P2, T).is_err() && s.rest(FAPI, 20, P3, T).is_err());
        assert_eq!(s.rest(FAPI, 600, P1, T), Ok(()));
        assert!(s.rest(FAPI, 20, P1, T).is_err() && s.rest(FAPI, 20, P0, T).is_err());
        assert_eq!(s.rest(FAPI, 10, P0, T), Ok(()));
        s.host(FAPI, T).tunneled = false;
        assert_eq!(s.rest(FAPI, 0, P1, T), Ok(()));
        let mut s = State::default();
        assert_eq!(s.rest(FAPI, 1_200, P1, T), Ok(()));
        let mut s = State::default();
        s.host(FAPI, T).tunneled = true;
        s.host(FAPI, T).bad = Some(T);
        s.host(FAPI, T).rate = 0.6;
        // P3 at 40% x 0.6 = 24% < 25%: its own share binds
        assert_eq!(s.rest(FAPI, 570, P3, T), Ok(()));
        assert!(s.rest(FAPI, 10, P3, T).is_err());
    }

    #[test]
    fn a_waiting_higher_priority_holds_lower_ones_back() {
        let mut s = State::default();
        assert_eq!(s.rest(FAPI, 1, P3, T), Ok(()));
        s.host(FAPI, T).waiting[P1 as usize] = 1;
        assert!(s.rest(FAPI, 1, P3, T).is_err());
        assert!(s.rest(FAPI, 1, P2, T).is_err());
        assert_eq!(s.rest(FAPI, 1, P1, T), Ok(()));
        assert_eq!(s.rest(FAPI, 1, P0, T), Ok(()));
        // sockets too: a P0 opener waiting keeps a P2 one out
        s.host("fstream.binance.com", T).waiting[P0 as usize] = 1;
        assert!(s.open("fstream.binance.com", P2, false, T).is_err());
        assert_eq!(s.open("fstream.binance.com", P0, false, T), Ok(()));
    }

    #[test]
    fn aimd_halves_and_recovers() {
        let mut s = State::default();
        s.host(FAPI, T);
        let rate = |s: &State, t| s.hosts[FAPI].rate(t);
        s.limited(FAPI, false, None, T, 0.0);
        assert_eq!((rate(&s, T), s.level(FAPI, T + 10_000), s.level(FAPI, T + 60_000)), (0.5, 1, 0));
        // a second 429 inside 5 s is the same burst
        s.limited(FAPI, false, None, T + 1_000, 0.0);
        assert_eq!(rate(&s, T + 1_000), 0.5);
        s.limited(FAPI, false, None, T + 20_000, 0.0);
        assert_eq!(rate(&s, T + 20_000), 0.25);
        // +0.1 per clean minute, counted from the last bad event
        assert_eq!(rate(&s, T + 20_000 + 59_999), 0.25);
        assert!((rate(&s, T + 20_000 + 60_000) - 0.35).abs() < 1e-9);
        assert_eq!(rate(&s, T + 20_000 + 600_000), 1.0);
        // floor 1/16
        for i in 0..10 { s.limited(FAPI, false, None, T + 1_000_000 + i * 10_000, 0.0); }
        assert_eq!(rate(&s, T + 1_100_000), MIN_RATE);
        assert_eq!(s.level(FAPI, T + 1_100_000 + 3_600_000), 0);
    }

    #[test]
    fn usage_header_above_seventy_percent_slows_p2_p3() {
        let mut s = State::default();
        s.observe(FAPI, 1_600, 2_400, T);
        assert_eq!(s.hosts[FAPI].rate(T), 1.0);
        s.observe(FAPI, 1_690, 2_400, T + 10_000);
        assert_eq!(s.hosts[FAPI].rate(T + 10_000), 0.5);
        // the header's count (other processes on the IP) replaces a lower own count: even P0 waits for the window
        assert!(s.rest(FAPI, 1, P1, T + 10_000).is_err());
        assert_eq!(s.rest(FAPI, 1, P0, T + 10_000), Err(50_000));
        // P3 is paused at rate 0.5 even in a fresh window, P2 runs at half its share
        assert_eq!(s.rest(FAPI, 1, P3, T + 60_000), Err(1_000));
        assert_eq!(s.rest(FAPI, 540, P2, T + 60_000), Ok(()));
        assert!(s.rest(FAPI, 1, P2, T + 60_000).is_err());
        assert_eq!(s.level(FAPI, T + 60_000), 1);
    }

    #[test]
    fn breaker_backs_off_exponentially_and_bans_stop_the_venue() {
        let mut s = State::default();
        let h = "api.bybit.com";
        assert_eq!(s.limited(h, false, None, T, 0.0), T + 5_000);
        assert_eq!(s.limited(h, false, None, T + 6_000, 0.0), T + 6_000 + 10_000);
        assert_eq!(s.limited(h, false, None, T + 20_000, 1.0), T + 20_000 + 30_000);
        // the venue's own wait wins when longer
        assert_eq!(s.limited(h, false, Some(T + 300_000), T + 60_000, 0.0), T + 300_000);
        assert_eq!(s.level(h, T + 100_000), 4);
        // ten quiet minutes reset the strikes
        assert_eq!(s.limited(h, false, None, T + 2_000_000, 0.0), T + 2_005_000);
        // a ban: stated time, else 10 min doubling; it also stops paced socket opens of the venue
        let ws = "stream.bybit.com";
        assert_eq!(s.limited(h, true, None, T + 3_000_000, 0.5), T + 3_600_000);
        assert_eq!(s.open(ws, P0, false, T + 3_000_000), Err(600_000));
        assert_eq!(s.open(ws, P0, true, T + 3_000_000), Ok(()));
        assert_eq!(s.limited(h, true, None, T + 4_000_000, 0.5), T + 5_200_000);
        assert_eq!(s.paused(h, T + 5_000_000), 200_000);
        assert_eq!(s.open(ws, P0, false, T + 5_200_000), Ok(()));
        assert_eq!(s.stats(T + 5_200_000).hosts.iter().find(|x| x.host == h).map(|x| (x.http429, x.bans)), Some((5, 2)));
    }

    #[test]
    fn connection_cap_spans_connectors_and_storms_pause_opens() {
        let mut s = State::default();
        // Hyperliquid: 10 per IP -> P0 up to 8, P2 up to 5, whichever host (app WS, api WS, L3) opened them
        let (ui, api) = ("api-ui.hyperliquid.xyz", "api.hyperliquid.xyz");
        let mut t = T;
        for i in 0..5 { assert_eq!(s.open(if i % 2 == 0 { ui } else { api }, P2, false, t), Ok(()), "{i}"); t += 60_000 }
        assert_eq!(s.open(api, P2, false, t), Err(1_000));
        for _ in 0..3 { assert_eq!(s.open(ui, P0, false, t), Ok(())); t += 60_000 }
        assert_eq!(s.open(ui, P0, false, t), Err(1_000));
        // unpaced (direct mode) never waits but is counted
        assert_eq!(s.open(api, P0, true, t), Ok(()));
        assert_eq!(s.stats(t).venues[0].conns, 9);
        // 8 closes inside 10 s: paced opens of the venue wait 15..45 s
        for i in 0..7 { assert_eq!(s.close(ui, t + i * 1_000, 0.5), None) }
        assert_eq!(s.close(ui, t + 7_000, 0.5), Some(30_000));
        assert_eq!(s.open(ui, P0, false, t + 8_000), Err(29_000));
        assert_eq!(s.open(ui, P0, false, t + 37_000), Ok(()));
        assert_eq!(s.stats(t).venues[0].storms, 1);
    }

    #[test]
    fn p2_pays_more_per_token_when_slowed() {
        let mut s = State::default();
        let okx = "ws.okx.com"; // one open per second, burst 1
        assert_eq!(s.open(okx, P2, false, T), Ok(()));
        assert_eq!(s.open(okx, P2, false, T + 1_000), Ok(()));
        s.host(okx, T).slow(T + 1_000);
        // rate 0.5 on the socket host: a P2 open costs 2 tokens, so the next one waits 2 s, a P0 one 1 s after that
        assert_eq!(s.open(okx, P2, false, T + 2_000), Ok(()));
        assert_eq!(s.open(okx, P0, false, T + 3_000), Err(1_000));
        assert_eq!(s.open(okx, P0, false, T + 4_000), Ok(()));
        // per-IP sends: Coinbase 8/s at half rate
        let cb = "advanced-trade-ws.coinbase.com";
        assert_eq!(s.send(cb, P0, T), Ok(()));
        assert_eq!(s.send(cb, P0, T), Err(250));
        assert_eq!(s.send(cb, P0, T + 250), Ok(()));
        assert_eq!(s.send("fstream.binance.com", P2, T), Ok(()));
    }

    #[test]
    fn p0_is_never_shed() {
        let mut s = State::default();
        // floor rate, banned venue, full window: P0 REST still goes into an empty window and P0 opens only wait
        for i in 0..10 { s.limited(FAPI, false, None, T + i * 10_000, 0.0); }
        let t = T + 100_000;
        assert_eq!(s.hosts[FAPI].rate(t), MIN_RATE);
        assert_eq!(s.level(FAPI, t), 4);
        assert_eq!(s.rest(FAPI, 1_600, P0, t), Ok(()));
        assert!(matches!(s.rest(FAPI, 100, P0, t), Err(d) if d > 0 && d <= 60_000));
        assert_eq!(s.rest(FAPI, 1, P0, t + 60_000), Ok(()));
        assert!(s.rest(FAPI, 1, P3, t + 60_000).is_err());
    }

    #[tokio::test]
    async fn priority_is_task_local_and_p2_sheds() {
        assert_eq!(prio(), P1);
        assert_eq!(with_prio(P3, async { tokio::join!(async { prio() }).0 }).await, P3);
        assert_eq!(with_prio(P3, async { tokio::spawn(async { prio() }).await.unwrap() }).await, P1);
        // a host nobody else uses in this process: fill its window at P1, then P2 is refused at once
        let h = "shed.test.invalid";
        rest(h, Some(5)).await.unwrap();
        let e = with_prio(P2, rest(h, Some(1))).await.unwrap_err();
        assert!(e.downcast_ref::<Shed>().is_some(), "{e}");
        assert_eq!(stats().hosts.iter().find(|x| x.host == h).map(|x| x.shed), Some(1));
    }

    /// Governor cost per REST charge on the process-wide mutex:
    /// `cargo test --release --lib budget::tests::overhead -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn overhead() {
        let n = 2_000_000;
        let t = std::time::Instant::now();
        for i in 0..n { let _ = gov(|s| s.rest(if i % 2 == 0 { FAPI } else { "api.bybit.com" }, 0, P0, crate::now_ms())); }
        println!("rest charge: {:.0} ns/call", t.elapsed().as_nanos() as f64 / n as f64);
        let t = std::time::Instant::now();
        for _ in 0..n { let _ = gov(|s| s.send("fstream.binance.com", P0, crate::now_ms())); }
        println!("send check: {:.0} ns/call", t.elapsed().as_nanos() as f64 / n as f64);
    }
}
