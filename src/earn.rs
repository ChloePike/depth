//! Earn scanner: low-risk yield on idle coins. Every venue's flexible savings / lending / yield / vault rates as
//! `Offer`s, the best split of an amount across them (`allocate`) and the cheapest network between two venues
//! (`networks` + `Nets::cheapest`). Rates are annual fractions (0.05 = 5%) whatever the venue sends (percent, daily,
//! hourly). Every venue is read with one request per kind for ALL coins (no per-coin loops; Binance's list takes 3
//! pages): `offers` every few minutes, `networks` (MBs on Gate / Bitget) rarely. Public endpoints need no key (Binance's
//! is the one its website reads); Bitget's product list and most withdrawal fees need a read key (`trade::read`). MEXC, Coinbase, Kraken spot and Bitstamp publish
//! no usable list (Kraken needs spot API signing).
use crate::{num, trade::{self, Keys}, ws, Exchange};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

const INF: f64 = f64::INFINITY;
const HLP: &str = "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303";
const LLP: &str = "281474976710654";

/// Venues with an Earn source here.
/// Bitfinex is left out (no account there, user 2026-11-14).
pub const VENUES: [Exchange; 8] = [Exchange::Binance, Exchange::Bybit, Exchange::Okx, Exchange::Bitget, Exchange::Gate,
    Exchange::Hyperliquid, Exchange::Deribit, Exchange::Lighter];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Flexible, Lending, Yield, Vault }

#[derive(Clone, Debug)]
pub struct Offer {
    pub ex: Exchange,
    pub coin: String,
    pub kind: Kind,
    pub product: String,
    /// (amount up to, annual rate), ascending; the last bound is infinite
    pub tiers: Vec<(f64, f64)>,
    pub min: f64,
    /// most one account may put in (coin units)
    pub max: f64,
    /// minutes from a redeem to the coins being free
    pub redeem_min: u32,
    /// the principal can move: a vault's PnL, a swap into another token
    pub risky: bool,
}

impl Offer {
    fn flat(ex: Exchange, coin: &str, kind: Kind, product: &str, apr: f64) -> Offer {
        Offer { ex, coin: coin.into(), kind, product: product.into(), tiers: vec![(INF, apr)], min: 0.0, max: INF, redeem_min: 0, risky: false }
    }
    /// annual rate of the next unit once `a` is in
    pub fn rate_at(&self, a: f64) -> f64 { self.tiers.iter().find(|t| a < t.0).map_or(0.0, |t| t.1) }
    /// blended annual rate of `a` in this product
    pub fn rate(&self, a: f64) -> f64 {
        if !(a > 0.0) { return self.rate_at(0.0) }
        let (mut lo, mut earn) = (0.0, 0.0);
        for &(hi, r) in &self.tiers { let top = hi.min(a); if top > lo { earn += (top - lo) * r; lo = top } }
        earn / a
    }
}

/// Splits `amount` over one coin's `offers` best marginal rate first: a venue takes at most `venue_cap` (fraction)
/// of the amount, a product at most its `max`; a product whose share stays under its `min` is dropped and the rest
/// is filled again. Greedy over tier segments is optimal while tiers fall with size (every list seen does).
/// Returns (offer index, amount) and the blended annual rate.
pub fn allocate(offers: &[Offer], amount: f64, venue_cap: f64) -> (Vec<(usize, f64)>, f64) {
    let mut banned = vec![false; offers.len()];
    loop {
        let mut segs: Vec<(usize, f64, f64)> = vec![];
        for (i, o) in offers.iter().enumerate().filter(|(i, _)| !banned[*i]) {
            let mut lo = 0.0;
            for &(hi, r) in &o.tiers { let hi = hi.min(o.max); if hi > lo { segs.push((i, hi - lo, r)); lo = hi } }
        }
        segs.sort_by(|a, b| b.2.total_cmp(&a.2));
        let (mut left, mut got, mut venue) = (amount, vec![0.0; offers.len()], HashMap::<Exchange, f64>::new());
        for (i, size, _) in segs {
            if left <= 0.0 { break }
            let v = venue.entry(offers[i].ex).or_default();
            let take = size.min(left).min(venue_cap * amount - *v);
            if take <= 0.0 { continue }
            got[i] += take; *v += take; left -= take;
        }
        match (0..offers.len()).find(|&i| got[i] > 0.0 && got[i] < offers[i].min) {
            Some(i) => banned[i] = true,
            None => {
                let out: Vec<(usize, f64)> = (0..offers.len()).filter(|&i| got[i] > 0.0).map(|i| (i, got[i])).collect();
                let earn: f64 = out.iter().map(|&(i, a)| offers[i].rate(a) * a).sum();
                return (out, if amount > 0.0 { earn / amount } else { 0.0 });
            }
        }
    }
}

