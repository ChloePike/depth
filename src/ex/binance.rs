//! Binance: spot/margin on stream.binance.com, USDT-M perps on fstream, options on eoptions.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Binance, market: sub.market, tx };
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    let s = sym.to_lowercase();
    match sub.market {
        // margin shares the spot book (Spot streams it), so Margin opens nothing; borrow rates need the user's key and
        // are read by the engine (Engine::spawn_borrow, trade::spot::borrow_rates)
        Market::Margin => vec![],
        Market::Spot => {
            let url = format!("wss://stream.binance.com:9443/stream?streams={s}@trade/{s}@bookTicker");
            let depth = format!("wss://stream.binance.com:9443/stream?streams={s}@depth@100ms");
            let snap = format!("https://api.binance.com/api/v3/depth?symbol={sym}&limit=1000");
            let (e1, sym1) = (e.clone(), sym.clone());
            vec![
                tokio::spawn(ws::run(Spec::new(format!("binance {:?}", sub.market), url), move |f| on_spot(&e, &sym, f))),
                tokio::spawn(diff_depth(e1, sym1, format!("binance {:?} depth", sub.market), depth, snap, false)),
            ]
        }
        Market::Perp => {
            // Futures streams are split: book data on /public, trades/mark/liquidations on /market.
            // The legacy root path still accepts connections but no longer pushes these streams.
            let public = format!("wss://fstream.binance.com/public/stream?streams={s}@bookTicker");
            let depth = format!("wss://fstream.binance.com/public/stream?streams={s}@depth@100ms");
            let snap = format!("https://fapi.binance.com/fapi/v1/depth?symbol={sym}&limit=1000");
            let market = format!("wss://fstream.binance.com/market/stream?streams={s}@aggTrade/{s}@markPrice@1s/{s}@forceOrder");
            let (e1, e2, e3, sym1, sym2, sym3) = (e.clone(), e.clone(), e.clone(), sym.clone(), sym.clone(), sym.clone());
            // funding interval in hours, 0 until fundingInfo has been fetched; the public stream carries no funding
            let (hours, none) = (Arc::new(AtomicU32::new(0)), AtomicU32::new(0));
            let (e4, sym4) = (e.clone(), sym.clone());
            vec![
                tokio::spawn(diff_depth(e4, sym4, "binance perp depth".into(), depth, snap, true)),
                tokio::spawn(ws::run(Spec::new("binance perp public", public), move |f| on_perp(&e, &sym, &none, f))),
                tokio::spawn(funding_interval(sym1.clone(), hours.clone())),
                tokio::spawn(ws::run(Spec::new("binance perp market", market), move |f| on_perp(&e1, &sym1, &hours, f))),
                tokio::spawn(ws::poll("binance oi".into(), Duration::from_secs(5), move || poll_oi(e2.clone(), sym2.clone()))),
                tokio::spawn(ws::poll("binance ls".into(), Duration::from_secs(60), move || poll_ls(e3.clone(), sym3.clone()))),
            ]
        }
        Market::Option => {
            // Options moved from nbstream/eoptions (now 404) to fstream /market, keyed by underlying pair.
            let u = sub.base.to_uppercase();
            // Mark/greeks are on /market, option trades on /public.
            let market = format!("wss://fstream.binance.com/market/stream?streams={s}@optionMarkPrice");
            let public = format!("wss://fstream.binance.com/public/stream?streams={s}@optionTrade");
            let (e1, e2, u2) = (e.clone(), e.clone(), u.clone());
            vec![
                tokio::spawn(ws::run(Spec::new("binance option market", market), move |f| on_option(&e, f))),
                // option trades are sparse (SOL / ETH go minutes without one: the 60 s idle cut reconnected ~every
                // 65 s on the core server, 110 times in 2 h); liveness is the mark stream's job
                tokio::spawn(ws::run(Spec { idle: Duration::from_secs(900), ..Spec::new("binance option public", public) }, move |f| on_option(&e1, f))),
                tokio::spawn(ws::poll("binance optinfo".into(), Duration::from_secs(600), move || poll_option_info(e2.clone(), u2.clone()))),
            ]
        }
    }
}

/// A chart cell's light feed (the app's extra symbols in direct mode) on one socket, no depth book (no REST poll
/// either): a perp's aggregate trades and mark price, or (`Market::Spot`) a spot pair's trades and best bid / ask.
/// `sub` in Binance naming (`ex::venue_sub`).
pub fn spawn_trades(sub: &Sub, tx: Tx) -> JoinHandle<()> {
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    let s = sym.to_lowercase();
    if sub.market == Market::Spot {
        let e = Emit { ex: Exchange::Binance, market: Market::Spot, tx };
        let url = format!("wss://stream.binance.com:9443/stream?streams={s}@trade/{s}@bookTicker");
        return tokio::spawn(ws::run(Spec::new("binance spot trades", url), move |f| on_spot(&e, &sym, f)));
    }
    let e = Emit { ex: Exchange::Binance, market: Market::Perp, tx };
    let url = format!("wss://fstream.binance.com/market/stream?streams={s}@aggTrade/{s}@markPrice@1s");
    // no funding interval fetched: the mark carries no funding rate
    let none = AtomicU32::new(0);
    tokio::spawn(ws::run(Spec::new("binance perp trades", url), move |f| on_perp(&e, &sym, &none, f)))
}

/// Full-depth book: diff stream + REST snapshot (1000 levels; weight 20 futures / 50 spot, once
/// per connection), validated with Binance's sequencing rules. Futures: each event's `pu` must
/// equal the previous `u`; spot: `U` must be previous `u + 1`. Any gap resyncs from scratch.
async fn diff_depth(e: Emit, sym: String, name: String, url: String, snap_url: String, futures: bool) {
    loop {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(i64, Value)>();
        let spec = Spec::new(name.clone(), url.clone());
        let session = tokio::spawn(async move {
            let r = ws::once(&spec, move |f| match unwrap(f) { Some((_, d)) => tx.send((ws::recv_ms(), d)).is_ok(), None => true }).await;
            if let Err(err) = r { eprintln!("[{}] {err:#}", spec.name); }
        });
        // the snapshot must be newer than the first buffered event: wait for one first
        let Some((hr, head)) = rx.recv().await else { session.abort(); tokio::time::sleep(Duration::from_secs(2)).await; continue };
        let snap = match ws::get_json(&snap_url).await {
            Ok(v) => v,
            Err(err) => { eprintln!("[{name}] snapshot: {err:#}"); session.abort(); tokio::time::sleep(Duration::from_secs(10)).await; continue }
        };
        let last = snap["lastUpdateId"].as_i64().unwrap_or(0);
        e.send(&sym, 0, Event::Book { snapshot: true, bids: levels(&snap["bids"]), asks: levels(&snap["asks"]) });
        let mut prev: Option<i64> = None;
        let mut head = Some((hr, head));
        let diag = std::env::var("T1_DIAG").is_ok();
        while let Some((r, d)) = match head.take() { Some(h) => Some(h), None => rx.recv().await } {
            if diag && prev.is_none() { eprintln!("[{name}] last {last} U {} u {} pu {:?}", d["U"], d["u"], d["pu"]); }
            let (first, fin, pu) = (d["U"].as_i64().unwrap_or(0), d["u"].as_i64().unwrap_or(0), d["pu"].as_i64());
            if fin < last { continue; } // already in the snapshot
            let ok = match prev {
                // the first applied event must straddle the snapshot
                None => first <= last + 1 && fin >= last,
                Some(p) => if futures { pu == Some(p) } else { first == p + 1 },
            };
            if !ok { eprintln!("[{name}] sequence gap, resyncing"); break; }
            prev = Some(fin);
            ws::restamp(r);
            e.send(&sym, d["E"].as_i64().unwrap_or(0), Event::Book { snapshot: false, bids: levels(&d["b"]), asks: levels(&d["a"]) });
        }
        session.abort();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// combined-stream envelope {"stream": "...", "data": {...}}
fn unwrap(f: Frame) -> Option<(String, Value)> {
    let Frame::Text(t) = f else { return None };
    let mut v: Value = serde_json::from_str(t).ok()?;
    Some((v["stream"].as_str()?.to_string(), v["data"].take()))
}

/// m = buyer is maker, so the aggressor sold
fn aggressor(m: &Value) -> Side { if m.as_bool() == Some(true) { Side::Sell } else { Side::Buy } }

fn on_spot(e: &Emit, sym: &str, f: Frame) {
    let Some((stream, d)) = unwrap(f) else { return };
    if stream.ends_with("@trade") {
        e.send(sym, d["T"].as_i64().unwrap_or(0), Event::Trade { px: num(&d["p"]), qty: num(&d["q"]), side: aggressor(&d["m"]) });
    } else if stream.ends_with("@bookTicker") {
        e.send(sym, 0, Event::Bbo { bid: num(&d["b"]), bid_qty: num(&d["B"]), ask: num(&d["a"]), ask_qty: num(&d["A"]) });
    }
}

fn on_perp(e: &Emit, sym: &str, hours: &AtomicU32, f: Frame) {
    let Some((_, d)) = unwrap(f) else { return };
    let ts = d["E"].as_i64().unwrap_or(0);
    match d["e"].as_str().unwrap_or("") {
        "aggTrade" => e.send(sym, d["T"].as_i64().unwrap_or(ts), Event::Trade { px: num(&d["p"]), qty: num(&d["q"]), side: aggressor(&d["m"]) }),
        "bookTicker" => e.send(sym, ts, Event::Bbo { bid: num(&d["b"]), bid_qty: num(&d["B"]), ask: num(&d["a"]), ask_qty: num(&d["A"]) }),
        "markPriceUpdate" => {
            // r is per funding interval; emitted per hour, None until the interval is known
            let h = hours.load(Relaxed);
            let funding = opt_num(&d["r"]).filter(|_| h > 0).map(|r| r / h as f64);
            e.send(sym, ts, Event::Mark { mark: num(&d["p"]), index: opt_num(&d["i"]), funding, next_funding_ms: d["T"].as_i64() })
        }
        "forceOrder" => {
            let o = &d["o"];
            let side = if o["S"] == "SELL" { Side::Sell } else { Side::Buy };
            e.send(sym, o["T"].as_i64().unwrap_or(ts), Event::Liquidation { px: num(&o["ap"]), qty: num(&o["q"]), side });
        }
        _ => {}
    }
}

/// fundingInfo lists only symbols whose interval differs from the default 8h. Binance changes
/// intervals live, so refresh hourly; retry every 10s until a fetch succeeds.
async fn funding_interval(sym: String, hours: Arc<AtomicU32>) {
    loop {
        let ok = match interval_hours(&sym).await {
            Ok(h) => { hours.store(h as u32, Relaxed); true }
            Err(err) => { eprintln!("[binance fundingInfo] {err:#}"); false }
        };
        tokio::time::sleep(Duration::from_secs(if ok { 3600 } else { 10 })).await;
    }
}

async fn interval_hours(sym: &str) -> anyhow::Result<u64> {
    match ws::get_json("https://fapi.binance.com/fapi/v1/fundingInfo").await? {
        Value::Array(list) => Ok(list.iter().find(|x| x["symbol"] == sym).and_then(|x| x["fundingIntervalHours"].as_u64()).unwrap_or(8)),
        v => anyhow::bail!("not a list: {v}"),
    }
}

async fn poll_oi(e: Emit, sym: String) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("https://fapi.binance.com/fapi/v1/openInterest?symbol={sym}")).await?;
    let (ts, ev) = oi_event(&v);
    e.send(&sym, ts, ev);
    Ok(())
}

