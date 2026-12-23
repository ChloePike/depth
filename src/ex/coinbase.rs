//! Coinbase: public Advanced Trade WebSocket (wss://advanced-trade-ws.coinbase.com, no auth)
//! for spot and the US "perpetual-style" futures (Coinbase Derivatives, e.g. BIP-20DEC30-CDE).
//!
//! Quote mapping: USDT/USDC requests go to `BASE-USD`, the venue's liquid book (BTC-USDT exists
//! but trades ~0.5% of BTC-USD volume; Coinbase treats USDC books as USD). Other quotes use
//! `BASE-QUOTE` when listed, else `BASE-USD`. Perps are USD-quoted and ignore the requested quote.
//!
//! Perp: the CDE product for `base` is looked up via the public products list. Book/trade sizes
//! arrive in contracts and are converted to base units with `contract_size`. Funding is the rate per
//! `funding_interval` (3600s today), normalized to per hour. Coinbase International (INTX, BTC-PERP) is not used: its market-data WS rejects
//! unauthenticated subscriptions and the venue is paused; its REST quote is public if ever needed.
//!
//! Options: Coinbase has no public options market data.
use crate::ws::{self, Frame, Spec};
use crate::*;
use crate::ws::run_resync;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WS: &str = "wss://advanced-trade-ws.coinbase.com";
const REST: &str = "https://api.coinbase.com/api/v3/brokerage/market/products";

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Coinbase, market: sub.market, tx };
    let (base, mut quote) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    if quote == "USDT" || quote == "USDC" { quote = "USD".into(); }
    match sub.market {
        // ponytail: Coinbase publishes no margin borrow rates and margin shares the spot book (Spot streams it), so Margin opens nothing
        Market::Margin => vec![],
        Market::Spot => vec![tokio::spawn(async move { stream(e, spot_id(&base, &quote).await, 1.0).await })],
        Market::Perp => vec![tokio::spawn(perp(e, base))],
        Market::Option => vec![], // no public options market data
    }
}

/// `BASE-QUOTE` when listed and trading, else `BASE-USD`; `quote` is already USDT/USDC -> USD mapped
async fn spot_id(base: &str, quote: &str) -> String {
    let id = format!("{base}-{quote}");
    // ponytail: a failed lookup (network) also falls back to USD
    let listed = ws::get_json(&format!("{REST}/{id}")).await.is_ok_and(|v| v["trading_disabled"] != true);
    if listed { id } else { format!("{base}-USD") }
}

