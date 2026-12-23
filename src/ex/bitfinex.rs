//! Bitfinex: spot pairs (`tBTCUSD`, `tAVAX:USD`) and perpetual derivatives (`tBTCF0:USTF0`) on the public WS v2
//! (wss://api-pub.bitfinex.com/ws/2), REST v2 on api-pub.bitfinex.com.
//!
//! Every symbol takes two channels: `trades` and the raw book (`book`, prec R0, len 250): one entry per resting order
//! (id, price, signed amount; price 0 deletes). The connector keeps that order book and emits from it the L2 levels
//! (`Book` deltas of the touched prices), `Bbo` when the top moves and the best `TOP` orders per side as `Orders`
//! (exact L3, at most once a second per symbol). Public trades carry no maker order id, so there is no `OrderFill`.
//!
//! Limits (https://docs.bitfinex.com/docs/requirements-and-limitations, https://docs.bitfinex.com/docs/ws-general):
//! 20 connections a minute on api-pub (the governor opens at most 10), 25 channels per connection (ws-general says 30;
//! the lower one counts, we use 12), REST 10-90 requests a minute per endpoint (candles 30: the governor uses half).
//! Derivatives: mark / spot index / funding / OI of every contract from one `status/deriv?keys=ALL` call every 15 s;
//! liquidations from the `status` channel `liq:global` on its own socket. Funding is settled every 8 h.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WS: &str = "wss://api-pub.bitfinex.com/ws/2";
const REST: &str = "https://api-pub.bitfinex.com/v2";
/// half of the documented 25 channels per connection
const CHANS: usize = 12;
/// trades + raw book per symbol
const PER_CONN: usize = CHANS / 2;
/// orders per side of the raw book subscription (the largest `len`)
const LEN: usize = 250;
/// orders per side in `Event::Orders`
const TOP: usize = 50;
/// `Orders` at most this often per symbol (ms)
const ORDERS_EVERY: i64 = 1000;
/// `ORDERS_EVERY` stretched by the governor's allowance for order-level extras (A18); none while the breaker is open
fn orders_every(ex: Exchange) -> i64 { let a = crate::budget::allowance(ex); if a > 0.0 { (ORDERS_EVERY as f64 / a) as i64 } else { i64::MAX / 2 } }
const KINDS: &[&str] = &["trade", "book", "bbo", "orders"];
const LIQ_KINDS: &[&str] = &["liq"];
/// conf flag TIMESTAMP: every data message ends with the server's ms timestamp
const CONF: &str = r#"{"event":"conf","flags":32768}"#;

/// Bitfinex currency codes that differ from the unified ones (`pub:map:currency:sym`, minus its renames such as
/// TON -> GRAM that would leave the venue out of the base).
const CODES: &[(&str, &str)] = &[("UST", "USDT"), ("UDC", "USDC"), ("ALG", "ALGO"), ("ATO", "ATOM"), ("BCHN", "BCH"),
    ("DSH", "DASH"), ("IOT", "IOTA"), ("WBT", "WBTC"), ("OPX", "OP"), ("LIFIII", "LIF3")];
fn unified(code: &str) -> &str { CODES.iter().find(|c| c.0 == code).map_or(code, |c| c.1) }
fn native(code: &str) -> &str { CODES.iter().find(|c| c.1 == code).map_or(code, |c| c.0) }

/// "BTCUSD" -> (BTC, USD); "AVAX:USD" -> (AVAX, USD); "BTCF0:USTF0" -> (BTC, UST)
fn split(pair: &str) -> Option<(&str, &str)> {
    let (b, q) = match pair.split_once(':') { Some(x) => x, None if pair.len() == 6 => pair.split_at(3), None => return None };
    Some((b.strip_suffix("F0").unwrap_or(b), q.strip_suffix("F0").unwrap_or(q)))
}

/// The venue symbol of (base, quote): three-letter codes concatenate, longer ones take a colon; perps are `F0`.
fn symbol(market: Market, base: &str, quote: &str) -> String {
    let (b, q) = (native(base), native(quote));
    match market {
        Market::Perp => format!("t{b}F0:{q}F0"),
        _ if b.len() == 3 && q.len() == 3 => format!("t{b}{q}"),
        _ => format!("t{b}:{q}"),
    }
}

fn tf_name(tf: u32) -> &'static str { match tf { 5 => "5m", 15 => "15m", 60 => "1h", 240 => "4h", _ => "1m" } }

// ------------------------------------------------------------------ order book

/// Price as an ordered integer (Bitfinex quotes 5 significant digits; 1e-9 resolves sub-satoshi prices).
fn pkey(px: f64) -> i64 { (px * 1e9).round() as i64 }

