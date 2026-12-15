use std::time::Duration;
use reqwest::Client as HttpClient;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tracing::{error, info, warn};

use crate::trading::types::PaperPortfolioSummary;

pub struct TelegramNotifier {
    tx: Option<UnboundedSender<String>>,
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn format_usd(val: f64) -> String {
    if val >= 0.0 {
        format!("+${:.2}", val)
    } else {
        format!("-${:.2}", val.abs())
    }
}

fn format_pct(val: f64) -> String {
    if val >= 0.0 {
        format!("+{:.2}%", val)
    } else {
        format!("-{:.2}%", val.abs())
    }
}

impl TelegramNotifier {
    pub fn new() -> Self {
        let bot_token = std::env::var("TELEGRAM_BOT_TOKEN").ok();
        let chat_id = std::env::var("TELEGRAM_CHAT_ID").ok();

        match (bot_token, chat_id) {
            (Some(token), Some(chat)) if !token.trim().is_empty() && !chat.trim().is_empty() => {
                info!("Initializing Telegram Alert Dispatcher for chat_id={}", chat);
                let (tx, mut rx) = unbounded_channel::<String>();

                let client = HttpClient::builder()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap_or_default();

                let api_url = format!("https://api.telegram.org/bot{}/sendMessage", token.trim());
                let target_chat = chat.trim().to_string();

                tokio::spawn(async move {
                    while let Some(msg) = rx.recv().await {
                        let params = [
                            ("chat_id", target_chat.as_str()),
                            ("text", msg.as_str()),
                            ("parse_mode", "HTML"),
                        ];

                        match client.post(&api_url).form(&params).send().await {
                            Ok(resp) => {
                                if !resp.status().is_success() {
                                    let err_text = resp.text().await.unwrap_or_default();
                                    error!("Telegram API error response: {}", err_text);
                                }
                            }
                            Err(e) => {
                                error!("Failed to send Telegram message: {}", e);
                            }
                        }
                    }
                });

                Self { tx: Some(tx) }
            }
            _ => {
                warn!("Telegram credentials missing or empty in .env. Alerts will be logged only.");
                Self { tx: None }
            }
        }
    }

    /// Startup notification confirming live portfolio status, monitored pairs, and configuration.
    pub fn notify_online(&self, pairs: &[&str], summary: &PaperPortfolioSummary) {
        let pairs_str = pairs.join(", ");
        let total_ret_pct = if summary.initial_balance > 0.0 {
            (summary.total_realized_pnl / summary.initial_balance) * 100.0
        } else {
            0.0
        };
        let total_losses = summary.losing_trades;

        let text = format!(
            "🟢 <b>KAIROS ENGINE ONLINE</b>\n\n\
             <b>PORTFOLIO STATUS</b>\n\
             • Total Equity: <b>${:.2} USDT</b> (Cash: ${:.2})\n\
             • Realized P&L: <code>{} ({})</code>\n\
             • Performance: <b>{:.1}% WR</b> ({}W · {}L · {} total)\n\n\
             <b>SYSTEM CONFIGURATION</b>\n\
             • Pairs: <code>{}</code>\n\
             • Strategy: Smoothed OFI + 1h Trend Gate + Two-Stage Exit\n\
             • Sizing: <b>1.00x FLAT</b> · Validation Lock: <b>{}/{}</b> trades\n\
             • Schedule: Hourly Status Reports (0 Spam)\n\
             • Telemetry: <code>http://localhost:3000</code>\n\n\
             <i>Synchronized with Binance Spot L2 Order Flow</i>",
            summary.total_equity,
            summary.available_cash,
            format_usd(summary.total_realized_pnl),
            format_pct(total_ret_pct),
            summary.win_rate,
            summary.winning_trades,
            total_losses,
            summary.total_trades,
            escape_html(&pairs_str),
            summary.validation_trades,
            summary.validation_target
        );
        self.send_async(text);
    }

