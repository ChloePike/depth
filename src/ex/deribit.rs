//! Deribit (public JSON-RPC over wss://www.deribit.com/ws/api/v2, REST under /api/v2): the BTC and
//! ETH option chains only so far.
//!
//! Options are inverse: premiums are quoted in the underlying coin, so every price is emitted in USD
//! as the coin price times the spot index carried by the same message (like OKX). Sizes are already
//! base units (contract_size 1). Deribit IVs are percents, emitted as fractions. One connection
//! carries `ticker.<instrument>.agg2` (about once a second) for every listed option (mark, IV, greeks, best bid / ask,
//! open interest, per-expiry forward) and one `trades.option.<BASE>.100ms`.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

// T1_TESTNET: test.deribit.com, so the chain the ticket fills prices from is the book the orders hit
fn ws_url() -> &'static str { if crate::trade::testnet() { "wss://test.deribit.com/ws/api/v2" } else { "wss://www.deribit.com/ws/api/v2" } }
const PING: &str = r#"{"jsonrpc":"2.0","id":0,"method":"public/test"}"#;
/// channels per (un)subscribe request (a request costs 3000 credits of a 50000 pool, so a full chain is 4 requests)
const CHUNK: usize = 250;

/// Whether Deribit streams anything for this market and coin (the UI shows it idle, not down, when not).
/// ponytail: coin-settled BTC / ETH options only; the *_USDC linear options repeat the same
/// strikes (the chain is keyed by strike), perps and dated futures come in later batches
pub fn streams(market: Market, base: &str) -> bool { market == Market::Option && matches!(base.to_uppercase().as_str(), "BTC" | "ETH") }

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let base = sub.base.to_uppercase();
    if !streams(sub.market, &base) { return vec![]; }
    vec![tokio::spawn(option_feed(Emit { ex: Exchange::Deribit, market: Market::Option, tx }, base))]
}

fn rpc(method: &str, channels: &[String]) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": {"channels": channels}}).to_string()
}

