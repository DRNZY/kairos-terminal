use std::time::Duration;
use futures_util::StreamExt;
use reqwest::Client as HttpClient;
use tokio::sync::mpsc::Sender;
use tokio::time::sleep;
use tokio_tungstenite::connect_async;
use tracing::{error, info, warn};

use crate::engine::types::{parse_price, parse_qty, TradeEvent};
use super::types::{BinanceCombinedStream, BinanceRestDepth, BinanceWsPayload, MarketEvent};
pub const SUPPORTED_SYMBOLS: &[&str] = &["BTCUSDT", "ETHUSDT", "SOLUSDT", "DOGEUSDT"];

pub struct BinanceIngestor {
    symbols: Vec<String>,
    event_tx: Sender<MarketEvent>,
    http_client: HttpClient,
}

impl BinanceIngestor {
    pub fn new(symbols: Vec<String>, event_tx: Sender<MarketEvent>) -> Self {
        Self {
            symbols,
            event_tx,
            http_client: HttpClient::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
        }
    }

    fn build_ws_stream_url(&self) -> String {
        let streams = self.symbols
            .iter()
            .map(|s| format!("{}@depth@100ms/{}@trade", s.to_lowercase(), s.to_lowercase()))
            .collect::<Vec<_>>()
            .join("/");
        format!("wss://stream.binance.com:9443/stream?streams={}", streams)
    }

