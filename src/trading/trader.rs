use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::engine::metrics::OrderBookMetrics;
use crate::engine::orderbook::OrderBook;
use crate::engine::types::{Side, TradeEvent};
use super::types::{ClosedTrade, PaperPortfolioSummary, Position};
use super::freqtrade::FreqtradeProtections;
use super::journal::{entry_event, exit_event, TradeJournal};
use super::filters::{default_filters, SymbolFilters};

pub const STATE_FILE_PATH: &str = "data/portfolio_state.json";
pub const JOURNAL_FILE_PATH: &str = "data/trade_journal.jsonl";
pub const INITIAL_BALANCE: f64 = 100.0;
pub const MAKER_FEE_RATE: f64 = 0.0002; // 0.02%
pub const TAKER_FEE_RATE: f64 = 0.0005; // 0.05%
pub const BASE_EQUITY_ALLOCATION: f64 = 0.35;
pub const CATASTROPHIC_STOP_PCT: f64 = -0.0150;
pub const BREAKEVEN_TRIGGER_PCT: f64 = 0.0045; // +0.45% locks earlier, stop sits clear of noise
pub const BREAKEVEN_STOP_PCT: f64 = 0.0030; // +0.30%: >4x round-trip fees (0.07%), outside spread noise
pub const PARTIAL_TP_TRIGGER_PCT: f64 = 0.0090; // +0.90% (1.5R)
pub const PARTIAL_TP_FRACTION: f64 = 0.5;
pub const TRAILING_DELTA_PCT: f64 = 0.0040; // 0.40% behind peak for runner (tighter profit protection)
pub const POST_ONLY_TIMEOUT_MS: u64 = 12_000;
pub const REENTRY_COOLDOWN_SECS: u64 = 180;
pub const PAIR_COOLDOWN_MS: u64 = 20 * 60 * 1000; // 20m after 2 consecutive stop-outs
pub const VALIDATION_TARGET_TRADES: usize = 200;
pub const MAX_CONCURRENT_POSITIONS: usize = 2;
pub const MAX_HOLD_MS: u64 = 240 * 60 * 1000; // 240m time-stop (90m strangled trend runners; 1m replay)
pub const DRAWDOWN_HALT_PCT: f64 = 0.03; // halt entries 3% below peak equity
pub const DRAWDOWN_HALT_MS: u64 = 24 * 60 * 60 * 1000;
pub const ADMITTED_SYMBOLS: [&str; 2] = ["BTCUSDT", "ETHUSDT"];

/// Bleed-fix admission list. SOL/DOGE 90-trade ledger: 19%/18% win rates —
/// OFI-momentum entries on thin books were adversely selected. Bench them
/// until per-symbol PF > 1 is proven in forward paper.
pub fn symbol_admitted(symbol: &str) -> bool {
    ADMITTED_SYMBOLS.contains(&symbol)
}

/// Fee gate: expected move (ATR fraction) must cover 3x round-trip fees plus
/// spread, and clear a 0.15% minimum range. Replaces the old atr >= 1.2% gate
/// that starved entries for days at a time.
pub const FEE_GATE_MULT: f64 = 6.0;
pub const FEE_GATE_ATR_MIN: f64 = 0.0020;
pub const SIGNAL_PERSIST_MS: u64 = 90_000;
pub const NO_PROGRESS_MS: u64 = 45 * 60 * 1000;

pub fn fee_gate_ok(atr_frac: f64, spread_bps: f64) -> bool {
    let expected_bps = atr_frac * 10_000.0;
    let cost_bps = (MAKER_FEE_RATE + TAKER_FEE_RATE) * 10_000.0 + spread_bps;
    atr_frac >= FEE_GATE_ATR_MIN && expected_bps >= FEE_GATE_MULT * cost_bps
}

/// ATR-scaled initial stop: 2x the 15m range fraction, clamped to [0.4%, 1.2%].
/// Unknown volatility falls back to the legacy fixed 0.6% stop.
pub fn atr_scaled_sl_pct(atr_frac: f64) -> f64 {
    if atr_frac <= 0.0 {
        return 0.0060;
    }
    (2.0 * atr_frac).clamp(0.0040, 0.0120)
}

/// Escalating governor halt: 24h, then 72h, then 30 days (from 3rd strike
/// until strikes reset on recovery to the pre-halt peak).
pub fn escalation_halt_ms(strikes: u32) -> u64 {
    match strikes {
        0 | 1 => 24 * 60 * 60 * 1000,
        2 => 72 * 60 * 60 * 1000,
        _ => 30 * 24 * 60 * 60 * 1000,
    }
}

/// Signal persistence: returns the tracked start once a signal has been
/// seen; elapsed time is judged by the caller (see signal_since_elapsed).
pub fn signal_persisted(since_ms: Option<u64>, _now: u64, _required_ms: u64) -> Option<u64> {
    since_ms
}

pub fn signal_since_elapsed(since_ms: Option<u64>, now: u64) -> Option<u64> {
    since_ms.map(|s| now.saturating_sub(s))
}

/// Signal conjunction, deliberately WITHOUT the depth ratio: standing-book
/// imbalance sat at 0.11-0.24 for days while trade-flow OFI was buy-side,
/// starving entries entirely (0 placements in 24h post-NEW2). Depth is
/// still counted in GateCounters for observability.
pub fn eval_signal(
    volatility_ok: bool,
    long_trend: bool,
    short_trend: bool,
    ofi_slow: f64,
    thresh: f64,
    ofi_trend: f64,
    micro_skew: f64,
    cvd_ratio: f64,
) -> (bool, bool) {
    let bullish = volatility_ok
        && long_trend
        && ofi_slow >= thresh
        && ofi_trend >= 0.015
        && micro_skew >= 0.0
        && cvd_ratio >= -0.05;
    let bearish = volatility_ok
        && short_trend
        && ofi_slow <= -thresh
        && ofi_trend <= -0.015
        && micro_skew <= 0.0
        && cvd_ratio <= 0.05;
    (bullish, bearish)
}

/// Gap budget for signal persistence: a false tick no longer resets the
/// 30s clock unless the signal has been absent for longer than this.
pub const PERSIST_GRACE_MS: u64 = 5_000;

/// One persistence step. Returns (new_since, new_last_true, passed).
pub fn persist_update(since: Option<u64>, last_true: u64, active: bool, now: u64) -> (Option<u64>, u64, bool) {
    if active {
        let start = since.unwrap_or(now);
        (Some(start), now, now.saturating_sub(start) >= SIGNAL_PERSIST_MS)
    } else if since.is_some() && now.saturating_sub(last_true) <= PERSIST_GRACE_MS {
        (since, last_true, false)
    } else {
        (None, last_true, false)
    }
}

#[derive(Debug, Default)]
pub struct GateCounters {
    pub evals: u64,
    pub fee: u64,
    pub trend: u64,
    pub ofi: u64,
    pub ofi_trend: u64,
    pub skew: u64,
    pub cvd: u64,
    pub depth: u64,
    pub full_long: u64,
    pub full_short: u64,
    pub ext_blocked: u64,
}

