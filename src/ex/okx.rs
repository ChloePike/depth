//! OKX v5: everything (spot, margin, USDT swaps, options) streams from ws /public; REST for
//! instrument metadata, borrow rates and rubik long/short stats.
//!
//! Units: swap and option sizes are converted from contracts to base units (BTC) using
//! ctVal * ctMult. Option prices (mark, bbo, trades) are quoted by OKX in BTC and emitted in USD:
//! mark/bbo are multiplied by the latest BTC-USD index, trades by the index carried in the trade.
//! Option greeks are OKX's Black-Scholes greeks (deltaBS, gammaBS, vegaBS, thetaBS; USD terms).
use crate::ex::{conn_events, CountsOf};
use crate::ws::{self, Frame, Spec};
use crate::*;
use anyhow::bail;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WS: &str = "wss://ws.okx.com:8443/ws/v5/public";
const REST: &str = "https://www.okx.com/api/v5";

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Okx, market: sub.market, tx };
    let (b, q) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    match sub.market {
        Market::Spot => vec![tokio::spawn(book_feed(e, format!("{b}-{q}"), 1.0))],
        // the margin book is the spot book (Spot already streams it): only the borrow rates are new
        Market::Margin => {
            let sym = format!("{b}-{q}");
            vec![tokio::spawn(ws::poll("okx borrow".into(), Duration::from_secs(300), move || poll_borrow(e.clone(), sym.clone(), [b.clone(), q.clone()])))]
        }
        Market::Perp => {
            let sym = format!("{b}-{q}-SWAP");
            let (e2, sym2) = (e.clone(), sym.clone());
            vec![
                tokio::spawn(async move { let ct = contract_size(&sym).await; book_feed(e, sym, ct).await }),
                tokio::spawn(ws::poll("okx ls".into(), Duration::from_secs(60), move || poll_ls(e2.clone(), sym2.clone()))),
            ]
        }
        Market::Option => vec![tokio::spawn(option_feed(e, format!("{b}-USD"), b, false))],
    }
}

/// `ex::spawn_option_stats`: the family's opt-summary + option-trades only (no per-instrument mark-price / tickers)
pub fn option_stats(base: &str, tx: Tx) -> Vec<JoinHandle<()>> {
    let b = base.to_uppercase();
    vec![tokio::spawn(option_feed(Emit { ex: Exchange::Okx, market: Market::Option, tx }, format!("{b}-USD"), b, true))]
}

/// GET {REST}/{path}, returns `data` or fails on a non-zero OKX code
async fn get(path: &str) -> anyhow::Result<Value> { data(path, ws::get_json(&format!("{REST}/{path}")).await?) }

/// `get` under the host's REST meter (weight 1): the full-market and history calls
async fn get_w(path: &str) -> anyhow::Result<Value> { data(path, ws::get_json_w(&format!("{REST}/{path}"), 1).await?) }

fn data(path: &str, mut v: Value) -> anyhow::Result<Value> {
    if v["code"] != "0" { bail!("okx {path}: {} {}", v["code"], v["msg"]) }
    Ok(v["data"].take())
}

/// Funding interval in ms from a `funding-rate` row: fundingRate settles at fundingTime and accrues over
/// [prevFundingTime, fundingTime]; no dedicated interval field exists (fallback: nextFundingTime - fundingTime)
fn funding_span_ms(d: &Value) -> i64 {
    let (prev, at, next) = (ms(&d["prevFundingTime"]), ms(&d["fundingTime"]), ms(&d["nextFundingTime"]));
    if prev > 0 && at > prev { at - prev } else { next - at }
}

fn arg(channel: &str, inst: &str) -> Value { json!({ "channel": channel, "instId": inst }) }
/// OKX timestamps are ms strings
fn ms(v: &Value) -> i64 { v.as_str().and_then(|s| s.parse().ok()).or(v.as_i64()).unwrap_or(0) }
fn side(v: &Value) -> Side { if v == "sell" { Side::Sell } else { Side::Buy } }
fn spec(name: String) -> Spec { Spec::new(name, WS).ping(Duration::from_secs(25), "ping") }

/// aborts the task when dropped
struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

