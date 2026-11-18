use std::time::Duration;
use reqwest::Client as HttpClient;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tracing::{error, info, warn};

use crate::trading::types::PaperPortfolioSummary;

pub struct TelegramNotifier {
    tx: Option<UnboundedSender<String>>,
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
                            ("parse_mode", "Markdown"),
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

    /// Startup notification confirming capital baseline, self-improving engine, and 1-hour report interval.
    pub fn notify_online(&self, pairs: &[&str], initial_balance: f64) {
        let pairs_str = pairs.join(", ");
        let text = format!(
            "💎 *KAIROS ENGINE ONLINE: CAPITAL BASELINE*\n\
             ─────────────────────────\n\
             • *Monitored Pairs:* {pairs_str}\n\
             • *Starting Capital:* `${initial_balance:.2}` USDT\n\
             • *Execution Mode:* Self-Improving Adaptive OFI Momentum\n\
             • *Order Types:* Post-Only Limit (Maker) / Emergency SL (Taker)\n\
             • *Compounding Multiplier:* 1.00x Flat Sizing Locked\n\
             • *Telegram Schedule:* Hourly Concise P&L Reports (0 Spam)\n\
             • *Dashboard:* `http://localhost:3000`\n\
             • *Engine Status:* Synchronized with Binance Spot L2",
        );
        self.send_async(text);
    }

    /// Concise hourly P&L and self-improvement report sent every 60 minutes.
    pub fn notify_hourly_report(&self, summary: &PaperPortfolioSummary, hourly_delta_pnl: f64) {
        let pnl_sign = if summary.total_realized_pnl >= 0.0 { "+" } else { "" };
        let hourly_sign = if hourly_delta_pnl >= 0.0 { "+" } else { "" };
        let total_ret_pct = (summary.total_realized_pnl / summary.initial_balance) * 100.0;
        let hourly_ret_pct = (hourly_delta_pnl / summary.initial_balance) * 100.0;

        let open_positions_text = if summary.positions.is_empty() {
            "  └ None (Scanning flow)".to_string()
        } else {
            summary
                .positions
                .iter()
                .map(|p| {
                    let side_str = if p.side == crate::engine::types::Side::Bid { "LONG" } else { "SHORT" };
                    let ret_sign = if p.unrealized_pnl >= 0.0 { "+" } else { "" };
                    format!(
                        "  └ *{}* {} [{}]: ${:.4} (uPnL: {}${:.2} / {}{:.2}%)",
                        p.symbol, side_str, p.order_type, p.entry_price, ret_sign, p.unrealized_pnl, ret_sign, p.return_pct * 100.0
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let payoff_ratio = if summary.avg_loss > 0.0 {
            summary.avg_win / summary.avg_loss
        } else {
            0.0
        };

        let text = format!(
            "📊 *KAIROS HOURLY P&L & ADAPTIVE REPORT*\n\
             ─────────────────────────\n\
             • *Total Equity:* `${:.2}` USDT\n\
             • *Available Cash:* `${:.2}` USDT\n\
             • *Realized P&L (Total):* `{pnl_sign}${:.2}` (`{pnl_sign}{:.2}%`)\n\
             • *Hourly Delta P&L:* `{hourly_sign}${:.2}` (`{hourly_sign}{:.2}%`)\n\
             • *Unrealized P&L:* `${:+.2}` USDT\n\
             ─────────────────────────\n\
             • *Trade Stats:* {} total | {} wins | *{:.1}% win rate*\n\
             • *Profit Factor:* `{:.2}` | *Payoff Ratio:* `{:.2}x`\n\
             • *Avg Win:* `+${:.2}` | *Avg Loss:* `-${:.2}`\n\
             • *Total Fees Paid:* `${:.2}` USDT\n\
             ─────────────────────────\n\
             • *Adaptive AI Regime:* `{}`\n\
             • *Execution Parameters:*\n\
               ├ Dynamic TP: `+{:.2}%` (Limit Maker)\n\
               ├ Dynamic SL: `{:.2}%` (Market Taker)\n\
               ├ Flow OFI Hurdle: `{:.2}`\n\
               └ Compounding Scale: `{:.2}x` (Flat Locked)\n\
             ─────────────────────────\n\
             • *Open Risk Positions:*\n\
             {}\n\
             ─────────────────────────\n\
             • *Time:* `{}`",
            summary.total_equity,
            summary.available_cash,
            summary.total_realized_pnl,
            total_ret_pct,
            hourly_delta_pnl,
            hourly_ret_pct,
            summary.total_unrealized_pnl,
            summary.total_trades,
            summary.winning_trades,
            summary.win_rate,
            summary.profit_factor,
            payoff_ratio,
            summary.avg_win,
            summary.avg_loss,
            summary.total_fees_paid,
            summary.adaptive_regime,
            summary.dynamic_tp_pct * 100.0,
            summary.dynamic_sl_pct * 100.0,
            summary.dynamic_ofi_threshold,
            summary.compounding_multiplier,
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
