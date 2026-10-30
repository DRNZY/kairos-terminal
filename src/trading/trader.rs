use std::collections::{HashMap, VecDeque};
use tracing::info;

use crate::engine::metrics::OrderBookMetrics;
use crate::engine::orderbook::OrderBook;
use crate::engine::types::Side;
use super::types::{ClosedTrade, PaperPortfolioSummary, Position};

pub const INITIAL_BALANCE: f64 = 100_000.0;
pub const TAKER_FEE_RATE: f64 = 0.00075; // 0.075% taker fee
pub const BASE_EQUITY_ALLOCATION: f64 = 0.225; // 22.5% of total equity per asset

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

pub struct PaperTrader {
    pub initial_balance: f64,
    pub available_cash: f64,
    pub positions: HashMap<String, Position>,
    pub closed_trades: VecDeque<ClosedTrade>,
    pub total_realized_pnl: f64,
    signal_trackers: HashMap<String, (u32, u32)>, // (consecutive_long, consecutive_short)

    // Adaptive Self-Improving Parameters
    pub adaptive_regime: String,
    pub dynamic_tp_pct: f64,
    pub dynamic_sl_pct: f64,
    pub dynamic_ofi_threshold: f64,
    pub compounding_multiplier: f64,
}

impl Default for PaperTrader {
    fn default() -> Self {
        Self {
            initial_balance: INITIAL_BALANCE,
            available_cash: INITIAL_BALANCE,
            positions: HashMap::new(),
            closed_trades: VecDeque::with_capacity(200),
            total_realized_pnl: 0.0,
            signal_trackers: HashMap::new(),
            adaptive_regime: "ALPHA_OPTIMAL".to_string(),
            dynamic_tp_pct: 0.0030,          // +0.30%
            dynamic_sl_pct: -0.0016,         // -0.16%
            dynamic_ofi_threshold: 0.28,     // 0.28 OFI score
            compounding_multiplier: 1.0,     // 1.0x baseline
        }
    }
}

