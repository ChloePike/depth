//! One module per exchange; each exposes `spawn(sub, tx)` (one base) and `instruments` / `spawn_all` (full market).
pub mod binance;
pub mod bitfinex;
pub mod bitget;
pub mod bitstamp;
pub mod bybit;
pub mod coinbase;
pub mod deribit;
pub mod gate;
pub mod hyperliquid;
pub mod kraken;
pub mod lighter;
pub mod mexc;
pub mod okx;

use crate::{ConnEvent, ConnTx, Dated, Exchange, Handle, History, Instrument, Market, Sub, TierA, Tx};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Frames a typed parser could not read (a venue changed its format): one error line a minute per counter, with the
/// count since the last line and the latest failure, so a format change is loud but cannot flood the log.
#[derive(Default)]
pub struct Odd { n: std::sync::atomic::AtomicU64, at: std::sync::atomic::AtomicI64 }

impl Odd {
    pub const fn new() -> Odd { Odd { n: std::sync::atomic::AtomicU64::new(0), at: std::sync::atomic::AtomicI64::new(0) } }
    pub fn log(&self, label: impl std::fmt::Display, what: std::fmt::Arguments) {
        use std::sync::atomic::Ordering::Relaxed;
        let n = self.n.fetch_add(1, Relaxed) + 1;
        let (now, at) = (crate::now_ms(), self.at.load(Relaxed));
        if now - at >= 60_000 && self.at.compare_exchange(at, now, Relaxed, Relaxed).is_ok() {
            self.n.store(0, Relaxed);
            eprintln!("[{label}] error: {n} frame(s) not parsed in the last minute, latest: {what}");
        }
    }
}

/// The first `n` chars of a frame for a log line
pub fn head(t: &str, n: usize) -> &str { t.char_indices().nth(n).map_or(t, |(i, _)| &t[..i]) }

/// A31: on the full-market path bbo comes from the book the venue already streams, not from a top-of-book channel (those
/// were ~40% of the collector's inbound messages). The last top emitted per symbol: `update` returns the Bbo to emit when
/// the top (best bid / ask with sizes) differs from the last one and is sane (both sides, bid < ask), else None.
#[derive(Default)]
pub(crate) struct Top(Option<[f64; 4]>);

