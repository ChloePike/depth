//! MEXC: spot v3 WS (protobuf frames) and contract WS (JSON) for USDT perps; `spawn_all` streams the whole market.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Mexc, market: sub.market, tx };
    let (b, q) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    match sub.market {
        // ponytail: MEXC publishes no public margin borrow rates and margin shares the spot book (Spot streams it), so Margin opens nothing
        Market::Margin => vec![],
        Market::Spot => {
            let sym = format!("{b}{q}");
            let params = [format!("spot@public.aggre.deals.v3.api.pb@100ms@{sym}"),
                          format!("spot@public.aggre.bookTicker.v3.api.pb@100ms@{sym}")];
            let spec = Spec::new("mexc Spot", "wss://wbs-api.mexc.com/ws")
                .sub(json!({"method": "SUBSCRIPTION", "params": params}).to_string())
                .ping(Duration::from_secs(20), r#"{"method":"PING"}"#);
            let (e1, sym1, sym) = (e.clone(), sym.clone(), Arc::<str>::from(sym));
            vec![tokio::spawn(ws::run(spec, move |f| if let Frame::Binary(b) = f { on_spot(&e, &sym, &pb(b)) })), tokio::spawn(spot_depth(e1, sym1))]
        }
        // ponytail: no public liquidation or long/short feeds on MEXC contract API
        Market::Perp => vec![tokio::spawn(perp(e, format!("{b}_{q}")))],
        Market::Option => vec![], // MEXC lists no options
    }
}

// ---- perp (contract WS, JSON) ----

