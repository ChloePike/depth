//! History files (A13, A15), columnar, all little-endian, each `magic` then zstd of its body. A series (`Cols`) is
//! `n` (u32), n stamps (i64 ms, delta-coded: each the difference to the one before, the first to 0), then its columns
//! (n f64 each, byte-shuffled: every value's byte 0, then every byte 1, ... byte 7). A missing optional value is NaN;
//! flags are 1 / 0; counts and ms stamps in columns are exact as f64. A string is u32 length + UTF-8.
//!
//! Symbol-day `DHF2` (`Day`, history/<venue>/<market>/<YYYYMMDD>/<symbol>_<id>.dhf): day (i64), the Symbol (u32 length
//! + protobuf), the series bar, mark, oi, funding, ls, liq, flow, algo in that order, then the heatmap: `n` (u32), n
//! minute stamps (i64), n bins (f64), n first-bin indices (i64), n column lengths (u32), then every column's
//! quantities (f32) back to back.
//!   bar     t = minute open; o, h, l, c, vol, buy_vol          (trade-only 1 m bars, a venue bar wins its minute)
//!   mark    t = record ts, last per minute; mark, index, funding (hourly, predicted)
//!   oi      t; oi (one-sided, base units), oi_usd
//!   funding t = settlement; rate (hourly)
//!   ls      t; kind (LsKind number), ratio, long_pct
//!   liq     t = exchange ts; px, qty (base units), buy (1 = the liquidation order bought: a short was liquidated)
//!   flow    t = minute open; add_bid, add_ask, rm_bid, rm_ask, ofi (depth::agg::book_flow summed, base units)
//!   algo    t = detection; clip (1 slicer, 0 iceberg), buy, px, qty, count, period_ms, shown_max, first, last (ms)
//!   heat    per minute: bin, lo, qty[k] = mean resting base qty of bin (lo + k) * bin over the minute (the max before 2026-11-03)
//! Trades `DHT1` (`Trades`, .../<symbol>_<id>.trades.dhf): day, the Symbol, one series t = exchange ts (stable in
//! receive order within a ms); px, qty (base units), buy (1 = the aggressor bought).
//! Footprint `DHP1` (`Footprint`, .../<symbol>_<id>.fp.dhf, A33): day, the Symbol, one series t = minute open (rows
//! of a minute by price); px (the price bin, bin = nice(the day's first price x 1e-4) as the app's own), buy, sell (base
//! units the aggressors bought / sold in that bin).
//! Base-day `DHB1` (`BaseDay`, history/base/<market>/<YYYYMMDD>/<BASE>.dhf): day, market (i32, proto Market), base,
//! then the series agg, opt, signal, then the signal texts: `n` (u32) strings, then per signal 3 u32 indices into
//! them (kind, title, detail).
//!   agg     t = minute open; px, vol, buy_vol, oi, funding, liq_buy, liq_sell, venues, basis_bps (BaseMin)
//!   opt     t = minute open; iv30, rr25 (OptStat)
//!   signal  t = record ts; severity, dir, score, precision, n, horizon_ms (Signal)
//! Measured (release, this Mac): a symbol-day of 5,760 points 27 KB, 72 us to decode (DHF1 without delta / shuffle:
//! 60 KB, 116 us; record frames: 125 KB, 832 us); 1 M trades 8.3 MB (8.3 B/trade), 38 ms to decode (27 M trades/s).
use prost::Message;

use crate::Symbol;

pub const MAGIC: &[u8; 4] = b"DHF2";
pub const TRADES_MAGIC: &[u8; 4] = b"DHT1";
pub const BASE_MAGIC: &[u8; 4] = b"DHB1";
pub const FP_MAGIC: &[u8; 4] = b"DHP1";
/// A decoded trades body never exceeds this (the busiest day is ~10 M trades x 32 B), any other MAX_DAY_RAW (a
/// symbol-day is ~0.2 MB, a wide footprint day ~25 MB): these files also come from a public endpoint.
const MAX_RAW: u64 = 1 << 30;
const MAX_DAY_RAW: u64 = 128 << 20;

/// One series: stamps and N parallel columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Cols<const N: usize> { pub t: Vec<i64>, pub v: [Vec<f64>; N] }