/// One symbol's raw book: orders by (price key, arrival) per side, so a level's queue is in arrival order.
#[derive(Default)]
struct Orders {
    bids: BTreeMap<(i64, u64), (f64, f64, f64, u64)>,
    asks: BTreeMap<(i64, u64), (f64, f64, f64, u64)>,
    /// id -> (bid, price key, arrival)
    ids: HashMap<u64, (bool, i64, u64)>,
    next: u64,
    bbo: (f64, f64, f64, f64),
    dirty: bool,
    sent: i64,
}

impl Orders {
    fn side(&mut self, bid: bool) -> &mut BTreeMap<(i64, u64), (f64, f64, f64, u64)> { if bid { &mut self.bids } else { &mut self.asks } }
    fn level(&self, bid: bool, k: i64) -> f64 { (if bid { &self.bids } else { &self.asks }).range((k, 0)..=(k, u64::MAX)).map(|(_, o)| o.1).sum() }
    fn remove(&mut self, id: u64, touched: &mut Vec<(bool, i64, f64)>) {
        let Some((bid, k, n)) = self.ids.remove(&id) else { return };
        if let Some(o) = self.side(bid).remove(&(k, n)) { touched.push((bid, k, o.0)) }
    }
    /// One raw book entry: (id, price, signed amount; bids positive), price 0 deletes. Adds the touched levels.
    fn apply(&mut self, id: u64, px: f64, amt: f64, touched: &mut Vec<(bool, i64, f64)>) {
        if px == 0.0 || amt == 0.0 { return self.remove(id, touched) }
        let (bid, k, q) = (amt > 0.0, pkey(px), amt.abs());
        match self.ids.get(&id).copied() {
            // same price and side: the order keeps its place
            Some((b, k0, n)) if b == bid && k0 == k => { if let Some(o) = self.side(bid).get_mut(&(k, n)) { o.1 = q } }
            prev => {
                let initial = prev.and_then(|(b, k0, n)| (if b { &self.bids } else { &self.asks }).get(&(k0, n)).map(|o| o.2)).unwrap_or(q);
                self.remove(id, touched);
                self.next += 1;
                let n = self.next;
                self.side(bid).insert((k, n), (px, q, initial, id));
                self.ids.insert(id, (bid, k, n));
            }
        }
        touched.push((bid, k, px));
        // the venue keeps LEN orders per side; one pushed past the edge is gone from its window
        while self.bids.len() > LEN { let ((k, _), o) = self.bids.pop_first().unwrap(); self.ids.remove(&o.3); touched.push((true, k, o.0)) }
        while self.asks.len() > LEN { let ((k, _), o) = self.asks.pop_last().unwrap(); self.ids.remove(&o.3); touched.push((false, k, o.0)) }
    }
    /// L2 levels of the touched prices (qty 0 = gone), deduplicated
    fn levels(&self, touched: &[(bool, i64, f64)]) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
        let (mut bids, mut asks, mut seen) = (vec![], vec![], HashSet::new());
        for &(bid, k, px) in touched {
            if !seen.insert((bid, k)) { continue }
            let l = (px, self.level(bid, k));
            if bid { bids.push(l) } else { asks.push(l) }
        }
        (bids, asks)
    }
    fn all_levels(&self, bid: bool) -> Vec<(f64, f64)> {
        let mut out: Vec<(f64, f64)> = vec![];
        let mut last = None;
        let it: Box<dyn Iterator<Item = (&(i64, u64), &(f64, f64, f64, u64))>> = if bid { Box::new(self.bids.iter().rev()) } else { Box::new(self.asks.iter()) };
        for (&(k, _), o) in it {
            if last == Some(k) { out.last_mut().unwrap().1 += o.1 } else { out.push((o.0, o.1)); last = Some(k) }
        }
        out
    }
    fn top(&self) -> (f64, f64, f64, f64) {
        let lv = |bid: bool| {
            let k = if bid { self.bids.keys().next_back() } else { self.asks.keys().next() };
            k.map_or((0.0, 0.0), |&(k, n)| ((if bid { &self.bids } else { &self.asks })[&(k, n)].0, self.level(bid, k)))
        };
        let ((b, bq), (a, aq)) = (lv(true), lv(false));
        (b, bq, a, aq)
    }
    /// the best TOP orders per side, best first, queue order inside a level
    fn resting(&self) -> (Vec<l3::Resting>, Vec<l3::Resting>) {
        let r = |(&(_, n), o): (&(i64, u64), &(f64, f64, f64, u64))| l3::Resting { id: o.3, px: o.0, qty: o.1, initial: o.2, seq: n };
        // bids: best price first, inside a level the earliest order first
        let (mut bids, mut last) = (vec![], None);
        for k in self.bids.keys().rev().map(|x| x.0) {
            if last == Some(k) { continue }
            last = Some(k);
            bids.extend(self.bids.range((k, 0)..=(k, u64::MAX)).take(TOP - bids.len()).map(r));
            if bids.len() == TOP { break }
        }
        (bids, self.asks.iter().take(TOP).map(r).collect())
    }
}