impl Top {
    pub fn update(&mut self, bid: Option<(f64, f64)>, ask: Option<(f64, f64)>) -> Option<crate::Event> {
        let (b, a) = (bid?, ask?);
        if !(b.0 < a.0 && b.1 > 0.0 && a.1 > 0.0) { return None }
        let t = [b.0, b.1, a.0, a.1];
        if self.0 == Some(t) { return None }
        self.0 = Some(t);
        Some(crate::Event::Bbo { bid: b.0, bid_qty: b.1, ask: a.0, ask_qty: a.1 })
    }
    /// the top of a snapshot book: its first level per side
    pub fn of(&mut self, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Option<crate::Event> { self.update(bids.first().copied(), asks.first().copied()) }
}

/// A diff book's levels (`crate::Book`) beside its top, so a delta that empties or resizes the best level yields the new top.
#[derive(Default)]
pub(crate) struct L2 { book: crate::Book, pub top: Top }

impl L2 {
    pub fn apply(&mut self, snapshot: bool, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Option<crate::Event> {
        self.book.apply(snapshot, bids, asks);
        self.top.update(self.book.best_bid(), self.book.best_ask())
    }
}

#[cfg(test)]
#[test]
fn top_skips_unchanged_crossed_and_one_sided() {
    let mut l2 = L2::default();
    assert!(l2.apply(true, &[(100.0, 1.0)], &[]).is_none(), "one side");
    assert!(matches!(l2.apply(false, &[], &[(101.0, 2.0)]), Some(crate::Event::Bbo { bid: 100.0, bid_qty: 1.0, ask: 101.0, ask_qty: 2.0 })));
    assert!(l2.apply(false, &[(99.0, 5.0)], &[]).is_none(), "below the top: unchanged");
    assert!(matches!(l2.apply(false, &[(100.0, 0.0)], &[]), Some(crate::Event::Bbo { bid: 99.0, bid_qty: 5.0, .. })), "best bid removed");
    assert!(matches!(l2.apply(false, &[], &[(101.0, 3.0)]), Some(crate::Event::Bbo { ask_qty: 3.0, .. })), "qty only");
    assert!(l2.apply(false, &[(101.0, 1.0)], &[]).is_none(), "crossed: held back");
    assert!(matches!(l2.apply(true, &[(100.0, 1.0)], &[(100.5, 1.0)]), Some(crate::Event::Bbo { bid: 100.0, ask: 100.5, .. })), "snapshot replaces");
    assert!(Top::default().of(&[], &[]).is_none());
}

/// `sub` in the venue's own naming (`crate::alias`: XAU is "xyz:GOLD" on Hyperliquid); None when
/// the venue's same-name market is a different asset, so the venue is left out.
pub fn venue_sub(ex: Exchange, sub: &Sub) -> Option<Sub> {
    crate::alias::venue_base(ex, sub.market, &sub.base).map(|base| Sub { base, ..sub.clone() })
}

/// Starts all tasks needed to stream `sub` from `ex`. Empty if the market is unsupported there.
pub fn spawn(ex: Exchange, sub: &Sub, tx: Tx) -> Vec<JoinHandle<()>> {
    let Some(sub) = &venue_sub(ex, sub) else { return vec![] };
    match ex {
        Exchange::Binance => binance::spawn(sub, tx),
        Exchange::Bybit => bybit::spawn(sub, tx),
        Exchange::Bitget => bitget::spawn(sub, tx),
        Exchange::Okx => okx::spawn(sub, tx),
        Exchange::Mexc => mexc::spawn(sub, tx),
        Exchange::Coinbase => coinbase::spawn(sub, tx),
        Exchange::Kraken => kraken::spawn(sub, tx),
        Exchange::Gate => gate::spawn(sub, tx),
        Exchange::Hyperliquid => hyperliquid::spawn(sub, tx),
        Exchange::Lighter => lighter::spawn(sub, tx),
        Exchange::Deribit => deribit::spawn(sub, tx),
        Exchange::Bitfinex => bitfinex::spawn(sub, tx),
        Exchange::Bitstamp => bitstamp::spawn(sub, tx),
    }
}

/// The option chain of one base for the core server's per-minute stats (iv30 / rr25, surface, block prints): what
/// `spawn(Market::Option)` streams minus every per-instrument quote. Greeks / IV / forward come from the venue's
/// whole-chain source (OKX `opt-summary` per family; Bybit's all-options REST tickers every `bybit::OPTION_POLL`), trades
/// and OptionInfo as before; no Mark / Bbo (the stats never read them). Per-instrument pushes were 99% of the option
/// messages (OKX mark-price + tickers 2,900/s, Bybit tickers 2,200/s for three bases, 2026-11-03). Other venues: `spawn`.
pub fn spawn_option_stats(ex: Exchange, base: &str, tx: Tx) -> Vec<JoinHandle<()>> {
    match ex {
        Exchange::Okx => okx::option_stats(base, tx),
        Exchange::Bybit => bybit::option_stats(base, tx),
        _ => spawn(ex, &Sub { market: Market::Option, base: base.into(), quote: "USDT".into() }, tx),
    }
}

/// 24 h turnover (quote units) and last price per venue symbol, from one all-ticker request through the governor
/// (the core server's universe filter, A22). Empty for a venue without one here: no filter there.
pub async fn turnover(ex: Exchange, market: Market) -> anyhow::Result<std::collections::HashMap<String, (f64, f64)>> {
    use serde_json::Value;
    let num = |v: &Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()).unwrap_or(0.0);
    let rows = |list: &Value, sym: &str, vol: &str, last: &str| -> Vec<(String, (f64, f64))> {
        list.as_array().into_iter().flatten().filter_map(|t| Some((t[sym].as_str()?.to_string(), (num(&t[vol]), num(&t[last]))))).collect()
    };
    Ok(match (ex, market) {
        (Exchange::Binance, Market::Perp) => { let v = crate::ws::get_json_w("https://fapi.binance.com/fapi/v1/ticker/24hr", 40).await?; rows(&v, "symbol", "quoteVolume", "lastPrice") }
        (Exchange::Binance, Market::Spot) => { let v = crate::ws::get_json_w("https://api.binance.com/api/v3/ticker/24hr", 80).await?; rows(&v, "symbol", "quoteVolume", "lastPrice") }
        (Exchange::Bybit, Market::Perp | Market::Spot) => {
            let cat = if market == Market::Perp { "linear" } else { "spot" };
            let v = crate::ws::get_json_w(&format!("https://api.bybit.com/v5/market/tickers?category={cat}"), 1).await?;
            rows(&v["result"]["list"], "symbol", "turnover24h", "lastPrice")
        }
        (Exchange::Okx, Market::Perp | Market::Spot) => {
            let ty = if market == Market::Perp { "SWAP" } else { "SPOT" };
            let v = crate::ws::get_json_w(&format!("https://www.okx.com/api/v5/market/tickers?instType={ty}"), 1).await?;
            let mut r = rows(&v["data"], "instId", "volCcy24h", "last");
            // a swap's volCcy24h is in base units: to quote units at the last price
            if market == Market::Perp { for x in &mut r { x.1.0 *= x.1.1 } }
            r
        }
        (Exchange::Bitget, Market::Perp) => { let v = crate::ws::get_json_w("https://api.bitget.com/api/v2/mix/market/tickers?productType=USDT-FUTURES", 1).await?; rows(&v["data"], "symbol", "quoteVolume", "lastPr") }
        (Exchange::Bitget, Market::Spot) => { let v = crate::ws::get_json_w("https://api.bitget.com/api/v2/spot/market/tickers", 1).await?; rows(&v["data"], "symbol", "quoteVolume", "lastPr") }
        (Exchange::Hyperliquid, Market::Perp | Market::Spot) => return hyperliquid::turnover(market).await,
        // one row per market, perps and spot pairs ("ETH/USDC") under distinct symbols
        (Exchange::Lighter, Market::Perp) => { let v = crate::ws::get_json_w("https://mainnet.zklighter.elliot.ai/api/v1/orderBookDetails", 1).await?; rows(&v["order_book_details"], "symbol", "daily_quote_token_volume", "last_trade_price") }
        _ => vec![],
    }.into_iter().collect())
}

/// Every tradable instrument of (ex, market), via the venue's instrument endpoint. Empty where not ported yet.
pub async fn instruments(ex: Exchange, market: Market) -> anyhow::Result<Vec<Instrument>> {
    match ex {
        Exchange::Binance => binance::instruments(market).await,
        Exchange::Bybit => bybit::instruments(market).await,
        Exchange::Bitget => bitget::instruments(market).await,
        Exchange::Okx => okx::instruments(market).await,
        Exchange::Mexc => mexc::instruments(market).await,
        Exchange::Coinbase => coinbase::instruments(market).await,
        Exchange::Kraken => kraken::instruments(market).await,
        Exchange::Gate => gate::instruments(market).await,
        Exchange::Hyperliquid => hyperliquid::instruments(market).await,
        Exchange::Lighter => lighter::instruments(market).await,
        Exchange::Deribit => deribit::instruments(market).await,
        Exchange::Bitfinex => bitfinex::instruments(market).await,
        Exchange::Bitstamp => bitstamp::instruments(market).await,
    }
}

/// `T1_ALL_LIMIT=<n>`: the universe capped to its first n instruments (development runs), else as is.
pub fn all_limit(mut universe: Vec<Instrument>) -> Vec<Instrument> {
    if let Some(n) = std::env::var("T1_ALL_LIMIT").ok().and_then(|s| s.parse().ok()) { universe.truncate(n) }
    universe
}

/// Streams the whole universe of (ex, market) on batch streams / multiplexed connections; empty Handle if unsupported.
/// Every Msg is sent with `Emit::send_arc(&instrument.symbol, ..)`; every connection reports Up/Down/Gap on `conn_tx`.
/// The universe is capped by `all_limit`.
pub fn spawn_all(ex: Exchange, market: Market, universe: Vec<Instrument>, tier_a: TierA, tx: Tx, conn_tx: ConnTx) -> Handle {
    let universe = all_limit(universe);
    match ex {
        Exchange::Binance => binance::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Bybit => bybit::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Bitget => bitget::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Okx => okx::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Mexc => mexc::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Coinbase => coinbase::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Kraken => kraken::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Gate => gate::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Hyperliquid => hyperliquid::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Lighter => lighter::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Deribit => deribit::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Bitfinex => bitfinex::spawn_all(market, universe, tier_a, tx, conn_tx),
        Exchange::Bitstamp => bitstamp::spawn_all(market, universe, tier_a, tx, conn_tx),
    }
}

/// Which of a connection's symbols also carry order counts (A17: tier A); see `conn_events`.
pub(crate) type CountsOf = Arc<dyn Fn(&Arc<str>) -> bool + Send + Sync>;

/// A connection's Up / Down, plus the same for its `counts` subset as "<name> counts" with kind "counts": kinds are
/// per Up and the server closes coverage rows by name, so the subset needs a name of its own.
pub(crate) fn conn_events(name: &Arc<str>, up: bool, symbols: Arc<[Arc<str>]>, kinds: &'static [&'static str], counts: Option<&CountsOf>) -> Vec<ConnEvent> {
    let (recv, sub): (_, Option<Arc<str>>) = (crate::now_ms(), counts.map(|_| format!("{name} counts").into()));
    if !up { return std::iter::once(name.clone()).chain(sub).map(|name| ConnEvent::Down { name, recv }).collect() }
    let mut out = vec![];
    if let (Some(f), Some(n)) = (counts, sub) {
        let c: Arc<[Arc<str>]> = symbols.iter().filter(|s| f(s)).cloned().collect();
        if !c.is_empty() { out.push(ConnEvent::Up { name: n, symbols: c, kinds: &["counts"], recv }) }
    }
    out.insert(0, ConnEvent::Up { name: name.clone(), symbols, kinds, recv });
    out
}

