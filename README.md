<div align="center">

# Kairos

<p>
 <img src="https://img.shields.io/badge/-Rust-0EA5E9?style=for-the-badge&logo=rust&logoColor=white&labelColor=0A0A0D" alt="Rust" />
 <img src="https://img.shields.io/badge/-Tokio-0EA5E9?style=for-the-badge&logo=tokio&logoColor=white&labelColor=0A0A0D" alt="Tokio" />
 <img src="https://img.shields.io/badge/-Linux-0EA5E9?style=for-the-badge&logo=linux&logoColor=white&labelColor=0A0A0D" alt="Linux" />
</p>

<p>
 <strong>Order-flow intelligence engine for Binance spot.</strong><br/>
 <em>L2 imbalance signals, post-only maker entries, fee-gated risk — runs on a Pi Zero 2 W.</em>
</p>

<p>
 <img src="https://img.shields.io/badge/status-EARLY%20ALPHA-ff4d00?style=for-the-badge" alt="Early alpha" />
 <img src="https://img.shields.io/badge/version-0.1.0--alpha.1-blue?style=for-the-badge" alt="v0.1.0-alpha.1" />
 <img src="https://img.shields.io/badge/License-MIT-181818?style=for-the-badge" alt="MIT License" />
</p>

> **Early alpha / paper only.** Kairos simulates execution against live market
> data; it does not place real orders. Track record under the current strategy
> is unproven — see [`docs/track-record/`](docs/track-record/) for the raw
> ledger, including losses, and the blind-simulation methodology.

</div>

Kairos streams Binance L2 orderbooks, computes order-flow imbalance (OFI),
depth imbalance and micro-price signals, and trades BTC/ETH in a paper
portfolio with maker-first execution. A drawdown governor, a fee gate, and a
defensive news circuit breaker (1 MB grouped keyword corpus over RSS feeds)
sit around the signal. Everything is Rust; the whole stack — engine,
dashboard, journal — runs on a Raspberry Pi Zero 2 W.

## Features

- L2 orderbook ingestion (Binance depth diffs + trades, sequenced snapshots)
- OFI-smoothed momentum entries with post-only limit fills, fee gate (edge ≥ 4× round-trip costs), BTC/ETH admission
- ATR-scaled stops (2× 15m range, clamped), breakeven lock at 0.75R, partials at 1.5R, TP at 3R, maker fees on take-profits, taker on stops
- Drawdown governor: −3% from peak halts entries (24h → 72h → 30d escalation, peak rebase on expiry)
- News circuit breaker: grouped keyword corpus, Aho-Corasick scan, halt/block reactions only — never trades the news, fail-closed
- Append-only JSONL trade journal + hourly Telegram P&L reports
- Web dashboard (public/index.html) with equity, depth ladder, executions, news log and engine log panels

## Quick start

Requirements: Rust (recent stable), a Binance account is **not** required
(public streams only), optional Telegram bot for hourly reports.

```bash
git clone https://github.com/DRNZY/kairos.git
cd kairos
cp .env.example .env   # optional: TELEGRAM_BOT_TOKEN / TELEGRAM_CHAT_ID
cargo build --release
./target/release/market-intel-engine
# dashboard on http://localhost:3000
```

State lives in `data/portfolio_state.json` (git-ignored), the trade journal
in `data/trade_journal.jsonl`, news hits in `data/news_log.jsonl`.
The keyword corpus for the breaker ships in `news-corpus/keywords.txt`
(point `NEWS_KEYWORDS_PATH` elsewhere to replace it; missing/empty corpus
fails closed — entries stay halted).

API: `GET /` dashboard · `GET /ws` telemetry stream · `POST /api/reset` ·
`GET /api/news-log` · `GET /api/engine-log`.

## Security notes

- Binds `0.0.0.0:3000` by design (LAN dashboard). **Do not expose to the internet.**
- `POST /api/reset` is unauthenticated unless `KAIROS_API_TOKEN` is set;
  when set, requests must send header `x-kairos-token: <token>`.
- No CORS layer (same-origin dashboard only).
- Secrets only via `.env` (git-ignored, never commit it). Telegram token has
  no trading permissions; no exchange keys are used at all (paper engine).
- Dependency scan (OSV/RustSec, Dec 2026): clean except `chrono`
  RUSTSEC-2026-0543 (upstream unmaintained notice, no fix available; usage
  is timestamp-only). `serde_json` and `url` pinned past their advisories.

## Building from source

```bash
cargo test            # unit tests (journal, gates, governor, news breaker)
cargo build --release
```

Cross-compile for the Pi from a workstation (the Pi never compiles):

```bash
cargo install cargo-zigbuild   # + zig toolchain
cargo zigbuild --release --target aarch64-unknown-linux-musl
```

## License

MIT. The dashboard glass effect for the Pi UI uses
[liquidGL](https://github.com/naughtyduk/liquidGL) (MIT, vendored inline);
React experiments use [liquid-glass-react](https://github.com/rdev/liquid-glass-react) (MIT).
