//! Aggregation above the connectors: per-venue state, cross-venue metrics (CVD, basis,
//! OI sum, OI-weighted funding, liquidations), minute bars for chart overlays, book heatmap
//! samples and option chains with forwards.
//!
//! One `Agg` per base asset (e.g. BTC). Feed it every `Msg` for that asset via `on`, and call
//! `sample_heatmap` about once a second.
use crate::*;
use std::collections::{BTreeMap, HashMap, VecDeque};

pub const BAR_MS: i64 = 60_000;
/// minutes of venue volume used to weight the composite price
const INDEX_MIN: i64 = 60;
/// a venue whose book/BBO is this far behind the freshest venue of its market is left out of
/// cross-venue prices and books (a dead socket keeps its last book until the reconnect)
const STALE_MS: i64 = 10_000;
/// live updates kept per venue while its history loads
const PENDING_CAP: usize = 200_000;
/// 7 days of minute bars per series
pub const BAR_CAP: usize = 7 * 24 * 60;
/// 2 hours of one-second heatmap columns
const HEAT_CAP: usize = 2 * 3600;
/// heatmap / aggregated book range around mid
const HEAT_RANGE: f64 = 0.02;

#[derive(Default)]
pub struct Venue {
    pub symbol: Option<Arc<str>>,
    pub book: Book,
    /// bid, bid_qty, ask, ask_qty
    pub bbo: Option<[f64; 4]>,
    pub last: Option<f64>,
    pub mark: Option<f64>,
    /// receive time of `mark` (ms): a venue whose mark stopped (a dropped socket, a source switch) must not hold an
    /// aggregate at its old value
    pub mark_at: i64,
    pub index: Option<f64>,
    /// predicted hourly rate for the next settlement (live)
    pub funding_h: Option<f64>,
    /// last settled hourly rate (history, then the prediction in force when a settlement passes)
    pub funding_settled: Option<f64>,
    pub next_funding_ms: Option<i64>,
    /// base units
    pub oi: Option<f64>,
    pub ls: HashMap<LsKind, f64>,
    pub borrow_apr: HashMap<String, f64>,
    /// cumulative aggressor buy - sell volume since start, base units
    pub cvd: f64,
    /// cumulative liquidated (longs, shorts), base units
    pub liq: (f64, f64),
    pub ts: i64,
    /// local receive time of the last book/BBO update
    pub fresh: i64,
}

impl Venue {
    pub fn mid(&self) -> Option<f64> {
        if let Some([b, _, a, _]) = self.bbo { if b > 0.0 && a > 0.0 { return Some((b + a) / 2.0); } }
        match (self.book.best_bid(), self.book.best_ask()) {
            (Some(b), Some(a)) => Some((b.0 + a.0) / 2.0),
            _ => self.last,
        }
    }
    /// Mid of the depth book itself (None when a side is empty or the book is crossed).
    /// Aligning a book must use this, not `mid()`: the BBO stream runs ahead of depth snapshots,
    /// and shifting snapshot levels by a newer BBO mid makes the merged book cross.
    pub fn book_mid(&self) -> Option<f64> {
        let (b, a) = (self.book.best_bid()?.0, self.book.best_ask()?.0);
        (b > 0.0 && a > b).then_some((b + a) / 2.0)
    }
    pub fn price(&self) -> Option<f64> { self.mark.or_else(|| self.mid()) }
    pub fn oi_usd(&self) -> Option<f64> { Some(self.oi? * self.price()?) }
}

/// One minute of chart data. State fields (cvd, oi, funding, basis, ls) carry forward into
/// bars that have no new update; flow fields (volumes, liquidations) start at zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bar {
    pub t: i64,
    pub o: f64, pub h: f64, pub l: f64, pub c: f64,
    /// total base volume; buy/sell hold the aggressor split when known (live trades always,
    /// history only where the venue publishes it), so buy + sell may be less than vol
    pub vol: f64,
    pub buy: f64, pub sell: f64,
    pub cvd: f64,
    pub oi: Option<f64>,
    /// predicted hourly funding (live; venues publish no prediction history, the core server's recording does)
    pub funding_h: Option<f64>,
    /// settled hourly funding, a step line from history onward
    pub funding_settled: Option<f64>,
    pub basis_bps: Option<f64>,
    pub liq_long: f64, pub liq_short: f64,
    pub ls: Option<f64>,
    /// order flow inferred from book updates (base units, see `book_flow`): live, and in relay mode the core
    /// server's recording of past minutes (`History.flow`, `Event::Flow`)
    pub flow: Flow,
}

/// Liquidity added and removed within FLOW_BAND of mid, and the top-of-book order-flow imbalance
/// (Cont, Kukanov & Stoikov 2014: bid growth / ask shrink positive), all in base units.
/// L2 only shows each price level's total, so adds / removals are net per level and update: an
/// order placed and pulled between two snapshots is invisible. Removals include fills; see
/// `Bar::book_net` for cancels.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Flow { pub add_bid: f64, pub add_ask: f64, pub rm_bid: f64, pub rm_ask: f64, pub ofi: f64 }

impl std::ops::AddAssign for Flow {
    fn add_assign(&mut self, o: Flow) { self.add_bid += o.add_bid; self.add_ask += o.add_ask; self.rm_bid += o.rm_bid; self.rm_ask += o.rm_ask; self.ofi += o.ofi; }
}

impl std::ops::Sub for Flow {
    type Output = Flow;
    fn sub(self, o: Flow) -> Flow { Flow { add_bid: self.add_bid - o.add_bid, add_ask: self.add_ask - o.add_ask, rm_bid: self.rm_bid - o.rm_bid, rm_ask: self.rm_ask - o.rm_ask, ofi: self.ofi - o.ofi } }
}

impl Bar {
    /// Net resting liquidity gained per side over the bar, (bid, ask): adds minus cancels, where
    /// cancels are removals not explained by taker flow (sells fill bids, buys fill asks). Done per
    /// bar, not per update: trade and depth messages come on separate streams in either order.
    /// ponytail: taker volume of a venue whose updates were skipped as resets is still subtracted.
    pub fn book_net(&self) -> (f64, f64) {
        let f = &self.flow;
        (f.add_bid - (f.rm_bid - self.sell).max(0.0), f.add_ask - (f.rm_ask - self.buy).max(0.0))
    }
}

/// Band around mid in which book changes count as flow: deep levels churn with quote refreshes
/// that say nothing about intent near the price.
const FLOW_BAND: f64 = 0.0025;

/// Levels of one side within [lo, hi], in the side's order (bids down, asks up).
fn band(levels: impl Iterator<Item = (f64, f64)>, lo: f64, hi: f64) -> Vec<(f64, f64)> {
    levels.skip_while(|(p, _)| *p < lo || *p > hi).take_while(|(p, _)| *p >= lo && *p <= hi).collect()
}

/// One book's levels, each side best first (bids down, asks up): the previous state `apply_flow` keeps, or a whole
/// book for `book_flow`.
struct Levels { bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)> }

impl Levels {
    fn all(b: &Book) -> Levels { Levels { bids: b.bids().collect(), asks: b.asks().collect() } }
    /// The part of `b` within `band` of its mid: what the flow needs from the previous state, in two Vecs instead of
    /// a cloned BTreeMap per update (perf: that clone was the shard's largest allocator user).
    fn near(b: &Book, band: f64) -> Levels {
        let (Some((bb, _)), Some((ba, _))) = (b.best_bid(), b.best_ask()) else { return Levels { bids: vec![], asks: vec![] } };
        let mid = (bb + ba) / 2.0;
        Levels { bids: b.bids().take_while(|l| l.0 >= mid * (1.0 - band)).collect(), asks: b.asks().take_while(|l| l.0 <= mid * (1.0 + band)).collect() }
    }
}

/// The run of a side (best first) within [lo, hi]
fn band_of(v: &[(f64, f64)], lo: f64, hi: f64) -> &[(f64, f64)] {
    let inside = |p: f64| p >= lo && p <= hi;
    let s = v.iter().position(|l| inside(l.0)).unwrap_or(v.len());
    &v[s..s + v[s..].iter().take_while(|l| inside(l.0)).count()]
}

/// Flow between two states of one venue's book. Only prices inside both books' ranges count: a
/// top-N snapshot says nothing about levels beyond its deepest one. None when the books share too few prices (a resubscribe, a regroup
/// like Hyperliquid's sig-figs switch), which is a reset, not flow.
pub fn book_flow(old: &Book, new: &Book) -> Option<Flow> { flow(&Levels::all(old), new) }

