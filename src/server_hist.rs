//! A13: chart history from the core server. In relay mode (an endpoint and a credential set) the past days of a base
//! come from the server's built symbol-day files (object storage behind the server's signed links, handed out by the relay)
//! instead of paging every venue's REST: one small request for the links, then a few files, the same for every venue
//! and timeframe of the chart, and no venue refuses this machine's region. Today (not built yet) still comes from the
//! venue, as before. The symbol-days carry the server's own series too (A15: book flow, heatmap, liquidations, algo
//! detections, predicted funding) and the base-days (A15 / A16) the option stats and signals, so the panes of relay mode
//! show the past days the app was closed for. Kept per base for 10 minutes in memory, and per venue-market (plus one
//! row for the base) on disk for the UTC day (the past days do not change within it but for a late backfill page): a
//! chart opened again loads from the disk.
//! Without a core server of one's own the same files come from the free public endpoint (`set_public`): one request per
//! day of a base, answered from Cloudflare's edge, no key. Live data never comes from it.

use anyhow::Context;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use depth_proto::hist::{BASE_MAGIC, BaseDay, Day, FP_MAGIC, Footprint, MAGIC};

use crate::agg::OptStat;
use crate::{Exchange, History, Kline, Market};

const DAY: i64 = 86_400_000;
/// the server builds 7 days back (DCS_BACKFILL_DAYS)
const DAYS: i64 = 7;
const KEEP: Duration = Duration::from_secs(600);

const PUBLIC_URL: &str = "https://data.depth.mtf.exchange/dhf";
/// A busy base's day is ~17 MB (BTC, 2026-12-23), most 3-9; past this the answer is not one.
const MAX_BUNDLE: usize = 64 << 20;
/// A download ends when nothing arrives for this long, however long the whole takes (a BTC week: 111 MB).
const STALL: Duration = Duration::from_secs(30);
static PUBLIC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Settings > General > Data sources: history from the public endpoint when no core server is set up (the app's default;
/// tools leave it off).
pub fn set_public(on: bool) { PUBLIC.store(on, std::sync::atomic::Ordering::Relaxed) }

/// History may come from a server: the user's own, else the public endpoint. Cheap (the UI thread asks).
pub fn on() -> bool { crate::relay::config().is_some() || PUBLIC.load(std::sync::atomic::Ordering::Relaxed) }

enum Source { Relay(crate::relay::Config, crate::relay::Credential), Public }

fn source() -> Option<Source> {
    match crate::relay::config().and_then(|c| Some(Source::Relay(c, crate::relay::credential()?))) {
        Some(s) => Some(s),
        None => PUBLIC.load(std::sync::atomic::Ordering::Relaxed).then_some(Source::Public),
    }
}

/// `on`, and the core server has its credential (reads the Keychain once: off the UI thread).
pub fn ready() -> bool { source().is_some() }

/// What one fetch of a base's past days gives: every venue-market's `History`, and the base-days (A15) as the option
/// stats per minute and the signals the server fired (`BaseRows`, the disk cache's shape).
#[derive(Default)]
pub struct Fetched { pub venues: HashMap<(Exchange, Market), History>, pub base: BaseRows, pub complete: bool }

/// A base's per-base series: (minute, option stats) and signals as (ts, kind, severity, dir, title, detail).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BaseRows { pub opt: Vec<(i64, OptStat)>, pub sig: Vec<(i64, String, u8, i8, String, String)> }

impl BaseRows {
    /// The signals as the feed takes them (`quant::intern` makes the kinds static; the set is small and fixed).
    pub fn signals(&self) -> Vec<crate::quant::Signal> {
        self.sig.iter().map(|(ts, kind, severity, dir, title, detail)| crate::quant::Signal {
            ts: *ts, kind: crate::quant::intern(kind), severity: *severity, dir: *dir, title: title.clone(), detail: detail.clone() }).collect()
    }
}

type Slot = Arc<tokio::sync::OnceCell<(Instant, Arc<Fetched>)>>;
static CACHE: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);

