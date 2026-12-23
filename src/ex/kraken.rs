//! Kraken: spot/margin on WS v2 (wss://ws.kraken.com/v2), perps on Kraken Futures
//! (wss://futures.kraken.com/ws/v1, linear multi-collateral PF_<BASE>USD).
//!
//! Quote mapping: USDT/USDC requests go to `BASE/USD`, the venue's liquid book (BTC/USDT is listed
//! but often has no trades for minutes). Other quotes use `BASE/QUOTE` when listed, else `BASE/USD`.
//! WS v2 uses BTC; REST and futures use XBT. Perps are always USD-quoted.
//!
//! Perp funding: the ticker's `funding_rate` is an absolute USD amount per contract per hour;
//! we emit `relative_funding_rate_prediction` (the next hour's predicted relative rate; the settled
//! `relative_funding_rate` only if the prediction is missing).
//! OI is in contracts, and one PF contract is one unit of base.
//!
//! Options: Kraken has no public options market data.
use crate::ws::{self, Frame, Spec};
use crate::*;
use crate::ws::run_resync;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// spot book depth we subscribe to and keep; Kraken does not send deletes for levels pushed out
const DEPTH: usize = 100;

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Kraken, market: sub.market, tx };
    let (base, mut quote) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    if quote == "USDT" || quote == "USDC" { quote = "USD".into(); }
    let xbt = if base == "BTC" { "XBT".to_string() } else { base.clone() };
    match sub.market {
        // ponytail: margin borrow (rollover) fees are not in any public endpoint (AssetPairs has no
        // margin fee fields any more), and margin shares the spot book (Spot streams it), so Margin
        // opens nothing; needs private API to add BorrowRate
        Market::Margin => vec![],
        Market::Spot => vec![tokio::spawn(async move {
            // ponytail: a failed lookup (network) also falls back to USD
            let pair = |v: Value| v["result"].as_object().and_then(|r| r.values().next().cloned());
            let mut info = ws::get_json(&format!("https://api.kraken.com/0/public/AssetPairs?pair={xbt}{quote}")).await.ok().and_then(pair);
            let listed = info.is_some();
            if !listed { info = ws::get_json(&format!("https://api.kraken.com/0/public/AssetPairs?pair={xbt}USD")).await.ok().and_then(pair); }
            let sym = format!("{base}/{}", if listed { &quote } else { "USD" });
            // the checksum is written with the pair's price and lot decimals; without them it is not checked
            let prec = info.and_then(|p| Some((p["pair_decimals"].as_u64()? as usize, p["lot_decimals"].as_u64()? as usize)));
            let s = sym.clone();
            let spec = move || Spec::new("kraken spot", "wss://ws.kraken.com/v2")
                .sub(json!({"method": "subscribe", "params": {"channel": "trade", "symbol": [&s]}}).to_string())
                .sub(json!({"method": "subscribe", "params": {"channel": "book", "symbol": [&s], "depth": DEPTH}}).to_string())
                .sub(json!({"method": "subscribe", "params": {"channel": "ticker", "symbol": [&s], "event_trigger": "bbo"}}).to_string())
                .ping(Duration::from_secs(30), r#"{"method":"ping"}"#);
            run_resync(spec, move || {
                let (e, sym, mut book, mut prec) = (e.clone(), sym.clone(), Book::default(), prec);
                move |f| on_spot(&e, &sym, &mut book, &mut prec, f)
            }).await
        })],
        Market::Perp => {
            let sym: Arc<str> = format!("PF_{xbt}USD").into();
            let (sym2, sym) = (sym.clone(), sym);
            let spec = move || {
                // {"event":"ping"} is rejected; re-subscribing to heartbeat is the client keepalive (<60s)
                let hb = json!({"event": "subscribe", "feed": "heartbeat"}).to_string();
                ["trade", "book", "ticker"].iter().fold(Spec::new("kraken perp", "wss://futures.kraken.com/ws/v1").sub(hb.clone()), |s, feed| {
                    s.sub(json!({"event": "subscribe", "feed": feed, "product_ids": [&*sym2]}).to_string())
                }).ping(Duration::from_secs(30), hb)
            };
            vec![tokio::spawn(run_resync(spec, move || {
                let (e, mut seq) = (e.clone(), None);
                { let sym = sym.clone(); move |f| on_perp(&e, &sym, &mut seq, f) }
            }))]
        }
        Market::Option => vec![], // no public options market data
    }
}

fn obj_levels(v: &Value) -> Vec<(f64, f64)> {
    v.as_array().map(|a| a.iter().map(|l| (num(&l["price"]), num(&l["qty"]))).collect()).unwrap_or_default()
}

fn rfc_ms(v: &Value) -> i64 { v.as_str().map(iso_ms).unwrap_or(0) }

/// Applies one v2 book row to `book`, drops levels Kraken pushed beyond `depth` (it sends no delete for them), returns
/// the levels to emit: the kept book on a snapshot, else the row's levels plus the pushed-out deletes.
fn spot_book(book: &mut Book, snapshot: bool, mut bids: Vec<(f64, f64)>, mut asks: Vec<(f64, f64)>, depth: usize) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
    book.apply(snapshot, &bids, &asks);
    let out_b: Vec<_> = book.bids().skip(depth).map(|(p, _)| (p, 0.0)).collect();
    let out_a: Vec<_> = book.asks().skip(depth).map(|(p, _)| (p, 0.0)).collect();
    book.apply(false, &out_b, &out_a);
    if snapshot { bids = book.bids().collect(); asks = book.asks().collect(); } else { bids.extend(out_b); asks.extend(out_a); }
    (bids, asks)
}

