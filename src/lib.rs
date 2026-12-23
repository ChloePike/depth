//! Depth data layer: every exchange feed is normalized into `Msg` and sent over one channel.
pub mod agg;
pub mod alias;
pub mod db;
pub mod earn;
pub mod demo;
pub mod l3;
pub mod algo;
pub mod algoscan;
pub mod budget;
pub mod ex;
pub mod hunter;
pub mod insure;
pub mod poly;
pub mod quant;
pub mod relay;
pub mod tunnel;
pub mod source;
pub mod risk;
pub mod signals;
pub mod route;
pub mod server_hist;
pub mod sys;
pub mod trade;
pub mod ws;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Exchange { Binance, Bybit, Bitget, Okx, Mexc, Coinbase, Kraken, Gate, Hyperliquid, Lighter, Deribit, Bitfinex, Bitstamp }

impl Exchange {
    pub const ALL: [Exchange; 13] = [Self::Binance, Self::Bybit, Self::Bitget, Self::Okx, Self::Mexc,
        Self::Coinbase, Self::Kraken, Self::Gate, Self::Hyperliquid, Self::Lighter, Self::Deribit, Self::Bitfinex, Self::Bitstamp];
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| format!("{e:?}").eq_ignore_ascii_case(s))
    }
}

/// Margin shares the spot order book; it only adds borrow rates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Market { Spot, Margin, Perp, Option }

impl Market {
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Spot, Self::Margin, Self::Perp, Self::Option].into_iter().find(|m| format!("{m:?}").eq_ignore_ascii_case(s))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Side { Buy, Sell }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LsKind { Accounts, TopAccounts, TopPositions, TakerVolume }

#[derive(Clone, Debug)]
pub enum Event {
    /// side = aggressor
    Trade { px: f64, qty: f64, side: Side },
    /// snapshot=true replaces the whole book; qty 0 deletes a level
    Book { snapshot: bool, bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)> },
    Bbo { bid: f64, bid_qty: f64, ask: f64, ask_qty: f64 },
    /// perp: mark/index/funding; option: mark + underlying index.
    /// `funding` is always the rate PER HOUR (venue rate / its funding interval in hours),
    /// so venues with 1h, 4h and 8h intervals are directly comparable.
    Mark { mark: f64, index: Option<f64>, funding: Option<f64>, next_funding_ms: Option<i64> },
    /// option: forward / underlying price for this contract's expiry, when the venue publishes it.
    /// Venues without it get a put-call-parity forward computed in `agg`.
    Forward { px: f64 },
    /// oi in base units; oi_usd only when the exchange provides it
    OpenInterest { oi: f64, oi_usd: Option<f64> },
    /// side = liquidation order side; Sell means a long was liquidated
    Liquidation { px: f64, qty: f64, side: Side },
    /// ratio = long/short; long_pct in 0..1
    LongShort { kind: LsKind, ratio: f64, long_pct: Option<f64> },
    Greeks { mark_iv: f64, bid_iv: Option<f64>, ask_iv: Option<f64>, delta: f64, gamma: f64, vega: f64, theta: f64 },
    /// option contract metadata from the exchange instrument list
    OptionInfo { underlying: String, expiry_ms: i64, strike: f64, call: bool },
    /// annualized borrow rate
    BorrowRate { asset: String, apr: f64 },
    /// the book levels just sent in `Book`, with how many orders rest on each (OKX): L3 inference
    Counts { snapshot: bool, bids: Vec<(f64, f64, u32)>, asks: Vec<(f64, f64, u32)> },
    /// the venue's best resting orders with ids, a full replacement of the top of each side (exact L3)
    Orders { bids: Vec<l3::Resting>, asks: Vec<l3::Resting> },
    /// a trade against the resting order `id` (its maker side)
    OrderFill { id: u64, qty: f64 },
    /// A29: the venue's own 24 h ticker as its ticker stream pushes it (Binance !miniTicker@arr, Bybit tickers, Bitget
    /// ticker, Gate futures.tickers, Lighter market_stats, Hyperliquid activeAssetCtx): last trade, the price 24 h ago
    /// (`open24h`; 0 = not given, Gate gives a change % the connector turns back into it), 24 h high / low, 24 h volume in
    /// base units and in quote. NaN / 0 where the venue says nothing. Mark / OI stay their own events. The collector
    /// folds it into its `Tickers` snapshot; `Agg` ignores it (the app's own numbers come from trades).
    Ticker { last: f64, open24h: f64, high: f64, low: f64, vol: f64, quote_vol: f64 },
    // ---- relay mode only: the core server's recorded series (A5, A15, A16), never from a connector. A per-minute
    // record (ts = the minute's open) replaces what the app summed from the relayed stream for that closed minute
    // (`Agg::on`); the forming minute stays the app's own.
    /// the server's closed trade-only 1 m bar of the symbol
    Bar { o: f64, h: f64, l: f64, c: f64, vol: f64, buy: f64 },
    /// the settled hourly funding rate (HIST backfill; live funding is `Mark.funding`, predicted)
    FundingSettled { rate: f64 },
    /// book flow of the minute, summed over the symbol's book updates (`agg::apply_flow`, the app's own formula)
    Flow { flow: agg::Flow },
    /// book heatmap column of the minute: mean resting base qty per price bin, `qty[k]` at (lo + k) * bin, native quote
    Heat { bin: f64, lo: i64, qty: Vec<f32> },
    /// every liquidation of the minute (columns; `buy` = the liquidation order bought: a short was liquidated)
    Liqs { ts: Vec<i64>, px: Vec<f64>, qty: Vec<f64>, buy: Vec<bool> },
    /// an execution algo seen in the symbol's prints / book (ts = detection)
    Algo(algoscan::AlgoHist),
    /// per base (A15; `Msg.ex` is a placeholder, `Msg.symbol` the base): option stats of the minute
    OptStat { iv30: Option<f64>, rr25: Option<f64> },
    /// per base (A16; `Msg.ex` a placeholder): a fitted-rule signal the server fired
    Signal { kind: String, severity: u8, dir: i8, title: String, detail: String },
}

impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Event::Trade { .. } => "trade", Event::Book { .. } => "book", Event::Bbo { .. } => "bbo",
            Event::Mark { .. } => "mark", Event::OpenInterest { .. } => "oi", Event::Liquidation { .. } => "liq",
            Event::LongShort { .. } => "ls", Event::Greeks { .. } => "greeks", Event::OptionInfo { .. } => "optinfo",
            Event::BorrowRate { .. } => "borrow", Event::Forward { .. } => "forward",
            Event::Counts { .. } => "counts", Event::Orders { .. } => "orders", Event::OrderFill { .. } => "orderfill", Event::Ticker { .. } => "ticker",
            Event::Bar { .. } => "bar", Event::FundingSettled { .. } => "funding", Event::Flow { .. } => "flow", Event::Heat { .. } => "heat",
            Event::Liqs { .. } => "liqs", Event::Algo(_) => "algo", Event::OptStat { .. } => "opt", Event::Signal { .. } => "signal",
        }
    }

    /// A per-base record of the core server (`Msg.ex` means nothing): never a venue's state.
    pub fn per_base(&self) -> bool { matches!(self, Event::OptStat { .. } | Event::Signal { .. }) }
}

#[derive(Clone, Debug)]
pub struct Msg {
    pub ex: Exchange,
    pub market: Market,
    /// exchange-native symbol
    pub symbol: Arc<str>,
    /// exchange timestamp in ms, local time if the exchange gives none
    pub ts: i64,
    pub recv: i64,
    pub ev: Event,
    /// a trade's [buyer, seller] wallet addresses where the venue publishes them (Hyperliquid), boxed: one pointer on
    /// every other Msg
    pub by: Option<Box<[[u8; 20]; 2]>>,
}

/// One historical candle. Sizes in base units.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Kline {
    /// open time, ms
    pub t: i64,
    pub o: f64, pub h: f64, pub l: f64, pub c: f64,
    pub vol: f64,
    /// aggressor-buy volume, when the venue's candles carry it (e.g. Binance taker buy volume)
    pub buy: Option<f64>,
}

/// Recent history fetched over REST at startup to seed the chart, ascending by time.
/// Every field may be empty when the venue has no such endpoint.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct History {
    /// one-minute candles
    pub klines: Vec<Kline>,
    /// open interest in base units
    pub oi: Vec<(i64, f64)>,
    /// HOURLY funding rate, at each settlement (or sample) time
    pub funding: Vec<(i64, f64)>,
    /// accounts long/short ratio
    pub long_short: Vec<(i64, f64)>,
    /// (t, aggressor buy, aggressor sell) in base units, for venues whose candles lack the split
    pub taker: Vec<(i64, f64, f64)>,
    // ---- the core server's recorded series (relay mode, `server_hist`); venues serve none, so direct mode leaves
    // them empty and `agg::history_bars_tf` adds nothing
    /// (minute open, book flow of that minute)
    #[serde(default)]
    pub flow: Vec<(i64, agg::Flow)>,
    /// (minute open, bin, lo, mean resting qty per bin from lo): the book heatmap, native quote
    #[serde(default)]
    pub heat: Vec<(i64, f64, i64, Vec<f32>)>,
    /// (exchange ts, px, qty in base units, buy = a short was liquidated): every liquidation
    #[serde(default)]
    pub liq: Vec<(i64, f64, f64, bool)>,
    /// (ts, predicted hourly funding) as the venue published it, last per minute (the Funding pane's dotted line)
    #[serde(default)]
    pub funding_pred: Vec<(i64, f64)>,
    /// execution algos detected (slicers, icebergs), by detection time
    #[serde(default)]
    pub algo: Vec<algoscan::AlgoHist>,
    /// (minute open, price bin, buy, sell in base units): traded volume per minute and price (A33, the footprint chart)
    #[serde(default)]
    pub fp: Vec<(i64, f64, f64, f64)>,
}

