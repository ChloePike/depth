//! A16 scored signals, the same code on both ends: the client evaluates it event by event on whatever feeds it
//! (direct venues or the relay, the engine does not know which), the core server on the minute rows of every base
//! (`depth-core-server signals`). `quant::detect` fires on robust z of single series and is too noisy; here every
//! rule has a horizon, a threshold and a polarity fitted walk-forward on stored history, and fires only while its
//! out-of-sample precision beat random timing (`RuleCal::ship`, from the server's fitted table, written by its
//! backtest; the table is not part of this crate). Everything is O(1) per event or minute (A11): EWMA baselines, fixed rings.
//! The server hands a client its fitted state as a `Calibration` (fixed little-endian bytes), so a client fires
//! from its first minutes instead of after a day of warm-up.
use crate::Exchange;

pub const VENUES: usize = Exchange::ALL.len();
/// Baselines adapt with a one-day half-life.
const ALPHA: f64 = 0.000_481_25; // 1 - 0.5^(1/1440)
/// Minutes a baseline needs before its z counts.
const WARM: u32 = 120;
/// Clip an input to mean +- this many sigma before it moves its baseline (a crash minute must not blind the next).
const CLIP: f64 = 5.0;

/// One minute of a base on one market: the meaning of proto `BaseMin` (sizes in base units, `px` the composite,
/// `funding` the OI-weighted hourly rate, `liq_buy` / `liq_sell` by liquidation order side, so `liq_sell` = longs
/// liquidated; `basis_bps` the perp composite over the spot composite).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BaseMin { pub t: i64, pub px: f64, pub vol: f64, pub buy_vol: f64, pub oi: f64, pub funding: Option<f64>,
    pub liq_buy: f64, pub liq_sell: f64, pub venues: u32, pub basis_bps: Option<f64> }

/// One venue's minute of a base: its bar, and OI / hourly funding when it has a new point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VenueMin { pub ex: Option<Exchange>, pub c: f64, pub vol: f64, pub buy_vol: Option<f64>, pub oi: Option<f64>,
    pub funding: Option<f64>, pub liq_buy: f64, pub liq_sell: f64 }

/// Venue minutes -> `BaseMin` (the derive task's rule, A12): px weighted by each venue's last-60-min volume, OI the sum
/// of each venue's latest, funding weighted by it. A venue whose bars lack the aggressor split counts with the
/// others' buy share. ponytail: one market per Composer; a venue that starts reporting OI steps the sum.
#[derive(Clone, Debug)]
pub struct Composer { vol: [[f64; 60]; VENUES], i: usize, oi: [Option<f64>; VENUES], fund: [Option<f64>; VENUES] }

impl Default for Composer {
    fn default() -> Self { Composer { vol: [[0.0; 60]; VENUES], i: 0, oi: [None; VENUES], fund: [None; VENUES] } }
}

impl Composer {
    /// The minute `t` from the venues that traded in it; `spot_px` = the spot composite of that minute (perp basis).
    pub fn push(&mut self, t: i64, rows: &[VenueMin], spot_px: Option<f64>) -> Option<BaseMin> {
        self.i = (self.i + 1) % 60;
        for v in &mut self.vol { v[self.i] = 0.0 }
        let (mut b, mut wsum, mut pxw, mut known, mut known_vol) = (BaseMin { t, ..Default::default() }, 0.0, 0.0, 0.0, 0.0);
        let rows: Vec<&VenueMin> = rows.iter().filter(|r| r.c > 0.0 && r.c.is_finite()).collect();
        if rows.is_empty() { return None }
        for r in &rows {
            let x = r.ex.map_or(0, |e| e as usize);
            self.vol[x][self.i] = r.vol;
            if r.oi.is_some() { self.oi[x] = r.oi }
            if r.funding.is_some() { self.fund[x] = r.funding }
            let w: f64 = self.vol[x].iter().sum();
            wsum += w;
            pxw += w * r.c;
            b.vol += r.vol;
            if let Some(by) = r.buy_vol { known += by; known_vol += r.vol }
            b.liq_buy += r.liq_buy;
            b.liq_sell += r.liq_sell;
        }
        b.px = if wsum > 0.0 { pxw / wsum } else { rows.iter().map(|r| r.c).sum::<f64>() / rows.len() as f64 };
        b.buy_vol = if known_vol > 0.0 { known + (b.vol - known_vol) * known / known_vol } else { b.vol / 2.0 };
        b.venues = rows.len() as u32;
        b.oi = self.oi.iter().flatten().sum();
        let (fw, f) = self.oi.iter().zip(&self.fund).fold((0.0, 0.0), |a, (o, f)| match (o, f) { (Some(o), Some(f)) => (a.0 + o, a.1 + o * f), _ => a });
        b.funding = if fw > 0.0 { Some(f / fw) } else { let v: Vec<f64> = self.fund.iter().flatten().copied().collect(); (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64) };
        b.basis_bps = spot_px.filter(|s| *s > 0.0).map(|s| (b.px / s - 1.0) * 1e4);
        Some(b)
    }
}