fn today_ms() -> i64 { crate::now_ms().div_euclid(DAY) * DAY }
/// `CACHE_V` goes up whenever what a cached day holds changes: a blob of an older build decodes fine (serde defaults)
/// but lacks the newer series, and was served as complete (flow / heat history missing after an upgrade, 2026-11-03)
const CACHE_V: u32 = 3;
fn disk_key(base: &str, ex: Exchange, m: Market) -> String { format!("srv{CACHE_V}:{}:{ex:?}:{m:?}:{}", base.to_uppercase(), today_ms()) }
fn base_key(base: &str) -> String { format!("srv{CACHE_V}:{}:base:{}", base.to_uppercase(), today_ms()) }
/// Set once today's past-days fetch of a base succeeded: a venue-market (or base rows) missing from the disk cache then
/// has none on the server, instead of a reason to download the whole week again (every launch waited 8-30 s for the
/// 153 files of a market the venue does not list, Lighter spot HYPE, and the chart's history with it, 2026-11-11).
fn done_key(base: &str) -> String { format!("srv{CACHE_V}:{}:done:{}", base.to_uppercase(), today_ms()) }
fn fetched_today(base: &str) -> bool { crate::db::hist_get(&done_key(base)).is_some() }

/// The server's 1 m history of `base` on `ex` / `market` up to the start of today, or None (no server in use, it
/// holds none, or it failed: the caller pages the venue as before). Today's recorded series come apart
/// (`today`), so a chart never waits for them.
pub async fn days(ex: Exchange, market: Market, base: &str) -> Option<History> {
    if let Some(h) = crate::db::hist_get(&disk_key(base, ex, market)).and_then(|b| History::decode(&b)) { return Some(h) }
    if fetched_today(base) { return None }
    let all = fetched(base).await?;
    all.venues.get(&(ex, market)).filter(|h| !h.klines.is_empty()).cloned()
}

/// `days` without fetching: Some(Some) on disk, Some(None) known to be none (today's fetch is done and lacks it), None
/// not known yet (the week's download has not run today: 20-30 s through the user's network, so a chart does not
/// wait for it, `cached_history` adds it when it lands).
pub fn days_cached(ex: Exchange, market: Market, base: &str) -> Option<Option<History>> {
    if let Some(h) = crate::db::hist_get(&disk_key(base, ex, market)).and_then(|b| History::decode(&b)) { return Some(Some(h)) }
    fetched_today(base).then_some(None)
}

static TODAY: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);
const KEEP_TODAY: Duration = Duration::from_secs(180);

/// Today's symbol-day files of `base` so far: the compute box rebuilds them every 5 minutes for the bases relay clients
/// asked for within a day (a base nobody asked for has none until its next pass). Never on disk (they grow), kept 3
/// minutes in memory, one fetch per base shared by every venue and timeframe. The engine adds their heatmap, algos and
/// footprint (`Agg::add_recorded`) when they arrive.
/// Its book flow, liquidations and predicted funding join the chart history with its candles (`cached_history`); a
/// today that misses the history's 10 s wait still fills the seeded bars' flow (`Agg::add_recorded`).
/// ponytail: a late today adds no liquidations or predicted funding (sums, not replaceable); fold them in if needed
/// Today's files of `base` if a `today` fetch has already finished, without waiting or fetching.
pub fn today_now(base: &str) -> Option<Arc<Fetched>> {
    TODAY.lock().unwrap().as_ref()?.get(&base.to_uppercase())?.get().map(|(_, f)| f.clone())
}

pub async fn today(base: &str) -> Option<Arc<Fetched>> {
    if !on() { return None }
    let slot = {
        let mut g = TODAY.lock().unwrap();
        let s = g.get_or_insert_with(Default::default).entry(base.to_uppercase()).or_default();
        if s.get().is_some_and(|(at, _)| at.elapsed() >= KEEP_TODAY) { *s = Slot::default() }
        s.clone()
    };
    // filled on the history runtime: a caller that stops waiting (the engine's 10 s) does not cancel the fetch, the
    // next caller gets it instead of starting another
    let base = base.to_string();
    rt().spawn(async move { slot.get_or_init(|| async {
        let r = on_rt(&base, today_ms(), today_ms() + DAY).await;
        if let Err(e) = &r { eprintln!("[server history] {base} today: {e:#}") }
        (Instant::now(), Arc::new(r.unwrap_or_default()))
    }).await.1.clone() }).await.ok()
}

