//! Hyperliquid: perps (coin "BTC") and spot (coin id from spotMeta, e.g. "@142" = UBTC/USDC).
//! Everything settles in USDC: a USDT or USDC quote maps to the USDC market. Spot BTC is the
//! bridged "UBTC" token. One WS (wss://api-ui.hyperliquid.xyz/ws) carries every channel.
use crate::ex::{conn_events, CountsOf};
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

// the UI gateway pushes book updates with lower latency than api.hyperliquid.xyz
const WS: &str = "wss://api-ui.hyperliquid.xyz/ws";
const INFO: &str = "https://api.hyperliquid.xyz/info";

/// Perp coin name: "BTC", or a HIP-3 dex market "xyz:GOLD" (dex lower case, as the venue lists it).
fn coin(base: &str) -> String {
    match base.split_once(':') { Some((d, c)) => format!("{}:{}", d.to_lowercase(), c.to_uppercase()), None => base.to_uppercase() }
}

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Hyperliquid, market: sub.market, tx };
    match sub.market {
        // perps are USDC-margined and keyed by base only
        Market::Perp => {
            let coin = coin(&sub.base);
            vec![tokio::spawn(stream(e, coin, &["trades", "l2", "bbo", "activeAssetCtx", "fastAssetCtxs"]))]
        }
        // no margin borrowing on Hyperliquid spot: Margin opens nothing (Spot streams the book)
        Market::Margin => vec![],
        Market::Spot => {
            let (base, quote) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
            vec![tokio::spawn(async move {
                let coin = loop {
                    match spot_coin(&base, &quote).await {
                        Ok(Some(c)) => break c,
                        Ok(None) => { eprintln!("[hyperliquid spot] no {base}/{quote} spot pair"); return }
                        Err(err) => { eprintln!("[hyperliquid spot] spotMeta: {err:#}"); tokio::time::sleep(Duration::from_secs(5)).await }
                    }
                };
                stream(e, coin, &["trades", "l2", "bbo"]).await
            })]
        }
        // no options on Hyperliquid
        Market::Option => vec![],
    }
}

/// Resolves the spot coin id ("@142" or "PURR/USDC"). Base matches the token name exactly, else
/// the Unit-bridged "U"+base (BTC -> UBTC). USDT maps to USDC.
// ponytail: name heuristic for bridged tokens; use an explicit alias table if more U-tokens collide
async fn spot_coin(base: &str, quote: &str) -> anyhow::Result<Option<String>> {
    // spotMeta (~140 KB, weight 20) once per 10 minutes, not per history call and connector start; the lock is held
    // across the fetch, so the loads of one base switch (4 at once) make one call
    static META: tokio::sync::Mutex<Option<(std::time::Instant, Arc<Value>)>> = tokio::sync::Mutex::const_new(None);
    let mut g = META.lock().await;
    let m = match g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(600)) {
        Some((_, m)) => m.clone(),
        None => {
            let m = Arc::new(ws::post_json(INFO, &json!({"type": "spotMeta"})).await?);
            *g = Some((std::time::Instant::now(), m.clone()));
            m
        }
    };
    drop(g);
    let quote = if quote == "USDT" { "USDC" } else { quote };
    let name = |i: &Value| m["tokens"].as_array().and_then(|t| t.iter().find(|t| t["index"] == *i)).and_then(|t| t["name"].as_str()).unwrap_or("");
    let find = |b: &str| m["universe"].as_array().into_iter().flatten()
        .find(|u| name(&u["tokens"][0]) == b && name(&u["tokens"][1]) == quote)
        .and_then(|u| u["name"].as_str().map(String::from));
    Ok(find(base).or_else(|| find(&format!("U{base}"))))
}

async fn stream(e: Emit, coin: String, subs: &'static [&'static str]) {
    let deep = Deep::default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::join!(main_stream(e, coin.clone(), subs, deep.clone(), rx), follow_group(coin, deep, tx));
}

