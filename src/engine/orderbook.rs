use std::collections::BTreeMap;
use super::types::{PriceLevel, Side};

pub const MAX_HOT_LEVELS: usize = 30;

/// Cache-aligned dense level array for instant, zero-heap top-of-book access.
#[repr(align(64))]
#[derive(Debug, Clone, Copy)]
pub struct DenseBookSide {
    pub levels: [PriceLevel; MAX_HOT_LEVELS],
    pub count: usize,
}

impl Default for DenseBookSide {
    fn default() -> Self {
        Self {
            levels: [PriceLevel::new(0, 0, 0); MAX_HOT_LEVELS],
            count: 0,
        }
    }
}

/// High-performance L2 In-Memory Orderbook.
/// Uses ordered trees for sparse levels and maintains contiguous cache-aligned buffers
/// for the highest-priority hot levels.
pub struct OrderBook {
    pub symbol: String,
    pub last_update_id: u64,
    // Bids sorted ascending, so `.iter().next_back()` yields highest bid
    bids: BTreeMap<u64, PriceLevel>,
    // Asks sorted ascending, so `.iter().next()` yields lowest ask
    asks: BTreeMap<u64, PriceLevel>,
    // Cached hot levels for sub-microsecond reads
    hot_bids: DenseBookSide,
    hot_asks: DenseBookSide,
    dirty: bool,
}

impl OrderBook {
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            last_update_id: 0,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            hot_bids: DenseBookSide::default(),
            hot_asks: DenseBookSide::default(),
            dirty: true,
        }
    }

    /// Clear all levels (used when re-synchronizing after sequence gaps).
    pub fn clear(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.hot_bids = DenseBookSide::default();
        self.hot_asks = DenseBookSide::default();
        self.last_update_id = 0;
        self.dirty = true;
    }

    /// Insert or update a price level.
    /// If `quantity == 0`, the level is removed (cancelled or fully filled).
    #[inline]
    pub fn apply_l2_update(&mut self, side: Side, price: u64, quantity: u64, timestamp: u64) {
        let tree = match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };

        if quantity == 0 {
            tree.remove(&price);
        } else {
            tree.insert(price, PriceLevel::new(price, quantity, timestamp));
        }

        self.dirty = true;
    }

    /// Bulk initialize from an initial depth snapshot.
    pub fn load_snapshot(
        &mut self,
        last_update_id: u64,
        bids: &[(u64, u64)],
        asks: &[(u64, u64)],
        timestamp: u64,
    ) {
        self.clear();
        self.last_update_id = last_update_id;

        for &(price, qty) in bids {
            if qty > 0 {
                self.bids.insert(price, PriceLevel::new(price, qty, timestamp));
            }
        }

        for &(price, qty) in asks {
            if qty > 0 {
                self.asks.insert(price, PriceLevel::new(price, qty, timestamp));
            }
        }

        self.rebuild_hot_cache();
    }

    /// Rebuilds cache-aligned dense arrays for hot top-of-book reads.
    pub fn rebuild_hot_cache(&mut self) {
        // Top bids (highest prices first)
        let mut count = 0;
        for (_, &level) in self.bids.iter().rev().take(MAX_HOT_LEVELS) {
            self.hot_bids.levels[count] = level;
            count += 1;
        }
        self.hot_bids.count = count;

        // Top asks (lowest prices first)
        let mut count = 0;
        for (_, &level) in self.asks.iter().take(MAX_HOT_LEVELS) {
            self.hot_asks.levels[count] = level;
            count += 1;
        }
        self.hot_asks.count = count;

        self.dirty = false;
    }

    /// Ensure hot cache is fresh.
    #[inline(always)]
    pub fn ensure_hot_cache(&mut self) {
        if self.dirty {
            self.rebuild_hot_cache();
        }
    }

    /// Retrieve best bid and best ask in O(1) time.
    pub fn top_of_book(&self) -> (Option<PriceLevel>, Option<PriceLevel>) {
        let best_bid = if self.hot_bids.count > 0 {
            Some(self.hot_bids.levels[0])
        } else {
            None
        };
        let best_ask = if self.hot_asks.count > 0 {
            Some(self.hot_asks.levels[0])
        } else {
            None
        };
        (best_bid, best_ask)
    }

    /// Slice of top bid levels.
    pub fn hot_bids(&self) -> &[PriceLevel] {
        &self.hot_bids.levels[..self.hot_bids.count]
    }

    /// Slice of top ask levels.
    pub fn hot_asks(&self) -> &[PriceLevel] {
        &self.hot_asks.levels[..self.hot_asks.count]
    }

    /// Retrieve up to `depth` levels as owned vectors for serialization.
    pub fn get_depth_levels(&self, depth: usize) -> (Vec<PriceLevel>, Vec<PriceLevel>) {
        let bids: Vec<PriceLevel> = self.bids.iter().rev().take(depth).map(|(_, &lvl)| lvl).collect();
        let asks: Vec<PriceLevel> = self.asks.iter().take(depth).map(|(_, &lvl)| lvl).collect();
        (bids, asks)
    }

    pub fn total_levels(&self) -> (usize, usize) {
        (self.bids.len(), self.asks.len())
    }
}