/// Emits L2 deltas, Bbo on change and marks Orders due after `touched` levels moved.
fn emit_book(e: &Emit, sym: &Arc<str>, ob: &mut Orders, ts: i64, snapshot: bool, touched: &[(bool, i64, f64)], every: i64) {
    let (bids, asks) = if snapshot { (ob.all_levels(true), ob.all_levels(false)) } else { ob.levels(touched) };
    if !snapshot && bids.is_empty() && asks.is_empty() { return }
    e.send_arc(sym, ts, Event::Book { snapshot, bids, asks });
    let top = ob.top();
    if top != ob.bbo && top.0 > 0.0 && top.2 > 0.0 {
        ob.bbo = top;
        e.send_arc(sym, ts, Event::Bbo { bid: top.0, bid_qty: top.1, ask: top.2, ask_qty: top.3 });
    }
    ob.dirty = true;
    let now = now_ms();
    if snapshot || now - ob.sent >= every { send_orders(e, sym, ob, now) }
}

fn send_orders(e: &Emit, sym: &Arc<str>, ob: &mut Orders, now: i64) {
    let (bids, asks) = ob.resting();
    e.send_arc(sym, 0, Event::Orders { bids, asks });
    (ob.dirty, ob.sent) = (false, now);
}

// ------------------------------------------------------------------ frames

enum Ch { Trades(Arc<str>, bool), Book(Arc<str>), Liq(bool) }

/// One session's state; a new session (the server's `info` greeting) starts over.
#[derive(Default)]
struct St { chans: HashMap<i64, Ch>, books: HashMap<Arc<str>, Orders>, flushed: i64, every: i64 }

/// Frames of one socket. `list` holds the socket's symbols (the Arcs `send_arc` takes); on the liquidation socket it
/// is the perp universe, which filters the global feed (it also carries margin positions of spot pairs).
fn on_frame(e: &Emit, list: &List, st: &mut St, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    if let Some(ev) = v["event"].as_str() {
        match ev {
            "info" if v.get("version").is_some() => *st = St::default(),
            "info" => eprintln!("[bitfinex] info {}: {}", v["code"], v["msg"]),
            "subscribed" => {
                let Some(id) = v["chanId"].as_i64() else { return };
                let ch = match v["channel"].as_str() {
                    Some("status") => Ch::Liq(false),
                    Some(c) => {
                        let Some(sym) = v["symbol"].as_str().and_then(|s| known(list, s)) else { return };
                        if c == "trades" { Ch::Trades(sym, false) } else { Ch::Book(sym) }
                    }
                    None => return,
                };
                st.chans.insert(id, ch);
            }
            "error" => eprintln!("[bitfinex {:?}] error {}: {} {}", e.market, v["code"], v["msg"], v["symbol"]),
            _ => {}
        }
        return;
    }
    let Some(a) = v.as_array() else { return };
    let Some(ch) = a.first().and_then(Value::as_i64).and_then(|id| st.chans.get_mut(&id)) else { return };
    let ts = a.last().and_then(Value::as_i64).unwrap_or(0);
    match ch {
        Ch::Trades(sym, started) => {
            // the first message is the recent-trades snapshot: history, not new prints
            if a[1].is_array() { *started = true; return }
            if a[1] != "te" || !*started { return }
            let tr = &a[2];
            let amt = num(&tr[2]);
            e.send_arc(sym, tr[1].as_i64().unwrap_or(ts), Event::Trade { px: num(&tr[3]), qty: amt.abs(), side: if amt < 0.0 { Side::Sell } else { Side::Buy } });
        }
        Ch::Book(sym) => {
            let Some(rows) = a[1].as_array() else { return };
            let ob = st.books.entry(sym.clone()).or_default();
            let mut touched = vec![];
            let snapshot = rows.first().is_some_and(Value::is_array);
            if snapshot {
                *ob = Orders::default();
                for r in rows { ob.apply(r[0].as_u64().unwrap_or(0), num(&r[1]), num(&r[2]), &mut touched) }
            } else {
                ob.apply(rows[0].as_u64().unwrap_or(0), num(&rows[1]), num(&rows[2]), &mut touched);
            }
            emit_book(e, sym, ob, ts, snapshot, &touched, st.every);
        }
        Ch::Liq(started) => {
            // ponytail: the first message after subscribing is taken as a snapshot of past liquidations and skipped
            if !*started { *started = true; return }
            for l in a[1].as_array().into_iter().flatten() {
                // IS_MATCH 0 = the liquidation trigger (one per position); 1 = its market executions
                if l[8].as_i64() != Some(0) { continue }
                let Some(sym) = l[4].as_str().and_then(|s| known(list, s)) else { continue };
                let amt = num(&l[5]);
                // a long position (amount > 0) is liquidated by a sell; a position the system takes over (IS_MARKET_SOLD 1)
                // has no LIQUIDATION_PRICE, so its BASE_PRICE stands in
                // ponytail: base price as the price of system takeovers; their execution price is not published
                let px = opt_num(&l[11]).unwrap_or_else(|| num(&l[6]));
                e.send_arc(&sym, l[2].as_f64().map_or(ts, |t| t as i64), Event::Liquidation { px, qty: amt.abs(), side: if amt > 0.0 { Side::Sell } else { Side::Buy } });
            }
        }
    }
    // due Orders go out on the socket's next frame after a second (heartbeats come every 15 s per channel)
    let now = now_ms();
    if now - st.flushed >= ORDERS_EVERY {
        st.flushed = now;
        st.every = orders_every(e.ex);
        let every = st.every;
        for (sym, ob) in st.books.iter_mut().filter(|(_, o)| o.dirty && now - o.sent >= every) { send_orders(e, sym, ob, now) }
    }
}