async fn main_stream(e: Emit, coin: String, subs: &'static [&'static str], deep: Deep, rx: tokio::sync::mpsc::UnboundedReceiver<String>) {
    let mut spec = Spec::new(format!("hyperliquid {:?}", e.market), WS)
        // server drops connections idle for 60s
        .ping(Duration::from_secs(30), r#"{"method":"ping"}"#);
    for s in subs {
        // the UI gateway's own channels: "l2" keys the coin as "c"; fastAssetCtxs covers every asset
        let sub = match *s { "l2" => json!({"type": "l2", "c": coin}), "fastAssetCtxs" => json!({"type": s}), _ => json!({"type": s, "coin": coin}) };
        spec = spec.sub(json!({"method": "subscribe", "subscription": sub}).to_string());
    }
    // on (re)connect: the grouped ladder in force; the new connection has nothing to unsubscribe
    let (d, c) = (deep.clone(), coin.clone());
    spec = spec.dynamic(move || {
        let mut d = d.lock().unwrap();
        (d.unsub_pending, d.bids, d.asks) = (0, vec![], vec![]);
        d.cur.map(|g| grouped_msg("subscribe", &c, g)).into_iter().collect()
    }, rx);
    let mut skip_trades = false;
    let mut book = L2::default();
    ws::run(spec, move |f| on_msg(&e, &coin, &mut skip_trades, &mut book, &deep, f)).await
}

/// UI-gateway payloads: JSON, a base64 raw-deflate string of JSON, or that string wrapped as {"c": ...}.
fn payload(d: &Value) -> Option<Value> {
    match d {
        Value::String(b64) => inflate(b64),
        Value::Object(o) if o.len() == 1 && o.get("c").is_some_and(Value::is_string) => inflate(o["c"].as_str()?),
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn inflate(b64: &str) -> Option<Value> {
    use base64::Engine;
    use std::io::Read;
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| eprintln!("[hyperliquid l2] base64: {e}")).ok()?;
    let mut out = String::new();
    flate2::read::DeflateDecoder::new(&raw[..]).read_to_string(&mut out).map_err(|e| eprintln!("[hyperliquid l2] inflate: {e}")).ok()?;
    serde_json::from_str(&out).map_err(|e| eprintln!("[hyperliquid l2] json: {e}")).ok()
}

/// next hourly funding time
fn next_hour(now: i64) -> i64 { (now / 3_600_000 + 1) * 3_600_000 }

fn lvl(l: &Value) -> (f64, f64) { (num(&l["px"]), num(&l["sz"])) }

/// Top-of-book snapshots with order counts -> `Counts` of the levels that changed. Levels gone
/// inside the range the new snapshot still covers are sent with 0 orders; ones past its edge
/// just left the window.
#[derive(Default)]
struct CountDiff { prev: [std::collections::BTreeMap<i64, (f64, f64, u32)>; 2], started: bool }

impl CountDiff {
    fn emit(&mut self, e: &Emit, coin: &str, ts: i64, levels: &Value) { e.send(coin, ts, self.diff(levels)) }

    fn diff(&mut self, levels: &Value) -> Event {
        self.diff_of(|i| levels[i].as_array().into_iter().flatten().map(|l| { let (p, q) = lvl(l); (p, q, l["n"].as_u64().unwrap_or(0) as u32) }).collect())
    }

    /// `side(i)`: the (px, sz, orders) levels of side i (0 bids, 1 asks); the one diff for Value and typed frames
    fn diff_of(&mut self, side: impl Fn(usize) -> Vec<(f64, f64, u32)>) -> Event {
        let mut out: [Vec<(f64, f64, u32)>; 2] = Default::default();
        for i in 0..2 {
            let cur: std::collections::BTreeMap<i64, (f64, f64, u32)> = side(i).into_iter().map(|l| (key(l.0), l)).collect();
            // bids (i = 0) cover prices down to their lowest, asks up to their highest
            let edge = if i == 0 { cur.keys().next().copied() } else { cur.keys().next_back().copied() };
            for (k, lv) in &cur { if !self.started || self.prev[i].get(k) != Some(lv) { out[i].push(*lv); } }
            for (k, (p, _, _)) in &self.prev[i] {
                let inside = edge.is_some_and(|e| if i == 0 { *k >= e } else { *k <= e });
                if inside && !cur.contains_key(k) { out[i].push((*p, 0.0, 0)); }
            }
            self.prev[i] = cur;
        }
        let [bids, asks] = out;
        let snapshot = !std::mem::replace(&mut self.started, true);
        Event::Counts { snapshot, bids, asks }
    }
}

/// Inferred L3 from the public l2Book: the top 20 levels with order counts, a full snapshot every
/// few seconds (the UI gateway's faster deltas carry no counts). Started with the book view.
/// What an L3 feed follows: the base on screen and the engine (its Tx) that takes its records. A base
/// switch changes it and the feed swaps its subscription on the open socket instead of reconnecting.
pub type L3Target = tokio::sync::watch::Receiver<(String, Tx)>;

/// The feed's records for the current target only: a socket still sends a few of the old coin after the swap.
fn l3_emit(target: &L3Target, diff: &mut CountDiff, last: &mut String, got: &str, ts: i64, levels: &Value) {
    let (base, tx) = &*target.borrow();
    let c = coin(base);
    if got != c { return }
    if *last != c { *diff = CountDiff::default(); *last = c.clone() }
    diff.emit(&Emit { ex: Exchange::Hyperliquid, market: Market::Perp, tx: tx.clone() }, &c, ts, levels);
}

/// Sends `msg(old, "unsub")` then `msg(new, "sub")` on every coin change of `target` (until the engine drops it).
async fn l3_follow(mut target: L3Target, out: mpsc::UnboundedSender<String>, msg: fn(&str, bool) -> String) {
    let mut prev = coin(&target.borrow().0);
    while target.changed().await.is_ok() {
        let c = coin(&target.borrow_and_update().0);
        if c == prev { continue }
        let _ = out.send(msg(&prev, false));
        let _ = out.send(msg(&c, true));
        prev = c;
    }
}

pub fn spawn_l3(target: L3Target) -> JoinHandle<()> {
    fn msg(c: &str, on: bool) -> String { json!({"method": if on { "subscribe" } else { "unsubscribe" }, "subscription": {"type": "l2Book", "coin": c}}).to_string() }
    let (dtx, drx) = mpsc::unbounded_channel();
    let cur = target.clone();
    let spec = Spec::new("hyperliquid l3", "wss://api.hyperliquid.xyz/ws")
        .dynamic(move || vec![msg(&coin(&cur.borrow().0), true)], drx)
        .ping(Duration::from_secs(30), r#"{"method":"ping"}"#);
    let (t, mut diff, mut last) = (target.clone(), CountDiff::default(), String::new());
    let feed = ws::run(spec, move |f| {
        let Frame::Text(x) = f else { return };
        let Ok(v) = serde_json::from_str::<Value>(x) else { return };
        if v["channel"] != "l2Book" { return }
        let d = &v["data"];
        l3_emit(&t, &mut diff, &mut last, d["coin"].as_str().unwrap_or(""), d["time"].as_i64().unwrap_or(0), &d["levels"]);
    });
    tokio::spawn(async move { tokio::join!(feed, l3_follow(target, dtx, msg)); })
}

/// The same inference from Flowscan's node-fed book (third party, opt-in in Settings): full top
/// levels with order counts about every 130 ms, so far fewer updates are ambiguous. Its token
/// lives about two minutes, so every (re)connect fetches a new one.
/// ponytail: an undocumented endpoint of someone else's site; when it fails the loop just retries
/// with backoff (turn the setting off to go back to the public l2Book).
pub fn spawn_l3_flowscan(target: L3Target) -> JoinHandle<()> {
    // unsub then sub on one socket: probed 2026-11-04 (a few book messages of the old coin follow the unsub)
    fn msg(c: &str, on: bool) -> String {
        if on { json!({"type": "sub", "coin": c, "nSigFigs": null, "mantissa": null}).to_string() } else { json!({"type": "unsub", "coin": c}).to_string() }
    }
    let (dtx, drx) = mpsc::unbounded_channel();
    let drx = Arc::new(tokio::sync::Mutex::new(drx));
    let t = target.clone();
    let feed = async move {
        let mut wait = 2u64;
        let (mut diff, mut last) = (CountDiff::default(), String::new());
        loop {
            let tok = ws::post_json("https://www.flowscan.xyz/api/l4-book/token", &json!({})).await.ok().and_then(|v| v["token"].as_str().map(String::from));
            if let Some(tok) = tok {
                let mut spec = Spec::new("flowscan l4", format!("wss://api.flossington.com/l4/ws?token={tok}"));
                let cur = t.clone();
                spec.dynamic = Some((Arc::new(move || vec![msg(&coin(&cur.borrow().0), true)]), drx.clone()));
                let r = ws::once(&spec, |f| {
                    let Frame::Text(x) = f else { return true };
                    let Ok(v) = serde_json::from_str::<Value>(x) else { return true };
                    if v["type"] == "book" { l3_emit(&t, &mut diff, &mut last, v["coin"].as_str().unwrap_or(""), v["time"].as_i64().unwrap_or(0), &v["levels"]); }
                    true
                }).await;
                if let Err(err) = r { eprintln!("[flowscan l4] {err:#}"); } else { wait = 2; }
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
            wait = (wait * 2).min(60);
        }
    };
    tokio::spawn(async move { tokio::join!(feed, l3_follow(target, dtx, msg)); })
}
/// Book grouping the UI shows, in price units: the grouped l2Book session follows it.
static GROUP: std::sync::OnceLock<tokio::sync::watch::Sender<f64>> = std::sync::OnceLock::new();
fn group() -> &'static tokio::sync::watch::Sender<f64> { GROUP.get_or_init(|| tokio::sync::watch::channel(0.0).0) }

/// Called by the book view whenever its grouping (bin width) changes; Hyperliquid then groups its
/// book server-side (l2Book nSigFigs / mantissa) to match, so the 20 levels per side it publishes
/// cover the rows on screen instead of $20 of exact ticks.
pub fn set_book_group(bin: f64) { group().send_if_modified(|g| if *g != bin { *g = bin; true } else { false }); }

/// (nSigFigs, mantissa, bucket width) of the coarsest server grouping not wider than `bin`;
/// None when that is the exact ladder (5 significant figures is Hyperliquid's tick).
fn grouping(bin: f64, px: f64) -> Option<(i32, Option<i32>, f64)> {
    if !(px > 0.0 && bin > 0.0) { return None; }
    let s5 = 10f64.powi(px.log10().floor() as i32 + 1 - 5);
    [(2, None, 1000.0), (3, None, 100.0), (4, None, 10.0), (5, Some(5), 5.0), (5, Some(2), 2.0)]
        .into_iter().map(|(n, m, k)| (n, m, k * s5)).find(|g| g.2 <= bin * (1.0 + 1e-9))
}

/// Shared between the exact book and the group follower: the exact mid (to pick the grouping),
/// the grouped l2Book in force, unsubscribes not yet acknowledged (l2Book data carries no
/// nSigFigs, so until then a push may still be the old grouping and is dropped), and the latest
/// grouped ladder.
#[derive(Default)]
struct DeepState { mid: f64, cur: Option<(i32, Option<i32>, f64)>, unsub_pending: u32, bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)> }
type Deep = std::sync::Arc<std::sync::Mutex<DeepState>>;

fn grouped_msg(method: &str, coin: &str, (n, m, _): (i32, Option<i32>, f64)) -> String {
    let mut sub = json!({"type": "l2Book", "coin": coin, "nSigFigs": n});
    if let Some(m) = m { sub["mantissa"] = json!(m); }
    json!({"method": method, "subscription": sub}).to_string()
}

/// Keeps one grouped l2Book on the main connection matching the book view: on a change the old
/// one is unsubscribed, then the new one subscribed; none while the view shows exact ticks.
async fn follow_group(coin: String, deep: Deep, tx: tokio::sync::mpsc::UnboundedSender<String>) {
    let mut rx = group().subscribe();
    loop {
        {
            let mut d = deep.lock().unwrap();
            let want = grouping(*rx.borrow_and_update(), d.mid);
            if want != d.cur {
                if let Some(old) = d.cur { let _ = tx.send(grouped_msg("unsubscribe", &coin, old)); d.unsub_pending += 1; }
                if let Some(new) = want { let _ = tx.send(grouped_msg("subscribe", &coin, new)); }
                (d.cur, d.bids, d.asks) = (want, vec![], vec![]);
            }
        }
        // the exact mid may not be known yet (or change magnitude): look again every few seconds
        let _ = tokio::time::timeout(Duration::from_secs(3), rx.changed()).await;
    }
}

/// Extend one exact side (best first) with grouped levels of width `step` beyond it. Grouped bids
/// are floored to their bucket [p, p + step), asks ceiled to (p - step, p]; the bucket holding the
/// exact edge keeps only the size the exact levels do not already account for.
fn extend(exact: &mut Vec<(f64, f64)>, deep: &[(f64, f64)], step: f64, bid: bool) {
    let Some(&(edge, _)) = exact.last() else { return };
    let eps = edge.abs() * 1e-9;
    let mut more = vec![];
    for &(p, q) in deep {
        // a bucket wholly inside the exact range is already exact
        if (bid && p >= edge - eps) || (!bid && p <= edge + eps) { continue; }
        let (lo, hi) = if bid { (p, p + step) } else { (p - step, p) };
        let inside = if bid { edge < hi - eps } else { edge > lo + eps };
        let covered: f64 = if inside { exact.iter().filter(|(x, _)| if bid { *x >= lo - eps && *x < hi - eps } else { *x > lo + eps && *x <= hi + eps }).map(|l| l.1).sum() } else { 0.0 };
        if q - covered > 0.0 { more.push((p, q - covered)); }
    }
    exact.extend(more);
}

/// Local top-20 book for the UI gateway's "l2" deltas, keyed by price in 1e-8 units.
#[derive(Default)]
struct L2 { bids: std::collections::BTreeMap<i64, f64>, asks: std::collections::BTreeMap<i64, f64> }

fn key(px: f64) -> i64 { (px * 1e8).round() as i64 }

impl L2 {
    /// Apply changed levels; levels the new prices traded through are gone (the deltas never list
    /// them: "r" stays empty), and each side keeps its 20 best.
    fn apply(&mut self, bids: &[(f64, f64)], asks: &[(f64, f64)]) {
        for (side, lv) in [(&mut self.bids, bids), (&mut self.asks, asks)] {
            for &(p, q) in lv { if q > 0.0 { side.insert(key(p), q); } else { side.remove(&key(p)); } }
        }
        if let Some(b) = bids.iter().filter(|l| l.1 > 0.0).map(|l| key(l.0)).max() { self.asks.retain(|p, _| *p > b); }
        if let Some(a) = asks.iter().filter(|l| l.1 > 0.0).map(|l| key(l.0)).min() { self.bids.retain(|p, _| *p < a); }
        while self.bids.len() > 20 { self.bids.pop_first(); }
        while self.asks.len() > 20 { self.asks.pop_last(); }
    }
    fn levels(&self) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
        (self.bids.iter().rev().map(|(p, q)| (*p as f64 / 1e8, *q)).collect(), self.asks.iter().map(|(p, q)| (*p as f64 / 1e8, *q)).collect())
    }
}

fn on_msg(e: &Emit, coin: &str, skip_trades: &mut bool, book: &mut L2, deep: &Deep, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    let d = &v["data"];
    match v["channel"].as_str().unwrap_or("") {
        // the first trades push after (re)subscribing is recent history; drop it so CVD is not double counted
        "subscriptionResponse" => {
            if d["subscription"]["type"] == "trades" { *skip_trades = true }
            if d["method"] == "unsubscribe" && d["subscription"]["type"] == "l2Book" {
                let mut s = deep.lock().unwrap();
                s.unsub_pending = s.unsub_pending.saturating_sub(1);
            }
        }
        "trades" => {
            if std::mem::take(skip_trades) { return }
            // side is the aggressor: "B" buy, "A" sell.
            // ponytail: public trades carry no liquidation flag and there is no public liquidation feed
            for t in d.as_array().into_iter().flatten() {
                let side = if t["side"] == "B" { Side::Buy } else { Side::Sell };
                e.send(coin, t["time"].as_i64().unwrap_or(0), Event::Trade { px: num(&t["px"]), qty: num(&t["sz"]), side });
            }
        }
                // UI-gateway book (undocumented; ~6x the update rate of l2Book, same 20 levels): a
        // snapshot {"s": {levels}}, then deltas {"t", "l": [bids, asks] changed {"p","s"}}, kept
        // as a local top-20 book and re-emitted whole
        "l2" => {
            let Some(u) = payload(d) else { return };
            let (side_of, ts) = match u.get("s").filter(|s| s.is_object()) {
                Some(snap) => {
                    *book = L2::default();
                    let side = |i: usize| -> Vec<(f64, f64)> { snap["levels"][i].as_array().map(|a| a.iter().map(lvl).collect()).unwrap_or_default() };
                    ((side(0), side(1)), snap["time"].as_i64().unwrap_or(0))
                }
                None => {
                    let side = |i: usize| -> Vec<(f64, f64)> {
                        let changed = u["l"][i].as_array().into_iter().flatten().map(|l| (num(&l["p"]), num(&l["s"])));
                        // explicit removals, when present, as {"p": px} or a bare price
                        let removed = u["r"][i].as_array().into_iter().flatten().map(|r| (if r.is_object() { num(&r["p"]) } else { num(r) }, 0.0));
                        changed.chain(removed).collect()
                    };
                    ((side(0), side(1)), u["t"].as_i64().unwrap_or(0))
                }
            };
            book.apply(&side_of.0, &side_of.1);
            let (mut bids, mut asks) = book.levels();
            if let (Some(b), Some(a)) = (bids.first(), asks.first()) {
                let mut d = deep.lock().unwrap();
                d.mid = (b.0 + a.0) / 2.0;
                if let Some((_, _, step)) = d.cur { extend(&mut bids, &d.bids, step, true); extend(&mut asks, &d.asks, step, false); }
            }
            e.send(coin, ts, Event::Book { snapshot: true, bids, asks });
        }
        "l2Book" => {
            let mut s = deep.lock().unwrap();
            if s.unsub_pending == 0 && s.cur.is_some() {
                let side = |i: usize| -> Vec<(f64, f64)> { d["levels"][i].as_array().map(|a| a.iter().map(lvl).collect()).unwrap_or_default() };
                (s.bids, s.asks) = (side(0), side(1));
            }
        }
        // mark (and mid) of every asset, faster than activeAssetCtx; funding / OI stay on that one
        "fastAssetCtxs" => if let Some(c) = payload(d).and_then(|u| u.get(coin).cloned()) {
            if let Some(mark) = opt_num(&c["markPx"]) { e.send(coin, 0, Event::Mark { mark, index: None, funding: None, next_funding_ms: None }); }
        },
        "bbo" => {
            let (b, a) = (&d["bbo"][0], &d["bbo"][1]);
            if b.is_null() || a.is_null() { return }
            let ((bid, bid_qty), (ask, ask_qty)) = (lvl(b), lvl(a));
            e.send(coin, d["time"].as_i64().unwrap_or(0), Event::Bbo { bid, bid_qty, ask, ask_qty });
        }
        "activeAssetCtx" => {
            let c = &d["ctx"];
            let mark = num(&c["markPx"]);
            // funding is the hourly rate (fraction); oraclePx is the index
            e.send(coin, 0, Event::Mark { mark, index: opt_num(&c["oraclePx"]), funding: opt_num(&c["funding"]), next_funding_ms: Some(next_hour(now_ms())) });
            let oi = num(&c["openInterest"]);
            e.send(coin, 0, Event::OpenInterest { oi, oi_usd: Some(oi * mark) });
        }
        _ => {}
    }
}

/// Recent REST history for the chart (one-minute candles); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `bars` candles of `tf` minutes; see `ex::history_until`.
/// candleSnapshot (interval 1m/5m/15m/1h/4h, sizes in base, empty periods omitted -> forward-filled;
/// only the newest 5000 candles of each interval exist, so 1m reaches back ~3.5 days) and
/// fundingHistory (hourly fraction, stamped at settlement, 500 rows per request, paged by startTime).
/// No public OI, long/short or taker history.
/// The last `bars` candles only (no funding).
pub async fn candles(sub: &Sub, tf: u32, bars: usize) -> anyhow::Result<History> { history_inner(sub, tf, bars, None, false).await }

pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> { history_inner(sub, tf, bars, until, true).await }

async fn history_inner(sub: &Sub, tf: u32, bars: usize, until: Option<i64>, with_funding: bool) -> anyhow::Result<History> {
    let iv = match tf { 1 => "1m", 5 => "5m", 15 => "15m", 60 => "1h", 240 => "4h", _ => anyhow::bail!("hyperliquid has no {tf}m candles") };
    let coin = match sub.market {
        Market::Perp => coin(&sub.base),
        Market::Spot | Market::Margin => match spot_coin(&sub.base.to_uppercase(), &sub.quote.to_uppercase()).await? {
            Some(c) => c,
            None => return Ok(History::default()),
        },
        Market::Option => return Ok(History::default()),
    };
    let (start, end) = window_tf_until(tf, bars, until);
    let step = tf as i64 * 60_000;
    // 5000 candles per request
    let pages = (start..=end).step_by((5000 * step) as usize).map(|s| {
        let req = json!({"type": "candleSnapshot", "req": {"coin": coin, "interval": iv, "startTime": s, "endTime": (s + 5000 * step - 1).min(end + step - 1)}});
        async move { ws::post_json(INFO, &req).await }
    });
    let funding = async {
        let mut out: Vec<(i64, f64)> = vec![];
        if sub.market != Market::Perp || !with_funding { return anyhow::Ok(out) }
        // pages run in sequence: each starts after the last row of the previous one
        let mut from = start - 3_600_000;
        loop {
            let mut req = json!({"type": "fundingHistory", "coin": coin, "startTime": from});
            if until.is_some() { req["endTime"] = json!(end + step - 1); }
            let v = ws::post_json(INFO, &req).await?;
            let rows: Vec<(i64, f64)> = v.as_array().into_iter().flatten().map(|r| (r["time"].as_i64().unwrap_or(0), num(&r["fundingRate"]))).collect();
            let Some(&(last, _)) = rows.last() else { break };
            let full = rows.len() >= 500;
            out.extend(rows);
            if !full { break }
            from = last + 1;
        }
        Ok(out)
    };
    let (k, f) = tokio::join!(futures_util::future::try_join_all(pages), funding);
    let klines = k?.iter().flat_map(|v| v.as_array().cloned().unwrap_or_default()).map(|c| Kline {
        t: c["t"].as_i64().unwrap_or(0), o: num(&c["o"]), h: num(&c["h"]), l: num(&c["l"]), c: num(&c["c"]), vol: num(&c["v"]), buy: None,
    }).collect();
    Ok(History { klines: continuous_tf(klines, end, bars, tf), funding: f?, ..Default::default() })
}


// ---- full market: `instruments` + `spawn_all` ----

/// The documented host (its limits are per IP: 10 connections, 1,000 subscriptions, 2,000 messages a minute); the
/// per-base path keeps the UI gateway
const WS_API: &str = "wss://api.hyperliquid.xyz/ws";
/// the universe, read per frame; additions insert
type Table = Arc<RwLock<HashSet<Arc<str>>>>;
/// one connection's coins: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
/// Subscriptions per socket: one subscribe message each, SEND_GAP apart, nothing read meanwhile (ws.rs), so a socket
/// is Up 40 s after it connects; perps 343 coins x 2 -> 4 sockets (4 x 200).
const SUBS_PER_CONN: usize = 200;
/// 4 sockets sending at once (the connect bucket's burst) = 20 messages/s; the whole universe is ~800 messages, under
/// the 2,000 a minute even when every socket reconnects together
const SEND_GAP: Duration = Duration::from_millis(200);
/// ponytail: a fixed budget share. Subscriptions per IP = 2 x perps + allMids + spotAssetCtxs + allDexsAssetCtxs + SPOT_TRADES = 2 x 343 + 3 + 250 = 939
/// of the 950 budget (1,000 venue cap; `live_subscription_release` showed unsubscribed and closed-socket slots free at
/// once, so a reconnect needs no headroom); HIP-3 listings grow, so lower this when "Cannot subscribe to more than 1000
/// channels." errors show up in the log.
const SPOT_TRADES: usize = 250;

/// Per-coin subscriptions of one kind of socket and the record kinds they carry
struct Feeds { subs: &'static [&'static str], kinds: &'static [&'static str] }
const PERP: Feeds = Feeds { subs: &["trades", "l2Book"], kinds: &["trade", "book", "bbo"] };
const SPOT: Feeds = Feeds { subs: &["trades"], kinds: &["trade"] };