/// The server's base-days of `base` up to the start of today (option stats per minute, the signals it fired), or
/// None as `days`.
pub async fn base(base: &str) -> Option<BaseRows> {
    if let Some(r) = crate::db::hist_get(&base_key(base)).and_then(|b| rmp_serde::from_slice(&b).ok()) { return Some(r) }
    if fetched_today(base) { return None }
    let all = fetched(base).await?;
    Some(all.base.clone()).filter(|b| !(b.opt.is_empty() && b.sig.is_empty()))
}

/// One fetch per base (shared by every venue, timeframe and the base rows asking meanwhile), kept 10 minutes; what
/// it got goes to the disk cache per venue-market and per base for the UTC day.
async fn fetched(base: &str) -> Option<Arc<Fetched>> {
    if !on() { return None }
    let slot = {
        let mut g = CACHE.lock().unwrap();
        let m = g.get_or_insert_with(Default::default);
        let s = m.entry(base.to_uppercase()).or_default();
        // a stale entry is replaced; the in-flight one is shared by every venue and timeframe asking meanwhile
        if s.get().is_some_and(|(at, _)| at.elapsed() >= KEEP) { *s = Slot::default() }
        s.clone()
    };
    let base = base.to_string();
    rt().spawn(async move { slot.get_or_init(|| async {
        let base = base.as_str();
        let r = on_rt(base, today_ms() - DAYS * DAY, today_ms()).await;
        if let Err(e) = &r { eprintln!("[server history] {base}: {e:#}") }
        let f = r.unwrap_or_default();
        // a fetch that lost files (64 of 153 through the proxy, 2026-11-11) serves this run from memory (KEEP) but
        // goes to no disk cache: cached, its missing days stayed missing until the next UTC day
        if !f.complete { return (Instant::now(), Arc::new(f)) }
        // one day's rows per base (a few MB each with the heatmap): this base's other days and older versions go
        if !f.venues.is_empty() { crate::db::hist_keep_today(&format!("srv{CACHE_V}"), &base.to_uppercase(), &today_ms().to_string()) }
        for ((ex, m), h) in &f.venues {
            if let Some(b) = h.encode().filter(|_| !h.klines.is_empty()) { crate::db::hist_put(&disk_key(base, *ex, *m), &b) }
        }
        if !(f.base.opt.is_empty() && f.base.sig.is_empty()) && let Ok(b) = rmp_serde::to_vec(&f.base) { crate::db::hist_put(&base_key(base), &b) }
        // last, after every venue-market it got is on disk: a failed or partial fetch sets nothing and is tried again
        crate::db::hist_put(&done_key(base), b"1");
        (Instant::now(), Arc::new(f))
    }).await.1.clone() }).await.ok()
}

/// One client for every history download: HTTP/2 multiplexes a fetch's files on one connection to the data host and
/// it stays open between fetches (a new connection from this Mac took ~1.3 s, 2026-11-04).
fn http() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| reqwest::Client::builder().timeout(Duration::from_secs(30)).pool_idle_timeout(Duration::from_secs(600)).build().expect("http client"))
}

/// The runtime every server-history fetch runs on: the links sockets and the data host's pooled connection belong to
/// the runtime that opened them, and an engine's runtime ends at every base switch (so did they: each switch paid a new
/// connection, 1-2.5 s).
fn rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("server-hist").enable_all().build().expect("server history runtime"))
}

async fn on_rt(base: &str, from: i64, to: i64) -> anyhow::Result<Fetched> {
    let base = base.to_string();
    rt().spawn(async move {
        match source().context("no credential")? {
            Source::Relay(cfg, cred) => fetch(&cfg, &cred, &base, from, to).await,
            Source::Public => fetch_public(&base, from, to).await,
        }
    }).await?
}

/// Starts `warm` on the history runtime (from anywhere, once per run).
pub fn warm_up() { rt().spawn(warm()); }

/// Opens both links sockets and the data host's connection before the first base needs them (a new connection from
/// this Mac costs 1-2.5 s: TCP, TLS and the WebSocket upgrade through the user's proxy). Once per run.
async fn warm() {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if DONE.swap(true, std::sync::atomic::Ordering::Relaxed) { return }
    let (Some(cfg), Some(cred)) = (crate::relay::config(), crate::relay::credential()) else { return };
    // BTC's today links (no file is fetched); the second request gets the other socket
    let open = || crate::relay::history_links(&cfg, &cred, "BTC", &[Market::Perp], &[], today_ms(), today_ms() + DAY);
    let (a, _) = tokio::join!(open(), open());
    // the data host is whatever the links name
    if let Some(url) = a.ok().and_then(|(l, _)| l.into_iter().next()).map(|l| l.4)
        && let Ok(u) = reqwest::Url::parse(&url) { let _ = http().head(format!("{}://{}/", u.scheme(), u.host_str().unwrap_or_default())).send().await; }
}