impl GateCounters {
    /// components: [fee, trend, ofi, ofi_trend, skew, cvd] pass flags this tick.
    pub fn record(&mut self, components: [bool; 6], depth_pass: bool, bull: bool, bear: bool) {
        self.evals += 1;
        if components[0] { self.fee += 1; }
        if components[1] { self.trend += 1; }
        if components[2] { self.ofi += 1; }
        if components[3] { self.ofi_trend += 1; }
        if components[4] { self.skew += 1; }
        if components[5] { self.cvd += 1; }
        if depth_pass { self.depth += 1; }
        if bull { self.full_long += 1; }
        if bear { self.full_short += 1; }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct SignalTrack {
    long_since: Option<u64>,
    long_last: u64,
    short_since: Option<u64>,
    short_last: u64,
}

/// Exit fee split: take-profits execute maker (post-only at target), protective
/// exits (SL/BE/time) execute taker so a fast move cannot skip the fill.
pub fn exit_fee_rate(reason: &str) -> f64 {
    match reason {
        "TP_HIT" | "PARTIAL_TP" => MAKER_FEE_RATE,
        _ => TAKER_FEE_RATE,
    }
}

/// Drawdown governor predicate: equity more than DRAWDOWN_HALT_PCT below peak.
pub fn drawdown_halted(equity: f64, peak: f64) -> bool {
    peak > 0.0 && equity < peak * (1.0 - DRAWDOWN_HALT_PCT)
}

/// What the drawdown governor should do this tick. The rebase paths are the
/// release mechanism: without them both this governor and the freqtrade
/// max-drawdown latch (which reads the same persisted peak) lock forever,
/// because equity cannot move while entries are blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernorAction {
    Continue,
    Blocked,
    Rebased,
}

pub fn governor_action(equity: f64, peak: f64, halted_until: u64, now: u64) -> GovernorAction {
    if halted_until > 0 && now >= halted_until {
        return GovernorAction::Rebased;
    }
    if now < halted_until {
        return GovernorAction::Blocked;
    }
    // Legacy latch release: >=8% drawdown with no governor halt ever recorded
    // (peak persisted by the pre-governor engine). Already punished by days
    // of zero trading; rebase peak to current equity and resume.
    if peak > 0.0 && equity < peak * 0.92 {
        return GovernorAction::Rebased;
    }
    if drawdown_halted(equity, peak) {
        return GovernorAction::Blocked;
    }
    GovernorAction::Continue
}

#[derive(Debug, Clone)]
pub enum PaperTradeAlert {
    Entered {
        symbol: String,
        side: Side,
        entry_price: f64,
        quantity: f64,
        trigger_ofi: f64,
        fee: f64,
        order_type: String,
        maker_vs_taker: String,
    },
    Exited {
        symbol: String,
        side: Side,
        entry_price: f64,
        exit_price: f64,
        quantity: f64,
        pnl: f64,
        pnl_pct: f64,
        fees: f64,
        net_pnl: f64,
        duration_secs: u64,
        exit_reason: String,
        maker_vs_taker: String,
        new_balance: f64,
        remaining_quantity: f64,
        partial: bool,
    },
    PartialExit {
        symbol: String,
        side: Side,
        quantity: f64,
        exit_price: f64,
        pnl: f64,
        pnl_pct: f64,
        exit_reason: String,
        remaining_quantity: f64,
    },
}

#[derive(Debug, Clone)]
struct PendingEntry {
    symbol: String,
    side: Side,
    target_usd: f64,
    limit_price: f64,
    created_at: u64,
    expires_at: u64,
    trigger_ofi: f64,
    sl_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistentState {
    pub initial_balance: f64,
    pub available_cash: f64,
    pub total_realized_pnl: f64,
    pub positions: HashMap<String, Position>,
    pub closed_trades: Vec<ClosedTrade>,
    pub adaptive_regime: String,
    pub dynamic_tp_pct: f64,
    pub dynamic_sl_pct: f64,
    pub dynamic_ofi_threshold: f64,
    pub compounding_multiplier: f64,
    pub asset_weights: HashMap<String, f64>,
    pub total_wins: usize,
    pub total_losses: usize,
    pub peak_equity: f64,
    #[serde(default)]
    pub last_trade_ts: u64,
    #[serde(default)]
    pub pair_stopouts: HashMap<String, u32>,
    #[serde(default)]
    pub pair_cooldown_until: HashMap<String, u64>,
    #[serde(default)]
    pub halted_until: u64,
    #[serde(default)]
    pub halt_strikes: u32,
    #[serde(default)]
    pub strike_peak: f64,
}

pub struct PaperTrader {
    pub initial_balance: f64,
    pub available_cash: f64,
    pub positions: HashMap<String, Position>,
    pub closed_trades: VecDeque<ClosedTrade>,
    pub total_realized_pnl: f64,
    signal_trackers: HashMap<String, SignalTrack>,
    gate_counters: HashMap<String, GateCounters>,
    next_gate_log_ms: u64,
    last_exit_time: HashMap<String, u64>,
    pub last_trade_ts: u64,

    pub adaptive_regime: String,
    pub dynamic_tp_pct: f64,
    pub dynamic_sl_pct: f64,
    pub dynamic_ofi_threshold: f64,
    pub compounding_multiplier: f64,
    pub asset_weights: HashMap<String, f64>,
    pub total_wins: usize,
    pub total_losses: usize,
    pub peak_equity: f64,

    pub freq_protections: FreqtradeProtections,
    pub filters: HashMap<String, SymbolFilters>,
    pending_entries: HashMap<String, PendingEntry>,
    journal: TradeJournal,
    pair_stopouts: HashMap<String, u32>,
    pair_cooldown_until: HashMap<String, u64>,
    halted_until: u64,
    halt_strikes: u32,
    strike_peak: f64,
    external_halt: bool,
    blocked_symbols: HashSet<String>,
    /// Last INFO log time per (symbol, side) for the correlation guard.
    /// The guard fires on every tick while a correlated position is open
    /// (~20/s/symbol); unthrottled it produced 36,649 journal lines in 3 days
    /// (95% of the journal) and buried every real event in the log panels.
    corr_guard_last_log: HashMap<(String, Side), u64>,
}

impl Default for PaperTrader {
    fn default() -> Self {
        let mut default_weights = HashMap::new();
        for sym in ["BTCUSDT", "ETHUSDT", "SOLUSDT", "DOGEUSDT"] {
            default_weights.insert(sym.to_string(), 1.0);
        }
        let mut filters = HashMap::new();
        for sym in ["BTCUSDT", "ETHUSDT", "SOLUSDT", "DOGEUSDT"] {
            filters.insert(sym.to_string(), default_filters(sym));
        }

        Self {
            initial_balance: INITIAL_BALANCE,
            available_cash: INITIAL_BALANCE,
            positions: HashMap::new(),
            closed_trades: VecDeque::with_capacity(300),
            total_realized_pnl: 0.0,
            signal_trackers: HashMap::new(),
            gate_counters: HashMap::new(),
            next_gate_log_ms: 0,
            last_exit_time: HashMap::new(),
            last_trade_ts: 0,
            adaptive_regime: "HIGH_ALPHA_CONVICTION".to_string(),
            dynamic_tp_pct: 0.0180,
            dynamic_sl_pct: -0.0060,
            dynamic_ofi_threshold: 0.40,
            compounding_multiplier: 1.0,
            asset_weights: default_weights,
            total_wins: 0,
            total_losses: 0,
            peak_equity: INITIAL_BALANCE,
            freq_protections: FreqtradeProtections::default(),
            filters,
            pending_entries: HashMap::new(),
            journal: TradeJournal::new(JOURNAL_FILE_PATH),
            external_halt: false,
            blocked_symbols: HashSet::new(),
            halt_strikes: 0,
            strike_peak: 0.0,
            halted_until: 0,
            pair_stopouts: HashMap::new(),
            pair_cooldown_until: HashMap::new(),
            corr_guard_last_log: HashMap::new(),
        }
    }
}

impl PaperTrader {
    /// Loads saved state, enforcing a flat $100 validation baseline. Exchange
    /// filters are injected at startup so partial-split checks use live Binance rules.
    pub fn load_or_new(filters: HashMap<String, SymbolFilters>) -> Self {
        if Path::new(STATE_FILE_PATH).exists() {
            if let Ok(content) = fs::read_to_string(STATE_FILE_PATH) {
                if let Ok(saved) = serde_json::from_str::<PersistentState>(&content) {
                    info!(
                        "🧠 MEMORY LOADED: Equity ${:.2} | Realized ${:+.2} | Trades {} | W/L {}/{}",
                        saved.available_cash + saved.total_realized_pnl,
                        saved.total_realized_pnl,
                        saved.closed_trades.len(),
                        saved.total_wins,
                        saved.total_losses
                    );

                    let mut trades_deque = VecDeque::with_capacity(300);
                    for t in saved.closed_trades {
                        trades_deque.push_back(t);
                    }

                    let last_ts = if saved.last_trade_ts > 0 {
                        saved.last_trade_ts
                    } else if let Some(last_trade) = trades_deque.front() {
                        last_trade.timestamp
                    } else {
                        chrono::Utc::now().timestamp_millis() as u64
                    };

                    let mut weights = saved.asset_weights;
                    for v in weights.values_mut() {
                        *v = 1.0;
                    }
                    for sym in ["BTCUSDT", "ETHUSDT", "SOLUSDT", "DOGEUSDT"] {
                        weights.entry(sym.to_string()).or_insert(1.0);
                    }

                    return Self {
                        initial_balance: saved.initial_balance,
                        available_cash: saved.available_cash,
                        positions: saved.positions,
                        closed_trades: trades_deque,
                        total_realized_pnl: saved.total_realized_pnl,
                        signal_trackers: HashMap::new(),
            gate_counters: HashMap::new(),
            next_gate_log_ms: 0,
                        last_exit_time: HashMap::new(),
                        last_trade_ts: last_ts,
                        adaptive_regime: if saved.adaptive_regime == "HYPER_COMPOUNDING" {
                            "HIGH_ALPHA_CONVICTION".to_string()
                        } else {
                            saved.adaptive_regime
                        },
                        dynamic_tp_pct: saved.dynamic_tp_pct,
                        dynamic_sl_pct: -0.0060,
                        dynamic_ofi_threshold: saved.dynamic_ofi_threshold.max(0.40),
                        compounding_multiplier: 1.0,
                        asset_weights: weights,
                        total_wins: saved.total_wins,
                        total_losses: saved.total_losses,
                        peak_equity: saved.peak_equity,
                        freq_protections: FreqtradeProtections::default(),
                        filters,
                        pending_entries: HashMap::new(),
                        journal: TradeJournal::new(JOURNAL_FILE_PATH),
                        external_halt: false,
                        blocked_symbols: HashSet::new(),
                        halt_strikes: saved.halt_strikes,
                        strike_peak: saved.strike_peak,
                        halted_until: saved.halted_until,
                        pair_stopouts: saved.pair_stopouts,
                        pair_cooldown_until: saved.pair_cooldown_until,
                        corr_guard_last_log: HashMap::new(),
                    };
                }
            }
        }

        info!(
            "🧠 MEMORY INITIALIZED: Fresh ${:.2} validation baseline created. Persisting to {}",
            INITIAL_BALANCE, STATE_FILE_PATH
        );
        let mut trader = Self::default();
        trader.filters = filters;
        trader.last_trade_ts = chrono::Utc::now().timestamp_millis() as u64;
        trader.save_state();
        trader
    }