/// Inputs from other producers (A15 Flow, A17 Micro / Pairs / Term / Surface); None until a producer feeds them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Extras {
    /// book flow of the minute, -1..1 (bid adds minus ask adds over both)
    pub ofi: Option<f64>,
    /// (bid10 - ask10) / (bid10 + ask10), depth within 10 bp
    pub depth_imb: Option<f64>,
    /// the reference base's (BTC) 15-minute log return and this base's beta on it
    pub ref_r15: Option<f64>,
    pub beta: Option<f64>,
    /// annualized basis of the nearest dated future, %
    pub term_apr: Option<f64>,
    /// 25-delta put IV minus call IV of the nearest expiry, vol points
    pub skew25: Option<f64>,
}

/// EWMA mean / variance; `n` = updates seen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Ew { pub m: f64, pub v: f64, pub n: u32 }

impl Ew {
    pub fn add(&mut self, x: f64) {
        if !x.is_finite() { return }
        let x = if self.n >= WARM { let s = CLIP * self.v.sqrt(); x.clamp(self.m - s, self.m + s) } else { x };
        // a plain running mean until the window is full, so early values are not dominated by the first point
        let a = ALPHA.max(1.0 / (self.n as f64 + 1.0));
        let d = x - self.m;
        self.m += a * d;
        self.v = (1.0 - a) * (self.v + a * d * d);
        self.n = self.n.saturating_add(1);
    }
    pub fn ready(&self) -> bool { self.n >= WARM }
    pub fn z(&self, x: f64) -> f64 { if self.ready() { (x - self.m) / self.v.sqrt().max(1e-12) } else { 0.0 } }
    pub fn sd(&self) -> f64 { self.v.sqrt() }
}

/// Last N values; `ago(0)` = newest.
#[derive(Clone, Copy, Debug)]
struct Ring<const N: usize> { v: [f64; N], i: usize, n: usize }
impl<const N: usize> Default for Ring<N> { fn default() -> Self { Ring { v: [0.0; N], i: 0, n: 0 } } }
impl<const N: usize> Ring<N> {
    fn push(&mut self, x: f64) { self.i = (self.i + 1) % N; self.v[self.i] = x; self.n = (self.n + 1).min(N) }
    fn ago(&self, k: usize) -> Option<f64> { (k < self.n).then(|| self.v[(self.i + N - k) % N]) }
    /// sum of the newest k (k <= N): a short window, summed each time instead of a running sum (no drift)
    fn sum(&self, k: usize) -> f64 { (0..k.min(self.n)).map(|j| self.v[(self.i + N - j) % N]).sum() }
}

// baselines
const B_R1: usize = 0; const B_LVOL: usize = 1; const B_OI15: usize = 2; const B_FUND: usize = 3; const B_BASIS: usize = 4;
const B_LIQ: usize = 5; const B_TURN: usize = 6; const B_RESID: usize = 7; const B_TERM: usize = 8; const B_SKEW: usize = 9;
pub const NB: usize = 10;

/// Features at a minute close (or, for the event-driven rules, the event).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Feat {
    pub t: i64, pub px: f64, pub ready: bool,
    /// log returns over 1, 5, 15, 60 minutes and the 5 / 15 ones over their sigma
    pub r1: f64, pub r5: f64, pub r15: f64, pub r60: f64, pub zr5: f64, pub zr15: f64,
    /// z of log USD volume; net aggressor flow (buy - sell) / volume over 1 and 15 minutes, spot's over 15
    pub zvol: f64, pub flow1: f64, pub flow15: f64, pub spot_flow15: Option<f64>,
    pub oi15: f64, pub zoi15: f64,
    pub funding_apr: Option<f64>, pub zfund: f64,
    pub basis_bps: Option<f64>, pub zbasis: f64,
    /// USD liquidated over 3 minutes, over 3 typical minutes; share of it that was longs
    pub liq3_usd: f64, pub liq_ratio: f64, pub liq_long_share: f64,
    /// venues whose 5-minute return has the composite's sign, of those with one
    pub agree5: u32, pub venues5: u32,
    /// the venue furthest from its usual premium to the composite: z and bp
    pub disloc_z: f64, pub disloc_ex: Option<Exchange>, pub disloc_bps: f64,
    pub zresid: Option<f64>, pub zterm: Option<f64>, pub zskew: Option<f64>,
    pub x: Extras,
}

