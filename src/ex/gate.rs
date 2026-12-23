//! Gate: spot/margin on api.gateio.ws/ws/v4, USDT futures on fx-ws, options on op-ws.
//! Futures and options sizes are in contracts; converted to base units with the contract multiplier.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const REST: &str = "https://api.gateio.ws/api/v4";

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Gate, market: sub.market, tx };
    let (base, quote) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    let sym = format!("{base}_{quote}");
    match sub.market {
        Market::Spot => {
            let spec = subscribe(Spec::new("gate Spot", "wss://api.gateio.ws/ws/v4/"), "spot", &[
                ("spot.trades", vec![sym.clone()]),
                ("spot.order_book", vec![sym.clone(), "50".into(), "100ms".into()]),
                ("spot.book_ticker", vec![sym.clone()]),
            ]);
            vec![tokio::spawn(ws::run(spec, move |f| on_spot(&e, f)))]
        }
        // the margin book is the spot book (Spot already streams it): only the borrow rates are new
        Market::Margin => vec![tokio::spawn(ws::poll("gate borrow".into(), Duration::from_secs(300), move || poll_borrow(e.clone(), [base.clone(), quote.clone()])))],
        Market::Perp => {
            let (e2, sym2) = (e.clone(), sym.clone());
            vec![
                tokio::spawn(async move {
                    // ponytail: interval read once per task start; Gate can change it mid-session (8h -> 4h), poll the contract if that matters
                    let (mult, hours) = multiplier(&format!("{REST}/futures/usdt/contracts/{sym}")).await;
                    let spec = subscribe(Spec::new("gate perp", "wss://fx-ws.gateio.ws/v4/ws/usdt"), "futures", &[
                        ("futures.trades", vec![sym.clone()]),
                        ("futures.order_book", vec![sym.clone(), "50".into(), "0".into()]),
                        ("futures.book_ticker", vec![sym.clone()]),
                        ("futures.tickers", vec![sym.clone()]),
                        ("futures.public_liquidates", vec![sym.clone()]),
                    ]);
                    ws::run(spec, move |f| on_perp(&e, mult, hours, f)).await
                }),
                tokio::spawn(ws::poll("gate ls".into(), Duration::from_secs(60), move || poll_ls(e2.clone(), sym2.clone()))),
            ]
        }
        Market::Option => {
            let e2 = e.clone();
            let (u, u2) = (sym.clone(), sym.clone());
            vec![
                tokio::spawn(async move {
                    loop {
                        let names = match option_names(&u).await {
                            Ok(n) if !n.is_empty() => n,
                            r => { eprintln!("[gate option] contract list: {r:?}"); tokio::time::sleep(Duration::from_secs(10)).await; continue }
                        };
                        // ponytail: one multiplier for the whole chain (all BTC options are 0.01 today); per-contract map if they ever differ
                        let (mult, _) = multiplier(&format!("{REST}/options/contracts/{}", names[0])).await;
                        let spec = subscribe(Spec::new("gate option", "wss://op-ws.gateio.live/v4/ws"), "options", &[
                            ("options.contract_tickers", names),
                            ("options.ul_trades", vec![u.clone()]),
                        ]);
                        let (e, mut fwd) = (e.clone(), std::collections::HashMap::new());
                        // ponytail: the contract list is fixed per session; rebuilt every 6h to pick up new listings
                        let _ = tokio::time::timeout(Duration::from_secs(6 * 3600), ws::run(spec, move |f| on_option(&e, mult, &mut fwd, f))).await;
                    }
                }),
                tokio::spawn(ws::poll("gate optinfo".into(), Duration::from_secs(600), move || poll_option_info(e2.clone(), u2.clone()))),
            ]
        }
    }
}