/// subscription; for options only `base` (the underlying) is used
#[derive(Clone, Debug)]
pub struct Sub { pub market: Market, pub base: String, pub quote: String }

pub type Tx = tokio::sync::mpsc::Sender<Msg>;
/// Capacity of every `Tx` channel (`tokio::sync::mpsc::channel(TX_CAP)`): seconds of backlog at full rate, so a full
/// queue means a stalled consumer. `Emit` drops into it with `try_send` and counts the drops (`take_drops`).
/// ponytail: one fixed cap for the app and the server, and a dropped book delta leaves that book stale until the
/// venue's next snapshot (no resync is forced; the drop is counted and the server marks a gap); per-consumer sizes
/// and a resync signal if drops show up outside stalls
pub const TX_CAP: usize = 1 << 16;
/// Kinds a dropped message may have carried that no venue serves again (the server marks them gap_unfillable).
pub const DROP_KINDS: &[&str] = &["trade", "bbo", "book", "liq"];

/// Messages a full `Tx` dropped for one (venue, market) since the last `take_drops`, by receive time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drops { pub ex: Exchange, pub market: Market, pub from: i64, pub to: i64, pub n: u64 }
static DROPS: std::sync::Mutex<Vec<Drops>> = std::sync::Mutex::new(Vec::new());
static DROPS_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_drop(ex: Exchange, market: Market, recv: i64) {
    DROPS_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut d = DROPS.lock().unwrap();
    match d.iter_mut().find(|d| d.ex == ex && d.market == market) {
        Some(d) => (d.from, d.to, d.n) = (d.from.min(recv), d.to.max(recv), d.n + 1),
        None => d.push(Drops { ex, market, from: recv, to: recv, n: 1 }),
    }
}
/// Drains the drops noted since the last call (the server turns each into a `ConnEvent::Gap`).
pub fn take_drops() -> Vec<Drops> { std::mem::take(&mut *DROPS.lock().unwrap()) }
/// Every message dropped by a full `Tx` since start (status bar).
pub fn drops_total() -> u64 { DROPS_TOTAL.load(std::sync::atomic::Ordering::Relaxed) }

pub fn now_ms() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64 }

/// exchanges often encode numbers as strings
pub fn num(v: &serde_json::Value) -> f64 {
    match v { serde_json::Value::String(s) => s.parse().unwrap_or(f64::NAN), v => v.as_f64().unwrap_or(f64::NAN) }
}
pub fn opt_num(v: &serde_json::Value) -> Option<f64> { let x = num(v); x.is_finite().then_some(x) }
/// parses [[px, qty, ...], ...]; object-shaped levels are handled by the caller
pub fn levels(v: &serde_json::Value) -> Vec<(f64, f64)> {
    v.as_array().map(|a| a.iter().map(|l| (num(&l[0]), num(&l[1]))).collect()).unwrap_or_default()
}

/// builds and sends `Msg`; each connector owns one
#[derive(Clone)]
pub struct Emit { pub ex: Exchange, pub market: Market, pub tx: Tx }
impl Emit {
    pub fn send(&self, symbol: &str, ts: i64, ev: Event) { self.push(symbol.into(), ts, ev, None) }
    /// Same as `send` but clones the symbol's Arc instead of allocating. Used by spawn_all connectors.
    pub fn send_arc(&self, symbol: &Arc<str>, ts: i64, ev: Event) { self.push(symbol.clone(), ts, ev, None) }
    /// A trade with its [buyer, seller] wallets (`Msg::by`).
    pub fn send_by(&self, symbol: &Arc<str>, ts: i64, ev: Event, by: Option<Box<[[u8; 20]; 2]>>) { self.push(symbol.clone(), ts, ev, by) }
    fn push(&self, symbol: Arc<str>, ts: i64, ev: Event, by: Option<Box<[[u8; 20]; 2]>>) {
        let recv = ws::recv_ms();
        let m = Msg { ex: self.ex, market: self.market, symbol, ts: if ts > 0 { ts } else { recv }, recv, ev, by };
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(m)) = self.tx.try_send(m) { note_drop(m.ex, m.market, m.recv) }
    }
}

/// One tradable instrument of a venue-market, from `ex::instruments`.
#[derive(Clone, Debug)]
pub struct Instrument {
    /// venue-native; the same Arc is passed to `send_arc` for every Msg
    pub symbol: Arc<str>,
    /// unified (`alias::unified_base`)
    pub base: String,
    pub quote: String,
    /// contracts -> base units (1.0 for spot)
    pub ct_val: f64,
    pub funding_hours: Option<u32>,
    pub listed_ms: Option<i64>,
}