// ------------------------------------------------------------------ REST

/// Mark / index / hourly funding / OI rows of `status/deriv` for the symbols in `want`.
fn status_rows(e: &Emit, want: &HashMap<&str, Arc<str>>, v: &Value) {
    for r in v.as_array().into_iter().flatten() {
        let Some(sym) = r[0].as_str().and_then(|s| want.get(s)) else { continue };
        let ts = r[1].as_i64().unwrap_or(0);
        if let Some(mark) = opt_num(&r[15]) {
            e.send_arc(sym, ts, Event::Mark { mark, index: opt_num(&r[4]), funding: opt_num(&r[12]).map(|f| f / 8.0), next_funding_ms: r[8].as_i64() });
        }
        if let Some(oi) = opt_num(&r[18]) { e.send_arc(sym, ts, Event::OpenInterest { oi, oi_usd: None }) }
    }
}

/// Polls `status/deriv` every 15 s at P1 (4 of the 15 a minute P1 may use on api-pub).
async fn poll_status(e: Emit, syms: Vec<Arc<str>>, keys: String) {
    let want: HashMap<&str, Arc<str>> = syms.iter().map(|s| (&**s, s.clone())).collect();
    let url = format!("{REST}/status/deriv?keys={keys}");
    ws::poll("bitfinex status".into(), Duration::from_secs(15), || async {
        status_rows(&e, &want, &ws::get_json_w(&url, 1).await?);
        Ok(())
    }).await
}

pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// Candles (`trade:<tf>:<sym>`, up to 10,000 a call), and for perps OI and settled funding from `status/deriv/<sym>/hist`
/// (about one sample a minute, 5,000 a call: longer windows get their newest 5,000 samples only).
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let sym = symbol(sub.market, &sub.base, &sub.quote);
    let (start, end) = window_tf_until(tf, bars, until);
    let url = format!("{REST}/candles/trade:{}:{sym}/hist?start={start}&end={end}&limit={}&sort=1", tf_name(tf), bars.min(10_000));
    let mut h = History { klines: parse_candles(&ws::get_json_w(&url, 1).await?), ..Default::default() };
    if sub.market == Market::Perp {
        let url = format!("{REST}/status/deriv/{sym}/hist?start={start}&end={}&limit=5000&sort=1", end + tf as i64 * 60_000 - 1);
        (h.oi, h.funding) = parse_status_hist(&ws::get_json_w(&url, 1).await?);
    }
    h.klines = continuous_tf(h.klines, end, bars, tf);
    Ok(h)
}

/// [MTS, OPEN, CLOSE, HIGH, LOW, VOLUME]
fn parse_candles(v: &Value) -> Vec<Kline> {
    v.as_array().into_iter().flatten().filter_map(|c| Some(Kline { t: c[0].as_i64()?, o: num(&c[1]), c: num(&c[2]), h: num(&c[3]), l: num(&c[4]), vol: num(&c[5]), buy: None })).collect()
}