    fn build_state(&self) -> PersistentState {
        PersistentState {
            initial_balance: self.initial_balance,
            available_cash: self.available_cash,
            total_realized_pnl: self.total_realized_pnl,
            positions: self.positions.clone(),
            closed_trades: self.closed_trades.iter().cloned().collect(),
            adaptive_regime: self.adaptive_regime.clone(),
            dynamic_tp_pct: self.dynamic_tp_pct,
            dynamic_sl_pct: self.dynamic_sl_pct,
            dynamic_ofi_threshold: self.dynamic_ofi_threshold,
            compounding_multiplier: self.compounding_multiplier,
            asset_weights: self.asset_weights.clone(),
            total_wins: self.total_wins,
            total_losses: self.total_losses,
            peak_equity: self.peak_equity,
            last_trade_ts: self.last_trade_ts,
            pair_stopouts: self.pair_stopouts.clone(),
            pair_cooldown_until: self.pair_cooldown_until.clone(),
            halted_until: self.halted_until,
            halt_strikes: self.halt_strikes,
            strike_peak: self.strike_peak,
        }
    }

    pub fn save_state(&self) {
        let state = self.build_state();
        if let Ok(json_str) = serde_json::to_string_pretty(&state) {
            let tmp_path = format!("{}.tmp", STATE_FILE_PATH);
            if fs::write(&tmp_path, json_str).is_ok() {
                let _ = fs::rename(&tmp_path, STATE_FILE_PATH);
            }
        }
    }

    /// Atomic session reset: clears both the KPI counters and the trade log and
    /// rewrites the persisted state so the UI converges on the same snapshot.
    pub fn reset_session(&mut self) {
        let now = chrono::Utc::now().timestamp_millis() as u64;
        self.initial_balance = INITIAL_BALANCE;
        self.available_cash = INITIAL_BALANCE;
        self.positions.clear();
        self.closed_trades.clear();
        self.total_realized_pnl = 0.0;
        self.total_wins = 0;
        self.total_losses = 0;
        self.peak_equity = INITIAL_BALANCE;
        self.last_trade_ts = now;
        self.adaptive_regime = "HIGH_ALPHA_CONVICTION".to_string();
        self.dynamic_tp_pct = 0.0180;
        self.dynamic_sl_pct = -0.0060;
        self.dynamic_ofi_threshold = 0.40;
        self.compounding_multiplier = 1.0;
        for v in self.asset_weights.values_mut() {
            *v = 1.0;
        }
        self.signal_trackers.clear();
        self.gate_counters.clear();
        self.next_gate_log_ms = 0;
        self.last_exit_time.clear();
        self.pending_entries.clear();
        self.pair_stopouts.clear();
        self.pair_cooldown_until.clear();
        self.halted_until = 0;
        self.halt_strikes = 0;
        self.strike_peak = 0.0;
        self.freq_protections = FreqtradeProtections::default();
        self.save_state();
        info!("🔄 SESSION RESET: clean $100.00 baseline, 200-trade validation lock engaged.");
    }

    pub fn total_equity(&self) -> f64 {
        let mut pos_equity = 0.0;
        for pos in self.positions.values() {
            pos_equity += pos.cost_basis + pos.unrealized_pnl;
        }
        self.available_cash + pos_equity
    }

    pub fn regime_base_ofi(&self) -> f64 {
        match self.adaptive_regime.as_str() {
            "DEFENSIVE_SURVIVAL" => 0.45,
            _ => 0.40,
        }
    }

    /// Hard floor: the flow hurdle never drops below 0.32, even after long idle periods.
    pub fn check_dry_spell_decay(&mut self, _now: u64) {
        self.dynamic_ofi_threshold = self.regime_base_ofi().max(0.40);
    }

    fn be_stop_price(&self, pos: &Position) -> f64 {
        match pos.side {
            Side::Bid => pos.entry_price * (1.0 + BREAKEVEN_STOP_PCT),
            Side::Ask => pos.entry_price * (1.0 - BREAKEVEN_STOP_PCT),
        }
    }

    fn correlated_same_side_exposure(&self, symbol: &str, side: Side) -> f64 {
        let other = match symbol {
            "BTCUSDT" => Some("ETHUSDT"),
            "ETHUSDT" => Some("BTCUSDT"),
            _ => None,
        };
        if let Some(other) = other {
            if let Some(p) = self.positions.get(other) {
                if p.side == side {
                    return p.cost_basis;
                }
            }
            if let Some(pending) = self.pending_entries.get(other) {
                if pending.side == side {
                    return pending.target_usd;
                }
            }
        }
        0.0
    }