#[cfg(test)]
#[test]
fn conn_events_name_the_counts_subset() {
    let f: CountsOf = Arc::new(|s| &**s == "B");
    let syms: Arc<[Arc<str>]> = ["A", "B"].iter().map(|s| Arc::from(*s)).collect();
    let ev = conn_events(&"okx perp 0".into(), true, syms.clone(), &["trade"], Some(&f));
    let [ConnEvent::Up { name: a, symbols: s0, .. }, ConnEvent::Up { name: b, symbols: s1, kinds, .. }] = &ev[..] else { panic!("{ev:?}") };
    assert_eq!((&**a, s0.len(), &**b, &s1[..], *kinds), ("okx perp 0", 2, "okx perp 0 counts", &[Arc::from("B")][..], &["counts"][..]));
    assert_eq!(conn_events(&"x".into(), false, syms.clone(), &["trade"], Some(&f)).len(), 2);
    assert_eq!(conn_events(&"x".into(), true, syms, &["trade"], None).len(), 1);
}

/// Recent REST history (about `minutes` one-minute bars) for seeding the chart.
pub async fn history(ex: Exchange, sub: &Sub, minutes: usize) -> anyhow::Result<History> {
    let Some(sub) = &venue_sub(ex, sub) else { return Ok(History::default()) };
    match ex {
        Exchange::Binance => binance::history(sub, minutes).await,
        Exchange::Bybit => bybit::history(sub, minutes).await,
        Exchange::Bitget => bitget::history(sub, minutes).await,
        Exchange::Okx => okx::history(sub, minutes).await,
        Exchange::Mexc => mexc::history(sub, minutes).await,
        Exchange::Coinbase => coinbase::history(sub, minutes).await,
        Exchange::Kraken => kraken::history(sub, minutes).await,
        Exchange::Gate => gate::history(sub, minutes).await,
        Exchange::Hyperliquid => hyperliquid::history(sub, minutes).await,
        Exchange::Lighter => lighter::history(sub, minutes).await,
        Exchange::Deribit => deribit::history(sub, minutes).await,
        Exchange::Bitfinex => bitfinex::history(sub, minutes).await,
        Exchange::Bitstamp => bitstamp::history(sub, minutes).await,
    }
}