impl PaperTrader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Calculate total mark-to-market equity.
    pub fn total_equity(&self) -> f64 {
        let mut pos_equity = 0.0;
        for pos in self.positions.values() {
            // For long: quantity * current_price. For short: cost_basis + unrealized_pnl
            pos_equity += pos.cost_basis + pos.unrealized_pnl;
        }
        self.available_cash + pos_equity
    }

    /// Evaluates live market conditions for a given symbol and executes paper orders.
    /// Returns an alert if a trade entry or exit occurred.
    pub fn update(
        &mut self,
        symbol: &str,
        metrics: &OrderBookMetrics,
        book: &OrderBook,
        now: u64,
    ) -> Option<PaperTradeAlert> {
        let mid = metrics.mid_price?;
        let spread_bps = metrics.spread_bps.unwrap_or(999.0);
        let ofi = metrics.ofi_normalized;
        let depth_ratio = metrics.depth_imbalance_ratio;

        // 1. If currently in a position for this symbol, update mark-to-market PnL & check exits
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

            // Exit conditions using dynamically tuned parameters
            let mut exit_reason = None;
            if pos.return_pct >= self.dynamic_tp_pct {
                exit_reason = Some(format!("Dynamic TP Hit (+{:.2}%)", pos.return_pct * 100.0));
            } else if pos.return_pct <= self.dynamic_sl_pct {
                exit_reason = Some(format!("Dynamic SL Cut ({:.2}%)", pos.return_pct * 100.0));
            } else if pos.side == Side::Bid && ofi <= -(self.dynamic_ofi_threshold * 0.9) {
                exit_reason = Some(format!("OFI Bearish Flip ({:.2})", ofi));
            } else if pos.side == Side::Ask && ofi >= (self.dynamic_ofi_threshold * 0.9) {
                exit_reason = Some(format!("OFI Bullish Flip (+{:.2})", ofi));
            }

            if let Some(reason) = exit_reason {
                return Some(self.close_position(symbol, book, reason, now));
            }

            return None;
        }

        // 2. If flat on this symbol, evaluate entry triggers
        // Dynamic position sizing based on current equity with compounding
        let total_equity = self.total_equity();
        let target_pos_size = (total_equity * BASE_EQUITY_ALLOCATION * self.compounding_multiplier)
            .min(self.available_cash * 0.95);

        if spread_bps <= 4.0 && self.available_cash >= 2_000.0 && target_pos_size >= 1_000.0 {
            let tracker = self.signal_trackers.entry(symbol.to_string()).or_insert((0, 0));

            let micro_skew = metrics.micro_price.map(|m| m - mid).unwrap_or(0.0);
            let thresh = self.dynamic_ofi_threshold;

            let is_bullish = ofi >= thresh || (depth_ratio >= 0.62 && micro_skew > 0.0);
            let is_bearish = ofi <= -thresh || (depth_ratio <= 0.38 && micro_skew < 0.0);

            if is_bullish {
                tracker.0 += 1;
                tracker.1 = 0;
                if tracker.0 >= 1 {
                    tracker.0 = 0;
                    return Some(self.open_position(symbol, Side::Bid, target_pos_size, book, ofi, now));
                }
            } else if is_bearish {
                tracker.1 += 1;
                tracker.0 = 0;
                if tracker.1 >= 1 {
                    tracker.1 = 0;
                    return Some(self.open_position(symbol, Side::Ask, target_pos_size, book, ofi, now));
                }
            } else {
                tracker.0 = 0;
                tracker.1 = 0;
            }
        }

        None
    }

    /// Open a new position walking the orderbook depth to calculate realistic slippage.
    fn open_position(
        &mut self,
        symbol: &str,
        side: Side,
        target_usd: f64,
        book: &OrderBook,
        ofi: f64,
        now: u64,
    ) -> PaperTradeAlert {
        let (avg_fill_price, qty, cost_basis, entry_fee) = self.simulate_market_fill_usd(side, target_usd, book);

        // Deduct cost basis and fee from cash balance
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
        };

        info!(
            "PAPER TRADER: Opened {:?} on {} | Entry: ${:.4} | Size: {:.4} (${:.2}) | Fee: ${:.2} | Cash Remaining: ${:.2}",
            side, symbol, avg_fill_price, qty, cost_basis, entry_fee, self.available_cash
        );

        self.positions.insert(symbol.to_string(), pos);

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

        // Exact depth walking by token quantity
        let (avg_exit_price, gross_value, exit_fee) = self.simulate_market_fill_qty(close_side, pos.quantity, book);

        let gross_pnl = match pos.side {
            Side::Bid => gross_value - pos.cost_basis,
            Side::Ask => pos.cost_basis - gross_value,
        };

        let total_fees = pos.entry_fee + exit_fee;
        let net_pnl = gross_pnl - total_fees;
        let pnl_pct = (net_pnl / pos.cost_basis) * 100.0;
        let duration_secs = ((now.saturating_sub(pos.entry_time)) / 1000).max(1);

        // Cash reconciliation
        let returned_cash = match pos.side {
            Side::Bid => gross_value - exit_fee,
            Side::Ask => pos.cost_basis + net_pnl,
        };
        self.available_cash += returned_cash;
        self.total_realized_pnl += net_pnl;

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
        };

        info!(
            "PAPER TRADER: Closed {:?} on {} | Exit: ${:.4} | Net PnL: ${:+.2} ({:+.2}%) | Fees: ${:.2} | Reason: {}",
            pos.side, symbol, avg_exit_price, net_pnl, pnl_pct, total_fees, reason
        );

        self.closed_trades.push_front(closed);
        if self.closed_trades.len() > 200 {
            self.closed_trades.pop_back();
        }

        // Trigger Adaptive Self-Improvement Heuristic
        self.evaluate_and_adapt_strategy();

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
        let sample_size = self.closed_trades.len().min(15);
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

        // Self-improving regime classification
        if win_rate >= 0.58 && profit_factor >= 1.25 {
            // Regime: MOMENTUM_COMPOUNDING - winners running, aggressive entry, higher size multiplier
            self.adaptive_regime = "MOMENTUM_COMPOUNDING".to_string();
            self.dynamic_tp_pct = 0.0038;         // Let winners run to +0.38%
            self.dynamic_sl_pct = -0.0016;        // Standard stop
            self.dynamic_ofi_threshold = 0.24;    // Slightly lower hurdle to catch early momentum
            self.compounding_multiplier = 1.15;   // Exponential position compounding
        } else if win_rate < 0.42 && sample_size >= 5 {
            // Regime: DEFENSIVE_SELECTIVE - market is choppy, tighten risk and require higher OFI conviction
            self.adaptive_regime = "DEFENSIVE_SELECTIVE".to_string();
            self.dynamic_tp_pct = 0.0024;         // Take quick gains (+0.24%)
            self.dynamic_sl_pct = -0.0012;        // Cut losses fast (-0.12%)
            self.dynamic_ofi_threshold = 0.35;    // Stricter institutional flow threshold
            self.compounding_multiplier = 0.85;   // Scale down position sizing
        } else {
            // Regime: ALPHA_OPTIMAL - steady baseline
            self.adaptive_regime = "ALPHA_OPTIMAL".to_string();
            self.dynamic_tp_pct = 0.0030;
            self.dynamic_sl_pct = -0.0015;
            self.dynamic_ofi_threshold = 0.28;
            self.compounding_multiplier = 1.00;
        }

        info!(
            "SELF-IMPROVEMENT ADAPTATION: Regime={} | WinRate={:.1}% | ProfitFactor={:.2} | TP={:.2}% | SL={:.2}% | OFI_Thresh={:.2} | Compounding={:.2}x",
            self.adaptive_regime, win_rate * 100.0, profit_factor, self.dynamic_tp_pct * 100.0, self.dynamic_sl_pct * 100.0, self.dynamic_ofi_threshold, self.compounding_multiplier
        );
    }

    /// Fill simulation walking orderbook depth by target USD.
    /// Returns (avg_price, total_qty, cost_basis, taker_fee).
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

        // Remainder fill at worst price if depth exhausted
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

        let fee = total_cost * TAKER_FEE_RATE;
        (avg_price, total_qty, total_cost, fee)
    }

    /// Fill simulation walking orderbook depth by exact target token quantity.
    /// Returns (avg_price, total_gross_value, taker_fee).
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

        // Remainder fill at worst price if depth exhausted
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

        let fee = total_value * TAKER_FEE_RATE;
        (avg_price, total_value, fee)
    }

    /// Extract summary for web telemetry.
    pub fn summary(&self) -> PaperPortfolioSummary {
        let mut total_unrealized = 0.0;
        let mut open_positions = Vec::new();

        for pos in self.positions.values() {
            total_unrealized += pos.unrealized_pnl;
            open_positions.push(pos.clone());
        }

        let total_equity = self.total_equity();
        let wins = self.closed_trades.iter().filter(|t| t.pnl > 0.0).count();
        let total = self.closed_trades.len();
        let win_rate = if total > 0 {
            (wins as f64 / total as f64) * 100.0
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
            total_trades: total,
            winning_trades: wins,
            win_rate,
            positions: open_positions,
            position: first_pos,
            adaptive_regime: self.adaptive_regime.clone(),
            dynamic_tp_pct: self.dynamic_tp_pct,
            dynamic_sl_pct: self.dynamic_sl_pct,
            dynamic_ofi_threshold: self.dynamic_ofi_threshold,
            compounding_multiplier: self.compounding_multiplier,
        }
    }
}