/// contracts -> base units for a swap; retried until the REST call succeeds
async fn contract_size(sym: &str) -> f64 {
    loop {
        match ct_val(sym).await {
            Ok(x) => return x,
            Err(err) => eprintln!("[okx] {err:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn ct_val(sym: &str) -> anyhow::Result<f64> {
    let d = get(&format!("public/instruments?instType=SWAP&instId={sym}")).await?;
    if num(&d[0]["ctVal"]) > 0.0 { Ok(num(&d[0]["ctVal"]) * opt_num(&d[0]["ctMult"]).unwrap_or(1.0)) } else { bail!("no ctVal for {sym}: {d}") }
}

/// per-session state of the spot/swap connection
#[derive(Default)]
struct St { seq: Option<i64>, index: Option<f64>, funding: Option<f64>, next_funding: Option<i64> }

/// Spot (mult 1) or swap (mult = contract size). `books` is a 400-level snapshot + incremental
/// stream; a seqId gap tears the session down and resubscribes for a fresh snapshot.
async fn book_feed(e: Emit, sym: String, mult: f64) {
    let mut args = vec![arg("books", &sym), arg("bbo-tbt", &sym), arg("trades", &sym)];
    if let Some(idx) = sym.strip_suffix("-SWAP") {
        args.extend([arg("mark-price", &sym), arg("funding-rate", &sym), arg("open-interest", &sym), arg("index-tickers", idx),
            json!({ "channel": "liquidation-orders", "instType": "SWAP" })]);
    }
    let sub = json!({ "op": "subscribe", "args": args }).to_string();
    let (gap_tx, mut gap_rx) = mpsc::unbounded_channel();
    loop {
        let (e, s, g, mut st) = (e.clone(), sym.clone(), gap_tx.clone(), St::default());
        let _task = Abort(tokio::spawn(ws::run(spec(format!("okx {:?}", e.market)).sub(sub.clone()),
            move |f| on_msg(&e, &s, mult, &mut st, &g, f))));
        gap_rx.recv().await;
        eprintln!("[okx] {sym} book sequence gap, resubscribing");
    }
}

fn on_msg(e: &Emit, sym: &str, mult: f64, st: &mut St, gap: &mpsc::UnboundedSender<()>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<Value>(t) else { return }; // "pong"
    if v["event"] == "error" { eprintln!("[okx] {t}"); }
    let ch = v["arg"]["channel"].as_str().unwrap_or("");
    let lv = |x: &Value| levels(x).into_iter().map(|(p, q)| (p, q * mult)).collect::<Vec<_>>();
    for d in v["data"].as_array().into_iter().flatten() {
        let ts = ms(&d["ts"]);
        match ch {
            "books" => {
                // ponytail: OKX now sends checksum 0, so only seqId continuity is checked
                let snapshot = v["action"] == "snapshot";
                if !snapshot && (st.seq.is_none() || d["prevSeqId"].as_i64() != st.seq) {
                    if st.seq.take().is_some() { let _ = gap.send(()); }
                    return;
                }
                st.seq = d["seqId"].as_i64();
                e.send(sym, ts, Event::Book { snapshot, bids: lv(&d["bids"]), asks: lv(&d["asks"]) });
                e.send(sym, ts, counts(snapshot, d, mult));
            }
            "bbo-tbt" => {
                let (b, a) = (&d["bids"][0], &d["asks"][0]);
                e.send(sym, ts, Event::Bbo { bid: num(&b[0]), bid_qty: num(&b[1]) * mult, ask: num(&a[0]), ask_qty: num(&a[1]) * mult });
            }
            "trades" => e.send(sym, ts, Event::Trade { px: num(&d["px"]), qty: num(&d["sz"]) * mult, side: side(&d["side"]) }),
            "index-tickers" => st.index = opt_num(&d["idxPx"]),
            "funding-rate" => {
                let (at, span) = (ms(&d["fundingTime"]), funding_span_ms(d));
                let hours = (span > 0).then(|| span as f64 / 3_600_000.0);
                st.funding = opt_num(&d["fundingRate"]).zip(hours).map(|(r, h)| r / h);
                st.next_funding = Some(at).filter(|t| *t > 0);
            }
            "mark-price" => e.send(sym, ts, Event::Mark { mark: num(&d["markPx"]), index: st.index, funding: st.funding, next_funding_ms: st.next_funding }),
            "open-interest" => e.send(sym, ts, Event::OpenInterest { oi: num(&d["oiCcy"]), oi_usd: opt_num(&d["oiUsd"]) }),
            "liquidation-orders" if d["instId"] == sym => {
                for x in d["details"].as_array().into_iter().flatten() {
                    e.send(sym, ms(&x["ts"]), Event::Liquidation { px: num(&x["bkPx"]), qty: num(&x["sz"]) * mult, side: side(&x["side"]) });
                }
            }
            _ => {}
        }
    }
}

/// The 4th field of a `books` level is its number of orders: drives the L3 inference (agg)
fn counts(snapshot: bool, d: &Value, mult: f64) -> Event {
    let cnt = |x: &Value| x.as_array().map(|a| a.iter().map(|l| (num(&l[0]), num(&l[1]) * mult, num(&l[3]) as u32)).collect::<Vec<_>>()).unwrap_or_default();
    Event::Counts { snapshot, bids: cnt(&d["bids"]), asks: cnt(&d["asks"]) }
}

/// `rate` is a daily rate (market-wide basic tier), annualized x365
async fn poll_borrow(e: Emit, sym: String, assets: [String; 2]) -> anyhow::Result<()> {
    let d = get("public/interest-rate-loan-quota").await?;
    for r in d[0]["basic"].as_array().into_iter().flatten() {
        if let Some(a) = assets.iter().find(|a| r["ccy"] == a.as_str()) {
            e.send(&sym, 0, Event::BorrowRate { asset: a.clone(), apr: num(&r["rate"]) * 365.0 });
        }
    }
    Ok(())
}

async fn poll_ls(e: Emit, sym: String) -> anyhow::Result<()> {
    for (path, kind) in [("contracts/long-short-account-ratio-contract", LsKind::Accounts),
                         ("contracts/long-short-account-ratio-contract-top-trader", LsKind::TopAccounts),
                         ("contracts/long-short-position-ratio-contract-top-trader", LsKind::TopPositions),
                         ("taker-volume-contract", LsKind::TakerVolume)] {
        let d = get(&format!("rubik/stat/{path}?instId={sym}&period=5m&limit=2")).await?;
        // the newest taker-volume bucket can be half-filled (one side 0), so take the first complete row
        let Some(r) = d.as_array().into_iter().flatten().find(|r| r.as_array().is_some_and(|a| a.len() > 1 && a[1..].iter().all(|x| num(x) > 0.0))) else { continue };
        // taker volume rows are [ts, sellVol, buyVol]; ratio rows are [ts, long/short]
        let (ratio, long_pct) = if kind == LsKind::TakerVolume { (num(&r[2]) / num(&r[1]), None) }
                                else { let x = num(&r[1]); (x, Some(x / (1.0 + x))) };
        e.send(&sym, ms(&r[0]), Event::LongShort { kind, ratio, long_pct });
    }
    Ok(())
}

/// Whole option chain of one instFamily on one connection: opt-summary + option-trades by family,
/// mark-price + tickers per instId (~650 each, sent in chunks to stay under the 64KB request cap).
/// `stats_only` (the core server): the two family channels alone; opt-summary carries every option's IV, greeks and
/// forward once a second, which is all the per-minute stats read, and option-trades carries its own index.
async fn option_feed(e: Emit, family: String, base: String, stats_only: bool) {
    loop {
        let list = match get(&format!("public/instruments?instType=OPTION&instFamily={family}")).await {
            Ok(d) => d,
            // 51000: OKX lists no options for this underlying; nothing to retry
            Err(err) if format!("{err:#}").contains("\"51000\"") => return,
            Err(err) => { eprintln!("[okx option] {err:#}"); tokio::time::sleep(Duration::from_secs(10)).await; continue }
        };
        // the listing (a Value tree of every strike, ~3 MB a family) goes before the 6 h session: only the args stay
        let (mult, args) = {
            let mut mult = 0.01;
            let mut ids = vec![];
            for o in list.as_array().into_iter().flatten() {
                let id = o["instId"].as_str().unwrap_or("");
                mult = num(&o["ctVal"]) * num(&o["ctMult"]);
                e.send(id, 0, Event::OptionInfo { underlying: base.clone(), expiry_ms: ms(&o["expTime"]), strike: num(&o["stk"]), call: o["optType"] == "C" });
                ids.push(id);
            }
            (mult, option_args(&family, &ids, stats_only))
        };
        drop(list);
        let mut sp = spec("okx option".into());
        for c in args.chunks(300) { sp = sp.sub(json!({ "op": "subscribe", "args": c }).to_string()); }
        let (e2, mut idx, mut fwd) = (e.clone(), f64::NAN, HashMap::new());
        // ponytail: chain is re-listed by restarting every 6h; strikes listed in between stream only after that
        let _ = tokio::time::timeout(Duration::from_secs(6 * 3600), ws::run(sp, move |f| on_option(&e2, mult, &mut idx, &mut fwd, f))).await;
    }
}

/// The option socket's subscribe args: the family channels, plus mark-price + tickers per instId unless `stats_only`
fn option_args(family: &str, ids: &[&str], stats_only: bool) -> Vec<Value> {
    let mut args = vec![json!({ "channel": "opt-summary", "instFamily": family }), json!({ "channel": "option-trades", "instType": "OPTION", "instFamily": family })];
    if stats_only { return args }
    args.push(arg("index-tickers", family));
    for id in ids { args.extend([arg("mark-price", id), arg("tickers", id)]); }
    args
}

/// An option-socket frame borrowed from its text (perf: its Value tree per push was 7% of the collector's core; ~650
/// mark-price and tickers rows per base arrive every second). Every number OKX sends is a string; absent = NaN as `num` read it.
#[derive(Deserialize)]
struct OptAll<'a> {
    #[serde(borrow, default)] event: Option<&'a str>,
    #[serde(borrow, default)] arg: Arg<'a>,
    #[serde(borrow, default)] data: Vec<OptRow<'a>>,
}
#[derive(Deserialize)]
struct OptRow<'a> {
    #[serde(borrow, default, rename = "instId")] inst_id: &'a str,
    #[serde(borrow, default)] ts: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "idxPx")] idx_px: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "markVol")] mark_vol: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "bidVol")] bid_vol: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "askVol")] ask_vol: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "deltaBS")] delta: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "gammaBS")] gamma: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "vegaBS")] vega: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "thetaBS")] theta: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "fwdPx")] fwd_px: Option<&'a RawValue>,
    #[serde(borrow, default)] px: Option<&'a RawValue>,
    #[serde(borrow, default)] sz: Option<&'a RawValue>,
    #[serde(borrow, default)] side: &'a str,
    #[serde(borrow, default, rename = "markPx")] mark_px: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "bidPx")] bid_px: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "askPx")] ask_px: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "bidSz")] bid_sz: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "askSz")] ask_sz: Option<&'a RawValue>,
}

/// `num` / `opt_num` / `ms` of an optional raw field (a quoted or bare number)
fn rnum(r: Option<&RawValue>) -> f64 { r.map_or(f64::NAN, |r| fl(r.get().trim_matches('"'))) }
fn ropt(r: Option<&RawValue>) -> Option<f64> { let x = rnum(r); x.is_finite().then_some(x) }
fn rms(r: Option<&RawValue>) -> i64 { r.map_or(0, |r| ms_of(r.get().trim_matches('"'))) }

/// `fwd`: last Forward sent per symbol, so it is only emitted on change
fn on_option(e: &Emit, mult: f64, idx: &mut f64, fwd: &mut HashMap<Arc<str>, f64>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let Ok(v) = serde_json::from_str::<OptAll>(t) else { return };
    if v.event == Some("error") { eprintln!("[okx option] {t}"); }
    let ch = v.arg.channel;
    for d in &v.data {
        let (sym, ts): (Arc<str>, i64) = (d.inst_id.into(), rms(d.ts));
        match ch {
            "index-tickers" => *idx = rnum(d.idx_px),
            "opt-summary" => {
                let iv = |v: Option<&RawValue>| ropt(v).filter(|x| *x > 1e-4);
                e.send_arc(&sym, ts, Event::Greeks { mark_iv: rnum(d.mark_vol), bid_iv: iv(d.bid_vol), ask_iv: iv(d.ask_vol),
                    delta: rnum(d.delta), gamma: rnum(d.gamma), vega: rnum(d.vega), theta: rnum(d.theta) });
                // fwdPx is the per-expiry forward, already in USD (unlike the BTC-quoted option prices)
                if let Some(px) = ropt(d.fwd_px).filter(|p| *p > 0.0) {
                    if fwd.insert(sym.clone(), px) != Some(px) { e.send_arc(&sym, ts, Event::Forward { px }); }
                }
            }
            "option-trades" => e.send_arc(&sym, ts, Event::Trade { px: rnum(d.px) * rnum(d.idx_px), qty: rnum(d.sz) * mult, side: side_of(d.side) }),
            _ if !idx.is_finite() => {} // prices below need the index
            "mark-price" => e.send_arc(&sym, ts, Event::Mark { mark: rnum(d.mark_px) * *idx, index: Some(*idx), funding: None, next_funding_ms: None }),
            "tickers" => {
                // empty sides come as "" -> 0
                let z = |v: Option<&RawValue>| ropt(v).unwrap_or(0.0);
                let (bid, ask) = (z(d.bid_px) * *idx, z(d.ask_px) * *idx);
                if bid > 0.0 || ask > 0.0 {
                    e.send_arc(&sym, ts, Event::Bbo { bid, bid_qty: z(d.bid_sz) * mult, ask, ask_qty: z(d.ask_sz) * mult });
                }
            }
            _ => {}
        }
    }
}

/// Recent 1m REST history for the chart; see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// Last `bars` `tf`-minute candles (forming one included) plus, for perps, OI / long-short /
/// taker volume over the same window and settled funding. OKX candles have no taker split, so
/// perps get rubik taker volume (base coin). Perp extras are best effort: a failing endpoint is
/// logged and left empty.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let (b, q) = (sub.base.to_uppercase(), sub.quote.to_uppercase());
    let sym = match sub.market {
        Market::Option => return Ok(History::default()),
        Market::Spot | Market::Margin => format!("{b}-{q}"),
        Market::Perp => format!("{b}-{q}-SWAP"),
    };
    // 1H/4H are Hong Kong time buckets, which coincide with UTC multiples of 1h/4h
    let bar = match tf { 1 => "1m", 5 => "5m", 15 => "15m", 60 => "1H", 240 => "4H", _ => bail!("unsupported timeframe {tf}m") };
    let perp = sub.market == Market::Perp;
    let step = tf as i64 * 60_000;
    let (start, end) = window_tf_until(tf, bars, until);
    // upper bound of every request: the window's last candle for an older page, else now
    let now = until.map_or_else(now_ms, |_| end + step - 1);
    let klines = async {
        let mult = if perp { ct_val(&sym).await? } else { 1.0 };
        // history-candles serves recent bars too (incl. the forming one), 300 per page, 20 req/2s;
        // before/after are exclusive bounds
        let urls = pages(start, now, step, 300).into_iter()
            .map(|(s, e)| format!("market/history-candles?instId={sym}&bar={bar}&before={}&after={}&limit=300", s - 1, e + 1)).collect();
        // rows: [ts, o, h, l, c, vol (contracts for swaps, base for spot), ...]
        let k = rows(urls, 20).await?.iter().map(|r| Kline {
            t: ms(&r[0]), o: num(&r[1]), h: num(&r[2]), l: num(&r[3]), c: num(&r[4]), vol: num(&r[5]) * mult, buy: None,
        }).filter(|x| x.h > 0.0).collect(); // all-zero rows are missing data
        anyhow::Ok(continuous_tf(k, end, bars, tf))
    };
    if !perp { return Ok(History { klines: klines.await?, ..Default::default() }) }

    // rubik stats: periods 5m 15m 30m 1H 2H 4H ...; 100 rows per page, 5 req/2s per endpoint
    // (4 here, the live poller needs one); begin/end are exclusive bounds. Retention depends on the
    // period (about 4d at 5m, 10-15d at 15m, 40-60d at 1H, >200d at 4H; taker volume returns
    // all-zero rows past it), so pages go newest first and stop at the first page without data.
    // ponytail: capped at 20 pages (2000 rows) per endpoint; raise it if charts ask for more bars
    let (pm, period) = [(5, "5m"), (15, "15m"), (60, "1H"), (240, "4H")].into_iter().filter(|p| p.0 <= tf).last().unwrap_or((5, "5m"));
    let ps = pm as i64 * 60_000;
    let start_p = start / ps * ps;
    let stat = |path: &str, extra: &str| {
        stat_rows(pages(start_p, now, ps, 100).into_iter().rev().take(20)
            .map(|(s, e)| format!("rubik/stat/{path}?instId={sym}&period={period}&begin={}&end={}&limit=100{extra}", s - 1, e + 1)).collect())
    };
    // OKX returns all-zero rows for the bucket still being computed, for buckets it lost and past
    // its retention; they are missing data, not zero (agg forward-fills the gap)
    let oi = async {
        // rows: [ts, oi (contracts), oiCcy (base), oiUsd]
        let r = stat("contracts/open-interest-history", "").await?;
        anyhow::Ok(series(r.iter().map(|r| (ms(&r[0]), num(&r[2]))).filter(|(_, x)| *x > 0.0)))
    };
    let long_short = async {
        let r = stat("contracts/long-short-account-ratio-contract", "").await?;
        anyhow::Ok(series(r.iter().map(|r| (ms(&r[0]), num(&r[1]))).filter(|(_, x)| *x > 0.0)))
    };
    let taker = async {
        // unit=0: base coin; rows: [ts, sellVol, buyVol]
        let mut v: Vec<_> = stat("taker-volume-contract", "&unit=0").await?.iter().map(|r| (ms(&r[0]), num(&r[2]), num(&r[1])))
            .filter(|(t, b, s)| *t > 0 && b.is_finite() && s.is_finite() && (*b > 0.0 || *s > 0.0)).collect();
        v.sort_by_key(|x| x.0);
        v.dedup_by_key(|x| x.0);
        // the newest bucket is published empty / half-filled first
        while v.last().is_some_and(|x| x.1 == 0.0 || x.2 == 0.0) { v.pop(); }
        anyhow::Ok(v)
    };
    let funding = async {
        // rates are per interval; fundingTime - prevFundingTime from public/funding-rate is the
        // live connector's interval source. Keep one max interval (8h) before the window start.
        // ponytail: every rate is divided by the CURRENT interval
        let c = rows(vec![format!("public/funding-rate?instId={sym}")], 1).await?.first().cloned().unwrap_or_default();
        let span = funding_span_ms(&c);
        if span <= 0 { bail!("no funding interval: {c}") }
        let h = span as f64 / 3_600_000.0;
        let from = start - 8 * 3_600_000;
        // 400 rows per page, newest first; `after` pages to older rows. OKX serves about 3 months.
        // ponytail: at most 5 pages (2000 settlements)
        let (mut list, mut after) = (vec![], until.map_or(String::new(), |_| format!("&after={}", end + step)));
        for _ in 0..5 {
            let page = get_w(&format!("public/funding-rate-history?instId={sym}&limit=400{after}")).await?.as_array().cloned().unwrap_or_default();
            let Some(oldest) = page.iter().map(|r| ms(&r["fundingTime"])).filter(|t| *t > 0).min() else { break };
            list.extend(page);
            if oldest <= from { break }
            after = format!("&after={oldest}");
        }
        anyhow::Ok(series(list.iter().map(|r| (ms(&r["fundingTime"]), num(&r["fundingRate"]) / h)).filter(|(t, _)| *t >= from)))
    };
    let (klines, oi, funding, long_short, taker) = tokio::join!(klines, oi, funding, long_short, taker);
    let opt = |name: &str, r: anyhow::Result<Vec<(i64, f64)>>| r.unwrap_or_else(|e| { eprintln!("[okx history {name}] {e:#}"); vec![] });
    Ok(History { klines: klines?, oi: opt("oi", oi), funding: opt("funding", funding), long_short: opt("ls", long_short),
        taker: taker.unwrap_or_else(|e| { eprintln!("[okx history taker] {e:#}"); vec![] }), ..Default::default() })
}