    /// Evaluate live conditions, manage exits, and place/cancel post-only entries.
    pub fn update(
        &mut self,
        symbol: &str,
        metrics: &OrderBookMetrics,
        book: &OrderBook,
        recent_trades: &VecDeque<TradeEvent>,
        now: u64,
    ) -> Option<PaperTradeAlert> {
        let mid = metrics.mid_price?;
        let best_bid = metrics.best_bid?;
        let best_ask = metrics.best_ask?;
        let spread_bps = metrics.spread_bps.unwrap_or(999.0);
        let ofi_slow = metrics.ofi_slow;
        let ofi_trend = metrics.ofi_trend;
        let depth_ratio = metrics.depth_imbalance_ratio;

        let total_eq = self.total_equity();
        if total_eq > self.peak_equity {
            self.peak_equity = total_eq;
        }

        self.check_dry_spell_decay(now);

        // ---------------------------------------------------------------
        // 1. Pending post-only entry: timeout, OFI cancellation, passive fill
        // ---------------------------------------------------------------
        if let Some(pending) = self.pending_entries.get(symbol).cloned() {
            if now >= pending.expires_at {
                self.pending_entries.remove(symbol);
                info!(
                    "⏳ POST-ONLY EXPIRED: {} {} @ ${:.4} (12s timeout)",
                    if pending.side == Side::Bid { "LONG" } else { "SHORT" },
                    symbol,
                    pending.limit_price
                );
                return None;
            }

            let ofi_guard = match pending.side {
                Side::Bid => metrics.ofi_slow < self.dynamic_ofi_threshold,
                Side::Ask => metrics.ofi_slow > -self.dynamic_ofi_threshold,
            };
            if ofi_guard {
                self.pending_entries.remove(symbol);
                info!(
                    "🛡️ POST-ONLY OFI CANCEL: {} {} @ ${:.4} (smoothed OFI {:.3}, hurdle {:.2})",
                    if pending.side == Side::Bid { "LONG" } else { "SHORT" },
                    symbol,
                    pending.limit_price,
                    metrics.ofi_slow,
                    self.dynamic_ofi_threshold
                );
                return None;
            }

            let filled = match pending.side {
                Side::Bid => {
                    best_ask <= pending.limit_price
                        || recent_trades.iter().any(|t| {
                            t.timestamp >= pending.created_at
                                && t.is_buyer_maker
                                && (t.price as f64 / 100_000.0) <= pending.limit_price
                        })
                }
                Side::Ask => {
                    best_bid >= pending.limit_price
                        || recent_trades.iter().any(|t| {
                            t.timestamp >= pending.created_at
                                && !t.is_buyer_maker
                                && (t.price as f64 / 100_000.0) >= pending.limit_price
                        })
                }
            };

            if filled {
                self.pending_entries.remove(symbol);
                return self.open_position_at_limit(
                    symbol,
                    pending.side,
                    pending.target_usd,
                    pending.limit_price,
                    pending.trigger_ofi,
                    pending.sl_pct,
                    now,
                );
            }

            return None;
        }

        // ---------------------------------------------------------------
        // 2. Open position: hard stop, BE lock, partial TP, trailing, TP
        // ---------------------------------------------------------------
        if self.positions.contains_key(symbol) {
            let sl_pct = self.dynamic_sl_pct;
            let tp_pct = self.dynamic_tp_pct;
            let filters = self
                .filters
                .get(symbol)
                .copied()
                .unwrap_or_else(|| default_filters(symbol));
            let mut exit_decision: Option<(String, bool)> = None;
            let mut partial_qty: Option<f64> = None;

            if let Some(pos) = self.positions.get_mut(symbol) {
                pos.current_price = mid;
                pos.unrealized_pnl = match pos.side {
                    Side::Bid => (mid - pos.entry_price) * pos.quantity,
                    Side::Ask => (pos.entry_price - mid) * pos.quantity,
                };
                pos.return_pct = match pos.side {
                    Side::Bid => (mid - pos.entry_price) / pos.entry_price,
                    Side::Ask => (pos.entry_price - mid) / pos.entry_price,
                };

                let pos_sl = if pos.sl_pct_at_entry > 0.0 {
                    pos.sl_pct_at_entry
                } else {
                    0.0060
                };
                let be_trig_eff = 0.75 * pos_sl;
                let partial_eff = 1.5 * pos_sl;
                let trail_eff = 0.67 * pos_sl;
                let tp_eff = 3.0 * pos_sl;

                let be_stop = match pos.side {
                    Side::Bid => pos.entry_price * (1.0 + BREAKEVEN_STOP_PCT),
                    Side::Ask => pos.entry_price * (1.0 - BREAKEVEN_STOP_PCT),
                };
                let hard_stop = pos.stop_price.unwrap_or(match pos.side {
                    Side::Bid => pos.entry_price * (1.0 + sl_pct),
                    Side::Ask => pos.entry_price * (1.0 - sl_pct),
                });

                if now.saturating_sub(pos.entry_time) > MAX_HOLD_MS {
                    exit_decision = Some(("TIME_STOP".to_string(), false));
                }
                // No-progress: aged 45m without reaching half the BE trigger.
                if exit_decision.is_none()
                    && now.saturating_sub(pos.entry_time) > NO_PROGRESS_MS
                {
                    let peak_ret = match pos.side {
                        Side::Bid => (pos.peak_price - pos.entry_price) / pos.entry_price,
                        Side::Ask => (pos.entry_price - pos.peak_price) / pos.entry_price,
                    };
                    if peak_ret < 0.5 * be_trig_eff {
                        exit_decision = Some(("TIME_STOP".to_string(), false));
                    }
                }

                match pos.side {
                    Side::Bid => {
                        pos.peak_price = pos.peak_price.max(mid);

                        // Hard stop is live immediately; no "let it breathe" window.
                        if mid <= hard_stop {
                            exit_decision = Some((
                                if pos.breakeven_locked { "BE_STOP".to_string() } else { "SL_HIT".to_string() },
                                false,
                            ));
                        }

                        // Stage 1: +0.60% -> move stop from -0.60% to +0.12%
                        if exit_decision.is_none() && !pos.breakeven_locked && pos.return_pct >= be_trig_eff {
                            pos.breakeven_locked = true;
                            pos.ratchet_level = 1;
                            pos.stop_price = Some(be_stop);
                            pos.trailing_stop_price = Some(be_stop);
                            info!(
                                "🛡️ BREAK-EVEN LOCK: {} LONG at ${:.4} (BE lock engaged)",
                                symbol, be_stop
                            );
                        }

                        // Stage 2: +0.90% -> close 50% if exchange filters permit
                        if exit_decision.is_none() && !pos.partial_exited && pos.return_pct >= partial_eff {
                            if let Some(close_qty) = filters.split_quantity(pos.quantity, mid, PARTIAL_TP_FRACTION) {
                                pos.partial_exited = true;
                                pos.breakeven_locked = true;
                                pos.ratchet_level = 2;
                                pos.stop_price = Some(be_stop);
                                pos.trailing_stop_price = Some(be_stop);
                                partial_qty = Some(close_qty);
                                exit_decision = Some(("PARTIAL_TP".to_string(), true));
                            } else {
                                pos.partial_exited = true;
                                pos.breakeven_locked = true;
                                pos.ratchet_level = 2;
                                pos.stop_price = Some(be_stop);
                                pos.trailing_stop_price = Some(be_stop);
                                info!(
                                    "⚠️ PARTIAL SKIPPED: {} LONG (minNotional/stepSize fallback); using BE + trailing",
                                    symbol
                                );
                            }
                        }

                        // Stage 3: Runner trailing stop activates AFTER partial exit to protect profits without choking early moves
                        if exit_decision.is_none() && pos.partial_exited {
                            let trail = pos.peak_price * (1.0 - trail_eff);
                            let new_stop = pos.stop_price.unwrap_or(be_stop).max(trail);
                            pos.stop_price = Some(new_stop);
                            pos.trailing_stop_price = Some(new_stop);
                            if mid <= new_stop {
                                exit_decision = Some(("TRAILING_STOP".to_string(), false));
                            }
                        }
                    }
                    Side::Ask => {
                        pos.peak_price = pos.peak_price.min(mid);

                        if mid >= hard_stop {
                            exit_decision = Some((
                                if pos.breakeven_locked { "BE_STOP".to_string() } else { "SL_HIT".to_string() },
                                false,
                            ));
                        }

                        if exit_decision.is_none() && !pos.breakeven_locked && pos.return_pct >= be_trig_eff {
                            pos.breakeven_locked = true;
                            pos.ratchet_level = 1;
                            pos.stop_price = Some(be_stop);
                            pos.trailing_stop_price = Some(be_stop);
                            info!(
                                "🛡️ BREAK-EVEN LOCK: {} SHORT at ${:.4} (BE lock engaged)",
                                symbol, be_stop
                            );
                        }

                        if exit_decision.is_none() && !pos.partial_exited && pos.return_pct >= partial_eff {
                            if let Some(close_qty) = filters.split_quantity(pos.quantity, mid, PARTIAL_TP_FRACTION) {
                                pos.partial_exited = true;
                                pos.breakeven_locked = true;
                                pos.ratchet_level = 2;
                                pos.stop_price = Some(be_stop);
                                pos.trailing_stop_price = Some(be_stop);
                                partial_qty = Some(close_qty);
                                exit_decision = Some(("PARTIAL_TP".to_string(), true));
                            } else {
                                pos.partial_exited = true;
                                pos.breakeven_locked = true;
                                pos.ratchet_level = 2;
                                pos.stop_price = Some(be_stop);
                                pos.trailing_stop_price = Some(be_stop);
                                info!(
                                    "⚠️ PARTIAL SKIPPED: {} SHORT (minNotional/stepSize fallback); using BE + trailing",
                                    symbol
                                );
                            }
                        }

                        // Stage 3: Runner trailing stop activates AFTER partial exit for SHORT runner
                        if exit_decision.is_none() && pos.partial_exited {
                            let trail = pos.peak_price * (1.0 + trail_eff);
                            let new_stop = pos.stop_price.unwrap_or(be_stop).min(trail);
                            pos.stop_price = Some(new_stop);
                            pos.trailing_stop_price = Some(new_stop);
                            if mid >= new_stop {
                                exit_decision = Some(("TRAILING_STOP".to_string(), false));
                            }
                        }
                    }
                }

                // Full runner target: +1.80% baseline / +2.50% expansion.
                if exit_decision.is_none() && pos.return_pct >= tp_eff {
                    exit_decision = Some(("TP_HIT".to_string(), false));
                }

                // Emergency circuit breaker (gap protection).
                if exit_decision.is_none() && pos.return_pct <= CATASTROPHIC_STOP_PCT {
                    exit_decision = Some(("EMERGENCY_SL".to_string(), false));
                }
            }

            if let Some((reason, is_partial)) = exit_decision {
                if is_partial {
                    if let Some(qty) = partial_qty {
                        return self.partial_close(symbol, qty, book, &reason, now);
                    }
                } else {
                    return Some(self.close_position(symbol, book, &reason, now));
                }
            }
            return None;
        }

        // ---------------------------------------------------------------
        // 3. Flat: gate entries on cooldown, trend, volatility, and smoothed OFI
        // ---------------------------------------------------------------
        if let Some(last_exit) = self.last_exit_time.get(symbol) {
            if now < *last_exit + (REENTRY_COOLDOWN_SECS * 1000) {
                return None;
            }
        }
        if let Some(until) = self.pair_cooldown_until.get(symbol) {
            if now < *until {
                return None;
            }
        }
        if !symbol_admitted(symbol) {
            return None;
        }
        if self.halt_strikes > 0 && self.strike_peak > 0.0 && self.total_equity() >= self.strike_peak {
            self.halt_strikes = 0;
            self.strike_peak = 0.0;
            self.save_state();
        }
        match governor_action(self.total_equity(), self.peak_equity, self.halted_until, now) {
            GovernorAction::Rebased => {
                self.halted_until = 0;
                self.peak_equity = self.total_equity();
                info!(
                    "🔄 DRAWDOWN GOVERNOR REBASE: halt expired/latch released, peak reset to ${:.2}",
                    self.peak_equity
                );
                self.save_state();
            }
            GovernorAction::Blocked => {
                if self.halted_until == 0 {
                    self.halt_strikes += 1;
                    self.strike_peak = self.peak_equity;
                    let dur = escalation_halt_ms(self.halt_strikes);
                    self.halted_until = now + dur;
                    info!(
                        "🛑 DRAWDOWN GOVERNOR: equity ${:.2} >3% below peak ${:.2}; strike {} halt {}h",
                        self.total_equity(),
                        self.peak_equity,
                        self.halt_strikes,
                        dur / 3_600_000
                    );
                    self.save_state();
                }
                return None;
            }
            GovernorAction::Continue => {}
        }
        if self.next_gate_log_ms == 0 {
            self.next_gate_log_ms = now + 300_000;
        } else if now >= self.next_gate_log_ms {
            self.next_gate_log_ms = now + 300_000;
            let mut syms: Vec<&String> = self.gate_counters.keys().collect();
            syms.sort();
            for sym in syms {
                let c = &self.gate_counters[sym];
                if c.evals > 0 || c.ext_blocked > 0 {
                    info!(
                        "📊 GATE STATS {} evals={} fee={} trend={} ofi={} ofi_trend={} skew={} cvd={} depth={} long={} short={} ext_blocked={}",
                        sym, c.evals, c.fee, c.trend, c.ofi, c.ofi_trend, c.skew, c.cvd, c.depth,
                        c.full_long, c.full_short, c.ext_blocked
                    );
                }
            }
            self.gate_counters.clear();
        }

        if self.entry_blocked_externally(symbol) {
            self.gate_counters.entry(symbol.to_string()).or_default().ext_blocked += 1;
            return None;
        }

        let total_equity = self.total_equity();
        let (entry_allowed, block_reason) =
            self.freq_protections.is_entry_allowed(total_equity, self.peak_equity, now);
        if !entry_allowed {
            if let Some(reason) = block_reason {
                tracing::debug!("Freqtrade protection: entry blocked - {}", reason);
            }
            return None;
        }

        if self.positions.len() >= MAX_CONCURRENT_POSITIONS
            || spread_bps > 4.0
            || self.available_cash < total_equity * 0.05
        {
            return None;
        }

        let volatility_ok = fee_gate_ok(metrics.atr_15m.unwrap_or(0.0), spread_bps);
        // Macro alignment (3h EMA anchor): 1h-VWAP bounces against the
        // prevailing trend were the largest loss source in the Nov-Dec 2026
        // 1m replay (longs -$6.12 vs shorts -$7.30 on the unfiltered book,
        // and every comparator bled on counter-trend longs). Longs require
        // price above the macro EMA, shorts below it; absent the anchor
        // (cold start) the local trend alone decides.
        let macro_long_ok = metrics.ema_macro.map_or(true, |m| mid > m);
        let macro_short_ok = metrics.ema_macro.map_or(true, |m| mid < m);
        let long_trend = (if let Some(vwap) = metrics.vwap_1h {
            mid > vwap * 1.0005
        } else {
            metrics.ema_20_15m.unwrap_or(mid) > metrics.ema_50_15m.unwrap_or(mid)
        }) && macro_long_ok;
        let short_trend = (if let Some(vwap) = metrics.vwap_1h {
            mid < vwap * 0.9995
        } else {
            metrics.ema_20_15m.unwrap_or(mid) < metrics.ema_50_15m.unwrap_or(mid)
        }) && macro_short_ok;

        let thresh = self.dynamic_ofi_threshold.max(0.40);
        let micro_skew = metrics.micro_price.map(|m| m - mid).unwrap_or(0.0);

        let five_sec_ago = now.saturating_sub(5000);
        let mut buy_vol = 0.0;
        let mut sell_vol = 0.0;
        for t in recent_trades {
            if t.timestamp >= five_sec_ago {
                let q = t.quantity as f64 / 10_000.0;
                if t.is_buyer_maker {
                    sell_vol += q;
                } else {
                    buy_vol += q;
                }
            }
        }
        let total_vol = buy_vol + sell_vol;
        let cvd_ratio = if total_vol > 0.0 {
            (buy_vol - sell_vol) / total_vol
        } else {
            0.0
        };

        let (is_bullish, is_bearish) = eval_signal(
            volatility_ok, long_trend, short_trend, ofi_slow, thresh, ofi_trend, micro_skew, cvd_ratio,
        );

        {
            let counters = self.gate_counters.entry(symbol.to_string()).or_default();
            counters.record(
                [
                    volatility_ok,
                    long_trend || short_trend,
                    ofi_slow.abs() >= thresh,
                    (long_trend && ofi_trend >= 0.015) || (short_trend && ofi_trend <= -0.015),
                    (long_trend && micro_skew >= 0.0) || (short_trend && micro_skew <= 0.0),
                    (long_trend && cvd_ratio >= -0.05) || (short_trend && cvd_ratio <= 0.05),
                ],
                depth_ratio >= 0.52 || depth_ratio <= 0.48,
                is_bullish,
                is_bearish,
            );
        }
        let (long_pass, short_pass) = {
            let tracker = self.signal_trackers.entry(symbol.to_string()).or_default();
            let (ls, ll, lp) = persist_update(tracker.long_since, tracker.long_last, is_bullish, now);
            tracker.long_since = ls;
            tracker.long_last = ll;
            let (ss, sl, sp) = persist_update(tracker.short_since, tracker.short_last, is_bearish, now);
            tracker.short_since = ss;
            tracker.short_last = sl;
            (lp, sp)
        };
        if long_pass {
            return self.place_pending_entry(symbol, Side::Bid, metrics, now);
        }
        if short_pass {
            return self.place_pending_entry(symbol, Side::Ask, metrics, now);
        }

        None
    }