/// Live perps of the default dex and of every HIP-3 dex ("xyz:GOLD"), or every spot pair ("@142", "PURR/USDC").
/// ponytail: `info` is POST-only and ws.rs meters GETs only, so these calls (weight 20 each, 11 dexs = 220 of the
/// 1,200 a minute) go through `post_json` unmetered; add a `post_json_w` if the server calls this more than hourly.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    match market {
        Market::Perp => {
            let mut out = vec![];
            // the default dex is the null entry
            for d in ws::post_json(INFO, &json!({"type": "perpDexs"})).await?.as_array().into_iter().flatten() {
                let mut req = json!({"type": "meta"});
                if let Some(n) = d["name"].as_str() { req["dex"] = json!(n) }
                out.extend(parse_perps(&ws::post_json(INFO, &req).await?));
            }
            Ok(out)
        }
        Market::Spot => Ok(parse_spot(&ws::post_json(INFO, &json!({"type": "spotMeta"})).await?)),
        _ => Ok(vec![]),
    }
}

/// 24 h notional volume (USD) and mark of every coin for the universe filter: metaAndAssetCtxs per dex (perps)
/// or spotMetaAndAssetCtxs (pairs), `[meta, ctxs]`; unmetered POSTs like `instruments`. Perp ctxs follow the universe
/// by position; spot ctxs name their pair (`coin`) and do not (1,188 ctxs for 349 pairs, 2026-11-05: zipped, @107 HYPE's
/// volume landed on @109 and HYPE / UBTC fell out of the universe).
pub async fn turnover(market: Market) -> anyhow::Result<HashMap<String, (f64, f64)>> {
    let mut out = HashMap::new();
    match market {
        Market::Perp => for d in ws::post_json(INFO, &json!({"type": "perpDexs"})).await?.as_array().into_iter().flatten() {
            let mut req = json!({"type": "metaAndAssetCtxs"});
            if let Some(n) = d["name"].as_str() { req["dex"] = json!(n) }
            rows(&mut out, &ws::post_json(INFO, &req).await?);
        },
        Market::Spot => rows(&mut out, &ws::post_json(INFO, &json!({"type": "spotMetaAndAssetCtxs"})).await?),
        _ => {}
    }
    Ok(out)
}