    /// Spawns the main asynchronous ingestion supervisor loop.
    pub fn start(self) {
        tokio::spawn(async move {
            let mut backoff = Duration::from_millis(500);
            let mut failed_attempts = 0;
            let stream_url = self.build_ws_stream_url();

            loop {
                info!("Connecting to Binance Multi-Asset Stream: {}", stream_url);
                let _ = self.event_tx.send(MarketEvent::ConnectionStatus {
                    symbol: None,
                    connected: false,
                    message: "Connecting to Binance multi-stream...".into(),
                }).await;

                match connect_async(&stream_url).await {
                    Ok((ws_stream, _response)) => {
                        info!("Connected to Binance Multi-Asset WebSocket stream!");
                        failed_attempts = 0;
                        backoff = Duration::from_millis(500);

                        let _ = self.event_tx.send(MarketEvent::ConnectionStatus {
                            symbol: None,
                            connected: true,
                            message: "Connected to Binance Live Multi-Stream".into(),
                        }).await;

                        // Fetch initial snapshots for all supported symbols concurrently
                        for sym in &self.symbols {
                            let snapshot_tx = self.event_tx.clone();
                            let client = self.http_client.clone();
                            let sym_clone = sym.clone();
                            tokio::spawn(async move {
                                sleep(Duration::from_millis(150)).await;
                                Self::fetch_and_dispatch_snapshot(&client, &sym_clone, snapshot_tx).await;
                            });
                        }

                        // Read incoming WS messages
                        let (_, mut read) = ws_stream.split();
                        while let Some(msg_res) = read.next().await {
                            match msg_res {
                                Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => {
                                    self.process_ws_message(&text).await;
                                }
                                Ok(tokio_tungstenite::tungstenite::Message::Ping(_)) => {}
                                Ok(tokio_tungstenite::tungstenite::Message::Close(_)) => {
                                    warn!("Binance WebSocket sent Close frame");
                                    break;
                                }
                                Err(e) => {
                                    error!("WebSocket read error: {}", e);
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(e) => {
                        failed_attempts += 1;
                        error!("Failed to connect to Binance WebSocket: {}. Attempt {}", e, failed_attempts);

                        if failed_attempts >= 3 {
                            warn!("Activating synthetic multi-asset orderbook simulation engine...");
                            self.run_synthetic_generator().await;
                            return;
                        }
                    }
                }

                warn!("Reconnecting to Binance in {:?}", backoff);
                sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        });
    }

    async fn process_ws_message(&self, text: &str) {
        if let Ok(stream_msg) = serde_json::from_str::<BinanceCombinedStream<BinanceWsPayload>>(text) {
            match stream_msg.data {
                BinanceWsPayload::DepthUpdate {
                    symbol,
                    event_time,
                    first_update_id,
                    final_update_id,
                    bids,
                    asks,
                } => {
                    let parsed_bids = parse_level_tuples(&bids);
                    let parsed_asks = parse_level_tuples(&asks);

                    let _ = self.event_tx.send(MarketEvent::DepthDelta {
                        symbol,
                        first_update_id,
                        final_update_id,
                        bids: parsed_bids,
                        asks: parsed_asks,
                        timestamp: event_time,
                    }).await;
                }
                BinanceWsPayload::Trade {
                    symbol,
                    trade_id,
                    price,
                    quantity,
                    is_buyer_maker,
                    trade_time,
                    ..
                } => {
                    if let (Some(p), Some(q)) = (parse_price(&price), parse_qty(&quantity)) {
                        let _ = self.event_tx.send(MarketEvent::Trade {
                            symbol: symbol.clone(),
                            trade: TradeEvent {
                                symbol,
                                trade_id,
                                price: p,
                                quantity: q,
                                is_buyer_maker,
                                timestamp: trade_time,
                            },
                        }).await;
                    }
                }
            }
        }
    }

    async fn fetch_and_dispatch_snapshot(client: &HttpClient, symbol: &str, event_tx: Sender<MarketEvent>) {
        let rest_url = format!("https://api.binance.com/api/v3/depth?symbol={}&limit=1000", symbol);
        info!("Fetching depth snapshot from Binance REST: {}", rest_url);
        match client.get(&rest_url).send().await {
            Ok(resp) => {
                if let Ok(snapshot) = resp.json::<BinanceRestDepth>().await {
                    let parsed_bids = parse_level_tuples(&snapshot.bids);
                    let parsed_asks = parse_level_tuples(&snapshot.asks);
                    let now = chrono::Utc::now().timestamp_millis() as u64;

                    info!(
                        "Snapshot fetched successfully: symbol={}, lastUpdateId={}, bids={}, asks={}",
                        symbol,
                        snapshot.last_update_id,
                        parsed_bids.len(),
                        parsed_asks.len()
                    );

                    let _ = event_tx.send(MarketEvent::Snapshot {
                        symbol: symbol.to_string(),
                        last_update_id: snapshot.last_update_id,
                        bids: parsed_bids,
                        asks: parsed_asks,
                        timestamp: now,
                    }).await;
                } else {
                    error!("Failed to deserialize Binance depth snapshot JSON for {}", symbol);
                }
            }
            Err(e) => {
                error!("Error fetching depth snapshot from REST for {}: {}", symbol, e);
            }
        }
    }

    /// Autonomous high-frequency multi-asset simulation fallback.
    async fn run_synthetic_generator(&self) {
        let _ = self.event_tx.send(MarketEvent::ConnectionStatus {
            symbol: None,
            connected: true,
            message: "Simulation Mode: Autonomous Multi-Asset Engine".into(),
        }).await;

        let now = chrono::Utc::now().timestamp_millis() as u64;

        // Base prices for symbols in 100_000 ticks ($0.00001 precision)
        let asset_bases: [(&str, u64); 4] = [
            ("BTCUSDT", 76_500 * 100_000),
            ("ETHUSDT", 2_230 * 100_000),
            ("SOLUSDT", 95 * 100_000),
            ("DOGEUSDT", 15_200), // $0.15200
        ];

        for (sym, base_p) in &asset_bases {
            let mut bids = Vec::new();
            let mut asks = Vec::new();
            let step = (base_p / 1000).max(10);
            for i in 1..=100 {
                let p_bid = base_p.saturating_sub(i * step);
                let p_ask = base_p.saturating_add(i * step);
                let q_bid = (10_000 + (i * 1234) % 80_000) as u64;
                let q_ask = (10_000 + (i * 1543) % 80_000) as u64;
                bids.push((p_bid, q_bid));
                asks.push((p_ask, q_ask));
            }

            let _ = self.event_tx.send(MarketEvent::Snapshot {
                symbol: sym.to_string(),
                last_update_id: 1000,
                bids,
                asks,
                timestamp: now,
            }).await;
        }

        let mut seq = 1001;
        let mut trade_id = 1;

        loop {
            sleep(Duration::from_millis(50)).await;
            let ts = chrono::Utc::now().timestamp_millis() as u64;

            for (sym, base_p) in &asset_bases {
                let step = (base_p / 1000).max(10);
                let jitter: i64 = (ts % 7) as i64 - 3;
                let mid = (*base_p as i64 + jitter * (step as i64)).max(100) as u64;

                let mut delta_bids = Vec::new();
                let mut delta_asks = Vec::new();

                for i in 1..=10 {
                    let p_bid = mid.saturating_sub(i * step);
                    let p_ask = mid.saturating_add(i * step);
                    let q_bid = (10_000 + ((ts + i as u64 * 37) % 50_000)) as u64;
                    let q_ask = (10_000 + ((ts + i as u64 * 53) % 50_000)) as u64;
                    delta_bids.push((p_bid, q_bid));
                    delta_asks.push((p_ask, q_ask));
                }

                let _ = self.event_tx.send(MarketEvent::DepthDelta {
                    symbol: sym.to_string(),
                    first_update_id: seq,
                    final_update_id: seq,
                    bids: delta_bids,
                    asks: delta_asks,
                    timestamp: ts,
                }).await;

                if ts % 3 == 0 {
                    trade_id += 1;
                    let is_sell = ts % 2 == 0;
                    let trade_p = if is_sell { mid.saturating_sub(step) } else { mid.saturating_add(step) };
                    let trade_q = (10_000 + (ts % 20_000)) as u64;
                    let _ = self.event_tx.send(MarketEvent::Trade {
                        symbol: sym.to_string(),
                        trade: TradeEvent {
                            symbol: sym.to_string(),
                            trade_id,
                            price: trade_p,
                            quantity: trade_q,
                            is_buyer_maker: is_sell,
                            timestamp: ts,
                        },
                    }).await;
                }
            }
            seq += 1;
        }
    }
}

fn parse_level_tuples(raw_levels: &[[String; 2]]) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(raw_levels.len());
    for item in raw_levels {
        if let (Some(p), Some(q)) = (parse_price(&item[0]), parse_qty(&item[1])) {
            out.push((p, q));
        }
    }
    out
}