async fn perp(e: Emit, base: String) {
    let p = loop {
        match find_perp(&base).await {
            Ok(Some(p)) => break p,
            Ok(None) => return eprintln!("[coinbase perp] no perpetual-style future for {base}"),
            Err(err) => eprintln!("[coinbase perp] product lookup: {err:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let id = p["product_id"].as_str().unwrap_or("").to_string();
    let size = num(&p["future_product_details"]["contract_size"]);
    let (e2, id2) = (e.clone(), id.clone());
    tokio::join!(
        stream(e, id, size),
        ws::poll("coinbase perp stats".into(), Duration::from_secs(10), move || poll_perp(e2.clone(), id2.clone())),
    );
}

/// CDE perps are listed as long-dated futures named "<Name> Perpetual"
async fn find_perp(base: &str) -> anyhow::Result<Option<Value>> {
    // ponytail: first page only (100 futures); paginate with `cursor` if perps stop being found
    let v = ws::get_json(&format!("{REST}?product_type=FUTURE")).await?;
    Ok(v["products"].as_array().into_iter().flatten().find(|p| p["future_product_details"]["contract_root_unit"] == base && is_perp(p)).cloned())
}

fn is_perp(p: &Value) -> bool { p["future_product_details"]["display_name"].as_str().is_some_and(|n| n.ends_with("Perpetual")) }

/// funding interval in seconds ("3600s"), from future_product_details
fn interval_s(f: &Value) -> i64 { f["funding_interval"].as_str().and_then(|s| s.trim_end_matches('s').parse::<i64>().ok()).unwrap_or(3600) }

/// ponytail: no public mark or index price for CDE perps; mark = last trade price
async fn poll_perp(e: Emit, id: String) -> anyhow::Result<()> {
    let v = ws::get_json(&format!("{REST}/{id}")).await?;
    let f = &v["future_product_details"];
    // funding_time is the last funding; the next one is one interval later ("3600s")
    let every = interval_s(f);
    let next = f["funding_time"].as_str().map(iso_ms).filter(|t| *t > 0).map(|t| t + every * 1000);
    e.send(&id, 0, Event::Mark { mark: num(&v["price"]), index: None, funding: opt_num(&f["funding_rate"]).map(|r| r * 3600.0 / every as f64), next_funding_ms: next });
    e.send(&id, 0, Event::OpenInterest { oi: num(&f["open_interest"]) * num(&f["contract_size"]), oi_usd: None });
    Ok(())
}

/// trades, level2 book and ticker BBO for one product; `mult` converts contracts to base units
async fn stream(e: Emit, id: String, mult: f64) {
    let spec = || {
        ["level2", "market_trades", "ticker", "heartbeats"].iter().fold(Spec::new("coinbase", WS), |s, ch| {
            s.sub(serde_json::json!({"type": "subscribe", "product_ids": [&id], "channel": ch}).to_string())
        })
    };
    run_resync(spec, || {
        let (e, id, mut seq) = (e.clone(), id.clone(), None);
        move |f| on_msg(&e, &id, mult, &mut seq, f)
    }).await
}

/// returns false on a sequence gap so the session restarts with a fresh book snapshot
fn on_msg(e: &Emit, sym: &str, mult: f64, seq: &mut Option<i64>, f: Frame) -> bool {
    let Frame::Text(t) = f else { return true };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return true };
    // sequence_num counts every message on the connection and restarts at 0 on reconnect
    if let Some(n) = v["sequence_num"].as_i64() {
        if n != 0 && seq.is_some_and(|p| n != p + 1) { return false; }
        *seq = Some(n);
    }
    let ts = v["timestamp"].as_str().map(iso_ms).unwrap_or(0);
    for ev in v["events"].as_array().into_iter().flatten() {
        match v["channel"].as_str().unwrap_or("") {
            "l2_data" => {
                let (mut bids, mut asks) = (vec![], vec![]);
                for u in ev["updates"].as_array().into_iter().flatten() {
                    let l = (num(&u["price_level"]), num(&u["new_quantity"]) * mult);
                    if u["side"] == "bid" { bids.push(l) } else { asks.push(l) }
                }
                e.send(sym, ts, Event::Book { snapshot: ev["type"] == "snapshot", bids, asks });
            }
            // the snapshot replays old trades; skip it so reconnects do not double count
            "market_trades" if ev["type"] == "update" => {
                for tr in ev["trades"].as_array().into_iter().flatten().rev() {
                    // side is the maker side (verified against the book), so the aggressor is the opposite
                    let side = if tr["side"] == "BUY" { Side::Sell } else { Side::Buy };
                    let t = tr["time"].as_str().map(iso_ms).unwrap_or(ts);
                    e.send(sym, t, Event::Trade { px: num(&tr["price"]), qty: num(&tr["size"]) * mult, side });
                }
            }
            "ticker" => {
                for k in ev["tickers"].as_array().into_iter().flatten() {
                    e.send(sym, ts, Event::Bbo { bid: num(&k["best_bid"]), bid_qty: num(&k["best_bid_quantity"]) * mult,
                        ask: num(&k["best_ask"]), ask_qty: num(&k["best_ask_quantity"]) * mult });
                }
            }
            _ => {}
        }
    }
    true
}

/// Recent REST history for the chart (one-minute candles); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `bars` candles of `tf` minutes; see `ex::history_until`.
/// Candles: native granularity (1m/5m/15m/1h/4h), 300 per request (cap 350), newest first, empty
/// periods omitted (forward-filled here); no taker split.
/// ponytail: CDE perps have no public OI or funding history; funding is the single last settlement
/// from the product details, OI comes only from the live poll.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    use futures_util::{StreamExt, TryStreamExt};
    let gran = match tf { 1 => "ONE_MINUTE", 5 => "FIVE_MINUTE", 15 => "FIFTEEN_MINUTE", 60 => "ONE_HOUR", 240 => "FOUR_HOUR",
        _ => anyhow::bail!("coinbase has no {tf}m candles") };
    let (base, mut quote) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    if quote == "USDT" || quote == "USDC" { quote = "USD".into(); }
    let (id, mult, product) = match sub.market {
        Market::Spot | Market::Margin => (spot_id(&base, &quote).await, 1.0, Value::Null),
        Market::Perp => {
            let Some(p) = find_perp(&base).await? else { return Ok(History::default()) };
            let id = p["product_id"].as_str().unwrap_or("").to_string();
            (id, num(&p["future_product_details"]["contract_size"]), p)
        }
        Market::Option => return Ok(History::default()),
    };
    let (start, end) = window_tf_until(tf, bars, until);
    let step = tf as i64 * 60_000;
    const PAGE: i64 = 300; // candles per request, under the 350 cap
    let pages: Vec<i64> = (start..=end).step_by((PAGE * step) as usize).collect();
    // public limit is 10 req/s per IP
    let k: Vec<Vec<Kline>> = futures_util::stream::iter(pages).map(|s| {
        let url = format!("{REST}/{id}/candles?granularity={gran}&limit=350&start={}&end={}", s / 1000, (s + (PAGE - 1) * step) / 1000);
        async move {
            let v = ws::get_json(&url).await?;
            anyhow::Ok(v["candles"].as_array().into_iter().flatten().map(|c| Kline {
                t: c["start"].as_str().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) * 1000,
                o: num(&c["open"]), h: num(&c["high"]), l: num(&c["low"]), c: num(&c["close"]), vol: num(&c["volume"]) * mult, buy: None,
            }).collect())
        }
    }).buffered(5).try_collect().await?;
    let mut h = History { klines: continuous_tf(k.concat(), end, bars, tf), ..Default::default() };
    let f = &product["future_product_details"];
    let every = interval_s(f);
    // the one settlement is today's: not part of an older page
    if let (Some(t), Some(r)) = (f["funding_time"].as_str().map(iso_ms).filter(|t| *t > 0 && until.is_none()), opt_num(&f["funding_rate"])) {
        h.funding.push((t, r * 3600.0 / every as f64));
    }
    Ok(h)
}


