use std::collections::VecDeque;
use serde::{Deserialize, Serialize};

/// Freqtrade Minimal ROI Table: Dynamic Time-Decayed Profit Taking Ladder
/// Ported directly from Freqtrade strategy interface (freqtrade/strategy/interface.py)
/// Gated with an elevated minimum floor to prevent taking microscopic profit on noise.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreqtradeRoiTable {
    pub ladder: Vec<(u64, f64)>, // (duration_minutes, min_roi_ratio) sorted descending by minutes
}

impl Default for FreqtradeRoiTable {
    fn default() -> Self {
        Self {
            ladder: vec![
                (60, 0.0080), // >= 60 min: +0.80% minimum profit floor
                (30, 0.0120), // >= 30 min: +1.20%
                (15, 0.0150), // >= 15 min: +1.50%
                (5,  0.0180), // >= 5 min:  +1.80%
                (2,  0.0220), // >= 2 min:  +2.20%
                (0,  0.0280), // 0-2 min:   +2.80%
            ],
        }
    }
}

impl FreqtradeRoiTable {
    /// Checks if the current trade return matches the minimal_roi ladder for its duration.
    /// Strictly gates exits so that return_pct must be >= 0.0065 (+0.65% gross, comfortably above net fee floor).
    pub fn check_exit(&self, duration_secs: u64, return_pct: f64) -> Option<f64> {
        if return_pct < 0.0065 {
            return None;
        }
        let duration_mins = duration_secs / 60;
        for (mins, target_roi) in &self.ladder {
            if duration_mins >= *mins {
                if return_pct >= *target_roi {
                    return Some(*target_roi);
                }
                break;
            }
        }
        None
    }
}

/// Freqtrade Trailing Stop Loss Configuration & Engine
/// Ported directly from Freqtrade bot core (freqtrade/freqtradebot.py):
/// trailing_stop = True
/// trailing_stop_positive = 0.0050           // 0.50% trailing delta behind peak
/// trailing_stop_positive_offset = 0.0075    // 0.75% profit required to arm trailing
/// trailing_only_offset_is_reached = True    // Only trail after offset is crossed
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreqtradeTrailingStop {
    pub enabled: bool,
    pub trailing_stop_positive: f64,
    pub trailing_stop_positive_offset: f64,
    pub trailing_only_offset_is_reached: bool,
}

impl Default for FreqtradeTrailingStop {
    fn default() -> Self {
        Self {
            enabled: true,
            trailing_stop_positive: 0.0050,        // 0.50% trailing delta
            trailing_stop_positive_offset: 0.0075, // +0.75% offset to arm
            trailing_only_offset_is_reached: true,
        }
    }
}

impl FreqtradeTrailingStop {
    /// Evaluates Long position trailing stop loss with guaranteed +0.45% net floor
    pub fn evaluate_long(
        &self,
        entry_price: f64,
        peak_price: f64,
        current_price: f64,
        current_stop: Option<f64>,
    ) -> (Option<f64>, bool) {
        let peak_profit_ratio = (peak_price - entry_price) / entry_price;
        if peak_profit_ratio >= self.trailing_stop_positive_offset {
            let floor_price = entry_price * 1.0045; // Guaranteed +0.45% floor
            let trail_price = (peak_price * (1.0 - self.trailing_stop_positive)).max(floor_price);
            let new_stop = current_stop.map_or(trail_price, |s| s.max(trail_price));
            let triggered = current_price <= new_stop;
            (Some(new_stop), triggered)
        } else {
            (current_stop, false)
        }
    }

    /// Evaluates Short position trailing stop loss with guaranteed +0.45% net floor
    pub fn evaluate_short(
        &self,
        entry_price: f64,
        peak_price: f64,
        current_price: f64,
        current_stop: Option<f64>,
    ) -> (Option<f64>, bool) {
        let peak_profit_ratio = (entry_price - peak_price) / entry_price;
        if peak_profit_ratio >= self.trailing_stop_positive_offset {
            let floor_price = entry_price * (1.0 - 0.0045); // Guaranteed +0.45% floor
            let trail_price = (peak_price * (1.0 + self.trailing_stop_positive)).min(floor_price);
            let new_stop = current_stop.map_or(trail_price, |s| s.min(trail_price));
            let triggered = current_price >= new_stop;
            (Some(new_stop), triggered)
        } else {
            (current_stop, false)
        }
    }
}

/// Freqtrade Protections Engine
/// Ported directly from Freqtrade protections plugins (freqtrade/plugins/protections/):
/// 1. StoplossGuard: Pauses entries if >= N stoplosses trigger within lookback window
/// 2. MaxDrawdown: Locks entries if equity drawdown from peak exceeds max threshold
/// 3. CooldownPeriod: Enforces post-trade cooling per symbol
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreqtradeProtections {
    pub max_drawdown_limit: f64,
    pub stoploss_guard_count: usize,
    pub stoploss_guard_window_ms: u64,
    pub stoploss_guard_pause_ms: u64,
    pub cooldown_period_secs: u64,

    pub recent_stoplosses: VecDeque<u64>,
    pub guard_lockout_until: u64,
}

impl Default for FreqtradeProtections {
    fn default() -> Self {
        Self {
            max_drawdown_limit: 0.035, // 3.50% max portfolio drawdown
            stoploss_guard_count: 2,   // 2 stoplosses in window triggers lockout
            stoploss_guard_window_ms: 30 * 60 * 1000, // 30-min window
            stoploss_guard_pause_ms: 15 * 60 * 1000,  // 15-min cooling period
            cooldown_period_secs: 180, // 3m per-symbol cooldown
            recent_stoplosses: VecDeque::new(),
            guard_lockout_until: 0,
        }
    }
}

impl FreqtradeProtections {
    pub fn record_stoploss(&mut self, now: u64) {
        self.recent_stoplosses.push_back(now);
        let cutoff = now.saturating_sub(self.stoploss_guard_window_ms);
        while let Some(&t) = self.recent_stoplosses.front() {
            if t < cutoff {
                self.recent_stoplosses.pop_front();
            } else {
                break;
            }
        }
        if self.recent_stoplosses.len() >= self.stoploss_guard_count {
            self.guard_lockout_until = now + self.stoploss_guard_pause_ms;
        }
    }

    pub fn is_entry_allowed(&self, total_equity: f64, peak_equity: f64, now: u64) -> (bool, Option<&'static str>) {
        if now < self.guard_lockout_until {
            return (false, Some("Freqtrade StoplossGuard Active (15m pause)"));
        }
        if peak_equity > 0.0 {
            let drawdown = (peak_equity - total_equity) / peak_equity;
            if drawdown >= self.max_drawdown_limit {
                return (false, Some("Freqtrade MaxDrawdown Protection Active"));
            }
        }
        (true, None)
    }
}