fn rows(out: &mut HashMap<String, (f64, f64)>, v: &Value) {
    for (i, c) in v[1].as_array().into_iter().flatten().enumerate() {
        if let Some(n) = c["coin"].as_str().or(v[0]["universe"][i]["name"].as_str()) { out.insert(n.to_string(), (opt_num(&c["dayNtlVlm"]).unwrap_or(0.0), opt_num(&c["markPx"]).unwrap_or(0.0))); }
    }
}

/// The default dex's metaAndAssetCtxs shape, `[{"universe": [..]}, [ctx, ..]]`, holding every live market of the HIP-3 dexes.
/// Weight 20 per dex with a live market (3 of 10 on 2026-12-28), plus 20 an hour for the dex list.
pub async fn hip3_ctxs() -> anyhow::Result<Value> {
    static DEXS: tokio::sync::Mutex<Option<(std::time::Instant, Vec<String>)>> = tokio::sync::Mutex::const_new(None);
    let mut g = DEXS.lock().await;
    let dexs = match g.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(3600)) {
        Some((_, d)) => d.clone(),
        None => {
            let d = live_dexs(&ws::post_json(INFO, &json!({"type": "allPerpMetas"})).await?);
            *g = Some((std::time::Instant::now(), d.clone()));
            d
        }
    };
    drop(g);
    let mut parts = vec![];
    for d in dexs { parts.push(ws::post_json(INFO, &json!({"type": "metaAndAssetCtxs", "dex": d})).await?) }
    Ok(join_ctxs(&parts))
}

/// HIP-3 dexes with a live market, from allPerpMetas: the default dex comes first, the others are named only by
/// their coins' prefix.
fn live_dexs(metas: &Value) -> Vec<String> {
    metas.as_array().into_iter().flatten().filter_map(|m| m["universe"].as_array()?.iter().find(|u| u["isDelisted"] != true)?["name"].as_str()?.split_once(':'))
        .map(|(d, _)| d.to_string()).collect()
}

fn join_ctxs(parts: &[Value]) -> Value {
    let (names, ctxs): (Vec<&Value>, Vec<&Value>) = parts.iter()
        .flat_map(|v| v[0]["universe"].as_array().into_iter().flatten().zip(v[1].as_array().into_iter().flatten()))
        .filter(|(u, _)| u["isDelisted"] != true).unzip();
    json!([{"universe": names}, ctxs])
}

#[cfg(test)]
#[test]
fn hip3_dexs_joined() {
    let metas = json!([{"universe": [{"name": "BTC"}]}, {"universe": [{"name": "xyz:OLD", "isDelisted": true}, {"name": "xyz:SP500"}]},
        {"universe": [{"name": "flx:TSLA", "isDelisted": true}]}, {"universe": []}, {"universe": [{"name": "io:OAI"}]}]);
    assert_eq!(live_dexs(&metas), ["xyz", "io"]);
    // a meta one market ahead of its ctxs must not shift the next dex's rows
    let v = join_ctxs(&[json!([{"universe": [{"name": "xyz:A"}, {"name": "xyz:OLD", "isDelisted": true}, {"name": "xyz:NEW"}]}, [{"markPx": "1"}, {"markPx": "9"}]]), json!([{"universe": [{"name": "io:B"}]}, [{"markPx": "2"}]])]);
    assert_eq!(v, json!([{"universe": [{"name": "xyz:A"}, {"name": "io:B"}]}, [{"markPx": "1"}, {"markPx": "2"}]]));
}

#[cfg(test)]
#[test]
fn turnover_rows_by_coin() {
    let mut out = HashMap::new();
    rows(&mut out, &json!([{"universe": [{"name": "@1"}]}, [{"coin": "@0", "dayNtlVlm": "5"}, {"coin": "@1", "dayNtlVlm": "7"}]]));
    rows(&mut out, &json!([{"universe": [{"name": "BTC"}]}, [{"dayNtlVlm": "9"}]]));
    assert_eq!((out["@0"].0, out["@1"].0, out["BTC"].0), (5.0, 7.0, 9.0));
}

fn parse_perps(meta: &Value) -> Vec<Instrument> {
    meta["universe"].as_array().into_iter().flatten().filter(|u| u["isDelisted"] != true).filter_map(|u| {
        let name = u["name"].as_str()?;
        Some(Instrument { symbol: name.into(), base: alias::unified_base(Exchange::Hyperliquid, name), quote: "USDC".into(), ct_val: 1.0, funding_hours: Some(1), listed_ms: None })
    }).collect()
}

/// base / quote are the token names as listed (UBTC, not BTC: `spot_coin`'s alias is the per-base path's)
fn parse_spot(m: &Value) -> Vec<Instrument> {
    let token = |i: &Value| m["tokens"].as_array().and_then(|t| t.iter().find(|t| t["index"] == *i)).and_then(|t| t["name"].as_str());
    m["universe"].as_array().into_iter().flatten().filter_map(|u| Some(Instrument { symbol: u["name"].as_str()?.into(),
        base: token(&u["tokens"][0])?.into(), quote: token(&u["tokens"][1])?.into(), ct_val: 1.0, funding_hours: None, listed_ms: None })).collect()
}

fn sub_msg(method: &str, ty: &str, coin: &str) -> String { json!({"method": method, "subscription": {"type": ty, "coin": coin}}).to_string() }

fn sub_msgs(list: &[Arc<str>], feeds: &Feeds) -> Vec<String> { list.iter().flat_map(|c| feeds.subs.iter().map(move |f| sub_msg("subscribe", f, c))).collect() }

/// `true`/`false` from `Spec::state` -> ConnEvent Up / Down (and those of its `counts` subset, `ex::conn_events`)
fn watch(name: Arc<str>, symbols: impl Fn() -> Arc<[Arc<str>]> + Send + 'static, kinds: &'static [&'static str], counts: Option<CountsOf>, conn_tx: ConnTx) -> (mpsc::UnboundedSender<bool>, JoinHandle<()>, Arc<AtomicBool>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    (tx, tokio::spawn(async move {
        while let Some(up) = rx.recv().await {
            f.store(up, Ordering::Relaxed);
            for ev in conn_events(&name, up, symbols(), kinds, counts.as_ref()) { let _ = conn_tx.send(ev); }
        }
    }), flag)
}

/// aborts the task when dropped
struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