// ---- full market (design phase 3e): `instruments` + `spawn_all` ----

/// contracts -> base for the whole universe, read per frame; additions insert
type Table = Arc<RwLock<HashMap<Arc<str>, f64>>>;
/// one connection's products: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
const KINDS: &[&str] = &["trade", "bbo", "book"];
/// Products per socket: spot 516 -> 3 sockets, perp 29 -> 1 (the 4 of design 3.1). At most 4 subscribe messages per
/// socket, 1 s apart, keep the IP under its 8 unauthenticated messages per second.
const PER_CONN: usize = 175;

/// Online spot products that are not an alias (BTC-USDC is BTC-USD under a second id: same book, same trades), and the
/// CDE perpetual-style futures. Margin and Option have no full-market path (no borrow rates, no public options).
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    let ty = match market { Market::Spot => "SPOT", Market::Perp => "FUTURE", _ => return Ok(vec![]) };
    let v = ws::get_json_w(&format!("{REST}?product_type={ty}&limit=1000"), 1).await?;
    // ponytail: one page (927 spot, 118 futures fit today); follow `cursor` if the venue ever lists more
    let n = v["products"].as_array().map_or(0, |a| a.len());
    if v["num_products"].as_u64().is_some_and(|t| t as usize > n) { eprintln!("[coinbase] {ty}: only {n} of {} products on the first page", v["num_products"]) }
    Ok(parse_products(market, &v))
}