/// Kraken's v2 book checksum: CRC32 of the top 10 asks (low to high) then the top 10 bids (high to low),
/// each price then qty written with the pair's decimals, the point and leading zeros removed.
// ponytail: f64 formatting is exact up to ~15 significant digits; a pair past that fails on the snapshot,
// which turns the check off for the session (see on_spot)
fn checksum(book: &Book, (pd, qd): (usize, usize)) -> u32 {
    let mut crc = flate2::Crc::new();
    for (p, q) in book.asks().take(10).chain(book.bids().take(10)) {
        for (v, dp) in [(p, pd), (q, qd)] {
            let s = format!("{v:.dp$}").replace('.', "");
            crc.update(s.trim_start_matches('0').as_bytes());
        }
    }
    crc.sum()
}

/// returns false when the book no longer matches Kraken's checksum, so the session restarts with a fresh
/// snapshot instead of drawing a drifted book. A snapshot that fails means our digits are wrong, not the
/// book: the check is turned off for this session rather than reconnecting in a loop.
fn on_spot(e: &Emit, sym: &str, book: &mut Book, prec: &mut Option<(usize, usize)>, f: Frame) -> bool {
    let Frame::Text(t) = f else { return true };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return true };
    for d in v["data"].as_array().into_iter().flatten() {
        match v["channel"].as_str().unwrap_or("") {
            "trade" => {
                let side = if d["side"] == "sell" { Side::Sell } else { Side::Buy };
                e.send(sym, rfc_ms(&d["timestamp"]), Event::Trade { px: num(&d["price"]), qty: num(&d["qty"]), side });
            }
            "book" => {
                let snapshot = v["type"] == "snapshot";
                let (bids, asks) = spot_book(book, snapshot, obj_levels(&d["bids"]), obj_levels(&d["asks"]), DEPTH);
                if let (Some(pr), Some(want)) = (*prec, d["checksum"].as_u64()) && checksum(book, pr) as u64 != want {
                    if !snapshot { return false }
                    eprintln!("[kraken spot] {sym} snapshot checksum mismatch, not checking this session");
                    *prec = None;
                }
                e.send(sym, rfc_ms(&d["timestamp"]), Event::Book { snapshot, bids, asks });
            }
            "ticker" => e.send(sym, rfc_ms(&d["timestamp"]), Event::Bbo {
                bid: num(&d["bid"]), bid_qty: num(&d["bid_qty"]), ask: num(&d["ask"]), ask_qty: num(&d["ask_qty"]) }),
            _ => {}
        }
    }
    true
}

/// returns false on a book sequence gap so the session restarts with a fresh snapshot
fn on_perp(e: &Emit, sym: &Arc<str>, seq: &mut Option<i64>, f: Frame) -> bool {
    let Frame::Text(t) = f else { return true };
    let Ok(d) = serde_json::from_str::<Value>(t) else { return true };
    // subscription acks carry "event" plus the feed name
    if d.get("event").is_some() { return true; }
    perp_row(e, sym, seq, &d)
}

/// One Futures frame of `sym` -> events; false = book seq gap on `sym` (the caller drops the session or resubscribes it)
fn perp_row(e: &Emit, sym: &Arc<str>, seq: &mut Option<i64>, d: &Value) -> bool {
    match d["feed"].as_str().unwrap_or("") {
        // trade_snapshot replays old trades; skipped so reconnects do not double count
        "trade" => {
            // side = taker side; for liquidations the taker is the liquidation order
            let side = if d["side"] == "sell" { Side::Sell } else { Side::Buy };
            let (px, qty, ts) = (num(&d["price"]), num(&d["qty"]), d["time"].as_i64().unwrap_or(0));
            e.send_arc(sym, ts, Event::Trade { px, qty, side });
            if d["type"] == "liquidation" { e.send_arc(sym, ts, Event::Liquidation { px, qty, side }); }
        }
        "book_snapshot" => {
            *seq = d["seq"].as_i64();
            e.send_arc(sym, d["timestamp"].as_i64().unwrap_or(0), Event::Book { snapshot: true, bids: obj_levels(&d["bids"]), asks: obj_levels(&d["asks"]) });
        }
        "book" => {
            let n = d["seq"].as_i64();
            if seq.is_some_and(|p| n != Some(p + 1)) { return false; }
            *seq = n;
            let l = vec![(num(&d["price"]), num(&d["qty"]))];
            let (bids, asks) = if d["side"] == "buy" { (l, vec![]) } else { (vec![], l) };
            e.send_arc(sym, d["timestamp"].as_i64().unwrap_or(0), Event::Book { snapshot: false, bids, asks });
        }
        "ticker" => {
            let ts = d["time"].as_i64().unwrap_or(0);
            e.send_arc(sym, ts, Event::Bbo { bid: num(&d["bid"]), bid_qty: num(&d["bid_size"]), ask: num(&d["ask"]), ask_qty: num(&d["ask_size"]) });
            e.send_arc(sym, ts, Event::Mark { mark: num(&d["markPrice"]), index: opt_num(&d["index"]),
                funding: opt_num(&d["relative_funding_rate_prediction"]).or_else(|| opt_num(&d["relative_funding_rate"])), next_funding_ms: d["next_funding_rate_time"].as_i64() });
            e.send_arc(sym, ts, Event::OpenInterest { oi: num(&d["openInterest"]), oi_usd: None });
        }
        _ => {}
    }
    true
}

const CHARTS: &str = "https://futures.kraken.com/api/charts/v1";