/// A rule: `kind` is the proto Signal kind and the cooldown key; it holds `horizon_min` and its score is compared
/// with a fitted threshold from `grid`. `needs` = the input it cannot score without.
pub struct Rule { pub kind: &'static str, pub horizon_min: i64, pub grid: &'static [f64], pub needs: &'static str, pub up: &'static str, pub down: &'static str }

pub const RULES: [Rule; 14] = [
    Rule { kind: "vol_spike", horizon_min: 15, grid: &[2.0, 2.5, 3.0, 3.5, 4.0, 5.0], needs: "bars", up: "Volume spike, buyers", down: "Volume spike, sellers" },
    Rule { kind: "liq_cascade", horizon_min: 15, grid: &[3.0, 5.0, 10.0, 20.0], needs: "liquidations", up: "Short liquidation cascade", down: "Long liquidation cascade" },
    Rule { kind: "oi_price", horizon_min: 60, grid: &[1.5, 2.0, 2.5, 3.0, 4.0], needs: "oi", up: "OI and price: longs building or shorts covering", down: "OI and price: shorts building or longs unwinding" },
    Rule { kind: "funding", horizon_min: 240, grid: &[5.0, 10.0, 20.0, 30.0, 50.0], needs: "funding", up: "Crowded shorts (funding)", down: "Crowded longs (funding)" },
    Rule { kind: "cvd_div", horizon_min: 60, grid: &[0.05, 0.1, 0.15, 0.2, 0.3], needs: "spot bars with taker split", up: "Spot buying, perp selling", down: "Spot selling, perp buying" },
    Rule { kind: "basis", horizon_min: 60, grid: &[2.0, 2.5, 3.0, 4.0], needs: "spot", up: "Basis collapsed", down: "Basis stretched" },
    Rule { kind: "whale", horizon_min: 5, grid: &[0.2, 0.5, 1.0, 2.0], needs: "trades", up: "Whale buy", down: "Whale sell" },
    Rule { kind: "dislocation", horizon_min: 15, grid: &[3.0, 4.0, 5.0, 6.0], needs: "venue bars", up: "A venue leads up", down: "A venue leads down" },
    Rule { kind: "crowded_div", horizon_min: 60, grid: &[0.5, 1.0, 1.5, 2.0, 3.0], needs: "oi, funding, spot", up: "Shorts crowd in against spot buying", down: "Longs crowd in against spot selling" },
    Rule { kind: "capitulation", horizon_min: 60, grid: &[2.0, 2.5, 3.0, 4.0], needs: "liquidations", up: "Long capitulation: exhaustion", down: "Short squeeze: exhaustion" },
    Rule { kind: "breakout", horizon_min: 30, grid: &[2.0, 2.5, 3.0, 4.0], needs: "venue bars", up: "Breakout up on every venue", down: "Breakdown on every venue" },
    Rule { kind: "decouple", horizon_min: 60, grid: &[2.0, 2.5, 3.0, 4.0], needs: "reference base (Pairs)", up: "Fell far more than its beta", down: "Rose far more than its beta" },
    Rule { kind: "book_imb", horizon_min: 15, grid: &[0.3, 0.5, 0.7], needs: "Micro + Flow", up: "Bids stack and lift", down: "Asks stack and hit" },
    Rule { kind: "skew", horizon_min: 240, grid: &[2.0, 2.5, 3.0], needs: "Surface", up: "Put skew extreme", down: "Call skew extreme" },
];
pub const NR: usize = RULES.len();
const VOL_SPIKE: usize = 0; const LIQ: usize = 1; const WHALE: usize = 6; const CAPIT: usize = 9;

fn sgn(x: f64) -> i8 { if x > 0.0 { 1 } else if x < 0.0 { -1 } else { 0 } }

fn vol_spike(zvol: f64, flow1: f64) -> Option<(i8, f64)> { (flow1.abs() >= 0.1).then(|| (sgn(flow1), zvol)) }
/// Longs liquidated (sell orders) push down.
fn liq_cascade(ratio: f64, long_share: f64) -> Option<(i8, f64)> { (ratio > 0.0).then(|| (if long_share >= 0.5 { -1 } else { 1 }, ratio)) }
/// Exhaustion: a 15-minute move of zr15 that liquidations (ratio) drove in its own direction; bets on the reversal.
fn capitulation(ratio: f64, long_share: f64, zr15: f64) -> Option<(i8, f64)> {
    let longs = long_share >= 0.5;
    (ratio >= 3.0 && ((longs && zr15 < 0.0) || (!longs && zr15 > 0.0))).then(|| (-sgn(zr15), zr15.abs()))
}
fn whale(x: f64, buy: bool) -> Option<(i8, f64)> { (x > 0.0).then(|| (if buy { 1 } else { -1 }, x)) }

/// A rule's direction (before the fitted polarity) and score; None = no reading.
pub fn score(rule: usize, f: &Feat) -> Option<(i8, f64)> {
    if !f.ready { return None }
    let d = |x: f64| -> Option<(i8, f64)> { (x != 0.0).then(|| (sgn(x), x.abs())) };
    match rule {
        VOL_SPIKE => vol_spike(f.zvol, f.flow1),
        LIQ => liq_cascade(f.liq_ratio, f.liq_long_share),
        // quadrants as quant::detect: OI up with price = new longs, OI up against price = new shorts; follows price
        2 => (f.zr15.abs() >= 1.5 && f.zoi15 != 0.0).then(|| (sgn(f.r15), f.zoi15.abs())),
        // the paying side gets squeezed; score = |APR| (the rate steps at settlements, so its own z means little)
        3 => f.funding_apr.and_then(d).map(|(s, a)| (-s, a)),
        4 => f.spot_flow15.filter(|s| s * f.flow15 < 0.0).map(|s| (sgn(s), s.abs().min(f.flow15.abs()))),
        5 => f.basis_bps.and_then(|_| d(-f.zbasis)),
        7 => (f.disloc_ex.is_some()).then(|| (sgn(f.disloc_bps), f.disloc_z.abs())),
        8 => {
            let s = f.spot_flow15?;
            // funding above / below the default 0.01% per 8 h (10.95% APR) = longs / shorts paying more than usual
            let fz = f.funding_apr.map_or(0.0, |a| a - 10.95);
            // OI building, funding leaning and spot flow against the perp flow, all the same way round
            let long_crowd = f.zoi15 > 0.0 && fz > 0.0 && f.flow15 > 0.0 && s < 0.0;
            let short_crowd = f.zoi15 > 0.0 && fz < 0.0 && f.flow15 < 0.0 && s > 0.0;
            (long_crowd || short_crowd).then(|| (if long_crowd { -1 } else { 1 }, f.zoi15))
        }
        CAPIT => capitulation(f.liq_ratio, f.liq_long_share, f.zr15),
        10 => (f.venues5 >= 2 && f.agree5 == f.venues5 && f.zvol >= 1.0 && f.x.ofi.is_none_or(|o| o * f.r5 >= 0.0)).then(|| (sgn(f.r5), f.zr5.abs())),
        11 => f.zresid.and_then(|z| d(-z)),
        12 => {
            let (di, o) = (f.x.depth_imb?, f.x.ofi?);
            (di * o > 0.0).then(|| (sgn(di), di.abs().min(o.abs())))
        }
        13 => f.zskew.and_then(|z| d(z)),
        _ => None,
    }
}

/// A rule's fitted state for one base: fire when score >= threshold, in dir x polarity; `precision` / `baseline` /
/// `n` / `mean_bp` = its out-of-sample record (hits over horizon beyond costs, random timing's share, firings, mean
/// return in the signal's direction).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RuleCal { pub threshold: f64, pub polarity: i8, pub ship: bool, pub precision: f64, pub baseline: f64, pub n: u32, pub mean_bp: f64 }

/// What a server hands a client per base: baselines (so z-scores are right from the first minute) and rule fits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Calibration { pub t: i64, pub base: [Ew; NB], pub dev: [Ew; VENUES], pub rules: [RuleCal; NR] }

const MAGIC: &[u8; 4] = b"DSC1";
/// Encoded size: header 4 + 3 x u16 + i64, 20 bytes per Ew, 38 per rule.
pub const CAL_LEN: usize = 18 + 20 * (NB + VENUES) + 38 * NR;

impl Calibration {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(CAL_LEN);
        b.extend_from_slice(MAGIC);
        for n in [NB, VENUES, NR] { b.extend_from_slice(&(n as u16).to_le_bytes()) }
        b.extend_from_slice(&self.t.to_le_bytes());
        for e in self.base.iter().chain(&self.dev) {
            b.extend_from_slice(&e.m.to_le_bytes());
            b.extend_from_slice(&e.v.to_le_bytes());
            b.extend_from_slice(&e.n.to_le_bytes());
        }
        for r in &self.rules {
            b.extend_from_slice(&r.threshold.to_le_bytes());
            b.push(r.polarity as u8);
            b.push(r.ship as u8);
            for x in [r.precision, r.baseline] { b.extend_from_slice(&x.to_le_bytes()) }
            b.extend_from_slice(&r.n.to_le_bytes());
            b.extend_from_slice(&r.mean_bp.to_le_bytes());
        }
        b
    }