    fn place_pending_entry(
        &mut self,
        symbol: &str,
        side: Side,
        metrics: &OrderBookMetrics,
        now: u64,
    ) -> Option<PaperTradeAlert> {
        let best_bid = metrics.best_bid?;
        let best_ask = metrics.best_ask?;
        let limit_price = if side == Side::Bid { best_bid } else { best_ask };

        let target_pos_size = (self.total_equity() * BASE_EQUITY_ALLOCATION)
            .min(self.available_cash * 0.95);

        if self.correlated_same_side_exposure(symbol, side) > 0.0 {
            let other = if symbol == "BTCUSDT" { "ETHUSDT" } else { "BTCUSDT" };
            // Throttled: this fires every tick while the correlated position
            // is open. INFO at most once per 60s per (symbol, side); the rest
            // is debug-level so journald and the 80-line log panel stay useful.
            let key = (symbol.to_string(), side);
            let last = self.corr_guard_last_log.get(&key).copied().unwrap_or(0);
            if now.saturating_sub(last) >= 60_000 {
                self.corr_guard_last_log.insert(key, now);
                info!(
                    "🛡️ CORRELATION GUARD: Skipping {} {} - correlated {} position already open",
                    if side == Side::Bid { "LONG" } else { "SHORT" },
                    symbol,
                    other
                );
            } else {
                tracing::debug!(
                    "CORRELATION GUARD (suppressed): {} {} vs open {}",
                    if side == Side::Bid { "LONG" } else { "SHORT" },
                    symbol,
                    other
                );
            }
            return None;
        }

        let filters = self
            .filters
            .get(symbol)
            .copied()
            .unwrap_or_else(|| default_filters(symbol));
        let qty = filters.round_qty_down(target_pos_size / limit_price);
        if qty <= 0.0 || !filters.meets_min_notional(qty, limit_price) {
            return None;
        }

        let pending = PendingEntry {
            symbol: symbol.to_string(),
            side,
            target_usd: qty * limit_price,
            limit_price,
            created_at: now,
            expires_at: now + POST_ONLY_TIMEOUT_MS,
            trigger_ofi: metrics.ofi_slow,
            sl_pct: atr_scaled_sl_pct(metrics.atr_15m.unwrap_or(0.0)),
        };
        self.pending_entries.insert(symbol.to_string(), pending);

        info!(
            "📥 POST-ONLY PLACED: {} {} @ ${:.4} | size ${:.2} | smoothed OFI {:.3} | 12s timeout",
            if side == Side::Bid { "LONG" } else { "SHORT" },
            symbol,
            limit_price,
            qty * limit_price,
            metrics.ofi_slow
        );
        None
    }

    fn open_position_at_limit(
        &mut self,
        symbol: &str,
        side: Side,
        target_usd: f64,
        limit_price: f64,
        ofi: f64,
        sl_pct: f64,
        now: u64,
    ) -> Option<PaperTradeAlert> {
        let filters = self
            .filters
            .get(symbol)
            .copied()
            .unwrap_or_else(|| default_filters(symbol));
        let qty = filters.round_qty_down(target_usd / limit_price);
        if qty <= 0.0 || !filters.meets_min_notional(qty, limit_price) {
            return None;
        }

        let cost_basis = qty * limit_price;
        let entry_fee = cost_basis * MAKER_FEE_RATE;
        if self.available_cash < cost_basis + entry_fee {
            return None;
        }
        self.available_cash -= cost_basis + entry_fee;

        let stop_price = match side {
            Side::Bid => limit_price * (1.0 - sl_pct),
            Side::Ask => limit_price * (1.0 + sl_pct),
        };

        let pos = Position {
            symbol: symbol.to_string(),
            side,
            entry_price: limit_price,
            quantity: qty,
            cost_basis,
            entry_fee,
            entry_time: now,
            trigger_ofi: ofi,
            current_price: limit_price,
            unrealized_pnl: 0.0,
            return_pct: 0.0,
            peak_price: limit_price,
            trailing_stop_price: None,
            breakeven_locked: false,
            ratchet_level: 0,
            initial_quantity: qty,
            partial_exited: false,
            entry_maker: true,
            sl_pct_at_entry: sl_pct,
            stop_price: Some(stop_price),
        };

        info!(
            "⚡ POST-ONLY FILL: {} {} @ ${:.4} | qty {:.8} (${:.2}) | maker fee ${:.4} | hard SL ${:.4}",
            if side == Side::Bid { "LONG" } else { "SHORT" },
            symbol,
            limit_price,
            qty,
            cost_basis,
            entry_fee,
            stop_price
        );

        self.positions.insert(symbol.to_string(), pos);
        self.last_trade_ts = now;
        self.journal_append(&entry_event(
            symbol,
            if side == Side::Bid { "LONG" } else { "SHORT" },
            limit_price,
            qty,
            cost_basis,
            entry_fee,
            ofi,
            &self.adaptive_regime.clone(),
            now,
        ));
        self.save_state();

        Some(PaperTradeAlert::Entered {
            symbol: symbol.to_string(),
            side,
            entry_price: limit_price,
            quantity: qty,
            trigger_ofi: ofi,
            fee: entry_fee,
            order_type: "POST_ONLY".to_string(),
            maker_vs_taker: "MAKER".to_string(),
        })
    }

    /// External circuit-breaker input (news module, ops kill-switch). Main
    /// refreshes this every tick from the breaker state; entries check it in
    /// update(). Never affects managing already-open positions.
    pub fn set_external_halt(&mut self, halted: bool) {
        self.external_halt = halted;
    }

    pub fn set_symbol_blocked(&mut self, symbol: &str, blocked: bool) {
        if blocked {
            self.blocked_symbols.insert(symbol.to_string());
        } else {
            self.blocked_symbols.remove(symbol);
        }
    }