/// A dated (delivery) future's mark, from `ex::futures` (the core server's term structure, A17).
#[derive(Clone, Debug, PartialEq)]
pub struct Dated { pub ex: Exchange, pub base: String, pub symbol: String, pub expiry_ms: i64, pub mark: f64 }

/// Connection state of a spawn_all connector, for coverage rows.
#[derive(Clone, Debug)]
pub enum ConnEvent {
    /// subscriptions sent; coverage of these symbols and kinds starts at `recv`
    Up { name: Arc<str>, symbols: Arc<[Arc<str>]>, kinds: &'static [&'static str], recv: i64 },
    Down { name: Arc<str>, recv: i64 },
    /// records of these kinds for these symbols were dropped between from..=to (try_send failed); never for book deltas
    Gap { name: Arc<str>, symbols: Arc<[Arc<str>]>, kinds: &'static [&'static str], from: i64, to: i64 },
}
pub type ConnTx = tokio::sync::mpsc::UnboundedSender<ConnEvent>;

/// Tier-A symbol set, owned by the caller (the server updates it daily); connectors read it when (re)building a connection.
pub type TierA = Arc<std::sync::RwLock<std::collections::HashSet<Arc<str>>>>;

/// What spawn_all hands back. Dropping it does not stop the tasks (abort them explicitly).
pub struct Handle {
    /// hourly additions; the connector appends them to the last connection with capacity, else opens a new paced one
    pub add: tokio::sync::mpsc::UnboundedSender<Vec<Instrument>>,
    /// removals (the core server's rebalancing, A22): unsubscribed, dropped from their connection's list, the
    /// connection's Up re-announced without them. A connector handles a queued removal before a queued addition, so
    /// remove + add of one symbol re-subscribes it (with the tier A in force then). None: this venue cannot remove yet
    pub remove: Option<tokio::sync::mpsc::UnboundedSender<Vec<Arc<str>>>>,
    pub tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Handle {
    /// No connections (market unsupported, venue not ported yet): additions go nowhere.
    pub fn empty() -> Self { Handle { add: tokio::sync::mpsc::unbounded_channel().0, remove: None, tasks: vec![] } }
}

/// One side of a book as a sorted array with the best level last (A37): bids by ascending price, asks by descending.
/// Updates land near the touch, so an insert or a removal moves a few levels at the end; the touch is the last element
/// and a band toward the touch is a suffix found by binary search. Was a BTreeMap: its nodes and pointer walks were
/// most of the core server's flow and book time (apply_flow, near_edges, range: ~10% of its live thread, 2026-11-04),
/// at about twice the bytes per level.
#[derive(Default, Clone)]
pub(crate) struct BookSide<const BID: bool>(Vec<(f64, f64)>);

impl<const BID: bool> BookSide<BID> {
    /// the sort key: ascending toward the best price
    fn key(p: f64) -> f64 { if BID { p } else { -p } }
    fn find(&self, p: f64) -> Result<usize, usize> { self.0.binary_search_by(|l| Self::key(l.0).total_cmp(&Self::key(p))) }
    /// qty > 0 sets the level, else removes it; the qty it had (0 when absent)
    pub(crate) fn set(&mut self, p: f64, q: f64) -> f64 {
        match self.find(p) {
            Ok(i) => { let was = self.0[i].1; if q > 0.0 { self.0[i].1 = q } else { self.0.remove(i); } was }
            Err(i) => { if q > 0.0 { self.0.insert(i, (p, q)) } 0.0 }
        }
    }
    fn get(&self, p: f64) -> f64 { self.find(p).map_or(0.0, |i| self.0[i].1) }
    pub(crate) fn best(&self) -> Option<(f64, f64)> { self.0.last().copied() }
    /// the level farthest from the touch
    pub(crate) fn deepest(&self) -> Option<f64> { self.0.first().map(|l| l.0) }
    /// the levels at `limit` or better (bids >= limit, asks <= limit), farthest first, the touch last
    pub(crate) fn within(&self, limit: f64) -> &[(f64, f64)] {
        let k = Self::key(limit);
        &self.0[self.0.partition_point(|l| Self::key(l.0).total_cmp(&k).is_lt())..]
    }
    /// a snapshot: these levels (qty > 0) and no others; best first (what venues send) is copied in one pass
    fn replace(&mut self, lv: &[(f64, f64)]) {
        self.0.clear();
        if lv.windows(2).all(|w| Self::key(w[0].0).total_cmp(&Self::key(w[1].0)).is_gt()) {
            self.0.extend(lv.iter().rev().filter(|l| l.1 > 0.0));
        } else {
            for &(p, q) in lv { self.set(p, q); }
        }
    }
}

/// local order book fed by Event::Book
#[derive(Default, Clone)]
pub struct Book { bids: BookSide<true>, asks: BookSide<false> }

impl Book {
    pub fn apply(&mut self, snapshot: bool, bids: &[(f64, f64)], asks: &[(f64, f64)]) {
        if snapshot { self.bids.replace(bids); self.asks.replace(asks); return }
        for &(p, q) in bids { self.bids.set(p, q); }
        for &(p, q) in asks { self.asks.set(p, q); }
    }
    /// Size resting at exactly `px` on one side (0 when absent).
    pub fn qty_at(&self, bid: bool, px: f64) -> f64 { if bid { self.bids.get(px) } else { self.asks.get(px) } }
    pub fn best_bid(&self) -> Option<(f64, f64)> { self.bids.best() }
    pub fn best_ask(&self) -> Option<(f64, f64)> { self.asks.best() }
    pub fn depth(&self) -> (usize, usize) { (self.bids.0.len(), self.asks.0.len()) }
    /// heap bytes held (capacity, not length)
    pub fn mem_bytes(&self) -> usize { (self.bids.0.capacity() + self.asks.0.capacity()) * 16 }
    pub fn bids(&self) -> impl Iterator<Item = (f64, f64)> + '_ { self.bids.0.iter().rev().copied() }
    pub fn asks(&self) -> impl Iterator<Item = (f64, f64)> + '_ { self.asks.0.iter().rev().copied() }
}

/// "2026-10-06T09:44:54.387165186Z" -> unix ms (UTC only); 0 if malformed
pub fn iso_ms(s: &str) -> i64 {
    let n = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) = (n(0, 4), n(5, 7), n(8, 10), n(11, 13), n(14, 16), n(17, 19)) else { return 0 };
    let ms = s.get(19..).and_then(|f| f.strip_prefix('.')).map(|f| {
        let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).chain("000".chars()).take(3).collect();
        digits.parse::<i64>().unwrap_or(0)
    }).unwrap_or(0);
    // days from civil (H. Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    ((days * 24 + hh) * 60 + mm) * 60_000 + ss * 1000 + ms
}