fn parse_products(market: Market, v: &Value) -> Vec<Instrument> {
    v["products"].as_array().into_iter().flatten().filter(|p| p["trading_disabled"] != true).filter_map(|p| {
        let (symbol, f) = (Arc::from(p["product_id"].as_str()?), &p["future_product_details"]);
        let i = match market {
            Market::Spot if p["status"] == "online" && p["alias"].as_str().unwrap_or("").is_empty() => Instrument { symbol,
                base: p["base_currency_id"].as_str()?.into(), quote: p["quote_currency_id"].as_str()?.into(), ct_val: 1.0, funding_hours: None, listed_ms: None },
            Market::Perp if is_perp(p) => Instrument { symbol, base: alias::unified_base(Exchange::Coinbase, f["contract_root_unit"].as_str()?), quote: "USD".into(),
                ct_val: num(&f["contract_size"]), funding_hours: Some((interval_s(f) / 3600).max(1) as u32), listed_ms: None },
            _ => return None,
        };
        (i.ct_val > 0.0).then_some(i)
    }).collect()
}

fn channel_msg(ty: &str, ch: &str, ids: &[Arc<str>]) -> String {
    json!({"type": ty, "channel": ch, "product_ids": ids.iter().map(|s| &**s).collect::<Vec<_>>()}).to_string()
}

/// market_trades and ticker for every product, level2 (snapshots over 1 MB) for tier A only: one message per channel
fn sub_msgs(ty: &str, list: &[Arc<str>], tier_a: &HashSet<Arc<str>>) -> Vec<String> {
    let deep: Vec<Arc<str>> = list.iter().filter(|s| tier_a.contains(*s)).cloned().collect();
    let mut out = vec![channel_msg(ty, "market_trades", list), channel_msg(ty, "ticker", list)];
    if !deep.is_empty() { out.push(channel_msg(ty, "level2", &deep)) }
    out
}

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

/// aborts the task when dropped
struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