    /// None for another layout (a build with other rules or baselines: warm up from the checked-in table instead).
    pub fn decode(b: &[u8]) -> Option<Calibration> {
        if b.len() != CAL_LEN || &b[..4] != MAGIC { return None }
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
        if (u16_at(4), u16_at(6), u16_at(8)) != (NB, VENUES, NR) { return None }
        let mut at = 10;
        let mut take = |n: usize| { let s = &b[at..at + n]; at += n; s };
        let mut c = Calibration { t: i64::from_le_bytes(take(8).try_into().ok()?), ..Default::default() };
        for e in c.base.iter_mut().chain(c.dev.iter_mut()) {
            e.m = f64::from_le_bytes(take(8).try_into().ok()?);
            e.v = f64::from_le_bytes(take(8).try_into().ok()?);
            e.n = u32::from_le_bytes(take(4).try_into().ok()?);
        }
        for r in &mut c.rules {
            r.threshold = f64::from_le_bytes(take(8).try_into().ok()?);
            r.polarity = take(1)[0] as i8;
            r.ship = take(1)[0] != 0;
            r.precision = f64::from_le_bytes(take(8).try_into().ok()?);
            r.baseline = f64::from_le_bytes(take(8).try_into().ok()?);
            r.n = u32::from_le_bytes(take(4).try_into().ok()?);
            r.mean_bp = f64::from_le_bytes(take(8).try_into().ok()?);
        }
        Some(c)
    }