/// adds one subscribe message per channel plus the app-level ping
fn subscribe(mut spec: Spec, prefix: &str, chans: &[(&str, Vec<String>)]) -> Spec {
    for (ch, payload) in chans {
        spec = spec.sub(serde_json::json!({"time": now_ms() / 1000, "channel": ch, "event": "subscribe", "payload": payload}).to_string());
    }
    spec.ping(Duration::from_secs(10), format!(r#"{{"time":0,"channel":"{prefix}.ping"}}"#))
}

/// contract multiplier (quanto_multiplier for futures, multiplier for options) and the funding interval in hours
/// (futures only, from funding_interval seconds); retries until the multiplier is found
async fn multiplier(url: &str) -> (f64, Option<f64>) {
    loop {
        match ws::get_json(url).await {
            Ok(v) => {
                let m = opt_num(&v["quanto_multiplier"]).or_else(|| opt_num(&v["multiplier"]));
                let hours = opt_num(&v["funding_interval"]).map(|s| s / 3600.0).filter(|h| *h > 0.0);
                if let Some(m) = m.filter(|m| *m > 0.0) { return (m, hours); }
                eprintln!("[gate] no multiplier in {url}");
            }
            Err(err) => eprintln!("[gate] {err:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// {"channel": "...", "event": "update"|"all", "result": ...}; returns (channel, result)
fn unwrap(f: Frame) -> Option<(String, Value)> {
    let Frame::Text(t) = f else { return None };
    let mut v: Value = serde_json::from_str(t).ok()?;
    if !matches!(v["event"].as_str(), Some("update" | "all")) { return None; }
    Some((v["channel"].as_str()?.to_string(), v["result"].take()))
}

/// results are either one object or an array of them
fn each(v: &Value) -> Vec<&Value> {
    match v { Value::Array(a) => a.iter().collect(), v => vec![v] }
}

fn side_of(size: f64) -> Side { if size < 0.0 { Side::Sell } else { Side::Buy } }

fn on_spot(e: &Emit, f: Frame) {
    let Some((ch, d)) = unwrap(f) else { return };
    match ch.as_str() {
        "spot.trades" => {
            let side = if d["side"] == "sell" { Side::Sell } else { Side::Buy };
            e.send(d["currency_pair"].as_str().unwrap_or(""), num(&d["create_time_ms"]) as i64,
                Event::Trade { px: num(&d["price"]), qty: num(&d["amount"]), side });
        }
        "spot.order_book" => e.send(d["s"].as_str().unwrap_or(""), d["t"].as_i64().unwrap_or(0),
            Event::Book { snapshot: true, bids: levels(&d["bids"]), asks: levels(&d["asks"]) }),
        "spot.book_ticker" => e.send(d["s"].as_str().unwrap_or(""), d["t"].as_i64().unwrap_or(0),
            Event::Bbo { bid: num(&d["b"]), bid_qty: num(&d["B"]), ask: num(&d["a"]), ask_qty: num(&d["A"]) }),
        _ => {}
    }
}

/// `hours` = funding interval; funding is emitted per hour
fn on_perp(e: &Emit, mult: f64, hours: Option<f64>, f: Frame) {
    let Some((ch, d)) = unwrap(f) else { return };
    let lv = |v: &Value| v.as_array().map(|a| a.iter().map(|l| (num(&l["p"]), num(&l["s"]) * mult)).collect()).unwrap_or_default();
    match ch.as_str() {
        // size sign = taker side
        "futures.trades" => for t in each(&d) {
            let size = num(&t["size"]);
            e.send(t["contract"].as_str().unwrap_or(""), t["create_time_ms"].as_i64().unwrap_or(0),
                Event::Trade { px: num(&t["price"]), qty: size.abs() * mult, side: side_of(size) });
        },
        "futures.order_book" => e.send(d["contract"].as_str().unwrap_or(""), d["t"].as_i64().unwrap_or(0),
            Event::Book { snapshot: true, bids: lv(&d["bids"]), asks: lv(&d["asks"]) }),
        "futures.book_ticker" => e.send(d["s"].as_str().unwrap_or(""), d["t"].as_i64().unwrap_or(0),
            Event::Bbo { bid: num(&d["b"]), bid_qty: num(&d["B"]) * mult, ask: num(&d["a"]), ask_qty: num(&d["A"]) * mult }),
        "futures.tickers" => for t in each(&d) {
            let sym = t["contract"].as_str().unwrap_or("");
            let mark = num(&t["mark_price"]);
            e.send(sym, 0, Event::Mark { mark, index: opt_num(&t["index_price"]), funding: opt_num(&t["funding_rate"]).zip(hours).map(|(r, h)| r / h),
                next_funding_ms: t["funding_next_apply"].as_i64().map(|s| s * 1000) });
            let oi = num(&t["total_size"]) * mult;
            if oi.is_finite() { e.send(sym, 0, Event::OpenInterest { oi, oi_usd: Some(oi * mark).filter(|x| x.is_finite()) }); }
        },
        // size sign = liquidation order side; negative means a long was liquidated
        "futures.public_liquidates" => for l in each(&d) {
            let size = num(&l["size"]);
            e.send(l["contract"].as_str().unwrap_or(""), l["time_ms"].as_i64().or(l["time"].as_i64()).unwrap_or(0),
                Event::Liquidation { px: num(&l["price"]), qty: size.abs() * mult, side: side_of(size) });
        },
        _ => {}
    }
}

async fn poll_ls(e: Emit, sym: String) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("{REST}/futures/usdt/contract_stats?contract={sym}&limit=1")).await?;
    let r = &v[0];
    let ts = r["time"].as_i64().unwrap_or(0) * 1000;
    let pct = |x: f64| Some(x / (1.0 + x)).filter(|p| p.is_finite());
    for (key, kind) in [("lsr_account", LsKind::Accounts), ("top_lsr_account", LsKind::TopAccounts),
                        ("top_lsr_size", LsKind::TopPositions), ("lsr_taker", LsKind::TakerVolume)] {
        let Some(ratio) = opt_num(&r[key]) else { continue };
        let long_pct = if kind == LsKind::TakerVolume { None } else { pct(ratio) };
        e.send(&sym, ts, Event::LongShort { kind, ratio, long_pct });
    }
    Ok(())
}

// ponytail: the real margin borrow rate (/margin/uni/estimate_rate) needs a signed request; this uses the public
// Simple Earn lending rate (annualized, est_rate) as a proxy. Switch to estimate_rate once API keys exist.
async fn poll_borrow(e: Emit, assets: [String; 2]) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("{REST}/earn/uni/rate")).await?;
    for r in v.as_array().into_iter().flatten() {
        let Some(asset) = assets.iter().find(|a| r["currency"] == a.as_str()) else { continue };
        e.send(asset, 0, Event::BorrowRate { asset: asset.clone(), apr: num(&r["est_rate"]) });
    }
    Ok(())
}

async fn option_names(underlying: &str) -> anyhow::Result<Vec<String>> {
    let v = ws::get_json(&format!("{REST}/options/contracts?underlying={underlying}")).await?;
    Ok(v.as_array().into_iter().flatten().filter_map(|c| c["name"].as_str().map(String::from)).collect())
}

/// `fwd` remembers the last forward per contract so Forward is only sent on change
fn on_option(e: &Emit, mult: f64, fwd: &mut std::collections::HashMap<String, f64>, f: Frame) {
    let Some((ch, d)) = unwrap(f) else { return };
    match ch.as_str() {
        "options.contract_tickers" => for t in each(&d) {
            let sym = t["name"].as_str().unwrap_or("");
            e.send(sym, 0, Event::Mark { mark: num(&t["mark_price"]), index: opt_num(&t["index_price"]), funding: None, next_funding_ms: None });
            // underlying_price is the per-expiry forward (differs across expiries, index_price is spot)
            if let Some(px) = opt_num(&t["underlying_price"]).filter(|p| *p > 0.0) {
                if fwd.insert(sym.to_string(), px) != Some(px) { e.send(sym, 0, Event::Forward { px }); }
            }
            // IV is "0" when that side has no quote
            let iv = |v: &Value| opt_num(v).filter(|x| *x > 1e-4);
            e.send(sym, 0, Event::Greeks { mark_iv: num(&t["mark_iv"]), bid_iv: iv(&t["bid_iv"]), ask_iv: iv(&t["ask_iv"]),
                delta: num(&t["delta"]), gamma: num(&t["gamma"]), vega: num(&t["vega"]), theta: num(&t["theta"]) });
            let (bid, ask) = (num(&t["bid1_price"]), num(&t["ask1_price"]));
            if bid > 0.0 || ask > 0.0 {
                e.send(sym, 0, Event::Bbo { bid, bid_qty: num(&t["bid1_size"]) * mult, ask, ask_qty: num(&t["ask1_size"]) * mult });
            }
        },
        "options.ul_trades" => for t in each(&d) {
            let size = num(&t["size"]);
            let ts = t["create_time_ms"].as_i64().unwrap_or_else(|| num(&t["create_time"]) as i64 * 1000);
            e.send(t["contract"].as_str().unwrap_or(""), ts, Event::Trade { px: num(&t["price"]), qty: size.abs() * mult, side: side_of(size) });
        },
        _ => {}
    }
}

async fn poll_option_info(e: Emit, underlying: String) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("{REST}/options/contracts?underlying={underlying}")).await?;
    for c in v.as_array().into_iter().flatten() {
        e.send(c["name"].as_str().unwrap_or(""), 0, Event::OptionInfo {
            underlying: underlying.clone(), expiry_ms: c["expiration_time"].as_i64().unwrap_or(0) * 1000,
            strike: num(&c["strike_price"]), call: c["is_call"].as_bool() == Some(true) });
    }
    Ok(())
}

