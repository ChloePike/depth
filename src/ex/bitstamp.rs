//! Bitstamp spot on WS v2 (wss://ws.bitstamp.net), REST v2 on www.bitstamp.net.
//!
//! Every market takes two channels: `live_trades_<m>` (Trade, plus `OrderFill` for the resting order it hit: trades
//! carry both order ids) and `detail_order_book_<m>`, a full snapshot of the top 100 orders per side with their ids
//! on every book change. From that snapshot come the L2 `Book` (orders summed per price, snapshot = replace), `Bbo`
//! when the top moves and `Orders` (exact L3, at most once a second per market).
//! `live_orders_<m>` (each order's created / changed / deleted event) is not used: it has no snapshot, and the
//! unified model carries order-level books only as top-of-book replacements (`Event::Orders`), which the detail
//! book already is.
//!
//! Limits (https://www.bitstamp.net/websocket/v2/, https://www.bitstamp.net/api/): 1,024 channels per connection
//! (we use 512), subscribe messages under 512 bytes, no documented connect or message rate; REST 400 requests a
//! second and 10,000 per 10 minutes (the governor, `budget::limits`, uses half).
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WS: &str = "wss://ws.bitstamp.net";
const REST: &str = "https://www.bitstamp.net/api/v2";
/// half of the documented 1,024 channels per connection, two channels per market
const PER_CONN: usize = 256;
/// orders per side in `Event::Orders` (the detail book has 100)
const TOP: usize = 50;
/// `Orders` at most this often per market (ms)
const ORDERS_EVERY: i64 = 1000;
/// `ORDERS_EVERY` stretched by the governor's allowance for order-level extras (A18); none while the breaker is open
fn orders_every(ex: Exchange) -> i64 { let a = crate::budget::allowance(ex); if a > 0.0 { (ORDERS_EVERY as f64 / a) as i64 } else { i64::MAX / 2 } }
const KINDS: &[&str] = &["trade", "book", "bbo", "orders", "orderfill"];

/// microtimestamp string (µs) -> ms
fn micros(v: &Value) -> i64 { v.as_str().and_then(|s| s.parse::<i64>().ok()).map_or(0, |u| u / 1000) }

/// [price, amount, order id] rows -> resting orders in the venue's order (best first, time priority inside a level)
fn rows(v: &Value) -> Vec<l3::Resting> {
    v.as_array().into_iter().flatten().enumerate().filter_map(|(i, r)| {
        let qty = num(&r[1]);
        Some(l3::Resting { id: r[2].as_str()?.parse().ok()?, px: num(&r[0]), qty, initial: qty, seq: i as u64 })
    }).collect()
}

/// orders summed per price, in list order
fn levels(orders: &[l3::Resting]) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = vec![];
    for o in orders {
        match out.last_mut() { Some(l) if l.0 == o.px => l.1 += o.qty, _ => out.push((o.px, o.qty)) }
    }
    out
}

/// Per market: the last Bbo sent, the newest unsent Orders and when Orders last went out.
#[derive(Default)]
struct Mk { bbo: (f64, f64, f64, f64), pending: Option<(Vec<l3::Resting>, Vec<l3::Resting>)>, sent: i64 }

#[derive(Default)]
struct St { mk: HashMap<Arc<str>, Mk>, flushed: i64, every: i64 }