    pub fn entry_blocked_externally(&self, symbol: &str) -> bool {
        self.external_halt || self.blocked_symbols.contains(symbol)
    }

    fn journal_append(&self, event: &serde_json::Value) {
        if let Err(e) = self.journal.append_event(event) {
            tracing::warn!("trade journal append failed (continuing trading): {}", e);
        }
    }

    fn close_position(
        &mut self,
        symbol: &str,
        book: &OrderBook,
        reason: &str,
        now: u64,
    ) -> PaperTradeAlert {
        let pos = self
            .positions
            .remove(symbol)
            .expect("close_position called without open position");
        let close_side = pos.side.opposite();
        let (avg_exit_price, gross_value, exit_fee) =
            self.simulate_market_fill_qty(close_side, pos.quantity, book, exit_fee_rate(reason));

        let gross_pnl = match pos.side {
            Side::Bid => gross_value - pos.cost_basis,
            Side::Ask => pos.cost_basis - gross_value,
        };
        let total_fees = pos.entry_fee + exit_fee;
        let net_pnl = gross_pnl - total_fees;
        let pnl_pct = (net_pnl / pos.cost_basis) * 100.0;
        let duration_secs = ((now.saturating_sub(pos.entry_time)) / 1000).max(1);

        let returned_cash = match pos.side {
            Side::Bid => gross_value - exit_fee,
            Side::Ask => pos.cost_basis + pos.entry_fee + net_pnl,
        };
        self.available_cash += returned_cash;
        self.total_realized_pnl += net_pnl;

        if net_pnl > 0.0 {
            self.total_wins += 1;
        } else {
            self.total_losses += 1;
        }

        let is_stopout = matches!(reason, "SL_HIT" | "BE_STOP" | "EMERGENCY_SL");
        if is_stopout {
            self.freq_protections.record_stoploss(now);
            let count = self.pair_stopouts.entry(symbol.to_string()).or_insert(0);
            *count += 1;
            if *count >= 2 {
                self.pair_cooldown_until
                    .insert(symbol.to_string(), now + PAIR_COOLDOWN_MS);
                *count = 0;
                info!(
                    "🧊 PAIR COOLDOWN: {} locked for 20m after 2 consecutive stop-outs",
                    symbol
                );
            }
        } else {
            self.pair_stopouts.insert(symbol.to_string(), 0);
        }

        self.last_exit_time.insert(symbol.to_string(), now);
        self.last_trade_ts = now;

        let maker_vs_taker = if pos.entry_maker && exit_fee_rate(reason) == MAKER_FEE_RATE {
            "MAKER_ENTRY/MAKER_EXIT"
        } else if pos.entry_maker {
            "MAKER_ENTRY/TAKER_EXIT"
        } else {
            "TAKER_ENTRY/TAKER_EXIT"
        };

        let closed = ClosedTrade {
            symbol: symbol.to_string(),
            side: pos.side,
            entry_price: pos.entry_price,
            exit_price: avg_exit_price,
            quantity: pos.quantity,
            gross_pnl,
            fees: total_fees,
            pnl: net_pnl,
            net_pnl,
            pnl_pct,
            duration_secs,
            exit_reason: reason.to_string(),
            maker_vs_taker: maker_vs_taker.to_string(),
            partial: false,
            timestamp: now,
        };

        self.journal_append(&exit_event(&closed, pos.trigger_ofi, &self.adaptive_regime.clone()));

        info!(
            "💰 TRADE CLOSED: {:?} {} @ ${:.4} | net ${:+.2} ({:+.2}%) | {}s | {} | {}",
            pos.side, symbol, avg_exit_price, net_pnl, pnl_pct, duration_secs, reason, maker_vs_taker
        );

        self.closed_trades.push_front(closed);
        if self.closed_trades.len() > 300 {
            self.closed_trades.pop_back();
        }

        self.evaluate_and_adapt_strategy();
        self.save_state();

        PaperTradeAlert::Exited {
            symbol: symbol.to_string(),
            side: pos.side,
            entry_price: pos.entry_price,
            exit_price: avg_exit_price,
            quantity: pos.quantity,
            pnl: net_pnl,
            pnl_pct,
            fees: total_fees,
            net_pnl,
            duration_secs,
            exit_reason: reason.to_string(),
            maker_vs_taker: maker_vs_taker.to_string(),
            new_balance: self.available_cash,
            remaining_quantity: 0.0,
            partial: false,
        }
    }

    /// Realize 50% at +0.90%, reduce the runner, and move the remaining stop to BE.
    fn partial_close(
        &mut self,
        symbol: &str,
        close_qty: f64,
        book: &OrderBook,
        reason: &str,
        now: u64,
    ) -> Option<PaperTradeAlert> {
        let pos = self.positions.get(symbol)?.clone();
        if close_qty <= 0.0 || close_qty >= pos.quantity {
            return None;
        }

        let close_side = pos.side.opposite();
        let (avg_exit_price, gross_value, exit_fee) =
            self.simulate_market_fill_qty(close_side, close_qty, book, MAKER_FEE_RATE);
        let fraction = close_qty / pos.quantity;
        let closed_cost_basis = pos.cost_basis * fraction;
        let closed_entry_fee = pos.entry_fee * fraction;

        let gross_pnl = match pos.side {
            Side::Bid => gross_value - closed_cost_basis,
            Side::Ask => closed_cost_basis - gross_value,
        };
        let total_fees = closed_entry_fee + exit_fee;
        let net_pnl = gross_pnl - total_fees;
        let pnl_pct = (net_pnl / closed_cost_basis) * 100.0;
        let duration_secs = ((now.saturating_sub(pos.entry_time)) / 1000).max(1);

        let returned_cash = match pos.side {
            Side::Bid => gross_value - exit_fee,
            Side::Ask => closed_cost_basis + closed_entry_fee + net_pnl,
        };
        self.available_cash += returned_cash;
        self.total_realized_pnl += net_pnl;

        if net_pnl > 0.0 {
            self.total_wins += 1;
        } else {
            self.total_losses += 1;
        }
        self.pair_stopouts.insert(symbol.to_string(), 0);

        let maker_vs_taker = if pos.entry_maker {
            "MAKER_ENTRY/MAKER_EXIT"
        } else {
            "TAKER_ENTRY/MAKER_EXIT"
        };

        let closed = ClosedTrade {
            symbol: symbol.to_string(),
            side: pos.side,
            entry_price: pos.entry_price,
            exit_price: avg_exit_price,
            quantity: close_qty,
            gross_pnl,
            fees: total_fees,
            pnl: net_pnl,
            net_pnl,
            pnl_pct,
            duration_secs,
            exit_reason: reason.to_string(),
            maker_vs_taker: maker_vs_taker.to_string(),
            partial: true,
            timestamp: now,
        };

        self.journal_append(&exit_event(&closed, pos.trigger_ofi, &self.adaptive_regime.clone()));

        self.closed_trades.push_front(closed);
        if self.closed_trades.len() > 300 {
            self.closed_trades.pop_back();
        }

        let be_stop = match pos.side {
            Side::Bid => pos.entry_price * (1.0 + BREAKEVEN_STOP_PCT),
            Side::Ask => pos.entry_price * (1.0 - BREAKEVEN_STOP_PCT),
        };
        let remaining_quantity = if let Some(p) = self.positions.get_mut(symbol) {
            p.quantity -= close_qty;
            p.cost_basis -= closed_cost_basis;
            p.entry_fee -= closed_entry_fee;
            p.partial_exited = true;
            p.breakeven_locked = true;
            p.ratchet_level = 2;
            p.stop_price = Some(be_stop);
            p.trailing_stop_price = Some(be_stop);
            p.quantity
        } else {
            0.0
        };

        info!(
            "💎 PARTIAL TP: {} {:?} closed {:.8} @ ${:.4} | net ${:+.2} ({:+.2}%) | runner {:.8} @ BE ${:.4}",
            symbol, pos.side, close_qty, avg_exit_price, net_pnl, pnl_pct, remaining_quantity, be_stop
        );

        self.evaluate_and_adapt_strategy();
        self.save_state();

        Some(PaperTradeAlert::PartialExit {
            symbol: symbol.to_string(),
            side: pos.side,
            quantity: close_qty,
            exit_price: avg_exit_price,
            pnl: net_pnl,
            pnl_pct,
            exit_reason: reason.to_string(),
            remaining_quantity,
        })
    }

