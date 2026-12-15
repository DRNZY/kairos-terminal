use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use serde_json::{json, Value};

use super::types::ClosedTrade;

/// Append-only JSONL trade journal. One JSON object per line; the file is
/// never truncated by this writer. Write failures are returned to the caller
/// (the trader logs and continues — a broken journal must never kill trading).
pub struct TradeJournal {
    path: PathBuf,
}

impl TradeJournal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn append_event(&self, event: &Value) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(file, "{event}")?;
        Ok(())
    }
}

pub fn entry_event(
    symbol: &str,
    side: &str,
    entry_price: f64,
    quantity: f64,
    notional_usd: f64,
    entry_fee: f64,
    trigger_ofi: f64,
    regime: &str,
    ts_ms: u64,
) -> Value {
    json!({
        "event": "entry",
        "symbol": symbol,
        "side": side,
        "entry_price": entry_price,
        "quantity": quantity,
        "notional_usd": notional_usd,
        "entry_fee": entry_fee,
        "trigger_ofi": trigger_ofi,
        "regime": regime,
        "ts_ms": ts_ms,
    })
}

pub fn exit_event(closed: &ClosedTrade, trigger_ofi: f64, regime: &str) -> Value {
    json!({
        "event": "exit",
        "symbol": closed.symbol,
        "side": format!("{:?}", closed.side),
        "entry_price": closed.entry_price,
        "exit_price": closed.exit_price,
        "quantity": closed.quantity,
        "gross_pnl": closed.gross_pnl,
        "fees": closed.fees,
        "net_pnl": closed.net_pnl,
        "pnl_pct": closed.pnl_pct,
        "duration_secs": closed.duration_secs,
        "exit_reason": closed.exit_reason,
        "maker_vs_taker": closed.maker_vs_taker,
        "partial": closed.partial,
        "trigger_ofi": trigger_ofi,
        "regime": regime,
        "ts_ms": closed.timestamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_path(tag: &str) -> PathBuf {
        let mut p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        p.push(format!("kairos-journal-{}-{}.jsonl", tag, std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    fn sample_closed() -> ClosedTrade {
        ClosedTrade {
            symbol: "ETHUSDT".to_string(),
            side: crate::engine::types::Side::Bid,
            entry_price: 3000.0,
            exit_price: 3010.0,
            quantity: 0.01,
            gross_pnl: 0.10,
            fees: 0.02,
            pnl: 0.08,
            net_pnl: 0.08,
            pnl_pct: 0.27,
            duration_secs: 240,
            exit_reason: "PARTIAL_TP".to_string(),
            maker_vs_taker: "MAKER_ENTRY/MAKER_EXIT".to_string(),
            partial: true,
            timestamp: 1_700_000_000_000,
        }
    }

    #[test]
    fn append_writes_one_json_object_per_line() {
        let path = tmp_path("lines");
        let j = TradeJournal::new(&path);
        j.append_event(&json!({"a": 1})).unwrap();
        j.append_event(&json!({"b": 2})).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let v: Value = serde_json::from_str(line).unwrap();
            assert!(v.is_object());
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn append_never_truncates_across_instances() {
        let path = tmp_path("append");
        TradeJournal::new(&path).append_event(&json!({"n": 1})).unwrap();
        TradeJournal::new(&path).append_event(&json!({"n": 2})).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn entry_event_carries_required_fields() {
        let v = entry_event("BTCUSDT", "LONG", 50000.0, 0.001, 50.0, 0.01, 0.45, "HIGH_ALPHA_CONVICTION", 123);
        assert_eq!(v["event"], "entry");
        assert_eq!(v["symbol"], "BTCUSDT");
        assert_eq!(v["side"], "LONG");
        assert_eq!(v["entry_price"], 50000.0);
        assert_eq!(v["quantity"], 0.001);
        assert_eq!(v["notional_usd"], 50.0);
        assert_eq!(v["entry_fee"], 0.01);
        assert_eq!(v["trigger_ofi"], 0.45);
        assert_eq!(v["regime"], "HIGH_ALPHA_CONVICTION");
        assert_eq!(v["ts_ms"], 123);
    }

    #[test]
    fn exit_event_carries_required_fields() {
        let closed = sample_closed();
        let v = exit_event(&closed, 0.4, "HIGH_ALPHA_CONVICTION");
        assert_eq!(v["event"], "exit");
        assert_eq!(v["symbol"], "ETHUSDT");
        assert_eq!(v["exit_reason"], "PARTIAL_TP");
        assert_eq!(v["net_pnl"], 0.08);
        assert_eq!(v["fees"], 0.02);
        assert_eq!(v["maker_vs_taker"], "MAKER_ENTRY/MAKER_EXIT");
        assert_eq!(v["partial"], true);
        assert_eq!(v["duration_secs"], 240);
        assert_eq!(v["trigger_ofi"], 0.4);
    }
}