async fn fetch(cfg: &crate::relay::Config, cred: &crate::relay::Credential, base: &str, from: i64, to: i64) -> anyhow::Result<Fetched> {
    let t0 = Instant::now();
    let (links, base_links) = crate::relay::history_links(cfg, cred, base, &[Market::Spot, Market::Perp], &[], from, to).await?;
    let t_links = t0.elapsed();
    // all at once (48 files: 8 at a time was 6 round trips of ~0.4 s each, at once ~2 s), straight to Cloudflare (not
    // through Settings > Proxy, like the relay)
    let http = http();
    // one retry: through the user's network a week's 153 files at once ran into the 30 s timeout (64 / 81 of 153 arrived,
    // 2026-11-11); by the retry the rest are done and the file has the bandwidth to itself
    let get = |url: String| { let http = http.clone(); async move {
        let once = || async { http.get(url.as_str()).send().await.ok()?.error_for_status().ok()?.bytes().await.ok() };
        match once().await { Some(b) => Some(b), None => once().await }
    } };
    // a `.fp.` link is a footprint file (A33), the rest symbol-days
    let gets = links.iter().map(|(ex, m, _, day, url)| { let (g, fp) = (get(url.clone()), url.contains(".fp.")); async move {
        let b = g.await?;
        Some((*ex, *m, *day, if fp { of_fp(&Footprint::decode(&b)?) } else { of_day(&Day::decode(&b)?) }))
    } });
    let bgets = base_links.iter().map(|(_, day, url)| { let g = get(url.clone()); async move { Some((*day, BaseDay::decode(&g.await?)?)) } });
    let (got, bgot) = tokio::join!(futures_util::future::join_all(gets), futures_util::future::join_all(bgets));
    crate::sys::append_log("history.log", &format!("{} {base} files {}..{}: links {} in {:.2} s, {} of {} files in {:.2} s\n", crate::now_ms(), from, to,
        links.len() + base_links.len(), t_links.as_secs_f64(), got.iter().flatten().count() + bgot.iter().flatten().count(), links.len() + base_links.len(), (t0.elapsed() - t_links).as_secs_f64()));
    let complete = got.iter().all(Option::is_some) && bgot.iter().all(Option::is_some);
    Ok(merged(got.into_iter().flatten().collect(), bgot.into_iter().flatten().collect(), complete))
}

type SymbolDays = Vec<(Exchange, Market, i64, History)>;
type BaseDays = Vec<(i64, BaseDay)>;

async fn fetch_public(base: &str, from: i64, to: i64) -> anyhow::Result<Fetched> {
    let base = base.to_uppercase();
    // the endpoint serves plain names only: any other has no files there, which is an answer
    if base.len() > 32 || !base.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)) { return Ok(Fetched { complete: true, ..Fetched::default() }) }
    let t0 = Instant::now();
    let days = futures_util::future::join_all((from..to).step_by(DAY as usize).map(|day| { let base = &base; async move {
        match public_day(base, day).await {
            Ok(b) => Ok(b),
            Err(_) => { tokio::time::sleep(Duration::from_secs(2)).await; public_day(base, day).await }
        }
    } })).await;
    let (mut got, mut bgot, mut failed, mut bytes) = (vec![], vec![], 0, 0);
    for d in &days {
        match d.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).and_then(|b| { bytes += b.len(); unbundle(b) }) {
            Ok((g, b)) => { got.extend(g); bgot.extend(b) }
            Err(e) => { failed += 1; eprintln!("[server history] {base}: {e:#}") }
        }
    }
    crate::sys::append_log("history.log", &format!("{} {base} public {from}..{to}: {} files, {:.1} MB, {failed} of {} days failed, {:.2} s\n", crate::now_ms(),
        got.len() + bgot.len(), bytes as f64 / 1e6, days.len(), t0.elapsed().as_secs_f64()));
    Ok(merged(got, bgot, failed == 0))
}