/// Recent REST history for the chart (one-minute candles); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `bars` candles of `tf` minutes; see `ex::history_until`.
/// Spot: OHLC (interval = tf) keeps only the last 720 candles of each interval; for 1m older minutes
/// are rebuilt from public Trades, larger periods return at most 720 candles.
/// Perp: charts API (2000 points per request, resolution 1m..4h) for candles, and analytics
/// (interval = tf in seconds) for OI, long/short accounts and the taker split
/// (trade-volume +- aggressor-differential); funding from historicalfundingrates.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let res = match tf { 1 => "1m", 5 => "5m", 15 => "15m", 60 => "1h", 240 => "4h", _ => anyhow::bail!("kraken has no {tf}m candles") };
    let (base, mut quote) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    if quote == "USDT" || quote == "USDC" { quote = "USD".into(); }
    let xbt = if base == "BTC" { "XBT".to_string() } else { base.clone() };
    let (start, end) = window_tf_until(tf, bars, until);
    match sub.market {
        Market::Spot | Market::Margin => {
            let listed = ws::get_json(&format!("https://api.kraken.com/0/public/AssetPairs?pair={xbt}{quote}")).await
                .is_ok_and(|v| v["result"].as_object().is_some_and(|r| !r.is_empty()));
            let pair = format!("{xbt}{}", if listed { &quote } else { "USD" });
            spot_history(&pair, tf, start, end, bars, until.is_some()).await
        }
        Market::Perp => perp_history(&format!("PF_{xbt}USD"), tf, res, start, end, bars).await,
        Market::Option => Ok(History::default()),
    }
}

/// first entry of a Kraken spot `result` object that is not "last"
fn spot_rows(v: &Value) -> Vec<Value> {
    v["result"].as_object().into_iter().flatten().find(|(k, _)| *k != "last")
        .and_then(|(_, a)| a.as_array().cloned()).unwrap_or_default()
}

async fn spot_history(pair: &str, tf: u32, start: i64, end: i64, bars: usize, older: bool) -> anyhow::Result<History> {
    use futures_util::{StreamExt, TryStreamExt};
    let v = ws::get_json(&format!("https://api.kraken.com/0/public/OHLC?pair={pair}&interval={tf}&since={}", start / 1000 - tf as i64 * 60)).await?;
    // [time, open, high, low, close, vwap, volume, count]
    let mut k: Vec<Kline> = spot_rows(&v).iter().map(|r| Kline { t: r[0].as_i64().unwrap_or(0) * 1000,
        o: num(&r[1]), h: num(&r[2]), l: num(&r[3]), c: num(&r[4]), vol: num(&r[6]), buy: None }).collect();
    // ponytail: above 1m the 720-candle OHLC cap is the limit (15m ~7.5 days, 4h ~120 days); a
    // trades backfill would cost thousands of requests there
    // an older page is what the OHLC cap still holds: no Trades rebuild for scroll-back
    if tf != 1 || older { return Ok(History { klines: continuous_tf(k, end, bars, tf), ..Default::default() }) }
    let first = k.iter().map(|x| x.t).min().unwrap_or(end + 60_000);
    // ponytail: ~1 Trades request per 10-20 min of BTC/USD history, 4 in flight; a busy market or a
    // long window costs many requests (Kraken public limit ~1/s sustained). Drop if startup gets slow.
    const CHUNK: i64 = 15 * 60_000;
    // at most 1000 minutes before the OHLC part: a longer downtime leaves a hole that `History::merge` treats as a stale cache
    let chunks: Vec<i64> = (start.max(first - 1000 * 60_000)..first).step_by(CHUNK as usize).collect();
    // best effort: on a rate limit keep the OHLC part rather than failing the whole history
    match futures_util::stream::iter(chunks).map(|s| trade_bars(pair, s, (s + CHUNK).min(first)))
        .buffered(4).try_collect::<Vec<Vec<Kline>>>().await {
        Ok(rebuilt) => k.extend(rebuilt.into_iter().flatten()),
        Err(e) => eprintln!("[kraken spot history] trades backfill: {e:#}"),
    }
    Ok(History { klines: continuous(k, end, bars), ..Default::default() })
}

