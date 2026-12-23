//! Bybit v5: spot/margin on /v5/public/spot, USDT perps on /v5/public/linear, options on /v5/public/option.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const WS: &str = "wss://stream.bybit.com/v5/public";
const API: &str = "https://api.bybit.com/v5";

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Bybit, market: sub.market, tx };
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    let topics = |names: &[&str]| names.iter().map(|n| format!("{n}.{sym}")).collect::<Vec<_>>();
    match sub.market {
        Market::Spot => {
            let args = topics(&["publicTrade", "orderbook.1000", "orderbook.1"]);
            let (e1, mut st) = (e.clone(), SymState::new(sym.as_str().into()));
            vec![tokio::spawn(session("bybit Spot".into(), format!("{WS}/spot"), args, move |m| on_market(&e1, &mut st, m)))]
        }
        // the margin book is the spot book (Spot already streams it): only the borrow rates are new
        Market::Margin => {
            let assets = [sub.base.to_uppercase(), sub.quote.to_uppercase()];
            vec![tokio::spawn(ws::poll("bybit borrow".into(), Duration::from_secs(300), move || poll_borrow(e.clone(), sym.clone(), assets.clone())))]
        }
        Market::Perp => {
            let args = topics(&["publicTrade", "orderbook.1000", "orderbook.1", "tickers", "allLiquidation"]);
            let (e1, mut st) = (e.clone(), SymState::new(sym.as_str().into()));
            vec![
                tokio::spawn(session("bybit perp".into(), format!("{WS}/linear"), args, move |m| on_market(&e1, &mut st, m))),
                tokio::spawn(ws::poll("bybit ls".into(), Duration::from_secs(60), move || poll_ls(e.clone(), sym.clone()))),
            ]
        }
        Market::Option => {
            let base = sub.base.to_uppercase();
            let e1 = e.clone();
            let trades = vec![format!("publicTrade.{base}")];
            vec![
                tokio::spawn(session("bybit option trades".into(), format!("{WS}/option"), trades, move |t| on_option_text(t, |m| on_option(&e1, m, &mut HashMap::new())))),
                tokio::spawn(option_chain(e, base, false)),
            ]
        }
    }
}

/// the all-options REST ticker poll of `option_stats`: the chain's state at a minute's end is what the stats read
pub const OPTION_POLL: Duration = Duration::from_secs(5);

/// `ex::spawn_option_stats`: trades socket + OptionInfo poll as `spawn`, but Greeks / Forward from one all-options
/// REST ticker call per base every `OPTION_POLL` instead of ~1,300 ticker sockets' pushes a second
pub fn option_stats(base: &str, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Bybit, market: Market::Option, tx };
    let base = base.to_uppercase();
    let (e1, e2, b2, fwd) = (e.clone(), e.clone(), base.clone(), Arc::new(std::sync::Mutex::new(HashMap::new())));
    vec![
        tokio::spawn(session("bybit option trades".into(), format!("{WS}/option"), vec![format!("publicTrade.{base}")], move |t| on_option_text(t, |m| on_option(&e1, m, &mut HashMap::new())))),
        tokio::spawn(option_chain(e, base, true)),
        tokio::spawn(ws::poll("bybit option tickers".into(), OPTION_POLL, move || poll_option_tickers(e2.clone(), b2.clone(), fwd.clone()))),
    ]
}

async fn poll_option_tickers(e: Emit, base: String, fwd: Arc<std::sync::Mutex<HashMap<Arc<str>, f64>>>) -> anyhow::Result<()> {
    let v = ws::get_json_w(&format!("{API}/market/tickers?category=option&baseCoin={base}"), 1).await?;
    if v["retCode"] != 0 { anyhow::bail!("bybit option tickers {base}: {}", v["retMsg"]) }
    let (ts, mut fwd) = (num(&v["time"]) as i64, fwd.lock().unwrap());
    for r in v["result"]["list"].as_array().into_iter().flatten() { option_ticker_row(&e, r, ts, &mut fwd) }
    Ok(())
}

/// One REST option ticker row -> the Forward (on change) and Greeks `on_option` reads from a ticker push; the REST
/// names differ (markIv, bid1Iv, ask1Iv), the values are the same
fn option_ticker_row(e: &Emit, r: &Value, ts: i64, fwd: &mut HashMap<Arc<str>, f64>) {
    let Some(s) = r["symbol"].as_str() else { return };
    let s: Arc<str> = s.into();
    if let Some(px) = opt_num(&r["underlyingPrice"]).filter(|p| *p > 0.0) && fwd.insert(s.clone(), px) != Some(px) { e.send_arc(&s, ts, Event::Forward { px }) }
    let iv = |k: &str| opt_num(&r[k]).filter(|x| *x > 1e-4);
    e.send_arc(&s, ts, Event::Greeks { mark_iv: num(&r["markIv"]), bid_iv: iv("bid1Iv"), ask_iv: iv("ask1Iv"),
        delta: num(&r["delta"]), gamma: num(&r["gamma"]), vega: num(&r["vega"]), theta: num(&r["theta"]) });
}

/// One Bybit connection: subscribes `args` in batches, app ping every 20s, and reconnects
/// (forcing a fresh book snapshot) whenever the handler returns false.
async fn session(name: String, url: String, args: Vec<String>, mut h: impl FnMut(&str) -> bool + Send) {
    let gap = Arc::new(Notify::new());
    loop {
        let mut spec = Spec::new(name.clone(), url.clone()).ping(Duration::from_secs(20), r#"{"op":"ping"}"#);
        // option requests are limited to ~21000 chars of args; 100 topics stay well below
        for c in args.chunks(100) { spec = spec.sub(serde_json::json!({"op": "subscribe", "args": c}).to_string()); }
        let g = gap.clone();
        let h = &mut h;
        tokio::select! {
            _ = ws::run(spec, move |f| {
                let Frame::Text(t) = f else { return };
                if t.contains(r#""success":false"#) { eprintln!("[bybit] {t}"); }
                if !h(t) { g.notify_one(); }
            }) => {}
            _ = gap.notified() => eprintln!("[{name}] book sequence gap, resubscribing"),
        }
    }
}

/// The option sockets' frames, borrowed like the market path's (perf: their Value trees were 9% of the collector's
/// core; ~1,300 option tickers per base push every second). A frame without a topic (acks, pongs) is not one.
fn on_option_text(t: &str, h: impl FnOnce(&Pub) -> bool) -> bool {
    match serde_json::from_str::<Pub>(t) { Ok(m) => h(&m), Err(_) => true }
}

/// Parser state of one symbol, shared by the per-base and the full-market path. `l2`: the book's levels on the
/// full-market path, where the Bbo is derived from the book (A31); the per-base path streams `orderbook.1` instead.
struct SymState { sym: Arc<str>, book_u: i64, ticker: Ticker, resync: bool, l2: Option<crate::ex::L2> }
impl SymState {
    fn new(sym: Arc<str>) -> Self { SymState { sym, book_u: 0, ticker: Ticker::default(), resync: false, l2: None } }
    fn derived(sym: Arc<str>) -> Self { SymState { l2: Some(Default::default()), ..Self::new(sym) } }
}

/// A public market frame borrowed from its text: no Value tree per message (perf: glibc malloc was half the
/// collector's CPU). `data` is parsed by topic.
#[derive(Deserialize)]
struct Pub<'a> {
    topic: &'a str,
    #[serde(default)] ts: i64,
    #[serde(borrow)] data: &'a RawValue,
}

/// A market frame before its data is read: the topic (off the front, where Bybit puts it) and the whole text, which
/// each topic's branch parses once into `Typed` with its own data type (perf: `Pub`'s RawValue scanned the data before
/// the data was parsed: every frame twice).
struct Raw<'a> { topic: &'a str, text: &'a str }

#[derive(Deserialize)]
struct Typed<'a, T> { #[serde(default)] ts: i64, #[serde(default, borrow, rename = "type")] kind: &'a str, data: T }

/// The frame's topic, None when it has none (acks, pongs, replies); an escaped or reordered topic is read by serde
fn split_pub(t: &str) -> Option<Raw<'_>> {
    if let Some((topic, _)) = t.strip_prefix(r#"{"topic":""#).and_then(|r| r.split_once('"')) && !topic.contains('\\') {
        return Some(Raw { topic, text: t })
    }
    #[derive(Deserialize)]
    struct Topic<'a> { #[serde(borrow)] topic: &'a str }
    serde_json::from_str::<Topic>(t).ok().map(|x| Raw { topic: x.topic, text: t })
}

