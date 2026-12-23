//! Spot trading: Bybit v5 (`category=spot`, unified account) and Binance spot (`/api/v3`, the SPOT
//! wallet; Portfolio Margin users move USDT there first, see `transfer`). Unified symbols
//! ("BTCUSDT") and base-unit sizes, like the perp API. Orders are plain buy / sell: no position,
//! leverage or reduce-only. Margin orders (Margin mode) go through the same functions with an
//! `Effect`: Bybit unified spot with `isLeverage`, Binance cross margin (`/sapi/v1/margin`, Portfolio
//! Margin `/papi/v1/margin`) with `sideEffectType`.
//! ponytail: Bybit and Binance only; the other venues' spot order entry goes behind these functions.
use super::{binance_at, bybit, fmt_step, n, side_str, testnet, Keys, Kind, OpenOrder, Rules, Tif};
use crate::{ws, Exchange, Side};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

pub const VENUES: &[Exchange] = &[Exchange::Bybit, Exchange::Binance];

fn binance_spot() -> &'static str { if testnet() { "https://testnet.binance.vision" } else { "https://api.binance.com" } }
fn bybit_base() -> &'static str { super::bybit_url() }

/// One coin on the venue's spot wallet (Bybit: the unified account), base units; `borrowed` is the
/// margin loan (margin wallets and the Bybit unified account only).
#[derive(Clone, Debug, PartialEq)]
pub struct Bal { pub coin: String, pub free: f64, pub locked: f64, pub borrowed: f64 }

/// What a margin order does with loans: nothing, borrow what it needs, or repay debt with what it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect { Plain, Borrow, Repay }

/// Margin borrow APR (fraction per year) of each asset at the user's own VIP tier, which the public
/// margin data cannot give. Binance: `GET /sapi/v1/margin/crossMarginData?coin=` (weight 1 per coin,
/// through the rate-limit pause like every signed call); an asset the venue has no rate for is left out.
pub async fn borrow_rates(ex: Exchange, k: &Keys, assets: &[&str]) -> Result<Vec<(String, f64)>> {
    if k.demo { return Ok(vec![]); }
    match ex {
        Exchange::Binance => {
            let mut out = vec![];
            for a in assets {
                let v = binance_at(k, binance_spot(), reqwest::Method::GET, "/sapi/v1/margin/crossMarginData", &[("coin", a.to_string())]).await?;
                out.extend(cross_margin_rates(&v));
            }
            Ok(out)
        }
        _ => bail!("{ex:?}: no keyed borrow rates"),
    }
}

/// `crossMarginData` rows as (coin, yearlyInterest); a row without a rate is skipped.
fn cross_margin_rates(v: &Value) -> Vec<(String, f64)> {
    v.as_array().into_iter().flatten().filter_map(|r| Some((r["coin"].as_str()?.to_string(), crate::opt_num(&r["yearlyInterest"])?))).collect()
}

/// Binance cross-margin API: (host, path prefix); Portfolio Margin accounts trade margin through papi.
async fn binance_margin(k: &Keys) -> Result<(&'static str, &'static str)> {
    Ok(if super::binance_pm(k).await? { (super::papi_url(), "/papi/v1/margin") } else { (binance_spot(), "/sapi/v1/margin") })
}

pub async fn rules(ex: Exchange, symbol: &str) -> Result<Rules> {
    match ex {
        Exchange::Bybit => {
            let v = ws::get_json(&format!("{}/v5/market/instruments-info?category=spot&symbol={symbol}", bybit_base())).await?;
            let i = &v["result"]["list"][0];
            if i.is_null() { bail!("{symbol} is not listed on Bybit spot"); }
            Ok(Rules { tick: n(&i["priceFilter"]["tickSize"]), step: n(&i["lotSizeFilter"]["basePrecision"]), min_qty: n(&i["lotSizeFilter"]["minOrderQty"]),
                       min_notional: n(&i["lotSizeFilter"]["minOrderAmt"]) })
        }
        Exchange::Binance => {
            let v = ws::get_json(&format!("{}/api/v3/exchangeInfo?symbol={symbol}", binance_spot())).await?;
            let s = &v["symbols"][0];
            if s.is_null() { bail!("{symbol} is not listed on Binance spot"); }
            let f = |t: &str| s["filters"].as_array().into_iter().flatten().find(|x| x["filterType"] == t).cloned().unwrap_or_default();
            let notional = crate::opt_num(&f("NOTIONAL")["minNotional"]).or(crate::opt_num(&f("MIN_NOTIONAL")["minNotional"])).unwrap_or(0.0);
            Ok(Rules { tick: n(&f("PRICE_FILTER")["tickSize"]), step: n(&f("LOT_SIZE")["stepSize"]), min_qty: n(&f("LOT_SIZE")["minQty"]), min_notional: notional })
        }
        _ => bail!("{ex:?}: spot trading not supported yet"),
    }
}