/// one-minute bars for [from, to) built from public trades, paging with `last` until `to` is reached
async fn trade_bars(pair: &str, from: i64, to: i64) -> anyhow::Result<Vec<Kline>> {
    let mut bars: std::collections::BTreeMap<i64, Kline> = Default::default();
    let mut since = format!("{}", from as i128 * 1_000_000);
    let mut retries = 0;
    loop {
        let v = ws::get_json(&format!("https://api.kraken.com/0/public/Trades?pair={pair}&count=1000&since={since}")).await?;
        if let Some(e) = v["error"].as_array().filter(|e| !e.is_empty()) {
            // the public counter refills at ~1 call/s; wait it out a few times before giving up
            if retries < 5 && format!("{e:?}").contains("Too many requests") {
                retries += 1;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            anyhow::bail!("kraken Trades: {e:?}")
        }
        let rows = spot_rows(&v);
        // [price, volume, time (s, fractional), side, type, misc, id]
        let mut reached = rows.is_empty();
        for r in &rows {
            let t = (num(&r[2]) * 1000.0) as i64;
            if t >= to { reached = true; break }
            let (px, q, m) = (num(&r[0]), num(&r[1]), t / 60_000 * 60_000);
            let b = bars.entry(m).or_insert(Kline { t: m, o: px, h: px, l: px, c: px, vol: 0.0, buy: None });
            (b.h, b.l, b.c, b.vol) = (b.h.max(px), b.l.min(px), px, b.vol + q);
        }
        match v["result"]["last"].as_str() { Some(l) if !reached && rows.len() >= 1000 => since = l.to_string(), _ => break }
    }
    Ok(bars.into_values().collect())
}

/// charts API series over [start, end] in pages of 2000 `tf`-minute points; `path` is e.g. "trade/PF_XBTUSD/1m"
async fn charts(path: String, tf: u32, start: i64, end: i64, key: &str) -> anyhow::Result<Vec<Value>> {
    let step = tf as i64 * 60_000;
    let pages = (start..=end).step_by((2000 * step) as usize).map(|s| {
        let to = (s + 1999 * step).min(end);
        let (from, to) = (s / 1000, to / 1000);
        let url = if key == "candles" { format!("{CHARTS}/{path}?from={from}&to={to}") }
            else { format!("{CHARTS}/analytics/{path}?since={from}&to={to}&interval={}", tf * 60) };
        async move { ws::get_json(&url).await }
    });
    let res = futures_util::future::try_join_all(pages).await?;
    Ok(res.into_iter().map(|mut v| if key == "candles" { v["candles"].take() } else { v["result"].take() }).collect())
}

/// analytics `result` -> (ms, value) pairs; `f` picks the value from `data` at index i
fn series(pages: &[Value], f: impl Fn(&Value, usize) -> f64) -> Vec<(i64, f64)> {
    pages.iter().flat_map(|r| r["timestamp"].as_array().into_iter().flatten().enumerate()
        .map(|(i, t)| (t.as_i64().unwrap_or(0) * 1000, f(&r["data"], i))).collect::<Vec<_>>())
        .filter(|(_, x)| x.is_finite()).collect()
}

async fn perp_history(sym: &str, tf: u32, res: &str, start: i64, end: i64, bars: usize) -> anyhow::Result<History> {
    let fund_url = format!("https://futures.kraken.com/derivatives/api/v4/historicalfundingrates?symbol={sym}");
    let (candles, oi, ls, diff, vol, fund) = tokio::join!(
        charts(format!("trade/{sym}/{res}"), tf, start, end, "candles"),
        charts(format!("{sym}/open-interest"), tf, start, end, "result"),
        charts(format!("{sym}/long-short-info"), tf, start, end, "result"),
        charts(format!("{sym}/aggressor-differential"), tf, start, end, "result"),
        charts(format!("{sym}/trade-volume"), tf, start, end, "result"),
        // ponytail: returns the whole year (~9k rows, one request); no server-side time filter
        ws::get_json(&fund_url),
    );
    // candle volume and every analytics size are in contracts; one PF contract is one unit of base
    let klines = candles?.iter().flat_map(|c| c.as_array().cloned().unwrap_or_default()).map(|c| Kline {
        t: c["time"].as_i64().unwrap_or(0), o: num(&c["open"]), h: num(&c["high"]), l: num(&c["low"]), c: num(&c["close"]), vol: num(&c["volume"]), buy: None,
    }).collect();
    // OI data rows are [open, high, low, close]; take the close
    let oi = series(&oi?, |d, i| num(&d[i][3]));
    let ls = series(&ls?, |d, i| num(&d["longCount"][i]) / num(&d["shortCount"][i]));
    let diff: std::collections::HashMap<i64, f64> = series(&diff?, |d, i| num(&d[i])).into_iter().collect();
    // aggressor-differential = buy - sell, trade-volume = buy + sell
    let taker = series(&vol?, |d, i| num(&d[i])).into_iter()
        .filter_map(|(t, v)| diff.get(&t).map(|d| (t, ((v + d) / 2.0).max(0.0), ((v - d) / 2.0).max(0.0)))).collect();
    // relativeFundingRate is already the hourly relative rate, stamped at settlement
    let funding = fund?["rates"].as_array().into_iter().flatten()
        .map(|r| (rfc_ms(&r["timestamp"]), num(&r["relativeFundingRate"])))
        .filter(|(t, r)| *t >= start - 3_600_000 && *t < end + tf as i64 * 60_000 && r.is_finite()).collect();
    Ok(History { klines: continuous_tf(klines, end, bars, tf), oi, funding, long_short: ls, taker, ..Default::default() })
}


// ---- full market (design phase 3c): `instruments` + `spawn_all` ----

/// one connection's symbols: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
const SPOT_PER_CONN: usize = 230; // 1344 online pairs / 6 sockets (design 3.1)
const PERP_PER_CONN: usize = 110; // 209 PF_ products / 2 sockets
const SPOT_DEPTH: usize = 25; // design 3: "book 25 list"
const SPOT_KINDS: &[&str] = &["trade", "bbo", "book"];
const PERP_KINDS: &[&str] = &["trade", "liq", "book", "bbo", "mark", "oi"];
const FUT_API: &str = "https://futures.kraken.com/derivatives/api/v3";

/// AssetPairs wsname (v1: XBT, XDG) -> WS v2 symbol (BTC, DOGE), either side of the slash
fn v2_symbol(wsname: &str) -> String {
    wsname.split('/').map(|c| match c { "XBT" => "BTC", "XDG" => "DOGE", c => c }).collect::<Vec<_>>().join("/")
}

/// Online spot pairs (all quotes) / tradeable `PF_` flexible futures. Margin and Option have no full-market path.
/// ponytail: inverse `PI_` and dated `FF_` / `FI_` futures are left out (different margining / contract math).
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    match market {
        Market::Spot => {
            let v = ws::get_json_w("https://api.kraken.com/0/public/AssetPairs", 1).await?;
            if let Some(e) = v["error"].as_array().filter(|e| !e.is_empty()) { anyhow::bail!("kraken AssetPairs: {e:?}") }
            Ok(parse_spot_instruments(&v))
        }
        Market::Perp => {
            let v = ws::get_json_w(&format!("{FUT_API}/instruments"), 1).await?;
            if v["result"] != "success" { anyhow::bail!("kraken instruments: {}", v["error"]) }
            Ok(parse_perp_instruments(&v))
        }
        _ => Ok(vec![]),
    }
}

