//! Background data engine: one tokio runtime per subscribed base asset, feeding a shared `Agg`.
//! Switching the base drops the whole runtime, which cancels every connector task (some
//! connectors spawn nested tasks, so aborting handles one by one would leak).
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::collections::VecDeque;
use depth::trade::{self, Balance, Keys, Mode, OpenOrder, OrderReq, Position, Rules};
use depth::{agg::Agg, ex, now_ms, Event, Exchange, History, Market, Msg, Sub, Tx};
use depth::hunter::{Op, Row, Scan, Src};
use depth::relay::ServerTicker;
use tokio::sync::mpsc::unbounded_channel;

pub const HISTORY_MINUTES: usize = 1000;
const HISTORY_MARKETS: [Market; 2] = [Market::Spot, Market::Perp];
/// A keyed margin borrow rate is read again only when it is at least this old.
const BORROW_TTL_MS: i64 = 3_600_000;

/// Private account state for venues with Keychain keys, refreshed every 2s.
#[derive(Default)]
pub struct Account {
    /// the ACTIVE keys: demo keys on every tradable venue in demo mode, else the Keychain's (`Engine::real_keys`)
    pub keys: HashMap<Exchange, Keys>,
    /// protection buy priced for the insurance dialog: (venue, option symbol) -> plan or error
    pub opt_plan: Option<((Exchange, String), Result<trade::OptBuy, String>)>,
    /// per keyed venue: may the key trade (false = read-only); absent = unknown / not asked
    pub can_trade: HashMap<Exchange, bool>,
    pub positions: Vec<Position>,
    /// held options (bought protection), every venue
    pub opts: Vec<trade::OptPos>,
    /// spot: resting orders and wallet coins per venue (trade::spot::VENUES)
    pub spot_orders: Vec<trade::OpenOrder>,
    pub spot_bal: HashMap<Exchange, Vec<trade::spot::Bal>>,
    /// margin (Margin mode): Binance cross-margin orders of `margin_sym` (Bybit's come with spot_orders),
    /// margin wallet coins with loans per venue
    pub margin_orders: Vec<trade::OpenOrder>,
    pub margin_bal: HashMap<Exchange, Vec<trade::spot::Bal>>,
    pub margin_sym: Option<String>,
    /// resting option orders (option venues), refreshed on resync and after our own option orders
    pub opt_orders: Vec<trade::OpenOrder>,
    pub orders: Vec<OpenOrder>,
    pub balances: HashMap<Exchange, Balance>,
    pub rules: HashMap<(Exchange, String), Rules>,
    /// position mode per (venue, symbol), read from the venue (None while being fetched)
    pub modes: HashMap<(Exchange, String), Option<Mode>>,
    /// leverage setting per (venue, symbol): read once, then kept current by position pushes
    pub levs: HashMap<(Exchange, String), f64>,
    /// last failed mode/leverage lookup: retried after 30s, never every frame
    lookup_failed: HashMap<(Exchange, String), i64>,
    pub errors: HashMap<Exchange, String>,
    /// order round trip (submit -> exchange ack), smoothed ms
    pub order_rtt: HashMap<Exchange, f64>,
    /// (local ms, message, ok), newest last
    pub log: VecDeque<(i64, String, bool)>,
    /// every account per venue with notes (missing permissions) and fetch time; loaded on demand
    pub wallets: HashMap<Exchange, (Vec<trade::Wallet>, Vec<String>, i64)>,
    pub wallets_loading: std::collections::HashSet<Exchange>,
    /// active TP/SL (whole-position and partial) across venues, pushed by the private streams
    pub tpsl: Vec<trade::tpsl::TpSl>,
    /// funding paid / received since open per open position (venue, symbol, side); see `funding_due`
    pub funding_paid: HashMap<(Exchange, String, depth::Side), FundingSlot>,
    /// client-side execution jobs (TWAP), newest last
    pub algos: Vec<AlgoJob>,
    /// venue maximum leverage per (venue, symbol), read when the leverage sheet opens
    pub max_levs: HashMap<(Exchange, String), f64>,
    /// order / trade / closed-PnL history per venue with fetch time; loaded on demand
    pub history: HashMap<Exchange, (trade::History, i64)>,
    pub history_loading: std::collections::HashSet<Exchange>,
    /// bumped when own fills were stored (the chart re-reads them from the db); (venue, symbol)
    /// pairs already back-filled over REST this session
    pub fills_ver: u64,
    /// live fills (fill sound + toast) and the newest one: pushed fills on Binance / Bybit, a
    /// pushed position size change on the other venues
    pub fill_seq: u64,
    pub last_fill: Option<FillNote>,
    /// when each venue's private stream last (re)subscribed: position pushes right after are its
    /// snapshot, not fills
    pub resync_ms: HashMap<Exchange, i64>,
    pub fills_done: std::collections::HashSet<(Exchange, String)>,
    pub transferring: bool,
    /// auto top-up rules per venue (persisted in settings.json) and the last time one fired
    pub auto: HashMap<Exchange, AutoTopUp>,
    auto_last: HashMap<Exchange, i64>,
    /// pre-trade risk limits (Settings > Trading), copied from the prefs
    pub limits: depth::risk::Limits,
    /// each keyed venue's equity at the start of the local day (day number in the display time
    /// zone): the daily loss stop's baseline, persisted in settings.json
    pub day_start: (i64, HashMap<Exchange, f64>),
    /// TP/SL waiting for their entry order to fill (persisted in settings.json)
    pub tpsl_wait: Vec<TpSlWait>,
    /// bumped by the kill switch: scaled ladders and sequential orders started before it stop
    pub kill_gen: u64,
    /// the last kill switch run, for its report
    pub kill: Option<KillReport>,
    /// the last routed orders as sent (newest last, at most 10): each leg's state for the order panel
    pub plans: VecDeque<PlanRun>,
    /// orders whose request got no readable answer and that no push has shown yet: (venue, client id)
    pub unknown: Vec<(Exchange, String)>,
}

/// What became of one order request: the venue's id, refused (or never sent), or unknown: no
/// answer could be read, so it may be live. Unknown orders are looked up by client id, never re-sent.
#[derive(Clone, Debug, PartialEq)]
pub enum Sent { Ok(String), Failed, Unknown }

/// One routed order as sent: its legs by client id, for the panel (and "retry remainder").
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRun { pub ts: i64, pub legs: Vec<LegRun> }
#[derive(Clone, Debug, PartialEq)]
pub struct LegRun { pub ex: Exchange, pub client_id: String, pub qty: f64, pub state: LegState }
#[derive(Clone, Debug, PartialEq)]
pub enum LegState { Sent, Ok(String), Live(String), Filled, Failed(String), Unknown }

impl LegState {
    /// (state word for the panel, detail)
    pub fn label(&self) -> (&'static str, String) {
        match self {
            LegState::Sent => ("sent", String::new()), LegState::Ok(id) => ("ok", id.clone()), LegState::Live(id) => ("live", id.clone()),
            LegState::Filled => ("filled", String::new()), LegState::Failed(e) => ("failed", e.clone()), LegState::Unknown => ("unknown", String::new()),
        }
    }
}

impl Account {
    /// A routed order about to be sent: every leg "sent" until its venue answers.
    pub(crate) fn record_plan(&mut self, legs: &[depth::route::Leg]) {
        let legs = legs.iter().filter_map(|l| Some(LegRun { ex: l.ex, client_id: l.req.client_id.clone()?, qty: l.req.qty, state: LegState::Sent })).collect();
        self.plans.push_back(PlanRun { ts: now_ms(), legs });
        if self.plans.len() > 10 { self.plans.pop_front(); }
    }

    fn set_leg(&mut self, cid: &str, s: &LegState) {
        for l in self.plans.iter_mut().flat_map(|p| p.legs.iter_mut()).filter(|l| l.client_id == cid) { l.state = s.clone(); }
    }
}

/// The part of a routed order to route again: what failed, once no leg is still sent or unknown.
pub(crate) fn remainder(p: &PlanRun) -> Option<f64> {
    if p.legs.iter().any(|l| matches!(l.state, LegState::Sent | LegState::Unknown)) { return None; }
    let q: f64 = p.legs.iter().filter(|l| matches!(l.state, LegState::Failed(_))).map(|l| l.qty).sum();
    (q > 0.0).then_some(q)
}

/// A pushed order carrying the client id of an order not known to be live (no answer read, or
/// looked up and not found): the venue has it after all.
fn found_by_push(a: &mut Account, ex: Exchange, ev: &trade::AccEvent) {
    let trade::AccEvent::Order(o) = ev else { return };
    let Some(cid) = o.client_id.as_deref() else { return };
    let was = a.unknown.iter().position(|u| u.0 == ex && u.1 == cid).map(|i| a.unknown.remove(i)).is_some();
    let mut late = false;
    for l in a.plans.iter_mut().flat_map(|p| p.legs.iter_mut()).filter(|l| l.ex == ex && l.client_id == cid) {
        late |= matches!(l.state, LegState::Unknown | LegState::Failed(_));
        if !matches!(l.state, LegState::Ok(_)) { l.state = LegState::Live(o.id.clone()); }
    }
    if was || late { a.note(format!("OK {ex:?} {} order {cid} is on the venue after all (id {})", o.symbol, o.id), true); }
}

/// A client id for an order that has none yet (routed legs carry the planner's), unique in this run.
fn new_cid() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("t1m{:x}{:03x}", now_ms(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 4096)
}

/// The one lookup of an order whose request got no readable answer, 10 s later and only if no push
/// has shown it meanwhile: live, filled, ended unfilled or not placed, noted in the order log and on
/// its leg (a TP/SL waiting on it learns the same). Never re-sent.
async fn look_up(account: &Arc<Mutex<Account>>, ex: Exchange, symbol: String, cid: String) {
    tokio::time::sleep(Duration::from_secs(10)).await;
    let k = {
        let a = account.lock().unwrap();
        if !a.unknown.iter().any(|u| u.0 == ex && u.1 == cid) { return; }
        a.keys.get(&ex).cloned()
    };
    let r = match k { Some(k) => trade::order_by_client_id(ex, &k, &symbol, &cid).await, None => Err(anyhow::anyhow!("no API key")) };
    let mut a = account.lock().unwrap();
    // a push that came while asking wins
    let Some(i) = a.unknown.iter().position(|u| u.0 == ex && u.1 == cid) else { return };
    a.unknown.remove(i);
    let (state, msg) = match &r {
        Ok(Some(trade::Found::Open(o))) => (LegState::Live(o.id.clone()), format!("is live on the venue (id {})", o.id)),
        Ok(Some(trade::Found::Done { id, filled, status })) if *filled > 0.0 => (LegState::Filled, format!("filled {filled} ({status}, id {id})")),
        Ok(Some(trade::Found::Done { status, .. })) => (LegState::Failed(format!("ended {status} unfilled")), format!("ended {status} without a fill")),
        Ok(None) => (LegState::Failed("not placed (no answer)".into()), "was not placed".into()),
        Err(e) => (LegState::Unknown, format!("could not be looked up ({e:#}): check the venue for it")),
    };
    let ok = matches!(state, LegState::Live(_) | LegState::Filled);
    a.note(format!("{} {ex:?} {symbol} order {cid} {msg}", if ok { "OK" } else { "NOTE" }), ok);
    a.set_leg(&cid, &state);
    // a failed lookup leaves a waiting TP/SL to the next snapshot
    if let Ok(found) = r { if let Some(w) = a.tpsl_wait.iter().find(|w| w.ex == ex && w.client_id == cid).cloned() { resolve(&mut a, &w, Ok(found), now_ms()); } }
}

/// One kill switch run: per keyed venue, every step's line (ok or failed) and whether it is done.
#[derive(Clone, Debug, Default)]
pub struct KillReport { pub started_ms: i64, pub venues: Vec<(Exchange, Vec<(String, bool)>, bool)> }

/// What the kill switch will act on, per keyed venue: (venue, orders, TP/SL, algorithms with the
/// waiting TP/SL, positions), then what it leaves alone there (`kill_opts`).
pub(crate) fn kill_plan(a: &Account) -> Vec<(Exchange, usize, usize, usize, usize, (usize, usize))> {
    let mut v: Vec<_> = a.keys.keys().map(|&e| (e,
        a.orders.iter().filter(|o| o.ex == e).count(),
        a.tpsl.iter().filter(|t| t.ex == e).count(),
        a.algos.iter().filter(|j| j.ex == e && !j.cancelled && j.status != "done").count() + a.tpsl_wait.iter().filter(|w| w.ex == e).count(),
        a.positions.iter().filter(|p| p.ex == e && p.qty > 0.0).count(),
        kill_opts(a, e))).collect();
    v.sort_by_key(|x| x.0 as u8);
    v
}

/// The kill switch never touches options: what it leaves on `ex`, (resting option orders, held options).
fn kill_opts(a: &Account, ex: Exchange) -> (usize, usize) {
    (a.opt_orders.iter().filter(|o| o.ex == ex).count(), a.opts.iter().filter(|p| p.ex == ex && p.qty > 0.0).count())
}

/// The kill switch's last line on an option venue: the options it left alone, not ok while there are any.
fn kill_opts_line(a: &Account, ex: Exchange) -> Option<(String, bool)> {
    let (o, p) = kill_opts(a, ex);
    trade::OPTION_VENUES.contains(&ex).then(|| (format!("options not touched by the kill switch: {o} resting option orders, {p} held options left as they are"), o + p == 0))
}

fn market_close(p: &Position) -> (OrderReq, f64) {
    (OrderReq { symbol: p.symbol.clone(), pos: p.side, close: true, kind: trade::Kind::Market, qty: p.qty, client_id: None, attach: None }, if p.mark > 0.0 { p.mark } else { p.entry })
}

/// The kill switch's closes of one venue's positions (as the venue reports them): the planner's
/// slippage-capped leg where there is one for the position, sized to what the venue holds, else a
/// market close; and whether a capped leg went out as a limit (its unfilled rest: `kill_rest`).
fn kill_closes(ps: &[Position], capped: &[(OrderReq, f64)]) -> (Vec<(OrderReq, f64)>, bool) {
    let mut limited = false;
    let out = ps.iter().filter(|p| p.qty > 0.0).map(|p| match capped.iter().find(|(r, _)| r.symbol == p.symbol && r.pos == p.side) {
        Some((r, px)) => { limited |= r.kind != trade::Kind::Market; (OrderReq { qty: p.qty, ..r.clone() }, *px) }
        None => market_close(p),
    }).collect();
    (out, limited)
}

/// What is left of positions a capped limit leg was sent for: closed at market.
fn kill_rest(after: &[Position], capped: &[(OrderReq, f64)]) -> Vec<(OrderReq, f64)> {
    after.iter().filter(|p| p.qty > 0.0 && capped.iter().any(|(r, _)| r.symbol == p.symbol && r.pos == p.side && r.kind != trade::Kind::Market)).map(market_close).collect()
}

/// One line of the kill switch report (and of the order log).
fn kill_line(account: &Arc<Mutex<Account>>, ex: Exchange, msg: String, ok: bool) {
    let mut a = account.lock().unwrap();
    if let Some(v) = a.kill.as_mut().and_then(|k| k.venues.iter_mut().find(|v| v.0 == ex)) { v.1.push((msg.clone(), ok)); }
    a.note(format!("KILL {ex:?} {msg}"), ok);
}

/// The kill switch on one venue, step by step, each step reported whatever the one before did:
/// cancel its orders (trade::cancel_all), its TP/SL (tpsl::cancel_all) and its venue-run TWAPs,
/// read its positions once (the local ones if that fails), close them (`kill_closes`), then close at
/// market what a capped leg left (one more read).
async fn kill_venue(account: &Arc<Mutex<Account>>, ex: Exchange, k: &Keys, twaps: Vec<(u64, String, String)>, capped: Vec<(OrderReq, f64)>) {
    let line = |msg: String, ok: bool| kill_line(account, ex, msg, ok);
    let report = |what: &str, r: anyhow::Result<trade::CancelReport>| match r {
        Ok(r) => { line(format!("{what}: {} cancelled", r.sent), true); for f in r.failed { line(format!("{what}: {f}"), false); } }
        Err(e) => line(format!("{what}: {e:#}"), false),
    };
    let orders: Vec<OpenOrder> = account.lock().unwrap().orders.iter().filter(|o| o.ex == ex).cloned().collect();
    report("orders", trade::cancel_all(ex, k, &orders).await);
    let tps: Vec<trade::tpsl::TpSl> = account.lock().unwrap().tpsl.iter().filter(|t| t.ex == ex).cloned().collect();
    if !tps.is_empty() { report("TP/SL", trade::tpsl::cancel_all(ex, k, &tps).await); }
    for (id, symbol, vid) in twaps {
        let r = trade::cancel_twap(ex, k, &symbol, &vid).await;
        if let Some(j) = account.lock().unwrap().algos.iter_mut().find(|j| j.id == id) {
            j.status = match &r { Ok(()) => "cancelled".into(), Err(e) => format!("cancel failed: {e:#}") };
            j.end_ms = now_ms();
        }
        match r { Ok(()) => line(format!("TWAP {vid} cancelled"), true), Err(e) => line(format!("TWAP {vid}: {e:#}"), false) }
    }
    let ps = match trade::positions(ex, k).await {
        Ok(p) => p,
        Err(e) => { line(format!("positions: {e:#}; closing the positions Depth shows"), false); account.lock().unwrap().positions.iter().filter(|p| p.ex == ex).cloned().collect() }
    };
    let (closes, limited) = kill_closes(&ps, &capped);
    if closes.is_empty() { line("no position".into(), true); }
    let close = |req: OrderReq, px: f64| async move {
        let sent = place_logged(account, ex, &req, px, k.demo).await;
        let side = if req.pos == depth::Side::Buy { "long" } else { "short" };
        let how = match sent { Sent::Ok(_) => "sent", Sent::Failed => "FAILED, see the order log", Sent::Unknown => "NO ANSWER, being looked up by client id (see the order log)" };
        kill_line(account, ex, format!("close {} {side} {} {}: {how}", req.symbol, req.qty, req.kind.label()), matches!(sent, Sent::Ok(_)));
    };
    for (req, px) in closes { close(req, px).await; }
    if limited {
        // an IOC is matched by the time the venue answers on most venues, not all: a moment before reading
        // what is left (a reduce-only market close never flips the position if it read too much)
        tokio::time::sleep(Duration::from_millis(500)).await;
        match trade::positions(ex, k).await {
            Ok(after) => for (req, px) in kill_rest(&after, &capped) { close(req, px).await; },
            Err(e) => line(format!("positions after the capped closes: {e:#}; check the venue"), false),
        }
    }
}

/// A TP/SL sent with an opening order on a venue that cannot attach it to the order
/// (`Caps.attach_tpsl` false): set for the whole position once that order is known to have filled
/// and the position exists, dropped with a note when the order ended without a fill. The order is
/// matched by its client id / venue id only, never by "some order on the symbol", so it can never
/// land on an unrelated later fill. Kept across restarts and checked against the venue again.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TpSlWait {
    pub ex: Exchange, pub symbol: String, pub pos: depth::Side,
    pub tp: Option<f64>, pub sl: Option<f64>, pub trigger: trade::tpsl::Trigger,
    /// the entry order: our client id, and the venue's id once known
    pub client_id: String, pub order_id: Option<String>,
    pub created_ms: i64,
    /// when the entry order was first seen filling (local ms)
    pub filled_ms: Option<i64>,
    /// a lookup by client id is running
    #[serde(skip)] pub checking: bool,
    /// the venue's positions are loaded since it was created; `restored`: read from disk and not yet
    /// seen resting in the venue's first snapshot (both false / true until then)
    #[serde(skip)] pub armed: bool,
    #[serde(skip)] pub restored: bool,
}

impl TpSlWait {
    pub fn new(ex: Exchange, req: &OrderReq, a: trade::tpsl::Attach, now: i64) -> Option<Self> {
        Some(TpSlWait { ex, symbol: req.symbol.clone(), pos: req.pos, tp: a.tp, sl: a.sl, trigger: a.trigger, client_id: req.client_id.clone()?,
            order_id: None, created_ms: now, filled_ms: None, checking: false, armed: true, restored: false })
    }
}

/// What a waiting TP/SL asks for, run after the account lock is released.
#[derive(Debug, PartialEq)]
pub enum WaitAct { Fire(TpSlWait), Check(TpSlWait) }

/// A pushed order change for the waiting TP/SL: the entry order's venue id is learnt from its
/// client id, a fill of it marks the entry filled, and its end without a known fill asks the venue
/// (one lookup by client id: OrderDone does not say filled or cancelled).
fn wait_touch(a: &mut Account, ex: Exchange, ev: &trade::AccEvent, now: i64) -> Vec<WaitAct> {
    use trade::AccEvent as E;
    let mut out = vec![];
    for w in a.tpsl_wait.iter_mut().filter(|w| w.ex == ex) {
        match ev {
            // venue ids are unique per symbol only (Binance)
            E::Order(o) if o.symbol == w.symbol && (o.client_id.as_deref() == Some(w.client_id.as_str()) || w.order_id.as_deref() == Some(o.id.as_str())) => {
                w.order_id = Some(o.id.clone());
                if o.filled > 0.0 { w.filled_ms.get_or_insert(now); }
            }
            E::OrderDone { id } if w.order_id.as_deref() == Some(id.as_str()) && w.filled_ms.is_none() && !w.checking => {
                w.checking = true;
                out.push(WaitAct::Check(w.clone()));
            }
            _ => {}
        }
    }
    out
}

/// Filled entries fire once their position exists (or are dropped when it does not appear within
/// 30 s: closed again before its TP/SL was set); entries unfilled after a day are dropped.
fn settle(a: &mut Account, now: i64) -> Vec<WaitAct> {
    let (mut out, mut notes) = (vec![], vec![]);
    let positions = &a.positions;
    a.tpsl_wait.retain(|w| {
        if !w.armed { return true; }
        let held = positions.iter().any(|p| p.ex == w.ex && p.symbol == w.symbol && p.side == w.pos && p.qty > 0.0);
        match w.filled_ms {
            Some(_) if held => { out.push(WaitAct::Fire(w.clone())); false }
            Some(t) if now - t > 30_000 => { notes.push(format!("NOTE {:?} {}: TP/SL not set, the position its order {} opened is gone", w.ex, w.symbol, w.client_id)); false }
            None if now - w.created_ms > 86_400_000 => { notes.push(format!("NOTE {:?} {}: TP/SL dropped, its order {} has not filled in a day", w.ex, w.symbol, w.client_id)); false }
            _ => true,
        }
    });
    for n in notes { a.note(n, false); }
    out
}

/// After a snapshot of `ex` (connect, reconnect, the 5-minute reconcile): an entry read from disk is
/// re-armed while its order still rests, else dropped with a notice (it may have filled while Depth was
/// closed, but the position now there may be a later, unrelated one); an entry whose order is not
/// resting and whose fill is not known is checked with the venue once (pushes missed while
/// disconnected). A fresh entry still being placed waits.
fn rearm(a: &mut Account, ex: Exchange, now: i64) -> Vec<WaitAct> {
    let (mut out, mut notes) = (vec![], vec![]);
    let orders = &a.orders;
    a.tpsl_wait.retain_mut(|w| {
        if w.ex != ex { return true; }
        let resting = orders.iter().find(|o| o.ex == ex && o.symbol == w.symbol && (w.order_id.as_deref() == Some(o.id.as_str()) || o.client_id.as_deref() == Some(w.client_id.as_str())));
        if let Some(o) = resting {
            (w.armed, w.restored) = (true, false);
            w.order_id = Some(o.id.clone());
            if o.filled > 0.0 { w.filled_ms.get_or_insert(now); }
        } else if w.restored {
            notes.push(format!("NOTE {ex:?} {}: TP/SL dropped after the restart, its order {} no longer rests (it may have filled while Depth was closed): set it from the positions table", w.symbol, w.client_id));
            return false;
        } else if w.filled_ms.is_none() && !w.checking && (w.order_id.is_some() || now - w.created_ms > 15_000) {
            w.checking = true;
            out.push(WaitAct::Check(w.clone()));
        }
        true
    });
    for n in notes { a.note(n, false); }
    out.extend(settle(a, now));
    out
}

/// The venue's answer for a checked entry: still open (filled or not), finished with a fill, or
/// finished / unknown without one (dropped with a note; a failed lookup too: never a stale TP/SL).
fn resolve(a: &mut Account, w: &TpSlWait, r: anyhow::Result<Option<trade::Found>>, now: i64) {
    let Some(i) = a.tpsl_wait.iter().position(|x| x.ex == w.ex && x.client_id == w.client_id) else { return };
    let x = &mut a.tpsl_wait[i];
    x.checking = false;
    let gone = match r {
        Ok(Some(trade::Found::Open(o))) => { x.order_id = Some(o.id); if o.filled > 0.0 { x.filled_ms.get_or_insert(now); } None }
        Ok(Some(trade::Found::Done { filled, .. })) if filled > 0.0 => { x.filled_ms.get_or_insert(now); None }
        Ok(Some(trade::Found::Done { status, .. })) => Some(format!("its order {} ended {status} without a fill", w.client_id)),
        Ok(None) => Some(format!("its order {} is not on the venue", w.client_id)),
        Err(e) => Some(format!("could not confirm a fill of its order {} ({e:#}); set it from the positions table if it filled", w.client_id)),
    };
    if let Some(why) = gone {
        a.tpsl_wait.remove(i);
        a.note(format!("NOTE {:?} {}: TP/SL dropped, {why}", w.ex, w.symbol), false);
    }
}

/// Runs what the waiting TP/SL asked for: set a TP/SL (the venue's whole-position one), or look an
/// entry order up by client id (once) and act on the answer.
fn run_wait(account: &Arc<Mutex<Account>>, acts: Vec<WaitAct>, ctx: &eframe::egui::Context) {
    for act in acts {
        let (account, ctx) = (account.clone(), ctx.clone());
        tokio::spawn(async move {
            match act {
                WaitAct::Fire(w) => set_tpsl_logged(&account, w.ex, w.symbol, w.pos, w.tp, w.sl, None, w.trigger).await,
                WaitAct::Check(w) => {
                    let k = account.lock().unwrap().keys.get(&w.ex).cloned();
                    let r = match k { Some(k) => trade::order_by_client_id(w.ex, &k, &w.symbol, &w.client_id).await, None => Err(anyhow::anyhow!("no API key")) };
                    let acts = { let mut a = account.lock().unwrap(); resolve(&mut a, &w, r, now_ms()); settle(&mut a, now_ms()) };
                    run_wait(&account, acts, &ctx);
                }
            }
            ctx.request_repaint();
        });
    }
}

/// A REST snapshot of `ex`, then the waiting TP/SL checked against it.
async fn snapshot(account: &Arc<Mutex<Account>>, ex: Exchange, ctx: &eframe::egui::Context) {
    refresh_venue(account, ex).await;
    let acts = rearm(&mut account.lock().unwrap(), ex, now_ms());
    run_wait(account, acts, ctx);
}

/// Keep the margin account's available balance topped up: when it drops below `min` USD, move
/// USDT from the venue's other accounts (Bybit FUND, EARN; Binance SPOT, FUNDING, EARN) up to
/// `target`. At most once a minute per venue; every transfer lands in the order log.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AutoTopUp { pub enabled: bool, pub min: f64, pub target: f64 }

impl Account {
    pub(crate) fn note(&mut self, msg: String, ok: bool) {
        if !ok { eprintln!("[trade] {msg}"); }
        self.log.push_back((now_ms(), msg, ok));
        if self.log.len() > 200 { self.log.pop_front(); }
    }
}

/// A fill for the toast: venue, symbol, side, size, price when the venue said it.
#[derive(Clone, Debug)]
pub struct FillNote { pub ex: Exchange, pub symbol: String, pub buy: bool, pub qty: f64, pub price: Option<f64> }

/// One USDT perpetual for the symbol picker.
#[derive(Clone, Debug)]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Ticker { pub base: String, pub last: f64, pub chg_pct: f64, pub quote_vol: f64,
    /// 24h high / low from the first venue listing it; base volume summed across venues
    pub high: f64, pub low: f64, pub base_vol: f64,
    /// the venues listing it, in `all_tickers` order (`Ticker::on` drops the ones switched off)
    #[serde(default)] pub per: Vec<Share>,
    /// open interest in USD(T), one side, summed across venues (Binance from `BIN_OI`, which trails by up to ~15 min)
    #[serde(default)] pub oi_usd: f64,
    /// hourly funding of the first venue with a known interval (Binance, Bybit, Hyperliquid)
    #[serde(default)] pub funding_h: Option<f64> }

/// One venue's part of a picker row.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Share { pub ex: Exchange, pub vol: f64, pub oi_usd: f64, pub funding_h: Option<f64> }

impl Ticker {
    /// The row over the venues switched on (volume, OI and funding from those only); None when every venue
    /// listing it is off. A row without the split (an older cache) is kept as it is.
    pub fn on(mut self, off: &std::collections::HashSet<Exchange>) -> Option<Ticker> {
        if self.per.is_empty() { return Some(self); }
        self.per.retain(|s| !off.contains(&s.ex));
        if self.per.is_empty() { return None; }
        self.quote_vol = self.per.iter().map(|s| s.vol).sum();
        self.oi_usd = self.per.iter().map(|s| s.oi_usd).sum();
        self.funding_h = self.per.iter().find_map(|s| s.funding_h);
        Some(self)
    }
}

/// A client-side execution job (TWAP) as shown in the Algos tab.
#[derive(Clone, Debug)]
pub struct AlgoJob {
    pub id: u64, pub ex: Exchange, pub symbol: String, pub buy: bool, pub close: bool,
    pub total: f64, pub sent: f64, pub slices: usize, pub done: usize,
    pub started_ms: i64, pub end_ms: i64, pub status: String, pub cancelled: bool,
    /// run by the venue (Binance / Hyperliquid TWAP): its id there, to cancel it
    pub venue_id: Option<String>,
}

fn set_status(account: &Arc<Mutex<Account>>, id: u64, s: &str) {
    if let Some(j) = account.lock().unwrap().algos.iter_mut().find(|j| j.id == id) { if j.status != s { j.status = s.into(); } }
}

/// Place one order with the account's keys, cached rules and position mode; logs the outcome in
/// the order log and tracks the round trip. Returns the venue's order id.
/// Asks the venue once whether the key may trade (read-only keys disable the order buttons).
fn check_perms(rt: &tokio::runtime::Runtime, account: &Arc<Mutex<Account>>, ex: Exchange, k: Keys) {
    let account = account.clone();
    rt.spawn(async move {
        match trade::can_trade(ex, &k).await {
            Ok(Some(ok)) => { account.lock().unwrap().can_trade.insert(ex, ok); }
            Ok(None) => {}
            Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} key permissions: {e:#}\n")),
        }
    });
}

/// The day's PnL over the keyed tradable venues: equity now minus each venue's equity at the start of the
/// local day (`off`: UTC offset of the display time zone, ms). A venue seen first today, or first
/// after midnight, takes its equity now as the baseline. None before any balance. Deribit (options
/// only, coin collateral valued in USD) does not count: a coin move is not trading PnL.
/// ponytail: equity-based, so funding, fees and transfers made outside Depth count as PnL
pub(crate) fn day_pnl(a: &mut Account, now: i64, off: i64) -> Option<f64> {
    let day = (now + off).div_euclid(86_400_000);
    if a.day_start.0 != day { a.day_start = (day, HashMap::new()); }
    let (keys, base) = (&a.keys, &mut a.day_start.1);
    a.balances.iter().filter(|(e, _)| keys.contains_key(e) && trade::TRADABLE.contains(e)).fold(None, |s, (e, b)| Some(s.unwrap_or(0.0) + b.equity - *base.entry(*e).or_insert(b.equity)))
}

/// A transfer Depth made into or out of a venue's margin account moves that venue's day baseline
/// with it, so it counts as neither profit nor loss.
/// ponytail: stablecoins only (amount = USD); a coin moved in as collateral still shows as PnL
fn shift_day(a: &mut Account, ex: Exchange, from: &str, to: &str, coin: &str, amount: f64) {
    if !matches!(coin, "USDT" | "USDC" | "USD") { return; }
    let m = |id: &str| if trade::MARGIN_IDS.contains(&id) { 1.0 } else { 0.0 };
    if let Some(b) = a.day_start.1.get_mut(&ex) { *b += amount * (m(to) - m(from)); }
}

/// The risk check's view of an order on `ex`: the venue's own price (`ref_px`, the touch or mid the
/// order was priced from, else the mark of a position held there; never the composite index),
/// everything held in the symbol on every venue at its mark, both sides, and the day's PnL; with the
/// part of a one-way order that closes the opposite position first.
/// ponytail: held positions and this guard count USD / USDC 1:1 with USDT (a few bp off); the route
/// preview (`check_plan`) values each leg at the live rate
pub(crate) fn risk_ctx(a: &mut Account, ex: Exchange, req: &OrderReq, ref_px: f64, now: i64, off: i64) -> (depth::risk::Ctx, f64) {
    let sym = |p: &&Position| p.symbol == req.symbol;
    let mark = Some(ref_px).filter(|x| *x > 0.0).or_else(|| a.positions.iter().filter(sym).find(|p| p.ex == ex && p.mark > 0.0).map(|p| p.mark));
    let held_usdt = a.positions.iter().filter(sym).map(|p| p.qty * p.mark).sum();
    let one_way = a.modes.get(&(ex, req.symbol.clone())).copied().flatten() == Some(Mode::OneWay);
    let reduces = if one_way && !req.close { a.positions.iter().filter(sym).filter(|p| p.ex == ex && p.side != req.pos).map(|p| p.qty).sum() } else { 0.0 };
    (depth::risk::Ctx { mark, fx: 1.0, held_usdt, day_pnl: day_pnl(a, now, off) }, reduces)
}