/// rubik pages (newest first), 4 at a time with 2s between bursts; stops after the first burst
/// containing a page with no non-zero row (past the period's retention)
async fn stat_rows(paths: Vec<String>) -> anyhow::Result<Vec<Value>> {
    let has_data = |r: &Value| r.as_array().is_some_and(|a| a.len() > 1 && a[1..].iter().all(|x| num(x) > 0.0));
    let mut out = vec![];
    for (i, c) in paths.chunks(4).enumerate() {
        if i > 0 { tokio::time::sleep(Duration::from_millis(2100)).await; }
        let mut done = false;
        // up to 2 retries 2s apart: the per-endpoint budget is shared with the live poller and any
        // other fetch still inside its 2s window, so an occasional 429 is expected
        let retry = |p: String| async move {
            let mut r = get_w(&p).await;
            for _ in 0..2 {
                if r.is_ok() { break }
                tokio::time::sleep(Duration::from_millis(2100)).await;
                r = get_w(&p).await;
            }
            r
        };
        for p in futures_util::future::try_join_all(c.iter().cloned().map(retry)).await? {
            let p = p.as_array().cloned().unwrap_or_default();
            done |= !p.iter().any(has_data);
            out.extend(p);
        }
        if done { break }
    }
    Ok(out)
}

/// [start, end] split into inclusive windows of at most `n` steps of `step` ms
fn pages(start: i64, end: i64, step: i64, n: i64) -> Vec<(i64, i64)> {
    (start..=end).step_by((step * n) as usize).map(|s| (s, (s + step * (n - 1)).min(end))).collect()
}

/// `get_w` on all paths, `burst` at a time concurrently with 2s between bursts (OKX limits are per 2s),
/// concatenating their `data` arrays
async fn rows(paths: Vec<String>, burst: usize) -> anyhow::Result<Vec<Value>> {
    let mut out = vec![];
    for (i, c) in paths.chunks(burst).enumerate() {
        if i > 0 { tokio::time::sleep(Duration::from_millis(2100)).await; }
        for p in futures_util::future::try_join_all(c.iter().map(|p| get_w(p))).await? { out.extend(p.as_array().cloned().unwrap_or_default()); }
    }
    Ok(out)
}

