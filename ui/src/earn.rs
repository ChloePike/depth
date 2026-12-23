//! Earn page (A40): where idle coins earn most. Relay mode reads the core server's CONTROL `Earn` (relay::Status.earn);
//! direct mode scans the venues itself on a one-thread runtime while the page is open (offers every 5 min, networks
//! every 6 h, public sources plus the Keychain's read keys). Shows the best split of an amount over the low-risk
//! offers (venue cap, `earn::allocate`), every offer of the coin, and the cheapest route between venues for the
//! amount (`earn::cheapest_grouped`). Read-only: nothing here subscribes, redeems or withdraws.
use super::{l, local_offset_ms, theme::*};
use depth::earn::{self, Grouped, Kind, Offer};
use depth::{now_ms, trade::Keys, Exchange};
use eframe::egui::{self, RichText, Ui};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const COINS: [&str; 4] = ["USDT", "USDC", "BTC", "ETH"];
const OFFERS: Duration = Duration::from_secs(300);
const NETWORKS: Duration = Duration::from_secs(6 * 3600);

/// One scan: (local ms, offers, grouped networks, notes).
#[derive(Default)]
struct Data { at: i64, offers: Vec<Offer>, chains: Vec<Grouped>, notes: Vec<String> }

pub struct EarnView {
    pub open: bool,
    coin: usize,
    amount: String,
    cap: f64,
    risky: bool,
    /// venues the user has no account on: left out of the split and the routes
    off: HashSet<Exchange>,
    data: Arc<Mutex<Data>>,
    /// the relay frame last converted (its receive ms)
    relay_at: i64,
    /// direct mode's scanner, alive while the page is open
    rt: Option<tokio::runtime::Runtime>,
}

/// A41: the Settings > API Keys "Earn" tab: the keys the core server holds and the form to give it one (never saved here:
/// sealed to the server, the fields cleared on send). The hosted list is asked once per `reset`.
#[derive(Default)]
pub struct HostedKeys { form: KeyForm, hosted: Arc<Mutex<Hosted>> }

impl HostedKeys {
    /// The keys the core server holds for Earn, and the form to give it one. Rules the server checks: the key's IP
    /// whitelist is the server's address only, no futures / margin / options, no withdrawals (they stay on this Mac:
    /// a compromised server can then move nothing out of the user's accounts).
    pub fn show(&mut self, ui: &mut Ui) {
        ui.label(RichText::new(l("Keys on the core server")).font(prop(15.0)).color(fg()));
        ui.label(RichText::new(l("An Earn-only key: IP whitelist = the core server's address only; no futures, margin, options or withdrawals. Sealed to the server before it leaves this Mac; nothing is saved here.")).font(prop(11.0)).color(mu()));
        {
            let mut h = self.hosted.lock().unwrap();
            if !h.asked && !h.busy { h.asked = true; drop(h); key_call(self.hosted.clone(), vec![], ui.ctx().clone()); }
        }
        let (venues, said, busy) = { let h = self.hosted.lock().unwrap(); (h.venues.clone(), h.said.clone(), h.busy) };
        ui.horizontal(|ui| {
            ui.label(RichText::new(l("Hosted")).color(mu()));
            if venues.is_empty() { ui.label(RichText::new(l("none")).color(mu())); }
            for e in &venues {
                ui.label(format!("{e:?}"));
                if ui.small_button(l("Remove")).clicked() && !busy { key_call(self.hosted.clone(), vec![(*e, None)], ui.ctx().clone()) }
            }
        });
        ui.horizontal(|ui| {
            for (i, e) in HOST_VENUES.iter().enumerate() { if ui.selectable_label(self.form.venue == i, format!("{e:?}")).clicked() { self.form.venue = i } }
            ui.add(egui::TextEdit::singleline(&mut self.form.key).hint_text(l("API key")).desired_width(160.0));
            ui.add(egui::TextEdit::singleline(&mut self.form.secret).hint_text(l("Secret")).password(true).desired_width(160.0));
            if HOST_VENUES[self.form.venue] == Exchange::Okx { ui.add(egui::TextEdit::singleline(&mut self.form.pass).hint_text(l("Passphrase")).password(true).desired_width(110.0)); }
            let ready = !busy && !self.form.key.trim().is_empty() && !self.form.secret.trim().is_empty();
            if ui.add_enabled(ready, egui::Button::new(l("Give the server this key"))).clicked() {
                let e = HOST_VENUES[self.form.venue];
                let pass = Some(self.form.pass.trim().to_string()).filter(|p| !p.is_empty());
                let k = Keys { key: self.form.key.trim().into(), secret: self.form.secret.trim().into(), extra: pass, demo: false };
                key_call(self.hosted.clone(), vec![(e, Some(k))], ui.ctx().clone());
                self.form = KeyForm { venue: self.form.venue, ..Default::default() };
            }
        });
        if busy { ui.label(RichText::new(l("asking the server")).color(mu())); } else if !said.is_empty() { ui.label(RichText::new(said).font(prop(12.0))); }
    }