/// `openInterest` {time, openInterest} or an `openInterestHist` row {timestamp, sumOpenInterest, sumOpenInterestValue}
fn oi_event(v: &Value) -> (i64, Event) {
    match v.get("sumOpenInterest") {
        Some(oi) => (v["timestamp"].as_i64().unwrap_or(0), Event::OpenInterest { oi: num(oi), oi_usd: opt_num(&v["sumOpenInterestValue"]) }),
        None => (v["time"].as_i64().unwrap_or(0), Event::OpenInterest { oi: num(&v["openInterest"]), oi_usd: None }),
    }
}

const LS: [(&str, LsKind); 4] = [("globalLongShortAccountRatio", LsKind::Accounts), ("topLongShortAccountRatio", LsKind::TopAccounts),
    ("topLongShortPositionRatio", LsKind::TopPositions), ("takerlongshortRatio", LsKind::TakerVolume)];

/// one `futures/data/*` row of `kind`
fn ls_event(kind: LsKind, r: &Value) -> (i64, Event) {
    let ts = r["timestamp"].as_i64().unwrap_or(0);
    if kind == LsKind::TakerVolume { return (ts, Event::LongShort { kind, ratio: num(&r["buySellRatio"]), long_pct: None }) }
    (ts, Event::LongShort { kind, ratio: num(&r["longShortRatio"]), long_pct: opt_num(&r["longAccount"]) })
}

async fn poll_ls(e: Emit, sym: String) -> anyhow::Result<()> {
    for (path, kind) in LS {
        let v = ws::get_json(&format!("https://fapi.binance.com/futures/data/{path}?symbol={sym}&period=5m&limit=1")).await?;
        let (ts, ev) = ls_event(kind, &v[0]);
        e.send(&sym, ts, ev);
    }
    Ok(())
}

fn on_option(e: &Emit, f: Frame) {
    let Some((stream, d)) = unwrap(f) else { return };
    if stream.ends_with("@optionMarkPrice") {
        // mark, greeks and top of book for every option on this underlying
        for o in d.as_array().into_iter().flatten() {
            let sym = o["s"].as_str().unwrap_or("");
            let ts = o["E"].as_i64().unwrap_or(0);
            e.send(sym, ts, Event::Mark { mark: num(&o["mp"]), index: opt_num(&o["i"]), funding: None, next_funding_ms: None });
            // IV is -1 / ~0 when that side has no quote
            let iv = |v: &Value| opt_num(v).filter(|x| *x > 1e-4);
            e.send(sym, ts, Event::Greeks { mark_iv: num(&o["vo"]), bid_iv: iv(&o["b"]), ask_iv: iv(&o["a"]),
                delta: num(&o["d"]), gamma: num(&o["g"]), vega: num(&o["v"]), theta: num(&o["t"]) });
            let (bid, ask) = (num(&o["bo"]), num(&o["ao"]));
            if bid > 0.0 || ask > 0.0 {
                e.send(sym, ts, Event::Bbo { bid, bid_qty: num(&o["bq"]), ask, ask_qty: num(&o["aq"]) });
            }
        }
    } else if stream.ends_with("@optionTrade") {
        // S is the aggressor side ("BUY"/"SELL")
        let side = if d["S"] == "SELL" { Side::Sell } else { Side::Buy };
        e.send(d["s"].as_str().unwrap_or(""), d["T"].as_i64().unwrap_or(0), Event::Trade { px: num(&d["p"]), qty: num(&d["q"]), side });
    }
}

async fn poll_option_info(e: Emit, underlying: String) -> anyhow::Result<()> {
    let v = ws::get_json("https://eapi.binance.com/eapi/v1/exchangeInfo").await?;
    for o in v["optionSymbols"].as_array().into_iter().flatten() {
        if !o["underlying"].as_str().unwrap_or("").starts_with(&underlying) { continue; }
        e.send(o["symbol"].as_str().unwrap_or(""), 0, Event::OptionInfo {
            underlying: underlying.clone(), expiry_ms: o["expiryDate"].as_i64().unwrap_or(0),
            strike: num(&o["strikePrice"]), call: o["side"] == "CALL" });
    }
    Ok(())
}

/// Recent 1m REST history for the chart; see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// Last `bars` `tf`-minute candles (forming one included) plus, for perps, OI / long-short over
/// the same window and settled funding. Klines carry taker-buy volume, so `taker` stays empty.
/// Perp extras are best effort: a failing endpoint is logged and left empty.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    let interval = match tf { 1 => "1m", 5 => "5m", 15 => "15m", 60 => "1h", 240 => "4h", _ => anyhow::bail!("unsupported timeframe {tf}m") };
    let step = tf as i64 * 60_000;
    let (start, end) = window_tf_until(tf, bars, until);
    // upper bound of every request: the window's last candle for an older page, else now
    let now = until.map_or_else(now_ms, |_| end + step - 1);
    let api = match sub.market {
        Market::Option => return Ok(History::default()),
        Market::Spot | Market::Margin => "https://api.binance.com/api/v3/klines",
        Market::Perp => "https://fapi.binance.com/fapi/v1/klines",
    };
    // limit 1000 on both (perp allows 1500 but at double weight)
    let klines = async {
        let urls = pages(start, now, step, 1000).into_iter()
            .map(|(s, e)| format!("{api}?symbol={sym}&interval={interval}&startTime={s}&endTime={e}&limit=1000")).collect();
        let k = rows(urls).await?.iter().map(|r| Kline {
            t: r[0].as_i64().unwrap_or(0), o: num(&r[1]), h: num(&r[2]), l: num(&r[3]), c: num(&r[4]), vol: num(&r[5]), buy: opt_num(&r[9]),
        }).filter(|x| x.h > 0.0).collect(); // all-zero rows are missing data
        anyhow::Ok(continuous_tf(k, end, bars, tf))
    };
    if sub.market != Market::Perp { return Ok(History { klines: klines.await?, ..Default::default() }) }

    const F: &str = "https://fapi.binance.com";
    // stats periods: 5m 15m 30m 1h 2h 4h ...; max 500 rows per request, only the last 30 days are
    // served (an older startTime is rejected), so the window is clamped to that
    let (pm, period) = [(5, "5m"), (15, "15m"), (60, "1h"), (240, "4h")].into_iter().filter(|p| p.0 <= tf).last().unwrap_or((5, "5m"));
    let ps = pm as i64 * 60_000;
    let start_p = (start / ps * ps).max((now_ms() - 30 * 86_400_000 + 60_000 + ps - 1) / ps * ps);
    let stat = |path: &str, field: &'static str| {
        let urls = pages(start_p, now, ps, 500).into_iter()
            .map(|(s, e)| format!("{F}/futures/data/{path}?symbol={sym}&period={period}&startTime={s}&endTime={e}&limit=500")).collect();
        async move { series(rows(urls).await?.iter().map(|r| (r["timestamp"].as_i64().unwrap_or(0), num(&r[field])))) }
    };
    let funding = async {
        // rates are per interval; fundingInfo is the same interval source the live connector uses.
        // Start one max interval (8h) early so the settlement covering the window start is included.
        // ponytail: every rate is divided by the CURRENT interval
        let h = interval_hours(&sym).await?;
        let urls = pages(start - 8 * 3_600_000, now, h as i64 * 3_600_000, 1000).into_iter()
            .map(|(s, e)| format!("{F}/fapi/v1/fundingRate?symbol={sym}&startTime={s}&endTime={e}&limit=1000")).collect();
        series(rows(urls).await?.iter().map(|r| (r["fundingTime"].as_i64().unwrap_or(0), num(&r["fundingRate"]) / h as f64)))
    };
    let (klines, oi, funding, long_short) = tokio::join!(klines,
        stat("openInterestHist", "sumOpenInterest"), funding, stat("globalLongShortAccountRatio", "longShortRatio"));
    let opt = |name: &str, r: anyhow::Result<Vec<(i64, f64)>>| r.unwrap_or_else(|e| { eprintln!("[binance history {name}] {e:#}"); vec![] });
    // zero OI / ratio rows are missing data
    let pos = |v: Vec<(i64, f64)>| v.into_iter().filter(|x| x.1 > 0.0).collect();
    Ok(History { klines: klines?, oi: pos(opt("oi", oi)), funding: opt("funding", funding), long_short: pos(opt("ls", long_short)), taker: vec![], ..Default::default() })
}

/// [start, end] split into inclusive windows of at most `n` steps of `step` ms
fn pages(start: i64, end: i64, step: i64, n: i64) -> Vec<(i64, i64)> {
    (start..=end).step_by((step * n) as usize).map(|s| (s, (s + step * (n - 1)).min(end))).collect()
}

/// GETs all urls concurrently (queued under the host's REST meter) and concatenates their top-level arrays
async fn rows(urls: Vec<String>) -> anyhow::Result<Vec<Value>> {
    let pages = futures_util::future::try_join_all(urls.iter().map(|u| ws::get_json_w(u, 1))).await?;
    Ok(pages.into_iter().flat_map(|p| p.as_array().cloned().unwrap_or_default()).collect())
}

/// ascending, deduplicated by time, NaN rows dropped
fn series(it: impl Iterator<Item = (i64, f64)>) -> anyhow::Result<Vec<(i64, f64)>> {
    let mut v: Vec<_> = it.filter(|(t, x)| *t > 0 && x.is_finite()).collect();
    v.sort_by_key(|x| x.0);
    v.dedup_by_key(|x| x.0);
    Ok(v)
}

// ---- full market (ex::instruments / ex::spawn_all): perps and spot. Options stay on the per-base path (ex::spawn
// per underlying); Margin borrow rates need a user key, so neither has a full-market mode.

const FAPI: &str = "https://fapi.binance.com";

pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    match market {
        Market::Perp => {
            let (i, f) = (format!("{FAPI}/fapi/v1/exchangeInfo"), format!("{FAPI}/fapi/v1/fundingInfo"));
            let (info, funding) = tokio::try_join!(ws::get_json_w(&i, 1), ws::get_json_w(&f, 1))?;
            Ok(perp_instruments(&info, &funding_hours(&funding)))
        }
        Market::Spot => Ok(spot_instruments(&ws::get_json_w("https://api.binance.com/api/v3/exchangeInfo?symbolStatus=TRADING&showPermissionSets=false", 20).await?)),
        Market::Margin | Market::Option => Ok(vec![]),
    }
}