/// One day of `base`, through Settings > Proxy as any other request; empty when the endpoint has none.
async fn public_day(base: &str, day: i64) -> anyhow::Result<Vec<u8>> {
    let date = crate::trade::okx::iso(day)[..10].replace('-', "");
    let get = crate::ws::http().get(format!("{PUBLIC_URL}/{base}/{date}")).timeout(Duration::from_secs(1800)).send();
    let r = tokio::time::timeout(STALL, get).await.context("no answer")??;
    if r.status() == reqwest::StatusCode::NOT_FOUND { return Ok(vec![]) }
    let (mut r, mut b) = (r.error_for_status()?, vec![]);
    while let Some(c) = tokio::time::timeout(STALL, r.chunk()).await.context("stalled")?? {
        if b.len() + c.len() > MAX_BUNDLE { anyhow::bail!("{date}: over {} MB", MAX_BUNDLE >> 20) }
        b.extend_from_slice(&c);
    }
    Ok(b)
}

/// A bundle's symbol-days and footprints, and its base-days; a venue or kind of file this build does not know is skipped.
fn unbundle(b: &[u8]) -> anyhow::Result<(SymbolDays, BaseDays)> {
    let of = |s: &depth_proto::Symbol| Some((*Exchange::ALL.get(s.ex as usize)?, *crate::relay::MARKETS.get(s.market as usize)?));
    let (mut got, mut bgot) = (vec![], vec![]);
    for f in depth_proto::hist::bundle(b).context("bundle cut short")? {
        if f.starts_with(MAGIC) {
            let d = Day::decode(f).context("bad symbol-day")?;
            if let Some((ex, m)) = of(&d.symbol) { got.push((ex, m, d.day, of_day(&d))) }
        } else if f.starts_with(FP_MAGIC) {
            let d = Footprint::decode(f).context("bad footprint")?;
            if let Some((ex, m)) = of(&d.symbol) { got.push((ex, m, d.day, of_fp(&d))) }
        } else if f.starts_with(BASE_MAGIC) {
            let d = BaseDay::decode(f).context("bad base-day")?;
            bgot.push((d.day, d));
        }
    }
    Ok((got, bgot))
}

fn merged(mut got: SymbolDays, mut bgot: BaseDays, complete: bool) -> Fetched {
    got.sort_by_key(|g| g.2);
    let mut out = Fetched { complete, ..Fetched::default() };
    for (ex, m, _, h) in got {
        let o = out.venues.entry((ex, m)).or_default();
        o.klines.extend(h.klines);
        o.oi.extend(h.oi);
        o.funding.extend(h.funding);
        o.long_short.extend(h.long_short);
        o.flow.extend(h.flow);
        o.heat.extend(h.heat);
        o.liq.extend(h.liq);
        o.funding_pred.extend(h.funding_pred);
        o.algo.extend(h.algo);
        o.fp.extend(h.fp);
    }
    bgot.sort_by_key(|b| b.0);
    for (_, d) in &bgot { of_base_day(d, &mut out.base) }
    // the markets' base-days repeat a minute's option stats: one per minute
    out.base.opt.sort_by_key(|x| x.0);
    out.base.opt.dedup_by_key(|x| x.0);
    out.base.sig.sort_by_key(|x| x.0);
    out
}

/// A footprint file as History rows (A33).
fn of_fp(f: &Footprint) -> History {
    let r = &f.rows;
    History { fp: (0..r.len()).map(|i| (r.t[i], r.v[0][i], r.v[1][i], r.v[2][i])).collect(), ..Default::default() }
}