/// Recent REST history for the chart (1m); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `history` at `tf`-minute resolution; see `ex::history_until`.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let sym = format!("{}_{}", sub.base, sub.quote).to_uppercase();
    let perp = match sub.market { Market::Option => return Ok(History::default()), m => m == Market::Perp };
    // candle interval (spot and futures agree) and the contract_stats period not coarser than it (finest is 5m)
    let (iv, stats_iv, stats_min) = match tf { 1 => ("1m", "5m", 5), 5 => ("5m", "5m", 5), 15 => ("15m", "15m", 15),
        60 => ("1h", "1h", 60), 240 => ("4h", "4h", 240), _ => anyhow::bail!("gate: unsupported timeframe {tf}m") };
    let (start, end) = window_tf_until(tf, bars, until);
    let step = tf as i64 * 60_000;
    // spot: 1000 points per request, futures: 2000; from/to are inclusive seconds
    let per = if perp { 2000 } else { 1000 } * step;
    let urls = (0..).map(|k| end - k * per).take_while(|e| *e >= start).map(|e| ((e - per + step).max(start), e)).map(|(a, b)| if perp {
        format!("{REST}/futures/usdt/candlesticks?contract={sym}&interval={iv}&from={}&to={}", a / 1000, b / 1000)
    } else {
        format!("{REST}/spot/candlesticks?currency_pair={sym}&interval={iv}&from={}&to={}", a / 1000, b / 1000)
    }).collect();
    let candles = all(urls);
    if !perp {
        // spot rows: [t s, quote vol, close, high, low, open, base vol, closed]
        let klines: Vec<Kline> = candles.await?.iter().flat_map(|v| v.as_array().cloned().unwrap_or_default()).map(|r| Kline {
            t: num(&r[0]) as i64 * 1000, o: num(&r[5]), h: num(&r[3]), l: num(&r[4]), c: num(&r[2]), vol: num(&r[6]), buy: None,
        }).collect();
        return Ok(History { klines: tidy(klines, start, end, bars, tf), ..Default::default() });
    }
    // contract_stats with `from` returns `limit` rows ascending; funding: one row per settlement (>= 1h apart)
    // ponytail: one request each, capped at 2000 stats rows / 1000 settlements and 180 days back (venue limits)
    let (from_s, now_s) = (start / 1000, now_ms() / 1000);
    let to_s = until.map_or(now_s, |_| (end + step - 1) / 1000);
    let stats_n = (bars * tf as usize / stats_min + 2).min(2000);
    let (candles, contract, stats, fund) = tokio::join!(candles,
        get(format!("{REST}/futures/usdt/contracts/{sym}")),
        get(format!("{REST}/futures/usdt/contract_stats?contract={sym}&interval={stats_iv}&from={}&limit={stats_n}", (from_s - from_s % (stats_min as i64 * 60)).max(now_s - 180 * 86400 + 3600))),
        // settlement stamps can trail the hour by seconds, so `to` is now (or the end of an older window)
        get(format!("{REST}/futures/usdt/funding_rate?contract={sym}&from={}&to={to_s}&limit=1000", (from_s - 8 * 3600).max(now_s - 180 * 86400 + 60))));
    let contract = contract?;
    let mult = opt_num(&contract["quanto_multiplier"]).filter(|m| *m > 0.0).ok_or_else(|| anyhow::anyhow!("no quanto_multiplier: {contract}"))?;
    // same interval source as the live connector
    // ponytail: past settlements are scaled by today's interval; wrong only across an interval change
    let hours = opt_num(&contract["funding_interval"]).map(|s| s / 3600.0).filter(|h| *h > 0.0);
    let klines: Vec<Kline> = candles?.iter().flat_map(|v| v.as_array().cloned().unwrap_or_default()).map(|r| Kline {
        t: num(&r["t"]) as i64 * 1000, o: num(&r["o"]), h: num(&r["h"]), l: num(&r["l"]), c: num(&r["c"]), vol: num(&r["v"]) * mult, buy: None,
    }).collect();
    let mut h = History { klines: tidy(klines, start, end, bars, tf), ..Default::default() };
    let stats = stats.unwrap_or_else(|e| { eprintln!("[gate history] {e:#}"); Value::Null });
    for r in stats.as_array().into_iter().flatten() {
        let t = num(&r["time"]) as i64 * 1000;
        if t >= end + step { continue; } // the stats call returns rows from its start onward: past an older window
        if let Some(oi) = opt_num(&r["open_interest"]).filter(|x| *x > 0.0) { h.oi.push((t, oi * mult)); }
        if let Some(x) = opt_num(&r["lsr_account"]) { h.long_short.push((t, x)); }
        if let (Some(b), Some(s)) = (opt_num(&r["long_taker_size"]), opt_num(&r["short_taker_size"])) { h.taker.push((t, b * mult, s * mult)); }
    }
    if let Some(hours) = hours {
        let fund = fund.unwrap_or_else(|e| { eprintln!("[gate history] {e:#}"); Value::Null });
        // keep the settlement just before the window so the series covers its start
        let from = start - (hours * 3.6e6) as i64;
        h.funding = fund.as_array().into_iter().flatten().map(|r| (num(&r["t"]) as i64 * 1000, num(&r["r"]) / hours))
            .filter(|(t, r)| *t >= from && r.is_finite()).collect();
        h.funding.sort_by_key(|x| x.0);
    }
    for s in [&mut h.oi, &mut h.long_short] { s.sort_by_key(|x| x.0); }
    h.taker.sort_by_key(|x| x.0);
    Ok(h)
}