/// One connection for the whole chain; the instrument list is re-read every 10 minutes and the live
/// socket follows it (daily expiries and new weeklies), see `swap`.
async fn option_feed(e: Emit, base: String) {
    let live = Arc::new(Mutex::new(Vec::<String>::new()));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let l = live.clone();
    let spec = Spec::new("deribit option", ws_url()).ping(Duration::from_secs(30), PING)
        .dynamic(move || l.lock().unwrap().chunks(CHUNK).map(|c| rpc("public/subscribe", c)).collect(), rx);
    let (e2, mut last) = (e.clone(), HashMap::new());
    let stream = ws::run(spec, move |f| on_option(&e2, &mut last, f));
    let chain = async {
        loop {
            let list = match option_list(&base).await {
                Ok(l) => l,
                Err(err) => { eprintln!("[deribit optinfo] {err:#}"); tokio::time::sleep(Duration::from_secs(10)).await; continue }
            };
            let mut chans = vec![format!("trades.option.{base}.100ms")];
            for o in &list {
                let Some((s, info)) = option_info(o, &base) else { continue };
                chans.push(format!("ticker.{s}.agg2"));
                e.send(&s, 0, info);
            }
            chans.sort();
            let msgs = swap(&mut live.lock().unwrap(), chans);
            for m in msgs { let _ = tx.send(m); }
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    };
    tokio::join!(stream, chain);
}

/// The requests that bring the live socket to `chans` (sorted): unsubscribe what left the chain,
/// then subscribe the whole list, not only the additions. Subscribe is idempotent, so a chunk the
/// venue refused (rate limit, error reply) is retried at the next refresh instead of never.
fn swap(cur: &mut Vec<String>, chans: Vec<String>) -> Vec<String> {
    let old: Vec<String> = cur.iter().filter(|c| chans.binary_search(c).is_err()).cloned().collect();
    let msgs = old.chunks(CHUNK).map(|c| rpc("public/unsubscribe", c)).chain(chans.chunks(CHUNK).map(|c| rpc("public/subscribe", c))).collect();
    *cur = chans;
    msgs
}

/// public/get_instruments costs 10000 credits (1 per second allowed), hence the slow refresh
async fn option_list(base: &str) -> anyhow::Result<Vec<Value>> {
    let v = ws::get_json(&format!("{}/api/v2/public/get_instruments?currency={base}&kind=option&expired=false", crate::trade::deribit::url())).await?;
    v["result"].as_array().cloned().filter(|l| !l.is_empty()).ok_or_else(|| anyhow::anyhow!("no option instruments: {}", v["error"]))
}

/// (native symbol, OptionInfo) of an open coin-settled option: BTC-26OCT26-72000-C
fn option_info(o: &Value, base: &str) -> Option<(String, Event)> {
    // linear (USDC) options quote their premium in USDC: converting that with the coin index would be wrong
    if o["quote_currency"] != base || o["state"] != "open" { return None; }
    Some((o["instrument_name"].as_str()?.to_string(), Event::OptionInfo {
        underlying: base.into(), expiry_ms: o["expiration_timestamp"].as_i64()?, strike: opt_num(&o["strike"])?, call: o["option_type"] == "call" }))
}

/// `last`: (forward, open interest) last sent per instrument; both change rarely, so they go out on change only
fn on_option(e: &Emit, last: &mut HashMap<String, (f64, f64)>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    if v["error"].is_object() { eprintln!("[deribit option] {t}"); }
    let (ch, d) = (v["params"]["channel"].as_str().unwrap_or(""), &v["params"]["data"]);
    if ch.starts_with("ticker.") {
        let s = d["instrument_name"].as_str().unwrap_or("");
        ticker(d, last.entry(s.into()).or_default(), &mut |ts, ev| e.send(s, ts, ev))
    } else if ch.starts_with("trades.") {
        for t in d.as_array().into_iter().flatten() { e.send(t["instrument_name"].as_str().unwrap_or(""), t["timestamp"].as_i64().unwrap_or(0), trade(t)) }
    }
}

/// one row of trades.option.*: USD price at the trade's own index, taker side
fn trade(t: &Value) -> Event {
    let side = if t["direction"] == "sell" { Side::Sell } else { Side::Buy };
    Event::Trade { px: num(&t["price"]) * num(&t["index_price"]), qty: num(&t["amount"]), side }
}

/// `l`: (forward, open interest) last sent for this instrument
fn ticker(d: &Value, l: &mut (f64, f64), emit: &mut impl FnMut(i64, Event)) {
    let (ts, idx) = (d["timestamp"].as_i64().unwrap_or(0), num(&d["index_price"]));
    if !(idx > 0.0) { return; }
    emit(ts, Event::Mark { mark: num(&d["mark_price"]) * idx, index: Some(idx), funding: None, next_funding_ms: None });
    // underlying_price = the expiry's forward (USD)
    if let Some(px) = opt_num(&d["underlying_price"]).filter(|p| *p > 0.0) {
        if std::mem::replace(&mut l.0, px) != px { emit(ts, Event::Forward { px }); }
    }
    if let Some(oi) = opt_num(&d["open_interest"]) {
        if std::mem::replace(&mut l.1, oi) != oi { emit(ts, Event::OpenInterest { oi, oi_usd: None }); }
    }
    // IVs are percents, 0 when that side has no quote
    let iv = |k: &str| opt_num(&d[k]).filter(|x| *x > 0.01).map(|x| x / 100.0);
    let g = &d["greeks"];
    emit(ts, Event::Greeks { mark_iv: num(&d["mark_iv"]) / 100.0, bid_iv: iv("bid_iv"), ask_iv: iv("ask_iv"),
        delta: num(&g["delta"]), gamma: num(&g["gamma"]), vega: num(&g["vega"]), theta: num(&g["theta"]) });
    // sent even when empty, so a pulled quote does not linger in the chain
    let z = |k: &str| opt_num(&d[k]).unwrap_or(0.0);
    emit(ts, Event::Bbo { bid: z("best_bid_price") * idx, bid_qty: z("best_bid_amount"), ask: z("best_ask_price") * idx, ask_qty: z("best_ask_amount") });
}

pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

pub async fn history_until(_sub: &Sub, _tf: u32, _bars: usize, _until: Option<i64>) -> anyhow::Result<History> { Ok(History::default()) }

// ---- full market (design phase 3f): `instruments` + `spawn_all` ----

/// the universe's Arcs, read per frame; additions insert
type Table = Arc<RwLock<HashSet<Arc<str>>>>;
/// one connection's instruments: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
const KINDS: &[&str] = &["trade", "mark", "forward", "oi", "greeks", "bbo", "optinfo"];
const BASES: [&str; 2] = ["BTC", "ETH"];

/// Open coin-settled BTC / ETH options (`currency=USDC` is never asked, so the linear options stay out).
/// get_instruments costs 10,000 credits: weight 6 fills the meter's 1 s window, one call per second.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    if market != Market::Option { return Ok(vec![]) }
    let mut out = vec![];
    for base in BASES {
        let v = ws::get_json_w(&format!("{}/api/v2/public/get_instruments?currency={base}&kind=option&expired=false", crate::trade::deribit::url()), 6).await?;
        let rows = v["result"].as_array().filter(|l| !l.is_empty()).ok_or_else(|| anyhow::anyhow!("no {base} option instruments: {}", v["error"]))?;
        out.extend(rows.iter().filter_map(|o| instrument(o, base)));
    }
    Ok(out)
}