/// Applies one update to a venue's book and returns the flow it made: `Agg::on` and the core server's shard
/// both feed `book_flow` through here, so the stored series is the client's.
pub fn apply_flow(book: &mut Book, snapshot: bool, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Option<Flow> {
    if !snapshot { return delta_flow(book, bids, asks) }
    if best_first(bids, true) && best_first(asks, false) { return snapshot_flow(book, bids, asks) }
    // 2x the band so the trimmed copy still reaches past the band edge
    let before = Levels::near(book, FLOW_BAND * 2.0);
    book.apply(true, bids, asks);
    flow(&before, book)
}

/// Each level strictly behind the previous one in the side's order and none deleting: the slice is the side exactly
/// as `Book` will hold it (what venues send in a snapshot).
fn best_first(lv: &[(f64, f64)], bid: bool) -> bool {
    lv.iter().all(|l| l.1 > 0.0) && lv.windows(2).all(|w| if bid { w[0].0.total_cmp(&w[1].0).is_gt() } else { w[0].0.total_cmp(&w[1].0).is_lt() })
}

/// The previous state `flow` reads, from the tree: the touch and each side's deepest level within 2x the band (the last
/// level `Levels::near` keeps); None when that copy has an empty side (no flow).
fn near_edges(book: &Book) -> Option<(f64, f64, f64, f64, f64, f64)> {
    let wide = FLOW_BAND * 2.0;
    let ((ob, obq), (oa, oaq)) = (book.best_bid()?, book.best_ask()?);
    let mid = (ob + oa) / 2.0;
    // the copy's first level is the best; it is empty when the best lies outside 2x the band
    let od = book.bids.within(mid * (1.0 - wide)).first().map(|l| l.0);
    let oad = book.asks.within(mid * (1.0 + wide)).first().map(|l| l.0);
    match (od, oad) { (Some(od), Some(oad)) if ob >= mid * (1.0 - wide) && oa <= mid * (1.0 + wide) => Some((ob, obq, oa, oaq, od, oad)), _ => None }
}

/// `apply_flow` for a best-first snapshot, bit for bit what the band copy gives: the old band is read from the tree
/// before the snapshot replaces it (the copy holds every level of the tree from the touch to `near_edges`' deepest, and
/// the band never reaches past that), the new one is the snapshot slice itself (`best_first`: the side as the tree
/// will hold it). Perf: no band copies and no collects (Hyperliquid's 20-level l2Book about 700/s, tail snapshots).
fn snapshot_flow(book: &mut Book, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Option<Flow> {
    let f = near_edges(book).and_then(|(ob, obq, oa, oaq, od, oad)| {
        let (&(nb, nbq), &(na, naq)) = (bids.first()?, asks.first()?);
        if !(ob < oa && nb < na) { return None; }
        let mid = (ob + oa) / 2.0;
        let mut f = Flow {
            ofi: if nb >= ob { nbq } else { 0.0 } - if nb <= ob { obq } else { 0.0 } - if na <= oa { naq } else { 0.0 } + if na >= oa { oaq } else { 0.0 },
            ..Default::default()
        };
        let (mut seen, mut shared) = (0usize, 0usize);
        for bid in [true, false] {
            let new = if bid { bids } else { asks };
            let nd = new.last()?.0;
            let (lo, hi) = if bid { ((mid * (1.0 - FLOW_BAND)).max(od).max(nd), f64::INFINITY) } else { (0.0, (mid * (1.0 + FLOW_BAND)).min(oad).min(nd)) };
            let n = band_of(new, lo, hi);
            seen += n.len();
            let (add, rm, sh) = if bid { merge(book.bids.within(lo).iter().rev().copied(), n, true) }
                else { merge(book.asks.within(hi).iter().rev().copied(), n, false) };
            shared += sh;
            if bid { f.add_bid = add; f.rm_bid = rm } else { f.add_ask = add; f.rm_ask = rm }
        }
        (seen > 0 && shared * 2 >= seen).then_some(f)
    });
    book.apply(true, bids, asks);
    f
}

/// One side's old and new band levels merged, both best first (bids down, asks up), equal prices paired (no hashing
/// per update): (added, removed, shared prices).
fn merge(o: impl Iterator<Item = (f64, f64)>, n: &[(f64, f64)], bid: bool) -> (f64, f64, usize) {
    let (mut o, mut j) = (o.peekable(), 0);
    let ahead = |a: f64, b: f64| if bid { a > b } else { a < b };
    let (mut add, mut rm, mut shared) = (0.0, 0.0, 0);
    loop {
        let d = match (o.peek().copied(), n.get(j)) {
            (Some(x), Some(y)) if x.0 == y.0 => { shared += 1; o.next(); j += 1; y.1 - x.1 }
            (Some(x), Some(y)) if ahead(x.0, y.0) => { o.next(); -x.1 }
            (Some(x), None) => { o.next(); -x.1 }
            (_, Some(y)) => { j += 1; y.1 }
            (None, None) => break,
        };
        if d > 0.0 { add += d } else { rm -= d }
    }
    (add, rm, shared)
}

/// `apply_flow` for a delta, bit for bit what the band copy gives, from the named levels only: a level the update does
/// not name has the same qty in both books, so its term in `flow`'s merge is an exact 0.0 and adding it changes no
/// sum; the touch, each side's deepest level within 2x the band (what `Levels::near` kept) and the band counts come
/// from the tree. Perf: the two band copies and two band collects per update were the server shard's top self time
/// on tier-A diff books, which name 10-50 levels of thousands.
fn delta_flow(book: &mut Book, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Option<Flow> {
    let old = near_edges(book);
    if old.is_none() { book.apply(false, bids, asks); return None }
    // (px, qty before, qty after) per named level in update order; `Book::apply`'s rule: qty > 0 sets, else deletes
    let mut named: Vec<(f64, f64, f64)> = Vec::with_capacity(bids.len() + asks.len());
    for &(p, q) in bids { named.push((p, book.bids.set(p, q), q.max(0.0))) }
    for &(p, q) in asks { named.push((p, book.asks.set(p, q), q.max(0.0))) }
    let (ob, obq, oa, oaq, od, oad) = old?;
    let ((nb, nbq), (na, naq)) = (book.best_bid()?, book.best_ask()?);
    if !(ob < oa && nb < na) { return None; }
    let mid = (ob + oa) / 2.0;
    let mut f = Flow {
        ofi: if nb >= ob { nbq } else { 0.0 } - if nb <= ob { obq } else { 0.0 } - if na <= oa { naq } else { 0.0 } + if na >= oa { oaq } else { 0.0 },
        ..Default::default()
    };
    let (mut seen, mut shared) = (0usize, 0usize);
    let (nbids, nasks) = named.split_at_mut(bids.len());
    for (bid, side) in [(true, nbids), (false, nasks)] {
        let Some(nd) = (if bid { book.bids.deepest() } else { book.asks.deepest() }) else { continue };
        let (lo, hi) = if bid { ((mid * (1.0 - FLOW_BAND)).max(od).max(nd), f64::INFINITY) } else { (0.0, (mid * (1.0 + FLOW_BAND)).min(oad).min(nd)) };
        // the new side's levels in the band, as `band` collects them (a binary search on the sorted side)
        let n = if bid { book.bids.within(lo).len() } else { book.asks.within(hi).len() };
        seen += n;
        // the merge runs best first; a price named twice is one level: qty before the first, qty after the last
        if bid { side.sort_by(|a, b| b.0.total_cmp(&a.0)) } else { side.sort_by(|a, b| a.0.total_cmp(&b.0)) }
        let (mut add, mut rm, mut fresh, mut i) = (0.0, 0.0, 0usize, 0);
        while i < side.len() {
            let (p, was) = (side[i].0, side[i].1);
            let mut j = i;
            while j + 1 < side.len() && side[j + 1].0.total_cmp(&p).is_eq() { j += 1 }
            let now = side[j].2;
            i = j + 1;
            if !(p >= lo && p <= hi) { continue }
            if was == 0.0 && now != 0.0 { fresh += 1 }
            let d = now - was;
            if d > 0.0 { add += d } else { rm -= d }
        }
        shared += n.saturating_sub(fresh);
        if bid { f.add_bid = add; f.rm_bid = rm } else { f.add_ask = add; f.rm_ask = rm }
    }
    (seen > 0 && shared * 2 >= seen).then_some(f)
}

fn flow(old: &Levels, new: &Book) -> Option<Flow> {
    let ((ob, obq), (oa, oaq)) = (*old.bids.first()?, *old.asks.first()?);
    let ((nb, nbq), (na, naq)) = (new.best_bid()?, new.best_ask()?);
    if !(ob < oa && nb < na) { return None; }
    let mid = (ob + oa) / 2.0;
    let mut f = Flow {
        ofi: if nb >= ob { nbq } else { 0.0 } - if nb <= ob { obq } else { 0.0 } - if na <= oa { naq } else { 0.0 } + if na >= oa { oaq } else { 0.0 },
        ..Default::default()
    };
    let deepest = |b: &Book, bid: bool| if bid { b.bids.deepest() } else { b.asks.deepest() };
    let (mut seen, mut shared) = (0usize, 0usize);
    for bid in [true, false] {
        let side = if bid { &old.bids } else { &old.asks };
        let (Some(od), Some(nd)) = (side.last().map(|l| l.0), deepest(new, bid)) else { continue };
        // open toward the touch: a new best bid above the old mid must count as an add, or its later
        // removal shows up alone and every up-move reads as pulled bids
        let (lo, hi) = if bid { ((mid * (1.0 - FLOW_BAND)).max(od).max(nd), f64::INFINITY) } else { (0.0, (mid * (1.0 + FLOW_BAND)).min(od).min(nd)) };
        let o = band_of(side, lo, hi);
        let n = if bid { band(new.bids(), lo, hi) } else { band(new.asks(), lo, hi) };
        seen += n.len();
        let (add, rm, sh) = merge(o.iter().copied(), &n, bid);
        shared += sh;
        if bid { f.add_bid = add; f.rm_bid = rm } else { f.add_ask = add; f.rm_ask = rm }
    }
    (seen > 0 && shared * 2 >= seen).then_some(f)
}

#[derive(Default)]
pub struct Series { pub bars: VecDeque<Bar> }

impl Series {
    /// Bar for the bucket containing `ts`, creating it if it is newer than the last one.
    /// Messages older than the window are dropped (None).
    pub fn at(&mut self, ts: i64) -> Option<&mut Bar> {
        let t = ts.div_euclid(BAR_MS) * BAR_MS;
        match self.bars.back().map(|b| b.t) {
            Some(last) if t < last => return self.bars.iter_mut().rev().find(|b| b.t == t),
            Some(last) if t == last => {}
            _ => {
                let mut n = Bar { t, ..Default::default() };
                if let Some(p) = self.bars.back() {
                    n = Bar { t, o: p.c, h: p.c, l: p.c, c: p.c, cvd: p.cvd, oi: p.oi, funding_h: p.funding_h, funding_settled: p.funding_settled,
                              basis_bps: p.basis_bps, ls: p.ls, ..Default::default() };
                }
                self.bars.push_back(n);
                if self.bars.len() > BAR_CAP { self.bars.pop_front(); }
            }
        }
        self.bars.back_mut()
    }
}

impl Series {
    /// A late trade landed in bar `t`: every later bar's CVD moves with it.
    fn shift_cvd_after(&mut self, t: i64, delta: f64) {
        for b in self.bars.iter_mut().rev().take_while(|b| b.t > t) { b.cvd += delta; }
    }

    /// Prepend history older than the first live bar. Live bars keep their data; their CVD is
    /// shifted by the history's final CVD so the curve is continuous. Returns that offset.
    pub fn seed(&mut self, mut hist: Vec<Bar>) -> f64 {
        if let Some(first) = self.bars.front().map(|b| b.t) { hist.retain(|b| b.t < first); }
        let offset = hist.last().map(|b| b.cvd).unwrap_or(0.0);
        for b in self.bars.iter_mut() { b.cvd += offset; }
        for b in hist.into_iter().rev() { self.bars.push_front(b); }
        while self.bars.len() > BAR_CAP { self.bars.pop_front(); }
        offset
    }
}

/// Venue history -> minute bars: klines, aggressor split (candle field or taker series),
/// cumulative CVD from zero, and forward-filled OI / funding / long-short.
pub fn history_bars(h: &History) -> Vec<Bar> { history_bars_tf(h, BAR_MS) }

/// `history_bars` for candles `bar_ms` wide.
pub fn history_bars_tf(h: &History, bar_ms: i64) -> Vec<Bar> {
    let mut bars: Vec<Bar> = h.klines.iter().map(|k| {
        let (buy, sell) = k.buy.map(|b| (b, (k.vol - b).max(0.0))).unwrap_or((0.0, 0.0));
        Bar { t: k.t.div_euclid(bar_ms) * bar_ms, o: k.o, h: k.h, l: k.l, c: k.c, vol: k.vol, buy, sell, ..Default::default() }
    }).collect();
    let split_known = h.klines.iter().any(|k| k.buy.is_some());
    if !split_known {
        // ponytail: taker history is coarser (5m); its whole bucket lands on the bucket's first minute
        for &(t, buy, sell) in &h.taker {
            let t = t.div_euclid(bar_ms) * bar_ms;
            if let Ok(i) = bars.binary_search_by_key(&t, |b| b.t) { bars[i].buy += buy; bars[i].sell += sell; }
        }
    }
    let mut cvd = 0.0;
    for b in &mut bars { cvd += b.buy - b.sell; b.cvd = cvd; }
    fn ffill(bars: &mut [Bar], s: &[(i64, f64)], bar_ms: i64, set: impl Fn(&mut Bar, f64)) {
        let (mut j, mut cur) = (0, None);
        for b in bars {
            while j < s.len() && s[j].0 < b.t + bar_ms { cur = Some(s[j].1); j += 1; }
            if let Some(v) = cur { set(b, v); }
        }
    }
    ffill(&mut bars, &h.oi, bar_ms, |b, v| b.oi = Some(v));
    // a series that starts late (a venue's retention, a recording begun an hour ago) is flat before its start
    backfill_oi(bars.iter().find_map(|b| b.oi), bars.iter_mut());
    ffill(&mut bars, &h.funding, bar_ms, |b, v| b.funding_settled = Some(v));
    ffill(&mut bars, &h.long_short, bar_ms, |b, v| b.ls = Some(v));
    // the core server's recording (relay mode): book flow and liquidations summed into the bar they fall in, the
    // venue's predicted funding carried like the settled one
    let at = |bars: &[Bar], t: i64| bars.binary_search_by_key(&(t.div_euclid(bar_ms) * bar_ms), |b| b.t).ok();
    for &(t, f) in &h.flow { if let Some(i) = at(&bars, t) { bars[i].flow += f; } }
    for &(t, _, q, buy) in &h.liq { if let Some(i) = at(&bars, t) { if buy { bars[i].liq_short += q } else { bars[i].liq_long += q } } }
    ffill(&mut bars, &h.funding_pred, bar_ms, |b, v| b.funding_h = Some(v));
    bars
}

/// Bars before a series' first known OI (`first`) take that value, flat: a venue whose OI starts
/// later than its candles leaves no step in the cross-venue OI.
fn backfill_oi<'a>(first: Option<f64>, bars: impl Iterator<Item = &'a mut Bar>) {
    if let Some(v) = first { for b in bars.take_while(|b| b.oi.is_none()) { b.oi = Some(v); } }
}

fn add_flow(b: &mut Bar, qty: f64, side: Side) {
    b.vol += qty;
    match side { Side::Buy => { b.buy += qty; b.cvd += qty } Side::Sell => { b.sell += qty; b.cvd -= qty } }
}

/// One trade into a bar: OHLC, volume, aggressor split, CVD. The live path and the server's recompute share it.
pub fn bar_update(b: &mut Bar, px: f64, qty: f64, side: Side) {
    if b.vol == 0.0 { b.o = px; b.h = px; b.l = px; }
    b.vol += qty;
    b.h = b.h.max(px);
    b.l = b.l.min(px);
    b.c = px;
    match side { Side::Buy => { b.buy += qty; b.cvd += qty } Side::Sell => { b.sell += qty; b.cvd -= qty } }
}

/// Aggregated book level: total base qty in the price bin and the per-venue split.
#[derive(Clone, Debug)]
pub struct Level { pub px: f64, pub qty: f64, pub by: Vec<(Exchange, f64)> }

/// One-second snapshots of the aggregated book, binned by price, for the chart background; in relay mode also
/// the core server's recorded minutes, one column per minute.
#[derive(Default)]
pub struct Heatmap {
    pub bin: f64,
    /// (ts, [(price bin index, base qty)]); price = index * bin
    pub cols: VecDeque<(i64, Vec<(i64, f32)>)>,
    /// minute open -> (lowest bin index, mean resting qty per bin from it), the venues' recorded minutes summed in USDT
    /// on this heatmap's bin; a minute here has no 1 s samples in `cols` (the recorded minute wins, see `minute`)
    pub mins: std::collections::BTreeMap<i64, (i64, Vec<f32>)>,
    /// `ver`: bumped when `mins` changes: a reader folding columns incrementally (`chart::HeatCache`) starts over
    pub ver: u64,
}

impl Heatmap {
    /// relay mode: one venue's recorded heatmap minute `t`, `qty[i]` resting at (lo + i) * bin in the venue's
    /// quote (`k` = its USDT factor), summed into the market's minute on this heatmap's bin (taken from the first
    /// recorded minute when no live sample has fixed one). Merge rule: the server's minute replaces the app's own 1 s
    /// samples of that minute, so only the forming minute (and every minute in direct mode) is the app's own.
    pub fn minute(&mut self, t: i64, bin: f64, lo: i64, qty: &[f32], k: f64) {
        if !(bin > 0.0 && k > 0.0) || qty.is_empty() { return }
        if self.bin <= 0.0 { self.bin = nice(bin * k); }
        let t = t.div_euclid(BAR_MS) * BAR_MS;
        let col = self.mins.entry(t).or_insert_with(|| (i64::MAX, vec![]));
        for (i, &q) in qty.iter().enumerate().filter(|(_, q)| **q > 0.0) {
            let idx = ((lo + i as i64) as f64 * bin * k / self.bin).round() as i64;
            if col.0 == i64::MAX { col.0 = idx; }
            // a column spanning absurdly many bins (a bin mismatch) would allocate gigabytes
            if (idx - col.0).abs() > 20_000 { continue }
            if idx < col.0 { col.1.splice(0..0, std::iter::repeat_n(0.0, (col.0 - idx) as usize)); col.0 = idx; }
            let i = (idx - col.0) as usize;
            if i >= col.1.len() { col.1.resize(i + 1, 0.0); }
            col.1[i] += q;
        }
        // the 1 s samples of that minute go: the live columns never reach back past the app's start, so a
        // recorded minute from before it (history, replay) scans nothing
        if self.cols.front().is_some_and(|c| c.0 < t + BAR_MS) && self.cols.back().is_some_and(|c| c.0 >= t) {
            self.cols.retain(|c| c.0.div_euclid(BAR_MS) * BAR_MS != t);
        }
        while self.mins.len() > BAR_CAP { self.mins.pop_first(); }
        self.ver += 1;
    }

    /// Every column after `since`, oldest first: the recorded minutes (one column at each minute's open) merged
    /// with the 1 s samples of the minutes no recording replaced.
    pub fn columns_since(&self, since: i64) -> impl Iterator<Item = (i64, Vec<(i64, f32)>)> + '_ {
        let mut a = self.mins.range(since.saturating_add(1)..)
            .map(|(t, (lo, v))| (*t, v.iter().enumerate().filter(|(_, q)| **q > 0.0).map(|(i, q)| (lo + i as i64, *q)).collect::<Vec<_>>())).peekable();
        let mut b = self.cols.iter().skip_while(move |c| c.0 <= since).peekable();
        std::iter::from_fn(move || match (a.peek(), b.peek()) {
            (Some(x), Some(y)) if x.0 <= y.0 => a.next(),
            (Some(_), None) => a.next(),
            (_, Some(_)) => b.next().map(|(t, c)| (*t, c.clone())),
            (None, None) => None,
        })
    }
}

/// Wall thresholds against the median level: enter above IN x, a wall already shown stays until
/// it drops under OUT x (hysteresis), and it must have stood at half its mean size or more for
/// PRESENT of the window (a flashed/spoofed order does not count).
const WALL_IN: f32 = 5.0;
const WALL_OUT: f32 = 4.0;
const WALL_PRESENT: f32 = 0.8;

impl Heatmap {
    /// The last `n` columns as 3-bin windowed sizes: (lowest bin, bins, per column, mean, median of
    /// the non-zero means).
    #[allow(clippy::type_complexity)]
    fn window(&self, n: usize) -> Option<(i64, usize, Vec<Vec<f32>>, Vec<f32>, f32)> {
        let cols: Vec<&Vec<(i64, f32)>> = self.cols.iter().rev().take(n).map(|(_, c)| c).collect();
        if cols.len() < n.min(10) || self.bin <= 0.0 { return None; }
        let lo = cols.iter().flat_map(|c| c.iter().map(|x| x.0)).min()?;
        let hi = cols.iter().flat_map(|c| c.iter().map(|x| x.0)).max()?;
        let bins = (hi - lo + 1) as usize;
        if bins > 20_000 { return None; }
        // per column, the 3-bin windowed size
        let win: Vec<Vec<f32>> = cols.iter().map(|c| {
            let mut v = vec![0f32; bins + 2];
            for &(i, q) in c.iter() { let k = (i - lo) as usize + 1; v[k - 1] += q; v[k] += q; v[k + 1] += q; }
            v
        }).collect();
        let avg: Vec<f32> = (0..bins + 2).map(|k| win.iter().map(|v| v[k]).sum::<f32>() / win.len() as f32).collect();
        let mut nz: Vec<f32> = avg.iter().copied().filter(|q| *q > 0.0).collect();
        if nz.is_empty() { return None; }
        nz.sort_by(f32::total_cmp);
        let med = nz[nz.len() / 2];
        Some((lo, bins, win, avg, med))
    }

    /// Faster walls: the same size floor (from the last `ref_n` columns) met in EVERY one of the
    /// last `n` columns, instead of on average over 60 with 80% presence. A flashed order is
    /// still excluded (it must stand `n` seconds), but a new wall shows after `n` s, not ~50 s.
    pub fn walls_fast(&self, mid: f64, n: usize, ref_n: usize, prev: &[f64]) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
        let none = (vec![], vec![]);
        let (Some(fin), Some(fout)) = (self.wall_floor(ref_n, false), self.wall_floor(ref_n, true)) else { return none };
        if self.cols.len() < n { return none; }
        let Some((lo, bins, win, _, _)) = self.window(n) else { return none };
        let m: Vec<f32> = (0..bins + 2).map(|k| win.iter().map(|v| v[k]).fold(f32::MAX, f32::min)).collect();
        let mid_k = mid / self.bin - lo as f64 + 1.0;
        let (mut bids, mut asks) = (vec![], vec![]);
        for k in 1..bins + 1 {
            let a = m[k];
            if !(a >= m[k - 1] && a > m[k + 1]) || (k as f64 - mid_k).abs() <= 2.0 { continue; }
            let px = (lo + k as i64 - 1) as f64 * self.bin;
            let shown = prev.iter().any(|p| (p - px).abs() <= self.bin * 1.5);
            if (a as f64) < if shown { fout } else { fin } { continue; }
            if (k as f64) < mid_k { bids.push((px, a as f64)) } else { asks.push((px, a as f64)) }
        }
        for s in [&mut bids, &mut asks] { s.sort_by(|x, y| y.1.total_cmp(&x.1)); s.truncate(2); }
        (bids, asks)
    }

    /// Base qty a single resting order needs to count as a wall (the same rule as `walls`, against
    /// the median level of the last `n` columns); `shown` applies the lower stay-threshold.
    pub fn wall_floor(&self, n: usize, shown: bool) -> Option<f64> {
        self.window(n).map(|w| (w.4 * if shown { WALL_OUT } else { WALL_IN }) as f64)
    }

    /// Liquidity walls over the last `n` columns: (price, mean base qty) for up to two bids and two
    /// asks, largest first. Sizes are summed over a bin and its neighbours, so an order that
    /// hops between two bins as venue mids re-align still counts as one wall. `prev` holds the
    /// prices shown last time (hysteresis).
    pub fn walls(&self, mid: f64, n: usize, prev: &[f64]) -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
        let Some((lo, bins, win, avg, med)) = self.window(n) else { return (vec![], vec![]) };
        let mid_k = mid / self.bin - lo as f64 + 1.0;
        let (mut bids, mut asks) = (vec![], vec![]);
        for k in 1..bins + 1 {
            let a = avg[k];
            // local peak only; the touch (2 bins either side of mid) churns constantly
            if !(a >= avg[k - 1] && a > avg[k + 1]) || (k as f64 - mid_k).abs() <= 2.0 { continue; }
            let px = (lo + k as i64 - 1) as f64 * self.bin;
            let shown = prev.iter().any(|p| (p - px).abs() <= self.bin * 1.5);
            if a <= med * if shown { WALL_OUT } else { WALL_IN } { continue; }
            let present = win.iter().filter(|v| v[k] >= a * 0.5).count() as f32 / win.len() as f32;
            if present < WALL_PRESENT { continue; }
            if (k as f64) < mid_k { bids.push((px, a as f64)) } else { asks.push((px, a as f64)) }
        }
        for s in [&mut bids, &mut asks] { s.sort_by(|x, y| y.1.total_cmp(&x.1)); s.truncate(2); }
        (bids, asks)
    }
}

/// One wall-sized resting order (L3); `px` aligned to the composite mid.
#[derive(Clone, Debug)]
pub struct OrderWall { pub ex: Exchange, pub bid: bool, pub px: f64, pub qty: f64, pub age_ms: i64, pub src: crate::l3::Src, pub id: u64 }

#[derive(Clone, Debug, Default)]
pub struct Opt {
    pub has_info: bool,
    pub expiry_ms: i64,
    pub strike: f64,
    pub call: bool,
    /// USD
    pub mark: Option<f64>,
    pub index: Option<f64>,
    pub forward: Option<f64>,
    pub bid: Option<(f64, f64)>,
    pub ask: Option<(f64, f64)>,
    pub iv: Option<f64>,
    pub bid_iv: Option<f64>,
    pub ask_iv: Option<f64>,
    pub delta: f64, pub gamma: f64, pub vega: f64, pub theta: f64,
    pub last: Option<f64>,
}

#[derive(Default)]
pub struct Chain { pub opts: HashMap<Arc<str>, Opt> }

#[derive(Clone, Debug)]
pub struct Expiry {
    pub expiry_ms: i64,
    pub forward: Option<f64>,
    /// "venue" if published by the exchange, "parity" if derived from call/put marks
    pub forward_src: &'static str,
    pub atm_strike: f64,
    pub atm_iv: Option<f64>,
    pub n: usize,
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.retain(|x| x.is_finite());
    if v.is_empty() { return None; }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
}

impl Chain {
    /// Per-expiry forward and ATM IV, sorted by expiry.
    /// ponytail: parity forward ignores discounting (F = K + C - P); fine for short-dated crypto,
    /// add a rate term if long-dated accuracy matters.
    pub fn expiries(&self) -> Vec<Expiry> {
        let mut by: HashMap<i64, Vec<&Opt>> = HashMap::new();
        for o in self.opts.values().filter(|o| o.has_info) { by.entry(o.expiry_ms).or_default().push(o); }
        let mut out: Vec<Expiry> = by.into_iter().map(|(exp, os)| {
            let index = median(os.iter().filter_map(|o| o.index).collect());
            let published = median(os.iter().filter_map(|o| o.forward).collect());
            let parity = {
                let mut calls: HashMap<i64, f64> = HashMap::new();
                let mut puts: HashMap<i64, f64> = HashMap::new();
                for o in &os {
                    if let Some(m) = o.mark { (if o.call { &mut calls } else { &mut puts }).insert((o.strike * 1e6) as i64, m); }
                }
                median(calls.iter().filter_map(|(k, c)| {
                    let (p, kf) = (puts.get(k)?, *k as f64 / 1e6);
                    index.is_none_or(|ix| (kf / ix - 1.0).abs() < 0.10).then_some(kf + c - p)
                }).collect())
            };
            let (forward, forward_src) = match (published, parity) {
                (Some(f), _) => (Some(f), "venue"),
                (None, Some(f)) => (Some(f), "parity"),
                _ => (None, "-"),
            };
            let reference = forward.or(index).unwrap_or(0.0);
            let atm_strike = os.iter().map(|o| o.strike).min_by(|a, b| (a - reference).abs().total_cmp(&(b - reference).abs())).unwrap_or(0.0);
            let atm_iv = median(os.iter().filter(|o| o.strike == atm_strike).filter_map(|o| o.iv).filter(|v| *v > 0.0).collect());
            Expiry { expiry_ms: exp, forward, forward_src, atm_strike, atm_iv, n: os.len() }
        }).collect();
        out.sort_by_key(|e| e.expiry_ms);
        out
    }
}