/// One paced socket; dropping it aborts its tasks
struct Conn { name: Arc<str>, up: Arc<AtomicBool>, list: List, feeds: &'static Feeds, counts: Option<CountsOf>, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

/// Per socket: coins whose first trades push (recent history) is still to come, the last top of book per coin
/// (bbo from l2Book only when it moves), the last mid per spot pair and the order counts of the counts coins
#[derive(Default)]
struct HlState { skip: HashSet<Arc<str>>, top: HashMap<Arc<str>, [f64; 4]>, mids: HashMap<Arc<str>, f64>, counts: HashMap<Arc<str>, CountDiff> }

/// server drops connections it has not heard from in 60 s; the pong also keeps a quiet socket inside `idle`
fn spec_all(name: &str) -> Spec { Spec::new(name, WS_API).paced().send_gap(SEND_GAP).ping(Duration::from_secs(30), r#"{"method":"ping"}"#) }

/// `counts`: the coins whose l2Book levels also go out as `Counts`
fn conn(e: &Emit, i: usize, symbols: Vec<Arc<str>>, feeds: &'static Feeds, counts: Option<CountsOf>, table: &Table, conn_tx: &ConnTx) -> Conn {
    let name: Arc<str> = format!("hyperliquid {:?} {i}", e.market).to_lowercase().into();
    let list: List = Arc::new(Mutex::new(symbols));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, feeds.kinds, counts.clone(), conn_tx.clone());
    let l = list.clone();
    let sp = spec_all(&name).state(st_tx).dynamic(move || sub_msgs(&l.lock().unwrap(), feeds), dyn_rx);
    let (e, table, c, mut st_) = (e.clone(), table.clone(), counts.clone(), HlState::default());
    let run = tokio::spawn(ws::run(sp, move |f| on_all(&e, &table.read().unwrap(), c.as_ref(), &mut st_, f)));
    Conn { name, up, list, feeds, counts, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// A full-market frame borrowed from its text: the envelope first, `data` parsed by channel into the matching struct
/// (perf: no Value tree per message; ~700 l2Book pushes/s at full market). Prices and sizes are strings, times and
/// order counts numbers.
#[derive(Deserialize)]
struct HlAll<'a> { #[serde(borrow, default)] channel: &'a str, #[serde(borrow, default)] data: Option<&'a serde_json::value::RawValue> }
#[derive(Deserialize)]
struct HlTrade<'a> { #[serde(borrow, default)] coin: &'a str, #[serde(borrow, default)] side: &'a str, #[serde(borrow, default)] px: &'a str, #[serde(borrow, default)] sz: &'a str, #[serde(default)] time: i64,
    #[serde(borrow, default)] users: [&'a str; 2] }
/// [buyer, seller] of a trade, both 0x + 40 hex digits, else None
fn wallets(u: &[&str; 2]) -> Option<Box<[[u8; 20]; 2]>> {
    let mut out = [[0u8; 20]; 2];
    for (o, s) in out.iter_mut().zip(u) { hex::decode_to_slice(s.strip_prefix("0x")?, o).ok()? }
    Some(Box::new(out))
}
#[derive(Deserialize)]
struct HlLvl<'a> { #[serde(borrow, default)] px: &'a str, #[serde(borrow, default)] sz: &'a str, #[serde(default)] n: u32 }
#[derive(Deserialize)]
struct HlBook<'a> { #[serde(borrow, default)] coin: &'a str, #[serde(default)] time: i64, #[serde(borrow, default)] levels: [Vec<HlLvl<'a>>; 2] }
#[derive(Deserialize)]
struct HlMids<'a> { #[serde(borrow, default)] mids: HashMap<&'a str, &'a str> }
#[derive(Deserialize)]
struct HlSpotCtx<'a> { #[serde(borrow, default)] coin: &'a str, #[serde(borrow, default, rename = "markPx")] mark: &'a str, #[serde(borrow, default, rename = "midPx")] mid: Option<&'a str>,
    #[serde(borrow, default, rename = "prevDayPx")] prev: &'a str, #[serde(borrow, default, rename = "dayBaseVlm")] vol: &'a str, #[serde(borrow, default, rename = "dayNtlVlm")] ntl: &'a str }
#[derive(Deserialize)]
struct HlAck<'a> { #[serde(borrow, default)] method: &'a str, #[serde(borrow, default)] subscription: HlSub<'a> }
#[derive(Deserialize, Default)]
struct HlSub<'a> { #[serde(borrow, default, rename = "type")] ty: &'a str, #[serde(borrow, default)] coin: &'a str }

static ODD: crate::ex::Odd = crate::ex::Odd::new();
fn fl(s: &str) -> f64 { s.parse().unwrap_or(f64::NAN) }

/// `data` of a frame as `T`; a shape this struct cannot read is counted and logged (a venue format change)
fn data<'a, T: Deserialize<'a>>(d: Option<&'a serde_json::value::RawValue>, t: &str) -> Option<T> {
    match serde_json::from_str(d?.get()) {
        Ok(v) => Some(v),
        Err(err) => { ODD.log("hyperliquid", format_args!("{err}: {}", crate::ex::head(t, 300))); None }
    }
}

/// Frames of the full-market sockets; coins outside the table (other markets in allMids, delisted) are dropped.
fn on_all(e: &Emit, table: &HashSet<Arc<str>>, counts: Option<&CountsOf>, st: &mut HlState, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<HlAll>(t) else { return };
    match v.channel {
        "error" => eprintln!("[hyperliquid {:?}] {t}", e.market),
        // the first trades push after subscribing is recent history; drop it so CVD is not double counted
        // ponytail: a coin that never traded may get no such push, and then its first live push is dropped
        "subscriptionResponse" => if let Some(a) = data::<HlAck>(v.data, t) {
            if a.method == "subscribe" && a.subscription.ty == "trades" {
                if let Some(c) = table.get(a.subscription.coin) { st.skip.insert(c.clone()); }
            }
        },
        "trades" => {
            let Some(rows) = data::<Vec<HlTrade>>(v.data, t) else { return };
            // one push carries one coin
            if rows.first().is_some_and(|r| st.skip.remove(r.coin)) { return }
            for r in &rows {
                let Some(c) = table.get(r.coin) else { continue };
                // side is the aggressor: "B" buy, "A" sell
                let side = if r.side == "B" { Side::Buy } else { Side::Sell };
                e.send_by(c, r.time, Event::Trade { px: fl(r.px), qty: fl(r.sz), side }, wallets(&r.users));
            }
        }
        // 20-level snapshots, one per block at most every 0.5 s
        "l2Book" => {
            let Some(b) = data::<HlBook>(v.data, t) else { return };
            let Some(c) = table.get(b.coin) else { return };
            let side = |i: usize| -> Vec<(f64, f64)> { b.levels[i].iter().map(|l| (fl(l.px), fl(l.sz))).collect() };
            let (bids, asks) = (side(0), side(1));
            let top = bids.first().zip(asks.first()).map(|(b, a)| [b.0, b.1, a.0, a.1]);
            e.send_arc(c, b.time, Event::Book { snapshot: true, bids, asks });
            // the levels' "n" is the number of orders: Counts for the counts coins, no subscription of their own
            if counts.is_some_and(|f| f(c)) {
                e.send_arc(c, b.time, st.counts.entry(c.clone()).or_default().diff_of(|i| b.levels[i].iter().map(|l| (fl(l.px), fl(l.sz), l.n)).collect()))
            }
            if let Some(top) = top.filter(|t| st.top.get(c) != Some(t)) {
                st.top.insert(c.clone(), top);
                e.send_arc(c, b.time, Event::Bbo { bid: top[0], bid_qty: top[1], ask: top[2], ask_qty: top[3] });
            }
        }
        // every pair's 24 h numbers, about every 10 s (one subscription; keyed by coin)
        "spotAssetCtxs" => if let Some(rows) = data::<Vec<HlSpotCtx>>(v.data, t) {
            for r in rows {
                let Some(c) = table.get(r.coin) else { continue };
                e.send_arc(c, 0, Event::Ticker { last: r.mid.map_or(fl(r.mark), fl), open24h: fl(r.prev), high: f64::NAN, low: f64::NAN, vol: fl(r.vol), quote_vol: fl(r.ntl) });
            }
        },
        // every pair's mid: a bbo with bid = ask and no sizes, sent when it changes (the first push covers every pair)
        "allMids" => if let Some(m) = data::<HlMids>(v.data, t) {
            for (k, px) in m.mids {
                let (Some(c), px) = (table.get(k), fl(px)) else { continue };
                if px.is_finite() && st.mids.insert(c.clone(), px) != Some(px) { e.send_arc(c, 0, Event::Bbo { bid: px, bid_qty: 0.0, ask: px, ask_qty: 0.0 }) }
            }
        },
        _ => {}
    }
}

/// Whole market of Hyperliquid perps (trades + l2Book per coin, 100 coins per socket; mark / oracle / funding / OI / 24 h
/// of every coin from one allDexsAssetCtxs socket) or spot (allMids + spotAssetCtxs for every pair on one socket, trades for the
/// first SPOT_TRADES pairs, tier A first; no spot books: the subscription budget).
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    let feeds = match market { Market::Perp => &PERP, Market::Spot => &SPOT, _ => return Handle::empty() };
    let e = Emit { ex: Exchange::Hyperliquid, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| i.symbol.clone()).collect()));
    let mut coins: Vec<Arc<str>> = universe.iter().map(|i| i.symbol.clone()).collect();
    let (mut tasks, mut counts) = (vec![], None);
    if market == Market::Perp {
        // Flowscan's book for the first tier-A coins (unless DCS_FLOWSCAN=0), l2Book counts for the other tier-A ones
        let fs: HashSet<Arc<str>> = if flowscan_on() { flowscan_coins(&coins, &tier_a.read().unwrap()) } else { HashSet::new() };
        tasks.extend(spawn_flowscan(&e, &coins.iter().filter(|c| fs.contains(*c)).cloned().collect::<Vec<_>>(), &conn_tx));
        let ta = tier_a.clone();
        counts = Some(Arc::new(move |c: &Arc<str>| !fs.contains(c) && ta.read().unwrap().contains(c)) as CountsOf);
        // mark / oracle / funding / OI / 24 h of every perp of every dex: one allDexsAssetCtxs subscription (pushed about
        // every 10 s), its ctxs by position in each dex's meta, which a poll refreshes every 10 min (new listings append)
        // ponytail: no ConnEvent for this socket (probe --all counts every Up as a socket); the server sees mark / oi rows flow
        let names: Names = Arc::default();
        let n2 = names.clone();
        tasks.push(tokio::spawn(ws::poll("hyperliquid perp dex meta".into(), Duration::from_secs(600), move || { let n = n2.clone(); async move { dex_names(&n).await } })));
        let sp = spec_all("hyperliquid perp ctxs").sub(json!({"method": "subscribe", "subscription": {"type": "allDexsAssetCtxs"}}).to_string());
        let (e2, t2) = (e.clone(), table.clone());
        tasks.push(tokio::spawn(ws::run(sp, move |f| on_ctxs(&e2, &t2.read().unwrap(), &names.read().unwrap(), f))));
    } else {
        let t = table.clone();
        let (st_tx, st, _) = watch("hyperliquid spot mids".into(), move || t.read().unwrap().iter().cloned().collect(), &["bbo"], None, conn_tx.clone());
        let sp = spec_all("hyperliquid spot mids").state(st_tx).sub(json!({"method": "subscribe", "subscription": {"type": "allMids"}}).to_string())
            .sub(json!({"method": "subscribe", "subscription": {"type": "spotAssetCtxs"}}).to_string());
        let (e2, t2, mut s) = (e.clone(), table.clone(), HlState::default());
        tasks.extend([st, tokio::spawn(ws::run(sp, move |f| on_all(&e2, &t2.read().unwrap(), None, &mut s, f)))]);
        coins = spot_trades(coins, &tier_a.read().unwrap());
    }
    let mut conns: Vec<Conn> = coins.chunks(SUBS_PER_CONN / feeds.subs.len()).enumerate().map(|(i, c)| conn(&e, i, c.to_vec(), feeds, counts.clone(), &table, &conn_tx)).collect();
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let limit = if market == Market::Perp { usize::MAX } else { SPOT_TRADES };
    tasks.push(tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, feeds, counts.clone(), limit, &table, &conn_tx) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    }));
    Handle { add, remove: None, tasks }
}

/// the spot pairs with a trades subscription: tier A first, then universe order, SPOT_TRADES of them
fn spot_trades(mut coins: Vec<Arc<str>>, tier_a: &HashSet<Arc<str>>) -> Vec<Arc<str>> {
    coins.sort_by_key(|c| !tier_a.contains(c));
    coins.truncate(SPOT_TRADES);
    coins
}