/// prices are emitted in USD, hence quote "USD"
fn instrument(o: &Value, base: &str) -> Option<Instrument> {
    let (s, _) = option_info(o, base)?;
    Some(Instrument { symbol: s.as_str().into(), base: base.into(), quote: "USD".into(), ct_val: opt_num(&o["contract_size"]).unwrap_or(1.0),
        funding_hours: None, listed_ms: o["creation_timestamp"].as_i64().filter(|t| *t > 0) })
}

/// BTC-26OCT26-72000-C -> OptionInfo (expiry 08:00 UTC, "2d5" strikes = 2.5); None for BTC_USDC-... or a malformed name
fn info_from_name(sym: &str) -> Option<Event> {
    let mut p = sym.split('-');
    let (base, date, strike, kind) = (p.next()?, p.next()?, p.next()?, p.next()?);
    if base.contains('_') || p.next().is_some() { return None }
    let (day, rest) = date.split_at(date.find(|c: char| c.is_ascii_alphabetic())?);
    let (mon, yy) = rest.split_at_checked(3)?;
    let m = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"].iter().position(|x| *x == mon)? + 1;
    let (day, yy): (u32, u32) = (day.parse().ok()?, yy.parse().ok()?);
    let expiry_ms = iso_ms(&format!("20{yy:02}-{m:02}-{day:02}T08:00:00Z"));
    let strike: f64 = strike.replace('d', ".").parse().ok()?;
    let call = match kind { "C" => true, "P" => false, _ => return None };
    (expiry_ms > 0).then(|| Event::OptionInfo { underlying: base.into(), expiry_ms, strike, call })
}

/// one public/subscribe per CHUNK channels: the base's trades first, then every instrument's ticker
fn chans(base: &str, list: &[Arc<str>]) -> Vec<String> {
    let all: Vec<String> = std::iter::once(format!("trades.option.{base}.100ms")).chain(list.iter().map(|s| format!("ticker.{s}.agg2"))).collect();
    all.chunks(CHUNK).map(|c| rpc("public/subscribe", c)).collect()
}

/// aborts the task when dropped
struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

