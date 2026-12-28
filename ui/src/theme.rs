//! Palette, venue colors, fonts (SF Pro / SF Mono / PingFang SC from the system) and style.
use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, FontId, Painter, Rect, TextStyle, TextureHandle};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use depth::Exchange;

static LIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Light palette in effect; set every frame from egui's resolved theme (Settings > Appearance:
/// system / dark / light).
pub fn set_light(on: bool) { LIGHT.store(on, Relaxed); }
pub fn light() -> bool { LIGHT.load(Relaxed) }
/// Terminal style (Settings > Appearance): pure black, panels joined by hairlines instead of gutters.
static TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn set_term(on: bool) { TERM.store(on, Relaxed); }
pub fn term() -> bool { TERM.load(Relaxed) && !light() }
static RADIUS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(4);
pub fn set_radius(r: u8) { RADIUS.store(r.min(12), Relaxed); }
pub fn radius() -> u8 { RADIUS.load(Relaxed) }
const fn pick(d: Color32, l: Color32, light: bool) -> Color32 { if light { l } else { d } }
/// Translucent overlays (white on dark, black on light): they read the same on any panel.
const fn veil(a: u8, light: bool) -> Color32 { if light { Color32::from_rgba_premultiplied(0, 0, 0, a) } else { Color32::from_rgba_premultiplied(a, a, a, a) } }
pub fn panel2() -> Color32 { veil(if light() { 8 } else { 10 }, light()) }
pub fn hl() -> Color32 { veil(if light() { 14 } else { 18 }, light()) }
pub fn line() -> Color32 { veil(if light() { 15 } else if term() { 30 } else { 20 }, light()) }
pub fn grid() -> Color32 { veil(if light() { 10 } else { 14 }, light()) }
/// stronger hairline (selected segment, hovered widget)
pub fn edge() -> Color32 { veil(if light() { 26 } else { 41 }, light()) }
pub fn fg() -> Color32 { pick(Color32::from_rgb(0xd5, 0xd1, 0xcd), Color32::from_rgb(0x26, 0x24, 0x22), light()) }
/// strongest text: selected tabs, headline values
pub fn fg_strong() -> Color32 { pick(Color32::WHITE, Color32::from_rgb(0x19, 0x16, 0x13), light()) }
pub fn mu() -> Color32 { pick(Color32::from_rgb(0x92, 0x8d, 0x86), Color32::from_rgb(0x72, 0x6e, 0x68), light()) }
pub fn dim() -> Color32 { pick(Color32::from_rgb(0x72, 0x6e, 0x68), Color32::from_rgb(0x92, 0x8d, 0x86), light()) }
/// opaque fill for labels painted over the chart
/// crosshair tags on the axes (white text on it in both themes, as TradingView does)
pub fn cross_bg() -> Color32 { pick(Color32::from_rgb(0x33, 0x31, 0x2f), Color32::from_rgb(0x26, 0x24, 0x22), light()) }
pub fn label_bg() -> Color32 { pick(Color32::from_rgb(0x26, 0x24, 0x22), Color32::from_rgb(0xef, 0xed, 0xec), light()) }
/// off-state track of switches and sliders
pub fn track() -> Color32 { pick(Color32::from_rgb(0x33, 0x31, 0x2f), Color32::from_rgb(0xe5, 0xe3, 0xe1), light()) }
/// the window behind the panels: the gutters between them read as black seams
pub fn bg() -> Color32 { pick(if term() { Color32::BLACK } else { Color32::from_rgb(0x10, 0x0e, 0x0a) }, Color32::from_rgb(0xef, 0xed, 0xec), light()) }
/// Opaque fill of popups, menus and windows (the panel veils are translucent and would show what is under them).
pub fn popup_bg() -> Color32 { pick(Color32::from_rgb(0x1d, 0x1a, 0x18), Color32::WHITE, light()) }
pub fn panel() -> Color32 { pick(if term() { Color32::BLACK } else { Color32::from_rgb(0x14, 0x12, 0x10) }, Color32::from_rgb(0xf7, 0xf6, 0xf5), light()) }
/// input wells (text fields): a step darker than controls
pub fn well() -> Color32 { pick(if term() { Color32::from_rgb(0x10, 0x0e, 0x0a) } else { Color32::from_rgb(0x19, 0x16, 0x13) }, Color32::from_rgb(0xf3, 0xf2, 0xf1), light()) }