/// Every venue's offers for `coins` (empty = every coin). `keys` gives a read key where one is needed; a venue that
/// fails becomes a note.
pub async fn scan(coins: &[String], keys: impl Fn(Exchange) -> Option<Keys>) -> (Vec<Offer>, Vec<String>) {
    let ks: Vec<Option<Keys>> = VENUES.iter().map(|&e| keys(e)).collect();
    let rs = futures_util::future::join_all(VENUES.iter().zip(&ks).map(|(&e, k)| offers(e, k.as_ref()))).await;
    let (mut out, mut notes) = (vec![], vec![]);
    for (e, r) in VENUES.iter().zip(rs) {
        match r { Ok(v) => out.extend(v), Err(err) => notes.push(format!("{e:?}: {err:#}")) }
    }
    out.retain(|o| (coins.is_empty() || coins.contains(&o.coin)) && o.tiers.iter().all(|t| t.1.is_finite()));
    (out, notes)
}

fn pct(v: &Value) -> f64 { v.as_str().map_or(num(v), |s| s.trim().trim_end_matches('%').parse().unwrap_or(f64::NAN)) / 100.0 }

/// One venue's offers.
pub async fn offers(ex: Exchange, k: Option<&Keys>) -> Result<Vec<Offer>> {
    let mut out = vec![];
    match ex {
        Exchange::Bybit => for cat in ["FlexibleSaving", "OnChain"] {
            let v = ws::get_json(&format!("https://api.bybit.com/v5/earn/product?category={cat}")).await?;
            for p in v["result"]["list"].as_array().into_iter().flatten() {
                if p["status"] != "Available" || (cat == "OnChain" && p["duration"] != "Flexible") { continue }
                let mut tiers: Vec<(f64, f64)> = p["tierAprDetails"].as_array().into_iter().flatten()
                    .map(|t| (if num(&t["max"]) < 0.0 { INF } else { num(&t["max"]) }, pct(&t["estimateApr"]))).collect();
                if tiers.is_empty() { tiers = vec![(INF, pct(&p["estimateApr"]))] }
                let pool = num(&p["remainingPoolAmount"]);
                out.push(Offer {
                    ex, coin: p["coin"].as_str().unwrap_or("").into(),
                    kind: if cat == "OnChain" { Kind::Yield } else { Kind::Flexible },
                    product: format!("{cat} {}", p["productId"].as_str().unwrap_or("")), tiers,
                    min: num(&p["minStakeAmount"]).max(0.0),
                    max: if pool >= 0.0 { num(&p["maxStakeAmount"]).min(pool) } else { num(&p["maxStakeAmount"]) },
                    redeem_min: p["redeemProcessingMinute"].as_u64().unwrap_or(0) as u32,
                    risky: !p["swapCoin"].as_str().unwrap_or("").is_empty(),
                });
            }
        },
        Exchange::Gate => {
            let base = "https://api.gateio.ws/api/v4/earn/uni";
            let (ru, cu) = (format!("{base}/rate"), format!("{base}/currencies"));
            let (r, c) = tokio::join!(ws::get_json(&ru), ws::get_json(&cu));
            let c = c?;
            for x in r?.as_array().into_iter().flatten() {
                let coin = x["currency"].as_str().unwrap_or("");
                let mut o = Offer::flat(ex, coin, Kind::Lending, "uni lending", num(&x["est_rate"]));
                o.min = c.as_array().into_iter().flatten().find(|y| y["currency"] == coin).map_or(0.0, |y| num(&y["min_lend_amount"]));
                o.redeem_min = 60;
                out.push(o);
            }
        }
        Exchange::Okx => {
            // without ccy: the latest hour of every coin, one row each (136 rows for limit 100, 2026-11-14)
            let v = ws::get_json("https://www.okx.com/api/v5/finance/savings/lending-rate-history?limit=100").await?;
            let mut seen = std::collections::HashSet::new();
            for r in v["data"].as_array().into_iter().flatten() {
                let c = r["ccy"].as_str().unwrap_or("");
                if seen.insert(c.to_string()) { out.push(Offer::flat(ex, c, Kind::Lending, "simple earn", num(&r["lendingRate"]))) }
            }
        }
        Exchange::Hyperliquid => {
            let url = "https://api.hyperliquid.xyz/info";
            let q = [json!({"type": "allBorrowLendReserveStates"}), json!({"type": "spotMeta"}), json!({"type": "vaultDetails", "vaultAddress": HLP})];
            let (r, m, hlp) = tokio::join!(ws::post_json(url, &q[0]), ws::post_json(url, &q[1]), ws::post_json(url, &q[2]));
            let m = m?;
            for x in r?.as_array().into_iter().flatten() {
                let Some(name) = m["tokens"].as_array().into_iter().flatten().find(|t| t["index"] == x[0]).and_then(|t| t["name"].as_str()) else { continue };
                // spot's bridged tokens carry a U: UBTC is BTC
                let coin = match name { "UBTC" => "BTC", "UETH" => "ETH", "USOL" => "SOL", n => n };
                out.push(Offer::flat(ex, coin, Kind::Lending, "spot lending", num(&x[1]["supplyYearlyRate"])));
            }
            // ponytail: HLP's apr is trailing PnL, not a rate; 4-day deposit lock as the redeem time
            let mut o = Offer::flat(ex, "USDC", Kind::Vault, "HLP vault", num(&hlp?["apr"]));
            (o.redeem_min, o.risky) = (4 * 1440, true);
            out.push(o);
        }
        Exchange::Deribit => {
            let v = ws::get_json("https://www.deribit.com/api/v2/public/get_currencies").await?;
            for c in v["result"].as_array().into_iter().flatten().filter(|c| num(&c["apr"]) > 0.0) {
                out.push(Offer::flat(ex, c["currency"].as_str().unwrap_or(""), Kind::Yield, "balance yield", num(&c["apr"]) / 100.0));
            }
        }
        Exchange::Lighter => {
            let v = ws::get_json(&format!("https://mainnet.zklighter.elliot.ai/api/v1/account?by=index&value={LLP}")).await?;
            let mut o = Offer::flat(ex, "USDC", Kind::Vault, "LLP pool", pct(&v["accounts"][0]["pool_info"]["annual_percentage_yield"]));
            o.risky = true;
            out.push(o);
        }
        Exchange::Binance => {
            // the public list binance.com's own Earn page reads (no key): flexible products, base rate + a bonus tier
            for page in 1..=10 {
                let v = ws::get_json(&format!("https://www.binance.com/bapi/earn/v1/friendly/finance-earn/simple/product/simpleEarnProducts?pageIndex={page}&pageSize=200&simpleEarnType=ALL")).await?;
                let list = v["data"]["list"].as_array().cloned().unwrap_or_default();
                for a in &list {
                    for p in a["productDetailList"].as_array().into_iter().flatten() {
                        if p["productType"] != "LENDING_FLEXIBLE" || p["status"] != "ENABLE" || p["sellOut"] == true { continue }
                        // "apy" = base + the first tier's bonus; above the tier only the base ("marketApr") pays
                        let base = num(&p["marketApr"]);
                        let mut tiers: Vec<(f64, f64)> = p["apyTierOption"].as_array().into_iter().flatten()
                            .map(|t| (num(&t["endAmount"]), base + num(&t["ratio"]))).filter(|t| t.0 > 0.0).collect();
                        tiers.sort_by(|a, b| a.0.total_cmp(&b.0));
                        tiers.push((INF, base));
                        let mut o = Offer::flat(ex, a["asset"].as_str().unwrap_or(""), Kind::Flexible, &format!("simple earn {}", p["productId"].as_str().unwrap_or("")), base);
                        (o.tiers, o.min, o.max) = (tiers, num(&p["minPurchaseAmount"]).max(0.0), num(&p["maxPurchaseAmountPerUser"]));
                        if !o.max.is_finite() || o.max <= 0.0 { o.max = INF }
                        out.push(o);
                    }
                }
                if list.len() < 200 { break }
            }
        }
        Exchange::Bitget => {
            let Some(k) = k else { bail!("needs a read key") };
            let v = trade::read(ex, k, "/api/v2/earn/savings/product", &[("filter", "available".into())]).await?;
            for p in v["data"].as_array().into_iter().flatten() {
                // beginner / VIP products are not for every account
                if p["periodType"] != "flexible" || p["productLevel"].as_str().is_some_and(|l| l != "normal") { continue }
                let mut tiers: Vec<(f64, f64)> = p["apyList"].as_array().into_iter().flatten()
                    .map(|t| (if num(&t["maxStepVal"]) > 0.0 { num(&t["maxStepVal"]) } else { INF }, pct(&t["currentApy"]))).collect();
                tiers.sort_by(|a, b| a.0.total_cmp(&b.0));
                if let Some(l) = tiers.last_mut() { l.0 = INF }
                if tiers.is_empty() { continue }
                let mut o = Offer::flat(ex, p["coin"].as_str().unwrap_or(""), Kind::Flexible, &format!("savings {}", p["productId"].as_str().unwrap_or("")), 0.0);
                o.tiers = tiers;
                out.push(o);
            }
        }
        _ => bail!("no Earn source"),
    }
    Ok(out)
}