/// owned-URL GET so futures can be joined
async fn get(url: String) -> anyhow::Result<Value> { ws::get_json(&url).await }

/// GETs in order, at most 4 in flight (Gate public endpoints allow 200 req/10s)
async fn all(urls: Vec<String>) -> anyhow::Result<Vec<Value>> {
    use futures_util::{StreamExt, TryStreamExt};
    futures_util::stream::iter(urls).map(get).buffered(4).try_collect().await
}

/// ascending, gap-filled `tf` candles inside the window, the last `bars`
fn tidy(mut k: Vec<Kline>, start: i64, end: i64, bars: usize, tf: u32) -> Vec<Kline> {
    k.retain(|x| x.t >= start && x.c.is_finite());
    continuous_tf(k, end, bars, tf)
}

// ---- full market (design phase 3b): `instruments` + `spawn_all` ----

/// per symbol: contracts -> base (1.0 spot) and the funding interval in hours (perp), read per frame; additions insert
type Table = Arc<RwLock<HashMap<Arc<str>, (f64, Option<f64>)>>>;
/// one connection's symbols: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
/// symbols per socket: 1061 perp -> 4 (+1 liquidation), 2181 spot -> 9
const PER_CONN: usize = 270;
const PERP_KINDS: &[&str] = &["trade", "book", "bbo", "mark", "oi"];
const SPOT_KINDS: &[&str] = &["trade", "book", "bbo"];

fn prefix(market: Market) -> &'static str { if market == Market::Perp { "futures" } else { "spot" } }

/// Tradable USDT futures / spot pairs, all quotes. Margin and Option have no full-market path.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    let url = match market { Market::Perp => "futures/usdt/contracts", Market::Spot => "spot/currency_pairs", _ => return Ok(vec![]) };
    Ok(parse_instruments(market, &ws::get_json_w(&format!("{REST}/{url}"), 1).await?))
}

fn parse_instruments(market: Market, v: &Value) -> Vec<Instrument> {
    v.as_array().into_iter().flatten().filter_map(|o| {
        let i = match market {
            Market::Perp if o["status"] == "trading" && o["in_delisting"] != true => {
                let name = o["name"].as_str()?;
                let (base, quote) = name.rsplit_once('_')?;
                let t = o["launch_time"].as_i64().filter(|t| *t > 0).or(o["create_time"].as_i64()).filter(|t| *t > 0);
                Instrument { symbol: Arc::from(name), base: alias::unified_base(Exchange::Gate, base), quote: quote.into(), ct_val: num(&o["quanto_multiplier"]),
                    funding_hours: opt_num(&o["funding_interval"]).map(|s| (s / 3600.0).round() as u32).filter(|h| *h > 0), listed_ms: t.map(|t| t * 1000) }
            }
            Market::Spot if o["trade_status"] == "tradable" => Instrument { symbol: Arc::from(o["id"].as_str()?), base: o["base"].as_str()?.into(), quote: o["quote"].as_str()?.into(),
                ct_val: 1.0, funding_hours: None, listed_ms: o["buy_start"].as_i64().filter(|t| *t > 0).map(|t| t * 1000) },
            _ => return None,
        };
        (i.ct_val > 0.0).then_some(i)
    }).collect()
}

