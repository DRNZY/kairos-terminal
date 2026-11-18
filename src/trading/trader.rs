use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::engine::metrics::OrderBookMetrics;
use crate::engine::orderbook::OrderBook;
use crate::engine::types::{Side, TradeEvent};
use super::types::{ClosedTrade, PaperPortfolioSummary, Position};
use super::freqtrade::{FreqtradeProtections, FreqtradeRoiTable, FreqtradeTrailingStop};

pub const STATE_FILE_PATH: &str = "data/portfolio_state.json";
pub const INITIAL_BALANCE: f64 = 100.0;
pub const MAKER_FEE_RATE: f64 = 0.00015; // 0.015% Maker rate (Limit Post-Only entry and non-emergency TP exits)
pub const TAKER_FEE_RATE: f64 = 0.00060; // 0.060% Taker rate (Emergency / Dynamic SL market orders)
pub const BLENDED_FEE_RATE: f64 = 0.00025; // 0.025% baseline blended rate
pub const BASE_EQUITY_ALLOCATION: f64 = 0.25; // 25% of total equity per position (max 3 concurrent = 75% deployed)
pub const MIN_HOLD_DURATION_SECS: u64 = 20; // 20-second holding buffer
pub const REENTRY_COOLDOWN_SECS: u64 = 45; // 45-second re-entry cooldown per asset to eliminate revenge churn
pub const CATASTROPHIC_STOP_PCT: f64 = -0.0150; // -1.50% hard emergency circuit breaker
pub const MIN_PROFIT_FLOOR_NET_PCT: f64 = 0.0045; // +0.45% minimum net edge required for any non-catastrophic exit

#[derive(Debug, Clone)]
pub enum PaperTradeAlert {
    Entered {
        symbol: String,
        side: Side,
        entry_price: f64,
        quantity: f64,
        trigger_ofi: f64,
        fee: f64,
    },
    Exited {
        symbol: String,
        side: Side,
        entry_price: f64,
        exit_price: f64,
        quantity: f64,
        pnl: f64,
        pnl_pct: f64,
        duration_secs: u64,
        exit_reason: String,
        new_balance: f64,
    },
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
}

pub struct PaperTrader {
    pub initial_balance: f64,
    pub available_cash: f64,
    pub positions: HashMap<String, Position>,
    pub closed_trades: VecDeque<ClosedTrade>,
    pub total_realized_pnl: f64,
    signal_trackers: HashMap<String, (u32, u32)>, // (consecutive_long, consecutive_short)
    last_exit_time: HashMap<String, u64>, // Symbol -> last exit timestamp (ms)

    // True Self-Improvement & Learning Parameters
    pub adaptive_regime: String,
    pub dynamic_tp_pct: f64,
    pub dynamic_sl_pct: f64,
    pub dynamic_ofi_threshold: f64,
    pub compounding_multiplier: f64,
    pub asset_weights: HashMap<String, f64>, // Self-improving per-asset allocation weights
    pub total_wins: usize,
    pub total_losses: usize,
    pub peak_equity: f64,

    // Freqtrade Core Trading Algorithms
    pub freq_roi: FreqtradeRoiTable,
    pub freq_trailing: FreqtradeTrailingStop,
    pub freq_protections: FreqtradeProtections,
}

impl Default for PaperTrader {
    fn default() -> Self {
        let mut default_weights = HashMap::new();
        default_weights.insert("BTCUSDT".to_string(), 1.0);
        default_weights.insert("ETHUSDT".to_string(), 1.0);
        default_weights.insert("SOLUSDT".to_string(), 1.0);
        default_weights.insert("DOGEUSDT".to_string(), 1.0);

        Self {
            initial_balance: INITIAL_BALANCE,
            available_cash: INITIAL_BALANCE,
            positions: HashMap::new(),
            closed_trades: VecDeque::with_capacity(300),
            total_realized_pnl: 0.0,
            signal_trackers: HashMap::new(),
            last_exit_time: HashMap::new(),
            adaptive_regime: "HIGH_ALPHA_CONVICTION".to_string(),
            dynamic_tp_pct: 0.0180,          // +1.80% dynamic TP target
            dynamic_sl_pct: -0.0065,         // -0.65% stop loss
            dynamic_ofi_threshold: 0.08,     // 0.08 active order flow momentum trigger
            compounding_multiplier: 1.00,    // 1.00x baseline flat sizing (locked)
            asset_weights: default_weights,
            total_wins: 0,
            total_losses: 0,
            peak_equity: INITIAL_BALANCE,
            freq_roi: FreqtradeRoiTable::default(),
            freq_trailing: FreqtradeTrailingStop::default(),
            freq_protections: FreqtradeProtections::default(),
        }
    }
}