// ---------------------------------------------------------------- networks

/// One withdrawal / deposit network of a coin on a venue.
#[derive(Clone, Debug)]
pub struct Chain {
    /// the venue's own network id, what its withdraw / deposit-address calls take
    pub id: String,
    /// withdrawal fee in coin units; NaN when unknown (no key)
    pub fee: f64,
    pub min: f64,
    pub wd: bool,
    pub dep: bool,
    /// token contract, lowercase; empty for a chain's native coin or when the venue does not say
    pub contract: String,
    /// what the venue takes from a deposit on arrival (coin units), and the least it credits: a smaller deposit is LOST
    pub dep_fee: f64,
    pub dep_min: f64,
    /// the coin's own chain (BTC on Bitcoin), when the venue says so beyond the id
    pub home: bool,
}

/// Every coin's networks on one venue.
pub type Networks = HashMap<String, Vec<Chain>>;

fn chain(id: &str, fee: f64, min: f64, wd: bool, dep: bool, contract: &str) -> Chain {
    Chain { id: id.into(), fee, min: if min.is_finite() { min } else { 0.0 }, wd, dep, contract: contract.trim().to_ascii_lowercase(),
        dep_fee: 0.0, dep_min: 0.0, home: false }
}

/// Unit (Hyperliquid's bridge for BTC, ETH, SOL, ...): (coin, Unit chain key, minimum) from the supported-assets table
/// of its docs, the only place the minimums are published (no API lists them). Rows on a token network ("Solana
/// (SPL)", "Base (ERC20)") are left out: their fees are quoted in the chain's gas coin, not the token.
fn unit_assets(doc: &str) -> Vec<(String, String, f64)> {
    doc.lines().filter_map(|l| {
        let c: Vec<&str> = l.split('|').map(str::trim).collect();
        let (asset, net, min) = (c.get(1)?, c.get(2)?, c.get(3)?);
        if net.contains('(') { return None }
        let coin = asset.split_once('(')?.1.trim_end_matches(')').trim();
        let min: f64 = min.split_whitespace().next()?.replace(',', "").parse().ok()?;
        Some((coin.to_string(), net.to_ascii_lowercase(), min))
    }).collect()
}

