//! Live connector check: `probe <exchange> <market> <base> [quote] [seconds]`.
//! Prints the first sample of every event kind, then a summary with sanity checks.
//! Exits non-zero if a required event kind is missing or a check fails.
//! Full market: `probe --all <exchange> <market> [seconds=20] [--max-sockets N]` (ex::spawn_all, T1_ALL_LIMIT caps it;
//! T1_TIER_A=BTCUSDT,ETHUSDT puts symbols in tier A, T1_RESYNC=<SYMBOL> forces one diff-book resync on Binance,
//! T1_ADD_AFTER=<s> holds the last instrument back and passes it to Handle.add after s seconds).
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;
use depth::*;

#[tokio::main]
async fn main() {
    depth::ws::cli_proxy();
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.first().is_some_and(|s| s == "--all") { std::process::exit(probe_all(&a[1..]).await) }
    let usage = "usage: probe <exchange> <spot|margin|perp|option> <base> [quote=USDT] [seconds=20]";
    let ex = a.first().and_then(|s| Exchange::parse(s)).expect(usage);
    let market = a.get(1).and_then(|s| Market::parse(s)).expect(usage);
    let base = a.get(2).expect(usage).to_uppercase();
    let quote = a.get(3).map(|s| s.to_uppercase()).unwrap_or("USDT".into());
    let secs: u64 = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(20);

    let (tx, mut rx) = tokio::sync::mpsc::channel(depth::TX_CAP);
    let tasks = ex::spawn(ex, &Sub { market, base, quote }, tx);
    if tasks.is_empty() {
        println!("{ex:?} {market:?}: unsupported");
        std::process::exit(2);
    }

    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    let mut last: HashMap<&str, Msg> = HashMap::new();
    let mut books: HashMap<String, Book> = HashMap::new();
    let mut symbols = HashSet::new();
    let mut bad: Vec<String> = vec![];
    let mut lag = (0i64, 0usize);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);

    while let Ok(Some(m)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        let k = m.ev.kind();
        let n = count.entry(k).or_default();
        if *n == 0 { println!("first {k:<8} {} {:?}", m.symbol, m.ev); }
        *n += 1;
        symbols.insert(m.symbol.to_string());
        if k != "optinfo" && k != "ls" && k != "oi" { lag.0 += m.recv - m.ts; lag.1 += 1; }
        match &m.ev {
            Event::Book { snapshot, bids, asks } => {
                let b = books.entry(m.symbol.to_string()).or_default();
                b.apply(*snapshot, bids, asks);
                if let (Some(bb), Some(ba)) = (b.best_bid(), b.best_ask()) {
                    if bb.0 >= ba.0 && bad.len() < 5 { bad.push(format!("crossed book {} bid {} >= ask {}", m.symbol, bb.0, ba.0)); }
                }
            }
            Event::Bbo { bid, ask, .. } if *bid > 0.0 && *ask > 0.0 && bid > ask && bad.len() < 5 => {
                bad.push(format!("crossed bbo {} bid {bid} > ask {ask}", m.symbol));
            }
            _ => {}
        }
        last.insert(k, m);
    }

    println!("\n== {ex:?} {market:?} over {secs}s, {} symbols", symbols.len());
    for (k, n) in &count { println!("{k:<8} {n:>7}  last: {:?}", last[k].ev); }
    if lag.1 > 0 { println!("avg exchange->local lag: {} ms", lag.0 / lag.1 as i64); }

    let required: &[&str] = match market {
        Market::Spot => &["trade", "book", "bbo"],
        // margin shares the spot book: its connectors only poll borrow rates (none at all where the venue publishes none: exit 2)
        Market::Margin => &["borrow"],
        Market::Perp => &["trade", "book", "bbo", "mark"],
        Market::Option => &["greeks", "mark", "optinfo"],
    };
    for r in required { if !count.contains_key(r) { bad.push(format!("missing {r}")); } }

    // Book top must sit near the BBO and trades near the book (single-symbol markets).
    if !matches!(market, Market::Option | Market::Margin) {
        if let (Some(b), Some(Msg { ev: Event::Bbo { bid, ask, .. }, symbol, .. })) = (books.values().next(), last.get("bbo")) {
            let mid = (bid + ask) / 2.0;
            if let (Some(bb), Some(ba)) = (b.best_bid(), b.best_ask()) {
                println!("book {symbol}: {} x {} levels, top {} / {}", b.depth().0, b.depth().1, bb.0, ba.0);
                if ((bb.0 + ba.0) / 2.0 - mid).abs() / mid > 0.002 { bad.push(format!("book mid {} far from bbo mid {mid}", (bb.0 + ba.0) / 2.0)); }
            }
            if let Some(Msg { ev: Event::Trade { px, .. }, .. }) = last.get("trade") {
                if (px - mid).abs() / mid > 0.01 { bad.push(format!("trade {px} far from bbo mid {mid}")); }
            }
        }
    }

    if bad.is_empty() {
        println!("OK");
    } else {
        for b in &bad { println!("FAIL {b}"); }
        std::process::exit(1);
    }
}