/// fundingInfo -> symbol -> interval hours (it lists only symbols off the default 8 h)
fn funding_hours(v: &Value) -> HashMap<String, u32> {
    v.as_array().into_iter().flatten().filter_map(|x| Some((x["symbol"].as_str()?.to_string(), x["fundingIntervalHours"].as_u64()? as u32))).collect()
}

/// trading perpetuals of every quote, TradFi perpetuals included
fn perp_instruments(info: &Value, hours: &HashMap<String, u32>) -> Vec<Instrument> {
    info["symbols"].as_array().into_iter().flatten()
        .filter(|x| x["status"] == "TRADING" && matches!(x["contractType"].as_str(), Some("PERPETUAL" | "TRADIFI_PERPETUAL")))
        .filter_map(|x| {
            let s = x["symbol"].as_str()?;
            Some(Instrument { symbol: s.into(), base: crate::alias::unified_base(Exchange::Binance, x["baseAsset"].as_str()?), quote: x["quoteAsset"].as_str()?.into(),
                ct_val: 1.0, funding_hours: Some(hours.get(s).copied().unwrap_or(8)), listed_ms: x["onboardDate"].as_i64() })
        }).collect()
}

fn spot_instruments(info: &Value) -> Vec<Instrument> {
    info["symbols"].as_array().into_iter().flatten().filter(|x| x["status"] == "TRADING").filter_map(|x| Some(Instrument {
        symbol: x["symbol"].as_str()?.into(), base: x["baseAsset"].as_str()?.into(), quote: x["quoteAsset"].as_str()?.into(), ct_val: 1.0, funding_hours: None, listed_ms: None,
    })).collect()
}

/// One kind of socket. Perp: `/public` carries books (+ tier-A bookTicker), `/market` trades; one socket for the
/// all-market streams. Spot: trade and book (+ tier-A bookTicker) of each symbol on one socket. A31: the tail's bbo is
/// the top of its 20-level snapshots (no `!bookTicker`, which is 5 s stale; no tail `{s}@bookTicker`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Role { Public, Market, MarketAll, Spot, SpotAll }

impl Role {
    fn url(self) -> &'static str {
        match self {
            Role::Public => "wss://fstream.binance.com/public/stream",
            Role::Market | Role::MarketAll => "wss://fstream.binance.com/market/stream",
            Role::Spot | Role::SpotAll => "wss://stream.binance.com:9443/stream",
        }
    }
    /// Streams per socket (Binance allows 1024): ~800 perps fill two `/public` and two `/market` sockets, ~1400 spot
    /// symbols four. ponytail: weights are read from tier A when a socket is planned; a tier that grows by a later
    /// reconnect can take a `/public` socket up to 2x (950 < 1024)
    fn cap(self) -> usize { match self { Role::Public | Role::Market => 475, Role::Spot => 900, Role::MarketAll | Role::SpotAll => usize::MAX } }
    fn all(self) -> bool { self.cap() == usize::MAX }
    fn kinds(self) -> &'static [&'static str] {
        match self {
            Role::Public => &["book", "bbo"],
            Role::Market => &["trade"],
            Role::MarketAll => &["mark", "liq"],
            Role::Spot => &["trade", "bbo", "book"],
            // A29: the 24 h ticker is folded into the server's snapshot, never stored: no coverage kind
            Role::SpotAll => &[],
        }
    }
}

fn roles(market: Market) -> &'static [Role] {
    match market { Market::Perp => &[Role::Public, Role::Market, Role::MarketAll], _ => &[Role::Spot, Role::SpotAll] }
}

/// Stream names of one symbol (`lower` = lowercase native) on a role; tier A gets diff books and the real-time
/// bookTicker, the tail 20-level snapshots. All-market roles ignore the symbol.
fn streams_for(role: Role, lower: &str, tier: bool) -> Vec<String> {
    match role {
        Role::Public if tier => vec![format!("{lower}@depth@100ms"), format!("{lower}@bookTicker")],
        Role::Public => vec![format!("{lower}@depth20@500ms")],
        Role::Market => vec![format!("{lower}@aggTrade")],
        Role::Spot if tier => vec![format!("{lower}@trade"), format!("{lower}@bookTicker"), format!("{lower}@depth@100ms")],
        Role::Spot => vec![format!("{lower}@trade"), format!("{lower}@depth20@100ms")],
        // A29: !miniTicker@arr = every symbol's 24 h ticker that changed, once a second, no weight
        Role::MarketAll => vec!["!markPrice@arr@1s".into(), "!forceOrder@arr".into(), "!miniTicker@arr".into()],
        Role::SpotAll => vec!["!miniTicker@arr".into()],
    }
}

/// A tier-A `/public` symbol (real-time bookTicker + 100 ms diff depth of the most traded) weighs 9 streams, so a
/// socket holds about 52 of them.
const TIER_PUBLIC_WEIGHT: usize = 9;

fn weight(role: Role, s: &str, tier: bool) -> usize {
    if role == Role::Public && tier { TIER_PUBLIC_WEIGHT } else { streams_for(role, &s.to_ascii_lowercase(), tier).len() }
}

/// Symbols into sockets of at most `cap` stream units: (units, symbols) per socket. Tier-A symbols (in volume
/// order) are dealt round-robin over as few sockets as hold them, so the hottest ones never share a socket: one
/// socket carrying BTC, ETH, SOL, XRP, ... was closed by Binance every 20-80 s on the core server (TCP EOF without
/// a Close frame: its send buffer to a slow reader overflowed; a 1 MB receive buffer halved it), the others not.
/// The tail fills the first socket with room, then new ones.
fn plan(role: Role, symbols: &[Arc<str>], tier_a: &HashSet<Arc<str>>) -> Vec<(usize, Vec<Arc<str>>)> {
    let tier: Vec<&Arc<str>> = symbols.iter().filter(|s| tier_a.contains(*s)).collect();
    let units: usize = tier.iter().map(|s| weight(role, s, true)).sum();
    let k = if role.all() { 1 } else { units.div_ceil(role.cap()) };
    let mut out: Vec<(usize, Vec<Arc<str>>)> = vec![(0, vec![]); k];
    for (i, s) in tier.into_iter().enumerate() { let o = &mut out[i % k]; o.0 += weight(role, s, true); o.1.push(s.clone()) }
    for s in symbols.iter().filter(|s| !tier_a.contains(*s)) {
        let w = weight(role, s, false);
        match out.iter_mut().find(|(n, _)| *n + w <= role.cap()) {
            Some((n, v)) => { *n += w; v.push(s.clone()) }
            None => out.push((w, vec![s.clone()])),
        }
    }
    out.retain(|o| !o.1.is_empty());
    out
}

static SUB_ID: AtomicU64 = AtomicU64::new(1);

/// SUBSCRIBE messages of at most 100 streams each
fn subscribe_msgs(streams: &[String]) -> Vec<String> {
    streams.chunks(100).map(|c| serde_json::json!({"method": "SUBSCRIBE", "params": c, "id": SUB_ID.fetch_add(1, Relaxed)}).to_string()).collect()
}

fn unsubscribe_msgs(streams: &[String]) -> Vec<String> {
    streams.chunks(100).map(|c| serde_json::json!({"method": "UNSUBSCRIBE", "params": c, "id": SUB_ID.fetch_add(1, Relaxed)}).to_string()).collect()
}

struct Sym { arc: Arc<str>, hours: AtomicU32 }

struct Ctx {
    e: Emit,
    /// native and lowercase symbol -> the instrument's Arc (spot depth20 frames name the symbol only in the stream)
    table: RwLock<HashMap<Box<str>, Arc<Sym>>>,
    tier_a: TierA,
    conn_tx: ConnTx,
    /// unparsable frames and unknown symbols on per-symbol streams; the first few are printed
    odd: crate::ex::Odd,
}

impl Ctx {
    fn sym(&self, s: &str) -> Option<Arc<Sym>> { self.table.read().unwrap().get(s).cloned() }
    /// false when already known
    fn insert(&self, i: &Instrument) -> bool {
        let mut t = self.table.write().unwrap();
        if t.contains_key(&*i.symbol) { return false }
        let s = Arc::new(Sym { arc: i.symbol.clone(), hours: AtomicU32::new(i.funding_hours.unwrap_or(8)) });
        t.insert(i.symbol.to_ascii_lowercase().into(), s.clone());
        t.insert((*i.symbol).into(), s);
        true
    }
    fn symbols(&self) -> Vec<Arc<Sym>> { self.table.read().unwrap().iter().filter(|(k, v)| k[..] == v.arc[..]).map(|(_, v)| v.clone()).collect() }
    fn odd(&self, what: std::fmt::Arguments) { self.odd.log(format_args!("binance {:?}", self.e.market), what) }
}

/// One socket and its tasks; dropping it closes the socket.
struct Conn {
    role: Role,
    name: Arc<str>,
    /// set by conn_task from the socket state: an addition to a live socket re-announces its Up
    up: Arc<AtomicBool>,
    /// the source of truth for this socket's subscriptions (`Spec::dynamic` rebuilds them from it on every connect)
    symbols: Arc<Mutex<Vec<Arc<str>>>>,
    streams: usize,
    dyn_tx: UnboundedSender<String>,
    tasks: Vec<JoinHandle<()>>,
}
impl Drop for Conn { fn drop(&mut self) { for t in &self.tasks { t.abort() } } }

/// The Up of a socket with these symbols (the coverage rows of design 1c start from it).
fn up_event(role: Role, name: &Arc<str>, syms: Arc<[Arc<str>]>, recv: i64) -> ConnEvent {
    ConnEvent::Up { name: name.clone(), symbols: syms, kinds: role.kinds(), recv }
}

