use std::collections::VecDeque;
use serde::{Deserialize, Serialize};
use super::orderbook::OrderBook;
use super::types::{qty_to_f64, TradeEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderBookMetrics {
    pub best_bid: Option<f64>,
    pub best_ask: Option<f64>,
    pub mid_price: Option<f64>,
    pub micro_price: Option<f64>,
    pub spread: Option<f64>,
    pub spread_bps: Option<f64>,
    pub ofi_normalized: f64, // Instantaneous normalized [-1.0 to +1.0]
    pub ofi_trend: f64,      // Multi-second smoothed OFI trend [-1.0 to +1.0]
    pub ofi_slow: f64,       // Rolling 120s volume-weighted OFI ratio [-1.0, 1.0]
    pub ofi_slow_60: f64,    // Rolling 60s volume-weighted OFI ratio [-1.0, 1.0]
    pub raw_ofi: f64,
    pub bid_depth_10: f64,
    pub ask_depth_10: f64,
    pub bid_depth_20: f64,
    pub ask_depth_20: f64,
    pub depth_imbalance_ratio: f64, // 0.0 to 1.0 (0.5 is perfectly balanced)
    pub total_bid_levels: usize,
    pub total_ask_levels: usize,
    pub atr_15m: Option<f64>,       // Realized 15m high-low range fraction
    pub vwap_1h: Option<f64>,       // Rolling 1h volume-weighted average price
    pub ema_20_15m: Option<f64>,    // Time-based EMA (15m timeframe)
    pub ema_50_15m: Option<f64>,    // Time-based EMA (15m timeframe)
    /// Macro trend anchor: time-based EMA with ~3h tau. Entries must align
    /// with it (longs only above, shorts only below) so 1h-VWAP bounces
    /// against the prevailing trend stop churning entries.
    #[serde(default)]
    pub ema_macro: Option<f64>,
    pub timestamp: u64,
}

/// State tracker for calculating Order Flow Imbalance across transitions.
pub struct MetricsCalculator {
    prev_best_bid_price: u64,
    prev_best_bid_qty: u64,
    prev_best_ask_price: u64,
    prev_best_ask_qty: u64,
    ofi_ema: f64,
    ofi_trend_ema: f64,
    ofi_variance_ema: f64,
    has_prev_state: bool,
    ofi_history: VecDeque<(u64, f64, f64)>, // (timestamp, signed delta, abs delta)
    price_history: VecDeque<(u64, f64)>,    // (timestamp, mid)
    vwap_window: VecDeque<(u64, f64, f64)>, // (timestamp, price, qty)
    last_trade_id: u64,
    ema_20_15m: Option<f64>,
    ema_50_15m: Option<f64>,
    ema_macro: Option<f64>,
    last_ema_ts: u64,
}

impl Default for MetricsCalculator {
    fn default() -> Self {
        Self {
            prev_best_bid_price: 0,
            prev_best_bid_qty: 0,
            prev_best_ask_price: 0,
            prev_best_ask_qty: 0,
            ofi_ema: 0.0,
            ofi_trend_ema: 0.0,
            ofi_variance_ema: 1.0,
            has_prev_state: false,
            ofi_history: VecDeque::new(),
            price_history: VecDeque::new(),
            vwap_window: VecDeque::new(),
            last_trade_id: 0,
            ema_20_15m: None,
            ema_50_15m: None,
            ema_macro: None,
            last_ema_ts: 0,
        }
    }
}

impl MetricsCalculator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compute fresh metrics from the current orderbook state.
    pub fn compute(
        &mut self,
        book: &mut OrderBook,
        recent_trades: &VecDeque<TradeEvent>,
        timestamp: u64,
    ) -> OrderBookMetrics {
        book.ensure_hot_cache();
        let (top_bid, top_ask) = book.top_of_book();
        let hot_bids = book.hot_bids();
        let hot_asks = book.hot_asks();
        let (total_bids, total_asks) = book.total_levels();

        let mut mid_price = None;
        let mut micro_price = None;
        let mut spread = None;
        let mut spread_bps = None;

        if let (Some(bid), Some(ask)) = (top_bid, top_ask) {
            let bid_f = bid.price_f64();
            let ask_f = ask.price_f64();
            let bid_q = bid.qty_f64();
            let ask_q = ask.qty_f64();

            let mid = (bid_f + ask_f) * 0.5;
            mid_price = Some(mid);

            // Micro-price calculation:
            // MicroPrice = (Q_bid * P_ask + Q_ask * P_bid) / (Q_bid + Q_ask)
            let total_top_qty = bid_q + ask_q;
            if total_top_qty > 0.0 {
                let micro = (bid_q * ask_f + ask_q * bid_f) / total_top_qty;
                micro_price = Some(micro);
            }

            let sp = ask_f - bid_f;
            spread = Some(sp);
            if mid > 0.0 {
                spread_bps = Some((sp / mid) * 10_000.0);
            }

            // Order Flow Imbalance (OFI) calculation
            if self.has_prev_state {
                // Bid volume change
                let delta_v_bid = if bid.price > self.prev_best_bid_price {
                    bid_q
                } else if bid.price == self.prev_best_bid_price {
                    bid_q - qty_to_f64(self.prev_best_bid_qty)
                } else {
                    -qty_to_f64(self.prev_best_bid_qty)
                };

                // Ask volume change
                let delta_v_ask = if ask.price < self.prev_best_ask_price {
                    -ask_q
                } else if ask.price == self.prev_best_ask_price {
                    ask_q - qty_to_f64(self.prev_best_ask_qty)
                } else {
                    qty_to_f64(self.prev_best_ask_qty)
                };

                // Instantaneous OFI
                let ofi_delta = delta_v_bid - delta_v_ask;

                // Fast EMA (alpha = 0.08) for responsiveness
                const ALPHA_FAST: f64 = 0.08;
                self.ofi_ema = (ALPHA_FAST * ofi_delta) + ((1.0 - ALPHA_FAST) * self.ofi_ema);

                // Multi-second Slow Trend EMA (alpha = 0.015) to kill micro-noise
                const ALPHA_SLOW: f64 = 0.015;
                self.ofi_trend_ema = (ALPHA_SLOW * ofi_delta) + ((1.0 - ALPHA_SLOW) * self.ofi_trend_ema);

                let diff = ofi_delta - self.ofi_ema;
                self.ofi_variance_ema = (ALPHA_FAST * (diff * diff)) + ((1.0 - ALPHA_FAST) * self.ofi_variance_ema);

                // Store signed and absolute deltas for the rolling volume-weighted OFI
                self.ofi_history.push_back((timestamp, ofi_delta, ofi_delta.abs()));
                let ofi_cutoff = timestamp.saturating_sub(180_000);
                while let Some(&(ts, _, _)) = self.ofi_history.front() {
                    if ts < ofi_cutoff {
                        self.ofi_history.pop_front();
                    } else {
                        break;
                    }
                }
            }

            self.prev_best_bid_price = bid.price;
            self.prev_best_bid_qty = bid.quantity;
            self.prev_best_ask_price = ask.price;
            self.prev_best_ask_qty = ask.quantity;
            self.has_prev_state = true;

            self.update_trend_data(mid, recent_trades, timestamp);
        }

        // Multi-level cumulative volume depth (top 10 and top 20)
        let bid_depth_10: f64 = hot_bids.iter().take(10).map(|lvl| lvl.qty_f64()).sum();
        let ask_depth_10: f64 = hot_asks.iter().take(10).map(|lvl| lvl.qty_f64()).sum();
        let bid_depth_20: f64 = hot_bids.iter().take(20).map(|lvl| lvl.qty_f64()).sum();
        let ask_depth_20: f64 = hot_asks.iter().take(20).map(|lvl| lvl.qty_f64()).sum();

        let total_depth_20 = bid_depth_20 + ask_depth_20;
        let depth_imbalance_ratio = if total_depth_20 > 0.0 {
            bid_depth_20 / total_depth_20
        } else {
            0.5
        };

        // Normalize OFI between -1.0 and 1.0 using tanh scaling
        let std_dev = self.ofi_variance_ema.sqrt().max(0.01);
        let z_score = self.ofi_ema / std_dev;
        let ofi_normalized = (z_score * 0.5).tanh().clamp(-1.0, 1.0);

        let z_trend = self.ofi_trend_ema / std_dev;
        let ofi_trend = (z_trend * 0.5).tanh().clamp(-1.0, 1.0);

        let ofi_slow = self.compute_rolling_ofi(timestamp, 120_000);
        let ofi_slow_60 = self.compute_rolling_ofi(timestamp, 60_000);
        let atr_15m = self.compute_atr_15m();
        let vwap_1h = self.compute_vwap_1h();

        OrderBookMetrics {
            best_bid: top_bid.map(|b| b.price_f64()),
            best_ask: top_ask.map(|a| a.price_f64()),
            mid_price,
            micro_price,
            spread,
            spread_bps,
            ofi_normalized,
            ofi_trend,
            ofi_slow,
            ofi_slow_60,
            raw_ofi: self.ofi_ema,
            bid_depth_10,
            ask_depth_10,
            bid_depth_20,
            ask_depth_20,
            depth_imbalance_ratio,
            total_bid_levels: total_bids,
            total_ask_levels: total_asks,
            atr_15m,
            vwap_1h,
            ema_20_15m: self.ema_20_15m,
            ema_50_15m: self.ema_50_15m,
            ema_macro: self.ema_macro,
            timestamp,
        }
    }

    fn update_trend_data(&mut self, mid: f64, recent_trades: &VecDeque<TradeEvent>, timestamp: u64) {
        // Mid-price history for realized volatility (15m ATR proxy)
        self.price_history.push_back((timestamp, mid));
        let price_cutoff = timestamp.saturating_sub(900_000);
        while let Some(&(ts, _)) = self.price_history.front() {
            if ts < price_cutoff {
                self.price_history.pop_front();
            } else {
                break;
            }
        }

        // Time-based EMAs approximating a 15m chart's EMA20 / EMA50
        if self.last_ema_ts == 0 {
            self.ema_20_15m = Some(mid);
            self.ema_50_15m = Some(mid);
            self.ema_macro = Some(mid);
            self.last_ema_ts = timestamp;
        } else {
            let dt = timestamp.saturating_sub(self.last_ema_ts) as f64;
            if dt > 0.0 {
                let prev20 = self.ema_20_15m.unwrap_or(mid);
                let prev50 = self.ema_50_15m.unwrap_or(mid);
                let prev_macro = self.ema_macro.unwrap_or(mid);
                // tau_fast ~ 7.5m, tau_slow ~ 18.75m, macro tau ~ 3h
                let alpha20 = 1.0 - (-dt / 450_000.0).exp();
                let alpha50 = 1.0 - (-dt / 1_125_000.0).exp();
                let alpha_macro = 1.0 - (-dt / 10_800_000.0).exp();
                self.ema_20_15m = Some(prev20 + alpha20 * (mid - prev20));
                self.ema_50_15m = Some(prev50 + alpha50 * (mid - prev50));
                self.ema_macro = Some(prev_macro + alpha_macro * (mid - prev_macro));
                self.last_ema_ts = timestamp;
            }
        }

        // Ingest unseen trades into the 1h VWAP window
        for trade in recent_trades.iter().rev() {
            if trade.trade_id > self.last_trade_id {
                let price = trade.price as f64 / 100_000.0;
                let qty = trade.quantity as f64 / 10_000.0;
                if qty > 0.0 {
                    self.vwap_window.push_back((trade.timestamp, price, qty));
                }
            }
        }
        if let Some(latest) = recent_trades.front() {
            if latest.trade_id > self.last_trade_id {
                self.last_trade_id = latest.trade_id;
            }
        }

        let vwap_cutoff = timestamp.saturating_sub(3_600_000);
        while let Some(&(ts, _, _)) = self.vwap_window.front() {
            if ts < vwap_cutoff {
                self.vwap_window.pop_front();
            } else {
                break;
            }
        }
    }

    fn compute_rolling_ofi(&self, timestamp: u64, window_ms: u64) -> f64 {
        let cutoff = timestamp.saturating_sub(window_ms);
        let mut signed_sum = 0.0;
        let mut abs_sum = 0.0;
        for &(ts, delta, abs_delta) in self.ofi_history.iter().rev() {
            if ts < cutoff {
                break;
            }
            signed_sum += delta;
            abs_sum += abs_delta;
        }
        if abs_sum > 0.0 {
            (signed_sum / abs_sum).clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }

    fn compute_atr_15m(&self) -> Option<f64> {
        if self.price_history.len() < 12 {
            return None;
        }
        let first = self.price_history.front()?.1;
        let mut high = first;
        let mut low = first;
        for &(_, p) in &self.price_history {
            high = high.max(p);
            low = low.min(p);
        }
        let last = self.price_history.back()?.1;
        if last > 0.0 {
            Some((high - low) / last)
        } else {
            None
        }
    }

    fn compute_vwap_1h(&self) -> Option<f64> {
        let mut pv = 0.0;
        let mut vol = 0.0;
        for &(_, p, q) in &self.vwap_window {
            pv += p * q;
            vol += q;
        }
        if vol > 0.0 {
            Some(pv / vol)
        } else {
            None
        }
    }
}
