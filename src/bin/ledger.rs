//! ledger: merge `closed_trades` from Kairos portfolio-state snapshots into a
//! single append-only JSONL ledger and print an expectancy / profit-factor
//! report (per file, combined, by symbol, by exit reason) with a deterministic
//! bootstrap 95% CI for mean expectancy.
//!
//! Usage: ledger <state.json>... --out <ledger.jsonl>
//!
//! Each output line is the original trade object plus:
//!   run_index    index of the input file (0-based, in argument order)
//!   net_pnl      `net_pnl` if present, else `pnl`, else `gross_pnl - fees`
//!   hold_secs    `duration_secs` (0 if absent)
//!   notional_usd quantity * entry_price
//!   fee_bps      fees / notional_usd * 10000 (0 when notional is 0)

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::process::exit;

const BOOTSTRAP_RESAMPLES: usize = 2000;
const BOOTSTRAP_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

// ---------------------------------------------------------------------------
// Normalized trade
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Trade {
    run_index: usize,
    symbol: String,
    side: String,
    exit_reason: String,
    gross_pnl: f64,
    fees: f64,
    net_pnl: f64,
    hold_secs: f64,
    notional_usd: f64,
    fee_bps: f64,
    /// Original trade object, retained verbatim for the JSONL output.
    raw: Map<String, Value>,
}

fn get_f64(obj: &Map<String, Value>, key: &str) -> Option<f64> {
    obj.get(key).and_then(|v| v.as_f64())
}

fn fee_bps(fees: f64, notional_usd: f64) -> f64 {
    if notional_usd > 0.0 {
        fees / notional_usd * 10_000.0
    } else {
        0.0
    }
}

fn normalize_trade(raw: &Value, run_index: usize) -> Option<Trade> {
    let obj = raw.as_object()?.clone();

    let net_pnl = get_f64(&obj, "net_pnl")
        .or_else(|| get_f64(&obj, "pnl"))
        .or_else(|| {
            let gross = get_f64(&obj, "gross_pnl")?;
            Some(gross - get_f64(&obj, "fees").unwrap_or(0.0))
        })
        .unwrap_or(0.0);

    let hold_secs = get_f64(&obj, "duration_secs")
        .or_else(|| get_f64(&obj, "hold_secs"))
        .unwrap_or(0.0);

    let quantity = get_f64(&obj, "quantity").unwrap_or(0.0);
    let entry_price = get_f64(&obj, "entry_price").unwrap_or(0.0);
    let notional_usd = quantity * entry_price;
    let fees = get_f64(&obj, "fees").unwrap_or(0.0);

    Some(Trade {
        run_index,
        symbol: obj
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        side: obj
            .get("side")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        exit_reason: obj
            .get("exit_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        gross_pnl: get_f64(&obj, "gross_pnl").unwrap_or(0.0),
        fees,
        net_pnl,
        hold_secs,
        notional_usd,
        fee_bps: fee_bps(fees, notional_usd),
        raw: obj,
    })
}

/// The JSONL record: original fields plus the normalized/derived ones.
fn ledger_record(trade: &Trade) -> Map<String, Value> {
    let mut out = trade.raw.clone();
    out.insert("run_index".into(), Value::from(trade.run_index as u64));
    out.insert(
        "net_pnl".into(),
        serde_json::Number::from_f64(trade.net_pnl)
            .map(Value::Number)
            .unwrap_or_else(|| Value::from(0.0)),
    );
    out.insert(
        "hold_secs".into(),
        serde_json::Number::from_f64(trade.hold_secs)
            .map(Value::Number)
            .unwrap_or_else(|| Value::from(0.0)),
    );
    out.insert(
        "notional_usd".into(),
        serde_json::Number::from_f64(trade.notional_usd)
            .map(Value::Number)
            .unwrap_or_else(|| Value::from(0.0)),
    );
    out.insert(
        "fee_bps".into(),
        serde_json::Number::from_f64(trade.fee_bps)
            .map(Value::Number)
            .unwrap_or_else(|| Value::from(0.0)),
    );
    out
}

// ---------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Stats {
    n: usize,
    wins: usize,
    losses: usize,
    win_rate_pct: f64,
    expectancy: f64,
    total_net: f64,
    gross_profit: f64,
    gross_loss: f64, // absolute value
    profit_factor: f64,
    avg_win: f64,
    avg_loss: f64, // signed (negative) or 0 when no losses
    total_fees: f64,
    total_gross: f64,
    /// Fees paid on losing trades as % of absolute gross loss on those trades.
    fee_drag_pct: f64,
}

