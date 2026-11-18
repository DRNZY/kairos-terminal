use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use crate::engine::types::Side;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub symbol: String,
    pub side: Side, // Bid = Long, Ask = Short
    pub entry_price: f64,
    pub quantity: f64,
    pub cost_basis: f64,
    pub entry_fee: f64,
    pub entry_time: u64,
    pub trigger_ofi: f64,
    pub current_price: f64,
    pub unrealized_pnl: f64,
    pub return_pct: f64,

    // High-Aggression Trailing Profit Ratchet
    pub peak_price: f64,
    pub trailing_stop_price: Option<f64>,
    pub breakeven_locked: bool,
    pub ratchet_level: u32,
    #[serde(default = "default_order_type")]
    pub order_type: String,
}

fn default_order_type() -> String {
    "MAKER".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClosedTrade {
    pub symbol: String,
    pub side: Side,
    pub entry_price: f64,
    pub exit_price: f64,
    pub quantity: f64,
    pub gross_pnl: f64,
    pub fees: f64,
    pub pnl: f64, // net realized PnL after all fees
    pub pnl_pct: f64,
    pub duration_secs: u64,
    pub exit_reason: String,
    pub timestamp: u64,
    #[serde(default = "default_maker_taker")]
    pub maker_vs_taker: String,
}

fn default_maker_taker() -> String {
    "MAKER/MAKER".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaperPortfolioSummary {
    pub initial_balance: f64,
    pub available_cash: f64,
    pub total_equity: f64,
    pub total_realized_pnl: f64,
    pub total_unrealized_pnl: f64,
    pub total_trades: usize,
    pub winning_trades: usize,
    pub win_rate: f64,
    pub positions: Vec<Position>,
    pub position: Option<Position>,
    pub adaptive_regime: String,
    pub dynamic_tp_pct: f64,
    pub dynamic_sl_pct: f64,
    pub dynamic_ofi_threshold: f64,
    pub compounding_multiplier: f64,
    pub asset_weights: HashMap<String, f64>,
    pub peak_equity: f64,
    pub memory_persisted: bool,
    #[serde(default)]
    pub profit_factor: f64,
    #[serde(default)]
    pub avg_win: f64,
    #[serde(default)]
    pub avg_loss: f64,
    #[serde(default)]
    pub total_fees_paid: f64,
}

#[derive(Debug, Clone)]
pub enum TradeSignal {
    OpenLong { ofi: f64, price: f64 },
    OpenShort { ofi: f64, price: f64 },
    ClosePosition { reason: String, price: f64 },
}