/// One paced socket per base; dropping it aborts its tasks
struct Conn { name: Arc<str>, base: String, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

fn conn(e: &Emit, base: String, syms: Vec<Arc<str>>, table: &Table, conn_tx: &ConnTx) -> Conn {
    let (name, list): (Arc<str>, List) = (format!("deribit option {}", base.to_lowercase()).into(), Arc::new(Mutex::new(syms)));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (st_tx, mut st_rx) = mpsc::unbounded_channel();
    let up = Arc::new(AtomicBool::new(false));
    // Spec::state -> OptionInfo for the whole list (static, re-sent so a fresh consumer has it), then Up / Down
    let (n, l, f, e2, ctx) = (name.clone(), list.clone(), up.clone(), e.clone(), conn_tx.clone());
    let st = tokio::spawn(async move {
        while let Some(u) = st_rx.recv().await {
            f.store(u, Ordering::Relaxed);
            if !u { let _ = ctx.send(ConnEvent::Down { name: n.clone(), recv: now_ms() }); continue }
            let syms: Arc<[Arc<str>]> = l.lock().unwrap().clone().into();
            for s in syms.iter() { if let Some(i) = info_from_name(s) { e2.send_arc(s, 0, i) } }
            let _ = ctx.send(ConnEvent::Up { name: n.clone(), symbols: syms, kinds: KINDS, recv: now_ms() });
        }
    });
    // §3.1: Deribit allows a burst of 10 subscribe calls, then 3/s
    let (l, b) = (list.clone(), base.clone());
    let current: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(move || chans(&b, &l.lock().unwrap()));
    let dynamic = Some((current, Arc::new(tokio::sync::Mutex::new(dyn_rx))));
    let (e, table, n) = (e.clone(), table.clone(), name.clone());
    // a refused subscribe (too_many_requests) drops the session: Down, then the whole list again under the gap, then Up
    let run = tokio::spawn(async move {
        loop {
            let mut sp = Spec::new(&*n, ws_url()).ping(Duration::from_secs(30), PING).paced().send_gap(Duration::from_millis(350)).state(st_tx.clone());
            sp.dynamic = dynamic.clone();
            let kill = Arc::new(Notify::new());
            let (e, table, k, mut last) = (e.clone(), table.clone(), kill.clone(), HashMap::new());
            tokio::select! {
                _ = ws::run(sp, move |f: Frame| if !on_all(&e, &table.read().unwrap(), &mut last, f) { k.notify_one() }) => {}
                _ = kill.notified() => eprintln!("[{n}] too_many_requests, reconnecting"),
            }
            let _ = st_tx.send(false);
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
    Conn { name, base, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// Frames of the full-market sockets; instruments outside the table (expired, other base) are dropped.
/// A `too_many_requests` reply (10028) shows only here (ws::limit_hits counts REST): false, the caller drops the session.
fn on_all(e: &Emit, table: &HashSet<Arc<str>>, last: &mut HashMap<Arc<str>, (f64, f64)>, f: Frame) -> bool {
    let Frame::Text(t) = f else { return true };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return true };
    if v["error"].is_object() { eprintln!("[deribit option] {t}"); if v["error"]["code"] == 10028 { return false } }
    let (ch, d) = (v["params"]["channel"].as_str().unwrap_or(""), &v["params"]["data"]);
    if ch.starts_with("ticker.") {
        let Some(sym) = d["instrument_name"].as_str().and_then(|s| table.get(s)) else { return true };
        ticker(d, last.entry(sym.clone()).or_default(), &mut |ts, ev| e.send_arc(sym, ts, ev))
    } else if ch.starts_with("trades.") {
        for t in d.as_array().into_iter().flatten() {
            if let Some(sym) = t["instrument_name"].as_str().and_then(|s| table.get(s)) { e.send_arc(sym, t["timestamp"].as_i64().unwrap_or(0), trade(t)) }
        }
    }
    true
}

/// Coin-settled BTC / ETH option chains: one paced socket per base with `trades.option.{BASE}.100ms` and
/// `ticker.{inst}.agg2` for every instrument (mark, index, forward, OI, IV, greeks, best bid / ask).
/// ponytail: no tier-A `book.*` (TierA has no option ranking yet: one channel in `chans` + one arm in `on_all`), no
/// `markprice.options.*` (the ticker carries mark / index), no 10-minute chain refresh (the server's hourly
/// `instruments` diff feeds Handle.add; expired options stay in the lists and go silent)
pub fn spawn_all(market: Market, universe: Vec<Instrument>, _tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if market != Market::Option { return Handle::empty() }
    let e = Emit { ex: Exchange::Deribit, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| i.symbol.clone()).collect()));
    let mut conns: Vec<Conn> = BASES.iter().filter_map(|b| {
        let syms: Vec<Arc<str>> = universe.iter().filter(|i| i.base == *b).map(|i| i.symbol.clone()).collect();
        (!syms.is_empty()).then(|| conn(&e, b.to_string(), syms, &table, &conn_tx))
    }).collect();
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let task = tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &table, &conn_tx) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    });
    Handle { add, remove: None, tasks: vec![task] }
}

/// New options go to their base's connection (one subscribe message per touched connection, OptionInfo, Up again
/// with the whole list); a base without a connection is skipped (only BTC / ETH exist).
fn add_symbols(e: &Emit, conns: &mut [Conn], new: Vec<Instrument>, table: &Table, conn_tx: &ConnTx) {
    let mut fresh = HashMap::<usize, Vec<Arc<str>>>::new();
    for i in new {
        let Some(c) = conns.iter().position(|c| c.base == i.base) else { eprintln!("[deribit option] no {} connection for {}", i.base, i.symbol); continue };
        if table.write().unwrap().insert(i.symbol.clone()) { fresh.entry(c).or_default().push(i.symbol) }
    }
    for (c, syms) in fresh {
        let c = &conns[c];
        c.list.lock().unwrap().extend(syms.iter().cloned());
        let ch: Vec<String> = syms.iter().map(|s| format!("ticker.{s}.agg2")).collect();
        for m in ch.chunks(CHUNK) { let _ = c.dyn_tx.send(rpc("public/subscribe", m)); }
        for s in &syms { if let Some(i) = info_from_name(s) { e.send_arc(s, 0, i) } }
        // a socket that is down re-announces everything on its own Up
        if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.list.lock().unwrap().clone().into(), kinds: KINDS, recv: now_ms() }); }
    }
}

