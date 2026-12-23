//! Market data source per venue (Settings > General > Core server: Auto | Relay | Direct). Auto: every venue streams
//! direct; one whose direct feed stays bad for 20 s (p90 of venue ts -> local receive over 30 s above 1.5 s, or no
//! message for 10 s) or answers a geo refusal (HTTP 451 / 403, at once) moves to the relay, which replays from that
//! venue's last direct event; it moves back after 2 minutes of healthy direct data; at most one switch per venue per
//! 5 minutes. Exactly one source feeds `Agg` per venue: the switch point is a cut per (venue, market, symbol, kind) on
//! exchange ts (trades at the cut's ts are counted), so nothing arrives twice and nothing is skipped. The direct
//! sockets keep running while a venue is on the relay (that is how it is measured), their data held for 30 s for the
//! switch back. Trading never goes through here: orders and account streams have their own connections.
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::{Event, Exchange, Market, Msg};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode { #[default] Auto, Relay, Direct }

static MODE: std::sync::Mutex<Mode> = std::sync::Mutex::new(Mode::Auto);
/// Set from Settings; read by the engine at its next start (with `relay::config`, which is None without an endpoint).
pub fn set_mode(m: Mode) { *MODE.lock().unwrap() = m }
pub fn mode() -> Mode { *MODE.lock().unwrap() }

/// The switch rule's numbers (ms, except `p90_ms`).
#[derive(Clone, Copy, Debug)]
pub struct Limits { pub p90_ms: f64, pub stall_ms: i64, pub hold_ms: i64, pub back_ms: i64, pub min_gap_ms: i64, pub window_ms: i64, pub pending_ms: i64 }

impl Default for Limits {
    fn default() -> Self { Limits { p90_ms: 1500.0, stall_ms: 10_000, hold_ms: 20_000, back_ms: 120_000, min_gap_ms: 300_000, window_ms: 30_000, pending_ms: 30_000 } }
}

/// Where a venue's market data comes from; `Switching` = the relay session is starting, direct still feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Src { Direct, Switching, Relay }

#[derive(Debug, PartialEq)]
pub enum Action { Start { ex: Exchange, from_ms: i64 }, Stop(Exchange) }

/// One venue's source, its direct feed's p90 latency and why.
#[derive(Clone, Debug)]
pub struct State { pub ex: Exchange, pub src: Src, pub why: String, pub p90_ms: Option<f64>, pub since: i64 }

type Key = (Exchange, Market, Arc<str>, &'static str);

/// Last forwarded exchange ts of a key and how many trades carried exactly that ts.
#[derive(Clone, Copy, Default, Debug)]
struct Cut { ts: i64, trades: u32 }

struct Venue {
    src: Src,
    why: String,
    since: i64,
    last_switch: Option<i64>,
    /// (local receive, latency) of direct trades / BBOs in the window
    lat: VecDeque<(i64, i64)>,
    last_msg: i64,
    bad_since: Option<i64>,
    good_since: Option<i64>,
    /// relay messages while Switching; direct messages while on the relay (the last `window_ms`)
    held: VecDeque<Msg>,
}

pub struct Router {
    pub lim: Limits,
    venues: HashMap<Exchange, Venue>,
    last: HashMap<Key, Cut>,
    /// the new source's messages at or before these cuts were delivered by the old one
    skip: HashMap<Key, Cut>,
}

impl Router {
    pub fn new(venues: &[Exchange], now: i64, lim: Limits) -> Router {
        let v = |_| Venue { src: Src::Direct, why: "direct".into(), since: now, last_switch: None, lat: VecDeque::new(), last_msg: now,
            bad_since: None, good_since: None, held: VecDeque::new() };
        Router { lim, venues: venues.iter().map(|e| (*e, v(e))).collect(), last: HashMap::new(), skip: HashMap::new() }
    }

    /// A message from the venue's own connection, received at local `now`.
    pub fn direct(&mut self, m: Msg, now: i64, out: &mut Vec<Msg>) {
        let Some(v) = self.venues.get_mut(&m.ex) else { return out.push(m) };
        v.last_msg = now;
        if matches!(m.ev, Event::Trade { .. } | Event::Bbo { .. }) && m.ts != m.recv { v.lat.push_back((now, (now - m.ts).max(0))) }
        if v.src == Src::Relay {
            v.held.push_back(m);
            while v.held.front().is_some_and(|h| h.recv < now - self.lim.window_ms) { v.held.pop_front(); }
        } else {
            self.forward(m, out)
        }
    }

    /// A message from the relay (only switched venues have a session). The server's per-base records (option stats,
    /// signals; `Event::per_base`) belong to no venue and always pass.
    pub fn relay(&mut self, m: Msg, out: &mut Vec<Msg>) {
        if m.ev.per_base() { return out.push(m) }
        match self.venues.get(&m.ex).map(|v| v.src) {
            Some(Src::Relay) => self.forward(m, out),
            Some(Src::Switching) => self.venues.get_mut(&m.ex).unwrap().held.push_back(m),
            _ => {}
        }
    }

    fn forward(&mut self, m: Msg, out: &mut Vec<Msg>) {
        let key: Key = (m.ex, m.market, m.symbol.clone(), m.ev.kind());
        let trade = matches!(m.ev, Event::Trade { .. });
        if let Some(s) = self.skip.get_mut(&key) {
            if m.ts < s.ts { return }
            if m.ts == s.ts && trade && s.trades > 0 { s.trades -= 1; return }
            if m.ts > s.ts { self.skip.remove(&key); }
        }
        let c = self.last.entry(key).or_default();
        if m.ts > c.ts { *c = Cut { ts: m.ts, trades: u32::from(trade) } } else if m.ts == c.ts && trade { c.trades += 1 }
        out.push(m);
    }

    /// The other source takes `ex` over at the current cuts; `held` (that source's buffered messages) goes first.
    fn take_over(&mut self, ex: Exchange, src: Src, why: String, now: i64, out: &mut Vec<Msg>) {
        for (k, c) in &self.last { if k.0 == ex { self.skip.insert(k.clone(), *c); } }
        let v = self.venues.get_mut(&ex).unwrap();
        let held = std::mem::take(&mut v.held);
        (v.src, v.why, v.since) = (src, why, now);
        for m in held { self.forward(m, out) }
    }

    /// Once a second: health, then the switches. `relay_up(ex)` = that venue's relay session is live; `geo` = venues
    /// that refused this machine (HTTP 451 / 403) lately. Messages released by a switch go to `out`.
    pub fn tick(&mut self, now: i64, relay_up: impl Fn(Exchange) -> bool, geo: &[Exchange], out: &mut Vec<Msg>) -> Vec<Action> {
        let mut acts = vec![];
        let lim = self.lim;
        let mut exs: Vec<Exchange> = self.venues.keys().copied().collect();
        exs.sort_by_key(|e| *e as u8);
        for ex in exs {
            let v = self.venues.get_mut(&ex).unwrap();
            while v.lat.front().is_some_and(|(t, _)| *t < now - lim.window_ms) { v.lat.pop_front(); }
            let p90 = p90(&v.lat);
            let stall = now - v.last_msg;
            let geo_hit = geo.contains(&ex);
            let bad = if geo_hit { Some("refused this region (HTTP 451 / 403)".to_string()) }
                else if stall >= lim.stall_ms { Some(format!("no data for {} s", stall / 1000)) }
                else { p90.filter(|p| *p > lim.p90_ms).map(|p| format!("p90 latency {p:.0} ms")) };
            if bad.is_some() { v.good_since = None; v.bad_since.get_or_insert(now); } else { v.bad_since = None; v.good_since.get_or_insert(now); }
            let may = v.last_switch.is_none_or(|t| now - t >= lim.min_gap_ms);
            match v.src {
                Src::Direct => {
                    if !may { continue }
                    let Some(why) = bad.filter(|_| geo_hit || v.bad_since.is_some_and(|t| now - t >= lim.hold_ms)) else { continue };
                    (v.src, v.why, v.since, v.last_switch) = (Src::Switching, format!("{why}: switching to the relay"), now, Some(now));
                    // from the oldest last event direct delivered (a minute early: the server replays by its own receive time)
                    let from = self.last.iter().filter(|(k, _)| k.0 == ex).map(|(_, c)| c.ts).min().unwrap_or(now).min(now) - 60_000;
                    acts.push(Action::Start { ex, from_ms: from });
                }
                Src::Switching => {
                    if relay_up(ex) {
                        let why = v.why.trim_end_matches(": switching to the relay").to_string();
                        self.take_over(ex, Src::Relay, why, now, out);
                    } else if now - v.since >= lim.pending_ms {
                        (v.src, v.why, v.since) = (Src::Direct, "the relay did not answer: direct".into(), now);
                        v.held.clear();
                        acts.push(Action::Stop(ex));
                    }
                }
                Src::Relay => {
                    let why = if !relay_up(ex) { Some("the relay session ended: direct") }
                        else if may && v.good_since.is_some_and(|t| now - t >= lim.back_ms) { Some("direct healthy again") } else { None };
                    if let Some(why) = why {
                        v.last_switch = Some(now);
                        self.take_over(ex, Src::Direct, why.into(), now, out);
                        acts.push(Action::Stop(ex));
                    }
                }
            }
        }
        acts
    }

    pub fn states(&self) -> Vec<State> {
        let mut v: Vec<State> = self.venues.iter().map(|(ex, v)| State { ex: *ex, src: v.src, why: v.why.clone(), p90_ms: p90(&v.lat), since: v.since }).collect();
        v.sort_by_key(|s| s.ex as u8);
        v
    }
}

fn p90(lat: &VecDeque<(i64, i64)>) -> Option<f64> {
    if lat.len() < 5 { return None }
    let mut v: Vec<i64> = lat.iter().map(|l| l.1).collect();
    let i = (v.len() * 9 / 10).min(v.len() - 1);
    Some(*v.select_nth_unstable(i).1 as f64)
}

/// Venues whose hosts answered 451 / 403 since `since` (a host belongs to the venue whose name it contains).
pub fn geo_refused(since: i64) -> Vec<Exchange> {
    let hosts = crate::ws::geo_hosts(since);
    Exchange::ALL.into_iter().filter(|e| { let n = format!("{e:?}").to_lowercase(); hosts.iter().any(|h| h.contains(&n)) }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Side;

    fn trade(ex: Exchange, ts: i64, recv: i64, i: u32) -> Msg {
        Msg { ex, market: Market::Perp, symbol: "BTCUSDT".into(), ts, recv, ev: Event::Trade { px: 100.0 + f64::from(i), qty: 1.0 + f64::from(i % 7), side: if i % 3 == 0 { Side::Sell } else { Side::Buy } }, by: None }
    }
    fn id(m: &Msg) -> (i64, u64) { match m.ev { Event::Trade { px, .. } => (m.ts, px as u64), _ => (m.ts, 0) } }

    /// One venue's trades (some sharing a ms) through a simulated session: direct is fast, then 3 s late for a while,
    /// then fast again; the relay (when started) replays from `from_ms` and then streams 50 ms behind the venue. Every
    /// trade comes out exactly once and in order (so bars and CVD equal a single source's); it switches to the relay
    /// after the hold and back after the healthy period, and not again inside the 5 minutes.
    #[test]
    fn slow_venue_switches_and_back_exactly_once_each() {
        let ex = Exchange::Bybit;
        let t0 = 1_800_000_000_000i64;
        // 40 minutes, a trade every 100 ms, every 7th trade shares the previous trade's ms
        let trades: Vec<Msg> = (0..24_000u32).map(|i| {
            let ts = t0 + i64::from(i) * 100 - i64::from(i % 7 == 6) * 100;
            trade(ex, ts, 0, i)
        }).collect();
        let slow = |ts: i64| ts >= t0 + 120_000 && ts < t0 + 240_000;
        let lat = |ts: i64| if slow(ts) { 3_000 } else { 20 };
        let mut r = Router::new(&[ex], t0, Limits::default());
        let (mut out, mut acts) = (vec![], vec![]);
        // relay: Some(from) once started; up 500 ms after the start
        let (mut relay_from, mut relay_started, mut relay_next) = (None::<i64>, 0i64, 0usize);
        let mut di = 0;
        let (mut now, end) = (t0, t0 + 2_400_000 + 5_000);
        while now < end {
            // direct deliveries due by now (in order: a late trade holds back the ones behind it, like a socket)
            while di < trades.len() && trades[di].ts + lat(trades[di].ts) <= now {
                let m = Msg { recv: now, ..trades[di].clone() };
                r.direct(m, now, &mut out);
                di += 1;
            }
            if let Some(from) = relay_from {
                if relay_next == usize::MAX { relay_next = trades.iter().position(|t| t.ts >= from).unwrap() }
                while relay_next < trades.len() && trades[relay_next].ts + 50 <= now {
                    r.relay(Msg { recv: trades[relay_next].ts + 50, ..trades[relay_next].clone() }, &mut out);
                    relay_next += 1;
                }
            }
            if now % 1000 == 0 {
                let up = relay_from.is_some() && now >= relay_started + 500;
                for a in r.tick(now, |_| up, &[], &mut out) {
                    match a {
                        Action::Start { from_ms, .. } => { (relay_from, relay_started, relay_next) = (Some(from_ms), now, usize::MAX) }
                        Action::Stop(_) => relay_from = None,
                    }
                    acts.push((now, r.states()[0].src));
                }
            }
            now += 10;
        }
        let (got, want): (Vec<_>, Vec<_>) = (out.iter().map(id).collect(), trades.iter().map(id).filter(|(ts, _)| *ts + 3_000 < end).collect());
        assert_eq!(got[..want.len()], want[..], "every trade once, in order");
        assert!(got.len() - want.len() < 40, "only the trades of the last seconds beyond the cut-off");
        // to the relay 20 s after the p90 crossed 1.5 s (the window fills over a few seconds), back 2 min after recovery,
        // and the second slow-free period never switched again
        let starts: Vec<i64> = acts.iter().filter(|a| a.1 == Src::Switching).map(|a| a.0 - t0).collect();
        let stops: Vec<i64> = acts.iter().filter(|a| a.1 == Src::Direct).map(|a| a.0 - t0).collect();
        eprintln!("switch to relay at +{starts:?} ms, back to direct at +{stops:?} ms");
        assert_eq!(starts.len(), 1);
        assert!(starts[0] > 120_000 + 20_000 && starts[0] < 120_000 + 30_000, "{starts:?}");
        assert_eq!(stops.len(), 1);
        // healthy 2 minutes after the slow trades left the 30 s window (~+393 s), but not before 5 minutes after the
        // first switch: that one decides
        assert!(stops[0] >= starts[0] + 300_000 && stops[0] < starts[0] + 302_000, "{stops:?}");
    }

    /// A geo refusal moves the venue at once (no 20 s hold); a relay that never comes up gives the venue back.
    #[test]
    fn geo_refusal_switches_at_once() {
        let (ex, t0) = (Exchange::Binance, 1_800_000_000_000i64);
        let mut r = Router::new(&[ex, Exchange::Okx], t0, Limits::default());
        let mut out = vec![];
        r.direct(trade(ex, t0 - 5, t0, 1), t0, &mut out);
        let acts = r.tick(t0 + 1000, |_| false, &[ex], &mut out);
        assert_eq!(acts, [Action::Start { ex, from_ms: t0 - 5 - 60_000 }]);
        assert!(r.states()[0].why.contains("451"));
        // OKX was fine: still direct
        assert_eq!(r.states().iter().find(|s| s.ex == Exchange::Okx).unwrap().src, Src::Direct);
        // the relay never answers: back to direct after 30 s, and no new attempt inside 5 minutes
        // (OKX, silent here, stalls too and follows its own rule: only Binance's actions are checked)
        let mut binance = |t| r.tick(t, |_| false, &[ex], &mut out).into_iter().filter(|a| matches!(a, Action::Start { ex: e, .. } | Action::Stop(e) if *e == ex)).collect::<Vec<_>>();
        assert!(binance(t0 + 20_000).is_empty());
        assert_eq!(binance(t0 + 31_000), [Action::Stop(ex)]);
        assert!(binance(t0 + 60_000).is_empty());
        assert!(matches!(binance(t0 + 302_000)[..], [Action::Start { .. }]));
    }

    #[test]
    fn geo_hosts_map_to_venues() {
        crate::ws::note_geo("https://fapi.binance.com/fapi/v1/depth?symbol=BTCUSDT", 451);
        crate::ws::note_geo("wss://stream.bybit.com/v5/public/linear", 403);
        crate::ws::note_geo("https://www.okx.com/api", 500);
        let g = geo_refused(crate::now_ms() - 1000);
        assert!(g.contains(&Exchange::Binance) && g.contains(&Exchange::Bybit) && !g.contains(&Exchange::Okx));
    }
}