/// ascending, deduplicated by time, NaN rows dropped
fn series(it: impl Iterator<Item = (i64, f64)>) -> Vec<(i64, f64)> {
    let mut v: Vec<_> = it.filter(|(t, x)| *t > 0 && x.is_finite()).collect();
    v.sort_by_key(|x| x.0);
    v.dedup_by_key(|x| x.0);
    v
}


// ---- full market (design phase 1d): `instruments` + `spawn_all` ----

/// contracts -> base for the whole universe, read per frame; additions insert
type Table = Arc<RwLock<HashMap<Arc<str>, f64>>>;
/// one connection's symbols: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
const KINDS: &[&str] = &["trade", "bbo", "book"];

/// Live linear swaps / live spot pairs, all quotes. Margin and Option have no full-market path yet.
/// ponytail: inverse (coin-margined) swaps are left out, `Instrument.ct_val` is one contracts -> base factor and an
/// inverse contract is worth ctVal / price base; add a per-price conversion if they are ever wanted.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    let kind = match market { Market::Perp => "SWAP", Market::Spot => "SPOT", _ => return Ok(vec![]) };
    let d = get_w(&format!("public/instruments?instType={kind}")).await?;
    let mut hours = HashMap::new();
    if market == Market::Perp {
        for r in get_w("public/funding-rate?instId=ANY").await?.as_array().into_iter().flatten() {
            let h = (funding_span_ms(r) as f64 / 3_600_000.0).round() as u32;
            if let (Some(id), true) = (r["instId"].as_str(), h > 0) { hours.insert(id.to_string(), h); }
        }
    }
    Ok(parse_instruments(market, &d, &hours))
}

fn parse_instruments(market: Market, d: &Value, hours: &HashMap<String, u32>) -> Vec<Instrument> {
    d.as_array().into_iter().flatten().filter(|o| o["state"] == "live").filter_map(|o| {
        let id = o["instId"].as_str()?;
        let (symbol, listed_ms) = (Arc::from(id), Some(ms(&o["listTime"])).filter(|t| *t > 0));
        let i = match market {
            Market::Perp if o["ctType"] == "linear" => {
                let mut p = id.split('-');
                let (base, quote) = (p.next()?, p.next()?);
                Instrument { symbol, base: alias::unified_base(Exchange::Okx, base), quote: quote.into(),
                    ct_val: num(&o["ctVal"]) * opt_num(&o["ctMult"]).unwrap_or(1.0), funding_hours: hours.get(id).copied(), listed_ms }
            }
            Market::Spot => Instrument { symbol, base: o["baseCcy"].as_str()?.into(), quote: o["quoteCcy"].as_str()?.into(), ct_val: 1.0, funding_hours: None, listed_ms },
            _ => return None,
        };
        (i.ct_val > 0.0).then_some(i)
    }).collect()
}

/// Symbols per connection: 2-3 args each (~50 B) keep one subscribe message far under the 64 KB cap.
fn per_conn(market: Market) -> usize { if market == Market::Perp { 80 } else { 160 } }

/// books (diff, 400 levels, 100 ms) plus the real-time bbo-tbt for tier A, books5 snapshots for the tail (its bbo is
/// their top, A31), trades for all
fn sub_args(list: &[Arc<str>], tier_a: &std::collections::HashSet<Arc<str>>) -> Vec<Value> {
    list.iter().flat_map(|s| {
        let a = tier_a.contains(s);
        let mut v = vec![arg(if a { "books" } else { "books5" }, s), arg("trades", s)];
        if a { v.push(arg("bbo-tbt", s)) }
        v
    }).collect()
}

/// 1000 args (~55 KB) per message: normally exactly one
fn subscribe_msgs(op: &str, args: &[Value]) -> Vec<String> { args.chunks(1000).map(|c| json!({ "op": op, "args": c }).to_string()).collect() }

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

/// tier-A symbols subscribe `books`, whose levels carry order counts
fn counts_of(tier_a: &TierA) -> CountsOf { let t = tier_a.clone(); Arc::new(move |s| t.read().unwrap().contains(s)) }

/// One paced socket; dropping it aborts its tasks
struct Conn { name: Arc<str>, up: Arc<AtomicBool>, list: List, dyn_tx: mpsc::UnboundedSender<String>, _tasks: [Abort; 2] }

fn conn(e: &Emit, i: usize, symbols: Vec<Arc<str>>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx) -> Conn {
    let (name, list) = (format!("okx {:?} {i}", e.market).to_lowercase(), Arc::new(Mutex::new(symbols)));
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (l, ta) = (list.clone(), tier_a.clone());
    let name: Arc<str> = name.into();
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, KINDS, Some(counts_of(tier_a)), conn_tx.clone());
    let sp = spec(name.to_string()).paced().state(st_tx).dynamic(move || subscribe_msgs("subscribe", &sub_args(&l.lock().unwrap(), &ta.read().unwrap())), dyn_rx);
    let (e, table, dtx, mut books) = (e.clone(), table.clone(), dyn_tx.clone(), HashMap::new());
    let run = tokio::spawn(ws::run(sp, move |f| on_all(&e, &table.read().unwrap(), &mut books, &dtx, f)));
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// One symbol's book state on a full-market socket: the last applied `books` seqId (None while waiting for a snapshot
/// after a gap) and the last top of its books5 snapshots (the tail's Bbo, A31; tier A has bbo-tbt).
#[derive(Default)]
struct Bk { seq: Option<i64>, top: crate::ex::Top }

/// A full-market frame borrowed from its text: no Value tree per message (perf: glibc malloc was half the collector's CPU)
#[derive(Deserialize)]
struct All<'a> {
    #[serde(borrow, default)] event: Option<&'a str>,
    #[serde(borrow, default)] arg: Arg<'a>,
    #[serde(borrow, default)] action: Option<&'a str>,
    #[serde(borrow, default)] data: Vec<Row<'a>>,
}
#[derive(Deserialize, Default)]
struct Arg<'a> { #[serde(borrow, default)] channel: &'a str, #[serde(borrow, default, rename = "instId")] inst_id: Option<&'a str> }
/// [px, sz, liquidated orders (always "0"), orders]
type Lvl<'a> = (&'a str, &'a str, serde::de::IgnoredAny, &'a str);
#[derive(Deserialize)]
struct Row<'a> {
    #[serde(borrow, default, rename = "instId")] inst_id: Option<&'a str>,
    #[serde(borrow, default)] ts: &'a str,
    #[serde(borrow, default)] bids: Vec<Lvl<'a>>,
    #[serde(borrow, default)] asks: Vec<Lvl<'a>>,
    #[serde(default, rename = "prevSeqId")] prev_seq: Option<i64>,
    #[serde(default, rename = "seqId")] seq: Option<i64>,
    #[serde(borrow, default)] px: &'a str,
    #[serde(borrow, default)] sz: &'a str,
    #[serde(borrow, default)] side: &'a str,
    #[serde(borrow, default)] details: Vec<LiqRow<'a>>,
}
#[derive(Deserialize)]
struct LiqRow<'a> { #[serde(borrow, rename = "bkPx")] bk_px: &'a str, #[serde(borrow)] sz: &'a str, #[serde(borrow)] side: &'a str, #[serde(borrow)] ts: &'a str }

static ODD: crate::ex::Odd = crate::ex::Odd::new();
fn fl(s: &str) -> f64 { s.parse().unwrap_or(f64::NAN) }
fn ms_of(s: &str) -> i64 { s.parse().unwrap_or(0) }
fn side_of(s: &str) -> Side { if s == "sell" { Side::Sell } else { Side::Buy } }

