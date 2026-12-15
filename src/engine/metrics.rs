use serde::{Deserialize, Serialize};
use super::orderbook::OrderBook;
use super::types::{qty_to_f64, Side};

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
    pub raw_ofi: f64,
    pub bid_depth_10: f64,
    pub ask_depth_10: f64,
    pub bid_depth_20: f64,
    pub ask_depth_20: f64,
    pub depth_imbalance_ratio: f64, // 0.0 to 1.0 (0.5 is perfectly balanced)
    pub total_bid_levels: usize,
    pub total_ask_levels: usize,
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
        }
    }
}

impl MetricsCalculator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compute fresh metrics from the current orderbook state.
    pub fn compute(&mut self, book: &mut OrderBook, timestamp: u64) -> OrderBookMetrics {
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
            }

            self.prev_best_bid_price = bid.price;
            self.prev_best_bid_qty = bid.quantity;
            self.prev_best_ask_price = ask.price;
            self.prev_best_ask_qty = ask.quantity;
            self.has_prev_state = true;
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

        OrderBookMetrics {
            best_bid: top_bid.map(|b| b.price_f64()),
            best_ask: top_ask.map(|a| a.price_f64()),
            mid_price,
            micro_price,
            spread,
            spread_bps,
            ofi_normalized,
            ofi_trend,
            raw_ofi: self.ofi_ema,
            bid_depth_10,
            ask_depth_10,
            bid_depth_20,
            ask_depth_20,
            depth_imbalance_ratio,
            total_bid_levels: total_bids,
            total_ask_levels: total_asks,
            timestamp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::{PRICE_SCALE, QTY_SCALE};

    fn book_with(bid_price: f64, bid_qty: f64, ask_price: f64, ask_qty: f64) -> OrderBook {
        let mut book = OrderBook::new("TESTUSDT");
        if bid_price > 0.0 {
            book.apply_l2_update(Side::Bid, (bid_price * PRICE_SCALE as f64) as u64, (bid_qty * QTY_SCALE as f64) as u64, 1);
        }
        if ask_price > 0.0 {
            book.apply_l2_update(Side::Ask, (ask_price * PRICE_SCALE as f64) as u64, (ask_qty * QTY_SCALE as f64) as u64, 1);
        }
        book
    }

    #[test]
    fn empty_book_is_neutral() {
        let mut book = OrderBook::new("TESTUSDT");
        let mut calc = MetricsCalculator::new();
        let m = calc.compute(&mut book, 42);
        assert!(m.mid_price.is_none());
        assert!(m.spread.is_none());
        assert!((m.depth_imbalance_ratio - 0.5).abs() < f64::EPSILON);
        assert_eq!(m.timestamp, 42);
    }

    #[test]
    fn one_sided_book_has_no_spread() {
        let mut book = book_with(100.0, 1.0, 0.0, 0.0);
        let mut calc = MetricsCalculator::new();
        let m = calc.compute(&mut book, 1);
        assert!(m.best_bid.is_some());
        assert!(m.best_ask.is_none());
        assert!(m.mid_price.is_none());
        assert!(m.spread_bps.is_none());
    }

    #[test]
    fn micro_price_and_spread_bps_match_hand_calculation() {
        // bid 100.00 x 3.0, ask 100.10 x 1.0
        // micro = (3*100.10 + 1*100.00)/4 = 100.075; spread_bps = 0.10/100.05*1e4
        let mut book = book_with(100.0, 3.0, 100.10, 1.0);
        let mut calc = MetricsCalculator::new();
        let m = calc.compute(&mut book, 1);
        assert!((m.mid_price.unwrap() - 100.05).abs() < 1e-9);
        assert!((m.micro_price.unwrap() - 100.075).abs() < 1e-9);
        assert!((m.spread.unwrap() - 0.10).abs() < 1e-9);
        assert!((m.spread_bps.unwrap() - 9.995002498750623).abs() < 1e-6);
        assert!((m.depth_imbalance_ratio - 0.75).abs() < 1e-9);
    }
}