fn on_frame(e: &Emit, list: &List, st: &mut St, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    let ch = v["channel"].as_str().unwrap_or("");
    match v["event"].as_str().unwrap_or("") {
        "trade" => if let Some(sym) = ch.strip_prefix("live_trades_").and_then(|m| known(list, m)) {
            let d = &v["data"];
            let (ts, qty) = (micros(&d["microtimestamp"]), num(&d["amount"]));
            // type 0 = a buy taker, which hit a resting sell
            let buy = d["type"].as_i64() == Some(0);
            e.send_arc(&sym, ts, Event::Trade { px: num(&d["price"]), qty, side: if buy { Side::Buy } else { Side::Sell } });
            if let Some(id) = d[if buy { "sell_order_id" } else { "buy_order_id" }].as_u64() { e.send_arc(&sym, ts, Event::OrderFill { id, qty }) }
        },
        "data" => if let Some(sym) = ch.strip_prefix("detail_order_book_").and_then(|m| known(list, m)) {
            let d = &v["data"];
            let ts = micros(&d["microtimestamp"]);
            let (bids, asks) = (rows(&d["bids"]), rows(&d["asks"]));
            e.send_arc(&sym, ts, Event::Book { snapshot: true, bids: levels(&bids), asks: levels(&asks) });
            let m = st.mk.entry(sym.clone()).or_default();
            let lv = |o: &[l3::Resting]| o.first().map_or((0.0, 0.0), |f| (f.px, o.iter().take_while(|x| x.px == f.px).map(|x| x.qty).sum()));
            let ((b, bq), (a, aq)) = (lv(&bids), lv(&asks));
            if (b, bq, a, aq) != m.bbo && b > 0.0 && a > 0.0 {
                m.bbo = (b, bq, a, aq);
                e.send_arc(&sym, ts, Event::Bbo { bid: b, bid_qty: bq, ask: a, ask_qty: aq });
            }
            let orders = (bids.into_iter().take(TOP).collect(), asks.into_iter().take(TOP).collect());
            let now = now_ms();
            if now - m.sent >= st.every { send_orders(e, &sym, m, orders, now) } else { m.pending = Some(orders) }
        },
        "bts:subscription_succeeded" | "bts:heartbeat" | "bts:unsubscription_succeeded" => {}
        "bts:request_reconnect" => eprintln!("[bitstamp] the server asks to reconnect (it closes the socket shortly)"),
        ev => eprintln!("[bitstamp] {ev} {ch}: {}", v["data"]),
    }
    // held-back Orders go out on the socket's next frame once their second is over
    let now = now_ms();
    if now - st.flushed >= ORDERS_EVERY {
        st.flushed = now;
        st.every = orders_every(e.ex);
        let every = st.every;
        for (sym, m) in st.mk.iter_mut().filter(|(_, m)| m.pending.is_some() && now - m.sent >= every) {
            let o = m.pending.take().unwrap();
            send_orders(e, sym, m, o, now);
        }
    }
}

fn send_orders(e: &Emit, sym: &Arc<str>, m: &mut Mk, (bids, asks): (Vec<l3::Resting>, Vec<l3::Resting>), now: i64) {
    e.send_arc(sym, 0, Event::Orders { bids, asks });
    (m.pending, m.sent) = (None, now);
}

// ------------------------------------------------------------------ REST

pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `ohlc` (step in seconds, at most 1,000 a call, the `limit` candles ending at `end`). Spot only: no OI or funding.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let (_, end) = window_tf_until(tf, bars, until);
    let url = format!("{REST}/ohlc/{}/?step={}&limit={}&end={}", market_symbol(&sub.base, &sub.quote), tf * 60, bars.clamp(1, 1000), end / 1000);
    let k = parse_ohlc(&ws::get_json_w(&url, 1).await?);
    Ok(History { klines: continuous_tf(k, end, bars, tf), ..Default::default() })
}

fn parse_ohlc(v: &Value) -> Vec<Kline> {
    v["data"]["ohlc"].as_array().into_iter().flatten().filter_map(|c| {
        let t = c["timestamp"].as_str()?.parse::<i64>().ok()? * 1000;
        Some(Kline { t, o: num(&c["open"]), h: num(&c["high"]), l: num(&c["low"]), c: num(&c["close"]), vol: num(&c["volume"]), buy: None })
    }).collect()
}

/// `<base><quote>` as the venue writes it; USDT / USDC are asked for as USD, the venue's liquid books (BTC/USDT went a
/// minute without a trade), as on Coinbase and Kraken.
fn market_symbol(base: &str, quote: &str) -> String {
    let q = if quote == "USDT" || quote == "USDC" { "USD" } else { quote };
    format!("{base}{q}").to_lowercase()
}

/// Spot markets of `/api/v2/markets/` with trading enabled (all quotes). The perpetuals listed there are not collected.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    if market != Market::Spot { return Ok(vec![]) }
    Ok(parse_instruments(&ws::get_json_w(&format!("{REST}/markets/"), 1).await?))
}

/// Fiat currencies: a market of one for another (SGD/USD, EUR/USD) is FX, not crypto, and is not collected.
const FIAT: &[&str] = &["USD", "EUR", "GBP", "SGD", "CHF", "JPY", "AUD", "CAD", "HKD", "NZD"];

fn parse_instruments(v: &Value) -> Vec<Instrument> {
    v.as_array().into_iter().flatten().filter(|m| m["market_type"] == "SPOT" && m["trading"] == "Enabled")
        .filter(|m| !FIAT.contains(&m["base_currency"].as_str().unwrap_or("")))
        .filter_map(|m| Some(Instrument {
        symbol: m["market_symbol"].as_str()?.into(), base: alias::unified_base(Exchange::Bitstamp, m["base_currency"].as_str()?), quote: m["counter_currency"].as_str()?.into(),
        ct_val: 1.0, funding_hours: None, listed_ms: None,
    })).collect()
}