/// User-adjustable colors (Settings > Appearance), packed 0xRRGGBB; read every frame.
static ACCENT_C: AtomicU32 = AtomicU32::new(0xf58a3d);
static RED_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// green / red per theme: brighter on dark so text reads, deeper on light
const GREEN: (Color32, Color32) = (Color32::from_rgb(0x5c, 0xc0, 0x9b), Color32::from_rgb(0x38, 0xa6, 0x7c));
const RED: (Color32, Color32) = (Color32::from_rgb(0xd4, 0x4b, 0x62), Color32::from_rgb(0xbc, 0x26, 0x3e));
fn unpack(v: u32) -> Color32 { Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8) }
pub fn pack(c: Color32) -> u32 { (c.r() as u32) << 16 | (c.g() as u32) << 8 | c.b() as u32 }
pub fn accent() -> Color32 { unpack(ACCENT_C.load(Relaxed)) }
/// Rising / buy color (green by default; red when the user picks red-up).
pub fn up() -> Color32 { let c = if RED_UP.load(Relaxed) { RED } else { GREEN }; pick(c.0, c.1, light()) }
pub fn dn() -> Color32 { let c = if RED_UP.load(Relaxed) { GREEN } else { RED }; pick(c.0, c.1, light()) }
pub fn set_palette(accent: Color32, red_up: bool) { ACCENT_C.store(pack(accent), Relaxed); RED_UP.store(red_up, Relaxed); }
pub const WARN: Color32 = Color32::from_rgb(0xe8, 0xa3, 0x3d);
pub const PURPLE: Color32 = Color32::from_rgb(0x9b, 0x8c, 0xf0);

pub fn ex_color(e: Exchange) -> Color32 {
    match e {
        Exchange::Binance => Color32::from_rgb(0xe0, 0xb9, 0x3a),
        Exchange::Bybit => Color32::from_rgb(0xf0, 0x8a, 0x3c),
        Exchange::Bitget => Color32::from_rgb(0x2b, 0xc4, 0xc8),
        Exchange::Okx => Color32::from_rgb(0xd8, 0xdd, 0xe3),
        Exchange::Mexc => Color32::from_rgb(0x3d, 0x7f, 0xe8),
        Exchange::Coinbase => Color32::from_rgb(0x55, 0x8c, 0xff),
        Exchange::Kraken => Color32::from_rgb(0x8f, 0x6c, 0xf2),
        Exchange::Gate => Color32::from_rgb(0x2e, 0xbd, 0x85),
        Exchange::Hyperliquid => Color32::from_rgb(0x6f, 0xe0, 0xc8),
        Exchange::Lighter => Color32::from_rgb(0xe8, 0x6a, 0xb8),
        Exchange::Deribit => Color32::from_rgb(0x2a, 0xa8, 0xff),
        Exchange::Bitfinex => Color32::from_rgb(0x16, 0xb1, 0x57),
        Exchange::Bitstamp => Color32::from_rgb(0x3c, 0xb8, 0x6e),
    }
}

fn icon_png(e: Exchange) -> &'static [u8] {
    match e {
        Exchange::Binance => include_bytes!("../../assets/icons/binance.png"),
        Exchange::Bybit => include_bytes!("../../assets/icons/bybit.png"),
        Exchange::Bitget => include_bytes!("../../assets/icons/bitget.png"),
        Exchange::Okx => include_bytes!("../../assets/icons/okx.png"),
        Exchange::Mexc => include_bytes!("../../assets/icons/mexc.png"),
        Exchange::Coinbase => include_bytes!("../../assets/icons/coinbase.png"),
        Exchange::Kraken => include_bytes!("../../assets/icons/kraken.png"),
        Exchange::Gate => include_bytes!("../../assets/icons/gate.png"),
        Exchange::Hyperliquid => include_bytes!("../../assets/icons/hyperliquid.png"),
        Exchange::Lighter => include_bytes!("../../assets/icons/lighter.png"),
        Exchange::Deribit => include_bytes!("../../assets/icons/deribit.png"),
        Exchange::Bitfinex => include_bytes!("../../assets/icons/bitfinex.png"),
        Exchange::Bitstamp => include_bytes!("../../assets/icons/bitstamp.png"),
    }
}

pub fn decode_png(bytes: &[u8]) -> Option<egui::ColorImage> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    // palette (indexed) and low-bit images expand to 8-bit RGB(A) / gray
    d.set_transformations(png::Transformations::EXPAND);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()?];
    let info = r.next_frame(&mut buf).ok()?;
    let px = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => px.to_vec(),
        png::ColorType::Rgb => px.chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => px.chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Grayscale => px.iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
        _ => return None,
    };
    Some(egui::ColorImage::from_rgba_unmultiplied([info.width as usize, info.height as usize], &rgba))
}

static ICONS: OnceLock<HashMap<Exchange, TextureHandle>> = OnceLock::new();

/// Exchange logos (assets/icons, from CoinGecko) as round textures.
/// The app icon as a texture (chart watermark), decoded once.
pub fn app_logo(ctx: &egui::Context) -> egui::TextureHandle {
    static LOGO: std::sync::OnceLock<egui::TextureHandle> = std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        let img = decode_png(include_bytes!("../../assets/appicon/icon-1024.png")).unwrap_or_else(|| egui::ColorImage::new([1, 1], vec![Color32::TRANSPARENT]));
        ctx.load_texture("depth-logo", img, egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)))
    }).clone()
}

pub fn load_icons(ctx: &egui::Context) {
    let m = Exchange::ALL.iter().filter_map(|e| {
        let img = decode_png(icon_png(*e))?;
        Some((*e, ctx.load_texture(format!("icon-{e:?}"), img, egui::TextureOptions::LINEAR)))
    }).collect();
    let _ = ICONS.set(m);
}

