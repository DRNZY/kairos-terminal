# Kairos — build services (Drnzy)

Trading systems built and maintained in Rust, from a working production
example (Kairos: Binance L2 ingestion → OFI metrics → paper/live execution
logic → dashboard, running unattended on a Pi Zero 2 W since 2026).

## Offerings

| Package | Scope | Price (indicative) |
|---|---|---|
| Strategy audit | Review an existing bot/strategy: expectancy math, fee drag, exit logic, overfitting check. Written findings, no code changes required. | €1,500–3,000 fixed |
| Backtester / replay harness | Rust walk-forward backtester with fee/slippage model, blind protocol, graph report. | €4,000–9,000 fixed |
| Trading engine build | Market-data ingestion (L2/trades), signal engine, risk governor, journal + dashboard, deploy to your hardware. | €12,000–30,000 fixed by scope |
| Ongoing maintenance | Updates, exchange API changes, monitoring. | Retainer from €750/mo |

Hourly rate for scoped work: €75–125/h (NL/EU remote). Fixed-price
preferred; 30% upfront, balance on acceptance tests.

## What you get

- Real-time L2 orderbook processing in Rust (tokio, no Python in the hot path)
- Fee-aware execution logic (maker/taker split, post-only entries)
- Risk governors: drawdown halts with escalation, fee gates, stopout cooldowns
- Append-only trade journal + expectancy reporting (CI on every claim)
- Defensive news circuit breaker (1 MB grouped keyword corpus, fail-closed)
- Deployable to Pi-class hardware or any Linux VPS; systemd service included

## Ground rules

- No guaranteed returns, ever. I sell engineering, not outcomes.
- Paper-first validation gates before any live capital.
- Your keys stay yours: systems are designed non-custodial (trade-only API keys).
- Source code delivered at project completion (your IP, your repo).

Contact: via GitHub (DRNZY).