fn push(m: &mut Networks, coin: &str, c: Chain) { m.entry(coin.to_string()).or_default().push(c) }

/// Every coin's networks on a venue, one request (two on Gate with a key). Fees need a read key on Binance, Bybit,
/// OKX and Gate; Bitget and Deribit are public. ponytail: Kraken and Lighter networks not read yet.
pub async fn networks(ex: Exchange, k: Option<&Keys>) -> Result<Networks> {
    let key = || k.ok_or_else(|| anyhow::anyhow!("{ex:?}: withdrawal fees need a read key"));
    let arr = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut m = Networks::new();
    match ex {
        Exchange::Binance => for c in arr(&trade::read(ex, key()?, "/sapi/v1/capital/config/getall", &[]).await?) {
            for n in arr(&c["networkList"]) {
                push(&mut m, &s(&c["coin"]), chain(&s(&n["network"]), num(&n["withdrawFee"]), num(&n["withdrawMin"]),
                    n["withdrawEnable"] == true, n["depositEnable"] == true, &s(&n["contractAddress"])));
            }
        },
        Exchange::Bybit => for c in arr(&trade::read(ex, key()?, "/v5/asset/coin/query-info", &[]).await?["result"]["rows"]) {
            for n in arr(&c["chains"]) {
                push(&mut m, &s(&c["coin"]), chain(&s(&n["chain"]), num(&n["withdrawFee"]), num(&n["withdrawMin"]),
                    n["chainWithdraw"] == "1", n["chainDeposit"] == "1", &s(&n["contractAddress"])));
            }
        },
        Exchange::Okx => for n in arr(&trade::read(ex, key()?, "/api/v5/asset/currencies", &[]).await?["data"]) {
            let fee = if n["fee"].is_null() { num(&n["minFee"]) } else { num(&n["fee"]) };
            push(&mut m, &s(&n["ccy"]), chain(&s(&n["chain"]), fee, num(&n["minWd"]), n["canWd"] == true, n["canDep"] == true, &s(&n["ctAddr"])));
        },
        Exchange::Bitget => for c in arr(&ws::get_json_slow("https://api.bitget.com/api/v2/spot/public/coins", 30).await?["data"]) {
            for n in arr(&c["chains"]) {
                push(&mut m, &s(&c["coin"]), chain(&s(&n["chain"]), num(&n["withdrawFee"]) + num(&n["extraWithdrawFee"]).max(0.0),
                    num(&n["minWithdrawAmount"]), n["withdrawable"] == "true", n["rechargeable"] == "true", &s(&n["contractAddress"])));
            }
        },
        Exchange::Gate => {
            let fees = match k { Some(k) => trade::read(ex, k, "/wallet/withdraw_status", &[]).await?, None => Value::Null };
            for c in arr(&ws::get_json_slow("https://api.gateio.ws/api/v4/spot/currencies", 30).await?) {
                if c["delisted"] == true { continue }
                let coin = s(&c["currency"]);
                let fee = arr(&fees).into_iter().find(|f| f["currency"] == coin.as_str()).map(|f| f["withdraw_fix_on_chains"].clone()).unwrap_or_default();
                for n in arr(&c["chains"]) {
                    let id = s(&n["name"]);
                    push(&mut m, &coin, chain(&id, fee.get(&id).map_or(f64::NAN, num), 0.0, n["withdraw_disabled"] == false, n["deposit_disabled"] == false, &s(&n["addr"])));
                }
            }
        }
        Exchange::Deribit => for c in arr(&ws::get_json("https://www.deribit.com/api/v2/public/get_currencies").await?["result"]) {
            // ponytail: one fee for every network Deribit lists; its deposit networks assumed the same
            for n in arr(&c["coinbase_networks"]) { push(&mut m, &s(&c["currency"]), chain(&s(&n["display_name"]), num(&c["withdrawal_fee"]), 0.0, true, true, "")) }
        },
        Exchange::Hyperliquid => {
            // USDC: the Arbitrum bridge (1 USDC a withdrawal, under 5 USDC a deposit is lost); contract = Arbitrum's native USDC.
            // ponytail: Circle CCTP (Hyperliquid's preferred USDC route, more chains) not read yet
            let mut c = chain("Arbitrum", 1.0, 2.0, true, true, "0xaf88d065e77c8cc2239327c5edb3a432268e5831");
            c.dep_min = 5.0;
            push(&mut m, "USDC", c);
            // Unit: gas-only fees from its API, assets and minimums from its docs
            let (fees, doc) = tokio::join!(ws::get_json("https://api.hyperunit.xyz/v2/estimate-fees"),
                ws::get_text_w("https://docs.hyperunit.xyz/unit/about-unit/supported-assets.md", 1));
            let fees = fees?;
            for (coin, key, min) in unit_assets(&doc?) {
                let f = &fees[&key];
                if f.is_null() { continue }
                let mut c = chain(&key, num(&f["withdrawal-fee-in-units"]), min, true, true, "");
                (c.dep_fee, c.dep_min, c.home) = (num(&f["deposit-fee-in-units"]), min, true);
                push(&mut m, &coin, c);
            }
        }
        _ => bail!("{ex:?}: networks not read"),
    }
    Ok(m)
}