    /// Rule fits of `base` from a backtest table (tab-separated, the server's), baselines empty (they warm up). A base the
    /// table lacks takes the fits of its first base (the rules are base-generic; only shipping is per base).
    pub fn from_table(table: &str, base: &str) -> Calibration {
        let mut c = Calibration::default();
        let rows: Vec<Vec<&str>> = table.lines().filter(|l| !l.starts_with('#') && !l.starts_with("kind\t")).map(|l| l.split('\t').collect()).filter(|r: &Vec<&str>| r.len() >= 9).collect();
        let first = rows.first().map(|r| r[1]).unwrap_or("");
        let want = if rows.iter().any(|r| r[1] == base) { base } else { first };
        for r in rows.iter().filter(|r| r[1] == want) {
            let Some(i) = RULES.iter().position(|x| x.kind == r[0]) else { continue };
            let p = |j: usize| r[j].parse::<f64>().unwrap_or(0.0);
            c.rules[i] = RuleCal { threshold: p(2), polarity: p(3) as i8, ship: r[4] == "1", n: p(5) as u32, precision: p(6), baseline: p(7), mean_bp: p(8) };
        }
        c
    }
}

/// A fired signal (proto `Signal` fields).
#[derive(Clone, Debug, PartialEq)]
pub struct Fire { pub ts: i64, pub kind: &'static str, pub severity: u8, pub dir: i8, pub score: f64, pub precision: f64,
    pub n: u32, pub horizon_ms: i64, pub title: String, pub detail: String }

/// One base's incremental state. Feed `minute` once per closed minute (server: BaseMin rows; client: its own) and,
/// when the source has them, `trade` / `liq` as they arrive: the event-driven rules (volume spike, whale,
/// liquidation cascade, capitulation) then fire within the event that crosses the threshold, and the minute close
/// does not fire them again (cooldown = horizon per rule).
#[derive(Clone, Debug)]
pub struct Engine {
    pub cal: Calibration,
    f: Feat,
    last_t: i64,
    px: Ring<61>, vol: Ring<15>, buy: Ring<15>, svol: Ring<15>, sbuy: Ring<15>, oi: Ring<16>, liq: Ring<3>, liq_long: Ring<3>,
    vpx: [Ring<6>; VENUES],
    // the forming minute, from events
    cur_vol: f64, cur_buy: f64, cur_liq: f64, cur_liq_long: f64,
    fired: [i64; NR],
}

impl Engine {
    pub fn new(cal: Calibration) -> Engine {
        Engine { cal, f: Feat::default(), last_t: i64::MIN, px: Ring::default(), vol: Ring::default(), buy: Ring::default(),
            svol: Ring::default(), sbuy: Ring::default(), oi: Ring::default(), liq: Ring::default(), liq_long: Ring::default(),
            vpx: [Ring::default(); VENUES], cur_vol: 0.0, cur_buy: 0.0, cur_liq: 0.0, cur_liq_long: 0.0, fired: [i64::MIN / 2; NR] }
    }

    pub fn feat(&self) -> &Feat { &self.f }

    /// The state a client starts from (baselines as of now plus the rule fits).
    pub fn calibration(&self) -> Calibration { let mut c = self.cal.clone(); c.t = self.last_t; c }

