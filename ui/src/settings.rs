//! Settings dialog (gear in the title bar, Cmd-,).
//! Like the order panel it reads the JSON state document and writes through the ops
//! (`set_prefs` / `set_route` with the whole object, `set_lang`, `save_keys`, ...), so there is no Save.
//! `Prefs` persist in settings.json; `apply` pushes them into the palette, zoom and style.
use super::hotkeys::{self, Act, Rec};
use super::{kit, l, t, theme::*, tz_label};
use depth::{route::Policy, source::Mode, trade, ws::ProxyMode, Exchange};
use eframe::egui::{self, Color32, RichText, Ui};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub theme: ThemePref,
    /// display time zone, minutes from UTC; None follows the system
    pub tz_min: Option<i32>,
    pub accent: [u8; 3],
    /// red for rising prices (East Asian convention) instead of green
    pub red_up: bool,
    /// UI zoom, 0.85..=1.3
    pub zoom: f32,
    /// widget corner radius, px
    pub radius: u8,
    /// show the confirmation dialog before sending an order
    pub confirm: bool,
    /// taker / maker fee in percent per venue (drives fee estimates and, later, routing)
    pub fees: BTreeMap<String, (f64, f64)>,
    /// Hyperliquid's order-by-order inference from Flowscan's book (third party) instead of the public l2Book
    pub hl_flowscan: bool,
    /// the trades tape under the order book
    pub book_tape: bool,
    /// price and PnL in the menu bar (macOS) / notification area (Windows)
    pub tray: bool,
    /// outbound proxy for every connection; `proxy_url` is used in Custom mode
    pub proxy: ProxyMode,
    pub proxy_url: String,
    /// market data source (`depth::source`): Auto / Relay use the user's own core server (`relay_endpoint`
    /// wss://host); the credential is in the Keychain only (`depth::relay::CREDENTIAL_ITEM`)
    pub source: Mode,
    pub relay_endpoint: String,
    /// A20: signed trading and account traffic through the core server's encrypted tunnel (the venues see its IP;
    /// never a direct fallback). Off by default: a key's IP whitelist must name the server first
    pub trade_tunnel: bool,
    /// chart history from the free public endpoint when no core server is set up (`depth::server_hist::set_public`)
    pub public_hist: bool,
    /// keyboard shortcuts (hotkeys::complete fills in actions added later)
    #[serde(deserialize_with = "super::lenient_vec")]
    pub hotkeys: Vec<super::hotkeys::Binding>,
    /// order size of the trading hotkeys, USDT notional (0 = trading hotkeys off)
    pub hot_usdt: f64,
    /// what margin-mode trading hotkeys do with loans: 0 none (only what the account holds), 1 borrow, 2 repay
    pub hot_loan: u8,
    /// terminal style: pure black, hairlines between panels instead of gutters (choosing it also
    /// sets the amber accent, square corners and the dark theme)
    pub terminal: bool,
    /// sound of a fill on any venue (chart::sounds id; "none" = silent)
    pub fill_sound: String,
    /// pre-trade risk limits, every one off (0) by default
    pub risk: depth::risk::Limits,
    /// demo trading: every venue trades the simulated account (`depth::demo`), no API keys needed
    pub demo: bool,
    /// USDT the demo account starts with after a reset
    pub demo_balance: f64,
    /// the Hunter scanner polls every venue's all-symbol tickers in the background (page and alerts)
    pub hunter: bool,
    /// Hunter alerts also as system notifications (the alert log on the page always gets them)
    pub hunter_notify: bool,
    /// TP / SL typed as PnL % of the margin (ROE) instead of a price: the last choice of each (order panel, TP/SL sheet)
    pub tp_roe: bool,
    pub sl_roe: bool,
    /// custom indicator scripts run (`crate::script`); off: none executes and their panes are hidden
    pub scripts: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { theme: ThemePref::System, tz_min: None, accent: ORANGE, red_up: false, zoom: 1.0, radius: 4, confirm: true, fees: BTreeMap::new(), hl_flowscan: false, book_tape: true, tray: true, proxy: ProxyMode::None, proxy_url: String::new(), source: Mode::Auto, relay_endpoint: String::new(), trade_tunnel: false, public_hist: true, hotkeys: super::hotkeys::defaults(), hot_usdt: 0.0, hot_loan: 0, terminal: false, fill_sound: "depth:bell".into(), risk: Default::default(), demo: false, demo_balance: depth::demo::START_BALANCE, hunter: true, hunter_notify: false, tp_roe: false, sl_roe: false, scripts: true }
    }
}

#[derive(Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref { #[default] System, Dark, Light }

/// no blue: the warm palette (theme.rs) reads off with a blue accent
const ACCENTS: [(&str, [u8; 3]); 5] = [("Orange", ORANGE), ("Gold", [0xf0, 0xb9, 0x0b]), ("Violet", [0x9b, 0x8c, 0xf0]),
    ("Teal", [0x2e, 0xc4, 0xb6]), ("Pink", [0xe0, 0x5b, 0xc4])];
const ORANGE: [u8; 3] = [0xf5, 0x8a, 0x3d];
/// the old default accent, still in saved settings: shown as the new default
const OLD_BLUE: [u8; 3] = [0x4c, 0x9e, 0xeb];
/// Bloomberg-like amber of the terminal style
const AMBER: [u8; 3] = [0xfb, 0x8b, 0x1e];
const DEFAULT_FEES: (f64, f64) = (0.055, 0.02);

static FEES: Mutex<BTreeMap<String, (f64, f64)>> = Mutex::new(BTreeMap::new());

/// Taker / maker fee as a fraction for `ex` (user setting, else 0.055% / 0.02%).
pub fn fee(ex: Exchange) -> (f64, f64) {
    let (t, m) = FEES.lock().unwrap().get(&format!("{ex:?}")).copied().unwrap_or(DEFAULT_FEES);
    (t / 100.0, m / 100.0)
}

impl Prefs {
    pub fn apply(&self, ctx: &egui::Context) {
        let [r, g, b] = if self.accent == OLD_BLUE { ORANGE } else { self.accent };
        set_palette(Color32::from_rgb(r, g, b), self.red_up);
        super::set_tz(self.tz_min);
        ctx.set_theme(match self.theme { ThemePref::System => egui::ThemePreference::System, ThemePref::Dark => egui::ThemePreference::Dark, ThemePref::Light => egui::ThemePreference::Light });
        ctx.set_zoom_factor(self.zoom.clamp(0.85, 1.3));
        let rad = self.radius.min(12);
        set_radius(rad);
        set_term(self.terminal);
        ctx.all_styles_mut(|s| {
            for w in [&mut s.visuals.widgets.noninteractive, &mut s.visuals.widgets.inactive, &mut s.visuals.widgets.hovered, &mut s.visuals.widgets.active, &mut s.visuals.widgets.open] {
                w.corner_radius = rad.into();
            }
            s.visuals.selection.bg_fill = Color32::from_rgb(r, g, b).linear_multiply(0.35);
            // menus keep their margin + item radius (concentric); dialogs follow the radius too
            s.visuals.menu_corner_radius = (rad + 4).into();
            s.visuals.window_corner_radius = (rad + 2).into();
            s.visuals.widgets.active.bg_stroke.color = Color32::from_rgb(r, g, b);
        });
        *FEES.lock().unwrap() = self.fees.clone();
        depth::demo::set_fees(&self.fees);
        depth::ws::set_proxy(self.proxy, &self.proxy_url);
        let endpoint = self.relay_endpoint.trim();
        depth::source::set_mode(self.source);
        depth::server_hist::set_public(self.public_hist);
        depth::relay::set((self.source != Mode::Direct && !endpoint.is_empty()).then(|| depth::relay::Config { endpoint: endpoint.into() }));
        // A28: Relay mode is "sit beside the server": the tunnel carries every venue connection (market REST, the sockets of
        // venues the server lacks, trading), so it is on with the mode, not only with the trading switch
        depth::tunnel::set(((self.trade_tunnel || self.source == Mode::Relay) && !endpoint.is_empty()).then_some(endpoint));
    }