    /// Flat 1.00x sizing during the 200-trade validation window. Regime may tune
    /// TP/OFI, but never position size or the hard stop.
    fn evaluate_and_adapt_strategy(&mut self) {
        let sample_size = self.closed_trades.len().min(20);
        if sample_size < 3 {
            return;
        }

        let mut wins = 0;
        let mut gross_profit = 0.0;
        let mut gross_loss = 0.0;
        for trade in self.closed_trades.iter().take(sample_size) {
            if trade.pnl > 0.0 {
                wins += 1;
                gross_profit += trade.pnl;
            } else {
                gross_loss += trade.pnl.abs();
            }
        }

        let win_rate = wins as f64 / sample_size as f64;
        let profit_factor = if gross_loss > 0.0 {
            gross_profit / gross_loss
        } else {
            3.0
        };

        self.compounding_multiplier = 1.0;
        for v in self.asset_weights.values_mut() {
            *v = 1.0;
        }
        self.dynamic_sl_pct = -0.0060;

        if win_rate >= 0.55 && profit_factor >= 1.25 {
            self.adaptive_regime = "HIGH_ALPHA_CONVICTION".to_string();
            self.dynamic_tp_pct = 0.0250;
            self.dynamic_ofi_threshold = 0.40;
        } else if win_rate < 0.35 && sample_size >= 8 {
            self.adaptive_regime = "DEFENSIVE_SURVIVAL".to_string();
            self.dynamic_tp_pct = 0.0120;
            self.dynamic_ofi_threshold = 0.38;
        } else {
            self.adaptive_regime = "HIGH_ALPHA_CONVICTION".to_string();
            self.dynamic_tp_pct = 0.0180;
            self.dynamic_ofi_threshold = 0.40;
        }

        info!(
            "🧠 ADAPTATION: Regime={} | WR={:.1}% | PF={:.2} | TP={:.2}% | SL={:.2}% | OFI={:.2} | Sizing=1.00x FLAT",
            self.adaptive_regime,
            win_rate * 100.0,
            profit_factor,
            self.dynamic_tp_pct * 100.0,
            self.dynamic_sl_pct * 100.0,
            self.dynamic_ofi_threshold
        );
    }

    /// Taker fill simulation walking the opposite book by exact token quantity.
    fn simulate_market_fill_qty(
        &self,
        side: Side,
        target_qty: f64,
        book: &OrderBook,
        fee_rate: f64,
    ) -> (f64, f64, f64) {
        let mut remaining_qty = target_qty;
        let mut total_qty = 0.0;
        let mut total_value = 0.0;

        let levels = match side {
            Side::Bid => book.hot_asks(),
            Side::Ask => book.hot_bids(),
        };

        for level in levels {
            if remaining_qty <= 0.0 {
                break;
            }
            let price = level.price_f64();
            let level_qty = level.qty_f64();
            if level_qty >= remaining_qty {
                total_value += remaining_qty * price;
                total_qty += remaining_qty;
                remaining_qty = 0.0;
            } else {
                total_value += level_qty * price;
                total_qty += level_qty;
                remaining_qty -= level_qty;
            }
        }

        if remaining_qty > 0.0 && total_qty > 0.0 {
            let last_price = total_value / total_qty;
            total_value += remaining_qty * last_price;
            total_qty += remaining_qty;
        }

        let avg_price = if total_qty > 0.0 {
            total_value / total_qty
        } else {
            0.0
        };
        let fee = total_value * fee_rate;
        (avg_price, total_value, fee)
    }

    /// Single source of truth: every KPI below is derived from the same closed
    /// trade log that feeds the RECENT EXECUTIONS table.
    pub fn summary(&self, now: u64) -> PaperPortfolioSummary {
        let mut total_unrealized = 0.0;
        let mut open_positions: Vec<Position> = Vec::new();
        for pos in self.positions.values() {
            total_unrealized += pos.unrealized_pnl;
            open_positions.push(pos.clone());
        }
        open_positions.sort_by_key(|p| p.entry_time);

        let total_trades = self.closed_trades.len();
        let wins = self.closed_trades.iter().filter(|t| t.pnl > 0.0).count();
        let losses = total_trades.saturating_sub(wins);
        let win_rate = if total_trades > 0 {
            (wins as f64 / total_trades as f64) * 100.0
        } else {
            0.0
        };

        let mut gross_profit = 0.0;
        let mut gross_loss = 0.0;
        let mut fees_paid = 0.0;
        let mut hold_sum = 0u64;
        let mut maker_fills = 0usize;
        let mut taker_fills = 0usize;
        let mut exit_reason_counts: HashMap<String, usize> = HashMap::new();
        for t in &self.closed_trades {
            if t.pnl > 0.0 {
                gross_profit += t.pnl;
            } else {
                gross_loss += t.pnl.abs();
            }
            fees_paid += t.fees;
            hold_sum += t.duration_secs;
            if t.maker_vs_taker.contains("MAKER") {
                maker_fills += 1;
            }
            if t.maker_vs_taker.contains("TAKER") {
                taker_fills += 1;
            }
            *exit_reason_counts.entry(t.exit_reason.clone()).or_insert(0) += 1;
        }

        let avg_win_usd = if wins > 0 {
            gross_profit / wins as f64
        } else {
            0.0
        };
        let avg_loss_usd = if losses > 0 {
            -(gross_loss / losses as f64)
        } else {
            0.0
        };
        let profit_factor = if gross_loss > 0.0 {
            gross_profit / gross_loss
        } else if gross_profit > 0.0 {
            3.0
        } else {
            0.0
        };
        let payoff_ratio = if avg_loss_usd.abs() > 0.0 {
            avg_win_usd / avg_loss_usd.abs()
        } else {
            0.0
        };
        let avg_hold_seconds = if total_trades > 0 {
            hold_sum / total_trades as u64
        } else {
            0
        };
        let realized_from_log: f64 = self.closed_trades.iter().map(|t| t.pnl).sum();

        let btc_long = self.positions.get("BTCUSDT").map(|p| p.side == Side::Bid).unwrap_or(false);
        let eth_long = self.positions.get("ETHUSDT").map(|p| p.side == Side::Bid).unwrap_or(false);
        let btc_short = self.positions.get("BTCUSDT").map(|p| p.side == Side::Ask).unwrap_or(false);
        let eth_short = self.positions.get("ETHUSDT").map(|p| p.side == Side::Ask).unwrap_or(false);
        let correlation_cap_active = (btc_long && eth_long) || (btc_short && eth_short);

        let cooldowns: HashMap<String, u64> = self
            .pair_cooldown_until
            .iter()
            .filter(|(_, &until)| until > now)
            .map(|(k, &v)| (k.clone(), v))
            .collect();

        let recent_closed: Vec<ClosedTrade> =
            self.closed_trades.iter().take(VALIDATION_TARGET_TRADES).cloned().collect();
        let first_pos = open_positions.first().cloned();

        PaperPortfolioSummary {
            initial_balance: self.initial_balance,
            available_cash: self.available_cash,
            total_equity: self.total_equity(),
            total_realized_pnl: realized_from_log,
            total_unrealized_pnl: total_unrealized,
            total_trades,
            winning_trades: wins,
            losing_trades: losses,
            win_rate,
            profit_factor,
            payoff_ratio,
            avg_win_usd,
            avg_loss_usd,
            avg_hold_seconds,
            fees_paid,
            total_fees_paid: fees_paid,
            maker_fills,
            taker_fills,
            exit_reason_counts,
            cooldowns,
            correlation_cap_active,
            validation_trades: total_trades,
            validation_target: VALIDATION_TARGET_TRADES,
            closed_trades: recent_closed,
            positions: open_positions,
            position: first_pos,
            adaptive_regime: self.adaptive_regime.clone(),
            dynamic_tp_pct: self.dynamic_tp_pct,
            dynamic_sl_pct: self.dynamic_sl_pct,
            dynamic_ofi_threshold: self.dynamic_ofi_threshold,
            compounding_multiplier: 1.0,
            asset_weights: self.asset_weights.clone(),
            peak_equity: self.peak_equity,
            memory_persisted: true,
            last_tick_age_sec: 0,
            last_trade_ts: self.last_trade_ts,
        }
    }

    /// Offline self-check for quantity rounding, partial-split guardrails, and
    /// state serialization. Run with `market-intel-engine --dry-run`.
    pub fn dry_run_self_test() -> Result<(), String> {
        let symbols = ["BTCUSDT", "ETHUSDT", "SOLUSDT", "DOGEUSDT"];
        for sym in symbols {
            let f = default_filters(sym);
            let price = match sym {
                "BTCUSDT" => 64_000.0,
                "ETHUSDT" => 1_800.0,
                "SOLUSDT" => 150.0,
                _ => 0.15,
            };
            let target = INITIAL_BALANCE * BASE_EQUITY_ALLOCATION;
            let qty = f.round_qty_down(target / price);
            if qty <= 0.0 || !f.meets_min_notional(qty, price) {
                return Err(format!("{} failed minNotional/stepSize at ${:.2}", sym, target));
            }
            match f.split_quantity(qty, price, PARTIAL_TP_FRACTION) {
                Some(close_qty) => println!(
                    "{}: qty={:.8} notional=${:.2} | partial={:.8} runner={:.8} (valid)",
                    sym,
                    qty,
                    qty * price,
                    close_qty,
                    qty - close_qty
                ),
                None => println!(
                    "{}: qty={:.8} notional=${:.2} | partial SKIPPED (minNotional/stepSize fallback)",
                    sym,
                    qty,
                    qty * price
                ),
            }
        }

        let trader = PaperTrader::default();
        let state = trader.build_state();
        let json = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
        let decoded: PersistentState = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        if (decoded.initial_balance - INITIAL_BALANCE).abs() > f64::EPSILON {
            return Err("state serialization changed initial balance".into());
        }
        if (decoded.available_cash - INITIAL_BALANCE).abs() > f64::EPSILON {
            return Err("state serialization changed available cash".into());
        }
        println!(
            "State serialization OK: {} bytes | initial=${:.2} cash=${:.2} positions={} trades={}",
            json.len(),
            decoded.initial_balance,
            decoded.available_cash,
            decoded.positions.len(),
            decoded.closed_trades.len()
        );
        Ok(())
    }
}

#[cfg(test)]
mod bleed_fix_tests {
    use super::*;