/// Streams the whole universe of Binance perps or spot: per-symbol streams on sockets filled in instrument order,
/// all-market streams on their own sockets, tier-A diff books resynced per symbol, perp OI / long-short / funding
/// intervals over REST at the cadences of design A8.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Perp | Market::Spot) || universe.is_empty() { return Handle::empty() }
    let ctx = Arc::new(Ctx { e: Emit { ex: Exchange::Binance, market, tx }, table: Default::default(), tier_a, conn_tx, odd: Default::default() });
    for i in &universe { ctx.insert(i); }
    let symbols: Vec<Arc<str>> = universe.iter().map(|i| i.symbol.clone()).collect();
    let ta = ctx.tier_a.read().unwrap().clone();
    let mut conns = vec![];
    for &role in roles(market) {
        for (i, (n, chunk)) in plan(role, &symbols, &ta).into_iter().enumerate() { conns.push(open(&ctx, role, i + 1, n, chunk)) }
    }
    let (add, rx) = unbounded_channel();
    let (remove, rm_rx) = unbounded_channel();
    let mut tasks = vec![tokio::spawn(add_task(ctx.clone(), conns, rx, rm_rx))];
    if market == Market::Perp {
        // A8: ~8.5 req/s of weight-1 calls, spaced evenly
        let (m, h) = (Duration::from_secs(60), Duration::from_secs(3600));
        tasks.extend([
            tokio::spawn(cadence(ctx.clone(), "oi", m / 2, true, |e, s| async move {
                let (ts, ev) = oi_event(&ws::get_json_w(&format!("{FAPI}/fapi/v1/openInterest?symbol={s}"), 1).await?);
                e.send_arc(&s, ts, ev);
                Ok(())
            })),
            tokio::spawn(cadence(ctx.clone(), "oi hist", m * 15, false, |e, s| async move {
                let v = ws::get_json_w(&format!("{FAPI}/futures/data/openInterestHist?symbol={s}&period=5m&limit=1"), 1).await?;
                if let Some(r) = v.get(0) { let (ts, ev) = oi_event(r); e.send_arc(&s, ts, ev); }
                Ok(())
            })),
            tokio::spawn(cadence(ctx.clone(), "ls", m * 5, true, poll_ls_all)),
            tokio::spawn(cadence(ctx.clone(), "ls", h, false, poll_ls_all)),
            tokio::spawn(funding_refresh(ctx.clone())),
        ]);
    }
    Handle { add, remove: Some(remove), tasks }
}

async fn poll_ls_all(e: Emit, s: Arc<str>) -> anyhow::Result<()> {
    for (path, kind) in LS {
        let v = ws::get_json_w(&format!("{FAPI}/futures/data/{path}?symbol={s}&period=5m&limit=1"), 1).await?;
        if let Some(r) = v.get(0) { let (ts, ev) = ls_event(kind, r); e.send_arc(&s, ts, ev); }
    }
    Ok(())
}

/// Calls `f` for every tier-A (`tier`) or tail symbol once per `every`, spaced evenly (never a burst); errors are logged.
/// ponytail: no T1_REPLAY mode (the bench replays sockets; these polls would wait on the real clock)
async fn cadence<F, Fut>(ctx: Arc<Ctx>, what: &'static str, every: Duration, tier: bool, f: F)
where F: Fn(Emit, Arc<str>) -> Fut, Fut: std::future::Future<Output = anyhow::Result<()>> {
    loop {
        let syms: Vec<Arc<str>> = { let ta = ctx.tier_a.read().unwrap(); ctx.symbols().into_iter().map(|s| s.arc.clone()).filter(|s| ta.contains(s) == tier).collect() };
        if syms.is_empty() { tokio::time::sleep(every).await; continue }
        let mut tick = tokio::time::interval(every / syms.len() as u32);
        // a call queued behind the meter must not make the missed ticks fire back to back
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        for s in syms {
            tick.tick().await;
            if let Err(err) = f(ctx.e.clone(), s.clone()).await { eprintln!("[binance {what} {s}] {err:#}") }
        }
    }
}

/// Funding intervals change live: fundingInfo hourly (instruments() read it at start), 10 s retries.
async fn funding_refresh(ctx: Arc<Ctx>) {
    let mut wait = Duration::from_secs(3600);
    loop {
        tokio::time::sleep(wait).await;
        wait = match ws::get_json_w(&format!("{FAPI}/fapi/v1/fundingInfo"), 1).await {
            Ok(v) => {
                let h = funding_hours(&v);
                for s in ctx.symbols() { s.hours.store(h.get(&*s.arc).copied().unwrap_or(8), Relaxed) }
                Duration::from_secs(3600)
            }
            Err(err) => { eprintln!("[binance fundingInfo] {err:#}"); Duration::from_secs(10) }
        };
    }
}

/// Hourly additions: each new symbol joins the last socket of each per-symbol role with room (subscribed live and
/// kept in its list for reconnects), else a new paced socket; delistings wait for the venue's 24 h reconnect.
async fn add_task(ctx: Arc<Ctx>, mut conns: Vec<Conn>, mut rx: UnboundedReceiver<Vec<Instrument>>, mut rm: UnboundedReceiver<Vec<Arc<str>>>) {
    loop {
        tokio::select! {
            // a queued removal goes first: remove + add of one symbol is a re-subscribe (A22)
            biased;
            Some(list) = rm.recv() => for s in list { remove(&ctx, &mut conns, &s) },
            Some(list) = rx.recv() => for i in list { add(&ctx, &mut conns, &i) },
            // the caller dropped Handle.add / remove: keep streaming what is subscribed
            else => std::future::pending().await,
        }
    }
}

/// One symbol out (A22): unsubscribed on every socket that carries it (both tiers' streams: which one it has is
/// the socket's business), out of their lists, the table and the REST polls; each socket re-announces its Up.
fn remove(ctx: &Arc<Ctx>, conns: &mut [Conn], s: &Arc<str>) {
    {
        let mut t = ctx.table.write().unwrap();
        if t.remove(&**s).is_none() { return }
        t.remove(&*s.to_ascii_lowercase());
    }
    let low = s.to_ascii_lowercase();
    for c in conns.iter_mut() {
        let had = { let mut l = c.symbols.lock().unwrap(); let n = l.len(); l.retain(|x| x != s); l.len() != n };
        if !had { continue }
        if !c.role.all() {
            let (mut a, b) = (streams_for(c.role, &low, true), streams_for(c.role, &low, false));
            c.streams = c.streams.saturating_sub(a.len().max(b.len()));
            a.extend(b.into_iter().filter(|x| !a.contains(x)).collect::<Vec<_>>());
            for m in unsubscribe_msgs(&a) { let _ = c.dyn_tx.send(m); }
        }
        if c.up.load(Relaxed) {
            let syms: Arc<[Arc<str>]> = c.symbols.lock().unwrap().iter().cloned().collect();
            let _ = ctx.conn_tx.send(up_event(c.role, &c.name, syms, now_ms()));
        }
    }
}

/// One new symbol: every socket it joins re-announces its Up while up (a down one reports the list on reconnect).
fn add(ctx: &Arc<Ctx>, conns: &mut Vec<Conn>, i: &Instrument) {
    if !ctx.insert(i) { return }
    let s = i.symbol.clone();
    let tier = ctx.tier_a.read().unwrap().contains(&s);
    let announce = |c: &Conn| if c.up.load(Relaxed) {
        let syms: Arc<[Arc<str>]> = c.symbols.lock().unwrap().iter().cloned().collect();
        let _ = ctx.conn_tx.send(up_event(c.role, &c.name, syms, now_ms()));
    };
    for &role in roles(ctx.e.market) {
        if role.all() {
            for c in conns.iter().filter(|c| c.role == role) { c.symbols.lock().unwrap().push(s.clone()); announce(c) }
            continue
        }
        let streams = streams_for(role, &s.to_ascii_lowercase(), tier);
        match conns.iter_mut().rev().find(|c| c.role == role).filter(|c| c.streams + streams.len() <= role.cap()) {
            Some(c) => {
                c.streams += streams.len();
                c.symbols.lock().unwrap().push(s.clone());
                for m in subscribe_msgs(&streams) { let _ = c.dyn_tx.send(m); }
                announce(c);
            }
            None => {
                let idx = conns.iter().filter(|c| c.role == role).count() + 1;
                conns.push(open(ctx, role, idx, streams.len(), vec![s.clone()]));
            }
        }
    }
}

fn open(ctx: &Arc<Ctx>, role: Role, idx: usize, streams: usize, symbols: Vec<Arc<str>>) -> Conn {
    let name: Arc<str> = format!("binance {:?} {role:?} {idx}", ctx.e.market).to_lowercase().into();
    let (symbols, up) = (Arc::new(Mutex::new(symbols)), Arc::new(AtomicBool::new(false)));
    let (dyn_tx, dyn_rx) = unbounded_channel();
    let (state_tx, state_rx) = unbounded_channel();
    let (delta_tx, delta_rx) = unbounded_channel();
    let (req_tx, req_rx) = unbounded_channel();
    let (snap_tx, snap_rx) = unbounded_channel();
    let current = {
        let (c, symbols) = (ctx.clone(), symbols.clone());
        move || subscribe_msgs(&conn_streams(&c, role, &symbols.lock().unwrap()))
    };
    // 300 ms between SUBSCRIBE messages: spot counts every inbound message against 5/s, fstream 10/s
    let spec = Spec::new(&*name, role.url()).paced().send_gap(Duration::from_millis(300)).dynamic(current, dyn_rx).state(state_tx);
    let (c, mut tops) = (ctx.clone(), HashMap::new());
    let tasks = vec![
        tokio::spawn(ws::run(spec, move |f| on_frame(&c, &delta_tx, &mut tops, f))),
        tokio::spawn(conn_task(ctx.clone(), role, name.clone(), symbols.clone(), up.clone(), state_rx, delta_rx, snap_rx, req_tx)),
        tokio::spawn(snap_worker(ctx.e.market, req_rx, snap_tx)),
    ];
    Conn { role, name, up, symbols, streams, dyn_tx, tasks }
}

/// A socket's streams at (re)connect, tier A read now.
fn conn_streams(ctx: &Ctx, role: Role, symbols: &[Arc<str>]) -> Vec<String> {
    if role.all() { return streams_for(role, "", false) }
    let ta = ctx.tier_a.read().unwrap();
    symbols.iter().flat_map(|s| streams_for(role, &s.to_ascii_lowercase(), ta.contains(s))).collect()
}

// Hot streams parse into borrowed structs: numbers are never escaped (&str), symbols and stream names may be (Cow).

#[derive(Deserialize)]
struct Env<'a> { #[serde(borrow)] stream: Cow<'a, str>, #[serde(borrow)] data: &'a RawValue }

/// aggTrade (perp) and trade (spot); m = buyer is maker, so the aggressor sold
#[derive(Deserialize)]
struct TradeMsg<'a> { #[serde(rename = "T")] t: i64, p: &'a str, q: &'a str, m: bool }

/// bookTicker (spot carries no E)
#[derive(Deserialize)]
struct BboMsg<'a> {
    #[serde(default, rename = "E")] e: i64,
    #[serde(default, borrow)] s: Cow<'a, str>,
    b: &'a str, #[serde(rename = "B")] bq: &'a str, a: &'a str, #[serde(rename = "A")] aq: &'a str,
}

/// diff depth (perp with pu, spot without) and perp depth20 (same shape)
#[derive(Deserialize)]
struct DepthMsg<'a> {
    #[serde(default, rename = "E")] e: i64,
    #[serde(default, rename = "U")] first: i64,
    #[serde(default)] u: i64,
    pu: Option<i64>,
    #[serde(borrow)] b: Vec<(&'a str, &'a str)>,
    #[serde(borrow)] a: Vec<(&'a str, &'a str)>,
}

/// spot depth20: no symbol, no time
#[derive(Deserialize)]
struct SpotDepth20<'a> { #[serde(borrow)] bids: Vec<(&'a str, &'a str)>, #[serde(borrow)] asks: Vec<(&'a str, &'a str)> }