/// Merge per-venue bars (each with its USD factor) into cross-venue bars: volumes, CVD, OI and
/// liquidations summed; funding and long/short OI-weighted; basis as the cross-venue median;
/// prices volume-weighted.
fn combine(venues: Vec<(f64, Vec<&Bar>)>) -> Vec<Bar> {
    let mut ts: Vec<i64> = venues.iter().flat_map(|(_, bars)| bars.iter().map(|b| b.t)).collect();
    ts.sort_unstable();
    ts.dedup();
    let maps: Vec<(f64, HashMap<i64, &Bar>)> = venues.iter().map(|(k, bars)| (*k, bars.iter().map(|b| (b.t, *b)).collect())).collect();
    // price weight: each venue's volume over its last INDEX_MIN minutes, so the composite moves
    // smoothly instead of hopping between venue clusters a few bp apart
    let weights: Vec<HashMap<i64, f64>> = venues.iter().map(|(_, bars)| {
        let (mut q, mut sum, mut out) = (VecDeque::new(), 0.0, HashMap::new());
        for b in bars {
            q.push_back((b.t, b.vol));
            sum += b.vol;
            while q.front().is_some_and(|(t, _)| *t <= b.t - INDEX_MIN * BAR_MS) { sum -= q.pop_front().unwrap().1; }
            out.insert(b.t, sum.max(1e-9));
        }
        out
    }).collect();
    let mut carry: Vec<Option<&Bar>> = vec![None; maps.len()];
    let mut out = Vec::with_capacity(ts.len());
    for t in ts {
        let mut b = Bar { t, ..Default::default() };
        let (mut o, mut h, mut l, mut c, mut wsum, mut basis) = (0.0, 0.0, 0.0, 0.0, 0.0, vec![]);
        let (mut oi, mut has_oi) = (0.0, false);
        let (mut fnum, mut fden, mut snum, mut sden, mut lnum, mut lden) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, (k, map)) in maps.iter().enumerate() {
            if let Some(x) = map.get(&t) {
                carry[i] = Some(x);
                b.vol += x.vol; b.buy += x.buy; b.sell += x.sell;
                b.liq_long += x.liq_long; b.liq_short += x.liq_short;
                b.flow += x.flow;
                if x.c > 0.0 {
                    let w = weights[i][&t];
                    o += x.o * k * w; h += x.h * k * w; l += x.l * k * w; c += x.c * k * w; wsum += w;
                }
            }
            if let Some(x) = carry[i] {
                b.cvd += x.cvd;
                if let Some(v) = x.oi {
                    oi += v;
                    has_oi = true;
                    let w = v * x.c * k;
                    if let Some(f) = x.funding_h { fnum += f * w; fden += w; }
                    if let Some(f) = x.funding_settled { snum += f * w; sden += w; }
                    if let Some(r) = x.ls { lnum += r * w; lden += w; }
                }
                if let Some(v) = x.basis_bps { basis.push(v); }
            }
        }
        let prev_c = out.last().map(|p: &Bar| p.c).unwrap_or(0.0);
        if wsum > 0.0 { b.o = o / wsum; b.h = h / wsum; b.l = l / wsum; b.c = c / wsum; } else { b.o = prev_c; b.h = prev_c; b.l = prev_c; b.c = prev_c; }
        b.oi = has_oi.then_some(oi);
        b.funding_h = (fden > 0.0).then(|| fnum / fden);
        b.funding_settled = (sden > 0.0).then(|| snum / sden);
        b.ls = (lden > 0.0).then(|| lnum / lden);
        b.basis_bps = median(basis);
        out.push(b);
    }
    out
}


/// Traded volume per 1-minute bar and price bin, taker buys and sells apart (footprint charts).
/// Live, plus in relay mode the server's footprint files: venues publish no per-trade history. `bin` is fixed at
/// the first trade (about 1 bp of price); a server row's price lands in this bin.
#[derive(Default)]
pub struct Footprint {
    pub bin: f64,
    /// (bar open ms, price bin index -> (buy qty, sell qty)), oldest first
    pub bars: VecDeque<(i64, std::collections::BTreeMap<i64, (f64, f64)>)>,
}

/// Footprint bars kept per series (12 h of 1-minute bars).
const FP_CAP: usize = 720;

impl Footprint {
    fn add(&mut self, ts: i64, px: f64, qty: f64, side: Side) {
        if !(px > 0.0 && qty > 0.0) { return; }
        if self.bin <= 0.0 { self.bin = nice(px * 1e-4); }
        let t = ts.div_euclid(BAR_MS) * BAR_MS;
        // an older minute (the server's history, after live trades of another venue) goes in its place
        let i = match self.bars.binary_search_by_key(&t, |b| b.0) {
            Ok(i) => i,
            Err(i) => {
                if i == 0 && self.bars.len() >= FP_CAP { return }
                self.bars.insert(i, (t, Default::default()));
                if self.bars.len() > FP_CAP { self.bars.pop_front(); i - 1 } else { i }
            }
        };
        let bar = &mut self.bars[i];
        let c = bar.1.entry((px / self.bin).round() as i64).or_default();
        if side == Side::Buy { c.0 += qty } else { c.1 += qty }
    }

    /// The bins of every 1-minute bar in [from, to), merged.
    pub fn range(&self, from: i64, to: i64) -> std::collections::BTreeMap<i64, (f64, f64)> {
        let mut out = std::collections::BTreeMap::new();
        let start = self.bars.partition_point(|b| b.0 < from);
        for (_, m) in self.bars.range(start..).take_while(|b| b.0 < to) {
            for (k, (b, s)) in m { let c = out.entry(*k).or_insert((0.0, 0.0)); c.0 += b; c.1 += s; }
        }
        out
    }
}

#[derive(Default)]
pub struct Agg {
    pub venues: HashMap<(Exchange, Market), Venue>,
    /// key (Some(exchange), market) per venue, (None, market) aggregated across venues
    pub series: HashMap<(Option<Exchange>, Market), Series>,
    pub chains: HashMap<Exchange, Chain>,
    pub heat: HashMap<Market, Heatmap>,
    cvd: HashMap<Market, f64>,
    /// USD per unit of quote currency (e.g. "USDT" -> 0.9997); missing quotes count as 1.0
    fx: HashMap<&'static str, f64>,
    /// venues whose history is still loading: series-affecting live messages wait here
    pending: HashMap<(Exchange, Market), Vec<Msg>>,
    /// venues whose series were seeded from history
    seeded: std::collections::HashSet<(Exchange, Market)>,
    /// minutes of recorded heatmap (kind 0) and footprint (kind 1) rows already added per venue: both are summed, so a
    /// refetched today (`server_hist::today` again, to fill the minutes its first copy had not built yet) must not add
    /// a minute twice
    recorded_mins: HashMap<(Exchange, Market, u8), std::collections::HashSet<i64>>,
    /// most recent trades across spot/perp venues, newest last
    pub trades: VecDeque<Tick>,
    /// trades of at least BIG_USD, kept longer than the full tape (which turns over in seconds)
    pub big: VecDeque<Tick>,
    /// native-period history for chart timeframes above 1m, keyed by minutes
    pub tf: HashMap<u32, TfSet>,
    /// footprint per (venue or None = cross-venue in USDT, market)
    pub fp: HashMap<(Option<Exchange>, Market), Footprint>,
    /// order-by-order books: exact (Lighter) or inferred from order counts (OKX), native prices
    pub l3: HashMap<(Exchange, Market), crate::l3::L3Book>,
    /// other traders' slicers and icebergs, from the prints and fills below
    pub scan: crate::algoscan::Scan,
    /// per minute (start ms): option-implied stats across option venues, drawn as chart panes
    pub opt_min: BTreeMap<i64, OptStat>,
    /// last option-stat sample (ms) and last save to the db; base the saves are keyed by
    opt_at: i64, opt_saved: i64, opt_base: String,
}

/// Option-implied stats for one minute: 30-day constant-maturity ATM IV and the 25-delta risk
/// reversal (call IV minus put IV, vol fraction), each the median across option venues.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OptStat { pub iv30: Option<f64>, pub rr25: Option<f64> }

const OPT_SAMPLE_MS: i64 = 5_000;
const OPT_SAVE_MS: i64 = 300_000;
const DAY_MS: f64 = 86_400_000.0;

pub fn opt_hist_key(base: &str) -> String { format!("{base}/optstat") }

impl Chain {
    /// 30-day ATM IV: total variance (iv² · T) interpolated between the expiries around 30 days,
    /// the nearest one when 30 days is outside the listed range. Expiries under a day are skipped.
    pub fn iv30(&self, now: i64) -> Option<f64> {
        let pts: Vec<(f64, f64)> = self.expiries().iter().filter_map(|e| {
            let d = (e.expiry_ms - now) as f64 / DAY_MS;
            (d >= 1.0).then_some((d, e.atm_iv.filter(|v| *v > 0.0)?))
        }).collect();
        let below = pts.iter().rev().find(|p| p.0 <= 30.0);
        let above = pts.iter().find(|p| p.0 >= 30.0);
        Some(match (below, above) {
            (Some(a), Some(b)) if b.0 > a.0 => {
                let w = (30.0 - a.0) / (b.0 - a.0);
                ((a.1 * a.1 * a.0 * (1.0 - w) + b.1 * b.1 * b.0 * w) / 30.0).sqrt()
            }
            (Some(a), _) => a.1,
            (_, Some(b)) => b.1,
            _ => return None,
        })
    }

    /// 25-delta risk reversal on the expiry nearest 30 days (at least a day out).
    pub fn rr25(&self, now: i64) -> Option<f64> {
        let ok = |o: &&Opt| o.has_info && o.delta != 0.0 && o.iv.is_some_and(|v| v > 0.0) && (o.expiry_ms - now) as f64 >= DAY_MS;
        let exp = self.opts.values().filter(ok).map(|o| o.expiry_ms).min_by_key(|e| ((e - now) as f64 / DAY_MS - 30.0).abs() as i64)?;
        let pick = |call: bool, target: f64| self.opts.values().filter(ok).filter(|o| o.expiry_ms == exp && o.call == call)
            .min_by(|a, b| (a.delta - target).abs().total_cmp(&(b.delta - target).abs())).and_then(|o| o.iv);
        Some(pick(true, 0.25)? - pick(false, -0.25)?)
    }
}

/// History at one chart timeframe: per-venue bars and the cross-venue bars built from them.
#[derive(Default)]
pub struct TfSet {
    pub venues: HashMap<(Exchange, Market), Vec<Bar>>,
    pub agg: HashMap<Market, Vec<Bar>>,
}

impl TfSet {
    pub fn bars(&self, src: Option<Exchange>, market: Market) -> Option<&Vec<Bar>> {
        match src { Some(e) => self.venues.get(&(e, market)), None => self.agg.get(&market) }
    }
}

/// One trade for the tape.
#[derive(Clone, Copy, Debug)]
pub struct Tick { pub ts: i64, pub ex: Exchange, pub market: Market, pub px: f64, pub qty: f64, pub side: Side }

const TAPE_CAP: usize = 1000;
/// USDT notional from which a trade also goes to `Agg::big`
pub const BIG_USD: f64 = 10_000.0;

/// Quote currency of a venue's spot/perp book (after the connectors' quote mapping).
pub fn quote_of(ex: Exchange, _market: Market) -> &'static str {
    match ex {
        Exchange::Coinbase | Exchange::Kraken | Exchange::Bitstamp | Exchange::Deribit => "USD",
        Exchange::Hyperliquid | Exchange::Lighter => "USDC",
        _ => "USDT",
    }
}

impl Agg {
    pub fn on(&mut self, m: &Msg) {
        // the server's per-base records (relay mode) belong to no venue
        match &m.ev {
            Event::OptStat { iv30, rr25 } => { self.add_opt_hist([(m.ts.div_euclid(BAR_MS) * BAR_MS, OptStat { iv30: *iv30, rr25: *rr25 })]); return }
            Event::Signal { .. } => return, // the engine's signal feed takes it off the same Tx
            Event::Ticker { .. } => return, // the venue's 24 h ticker is for the picker / scanner (server snapshot), not the chart
            _ => {}
        }
        if m.market == Market::Option { return self.on_option(m); }
        if let Some(q) = self.pending.get_mut(&(m.ex, m.market)) {
            if matches!(m.ev, Event::Trade { .. } | Event::Mark { .. } | Event::OpenInterest { .. } | Event::Liquidation { .. } | Event::LongShort { .. }
                | Event::Bar { .. } | Event::Flow { .. } | Event::Liqs { .. } | Event::FundingSettled { .. }) {
                // bounded: a history fetch that never returns must not grow memory forever
                if q.len() >= PENDING_CAP {
                    q.drain(..PENDING_CAP / 2);
                    eprintln!("[agg] {:?} {:?} history still loading, dropped old queued updates", m.ex, m.market);
                }
                q.push(m.clone());
                return;
            }
        }
        let (ex, mk, ts) = (m.ex, m.market, m.ts);
        let k_usdt = self.usdt(ex, mk);
        let Agg { venues, series, cvd, seeded, trades, big, fp, l3, scan, heat, recorded_mins, .. } = self;
        let v = venues.entry((ex, mk)).or_default();
        if v.symbol.is_none() { v.symbol = Some(m.symbol.clone()); }
        v.ts = ts;
        match &m.ev {
            Event::Trade { px, qty, side } => {
                let signed = if *side == Side::Buy { *qty } else { -*qty };
                // fills of one taker order (same venue, side and ms) print as one row at their VWAP,
                // so a sweep through many levels reads as the one large order it was
                match trades.back_mut() {
                    Some(t) if t.ts == ts && t.ex == ex && t.market == mk && t.side == *side => {
                        t.px = (t.px * t.qty + px * qty) / (t.qty + qty);
                        t.qty += qty;
                    }
                    _ => {
                        // the print before this one is complete: no later fill can merge into it
                        if let Some(p) = trades.back() { scan.print(p.ex, p.market, p.side == Side::Buy, p.ts, p.qty, p.px); }
                        trades.push_back(Tick { ts, ex, market: mk, px: *px, qty: *qty, side: *side });
                        if trades.len() > TAPE_CAP { trades.pop_front(); }
                    }
                }
                let t = *trades.back().unwrap();
                if t.px * t.qty * k_usdt >= BIG_USD {
                    match big.back_mut() {
                        Some(b) if b.ts == t.ts && b.ex == t.ex && b.market == t.market && b.side == t.side => *b = t,
                        _ => { big.push_back(t); if big.len() > TAPE_CAP { big.pop_front(); } }
                    }
                }
                scan.fill(ex, mk, *side == Side::Buy, ts, *px, *qty, v.book.qty_at(*side != Side::Buy, *px));
                fp.entry((Some(ex), mk)).or_default().add(ts, *px, *qty, *side);
                // taker volume per level for the L3 inference (only books that infer)
                if let Some(b) = l3.get_mut(&(ex, mk)).filter(|_| matches!(ex, Exchange::Okx | Exchange::Hyperliquid)) { b.trade(*px, *qty, *side == Side::Buy); }
                fp.entry((None, mk)).or_default().add(ts, px * k_usdt, *qty, *side);
                // the cross-venue bar is in USDT; the venue bar stays in native quote
                v.last = Some(*px);
                v.cvd += signed;
                let total = cvd.entry(mk).or_default();
                *total += signed;
                for k in [(Some(ex), mk), (None, mk)] {
                    let s = series.entry(k).or_default();
                    if let Some(b) = s.at(ts) {
                        // the venue bar takes the trade price; the cross-venue bar only its flow
                        // (its OHLC follows the composite index, see `touch_index`)
                        if k.0.is_some() { bar_update(b, *px, *qty, *side) } else { add_flow(b, *qty, *side) }
                        let t = b.t;
                        s.shift_cvd_after(t, signed);
                    }
                }
            }
            Event::Book { snapshot, bids, asks } => {
                let flow = apply_flow(&mut v.book, *snapshot, bids, asks);
                v.fresh = m.recv;
                if let Some(f) = flow {
                    for k in [(Some(ex), mk), (None, mk)] { if let Some(b) = series.entry(k).or_default().at(ts) { b.flow += f; } }
                }
            }
            Event::Bbo { bid, bid_qty, ask, ask_qty } => { v.bbo = Some([*bid, *bid_qty, *ask, *ask_qty]); v.fresh = m.recv; }
            Event::Mark { mark, index, funding, next_funding_ms } => {
                (v.mark, v.mark_at) = (Some(*mark), m.recv);
                if index.is_some() { v.index = *index; }
                // the settlement time moved forward: the prediction in force has just been settled
                if let (Some(prev), Some(next)) = (v.next_funding_ms, *next_funding_ms) {
                    if next > prev && v.funding_h.is_some() { v.funding_settled = v.funding_h; }
                }
                if funding.is_some() { v.funding_h = *funding; }
                if next_funding_ms.is_some() { v.next_funding_ms = *next_funding_ms; }
                if mk == Market::Perp { self.update_perp_bars(ex, ts); }
            }
            Event::OpenInterest { oi, .. } => {
                let first = v.oi.is_none();
                v.oi = Some(*oi);
                if first {
                    // ponytail: a venue without OI history gets its first live value as a flat line
                    // back through history, so the cross-venue OI does not jump when it first reports
                    let s = series.entry((Some(ex), mk)).or_default();
                    if seeded.contains(&(ex, mk)) && s.bars.iter().all(|b| b.oi.is_none()) {
                        for b in s.bars.iter_mut() { b.oi = Some(*oi); }
                        self.rebuild_agg(mk);
                        let tfs: Vec<u32> = self.tf.iter().filter(|(_, set)| set.venues.get(&(ex, mk)).is_some_and(|b| b.iter().all(|x| x.oi.is_none()))).map(|(t, _)| *t).collect();
                        for t in tfs {
                            if let Some(b) = self.tf.get_mut(&t).and_then(|s| s.venues.get_mut(&(ex, mk))) { for x in b.iter_mut() { x.oi = Some(*oi); } }
                            self.finish_history_tf(t);
                        }
                        return;
                    }
                }
                if let Some(b) = series.entry((Some(ex), mk)).or_default().at(ts) { b.oi = Some(*oi); }
                let total: f64 = venues.iter().filter(|((_, m2), _)| *m2 == mk).filter_map(|(_, v)| v.oi).sum();
                if let Some(b) = series.entry((None, mk)).or_default().at(ts) { b.oi = Some(total); }
            }
            Event::Liquidation { qty, side, .. } => {
                // Sell = a long was liquidated
                if *side == Side::Sell { v.liq.0 += qty } else { v.liq.1 += qty }
                for k in [(Some(ex), mk), (None, mk)] {
                    if let Some(b) = series.entry(k).or_default().at(ts) {
                        if *side == Side::Sell { b.liq_long += qty } else { b.liq_short += qty }
                    }
                }
            }
            Event::LongShort { kind, ratio, .. } => {
                v.ls.insert(*kind, *ratio);
                if *kind == LsKind::Accounts {
                    if let Some(b) = series.entry((Some(ex), mk)).or_default().at(ts) { b.ls = Some(*ratio); }
                }
            }
            Event::BorrowRate { asset, apr } => { v.borrow_apr.insert(asset.clone(), *apr); }
            Event::Counts { snapshot, bids, asks } => {
                let b = l3.entry((ex, mk)).or_default();
                if *snapshot { b.infer_reset(); }
                for (bid, lv) in [(true, bids), (false, asks)] { for &(px, q, n) in lv.iter() { b.infer_level(bid, px, q, n, ts); } }
                if *snapshot { b.infer_started(); }
            }
            Event::Orders { bids, asks } => { l3.entry((ex, mk)).or_default().exact_snapshot(bids, asks, ts); }
            Event::OrderFill { id, qty } => { if let Some(b) = l3.get_mut(&(ex, mk)) { b.exact_fill(*id, *qty, ts); } }
            // relay mode: the server's closed minute replaces what this app summed from the relayed book
            // updates of the same minute (one source per minute, never both); the cross-venue bar moves by the
            // difference. The forming minute stays the app's own until its record arrives.
            Event::Flow { flow } => {
                if let Some(b) = series.entry((Some(ex), mk)).or_default().at(ts) {
                    let d = *flow - b.flow;
                    b.flow = *flow;
                    if let Some(g) = series.entry((None, mk)).or_default().at(ts) { g.flow += d; }
                }
            }
            // a relay's live recorded minute, once per venue: today's files refetched later hold it too (`add_recorded`)
            Event::Heat { bin, lo, qty } => if recorded_mins.entry((ex, mk, 0)).or_default().insert(ts.div_euclid(BAR_MS) * BAR_MS) {
                heat.entry(mk).or_default().minute(ts, *bin, *lo, qty, k_usdt)
            },
            // the server's closed bar replaces the one summed from the relayed trades (a dropped trade would leave
            // it short); its taker split moves this and every later bar's CVD by the difference
            Event::Bar { o, h, l, c, vol, buy } => {
                let sell = (vol - buy).max(0.0);
                let s = series.entry((Some(ex), mk)).or_default();
                if let Some(b) = s.at(ts) {
                    let (dv, db, ds) = (vol - b.vol, buy - b.buy, sell - b.sell);
                    let d = db - ds;
                    if *vol > 0.0 { (b.o, b.h, b.l, b.c) = (*o, *h, *l, *c); v.last = Some(*c); }
                    (b.vol, b.buy, b.sell) = (*vol, *buy, sell);
                    b.cvd += d;
                    let t = b.t;
                    s.shift_cvd_after(t, d);
                    v.cvd += d;
                    *cvd.entry(mk).or_default() += d;
                    let g = series.entry((None, mk)).or_default();
                    if let Some(b) = g.at(ts) { b.vol += dv; b.buy += db; b.sell += ds; b.cvd += d; g.shift_cvd_after(t, d); }
                }
            }
            // the minute's liquidations as the server recorded them replace the relayed ones of that minute
            Event::Liqs { qty, buy, .. } => {
                let (long, short) = qty.iter().zip(buy).fold((0.0, 0.0), |(l, s), (q, b)| if *b { (l, s + q) } else { (l + q, s) });
                if let Some(b) = series.entry((Some(ex), mk)).or_default().at(ts) {
                    let (dl, ds) = (long - b.liq_long, short - b.liq_short);
                    (b.liq_long, b.liq_short) = (long, short);
                    if let Some(g) = series.entry((None, mk)).or_default().at(ts) { g.liq_long += dl; g.liq_short += ds; }
                }
            }
            Event::FundingSettled { rate } => {
                v.funding_settled = Some(*rate);
                if let Some(b) = series.entry((Some(ex), mk)).or_default().at(ts) { b.funding_settled = Some(*rate); }
            }
            Event::Algo(a) => scan.record(ex, mk, m.recv, std::slice::from_ref(a)),
            _ => {}
        }
        if matches!(m.ev, Event::Trade { .. } | Event::Bbo { .. }) { self.touch_index(mk, ts); }
        if matches!(m.ev, Event::LongShort { kind: LsKind::Accounts, .. }) && mk == Market::Perp {
            let ls = self.weighted(|v| v.ls.get(&LsKind::Accounts).copied());
            if let Some(b) = self.series.entry((None, mk)).or_default().at(ts) { b.ls = ls; }
        }
    }