impl PaperTrader {
    /// Loads saved portfolio and reinforcement learning state from disk, or initializes fresh if none exists.
    pub fn load_or_new() -> Self {
        if Path::new(STATE_FILE_PATH).exists() {
            if let Ok(content) = fs::read_to_string(STATE_FILE_PATH) {
                if let Ok(saved) = serde_json::from_str::<PersistentState>(&content) {
                    info!(
                        "🧠 MEMORY LOADED: Restored portfolio from disk! Equity: ${:.2} | Realized PnL: ${:+.2} | Closed Trades: {} | Wins: {}/{}",
                        saved.available_cash + saved.total_realized_pnl,
                        saved.total_realized_pnl,
                        saved.closed_trades.len(),
                        saved.total_wins,
                        saved.total_wins + saved.total_losses
                    );

                    let mut trades_deque = VecDeque::with_capacity(300);
                    for t in saved.closed_trades {
                        trades_deque.push_back(t);
                    }

                    return Self {
                        initial_balance: saved.initial_balance,
                        available_cash: saved.available_cash,
                        positions: saved.positions,
                        closed_trades: trades_deque,
                        total_realized_pnl: saved.total_realized_pnl,
                        signal_trackers: HashMap::new(),
                        last_exit_time: HashMap::new(),
                        adaptive_regime: saved.adaptive_regime,
                        dynamic_tp_pct: saved.dynamic_tp_pct,
                        dynamic_sl_pct: saved.dynamic_sl_pct,
                        dynamic_ofi_threshold: if saved.dynamic_ofi_threshold > 0.15 { 0.08 } else { saved.dynamic_ofi_threshold },
                        compounding_multiplier: 1.00, // Enforce 1.00x flat sizing
                        asset_weights: saved.asset_weights,
                        total_wins: saved.total_wins,
                        total_losses: saved.total_losses,
                        peak_equity: saved.peak_equity,
                        freq_roi: FreqtradeRoiTable::default(),
                        freq_trailing: FreqtradeTrailingStop::default(),
                        freq_protections: FreqtradeProtections::default(),
                    };
                }
            }
        }

        info!("🧠 MEMORY INITIALIZED: Fresh $100.00 baseline created. Persisting to {}", STATE_FILE_PATH);
        let trader = Self::default();
        trader.save_state();
        trader
    }

    /// Resets the persistent portfolio state and reinitializes with a clean $100.00 balance.
    pub fn reset_state() -> Self {
        if Path::new(STATE_FILE_PATH).exists() {
            let _ = fs::remove_file(STATE_FILE_PATH);
        }
        info!("🔄 MEMORY RESET: Removed old portfolio state file and initialized clean $100.00 baseline");
        let trader = Self::default();
        trader.save_state();
        trader
    }

    /// Persists the current portfolio state, trades, and learned weights to disk atomically.
    pub fn save_state(&self) {
        let state = PersistentState {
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
        };

        if let Ok(json_str) = serde_json::to_string_pretty(&state) {
            let tmp_path = format!("{}.tmp", STATE_FILE_PATH);
            if fs::write(&tmp_path, json_str).is_ok() {
                let _ = fs::rename(&tmp_path, STATE_FILE_PATH);
            }
        }
    }

    /// Calculate total mark-to-market equity.
    pub fn total_equity(&self) -> f64 {
        let mut pos_equity = 0.0;
        for pos in self.positions.values() {
            pos_equity += pos.cost_basis + pos.unrealized_pnl;
        }
        self.available_cash + pos_equity
    }