fn parse_spot_instruments(v: &Value) -> Vec<Instrument> {
    v["result"].as_object().into_iter().flatten().filter(|(_, p)| p["status"] == "online").filter_map(|(_, p)| {
        let symbol = v2_symbol(p["wsname"].as_str()?);
        let (base, quote) = symbol.split_once('/')?;
        Some(Instrument { base: base.into(), quote: quote.into(), symbol: Arc::from(symbol.as_str()), ct_val: 1.0, funding_hours: None, listed_ms: None })
    }).collect()
}

fn parse_perp_instruments(v: &Value) -> Vec<Instrument> {
    v["instruments"].as_array().into_iter().flatten().filter(|p| p["tradeable"] == true && p["suspended"] != true).filter_map(|p| {
        let id = p["symbol"].as_str().filter(|s| s.starts_with("PF_"))?;
        let (base, quote) = p["pair"].as_str()?.split_once(':')?;
        let ct_val = opt_num(&p["contractSize"]).filter(|c| *c > 0.0)?;
        Some(Instrument { symbol: Arc::from(id), base: alias::unified_base(Exchange::Kraken, base), quote: quote.into(), ct_val,
            // the ticker's relative funding rate is hourly
            funding_hours: Some(1), listed_ms: p["openingDate"].as_str().map(iso_ms).filter(|t| *t > 0) })
    }).collect()
}

fn names(list: &[Arc<str>]) -> Vec<&str> { list.iter().map(|s| &**s).collect() }

/// the three subscribe messages of one socket's symbol list (spot: trade / bbo ticker / book; futures: trade / book / ticker)
fn sub_msgs(market: Market, list: &[Arc<str>]) -> Vec<String> {
    if market == Market::Perp {
        return ["trade", "book", "ticker"].iter().map(|f| json!({"event": "subscribe", "feed": f, "product_ids": names(list)}).to_string()).collect();
    }
    vec![
        json!({"method": "subscribe", "params": {"channel": "trade", "symbol": names(list)}}).to_string(),
        json!({"method": "subscribe", "params": {"channel": "ticker", "symbol": names(list), "event_trigger": "bbo"}}).to_string(),
        json!({"method": "subscribe", "params": {"channel": "book", "symbol": names(list), "depth": SPOT_DEPTH}}).to_string(),
    ]
}

/// aborts the task when dropped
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