/// One paced socket; dropping it aborts its tasks
struct Conn { name: Arc<str>, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

/// Per socket: the last sequence_num, and the tier-A books resubscribed after a gap (their updates are dropped until
/// the new snapshot)
#[derive(Default)]
struct Seq { last: Option<i64>, stale: HashSet<Arc<str>> }

fn conn(e: &Emit, i: usize, symbols: Vec<Arc<str>>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx) -> Conn {
    let name: Arc<str> = format!("coinbase {:?} {i}", e.market).to_lowercase().into();
    let list: List = Arc::new(Mutex::new(symbols));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, KINDS, conn_tx.clone());
    let (l, ta) = (list.clone(), tier_a.clone());
    // heartbeats (one a second) keep a socket of quiet products inside the 60 s idle timeout; the venue also closes
    // sockets whose channels stay silent
    let sp = Spec::new(name.to_string(), WS).paced().send_gap(Duration::from_secs(1)).state(st_tx)
        .sub(json!({"type": "subscribe", "channel": "heartbeats"}).to_string())
        .dynamic(move || sub_msgs("subscribe", &l.lock().unwrap(), &ta.read().unwrap()), dyn_rx);
    let (e, table, l, ta, dtx, mut seq) = (e.clone(), table.clone(), list.clone(), tier_a.clone(), dyn_tx.clone(), Seq::default());
    let run = tokio::spawn(ws::run(sp, move |f| on_all(&e, &table.read().unwrap(), &mut seq, &l, &ta, &dtx, f)));
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// Frames of the full-market sockets, keyed by each event's product_id; unknown products are dropped.
fn on_all(e: &Emit, table: &HashMap<Arc<str>, f64>, seq: &mut Seq, list: &List, tier_a: &TierA, dyn_tx: &mpsc::UnboundedSender<String>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    if v["type"] == "error" { return eprintln!("[coinbase {:?}] {t}", e.market) }
    // sequence_num counts every message on the connection and restarts at 0 on reconnect (the books come again then)
    if let Some(n) = v["sequence_num"].as_i64() {
        if n == 0 { seq.stale.clear() }
        if n != 0 && seq.last.is_some_and(|p| n != p + 1) {
            // the shared socket stays up: its level2 books are subscribed again, which sends fresh snapshots
            let deep: Vec<Arc<str>> = { let ta = tier_a.read().unwrap(); list.lock().unwrap().iter().filter(|s| ta.contains(*s)).cloned().collect() };
            eprintln!("[coinbase {:?}] sequence gap {:?} -> {n}, {} level2 books resubscribed", e.market, seq.last, deep.len());
            if !deep.is_empty() { for ty in ["unsubscribe", "subscribe"] { let _ = dyn_tx.send(channel_msg(ty, "level2", &deep)); } }
            seq.stale = deep.into_iter().collect();
        }
        seq.last = Some(n);
    }
    let ts = v["timestamp"].as_str().map(iso_ms).unwrap_or(0);
    let product = |x: &Value| x["product_id"].as_str().and_then(|id| table.get_key_value(id));
    for ev in v["events"].as_array().into_iter().flatten() {
        match v["channel"].as_str().unwrap_or("") {
            "l2_data" => {
                let Some((sym, &ct)) = product(ev) else { continue };
                let snapshot = ev["type"] == "snapshot";
                if snapshot { seq.stale.remove(sym); } else if seq.stale.contains(sym) { continue }
                let (mut bids, mut asks) = (vec![], vec![]);
                for u in ev["updates"].as_array().into_iter().flatten() {
                    let l = (num(&u["price_level"]), num(&u["new_quantity"]) * ct);
                    if u["side"] == "bid" { bids.push(l) } else { asks.push(l) }
                }
                e.send_arc(sym, ts, Event::Book { snapshot, bids, asks });
            }
            // the snapshot replays old trades; skip it so reconnects do not double count
            "market_trades" if ev["type"] == "update" => {
                for tr in ev["trades"].as_array().into_iter().flatten().rev() {
                    let Some((sym, &ct)) = product(tr) else { continue };
                    // side is the maker side, so the aggressor is the opposite
                    let side = if tr["side"] == "BUY" { Side::Sell } else { Side::Buy };
                    e.send_arc(sym, tr["time"].as_str().map(iso_ms).unwrap_or(ts), Event::Trade { px: num(&tr["price"]), qty: num(&tr["size"]) * ct, side });
                }
            }
            "ticker" => {
                for k in ev["tickers"].as_array().into_iter().flatten() {
                    let Some((sym, &ct)) = product(k) else { continue };
                    e.send_arc(sym, ts, Event::Bbo { bid: num(&k["best_bid"]), bid_qty: num(&k["best_bid_quantity"]) * ct,
                        ask: num(&k["best_ask"]), ask_qty: num(&k["best_ask_quantity"]) * ct });
                }
            }
            _ => {}
        }
    }
}

/// Whole market of Coinbase spot or CDE perps: 175 products per socket; perps add mark / index / funding / OI of every
/// perp from the FUTURE product list once a minute (one request, not one per product).
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Spot | Market::Perp) { return Handle::empty() }
    let e = Emit { ex: Exchange::Coinbase, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| (i.symbol.clone(), i.ct_val)).collect()));
    let mut conns: Vec<Conn> = universe.chunks(PER_CONN).enumerate()
        .map(|(i, c)| conn(&e, i, c.iter().map(|x| x.symbol.clone()).collect(), &table, &tier_a, &conn_tx)).collect();
    let mut tasks = vec![];
    if market == Market::Perp {
        // ponytail: no ConnEvent for the REST poller (probe --all counts every Up as a socket); the server sees mark / oi rows flow
        let (e2, t2) = (e.clone(), table.clone());
        tasks.push(tokio::spawn(ws::poll("coinbase perp stats".into(), Duration::from_secs(60), move || {
            let (e, t) = (e2.clone(), t2.clone());
            async move { let v = ws::get_json_w(&format!("{REST}?product_type=FUTURE&limit=1000"), 1).await?; emit_perp_stats(&e, &t.read().unwrap(), &v); Ok(()) }
        })));
    }
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    tasks.push(tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &table, &tier_a, &conn_tx) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    }));
    Handle { add, remove: None, tasks }
}