/// One symbol-day as a 1 m History: bars [o, h, l, c, vol, buy_vol], oi [oi, oi_usd], hourly funding, ls [kind,
/// ratio, long_pct] (the accounts ratio, kind 0, as the venues' own series), mark's predicted funding, and the
/// server's own series: liquidations, book flow, algo detections, the heatmap (`hist.rs` for the columns).
fn of_day(d: &Day) -> History {
    let c = &d.bar;
    let klines = (0..c.len()).map(|i| Kline { t: c.t[i], o: c.v[0][i], h: c.v[1][i], l: c.v[2][i], c: c.v[3][i], vol: c.v[4][i],
        buy: Some(c.v[5][i]).filter(|b| b.is_finite()) }).collect();
    let pairs = |t: &[i64], v: &[f64]| t.iter().copied().zip(v.iter().copied()).filter(|x| x.1.is_finite()).collect::<Vec<_>>();
    let ls = &d.ls;
    let (f, l, a) = (&d.flow, &d.liq, &d.algo);
    let flow = (0..f.len()).filter(|&i| f.v.iter().all(|c| c[i].is_finite()))
        .map(|i| (f.t[i], crate::agg::Flow { add_bid: f.v[0][i], add_ask: f.v[1][i], rm_bid: f.v[2][i], rm_ask: f.v[3][i], ofi: f.v[4][i] })).collect();
    let liq = (0..l.len()).filter(|&i| l.v[0][i].is_finite() && l.v[1][i].is_finite()).map(|i| (l.t[i], l.v[0][i], l.v[1][i], l.v[2][i] == 1.0)).collect();
    let algo = (0..a.len()).map(|i| crate::algoscan::AlgoHist { clip: a.v[0][i] == 1.0, buy: a.v[1][i] == 1.0, px: a.v[2][i], qty: a.v[3][i], count: a.v[4][i] as u32,
        period_ms: a.v[5][i], shown_max: if a.v[6][i].is_finite() { a.v[6][i] } else { 0.0 }, first: a.v[7][i] as i64, last: a.v[8][i] as i64 }).collect();
    let heat = d.heat.columns().map(|(t, bin, lo, q)| (t, bin, lo, q.to_vec())).collect();
    History { klines, oi: pairs(&d.oi.t, &d.oi.v[0]), funding: pairs(&d.funding.t, &d.funding.v[0]),
        long_short: (0..ls.len()).filter(|&i| ls.v[0][i] == 0.0).map(|i| (ls.t[i], ls.v[1][i])).collect(), taker: vec![],
        flow, heat, liq, funding_pred: pairs(&d.mark.t, &d.mark.v[2]), algo, fp: vec![] }
}

/// One base-day's option stats (iv30, rr25 per minute) and signals [severity, dir, score, precision, n, horizon]
/// with their texts into `out`.
fn of_base_day(d: &BaseDay, out: &mut BaseRows) {
    let o = &d.opt;
    let fin = |x: f64| x.is_finite().then_some(x);
    out.opt.extend((0..o.len()).filter_map(|i| { let s = OptStat { iv30: fin(o.v[0][i]), rr25: fin(o.v[1][i]) }; (s.iv30.is_some() || s.rr25.is_some()).then_some((o.t[i], s)) }));
    let s = &d.signal;
    out.sig.extend((0..s.len()).map(|i| { let [kind, title, detail] = d.text(i); (s.t[i], kind.to_string(), s.v[0][i] as u8, s.v[1][i] as i8, title.to_string(), detail.to_string()) }));
}

