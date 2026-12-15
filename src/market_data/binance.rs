use std::time::Duration;
use futures_util::{SinkExt, StreamExt};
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
                .timeout(Duration::from_secs(8))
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

                        // Staggered initial snapshots for supported symbols to avoid bursting Pi Zero CPU/network
                        let symbols = self.symbols.clone();
                        let snapshot_tx = self.event_tx.clone();
                        let client = self.http_client.clone();
                        tokio::spawn(async move {
                            for sym in symbols {
                                sleep(Duration::from_millis(300)).await;
                                Self::fetch_and_dispatch_snapshot(&client, &sym, snapshot_tx.clone()).await;
                            }
                        });

                        // Read incoming WS messages
                        let (mut write, mut read) = ws_stream.split();
                        loop {
                            let msg_res = match tokio::time::timeout(Duration::from_secs(25), read.next()).await {
                                Ok(Some(msg)) => msg,
                                Ok(None) => {
                                    warn!("Binance WebSocket stream reached EOF");
                                    break;
                                }
                                Err(_) => {
                                    warn!("Binance WebSocket read timed out after 25s");
                                    break;
                                }
                            };

                            match msg_res {
                                Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => {
                                    self.process_ws_message(&text).await;
                                }
                                Ok(tokio_tungstenite::tungstenite::Message::Ping(payload)) => {
                                    if let Err(e) = write.send(tokio_tungstenite::tungstenite::Message::Pong(payload)).await {
                                        warn!("Failed to send Pong to Binance: {}", e);
                                        break;
                                    }
                                }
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
        let max_retries = 3;
        let mut delay = Duration::from_millis(500);

        for attempt in 1..=max_retries {
            info!("Fetching depth snapshot from Binance REST (attempt {}/{}): {}", attempt, max_retries, rest_url);
            match client.get(&rest_url).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        match resp.json::<BinanceRestDepth>().await {
                            Ok(snapshot) => {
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
                                return;
                            }
                            Err(e) => {
                                error!("Failed to deserialize Binance depth snapshot JSON for {}: {}", symbol, e);
                            }
                        }
                    } else if status.as_u16() == 429 || status.as_u16() == 418 {
                        warn!("Binance rate limit triggered (status {}), backing off for {:?}", status, delay * 2);
                        sleep(delay * 2).await;
                    } else {
                        error!("Binance REST returned error status {} for {}", status, symbol);
                    }
                }
                Err(e) => {
                    error!("Error fetching depth snapshot from REST for {} (attempt {}): {}", symbol, attempt, e);
                }
            }

            if attempt < max_retries {
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(4));
            }
        }
        error!("Exhausted all {} attempts fetching depth snapshot for {}", max_retries, symbol);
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