    /// Whether a venue's book is current: updated within STALE_MS of the freshest venue of the
    /// same market (relative, so a replay or a sleeping Mac does not drop every venue).
    pub fn live(&self, v: &Venue, market: Market) -> bool {
        let newest = self.venues.iter().filter(|((_, m), _)| *m == market).map(|(_, v)| v.fresh).max().unwrap_or(0);
        v.fresh >= newest - STALE_MS
    }

    /// Composite USDT price for `market`: live venue mids weighted by each venue's volume over the
    /// last INDEX_MIN minutes. Stable across venues that sit a few bp apart, unlike a median.
    pub fn index_price(&self, market: Market) -> Option<f64> {
        let (mut num, mut den) = (0.0, 0.0);
        // minutes, not bars: a thin venue's last 60 bars can span hours
        let since = self.series.get(&(None, market)).and_then(|s| s.bars.back()).map_or(i64::MIN, |b| b.t - INDEX_MIN * BAR_MS);
        for ((e, m), v) in self.venues.iter().filter(|((_, m), v)| *m == market && self.live(v, market)) {
            let Some(p) = v.mid() else { continue };
            let w = self.series.get(&(Some(*e), market)).map(|s| s.bars.iter().rev().take_while(|b| b.t > since).map(|b| b.vol).sum::<f64>()).unwrap_or(0.0).max(1e-9);
            num += p * self.usdt(*e, *m) * w;
            den += w;
        }
        (den > 0.0).then(|| num / den)
    }

    fn touch_index(&mut self, market: Market, ts: i64) {
        let Some(p) = self.index_price(market) else { return };
        if let Some(b) = self.series.entry((None, market)).or_default().at(ts) {
            if b.o == 0.0 { b.o = p; b.h = p; b.l = p; }
            b.h = b.h.max(p);
            b.l = b.l.min(p);
            b.c = p;
        }
    }

    fn update_perp_bars(&mut self, ex: Exchange, ts: i64) {
        let basis = self.basis_bps(ex);
        let (funding, settled) = self.venues.get(&(ex, Market::Perp)).map(|v| (v.funding_h, v.funding_settled)).unwrap_or_default();
        if let Some(b) = self.series.entry((Some(ex), Market::Perp)).or_default().at(ts) {
            b.funding_h = funding;
            if settled.is_some() { b.funding_settled = settled; }
            b.basis_bps = basis;
        }
        let (agg_f, agg_s) = (self.funding_oi_weighted(), self.weighted(|v| v.funding_settled));
        let agg_b = median(self.perp_venues().filter_map(|e| self.basis_bps(e)).collect());
        if let Some(b) = self.series.entry((None, Market::Perp)).or_default().at(ts) {
            b.funding_h = agg_f;
            if agg_s.is_some() { b.funding_settled = agg_s; }
            b.basis_bps = agg_b;
        }
    }