/// Size and price strings on the venue grid; refuses sizes under the minimum size or order value.
pub fn checked(kind: Kind, qty: f64, r: &Rules, ref_px: f64) -> Result<(String, Option<String>)> {
    if !(r.step > 0.0 && r.tick > 0.0) { bail!("no trading rules"); }
    let q = fmt_step(qty, r.step, true);
    let qf: f64 = q.parse()?;
    if qf <= 0.0 || qf < r.min_qty { bail!("size {qf} below minimum {}", r.min_qty); }
    let px = match kind { Kind::Limit { price, .. } => Some(fmt_step(price, r.tick, false)), Kind::Market => None, _ => bail!("spot takes limit and market orders only") };
    let value = qf * px.as_deref().and_then(|p| p.parse().ok()).unwrap_or(ref_px);
    if r.min_notional > 0.0 && value < r.min_notional { bail!("order value {value:.2} below minimum {}", r.min_notional); }
    Ok((q, px))
}

pub fn bybit_body(symbol: &str, side: Side, kind: Kind, qty: &str, px: Option<&str>, borrow: bool) -> Value {
    // marketUnit: a market buy is sized in quote by default; ours are always base units
    let mut b = json!({"category": "spot", "symbol": symbol, "side": side_str(Exchange::Bybit, side), "qty": qty, "marketUnit": "baseCoin"});
    if borrow { b["isLeverage"] = 1.into(); }
    match kind {
        Kind::Limit { tif, .. } => {
            b["orderType"] = "Limit".into();
            b["price"] = px.unwrap_or_default().into();
            b["timeInForce"] = match tif { Tif::Gtc => "GTC", Tif::Ioc => "IOC", Tif::Fok => "FOK", Tif::PostOnly => "PostOnly" }.into();
        }
        _ => b["orderType"] = "Market".into(),
    }
    b
}

pub fn binance_params(symbol: &str, side: Side, kind: Kind, qty: &str, px: Option<&str>) -> Vec<(&'static str, String)> {
    let mut p = vec![("symbol", symbol.to_string()), ("side", side_str(Exchange::Binance, side).to_string()), ("quantity", qty.to_string())];
    match kind {
        // post-only is its own order type on Binance spot
        Kind::Limit { tif: Tif::PostOnly, .. } => { p.push(("type", "LIMIT_MAKER".into())); p.push(("price", px.unwrap_or_default().into())); }
        Kind::Limit { tif, .. } => {
            p.push(("type", "LIMIT".into()));
            p.push(("timeInForce", match tif { Tif::Ioc => "IOC", Tif::Fok => "FOK", _ => "GTC" }.into()));
            p.push(("price", px.unwrap_or_default().into()));
        }
        _ => p.push(("type", "MARKET".into())),
    }
    p
}

pub fn effect_str(e: Effect) -> &'static str { match e { Effect::Plain => "NO_SIDE_EFFECT", Effect::Borrow => "MARGIN_BUY", Effect::Repay => "AUTO_REPAY" } }