async fn perp(e: Emit, sym: String) {
    // contract size converts contracts to base units; funding_rate seeds the next settle time and the interval
    // ponytail: collectCycle read once at start; reconnects keep it, restart the task if MEXC changes it
    let (cs, mut next, hours) = loop {
        match perp_init(&sym).await {
            Ok(x) => break x,
            Err(err) => { eprintln!("[mexc perp] init: {err:#}"); tokio::time::sleep(Duration::from_secs(5)).await }
        }
    };
    let mut spec = Spec::new("mexc perp", "wss://contract.mexc.com/edge").ping(Duration::from_secs(15), r#"{"method":"ping"}"#);
    for (m, extra) in [("sub.deal", json!({})), ("sub.depth.full", json!({"limit": 50})), ("sub.ticker", json!({})), ("sub.funding.rate", json!({}))] {
        let mut p = extra;
        p["symbol"] = json!(sym);
        spec = spec.sub(json!({"method": m, "param": p, "gzip": false}).to_string());
    }
    ws::run(spec, move |f| {
        let Frame::Text(t) = f else { return };
        let Ok(v) = serde_json::from_str::<Value>(t) else { return };
        let d = &v["data"];
        let ts = v["ts"].as_i64().unwrap_or(0);
        let lv = |a: &Value| levels(a).into_iter().map(|(p, n)| (p, n * cs)).collect::<Vec<_>>();
        match v["channel"].as_str().unwrap_or("") {
            "push.deal" => for t in d.as_array().into_iter().flatten() {
                // T: 1 = buy aggressor, 2 = sell
                let side = if t["T"] == 2 { Side::Sell } else { Side::Buy };
                e.send(&sym, t["t"].as_i64().unwrap_or(ts), Event::Trade { px: num(&t["p"]), qty: num(&t["v"]) * cs, side });
            },
            "push.depth.full" => {
                let (bids, asks) = (lv(&d["bids"]), lv(&d["asks"]));
                // 50 per side is the UI depth (verified live: limit 50 returns 50/50)
                // ponytail: BBO is the top of the 50-level snapshot; ticker bid1/ask1 has no sizes
                if let (Some(b), Some(a)) = (bids.first(), asks.first()) {
                    e.send(&sym, ts, Event::Bbo { bid: b.0, bid_qty: b.1, ask: a.0, ask_qty: a.1 });
                }
                e.send(&sym, ts, Event::Book { snapshot: true, bids, asks });
            }
            "push.ticker" => {
                let ts = d["timestamp"].as_i64().unwrap_or(ts);
                e.send(&sym, ts, Event::Mark { mark: num(&d["fairPrice"]), index: opt_num(&d["indexPrice"]),
                    funding: opt_num(&d["fundingRate"]).map(|r| r / hours), next_funding_ms: Some(next).filter(|n| *n > 0) });
                e.send(&sym, ts, Event::OpenInterest { oi: num(&d["holdVol"]) * cs, oi_usd: None });
            }
            "push.funding.rate" => if let Some(n) = d["nextSettleTime"].as_i64() { next = n },
            _ => {}
        }
    }).await
}

/// (contract size, next settle ms, funding interval hours)
async fn perp_init(sym: &str) -> anyhow::Result<(f64, i64, f64)> {
    let d = ws::get_json(&format!("https://contract.mexc.com/api/v1/contract/detail?symbol={sym}")).await?;
    let cs = opt_num(&d["data"]["contractSize"]).ok_or_else(|| anyhow::anyhow!("no contractSize: {d}"))?;
    let f = ws::get_json(&format!("https://contract.mexc.com/api/v1/contract/funding_rate/{sym}")).await?;
    let hours = opt_num(&f["data"]["collectCycle"]).filter(|h| *h > 0.0).ok_or_else(|| anyhow::anyhow!("no collectCycle: {f}"))?;
    Ok((cs, f["data"]["nextSettleTime"].as_i64().unwrap_or(0), hours))
}

// ---- spot (v3 WS, protobuf) ----
// Field numbers from mexcdevelop/websocket-proto, verified against live frames:
// wrapper: 1 channel, 3 symbol, 6 sendTime, 303 limit depth, 313 aggre depth, 314 aggre deals, 315 aggre book ticker
// deals: 1 repeated item {1 price, 2 qty, 3 tradeType (1 buy, 2 sell), 4 time}
// book ticker: 1 bid, 2 bidQty, 3 ask, 4 askQty, 6 time
// 303 limit depth: 1 asks, 2 bids (items {1 price, 2 qty}), a full snapshot of 5 / 10 / 20 levels
// 313 aggre depth: 1 asks, 2 bids (items {1 price, 2 qty}), 4 fromVersion, 5 toVersion (decimal strings)

/// Spot book deeper than 20: limit.depth only offers 5/10/20, so this is the diff stream
/// (aggre.depth@100ms) + REST /api/v3/depth?limit=1000 (weight 1, once per connection), per MEXC's
/// "maintain a local order book": drop pushes with toVersion <= lastUpdateId, the first applied must
/// have fromVersion <= lastUpdateId + 1, then each fromVersion == previous toVersion + 1; a gap resyncs.
// ponytail: levels outside the 1000-level snapshot that never change stay unknown (MEXC caveat); fine for a 50-level view
async fn spot_depth(e: Emit, sym: String) {
    let name = "mexc spot depth";
    loop {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(i64, i64, i64, Vec<(f64, f64)>, Vec<(f64, f64)>)>();
        let spec = Spec::new(name, "wss://wbs-api.mexc.com/ws")
            .sub(json!({"method": "SUBSCRIPTION", "params": [format!("spot@public.aggre.depth.v3.api.pb@100ms@{sym}")]}).to_string())
            .ping(Duration::from_secs(20), r#"{"method":"PING"}"#);
        let session = tokio::spawn(async move {
            let r = ws::once(&spec, move |f| {
                let Frame::Binary(buf) = f else { return true };
                let wrap = pb(buf);
                let Some(m) = wrap.iter().find_map(|(k, v)| match v { Pb::B(b) if *k == 313 => Some(pb(b)), _ => None }) else { return true };
                let side = |want: u64| m.iter().filter_map(|(k, v)| match v { Pb::B(l) if *k == want => { let l = pb(l); Some((fnum(&l, 1), fnum(&l, 2))) } _ => None }).collect();
                tx.send((int(&wrap, 6), fnum(&m, 4) as i64, fnum(&m, 5) as i64, side(2), side(1))).is_ok()
            }).await;
            if let Err(err) = r { eprintln!("[{name}] {err:#}"); }
        });
        // the snapshot must be newer than the first buffered push: wait for one first
        let Some(head) = rx.recv().await else { session.abort(); tokio::time::sleep(Duration::from_secs(2)).await; continue };
        let snap = match ws::get_json(&format!("https://api.mexc.com/api/v3/depth?symbol={sym}&limit=1000")).await {
            Ok(v) => v,
            Err(err) => { eprintln!("[{name}] snapshot: {err:#}"); session.abort(); tokio::time::sleep(Duration::from_secs(10)).await; continue }
        };
        let last = snap["lastUpdateId"].as_i64().unwrap_or(0);
        e.send(&sym, 0, Event::Book { snapshot: true, bids: levels(&snap["bids"]), asks: levels(&snap["asks"]) });
        let mut prev: Option<i64> = None;
        let mut head = Some(head);
        while let Some((ts, from, to, bids, asks)) = match head.take() { Some(h) => Some(h), None => rx.recv().await } {
            if to <= last { continue } // already in the snapshot
            let ok = match prev { None => from <= last + 1, Some(p) => from == p + 1 };
            if !ok { eprintln!("[{name}] sequence gap, resyncing"); break }
            prev = Some(to);
            e.send(&sym, ts, Event::Book { snapshot: false, bids, asks });
        }
        session.abort();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One decoded wrapper (text frames are sub acks / PONG and never get here). 303 (limit.depth) only on the full-market sockets.
fn on_spot(e: &Emit, sym: &Arc<str>, wrap: &[(u64, Pb)]) {
    let ts = int(wrap, 6);
    for (n, v) in wrap {
        let Pb::B(body) = v else { continue };
        let m = pb(body);
        match n {
            303 => {
                let side = |want: u64| m.iter().filter_map(|(k, v)| match v { Pb::B(l) if *k == want => { let l = pb(l); Some((fnum(&l, 1), fnum(&l, 2))) } _ => None }).collect();
                e.send_arc(sym, ts, Event::Book { snapshot: true, bids: side(2), asks: side(1) });
            }
            314 => for (k, it) in &m {
                let (1, Pb::B(it)) = (k, it) else { continue };
                let it = pb(it);
                let side = if int(&it, 3) == 2 { Side::Sell } else { Side::Buy };
                e.send_arc(sym, int(&it, 4), Event::Trade { px: fnum(&it, 1), qty: fnum(&it, 2), side });
            },
            315 => e.send_arc(sym, int(&m, 6).max(ts), Event::Bbo { bid: fnum(&m, 1), bid_qty: fnum(&m, 2), ask: fnum(&m, 3), ask_qty: fnum(&m, 4) }),
            _ => {}
        }
    }
}

/// protobuf wire value: varint or length-delimited bytes (fixed32/64 are skipped; MEXC does not use them here)
#[derive(Debug, PartialEq)]
enum Pb<'a> { V(u64), B(&'a [u8]) }

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut r = 0u64;
    for s in 0..10 {
        let (&c, rest) = b.split_first()?;
        *b = rest;
        r |= ((c & 0x7f) as u64) << (7 * s);
        if c < 0x80 { return Some(r) }
    }
    None
}

/// one message level: (field number, value); stops at the first malformed byte
fn pb(mut b: &[u8]) -> Vec<(u64, Pb<'_>)> {
    let mut out = vec![];
    while let Some(key) = varint(&mut b) {
        let v = match key & 7 {
            0 => match varint(&mut b) { Some(x) => Pb::V(x), None => break },
            2 => {
                let Some(n) = varint(&mut b).map(|n| n as usize).filter(|n| *n <= b.len()) else { break };
                let (x, rest) = b.split_at(n);
                b = rest;
                Pb::B(x)
            }
            1 if b.len() >= 8 => { b = &b[8..]; continue }
            5 if b.len() >= 4 => { b = &b[4..]; continue }
            _ => break,
        };
        out.push((key >> 3, v));
    }
    out
}

fn int(m: &[(u64, Pb)], n: u64) -> i64 {
    m.iter().find_map(|(k, v)| match v { Pb::V(x) if *k == n => Some(*x as i64), _ => None }).unwrap_or(0)
}

/// MEXC encodes decimals as protobuf strings
fn fnum(m: &[(u64, Pb)], n: u64) -> f64 {
    m.iter().find_map(|(k, v)| match v { Pb::B(s) if *k == n => std::str::from_utf8(s).ok()?.parse().ok(), _ => None }).unwrap_or(f64::NAN)
}

// ---- full market (design phase 3d): `instruments` + `spawn_all` ----

const EDGE: &str = "wss://contract.mexc.com/edge";
const SPOT_WS: &str = "wss://wbs-api.mexc.com/ws";
const CONTRACT: &str = "https://contract.mexc.com/api/v1/contract";
/// measured 2026-10-27: 600 subscriptions on one contract socket all acked and streamed; 150 symbols (300) keeps 2x headroom
const PERP_PER_CONN: usize = 150;
/// documented and measured 2026-10-27: the 31st subscription on one spot socket is refused
const SPOT_SUBS: usize = 30;
const PERP_KINDS: &[&str] = &["trade", "book", "bbo"];
const SPOT_KINDS: &[&str] = &["trade", "bbo"];
const SPOT_DEPTH_KINDS: &[&str] = &["trade", "bbo", "book"];

/// contracts -> base (1 for spot); perp funding interval and next settle, refreshed by the 10 s poll
struct Info { cs: f64, hours: Option<f64>, next: Option<i64> }
type Table = Arc<RwLock<HashMap<Arc<str>, Info>>>;
/// one connection's symbols: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;

/// Linear perps (settled in their quote; the `*_USD` inverse contracts are left out, `ct_val` is one factor) and
/// spot pairs open for trading, all quotes. Margin / Option: none.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    match market {
        Market::Perp => {
            let (d, f) = { let (a, b) = (format!("{CONTRACT}/detail"), format!("{CONTRACT}/funding_rate")); tokio::try_join!(ws::get_json_w(&a, 1), ws::get_json_w(&b, 1))? };
            Ok(perp_instruments(&d["data"], &funding_table(&f["data"])))
        }
        Market::Spot => Ok(spot_instruments(&ws::get_json_w("https://api.mexc.com/api/v3/exchangeInfo", 10).await?)),
        _ => Ok(vec![]),
    }
}