/// Sorts, dedups and forward-fills minutes without trades (o=h=l=c=previous close, vol 0) up to
/// `end` (open time of the current minute), keeping the last `n`. Venues omit empty candles.
pub fn continuous(k: Vec<Kline>, end: i64, n: usize) -> Vec<Kline> { continuous_tf(k, end, n, 1) }

/// `continuous` for `tf`-minute candles: `end` is the open time of the current candle.
pub fn continuous_tf(mut k: Vec<Kline>, end: i64, n: usize, tf: u32) -> Vec<Kline> {
    let step = tf as i64 * 60_000;
    k.sort_by_key(|x| x.t);
    k.dedup_by_key(|x| x.t);
    let flat = |p: Kline| Kline { t: p.t + step, o: p.c, h: p.c, l: p.c, c: p.c, vol: 0.0, buy: p.buy.map(|_| 0.0) };
    let mut out: Vec<Kline> = Vec::with_capacity(n);
    for x in k.into_iter().filter(|x| x.t <= end) {
        while let Some(p) = out.last().copied().filter(|p| p.t + step < x.t) { out.push(flat(p)) }
        out.push(x);
    }
    while let Some(p) = out.last().copied().filter(|p| p.t + step <= end) { out.push(flat(p)) }
    out.drain(..out.len().saturating_sub(n));
    out
}

/// open time of the current minute and of the first of the last `minutes`, in ms
pub fn window(minutes: usize) -> (i64, i64) { window_tf(1, minutes) }

/// open time of the current `tf`-minute candle and of the first of the last `bars` candles, in ms
/// (candles aligned to UTC multiples of `tf`, which is how every venue buckets 1m..4h)
pub fn window_tf(tf: u32, bars: usize) -> (i64, i64) { window_tf_until(tf, bars, None) }

/// `window_tf` ending at the candle containing `end_ms` (None = now): the page before a loaded one.
pub fn window_tf_until(tf: u32, bars: usize, end_ms: Option<i64>) -> (i64, i64) {
    let step = tf as i64 * 60_000;
    let end = end_ms.unwrap_or_else(now_ms) / step * step;
    (end - (bars.max(1) as i64 - 1) * step, end)
}

/// Candles kept per cached timeframe above 1m (1m keeps `agg::BAR_CAP`).
pub const TF_CAP: usize = 5000;
pub fn bar_cap(tf: u32) -> usize { if tf <= 1 { agg::BAR_CAP } else { TF_CAP } }

impl History {
    /// Cache blob: MessagePack (7 days of 1m bars are ~3x smaller than JSON); `decode` also reads the JSON of older versions.
    pub fn encode(&self) -> Option<Vec<u8>> { rmp_serde::to_vec(self).ok() }
    pub fn decode(b: &[u8]) -> Option<History> { rmp_serde::from_slice(b).ok().or_else(|| serde_json::from_slice(b).ok()) }