/// Paint an exchange logo as a circle in `rect`; greyed when `dim`. Falls back to a color dot.
pub fn icon(p: &Painter, e: Exchange, rect: Rect, dim: bool) {
    let tint = if dim { Color32::from_gray(70) } else { Color32::WHITE };
    match ICONS.get().and_then(|m| m.get(&e)) {
        Some(t) => {
            let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            p.add(egui::epaint::RectShape::filled(rect, rect.width() / 2.0, tint).with_texture(t.id(), uv));
        }
        None => { p.circle_filled(rect.center(), rect.width() / 2.0, if dim { self::dim() } else { ex_color(e) }); }
    }
}

/// Queued: only the preload asked (behind on-screen requests); Loading: on screen, fetched first.
enum Coin { Queued, Loading, Ready(TextureHandle), Missing }

static COINS: std::sync::Mutex<Option<HashMap<String, Coin>>> = std::sync::Mutex::new(None);
/// (symbol, context, on screen): on-screen requests overtake the preload queue
static COIN_TX: OnceLock<std::sync::mpsc::Sender<(String, egui::Context, bool)>> = OnceLock::new();

/// Coin logos come from Binance's logo CDN on first use, are cached on disk
/// (~/Library/Caches/Depth/coins; an empty file marks "no logo"), and decode on one
/// background thread. Never blocks the frame.
fn coin_fetcher() -> &'static std::sync::mpsc::Sender<(String, egui::Context, bool)> {
    COIN_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, egui::Context, bool)>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("coin icon runtime");
            let dir = depth::sys::cache_dir().map(|d| d.join("coins"));
            let (mut hi, mut lo) = (std::collections::VecDeque::new(), std::collections::VecDeque::new());
            loop {
                // take everything waiting, so an icon on screen overtakes the rest of the preload
                let first = if hi.is_empty() && lo.is_empty() { match rx.recv() { Ok(m) => Some(m), Err(_) => break } } else { None };
                for (s, c, on_screen) in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                    if on_screen { hi.push_back((s, c)) } else { lo.push_back((s, c)) }
                }
                let Some((sym, ctx)) = hi.pop_front().or_else(|| lo.pop_front()) else { continue };
                // queued twice (preload, then on screen): the first pass settled it
                if COINS.lock().unwrap().as_ref().is_some_and(|m| matches!(m.get(&sym), Some(Coin::Ready(_) | Coin::Missing))) { continue; }
                let path = dir.as_ref().map(|d| d.join(format!("{sym}.png")));
                // no logo anywhere: a marker, re-checked after a week (new listings get logos late)
                let none = dir.as_ref().map(|d| d.join(format!("{sym}.none")));
                let fresh_none = none.as_ref().and_then(|p| std::fs::metadata(p).ok()?.modified().ok()?.elapsed().ok())
                    .is_some_and(|age| age.as_secs() < 7 * 86_400);
                let bytes = match path.as_ref().and_then(|p| std::fs::read(p).ok()).filter(|b| !b.is_empty()) {
                    Some(b) => b,
                    None if fresh_none => { set_coin(&sym, Coin::Missing); continue }
                    None => {
                        // Binance first; OKX also has the stock / commodity perps (XAU, CL, SOXL..)
                        // and answers XML, not a 404, for a symbol it lacks: only a decodable PNG counts
                        let urls = [format!("https://bin.bnbstatic.com/static/assets/logos/{sym}.png"),
                                    format!("https://static.okx.com/cdn/oksupport/asset/currency/icon/{}.png", sym.to_lowercase())];
                        let mut net_err = false;
                        let got = urls.iter().find_map(|url| rt.block_on(async {
                            let Ok(r) = depth::ws::http().get(url).send().await else { net_err = true; return None };
                            if !r.status().is_success() { return None; }
                            r.bytes().await.ok().map(|b| b.to_vec()).filter(|b| decode_png(b).is_some())
                        }));
                        let Some(b) = got else {
                            // network errors are not remembered (retried next launch); "no logo" is
                            if !net_err { if let Some(p) = &none { if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); } let _ = std::fs::write(p, b""); } }
                            set_coin(&sym, Coin::Missing);
                            continue
                        };
                        if let Some(p) = &path { if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); } let _ = std::fs::write(p, &b); }
                        b
                    }
                };
                let state = decode_png(&bytes).map(|img| Coin::Ready(ctx.load_texture(format!("coin-{sym}"), shrink(img, COIN_PX), egui::TextureOptions::LINEAR))).unwrap_or(Coin::Missing);
                set_coin(&sym, state);
                ctx.request_repaint();
            }
        });
        tx
    })
}

fn set_coin(sym: &str, c: Coin) { COINS.lock().unwrap().get_or_insert_with(Default::default).insert(sym.to_string(), c); }

/// Coin logos are drawn at 24 pt at most, so 48 px covers a 2x screen; CDN logos run up to 192 px,
/// which for every listed coin would be ~190 MB of textures instead of ~12 MB.
const COIN_PX: usize = 48;