/// New coins: into the table (allMids covers a spot pair at once), then onto the last socket with room, else a new
/// one, while the socket lists stay within `limit` coins; one subscribe per feed, then Up again with the whole list
#[allow(clippy::too_many_arguments)]
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, feeds: &'static Feeds, counts: Option<CountsOf>, limit: usize, table: &Table, conn_tx: &ConnTx) {
    let (n0, cap, mut fresh) = (conns.len(), SUBS_PER_CONN / feeds.subs.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    let mut n: usize = conns.iter().map(|c| c.list.lock().unwrap().len()).sum();
    for i in new {
        if !table.write().unwrap().insert(i.symbol.clone()) || n >= limit { continue }
        n += 1;
        match conns.last().filter(|c| c.list.lock().unwrap().len() < cap) {
            Some(c) => {
                c.list.lock().unwrap().push(i.symbol.clone());
                // a connection opened in this batch reads its list at connect time: nothing to send
                if conns.len() <= n0 { fresh.entry(conns.len() - 1).or_default().push(i.symbol) }
            }
            None => { let k = conns.len(); conns.push(conn(e, k, vec![i.symbol], feeds, counts.clone(), table, conn_tx)) }
        }
    }
    for (c, syms) in fresh {
        let c = &conns[c];
        for m in sub_msgs(&syms, c.feeds) { let _ = c.dyn_tx.send(m); }
        // ponytail: a socket that is down re-announces everything on its own Up
        if c.up.load(Ordering::Relaxed) { for ev in conn_events(&c.name, true, c.list.lock().unwrap().clone().into(), c.feeds.kinds, c.counts.as_ref()) { let _ = conn_tx.send(ev); } }
    }
}

// ---- Flowscan: a third party's node-fed Hyperliquid book, every level with its order count ----

const FLOWSCAN_TOKEN: &str = "https://www.flowscan.xyz/api/l4-book/token";
const FLOWSCAN_WS: &str = "wss://api.flossington.com/l4/ws";
/// Coins per socket and sockets at most: no published limit, so few. One socket carried 2 coins in a test; BTC alone is
/// ~6 books/s, ~12 KB/s uncompressed (2026-10-29), so 40 coins stay under ~0.5 MB/s.
const FLOWSCAN_PER_SOCKET: usize = 20;
const FLOWSCAN_SOCKETS: usize = 2;
/// A token lives 60 s (its "exp") and is only checked at connect: a socket outlives it (4 min watched), so renewal
/// keeps a valid one ready for the next reconnect, this long before exp.
const RENEW_BEFORE_MS: i64 = 20_000;
/// first wait after a failed token fetch or a short session; doubles up to BACKOFF_MAX
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

/// On by default on the collector; `DCS_FLOWSCAN=0` turns it off (the operator handles the agreement with its owner).
fn flowscan_on() -> bool { std::env::var("DCS_FLOWSCAN").map_or(true, |v| v != "0") }

/// the first FLOWSCAN_SOCKETS x FLOWSCAN_PER_SOCKET tier-A coins in universe order (the default dex lists majors first)
fn flowscan_coins(coins: &[Arc<str>], tier_a: &HashSet<Arc<str>>) -> HashSet<Arc<str>> {
    coins.iter().filter(|c| tier_a.contains(*c)).take(FLOWSCAN_SOCKETS * FLOWSCAN_PER_SOCKET).cloned().collect()
}

/// exp (ms) of a token "<base64url {"exp": s}>.<sig>"
fn token_exp(tok: &str) -> Option<i64> {
    use base64::Engine;
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(tok.split('.').next()?.trim_end_matches('=')).ok()?;
    Some(serde_json::from_slice::<Value>(&b).ok()?["exp"].as_i64()? * 1000)
}

/// when to fetch the next token: RENEW_BEFORE_MS ahead of exp, never sooner than BACKOFF_MIN from now
fn renew_at(exp_ms: i64, now: i64) -> i64 { (exp_ms - RENEW_BEFORE_MS).max(now + BACKOFF_MIN.as_millis() as i64) }

fn backoff(d: Duration) -> Duration { (d * 2).min(BACKOFF_MAX) }

/// a token still good for a connect
fn usable(t: &Option<(String, i64)>, now: i64) -> Option<String> { t.as_ref().filter(|(_, exp)| *exp > now + 5_000).map(|(t, _)| t.clone()) }

/// One token task and up to FLOWSCAN_SOCKETS sockets for `coins` (none: nothing starts)
fn spawn_flowscan(e: &Emit, coins: &[Arc<str>], conn_tx: &ConnTx) -> Vec<JoinHandle<()>> {
    if coins.is_empty() { return vec![] }
    let (tok_tx, tok_rx) = tokio::sync::watch::channel(None);
    let mut out = vec![tokio::spawn(flowscan_tokens(tok_tx))];
    out.extend(coins.chunks(FLOWSCAN_PER_SOCKET).enumerate().map(|(i, c)| tokio::spawn(flowscan_socket(e.clone(), i, c.to_vec(), tok_rx.clone(), conn_tx.clone()))));
    out
}

/// Keeps a fresh token in `tx`: renewed RENEW_BEFORE_MS before exp; a failure waits BACKOFF_MIN, doubling to
/// BACKOFF_MAX (one request at a time, no storm). A 429 pauses the host (`ws::check_paused`), so those fail fast.
async fn flowscan_tokens(tx: tokio::sync::watch::Sender<Option<(String, i64)>>) {
    let mut wait = BACKOFF_MIN;
    loop {
        let got = ws::post_json(FLOWSCAN_TOKEN, &json!({})).await.map_err(|e| format!("{e:#}"))
            .and_then(|v| { let t = v["token"].as_str().ok_or("no token")?.to_string(); let exp = token_exp(&t).ok_or("no exp")?; Ok((t, exp)) });
        let pause = match got {
            Ok((t, exp)) => {
                wait = BACKOFF_MIN;
                let _ = tx.send(Some((t, exp)));
                Duration::from_millis((renew_at(exp, now_ms()) - now_ms()).max(0) as u64)
            }
            Err(err) => { eprintln!("[hyperliquid flowscan] token: {err}, next try in {}s", wait.as_secs()); let w = wait; wait = backoff(w); w }
        };
        tokio::time::sleep(pause).await;
    }
}

/// One socket for `coins`: connects with the current token, Up (kind counts) on its first frame, Down when it ends;
/// reconnects at once with the token kept fresh, backing off from BACKOFF_MIN while sessions stay under a minute.
async fn flowscan_socket(e: Emit, i: usize, coins: Vec<Arc<str>>, mut tok: tokio::sync::watch::Receiver<Option<(String, i64)>>, conn_tx: ConnTx) {
    let name: Arc<str> = format!("hyperliquid perp flowscan {i}").into();
    let set: HashSet<Arc<str>> = coins.iter().cloned().collect();
    let mut wait = BACKOFF_MIN;
    loop {
        let t = loop {
            if let Some(t) = usable(&tok.borrow_and_update(), now_ms()) { break t }
            if tok.changed().await.is_err() { return }
        };
        let mut spec = Spec::new(&*name, format!("{FLOWSCAN_WS}?token={t}")).prio(ws::Prio::P2);
        for c in &coins { spec = spec.sub(json!({"type": "sub", "coin": &**c, "nSigFigs": null, "mantissa": null}).to_string()) }
        let (started, mut up, mut diffs) = (std::time::Instant::now(), false, HashMap::<Arc<str>, CountDiff>::new());
        let (e2, set2, n2, ctx) = (e.clone(), &set, name.clone(), conn_tx.clone());
        let r = ws::once(&spec, |f| {
            let Frame::Text(t) = f else { return true };
            let Ok(v) = serde_json::from_str::<Value>(t) else { return true };
            if !up { up = true; let _ = ctx.send(ConnEvent::Up { name: n2.clone(), symbols: coins.iter().cloned().collect(), kinds: &["counts"], recv: now_ms() }); }
            if v["type"] != "book" { return true }
            if let Some(c) = v["coin"].as_str().and_then(|c| set2.get(c)) {
                e2.send_arc(c, v["time"].as_i64().unwrap_or(0), diffs.entry(c.clone()).or_default().diff(&v["levels"]));
            }
            true
        }).await;
        if up { let _ = conn_tx.send(ConnEvent::Down { name: name.clone(), recv: now_ms() }); }
        if let Err(err) = r { eprintln!("[{name}] {err:#}"); }
        if started.elapsed() > Duration::from_secs(60) { wait = BACKOFF_MIN }
        tokio::time::sleep(wait).await;
        wait = backoff(wait);
    }
}

/// per perp dex ("" = the default one), its coin names in meta order: allDexsAssetCtxs sends ctxs by that position
type Names = Arc<RwLock<HashMap<String, Vec<String>>>>;

/// meta of every perp dex (weight 20 each, every 10 min), through `post_json` for the reason `instruments` gives
async fn dex_names(names: &Names) -> anyhow::Result<()> {
    let mut out = HashMap::new();
    for d in ws::post_json(INFO, &json!({"type": "perpDexs"})).await?.as_array().into_iter().flatten() {
        let mut req = json!({"type": "meta"});
        let dex = d["name"].as_str().unwrap_or("").to_string();
        if !dex.is_empty() { req["dex"] = json!(dex) }
        let m = ws::post_json(INFO, &req).await?;
        out.insert(dex, m["universe"].as_array().into_iter().flatten().map(|u| u["name"].as_str().unwrap_or("").to_string()).collect());
    }
    *names.write().unwrap() = out;
    Ok(())
}

/// allDexsAssetCtxs: `{"ctxs": [[dex, [ctx, ..]], ..]}`; before the first meta arrives a push is skipped
fn on_ctxs(e: &Emit, table: &HashSet<Arc<str>>, names: &HashMap<String, Vec<String>>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return };
    match v["channel"].as_str() {
        Some("allDexsAssetCtxs") => for d in v["data"]["ctxs"].as_array().into_iter().flatten() {
            let Some(n) = d[0].as_str().and_then(|dex| names.get(dex)) else { continue };
            emit_ctxs(e, table, n.iter().map(String::as_str).zip(d[1].as_array().into_iter().flatten()));
        },
        Some("error") => eprintln!("[hyperliquid perp ctxs] {t}"),
        _ => {}
    }
}