impl<const N: usize> Default for Cols<N> {
    fn default() -> Self { Cols { t: vec![], v: std::array::from_fn(|_| vec![]) } }
}

impl<const N: usize> Cols<N> {
    pub fn push(&mut self, t: i64, v: [f64; N]) {
        self.t.push(t);
        for (c, x) in self.v.iter_mut().zip(v) { c.push(x) }
    }
    pub fn len(&self) -> usize { self.t.len() }
    pub fn is_empty(&self) -> bool { self.t.is_empty() }

    fn put(&self, b: &mut Vec<u8>) {
        put_u32(b, self.t.len() as u32);
        let mut prev = 0i64;
        for &t in &self.t { b.extend_from_slice(&t.wrapping_sub(prev).to_le_bytes()); prev = t }
        // shuffled bytes: sign / exponent bytes of neighbouring values line up, which zstd compresses far better
        for c in &self.v { for k in 0..8 { b.extend(c.iter().map(|x| x.to_le_bytes()[k])) } }
    }

    fn take(r: &mut &[u8]) -> Option<Self> {
        let n = get_u32(r)? as usize;
        let mut prev = 0i64;
        let t = take(r, n.checked_mul(8)?)?.chunks_exact(8).map(|b| { prev = prev.wrapping_add(i64::from_le_bytes(b.try_into().unwrap())); prev }).collect();
        let mut v: [Vec<f64>; N] = std::array::from_fn(|_| vec![]);
        for c in &mut v {
            let s = take(r, n * 8)?;
            // byte plane by byte plane: sequential, the compiler vectorizes it
            let mut w = vec![0u64; n];
            for (k, plane) in s.chunks_exact(n.max(1)).enumerate() { for (x, &b) in w.iter_mut().zip(plane) { *x |= u64::from(b) << (8 * k) } }
            *c = w.into_iter().map(f64::from_bits).collect();
        }
        Some(Cols { t, v })
    }
}

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if r.len() < n { return None }
    let (a, b) = r.split_at(n);
    *r = b;
    Some(a)
}

fn put_u32(b: &mut Vec<u8>, x: u32) { b.extend_from_slice(&x.to_le_bytes()) }
fn get_u32(r: &mut &[u8]) -> Option<u32> { Some(u32::from_le_bytes(take(r, 4)?.try_into().ok()?)) }
fn get_i64(r: &mut &[u8]) -> Option<i64> { Some(i64::from_le_bytes(take(r, 8)?.try_into().ok()?)) }
fn put_str(b: &mut Vec<u8>, s: &[u8]) { put_u32(b, s.len() as u32); b.extend_from_slice(s) }
fn get_str<'a>(r: &mut &'a [u8]) -> Option<&'a [u8]> { let n = get_u32(r)? as usize; take(r, n) }

fn seal(magic: &[u8; 4], b: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = magic.to_vec();
    out.extend(zstd::bulk::compress(b, 3)?);
    Ok(out)
}

/// The body of a whole file with this magic; the frame states its size, so nothing is allocated past it.
fn open(magic: &[u8; 4], b: &[u8]) -> Option<Vec<u8>> {
    let z = b.strip_prefix(magic)?;
    let n = zstd::zstd_safe::get_frame_content_size(z).ok()??;
    if n > if magic == TRADES_MAGIC { MAX_RAW } else { MAX_DAY_RAW } { return None }
    zstd::bulk::decompress(z, n as usize).ok()
}

/// The files of a bundle (the public endpoint's answer, one base's day): each u32 length + the file. None when cut short.
pub fn bundle(mut b: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = vec![];
    while !b.is_empty() { out.push(get_str(&mut b)?) }
    Some(out)
}

/// The book heatmap of a day: one column per minute, flattened.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heat { pub t: Vec<i64>, pub bin: Vec<f64>, pub lo: Vec<i64>, pub len: Vec<u32>, pub qty: Vec<f32> }