/// Frames of the full-market sockets; unknown instIds (inverse swaps, delisted) are dropped.
fn on_all(e: &Emit, table: &HashMap<Arc<str>, f64>, books: &mut HashMap<Arc<str>, Bk>, dyn_tx: &mpsc::UnboundedSender<String>, f: Frame) {
    let Frame::Text(t) = f else { return };
    let v = match serde_json::from_str::<All>(t) {
        Ok(v) => v,
        Err(err) => {
            // "pong" is no JSON; a reply this struct cannot borrow (an escaped string) is printed whole
            if t.contains(r#""event":"error""#) { eprintln!("[okx] {t}") } else if t.contains(r#""data""#) { ODD.log("okx", format_args!("{err}: {}", crate::ex::head(t, 300))) }
            return
        }
    };
    if v.event == Some("error") { eprintln!("[okx] {t}"); }
    let ch = v.arg.channel;
    for d in &v.data {
        // books / bbo-tbt rows carry no instId, only the arg does
        let Some((sym, &ct)) = v.arg.inst_id.or(d.inst_id).and_then(|id| table.get_key_value(id)) else { continue };
        let ts = ms_of(d.ts);
        let lv = |x: &[Lvl]| x.iter().map(|l| (fl(l.0), fl(l.1) * ct)).collect::<Vec<_>>();
        match ch {
            "books5" => {
                let (bids, asks) = (lv(&d.bids), lv(&d.asks));
                let bbo = books.entry(sym.clone()).or_default().top.of(&bids, &asks);
                e.send_arc(sym, ts, Event::Book { snapshot: true, bids, asks });
                if let Some(bbo) = bbo { e.send_arc(sym, ts, bbo) }
            }
            "books" => {
                // checksum is 0 on the wire (observed 2026-10-27), so only seqId continuity is checked
                let snapshot = v.action == Some("snapshot");
                let bk = books.entry(sym.clone()).or_default();
                if !snapshot && (bk.seq.is_none() || d.prev_seq != bk.seq) {
                    // this symbol only: fresh snapshot by resubscribing (2 of the 480 subscribe requests per hour)
                    // ponytail: no cap on resubscribes per hour; a venue that gaps constantly would exhaust the 480
                    if bk.seq.take().is_some() {
                        let a = [arg("books", sym)];
                        for op in ["unsubscribe", "subscribe"] { let _ = dyn_tx.send(json!({ "op": op, "args": a }).to_string()); }
                    }
                    continue;
                }
                bk.seq = d.seq;
                e.send_arc(sym, ts, Event::Book { snapshot, bids: lv(&d.bids), asks: lv(&d.asks) });
                // A17 (5): order counts ride on the same frame, no subscription of their own; the 4th field of a level
                let cnt = |x: &[Lvl]| x.iter().map(|l| (fl(l.0), fl(l.1) * ct, fl(l.3) as u32)).collect::<Vec<_>>();
                e.send_arc(sym, ts, Event::Counts { snapshot, bids: cnt(&d.bids), asks: cnt(&d.asks) });
            }
            "bbo-tbt" => if let (Some(b), Some(a)) = (d.bids.first(), d.asks.first()) {
                e.send_arc(sym, ts, Event::Bbo { bid: fl(b.0), bid_qty: fl(b.1) * ct, ask: fl(a.0), ask_qty: fl(a.1) * ct });
            },
            "trades" => e.send_arc(sym, ts, Event::Trade { px: fl(d.px), qty: fl(d.sz) * ct, side: side_of(d.side) }),
            "liquidation-orders" => {
                for x in &d.details {
                    e.send_arc(sym, ms_of(x.ts), Event::Liquidation { px: fl(x.bk_px), qty: fl(x.sz) * ct, side: side_of(x.side) });
                }
            }
            _ => {}
        }
    }
}

/// Whole market of one OKX market. Perp: 80 symbols per socket + one liquidation socket + mark / funding / OI from
/// the all-symbol REST endpoints every 10 s. Margin and Option stay on the per-base path.
/// ponytail: Option (opt-summary per instFamily) is already one socket per base in `option_feed`; port it with 3f.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Perp | Market::Spot) { return Handle::empty() }
    let e = Emit { ex: Exchange::Okx, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| (i.symbol.clone(), i.ct_val)).collect()));
    let cap = per_conn(market);
    let mut conns: Vec<Conn> = universe.chunks(cap).enumerate()
        .map(|(i, c)| conn(&e, i, c.iter().map(|x| x.symbol.clone()).collect(), &table, &tier_a, &conn_tx)).collect();
    let mut tasks = vec![];
    if market == Market::Perp {
        let t = table.clone();
        let (st_tx, st, _) = watch("okx perp liq".into(), move || t.read().unwrap().keys().cloned().collect(), &["liq"], None, conn_tx.clone());
        let sp = spec("okx perp liq".into()).paced().state(st_tx).sub(json!({ "op": "subscribe", "args": [{ "channel": "liquidation-orders", "instType": "SWAP" }] }).to_string());
        let (e2, t2, dtx, mut books) = (e.clone(), table.clone(), mpsc::unbounded_channel().0, HashMap::new());
        tasks.extend([st, tokio::spawn(ws::run(sp, move |f| on_all(&e2, &t2.read().unwrap(), &mut books, &dtx, f)))]);
        // ponytail: no ConnEvent for the REST poller (probe --all counts every Up as a socket); the server sees mark / oi rows flow
        let (e2, t2) = (e.clone(), table.clone());
        tasks.push(tokio::spawn(ws::poll("okx swap rest".into(), Duration::from_secs(10), move || { let (e, t) = (e2.clone(), t2.clone()); async move { poll_swap_rest(&e, &t).await } })));
    }
    // A29: 24 h numbers of every instrument. OKX has no all-market ticker channel (per-instrument `tickers` pushes
    // every 100 ms), so one weight-1 call per market every 10 s; relay clients get the rows from the server
    let (e2, t2, ty) = (e.clone(), table.clone(), if market == Market::Perp { "SWAP" } else { "SPOT" });
    tasks.push(tokio::spawn(ws::poll(format!("okx {ty} tickers"), Duration::from_secs(10), move || { let (e, t) = (e2.clone(), t2.clone());
        async move { let v = get_w(&format!("market/tickers?instType={ty}")).await?; emit_tickers(&e, &t.read().unwrap(), &v); Ok(()) } })));
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let (remove, mut rm_rx) = mpsc::unbounded_channel::<Vec<Arc<str>>>();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                // a queued removal goes first: remove + add of one symbol is a re-subscribe (A22)
                biased;
                Some(gone) = rm_rx.recv() => remove_symbols(&conns, &gone, &table, &tier_a, &conn_tx),
                Some(new) = add_rx.recv() => add_symbols(&e, &mut conns, new, &table, &tier_a, &conn_tx, cap),
                // the caller dropped Handle.add / remove: keep streaming what is subscribed (aborting Handle.tasks stops it)
                else => std::future::pending::<()>().await,
            }
        }
    }));
    Handle { add, remove: Some(remove), tasks }
}

/// New instruments: appended to the last connection with room, else a new one; ONE subscribe message per touched
/// connection (480 subscribe requests per hour each), then Up again with its whole list so coverage includes them
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx, cap: usize) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    for i in new {
        if table.write().unwrap().insert(i.symbol.clone(), i.ct_val).is_some() { continue }
        match conns.last().filter(|c| c.list.lock().unwrap().len() < cap) {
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
        for m in subscribe_msgs("subscribe", &sub_args(&syms, &tier_a.read().unwrap())) { let _ = c.dyn_tx.send(m); }
        // ponytail: a socket that is down re-announces everything on its own Up
        if c.up.load(Ordering::Relaxed) { for ev in conn_events(&c.name, true, c.list.lock().unwrap().clone().into(), KINDS, Some(&counts_of(tier_a))) { let _ = conn_tx.send(ev); } }
    }
}

/// Instruments out (A22): out of the table (no more REST rows, liquidations dropped) and their connection's list,
/// unsubscribed from both tiers' channels in one message per touched connection, its Up re-announced.
fn remove_symbols(conns: &[Conn], gone: &[Arc<str>], table: &Table, tier_a: &TierA, conn_tx: &ConnTx) {
    let mut touched: HashMap<usize, Vec<Value>> = HashMap::new();
    for s in gone {
        if table.write().unwrap().remove(s).is_none() { continue }
        for (k, c) in conns.iter().enumerate() {
            let mut l = c.list.lock().unwrap();
            if !l.contains(s) { continue }
            l.retain(|x| x != s);
            touched.entry(k).or_default().extend([arg("books", s), arg("books5", s), arg("trades", s)]);
        }
    }
    for (k, args) in touched {
        let c = &conns[k];
        for m in subscribe_msgs("unsubscribe", &args) { let _ = c.dyn_tx.send(m); }
        if c.up.load(Ordering::Relaxed) { for ev in conn_events(&c.name, true, c.list.lock().unwrap().clone().into(), KINDS, Some(&counts_of(tier_a))) { let _ = conn_tx.send(ev); } }
    }
}

/// market/tickers rows: swaps' volCcy24h is in base units (quote = base x last), spot's vol24h base and volCcy24h quote
fn emit_tickers(e: &Emit, table: &HashMap<Arc<str>, f64>, v: &Value) {
    for r in v.as_array().into_iter().flatten() {
        let Some((sym, _)) = r["instId"].as_str().and_then(|id| table.get_key_value(id)) else { continue };
        let (last, swap) = (num(&r["last"]), sym.ends_with("-SWAP"));
        let (vol, quote_vol) = if swap { let b = num(&r["volCcy24h"]); (b, b * last) } else { (num(&r["vol24h"]), num(&r["volCcy24h"])) };
        e.send_arc(sym, ms(&r["ts"]), Event::Ticker { last, open24h: num(&r["open24h"]), high: num(&r["high24h"]), low: num(&r["low24h"]), vol, quote_vol });
    }
}

