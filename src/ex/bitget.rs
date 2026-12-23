//! Bitget: v2 public WS for spot and USDT-M perps, REST for long/short ratios and margin loan rates.
use crate::ws::{self, Frame, Spec};
use crate::*;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const WS: &str = "wss://ws.bitget.com/v2/ws/public";
const REST: &str = "https://api.bitget.com";

pub fn spawn(sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let e = Emit { ex: Exchange::Bitget, market: sub.market, tx };
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    // the margin book is the spot book (Spot already streams it): only the borrow rates are new
    if sub.market == Market::Margin {
        let assets = [sub.base.to_uppercase(), sub.quote.to_uppercase()];
        return vec![tokio::spawn(ws::poll("bitget borrow".into(), Duration::from_secs(60), move || poll_borrow(e.clone(), sym.clone(), assets.clone())))];
    }
    let inst = match sub.market {
        Market::Spot | Market::Margin => "SPOT",
        Market::Perp => "USDT-FUTURES",
        Market::Option => return vec![], // Bitget lists no options
    };
    // spot: books50 = top-50 snapshot every 100ms (USDT-FUTURES rejects books50).
    // perp: books = 500-level snapshot then deltas chained by pseq == previous seq; a gap resubscribes.
    // books1 = top of book. Bitget v2 no longer sends a checksum field, so seq continuity is the only check.
    let perp = sub.market == Market::Perp;
    let mut chans = vec!["trade", if perp { "books" } else { "books50" }, "books1"];
    if perp { chans.push("ticker"); }
    let args: Vec<Value> = chans.iter().map(|c| json!({"instType": inst, "channel": c, "instId": sym})).collect();
    let (name, sub_msg) = (format!("bitget {:?}", sub.market), json!({"op": "subscribe", "args": args}).to_string());
    let spec = move || Spec::new(name.clone(), WS).sub(sub_msg.clone()).ping(Duration::from_secs(25), "ping");
    let (e1, sym1) = (e.clone(), sym.clone());
    let mut tasks = vec![tokio::spawn(async move {
        // ponytail: interval read once per task start; Bitget can switch a symbol 8h -> 4h, poll current-fund-rate if that matters
        let hours = if perp { fund_hours(&sym1).await } else { 1.0 };
        ws::run_resync(spec, move || {
            let (e, sym, mut seq) = (e1.clone(), sym1.clone(), None);
            move |f| on_msg(&e, &sym, hours, &mut seq, f)
        }).await
    })];
    if perp {
        // ponytail: no public liquidation feed on Bitget v2 (WS or REST); add if one appears
        tasks.push(tokio::spawn(ws::poll("bitget ls".into(), Duration::from_secs(60), move || poll_ls(e.clone(), sym.clone()))));
    }
    tasks
}