    /// A closed minute. `venues` = each perp venue's close of that minute (agreement, dislocation). Rows at or before
    /// the last one are ignored, so a source switch that repeats a minute changes nothing.
    pub fn minute(&mut self, perp: &BaseMin, spot: Option<&BaseMin>, venues: &[(Exchange, f64)], x: Extras, out: &mut Vec<Fire>) {
        if perp.t <= self.last_t || !(perp.px > 0.0) { return }
        self.last_t = perp.t;
        let b = &mut self.cal.base;
        let mut f = Feat { t: perp.t, px: perp.px, x, ..Default::default() };
        self.px.push(perp.px);
        let r = |k: usize| self.px.ago(k).filter(|p| *p > 0.0).map_or(0.0, |p| (perp.px / p).ln());
        (f.r1, f.r5, f.r15, f.r60) = (r(1), r(5), r(15), r(60));
        let s1 = b[B_R1].sd().max(1e-6);
        (f.zr5, f.zr15) = (f.r5 / (s1 * 5f64.sqrt()), f.r15 / (s1 * 15f64.sqrt()));
        let usd = perp.vol * perp.px;
        f.zvol = b[B_LVOL].z((1.0 + usd).ln());
        f.flow1 = if perp.vol > 0.0 { (2.0 * perp.buy_vol - perp.vol) / perp.vol } else { 0.0 };
        self.vol.push(perp.vol);
        self.buy.push(perp.buy_vol);
        let fl = |v: &Ring<15>, by: &Ring<15>| { let s = v.sum(15); (s > 0.0).then(|| (2.0 * by.sum(15) - s) / s) };
        f.flow15 = fl(&self.vol, &self.buy).unwrap_or(0.0);
        if let Some(s) = spot { self.svol.push(s.vol); self.sbuy.push(s.buy_vol) }
        f.spot_flow15 = spot.and_then(|_| fl(&self.svol, &self.sbuy));
        if perp.oi > 0.0 {
            self.oi.push(perp.oi);
            if let Some(o) = self.oi.ago(15).filter(|o| *o > 0.0) { f.oi15 = (perp.oi / o).ln(); f.zoi15 = b[B_OI15].z(f.oi15); b[B_OI15].add(f.oi15) }
        }
        if let Some(fu) = perp.funding { f.funding_apr = Some(fu * 24.0 * 365.0 * 100.0); f.zfund = (fu - b[B_FUND].m) / b[B_FUND].sd().max(1e-6); b[B_FUND].add(fu) }
        if let Some(bb) = perp.basis_bps { f.basis_bps = Some(bb); f.zbasis = b[B_BASIS].z(bb); b[B_BASIS].add(bb) }
        let liq_usd = (perp.liq_buy + perp.liq_sell) * perp.px;
        self.liq.push(liq_usd);
        self.liq_long.push(perp.liq_sell * perp.px);
        f.liq3_usd = self.liq.sum(3);
        f.liq_ratio = f.liq3_usd / Self::liq_floor(b);
        f.liq_long_share = if f.liq3_usd > 0.0 { self.liq_long.sum(3) / f.liq3_usd } else { 0.5 };
        // venues: 5-minute agreement and dislocation from each one's usual premium
        let (mut best, mut n5, mut agree) = (0.0f64, 0, 0);
        for &(ex, c) in venues {
            let i = ex as usize;
            self.vpx[i].push(c);
            if let Some(p) = self.vpx[i].ago(5).filter(|p| *p > 0.0 && c > 0.0) {
                n5 += 1;
                if sgn((c / p).ln()) == sgn(f.r5) && f.r5 != 0.0 { agree += 1 }
            }
            if venues.len() >= 2 && c > 0.0 {
                let dev = (c / perp.px).ln() * 1e4;
                let z = self.cal.dev[i].z(dev);
                if z.abs() > best.abs() { best = z; f.disloc_ex = Some(ex); f.disloc_bps = dev - self.cal.dev[i].m }
                self.cal.dev[i].add(dev);
            }
        }
        let b = &mut self.cal.base;
        (f.agree5, f.venues5, f.disloc_z) = (agree, n5, best);
        if let (Some(rr), Some(beta)) = (x.ref_r15, x.beta) {
            let res = f.r15 - beta * rr;
            f.zresid = b[B_RESID].ready().then(|| res / b[B_RESID].v.sqrt().max(1e-9));
            b[B_RESID].add(res);
        }
        if let Some(a) = x.term_apr { f.zterm = b[B_TERM].ready().then(|| b[B_TERM].z(a)); b[B_TERM].add(a) }
        if let Some(s) = x.skew25 { f.zskew = b[B_SKEW].ready().then(|| b[B_SKEW].z(s)); b[B_SKEW].add(s) }
        f.ready = self.px.n == 61 && b[B_R1].ready() && b[B_LVOL].ready();
        b[B_R1].add(f.r1);
        b[B_LVOL].add((1.0 + usd).ln());
        b[B_LIQ].add(liq_usd);
        b[B_TURN].add(usd);
        (self.cur_vol, self.cur_buy, self.cur_liq, self.cur_liq_long) = (0.0, 0.0, 0.0, 0.0);
        self.f = f;
        let at = perp.t + 60_000;
        for i in 0..NR { if let Some((d, s)) = score(i, &f) { self.offer(i, at, d, s, out) } }
    }

    fn liq_floor(b: &[Ew; NB]) -> f64 { (3.0 * b[B_LIQ].m).max(3e-5 * b[B_TURN].m).max(1.0) }

    /// One print (any venue of this base, perp): `px` in the quote, `qty` base units, `buy` = aggressor.
    pub fn trade(&mut self, ts: i64, px: f64, qty: f64, buy: bool, out: &mut Vec<Fire>) {
        if !(px > 0.0 && qty > 0.0) || !self.f.ready { return }
        self.cur_vol += qty;
        if buy { self.cur_buy += qty }
        // print size over a typical minute's USD turnover: an event-only rule (no minute history of prints yet)
        let x = px * qty / self.cal.base[B_TURN].m.max(1.0);
        if let Some((d, s)) = whale(x, buy) { self.offer(WHALE, ts, d, s, out) }
        // a forming minute already past the threshold stays past it at the close (volume only grows)
        let zvol = self.cal.base[B_LVOL].z((1.0 + self.cur_vol * px).ln());
        if let Some((d, s)) = vol_spike(zvol, (2.0 * self.cur_buy - self.cur_vol) / self.cur_vol) { self.offer(VOL_SPIKE, ts, d, s, out) }
    }