fn compute_stats(trades: &[Trade]) -> Stats {
    let mut wins = 0usize;
    let mut losses = 0usize;
    let mut gross_profit = 0.0;
    let mut gross_loss = 0.0;
    let mut total_net = 0.0;
    let mut total_fees = 0.0;
    let mut total_gross = 0.0;
    let mut fees_on_losers = 0.0;
    let mut gross_loss_on_losers = 0.0;

    for t in trades {
        total_net += t.net_pnl;
        total_fees += t.fees;
        total_gross += t.gross_pnl;
        if t.net_pnl > 0.0 {
            wins += 1;
            gross_profit += t.net_pnl;
        } else {
            losses += 1;
            gross_loss += t.net_pnl.abs();
            fees_on_losers += t.fees;
            gross_loss_on_losers += t.gross_pnl.abs();
        }
    }

    let n = trades.len();
    let profit_factor = if gross_loss > 0.0 {
        gross_profit / gross_loss
    } else if gross_profit > 0.0 {
        f64::INFINITY
    } else {
        0.0
    };

    Stats {
        n,
        wins,
        losses,
        win_rate_pct: if n > 0 { wins as f64 / n as f64 * 100.0 } else { 0.0 },
        expectancy: if n > 0 { total_net / n as f64 } else { 0.0 },
        total_net,
        gross_profit,
        gross_loss,
        profit_factor,
        avg_win: if wins > 0 { gross_profit / wins as f64 } else { 0.0 },
        avg_loss: if losses > 0 { -gross_loss / losses as f64 } else { 0.0 },
        total_fees,
        total_gross,
        fee_drag_pct: if gross_loss_on_losers > 0.0 {
            fees_on_losers / gross_loss_on_losers * 100.0
        } else {
            0.0
        },
    }
}

// ---------------------------------------------------------------------------
// Deterministic xorshift64* RNG + bootstrap CI (no rand crate)
// ---------------------------------------------------------------------------

struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        // Zero is a fixed point for xorshift; remap it.
        let state = if seed == 0 { BOOTSTRAP_SEED } else { seed };
        Self { state }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_index(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p * sorted.len() as f64) as usize).min(sorted.len() - 1);
    sorted[idx]
}

/// Bootstrap 95% CI for the mean: `resamples` resamples (with replacement) of
/// the same size, percentile interval [2.5%, 97.5%] of the resample means.
fn bootstrap_mean_ci(values: &[f64], seed: u64, resamples: usize) -> (f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    if values.len() == 1 {
        return (values[0], values[0]);
    }
    let n = values.len();
    let mut rng = XorShift64::new(seed);
    let mut means: Vec<f64> = Vec::with_capacity(resamples);
    for _ in 0..resamples {
        let mut sum = 0.0;
        for _ in 0..n {
            sum += values[rng.next_index(n)];
        }
        means.push(sum / n as f64);
    }
    means.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    (percentile(&means, 0.025), percentile(&means, 0.975))
}

fn net_values(trades: &[Trade]) -> Vec<f64> {
    trades.iter().map(|t| t.net_pnl).collect()
}

// ---------------------------------------------------------------------------
// Report printing (Markdown, saved verbatim to stats.md by the caller)
// ---------------------------------------------------------------------------

fn fmt_pf(pf: f64) -> String {
    if pf.is_infinite() {
        "inf".to_string()
    } else {
        format!("{:.3}", pf)
    }
}

fn print_stats_block(label: &str, trades: &[Trade], seed: u64) {
    let s = compute_stats(trades);
    let (lo, hi) = bootstrap_mean_ci(&net_values(trades), seed, BOOTSTRAP_RESAMPLES);
    println!("### {}", label);
    println!();
    println!("- trades: {} (wins {} / losses {})", s.n, s.wins, s.losses);
    println!("- expectancy (mean net_pnl): {:+.4}", s.expectancy);
    println!(
        "- bootstrap 95% CI for expectancy: [{:+.4}, {:+.4}] ({} resamples, xorshift64*)",
        lo, hi, BOOTSTRAP_RESAMPLES
    );
    println!("- total net_pnl: {:+.4}", s.total_net);
    println!("- total gross_pnl: {:+.4} | total fees: {:.4}", s.total_gross, s.total_fees);
    println!("- profit factor: {}", fmt_pf(s.profit_factor));
    println!("- win rate: {:.1}%", s.win_rate_pct);
    println!("- avg win: {:+.4} | avg loss: {:+.4}", s.avg_win, s.avg_loss);
    println!(
        "- fee drag: {:.1}% of gross loss (fees on losing trades / |gross loss| on losing trades)",
        s.fee_drag_pct
    );
    println!();
}

