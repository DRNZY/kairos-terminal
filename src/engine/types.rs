use serde::{Deserialize, Serialize};

/// Price scale factor: 1 USD = 100_000 ticks ($0.00001 precision, supports BTC, ETH, SOL, DOGE).
pub const PRICE_SCALE: u64 = 100_000;

/// Quantity scale factor: 1 unit = 10_000 units (0.0001 precision).
pub const QTY_SCALE: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    #[inline(always)]
    pub fn opposite(&self) -> Self {
        match self {
            Side::Bid => Side::Ask,
            Side::Ask => Side::Bid,
        }
    }
}

/// Cache-aligned price level (64 bytes matches x86-64 / ARM64 cache line size).
/// Prevents cache line bouncing and false sharing on the hot path.
#[repr(align(64))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceLevel {
    pub price: u64,
    pub quantity: u64,
    pub order_count: u32,
    pub last_update_ts: u64,
    #[serde(skip)]
    _pad: [u8; 32],
    #[serde(skip)]
    _pad2: u32, // 8+8+4+8+32+4 = exactly 64 bytes
}

impl PriceLevel {
    pub fn new(price: u64, quantity: u64, last_update_ts: u64) -> Self {
        Self {
            price,
            quantity,
            order_count: 1,
            last_update_ts,
            _pad: [0; 32],
            _pad2: 0,
        }
    }

    #[inline(always)]
    pub fn price_f64(&self) -> f64 {
        self.price as f64 / PRICE_SCALE as f64
    }

    #[inline(always)]
    pub fn qty_f64(&self) -> f64 {
        self.quantity as f64 / QTY_SCALE as f64
    }
}

/// Fast parsing from string representations avoiding float inaccuracies.
#[inline]
pub fn parse_price(s: &str) -> Option<u64> {
    parse_scaled_decimal(s, PRICE_SCALE, 5)
}

#[inline]
pub fn parse_qty(s: &str) -> Option<u64> {
    parse_scaled_decimal(s, QTY_SCALE, 4)
}

#[inline]
fn parse_scaled_decimal(s: &str, scale: u64, decimals: usize) -> Option<u64> {
    let mut parts = s.split('.');
    let whole = parts.next()?.parse::<u64>().ok()?;
    let frac_str = parts.next().unwrap_or("0");

    let mut padded = String::from(frac_str);
    if padded.len() > decimals {
        padded.truncate(decimals);
    } else {
        while padded.len() < decimals {
            padded.push('0');
        }
    }
    let frac = padded.parse::<u64>().ok()?;
    Some(whole.saturating_mul(scale).saturating_add(frac))
}

#[inline(always)]
pub fn price_to_f64(ticks: u64) -> f64 {
    ticks as f64 / PRICE_SCALE as f64
}

#[inline(always)]
pub fn qty_to_f64(ticks: u64) -> f64 {
    ticks as f64 / QTY_SCALE as f64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepthDelta {
    pub side: Side,
    pub price: u64,
    pub quantity: u64,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeEvent {
    pub symbol: String,
    pub trade_id: u64,
    pub price: u64,
    pub quantity: u64,
    pub is_buyer_maker: bool, // true = sell aggression, false = buy aggression
    pub timestamp: u64,
}

impl TradeEvent {
    pub fn price_f64(&self) -> f64 {
        price_to_f64(self.price)
    }

    pub fn qty_f64(&self) -> f64 {
        qty_to_f64(self.quantity)
    }
}