/// mark / index / hourly funding / OI of every swap: 5 weight-1 calls
async fn poll_swap_rest(e: &Emit, table: &Table) -> anyhow::Result<()> {
    let (mark, funding, oi, usdt, usdc) = tokio::try_join!(get_w("public/mark-price?instType=SWAP"), get_w("public/funding-rate?instId=ANY"),
        get_w("public/open-interest?instType=SWAP"), get_w("market/index-tickers?quoteCcy=USDT"), get_w("market/index-tickers?quoteCcy=USDC"))?;
    emit_swap_rest(e, &table.read().unwrap(), &mark, &funding, &oi, &[usdt, usdc]);
    Ok(())
}

fn emit_swap_rest(e: &Emit, table: &HashMap<Arc<str>, f64>, mark: &Value, funding: &Value, oi: &Value, index: &[Value]) {
    fn rows(v: &Value) -> Vec<(&str, &Value)> { v.as_array().into_iter().flatten().filter_map(|r| Some((r["instId"].as_str()?, r))).collect() }
    let fund: HashMap<_, _> = rows(funding).into_iter().collect();
    let idx: HashMap<_, _> = index.iter().flat_map(rows).collect();
    for (id, m) in rows(mark) {
        let Some((sym, _)) = table.get_key_value(id) else { continue };
        let f = fund.get(id);
        let hours = f.map(|f| funding_span_ms(f) as f64 / 3_600_000.0).filter(|h| *h > 0.0);
        let funding = f.and_then(|f| opt_num(&f["fundingRate"])).zip(hours).map(|(r, h)| r / h);
        let index = id.strip_suffix("-SWAP").and_then(|i| idx.get(i)).and_then(|r| opt_num(&r["idxPx"]));
        let next_funding_ms = f.map(|f| ms(&f["fundingTime"])).filter(|t| *t > 0);
        e.send_arc(sym, ms(&m["ts"]), Event::Mark { mark: num(&m["markPx"]), index, funding, next_funding_ms });
    }
    for (id, r) in rows(oi) {
        if let Some((sym, _)) = table.get_key_value(id) { e.send_arc(sym, ms(&r["ts"]), Event::OpenInterest { oi: num(&r["oiCcy"]), oi_usd: opt_num(&r["oiUsd"]) }); }
    }
}

/// Dated futures (BTC-USD-261225 coin-margined, BTC-USD_UM-261225 USD-margined) from the all-instrument mark prices;
/// the far-dated *_XPERP contracts are perps in disguise and left out.
pub async fn futures() -> anyhow::Result<Vec<Dated>> { Ok(futures_of(&get_w("public/mark-price?instType=FUTURES").await?)) }