    /// Evaluates live market conditions for a given symbol and executes paper orders.
    pub fn update(
        &mut self,
        symbol: &str,
        metrics: &OrderBookMetrics,
        book: &OrderBook,
        recent_trades: &VecDeque<TradeEvent>,
        now: u64,
    ) -> Option<PaperTradeAlert> {
        let mid = metrics.mid_price?;
        let spread_bps = metrics.spread_bps.unwrap_or(999.0);
        let ofi = metrics.ofi_normalized;
        let _ofi_trend = metrics.ofi_trend;
        let _depth_ratio = metrics.depth_imbalance_ratio;

        let total_eq = self.total_equity();
        if total_eq > self.peak_equity {
            self.peak_equity = total_eq;
        }

        // 1. If currently in a position for this symbol: update watermark, evaluate multi-tier ratchet, check exits
        if let Some(pos) = self.positions.get_mut(symbol) {
            pos.current_price = mid;

            let pnl_raw = match pos.side {
                Side::Bid => (mid - pos.entry_price) * pos.quantity,
                Side::Ask => (pos.entry_price - mid) * pos.quantity,
            };
            pos.unrealized_pnl = pnl_raw;
            pos.return_pct = match pos.side {
                Side::Bid => (mid - pos.entry_price) / pos.entry_price,
                Side::Ask => (pos.entry_price - mid) / pos.entry_price,
            };

            let hold_secs = ((now.saturating_sub(pos.entry_time)) / 1000).max(1);

            let mut exit_reason = None;

            match pos.side {
                Side::Bid => {
                    pos.peak_price = pos.peak_price.max(mid);

                    // Multi-tier Aggressive Profit Ratchet:
                    // Tier 1: Arm at +0.75% profit, lock guaranteed +0.45% net floor
                    if pos.return_pct >= 0.0075 && pos.ratchet_level < 1 {
                        pos.ratchet_level = 1;
                        pos.breakeven_locked = true;
                        pos.trailing_stop_price = Some(pos.entry_price * 1.0045);
                        info!("🎯 RATCHET T1: Locked profit on {} LONG at ${:.4} (+0.45% net floor locked)", symbol, pos.trailing_stop_price.unwrap());
                    }
                    // Tier 2: At +1.20% profit, ratchet stop to +0.80%
                    if pos.return_pct >= 0.0120 && pos.ratchet_level < 2 {
                        pos.ratchet_level = 2;
                        pos.trailing_stop_price = Some(pos.entry_price * 1.0080);
                        info!("🚀 RATCHET T2: Raised stop on {} LONG to ${:.4} (+0.80% locked)", symbol, pos.trailing_stop_price.unwrap());
                    }
                    // Tier 3: At +1.80% profit, ratchet stop to +1.30%
                    if pos.return_pct >= 0.0180 && pos.ratchet_level < 3 {
                        pos.ratchet_level = 3;
                        pos.trailing_stop_price = Some(pos.entry_price * 1.0130);
                        info!("💎 RATCHET T3: Raised stop on {} LONG to ${:.4} (+1.30% locked)", symbol, pos.trailing_stop_price.unwrap());
                    }
                    // Tier 4: At +2.50% profit, ratchet stop to +1.90%
                    if pos.return_pct >= 0.0250 && pos.ratchet_level < 4 {
                        pos.ratchet_level = 4;
                        pos.trailing_stop_price = Some(pos.entry_price * 1.0190);
                        info!("🔥 RATCHET T4: Raised stop on {} LONG to ${:.4} (+1.90% locked)", symbol, pos.trailing_stop_price.unwrap());
                    }

                    // Dynamic Trailing: Once armed, trail 0.60% behind peak price, bounded below by +0.45% floor
                    if pos.breakeven_locked {
                        let floor_price = pos.entry_price * 1.0045;
                        let trail_price = (pos.peak_price * (1.0 - 0.0060)).max(floor_price);
                        pos.trailing_stop_price = Some(pos.trailing_stop_price.map_or(trail_price, |c| c.max(trail_price)));

                        if let Some(stop_price) = pos.trailing_stop_price {
                            if mid <= stop_price {
                                exit_reason = Some(format!("Trailing Profit Ratchet Hit (+{:.2}%)", pos.return_pct * 100.0));
                            }
                        }
                    }

                    // Freqtrade Minimal ROI Table (Time-Decayed Profit Ladder)
                    if exit_reason.is_none() {
                        if let Some(_) = self.freq_roi.check_exit(hold_secs, pos.return_pct) {
                            exit_reason = Some(format!("Freqtrade ROI Ladder Hit (+{:.2}%)", pos.return_pct * 100.0));
                        }
                    }

                    // Freqtrade Trailing Stop Loss Engine
                    if exit_reason.is_none() {
                        let (new_stop, triggered) = self.freq_trailing.evaluate_long(pos.entry_price, pos.peak_price, mid, pos.trailing_stop_price);
                        pos.trailing_stop_price = new_stop;
                        if triggered {
                            exit_reason = Some(format!("Freqtrade Trailing Stop Hit (+{:.2}%)", pos.return_pct * 100.0));
                        }
                    }

                    // Dynamic Take Profit Target (Big Win)
                    if exit_reason.is_none() && pos.return_pct >= self.dynamic_tp_pct {
                        exit_reason = Some(format!("Dynamic TP Target (+{:.2}%)", pos.return_pct * 100.0));
                    }

                    // Emergency Catastrophic Stop Loss
                    if exit_reason.is_none() && pos.return_pct <= CATASTROPHIC_STOP_PCT {
                        exit_reason = Some(format!("Emergency Stop Loss ({:.2}%)", pos.return_pct * 100.0));
                    }

                    // Dynamic Stop Loss (only after holding buffer to let trade breathe)
                    if exit_reason.is_none() && hold_secs >= MIN_HOLD_DURATION_SECS && !pos.breakeven_locked {
                        if pos.return_pct <= self.dynamic_sl_pct {
                            exit_reason = Some(format!("Dynamic SL Cut ({:.2}%)", pos.return_pct * 100.0));
                        }
                    }
                }
                Side::Ask => {
                    pos.peak_price = pos.peak_price.min(mid);

                    // Multi-tier Aggressive Profit Ratchet
                    if pos.return_pct >= 0.0075 && pos.ratchet_level < 1 {
                        pos.ratchet_level = 1;
                        pos.breakeven_locked = true;
                        pos.trailing_stop_price = Some(pos.entry_price * (1.0 - 0.0045));
                        info!("🎯 RATCHET T1: Locked profit on {} SHORT at ${:.4} (+0.45% net floor locked)", symbol, pos.trailing_stop_price.unwrap());
                    }
                    if pos.return_pct >= 0.0120 && pos.ratchet_level < 2 {
                        pos.ratchet_level = 2;
                        pos.trailing_stop_price = Some(pos.entry_price * (1.0 - 0.0080));
                        info!("🚀 RATCHET T2: Lowered stop on {} SHORT to ${:.4} (+0.80% locked)", symbol, pos.trailing_stop_price.unwrap());
                    }
                    if pos.return_pct >= 0.0180 && pos.ratchet_level < 3 {
                        pos.ratchet_level = 3;
                        pos.trailing_stop_price = Some(pos.entry_price * (1.0 - 0.0130));
                        info!("💎 RATCHET T3: Lowered stop on {} SHORT to ${:.4} (+1.30% locked)", symbol, pos.trailing_stop_price.unwrap());
                    }
                    if pos.return_pct >= 0.0250 && pos.ratchet_level < 4 {
                        pos.ratchet_level = 4;
                        pos.trailing_stop_price = Some(pos.entry_price * (1.0 - 0.0190));
                        info!("🔥 RATCHET T4: Lowered stop on {} SHORT to ${:.4} (+1.90% locked)", symbol, pos.trailing_stop_price.unwrap());
                    }

                    if pos.breakeven_locked {
                        let floor_price = pos.entry_price * (1.0 - 0.0045);
                        let trail_price = (pos.peak_price * (1.0 + 0.0060)).min(floor_price);
                        pos.trailing_stop_price = Some(pos.trailing_stop_price.map_or(trail_price, |c| c.min(trail_price)));

                        if let Some(stop_price) = pos.trailing_stop_price {
                            if mid >= stop_price {
                                exit_reason = Some(format!("Trailing Profit Ratchet Hit (+{:.2}%)", pos.return_pct * 100.0));
                            }
                        }
                    }

                    // Freqtrade Minimal ROI Table (Time-Decayed Profit Ladder)
                    if exit_reason.is_none() {
                        if let Some(_) = self.freq_roi.check_exit(hold_secs, pos.return_pct) {
                            exit_reason = Some(format!("Freqtrade ROI Ladder Hit (+{:.2}%)", pos.return_pct * 100.0));
                        }
                    }

                    // Freqtrade Trailing Stop Loss Engine
                    if exit_reason.is_none() {
                        let (new_stop, triggered) = self.freq_trailing.evaluate_short(pos.entry_price, pos.peak_price, mid, pos.trailing_stop_price);
                        pos.trailing_stop_price = new_stop;
                        if triggered {
                            exit_reason = Some(format!("Freqtrade Trailing Stop Hit (+{:.2}%)", pos.return_pct * 100.0));
                        }
                    }

                    if exit_reason.is_none() && pos.return_pct >= self.dynamic_tp_pct {
                        exit_reason = Some(format!("Dynamic TP Target (+{:.2}%)", pos.return_pct * 100.0));
                    }

                    if exit_reason.is_none() && pos.return_pct <= CATASTROPHIC_STOP_PCT {
                        exit_reason = Some(format!("Emergency Stop Loss ({:.2}%)", pos.return_pct * 100.0));
                    }

                    if exit_reason.is_none() && hold_secs >= MIN_HOLD_DURATION_SECS && !pos.breakeven_locked {
                        if pos.return_pct <= self.dynamic_sl_pct {
                            exit_reason = Some(format!("Dynamic SL Cut ({:.2}%)", pos.return_pct * 100.0));
                        }
                    }
                }
            }

            if let Some(reason) = exit_reason {
                let is_stoploss = reason.starts_with("Emergency Stop") || reason.starts_with("Dynamic SL");
                if is_stoploss || pos.return_pct >= MIN_PROFIT_FLOOR_NET_PCT {
                    return Some(self.close_position(symbol, book, reason, now));
                } else {
                    tracing::debug!("Suppressed sub-edge exit ({}) for {} at return_pct={:.4}", reason, symbol, pos.return_pct);
                }
            }

            return None;
        }

        // 2. If flat on this symbol: evaluate high-conviction aggressive momentum entries
        // Enforce re-entry cooldown per symbol
        if let Some(last_exit) = self.last_exit_time.get(symbol) {
            if now < *last_exit + (REENTRY_COOLDOWN_SECS * 1000) {
                return None;
            }
        }

        let total_equity = self.total_equity();

        // Freqtrade Protections: StoplossGuard & MaxDrawdown check
        let (entry_allowed, block_reason) = self.freq_protections.is_entry_allowed(total_equity, self.peak_equity, now);
        if !entry_allowed {
            if let Some(reason) = block_reason {
                tracing::debug!("Freqtrade protection: entry blocked - {}", reason);
            }
            return None;
        }

        // Self-improving asset weight factor (e.g. 1.2x for winning assets, 0.6x for losing assets)
        let asset_weight = self.asset_weights.get(symbol).copied().unwrap_or(1.0);
        let target_pos_size = (total_equity * BASE_EQUITY_ALLOCATION * self.compounding_multiplier * asset_weight)
            .min(self.available_cash * 0.95);

        // Maximum 3 concurrent active positions (~75% equity utilization)
        if self.positions.len() < 3 && spread_bps <= 4.0 && self.available_cash >= 5.0 && target_pos_size >= 5.0 {
            // Compute short-horizon trade flow CVD (5 seconds)
            let five_sec_ago = now.saturating_sub(5000);
            let mut buy_vol = 0.0;
            let mut sell_vol = 0.0;
            for t in recent_trades {
                if t.timestamp >= five_sec_ago {
                    let q = (t.quantity as f64) / 10000.0;
                    if t.is_buyer_maker {
                        sell_vol += q;
                    } else {
                        buy_vol += q;
                    }
                }
            }
            let total_vol = buy_vol + sell_vol;
            let cvd_ratio = if total_vol > 0.0 { (buy_vol - sell_vol) / total_vol } else { 0.0 };

            let tracker = self.signal_trackers.entry(symbol.to_string()).or_insert((0, 0));
            let thresh = self.dynamic_ofi_threshold;
            let micro_skew = metrics.micro_price.map(|m| m - mid).unwrap_or(0.0);

            // Responsive Order Flow Momentum Trigger:
            // Long: OFI >= threshold and (micro_skew positive OR positive CVD flow)
            // Short: OFI <= -threshold and (micro_skew negative OR negative CVD flow)
            let is_bullish = ofi >= thresh && (micro_skew >= 0.0 || cvd_ratio > 0.0);
            let is_bearish = ofi <= -thresh && (micro_skew <= 0.0 || cvd_ratio < 0.0);

            if is_bullish {
                tracker.0 += 1;
                tracker.1 = 0;
                if tracker.0 >= 2 {
                    tracker.0 = 0;
                    return Some(self.open_position(symbol, Side::Bid, target_pos_size, book, ofi, now));
                }
            } else if is_bearish {
                tracker.1 += 1;
                tracker.0 = 0;
                if tracker.1 >= 2 {
                    tracker.1 = 0;
                    return Some(self.open_position(symbol, Side::Ask, target_pos_size, book, ofi, now));
                }
            } else {
                if tracker.0 > 0 { tracker.0 -= 1; }
                if tracker.1 > 0 { tracker.1 -= 1; }
            }
        }

        None
    }