/// (name, ctx) pairs: funding is hourly already, oraclePx is the index
fn emit_ctxs<'a>(e: &Emit, table: &HashSet<Arc<str>>, rows: impl Iterator<Item = (&'a str, &'a Value)>) {
    let next = next_hour(now_ms());
    for (n, c) in rows {
        let Some(sym) = table.get(n) else { continue };
        let mark = num(&c["markPx"]);
        e.send_arc(sym, 0, Event::Mark { mark, index: opt_num(&c["oraclePx"]), funding: opt_num(&c["funding"]), next_funding_ms: Some(next) });
        let oi = num(&c["openInterest"]);
        e.send_arc(sym, 0, Event::OpenInterest { oi, oi_usd: Some(oi * mark) });
        // the venue's 24 h numbers (no 24 h high / low in the ctx; last = mid)
        e.send_arc(sym, 0, Event::Ticker { last: opt_num(&c["midPx"]).unwrap_or(mark), open24h: num(&c["prevDayPx"]), high: f64::NAN, low: f64::NAN,
            vol: num(&c["dayBaseVlm"]), quote_vol: num(&c["dayNtlVlm"]) });
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    #[test]
    fn grouping_follows_the_book_bin() {
        let px = 82_300.0;
        assert_eq!(grouping(1.0, px), None);
        assert_eq!(grouping(2.0, px), Some((5, Some(2), 2.0)));
        assert_eq!(grouping(5.0, px), Some((5, Some(5), 5.0)));
        assert_eq!(grouping(10.0, px), Some((4, None, 10.0)));
        assert_eq!(grouping(50.0, px), Some((4, None, 10.0)));
        assert_eq!(grouping(0.5, 3_000.0), Some((5, Some(5), 0.5)));
    }

    #[test]
    fn grouped_ladder_extends_exact_book_without_double_count() {
        // exact bids 82395..82380 (sum 4); grouped bucket [82300, 82400) holds them plus 6 below the edge
        let mut b = vec![(82395.0, 1.0), (82390.0, 1.0), (82385.0, 1.0), (82380.0, 1.0)];
        extend(&mut b, &[(82300.0, 10.0), (82200.0, 7.0)], 100.0, true);
        assert_eq!(&b[4..], &[(82300.0, 6.0), (82200.0, 7.0)]);
        // asks: (82300, 82400] is all exact (skipped); (82400, 82500] holds 82410 (2) plus 3 beyond
        let mut a = vec![(82396.0, 1.0), (82410.0, 2.0)];
        extend(&mut a, &[(82400.0, 9.0), (82500.0, 5.0), (82600.0, 4.0)], 100.0, false);
        assert_eq!(&a[2..], &[(82500.0, 3.0), (82600.0, 4.0)]);
    }
}