/// Spot order, or a margin order when `margin` is set.
#[allow(clippy::too_many_arguments)]
pub async fn place(ex: Exchange, k: &Keys, symbol: &str, side: Side, kind: Kind, qty: f64, r: &Rules, ref_px: f64, margin: Option<Effect>) -> Result<String> {
    if k.demo {
        if margin.is_some() { bail!("demo: margin loans are not simulated"); }
        return crate::demo::place(ex, crate::Market::Spot, &super::OrderReq { symbol: symbol.into(), pos: side, close: false, kind, qty, client_id: None, attach: None }, r, ref_px);
    }
    let (q, px) = checked(kind, qty, r, ref_px)?;
    match ex {
        Exchange::Bybit => {
            let id = bybit(k, false, "/v5/order/create", bybit_body(symbol, side, kind, &q, px.as_deref(), margin == Some(Effect::Borrow))).await?["orderId"].as_str().unwrap_or_default().to_string();
            // ponytail: Bybit has no repay-on-fill flag; repays the liability once from what is free right
            // after placing (a market order has filled by then, a resting limit has not)
            if margin == Some(Effect::Repay) {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                let coin = if side == Side::Buy { symbol.strip_suffix("USDT").unwrap_or(symbol) } else { "USDT" };
                bybit(k, false, "/v5/account/quick-repayment", json!({"coin": coin})).await.map_err(|e| anyhow!("order {id} placed, repay failed: {e:#}"))?;
            }
            Ok(id)
        }
        Exchange::Binance => {
            let mut p = binance_params(symbol, side, kind, &q, px.as_deref());
            let (host, path) = match margin {
                None => (binance_spot(), "/api/v3/order".to_string()),
                Some(e) => { p.push(("sideEffectType", effect_str(e).into())); let (h, pre) = binance_margin(k).await?; (h, format!("{pre}/order")) }
            };
            Ok(binance_at(k, host, reqwest::Method::POST, &path, &p).await?["orderId"].to_string())
        }
        _ => bail!("{ex:?}: spot trading not supported yet"),
    }
}

pub async fn cancel(ex: Exchange, k: &Keys, symbol: &str, id: &str, margin: bool) -> Result<()> {
    if k.demo { return crate::demo::cancel(id); }
    match ex {
        Exchange::Bybit => { bybit(k, false, "/v5/order/cancel", json!({"category": "spot", "symbol": symbol, "orderId": id})).await?; }
        Exchange::Binance => {
            let (host, path) = if margin { let (h, pre) = binance_margin(k).await?; (h, format!("{pre}/order")) } else { (binance_spot(), "/api/v3/order".to_string()) };
            binance_at(k, host, reqwest::Method::DELETE, &path, &[("symbol", symbol.into()), ("orderId", id.into())]).await?;
        }
        _ => bail!("{ex:?}: spot trading not supported yet"),
    }
    Ok(())
}

/// cancelReplace params: the row's side and post-only kind, `px` / `qty` already on the grid.
fn cancel_replace_params(o: &OpenOrder, px: &str, qty: &str) -> Vec<(&'static str, String)> {
    let tif = if super::post_only(o) { Tif::PostOnly } else { Tif::Gtc };
    let mut p = binance_params(&o.symbol, o.side, Kind::Limit { price: px.parse().unwrap_or_default(), tif }, qty, Some(px));
    p.push(("cancelReplaceMode", "STOP_ON_FAILURE".into()));
    p.push(("cancelOrderId", o.id.clone()));
    p
}

/// cancelReplace reply -> new order id. -2021 under STOP_ON_FAILURE: the cancel went through, the new order did not.
fn cancel_replace_outcome(ok: bool, v: &Value) -> Result<String> {
    if ok { return Ok(v["newOrderResponse"]["orderId"].to_string()); }
    let d = &v["data"];
    if v["code"] == -2021 && d["cancelResult"] == "SUCCESS" {
        let r = &d["newOrderResponse"];
        bail!("cancelled, the new order was refused: {} ({})", r["msg"].as_str().unwrap_or("?"), r["code"]);
    }
    // -2022: the cancel failed, nothing placed; the cancel leg's reason is the useful one
    let r = if d["cancelResponse"]["msg"].is_string() { &d["cancelResponse"] } else { v };
    bail!("binance cancelReplace: {} ({})", r["msg"].as_str().unwrap_or("?"), r["code"])
}