    fn perp_venues(&self) -> impl Iterator<Item = Exchange> + '_ {
        self.venues.keys().filter(|(_, m)| *m == Market::Perp).map(|(e, _)| *e)
    }

    /// Set the USD value of one unit of `quote` (fed from a live USDT/USD book).
    pub fn set_fx(&mut self, quote: &'static str, usd: f64) {
        if !(usd.is_finite() && usd > 0.0) || self.fx.insert(quote, usd).is_some() { return }
        // history joined before the first rate was converted at 1.0: a step against the live price.
        // Rounds still loading are left to their own `finish_history`.
        if !self.seeded.is_empty() && self.pending.is_empty() {
            for (_, s) in self.series.iter_mut().filter(|((_, m), _)| *m == Market::Perp) { s.bars.iter_mut().for_each(|b| b.basis_bps = None); }
            self.finish_history();
        }
        for tf in self.tf.iter().filter(|(_, s)| !s.agg.is_empty()).map(|(tf, _)| *tf).collect::<Vec<_>>() {
            for (_, bars) in self.tf.get_mut(&tf).into_iter().flat_map(|s| s.venues.iter_mut()) { bars.iter_mut().for_each(|b| b.basis_bps = None); }
            self.finish_history_tf(tf);
        }
    }

    /// Multiplier that converts a venue's native prices to USDT, the unit of every cross-venue view
    /// (the UI quotes BASE/USDT and most volume is USDT, so the index lines up with USDT trades).
    pub fn usdt(&self, ex: Exchange, market: Market) -> f64 { self.fx.get(quote_of(ex, market)).copied().unwrap_or(1.0) / self.usdt_usd() }

    /// USD value of one USDT (1.0 until the live USDT/USD rate arrives).
    pub fn usdt_usd(&self) -> f64 { self.fx.get("USDT").copied().unwrap_or(1.0) }

    /// Median spot/margin mid across live venues, in USDT.
    pub fn spot_mid(&self) -> Option<f64> {
        median(self.venues.iter().filter(|((_, m), v)| matches!(m, Market::Spot | Market::Margin) && self.live(v, *m))
            .filter_map(|((e, m), v)| Some(v.mid()? * self.usdt(*e, *m))).collect())
    }

    /// Perp mid vs spot mid in basis points (mid, not mark: history basis is close vs close, so
    /// the two join without a step): the venue's own spot book if live, else the cross-venue
    /// median spot. None while the perp book is stale.
    pub fn basis_bps(&self, ex: Exchange) -> Option<f64> {
        let pv = self.venues.get(&(ex, Market::Perp)).filter(|v| self.live(v, Market::Perp))?;
        let perp = pv.mid().or(pv.mark)? * self.usdt(ex, Market::Perp);
        let spot = [Market::Spot, Market::Margin].iter()
            .find_map(|m| Some(self.venues.get(&(ex, *m)).filter(|v| self.live(v, *m))?.mid()? * self.usdt(ex, *m)))
            .or_else(|| self.spot_mid())?;
        Some((perp / spot - 1.0) * 1e4)
    }

    /// Open-interest-weighted predicted hourly funding across perp venues.
    pub fn funding_oi_weighted(&self) -> Option<f64> { self.weighted(|v| v.funding_h) }

    /// Open-interest-weighted settled hourly funding across perp venues.
    pub fn funding_settled_oi_weighted(&self) -> Option<f64> { self.weighted(|v| v.funding_settled) }

    fn weighted(&self, f: impl Fn(&Venue) -> Option<f64>) -> Option<f64> {
        let (mut num, mut den) = (0.0, 0.0);
        for ((e, m), v) in self.venues.iter().filter(|((_, m), _)| *m == Market::Perp) {
            if let (Some(x), Some(w)) = (f(v), v.oi_usd()) { let w = w * self.usdt(*e, *m); num += x * w; den += w; }
        }
        (den > 0.0).then(|| num / den)
    }

    /// Total open interest in base units and USD across perp venues.
    pub fn oi_total(&self) -> (f64, f64) {
        self.venues.iter().filter(|((_, m), _)| *m == Market::Perp)
            .fold((0.0, 0.0), |(b, u), ((e, m), v)| (b + v.oi.unwrap_or(0.0), u + v.oi_usd().unwrap_or(0.0) * self.usdt(*e, *m)))
    }

    pub fn cvd_total(&self, market: Market) -> f64 { self.cvd.get(&market).copied().unwrap_or(0.0) }

    /// Cross-venue mid in USDT: the composite index (see `index_price`).
    pub fn mid(&self, market: Market) -> Option<f64> { self.index_price(market) }

    /// Aggregated book for `market` in USDT: every venue's levels are converted with `usdt()` before
    /// merging (USDT/USD/USDC books otherwise cross by a few bp), then bids binned down and asks
    /// binned up, within `range` of mid.
    /// ponytail: USDC is taken as 1.0 USD unless `set_fx("USDC", ..)` is fed.
    pub fn book(&self, market: Market, bin: f64, range: f64) -> (Vec<Level>, Vec<Level>) {
        self.book_where(market, bin, range, false, |_| true)
    }

    /// `book` restricted to the venues for which `keep` returns true.
    /// With `align`, each venue's book is first scaled so its own mid sits on the cross-venue
    /// mid: depth is then shown relative to each venue's price, so USDT perps and USD/USDC perps
    /// (a few bp apart) stack instead of crossing. Prices are then not directly executable.
    /// The band around the mid (a fraction of it) that every live venue's book of `market` covers on both sides: the
    /// shallowest venue's nearer far edge, at most `cap`, at least 0.1%. A wider band would sum deep books on one
    /// side against venues that stop short (OKX / Bybit BTC show ±0.1-0.4%, Binance ±2%), skewing a bid / ask sum.
    /// Feeds that reach under 0.1% (top-of-book streams) do not narrow it: they held BTC's band at the floor.
    pub fn common_depth(&self, market: Market, cap: f64) -> f64 {
        self.venues.iter().filter(|((_, m), v)| *m == market && self.live(v, market)).filter_map(|(_, v)| {
            let vm = v.book_mid().filter(|m| *m > 0.0)?;
            let (b, a) = (v.book.bids().last()?.0, v.book.asks().last()?.0);
            Some(((vm - b) / vm).min((a - vm) / vm)).filter(|d| *d >= 1e-3)
        }).fold(cap, f64::min).clamp(1e-3, cap.max(1e-3))
    }

    pub fn book_where(&self, market: Market, bin: f64, range: f64, align: bool, keep: impl Fn(Exchange) -> bool) -> (Vec<Level>, Vec<Level>) {
        let Some(mid) = self.mid(market) else { return (vec![], vec![]) };
        let (lo, hi) = (mid * (1.0 - range), mid * (1.0 + range));
        let mut bids: std::collections::BTreeMap<i64, Level> = Default::default();
        let mut asks: std::collections::BTreeMap<i64, Level> = Default::default();
        for ((ex, m), v) in self.venues.iter().filter(|((e, m), v)| *m == market && keep(*e) && self.live(v, market)) {
            let mut k = self.usdt(*ex, *m);
            if align {
                // a crossed or one-sided book has no meaningful mid: leave it out of the aligned view
                let Some(vm) = v.book_mid() else { continue };
                k = mid / vm;
            }
            // every level a venue holds within the range: grouping is local, so a count cap would leave
            // coarse groups (or a deep range) showing only the first few dollars of each book
            for (side, levels, up) in [(&mut bids, v.book.bids().map(|(p, q)| (p * k, q)).take_while(|(p, _)| *p >= lo).collect::<Vec<_>>(), false),
                                        (&mut asks, v.book.asks().map(|(p, q)| (p * k, q)).take_while(|(p, _)| *p <= hi).collect::<Vec<_>>(), true)] {
                for (p, q) in levels {
                    let i = if up { (p / bin).ceil() } else { (p / bin).floor() } as i64;
                    let l = side.entry(i).or_insert_with(|| Level { px: i as f64 * bin, qty: 0.0, by: vec![] });
                    l.qty += q;
                    match l.by.iter_mut().find(|(e, _)| e == ex) { Some(x) => x.1 += q, None => l.by.push((*ex, q)) }
                }
            }
        }
        (bids.into_values().rev().collect(), asks.into_values().collect())
    }

    /// Wall-sized single orders from the order-by-order books (L3) of `market`, aligned to the
    /// composite mid like the heatmap: an order counts once it has rested `min_age_ms` (its own
    /// age, not a window mean, so a wall shows in seconds) and is at least `floor` base units
    /// (`stay` for ids in `shown`). Equal-split orders (`Src::Split`) are not single orders and
    /// never count; the touch (`skip` either side of mid) churns and is left out. Largest first,
    /// two per side.
    #[allow(clippy::too_many_arguments)]
    pub fn order_walls(&self, market: Market, floor: f64, stay: f64, min_age_ms: i64, skip: f64, shown: &[u64], now: i64) -> (Vec<OrderWall>, Vec<OrderWall>) {
        let (mut bids, mut asks) = (vec![], vec![]);
        let Some(mid) = self.mid(market) else { return (bids, asks) };
        for ((ex, m), book) in self.l3.iter().filter(|((_, m), _)| *m == market) {
            let Some(vm) = self.venues.get(&(*ex, *m)).filter(|v| self.live(v, market)).and_then(|v| v.book_mid()) else { continue };
            let k = mid / vm;
            for bid in [true, false] {
                for (px, orders) in book.levels(bid, usize::MAX) {
                    let px = px * k;
                    if (px - mid).abs() <= skip { continue; }
                    for o in orders.iter().filter(|o| o.src != crate::l3::Src::Split && now - o.since >= min_age_ms) {
                        if o.qty < if shown.contains(&o.id) { stay } else { floor } { continue; }
                        let w = OrderWall { ex: *ex, bid, px, qty: o.qty, age_ms: now - o.since, src: o.src, id: o.id };
                        if bid { bids.push(w) } else { asks.push(w) }
                    }
                }
            }
        }
        for s in [&mut bids, &mut asks] { s.sort_by(|x, y| y.qty.total_cmp(&x.qty)); s.truncate(2); }
        (bids, asks)
    }

    /// Announce that history for this venue is being fetched: until `load_history` is called for
    /// it, its trades/marks/OI/liquidations/ratios are queued (books and BBOs apply immediately).
    /// A venue switched off at runtime: its state goes and the cross-venue series are rebuilt
    /// from the venues that remain (the others keep streaming untouched).
    pub fn drop_venue(&mut self, ex: Exchange) {
        self.venues.retain(|(e, _), _| *e != ex);
        self.series.retain(|(e, _), _| *e != Some(ex));
        self.fp.retain(|(e, _), _| *e != Some(ex));
        self.l3.retain(|(e, _), _| *e != ex);
        self.pending.retain(|(e, _), _| *e != ex);
        self.seeded.retain(|(e, _)| *e != ex);
        for set in self.tf.values_mut() { set.venues.retain(|(e, _), _| *e != ex); }
        let tfs: Vec<u32> = self.tf.keys().copied().collect();
        for tf in tfs { self.finish_history_tf(tf); }
        self.finish_history();
    }

    pub fn expect_history(&mut self, ex: Exchange, market: Market) { self.pending.entry((ex, market)).or_default(); }

    /// Seed one venue's series with REST history, then replay its queued live messages.
    /// Call it for every venue passed to `expect_history` (with an empty `History` if the fetch
    /// failed), then call `finish_history` once.
    /// Queued trades inside a complete history minute are already in its kline and are skipped;
    /// the still-forming minute is dropped from history and rebuilt from the live trades.
    pub fn load_history(&mut self, ex: Exchange, market: Market, h: &History) {
        let covered = self.seed_history(ex, market, h);
        for m in self.pending.remove(&(ex, market)).unwrap_or_default() {
            if matches!(m.ev, Event::Trade { .. }) && m.ts.div_euclid(BAR_MS) * BAR_MS <= covered { continue; }
            self.on(&m);
        }
    }

    /// The server's closed minutes of `h` replace the flow of the bars this chart holds, as a live `Event::Flow`
    /// does: never added, so it may run again (today reaches the bars through the history when it is fetched in
    /// time, through `add_recorded` when it arrives later, and when a venue's bars are seeded after it arrived).
    pub fn fold_flow(&mut self, ex: Exchange, market: Market, h: &History) {
        for &(t, f) in &h.flow {
            let Some(b) = self.series.get_mut(&(Some(ex), market)).and_then(|s| { let i = s.bars.binary_search_by_key(&t, |b| b.t).ok()?; s.bars.get_mut(i) }) else { continue };
            let d = f - b.flow;
            b.flow = f;
            if let Some(g) = self.series.get_mut(&(None, market)).and_then(|s| { let i = s.bars.binary_search_by_key(&t, |b| b.t).ok()?; s.bars.get_mut(i) }) { g.flow += d; }
        }
    }

    /// A today that lands after the chart was drawn from the venue's candles: its aggressor split, liquidations and
    /// predicted funding on the venue's closed minutes, replaced and never added. True when a bar changed: call
    /// `finish_history` once after all venues.
    pub fn fold_today(&mut self, ex: Exchange, market: Market, h: &History) -> bool {
        let Some(closed) = h.klines.last().map(|k| k.t) else { return false };
        let Some(s) = self.series.get_mut(&(Some(ex), market)) else { return false };
        let rec = history_bars(&History { klines: h.klines.clone(), liq: h.liq.clone(), funding_pred: h.funding_pred.clone(), ..Default::default() });
        let split: std::collections::HashSet<i64> = h.klines.iter().filter(|k| k.buy.is_some()).map(|k| k.t).collect();
        let (mut shift, mut changed) = (0.0, false);
        for b in s.bars.iter_mut() {
            if b.t <= closed && let Ok(i) = rec.binary_search_by_key(&b.t, |r| r.t) {
                let (r, was) = (&rec[i], b.clone());
                if split.contains(&r.t) {
                    (b.buy, b.sell) = (r.buy, r.sell);
                    b.vol = b.vol.max(r.buy + r.sell);
                    shift += (b.buy - b.sell) - (was.buy - was.sell);
                }
                if r.liq_long + r.liq_short > 0.0 { (b.liq_long, b.liq_short) = (r.liq_long, r.liq_short) }
                b.funding_h = b.funding_h.or(r.funding_h);
                changed |= *b != was;
            }
            b.cvd += shift;
        }
        self.venues.entry((ex, market)).or_default().cvd += shift;
        changed
    }

    /// Returns the open time of the last history minute kept (i64::MIN if none).
    /// The server's recorded heatmap minutes, algo detections and footprint rows (relay mode) behind the live ones: from
    /// the past days at seeding, and from today's files whenever they arrive (`server_hist::today`).
    pub fn add_recorded(&mut self, ex: Exchange, market: Market, h: &History) {
        let k = self.usdt(ex, market);
        self.fold_flow(ex, market, h);
        if !h.heat.is_empty() {
            let seen = self.recorded_mins.entry((ex, market, 0)).or_default();
            let hm = self.heat.entry(market).or_default();
            for (t, bin, lo, q) in &h.heat { if seen.insert(t.div_euclid(BAR_MS) * BAR_MS) { hm.minute(*t, *bin, *lo, q, k); } }
        }
        self.scan.record(ex, market, now_ms(), &h.algo);
        // the kept window, per venue and across venues (in USDT); a minute's rows arrive together, so a minute seen
        // before is skipped whole
        let since = now_ms() - FP_CAP as i64 * BAR_MS;
        let seen_fp = self.recorded_mins.entry((ex, market, 1)).or_default();
        let new: std::collections::HashSet<i64> = h.fp.iter().map(|r| r.0).filter(|t| *t >= since && !seen_fp.contains(t)).collect();
        seen_fp.extend(new.iter().copied());
        for &(t, px, b, s) in h.fp.iter().filter(|r| new.contains(&r.0)) {
            for (key, p) in [((Some(ex), market), px), ((None, market), px * k)] {
                let f = self.fp.entry(key).or_default();
                f.add(t, p, b, Side::Buy);
                f.add(t, p, s, Side::Sell);
            }
        }
    }

    fn seed_history(&mut self, ex: Exchange, market: Market, h: &History) -> i64 {
        self.seeded.insert((ex, market));
        let mut bars = history_bars(h);
        // ponytail: the forming minute's trades before the connect are lost (volume undercounted
        // for that one minute); keeping it instead would double count every queued trade
        if bars.last().is_some_and(|b| b.t + BAR_MS > now_ms()) { bars.pop(); }
        let covered = bars.last().map_or(i64::MIN, |b| b.t);
        let last = bars.last().cloned();
        let offset = self.series.entry((Some(ex), market)).or_default().seed(bars);
        self.add_recorded(ex, market, h);
        let v = self.venues.entry((ex, market)).or_default();
        v.cvd += offset;
        if let Some(b) = last {
            if v.oi.is_none() { v.oi = b.oi; }
            if v.funding_settled.is_none() { v.funding_settled = b.funding_settled; }
            if v.last.is_none() { v.last = Some(b.c); }
        }
        covered
    }

    /// After all `load_history` calls: derive historical basis and rebuild the cross-venue series.
    pub fn finish_history(&mut self) {
        self.rebuild_agg(Market::Spot);
        self.fill_basis();
        self.rebuild_agg(Market::Perp);
    }

    /// Per-venue perp basis for bars that lack it (history): perp close vs the venue's own spot
    /// close at the same minute, else the cross-venue spot close, both in USDT.
    fn fill_basis(&mut self) {
        let spot: HashMap<(Option<Exchange>, i64), f64> = self.series.iter()
            .filter(|((_, m), _)| *m == Market::Spot)
            .flat_map(|((e, m), s)| {
                let k = e.map(|e| self.usdt(e, *m)).unwrap_or(1.0);
                s.bars.iter().map(move |b| ((*e, b.t), b.c * k))
            }).collect();
        let fx: HashMap<Exchange, f64> = Exchange::ALL.iter().map(|e| (*e, self.usdt(*e, Market::Perp))).collect();
        for ((e, m), s) in self.series.iter_mut() {
            let (Some(e), Market::Perp) = (e, m) else { continue };
            for b in s.bars.iter_mut().filter(|b| b.basis_bps.is_none() && b.c > 0.0) {
                if let Some(sp) = spot.get(&(Some(*e), b.t)).or_else(|| spot.get(&(None, b.t))) {
                    b.basis_bps = Some((b.c * fx[e] / sp - 1.0) * 1e4);
                }
            }
        }
    }

    /// Rebuild the cross-venue series for `market` from the venue series: volumes, CVD, OI and
    /// liquidations summed; funding OI-weighted; basis and USD prices as the cross-venue median.
    /// ponytail: live bars append trades in arrival order instead of the median; fine at 1m.
    pub fn rebuild_agg(&mut self, market: Market) {
        let venues: Vec<(f64, Vec<&Bar>)> = self.series.iter()
            .filter_map(|((e, m), s)| Some((self.usdt((*e)?, market), s.bars.iter().collect())).filter(|_| *m == market)).collect();
        let out = combine(venues);
        if let Some(last) = out.last() { self.cvd.insert(market, last.cvd); }
        let s = self.series.entry((None, market)).or_default();
        s.bars = out.into();
        while s.bars.len() > BAR_CAP { s.bars.pop_front(); }
    }

    /// Store one venue's history at timeframe `tf` (minutes); then `finish_history_tf(tf)`.
    pub fn load_history_tf(&mut self, ex: Exchange, market: Market, tf: u32, h: &History) {
        let bars = history_bars_tf(h, tf as i64 * 60_000);
        self.tf.entry(tf).or_default().venues.insert((ex, market), bars);
    }

    /// Derive basis and the cross-venue bars for timeframe `tf` from its venue bars.
    pub fn finish_history_tf(&mut self, tf: u32) {
        let fx: HashMap<Exchange, f64> = Exchange::ALL.iter().map(|e| (*e, self.usdt(*e, Market::Perp))).collect();
        let live_oi: HashMap<Exchange, f64> = self.venues.iter().filter(|((_, m), _)| *m == Market::Perp).filter_map(|((e, _), v)| Some((*e, v.oi?))).collect();
        let Some(set) = self.tf.get_mut(&tf) else { return };
        // same rule as the 1m series: no OI history -> flat at the live value, so no step
        for ((e, m), bars) in set.venues.iter_mut() {
            if *m == Market::Perp && bars.iter().all(|b| b.oi.is_none()) {
                if let Some(oi) = live_oi.get(e) { for b in bars.iter_mut() { b.oi = Some(*oi); } }
            }
        }
        let agg_of = |set: &TfSet, market: Market| combine(set.venues.iter().filter(|((_, m), _)| *m == market)
            .map(|((e, _), b)| (fx[e], b.iter().collect())).collect());
        let spot = agg_of(set, Market::Spot);
        let spot_at: HashMap<(Option<Exchange>, i64), f64> = set.venues.iter().filter(|((_, m), _)| *m == Market::Spot)
            .flat_map(|((e, _), b)| { let k = fx[e]; let e = *e; b.iter().map(move |x| ((Some(e), x.t), x.c * k)) })
            .chain(spot.iter().map(|x| ((None, x.t), x.c))).collect();
        for ((e, m), bars) in set.venues.iter_mut().filter(|((_, m), _)| *m == Market::Perp) {
            let _ = m;
            for b in bars.iter_mut().filter(|b| b.basis_bps.is_none() && b.c > 0.0) {
                if let Some(sp) = spot_at.get(&(Some(*e), b.t)).or_else(|| spot_at.get(&(None, b.t))) {
                    b.basis_bps = Some((b.c * fx[e] / sp - 1.0) * 1e4);
                }
            }
        }
        let perp = agg_of(set, Market::Perp);
        set.agg.insert(Market::Spot, spot);
        set.agg.insert(Market::Perp, perp);
    }

    /// The venue's oldest loaded bar at timeframe `tf` (minutes) and how many bars it holds; None
    /// when nothing is loaded. A scroll-back page ends one bar before it.
    pub fn oldest_bar(&self, ex: Exchange, market: Market, tf: u32) -> Option<(i64, usize)> {
        if tf <= 1 {
            let s = self.series.get(&(Some(ex), market))?;
            return Some((s.bars.front()?.t, s.bars.len()));
        }
        let b = self.tf.get(&tf)?.venues.get(&(ex, market))?;
        Some((b.first()?.t, b.len()))
    }

    /// Scroll-back: put a page of 1m history in front of the venue's loaded bars (their CVD runs on
    /// from the page's). The front is trimmed to `BAR_CAP` as ever, so 1m scroll-back ends at 7 days.
    /// Call `finish_history` once after the pages of all venues.
    // ponytail: raise BAR_CAP, or page older minutes from SQLite, if a longer 1m window matters
    pub fn prepend_history(&mut self, ex: Exchange, market: Market, h: &History) {
        let s = self.series.entry((Some(ex), market)).or_default();
        let offset = s.seed(history_bars(h));
        backfill_oi(s.bars.iter().find_map(|b| b.oi), s.bars.iter_mut());
        self.venues.entry((ex, market)).or_default().cvd += offset;
    }

    /// `prepend_history` at timeframe `tf`: only bars older than the loaded ones are taken, the front
    /// is trimmed to `TF_CAP`. Call `finish_history_tf(tf)` once after the pages of all venues.
    pub fn prepend_history_tf(&mut self, ex: Exchange, market: Market, tf: u32, h: &History) {
        let Some(bars) = self.tf.get_mut(&tf).and_then(|s| s.venues.get_mut(&(ex, market))) else { return };
        let Some(first) = bars.first().map(|b| b.t) else { return };
        let mut older = history_bars_tf(h, tf as i64 * 60_000);
        older.retain(|b| b.t < first);
        let offset = older.last().map_or(0.0, |b| b.cvd);
        for b in bars.iter_mut() { b.cvd += offset; }
        older.append(bars);
        *bars = older;
        backfill_oi(bars.iter().find_map(|b| b.oi), bars.iter_mut());
        bars.drain(..bars.len().saturating_sub(TF_CAP));
    }

    /// One venue's per-minute premium over the composite, in bp: its close (USDT) against the
    /// cross-venue close of the same minute.
    /// ponytail: converts with today's FX rate, fine while USDT/USD moves a few bp a day.
    pub fn premium_bps(&self, ex: Exchange, market: Market) -> Vec<(i64, f64)> {
        let (Some(v), Some(x)) = (self.series.get(&(Some(ex), market)), self.series.get(&(None, market))) else { return vec![] };
        let k = self.usdt(ex, market);
        let idx: HashMap<i64, f64> = x.bars.iter().filter(|b| b.c > 0.0).map(|b| (b.t, b.c)).collect();
        // minutes with a trade only: a quiet venue's carried-forward close is not a price
        v.bars.iter().filter(|b| b.c > 0.0 && b.vol > 0.0).filter_map(|b| Some((b.t, (b.c * k / idx.get(&b.t)? - 1.0) * 1e4))).collect()
    }

    /// Push one heatmap column per spot/perp market. Call about once a second.
    pub fn sample_heatmap(&mut self, now: i64) {
        for market in [Market::Spot, Market::Perp] {
            let Some(mid) = self.mid(market) else { continue };
            // the bin is fixed per market, but re-derived if the first mid it came from was off
            // (a venue's half-loaded book at startup) so bin indices stay small
            let bin = match self.heat.get(&market) {
                Some(h) if h.bin > 0.0 && h.bin > mid * 1e-5 && h.bin < mid * 4e-3 => h.bin,
                _ => { self.heat.remove(&market); nice(mid * 0.0002) }
            };
            let (b, a) = self.book_where(market, bin, HEAT_RANGE, true, |_| true);
            let col = b.iter().chain(a.iter()).map(|l| ((l.px / bin).round() as i64, l.qty as f32)).collect();
            let h = self.heat.entry(market).or_default();
            h.bin = bin;
            h.cols.push_back((now, col));
            if h.cols.len() > HEAT_CAP { h.cols.pop_front(); }
        }
    }

    /// Load saved option stats for `base` (minutes within the bar window); later samples save there.
    pub fn load_opt_hist(&mut self, base: &str) {
        self.opt_base = base.to_string();
        let saved: Vec<(i64, OptStat)> = crate::db::hist_get(&opt_hist_key(base)).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        self.add_opt_hist(saved);
    }

    /// Option stats of past minutes (the db's, the core server's base-days in relay mode): those within the bar
    /// window; a minute already held takes the newer source.
    pub fn add_opt_hist(&mut self, rows: impl IntoIterator<Item = (i64, OptStat)>) {
        let min = now_ms() - BAR_CAP as i64 * BAR_MS;
        self.opt_min.extend(rows.into_iter().filter(|(t, _)| *t >= min));
    }

    /// The option stats at `now`: each the median across the option venues' chains (the core server's minute stats too).
    pub fn opt_stat(&self, now: i64) -> OptStat {
        OptStat { iv30: median(self.chains.values().filter_map(|c| c.iv30(now)).collect()), rr25: median(self.chains.values().filter_map(|c| c.rr25(now)).collect()) }
    }

    /// Sample the option stats into the current minute (every OPT_SAMPLE_MS at most).
    fn sample_opt(&mut self, now: i64) {
        if now - self.opt_at < OPT_SAMPLE_MS { return; }
        self.opt_at = now;
        let st = self.opt_stat(now);
        if st.iv30.is_none() && st.rr25.is_none() { return; }
        self.opt_min.insert(now.div_euclid(BAR_MS) * BAR_MS, st);
        while self.opt_min.len() > BAR_CAP { self.opt_min.pop_first(); }
        if !self.opt_base.is_empty() && now - self.opt_saved >= OPT_SAVE_MS {
            self.opt_saved = now;
            let rows: Vec<(i64, OptStat)> = self.opt_min.iter().map(|(t, s)| (*t, *s)).collect();
            if let Ok(b) = serde_json::to_vec(&rows) { crate::db::hist_put(&opt_hist_key(&self.opt_base), &b); }
        }
    }

    fn on_option(&mut self, m: &Msg) {
        self.on_option_ev(m);
        self.sample_opt(now_ms());
    }

    fn on_option_ev(&mut self, m: &Msg) {
        let o = self.chains.entry(m.ex).or_default().opts.entry(m.symbol.clone()).or_default();
        match &m.ev {
            Event::OptionInfo { expiry_ms, strike, call, .. } => { o.has_info = true; o.expiry_ms = *expiry_ms; o.strike = *strike; o.call = *call; }
            Event::Mark { mark, index, .. } => { o.mark = Some(*mark); if index.is_some() { o.index = *index; } }
            Event::Forward { px } => o.forward = Some(*px),
            Event::Bbo { bid, bid_qty, ask, ask_qty } => {
                o.bid = (*bid > 0.0).then_some((*bid, *bid_qty));
                o.ask = (*ask > 0.0).then_some((*ask, *ask_qty));
            }
            Event::Greeks { mark_iv, bid_iv, ask_iv, delta, gamma, vega, theta } => {
                o.iv = Some(*mark_iv); o.bid_iv = *bid_iv; o.ask_iv = *ask_iv;
                o.delta = *delta; o.gamma = *gamma; o.vega = *vega; o.theta = *theta;
            }
            Event::Trade { px, .. } => o.last = Some(*px),
            _ => {}
        }
    }
}