/// symbol -> (collectCycle hours, nextSettleTime); rows without a positive cycle are skipped
fn funding_table(rows: &Value) -> HashMap<&str, (f64, Option<i64>)> {
    rows.as_array().into_iter().flatten().filter_map(|r| {
        Some((r["symbol"].as_str()?, (opt_num(&r["collectCycle"]).filter(|h| *h > 0.0)?, r["nextSettleTime"].as_i64().filter(|t| *t > 0))))
    }).collect()
}

fn perp_instruments(rows: &Value, funding: &HashMap<&str, (f64, Option<i64>)>) -> Vec<Instrument> {
    rows.as_array().into_iter().flatten()
        .filter(|r| r["state"] == 0 && r["futureType"] == 1 && r["settleCoin"] == r["quoteCoin"])
        .filter_map(|r| {
            let id = r["symbol"].as_str()?;
            Some(Instrument { symbol: id.into(), base: alias::unified_base(Exchange::Mexc, r["baseCoin"].as_str()?), quote: r["quoteCoin"].as_str()?.into(),
                ct_val: num(&r["contractSize"]), funding_hours: funding.get(id).map(|f| f.0.round() as u32), listed_ms: r["createTime"].as_i64().filter(|t| *t > 0) })
        }).filter(|i| i.ct_val > 0.0).collect()
}

/// base / quote as listed (the alias table is perp-only)
fn spot_instruments(info: &Value) -> Vec<Instrument> {
    info["symbols"].as_array().into_iter().flatten().filter(|s| s["status"] == "1" && s["isSpotTradingAllowed"] == true).filter_map(|s| {
        Some(Instrument { symbol: s["symbol"].as_str()?.into(), base: s["baseAsset"].as_str()?.into(), quote: s["quoteAsset"].as_str()?.into(), ct_val: 1.0, funding_hours: None, listed_ms: None })
    }).collect()
}

/// subscriptions one symbol takes: perp deal + depth; spot deals + bookTicker (+ limit.depth for tier A)
fn cost(market: Market, sym: &Arc<str>, tier_a: &HashSet<Arc<str>>) -> usize { 2 + (market == Market::Spot && tier_a.contains(sym)) as usize }
fn cap(market: Market) -> usize { if market == Market::Perp { 2 * PERP_PER_CONN } else { SPOT_SUBS } }

/// instruments in order, cut into connections: (subscriptions, symbols)
fn pack(market: Market, syms: &[Arc<str>], tier_a: &HashSet<Arc<str>>) -> Vec<(usize, Vec<Arc<str>>)> {
    let mut out: Vec<(usize, Vec<Arc<str>>)> = vec![];
    for s in syms {
        let c = cost(market, s, tier_a);
        match out.last_mut().filter(|(n, _)| n + c <= cap(market)) {
            Some((n, v)) => { *n += c; v.push(s.clone()) }
            None => out.push((c, vec![s.clone()])),
        }
    }
    out
}