#[derive(Deserialize)]
struct MarkItem<'a> {
    #[serde(borrow)] s: Cow<'a, str>,
    #[serde(rename = "E")] e: i64,
    p: &'a str,
    #[serde(default)] i: &'a str,
    #[serde(default)] r: &'a str,
    #[serde(default, rename = "T")] next: i64,
}

/// one `!miniTicker@arr` row: close, open, high, low, base volume, quote volume (24 h rolling)
#[derive(Deserialize)]
struct MiniItem<'a> {
    #[serde(borrow)] s: Cow<'a, str>,
    #[serde(rename = "E")] e: i64,
    c: &'a str, o: &'a str, h: &'a str, l: &'a str, v: &'a str, q: &'a str,
}

fn fl(s: &str) -> f64 { s.parse().unwrap_or(f64::NAN) }
fn lv(v: &[(&str, &str)]) -> Vec<(f64, f64)> { v.iter().map(|(p, q)| (fl(p), fl(q))).collect() }
fn bbo(m: &BboMsg) -> Event { Event::Bbo { bid: fl(m.b), bid_qty: fl(m.bq), ask: fl(m.a), ask_qty: fl(m.aq) } }

/// A tier-A diff-book event on its way from the socket handler to the connection task.
struct Delta { sym: Arc<str>, recv: i64, ts: i64, first: i64, fin: i64, pu: Option<i64>, bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)> }