/// `time` must be within 60 s of the server's: built per connect (inside `dynamic`), never stored
fn sub_msg(ch: &str, payload: Value) -> String { json!({"time": now_ms() / 1000, "channel": ch, "event": "subscribe", "payload": payload}).to_string() }

/// One order_book message per symbol first (the channel takes one contract each), the list channels last: the socket
/// reads nothing while `session` sends, and the lists are what produce the inbound volume.
fn sub_msgs(market: Market, list: &[Arc<str>]) -> Vec<String> {
    let (p, depth) = (prefix(market), if market == Market::Perp { "0" } else { "100ms" });
    let mut m: Vec<String> = list.iter().map(|s| sub_msg(&format!("{p}.order_book"), json!([&**s, "20", depth]))).collect();
    let names: Vec<&str> = list.iter().map(|s| &**s).collect();
    let chans: &[&str] = if market == Market::Perp { &["trades", "book_ticker", "tickers"] } else { &["trades", "book_ticker"] };
    m.extend(chans.iter().map(|c| sub_msg(&format!("{p}.{c}"), json!(names))));
    m
}

fn spec_for(market: Market, name: &str) -> Spec {
    let url = if market == Market::Perp { "wss://fx-ws.gateio.ws/v4/ws/usdt" } else { "wss://api.gateio.ws/ws/v4/" };
    Spec::new(name, url).ping(Duration::from_secs(10), format!(r#"{{"time":0,"channel":"{}.ping"}}"#, prefix(market))).paced().send_gap(Duration::from_millis(50))
}

struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

/// `true`/`false` from `Spec::state` -> ConnEvent Up / Down
fn watch(name: Arc<str>, symbols: impl Fn() -> Arc<[Arc<str>]> + Send + 'static, kinds: &'static [&'static str], conn_tx: ConnTx) -> (mpsc::UnboundedSender<bool>, JoinHandle<()>, Arc<AtomicBool>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    (tx, tokio::spawn(async move {
        while let Some(up) = rx.recv().await {
            f.store(up, Ordering::Relaxed);
            let _ = conn_tx.send(if up { ConnEvent::Up { name: name.clone(), symbols: symbols(), kinds, recv: now_ms() } } else { ConnEvent::Down { name: name.clone(), recv: now_ms() } });
        }
    }), flag)
}