/// `--all`: every instrument of one venue-market. Checks: every symbol seen, sockets up at once <= --max-sockets,
/// zero rate-limit answers, no crossed bbo or book; prints msgs/s per kind and the ConnEvent log.
async fn probe_all(a: &[String]) -> i32 {
    let usage = "usage: probe --all <exchange> <spot|margin|perp|option> [seconds=20] [--max-sockets N]";
    let ex = a.first().and_then(|s| Exchange::parse(s)).expect(usage);
    let market = a.get(1).and_then(|s| Market::parse(s)).expect(usage);
    let secs: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
    let max_sockets: Option<usize> = a.iter().position(|s| s == "--max-sockets").map(|i| a.get(i + 1).and_then(|s| s.parse().ok()).expect(usage));
    let universe = match ex::instruments(ex, market).await {
        Ok(u) => ex::all_limit(u),
        Err(e) => { println!("{ex:?} {market:?}: instruments: {e:#}"); return 1 }
    };
    if universe.is_empty() { println!("{ex:?} {market:?}: no instruments (not ported yet)"); return 2 }

    let (tx, mut rx) = tokio::sync::mpsc::channel(depth::TX_CAP);
    let (conn_tx, mut conn_rx) = tokio::sync::mpsc::unbounded_channel();
    // T1_TIER_A=<n>: the first n symbols are tier A (measures the cost of the deep-book channel); or a comma list of symbols
    let tier_a = TierA::default();
    if let Ok(v) = std::env::var("T1_TIER_A") {
        let n = v.parse::<usize>().ok();
        tier_a.write().unwrap().extend(universe.iter().enumerate().filter(|(i, s)| n.map_or_else(|| v.split(',').any(|x| x == &*s.symbol), |n| *i < n)).map(|(_, s)| s.symbol.clone()));
    }
    let add_after: Option<u64> = std::env::var("T1_ADD_AFTER").ok().and_then(|s| s.parse().ok());
    let held: Vec<Instrument> = if add_after.is_some() { universe.last().cloned().into_iter().collect() } else { vec![] };
    let h = ex::spawn_all(ex, market, universe[..universe.len() - held.len()].to_vec(), tier_a, tx, conn_tx);
    if h.tasks.is_empty() { println!("{ex:?} {market:?}: unsupported"); return 2 }
    if let Some(s) = add_after.filter(|_| !held.is_empty()) {
        let add = h.add.clone();
        tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(s)).await; println!("ADD  {}", held[0].symbol); let _ = add.send(held); });
    }

    let start = tokio::time::Instant::now();
    let deadline = start + Duration::from_secs(secs);
    let at = || start.elapsed().as_secs_f64();
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    let mut kind_syms: HashMap<&str, HashSet<std::sync::Arc<str>>> = HashMap::new();
    let mut seen: HashSet<std::sync::Arc<str>> = HashSet::new();
    let mut books: HashMap<std::sync::Arc<str>, Book> = HashMap::new();
    let (mut up, mut peak) = (HashSet::new(), 0);
    let mut bad: Vec<String> = vec![];
    loop {
        tokio::select! {
            m = tokio::time::timeout_at(deadline, rx.recv()) => {
                let Ok(Some(m)) = m else { break };
                *count.entry(m.ev.kind()).or_default() += 1;
                kind_syms.entry(m.ev.kind()).or_default().insert(m.symbol.clone());
                match &m.ev {
                    Event::Bbo { bid, ask, .. } if *bid > 0.0 && *ask > 0.0 && bid > ask && bad.len() < 5 => bad.push(format!("crossed bbo {} bid {bid} > ask {ask}", m.symbol)),
                    Event::Book { snapshot, bids, asks } => {
                        let b = books.entry(m.symbol.clone()).or_default();
                        b.apply(*snapshot, bids, asks);
                        if let (Some(bb), Some(ba)) = (b.best_bid(), b.best_ask()) {
                            if bb.0 >= ba.0 && bad.len() < 5 { bad.push(format!("crossed book {} bid {} >= ask {}", m.symbol, bb.0, ba.0)); }
                        }
                    }
                    _ => {}
                }
                seen.insert(m.symbol);
            }
            Some(c) = conn_rx.recv() => match c {
                ConnEvent::Up { name, symbols, kinds, .. } => {
                    println!("[+{:.1}s] UP   {name} {} symbols kinds={kinds:?}", at(), symbols.len());
                    up.insert(name);
                    peak = peak.max(up.len());
                }
                ConnEvent::Down { name, .. } => { println!("[+{:.1}s] DOWN {name}", at()); up.remove(&name); }
                ConnEvent::Gap { name, symbols, kinds, from, to } => println!("[+{:.1}s] GAP  {name} {} symbols kinds={kinds:?} {from}..{to}", at(), symbols.len()),
            },
        }
    }
    for t in &h.tasks { t.abort() }

    let hits = ws::limit_hits();
    println!("governor {}", serde_json::to_string(&budget::stats()).unwrap_or_default());
    println!("\n== {ex:?} {market:?} --all over {secs}s: {}/{} symbols, sockets peak {peak}, rate-limit hits {hits}", seen.len(), universe.len());
    // s per symbol = mean interval between two records of one symbol (the !bookTicker cadence for tail bbo)
    for (k, n) in &count {
        let syms = kind_syms[k].len();
        println!("{k:<8} {n:>9}  {:>9.1}/s  {syms:>5} symbols  {:>6.2} s per symbol", *n as f64 / secs as f64, (secs * syms as u64) as f64 / *n as f64);
    }
    if let Some(max) = max_sockets.filter(|m| peak > *m) { bad.push(format!("sockets peak {peak} > {max}")); }
    if hits > 0 { bad.push(format!("{hits} rate-limit answers")); }
    let missing: Vec<_> = universe.iter().filter(|i| !seen.contains(&i.symbol)).map(|i| &*i.symbol).collect();
    if !missing.is_empty() { bad.push(format!("{} symbols never seen: {}", missing.len(), missing[..missing.len().min(20)].join(" "))); }
    if bad.is_empty() { println!("OK"); return 0 }
    for b in &bad { println!("FAIL {b}"); }
    1
}
