#![allow(dead_code)]

mod engine;
mod market_data;
mod news;
mod notifier;
mod server;
mod trading;

use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::time::{interval, interval_at, Instant};
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use engine::metrics::{MetricsCalculator, OrderBookMetrics};
use engine::orderbook::OrderBook;
use engine::types::{Side, TradeEvent};
use market_data::binance::{BinanceIngestor, SUPPORTED_SYMBOLS};
use market_data::sequencer::OrderBookSequencer;
use market_data::types::MarketEvent;
use notifier::TelegramNotifier;
use server::telemetry::{LevelDto, SymbolMarketDto, TelemetrySnapshot};
use trading::{PaperTradeAlert, PaperTrader};

struct SymbolEngine {
    symbol: String,
    book: OrderBook,
    sequencer: OrderBookSequencer,
    metrics_calc: MetricsCalculator,
    recent_trades: VecDeque<TradeEvent>,
    snapshot_loaded: bool,
}

impl SymbolEngine {
    fn new(symbol: &str) -> Self {
        Self {
            symbol: symbol.to_string(),
            book: OrderBook::new(symbol),
            sequencer: OrderBookSequencer::new(),
            metrics_calc: MetricsCalculator::new(),
            recent_trades: VecDeque::with_capacity(64),
            snapshot_loaded: false,
        }
    }
}