/// the frame as one topic's `Typed`, or None after logging (rate-limited)
fn typed<'a, T: Deserialize<'a>>(m: &Raw<'a>) -> Option<Typed<'a, T>> {
    serde_json::from_str(m.text).map_err(|err| bad(format_args!("{}: {err}", m.topic), m.text)).ok()
}

/// publicTrade and allLiquidation rows share their field names
#[derive(Deserialize)]
struct Fill<'a> { #[serde(rename = "T")] t: Option<i64>, p: &'a str, v: &'a str, #[serde(rename = "S")] s: &'a str }

#[derive(Deserialize)]
struct Ob<'a> { #[serde(borrow, default)] b: Vec<(&'a str, &'a str)>, #[serde(borrow, default)] a: Vec<(&'a str, &'a str)>, #[serde(default)] u: i64 }

/// linear tickers: a snapshot, then deltas carrying only the changed fields (present = changed)
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TickerMsg<'a> {
    #[serde(borrow)] mark_price: Option<&'a RawValue>,
    #[serde(borrow)] index_price: Option<&'a RawValue>,
    #[serde(borrow)] funding_rate: Option<&'a RawValue>,
    #[serde(borrow)] next_funding_time: Option<&'a RawValue>,
    #[serde(borrow)] funding_interval_hour: Option<&'a RawValue>,
    #[serde(borrow)] single_open_interest: Option<&'a RawValue>,
    #[serde(borrow)] single_open_interest_value: Option<&'a RawValue>,
    // A29: the 24 h fields (prevPrice24h = the price 24 h ago; turnover24h in quote)
    #[serde(borrow)] last_price: Option<&'a RawValue>,
    #[serde(borrow)] prev_price24h: Option<&'a RawValue>,
    #[serde(borrow)] high_price24h: Option<&'a RawValue>,
    #[serde(borrow)] low_price24h: Option<&'a RawValue>,
    #[serde(borrow)] volume24h: Option<&'a RawValue>,
    #[serde(borrow)] turnover24h: Option<&'a RawValue>,
}

/// The merged ticker state; NaN = not sent yet or not a number
#[derive(Clone, Copy)]
struct Ticker { mark: f64, index: f64, funding: f64, next: f64, hours: f64, oi: f64, oi_usd: f64, last: f64, open: f64, high: f64, low: f64, vol: f64, turnover: f64 }
impl Default for Ticker { fn default() -> Self { Ticker { mark: f64::NAN, index: f64::NAN, funding: f64::NAN, next: f64::NAN, hours: f64::NAN, oi: f64::NAN, oi_usd: f64::NAN,
    last: f64::NAN, open: f64::NAN, high: f64::NAN, low: f64::NAN, vol: f64::NAN, turnover: f64::NAN } } }

fn fl(s: &str) -> f64 { s.parse().unwrap_or(f64::NAN) }
/// a number or a numeric string
fn raw(r: &RawValue) -> f64 { fl(r.get().trim_matches('"')) }
fn fin(x: f64) -> Option<f64> { x.is_finite().then_some(x) }
fn lv(v: &[(&str, &str)]) -> Vec<(f64, f64)> { v.iter().map(|(p, q)| (fl(p), fl(q))).collect() }

/// spot and linear: trades, books, top of book, ticker state (perp), liquidations.
/// false = book sequence gap: the caller resubscribes the book (per-base: drops the session).
fn on_market(e: &Emit, s: &mut SymState, t: &str) -> bool {
    // acks, pongs and replies carry no topic: not a market frame
    match split_pub(t) { Some(m) => on_pub(e, s, &m), None => true }
}

static ODD: crate::ex::Odd = crate::ex::Odd::new();
fn bad(err: impl std::fmt::Display, t: &str) { ODD.log("bybit", format_args!("{err}: {}", crate::ex::head(t, 300))) }
/// `data` of one topic, or None after logging (rate-limited)
fn data<'a, T: Deserialize<'a>>(m: &Pub<'a>) -> Option<T> {
    serde_json::from_str(m.data.get()).map_err(|err| bad(format_args!("{}: {err}", m.topic), m.data.get())).ok()
}

fn on_pub(e: &Emit, s: &mut SymState, m: &Raw) -> bool {
    let topic = m.topic;
    if topic.starts_with("publicTrade.") {
        let Some(p) = typed::<Vec<Fill>>(m) else { return true };
        for t in p.data {
            e.send_arc(&s.sym, t.t.unwrap_or(p.ts), Event::Trade { px: fl(t.p), qty: fl(t.v), side: if t.s == "Sell" { Side::Sell } else { Side::Buy } });
        }
    } else if topic.starts_with("orderbook.1.") {
        let Some(Typed { ts, data: o, .. }) = typed::<Ob>(m) else { return true };
        let (b, a) = (o.b.first().copied().unwrap_or(("", "")), o.a.first().copied().unwrap_or(("", "")));
        e.send_arc(&s.sym, ts, Event::Bbo { bid: fl(b.0), bid_qty: fl(b.1), ask: fl(a.0), ask_qty: fl(a.1) });
    } else if topic.starts_with("orderbook.") {
        let Some(Typed { ts, kind, data: o }) = typed::<Ob>(m) else { return true };
        let snapshot = kind == "snapshot";
        // after a resubscribe request the old deltas still in flight are ignored until the new snapshot
        if s.resync && !snapshot { return true }
        if !snapshot && (s.book_u == 0 || o.u != s.book_u + 1) { s.book_u = 0; return false; }
        if snapshot { s.resync = false }
        s.book_u = o.u;
        let (bids, asks) = (lv(&o.b), lv(&o.a));
        // tier A (orderbook.1000, 200-300 ms) has the real-time orderbook.1 for its bbo; the tail's comes from its book
        let bbo = if topic.starts_with("orderbook.1000.") { None } else { s.l2.as_mut().and_then(|l2| l2.apply(snapshot, &bids, &asks)) };
        e.send_arc(&s.sym, ts, Event::Book { snapshot, bids, asks });
        if let Some(bbo) = bbo { e.send_arc(&s.sym, ts, bbo) }
    } else if topic.starts_with("tickers.") {
        let Some(Typed { ts, kind, data: d }) = typed::<TickerMsg>(m) else { return true };
        if kind == "snapshot" { s.ticker = Ticker::default(); }
        let t = &mut s.ticker;
        for (f, x) in [(&mut t.mark, d.mark_price), (&mut t.index, d.index_price), (&mut t.funding, d.funding_rate), (&mut t.next, d.next_funding_time),
            (&mut t.hours, d.funding_interval_hour), (&mut t.oi, d.single_open_interest), (&mut t.oi_usd, d.single_open_interest_value),
            (&mut t.last, d.last_price), (&mut t.open, d.prev_price24h), (&mut t.high, d.high_price24h), (&mut t.low, d.low_price24h), (&mut t.vol, d.volume24h), (&mut t.turnover, d.turnover24h)] {
            if let Some(r) = x { *f = raw(r) }
        }
        let t = s.ticker;
        // A29: the venue's own 24 h ticker, on the ticks that moved one of its fields (the collector keeps the latest)
        if d.last_price.is_some() || d.volume24h.is_some() || d.turnover24h.is_some() || d.prev_price24h.is_some() {
            e.send_arc(&s.sym, ts, Event::Ticker { last: t.last, open24h: t.open, high: t.high, low: t.low, vol: t.vol, quote_vol: t.turnover });
        }
        if d.mark_price.is_some() || d.index_price.is_some() || d.funding_rate.is_some() || d.next_funding_time.is_some() || d.funding_interval_hour.is_some() {
            // fundingRate is per interval; the ticker itself carries the live per-symbol interval
            // (fundingIntervalHour, same value as instruments-info fundingInterval / 60), so no REST call is needed
            let hours = fin(t.hours).filter(|h| *h > 0.0);
            e.send_arc(&s.sym, ts, Event::Mark { mark: t.mark, index: fin(t.index), funding: fin(t.funding).zip(hours).map(|(r, h)| r / h),
                next_funding_ms: fin(t.next).map(|x| x as i64) });
        }
        // `openInterest` counts both sides; `singleOpenInterest` is one side, the convention used by
        // Binance/OKX/CME and by every other connector, so cross-venue sums stay comparable.
        if d.single_open_interest.is_some() || d.single_open_interest_value.is_some() {
            e.send_arc(&s.sym, ts, Event::OpenInterest { oi: t.oi, oi_usd: fin(t.oi_usd) });
        }
    } else if topic.starts_with("allLiquidation.") {
        // S is the liquidated position's side: Buy = a long was liquidated, so the order sells
        let Some(p) = typed::<Vec<Fill>>(m) else { return true };
        for l in p.data {
            let side = if l.s == "Buy" { Side::Sell } else { Side::Buy };
            e.send_arc(&s.sym, l.t.unwrap_or(p.ts), Event::Liquidation { px: fl(l.p), qty: fl(l.v), side });
        }
    }
    true
}