/// Binance spot: cancel `o` and place its replacement in one request (cancelReplace, STOP_ON_FAILURE: a failed
/// cancel places nothing). `px` / `qty`: the replacement's price and size on the venue grid (the remaining size to
/// place, as our cancel + place path sends). A LIMIT_MAKER row is replaced as LIMIT_MAKER, otherwise LIMIT GTC.
pub async fn binance_cancel_replace(k: &Keys, o: &OpenOrder, px: &str, qty: &str) -> Result<String> {
    super::no_demo(k)?;
    // signed like binance_at, but the 409 body is needed: it says which leg failed
    let mut q: Vec<String> = cancel_replace_params(o, px, qty).iter().map(|(a, b)| format!("{a}={b}")).collect();
    q.push(format!("recvWindow={}", super::RECV_WRITE));
    q.push(format!("timestamp={}", crate::now_ms()));
    let q = q.join("&");
    let url = format!("{}/api/v3/order/cancelReplace?{q}&signature={}", binance_spot(), super::hmac_hex(&k.secret, &q));
    ws::check_paused(&url)?;
    let r = ws::trade_http().post(&url).header("X-MBX-APIKEY", &k.key).send().await?;
    let st = r.status();
    let retry_after = r.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let body = r.text().await?;
    ws::note_limit(&url, st.as_u16(), retry_after, &body);
    cancel_replace_outcome(st.is_success(), &serde_json::from_str(&body).unwrap_or(Value::Null))
}

fn keep_priority_params(o: &OpenOrder, new_total: &str) -> Vec<(&'static str, String)> {
    vec![("symbol", o.symbol.clone()), ("orderId", o.id.clone()), ("newQty", new_total.into())]
}

/// Binance spot: lower a resting order's size in place, keeping its queue priority (amend/keepPriority). `new_total`:
/// the new TOTAL quantity on the grid (filled part included), below the current one.
pub async fn binance_amend_keep_priority(k: &Keys, o: &OpenOrder, new_total: &str) -> Result<()> {
    binance_at(k, binance_spot(), reqwest::Method::PUT, "/api/v3/order/amend/keepPriority", &keep_priority_params(o, new_total)).await?;
    Ok(())
}

fn binance_order(ex: Exchange, o: &Value) -> OpenOrder {
    OpenOrder {
        ex, symbol: o["symbol"].as_str().unwrap_or_default().into(), id: o["orderId"].to_string(),
        side: if o["side"] == "SELL" { Side::Sell } else { Side::Buy }, price: n(&o["price"]), qty: n(&o["origQty"]), filled: n(&o["executedQty"]),
        tif: o["timeInForce"].as_str().unwrap_or_default().into(), kind: o["type"].as_str().unwrap_or("LIMIT").to_lowercase(), reduce_only: false, ts: n(&o["time"]) as i64, pos: None,
        client_id: None, trigger: None,
    }
}

/// Resting margin orders on `symbol` (Binance: weight 10, papi 5). Bybit margin orders are spot
/// orders with `isLeverage`: they come with `open_orders`.
pub async fn margin_orders(ex: Exchange, k: &Keys, symbol: &str) -> Result<Vec<OpenOrder>> {
    if k.demo { return Ok(vec![]); }
    match ex {
        Exchange::Binance => {
            let (host, pre) = binance_margin(k).await?;
            let v = binance_at(k, host, reqwest::Method::GET, &format!("{pre}/openOrders"), &[("symbol", symbol.into())]).await?;
            Ok(v.as_array().into_iter().flatten().map(|o| binance_order(ex, o)).collect())
        }
        _ => Ok(vec![]),
    }
}

/// Coins on the margin account with their loans. Bybit: the unified wallet (same as spot).
pub async fn margin_balances(ex: Exchange, k: &Keys) -> Result<Vec<Bal>> {
    if k.demo { return Ok(vec![]); }
    match ex {
        Exchange::Binance if super::binance_pm(k).await? => {
            let v = binance_at(k, super::papi_url(), reqwest::Method::GET, "/papi/v1/balance", &[]).await?;
            Ok(v.as_array().into_iter().flatten().map(|b| Bal { coin: b["asset"].as_str().unwrap_or_default().into(), free: n(&b["crossMarginFree"]),
                locked: n(&b["crossMarginLocked"]), borrowed: n(&b["crossMarginBorrowed"]) }).filter(|b| b.free + b.locked + b.borrowed > 0.0).collect())
        }
        Exchange::Binance => {
            let v = binance_at(k, binance_spot(), reqwest::Method::GET, "/sapi/v1/margin/account", &[]).await?;
            Ok(v["userAssets"].as_array().into_iter().flatten().map(|b| Bal { coin: b["asset"].as_str().unwrap_or_default().into(), free: n(&b["free"]),
                locked: n(&b["locked"]), borrowed: n(&b["borrowed"]) }).filter(|b| b.free + b.locked + b.borrowed > 0.0).collect())
        }
        _ => balances(ex, k).await,
    }
}