    /// Recorded open interest (`db::oi_get`, oldest first) fills what the venue's own series lacks:
    /// before its first point, after its last and across holes wider than `gap` ms. The venue's
    /// points always win.
    pub fn fill_oi(&mut self, rec: &[(i64, f64)], gap: i64) {
        let v = &self.oi;
        let add: Vec<_> = rec.iter().copied().filter(|&(t, _)| {
            let i = v.partition_point(|p| p.0 <= t);
            !(i > 0 && (v[i - 1].0 == t || (i < v.len() && v[i].0 - v[i - 1].0 <= gap)))
        }).collect();
        self.oi.extend(add);
        self.oi.sort_by_key(|p| p.0);
    }

    /// `self` (older, e.g. from the local cache) updated with `newer` (a fresh fetch): rows are
    /// merged by time with the newer value winning, then trimmed to the last `bars` candles.
    /// A hole between the two (the venue could not reach back to the cache's tip) leaves `newer` alone.
    pub fn merge(mut self, newer: History, bars: usize, tf: u32) -> History {
        let step = tf as i64 * 60_000;
        if let (Some(a), Some(b)) = (self.klines.last(), newer.klines.first()) { if b.t > a.t + step { return newer; } }
        fn m<T>(a: &mut Vec<T>, b: Vec<T>, t: impl Fn(&T) -> i64) {
            let cut = b.first().map(&t).unwrap_or(i64::MAX);
            a.retain(|x| t(x) < cut);
            a.extend(b);
        }
        m(&mut self.klines, newer.klines, |k| k.t);
        m(&mut self.oi, newer.oi, |x| x.0);
        m(&mut self.funding, newer.funding, |x| x.0);
        m(&mut self.long_short, newer.long_short, |x| x.0);
        m(&mut self.taker, newer.taker, |x| x.0);
        m(&mut self.flow, newer.flow, |x| x.0);
        m(&mut self.heat, newer.heat, |x| x.0);
        m(&mut self.liq, newer.liq, |x| x.0);
        m(&mut self.funding_pred, newer.funding_pred, |x| x.0);
        m(&mut self.algo, newer.algo, |x| x.last);
        self.klines.drain(..self.klines.len().saturating_sub(bars));
        // side series keep one step before the first candle so it starts covered
        let start = self.klines.first().map(|k| k.t - tf as i64 * 60_000 * 8).unwrap_or(i64::MIN);
        let keep = |v: &mut Vec<(i64, f64)>| { let i = v.iter().rposition(|x| x.0 <= start).unwrap_or(0); v.drain(..i); };
        keep(&mut self.oi); keep(&mut self.funding); keep(&mut self.long_short);
        if let Some(i) = self.taker.iter().rposition(|x| x.0 <= start) { self.taker.drain(..i); }
        self.flow.retain(|x| x.0 >= start);
        self.heat.retain(|x| x.0 >= start);
        self.liq.retain(|x| x.0 >= start);
        self.funding_pred.retain(|x| x.0 >= start);
        self.algo.retain(|x| x.last >= start);
        self
    }
}