impl Heat {
    pub fn push(&mut self, t: i64, bin: f64, lo: i64, qty: &[f32]) {
        self.t.push(t);
        self.bin.push(bin);
        self.lo.push(lo);
        self.len.push(qty.len() as u32);
        self.qty.extend_from_slice(qty);
    }
    /// (minute, bin, lo, quantities) per column.
    pub fn columns(&self) -> impl Iterator<Item = (i64, f64, i64, &[f32])> {
        let mut at = 0;
        (0..self.t.len()).map(move |i| {
            let q = &self.qty[at..at + self.len[i] as usize];
            at += self.len[i] as usize;
            (self.t[i], self.bin[i], self.lo[i], q)
        })
    }
    fn put(&self, b: &mut Vec<u8>) {
        put_u32(b, self.t.len() as u32);
        for x in &self.t { b.extend_from_slice(&x.to_le_bytes()) }
        for x in &self.bin { b.extend_from_slice(&x.to_le_bytes()) }
        for x in &self.lo { b.extend_from_slice(&x.to_le_bytes()) }
        for x in &self.len { b.extend_from_slice(&x.to_le_bytes()) }
        for x in &self.qty { b.extend_from_slice(&x.to_le_bytes()) }
    }
    fn take(r: &mut &[u8]) -> Option<Heat> {
        let n = get_u32(r)? as usize;
        let w = |r: &mut &[u8], k: usize| take(r, n.checked_mul(k)?).map(|b| b.chunks_exact(k).map(|c| c.to_vec()).collect::<Vec<_>>());
        let t = w(r, 8)?.into_iter().map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect();
        let bin = w(r, 8)?.into_iter().map(|c| f64::from_le_bytes(c.try_into().unwrap())).collect();
        let lo = w(r, 8)?.into_iter().map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect();
        let len: Vec<u32> = w(r, 4)?.into_iter().map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let total = len.iter().map(|&l| l as usize).sum::<usize>();
        let qty = take(r, total.checked_mul(4)?)?.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
        Some(Heat { t, bin, lo, len, qty })
    }
}

fn put_symbol(b: &mut Vec<u8>, day: i64, s: &Symbol) {
    b.extend_from_slice(&day.to_le_bytes());
    put_str(b, &s.encode_to_vec());
}

fn get_symbol(r: &mut &[u8]) -> Option<(i64, Symbol)> { Some((get_i64(r)?, Symbol::decode(get_str(r)?).ok()?)) }

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Day {
    /// UTC midnight, ms
    pub day: i64,
    pub symbol: Symbol,
    pub bar: Cols<6>,
    pub mark: Cols<3>,
    pub oi: Cols<2>,
    pub funding: Cols<1>,
    pub ls: Cols<3>,
    pub liq: Cols<3>,
    pub flow: Cols<5>,
    pub algo: Cols<9>,
    pub heat: Heat,
}

impl Day {
    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        let mut b = Vec::with_capacity(1 << 16);
        put_symbol(&mut b, self.day, &self.symbol);
        self.bar.put(&mut b);
        self.mark.put(&mut b);
        self.oi.put(&mut b);
        self.funding.put(&mut b);
        self.ls.put(&mut b);
        self.liq.put(&mut b);
        self.flow.put(&mut b);
        self.algo.put(&mut b);
        self.heat.put(&mut b);
        seal(MAGIC, &b)
    }

    /// None for anything that is not a whole, well-formed file.
    pub fn decode(b: &[u8]) -> Option<Day> {
        let raw = open(MAGIC, b)?;
        let r = &mut &raw[..];
        let (day, symbol) = get_symbol(r)?;
        let d = Day { day, symbol, bar: Cols::take(r)?, mark: Cols::take(r)?, oi: Cols::take(r)?, funding: Cols::take(r)?, ls: Cols::take(r)?,
            liq: Cols::take(r)?, flow: Cols::take(r)?, algo: Cols::take(r)?, heat: Heat::take(r)? };
        r.is_empty().then_some(d)
    }
}

/// Every trade of a symbol-day (footprint, whale prints).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Trades { pub day: i64, pub symbol: Symbol, pub trades: Cols<3> }