/// The engine's risk guard, which every perp order passes (`place_logged`, and the algos before they
/// start): Err with the reason when the order breaks a limit; it is then never sent.
fn risk_gate(a: &mut Account, ex: Exchange, req: &OrderReq, ref_px: f64) -> Result<(), String> {
    let lim = a.limits;
    let (c, r) = risk_ctx(a, ex, req, ref_px, now_ms(), crate::local_offset_ms());
    depth::risk::check(req, r, &c, &lim)
}

/// Risk limits for a routed order before it is shown or sent: the price band per leg against its
/// venue's own touch, the order and position limits for the legs together (one order, however split).
pub(crate) fn check_plan(a: &mut Account, legs: &[depth::route::Leg]) -> Result<(), String> {
    let (lim, now, off) = (a.limits, now_ms(), crate::local_offset_ms());
    let band = depth::risk::Limits { band_bps: lim.band_bps, ..Default::default() };
    let (mut usdt, mut qty, mut red) = (0.0, 0.0, 0.0);
    for l in legs {
        let (c, r) = risk_ctx(a, l.ex, &l.req, l.ref_px, now, off);
        depth::risk::check(&l.req, r, &depth::risk::Ctx { fx: l.fx, ..c }, &band).map_err(|e| format!("{:?}: {e}", l.ex))?;
        (usdt, qty, red) = (usdt + l.est_px * l.fx * l.req.qty, qty + l.req.qty, red + r.min(l.req.qty));
    }
    let Some(l0) = legs.first().filter(|_| qty > 0.0) else { return Ok(()) };
    let (c, _) = risk_ctx(a, l0.ex, &l0.req, 0.0, now, off);
    let whole = OrderReq { qty, kind: trade::Kind::Market, ..l0.req.clone() };
    depth::risk::check(&whole, red, &depth::risk::Ctx { mark: Some(usdt / qty), fx: 1.0, ..c }, &depth::risk::Limits { band_bps: 0.0, ..lim })
}

/// The venue's own perp mid for `symbol` while it is the base on screen (`base`) and its book is
/// fresh; 0 otherwise.
fn venue_mid(agg: &Arc<Mutex<Agg>>, base: &str, ex: Exchange, symbol: &str) -> f64 {
    if symbol != trade::symbol(base) { return 0.0; }
    let a = agg.lock().unwrap();
    a.venues.get(&(ex, Market::Perp)).filter(|v| now_ms() - v.fresh < 5_000).and_then(|v| v.mid()).unwrap_or(0.0)
}

/// The venue's best bid and ask of `symbol` when it is the base on screen and its book is fresh.
fn venue_bbo(agg: &Arc<Mutex<Agg>>, base: &str, ex: Exchange, symbol: &str, spot: bool) -> Option<(f64, f64)> {
    if symbol != trade::symbol(base) { return None; }
    let a = agg.lock().unwrap();
    let v = a.venues.get(&(ex, if spot { Market::Spot } else { Market::Perp })).filter(|v| now_ms() - v.fresh < 5_000)?;
    Some((v.book.best_bid()?.0, v.book.best_ask()?.0))
}

/// Why a post-only order moved to `price` by cancel + place could be lost, None when it is safe: the new order
/// would take (a buy at or over the ask, a sell at or under the bid) and be refused after the old one was
/// cancelled. Without a fresh book there is no telling, so that is refused too.
fn post_only_cross(side: depth::Side, price: f64, bbo: Option<(f64, f64)>) -> Option<String> {
    let Some((bid, ask)) = bbo else { return Some("no fresh book for it here (open its chart): a post-only price that would take is refused after the cancel".into()) };
    match side {
        depth::Side::Buy if price >= ask => Some(format!("{price} reaches the ask {ask}: the post-only order would be refused after the cancel")),
        depth::Side::Sell if price <= bid => Some(format!("{price} reaches the bid {bid}: the post-only order would be refused after the cancel")),
        _ => None,
    }
}

/// Place one order with the account's keys, cached rules and position mode; every order carries a
/// client id (so an unanswered one can be found), the outcome lands in the order log and on its
/// routed leg, and the round trip is tracked.
/// `demo`: the mode the order was made in; one made in demo never goes out real, nor the reverse.
async fn place_logged(account: &Arc<Mutex<Account>>, ex: Exchange, req: &OrderReq, ref_px: f64, demo: bool) -> Sent {
    let mut req = req.clone();
    let cid = req.client_id.get_or_insert_with(new_cid).clone();
    let req = &req;
    let what = format!("{ex:?} {} {} {} {} {}", req.symbol, if req.close { "close" } else { "open" }, if req.pos == depth::Side::Buy { "long" } else { "short" }, req.qty, req.kind.label());
    let fail = |msg: String| { let mut a = account.lock().unwrap(); a.note(format!("FAIL {what}: {msg}"), false); a.set_leg(&cid, &LegState::Failed(msg)); Sent::Failed };
    // never sent past a risk limit (a separate statement: the guard's lock ends before the note's)
    let gate = risk_gate(&mut account.lock().unwrap(), ex, req, ref_px);
    if let Err(e) = gate { return fail(format!("risk limit: {e}")); }
    let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return fail("no API key".into()) };
    if k.demo != demo { return fail("demo mode changed, order not sent".into()); }
    let key = (ex, req.symbol.clone());
    let cached = account.lock().unwrap().rules.get(&key).copied();
    let rules = match cached { Some(r) => Ok(r), None => trade::rules(ex, &req.symbol).await };
    let cached_mode = account.lock().unwrap().modes.get(&key).copied().flatten();
    let mode = match cached_mode { Some(m) => Ok(m), None => trade::mode(ex, &k, &req.symbol).await };
    // a failed rules / mode read sent nothing: a plain failure, whatever kind of error it was
    let (r, m) = match (rules, mode) { (Ok(r), Ok(m)) => (r, m), (Err(e), _) | (_, Err(e)) => return fail(format!("{e:#}")) };
    {
        let mut a = account.lock().unwrap();
        a.rules.insert(key.clone(), r);
        a.modes.insert(key, Some(m));
    }
    let t0 = std::time::Instant::now();
    let res = trade::place(ex, &k, req, &r, ref_px, m).await;
    let rtt = t0.elapsed().as_secs_f64() * 1e3;
    match res {
        Ok(id) => {
            let mut a = account.lock().unwrap();
            let r = a.order_rtt.entry(ex).or_insert(rtt);
            *r += (rtt - *r) * 0.3;
            a.note(format!("OK {what} id {id} ({rtt:.0} ms)"), true);
            a.set_leg(&cid, &LegState::Ok(id.clone()));
            Sent::Ok(id)
        }
        Err(e) if trade::is_unknown_outcome(&e) => {
            {
                let mut a = account.lock().unwrap();
                a.note(format!("UNKNOWN {what}: no answer read ({e:#}); it may be live: looking it up by client id {cid} in 10 s, it is never sent again"), false);
                a.set_leg(&cid, &LegState::Unknown);
                a.unknown.push((ex, cid.clone()));
            }
            let (account, symbol) = (account.clone(), req.symbol.clone());
            tokio::spawn(async move { look_up(&account, ex, symbol, cid).await });
            Sent::Unknown
        }
        Err(e) => fail(format!("{e:#}")),
    }
}

/// Set / replace whole-position TP and/or SL, or add one partial level; the result lands in the order log.
#[allow(clippy::too_many_arguments)]
async fn set_tpsl_logged(account: &Arc<Mutex<Account>>, ex: Exchange, symbol: String, pos: depth::Side, tp: Option<f64>, sl: Option<f64>, partial: Option<f64>, trigger: trade::tpsl::Trigger) {
    let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
    let cached = account.lock().unwrap().modes.get(&(ex, symbol.clone())).copied().flatten();
    let mode = match cached { Some(m) => Ok(m), None => trade::mode(ex, &k, &symbol).await };
    let res = match mode {
        Err(e) => Err(e),
        Ok(m) => match partial {
            None => trade::tpsl::set_position_tpsl(ex, &k, &symbol, pos, m, tp, sl, trigger).await.map(|_| String::new()),
            Some(q) => {
                let (take, px) = match (tp, sl) { (Some(p), _) => (true, p), (_, Some(p)) => (false, p), _ => (true, 0.0) };
                trade::tpsl::add_partial(ex, &k, &symbol, pos, m, take, px, q, trigger).await
            }
        },
    };
    let what = format!("{ex:?} {symbol} {} TP {} SL {}{}", if pos == depth::Side::Buy { "long" } else { "short" },
        tp.map(|x| x.to_string()).unwrap_or("-".into()), sl.map(|x| x.to_string()).unwrap_or("-".into()), partial.map(|q| format!(" size {q}")).unwrap_or_default());
    let mut a = account.lock().unwrap();
    match res { Ok(_) => a.note(format!("OK TP/SL {what}"), true), Err(e) => a.note(format!("FAIL TP/SL {what}: {e:#}"), false) }
}

/// Funding-since-open of one position: the last result (None until fetched, or on venues that do not
/// report it), the size it was fetched at, when it was fetched and when it is due again (local ms).
#[derive(Clone, Debug)]
pub struct FundingSlot { pub val: Option<trade::FundingPaid>, qty: f64, at: i64, due: i64 }

/// Positions whose funding-since-open is due: never fetched, size changed (at most once per 60 s), or
/// ~20 s after a settlement. Marks them fetched now and drops the slots of closed positions.
/// Each comes with the open time an earlier fetch found for it (kept while the position lives).
fn funding_due(a: &mut Account, fund: &HashMap<(Exchange, String), VenueFunding>, now: i64) -> Vec<(Keys, Position, Option<i64>)> {
    let live: std::collections::HashSet<_> = a.positions.iter().map(|p| (p.ex, p.symbol.clone(), p.side)).collect();
    a.funding_paid.retain(|k, _| live.contains(k));
    let mut out = vec![];
    for p in a.positions.iter().filter(|p| p.qty > 0.0) {
        let Some(k) = a.keys.get(&p.ex) else { continue };
        let key = (p.ex, p.symbol.clone(), p.side);
        let old = a.funding_paid.get(&key);
        if old.is_some_and(|s| now < s.due && (s.qty == p.qty || now - s.at < 60_000)) { continue; }
        let slot = FundingSlot { val: old.and_then(|s| s.val), qty: p.qty, at: now, due: next_settle(fund.get(&(p.ex, p.symbol.clone())), now) + 20_000 };
        let known = slot.val.as_ref().filter(|v| !v.lower && v.since > 0).map(|v| v.since);
        a.funding_paid.insert(key, slot);
        out.push((k.clone(), p.clone(), known));
    }
    out
}

/// Next funding settlement after `now`: the listed time rolled forward by the interval when stale;
/// venues without a listed rate assume the common 00/08/16 UTC schedule.
fn next_settle(f: Option<&VenueFunding>, now: i64) -> i64 {
    let (next, iv) = f.map_or((0, 8 * 3_600_000), |f| (f.next_ms, ((f.interval_h * 3_600_000.0) as i64).max(3_600_000)));
    if next > now { next } else { now + iv - (now - next).rem_euclid(iv) }
}

/// Funding of one venue's perp: rate per settlement, settlement interval (hours), next settlement (ms).
#[derive(Clone, Copy, Debug, Default)]
pub struct VenueFunding { pub rate: f64, pub interval_h: f64, pub next_ms: i64 }

impl Stats {
    /// Median push latency over the last 200 trades/BBOs (robust to stale replays and outliers).
    pub fn latency(&self, ex: Exchange) -> Option<f64> {
        let q = self.lat_samples.get(&ex)?;
        if q.len() < 5 { return None; }
        let mut v: Vec<f64> = q.iter().copied().collect();
        v.sort_by(f64::total_cmp);
        Some(v[v.len() / 2])
    }
}

#[derive(Default)]
pub struct Stats {
    pub total: u64,
    /// (messages, last message local ms) per venue
    pub venue: HashMap<(Exchange, Market), (u64, i64)>,
    pub hist_pending: usize,
    pub hist_total: usize,
    pub hist_errors: Vec<String>,
    pub usdt: Option<f64>,
    /// venues still loading per chart timeframe (minutes)
    pub tf_pending: HashMap<u32, usize>,
    /// scroll-back pages in flight per chart timeframe (minutes)
    pub older_pending: HashMap<u32, usize>,
    /// messages waiting in the pump queue (should stay near 0)
    pub backlog: usize,
    /// last exchange-timestamp -> local receive delays per venue, ms (trades and BBOs only:
    /// polled REST series carry no push latency); read with `latency()`
    pub lat_samples: HashMap<Exchange, VecDeque<f64>>,
    /// resident memory of this process, MB (sampled every 5s)
    pub rss_mb: Option<u64>,
    /// messages a full queue dropped since start (`depth::drops_total`)
    pub dropped: u64,
}

pub struct Engine {
    pub agg: Arc<Mutex<Agg>>,
    pub stats: Arc<Mutex<Stats>>,
    pub base: String,
    rt: Option<tokio::runtime::Runtime>,
    tx: Option<Tx>,
    started: Vec<Market>,
    tfs: Vec<u32>,
    /// live connector tasks per venue, so one venue can be switched off or on alone
    venue_tasks: HashMap<Exchange, Vec<tokio::task::JoinHandle<()>>>,
    /// relay mode's connection (state Off in direct mode); kept across base switches
    pub relay: Arc<Mutex<depth::relay::Status>>,
    /// relay mode's sessions on their own runtime, so a base switch re-points them (the watch) instead of
    /// reconnecting; keyed by the (server, venues) they were started for
    relay_rt: Option<tokio::runtime::Runtime>,
    relay_target: Option<((depth::relay::Config, Vec<Exchange>), tokio::sync::watch::Sender<depth::relay::Target>)>,
    /// Auto mode: each venue's source and why (`depth::source::Router::states`, once a second)
    pub sources: Arc<Mutex<Vec<depth::source::State>>>,
    /// symbol universe for the picker, by 24h quote volume (kept across base switches)
    pub tickers: Arc<Mutex<Vec<Ticker>>>,
    /// (venue, "BTCUSDT") -> funding, for every listed perp (positions in symbols not on screen)
    pub funding: Arc<Mutex<HashMap<(Exchange, String), VenueFunding>>>,
    /// alternative.me crypto Fear & Greed (0 fear .. 100 greed, daily) and its label
    pub fng: Arc<Mutex<Option<(f64, String)>>>,
    /// Polymarket price-market odds of the current base, fetched while `wants_poly` (a chart overlay is on)
    pub poly: Arc<Mutex<Vec<depth::poly::Odds>>>,
    pub wants_poly: Arc<std::sync::atomic::AtomicBool>,
    /// detected signals for the current base (quant::detect every 5 s, per-kind cooldown)
    pub signals: Arc<Mutex<depth::quant::Feed>>,
    /// private trading state (kept across base switches)
    pub account: Arc<Mutex<Account>>,
    /// set by the insurance panel: option chains are needed
    pub wants_options: std::sync::atomic::AtomicBool,
    /// set by the L3 view: start the exact order feeds (Lighter's order snapshots are REST polls,
    /// so they run only once someone looks)
    pub wants_l3: std::sync::atomic::AtomicBool,
    l3_started: bool,
    /// Hyperliquid's L3 feed in use (public l2Book, or Flowscan when `l3_flowscan`), on `l3_rt`: it outlives base
    /// switches and swaps its subscription on the open socket when its target (base, this engine's Tx) changes
    hl_l3: Option<(bool, tokio::task::JoinHandle<()>, tokio::sync::watch::Sender<(String, Tx)>)>,
    l3_rt: Option<tokio::runtime::Runtime>,
    pub l3_flowscan: bool,
    /// venues switched off in the status bar: never connected (applied on `start`)
    pub off: std::collections::HashSet<Exchange>,
    /// private account streams live on their own runtime so base switches don't drop them
    acct_rt: Option<tokio::runtime::Runtime>,
    /// private-stream sender and running stream per venue (replaced when keys change)
    acct_tx: Option<tokio::sync::mpsc::UnboundedSender<(Exchange, trade::AccEvent)>>,
    streams: HashMap<Exchange, tokio::task::JoinHandle<()>>,
    /// result of the last "test connection" per venue: (ok, message)
    pub key_tests: Arc<Mutex<HashMap<Exchange, (bool, String)>>>,
    /// price alerts on symbols not on screen: one venue's spot stream per base, on its own runtime
    watch_rt: Option<tokio::runtime::Runtime>,
    watching: HashMap<String, Vec<tokio::task::JoinHandle<()>>>,
    /// last trade price per watched base (USDT)
    pub watched: Arc<Mutex<HashMap<String, f64>>>,
    /// Binance margin borrow APR from the user's key: asset -> (APR, read at ms); kept across base switches
    borrow: Arc<Mutex<HashMap<String, (f64, i64)>>>,
    /// scroll-back pages asked for: (venue, market, timeframe, oldest bar when asked)
    older_done: Arc<Mutex<std::collections::HashSet<(Exchange, Market, u32, i64)>>>,
    /// the Keychain's keys; `Account::keys` holds the active set (`active`)
    pub real_keys: HashMap<Exchange, Keys>,
    /// the Keychain's withdrawal keys (`trade::Role::Withdraw`), read off the UI thread at start (one `security`
    /// call per item)
    pub wd_keys: Arc<Mutex<HashMap<Exchange, Keys>>>,
    /// the Hunter scanner: its output for the page, its samples, its own runtime while on (Settings >
    /// General), and the picker's own Binance mini-ticker stream while it is off
    pub hunt: Arc<Mutex<Hunt>>,
    scan: Arc<Mutex<Scan>>,
    hunter_rt: Option<tokio::runtime::Runtime>,
    mini: Option<tokio::task::JoinHandle<()>>,
}

/// The market data of a chart cell showing another symbol than the active one (`Engine::cell_feed`), one
/// market (spot or perp), on its own runtime: dropping it closes every connection. Relay mode (Relay or Auto with a
/// server): one relay session for every venue's market and the history the main base gets (`cached_history`), so the
/// cell has the aggregate, heatmap and walls. Direct: Binance's trades (and mark or best bid / ask) only
/// (`binance::spawn_trades`) with its REST history: no book, so no heatmap, walls or other venues. Scroll-back pages
/// through the engine's own code (`older_pages`).
pub struct CellFeed {
    pub base: String,
    pub market: Market,
    pub agg: Arc<Mutex<Agg>>,
    pub relay: bool,
    /// relay mode without a credential in the Keychain fell back to the direct feed
    pub direct: Arc<std::sync::atomic::AtomicBool>,
    pub venues: Vec<Exchange>,
    stats: Arc<Mutex<Stats>>,
    tfs: Vec<u32>,
    older_done: Arc<Mutex<std::collections::HashSet<(Exchange, Market, u32, i64)>>>,
    rt: Option<tokio::runtime::Runtime>,
}

impl Drop for CellFeed { fn drop(&mut self) { if let Some(rt) = self.rt.take() { rt.shutdown_background() } } }

/// Whether a cell feed started now goes through the relay (the engine's own rule: Relay or Auto with a server set).
pub fn cell_relay() -> bool { depth::source::mode() != depth::source::Mode::Direct && depth::relay::config().is_some() }

impl CellFeed {
    /// What the cell says about its data (None: the full aggregate); `a` is this feed's `agg`, locked by the caller.
    /// A market whose history has loaded and that has no bar at all is not listed (on Binance, in direct mode).
    pub fn caption(&self, a: &Agg) -> Option<&'static str> {
        let direct = !self.relay || self.direct.load(std::sync::atomic::Ordering::Relaxed);
        let empty = self.stats.lock().unwrap().hist_pending == 0 && a.series.get(&(None, self.market)).is_none_or(|s| s.bars.is_empty());
        Some(match (direct, empty, self.market) {
            (false, false, _) => return None,
            (false, true, Market::Spot) => "No spot market",
            (false, true, _) => "No perp market",
            (true, true, Market::Spot) => "No Binance spot market (direct mode)",
            (true, true, _) => "No Binance perp market (direct mode)",
            (true, false, Market::Spot) => "Binance spot only (direct mode)",
            (true, false, _) => "Binance perp only (direct mode)",
        })
    }

    /// Scroll-back for this cell, the engine's way (`Engine::ensure_older`).
    pub fn ensure_older(&self, tf: u32, ctx: &eframe::egui::Context) {
        let Some(rt) = self.rt.as_ref() else { return };
        let sub = Sub { market: self.market, base: self.base.clone(), quote: "USDT".into() };
        let venues = self.venues.iter().map(|e| (*e, self.market, sub.clone())).collect();
        older_pages(rt, &self.agg, &self.stats, &self.older_done, venues, tf, ctx);
    }

    /// Native `tf`-minute history the first time the cell shows that interval (`Engine::ensure_tf`).
    pub fn ensure_tf(&mut self, tf: u32, ctx: &eframe::egui::Context) {
        if tf <= 1 || self.tfs.contains(&tf) { return }
        let Some(rt) = self.rt.as_ref() else { return };
        self.tfs.push(tf);
        self.stats.lock().unwrap().tf_pending.insert(tf, self.venues.len());
        for &e in &self.venues {
            let (agg, stats, ctx, sub, m) = (self.agg.clone(), self.stats.clone(), ctx.clone(), Sub { market: self.market, base: self.base.clone(), quote: "USDT".into() }, self.market);
            rt.spawn(async move {
                let h = cached_history(e, &sub, tf, &stats, Some((agg.clone(), ctx.clone())), true).await;
                let mut a = agg.lock().unwrap();
                a.load_history_tf(e, m, tf, &h);
                let mut s = stats.lock().unwrap();
                let p = s.tf_pending.entry(tf).or_default();
                *p = p.saturating_sub(1);
                if *p == 0 { a.finish_history_tf(tf) }
                ctx.request_repaint();
            });
        }
    }
}

/// The Hunter scanner's output (kept across base switches; empty while it is off).
#[derive(Default)]
pub struct Hunt {
    /// one row per coin, rebuilt every 5 s; `ver` bumps with each, `at` = when (local ms)
    pub rows: Arc<Vec<Row>>,
    pub ver: u64,
    pub at: i64,
    /// the page's alert rules; fired alerts (local ms, coin, text), newest last
    pub alerts: depth::hunter::Alerts,
    pub log: VecDeque<(i64, String, String)>,
    /// per venue: last data (local ms) and the last request's error
    pub venue: HashMap<Exchange, (i64, Option<String>)>,
    /// the coins on the page's top rows: those first in line for the hourly history, and the ones that get Binance's OI history (`hunt_binance`)
    pub want: Vec<String>,
    /// Settings > General: alerts also as system notifications (off by default); the engine never calls `sys::notify` otherwise
    pub notify: bool,
}

/// The keys `ex` trades with: demo keys on every tradable venue in demo mode, else the real ones.
fn active_keys(demo: bool, real: &HashMap<Exchange, Keys>, ex: Exchange) -> Option<Keys> {
    if demo { trade::TRADABLE.contains(&ex).then(Keys::demo) } else { real.get(&ex).cloned() }
}

impl Engine {
    pub fn new() -> Self {
        let real_keys: HashMap<Exchange, Keys> = trade::KEY_VENUES.into_iter().filter_map(|ex| Some((ex, trade::keychain(ex)?))).collect();
        let wd_keys: Arc<Mutex<HashMap<Exchange, Keys>>> = Arc::default();
        { let w = wd_keys.clone(); std::thread::spawn(move || {
            let got: HashMap<Exchange, Keys> = trade::WITHDRAW_VENUES.into_iter().filter_map(|ex| Some((ex, trade::keychain_as(ex, trade::Role::Withdraw)?))).collect();
            w.lock().unwrap().extend(got);
        }); }
        Engine { agg: Default::default(), stats: Default::default(), base: String::new(), rt: None, tx: None, started: vec![], tfs: vec![], venue_tasks: HashMap::new(), relay: Default::default(), relay_rt: None, relay_target: None, sources: Default::default(), tickers: Default::default(), funding: Default::default(), fng: Default::default(), poly: Default::default(), wants_poly: Default::default(), signals: Default::default(), account: {
            let mut a = Account::default();
            a.keys = trade::KEY_VENUES.into_iter().filter_map(|ex| Some((ex, active_keys(depth::demo::on(), &real_keys, ex)?))).collect();
            Arc::new(Mutex::new(a))
        }, wants_options: Default::default(), wants_l3: Default::default(), l3_started: false, hl_l3: None, l3_rt: None, l3_flowscan: false, off: Default::default(), acct_rt: None, acct_tx: None, streams: HashMap::new(), key_tests: Default::default(), watch_rt: None, watching: HashMap::new(), watched: Default::default(), borrow: Default::default(), older_done: Default::default(), real_keys, wd_keys,
            hunt: Default::default(), scan: Default::default(), hunter_rt: None, mini: None }
    }