/// one message per subscription (the contract socket takes one symbol per sub), 20 levels for every symbol
fn perp_msgs(list: &[Arc<str>]) -> Vec<String> {
    list.iter().flat_map(|s| [json!({"method": "sub.deal", "param": {"symbol": &**s}, "gzip": false}),
        json!({"method": "sub.depth.full", "param": {"symbol": &**s, "limit": 20}, "gzip": false})]).map(|m| m.to_string()).collect()
}

/// trades + bbo for every symbol, then 20-level depth for tier A while `budget` allows: a tier re-rank before a
/// reconnect can drop a depth (list order decides which) but never overflows the socket's 30 subscriptions
fn spot_msgs(list: &[Arc<str>], tier_a: &HashSet<Arc<str>>, budget: usize) -> Vec<String> {
    let mut p: Vec<String> = list.iter().flat_map(|s| [format!("spot@public.aggre.deals.v3.api.pb@100ms@{s}"), format!("spot@public.aggre.bookTicker.v3.api.pb@100ms@{s}")]).collect();
    let depth: Vec<String> = list.iter().filter(|s| tier_a.contains(*s)).map(|s| format!("spot@public.limit.depth.v3.api.pb@{s}@20")).collect();
    p.extend(depth.into_iter().take(budget.saturating_sub(p.len())));
    p.chunks(SPOT_SUBS).map(|c| json!({"method": "SUBSCRIPTION", "params": c}).to_string()).collect()
}

fn msgs(market: Market, list: &[Arc<str>], tier_a: &HashSet<Arc<str>>, budget: usize) -> Vec<String> {
    if market == Market::Perp { perp_msgs(list) } else { spot_msgs(list, tier_a, budget) }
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

/// One paced socket; dropping it aborts its tasks. `subs` counts what it subscribes (room for `Handle.add`).
struct Conn { name: Arc<str>, kinds: &'static [&'static str], subs: usize, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

fn conn(e: &Emit, i: usize, subs: usize, symbols: Vec<Arc<str>>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx) -> Conn {
    let market = e.market;
    // ponytail: kinds fixed when the socket is built; a re-rank that drops its last depth keeps "book" in Up until restart
    let kinds = if market == Market::Perp { PERP_KINDS } else if subs > 2 * symbols.len() { SPOT_DEPTH_KINDS } else { SPOT_KINDS };
    let name: Arc<str> = format!("mexc {market:?} {i}").to_lowercase().into();
    let list: List = Arc::new(Mutex::new(symbols));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, kinds, conn_tx.clone());
    let (l, ta) = (list.clone(), tier_a.clone());
    let current = move || msgs(market, &l.lock().unwrap(), &ta.read().unwrap(), cap(market));
    let (e, table) = (e.clone(), table.clone());
    let run = if market == Market::Perp {
        // 300 single-symbol subscribes 25 ms apart (~7.5 s; inbound frames wait meanwhile, ws.rs send_gap)
        let sp = Spec::new(name.to_string(), EDGE).ping(Duration::from_secs(15), r#"{"method":"ping"}"#).paced().send_gap(Duration::from_millis(25)).state(st_tx).dynamic(current, dyn_rx);
        tokio::spawn(ws::run(sp, move |f| on_perp(&e, &table.read().unwrap(), f)))
    } else {
        // the PONG every 20 s keeps a quiet tail socket under the 60 s idle timeout
        let sp = Spec::new(name.to_string(), SPOT_WS).ping(Duration::from_secs(20), r#"{"method":"PING"}"#).paced().state(st_tx).dynamic(current, dyn_rx);
        tokio::spawn(ws::run(sp, move |f| on_spot_all(&e, &table.read().unwrap(), f)))
    };
    Conn { name, kinds, subs, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// contract frames; unknown symbols (inverse, delisted) dropped
fn on_perp(e: &Emit, table: &HashMap<Arc<str>, Info>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    let ch = v["channel"].as_str().unwrap_or("");
    // ponytail: a refused subscribe is logged, not recovered; the next reconnect retries it
    if ch == "rs.error" { eprintln!("[mexc perp] {t}"); return }
    let Some((sym, info)) = v["symbol"].as_str().and_then(|s| table.get_key_value(s)) else { return };
    let (d, ts, cs) = (&v["data"], v["ts"].as_i64().unwrap_or(0), info.cs);
    let lv = |a: &Value| levels(a).into_iter().map(|(p, n)| (p, n * cs)).collect::<Vec<_>>();
    match ch {
        "push.deal" => for t in d.as_array().into_iter().flatten() {
            let side = if t["T"] == 2 { Side::Sell } else { Side::Buy };
            e.send_arc(sym, t["t"].as_i64().unwrap_or(ts), Event::Trade { px: num(&t["p"]), qty: num(&t["v"]) * cs, side });
        },
        "push.depth.full" => {
            let (bids, asks) = (lv(&d["bids"]), lv(&d["asks"]));
            // bbo = top of the 20-level snapshot: push.tickers has no bid1 / ask1 (measured)
            if let (Some(b), Some(a)) = (bids.first(), asks.first()) { e.send_arc(sym, ts, Event::Bbo { bid: b.0, bid_qty: b.1, ask: a.0, ask_qty: a.1 }) }
            e.send_arc(sym, ts, Event::Book { snapshot: true, bids, asks });
        }
        _ => {}
    }
}

/// spot frames: protobuf routed by the wrapper's symbol; MEXC refuses a subscription with code 0 and the reason in msg
fn on_spot_all(e: &Emit, table: &HashMap<Arc<str>, Info>, f: Frame) {
    match f {
        // ponytail: a refused subscription is logged, not recovered (spot_msgs never asks for more than 30)
        Frame::Text(t) => if t.contains("Not Subscribed") { eprintln!("[mexc spot] {}", &t[..t.floor_char_boundary(300)]) },
        Frame::Binary(b) => {
            let wrap = pb(b);
            if let Some((sym, _)) = fstr(&wrap, 3).and_then(|s| table.get_key_value(s)) { on_spot(e, sym, &wrap) }
        }
    }
}

fn fstr<'a>(m: &[(u64, Pb<'a>)], n: u64) -> Option<&'a str> {
    m.iter().find_map(|(k, v)| match v { Pb::B(s) if *k == n => std::str::from_utf8(s).ok(), _ => None })
}