/// Area-average downscale to `px` square (a no-op for smaller images); averages the premultiplied
/// pixels, so transparent edges do not bleed dark fringes.
fn shrink(img: egui::ColorImage, px: usize) -> egui::ColorImage {
    let [w, h] = img.size;
    if w <= px && h <= px { return img; }
    let (sx, sy) = (w as f32 / px as f32, h as f32 / px as f32);
    let pixels = (0..px * px).map(|i| {
        let (tx, ty) = (i % px, i / px);
        let (x0, x1) = ((tx as f32 * sx) as usize, (((tx + 1) as f32 * sx).ceil() as usize).min(w));
        let (y0, y1) = ((ty as f32 * sy) as usize, (((ty + 1) as f32 * sy).ceil() as usize).min(h));
        let mut acc = [0u32; 4];
        for y in y0..y1 { for x in x0..x1 { for (a, c) in acc.iter_mut().zip(img.pixels[y * w + x].to_array()) { *a += c as u32; } } }
        let n = ((x1 - x0) * (y1 - y0)).max(1) as u32;
        Color32::from_rgba_premultiplied((acc[0] / n) as u8, (acc[1] / n) as u8, (acc[2] / n) as u8, (acc[3] / n) as u8)
    }).collect();
    egui::ColorImage::new([px, px], pixels)
}

/// Queues every listed coin's logo (largest first) so pickers and tables never pop icons in: cached ones
/// decode at once, missing ones download one at a time on the fetcher thread (gentle on a proxy).
pub fn preload_coins(ctx: &egui::Context, syms: impl IntoIterator<Item = String>) {
    let mut g = COINS.lock().unwrap();
    let m = g.get_or_insert_with(Default::default);
    for s in syms {
        let s = coin_name(&s).to_string();
        if m.contains_key(&s) { continue; }
        m.insert(s.clone(), Coin::Queued);
        let _ = coin_fetcher().send((s, ctx.clone(), false));
    }
}

/// The coin without its HIP-3 dex, for logos and narrow labels: "SP500" of "XYZ:SP500".
pub fn coin_name(base: &str) -> &str { base.rsplit(':').next().unwrap_or(base) }

/// Paint a coin logo (base asset, e.g. "BTC") as a circle; a lettered disc until/unless it loads.
pub fn coin_icon(ui: &egui::Ui, sym: &str, rect: Rect) {
    let sym = coin_name(sym);
    let tex = {
        let mut g = COINS.lock().unwrap();
        let m = g.get_or_insert_with(Default::default);
        match m.get(sym) {
            Some(Coin::Ready(t)) => Some(t.id()),
            Some(Coin::Queued) | None => { m.insert(sym.to_string(), Coin::Loading); let _ = coin_fetcher().send((sym.to_string(), ui.ctx().clone(), true)); None }
            Some(_) => None,
        }
    };
    let p = ui.painter();
    match tex {
        Some(id) => { p.add(egui::epaint::RectShape::filled(rect, rect.width() / 2.0, Color32::WHITE).with_texture(id, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)))); }
        None => {
            p.circle_filled(rect.center(), rect.width() / 2.0, hl());
            p.text(rect.center(), egui::Align2::CENTER_CENTER, sym.chars().next().unwrap_or('?'), prop(rect.height() * 0.55), mu());
        }
    }
}

/// Logo followed by a label, as one inline widget.
pub fn icon_label(ui: &mut egui::Ui, e: Exchange, text: impl Into<egui::WidgetText>, dim: bool) -> egui::Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
        icon(ui.painter(), e, r, dim);
        ui.label(text)
    }).inner
}

/// Combo box chevron (replaces egui's filled triangle).
pub fn chevron(ui: &egui::Ui, rect: Rect, _: &egui::style::WidgetVisuals, open: bool) {
    let c = rect.center();
    let (w, h) = (3.5, 2.0);
    let pts = if open { [c + egui::vec2(-w, h), c + egui::vec2(0.0, -h), c + egui::vec2(w, h)] } else { [c + egui::vec2(-w, -h), c + egui::vec2(0.0, h), c + egui::vec2(w, -h)] };
    ui.painter().add(egui::Shape::line(pts.to_vec(), egui::Stroke::new(1.4, mu())));
}