/// status history rows (ascending) -> (OI every 5 minutes, hourly funding at each settlement: the CURRENT_FUNDING
/// in force before the event at NEXT_FUNDING_EVT_MTS).
/// ponytail: funding follows the venue's CURRENT_FUNDING field (as the stream's Mark.funding does), read as the
/// rate of the 8 h period ending at the next event
fn parse_status_hist(v: &Value) -> (Vec<(i64, f64)>, Vec<(i64, f64)>) {
    let (mut oi, mut funding): (Vec<(i64, f64)>, Vec<(i64, f64)>) = (vec![], vec![]);
    for r in v.as_array().into_iter().flatten() {
        let Some(t) = r[0].as_i64() else { continue };
        let b = t / 300_000 * 300_000;
        if let Some(x) = opt_num(&r[17]).filter(|_| oi.last().is_none_or(|l| l.0 < b)) { oi.push((b, x)) }
        if let (Some(evt), Some(f)) = (r[7].as_i64(), opt_num(&r[11])) {
            match funding.last_mut() { Some(l) if l.0 == evt => l.1 = f / 8.0, _ => funding.push((evt, f / 8.0)) }
        }
    }
    // the period still running at the last sample has not settled yet
    let last = v.as_array().and_then(|a| a.last()).and_then(|r| r[0].as_i64()).unwrap_or(i64::MIN);
    funding.retain(|p| p.0 <= last);
    (oi, funding)
}

// ------------------------------------------------------------------ instruments

/// Spot = `pub:list:pair:exchange`, perp = `pub:list:pair:futures` (both list only active pairs); TEST pairs left out.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    let list = match market { Market::Spot => "exchange", Market::Perp => "futures", _ => return Ok(vec![]) };
    Ok(parse_instruments(market, &ws::get_json_w(&format!("{REST}/conf/pub:list:pair:{list}"), 1).await?))
}

fn parse_instruments(market: Market, v: &Value) -> Vec<Instrument> {
    v[0].as_array().into_iter().flatten().filter_map(|p| {
        let p = p.as_str()?;
        if p.starts_with("TEST") { return None }
        let (b, q) = split(p)?;
        Some(Instrument { symbol: format!("t{p}").as_str().into(), base: alias::unified_base(Exchange::Bitfinex, unified(b)), quote: unified(q).into(),
            ct_val: 1.0, funding_hours: (market == Market::Perp).then_some(8), listed_ms: None })
    }).collect()
}

// ------------------------------------------------------------------ sockets

/// one connection's symbols: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;

fn known(list: &List, s: &str) -> Option<Arc<str>> { list.lock().unwrap().iter().find(|x| &***x == s).cloned() }

fn sub_msgs(list: &[Arc<str>]) -> Vec<String> {
    list.iter().flat_map(|s| [
        json!({"event": "subscribe", "channel": "trades", "symbol": &**s}).to_string(),
        json!({"event": "subscribe", "channel": "book", "symbol": &**s, "prec": "R0", "len": LEN.to_string()}).to_string(),
    ]).collect()
}

struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

/// One socket; dropping it aborts its tasks
struct Conn { name: Arc<str>, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

/// `liq`: the liquidation socket (its list is the perp universe, used to filter the global feed and for Up).
fn conn(e: &Emit, name: String, symbols: Vec<Arc<str>>, liq: bool, paced: bool, conn_tx: &ConnTx) -> Conn {
    let name: Arc<str> = name.into();
    let list: List = Arc::new(Mutex::new(symbols));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (st_tx, mut st_rx) = mpsc::unbounded_channel::<bool>();
    let up = Arc::new(AtomicBool::new(false));
    let (n, l, u, ctx) = (name.clone(), list.clone(), up.clone(), conn_tx.clone());
    let kinds = if liq { LIQ_KINDS } else { KINDS };
    let watch = tokio::spawn(async move {
        while let Some(s) = st_rx.recv().await {
            u.store(s, Ordering::Relaxed);
            let _ = ctx.send(if s { ConnEvent::Up { name: n.clone(), symbols: l.lock().unwrap().clone().into(), kinds, recv: now_ms() } } else { ConnEvent::Down { name: n.clone(), recv: now_ms() } });
        }
    });
    let l = list.clone();
    let mut sp = Spec::new(name.to_string(), WS).send_gap(Duration::from_millis(100)).sub(CONF)
        .ping(Duration::from_secs(30), r#"{"event":"ping","cid":1}"#).state(st_tx);
    sp = if liq { sp.sub(json!({"event": "subscribe", "channel": "status", "key": "liq:global"}).to_string()) } else { sp.dynamic(move || sub_msgs(&l.lock().unwrap()), dyn_rx) };
    if paced { sp = sp.paced() }
    let (e, l) = (e.clone(), list.clone());
    let mut st = St::default();
    let run = tokio::spawn(ws::run(sp, move |f| on_frame(&e, &l, &mut st, f)));
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(watch)] }
}