impl Trades {
    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        let mut b = Vec::with_capacity(16 + self.trades.len() * 32);
        put_symbol(&mut b, self.day, &self.symbol);
        self.trades.put(&mut b);
        seal(TRADES_MAGIC, &b)
    }

    pub fn decode(b: &[u8]) -> Option<Trades> {
        let raw = open(TRADES_MAGIC, b)?;
        let r = &mut &raw[..];
        let (day, symbol) = get_symbol(r)?;
        let d = Trades { day, symbol, trades: Cols::take(r)? };
        r.is_empty().then_some(d)
    }
}

/// A symbol-day's traded volume per minute and price bin (A33): the footprint chart's history.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Footprint { pub day: i64, pub symbol: Symbol, pub rows: Cols<3> }

impl Footprint {
    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        let mut b = Vec::with_capacity(16 + self.rows.len() * 32);
        put_symbol(&mut b, self.day, &self.symbol);
        self.rows.put(&mut b);
        seal(FP_MAGIC, &b)
    }

    pub fn decode(b: &[u8]) -> Option<Footprint> {
        let raw = open(FP_MAGIC, b)?;
        let r = &mut &raw[..];
        let (day, symbol) = get_symbol(r)?;
        let d = Footprint { day, symbol, rows: Cols::take(r)? };
        r.is_empty().then_some(d)
    }
}

/// A base's cross-venue day in one market: composite minutes, option stats, signals.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BaseDay {
    pub day: i64,
    pub market: i32,
    pub base: String,
    pub agg: Cols<9>,
    pub opt: Cols<2>,
    pub signal: Cols<6>,
    /// per signal: kind, title, detail as indices into `strings`
    pub text: Vec<[u32; 3]>,
    pub strings: Vec<String>,
}

impl BaseDay {
    pub fn push_signal(&mut self, t: i64, [kind, title, detail]: [&str; 3], v: [f64; 6]) {
        let mut id = |s: &str| match self.strings.iter().position(|x| x == s) {
            Some(i) => i as u32,
            None => { self.strings.push(s.into()); self.strings.len() as u32 - 1 }
        };
        let text = [id(kind), id(title), id(detail)];
        self.text.push(text);
        self.signal.push(t, v);
    }

    /// (kind, title, detail) of signal `i`.
    pub fn text(&self, i: usize) -> [&str; 3] { self.text[i].map(|k| self.strings[k as usize].as_str()) }

    pub fn encode(&self) -> std::io::Result<Vec<u8>> {
        let mut b = Vec::with_capacity(1 << 16);
        b.extend_from_slice(&self.day.to_le_bytes());
        b.extend_from_slice(&self.market.to_le_bytes());
        put_str(&mut b, self.base.as_bytes());
        self.agg.put(&mut b);
        self.opt.put(&mut b);
        self.signal.put(&mut b);
        put_u32(&mut b, self.strings.len() as u32);
        for s in &self.strings { put_str(&mut b, s.as_bytes()) }
        for t in &self.text { for k in t { put_u32(&mut b, *k) } }
        seal(BASE_MAGIC, &b)
    }