fn conn(e: &Emit, i: usize, symbols: Vec<Arc<str>>, conn_tx: &ConnTx) -> Conn {
    let market = e.market;
    let name: Arc<str> = format!("kraken {} {i}", if market == Market::Perp { "perp" } else { "spot" }).into();
    let list: List = Arc::new(Mutex::new(symbols));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let kinds = if market == Market::Perp { PERP_KINDS } else { SPOT_KINDS };
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, kinds, conn_tx.clone());
    let l = list.clone();
    let dynamic = move || sub_msgs(market, &l.lock().unwrap());
    let (e, dtx, l) = (e.clone(), dyn_tx.clone(), list.clone());
    let run = if market == Market::Perp {
        // re-subscribing to heartbeat is the keepalive (see `spawn`)
        let hb = json!({"event": "subscribe", "feed": "heartbeat"}).to_string();
        let sp = Spec::new(name.to_string(), "wss://futures.kraken.com/ws/v1").paced().send_gap(Duration::from_millis(250))
            .sub(hb.clone()).ping(Duration::from_secs(30), hb).state(st_tx).dynamic(dynamic, dyn_rx);
        let mut seqs = HashMap::new();
        tokio::spawn(ws::run(sp, move |f| on_perp_all(&e, &l, &mut seqs, &dtx, f)))
    } else {
        let sp = Spec::new(name.to_string(), "wss://ws.kraken.com/v2").paced().send_gap(Duration::from_millis(250))
            .ping(Duration::from_secs(30), r#"{"method":"ping"}"#).state(st_tx).dynamic(dynamic, dyn_rx);
        let mut books = HashMap::new();
        tokio::spawn(ws::run(sp, move |f| on_spot_all(&e, &l, &mut books, f)))
    };
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// the socket's own Arc of `s` (the one `send_arc` takes), None for a symbol that is not on its list
fn known(list: &List, s: &str) -> Option<Arc<str>> { list.lock().unwrap().iter().find(|x| &***x == s).cloned() }

/// Frames of a full-market spot socket; `books` fills lazily from `list` (so additions work), unknown symbols are
/// dropped. A refused subscribe (a wrong v2 name) is logged.
fn on_spot_all(e: &Emit, list: &List, books: &mut HashMap<Arc<str>, Book>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    if v["method"] == "subscribe" && v["success"] == false { eprintln!("[kraken spot] subscribe {}: {}", v["result"]["symbol"], v["error"]); }
    for d in v["data"].as_array().into_iter().flatten() {
        let Some(s) = d["symbol"].as_str() else { continue };
        let Some(sym) = books.get_key_value(s).map(|(k, _)| k.clone()).or_else(|| known(list, s)) else { continue };
        let ts = rfc_ms(&d["timestamp"]);
        match v["channel"].as_str().unwrap_or("") {
            "trade" => {
                let side = if d["side"] == "sell" { Side::Sell } else { Side::Buy };
                e.send_arc(&sym, ts, Event::Trade { px: num(&d["price"]), qty: num(&d["qty"]), side });
            }
            "book" => {
                let snapshot = v["type"] == "snapshot";
                let book = books.entry(sym.clone()).or_default();
                let (bids, asks) = spot_book(book, snapshot, obj_levels(&d["bids"]), obj_levels(&d["asks"]), SPOT_DEPTH);
                e.send_arc(&sym, ts, Event::Book { snapshot, bids, asks });
            }
            "ticker" => e.send_arc(&sym, ts, Event::Bbo { bid: num(&d["bid"]), bid_qty: num(&d["bid_qty"]), ask: num(&d["ask"]), ask_qty: num(&d["ask_qty"]) }),
            _ => {}
        }
    }
}

/// Frames of a full-market futures socket. `seqs`: last book seq per product, absent / None while waiting for a
/// snapshot; a gap resubscribes that product's book only (3.5), the socket stays up.
fn on_perp_all(e: &Emit, list: &List, seqs: &mut HashMap<Arc<str>, Option<i64>>, dyn_tx: &mpsc::UnboundedSender<String>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(d) = serde_json::from_str::<Value>(t) else { return };
    if d.get("event").is_some() { return }
    let Some(s) = d["product_id"].as_str() else { return };
    let Some(sym) = seqs.get_key_value(s).map(|(k, _)| k.clone()).or_else(|| known(list, s)) else { return };
    let seq = seqs.entry(sym.clone()).or_default();
    if d["feed"] == "book" && seq.is_none() { return }
    if !perp_row(e, &sym, seq, &d) && seq.take().is_some() {
        // ponytail: no cap on resubscribes; a venue that gaps constantly would hit its subscribe limits
        for ev in ["unsubscribe", "subscribe"] { let _ = dyn_tx.send(json!({"event": ev, "feed": "book", "product_ids": [&*sym]}).to_string()); }
    }
}

/// Whole market of one Kraken market: spot 230 pairs per socket, futures 110 products per socket. Margin and Option stay
/// on the per-base path. `tier_a` is unused: every spot book is depth 25, every futures book is the full seq-checked feed.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, _tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Perp | Market::Spot) { return Handle::empty() }
    let e = Emit { ex: Exchange::Kraken, market, tx };
    let cap = if market == Market::Perp { PERP_PER_CONN } else { SPOT_PER_CONN };
    let mut seen = HashSet::new();
    let symbols: Vec<Arc<str>> = universe.into_iter().filter(|i| seen.insert(i.symbol.clone())).map(|i| i.symbol).collect();
    let mut conns: Vec<Conn> = symbols.chunks(cap).enumerate().map(|(i, c)| conn(&e, i, c.to_vec(), &conn_tx)).collect();
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let task = tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &conn_tx, cap) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    });
    Handle { add, remove: None, tasks: vec![task] }
}