/// mark / index / hourly funding / next settle / OI of every contract: 2 weight-1 calls
async fn poll_perp_rest(e: &Emit, table: &Table) -> anyhow::Result<()> {
    let (ticker, funding) = { let (a, b) = (format!("{CONTRACT}/ticker"), format!("{CONTRACT}/funding_rate")); tokio::try_join!(ws::get_json_w(&a, 1), ws::get_json_w(&b, 1))? };
    emit_perp_rest(e, &mut table.write().unwrap(), &ticker["data"], &funding["data"]);
    Ok(())
}

fn emit_perp_rest(e: &Emit, table: &mut HashMap<Arc<str>, Info>, ticker: &Value, funding: &Value) {
    for (id, (h, next)) in funding_table(funding) {
        if let Some(i) = table.get_mut(id) { (i.hours, i.next) = (Some(h), next) }
    }
    for r in ticker.as_array().into_iter().flatten() {
        let Some((sym, i)) = r["symbol"].as_str().and_then(|s| table.get_key_value(s)) else { continue };
        let ts = r["timestamp"].as_i64().unwrap_or(0);
        e.send_arc(sym, ts, Event::Mark { mark: num(&r["fairPrice"]), index: opt_num(&r["indexPrice"]),
            funding: opt_num(&r["fundingRate"]).zip(i.hours).map(|(f, h)| f / h), next_funding_ms: i.next });
        e.send_arc(sym, ts, Event::OpenInterest { oi: num(&r["holdVol"]) * i.cs, oi_usd: None });
    }
}

/// Whole market of MEXC perp or spot. Perp: 150 symbols (300 subscriptions) per contract socket + mark / funding /
/// OI from the all-contract REST endpoints every 10 s. Spot: 30 subscriptions per socket (the venue cap), depth for
/// tier A only. Every socket waits for the 1 per 3 s mexc.com connect permit.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Perp | Market::Spot) { return Handle::empty() }
    let e = Emit { ex: Exchange::Mexc, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| (i.symbol.clone(), Info { cs: i.ct_val, hours: i.funding_hours.map(f64::from), next: None })).collect()));
    let syms: Vec<Arc<str>> = universe.iter().map(|i| i.symbol.clone()).collect();
    let packed = pack(market, &syms, &tier_a.read().unwrap());
    let mut conns: Vec<Conn> = packed.into_iter().enumerate().map(|(i, (n, v))| conn(&e, i, n, v, &table, &tier_a, &conn_tx)).collect();
    let mut tasks = vec![];
    if market == Market::Perp {
        // ponytail: no ConnEvent for the REST poller (probe --all counts every Up as a socket); the server sees mark / oi rows flow
        let (e2, t2) = (e.clone(), table.clone());
        tasks.push(tokio::spawn(ws::poll("mexc perp rest".into(), Duration::from_secs(10), move || { let (e, t) = (e2.clone(), t2.clone()); async move { poll_perp_rest(&e, &t).await } })));
    }
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    tasks.push(tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &table, &tier_a, &conn_tx) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    }));
    Handle { add, remove: None, tasks }
}