async fn poll_ls(e: Emit, sym: String) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("{API}/market/account-ratio?category=linear&symbol={sym}&period=5min&limit=1")).await?;
    let r = &v["result"]["list"][0];
    let (buy, sell) = (num(&r["buyRatio"]), num(&r["sellRatio"]));
    if buy.is_finite() && sell > 0.0 {
        e.send(&sym, num(&r["timestamp"]) as i64, Event::LongShort { kind: LsKind::Accounts, ratio: buy / sell, long_pct: Some(buy) });
    }
    Ok(())
}

/// public, no key: hourly borrow rates per coin for the "No VIP" tier
async fn poll_borrow(e: Emit, sym: String, assets: [String; 2]) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("{API}/spot-margin-trade/data")).await?;
    let tiers = v["result"]["vipCoinList"].as_array().cloned().unwrap_or_default();
    let tier = tiers.iter().find(|t| t["vipLevel"] == "No VIP").or(tiers.first());
    for c in tier.and_then(|t| t["list"].as_array()).into_iter().flatten() {
        let asset = c["currency"].as_str().unwrap_or("");
        if let (true, Some(h)) = (assets.iter().any(|a| a == asset), opt_num(&c["hourlyBorrowRate"])) {
            e.send(&sym, 0, Event::BorrowRate { asset: asset.into(), apr: h * 24.0 * 365.0 });
        }
    }
    Ok(())
}

/// aborts the per-chunk ticker connections when the chain task is dropped or the chain changes
struct Tasks(Vec<JoinHandle<()>>);
impl Drop for Tasks { fn drop(&mut self) { self.0.iter().for_each(|t| t.abort()); } }

/// Polls the instrument list, emits OptionInfo, and (re)subscribes tickers for every trading option (not when
/// `stats_only`: `option_stats` polls the tickers over REST).
async fn option_chain(e: Emit, base: String, stats_only: bool) {
    let mut live: Vec<String> = vec![];
    let mut _tasks = Tasks(vec![]);
    loop {
        match option_instruments(&base).await {
            Ok(list) => {
                let mut syms = vec![];
                for o in list.iter().filter(|o| o["status"] == "Trading") {
                    let s = o["symbol"].as_str().unwrap_or("");
                    // symbol: BTC-25DEC26-105000-P-USDT
                    e.send(s, 0, Event::OptionInfo { underlying: base.clone(), expiry_ms: num(&o["deliveryTime"]) as i64,
                        strike: s.split('-').nth(2).and_then(|x| x.parse().ok()).unwrap_or(f64::NAN), call: o["optionsType"] == "Call" });
                    syms.push(s.to_string());
                }
                syms.sort();
                if !stats_only && syms != live && !syms.is_empty() {
                    // ponytail: any listing change reconnects all ticker sockets; diff subscribe/unsubscribe if churn hurts
                    _tasks = Tasks(syms.chunks(400).enumerate().map(|(i, c)| {
                        let e = e.clone();
                        let args = c.iter().map(|s| format!("tickers.{s}")).collect();
                        let mut fwd = HashMap::new();
                        tokio::spawn(session(format!("bybit option tickers {i}"), format!("{WS}/option"), args, move |t| on_option_text(t, |m| on_option(&e, m, &mut fwd))))
                    }).collect());
                    live = syms;
                }
            }
            Err(err) => eprintln!("[bybit optinfo] {err:#}"),
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

async fn option_instruments(base: &str) -> anyhow::Result<Vec<Value>> { instrument_pages(&format!("category=option&baseCoin={base}")).await }

/// cursor-paged instruments-info for `query` ("category=linear", "category=option&baseCoin=BTC", ...)
async fn instrument_pages(query: &str) -> anyhow::Result<Vec<Value>> {
    let (mut out, mut cursor) = (vec![], String::new());
    loop {
        let v = ws::get_json_w(&format!("{API}/market/instruments-info?{query}&limit=1000&cursor={cursor}"), 1).await?;
        let r = &v["result"];
        let page = r["list"].as_array().cloned().unwrap_or_default();
        if page.is_empty() && out.is_empty() { anyhow::bail!("no instruments for {query}: {}", v["retMsg"]) }
        let done = page.is_empty();
        out.extend(page);
        cursor = r["nextPageCursor"].as_str().unwrap_or("").to_string();
        if done || cursor.is_empty() { return Ok(out) }
    }
}

/// Bybit option ticker (full snapshot every push): every number is a string; absent or empty = NaN, as `num` read it
#[derive(Deserialize)]
struct OptTicker<'a> {
    #[serde(borrow, default)] symbol: &'a str,
    #[serde(borrow, default, rename = "markPrice")] mark_price: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "indexPrice")] index_price: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "underlyingPrice")] underlying_price: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "markPriceIv")] mark_iv: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "bidIv")] bid_iv: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "askIv")] ask_iv: Option<&'a RawValue>,
    #[serde(borrow, default)] delta: Option<&'a RawValue>,
    #[serde(borrow, default)] gamma: Option<&'a RawValue>,
    #[serde(borrow, default)] vega: Option<&'a RawValue>,
    #[serde(borrow, default)] theta: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "bidPrice")] bid_price: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "askPrice")] ask_price: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "bidSize")] bid_size: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "askSize")] ask_size: Option<&'a RawValue>,
}

/// An option publicTrade row (`Fill` plus the symbol)
#[derive(Deserialize)]
struct OptFill<'a> {
    #[serde(borrow, default)] s: &'a str, #[serde(rename = "T")] t: Option<i64>,
    #[serde(borrow, default)] p: Option<&'a RawValue>, #[serde(borrow, default)] v: Option<&'a RawValue>, #[serde(borrow, default, rename = "S")] side: &'a str,
}

/// `num` of an optional raw field: NaN when absent
fn rnum(r: Option<&RawValue>) -> f64 { r.map_or(f64::NAN, raw) }

/// `fwd`: last Forward sent per symbol, so it is only emitted on change
fn on_option(e: &Emit, m: &Pub, fwd: &mut HashMap<Arc<str>, f64>) -> bool {
    let (topic, ts) = (m.topic, m.ts);
    if topic.starts_with("tickers.") {
        // option tickers are full snapshots every push
        let Some(d) = data::<OptTicker>(m) else { return true };
        let s: Arc<str> = d.symbol.into();
        e.send_arc(&s, ts, Event::Mark { mark: rnum(d.mark_price), index: fin(rnum(d.index_price)), funding: None, next_funding_ms: None });
        // underlyingPrice = per-expiry forward (USD)
        if let Some(px) = fin(rnum(d.underlying_price)).filter(|p| *p > 0.0) {
            if fwd.insert(s.clone(), px) != Some(px) { e.send_arc(&s, ts, Event::Forward { px }); }
        }
        // IV is "0" when that side has no quote
        let iv = |v: Option<&RawValue>| fin(rnum(v)).filter(|x| *x > 1e-4);
        e.send_arc(&s, ts, Event::Greeks { mark_iv: rnum(d.mark_iv), bid_iv: iv(d.bid_iv), ask_iv: iv(d.ask_iv),
            delta: rnum(d.delta), gamma: rnum(d.gamma), vega: rnum(d.vega), theta: rnum(d.theta) });
        let (bid, ask) = (rnum(d.bid_price), rnum(d.ask_price));
        if bid > 0.0 || ask > 0.0 {
            e.send_arc(&s, ts, Event::Bbo { bid, bid_qty: rnum(d.bid_size), ask, ask_qty: rnum(d.ask_size) });
        }
    } else if topic.starts_with("publicTrade.") {
        for t in data::<Vec<OptFill>>(m).unwrap_or_default() {
            e.send(t.s, t.t.unwrap_or(ts), Event::Trade { px: rnum(t.p), qty: rnum(t.v), side: if t.side == "Sell" { Side::Sell } else { Side::Buy } });
        }
    }
    true
}

/// Recent 1m REST history for the chart; see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// Last `bars` `tf`-minute candles (forming one included) plus, for perps, OI / long-short over
/// the same window and settled funding. Bybit candles have no taker split and there is no public
/// taker-volume history, so `taker` stays empty. Perp extras are best effort: a failing endpoint
/// is logged and left empty.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    if ![1, 5, 15, 60, 240].contains(&tf) { anyhow::bail!("unsupported timeframe {tf}m") }
    let step = tf as i64 * 60_000;
    let (start, end) = window_tf_until(tf, bars, until);
    // upper bound of every request: the window's last candle for an older page, else now
    let now = until.map_or_else(now_ms, |_| end + step - 1);
    let cat = match sub.market {
        Market::Option => return Ok(History::default()),
        Market::Spot | Market::Margin => "spot",
        Market::Perp => "linear",
    };
    // interval is the tf in minutes; linear volume is already in base coin
    let klines = async {
        let urls = pages(start, now, step, 1000).into_iter()
            .map(|(s, e)| format!("{API}/market/kline?category={cat}&symbol={sym}&interval={tf}&start={s}&end={e}&limit=1000")).collect();
        let k = rows(urls).await?.iter().map(|r| Kline {
            t: num(&r[0]) as i64, o: num(&r[1]), h: num(&r[2]), l: num(&r[3]), c: num(&r[4]), vol: num(&r[5]), buy: None,
        }).filter(|x| x.h > 0.0).collect(); // all-zero rows are missing data
        anyhow::Ok(continuous_tf(k, end, bars, tf))
    };
    if sub.market != Market::Perp { return Ok(History { klines: klines.await?, ..Default::default() }) }

    // OI and account-ratio periods: 5min 15min 30min 1h 4h 1d; history reaches back well past 1000 4h bars
    let (pm, period) = [(5, "5min"), (15, "15min"), (60, "1h"), (240, "4h")].into_iter().filter(|p| p.0 <= tf).last().unwrap_or((5, "5min"));
    let ps = pm as i64 * 60_000;
    let start_p = start / ps * ps;
    let ts = |r: &Value| num(&r["timestamp"]) as i64;
    let oi = async {
        // singleOpenInterest (one side, base coin), the same field the live ticker emits
        let urls = pages(start_p, now, ps, 200).into_iter()
            .map(|(s, e)| format!("{API}/market/open-interest?category=linear&symbol={sym}&intervalTime={period}&startTime={s}&endTime={e}&limit=200")).collect();
        series(rows(urls).await?.iter().map(|r| (ts(r), num(&r["singleOpenInterest"]))))
    };
    let long_short = async {
        let urls = pages(start_p, now, ps, 500).into_iter()
            .map(|(s, e)| format!("{API}/market/account-ratio?category=linear&symbol={sym}&period={period}&startTime={s}&endTime={e}&limit=500")).collect();
        series(rows(urls).await?.iter().map(|r| (ts(r), num(&r["buyRatio"]) / num(&r["sellRatio"]))))
    };
    let funding = async {
        // rates are per interval; the ticker's fundingIntervalHour is the live connector's interval source.
        // Start one max interval (8h) early so the settlement covering the window start is included.
        // ponytail: every rate is divided by the CURRENT interval
        let t = rows(vec![format!("{API}/market/tickers?category=linear&symbol={sym}")]).await?;
        let Some(h) = t.first().and_then(|t| opt_num(&t["fundingIntervalHour"])).filter(|h| *h > 0.0) else { anyhow::bail!("no fundingIntervalHour") };
        // 200 rows per request, newest first within [startTime, endTime]
        let urls = pages(start - 8 * 3_600_000, now, h as i64 * 3_600_000, 200).into_iter()
            .map(|(s, e)| format!("{API}/market/funding/history?category=linear&symbol={sym}&startTime={s}&endTime={e}&limit=200")).collect();
        series(rows(urls).await?.iter().map(|r| (num(&r["fundingRateTimestamp"]) as i64, num(&r["fundingRate"]) / h)))
    };
    let (klines, oi, funding, long_short) = tokio::join!(klines, oi, funding, long_short);
    let opt = |name: &str, r: anyhow::Result<Vec<(i64, f64)>>| r.unwrap_or_else(|e| { eprintln!("[bybit history {name}] {e:#}"); vec![] });
    // zero OI / ratio rows are missing data
    let pos = |v: Vec<(i64, f64)>| v.into_iter().filter(|x| x.1 > 0.0).collect();
    Ok(History { klines: klines?, oi: pos(opt("oi", oi)), funding: opt("funding", funding), long_short: pos(opt("ls", long_short)), taker: vec![], ..Default::default() })
}