    /// Theme, accent, price colors, size and radius are all at their defaults.
    fn default_look(&self) -> bool {
        let d = Prefs::default();
        !self.terminal && self.theme == d.theme && self.accent == d.accent && self.red_up == d.red_up && self.zoom == d.zoom && self.radius == d.radius
    }
}

/// Sidebar panes (painted monochrome glyphs, design: neutral sidebar).
/// Indices 0..=4 are what `open_tab` / `Cmd::Settings` callers use (3 = API Keys); Core Server sits before About.
pub const PANES: [&str; 8] = ["General", "Appearance", "Trading", "API Keys", "Hotkeys", "Core Server", "Scripts", "About"];
const W: f32 = 800.0;
const H: f32 = 580.0;
const SIDE: f32 = 196.0;

type Call<'a> = super::order::Call<'a>;

#[derive(Default)]
pub struct SettingsView {
    pub open: bool, tab: u8,
    /// bytes in the cache + log folders, measured once per visit of General
    cache: Option<Option<i64>>,
    /// API key form: venue being edited and its three fields (never pre-filled with secrets)
    edit: Option<String>, key: String, secret: String, extra: String,
    key_err: Option<String>,
    /// venue waiting for the Remove confirmation
    removing: Option<String>,
    /// A41: the API Keys tab's kind of key: 0 trading, 1 withdrawal (this Mac), 2 Earn (hosted on the core server)
    key_role: u8,
    hosted: super::earn::HostedKeys,
    app_icon: Option<egui::TextureHandle>,
    /// custom proxy URL being typed (committed on Enter / focus loss, so streams restart once)
    proxy_url: Option<String>,
    /// relay endpoint and key id being typed (committed like the proxy URL), the secret being typed (never pre-filled),
    /// and whether the Keychain has one (asked once per visit of Core Server: it runs `security`)
    relay_endpoint: Option<String>, relay_secret: String, relay_set: Option<bool>,
    /// why the last Save of the secret failed (Keychain)
    relay_err: Option<String>,
    /// hotkey being recorded (the next key press becomes its binding)
    recording: Option<Act>,
    /// the demo account's Reset is waiting for its confirmation
    resetting: bool,
}

impl SettingsView {
    pub fn open_tab(&mut self, tab: u8) { self.open = true; self.tab = tab.min(PANES.len() as u8 - 1); self.cache = None; self.relay_set = None; }