// ------------------------------------------------------------------ sockets

type List = Arc<Mutex<Vec<Arc<str>>>>;

fn known(list: &List, s: &str) -> Option<Arc<str>> { list.lock().unwrap().iter().find(|x| &***x == s).cloned() }

fn sub_msgs(list: &[Arc<str>]) -> Vec<String> {
    list.iter().flat_map(|s| ["live_trades_", "detail_order_book_"].map(|c| json!({"event": "bts:subscribe", "data": {"channel": format!("{c}{s}")}}).to_string())).collect()
}

struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

struct Conn { name: Arc<str>, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

fn conn(e: &Emit, name: String, symbols: Vec<Arc<str>>, paced: bool, conn_tx: &ConnTx) -> Conn {
    let name: Arc<str> = name.into();
    let list: List = Arc::new(Mutex::new(symbols));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (st_tx, mut st_rx) = mpsc::unbounded_channel::<bool>();
    let up = Arc::new(AtomicBool::new(false));
    let (n, l, u, ctx) = (name.clone(), list.clone(), up.clone(), conn_tx.clone());
    let watch = tokio::spawn(async move {
        while let Some(s) = st_rx.recv().await {
            u.store(s, Ordering::Relaxed);
            let _ = ctx.send(if s { ConnEvent::Up { name: n.clone(), symbols: l.lock().unwrap().clone().into(), kinds: KINDS, recv: now_ms() } } else { ConnEvent::Down { name: n.clone(), recv: now_ms() } });
        }
    });
    let l = list.clone();
    // ponytail: no documented message rate; 50 ms between subscribes (512 messages in about 26 s)
    let mut sp = Spec::new(name.to_string(), WS).send_gap(Duration::from_millis(50)).ping(Duration::from_secs(30), r#"{"event":"bts:heartbeat"}"#)
        .state(st_tx).dynamic(move || sub_msgs(&l.lock().unwrap()), dyn_rx);
    if paced { sp = sp.paced() }
    let (e, l) = (e.clone(), list.clone());
    let mut st = St::default();
    let run = tokio::spawn(ws::run(sp, move |f| on_frame(&e, &l, &mut st, f)));
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(watch)] }
}

/// One base (direct mode), spot only: one socket for `<base><quote>`.
pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    if sub.market != Market::Spot { return vec![] }
    let e = Emit { ex: Exchange::Bitstamp, market: sub.market, tx };
    let m = market_symbol(&sub.base, &sub.quote);
    let (conn_tx, _) = mpsc::unbounded_channel();
    let c = conn(&e, format!("bitstamp {m}"), vec![m.as_str().into()], false, &conn_tx);
    vec![tokio::spawn(async move { let _c = c; std::future::pending::<()>().await })]
}

/// Whole Bitstamp spot market: `PER_CONN` markets per paced socket (one socket for today's ~250). `tier_a` unused.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, _tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if market != Market::Spot { return Handle::empty() }
    let e = Emit { ex: Exchange::Bitstamp, market, tx };
    let mut seen = HashSet::new();
    let symbols: Vec<Arc<str>> = universe.into_iter().filter(|i| seen.insert(i.symbol.clone())).map(|i| i.symbol).collect();
    let mut conns: Vec<Conn> = symbols.chunks(PER_CONN).enumerate().map(|(i, c)| conn(&e, format!("bitstamp spot {i}"), c.to_vec(), true, &conn_tx)).collect();
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let task = tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &conn_tx) }
        std::future::pending::<()>().await
    });
    Handle { add, remove: None, tasks: vec![task] }
}