/// [start, end] split into inclusive windows of at most `n` steps of `step` ms
fn pages(start: i64, end: i64, step: i64, n: i64) -> Vec<(i64, i64)> {
    (start..=end).step_by((step * n) as usize).map(|s| (s, (s + step * (n - 1)).min(end))).collect()
}

/// GETs all urls concurrently (queued under the host's REST meter) and concatenates their `result.list` arrays
async fn rows(urls: Vec<String>) -> anyhow::Result<Vec<Value>> {
    let pages = futures_util::future::try_join_all(urls.iter().map(|u| ws::get_json_w(u, 1))).await?;
    let mut out = vec![];
    for mut p in pages {
        if p["retCode"] != 0 { anyhow::bail!("bybit: {} {}", p["retCode"], p["retMsg"]) }
        if let Value::Array(a) = p["result"]["list"].take() { out.extend(a) }
    }
    Ok(out)
}

/// ascending, deduplicated by time, NaN rows dropped
fn series(it: impl Iterator<Item = (i64, f64)>) -> anyhow::Result<Vec<(i64, f64)>> {
    let mut v: Vec<_> = it.filter(|(t, x)| *t > 0 && x.is_finite()).collect();
    v.sort_by_key(|x| x.0);
    v.dedup_by_key(|x| x.0);
    Ok(v)
}

// ---- full market (ex::instruments / ex::spawn_all) ----

use std::sync::atomic::{AtomicBool, Ordering};

/// subscribe `args` characters per connection (design 3.1; Bybit accepts ~21k, stay below)
const MAX_CHARS: usize = 15_000;
/// topics per connection (design 3.1)
const MAX_TOPICS: usize = 600;
const SPOT_KINDS: &[&str] = &["trade", "book", "bbo"];
const LINEAR_KINDS: &[&str] = &["trade", "book", "bbo", "mark", "oi", "liq"];

/// Trading instruments of one market, all quotes. Option: per-base path only (instruments-info needs a baseCoin).
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    let query = match market {
        Market::Spot | Market::Margin => "category=spot",
        Market::Perp => "category=linear",
        Market::Option => return Ok(vec![]),
    };
    Ok(instrument_pages(query).await?.iter().filter_map(|r| instrument(market, r)).collect())
}

/// Trading rows only; linear: perpetuals only (dated futures have no funding). The base comes from `baseCoin`,
/// never from stripping a quote (USDC perps are `BTCPERP`).
fn instrument(market: Market, r: &Value) -> Option<Instrument> {
    if r["status"] != "Trading" { return None }
    let perp = market == Market::Perp;
    if perp && r["contractType"] != "LinearPerpetual" { return None }
    Some(Instrument {
        symbol: r["symbol"].as_str()?.into(),
        base: { let b = r["baseCoin"].as_str()?; if perp { alias::unified_base(Exchange::Bybit, b) } else { b.into() } }, // the alias table is perp-only
        quote: r["quoteCoin"].as_str()?.into(),
        ct_val: 1.0, // Bybit sizes are base coin
        funding_hours: opt_num(&r["fundingInterval"]).filter(|_| perp).map(|m| (m / 60.0).round() as u32).filter(|h| *h > 0),
        listed_ms: opt_num(&r["launchTime"]).filter(|_| perp).map(|t| t as i64),
    })
}

/// topics of one symbol; tier A books are orderbook.1000 plus the real-time orderbook.1 (its bbo: the 1000-level book
/// pushes every 200-300 ms), the tail orderbook.200 (100 ms; its bbo is derived from it, A31)
fn topics(market: Market, sym: &str, tier_a: bool) -> Vec<String> {
    let book = if tier_a { "orderbook.1000" } else { "orderbook.200" };
    let mut t = vec![format!("publicTrade.{sym}"), format!("{book}.{sym}")];
    if tier_a { t.push(format!("orderbook.1.{sym}")) }
    if market == Market::Perp { t.extend([format!("tickers.{sym}"), format!("allLiquidation.{sym}")]) }
    t
}

/// characters the topics take inside a subscribe `args` array (quotes and comma included)
fn arg_chars(topics: &[String]) -> usize { topics.iter().map(|t| t.len() + 3).sum() }

/// cost at the largest book (orderbook.1000), so a tier change never overflows a connection
fn sym_cost(market: Market, sym: &str) -> usize { arg_chars(&topics(market, sym, true)) }

/// room for one more symbol (`chars`, `n` = what the connection holds now)
fn fits(market: Market, chars: usize, n: usize, cost: usize) -> bool {
    chars + cost <= MAX_CHARS && (n + 1) * topics(market, "", true).len() <= MAX_TOPICS
}