/// funding interval in hours for a USDT-FUTURES symbol; retries until the venue answers
async fn fund_hours(sym: &str) -> f64 {
    loop {
        match ws::get_json(&format!("{REST}/api/v2/mix/market/current-fund-rate?symbol={sym}&productType=USDT-FUTURES")).await {
            Ok(v) => if let Some(h) = opt_num(&v["data"][0]["fundingRateInterval"]).filter(|h| *h > 0.0) { return h }
                      else { eprintln!("[bitget] no fundingRateInterval: {v}") },
            Err(err) => eprintln!("[bitget] {err:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// A public frame borrowed from its text, per-base and full-market sockets alike (perf: the venue pushes a ticker
/// every ~110 ms per symbol, ~8k rows/s at full market, so no Value tree per message). Prices, sizes, ts and the ticker
/// numbers are strings; seq / pseq are numbers (RawValue takes either).
#[derive(Deserialize)]
struct BgAll<'a> {
    #[serde(borrow, default)] event: Option<&'a str>,
    #[serde(borrow, default)] arg: BgArg<'a>,
    #[serde(borrow, default)] action: Option<&'a str>,
    #[serde(borrow, default)] data: Vec<BgRow<'a>>,
}
#[derive(Deserialize, Default)]
struct BgArg<'a> { #[serde(borrow, default)] channel: &'a str, #[serde(borrow, default, rename = "instId")] inst_id: &'a str }
/// [px, sz]
type BgLvl<'a> = (&'a str, &'a str);
#[derive(Deserialize)]
struct BgRow<'a> {
    #[serde(borrow, default)] ts: Option<&'a RawValue>,
    #[serde(borrow, default)] bids: Vec<BgLvl<'a>>,
    #[serde(borrow, default)] asks: Vec<BgLvl<'a>>,
    #[serde(borrow, default)] seq: Option<&'a RawValue>,
    #[serde(borrow, default)] pseq: Option<&'a RawValue>,
    #[serde(borrow, default)] price: &'a str,
    #[serde(borrow, default)] size: &'a str,
    #[serde(borrow, default)] side: &'a str,
    /// REST tickers name their row; stream rows leave it to the arg
    #[serde(borrow, default)] symbol: Option<&'a str>,
    #[serde(borrow, default, rename = "markPrice")] mark: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "indexPrice")] index: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "fundingRate")] funding: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "nextFundingTime")] next_funding: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "holdingAmount")] oi: Option<&'a RawValue>,
    // A29: the ticker's 24 h fields
    #[serde(borrow, default, rename = "lastPr")] last: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "open24h")] open24h: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "high24h")] high24h: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "low24h")] low24h: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "baseVolume")] base_vol: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "quoteVolume")] quote_vol: Option<&'a RawValue>,
}

static ODD: crate::ex::Odd = crate::ex::Odd::new();
fn fl(s: &str) -> f64 { s.parse().unwrap_or(f64::NAN) }
/// a quoted or bare number
fn rnum(r: Option<&RawValue>) -> f64 { r.map_or(f64::NAN, |r| fl(r.get().trim_matches('"'))) }
fn ropt(r: Option<&RawValue>) -> Option<f64> { let x = rnum(r); x.is_finite().then_some(x) }
fn rint(r: Option<&RawValue>) -> Option<i64> { ropt(r).map(|x| x as i64) }
fn lv(x: &[BgLvl]) -> Vec<(f64, f64)> { x.iter().map(|l| (fl(l.0), fl(l.1))).collect() }
fn top(x: &[BgLvl]) -> Option<(f64, f64)> { x.first().map(|l| (fl(l.0), fl(l.1))) }
fn side_of(s: &str) -> Side { if s == "sell" { Side::Sell } else { Side::Buy } }

/// None for "pong" and other non-frames; a data frame this struct cannot read (a venue format change) is counted and logged
fn parse_frame(t: &str) -> Option<BgAll<'_>> {
    match serde_json::from_str::<BgAll>(t) {
        Ok(v) => { if v.event == Some("error") { eprintln!("[bitget] {t}"); } Some(v) }
        Err(err) => { if t.contains(r#""data""#) { ODD.log("bitget", format_args!("{err}: {}", crate::ex::head(t, 300))) } None }
    }
}

/// Mark + OI of one ticker row; `hours` = the symbol's funding interval (funding is emitted per hour)
fn ticker(e: &Emit, sym: &Arc<str>, ts: i64, d: &BgRow, hours: Option<f64>) {
    // ponytail: REST tickers carry no nextFundingTime: the next multiple of the interval from 00:00 UTC (Bitget's
    // schedule for 1 / 2 / 4 / 8 h); read current-fund-rate if a symbol's settlements are ever offset
    let next = rint(d.next_funding).or_else(|| hours.filter(|h| *h > 0.0).map(|h| { let p = (h * 3.6e6) as i64; (ts.div_euclid(p) + 1) * p }));
    e.send_arc(sym, ts, Event::Mark { mark: rnum(d.mark), index: ropt(d.index), funding: ropt(d.funding).zip(hours).map(|(r, h)| r / h), next_funding_ms: next });
    // holdingAmount is open interest in base coin
    e.send_arc(sym, ts, Event::OpenInterest { oi: rnum(d.oi), oi_usd: None });
    // A29: the venue's own 24 h ticker (baseVolume / quoteVolume are the rolling 24 h)
    if d.last.is_some() {
        e.send_arc(sym, ts, Event::Ticker { last: rnum(d.last), open24h: rnum(d.open24h), high: rnum(d.high24h), low: rnum(d.low24h), vol: rnum(d.base_vol), quote_vol: rnum(d.quote_vol) });
    }
}

/// `hours` = funding interval; funding is emitted per hour. `seq` = last applied `books` seq
/// (None until the snapshot). Returns false on a `books` sequence gap so the session resyncs.
fn on_msg(e: &Emit, sym: &str, hours: f64, seq: &mut Option<i64>, f: Frame) -> bool {
    let Frame::Text(t) = f else { return true };
    let Some(v) = parse_frame(t) else { return true }; // "pong" and other non-JSON
    let (action, sym): (&str, Arc<str>) = (v.action.unwrap_or(""), sym.into());
    for d in &v.data {
        let ts = rint(d.ts).unwrap_or(0);
        match v.arg.channel {
            // the subscribe snapshot replays recent history newest-first; only live updates are emitted
            "trade" if action == "update" => e.send_arc(&sym, ts, Event::Trade { px: fl(d.price), qty: fl(d.size), side: side_of(d.side) }),
            "books50" => e.send_arc(&sym, ts, Event::Book { snapshot: true, bids: lv(&d.bids), asks: lv(&d.asks) }),
            "books" => {
                let snapshot = action == "snapshot";
                let (s, ps) = (rint(d.seq), rint(d.pseq));
                if !snapshot && (seq.is_none() || ps != *seq) {
                    eprintln!("[bitget] {sym} books gap: pseq {ps:?} after seq {seq:?}");
                    return false;
                }
                *seq = s;
                e.send_arc(&sym, ts, Event::Book { snapshot, bids: lv(&d.bids), asks: lv(&d.asks) });
            }
            "books1" => if let (Some(b), Some(a)) = (top(&d.bids), top(&d.asks)) {
                e.send_arc(&sym, ts, Event::Bbo { bid: b.0, bid_qty: b.1, ask: a.0, ask_qty: a.1 });
            },
            "ticker" => ticker(e, &sym, ts, d, Some(hours)),
            _ => {}
        }
    }
    true
}

async fn poll_ls(e: Emit, sym: String) -> anyhow::Result<()> {
    // long-short = all accounts; account-/position-long-short = elite (top) traders
    for (path, kind, ratio, long) in [
        ("long-short", LsKind::Accounts, "longShortRatio", "longRatio"),
        ("account-long-short", LsKind::TopAccounts, "longShortAccountRatio", "longAccountRatio"),
        ("position-long-short", LsKind::TopPositions, "longShortPositionRatio", "longPositionRatio"),
        ("taker-buy-sell", LsKind::TakerVolume, "", ""),
    ] {
        let v = ws::get_json(&format!("{REST}/api/v2/mix/market/{path}?symbol={sym}&productType=USDT-FUTURES&period=5m")).await?;
        let Some(r) = v["data"].as_array().and_then(|a| a.last()) else { continue }; // ascending by ts
        let ts = num(&r["ts"]) as i64;
        let ev = if kind == LsKind::TakerVolume {
            Event::LongShort { kind, ratio: num(&r["buyVolume"]) / num(&r["sellVolume"]), long_pct: None }
        } else {
            Event::LongShort { kind, ratio: num(&r[ratio]), long_pct: opt_num(&r[long]) }
        };
        e.send(&sym, ts, ev);
    }
    Ok(())
}

/// public UTA margin loan rates; the classic v2 margin interest endpoints need an API key
async fn poll_borrow(e: Emit, sym: String, assets: [String; 2]) -> anyhow::Result<()> {
    for a in assets {
        let v = ws::get_json(&format!("{REST}/api/v3/market/margin-loans?coin={a}")).await?;
        if let Some(apr) = opt_num(&v["data"]["annualInterest"]) {
            e.send(&sym, num(&v["requestTime"]) as i64, Event::BorrowRate { asset: a, apr });
        }
    }
    Ok(())
}

/// Recent REST history for the chart (1m); see `History`.
pub async fn history(sub: &Sub, minutes: usize) -> anyhow::Result<History> { history_until(sub, 1, minutes, None).await }

/// `history` at `tf`-minute resolution; see `ex::history_until`.
pub async fn history_until(sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let sym = format!("{}{}", sub.base, sub.quote).to_uppercase();
    let perp = match sub.market { Market::Option => return Ok(History::default()), m => m == Market::Perp };
    let (spot_iv, mix_iv) = match tf { 1 => ("1min", "1m"), 5 => ("5min", "5m"), 15 => ("15min", "15m"),
        60 => ("1h", "1H"), 240 => ("4h", "4H"), _ => anyhow::bail!("bitget: unsupported timeframe {tf}m") };
    let (start, end) = window_tf_until(tf, bars, until);
    let step = tf as i64 * 60_000;
    // up to 1000 candles per request ending at endTime (inclusive open time); mix also caps one request at 90 days
    let per = if perp { 1000.min(90 * 1440 / tf as i64) } else { 1000 };
    let urls = (0..).map(|k| end - k * per * step).take_while(|e| *e >= start).map(|e| if perp {
        format!("{REST}/api/v2/mix/market/candles?symbol={sym}&productType=USDT-FUTURES&granularity={mix_iv}&limit={per}&endTime={e}")
    } else {
        format!("{REST}/api/v2/spot/market/candles?symbol={sym}&granularity={spot_iv}&limit={per}&endTime={e}")
    }).collect();
    // ratio endpoints return a fixed ~30 rows and ignore time params: chart period when the venue has it,
    // for 1m the finest period whose 30 rows cover the window
    // ponytail: one resolution for the whole window; merge fine (recent) + coarse (older) if the chart needs both
    let want = if tf == 1 { bars } else { tf as usize };
    let period = [(5, "5m"), (15, "15m"), (30, "30m"), (60, "1h"), (120, "2h"), (240, "4h")].into_iter()
        .find(|(m, _)| *m * if tf == 1 { 30 } else { 1 } >= want).map_or("4h", |p| p.1);
    let ratio = |path: &str| get(format!("{REST}/api/v2/mix/market/{path}?symbol={sym}&productType=USDT-FUTURES&period={period}"));
    // funding: interval first (sizes the page count), then 100-row pages; runs alongside the candles
    let funding = async {
        let rate = get(format!("{REST}/api/v2/mix/market/current-fund-rate?symbol={sym}&productType=USDT-FUTURES")).await?;
        let hours = opt_num(&rate["data"][0]["fundingRateInterval"]).filter(|h| *h > 0.0)
            .ok_or_else(|| anyhow::anyhow!("no fundingRateInterval: {rate}"))?;
        let n = ((end - start) as f64 / (hours * 3.6e6)) as usize + 2;
        // pages count from the newest settlement: skip the ones after an older window
        let skip = until.map_or(0, |_| ((now_ms() - end) as f64 / (hours * 3.6e6)) as usize);
        let pages = all((skip / 100 + 1..=(skip + n).div_ceil(100)).map(|p| format!(
            "{REST}/api/v2/mix/market/history-fund-rate?symbol={sym}&productType=USDT-FUTURES&pageSize=100&pageNo={p}")).collect()).await?;
        anyhow::Ok((hours, pages))
    };
    let (candles, fund, ls, taker) = tokio::join!(all(urls),
        async { if perp { funding.await } else { Ok((1.0, vec![])) } },
        // the ratio endpoints ignore time params: an older page has none
        async { if perp && until.is_none() { ratio("long-short").await } else { Ok(Value::Null) } },
        async { if perp && until.is_none() { ratio("taker-buy-sell").await } else { Ok(Value::Null) } });
    // rows: [ts, o, h, l, c, base vol, ...]; perp sizes are already in base coin
    let klines: Vec<Kline> = candles?.iter().flat_map(|v| v["data"].as_array().cloned().unwrap_or_default()).map(|r| Kline {
        t: num(&r[0]) as i64, o: num(&r[1]), h: num(&r[2]), l: num(&r[3]), c: num(&r[4]), vol: num(&r[5]), buy: None,
    }).filter(|k| k.t >= start && k.c.is_finite()).collect();
    let mut h = History { klines: continuous_tf(klines, end, bars, tf), ..Default::default() };
    if !perp { return Ok(h) }
    let soft = |r: anyhow::Result<Value>| r.unwrap_or_else(|e| { eprintln!("[bitget history] {e:#}"); Value::Null });
    let rows = |v: &Value| v["data"].as_array().cloned().unwrap_or_default();
    // ponytail: no public OI history on Bitget v2/v3 (only current open-interest); oi stays empty, live ticker fills it
    // same interval source as the live connector; past settlements are scaled by today's interval
    match fund {
        Ok((hours, pages)) => {
            let from = start - (hours * 3.6e6) as i64; // keep the settlement just before the window
            h.funding = pages.iter().flat_map(rows).map(|r| (num(&r["fundingTime"]) as i64, num(&r["fundingRate"]) / hours))
                .filter(|(t, r)| *t >= from && *t < end + step && r.is_finite()).collect();
            h.funding.sort_by_key(|x| x.0);
            h.funding.dedup_by_key(|x| x.0);
        }
        Err(e) => eprintln!("[bitget history] {e:#}"),
    }
    h.long_short = rows(&soft(ls)).iter().map(|r| (num(&r["ts"]) as i64, num(&r["longShortRatio"])))
        .filter(|x| x.0 >= start && x.1.is_finite()).collect();
    h.long_short.sort_by_key(|x| x.0);
    // taker volumes are in base coin
    h.taker = rows(&soft(taker)).iter().map(|r| (num(&r["ts"]) as i64, num(&r["buyVolume"]), num(&r["sellVolume"])))
        .filter(|x| x.0 >= start && x.1.is_finite() && x.2.is_finite()).collect();
    h.taker.sort_by_key(|x| x.0);
    Ok(h)
}

/// owned-URL GET so futures can be joined
async fn get(url: String) -> anyhow::Result<Value> { ws::get_json(&url).await }

/// GETs in order, at most 4 in flight (Bitget market endpoints allow 20 req/s per IP)
async fn all(urls: Vec<String>) -> anyhow::Result<Vec<Value>> {
    use futures_util::{StreamExt, TryStreamExt};
    futures_util::stream::iter(urls).map(get).buffered(4).try_collect().await
}

// ---- full market (design phase 3a): `instruments` + `spawn_all` ----

/// symbol -> funding interval in hours (perp, None when unknown / spot); membership = known symbol, read per frame
type Table = Arc<RwLock<HashMap<Arc<str>, Option<f64>>>>;
/// one connection's symbols: what `dynamic` subscribes at every (re)connect, so additions append here AND are sent
type List = Arc<Mutex<Vec<Arc<str>>>>;
/// mark and oi come from `poll_tickers` (REST: the core server announces them, its REST_KINDS)
const PERP_KINDS: &[&str] = &["trade", "book", "bbo"];
const SPOT_KINDS: &[&str] = &["trade", "book", "bbo"];
/// subscribe args per connection at tail cost (design 3.1); the venue allows 1,000 and drops lagging clients
const PER_CONN: usize = 350;
/// args per subscribe message, sent 300 ms apart: 4 messages per connect, far under 10 msg/s with the ping
const ARGS_PER_MSG: usize = 100;

struct Abort(JoinHandle<()>);
impl Drop for Abort { fn drop(&mut self) { self.0.abort() } }

fn inst_type(market: Market) -> &'static str { if market == Market::Perp { "USDT-FUTURES" } else { "SPOT" } }
/// tail args per symbol: trade + books15 (perp mark / OI / 24 h ticker come from `poll_tickers`)
fn args_per_sym(_market: Market) -> usize { 2 }
fn per_conn(market: Market) -> usize { PER_CONN / args_per_sym(market) }

/// Trading USDT-M perpetuals / online spot pairs. Margin and Option have no full-market path.
/// ponytail: USDC-FUTURES and COIN-FUTURES are left out (direct mode has none either); add a productType loop if wanted.
pub async fn instruments(market: Market) -> anyhow::Result<Vec<Instrument>> {
    let url = match market {
        Market::Perp => format!("{REST}/api/v2/mix/market/contracts?productType=USDT-FUTURES"),
        Market::Spot => format!("{REST}/api/v2/spot/public/symbols"),
        _ => return Ok(vec![]),
    };
    let v = ws::get_json_w(&url, 1).await?;
    if v["code"] != "00000" { anyhow::bail!("bitget instruments: {}", v["msg"]) }
    Ok(parse_instruments(market, &v["data"]))
}

fn parse_instruments(market: Market, d: &Value) -> Vec<Instrument> {
    d.as_array().into_iter().flatten().filter_map(|r| {
        let (symbol, quote) = (Arc::from(r["symbol"].as_str()?), r["quoteCoin"].as_str()?.to_string());
        match market {
            // sizes are base coin (ct_val 1)
            Market::Perp if r["symbolType"] == "perpetual" && r["symbolStatus"] == "normal" => Some(Instrument {
                symbol, base: alias::unified_base(Exchange::Bitget, r["baseCoin"].as_str()?), quote, ct_val: 1.0,
                funding_hours: opt_num(&r["fundInterval"]).map(|h| h as u32).filter(|h| *h > 0),
                listed_ms: opt_num(&r["launchTime"]).or_else(|| opt_num(&r["openTime"])).map(|t| t as i64).filter(|t| *t > 0) }),
            Market::Spot if r["status"] == "online" && !tokenized_stock(r["baseCoin"].as_str()?) => Some(Instrument { symbol, base: r["baseCoin"].as_str()?.into(), quote, ct_val: 1.0, funding_hours: None,
                listed_ms: opt_num(&r["openTime"]).map(|t| t as i64).filter(|t| *t > 0) }),
            _ => None,
        }
    }).collect()
}

/// Bitget's tokenized stocks ("rSPY", "rAAPL": 3,017 of its 3,583 online spot pairs on 2026-11-03) report turnover far
/// above its crypto pairs (RSPYUSDT $32.7B a day, BTCUSDT $150M), so a turnover universe would be 80% of them: not
/// Depth's market, left out of `instruments`. ponytail: the lowercase-r prefix is the only marker the symbols endpoint
/// gives (every other base is upper case or "pre..." pre-market tokens)
fn tokenized_stock(base: &str) -> bool { base.len() > 1 && base.starts_with('r') && base[1..].bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'.') }

fn arg(market: Market, channel: &str, inst: &str) -> Value { json!({"instType": inst_type(market), "channel": channel, "instId": inst}) }

/// books15 snapshots for the tail (their top is its bbo, A31), the 500-level diff `books` plus the real-time `books1`
/// (its bbo) for tier-A perps
fn sub_args(market: Market, list: &[Arc<str>], tier_a: &std::collections::HashSet<Arc<str>>) -> Vec<Value> {
    // ponytail: tier A adds a books1 arg per symbol on top of PER_CONN (<= 116 over 350, venue cap 1,000)
    list.iter().flat_map(|s| {
        let a = market == Market::Perp && tier_a.contains(s);
        let mut v = vec![arg(market, "trade", s), arg(market, if a { "books" } else { "books15" }, s)];
        if a { v.push(arg(market, "books1", s)); }
        v
    }).collect()
}

fn msgs(op: &str, args: &[Value]) -> Vec<String> { args.chunks(ARGS_PER_MSG).map(|c| json!({"op": op, "args": c}).to_string()).collect() }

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

fn kinds(market: Market) -> &'static [&'static str] { if market == Market::Perp { PERP_KINDS } else { SPOT_KINDS } }

fn conn(e: &Emit, i: usize, symbols: Vec<Arc<str>>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx) -> Conn {
    let (market, list) = (e.market, Arc::new(Mutex::new(symbols)));
    let name: Arc<str> = format!("bitget {market:?} {i}").to_lowercase().into();
    let (dyn_tx, dyn_rx) = mpsc::unbounded_channel();
    let (l, ta) = (list.clone(), tier_a.clone());
    let (st_tx, st, up) = watch(name.clone(), { let l = list.clone(); move || l.lock().unwrap().clone().into() }, kinds(market), conn_tx.clone());
    let sp = Spec::new(name.to_string(), WS).ping(Duration::from_secs(25), "ping").paced().send_gap(Duration::from_millis(300)).state(st_tx)
        .dynamic(move || msgs("subscribe", &sub_args(market, &l.lock().unwrap(), &ta.read().unwrap())), dyn_rx);
    let (e, table, dtx, mut books, mut last) = (e.clone(), table.clone(), dyn_tx.clone(), HashMap::new(), HashMap::new());
    let run = tokio::spawn(ws::run(sp, move |f| on_all(&e, &table.read().unwrap(), &mut books, &dtx, &mut last, f)));
    Conn { name, up, list, dyn_tx, _tasks: [Abort(run), Abort(st)] }
}

/// One symbol's book state on a full-market socket: the last applied `books` seq (None while waiting for a snapshot
/// after a gap) and the last top of its books15 snapshots (the tail's Bbo, A31; tier A has books1).
#[derive(Default)]
struct Bk { seq: Option<i64>, top: crate::ex::Top }

/// Frames of the full-market sockets; unknown instIds (delisted) are dropped.
fn on_all(e: &Emit, table: &HashMap<Arc<str>, Option<f64>>, books: &mut HashMap<Arc<str>, Bk>, dyn_tx: &mpsc::UnboundedSender<String>, last: &mut HashMap<Arc<str>, i64>, f: Frame) {
    let Frame::Text(t) = f else { return };
    // a ticker of a symbol whose Mark / OI went out under a second ago is dropped before any parsing: the venue pushes
    // one every ~100 ms per symbol (1,900 frames/s of 600 B at full market, 2026-11-03), 9 of 10 would be dropped below
    if let Some((sym, ts)) = ticker_head(t) && last.get(sym).is_some_and(|l| ts - l < 1000) { return }
    let Some(v) = parse_frame(t) else { return }; // "pong"
    let Some((sym, &hours)) = table.get_key_value(v.arg.inst_id) else { return };
    let (action, ch) = (v.action.unwrap_or(""), v.arg.channel);
    for d in &v.data {
        let ts = rint(d.ts).unwrap_or(0);
        match ch {
            // the subscribe snapshot replays recent history newest-first; only live updates are emitted
            "trade" if action == "update" => e.send_arc(sym, ts, Event::Trade { px: fl(d.price), qty: fl(d.size), side: side_of(d.side) }),
            "books15" => {
                let (bids, asks) = (lv(&d.bids), lv(&d.asks));
                let bbo = books.entry(sym.clone()).or_default().top.of(&bids, &asks);
                e.send_arc(sym, ts, Event::Book { snapshot: true, bids, asks });
                if let Some(bbo) = bbo { e.send_arc(sym, ts, bbo) }
            }
            "books" => {
                // no checksum in v2: pseq == previous seq is the only check
                let snapshot = action == "snapshot";
                let bk = books.entry(sym.clone()).or_default();
                if !snapshot && (bk.seq.is_none() || rint(d.pseq) != bk.seq) {
                    // this symbol only: fresh snapshot by resubscribing (2 of the 240 subscribe requests per hour)
                    // ponytail: no cap on resubscribes per hour; a venue that gaps constantly would exhaust the 240
                    if bk.seq.take().is_some() {
                        let a = [arg(e.market, "books", sym)];
                        for op in ["unsubscribe", "subscribe"] { let _ = dyn_tx.send(json!({"op": op, "args": a}).to_string()); }
                    }
                    continue;
                }
                bk.seq = rint(d.seq);
                e.send_arc(sym, ts, Event::Book { snapshot, bids: lv(&d.bids), asks: lv(&d.asks) });
            }
            "books1" => if let (Some(b), Some(a)) = (top(&d.bids), top(&d.asks)) {
                e.send_arc(sym, ts, Event::Bbo { bid: b.0, bid_qty: b.1, ask: a.0, ask_qty: a.1 });
            },
            "ticker" => {
                // the venue pushes a ticker every ~100 ms per symbol: Mark + OI at most once a second (design 1.2 cadence)
                if last.get(sym).is_some_and(|l| ts - l < 1000) { continue }
                last.insert(sym.clone(), ts);
                ticker(e, sym, ts, d, hours);
            }
            _ => {}
        }
    }
}

/// A ticker frame's instId and its row's ts without parsing it, as the venue lays the frame out (`arg` first, `ts` the
/// row's last field: `..."channel":"ticker","instId":"XRPUSDT"},"data":[{...,"ts":"1793710285577"}],"ts":1793710285579}`);
/// None for any other frame or layout, which `on_all` then parses as usual
fn ticker_head(t: &str) -> Option<(&str, i64)> {
    const KEY: &str = r#""channel":"ticker","instId":""#;
    let head = t.get(..160).unwrap_or(t);
    let i = head.find(KEY)? + KEY.len();
    let sym = &t[i..i + t[i..].find('"')?];
    let j = t.rfind(r#""ts":""#)? + 6;
    Some((sym, t[j..].split('"').next()?.parse().ok()?))
}

/// Whole market of one Bitget market: 116 perp / 175 spot symbols per socket (350 args). Mark / index / funding / OI
/// come from the perp `ticker`; Bitget has no liquidation feed. Margin and Option stay on the per-base path.
pub fn spawn_all(market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    if !matches!(market, Market::Perp | Market::Spot) { return Handle::empty() }
    let e = Emit { ex: Exchange::Bitget, market, tx };
    let table: Table = Arc::new(RwLock::new(universe.iter().map(|i| (i.symbol.clone(), i.funding_hours.map(f64::from))).collect()));
    let cap = per_conn(market);
    let mut conns: Vec<Conn> = universe.chunks(cap).enumerate()
        .map(|(i, c)| conn(&e, i, c.iter().map(|x| x.symbol.clone()).collect(), &table, &tier_a, &conn_tx)).collect();
    let (add, mut add_rx) = mpsc::unbounded_channel::<Vec<Instrument>>();
    let (pe, pt) = (e.clone(), table.clone());
    let task = tokio::spawn(async move {
        while let Some(new) = add_rx.recv().await { add_symbols(&e, &mut conns, new, &table, &tier_a, &conn_tx, cap) }
        // the caller dropped Handle.add: keep streaming what is subscribed (aborting Handle.tasks stops it)
        std::future::pending::<()>().await
    });
    let mut tasks = vec![task];
    if market == Market::Perp {
        let (e, t) = (pe, pt);
        tasks.push(tokio::spawn(ws::poll("bitget perp tickers".into(), Duration::from_secs(2), move || { let (e, t) = (e.clone(), t.clone()); async move {
            // straight into BgRow (perf: a Value tree of the 440 KB body, printed and parsed again, every 2 s)
            let body = ws::get_text_w(&format!("{REST}/api/v2/mix/market/tickers?productType=USDT-FUTURES"), 1).await?;
            emit_tickers(&e, &t.read().unwrap(), &body)
        } })));
    }
    Handle { add, remove: None, tasks }
}

/// A35: every perp's mark, index, funding, OI and 24 h ticker from one REST call every 2 s. The ticker channel pushed
/// 2,274 frames (1.3 MB) a second for 247 symbols, 46% of the venue's inbound frames, 9 of 10 dropped unread
/// (2026-11-04); the cadence goes from 1 s to 2 s. Rows of symbols not streamed are skipped.
fn emit_tickers(e: &Emit, table: &HashMap<Arc<str>, Option<f64>>, body: &str) -> anyhow::Result<()> {
    #[derive(Deserialize)]
    struct Resp<'a> { #[serde(borrow)] code: &'a str, #[serde(borrow, default)] msg: &'a str, #[serde(borrow, default)] data: Vec<BgRow<'a>> }
    let r: Resp = serde_json::from_str(body)?;
    if r.code != "00000" { anyhow::bail!("bitget tickers: {}", r.msg) }
    for d in r.data {
        let Some((sym, &hours)) = d.symbol.and_then(|s| table.get_key_value(s)) else { continue };
        ticker(e, sym, rint(d.ts).unwrap_or(0), &d, hours);
    }
    Ok(())
}

/// New instruments: appended to the last connection with room, else a new one; subscribe messages only to the touched
/// connection (240 subscribe requests per hour each), then Up again with its whole list so coverage includes them
fn add_symbols(e: &Emit, conns: &mut Vec<Conn>, new: Vec<Instrument>, table: &Table, tier_a: &TierA, conn_tx: &ConnTx, cap: usize) {
    let (n0, mut fresh) = (conns.len(), HashMap::<usize, Vec<Arc<str>>>::new());
    for i in new {
        // ponytail: funding hours are read once; a venue 8h->4h switch lands only if the caller re-passes the symbol (insert overwrites)
        if table.write().unwrap().insert(i.symbol.clone(), i.funding_hours.map(f64::from)).is_some() { continue }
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
        for m in msgs("subscribe", &sub_args(e.market, &syms, &tier_a.read().unwrap())) { let _ = c.dyn_tx.send(m); }
        // ponytail: a socket that is down re-announces everything on its own Up
        if c.up.load(Ordering::Relaxed) { let _ = conn_tx.send(ConnEvent::Up { name: c.name.clone(), symbols: c.list.lock().unwrap().clone().into(), kinds: kinds(e.market), recv: now_ms() }); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(f: impl FnOnce(&Emit)) -> Vec<Msg> {
        let (tx, mut rx) = mpsc::channel(crate::TX_CAP);
        f(&Emit { ex: Exchange::Bitget, market: Market::Perp, tx });
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    fn table(items: &[(&str, Option<f64>)]) -> HashMap<Arc<str>, Option<f64>> { items.iter().map(|(s, h)| (Arc::from(*s), *h)).collect() }
    fn frame(f: &mut impl FnMut(Frame), v: Value) { f(Frame::Text(&v.to_string())) }

    #[test]
    fn instruments_keep_normal_perps_and_online_spot() {
        let d = json!([
            {"symbol": "BTCUSDT", "baseCoin": "BTC", "quoteCoin": "USDT", "symbolType": "perpetual", "symbolStatus": "normal", "fundInterval": "8", "launchTime": "1569000000000"},
            {"symbol": "BTCUSDT_2612", "baseCoin": "BTC", "quoteCoin": "USDT", "symbolType": "delivery", "symbolStatus": "normal"},
            {"symbol": "ETHUSDT", "baseCoin": "ETH", "quoteCoin": "USDT", "symbolType": "perpetual", "symbolStatus": "maintain"}]);
        let v = parse_instruments(Market::Perp, &d);
        assert_eq!(v.len(), 1);
        assert_eq!((&*v[0].symbol, v[0].base.as_str(), v[0].quote.as_str(), v[0].ct_val, v[0].funding_hours, v[0].listed_ms), ("BTCUSDT", "BTC", "USDT", 1.0, Some(8), Some(1569000000000)));
        // RSPYUSDT: a tokenized stock as the venue lists it (status online, areaSymbol yes like most real coins), left out
        let s = json!([{"symbol": "BTCUSDT", "baseCoin": "BTC", "quoteCoin": "USDT", "status": "online"}, {"symbol": "XUSDT", "baseCoin": "X", "quoteCoin": "USDT", "status": "offline"},
            {"symbol": "RSPYUSDT", "baseCoin": "rSPY", "quoteCoin": "USDT", "minTradeAmount": "0", "takerFeeRate": "0.001", "makerFeeRate": "0.001", "pricePrecision": "2",
             "quantityPrecision": "4", "quotePrecision": "6", "status": "online", "minTradeUSDT": "10", "buyLimitPriceRatio": "0.1", "sellLimitPriceRatio": "0.1",
             "areaSymbol": "yes", "orderQuantity": "200", "openTime": "1780326600000", "offTime": "", "maxLimitOrderValue": "1000000", "maxMarketOrderValue": "1000000"},
            {"symbol": "RBRK2USDT", "baseCoin": "rBRK2", "quoteCoin": "USDT", "status": "online"},
            {"symbol": "RUNEUSDT", "baseCoin": "RUNE", "quoteCoin": "USDT", "status": "online"}, {"symbol": "PRESPCXUSDT", "baseCoin": "preSPCX", "quoteCoin": "USDT", "status": "online"}]);
        let v = parse_instruments(Market::Spot, &s);
        assert_eq!(v.iter().map(|i| &*i.symbol).collect::<Vec<_>>(), ["BTCUSDT", "RUNEUSDT", "PRESPCXUSDT"]);
        assert_eq!((v[0].funding_hours, v[0].listed_ms), (None, None));
        assert!(parse_instruments(Market::Option, &d).is_empty());
    }

    #[test]
    fn subscribe_batches_stay_under_the_caps() {
        let list = |n: usize| -> Vec<Arc<str>> { (0..n).map(|i| Arc::from(format!("COIN{i}USDT").as_str())).collect() };
        let spot = msgs("subscribe", &sub_args(Market::Spot, &list(175), &Default::default()));
        assert_eq!(spot.len(), 4);
        assert!(spot.iter().all(|m| { let v: Value = serde_json::from_str(m).unwrap(); v["args"].as_array().unwrap().len() <= ARGS_PER_MSG && v["args"][0]["instType"] == "SPOT" }));
        let l = list(116);
        let tier_a = std::collections::HashSet::from([l[0].clone(), l[1].clone()]);
        let perp = msgs("subscribe", &sub_args(Market::Perp, &l, &tier_a)).concat();
        assert_eq!(perp.matches("\"books\"").count(), 2);
        assert_eq!(perp.matches("\"books1\"").count(), 2, "tier A: real-time bbo");
        assert_eq!(perp.matches("\"books15\"").count(), 114);
        assert_eq!(perp.matches("\"ticker\"").count(), 0, "A35: from REST");
        assert_eq!((860usize.div_ceil(per_conn(Market::Perp)), 3584usize.div_ceil(per_conn(Market::Spot))), (5, 21));
    }

    #[test]
    fn tail_frames_emit_book_bbo_trade_mark_oi_and_drop_unknown() {
        let t = table(&[("BTCUSDT", Some(8.0)), ("XUSDT", None)]);
        let (dtx, _drx) = mpsc::unbounded_channel();
        let m = collect(|e| {
            let mut last = HashMap::new();
            let mut f = |f: Frame| on_all(e, &t, &mut HashMap::new(), &dtx, &mut last, f);
            f(Frame::Text("pong"));
            frame(&mut f, json!({"action": "snapshot", "arg": {"channel": "books15", "instId": "BTCUSDT"}, "data": [{"ts": "5", "bids": [["100", "2"]], "asks": [["101", "3"]]}]}));
            frame(&mut f, json!({"action": "snapshot", "arg": {"channel": "trade", "instId": "BTCUSDT"}, "data": [{"ts": "6", "price": "1", "size": "1", "side": "buy"}]}));
            frame(&mut f, json!({"action": "update", "arg": {"channel": "trade", "instId": "BTCUSDT"}, "data": [{"ts": "7", "price": "100", "size": "0.5", "side": "sell"}]}));
            frame(&mut f, json!({"action": "snapshot", "arg": {"channel": "ticker", "instId": "BTCUSDT"}, "data": [{"ts": "8", "markPrice": "100.5", "indexPrice": "100.4", "fundingRate": "0.0008", "nextFundingTime": "9", "holdingAmount": "12"}]}));
            frame(&mut f, json!({"action": "snapshot", "arg": {"channel": "ticker", "instId": "XUSDT"}, "data": [{"ts": "8", "markPrice": "1", "fundingRate": "0.0008", "holdingAmount": "1"}]}));
            frame(&mut f, json!({"action": "update", "arg": {"channel": "ticker", "instId": "BTCUSDT"}, "data": [{"ts": "108", "markPrice": "100.6", "fundingRate": "0.0008", "holdingAmount": "13"}]})); // within 1 s: dropped
            frame(&mut f, json!({"action": "update", "arg": {"channel": "trade", "instId": "ZUSDT"}, "data": [{"ts": "7", "price": "1", "size": "1", "side": "buy"}]}));
        });
        assert_eq!(m.len(), 7);
        assert!(matches!(&m[0].ev, Event::Book { snapshot: true, bids, asks } if bids[0] == (100.0, 2.0) && asks[0] == (101.0, 3.0)));
        assert!(matches!(m[1].ev, Event::Bbo { bid, ask_qty, .. } if bid == 100.0 && ask_qty == 3.0));
        assert!(matches!(m[2].ev, Event::Trade { qty, side: Side::Sell, .. } if qty == 0.5));
        assert!(matches!(m[3].ev, Event::Mark { funding: Some(f), .. } if f == 0.0001));
        assert!(matches!(m[4].ev, Event::OpenInterest { oi, .. } if oi == 12.0));
        assert!(matches!(m[5].ev, Event::Mark { funding: None, .. }));
        assert_eq!(&*m[0].symbol, "BTCUSDT");
    }

    #[test]
    fn books_gap_resubscribes_that_symbol_only() {
        let t = table(&[("A", None), ("B", None)]);
        let (dtx, mut drx) = mpsc::unbounded_channel();
        let book = |id: &str, action: &str, pseq: i64, seq: i64| json!({"arg": {"channel": "books", "instId": id}, "action": action,
            "data": [{"ts": "1", "bids": [["1", "1"]], "asks": [], "pseq": pseq, "seq": seq}]});
        let m = collect(|e| {
            let (mut seqs, mut last) = (HashMap::new(), HashMap::new());
            let mut f = |f: Frame| on_all(e, &t, &mut seqs, &dtx, &mut last, f);
            frame(&mut f, book("A", "snapshot", 0, 10));
            frame(&mut f, book("B", "snapshot", 0, 20));
            frame(&mut f, book("A", "update", 12, 13)); // gap: dropped, A resubscribed
            frame(&mut f, book("A", "update", 13, 14)); // waiting for the snapshot: dropped, no second resubscribe
            frame(&mut f, book("B", "update", 20, 21));
            frame(&mut f, book("A", "snapshot", 0, 30));
            frame(&mut f, book("A", "update", 30, 31));
        });
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, matches!(m.ev, Event::Book { snapshot: true, .. }))).collect();
        assert_eq!(got, [("A", true), ("B", true), ("B", false), ("A", true), ("A", false)]);
        let sent: Vec<Value> = std::iter::from_fn(|| drx.try_recv().ok()).map(|s| serde_json::from_str(&s).unwrap()).collect();
        assert_eq!(sent.len(), 2);
        assert_eq!((sent[0]["op"].as_str(), sent[1]["op"].as_str()), (Some("unsubscribe"), Some("subscribe")));
        assert!(sent.iter().all(|s| s["args"] == json!([{"instType": "USDT-FUTURES", "channel": "books", "instId": "A"}])));
    }

    /// A31: a tier-A `books` snapshot then deltas (the captured shape) emit no Bbo (its books1 does); a books15 tail
    /// push repeats its Bbo only when the top moved; the per-base `on_msg` still reads `books1`
    #[test]
    fn bbo_derived_from_books() {
        let t = table(&[("PENGUUSDT", Some(8.0)), ("TIAUSDT", Some(8.0))]);
        let (dtx, _drx) = mpsc::unbounded_channel();
        let book = |action: &str, bids: Value, asks: Value, pseq: i64, seq: i64| json!({"action": action, "arg": {"instType": "USDT-FUTURES", "channel": "books", "instId": "PENGUUSDT"},
            "data": [{"asks": asks, "bids": bids, "ts": seq.to_string(), "seq": seq, "pseq": pseq}], "ts": seq + 1});
        let tail = |ts: &str, b0: &str| json!({"action": "snapshot", "arg": {"instType": "USDT-FUTURES", "channel": "books15", "instId": "TIAUSDT"},
            "data": [{"asks": [["0.4486", "177.8"], ["0.4487", "9074.6"]], "bids": [["0.4485", b0], ["0.4484", "5794"]], "ts": ts}], "ts": 1793710285584i64});
        let m = collect(|e| {
            let (mut books, mut last) = (HashMap::new(), HashMap::new());
            let mut f = |f: Frame| on_all(e, &t, &mut books, &dtx, &mut last, f);
            frame(&mut f, book("snapshot", json!([["0.007097", "506265"], ["0.007096", "1000"]]), json!([["0.007098", "200"], ["0.007099", "300"]]), 0, 10));
            frame(&mut f, book("update", json!([["0.007090", "5"]]), json!([]), 10, 11)); // below the top: no bbo
            frame(&mut f, book("update", json!([["0.007097", "0"]]), json!([]), 11, 12)); // best bid removed
            frame(&mut f, book("update", json!([]), json!([["0.007098", "50"]]), 12, 13)); // best ask resized
            frame(&mut f, book("update", json!([]), json!([["0.007098", "0"], ["0.007099", "0"]]), 13, 14)); // one-sided: held back
            frame(&mut f, book("update", json!([]), json!([["0.007100", "7"]]), 14, 15));
            frame(&mut f, json!({"action": "snapshot", "arg": {"instType": "USDT-FUTURES", "channel": "books1", "instId": "PENGUUSDT"},
                "data": [{"asks": [["0.007100", "7"]], "bids": [["0.007096", "1000"]], "ts": "16"}], "ts": 17}));
            frame(&mut f, tail("20", "999.4"));
            frame(&mut f, tail("21", "999.4"));
            frame(&mut f, tail("22", "1000"));
        });
        let got: Vec<_> = m.iter().filter(|m| m.ev.kind() == "bbo").map(|m| (&*m.symbol, m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(m.iter().filter(|m| m.ev.kind() == "book").count(), 9);
        assert_eq!(got, [
            // tier A: from books1 only, never from its diff book
            ("PENGUUSDT", 16, "Bbo { bid: 0.007096, bid_qty: 1000.0, ask: 0.0071, ask_qty: 7.0 }".to_string()),
            ("TIAUSDT", 20, "Bbo { bid: 0.4485, bid_qty: 999.4, ask: 0.4486, ask_qty: 177.8 }".into()),
            ("TIAUSDT", 22, "Bbo { bid: 0.4485, bid_qty: 1000.0, ask: 0.4486, ask_qty: 177.8 }".into()),
        ]);
        // the per-base socket keeps books1
        let m = collect(|e| {
            let mut seq = None;
            on_msg(e, "BTCUSDT", 8.0, &mut seq, Frame::Text(&json!({"action": "snapshot", "arg": {"instType": "USDT-FUTURES", "channel": "books1", "instId": "BTCUSDT"},
                "data": [{"asks": [["101", "2"]], "bids": [["100", "1"]], "ts": "5"}]}).to_string()));
        });
        assert!(matches!(&m[..], [Msg { ev: Event::Bbo { bid: 100.0, ask_qty: 2.0, .. }, .. }]));
    }

    /// A35: the captured REST row -> Mark (funding per hour, the next 8 h boundary), OI, the 24 h ticker; a symbol not
    /// streamed is skipped
    #[test]
    fn rest_tickers_emit_mark_oi_ticker() {
        let t = table(&[("BTCUSDT", Some(8.0))]);
        let data = r#"[{"symbol":"BTCUSDT","lastPr":"77902.8","askPr":"77902.9","bidPr":"77902.8","bidSz":"2.1801","askSz":"8.5757","high24h":"78139.9","low24h":"75700","ts":"1793776163881","change24h":"0.01761","baseVolume":"39526.635","quoteVolume":"3048221883.91817","usdtVolume":"3048221883.91817","openUtc":"77429","changeUtc24h":"0.00612","indexPrice":"77945.9623913043478262","fundingRate":"0.000082","holdingAmount":"36742.461300000044","deliveryStartTime":null,"deliveryTime":null,"deliveryStatus":"","open24h":"76554.3","markPrice":"77902.8"},
            {"symbol":"GONEUSDT","lastPr":"1","ts":"1793776163881","markPrice":"1","holdingAmount":"5"}]"#;
        let m = collect(|e| emit_tickers(e, &t, &format!(r#"{{"code":"00000","msg":"success","requestTime":1,"data":{data}}}"#)).unwrap());
        let got: Vec<_> = m.iter().map(|m| (&*m.symbol, m.ts, format!("{:?}", m.ev))).collect();
        assert_eq!(got, [
            ("BTCUSDT", 1793776163881, "Mark { mark: 77902.8, index: Some(77945.96239130435), funding: Some(1.025e-5), next_funding_ms: Some(1793779200000) }".to_string()),
            ("BTCUSDT", 1793776163881, "OpenInterest { oi: 36742.461300000046, oi_usd: None }".into()),
            ("BTCUSDT", 1793776163881, "Ticker { last: 77902.8, open24h: 76554.3, high: 78139.9, low: 75700.0, vol: 39526.635, quote_vol: 3048221883.91817 }".into()),
        ]);
    }

    #[tokio::test]
    async fn add_appends_once_and_re_announces() {
        let (tx, _rx) = mpsc::channel(crate::TX_CAP);
        let (ctx, mut crx) = mpsc::unbounded_channel();
        let (dyn_tx, mut drx) = mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Bitget, market: Market::Perp, tx };
        let (table, tier_a): (Table, TierA) = Default::default();
        let ab = || Abort(tokio::spawn(async {}));
        let mut conns = vec![Conn { name: "bitget perp 0".into(), up: Arc::new(AtomicBool::new(true)), list: Arc::new(Mutex::new(vec!["A".into()])), dyn_tx, _tasks: [ab(), ab()] }];
        let ins = |s: &str| Instrument { symbol: s.into(), base: "X".into(), quote: "USDT".into(), ct_val: 1.0, funding_hours: None, listed_ms: None };
        table.write().unwrap().insert("A".into(), None);
        add_symbols(&e, &mut conns, vec![ins("A"), ins("B"), ins("C"), ins("B")], &table, &tier_a, &ctx, 116);
        assert_eq!(conns[0].list.lock().unwrap().len(), 3);
        let m = drx.try_recv().unwrap();
        assert!(drx.try_recv().is_err(), "one subscribe message per connection");
        assert_eq!(serde_json::from_str::<Value>(&m).unwrap()["args"].as_array().unwrap().len(), 2 * args_per_sym(Market::Perp));
        let Ok(ConnEvent::Up { symbols, .. }) = crx.try_recv() else { panic!("no Up") };
        assert_eq!(symbols.len(), 3);
        // down: appended, nothing announced
        conns[0].up.store(false, Ordering::Relaxed);
        add_symbols(&e, &mut conns, vec![ins("D")], &table, &tier_a, &ctx, 116);
        assert!(crx.try_recv().is_err());
    }

    /// the pre-parse ticker throttle reads the same symbol and row ts the parser does, drops the second frame within a
    /// second without parsing it, and leaves every other frame to the parser
    #[test]
    fn ticker_head_matches_the_parser_and_throttles_before_it() {
        // a captured full-market ticker frame
        let tick = |ts: i64| format!(r#"{{"action":"snapshot","arg":{{"instType":"USDT-FUTURES","channel":"ticker","instId":"XRPUSDT"}},"data":[{{"instId":"XRPUSDT","lastPr":"1.2867","bidPr":"1.2867","askPr":"1.2868","bidSz":"45666","askSz":"20273","open24h":"1.2498","high24h":"1.2873","low24h":"1.2344","change24h":"0.02952","fundingRate":"0.000055","nextFundingTime":"1793721600000","markPrice":"1.2866","indexPrice":"1.287139347826087","holdingAmount":"184578431","baseVolume":"83672355","quoteVolume":"105336585.3239","openUtc":"1.2495","symbolType":"1","symbol":"XRPUSDT","ts":"{ts}"}}],"ts":{}}}"#, ts + 2);
        let t = tick(1793710285577);
        let v = parse_frame(&t).unwrap();
        assert_eq!(ticker_head(&t), Some((v.arg.inst_id, rint(v.data[0].ts).unwrap())));
        let books = r#"{"action":"update","arg":{"instType":"USDT-FUTURES","channel":"books","instId":"XRPUSDT"},"data":[{"asks":[["1.2868","100"]],"bids":[],"checksum":0,"seq":5,"pseq":4,"ts":"1793710285577"}],"ts":1793710285579}"#;
        assert_eq!(ticker_head(books), None);
        assert_eq!(ticker_head("pong"), None);
        let table = table(&[("XRPUSDT", Some(4.0))]);
        let (dtx, _drx) = mpsc::unbounded_channel();
        let m = collect(|e| {
            let mut last = HashMap::new();
            let mut f = |t: &str| on_all(e, &table, &mut HashMap::new(), &dtx, &mut last, Frame::Text(t));
            f(&tick(1793710285577));
            f(&tick(1793710285677)); // 100 ms later: dropped by ticker_head
            f(&tick(1793710286577)); // a second later: emitted
            assert_eq!(last["XRPUSDT"], 1793710286577);
        });
        assert_eq!(m.iter().map(|m| (m.ts, m.ev.kind())).collect::<Vec<_>>(),
            [(1793710285577, "mark"), (1793710285577, "oi"), (1793710285577, "ticker"), (1793710286577, "mark"), (1793710286577, "oi"), (1793710286577, "ticker")]);
    }
}