    /// (Re)subscribe everything for `base`: spot + perp live and history, USDT/USD, heatmap sampling.
    pub fn start(&mut self, base: &str, ctx: &eframe::egui::Context) {
        depth::server_hist::warm_up();
        if let Some(rt) = self.rt.take() { rt.shutdown_background(); }
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("tokio runtime");
        self.base = base.to_uppercase();
        self.agg = Arc::new(Mutex::new(Agg::default()));
        self.agg.lock().unwrap().load_opt_hist(&self.base);
        // fresh per base: a fetch still in flight for the old base writes into the old one
        self.poly = Default::default();
        depth::demo::set_market(self.agg.clone(), &self.base, self.watched.clone());
        self.stats = Arc::new(Mutex::new(Stats { hist_pending: self.venues().len() * HISTORY_MARKETS.len(), hist_total: self.venues().len() * HISTORY_MARKETS.len(), ..Default::default() }));
        self.started = vec![];
        self.tfs = vec![];
        self.older_done.lock().unwrap().clear();
        self.venue_tasks.clear();
        self.sources = Default::default();
        self.l3_started = false;
        let _guard = rt.enter();

        // pump: apply messages in batches under one lock
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Msg>(depth::TX_CAP);
        self.signals = Arc::new(Mutex::new(Default::default()));
        let (agg, stats, feed) = (self.agg.clone(), self.stats.clone(), self.signals.clone());
        let diag = std::env::var("T1_DIAG").is_ok();
        // the open interest of this base is recorded (5-minute buckets, written every 30 s off this task)
        let oi_sym = depth::db::oi_symbol(&self.sub(Market::Perp));
        rt.spawn(async move {
            let mut buf = Vec::with_capacity(4096);
            let (mut rec, mut rec_at) = (depth::db::OiRec::default(), now_ms());
            let mut last_diag = now_ms();
            let mut lag_detail: HashMap<(Exchange, Market, &'static str), (f64, u64)> = HashMap::new();
            while rx.recv_many(&mut buf, 4096).await > 0 {
                {
                    let mut a = agg.lock().unwrap();
                    for m in &buf {
                        // margin streams duplicate spot books; only their borrow rates are new
                        if m.market == Market::Margin && !matches!(m.ev, Event::BorrowRate { .. }) { continue; }
                        // relay mode: a signal the server's fitted rules fired for this base, into the same feed; every
                        // relay session (one per venue) repeats it, and a 1 ms cooldown drops the copies (same kind and ts)
                        if let Event::Signal { kind, severity, dir, title, detail } = &m.ev {
                            feed.lock().unwrap().offer(depth::quant::Signal { ts: m.ts, kind: depth::quant::intern(kind), severity: *severity, dir: *dir, title: title.clone(), detail: detail.clone() }, 1);
                            continue;
                        }
                        a.on(m);
                        if let (Market::Perp, Event::OpenInterest { oi, oi_usd }) = (m.market, &m.ev) {
                            rec.note(m.ex, m.recv, *oi, oi_usd.or_else(|| Some(a.venues.get(&(m.ex, m.market))?.price()? * oi)));
                        }
                    }
                }
                // after the Agg lock: the demo account copies the venue books it needs itself
                if depth::demo::on() { depth::demo::on_batch(&buf); }
                let now = now_ms();
                if now - rec_at >= 30_000 {
                    rec_at = now;
                    let rows = rec.take();
                    if !rows.is_empty() { let sym = oi_sym.clone(); tokio::task::spawn_blocking(move || depth::db::oi_put(&sym, &rows)); }
                }
                let mut s = stats.lock().unwrap();
                s.total += buf.len() as u64;
                s.backlog = rx.len();
                s.dropped = depth::drops_total();
                if diag && now - last_diag >= 5_000 {
                    eprintln!("[diag] total {} backlog {}", s.total, s.backlog);
                    for ((e, mk, k), (sum, n)) in &lag_detail { if *n > 0 && sum / *n as f64 > 1000.0 { eprintln!("[lag] {e:?} {mk:?} {k} avg {:.0}ms over {n}", sum / *n as f64); } }
                    lag_detail.clear();
                    last_diag = now;
                }
                for m in buf.iter().filter(|m| !m.ev.per_base()) {
                    let e = s.venue.entry((m.ex, m.market)).or_default();
                    e.0 += 1;
                    e.1 = now;
                    if diag && m.ts != m.recv { let d = lag_detail.entry((m.ex, m.market, m.ev.kind())).or_default(); d.0 += (m.recv - m.ts) as f64; d.1 += 1; }
                    if matches!(m.ev, Event::Trade { .. } | Event::Bbo { .. }) && m.ts != m.recv && m.market != Market::Option {
                        let q = s.lat_samples.entry(m.ex).or_default();
                        // venue ts -> handled here, not -> m.recv: a relayed message's recv is the server's, which would hide
                        // the server -> this machine leg
                        q.push_back((now - m.ts).max(0) as f64);
                        if q.len() > 200 { q.pop_front(); }
                    }
                }
                buf.clear();
            }
        });

        // history first (queued live updates replay after each venue loads)
        {
            let mut a = self.agg.lock().unwrap();
            for ex in self.venues() { for m in HISTORY_MARKETS { a.expect_history(ex, m); } }
        }
        for ex in self.venues() {
            for market in HISTORY_MARKETS {
                let (agg, stats, ctx, sub) = (self.agg.clone(), self.stats.clone(), ctx.clone(), self.sub(market));
                rt.spawn(async move {
                    let h = cached_history(ex, &sub, 1, &stats, Some((agg.clone(), ctx.clone())), false).await;
                    let mut a = agg.lock().unwrap();
                    a.load_history(ex, market, &h);
                    // today's recorded flow that arrived after the history stopped waiting but before these bars were
                    // seeded found no bars to fill (the OFI pane stayed empty from midnight); fill them now
                    if let Some(h) = depth::server_hist::today_now(&sub.base).and_then(|t| t.venues.get(&(ex, market)).cloned()) { a.fold_flow(ex, market, &h); a.fold_today(ex, market, &h); }
                    let mut s = stats.lock().unwrap();
                    s.hist_pending -= 1;
                    if s.hist_pending == 0 { a.finish_history(); }
                    ctx.request_repaint();
                });
            }
        }

        // a server's history (the user's own or the public endpoint): its base-days behind the Iv / Skew panes
        // and the signal feed
        if depth::server_hist::on() {
            let (agg, feed, base, ctx) = (self.agg.clone(), self.signals.clone(), self.base.clone(), ctx.clone());
            rt.spawn(async move {
                // the heatmap minutes since 45 min ago straight from the relay's store: the last minutes before this start
                // are in no today file yet (refetched below as the server rebuilds them); each minute is added once
                {
                    let (agg, base, ctx) = (agg.clone(), base.clone(), ctx.clone());
                    tokio::spawn(async move {
                        let (Some(cfg), Some(cred)) = (depth::relay::config(), depth::relay::credential()) else { return };
                        match depth::relay::replay_heat(&cfg, &cred, &base, &[Market::Spot, Market::Perp], &[], now_ms() - 45 * 60_000).await {
                            Ok(ms) => {
                                let mut a = agg.lock().unwrap();
                                for m in &ms { a.on(m); }
                                drop(a);
                                depth::sys::append_log("history.log", &format!("{} {base} heat replay: {} minutes\n", now_ms(), ms.len()));
                                ctx.request_repaint();
                            }
                            Err(e) => depth::sys::append_log("history.log", &format!("{} {base} heat replay: {e:#}\n", now_ms())),
                        }
                    });
                }
                // today's recorded series so far, whenever they arrive: never in a chart's way. Fetched again
                // every 5 minutes for half an hour: the server rebuilds today's files every few minutes, so the minutes
                // between its last build and this start (no file yet, no live sample either: a hole in the heatmap and
                // footprint, 2026-11-11) arrive with a later copy; `add_recorded` adds each minute once.
                {
                    let (agg, base, ctx) = (agg.clone(), base.clone(), ctx.clone());
                    // the public endpoint's copy is every venue's files (up to 17 MB): one more, late enough to cover the start
                    let (rounds, gap) = if depth::relay::config().is_some() { (7, 300) } else { (2, 1200) };
                    tokio::spawn(async move {
                        for round in 0..rounds {
                            if round > 0 { tokio::time::sleep(Duration::from_secs(gap)).await; }
                            let Some(t) = depth::server_hist::today(&base).await else { continue };
                            let mut a = agg.lock().unwrap();
                            let mut changed = false;
                            for ((ex, m), h) in &t.venues { a.add_recorded(*ex, *m, h); changed |= a.fold_today(*ex, *m, h); }
                            if changed { a.finish_history(); }
                            drop(a);
                            ctx.request_repaint();
                        }
                    });
                }
                let Some(r) = depth::server_hist::base(&base).await else { return };
                agg.lock().unwrap().add_opt_hist(r.opt.iter().copied());
                let mut f = feed.lock().unwrap();
                for s in r.signals() { f.offer(s, 1); }
                ctx.request_repaint();
            });
        }

        match (depth::source::mode(), depth::relay::config()) {
            (depth::source::Mode::Relay, Some(cfg)) => self.spawn_relay(cfg, &tx, ctx),
            (depth::source::Mode::Auto, Some(cfg)) => { self.drop_relay(); self.spawn_auto(cfg, &tx) }
            _ => { self.drop_relay(); for market in HISTORY_MARKETS { self.spawn_market(market, &tx); } }
        }

        // USDT/USD for cross-venue USD views, from Kraken and Coinbase books
        let (fx_tx, mut fx_rx) = tokio::sync::mpsc::channel::<Msg>(depth::TX_CAP);
        // the venues switched on only: with both off USDT counts as 1 USD
        for e in [Exchange::Kraken, Exchange::Coinbase].into_iter().filter(|e| !self.off.contains(e)) {
            ex::spawn(e, &Sub { market: Market::Spot, base: "USDT".into(), quote: "USD".into() }, fx_tx.clone());
        }
        let (agg, stats) = (self.agg.clone(), self.stats.clone());
        rt.spawn(async move {
            let mut mids: HashMap<Exchange, f64> = HashMap::new();
            while let Some(m) = fx_rx.recv().await {
                if let Event::Bbo { bid, ask, .. } = m.ev {
                    if bid <= 0.0 || ask <= 0.0 { continue; }
                    mids.insert(m.ex, (bid + ask) / 2.0);
                    let mut v: Vec<f64> = mids.values().copied().collect();
                    v.sort_by(f64::total_cmp);
                    let r = v[v.len() / 2];
                    agg.lock().unwrap().set_fx("USDT", r);
                    stats.lock().unwrap().usdt = Some(r);
                }
            }
        });

        let stats_m = self.stats.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tick.tick().await;
                let mb = tokio::task::spawn_blocking(depth::sys::rss_mb).await.ok().flatten();
                stats_m.lock().unwrap().rss_mb = mb;
            }
        });

        // signals: one detection pass every 5 s over complete 1m bars of the aggregated series
        let (agg_s, feed, base_s) = (self.agg.clone(), self.signals.clone(), self.base.clone());
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            // algo detections already reported (key -> last seen): each algo once while it runs, again after 30 min quiet
            let mut algos_seen: HashMap<String, i64> = HashMap::new();
            loop {
                tick.tick().await;
                let now = depth::now_ms();
                let algos = {
                    let mut a = agg_s.lock().unwrap();
                    let vols: Vec<f64> = a.series.get(&(None, Market::Perp)).map(|s| s.bars.iter().rev().take(120).map(|b| b.vol * b.c).collect()).unwrap_or_default();
                    let vol_1m = depth::quant::robust(&vols).map_or(0.0, |x| x.0);
                    let found = depth::algoscan::significant(&a.scan, now, vol_1m, |e, m| a.usdt(e, m),
                        |e, m, bid, px| a.venues.get(&(e, m)).is_some_and(|v| v.book.qty_at(bid, px) > 0.0));
                    let s = depth::algoscan::signals(&found, now, vol_1m, |e, m| a.usdt(e, m));
                    a.scan.remember(now, found);
                    s
                };
                algos_seen.retain(|_, t| now - *t < 30 * 60_000);
                let algos: Vec<_> = algos.into_iter().filter(|(k, _)| algos_seen.insert(k.clone(), now).is_none()).map(|(_, s)| s).collect();
                let found = {
                    let a = agg_s.lock().unwrap();
                    let bars = |m: Market| a.series.get(&(None, m)).map(|s| s.bars.iter().cloned().collect::<Vec<_>>()).unwrap_or_default();
                    let (perp, spot) = (bars(Market::Perp), bars(Market::Spot));
                    let trades: Vec<(i64, f64, bool)> = a.trades.iter().filter(|t| t.market == Market::Perp)
                        .map(|t| (t.ts, t.px * t.qty * a.usdt(t.ex, t.market), t.side == depth::Side::Buy)).collect();
                    let index = a.mid(Market::Perp);
                    let dislocation: Vec<(String, f64)> = a.venues.iter().filter(|((_, m), v)| *m == Market::Perp && a.live(v, *m))
                        .filter_map(|((e, m), v)| {
                            // measured against the venue's own normal premium (USD vs USDT perps sit a few bp apart
                            // all day), and only when that move is far outside its usual noise
                            let now_bp = (v.mid()? * a.usdt(*e, *m) / index? - 1.0) * 1e4;
                            let hist: Vec<f64> = a.premium_bps(*e, *m).iter().rev().take(60).map(|x| x.1).collect();
                            let (med, sd) = depth::quant::robust(&hist)?;
                            ((now_bp - med).abs() >= 5.0 * sd.max(1.0)).then(|| (format!("{e:?}"), now_bp - med))
                        }).collect();
                    let input = depth::quant::Input {
                        perp: depth::quant::complete(&perp, now), spot: depth::quant::complete(&spot, now),
                        trades: &trades, dislocation: &dislocation, base: &base_s,
                    };
                    depth::quant::detect(&input, now)
                };
                let mut f = feed.lock().unwrap();
                for sg in found { f.offer(sg, 600_000); }
                // already deduplicated per algo above
                for sg in algos { f.offer(sg, 0); }
            }
        });

        let tickers = self.tickers.clone();
        let funding = self.funding.clone();
        let relay = self.relay.clone();
        // the last list from disk first (the picker is usable at once), then refreshed every minute
        let cache = depth::sys::cache_dir().map(|d| d.join("tickers.json"));
        if let Some(t) = cache.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Vec<Ticker>>(&b).ok()) {
            let mut g = self.tickers.lock().unwrap();
            if g.is_empty() { *g = t; }
        }
        // ponytail: the venues switched off when the engine started; a toggle in direct mode reaches the list at the next
        // engine start (base switch)
        let off = self.off.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tick.tick().await;
                // P3 too: a once-a-minute snapshot, never ahead of a chart; the core server's rows for its venues
                let server = relay.lock().unwrap().tickers.clone();
                // nothing to show yet: a venue whose requests are held back (rate limited) must not hold back the others
                let limit = if tickers.lock().unwrap().is_empty() { Duration::from_secs(8) } else { Duration::MAX };
                let (t, f) = depth::ws::with_prio(depth::ws::Prio::P3, all_tickers(&server, &off, limit)).await;
                if !t.is_empty() {
                    if let (Some(p), Ok(j)) = (&cache, serde_json::to_vec(&t)) { let _ = std::fs::write(p, j); }
                    *tickers.lock().unwrap() = t;
                }
                if depth::demo::on() { depth::demo::funding_update(&f.iter().map(|((e, s), v)| (*e, s.clone(), v.rate / v.interval_h.max(1.0), v.next_ms)).collect::<Vec<_>>()); }
                if !f.is_empty() { funding.lock().unwrap().extend(f); }
            }
        });

        // market-wide daily Fear & Greed, the absolute anchor next to the intraday panic index
        let fng = self.fng.clone();
        rt.spawn(depth::ws::poll("fear & greed".into(), Duration::from_secs(3600), move || {
            let fng = fng.clone();
            async move {
                let v = depth::ws::get_json("https://api.alternative.me/fng/?limit=1").await?;
                let d = &v["data"][0];
                if let Some(x) = d["value"].as_str().and_then(|x| x.parse().ok()) {
                    *fng.lock().unwrap() = Some((x, d["value_classification"].as_str().unwrap_or_default().to_string()));
                }
                Ok(())
            }
        }));

        // Polymarket odds: only while an overlay shows them, every 2 minutes (two ~1 MB searches)
        let (poly, wants, base_p) = (self.poly.clone(), self.wants_poly.clone(), self.base.clone());
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            let mut last: Option<std::time::Instant> = None;
            loop {
                tick.tick().await;
                if !wants.load(std::sync::atomic::Ordering::Relaxed) || last.is_some_and(|t| t.elapsed() < Duration::from_secs(120)) { continue; }
                last = Some(std::time::Instant::now());
                match depth::poly::fetch(&base_p).await {
                    Ok(v) => *poly.lock().unwrap() = v,
                    Err(e) => eprintln!("[polymarket] {e:#}"),
                }
            }
        });

        // live last / 24h change between REST refreshes (the Hunter's Binance stream does this while it runs)
        if self.hunter_rt.is_none() { self.mini = Some(rt.spawn(picker_mini(self.tickers.clone()))); }

        let agg = self.agg.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop { tick.tick().await; agg.lock().unwrap().sample_heatmap(now_ms()); }
        });

        // the running L3 feed follows the new base on its socket (none for a base Hyperliquid does not list)
        if self.hl_l3.is_some() {
            if depth::ex::venue_sub(Exchange::Hyperliquid, &self.sub(Market::Perp)).is_some() { self.l3_target(&tx) } else { self.stop_hl_l3() }
        }
        self.tx = Some(tx);
        self.rt = Some(rt);
    }

    fn l3_target(&self, tx: &Tx) {
        let Some((_, _, w)) = &self.hl_l3 else { return };
        let base = self.base.clone();
        w.send_if_modified(|t| if t.0 != base || !t.1.same_channel(tx) { *t = (base, tx.clone()); true } else { false });
    }

    fn stop_hl_l3(&mut self) { if let Some((_, h, _)) = self.hl_l3.take() { h.abort(); } }

    /// Keeps a live price for each base in `bases` (alerts on symbols not on screen): the first
    /// enabled of Binance / Bybit / OKX spot, trades only. Spot, because perp connectors also poll
    /// open interest over REST every few seconds per symbol.
    /// ponytail: spot last price (a few bp from the perp / composite), and a perp-only coin gets no
    /// price; a venue-native mini-ticker subscription would cover both.
    pub fn watch(&mut self, bases: &[String]) {
        self.watching.retain(|b, hs| {
            let keep = bases.contains(b);
            if !keep { for h in hs.iter() { h.abort(); } }
            keep
        });
        self.watched.lock().unwrap().retain(|b, _| bases.contains(b));
        let Some(ex) = [Exchange::Binance, Exchange::Bybit, Exchange::Okx].into_iter().find(|e| !self.off.contains(e)) else { return };
        let new: Vec<String> = bases.iter().filter(|b| !self.watching.contains_key(*b)).cloned().collect();
        for b in &new {
            let rt = self.watch_rt.get_or_insert_with(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("watch runtime"));
            let _g = rt.enter();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Msg>(depth::TX_CAP);
            let mut hs = ex::spawn(ex, &Sub { market: Market::Spot, base: b.clone(), quote: "USDT".into() }, tx);
            let (px, base) = (self.watched.clone(), b.clone());
            hs.push(rt.spawn(async move {
                while let Some(m) = rx.recv().await {
                    if let Event::Trade { px: p, .. } = m.ev { if p > 0.0 { px.lock().unwrap().insert(base.clone(), p); } }
                }
            }));
            self.watching.insert(b.clone(), hs);
        }
    }

    pub fn venues(&self) -> Vec<Exchange> { Exchange::ALL.into_iter().filter(|e| !self.off.contains(e)).collect() }

    /// The Hunter scanner (Settings > General) on its own runtime, so base switches never restart it and
    /// it keeps scanning and alerting whatever is on screen. Off: its connections close, its samples go.
    pub fn set_hunter(&mut self, on: bool, ctx: &eframe::egui::Context) {
        if on == self.hunter_rt.is_some() { return; }
        if !on {
            if let Some(rt) = self.hunter_rt.take() { rt.shutdown_background(); }
            *self.scan.lock().unwrap() = Default::default();
            let mut h = self.hunt.lock().unwrap();
            (h.rows, h.at) = (Default::default(), 0);
            h.ver += 1;
            h.venue.clear();
            drop(h);
            if let Some(rt) = &self.rt { self.mini = Some(rt.spawn(picker_mini(self.tickers.clone()))); }
            return;
        }
        if let Some(m) = self.mini.take() { m.abort(); }
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("hunter").enable_all().build().expect("hunter runtime");
        spawn_hunter(&rt, &self.off, self.scan.clone(), self.hunt.clone(), self.tickers.clone(), self.funding.clone(), self.relay.clone(), ctx.clone());
        self.hunter_rt = Some(rt);
    }

    pub fn hunter_on(&self) -> bool { self.hunter_rt.is_some() }

    /// The scanner's connections again (proxy change, a venue switched in the status bar); its samples stay.
    pub fn restart_hunter(&mut self, ctx: &eframe::egui::Context) {
        if let Some(rt) = self.hunter_rt.take() { rt.shutdown_background(); self.set_hunter(true, ctx); }
    }

    /// Private account state for venues with keys: pushed over each venue's private stream.
    /// REST takes a snapshot whenever a stream (re)connects, refetches balances (at most every 3s)
    /// when a push says they changed without totals, and reconciles everything every 5 minutes.
    pub fn start_account(&mut self, ctx: &eframe::egui::Context) {
        let keys: Vec<(Exchange, Keys)> = self.account.lock().unwrap().keys.iter().map(|(e, k)| (*e, k.clone())).collect();
        if self.acct_rt.is_some() { return; }
        // the runtime exists even without keys: keys can be added from Settings at any time
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("account runtime");
        let (tx, mut rx) = unbounded_channel::<(Exchange, trade::AccEvent)>();
        for (ex, k) in &keys {
            check_perms(&rt, &self.account, *ex, k.clone());
            self.streams.insert(*ex, rt.spawn(trade::stream(*ex, k.clone(), tx.clone())));
        }
        self.acct_tx = Some(tx.clone());
        let (account, funding, ctx) = (self.account.clone(), self.funding.clone(), ctx.clone());
        rt.spawn(async move {
            let mut buf = Vec::with_capacity(1024);
            let mut dirty: std::collections::HashSet<Exchange> = Default::default();
            // spot orders / balances changed (Bybit order.spot push): one REST refetch per 3s at most
            let mut spot_dirty: std::collections::HashSet<Exchange> = Default::default();
            let mut last_spot: HashMap<Exchange, std::time::Instant> = HashMap::new();
            // Binance position pushes carry no liquidation price: positions are refetched after a push,
            // at most every 3s, so the venue's own figure replaces the old one
            let mut pos_dirty: std::collections::HashSet<Exchange> = Default::default();
            let mut last_pos: HashMap<Exchange, std::time::Instant> = HashMap::new();
            let mut last_bal: HashMap<Exchange, std::time::Instant> = HashMap::new();
            let mut bal_tick = tokio::time::interval(Duration::from_secs(1));
            let mut reconcile = tokio::time::interval(Duration::from_secs(300));
            reconcile.tick().await; // the first snapshot comes from each stream's Resync
            loop {
                tokio::select! {
                    n = rx.recv_many(&mut buf, 1024) => {
                        if n == 0 { break; }
                        let mut changed = false;
                        let mut resync = vec![];
                        let mut top_ups = vec![];
                        let mut waits = vec![];
                        {
                            let mut a = account.lock().unwrap();
                            for (ex, ev) in buf.drain(..) {
                                match ev {
                                    trade::AccEvent::Resync => { a.resync_ms.insert(ex, now_ms()); resync.push(ex); }
                                    trade::AccEvent::SpotDirty => { spot_dirty.insert(ex); }
                                    trade::AccEvent::BalanceDirty => {
                                        dirty.insert(ex);
                                        // equity moved (fill, funding, transfer): cross liquidation prices with it
                                        if ex == Exchange::Binance { pos_dirty.insert(ex); }
                                    }
                                    ev => {
                                        if let trade::AccEvent::Position { p, .. } = &ev { if wants_liq_refetch(ex, p) { pos_dirty.insert(ex); } }
                                        let wallet = matches!(ev, trade::AccEvent::Wallet(_));
                                        waits.extend(wait_touch(&mut a, ex, &ev, now_ms()));
                                        found_by_push(&mut a, ex, &ev);
                                        changed |= apply(&mut a, ex, ev);
                                        // run after the lock is released: spawn_top_up locks the account itself
                                        if wallet { if let Some(need) = auto_due(&mut a, ex) { top_ups.push((ex, need)); } }
                                    }
                                }
                            }
                            waits.extend(settle(&mut a, now_ms()));
                        }
                        run_wait(&account, waits, &ctx);
                        for ex in resync { let (acc, ctx) = (account.clone(), ctx.clone()); tokio::spawn(async move { snapshot(&acc, ex, &ctx).await }); }
                        for (ex, need) in top_ups { spawn_top_up(&account, ex, need, &ctx); }
                        if changed { ctx.request_repaint(); }
                    }
                    _ = bal_tick.tick() => {
                        let waits = settle(&mut account.lock().unwrap(), now_ms());
                        run_wait(&account, waits, &ctx);
                        // funding since open: in-memory check each tick, a REST fetch only when `funding_due` says so
                        let due = { let mut a = account.lock().unwrap(); let f = funding.lock().unwrap(); funding_due(&mut a, &f, now_ms()) };
                        for (k, p, known) in due {
                            let (acc, ctx) = (account.clone(), ctx.clone());
                            tokio::spawn(async move {
                                let r = trade::funding_paid(p.ex, &k, &p, known).await;
                                if let Err(e) = &r { depth::sys::append_log("trade.log", &format!("{:?} {} funding paid: {e:#}\n", p.ex, p.symbol)); }
                                let mut a = acc.lock().unwrap();
                                let Some(s) = a.funding_paid.get_mut(&(p.ex, p.symbol.clone(), p.side)) else { return };
                                match r { Ok(v) => s.val = v, Err(_) => s.due = s.due.min(now_ms() + 300_000) }
                                ctx.request_repaint();
                            });
                        }
                        let due: Vec<Exchange> = pos_dirty.iter().copied().filter(|e| last_pos.get(e).is_none_or(|t| t.elapsed() >= Duration::from_secs(3))).collect();
                        for ex in due {
                            pos_dirty.remove(&ex);
                            last_pos.insert(ex, std::time::Instant::now());
                            let (acc, ctx) = (account.clone(), ctx.clone());
                            tokio::spawn(async move {
                                let Some(k) = acc.lock().unwrap().keys.get(&ex).cloned() else { return };
                                if let Ok(p) = trade::positions(ex, &k).await {
                                    let mut a = acc.lock().unwrap();
                                    if same_keys(&a, ex, &k) { replace_positions(&mut a, ex, p); }
                                    ctx.request_repaint();
                                }
                            });
                        }
                        let due: Vec<Exchange> = spot_dirty.iter().copied().filter(|e| last_spot.get(e).is_none_or(|t| t.elapsed() >= Duration::from_secs(3))).collect();
                        for ex in due {
                            spot_dirty.remove(&ex);
                            last_spot.insert(ex, std::time::Instant::now());
                            let (acc, ctx) = (account.clone(), ctx.clone());
                            tokio::spawn(async move { refresh_spot(&acc, ex).await; ctx.request_repaint(); });
                        }
                        let due: Vec<Exchange> = dirty.iter().copied().filter(|e| last_bal.get(e).is_none_or(|t| t.elapsed() >= Duration::from_secs(3))).collect();
                        for ex in due {
                            dirty.remove(&ex);
                            last_bal.insert(ex, std::time::Instant::now());
                            let (acc, ctx) = (account.clone(), ctx.clone());
                            tokio::spawn(async move {
                                let Some(k) = acc.lock().unwrap().keys.get(&ex).cloned() else { return };
                                if let Ok(b) = trade::balance(ex, &k).await {
                                    let need = { let mut a = acc.lock().unwrap(); if !same_keys(&a, ex, &k) { return; } a.balances.insert(ex, b); auto_due(&mut a, ex) };
                                    if let Some(need) = need { spawn_top_up(&acc, ex, need, &ctx); }
                                    ctx.request_repaint();
                                }
                            });
                        }
                    }
                    _ = reconcile.tick() => {
                        let venues: Vec<Exchange> = account.lock().unwrap().keys.keys().copied().collect();
                        for ex in venues { let (acc, ctx) = (account.clone(), ctx.clone()); tokio::spawn(async move { snapshot(&acc, ex, &ctx).await }); }
                    }
                }
            }
        });
        self.acct_rt = Some(rt);
    }

    fn sub(&self, market: Market) -> Sub { Sub { market, base: self.base.clone(), quote: "USDT".into() } }

    fn spawn_market(&mut self, market: Market, tx: &Tx) {
        if self.started.contains(&market) { return; }
        self.started.push(market);
        for e in self.venues() {
            let hs = ex::spawn(e, &self.sub(market), tx.clone());
            self.venue_tasks.entry(e).or_default().extend(hs);
        }
        if market == Market::Margin { self.spawn_borrow(tx); }
    }

    /// Relay mode: one session per venue streams spot + perp of the enabled venues the server has; the ones it lacks,
    /// and every one after a failure, run direct on this engine (the status bar says which). The sessions live on
    /// their own runtime and outlive `start`: a base switch under the same server and venues sends them the new
    /// `Target` (base, this engine's Tx and runtime) and they resubscribe on their sockets; a settings change or a
    /// venue toggle starts them afresh. Margin / Option / L3 stay direct (`spawn_market`, `ensure_l3`).
    /// ponytail: no reconnect after a drop mid-session, direct takes over; `ws::run`'s backoff when that annoys
    fn spawn_relay(&mut self, cfg: depth::relay::Config, tx: &Tx, ctx: &eframe::egui::Context) {
        self.started.extend(HISTORY_MARKETS);
        let target = depth::relay::Target { base: self.base.clone(), from_ms: None, tx: tx.clone(), rt: tokio::runtime::Handle::current() };
        let key = (cfg.clone(), self.venues());
        if let Some((k, w)) = &self.relay_target && *k == key && w.send(target.clone()).is_ok() { return; }
        self.drop_relay();
        let (w, rx) = tokio::sync::watch::channel(target);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("relay").enable_all().build().expect("relay runtime");
        let (venues, status, ctx) = (self.venues(), self.relay.clone(), ctx.clone());
        rt.spawn(async move {
            // what the relay does not deliver for a target runs direct, on that target's engine
            let direct = |t: &depth::relay::Target, which: &[(Exchange, Market)]| -> depth::relay::Direct {
                let _g = t.rt.enter();
                which.iter().flat_map(|&(e, m)| ex::spawn(e, &Sub { market: m, base: t.base.clone(), quote: "USDT".into() }, t.tx.clone())
                    .into_iter().map(move |h| (e, m, h))).collect()
            };
            let all: Vec<(Exchange, Market)> = venues.iter().flat_map(|e| HISTORY_MARKETS.map(|m| (*e, m))).collect();
            let r = match tokio::task::spawn_blocking(depth::relay::credential).await.ok().flatten() {
                None => { direct(&*rx.borrow(), &all); Err(anyhow::anyhow!("no relay credential in the Keychain")) }
                Some(cred) => depth::relay::run(&cfg, &cred, &HISTORY_MARKETS, &venues, 0, rx, &status, direct).await,
            };
            if let Err(e) = r {
                eprintln!("[relay] {e:#}; direct mode");
                let mut st = status.lock().unwrap();
                (st.state, st.error) = (depth::relay::State::Failed, Some(format!("{e:#}")));
            }
            ctx.request_repaint();
        });
        self.relay_rt = Some(rt);
        self.relay_target = Some((key, w));
    }

    /// the relay sessions end (their runtime goes with them) and the status reads Off.
    fn drop_relay(&mut self) {
        self.relay_target = None;
        if let Some(rt) = self.relay_rt.take() { rt.shutdown_background(); }
        // reset in place: the picker's and the scanner's tasks hold this Arc across relay restarts
        *self.relay.lock().unwrap() = Default::default();
    }

    /// Auto (`depth::source`): spot + perp of every venue stream direct into the router; a venue it moves to the relay
    /// gets its own relay session (replay from its last direct event), stopped when it moves back. The router alone
    /// feeds `tx`, one source per venue. Margin / Option / L3 stay direct; trading never goes through here.
    /// ponytail: one router task for every venue (a few thousand messages a second); per-venue tasks when it shows up in a profile
    fn spawn_auto(&mut self, cfg: depth::relay::Config, tx: &Tx) {
        use depth::source::{Action, Router};
        let (dtx, mut drx) = tokio::sync::mpsc::channel::<Msg>(depth::TX_CAP);
        for market in HISTORY_MARKETS { self.spawn_market(market, &dtx); }
        let (venues, base, tx, sources, relay) = (self.venues(), self.base.clone(), tx.clone(), self.sources.clone(), self.relay.clone());
        tokio::spawn(async move {
            let cred = tokio::task::spawn_blocking(depth::relay::credential).await.ok().flatten().map(Arc::new);
            if cred.is_none() { relay.lock().unwrap().error = Some("no relay credential in the Keychain: every venue stays direct".into()) }
            let (rtx, mut rrx) = tokio::sync::mpsc::channel::<Msg>(depth::TX_CAP);
            let mut router = Router::new(&venues, now_ms(), Default::default());
            let mut sessions: HashMap<Exchange, (tokio::task::JoinHandle<()>, Arc<Mutex<depth::relay::Status>>)> = HashMap::new();
            let (mut buf, mut out) = (Vec::with_capacity(4096), Vec::with_capacity(4096));
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    n = drx.recv_many(&mut buf, 4096) => {
                        if n == 0 { break }
                        let now = now_ms();
                        for m in buf.drain(..) { router.direct(m, now, &mut out) }
                    }
                    Some(m) = rrx.recv() => router.relay(m, &mut out),
                    _ = tick.tick() => {
                        // live and never restarted: a restarted session missed what happened meanwhile, so direct takes over
                        let up = |e: Exchange| sessions.get(&e).is_some_and(|(h, st)| {
                            let st = st.lock().unwrap();
                            !h.is_finished() && st.state == depth::relay::State::Live && st.error.is_none()
                        });
                        let now = now_ms();
                        for a in router.tick(now, up, &depth::source::geo_refused(now - 60_000), &mut out) {
                            match a {
                                Action::Start { ex, from_ms } => if let Some(c) = cred.clone() {
                                    let (cfg, st) = (cfg.clone(), Arc::new(Mutex::new(depth::relay::Status::default())));
                                    // this engine's session alone: a base switch restarts the engine and it with it
                                    let (sw, rx_t) = tokio::sync::watch::channel(depth::relay::Target { base: base.clone(), from_ms: Some(from_ms), tx: rtx.clone(), rt: tokio::runtime::Handle::current() });
                                    let st2 = st.clone();
                                    let h = tokio::spawn(async move {
                                        let _sw = sw;
                                        let r = depth::relay::run(&cfg, &c, &HISTORY_MARKETS, &[ex], 1, rx_t, &st2, |_, _| vec![]).await;
                                        if let Err(e) = r { eprintln!("[source] {ex:?} relay: {e:#}") }
                                    });
                                    sessions.insert(ex, (h, st));
                                },
                                Action::Stop(ex) => if let Some((h, _)) = sessions.remove(&ex) { h.abort() },
                            }
                        }
                        *sources.lock().unwrap() = router.states();
                    }
                }
                for m in out.drain(..) { if tx.send(m).await.is_err() { return } }
            }
        });
    }

    /// Binance cross-margin borrow APR of the base and USDT at the user's own VIP tier (the public
    /// margin data has none). Runs when Margin starts (first use, base change, Binance switched on):
    /// the cache outlives base switches, so the sapi call (weight 1 per coin) only goes out for a
    /// rate older than an hour, and the cached one is replayed into the fresh Agg. No timer.
    fn spawn_borrow(&self, tx: &Tx) {
        let Some(k) = self.account.lock().unwrap().keys.get(&Exchange::Binance).cloned() else { return };
        if self.off.contains(&Exchange::Binance) { return; }
        let (cache, tx, base) = (self.borrow.clone(), tx.clone(), self.base.clone());
        tokio::spawn(async move {
            let assets = [base.as_str(), "USDT"];
            let stale = stale_borrow(&cache.lock().unwrap(), &assets, now_ms());
            if !stale.is_empty() {
                let list: Vec<&str> = stale.iter().map(String::as_str).collect();
                match trade::spot::borrow_rates(Exchange::Binance, &k, &list).await {
                    Ok(r) => { let now = now_ms(); let mut c = cache.lock().unwrap(); for (a, apr) in r { c.insert(a, (apr, now)); } }
                    Err(e) => depth::sys::append_log("trade.log", &format!("Binance margin borrow rates: {e:#}\n")),
                }
            }
            let rows: Vec<(String, f64)> = { let c = cache.lock().unwrap(); assets.iter().filter_map(|a| c.get(*a).map(|(apr, _)| (a.to_string(), *apr))).collect() };
            let now = now_ms();
            for (asset, apr) in rows {
                let _ = tx.try_send(Msg { ex: Exchange::Binance, market: Market::Margin, symbol: format!("{base}USDT").into(), ts: now, recv: now, ev: Event::BorrowRate { asset, apr }, by: None });
            }
        });
    }

    /// Exact L3 feeds for the current base (Lighter perp), once.
    pub fn ensure_l3(&mut self) {
        let (Some(rt), Some(tx)) = (self.rt.as_ref(), self.tx.clone()) else { return };
        let _guard = rt.enter();
        let sub = self.sub(Market::Perp);
        // Lighter exact (REST order snapshots)
        if !self.l3_started && !self.off.contains(&Exchange::Lighter) {
            self.l3_started = true;
            if let Some(s) = depth::ex::venue_sub(Exchange::Lighter, &sub) {
                let h = depth::ex::lighter::spawn_l3(&s, tx.clone());
                self.venue_tasks.entry(Exchange::Lighter).or_default().push(h);
            }
        }
        // Hyperliquid inferred: Flowscan's fast book when chosen in Settings, else the public l2Book;
        // a changed choice replaces the running feed
        if self.hl_l3.as_ref().is_some_and(|(f, ..)| *f != self.l3_flowscan) { self.stop_hl_l3() }
        if self.hl_l3.is_some() { self.l3_target(&tx); return }
        if let (false, Some(_)) = (self.off.contains(&Exchange::Hyperliquid), depth::ex::venue_sub(Exchange::Hyperliquid, &sub)) {
            let l3 = self.l3_rt.get_or_insert_with(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("l3").enable_all().build().expect("l3 runtime"));
            let _g = l3.enter();
            let (w, rx) = tokio::sync::watch::channel((self.base.clone(), tx));
            let h = if self.l3_flowscan { depth::ex::hyperliquid::spawn_l3_flowscan(rx) } else { depth::ex::hyperliquid::spawn_l3(rx) };
            self.hl_l3 = Some((self.l3_flowscan, h, w));
        }
    }

    /// Switch one venue off (its connections close, its data leaves the cross-venue views) or on
    /// (it connects and loads its own history); every other venue keeps its connections.
    /// True = the caller restarts the engine: in relay mode the server's one request names the venues.
    /// ponytail: a whole restart per toggle in relay mode (history from the cache, the relay re-requested); a second
    /// request for just that venue when toggling gets frequent
    pub fn set_venue(&mut self, e: Exchange, on: bool, ctx: &eframe::egui::Context) -> bool {
        if on == !self.off.contains(&e) { return false; }
        if depth::relay::config().is_some() {
            if on { self.off.remove(&e); } else { self.off.insert(e); }
            self.restart_hunter(ctx);
            return true;
        }
        if !on {
            self.off.insert(e);
            self.restart_hunter(ctx);
            for h in self.venue_tasks.remove(&e).unwrap_or_default() { h.abort(); }
            self.agg.lock().unwrap().drop_venue(e);
            if e == Exchange::Lighter { self.l3_started = false; }
            if e == Exchange::Hyperliquid { self.stop_hl_l3() }
            return false;
        }
        self.off.remove(&e);
        self.restart_hunter(ctx);
        let (Some(rt), Some(tx)) = (self.rt.as_ref(), self.tx.clone()) else { return false };
        let _guard = rt.enter();
        {
            let mut a = self.agg.lock().unwrap();
            for m in HISTORY_MARKETS { a.expect_history(e, m); }
        }
        for market in HISTORY_MARKETS {
            let (agg, stats, ctx, sub) = (self.agg.clone(), self.stats.clone(), ctx.clone(), self.sub(market));
            rt.spawn(async move {
                let h = cached_history(e, &sub, 1, &stats, Some((agg.clone(), ctx.clone())), false).await;
                let mut a = agg.lock().unwrap();
                a.load_history(e, market, &h);
                a.finish_history();
                ctx.request_repaint();
            });
        }
        for &tf in &self.tfs {
            for market in HISTORY_MARKETS {
                let (agg, stats, ctx, sub) = (self.agg.clone(), self.stats.clone(), ctx.clone(), self.sub(market));
                rt.spawn(async move {
                    let h = cached_history(e, &sub, tf, &stats, Some((agg.clone(), ctx.clone())), false).await;
                    let mut a = agg.lock().unwrap();
                    a.load_history_tf(e, market, tf, &h);
                    a.finish_history_tf(tf);
                    ctx.request_repaint();
                });
            }
        }
        for &market in &self.started {
            let hs = ex::spawn(e, &self.sub(market), tx.clone());
            self.venue_tasks.entry(e).or_default().extend(hs);
        }
        if e == Exchange::Binance && self.started.contains(&Market::Margin) { self.spawn_borrow(&tx); }
        false
    }

    /// Fetch native `tf`-minute history for every venue the first time a timeframe is shown.
    pub fn ensure_tf(&mut self, tf: u32, ctx: &eframe::egui::Context) {
        if tf <= 1 || self.tfs.contains(&tf) { return; }
        let Some(rt) = self.rt.as_ref() else { return };
        self.tfs.push(tf);
        self.stats.lock().unwrap().tf_pending.insert(tf, self.venues().len() * HISTORY_MARKETS.len());
        for ex in self.venues() {
            for market in HISTORY_MARKETS {
                let (agg, stats, ctx, sub) = (self.agg.clone(), self.stats.clone(), ctx.clone(), self.sub(market));
                rt.spawn(async move {
                    let h = cached_history(ex, &sub, tf, &stats, Some((agg.clone(), ctx.clone())), false).await;
                    let mut a = agg.lock().unwrap();
                    a.load_history_tf(ex, market, tf, &h);
                    let mut s = stats.lock().unwrap();
                    let p = s.tf_pending.entry(tf).or_default();
                    *p = p.saturating_sub(1);
                    if *p == 0 { a.finish_history_tf(tf); }
                    ctx.request_repaint();
                });
            }
        }
    }

    /// Scroll-back: for every venue, fetch the page (`HISTORY_MINUTES` bars: klines, plus OI, funding and
    /// long-short where the venue serves them) of `tf`-minute history before its oldest loaded bar and put
    /// it in front. Each page is asked once per (venue, market, timeframe, oldest bar): an empty answer
    /// leaves the oldest bar where it was, so that venue is never asked again (its retention is reached);
    /// a failed one is asked again on the next scroll to the edge. The 1m series stops at its 7-day
    /// cap, the others at `TF_CAP`. The agg and stats locks may be held by the caller (the chart's
    /// actions run under them), so everything that locks runs on the runtime.
    pub fn ensure_older(&self, tf: u32, ctx: &eframe::egui::Context) {
        let Some(rt) = self.rt.as_ref() else { return };
        let venues: Vec<(Exchange, Market, Sub)> = self.venues().into_iter().flat_map(|e| HISTORY_MARKETS.map(|m| (e, m, self.sub(m)))).collect();
        older_pages(rt, &self.agg, &self.stats, &self.older_done, venues, tf, ctx);
    }

    /// The feed of a chart cell that shows another symbol than the active one, in `market` (see `CellFeed`).
    pub fn cell_feed(&self, base: &str, market: Market, ctx: &eframe::egui::Context) -> CellFeed {
        let relay = cell_relay();
        let venues = if relay { self.venues() } else { vec![Exchange::Binance] };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("cell").enable_all().build().expect("cell runtime");
        let base = base.to_uppercase();
        let mut f = CellFeed { base: base.clone(), market, agg: Default::default(), relay, direct: Default::default(), venues, stats: Default::default(), tfs: vec![], older_done: Default::default(), rt: None };
        let sub = Sub { market, base: base.clone(), quote: "USDT".into() };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Msg>(depth::TX_CAP);
        let agg = f.agg.clone();
        rt.spawn(async move {
            let mut buf = Vec::with_capacity(4096);
            while rx.recv_many(&mut buf, 4096).await > 0 {
                let mut a = agg.lock().unwrap();
                // the server's signals belong to the active base's feed
                for m in buf.drain(..) { if !matches!(m.ev, Event::Signal { .. }) { a.on(&m) } }
            }
        });
        f.stats.lock().unwrap().hist_pending = f.venues.len();
        { let mut a = f.agg.lock().unwrap(); for e in &f.venues { a.expect_history(*e, market) } }
        for &e in &f.venues {
            let (agg, stats, ctx, sub) = (f.agg.clone(), f.stats.clone(), ctx.clone(), sub.clone());
            rt.spawn(async move {
                let h = cached_history(e, &sub, 1, &stats, Some((agg.clone(), ctx.clone())), true).await;
                let mut a = agg.lock().unwrap();
                a.load_history(e, market, &h);
                let mut s = stats.lock().unwrap();
                s.hist_pending -= 1;
                if s.hist_pending == 0 { a.finish_history() }
                ctx.request_repaint();
            });
        }
        let binance = move |tx: Tx| { if let Some(s) = ex::venue_sub(Exchange::Binance, &sub) { ex::binance::spawn_trades(&s, tx); } };
        match depth::relay::config().filter(|_| relay) {
            // one relay session for every venue's market: no venue socket from this machine; what the server lacks stays out
            Some(cfg) => {
                let (venues, direct, h) = (f.venues.clone(), f.direct.clone(), rt.handle().clone());
                rt.spawn(async move {
                    let (w, target) = tokio::sync::watch::channel(depth::relay::Target { base, from_ms: None, tx: tx.clone(), rt: h });
                    let Some(cred) = tokio::task::spawn_blocking(depth::relay::credential).await.ok().flatten() else {
                        direct.store(true, std::sync::atomic::Ordering::Relaxed);
                        return binance(tx);
                    };
                    let st = Arc::new(Mutex::new(depth::relay::Status::default()));
                    if let Err(e) = depth::relay::run(&cfg, &cred, &[market], &venues, 1, target, &st, |_, _| vec![]).await { eprintln!("[cell {}] relay: {e:#}", w.borrow().base) }
                });
                let agg = f.agg.clone();
                rt.spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_secs(1));
                    loop { tick.tick().await; agg.lock().unwrap().sample_heatmap(now_ms()); }
                });
            }
            None => { let _g = rt.enter(); binance(tx) }
        }
        f.rt = Some(rt);
        f
    }

    /// Place an order (rules fetched once per symbol and cached); the result lands in the account log.
    /// On the account runtime: an order in flight survives a switch of the base.
    pub fn submit(&self, ex: Exchange, req: OrderReq, ref_px: f64, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx, demo) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone(), depth::demo::on()) else { return };
        rt.spawn(async move {
            let sent = place_logged(&account, ex, &req, ref_px, demo).await;
            // a TP/SL waiting on this order: its venue id, nothing to wait for, or (unknown) the lookup's answer
            let mut a = account.lock().unwrap();
            if let Some(i) = a.tpsl_wait.iter().position(|w| w.ex == ex && Some(&w.client_id) == req.client_id.as_ref()) {
                match sent {
                    Sent::Ok(id) => { a.tpsl_wait[i].order_id.get_or_insert(id); }
                    Sent::Failed => { a.tpsl_wait.remove(i); a.note(format!("NOTE {ex:?} {}: TP/SL dropped, its order was not placed", req.symbol), false); }
                    Sent::Unknown => {}
                }
            }
            ctx.request_repaint();
        });
    }

    /// The kill switch: stop every client TWAP, scaled ladder, sequential order and waiting TP/SL, then
    /// on every keyed venue at once (`kill_venue`) cancel its orders, TP/SL and venue-run TWAPs and close
    /// every position it reports: `capped` (the planner's slippage-capped closes of the symbol on
    /// screen) first and their rest at market, every other position at market. Options are never
    /// touched: each option venue's report ends with what it left (`kill_opts_line`). Every step is in the
    /// report and the order log, a notification says when it is over; running it again repeats it.
    pub fn kill(&self, capped: Vec<(Exchange, OrderReq, f64)>, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let now = now_ms();
        let (venues, twaps) = {
            let mut a = self.account.lock().unwrap();
            a.kill_gen += 1;
            let mut twaps = vec![];
            for j in a.algos.iter_mut().filter(|j| !j.cancelled && j.status != "done" && (j.venue_id.is_none() || j.end_ms > now)) {
                j.cancelled = true;
                j.status = "cancelling".into();
                if let Some(v) = &j.venue_id { twaps.push((j.ex, j.id, j.symbol.clone(), v.clone())); }
            }
            let waits = std::mem::take(&mut a.tpsl_wait).len();
            if waits > 0 { a.note(format!("KILL {waits} waiting TP/SL dropped"), true); }
            let venues: Vec<(Exchange, Keys)> = a.keys.iter().map(|(e, k)| (*e, k.clone())).collect();
            a.kill = Some(KillReport { started_ms: now, venues: venues.iter().map(|v| (v.0, vec![], false)).collect() });
            (venues, twaps)
        };
        let (account, ctx) = (self.account.clone(), ctx.clone());
        rt.spawn(async move {
            let mut hs = vec![];
            for (ex, k) in venues {
                let tw = twaps.iter().filter(|t| t.0 == ex).map(|t| (t.1, t.2.clone(), t.3.clone())).collect();
                let cap = capped.iter().filter(|c| c.0 == ex).map(|c| (c.1.clone(), c.2)).collect();
                let (account, ctx) = (account.clone(), ctx.clone());
                hs.push(tokio::spawn(async move {
                    // Deribit trades options only: no perp step there
                    if trade::TRADABLE.contains(&ex) { kill_venue(&account, ex, &k, tw, cap).await; }
                    let opts = kill_opts_line(&account.lock().unwrap(), ex);
                    if let Some((msg, ok)) = opts { kill_line(&account, ex, msg, ok); }
                    if let Some(v) = account.lock().unwrap().kill.as_mut().and_then(|k| k.venues.iter_mut().find(|v| v.0 == ex)) { v.2 = true; }
                    ctx.request_repaint();
                }));
            }
            for h in hs { let _ = h.await; }
            let (ok, bad) = account.lock().unwrap().kill.as_ref().map_or((0, 0), |r| r.venues.iter().flat_map(|v| &v.1).fold((0, 0), |(o, b), l| if l.1 { (o + 1, b) } else { (o, b + 1) }));
            depth::sys::notify(crate::l("Kill switch"), &crate::lf("%d steps done, %d failed", &[ok.to_string(), bad.to_string()]));
            ctx.request_repaint();
        });
    }

    /// Place `reqs` on `ex` one after another in one task: each only once the one before was
    /// accepted, so a refused close never leaves the open after it on its own.
    pub fn submit_seq(&self, ex: Exchange, reqs: Vec<OrderReq>, ref_px: f64, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx, demo) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone(), depth::demo::on()) else { return };
        let kill0 = account.lock().unwrap().kill_gen;
        rt.spawn(async move {
            let n = reqs.len();
            for (i, req) in reqs.iter().enumerate() {
                if account.lock().unwrap().kill_gen != kill0 { account.lock().unwrap().note(format!("NOTE {ex:?} {}: kill switch, {} of {n} orders not sent", req.symbol, n - i), false); break; }
                // an unanswered one stops it too: the next must not go out while it may be live or not
                if !matches!(place_logged(&account, ex, req, ref_px, demo).await, Sent::Ok(_)) {
                    if i + 1 < n { account.lock().unwrap().note(format!("NOTE {ex:?} {}: stopped after {i} of {n} orders, the rest was not sent", req.symbol), false); }
                    break;
                }
            }
            ctx.request_repaint();
        });
    }

    /// Price a protection buy on the venue's ask side (REST book + rules), into `Account::opt_plan`.
    pub fn plan_option(&self, ex: Exchange, symbol: String, qty: f64, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        account.lock().unwrap().opt_plan = None;
        rt.spawn(async move {
            let r = trade::option_plan(ex, &symbol, qty).await.map_err(|e| format!("{e:#}"));
            account.lock().unwrap().opt_plan = Some(((ex, symbol), r));
            ctx.request_repaint();
        });
    }

    /// Send a priced protection buy (limit IOC); the result lands in the account log.
    pub fn buy_option(&self, p: trade::OptBuy, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&p.ex).cloned() else { return };
            let res = trade::buy_option(&k, &p).await;
            let what = format!("{:?} {} buy {} limit {} {} IOC", p.ex, p.symbol, p.qty, p.limit, trade::option_quote(p.ex, &p.symbol));
            let unknown = note_opt(&mut account.lock().unwrap(), &what, res);
            ctx.request_repaint();
            // the IOC may have filled: the held options once more, so the buy is not repeated blind
            if unknown {
                tokio::time::sleep(Duration::from_secs(2)).await;
                refresh_opts(&account, p.ex).await;
                ctx.request_repaint();
            }
        });
    }

    /// Spot buy / sell on `ex` (limit or market, base units), on the account runtime; the result goes
    /// to the account log, then spot orders and balances are refetched (Binance has no spot push here).
    #[allow(clippy::too_many_arguments)]
    pub fn spot_submit(&self, ex: Exchange, symbol: String, side: depth::Side, kind: trade::Kind, qty: f64, ref_px: f64, margin: Option<trade::spot::Effect>, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
            let key = (ex, format!("spot:{symbol}"));
            let cached = account.lock().unwrap().rules.get(&key).copied();
            let rules = match cached { Some(r) => Ok(r), None => trade::spot::rules(ex, &symbol).await };
            let res = match rules {
                Ok(r) => { account.lock().unwrap().rules.insert(key, r); trade::spot::place(ex, &k, &symbol, side, kind, qty, &r, ref_px, margin).await }
                Err(e) => Err(e),
            };
            let what = format!("{ex:?} {} {} {symbol} {qty} {}", if margin.is_some() { "margin" } else { "spot" }, if side == depth::Side::Buy { "buy" } else { "sell" }, kind.label());
            { let mut a = account.lock().unwrap(); match res { Ok(id) => a.note(format!("OK {what} id {id}"), true), Err(e) => a.note(format!("FAIL {what}: {e:#}"), false) } }
            ctx.request_repaint();
            // a market order has filled by now; a limit shows as resting
            for wait in [500, 2_500] {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                refresh_spot(&account, ex).await;
                ctx.request_repaint();
            }
        });
    }

    /// Fetch spot orders and balances for `ex` now (the spot panel's first look at a venue).
    pub fn spot_refresh(&self, ex: Exchange, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move { refresh_spot(&account, ex).await; ctx.request_repaint(); });
    }

    /// Cancel a spot order, or a Binance cross-margin order when `margin`.
    pub fn spot_cancel(&self, o: &trade::OpenOrder, margin: bool, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx, o) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone(), o.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&o.ex).cloned() else { return };
            let res = trade::spot::cancel(o.ex, &k, &o.symbol, &o.id, margin).await;
            { let mut a = account.lock().unwrap(); match res { Ok(()) => a.note(format!("OK {:?} spot cancel {} {}", o.ex, o.symbol, o.id), true), Err(e) => a.note(format!("FAIL {:?} spot cancel {} {}: {e:#}", o.ex, o.symbol, o.id), false) } }
            refresh_spot(&account, o.ex).await;
            ctx.request_repaint();
        });
    }

    /// One option limit order (rules fetched once per symbol); option orders and positions are
    /// refetched after it.
    #[allow(clippy::too_many_arguments)]
    pub fn opt_submit(&self, ex: Exchange, symbol: String, side: depth::Side, qty: f64, price: f64, tif: trade::Tif, reduce_only: bool, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
            let key = (ex, format!("opt:{symbol}"));
            let cached = account.lock().unwrap().rules.get(&key).copied();
            let rules = match cached { Some(r) => Ok(r), None => trade::option_rules(ex, &symbol).await };
            let res = match rules {
                Ok(r) => { account.lock().unwrap().rules.insert(key, r); trade::option_order(&k, ex, &symbol, side, qty, price, tif, reduce_only, &r).await }
                Err(e) => Err(e),
            };
            let what = format!("{ex:?} option {} {symbol} {qty} @ {price} {} {tif:?}{}", if side == depth::Side::Buy { "buy" } else { "sell" }, trade::option_quote(ex, &symbol), if reduce_only { " reduce-only" } else { "" });
            note_opt(&mut account.lock().unwrap(), &what, res);
            ctx.request_repaint();
            for wait in [500, 2_500] {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                refresh_opts(&account, ex).await;
                ctx.request_repaint();
            }
        });
    }

    pub fn opt_cancel(&self, o: &trade::OpenOrder, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx, o) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone(), o.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&o.ex).cloned() else { return };
            let res = trade::option_cancel(o.ex, &k, &o.symbol, &o.id).await;
            { let mut a = account.lock().unwrap(); match res { Ok(()) => a.note(format!("OK {:?} option cancel {} {}", o.ex, o.symbol, o.id), true), Err(e) => a.note(format!("FAIL {:?} option cancel {} {}: {e:#}", o.ex, o.symbol, o.id), false) } }
            refresh_opts(&account, o.ex).await;
            ctx.request_repaint();
        });
    }

    /// Fetch option orders and positions for `ex` now (the option ticket's first look at a venue).
    pub fn opt_refresh(&self, ex: Exchange, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move { refresh_opts(&account, ex).await; ctx.request_repaint(); });
    }

    /// Scaled (ladder) order: `n` limit orders from `from` to `to`, sizes tilted by `skew`.
    pub fn submit_scaled(&self, ex: Exchange, base: OrderReq, from: f64, to: f64, n: usize, skew: f64, post_only: bool, ctx: &eframe::egui::Context) -> Result<usize, String> {
        let rules = self.account.lock().unwrap().rules.get(&(ex, base.symbol.clone())).copied().ok_or("venue rules not loaded yet: try again in a second")?;
        let legs = depth::algo::scaled(base.qty, from, to, n, skew, rules.tick, rules.step);
        if legs.is_empty() { return Err("nothing to place: check size, prices and count".into()); }
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return Err("not connected".into()) };
        let count = legs.len();
        let tif = if post_only { trade::Tif::PostOnly } else { trade::Tif::Gtc };
        // the ladder as one order against the limits, and every price against the band, before any is sent
        let mid = venue_mid(&self.agg, &self.base, ex, &base.symbol);
        {
            let mut a = account.lock().unwrap();
            risk_gate(&mut a, ex, &OrderReq { kind: trade::Kind::Market, ..base.clone() }, mid)?;
            for (px, q) in &legs { risk_gate(&mut a, ex, &OrderReq { kind: trade::Kind::Limit { price: *px, tif }, qty: *q, client_id: None, ..base.clone() }, mid)?; }
        }
        let kill0 = account.lock().unwrap().kill_gen;
        let demo = depth::demo::on();
        rt.spawn(async move {
            // one after another: venues rate-limit bursts of new orders per second
            for (px, q) in legs {
                if account.lock().unwrap().kill_gen != kill0 { break; }
                let req = OrderReq { kind: trade::Kind::Limit { price: px, tif }, qty: q, client_id: None, ..base.clone() };
                place_logged(&account, ex, &req, if mid > 0.0 { mid } else { px }, demo).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            ctx.request_repaint();
        });
        Ok(count)
    }

    /// TWAP: `total` in `slices` IOC children spread evenly over `minutes`, each priced off the
    /// venue's own best price with at most `max_slip_bps` slippage and never beyond `limit`. A
    /// slice whose price is out of reach, or whose venue book is stale, waits and retries. Runs on
    /// the account runtime (survives pair switches); stops on cancel or when the app quits.
    /// ponytail: children are fire-and-forget IOC; the unfilled part of a child is not re-queued
    /// (fills come back through the order pushes), and jobs do not survive a restart.
    #[allow(clippy::too_many_arguments)]
    pub fn start_twap(&self, ex: Exchange, base: OrderReq, minutes: f64, slices: usize, max_slip_bps: f64, limit: Option<f64>, ctx: &eframe::egui::Context) -> Result<u64, String> {
        if !(minutes > 0.0) || slices == 0 { return Err("duration and slices must be positive".into()); }
        let rules = self.account.lock().unwrap().rules.get(&(ex, base.symbol.clone())).copied().ok_or("venue rules not loaded yet: try again in a second")?;
        let sizes = depth::algo::twap_slices(base.qty, slices, rules.step);
        if sizes.is_empty() || sizes.iter().any(|q| *q < rules.min_qty) { return Err(format!("each slice must be at least {} (try fewer slices)", rules.min_qty)); }
        let (Some(rt), account, agg, ctx) = (self.acct_rt.as_ref(), self.account.clone(), self.agg.clone(), ctx.clone()) else { return Err("not connected".into()) };
        // the whole TWAP as one order against the limits (each slice is checked again when sent)
        risk_gate(&mut account.lock().unwrap(), ex, &base, venue_mid(&agg, &self.base, ex, &base.symbol))?;
        let id = depth::now_ms() as u64;
        let gap = Duration::from_secs_f64(minutes * 60.0 / sizes.len() as f64);
        let buy = base.side() == depth::Side::Buy;
        let demo = depth::demo::on();
        account.lock().unwrap().algos.push(AlgoJob {
            id, ex, symbol: base.symbol.clone(), buy, close: base.close, total: base.qty, sent: 0.0, slices: sizes.len(), done: 0,
            started_ms: depth::now_ms(), end_ms: depth::now_ms() + (minutes * 60_000.0) as i64, status: "running".into(), cancelled: false, venue_id: None,
        });
        rt.spawn(async move {
            let mut i = 0;
            while i < sizes.len() {
                if account.lock().unwrap().algos.iter().any(|j| j.id == id && j.cancelled) { break; }
                // the venue's own book; stale (pair switched away, venue down) means wait
                let bbo = {
                    let a = agg.lock().unwrap();
                    a.venues.get(&(ex, depth::Market::Perp)).filter(|v| depth::now_ms() - v.ts < 5_000)
                        .and_then(|v| match (v.book.best_bid(), v.book.best_ask()) { (Some(b), Some(k)) => Some((b.0, k.0)), _ => v.bbo.map(|[b, _, k, _]| (b, k)) })
                };
                let px = bbo.and_then(|(b, k)| depth::algo::twap_price(buy, b, k, max_slip_bps, limit));
                let Some(px) = px else {
                    set_status(&account, id, if bbo.is_none() { "waiting: no fresh book for this pair (keep it open)" } else { "waiting: price beyond your limit" });
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                };
                set_status(&account, id, "running");
                let req = OrderReq { kind: trade::Kind::Limit { price: px, tif: trade::Tif::Ioc }, qty: sizes[i], client_id: None, ..base.clone() };
                place_logged(&account, ex, &req, bbo.map_or(px, |(b, k)| (b + k) / 2.0), demo).await;
                {
                    let mut a = account.lock().unwrap();
                    if let Some(j) = a.algos.iter_mut().find(|j| j.id == id) { j.done = i + 1; j.sent += sizes[i]; }
                }
                ctx.request_repaint();
                i += 1;
                if i < sizes.len() { tokio::time::sleep(gap).await; }
            }
            let cancelled = account.lock().unwrap().algos.iter().any(|j| j.id == id && j.cancelled);
            set_status(&account, id, if cancelled { "cancelled" } else { "done" });
            ctx.request_repaint();
        });
        Ok(id)
    }

    /// Venue-run TWAP: placed once, then the venue slices it (keeps running with the app closed).
    pub fn start_native_twap(&self, ex: Exchange, base: OrderReq, minutes: u32, limit: Option<f64>, randomize: bool, ref_px: f64, ctx: &eframe::egui::Context) -> Result<u64, String> {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return Err("not connected".into()) };
        risk_gate(&mut account.lock().unwrap(), ex, &base, ref_px)?;
        let id = depth::now_ms() as u64;
        let now = depth::now_ms();
        account.lock().unwrap().algos.push(AlgoJob {
            id, ex, symbol: base.symbol.clone(), buy: base.side() == depth::Side::Buy, close: base.close, total: base.qty, sent: 0.0, slices: 0, done: 0,
            started_ms: now, end_ms: now + minutes as i64 * 60_000, status: "starting".into(), cancelled: false, venue_id: None,
        });
        rt.spawn(async move {
            let k = account.lock().unwrap().keys.get(&ex).cloned();
            let key = (ex, base.symbol.clone());
            let (rules, mode) = { let a = account.lock().unwrap(); (a.rules.get(&key).copied(), a.modes.get(&key).copied().flatten()) };
            let res = match (k, rules) {
                (Some(k), Some(r)) => {
                    let mode = match mode { Some(m) => Ok(m), None => trade::mode(ex, &k, &base.symbol).await };
                    match mode { Ok(m) => trade::place_twap(ex, &k, &base, &r, ref_px, m, minutes, limit, randomize).await, Err(e) => Err(e) }
                }
                _ => Err(anyhow::anyhow!("keys or venue rules not loaded")),
            };
            let what = format!("{ex:?} {} TWAP {} {} over {minutes} min", base.symbol, if base.side() == depth::Side::Buy { "buy" } else { "sell" }, base.qty);
            // cancelled (Cancel, the kill switch) while the start was in flight: stopped on the venue right away
            let stop = {
                let mut a = account.lock().unwrap();
                match res {
                    Ok(vid) => {
                        a.note(format!("OK {what} id {vid}"), true);
                        let mut cancelled = false;
                        if let Some(j) = a.algos.iter_mut().find(|j| j.id == id) {
                            j.venue_id = Some(vid.clone());
                            cancelled = j.cancelled;
                            j.status = if cancelled { "cancelling".into() } else { format!("running on {ex:?}") };
                        }
                        if cancelled { a.keys.get(&ex).cloned().map(|k| (k, vid)) } else { None }
                    }
                    Err(e) => {
                        a.note(format!("FAIL {what}: {e:#}"), false);
                        if let Some(j) = a.algos.iter_mut().find(|j| j.id == id) { j.status = format!("failed: {e:#}"); j.cancelled = true; j.end_ms = depth::now_ms(); }
                        None
                    }
                }
            };
            if let Some((k, vid)) = stop {
                let r = trade::cancel_twap(ex, &k, &base.symbol, &vid).await;
                let mut a = account.lock().unwrap();
                match &r { Ok(()) => a.note(format!("OK {ex:?} {} TWAP {vid} cancelled", base.symbol), true), Err(e) => a.note(format!("FAIL cancel TWAP {vid}: {e:#}"), false) }
                if let Some(j) = a.algos.iter_mut().find(|j| j.id == id) { j.status = match r { Ok(()) => "cancelled".into(), Err(e) => format!("cancel failed: {e:#}") }; j.end_ms = depth::now_ms(); }
            }
            ctx.request_repaint();
        });
        Ok(id)
    }

    /// Read the venue's maximum leverage for `symbol` in the background (leverage sheet).
    pub fn load_max_leverage(&self, ex: Exchange, symbol: String, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
            match trade::max_leverage(ex, &k, &symbol).await {
                Ok(m) => { account.lock().unwrap().max_levs.insert((ex, symbol), m); }
                Err(e) => account.lock().unwrap().note(format!("FAIL {ex:?} {symbol} max leverage: {e:#}"), false),
            }
            ctx.request_repaint();
        });
    }

    /// Set the venue's leverage for `symbol` (user-confirmed), then re-read it.
    pub fn set_leverage(&self, ex: Exchange, symbol: String, lev: u32, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
            let r = trade::set_leverage(ex, &k, &symbol, lev).await;
            let read = trade::leverage(ex, &k, &symbol).await;
            let mut a = account.lock().unwrap();
            match r {
                Ok(()) => a.note(format!("OK {ex:?} {symbol} leverage {lev}x"), true),
                Err(e) => a.note(format!("FAIL {ex:?} {symbol} leverage {lev}x: {e:#}"), false),
            }
            if let Ok(l) = read { a.levs.insert((ex, symbol), l); }
            ctx.request_repaint();
        });
    }

    pub fn cancel_algo(&self, id: u64) {
        let mut a = self.account.lock().unwrap();
        let Some(j) = a.algos.iter_mut().find(|j| j.id == id) else { return };
        j.cancelled = true;
        j.status = "cancelling".into();
        // venue-run: cancel it there too
        if let (Some(vid), Some(rt)) = (j.venue_id.clone(), self.acct_rt.as_ref()) {
            let (ex, symbol, account) = (j.ex, j.symbol.clone(), self.account.clone());
            let Some(k) = a.keys.get(&ex).cloned() else { return };
            rt.spawn(async move {
                let r = trade::cancel_twap(ex, &k, &symbol, &vid).await;
                let mut a = account.lock().unwrap();
                match r {
                    Ok(()) => { a.note(format!("OK {ex:?} {symbol} TWAP {vid} cancelled"), true); if let Some(j) = a.algos.iter_mut().find(|j| j.id == id) { j.status = "cancelled".into(); j.end_ms = depth::now_ms(); } }
                    Err(e) => { a.note(format!("FAIL cancel TWAP {vid}: {e:#}"), false); if let Some(j) = a.algos.iter_mut().find(|j| j.id == id) { j.status = format!("cancel failed: {e:#}"); j.cancelled = false; } }
                }
            });
        }
    }

    /// Look up the account's position mode for (venue, symbol) once.
    pub fn detect_mode(&self, ex: Exchange, symbol: &str) {
        let Some(rt) = self.rt.as_ref() else { return };
        let key = (ex, symbol.to_string());
        let k = {
            let mut a = self.account.lock().unwrap();
            // called every frame by the order panel: one lookup in flight, 30s after a failure
            if a.modes.contains_key(&key) { return; }
            if a.lookup_failed.get(&key).is_some_and(|t| now_ms() - t < 30_000) { return; }
            a.modes.insert(key.clone(), None);
            a.keys.get(&ex).cloned()
        };
        let Some(k) = k else { return };
        let account = self.account.clone();
        rt.spawn(async move {
            let (m, l, r) = tokio::join!(trade::mode(ex, &k, &key.1), trade::leverage(ex, &k, &key.1), trade::rules(ex, &key.1));
            let mut a = account.lock().unwrap();
            if let Ok(l) = l { a.levs.insert(key.clone(), l); }
            if let Ok(r) = r { a.rules.insert(key.clone(), r); }
            match m {
                Ok(m) => { a.modes.insert(key, Some(m)); }
                Err(e) => {
                    a.modes.remove(&key);
                    a.lookup_failed.insert(key, now_ms());
                    a.note(format!("{ex:?} position mode: {e:#}"), false);
                }
            }
        });
    }

    pub fn cancel(&self, o: &OpenOrder, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx, o) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone(), o.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&o.ex).cloned() else { return };
            let res = trade::cancel_order(o.ex, &k, &o).await;
            let ok = res.is_ok();
            account.lock().unwrap().note(match res { Ok(()) => format!("OK cancel {:?} {} {}", o.ex, o.symbol, o.id), Err(e) => format!("FAIL cancel {:?} {}: {e:#}", o.ex, o.id) }, ok);
            ctx.request_repaint();
        });
    }

    /// Read a symbol's trading rules into the cache once (the open orders table asks when a cell is
    /// edited, so the new size is checked before the confirmation). Public data; a cached symbol costs nothing.
    pub fn want_rules(&self, ex: Exchange, symbol: &str, spot: bool) {
        let key = (ex, if spot { format!("spot:{symbol}") } else { symbol.to_string() });
        let (Some(rt), account, symbol) = (self.acct_rt.as_ref(), self.account.clone(), symbol.to_string()) else { return };
        if account.lock().unwrap().rules.contains_key(&key) { return; }
        rt.spawn(async move {
            let r = if spot { trade::spot::rules(ex, &symbol).await } else { trade::rules(ex, &symbol).await };
            if let Ok(r) = r { account.lock().unwrap().rules.insert(key, r); }
        });
    }

    /// Change a resting limit order's price and / or size (`qty` = the new TOTAL size, its filled part
    /// included; a chart drag passes the row's own): in place where the venue amends (`trade::can_amend`:
    /// same id, nothing in between); elsewhere cancelled, then the rest of the new size placed at `price`
    /// only once the cancel succeeded, so a failed cancel never leaves two orders. The change, the new
    /// order of the cancel + place path and (perps) the risk limits are checked before anything is sent.
    /// `spot`: a row of `spot_orders` (Bybit amends it; Binance spot is cancelled and placed again).
    /// ponytail: OKX / Bitget / Gate / Kraken / Hyperliquid have amend endpoints too; wire them once
    /// those venues are verified on a real account. Cancel + place counts the filled part as the row last
    /// showed it: a fill landing between that and the cancel is placed again (read each venue's cancel
    /// answer for its final fill to close that).
    pub fn replace_order(&self, o: &OpenOrder, spot: bool, price: f64, qty: f64, ctx: &eframe::egui::Context) {
        let (Some(rt), account, ctx, o, agg, base) = (self.acct_rt.as_ref(), self.account.clone(), ctx.clone(), o.clone(), self.agg.clone(), self.base.clone()) else { return };
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&o.ex).cloned() else { return };
            let what = format!("{:?} {} {} {}@{} -> {qty}@{price}", o.ex, o.symbol, o.id, o.qty, o.price);
            let note = |msg: String, ok: bool| { account.lock().unwrap().note(msg, ok); ctx.request_repaint(); };
            let fail = |msg: String| note(format!("FAIL amend {what}: {msg}"), false);
            if let Some(why) = trade::not_editable(&o) { return fail(format!("not a GTC or post-only limit order ({why}); cancel it and place a new one")); }
            let key = (o.ex, if spot { format!("spot:{}", o.symbol) } else { o.symbol.clone() });
            let cached = account.lock().unwrap().rules.get(&key).copied();
            let r = match cached { Some(r) => Ok(r), None if spot => trade::spot::rules(o.ex, &o.symbol).await, None => trade::rules(o.ex, &o.symbol).await };
            let r = match r { Ok(r) => { account.lock().unwrap().rules.insert(key.clone(), r); r } Err(e) => return fail(format!("{e:#}")) };
            let (px, q) = match trade::amend_checked(&o, price, qty, &r) { Ok(x) => x, Err(e) => return fail(format!("{e:#}")) };
            let (price, total) = (px.parse().unwrap_or(price), q.parse().unwrap_or(qty));
            let opp = |s: depth::Side| if s == depth::Side::Buy { depth::Side::Sell } else { depth::Side::Buy };
            // what is left of the new size; the position it acts on: its own side when opening, the other one when reducing
            // a post-only row stays post-only (a price that would take is refused by the venue, never filled as taker)
            let tif = if trade::post_only(&o) { trade::Tif::PostOnly } else { trade::Tif::Gtc };
            let req = OrderReq { symbol: o.symbol.clone(), close: o.closes(), kind: trade::Kind::Limit { price, tif }, qty: total - o.filled, client_id: None, attach: None,
                pos: o.pos.unwrap_or(if o.closes() { opp(o.side) } else { o.side }) };
            // the new order against the risk limits too (in the task: the caller may hold the agg lock)
            let mid = if spot { 0.0 } else { venue_mid(&agg, &base, o.ex, &o.symbol) };
            if !spot { let gate = risk_gate(&mut account.lock().unwrap(), o.ex, &req, mid); if let Err(e) = gate { return fail(format!("risk limit: {e}")); } }
            if trade::amends(&o, spot) {
                match trade::amend(o.ex, &k, &o, spot, price, total, &r).await {
                    Ok(()) => note(format!("OK amend {what}"), true),
                    Err(e) if trade::is_unknown_outcome(&e) => note(format!("UNKNOWN amend {what}: no answer read ({e:#}); the order list shows what the venue did, it is never sent again"), false),
                    Err(e) => fail(format!("{e:#}")),
                }
                if spot { refresh_spot(&account, o.ex).await; ctx.request_repaint(); }
                return;
            }
            // cancel + place: a post-only order that would take is refused by the venue after the cancel, leaving
            // nothing resting: checked against the book first, nothing is cancelled when it would
            if trade::post_only(&o) && let Some(why) = post_only_cross(o.side, price, venue_bbo(&agg, &base, o.ex, &o.symbol, spot)) {
                return fail(format!("{why}; nothing was cancelled"));
            }
            // cancel + place: the new order must pass as one, and the position mode be known, before the old one goes
            let new_ok = if spot { trade::spot::checked(req.kind, req.qty, &r, price).map(|_| ()) } else { trade::checked(&req, &r, price).map(|_| ()) };
            if let Err(e) = new_ok { return fail(format!("the new order would be refused ({e:#}); nothing was cancelled")); }
            let cached_mode = account.lock().unwrap().modes.get(&key).copied().flatten();
            if !spot && cached_mode.is_none() {
                match trade::mode(o.ex, &k, &o.symbol).await { Ok(m) => { account.lock().unwrap().modes.insert(key, Some(m)); } Err(e) => return fail(format!("{e:#}")) }
            }
            // Binance spot: one request instead of our cancel + place: a smaller size at the same price in place, keeping the
            // queue position (amend/keepPriority); anything else cancelReplace (STOP_ON_FAILURE: a failed cancel places nothing)
            if spot && o.ex == Exchange::Binance && !k.demo {
                // `px` / `q`: price and total size as `amend_checked` put them on the grid
                let r_ = if (price - o.price).abs() < r.tick * 0.5 && total < o.qty - r.step * 0.5 {
                    trade::spot::binance_amend_keep_priority(&k, &o, &q).await.map(|()| "in place, queue position kept".to_string())
                } else {
                    trade::spot::binance_cancel_replace(&k, &o, &px, &trade::fmt_step(total - o.filled, r.step, true)).await.map(|id| format!("replaced as {id}"))
                };
                match r_ {
                    Ok(how) => note(format!("OK amend {what}: {how}"), true),
                    Err(e) if trade::is_unknown_outcome(&e) => note(format!("UNKNOWN amend {what}: no answer read ({e:#}); check Open Orders, it is never sent again"), false),
                    Err(e) => fail(format!("{e:#}")),
                }
                refresh_spot(&account, o.ex).await;
                ctx.request_repaint();
                return;
            }
            let cancel = if spot { trade::spot::cancel(o.ex, &k, &o.symbol, &o.id, false).await } else { trade::cancel_order(o.ex, &k, &o).await };
            match cancel {
                Err(e) if trade::is_unknown_outcome(&e) => note(format!("UNKNOWN amend {what}: the cancel got no answer ({e:#}); the new order was not placed: check the venue"), false),
                Err(e) => fail(format!("cancel: {e:#}")),
                Ok(()) if spot => {
                    match trade::spot::place(o.ex, &k, &o.symbol, o.side, req.kind, req.qty, &r, price, None).await {
                        Ok(id) => note(format!("OK amend {what}: cancelled, the rest placed as {id}"), true),
                        Err(e) if trade::is_unknown_outcome(&e) => note(format!("UNKNOWN amend {what}: cancelled, the new order got no answer ({e:#}); it may be live: check Open Orders, it is never sent again"), false),
                        Err(e) => fail(format!("cancelled, the new order failed: {e:#}")),
                    }
                    refresh_spot(&account, o.ex).await;
                    ctx.request_repaint();
                }
                Ok(()) => { place_logged(&account, o.ex, &req, if mid > 0.0 { mid } else { price }, k.demo).await; ctx.request_repaint(); }
            }
        });
    }

    /// Move a TP / SL trigger (dragged on the chart): a whole-position one is replaced in place, a
    /// partial one is re-added at the new price after its cancel succeeded.
    pub fn move_tpsl(&self, t: &trade::tpsl::TpSl, price: f64, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let (account, ctx, t) = (self.account.clone(), ctx.clone(), t.clone());
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&t.ex).cloned() else { return };
            let cached = account.lock().unwrap().modes.get(&(t.ex, t.symbol.clone())).copied().flatten();
            let res = async {
                let m = match cached { Some(m) => m, None => trade::mode(t.ex, &k, &t.symbol).await? };
                let (tp, sl) = if t.take_profit { (Some(price), None) } else { (None, Some(price)) };
                match t.qty {
                    None => trade::tpsl::set_position_tpsl(t.ex, &k, &t.symbol, t.pos, m, tp, sl, t.trigger).await,
                    Some(q) => {
                        trade::tpsl::cancel(t.ex, &k, &t.symbol, &t.id).await?;
                        trade::tpsl::add_partial(t.ex, &k, &t.symbol, t.pos, m, t.take_profit, price, q, t.trigger).await.map(|_| ())
                    }
                }
            }.await;
            let what = format!("{:?} {} {} -> {price}", t.ex, t.symbol, if t.take_profit { "TP" } else { "SL" });
            let mut a = account.lock().unwrap();
            match res { Ok(()) => a.note(format!("OK move {what}"), true), Err(e) => a.note(format!("FAIL move {what}: {e:#}"), false) }
            ctx.request_repaint();
        });
    }

    /// Set / replace whole-position TP and/or SL (None leaves a side as is), or add one partial
    /// level (`partial = Some(qty)`); the result lands in the order log, the stream updates state.
    #[allow(clippy::too_many_arguments)]
    pub fn set_tpsl(&self, ex: Exchange, symbol: String, pos: depth::Side, tp: Option<f64>, sl: Option<f64>, partial: Option<f64>, trigger: trade::tpsl::Trigger, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let (account, ctx) = (self.account.clone(), ctx.clone());
        rt.spawn(async move {
            set_tpsl_logged(&account, ex, symbol, pos, tp, sl, partial, trigger).await;
            ctx.request_repaint();
        });
    }

    pub fn cancel_tpsl(&self, t: &trade::tpsl::TpSl, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let (account, ctx, t) = (self.account.clone(), ctx.clone(), t.clone());
        rt.spawn(async move {
            let Some(k) = account.lock().unwrap().keys.get(&t.ex).cloned() else { return };
            let r = trade::tpsl::cancel(t.ex, &k, &t.symbol, &t.id).await;
            let mut a = account.lock().unwrap();
            match r { Ok(()) => a.note(format!("OK cancel TP/SL {:?} {} {}", t.ex, t.symbol, t.id), true), Err(e) => a.note(format!("FAIL cancel TP/SL {:?} {}: {e:#}", t.ex, t.id), false) }
            ctx.request_repaint();
        });
    }

    /// Keys changed in Settings: the Keychain set changes; outside demo mode that venue's private
    /// stream restarts with them (or stops when they were removed).
    pub fn set_keys(&mut self, ex: Exchange, keys: Option<Keys>) {
        match keys { Some(k) => { self.real_keys.insert(ex, k); } None => { self.real_keys.remove(&ex); } }
        if !depth::demo::on() { self.restart_stream(ex, self.active(ex)); }
    }

    /// The keys `ex` trades with now (`Account::keys`).
    pub fn active(&self, ex: Exchange) -> Option<Keys> { active_keys(depth::demo::on(), &self.real_keys, ex) }

    /// Demo mode on / off: every tradable venue's private stream restarts on the other account (the
    /// market connections stay); client-side jobs of the old account stop.
    pub fn set_demo(&mut self, on: bool) {
        depth::demo::set_on(on);
        {
            let mut a = self.account.lock().unwrap();
            for j in a.algos.iter_mut().filter(|j| j.venue_id.is_none() && !j.cancelled) { j.cancelled = true; }
            a.history.clear();
            a.fills_ver += 1;
            // the other account's equity is no day's PnL, and its orders are not this one's: the daily
            // loss baseline starts again, waiting TP/SL go (with a note)
            a.day_start.1.clear();
            let waits = std::mem::take(&mut a.tpsl_wait).len();
            if waits > 0 { a.note(format!("NOTE {waits} waiting TP/SL dropped: demo trading switched {}", if on { "on" } else { "off" }), false); }
        }
        self.restart_streams();
    }

    /// Every tradable venue's private stream again with its active keys (proxy change, demo switch).
    pub fn restart_streams(&mut self) {
        for ex in trade::KEY_VENUES { self.restart_stream(ex, self.active(ex)); }
    }

    /// One venue's private stream restarted with `keys` (stopped when None); the old account's
    /// state on that venue goes.
    /// ponytail: aborting the stream task leaves tasks it spawned itself (Binance's mark feed)
    /// running until restart; harmless, add cancellation tokens if venues churn often.
    fn restart_stream(&mut self, ex: Exchange, keys: Option<Keys>) {
        if let Some(h) = self.streams.remove(&ex) { h.abort(); }
        {
            let mut a = self.account.lock().unwrap();
            a.positions.retain(|p| p.ex != ex);
            a.orders.retain(|o| o.ex != ex);
            a.tpsl.retain(|t| t.ex != ex);
            a.spot_orders.retain(|o| o.ex != ex);
            a.margin_orders.retain(|o| o.ex != ex);
            a.opt_orders.retain(|o| o.ex != ex);
            a.opts.retain(|o| o.ex != ex);
            a.spot_bal.remove(&ex);
            a.margin_bal.remove(&ex);
            a.funding_paid.retain(|k, _| k.0 != ex);
            a.fills_done.retain(|k| k.0 != ex);
            a.max_levs.retain(|k, _| k.0 != ex);
            a.balances.remove(&ex);
            a.errors.remove(&ex);
            a.wallets.remove(&ex);
            a.history.remove(&ex);
            a.modes.retain(|(e, _), _| *e != ex);
            a.levs.retain(|(e, _), _| *e != ex);
            match &keys { Some(k) => { a.keys.insert(ex, k.clone()); } None => { a.keys.remove(&ex); } }
        }
        self.account.lock().unwrap().can_trade.remove(&ex);
        if let (Some(k), Some(rt), Some(tx)) = (keys, self.acct_rt.as_ref(), self.acct_tx.clone()) {
            check_perms(rt, &self.account, ex, k.clone());
            self.streams.insert(ex, rt.spawn(trade::stream(ex, k, tx)));
        }
    }

    /// Read-only connection test: fetch the balance with these keys (nothing is changed).
    pub fn test_keys(&self, ex: Exchange, k: Keys, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let (tests, ctx) = (self.key_tests.clone(), ctx.clone());
        tests.lock().unwrap().insert(ex, (true, "…".into()));
        rt.spawn(async move {
            let r = trade::balance(ex, &k).await;
            tests.lock().unwrap().insert(ex, match r { Ok(b) => (true, format!("OK · equity {:.2}", b.equity)), Err(e) => (false, format!("{e:#}")) });
            ctx.request_repaint();
        });
    }

    /// Fetch every account of `ex` (on demand: expensive on Binance, never on a timer).
    pub fn load_wallets(&self, ex: Exchange, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let k = {
            let mut a = self.account.lock().unwrap();
            if !a.wallets_loading.insert(ex) { return; }
            a.keys.get(&ex).cloned()
        };
        let Some(k) = k else { return };
        let (account, ctx) = (self.account.clone(), ctx.clone());
        rt.spawn(async move {
            let (w, notes) = trade::wallets(ex, &k).await;
            let mut a = account.lock().unwrap();
            if same_keys(&a, ex, &k) { a.wallets.insert(ex, (w, notes, now_ms())); }
            a.wallets_loading.remove(&ex);
            ctx.request_repaint();
        });
    }

    /// Fetch recent history for every venue with keys (on demand; Binance is per symbol, so the
    /// symbols are those with positions, open orders, or the one on screen).
    pub fn load_history(&self, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let (keys, symbols) = {
            let a = self.account.lock().unwrap();
            let mut syms: Vec<String> = a.positions.iter().map(|p| p.symbol.clone()).chain(a.orders.iter().map(|o| o.symbol.clone())).collect();
            syms.push(trade::symbol(&self.base));
            syms.sort();
            syms.dedup();
            (a.keys.iter().filter(|(e, _)| !a.history_loading.contains(e)).map(|(e, k)| (*e, k.clone())).collect::<Vec<_>>(), syms)
        };
        for (ex, k) in keys {
            self.account.lock().unwrap().history_loading.insert(ex);
            let (account, ctx, symbols) = (self.account.clone(), ctx.clone(), symbols.clone());
            rt.spawn(async move {
                let r = trade::history(ex, &k, &symbols).await;
                let mut a = account.lock().unwrap();
                match r {
                    _ if !same_keys(&a, ex, &k) => {}
                    Ok(h) => { a.history.insert(ex, (h, now_ms())); a.fills_ver += 1; }
                    Err(e) => a.note(format!("{ex:?} history: {e:#}"), false),
                }
                a.history_loading.remove(&ex);
                ctx.request_repaint();
            });
        }
    }

    /// Own fills of `symbol` missed while the app was closed: once per venue and symbol per
    /// session, from the newest stored fill (pushes keep it current afterwards).
    pub fn backfill_fills(&self, symbol: &str, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let todo: Vec<(Exchange, Keys)> = {
            let mut a = self.account.lock().unwrap();
            let ks: Vec<_> = a.keys.iter().filter(|(e, _)| matches!(e, Exchange::Bybit | Exchange::Binance)).map(|(e, k)| (*e, k.clone())).collect();
            ks.into_iter().filter(|(e, _)| a.fills_done.insert((*e, symbol.to_string()))).collect()
        };
        for (ex, k) in todo {
            let (account, ctx, symbol) = (self.account.clone(), ctx.clone(), symbol.to_string());
            rt.spawn(async move {
                let since = depth::db::fills_last(ex, &symbol).map_or(0, |t| t + 1);
                match trade::fills_since(ex, &k, &symbol, since).await {
                    Ok(f) => { depth::db::fills_put(&f, k.demo); account.lock().unwrap().fills_ver += 1; ctx.request_repaint(); }
                    Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} {symbol} fills: {e:#}\n")),
                }
            });
        }
    }

    /// Run one transfer; the result goes to the order log and the venue's wallets are reloaded.
    #[allow(clippy::too_many_arguments)]
    pub fn transfer(&self, ex: Exchange, from: String, to: String, coin: String, amount: f64, product: Option<String>, ctx: &eframe::egui::Context) {
        let Some(rt) = self.acct_rt.as_ref() else { return };
        let Some(k) = self.account.lock().unwrap().keys.get(&ex).cloned() else { return };
        self.account.lock().unwrap().transferring = true;
        let (account, ctx2) = (self.account.clone(), ctx.clone());
        rt.spawn(async move {
            let r = trade::transfer(ex, &k, &from, &to, &coin, amount, product.as_deref()).await;
            {
                let mut a = account.lock().unwrap();
                match r {
                    Ok(lines) => { for l in lines { a.note(format!("OK {l}"), true); } shift_day(&mut a, ex, &from, &to, &coin, amount); }
                    Err(e) => a.note(format!("FAIL transfer {ex:?} {from} -> {to} {amount} {coin}: {e:#}"), false),
                }
                a.transferring = false;
            }
            reload_wallets(&account, ex, &k).await;
            ctx2.request_repaint();
        });
    }

    /// Margin (borrow rates) and option streams are heavy; start them on first use.
    pub fn ensure(&mut self, market: Market) {
        let (Some(rt), Some(tx)) = (self.rt.as_ref(), self.tx.clone()) else { return };
        let _guard = rt.enter();
        self.spawn_market(market, &tx);
    }
}

