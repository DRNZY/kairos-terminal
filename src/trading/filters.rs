use std::collections::HashMap;
use std::time::Duration;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SymbolFilters {
    pub step_size: f64,
    pub min_notional: f64,
    pub tick_size: f64,
    pub min_qty: f64,
}

impl Default for SymbolFilters {
    fn default() -> Self {
        Self {
            step_size: 0.0001,
            min_notional: 5.0,
            tick_size: 0.01,
            min_qty: 0.0001,
        }
    }
}

pub fn default_filters(symbol: &str) -> SymbolFilters {
    match symbol {
        "BTCUSDT" => SymbolFilters {
            step_size: 0.00001,
            min_notional: 5.0,
            tick_size: 0.01,
            min_qty: 0.00001,
        },
        "ETHUSDT" => SymbolFilters {
            step_size: 0.0001,
            min_notional: 5.0,
            tick_size: 0.01,
            min_qty: 0.0001,
        },
        "SOLUSDT" => SymbolFilters {
            step_size: 0.001,
            min_notional: 5.0,
            tick_size: 0.01,
            min_qty: 0.001,
        },
        "DOGEUSDT" => SymbolFilters {
            step_size: 1.0,
            min_notional: 5.0,
            tick_size: 0.00001,
            min_qty: 1.0,
        },
        _ => SymbolFilters::default(),
    }
}

impl SymbolFilters {
    /// Floor a quantity to the exchange step size without floating point drift.
    pub fn round_qty_down(&self, qty: f64) -> f64 {
        if self.step_size <= 0.0 {
            return qty;
        }
        let steps = (qty / self.step_size).floor();
        let rounded = steps * self.step_size;
        let decimals = self.step_size.log10().abs().ceil() as i32;
        let factor = 10f64.powi(decimals);
        (rounded * factor).round() / factor
    }

    /// Round a price to the exchange tick size.
    pub fn round_price(&self, price: f64) -> f64 {
        if self.tick_size <= 0.0 {
            return price;
        }
        let ticks = (price / self.tick_size).round();
        let rounded = ticks * self.tick_size;
        let decimals = self.tick_size.log10().abs().ceil() as i32;
        let factor = 10f64.powi(decimals);
        (rounded * factor).round() / factor
    }

    pub fn meets_min_notional(&self, qty: f64, price: f64) -> bool {
        qty * price >= self.min_notional
    }

    /// Return the rounded close quantity if BOTH the partial and remaining runner
    /// satisfy minNotional after stepSize rounding. Otherwise return None and let
    /// the caller fall back to BE-lock + trailing management.
    pub fn split_quantity(&self, qty: f64, price: f64, fraction: f64) -> Option<f64> {
        let close_qty = self.round_qty_down(qty * fraction);
        let remaining = qty - close_qty;
        if close_qty <= 0.0 || remaining <= 0.0 {
            return None;
        }
        if !self.meets_min_notional(close_qty, price) || !self.meets_min_notional(remaining, price) {
            return None;
        }
        Some(close_qty)
    }
}

/// Fetch live Binance Spot exchange filters, falling back to conservative static
/// defaults if the endpoint is unavailable. Called once at engine startup.
pub async fn fetch_filters(symbols: &[String]) -> HashMap<String, SymbolFilters> {
    let mut map: HashMap<String, SymbolFilters> =
        symbols.iter().map(|s| (s.clone(), default_filters(s))).collect();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_default();

    for sym in symbols {
        let url = format!("https://api.binance.com/api/v3/exchangeInfo?symbol={}", sym);
        match client.get(&url).send().await {
            Ok(resp) => match resp.json::<serde_json::Value>().await {
                Ok(json) => {
                    if let Some(first) = json
                        .get("symbols")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                    {
                        let mut f = default_filters(sym);
                        if let Some(filters) = first.get("filters").and_then(|v| v.as_array()) {
                            for flt in filters {
                                match flt.get("filterType").and_then(|v| v.as_str()) {
                                    Some("PRICE_FILTER") => {
                                        if let Some(v) = flt
                                            .get("tickSize")
                                            .and_then(|v| v.as_str())
                                            .and_then(|s| s.parse::<f64>().ok())
                                        {
                                            f.tick_size = v;
                                        }
                                    }
                                    Some("LOT_SIZE") => {
                                        if let Some(v) = flt
                                            .get("stepSize")
                                            .and_then(|v| v.as_str())
                                            .and_then(|s| s.parse::<f64>().ok())
                                        {
                                            f.step_size = v;
                                        }
                                        if let Some(v) = flt
                                            .get("minQty")
                                            .and_then(|v| v.as_str())
                                            .and_then(|s| s.parse::<f64>().ok())
                                        {
                                            f.min_qty = v;
                                        }
                                    }
                                    Some("NOTIONAL") | Some("MIN_NOTIONAL") => {
                                        if let Some(v) = flt
                                            .get("minNotional")
                                            .and_then(|v| v.as_str())
                                            .and_then(|s| s.parse::<f64>().ok())
                                        {
                                            f.min_notional = v;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        info!(
                            "📐 EXCHANGE FILTERS {}: step={} minNotional={} tick={}",
                            sym, f.step_size, f.min_notional, f.tick_size
                        );
                        map.insert(sym.clone(), f);
                    }
                }
                Err(e) => warn!("Failed to parse exchangeInfo for {}: {}", sym, e),
            },
            Err(e) => warn!("Failed to fetch exchangeInfo for {}: {}", sym, e),
        }
    }
    map
}