/// 1 m candles as `tf`-minute ones (open time on the tf grid, as the venues stamp theirs).
pub fn rollup(k: &[Kline], tf: u32) -> Vec<Kline> {
    if tf <= 1 { return k.to_vec() }
    let step = tf as i64 * 60_000;
    let mut out: Vec<Kline> = vec![];
    for x in k {
        let t = x.t - x.t.rem_euclid(step);
        match out.last_mut() {
            Some(b) if b.t == t => {
                (b.h, b.l, b.c, b.vol) = (b.h.max(x.h), b.l.min(x.l), x.c, b.vol + x.vol);
                b.buy = b.buy.zip(x.buy).map(|(a, c)| a + c);
            }
            _ => out.push(Kline { t, ..x.clone() }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollup_groups_on_the_tf_grid() {
        let k = |m: i64, o: f64, h: f64, l: f64, c: f64, buy: Option<f64>| Kline { t: m * 60_000, o, h, l, c, vol: 1.0, buy };
        let one = [k(3, 10.0, 11.0, 9.0, 10.5, Some(0.5)), k(4, 10.5, 12.0, 10.0, 11.0, Some(0.25)), k(5, 11.0, 11.5, 8.0, 9.0, None)];
        let five = rollup(&one, 5);
        assert_eq!(five.len(), 2);
        assert_eq!((five[0].t, five[0].o, five[0].h, five[0].l, five[0].c, five[0].vol, five[0].buy), (0, 10.0, 12.0, 9.0, 11.0, 2.0, Some(0.75)));
        assert_eq!((five[1].t, five[1].o, five[1].c, five[1].buy), (300_000, 11.0, 9.0, None));
        assert_eq!(rollup(&one, 1).len(), 3);
    }

    #[test]
    fn a_day_file_becomes_a_history() {
        let mut d = Day::default();
        d.bar.push(60_000, [1.0, 2.0, 0.5, 1.5, 10.0, 4.0]);
        d.oi.push(60_000, [100.0, f64::NAN]);
        d.funding.push(0, [0.0001]);
        d.ls.push(60_000, [0.0, 1.2, 0.55]);
        d.ls.push(60_000, [1.0, 9.9, f64::NAN]);
        d.mark.push(60_500, [1.4, f64::NAN, 1e-5]);
        d.liq.push(61_000, [1.2, 0.3, 1.0]);
        d.liq.push(62_000, [1.1, 0.2, 0.0]);
        d.flow.push(60_000, [1.0, 2.0, 3.0, 4.0, -0.5]);
        d.algo.push(70_000, [1.0, 0.0, 68_000.5, 0.25, 12.0, 1_000.0, f64::NAN, 1_000.0, 69_000.0]);
        d.heat.push(60_000, 0.5, 10, &[1.0, 0.0, 2.5]);
        let h = of_day(&Day::decode(&d.encode().unwrap()).unwrap());
        assert_eq!((h.klines.len(), h.klines[0].c, h.klines[0].buy), (1, 1.5, Some(4.0)));
        assert_eq!((&h.oi, &h.funding, &h.long_short), (&vec![(60_000, 100.0)], &vec![(0, 0.0001)], &vec![(60_000, 1.2)]));
        assert_eq!(h.funding_pred, vec![(60_500, 1e-5)]);
        assert_eq!(h.liq, vec![(61_000, 1.2, 0.3, true), (62_000, 1.1, 0.2, false)]);
        assert_eq!(h.flow, vec![(60_000, crate::agg::Flow { add_bid: 1.0, add_ask: 2.0, rm_bid: 3.0, rm_ask: 4.0, ofi: -0.5 })]);
        assert_eq!(h.algo, vec![crate::algoscan::AlgoHist { clip: true, buy: false, px: 68_000.5, qty: 0.25, count: 12, period_ms: 1_000.0, shown_max: 0.0, first: 1_000, last: 69_000 }]);
        assert_eq!(h.heat, vec![(60_000, 0.5, 10, vec![1.0, 0.0, 2.5])]);
        // the series survive the disk cache and land in the bars
        let h = History::decode(&h.encode().unwrap()).unwrap();
        let bars = crate::agg::history_bars(&h);
        assert_eq!((bars[0].flow.ofi, bars[0].liq_long, bars[0].liq_short, bars[0].funding_h), (-0.5, 0.2, 0.3, Some(1e-5)));
    }

    #[test]
    fn a_public_bundle_becomes_the_same_history() {
        let sym = |ex: Exchange| depth_proto::Symbol { ex: ex as i32, market: 2, symbol: "BTCUSDT".into(), ..Default::default() };
        let day = |d: i64, ex: Exchange, c: f64| {
            let mut x = Day { day: d, symbol: sym(ex), ..Default::default() };
            x.bar.push(d, [1.0, 2.0, 0.5, c, 10.0, 4.0]);
            x.encode().unwrap()
        };
        let mut fp = Footprint { day: 0, symbol: sym(Exchange::Binance), ..Default::default() };
        fp.rows.push(0, [1.5, 3.0, 1.0]);
        let mut b = BaseDay { day: 0, market: 2, base: "BTC".into(), ..Default::default() };
        b.opt.push(0, [0.45, -0.02]);
        let mut unknown = Day { symbol: depth_proto::Symbol { ex: 999, ..sym(Exchange::Binance) }, ..Default::default() };
        unknown.bar.push(0, [1.0; 6]);
        let files = [day(DAY, Exchange::Binance, 1.5), day(0, Exchange::Binance, 1.0), day(0, Exchange::Okx, 7.0), fp.encode().unwrap(), b.encode().unwrap(), unknown.encode().unwrap(), b"NEW1....".to_vec()];
        let wire: Vec<u8> = files.iter().flat_map(|f| (f.len() as u32).to_le_bytes().into_iter().chain(f.iter().copied())).collect();
        let (got, bgot) = unbundle(&wire).unwrap();
        let all = merged(got, bgot, true);
        assert_eq!(all.venues.len(), 2);
        let h = &all.venues[&(Exchange::Binance, Market::Perp)];
        assert_eq!(h.klines.iter().map(|k| (k.t, k.c)).collect::<Vec<_>>(), [(0, 1.0), (DAY, 1.5)], "in day order");
        assert_eq!((h.fp.as_slice(), all.base.opt.len()), (&[(0, 1.5, 3.0, 1.0)][..], 1));
        assert!(unbundle(&wire[..wire.len() - 1]).is_err(), "cut short");
        assert!(unbundle(&[]).unwrap().0.is_empty());
    }

    #[test]
    fn a_base_day_file_becomes_opt_stats_and_signals() {
        let mut d = BaseDay { day: 0, market: 2, base: "BTC".into(), ..Default::default() };
        d.opt.push(0, [0.45, -0.02]);
        d.opt.push(60_000, [f64::NAN, f64::NAN]);
        d.push_signal(5, ["oi_spike", "OI spike", "OI +3.1% in 5 m"], [2.0, -1.0, 3.4, 0.61, 41.0, 3_600_000.0]);
        let mut rows = BaseRows::default();
        of_base_day(&BaseDay::decode(&d.encode().unwrap()).unwrap(), &mut rows);
        assert_eq!(rows.opt, vec![(0, OptStat { iv30: Some(0.45), rr25: Some(-0.02) })]);
        assert_eq!(rows.sig, vec![(5, "oi_spike".into(), 2, -1, "OI spike".into(), "OI +3.1% in 5 m".into())]);
        let s = rows.signals();
        assert_eq!((s[0].kind, s[0].severity, s[0].dir, s[0].title.as_str()), ("oi_spike", 2, -1, "OI spike"));
        assert_eq!(rmp_serde::from_slice::<BaseRows>(&rmp_serde::to_vec(&rows).unwrap()).unwrap(), rows);
    }
}

#[cfg(test)]
mod live {
    /// DEPTH_LIVE=1: the real server's history of HYPE (the Keychain credential, the production endpoint)
    #[tokio::test]
    #[ignore]
    async fn live_days() {
        crate::relay::set(Some(crate::relay::Config { endpoint: std::env::var("T1_RELAY").unwrap() }));
        let t = std::time::Instant::now();
        let (cfg, cred) = (crate::relay::config().unwrap(), crate::relay::credential().unwrap());
        let now = crate::now_ms();
        let (links, _) = crate::relay::history_links(&cfg, &cred, "HYPE", &[crate::Market::Spot, crate::Market::Perp], &[], now - 8 * super::DAY, now).await.unwrap();
        let mut by: std::collections::BTreeMap<String, usize> = Default::default();
        for (ex, m, sym, _, url) in &links { *by.entry(format!("{ex:?} {m:?} {sym} {}", url.split('/').nth(5).unwrap_or(""))).or_default() += 1 }
        for (k, n) in by { println!("link {k}: {n}") }
        crate::tunnel::set(Some(&std::env::var("T1_RELAY").unwrap()));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let sub = crate::Sub { market: crate::Market::Perp, base: "HYPE".into(), quote: "USDT".into() };
        let r = crate::ex::history_tf(crate::Exchange::Binance, &sub, 60, 200).await;
        println!("tunnel proxy {:?}; binance perp 1h via REST: {:?}", crate::tunnel::proxy(), r.as_ref().map(|h| (h.klines.len(), h.oi.len())).map_err(|e| format!("{e:#}").chars().take(160).collect::<String>()));
        let r = crate::ex::history_tf(crate::Exchange::Binance, &sub, 60, 200).await;
        println!("again: {:?}", r.as_ref().map(|h| (h.klines.len(), h.oi.len())).map_err(|e| format!("{e:#}").chars().take(160).collect::<String>()));
        for (ex, m) in [(crate::Exchange::Binance, crate::Market::Perp), (crate::Exchange::Bybit, crate::Market::Perp), (crate::Exchange::Okx, crate::Market::Perp)] {
            let h = super::days(ex, m, "HYPE").await;
            println!("{ex:?} {m:?}: {:?} bars, {:?} oi, first {:?}, last {:?}, {:?}", h.as_ref().map(|h| h.klines.len()), h.as_ref().map(|h| h.oi.len()),
                h.as_ref().and_then(|h| h.klines.first().map(|k| k.t)), h.as_ref().and_then(|h| h.klines.last().map(|k| k.t)), t.elapsed());
        }
    }
}