#[tokio::main]
async fn main() {
    load_env();

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(tracing_subscriber::fmt::layer())
        .init();

    if std::env::args().any(|a| a == "--dry-run") {
        match PaperTrader::dry_run_self_test() {
            Ok(()) => return,
            Err(e) => {
                eprintln!("Dry-run self-test failed: {}", e);
                std::process::exit(1);
            }
        }
    }

    info!("===========================================================");
    info!("   KAIROS: HIGH-PERFORMANCE RUST MARKET INTELLIGENCE      ");
    info!("   Multi-Asset: BTC, ETH, SOL, DOGE | $100 Validation Port ");
    info!("===========================================================");

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<MarketEvent>(30_000);

    let symbols: Vec<String> = SUPPORTED_SYMBOLS.iter().map(|s| s.to_string()).collect();
    let mut symbol_engines: HashMap<String, SymbolEngine> = HashMap::new();
    for sym in &symbols {
        symbol_engines.insert(sym.clone(), SymbolEngine::new(sym));
    }

    let initial_metrics = OrderBookMetrics {
        best_bid: None,
        best_ask: None,
        mid_price: None,
        micro_price: None,
        spread: None,
        spread_bps: None,
        ofi_normalized: 0.0,
        ofi_trend: 0.0,
        ofi_slow: 0.0,
        ofi_slow_60: 0.0,
        raw_ofi: 0.0,
        bid_depth_10: 0.0,
        ask_depth_10: 0.0,
        bid_depth_20: 0.0,
        ask_depth_20: 0.0,
        depth_imbalance_ratio: 0.5,
        total_bid_levels: 0,
        total_ask_levels: 0,
        atr_15m: None,
        vwap_1h: None,
        ema_20_15m: None,
        ema_50_15m: None,
        ema_macro: None,
        timestamp: 0,
    };

    let filters = trading::filters::fetch_filters(&symbols).await;
    let mut paper_trader = PaperTrader::load_or_new(filters);

    // Defensive news circuit breaker: fail-closed until the corpus loads.
    let (news_tx, news_rx) =
        tokio::sync::watch::channel(news::ingest::NewsDirective::fail_closed());
    let corpus_path = std::env::var("NEWS_KEYWORDS_PATH")
        .unwrap_or_else(|_| "news-corpus/keywords.txt".to_string());
    tokio::spawn(news::ingest::run_ingest(corpus_path, news_tx));
    let boot_now = chrono::Utc::now().timestamp_millis() as u64;
    let initial_portfolio = paper_trader.summary(boot_now);

    let initial_snapshot = TelemetrySnapshot {
        symbol: "BTCUSDT".into(),
        metrics: initial_metrics,
        bids: Vec::new(),
        asks: Vec::new(),
        recent_trades: Vec::new(),
        portfolio: initial_portfolio.clone(),
        symbols: HashMap::new(),
        connection_status: "Initializing Multi-Asset Engine...".into(),
        events_per_sec: 0,
        timestamp: 0,
    };

    let (snapshot_tx, snapshot_rx) = tokio::sync::watch::channel(initial_snapshot);
    let (reset_tx, mut reset_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    let server_port = 3000;
    tokio::spawn(server::start_server(server_port, snapshot_rx, reset_tx));

    let notifier = TelegramNotifier::new();
    notifier.notify_online(SUPPORTED_SYMBOLS, &initial_portfolio);

    let ingestor = BinanceIngestor::new(symbols.clone(), event_tx);
    ingestor.start();

    let mut connection_status = "Connecting to Binance multi-stream...".to_string();
    let mut ticker = interval(Duration::from_millis(50));
    // Hourly concise P&L report (fires every 3600 seconds)
    let mut hourly_ticker = interval_at(Instant::now() + Duration::from_secs(3600), Duration::from_secs(3600));
    let mut last_hourly_realized_pnl: f64 = initial_portfolio.total_realized_pnl;

    let mut event_count: u64 = 0;
    let mut last_rate_check = std::time::Instant::now();
    let mut events_per_sec: u64 = 0;
    let mut last_tick_instant = Instant::now();
    let mut last_watchdog_ping = Instant::now();

    info!("Multi-Asset Engine running. Serving telemetry on http://localhost:{}", server_port);
    sd_notify("READY=1");

    loop {
        tokio::select! {
            Some(event) = event_rx.recv() => {
                event_count += 1;

                match &event {
                    MarketEvent::Snapshot { .. } | MarketEvent::DepthDelta { .. } | MarketEvent::Trade { .. } => {
                        last_tick_instant = Instant::now();
                        if last_watchdog_ping.elapsed() >= Duration::from_secs(5) {
                            sd_notify("WATCHDOG=1");
                            last_watchdog_ping = Instant::now();
                        }
                    }
                    _ => {}
                }

                match event {
                    MarketEvent::Snapshot { symbol, last_update_id, bids, asks, timestamp } => {
                        if let Some(engine) = symbol_engines.get_mut(&symbol) {
                            info!("Applying initial book snapshot for {}: last_update_id={}", symbol, last_update_id);
                            engine.book.load_snapshot(last_update_id, &bids, &asks, timestamp);
                            engine.snapshot_loaded = true;
                            let verified_deltas = engine.sequencer.apply_snapshot(last_update_id);
                            for delta in verified_deltas {
                                apply_verified_delta(&mut engine.book, delta);
                            }
                        }
                    }

                    delta @ MarketEvent::DepthDelta { .. } => {
                        if let MarketEvent::DepthDelta { ref symbol, .. } = delta {
                            if let Some(engine) = symbol_engines.get_mut(symbol) {
                                if let Some(valid_delta) = engine.sequencer.validate_live_delta(delta) {
                                    apply_verified_delta(&mut engine.book, valid_delta);
                                }
                            }
                        }
                    }

                    MarketEvent::Trade { symbol, trade } => {
                        if let Some(engine) = symbol_engines.get_mut(&symbol) {
                            engine.recent_trades.push_front(trade);
                            if engine.recent_trades.len() > 50 {
                                engine.recent_trades.pop_back();
                            }
                        }
                    }

                    MarketEvent::ConnectionStatus { connected, message, .. } => {
                        connection_status = message;
                        if !connected {
                            for engine in symbol_engines.values_mut() {
                                engine.sequencer.reset();
                            }
                        }
                    }
                }
            }

            Some(_) = reset_rx.recv() => {
                paper_trader.reset_session();
                let summary = paper_trader.summary(chrono::Utc::now().timestamp_millis() as u64);
                info!(
                    "🔄 SESSION RESET PUBLISHED: equity=${:.2} | trades={} | validation={}/{}",
                    summary.total_equity, summary.total_trades, summary.validation_trades, summary.validation_target
                );
            }

            // Hourly PnL Report Dispatcher (zero per-trade spam)
            _ = hourly_ticker.tick() => {
                let mut summary = paper_trader.summary(chrono::Utc::now().timestamp_millis() as u64);
                summary.last_tick_age_sec = last_tick_instant.elapsed().as_secs();
                let hourly_delta = summary.total_realized_pnl - last_hourly_realized_pnl;
                last_hourly_realized_pnl = summary.total_realized_pnl;
                info!(
                    "HOURLY REPORT TRIGGER: Equity=${:.2} | Realized=${:+.2} | HourlyDelta=${:+.2} | Regime={}",
                    summary.total_equity, summary.total_realized_pnl, hourly_delta, summary.adaptive_regime
                );
                notifier.notify_hourly_report(&summary, hourly_delta);
            }

            _ = ticker.tick() => {
                let elapsed = last_rate_check.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    events_per_sec = (event_count as f64 / elapsed.as_secs_f64()) as u64;
                    event_count = 0;
                    last_rate_check = std::time::Instant::now();
                }

                let now = chrono::Utc::now().timestamp_millis() as u64;

                // Refresh external (news) circuit-breaker gates before entries.
                let directive = news_rx.borrow().clone();
                paper_trader.set_external_halt(directive.halt_entries);
                for sym in &symbols {
                    paper_trader.set_symbol_blocked(sym, directive.blocked_symbols.contains(sym));
                }

                let mut symbols_dto: HashMap<String, SymbolMarketDto> = HashMap::new();

                for sym in &symbols {
                    if let Some(engine) = symbol_engines.get_mut(sym) {
                        let metrics = engine.metrics_calc.compute(&mut engine.book, &engine.recent_trades, now);

                        // Update paper trader and process alerts internally without Telegram spam
                        if let Some(alert) = paper_trader.update(sym, &metrics, &engine.book, &engine.recent_trades, now) {
                            match alert {
                                PaperTradeAlert::Entered {
                                    symbol, side, entry_price, quantity, trigger_ofi, fee, order_type, maker_vs_taker,
                                } => {
                                    info!(
                                        "EXECUTION: Entered {:?} on {} at ${:.4} (Qty: {:.8}, OFI: {:.3}, Fee: ${:.4}, {} / {})",
                                        side, symbol, entry_price, quantity, trigger_ofi, fee, order_type, maker_vs_taker
                                    );
                                }
                                PaperTradeAlert::Exited {
                                    symbol,
                                    side,
                                    entry_price,
                                    exit_price,
                                    quantity,
                                    pnl,
                                    pnl_pct,
                                    fees,
                                    net_pnl,
                                    duration_secs,
                                    exit_reason,
                                    maker_vs_taker,
                                    new_balance,
                                    remaining_quantity,
                                    partial,
                                } => {
                                    info!(
                                        "EXECUTION: Closed {:?} on {} at ${:.4} (Entry: ${:.4}, Qty: {:.8}, Net: ${:+.2} [{:+.2}%], Fees: ${:.4}, {}s, Cash: ${:.2}, Remaining: {:.8}, Partial: {}, {} ) | {}",
                                        side, symbol, exit_price, entry_price, quantity, net_pnl, pnl_pct, fees, duration_secs, new_balance, remaining_quantity, partial, maker_vs_taker, exit_reason
                                    );
                                    let _ = pnl;
                                }
                                PaperTradeAlert::PartialExit {
                                    symbol,
                                    side,
                                    quantity,
                                    exit_price,
                                    pnl,
                                    pnl_pct,
                                    exit_reason,
                                    remaining_quantity,
                                } => {
                                    info!(
                                        "EXECUTION: Partial {:?} on {} closed {:.8} at ${:.4} (Net: ${:+.2} [{:+.2}%], Runner: {:.8}) | {}",
                                        side, symbol, quantity, exit_price, pnl, pnl_pct, remaining_quantity, exit_reason
                                    );
                                }
                            }
                        }

                        let (raw_bids, raw_asks) = engine.book.get_depth_levels(15);
                        let mut bids_dto = Vec::with_capacity(raw_bids.len());
                        let mut cum_bid = 0.0;
                        for b in raw_bids {
                            let q = b.qty_f64();
                            cum_bid += q;
                            bids_dto.push(LevelDto {
                                price: b.price_f64(),
                                quantity: q,
                                cumulative_quantity: cum_bid,
                            });
                        }

                        let mut asks_dto = Vec::with_capacity(raw_asks.len());
                        let mut cum_ask = 0.0;
                        for a in raw_asks {
                            let q = a.qty_f64();
                            cum_ask += q;
                            asks_dto.push(LevelDto {
                                price: a.price_f64(),
                                quantity: q,
                                cumulative_quantity: cum_ask,
                            });
                        }

                        symbols_dto.insert(sym.clone(), SymbolMarketDto {
                            symbol: sym.clone(),
                            metrics,
                            bids: bids_dto,
                            asks: asks_dto,
                            recent_trades: engine.recent_trades.iter().cloned().collect(),
                        });
                    }
                }

                let primary_sym = "BTCUSDT";
                let primary_market = symbols_dto.get(primary_sym);

                let (p_metrics, p_bids, p_asks, p_trades) = if let Some(m) = primary_market {
                    (m.metrics.clone(), m.bids.clone(), m.asks.clone(), m.recent_trades.clone())
                } else {
                    (
                        OrderBookMetrics {
                            best_bid: None,
                            best_ask: None,
                            mid_price: None,
                            micro_price: None,
                            spread: None,
                            spread_bps: None,
                            ofi_normalized: 0.0,
                            ofi_trend: 0.0,
                            ofi_slow: 0.0,
                            ofi_slow_60: 0.0,
                            raw_ofi: 0.0,
                            bid_depth_10: 0.0,
                            ask_depth_10: 0.0,
                            bid_depth_20: 0.0,
                            ask_depth_20: 0.0,
                            depth_imbalance_ratio: 0.5,
                            total_bid_levels: 0,
                            total_ask_levels: 0,
                            atr_15m: None,
                            vwap_1h: None,
                            ema_20_15m: None,
                            ema_50_15m: None,
                            ema_macro: None,
                            timestamp: now,
                        },
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )
                };

                let snapshot = TelemetrySnapshot {
                    symbol: primary_sym.into(),
                    metrics: p_metrics,
                    bids: p_bids,
                    asks: p_asks,
                    recent_trades: p_trades,
                    portfolio: {
                        let mut p = paper_trader.summary(now);
                        p.last_tick_age_sec = last_tick_instant.elapsed().as_secs();
                        p
                    },
                    symbols: symbols_dto,
                    connection_status: connection_status.clone(),
                    events_per_sec,
                    timestamp: now,
                };

                let _ = snapshot_tx.send(snapshot);
            }
        }
    }
}