    /// Clean, high-density hourly P&L and adaptive metrics report.
    pub fn notify_hourly_report(&self, summary: &PaperPortfolioSummary, hourly_delta_pnl: f64) {
        let total_ret_pct = if summary.initial_balance > 0.0 {
            (summary.total_realized_pnl / summary.initial_balance) * 100.0
        } else {
            0.0
        };
        let hourly_ret_pct = if summary.initial_balance > 0.0 {
            (hourly_delta_pnl / summary.initial_balance) * 100.0
        } else {
            0.0
        };
        let total_losses = summary.losing_trades;
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        let cooldown_str = if summary.cooldowns.is_empty() {
            "None".to_string()
        } else {
            let mut parts = Vec::new();
            for (sym, until) in &summary.cooldowns {
                let remaining_mins = until.saturating_sub(now_ms) / 60_000;
                parts.push(format!("{} {}m", sym, remaining_mins));
            }
            parts.join(", ")
        };
        let corr_str = if summary.correlation_cap_active {
            "ACTIVE"
        } else {
            "OK"
        };

        let (pos_header, open_positions_text) = if summary.positions.is_empty() {
            ("<b>OPEN POSITIONS</b>".to_string(), "• <i>None (Scanning order flow)</i>".to_string())
        } else {
            let count = summary.positions.len();
            let header = format!("<b>OPEN POSITIONS ({})</b>", count);
            let lines = summary
                .positions
                .iter()
                .map(|p| {
                    let side_str = if p.side == crate::engine::types::Side::Bid { "LONG" } else { "SHORT" };
                    let price_fmt = if p.entry_price < 1.0 {
                        format!("${:.4}", p.entry_price)
                    } else {
                        format!("${:.2}", p.entry_price)
                    };
                    format!(
                        "• <b>{}</b> {} @ <code>{}</code> ∙ uPnL: <code>{} ({})</code>",
                        escape_html(&p.symbol),
                        side_str,
                        price_fmt,
                        format_usd(p.unrealized_pnl),
                        format_pct(p.return_pct * 100.0)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            (header, lines)
        };

        let last_trade_str = if summary.last_trade_ts > 0 {
            chrono::DateTime::from_timestamp_millis(summary.last_trade_ts as i64)
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                .unwrap_or_else(|| format!("{}ms", summary.last_trade_ts))
        } else {
            "None".to_string()
        };

        let text = format!(
            "⚡ <b>KAIROS</b> ∙ <b>HOURLY REPORT</b>\n\n\
             <b>PORTFOLIO</b>\n\
             • Equity: <b>${:.2} USDT</b> (Cash: ${:.2})\n\
             • Realized P&L: <code>{} ({})</code>\n\
             • 1h Delta: <code>{} ({})</code>\n\
             • Unrealized P&L: <code>{}</code>\n\n\
             <b>PERFORMANCE</b>\n\
             • Win Rate: <b>{:.1}%</b> ({}W · {}L · {} total)\n\
             • Profit Factor: <code>{:.2}</code> · Payoff: <code>{:.2}</code>\n\
             • Avg Win / Loss: <code>{}</code> / <code>{}</code>\n\
             • Avg Hold: <code>{}s</code> · Fees: <code>${:.2}</code>\n\
             • AI Regime: <code>{}</code>\n\
             • Last Trade: <code>{}</code>\n\
             • Feed Latency: <code>{}s</code>\n\n\
             <b>EXECUTION QUALITY</b>\n\
             • Validation: <code>{}/{}</code> · Sizing: <code>1.00x FLAT</code>\n\
             • Cooldowns: <code>{}</code> · Corr Cap: <code>{}</code>\n\n\
             <b>ADAPTIVE CONTROLS</b>\n\
             • Dynamic TP / SL: <code>+{:.2}%</code> / <code>{:.2}%</code>\n\
             • OFI Hurdle: <code>{:.2}</code> ∙ Sizing: <code>{:.2}x</code>\n\n\
             {}\n\
             {}\n\n\
             <i>{}</i>",
            summary.total_equity,
            summary.available_cash,
            format_usd(summary.total_realized_pnl),
            format_pct(total_ret_pct),
            format_usd(hourly_delta_pnl),
            format_pct(hourly_ret_pct),
            format_usd(summary.total_unrealized_pnl),
            summary.win_rate,
            summary.winning_trades,
            total_losses,
            summary.total_trades,
            summary.profit_factor,
            summary.payoff_ratio,
            format_usd(summary.avg_win_usd),
            format_usd(summary.avg_loss_usd),
            summary.avg_hold_seconds,
            summary.total_fees_paid,
            escape_html(&summary.adaptive_regime),
            escape_html(&last_trade_str),
            summary.last_tick_age_sec,
            summary.validation_trades,
            summary.validation_target,
            escape_html(&cooldown_str),
            corr_str,
            summary.dynamic_tp_pct * 100.0,
            summary.dynamic_sl_pct * 100.0,
            summary.dynamic_ofi_threshold,
            summary.compounding_multiplier,
            pos_header,
            open_positions_text,
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        );

        self.send_async(text);
    }

    fn send_async(&self, msg: String) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(msg);
        }
    }
}