/// Panic index from the cross-venue perp 1m bars: each component's latest value ranked against the
/// same component at every earlier minute of the window (0 = calmest seen, 1 = most panicked), then
/// averaged. 50 is ordinary for the window, high is fear, low is greed.
/// ponytail: relative to the loaded window (~16 h at start, up to BAR_CAP), so a day-long crash
/// reads as ordinary by its end; anchor to a longer REST history if an absolute level matters.
pub struct Panic { pub score: f64, pub parts: Vec<(&'static str, f64)> }

pub fn panic(bars: &[Bar]) -> Option<Panic> {
    const LONG: usize = 60;
    const SHORT: usize = 15;
    let n = bars.len();
    if n < LONG + 60 { return None; }
    let sum = |i: usize, f: &dyn Fn(&Bar) -> f64| bars[i + 1 - SHORT..=i].iter().map(f).sum::<f64>();
    let ratio = |a: f64, b: f64| (b > 0.0).then(|| a / b);
    // each feature points toward panic: bigger = more fear
    let feats: [(&'static str, &dyn Fn(usize) -> Option<f64>); 6] = [
        ("Price 1h", &|i| ratio(bars[i].c, bars[i - LONG].c).filter(|_| bars[i].c > 0.0).map(|r| 1.0 - r)),
        ("OI 1h", &|i| ratio(bars[i].oi?, bars[i - LONG].oi?).map(|r| 1.0 - r)),
        ("Taker sell 15m", &|i| ratio(sum(i, &|b| b.sell - b.buy), sum(i, &|b| b.buy + b.sell))),
        ("Long liquidations 15m", &|i| ratio(sum(i, &|b| b.liq_long - b.liq_short), sum(i, &|b| b.vol))),
        // live predicted rate only: history carries the settled step line, a different series
        ("Funding (predicted)", &|i| bars[i].funding_h.map(|f| -f)),
        // 1m basis is mostly quote noise; 15m mean
        ("Basis 15m", &|i| { let v: Vec<f64> = bars[i + 1 - SHORT..=i].iter().filter_map(|b| b.basis_bps).collect(); (!v.is_empty()).then(|| -v.iter().sum::<f64>() / v.len() as f64) }),
    ];
    let mut parts = vec![];
    for (name, f) in feats {
        let Some(now) = f(n - 1) else { continue };
        let base: Vec<f64> = (LONG..n - 1).filter_map(|i| f(i)).collect();
        // liquidations have no history: all-zero minutes from REST would rank any live print at 100
        if base.len() < 60 || (name == "Long liquidations 15m" && base.iter().filter(|x| **x != 0.0).count() < 60) { continue; }
        let below = base.iter().filter(|x| **x < now).count() as f64;
        let ties = base.iter().filter(|x| **x == now).count() as f64;
        parts.push((name, (below + ties / 2.0) / base.len() as f64));
    }
    (parts.len() >= 3).then(|| Panic { score: 100.0 * parts.iter().map(|p| p.1).sum::<f64>() / parts.len() as f64, parts })
}

/// 1, 2, 2.5, 5 x 10^k at or above x
pub fn nice(x: f64) -> f64 {
    let m = 10f64.powf(x.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0].iter().map(|k| k * m).find(|v| *v >= x).unwrap_or(10.0 * m)
}

#[cfg(test)]
mod tests {

    #[test]
    fn bar_update_opens_on_first_trade_and_splits_sides() {
        let mut b = super::Bar::default();
        super::bar_update(&mut b, 100.0, 10.0, crate::Side::Buy);
        super::bar_update(&mut b, 90.0, 5.0, crate::Side::Sell);
        assert_eq!((b.o, b.h, b.l, b.c, b.vol, b.buy, b.sell, b.cvd), (100.0, 100.0, 90.0, 90.0, 15.0, 10.0, 5.0, 5.0));
    }

    #[test]
    fn panic_peaks_in_a_crash() {
        use super::*;
        let bar = |t: i64, c: f64, oi: f64, sell: f64| Bar { t, o: c, h: c, l: c, c, vol: 10.0, buy: 10.0 - sell, sell, oi: Some(oi), funding_h: Some((c - 99.0) * 1e-5), basis_bps: Some(c - 98.0), ..Default::default() };
        let mut bars: Vec<Bar> = (0..600).map(|i| bar(i * BAR_MS, 100.0 + (i % 7) as f64 * 0.1, 1000.0 + (i % 5) as f64, 5.0 + (i % 3) as f64 - 1.0)).collect();
        assert!((30.0..70.0).contains(&panic(&bars).unwrap().score));
        for k in 0..60 { bars.push(bar((600 + k) * BAR_MS, 100.0 - k as f64 * 0.1, 1000.0 - k as f64, 9.0)); }
        assert!(panic(&bars).unwrap().score > 90.0);
        for k in 0..60 { bars.push(bar((660 + k) * BAR_MS, 94.0 + k as f64 * 0.2, 940.0 + k as f64 * 2.0, 1.0)); }
        assert!(panic(&bars).unwrap().score < 20.0);
        assert!(panic(&bars[..100]).is_none());
    }

    #[test]
    fn footprint_bins_buys_and_sells_per_minute() {
        let mut f = Footprint::default();
        f.add(60_000, 100.0, 1.0, Side::Buy);
        f.add(60_500, 100.004, 2.0, Side::Sell);
        f.add(120_000, 100.02, 3.0, Side::Buy);
        // late trade into the earlier bar
        f.add(61_000, 100.0, 1.0, Side::Buy);
        assert_eq!(f.bin, 0.01);
        assert_eq!(f.bars.len(), 2);
        assert_eq!(f.bars[0].1[&10000], (2.0, 2.0));
        let all = f.range(0, 180_000);
        assert_eq!((all[&10000], all[&10002]), ((2.0, 2.0), (3.0, 0.0)));
        assert!(f.range(120_000, 180_000).get(&10000).is_none());
        // an older minute (the server's history after live trades) is inserted in order, not dropped
        f.add(0, 100.0, 4.0, Side::Sell);
        assert_eq!(f.bars.iter().map(|b| b.0).collect::<Vec<_>>(), [0, 60_000, 120_000]);
        assert_eq!(f.bars[0].1[&10000], (0.0, 4.0));
        // full: a minute older than all kept is dropped; an older one inside the window still lands in its bar
        let (mut g, t0) = (Footprint::default(), 1_200_000);
        for i in 0..FP_CAP as i64 { g.add(t0 + i * 60_000, 50.0, 1.0, Side::Buy) }
        g.add(0, 50.0, 1.0, Side::Buy);
        assert_eq!((g.bars.len(), g.bars[0].0), (FP_CAP, t0));
        g.add(t0 + 30_000, 50.0, 1.0, Side::Sell);
        assert_eq!((g.bars.len(), g.bars[0].0, g.bars[0].1[&10000]), (FP_CAP, t0, (1.0, 1.0)));
    }

    // the implementation before Levels (a cloned near Book per update): the equivalence reference
    use super::{band, Book, Flow, FLOW_BAND};
    /// Flow between two states of one venue's book. Only prices inside both books' ranges count: a
    /// top-N snapshot says nothing about levels beyond its deepest one. None when the books share too few prices (a resubscribe, a regroup
    /// like Hyperliquid's sig-figs switch), which is a reset, not flow.
    /// The part of `b` within `band` of its mid, as its own book (what `book_flow` needs from the
    /// previous state, without cloning a full-depth book on every update).
    fn near_ref(b: &Book, band: f64) -> Book {
        let mut out = Book::default();
        if let (Some((bb, _)), Some((ba, _))) = (b.best_bid(), b.best_ask()) {
            let mid = (bb + ba) / 2.0;
            let bids: Vec<_> = b.bids().take_while(|l| l.0 >= mid * (1.0 - band)).collect();
            let asks: Vec<_> = b.asks().take_while(|l| l.0 <= mid * (1.0 + band)).collect();
            out.apply(true, &bids, &asks);
        }
        out
    }

    /// Applies one update to a venue's book and returns the flow it made: `Agg::on` and the core server's shard
    /// both feed `book_flow` through here, so the stored series is the client's.
    fn apply_flow_ref(book: &mut Book, snapshot: bool, bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Option<Flow> {
        // 2x the band so the trimmed copy still reaches past the band edge
        let before = near_ref(book, FLOW_BAND * 2.0);
        book.apply(snapshot, bids, asks);
        book_flow_ref(&before, book)
    }

    fn book_flow_ref(old: &Book, new: &Book) -> Option<Flow> {
        let ((ob, obq), (oa, oaq)) = (old.best_bid()?, old.best_ask()?);
        let ((nb, nbq), (na, naq)) = (new.best_bid()?, new.best_ask()?);
        if !(ob < oa && nb < na) { return None; }
        let mid = (ob + oa) / 2.0;
        let mut f = Flow {
            ofi: if nb >= ob { nbq } else { 0.0 } - if nb <= ob { obq } else { 0.0 } - if na <= oa { naq } else { 0.0 } + if na >= oa { oaq } else { 0.0 },
            ..Default::default()
        };
        // the far end of the BTreeMap, not `bids().last()`: that walks every level of a full-depth book
        let deepest = |b: &Book, bid: bool| if bid { b.bids.deepest() } else { b.asks.deepest() };
        let (mut seen, mut shared) = (0usize, 0usize);
        for bid in [true, false] {
            let (Some(od), Some(nd)) = (deepest(old, bid), deepest(new, bid)) else { continue };
            // open toward the touch: a new best bid above the old mid must count as an add, or its later
            // removal shows up alone and every up-move reads as pulled bids
            let (lo, hi) = if bid { ((mid * (1.0 - FLOW_BAND)).max(od).max(nd), f64::INFINITY) } else { (0.0, (mid * (1.0 + FLOW_BAND)).min(od).min(nd)) };
            let (o, n) = if bid { (band(old.bids(), lo, hi), band(new.bids(), lo, hi)) } else { (band(old.asks(), lo, hi), band(new.asks(), lo, hi)) };
            seen += n.len();
            // both run in the side's price order: a merge pairs equal prices (no hashing per update)
            let ahead = |a: f64, b: f64| if bid { a > b } else { a < b };
            let (mut i, mut j, mut add, mut rm) = (0, 0, 0.0, 0.0);
            while i < o.len() || j < n.len() {
                let d = match (o.get(i), n.get(j)) {
                    (Some(x), Some(y)) if x.0 == y.0 => { shared += 1; (i, j) = (i + 1, j + 1); y.1 - x.1 }
                    (Some(x), Some(y)) if ahead(x.0, y.0) => { i += 1; -x.1 }
                    (Some(x), None) => { i += 1; -x.1 }
                    (_, Some(y)) => { j += 1; y.1 }
                    (None, None) => unreachable!(),
                };
                if d > 0.0 { add += d } else { rm -= d }
            }
            if bid { f.add_bid = add; f.rm_bid = rm } else { f.add_ask = add; f.rm_ask = rm }
        }
        (seen > 0 && shared * 2 >= seen).then_some(f)
    }


    /// delta_flow (deltas) and Levels::near + flow (snapshots) == the cloned-Book implementation, bit for bit, over
    /// random snapshots and deltas (prices named twice in one update, qtys re-sent unchanged, band edges set by the
    /// band and by the book's depth all occur)
    #[test]
    fn apply_flow_matches_the_cloned_book_reference() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
        let (mut a, mut b) = (Book::default(), Book::default());
        let (mut flows, mut nones) = (0, 0);
        for step in 0..20_000 {
            // a touch that moves a few ticks around 100 (bids at or below it, asks above): flow most steps, resets on the snapshots
            let touch = 100.0 + (rnd() % 5) as f64 * 0.01;
            let lv = |r: &mut dyn FnMut() -> u64, bid: bool| -> Vec<(f64, f64)> {
                (0..1 + r() % 12).map(|_| {
                    let k = (r() % 60) as f64 * 0.01;
                    let px = if bid { touch - k } else { touch + 0.01 + k };
                    ((px * 100.0).round() / 100.0, if r() % 4 == 0 { 0.0 } else { (1 + r() % 50) as f64 * 0.1 })
                }).collect()
            };
            let snapshot = step % 500 == 0;
            let (bids, asks) = (lv(&mut rnd, true), lv(&mut rnd, false));
            // levels the other side now crosses are deleted, as a venue's book never crosses
            let (bb, ba) = (bids.iter().map(|l| l.0).fold(0.0, f64::max), asks.iter().map(|l| l.0).fold(f64::MAX, f64::min));
            let (bids, asks): (Vec<_>, Vec<_>) = (bids.into_iter().chain(a.bids().filter(|l| l.0 >= ba).map(|l| (l.0, 0.0))).collect(),
                asks.into_iter().chain(a.asks().filter(|l| l.0 <= bb).map(|l| (l.0, 0.0))).collect());
            let (x, y) = (super::apply_flow(&mut a, snapshot, &bids, &asks), apply_flow_ref(&mut b, snapshot, &bids, &asks));
            let bits = |f: Option<Flow>| f.map(|f| [f.add_bid, f.add_ask, f.rm_bid, f.rm_ask, f.ofi].map(f64::to_bits));
            assert_eq!(bits(x), bits(y), "step {step}");
            if x.is_some() { flows += 1 } else { nones += 1 }
        }
        assert!(flows > 1000 && nones > 10, "{flows} flows, {nones} resets");
    }

    /// The delta path's corners against the reference: a delta on an empty book, a price named twice (qty before the
    /// first, after the last), a touch outside 2x the band (the copy is empty: no flow), a side emptied, a reset
    /// (too few shared prices), and a deep book whose band edge is the band, not its depth.
    #[test]
    fn delta_flow_corners_match_the_reference() {
        let bits = |f: Option<Flow>| f.map(|f| [f.add_bid, f.add_ask, f.rm_bid, f.rm_ask, f.ofi].map(f64::to_bits));
        let (mut a, mut b) = (Book::default(), Book::default());
        let mut both = |snapshot: bool, bids: &[(f64, f64)], asks: &[(f64, f64)]| {
            let (x, y) = (super::apply_flow(&mut a, snapshot, bids, asks), apply_flow_ref(&mut b, snapshot, bids, asks));
            assert_eq!(bits(x), bits(y), "{snapshot} {bids:?} {asks:?}");
            assert!(a.bids().eq(b.bids()) && a.asks().eq(b.asks()));
            x
        };
        assert_eq!(both(false, &[(100.0, 1.0)], &[(101.0, 1.0)]), None);
        // a deep book: 2% each side at 1 cent, far past the 0.25% band
        let deep: Vec<(f64, f64)> = (1..=200).map(|i| (100.0 - i as f64 * 0.01, 1.0 + i as f64 * 0.01)).collect();
        let deep_a: Vec<(f64, f64)> = (1..=200).map(|i| (100.0 + i as f64 * 0.01, 2.0 + i as f64 * 0.01)).collect();
        both(true, &deep, &deep_a);
        // named twice: 99.98 ends at 3.5 (was 1.02); 100.1 added then deleted; 99.5 re-sent unchanged; 101.5 is deleted
        assert!(both(false, &[(99.98, 0.7), (99.98, 3.5), (99.5, 1.5), (100.1, 2.0), (100.1, 0.0)], &[(101.5, 0.0), (100.01, 2.5)]).is_some());
        // levels past the band do not count
        assert_eq!(both(false, &[(98.5, 9.0)], &[(101.9, 9.0)]), Some(Flow { ofi: 0.0, ..Default::default() }));
        // a reset: every band price replaced by one half a tick off, both sides
        let shift = |sign: f64| (1..=30).map(|i| (100.0 + sign * i as f64 * 0.01, 0.0)).chain((1..=30).map(|i| (100.0 + sign * i as f64 * 0.01 + sign * 0.005, 1.0))).collect::<Vec<_>>();
        assert_eq!(both(false, &shift(-1.0), &shift(1.0)), None);
        // a touch outside 2x the band: no flow, the book still applies
        both(true, &[(90.0, 1.0)], &[(110.0, 1.0)]);
        assert_eq!(both(false, &[(90.5, 1.0)], &[]), None);
        // a side emptied
        both(true, &[(100.0, 1.0)], &[(100.1, 1.0)]);
        assert_eq!(both(false, &[(100.0, 0.0)], &[]), None);
        assert_eq!(a.depth(), (0, 1));
    }

    /// Snapshots against the reference, bit for bit, with the book equal to one built from the snapshot alone: 20-level
    /// best-first ladders (`snapshot_flow`, `Book::apply` keeping named prices in place), the same with bids reversed, a
    /// price named twice and a deletion (the band copy; asks kept in place, bids cleared), an empty side, and deltas
    /// between them.
    #[test]
    fn snapshot_flow_matches_the_reference() {
        let mut seed = 0x2545f4914f6cdd1du64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
        let bits = |f: Option<Flow>| f.map(|f| [f.add_bid, f.add_ask, f.rm_bid, f.rm_ask, f.ofi].map(f64::to_bits));
        let (mut a, mut b) = (Book::default(), Book::default());
        let mut fast = 0;
        for step in 0..8_000 {
            let touch = 100.0 + (rnd() % 7) as f64 * 0.01;
            // a quarter of the ladder's levels missing (snapshots), or a third of them named (deltas, a quarter deleting)
            let ladder = |r: &mut dyn FnMut() -> u64, bid: bool, delta: bool| -> Vec<(f64, f64)> {
                let mut out = vec![];
                for k in 0..20 {
                    if !(if delta { r() % 3 == 0 } else { r() % 4 != 0 }) { continue }
                    let px = if bid { touch - k as f64 * 0.01 } else { touch + 0.01 + k as f64 * 0.01 };
                    out.push(((px * 100.0).round() / 100.0, if delta && r() % 4 == 0 { 0.0 } else { (1 + r() % 50) as f64 * 0.1 }));
                }
                out
            };
            let kind = step % 4;
            let (mut bids, mut asks) = (ladder(&mut rnd, true, kind == 3), ladder(&mut rnd, false, kind == 3));
            match kind {
                2 => {
                    bids.reverse();
                    if let Some(&(p, _)) = asks.first() { asks.insert(0, (p, 9.9)) }
                    asks.push((touch + 0.5, 0.0));
                }
                3 => {
                    // levels the other side now crosses are deleted, as a venue's book never crosses
                    let (bb, ba) = (bids.iter().map(|l| l.0).fold(0.0, f64::max), asks.iter().map(|l| l.0).fold(f64::MAX, f64::min));
                    bids.extend(a.bids().filter(|l| l.0 >= ba).map(|l| (l.0, 0.0)));
                    asks.extend(a.asks().filter(|l| l.0 <= bb).map(|l| (l.0, 0.0)));
                }
                _ => if step % 97 == 0 { asks.clear() },
            }
            let snapshot = kind != 3;
            let (x, y) = (super::apply_flow(&mut a, snapshot, &bids, &asks), apply_flow_ref(&mut b, snapshot, &bids, &asks));
            assert_eq!(bits(x), bits(y), "step {step}");
            assert!(a.bids().eq(b.bids()) && a.asks().eq(b.asks()), "step {step}");
            if snapshot {
                let mut fresh = Book::default();
                fresh.apply(true, &bids, &asks);
                assert!(a.bids().eq(fresh.bids()) && a.asks().eq(fresh.asks()), "step {step}");
            }
            if kind < 2 && x.is_some() { fast += 1 }
        }
        assert!(fast > 1000, "{fast} best-first snapshots with flow");
    }

    #[test]
    fn book_flow_splits_adds_cancels_and_fills() {
        use super::*;
        let book = |b: &[(f64, f64)], a: &[(f64, f64)]| { let mut x = Book::default(); x.apply(true, b, a); x };
        let old = book(&[(100.0, 5.0), (99.9, 3.0), (99.8, 1.0)], &[(100.1, 4.0), (100.2, 2.0), (100.3, 1.0)]);
        // bid 100 shrinks 5 -> 1, 99.9 grows by 2; ask 100.2 pulled
        let new = book(&[(100.0, 1.0), (99.9, 5.0), (99.8, 1.0)], &[(100.1, 4.0), (100.3, 1.0)]);
        let f = book_flow(&old, &new).unwrap();
        assert_eq!((f.add_bid, f.rm_bid, f.add_ask, f.rm_ask), (2.0, 4.0, 0.0, 2.0));
        // 3 sold into the bids that bar: of the 4 removed, 1 was cancelled
        let bar = Bar { sell: 3.0, flow: f, ..Default::default() };
        assert_eq!(bar.book_net(), (1.0, -2.0));
        // same best prices: OFI = bid qty change - ask qty change = (1 - 5) - (4 - 4)
        assert_eq!(f.ofi, -4.0);
        // a regrouped book shares no prices: a reset, not flow
        let regrouped = book(&[(99.95, 9.0), (99.85, 9.0)], &[(100.15, 9.0), (100.25, 9.0)]);
        assert!(book_flow(&old, &regrouped).is_none());
    }

    #[test]
    fn aligned_book_never_crosses_on_a_stale_bbo() {
        let mut a = Agg::default();
        let m = |ex, ev| Msg { ex, market: Market::Perp, symbol: "X".into(), ts: 1, recv: 1, ev, by: None };
        let book = |b: f64, k: f64| Event::Book { snapshot: true, bids: vec![(b, 1.0)], asks: vec![(k, 1.0)] };
        a.on(&m(Exchange::Bybit, book(100.0, 100.2)));
        // a newer BBO far above the book snapshot (the BBO stream runs ahead of depth)
        a.on(&m(Exchange::Bybit, Event::Bbo { bid: 101.0, bid_qty: 1.0, ask: 101.2, ask_qty: 1.0 }));
        a.on(&m(Exchange::Okx, book(100.05, 100.15)));
        // a crossed venue book is left out entirely
        a.on(&m(Exchange::Gate, book(100.5, 100.0)));
        let (bids, asks) = a.book_where(Market::Perp, 0.01, 0.05, true, |_| true);
        let (bb, ba) = (bids[0].px, asks[0].px);
        assert!(bb < ba, "crossed: bid {bb} ask {ba}");
        assert!(bids.iter().chain(asks.iter()).all(|l| l.by.iter().all(|(e, _)| *e != Exchange::Gate)));
    }

    use super::*;

    fn msg(ex: Exchange, market: Market, symbol: &str, ts: i64, ev: Event) -> Msg {
        Msg { ex, market, symbol: symbol.into(), ts, recv: ts, ev, by: None }
    }

    #[test]
    fn cvd_bars_and_carry_forward() {
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0, Event::Trade { px: 100.0, qty: 2.0, side: Side::Buy }));
        a.on(&msg(Exchange::Bybit, Market::Perp, "X", t0 + 1, Event::Trade { px: 101.0, qty: 0.5, side: Side::Sell }));
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0 + 2, Event::OpenInterest { oi: 10.0, oi_usd: None }));
        a.on(&msg(Exchange::Bybit, Market::Perp, "X", t0 + 3, Event::OpenInterest { oi: 5.0, oi_usd: None }));
        // next minute: one sell on binance
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0 + BAR_MS, Event::Trade { px: 99.0, qty: 1.0, side: Side::Sell }));
        let s = &a.series[&(None, Market::Perp)].bars;
        assert_eq!(s.len(), 2);
        // composite: Binance 100 (vol 2) and Bybit 101 (vol 0.5) -> 100.2
        assert_eq!((s[0].o, s[0].l, s[0].buy, s[0].sell, s[0].cvd), (100.0, 100.0, 2.0, 0.5, 1.5));
        assert!((s[0].c - 100.2).abs() < 1e-9 && (s[0].h - 100.2).abs() < 1e-9);
        assert_eq!(s[0].oi, Some(15.0));
        assert!((s[1].o - 100.2).abs() < 1e-9);
        assert_eq!((s[1].cvd, s[1].oi), (0.5, Some(15.0)));
        assert_eq!(a.cvd_total(Market::Perp), 0.5);
        assert_eq!(a.venues[&(Exchange::Binance, Market::Perp)].cvd, 1.0);
    }

    #[test]
    fn funding_weighting_and_basis() {
        let mut a = Agg::default();
        let ev = |f: f64| Event::Mark { mark: 100.0, index: None, funding: Some(f), next_funding_ms: None };
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 1, ev(0.0001)));
        a.on(&msg(Exchange::Bybit, Market::Perp, "X", 1, ev(0.0004)));
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 2, Event::OpenInterest { oi: 3.0, oi_usd: None }));
        a.on(&msg(Exchange::Bybit, Market::Perp, "X", 2, Event::OpenInterest { oi: 1.0, oi_usd: None }));
        assert!((a.funding_oi_weighted().unwrap() - 0.000175).abs() < 1e-12);
        a.on(&msg(Exchange::Binance, Market::Spot, "X", 3, Event::Bbo { bid: 99.9, bid_qty: 1.0, ask: 100.1, ask_qty: 1.0 }));
        assert!(a.basis_bps(Exchange::Binance).unwrap().abs() < 1e-9);
        // Bybit has no spot venue here: falls back to the cross-venue spot median (100.0)
        assert!(a.basis_bps(Exchange::Bybit).unwrap().abs() < 1e-9);
    }

    #[test]
    fn common_depth_is_the_shallowest_venues_reach() {
        let mut a = Agg::default();
        // Binance reaches 2% on both sides, OKX 0.2% under the mid and 1% over it: the shared band is 0.2%
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(99.9, 1.0), (98.0, 1.0)], asks: vec![(100.1, 1.0), (102.0, 1.0)] }));
        a.on(&msg(Exchange::Okx, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(99.9, 1.0), (99.8, 1.0)], asks: vec![(100.1, 1.0), (101.0, 1.0)] }));
        assert!((a.common_depth(Market::Perp, 0.005) - 0.002).abs() < 1e-9, "{}", a.common_depth(Market::Perp, 0.005));
        // capped; a top-of-book feed (0.02% deep) does not narrow it
        assert_eq!(a.common_depth(Market::Perp, 0.001), 0.001);
        a.on(&msg(Exchange::Bybit, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(99.99, 1.0), (99.98, 1.0)], asks: vec![(100.01, 1.0), (100.02, 1.0)] }));
        assert!((a.common_depth(Market::Perp, 0.005) - 0.002).abs() < 1e-9);
        assert_eq!(a.common_depth(Market::Spot, 0.005), 0.005);
    }

    #[test]
    fn aggregated_book_bins_and_splits() {
        let mut a = Agg::default();
        a.on(&msg(Exchange::Binance, Market::Spot, "X", 1, Event::Book { snapshot: true, bids: vec![(99.4, 1.0), (98.6, 2.0)], asks: vec![(100.6, 1.0)] }));
        a.on(&msg(Exchange::Okx, Market::Spot, "X", 1, Event::Book { snapshot: true, bids: vec![(99.2, 3.0)], asks: vec![(100.2, 4.0)] }));
        let (b, k) = a.book(Market::Spot, 1.0, 0.05);
        assert_eq!(b[0].px, 99.0);
        assert_eq!(b[0].qty, 4.0);
        assert_eq!(b[0].by.len(), 2);
        assert_eq!(k[0].px, 101.0);
        assert_eq!(k[0].qty, 5.0);
    }

    #[test]
    fn option_iv30_and_rr25() {
        let day = 86_400_000;
        let mut c = Chain::default();
        // 15d ATM 0.5; 35d ATM 0.6 with wings: 25d call 0.55, 25d put 0.65 (the 10-delta put ignored)
        for (sym, d, strike, call, iv, delta) in [("a", 15, 100.0, true, 0.5, 0.5), ("b", 35, 100.0, true, 0.6, 0.5), ("c", 35, 110.0, true, 0.55, 0.26),
                                                  ("d", 35, 90.0, false, 0.65, -0.24), ("e", 35, 80.0, false, 0.8, -0.1)] {
            c.opts.insert(sym.into(), Opt { has_info: true, expiry_ms: d * day, strike, call, iv: Some(iv), delta, index: Some(100.0), ..Default::default() });
        }
        // total variance three quarters of the way from 15d to 35d
        let want = ((0.25 * 15.0 * 0.25 + 0.36 * 35.0 * 0.75) / 30.0f64).sqrt();
        assert!((c.iv30(0).unwrap() - want).abs() < 1e-12);
        assert!((c.rr25(0).unwrap() + 0.10).abs() < 1e-12);
        // past 35d: the last expiry alone; a day before 15d expires it no longer counts
        assert_eq!(c.iv30(14 * day + 1), Some(0.6));
    }

    #[test]
    fn parity_forward_and_atm() {
        let mut a = Agg::default();
        let exp = 2_000_000_000_000;
        for (sym, strike, call, mark) in [("C90", 90.0, true, 14.0), ("P90", 90.0, false, 3.0), ("C100", 100.0, true, 7.0), ("P100", 100.0, false, 6.0)] {
            a.on(&msg(Exchange::Gate, Market::Option, sym, 1, Event::OptionInfo { underlying: "X".into(), expiry_ms: exp, strike, call }));
            a.on(&msg(Exchange::Gate, Market::Option, sym, 2, Event::Mark { mark, index: Some(100.0), funding: None, next_funding_ms: None }));
            a.on(&msg(Exchange::Gate, Market::Option, sym, 2, Event::Greeks { mark_iv: if strike == 100.0 { 0.5 } else { 0.6 }, bid_iv: None, ask_iv: None, delta: 0.0, gamma: 0.0, vega: 0.0, theta: 0.0 }));
        }
        let e = &a.chains[&Exchange::Gate].expiries()[0];
        // parity: 90 + 14 - 3 = 101, 100 + 7 - 6 = 101
        assert_eq!((e.forward, e.forward_src, e.atm_strike, e.atm_iv), (Some(101.0), "parity", 100.0, Some(0.5)));
    }

    #[test]
    fn fx_uncrosses_mixed_quote_books() {
        let mut a = Agg::default();
        // USDT trades at 0.9995 USD: 100.00 USDT == 99.95 USD
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(100.0, 1.0)], asks: vec![(100.02, 1.0)] }));
        a.on(&msg(Exchange::Kraken, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(99.96, 1.0)], asks: vec![(99.98, 1.0)] }));
        let crossed = |a: &Agg| { let (b, k) = a.book(Market::Perp, 0.001, 0.05); b[0].px > k[0].px };
        assert!(crossed(&a));
        a.set_fx("USDT", 0.9995);
        assert!(!crossed(&a));
        // the cross-venue unit is USDT: USDT venues pass through, USD venues are scaled up
        assert_eq!(a.usdt(Exchange::Binance, Market::Perp), 1.0);
        assert!((a.usdt(Exchange::Kraken, Market::Perp) - 1.0 / 0.9995).abs() < 1e-12);
        assert_eq!(quote_of(Exchange::Deribit, Market::Perp), "USD");
    }

    #[test]
    fn first_rate_converts_the_history_loaded_before_it() {
        let mut a = Agg::default();
        let h = History { klines: (0..3).map(|i| Kline { t: 60_000_000 + i * BAR_MS, o: 100.0, h: 101.0, l: 99.0, c: 100.0, vol: 1.0, buy: None }).collect(), ..Default::default() };
        for (ex, market) in [(Exchange::Hyperliquid, Market::Perp), (Exchange::Binance, Market::Spot)] {
            a.load_history(ex, market, &h);
            a.load_history_tf(ex, market, 5, &h);
        }
        a.finish_history();
        a.finish_history_tf(5);
        a.set_fx("USDT", 0.999);
        let want = 100.0 / 0.999;
        let ok = |b: &Bar| (b.c - want).abs() < 1e-9 && (b.basis_bps.unwrap() - (want / 100.0 - 1.0) * 1e4).abs() < 1e-6;
        assert!(a.series[&(None, Market::Perp)].bars.iter().all(ok));
        assert!(a.tf[&5].agg[&Market::Perp].iter().all(ok));
        assert_eq!(a.series[&(Some(Exchange::Hyperliquid), Market::Perp)].bars[0].c, 100.0);

        // a round still loading is not joined early
        let mut a = Agg::default();
        a.expect_history(Exchange::Binance, Market::Spot);
        a.load_history(Exchange::Hyperliquid, Market::Perp, &h);
        a.set_fx("USDT", 0.999);
        assert!(!a.series.contains_key(&(None, Market::Perp)));
    }

    #[test]
    fn history_seeds_bars_and_continues_live() {
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |i: i64, c: f64, buy: Option<f64>| Kline { t: t0 + i * BAR_MS, o: c, h: c + 1.0, l: c - 1.0, c, vol: 10.0, buy };
        let h = History {
            klines: vec![k(0, 100.0, Some(7.0)), k(1, 101.0, Some(2.0)), k(2, 102.0, Some(5.0))],
            oi: vec![(t0 - 1, 50.0), (t0 + 2 * BAR_MS, 60.0)],
            funding: vec![(t0, 0.0001)],
            ..Default::default()
        };
        // live trade arrives in the last history minute before history is loaded
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0 + 2 * BAR_MS + 5, Event::Trade { px: 102.5, qty: 1.0, side: Side::Buy }));
        a.load_history(Exchange::Binance, Market::Perp, &h);
        a.finish_history();
        let s = &a.series[&(Some(Exchange::Binance), Market::Perp)].bars;
        // history cvd: +4, -6 -> -2 (minute 2 is covered by the live bar and dropped from history)
        assert_eq!(s.iter().map(|b| b.cvd).collect::<Vec<_>>(), vec![4.0, -2.0, -1.0]);
        assert_eq!(s[0].oi, Some(50.0));
        assert_eq!((s[1].funding_settled, s[1].funding_h), (Some(0.0001), None));
        assert_eq!(a.venues[&(Exchange::Binance, Market::Perp)].cvd, -1.0);
        // cross-venue series rebuilt from the venue series, then live trades continue from it
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0 + 3 * BAR_MS, Event::Trade { px: 103.0, qty: 2.0, side: Side::Sell }));
        let g = &a.series[&(None, Market::Perp)].bars;
        assert_eq!(g.iter().map(|b| b.cvd).collect::<Vec<_>>(), vec![4.0, -2.0, -1.0, -3.0]);
        assert_eq!(a.cvd_total(Market::Perp), -3.0);
    }

    #[test]
    fn history_taker_split_and_basis() {
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |i: i64, c: f64| Kline { t: t0 + i * BAR_MS, o: c, h: c, l: c, c, vol: 10.0, buy: None };
        a.load_history(Exchange::Okx, Market::Spot, &History { klines: vec![k(0, 100.0), k(1, 100.0)], ..Default::default() });
        a.load_history(Exchange::Okx, Market::Perp, &History {
            klines: vec![k(0, 100.5), k(1, 99.0)],
            taker: vec![(t0, 6.0, 4.0)],
            ..Default::default()
        });
        a.finish_history();
        let s = &a.series[&(Some(Exchange::Okx), Market::Perp)].bars;
        assert_eq!((s[0].buy, s[0].sell, s[0].cvd, s[1].cvd), (6.0, 4.0, 2.0, 2.0));
        assert!((s[0].basis_bps.unwrap() - 50.0).abs() < 1e-9);
        assert!((a.series[&(None, Market::Perp)].bars[1].basis_bps.unwrap() + 100.0).abs() < 1e-9);
    }

    #[test]
    fn live_waits_for_history_and_oi_backfills() {
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |i: i64| Kline { t: t0 + i * BAR_MS, o: 1.0, h: 1.0, l: 1.0, c: 1.0, vol: 1.0, buy: Some(1.0) };
        a.expect_history(Exchange::Gate, Market::Perp);
        a.expect_history(Exchange::Mexc, Market::Perp);
        // an old-stamped live trade arrives first: it must not cut off the history after it, and
        // its minute is complete in history, so the kline already holds it (not added twice)
        a.on(&msg(Exchange::Gate, Market::Perp, "X", t0 + BAR_MS, Event::Trade { px: 1.0, qty: 5.0, side: Side::Sell }));
        a.load_history(Exchange::Gate, Market::Perp, &History { klines: (0..4).map(k).collect(), oi: vec![(t0, 10.0)], ..Default::default() });
        a.load_history(Exchange::Mexc, Market::Perp, &History { klines: (0..4).map(k).collect(), ..Default::default() });
        a.finish_history();
        let g = &a.series[&(Some(Exchange::Gate), Market::Perp)].bars;
        assert_eq!(g.len(), 4);
        assert_eq!(g.iter().map(|b| b.cvd).collect::<Vec<_>>(), vec![1.0, 2.0, 3.0, 4.0]);
        assert!(g.iter().all(|b| b.oi == Some(10.0)));
        // MEXC has no OI history: its first live OI backfills, and the aggregate has no jump
        assert_eq!(a.series[&(None, Market::Perp)].bars[0].oi, Some(10.0));
        a.on(&msg(Exchange::Mexc, Market::Perp, "X", t0 + 3 * BAR_MS, Event::OpenInterest { oi: 7.0, oi_usd: None }));
        assert!(a.series[&(None, Market::Perp)].bars.iter().all(|b| b.oi == Some(17.0)));
    }

    #[test]
    fn settlement_turns_prediction_into_settled() {
        let mut a = Agg::default();
        let mk = |f: f64, next: i64| Event::Mark { mark: 100.0, index: None, funding: Some(f), next_funding_ms: Some(next) };
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 1, mk(0.0001, 1000)));
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 2, mk(0.0002, 1000)));
        assert_eq!(a.venues[&(Exchange::Binance, Market::Perp)].funding_settled, None);
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 3, mk(0.00005, 2000)));
        let v = &a.venues[&(Exchange::Binance, Market::Perp)];
        assert_eq!((v.funding_settled, v.funding_h), (Some(0.0002), Some(0.00005)));
    }

    #[test]
    fn aligned_book_stacks_dislocated_venues() {
        let mut a = Agg::default();
        // two venues 20 bp apart: raw merge crosses, aligned merge does not
        a.on(&msg(Exchange::Binance, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(99.99, 1.0)], asks: vec![(100.01, 1.0)] }));
        a.on(&msg(Exchange::Kraken, Market::Perp, "X", 1, Event::Book { snapshot: true, bids: vec![(100.19, 2.0)], asks: vec![(100.21, 2.0)] }));
        let (b, k) = a.book(Market::Perp, 0.01, 0.05);
        assert!(b[0].px > k[0].px);
        let (b, k) = a.book_where(Market::Perp, 0.01, 0.05, true, |_| true);
        assert!(b[0].px < k[0].px);
        assert_eq!(b.iter().chain(k.iter()).map(|l| l.qty).sum::<f64>(), 6.0);
    }

    #[test]
    fn timeframe_history_builds_cross_venue_bars() {
        let mut a = Agg::default();
        let h = 3_600_000;
        let k = |i: i64, c: f64| Kline { t: 500 * h + i * h, o: c, h: c, l: c, c, vol: 2.0, buy: Some(1.5) };
        a.load_history_tf(Exchange::Binance, Market::Perp, 60, &History { klines: vec![k(0, 101.0), k(1, 102.0)], oi: vec![(500 * h, 7.0)], ..Default::default() });
        a.load_history_tf(Exchange::Okx, Market::Perp, 60, &History { klines: vec![k(0, 103.0), k(1, 104.0)], oi: vec![(500 * h, 3.0)], ..Default::default() });
        a.load_history_tf(Exchange::Binance, Market::Spot, 60, &History { klines: vec![k(0, 100.0), k(1, 100.0)], ..Default::default() });
        a.finish_history_tf(60);
        let set = &a.tf[&60];
        let g = set.bars(None, Market::Perp).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].c, g[0].vol, g[0].cvd, g[0].oi), (102.0, 4.0, 2.0, Some(10.0)));
        assert!((set.bars(Some(Exchange::Okx), Market::Perp).unwrap()[1].basis_bps.unwrap() - 400.0).abs() < 1e-9);
    }

    #[test]
    fn prepend_keeps_cvd_and_oi_continuous() {
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |i: i64, buy: f64| Kline { t: t0 + i * BAR_MS, o: 100.0, h: 100.0, l: 100.0, c: 100.0, vol: 10.0, buy: Some(buy) };
        // Binance: history minutes 3..5 (net +4, -6, 0) with OI, then two live minutes (+1, -2)
        a.load_history(Exchange::Binance, Market::Perp, &History { klines: vec![k(3, 7.0), k(4, 2.0), k(5, 5.0)], oi: vec![(t0 + 3 * BAR_MS, 50.0)], ..Default::default() });
        // OKX has no OI history at all
        a.load_history(Exchange::Okx, Market::Perp, &History { klines: vec![k(3, 5.0), k(4, 5.0), k(5, 5.0)], ..Default::default() });
        a.finish_history();
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0 + 6 * BAR_MS, Event::Trade { px: 100.0, qty: 1.0, side: Side::Buy }));
        a.on(&msg(Exchange::Binance, Market::Perp, "X", t0 + 7 * BAR_MS, Event::Trade { px: 100.0, qty: 2.0, side: Side::Sell }));
        let cvd = |a: &Agg, ex| a.series[&(Some(ex), Market::Perp)].bars.iter().map(|b| b.cvd).collect::<Vec<_>>();
        assert_eq!(cvd(&a, Exchange::Binance), vec![4.0, -2.0, -2.0, -1.0, -3.0]);
        assert_eq!(a.oldest_bar(Exchange::Binance, Market::Perp, 1), Some((t0 + 3 * BAR_MS, 5)));
        // the page before: minutes 0..2, +2 each, no OI
        a.prepend_history(Exchange::Binance, Market::Perp, &History { klines: vec![k(0, 6.0), k(1, 6.0), k(2, 6.0)], ..Default::default() });
        a.prepend_history(Exchange::Okx, Market::Perp, &History { klines: vec![k(0, 5.0), k(1, 5.0), k(2, 5.0)], ..Default::default() });
        a.finish_history();
        // cumulative from the oldest bar: every step is that minute's net flow
        assert_eq!(cvd(&a, Exchange::Binance), vec![2.0, 4.0, 6.0, 10.0, 4.0, 4.0, 5.0, 3.0]);
        let bars = &a.series[&(Some(Exchange::Binance), Market::Perp)].bars;
        assert!(bars.iter().zip(bars.iter().skip(1)).all(|(x, y)| y.t == x.t + BAR_MS));
        assert_eq!(a.venues[&(Exchange::Binance, Market::Perp)].cvd, 3.0);
        assert_eq!(a.oldest_bar(Exchange::Binance, Market::Perp, 1), Some((t0, 8)));
        // the cross-venue series was rebuilt over the longer window, ending at the same CVD
        let g = &a.series[&(None, Market::Perp)].bars;
        assert_eq!((g.len(), g[0].t, g.back().unwrap().cvd, a.cvd_total(Market::Perp)), (8, t0, 3.0, 3.0));
        // OI: the page has none, so its minutes take the first known value; OKX still back-fills on its first live OI
        assert!(bars.iter().all(|b| b.oi == Some(50.0)));
        a.on(&msg(Exchange::Okx, Market::Perp, "X", t0 + 7 * BAR_MS, Event::OpenInterest { oi: 7.0, oi_usd: None }));
        assert!(a.series[&(None, Market::Perp)].bars.iter().all(|b| b.oi == Some(57.0)));
    }

    #[test]
    fn recorded_oi_replaces_the_flat_backfill_for_the_recorded_period() {
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |i: i64| Kline { t: t0 + i * BAR_MS, o: 1.0, h: 1.0, l: 1.0, c: 1.0, vol: 1.0, buy: Some(1.0) };
        // a venue with no OI history, and a recording that began at minute 4
        let mut h = History { klines: (0..8).map(k).collect(), ..Default::default() };
        h.fill_oi(&[(t0 + 4 * BAR_MS, 5.0), (t0 + 6 * BAR_MS, 6.0)], 15 * BAR_MS);
        a.load_history(Exchange::Mexc, Market::Perp, &h);
        a.finish_history();
        let oi = |a: &Agg, k| a.series[&(k, Market::Perp)].bars.iter().map(|b| b.oi).collect::<Vec<_>>();
        // recorded values where recorded, flat at the first one before it (no step in the cross-venue OI)
        let want = [5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 6.0, 6.0].map(Some).to_vec();
        assert_eq!(oi(&a, Some(Exchange::Mexc)), want);
        assert_eq!(oi(&a, None), want);
        // the first live reading is a normal update, not a second flat back-fill over the recording
        a.on(&msg(Exchange::Mexc, Market::Perp, "X", t0 + 7 * BAR_MS, Event::OpenInterest { oi: 7.0, oi_usd: None }));
        assert_eq!(oi(&a, Some(Exchange::Mexc)), [5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 6.0, 7.0].map(Some).to_vec());
    }

    #[test]
    fn prepend_tf_trims_to_cap_and_ignores_overlap() {
        let mut a = Agg::default();
        let h = 3_600_000;
        let k = |i: i64| Kline { t: i * h, o: 1.0, h: 1.0, l: 1.0, c: 1.0, vol: 2.0, buy: Some(1.5) };
        a.load_history_tf(Exchange::Binance, Market::Perp, 60, &History { klines: (5..8).map(k).collect(), ..Default::default() });
        let page = |r: std::ops::Range<i64>| History { klines: r.map(k).collect(), ..Default::default() };
        // an empty page changes nothing (and leaves the oldest bar where it was)
        a.prepend_history_tf(Exchange::Binance, Market::Perp, 60, &History::default());
        assert_eq!(a.oldest_bar(Exchange::Binance, Market::Perp, 60), Some((5 * h, 3)));
        // a page overlapping the loaded bars adds only what is older than the first one
        a.prepend_history_tf(Exchange::Binance, Market::Perp, 60, &page(3..7));
        let bars = &a.tf[&60].venues[&(Exchange::Binance, Market::Perp)];
        assert_eq!(bars.iter().map(|b| (b.t / h, b.cvd)).collect::<Vec<_>>(), vec![(3, 1.0), (4, 2.0), (5, 3.0), (6, 4.0), (7, 5.0)]);
        // a venue that was never loaded is skipped
        a.prepend_history_tf(Exchange::Okx, Market::Perp, 60, &page(0..3));
        assert!(!a.tf[&60].venues.contains_key(&(Exchange::Okx, Market::Perp)));
        // past TF_CAP the oldest bars of the page are dropped, the loaded ones kept
        a.load_history_tf(Exchange::Bybit, Market::Perp, 60, &History { klines: (10_000..10_000 + TF_CAP as i64 - 10).map(k).collect(), ..Default::default() });
        a.prepend_history_tf(Exchange::Bybit, Market::Perp, 60, &page(9_900..10_000));
        let bars = &a.tf[&60].venues[&(Exchange::Bybit, Market::Perp)];
        assert_eq!((bars.len(), bars[0].t / h, bars.last().unwrap().t / h), (TF_CAP, 9_990, 10_000 + TF_CAP as i64 - 11));
        assert!(bars.windows(2).all(|w| w[1].t == w[0].t + h && w[1].cvd > w[0].cvd));
    }

    #[test]
    fn nice_steps() {
        assert_eq!(nice(17.2), 20.0);
        assert_eq!(nice(0.03), 0.05);
        assert_eq!(nice(2.0), 2.0);
    }

    #[test]
    fn walls_need_persistence_and_survive_bin_hops() {
        // flat book of 1 per bin around mid 100 (bin 1); a 30-lot bid wall hopping 90 <-> 91,
        // and a 300-lot ask flashed for 5 of 60 seconds
        let mut h = Heatmap { bin: 1.0, ..Default::default() };
        for t in 0..60i64 {
            let mut c: Vec<(i64, f32)> = (80..=120).map(|i| (i, 1.0)).collect();
            c[(90 + t % 2 - 80) as usize].1 += 30.0;
            if t >= 55 { c[110 - 80].1 += 300.0; }
            h.cols.push_back((t, c));
        }
        let (b, a) = h.walls(100.0, 60, &[]);
        assert_eq!(b.len(), 1);
        assert!((b[0].0 - 90.0).abs() <= 1.0, "{b:?}");
        assert!(a.is_empty(), "{a:?}");
        // hysteresis: a wall at 4.5x median shows only if it was already shown
        let mut h = Heatmap { bin: 1.0, ..Default::default() };
        for t in 0..60i64 {
            let mut c: Vec<(i64, f32)> = (80..=120).map(|i| (i, 1.0)).collect();
            c[110 - 80].1 += 10.5; // windowed: 13.5 vs median 3 = 4.5x
            h.cols.push_back((t, c));
        }
        assert!(h.walls(100.0, 60, &[]).1.is_empty());
        assert_eq!(h.walls(100.0, 60, &[110.0]).1.len(), 1);
    }

    #[test]
    fn stale_venue_leaves_index_book_and_basis() {
        let mut a = Agg::default();
        let at = |ex, market, recv: i64, ev| Msg { ex, market, symbol: "X".into(), ts: recv, recv, ev, by: None };
        let bbo = |b: f64| Event::Bbo { bid: b, bid_qty: 1.0, ask: b + 0.2, ask_qty: 1.0 };
        let book = |b: f64| Event::Book { snapshot: true, bids: vec![(b, 1.0)], asks: vec![(b + 0.2, 1.0)] };
        for (ex, px) in [(Exchange::Bybit, 100.0), (Exchange::Okx, 110.0)] {
            a.on(&at(ex, Market::Perp, 1_000, book(px)));
            a.on(&at(ex, Market::Perp, 1_000, bbo(px)));
        }
        assert!((a.index_price(Market::Perp).unwrap() - 105.1).abs() < 1e-6);
        // OKX goes silent; Bybit keeps updating 20 s later
        a.on(&at(Exchange::Bybit, Market::Perp, 21_000, bbo(100.0)));
        assert!((a.index_price(Market::Perp).unwrap() - 100.1).abs() < 1e-6);
        let (bids, _) = a.book_where(Market::Perp, 0.1, 0.5, false, |_| true);
        assert!(bids.iter().all(|l| l.by.iter().all(|(e, _)| *e != Exchange::Okx)));
        assert!(a.basis_bps(Exchange::Okx).is_none());
    }

    #[test]
    fn history_replay_does_not_double_count_queued_trades() {
        let mut a = Agg::default();
        let (ex, mk) = (Exchange::Binance, Market::Perp);
        let now = now_ms();
        let done = (now - 3 * BAR_MS).div_euclid(BAR_MS) * BAR_MS; // a complete minute
        let forming = now.div_euclid(BAR_MS) * BAR_MS;
        a.expect_history(ex, mk);
        let trade = |ts| Msg { ex, market: mk, symbol: "X".into(), ts, recv: ts, ev: Event::Trade { px: 100.0, qty: 1.0, side: Side::Buy }, by: None };
        a.on(&trade(done + 1_000));
        a.on(&trade(forming + 1));
        // the REST klines already hold that trade (complete minute) and part of the forming one
        let k = |t| Kline { t, o: 100.0, h: 100.0, l: 100.0, c: 100.0, vol: 1.0, buy: Some(1.0) };
        a.load_history(ex, mk, &History { klines: vec![k(done), k(forming)], ..Default::default() });
        let s = &a.series[&(Some(ex), mk)];
        let vol = |t| s.bars.iter().find(|b| b.t == t).map(|b| b.vol);
        assert_eq!(vol(done), Some(1.0));
        assert_eq!(vol(forming), Some(1.0));
        assert_eq!(a.venues[&(ex, mk)].cvd, 2.0);
    }

    /// Today's server files arriving after the chart was seeded: their flow fills the seeded minutes once, however
    /// often they arrive (the OFI pane was empty from midnight until the app opened when today missed the history wait)
    #[test]
    fn late_server_today_fills_seeded_flow_once() {
        let (ex, mk) = (Exchange::Binance, Market::Perp);
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |t: i64| Kline { t, o: 100.0, h: 100.0, l: 100.0, c: 100.0, vol: 1.0, buy: None };
        a.expect_history(ex, mk);
        a.load_history(ex, mk, &History { klines: vec![k(t0), k(t0 + BAR_MS)], ..Default::default() });
        a.finish_history();
        let f = Flow { ofi: -4.0, add_bid: 2.0, ..Default::default() };
        let today = History { flow: vec![(t0, f), (t0 + 9 * BAR_MS, f)], ..Default::default() };
        let at = |a: &Agg, e: Option<Exchange>, t: i64| a.series[&(e, mk)].bars.iter().find(|b| b.t == t).unwrap().flow;
        for _ in 0..2 { a.add_recorded(ex, mk, &today); }
        assert_eq!((at(&a, Some(ex), t0), at(&a, None, t0).ofi), (f, -4.0));
        // a minute the chart does not hold is not created
        assert!(a.series[&(Some(ex), mk)].bars.iter().all(|b| b.t != t0 + 9 * BAR_MS));
    }

    /// Today refetched to fill the minutes its first copy lacked: a heatmap / footprint minute already added is not
    /// summed again, a new one (and older past days arriving later) is added.
    #[test]
    fn refetched_today_adds_each_recorded_minute_once() {
        let (ex, mk) = (Exchange::Binance, Market::Perp);
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let heat = |t: i64| (t, 1.0, 100, vec![5.0f32]);
        let now = now_ms() / BAR_MS * BAR_MS;
        let first = History { heat: vec![heat(t0)], fp: vec![(now, 100.0, 2.0, 1.0)], ..Default::default() };
        a.add_recorded(ex, mk, &first);
        let again = History { heat: vec![heat(t0), heat(t0 + BAR_MS)], fp: vec![(now, 100.0, 2.0, 1.0), (now + BAR_MS, 100.0, 1.0, 0.0)], ..Default::default() };
        a.add_recorded(ex, mk, &again);
        let qty = |a: &Agg, t: i64| a.heat[&mk].mins[&t].1[0];
        assert_eq!((qty(&a, t0), qty(&a, t0 + BAR_MS)), (5.0, 5.0));
        // a minute the relay streamed live is not added again from a refetched today
        let live_t = t0 + 2 * BAR_MS;
        a.on(&msg(ex, mk, "X", live_t, Event::Heat { bin: 1.0, lo: 100, qty: vec![5.0] }));
        a.add_recorded(ex, mk, &History { heat: vec![heat(live_t)], ..Default::default() });
        assert_eq!(qty(&a, live_t), 5.0);
        // the past days, older than what came first, still go in
        a.add_recorded(ex, mk, &History { heat: vec![heat(t0 - BAR_MS)], ..Default::default() });
        assert_eq!(qty(&a, t0 - BAR_MS), 5.0);
        let fp_total: f64 = a.fp[&(Some(ex), mk)].range(now, now + 2 * BAR_MS).values().map(|(b, s)| b + s).sum();
        assert_eq!(fp_total, 4.0);
    }

    /// The race 0.4.6 still lost: today arrives after the history stopped waiting but before the venue's bars are
    /// seeded (its fold finds no bars); the fold the engine runs right after seeding fills them.
    #[test]
    fn today_before_the_seed_fills_once_seeded() {
        let (ex, mk) = (Exchange::Okx, Market::Perp);
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |t: i64| Kline { t, o: 100.0, h: 100.0, l: 100.0, c: 100.0, vol: 1.0, buy: None };
        let f = Flow { ofi: 7.0, ..Default::default() };
        let today = History { flow: vec![(t0, f)], ..Default::default() };
        a.expect_history(ex, mk);
        a.add_recorded(ex, mk, &today);
        a.load_history(ex, mk, &History { klines: vec![k(t0), k(t0 + BAR_MS)], ..Default::default() });
        a.finish_history();
        let at = |a: &Agg, e: Option<Exchange>| a.series[&(e, mk)].bars.iter().find(|b| b.t == t0).unwrap().flow.ofi;
        assert_eq!(at(&a, Some(ex)), 0.0);
        a.fold_flow(ex, mk, &today);
        assert_eq!((at(&a, Some(ex)), at(&a, None)), (7.0, 7.0));
    }

    #[test]
    fn a_late_today_gives_the_drawn_bars_their_split_and_liquidations() {
        let (ex, mk) = (Exchange::Okx, Market::Perp);
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let k = |i: i64, buy| Kline { t: t0 + i * BAR_MS, o: 100.0, h: 100.0, l: 100.0, c: 100.0, vol: 10.0, buy };
        a.load_history(ex, mk, &History { klines: vec![k(0, None), k(1, None), k(2, None)], oi: vec![(t0, 50.0)], ..Default::default() });
        a.on(&msg(ex, mk, "X", t0 + 3 * BAR_MS, Event::Trade { px: 100.0, qty: 1.0, side: Side::Buy }));
        a.finish_history();
        // the server has minutes 0 and 1; a liquidation of minute 2 is not a closed minute's sum yet
        let today = History { klines: vec![k(0, Some(7.0)), k(1, Some(4.0))], liq: vec![(t0 + 5, 100.0, 2.0, true), (t0 + 2 * BAR_MS, 100.0, 9.0, true)],
            funding_pred: vec![(t0, 1e-5)], ..Default::default() };
        assert!(a.fold_today(ex, mk, &today));
        a.finish_history();
        for src in [Some(ex), None] {
            let bars = &a.series[&(src, mk)].bars;
            assert_eq!(bars.iter().map(|b| b.cvd).collect::<Vec<_>>(), [4.0, 2.0, 2.0, 3.0]);
            assert_eq!(bars.iter().map(|b| b.liq_short).collect::<Vec<_>>(), [2.0, 0.0, 0.0, 0.0]);
            assert_eq!(bars[1].funding_h, Some(1e-5));
        }
        assert_eq!(a.venues[&(ex, mk)].cvd, 3.0);
        assert!(!a.fold_today(ex, mk, &today));
    }

    /// Relay mode: the server's record of a closed minute replaces what the app summed from the relayed
    /// stream for that minute (never added to it), the cross-venue bar moves by the difference, and the forming minute
    /// stays the app's own.
    #[test]
    fn server_minute_replaces_the_apps_own_sum() {
        let (ex, mk) = (Exchange::Binance, Market::Perp);
        let mut a = Agg::default();
        let t0 = 1_000 * BAR_MS;
        let m = |ts, ev| msg(ex, mk, "X", ts, ev);
        let book = |ts, bq: f64| m(ts, Event::Book { snapshot: true, bids: vec![(100.0, bq)], asks: vec![(100.1, 5.0)] });
        a.on(&book(t0, 5.0));
        a.on(&book(t0 + 1_000, 8.0)); // +3 at the bid
        a.on(&m(t0 + 2_000, Event::Trade { px: 100.0, qty: 2.0, side: Side::Buy }));
        a.on(&m(t0 + 3_000, Event::Liquidation { px: 100.0, qty: 1.0, side: Side::Sell }));
        a.on(&book(t0 + BAR_MS + 1_000, 9.0)); // the forming minute: +1
        let at = |a: &Agg, k: Option<Exchange>, t: i64| a.series[&(k, mk)].bars.iter().find(|b| b.t == t).cloned().unwrap();
        assert_eq!((at(&a, Some(ex), t0).flow.add_bid, at(&a, None, t0).flow.add_bid), (3.0, 3.0));
        // the server's minute: flow 2.5 (a relayed delta was lost), bar 3 traded of which 2 bought, 1.5 longs liquidated
        let f = Flow { add_bid: 2.5, ..Default::default() };
        a.on(&m(t0, Event::Flow { flow: f }));
        a.on(&m(t0, Event::Bar { o: 100.0, h: 100.5, l: 99.5, c: 100.2, vol: 3.0, buy: 2.0 }));
        a.on(&m(t0, Event::Liqs { ts: vec![t0 + 3_000, t0 + 4_000], px: vec![100.0, 99.9], qty: vec![1.0, 0.5], buy: vec![false, false] }));
        let (v, g) = (at(&a, Some(ex), t0), at(&a, None, t0));
        assert_eq!((v.flow, g.flow.add_bid), (f, 2.5));
        assert_eq!((v.vol, v.buy, v.sell, v.c, v.cvd), (3.0, 2.0, 1.0, 100.2, 1.0));
        assert_eq!((g.vol, g.buy, g.sell, g.cvd), (3.0, 2.0, 1.0, 1.0));
        assert_eq!((v.liq_long, v.liq_short, g.liq_long), (1.5, 0.0, 1.5));
        // CVD runs on from the replaced minute: the later bar carries the server's +1, not the app's +2
        assert_eq!((at(&a, Some(ex), t0 + BAR_MS).cvd, a.venues[&(ex, mk)].cvd, a.cvd_total(mk)), (1.0, 1.0, 1.0));
        // the forming minute is untouched
        assert_eq!(at(&a, Some(ex), t0 + BAR_MS).flow.add_bid, 1.0);
        // the same record again changes nothing (replace, never add)
        a.on(&m(t0, Event::Flow { flow: f }));
        a.on(&m(t0, Event::Bar { o: 100.0, h: 100.5, l: 99.5, c: 100.2, vol: 3.0, buy: 2.0 }));
        assert_eq!((at(&a, Some(ex), t0).flow, at(&a, None, t0).vol, at(&a, None, t0).cvd), (f, 3.0, 1.0));
        // the heatmap: the server's minute replaces the 1 s samples of that minute only
        let mut h = Heatmap { bin: 1.0, ..Default::default() };
        for ts in [t0, t0 + 30_000, t0 + BAR_MS] { h.cols.push_back((ts, vec![(100, 4.0)])); }
        // the venue's bin 0.5 from 200: prices 100, 100.5, 101 -> this heatmap's bins 100, 101 (half rounds up), 101
        h.minute(t0, 0.5, 200, &[2.0, 0.0, 6.0], 1.0);
        assert_eq!(h.cols.iter().map(|c| c.0).collect::<Vec<_>>(), vec![t0 + BAR_MS]);
        assert_eq!(h.mins[&t0], (100, vec![2.0, 6.0]));
        let cols: Vec<i64> = h.columns_since(i64::MIN).map(|c| c.0).collect();
        assert_eq!(cols, vec![t0, t0 + BAR_MS]);
        // a second venue's minute sums into the same column (USDT factor applied); the generation moves each time
        let g0 = h.ver;
        h.minute(t0 + 5, 1.0, 100, &[1.0], 1.0);
        assert_eq!((h.mins[&t0].1[0], h.ver), (3.0, g0 + 1));
    }
}