/// Which venue network ids are the same chain, learned from the venues' own lists, never a fixed alias table: two
/// ids are one chain when some coin has the same token contract on both, or when their names are equal ignoring
/// case and punctuation. A contract a venue lists on two of its networks for one coin (one address deployed on
/// several chains) proves nothing and is skipped.
pub struct Nets { ids: HashMap<(Exchange, String), usize>, up: Vec<usize> }

fn norm(id: &str) -> String { id.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase() }

impl Nets {
    pub fn new(all: &[(Exchange, &Networks)]) -> Nets {
        let mut n = Nets { ids: HashMap::new(), up: vec![] };
        let mut by_name: HashMap<String, usize> = HashMap::new();
        let mut home: HashMap<String, usize> = HashMap::new();
        let mut by_contract: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
        for (ex, m) in all {
            for (coin, cs) in m.iter() {
                let mut mine: HashMap<&str, usize> = HashMap::new();
                for c in cs { if !c.contract.is_empty() { *mine.entry(&c.contract).or_default() += 1 } }
                for c in cs {
                    let i = n.node(*ex, &c.id);
                    // OKX writes "<coin>-<network>": the network part is a name too
                    let rest = c.id.strip_prefix(&format!("{coin}-")).map(norm);
                    for name in std::iter::once(norm(&c.id)).chain(rest.clone()) {
                        match by_name.get(&name) { Some(&j) => n.join(i, j), None => { by_name.insert(name, i); } }
                    }
                    // a network named after its coin (BTC's "BTC") is that coin's own chain, as is one the venue marks home
                    if c.home || norm(&c.id) == norm(coin) || rest.as_deref() == Some(norm(coin).as_str()) {
                        match home.get(coin) { Some(&j) => n.join(i, j), None => { home.insert(coin.clone(), i); } }
                    }
                    if mine.get(c.contract.as_str()) == Some(&1) { by_contract.entry((coin.as_str(), c.contract.as_str())).or_default().push(i) }
                }
            }
        }
        for v in by_contract.values() { for w in v.windows(2) { n.join(w[0], w[1]) } }
        n
    }
    fn node(&mut self, ex: Exchange, id: &str) -> usize {
        let k = (ex, id.to_string());
        if let Some(&i) = self.ids.get(&k) { return i }
        self.up.push(self.up.len());
        self.ids.insert(k, self.up.len() - 1);
        self.up.len() - 1
    }
    fn root(&self, mut i: usize) -> usize { while self.up[i] != i { i = self.up[i] } i }
    fn join(&mut self, a: usize, b: usize) { let (a, b) = (self.root(a), self.root(b)); if a != b { self.up[a] = b } }
    /// whether venue network ids `a` and `b` are one chain
    pub fn same(&self, a: (Exchange, &str), b: (Exchange, &str)) -> bool {
        match (self.ids.get(&(a.0, a.1.to_string())), self.ids.get(&(b.0, b.1.to_string()))) { (Some(&x), Some(&y)) => self.root(x) == self.root(y), _ => false }
    }
    /// whether the chain of venue id `id` is called one of `names` by any venue (case and punctuation ignored)
    pub fn called(&self, ex: Exchange, id: &str, names: &[String]) -> bool {
        let Some(&i) = self.ids.get(&(ex, id.to_string())) else { return false };
        let r = self.root(i);
        self.ids.iter().any(|((_, n), &j)| self.root(j) == r && names.iter().any(|x| norm(x) == norm(n)))
    }
    /// The cheapest network to move `amount` of a coin from venue `f` (its chains `from`) to venue `t`: one chain,
    /// withdrawable at the source and depositable at the destination, `amount` at least the source's minimum and what
    /// arrives at least the destination's deposit minimum, the same token contract where both venues name one, a
    /// known fee, not a chain any venue calls one of `avoid`. Cost = withdrawal fee + the destination's deposit fee.
    /// Returns (source chain, destination chain, cost).
    pub fn cheapest<'a>(&self, f: Exchange, from: &'a [Chain], t: Exchange, to: &'a [Chain], amount: f64, avoid: &[String]) -> Option<(&'a Chain, &'a Chain, f64)> {
        best(from, to, |c| c, amount, |a| self.called(f, &a.id, avoid), |a, b| self.same((f, &a.id), (t, &b.id)))
    }
    /// The chain group of a venue network id: equal groups = one chain (stable within this `Nets` only).
    pub fn group(&self, ex: Exchange, id: &str) -> Option<u32> { self.ids.get(&(ex, id.to_string())).map(|&i| self.root(i) as u32) }
}