    pub fn show(&mut self, ctx: &egui::Context, st: &Value, call: &mut Call) {
        if !self.open { return; }
        // design: a popup surface (radius 6, hairline, soft wide shadow)
        let frame = egui::Frame::new().fill(panel()).corner_radius(6).stroke(egui::Stroke::new(1.0, line())).inner_margin(0)
            .shadow(egui::Shadow { offset: [0, 12], blur: 40, spread: 0, color: Color32::from_black_alpha(if light() { 50 } else { 150 }) });
        let was_recording = self.recording.is_some();
        let m = egui::Modal::new(egui::Id::new("settings")).frame(frame).show(ctx, |ui| {
            ui.set_width(W);
            ui.set_height(H);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                self.sidebar(ui);
                ui.vertical(|ui| {
                    ui.set_width(W - SIDE);
                    // header: page title, Done; a hairline under it
                    let (hr, _) = ui.allocate_exact_size(egui::vec2(W - SIDE, 56.0), egui::Sense::hover());
                    ui.painter().hline(hr.x_range(), hr.bottom() - 0.5, egui::Stroke::new(1.0, line()));
                    let mut head = ui.new_child(egui::UiBuilder::new().max_rect(hr.shrink2(egui::vec2(24.0, 0.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
                    head.label(RichText::new(l(PANES[self.tab as usize])).font(prop_s(16.0)).color(fg_strong()));
                    head.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if kit::button(ui, l("Done"), kit::Look::Fill(accent()), kit::H, Some(72.0), true).clicked() { self.open = false; }
                    });
                    egui::ScrollArea::vertical().auto_shrink([false; 2]).max_height(H - 56.0).show(ui, |ui| {
                        egui::Frame::new().inner_margin(egui::Margin { left: 24, right: 24, top: 4, bottom: 20 }).show(ui, |ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                            match self.tab {
                                0 => self.general(ui, st, call),
                                1 => appearance(ui, st, call),
                                2 => trading(ui, st, call, &mut self.resetting),
                                3 => self.api_keys(ui, st, call),
                                4 => self.hotkeys(ui, st, call),
                                5 => self.core_server(ui, st, call),
                                6 => scripts(ui, st, call),
                                _ => self.about(ui),
                            }
                        });
                    });
                });
            });
        });
        // Escape while recording a hotkey cancels the recording, not the dialog
        if m.should_close() && self.removing.is_none() && !self.resetting && !was_recording { self.open = false; }
        self.confirm_remove(ctx, call);
        self.confirm_reset(ctx, call);
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let (side, _) = ui.allocate_exact_size(egui::vec2(SIDE, H), egui::Sense::hover());
        let p = ui.painter().clone();
        p.rect_filled(side, egui::CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 }, panel2());
        p.vline(side.right(), side.y_range(), egui::Stroke::new(1.0, line()));
        p.text(side.left_top() + egui::vec2(20.0, 28.0), egui::Align2::LEFT_CENTER, l("Settings").to_uppercase(), prop_s(10.5), dim());
        for (i, title) in PANES.into_iter().enumerate() {
            let r = egui::Rect::from_min_size(side.left_top() + egui::vec2(10.0, 46.0 + i as f32 * 32.0), egui::vec2(SIDE - 20.0, kit::H + 2.0));
            let resp = ui.interact(r, ui.id().with(("set_tab", i)), egui::Sense::click());
            let on = self.tab == i as u8;
            let hv = ui.ctx().animate_bool_with_time(resp.id.with("hv"), resp.hovered() && !on, 0.1);
            if on { p.rect_filled(r, kit::rad(), hl()); } else if hv > 0.0 { p.rect_filled(r, kit::rad(), hl().gamma_multiply(0.6 * hv)); }
            let col = if on { fg_strong() } else { lerp(mu(), fg(), hv) };
            pane_icon(&p, egui::Rect::from_center_size(r.left_center() + egui::vec2(18.0, 0.0), egui::vec2(16.0, 16.0)), i, if on { accent() } else { col });
            p.text(r.left_center() + egui::vec2(36.0, 0.0), egui::Align2::LEFT_CENTER, l(title), if on { prop_s(12.5) } else { prop_m(12.5) }, col);
            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on { self.tab = i as u8; self.cache = None; self.relay_set = None; self.close_form(); }
        }
    }

    fn close_form(&mut self) { self.edit = None; self.key.clear(); self.secret.clear(); self.extra.clear(); self.key_err = None; }

    // ------------------------------------------------------------------ General

    fn general(&mut self, ui: &mut Ui, st: &Value, call: &mut Call) {
        let cur = st["lang"].as_str().unwrap_or("en");
        let langs: Vec<(&str, &str)> = st["langs"].as_array().map(|a| a.iter().filter_map(|x| Some((x[0].as_str()?, x[1].as_str()?))).collect()).unwrap_or_default();
        section(ui, "", l("Interface language. Numbers, symbols and codes are not translated."), |ui| {
            row(ui, l("Language"), |ui| {
                let name = langs.iter().find(|x| x.0 == cur).map_or(cur, |x| x.1);
                egui::ComboBox::from_id_salt("set.lang").icon(chevron).width(200.0).selected_text(name).show_ui(ui, |ui| {
                    for (code, name) in &langs {
                        if ui.selectable_label(*code == cur, *name).clicked() && *code != cur { let _ = call(json!({"op": "set_lang", "lang": code})); }
                    }
                });
            });
        });
        let mut p = prefs(st);
        let before = p.clone();
        section(ui, "", l("Chart axis, tables and the status bar clock."), |ui| {
            row(ui, l("Time zone"), |ui| {
                let sys = depth::sys::utc_offset_ms() / 60_000;
                let name = |z: Option<i32>| z.map_or_else(|| format!("{} ({})", l("System"), tz_label(sys)), |m| tz_label(m.into()));
                egui::ComboBox::from_id_salt("set.tz").icon(chevron).width(200.0).selected_text(name(p.tz_min)).height(320.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut p.tz_min, None, name(None));
                    for m in TZS { ui.selectable_value(&mut p.tz_min, Some(m), tz_label(m.into())); }
                });
            });
        });
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        section(ui, "", l("The current coin's price and your positions' PnL, readable without switching to Depth."), |ui| {
            row(ui, l(if cfg!(target_os = "macos") { "Show in the menu bar" } else { "Show in the notification area" }), |ui| { kit::switch(ui, &mut p.tray); });
        });
        section(ui, l("Order book"), "", |ui| {
            row(ui, l("Trades under the book"), |ui| { kit::switch(ui, &mut p.book_tape); });
        });
        section(ui, l("Data sources"), l("The past week of a chart (bars, order flow, heatmap, footprint) as one download from Depth's free server instead of paging every exchange. It sees the coin you open and your IP address: no account, keys or orders. Live data always comes from the exchanges. Off: every exchange is asked."), |ui| {
            row(ui, l("Chart history from the Depth server"), |ui| { kit::switch(ui, &mut p.public_hist); });
        });
        section(ui, "", l("Flowscan runs a Hyperliquid node and publishes its book with order counts about every 130 ms (the public feed: every few seconds), which makes the order-by-order estimate in the book much closer. It is a third-party, undocumented service and may stop working; when it fails Depth retries, and turning this off goes back to the public feed."), |ui| {
            row(ui, l("Hyperliquid orders via Flowscan"), |ui| { kit::switch(ui, &mut p.hl_flowscan); });
        });
        section(ui, "", t("set.hunter_desc"), |ui| {
            row(ui, t("set.hunter"), |ui| { kit::switch(ui, &mut p.hunter); });
            row(ui, t("set.hunter_notify"), |ui| { kit::switch(ui, &mut p.hunter_notify); });
        });
        let draft = self.proxy_url.get_or_insert_with(|| p.proxy_url.clone());
        let err = (p.proxy == ProxyMode::Custom).then(|| depth::ws::check_proxy(draft).err()).flatten();
        section(ui, l("Network"), err.as_deref().unwrap_or(l("Market data, history and trading all go through this. WebSockets need a SOCKS5 proxy: System uses the system SOCKS proxy, Custom takes socks5://host:port. Changing it reconnects.")), |ui| {
            row(ui, l("Proxy"), |ui| {
                seg(ui, &mut p.proxy, &[(ProxyMode::None, l("No proxy")), (ProxyMode::System, l("System")), (ProxyMode::Custom, l("Custom"))]);
            });
            if p.proxy == ProxyMode::Custom {
                row(ui, l("Address"), |ui| {
                    let r = ui.add(egui::TextEdit::singleline(draft).hint_text("socks5://127.0.0.1:7890").font(mono_m(12.5)).desired_width(220.0).margin(egui::vec2(10.0, 7.0)));
                    if r.lost_focus() && err.is_none() { p.proxy_url = draft.trim().to_string(); }
                });
            }
        });
        set_prefs(&before, &p, call);
        if self.cache.is_none() { self.cache = Some(call(json!({"op": "cache_size"})).ok().and_then(|v| v["bytes"].as_i64())); }
        section(ui, l("Storage"), l("Chart history, coin logos and crash logs. History not viewed for 30 days is removed automatically."), |ui| {
            row(ui, l("Cache and logs"), |ui| {
                if kit::button(ui, l("Clear Cache"), kit::Look::Secondary, kit::H, None, true).clicked() { self.cache = Some(call(json!({"op": "clear_cache"})).ok().and_then(|v| v["bytes"].as_i64())); }
                let s = self.cache.flatten().map_or("–".into(), |b| format!("{:.1} MB", b as f64 / 1e6));
                ui.label(RichText::new(s).font(mono_m(12.5)).color(mu()));
            });
        });
    }

    // ------------------------------------------------------------------ Core Server

    fn core_server(&mut self, ui: &mut Ui, st: &Value, call: &mut Call) {
        let mut p = prefs(st);
        let before = p.clone();
        self.relay(ui, st, &mut p, call);
        set_prefs(&before, &p, call);
    }

    /// Core server (relay mode): endpoint in settings, the credential to the Keychain only; the line under
    /// the rows is this start's relay state.
    fn relay(&mut self, ui: &mut Ui, st: &Value, p: &mut Prefs, call: &mut Call) {
        if self.relay_set.is_none() { self.relay_set = Some(call(json!({"op": "relay_credential_status"})).ok().and_then(|v| v["set"].as_bool()).unwrap_or(false)); }
        let r = &st["relay"];
        let (state, err) = (r["state"].as_str().unwrap_or("Off"), r["error"].as_str());
        let (line, col) = if let Some(e) = &self.relay_err { (e.clone(), dn()) } else { match state {
            "Live" => (format!("{} · {}", l("Streaming from the core server"), r["venues"].as_array().map_or(0, Vec::len)), up()),
            "Connecting" | "Replaying" => (l("Connecting…").to_string(), WARN),
            "Failed" => (format!("{}: {}", l("Relay failed, direct mode"), err.unwrap_or("")), dn()),
            _ if p.source == Mode::Direct => (l("Direct: Depth connects to every venue itself").to_string(), mu()),
            _ if p.relay_endpoint.is_empty() || self.relay_set == Some(false) => (l("Needs the endpoint and the credential").to_string(), WARN),
            _ if p.source == Mode::Auto => (l("Auto: every venue direct, a slow or refused one from the core server").to_string(), mu()),
            _ => (l("Takes effect at the next start").to_string(), mu()),
        } };
        // Auto: each venue's source this start, and why
        let venues: Vec<(String, Color32)> = st["sources"].as_array().map_or(vec![], |v| v.iter().map(|s| {
            let src = s["src"].as_str().unwrap_or("");
            let p90 = s["p90_ms"].as_f64().map_or(String::new(), |p| format!(" · p90 {p:.0} ms"));
            let label = match src { "Relay" => l("Relay"), "Switching" => l("Switching"), _ => l("Direct") };
            (format!("{}: {label} · {}{p90}", s["ex"].as_str().unwrap_or(""), s["why"].as_str().unwrap_or("")), if src == "Direct" { mu() } else { WARN })
        }).collect());
        section(ui, "", l("Auto: direct, a slow or blocked venue moves to the server. Trading through the server leaves from the server's IP (whitelist it on your API keys)."), |ui| {
            row(ui, l("Data source"), |ui| { seg(ui, &mut p.source, &[(Mode::Auto, l("Auto")), (Mode::Relay, l("Relay")), (Mode::Direct, l("Direct"))]); });
            row_sep(ui);
            row(ui, l("Trade through the core server"), |ui| { kit::switch(ui, &mut p.trade_tunnel); });
            row_sep(ui);
            let draft = self.relay_endpoint.get_or_insert_with(|| p.relay_endpoint.clone());
            row(ui, l("Endpoint"), |ui| {
                let r = ui.add(egui::TextEdit::singleline(draft).hint_text("wss://host").font(mono_m(12.5)).desired_width(220.0).margin(egui::vec2(10.0, 7.0)));
                if r.lost_focus() { p.relay_endpoint = draft.trim().to_string(); }
            });
            row_sep(ui);
            row(ui, l("Credential"), |ui| {
                let ok = !self.relay_secret.trim().is_empty();
                if kit::button(ui, l("Save"), kit::Look::Secondary, kit::H, None, ok).clicked() {
                    self.relay_err = call(json!({"op": "relay_credential", "credential": std::mem::take(&mut self.relay_secret)})).err();
                    self.relay_set = None;
                }
                let hint = if self.relay_set == Some(true) { l("Saved in the Keychain") } else { l("Paste from key issue") };
                ui.add(egui::TextEdit::singleline(&mut self.relay_secret).password(true).hint_text(hint).font(mono_m(12.5)).desired_width(220.0).margin(egui::vec2(10.0, 7.0)));
            });
            row_sep(ui);
            ui.horizontal(|ui| {
                ui.set_min_height(34.0);
                ui.label(RichText::new(line).font(prop(12.0)).color(col));
            });
            for (v, c) in venues { ui.label(RichText::new(v).font(prop(11.5)).color(c)); }
        });
    }

    // ------------------------------------------------------------------ Hotkeys

    /// Every action with its key: click a key, press the new combination (Escape cancels, Delete
    /// clears). A combination already used moves to the new action.
    fn hotkeys(&mut self, ui: &mut Ui, st: &Value, call: &mut Call) {
        let mut p = prefs(st);
        let before = p.clone();
        let mut binds = hotkeys::complete(&p.hotkeys);
        if let Some(a) = self.recording {
            match hotkeys::record(ui.ctx()) {
                None => {}
                Some(r) => {
                    let key = match r { Rec::Cancel => binds.iter().find(|b| b.act == a).and_then(|b| b.key.clone()), Rec::Clear => None, Rec::Set(c) => Some(c) };
                    for b in binds.iter_mut() {
                        if b.act == a { b.key = key.clone(); } else if key.is_some() && b.key == key { b.key = None; }
                    }
                    self.recording = None;
                }
            }
        }
        let mut rec = self.recording;
        let mut rows = |ui: &mut Ui, trading: bool| {
            for (i, b) in binds.iter().filter(|b| b.act.trading() == trading).enumerate() {
                if i > 0 { row_sep(ui); }
                row(ui, l(b.act.name()), |ui| {
                    let on = rec == Some(b.act);
                    let text = if on { l("Press keys…").to_string() } else { b.key.as_ref().map_or("—".into(), |c| c.label()) };
                    let r = kit::button(ui, &text, kit::Look::Secondary, kit::H_SM, Some(120.0), true);
                    if on { ui.painter().rect_stroke(r.rect, kit::rad(), egui::Stroke::new(1.0, accent()), egui::StrokeKind::Inside); }
                    if r.clicked() { rec = if on { None } else { Some(b.act) }; }
                });
            }
        };
        section(ui, l("Trading"), l("The order panel on screen (Perp, Spot, Margin), on its venue. In Perp the panel's Open / Close tab decides: on Close, buy closes the short and sell closes the long. Buy / sell send the size below at the venue's own bid / ask (a limit that joins the queue) or at market, through the same confirmation as the buttons; TP/SL is not attached. Cancel-all and close-all act only on that venue, never on positions or orders held on other venues; close-all is perp only and asks first when order confirmation is on."), |ui| {
            number(ui, l("Order size"), &mut p.hot_usdt, 0, "USDT");
            row_sep(ui);
            // never the margin panel's own setting (Borrow by default): a sell key would open a short on borrowed coin
            row(ui, l("Loans in Margin mode"), |ui| {
                seg(ui, &mut p.hot_loan, &[(0, l("Normal")), (1, l("Borrow")), (2, l("Repay"))]);
            });
            row_sep(ui);
            rows(ui, true);
        });
        section(ui, l("Navigation"), l("Keys work while no text field has focus. Click a key, then press the new combination: Escape cancels, Delete clears."), |ui| rows(ui, false));
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if kit::button(ui, l("Restore defaults"), kit::Look::Secondary, kit::H, None, true).clicked() { binds = hotkeys::defaults(); rec = None; }
            // the repainted keys of the Depth keyboard (hardware/keyboard): what its firmware sends
            if kit::button(ui, l("Depth keyboard layout"), kit::Look::Secondary, kit::H, None, true)
                .on_hover_text(l("Binds every key of the Depth keyboard (or a keyboard mapped to its codes). Trading keys still need an order size.")).clicked() { binds = hotkeys::with_keyboard(&binds); rec = None; }
        });
        self.recording = rec;
        p.hotkeys = binds;
        set_prefs(&before, &p, call);
    }

    // ------------------------------------------------------------------ API keys

    /// API keys per venue, stored in the Keychain by the engine. Secrets are write-only: the form
    /// never shows a stored secret (only the key's last four characters) and clears itself.
    fn api_keys(&mut self, ui: &mut Ui, st: &Value, call: &mut Call) {
        ui.add_space(8.0);
        // A41: three kinds of key, each with its own permissions; a switch closes any open form
        ui.horizontal(|ui| {
            for (i, name) in [l("Trading"), l("Withdrawal"), l("Earn (core server)")].into_iter().enumerate() {
                if ui.selectable_label(self.key_role == i as u8, name).clicked() && self.key_role != i as u8 {
                    self.key_role = i as u8;
                    self.close_form();
                    self.hosted.reset();
                }
            }
        });
        ui.add_space(6.0);
        if self.key_role == 2 { self.hosted.show(ui); return }
        let wd = self.key_role == 1;
        let callout = if wd {
            l("Withdrawal keys stay on this Mac and move coins between your venues for Earn, only when you confirm. Read and withdraw permission only, never trading; turn on the venue's withdrawal address whitelist with only your own deposit addresses.")
        } else {
            l("Never enable withdrawals on these keys. Trading needs trade permission, transfers need transfer permission. Start with a read-only key.")
        };
        // the withdrawal warning is the first thing on the page, in a tinted callout
        egui::Frame::new().fill(WARN.gamma_multiply(0.10)).stroke(egui::Stroke::new(1.0, WARN.gamma_multiply(0.35))).corner_radius(kit::rad())
            .inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                    shield(ui.painter(), r);
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(RichText::new(callout).font(prop_m(12.5)).color(fg())).wrap());
                });
            });
        footer(ui, l(os("Stored in the macOS Keychain (service \"depth\"), never written to a file.", "Stored in the Windows Credential Manager (target \"depth:<account>\"), never written to a file.",
            "Stored in the system keyring (libsecret, service \"depth\"), never written to a file.")));
        let keys = st["keys"].as_array().cloned().unwrap_or_default();
        section(ui, l("Venues"), "", |ui| {
            for (i, k) in keys.iter().enumerate() {
                let Some(name) = k["ex"].as_str() else { continue };
                let Some(ex) = Exchange::parse(name) else { continue };
                if wd && k["wd_ok"].as_bool() != Some(true) { continue }
                if i > 0 { row_sep(ui); }
                let configured = k[if wd { "wd_configured" } else { "configured" }].as_bool() == Some(true);
                ui.horizontal(|ui| {
                    ui.set_min_height(46.0);
                    let (r, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                    icon(ui.painter(), ex, r, false);
                    ui.add_space(8.0);
                    // buttons first (right to left) so the name / status column gets what is left and never wraps
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if configured {
                            if kit::button(ui, l("Remove"), kit::Look::Danger, kit::H_SM + 2.0, None, true).clicked() { self.removing = Some(name.to_string()); }
                            if kit::button(ui, l("Replace"), kit::Look::Secondary, kit::H_SM + 2.0, None, true).clicked() { self.close_form(); self.edit = Some(name.to_string()); }
                            if !wd && kit::button(ui, l("Test"), kit::Look::Secondary, kit::H_SM + 2.0, None, true).on_hover_text(l("Read-only check: balances and permissions")).clicked() {
                                if let Err(e) = call(json!({"op": "test_keys", "ex": name})) { self.key_err = Some(e); }
                            }
                        } else if kit::button(ui, l("Add…"), kit::Look::Secondary, kit::H_SM + 2.0, None, true).clicked() { self.close_form(); self.edit = Some(name.to_string()); }
                        ui.add_space(6.0);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                let shown = match ex { Exchange::Okx => "OKX", Exchange::Mexc => "MEXC", _ => name };
                                ui.label(RichText::new(shown).font(prop_s(12.5)).color(fg_strong()));
                                if !wd && !k["verified"].as_bool().unwrap_or(true) {
                                    ui.add_space(4.0);
                                    kit::chip(ui, &l("Untested").to_uppercase(), kit::Tone::Warn).on_hover_text(l("Implemented and unit-tested, but not yet run against a live account. Test with a read-only key first, then trade the minimum size."));
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                if !configured {
                                    ui.label(RichText::new(l("Not configured")).font(prop(11.0)).color(dim()));
                                    return;
                                }
                                ui.label(RichText::new(format!("✓ {} ••••{}", l("Configured"), k[if wd { "wd_tail" } else { "tail" }].as_str().unwrap_or(""))).font(mono_m(11.0)).color(up()));
                                if wd { return }
                                if let Some(msg) = k["test"]["msg"].as_str() {
                                    let (txt, col) = if msg == "…" { (l("Testing…").to_string(), mu()) } else { (msg.to_string(), if k["test"]["ok"].as_bool() == Some(true) { up() } else { dn() }) };
                                    ui.label(RichText::new("  ·  ").font(prop(11.0)).color(dim()));
                                    ui.add(egui::Label::new(RichText::new(&txt).font(prop(11.0)).color(col)).truncate()).on_hover_text(txt);
                                }
                            });
                        });
                    });
                });
                if self.edit.as_deref() == Some(name) { self.key_form(ui, ex, name, call); }
                else if self.removing.is_none() && self.edit.is_none() {
                    if let Some(e) = &self.key_err { ui.label(RichText::new(e).font(prop(11.0)).color(dn())); }
                }
            }
        });
    }

    fn key_form(&mut self, ui: &mut Ui, ex: Exchange, name: &str, call: &mut Call) {
        let (kl, sl, xl) = trade::key_fields(ex);
        // OKX and Bitget keys are unusable without their passphrase
        let needs_extra = matches!(ex, Exchange::Okx | Exchange::Bitget);
        let (mut save, mut cancel) = (false, false);
        egui::Frame::new().fill(well()).stroke(egui::Stroke::new(1.0, line())).corner_radius(kit::rad()).inner_margin(12).outer_margin(egui::Margin { left: 0, right: 0, top: 0, bottom: 10 }).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            let field = |ui: &mut Ui, label: &str, v: &mut String, secret: bool| {
                ui.label(RichText::new(label).font(prop(12.0)).color(mu()));
                ui.add(egui::TextEdit::singleline(v).password(secret).font(mono_m(12.5)).desired_width(f32::INFINITY).margin(egui::vec2(10.0, 7.0)));
                ui.add_space(4.0);
            };
            field(ui, l(kl), &mut self.key, false);
            field(ui, l(sl), &mut self.secret, true);
            if let Some(xl) = xl { field(ui, l(xl), &mut self.extra, true); }
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                warn_triangle(ui.painter(), r);
                let w = if self.key_role == 1 { l("Never enable trading permission on a withdrawal key.") } else { l("Never enable withdrawal permission.") };
                ui.label(RichText::new(w).font(prop_s(12.0)).color(WARN));
            });
            if let Some(e) = &self.key_err { ui.add(egui::Label::new(RichText::new(e).font(prop(11.5)).color(dn())).wrap()); }
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ok = !self.key.trim().is_empty() && !self.secret.is_empty() && !(needs_extra && self.extra.is_empty());
                if kit::button(ui, l(os("Save to Keychain", "Save", "Save")), kit::Look::Fill(accent()), kit::H, None, ok).clicked() { save = true; }
                if kit::button(ui, l("Cancel"), kit::Look::Secondary, kit::H, None, true).clicked() { cancel = true; }
            });
        });
        if cancel { self.close_form(); }
        if save {
            let role = if self.key_role == 1 { "withdraw" } else { "trade" };
            let r = call(json!({"op": "save_keys", "ex": name, "role": role, "key": self.key.trim(), "secret": self.secret.trim(), "extra": self.extra.trim()}));
            match r {
                // the engine tests a newly saved key right away ("Testing…" until it answers)
                Ok(_) => self.close_form(),
                Err(e) => { self.key_err = Some(if e.is_empty() { l("Failed").into() } else { e }); self.secret.clear(); self.extra.clear(); }
            }
        }
    }

    fn confirm_remove(&mut self, ctx: &egui::Context, call: &mut Call) {
        let Some(ex) = self.removing.clone() else { return };
        let frame = egui::Frame::new().fill(popup_bg()).corner_radius(6).stroke(egui::Stroke::new(1.0, line())).inner_margin(20);
        let mut done = false;
        let m = egui::Modal::new(egui::Id::new("remove_key")).frame(frame).show(ctx, |ui| {
            ui.set_width(300.0);
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new(l("Remove API key?")).font(prop_s(13.5)).color(fg_strong()));
                ui.add(egui::Label::new(RichText::new(format!("{ex}: {}", l(os("The key is deleted from the Keychain and the venue disconnects from your account.", "The key is deleted from the Credential Manager and the venue disconnects from your account.",
                    "The key is deleted from the system keyring and the venue disconnects from your account.")))).font(prop(12.0)).color(mu())).wrap());
                ui.add_space(6.0);
            });
            ui.columns(2, |c| {
                if kit::button(&mut c[0], l("Cancel"), kit::Look::Secondary, kit::H, Some(f32::INFINITY), true).clicked() { done = true; }
                if kit::button(&mut c[1], l("Remove"), kit::Look::Fill(dn()), kit::H, Some(f32::INFINITY), true).clicked() {
                    let role = if self.key_role == 1 { "withdraw" } else { "trade" };
                    if let Err(e) = call(json!({"op": "delete_keys", "ex": ex, "role": role})) { self.key_err = Some(e); }
                    if self.edit.as_deref() == Some(ex.as_str()) { self.close_form(); }
                    done = true;
                }
            });
        });
        if done || m.should_close() { self.removing = None; }
    }

    fn confirm_reset(&mut self, ctx: &egui::Context, call: &mut Call) {
        if !self.resetting { return; }
        let frame = egui::Frame::new().fill(popup_bg()).corner_radius(6).stroke(egui::Stroke::new(1.0, line())).inner_margin(20);
        let mut done = false;
        let m = egui::Modal::new(egui::Id::new("reset_demo")).frame(frame).show(ctx, |ui| {
            ui.set_width(300.0);
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new(l("Reset demo account?")).font(prop_s(13.5)).color(fg_strong()));
                ui.add(egui::Label::new(RichText::new(l("Its positions, orders and history are cleared and it starts again with the starting balance.")).font(prop(12.0)).color(mu())).wrap());
                ui.add_space(6.0);
            });
            ui.columns(2, |c| {
                if kit::button(&mut c[0], l("Cancel"), kit::Look::Secondary, kit::H, Some(f32::INFINITY), true).clicked() { done = true; }
                if kit::button(&mut c[1], l("Reset"), kit::Look::Fill(dn()), kit::H, Some(f32::INFINITY), true).clicked() {
                    let _ = call(json!({"op": "demo_reset"}));
                    done = true;
                }
            });
        });
        if done || m.should_close() { self.resetting = false; }
    }

    // ------------------------------------------------------------------ About

    fn about(&mut self, ui: &mut Ui) {
        let tex = self.app_icon.get_or_insert_with(|| {
            let img = decode_png(include_bytes!("../../assets/appicon/icon-1024.png")).unwrap_or_default();
            ui.ctx().load_texture("appicon", img, egui::TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..egui::TextureOptions::LINEAR })
        }).clone();
        section(ui, "", l("Local multi-exchange trading terminal. No account: your API keys stay on this computer."), |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(76.0);
                ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(56.0, 56.0)));
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.add_space(16.0);
                    ui.label(RichText::new("Depth").font(prop_s(16.0)).color(fg_strong()));
                    ui.add_space(3.0);
                    ui.label(RichText::new(format!("{} {}", l("Version"), env!("CARGO_PKG_VERSION"))).font(mono_m(12.0)).color(mu()));
                });
            });
        });
        section(ui, l("Data"), "", |ui| {
            let paths = [(l("Settings"), depth::sys::data_dir()), (l("Cache"), depth::sys::cache_dir())];
            for (title, p) in paths {
                let Some(p) = p else { continue };
                row(ui, title, |ui| {
                    let exists = p.exists();
                    let (r, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), if exists { egui::Sense::click() } else { egui::Sense::hover() });
                    let c = r.center();
                    ui.painter().circle_filled(c, 7.5, if exists && resp.hovered() { accent() } else if exists { mu() } else { dim().linear_multiply(0.5) });
                    let s = egui::Stroke::new(1.5, panel());
                    ui.painter().line_segment([c - egui::vec2(3.5, 0.0), c + egui::vec2(3.5, 0.0)], s);
                    ui.painter().line_segment([c + egui::vec2(0.5, -3.0), c + egui::vec2(3.5, 0.0)], s);
                    ui.painter().line_segment([c + egui::vec2(0.5, 3.0), c + egui::vec2(3.5, 0.0)], s);
                    if resp.on_hover_text(l(os("Show in Finder", "Show in Explorer", "Show in file manager"))).clicked() { reveal(&p); }
                    let home = std::env::var("HOME").unwrap_or_default();
                    let mut s = p.display().to_string();
                    if !home.is_empty() && s.starts_with(&home) { s = format!("~{}", &s[home.len()..]); }
                    ui.add(egui::Label::new(RichText::new(&s).font(prop(12.5)).color(mu())).truncate()).on_hover_text(p.display().to_string());
                });
                row_sep(ui);
            }
            row(ui, l("API keys"), |ui| { ui.label(RichText::new(l(os("macOS Keychain (depth)", "Windows Credential Manager (depth)", "System keyring (depth)"))).font(prop(12.5)).color(mu())); });
        });
    }
}