/// Resting spot orders (Binance: all symbols, weight 80; read on resync, reconcile and after our own
/// orders only).
pub async fn open_orders(ex: Exchange, k: &Keys) -> Result<Vec<OpenOrder>> {
    if k.demo { return Ok(crate::demo::open_orders(ex, crate::Market::Spot)); }
    match ex {
        Exchange::Bybit => {
            let v = bybit(k, true, "/v5/order/realtime", json!({"category": "spot", "limit": "50"})).await?;
            Ok(v["list"].as_array().into_iter().flatten().map(|o| OpenOrder {
                ex, symbol: o["symbol"].as_str().unwrap_or_default().into(), id: o["orderId"].as_str().unwrap_or_default().into(),
                side: if o["side"] == "Sell" { Side::Sell } else { Side::Buy }, price: n(&o["price"]), qty: n(&o["qty"]), filled: n(&o["cumExecQty"]),
                tif: o["timeInForce"].as_str().unwrap_or_default().into(), kind: o["orderType"].as_str().unwrap_or("Limit").to_lowercase(), reduce_only: false, ts: n(&o["createdTime"]) as i64, pos: None,
                client_id: None, trigger: None,
            }).collect())
        }
        Exchange::Binance => {
            let v = binance_at(k, binance_spot(), reqwest::Method::GET, "/api/v3/openOrders", &[]).await?;
            Ok(v.as_array().into_iter().flatten().map(|o| binance_order(ex, o)).collect())
        }
        _ => Ok(vec![]),
    }
}