    /// Open a new position as Post-Only Limit (MAKER) order.
    fn open_position(
        &mut self,
        symbol: &str,
        side: Side,
        target_usd: f64,
        book: &OrderBook,
        ofi: f64,
        now: u64,
    ) -> PaperTradeAlert {
        let (avg_fill_price, qty, cost_basis, _) = self.simulate_market_fill_usd(side, target_usd, book);
        // Modeled as Post-Only Limit (MAKER) order at 0.015% fee
        let entry_fee = cost_basis * MAKER_FEE_RATE;

        self.available_cash -= cost_basis + entry_fee;

        let pos = Position {
            symbol: symbol.to_string(),
            side,
            entry_price: avg_fill_price,
            quantity: qty,
            cost_basis,
            entry_fee,
            entry_time: now,
            trigger_ofi: ofi,
            current_price: avg_fill_price,
            unrealized_pnl: 0.0,
            return_pct: 0.0,
            peak_price: avg_fill_price,
            trailing_stop_price: None,
            breakeven_locked: false,
            ratchet_level: 0,
            order_type: "MAKER".to_string(),
        };

        info!(
            "⚡ AGGRESSIVE ENTRY: Opened {:?} on {} [MAKER] | Entry: ${:.4} | Size: {:.4} (${:.2}) | Fee: ${:.2} (0.015%) | Cash Remaining: ${:.2}",
            side, symbol, avg_fill_price, qty, cost_basis, entry_fee, self.available_cash
        );

        self.positions.insert(symbol.to_string(), pos);

        // Persist updated state to disk immediately
        self.save_state();

        PaperTradeAlert::Entered {
            symbol: symbol.to_string(),
            side,
            entry_price: avg_fill_price,
            quantity: qty,
            trigger_ofi: ofi,
            fee: entry_fee,
        }
    }