/// Secondary action as accent text (no box); underlined on hover.
pub fn link(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let r = ui.add(egui::Label::new(egui::RichText::new(text).font(prop(12.0)).color(accent())).sense(egui::Sense::click()));
    if r.hovered() { ui.painter().hline(r.rect.x_range(), r.rect.bottom(), egui::Stroke::new(1.0, accent())); }
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

// ---------------------------------------------------------------- controls
// Painted controls with one look: inset fields on bg(), accent for "on", 1px line() borders.

/// iOS-style switch; returns true when toggled.
pub fn toggle(ui: &mut egui::Ui, on: &mut bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(egui::vec2(34.0, 19.0), egui::Sense::click());
    let t = ui.ctx().animate_bool(resp.id, *on);
    let p = ui.painter();
    let track = track().lerp_to_gamma(accent(), t);
    p.rect_filled(r, 10, track);
    let x = egui::lerp((r.left() + 9.5)..=(r.right() - 9.5), t);
    p.circle_filled(egui::pos2(x, r.center().y), 7.5, Color32::WHITE);
    let clicked = resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
    if clicked { *on = !*on; }
    clicked
}

/// Segmented pill group sized to its labels; returns true when the selection changed.
pub fn segment(ui: &mut egui::Ui, labels: &[&str], sel: &mut usize) -> bool {
    let gal: Vec<_> = labels.iter().map(|l| ui.painter().layout_no_wrap(l.to_string(), prop(12.0), fg())).collect();
    let w: f32 = gal.iter().map(|g| g.size().x + 22.0).sum::<f32>() + 4.0;
    let (r, _) = ui.allocate_exact_size(egui::vec2(w, 26.0), egui::Sense::hover());
    ui.painter().rect(r, 7, bg(), egui::Stroke::new(1.0, line()), egui::StrokeKind::Inside);
    let mut x = r.left() + 2.0;
    let mut changed = false;
    for (i, g) in gal.into_iter().enumerate() {
        let cell = egui::Rect::from_min_size(egui::pos2(x, r.top() + 2.0), egui::vec2(g.size().x + 22.0, r.height() - 4.0));
        x = cell.right();
        let resp = ui.interact(cell, ui.id().with(("seg", labels[i])), egui::Sense::click());
        let on = *sel == i;
        if on { ui.painter().rect_filled(cell, 5, hl()); ui.painter().rect_stroke(cell, 5, egui::Stroke::new(1.0, edge()), egui::StrokeKind::Inside); }
        else if resp.hovered() { ui.painter().rect_filled(cell, 5, hl().linear_multiply(0.5)); }
        let col = if on { fg() } else { mu() };
        let g = ui.painter().layout_no_wrap(labels[i].to_string(), prop(12.0), col);
        ui.painter().galley(cell.center() - g.size() / 2.0, g, col);
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on { *sel = i; changed = true; }
    }
    changed
}

/// Slider: thin track, accent fill, round knob, value text on the right.
pub fn slider(ui: &mut egui::Ui, v: &mut f32, lo: f32, hi: f32, step: f32, fmt: impl Fn(f32) -> String) -> bool {
    let (r, resp) = ui.allocate_exact_size(egui::vec2(170.0, 20.0), egui::Sense::click_and_drag());
    let track = egui::Rect::from_min_max(egui::pos2(r.left() + 7.0, r.center().y - 2.0), egui::pos2(r.right() - 7.0, r.center().y + 2.0));
    let f = ((*v - lo) / (hi - lo)).clamp(0.0, 1.0);
    let x = track.left() + track.width() * f;
    let p = ui.painter();
    p.rect_filled(track, 2, self::track());
    p.rect_filled(egui::Rect::from_min_max(track.min, egui::pos2(x, track.max.y)), 2, accent());
    p.circle(egui::pos2(x, track.center().y), 7.0, Color32::WHITE, egui::Stroke::new(2.0, accent()));
    let mut changed = false;
    if let Some(pos) = resp.interact_pointer_pos().filter(|_| resp.dragged() || resp.clicked()) {
        let raw = lo + ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0) * (hi - lo);
        let nv = ((raw / step).round() * step).clamp(lo, hi);
        if nv != *v { *v = nv; changed = true; }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    ui.add_sized(egui::vec2(48.0, 20.0), egui::Label::new(egui::RichText::new(fmt(*v)).font(mono(11.5)).color(fg())));
    changed
}

/// Small inset numeric field with a suffix; edits commit when the text parses.
pub fn num_field(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, v: &mut f64, decimals: usize, suffix: &str) -> bool {
    let (r, _) = ui.allocate_exact_size(egui::vec2(88.0, 24.0), egui::Sense::hover());
    let eid = ui.id().with(("num", id));
    let focused = ui.memory(|m| m.has_focus(eid));
    ui.painter().rect(r, 5, bg(), egui::Stroke::new(1.0, if focused { accent() } else { line() }), egui::StrokeKind::Inside);
    let sw = ui.painter().text(r.right_center() - egui::vec2(8.0, 0.0), egui::Align2::RIGHT_CENTER, suffix, prop(11.0), dim()).width();
    let mut text = ui.data_mut(|d| d.get_temp::<String>(eid)).filter(|_| focused).unwrap_or_else(|| format!("{:.*}", decimals, v));
    let resp = ui.put(egui::Rect::from_min_max(egui::pos2(r.left() + 6.0, r.top() + 2.0), egui::pos2(r.right() - sw - 12.0, r.bottom() - 2.0)),
        egui::TextEdit::singleline(&mut text).id(eid).frame(egui::Frame::NONE).font(mono(12.0)).horizontal_align(egui::Align::RIGHT).vertical_align(egui::Align::Center));
    let mut changed = false;
    if resp.changed() {
        if let Ok(x) = text.trim().parse::<f64>() { if x != *v { *v = x; changed = true; } }
    }
    ui.data_mut(|d| d.insert_temp(eid, text));
    changed
}

/// Hairline between rows of a group.
pub fn row_sep(ui: &mut egui::Ui) {
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), egui::Stroke::new(1.0, line()));
    ui.add_space(1.0);
}