/// Candle periods the chart offers, in minutes.
pub const TIMEFRAMES: [u32; 5] = [1, 5, 15, 60, 240];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn send_arc_keeps_the_callers_arc() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(TX_CAP);
        let e = Emit { ex: Exchange::Binance, market: Market::Perp, tx };
        let sym: Arc<str> = "BTCUSDT".into();
        e.send_arc(&sym, 0, Event::Forward { px: 1.0 });
        let m = rx.try_recv().unwrap();
        assert!(Arc::ptr_eq(&m.symbol, &sym));
        assert_eq!(m.ts, m.recv);
        e.send("x", 5, Event::Forward { px: 1.0 });
        assert_eq!(rx.try_recv().unwrap().ts, 5);
    }

    #[test]
    fn push_drops_when_full() {
        let (tx, _rx) = tokio::sync::mpsc::channel(2);
        let e = Emit { ex: Exchange::Gate, market: Market::Spot, tx };
        for ts in [1, 2, 3] { e.send("x", ts, Event::Forward { px: 1.0 }) }
        let d: Vec<Drops> = take_drops().into_iter().filter(|d| d.ex == Exchange::Gate).collect();
        assert_eq!(d.len(), 1);
        assert!(d[0].n == 1 && d[0].from == d[0].to && d[0].market == Market::Spot && drops_total() >= 1);
        assert!(take_drops().iter().all(|d| d.ex != Exchange::Gate));
    }

    #[test]
    fn continuous_fills_gaps_and_tail() {
        let k = |t: i64, c: f64| Kline { t: t * 60_000, o: c, h: c, l: c, c, vol: 1.0, buy: None };
        let out = continuous(vec![k(3, 3.0), k(1, 1.0), k(1, 1.0)], 5 * 60_000, 4);
        assert_eq!(out.iter().map(|x| (x.t / 60_000, x.c, x.vol)).collect::<Vec<_>>(),
            vec![(2, 1.0, 0.0), (3, 3.0, 1.0), (4, 3.0, 0.0), (5, 3.0, 0.0)]);
        let h = |t: i64| Kline { t: t * 3_600_000, o: 1.0, h: 1.0, l: 1.0, c: 1.0, vol: 1.0, buy: None };
        let out = continuous_tf(vec![h(1), h(4)], 5 * 3_600_000, 10, 60);
        assert_eq!(out.iter().map(|x| x.t / 3_600_000).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
    }
    #[test]
    fn iso_ms_parses_utc() {
        assert_eq!(iso_ms("1970-01-01T00:00:00Z"), 0);
        assert_eq!(iso_ms("2026-10-06T09:44:54.387165186Z"), 1791279894387);
        assert_eq!(iso_ms("2024-02-29T23:59:59.5Z"), 1709251199500);
        assert_eq!(iso_ms("garbage"), 0);
    }
    #[test]
    fn history_merge_prefers_newer_and_trims() {
        let k = |i: i64, c: f64| Kline { t: i * 60_000, o: c, h: c, l: c, c, vol: 1.0, buy: None };
        let old = History { klines: (0..5).map(|i| k(i, 1.0)).collect(), oi: vec![(0, 1.0), (3 * 60_000, 3.0)], ..Default::default() };
        let new = History { klines: (4..7).map(|i| k(i, 2.0)).collect(), oi: vec![(4 * 60_000, 4.0)], ..Default::default() };
        let h = old.merge(new, 5, 1);
        assert_eq!(h.klines.iter().map(|x| (x.t / 60_000, x.c)).collect::<Vec<_>>(), vec![(2, 1.0), (3, 1.0), (4, 2.0), (5, 2.0), (6, 2.0)]);
        assert_eq!(h.oi.last(), Some(&(4 * 60_000, 4.0)));
    }

    #[test]
    fn history_merge_keeps_old_rows_under_a_larger_cap_and_drops_a_stale_cache() {
        let k = |i: i64, c: f64| Kline { t: i * 60_000, o: c, h: c, l: c, c, vol: 1.0, buy: None };
        let old = History { klines: (0..5).map(|i| k(i, 1.0)).collect(), ..Default::default() };
        let new = History { klines: (4..7).map(|i| k(i, 2.0)).collect(), ..Default::default() };
        // the cap exceeds both inputs: nothing is trimmed, the overlap takes the newer value
        let h = old.clone().merge(new.clone(), 100, 1);
        assert_eq!(h.klines.iter().map(|x| (x.t / 60_000, x.c)).collect::<Vec<_>>(), vec![(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0), (4, 2.0), (5, 2.0), (6, 2.0)]);
        // a hole between the cache tip and the fetch (the venue could not reach back): the fetch stands alone
        let far = History { klines: (9..12).map(|i| k(i, 3.0)).collect(), ..Default::default() };
        assert_eq!(old.clone().merge(far, 100, 1).klines.iter().map(|x| x.t / 60_000).collect::<Vec<_>>(), vec![9, 10, 11]);
        // adjacent (no overlap, no hole) still merges
        let next = History { klines: (5..8).map(|i| k(i, 3.0)).collect(), ..Default::default() };
        assert_eq!(old.merge(next, 100, 1).klines.len(), 8);
    }

    #[test]
    fn recorded_oi_fills_gaps_and_never_overrides_the_venue() {
        const M: i64 = 60_000;
        let rec: Vec<_> = [(0, 9.0), (5, 9.0), (10, 9.0), (15, 9.0), (30, 7.0), (35, 7.0), (55, 7.0), (60, 9.0), (70, 8.0), (75, 8.0)].iter().map(|&(m, x)| (m * M, x)).collect();
        // the venue serves 10..20 and 60..65, a 40 minute hole between; gaps over 15 minutes are holes
        let venue = vec![(10 * M, 1.0), (15 * M, 2.0), (20 * M, 3.0), (60 * M, 4.0), (65 * M, 5.0)];
        let mut h = History { oi: venue.clone(), ..Default::default() };
        h.fill_oi(&rec, 15 * M);
        assert_eq!(h.oi.iter().map(|&(t, x)| (t / M, x)).collect::<Vec<_>>(),
            vec![(0, 9.0), (5, 9.0), (10, 1.0), (15, 2.0), (20, 3.0), (30, 7.0), (35, 7.0), (55, 7.0), (60, 4.0), (65, 5.0), (70, 8.0), (75, 8.0)]);
        // a venue with no OI history gets the whole recording; no recording changes nothing
        let mut none = History::default();
        none.fill_oi(&rec, 15 * M);
        assert_eq!(none.oi, rec);
        let mut same = History { oi: venue.clone(), ..Default::default() };
        same.fill_oi(&[], 15 * M);
        assert_eq!(same.oi, venue);
    }

    #[test]
    fn window_tf_until_aligns_end() {
        // 2026-01-01T10:07:30Z; a 15m window ending in the candle containing it
        let t = 1_767_262_050_000;
        let (start, end) = window_tf_until(15, 4, Some(t));
        assert_eq!(end % 900_000, 0);
        assert!(end <= t && t < end + 900_000);
        assert_eq!(end - start, 3 * 900_000);
        let (s, e) = window_tf(15, 4);
        assert_eq!((e - s, e % 900_000), (3 * 900_000, 0));
        assert_eq!(bar_cap(1), agg::BAR_CAP);
        assert_eq!(bar_cap(60), TF_CAP);
    }

    #[test]
    fn history_blob_is_msgpack_and_reads_old_json() {
        let k = |i: i64| Kline { t: 1_767_262_000_000 + i * 60_000, o: 67123.456789, h: 67200.123456, l: 67001.987654, c: 67150.314159, vol: 31.271828, buy: (i % 2 == 0).then_some(12.345678) };
        let h = History { klines: (0..50).map(k).collect(), oi: vec![(0, 5.0)], funding: vec![(0, 1e-5)], long_short: vec![(0, 1.2)], taker: vec![(0, 1.0, 2.0)], ..Default::default() };
        let b = h.encode().unwrap();
        let json = serde_json::to_vec(&h).unwrap();
        assert!(b.len() * 3 < json.len() * 2, "{} vs {}", b.len(), json.len());
        for blob in [&b, &json] {
            let back = History::decode(blob).unwrap();
            assert_eq!((back.klines.len(), back.klines[3].buy, back.oi, back.taker), (50, None, vec![(0, 5.0)], vec![(0, 1.0, 2.0)]));
        }
        assert!(History::decode(b"garbage").is_none());
    }

    #[test]
    fn book_snapshot_then_delta() {
        let mut b = Book::default();
        b.apply(true, &[(100.0, 1.0), (99.0, 2.0)], &[(101.0, 1.0)]);
        b.apply(false, &[(100.0, 0.0), (99.5, 3.0)], &[(100.5, 1.0)]);
        assert_eq!(b.best_bid(), Some((99.5, 3.0)));
        assert_eq!(b.best_ask(), Some((100.5, 1.0)));
        b.apply(true, &[(1.0, 1.0)], &[]);
        assert_eq!(b.depth(), (1, 0));
    }

    /// A37: the sorted sides read as the tree did: unsorted snapshots, a repeated price (the last wins), zero sizes,
    /// removals, exact-price lookups, `within` bounds inclusive on both sides
    #[test]
    fn book_sides_sorted_best_last() {
        let mut b = Book::default();
        b.apply(true, &[(99.0, 2.0), (100.0, 1.0), (98.0, 0.0), (99.0, 5.0)], &[(103.0, 1.0), (101.0, 4.0), (102.0, 2.0)]);
        assert_eq!(b.bids().collect::<Vec<_>>(), [(100.0, 1.0), (99.0, 5.0)]);
        assert_eq!(b.asks().collect::<Vec<_>>(), [(101.0, 4.0), (102.0, 2.0), (103.0, 1.0)]);
        b.apply(true, &[(100.0, 1.0), (99.0, 2.0), (97.0, 3.0)], &[(101.0, 1.0), (104.0, 2.0)]); // best first: one pass
        assert_eq!(b.bids().collect::<Vec<_>>(), [(100.0, 1.0), (99.0, 2.0), (97.0, 3.0)]);
        b.apply(false, &[(99.0, 0.0), (98.0, 7.0), (50.0, 0.0)], &[(101.0, 0.0), (100.5, 9.0)]);
        assert_eq!(b.bids().collect::<Vec<_>>(), [(100.0, 1.0), (98.0, 7.0), (97.0, 3.0)]);
        assert_eq!(b.asks().collect::<Vec<_>>(), [(100.5, 9.0), (104.0, 2.0)]);
        assert_eq!((b.qty_at(true, 98.0), b.qty_at(true, 99.0), b.qty_at(false, 104.0)), (7.0, 0.0, 2.0));
        assert_eq!((b.bids.deepest(), b.asks.deepest()), (Some(97.0), Some(104.0)));
        assert_eq!(b.bids.within(98.0), &[(98.0, 7.0), (100.0, 1.0)]);
        assert_eq!(b.asks.within(104.0), &[(104.0, 2.0), (100.5, 9.0)]);
        assert!(b.bids.within(100.5).is_empty() && b.asks.within(100.0).is_empty());
        assert_eq!(b.bids.set(100.0, 0.0), 1.0);
        assert_eq!(b.best_bid(), Some((98.0, 7.0)));
    }
}