/// `Engine::ensure_older`'s work for any feed (the engine's or a cell's): the pages of `venues` before their oldest
/// `tf` bars, on `rt`.
fn older_pages(rt: &tokio::runtime::Runtime, agg: &Arc<Mutex<Agg>>, stats: &Arc<Mutex<Stats>>, done: &Arc<Mutex<std::collections::HashSet<(Exchange, Market, u32, i64)>>>, venues: Vec<(Exchange, Market, Sub)>, tf: u32, ctx: &eframe::egui::Context) {
    let (agg, stats, done, ctx) = (agg.clone(), stats.clone(), done.clone(), ctx.clone());
    let step = tf as i64 * 60_000;
    rt.spawn(async move {
        let plan: Vec<_> = {
            let a = agg.lock().unwrap();
            let mut s = stats.lock().unwrap();
            // first loads still running: their bars are not the oldest yet
            if s.hist_pending > 0 || s.tf_pending.get(&tf).is_some_and(|p| *p > 0) { return; }
            let plan = older_plan(&a, &mut done.lock().unwrap(), venues, tf);
            *s.older_pending.entry(tf).or_default() += plan.len();
            plan
        };
        for (e, m, sub, first) in plan {
            let (agg, stats, done, ctx) = (agg.clone(), stats.clone(), done.clone(), ctx.clone());
            tokio::spawn(async move {
                let h = ex::history_until(e, &sub, tf, HISTORY_MINUTES, Some(first - step)).await;
                if std::env::var("T1_DIAG").is_ok() { eprintln!("[older] {e:?} {m:?} {tf}m before {first}: {} bars", h.as_ref().map_or(0, |h| h.klines.len())); }
                let mut a = agg.lock().unwrap();
                match h {
                    Ok(h) if tf <= 1 => a.prepend_history(e, m, &h),
                    Ok(h) => a.prepend_history_tf(e, m, tf, &h),
                    Err(err) => { eprintln!("[history] {e:?} {m:?} {tf}m older: {err:#}"); done.lock().unwrap().remove(&(e, m, tf, first)); }
                }
                let mut s = stats.lock().unwrap();
                let p = s.older_pending.entry(tf).or_default();
                *p = p.saturating_sub(1);
                // one rebuild for the whole round, not one per venue
                if *p == 0 { if tf <= 1 { a.finish_history() } else { a.finish_history_tf(tf) } }
                ctx.request_repaint();
            });
        }
    });
}

