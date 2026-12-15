# KAIROS // L2 market intelligence engine

<p>
![Rust](https://img.shields.io/badge/-Rust-16A34A?style=for-the-badge&logo=rust&logoColor=white&labelColor=000000)
![Tokio](https://img.shields.io/badge/-Tokio-16A34A?style=for-the-badge&logo=tokio&logoColor=white&labelColor=000000)
</p>


KAIROS is a low-latency market intelligence and order book reconstruction engine written in Rust. It connects concurrently to Binance Spot L2 market data feeds, maintains lock-free in-memory orderbooks with integer-based tick precision, computes real-time Order Flow Imbalance (OFI), and runs an adaptive, self-improving paper execution strategy.

A self-contained web telemetry dashboard is served on `http://localhost:3000`, built with Apple OLED design principles (pitch black `#000000`, tabular monospace numbers, glassmorphic surfaces, and sub-millisecond updates).

## Key features

1. native In-Memory L2 Orderbook (`src/engine/`)
 - Integer-Based Micro-Ticks: Price scaled by $10^5$, quantity scaled by $10^4$ (`u64`/`i64`) to eliminate floating-point drift and rounding errors.
 - Zero-Allocation Hot Path: Cache-aligned price levels (`#[repr(align(64))]`) preventing heap thrashing.
 - Order Flow Imbalance (OFI): Real-time institutional buy/sell pressure metrics calculated across top 10/20 book levels.
 - Micro-Price & Skew: Real-time mid-price, depth-weighted micro-price, and spread monitoring in basis points.

2. Multi-Asset Async Ingestion (`src/market_data/`)
 - Concurrent ingestion across `BTCUSDT`, `ETHUSDT`, `SOLUSDT`, and `DOGEUSDT` via Binance Multi-Stream WebSocket (`@depth@100ms` and real-time trade execution feeds).
 - REST snapshot bootstrapping with strict sequence ID delta validation and queue buffering (`src/market_data/sequencer.rs`).
 - Network decoupled from engine processing via high-capacity lock-free channels.

3. Self-Improving Execution Engine (`src/trading/`)
 - $100,000 Starting Capital: Multi-asset dynamic position sizing committing 22.5% of total mark-to-market equity per asset (~90% total portfolio utilization).
 - Exact Accounting: Simulates realistic L2 depth walking by exact token quantity, accounting for slippage, 0.075% taker fees, and exact cash-equity reconciliation down to the sub-cent.
 - Adaptive Strategy Regimes: Automatically tunes Take Profit, Stop Loss, OFI hurdles, and compounding factors based on rolling trade outcomes:
     - `MOMENTUM_COMPOUNDING`: Expanding profit targets, 1.15x compounding scale.
     - `ALPHA_OPTIMAL`: Baseline balanced alpha capture.
     - `DEFENSIVE_SELECTIVE`: Strict OFI filtering and tightened stops during chop.

4. Telemetry & Apple OLED Dashboard (`src/server/`)
 - Embedded `axum` HTTP and WebSocket server streaming snapshots at 20 FPS.
 - Segmented multi-asset switching (`BTC`, `ETH`, `SOL`, `DOGE`).
 - Real-time Bid/Ask order depth ladder with dynamic color fills.
 - Execution tape and institutional OFI gauge.

5. Concise Telegram Dispatcher (`src/notifier/`)
 - Non-blocking async Telegram reporter delivering hourly P&L and self-improvement summaries (zero per-trade spam).

## Project structure

```
├── Cargo.toml
├── .env.example
├── src/
│   ├── main.rs                   # Engine coordinator and event loop
│   ├── engine/
│   │   ├── types.rs              # Fixed-point price/qty types & PriceLevel
│   │   ├── orderbook.rs          # Cache-aligned L2 OrderBook implementation
│   │   └── metrics.rs            # OFI, micro-price, spread & depth metrics
│   ├── market_data/
│   │   ├── types.rs              # MarketEvent definitions
│   │   ├── sequencer.rs          # Snapshot synchronization & delta validator
│   │   └── binance.rs            # Multi-asset WebSocket & REST client
│   ├── trading/
│   │   ├── types.rs              # Position, ClosedTrade, and Portfolio summary
│   │   └── trader.rs             # Paper trader, fill simulator & adaptive heuristic
│   ├── notifier/
│   │   └── telegram.rs           # Async Telegram alert dispatcher
│   └── server/
│       ├── telemetry.rs          # DTOs and WebSocket serialization
│       └── web.rs                # Axum web server and Apple OLED UI
```

## Quickstart

### Prerequisites
- [Rust](https://rustup.rs/) (1.80+ recommended)

### Setup & run
1. Copy environment template:
   ```bash
   cp .env.example .env
   ```
 *(Optionally add `TELEGRAM_BOT_TOKEN` and `TELEGRAM_CHAT_ID` to receive hourly reports)*

2. Build and launch release binary:
   ```bash
   cargo run --release
   ```

3. Open the visual dashboard:
 Navigate to [http://localhost:3000](http://localhost:3000) in your browser.