#[cfg(test)]
mod all_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Hyperliquid, market: Market::Perp, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn set(v: &[&str]) -> HashSet<Arc<str>> { v.iter().map(|s| Arc::from(*s)).collect() }
    fn ids(v: &[&str]) -> Vec<Arc<str>> { v.iter().map(|s| Arc::from(*s)).collect() }
    fn frame(f: &mut impl FnMut(Frame), v: Value) { f(Frame::Text(&v.to_string())) }

    #[test]
    fn instruments_from_meta_and_spot_meta() {
        let meta = json!({"universe": [{"name": "BTC"}, {"name": "OLD", "isDelisted": true}, {"name": "xyz:GOLD"}]});
        let v = parse_perps(&meta);
        let got: Vec<_> = v.iter().map(|i| (&*i.symbol, i.base.as_str(), i.quote.as_str(), i.funding_hours)).collect();
        assert_eq!(got, [("BTC", "BTC", "USDC", Some(1)), ("xyz:GOLD", "XAU", "USDC", Some(1))]);
        let spot = json!({"tokens": [{"name": "USDC", "index": 0}, {"name": "PURR", "index": 1}, {"name": "UBTC", "index": 197}],
            "universe": [{"name": "PURR/USDC", "tokens": [1, 0]}, {"name": "@142", "tokens": [197, 0]}, {"name": "@9", "tokens": [5, 0]}]});
        let v = parse_spot(&spot);
        let got: Vec<_> = v.iter().map(|i| (&*i.symbol, i.base.as_str(), i.quote.as_str(), i.ct_val)).collect();
        assert_eq!(got, [("PURR/USDC", "PURR", "USDC", 1.0), ("@142", "UBTC", "USDC", 1.0)]);
    }

    #[test]
    fn two_subs_per_perp_coin_and_spot_trades_capped_tier_a_first() {
        let m: Vec<Value> = sub_msgs(&ids(&["BTC", "xyz:GOLD"]), &PERP).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
        let got: Vec<_> = m.iter().map(|m| (m["method"].as_str().unwrap(), m["subscription"]["type"].as_str().unwrap(), m["subscription"]["coin"].as_str().unwrap())).collect();
        assert_eq!(got, [("subscribe", "trades", "BTC"), ("subscribe", "l2Book", "BTC"), ("subscribe", "trades", "xyz:GOLD"), ("subscribe", "l2Book", "xyz:GOLD")]);
        assert_eq!(sub_msgs(&ids(&["@1"]), &SPOT).len(), 1);
        assert_eq!(343usize.div_ceil(SUBS_PER_CONN / PERP.subs.len()), 4);
        let coins: Vec<Arc<str>> = (0..400).map(|i| Arc::from(format!("@{i}").as_str())).collect();
        let v = spot_trades(coins, &set(&["@300", "@5"]));
        assert_eq!((v.len(), &*v[0], &*v[1], &*v[2]), (SPOT_TRADES, "@5", "@300", "@0"));
    }

    #[test]
    fn l2book_emits_snapshot_and_bbo_only_when_the_top_moves() {
        let t = set(&["BTC"]);
        let book = |bid: &str, deep: &str| json!({"channel": "l2Book", "data": {"coin": "BTC", "time": 7,
            "levels": [[{"px": bid, "sz": "1", "n": 1}, {"px": deep, "sz": "5", "n": 2}], [{"px": "101", "sz": "2", "n": 1}]]}});
        let m = collect(|e| {
            let mut st = HlState::default();
            let mut f = |f: Frame| on_all(e, &t, None, &mut st, f);
            frame(&mut f, book("100", "99"));
            frame(&mut f, book("100", "98")); // deeper level moved: book only
            frame(&mut f, book("100.5", "98"));
            frame(&mut f, json!({"channel": "l2Book", "data": {"coin": "ETH", "time": 7, "levels": [[], []]}}));
        });
        let kinds: Vec<_> = m.iter().map(|m| m.ev.kind()).collect();
        assert_eq!(kinds, ["book", "bbo", "book", "book", "bbo"]);
        assert!(matches!(&m[0].ev, Event::Book { snapshot: true, bids, asks } if bids.len() == 2 && asks == &[(101.0, 2.0)]));
        assert!(matches!(m[4].ev, Event::Bbo { bid, bid_qty, ask, ask_qty } if (bid, bid_qty, ask, ask_qty) == (100.5, 1.0, 101.0, 2.0)) && m[4].ts == 7);
    }

    #[test]
    fn trades_carry_both_wallets() {
        let t = set(&["BTC"]);
        let (b, s) = ("0xe90bf24e807df04f1513d50002d78bfc22ee84d9", "0x62938ac3c1fe3d2a56827137c04a2da2a1ca78ed");
        let m = collect(|e| {
            let mut f = |f: Frame| on_all(e, &t, None, &mut HlState::default(), f);
            frame(&mut f, json!({"channel": "trades", "data": [{"coin": "BTC", "side": "A", "px": "10", "sz": "2", "time": 5, "users": [b, s]},
                {"coin": "BTC", "side": "B", "px": "10", "sz": "1", "time": 6, "users": ["0xbad", s]}]}));
        });
        let by = m[0].by.as_deref().unwrap();
        assert_eq!((hex::encode(by[0]), hex::encode(by[1])), (b[2..].to_string(), s[2..].to_string()));
        assert!(m[1].by.is_none(), "a malformed address names no one");
    }

    #[test]
    fn first_trades_push_after_subscribe_is_skipped_per_coin() {
        let t = set(&["BTC", "ETH"]);
        let ack = |c: &str| json!({"channel": "subscriptionResponse", "data": {"method": "subscribe", "subscription": {"type": "trades", "coin": c}}});
        let tr = |c: &str, side: &str| json!({"channel": "trades", "data": [{"coin": c, "side": side, "px": "10", "sz": "2", "time": 5}]});
        let m = collect(|e| {
            let mut st = HlState::default();
            let mut f = |f: Frame| on_all(e, &t, None, &mut st, f);
            frame(&mut f, ack("BTC"));
            frame(&mut f, ack("ETH"));
            frame(&mut f, tr("BTC", "B")); // history: dropped
            frame(&mut f, tr("BTC", "A"));
            frame(&mut f, tr("ETH", "B")); // ETH's history: dropped
            frame(&mut f, tr("ETH", "B"));
        });
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, matches!(m.ev, Event::Trade { side: Side::Buy, .. }))).collect();
        assert_eq!(got, [("BTC", false), ("ETH", true)]);
        assert!(matches!(m[0].ev, Event::Trade { px, qty, .. } if px == 10.0 && qty == 2.0) && m[0].ts == 5);
    }

    #[test]
    fn all_mids_emit_changed_spot_mids_only() {
        let t = set(&["@1", "PURR/USDC"]);
        let mids = |a: &str| json!({"channel": "allMids", "data": {"mids": {"@1": a, "PURR/USDC": "0.2", "BTC": "80000", "@999": "1"}}});
        let m = collect(|e| {
            let mut st = HlState::default();
            let mut f = |f: Frame| on_all(e, &t, None, &mut st, f);
            frame(&mut f, mids("1.5"));
            frame(&mut f, mids("1.5"));
            frame(&mut f, mids("1.6"));
        });
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, match m.ev { Event::Bbo { bid, ask, bid_qty, ask_qty } if bid_qty == 0.0 && ask_qty == 0.0 && bid == ask => bid, _ => -1.0 })).collect();
        assert_eq!(got.len(), 3);
        assert!(got.contains(&("@1", 1.5)) && got.contains(&("PURR/USDC", 0.2)));
        assert_eq!(got[2], ("@1", 1.6));
    }

    #[test]
    fn asset_ctxs_emit_mark_oi_and_ticker_for_live_coins() {
        let t = set(&["BTC", "xyz:GOLD", "@1"]);
        let names: HashMap<String, Vec<String>> = [("".into(), vec!["OLD".into(), "BTC".into()]), ("xyz".into(), vec!["xyz:GOLD".into()])].into();
        // allDexsAssetCtxs as the venue sends it (captured 2026-11-03, trimmed); an unknown dex is skipped
        let v = json!({"channel": "allDexsAssetCtxs", "data": {"ctxs": [
            ["", [{"markPx": "1", "oraclePx": "1", "funding": "0", "openInterest": "1"},
                  {"funding": "0.0000125", "openInterest": "2", "prevDayPx": "77862.0", "dayNtlVlm": "2782442445.18", "oraclePx": "79990", "markPx": "80000", "midPx": "80000.5", "dayBaseVlm": "36042.55"}]],
            ["xyz", [{"markPx": "4000", "oraclePx": "4001", "funding": "0", "openInterest": "3", "prevDayPx": "3900", "dayNtlVlm": "1", "dayBaseVlm": "1"}]],
            ["new", [{"markPx": "5"}]]]}});
        let m = collect(|e| on_ctxs(e, &t, &names, Frame::Text(&v.to_string())));
        assert_eq!(m.len(), 6);
        assert_eq!(m.iter().filter(|m| &*m.symbol == "xyz:GOLD").count(), 3);
        assert!(matches!(m[2].ev, Event::Ticker { last, open24h, quote_vol, .. } if last == 80000.5 && open24h == 77862.0 && quote_vol == 2782442445.18));
        // spotAssetCtxs on the spot mids socket: keyed by coin
        let sp = json!({"channel": "spotAssetCtxs", "data": [{"prevDayPx": "12.093", "dayNtlVlm": "18025.5", "markPx": "12.02", "midPx": "12.006", "coin": "@1", "dayBaseVlm": "1501.85"},
            {"coin": "@999", "markPx": "1"}]});
        let s = collect(|e| on_all(e, &t, None, &mut HlState::default(), Frame::Text(&sp.to_string())));
        assert!(s.len() == 1 && matches!(s[0].ev, Event::Ticker { last, open24h, vol, .. } if last == 12.006 && open24h == 12.093 && vol == 1501.85));
        let Event::Mark { mark, index, funding, next_funding_ms } = m[0].ev else { panic!("{:?}", m[0].ev) };
        assert_eq!((mark, index, funding), (80000.0, Some(79990.0), Some(0.0000125)));
        assert!(next_funding_ms.is_some_and(|t| t > now_ms() && t % 3_600_000 == 0));
        assert!(matches!(m[1].ev, Event::OpenInterest { oi, oi_usd: Some(u) } if oi == 2.0 && u == 160_000.0));
    }

    #[tokio::test]
    async fn add_respects_perp_socket_room_and_spot_trades_cap() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let ab = || Abort(tokio::spawn(async {}));
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USDC".into(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        let mk = |list: Vec<Arc<str>>, feeds: &'static Feeds| { let (dyn_tx, drx) = mpsc::unbounded_channel(); (Conn { name: "hl 0".into(), up: Arc::new(AtomicBool::new(true)), counts: None, list: Arc::new(Mutex::new(list)), feeds, dyn_tx, _tasks: [ab(), ab()] }, drx) };
        // perp: one coin of room on the last socket, B is known already
        let e = Emit { ex: Exchange::Hyperliquid, market: Market::Perp, tx: tx.clone() };
        let full: Vec<Arc<str>> = (0..SUBS_PER_CONN / 2 - 1).map(|i| Arc::from(format!("C{i}").as_str())).collect();
        let (c, mut drx) = mk(full, &PERP);
        let mut conns = vec![c];
        let table: Table = Arc::new(RwLock::new(set(&["B"])));
        add_symbols(&e, &mut conns, vec![ins("A"), ins("B"), ins("A")], &PERP, None, usize::MAX, &table, &ctx);
        let sent: Vec<_> = std::iter::from_fn(|| drx.try_recv().ok()).collect();
        assert_eq!((conns.len(), conns[0].list.lock().unwrap().len(), sent.len()), (1, SUBS_PER_CONN / 2, 2));
        let Ok(ConnEvent::Up { symbols, kinds, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!((symbols.len(), kinds), (SUBS_PER_CONN / 2, PERP.kinds));
        // spot: the table takes every pair (allMids), trades only up to the cap
        let e = Emit { ex: Exchange::Hyperliquid, market: Market::Spot, tx };
        let (c, mut drx) = mk(ids(&["@0"]), &SPOT);
        let mut conns = vec![c];
        let table: Table = Arc::new(RwLock::new(set(&["@0"])));
        add_symbols(&e, &mut conns, vec![ins("@1"), ins("@2"), ins("@3")], &SPOT, None, 2, &table, &ctx);
        assert_eq!((table.read().unwrap().len(), conns[0].list.lock().unwrap().len()), (4, 2));
        assert_eq!(std::iter::from_fn(|| drx.try_recv().ok()).count(), 1);
    }

    /// Live, about 4 minutes, alone on this IP (it takes the whole subscription budget):
    /// `cargo test --release --lib -- --ignored live_subscription_release --nocapture`.
    /// The cap is per exit IP and a proxy may spread sockets over several exits (seen 2026-10-27: two sockets held
    /// 600 + 600), so nothing here depends on two sockets sharing one: X asks for 1,050 (the cap answers), unsubscribes
    /// 200 and asks for 200 fresh ones (do they fit?); then a probe socket whose one subscribe is refused (so it is on
    /// X's exit) asks for 50 right after X closes, again every 5 s (are a closed socket's slots free at once?).
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_subscription_release() {
        ws::cli_proxy();
        let mut coins: Vec<Arc<str>> = instruments(Market::Perp).await.unwrap().into_iter().map(|i| i.symbol).collect();
        coins.extend(instruments(Market::Spot).await.unwrap().into_iter().map(|i| i.symbol));
        // candles push on trades only: little inbound while nothing is read during the subscribes
        let msg = |m: &str, c: &str, iv: &str| json!({"method": m, "subscription": {"type": "candle", "coin": c, "interval": iv}}).to_string();
        let subs: Vec<(Arc<str>, &str)> = ["1m", "5m", "15m"].into_iter().flat_map(|iv| coins.iter().map(move |c| (c.clone(), iv))).collect();
        assert!(subs.len() >= 1850, "{} subscriptions", subs.len());
        let all = |r: std::ops::Range<usize>, m: &str| subs[r].iter().map(|(c, iv)| msg(m, c, iv)).collect::<Vec<_>>();
        #[derive(Default)]
        struct Count { acks: AtomicUsize, unacks: AtomicUsize, errs: Mutex<Vec<String>> }
        let open = |name: &str, msgs: Vec<String>| {
            let (c, (tx, rx)) = (Arc::new(Count::default()), mpsc::unbounded_channel());
            let sp = Spec::new(name, WS_API).send_gap(Duration::from_millis(100)).ping(Duration::from_secs(30), r#"{"method":"ping"}"#).dynamic(move || msgs.clone(), rx);
            let (c2, name) = (c.clone(), name.to_string());
            let task = tokio::spawn(async move {
                let r = ws::once(&sp, |f| {
                    let Frame::Text(t) = f else { return true };
                    let v: Value = serde_json::from_str(t).unwrap_or_default();
                    match (v["channel"].as_str(), v["data"]["method"].as_str()) {
                        (Some("subscriptionResponse"), Some("subscribe")) => { c2.acks.fetch_add(1, Ordering::Relaxed); }
                        (Some("subscriptionResponse"), Some("unsubscribe")) => { c2.unacks.fetch_add(1, Ordering::Relaxed); }
                        (Some("error"), _) => c2.errs.lock().unwrap().push(t.to_string()),
                        _ => {}
                    }
                    true
                }).await;
                println!("[{name}] session ended: {r:?}");
            });
            (c, tx, task)
        };
        let errs = |c: &Count| c.errs.lock().unwrap().len();
        let acks = |c: &Count| c.acks.load(Ordering::Relaxed);
        // answers (acks + errors) seen on a socket
        let seen = |c: &Count| c.acks.load(Ordering::Relaxed) + c.errs.lock().unwrap().len();
        let wait = |c: Arc<Count>, n: usize| async move {
            let t0 = std::time::Instant::now();
            while seen(&c) < n && t0.elapsed() < Duration::from_secs(180) { tokio::time::sleep(Duration::from_millis(250)).await }
            t0.elapsed().as_secs_f64()
        };
        let (x, xtx, xt) = open("X", all(0..1050, "subscribe"));
        let s = wait(x.clone(), 1050).await;
        println!("X: {} acks, {} errors after {s:.1}s; first error: {:?}", acks(&x), errs(&x), x.errs.lock().unwrap().first());
        assert!(errs(&x) > 0, "no cap within 1,050 subscriptions on one socket");
        // the first 200 asked were acked (the refusals came once the cap was full)
        let (x0, e0) = (acks(&x), errs(&x));
        for m in all(0..200, "unsubscribe").into_iter().chain(all(1050..1250, "subscribe")) { xtx.send(m).unwrap() }
        let s = wait(x.clone(), x0 + e0 + 200).await;
        println!("X after 200 unsubscribes: {} unsubscribe acks, {} fresh acks, {} fresh errors after {s:.1}s", x.unacks.load(Ordering::Relaxed), acks(&x) - x0, errs(&x) - e0);
        assert_eq!(acks(&x) - x0, 200, "an unsubscribe frees its slot");
        let mut probe = None;
        for i in 0..8 {
            let (p, ptx, pt) = open(&format!("P{i}"), all(1250 + i..1251 + i, "subscribe"));
            wait(p.clone(), 1).await;
            let on_x = errs(&p) > 0;
            println!("P{i}: {}", if on_x { "refused: on X's exit" } else { "acked: another exit" });
            if on_x { probe = Some((p, ptx, pt)); break }
            pt.abort();
        }
        let Some((p, ptx, _pt)) = probe else { panic!("no probe socket landed on X's exit") };
        xt.abort();
        let t0 = std::time::Instant::now();
        let mut k = 0;
        let fit = loop {
            let n0 = seen(&p);
            let (a0, from) = (acks(&p), 1300 + 50 * k);
            for m in all(from..from + 50, "subscribe") { ptx.send(m).unwrap() }
            wait(p.clone(), n0 + 50).await;
            let got = acks(&p) - a0;
            println!("+{:.1}s after X closed: {got} of 50 fit", t0.elapsed().as_secs_f64());
            if got == 50 || k == 10 { break got }
            k += 1;
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        assert_eq!(fit, 50, "a closed socket frees its slots");
    }
}