/// The venues to fetch a scroll-back page for: those with bars loaded below the cap whose page before
/// the oldest one was not asked yet (`done` remembers it, so an empty answer is never asked twice).
fn older_plan(a: &Agg, done: &mut std::collections::HashSet<(Exchange, Market, u32, i64)>, venues: Vec<(Exchange, Market, Sub)>, tf: u32) -> Vec<(Exchange, Market, Sub, i64)> {
    venues.into_iter().filter_map(|(e, m, sub)| {
        let (first, len) = a.oldest_bar(e, m, tf)?;
        (len < depth::bar_cap(tf) && done.insert((e, m, tf, first))).then_some((e, m, sub, first))
    }).collect()
}

fn cache_key(ex: Exchange, sub: &Sub, tf: u32) -> String { format!("{}/{ex:?}-{:?}-{tf}m", sub.base, sub.market) }

/// Bars to fetch on top of a cache whose last bar opened at `tip`: those since it (+2 to refresh
/// the forming candle and overlap). None without a cache or when the cache is older than the
/// timeframe's cap: a plain `HISTORY_MINUTES` fetch then replaces it.
fn fetch_plan(tip: Option<i64>, now: i64, tf: u32) -> Option<usize> {
    let n = ((now - tip?).max(0) / (tf as i64 * 60_000) + 2) as usize;
    (n <= depth::bar_cap(tf)).then_some(n)
}

/// History from the local cache plus only the candles since its last bar, merged up to the
/// timeframe's cap (so the cache grows with every run); `HISTORY_MINUTES` bars when there is no
/// usable cache. On fetch failure the cache alone is used. The result is written back.
/// Relay mode's venue bars, at most 15 s: a venue stuck behind its REST budget or the tunnel must not hold the chart's
/// history (Hyperliquid spot never answered, the bar stayed at "History 11/12", 2026-11-04); the server's bars and the
/// relay's live data carry the chart without it.
async fn venue_bars(ex: Exchange, sub: &Sub, tf: u32, n: usize) -> anyhow::Result<History> {
    tokio::time::timeout(Duration::from_secs(15), ex::history_tf(ex, sub, tf, n)).await.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in 15 s")))
}

/// The relay mode's venue tail: bars only (funding and OI come from the server's files). Hyperliquid's
/// fundingHistory costs as much as its candles (weight 20 of the 25% a tunneled client may use): with it, two
/// base switches in a minute queued the next one's history for 20 s and more.
async fn venue_tail(ex: Exchange, sub: &Sub, tf: u32, n: usize) -> anyhow::Result<History> {
    if ex != Exchange::Hyperliquid { return venue_bars(ex, sub, tf, n).await }
    let Some(sub) = ex::venue_sub(ex, sub) else { return Ok(History::default()) };
    tokio::time::timeout(Duration::from_secs(15), ex::hyperliquid::candles(&sub, tf, n)).await.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in 15 s")))
}

/// Relay mode: what the last loads of recent bases built, per (venue, market, timeframe), so a switch back is the
/// venue's bars since then instead of the server's files again (5-6 s through the user's proxy, 2026-11-04). Also on
/// disk (`recent_key`), so a restart within RECENT_FOR takes the same path (every launch waited ~7 s for the server's
/// today, 2026-11-11).
type Recent = HashMap<String, (std::time::Instant, HashMap<(Exchange, Market, u32), History>)>;
static RECENT: std::sync::LazyLock<Mutex<Recent>> = std::sync::LazyLock::new(Default::default);
/// how long a load stays usable, and how many bases are kept (a day of heatmap is a few MB per venue-market)
const RECENT_FOR: Duration = Duration::from_secs(3600);
const RECENT_BASES: usize = 5;

fn recent_key(base: &str, (ex, m, tf): (Exchange, Market, u32)) -> String { format!("recent:{}:{ex:?}:{m:?}:{tf}", base.to_uppercase()) }

/// A kept load of `base`: this run's, else one a run wrote to disk within RECENT_FOR.
fn recent_get(base: &str, k: (Exchange, Market, u32)) -> Option<History> {
    let mem = RECENT.lock().unwrap().get(base).filter(|(at, _)| at.elapsed() < RECENT_FOR).and_then(|(_, m)| m.get(&k).cloned());
    mem.or_else(|| depth::db::hist_get_since(&recent_key(base, k), now_ms() - RECENT_FOR.as_millis() as i64).and_then(|b| History::decode(&b)))
}

fn recent_put(base: &str, k: (Exchange, Market, u32), h: &History) {
    if let Some(b) = h.encode() {
        depth::db::hist_put(&recent_key(base, k), &b);
        depth::db::hist_drop_before("recent:", now_ms() - RECENT_FOR.as_millis() as i64);
    }
    let mut r = RECENT.lock().unwrap();
    r.entry(base.to_string()).or_insert_with(|| (std::time::Instant::now(), HashMap::new())).1.insert(k, h.clone());
    r.retain(|_, (at, _)| at.elapsed() < RECENT_FOR);
    while r.len() > RECENT_BASES {
        let Some(old) = r.iter().min_by_key(|(_, (at, _))| *at).map(|(b, _)| b.clone()) else { break };
        r.remove(&old);
    }
}

/// Where a load's past days go when they arrive after it (the agg it seeded, to repaint): without one the load waits.
type Late = Option<(Arc<Mutex<Agg>>, eframe::egui::Context)>;

async fn cached_history(ex: Exchange, sub: &Sub, tf: u32, stats: &Arc<Mutex<Stats>>, late: Late, cell: bool) -> History {
    let own = depth::relay::config().is_some();
    // the past days from a server's files, today (not built yet) from the venue. A cell of another symbol shows one
    // venue in direct mode: not worth the public endpoint's week of every venue (up to 110 MB)
    if depth::server_hist::ready() && (own || !cell) {
        let key = (ex, sub.market, tf);
        let step = tf as i64 * 60_000;
        let kept = recent_get(&sub.base, key);
        if let Some(h) = kept {
            // a market the venue does not list (kept empty, below): nothing to ask for until RECENT_FOR is up
            if h.klines.is_empty() { return h }
            // the venue's bars from the kept load's last one on; when the venue does not answer, the full load below
            let t0 = std::time::Instant::now();
            let n = h.klines.last().map_or(2, |k| ((now_ms() - k.t) / step) as usize + 2);
            if let Ok(v) = venue_tail(ex, sub, tf, n).await {
                let h = h.merge(v, depth::bar_cap(tf), tf);
                depth::sys::append_log("history.log", &format!("{} {ex:?} {:?} {} {tf}m: kept load + venue {n} bars in {:.2} s\n", now_ms(), sub.market, sub.base, t0.elapsed().as_secs_f64()));
                recent_put(&sub.base, key, &h);
                return with_recorded_oi(h, ex, sub, tf);
            }
        }
        // the past days (server files), today so far (the server's today files) and the venue's last TAIL_MIN
        // minutes at once; the venue's whole day only when the server has no today for this symbol or it falls short
        depth::sys::append_log("history.log", &format!("{} {ex:?} {:?} {} {tf}m: start\n", now_ms(), sub.market, sub.base));
        const TAIL_MIN: i64 = 25;
        let since_midnight = (now_ms().rem_euclid(86_400_000) / step) as usize + 2;
        let tail = (TAIL_MIN * 60_000 / step) as usize + 2;
        let t0 = std::time::Instant::now();
        // the past days only when on disk (or known to be none): the day's first load of a base shows today at once and
        // gets the week when its download lands (it held the whole chart 20-30 s, 2026-11-11)
        let past_now = depth::server_hist::days_cached(ex, sub.market, &sub.base);
        let ((past, tp), (srv, ts), (venue, tt)) = tokio::join!(
            // not bounded: a timeout fell through to paging every venue's whole history through the tunnel (slower, rate
            // limits), and on a day's first load every market waits on the same week download. A market the server has no
            // file for answers at once from the second load on (`server_hist::done_key`, the empty kept load below)
            async { let r = match (&past_now, &late) {
                (Some(p), _) => p.clone(),
                (None, None) => depth::server_hist::days(ex, sub.market, &sub.base).await,
                (None, Some(_)) => None,
            }; (r, t0.elapsed().as_secs_f64()) },
            // the public endpoint's today takes 4-20 s: the engine puts it on the drawn bars when it lands
            async { let r = if own { tokio::time::timeout(Duration::from_secs(10), depth::server_hist::today(&sub.base)).await.ok().flatten() }
                else { depth::server_hist::today_now(&sub.base) }; (r, t0.elapsed().as_secs_f64()) },
            async { let r = venue_tail(ex, sub, tf, tail).await; (r, t0.elapsed().as_secs_f64()) });
        // today's recorded series (book flow, liquidations, predicted funding, OI) ride with its candles, as the past
        // days' do: the OFI / book flow panes were empty from midnight until the app opened. Heatmap, algos and
        // footprint stay out: `add_recorded` adds them when today arrives (twice would double the footprint)
        let srv = srv.and_then(|t| t.venues.get(&(ex, sub.market)).cloned()).map(|h| History {
            klines: depth::server_hist::rollup(&h.klines, tf), heat: vec![], algo: vec![], fp: vec![], ..h
        }).unwrap_or_default();
        // the server's today joins the past days and reaches the venue's tail (merge drops everything older across a gap)
        let past_end = past.as_ref().and_then(|h| h.klines.last()).map(|k| k.t.div_euclid(step) * step);
        let joined = match (srv.klines.first(), srv.klines.last(), venue.as_ref().ok().and_then(|v| v.klines.first())) {
            (Some(f), Some(a), b) => past_end.is_none_or(|e| f.t <= e + step) && b.is_none_or(|b| b.t <= a.t + step),
            _ => false,
        };
        let (venue, how) = if joined { (venue, "tail") } else { (venue_bars(ex, sub, tf, since_midnight).await, "whole day") };
        depth::sys::append_log("history.log", &format!("{} {ex:?} {:?} {} {tf}m: past {tp:.2} s ({}), server today {ts:.2} s ({} bars), venue {how} {:.2} s ({}), total {:.2} s\n", now_ms(), sub.market, sub.base,
            if past.is_some() { "ok" } else { "none" }, srv.klines.len(), tt, venue.as_ref().map_or_else(|e| format!("{e:#}").chars().take(80).collect(), |h| format!("{} bars", h.klines.len())), t0.elapsed().as_secs_f64()));
        // the server streams every traded instrument: no past, no today and a venue refusal means the venue does
        // not list it (SPCX has no spot on Binance / Bitget / Bybit / OKX: eight "errors" per base switch)
        // a venue answers a market it does not list with an error or with no bars (Lighter: none)
        if past.is_none() && srv.klines.is_empty() && venue.as_ref().map_or(true, |v| v.klines.is_empty()) { recent_put(&sub.base, key, &History::default()); return History::default() }
        if past_now.is_none() && let Some((agg, ctx)) = late && (!srv.klines.is_empty() || venue.as_ref().is_ok_and(|v| !v.klines.is_empty())) {
            let mut h = if joined { srv } else { History::default() };
            if let Ok(f) = venue { h = h.merge(f, depth::bar_cap(tf), tf) }
            let h = with_recorded_oi(h, ex, sub, tf);
            depth::sys::append_log("history.log", &format!("{} {ex:?} {:?} {} {tf}m: today first, {} bars in {:.2} s; past days follow\n", now_ms(), sub.market, sub.base, h.klines.len(), t0.elapsed().as_secs_f64()));
            let (base, market, today) = (sub.base.clone(), sub.market, h.clone());
            tokio::spawn(async move {
                let Some(mut p) = depth::server_hist::days(ex, market, &base).await else { return };
                depth::sys::append_log("history.log", &format!("{} {ex:?} {market:?} {base} {tf}m: past days added, {} bars, {:.2} s after the start\n", now_ms(), p.klines.len(), t0.elapsed().as_secs_f64()));
                p.klines = depth::server_hist::rollup(&p.klines, tf);
                {
                    // ponytail: one aggregate rebuild per venue-market as each lands (they land together, from one
                    // shared download); batch them if that shows up in frame times
                    let mut a = agg.lock().unwrap();
                    if tf <= 1 { a.prepend_history(ex, market, &p); a.add_recorded(ex, market, &p); a.finish_history() }
                    else { a.prepend_history_tf(ex, market, tf, &p); a.finish_history_tf(tf) }
                }
                recent_put(&base, key, &p.merge(today, depth::bar_cap(tf), tf));
                ctx.request_repaint();
            });
            return h;
        }
        if let Some(mut h) = past {
            h.klines = depth::server_hist::rollup(&h.klines, tf);
            if joined { h = h.merge(srv, depth::bar_cap(tf), tf) }
            // a venue that refuses this region adds nothing for today: the server's today and the relay's live data continue the chart
            if let Ok(f) = venue { h = h.merge(f, depth::bar_cap(tf), tf) }
            recent_put(&sub.base, key, &h);
            return with_recorded_oi(h, ex, sub, tf);
        }
    }
    let key = cache_key(ex, sub, tf);
    let cached: Option<History> = depth::db::hist_get(&key).and_then(|b| History::decode(&b));
    let need = fetch_plan(cached.as_ref().and_then(|c| c.klines.last()).map(|k| k.t), now_ms(), tf);
    let t0 = std::time::Instant::now();
    let fetched = ex::history_tf(ex, sub, tf, need.unwrap_or(HISTORY_MINUTES)).await;
    if std::env::var("T1_DIAG").is_ok() { eprintln!("[cache] {ex:?} {:?} {tf}m fetched {} bars in {:?}", sub.market, need.unwrap_or(HISTORY_MINUTES), t0.elapsed()); }
    let h = match (cached, fetched, need) {
        (Some(c), Ok(f), Some(_)) => c.merge(f, depth::bar_cap(tf), tf),
        (_, Ok(f), _) => f,
        (c, Err(e), _) => {
            eprintln!("[history] {ex:?} {:?} {tf}m: {e:#}", sub.market);
            stats.lock().unwrap().hist_errors.push(format!("{ex:?} {:?} {tf}m: {e:#}", sub.market));
            return with_recorded_oi(c.unwrap_or_default(), ex, sub, tf);
        }
    };
    if !h.klines.is_empty() { if let Some(b) = h.encode() { depth::db::hist_put(&key, &b); } }
    // after the cache write: the recording stays in its own table, the cache holds what venues served
    with_recorded_oi(h, ex, sub, tf)
}

/// `h` with the open interest this app recorded live filling what the venue's own series lacks (before
/// its start, after its end, holes): a venue with no OI history at all gets real values for every
/// recorded period instead of the flat back-fill. Perp only.
fn with_recorded_oi(mut h: History, ex: Exchange, sub: &Sub, tf: u32) -> History {
    if let (Market::Perp, Some(t)) = (sub.market, h.klines.first().map(|k| k.t)) {
        let step = tf as i64 * 60_000;
        h.fill_oi(&depth::db::oi_get(ex, &depth::db::oi_symbol(sub), t - 8 * step, now_ms()), 3 * step.max(depth::db::OI_BUCKET_MS));
    }
    h
}