/// New markets: appended to the last socket with room (subscribes sent, Up again with the whole list), else a new one.
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, conn_tx: &ConnTx) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    for i in new {
        if conns.iter().any(|c| c.list.lock().unwrap().contains(&i.symbol)) { continue }
        match conns.last().filter(|c| c.list.lock().unwrap().len() < PER_CONN) {
            Some(c) => {
                c.list.lock().unwrap().push(i.symbol.clone());
                if conns.len() <= n0 { fresh.entry(conns.len() - 1).or_default().push(i.symbol) }
            }
            None => { let n = conns.len(); conns.push(conn(e, format!("bitstamp spot {n}"), vec![i.symbol], true, conn_tx)) }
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

    /// frames recorded from ws.bitstamp.net on 2026-10-29 (btcusd), the detail books cut to 4 orders a side
    const FIXTURE: &str = include_str!("testdata/bitstamp.jsonl");

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Bitstamp, market: Market::Spot, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn instruments_keep_enabled_spot_markets() {
        let m = |s: &str, b: &str, q: &str, t: &str, ty: &str| json!({"market_symbol": s, "base_currency": b, "counter_currency": q, "trading": t, "market_type": ty});
        let v = json!([m("btcusd", "BTC", "USD", "Enabled", "SPOT"), m("btcusd-perp", "BTC", "USD", "Enabled", "PERPETUAL"), m("xyzusd", "XYZ", "USD", "Disabled", "SPOT"), m("ethbtc", "ETH", "BTC", "Enabled", "SPOT"),
            m("sgdusd", "SGD", "USD", "Enabled", "SPOT"), m("eurusd", "EUR", "USD", "Enabled", "SPOT")]);
        let r = parse_instruments(&v);
        assert_eq!(r.iter().map(|i| (&*i.symbol, i.base.as_str(), i.quote.as_str())).collect::<Vec<_>>(), [("btcusd", "BTC", "USD"), ("ethbtc", "ETH", "BTC")]);
        assert_eq!(market_symbol("BTC", "USD"), "btcusd");
        assert_eq!((market_symbol("BTC", "USDT"), market_symbol("ETH", "EUR")), ("btcusd".into(), "etheur".into()));
    }

    #[test]
    fn subscriptions_fit_half_the_channel_cap_and_the_message_size() {
        let l: Vec<Arc<str>> = (0..PER_CONN).map(|i| Arc::from(format!("fartcoin{i}usd").as_str())).collect();
        let m = sub_msgs(&l);
        assert_eq!(m.len() * 2, 1024);
        assert!(m.iter().all(|s| s.len() < 512));
        assert_eq!(serde_json::from_str::<Value>(&m[1]).unwrap(), json!({"event": "bts:subscribe", "data": {"channel": "detail_order_book_fartcoin0usd"}}));
        // today: 249 enabled spot markets, one socket
        assert_eq!(249usize.div_ceil(PER_CONN), 1);
    }

    #[test]
    fn recorded_frames_give_books_bbo_orders_trades_and_maker_fills() {
        let l: List = Arc::new(Mutex::new(vec!["btcusd".into()]));
        let mut st = St::default();
        let m = collect(|e| for t in FIXTURE.lines() { on_frame(e, &l, &mut st, Frame::Text(t)) });
        let Some(Event::Book { snapshot: true, bids, asks }) = m.iter().map(|x| &x.ev).find(|e| matches!(e, Event::Book { .. })) else { panic!("no Book") };
        // orders summed per price
        assert_eq!(bids[..2], [(81348.16, 0.45), (81346.85, 0.25)]);
        assert_eq!(asks[0].0, 81348.17);
        assert!(matches!(m[1].ev, Event::Bbo { bid: 81348.16, bid_qty, ask: 81348.17, .. } if (bid_qty - 0.45).abs() < 1e-12));
        assert_eq!(m[0].ts, 1793291073774);
        // Orders once on the first book, the second book within the second stays pending
        let orders: Vec<_> = m.iter().filter_map(|x| match &x.ev { Event::Orders { bids, asks } => Some((bids.clone(), asks.len())), _ => None }).collect();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].0.iter().map(|o| (o.id, o.seq)).collect::<Vec<_>>(), [(2066252148604930, 0), (2066252156014592, 1), (2066252161609735, 2), (2066252181471232, 3)]);
        assert!(st.mk.values().next().unwrap().pending.is_some());
        let tr: Vec<_> = m.iter().filter_map(|x| match x.ev { Event::Trade { px, qty, side } => Some((x.ts, px, qty, side)), Event::OrderFill { id, qty } => Some((x.ts, id as f64, qty, Side::Buy)), _ => None }).collect();
        // type 1 = a sell taker: the fill is the resting buy's; type 0 hits the resting sell
        assert_eq!(tr[..2], [(1793291075294, 81348.16, 0.00021647, Side::Sell), (1793291075294, 2066252161609735u64 as f64, 0.00021647, Side::Buy)]);
        assert!(matches!(m.last().unwrap().ev, Event::OrderFill { id: 2066252230168580, .. }));
    }

    #[test]
    fn ohlc_parses() {
        let v = json!({"data": {"pair": "BTC/USD", "ohlc": [{"timestamp": "1793290440", "open": "81713", "high": "81747", "low": "81657", "close": "81728", "volume": "0.86408605"}]}});
        let k = parse_ohlc(&v);
        assert_eq!((k[0].t, k[0].o, k[0].h, k[0].l, k[0].c, k[0].vol), (1793290440000, 81713.0, 81747.0, 81657.0, 81728.0, 0.86408605));
    }
}