/// One base (direct mode): one socket for its symbol, plus the status poll on perps.
pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    if !matches!(sub.market, Market::Spot | Market::Perp) { return vec![] }
    let e = Emit { ex: Exchange::Bitfinex, market: sub.market, tx };
    let sym: Arc<str> = symbol(sub.market, &sub.base, &sub.quote).into();
    let (conn_tx, _) = mpsc::unbounded_channel();
    let c = conn(&e, format!("bitfinex {:?} {}", sub.market, sym).to_lowercase(), vec![sym.clone()], false, false, &conn_tx);
    let mut tasks = vec![tokio::spawn(async move { let _c = c; std::future::pending::<()>().await })];
    if sub.market == Market::Perp { tasks.push(tokio::spawn(poll_status(e, vec![sym.clone()], sym.to_string()))) }
    tasks
}

/// Whole market of Bitfinex spot or perp: `PER_CONN` symbols per paced socket (trades + raw book each); perps add the
/// `liq:global` socket and the 15 s status poll (mark / funding / OI, no ConnEvent: the server announces it).
/// `tier_a` is unused: every symbol gets the full raw book.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, _tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Spot | Market::Perp) { return Handle::empty() }
    let e = Emit { ex: Exchange::Bitfinex, market, tx };
    let mut seen = HashSet::new();
    let symbols: Vec<Arc<str>> = universe.into_iter().filter(|i| seen.insert(i.symbol.clone())).map(|i| i.symbol).collect();
    let m = format!("{market:?}").to_lowercase();
    let mut conns: Vec<Conn> = symbols.chunks(PER_CONN).enumerate().map(|(i, c)| conn(&e, format!("bitfinex {m} {i}"), c.to_vec(), false, true, &conn_tx)).collect();
    let mut tasks = vec![];
    let liq = (market == Market::Perp).then(|| {
        tasks.push(tokio::spawn(poll_status(e.clone(), symbols.clone(), "ALL".into())));
        conn(&e, "bitfinex perp liq".into(), symbols.clone(), true, true, &conn_tx)
    });
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    tasks.push(tokio::spawn(async move {
        let _liq = liq;
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &conn_tx) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    }));
    Handle { add, remove: None, tasks }
}