/// REST snapshot of one venue's spot orders and coins (replaces that venue's rows). Errors (a key
/// without spot permission) go to the trade log only: they must not mark the venue's perp account.
async fn refresh_spot(account: &Arc<Mutex<Account>>, ex: Exchange) {
    if !trade::spot::VENUES.contains(&ex) { return; }
    let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
    let (o, b) = tokio::join!(trade::spot::open_orders(ex, &k), trade::spot::balances(ex, &k));
    {
        let mut a = account.lock().unwrap();
        if !same_keys(&a, ex, &k) { return; }
        match o { Ok(o) => { a.spot_orders.retain(|x| x.ex != ex); a.spot_orders.extend(o); } Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} spot orders: {e:#}\n")) }
        match b { Ok(b) => { a.spot_bal.insert(ex, b); } Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} spot balances: {e:#}\n")) }
    }
    // margin: only once Margin mode has asked for a symbol (Binance margin orders are per symbol)
    let Some(sym) = account.lock().unwrap().margin_sym.clone() else { return };
    let (o, b) = tokio::join!(trade::spot::margin_orders(ex, &k, &sym), trade::spot::margin_balances(ex, &k));
    let mut a = account.lock().unwrap();
    if !same_keys(&a, ex, &k) { return; }
    match o { Ok(o) => { a.margin_orders.retain(|x| x.ex != ex); a.margin_orders.extend(o); } Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} margin orders: {e:#}\n")) }
    match b { Ok(b) => { a.margin_bal.insert(ex, b); } Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} margin balances: {e:#}\n")) }
}

/// An option order's outcome in the order log; true when its answer was lost (`is_unknown_outcome`):
/// it may have filled, so it reads UNKNOWN, never FAIL, and the held options are read again.
fn note_opt(a: &mut Account, what: &str, res: anyhow::Result<String>) -> bool {
    match res {
        Ok(id) => { a.note(format!("OK {what} id {id}"), true); false }
        Err(e) if trade::is_unknown_outcome(&e) => { a.note(format!("UNKNOWN {what}: no answer read ({e:#}): check held options before retrying"), false); true }
        Err(e) => { a.note(format!("FAIL {what}: {e:#}"), false); false }
    }
}

/// Whether `k` still is the account `ex` trades with (same key, same demo flag). A REST answer read
/// with keys switched meanwhile (demo on / off, other keys) is dropped, never written into the other account.
fn same_keys(a: &Account, ex: Exchange, k: &Keys) -> bool { a.keys.get(&ex).is_some_and(|x| x.key == k.key && x.demo == k.demo) }

/// REST snapshot of one venue's option orders and positions (option venues only).
async fn refresh_opts(account: &Arc<Mutex<Account>>, ex: Exchange) {
    if !trade::OPTION_VENUES.contains(&ex) { return; }
    let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
    let (o, p) = tokio::join!(trade::option_orders(ex, &k), trade::option_positions(ex, &k));
    let mut a = account.lock().unwrap();
    if !same_keys(&a, ex, &k) { return; }
    match o { Ok(o) => { a.opt_orders.retain(|x| x.ex != ex); a.opt_orders.extend(o); } Err(e) => depth::sys::append_log("trade.log", &format!("{ex:?} option orders: {e:#}\n")) }
    if let Ok(p) = p { a.opts.retain(|x| x.ex != ex); a.opts.extend(p); }
}

/// REST snapshot of one venue's positions, open orders and balance (replaces that venue's rows).
async fn refresh_venue(account: &Arc<Mutex<Account>>, ex: Exchange) {
    refresh_spot(account, ex).await;
    let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
    let (p, o, b, op, oo) = tokio::join!(trade::positions(ex, &k), trade::open_orders(ex, &k), trade::balance(ex, &k), trade::option_positions(ex, &k), trade::option_orders(ex, &k));
    // TP/SL snapshot (Binance: 40 weight for the account; snapshots only run on resync / 5 min)
    if matches!(ex, Exchange::Bybit | Exchange::Binance) {
        if let Ok(t) = trade::tpsl::list(ex, &k).await {
            let mut a = account.lock().unwrap();
            if !same_keys(&a, ex, &k) { return; }
            a.tpsl.retain(|x| x.ex != ex);
            a.tpsl.extend(t);
        }
    }
    let mut a = account.lock().unwrap();
    if !same_keys(&a, ex, &k) { return; }
    // each part applies on its own: a failing orders or balance call must not freeze positions
    let mut err = None;
    match p { Ok(p) => replace_positions(&mut a, ex, p), Err(e) => err = err.or(Some(e)) }
    match o { Ok(o) => { a.orders.retain(|x| x.ex != ex); a.orders.extend(o); } Err(e) => err = err.or(Some(e)) }
    // an account without option trading answers with an error: keep it out of the venue's status
    if let Ok(op) = op { a.opts.retain(|x| x.ex != ex); a.opts.extend(op); }
    if let Ok(oo) = oo { a.opt_orders.retain(|x| x.ex != ex); a.opt_orders.extend(oo); }
    match b { Ok(b) => { a.balances.insert(ex, b); } Err(e) => err = err.or(Some(e)) }
    match err {
        None => { a.errors.remove(&ex); }
        Some(e) => {
            let e = format!("{e:#}");
            if a.errors.get(&ex) != Some(&e) { a.note(format!("{ex:?} account: {e}"), false); }
            a.errors.insert(ex, e);
        }
    }
}

/// Assets whose cached keyed borrow rate is missing or at least `BORROW_TTL_MS` old.
fn stale_borrow(cache: &HashMap<String, (f64, i64)>, assets: &[&str], now: i64) -> Vec<String> {
    assets.iter().filter(|a| cache.get(**a).is_none_or(|(_, at)| now - at >= BORROW_TTL_MS)).map(|a| a.to_string()).collect()
}

/// Binance is the one venue whose position pushes lack the liquidation price while its REST rows
/// have it, so a push without one is followed by a refetch. Kraken's REST rows carry no mark / liq /
/// margin either, and the other pushes bring their own liq: a refetch there gains nothing.
fn wants_liq_refetch(ex: Exchange, p: &Position) -> bool { ex == Exchange::Binance && p.qty > 0.0 && p.liq.is_none() }

/// A REST position snapshot replaces the venue's rows but keeps what the snapshot leaves out
/// (Kraken: mark, liq, margin) from the rows pushed so far.
/// Kraken's REST rows carry no mark / liq / margin, so they merge into the pushed rows; every other venue's
/// snapshot is authoritative (a missing liq there means the position has none, e.g. well-funded cross).
fn replace_positions(a: &mut Account, ex: Exchange, new: Vec<Position>) {
    let old: Vec<Position> = a.positions.iter().filter(|x| x.ex == ex).cloned().collect();
    a.positions.retain(|x| x.ex != ex);
    a.positions.extend(if ex == Exchange::Kraken { trade::merge_snapshot(&old, new) } else { new });
}

async fn reload_wallets(account: &Arc<Mutex<Account>>, ex: Exchange, k: &Keys) {
    let (w, notes) = trade::wallets(ex, k).await;
    account.lock().unwrap().wallets.insert(ex, (w, notes, now_ms()));
}

/// USD to top up now, if the venue's rule says so (marks the rule as fired).
fn auto_due(a: &mut Account, ex: Exchange) -> Option<f64> {
    // no top-ups against the simulated wallet
    if depth::demo::on() { return None; }
    let rule = *a.auto.get(&ex)?;
    let avail = a.balances.get(&ex)?.available;
    let now = now_ms();
    if !rule.enabled || rule.target <= rule.min || avail >= rule.min || a.auto_last.get(&ex).is_some_and(|t| now - t < 60_000) { return None; }
    a.auto_last.insert(ex, now);
    Some(rule.target - avail)
}

/// Move up to `need` USDT into the margin account from the venue's other accounts, in order.
fn spawn_top_up(account: &Arc<Mutex<Account>>, ex: Exchange, need: f64, ctx: &eframe::egui::Context) {
    let Some(k) = account.lock().unwrap().keys.get(&ex).cloned() else { return };
    let (account, ctx) = (account.clone(), ctx.clone());
    tokio::spawn(async move {
        let (wallets, _) = trade::wallets(ex, &k).await;
        let margin = wallets.iter().find(|w| trade::MARGIN_IDS.contains(&w.id.as_str())).map(|w| w.id.clone());
        let Some(margin) = margin else { account.lock().unwrap().note(format!("AUTO {ex:?}: margin account not readable"), false); return };
        let order: &[&str] = if ex == Exchange::Bybit { &["FUND", "EARN"] } else { &["SPOT", "FUNDING", "EARN"] };
        let mut left = need;
        for src in order {
            if left < 1.0 { break; }
            let Some(c) = wallets.iter().find(|w| w.id == *src).and_then(|w| w.coins.iter().find(|c| c.coin == "USDT" && c.free >= 1.0)) else { continue };
            let amt = left.min(c.free);
            let r = trade::transfer(ex, &k, src, &margin, "USDT", amt, c.product.as_deref()).await;
            let mut a = account.lock().unwrap();
            match r {
                Ok(lines) => { for l in lines { a.note(format!("AUTO {l}"), true); } shift_day(&mut a, ex, src, &margin, "USDT", amt); left -= amt; }
                Err(e) => a.note(format!("AUTO FAIL {ex:?} {src} -> {margin} {amt:.2} USDT: {e:#}"), false),
            }
        }
        if left >= 1.0 { account.lock().unwrap().note(format!("AUTO {ex:?}: {left:.2} USDT short, nothing left to move"), false); }
        reload_wallets(&account, ex, &k).await;
        ctx.request_repaint();
    });
}

/// The orders that reverse `p` on its venue: one-way, one market order of twice the size on the
/// other side (the venue closes and opens in one fill); hedge (or mode unknown), a market close of
/// the position, then a market open of the same size on the other side (`Engine::submit_seq`).
pub fn reverse_reqs(mode: Option<Mode>, p: &Position) -> Vec<OrderReq> {
    let other = if p.side == depth::Side::Buy { depth::Side::Sell } else { depth::Side::Buy };
    let o = |pos, close, qty| OrderReq { symbol: p.symbol.clone(), pos, close, kind: trade::Kind::Market, qty, client_id: None, attach: None };
    match mode {
        Some(Mode::OneWay) => vec![o(other, false, 2.0 * p.qty)],
        _ => vec![o(p.side, true, p.qty), o(other, false, p.qty)],
    }
}

/// Apply one pushed account change; true when something visible changed.
fn apply(a: &mut Account, ex: Exchange, ev: trade::AccEvent) -> bool {
    use trade::AccEvent as E;
    match ev {
        E::Position { mut p, one_way } => {
            let same = |x: &Position| x.ex == ex && x.symbol == p.symbol && (one_way || x.side == p.side);
            let old = a.positions.iter().find(|x| same(x)).cloned();
            a.positions.retain(|x| !same(x));
            // venues without a fill push: a size change is a fill (long = +, short = -)
            let signed = |x: &Position| if x.side == depth::Side::Buy { x.qty } else { -x.qty };
            let d = signed(&p) - old.as_ref().map_or(0.0, signed);
            if !matches!(ex, Exchange::Binance | Exchange::Bybit) && d.abs() > 1e-12 && a.resync_ms.get(&ex).is_some_and(|t| now_ms() - t > 5_000) {
                a.fill_seq += 1;
                a.last_fill = Some(FillNote { ex, symbol: p.symbol.clone(), buy: d > 0.0, qty: d.abs(), price: None });
            }
            if p.qty > 0.0 {
                // fields a push leaves out keep their last known value, except the liquidation price
                // and margin of a position whose size or entry changed: those belonged to the old
                // position (the venue's figure is refetched, see pos_dirty)
                if let Some(o) = old {
                    let same = o.qty == p.qty && o.entry == p.entry;
                    if p.mark == 0.0 { p.mark = o.mark; }
                    if p.liq.is_none() && same { p.liq = o.liq; }
                    if p.lev == 0.0 { p.lev = o.lev; }
                    if p.margin == 0.0 && same { p.margin = o.margin; }
                }
                if p.mark == 0.0 { p.mark = p.entry; }
                if p.margin == 0.0 && p.lev > 0.0 { p.margin = p.mark * p.qty / p.lev; }
                if p.lev > 0.0 { a.levs.insert((ex, p.symbol.clone()), p.lev); }
                a.positions.push(p);
            }
            true
        }
        E::Mark { symbol, mark } => {
            let mut changed = false;
            // equity change from this mark, applied below to the other cross positions' liquidation prices
            let mut moved = vec![];
            for (i, p) in a.positions.iter_mut().enumerate().filter(|(_, p)| p.ex == ex && p.symbol == symbol) {
                let sign = if p.side == depth::Side::Buy { 1.0 } else { -1.0 };
                let upnl = (mark - p.entry) * p.qty * sign;
                if p.cross == Some(true) { moved.push((i, upnl - p.upnl)); }
                p.mark = mark;
                p.upnl = upnl;
                // cross margin is notional at mark over leverage (what the venues show); isolated stays put
                if p.cross == Some(true) && p.lev > 0.0 { p.margin = mark * p.qty / p.lev; }
                changed = true;
            }
            // Venues' cross liquidation price of a position solves equity(P) = maintenance at fixed
            // other prices, so between the venue's own figures (refetched after each account push)
            // another position's PnL change d moves it by d / qty: down for a long, up for a short.
            // ponytail: ignores the maintenance-rate factor 1 / (1 - mmr) (~0.5%) and collateral
            // haircut moves; the next refetch replaces it with the venue's number.
            for (i, d) in moved {
                for (j, o) in a.positions.iter_mut().enumerate() {
                    if j == i || o.ex != ex || o.cross != Some(true) || o.qty <= 0.0 { continue }
                    let sign = if o.side == depth::Side::Buy { 1.0 } else { -1.0 };
                    // at or below zero the venue shows none
                    o.liq = o.liq.map(|l| l - d * sign / o.qty).filter(|l| *l > 0.0);
                }
            }
            changed
        }
        E::Order(o) => { a.orders.retain(|x| !(x.ex == ex && x.id == o.id)); a.orders.push(o); true }
        E::OrderDone { id } => { a.orders.retain(|x| !(x.ex == ex && x.id == id)); true }
        E::Wallet(w) => {
            // equity / available always replace; a risk field the push does not carry keeps its last value
            let b = a.balances.entry(ex).or_default();
            b.equity = w.equity;
            b.available = w.available;
            b.uni_mmr = w.uni_mmr.or(b.uni_mmr);
            b.mm_rate = w.mm_rate.or(b.mm_rate);
            b.maint_margin = w.maint_margin.or(b.maint_margin);
            b.adj_equity = w.adj_equity.or(b.adj_equity);
            b.dexs = w.dexs;
            true
        }
        E::Down => { depth::sys::append_log("trade.log", &format!("{ex:?} account stream down\n")); false }
        E::Liquidated { symbol, side, qty, price } => {
            depth::sys::append_log("trade.log", &format!("{ex:?} liquidated {symbol} {side:?} {qty} @ {price}\n"));
            false
        }
        E::TpSl(t) => { a.tpsl.retain(|x| !(x.ex == ex && x.id == t.id)); a.tpsl.push(t); true }
        E::TpSlDone { id } => { a.tpsl.retain(|x| !(x.ex == ex && x.id == id)); true }
        E::Fill(f) => {
            // ponytail: a push carries no account, so a fill already queued from the stream of the account
            // just switched away from is judged by the current one; tag AccEvent with its keys if that matters
            depth::db::fills_put(std::slice::from_ref(&f), a.keys.get(&ex).is_some_and(|k| k.demo));
            a.fills_ver += 1;
            a.fill_seq += 1;
            a.last_fill = Some(FillNote { ex, symbol: f.symbol, buy: f.side == depth::Side::Buy, qty: f.qty, price: Some(f.price) });
            true
        }
        E::OptPos(p) => {
            a.opts.retain(|x| !(x.ex == ex && x.symbol == p.symbol));
            if p.qty > 0.0 { a.opts.push(p); }
            true
        }
        E::OptOrder { o, open } => {
            a.opt_orders.retain(|x| !(x.ex == ex && x.id == o.id));
            if open { a.opt_orders.push(o); }
            true
        }
        E::Resync | E::BalanceDirty | E::SpotDirty => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_stalled_venue_is_skipped() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ms = std::time::Duration::from_millis(10);
        assert!(rt.block_on(super::unless(false, ms, std::future::pending::<anyhow::Result<()>>())).is_err());
        assert_eq!(rt.block_on(super::unless(false, std::time::Duration::MAX, async { Ok(1) })).unwrap(), 1);
    }

    #[test]
    fn post_only_move_refused_where_it_would_take() {
        use depth::Side::{Buy, Sell};
        let bbo = Some((100.0, 101.0));
        assert!(post_only_cross(Buy, 100.5, bbo).is_none() && post_only_cross(Sell, 100.5, bbo).is_none());
        assert!(post_only_cross(Buy, 101.0, bbo).is_some() && post_only_cross(Sell, 100.0, bbo).is_some());
        assert!(post_only_cross(Buy, 99.0, None).is_some(), "no book: no telling, refused");
    }

    use super::*;
    use depth::Side;
    use trade::AccEvent as E;

    /// Relay-mode base switches as the app makes them (every venue x spot / perp x 1m / 60m at once), against the
    /// real core server: `DEPTH_RELAY=wss://<core server> [BASES=BTC,HYPE,SOL] [GAP_S=10] cargo test -p
    /// t1-ui --release relay_switch_timing -- --ignored --nocapture` (the credential from the Keychain).
    #[test]
    #[ignore]
    fn relay_switch_timing() {
        let endpoint = std::env::var("DEPTH_RELAY").expect("DEPTH_RELAY: the core server's endpoint");
        depth::source::set_mode(depth::source::Mode::Relay);
        depth::relay::set(Some(depth::relay::Config { endpoint: endpoint.clone() }));
        depth::tunnel::set(Some(&endpoint));
        assert!(depth::relay::credential().is_some(), "no relay credential in the Keychain");
        let bases = std::env::var("BASES").unwrap_or("BTC,HYPE,SOL,HYPE,BTC".into());
        let gap = std::env::var("GAP_S").ok().and_then(|s| s.parse().ok()).unwrap_or(10u64);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let venues = [Exchange::Binance, Exchange::Bybit, Exchange::Okx, Exchange::Bitget, Exchange::Hyperliquid, Exchange::Lighter];
        for base in bases.split(',') {
            let t0 = std::time::Instant::now();
            let stats = Arc::new(Mutex::new(Stats::default()));
            let jobs: Vec<_> = venues.iter().flat_map(|&e| HISTORY_MARKETS.into_iter().flat_map(move |m| [1u32, 60].map(move |tf| (e, m, tf)))).map(|(e, m, tf)| {
                let (stats, sub) = (stats.clone(), Sub { market: m, base: base.into(), quote: "USDT".into() });
                rt.spawn(async move { let h = cached_history(e, &sub, tf, &stats, None, false).await; (e, m, tf, h.klines.len(), t0.elapsed().as_secs_f64()) })
            }).collect();
            let mut done: Vec<_> = jobs.into_iter().map(|j| rt.block_on(j).unwrap()).collect();
            done.sort_by(|a, b| b.4.total_cmp(&a.4));
            let slow: Vec<String> = done.iter().take(4).map(|(e, m, tf, n, s)| format!("{e:?} {m:?} {tf}m {n} bars {s:.1}s")).collect();
            eprintln!("SWITCH {base}: all {:.1} s; slowest {}", t0.elapsed().as_secs_f64(), slow.join(", "));
            std::thread::sleep(Duration::from_secs(gap));
        }
    }

    fn pos(side: Side, qty: f64) -> Position {
        Position { ex: Exchange::Binance, symbol: "BTCUSDT".into(), side, qty, entry: 100.0, mark: 0.0, liq: None, upnl: 0.0, lev: 0.0, margin: 0.0, cross: None }
    }

    #[test]
    fn scroll_back_asks_each_page_once_and_stops_on_an_empty_one() {
        use depth::Kline;
        let h = 3_600_000;
        let k = |i: i64| Kline { t: i * h, o: 1.0, h: 1.0, l: 1.0, c: 1.0, vol: 2.0, buy: Some(1.5) };
        let page = |r: std::ops::Range<i64>| History { klines: r.map(k).collect(), ..Default::default() };
        let mut a = Agg::default();
        let sub = |m| Sub { market: m, base: "BTC".into(), quote: "USDT".into() };
        let venues = || vec![(Exchange::Binance, Market::Perp, sub(Market::Perp)), (Exchange::Okx, Market::Perp, sub(Market::Perp)), (Exchange::Bybit, Market::Perp, sub(Market::Perp))];
        for e in [Exchange::Binance, Exchange::Okx] { a.load_history_tf(e, Market::Perp, 60, &page(100..110)); }
        let mut done = Default::default();
        let ids = |p: Vec<(Exchange, Market, Sub, i64)>| p.into_iter().map(|x| (x.0, x.3 / h)).collect::<Vec<_>>();
        // the two loaded venues are asked for the page before bar 100; Bybit has nothing loaded
        assert_eq!(ids(older_plan(&a, &mut done, venues(), 60)), vec![(Exchange::Binance, 100), (Exchange::Okx, 100)]);
        // asked again while the pages are in flight or after: nothing, however often the chart asks
        assert!(older_plan(&a, &mut done, venues(), 60).is_empty());
        // Binance answers with a page, OKX with an empty one (its retention is reached)
        a.prepend_history_tf(Exchange::Binance, Market::Perp, 60, &page(90..100));
        a.prepend_history_tf(Exchange::Okx, Market::Perp, 60, &History::default());
        a.finish_history_tf(60);
        // only Binance has an older bar to ask beyond; OKX's key is spent for good
        assert_eq!(ids(older_plan(&a, &mut done, venues(), 60)), vec![(Exchange::Binance, 90)]);
        assert!(older_plan(&a, &mut done, venues(), 60).is_empty());
        // a venue at the cap is not asked at all
        a.load_history_tf(Exchange::Bybit, Market::Perp, 60, &page(0..depth::TF_CAP as i64));
        assert!(older_plan(&a, &mut done, venues(), 60).is_empty());
        // other timeframes keep their own keys
        a.load_history_tf(Exchange::Binance, Market::Perp, 15, &page(0..10));
        assert_eq!(ids(older_plan(&a, &mut done, venues(), 15)), vec![(Exchange::Binance, 0)]);
    }

    #[test]
    fn fetch_plan_tops_up_a_cache_up_to_the_cap() {
        let now = 1_000_000 * 60_000;
        assert_eq!(fetch_plan(None, now, 1), None);
        // tip in the forming minute: the +2 overlap only
        assert_eq!(fetch_plan(Some(now - 30_000), now, 1), Some(2));
        // 20 h of downtime on 1m is past the old 1000-bar trim and now merges
        assert_eq!(fetch_plan(Some(now - 20 * 3_600_000), now, 1), Some(1202));
        // the 1m cap is 7 days, the other timeframes 5000 bars; beyond it the cache is replaced
        assert_eq!(fetch_plan(Some(now - 166 * 3_600_000), now, 1), Some(9962));
        assert_eq!(fetch_plan(Some(now - 7 * 86_400_000), now, 1), None);
        assert_eq!(fetch_plan(Some(now - 4000 * 900_000), now, 15), Some(4002));
        assert_eq!(fetch_plan(Some(now - 6000 * 900_000), now, 15), None);
        // a tip ahead of the clock never wraps
        assert_eq!(fetch_plan(Some(now + 60_000), now, 1), Some(2));
    }

    #[test]
    fn active_keys_are_demo_on_tradable_venues_in_demo_mode() {
        let real: HashMap<Exchange, Keys> = [(Exchange::Bybit, Keys { key: "real".into(), secret: "s".into(), extra: None, demo: false })].into();
        assert!(active_keys(true, &real, Exchange::Bybit).is_some_and(|k| k.demo) && active_keys(true, &real, Exchange::Okx).is_some_and(|k| k.demo));
        assert!(active_keys(true, &real, Exchange::Mexc).is_none());
        assert!(active_keys(false, &real, Exchange::Bybit).is_some_and(|k| !k.demo && k.key == "real"));
        assert!(active_keys(false, &real, Exchange::Okx).is_none());
    }

    #[test]
    fn funding_fetch_only_when_due() {
        let mut a = Account::default();
        a.keys.insert(Exchange::Binance, Keys { key: "k".into(), secret: "s".into(), extra: None, demo: false });
        a.positions.push(pos(Side::Buy, 1.0));
        let fund = HashMap::from([((Exchange::Binance, "BTCUSDT".to_string()), VenueFunding { rate: 0.0, interval_h: 8.0, next_ms: 1_000_000 })]);
        assert_eq!(funding_due(&mut a, &fund, 0).len(), 1);
        assert!(funding_due(&mut a, &fund, 1_000).is_empty());
        // size change: debounced 60 s from the last fetch
        a.positions[0].qty = 2.0;
        assert!(funding_due(&mut a, &fund, 30_000).is_empty());
        assert_eq!(funding_due(&mut a, &fund, 60_000).len(), 1);
        // 20 s after the settlement, then the next one (stale listed time rolled forward 8h)
        assert!(funding_due(&mut a, &fund, 1_019_000).is_empty());
        assert_eq!(funding_due(&mut a, &fund, 1_020_000).len(), 1);
        assert_eq!(a.funding_paid.values().next().unwrap().due, 1_000_000 + 8 * 3_600_000 + 20_000);
        // closed: slot dropped
        a.positions.clear();
        assert!(funding_due(&mut a, &fund, 1_030_000).is_empty() && a.funding_paid.is_empty());
    }

    #[test]
    fn cross_liq_follows_other_positions_pnl() {
        let mut a = Account::default();
        let ex = Exchange::Binance;
        let p = |sym: &str, side, qty, entry, liq| Position { ex, symbol: sym.into(), side, qty, entry, mark: entry, liq, upnl: 0.0, lev: 10.0, margin: 0.0, cross: Some(true) };
        a.positions.push(p("SOLUSDT", Side::Buy, 10.0, 100.0, Some(50.0)));
        a.positions.push(p("ETHUSDT", Side::Sell, 2.0, 3000.0, Some(4000.0)));
        // SOL +1 => +10 equity: the short ETH liq rises by 10 / 2, SOL's own liq is unchanged
        apply(&mut a, ex, E::Mark { symbol: "SOLUSDT".into(), mark: 101.0 });
        assert_eq!(a.positions[0].liq, Some(50.0));
        assert_eq!(a.positions[1].liq, Some(4005.0));
        // cross margin follows mark: 101 * 10 / 10
        assert_eq!(a.positions[0].margin, 101.0);
        // ETH +10 => short loses 20: SOL's long liq rises by 20 / 10
        apply(&mut a, ex, E::Mark { symbol: "ETHUSDT".into(), mark: 3010.0 });
        assert_eq!(a.positions[0].liq, Some(52.0));
    }

    #[test]
    fn pushes_merge_into_account_state() {
        let mut a = Account::default();
        let ex = Exchange::Binance;
        // REST snapshot row with fields a push does not carry
        a.positions.push(Position { liq: Some(80.0), lev: 10.0, margin: 50.0, mark: 101.0, ..pos(Side::Buy, 1.0) });
        // a push with the same size keeps liq/margin; a resized one drops them (they belonged to the
        // old position): liq until the refetch, margin recomputed at mark; short added alongside
        apply(&mut a, ex, E::Position { p: pos(Side::Buy, 1.0), one_way: false });
        assert_eq!((a.positions[0].liq, a.positions[0].margin), (Some(80.0), 50.0));
        apply(&mut a, ex, E::Position { p: pos(Side::Buy, 2.0), one_way: false });
        apply(&mut a, ex, E::Position { p: pos(Side::Sell, 1.0), one_way: false });
        assert_eq!(a.positions.len(), 2);
        let long = a.positions.iter().find(|p| p.side == Side::Buy).unwrap();
        assert_eq!((long.qty, long.liq, long.lev, long.mark, long.margin), (2.0, None, 10.0, 101.0, 20.2));
        // mark drives upnl on both sides
        apply(&mut a, ex, E::Mark { symbol: "BTCUSDT".into(), mark: 110.0 });
        let upnl: Vec<f64> = a.positions.iter().map(|p| p.upnl).collect();
        assert!(upnl.contains(&20.0) && upnl.contains(&-10.0), "{upnl:?}");
        // a one-way zero row clears the symbol on either side
        apply(&mut a, ex, E::Position { p: pos(Side::Buy, 0.0), one_way: true });
        apply(&mut a, ex, E::Position { p: pos(Side::Sell, 0.0), one_way: true });
        assert!(a.positions.is_empty());
        // orders upsert by id and leave on done
        let o = OpenOrder { ex, symbol: "BTCUSDT".into(), id: "7".into(), side: Side::Buy, price: 99.0, qty: 1.0, filled: 0.0, kind: "LIMIT".into(), tif: String::new(), reduce_only: false, ts: 0, pos: None, client_id: None, trigger: None };
        apply(&mut a, ex, E::Order(o.clone()));
        apply(&mut a, ex, E::Order(OpenOrder { filled: 0.5, ..o }));
        assert_eq!(a.orders.len(), 1);
        assert_eq!(a.orders[0].filled, 0.5);
        apply(&mut a, ex, E::OrderDone { id: "7".into() });
        assert!(a.orders.is_empty());
        // option orders: upsert while open, removed when not; another venue's same id stays
        let d = Exchange::Deribit;
        let oo = OpenOrder { ex: d, symbol: "BTC-6NOV26-100000-P".into(), id: "ETH-1".into(), side: Side::Buy, price: 0.0125, qty: 1.0, filled: 0.0, kind: "limit".into(), tif: String::new(), reduce_only: false, ts: 0, pos: None, client_id: None, trigger: None };
        a.opt_orders.push(OpenOrder { ex: Exchange::Bybit, ..oo.clone() });
        apply(&mut a, d, E::OptOrder { o: oo.clone(), open: true });
        apply(&mut a, d, E::OptOrder { o: OpenOrder { filled: 0.1, ..oo.clone() }, open: true });
        assert_eq!(a.opt_orders.iter().filter(|x| x.ex == d).map(|x| x.filled).collect::<Vec<_>>(), vec![0.1]);
        apply(&mut a, d, E::OptOrder { o: oo, open: false });
        assert_eq!(a.opt_orders.iter().map(|x| x.ex).collect::<Vec<_>>(), vec![Exchange::Bybit]);
    }

    fn wait(cid: &str) -> TpSlWait {
        TpSlWait::new(Exchange::Binance, &OrderReq { symbol: "BTCUSDT".into(), pos: Side::Buy, close: false, kind: trade::Kind::Market, qty: 1.0, client_id: Some(cid.into()), attach: None },
            trade::tpsl::Attach { tp: Some(120.0), sl: Some(90.0), trigger: trade::tpsl::Trigger::Mark }, 0).unwrap()
    }
    fn order(id: &str, cid: Option<&str>, filled: f64) -> OpenOrder {
        OpenOrder { ex: Exchange::Binance, symbol: "BTCUSDT".into(), id: id.into(), side: Side::Buy, price: 99.0, qty: 1.0, filled, kind: "LIMIT".into(), tif: String::new(), reduce_only: false, ts: 0, pos: None, client_id: cid.map(String::from), trigger: None }
    }
    fn fired(acts: &[WaitAct]) -> usize { acts.iter().filter(|a| matches!(a, WaitAct::Fire(_))).count() }

    #[test]
    fn tpsl_wait_fires_once_on_its_own_fill() {
        let ex = Exchange::Binance;
        let mut a = Account::default();
        a.tpsl_wait.push(wait("t1al0"));
        // the venue id comes with the order's push, matched by our client id
        assert!(wait_touch(&mut a, ex, &E::Order(order("55", Some("t1al0"), 0.0)), 1).is_empty());
        assert_eq!(a.tpsl_wait[0].order_id.as_deref(), Some("55"));
        // a partial fill: waits for the position, then fires once
        wait_touch(&mut a, ex, &E::Order(order("55", None, 0.4)), 2);
        assert!(settle(&mut a, 3).is_empty());
        a.positions.push(pos(Side::Buy, 0.4));
        let acts = settle(&mut a, 4);
        assert_eq!(fired(&acts), 1);
        assert!(matches!(&acts[0], WaitAct::Fire(w) if w.tp == Some(120.0) && w.sl == Some(90.0)));
        assert!(a.tpsl_wait.is_empty() && settle(&mut a, 5).is_empty());
    }

    #[test]
    fn tpsl_wait_drops_when_its_order_ends_unfilled() {
        let ex = Exchange::Binance;
        let mut a = Account::default();
        a.tpsl_wait.push(wait("t1al0"));
        wait_touch(&mut a, ex, &E::Order(order("55", Some("t1al0"), 0.0)), 1);
        // done without a known fill: one lookup, never two
        let acts = wait_touch(&mut a, ex, &E::OrderDone { id: "55".into() }, 2);
        assert!(matches!(&acts[..], [WaitAct::Check(w)] if w.client_id == "t1al0"));
        assert!(wait_touch(&mut a, ex, &E::OrderDone { id: "55".into() }, 3).is_empty());
        resolve(&mut a, &wait("t1al0"), Ok(Some(trade::Found::Done { id: "55".into(), filled: 0.0, status: "CANCELED".into() })), 4);
        assert!(a.tpsl_wait.is_empty());
        assert!(a.log.back().is_some_and(|l| l.1.contains("TP/SL dropped") && l.1.contains("CANCELED")));
        // a market order that filled: the lookup says so and the position is there
        a.tpsl_wait.push(wait("t1bl0"));
        a.positions.push(pos(Side::Buy, 1.0));
        resolve(&mut a, &wait("t1bl0"), Ok(Some(trade::Found::Done { id: "56".into(), filled: 1.0, status: "FILLED".into() })), 5);
        assert_eq!(fired(&settle(&mut a, 6)), 1);
        // a lookup that fails drops it with a note
        a.tpsl_wait.push(wait("t1cl0"));
        resolve(&mut a, &wait("t1cl0"), Err(anyhow::anyhow!("timeout")), 7);
        assert!(a.tpsl_wait.is_empty());
    }

    #[test]
    fn tpsl_wait_ignores_other_orders_and_growth() {
        let ex = Exchange::Binance;
        let mut a = Account::default();
        a.tpsl_wait.push(wait("t1al0"));
        wait_touch(&mut a, ex, &E::Order(order("55", Some("t1al0"), 0.0)), 1);
        // another order on the symbol fills and ends, the position grows: nothing fires, nothing is asked
        assert!(wait_touch(&mut a, ex, &E::Order(order("77", Some("other"), 0.5)), 2).is_empty());
        assert!(wait_touch(&mut a, ex, &E::OrderDone { id: "77".into() }, 3).is_empty());
        assert!(wait_touch(&mut a, Exchange::Bybit, &E::OrderDone { id: "55".into() }, 3).is_empty());
        a.positions.push(pos(Side::Buy, 0.5));
        assert!(settle(&mut a, 4).is_empty());
        assert_eq!(a.tpsl_wait.len(), 1);
        // entries without a fill expire after a day
        assert!(settle(&mut a, 86_400_001).is_empty() && a.tpsl_wait.is_empty());
    }

    #[test]
    fn tpsl_wait_restored_rearms_while_resting_else_drops() {
        let ex = Exchange::Binance;
        let mut a = Account::default();
        let mut w = wait("t1al0");
        w.order_id = Some("55".into());
        // settings.json round trip: what matters survives, the runtime flags start over
        let mut back: TpSlWait = serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert!(!back.armed && back.order_id.as_deref() == Some("55") && back.client_id == "t1al0");
        back.restored = true;
        a.tpsl_wait.push(back.clone());
        // before the venue's snapshot nothing happens, even with a position on screen
        a.positions.push(pos(Side::Buy, 1.0));
        assert!(settle(&mut a, 10).is_empty());
        // snapshot: the order rests no more: dropped with a notice, never set on whatever position is there now
        assert!(rearm(&mut a, ex, 11).is_empty());
        assert!(a.tpsl_wait.is_empty() && a.log.back().is_some_and(|l| l.1.contains("dropped after the restart")));
        // still resting: re-armed, and its fill later sets it
        a.tpsl_wait.push(back);
        a.orders.push(order("55", Some("t1al0"), 0.0));
        assert!(rearm(&mut a, ex, 12).is_empty());
        assert!(a.tpsl_wait[0].armed && !a.tpsl_wait[0].restored);
        wait_touch(&mut a, ex, &E::Order(order("55", Some("t1al0"), 1.0)), 13);
        assert_eq!(fired(&settle(&mut a, 14)), 1);
    }

    #[test]
    fn answers_for_switched_keys_are_dropped() {
        let mut a = Account::default();
        let ex = Exchange::Bybit;
        let real = Keys { key: "k".into(), secret: "s".into(), extra: None, demo: false };
        assert!(!same_keys(&a, ex, &real), "no keys now");
        a.keys.insert(ex, real.clone());
        assert!(same_keys(&a, ex, &real) && !same_keys(&a, Exchange::Okx, &real));
        // demo switched on, or other keys saved, while the request was out
        a.keys.insert(ex, Keys { demo: true, ..real.clone() });
        assert!(!same_keys(&a, ex, &real));
        a.keys.insert(ex, Keys { key: "k2".into(), ..real.clone() });
        assert!(!same_keys(&a, ex, &real));
    }

    #[test]
    fn lost_option_answers_read_unknown() {
        let mut a = Account::default();
        assert!(!note_opt(&mut a, "x", Ok("1".into())) && a.log.back().unwrap().1 == "OK x id 1");
        assert!(!note_opt(&mut a, "x", Err(anyhow::anyhow!("deribit private/buy: not_enough_funds (10009)"))) && a.log.back().unwrap().1.starts_with("FAIL x"));
        // a reply that could not be read: it may have filled
        assert!(note_opt(&mut a, "x", Err(anyhow::anyhow!("deribit private/buy: HTTP 502: <html>"))));
        assert!(a.log.back().is_some_and(|l| l.1.starts_with("UNKNOWN x") && l.1.ends_with("check held options before retrying") && !l.2));
    }

    #[test]
    fn day_pnl_rolls_at_local_midnight_and_shifts_on_transfer() {
        let mut a = Account::default();
        let ex = Exchange::Bybit;
        a.keys.insert(ex, Keys { key: "k".into(), secret: "s".into(), extra: None, demo: false });
        let day = 86_400_000;
        let eq = |a: &mut Account, e: f64| a.balances.insert(ex, trade::Balance { equity: e, ..Default::default() });
        assert_eq!(day_pnl(&mut a, 10 * day, 0), None);
        eq(&mut a, 1000.0);
        assert_eq!(day_pnl(&mut a, 10 * day + 1, 0), Some(0.0));
        eq(&mut a, 900.0);
        assert_eq!(day_pnl(&mut a, 10 * day + 2, 0), Some(-100.0));
        // 200 USDT moved in from the funding account is not profit
        eq(&mut a, 1100.0);
        shift_day(&mut a, ex, "FUND", "UNIFIED", "USDT", 200.0);
        assert_eq!(day_pnl(&mut a, 10 * day + 3, 0), Some(-100.0));
        // UTC+8: local midnight comes 8 h before UTC midnight, then a new baseline
        assert_eq!(day_pnl(&mut a, 11 * day - 8 * 3_600_000 - 1, 8 * 3_600_000), Some(-100.0));
        assert_eq!(day_pnl(&mut a, 11 * day - 8 * 3_600_000, 8 * 3_600_000), Some(0.0));
        // a venue without keys does not count
        a.balances.insert(Exchange::Okx, trade::Balance { equity: 5.0, ..Default::default() });
        assert_eq!(day_pnl(&mut a, 11 * day, 8 * 3_600_000), Some(0.0));
        // nor does keyed Deribit, whose coin collateral moves with the coin
        a.keys.insert(Exchange::Deribit, Keys { key: "k".into(), secret: "s".into(), extra: None, demo: false });
        a.balances.insert(Exchange::Deribit, trade::Balance { equity: 5000.0, ..Default::default() });
        day_pnl(&mut a, 11 * day + 1, 8 * 3_600_000);
        a.balances.insert(Exchange::Deribit, trade::Balance { equity: 4000.0, ..Default::default() });
        assert_eq!(day_pnl(&mut a, 11 * day + 2, 8 * 3_600_000), Some(0.0));
    }

    #[test]
    fn place_guard_blocks_before_send() {
        let mut a = Account::default();
        let ex = Exchange::Binance;
        a.limits = depth::risk::Limits { max_order_usdt: 150.0, band_bps: 100.0, ..Default::default() };
        a.positions.push(Position { mark: 100.0, ..pos(Side::Buy, 1.0) });
        a.modes.insert((ex, "BTCUSDT".into()), Some(Mode::OneWay));
        let o = |kind, qty| OrderReq { symbol: "BTCUSDT".into(), pos: Side::Sell, close: false, kind, qty, client_id: None, attach: None };
        // a one-way sell of 2 against the long closes 1 first: 100 USDT new exposure passes
        let (c, r) = risk_ctx(&mut a, ex, &o(trade::Kind::Market, 2.0), 0.0, 0, 0);
        assert_eq!((c.mark, c.held_usdt, r), (Some(100.0), 100.0, 1.0));
        assert!(risk_gate(&mut a, ex, &o(trade::Kind::Market, 2.0), 100.0).is_ok());
        assert!(risk_gate(&mut a, ex, &o(trade::Kind::Market, 3.0), 100.0).unwrap_err().contains("above the 150"));
        // the band is judged on the venue price the order was priced from
        let lim = |p| trade::Kind::Limit { price: p, tif: trade::Tif::Gtc };
        assert!(risk_gate(&mut a, ex, &o(lim(102.0), 0.1), 100.0).is_err());
        assert!(risk_gate(&mut a, ex, &o(lim(102.0), 0.1), 101.5).is_ok());
        // a hedge account reduces nothing; a close is never stopped
        a.modes.insert((ex, "BTCUSDT".into()), Some(Mode::Hedge));
        assert!(risk_gate(&mut a, ex, &o(trade::Kind::Market, 2.0), 100.0).is_err());
        assert!(risk_gate(&mut a, ex, &OrderReq { close: true, ..o(trade::Kind::Market, 50.0) }, 100.0).is_ok());
    }

    fn leg(ex: Exchange, cid: &str, qty: f64) -> depth::route::Leg {
        depth::route::Leg { ex, req: OrderReq { symbol: "BTCUSDT".into(), pos: Side::Buy, close: false, kind: trade::Kind::Market, qty, client_id: Some(cid.into()), attach: None },
            ref_px: 100.0, mode: Mode::OneWay, est_px: 100.0, est_fee: 0.0, slip_bps: 0.0, avail_after: 0.0, fx: 1.0 }
    }

    #[test]
    fn plan_run_resolves_unknown_leg_from_push_by_client_id() {
        let mut a = Account::default();
        a.record_plan(&[leg(Exchange::Binance, "t1al0", 1.0), leg(Exchange::Bybit, "t1al1", 2.0)]);
        a.set_leg("t1al0", &LegState::Unknown);
        a.unknown.push((Exchange::Binance, "t1al0".into()));
        // another venue's push with the same id, or an order without one, changes nothing
        found_by_push(&mut a, Exchange::Bybit, &E::Order(order("9", Some("t1al0"), 0.0)));
        found_by_push(&mut a, Exchange::Binance, &E::Order(order("9", None, 0.0)));
        assert_eq!(a.plans[0].legs[0].state, LegState::Unknown);
        found_by_push(&mut a, Exchange::Binance, &E::Order(order("55", Some("t1al0"), 0.0)));
        assert_eq!(a.plans[0].legs[0].state, LegState::Live("55".into()));
        assert!(a.unknown.is_empty() && a.log.back().is_some_and(|l| l.1.contains("after all")));
        // a leg that answered keeps its id
        a.set_leg("t1al1", &LegState::Ok("77".into()));
        found_by_push(&mut a, Exchange::Bybit, &E::Order(OpenOrder { ex: Exchange::Bybit, ..order("77", Some("t1al1"), 0.0) }));
        assert_eq!(a.plans[0].legs[1].state, LegState::Ok("77".into()));
        // ids for orders without one never repeat
        assert_ne!(new_cid(), new_cid());
        assert!(new_cid().len() <= 36);
    }

    #[test]
    fn retry_remainder_only_when_nothing_unknown() {
        let mut a = Account::default();
        a.record_plan(&[leg(Exchange::Binance, "a", 1.0), leg(Exchange::Bybit, "b", 2.0), leg(Exchange::Okx, "c", 0.5)]);
        assert_eq!(remainder(&a.plans[0]), None);
        a.set_leg("a", &LegState::Ok("1".into()));
        a.set_leg("b", &LegState::Failed("insufficient margin".into()));
        a.set_leg("c", &LegState::Unknown);
        assert_eq!(remainder(&a.plans[0]), None);
        a.set_leg("c", &LegState::Failed("not placed (no answer)".into()));
        assert_eq!(remainder(&a.plans[0]), Some(2.5));
        a.set_leg("b", &LegState::Live("2".into()));
        a.set_leg("c", &LegState::Filled);
        assert_eq!(remainder(&a.plans[0]), None);
        // at most ten plans are kept
        for _ in 0..12 { a.record_plan(&[leg(Exchange::Binance, "x", 1.0)]); }
        assert_eq!(a.plans.len(), 10);
    }

    #[test]
    fn kill_plan_lists_every_venue_step() {
        let mut a = Account::default();
        let k = Keys { key: "k".into(), secret: "s".into(), extra: None, demo: false };
        a.keys.insert(Exchange::Bybit, k.clone());
        a.keys.insert(Exchange::Binance, k);
        a.orders.push(order("1", None, 0.0));
        a.orders.push(order("2", None, 0.0));
        a.positions.push(pos(Side::Buy, 1.0));
        a.positions.push(Position { ex: Exchange::Bybit, ..pos(Side::Sell, 2.0) });
        a.tpsl_wait.push(wait("t1al0"));
        a.algos.push(AlgoJob { id: 1, ex: Exchange::Bybit, symbol: "BTCUSDT".into(), buy: true, close: false, total: 1.0, sent: 0.0, slices: 2, done: 0, started_ms: 0, end_ms: 1, status: "running".into(), cancelled: false, venue_id: None });
        // a venue without keys is not touched
        a.orders.push(OpenOrder { ex: Exchange::Okx, ..order("3", None, 0.0) });
        assert_eq!(kill_plan(&a), vec![(Exchange::Binance, 2, 0, 1, 1, (0, 0)), (Exchange::Bybit, 0, 0, 1, 1, (0, 0))]);
        // options are never touched, and the report says so on every option venue (not ok while any are there)
        let d = Exchange::Deribit;
        a.keys.insert(d, Keys { key: "k".into(), secret: "s".into(), extra: None, demo: false });
        a.opt_orders.push(OpenOrder { ex: d, ..order("4", None, 0.0) });
        a.opts.push(trade::OptPos { ex: Exchange::Bybit, symbol: "BTC-6NOV26-60000-P-USDT".into(), base: "BTC".into(), expiry: "6NOV26".into(), strike: 60000.0, call: false,
            side: Side::Buy, qty: 1.0, avg: 0.0, mark: 0.0, upnl: 0.0, delta: 0.0, gamma: 0.0, vega: 0.0, theta: 0.0 });
        assert_eq!(kill_plan(&a).iter().map(|v| (v.0, v.5)).collect::<Vec<_>>(), vec![(Exchange::Binance, (0, 0)), (Exchange::Bybit, (0, 1)), (d, (1, 0))]);
        assert_eq!(kill_opts_line(&a, d), Some(("options not touched by the kill switch: 1 resting option orders, 0 held options left as they are".into(), false)));
        assert!(kill_opts_line(&a, Exchange::Binance).is_none());
        a.opts.clear();
        assert!(kill_opts_line(&a, Exchange::Bybit).is_some_and(|l| l.1));
    }

    #[test]
    fn kill_closes_capped_first_then_the_rest_at_market() {
        let capped = vec![(OrderReq { symbol: "BTCUSDT".into(), pos: Side::Buy, close: true, kind: trade::Kind::Limit { price: 99.9, tif: trade::Tif::Ioc }, qty: 0.5, client_id: Some("t1kl0".into()), attach: None }, 100.0)];
        let other = Position { symbol: "ETHUSDT".into(), mark: 0.0, entry: 50.0, ..pos(Side::Sell, 3.0) };
        // the venue holds 0.6 of the capped symbol (more than the screen knew) and an ETH short
        let (closes, limited) = kill_closes(&[pos(Side::Buy, 0.6), other.clone(), pos(Side::Sell, 0.0)], &capped);
        assert!(limited && closes.len() == 2);
        assert_eq!((closes[0].0.qty, closes[0].0.kind, closes[0].0.close, closes[0].1), (0.6, capped[0].0.kind, true, 100.0));
        assert_eq!((closes[1].0.symbol.as_str(), closes[1].0.kind, closes[1].0.pos, closes[1].0.close, closes[1].1), ("ETHUSDT", trade::Kind::Market, Side::Sell, true, 50.0));
        // the IOC left 0.2: that goes at market; the ETH short (market) is not sent twice
        let rest = kill_rest(&[pos(Side::Buy, 0.2), other], &capped);
        assert_eq!(rest.len(), 1);
        assert_eq!((rest[0].0.qty, rest[0].0.kind, rest[0].0.close), (0.2, trade::Kind::Market, true));
        assert!(kill_rest(&[], &capped).is_empty());
    }

    #[test]
    fn reverse_one_way_is_one_order_of_2x() {
        let r = reverse_reqs(Some(Mode::OneWay), &pos(Side::Buy, 0.3));
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].pos, r[0].close, r[0].qty, r[0].side(), r[0].kind), (Side::Sell, false, 0.6, Side::Sell, trade::Kind::Market));
    }

    #[test]
    fn reverse_hedge_is_close_then_open() {
        for mode in [Some(Mode::Hedge), None] {
            let r = reverse_reqs(mode, &pos(Side::Sell, 2.0));
            assert_eq!(r.len(), 2);
            // close the short (a buy), then open a long of the same size (a buy)
            assert_eq!((r[0].pos, r[0].close, r[0].qty, r[0].side()), (Side::Sell, true, 2.0, Side::Buy));
            assert_eq!((r[1].pos, r[1].close, r[1].qty, r[1].side()), (Side::Buy, false, 2.0, Side::Buy));
        }
    }

    #[test]
    fn borrow_rate_reads_only_when_an_hour_old() {
        let cache = HashMap::from([("BTC".to_string(), (0.1, 1_000_000)), ("USDT".to_string(), (0.2, 1_000_000 - BORROW_TTL_MS))]);
        // BTC is fresh, USDT is over an hour old, ETH was never read
        assert_eq!(stale_borrow(&cache, &["BTC", "USDT", "ETH"], 1_000_000 + 1_000), vec!["USDT".to_string(), "ETH".to_string()]);
        assert_eq!(stale_borrow(&cache, &["BTC"], 1_000_000 + BORROW_TTL_MS - 1), Vec::<String>::new());
        assert_eq!(stale_borrow(&cache, &["BTC"], 1_000_000 + BORROW_TTL_MS), vec!["BTC".to_string()]);
    }

    #[test]
    fn rest_snapshots_merge_into_pushed_positions() {
        let ex = Exchange::Kraken;
        let mut a = Account::default();
        let pushed = Position { ex, liq: Some(80.0), lev: 10.0, margin: 50.0, mark: 101.0, cross: Some(true), ..pos(Side::Buy, 1.0) };
        a.positions.push(pushed);
        a.positions.push(Position { ex: Exchange::Bybit, ..pos(Side::Buy, 3.0) });
        // Kraken REST row: mark 0, liq None, margin 0; another venue's row is untouched
        replace_positions(&mut a, ex, vec![Position { ex, upnl: 2.0, ..pos(Side::Buy, 1.0) }]);
        let k = a.positions.iter().find(|p| p.ex == ex).unwrap();
        assert_eq!((k.mark, k.liq, k.margin, k.lev, k.cross, k.upnl), (101.0, Some(80.0), 50.0, 10.0, Some(true), 2.0));
        assert_eq!(a.positions.iter().filter(|p| p.ex == Exchange::Bybit).map(|p| p.qty).collect::<Vec<_>>(), vec![3.0]);
        // a position closed meanwhile is gone after the snapshot
        replace_positions(&mut a, ex, vec![]);
        assert!(a.positions.iter().all(|p| p.ex != ex));
        // only Binance refetches after a push without a liquidation price
        let p = |qty| Position { ex, ..pos(Side::Buy, qty) };
        assert!(!wants_liq_refetch(Exchange::Kraken, &p(1.0)) && !wants_liq_refetch(Exchange::Bybit, &p(1.0)));
        assert!(wants_liq_refetch(Exchange::Binance, &p(1.0)));
        assert!(!wants_liq_refetch(Exchange::Binance, &p(0.0)));
        assert!(!wants_liq_refetch(Exchange::Binance, &Position { liq: Some(1.0), ..p(1.0) }));
    }

    #[test]
    fn wallet_push_keeps_risk_fields_it_omits() {
        let mut a = Account::default();
        let ex = Exchange::Bybit;
        let full = trade::Balance { equity: 1000.0, available: 800.0, uni_mmr: Some(3.0), mm_rate: Some(0.05), maint_margin: Some(50.0), adj_equity: Some(990.0), dexs: vec![] };
        apply(&mut a, ex, E::Wallet(full));
        // a push with totals only: equity / available replace, the risk fields stay
        apply(&mut a, ex, E::Wallet(trade::Balance { equity: 900.0, available: 700.0, ..Default::default() }));
        let b = &a.balances[&ex];
        assert_eq!((b.equity, b.available, b.uni_mmr, b.mm_rate, b.maint_margin, b.adj_equity), (900.0, 700.0, Some(3.0), Some(0.05), Some(50.0), Some(990.0)));
        // a push that carries them replaces
        apply(&mut a, ex, E::Wallet(trade::Balance { equity: 900.0, available: 700.0, mm_rate: Some(0.07), adj_equity: Some(880.0), ..Default::default() }));
        let b = &a.balances[&ex];
        assert_eq!((b.mm_rate, b.adj_equity, b.maint_margin), (Some(0.07), Some(880.0), Some(50.0)));
        // stream down / liquidation notices are logged, not state
        assert!(!apply(&mut a, ex, E::Down));
        assert!(!apply(&mut a, ex, E::Liquidated { symbol: "BTCUSDT".into(), side: Side::Buy, qty: 1.0, price: 90.0 }));
    }
}

/// A REST read skipped because the core server's snapshot covers that venue-market (never logged as an error).
#[derive(Debug)]
struct FromServer;
impl std::fmt::Display for FromServer { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("from the core server") } }
impl std::error::Error for FromServer {}