    /// Ask the server again at the next `show` (the pane was left).
    pub fn reset(&mut self) { self.hosted.lock().unwrap().asked = false; }
}

/// A41: one Earn-only key typed for the server (Binance, Bybit, OKX).
#[derive(Default)]
struct KeyForm { venue: usize, key: String, secret: String, pass: String }

/// What the server said about hosted keys: the venues it holds, the last answer, a call in flight, asked once a page open.
#[derive(Default)]
struct Hosted { venues: Vec<Exchange>, said: String, busy: bool, asked: bool }

/// The venues the core server admits keys of (A41 stage 1).
const HOST_VENUES: [Exchange; 3] = [Exchange::Binance, Exchange::Bybit, Exchange::Okx];

/// A keys-socket call off the UI thread: `ops` empty = list. The result lands in `h` and repaints.
fn key_call(h: Arc<Mutex<Hosted>>, ops: Vec<(Exchange, Option<Keys>)>, ctx: egui::Context) {
    let (Some(cfg), Some(cred)) = (depth::relay::config(), depth::relay::credential()) else {
        let mut g = h.lock().unwrap();
        (g.said, g.busy) = (l("Set up the core server first (Settings > General > Core server)").into(), false);
        return;
    };
    h.lock().unwrap().busy = true;
    std::thread::spawn(move || {
        let r = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(anyhow::Error::from)
            .and_then(|rt| rt.block_on(depth::relay::keys(&cfg, &cred, &ops)));
        let mut g = h.lock().unwrap();
        g.busy = false;
        match r {
            Ok((venues, acks)) => {
                g.venues = venues;
                g.said = acks.iter().map(|a| {
                    let ex = Exchange::ALL.get(a.venue as usize).map(|e| format!("{e:?}")).unwrap_or_default();
                    if a.ok { format!("{ex}: {}", if a.perms.is_empty() { l("removed").to_string() } else { format!("{} ({})", l("hosted"), a.perms) }) } else { format!("{ex}: {}", a.error) }
                }).collect::<Vec<_>>().join("  ·  ");
            }
            Err(e) => g.said = format!("{e:#}"),
        }
        ctx.request_repaint();
    });
}

impl Default for EarnView {
    fn default() -> Self { EarnView { open: false, coin: 0, amount: "10000".into(), cap: 0.3, risky: false, off: HashSet::new(), data: Arc::default(), relay_at: 0, rt: None } }
}