    /// Close current position walking opposite orderbook depth by exact quantity held.
    fn close_position(
        &mut self,
        symbol: &str,
        book: &OrderBook,
        reason: String,
        now: u64,
    ) -> PaperTradeAlert {
        let pos = self.positions.remove(symbol).expect("close_position called without open position");
        let close_side = pos.side.opposite();

        let is_taker_exit = reason.starts_with("Emergency Stop") || reason.starts_with("Dynamic SL");
        let exit_fee_rate = if is_taker_exit { TAKER_FEE_RATE } else { MAKER_FEE_RATE };
        let maker_vs_taker = if is_taker_exit { "MAKER/TAKER".to_string() } else { "MAKER/MAKER".to_string() };

        let (avg_exit_price, gross_value, _) = self.simulate_market_fill_qty(close_side, pos.quantity, book);
        let exit_fee = gross_value * exit_fee_rate;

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
            Side::Ask => pos.cost_basis + net_pnl,
        };
        self.available_cash += returned_cash;
        self.total_realized_pnl += net_pnl;

        if net_pnl > 0.0 {
            self.total_wins += 1;
        } else {
            self.total_losses += 1;
            self.freq_protections.record_stoploss(now);
        }

        self.last_exit_time.insert(symbol.to_string(), now);

        // TRUE SELF-IMPROVEMENT: Reinforce asset weight only on decisive directional outcomes (> 0.20% move)
        let weight = self.asset_weights.entry(symbol.to_string()).or_insert(1.0);
        if net_pnl.abs() >= pos.cost_basis * 0.0020 {
            if net_pnl > 0.0 {
                *weight = (*weight * 1.10).min(1.80); // Reward winning asset with up to 1.80x capital weight
                info!("🧠 REINFORCEMENT LEARNING: {} won! Boosted asset capital weight to {:.2}x", symbol, *weight);
            } else {
                *weight = (*weight * 0.90).max(0.60); // Moderate demotion to 0.60x minimum to preserve capital without crippling
                info!("🧠 REINFORCEMENT LEARNING: {} lost. Adjusted asset capital weight to {:.2}x", symbol, *weight);
            }
        }