/// New products: appended to the last connection with room, else a new one; one message per channel per touched
/// connection, then Up again with its whole list so coverage includes them
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    for i in new {
        if table.write().unwrap().insert(i.symbol.clone(), i.ct_val).is_some() { continue }
        match conns.last().filter(|c| c.list.lock().unwrap().len() < PER_CONN) {
            Some(c) => {
                c.list.lock().unwrap().push(i.symbol.clone());
                // a connection opened in this batch reads its list at connect time: nothing to send
                if conns.len() <= n0 { fresh.entry(conns.len() - 1).or_default().push(i.symbol) }
            }
            None => { let n = conns.len(); conns.push(conn(e, n, vec![i.symbol], table, tier_a, conn_tx)) }
        }
    }
    for (c, syms) in fresh {
        let c = &conns[c];
        for m in sub_msgs("subscribe", &syms, &tier_a.read().unwrap()) { let _ = c.dyn_tx.send(m); }
        // ponytail: a socket that is down re-announces everything on its own Up
        if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.list.lock().unwrap().clone().into(), kinds: KINDS, recv: now_ms() }); }
    }
}

/// mark (last price, as the per-base poll) / index / hourly funding / OI of every perp in the table
fn emit_perp_stats(e: &Emit, table: &HashMap<Arc<str>, f64>, v: &Value) {
    for p in v["products"].as_array().into_iter().flatten() {
        let Some((sym, &ct)) = p["product_id"].as_str().and_then(|id| table.get_key_value(id)) else { continue };
        let f = &p["future_product_details"];
        let every = interval_s(f);
        // funding_time is the last funding; the next one is one interval later
        let next = f["funding_time"].as_str().map(iso_ms).filter(|t| *t > 0).map(|t| t + every * 1000);
        e.send_arc(sym, 0, Event::Mark { mark: num(&p["price"]), index: opt_num(&f["index_price"]), funding: opt_num(&f["funding_rate"]).map(|r| r * 3600.0 / every as f64), next_funding_ms: next });
        e.send_arc(sym, 0, Event::OpenInterest { oi: num(&f["open_interest"]) * ct, oi_usd: None });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Coinbase, market: Market::Perp, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn ids(v: &[&str]) -> Vec<Arc<str>> { v.iter().map(|s| Arc::from(*s)).collect() }
    fn frame(f: &mut impl FnMut(Frame), v: Value) { f(Frame::Text(&v.to_string())) }

    #[test]
    fn instruments_keep_primary_online_spot_and_perpetual_futures() {
        let spot = json!({"products": [
            {"product_id": "BTC-USD", "status": "online", "trading_disabled": false, "alias": "", "base_currency_id": "BTC", "quote_currency_id": "USD"},
            {"product_id": "BTC-USDC", "status": "online", "trading_disabled": false, "alias": "BTC-USD", "base_currency_id": "BTC", "quote_currency_id": "USDC"},
            {"product_id": "OLD-USD", "status": "delisted", "trading_disabled": true, "alias": "", "base_currency_id": "OLD", "quote_currency_id": "USD"}]});
        let v = parse_products(Market::Spot, &spot);
        assert_eq!(v.len(), 1);
        assert_eq!((&*v[0].symbol, v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val, v[0].funding_hours), ("BTC-USD", "BTC", "USD", 1.0, None));
        let fut = json!({"products": [
            {"product_id": "BIP-20DEC30-CDE", "trading_disabled": false, "future_product_details": {"display_name": "Bitcoin Perpetual", "contract_root_unit": "BTC", "contract_size": "0.01", "funding_interval": "3600s"}},
            {"product_id": "BIT-28NOV26-CDE", "trading_disabled": false, "future_product_details": {"display_name": "Bitcoin Nov 2026", "contract_root_unit": "BTC", "contract_size": "0.01"}}]});
        let v = parse_products(Market::Perp, &fut);
        assert_eq!(v.len(), 1);
        assert_eq!((&*v[0].symbol, v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val, v[0].funding_hours), ("BIP-20DEC30-CDE", "BTC", "USD", 0.01, Some(1)));
        assert!(parse_products(Market::Option, &fut).is_empty());
    }

    #[test]
    fn one_message_per_channel_level2_only_for_tier_a() {
        let list: Vec<Arc<str>> = (0..PER_CONN).map(|i| Arc::from(format!("C{i}-USD").as_str())).collect();
        let tier_a = HashSet::from([list[0].clone(), list[1].clone()]);
        let m: Vec<Value> = sub_msgs("subscribe", &list, &tier_a).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        let got: Vec<_> = m.iter().map(|m| (m["channel"].as_str().unwrap(), m["product_ids"].as_array().unwrap().len())).collect();
        assert_eq!(got, [("market_trades", PER_CONN), ("ticker", PER_CONN), ("level2", 2)]);
        assert_eq!(sub_msgs("subscribe", &list, &HashSet::new()).len(), 2);
        assert_eq!((516usize.div_ceil(PER_CONN), 29usize.div_ceil(PER_CONN)), (3, 1));
    }

    #[test]
    fn frames_key_on_product_id_and_scale_contracts() {
        let t = HashMap::from([(Arc::from("BIP-20DEC30-CDE"), 0.01)]);
        let (list, tier_a, (dtx, _drx)) = (List::default(), TierA::default(), mpsc::unbounded_channel());
        let m = collect(|e| {
            let mut seq = Seq::default();
            let mut f = |f: Frame| on_all(e, &t, &mut seq, &list, &tier_a, &dtx, f);
            frame(&mut f, json!({"channel": "l2_data", "timestamp": "2026-10-27T00:00:00Z", "events": [{"type": "snapshot", "product_id": "BIP-20DEC30-CDE",
                "updates": [{"side": "bid", "price_level": "100", "new_quantity": "200"}, {"side": "offer", "price_level": "101", "new_quantity": "300"}]}]}));
            frame(&mut f, json!({"channel": "market_trades", "events": [{"type": "snapshot", "trades": [{"product_id": "BIP-20DEC30-CDE", "price": "100", "size": "1", "side": "BUY"}]}]}));
            frame(&mut f, json!({"channel": "market_trades", "events": [{"type": "update", "trades": [
                {"product_id": "BIP-20DEC30-CDE", "price": "100", "size": "10", "side": "BUY", "time": "2026-10-27T00:00:01Z"},
                {"product_id": "ETP-20DEC30-CDE", "price": "1", "size": "1", "side": "BUY"}]}]}));
            frame(&mut f, json!({"channel": "ticker", "events": [{"type": "snapshot", "tickers": [{"product_id": "BIP-20DEC30-CDE", "best_bid": "100", "best_bid_quantity": "200", "best_ask": "101", "best_ask_quantity": "100"}]}]}));
            frame(&mut f, json!({"channel": "l2_data", "events": [{"type": "update", "product_id": "X-USD", "updates": []}]}));
        });
        assert_eq!(m.len(), 3);
        assert!(matches!(&m[0].ev, Event::Book { snapshot: true, bids, asks } if bids == &[(100.0, 2.0)] && asks == &[(101.0, 3.0)]));
        assert!(matches!(m[1].ev, Event::Trade { qty, side: Side::Sell, .. } if qty == 0.1));
        assert_eq!(m[1].ts, iso_ms("2026-10-27T00:00:01Z"));
        assert!(matches!(m[2].ev, Event::Bbo { bid_qty, ask_qty, .. } if bid_qty == 2.0 && ask_qty == 1.0));
        assert!(m.iter().all(|m| &*m.symbol == "BIP-20DEC30-CDE"));
    }

    #[test]
    fn sequence_gap_resubscribes_level2_and_keeps_the_socket() {
        let t = HashMap::from([(Arc::from("A-USD"), 1.0), (Arc::from("B-USD"), 1.0)]);
        let list: List = Arc::new(Mutex::new(ids(&["A-USD", "B-USD"])));
        let tier_a: TierA = Arc::new(RwLock::new(HashSet::from([Arc::from("A-USD")])));
        let (dtx, mut drx) = mpsc::unbounded_channel();
        let l2 = |n: i64, ty: &str| json!({"channel": "l2_data", "sequence_num": n, "events": [{"type": ty, "product_id": "A-USD", "updates": [{"side": "bid", "price_level": "1", "new_quantity": "1"}]}]});
        let tick = |n: i64| json!({"channel": "ticker", "sequence_num": n, "events": [{"type": "update", "tickers": [{"product_id": "B-USD", "best_bid": "1", "best_ask": "2"}]}]});
        let m = collect(|e| {
            let mut seq = Seq::default();
            let mut f = |f: Frame| on_all(e, &t, &mut seq, &list, &tier_a, &dtx, f);
            frame(&mut f, l2(5, "snapshot"));
            frame(&mut f, tick(7)); // gap: still emitted, A's level2 resubscribed
            frame(&mut f, l2(8, "update")); // A waits for its new snapshot: dropped
            frame(&mut f, l2(9, "snapshot"));
            frame(&mut f, l2(10, "update"));
            frame(&mut f, tick(0)); // reconnect: no resubscribe
        });
        let kinds: Vec<_> = m.iter().map(|m| (&*m.symbol, m.ev.kind())).collect();
        assert_eq!(kinds, [("A-USD", "book"), ("B-USD", "bbo"), ("A-USD", "book"), ("A-USD", "book"), ("B-USD", "bbo")]);
        let sent: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|s| serde_json::from_str(&s).unwrap()).collect();
        assert_eq!(sent.len(), 2);
        assert_eq!((sent[0]["type"].as_str(), sent[1]["type"].as_str()), (Some("unsubscribe"), Some("subscribe")));
        assert!(sent.iter().all(|s| s["channel"] == "level2" && s["product_ids"] == json!(["A-USD"])));
        // no tier A on the socket: a gap sends nothing
        tier_a.write().unwrap().clear();
        collect(|e| {
            let mut seq = Seq::default();
            for n in [1, 3] { on_all(e, &t, &mut seq, &list, &tier_a, &dtx, Frame::Text(&tick(n).to_string())) }
        });
        assert!(drx.try_recv().is_err());
    }

    #[test]
    fn perp_stats_from_the_product_list() {
        let t = HashMap::from([(Arc::from("BIP-20DEC30-CDE"), 0.01)]);
        let v = json!({"products": [
            {"product_id": "BIP-20DEC30-CDE", "price": "80000", "future_product_details": {"index_price": "79990.5", "funding_rate": "0.000009",
                "funding_interval": "3600s", "funding_time": "2026-10-26T21:00:00Z", "open_interest": "189540", "contract_size": "0.01"}},
            {"product_id": "ETP-20DEC30-CDE", "price": "1", "future_product_details": {}}]});
        let m = collect(|e| emit_perp_stats(e, &t, &v));
        assert_eq!(m.len(), 2);
        let Event::Mark { mark, index, funding, next_funding_ms } = m[0].ev else { panic!("{:?}", m[0].ev) };
        assert_eq!((mark, index, funding, next_funding_ms), (80000.0, Some(79990.5), Some(0.000009), Some(iso_ms("2026-10-26T22:00:00Z"))));
        assert!(matches!(m[1].ev, Event::OpenInterest { oi, oi_usd: None } if (oi - 1895.4).abs() < 1e-9));
    }

    #[tokio::test]
    async fn add_appends_to_the_last_socket_with_room_and_re_announces() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Coinbase, market: Market::Spot, tx };
        let (table, tier_a): (Table, TierA) = Default::default();
        tier_a.write().unwrap().insert("C-USD".into());
        let ab = || Abort(tokio::spawn(async {}));
        let mut conns = vec![Conn { name: "coinbase spot 0".into(), up: Arc::new(AtomicBool::new(true)), list: Arc::new(Mutex::new(ids(&["A-USD"]))), dyn_tx, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USD".into(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        table.write().unwrap().insert("A-USD".into(), 1.0);
        // A is already known and the second B is a duplicate: only B and C are appended
        add_symbols(&e, &mut conns, vec![ins("A-USD"), ins("B-USD"), ins("C-USD"), ins("B-USD")], &table, &tier_a, &ctx);
        assert_eq!(conns[0].list.lock().unwrap().len(), 3);
        let sent: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|s| serde_json::from_str(&s).unwrap()).collect();
        let got: Vec<_> = sent.iter().map(|m| (m["channel"].as_str().unwrap(), m["product_ids"].as_array().unwrap().len())).collect();
        assert_eq!(got, [("market_trades", 2), ("ticker", 2), ("level2", 1)]);
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 3);
    }
}