/// `{"stream":"<name>","data":<value>}`, the layout of every combined-stream frame, split by hand into the name and the
/// data's text, so the data is parsed once into its own struct (perf: `Env` scanned and checked the whole data for its
/// RawValue first: every frame was parsed twice). None for any other layout or an escaped name: `Env` reads it.
fn split_env(t: &str) -> Option<(&str, &str)> {
    let (stream, rest) = t.strip_prefix(r#"{"stream":""#)?.split_once(r#"","data":"#)?;
    if stream.contains(['"', '\\']) { return None }
    Some((stream, rest.strip_suffix('}')?))
}

/// A `{s}@bookTicker` frame read without serde (perf: the most frequent frame, 11k/s at full market, 2026-11-03): the
/// stream's symbol and the data object's s / E / b / B / a / A exactly as `Env` + `BboMsg` read them (a flat object of
/// string and bare-number members in any order, unknown members skipped, E 0 when absent). None for any other frame and
/// for any surprise (an escape, a nested value, a missing or repeated or mistyped field, trailing members): that frame
/// takes the serde path, which errors where this returned None.
fn scan_book_ticker(t: &str) -> Option<(&str, BboMsg<'_>)> {
    let (sym, mut rest) = t.strip_prefix(r#"{"stream":""#)?.split_once(r#"@bookTicker","data":{"#)?;
    if sym.contains('"') { return None }
    let mut m = BboMsg { e: 0, s: Cow::Borrowed(""), b: "", bq: "", a: "", aq: "" };
    let mut seen = 0u8;
    loop {
        let (key, r) = rest.strip_prefix('"')?.split_once('"')?;
        let r = r.strip_prefix(':')?;
        let (val, quoted, r) = match r.strip_prefix('"') {
            Some(r) => { let end = r.find('"')?; (&r[..end], true, &r[end + 1..]) }
            None => { let end = r.find([',', '}'])?; (&r[..end], false, &r[end..]) }
        };
        if val.contains('\\') || val.starts_with(['{', '[']) { return None }
        let bit = match key { "s" => 1, "E" => 2, "b" => 4, "B" => 8, "a" => 16, "A" => 32, _ => 0 };
        if seen & bit != 0 { return None }
        seen |= bit;
        match (key, quoted) {
            ("s", true) => m.s = Cow::Borrowed(val), ("b", true) => m.b = val, ("B", true) => m.bq = val, ("a", true) => m.a = val, ("A", true) => m.aq = val,
            ("E", false) => m.e = val.parse().ok()?,
            ("s" | "E" | "b" | "B" | "a" | "A", _) => return None,
            _ => {}
        }
        rest = match r.as_bytes().first()? { b',' => &r[1..], b'}' => { rest = &r[1..]; break } _ => return None };
    }
    (rest == "}" && (seen & 60) == 60).then_some((sym, m))
}

/// `tops`: the last bbo per tail symbol of this socket (its 20-level snapshots carry the top; A31)
fn on_frame(ctx: &Ctx, deltas: &UnboundedSender<Delta>, tops: &mut HashMap<Arc<str>, crate::ex::Top>, f: Frame) {
    let Frame::Text(t) = f else { return };
    if let Some((sym, m)) = scan_book_ticker(t) {
        match ctx.sym(sym) {
            Some(s) => ctx.e.send_arc(&s.arc, m.e, bbo(&m)),
            None => ctx.odd(format_args!("unknown symbol on {sym}@bookTicker")),
        }
        return
    }
    let env;
    let (stream, d): (&str, &str) = match split_env(t) {
        Some(x) => x,
        None => {
            let Ok(x) = serde_json::from_str::<Env>(t) else {
                // SUBSCRIBE acks {"result":null,"id":n} are silent
                if t.contains("\"error\"") { eprintln!("[binance {:?}] {t}", ctx.e.market) }
                return
            };
            env = x;
            (&env.stream, env.data.get())
        }
    };
    let e = &ctx.e;
    match stream {
        "!markPrice@arr@1s" => {
            let items: Vec<MarkItem> = serde_json::from_str(d).unwrap_or_default();
            let t = ctx.table.read().unwrap();
            for m in &items {
                let Some(s) = t.get(&*m.s) else { continue };
                // r is per funding interval, emitted per hour
                let funding = Some(fl(m.r) / s.hours.load(Relaxed).max(1) as f64).filter(|x| x.is_finite());
                e.send_arc(&s.arc, m.e, Event::Mark { mark: fl(m.p), index: Some(fl(m.i)).filter(|x| x.is_finite()), funding, next_funding_ms: Some(m.next).filter(|x| *x > 0) });
            }
        }
        "!miniTicker@arr" => {
            let items: Vec<MiniItem> = serde_json::from_str(d).unwrap_or_default();
            let t = ctx.table.read().unwrap();
            for m in &items {
                let Some(s) = t.get(&*m.s) else { continue };
                e.send_arc(&s.arc, m.e, Event::Ticker { last: fl(m.c), open24h: fl(m.o), high: fl(m.h), low: fl(m.l), vol: fl(m.v), quote_vol: fl(m.q) });
            }
        }
        "!forceOrder@arr" => {
            // rare: Value is fine; one event per frame, an array accepted too
            let v: Value = serde_json::from_str(d).unwrap_or_default();
            for x in v.as_array().map_or_else(|| vec![&v], |a| a.iter().collect()) {
                let o = &x["o"];
                let Some(s) = o["s"].as_str().and_then(|s| ctx.sym(s)) else { continue };
                let side = if o["S"] == "SELL" { Side::Sell } else { Side::Buy };
                e.send_arc(&s.arc, o["T"].as_i64().unwrap_or(0), Event::Liquidation { px: num(&o["ap"]), qty: num(&o["q"]), side });
            }
        }
        stream => {
            let Some((sym, kind)) = stream.split_once('@') else { return };
            let Some(s) = ctx.sym(sym) else { return ctx.odd(format_args!("unknown symbol on {stream}")) };
            let bad = |err: serde_json::Error| ctx.odd(format_args!("{stream}: {err}"));
            // a 20-level snapshot, then its top as the Bbo when it moved
            let mut snap = |ts: i64, bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)>| {
                let bbo = tops.entry(s.arc.clone()).or_default().of(&bids, &asks);
                e.send_arc(&s.arc, ts, Event::Book { snapshot: true, bids, asks });
                if let Some(bbo) = bbo { e.send_arc(&s.arc, ts, bbo) }
            };
            match kind {
                "aggTrade" | "trade" => match serde_json::from_str::<TradeMsg>(d) {
                    Ok(m) => e.send_arc(&s.arc, m.t, Event::Trade { px: fl(m.p), qty: fl(m.q), side: if m.m { Side::Sell } else { Side::Buy } }),
                    Err(err) => bad(err),
                },
                "bookTicker" => match serde_json::from_str::<BboMsg>(d) {
                    Ok(m) => e.send_arc(&s.arc, m.e, bbo(&m)),
                    Err(err) => bad(err),
                },
                "depth@100ms" => match serde_json::from_str::<DepthMsg>(d) {
                    Ok(m) => { let _ = deltas.send(Delta { sym: s.arc.clone(), recv: ws::recv_ms(), ts: m.e, first: m.first, fin: m.u, pu: m.pu, bids: lv(&m.b), asks: lv(&m.a) }); }
                    Err(err) => bad(err),
                },
                "depth20@500ms" => match serde_json::from_str::<DepthMsg>(d) {
                    Ok(m) => snap(m.e, lv(&m.b), lv(&m.a)),
                    Err(err) => bad(err),
                },
                "depth20@100ms" => match serde_json::from_str::<SpotDepth20>(d) {
                    Ok(m) => snap(0, lv(&m.bids), lv(&m.asks)),
                    Err(err) => bad(err),
                },
                _ => {}
            }
        }
    }
}

/// Per-symbol diff-book sequencing (design 3.5): pure state, so the resync rules are testable without a socket.
struct BookState {
    /// `u` of the last applied event, or the snapshot's lastUpdateId while `fresh`
    last: i64,
    /// the next event must straddle `last` (first event after a snapshot)
    fresh: bool,
    /// waiting for a snapshot; deltas go to `pending`
    resync: bool,
    requested: bool,
    /// the resync was a sequence gap (logged when it completes)
    gap: bool,
    pending: VecDeque<Delta>,
}

impl Default for BookState {
    fn default() -> Self { BookState { last: 0, fresh: true, resync: true, requested: false, gap: false, pending: VecDeque::new() } }
}

enum Act { Emit(Delta), Request, Drop }

/// Binance's rules: the first event after a snapshot has U <= last + 1 <= u + 1; then futures chain by `pu` == previous
/// `u`, spot by U == previous u + 1.
fn chains(last: i64, fresh: bool, d: &Delta, futures: bool) -> bool {
    if fresh { d.first <= last + 1 && d.fin >= last } else if futures { d.pu == Some(last) } else { d.first == last + 1 }
}

impl BookState {
    fn on_delta(&mut self, d: Delta, futures: bool) -> Act {
        if self.resync {
            // newest 256 kept: they straddle any snapshot fetched within ~25 s of arriving
            if self.pending.len() == 256 { self.pending.pop_front(); }
            self.pending.push_back(d);
            if self.requested { return Act::Drop }
            self.requested = true;
            return Act::Request;
        }
        if d.fin < self.last { return Act::Drop }
        if !chains(self.last, self.fresh, &d, futures) {
            (self.resync, self.requested, self.gap) = (true, true, true);
            self.pending.clear();
            self.pending.push_back(d);
            return Act::Request;
        }
        (self.last, self.fresh) = (d.fin, false);
        Act::Emit(d)
    }

    /// Some(deltas to apply after emitting the snapshot), or None: not resyncing, or the snapshot does not meet the
    /// buffered deltas (the next delta requests another).
    fn on_snapshot(&mut self, last_id: i64, futures: bool) -> Option<Vec<Delta>> {
        if !self.resync { return None }
        self.requested = false;
        while self.pending.front().is_some_and(|d| d.fin < last_id) { self.pending.pop_front(); }
        let (mut last, mut fresh) = (last_id, true);
        for d in &self.pending {
            if !chains(last, fresh, d, futures) { return None }
            (last, fresh) = (d.fin, false);
        }
        (self.last, self.fresh, self.resync) = (last, fresh, false);
        Some(self.pending.drain(..).collect())
    }
}

/// Owns one socket's diff books and reports its state. A reconnect needs no reset: the first event after it fails
/// the chain rule unless nothing was missed. `T1_RESYNC=<SYMBOL>` breaks that symbol's chain after 50 live events
/// (the live check that one resync leaves the socket up).
#[allow(clippy::too_many_arguments)]
async fn conn_task(ctx: Arc<Ctx>, role: Role, name: Arc<str>, symbols: Arc<Mutex<Vec<Arc<str>>>>, up_flag: Arc<AtomicBool>, mut state: UnboundedReceiver<bool>,
    mut deltas: UnboundedReceiver<Delta>, mut snaps: UnboundedReceiver<(Arc<str>, anyhow::Result<Value>)>, req: UnboundedSender<Arc<str>>) {
    let futures = !matches!(role, Role::Spot | Role::SpotAll);
    let mut books: HashMap<Arc<str>, BookState> = HashMap::new();
    let (force, mut forced) = (std::env::var("T1_RESYNC").ok(), 0);
    let emit = |d: Delta| { ws::restamp(d.recv); ctx.e.send_arc(&d.sym, d.ts, Event::Book { snapshot: false, bids: d.bids, asks: d.asks }) };
    loop {
        tokio::select! {
            biased;
            Some(up) = state.recv() => {
                let recv = now_ms();
                up_flag.store(up, Relaxed);
                let _ = ctx.conn_tx.send(if up {
                    up_event(role, &name, symbols.lock().unwrap().iter().cloned().collect(), recv)
                } else {
                    ConnEvent::Down { name: name.clone(), recv }
                });
            }
            Some((sym, r)) = snaps.recv() => {
                let Some(b) = books.get_mut(&sym) else { continue };
                let v = match r { Ok(v) => v, Err(err) => { eprintln!("[{name}] {sym} snapshot: {err:#}"); b.requested = false; continue } };
                let gap = b.gap;
                let Some(ds) = b.on_snapshot(v["lastUpdateId"].as_i64().unwrap_or(0), futures) else { continue };
                b.gap = false;
                if gap { eprintln!("[{name}] {sym} resynced, {} buffered events applied", ds.len()) }
                ctx.e.send_arc(&sym, 0, Event::Book { snapshot: true, bids: levels(&v["bids"]), asks: levels(&v["asks"]) });
                for d in ds { emit(d) }
            }
            Some(d) = deltas.recv() => {
                let sym = d.sym.clone();
                let b = books.entry(sym.clone()).or_default();
                if !b.resync && force.as_deref() == Some(&*sym) {
                    forced += 1;
                    if forced == 50 { b.last = -1 }
                }
                let live = !b.resync;
                match b.on_delta(d, futures) {
                    Act::Emit(d) => emit(d),
                    Act::Request => { if live { eprintln!("[{name}] {sym} sequence gap, resyncing") } let _ = req.send(sym); }
                    Act::Drop => {}
                }
            }
            else => return,
        }
    }
}

/// REST snapshots for one socket's diff books, one at a time under the meter (fapi weight 20, spot 50).
async fn snap_worker(market: Market, mut req: UnboundedReceiver<Arc<str>>, out: UnboundedSender<(Arc<str>, anyhow::Result<Value>)>) {
    let (url, w) = if market == Market::Spot { ("https://api.binance.com/api/v3/depth", 50) } else { ("https://fapi.binance.com/fapi/v1/depth", 20) };
    while let Some(s) = req.recv().await {
        let r = ws::get_json_w(&format!("{url}?symbol={s}&limit=1000"), w).await;
        let failed = r.is_err();
        if out.send((s, r)).is_err() { return }
        // a paused host fails at once: do not spin on it
        if failed { tokio::time::sleep(Duration::from_secs(5)).await }
    }
}

/// USD-M quarterlies (BTCUSDT_261225) from the all-symbol premiumIndex (weight 10).
/// ponytail: COIN-M (dapi BTCUSD_261225) left out; add a second call when its basis matters
pub async fn futures() -> anyhow::Result<Vec<Dated>> { Ok(futures_of(&ws::get_json_w(&format!("{FAPI}/fapi/v1/premiumIndex"), 10).await?)) }

fn futures_of(v: &Value) -> Vec<Dated> {
    v.as_array().into_iter().flatten().filter_map(|x| {
        let sym = x["symbol"].as_str()?;
        let (pair, date) = sym.split_once('_')?;
        let base = ["USDT", "USDC"].iter().find_map(|q| pair.strip_suffix(q))?;
        Some(Dated { ex: Exchange::Binance, base: alias::unified_base(Exchange::Binance, base), symbol: sym.into(),
            expiry_ms: super::yymmdd_0800(date)?, mark: opt_num(&x["markPrice"])? })
    }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn futures_from_premium_index() {
        let v = serde_json::json!([{"symbol": "BTCUSDT_261225", "markPrice": "82340.2"}, {"symbol": "BTCUSDT", "markPrice": "81000"},
            {"symbol": "ETHUSDT_270326", "markPrice": "2406.7"}, {"symbol": "BTCEUR_261225", "markPrice": "1"}]);
        let f = super::futures_of(&v);
        assert_eq!(f.len(), 2);
        assert_eq!((f[0].base.as_str(), f[0].expiry_ms, f[0].mark), ("BTC", crate::iso_ms("2026-12-25T08:00:00Z"), 82340.2));
        assert_eq!(f[1].symbol, "ETHUSDT_270326");
    }

    use super::*;
    use serde_json::json;

    fn ctx(market: Market, tier: &[&str]) -> (Arc<Ctx>, tokio::sync::mpsc::Receiver<Msg>) {
        let (tx, rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let tier_a: TierA = Arc::new(RwLock::new(tier.iter().map(|s| Arc::from(*s)).collect()));
        let c = Arc::new(Ctx { e: Emit { ex: Exchange::Binance, market, tx }, table: Default::default(), tier_a, conn_tx: unbounded_channel().0, odd: Default::default() });
        for (s, h) in [("BTCUSDT", 4), ("ETHUSDT", 8), ("币安人生USDT", 8)] {
            c.insert(&Instrument { symbol: s.into(), base: String::new(), quote: String::new(), ct_val: 1.0, funding_hours: Some(h), listed_ms: None });
        }
        (c, rx)
    }

    #[test]
    fn add_to_a_live_socket_reports_up() {
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let (conn_tx, mut crx) = unbounded_channel();
        let c = Arc::new(Ctx { e: Emit { ex: Exchange::Binance, market: Market::Spot, tx }, table: Default::default(), tier_a: Default::default(), conn_tx, odd: Default::default() });
        let (dyn_tx, mut drx) = unbounded_channel();
        let up = Arc::new(AtomicBool::new(true));
        let mut conns = vec![Conn { role: Role::Spot, name: "binance spot spot 1".into(), up: up.clone(), symbols: Arc::new(Mutex::new(vec!["AAAUSDT".into()])), streams: 3, dyn_tx, tasks: vec![] }];
        let inst = |s: &str| Instrument { symbol: s.into(), base: String::new(), quote: String::new(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        add(&c, &mut conns, &inst("NEWUSDT"));
        assert!(drx.try_recv().is_ok());
        match crx.try_recv().unwrap() {
            ConnEvent::Up { name, symbols, kinds, .. } => assert_eq!((&*name, symbols.len(), &*symbols[1], kinds), ("binance spot spot 1", 2, "NEWUSDT", Role::Spot.kinds())),
            _ => panic!("expected Up"),
        }
        add(&c, &mut conns, &inst("NEWUSDT"));
        assert!(crx.try_recv().is_err()); // known symbol: nothing
        up.store(false, Relaxed);
        add(&c, &mut conns, &inst("LATEUSDT"));
        assert!(crx.try_recv().is_err()); // down: the reconnect reports the list
        assert_eq!(conns[0].symbols.lock().unwrap().len(), 3);
    }

    /// A22: a removal unsubscribes, leaves the list and the table (so a later add subscribes it again), re-announces.
    #[test]
    fn remove_unsubscribes_and_re_adds() {
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let (conn_tx, mut crx) = unbounded_channel();
        let c = Arc::new(Ctx { e: Emit { ex: Exchange::Binance, market: Market::Spot, tx }, table: Default::default(), tier_a: Default::default(), conn_tx, odd: Default::default() });
        let (dyn_tx, mut drx) = unbounded_channel();
        let mut conns = vec![Conn { role: Role::Spot, name: "binance spot spot 1".into(), up: Arc::new(AtomicBool::new(true)), symbols: Arc::new(Mutex::new(vec![])), streams: 0, dyn_tx, tasks: vec![] }];
        let inst = |s: &str| Instrument { symbol: s.into(), base: String::new(), quote: String::new(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        for s in ["AAAUSDT", "BBBUSDT"] { add(&c, &mut conns, &inst(s)) }
        while drx.try_recv().is_ok() {}
        while crx.try_recv().is_ok() {}
        remove(&c, &mut conns, &"AAAUSDT".into());
        let m: serde_json::Value = serde_json::from_str(&drx.try_recv().unwrap()).unwrap();
        assert_eq!(m["method"], "UNSUBSCRIBE");
        assert!(m["params"].as_array().unwrap().iter().all(|p| p.as_str().unwrap().starts_with("aaausdt@")));
        match crx.try_recv().unwrap() { ConnEvent::Up { symbols, .. } => assert_eq!(symbols.iter().map(|s| &**s).collect::<Vec<_>>(), ["BBBUSDT"]), _ => panic!("expected Up") }
        assert!(c.sym("AAAUSDT").is_none() && c.sym("BBBUSDT").is_some());
        // unknown now: removing again does nothing, adding subscribes it again
        remove(&c, &mut conns, &"AAAUSDT".into());
        assert!(drx.try_recv().is_err());
        add(&c, &mut conns, &inst("AAAUSDT"));
        let m: serde_json::Value = serde_json::from_str(&drx.try_recv().unwrap()).unwrap();
        assert_eq!(m["method"], "SUBSCRIBE");
        assert_eq!(conns[0].symbols.lock().unwrap().len(), 2);
    }

    /// feeds frames; returns what was emitted and the deltas handed to the connection task
    fn feed(c: &Ctx, rx: &mut tokio::sync::mpsc::Receiver<Msg>, fs: &[&str]) -> (Vec<Msg>, Vec<Delta>) {
        let (dtx, mut drx) = unbounded_channel();
        let mut tops = HashMap::new();
        for f in fs { on_frame(c, &dtx, &mut tops, Frame::Text(f)) }
        let (mut m, mut d) = (vec![], vec![]);
        while let Ok(x) = rx.try_recv() { m.push(x) }
        while let Ok(x) = drx.try_recv() { d.push(x) }
        (m, d)
    }

    /// the scanner returns exactly what serde reads wherever it returns anything, reads every captured layout, and
    /// leaves every surprise to serde
    #[test]
    fn book_ticker_scan_equals_serde() {
        let serde_path = |t: &str| -> Option<(String, i64, String, String, String, String, String)> {
            let env = serde_json::from_str::<Env>(t).ok()?;
            let (sym, kind) = env.stream.split_once('@')?;
            if kind != "bookTicker" { return None }
            let m = serde_json::from_str::<BboMsg>(env.data.get()).ok()?;
            Some((sym.into(), m.e, m.s.to_string(), m.b.into(), m.bq.into(), m.a.into(), m.aq.into()))
        };
        let scanned = |t: &str| scan_book_ticker(t).map(|(sym, m)| (sym.to_string(), m.e, m.s.to_string(), m.b.to_string(), m.bq.to_string(), m.a.to_string(), m.aq.to_string()));
        let real = [
            // captured: perp (fstream, with e / ps / T / E / st) and spot (no E)
            r#"{"stream":"btcusdc@bookTicker","data":{"e":"bookTicker","u":12000888512506,"s":"BTCUSDC","ps":"BTCUSDC","b":"77346.9","B":"0.780","a":"77347.0","A":"0.817","T":1793710285586,"E":1793710285586,"st":1}}"#,
            r#"{"stream":"runeusdt@bookTicker","data":{"u":5355396210,"s":"RUNEUSDT","b":"0.58000000","B":"8033.50000000","a":"0.58100000","A":"1627.00000000"}}"#,
            // reordered, exponents, negative / big E, no s, members after data... all equal to serde's reading
            r#"{"stream":"xusdt@bookTicker","data":{"A":"1e-7","a":"1E+3","E":9007199254740993,"B":"-0","b":"0.0","s":"XUSDT","u":1}}"#,
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","B":"2","a":"3","A":"4","E":-5}}"#,
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","B":"2","a":"3","A":"4","E":0,"q":true,"n":null,"f":1.5}}"#,
        ];
        for t in real { assert_eq!(scanned(t), serde_path(t), "{t}"); assert!(scanned(t).is_some(), "{t}") }
        let surprises = [
            r#"{"stream":"xusdt@depth@100ms","data":{"e":"depthUpdate","E":7,"s":"XUSDT","U":10,"u":12,"b":[["9","0"]],"a":[]}}"#,
            r#"{"result":null,"id":1}"#,
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","B":"2","a":"3"}}"#, // a side missing: serde errors too
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","B":"2","a":"3","A":"4","E":"5"}}"#, // E as a string: serde errors too
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","B":"2","a":"3","A":"4","E":5.5}}"#,
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","b":"2","B":"2","a":"3","A":"4"}}"#, // repeated: serde errors too
            r#"{"stream":"xusdt@bookTicker","data":{"s":"X\"Y","b":"1","B":"2","a":"3","A":"4"}}"#, // an escape: left to serde
            r#"{"stream":"xusdt@bookTicker","data":{"x":{"b":"9"},"b":"1","B":"2","a":"3","A":"4"}}"#, // nested: left to serde
            r#"{"stream":"xusdt@bookTicker","data":{"b":"1","B":"2","a":"3","A":"4"},"extra":1}"#,
            r#"{"data":{"b":"1","B":"2","a":"3","A":"4"},"stream":"xusdt@bookTicker"}"#,
        ];
        for t in surprises {
            assert_eq!(scanned(t), None, "{t}");
            // where serde does read a bookTicker from a surprise, the slow path still emits it (nested / extra / reordered envelope)
            let _ = serde_path(t);
        }
        // through on_frame: a scanned frame emits the same Msg as the serde path did (same symbol table, same recv stamping)
        let (c, mut rx) = ctx(Market::Perp, &["BTCUSDT"]);
        let btc = real[0].replace("btcusdc", "btcusdt").replace("BTCUSDC", "BTCUSDT");
        let (m, _) = feed(&c, &mut rx, &[btc.as_str(), real[3]]);
        assert_eq!(m.len(), 1, "an unknown symbol is dropped");
        assert_eq!((&*m[0].symbol, m[0].ts, format!("{:?}", m[0].ev)), ("BTCUSDT", 1793710285586, "Bbo { bid: 77346.9, bid_qty: 0.78, ask: 77347.0, ask_qty: 0.817 }".to_string()));
    }

    #[test]
    fn hot_streams_parse_borrowed() {
        let (c, mut rx) = ctx(Market::Perp, &["ETHUSDT"]);
        conn_streams(&c, Role::Public, &["BTCUSDT".into(), "ETHUSDT".into()]);
        let (m, d) = feed(&c, &mut rx, &[
            r#"{"result":null,"id":1}"#,
            r#"{"stream":"btcusdt@aggTrade","data":{"e":"aggTrade","E":2,"a":5,"s":"BTCUSDT","p":"100.5","q":"0.2","f":1,"l":2,"T":3,"m":true}}"#,
            r#"{"stream":"btcusdt@depth20@500ms","data":{"e":"depthUpdate","E":6,"T":6,"s":"BTCUSDT","U":1,"u":2,"pu":0,"b":[["99","1"]],"a":[["101","2"],["102","3"]]}}"#,
            r#"{"stream":"ethusdt@depth@100ms","data":{"e":"depthUpdate","E":7,"T":7,"s":"ETHUSDT","U":10,"u":12,"pu":9,"b":[["9","0"]],"a":[]}}"#,
            // tier A's real-time bbo
            r#"{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":1,"s":"ETHUSDT","b":"10","B":"1","a":"11","A":"2","T":4,"E":5}}"#,
            r#"{"stream":"!markPrice@arr@1s","data":[{"e":"markPriceUpdate","E":9,"s":"BTCUSDT","p":"100","P":"100","i":"99.9","r":"0.0001","T":10},{"e":"markPriceUpdate","E":9,"s":"XYZUSDT","p":"1","i":"1","r":"0","T":10}]}"#,
            r#"{"stream":"!forceOrder@arr","data":{"e":"forceOrder","E":11,"o":{"s":"BTCUSDT","S":"SELL","q":"0.5","p":"98","ap":"98.5","T":12}}}"#,
            r#"{"stream":"币安人生usdt@aggTrade","data":{"s":"币安人生USDT","p":"1","q":"2","T":13,"m":false}}"#,
            // an escaped stream name still finds its symbol (Cow)
            r#"{"stream":"\u5e01\u5b89\u4eba\u751fusdt@aggTrade","data":{"p":"1","q":"2","T":14,"m":false}}"#,
        ]);
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(got, [
            ("BTCUSDT", 3, "Trade { px: 100.5, qty: 0.2, side: Sell }".to_string()),
            ("BTCUSDT", 6, "Book { snapshot: true, bids: [(99.0, 1.0)], asks: [(101.0, 2.0), (102.0, 3.0)] }".into()),
            // the tail's bbo is the snapshot's top, at the snapshot's ts
            ("BTCUSDT", 6, "Bbo { bid: 99.0, bid_qty: 1.0, ask: 101.0, ask_qty: 2.0 }".into()),
            ("ETHUSDT", 5, "Bbo { bid: 10.0, bid_qty: 1.0, ask: 11.0, ask_qty: 2.0 }".into()),
            // 4 h interval: 0.0001 per interval -> 0.000025 per hour
            ("BTCUSDT", 9, "Mark { mark: 100.0, index: Some(99.9), funding: Some(2.5e-5), next_funding_ms: Some(10) }".into()),
            ("BTCUSDT", 12, "Liquidation { px: 98.5, qty: 0.5, side: Sell }".into()),
            ("币安人生USDT", 13, "Trade { px: 1.0, qty: 2.0, side: Buy }".into()),
            ("币安人生USDT", 14, "Trade { px: 1.0, qty: 2.0, side: Buy }".into()),
        ]);
        assert_eq!(d.len(), 1);
        assert_eq!((&*d[0].sym, d[0].ts, d[0].first, d[0].fin, d[0].pu, d[0].bids.clone()), ("ETHUSDT", 7, 10, 12, Some(9), vec![(9.0, 0.0)]));

        let (c, mut rx) = ctx(Market::Spot, &["ETHUSDT"]);
        let (m, d) = feed(&c, &mut rx, &[
            r#"{"stream":"btcusdt@trade","data":{"e":"trade","E":2,"s":"BTCUSDT","t":7,"p":"5","q":"1","T":3,"m":false,"M":true}}"#,
            r#"{"stream":"btcusdt@depth20@100ms","data":{"lastUpdateId":5,"bids":[["4","1"]],"asks":[["6","1"]]}}"#,
            r#"{"stream":"ethusdt@depth@100ms","data":{"e":"depthUpdate","E":7,"s":"ETHUSDT","U":10,"u":12,"b":[],"a":[["11","1"]]}}"#,
        ]);
        assert_eq!(m.iter().map(|m| m.ev.kind()).collect::<Vec<_>>(), ["trade", "book", "bbo"]);
        // spot depth20 carries no time: recv stands in, for its bbo too
        assert!(m[0].ts == 3 && m[1].ts == m[1].recv && m[2].ts == m[2].recv);
        assert_eq!((d[0].first, d[0].fin, d[0].pu), (10, 12, None));
    }

    /// A31: the full-market sockets subscribe no bookTicker; the per-base handlers (`spawn`) still read it
    #[test]
    fn book_ticker_for_tier_a_only() {
        let (c, mut rx) = ctx(Market::Perp, &["ETHUSDT"]);
        let syms: Vec<Arc<str>> = vec!["BTCUSDT".into(), "ETHUSDT".into()];
        assert_eq!(conn_streams(&c, Role::Public, &syms), ["btcusdt@depth20@500ms", "ethusdt@depth@100ms", "ethusdt@bookTicker"]);
        assert_eq!(conn_streams(&c, Role::Spot, &syms), ["btcusdt@trade", "btcusdt@depth20@100ms", "ethusdt@trade", "ethusdt@bookTicker", "ethusdt@depth@100ms"]);
        for role in [Role::Market, Role::MarketAll, Role::SpotAll] {
            assert!(!conn_streams(&c, role, &syms).concat().contains("bookTicker"), "{role:?}");
        }
        // captured perp and spot bookTicker frames through the per-base handlers
        on_perp(&c.e, "BTCUSDT", &AtomicU32::new(8), Frame::Text(r#"{"stream":"btcusdt@bookTicker","data":{"e":"bookTicker","u":12000888512506,"s":"BTCUSDT","ps":"BTCUSDT","b":"77346.9","B":"0.780","a":"77347.0","A":"0.817","T":1793710285586,"E":1793710285586,"st":1}}"#));
        on_spot(&c.e, "BTCUSDT", Frame::Text(r#"{"stream":"btcusdt@bookTicker","data":{"u":5355396210,"s":"BTCUSDT","b":"0.58000000","B":"8033.50000000","a":"0.58100000","A":"1627.00000000"}}"#));
        let m: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|m| format!("{:?}", m.ev)).collect();
        assert_eq!(m, ["Bbo { bid: 77346.9, bid_qty: 0.78, ask: 77347.0, ask_qty: 0.817 }", "Bbo { bid: 0.58, bid_qty: 8033.5, ask: 0.581, ask_qty: 1627.0 }"]);
    }

    /// A31: a tail snapshot emits a Bbo only when its top moved (tier A's comes from its bookTicker, its diff book emits none)
    #[test]
    fn bbo_derived_from_books() {
        let (c, mut rx) = ctx(Market::Perp, &[]);
        // the captured depth20@500ms shape (levels cut to 3): the same top twice, a size change, a new best bid
        let snap = |e: i64, b0: &str| format!(r#"{{"stream":"btcusdt@depth20@500ms","data":{{"e":"depthUpdate","E":{e},"T":{e},"s":"BTCUSDT","ps":"BTCUSDT","U":1,"u":2,"pu":0,"b":[{b0},["0.1229000","9864"],["0.1228000","9481"]],"a":[["0.1232000","2161"],["0.1233000","4604"],["0.1234000","9006"]],"st":1}}}}"#);
        let (m, _) = feed(&c, &mut rx, &[&snap(1, r#"["0.1230000","4943"]"#), &snap(2, r#"["0.1230000","4943"]"#), &snap(3, r#"["0.1230000","5000"]"#), &snap(4, r#"["0.1231000","10"]"#)]);
        assert_eq!(m.iter().filter(|m| m.ev.kind() == "book").count(), 4);
        let bbos: Vec<_> = m.iter().filter(|m| m.ev.kind() == "bbo").map(|m| (m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(bbos, [
            (1, "Bbo { bid: 0.123, bid_qty: 4943.0, ask: 0.1232, ask_qty: 2161.0 }".to_string()),
            (3, "Bbo { bid: 0.123, bid_qty: 5000.0, ask: 0.1232, ask_qty: 2161.0 }".into()),
            (4, "Bbo { bid: 0.1231, bid_qty: 10.0, ask: 0.1232, ask_qty: 2161.0 }".into()),
        ]);
    }

    #[test]
    fn perp_instruments_keep_trading_perpetuals() {
        let info = json!({"symbols": [
            {"symbol": "BTCUSDT", "status": "TRADING", "contractType": "PERPETUAL", "baseAsset": "BTC", "quoteAsset": "USDT", "onboardDate": 1569398400000i64},
            {"symbol": "BTCUSDT_251226", "status": "TRADING", "contractType": "CURRENT_QUARTER", "baseAsset": "BTC", "quoteAsset": "USDT"},
            {"symbol": "OLDUSDT", "status": "SETTLING", "contractType": "PERPETUAL", "baseAsset": "OLD", "quoteAsset": "USDT"},
            {"symbol": "XAUUSDT", "status": "TRADING", "contractType": "TRADIFI_PERPETUAL", "baseAsset": "XAU", "quoteAsset": "USDT"}]});
        let hours = funding_hours(&json!([{"symbol": "XAUUSDT", "fundingIntervalHours": 4}]));
        let got: Vec<_> = perp_instruments(&info, &hours).into_iter().map(|i| (i.symbol, i.funding_hours, i.listed_ms, i.ct_val)).collect();
        assert_eq!(got, [("BTCUSDT".into(), Some(8), Some(1569398400000), 1.0), ("XAUUSDT".into(), Some(4), None, 1.0)]);
    }

    #[test]
    fn spot_instruments_keep_trading_all_quotes() {
        let v = spot_instruments(&json!({"symbols": [
            {"symbol": "BTCUSDT", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USDT"},
            {"symbol": "ETHBTC", "status": "TRADING", "baseAsset": "ETH", "quoteAsset": "BTC"},
            {"symbol": "XBREAK", "status": "BREAK", "baseAsset": "X", "quoteAsset": "BREAK"}]}));
        let got: Vec<_> = v.iter().map(|i| (&*i.symbol, &*i.base, &*i.quote, i.funding_hours)).collect();
        assert_eq!(got, [("BTCUSDT", "BTC", "USDT", None), ("ETHBTC", "ETH", "BTC", None)]);
    }

    #[test]
    fn plan_fills_in_order_under_cap() {
        let syms: Vec<Arc<str>> = (0..1400).map(|i| Arc::from(format!("S{i}USDT"))).collect();
        let tier: HashSet<Arc<str>> = syms[..150].iter().cloned().collect();
        // /public: 150 tier-A symbols at weight 9 dealt over three sockets (50 each, the hottest three on three
        // sockets), the tail topping them up, then two more
        for (role, n, chunks) in [(Role::Public, 800, 5), (Role::Market, 800, 2), (Role::Spot, 1383, 4), (Role::MarketAll, 800, 1)] {
            let p = plan(role, &syms[..n], &tier);
            assert_eq!(p.len(), chunks, "{role:?}");
            assert!(p.iter().all(|(u, c)| *u <= role.cap() && *u == c.iter().map(|s| weight(role, s, tier.contains(s))).sum::<usize>()));
            let mut flat: Vec<_> = p.iter().flat_map(|c| c.1.clone()).collect();
            flat.sort();
            let mut want = syms[..n].to_vec();
            want.sort();
            assert_eq!(flat, want, "{role:?}: every symbol once");
            if role == Role::Public {
                assert_eq!(p.iter().map(|c| c.1.iter().filter(|s| tier.contains(*s)).count()).collect::<Vec<_>>(), [50, 50, 50, 0, 0]);
                assert_eq!((&*p[0].1[0], &*p[1].1[0], &*p[2].1[0], &*p[0].1[1]), ("S0USDT", "S1USDT", "S2USDT", "S3USDT"));
            }
        }
    }

    #[test]
    fn streams_for_by_tier_and_subscribe_batches() {
        assert_eq!(streams_for(Role::Public, "btcusdt", true), ["btcusdt@depth@100ms", "btcusdt@bookTicker"]);
        assert_eq!(streams_for(Role::Public, "btcusdt", false), ["btcusdt@depth20@500ms"]);
        assert_eq!(streams_for(Role::Spot, "btcusdt", false), ["btcusdt@trade", "btcusdt@depth20@100ms"]);
        assert_eq!(streams_for(Role::Spot, "btcusdt", true), ["btcusdt@trade", "btcusdt@bookTicker", "btcusdt@depth@100ms"]);
        let streams: Vec<String> = (0..250).map(|i| format!("s{i}@aggTrade")).collect();
        let m: Vec<Value> = subscribe_msgs(&streams).iter().map(|m| serde_json::from_str(m).unwrap()).collect();
        assert_eq!(m.iter().map(|m| m["params"].as_array().unwrap().len()).collect::<Vec<_>>(), [100, 100, 50]);
        assert!(m.iter().all(|m| m["method"] == "SUBSCRIBE") && m[0]["params"][0] == "s0@aggTrade" && m[2]["params"][49] == "s249@aggTrade");
        let ids: Vec<u64> = m.iter().map(|m| m["id"].as_u64().unwrap()).collect();
        assert!(ids[0] < ids[1] && ids[1] < ids[2]);
    }

    fn delta(first: i64, fin: i64, pu: Option<i64>) -> Delta { Delta { sym: "X".into(), recv: 0, ts: 0, first, fin, pu, bids: vec![], asks: vec![] } }
    fn fins<'a>(v: impl IntoIterator<Item = &'a Delta>) -> Vec<i64> { v.into_iter().map(|d| d.fin).collect() }

    #[test]
    fn book_state_resyncs_one_symbol_perp() {
        let mut b = BookState::default();
        assert!(matches!(b.on_delta(delta(85, 90, Some(84)), true), Act::Request));
        assert!(matches!(b.on_delta(delta(91, 95, Some(90)), true), Act::Drop));
        b.on_delta(delta(99, 101, Some(98)), true);
        b.on_delta(delta(102, 105, Some(101)), true);
        // u 90 / 95 are inside the snapshot, U 99 u 101 straddles L 100, pu 101 chains
        assert_eq!(fins(&b.on_snapshot(100, true).unwrap()), [101, 105]);
        assert!(!b.resync && !b.requested);
        assert!(matches!(b.on_delta(delta(106, 107, Some(105)), true), Act::Emit(_)));
        // a reconnect keeps the book: an event that missed nothing still chains
        assert!(matches!(b.on_delta(delta(108, 109, Some(107)), true), Act::Emit(_)));
        // the first event after a reconnect that missed updates: a gap, which asks for a snapshot once and buffers
        assert!(matches!(b.on_delta(delta(120, 122, Some(119)), true), Act::Request));
        assert!(b.resync && b.gap && fins(&b.pending) == [122]);
        assert!(matches!(b.on_delta(delta(123, 125, Some(122)), true), Act::Drop));
        // a snapshot older than every buffered event: not applied, the next delta asks again
        assert!(b.on_snapshot(50, true).is_none());
        assert!(b.resync && !b.requested && b.pending.len() == 2);
        assert!(matches!(b.on_delta(delta(126, 128, Some(125)), true), Act::Request));
        // newer than everything buffered: the next event must straddle it
        assert_eq!(b.on_snapshot(200, true).unwrap().len(), 0);
        assert!(matches!(b.on_delta(delta(150, 199, Some(149)), true), Act::Drop));
        assert!(matches!(b.on_delta(delta(195, 205, Some(194)), true), Act::Emit(_)));
        assert!(matches!(b.on_delta(delta(206, 207, Some(205)), true), Act::Emit(_)));
        // not resyncing: a late snapshot is ignored
        assert!(b.on_snapshot(300, true).is_none());
        // the buffer keeps the newest 256
        let mut b = BookState::default();
        for i in 0..300 { b.on_delta(delta(i * 2, i * 2 + 1, None), true); }
        assert_eq!((b.pending.len(), b.pending[0].fin), (256, 89));
    }

    #[test]
    fn book_state_spot_rule() {
        let mut b = BookState::default();
        b.on_delta(delta(5, 10, None), false);
        assert_eq!(b.on_snapshot(8, false).unwrap().len(), 1);
        assert!(matches!(b.on_delta(delta(11, 12, None), false), Act::Emit(_)));
        assert!(matches!(b.on_delta(delta(14, 15, None), false), Act::Request));
    }
}