/// New instruments: appended to the last connection with room (list first, then the live subscribe, then Up with its
/// whole list while it is up), else a new paced connection
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx) {
    let market = e.market;
    for i in new {
        let info = Info { cs: i.ct_val, hours: i.funding_hours.map(f64::from), next: None };
        if table.write().unwrap().insert(i.symbol.clone(), info).is_some() { continue }
        let ta = tier_a.read().unwrap();
        let c = cost(market, &i.symbol, &ta);
        match conns.last_mut().filter(|x| x.subs + c <= cap(market)) {
            Some(x) => {
                x.list.lock().unwrap().push(i.symbol.clone());
                x.subs += c;
                for m in msgs(market, std::slice::from_ref(&i.symbol), &ta, c) { let _ = x.dyn_tx.send(m); }
                if x.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: x.name.clone(), symbols: x.list.lock().unwrap().clone().into(), kinds: x.kinds, recv: now_ms() }); }
            }
            None => { let n = conns.len(); conns.push(conn(e, n, c, vec![i.symbol], table, tier_a, conn_tx)) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pb_decodes_nested_and_varints() {
        // {1: "1.5", 2: {1: "2"}, 4: 300, 6: fixed64 skipped, 3: 7}
        let b = [0x0a, 3, b'1', b'.', b'5', 0x12, 3, 0x0a, 1, b'2', 0x20, 0xac, 0x02, 0x31, 0, 0, 0, 0, 0, 0, 0, 0, 0x18, 7];
        let m = pb(&b);
        assert_eq!(fnum(&m, 1), 1.5);
        assert_eq!(int(&m, 4), 300);
        assert_eq!(int(&m, 3), 7);
        let Some((_, Pb::B(inner))) = m.iter().find(|(k, _)| *k == 2) else { panic!() };
        assert_eq!(fnum(&pb(inner), 1), 2.0);
        // field numbers above 15 use multi-byte keys (315 << 3 | 2)
        assert_eq!(pb(&[0xda, 0x13, 0])[0], (315, Pb::B(&[])));
    }
    fn collect(market: Market, f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Mexc, market, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn syms(n: usize) -> Vec<Arc<str>> { (0..n).map(|i| Arc::from(format!("C{i}USDT").as_str())).collect() }
    fn info(cs: f64, hours: Option<f64>) -> Info { Info { cs, hours, next: None } }
    fn params(m: &str) -> Vec<String> { serde_json::from_str::<Value>(m).unwrap()["params"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect() }
    /// protobuf length-delimited fields only (all MEXC uses here besides the varint time)
    fn enc(fields: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut out = vec![];
        let var = |mut x: u64, out: &mut Vec<u8>| { while x >= 0x80 { out.push(x as u8 | 0x80); x >>= 7 } out.push(x as u8) };
        for (n, b) in fields { var(n << 3 | 2, &mut out); var(b.len() as u64, &mut out); out.extend(b) }
        out
    }
    fn lvl(p: &str, q: &str) -> Vec<u8> { enc(&[(1, p.into()), (2, q.into())]) }

    #[test]
    fn perp_instruments_skip_inverse_and_map_fields() {
        let rows = json!([
            {"symbol": "BTC_USDT", "baseCoin": "BTC", "quoteCoin": "USDT", "settleCoin": "USDT", "contractSize": 0.0001, "state": 0, "futureType": 1, "createTime": 1591242684000i64},
            {"symbol": "BTC_USD", "baseCoin": "BTC", "quoteCoin": "USD", "settleCoin": "BTC", "contractSize": 100, "state": 0, "futureType": 1, "createTime": 1},
            {"symbol": "AAPLSTOCK_USDT", "baseCoin": "AAPLSTOCK", "quoteCoin": "USDT", "settleCoin": "USDT", "contractSize": 0.01, "state": 0, "futureType": 1, "createTime": 1},
            {"symbol": "OLD_USDT", "baseCoin": "OLD", "quoteCoin": "USDT", "settleCoin": "USDT", "contractSize": 1, "state": 3, "futureType": 1, "createTime": 1},
            {"symbol": "X_USDC", "baseCoin": "X", "quoteCoin": "USDC", "settleCoin": "USDC", "contractSize": 10, "state": 0, "futureType": 1}]);
        let f = json!([{"symbol": "BTC_USDT", "collectCycle": 8, "nextSettleTime": 5}, {"symbol": "X_USDC", "collectCycle": 0}]);
        let v = perp_instruments(&rows, &funding_table(&f));
        assert_eq!(v.iter().map(|i| &*i.symbol).collect::<Vec<_>>(), ["BTC_USDT", "AAPLSTOCK_USDT", "X_USDC"]);
        assert_eq!((v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val, v[0].funding_hours, v[0].listed_ms), ("BTC", "USDT", 0.0001, Some(8), Some(1591242684000)));
        assert_eq!(v[1].base, "AAPL");
        assert_eq!((v[2].quote.as_str(), v[2].funding_hours, v[2].listed_ms), ("USDC", None, None));
    }

    #[test]
    fn spot_instruments_keep_status_1_trading_allowed() {
        let info = json!({"symbols": [
            {"symbol": "BTCUSDT", "status": "1", "isSpotTradingAllowed": true, "baseAsset": "BTC", "quoteAsset": "USDT"},
            {"symbol": "AUSDT", "status": "2", "isSpotTradingAllowed": true, "baseAsset": "A", "quoteAsset": "USDT"},
            {"symbol": "BUSDT", "status": "1", "isSpotTradingAllowed": false, "baseAsset": "B", "quoteAsset": "USDT"}]});
        let v = spot_instruments(&info);
        assert_eq!(v.len(), 1);
        assert_eq!((&*v[0].symbol, v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val), ("BTCUSDT", "BTC", "USDT", 1.0));
    }

    #[test]
    fn pack_stays_under_the_caps_and_keeps_order() {
        let all = syms(1769);
        let tier_a: HashSet<_> = all[..150].iter().cloned().collect();
        let p = pack(Market::Spot, &all, &tier_a);
        assert_eq!(p.len(), 123);
        assert_eq!(p.iter().flat_map(|(_, v)| v.clone()).collect::<Vec<_>>(), all);
        for (i, (n, v)) in p.iter().enumerate() {
            let m = spot_msgs(v, &tier_a, SPOT_SUBS);
            assert_eq!(m.len(), 1);
            let ps = params(&m[0]);
            assert!(ps.len() <= SPOT_SUBS && ps.len() == *n);
            if i < 15 { assert_eq!((v.len(), ps.iter().filter(|s| s.contains("limit.depth")).count()), (10, 10)) }
        }
        // a tail socket whose 15 symbols all became tier A before a reconnect still asks for 30, depth dropped
        let tail = &p[15].1;
        let ps = params(&spot_msgs(tail, &tail.iter().cloned().collect(), SPOT_SUBS)[0]);
        assert_eq!((ps.len(), ps.iter().filter(|s| s.contains("limit.depth")).count()), (30, 0));
        let p = pack(Market::Perp, &syms(1169), &tier_a);
        assert_eq!(p.len(), 8);
        let m = perp_msgs(&p[0].1);
        assert_eq!(m.len(), 300);
        assert!(m[1].contains(r#""limit":20"#) && m[1].contains("sub.depth.full") && m[0].contains("sub.deal"));
    }

    #[test]
    fn perp_frames_route_by_symbol_and_scale_contracts() {
        let t: HashMap<Arc<str>, Info> = [(Arc::from("BTC_USDT"), info(0.0001, Some(8.0)))].into();
        let m = collect(Market::Perp, |e| {
            let f = |v: Value| on_perp(e, &t, Frame::Text(&v.to_string()));
            f(json!({"channel": "push.deal", "symbol": "BTC_USDT", "ts": 9, "data": [{"p": 100.0, "v": 20, "T": 2, "t": 7}, {"p": 101.0, "v": 10, "T": 1, "t": 8}]}));
            f(json!({"channel": "push.depth.full", "symbol": "BTC_USDT", "ts": 10, "data": {"bids": [[100.0, 30, 1]], "asks": [[101.0, 40, 1]]}}));
            f(json!({"channel": "push.deal", "symbol": "ETH_USDT", "ts": 9, "data": [{"p": 1.0, "v": 1, "T": 1, "t": 7}]}));
            f(json!({"channel": "rs.error", "data": "bad symbol"}));
        });
        assert_eq!(m.len(), 4);
        assert!(matches!(m[0].ev, Event::Trade { qty, side: Side::Sell, .. } if (qty - 0.002).abs() < 1e-12) && m[0].ts == 7);
        assert!(matches!(m[1].ev, Event::Trade { side: Side::Buy, .. }) && m[1].ts == 8);
        assert!(matches!(m[2].ev, Event::Bbo { bid, ask, .. } if bid == 100.0 && ask == 101.0) && m[2].ts == 10);
        assert!(matches!(&m[3].ev, Event::Book { snapshot: true, bids, asks } if (bids[0].1 - 0.003).abs() < 1e-12 && asks.len() == 1));
        assert!(Arc::ptr_eq(&m[0].symbol, t.get_key_value("BTC_USDT").unwrap().0));
    }

    #[test]
    fn spot_frames_route_by_wrapper_symbol() {
        let t: HashMap<Arc<str>, Info> = [(Arc::from("BTCUSDT"), info(1.0, None))].into();
        let depth = enc(&[(1, lvl("101", "1")), (1, lvl("102", "2")), (2, lvl("100", "3")), (2, lvl("99", "4"))]);
        let wrap = |sym: &str, n: u64, body: Vec<u8>| enc(&[(1, b"ch".to_vec()), (3, sym.into()), (n, body)]);
        let bbo = enc(&[(1, "100".into()), (2, "3".into()), (3, "101".into()), (4, "1".into())]);
        let m = collect(Market::Spot, |e| {
            on_spot_all(e, &t, Frame::Binary(&wrap("BTCUSDT", 303, depth.clone())));
            on_spot_all(e, &t, Frame::Binary(&wrap("BTCUSDT", 315, bbo.clone())));
            on_spot_all(e, &t, Frame::Binary(&wrap("ETHUSDT", 315, bbo.clone())));
            on_spot_all(e, &t, Frame::Text(r#"{"id":0,"code":0,"msg":"Not Subscribed successfully! [x]. Reason: Exceeded maximum subscription limit!"}"#));
        });
        assert_eq!(m.len(), 2);
        assert!(matches!(&m[0].ev, Event::Book { snapshot: true, bids, asks } if *asks == [(101.0, 1.0), (102.0, 2.0)] && *bids == [(100.0, 3.0), (99.0, 4.0)]));
        assert!(matches!(m[1].ev, Event::Bbo { bid, bid_qty, ask, ask_qty } if (bid, bid_qty, ask, ask_qty) == (100.0, 3.0, 101.0, 1.0)));
        assert!(Arc::ptr_eq(&m[0].symbol, t.get_key_value("BTCUSDT").unwrap().0));
    }

    #[test]
    fn perp_rest_merges_ticker_and_funding() {
        let mut t: HashMap<Arc<str>, Info> = [(Arc::from("BTC_USDT"), info(0.0001, None))].into();
        let ticker = json!([{"symbol": "BTC_USDT", "fairPrice": 100.5, "indexPrice": 100.2, "fundingRate": 0.0008, "holdVol": 1000, "timestamp": 50},
            {"symbol": "ETH_USDT", "fairPrice": 1, "holdVol": 1, "timestamp": 50}]);
        let m = collect(Market::Perp, |e| emit_perp_rest(e, &mut t, &ticker, &json!([{"symbol": "BTC_USDT", "collectCycle": 8, "nextSettleTime": 99}])));
        assert_eq!(m.len(), 2);
        let Event::Mark { mark, index, funding, next_funding_ms } = m[0].ev else { panic!("{:?}", m[0].ev) };
        assert_eq!((mark, index, next_funding_ms, m[0].ts), (100.5, Some(100.2), Some(99), 50));
        assert!((funding.unwrap() - 0.0001).abs() < 1e-12);
        assert!(matches!(m[1].ev, Event::OpenInterest { oi, oi_usd: None } if (oi - 0.1).abs() < 1e-12));
        let m = collect(Market::Perp, |e| emit_perp_rest(e, &mut t, &ticker, &json!([{"symbol": "BTC_USDT", "collectCycle": 4, "nextSettleTime": 99}])));
        assert!(matches!(m[0].ev, Event::Mark { funding: Some(f), .. } if (f - 0.0002).abs() < 1e-12));
        assert_eq!(t["BTC_USDT"].hours, Some(4.0));
    }

    #[tokio::test]
    async fn add_appends_to_the_last_socket_with_room() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Mexc, market: Market::Spot, tx };
        let (table, tier_a): (Table, TierA) = Default::default();
        let ab = || Abort(tokio::spawn(async {}));
        let up = Arc::new(AtomicBool::new(true));
        let mut conns = vec![Conn { name: "mexc spot 0".into(), kinds: SPOT_KINDS, subs: 28, up: up.clone(), list: Arc::new(Mutex::new(vec!["A".into()])), dyn_tx, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USDT".into(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        table.write().unwrap().insert("A".into(), info(1.0, None));
        add_symbols(&e, &mut conns, vec![ins("A"), ins("B"), ins("B")], &table, &tier_a, &ctx);
        // A is known and the second B a duplicate: only B is appended
        assert_eq!((conns.len(), conns[0].list.lock().unwrap().len(), conns[0].subs), (1, 2, 30));
        assert_eq!(params(&drx.try_recv().unwrap()).len(), 2);
        assert!(drx.try_recv().is_err());
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 2);
        // a socket that is down re-announces on its own Up
        up.store(false, Ordering::Relaxed);
        conns[0].subs = 26;
        add_symbols(&e, &mut conns, vec![ins("C")], &table, &tier_a, &ctx);
        assert_eq!((conns[0].list.lock().unwrap().len(), drx.try_recv().is_ok()), (3, true));
        assert!(crx.try_recv().is_err());
    }
}
/// Recent REST history for the chart (1m); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `history` at `tf`-minute resolution; see `ex::history_until`.
// ponytail: MEXC has no public OI, long/short or taker-volume history (contract web endpoints are blocked);
// those series stay empty and fill from the live feed
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let (b, q) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    let perp = match sub.market { Market::Option => return Ok(History::default()), m => m == Market::Perp };
    let (spot_iv, fut_iv) = match tf { 1 => ("1m", "Min1"), 5 => ("5m", "Min5"), 15 => ("15m", "Min15"),
        60 => ("60m", "Min60"), 240 => ("4h", "Hour4"), _ => anyhow::bail!("mexc: unsupported timeframe {tf}m") };
    let (start, end) = window_tf_until(tf, bars, until);
    let step = tf as i64 * 60_000;
    // spot: 500 rows per request (startTime/endTime ms, endTime exclusive); contract: 2000 rows (start/end seconds)
    let per = if perp { 2000 } else { 500 } * step;
    let pages = (0..).map(|k| end - k * per).take_while(|e| *e >= start).map(|e| ((e - per + step).max(start), e));
    let urls = pages.map(|(a, e)| if perp {
        format!("https://contract.mexc.com/api/v1/contract/kline/{b}_{q}?interval={fut_iv}&start={}&end={}", a / 1000, e / 1000)
    } else {
        format!("https://api.mexc.com/api/v3/klines?symbol={b}{q}&interval={spot_iv}&limit=500&startTime={a}&endTime={}", e + step)
    }).collect();
    let mut klines = vec![];
    let mut h = History::default();
    if perp {
        let sym = format!("{b}_{q}");
        // funding: interval first (sizes the page count), then 1000-row pages; runs alongside the candles
        let funding = async {
            let (cs, _, hours) = perp_init(&sym).await?;
            let n = ((end - start) as f64 / (hours * 3.6e6)) as usize + 2;
            // pages count from the newest settlement: skip the ones after an older window
            let (size, skip) = (n.min(1000), until.map_or(0, |_| ((now_ms() - end) as f64 / (hours * 3.6e6)) as usize));
            let pages = all((skip / size + 1..=(skip + n).div_ceil(size)).map(|p| format!(
                "https://contract.mexc.com/api/v1/contract/funding_rate/history?symbol={sym}&page_num={p}&page_size={size}")).collect()).await;
            anyhow::Ok((cs, hours, pages))
        };
        let (candles, init) = tokio::join!(all(urls), funding);
        let (cs, hours, fund) = init?;
        // columnar: {time: [s], open, high, low, close, vol (contracts)}
        for v in candles? {
            let d = &v["data"];
            for i in 0..d["time"].as_array().map_or(0, |a| a.len()) {
                klines.push(Kline { t: num(&d["time"][i]) as i64 * 1000, o: num(&d["open"][i]), h: num(&d["high"][i]),
                    l: num(&d["low"][i]), c: num(&d["close"][i]), vol: num(&d["vol"][i]) * cs, buy: None });
            }
        }
        // each record carries its own collectCycle (same field the live connector reads); fall back to the current one
        let fund = fund.unwrap_or_else(|e| { eprintln!("[mexc history] {e:#}"); vec![] });
        let from = start - (hours * 3.6e6) as i64; // keep the settlement just before the window
        h.funding = fund.iter().flat_map(|v| v["data"]["resultList"].as_array().cloned().unwrap_or_default()).map(|r| {
            let cyc = opt_num(&r["collectCycle"]).filter(|c| *c > 0.0).unwrap_or(hours);
            (r["settleTime"].as_i64().unwrap_or(0), num(&r["fundingRate"]) / cyc)
        }).filter(|(t, r)| *t >= from && *t < end + step && r.is_finite()).collect();
        h.funding.sort_by_key(|x| x.0);
        h.funding.dedup_by_key(|x| x.0);
    } else {
        // rows: [t, o, h, l, c, base vol, close t, quote vol]
        for v in all(urls).await? {
            klines.extend(v.as_array().into_iter().flatten().map(|r| Kline {
                t: num(&r[0]) as i64, o: num(&r[1]), h: num(&r[2]), l: num(&r[3]), c: num(&r[4]), vol: num(&r[5]), buy: None }));
        }
    }
    klines.retain(|k| k.t >= start && k.c.is_finite());
    h.klines = continuous_tf(klines, end, bars, tf);
    Ok(h)
}

/// GETs in order, at most 4 in flight (MEXC market endpoints allow ~20 req/s)
async fn all(urls: Vec<String>) -> anyhow::Result<Vec<Value>> {
    use futures_util::{StreamExt, TryStreamExt};
    futures_util::stream::iter(urls).map(|u: String| async move { ws::get_json(&u).await }).buffered(4).try_collect().await
}