/// Text tab: muted when idle, bright with an accent underline when selected, no fill.
/// The one toggle style used for modes, timeframes, panel tabs and expiries.
pub fn tab(ui: &mut egui::Ui, text: &str, selected: bool, size: f32) -> egui::Response {
    let g = ui.painter().layout_no_wrap(text.to_string(), prop(size), fg());
    let (rect, resp) = ui.allocate_exact_size(g.size() + egui::vec2(12.0, 7.0), egui::Sense::click());
    // text brightens on hover, the underline grows out from the middle when selected (~120 ms)
    let h = ui.ctx().animate_bool_with_time(resp.id.with("hov"), selected || resp.hovered(), 0.12);
    let col = lerp(mu(), fg(), h);
    let g = ui.painter().layout_no_wrap(text.to_string(), prop(size), col);
    ui.painter().galley(rect.center() - g.size() / 2.0, g, col);
    let s = ui.ctx().animate_bool_with_time(resp.id.with("sel"), selected, 0.16);
    if s > 0.0 {
        let half = (rect.width() / 2.0 - 5.0) * s;
        ui.painter().hline(egui::Rangef::new(rect.center().x - half, rect.center().x + half), rect.bottom() - 1.0, egui::Stroke::new(2.0, accent().gamma_multiply(s.max(0.3))));
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Risk gauge (half dial, green -> amber -> red, needle at `risk` 0..1) centred on `c`'s
/// baseline, `r` its radius: drawn next to uniMMR / margin ratio figures.
pub fn risk_gauge(p: &Painter, c: egui::Pos2, r: f32, risk: f32) {
    let risk = risk.clamp(0.0, 1.0);
    let segs = [(0.0, 0.5, up()), (0.5, 0.8, WARN), (0.8, 1.0, dn())];
    let at = |f: f32, rr: f32| { let a = std::f32::consts::PI * (1.0 - f); c + egui::vec2(a.cos(), -a.sin()) * rr };
    for (f0, f1, col) in segs {
        let pts: Vec<egui::Pos2> = (0..=8).map(|i| at(f0 + (f1 - f0) * i as f32 / 8.0, r)).collect();
        p.add(egui::Shape::line(pts, egui::Stroke::new((r * 0.32).max(1.6), col)));
    }
    p.line_segment([c, at(risk, r * 0.78)], egui::Stroke::new(1.4, fg()));
    p.circle_filled(c, (r * 0.18).max(1.4), fg());
}

/// uniMMR as a gauge position: liquidation at 1.05 is the far right, 10 and above the far left.
pub fn mmr_risk(uni_mmr: f64) -> f32 { ((1.0 / uni_mmr.max(1e-9) - 0.1) / (1.0 / 1.05 - 0.1)).clamp(0.0, 1.0) as f32 }

/// Linear blend of two colors (t = 0 gives `a`), for hover / selection fades.
/// The app's theme as the `charting` crate's style (set once per frame, before the chart draws).
pub fn chart_style() -> charting::style::Style {
    use charting::style::{Fonts, Palette, Style};
    let n = |s: &str| FontFamily::Name(s.into());
    Style {
        palette: Palette {
            bg: bg(), panel: panel(), panel2: panel2(), fg: fg(), fg_strong: fg_strong(), muted: mu(), dim: dim(),
            line: line(), edge: edge(), hl: hl(), popup_bg: popup_bg(), label_bg: label_bg(), cross_bg: cross_bg(),
            up: up(), down: dn(), accent: accent(), warn: WARN, purple: PURPLE,
        },
        fonts: Fonts { text: FontFamily::Proportional, text_m: n("m"), text_s: n("s"), num: FontFamily::Monospace, num_m: n("num-m"), num_s: n("num-s") },
        radius: radius(),
        light: light(),
        text: |k| {
            use charting::style::Text as T;
            std::borrow::Cow::Borrowed(super::t(match k {
                T::Bars => "draw.bars", T::PosTarget => "pos.target", T::PosStop => "pos.stop", T::PosLong => "pos.long",
                T::PosShort => "pos.short", T::PosQty => "pos.qty", T::TextHint => "draw.text_hint", _ => return std::borrow::Cow::Borrowed(k.en()),
            }))
        },
    }
}

pub fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()), m(a.a(), b.a()))
}

/// Numbers: Inter with tabular figures (columns of prices line up).
pub fn mono(size: f32) -> FontId { FontId::monospace(size) }
/// Headline numbers and headings: Inter Display, tabular figures.
pub fn display(size: f32) -> FontId { FontId::new(size, FontFamily::Name("display".into())) }
pub fn prop(size: f32) -> FontId { FontId::proportional(size) }
/// UI text, medium (500): values, control text, emphasis.
pub fn prop_m(size: f32) -> FontId { FontId::new(size, FontFamily::Name("m".into())) }
/// UI text, semibold (600): titles, selected tabs, primary buttons.
pub fn prop_s(size: f32) -> FontId { FontId::new(size, FontFamily::Name("s".into())) }
/// Numbers (tabular figures), medium.
pub fn mono_m(size: f32) -> FontId { FontId::new(size, FontFamily::Name("num-m".into())) }
/// Numbers (tabular figures), semibold.
pub fn mono_s(size: f32) -> FontId { FontId::new(size, FontFamily::Name("num-s".into())) }
/// Headline numbers, semibold display cut.
pub fn display_s(size: f32) -> FontId { FontId::new(size, FontFamily::Name("display-s".into())) }