/// instruments in order, cut into connections
fn pack(market: Market, syms: &[Arc<str>]) -> Vec<Vec<Arc<str>>> {
    let mut out: Vec<(usize, Vec<Arc<str>>)> = vec![];
    for s in syms {
        let cost = sym_cost(market, s);
        match out.last_mut().filter(|(c, v)| fits(market, *c, v.len(), cost)) {
            Some((c, v)) => { *c += cost; v.push(s.clone()) }
            None => out.push((cost, vec![s.clone()])),
        }
    }
    out.into_iter().map(|(_, v)| v).collect()
}

/// Bybit rejects a whole subscribe message when one arg is bad: keep messages small (spot allows 10 args)
fn arg_chunk(market: Market) -> usize { if market == Market::Spot { 10 } else { 100 } }

fn sub_msgs(market: Market, syms: &[Arc<str>], tier_a: &HashSet<Arc<str>>) -> Vec<String> {
    let args: Vec<String> = syms.iter().flat_map(|s| topics(market, s, tier_a.contains(s))).collect();
    args.chunks(arg_chunk(market)).map(sub_msg).collect()
}

/// `req_id` echoes in the reply, so a rejected message hands back its own args (see `on_reject`)
fn sub_msg(args: &[String]) -> String { serde_json::json!({"op": "subscribe", "args": args, "req_id": args.join(",")}).to_string() }

/// Bybit fails a whole subscribe message when one arg is bad ("handler not found" = the symbol is gone, "already subscribed" =
/// a duplicate), `topic:` names the first. Returns the message's other args to resend, minus the named arg (a gone symbol: minus
/// all its args) and the gone symbol so a reconnect rebuilds a clean message. None when the reply is no rejected subscribe.
fn on_reject(v: &Value) -> Option<(Option<String>, Vec<String>)> {
    if v["success"] != false || v["op"] != "subscribe" { return None }
    let topic = v["ret_msg"].as_str()?.split("topic:").nth(1)?.trim();
    let sym = topic.rsplit('.').next()?;
    let gone = v["ret_msg"].as_str()?.contains("handler not found").then(|| sym.to_string());
    let rest = v["req_id"].as_str()?.split(',').filter(|a| if gone.is_some() { a.rsplit('.').next() != Some(sym) } else { *a != topic }).map(String::from).collect();
    Some((gone, rest))
}

type SymList = Arc<std::sync::Mutex<Vec<Arc<str>>>>;
struct Conn { name: Arc<str>, kinds: &'static [&'static str], chars: usize, up: Arc<AtomicBool>, syms: SymList, dyn_tx: tokio::sync::mpsc::UnboundedSender<String> }

/// Adds one symbol to a live connection: the list first (a reconnect drains the channel and re-reads the list), then
/// its subscribe messages, then an Up with the connection's whole list (A2) so the symbol's coverage starts now. Down sockets skip the
/// Up: the reconnect subscribes the list and reports it.
fn append(market: Market, c: &mut Conn, sym: Arc<str>, tier_a: &TierA, conn_tx: &ConnTx) {
    c.chars += sym_cost(market, &sym);
    c.syms.lock().unwrap().push(sym.clone());
    for m in sub_msgs(market, std::slice::from_ref(&sym), &tier_a.read().unwrap()) { let _ = c.dyn_tx.send(m); }
    if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.syms.lock().unwrap().clone().into(), kinds: c.kinds, recv: now_ms() }); }
}

/// One symbol out of its connection (A22): out of the list first (a reconnect re-reads it), unsubscribed from both
/// tiers' topics, then the connection's Up without it so its coverage ends now.
fn drop_symbol(market: Market, conns: &mut [Conn], sym: &Arc<str>, conn_tx: &ConnTx) {
    let Some(c) = conns.iter_mut().find(|c| c.syms.lock().unwrap().contains(sym)) else { return };
    c.syms.lock().unwrap().retain(|s| s != sym);
    c.chars = c.chars.saturating_sub(sym_cost(market, sym));
    let mut args = topics(market, sym, true);
    args.extend(topics(market, sym, false).into_iter().filter(|t| !args.contains(t)).collect::<Vec<_>>());
    for chunk in args.chunks(arg_chunk(market)) { let _ = c.dyn_tx.send(serde_json::json!({"op": "unsubscribe", "args": chunk}).to_string()); }
    if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.syms.lock().unwrap().clone().into(), kinds: c.kinds, recv: now_ms() }); }
}

