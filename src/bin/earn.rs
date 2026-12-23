//! Earn scanner CLI (read-only; never subscribes, redeems or withdraws).
//!   earn scan [COIN,..]               every offer, best rate first
//!   earn plan COIN AMOUNT [CAP]       best split of AMOUNT over the low-risk offers, at most CAP (0.3) per venue
//!   earn route COIN AMOUNT [AVOID]    cheapest network between every pair of venues (read keys from the Keychain;
//!                                     networks of every coin, one request per venue); AVOID = chain names never
//!                                     used, comma separated (default TRX: Tron's fees are too high), "-" for none
use depth::{earn, trade, Exchange};

#[tokio::main]
async fn main() {
    depth::ws::cli_proxy();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| a.get(i).cloned().unwrap_or_default();
    let keys = |e: Exchange| trade::keychain(e);
    match arg(0).as_str() {
        "scan" | "plan" => {
            let coins: Vec<String> = arg(1).split(',').filter(|s| !s.is_empty()).map(|s| s.to_uppercase()).collect();
            let (mut offers, notes) = earn::scan(&coins, keys).await;
            for n in &notes { eprintln!("note: {n}") }
            if arg(0) == "scan" {
                offers.sort_by(|x, y| x.coin.cmp(&y.coin).then(y.rate_at(0.0).total_cmp(&x.rate_at(0.0))));
                for o in &offers {
                    let tiers = o.tiers.iter().map(|t| format!("{}:{:.2}%", if t.0.is_finite() { t.0.to_string() } else { "inf".into() }, t.1 * 100.0)).collect::<Vec<_>>().join(" ");
                    println!("{:6} {:12} {:9} {:7.2}%  min {:<8} max {:<12} redeem {:>5}m {}  {}  [{tiers}]", o.coin, format!("{:?}", o.ex), format!("{:?}", o.kind),
                        o.rate_at(0.0) * 100.0, o.min, o.max, o.redeem_min, if o.risky { "RISKY" } else { "     " }, o.product);
                }
                return;
            }
            let amount: f64 = arg(2).parse().expect("plan COIN AMOUNT [CAP]");
            let cap: f64 = arg(3).parse().unwrap_or(0.3);
            offers.retain(|o| !o.risky);
            let (split, rate) = earn::allocate(&offers, amount, cap);
            for (i, x) in &split { let o = &offers[*i]; println!("{:12} {:24} {:>12.2}  {:6.2}%", format!("{:?}", o.ex), o.product, x, o.rate(*x) * 100.0) }
            println!("blended {:.2}% a year on {amount} {} ({:.2} placed), venue cap {:.0}%", rate * 100.0, arg(1), split.iter().map(|x| x.1).sum::<f64>(), cap * 100.0);
        }
        "route" => {
            let (coin, amount) = (arg(1).to_uppercase(), arg(2).parse::<f64>().expect("route COIN AMOUNT [AVOID]"));
            let avoid: Vec<String> = match arg(3).as_str() { "" => vec!["TRX".into()], "-" => vec![], s => s.split(',').map(String::from).collect() };
            let ks: Vec<_> = earn::VENUES.iter().map(|&e| keys(e)).collect();
            let rs = futures_util::future::join_all(earn::VENUES.iter().zip(&ks).map(|(&e, k)| earn::networks(e, k.as_ref()))).await;
            let mut all = vec![];
            for (e, r) in earn::VENUES.into_iter().zip(rs) { match r { Ok(m) => all.push((e, m)), Err(err) => eprintln!("note: {err:#}") } }
            let nets = earn::Nets::new(&all.iter().map(|(e, m)| (*e, m)).collect::<Vec<_>>());
            let none = vec![];
            for (f, fm) in &all { for (t, tm) in &all {
                if f == t { continue }
                let (fc, tc) = (fm.get(&coin).unwrap_or(&none), tm.get(&coin).unwrap_or(&none));
                match nets.cheapest(*f, fc, *t, tc, amount, &avoid) {
                    Some((x, y, cost)) => println!("{:12} -> {:12} cost {:<12} {} -> {}", format!("{f:?}"), format!("{t:?}"), cost, x.id, y.id),
                    None => println!("{:12} -> {:12} none", format!("{f:?}"), format!("{t:?}")),
                }
            }}
        }
        _ => eprintln!("usage: earn scan [COIN,..] | plan COIN AMOUNT [CAP] | route COIN AMOUNT [AVOID]"),
    }
}