/// Memory-map a system font for the life of the process: only the glyph pages actually used
/// become resident (PingFang.ttc is 75 MB; reading it would keep all of it in RAM).
fn map_font(path: &std::path::Path) -> Option<&'static [u8]> {
    let f = std::fs::File::open(path).ok()?;
    // SAFETY: system font files are read-only and not modified while the app runs.
    let m = unsafe { memmap2::Mmap::map(&f) }.ok()?;
    Some(&Box::leak(Box::new(m))[..])
}

/// First PingFang.ttc under the system asset store (path contains a content hash).
#[cfg(target_os = "macos")]
fn pingfang() -> Option<&'static [u8]> {
    let root = std::path::Path::new("/System/Library/AssetsV2");
    for d in std::fs::read_dir(root).ok()?.flatten() {
        if !d.file_name().to_string_lossy().starts_with("com_apple_MobileAsset_Font") { continue; }
        for a in std::fs::read_dir(d.path()).ok()?.flatten() {
            if let Some(b) = map_font(&a.path().join("AssetData/PingFang.ttc")) { return Some(b); }
        }
    }
    None
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, bytes: &'static [u8], index: u32, families: &[FontFamily]| {
        let mut fd = FontData::from_static(bytes);
        fd.index = index;
        fonts.font_data.insert(name.into(), Arc::new(fd));
        for f in families { fonts.families.entry(f.clone()).or_default().push(name.into()); }
    };
    // Bundled Inter (assets/fonts, OFL) on every OS: UI text, tabular-figure numbers, display
    // numbers. Order matters (first font with the glyph wins): bundled face first, then system
    // CJK / Hangul fallbacks (10-20 MB each, not bundled), then egui's built-ins.
    add("inter", include_bytes!("../../assets/fonts/Inter-Regular.ttf"), 0, &[]);
    add("inter-num", include_bytes!("../../assets/fonts/InterNum-Regular.ttf"), 0, &[]);
    add("inter-display", include_bytes!("../../assets/fonts/InterDisplayNum-Medium.ttf"), 0, &[]);
    // weights (design: values 500, titles / selected 600): egui picks a face per family, so each
    // weight is its own family
    add("inter-m", include_bytes!("../../assets/fonts/Inter-Medium.ttf"), 0, &[]);
    add("inter-s", include_bytes!("../../assets/fonts/Inter-SemiBold.ttf"), 0, &[]);
    add("inter-num-m", include_bytes!("../../assets/fonts/InterNum-Medium.ttf"), 0, &[]);
    add("inter-num-s", include_bytes!("../../assets/fonts/InterNum-SemiBold.ttf"), 0, &[]);
    add("inter-display-s", include_bytes!("../../assets/fonts/InterDisplayNum-SemiBold.ttf"), 0, &[]);
    let sys = |p: &str| map_font(std::path::Path::new(p));
    #[cfg(target_os = "macos")]
    // the system UI font first for symbols Inter lacks (▾ ✓ ⚠); PingFang SC Regular is face 3 of PingFang.ttc; Hiragino Sans GB if it is missing
    let fall = [(sys("/System/Library/Fonts/SFNS.ttf"), 0), (pingfang(), 3), (sys("/System/Library/Fonts/Hiragino Sans GB.ttc"), 0), (sys("/System/Library/Fonts/AppleSDGothicNeo.ttc"), 0)];
    #[cfg(windows)]
    let fall = {
        let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\Fonts\\";
        // Segoe UI + Segoe UI Symbol for symbols Inter lacks; Microsoft YaHei, Yu Gothic, Malgun Gothic
        [(sys(&(dir.clone() + "segoeui.ttf")), 0), (sys(&(dir.clone() + "seguisym.ttf")), 0), (sys(&(dir.clone() + "msyh.ttc")), 0), (sys(&(dir.clone() + "YuGothR.ttc")), 0), (sys(&(dir + "malgun.ttf")), 0)]
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let fall = [(sys("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"), 0), (sys("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc"), 0)];
    let fallbacks: Vec<String> = fall.into_iter().enumerate().filter_map(|(i, (b, face))| b.map(|b| { let n = format!("fb{i}"); add(&n, b, face, &[]); n })).collect();
    // egui's built-in fallbacks (emoji / icon fonts: ⏰ and friends) end every family; the weight
    // families are new entries and would otherwise miss them
    let builtin = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    // `mono()` is the numbers family: Inter with tabular figures, not a monospaced face
    for (fam, first) in [(FontFamily::Proportional, "inter"), (FontFamily::Monospace, "inter-num"), (FontFamily::Name("display".into()), "inter-display"),
                         (FontFamily::Name("m".into()), "inter-m"), (FontFamily::Name("s".into()), "inter-s"),
                         (FontFamily::Name("num-m".into()), "inter-num-m"), (FontFamily::Name("num-s".into()), "inter-num-s"),
                         (FontFamily::Name("display-s".into()), "inter-display-s")] {
        let v = fonts.families.entry(fam).or_default();
        for (i, n) in std::iter::once(first.to_string()).chain(fallbacks.iter().cloned()).enumerate() { v.insert(i, n); }
        for n in &builtin { if !v.contains(n) { v.push(n.clone()); } }
    }
    ctx.set_fonts(fonts);

    for t in [egui::Theme::Dark, egui::Theme::Light] {
        let base = ctx.style_of(t);
        set_light(t == egui::Theme::Light);
        ctx.set_style_of(t, style(&base, t == egui::Theme::Light));
    }
    set_light(false);
    load_icons(ctx);
}