#[inline]
fn apply_verified_delta(book: &mut OrderBook, delta: MarketEvent) {
    if let MarketEvent::DepthDelta { bids, asks, timestamp, .. } = delta {
        for (price, qty) in bids {
            book.apply_l2_update(Side::Bid, price, qty, timestamp);
        }
        for (price, qty) in asks {
            book.apply_l2_update(Side::Ask, price, qty, timestamp);
        }
    }
}

fn load_env() {
    if let Ok(content) = std::fs::read_to_string(".env") {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                std::env::set_var(k.trim(), v.trim());
            }
        }
    }
}

fn sd_notify(state: &str) {
    if let Ok(sock_path) = std::env::var("NOTIFY_SOCKET") {
        if let Ok(socket) = std::os::unix::net::UnixDatagram::unbound() {
            if let Some(path) = sock_path.strip_prefix('@') {
                #[cfg(target_os = "linux")]
                {
                    use std::os::linux::net::SocketAddrExt;
                    if let Ok(addr) = std::os::unix::net::SocketAddr::from_abstract_name(path.as_bytes()) {
                        if socket.connect_addr(&addr).is_ok() {
                            let _ = socket.send(state.as_bytes());
                            return;
                        }
                    }
                }
            }
            let _ = socket.send_to(state.as_bytes(), &sock_path);
        }
    }
}