/// Recent REST history at `tf`-minute resolution (`bars` candles), for chart timeframes above 1m.
/// OI / long-short / taker series use the venue's closest period not finer than needed.
pub async fn history_tf(ex: Exchange, sub: &Sub, tf: u32, bars: usize) -> anyhow::Result<History> { history_until(ex, sub, tf, bars, None).await }

/// `history_tf` for the `bars` candles ending at the one containing `until` ms (None = now): the page
/// before data already loaded. A venue that cannot reach that far back returns less, or nothing.
pub async fn history_until(ex: Exchange, sub: &Sub, tf: u32, bars: usize, until: Option<i64>) -> anyhow::Result<History> {
    let Some(sub) = &venue_sub(ex, sub) else { return Ok(History::default()) };
    match ex {
        Exchange::Binance => binance::history_until(sub, tf, bars, until).await,
        Exchange::Bybit => bybit::history_until(sub, tf, bars, until).await,
        Exchange::Bitget => bitget::history_until(sub, tf, bars, until).await,
        Exchange::Okx => okx::history_until(sub, tf, bars, until).await,
        Exchange::Mexc => mexc::history_until(sub, tf, bars, until).await,
        Exchange::Coinbase => coinbase::history_until(sub, tf, bars, until).await,
        Exchange::Kraken => kraken::history_until(sub, tf, bars, until).await,
        Exchange::Gate => gate::history_until(sub, tf, bars, until).await,
        Exchange::Hyperliquid => hyperliquid::history_until(sub, tf, bars, until).await,
        Exchange::Lighter => lighter::history_until(sub, tf, bars, until).await,
        Exchange::Deribit => deribit::history_until(sub, tf, bars, until).await,
        Exchange::Bitfinex => bitfinex::history_until(sub, tf, bars, until).await,
        Exchange::Bitstamp => bitstamp::history_until(sub, tf, bars, until).await,
    }
}

/// Every dated future of `ex` with its mark, all bases in one call (Binance / Bybit / OKX USDT and USD; Deribit BTC and
/// ETH); empty where the venue lists none or is not ported. Under the host's REST meter.
pub async fn futures(ex: Exchange) -> anyhow::Result<Vec<Dated>> {
    match ex {
        Exchange::Binance => binance::futures().await,
        Exchange::Bybit => bybit::futures().await,
        Exchange::Okx => okx::futures().await,
        Exchange::Deribit => deribit::futures().await,
        _ => Ok(vec![]),
    }
}

/// "261225" (YYMMDD) -> that day's 08:00 UTC, the delivery time of Binance / OKX / Deribit quarterlies.
pub(crate) fn yymmdd_0800(s: &str) -> Option<i64> {
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_digit()) { return None }
    let t = crate::iso_ms(&format!("20{}-{}-{}T08:00:00Z", &s[0..2], &s[2..4], &s[4..6]));
    (t > 0).then_some(t)
}