/// The wording for this OS: macOS / Windows / the rest (each a full sentence for `l`, never pieced together).
fn os(mac: &'static str, win: &'static str, other: &'static str) -> &'static str {
    if cfg!(target_os = "macos") { mac } else if cfg!(windows) { win } else { other }
}

/// Reveal `p` in the file manager.
pub(crate) fn reveal(p: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg("-R").arg(p).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("explorer").arg(p).spawn();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let r = std::process::Command::new("xdg-open").arg(p).spawn();
    // reap the child so it does not linger as a zombie
    if let Ok(mut c) = r { std::thread::spawn(move || { let _ = c.wait(); }); }
}

/// Offsets in use somewhere, minutes from UTC.
const TZS: [i32; 30] = [-600, -540, -480, -420, -360, -300, -240, -180, -120, -60, 0, 60, 120, 180, 210, 240, 270, 300, 330, 345, 360, 390, 420, 480, 525, 540, 570, 600, 660, 720];

fn prefs(st: &Value) -> Prefs { serde_json::from_value(st["prefs"].clone()).unwrap_or_default() }

/// `cur` with the keys of `patch` replaced; a key the patch leaves out keeps its value.
pub(crate) fn merge_prefs(cur: &Prefs, patch: &Value) -> Result<Prefs, String> {
    let mut base = serde_json::to_value(cur).map_err(|e| e.to_string())?;
    for (k, v) in patch.as_object().ok_or("prefs must be an object")? { base[k] = v.clone(); }
    serde_json::from_value(base).map_err(|e| e.to_string())
}

fn set_prefs(before: &Prefs, p: &Prefs, call: &mut Call) {
    if p != before { let _ = call(json!({"op": "set_prefs", "prefs": p})); }
}

// ---------------------------------------------------------------------- Scripts

/// Custom indicators (`crate::script`): the master switch, the scripts found with their errors, the folder.
fn scripts(ui: &mut Ui, st: &Value, call: &mut Call) {
    let mut p = prefs(st);
    let before = p.clone();
    section(ui, "", l("Custom indicators: TypeScript files in the indicators folder, shown as panes with the chart's Scripts button. They see only chart data: no network, files, keys or orders. Off: no script runs and their panes are hidden."), |ui| {
        row(ui, l("Run scripts"), |ui| { kit::switch(ui, &mut p.scripts); });
    });
    set_prefs(&before, &p, call);
    let all = crate::script::list();
    section(ui, l("Installed"), l("A script's error shows here and in its pane: fix the file and save, Depth reloads it. The guide is docs/SCRIPTS.md in the Depth repository."), |ui| {
        if all.is_empty() { row(ui, l("No scripts yet"), |_| {}); }
        for (stem, name, err) in &all {
            row(ui, name, |ui| match err {
                Some(e) => { ui.label(RichText::new(e.chars().take(70).collect::<String>()).font(prop(12.0)).color(WARN)).on_hover_text(e.as_str()); }
                None => { ui.label(RichText::new(stem.as_str()).font(mono(12.0)).color(mu())); }
            });
        }
    });
    section(ui, "", l("Restore examples adds the examples that are missing; files you edited are kept."), |ui| {
        row(ui, l("Indicators folder"), |ui| {
            if kit::button(ui, l("Restore examples"), kit::Look::Secondary, kit::H, None, true).clicked() { crate::script::restore_examples(); }
            ui.add_space(6.0);
            if kit::button(ui, l("Open folder"), kit::Look::Secondary, kit::H, None, true).clicked() {
                if let Some(d) = crate::script::dir() { reveal(&d.join("depth.d.ts")); }
            }
        });
    });
}

// ---------------------------------------------------------------------- Appearance

fn appearance(ui: &mut Ui, st: &Value, call: &mut Call) {
    let mut p = prefs(st);
    let before = p.clone();
    section(ui, l("Style"), l("Terminal: pure black, panels joined by hairlines instead of gaps, square corners, amber accent (the accent and radius can still be changed below)."), |ui| {
        row(ui, l("Style"), |ui| {
            let was = p.terminal;
            seg(ui, &mut p.terminal, &[(false, l("Standard")), (true, l("Terminal"))]);
            if p.terminal != was {
                let d = Prefs::default();
                (p.theme, p.accent, p.radius) = if p.terminal { (ThemePref::Dark, AMBER, 0) } else { (d.theme, d.accent, d.radius) };
            }
        });
    });
    section(ui, l("Colors"), l("The accent marks selection and highlights in the chart and book. Price colors apply to candles, the order book, PnL and buy/sell buttons."), |ui| {
        row(ui, l("Theme"), |ui| {
            seg(ui, &mut p.theme, &[(ThemePref::System, l("System")), (ThemePref::Dark, l("Dark")), (ThemePref::Light, l("Light"))]);
        });
        row_sep(ui);
        row(ui, l("Accent color"), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.color_edit_button_srgb(&mut p.accent).on_hover_text(l("Custom"));
            ui.add_space(6.0);
            for (name, c) in ACCENTS.iter().rev() {
                let (r, resp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
                ui.painter().circle_filled(r.center(), 7.0, Color32::from_rgb(c[0], c[1], c[2]));
                if p.accent == *c { ui.painter().circle_stroke(r.center(), 9.5, egui::Stroke::new(2.0, fg())); }
                if resp.on_hover_text(l(name)).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { p.accent = *c; }
            }
        });
        row_sep(ui);
        row(ui, l("Price colors"), |ui| {
            let name = |red: bool| if red { l("Red up, green down") } else { l("Green up, red down") };
            egui::ComboBox::from_id_salt("set.updown").icon(chevron).width(200.0).selected_text(name(p.red_up)).show_ui(ui, |ui| {
                for v in [false, true] { ui.selectable_value(&mut p.red_up, v, name(v)); }
            });
        });
    });
    section(ui, l("Chart and book"), l("Scales the chart, order book and option chain. The rest of the window follows the system text size."), |ui| {
        row(ui, l("Interface size"), |ui| {
            let mut z = p.zoom;
            if slider(ui, &mut z, 0.85, 1.3, 0.05, |v| format!("{:.0}%", v * 100.0)) { p.zoom = z; }
        });
        row_sep(ui);
        row(ui, l("Corner radius"), |ui| {
            let mut r = p.radius as f32;
            if slider(ui, &mut r, 0.0, 12.0, 1.0, |v| format!("{v:.0} pt")) { p.radius = r as u8; }
        });
    });
    section(ui, "", "", |ui| {
        ui.horizontal(|ui| {
            ui.set_min_height(36.0);
            if kit::button(ui, l("Restore Default Appearance"), kit::Look::Secondary, kit::H, None, !p.default_look()).clicked() {
                // only what default_look compares: a whole default Prefs also dropped the proxy, hotkeys and the rest
                let d = Prefs::default();
                (p.theme, p.accent, p.red_up, p.zoom, p.radius, p.terminal) = (d.theme, d.accent, d.red_up, d.zoom, d.radius, d.terminal);
            }
        });
    });
    set_prefs(&before, &p, call);
}

// ---------------------------------------------------------------------- Trading

fn trading(ui: &mut Ui, st: &Value, call: &mut Call, resetting: &mut bool) {
    let mut r: Policy = serde_json::from_value(st["route"].clone()).unwrap_or_default();
    let r0 = r.clone();
    let mut p = prefs(st);
    let p0 = p.clone();
    let venue = st["trade"]["venue"].as_str().unwrap_or("").to_string();
    let tradable: Vec<String> = st["tradable"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    section(ui, l("Demo trading"), l("A simulated account on every venue, no API keys needed. Market orders walk the venue's own live book; a limit order fills only when the price trades through it (you are last in the queue). Funding at the venue's own rate, liquidation at 0.5% maintenance margin, fees from the table below. Nothing is sent to an exchange. The starting balance applies from the next reset."), |ui| {
        row(ui, l("Demo account"), |ui| { kit::switch(ui, &mut p.demo); });
        row_sep(ui);
        number(ui, l("Starting balance"), &mut p.demo_balance, 0, "USDT");
        row_sep(ui);
        row(ui, l("Reset demo account"), |ui| {
            if kit::button(ui, l("Reset"), kit::Look::Danger, kit::H_SM + 2.0, None, true).clicked() { *resetting = true; }
        });
    });
    let foot = if r.smart {
        l("Smart routing picks venues by fee-adjusted price from each venue's own book and can split large orders. The preferred venue drives the order panel's book and limits.")
    } else { l("Every order goes to the trading venue.") };
    section(ui, l("Order routing"), foot, |ui| {
        row(ui, l("Routing"), |ui| {
            seg(ui, &mut r.smart, &[(true, l("Smart")), (false, l("Fixed venue"))]);
        });
        row_sep(ui);
        row(ui, l(if r.smart { "Preferred venue" } else { "Trading venue" }), |ui| {
            let tag = |ex: &str| match Exchange::parse(ex) {
                Some(e) if !trade::VERIFIED.contains(&e) => format!("{ex} ({})", l("untested")),
                _ => ex.to_string(),
            };
            egui::ComboBox::from_id_salt("set.venue").icon(chevron).width(200.0).selected_text(tag(&venue)).show_ui(ui, |ui| {
                for ex in &tradable {
                    if ui.selectable_label(*ex == venue, tag(ex)).clicked() && *ex != venue { let _ = call(json!({"op": "set_trade_venue", "ex": ex})); }
                }
            });
        });
    });
    section(ui, l("Smart routing"), l("Each leg is priced on its venue's real bid/ask, never the composite index. Venues whose book is stale or too far from the others are skipped."), |ui| {
        ui.add_enabled_ui(r.smart, |ui| {
            row(ui, l("Allow split orders"), |ui| { kit::switch(ui, &mut r.allow_split); });
            row_sep(ui);
            let split = r.allow_split;
            ui.add_enabled_ui(split, |ui| {
                row(ui, l("Maximum legs"), |ui| { stepper(ui, &mut r.max_legs, 1, 4); });
                row_sep(ui);
                number(ui, l("Split when saving at least"), &mut r.split_bps, 1, "bp");
                row_sep(ui);
                number(ui, l("Minimum notional to split"), &mut r.min_split_notional, 0, "USDT");
            });
            row_sep(ui);
            number(ui, l("Maximum slippage"), &mut r.max_slip_bps, 1, "bp");
            row_sep(ui);
            number(ui, l("Maximum venue dispersion"), &mut r.max_disp_bps, 1, "bp");
            row_sep(ui);
            let mut ms = r.max_stale_ms as f64;
            if number(ui, l("Ignore books older than"), &mut ms, 0, "ms") { r.max_stale_ms = ms.round().max(0.0) as i64; }
        });
    });
    section(ui, l("Orders"), l("Shows an order summary before it is sent."), |ui| {
        row(ui, l("Confirm before sending orders"), |ui| { kit::switch(ui, &mut p.confirm); });
        row_sep(ui);
        row(ui, l("Fill sound"), |ui| {
            let sounds = super::chart::sounds();
            let name = sounds.iter().find(|x| x.0 == p.fill_sound).map_or(p.fill_sound.clone(), |x| x.1.clone());
            egui::ComboBox::from_id_salt("set.fill_sound").icon(chevron).width(200.0).selected_text(name).height(320.0).show_ui(ui, |ui| {
                // choosing one plays it
                for (id, name) in &sounds {
                    if ui.selectable_label(*id == p.fill_sound, name).clicked() { super::chart::play_sound(id); p.fill_sound = id.clone(); }
                }
            });
        });
    });
    section(ui, l("Risk limits"), l("0 turns a limit off. Checked before every perp order Depth sends (order panel, hotkeys, chart, scaled, TWAP) and shown in the order preview; closes are never blocked. The price band compares a limit price with the venue's own mark price. The position limit counts the symbol on every venue, both sides. The day's PnL is the change in equity since local midnight, so funding and transfers made outside Depth count."), |ui| {
        number(ui, l("Maximum order value"), &mut p.risk.max_order_usdt, 0, "USDT");
        row_sep(ui);
        number(ui, l("Price band around the mark"), &mut p.risk.band_bps, 0, "bp");
        row_sep(ui);
        number(ui, l("Maximum position per symbol"), &mut p.risk.max_pos_usdt, 0, "USDT");
        row_sep(ui);
        number(ui, l("Daily loss stop"), &mut p.risk.daily_loss_usdt, 0, "USDT");
        row_sep(ui);
        row(ui, l("PnL today (equity since local midnight)"), |ui| {
            if kit::button(ui, l("Reset"), kit::Look::Secondary, kit::H_SM, None, true).on_hover_text(l("Count the day from now")).clicked() { let _ = call(json!({"op": "risk_reset"})); }
            let d = st["risk"]["day_pnl"].as_f64();
            let col = if st["risk"]["blocked"] == true { dn() } else { fg() };
            ui.label(RichText::new(d.map_or("–".into(), |d| format!("{d:+.2} USDT"))).font(mono_m(12.5)).color(col));
        });
    });
    section(ui, l("Fees (your tier)"), l("Taker / maker in percent per fill. Used for fee estimates and routing; enter your VIP tier's rates."), |ui| {
        for (i, k) in tradable.iter().enumerate() {
            if i > 0 { row_sep(ui); }
            let (mut tk, mut mk) = p.fees.get(k).copied().unwrap_or(DEFAULT_FEES);
            ui.horizontal(|ui| {
                ui.set_min_height(36.0);
                if let Some(ex) = Exchange::parse(k) {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                    icon(ui.painter(), ex, r, false);
                    ui.add_space(8.0);
                }
                ui.label(RichText::new(k).font(prop_m(12.5)).color(fg()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add_sized([36.0, 20.0], egui::Label::new(RichText::new("%").font(prop(12.5)).color(mu())));
                    let b = num_field(ui, (k, "m"), &mut mk, 3, "");
                    ui.label(RichText::new("/").color(dim()));
                    let a = num_field(ui, (k, "t"), &mut tk, 3, "");
                    if a || b { p.fees.insert(k.clone(), (tk.clamp(-0.05, 0.2), mk.clamp(-0.05, 0.2))); }
                });
            });
        }
    });
    if r != r0 { let _ = call(json!({"op": "set_route", "route": r})); }
    set_prefs(&p0, &p, call);
}

/// Number row with a unit column; true when the value changed.
fn number(ui: &mut Ui, title: &str, v: &mut f64, decimals: usize, unit: &str) -> bool {
    let mut changed = false;
    row(ui, title, |ui| {
        ui.add_sized([36.0, 20.0], egui::Label::new(RichText::new(unit).font(prop(12.5)).color(mu())));
        let mut x = *v;
        if num_field(ui, title, &mut x, decimals, "") && x.is_finite() && x >= 0.0 { *v = x; changed = true; }
    });
    changed
}

/// Value with − / + buttons.
fn stepper(ui: &mut Ui, v: &mut usize, lo: usize, hi: usize) {
    ui.spacing_mut().item_spacing.x = 0.0;
    ui.spacing_mut().item_spacing.x = 4.0;
    if kit::button(ui, "+", kit::Look::Secondary, kit::H_SM, Some(26.0), *v < hi).clicked() { *v += 1; }
    if kit::button(ui, "−", kit::Look::Secondary, kit::H_SM, Some(26.0), *v > lo).clicked() { *v -= 1; }
    ui.add_space(8.0);
    ui.label(RichText::new(v.to_string()).font(mono_m(13.0)).color(fg_strong()));
}

// ---------------------------------------------------------------------- form pieces

/// Grouped form section: overline header, a panel2 group (radius 4, hairline), note below.
fn section(ui: &mut Ui, header: &str, foot: &str, rows: impl FnOnce(&mut Ui)) {
    ui.add_space(18.0);
    if !header.is_empty() {
        kit::overline(ui, header);
        ui.add_space(6.0);
    }
    egui::Frame::new().fill(panel2()).corner_radius(kit::rad()).stroke(egui::Stroke::new(1.0, line())).inner_margin(egui::Margin::symmetric(14, 2)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        rows(ui);
    });
    footer(ui, foot);
}

fn footer(ui: &mut Ui, text: &str) {
    if text.is_empty() { return; }
    ui.add_space(6.0);
    kit::note(ui, text, dim());
}

/// Label on the left (12.5), control right-aligned; 40 px rows.
fn row(ui: &mut Ui, title: &str, control: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(40.0);
        ui.label(RichText::new(title).font(prop(12.5)).color(fg()));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

/// kit::segments at a fixed 220 px (it fills the width it is given).
fn seg<T: PartialEq + Copy>(ui: &mut Ui, sel: &mut T, items: &[(T, &str)]) {
    ui.allocate_ui(egui::vec2(220.0, kit::H), |ui| { kit::segments(ui, sel, items, kit::H); });
}

/// Sidebar glyph, stroked in `col` (16 px).
fn pane_icon(p: &egui::Painter, r: egui::Rect, i: usize, col: Color32) {
    let c = r.center();
    let s = egui::Stroke::new(1.4, col);
    let v = egui::vec2;
    match i {
        0 => {
            // gear: ring and eight teeth
            for k in 0..8 {
                let d = egui::Vec2::angled(k as f32 * std::f32::consts::FRAC_PI_4);
                p.line_segment([c + d * 5.0, c + d * 7.5], egui::Stroke::new(2.0, col));
            }
            p.circle_stroke(c, 4.6, s);
            p.circle_filled(c, 1.6, col);
        }
        1 => {
            // half-filled circle (theme)
            p.circle_stroke(c, 6.5, s);
            let pts: Vec<egui::Pos2> = (0..=16).map(|k| c + egui::Vec2::angled(-std::f32::consts::FRAC_PI_2 + k as f32 / 16.0 * std::f32::consts::PI) * 6.5).collect();
            p.add(egui::Shape::convex_polygon(pts, col, egui::Stroke::NONE));
        }
        2 => {
            p.add(egui::Shape::line(vec![c + v(-7.0, 5.0), c + v(-2.5, 0.0), c + v(0.5, 2.5), c + v(6.5, -4.5)], s));
            p.line_segment([c + v(6.5, -4.5), c + v(2.5, -4.5)], s);
            p.line_segment([c + v(6.5, -4.5), c + v(6.5, -0.5)], s);
        }
        3 => {
            p.circle_stroke(c + v(-3.5, 0.0), 3.4, s);
            p.line_segment([c + v(-0.1, 0.0), c + v(7.0, 0.0)], s);
            p.line_segment([c + v(4.5, 0.0), c + v(4.5, 3.0)], s);
            p.line_segment([c + v(6.8, 0.0), c + v(6.8, 2.5)], s);
        }
        4 => {
            // keyboard: outline, two rows of keys, space bar
            p.rect_stroke(egui::Rect::from_center_size(c, v(15.0, 10.0)), 2, s, egui::StrokeKind::Middle);
            for k in 0..4 { p.circle_filled(c + v(-4.5 + k as f32 * 3.0, -2.2), 0.9, col); }
            p.line_segment([c + v(-3.5, 2.3), c + v(3.5, 2.3)], s);
        }
        5 => {
            // server: two stacked units, a status dot each
            for dy in [-3.6, 3.6] {
                p.rect_stroke(egui::Rect::from_center_size(c + v(0.0, dy), v(14.0, 6.0)), 1.5, s, egui::StrokeKind::Middle);
                p.circle_filled(c + v(-3.8, dy), 1.0, col);
            }
        }
        6 => {
            // scripts: </>
            p.line_segment([c + v(-3.0, -4.0), c + v(-7.0, 0.0)], s);
            p.line_segment([c + v(-7.0, 0.0), c + v(-3.0, 4.0)], s);
            p.line_segment([c + v(3.0, -4.0), c + v(7.0, 0.0)], s);
            p.line_segment([c + v(7.0, 0.0), c + v(3.0, 4.0)], s);
            p.line_segment([c + v(1.5, -6.0), c + v(-1.5, 6.0)], s);
        }
        _ => {
            p.circle_stroke(c, 6.8, s);
            p.circle_filled(c + v(0.0, -3.2), 1.1, col);
            p.line_segment([c + v(0.0, -1.0), c + v(0.0, 3.8)], egui::Stroke::new(1.6, col));
        }
    }
}

/// Orange shield with an exclamation mark (withdrawal warning).
fn shield(p: &egui::Painter, r: egui::Rect) {
    let (c, h) = (r.center(), r.height() / 2.0);
    let pts = vec![c + egui::vec2(0.0, -h), c + egui::vec2(h * 0.85, -h * 0.6), c + egui::vec2(h * 0.75, h * 0.2), c + egui::vec2(0.0, h),
                   c + egui::vec2(-h * 0.75, h * 0.2), c + egui::vec2(-h * 0.85, -h * 0.6)];
    p.add(egui::Shape::convex_polygon(pts, WARN, egui::Stroke::NONE));
    p.line_segment([c + egui::vec2(0.0, -h * 0.5), c + egui::vec2(0.0, h * 0.2)], egui::Stroke::new(2.0, Color32::WHITE));
    p.circle_filled(c + egui::vec2(0.0, h * 0.5), 1.2, Color32::WHITE);
}

fn warn_triangle(p: &egui::Painter, r: egui::Rect) {
    let (c, h) = (r.center(), r.height() / 2.0);
    p.add(egui::Shape::convex_polygon(vec![c + egui::vec2(0.0, -h), c + egui::vec2(h, h * 0.8), c + egui::vec2(-h, h * 0.8)], WARN, egui::Stroke::NONE));
    p.line_segment([c + egui::vec2(0.0, -h * 0.35), c + egui::vec2(0.0, h * 0.25)], egui::Stroke::new(1.6, Color32::WHITE));
    p.circle_filled(c + egui::vec2(0.0, h * 0.55), 1.0, Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_prefs_patch_keeps_the_rest() {
        let cur = Prefs { proxy: ProxyMode::Custom, fill_sound: "none".into(), ..Default::default() };
        let m = merge_prefs(&cur, &json!({"theme": "dark", "radius": 5})).unwrap();
        assert!(m.theme == ThemePref::Dark && m.radius == 5);
        assert!(m.hotkeys == cur.hotkeys && m.proxy == ProxyMode::Custom && m.fill_sound == "none");
        // a value that does not parse is refused whole
        assert!(merge_prefs(&cur, &json!({"zoom": "x"})).is_err() && merge_prefs(&cur, &json!([1])).is_err());
        // demo is off by default, and settings saved before it existed load with it off
        let d = Prefs::default();
        assert!(!d.demo && d.demo_balance == 10_000.0);
        let old: Prefs = serde_json::from_value(json!({"theme": "dark"})).unwrap();
        assert!(!old.demo && old.demo_balance == 10_000.0);
        assert!(merge_prefs(&Prefs { demo: true, ..d }, &json!({"theme": "light"})).unwrap().demo);
    }
}
