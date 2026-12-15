# Kairos Bleed Fix — Execution Plan

Spec authority: user-approved plan v2 (chat, 2026-12-15) as amended: overfitting guardrails,
defensive-only news breaker, maker-TP/taker-SL, cross-compile on workstation then push to Pi.
User amendment 2026-12-15: build all phases in one go (news breaker defensive-only as amended).

Global constraints:
- All Rust. No Python in the shipped path.
- Canonical source is `src/` (Pi root-level duplicate trees are dead copies, untouched).
- 253 historical trades are a tiny sample: structural fixes only, no parameter fitting.
  Any change must not worsen either historical run; bootstrap CI on expectancy must not cross 0.
- TP/partial/BE exits maker; SL exits taker/market (guaranteed fill).
- Cross-compile on workstation (cargo-zigbuild, aarch64 musl); Pi never runs cargo.
- Deploy with binary + state backups; rollback = previous binary + portfolio_state backup.
- Live graduation gate: >=200 fresh forward paper trades, expectancy > 0 net fees, PF >= 1.2,
  max drawdown <= 3%. News breaker is defensive only (halt/block/widen), never trades the news.

Diagnosis (ledger facts): 90 trades, net -$7.92 on $100, PF 0.33, expectancy -$0.088/trade.
SL_HIT 50 (-$11.88), TP_HIT 3; avg win +0.102 vs avg loss -0.233 (payoff inverted vs
designed TP +1.8% / SL -0.6%). Fees $1.753, all exits taker. SOL 19% win, DOGE 18% win.
Zero trades since Dec 9 (152 identical hourly journal reports).

## Task 1: Phase 0 ledger miner + zero-trade diagnosis
Steps: Rust bin `src/bin/ledger.rs` merges portfolio_state snapshots (current + .bak)
into normalized JSONL + expectancy tables per symbol/exit with bootstrap CI on expectancy.
Read trader entry path; write zero-trade root-cause report.
Expected: `cargo run --bin ledger` emits ledger.jsonl (253 rows) + stats; `cargo test --bin ledger` green.

## Task 2: Phase 1 append-only JSONL trade journal
Steps (TDD): failing tests for journal writer (append, one JSON object per line, entry+exit
events carry symbol/side/prices/fees-net/exit_reason/ofi/spread/regime), then implement
`src/trading/journal.rs`, wire into trader entry/exit paths.
Expected: tests RED then GREEN; engine writes data/trade_journal.jsonl in paper run.

## Task 3: Phase 2 structural strategy fixes
Steps (TDD per fix): fee gate (no entry unless expected edge >= 3x round-trip fees + spread);
symbol admission BTC/ETH only; payoff repair (later BE/partial triggers, TP >= 2x realized SL);
maker fees on TP/partial/BE exits, taker fees on SL exits; risk governor (daily loss stop,
drawdown kill-switch flatten+lockout, max-hold time-stop); stopout-escalation cooldowns.
Expected: each fix has a watched-RED unit test, then GREEN; full `cargo test` green.

## Task 4: News defensive circuit breaker
Steps (TDD): grouped >=1MB keyword corpus (`news-corpus/keywords.txt`, GROUP<tab>keyword),
aho-corasick matcher (`src/news/`), defensive reaction matrix (halt entries / block symbol /
widen stops / log-only, with severity + decay). Wire into trader entry gate fail-closed
on corpus load failure. No news-direction trading.
Expected: matcher tests green (group hits, decay, fail-closed); corpus >= 1MB, deduped.

## Task 5: Cross-compile on workstation
Steps: cargo-zigbuild aarch64-unknown-linux-musl release build; verify `file` output is
statically linked aarch64 ELF; smoke-run is NOT possible locally (aarch64) — Pi run is the smoke test.
Expected: `target/aarch64-unknown-linux-musl/release/market-intel-engine` exists, ELF 64-bit ARM.

## Task 6: Deploy to Pi + verify
Steps: backup Pi binary + portfolio_state.json; rsync new binary; restart
market-intel-engine.service; verify journal lines (no crash loop), hourly report resumes,
UI on :3000 renders live data; journal file begins.
Expected: service active, equity sane, trade_journal.jsonl created on Pi.

## Final Review
verification-before-completion over full suite + live checks; requesting-code-review
fresh reviewer on branch diff; fix Critical/Important in one RED->GREEN pass.