fn futures_of(v: &Value) -> Vec<Dated> {
    v.as_array().into_iter().flatten().filter_map(|x| {
        let id = x["instId"].as_str()?;
        if id.contains("XPERP") { return None }
        let (base, date) = (id.split('-').next()?, id.rsplit('-').next()?);
        Some(Dated { ex: Exchange::Okx, base: alias::unified_base(Exchange::Okx, base), symbol: id.into(), expiry_ms: super::yymmdd_0800(date)?, mark: opt_num(&x["markPx"])? })
    }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn futures_from_mark_prices() {
        let v = serde_json::json!([{"instId": "BTC-USD-270326", "markPx": "83364.2"}, {"instId": "BTC-USD_UM-261030", "markPx": "81641.7"},
            {"instId": "BTC-USD_UM_XPERP-310404", "markPx": "81592.6"}]);
        let f = super::futures_of(&v);
        assert_eq!(f.iter().map(|d| (d.base.as_str(), d.expiry_ms)).collect::<Vec<_>>(),
            [("BTC", crate::iso_ms("2027-03-26T08:00:00Z")), ("BTC", crate::iso_ms("2026-10-30T08:00:00Z"))]);
    }

    use super::*;

    /// the core server's stats-only socket subscribes the two family channels and nothing per instrument
    #[test]
    fn option_args_stats_only_has_no_per_instrument_channels() {
        let ids = ["BTC-USD-261106-73000-C", "BTC-USD-261106-73000-P"];
        let full = option_args("BTC-USD", &ids, false);
        assert_eq!(full.len(), 3 + 2 * ids.len());
        assert_eq!(full.iter().filter(|a| a["instId"] == "BTC-USD-261106-73000-C").map(|a| a["channel"].as_str().unwrap()).collect::<Vec<_>>(), ["mark-price", "tickers"]);
        let stats = option_args("BTC-USD", &ids, true);
        assert_eq!(stats.iter().map(|a| a["channel"].as_str().unwrap()).collect::<Vec<_>>(), ["opt-summary", "option-trades"]);
        assert!(stats.iter().all(|a| a["instFamily"] == "BTC-USD" && a.get("instId").is_none()));
    }

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Okx, market: Market::Perp, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn table(items: &[(&str, f64)]) -> HashMap<Arc<str>, f64> { items.iter().map(|(s, c)| (Arc::from(*s), *c)).collect() }
    fn frame(f: &mut impl FnMut(Frame), v: Value) { f(Frame::Text(&v.to_string())) }

    #[test]
    fn tickers_rows_in_base_and_quote_units() {
        let t = table(&[("BTC-USDT-SWAP", 0.01), ("BTC-USDT", 1.0)]);
        let v = json!([{"instId": "BTC-USDT-SWAP", "last": "80000", "open24h": "79000", "high24h": "81000", "low24h": "78000", "vol24h": "1000", "volCcy24h": "10", "ts": "1700000000000"},
            {"instId": "BTC-USDT", "last": "80000", "open24h": "79000", "high24h": "81000", "low24h": "78000", "vol24h": "5", "volCcy24h": "400000", "ts": "1700000000000"},
            {"instId": "ETH-USDT", "last": "1"}]);
        let m = collect(|e| emit_tickers(e, &t, &v));
        let got: Vec<_> = m.iter().map(|m| match m.ev { Event::Ticker { last, vol, quote_vol, .. } => (&*m.symbol, last, vol, quote_vol), _ => panic!() }).collect();
        assert_eq!(got, [("BTC-USDT-SWAP", 80000.0, 10.0, 800000.0), ("BTC-USDT", 80000.0, 5.0, 400000.0)]);
    }

    #[test]
    fn instruments_keep_live_linear_swaps_and_live_spot() {
        let d = json!([
            {"instId": "BTC-USDT-SWAP", "state": "live", "ctType": "linear", "ctVal": "0.01", "ctMult": "1", "listTime": "1573557408000"},
            {"instId": "BB-USDC-SWAP", "state": "live", "ctType": "linear", "ctVal": "10", "ctMult": "2", "listTime": ""},
            {"instId": "BTC-USD-SWAP", "state": "live", "ctType": "inverse", "ctVal": "100", "ctMult": "1", "listTime": "1"},
            {"instId": "ETH-USDT-SWAP", "state": "suspend", "ctType": "linear", "ctVal": "0.1", "ctMult": "1", "listTime": "1"}]);
        let hours = HashMap::from([("BTC-USDT-SWAP".to_string(), 8)]);
        let v = parse_instruments(Market::Perp, &d, &hours);
        assert_eq!(v.len(), 2);
        assert_eq!((&*v[0].symbol, v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val, v[0].funding_hours, v[0].listed_ms), ("BTC-USDT-SWAP", "BTC", "USDT", 0.01, Some(8), Some(1573557408000)));
        assert_eq!((v[1].base.as_str(), v[1].quote.as_str(), v[1].ct_val, v[1].funding_hours, v[1].listed_ms), ("BBX", "USDC", 20.0, None, None));
        let s = json!([{"instId": "BTC-USDT", "state": "live", "baseCcy": "BTC", "quoteCcy": "USDT", "listTime": "0"}, {"instId": "X-USDT", "state": "suspend", "baseCcy": "X", "quoteCcy": "USDT"}]);
        let v = parse_instruments(Market::Spot, &s, &HashMap::new());
        assert_eq!((v.len(), v[0].ct_val, v[0].base.as_str()), (1, 1.0, "BTC"));
        assert!(parse_instruments(Market::Option, &d, &hours).is_empty());
    }

    #[test]
    fn one_subscribe_per_connection_under_64kb() {
        let list: Vec<Arc<str>> = (0..160).map(|i| Arc::from(format!("COIN{i}-USDT").as_str())).collect();
        let tier_a = std::collections::HashSet::from([list[0].clone(), list[1].clone()]);
        let msgs = subscribe_msgs("subscribe", &sub_args(&list, &tier_a));
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].len() < 64_000, "{}", msgs[0].len());
        assert_eq!(msgs[0].matches("\"books\"").count(), 2);
        assert_eq!(msgs[0].matches("\"books5\"").count(), 158);
        assert_eq!(msgs[0].matches("\"bbo-tbt\"").count(), 2, "tier A: real-time bbo");
        assert_eq!((522usize.div_ceil(per_conn(Market::Perp)), 1212usize.div_ceil(per_conn(Market::Spot))), (7, 8));
    }

    #[test]
    fn tail_frames_scale_contracts_and_drop_unknown_symbols() {
        let t = table(&[("BTC-USDT-SWAP", 0.01)]);
        let (dtx, _drx) = mpsc::unbounded_channel();
        let m = collect(|e| {
            let mut f = |f: Frame| on_all(e, &t, &mut HashMap::new(), &dtx, f);
            frame(&mut f, json!({"arg": {"channel": "books5", "instId": "BTC-USDT-SWAP"}, "data": [{"ts": "5", "bids": [["100", "200", "0", "3"]], "asks": [["101", "300", "0", "1"]]}]}));
            // A31: the tail's bbo is the books5 top; tier A's comes from bbo-tbt
            frame(&mut f, json!({"arg": {"channel": "bbo-tbt", "instId": "BTC-USDT-SWAP"}, "data": [{"ts": "6", "bids": [["100", "200", "0", "3"]], "asks": [["101", "300", "0", "1"]]}]}));
            frame(&mut f, json!({"arg": {"channel": "trades", "instId": "BTC-USDT-SWAP"}, "data": [{"instId": "BTC-USDT-SWAP", "ts": "7", "px": "100", "sz": "10", "side": "sell"}]}));
            frame(&mut f, json!({"arg": {"channel": "liquidation-orders", "instType": "SWAP"}, "data": [
                {"instId": "BTC-USDT-SWAP", "details": [{"ts": "8", "bkPx": "99", "sz": "100", "side": "sell"}]},
                {"instId": "BTC-USD-SWAP", "details": [{"ts": "9", "bkPx": "99", "sz": "100", "side": "sell"}]}]}));
            frame(&mut f, json!({"arg": {"channel": "trades", "instId": "ETH-USDT-SWAP"}, "data": [{"ts": "7", "px": "1", "sz": "1", "side": "buy"}]}));
        });
        assert_eq!(m.len(), 5);
        assert!(matches!(&m[0].ev, Event::Book { snapshot: true, bids, asks } if bids[0] == (100.0, 2.0) && asks[0] == (101.0, 3.0)));
        assert!(matches!(m[1].ev, Event::Bbo { bid_qty, ask_qty, .. } if bid_qty == 2.0 && ask_qty == 3.0) && m[1].ts == 5);
        assert!(matches!(m[2].ev, Event::Bbo { bid_qty, ask_qty, .. } if bid_qty == 2.0 && ask_qty == 3.0) && m[2].ts == 6);
        assert!(matches!(m[3].ev, Event::Trade { qty, side: Side::Sell, .. } if qty == 0.1));
        assert!(matches!(m[4].ev, Event::Liquidation { qty, .. } if qty == 1.0) && m[4].ts == 8);
        assert_eq!(&*m[0].symbol, "BTC-USDT-SWAP");
    }

    #[test]
    fn books_gap_resubscribes_that_symbol_only() {
        let t = table(&[("A-USDT", 1.0), ("B-USDT", 1.0)]);
        let (dtx, mut drx) = mpsc::unbounded_channel();
        let book = |id: &str, action: &str, prev: i64, seq: i64| json!({"arg": {"channel": "books", "instId": id}, "action": action,
            "data": [{"ts": "1", "bids": [["1", "1", "0", "1"]], "asks": [], "prevSeqId": prev, "seqId": seq}]});
        let m = collect(|e| {
            let mut seqs = HashMap::new();
            let mut f = |f: Frame| on_all(e, &t, &mut seqs, &dtx, f);
            frame(&mut f, book("A-USDT", "snapshot", -1, 10));
            frame(&mut f, book("B-USDT", "snapshot", -1, 20));
            frame(&mut f, book("A-USDT", "update", 12, 13)); // gap: dropped, A resubscribed
            frame(&mut f, book("A-USDT", "update", 13, 14)); // waiting for the snapshot: dropped, no second resubscribe
            frame(&mut f, book("B-USDT", "update", 20, 21));
            frame(&mut f, book("A-USDT", "snapshot", -1, 30));
            frame(&mut f, book("A-USDT", "update", 30, 31));
        });
        let got: Vec<_> = m.iter().filter(|m| matches!(m.ev, Event::Book { .. })).map(|m| (&*m.symbol, matches!(m.ev, Event::Book { snapshot: true, .. }))).collect();
        assert_eq!(got, [("A-USDT", true), ("B-USDT", true), ("B-USDT", false), ("A-USDT", true), ("A-USDT", false)]);
        // each applied books frame also carries its levels' order counts (A17); dropped frames carry none
        let counts: Vec<_> = m.iter().filter(|m| matches!(m.ev, Event::Counts { .. })).map(|m| &*m.symbol).collect();
        assert_eq!(counts, ["A-USDT", "B-USDT", "B-USDT", "A-USDT", "A-USDT"]);
        let sent: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|s| serde_json::from_str(&s).unwrap()).collect();
        assert_eq!(sent.len(), 2);
        assert_eq!((sent[0]["op"].as_str(), sent[1]["op"].as_str()), (Some("unsubscribe"), Some("subscribe")));
        assert!(sent.iter().all(|s| s["args"] == json!([{"channel": "books", "instId": "A-USDT"}])));
    }

    #[test]
    fn tier_a_books_carry_order_counts() {
        let t = table(&[("BTC-USDT-SWAP", 0.01)]);
        let (dtx, _drx) = mpsc::unbounded_channel();
        let m = collect(|e| on_all(e, &t, &mut HashMap::new(), &dtx, Frame::Text(&json!({"arg": {"channel": "books", "instId": "BTC-USDT-SWAP"}, "action": "snapshot",
            "data": [{"ts": "5", "bids": [["100", "200", "0", "3"]], "asks": [["101", "300", "0", "1"]], "prevSeqId": -1, "seqId": 1}]}).to_string())));
        assert_eq!(m.iter().map(|m| m.ev.kind()).collect::<Vec<_>>(), ["book", "counts"], "tier A's bbo comes from bbo-tbt");
        let Event::Counts { snapshot: true, bids, asks } = &m[1].ev else { panic!("{:?}", m[1].ev) };
        assert_eq!((bids[0], asks[0], m[1].ts), ((100.0, 2.0, 3), (101.0, 3.0, 1), 5));
    }

    /// A31: a tier-A `books` snapshot then deltas (the captured 4-field levels, sizes in contracts) emit no Bbo (its
    /// bbo-tbt does, in base units); a books5 push repeats its Bbo only when the top moved; the per-base `on_msg` still
    /// reads `bbo-tbt`
    #[test]
    fn bbo_derived_from_books() {
        let t = table(&[("XRP-USDT-SWAP", 100.0), ("DATA-USDT-SWAP", 10.0)]);
        let (dtx, _drx) = mpsc::unbounded_channel();
        let book = |action: &str, bids: Value, asks: Value, prev: i64, seq: i64| json!({"arg": {"channel": "books", "instId": "XRP-USDT-SWAP"}, "action": action,
            "data": [{"asks": asks, "bids": bids, "ts": seq.to_string(), "checksum": 0, "seqId": seq, "prevSeqId": prev}]});
        let tail = |ts: &str, b0: &str| json!({"arg": {"channel": "books5", "instId": "DATA-USDT-SWAP"}, "data": [{"asks": [["0.12", "892", "0", "5"], ["0.1201", "1423", "0", "12"]],
            "bids": [["0.1199", b0, "0", "3"], ["0.1198", "343", "0", "7"]], "instId": "DATA-USDT-SWAP", "ts": ts, "seqId": 166791942}]});
        let m = collect(|e| {
            let mut books = HashMap::new();
            let mut f = |f: Frame| on_all(e, &t, &mut books, &dtx, f);
            frame(&mut f, book("snapshot", json!([["1.2873", "43", "0", "5"], ["1.2866", "178", "0", "12"]]), json!([["1.2874", "40", "0", "4"], ["1.288", "141", "0", "22"]]), -1, 10));
            frame(&mut f, book("update", json!([["1.2461", "2", "0", "5"]]), json!([]), 10, 11)); // below the top: no bbo
            frame(&mut f, book("update", json!([["1.2873", "0", "0", "0"]]), json!([]), 11, 12)); // best bid removed
            frame(&mut f, book("update", json!([]), json!([["1.2874", "5", "0", "1"]]), 12, 13)); // best ask resized
            frame(&mut f, book("update", json!([]), json!([["1.2874", "0", "0", "0"], ["1.288", "0", "0", "0"]]), 13, 14)); // one-sided: held back
            frame(&mut f, book("update", json!([]), json!([["1.29", "3", "0", "1"]]), 14, 15));
            frame(&mut f, json!({"arg": {"channel": "bbo-tbt", "instId": "XRP-USDT-SWAP"}, "data": [{"asks": [["1.29", "3", "0", "1"]], "bids": [["1.2866", "178", "0", "12"]], "ts": "16"}]}));
            frame(&mut f, tail("20", "139"));
            frame(&mut f, tail("21", "139"));
            frame(&mut f, tail("22", "140"));
        });
        assert_eq!(m.iter().filter(|m| m.ev.kind() == "book").count(), 9);
        let got: Vec<_> = m.iter().filter(|m| m.ev.kind() == "bbo").map(|m| (&*m.symbol, m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(got, [
            ("XRP-USDT-SWAP", 16, "Bbo { bid: 1.2866, bid_qty: 17800.0, ask: 1.29, ask_qty: 300.0 }".to_string()),
            ("DATA-USDT-SWAP", 20, "Bbo { bid: 0.1199, bid_qty: 1390.0, ask: 0.12, ask_qty: 8920.0 }".into()),
            ("DATA-USDT-SWAP", 22, "Bbo { bid: 0.1199, bid_qty: 1400.0, ask: 0.12, ask_qty: 8920.0 }".into()),
        ]);
        // the per-base socket keeps bbo-tbt
        let m = collect(|e| {
            let (gap, _) = mpsc::unbounded_channel();
            on_msg(e, "XRP-USDT-SWAP", 100.0, &mut St::default(), &gap, Frame::Text(&json!({"arg": {"channel": "bbo-tbt", "instId": "XRP-USDT-SWAP"},
                "data": [{"asks": [["1.2874", "4", "0", "4"]], "bids": [["1.2873", "3", "0", "5"]], "ts": "7", "seqId": 1}]}).to_string()));
        });
        assert!(matches!(&m[..], [Msg { ts: 7, ev: Event::Bbo { bid: 1.2873, bid_qty: 300.0, ask_qty: 400.0, .. }, .. }]));
    }

    #[test]
    fn swap_rest_merges_mark_funding_oi_index() {
        let t = table(&[("BTC-USDT-SWAP", 0.01)]);
        let mark = json!([{"instId": "BTC-USDT-SWAP", "markPx": "100.5", "ts": "50"}, {"instId": "BTC-USD-SWAP", "markPx": "1", "ts": "50"}]);
        let funding = json!([{"instId": "BTC-USDT-SWAP", "fundingRate": "0.0008", "prevFundingTime": "1000", "fundingTime": "28801000", "nextFundingTime": "57601000"}]);
        let oi = json!([{"instId": "BTC-USDT-SWAP", "oi": "1000", "oiCcy": "10", "oiUsd": "1005", "ts": "60"}, {"instId": "ETH-USDT-SWAP", "oiCcy": "1", "ts": "60"}]);
        let index = [json!([{"instId": "BTC-USDT", "idxPx": "100.2"}]), json!([{"instId": "BTC-USDC", "idxPx": "99"}])];
        let m = collect(|e| emit_swap_rest(e, &t, &mark, &funding, &oi, &index));
        assert_eq!(m.len(), 2);
        let Event::Mark { mark, index, funding, next_funding_ms } = m[0].ev else { panic!("{:?}", m[0].ev) };
        assert_eq!((mark, index, next_funding_ms, m[0].ts), (100.5, Some(100.2), Some(28801000), 50));
        assert!((funding.unwrap() - 0.0001).abs() < 1e-12, "{funding:?}"); // 8 h interval
        assert!(matches!(m[1].ev, Event::OpenInterest { oi, oi_usd: Some(u) } if oi == 10.0 && u == 1005.0));
    }

    #[tokio::test]
    async fn add_appends_once_and_re_announces() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Okx, market: Market::Perp, tx };
        let (table, tier_a): (Table, TierA) = Default::default();
        let ab = || Abort(tokio::spawn(async {}));
        let mut conns = vec![Conn { name: "okx perp 0".into(), up: Arc::new(AtomicBool::new(true)), list: Arc::new(Mutex::new(vec!["A".into()])), dyn_tx, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USDT".into(), ct_val: 1.0, funding_hours: None, listed_ms: Some(0) };
        table.write().unwrap().insert("A".into(), 1.0);
        add_symbols(&e, &mut conns, vec![ins("A"), ins("B"), ins("C"), ins("B")], &table, &tier_a, &ctx, 80);
        // A is already known and the second B is a duplicate: only B and C are appended
        assert_eq!(conns[0].list.lock().unwrap().len(), 3);
        let m = drx.try_recv().unwrap();
        assert!(drx.try_recv().is_err(), "one subscribe message per connection");
        assert_eq!(serde_json::from_str::<Value>(&m).unwrap()["args"].as_array().unwrap().len(), 2 * 2);
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 3);
        assert!(crx.try_recv().is_err(), "no tier-A symbol: no counts Up");
    }

    /// A22: removed instruments leave the table and the list, one unsubscribe per connection, Up again without them.
    #[tokio::test]
    async fn remove_unsubscribes_and_re_announces() {
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let (table, tier_a): (Table, TierA) = Default::default();
        let ab = || Abort(tokio::spawn(async {}));
        let conns = vec![Conn { name: "okx perp 0".into(), up: Arc::new(AtomicBool::new(true)), list: Arc::new(Mutex::new(vec!["A".into(), "B".into(), "C".into()])), dyn_tx, _tasks: [ab(), ab()] }];
        for s in ["A", "B", "C"] { table.write().unwrap().insert(s.into(), 1.0); }
        remove_symbols(&conns, &["A".into(), "C".into(), "X".into()], &table, &tier_a, &ctx);
        assert_eq!(conns[0].list.lock().unwrap().clone(), vec![Arc::<str>::from("B")]);
        assert!(!table.read().unwrap().contains_key("A") && table.read().unwrap().contains_key("B"));
        let m: Value = serde_json::from_str(&drx.try_recv().unwrap()).unwrap();
        assert!(drx.try_recv().is_err(), "one unsubscribe message per connection");
        assert_eq!((m["op"].as_str(), m["args"].as_array().unwrap().len()), (Some("unsubscribe"), 2 * 3));
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 1);
    }

    #[test]
    fn option_frames_parse_borrowed() {
        let (mut idx, mut fwd) = (f64::NAN, HashMap::new());
        let row = |ch: &str, d: Value| json!({"arg": {"channel": ch, "instId": "BTC-USD-251226-100000-C"}, "data": [d]});
        let m = collect(|e| {
            let mut f = |v: Value| on_option(e, 0.01, &mut idx, &mut fwd, Frame::Text(&v.to_string()));
            // before the index: mark and tickers are held back, trades carry their own index
            f(row("mark-price", json!({"instId": "BTC-USD-251226-100000-C", "ts": "1700000000001", "markPx": "0.05"})));
            f(row("option-trades", json!({"instId": "BTC-USD-251226-100000-C", "ts": "1700000000002", "px": "0.04", "sz": "2", "idxPx": "100000", "side": "sell"})));
            f(row("index-tickers", json!({"instId": "BTC-USD", "ts": "1700000000003", "idxPx": "101000"})));
            f(row("mark-price", json!({"instId": "BTC-USD-251226-100000-C", "ts": "1700000000004", "markPx": "0.05"})));
            f(row("tickers", json!({"instId": "BTC-USD-251226-100000-C", "ts": "1700000000005", "bidPx": "0.045", "bidSz": "2", "askPx": "", "askSz": ""})));
            let summ = |fwd: &str| row("opt-summary", json!({"instId": "BTC-USD-251226-100000-C", "ts": "1700000000006", "markVol": "0.5", "bidVol": "0", "askVol": "0.55",
                "deltaBS": "0.6", "gammaBS": "0.00001", "vegaBS": "30", "thetaBS": "-20", "fwdPx": fwd}));
            f(summ("102000"));
            f(summ("102000"));
            f(json!({"event": "subscribe", "arg": {"channel": "tickers"}}));
            f(json!("pong"));
        });
        let got: Vec<_> = m.iter().map(|m| (m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(got.iter().map(|g| g.1.as_str()).collect::<Vec<_>>(), [
            "Trade { px: 4000.0, qty: 0.02, side: Sell }",
            "Mark { mark: 5050.0, index: Some(101000.0), funding: None, next_funding_ms: None }",
            "Bbo { bid: 4545.0, bid_qty: 0.02, ask: 0.0, ask_qty: 0.0 }",
            "Greeks { mark_iv: 0.5, bid_iv: None, ask_iv: Some(0.55), delta: 0.6, gamma: 1e-5, vega: 30.0, theta: -20.0 }",
            "Forward { px: 102000.0 }",
            "Greeks { mark_iv: 0.5, bid_iv: None, ask_iv: Some(0.55), delta: 0.6, gamma: 1e-5, vega: 30.0, theta: -20.0 }",
        ]);
        assert_eq!((got[0].0, got[1].0), (1700000000002, 1700000000004));
        assert!(m.iter().all(|m| &*m.symbol == "BTC-USD-251226-100000-C"));
    }
}