async fn unless<T>(skip: bool, limit: Duration, f: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    if skip { Err(FromServer.into()) } else { tokio::time::timeout(limit, f).await? }
}

fn log_fetch(e: &anyhow::Error, what: &str) { if !e.is::<FromServer>() { eprintln!("[tickers {what}] {e:#}") } }

/// The server's snapshot of (ex, market) is usable when fresh and carrying 24 h volumes (OKX's rows hold mark /
/// OI only until the collector streams a ticker channel for it: REST then).
fn server_covers(server: &HashMap<(Exchange, Market), (i64, Vec<ServerTicker>)>, ex: Exchange, m: Market, now: i64) -> bool {
    server.get(&(ex, m)).is_some_and(|(at, rows)| now - *at <= 120_000 && rows.iter().any(|r| r.row.quote_vol > 0.0))
}

/// Every USDT/USDC-quoted base on the major venues (Binance futures + spot, Bybit linear, OKX swaps,
/// Hyperliquid with its HIP-3 dexes, Bitget, Gate and MEXC perps), merged by base: price and 24h change from the first venue that lists it,
/// quote volume and open interest summed. A venue that fails, or is not read within `limit`, is skipped. In relay mode the core server's
/// `Tickers` rows (`server`, from `relay::Status`) stand in for the REST reads of the venue-markets they cover: the
/// server wins, those venues are not polled (what remains is tunneled REST at P3).
async fn all_tickers(server: &HashMap<(Exchange, Market), (i64, Vec<ServerTicker>)>, off: &std::collections::HashSet<Exchange>, limit: Duration) -> (Vec<Ticker>, HashMap<(Exchange, String), VenueFunding>) {
    use depth::{num, ws};
    let ok = |b: &str| !b.is_empty() && !b.contains('_') && !b.contains('-') && b.is_ascii();
    let unify = depth::hunter::unify;
    let hl_req = serde_json::json!({"type": "metaAndAssetCtxs"});
    let mut fund: HashMap<(Exchange, String), VenueFunding> = HashMap::new();
    let now = now_ms();
    // a venue switched off in the status bar is never asked; one the server covers is read from its rows
    let have = |ex: Exchange, m: Market| off.contains(&ex) || server_covers(server, ex, m, now);
    // Binance: rates and next times for all perps; intervals other than 8h are listed in fundingInfo
    let (pi, fi) = tokio::join!(unless(have(Exchange::Binance, Market::Perp), limit, ws::get_json("https://fapi.binance.com/fapi/v1/premiumIndex")),
        unless(have(Exchange::Binance, Market::Perp), limit, ws::get_json("https://fapi.binance.com/fapi/v1/fundingInfo")));
    let mut bin_iv: HashMap<String, f64> = HashMap::new();
    if let Ok(v) = fi { for x in v.as_array().into_iter().flatten() { if let Some(s) = x["symbol"].as_str() { bin_iv.insert(s.into(), num(&x["fundingIntervalHours"])); } } }
    if let Ok(v) = pi {
        for x in v.as_array().into_iter().flatten() {
            if let Some(s) = x["symbol"].as_str() {
                fund.insert((Exchange::Binance, s.into()), VenueFunding { rate: num(&x["lastFundingRate"]), interval_h: bin_iv.get(s).copied().filter(|h| *h > 0.0).unwrap_or(8.0), next_ms: num(&x["nextFundingTime"]) as i64 });
            }
        }
    }
    // Bybit, OKX and Hyperliquid as the Hunter scanner last read them (every 15-30 s while it runs);
    // Binance spot is read here and shared with it
    let url = |s: Src| s.url();
    let (bf, bs, by, ox, hl, h3) = tokio::join!(
        unless(have(Exchange::Binance, Market::Perp), limit, ws::get_json("https://fapi.binance.com/fapi/v1/ticker/24hr")),
        unless(have(Exchange::Binance, Market::Spot), limit, shared(url(Src::BinanceSpot), 0, ws::get_json(url(Src::BinanceSpot)))),
        unless(have(Exchange::Bybit, Market::Perp), limit, shared(url(Src::BybitPerp), 90_000, ws::get_json(url(Src::BybitPerp)))),
        unless(have(Exchange::Okx, Market::Perp), limit, shared(url(Src::OkxPerp), 90_000, ws::get_json(url(Src::OkxPerp)))),
        unless(have(Exchange::Hyperliquid, Market::Perp), limit, shared(url(Src::HlPerp), 90_000, ws::post_json(url(Src::HlPerp), &hl_req))),
        unless(have(Exchange::Hyperliquid, Market::Perp), limit, shared("hyperliquid hip-3", 90_000, depth::ex::hyperliquid::hip3_ctxs())),
    );
    let (bg, gt, mx, oo, mm) = tokio::join!(
        unless(have(Exchange::Bitget, Market::Perp), limit, shared(url(Src::BitgetPerp), 90_000, ws::get_json(url(Src::BitgetPerp)))),
        unless(off.contains(&Exchange::Gate), limit, shared(url(Src::GatePerp), 90_000, ws::get_json(url(Src::GatePerp)))),
        unless(off.contains(&Exchange::Mexc), limit, shared(url(Src::MexcPerp), 90_000, ws::get_json(url(Src::MexcPerp)))),
        unless(have(Exchange::Okx, Market::Perp), limit, shared(url(Src::OkxOi), 90_000, ws::get_json(url(Src::OkxOi)))),
        // contract sizes (MEXC OI is in contracts): 2 MB, read once an hour
        unless(off.contains(&Exchange::Mexc), limit, shared(url(Src::MexcMeta), 3_600_000, ws::get_json(url(Src::MexcMeta)))),
    );
    // OKX oiCcy and MEXC contractSize per native symbol
    let okx_oi: HashMap<String, f64> = oo.iter().flat_map(|(_, v)| v["data"].as_array().cloned().unwrap_or_default())
        .filter_map(|x| Some((x["instId"].as_str()?.to_string(), num(&x["oiCcy"])))).collect();
    let mexc_ct: HashMap<String, f64> = mm.iter().flat_map(|(_, v)| v["data"].as_array().cloned().unwrap_or_default())
        .filter_map(|x| Some((x["symbol"].as_str()?.to_string(), num(&x["contractSize"])))).collect();
    if let Ok(v) = &bf { binance_oi(v).await; }
    let bin_oi = BIN_OI.lock().unwrap().1.clone();
    // (venue, base, last, change %, quote vol, high, low, base vol, OI in base units, hourly funding)
    let mut rows: Vec<(Exchange, String, f64, f64, f64, f64, f64, f64, f64, Option<f64>)> = vec![];
    let mut push = |ex: Exchange, base: &str, last: f64, chg: f64, vol: f64, hi: f64, lo: f64, bvol: f64, oi: f64, fh: Option<f64>| if ok(base) && last > 0.0 { rows.push((ex, base.to_string(), last, chg, vol, hi, lo, bvol, oi, fh)); };
    let bin_fh = |sym: &str| fund.get(&(Exchange::Binance, sym.to_string())).map(|f| f.rate / f.interval_h);
    match bf {
        Ok(v) => for x in v.as_array().into_iter().flatten() {
            if let Some(s) = x["symbol"].as_str() {
                if let Some(b) = s.strip_suffix("USDT") { push(Exchange::Binance, b, num(&x["lastPrice"]), num(&x["priceChangePercent"]), num(&x["quoteVolume"]), num(&x["highPrice"]), num(&x["lowPrice"]), num(&x["volume"]), bin_oi.get(s).copied().unwrap_or(0.0), bin_fh(s)); }
            }
        },
        Err(e) => log_fetch(&e, "binance futures"),
    }
    match bs {
        // MINI has no change percent: derive it from the open
        Ok((_, v)) => for x in v.as_array().into_iter().flatten() {
            if let Some(b) = x["symbol"].as_str().and_then(|s| s.strip_suffix("USDT")) {
                let (l, o) = (num(&x["lastPrice"]), num(&x["openPrice"]));
                push(Exchange::Binance, b, l, if o > 0.0 { (l / o - 1.0) * 100.0 } else { 0.0 }, num(&x["quoteVolume"]), num(&x["highPrice"]), num(&x["lowPrice"]), num(&x["volume"]), 0.0, None);
            }
        },
        Err(e) => log_fetch(&e, "binance spot"),
    }
    match by {
        Ok((_, v)) => for x in v["result"]["list"].as_array().into_iter().flatten() {
            if let Some(sym) = x["symbol"].as_str() {
                if !x["fundingRate"].is_null() && x["fundingRate"] != "" {
                    fund.insert((Exchange::Bybit, sym.into()), VenueFunding { rate: num(&x["fundingRate"]), interval_h: { let h = num(&x["fundingIntervalHour"]); if h > 0.0 { h } else { 8.0 } }, next_ms: num(&x["nextFundingTime"]) as i64 });
                }
            }
            if let Some(b) = x["symbol"].as_str().and_then(|s| s.strip_suffix("USDT")).and_then(|b| unify(Exchange::Bybit, b)) { 
                // `openInterest` counts both sides
                let oi = depth::opt_num(&x["singleOpenInterest"]).unwrap_or(num(&x["openInterest"]) / 2.0);
                let h = num(&x["fundingIntervalHour"]);
                push(Exchange::Bybit, &b, num(&x["lastPrice"]), num(&x["price24hPcnt"]) * 100.0, num(&x["turnover24h"]), num(&x["highPrice24h"]), num(&x["lowPrice24h"]), num(&x["volume24h"]), oi,
                    depth::opt_num(&x["fundingRate"]).filter(|_| h > 0.0).map(|r| r / h));
            }
        },
        Err(e) => log_fetch(&e, "bybit"),
    }
    match ox {
        Ok((_, v)) => for x in v["data"].as_array().into_iter().flatten() {
            let id = x["instId"].as_str().unwrap_or_default();
            if let Some(b) = id.strip_suffix("-USDT-SWAP").and_then(|b| unify(Exchange::Okx, b)) {
                let (l, o) = (num(&x["last"]), num(&x["open24h"]));
                // volCcy24h and oiCcy are in base units for USDT swaps
                push(Exchange::Okx, &b, l, if o > 0.0 { (l / o - 1.0) * 100.0 } else { 0.0 }, num(&x["volCcy24h"]) * l, num(&x["high24h"]), num(&x["low24h"]), num(&x["volCcy24h"]), okx_oi.get(id).copied().unwrap_or(0.0), None);
            }
        },
        Err(e) => log_fetch(&e, "okx"),
    }
    for r in [hl, h3] { match r {
        Ok((_, v)) => {
            let names = v[0]["universe"].as_array().cloned().unwrap_or_default();
            for (u, c) in names.iter().zip(v[1].as_array().into_iter().flatten()) {
                let (l, p) = (num(&c["markPx"]), num(&c["prevDayPx"]));
                // Hyperliquid funds hourly
                if let Some(b) = u["name"].as_str().and_then(|b| unify(Exchange::Hyperliquid, b)) {
                    fund.insert((Exchange::Hyperliquid, format!("{b}USDT")), VenueFunding { rate: num(&c["funding"]), interval_h: 1.0, next_ms: (depth::now_ms() / 3_600_000 + 1) * 3_600_000 });
                    push(Exchange::Hyperliquid, &b, l, if p > 0.0 { (l / p - 1.0) * 100.0 } else { 0.0 }, num(&c["dayNtlVlm"]), 0.0, 0.0, num(&c["dayBaseVlm"]), num(&c["openInterest"]), depth::opt_num(&c["funding"]));
                }
            }
        }
        Err(e) => log_fetch(&e, "hyperliquid"),
    } }
    match bg {
        Ok((_, v)) => for x in v["data"].as_array().into_iter().flatten() {
            if let Some(b) = x["symbol"].as_str().and_then(|s| s.strip_suffix("USDT")).and_then(|b| unify(Exchange::Bitget, b)) {
                push(Exchange::Bitget, &b, num(&x["lastPr"]), num(&x["change24h"]) * 100.0, num(&x["quoteVolume"]), num(&x["high24h"]), num(&x["low24h"]), num(&x["baseVolume"]), num(&x["holdingAmount"]), None);
            }
        },
        Err(e) => log_fetch(&e, "bitget"),
    }
    match gt {
        Ok((_, v)) => for x in v.as_array().into_iter().flatten() {
            if let Some(b) = x["contract"].as_str().and_then(|s| s.strip_suffix("_USDT")).and_then(|b| unify(Exchange::Gate, b)) {
                push(Exchange::Gate, &b, num(&x["last"]), num(&x["change_percentage"]), num(&x["volume_24h_quote"]), num(&x["high_24h"]), num(&x["low_24h"]), num(&x["volume_24h_base"]), num(&x["total_size"]) * num(&x["quanto_multiplier"]), None);
            }
        },
        Err(e) => log_fetch(&e, "gate"),
    }
    match mx {
        // volume24 is in contracts: base volume from the quote amount
        Ok((_, v)) => for x in v["data"].as_array().into_iter().flatten() {
            let sym = x["symbol"].as_str().unwrap_or_default();
            if let Some(b) = sym.strip_suffix("_USDT").and_then(|b| unify(Exchange::Mexc, b)) {
                let (l, q) = (num(&x["lastPrice"]), num(&x["amount24"]));
                let oi = num(&x["holdVol"]) * mexc_ct.get(sym).copied().unwrap_or(0.0);
                push(Exchange::Mexc, &b, l, num(&x["riseFallRate"]) * 100.0, q, num(&x["high24Price"]), num(&x["lower24Price"]), if l > 0.0 { q / l } else { 0.0 }, oi, None);
            }
        },
        Err(e) => log_fetch(&e, "mexc"),
    }
    // the server's rows for the venue-markets it covers: the venues' own 24 h numbers, funding hourly already
    for ((ex, m), (_, rows)) in server.iter().filter(|((ex, m), _)| have(*ex, *m)) {
        let perp = *m == Market::Perp;
        for t in rows {
            let r = &t.row;
            if !matches!(&*t.quote, "USDT" | "USDC") { continue }
            let Some(b) = unify(*ex, &t.base) else { continue };
            let last = if r.last > 0.0 { r.last } else { r.mark };
            let chg = if r.open24h > 0.0 && last > 0.0 { (last / r.open24h - 1.0) * 100.0 } else { 0.0 };
            let fh = (perp && r.funding != 0.0).then_some(r.funding);
            if perp && r.funding_hours > 0 && r.funding != 0.0 {
                let key = if *ex == Exchange::Hyperliquid { format!("{b}USDT") } else { t.symbol.to_string() };
                fund.insert((*ex, key), VenueFunding { rate: r.funding * f64::from(r.funding_hours), interval_h: f64::from(r.funding_hours), next_ms: r.next_funding_ms });
            }
            push(*ex, &b, last, chg, r.quote_vol, r.high, r.low, r.vol, if perp { r.oi } else { 0.0 }, fh);
        }
    }
    let mut by_base: std::collections::HashMap<String, Ticker> = Default::default();
    for (ex, b, last, chg, vol, hi, lo, bvol, oi, fh) in rows {
        let t = by_base.entry(b.clone()).or_insert(Ticker { base: b, last, chg_pct: chg, quote_vol: 0.0, high: hi, low: lo, base_vol: 0.0, per: vec![], oi_usd: 0.0, funding_h: None });
        t.quote_vol += vol;
        t.base_vol += bvol;
        let oi = if oi.is_finite() && oi > 0.0 { oi * last } else { 0.0 };
        t.oi_usd += oi;
        if t.funding_h.is_none() { t.funding_h = fh; }
        if t.high <= 0.0 { t.high = hi; t.low = lo; }
        // Binance futures and spot share one entry
        match t.per.iter_mut().find(|s| s.ex == ex) {
            Some(s) => { s.vol += vol; s.oi_usd += oi; if s.funding_h.is_none() { s.funding_h = fh; } }
            None => t.per.push(Share { ex, vol, oi_usd: oi, funding_h: fh }),
        }
    }
    let mut t: Vec<Ticker> = by_base.into_values().collect();
    t.sort_by(|a, b| b.quote_vol.total_cmp(&a.quote_vol));
    (t, fund)
}