/// Direct mode: offers and networks on their own clocks into `data`, one venue failing = a note.
async fn scan(data: Arc<Mutex<Data>>, keys: HashMap<Exchange, Keys>, ctx: egui::Context) {
    let coins: Vec<String> = COINS.iter().map(|c| c.to_string()).collect();
    let (mut nets, mut net_notes, mut nets_at) = (vec![], vec![], None::<std::time::Instant>);
    loop {
        if nets_at.is_none_or(|t| t.elapsed() >= NETWORKS) {
            let (mut got, mut notes) = (vec![], vec![]);
            for e in earn::VENUES { match earn::networks(e, keys.get(&e)).await { Ok(m) => got.push((e, m)), Err(err) => notes.push(format!("{err:#}")) } }
            if !got.is_empty() { (nets, net_notes) = (got, notes) }
            nets_at = Some(std::time::Instant::now());
        }
        let (offers, mut notes) = earn::scan(&[], |e| keys.get(&e).cloned()).await;
        notes.extend(net_notes.iter().cloned());
        // the relay form carries the chain groups: one path for both modes
        let (offers, chains) = earn::from_proto(&earn::to_proto(&offers, &nets, &coins, &["TRX".into()], vec![], 0, 0));
        *data.lock().unwrap() = Data { at: now_ms(), offers, chains, notes };
        ctx.request_repaint();
        tokio::time::sleep(OFFERS).await;
    }
}

fn pct(x: f64) -> String { format!("{:.2}%", x * 100.0) }
fn amt(x: f64) -> String { if !x.is_finite() { "-".into() } else if x >= 100.0 { format!("{x:.0}") } else { format!("{}", (x * 1e6).round() / 1e6) } }
fn kind(k: Kind) -> &'static str { match k { Kind::Flexible => l("Flexible"), Kind::Lending => l("Lending"), Kind::Yield => l("Yield"), Kind::Vault => l("Vault") } }
fn hm(ms: i64) -> String { let s = (ms + local_offset_ms()).rem_euclid(86_400_000) / 1000; format!("{:02}:{:02}", s / 3600, s / 60 % 60) }