/// New instruments: appended to the last socket with room (their subscribes sent, Up again with the whole list), else
/// a new paced socket.
/// ponytail: the liquidation filter and the status poll keep the start universe; a new perp's liq / mark / OI wait
/// for the next restart
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, conn_tx: &ConnTx) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    let m = format!("{:?}", e.market).to_lowercase();
    for i in new {
        if conns.iter().any(|c| c.list.lock().unwrap().contains(&i.symbol)) { continue }
        match conns.last().filter(|c| c.list.lock().unwrap().len() < PER_CONN) {
            Some(c) => {
                c.list.lock().unwrap().push(i.symbol.clone());
                if conns.len() <= n0 { fresh.entry(conns.len() - 1).or_default().push(i.symbol) }
            }
            None => { let n = conns.len(); conns.push(conn(e, format!("bitfinex {m} {n}"), vec![i.symbol], false, true, conn_tx)) }
        }
    }
    for (c, syms) in fresh {
        let c = &conns[c];
        for s in sub_msgs(&syms) { let _ = c.dyn_tx.send(s); }
        if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.list.lock().unwrap().clone().into(), kinds: KINDS, recv: now_ms() }); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(market: Market, f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Bitfinex, market, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn list(items: &[&str]) -> List { Arc::new(Mutex::new(items.iter().map(|s| Arc::from(*s)).collect())) }
    /// frames recorded from api-pub on 2026-10-29 (BTC perp socket, then the liq:global socket), snapshots cut short
    const FIXTURE: &str = include_str!("testdata/bitfinex.jsonl");

    #[test]
    fn instruments_map_codes_skip_test_pairs_and_build_symbols() {
        let spot = parse_instruments(Market::Spot, &json!([["AAVE:USD", "ADAUST", "BCHN:USD", "TESTBTC:TESTUSD", "BTCUSD", "ALGUSD"]]));
        let got: Vec<_> = spot.iter().map(|i| (&*i.symbol, i.base.as_str(), i.quote.as_str())).collect();
        assert_eq!(got, [("tAAVE:USD", "AAVE", "USD"), ("tADAUST", "ADA", "USDT"), ("tBCHN:USD", "BCH", "USD"), ("tBTCUSD", "BTC", "USD"), ("tALGUSD", "ALGO", "USD")]);
        assert!(spot.iter().all(|i| i.ct_val == 1.0 && i.funding_hours.is_none()));
        let perp = parse_instruments(Market::Perp, &json!([["BTCF0:USTF0", "ALGF0:USTF0", "TESTBTCF0:TESTUSDTF0", "ETHF0:BTCF0", "EUROPE50IXF0:USTF0"]]));
        let got: Vec<_> = perp.iter().map(|i| (&*i.symbol, i.base.as_str(), i.quote.as_str(), i.funding_hours)).collect();
        assert_eq!(got, [("tBTCF0:USTF0", "BTC", "USDT", Some(8)), ("tALGF0:USTF0", "ALGO", "USDT", Some(8)), ("tETHF0:BTCF0", "ETH", "BTC", Some(8)), ("tEUROPE50IXF0:USTF0", "EUROPE50IX", "USDT", Some(8))]);
        // direct mode builds the same names back from the unified ones
        for i in spot.iter().chain(&perp) {
            let m = if i.funding_hours.is_some() { Market::Perp } else { Market::Spot };
            assert_eq!(symbol(m, &i.base, &i.quote), &*i.symbol);
        }
    }

    #[test]
    fn subscriptions_fit_half_the_channel_cap() {
        let l: Vec<Arc<str>> = (0..PER_CONN).map(|i| Arc::from(format!("tC{i}USD").as_str())).collect();
        let m: Vec<Value> = sub_msgs(&l).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        assert_eq!(m.len(), CHANS);
        assert!(CHANS * 2 <= 25);
        assert_eq!((&m[0]["channel"], &m[1]["channel"], &m[1]["prec"], &m[1]["len"]), (&json!("trades"), &json!("book"), &json!("R0"), &json!("250")));
        // today's universes: 194 spot pairs (3 TEST) and 94 futures (15 TEST); perps add the liq socket
        assert_eq!((191usize.div_ceil(PER_CONN), 79usize.div_ceil(PER_CONN) + 1), (32, 15));
    }

    #[test]
    fn recorded_frames_give_trades_levels_bbo_orders_and_liquidations() {
        let l = list(&["tBTCF0:USTF0", "tAVAXF0:USTF0"]);
        let mut st = St::default();
        let mut lines: Vec<&str> = FIXTURE.lines().collect();
        // a trigger after the subscribe-time row (the doc's layout: IS_MATCH 0, with a liquidation price), then its execution
        lines.push(r#"[2351,[["pos",194805300,1793291200000,null,"tAVAXF0:USTF0",3.5,9.1,null,0,0,null,8.2]],1793291200001]"#);
        lines.push(r#"[2351,[["pos",194805300,1793291200005,null,"tAVAXF0:USTF0",3.5,9.1,null,1,0,null,8.2]],1793291200006]"#);
        let m = collect(Market::Perp, |e| for t in &lines { on_frame(e, &l, &mut st, Frame::Text(t)) });
        let trades: Vec<_> = m.iter().filter_map(|x| match x.ev { Event::Trade { px, qty, side } => Some((x.ts, px, qty, side)), _ => None }).collect();
        // the snapshot and the "tu" repeats are not prints
        assert_eq!(trades, [(1793291105561, 81509.0, 0.00073776, Side::Buy), (1793291109667, 81515.0, 0.00107219, Side::Buy)]);
        let books: Vec<_> = m.iter().filter_map(|x| match &x.ev { Event::Book { snapshot, bids, asks } => Some((*snapshot, bids.clone(), asks.clone())), _ => None }).collect();
        assert_eq!(books[0], (true, vec![(81504.0, 0.03684656), (81498.0, 0.00030999), (81487.0, 0.03685447)], vec![(81519.0, 0.21277785), (81526.0, 0.01), (81530.0, 0.21277785)]));
        // deletes of orders outside the cut snapshot touch nothing; each new order is one level delta
        assert_eq!(books[1..], [(false, vec![(81387.0, 0.008)], vec![]), (false, vec![(78909.0, 0.12174354)], vec![]), (false, vec![], vec![(81550.0, 0.1098572)])]);
        let bbo: Vec<_> = m.iter().filter(|x| matches!(x.ev, Event::Bbo { .. })).collect();
        assert!(matches!(bbo[..], [Msg { ev: Event::Bbo { bid: 81504.0, ask: 81519.0, .. }, .. }]));
        let Some(Event::Orders { bids, asks }) = m.iter().map(|x| &x.ev).find(|e| matches!(e, Event::Orders { .. })) else { panic!("no Orders") };
        assert_eq!(bids.iter().map(|o| (o.id, o.px)).collect::<Vec<_>>(), [(247549735613, 81504.0), (247539286001, 81498.0), (247549735549, 81487.0)]);
        assert_eq!(asks[0].id, 247549735365);
        let liq: Vec<_> = m.iter().filter_map(|x| match x.ev { Event::Liquidation { px, qty, side } => Some((&*x.symbol, px, qty, side)), _ => None }).collect();
        // the subscribe-time row is history; the execution row (IS_MATCH 1) repeats the trigger
        assert_eq!(liq, [("tAVAXF0:USTF0", 8.2, 3.5, Side::Sell)]);
        // a new session starts over: the old channel ids mean nothing
        let m = collect(Market::Perp, |e| for t in [lines[0], r#"[440951,"te",[1,2,3.0,4.0],5]"#] { on_frame(e, &l, &mut st, Frame::Text(t)) });
        assert!(m.is_empty());
    }

    #[test]
    fn raw_book_keeps_queue_order_amends_and_the_window() {
        let mut o = Orders::default();
        let mut t = vec![];
        o.apply(1, 100.0, 1.0, &mut t);
        o.apply(2, 100.0, 2.0, &mut t);
        o.apply(3, 101.0, -1.0, &mut t);
        // a size change keeps the place; a new price goes to the back of its level, keeping the first size as initial
        o.apply(1, 100.0, 0.5, &mut t);
        o.apply(4, 100.0, 1.0, &mut t);
        o.apply(2, 99.0, 2.0, &mut t);
        let (bids, asks) = o.resting();
        assert_eq!(bids.iter().map(|r| (r.id, r.px, r.qty, r.initial)).collect::<Vec<_>>(), [(1, 100.0, 0.5, 1.0), (4, 100.0, 1.0, 1.0), (2, 99.0, 2.0, 2.0)]);
        assert_eq!((asks.len(), o.top()), (1, (100.0, 1.5, 101.0, 1.0)));
        // an order moved out of a level reports both levels
        t.clear();
        o.apply(4, 98.0, 1.0, &mut t);
        assert_eq!(o.levels(&t), (vec![(100.0, 0.5), (98.0, 1.0)], vec![]));
        // the window: past LEN orders a side loses its worst one (the venue no longer reports it)
        for i in 0..LEN as u64 { o.apply(100 + i, 50.0 - i as f64 * 0.01, 1.0, &mut t) }
        assert_eq!((o.bids.len(), o.ids.len()), (LEN, LEN + 1));
        assert!(o.bids.keys().next().unwrap().0 > pkey(50.0 - (LEN - 1) as f64 * 0.01));
        t.clear();
        o.apply(1, 0.0, -1.0, &mut t);
        assert_eq!(o.levels(&t), (vec![(100.0, 0.0)], vec![]));
    }

    #[test]
    fn status_rows_and_history_parse() {
        // recorded 2026-10-29: status/deriv?keys=tBTCF0:USTF0 (the row) and its /hist (the same row without the key)
        let row = json!([1793290525000i64, null, 81753.91815342, 81688, null, 60752727.23092484, null, 1793318400000i64, 0.00002114, 294, null, 0.00016938, null, null, 81689.1084, null, null, 9228.04040153, null, null, null, 0.0005, 0.0025]);
        let mut keyed = row.as_array().unwrap().clone();
        keyed.insert(0, json!("tBTCF0:USTF0"));
        let sym: Arc<str> = "tBTCF0:USTF0".into();
        let want: HashMap<&str, Arc<str>> = [("tBTCF0:USTF0", sym.clone())].into();
        let m = collect(Market::Perp, |e| status_rows(e, &want, &json!([keyed, ["tETHF0:USTF0", 1]])));
        assert!(matches!(m[0].ev, Event::Mark { mark, index: Some(i), funding: Some(f), next_funding_ms: Some(1793318400000) } if mark == 81689.1084 && i == 81688.0 && (f - 0.00016938 / 8.0).abs() < 1e-15));
        assert!(matches!(m[1].ev, Event::OpenInterest { oi, .. } if oi == 9228.04040153));
        assert_eq!((m.len(), m[0].ts), (2, 1793290525000));
        let mut later = row.clone();
        later[0] = json!(1793318460000i64);
        later[7] = json!(1793347200000i64);
        let (oi, funding) = parse_status_hist(&json!([row, row, later]));
        assert_eq!(oi.iter().map(|p| p.0).collect::<Vec<_>>(), [1793290500000, 1793318400000]);
        // the period that settles after the last sample is left out
        assert_eq!(funding, [(1793318400000, 0.00016938 / 8.0)]);
        let k = parse_candles(&json!([[1793290500000i64, 81726, 81702, 81746, 81702, 0.1606261]]));
        assert_eq!((k[0].o, k[0].c, k[0].h, k[0].l, k[0].vol), (81726.0, 81702.0, 81746.0, 81702.0, 0.1606261));
    }
}
