use serde::{Deserialize, Serialize};
use crate::engine::types::TradeEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MarketEvent {
    Snapshot {
        symbol: String,
        last_update_id: u64,
        bids: Vec<(u64, u64)>,
        asks: Vec<(u64, u64)>,
        timestamp: u64,
    },
    DepthDelta {
        symbol: String,
        first_update_id: u64,
        final_update_id: u64,
        bids: Vec<(u64, u64)>,
        asks: Vec<(u64, u64)>,
        timestamp: u64,
    },
    Trade {
        symbol: String,
        trade: TradeEvent,
    },
    ConnectionStatus {
        symbol: Option<String>,
        connected: bool,
        message: String,
    },
}

#[derive(Debug, Deserialize)]
pub struct BinanceCombinedStream<T> {
    pub stream: String,
    pub data: T,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "e")]
pub enum BinanceWsPayload {
    #[serde(rename = "depthUpdate")]
    DepthUpdate {
        #[serde(rename = "E")]
        event_time: u64,
        #[serde(rename = "s")]
        symbol: String,
        #[serde(rename = "U")]
        first_update_id: u64,
        #[serde(rename = "u")]
        final_update_id: u64,
        #[serde(rename = "b")]
        bids: Vec<[String; 2]>,
        #[serde(rename = "a")]
        asks: Vec<[String; 2]>,
    },
    #[serde(rename = "trade")]
    Trade {
        #[serde(rename = "E")]
        event_time: u64,
        #[serde(rename = "s")]
        symbol: String,
        #[serde(rename = "t")]
        trade_id: u64,
        #[serde(rename = "p")]
        price: String,
        #[serde(rename = "q")]
        quantity: String,
        #[serde(rename = "m")]
        is_buyer_maker: bool,
        #[serde(rename = "T")]
        trade_time: u64,
    },
}

#[derive(Debug, Deserialize)]
pub struct BinanceRestDepth {
    #[serde(rename = "lastUpdateId")]
    pub last_update_id: u64,
    pub bids: Vec<[String; 2]>,
    pub asks: Vec<[String; 2]>,
}