/// One paced socket; dropping it aborts its tasks
struct Conn { name: Arc<str>, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

fn conn(e: &Emit, i: usize, symbols: Vec<Arc<str>>, table: &Table, conn_tx: &ConnTx) -> Conn {
    let market = e.market;
    let (name, list): (Arc<str>, List) = (format!("gate {market:?} {i}").to_lowercase().into(), Arc::new(Mutex::new(symbols)));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let l = list.clone();
    let kinds = if market == Market::Perp { PERP_KINDS } else { SPOT_KINDS };
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, kinds, conn_tx.clone());
    let sp = spec_for(market, &name).state(st_tx).dynamic(move || sub_msgs(market, &l.lock().unwrap()), dyn_rx);
    let (e, table) = (e.clone(), table.clone());
    let run = tokio::spawn(ws::run(sp, move |f| on_all(&e, &table.read().unwrap(), f)));
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// Frames of the full-market sockets; unknown symbols are dropped. A rejected subscribe is printed (`unwrap` would hide it).
fn on_all(e: &Emit, table: &HashMap<Arc<str>, (f64, Option<f64>)>, f: Frame) {
    if let Frame::Text(t) = &f { if t.contains("\"error\":{") { eprintln!("[gate] {t}"); } }
    let Some((ch, d)) = unwrap(f) else { return };
    let get = |s: &Value| table.get_key_value(s.as_str().unwrap_or(""));
    let lv = |v: &Value, mult: f64| -> Vec<(f64, f64)> {
        v.as_array().map(|a| a.iter().map(|l| if l.is_array() { (num(&l[0]), num(&l[1]) * mult) } else { (num(&l["p"]), num(&l["s"]) * mult) }).collect()).unwrap_or_default()
    };
    let t = d["t"].as_i64().unwrap_or(0);
    match ch.as_str() {
        "futures.trades" => for x in each(&d) {
            let Some((s, &(m, _))) = get(&x["contract"]) else { continue };
            let size = num(&x["size"]);
            e.send_arc(s, x["create_time_ms"].as_i64().unwrap_or(0), Event::Trade { px: num(&x["price"]), qty: size.abs() * m, side: side_of(size) });
        },
        "spot.trades" => if let Some((s, _)) = get(&d["currency_pair"]) {
            let side = if d["side"] == "sell" { Side::Sell } else { Side::Buy };
            e.send_arc(s, num(&d["create_time_ms"]) as i64, Event::Trade { px: num(&d["price"]), qty: num(&d["amount"]), side });
        },
        "futures.order_book" | "spot.order_book" => if let Some((s, &(m, _))) = get(if ch.starts_with('f') { &d["contract"] } else { &d["s"] }) {
            e.send_arc(s, t, Event::Book { snapshot: true, bids: lv(&d["bids"], m), asks: lv(&d["asks"], m) });
        },
        "futures.book_ticker" | "spot.book_ticker" => if let Some((s, &(m, _))) = get(&d["s"]) {
            e.send_arc(s, t, Event::Bbo { bid: num(&d["b"]), bid_qty: num(&d["B"]) * m, ask: num(&d["a"]), ask_qty: num(&d["A"]) * m });
        },
        "futures.tickers" => for x in each(&d) {
            let Some((s, &(m, h))) = get(&x["contract"]) else { continue };
            emit_mark_oi(e, s, m, h, x);
        },
        // size sign = liquidation order side; negative means a long was liquidated
        "futures.public_liquidates" => for x in each(&d) {
            let Some((s, &(m, _))) = get(&x["contract"]) else { continue };
            let size = num(&x["size"]);
            e.send_arc(s, x["time_ms"].as_i64().or(x["time"].as_i64()).unwrap_or(0), Event::Liquidation { px: num(&x["price"]), qty: size.abs() * m, side: side_of(size) });
        },
        _ => {}
    }
}

/// mark / index / hourly funding / OI of one `tickers` row (REST and ws rows share the field names)
fn emit_mark_oi(e: &Emit, s: &Arc<str>, mult: f64, hours: Option<f64>, x: &Value) {
    let mark = num(&x["mark_price"]);
    e.send_arc(s, 0, Event::Mark { mark, index: opt_num(&x["index_price"]), funding: opt_num(&x["funding_rate"]).zip(hours).map(|(r, h)| r / h),
        next_funding_ms: x["funding_next_apply"].as_i64().map(|s| s * 1000) });
    let oi = num(&x["total_size"]) * mult;
    if oi.is_finite() { e.send_arc(s, 0, Event::OpenInterest { oi, oi_usd: Some(oi * mark).filter(|x| x.is_finite()) }); }
    // A29: the venue's own 24 h ticker; Gate gives a change % instead of the price 24 h ago, turned back into it
    let (last, chg) = (num(&x["last"]), num(&x["change_percentage"]));
    if last > 0.0 {
        let open24h = if chg.is_finite() && chg > -100.0 { last / (1.0 + chg / 100.0) } else { f64::NAN };
        e.send_arc(s, 0, Event::Ticker { last, open24h, high: num(&x["high_24h"]), low: num(&x["low_24h"]), vol: num(&x["volume_24h_base"]), quote_vol: num(&x["volume_24h_quote"]) });
    }
}

/// Whole market of one Gate market: 270 symbols per paced socket (+ one `!all` liquidation socket on perp), a one-shot
/// tickers call for quiet symbols. Margin and Option stay on the per-base path. `tier_a` is unused: no diff channel (see
/// the architecture doc, 3b as built).
pub fn spawn_all(market: Market, universe: Vec<Instrument>, _tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Perp | Market::Spot) { return Handle::empty() }
    let e = Emit { ex: Exchange::Gate, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| (i.symbol.clone(), (i.ct_val, i.funding_hours.map(f64::from)))).collect()));
    let mut conns: Vec<Conn> = universe.chunks(PER_CONN).enumerate()
        .map(|(i, c)| conn(&e, i, c.iter().map(|x| x.symbol.clone()).collect(), &table, &conn_tx)).collect();
    let mut tasks = vec![];
    if market == Market::Perp {
        let t = table.clone();
        let (st_tx, st, _) = watch("gate perp liq".into(), move || t.read().unwrap().keys().cloned().collect(), &["liq"], conn_tx.clone());
        let sp = spec_for(market, "gate perp liq").state(st_tx).sub(sub_msg("futures.public_liquidates", json!(["!all"])));
        let (e2, t2) = (e.clone(), table.clone());
        tasks.extend([st, tokio::spawn(ws::run(sp, move |f| on_all(&e2, &t2.read().unwrap(), f)))]);
    }
    let (e2, t2) = (e.clone(), table.clone());
    tasks.push(tokio::spawn(async move { if let Err(err) = seed(&e2, &t2).await { eprintln!("[gate] tickers seed: {err:#}"); } }));
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    tasks.push(tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &table, &conn_tx) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    }));
    Handle { add, remove: None, tasks }
}

/// New instruments: appended to the last socket with room, else a new one; its order_book messages plus one message per
/// list channel, then Up again with its whole list so coverage includes them
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, table: &Table, conn_tx: &ConnTx) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    for i in new {
        if table.write().unwrap().insert(i.symbol.clone(), (i.ct_val, i.funding_hours.map(f64::from))).is_some() { continue }
        match conns.last().filter(|c| c.list.lock().unwrap().len() < PER_CONN) {
            Some(c) => {
                c.list.lock().unwrap().push(i.symbol.clone());
                // a socket opened in this batch reads its list at connect time: nothing to send
                if conns.len() <= n0 { fresh.entry(conns.len() - 1).or_default().push(i.symbol) }
            }
            None => { let n = conns.len(); conns.push(conn(e, n, vec![i.symbol], table, conn_tx)) }
        }
    }
    let kinds = if e.market == Market::Perp { PERP_KINDS } else { SPOT_KINDS };
    for (c, syms) in fresh {
        let c = &conns[c];
        for m in sub_msgs(e.market, &syms) { let _ = c.dyn_tx.send(m); }
        // ponytail: a socket that is down re-announces everything on its own Up
        if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.list.lock().unwrap().clone().into(), kinds, recv: now_ms() }); }
    }
}

/// One tickers call at start: bbo (spot without sizes), mark, index, funding, OI for symbols too quiet to have pushed yet
/// ponytail: no per-symbol "already seen" check, a busy symbol's bbo may step back once (< 3 s old)
async fn seed(e: &Emit, table: &Table) -> anyhow::Result<()> {
    let url = if e.market == Market::Perp { "futures/usdt/tickers" } else { "spot/tickers" };
    let rows = ws::get_json_w(&format!("{REST}/{url}"), 1).await?;
    emit_seed(e, &table.read().unwrap(), &rows);
    Ok(())
}