/// Coins with a balance. Bybit: the unified account's wallet (free = wallet - locked).
/// ponytail: Bybit unified USDT that backs perp margin is counted as free; the venue refuses a buy
/// beyond what is really available.
pub async fn balances(ex: Exchange, k: &Keys) -> Result<Vec<Bal>> {
    if k.demo { return Ok(crate::demo::spot_balances(ex)); }
    match ex {
        Exchange::Bybit => {
            let v = bybit(k, true, "/v5/account/wallet-balance", json!({"accountType": "UNIFIED"})).await?;
            Ok(v["list"][0]["coin"].as_array().into_iter().flatten().map(|c| {
                let (wallet, locked) = (n(&c["walletBalance"]), n(&c["locked"]));
                Bal { coin: c["coin"].as_str().unwrap_or_default().into(), free: (wallet - locked).max(0.0), locked, borrowed: n(&c["borrowAmount"]) }
            }).filter(|b| b.free + b.locked + b.borrowed > 0.0).collect())
        }
        Exchange::Binance => {
            let v = binance_at(k, binance_spot(), reqwest::Method::GET, "/api/v3/account", &[("omitZeroBalances", "true".into())]).await?;
            Ok(v["balances"].as_array().into_iter().flatten().map(|b| Bal { coin: b["asset"].as_str().unwrap_or_default().into(), free: n(&b["free"]), locked: n(&b["locked"]), borrowed: 0.0 })
                .filter(|b| b.free + b.locked > 0.0).collect())
        }
        _ => Err(anyhow!("{ex:?}: spot trading not supported yet")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_orders_round_and_refuse_dust() {
        let r = Rules { tick: 0.01, step: 0.000001, min_qty: 0.000048, min_notional: 5.0 };
        let (q, px) = checked(Kind::Limit { price: 81_000.004, tif: Tif::Gtc }, 0.0012345678, &r, 81_000.0).unwrap();
        assert_eq!((q.as_str(), px.as_deref()), ("0.001234", Some("81000.00")));
        assert!(checked(Kind::Market, 0.00005, &r, 81_000.0).is_err());
        assert!(checked(Kind::Stop { trigger: 1.0, limit: None, by_mark: true }, 1.0, &r, 1.0).is_err());
        let b = bybit_body("BTCUSDT", Side::Buy, Kind::Market, "0.001", None, false);
        assert_eq!((b["category"].as_str(), b["orderType"].as_str(), b["marketUnit"].as_str()), (Some("spot"), Some("Market"), Some("baseCoin")));
        assert!(b.get("isLeverage").is_none() && bybit_body("BTCUSDT", Side::Buy, Kind::Market, "0.001", None, true)["isLeverage"] == 1);
        let p = binance_params("BTCUSDT", Side::Sell, Kind::Limit { price: 1.0, tif: Tif::PostOnly }, "1", Some("1.00"));
        assert!(p.contains(&("type", "LIMIT_MAKER".into())) && !p.iter().any(|x| x.0 == "timeInForce"));
    }

    #[test]
    fn binance_cancel_replace_and_keep_priority() {
        let mut o = binance_order(Exchange::Binance, &json!({"symbol": "BTCUSDT", "orderId": 42, "side": "SELL", "price": "1", "origQty": "2", "executedQty": "0", "timeInForce": "GTC", "type": "LIMIT_MAKER"}));
        let p = cancel_replace_params(&o, "1.10", "2");
        for x in [("type", "LIMIT_MAKER"), ("cancelReplaceMode", "STOP_ON_FAILURE"), ("cancelOrderId", "42"), ("side", "SELL"), ("price", "1.10"), ("quantity", "2")] {
            assert!(p.contains(&(x.0, x.1.into())), "{x:?}");
        }
        assert!(!p.iter().any(|x| x.0 == "timeInForce"));
        o.kind = "limit".into();
        let p = cancel_replace_params(&o, "1.10", "2");
        assert!(p.contains(&("type", "LIMIT".into())) && p.contains(&("timeInForce", "GTC".into())));
        assert_eq!(cancel_replace_outcome(true, &json!({"cancelResult": "SUCCESS", "newOrderResult": "SUCCESS", "newOrderResponse": {"orderId": 43}})).unwrap(), "43");
        let e = cancel_replace_outcome(false, &json!({"code": -2021, "msg": "Order cancel-replace partially failed.", "data": {"cancelResult": "SUCCESS", "newOrderResult": "FAILURE",
            "cancelResponse": {"orderId": 42, "status": "CANCELED"}, "newOrderResponse": {"code": -2010, "msg": "Order would immediately match and take."}}})).unwrap_err().to_string();
        assert!(e.starts_with("cancelled, the new order was refused: Order would immediately match and take."), "{e}");
        let e = cancel_replace_outcome(false, &json!({"code": -2022, "msg": "Order cancel-replace failed.", "data": {"cancelResult": "FAILURE", "newOrderResult": "NOT_ATTEMPTED",
            "cancelResponse": {"code": -2011, "msg": "Unknown order sent."}, "newOrderResponse": null}})).unwrap_err().to_string();
        assert!(e.contains("Unknown order sent.") && !e.contains("cancelled"), "{e}");
        assert_eq!(keep_priority_params(&o, "1.5"), vec![("symbol", "BTCUSDT".into()), ("orderId", "42".into()), ("newQty", "1.5".into())]);
    }

    #[test]
    fn cross_margin_data_rows() {
        // documented crossMarginData rows (yearlyInterest is the APR as a fraction)
        let v: Value = serde_json::from_str(r#"[{"vipLevel":0,"coin":"BTC","transferIn":true,"borrowable":true,"dailyInterest":"0.0005","yearlyInterest":"0.1825","borrowLimit":"180","marginablePairs":["BNBBTC"]}]"#).unwrap();
        assert_eq!(cross_margin_rates(&v), vec![("BTC".to_string(), 0.1825)]);
        // no rate (coin not borrowable) or no coin: skipped; an error body is no rows
        assert!(cross_margin_rates(&json!([{"coin": "XYZ", "borrowable": false}, {"yearlyInterest": "0.1"}])).is_empty());
        assert!(cross_margin_rates(&json!({"code": -1})).is_empty());
    }
}