/// One paced, multiplexed public connection. `syms` is its source of truth (read by `dynamic.current` at every
/// (re)connect, tier A re-read there too); additions push to it and send on `dyn_tx` (A3).
fn open(market: Market, i: usize, syms: Vec<Arc<str>>, tier_a: TierA, e: Emit, conn_tx: ConnTx) -> (Conn, JoinHandle<()>) {
    let (kind, kinds) = if market == Market::Perp { ("linear", LINEAR_KINDS) } else { ("spot", SPOT_KINDS) };
    let name: Arc<str> = format!("bybit {kind} {i}").into();
    let chars = syms.iter().map(|s| sym_cost(market, s)).sum();
    let mut st: HashMap<Arc<str>, SymState> = syms.iter().map(|s| (s.clone(), SymState::derived(s.clone()))).collect();
    let syms: SymList = Arc::new(std::sync::Mutex::new(syms));
    let (dyn_tx, dyn_rx) = tokio::sync::mpsc::unbounded_channel();
    let (state_tx, mut state_rx) = tokio::sync::mpsc::unbounded_channel();
    let (list, n, up_flag) = (syms.clone(), name.clone(), Arc::new(AtomicBool::new(false)));
    let up_set = up_flag.clone();
    tokio::spawn(async move {
        while let Some(up) = state_rx.recv().await {
            up_set.store(up, Ordering::Relaxed);
            let (name, recv) = (n.clone(), now_ms());
            let _ = conn_tx.send(if up { ConnEvent::Up { name, symbols: list.lock().unwrap().clone().into(), kinds, recv } } else { ConnEvent::Down { name, recv } });
        }
    });
    let current = { let (l, t) = (syms.clone(), tier_a.clone()); move || sub_msgs(market, &l.lock().unwrap(), &t.read().unwrap()) };
    let spec = Spec::new(&*name, format!("{WS}/{kind}")).ping(Duration::from_secs(20), r#"{"op":"ping"}"#)
        .paced().send_gap(Duration::from_millis(250)).dynamic(current, dyn_rx).state(state_tx);
    let (list, tx, label) = (syms.clone(), dyn_tx.clone(), name.clone());
    let task = tokio::spawn(ws::run(spec, move |f| {
        let Frame::Text(t) = f else { return };
        // market frames typed by topic; the rare replies as a Value tree
        if let Some(m) = split_pub(t) { return on_frame(&e, &mut st, &list, &m, &tx) }
        let Ok(v) = serde_json::from_str::<Value>(t) else { return };
        if v["success"] == false { eprintln!("[{label}] {}", &t[..t.len().min(300)]) }
        if let Some((gone, rest)) = on_reject(&v) {
            // a delisted symbol leaves the list (a reconnect would rebuild the poisoned message) and the others in its message go out again
            if let Some(g) = gone { list.lock().unwrap().retain(|s| **s != *g); st.remove(g.as_str()); }
            if !rest.is_empty() { let _ = tx.send(sub_msg(&rest)); }
        }
    }));
    (Conn { name, kinds, chars, up: up_flag, syms, dyn_tx }, task)
}

/// Routes one frame to its symbol's state. A book `u` gap resubscribes that one book topic (A4): the socket stays up
/// and Bybit answers the subscribe with a fresh snapshot.
/// ponytail: ConnEvent::Gap is never sent (Tx is unbounded, a send cannot fail); a topic of an unknown symbol is dropped silently.
fn on_frame(e: &Emit, st: &mut HashMap<Arc<str>, SymState>, syms: &std::sync::Mutex<Vec<Arc<str>>>, v: &Raw, dyn_tx: &tokio::sync::mpsc::UnboundedSender<String>) {
    let topic = v.topic;
    let sym = topic.rsplit('.').next().unwrap_or("");
    if !st.contains_key(sym) {
        // first frame of a symbol added after open
        let Some(a) = syms.lock().unwrap().iter().find(|s| &***s == sym).cloned() else { return };
        st.insert(a.clone(), SymState::derived(a));
    }
    let s = st.get_mut(sym).unwrap();
    if !on_pub(e, s, v) {
        eprintln!("[bybit] book sequence gap, resubscribing {topic}");
        // ponytail: if Bybit rejects the resubscribe the book stays frozen until the socket reconnects (no retry timer; the section 9 stale rule is the net)
        s.resync = true;
        for op in ["unsubscribe", "subscribe"] { let _ = dyn_tx.send(serde_json::json!({"op": op, "args": [topic]}).to_string()); }
    }
}

pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    // Margin shares the spot book; options stay on the per-base path
    if matches!(market, Market::Margin | Market::Option) { return Handle::empty() }
    let e = Emit { ex: Exchange::Bybit, market, tx };
    let mut seen = HashSet::new(); // a duplicate arg fails its whole subscribe message
    let syms: Vec<Arc<str>> = universe.into_iter().map(|i| i.symbol).filter(|s| seen.insert(s.clone())).collect();
    let (mut conns, mut tasks) = (vec![], vec![]);
    for (i, c) in pack(market, &syms).into_iter().enumerate() {
        let (conn, task) = open(market, i, c, tier_a.clone(), e.clone(), conn_tx.clone());
        conns.push(conn);
        tasks.push(task);
    }
    let (add, mut add_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<Instrument>>();
    let (remove, mut rm_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<Arc<str>>>();
    // ponytail: connections opened by an addition are detached from Handle.tasks (the server never aborts them; the probe never adds)
    tasks.push(tokio::spawn(async move {
        loop {
            // a queued removal goes first: remove + add of one symbol is a re-subscribe (A22)
            let new = tokio::select! {
                biased;
                Some(gone) = rm_rx.recv() => { for s in gone { drop_symbol(market, &mut conns, &s, &conn_tx) } continue }
                Some(new) = add_rx.recv() => new,
                else => break,
            };
            for ins in new {
                if conns.iter().any(|c| c.syms.lock().unwrap().contains(&ins.symbol)) { continue }
                let cost = sym_cost(market, &ins.symbol);
                if let Some(c) = conns.last_mut().filter(|c| fits(market, c.chars, c.syms.lock().unwrap().len(), cost)) {
                    append(market, c, ins.symbol, &tier_a, &conn_tx);
                } else {
                    conns.push(open(market, conns.len(), vec![ins.symbol], tier_a.clone(), e.clone(), conn_tx.clone()).0);
                }
            }
        }
    }));
    Handle { add, remove: Some(remove), tasks }
}

/// Linear dated futures (BTCUSDT-06NOV26, BTC-26DEC26 for USDC) from the all-symbol tickers, their deliveryTime.
pub async fn futures() -> anyhow::Result<Vec<Dated>> { Ok(futures_of(&ws::get_json_w(&format!("{API}/market/tickers?category=linear"), 1).await?)) }

fn futures_of(v: &Value) -> Vec<Dated> {
    v["result"]["list"].as_array().into_iter().flatten().filter_map(|x| {
        let expiry_ms = x["deliveryTime"].as_str()?.parse::<i64>().ok().filter(|t| *t > 0)?;
        let sym = x["symbol"].as_str()?;
        let head = sym.split('-').next()?;
        let base = head.strip_suffix("USDT").unwrap_or(head);
        Some(Dated { ex: Exchange::Bybit, base: alias::unified_base(Exchange::Bybit, base), symbol: sym.into(), expiry_ms, mark: opt_num(&x["markPrice"])? })
    }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn futures_from_tickers() {
        let v = serde_json::json!({"result": {"list": [{"symbol": "BTCUSDT-06NOV26", "markPrice": "81763.0", "deliveryTime": "1793952000000"},
            {"symbol": "BTCUSDT", "markPrice": "81700", "deliveryTime": "0"}, {"symbol": "ETH-26DEC26", "markPrice": "2400", "deliveryTime": "1798272000000"}]}});
        let f = super::futures_of(&v);
        assert_eq!(f.iter().map(|d| (d.base.as_str(), d.expiry_ms)).collect::<Vec<_>>(), [("BTC", 1793952000000), ("ETH", 1798272000000)]);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn instrument_rows_filter_and_map_fields() {
        let perp = json!({"symbol": "BTCUSDT", "baseCoin": "BTC", "quoteCoin": "USDT", "status": "Trading", "contractType": "LinearPerpetual",
            "fundingInterval": 240, "launchTime": "1758175736000"});
        let i = instrument(Market::Perp, &perp).unwrap();
        assert_eq!((&*i.symbol, i.base.as_str(), i.quote.as_str(), i.ct_val, i.funding_hours, i.listed_ms), ("BTCUSDT", "BTC", "USDT", 1.0, Some(4), Some(1758175736000)));
        let usdc = json!({"symbol": "BTCPERP", "baseCoin": "BTC", "quoteCoin": "USDC", "status": "Trading", "contractType": "LinearPerpetual", "fundingInterval": 480});
        let i = instrument(Market::Perp, &usdc).unwrap();
        assert_eq!((i.base.as_str(), i.quote.as_str(), i.funding_hours), ("BTC", "USDC", Some(8)));
        let dated = json!({"symbol": "BTCUSDT-26DEC26", "baseCoin": "BTC", "quoteCoin": "USDT", "status": "Trading", "contractType": "LinearFutures", "fundingInterval": 0});
        assert!(instrument(Market::Perp, &dated).is_none());
        let pre = json!({"symbol": "XUSDT", "baseCoin": "X", "quoteCoin": "USDT", "status": "PreLaunch", "contractType": "LinearPerpetual"});
        assert!(instrument(Market::Perp, &pre).is_none());
        let spot = json!({"symbol": "ETHEUR", "baseCoin": "ETH", "quoteCoin": "EUR", "status": "Trading"});
        let i = instrument(Market::Spot, &spot).unwrap();
        assert_eq!((i.quote.as_str(), i.funding_hours, i.listed_ms), ("EUR", None, None));
        let alias = json!({"symbol": "WENSTOCKUSDT", "baseCoin": "WENSTOCK", "quoteCoin": "USDT", "status": "Trading", "contractType": "LinearPerpetual"});
        assert_eq!(instrument(Market::Perp, &alias).unwrap().base, "WEN");
        assert_eq!(instrument(Market::Spot, &alias).unwrap().base, "WENSTOCK"); // the alias table is perp-only
    }

    fn syms(n: usize) -> Vec<Arc<str>> { (0..n).map(|i| format!("{}{}USDT", "ABCDEFGHIJ".chars().nth(i % 10).unwrap(), i).into()).collect() }
    /// every args array of the subscribe messages, flattened per message
    fn msg_args(msgs: Vec<String>) -> Vec<Vec<String>> {
        msgs.iter().map(|m| serde_json::from_str::<Value>(m).unwrap()["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()).collect()
    }

    #[test]
    fn pack_keeps_order_and_each_connection_under_the_caps() {
        let all = syms(879);
        for market in [Market::Perp, Market::Spot] {
            let packed = pack(market, &all);
            assert_eq!(packed.concat(), all);
            let tier_a: HashSet<_> = all.iter().cloned().collect();
            for c in &packed {
                assert!(c.iter().map(|s| sym_cost(market, s)).sum::<usize>() <= MAX_CHARS);
                let args: Vec<_> = msg_args(sub_msgs(market, c, &tier_a)).concat();
                assert!(arg_chars(&args) <= MAX_CHARS && args.len() <= MAX_TOPICS);
            }
        }
        assert!(pack(Market::Perp, &all).len() >= 6);
    }

    #[test]
    fn sub_msgs_respect_tier_a_and_spot_arg_limit() {
        let s = syms(30);
        let tier_a: HashSet<_> = s[..3].iter().cloned().collect();
        let spot = msg_args(sub_msgs(Market::Spot, &s, &tier_a));
        assert!(spot.iter().all(|a| a.len() <= 10));
        let spot = spot.concat();
        assert_eq!(spot.len(), 63);
        assert!(!spot.iter().any(|a| a.starts_with("tickers.") || a.starts_with("allLiquidation.")));
        let lin = msg_args(sub_msgs(Market::Perp, &s, &tier_a)).concat();
        assert_eq!(lin.len(), 123);
        for (i, sym) in s.iter().enumerate() {
            let own: Vec<_> = lin.iter().filter(|a| a.ends_with(&format!(".{sym}"))).collect();
            assert_eq!(own.len(), if i < 3 { 5 } else { 4 });
            assert_eq!(own.iter().any(|a| a.starts_with("orderbook.1000.")), i < 3);
            assert_eq!(own.iter().any(|a| a.starts_with("orderbook.1.")), i < 3, "tier A: real-time bbo");
            assert_eq!(own.iter().any(|a| a.starts_with("orderbook.200.")), i >= 3);
        }
    }

    /// typed tickers: a delta overwrites only the fields it carries; OI only when an OI field changed
    #[test]
    fn ticker_deltas_merge_into_mark_and_oi() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let e = Emit { ex: Exchange::Bybit, market: Market::Perp, tx };
        let mut s = SymState::new("BTCUSDT".into());
        assert!(on_market(&e, &mut s, r#"{"topic":"tickers.BTCUSDT","type":"snapshot","ts":1,"data":{"symbol":"BTCUSDT","markPrice":"100","indexPrice":"99",
            "fundingRate":"0.0008","nextFundingTime":"28800000","fundingIntervalHour":"8","singleOpenInterest":"5","singleOpenInterestValue":"500"}}"#));
        assert!(on_market(&e, &mut s, r#"{"topic":"tickers.BTCUSDT","type":"delta","ts":2,"data":{"markPrice":"101"}}"#));
        assert!(on_market(&e, &mut s, r#"{"success":true,"op":"subscribe"}"#));
        let ev: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok()).map(|m| m.ev).collect();
        assert_eq!(ev.len(), 3, "{ev:?}");
        assert!(matches!(ev[0], Event::Mark { mark: 100.0, index: Some(99.0), funding: Some(f), next_funding_ms: Some(28_800_000) } if (f - 0.0001).abs() < 1e-12));
        assert!(matches!(ev[1], Event::OpenInterest { oi: 5.0, oi_usd: Some(500.0) }));
        assert!(matches!(ev[2], Event::Mark { mark: 101.0, index: Some(99.0), funding: Some(_), .. }));
    }

    #[test]
    fn book_gap_resubscribes_one_symbol_only_once_until_the_snapshot() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Bybit, market: Market::Perp, tx };
        let list: Vec<Arc<str>> = vec!["AAAUSDT".into(), "BBBUSDT".into()];
        let syms = std::sync::Mutex::new(list.clone());
        let mut st = HashMap::new(); // symbols are found through the list, as an added symbol is
        let mut go = |sym: &str, ty: &str, u: i64| {
            let f = json!({"topic": format!("orderbook.200.{sym}"), "type": ty, "ts": 1, "data": {"s": sym, "b": [["1", "1"]], "a": [["2", "1"]], "u": u}}).to_string();
            on_frame(&e, &mut st, &syms, &split_pub(&f).unwrap(), &dtx)
        };
        let mut books = || { let mut n = vec![]; while let Ok(m) = rx.try_recv() { if let Event::Book { snapshot, .. } = m.ev { n.push((m.symbol, snapshot)) } } n };
        go("AAAUSDT", "snapshot", 5);
        go("AAAUSDT", "delta", 6);
        go("BBBUSDT", "snapshot", 100);
        let b = books();
        assert_eq!(b.iter().map(|x| x.1).collect::<Vec<_>>(), [true, false, true]);
        assert!(Arc::ptr_eq(&b[0].0, &list[0]));
        go("AAAUSDT", "delta", 9);
        assert!(books().is_empty());
        let ops: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|m| serde_json::from_str(&m).unwrap()).collect();
        assert_eq!(ops, [json!({"op": "unsubscribe", "args": ["orderbook.200.AAAUSDT"]}), json!({"op": "subscribe", "args": ["orderbook.200.AAAUSDT"]})]);
        go("AAAUSDT", "delta", 10);
        go("BBBUSDT", "delta", 101);
        assert_eq!(books().len(), 1);
        assert!(drx.try_recv().is_err());
        go("AAAUSDT", "snapshot", 20);
        go("AAAUSDT", "delta", 21);
        assert_eq!(books().iter().map(|x| x.1).collect::<Vec<_>>(), [true, false]);
    }

    /// A31: on a full-market socket a tail book's snapshot and every delta that moves its top emit a Bbo (captured
    /// shape); a tier-A orderbook.1000 emits none (its orderbook.1 does); the per-base state (`SymState::new`) emits
    /// none from the book and reads `orderbook.1`
    #[test]
    fn bbo_derived_from_books() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let e = Emit { ex: Exchange::Bybit, market: Market::Perp, tx };
        let ob = |ty: &str, ts: i64, b: Value, a: Value, u: i64| json!({"topic": "orderbook.200.XAGUSDT", "type": ty, "ts": ts, "data": {"s": "XAGUSDT", "b": b, "a": a, "u": u, "seq": 228304354203i64}, "cts": ts - 2}).to_string();
        let mut s = SymState::derived("XAGUSDT".into());
        for f in [
            ob("snapshot", 1, json!([["49.54", "6039.572"], ["49.53", "100"]]), json!([["49.67", "1839.803"], ["49.70", "5604.283"]]), 10),
            ob("delta", 2, json!([["49.50", "7"]]), json!([]), 11),             // below the top: no bbo
            ob("delta", 3, json!([["49.54", "0"]]), json!([]), 12),             // best bid removed
            ob("delta", 4, json!([]), json!([["49.67", "1.5"]]), 13),           // best ask resized
            ob("delta", 5, json!([]), json!([["49.67", "0"], ["49.70", "0"]]), 14), // one-sided: held back
            ob("delta", 6, json!([]), json!([["49.80", "2"]]), 15),
        ] { assert!(on_market(&e, &mut s, &f)) }
        let got: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|m| (m.ts, m.ev.kind(), format!("{:?}", m.ev))).collect();
        assert_eq!(got.iter().filter(|g| g.1 == "book").count(), 6);
        assert_eq!(got.iter().filter(|g| g.1 == "bbo").map(|g| (g.0, g.2.as_str())).collect::<Vec<_>>(), [
            (1, "Bbo { bid: 49.54, bid_qty: 6039.572, ask: 49.67, ask_qty: 1839.803 }"),
            (3, "Bbo { bid: 49.53, bid_qty: 100.0, ask: 49.67, ask_qty: 1839.803 }"),
            (4, "Bbo { bid: 49.53, bid_qty: 100.0, ask: 49.67, ask_qty: 1.5 }"),
            (6, "Bbo { bid: 49.53, bid_qty: 100.0, ask: 49.8, ask_qty: 2.0 }"),
        ]);
        let mut s = SymState::derived("XAGUSDT".into());
        let big = |u: i64| json!({"topic": "orderbook.1000.XAGUSDT", "type": "snapshot", "ts": 9, "data": {"s": "XAGUSDT", "b": [["1", "1"]], "a": [["2", "1"]], "u": u, "seq": 1}}).to_string();
        assert!(on_market(&e, &mut s, &big(30)));
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).map(|m| m.ev.kind()).collect::<Vec<_>>(), ["book"], "tier A: bbo from orderbook.1 only");
        let mut s = SymState::new("XAGUSDT".into());
        assert!(on_market(&e, &mut s, &ob("snapshot", 7, json!([["49.54", "1"]]), json!([["49.67", "1"]]), 20)));
        assert!(on_market(&e, &mut s, r#"{"topic":"orderbook.1.XAGUSDT","type":"snapshot","ts":8,"data":{"s":"XAGUSDT","b":[["49.55","3"]],"a":[["49.66","4"]],"u":21,"seq":1}}"#));
        let got: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|m| (m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], (8, "Bbo { bid: 49.55, bid_qty: 3.0, ask: 49.66, ask_qty: 4.0 }".to_string()));
    }

    #[test]
    fn append_lists_first_subscribes_and_reports_up() {
        let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel();
        let (ctx, mut crx) = tokio::sync::mpsc::unbounded_channel();
        let tier_a: TierA = Default::default();
        let syms: SymList = Arc::new(std::sync::Mutex::new(vec!["AAAUSDT".into()]));
        let mut c = Conn { name: "bybit linear 0".into(), kinds: LINEAR_KINDS, chars: sym_cost(Market::Perp, "AAAUSDT"), up: Arc::new(AtomicBool::new(true)), syms: syms.clone(), dyn_tx: dtx };
        append(Market::Perp, &mut c, "NEWUSDT".into(), &tier_a, &ctx);
        assert_eq!(syms.lock().unwrap().len(), 2);
        assert_eq!(c.chars, sym_cost(Market::Perp, "AAAUSDT") + sym_cost(Market::Perp, "NEWUSDT"));
        let m: Value = serde_json::from_str(&drx.try_recv().unwrap()).unwrap();
        assert_eq!(m["args"].as_array().unwrap().len(), 4);
        match crx.try_recv().unwrap() {
            ConnEvent::Up { name, symbols, kinds, .. } => assert_eq!((&*name, &*symbols[1], symbols.len(), kinds), ("bybit linear 0", "NEWUSDT", 2, LINEAR_KINDS)),
            _ => panic!("expected Up"),
        }
        c.up.store(false, Ordering::Relaxed);
        append(Market::Perp, &mut c, "LATEUSDT".into(), &tier_a, &ctx);
        assert!(crx.try_recv().is_err()); // down: no Up, the reconnect reports the list
        assert_eq!(syms.lock().unwrap().len(), 3);
    }

    /// A22: a removal leaves the list, unsubscribes both tiers' topics, re-announces without the symbol.
    #[test]
    fn drop_symbol_unsubscribes_and_reports_up() {
        let (dtx, mut drx) = tokio::sync::mpsc::unbounded_channel();
        let (ctx, mut crx) = tokio::sync::mpsc::unbounded_channel();
        let syms: SymList = Arc::new(std::sync::Mutex::new(vec!["AAAUSDT".into(), "BBBUSDT".into()]));
        let cost = sym_cost(Market::Perp, "AAAUSDT") + sym_cost(Market::Perp, "BBBUSDT");
        let mut conns = vec![Conn { name: "bybit linear 0".into(), kinds: LINEAR_KINDS, chars: cost, up: Arc::new(AtomicBool::new(true)), syms: syms.clone(), dyn_tx: dtx }];
        drop_symbol(Market::Perp, &mut conns, &"AAAUSDT".into(), &ctx);
        assert_eq!((syms.lock().unwrap().clone(), conns[0].chars), (vec![Arc::<str>::from("BBBUSDT")], sym_cost(Market::Perp, "BBBUSDT")));
        let m: Value = serde_json::from_str(&drx.try_recv().unwrap()).unwrap();
        assert_eq!(m["op"], "unsubscribe");
        let args: Vec<&str> = m["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        assert!(args.iter().all(|a| a.ends_with(".AAAUSDT")) && args.iter().any(|a| a.starts_with("orderbook.1000")) && args.iter().any(|a| a.starts_with("orderbook.200")), "{args:?}");
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 1);
        drop_symbol(Market::Perp, &mut conns, &"GONEUSDT".into(), &ctx);
        assert!(drx.try_recv().is_err() && crx.try_recv().is_err());
    }

    #[test]
    fn rejected_subscribe_resends_the_rest_and_drops_the_gone_symbol() {
        let s: Vec<Arc<str>> = vec!["AAAUSDT".into(), "GONEUSDT".into()];
        let msg: Value = serde_json::from_str(&sub_msgs(Market::Perp, &s, &HashSet::new())[0]).unwrap();
        let reply = |ret: &str| json!({"success": false, "op": "subscribe", "ret_msg": ret, "req_id": msg["req_id"]});
        assert!(on_reject(&json!({"success": true, "op": "subscribe"})).is_none());
        let (gone, rest) = on_reject(&reply("error:handler not found,topic:orderbook.200.GONEUSDT")).unwrap();
        assert_eq!(gone.as_deref(), Some("GONEUSDT"));
        assert_eq!(rest, ["publicTrade.AAAUSDT", "orderbook.200.AAAUSDT", "tickers.AAAUSDT", "allLiquidation.AAAUSDT"]);
        // a duplicate arg: only that arg goes, the symbol stays
        let (gone, rest) = on_reject(&reply("error:already subscribed,topic:publicTrade.AAAUSDT")).unwrap();
        assert!(gone.is_none() && rest.len() == 7 && !rest.contains(&"publicTrade.AAAUSDT".to_string()));
    }

    #[test]
    fn option_frames_parse_borrowed() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let e = Emit { ex: Exchange::Bybit, market: Market::Option, tx };
        let mut fwd = HashMap::new();
        let tick = |fwd: &str| json!({"topic": "tickers.BTC-25DEC26-105000-P-USDT", "type": "snapshot", "ts": 1700000000000i64, "data": {
            "symbol": "BTC-25DEC26-105000-P-USDT", "markPrice": "1234.5", "indexPrice": "100000", "underlyingPrice": fwd, "markPriceIv": "0.55",
            "bidIv": "0", "askIv": "0.6", "delta": "-0.4", "gamma": "0.0001", "vega": "12", "theta": "-5", "bidPrice": "1200", "askPrice": "", "bidSize": "3", "askSize": "0"}}).to_string();
        assert!(on_option_text(&tick("101000"), |m| on_option(&e, m, &mut fwd)));
        assert!(on_option_text(&tick("101000"), |m| on_option(&e, m, &mut fwd)));
        assert!(on_option_text(r#"{"success":true,"op":"subscribe"}"#, |m| on_option(&e, m, &mut fwd)));
        let trades = json!({"topic": "publicTrade.BTC", "type": "snapshot", "ts": 5, "data": [{"s": "BTC-25DEC26-105000-P-USDT", "T": 7, "p": "1210", "v": "0.5", "S": "Sell"}]}).to_string();
        assert!(on_option_text(&trades, |m| on_option(&e, m, &mut fwd)));
        let got: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|m| (m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(got.iter().map(|g| g.1.as_str()).collect::<Vec<_>>(), [
            "Mark { mark: 1234.5, index: Some(100000.0), funding: None, next_funding_ms: None }",
            "Forward { px: 101000.0 }",
            "Greeks { mark_iv: 0.55, bid_iv: None, ask_iv: Some(0.6), delta: -0.4, gamma: 0.0001, vega: 12.0, theta: -5.0 }",
            "Bbo { bid: 1200.0, bid_qty: 3.0, ask: NaN, ask_qty: 0.0 }",
            // the second push: the same forward is not repeated
            "Mark { mark: 1234.5, index: Some(100000.0), funding: None, next_funding_ms: None }",
            "Greeks { mark_iv: 0.55, bid_iv: None, ask_iv: Some(0.6), delta: -0.4, gamma: 0.0001, vega: 12.0, theta: -5.0 }",
            "Bbo { bid: 1200.0, bid_qty: 3.0, ask: NaN, ask_qty: 0.0 }",
            "Trade { px: 1210.0, qty: 0.5, side: Sell }",
        ]);
        assert_eq!((got[0].0, got[7].0), (1700000000000, 7));
    }

    /// `option_stats`: a REST ticker row (its own field names) gives the Forward and Greeks the ticker push gives, and
    /// nothing else; an unchanged forward is not repeated
    #[test]
    fn option_rest_row_matches_the_ticker_push() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let e = Emit { ex: Exchange::Bybit, market: Market::Option, tx };
        let mut fwd = HashMap::new();
        // a captured ETH-13NOV26-2400-C-USDT ticker, as /v5/market/tickers?category=option lists it
        let row = json!({"symbol": "ETH-13NOV26-2400-C-USDT", "bid1Price": "31.2", "bid1Size": "22.4", "bid1Iv": "0.4823", "ask1Price": "31.3", "ask1Size": "24.6",
            "ask1Iv": "0", "lastPrice": "30", "markPrice": "31.25434314", "indexPrice": "2285.80075782", "markIv": "0.4828", "underlyingPrice": "2288.77",
            "openInterest": "590.1", "delta": "0.2875893", "gamma": "0.00188353", "vega": "1.27856128", "theta": "-3.14984496"});
        option_ticker_row(&e, &row, 1793710285569, &mut fwd);
        option_ticker_row(&e, &row, 1793710290569, &mut fwd);
        let push = json!({"topic": "tickers.ETH-13NOV26-2400-C-USDT", "type": "snapshot", "ts": 1793710285569i64, "data": {"symbol": "ETH-13NOV26-2400-C-USDT",
            "markPrice": "31.25434314", "indexPrice": "2285.80075782", "underlyingPrice": "2288.77", "markPriceIv": "0.4828", "bidIv": "0.4823", "askIv": "0",
            "delta": "0.2875893", "gamma": "0.00188353", "vega": "1.27856128", "theta": "-3.14984496", "bidPrice": "31.2", "askPrice": "31.3", "bidSize": "22.4", "askSize": "24.6"}}).to_string();
        let (ptx, mut prx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        assert!(on_option_text(&push, |m| on_option(&Emit { ex: Exchange::Bybit, market: Market::Option, tx: ptx }, m, &mut HashMap::new())));
        let fmt = |m: Msg| (m.ts, m.symbol.to_string(), format!("{:?}", m.ev));
        let rest: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(fmt).collect();
        let ws: Vec<_> = std::iter::from_fn(|| prx.try_recv().ok()).map(fmt).filter(|m| !m.2.starts_with("Mark") && !m.2.starts_with("Bbo")).collect();
        assert_eq!(rest[..2], ws[..]);
        assert_eq!(rest.len(), 3, "the second poll: Greeks only, the forward did not change: {rest:?}");
        assert!(rest[2].2.starts_with("Greeks") && rest[2].0 == 1793710290569);
    }
}