fn emit_seed(e: &Emit, table: &HashMap<Arc<str>, (f64, Option<f64>)>, rows: &Value) {
    let perp = e.market == Market::Perp;
    for x in rows.as_array().into_iter().flatten() {
        let Some((s, &(m, h))) = table.get_key_value(x[if perp { "contract" } else { "currency_pair" }].as_str().unwrap_or("")) else { continue };
        let (bid, ask) = (num(&x["highest_bid"]), num(&x["lowest_ask"]));
        if bid > 0.0 && ask > 0.0 {
            let (bq, aq) = if perp { (num(&x["highest_size"]) * m, num(&x["lowest_size"]) * m) } else { (0.0, 0.0) };
            e.send_arc(s, 0, Event::Bbo { bid, bid_qty: bq, ask, ask_qty: aq });
        }
        if perp { emit_mark_oi(e, s, m, h, x); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type T = HashMap<Arc<str>, (f64, Option<f64>)>;
    fn collect(market: Market, f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Gate, market, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn table(items: &[(&str, f64, Option<f64>)]) -> T { items.iter().map(|(s, c, h)| (Arc::from(*s), (*c, *h))).collect() }
    fn frame(t: &T, e: &Emit, v: Value) { on_all(e, t, Frame::Text(&v.to_string())) }
    fn ev(ch: &str, result: Value) -> Value { json!({"channel": ch, "event": "update", "result": result}) }
    fn near(a: f64, b: f64) -> bool { (a - b).abs() < 1e-9 }

    #[test]
    fn instruments_keep_trading_contracts_and_tradable_pairs() {
        let d = json!([
            {"name": "BTC_USDT", "status": "trading", "in_delisting": false, "quanto_multiplier": "0.0001", "funding_interval": 28800, "launch_time": 1600000000, "create_time": 5},
            {"name": "ETH_USDT", "status": "trading", "quanto_multiplier": "0.01", "funding_interval": 14400, "create_time": 1500000000},
            {"name": "OLD_USDT", "status": "delisting", "in_delisting": true, "quanto_multiplier": "1", "funding_interval": 28800},
            {"name": "GONE_USDT", "status": "trading", "in_delisting": true, "quanto_multiplier": "1", "funding_interval": 28800}]);
        let v = parse_instruments(Market::Perp, &d);
        assert_eq!(v.len(), 2);
        assert_eq!((&*v[0].symbol, v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val, v[0].funding_hours, v[0].listed_ms), ("BTC_USDT", "BTC", "USDT", 1e-4, Some(8), Some(1600000000000)));
        assert_eq!((v[1].funding_hours, v[1].listed_ms), (Some(4), Some(1500000000000)));
        let s = json!([{"id": "BTC_USDT", "base": "BTC", "quote": "USDT", "trade_status": "tradable", "buy_start": 7},
            {"id": "ETH_BTC", "base": "ETH", "quote": "BTC", "trade_status": "tradable", "buy_start": 0},
            {"id": "X_USDT", "base": "X", "quote": "USDT", "trade_status": "untradable"}]);
        let v = parse_instruments(Market::Spot, &s);
        assert_eq!((v.len(), v[0].ct_val, v[0].listed_ms, v[1].quote.as_str(), v[1].listed_ms), (2, 1.0, Some(7000), "BTC", None));
        assert!(parse_instruments(Market::Option, &d).is_empty());
    }

    #[test]
    fn subscribe_order_book_per_symbol_then_lists_last() {
        let list: Vec<Arc<str>> = ["A_USDT", "B_USDT", "C_USDT"].iter().map(|s| Arc::from(*s)).collect();
        let m: Vec<Value> = sub_msgs(Market::Perp, &list).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        assert_eq!(m.len(), 6);
        assert!(m.iter().all(|x| x["time"].as_i64().unwrap() > 0 && x["event"] == "subscribe"));
        assert!(m[..3].iter().zip(&list).all(|(x, s)| x["channel"] == "futures.order_book" && x["payload"] == json!([&**s, "20", "0"])));
        let chans: Vec<_> = m[3..].iter().map(|x| x["channel"].as_str().unwrap()).collect();
        assert_eq!(chans, ["futures.trades", "futures.book_ticker", "futures.tickers"]);
        assert!(m[3..].iter().all(|x| x["payload"] == json!(["A_USDT", "B_USDT", "C_USDT"])));
        let m: Vec<Value> = sub_msgs(Market::Spot, &list).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        assert_eq!(m.len(), 5);
        assert_eq!((m[0]["channel"].as_str(), &m[0]["payload"]), (Some("spot.order_book"), &json!(["A_USDT", "20", "100ms"])));
        assert_eq!(m[4]["channel"], "spot.book_ticker");
        assert_eq!((1061usize.div_ceil(PER_CONN), 2181usize.div_ceil(PER_CONN)), (4, 9));
    }

    #[test]
    fn frames_scale_contracts_and_drop_unknown() {
        let t = table(&[("BTC_USDT", 1e-4, Some(4.0))]);
        let m = collect(Market::Perp, |e| {
            frame(&t, e, ev("futures.trades", json!([{"contract": "BTC_USDT", "size": -5, "price": "100", "create_time_ms": 9}])));
            frame(&t, e, ev("futures.order_book", json!({"contract": "BTC_USDT", "t": 3, "bids": [{"p": "100", "s": 10}], "asks": [{"p": "101", "s": 20}]})));
            frame(&t, e, ev("futures.book_ticker", json!({"s": "BTC_USDT", "t": 4, "b": "100", "B": 10, "a": "101", "A": 20})));
            frame(&t, e, ev("futures.tickers", json!([{"contract": "BTC_USDT", "mark_price": "100", "index_price": "99", "funding_rate": "0.0004", "funding_next_apply": 60, "total_size": "1000000"},
                {"contract": "UNKNOWN_USDT", "mark_price": "1", "total_size": "1"}])));
            frame(&t, e, ev("futures.public_liquidates", json!([{"contract": "BTC_USDT", "size": 10, "price": "98", "time_ms": 11}])));
            frame(&t, e, json!({"channel": "futures.order_book", "event": "subscribe", "error": {"code": 2, "message": "bad"}}));
        });
        assert_eq!(m.len(), 6);
        assert!(matches!(m[0].ev, Event::Trade { qty, side: Side::Sell, .. } if near(qty, 5e-4)) && m[0].ts == 9);
        assert!(matches!(&m[1].ev, Event::Book { snapshot: true, bids, asks } if near(bids[0].1, 1e-3) && near(asks[0].1, 2e-3)));
        assert!(matches!(m[2].ev, Event::Bbo { bid_qty, ask_qty, .. } if near(bid_qty, 1e-3) && near(ask_qty, 2e-3)));
        assert!(matches!(m[3].ev, Event::Mark { mark, index: Some(99.0), funding: Some(f), next_funding_ms: Some(60000) } if mark == 100.0 && near(f, 1e-4)));
        assert!(matches!(m[4].ev, Event::OpenInterest { oi, oi_usd: Some(u) } if near(oi, 100.0) && near(u, 1e4)));
        assert!(matches!(m[5].ev, Event::Liquidation { side: Side::Buy, .. }) && m[5].ts == 11);
        let st = table(&[("BTC_USDT", 1.0, None)]);
        let m = collect(Market::Spot, |e| {
            frame(&st, e, ev("spot.trades", json!({"currency_pair": "BTC_USDT", "side": "buy", "price": "1", "amount": "2", "create_time_ms": "12345.6"})));
            frame(&st, e, ev("spot.order_book", json!({"s": "BTC_USDT", "t": 5, "bids": [["1", "2"]], "asks": [["2", "3"]]})));
            frame(&st, e, ev("spot.trades", json!({"currency_pair": "ETH_USDT", "price": "1", "amount": "2", "create_time_ms": "1"})));
        });
        assert_eq!(m.len(), 2);
        assert!(matches!(m[0].ev, Event::Trade { qty: 2.0, side: Side::Buy, .. }) && m[0].ts == 12345);
        assert!(matches!(&m[1].ev, Event::Book { asks, .. } if asks[0] == (2.0, 3.0)));
    }

    #[test]
    fn seed_emits_bbo_mark_oi() {
        let t = table(&[("BTC_USDT", 1e-4, Some(8.0))]);
        let rows = json!([{"contract": "BTC_USDT", "highest_bid": "100", "highest_size": 10, "lowest_ask": "101", "lowest_size": 20, "mark_price": "100.5", "index_price": "100", "funding_rate": "0.0008", "total_size": "1000"},
            {"contract": "UNKNOWN_USDT", "highest_bid": "1", "lowest_ask": "2"}]);
        let m = collect(Market::Perp, |e| emit_seed(e, &t, &rows));
        assert_eq!(m.len(), 3);
        assert!(matches!(m[0].ev, Event::Bbo { bid_qty, ask_qty, .. } if near(bid_qty, 1e-3) && near(ask_qty, 2e-3)));
        assert!(matches!(m[1].ev, Event::Mark { funding: Some(f), .. } if near(f, 1e-4)));
        assert!(matches!(m[2].ev, Event::OpenInterest { oi, .. } if near(oi, 0.1)));
        let st = table(&[("BTC_USDT", 1.0, None), ("ETH_USDT", 1.0, None)]);
        let rows = json!([{"currency_pair": "BTC_USDT", "highest_bid": "100", "lowest_ask": "101"}, {"currency_pair": "ETH_USDT", "highest_bid": "0", "lowest_ask": "5"}]);
        let m = collect(Market::Spot, |e| emit_seed(e, &st, &rows));
        assert_eq!(m.len(), 1);
        assert!(matches!(m[0].ev, Event::Bbo { bid: 100.0, bid_qty: 0.0, ask: 101.0, ask_qty: 0.0 }));
    }

    #[tokio::test]
    async fn add_appends_once_and_re_announces() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Gate, market: Market::Perp, tx };
        let table: Table = Default::default();
        let ab = || Abort(tokio::spawn(async {}));
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let mut conns = vec![Conn { name: "gate perp 0".into(), up: Arc::new(AtomicBool::new(true)), list: Arc::new(Mutex::new(vec!["A".into()])), dyn_tx, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USDT".into(), ct_val: 1.0, funding_hours: Some(8), listed_ms: Some(0) };
        table.write().unwrap().insert("A".into(), (1.0, Some(8.0)));
        add_symbols(&e, &mut conns, vec![ins("A"), ins("B"), ins("C"), ins("B")], &table, &ctx);
        assert_eq!(conns[0].list.lock().unwrap().len(), 3);
        let m: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|s| serde_json::from_str(&s).unwrap()).collect();
        assert_eq!(m.len(), 2 + 3);
        assert!(m[2..].iter().all(|x| x["payload"] == json!(["B", "C"])));
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 3);
        // a socket that is down sends but does not announce
        conns[0].up.store(false, Ordering::Relaxed);
        add_symbols(&e, &mut conns, vec![ins("D")], &table, &ctx);
        assert_eq!(std::iter::from_fn(|| drx.try_recv().ok()).count(), 4);
        assert!(crx.try_recv().is_err());
    }
}