fn best<'a, T>(from: &'a [T], to: &'a [T], c: impl Fn(&T) -> &Chain, amount: f64, avoid: impl Fn(&T) -> bool, same: impl Fn(&T, &T) -> bool) -> Option<(&'a T, &'a T, f64)> {
    from.iter().filter(|x| { let a = c(x); a.wd && a.fee.is_finite() && amount >= a.min && !avoid(x) }).filter_map(|x| {
        let a = c(x);
        to.iter().find(|y| { let b = c(y); b.dep && amount - a.fee >= b.dep_min && (a.contract.is_empty() || b.contract.is_empty() || a.contract == b.contract) && same(x, y) })
            .map(|y| (x, y, a.fee + c(y).dep_fee.max(0.0)))
    }).filter(|x| x.2.is_finite()).min_by(|x, y| x.2.total_cmp(&y.2))
}

// ---------------------------------------------------------------- relay form (A40)

/// A network as the relay sends it: the chain, its group (`Nets::group`) and whether the server avoids it.
#[derive(Clone, Debug)]
pub struct Grouped { pub ex: Exchange, pub coin: String, pub chain: Chain, pub group: u32, pub avoid: bool }

/// `Nets::cheapest` on what the relay sent: the same rules, chains matched by group.
pub fn cheapest_grouped<'a>(from: &'a [Grouped], to: &'a [Grouped], amount: f64) -> Option<(&'a Grouped, &'a Grouped, f64)> {
    best(from, to, |g| &g.chain, amount, |g| g.avoid, |a, b| a.group == b.group)
}

fn ex_of(i: i32) -> Option<Exchange> { Exchange::ALL.get(usize::try_from(i).ok()?).copied() }
fn ex_id(e: Exchange) -> i32 { Exchange::ALL.iter().position(|&x| x == e).unwrap_or(0) as i32 }

/// One scan as the relay's CONTROL `Earn`: every offer, and the networks of `coins` on every venue with their groups.
pub fn to_proto(offers: &[Offer], nets: &[(Exchange, Networks)], coins: &[String], avoid: &[String], notes: Vec<String>, offers_ms: i64, networks_ms: i64) -> depth_proto::Earn {
    let n = Nets::new(&nets.iter().map(|(e, m)| (*e, m)).collect::<Vec<_>>());
    let offers = offers.iter().map(|o| depth_proto::EarnOffer {
        ex: ex_id(o.ex), coin: o.coin.clone(), kind: o.kind as u32, product: o.product.clone(),
        tier_upto: o.tiers.iter().map(|t| t.0).collect(), tier_rate: o.tiers.iter().map(|t| t.1).collect(),
        min: o.min, max: o.max, redeem_min: o.redeem_min, risky: o.risky,
    }).collect();
    let mut chains = vec![];
    for (e, m) in nets { for coin in coins { for c in m.get(coin).into_iter().flatten() {
        chains.push(depth_proto::EarnChain { ex: ex_id(*e), coin: coin.clone(), id: c.id.clone(), fee: c.fee, min: c.min, wd: c.wd, dep: c.dep,
            contract: c.contract.clone(), dep_fee: c.dep_fee, dep_min: c.dep_min, chain: n.group(*e, &c.id).unwrap_or(u32::MAX), avoid: n.called(*e, &c.id, avoid) });
    }}}
    depth_proto::Earn { offers, chains, notes, offers_ms, networks_ms }
}

