use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use crate::engine::metrics::OrderBookMetrics;
use crate::engine::types::TradeEvent;
use crate::trading::types::PaperPortfolioSummary;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LevelDto {
    pub price: f64,
    pub quantity: f64,
    pub cumulative_quantity: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolMarketDto {
    pub symbol: String,
    pub metrics: OrderBookMetrics,
    pub bids: Vec<LevelDto>,
    pub asks: Vec<LevelDto>,
    pub recent_trades: Vec<TradeEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub symbol: String,
    pub metrics: OrderBookMetrics,
    pub bids: Vec<LevelDto>,
    pub asks: Vec<LevelDto>,
    pub recent_trades: Vec<TradeEvent>,
    pub portfolio: PaperPortfolioSummary,
    pub symbols: HashMap<String, SymbolMarketDto>,
    pub connection_status: String,
    pub events_per_sec: u64,
    pub timestamp: u64,
}