/// BTC and ETH dated futures (BTC-27NOV26) from the per-currency book summaries; PERPETUAL left out.
pub async fn futures() -> anyhow::Result<Vec<Dated>> {
    let mut out = vec![];
    for c in BASES {
        let v = ws::get_json_w(&format!("{}/api/v2/public/get_book_summary_by_currency?currency={c}&kind=future", crate::trade::deribit::url()), 1).await?;
        out.extend(futures_of(&v));
    }
    Ok(out)
}

fn futures_of(v: &Value) -> Vec<Dated> {
    v["result"].as_array().into_iter().flatten().filter_map(|x| {
        let sym = x["instrument_name"].as_str()?;
        let (base, date) = sym.split_once('-')?;
        if base.contains('_') { return None }
        let (day, rest) = date.split_at(date.find(|c: char| c.is_ascii_alphabetic())?);
        let (mon, yy) = rest.split_at_checked(3)?;
        let m = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"].iter().position(|x| *x == mon)? + 1;
        let (day, yy): (u32, u32) = (day.parse().ok()?, yy.parse().ok()?);
        Some(Dated { ex: Exchange::Deribit, base: base.into(), symbol: sym.into(), expiry_ms: super::yymmdd_0800(&format!("{yy:02}{m:02}{day:02}"))?,
            mark: opt_num(&x["mark_price"])? })
    }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn futures_from_book_summary() {
        let v = serde_json::json!({"result": [{"instrument_name": "BTC-2NOV26", "mark_price": 81630.85}, {"instrument_name": "BTC-PERPETUAL", "mark_price": 81605.1},
            {"instrument_name": "BTC-25DEC26", "mark_price": 82296.06}]});
        let f = super::futures_of(&v);
        assert_eq!(f.iter().map(|d| (d.symbol.as_str(), d.expiry_ms)).collect::<Vec<_>>(),
            [("BTC-2NOV26", crate::iso_ms("2026-11-02T08:00:00Z")), ("BTC-25DEC26", crate::iso_ms("2026-12-25T08:00:00Z"))]);
    }

    use super::*;

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Deribit, market: Market::Option, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn instruments_keep_coin_settled_options_only() {
        let inv = json!({"state": "open", "instrument_name": "BTC-26OCT26-72000-C", "expiration_timestamp": 1793001600000i64,
            "strike": 7.2e4, "option_type": "call", "quote_currency": "BTC", "settlement_currency": "BTC", "contract_size": 1.0});
        let Some((s, Event::OptionInfo { underlying, expiry_ms, strike, call })) = option_info(&inv, "BTC") else { panic!("inverse option dropped") };
        assert_eq!((s.as_str(), underlying.as_str(), expiry_ms, strike, call), ("BTC-26OCT26-72000-C", "BTC", 1793001600000, 72000.0, true));
        let lin = json!({"state": "open", "instrument_name": "BTC_USDC-26OCT26-72000-C", "expiration_timestamp": 1793001600000i64,
            "strike": 72000.0, "option_type": "call", "quote_currency": "USDC", "settlement_currency": "USDC", "contract_size": 1.0});
        assert!(option_info(&lin, "BTC").is_none());
        let put = json!({"state": "open", "instrument_name": "ETH-30OCT26-2000-P", "expiration_timestamp": 1793347200000i64, "strike": 2000.0, "option_type": "put", "quote_currency": "ETH"});
        assert!(matches!(option_info(&put, "ETH"), Some((_, Event::OptionInfo { call: false, .. }))));
        assert!(option_info(&json!({"state": "closed", "quote_currency": "BTC", "instrument_name": "BTC-1JAN20-1-C"}), "BTC").is_none());
    }

    // a real ticker notification (BTC-30OCT26-64000-P, 2026-10-26)
    const TICKER: &str = r#"{"jsonrpc":"2.0","method":"subscription","params":{"channel":"ticker.BTC-30OCT26-64000-P.100ms","data":{"timestamp":1792995677897,"state":"open","stats":{"high":0.0001,"low":0.0001,"price_change":0.0,"volume":0.9,"volume_usd":7.24},"greeks":{"delta":-0.00499,"gamma":0.0,"vega":1.21971,"theta":-11.48317,"rho":-0.0458},"index_price":80036.59,"instrument_name":"BTC-30OCT26-64000-P","last_price":0.0001,"settlement_price":1.4392e-4,"min_price":0.0001,"max_price":0.015,"open_interest":1187.7,"mark_price":0.0001,"interest_rate":0.0,"estimated_delivery_price":80036.59,"best_ask_price":0.0002,"best_bid_price":0.0001,"mark_iv":83.93,"bid_iv":80.71,"ask_iv":87.22,"underlying_price":80102.37,"underlying_index":"BTC-30OCT26","best_ask_amount":31.5,"best_bid_amount":295.1}}}"#;

    #[test]
    fn ticker_is_usd_fractions_and_base_sizes() {
        let mut last = HashMap::new();
        let m = collect(|e| on_option(e, &mut last, Frame::Text(TICKER)));
        assert_eq!(m.iter().map(|m| m.ev.kind()).collect::<Vec<_>>(), ["mark", "forward", "oi", "greeks", "bbo"]);
        assert!(m.iter().all(|m| &*m.symbol == "BTC-30OCT26-64000-P" && m.ts == 1792995677897));
        let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9 * b.abs().max(1.0), "{a} vs {b}");
        let (Event::Mark { mark, index, funding, .. }, Event::Forward { px }, Event::OpenInterest { oi, .. }) = (&m[0].ev, &m[1].ev, &m[2].ev) else { panic!() };
        close(*mark, 0.0001 * 80036.59);
        assert_eq!((*index, *funding, *px, *oi), (Some(80036.59), None, 80102.37, 1187.7));
        let (Event::Greeks { mark_iv, bid_iv, ask_iv, delta, vega, theta, .. }, Event::Bbo { bid, bid_qty, ask, ask_qty }) = (&m[3].ev, &m[4].ev) else { panic!() };
        close(*mark_iv, 0.8393);
        assert_eq!((bid_iv.map(|x| (x * 1e4).round()), ask_iv.map(|x| (x * 1e4).round())), (Some(8071.0), Some(8722.0)));
        assert_eq!((*delta, *vega, *theta), (-0.00499, 1.21971, -11.48317));
        close(*bid, 0.0001 * 80036.59);
        close(*ask, 0.0002 * 80036.59);
        assert_eq!((*bid_qty, *ask_qty), (295.1, 31.5));
        // forward and open interest are not repeated while unchanged
        let again = collect(|e| on_option(e, &mut last, Frame::Text(TICKER)));
        assert_eq!(again.iter().map(|m| m.ev.kind()).collect::<Vec<_>>(), ["mark", "greeks", "bbo"]);
    }

    #[test]
    fn ticker_without_quotes_clears_them() {
        let t = TICKER.replace(r#""best_ask_price":0.0002"#, r#""best_ask_price":0.0"#).replace(r#""best_bid_price":0.0001"#, r#""best_bid_price":0.0"#)
            .replace(r#""bid_iv":80.71"#, r#""bid_iv":0.0"#).replace(r#""ask_iv":87.22"#, r#""ask_iv":0.0"#);
        let m = collect(|e| on_option(e, &mut HashMap::new(), Frame::Text(&t)));
        assert!(matches!(m[3].ev, Event::Greeks { bid_iv: None, ask_iv: None, .. }));
        assert!(matches!(m[4].ev, Event::Bbo { bid, ask, .. } if bid == 0.0 && ask == 0.0));
    }

    #[test]
    fn option_trade_is_usd_with_taker_side() {
        let t = r#"{"jsonrpc":"2.0","method":"subscription","params":{"channel":"trades.option.BTC.100ms","data":[{"trade_seq":1,"trade_id":"1","timestamp":1792995700000,"tick_direction":0,"price":0.0125,"mark_price":0.0124,"iv":41.5,"instrument_name":"BTC-27NOV26-73000-P","index_price":80000.0,"direction":"sell","amount":2.5}]}}"#;
        let m = collect(|e| on_option(e, &mut HashMap::new(), Frame::Text(t)));
        assert_eq!(m.len(), 1);
        assert_eq!(&*m[0].symbol, "BTC-27NOV26-73000-P");
        assert!(matches!(m[0].ev, Event::Trade { px, qty, side: Side::Sell } if (px - 1000.0).abs() < 1e-9 && qty == 2.5));
    }

    #[test]
    fn replies_and_other_frames_are_ignored() {
        let m = collect(|e| {
            on_option(e, &mut HashMap::new(), Frame::Text(r#"{"jsonrpc":"2.0","id":1,"result":["ticker.BTC-30OCT26-64000-P.100ms"]}"#));
            on_option(e, &mut HashMap::new(), Frame::Text("not json"));
        });
        assert!(m.is_empty());
    }

    #[test]
    fn instrument_rows_map_fields() {
        let inv = json!({"state": "open", "instrument_name": "BTC-26OCT26-72000-C", "expiration_timestamp": 1793001600000i64, "creation_timestamp": 1792396800000i64,
            "strike": 7.2e4, "option_type": "call", "quote_currency": "BTC", "contract_size": 1.0});
        let i = instrument(&inv, "BTC").unwrap();
        assert_eq!((&*i.symbol, i.base.as_str(), i.quote.as_str(), i.ct_val, i.funding_hours, i.listed_ms), ("BTC-26OCT26-72000-C", "BTC", "USD", 1.0, None, Some(1792396800000)));
        let lin = json!({"state": "open", "instrument_name": "BTC_USDC-26OCT26-72000-C", "expiration_timestamp": 1793001600000i64, "strike": 72000.0, "option_type": "call", "quote_currency": "USDC"});
        assert!(instrument(&lin, "BTC").is_none());
    }

    #[test]
    fn option_info_from_the_name() {
        let info = |s: &str| match info_from_name(s) { Some(Event::OptionInfo { underlying, expiry_ms, strike, call }) => Some((underlying, expiry_ms, strike, call)), _ => None };
        assert_eq!(info("BTC-26OCT26-72000-C"), Some(("BTC".into(), 1793001600000, 72000.0, true)));
        assert_eq!(info("ETH-30OCT26-2000-P"), Some(("ETH".into(), 1793347200000, 2000.0, false)));
        assert_eq!(info("BTC-1NOV26-70000-P").map(|x| x.1), Some(1793001600000 + 6 * 86_400_000));
        assert_eq!(info("XRP-27MAR26-2d5-C").map(|x| x.2), Some(2.5));
        assert!(info("BTC_USDC-26OCT26-72000-C").is_none() && info("junk").is_none() && info("BTC-26XYZ26-1-C").is_none() && info("BTC-PERPETUAL").is_none());
    }

    #[test]
    fn all_frames_use_the_universe_arcs() {
        let sym: Arc<str> = "BTC-30OCT26-64000-P".into();
        let table = HashSet::from([sym.clone()]);
        let mut last = HashMap::new();
        let m = collect(|e| assert!(on_all(e, &table, &mut last, Frame::Text(TICKER))));
        assert_eq!(m.iter().map(|m| m.ev.kind()).collect::<Vec<_>>(), ["mark", "forward", "oi", "greeks", "bbo"]);
        assert!(m.iter().all(|m| Arc::ptr_eq(&m.symbol, &sym)));
        let again = collect(|e| assert!(on_all(e, &table, &mut last, Frame::Text(TICKER))));
        assert_eq!(again.iter().map(|m| m.ev.kind()).collect::<Vec<_>>(), ["mark", "greeks", "bbo"]);
        let t = r#"{"jsonrpc":"2.0","method":"subscription","params":{"channel":"trades.option.BTC.100ms","data":[{"timestamp":1792995700000,"price":0.0125,"instrument_name":"BTC-27NOV26-73000-P","index_price":80000.0,"direction":"sell","amount":2.5}]}}"#;
        assert!(collect(|e| assert!(on_all(e, &table, &mut last, Frame::Text(t)))).is_empty(), "unknown instrument");
        let known = t.replace("BTC-27NOV26-73000-P", &sym);
        let m = collect(|e| assert!(on_all(e, &table, &mut last, Frame::Text(&known))));
        assert!(m.len() == 1 && Arc::ptr_eq(&m[0].symbol, &sym) && matches!(m[0].ev, Event::Trade { side: Side::Sell, .. }));
        // a refused subscribe drops the session; other errors only log
        let err = |code: i64| json!({"jsonrpc": "2.0", "id": 1, "error": {"code": code, "message": "x"}}).to_string();
        assert!(collect(|e| { assert!(!on_all(e, &table, &mut last, Frame::Text(&err(10028)))); assert!(on_all(e, &table, &mut last, Frame::Text(&err(11050)))) }).is_empty());
    }

    #[test]
    fn chans_lead_with_trades_in_chunks() {
        let list: Vec<Arc<str>> = (0..501).map(|i| Arc::from(format!("BTC-1JAN27-{i}-C").as_str())).collect();
        let m = chans("BTC", &list);
        assert_eq!(m.len(), 3);
        assert!(m[0].contains("public/subscribe") && m[0].contains(r#"["trades.option.BTC.100ms","ticker.BTC-1JAN27-0-C.agg2""#));
        let n: usize = m.iter().map(|s| serde_json::from_str::<Value>(s).unwrap()["params"]["channels"].as_array().unwrap().len()).sum();
        assert_eq!(n, 502);
    }

    #[tokio::test]
    async fn add_goes_to_its_base_connection() {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Deribit, market: Market::Option, tx };
        let table: Table = Arc::new(RwLock::new(HashSet::from([Arc::from("BTC-26OCT26-72000-C")])));
        let ab = || Abort(tokio::spawn(async {}));
        let (btc_tx, mut btc_rx) = mpsc::unbounded_channel();
        let (eth_tx, mut eth_rx) = mpsc::unbounded_channel();
        let mk = |base: &str, up: bool, list: &[&str], dyn_tx| Conn { name: format!("deribit option {base}").into(), base: base.to_uppercase(), up: Arc::new(AtomicBool::new(up)),
            list: Arc::new(Mutex::new(list.iter().map(|s| Arc::from(*s)).collect())), dyn_tx, _tasks: [ab(), ab()] };
        let mut conns = vec![mk("btc", false, &["BTC-26OCT26-72000-C"], btc_tx), mk("eth", true, &["ETH-30OCT26-2000-P"], eth_tx)];
        let ins = |s: &str| Instrument { symbol: s.into(), base: s.split('-').next().unwrap().into(), quote: "USD".into(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        add_symbols(&e, &mut conns, vec![ins("BTC-26OCT26-72000-C"), ins("ETH-30OCT26-2500-C"), ins("SOL-30OCT26-200-C")], &table, &ctx);
        assert_eq!((conns[0].list.lock().unwrap().len(), conns[1].list.lock().unwrap().len()), (1, 2));
        assert!(btc_rx.try_recv().is_err());
        assert!(eth_rx.try_recv().unwrap().contains(r#"["ticker.ETH-30OCT26-2500-C.agg2"]"#) && eth_rx.try_recv().is_err());
        let m = rx.try_recv().unwrap();
        assert!(&*m.symbol == "ETH-30OCT26-2500-C" && matches!(m.ev, Event::OptionInfo { call: true, .. }) && rx.try_recv().is_err());
        let Ok(ConnEvent::Up { name, symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!((&*name, symbols.len()), ("deribit option eth", 2));
        assert!(crx.try_recv().is_err());
    }

    #[test]
    fn streams_btc_and_eth_options_only() {
        assert!(streams(Market::Option, "btc") && streams(Market::Option, "ETH"));
        assert!(!streams(Market::Perp, "BTC") && !streams(Market::Option, "SOL"));
    }

    #[test]
    fn refresh_subscribes_the_whole_chain_again() {
        let ch = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut cur = ch(&["a", "b"]);
        // nothing changed: everything is subscribed again (a chunk refused earlier gets another try), nothing unsubscribed
        let m = swap(&mut cur, ch(&["a", "b"]));
        assert!(m.len() == 1 && m[0].contains("public/subscribe") && m[0].contains(r#""a","b""#));
        // what left the chain is unsubscribed first, then the whole new list
        let m = swap(&mut cur, ch(&["b", "c"]));
        assert!(m.len() == 2 && m[0].contains("public/unsubscribe") && m[0].contains(r#"["a"]"#) && m[1].contains("public/subscribe") && m[1].contains(r#""b","c""#));
        assert_eq!(cur, ch(&["b", "c"]));
        // a full chain goes out in CHUNK-sized requests
        let all: Vec<String> = (0..CHUNK + 1).map(|i| format!("ticker.{i:04}.agg2")).collect();
        assert_eq!(swap(&mut cur, all).len(), 1 + 2);
    }
}