/// The relay's `Earn` back into offers and grouped networks (rows naming an unknown venue are dropped).
pub fn from_proto(p: &depth_proto::Earn) -> (Vec<Offer>, Vec<Grouped>) {
    let kinds = [Kind::Flexible, Kind::Lending, Kind::Yield, Kind::Vault];
    let offers = p.offers.iter().filter_map(|o| Some(Offer {
        ex: ex_of(o.ex)?, coin: o.coin.clone(), kind: *kinds.get(o.kind as usize)?, product: o.product.clone(),
        tiers: o.tier_upto.iter().copied().zip(o.tier_rate.iter().copied()).collect(), min: o.min, max: o.max, redeem_min: o.redeem_min, risky: o.risky,
    })).collect();
    let chains = p.chains.iter().filter_map(|c| Some(Grouped {
        ex: ex_of(c.ex)?, coin: c.coin.clone(), group: c.chain, avoid: c.avoid,
        chain: Chain { id: c.id.clone(), fee: c.fee, min: c.min, wd: c.wd, dep: c.dep, contract: c.contract.clone(), dep_fee: c.dep_fee, dep_min: c.dep_min, home: false },
    })).collect();
    (offers, chains)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn o(ex: Exchange, tiers: &[(f64, f64)], min: f64, max: f64) -> Offer {
        Offer { ex, coin: "USDT".into(), kind: Kind::Flexible, product: String::new(), tiers: tiers.to_vec(), min, max, redeem_min: 0, risky: false }
    }

    #[test]
    fn allocate_fills_best_rates_under_caps() {
        let offers = [
            o(Exchange::Bybit, &[(100.0, 0.0738), (INF, 0.0238)], 1.0, INF),
            o(Exchange::Gate, &[(INF, 0.10)], 150.0, INF),
            o(Exchange::Okx, &[(INF, 0.032)], 0.0, INF),
        ];
        // 1,000 at a 50% venue cap: Gate 500, Bybit's 100 at 7.38%, then OKX 400 at 3.2%
        let (a, r) = allocate(&offers, 1000.0, 0.5);
        let got = |i| a.iter().find(|x| x.0 == i).map_or(0.0, |x| x.1);
        assert_eq!((got(0), got(1), got(2)), (100.0, 500.0, 400.0));
        assert!((r - (500.0 * 0.10 + 100.0 * 0.0738 + 400.0 * 0.032) / 1000.0).abs() < 1e-12);
        // 200 at 50%: Gate's 100 is under its 150 minimum, so it is dropped and refilled
        let (a, _) = allocate(&offers, 200.0, 0.5);
        assert!(a.iter().all(|x| x.0 != 1));
        assert!((a.iter().map(|x| x.1).sum::<f64>() - 200.0).abs() < 1e-9);
        assert!((offers[0].rate(200.0) - (100.0 * 0.0738 + 100.0 * 0.0238) / 200.0).abs() < 1e-12);
    }

    #[test]
    fn nets_learn_chains_from_contracts() {
        let usdt_trx = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
        let a: Networks = [("USDT".to_string(), vec![chain("TRC20", 1.5, 10.0, true, true, usdt_trx), chain("BEP20", 0.01, 10.0, true, true, "0xab"),
            chain("ArbitrumOne", 0.1, 10.0, true, true, "0xfd")])].into();
        let b: Networks = [("USDT".to_string(), vec![chain("TRX", 1.0, 0.0, true, true, usdt_trx), chain("BSC", 0.0, 0.0, true, true, "0xcd"),
            chain("ARBEVM", 0.0, 0.0, true, false, "0xfd")]),
            // TRX itself has no contract: its network still joins by the USDT match above
            ("TRX".to_string(), vec![chain("TRX", 1.0, 0.0, true, true, "")])].into();
        let c: Networks = [("TRX".to_string(), vec![chain("Tron", 1.0, 0.0, true, true, "")])].into();
        let n = Nets::new(&[(Exchange::Bitget, &a), (Exchange::Gate, &b), (Exchange::Deribit, &c)]);
        assert!(n.same((Exchange::Bitget, "TRC20"), (Exchange::Gate, "TRX")));
        assert!(n.same((Exchange::Bitget, "ArbitrumOne"), (Exchange::Gate, "ARBEVM")));
        // different BSC contracts: never joined; "Tron" matches nothing by name or contract
        assert!(!n.same((Exchange::Bitget, "BEP20"), (Exchange::Gate, "BSC")));
        assert!(!n.same((Exchange::Deribit, "Tron"), (Exchange::Gate, "TRX")));
        // Arbitrum deposits are closed at Gate: Tron it is; under the 10 minimum nothing goes
        let (x, y, _) = n.cheapest(Exchange::Bitget, &a["USDT"], Exchange::Gate, &b["USDT"], 100.0, &[]).unwrap();
        assert_eq!((x.id.as_str(), y.id.as_str()), ("TRC20", "TRX"));
        assert!(n.cheapest(Exchange::Bitget, &a["USDT"], Exchange::Gate, &b["USDT"], 5.0, &[]).is_none());
        // avoiding "TRON": Bitget's TRC20 is that chain (joined through Gate's TRX), so nothing is left
        assert!(n.called(Exchange::Bitget, "TRC20", &["TRX".into()]));
        assert!(n.cheapest(Exchange::Bitget, &a["USDT"], Exchange::Gate, &b["USDT"], 100.0, &["TRX".into()]).is_none());
    }

    #[test]
    fn unit_rows_and_home_chains() {
        let doc = "| Asset | Network | Minimum Amount |\n| --- | --- | --- |\n| Bitcoin (BTC)     | Bitcoin      | 0.0003 BTC     |\n\
            | Bonk (BONK)       | Solana (SPL) | 1,800,000 BONK |\n| Monad (MON) | Monad | 450 MON |";
        assert_eq!(unit_assets(doc), vec![("BTC".into(), "bitcoin".into(), 0.0003), ("MON".into(), "monad".into(), 450.0)]);
        // Unit's "bitcoin" is BTC's home, Binance's "BTC" network is named after the coin, OKX says "BTC-Bitcoin"
        let mut u = chain("bitcoin", 0.000007, 0.0003, true, true, "");
        (u.dep_fee, u.dep_min, u.home) = (0.00003, 0.0003, true);
        let hl: Networks = [("BTC".to_string(), vec![u])].into();
        let bn: Networks = [("BTC".to_string(), vec![chain("BTC", 0.0001, 0.0005, true, true, ""), chain("BSC", 0.000001, 0.00001, true, true, "0x77")])].into();
        let ok: Networks = [("BTC".to_string(), vec![chain("BTC-Bitcoin", 0.0002, 0.0005, true, true, "")])].into();
        let n = Nets::new(&[(Exchange::Hyperliquid, &hl), (Exchange::Binance, &bn), (Exchange::Okx, &ok)]);
        assert!(n.same((Exchange::Binance, "BTC"), (Exchange::Hyperliquid, "bitcoin")));
        assert!(n.same((Exchange::Okx, "BTC-Bitcoin"), (Exchange::Hyperliquid, "bitcoin")));
        assert!(!n.same((Exchange::Binance, "BSC"), (Exchange::Hyperliquid, "bitcoin")));
        // in: Binance's fee plus Unit's deposit fee; under Unit's minimum after the fee nothing goes
        let (_, _, cost) = n.cheapest(Exchange::Binance, &bn["BTC"], Exchange::Hyperliquid, &hl["BTC"], 0.01, &[]).unwrap();
        assert!((cost - 0.00013).abs() < 1e-12);
        assert!(n.cheapest(Exchange::Binance, &bn["BTC"], Exchange::Hyperliquid, &hl["BTC"], 0.00035, &[]).is_none());
    }

    #[test]
    fn relay_form_round_trips_and_routes() {
        let usdt_trx = "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t";
        let a: Networks = [("USDT".to_string(), vec![chain("TRC20", 1.5, 10.0, true, true, usdt_trx), chain("ArbitrumOne", 0.1, 10.0, true, true, "0xfd")])].into();
        let b: Networks = [("USDT".to_string(), vec![chain("TRX", 1.0, 0.0, true, true, usdt_trx), chain("ARBEVM", 0.0, 0.0, true, true, "0xfd")])].into();
        let offers = [o(Exchange::Bybit, &[(100.0, 0.0738), (INF, 0.0238)], 1.0, INF)];
        let p = to_proto(&offers, &[(Exchange::Bitget, a), (Exchange::Gate, b)], &["USDT".into()], &["TRX".into()], vec![], 1, 2);
        let (os, cs) = from_proto(&depth_proto::Earn::decode(p.encode_to_vec().as_slice()).unwrap());
        assert_eq!((os.len(), os[0].tiers.clone(), cs.len()), (1, vec![(100.0, 0.0738), (INF, 0.0238)], 4));
        let side = |e| cs.iter().filter(|g| g.ex == e).cloned().collect::<Vec<_>>();
        let (bg, gt) = (side(Exchange::Bitget), side(Exchange::Gate));
        // Tron is avoided by the server: Arbitrum, 0.1
        let (x, y, cost) = cheapest_grouped(&bg, &gt, 100.0).unwrap();
        assert_eq!((x.chain.id.as_str(), y.chain.id.as_str(), cost), ("ArbitrumOne", "ARBEVM", 0.1));
    }

    #[test]
    fn nets_skip_a_contract_on_two_chains() {
        let a: Networks = [("X".to_string(), vec![chain("ETH", 1.0, 0.0, true, true, "0x11"), chain("BSC", 1.0, 0.0, true, true, "0x11")])].into();
        let b: Networks = [("X".to_string(), vec![chain("ERC20", 1.0, 0.0, true, true, "0x11")])].into();
        let n = Nets::new(&[(Exchange::Binance, &a), (Exchange::Bitget, &b)]);
        assert!(!n.same((Exchange::Bitget, "ERC20"), (Exchange::Binance, "BSC")));
    }
}
