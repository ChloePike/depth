//! Lighter (zkLighter perp DEX): USDC-settled perps, market_id resolved from /api/v1/orderBooks.
//! A USDT or USDC quote maps to the USDC-settled perp (perps are keyed by base symbol only).
//! WS wss://mainnet.zklighter.elliot.ai/stream: trade/{id}, order_book/{id}, market_stats/{id} (full market: market_stats/all).
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

const REST: &str = "https://mainnet.zklighter.elliot.ai/api/v1";
const WS: &str = "wss://mainnet.zklighter.elliot.ai/stream";

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Lighter, market: sub.market, tx };
    match sub.market {
        Market::Perp => {
            let base = sub.base.to_uppercase();
            vec![tokio::spawn(async move {
                let id = loop {
                    match market_id(&base).await {
                        Ok(Some(id)) => break id,
                        Ok(None) => { eprintln!("[lighter perp] no {base} perp market"); return }
                        Err(err) => { eprintln!("[lighter perp] orderBooks: {err:#}"); tokio::time::sleep(Duration::from_secs(5)).await }
                    }
                };
                // a book gap fires `gap`, which drops the session and reconnects for a fresh snapshot
                loop {
                    let gap = Arc::new(Notify::new());
                    let mut spec = Spec::new("lighter perp", WS).ping(Duration::from_secs(30), r#"{"type":"ping"}"#);
                    for ch in ["trade", "order_book", "market_stats"] {
                        spec = spec.sub(json!({"type": "subscribe", "channel": format!("{ch}/{id}")}).to_string());
                    }
                    let (e, base, g) = (e.clone(), base.clone(), gap.clone());
                    let mut st = (None, Book::default());
                    tokio::select! {
                        _ = ws::run(spec, move |f| on_msg(&e, &base, &mut st, &g, f)) => {}
                        _ = gap.notified() => eprintln!("[lighter perp] book sequence gap, reconnecting"),
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            })]
        }
        // spot exists (ETH/USDC, LINK/USDC, ...) but there is no BTC spot market and no margin lending
        Market::Spot | Market::Margin => vec![],
        // no options on Lighter
        Market::Option => vec![],
    }
}

/// Exact L3: the best resting orders of each side with their ids, every 2 s (the endpoint allows
/// 60 requests a minute); between polls `OrderFill` from the trade stream keeps sizes exact.
/// Started only when the L3 view is open (`Engine::ensure_l3`).
pub fn spawn_l3(sub: &Sub, tx: Tx) -> JoinHandle<()> {
    let e = Emit { ex: Exchange::Lighter, market: sub.market, tx };
    let base = sub.base.to_uppercase();
    tokio::spawn(async move {
        let id = loop {
            match market_id(&base).await { Ok(Some(id)) => break id, Ok(None) => return, Err(_) => tokio::time::sleep(std::time::Duration::from_secs(10)).await }
        };
        let sym = format!("{base}");
        crate::ws::poll("lighter l3".into(), std::time::Duration::from_secs(2), move || {
            let (e, sym) = (e.clone(), sym.clone());
            async move {
                e.send(&sym, 0, orders(&crate::ws::get_json(&format!("{REST}/orderBookOrders?market_id={id}&limit=100")).await?));
                Ok(())
            }
        }).await
    })
}

/// An orderBookOrders answer: the best resting orders of each side with their ids
fn orders(v: &Value) -> Event {
    let side = |k: &str| v[k].as_array().into_iter().flatten().map(|o| crate::l3::Resting {
        id: o["order_index"].as_u64().unwrap_or(0), px: num(&o["price"]), qty: num(&o["remaining_base_amount"]),
        initial: num(&o["initial_base_amount"]), seq: o["order_index"].as_u64().unwrap_or(0),
    }).collect::<Vec<_>>();
    Event::Orders { bids: side("bids"), asks: side("asks") }
}

async fn market_id(base: &str) -> anyhow::Result<Option<i64>> {
    // orderBooks (~200 KB) once per 10 minutes, one call for the loads of a base switch (the lock spans the fetch): per
    // call it was 3-6 of the 15 a minute a tunneled client gets (budget::TUNNEL_SHARE), and the tails waited 40 s
    static BOOKS: tokio::sync::Mutex<Option<(std::time::Instant, Arc<serde_json::Value>)>> = tokio::sync::Mutex::const_new(None);
    let mut g = BOOKS.lock().await;
    let v = match g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(600)) {
        Some((_, v)) => v.clone(),
        None => {
            let v = Arc::new(ws::get_json(&format!("{REST}/orderBooks")).await?);
            *g = Some((std::time::Instant::now(), v.clone()));
            v
        }
    };
    drop(g);
    Ok(v["order_books"].as_array().into_iter().flatten()
        .find(|o| o["market_type"] == "perp" && o["symbol"] == base && o["status"] == "active")
        .and_then(|o| o["market_id"].as_i64()))
}

/// A stream frame borrowed from its text, the per-base and full-market sockets alike (perf: no Value tree per
/// message). Prices / sizes / rates are strings; nonces, ids and times are numbers, ids sometimes strings
/// (RawValue takes both). `market_stats` is a row on `market_stats/{id}` and a map "<id>" -> row on `/all`.
#[derive(Deserialize, Default)]
struct LtAll<'a> {
    #[serde(borrow, default, rename = "type")] ty: &'a str,
    #[serde(borrow, default)] channel: &'a str,
    #[serde(default)] timestamp: i64,
    #[serde(borrow, default)] error: Option<&'a RawValue>,
    #[serde(borrow, default)] order_book: Option<LtBook<'a>>,
    #[serde(borrow, default)] trades: Vec<LtTrade<'a>>,
    #[serde(borrow, default)] liquidation_trades: Vec<LtTrade<'a>>,
    #[serde(borrow, default)] market_stats: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct LtLvl<'a> { #[serde(borrow, default)] price: &'a str, #[serde(borrow, default)] size: &'a str }
#[derive(Deserialize, Default)]
struct LtBook<'a> {
    #[serde(borrow, default)] bids: Vec<LtLvl<'a>>, #[serde(borrow, default)] asks: Vec<LtLvl<'a>>,
    #[serde(borrow, default)] nonce: Option<&'a RawValue>, #[serde(borrow, default)] begin_nonce: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct LtTrade<'a> {
    #[serde(borrow, default)] price: &'a str, #[serde(borrow, default)] size: &'a str, #[serde(default)] is_maker_ask: bool,
    #[serde(borrow, default)] ask_id: Option<&'a RawValue>, #[serde(borrow, default)] bid_id: Option<&'a RawValue>,
    #[serde(borrow, default)] timestamp: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct LtStats<'a> {
    #[serde(default)] market_id: Option<i64>,
    #[serde(borrow, default)] mark_price: Option<&'a RawValue>, #[serde(borrow, default)] index_price: Option<&'a RawValue>,
    #[serde(borrow, default)] open_interest: Option<&'a RawValue>, #[serde(borrow, default)] current_funding_rate: Option<&'a RawValue>,
    #[serde(default)] funding_timestamp: Option<i64>,
    // A29: the 24 h fields (daily_price_change in percent)
    #[serde(borrow, default)] last_trade_price: Option<&'a RawValue>, #[serde(borrow, default)] daily_price_change: Option<&'a RawValue>,
    #[serde(borrow, default)] daily_price_high: Option<&'a RawValue>, #[serde(borrow, default)] daily_price_low: Option<&'a RawValue>,
    #[serde(borrow, default)] daily_base_token_volume: Option<&'a RawValue>, #[serde(borrow, default)] daily_quote_token_volume: Option<&'a RawValue>,
}
#[derive(Deserialize, Default)]
struct LtErr { #[serde(default)] code: i64 }

static ODD: crate::ex::Odd = crate::ex::Odd::new();
fn fl(s: &str) -> f64 { s.parse().unwrap_or(f64::NAN) }
/// a quoted or bare number
fn rnum(r: Option<&RawValue>) -> f64 { r.map_or(f64::NAN, |r| fl(r.get().trim_matches('"'))) }
fn ropt(r: Option<&RawValue>) -> Option<f64> { let x = rnum(r); x.is_finite().then_some(x) }
fn rint(r: Option<&RawValue>) -> Option<i64> { r.and_then(|r| r.get().trim_matches('"').parse().ok()) }

/// None for "pong" and other non-frames; a data frame this struct cannot read (a venue format change) is counted and logged
fn parse_frame(t: &str) -> Option<LtAll<'_>> {
    match serde_json::from_str::<LtAll>(t) {
        Ok(v) => Some(v),
        Err(err) => { if t.contains(r#""channel""#) { ODD.log("lighter", format_args!("{err}: {}", crate::ex::head(t, 300))) } None }
    }
}

fn levels_of(v: &[LtLvl]) -> Vec<(f64, f64)> { v.iter().map(|l| (fl(l.price), fl(l.size))).collect() }

/// applies a book message, emits a Bbo when the top of book changed, then the Book
fn book_msg(book: &mut Book, snapshot: bool, b: &LtBook, ts: i64, emit: &mut impl FnMut(i64, Event)) {
    let (bids, asks) = (levels_of(&b.bids), levels_of(&b.asks));
    let top = (book.best_bid(), book.best_ask());
    book.apply(snapshot, &bids, &asks);
    if let (Some((bid, bid_qty)), Some((ask, ask_qty))) = (book.best_bid(), book.best_ask()) {
        if snapshot || top != (book.best_bid(), book.best_ask()) { emit(ts, Event::Bbo { bid, bid_qty, ask, ask_qty }); }
    }
    emit(ts, Event::Book { snapshot, bids, asks });
}

/// trades and liquidations of one "update/trade" frame; `fills`: also the maker's OrderFill (L3 book)
fn trade_msgs(v: &LtAll, ts: i64, fills: bool, emit: &mut impl FnMut(i64, Event)) {
    // is_maker_ask: the seller was the maker, so the aggressor bought
    let side = |t: &LtTrade| if t.is_maker_ask { Side::Buy } else { Side::Sell };
    for t in &v.trades {
        let (tts, q) = (rint(t.timestamp).unwrap_or(ts), fl(t.size));
        emit(tts, Event::Trade { px: fl(t.price), qty: q, side: side(t) });
        if !fills { continue }
        // the maker's order id: exact fills for the L3 book
        let maker = if t.is_maker_ask { t.ask_id } else { t.bid_id };
        if let Some(id) = rint(maker).and_then(|i| u64::try_from(i).ok()) { emit(tts, Event::OrderFill { id, qty: q }); }
    }
    // the liquidated account is the taker, so its order side is the aggressor side
    // (a liquidated short buys back: Buy). `trades` only holds type "trade" fills, so
    // liquidation fills are also emitted as trades.
    for t in &v.liquidation_trades {
        let (px, qty, side) = (fl(t.price), fl(t.size), side(t));
        let ts = rint(t.timestamp).unwrap_or(ts);
        emit(ts, Event::Trade { px, qty, side });
        emit(ts, Event::Liquidation { px, qty, side });
    }
}

/// Mark and OpenInterest of one market_stats row
fn stats_msgs(m: &LtStats, ts: i64, emit: &mut impl FnMut(i64, Event)) {
    let mark = rnum(m.mark_price);
    // current_funding_rate is the predicted hourly rate in percent; funding settles every hour
    let funding = ropt(m.current_funding_rate).map(|r| r / 100.0);
    let next = m.funding_timestamp.map(|t| t + 3_600_000);
    emit(ts, Event::Mark { mark, index: ropt(m.index_price), funding, next_funding_ms: next });
    // open_interest here is USD notional (orderBookDetails gives coins); convert at mark
    let oi_usd = rnum(m.open_interest);
    if mark > 0.0 { emit(ts, Event::OpenInterest { oi: oi_usd / mark, oi_usd: Some(oi_usd) }); }
    // A29: the venue's own 24 h ticker; the change % turned back into the price 24 h ago
    let (last, chg) = (rnum(m.last_trade_price), rnum(m.daily_price_change));
    if last > 0.0 {
        let open24h = if chg.is_finite() && chg > -100.0 { last / (1.0 + chg / 100.0) } else { f64::NAN };
        emit(ts, Event::Ticker { last, open24h, high: rnum(m.daily_price_high), low: rnum(m.daily_price_low), vol: rnum(m.daily_base_token_volume), quote_vol: rnum(m.daily_quote_token_volume) });
    }
}

/// `st.0`: nonce of the last applied book message; each update's begin_nonce must equal it.
/// `st.1`: local book, used to derive Bbo (Lighter has no BBO channel).
fn on_msg(e: &Emit, sym: &str, st: &mut (Option<i64>, Book), gap: &Notify, f: Frame) {
    let (nonce, book) = (&mut st.0, &mut st.1);
    let Frame::Text(t) = f else { return };
    let Some(v) = parse_frame(t) else { return };
    let ts = v.timestamp;
    let mut emit = |ts, ev| e.send(sym, ts, ev);
    match v.ty {
        // "subscribed/trade" holds the last 50 trades and liquidations: history, skipped so CVD is not
        // double counted on reconnect
        "update/trade" => trade_msgs(&v, ts, true, &mut emit),
        "subscribed/order_book" => {
            let Some(b) = &v.order_book else { return };
            *nonce = rint(b.nonce);
            book_msg(book, true, b, ts, &mut emit);
        }
        "update/order_book" => {
            let Some(b) = &v.order_book else { return };
            if nonce.is_none() || rint(b.begin_nonce) != *nonce {
                *nonce = None;
                gap.notify_one();
                return;
            }
            *nonce = rint(b.nonce);
            book_msg(book, false, b, ts, &mut emit);
        }
        "update/market_stats" | "subscribed/market_stats" => if let Some(m) = v.market_stats.and_then(|m| serde_json::from_str::<LtStats>(m.get()).ok()) { stats_msgs(&m, ts, &mut emit) },
        _ => {}
    }
}

// ---- full market (design phase 3f): `instruments` + `spawn_all` ----

/// market_id -> the universe's Arc, read per frame; additions insert
type Table = Arc<RwLock<HashMap<i64, Arc<str>>>>;
/// one connection's markets: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<(i64, Arc<str>)>>>;
/// markets per data socket: trade + order_book each = 120 subscriptions
const PER_CONN: usize = 60;
const KINDS: &[&str] = &["trade", "liq", "book", "bbo"];

/// Active perps (spot pairs and inactive perps left out); `symbol` is the bare base the per-base path emits.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    if market != Market::Perp { return Ok(vec![]) }
    Ok(parse_instruments(&ws::get_json_w(&format!("{REST}/orderBooks"), 1).await?).into_iter().map(|(_, i)| i).collect())
}

/// (market_id, Instrument) of every active perp
fn parse_instruments(v: &Value) -> Vec<(i64, Instrument)> {
    v["order_books"].as_array().into_iter().flatten().filter(|o| o["market_type"] == "perp" && o["status"] == "active").filter_map(|o| {
        let s = o["symbol"].as_str()?;
        let listed_ms = o["created_at"].as_str().and_then(|t| t.parse().ok()).or(o["created_at"].as_i64()).filter(|t| *t > 0);
        Some((o["market_id"].as_i64()?, Instrument { symbol: s.into(), base: alias::unified_base(Exchange::Lighter, s), quote: "USDC".into(),
            ct_val: 1.0, funding_hours: Some(1), listed_ms }))
    }).collect()
}

/// symbol -> market_id; retried until orderBooks answers
async fn ids() -> HashMap<String, i64> {
    loop {
        match ws::get_json_w(&format!("{REST}/orderBooks"), 1).await {
            Ok(v) => return parse_instruments(&v).into_iter().map(|(id, i)| (i.symbol.to_string(), id)).collect(),
            Err(err) => eprintln!("[lighter perp] orderBooks: {err:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn sub(op: &str, ch: &str, id: impl std::fmt::Display) -> String { json!({"type": op, "channel": format!("{ch}/{id}")}).to_string() }
fn chans(list: &[(i64, Arc<str>)]) -> Vec<String> { list.iter().flat_map(|(id, _)| [sub("subscribe", "trade", id), sub("subscribe", "order_book", id)]).collect() }

/// Lighter allows 200 client messages a minute per IP over all sockets (pings included, docs/rate-limits) and answers
/// more with 30009 "Too Many Websocket Messages!": every full-market subscribe goes through one queue, GAP apart.
/// 350 ms = 171 a minute + pings leaves room for the app's per-base sockets on the same IP; the 215-market start
/// (431 subscribes) takes about 2.5 minutes, mark / OI of every market arrive in the first second (market_stats/all).
const GAP: Duration = Duration::from_millis(350);
/// after a 30009 nothing is sent for this long (the venue's window is a minute)
const HOLD: Duration = Duration::from_secs(60);
/// a frame every 2 minutes keeps a socket open; every ping costs one message of the budget
const PING_EVERY: Duration = Duration::from_secs(60);

/// aborts the task when dropped
struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

enum Out { Msg(String), Up }
/// the next moment the queue may send
type Next = Arc<Mutex<tokio::time::Instant>>;
type Queue = mpsc::UnboundedSender<(Arc<Sock>, u64, Out)>;

/// One socket's state shared by its tasks and the queue. `epoch` moves at every connect and disconnect, so what a dead
/// session queued is dropped; `up`: connected (its Up is sent once the queue reached the end of its subscribes).
/// `stats`: the market_stats/all socket, whose Up lists the whole table.
struct Sock { name: Arc<str>, stats: bool, list: List, table: Table, up: AtomicBool, epoch: AtomicU64, dyn_tx: mpsc::UnboundedSender<String> }

impl Sock {
    fn push(self: &Arc<Self>, q: &Queue, o: Out) { let _ = q.send((self.clone(), self.epoch.load(Ordering::SeqCst), o)); }
    /// None while the table is still empty (the stats socket connects before the universe is in)
    fn up_event(&self) -> Option<ConnEvent> {
        let (symbols, kinds): (Arc<[Arc<str>]>, &'static [&'static str]) = if self.stats { (self.table.read().unwrap().values().cloned().collect(), &["mark", "oi"]) }
            else { (self.list.lock().unwrap().iter().map(|(_, s)| s.clone()).collect(), KINDS) };
        (!symbols.is_empty()).then(|| ConnEvent::Up { name: self.name.clone(), symbols, kinds, recv: now_ms() })
    }
    /// Up again with the current list once the queue reaches it; a socket that is down announces on its next connect
    fn announce(self: &Arc<Self>, q: &Queue) { if self.up.load(Ordering::SeqCst) { self.push(q, Out::Up) } }
    /// `Spec::state`: on connect the whole list goes into the queue, then the Up
    fn state(self: &Arc<Self>, up: bool, q: &Queue, conn_tx: &ConnTx) {
        let l = self.list.lock().unwrap();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.up.store(up, Ordering::SeqCst);
        if !up { let _ = conn_tx.send(ConnEvent::Down { name: self.name.clone(), recv: now_ms() }); return }
        let msgs = if self.stats { vec![sub("subscribe", "market_stats", "all")] } else { chans(&l) };
        for m in msgs { self.push(q, Out::Msg(m)) }
        self.push(q, Out::Up);
    }
}

/// The one sender of every full-market message: GAP apart, held after a 30009, a dead session's messages dropped.
async fn forward(mut rx: mpsc::UnboundedReceiver<(Arc<Sock>, u64, Out)>, next: Next, conn_tx: ConnTx) {
    while let Some((s, g, o)) = rx.recv().await {
        let live = || s.epoch.load(Ordering::SeqCst) == g;
        match o {
            Out::Up => if let Some(ev) = s.up_event().filter(|_| live()) { let _ = conn_tx.send(ev); },
            Out::Msg(m) => {
                if !live() { continue }
                // a 30009 can push `next` out while this waits
                loop { let t = *next.lock().unwrap(); if t <= tokio::time::Instant::now() { break } tokio::time::sleep_until(t).await }
                if live() { let _ = s.dyn_tx.send(m); *next.lock().unwrap() = tokio::time::Instant::now() + GAP; }
            }
        }
    }
}

/// What every full-market socket shares; `l3`: the market ids whose trades also give OrderFill
struct All { e: Emit, table: Table, l3: Arc<HashSet<i64>>, q: Queue, next: Next, conn_tx: ConnTx }

/// One socket; dropping it aborts its tasks
struct Conn { s: Arc<Sock>, _tasks: [Abort; 2] }

/// A paced socket whose subscribes all go through the queue (`dynamic` gives nothing at connect: `Sock::state`
/// queues the list). A 30009 holds the queue and drops this session, so it comes back Down, then Up once resubscribed.
fn conn(a: &All, name: String, stats: bool, markets: Vec<(i64, Arc<str>)>) -> Conn {
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let s = Arc::new(Sock { name: name.into(), stats, list: Arc::new(Mutex::new(markets)), table: a.table.clone(), up: AtomicBool::new(false), epoch: AtomicU64::new(0), dyn_tx });
    let (st_tx, mut st_rx) = mpsc::unbounded_channel();
    let (s2, q, ctx) = (s.clone(), a.q.clone(), a.conn_tx.clone());
    let st = tokio::spawn(async move { while let Some(up) = st_rx.recv().await { s2.state(up, &q, &ctx) } });
    let current: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(Vec::new);
    let dynamic = Some((current, Arc::new(tokio::sync::Mutex::new(dyn_rx))));
    let (e, table, l3, q, next, s2) = (a.e.clone(), a.table.clone(), a.l3.clone(), a.q.clone(), a.next.clone(), s.clone());
    let run = tokio::spawn(async move {
        loop {
            let mut sp = Spec::new(&*s2.name, WS).ping(PING_EVERY, r#"{"type":"ping"}"#).paced().state(st_tx.clone());
            sp.dynamic = dynamic.clone();
            let kill = Arc::new(Notify::new());
            let (e, table, l3, q, next, s, k, mut books) = (e.clone(), table.clone(), l3.clone(), q.clone(), next.clone(), s2.clone(), kill.clone(), HashMap::new());
            let h = move |f: Frame| if !on_all(&e, &table.read().unwrap(), &l3, &mut books, &mut |m| s.push(&q, Out::Msg(m)), f) {
                *next.lock().unwrap() = tokio::time::Instant::now() + HOLD;
                k.notify_one();
            };
            tokio::select! {
                _ = ws::run(sp, h) => {}
                _ = kill.notified() => eprintln!("[{}] too many websocket messages (30009), queue held {}s, reconnecting", s2.name, HOLD.as_secs()),
            }
            let _ = st_tx.send(false);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    Conn { s, _tasks: [Abort(run), Abort(st)] }
}

/// Frames of the full-market sockets, routed by the market id in `channel` ("order_book:1") or in each
/// market_stats row; unknown ids (spot, inactive) are dropped. `books`: per market (last nonce, book); a nonce
/// gap resubscribes that one order_book through `resub` (None until its new snapshot), the socket stays up.
/// false on a 30009 reply (it names no channel: the caller drops the session).
fn on_all(e: &Emit, table: &HashMap<i64, Arc<str>>, l3: &HashSet<i64>, books: &mut HashMap<i64, (Option<i64>, Book)>, resub: &mut impl FnMut(String), f: Frame) -> bool {
    let Frame::Text(t) = f else { return true };
    let Some(v) = parse_frame(t) else { return true };
    if v.ty == "error" || v.error.is_some() {
        if v.error.and_then(|e| serde_json::from_str::<LtErr>(e.get()).ok()).is_some_and(|e| e.code == 30009) { return false }
        eprintln!("[lighter perp] {t}");
    }
    let ts = v.timestamp;
    if v.ty.ends_with("/market_stats") {
        // market_stats/all: a map "<id>" -> row (updates carry the changed rows only); a single row on market_stats/{id}
        let Some(m) = v.market_stats else { return true };
        let rows: Vec<LtStats> = match serde_json::from_str::<HashMap<&str, LtStats>>(m.get()) {
            Ok(map) => map.into_values().collect(),
            Err(_) => serde_json::from_str::<LtStats>(m.get()).into_iter().collect(),
        };
        for r in &rows {
            if let Some(sym) = r.market_id.and_then(|id| table.get(&id)) { stats_msgs(r, ts, &mut |ts, ev| e.send_arc(sym, ts, ev)) }
        }
        return true
    }
    let Some(id) = v.channel.split_once(':').and_then(|(_, id)| id.parse::<i64>().ok()) else { return true };
    let Some(sym) = table.get(&id) else { return true };
    let mut emit = |ts, ev| e.send_arc(sym, ts, ev);
    match v.ty {
        // "subscribed/trade" is 50 rows of history: skipped (CVD double count)
        // the maker's OrderFill too for the L3 markets (A17 (5)): keeps their Orders snapshots exact in between
        "update/trade" => trade_msgs(&v, ts, l3.contains(&id), &mut emit),
        "subscribed/order_book" => {
            let Some(b) = &v.order_book else { return true };
            let s = books.entry(id).or_default();
            s.0 = rint(b.nonce);
            book_msg(&mut s.1, true, b, ts, &mut emit);
        }
        "update/order_book" => {
            let Some(b) = &v.order_book else { return true };
            let s = books.entry(id).or_default();
            if s.0.is_none() || rint(b.begin_nonce) != s.0 {
                // ponytail: resubscribes uncapped (2 messages of the queue each); a snapshot that never comes leaves the
                // book frozen until the socket reconnects
                if s.0.take().is_some() { for op in ["unsubscribe", "subscribe"] { resub(sub(op, "order_book", id)) } }
                return true
            }
            s.0 = rint(b.nonce);
            book_msg(&mut s.1, false, b, ts, &mut emit);
        }
        _ => {}
    }
    true
}

/// Whole Lighter perp market: data sockets of PER_CONN markets (trade + order_book each) and one socket for
/// `market_stats/all` (mark / index / funding / OI of every market), all subscribing through one paced queue.
/// L3 (A17 (5)) for the first L3_MARKETS tier-A markets: `Orders` by REST in turn (`poll_l3`), `OrderFill` from their
/// trades. The universe carries no market ids: one orderBooks call inside the task resolves them.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if market != Market::Perp { return Handle::empty() }
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let task = tokio::spawn(async move {
        let (q, q_rx) = mpsc::unbounded_channel();
        let next: Next = Arc::new(Mutex::new(tokio::time::Instant::now()));
        let _fwd = Abort(tokio::spawn(forward(q_rx, next.clone(), conn_tx.clone())));
        let known = ids().await;
        let l3 = l3_markets(&universe, &tier_a.read().unwrap(), &known);
        let a = All { e: Emit { ex: Exchange::Lighter, market, tx }, table: Default::default(), l3: Arc::new(l3.iter().map(|m| m.0).collect()), q, next, conn_tx };
        // ponytail: the L3 set is fixed at start (tier-A changes and additions are not followed); a restart picks them up
        let _l3 = Abort(tokio::spawn(poll_l3(a.e.clone(), l3, a.conn_tx.clone())));
        // stats first (mark / OI of every market at once), before the data sockets take the connect permits
        let stats = conn(&a, "lighter perp stats".into(), true, vec![]);
        for _ in 0..100 { if stats.s.up.load(Ordering::SeqCst) { break } tokio::time::sleep(Duration::from_millis(100)).await }
        let mut conns = vec![];
        add_symbols(&a, &mut conns, universe, &known);
        stats.s.announce(&a.q);
        while let Some(new) = add_rx.recv().await {
            if new.iter().all(|i| a.table.read().unwrap().values().any(|s| *s == i.symbol)) { continue }
            add_symbols(&a, &mut conns, new, &ids().await);
            // mark / OI of the additions come on the stats socket already
            stats.s.announce(&a.q);
        }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    });
    Handle { add, remove: None, tasks: vec![task] }
}

/// Markets with L3 and the cadence: orderBookOrders is one request of Lighter's 60 a minute per IP (standard account),
/// shared with the hourly orderBooks and the server's backfill (candles / fundings, `pace` 4 s = 15 a minute). A fixed
/// 12 a minute (20%) goes to L3: one market every 5 s in turn, 12 markets = each one's snapshot every 60 s; with
/// backfill that is at most 27 a minute (45%). The governor's Lighter row (`budget::limits`, 60 a minute) sheds P2.
const L3_MARKETS: usize = 12;
const L3_EVERY: Duration = Duration::from_secs(5);
/// the 100 best orders of each side, as the app's L3 view
const L3_DEPTH: usize = 100;

/// (market id, symbol) of the first L3_MARKETS tier-A markets in universe order (Lighter lists the majors first)
fn l3_markets(universe: &[Instrument], tier_a: &HashSet<Arc<str>>, ids: &HashMap<String, i64>) -> Vec<(i64, Arc<str>)> {
    universe.iter().filter(|i| tier_a.contains(&i.symbol)).filter_map(|i| Some((*ids.get(&*i.symbol)?, i.symbol.clone()))).take(L3_MARKETS).collect()
}

/// `Orders` snapshots of the L3 markets, one market per L3_EVERY / `budget::allowance` in turn, at P2 (the governor
/// sheds it when Lighter's budget is short). One Up names them with kinds orders / orderfill.
/// ponytail: no Down while P2 is shed or a poll fails (the gap shows as missing records, not coverage)
async fn poll_l3(e: Emit, list: Vec<(i64, Arc<str>)>, conn_tx: ConnTx) {
    if list.is_empty() { return }
    let _ = conn_tx.send(ConnEvent::Up { name: "lighter perp l3".into(), symbols: list.iter().map(|m| m.1.clone()).collect(), kinds: &["orders", "orderfill"], recv: now_ms() });
    ws::with_prio(ws::Prio::P2, async {
        for (id, sym) in list.iter().cycle() {
            // allowance 0 (breaker open): wait 16 turns, then ask again
            tokio::time::sleep(L3_EVERY.div_f64(crate::budget::allowance(Exchange::Lighter).max(1.0 / 16.0))).await;
            match ws::get_json_w(&format!("{REST}/orderBookOrders?market_id={id}&limit={L3_DEPTH}"), 1).await {
                Ok(v) => e.send_arc(sym, 0, orders(&v)),
                Err(err) if err.downcast_ref::<crate::budget::Shed>().is_some() => {}
                Err(err) => eprintln!("[lighter perp l3] {sym}: {err:#}"),
            }
        }
    }).await
}

/// New markets (unknown to the table, with an id in `ids`): the last connection's room first (its subscribes queued,
/// Up again with its whole list), the rest in new connections opened with their full list.
fn add_symbols(a: &All, conns: &mut Vec<Conn>, new: Vec<Instrument>, ids: &HashMap<String, i64>) {
    let mut fresh = vec![];
    for i in new {
        let Some(&id) = ids.get(&*i.symbol) else { eprintln!("[lighter perp] no market id for {}", i.symbol); continue };
        if a.table.write().unwrap().insert(id, i.symbol.clone()).is_none() { fresh.push((id, i.symbol)) }
    }
    if let Some(c) = conns.last() {
        let mut l = c.s.list.lock().unwrap();
        let take: Vec<_> = fresh.drain(..fresh.len().min(PER_CONN.saturating_sub(l.len()))).collect();
        l.extend(take.iter().cloned());
        // a socket that is down queues everything on its next connect
        if !take.is_empty() && c.s.up.load(Ordering::SeqCst) {
            for m in chans(&take) { c.s.push(&a.q, Out::Msg(m)) }
            c.s.announce(&a.q);
        }
    }
    for chunk in fresh.chunks(PER_CONN) { let n = conns.len(); conns.push(conn(a, format!("lighter perp {n}"), false, chunk.to_vec())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn book_sequence_and_bbo() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::TX_CAP);
        let (e, gap, mut st) = (Emit { ex: Exchange::Lighter, market: Market::Perp, tx }, Notify::new(), (None, Book::default()));
        let mut feed = |s: &str| on_msg(&e, "BTC", &mut st, &gap, Frame::Text(s));
        feed(r#"{"type":"subscribed/order_book","order_book":{"nonce":5,"bids":[{"price":"100","size":"1"}],"asks":[{"price":"101","size":"2"}]}}"#);
        feed(r#"{"type":"update/order_book","order_book":{"begin_nonce":5,"nonce":7,"bids":[{"price":"100","size":"0"},{"price":"99","size":"3"}],"asks":[]}}"#);
        feed(r#"{"type":"update/order_book","order_book":{"begin_nonce":8,"nonce":9,"bids":[],"asks":[]}}"#);
        let kinds: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).map(|m| m.ev).collect();
        assert_eq!(kinds.len(), 4, "bbo+book, bbo+book, gap dropped");
        assert!(matches!(kinds[2], Event::Bbo { bid: 99.0, ask: 101.0, .. }));
        assert!(tokio::time::timeout(Duration::from_millis(10), gap.notified()).await.is_ok(), "gap must notify");
    }

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Lighter, market: Market::Perp, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn table(items: &[(i64, &str)]) -> HashMap<i64, Arc<str>> { items.iter().map(|(i, s)| (*i, Arc::from(*s))).collect() }
    fn frame(f: &mut impl FnMut(Frame), v: Value) { f(Frame::Text(&v.to_string())) }

    #[test]
    fn instruments_keep_active_perps_with_unified_base() {
        let v = json!({"order_books": [
            {"market_id": 104, "symbol": "BB", "market_type": "perp", "status": "active", "created_at": "1770318520249"},
            {"market_id": 7, "symbol": "OLD", "market_type": "perp", "status": "inactive", "created_at": "1"},
            {"market_id": 2048, "symbol": "ETH/USDC", "market_type": "spot", "status": "active", "created_at": "1"}]});
        let r = parse_instruments(&v);
        assert_eq!(r.len(), 1);
        let (id, i) = &r[0];
        assert_eq!((*id, &*i.symbol, i.base.as_str(), i.quote.as_str(), i.ct_val, i.funding_hours, i.listed_ms), (104, "BB", "BBX", "USDC", 1.0, Some(1), Some(1770318520249)));
    }

    #[test]
    fn all_frames_route_by_channel_id() {
        let t = table(&[(1, "ETH"), (2, "BTC")]);
        let m = collect(|e| {
            let mut books = HashMap::new();
            let mut f = |f: Frame| assert!(on_all(e, &t, &HashSet::new(), &mut books, &mut |_| panic!("no resubscribe"), f));
            frame(&mut f, json!({"type": "subscribed/order_book", "channel": "order_book:1", "timestamp": 5, "order_book": {"nonce": 5, "bids": [{"price": "100", "size": "1"}], "asks": [{"price": "101", "size": "2"}]}}));
            frame(&mut f, json!({"type": "update/trade", "channel": "trade:2", "timestamp": 6, "trades": [{"price": "50", "size": "1", "is_maker_ask": true, "ask_id": 9, "timestamp": 6}],
                "liquidation_trades": [{"price": "49", "size": "2", "is_maker_ask": false, "timestamp": 7}]}));
            frame(&mut f, json!({"type": "subscribed/trade", "channel": "trade:2", "trades": [{"price": "50", "size": "1", "is_maker_ask": true}]}));
            frame(&mut f, json!({"type": "update/market_stats", "channel": "market_stats:all", "timestamp": 8, "market_stats": {
                "1": {"market_id": 1, "mark_price": "100", "index_price": "100", "open_interest": "1000", "current_funding_rate": "0.01"},
                "99": {"market_id": 99, "mark_price": "1", "open_interest": "1"}}}));
            frame(&mut f, json!({"type": "update/trade", "channel": "trade:7", "trades": [{"price": "1", "size": "1"}]}));
        });
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, m.ev.kind())).collect();
        assert_eq!(got, [("ETH", "bbo"), ("ETH", "book"), ("BTC", "trade"), ("BTC", "trade"), ("BTC", "liq"), ("ETH", "mark"), ("ETH", "oi")]);
        assert!(Arc::ptr_eq(&m[0].symbol, &t[&1]) && Arc::ptr_eq(&m[2].symbol, &t[&2]));
        assert!(matches!(m[2].ev, Event::Trade { side: Side::Buy, .. }) && matches!(m[4].ev, Event::Liquidation { side: Side::Sell, .. }));
        assert!(matches!(m[6].ev, Event::OpenInterest { oi, oi_usd: Some(u) } if oi == 10.0 && u == 1000.0));
    }

    #[test]
    fn book_gap_resubscribes_that_market_only() {
        let t = table(&[(1, "ETH"), (2, "BTC")]);
        let mut sent = vec![];
        let book = |ty: &str, id: i64, begin: i64, nonce: i64| json!({"type": ty, "channel": format!("order_book:{id}"),
            "order_book": {"begin_nonce": begin, "nonce": nonce, "bids": [{"price": "100", "size": "1"}], "asks": [{"price": "101", "size": "1"}]}});
        let m = collect(|e| {
            let mut books = HashMap::new();
            let mut f = |f: Frame| assert!(on_all(e, &t, &HashSet::new(), &mut books, &mut |m| sent.push(m), f));
            frame(&mut f, book("subscribed/order_book", 1, 0, 5));
            frame(&mut f, book("subscribed/order_book", 2, 0, 20));
            frame(&mut f, book("update/order_book", 1, 8, 9)); // gap: dropped, 1 resubscribed
            frame(&mut f, book("update/order_book", 1, 9, 10)); // waiting for the snapshot: dropped, no second resubscribe
            frame(&mut f, book("update/order_book", 2, 20, 21));
            frame(&mut f, book("subscribed/order_book", 1, 0, 30));
            frame(&mut f, book("update/order_book", 1, 30, 31));
        });
        let got: Vec<_> = m.iter().filter_map(|m| match m.ev { Event::Book { snapshot, .. } => Some((&*m.symbol, snapshot)), _ => None }).collect();
        assert_eq!(got, [("ETH", true), ("BTC", true), ("BTC", false), ("ETH", true), ("ETH", false)]);
        assert_eq!(sent, [sub("unsubscribe", "order_book", 1), sub("subscribe", "order_book", 1)]);
    }

    #[test]
    fn too_many_messages_drops_the_session() {
        let t = table(&[(1, "ETH")]);
        let m = collect(|e| {
            let mut books = HashMap::new();
            let err = json!({"error": {"code": 30009, "message": "Too Many Websocket Messages!"}}).to_string();
            assert!(!on_all(e, &t, &HashSet::new(), &mut books, &mut |_| {}, Frame::Text(&err)));
            assert!(on_all(e, &t, &HashSet::new(), &mut books, &mut |_| {}, Frame::Text(r#"{"type":"pong"}"#)));
        });
        assert!(m.is_empty());
    }

    #[test]
    fn l3_markets_trades_give_order_fills() {
        let t = table(&[(1, "ETH"), (2, "BTC")]);
        let trade = |ch: &str| json!({"type": "update/trade", "channel": ch, "timestamp": 6,
            "trades": [{"price": "50", "size": "1", "is_maker_ask": true, "ask_id": 9, "bid_id": "8", "timestamp": 6}, {"price": "50", "size": "2", "is_maker_ask": false, "bid_id": "8", "timestamp": 6}]});
        let m = collect(|e| {
            let l3 = HashSet::from([2]);
            let mut f = |f: Frame| assert!(on_all(e, &t, &l3, &mut HashMap::new(), &mut |_| {}, f));
            frame(&mut f, trade("trade:1"));
            frame(&mut f, trade("trade:2"));
        });
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, m.ev.kind())).collect();
        assert_eq!(got, [("ETH", "trade"), ("ETH", "trade"), ("BTC", "trade"), ("BTC", "orderfill"), ("BTC", "trade"), ("BTC", "orderfill")]);
        assert!(matches!(m[3].ev, Event::OrderFill { id: 9, qty } if qty == 1.0) && matches!(m[5].ev, Event::OrderFill { id: 8, qty } if qty == 2.0));
    }

    #[test]
    fn orders_snapshot_parses_both_sides() {
        let v = json!({"bids": [{"order_index": 7, "price": "100", "remaining_base_amount": "0.5", "initial_base_amount": "1"}], "asks": []});
        let Event::Orders { bids, asks } = orders(&v) else { panic!() };
        assert_eq!((bids.len(), bids[0].id, bids[0].px, bids[0].qty, bids[0].initial, asks.len()), (1, 7, 100.0, 0.5, 1.0, 0));
    }

    #[test]
    fn l3_round_robin_within_its_share() {
        let ins = |s: &str| Instrument { symbol: s.into(), base: s.into(), quote: "USDC".into(), ct_val: 1.0, funding_hours: Some(1), listed_ms: None };
        let universe: Vec<_> = (0..20).map(|i| ins(&format!("C{i}"))).collect();
        let ids: HashMap<String, i64> = (0..20).filter(|i| *i != 3).map(|i| (format!("C{i}"), i as i64 + 100)).collect();
        // tier A: every other market; C3 has no id
        let tier_a: HashSet<Arc<str>> = (0..20).filter(|i| i % 2 == 1).map(|i| Arc::from(format!("C{i}").as_str())).collect();
        let l = l3_markets(&universe, &tier_a, &ids);
        assert_eq!(l.iter().map(|m| m.0).collect::<Vec<_>>(), [101, 105, 107, 109, 111, 113, 115, 117, 119]);
        // full set: L3_MARKETS markets, each one's snapshot once a minute, 12 requests a minute = 20% of Lighter's 60
        let all: HashSet<Arc<str>> = universe.iter().map(|i| i.symbol.clone()).collect();
        assert_eq!(l3_markets(&universe, &all, &ids).len(), L3_MARKETS);
        assert_eq!(L3_EVERY * L3_MARKETS as u32, Duration::from_secs(60));
        assert_eq!(60 / L3_EVERY.as_secs(), 12);
    }

    #[test]
    fn sixty_markets_per_socket() {
        let list: Vec<(i64, Arc<str>)> = (0..PER_CONN as i64).map(|i| (i, Arc::from("X"))).collect();
        assert_eq!(chans(&list).len(), 120);
        assert_eq!(215usize.div_ceil(PER_CONN), 4);
    }

    fn all(conn_tx: ConnTx) -> (All, mpsc::UnboundedReceiver<(Arc<Sock>, u64, Out)>) {
        let (q, q_rx) = mpsc::unbounded_channel();
        (All { e: Emit { ex: Exchange::Lighter, market: Market::Perp, tx: mpsc::channel(crate::TX_CAP).0 }, table: Default::default(), l3: Default::default(), q,
            next: Arc::new(Mutex::new(tokio::time::Instant::now())), conn_tx }, q_rx)
    }
    fn sock(a: &All, up: bool, list: Vec<(i64, Arc<str>)>) -> (Arc<Sock>, mpsc::UnboundedReceiver<String>) {
        let (dyn_tx, drx) = mpsc::unbounded_channel();
        (Arc::new(Sock { name: "lighter perp 0".into(), stats: false, list: Arc::new(Mutex::new(list)), table: a.table.clone(), up: AtomicBool::new(up), epoch: AtomicU64::new(0), dyn_tx }), drx)
    }
    fn msg(o: &Out) -> Option<&str> { match o { Out::Msg(m) => Some(m), Out::Up => None } }

    #[tokio::test]
    async fn add_appends_once_and_re_announces() {
        let (a, mut q_rx) = all(mpsc::unbounded_channel().0);
        a.table.write().unwrap().insert(1, "A".into());
        let ab = || Abort(tokio::spawn(async {}));
        let mut conns = vec![Conn { s: sock(&a, true, vec![(1, "A".into())]).0, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: s.into(), quote: "USDC".into(), ct_val: 1.0, funding_hours: Some(1), listed_ms: None };
        let ids = HashMap::from([("A".to_string(), 1), ("B".to_string(), 2)]);
        add_symbols(&a, &mut conns, vec![ins("A"), ins("B"), ins("C"), ins("B")], &ids);
        // A is known, C has no id, the second B is a duplicate: only B is appended, queued, then Up
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].s.list.lock().unwrap().len(), 2);
        let got: Vec<Option<String>> = std::iter::from_fn(|| q_rx.try_recv().ok()).map(|(_, _, o)| msg(&o).map(String::from)).collect();
        assert_eq!(got, [Some(sub("subscribe", "trade", 2)), Some(sub("subscribe", "order_book", 2)), None]);
    }

    #[tokio::test]
    async fn queue_paces_drops_dead_sessions_and_announces_after_the_list() {
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (a, q_rx) = all(ctx.clone());
        let (s, mut drx) = sock(&a, false, vec![(1, "A".into()), (2, "B".into())]);
        s.state(true, &a.q, &ctx); // epoch 1: 4 subscribes + Up queued
        s.state(false, &a.q, &ctx); // epoch 2: all of it stale
        s.state(true, &a.q, &ctx); // epoch 3
        let t0 = tokio::time::Instant::now();
        let fwd = tokio::spawn(forward(q_rx, a.next.clone(), ctx));
        let mut sent = vec![];
        for _ in 0..4 { sent.push(drx.recv().await.unwrap()) }
        assert_eq!(sent, chans(&s.list.lock().unwrap()));
        assert!(t0.elapsed() >= GAP * 3, "GAP apart");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let ev: Vec<_> = std::iter::from_fn(|| crx.try_recv().ok()).collect();
        let [ConnEvent::Down { .. }, ConnEvent::Up { symbols, kinds, .. }] = &ev[..] else { panic!("Down, then one Up") };
        assert_eq!((symbols.len(), *kinds), (2, KINDS));
        assert!(drx.try_recv().is_err() && crx.try_recv().is_err());
        fwd.abort();
    }
}

/// Recent REST history for the chart (one-minute candles); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `bars` candles of `tf` minutes; see `ex::history_until`.
/// /candles (resolution 1m/5m/15m/1h/4h, 500 per request, newest within the range; v = base volume,
/// no taker split) and /fundings (hourly, unsigned percent `rate` + `direction`, 500 hours per
/// request; the server caps count_back near 750). Perp only.
// ponytail: no public OI, long/short or taker history on Lighter; those stay empty
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let res = match tf { 1 => "1m", 5 => "5m", 15 => "15m", 60 => "1h", 240 => "4h", _ => anyhow::bail!("lighter has no {tf}m candles") };
    if sub.market != Market::Perp { return Ok(History::default()) }
    let Some(id) = market_id(&sub.base.to_uppercase()).await? else { return Ok(History::default()) };
    let (start, end) = window_tf_until(tf, bars, until);
    let step = tf as i64 * 60_000;
    let page = 500 * step;
    let pages = (start..=end).step_by(page as usize).map(|s| {
        let url = format!("{REST}/candles?market_id={id}&resolution={res}&start_timestamp={s}&end_timestamp={}&count_back=500", (s + page - 1).min(end + step - 1));
        async move { ws::get_json(&url).await }
    });
    // funding settles hourly, in seconds here; the server returns the newest `count_back` rows before
    // end_timestamp and ignores start_timestamp, so count_back is sized to each page (+1: pages lost
    // their edge row otherwise; the overlap is deduped below)
    const FPAGE: i64 = 500 * 3600;
    let (fstart, fend) = (start / 1000 - 3600, until.map_or_else(now_ms, |_| end + step - 1) / 1000);
    let fpages = (fstart..=fend).step_by(FPAGE as usize).map(|s| {
        let to = (s + FPAGE - 1).min(fend);
        let url = format!("{REST}/fundings?market_id={id}&resolution=1h&start_timestamp={s}&end_timestamp={to}&count_back={}", (to - s) / 3600 + 2);
        async move { ws::get_json(&url).await }
    });
    let (k, f) = tokio::join!(futures_util::future::try_join_all(pages), futures_util::future::try_join_all(fpages));
    let klines = k?.iter().flat_map(|v| v["c"].as_array().cloned().unwrap_or_default()).map(|c| Kline {
        t: c["t"].as_i64().unwrap_or(0), o: num(&c["o"]), h: num(&c["h"]), l: num(&c["l"]), c: num(&c["c"]), vol: num(&c["v"]), buy: None,
    }).collect();
    // percent -> fraction, like the live connector; direction "short" means shorts pay (negative)
    let mut funding: Vec<(i64, f64)> = f?.iter().flat_map(|v| v["fundings"].as_array().cloned().unwrap_or_default()).map(|r| {
        let sign = if r["direction"] == "short" { -1.0 } else { 1.0 };
        (r["timestamp"].as_i64().unwrap_or(0) * 1000, sign * num(&r["rate"]) / 100.0)
    }).filter(|(t, r)| r.is_finite() && *t >= fstart * 1000).collect();
    funding.sort_by_key(|x| x.0);
    funding.dedup_by_key(|x| x.0);
    Ok(History { klines: continuous_tf(klines, end, bars, tf), funding, ..Default::default() })
}
