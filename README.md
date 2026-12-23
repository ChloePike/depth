<p align="center"><img src="assets/appicon/icon-1024.png" width="128" alt="Depth icon"></p>

# Depth

[![build](https://github.com/ChloePike/depth/actions/workflows/build.yml/badge.svg)](https://github.com/ChloePike/depth/actions/workflows/build.yml)
[![license](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)

A local, multi-exchange crypto trading terminal for macOS, Windows and Linux. Twelve venues streamed side by side,
aggregated into one book, one tape and one chart, with order entry on the venues you hold keys for.
No account: the app talks to the exchanges itself, and your keys and orders never pass through a Depth server.

![Depth: BTC perpetual across every venue, with the liquidation map, book heatmap and demo positions](docs/screenshot.png)

## What it does

**Market data, twelve venues at once**: Binance, Bybit, Bitget, OKX, MEXC, Coinbase, Kraken, Gate,
Hyperliquid, Lighter, Bitfinex, Bitstamp, plus the Deribit BTC / ETH option chains. Spot, margin,
perpetuals and options (where the venue lists them).

- Composite index price (venue mids weighted by recent volume), aggregated candles, CVD
- Aggregated order book (mid-aligned per venue), individual orders per level where known (L3),
  book heatmap, liquidity walls
- Stocks and commodities matched across venues under their own names (XAU = Hyperliquid
  `xyz:GOLD`, BZ = Lighter `BRENTOIL`, ...)
- Trades tape, liquidations, open interest, funding (hourly-normalized, with countdown), basis,
  long/short ratios, option chains with greeks
- Per-venue share of volume and resting depth

**History without keeping the app open**: the past week of a chart (bars, order flow, book heatmap, liquidations,
footprint) arrives as one download from a free public server, for the coins it records; any other comes from the
exchanges as before. See [what that server sees](#the-free-history-server).

**Chart**: candles from 1m to 1W in one to four cells, MA, Bollinger, session VWAP with ±1σ/±2σ
bands, visible-range volume profile (POC, value area, high-volume nodes), breakouts, mark price,
liquidation heatmap over time (Coinglass-style, estimated across every venue), footprint, whale
bubbles, RSI / MACD / delta panes, expected-move cone, drawing tools with alerts, bar replay, and
trading on the chart (drag orders and TP / SL).

**Custom indicators**: write your own panes in TypeScript over every column the chart has (price, CVD, OI,
funding, order flow, liquidations), reloaded on save, sandboxed; see [docs/SCRIPTS.md](docs/SCRIPTS.md).

**Signals and models** (all thresholds relative to the instrument's own history):
volume spikes, liquidation cascades, OI vs price divergence, crowded funding, spot vs perp flow,
basis extremes, whale prints, cross-venue dislocations; EWMA volatility forecast, book/flow
pressure, carry table.

**Hunter**: a page that scans every perp and spot market of Binance, Bybit, OKX, Bitget, Gate, MEXC and
Hyperliquid at once for operator-run alts: 15m / 1h moves, volume multiple, the most extreme funding, OI change,
liquidations, the largest cross-venue spot / perp gap, and an operator-type score from 30 days of hourly bars (it
names the kind of coin, not when it moves). Majors and tokenized stocks / commodities are left out; alerts land in
the page's log, system notifications only if you turn them on.

**Trading** (Bybit and Binance verified on live accounts; OKX, Bitget, Gate, Kraken, Hyperliquid
and Lighter implemented and marked untested): limit / market / post-only / BBO orders, smart order
routing across venues, whole-position and staged TP/SL, close / reverse / close-all, positions with
funding estimates and funding paid since open, account-wide liquidation estimates for unified /
portfolio-margin accounts, order / trade / position history, wallets and transfers between a venue's accounts.
Open orders edit in place (price, size or value), TP / SL typed as a price or as PnL % (ROE), pre-trade risk
limits, a daily loss stop and a kill switch, and a demo account that trades every venue's live book without keys.
Options on Bybit and Deribit (coin-settled BTC / ETH; both marked untested): limit orders from the chain and
position insurance bought on the venue's real asks, held options with greeks.
Private data arrives over WebSocket pushes, never REST polling.

## Getting started

1. Download `Depth-macos-arm64.zip` from the [latest release](https://github.com/ChloePike/depth/releases/latest),
   move Depth.app to Applications, right-click it and choose **Open** the first time.
2. Pick a pair in the toolbar and a market (Spot / Margin / Perpetual / Options). Market data needs no account.
3. To see positions or trade: Settings (⌘,) → API Keys. Start with a read-only key.

The full walkthrough (window layout, every indicator, order entry, smart routing, positions, transfers,
troubleshooting) is in **[docs/GUIDE.md](docs/GUIDE.md)** ([中文](docs/GUIDE.zh-CN.md)).

## Security

- API keys live in the macOS Keychain (service `depth`), never in files or process arguments.
- Use read-only keys first; never enable withdrawal permission.
- Every order goes through a confirmation sheet (configurable); destructive actions ask twice.

## The free history server

`https://data.depth.mtf.exchange/dhf/<COIN>/<YYYYMMDD>` serves recorded chart history: today and the seven days before it,
no key. Depth asks it for the coin you open, so it sees that coin's name and your IP address, and nothing else: no account,
keys, positions or orders. Live data and trading go to the exchanges and never to it. The past week of a coin is downloaded
once per UTC day, from about 20 MB for a small coin to 110 MB for BTC, and today's part when you open it and once more
20 minutes later. It is rate-limited and comes without any promise of uptime: when it does not answer, Depth asks the exchanges. Turn it off in
Settings → General → *Chart history from the Depth server*.

Relay mode (Settings → Core Server) is for people who run a core server of their own: it needs that server's address and a
credential from its operator, and is off until both are set. [docs/SERVER.md](docs/SERVER.md) describes how to build one.

## Download

Each [release](https://github.com/ChloePike/depth/releases) has macOS (Apple silicon), Windows x64 and
Linux x64 builds. macOS builds are ad-hoc signed, not notarized: on first launch, right-click Depth.app
and choose Open. Windows builds are unsigned.

## Build

Requirements: Rust (stable, edition 2024). The app bundle needs macOS 26; the binary builds on any OS.

```sh
scripts/bundle.sh                 # builds and installs /Applications/Depth.app (macOS)
APP=dist/Depth.app scripts/bundle.sh   # build into another location
```

Development:

```sh
cargo test --workspace                                   # unit tests
cargo run --bin probe -- binance perp BTC USDT 20        # live check of one connector
scripts/probe-all.sh 20                                  # every exchange x market
cargo run --release -p t1-ui                             # run the app (any platform)
```

## Layout

```
proto/      history file and relay wire format (crate depth-proto)
src/        data layer: exchange connectors (src/ex), aggregation (agg.rs), trading (trade/),
            routing (route.rs), signals and models (quant.rs), WebSocket / REST plumbing (ws.rs)
ui/         the app (eframe / egui): chart, book, options, order panel, account tables, settings
scripts/    bundling, icon, live regression
```

## Disclaimer

This is a personal tool, not financial advice. Signals and models are descriptive and unvalidated.
Trading on leverage can lose more than the margin you put up. Test every venue with the minimum size.

## Contributing

Bug reports and feature requests: [open an issue](https://github.com/ChloePike/depth/issues/new/choose).
Pull requests are welcome, see [CONTRIBUTING.md](CONTRIBUTING.md). Security problems: see [SECURITY.md](SECURITY.md),
not a public issue.

## Support

If Depth is useful to you, donations are welcome:

| Chain | Address |
|---|---|
| EVM (Ethereum, Arbitrum, Base, BSC, ...) | `0x26560E832f3a012c2Bacab54e813A32bD31CA50C` |
| Solana | `AVtNTi7AJiax7m17jWMRvEYLR2Ab9WyqqrUmriLVHnoq` |
| Bitcoin | `bc1qq23vdqqjd32dw0887n4t5h06sxsr9dsg5ar4hx` |

## License

Licensed under the [GNU General Public License v3.0](LICENSE) or (at your option) any later version.
Derivative works must be released under the same license.
Exchange logos in `assets/icons` are trademarks of their owners and are used only to identify the venues.