impl EarnView {
    /// The page in `ui`. `relay`: the core server's latest Earn, when relay mode delivers one; `keys`: the Keychain's
    /// read keys for direct mode.
    pub fn show(&mut self, ui: &mut Ui, relay: Option<(i64, depth_proto::Earn)>, keys: &HashMap<Exchange, Keys>) {
        match relay {
            Some((at, e)) => {
                if let Some(rt) = self.rt.take() { rt.shutdown_background() }
                if at != self.relay_at {
                    let (offers, chains) = earn::from_proto(&e);
                    *self.data.lock().unwrap() = Data { at, offers, chains, notes: e.notes };
                    self.relay_at = at;
                }
            }
            None => if self.rt.is_none() {
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("earn").enable_all().build().expect("earn runtime");
                rt.spawn(scan(self.data.clone(), keys.clone(), ui.ctx().clone()));
                self.rt = Some(rt);
            },
        }
        let data = self.data.clone();
        let d = data.lock().unwrap();
        let coin = COINS[self.coin];
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, c) in COINS.iter().enumerate() { if ui.selectable_label(self.coin == i, *c).clicked() { self.coin = i } }
                ui.add_space(16.0);
                ui.label(l("Amount"));
                ui.add(egui::TextEdit::singleline(&mut self.amount).desired_width(90.0).font(mono(13.0)));
                ui.add_space(12.0);
                ui.label(l("Most per venue"));
                ui.add(egui::Slider::new(&mut self.cap, 0.1..=1.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
                ui.checkbox(&mut self.risky, l("Include vaults and swaps"));
                ui.add_space(12.0);
                let when = if d.at > 0 { hm(d.at) } else { l("scanning").to_string() };
                ui.label(RichText::new(when).color(mu()));
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new(l("My venues")).color(mu()));
                for e in earn::VENUES {
                    let on = !self.off.contains(&e);
                    if ui.selectable_label(on, format!("{e:?}")).clicked() { if on { self.off.insert(e); } else { self.off.remove(&e); } }
                }
            });
            if d.at == 0 { return }
            let amount: f64 = self.amount.replace(',', "").trim().parse().unwrap_or(0.0);
            let mut mine: Vec<Offer> = d.offers.iter().filter(|o| o.coin == coin && !self.off.contains(&o.ex)).cloned().collect();
            mine.sort_by(|a, b| b.rate_at(0.0).total_cmp(&a.rate_at(0.0)));
            let safe: Vec<Offer> = mine.iter().filter(|o| self.risky || !o.risky).cloned().collect();
            let (split, rate) = earn::allocate(&safe, amount, self.cap);
            ui.add_space(10.0);
            ui.label(RichText::new(format!("{} {}  ·  {} {} {coin} {}", pct(rate), l("a year"), l("about"), amt(rate * amount), l("a year"))).font(prop(18.0)).color(fg()));
            ui.add_space(6.0);
            egui::Grid::new("earn_split").striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in [l("Venue"), l("Product"), l("Amount"), l("Rate")] { ui.label(RichText::new(h).color(mu())); }
                ui.end_row();
                for (i, x) in &split {
                    let o = &safe[*i];
                    ui.label(format!("{:?}", o.ex)); ui.label(&o.product);
                    ui.label(RichText::new(amt(*x)).font(mono(13.0))); ui.label(RichText::new(pct(o.rate(*x))).font(mono(13.0)));
                    ui.end_row();
                }
            });
            ui.add_space(14.0);
            ui.label(RichText::new(l("Every offer")).font(prop(15.0)).color(fg()));
            egui::Grid::new("earn_offers").striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in [l("Venue"), l("Kind"), l("Rate"), l("Tiers"), l("Min"), l("Redeem"), ""] { ui.label(RichText::new(h).color(mu())); }
                ui.end_row();
                for o in &mine {
                    let tiers = o.tiers.iter().map(|t| format!("{} {}", if t.0.is_finite() { format!("≤{}", amt(t.0)) } else { "∞".into() }, pct(t.1))).collect::<Vec<_>>().join("  ");
                    ui.label(format!("{:?}", o.ex)); ui.label(kind(o.kind));
                    ui.label(RichText::new(pct(o.rate_at(0.0))).font(mono(13.0))); ui.label(RichText::new(tiers).font(mono(12.0)).color(mu()));
                    ui.label(RichText::new(amt(o.min)).font(mono(13.0)));
                    ui.label(if o.redeem_min == 0 { l("instant").to_string() } else { format!("{:.1} h", o.redeem_min as f64 / 60.0) });
                    ui.label(if o.risky { RichText::new(l("principal can move")).color(dn()) } else { RichText::new("") });
                    ui.end_row();
                }
            });
            ui.add_space(14.0);
            ui.label(RichText::new(l("Cheapest route for this amount")).font(prop(15.0)).color(fg()));
            let mut by_ex: HashMap<Exchange, Vec<Grouped>> = HashMap::new();
            for g in d.chains.iter().filter(|g| g.coin == coin && !self.off.contains(&g.ex)) { by_ex.entry(g.ex).or_default().push(g.clone()) }
            let mut exs: Vec<Exchange> = by_ex.keys().copied().collect();
            exs.sort_by_key(|e| format!("{e:?}"));
            egui::Grid::new("earn_routes").striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in [l("From"), l("To"), l("Cost"), l("Network")] { ui.label(RichText::new(h).color(mu())); }
                ui.end_row();
                for f in &exs { for t in &exs {
                    if f == t { continue }
                    let Some((a, b, cost)) = earn::cheapest_grouped(&by_ex[f], &by_ex[t], amount) else { continue };
                    ui.label(format!("{f:?}")); ui.label(format!("{t:?}"));
                    ui.label(RichText::new(format!("{} {coin}", amt(cost))).font(mono(13.0))); ui.label(format!("{} → {}", a.chain.id, b.chain.id));
                    ui.end_row();
                }}
            });
            if !d.notes.is_empty() {
                ui.add_space(12.0);
                for n in &d.notes { ui.label(RichText::new(n).font(prop(11.0)).color(mu())); }
            }
            ui.add_space(16.0);
            ui.label(RichText::new(l("The server's Earn keys and this Mac's withdrawal keys: Settings > API Keys")).font(prop(11.0)).color(mu()));
        });
    }

    /// Leaving the page stops direct mode's scanner.
    pub fn close(&mut self) {
        self.open = false;
        if let Some(rt) = self.rt.take() { rt.shutdown_background() }

    }
}