fn print_group_table(title: &str, trades: &[Trade], key: fn(&Trade) -> &str) {
    println!("## By {}", title);
    println!();
    println!("| {} | n | expectancy | total_net | win% | PF | avg_win | avg_loss |", title);
    println!("|---|---|---:|---:|---:|---:|---:|---:|");
    let mut groups: BTreeMap<String, Vec<Trade>> = BTreeMap::new();
    for t in trades {
        groups.entry(key(t).to_string()).or_default().push(t.clone());
    }
    for (name, g) in &groups {
        let s = compute_stats(g);
        println!(
            "| {} | {} | {:+.4} | {:+.4} | {:.1} | {} | {:+.4} | {:+.4} |",
            name, s.n, s.expectancy, s.total_net, s.win_rate_pct,
            fmt_pf(s.profit_factor), s.avg_win, s.avg_loss
        );
    }
    println!();
}

fn print_report(inputs: &[String], per_file: &[Vec<Trade>], all: &[Trade]) {
    println!("# Kairos ledger stats");
    println!();
    println!("- inputs (run_index order):");
    for (i, p) in inputs.iter().enumerate() {
        println!("  - run {}: `{}` ({} trades)", i, p, per_file[i].len());
    }
    println!("- combined trades: {}", all.len());
    println!();

    println!("## Per-file and combined");
    println!();
    for (i, trades) in per_file.iter().enumerate() {
        let seed = BOOTSTRAP_SEED.wrapping_add(i as u64 * 0x100_0000_01B3);
        print_stats_block(&format!("run {} — `{}`", i, inputs[i]), trades, seed);
    }
    print_stats_block("combined (all runs)", all, BOOTSTRAP_SEED);

    print_group_table("symbol", all, |t| &t.symbol);
    print_group_table("exit_reason", all, |t| &t.exit_reason);
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn extract_closed_trades(doc: &Value) -> Vec<Value> {
    match doc {
        Value::Array(arr) => arr.clone(),
        Value::Object(map) => map
            .get("closed_trades")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn usage() -> ! {
    eprintln!("usage: ledger <state.json>... --out <ledger.jsonl>");
    exit(2);
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut inputs: Vec<String> = Vec::new();
    let mut out_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--out" {
            i += 1;
            if i >= args.len() {
                usage();
            }
            out_path = Some(args[i].clone());
        } else if args[i].starts_with("--out=") {
            out_path = Some(args[i]["--out=".len()..].to_string());
        } else {
            inputs.push(args[i].clone());
        }
        i += 1;
    }
    let out_path = match out_path {
        Some(p) => p,
        None => usage(),
    };
    if inputs.is_empty() {
        usage();
    }

    let mut per_file: Vec<Vec<Trade>> = Vec::new();
    let mut all: Vec<Trade> = Vec::new();
    for (idx, path) in inputs.iter().enumerate() {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ledger: cannot read {}: {}", path, e);
                exit(1);
            }
        };
        let doc: Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("ledger: cannot parse {}: {}", path, e);
                exit(1);
            }
        };
        let mut trades = Vec::new();
        for raw in extract_closed_trades(&doc) {
            if let Some(t) = normalize_trade(&raw, idx) {
                trades.push(t);
            }
        }
        eprintln!("ledger: run {} {}: {} trades", idx, path, trades.len());
        all.extend(trades.iter().cloned());
        per_file.push(trades);
    }

    let file = match File::create(&out_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("ledger: cannot create {}: {}", out_path, e);
            exit(1);
        }
    };
    let mut writer = BufWriter::new(file);
    for t in &all {
        let line = serde_json::to_string(&Value::Object(ledger_record(t)))
            .unwrap_or_else(|_| "{}".to_string());
        if let Err(e) = writeln!(writer, "{}", line) {
            eprintln!("ledger: write failed: {}", e);
            exit(1);
        }
    }
    if let Err(e) = writer.flush() {
        eprintln!("ledger: flush failed: {}", e);
        exit(1);
    }
    eprintln!("ledger: wrote {} lines to {}", all.len(), out_path);

    print_report(&inputs, &per_file, &all);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn synthetic_trade(net: f64) -> Value {
        json!({
            "symbol": "ETHUSDT",
            "side": "Bid",
            "entry_price": 100.0,
            "exit_price": 101.0,
            "quantity": 2.0,
            "gross_pnl": net + 0.5,
            "fees": 0.5,
            "pnl": net,
            "pnl_pct": 0.1,
            "duration_secs": 120,
            "exit_reason": "TP_HIT",
            "timestamp": 1_700_000_000_000u64,
        })
    }

    #[test]
    fn normalization_of_synthetic_trade() {
        // No `net_pnl` field: must fall back to `pnl`.
        let raw = synthetic_trade(1.5);
        let t = normalize_trade(&raw, 3).expect("trade should normalize");
        assert_eq!(t.run_index, 3);
        assert_eq!(t.symbol, "ETHUSDT");
        assert!((t.net_pnl - 1.5).abs() < 1e-12, "net_pnl fallback to pnl");
        assert!((t.hold_secs - 120.0).abs() < 1e-12, "hold_secs from duration_secs");
        assert!((t.notional_usd - 200.0).abs() < 1e-12, "notional = qty * entry");
        assert!((t.fee_bps - 25.0).abs() < 1e-9, "fee_bps = 0.5/200*10000");

        // Explicit net_pnl wins over pnl when both present.
        let mut raw2 = synthetic_trade(-2.0);
        raw2["net_pnl"] = json!(-2.5);
        let t2 = normalize_trade(&raw2, 0).expect("trade should normalize");
        assert!((t2.net_pnl - (-2.5)).abs() < 1e-12);

        // Serialized ledger record carries the added fields.
        let rec = ledger_record(&t);
        assert_eq!(rec["run_index"].as_u64(), Some(3));
        assert!((rec["notional_usd"].as_f64().unwrap() - 200.0).abs() < 1e-12);
        assert!((rec["hold_secs"].as_f64().unwrap() - 120.0).abs() < 1e-12);
    }

    #[test]
    fn fee_bps_math() {
        assert!((fee_bps(0.5, 200.0) - 25.0).abs() < 1e-9);
        assert!((fee_bps(2.0, 1000.0) - 20.0).abs() < 1e-9);
        assert!((fee_bps(0.0, 1000.0)).abs() < 1e-12);
        assert_eq!(fee_bps(1.0, 0.0), 0.0, "zero notional must not divide by zero");
    }

    #[test]
    fn stats_and_ci_on_tiny_synthetic_set() {
        let nets = [-0.20, -0.10, 0.30, 0.10, 0.20, -0.05, 0.15, -0.15];
        let trades: Vec<Trade> = nets
            .iter()
            .map(|&n| normalize_trade(&synthetic_trade(n), 0).unwrap())
            .collect();

        let s = compute_stats(&trades);
        assert_eq!(s.n, 8);
        assert_eq!(s.wins, 4);
        assert_eq!(s.losses, 4);
        // total = 0.25, expectancy = 0.03125
        assert!((s.total_net - 0.25).abs() < 1e-9);
        assert!((s.expectancy - 0.03125).abs() < 1e-9);
        assert!((s.win_rate_pct - 50.0).abs() < 1e-9);
        // gross profit 0.75 / gross loss 0.50 = PF 1.5
        assert!((s.profit_factor - 1.5).abs() < 1e-9);
        assert!((s.avg_win - 0.1875).abs() < 1e-9);
        assert!((s.avg_loss - (-0.125)).abs() < 1e-9);

        let values = net_values(&trades);
        let (lo, hi) = bootstrap_mean_ci(&values, BOOTSTRAP_SEED, BOOTSTRAP_RESAMPLES);
        assert!(lo < hi, "CI must have positive width, got [{}, {}]", lo, hi);
        assert!(
            lo <= s.expectancy && s.expectancy <= hi,
            "CI [{:+.4}, {:+.4}] must bracket mean {:+.4}",
            lo, hi, s.expectancy
        );

        // Deterministic: same seed -> same interval.
        let (lo2, hi2) = bootstrap_mean_ci(&values, BOOTSTRAP_SEED, BOOTSTRAP_RESAMPLES);
        assert_eq!((lo, hi), (lo2, hi2));
    }
}