/// Our style on top of egui's for one theme; palette functions must already answer for `light`.
fn style(base: &egui::Style, light: bool) -> egui::Style {
    let mut style = base.clone();
    style.text_styles = [
        (TextStyle::Heading, prop_s(15.0)),
        (TextStyle::Body, prop(12.5)),
        (TextStyle::Button, prop_m(12.5)),
        (TextStyle::Small, prop(11.0)),
        (TextStyle::Monospace, mono(12.0)),
    ].into();
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.button_padding = egui::vec2(10.0, 4.0);
    style.spacing.interact_size.y = 24.0;
    // menus: outer radius = margin + item radius, so the highlighted item's corners run parallel to the menu's
    style.spacing.menu_margin = egui::Margin::same(4);
    // thin scrollbars that float over content instead of eating a gutter
    style.spacing.scroll = egui::style::ScrollStyle::floating();
    style.animation_time = 0.12;
    let v = &mut style.visuals;
    *v = if light { egui::Visuals::light() } else { egui::Visuals::dark() };
    v.override_text_color = Some(fg());
    v.panel_fill = panel();
    v.window_fill = popup_bg();
    v.extreme_bg_color = bg();
    v.faint_bg_color = panel2();
    v.selection.bg_fill = accent().gamma_multiply(0.35);
    v.selection.stroke.color = fg();
    v.window_stroke.color = line();
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = 4.into();
        w.expansion = 0.0;
    }
    v.window_corner_radius = 6.into();
    v.menu_corner_radius = 8.into();
    // soft, wide shadows: popups and dialogs read as layers, not boxes
    v.window_shadow = egui::Shadow { offset: [0, 8], blur: 28, spread: 0, color: Color32::from_black_alpha(if light { 40 } else { 140 }) };
    v.popup_shadow = egui::Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(if light { 32 } else { 120 }) };
    v.window_stroke = egui::Stroke::new(1.0, line());
    v.widgets.open.weak_bg_fill = hl();
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, edge());
    v.widgets.active.bg_stroke = egui::Stroke::new(1.0, accent());
    v.striped = false;
    v.widgets.noninteractive.bg_stroke.color = line();
    v.widgets.noninteractive.fg_stroke.color = mu();
    v.widgets.inactive.weak_bg_fill = panel2();
    v.widgets.inactive.bg_fill = panel2();
    // a hairline so checkboxes and fields stay visible on panel2() surfaces (dialogs)
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, line());
    v.widgets.hovered.weak_bg_fill = hl();
    v.widgets.hovered.bg_fill = hl();
    v.widgets.active.weak_bg_fill = hl();
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coin_logos_shrink_by_area_average() {
        // a 4x4 half transparent, half opaque white image shrinks to 2x2 premultiplied averages
        let px: Vec<Color32> = (0..16).map(|i| if i % 4 < 2 { Color32::TRANSPARENT } else { Color32::WHITE }).collect();
        let img = shrink(egui::ColorImage::new([4, 4], px), 2);
        assert_eq!(img.size, [2, 2]);
        assert_eq!(img.pixels[0], Color32::TRANSPARENT);
        assert_eq!(img.pixels[1], Color32::WHITE);
        // a non-integer ratio (3 -> 2) still covers every source pixel; smaller images are untouched
        let img = shrink(egui::ColorImage::new([3, 3], vec![Color32::WHITE; 9]), 2);
        assert!(img.pixels.iter().all(|c| *c == Color32::WHITE));
        assert_eq!(shrink(egui::ColorImage::new([1, 1], vec![Color32::RED]), 48).size, [1, 1]);
    }

    #[test]
    fn decodes_palette_pngs() {
        // 1x1 indexed PNG whose only palette entry is pure red
        let mut buf = vec![];
        {
            let mut e = png::Encoder::new(&mut buf, 1, 1);
            e.set_color(png::ColorType::Indexed);
            e.set_depth(png::BitDepth::Eight);
            e.set_palette(vec![255u8, 0, 0]);
            e.write_header().unwrap().write_image_data(&[0]).unwrap();
        }
        let img = super::decode_png(&buf).expect("indexed png decodes");
        assert_eq!(img.pixels[0], eframe::egui::Color32::from_rgb(255, 0, 0));
    }
}