        let closed = ClosedTrade {
            symbol: symbol.to_string(),
            side: pos.side,
            entry_price: pos.entry_price,
            exit_price: avg_exit_price,
            quantity: pos.quantity,
            gross_pnl,
            fees: total_fees,
            pnl: net_pnl,
            pnl_pct,
            duration_secs,
            exit_reason: reason.clone(),
            timestamp: now,
            maker_vs_taker: maker_vs_taker.clone(),
        };

        info!(
            "💰 TRADE CLOSED: {:?} on {} [{}] | Exit: ${:.4} | Net PnL: ${:+.2} ({:+.2}%) | Gross: ${:+.2} | Fees: ${:.3} | Duration: {}s | Reason: {}",
            pos.side, symbol, maker_vs_taker, avg_exit_price, net_pnl, pnl_pct, gross_pnl, total_fees, duration_secs, reason
        );

        self.closed_trades.push_front(closed);
        if self.closed_trades.len() > 300 {
            self.closed_trades.pop_back();
        }

        // Trigger adaptive self-improvement tuning
        self.evaluate_and_adapt_strategy();

        // Persist state to disk
        self.save_state();

        PaperTradeAlert::Exited {
            symbol: symbol.to_string(),
            side: pos.side,
            entry_price: pos.entry_price,
            exit_price: avg_exit_price,
            quantity: pos.quantity,
            pnl: net_pnl,
            pnl_pct,
            duration_secs,
            exit_reason: reason,
            new_balance: self.available_cash,
        }
    }

    /// Evaluates rolling performance across recent trades and tunes engine parameters.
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

        // Flat sizing locked to 1.00x during validation to prevent streak compounding asymmetry
        self.compounding_multiplier = 1.00;

        if win_rate >= 0.55 && profit_factor >= 1.25 {
            // High Momentum Expansion: Let runners fly to +2.50%
            self.adaptive_regime = "HYPER_COMPOUNDING".to_string();
            self.dynamic_tp_pct = 0.0250;         // Target +2.50% massive win
            self.dynamic_sl_pct = -0.0085;        // Give trade room to run
            self.dynamic_ofi_threshold = 0.28;    // Aggressive entry
        } else if win_rate < 0.35 && sample_size >= 8 {
            // Defensive Chop Mode
            self.adaptive_regime = "DEFENSIVE_SURVIVAL".to_string();
            self.dynamic_tp_pct = 0.0120;         // Target +1.20%
            self.dynamic_sl_pct = -0.0065;        // Tighter stop
            self.dynamic_ofi_threshold = 0.38;    // Require higher conviction
        } else {
            // High Alpha Baseline
            self.adaptive_regime = "HIGH_ALPHA_CONVICTION".to_string();
            self.dynamic_tp_pct = 0.0180;         // +1.80% target
            self.dynamic_sl_pct = -0.0075;        // -0.75% stop
            self.dynamic_ofi_threshold = 0.32;
        }

        info!(
            "🧠 ADAPTATION: Regime={} | WinRate={:.1}% | ProfitFactor={:.2} | TP={:.2}% | SL={:.2}% | Compounding={:.2}x",
            self.adaptive_regime, win_rate * 100.0, profit_factor, self.dynamic_tp_pct * 100.0, self.dynamic_sl_pct * 100.0, self.compounding_multiplier
        );
    }

    /// Fill simulation walking orderbook depth by target USD.
    fn simulate_market_fill_usd(&self, side: Side, target_usd: f64, book: &OrderBook) -> (f64, f64, f64, f64) {
        let mut remaining_usd = target_usd;
        let mut total_qty = 0.0;
        let mut total_cost = 0.0;

        let levels = match side {
            Side::Bid => book.hot_asks(),
            Side::Ask => book.hot_bids(),
        };

        for level in levels {
            if remaining_usd <= 0.0 {
                break;
            }

            let price = level.price_f64();
            let level_qty = level.qty_f64();
            let level_value = price * level_qty;

            if level_value >= remaining_usd {
                let fill_qty = remaining_usd / price;
                total_qty += fill_qty;
                total_cost += remaining_usd;
                remaining_usd = 0.0;
            } else {
                total_qty += level_qty;
                total_cost += level_value;
                remaining_usd -= level_value;
            }
        }

        if remaining_usd > 0.0 && total_qty > 0.0 {
            let last_price = total_cost / total_qty;
            let fill_qty = remaining_usd / last_price;
            total_qty += fill_qty;
            total_cost += remaining_usd;
        }

        let avg_price = if total_qty > 0.0 {
            total_cost / total_qty
        } else {
            0.0
        };

        let fee = total_cost * BLENDED_FEE_RATE;
        (avg_price, total_qty, total_cost, fee)
    }

    /// Fill simulation walking orderbook depth by exact target token quantity.
    fn simulate_market_fill_qty(&self, side: Side, target_qty: f64, book: &OrderBook) -> (f64, f64, f64) {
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

        let fee = total_value * BLENDED_FEE_RATE;
        (avg_price, total_value, fee)
    }

    /// Extract summary for web and telegram telemetry.
    pub fn summary(&self) -> PaperPortfolioSummary {
        let mut total_unrealized = 0.0;
        let mut open_positions = Vec::new();

        for pos in self.positions.values() {
            total_unrealized += pos.unrealized_pnl;
            open_positions.push(pos.clone());
        }

        let total_equity = self.total_equity();
        let total_trades_count = self.total_wins + self.total_losses;
        let win_rate = if total_trades_count > 0 {
            (self.total_wins as f64 / total_trades_count as f64) * 100.0
        } else {
            0.0
        };

        let mut total_gross_profit = 0.0;
        let mut total_gross_loss = 0.0;
        let mut total_win_dollars = 0.0;
        let mut total_loss_dollars = 0.0;
        let mut total_fees_paid = 0.0;

        for t in &self.closed_trades {
            total_fees_paid += t.fees;
            if t.pnl > 0.0 {
                total_gross_profit += t.pnl;
                total_win_dollars += t.pnl;
            } else {
                total_gross_loss += t.pnl.abs();
                total_loss_dollars += t.pnl.abs();
            }
        }

        let profit_factor = if total_gross_loss > 0.0 {
            total_gross_profit / total_gross_loss
        } else if total_gross_profit > 0.0 {
            99.99
        } else {
            0.0
        };

        let avg_win = if self.total_wins > 0 {
            total_win_dollars / self.total_wins as f64
        } else {
            0.0
        };

        let avg_loss = if self.total_losses > 0 {
            total_loss_dollars / self.total_losses as f64
        } else {
            0.0
        };

        let first_pos = open_positions.first().cloned();

        PaperPortfolioSummary {
            initial_balance: self.initial_balance,
            available_cash: self.available_cash,
            total_equity,
            total_realized_pnl: self.total_realized_pnl,
            total_unrealized_pnl: total_unrealized,
            total_trades: total_trades_count,
            winning_trades: self.total_wins,
            win_rate,
            positions: open_positions,
            position: first_pos,
            adaptive_regime: self.adaptive_regime.clone(),
            dynamic_tp_pct: self.dynamic_tp_pct,
            dynamic_sl_pct: self.dynamic_sl_pct,
            dynamic_ofi_threshold: self.dynamic_ofi_threshold,
            compounding_multiplier: self.compounding_multiplier,
            asset_weights: self.asset_weights.clone(),
            peak_equity: self.peak_equity,
            memory_persisted: true,
            profit_factor,
            avg_win,
            avg_loss,
            total_fees_paid,
        }
    }
}