    pub fn decode(b: &[u8]) -> Option<BaseDay> {
        let raw = open(BASE_MAGIC, b)?;
        let r = &mut &raw[..];
        let day = get_i64(r)?;
        let market = i32::from_le_bytes(take(r, 4)?.try_into().ok()?);
        let base = String::from_utf8(get_str(r)?.to_vec()).ok()?;
        let (agg, opt, signal) = (Cols::take(r)?, Cols::take(r)?, Cols::<6>::take(r)?);
        let strings = (0..get_u32(r)?).map(|_| String::from_utf8(get_str(r)?.to_vec()).ok()).collect::<Option<Vec<_>>>()?;
        let text = (0..signal.len()).map(|_| {
            let t = [get_u32(r)?, get_u32(r)?, get_u32(r)?];
            t.iter().all(|&k| (k as usize) < strings.len()).then_some(t)
        }).collect::<Option<Vec<_>>>()?;
        r.is_empty().then_some(BaseDay { day, market, base, agg, opt, signal, text, strings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_792_886_400_000;

    #[test]
    fn round_trip_and_damage() {
        let mut d = Day { day: T0, symbol: Symbol { id: 7, symbol: "BTCUSDT".into(), base: "BTC".into(), ..Default::default() }, ..Default::default() };
        d.bar.push(d.day, [1.0, 2.0, 0.5, 1.5, 10.0, 4.0]);
        d.mark.push(d.day + 999, [1.4, f64::NAN, 1e-5]);
        d.oi.push(d.day + 5, [8.0, 9.0]);
        d.funding.push(d.day, [1e-5]);
        d.ls.push(d.day, [3.0, 1.1, f64::NAN]);
        d.liq.push(d.day + 5, [1.2, 0.3, 1.0]);
        d.liq.push(d.day + 4, [1.1, 0.2, 0.0]);
        d.flow.push(d.day, [1.0, 2.0, 3.0, 4.0, -0.5]);
        d.algo.push(d.day + 70_000, [1.0, 0.0, 68_000.5, 0.25, 12.0, 1_000.0, f64::NAN, (d.day + 1_000) as f64, (d.day + 69_000) as f64]);
        d.heat.push(d.day, 0.5, 10, &[1.0, 0.0, 2.5]);
        d.heat.push(d.day + 60_000, 0.5, 9, &[4.0]);
        let b = d.encode().unwrap();
        let got = Day::decode(&b).unwrap();
        // NaN != NaN: compare the bit patterns through Debug
        assert_eq!(format!("{got:?}"), format!("{d:?}"));
        let cols: Vec<(i64, i64, Vec<f32>)> = got.heat.columns().map(|(t, _, lo, q)| (t - d.day, lo, q.to_vec())).collect();
        assert_eq!(cols, [(0, 10, vec![1.0, 0.0, 2.5]), (60_000, 9, vec![4.0])]);
        assert!(Day::decode(&b[..b.len() - 3]).is_none());
        assert!(Day::decode(b"DHF1xxxx").is_none());
        assert!(Trades::decode(&b).is_none(), "the magic tells the kinds apart");
    }

    #[test]
    fn trades_and_base_round_trip() {
        let mut t = Trades { day: T0, symbol: Symbol { id: 9, symbol: "ETHUSDT".into(), ..Default::default() }, ..Default::default() };
        for i in 0..1000 { t.trades.push(T0 + i * 7 - (i % 3), [2_500.0 + (i % 11) as f64 * 0.01, 0.001 * (i + 1) as f64, (i % 2) as f64]) }
        let b = t.encode().unwrap();
        assert_eq!(Trades::decode(&b).unwrap(), t);
        assert!(Trades::decode(&b[..b.len() - 1]).is_none());
        let mut f = Footprint { day: T0, symbol: t.symbol.clone(), ..Default::default() };
        f.rows.push(T0, [2_500.0, 1.5, 0.0]);
        f.rows.push(T0, [2_500.25, 0.0, 2.25]);
        f.rows.push(T0 + 60_000, [2_500.0, 3.0, 1.0]);
        let fb = f.encode().unwrap();
        assert_eq!(Footprint::decode(&fb).unwrap(), f);
        assert!(Trades::decode(&fb).is_none() && Footprint::decode(&b).is_none(), "the magic tells the kinds apart");

        let mut d = BaseDay { day: T0, market: 2, base: "BTC".into(), ..Default::default() };
        d.agg.push(T0, [68_000.0, 120.0, 61.0, 81_000.0, 1.2e-5, 3.0, 0.5, 3.0, f64::NAN]);
        d.opt.push(T0, [0.45, -0.02]);
        d.push_signal(T0 + 5, ["oi_spike", "OI spike", "OI +3.1% in 5 m"], [2.0, 1.0, 3.4, 0.61, 41.0, 3_600_000.0]);
        d.push_signal(T0 + 9, ["oi_spike", "OI spike", "OI +2.2% in 5 m"], [1.0, -1.0, 2.4, 0.58, 42.0, 3_600_000.0]);
        let b = d.encode().unwrap();
        let got = BaseDay::decode(&b).unwrap();
        assert_eq!(format!("{got:?}"), format!("{d:?}"));
        assert_eq!(got.strings.len(), 4, "repeated strings are stored once");
        assert_eq!(got.text(1), ["oi_spike", "OI spike", "OI +2.2% in 5 m"]);
        assert!(BaseDay::decode(&b[..b.len() - 2]).is_none());
    }
}