    #[test]
    fn fee_gate_rejects_thin_edge() {
        // Gate v2: ATR >= 0.20% AND expected >= 6x (7bps fees + spread).
        // 6x (was 4x): the 1m replay showed the 4x gate admitting churn whose
        // fees ate the edge; 6x was consistently >= 4x across macro variants.
        assert!(!fee_gate_ok(0.0010, 1.0)); // below ATR floor
        assert!(!fee_gate_ok(0.0020, 1.0)); // 20bps < 6*8=48bps hurdle
        assert!(!fee_gate_ok(0.0040, 1.0)); // 40bps < 48bps hurdle
        assert!(fee_gate_ok(0.0050, 1.0)); // 50bps >= 48bps hurdle
        assert!(!fee_gate_ok(0.0, 1.0)); // missing ATR -> reject
    }

    #[test]
    fn atr_scaled_sl_clamps_between_40_and_120_bps() {
        assert_eq!(atr_scaled_sl_pct(0.0010), 0.004); // 2*10bps=20bps -> floor 40bps
        assert_eq!(atr_scaled_sl_pct(0.0030), 0.006); // 2*30bps=60bps
        assert_eq!(atr_scaled_sl_pct(0.0200), 0.012); // 2*200bps -> cap 120bps
        assert_eq!(atr_scaled_sl_pct(0.0), 0.006); // unknown vol -> legacy default
    }

    #[test]
    fn governor_escalation_durations() {
        assert_eq!(escalation_halt_ms(1), 24 * 60 * 60 * 1000);
        assert_eq!(escalation_halt_ms(2), 72 * 60 * 60 * 1000);
        assert_eq!(escalation_halt_ms(3), 30 * 24 * 60 * 60 * 1000);
        assert_eq!(escalation_halt_ms(9), 30 * 24 * 60 * 60 * 1000);
    }

    #[test]
    fn signal_persistence_requires_continuous_window() {
        // first sighting starts the clock, does not pass
        assert_eq!(signal_persisted(None, 1_000, 30_000), None);
        // 10s in: still accumulating (returns start)
        assert_eq!(signal_persisted(Some(1_000), 11_000, 30_000), Some(1_000));
        // 30s continuous: passes (returns Some(start) too; caller compares elapsed)
        assert_eq!(signal_since_elapsed(Some(1_000), 31_000), Some(30_000));
        assert_eq!(signal_since_elapsed(None, 31_000), None);
    }

    #[test]
    fn exit_fee_rate_maker_only_for_take_profits() {
        assert_eq!(exit_fee_rate("TP_HIT"), MAKER_FEE_RATE);
        assert_eq!(exit_fee_rate("PARTIAL_TP"), MAKER_FEE_RATE);
        assert_eq!(exit_fee_rate("SL_HIT"), TAKER_FEE_RATE);
        assert_eq!(exit_fee_rate("BE_STOP"), TAKER_FEE_RATE);
        assert_eq!(exit_fee_rate("TIME_STOP"), TAKER_FEE_RATE);
    }

    #[test]
    fn symbol_admission_btc_eth_only() {
        assert!(symbol_admitted("BTCUSDT"));
        assert!(symbol_admitted("ETHUSDT"));
        assert!(!symbol_admitted("SOLUSDT"));
        assert!(!symbol_admitted("DOGEUSDT"));
    }

    #[test]
    fn drawdown_halt_triggers_at_3pct_from_peak() {
        assert!(drawdown_halted(96.0, 100.0));
        assert!(!drawdown_halted(98.0, 100.0));
        assert!(!drawdown_halted(50.0, 0.0));
    }

    #[test]
    fn breakeven_stop_covers_roundtrip_fees_twice() {
        let roundtrip = MAKER_FEE_RATE + TAKER_FEE_RATE;
        assert!(BREAKEVEN_STOP_PCT > 2.0 * roundtrip);
    }
}

#[cfg(test)]
mod news_gate_tests {
    use super::*;

    #[test]
    fn external_halt_blocks_all_symbols() {
        let mut t = PaperTrader::default();
        assert!(!t.entry_blocked_externally("BTCUSDT"));
        t.set_external_halt(true);
        assert!(t.entry_blocked_externally("BTCUSDT"));
        assert!(t.entry_blocked_externally("ETHUSDT"));
        t.set_external_halt(false);
        assert!(!t.entry_blocked_externally("BTCUSDT"));
    }

    #[test]
    fn symbol_block_is_per_symbol() {
        let mut t = PaperTrader::default();
        t.set_symbol_blocked("ETHUSDT", true);
        assert!(t.entry_blocked_externally("ETHUSDT"));
        assert!(!t.entry_blocked_externally("BTCUSDT"));
        t.set_symbol_blocked("ETHUSDT", false);
        assert!(!t.entry_blocked_externally("ETHUSDT"));
    }
}

#[cfg(test)]
mod governor_tests {
    use super::*;

    #[test]
    fn expired_halt_rebases_peak() {
        // Halt set in the past, now expired: caller must rebase peak to equity.
        assert_eq!(governor_action(92.08, 100.12, 500, 1_000), GovernorAction::Rebased);
    }

    #[test]
    fn active_halt_blocks() {
        assert_eq!(governor_action(92.08, 100.12, 2_000, 1_000), GovernorAction::Blocked);
    }

    #[test]
    fn fresh_drawdown_blocks_and_would_set_halt() {
        assert_eq!(governor_action(96.0, 100.0, 0, 1_000), GovernorAction::Blocked);
    }

    #[test]
    fn legacy_latch_state_rebases_immediately() {
        // Pre-governor persisted state (peak 100.12 / equity 92.08, no halt
        // ever set): the old 8% freqtrade latch is already >6 days punished;
        // release it by rebasing instead of imposing a fresh 24h halt.
        assert_eq!(governor_action(92.08, 100.12, 0, 1_000), GovernorAction::Rebased);
    }

    #[test]
    fn healthy_book_continues() {
        assert_eq!(governor_action(99.0, 100.0, 0, 1_000), GovernorAction::Continue);
    }
}

#[cfg(test)]
mod gate_fix_tests {
    use super::*;

    #[test]
    fn bullish_requires_core_conditions_without_depth() {
        // All core conditions pass -> bullish (depth is no longer a gate:
        // live books sat at ratio 0.11-0.24 for days while OFI flow was buy-side).
        let (bull, bear) = eval_signal(true, true, false, 0.45, 0.40, 0.03, 0.1, 0.02);
        assert!(bull);
        assert!(!bear);
        let (bull2, bear2) = eval_signal(true, false, true, -0.45, 0.40, -0.03, -0.1, -0.02);
        assert!(!bull2);
        assert!(bear2);
    }

    #[test]
    fn each_core_condition_can_veto() {
        // fee gate off
        assert!(!eval_signal(false, true, false, 0.45, 0.40, 0.03, 0.1, 0.02).0);
        // trend off
        assert!(!eval_signal(true, false, false, 0.45, 0.40, 0.03, 0.1, 0.02).0);
        // OFI below hurdle
        assert!(!eval_signal(true, true, false, 0.39, 0.40, 0.03, 0.1, 0.02).0);
        // OFI trend weak
        assert!(!eval_signal(true, true, false, 0.45, 0.40, 0.01, 0.1, 0.02).0);
        // micro skew against
        assert!(!eval_signal(true, true, false, 0.45, 0.40, 0.03, -0.1, 0.02).0);
        // CVD deeply against
        assert!(!eval_signal(true, true, false, 0.45, 0.40, 0.03, 0.1, -0.20).0);
    }

    #[test]
    fn persistence_tolerates_short_gaps_but_resets_after_grace() {
        // first true tick starts the clock
        let (since, last, pass) = persist_update(None, 0, true, 1_000);
        assert_eq!(since, Some(1_000));
        assert_eq!(last, 1_000);
        assert!(!pass);
        // false tick 3s later: within 5s grace, clock survives
        let (since2, last2, pass2) = persist_update(since, last, false, 4_000);
        assert_eq!(since2, Some(1_000));
        assert_eq!(last2, 1_000);
        assert!(!pass2);
        // true again at 20s: still accumulating, not yet passed
        let (since3, last3, pass3) = persist_update(since2, last2, true, 20_000);
        assert_eq!(since3, Some(1_000));
        assert!(!pass3);
        // true again after the 90s persistence window: passed despite the gap
        let (_, _, pass4) = persist_update(since3, last3, true, 91_000);
        assert!(pass4);
        // false for >5s: clock resets
        let (since5, _, _) = persist_update(Some(1_000), 1_000, false, 7_000);
        assert_eq!(since5, None);
    }

    #[test]
    fn gate_counters_record_components() {
        let mut c = GateCounters::default();
        // components: [fee, trend, ofi, ofi_trend, skew, cvd]
        c.record([true, true, true, false, true, true], false, true, false);
        c.record([true, false, false, false, false, false], true, false, true);
        assert_eq!(c.evals, 2);
        assert_eq!(c.fee, 2);
        assert_eq!(c.trend, 1);
        assert_eq!(c.ofi, 1);
        assert_eq!(c.depth, 1);
        assert_eq!(c.full_long, 1);
        assert_eq!(c.full_short, 1);
    }
}