/// Binance perp open interest (symbol -> base units) and the rotation cursor: Binance has no all-symbol OI,
/// so each minute's poll reads `BIN_OI_BATCH` symbols (weight 1 each) in volume order, round and round.
/// ponytail: about 15 minutes for a full lap; a per-symbol stream if the picker needs it live
static BIN_OI: Mutex<(usize, std::collections::BTreeMap<String, f64>)> = Mutex::new((0, std::collections::BTreeMap::new()));
const BIN_OI_BATCH: usize = 40;

async fn binance_oi(tickers: &serde_json::Value) {
    let mut syms: Vec<(f64, String)> = tickers.as_array().into_iter().flatten()
        .filter_map(|x| Some((depth::num(&x["quoteVolume"]), x["symbol"].as_str().filter(|s| s.ends_with("USDT"))?.to_string()))).collect();
    if syms.is_empty() { return; }
    syms.sort_by(|a, b| b.0.total_cmp(&a.0));
    let start = BIN_OI.lock().unwrap().0 % syms.len();
    let mut set = tokio::task::JoinSet::new();
    for (_, s) in syms.iter().cycle().skip(start).take(BIN_OI_BATCH.min(syms.len())) {
        let s = s.clone();
        set.spawn(async move { (depth::ws::get_json(&format!("https://fapi.binance.com/fapi/v1/openInterest?symbol={s}")).await.ok().map(|v| depth::num(&v["openInterest"])), s) });
    }
    let got = set.join_all().await;
    let mut g = BIN_OI.lock().unwrap();
    g.0 = start + BIN_OI_BATCH;
    for (oi, s) in got { if let Some(oi) = oi.filter(|o| *o > 0.0) { g.1.insert(s, oi); } }
}

/// The newest all-symbol payloads read by the picker's minute poll (`all_tickers`) or the Hunter
/// scanner, by URL (HIP-3: a name, its payload joins several requests), so neither fetches what the other just did: (URL, read at ms, payload).
static SHARED: Mutex<Vec<(&'static str, i64, Arc<serde_json::Value>)>> = Mutex::new(Vec::new());

fn peek(url: &str, max_age: i64) -> Option<(i64, Arc<serde_json::Value>)> {
    SHARED.lock().unwrap().iter().find(|x| x.0 == url && now_ms() - x.1 <= max_age).map(|x| (x.1, x.2.clone()))
}

/// `url`'s payload at most `max_age` ms old: the shared copy, else `fetch` (kept for the other poller).
async fn shared(url: &'static str, max_age: i64, fetch: impl std::future::Future<Output = anyhow::Result<serde_json::Value>>) -> anyhow::Result<(i64, Arc<serde_json::Value>)> {
    if let Some(x) = peek(url, max_age) { return Ok(x); }
    let v = Arc::new(fetch.await?);
    let at = now_ms();
    let mut g = SHARED.lock().unwrap();
    g.retain(|x| x.0 != url);
    g.push((url, at, v.clone()));
    Ok((at, v))
}

/// Live last / 24h change between REST refreshes: Binance futures leads `all_tickers`, so its
/// all-market mini ticker (changed symbols, 1/s, no weight) updates the same rows in place.
fn mini_to_picker(tickers: &Mutex<Vec<Ticker>>, v: &serde_json::Value) {
    let num = depth::num;
    let upd: HashMap<&str, &serde_json::Value> = v.as_array().into_iter().flatten()
        .filter_map(|x| Some((x["s"].as_str()?.strip_suffix("USDT")?, x))).collect();
    for t in tickers.lock().unwrap().iter_mut() {
        let Some(x) = upd.get(t.base.as_str()) else { continue };
        let (c, o) = (num(&x["c"]), num(&x["o"]));
        if c > 0.0 && o > 0.0 { t.last = c; t.chg_pct = (c / o - 1.0) * 100.0; t.high = num(&x["h"]); t.low = num(&x["l"]); }
    }
}

/// The picker's own mini-ticker stream, while the Hunter scanner (whose Binance stream carries it) is off.
/// ponytail: always on (~a few KB/s deflated); gate on the picker being open if bandwidth matters
fn picker_mini(tickers: Arc<Mutex<Vec<Ticker>>>) -> impl std::future::Future<Output = ()> {
    depth::ws::run(depth::ws::Spec::new("binance tickers", "wss://fstream.binance.com/market/ws/!miniTicker@arr"), move |f| {
        let depth::ws::Frame::Text(s) = f else { return };
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) { mini_to_picker(&tickers, &v); }
    })
}

/// The Hunter's REST polls per venue: (payload, every n slots of 15 s). One request per slot, so a
/// venue never sees two at once nor more than one every 15 s; meta (funding intervals, contract
/// sizes, TradFi flags) first, then hourly. Perps every 30 s (Hyperliquid 15 s), spot every 60 s, OKX OI and funding and MEXC funding every 2 min.
const HUNT_JOBS: [(Exchange, &[(Src, u32)]); 6] = [
    (Exchange::Bybit, &[(Src::BybitInfo, 240), (Src::BybitPerp, 2), (Src::BybitSpot, 4)]),
    (Exchange::Okx, &[(Src::OkxInfo, 240), (Src::OkxPerp, 2), (Src::OkxOi, 8), (Src::OkxFunding, 8), (Src::OkxSpot, 4)]),
    (Exchange::Bitget, &[(Src::BitgetMeta, 240), (Src::BitgetPerp, 2), (Src::BitgetSpot, 4)]),
    (Exchange::Gate, &[(Src::GateMeta, 240), (Src::GatePerp, 2), (Src::GateSpot, 4)]),
    (Exchange::Mexc, &[(Src::MexcMeta, 240), (Src::MexcPerp, 2), (Src::MexcFunding, 8)]),
    (Exchange::Hyperliquid, &[(Src::HlPerp, 1)]),
];
/// Binance perps: all-market mini tickers (price, 24 h volume), mark prices every 3 s (funding;
/// the 1 s variant is three times the bytes for a rate that moves slowly) and liquidations.
const HUNT_BINANCE: &str = "wss://fstream.binance.com/market/stream?streams=!miniTicker@arr/!markPrice@arr/!forceOrder@arr";

fn hunt_alive(hunt: &Mutex<Hunt>, ex: Exchange, err: Option<String>) {
    let mut h = hunt.lock().unwrap();
    let e = h.venue.entry(ex).or_default();
    if err.is_none() { e.0 = now_ms(); }
    e.1 = err;
}

/// Starts the scanner on `rt`: one polling task per REST venue (2 s apart), Binance's all-market
/// streams (they also keep the picker's prices live), the liquidation feeds of OKX (all swaps), Bybit
/// (every USDT perp) and Gate (all contracts), Binance's REST extras (`hunt_binance`), the 5 s
/// rebuild that checks the alert rules, and the operator-type score: each finished hour stored,
/// scores from the stored hours, and 30 days of Binance (else Bybit) 1h klines for every coin above the
/// volume floor still collecting. Venues switched off in the status bar are left out.
fn spawn_hunter(rt: &tokio::runtime::Runtime, off: &std::collections::HashSet<Exchange>, scan: Arc<Mutex<Scan>>, hunt: Arc<Mutex<Hunt>>,
    tickers: Arc<Mutex<Vec<Ticker>>>, funding: Arc<Mutex<HashMap<(Exchange, String), VenueFunding>>>, relay: Arc<Mutex<depth::relay::Status>>, ctx: eframe::egui::Context) {
    use depth::hunter::{liqs, parse};
    for (i, (ex, jobs)) in HUNT_JOBS.into_iter().filter(|j| !off.contains(&j.0)).enumerate() {
        // P3: the scanner's REST waits behind chart history (P1); Hyperliquid's 1,200 weight a minute was spent here
        // and history loads queued 30 s at a time (123 waits in one session, 2026-11-03)
        rt.spawn(depth::ws::with_prio(depth::ws::Prio::P3, hunt_venue(ex, jobs, Duration::from_millis(2_000 * i as u64), scan.clone(), hunt.clone(), relay.clone())));
    }
    let binance = !off.contains(&Exchange::Binance);
    if binance {
        let (scan, hunt) = (scan.clone(), hunt.clone());
        rt.spawn(depth::ws::run(depth::ws::Spec::new("hunter binance", HUNT_BINANCE), move |f| {
            let depth::ws::Frame::Text(s) = f else { return };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return };
            let (d, stream) = (&v["data"], v["stream"].as_str().unwrap_or_default());
            if stream == "!miniTicker@arr" { mini_to_picker(&tickers, d); }
            {
                let mut sc = scan.lock().unwrap();
                match stream {
                    "!miniTicker@arr" => { let t = parse(Src::BinanceMini, d, &mut sc.meta); sc.ingest(now_ms(), t); }
                    "!markPrice@arr" => { let t = parse(Src::BinanceMark, d, &mut sc.meta); sc.ingest(now_ms(), t); }
                    "!forceOrder@arr" => for (b, ts, usd) in liqs(Exchange::Binance, d, &sc.meta) { sc.liq(b, ts, usd); },
                    _ => return,
                }
            }
            hunt_alive(&hunt, Exchange::Binance, None);
        }));
    }
    if !off.contains(&Exchange::Okx) {
        let scan = scan.clone();
        let sub = serde_json::json!({"op": "subscribe", "args": [{"channel": "liquidation-orders", "instType": "SWAP"}]}).to_string();
        let spec = depth::ws::Spec::new("hunter okx", "wss://ws.okx.com:8443/ws/v5/public").ping(Duration::from_secs(25), "ping").sub(sub);
        rt.spawn(depth::ws::run(spec, move |f| {
            let depth::ws::Frame::Text(s) = f else { return };
            // "pong" and the subscribe ack carry no data
            let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return };
            if v["arg"]["channel"] != "liquidation-orders" || v["data"].is_null() { return; }
            let mut sc = scan.lock().unwrap();
            for (b, ts, usd) in liqs(Exchange::Okx, &v, &sc.meta) { sc.liq(b, ts, usd); }
        }));
    }
    if !off.contains(&Exchange::Bybit) {
        // allLiquidation.<symbol> for every USDT perp on one connection (851 topics in 3 requests of 300 are accepted;
        // the limit is 21 000 characters of args per request): the symbols come from the ticker payload
        // the Bybit poll shares, and listings that appear later are subscribed as they show up
        let known: Arc<Mutex<std::collections::HashSet<String>>> = Default::default();
        let (tx, rx) = unbounded_channel::<String>();
        let sub = |c: &[String]| serde_json::json!({"op": "subscribe", "args": c}).to_string();
        let k = known.clone();
        let spec = depth::ws::Spec::new("hunter bybit liq", "wss://stream.bybit.com/v5/public/linear").ping(Duration::from_secs(20), r#"{"op":"ping"}"#)
            .dynamic(move || k.lock().unwrap().iter().cloned().collect::<Vec<_>>().chunks(300).map(sub).collect(), rx);
        let scan = scan.clone();
        rt.spawn(depth::ws::run(spec, move |f| {
            let depth::ws::Frame::Text(s) = f else { return };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return };
            if !v["topic"].as_str().is_some_and(|t| t.starts_with("allLiquidation.")) { return; }
            let mut sc = scan.lock().unwrap();
            for (b, ts, usd) in liqs(Exchange::Bybit, &v, &sc.meta) { sc.liq(b, ts, usd); }
        }));
        rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(20));
            loop {
                tick.tick().await;
                let Some((_, v)) = peek(Src::BybitPerp.url(), i64::MAX) else { continue };
                let new: Vec<String> = {
                    let k = known.lock().unwrap();
                    v["result"]["list"].as_array().into_iter().flatten().filter_map(|x| x["symbol"].as_str()).filter(|s| s.ends_with("USDT") && !s.contains('-'))
                        .map(|s| format!("allLiquidation.{s}")).filter(|t| !k.contains(t)).collect()
                };
                if new.is_empty() { continue; }
                known.lock().unwrap().extend(new.iter().cloned());
                for c in new.chunks(300) { let _ = tx.send(sub(c)); }
            }
        });
    }
    if !off.contains(&Exchange::Gate) {
        // every contract: "!all" is accepted on futures.public_liquidates
        let sub = r#"{"time":0,"channel":"futures.public_liquidates","event":"subscribe","payload":["!all"]}"#;
        let spec = depth::ws::Spec::new("hunter gate liq", "wss://fx-ws.gateio.ws/v4/ws/usdt").ping(Duration::from_secs(10), r#"{"time":0,"channel":"futures.ping"}"#).sub(sub);
        let scan = scan.clone();
        rt.spawn(depth::ws::run(spec, move |f| {
            let depth::ws::Frame::Text(s) = f else { return };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return };
            if v["channel"] != "futures.public_liquidates" || v["event"] != "update" { return; }
            let mut sc = scan.lock().unwrap();
            for (b, ts, usd) in liqs(Exchange::Gate, &v, &sc.meta) { sc.liq(b, ts, usd); }
        }));
    }
    // set when the klines bootstrap stored hours: score again
    let boot =Arc::new(std::sync::atomic::AtomicBool::new(false));
    if binance { rt.spawn(hunt_binance(scan.clone(), hunt.clone(), boot.clone())); }
    if !off.contains(&Exchange::Bybit) { rt.spawn(hunt_bybit(hunt.clone(), boot.clone())); }
    rt.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        let (mut cool, mut spot_at, mut gap_seen) = (HashMap::new(), 0, std::collections::HashSet::new());
        // operator-type scores: finished hours wait in `fresh` until the next scoring job (blocking
        // pool, at most one a minute) writes them, then scores every coin from the stored hours
        let scores: Arc<Mutex<HashMap<String, Op>>> = Default::default();
        let (mut rec_hour, mut fresh, mut rescore, mut scored_at) = (now_ms() / 3_600_000 * 3_600_000, vec![], true, 0i64);
        let mut job: Option<tokio::task::JoinHandle<()>> = None;
        for n in 0u64.. {
            tick.tick().await;
            let now = now_ms();
            rescore |= boot.swap(false, std::sync::atomic::Ordering::Relaxed);
            // the first scores half a minute in, once the contract lists (listing dates) have come
            let due = n >= 6 && rescore && now - scored_at >= 60_000 && job.as_ref().is_none_or(|j| j.is_finished());
            // Binance spot is the picker's minute poll; Binance funding intervals come from its funding map
            let spot = peek(Src::BinanceSpot.url(), 120_000).filter(|x| binance && x.0 > spot_at);
            let hours: Vec<(String, f64)> = if n % 12 == 0 {
                funding.lock().unwrap().iter().filter(|((e, _), _)| *e == Exchange::Binance).map(|((_, s), f)| (s.clone(), f.interval_h)).collect()
            } else { vec![] };
            let (mut rows, listed) = {
                let mut sc = scan.lock().unwrap();
                for (s, h) in hours { sc.meta.hours.insert((Exchange::Binance, s), h); }
                if let Some((at, v)) = spot { spot_at = at; let t = parse(Src::BinanceSpot, &v, &mut sc.meta); sc.ingest(at, t); }
                // the hour before this one, two minutes in (a sample past its end has arrived)
                let hour = now / 3_600_000 * 3_600_000;
                if hour > rec_hour && now - hour >= 120_000 { rec_hour = hour; fresh.extend(sc.hour_bars(hour - 3_600_000)); rescore = true; }
                (sc.rows(now), due.then(|| sc.meta.listed.clone()))
            };
            if let Some(listed) = listed.filter(|_| !rows.is_empty()) {
                let (bars, s, prune) = (std::mem::take(&mut fresh), scores.clone(), scored_at == 0);
                let vols: HashMap<String, (f64, f64)> = rows.iter().map(|r| (r.base.clone(), r.ps24)).collect();
                (rescore, scored_at) = (false, now);
                job = Some(tokio::task::spawn_blocking(move || {
                    depth::db::hunt_put(&bars);
                    if prune { depth::db::hunt_prune(now - 35 * 86_400_000); }
                    let stored = depth::db::hunt_get(now - 30 * 86_400_000);
                    *s.lock().unwrap() = depth::hunter::op_scores(&stored, &vols, &listed, now);
                }));
            }
            { let s = scores.lock().unwrap(); for r in rows.iter_mut() { r.op = s.get(&r.base).cloned(); } }
            let (rules, notify) = { let h = hunt.lock().unwrap(); (h.alerts, h.notify) };
            let lines: Vec<(String, String)> = depth::hunter::check(&rules, &rows, now, &mut cool, &mut gap_seen).iter().map(|(r, k)| (r.base.clone(), alert_line(r, k))).collect();
            // the rules decide what lands in the page's log; system notifications are their own switch (Settings)
            if notify { notify_hits(&lines); }
            let mut h = hunt.lock().unwrap();
            for (b, s) in lines { h.log.push_back((now, b, s)); if h.log.len() > 200 { h.log.pop_front(); } }
            (h.rows, h.at) = (Arc::new(rows), now);
            h.ver += 1;
            drop(h);
            ctx.request_repaint();
        }
    });
}

/// The coin whose hourly history to load next: still collecting (under 7 days stored), above the
/// page's volume floor (the big coins only when shown), listed where `on` says, not yet tried this run;
/// the page's top rows first, then the largest.
fn klines_next(h: &Hunt, done: &std::collections::HashSet<String>, on: impl Fn(&Row) -> bool) -> Option<String> {
    h.rows.iter().filter(|r| r.vol24 >= h.alerts.min_vol && (h.alerts.majors || !depth::hunter::is_major(&r.base)) && !done.contains(&r.base) && on(r) && matches!(r.op, Some(Op::Collecting(_))))
        .max_by(|a, b| h.want.contains(&a.base).cmp(&h.want.contains(&b.base)).then(a.vol24.total_cmp(&b.vol24))).map(|r| r.base.clone())
}

/// Bybit 1h klines (30 days) of the coins Binance does not list, one request every 2 s, each coin once per run.
async fn hunt_bybit(hunt: Arc<Mutex<Hunt>>, boot: Arc<std::sync::atomic::AtomicBool>) {
    let mut done = std::collections::HashSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        let next = { let h = hunt.lock().unwrap(); klines_next(&h, &done, |r| r.venues.contains(&Exchange::Bybit) && !r.venues.contains(&Exchange::Binance)) };
        let Some(b) = next else { continue };
        done.insert(b.clone());
        let Some(sym) = depth::alias::venue_base(Exchange::Bybit, Market::Perp, &b) else { continue };
        match depth::ws::get_json(&format!("https://api.bybit.com/v5/market/kline?category=linear&symbol={sym}USDT&interval=60&limit=720")).await {
            Ok(v) => {
                let bars: Vec<_> = depth::hunter::bybit_kline_bars(&v, now_ms()).into_iter().map(|x| (Exchange::Bybit, b.clone(), x)).collect();
                let _ = tokio::task::spawn_blocking(move || depth::db::hunt_put(&bars)).await;
                boot.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => eprintln!("[hunter bybit klines {b}] {e:#}"),
        }
    }
}

/// The Hunter's own Binance REST calls: one at a time, one request every 2 s at most. Each tick sends
/// the first that is due: the contract list (its TradFi flags; hourly), 1h klines of a coin still
/// collecting hours (`klines_next`; each coin once per run), or the 5 min open-interest history of a
/// top-row coin (about once a minute each; Binance has no all-symbol OI, the other venues' OI comes in bulk).
async fn hunt_binance(scan: Arc<Mutex<Scan>>, hunt: Arc<Mutex<Hunt>>, boot: Arc<std::sync::atomic::AtomicBool>) {
    let (mut done, mut info_due) = (std::collections::HashSet::new(), std::time::Instant::now());
    let mut oi_at: HashMap<String, std::time::Instant> = HashMap::new();
    let mut n = 0u32;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        if std::time::Instant::now() >= info_due {
            // a failed read is tried again in a minute
            info_due = std::time::Instant::now() + Duration::from_secs(60);
            match depth::ws::get_json_slow(Src::BinanceInfo.url(), 40).await {
                Ok(v) => {
                    info_due = std::time::Instant::now() + Duration::from_secs(3600);
                    let mut sc = scan.lock().unwrap();
                    depth::hunter::parse(Src::BinanceInfo, &v, &mut sc.meta);
                    sc.ingest(now_ms(), vec![]);
                }
                Err(e) => eprintln!("[hunter binance info] {e:#}"),
            }
            continue;
        }
        n += 1;
        let (next, oi) = {
            let h = hunt.lock().unwrap();
            let on_binance = |b: &String| h.rows.iter().any(|r| &r.base == b && r.venues.contains(&Exchange::Binance));
            // the longest unread first (never read: first)
            let oi = h.want.iter().filter(|b| on_binance(b) && oi_at.get(*b).is_none_or(|t| t.elapsed() >= Duration::from_secs(60))).min_by_key(|b| oi_at.get(*b).copied()).cloned();
            (klines_next(&h, &done, |r| r.venues.contains(&Exchange::Binance)), oi)
        };
        // while the bootstrap runs the two take turns: the OI history keeps coming at half the rate
        let (next, oi) = if next.is_some() && oi.is_some() { if n % 2 == 0 { (next, None) } else { (None, oi) } } else { (next, oi) };
        if let Some(b) = oi {
            oi_at.insert(b.clone(), std::time::Instant::now());
            match depth::ws::get_json(&format!("https://fapi.binance.com/futures/data/openInterestHist?symbol={b}USDT&period=5m&limit=13")).await {
                Ok(v) => scan.lock().unwrap().oi_hist(Exchange::Binance, &b, depth::hunter::oi_points(&v)),
                Err(e) => eprintln!("[hunter binance oi {b}] {e:#}"),
            }
            continue;
        }
        let Some(b) = next else { continue };
        done.insert(b.clone());
        match depth::ws::get_json(&format!("https://fapi.binance.com/fapi/v1/klines?symbol={b}USDT&interval=1h&limit=720")).await {
            Ok(v) => {
                let bars: Vec<_> = depth::hunter::kline_bars(&v, now_ms()).into_iter().map(|x| (Exchange::Binance, b.clone(), x)).collect();
                let _ = tokio::task::spawn_blocking(move || depth::db::hunt_put(&bars)).await;
                boot.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Err(e) => eprintln!("[hunter klines {b}] {e:#}"),
        }
    }
}

/// The venue-market a scanner payload describes (its meta / contract-list payloads: None).
fn src_market(src: Src) -> Option<(Exchange, Market)> {
    Some(match src {
        Src::BybitPerp => (Exchange::Bybit, Market::Perp), Src::BybitSpot => (Exchange::Bybit, Market::Spot),
        Src::OkxPerp | Src::OkxOi | Src::OkxFunding => (Exchange::Okx, Market::Perp), Src::OkxSpot => (Exchange::Okx, Market::Spot),
        Src::BitgetPerp => (Exchange::Bitget, Market::Perp), Src::BitgetSpot => (Exchange::Bitget, Market::Spot),
        Src::HlPerp => (Exchange::Hyperliquid, Market::Perp),
        _ => return None,
    })
}

/// The scanner's ticks from the core server's snapshot of (ex, market); None when it has no fresh one with
/// volumes (the venue's REST poll then runs as before, through the tunnel in relay mode).
fn server_ticks(relay: &Mutex<depth::relay::Status>, ex: Exchange, m: Market) -> Option<Vec<depth::hunter::Tick>> {
    let st = relay.lock().unwrap();
    if !server_covers(&st.tickers, ex, m, now_ms()) { return None }
    let perp = m == Market::Perp;
    let pos = |x: f64| (x > 0.0).then_some(x);
    Some(st.tickers[&(ex, m)].1.iter().filter(|t| matches!(&*t.quote, "USDT" | "USDC")).filter_map(|t| {
        let r = &t.row;
        Some(depth::hunter::Tick { ex, spot: !perp, base: depth::hunter::unify(ex, &t.base)?, px: if r.last > 0.0 { r.last } else { r.mark },
            qvol: pos(r.quote_vol), bvol: pos(r.vol), oi: pos(r.oi).filter(|_| perp), fund: (perp && r.funding != 0.0).then_some(r.funding) })
    }).collect())
}

/// One venue's polls (`HUNT_JOBS`): each 15 s slot sends the most overdue payload's request, if any is due. A
/// payload the core server's snapshot covers is read from it instead (no request); the meta payloads stay REST.
async fn hunt_venue(ex: Exchange, jobs: &'static [(Src, u32)], delay: Duration, scan: Arc<Mutex<Scan>>, hunt: Arc<Mutex<Hunt>>, relay: Arc<Mutex<depth::relay::Status>>) {
    tokio::time::sleep(delay).await;
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut due = vec![0u32; jobs.len()];
    let hl_body = serde_json::json!({"type": "metaAndAssetCtxs"});
    for n in 0u32.. {
        tick.tick().await;
        let Some(i) = (0..jobs.len()).filter(|&i| due[i] <= n).min_by_key(|&i| due[i]) else { continue };
        let (src, every) = jobs[i];
        if let Some(ticks) = src_market(src).and_then(|(e, m)| server_ticks(&relay, e, m)) {
            due[i] = n + every;
            scan.lock().unwrap().ingest(now_ms(), ticks);
            hunt_alive(&hunt, ex, None);
            continue;
        }
        let r = match src {
            // shared with the picker's minute poll (all_tickers)
            Src::BybitPerp | Src::OkxPerp => shared(src.url(), 14_000, depth::ws::get_json(src.url())).await,
            Src::HlPerp => shared(src.url(), 14_000, depth::ws::post_json(src.url(), &hl_body)).await,
            // all-contract lists: up to 1.4 MB, uncompressed on Gate
            Src::GateMeta | Src::BitgetMeta | Src::MexcMeta | Src::BybitInfo | Src::OkxInfo => depth::ws::get_json_slow(src.url(), 40).await.map(|v| (now_ms(), Arc::new(v))),
            _ => depth::ws::get_json(src.url()).await.map(|v| (now_ms(), Arc::new(v))),
        };
        // a failed read is tried again within a minute, a meta one too
        due[i] = n + if r.is_ok() { every } else { every.min(4) };
        let err = match r {
            Ok((at, v)) => { let mut sc = scan.lock().unwrap(); let t = depth::hunter::parse(src, &v, &mut sc.meta); sc.ingest(at, t); None }
            Err(e) => { eprintln!("[hunter {ex:?}] {e:#}"); Some(format!("{e:#}")) }
        };
        hunt_alive(&hunt, ex, err);
    }
}

/// One alert's text: the numbers behind the rules crossed ("5m +6.20% · volume ×7.1").
fn alert_line(r: &Row, k: &[usize]) -> String {
    let t = crate::t;
    let mk = |spot: bool| if spot { "S" } else { "P" };
    k.iter().map(|&i| match i {
        0 => format!("{} {:+.2}%", t("hun.5m"), r.chg[0].unwrap_or(0.0)),
        1 => format!("{} ×{:.1}", t("hun.a_vol"), r.vmult.unwrap_or(0.0)),
        2 => r.fund.map(|(e, f)| format!("{} {:+.4}%/h ({e:?})", t("hun.a_fund"), f * 100.0)).unwrap_or_default(),
        _ => r.gap.map(|g| format!("{} {:.0} bp {:?} {} > {:?} {}", t("hun.a_gap"), g.bp, g.hi.0, mk(g.hi.1), g.lo.0, mk(g.lo.1))).unwrap_or_default(),
    }).collect::<Vec<_>>().join(" · ")
}

/// Hunter alerts as OS notifications: one per coin, or one summary when more than three cross at
/// once (sys::notify drops beyond 10 per 10 s); the page's log keeps every line.
fn notify_hits(lines: &[(String, String)]) {
    let t = crate::t;
    if lines.len() <= 3 {
        for (b, s) in lines { depth::sys::notify(&t("hun.alert_title").replace("{}", b), s); }
    } else {
        let coins: Vec<&str> = lines.iter().map(|x| x.0.as_str()).collect();
        depth::sys::notify(&t("hun.alert_many").replace("{}", &lines.len().to_string()), &coins.join(", "));
    }
}

#[cfg(test)]
mod hunter_live {
    use super::*;

    /// Live: the scanner alone, then its top rows. Not run by `cargo test`:
    /// `ALL_PROXY=socks5h://host:port cargo test -p t1-ui --release hunter_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hunter_live() {
        depth::ws::cli_proxy();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let hunt: Arc<Mutex<Hunt>> = Default::default();
        let scan: Arc<Mutex<Scan>> = Default::default();
        spawn_hunter(&rt, &Default::default(), scan.clone(), hunt.clone(), Default::default(), Default::default(), Default::default(), Default::default());
        let secs: u64 = std::env::var("HUNTER_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(75);
        // halfway the page would have sent its top rows: Binance's OI history is read for those
        std::thread::sleep(Duration::from_secs(secs / 2));
        {
            let mut h = hunt.lock().unwrap();
            let mut r: Vec<&Row> = h.rows.iter().filter(|r| r.venues.contains(&Exchange::Binance)).collect();
            r.sort_by(|a, b| b.vol24.total_cmp(&a.vol24));
            let want = r.iter().take(10).map(|r| r.base.clone()).collect();
            h.want = want;
        }
        std::thread::sleep(Duration::from_secs(secs - secs / 2));
        let h = hunt.lock().unwrap();
        {
            let sc = scan.lock().unwrap();
            println!("TradFi flagged: {} bases; rows named like one: {:?}", sc.meta.tradfi.len(), h.rows.iter().filter(|r| sc.meta.tradfi.contains(&r.base)).map(|r| &r.base).collect::<Vec<_>>());
        }
        let liq: Vec<f64> = h.rows.iter().filter_map(|r| r.liq15).collect();
        println!("liq15: {} rows with a feed, {} above 0, {:.0} USD in all; funding most extreme on MEXC for {} rows", liq.len(), liq.iter().filter(|x| **x > 0.0).count(), liq.iter().sum::<f64>(),
            h.rows.iter().filter(|r| r.fund.is_some_and(|f| f.0 == Exchange::Mexc)).count());
        println!("OI 1h known for {} rows; top-10 by volume with Binance: {:?}", h.rows.iter().filter(|r| r.oi_chg[1].is_some()).count(), h.want);
        let mut v: Vec<_> = h.venue.iter().collect();
        v.sort_by_key(|x| *x.0);
        for (e, (at, err)) in v { println!("{e:?}: last data {}s ago{}", (now_ms() - at) / 1000, err.as_ref().map(|e| format!(", last error: {e}")).unwrap_or_default()); }
        let o = |x: Option<f64>, d: usize| x.map_or("-".to_string(), |x| format!("{x:+.d$}"));
        let mut rows: Vec<&Row> = h.rows.iter().filter(|r| r.vol24 >= 5e6).collect();
        println!("{} rows, {} above 5M USD", h.rows.len(), rows.len());
        for (title, key) in [("24h volume", 0), ("cross-venue gap", 1), ("|hourly funding|", 2)] {
            rows.sort_by(|a, b| {
                let k = |r: &Row| match key { 0 => r.vol24, 1 => r.gap.map_or(0.0, |g| g.bp), _ => r.fund.map_or(0.0, |f| f.1.abs()) };
                k(b).total_cmp(&k(a))
            });
            println!("\ntop 10 by {title}:\n{:<10} {:>12} {:>7} {:>7} {:>7} {:>6} {:>9} {:>22} {:>7} {:>7} {:>9} {:>34} {:>14} venues", "coin", "price", "5m%", "15m%", "1h%", "volx", "vol24", "funding %/h", "oi15%", "oi1h%", "liq15", "gap", "lead");
            for r in rows.iter().take(10) {
                println!("{:<10} {:>12.6} {:>7} {:>7} {:>7} {:>6} {:>8.1}M {:>22} {:>7} {:>7} {:>9} {:>34} {:>14} {:?}{}", r.base, r.px, o(r.chg[0], 2), o(r.chg[1], 2), o(r.chg[2], 2), o(r.vmult, 1), r.vol24 / 1e6,
                    r.fund.map_or("-".into(), |(e, f)| format!("{:+.5} {e:?}", f * 100.0)), o(r.oi_chg[0], 2), o(r.oi_chg[1], 2), r.liq15.map_or("-".into(), |x| format!("{x:.0}")),
                    r.gap.map_or("-".into(), |g| format!("{:.1}bp {:?}{} > {:?}{}", g.bp, g.hi.0, if g.hi.1 { "S" } else { "P" }, g.lo.0, if g.lo.1 { "S" } else { "P" })),
                    r.lead.map_or("-".into(), |l| format!("{:?} {:.0}s", l.ex, l.secs)), r.venues, if r.odd.is_empty() { String::new() } else { format!(" odd {:?}", r.odd) });
            }
        }
    }
}