    /// One liquidation: `sell` = the liquidation order's side was sell (a long was liquidated).
    pub fn liq(&mut self, ts: i64, px: f64, qty: f64, sell: bool, out: &mut Vec<Fire>) {
        if !(px > 0.0 && qty > 0.0) || !self.f.ready { return }
        self.cur_liq += px * qty;
        if sell { self.cur_liq_long += px * qty }
        let tot = self.liq.sum(2) + self.cur_liq;
        let ratio = tot / Self::liq_floor(&self.cal.base);
        let share = (self.liq_long.sum(2) + self.cur_liq_long) / tot;
        if let Some((d, s)) = liq_cascade(ratio, share) { self.offer(LIQ, ts, d, s, out) }
        let zr15 = self.px.ago(14).filter(|p| *p > 0.0).map_or(0.0, |p| (px / p).ln()) / (self.cal.base[B_R1].sd().max(1e-6) * 15f64.sqrt());
        if let Some((d, s)) = capitulation(ratio, share, zr15) { self.offer(CAPIT, ts, d, s, out) }
    }

    fn offer(&mut self, i: usize, ts: i64, dir: i8, score: f64, out: &mut Vec<Fire>) {
        let c = self.cal.rules[i];
        let rule = &RULES[i];
        if !c.ship || score < c.threshold || dir == 0 { return }
        let h = rule.horizon_min * 60_000;
        if ts - self.fired[i] < h { return }
        self.fired[i] = ts;
        // the title names the event; dir is the forecast (polarity -1: the backtest found it fades)
        let title = format!("{}{}", if dir > 0 { rule.up } else { rule.down }, if c.polarity < 0 { ": expect a fade" } else { "" });
        let dir = dir * c.polarity.signum();
        let k = score / c.threshold.max(1e-9);
        out.push(Fire { ts, kind: rule.kind, severity: if k >= 2.0 { 3 } else if k >= 1.4 { 2 } else { 1 }, dir, score,
            precision: c.precision, n: c.n, horizon_ms: h,
            title,
            detail: format!("score {score:.2} (fires at {:.2}); {:.0}% of {} past firings moved {} min its way beyond costs, random timing {:.0}%, mean {:+.1} bp",
                c.threshold, c.precision * 100.0, c.n, rule.horizon_min, c.baseline * 100.0, c.mean_bp) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(t: i64, px: f64, vol: f64, buy: f64) -> BaseMin { BaseMin { t: t * 60_000, px, vol, buy_vol: buy, venues: 1, ..Default::default() } }

    #[test]
    fn composer_weights_by_hour_volume_and_fills_buy_share() {
        let mut c = Composer::default();
        let v = |ex, c, vol, buy| VenueMin { ex: Some(ex), c, vol, buy_vol: buy, ..Default::default() };
        let b = c.push(0, &[v(Exchange::Binance, 100.0, 3.0, Some(2.0)), v(Exchange::Okx, 104.0, 1.0, None)], Some(99.0)).unwrap();
        assert!((b.px - 101.0).abs() < 1e-9, "{b:?}");
        assert!((b.buy_vol - 4.0 * 2.0 / 3.0).abs() < 1e-9);
        assert!((b.basis_bps.unwrap() - (101.0 / 99.0 - 1.0) * 1e4).abs() < 1e-9);
        // OI is the sum of each venue's latest; funding OI-weighted
        let mut a = v(Exchange::Binance, 100.0, 1.0, None);
        (a.oi, a.funding) = (Some(10.0), Some(0.001));
        let mut o = v(Exchange::Okx, 100.0, 1.0, None);
        (o.oi, o.funding) = (Some(30.0), Some(0.003));
        c.push(60_000, &[a, o], None);
        let b = c.push(120_000, &[v(Exchange::Binance, 100.0, 1.0, None)], None).unwrap();
        assert_eq!(b.oi, 40.0);
        assert!((b.funding.unwrap() - 0.0025).abs() < 1e-12);
        assert!(c.push(180_000, &[], None).is_none());
    }

    #[test]
    fn ew_tracks_mean_and_clips_outliers() {
        let mut e = Ew::default();
        for i in 0..2000 { e.add(if i % 2 == 0 { 1.0 } else { -1.0 }) }
        assert!(e.m.abs() < 0.05 && (e.sd() - 1.0).abs() < 0.05, "{e:?}");
        let before = e;
        e.add(1e9);
        assert!(e.m < before.m + 0.01, "a clipped outlier barely moves the mean");
        assert!((e.z(3.0) - 3.0).abs() < 0.2);
        assert_eq!(Ew::default().z(5.0), 0.0);
    }

    #[test]
    fn returns_flow_and_z_on_a_synthetic_series() {
        let mut e = Engine::new(Calibration::default());
        let mut out = vec![];
        for t in 0..300 { e.minute(&row(t, 100.0 * (1.0 + 0.001 * (t % 2) as f64), 10.0, 5.0), None, &[], Extras::default(), &mut out) }
        // +1% over 5 minutes, all buys
        for t in 300..305 { e.minute(&row(t, 100.0 * (1.0 + 0.002 * (t - 299) as f64), 10.0, 10.0), None, &[], Extras::default(), &mut out) }
        let f = e.feat();
        assert!(f.ready);
        assert!((f.r5 - (101.0f64 / 100.1).ln()).abs() < 1e-9, "{}", f.r5);
        assert!((f.r1 - (101.0f64 / 100.8).ln()).abs() < 1e-9);
        assert!((f.flow1 - 1.0).abs() < 1e-12);
        // 15-minute flow: 10 balanced minutes and 5 all-buy minutes
        assert!((f.flow15 - 50.0 / 150.0).abs() < 1e-9, "{}", f.flow15);
        assert!(f.zr5 > 3.0, "{}", f.zr5);
        assert!(out.is_empty(), "nothing ships by default");
    }

    #[test]
    fn calibration_round_trips_and_rejects_other_layouts() {
        let mut c = Calibration { t: 42, ..Default::default() };
        c.base[3] = Ew { m: 1.5, v: 0.25, n: 900 };
        c.dev[2] = Ew { m: -3.0, v: 4.0, n: 7 };
        c.rules[5] = RuleCal { threshold: 2.5, polarity: -1, ship: true, precision: 0.61, baseline: 0.48, n: 77, mean_bp: 12.5 };
        let b = c.encode();
        assert_eq!(b.len(), CAL_LEN);
        assert_eq!(Calibration::decode(&b), Some(c));
        assert_eq!(Calibration::decode(&b[1..]), None);
        let mut w = b.clone();
        w[8] = 99;
        assert_eq!(Calibration::decode(&w), None);
    }

    fn shipping(rule: usize, threshold: f64) -> Calibration {
        let mut c = Calibration::default();
        c.rules[rule] = RuleCal { threshold, polarity: 1, ship: true, precision: 0.6, baseline: 0.5, n: 100, mean_bp: 10.0 };
        c
    }

    fn warm(e: &mut Engine, out: &mut Vec<Fire>, n: i64) {
        for t in 0..n { e.minute(&row(t, 100.0 + (t % 3) as f64 * 0.01, 10.0 + (t % 4) as f64, 5.0 + (t % 4) as f64 / 2.0), None, &[], Extras::default(), out) }
    }

    #[test]
    fn fires_once_per_event_with_cooldown() {
        let mut e = Engine::new(shipping(VOL_SPIKE, 3.0));
        let mut out = vec![];
        warm(&mut e, &mut out, 300);
        assert!(out.is_empty());
        // a three-minute burst of buying: one event, one signal
        for t in 300..303 { e.minute(&row(t, 100.0, 400.0, 380.0), None, &[], Extras::default(), &mut out) }
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].kind, out[0].dir, out[0].ts), ("vol_spike", 1, 301 * 60_000));
        // inside the 15-minute cooldown: still one; after it: a second event fires
        for t in 303..310 { e.minute(&row(t, 100.0, 10.0, 5.0), None, &[], Extras::default(), &mut out) }
        e.minute(&row(310, 100.0, 400.0, 20.0), None, &[], Extras::default(), &mut out);
        assert_eq!(out.len(), 1);
        for t in 311..320 { e.minute(&row(t, 100.0, 10.0, 5.0), None, &[], Extras::default(), &mut out) }
        e.minute(&row(320, 100.0, 400.0, 20.0), None, &[], Extras::default(), &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].dir, -1);
        // a repeated minute (source switch) is ignored
        e.minute(&row(320, 100.0, 400.0, 20.0), None, &[], Extras::default(), &mut out);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn trades_fire_within_the_minute_and_the_close_does_not_repeat() {
        let mut e = Engine::new(shipping(VOL_SPIKE, 3.0));
        let mut out = vec![];
        warm(&mut e, &mut out, 300);
        let t0 = 300 * 60_000;
        for k in 0..400 { e.trade(t0 + k * 10, 100.0, 1.0, true, &mut out) }
        assert_eq!(out.len(), 1);
        assert!(out[0].ts < t0 + 4_000, "fired at the crossing trade, {}", out[0].ts - t0);
        e.minute(&row(300, 100.0, 400.0, 400.0), None, &[], Extras::default(), &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn liquidations_fire_the_cascade() {
        let mut e = Engine::new(shipping(LIQ, 5.0));
        let mut out = vec![];
        for t in 0..300 { let mut r = row(t, 100.0, 10.0, 5.0); r.liq_sell = 0.05; e.minute(&r, None, &[], Extras::default(), &mut out) }
        e.liq(300 * 60_000, 100.0, 1.0, true, &mut out);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].kind, out[0].dir), ("liq_cascade", -1));
    }

    #[test]
    fn table_rows_load() {
        let t = "kind\tbase\tthreshold\tpolarity\tship\tn\tprecision\tbaseline\tmean_bp\nbasis\tETH\t2.5\t-1\t1\t40\t0.6\t0.45\t8.0\n";
        let c = Calibration::from_table(t, "ETH");
        assert_eq!(c.rules[5], RuleCal { threshold: 2.5, polarity: -1, ship: true, precision: 0.6, baseline: 0.45, n: 40, mean_bp: 8.0 });
        assert_eq!(Calibration::from_table(t, "DOGE").rules[5].threshold, 2.5);
    }
}