/// New instruments: appended to the last connection with room, else a new one; the subscribe messages go out for the
/// appended symbols, then Up again with the whole list so coverage includes them
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, conn_tx: &ConnTx, cap: usize) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    for i in new {
        if conns.iter().any(|c| c.list.lock().unwrap().contains(&i.symbol)) { continue }
        match conns.last().filter(|c| c.list.lock().unwrap().len() < cap) {
            Some(c) => {
                c.list.lock().unwrap().push(i.symbol.clone());
                // a connection opened in this batch reads its list at connect time: nothing to send
                if conns.len() <= n0 { fresh.entry(conns.len() - 1).or_default().push(i.symbol) }
            }
            None => { let n = conns.len(); conns.push(conn(e, n, vec![i.symbol], conn_tx)) }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(market: Market, f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Kraken, market, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn list(items: &[&str]) -> List { Arc::new(Mutex::new(items.iter().map(|s| Arc::from(*s)).collect())) }
    fn frame(f: &mut impl FnMut(Frame), v: Value) { f(Frame::Text(&v.to_string())) }

    #[test]
    fn spot_instruments_map_wsname_to_v2_and_keep_online_only() {
        let v = json!({"error": [], "result": {
            "XXBTZUSD": {"wsname": "XBT/USD", "status": "online"}, "ETHXBT": {"wsname": "ETH/XBT", "status": "online"},
            "XDGUSD": {"wsname": "XDG/USD", "status": "online"}, "AAAEUR": {"wsname": "AAA/EUR", "status": "cancel_only"},
            "BBBEUR": {"wsname": "BBB/EUR", "status": "post_only"}}});
        let r = parse_spot_instruments(&v);
        let got: Vec<_> = r.iter().map(|i| (&*i.symbol, i.base.as_str(), i.quote.as_str())).collect();
        assert_eq!(got, [("ETH/BTC", "ETH", "BTC"), ("DOGE/USD", "DOGE", "USD"), ("BTC/USD", "BTC", "USD")]);
        assert!(r.iter().all(|i| i.ct_val == 1.0 && i.funding_hours.is_none()));
    }

    #[test]
    fn perp_instruments_keep_tradeable_pf_only() {
        let p = |s: &str, t: bool, susp: bool| json!({"symbol": s, "pair": "BTC:USD", "tradeable": t, "suspended": susp, "contractSize": 1, "openingDate": "2022-03-22T13:15:36Z"});
        let v = json!({"result": "success", "instruments": [p("PF_XBTUSD", true, false), p("PI_XBTUSD", true, false), p("FF_XBTUSD_261225", true, false), p("PF_AAAUSD", false, false), p("PF_BBBUSD", true, true)]});
        let r = parse_perp_instruments(&v);
        assert_eq!(r.len(), 1);
        assert_eq!((&*r[0].symbol, r[0].base.as_str(), r[0].quote.as_str(), r[0].ct_val, r[0].funding_hours, r[0].listed_ms), ("PF_XBTUSD", "BTC", "USD", 1.0, Some(1), Some(1647954936000)));
    }

    #[test]
    fn sub_msgs_three_per_socket_and_the_budget_holds() {
        let l: Vec<Arc<str>> = (0..SPOT_PER_CONN).map(|i| Arc::from(format!("C{i}/USD").as_str())).collect();
        let m: Vec<Value> = sub_msgs(Market::Spot, &l).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        assert_eq!(m.len(), 3);
        assert_eq!(m.iter().map(|x| x["params"]["channel"].as_str().unwrap()).collect::<Vec<_>>(), ["trade", "ticker", "book"]);
        assert_eq!((&m[1]["params"]["event_trigger"], &m[2]["params"]["depth"]), (&json!("bbo"), &json!(SPOT_DEPTH)));
        assert!(m.iter().all(|x| x["params"]["symbol"] == json!(names(&l))));
        let m: Vec<Value> = sub_msgs(Market::Perp, &l).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        assert_eq!(m.iter().map(|x| x["feed"].as_str().unwrap()).collect::<Vec<_>>(), ["trade", "book", "ticker"]);
        assert!(m.iter().all(|x| x["event"] == "subscribe" && x["product_ids"] == json!(names(&l))));
        assert_eq!((1344usize.div_ceil(SPOT_PER_CONN), 209usize.div_ceil(PERP_PER_CONN)), (6, 2));
    }

    #[test]
    fn spot_frames_route_by_symbol_and_trim_beyond_depth() {
        let l = list(&["BTC/USD"]);
        let mut books = HashMap::new();
        let lv = |from: u32, n: u32| (from..from + n).map(|p| json!({"price": p as f64, "qty": 1.0})).collect::<Vec<_>>();
        let m = collect(Market::Spot, |e| {
            let mut f = |f: Frame| on_spot_all(e, &l, &mut books, f);
            frame(&mut f, json!({"channel": "trade", "type": "update", "data": [{"symbol": "BTC/USD", "side": "sell", "price": 5.0, "qty": 2.0, "timestamp": "2026-01-01T00:00:00Z"}]}));
            frame(&mut f, json!({"channel": "ticker", "type": "update", "data": [{"symbol": "BTC/USD", "bid": 1.0, "bid_qty": 2.0, "ask": 3.0, "ask_qty": 4.0}]}));
            frame(&mut f, json!({"channel": "book", "type": "snapshot", "data": [{"symbol": "BTC/USD", "bids": lv(100, 26), "asks": []}]}));
            frame(&mut f, json!({"channel": "book", "type": "update", "data": [{"symbol": "BTC/USD", "bids": lv(200, 1), "asks": []}]}));
            frame(&mut f, json!({"channel": "trade", "data": [{"symbol": "ETH/USD", "side": "buy", "price": 1.0, "qty": 1.0}]}));
            frame(&mut f, json!({"method": "subscribe", "success": false, "error": "Currency pair not supported", "result": {"symbol": "X/USD"}}));
        });
        assert_eq!(m.len(), 4);
        assert!(matches!(m[0].ev, Event::Trade { qty, side: Side::Sell, .. } if qty == 2.0));
        assert!(matches!(m[1].ev, Event::Bbo { ask_qty, .. } if ask_qty == 4.0));
        assert!(matches!(&m[2].ev, Event::Book { snapshot: true, bids, .. } if bids.len() == SPOT_DEPTH));
        // the new best bid pushes the lowest kept level (101, the snapshot's 100 was trimmed) out: a qty-0 delete follows it
        assert!(matches!(&m[3].ev, Event::Book { snapshot: false, bids, .. } if bids.len() == 2 && bids[0] == (200.0, 1.0) && bids[1].1 == 0.0));
        assert!(Arc::ptr_eq(&m[0].symbol, &l.lock().unwrap()[0]));
    }

    #[test]
    fn perp_gap_resubscribes_that_product_only() {
        let l = list(&["A", "B"]);
        let (dtx, mut drx) = mpsc::unbounded_channel();
        let book = |id: &str, feed: &str, seq: i64| json!({"feed": feed, "product_id": id, "seq": seq, "timestamp": 1, "side": "buy", "price": 1.0, "qty": 1.0, "bids": [], "asks": []});
        let m = collect(Market::Perp, |e| {
            let mut seqs = HashMap::new();
            let mut f = |f: Frame| on_perp_all(e, &l, &mut seqs, &dtx, f);
            frame(&mut f, book("A", "book_snapshot", 10));
            frame(&mut f, book("B", "book_snapshot", 20));
            frame(&mut f, book("A", "book", 12)); // gap: dropped, A resubscribed
            frame(&mut f, book("A", "book", 13)); // waiting for the snapshot: dropped, no second resubscribe
            frame(&mut f, book("B", "book", 21));
            frame(&mut f, book("A", "book_snapshot", 30));
            frame(&mut f, book("A", "book", 31));
            frame(&mut f, json!({"feed": "ticker", "product_id": "A", "time": 5, "bid": 1.0, "ask": 2.0, "bid_size": 1.0, "ask_size": 1.0, "markPrice": 1.5, "index": 1.4,
                "relative_funding_rate_prediction": 0.0001, "openInterest": 9.0}));
            frame(&mut f, json!({"feed": "trade", "product_id": "B", "type": "liquidation", "side": "sell", "price": 1.0, "qty": 1.0, "time": 6}));
            frame(&mut f, json!({"feed": "trade_snapshot", "product_id": "B", "trades": []}));
            frame(&mut f, json!({"event": "subscribed", "feed": "book", "product_ids": ["A"]}));
            frame(&mut f, json!({"feed": "heartbeat", "time": 1}));
            frame(&mut f, book("C", "book_snapshot", 1)); // not on the list
        });
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, std::mem::discriminant(&m.ev) == std::mem::discriminant(&Event::Book { snapshot: true, bids: vec![], asks: vec![] }))).collect();
        assert_eq!(got[..5], [("A", true), ("B", true), ("B", true), ("A", true), ("A", true)]);
        assert!(matches!(m[5].ev, Event::Bbo { .. }) && matches!(m[6].ev, Event::Mark { funding: Some(f), .. } if f == 0.0001) && matches!(m[7].ev, Event::OpenInterest { .. }));
        assert!(matches!(m[8].ev, Event::Trade { .. }) && matches!(m[9].ev, Event::Liquidation { .. }) && m.len() == 10);
        let sent: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|s| serde_json::from_str(&s).unwrap()).collect();
        assert_eq!(sent.len(), 2);
        assert_eq!((sent[0]["event"].as_str(), sent[1]["event"].as_str()), (Some("unsubscribe"), Some("subscribe")));
        assert!(sent.iter().all(|s| s["feed"] == "book" && s["product_ids"] == json!(["A"])));
    }

    #[tokio::test]
    async fn add_appends_once_and_re_announces() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Kraken, market: Market::Spot, tx };
        let ab = || Abort(tokio::spawn(async {}));
        let mut conns = vec![Conn { name: "kraken spot 0".into(), up: Arc::new(AtomicBool::new(true)), list: list(&["A/USD"]), dyn_tx, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USD".into(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        add_symbols(&e, &mut conns, vec![ins("A/USD"), ins("B/USD"), ins("C/USD"), ins("B/USD")], &ctx, 230);
        // A is already known and the second B is a duplicate: only B and C are appended
        assert_eq!(conns[0].list.lock().unwrap().len(), 3);
        for _ in 0..3 { let m: Value = serde_json::from_str(&drx.try_recv().unwrap()).unwrap(); assert_eq!(m["params"]["symbol"], json!(["B/USD", "C/USD"])); }
        assert!(drx.try_recv().is_err(), "three subscribe messages per connection");
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 3);
        conns[0].up.store(false, Ordering::Relaxed);
        add_symbols(&e, &mut conns, vec![ins("D/USD")], &ctx, 230);
        assert!(crx.try_recv().is_err());
    }

    /// BTC/USD frames recorded from ws.kraken.com/v2 at depth 10 (price 1, lot 8 decimals)
    const SNAP: &str = r#"{"channel":"book","type":"snapshot","data":[{"symbol":"BTC/USD","bids":[{"price":64259.9,"qty":0.45647182},{"price":64259.8,"qty":0.16056880},{"price":64259.7,"qty":0.88401733},{"price":64259.6,"qty":1.40135277},{"price":64259.0,"qty":0.00006120},{"price":64258.7,"qty":0.01405414},{"price":64258.4,"qty":0.38905381},{"price":64257.1,"qty":0.38906167},{"price":64255.3,"qty":0.11613834},{"price":64255.2,"qty":0.50448797}],"asks":[{"price":64260.0,"qty":0.45775163},{"price":64261.1,"qty":0.00030000},{"price":64262.1,"qty":0.00006120},{"price":64262.8,"qty":0.00013000},{"price":64265.3,"qty":0.00006120},{"price":64267.5,"qty":0.23339958},{"price":64270.0,"qty":0.00549027},{"price":64270.1,"qty":0.38898364},{"price":64271.1,"qty":0.00040000},{"price":64272.4,"qty":0.03111755}],"checksum":3545495236,"timestamp":"2026-11-15T06:13:48.184329Z"}]}"#;
    const UPD: &str = r#"{"channel":"book","type":"update","data":[{"symbol":"BTC/USD","bids":[{"price":64259.9,"qty":0.45763895}],"asks":[],"checksum":3229962208,"timestamp":"2026-11-15T06:13:48.399101Z"}]}"#;

    /// what on_spot returns per frame, and how many books it sent
    fn feed(frames: &[&str], prec: (usize, usize)) -> (Vec<bool>, usize) {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        let e = Emit { ex: Exchange::Kraken, market: Market::Spot, tx };
        let (mut book, mut prec) = (Book::default(), Some(prec));
        let ok = frames.iter().map(|t| on_spot(&e, "BTC/USD", &mut book, &mut prec, Frame::Text(t))).collect();
        (ok, std::iter::from_fn(|| rx.try_recv().ok()).filter(|m| matches!(m.ev, Event::Book { .. })).count())
    }

    #[test]
    fn checksum_passes_live_frames_and_drops_a_drifted_book() {
        assert_eq!(feed(&[SNAP, UPD], (1, 8)), (vec![true, true], 2));
        // one satoshi off at the top bid: restart before that book is sent
        let drifted = UPD.replace("0.45763895", "0.45763894");
        assert_eq!(feed(&[SNAP, &drifted], (1, 8)), (vec![true, false], 1));
        // wrong decimals fail on the snapshot: the check is dropped instead of reconnecting forever
        assert_eq!(feed(&[SNAP, &drifted], (2, 8)), (vec![true, true], 2));
    }
}
