//! Hyperliquid perps (main dex and HIP-3 dexes, USDC-margined; orders signed with an API/agent wallet, EIP-712 + msgpack action hash).
//! Same contract as every venue module trade.rs dispatches to: unified symbols ("BTCUSDT") and base-unit
//! sizes in and out; native coins ("BTC", "xyz:GOLD") and asset ids only inside this file.
//! `Keys.key` = account (main wallet) address, used for every /info query and the private stream;
//! `Keys.secret` = API wallet private key (hex), used only to sign /exchange actions.
//! Signing reproduces hyperliquid-python-sdk `sign_l1_action` (see the tests for its vectors).
use super::*;
use serde::Serialize;
use sha3::{Digest, Keccak256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

fn api() -> &'static str { if testnet() { "https://api.hyperliquid-testnet.xyz" } else { "https://api.hyperliquid.xyz" } }
fn ws_url() -> &'static str { if testnet() { "wss://api.hyperliquid-testnet.xyz/ws" } else { "wss://api.hyperliquid.xyz/ws" } }

/// Market orders are IOC limits this far through the mid (the SDK's DEFAULT_SLIPPAGE).
const SLIPPAGE: f64 = 0.05;
/// Hyperliquid rejects orders below $10 notional.
const MIN_NOTIONAL: f64 = 10.0;

fn f(v: &Value) -> f64 { crate::opt_num(v).unwrap_or(0.0) }
fn user(k: &Keys) -> Result<String> { super::no_demo(k)?; Ok(k.key.trim().to_lowercase()) }
fn unified(coin: &str) -> String { format!("{}USDT", base_sym(coin)) }
/// The app's base for a native coin: "xyz:GOLD" is XAU, "xyz:SP500" XYZ:SP500. A main-dex coin whose name means
/// another asset in the app (PURR, a stock everywhere else) gets an empty dex, ":PURR", so the two never mix.
fn base_sym(coin: &str) -> String {
    let c = coin.to_uppercase();
    if coin.contains(':') { return crate::hunter::unify(Exchange::Hyperliquid, coin).unwrap_or(c); }
    match crate::alias::venue_base(Exchange::Hyperliquid, crate::Market::Perp, &c) { Some(b) if b == c => c, _ => format!(":{c}") }
}
/// Spot coins ("@107", "PURR/USDC") show up in first-dex order lists; only perps are traded here.
fn is_perp(coin: &str) -> bool { !coin.starts_with('@') && !coin.contains('/') }

async fn info(body: Value) -> Result<Value> { ws::post_json(&format!("{}/info", api()), &body).await }

// ---------------------------------------------------------------- meta: symbol -> asset

/// `id`: what actions call the asset: the index in the main dex's universe, 100000 + dex * 10000 + index on HIP-3 dexes.
/// `fee`: what a HIP-3 market multiplies the account's rates by, (deployer's part, growth mode).
#[derive(Clone)]
struct Asset { coin: String, id: u32, sz_dec: u32, usdc: bool, fee: (f64, f64) }

/// "xyz" of "xyz:GOLD", "" on the main dex.
fn dex_of(coin: &str) -> &str { coin.split_once(':').map_or("", |c| c.0) }

/// Every dex's perps by the app's base (`base_sym`), and the HIP-3 dexes with a live market.
struct Meta { at: i64, assets: HashMap<String, Asset>, dexs: Vec<String> }

static META: std::sync::Mutex<Option<Arc<Meta>>> = std::sync::Mutex::new(None);

fn parse_meta(metas: &Value) -> Meta {
    let mut m = Meta { at: crate::now_ms(), assets: HashMap::new(), dexs: vec![] };
    for (d, dex) in metas.as_array().into_iter().flatten().enumerate() {
        for (i, u) in dex["universe"].as_array().into_iter().flatten().enumerate() {
            let (Some(coin), Some(sz)) = (u["name"].as_str(), u["szDecimals"].as_u64()) else { continue };
            let id = if d == 0 { i } else { 100_000 + d * 10_000 + i } as u32;
            // docs "Fees", formula for developers: deployerFeeScale s costs 1 + s below 1, 2s from 1 on
            let s = crate::opt_num(&u["deployerFeeScale"]).unwrap_or(1.0);
            let fee = if d == 0 { (1.0, 1.0) } else { (if s < 1.0 { 1.0 + s } else { 2.0 * s }, if u["growthMode"] == "enabled" { 0.1 } else { 1.0 }) };
            // or_insert: a later dex whose name differs only in case never takes over an older one's symbols
            m.assets.entry(base_sym(coin)).or_insert(Asset { coin: coin.into(), id, sz_dec: sz as u32, usdc: dex["collateralToken"].as_u64().unwrap_or(0) == 0, fee });
            let name = dex_of(coin);
            // testnet has over 200 live dexes; the app only shows mainnet's markets
            if d > 0 && u["isDelisted"] != true && !m.dexs.iter().any(|x| x == name) && (!testnet() || crate::alias::has_dex(name)) { m.dexs.push(name.into()); }
        }
    }
    m
}

/// The metadata at most `max_age` ms old (weight 20 per read); an older copy when the read fails.
async fn meta(max_age: i64) -> Result<Arc<Meta>> {
    let old = META.lock().unwrap().clone();
    if let Some(m) = old.as_ref().filter(|m| crate::now_ms() - m.at < max_age) { return Ok(m.clone()); }
    match info(json!({"type": "allPerpMetas"})).await {
        Ok(v) => { let m = Arc::new(parse_meta(&v)); *META.lock().unwrap() = Some(m.clone()); Ok(m) }
        Err(e) => old.ok_or(e),
    }
}
const HOUR: i64 = 3_600_000;

fn base_of(symbol: &str) -> String {
    let s = symbol.to_uppercase();
    s.strip_suffix("USDT").or(s.strip_suffix("USDC")).unwrap_or(&s).to_string()
}

async fn asset(symbol: &str) -> Result<Asset> {
    let base = base_of(symbol);
    // a copy of any age: ids never change, and a cancel must not wait for a refresh
    if let Some(a) = meta(i64::MAX).await?.assets.get(&base) { return Ok(a.clone()); }
    // a listing newer than the copy
    meta(10_000).await?.assets.get(&base).cloned().ok_or_else(|| anyhow!("hyperliquid: no perp {base}"))
}

/// The account's (taker, maker) rates as `symbol` charges them; a maker rebate takes no part of the deployer's.
/// Unscaled until the metadata is loaded, which `rules` does before anything can be ordered.
pub fn fees(symbol: &str, (taker, maker): (f64, f64)) -> (f64, f64) {
    META.lock().unwrap().as_ref().and_then(|m| m.assets.get(&base_of(symbol)).map(|a| scaled(a.fee, (taker, maker)))).unwrap_or((taker, maker))
}
fn scaled((deployer, growth): (f64, f64), (taker, maker): (f64, f64)) -> (f64, f64) {
    (taker * deployer * growth, maker * growth * if maker > 0.0 { deployer } else { 1.0 })
}

/// One account query on the main dex ("") and on every live HIP-3 dex; all of them or an error.
async fn per_dex(k: &Keys, ty: &str) -> Result<Vec<(String, Value)>> {
    let u = user(k)?;
    let m = meta(HOUR).await?;
    futures_util::future::try_join_all(std::iter::once(String::new()).chain(m.dexs.iter().cloned())
        .map(|d| { let q = info(json!({"type": ty, "user": u, "dex": d})); async move { Ok((d, q.await?)) } })).await
}

// ---------------------------------------------------------------- price / size wire format

/// Decimals a price may carry: 5 significant figures, at most 6 - szDecimals decimals;
/// integers are always valid.
fn px_decimals(px: f64, sz_dec: u32) -> usize {
    let e = px.abs().log10().floor() as i32;
    (4 - e).clamp(0, 6 - sz_dec as i32) as usize
}

/// Smallest price step at `px` (for `Rules.tick`; it changes with the price's magnitude).
fn tick_at(px: f64, sz_dec: u32) -> f64 { 10f64.powi(-(px_decimals(px, sz_dec) as i32)) }

/// Trailing zeros must not reach the signed action ("100.0" and "100" hash differently).
fn wire(s: String) -> String {
    if !s.contains('.') { return s; }
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// A valid Hyperliquid perp price string, rounded to the nearest allowed value.
fn px_str(px: f64, sz_dec: u32) -> String { wire(format!("{:.*}", px_decimals(px, sz_dec), px)) }

/// Size floored to szDecimals.
fn sz_str(qty: f64, sz_dec: u32) -> String { wire(fmt_step(qty, 10f64.powi(-(sz_dec as i32)), true)) }

// ---------------------------------------------------------------- L1 action signing

#[derive(Serialize)]
struct Limit { tif: &'static str }
#[derive(Serialize)]
struct OrderType { limit: Limit }
/// Field order is the msgpack order the server hashes: a, b, p, s, r, t.
#[derive(Serialize)]
struct OrderWire { a: u32, b: bool, p: String, s: String, r: bool, t: OrderType }
#[derive(Serialize)]
struct OrderAction { #[serde(rename = "type")] ty: &'static str, orders: Vec<OrderWire>, grouping: &'static str }
#[derive(Serialize)]
struct CancelWire { a: u32, o: u64 }
#[derive(Serialize)]
struct CancelAction { #[serde(rename = "type")] ty: &'static str, cancels: Vec<CancelWire> }

fn keccak(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Keccak256::new();
    for p in parts { h.update(p); }
    h.finalize().into()
}

/// keccak(msgpack(action) || nonce BE u64 || vault flag 0 || [0 || expiresAfter BE u64]).
/// No vault / subaccount: the agent trades the master account itself.
fn action_hash(action: &impl Serialize, nonce: u64, expires: Option<u64>) -> Result<[u8; 32]> {
    let mut data = rmp_serde::to_vec_named(action)?;
    data.extend(nonce.to_be_bytes());
    data.push(0);
    if let Some(e) = expires { data.push(0); data.extend(e.to_be_bytes()); }
    Ok(keccak(&[&data]))
}

/// EIP-712 digest of the phantom agent {source, connectionId} under domain
/// {name "Exchange", version "1", chainId 1337, verifyingContract 0x0}.
fn agent_digest(connection_id: &[u8; 32], mainnet: bool) -> [u8; 32] {
    let mut chain = [0u8; 32];
    chain[24..].copy_from_slice(&1337u64.to_be_bytes());
    let domain = keccak(&[
        &keccak(&[b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"]),
        &keccak(&[b"Exchange"]), &keccak(&[b"1"]), &chain, &[0u8; 32],
    ]);
    let source: &[u8] = if mainnet { b"a" } else { b"b" };
    let msg = keccak(&[&keccak(&[b"Agent(string source,bytes32 connectionId)"]), &keccak(&[source]), connection_id]);
    keccak(&[b"\x19\x01", &domain, &msg])
}

/// {r, s, v} as the SDK sends it (eth_utils.to_hex of the integers: no leading zeros).
fn sign_digest(secret: &str, digest: &[u8; 32]) -> Result<Value> {
    let key = hex::decode(secret.trim().trim_start_matches("0x")).map_err(|_| anyhow!("hyperliquid: secret is not a hex private key"))?;
    let sk = k256::ecdsa::SigningKey::from_slice(&key).map_err(|_| anyhow!("hyperliquid: invalid private key"))?;
    let (sig, rid) = sk.sign_prehash_recoverable(digest);
    let (r, s) = sig.split_bytes();
    let h = |b: &[u8]| format!("0x{}", hex::encode(b).trim_start_matches('0'));
    Ok(json!({"r": h(&r), "s": h(&s), "v": 27 + rid.to_byte() as u64}))
}

fn sign_l1(secret: &str, action: &impl Serialize, nonce: u64, expires: Option<u64>, mainnet: bool) -> Result<Value> {
    sign_digest(secret, &agent_digest(&action_hash(action, nonce, expires)?, mainnet))
}

/// Unique, increasing nonce (ms timestamp, bumped when two actions share a millisecond).
fn next_nonce() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = crate::now_ms() as u64;
    let prev = LAST.fetch_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst, |l| Some(l.max(now - 1) + 1)).unwrap();
    prev.max(now - 1) + 1
}

/// Signs and posts one L1 action; returns `response.data`. Sent once, never retried: a
/// retried order could fill twice. `expiresAfter` rejects an action stuck in transit
/// (same idea as Bybit's write receive window).
pub(super) async fn exchange(k: &Keys, action: &impl Serialize) -> Result<Value> {
    super::no_demo(k)?;
    let nonce = next_nonce();
    let expires = crate::now_ms() as u64 + RECV_WRITE as u64;
    let sig = sign_l1(&k.secret, action, nonce, Some(expires), !testnet())?;
    let body = json!({"action": serde_json::to_value(action)?, "nonce": nonce, "signature": sig, "vaultAddress": null, "expiresAfter": expires});
    let url = format!("{}/exchange", api());
    ws::check_paused(&url)?;
    let r = ws::trade_http().post(&url).json(&body).send().await?;
    let st = r.status().as_u16();
    let retry_after = r.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let text = r.text().await?;
    ws::note_limit(&url, st, retry_after, &text);
    let v: Value = serde_json::from_str(&text).map_err(|_| anyhow!("hyperliquid /exchange: HTTP {st}: {}", &text[..text.len().min(200)]))?;
    if v["status"] != "ok" { bail!("hyperliquid: {}", v["response"].as_str().map(String::from).unwrap_or_else(|| v["response"].to_string())); }
    Ok(v["response"]["data"].clone())
}

// ---------------------------------------------------------------- venue API

pub async fn rules(symbol: &str) -> Result<Rules> {
    let a = asset(symbol).await?;
    if !a.usdc { bail!("hyperliquid: {} is not margined in USDC; not supported here", a.coin); }
    let v = info(json!({"type": "metaAndAssetCtxs", "dex": dex_of(&a.coin)})).await?;
    let i = v[0]["universe"].as_array().and_then(|u| u.iter().position(|u| u["name"] == a.coin.as_str())).ok_or_else(|| anyhow!("hyperliquid: no perp {}", a.coin))?;
    let mark = f(&v[1][i]["markPx"]);
    let step = 10f64.powi(-(a.sz_dec as i32));
    // ponytail: tick is valid near the current mark only (5 significant figures); place() re-rounds
    // every price with px_str, so a far-away limit is still sent valid
    Ok(Rules { tick: if mark > 0.0 { tick_at(mark, a.sz_dec) } else { 10f64.powi(-(6 - a.sz_dec as i32)) }, step, min_qty: step, min_notional: MIN_NOTIONAL })
}

/// Hyperliquid perps are always one-way; closing is reduce-only.
pub async fn mode(_k: &Keys, _symbol: &str) -> Result<Mode> { Ok(Mode::OneWay) }

pub async fn leverage(k: &Keys, symbol: &str) -> Result<f64> {
    let a = asset(symbol).await?;
    let v = info(json!({"type": "activeAssetData", "user": user(k)?, "coin": a.coin})).await?;
    v["leverage"]["value"].as_f64().ok_or_else(|| anyhow!("hyperliquid: no leverage for {symbol}"))
}

/// Order wire for a request; `mid` prices market orders (IOC through the mid by SLIPPAGE).
fn order_wire(req: &OrderReq, a: &Asset, mid: f64) -> Result<OrderWire> {
    let buy = req.side() == Side::Buy;
    let (px, tif) = match req.kind {
        Kind::Limit { price, tif } => (price, match tif { Tif::Gtc => "Gtc", Tif::Ioc => "Ioc", Tif::PostOnly => "Alo", Tif::Fok => bail!("hyperliquid has no fill-or-kill orders") }),
        Kind::Market => {
            if !(mid > 0.0) { bail!("hyperliquid: no price for a market order"); }
            (mid * if buy { 1.0 + SLIPPAGE } else { 1.0 - SLIPPAGE }, "Ioc")
        }
        Kind::Bbo { .. } => bail!("hyperliquid has no BBO orders"),
        Kind::Stop { .. } | Kind::Trailing { .. } => bail!("hyperliquid: conditional orders are not supported here yet"),
    };
    let s = sz_str(req.qty, a.sz_dec);
    if s.parse::<f64>().unwrap_or(0.0) <= 0.0 { bail!("size below the {} lot", 10f64.powi(-(a.sz_dec as i32))); }
    Ok(OrderWire { a: a.id, b: buy, p: px_str(px, a.sz_dec), s, r: req.close, t: OrderType { limit: Limit { tif } } })
}

pub async fn place(k: &Keys, req: &OrderReq, _r: &Rules, ref_px: f64, _mode: Mode) -> Result<String> {
    let a = asset(&req.symbol).await?;
    // a market order is priced from a fresh mid (weight 2), as the SDK does; the UI's ref_px
    // may be as old as the confirmation dialog, but beats an order held back by a spent REST budget
    let mid = if matches!(req.kind, Kind::Market) {
        tokio::time::timeout(std::time::Duration::from_secs(2), info(json!({"type": "allMids", "dex": dex_of(&a.coin)}))).await.ok().and_then(|r| r.ok()).and_then(|m| crate::opt_num(&m[&a.coin])).unwrap_or(ref_px)
    } else { ref_px };
    let action = OrderAction { ty: "order", orders: vec![order_wire(req, &a, mid)?], grouping: "na" };
    let d = exchange(k, &action).await?;
    let st = &d["statuses"][0];
    if let Some(e) = st["error"].as_str() { bail!("hyperliquid: {e}{}", margin_hint(e, &a.coin)); }
    let oid = st["resting"]["oid"].as_u64().or(st["filled"]["oid"].as_u64()).ok_or_else(|| anyhow!("hyperliquid: unexpected order status {st}"))?;
    Ok(oid.to_string())
}

/// What a refusal for margin leaves out on a HIP-3 market.
fn margin_hint(e: &str, coin: &str) -> String {
    match dex_of(coin) {
        d if !d.is_empty() && e.to_lowercase().contains("insufficient margin") => format!(" ({coin} is margined on the {d} dex: move USDC there or switch the account to unified on Hyperliquid)"),
        _ => String::new(),
    }
}

/// Native TWAP (`twapOrder`): the venue slices `qty` over `minutes` (1-1440), every 30 s, with
/// at most 3% slippage per slice; `randomize` jitters the timing. Field order matters: the action
/// is msgpack-hashed for the signature.
#[derive(Serialize)]
struct TwapWire { a: u32, b: bool, s: String, r: bool, m: u32, t: bool }
#[derive(Serialize)]
struct TwapAction { #[serde(rename = "type")] ty: &'static str, twap: TwapWire }
#[derive(Serialize)]
struct TwapCancelAction { #[serde(rename = "type")] ty: &'static str, a: u32, t: u64 }

pub async fn place_twap(k: &Keys, req: &OrderReq, minutes: u32, randomize: bool) -> Result<String> {
    if !(1..=1440).contains(&minutes) { bail!("hyperliquid: TWAP duration must be 1 to 1440 minutes"); }
    let a = asset(&req.symbol).await?;
    let s = sz_str(req.qty, a.sz_dec);
    if s.parse::<f64>().unwrap_or(0.0) <= 0.0 { bail!("size below the {} lot", 10f64.powi(-(a.sz_dec as i32))); }
    let action = TwapAction { ty: "twapOrder", twap: TwapWire { a: a.id, b: req.side() == Side::Buy, s, r: req.close, m: minutes, t: randomize } };
    let d = exchange(k, &action).await?;
    if let Some(e) = d["status"]["error"].as_str() { bail!("hyperliquid: {e}{}", margin_hint(e, &a.coin)); }
    let id = d["status"]["running"]["twapId"].as_u64().ok_or_else(|| anyhow!("hyperliquid: unexpected TWAP status {}", d["status"]))?;
    Ok(id.to_string())
}

pub async fn cancel_twap(k: &Keys, symbol: &str, id: &str) -> Result<()> {
    let a = asset(symbol).await?;
    let t: u64 = id.parse().map_err(|_| anyhow!("hyperliquid: bad TWAP id {id}"))?;
    let d = exchange(k, &TwapCancelAction { ty: "twapCancel", a: a.id, t }).await?;
    if d["status"] == "success" { Ok(()) } else { bail!("hyperliquid: {}", d["status"]["error"].as_str().map(String::from).unwrap_or_else(|| d["status"].to_string())) }
}

/// `modify` action. `always_place` (`a`) is left out (false; the docs reject `a: false` in the hash): the new
/// order is placed only if the cancel of the old one succeeded, and must be Alo or a non-marketable Gtc.
#[derive(Serialize)]
struct ModifyAction { #[serde(rename = "type")] ty: &'static str, oid: u64, order: OrderWire }

/// Modify of a resting limit order: same side, time in force (Alo stays Alo) and reduce-only. The venue places a
/// fresh order with a new oid, so `s` is what is left to fill: the new total minus what already filled.
fn modify_action(o: &OpenOrder, a: &Asset, px: &str, qty: &str) -> Result<ModifyAction> {
    if o.trigger.is_some() { bail!("hyperliquid: a trigger order cannot be amended here"); }
    let oid: u64 = o.id.parse().map_err(|_| anyhow!("hyperliquid: bad order id {}", o.id))?;
    let (px, qty): (f64, f64) = (px.parse()?, qty.parse()?);
    let s = sz_str(qty - o.filled, a.sz_dec);
    if s.parse::<f64>().unwrap_or(0.0) <= 0.0 { bail!("hyperliquid: new size must exceed the filled {}", o.filled); }
    let tif = if post_only(o) { "Alo" } else { "Gtc" };
    Ok(ModifyAction { ty: "modify", oid, order: OrderWire { a: a.id, b: o.side == Side::Buy, p: px_str(px, a.sz_dec), s, r: o.reduce_only, t: OrderType { limit: Limit { tif } } } })
}

/// Change a resting limit order in one request (it gets a new id, which the stream pushes): `px` and `qty` are the new price and the new TOTAL size,
/// already on the venue grid as strings, in the same units as `OpenOrder.qty` / `OpenOrder.price`.
pub async fn amend(k: &Keys, o: &OpenOrder, px: &str, qty: &str, _r: &Rules) -> Result<()> {
    let a = asset(&o.symbol).await?;
    let d = exchange(k, &modify_action(o, &a, px, qty)?).await?;
    // success is `{"type": "default"}` (no data); a status list, when present, may carry the error
    if let Some(e) = d["statuses"][0]["error"].as_str() { bail!("hyperliquid: {e}"); }
    Ok(())
}

pub async fn cancel(k: &Keys, symbol: &str, id: &str) -> Result<()> {
    let a = asset(symbol).await?;
    let o: u64 = id.parse().map_err(|_| anyhow!("hyperliquid: bad order id {id}"))?;
    let d = exchange(k, &CancelAction { ty: "cancel", cancels: vec![CancelWire { a: a.id, o }] }).await?;
    let st = &d["statuses"][0];
    if st == "success" { Ok(()) } else { bail!("hyperliquid: {}", st["error"].as_str().map(String::from).unwrap_or_else(|| st.to_string())) }
}

/// One `assetPositions[].position` row (REST clearinghouseState and its WS push share the shape).
fn position(p: &Value) -> Position {
    let szi = f(&p["szi"]);
    let qty = szi.abs();
    Position {
        ex: Exchange::Hyperliquid, symbol: unified(p["coin"].as_str().unwrap_or_default()), side: if szi < 0.0 { Side::Sell } else { Side::Buy },
        qty, entry: f(&p["entryPx"]), mark: if qty > 0.0 { f(&p["positionValue"]) / qty } else { 0.0 },
        liq: crate::opt_num(&p["liquidationPx"]).filter(|x| *x > 0.0), upnl: f(&p["unrealizedPnl"]),
        lev: f(&p["leverage"]["value"]), margin: f(&p["marginUsed"]),
        cross: p["leverage"]["type"].as_str().map(|t| t == "cross"),
    }
}

fn positions_of(cs: &Value) -> Vec<Position> {
    cs["assetPositions"].as_array().into_iter().flatten().map(|a| position(&a["position"])).filter(|p| p.qty > 0.0).collect()
}

pub async fn positions(k: &Keys) -> Result<Vec<Position>> {
    Ok(per_dex(k, "clearinghouseState").await?.iter().flat_map(|(_, cs)| positions_of(cs)).collect())
}

/// Funding since the position opened: `cumFunding.sinceOpen` is what the user PAID (positive =
/// paid), so it is negated. The open time is not in the state.
// ponytail: since = 0 (unknown); walk userFills like Binance if the date is wanted
pub async fn funding_paid(k: &Keys, p: &Position) -> Result<Option<FundingPaid>> {
    let u = user(k)?;
    let cs = info(json!({"type": "clearinghouseState", "user": u, "dex": dex_of(&asset(&p.symbol).await?.coin)})).await?;
    Ok(cs["assetPositions"].as_array().into_iter().flatten().map(|a| &a["position"]).find(|r| unified(r["coin"].as_str().unwrap_or_default()) == p.symbol)
        .and_then(|r| crate::opt_num(&r["cumFunding"]["sinceOpen"]).map(|x| FundingPaid { amount: -x, since: 0, lower: false })))
}

fn open_order(o: &Value) -> OpenOrder {
    let (orig, left) = (f(&o["origSz"]), f(&o["sz"]));
    OpenOrder {
        ex: Exchange::Hyperliquid, symbol: unified(o["coin"].as_str().unwrap_or_default()), id: o["oid"].to_string(),
        side: if o["side"] == "A" { Side::Sell } else { Side::Buy }, price: f(&o["limitPx"]), qty: orig, filled: (orig - left).max(0.0),
        // WS order updates document fewer fields than frontendOpenOrders; read them when present
        tif: o["tif"].as_str().unwrap_or_default().into(), kind: o["orderType"].as_str().unwrap_or("Limit").into(), reduce_only: o["reduceOnly"].as_bool().unwrap_or(false),
        ts: o["timestamp"].as_i64().unwrap_or(0), pos: None, client_id: None, trigger: None,
    }
}

pub async fn open_orders(k: &Keys) -> Result<Vec<OpenOrder>> {
    let v = per_dex(k, "frontendOpenOrders").await?;
    Ok(v.iter().flat_map(|(_, v)| v.as_array().into_iter().flatten()).filter(|o| is_perp(o["coin"].as_str().unwrap_or("@"))).map(open_order).collect())
}

/// How the account holds collateral (`userAbstraction`): "unifiedAccount" and "portfolioMargin" keep all of it in
/// spot, "dexAbstraction" moves it from the main dex as HIP-3 orders need it, the others keep a balance per dex.
async fn collateral(u: &str) -> Result<String> {
    let v = info(json!({"type": "userAbstraction", "user": u})).await?;
    v.as_str().map(String::from).ok_or_else(|| anyhow!("hyperliquid: unexpected account mode {v}"))
}
fn in_spot(mode: &str) -> bool { matches!(mode, "unifiedAccount" | "portfolioMargin") }

/// Totals over the clearinghouse states of every dex, for an account that keeps its collateral there. Each dex is
/// liquidated on its own: the margin rate is the worst one.
fn totals<'a>(mode: &str, states: impl Iterator<Item = (&'a str, &'a Value)>) -> Balance {
    let (mut b, mut maint) = (Balance::default(), 0.0);
    for (dex, cs) in states {
        let (cross, mm, free) = (f(&cs["crossMarginSummary"]["accountValue"]), f(&cs["crossMaintenanceMarginUsed"]), f(&cs["withdrawable"]));
        b.equity += f(&cs["marginSummary"]["accountValue"]);
        maint += mm;
        if cross > 0.0 { b.mm_rate = Some(b.mm_rate.unwrap_or(0.0).max(mm / cross)); }
        if dex.is_empty() { b.available = free; } else if mode != "dexAbstraction" { b.dexs.push((dex.into(), free)); }
    }
    b.maint_margin = Some(maint);
    b
}

/// Totals of an account whose collateral is in spot (`balances` of spotClearinghouseState or a spotState push).
/// ponytail: USDC only; portfolio margin also lends against other tokens
fn spot_totals(balances: &Value) -> Balance {
    let usdc = balances.as_array().into_iter().flatten().find(|b| b["coin"] == "USDC");
    usdc.map(|b| Balance { equity: f(&b["total"]), available: f(&b["total"]) - f(&b["hold"]), ..Default::default() }).unwrap_or_default()
}

pub async fn balance(k: &Keys) -> Result<Balance> {
    let u = user(k)?;
    let mode = collateral(&u).await?;
    if in_spot(&mode) { return Ok(spot_totals(&info(json!({"type": "spotClearinghouseState", "user": u})).await?["balances"])); }
    Ok(totals(&mode, per_dex(k, "clearinghouseState").await?.iter().map(|(d, v)| (d.as_str(), v))))
}

/// Private stream: `allDexsClearinghouseState` (full positions + margin snapshot of every dex per push),
/// `orderUpdates` (every dex) and, for collateral in spot, `spotState`, keyed by the account address; no auth.
/// Resync after the clearinghouse subscription is acknowledged.
/// ponytail: the account mode is read once per connection; a switch on Hyperliquid shows after a reconnect
pub async fn stream(k: Keys, tx: AccTx) {
    if k.demo { return; }
    let ex = Exchange::Hyperliquid;
    let Ok(u) = user(&k) else { return };
    loop {
        // unknown: the balance then comes from the snapshots only
        let mode = collateral(&u).await.map_err(|e| eprintln!("[hyperliquid account] {e:#}")).ok();
        let mut spec = ws::Spec::new("hyperliquid account", ws_url()).account()
            .sub(json!({"method": "subscribe", "subscription": {"type": "allDexsClearinghouseState", "user": u}}).to_string())
            .sub(json!({"method": "subscribe", "subscription": {"type": "orderUpdates", "user": u}}).to_string())
            .ping(std::time::Duration::from_secs(50), r#"{"method":"ping"}"#);
        if mode.as_deref().is_some_and(in_spot) { spec = spec.sub(json!({"method": "subscribe", "subscription": {"type": "spotState", "user": u}}).to_string()); }
        // symbols with an open position in the last push: a closed one simply disappears
        let mut held: HashSet<String> = HashSet::new();
        let r = ws::once(&spec, |fr| {
            let ws::Frame::Text(s) = fr else { return true };
            let Ok(v) = serde_json::from_str::<Value>(s) else { return true };
            let send = |e: AccEvent| { let _ = tx.send((ex, e)); };
            let d = &v["data"];
            match v["channel"].as_str().unwrap_or("") {
                "subscriptionResponse" => if d["subscription"]["type"] == "allDexsClearinghouseState" { send(AccEvent::Resync) },
                "allDexsClearinghouseState" => {
                    let states: Vec<(&str, &Value)> = d["clearinghouseStates"].as_array().into_iter().flatten().filter_map(|x| Some((x[0].as_str()?, &x[1]))).collect();
                    let ps: Vec<Position> = states.iter().flat_map(|(_, cs)| positions_of(cs)).collect();
                    let now: HashSet<String> = ps.iter().map(|p| p.symbol.clone()).collect();
                    for sym in held.difference(&now) {
                        send(AccEvent::Position { one_way: true, p: Position { ex, symbol: sym.clone(), side: Side::Buy, qty: 0.0, entry: 0.0, mark: 0.0, liq: None, upnl: 0.0, lev: 0.0, margin: 0.0, cross: None } });
                    }
                    for p in ps { send(AccEvent::Position { p, one_way: true }); }
                    held = now;
                    if let Some(m) = mode.as_deref().filter(|m| !in_spot(m)) { send(AccEvent::Wallet(totals(m, states.into_iter()))); }
                }
                "spotState" => send(AccEvent::Wallet(spot_totals(&d["spotState"]["balances"]))),
                "orderUpdates" => for w in d.as_array().into_iter().flatten().filter(|w| is_perp(w["order"]["coin"].as_str().unwrap_or("@"))) {
                    send(if w["status"] == "open" { AccEvent::Order(open_order(&w["order"])) } else { AccEvent::OrderDone { id: w["order"]["oid"].to_string() } });
                },
                "error" => eprintln!("[hyperliquid account] {d}"),
                _ => {}
            }
            true
        }).await;
        if let Err(e) = r { eprintln!("[hyperliquid account] {e:#}"); }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";

    fn wire_order(a: u32, p: &str, s: &str, tif: &'static str) -> OrderAction {
        OrderAction { ty: "order", orders: vec![OrderWire { a, b: true, p: p.into(), s: s.into(), r: false, t: OrderType { limit: Limit { tif } } }], grouping: "na" }
    }

    #[test]
    fn action_hash_matches_sdk() {
        // hyperliquid-python-sdk tests/signing_test.py::test_phantom_agent_creation_matches_production
        // (ETH = asset 4, buy 0.0147 @ 1670.1 IOC, nonce 1677777606040)
        let h = action_hash(&wire_order(4, &px_str(1670.1, 4), &sz_str(0.0147, 4), "Ioc"), 1677777606040, None).unwrap();
        assert_eq!(hex::encode(h), "0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908");
    }

    #[test]
    fn order_signature_matches_sdk() {
        // signing_test.py::test_l1_action_signing_order_matches: asset 1, buy 100 @ 100 GTC, nonce 0
        let a = wire_order(1, &px_str(100.0, 0), &sz_str(100.0, 0), "Gtc");
        let m = sign_l1(KEY, &a, 0, None, true).unwrap();
        assert_eq!(m, json!({"r": "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e",
                             "s": "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e", "v": 28}));
        let t = sign_l1(KEY, &a, 0, None, false).unwrap();
        assert_eq!(t, json!({"r": "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54",
                             "s": "0x6b53878fc99d26047f4d7e8c90eb98955a109f44209163f52d8dc4278cbbd9f5", "v": 27}));
        // expiresAfter changes the hash (SDK appends 0x00 + 8 bytes)
        assert_ne!(action_hash(&a, 0, Some(1)).unwrap(), action_hash(&a, 0, None).unwrap());
    }

    #[test]
    fn modify_post_only() {
        let a = Asset { coin: "BTC".into(), id: 3, sz_dec: 5, usdc: true, fee: (1.0, 1.0) };
        let o = OpenOrder { ex: Exchange::Hyperliquid, symbol: "BTCUSDT".into(), id: "12345".into(), side: Side::Sell, price: 100_000.0, qty: 0.01, filled: 0.004,
            kind: "Limit".into(), tif: "Alo".into(), reduce_only: true, ts: 0, pos: None, client_id: None, trigger: None };
        let v = serde_json::to_value(modify_action(&o, &a, "101000.0", "0.02").unwrap()).unwrap();
        assert_eq!(v, json!({"type": "modify", "oid": 12345, "order": {"a": 3, "b": false, "p": "101000", "s": "0.016", "r": true, "t": {"limit": {"tif": "Alo"}}}}));
        assert!(modify_action(&o, &a, "101000", "0.004").is_err());
        assert!(modify_action(&OpenOrder { tif: "Gtc".into(), ..o }, &a, "1", "1").is_ok_and(|m| m.order.t.limit.tif == "Gtc"));
    }

    #[test]
    fn tick_rules() {
        // docs "Tick and lot size" examples
        assert_eq!(px_str(1234.56, 0), "1234.6");
        assert_eq!(px_str(123456.7, 5), "123457");
        assert_eq!(px_str(0.0012341, 0), "0.001234");
        assert_eq!(px_str(0.0123456, 1), "0.01235");
        assert_eq!(px_str(87123.456, 5), "87123");
        assert_eq!(px_str(3.0, 4), "3");
        assert_eq!(px_str(9.99996, 2), "10");
        assert!((tick_at(87_000.0, 5) - 1.0).abs() < 1e-12);
        assert!((tick_at(2_500.0, 4) - 0.1).abs() < 1e-12);
        assert!((tick_at(0.5, 0) - 0.00001).abs() < 1e-15);
        assert_eq!(sz_str(0.00123456, 5), "0.00123");
        assert_eq!(sz_str(100.0, 0), "100");
        assert_eq!(sz_str(0.30000000000000004, 1), "0.3");
    }

    #[test]
    fn orders_from_intent() {
        let a = Asset { coin: "BTC".into(), id: 0, sz_dec: 5, usdc: true, fee: (1.0, 1.0) };
        let req = |pos, close, kind| OrderReq { symbol: "BTCUSDT".into(), pos, close, kind, qty: 0.001, client_id: None, attach: None };
        let w = order_wire(&req(Side::Buy, false, Kind::Market), &a, 100_000.0).unwrap();
        assert_eq!((w.b, w.p.as_str(), w.s.as_str(), w.r, w.t.limit.tif), (true, "105000", "0.001", false, "Ioc"));
        // close long = reduce-only sell through the mid
        let w = order_wire(&req(Side::Buy, true, Kind::Market), &a, 100_000.0).unwrap();
        assert_eq!((w.b, w.p.as_str(), w.r), (false, "95000", true));
        let w = order_wire(&req(Side::Sell, false, Kind::Limit { price: 101_234.7, tif: Tif::PostOnly }), &a, 0.0).unwrap();
        assert_eq!((w.b, w.p.as_str(), w.t.limit.tif), (false, "101235", "Alo"));
        assert!(order_wire(&req(Side::Buy, false, Kind::Bbo { queue: true, level: 1 }), &a, 1.0).is_err());
        assert!(order_wire(&req(Side::Buy, false, Kind::Market), &a, 0.0).is_err());
        // clearinghouseState push: totals carry the cross maintenance margin and its rate
        let cs = json!({"marginSummary": {"accountValue": "1000.5"}, "crossMarginSummary": {"accountValue": "800"}, "crossMaintenanceMarginUsed": "40", "withdrawable": "600.25"});
        let b = totals("default", [("", &cs)].into_iter());
        assert_eq!((b.equity, b.available, b.mm_rate, b.maint_margin), (1000.5, 600.25, Some(0.05), Some(40.0)));
        assert_eq!(base_of("BTCUSDT"), "BTC");
        assert_eq!(unified("kPEPE"), "KPEPEUSDT");
        let n1 = next_nonce();
        assert!(next_nonce() > n1);
    }

    #[test]
    fn hip3_assets() {
        let u = |names: &[&str], token: u32| json!({"universe": names.iter().map(|n| json!({"name": n, "szDecimals": 2})).collect::<Vec<_>>(), "collateralToken": token});
        let mut metas = json!([u(&["BTC", "PURR"], 0), u(&["xyz:XYZ100", "xyz:GOLD", "xyz:SP500"], 0), u(&["old:A"], 0), u(&["XYZ:SP500", "hyna:X"], 235)]);
        metas[2]["universe"][0]["isDelisted"] = json!(true);
        let m = parse_meta(&metas);
        let id = |s: &str| m.assets.get(&base_of(s)).map(|a| (a.coin.as_str(), a.id));
        // docs "Asset IDs": 100000 + perp_dex_index * 10000 + index_in_meta
        assert_eq!((id("BTCUSDT"), id("XAUUSDT"), id("OLD:AUSDT")), (Some(("BTC", 0)), Some(("xyz:GOLD", 110_001)), Some(("old:A", 120_000))));
        // a dex named "XYZ" does not take over xyz's symbol, and the PURR coin is not the stock PURR
        assert_eq!((id("XYZ:SP500USDT"), id("PURRUSDT"), id(":PURRUSDT")), (Some(("xyz:SP500", 110_002)), None, Some(("PURR", 1))));
        assert!(m.assets["XAU"].usdc && !m.assets["HYNA:X"].usdc);
        assert!(!m.dexs.contains(&"old".to_string()) && m.dexs.contains(&"xyz".to_string()));
        // a symbol read from the account finds its own asset again
        for a in m.assets.values().filter(|a| a.coin != "XYZ:SP500") { assert_eq!(m.assets[&base_of(&unified(&a.coin))].id, a.id, "{}", a.coin); }
    }

    #[test]
    fn hip3_fees() {
        let m = parse_meta(&json!([{"universe": [{"name": "BTC", "szDecimals": 5}]}, {"universe": [
            {"name": "xyz:GOLD", "szDecimals": 4, "deployerFeeScale": "1.0"}, {"name": "xyz:SP500", "szDecimals": 3, "deployerFeeScale": "1.0", "growthMode": "enabled"},
            {"name": "xyz:A", "szDecimals": 3, "deployerFeeScale": "0.5"}]}]));
        let fee = |base: &str, r: (f64, f64)| { let (t, m) = scaled(m.assets[base].fee, r); ((t * 1e8).round(), (m * 1e8).round()) };
        let tier0 = (0.00045, 0.00015);
        assert_eq!(fee("BTC", tier0), (45_000.0, 15_000.0));
        // 0.09% taker is what testnet charged on xyz:GOLD
        assert_eq!(fee("XAU", tier0), (90_000.0, 30_000.0));
        assert_eq!((fee("XYZ:SP500", tier0), fee("XYZ:A", tier0)), ((9_000.0, 3_000.0), (67_500.0, 22_500.0)));
        assert_eq!(fee("XAU", (0.00045, -0.00001)), (90_000.0, -1_000.0));
    }

    #[test]
    fn margin_per_dex() {
        let cs = |eq: &str, free: &str, mm: &str| json!({"marginSummary": {"accountValue": eq}, "crossMarginSummary": {"accountValue": eq}, "crossMaintenanceMarginUsed": mm, "withdrawable": free});
        let (main, xyz) = (cs("100", "80", "1"), cs("1000", "300", "200"));
        let st = || [("", &main), ("xyz", &xyz)].into_iter();
        let b = totals("disabled", st());
        assert_eq!((b.equity, b.mm_rate, b.maint_margin), (1100.0, Some(0.2), Some(201.0)));
        let av = |b: &Balance, s: &str| b.available_for(Exchange::Hyperliquid, s);
        assert_eq!((av(&b, "BTCUSDT"), av(&b, "XAUUSDT"), av(&b, "XYZ:SP500USDT"), av(&b, "IO:OAIUSDT")), (80.0, 300.0, 300.0, 0.0));
        // collateral that moves by itself, or sits in spot, backs every dex
        assert_eq!(av(&totals("dexAbstraction", st()), "XAUUSDT"), 80.0);
        let b = spot_totals(&json!([{"coin": "HYPE", "total": "5", "hold": "0"}, {"coin": "USDC", "total": "495.4", "hold": "487.4"}]));
        assert!((av(&b, "XAUUSDT") - 8.0).abs() < 1e-9 && b.equity == 495.4);
    }
}
