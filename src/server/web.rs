use std::sync::Arc;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::header,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use tokio::sync::{mpsc::UnboundedSender, watch::Receiver};
use tracing::info;

use super::telemetry::TelemetrySnapshot;

pub struct AppState {
    pub snapshot_rx: Receiver<TelemetrySnapshot>,
    pub reset_tx: UnboundedSender<()>,
}

pub async fn start_server(
    port: u16,
    snapshot_rx: Receiver<TelemetrySnapshot>,
    reset_tx: UnboundedSender<()>,
) {
    let state = Arc::new(AppState { snapshot_rx, reset_tx });

    let app = Router::new()
        .route("/", get(dashboard_html))
        .route("/ws", get(ws_handler))
        .route("/api/reset", post(reset_handler))
        .route("/api/news-log", get(news_log_handler))
        .route("/api/engine-log", get(engine_log_handler))
        .route("/lib/:file", get(lib_file_handler))
        .route("/backdrop.jpg", get(backdrop_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", port))
        .await
        .expect("Failed to bind HTTP server port");

    info!("Starting telemetry server on http://0.0.0.0:{}", port);
    axum::serve(listener, app)
        .await
        .expect("Failed to run axum web server");
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<AppState>>) -> axum::response::Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<AppState>) {
    let mut rx = state.snapshot_rx.clone();

    // Stream throttled snapshots (approx 20 FPS / 50ms)
    while rx.changed().await.is_ok() {
        let snapshot = rx.borrow().clone();
        if let Ok(json_str) = serde_json::to_string(&snapshot) {
            if socket.send(Message::Text(json_str)).await.is_err() {
                break;
            }
        }
    }
}

/// KAIROS_API_TOKEN unset -> open (LAN appliance default). Set -> require
/// matching `x-kairos-token` header. Fail-open only when unconfigured.
fn token_ok(provided: Option<&str>, expected: Option<&str>) -> bool {
    match expected {
        None => true,
        Some(exp) => provided == Some(exp),
    }
}

async fn reset_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Json<serde_json::Value> {
    let expected = std::env::var("KAIROS_API_TOKEN").ok().filter(|v| !v.is_empty());
    let provided = headers.get("x-kairos-token").and_then(|v| v.to_str().ok());
    if !token_ok(provided, expected.as_deref()) {
        return Json(serde_json::json!({
            "ok": false,
            "error": "unauthorized: set KAIROS_API_TOKEN or send x-kairos-token"
        }));
    }
    let _ = state.reset_tx.send(());
    Json(serde_json::json!({
        "ok": true,
        "message": "session reset queued: $100.00 baseline, trade log cleared"
    }))
}

/// Last 50 news-breaker hits (newest first) from data/news_log.jsonl.
async fn news_log_handler() -> Json<serde_json::Value> {
    let entries: Vec<serde_json::Value> = match tokio::fs::read_to_string("data/news_log.jsonl").await {
        Ok(text) => text
            .lines()
            .rev()
            .take(50)
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect(),
        Err(_) => Vec::new(),
    };
    Json(serde_json::json!({ "entries": entries }))
}

/// Last 80 journald lines for this service (fixed args, no user input).
async fn engine_log_handler() -> Json<serde_json::Value> {
    let joined = tokio::task::spawn_blocking(|| {
        std::process::Command::new("journalctl")
            .args(["-u", "market-intel-engine.service", "-n", "80", "--no-pager", "--output=cat"])
            .output()
    })
    .await;
    let lines: Vec<String> = match joined {
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(strip_ansi)
            .collect(),
        _ => Vec::new(),
    };
    Json(serde_json::json!({ "lines": lines }))
}

/// Strip CSI escape sequences (tracing's ANSI colors land in journald and
/// would render as garbage bytes in the browser panel).
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for nc in chars.by_ref() {
                    // CSI final byte is 0x40..=0x7e
                    if ('\u{40}'..='\u{7e}').contains(&nc) {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::strip_ansi;

    #[test]
    fn strips_tracing_ansi_codes() {
        let dirty = "\u{1b}[2m2026-12-15T19:30:08Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m trader: hello";
        assert_eq!(strip_ansi(dirty), "2026-12-15T19:30:08Z  INFO trader: hello");
    }

    #[test]
    fn token_gate_logic() {
        use super::token_ok;
        assert!(token_ok(None, None)); // unconfigured: open (LAN default)
        assert!(token_ok(Some("anything"), None));
        assert!(!token_ok(None, Some("s3cret"))); // configured: missing -> deny
        assert!(!token_ok(Some("wrong"), Some("s3cret")));
        assert!(token_ok(Some("s3cret"), Some("s3cret")));
    }

    #[test]
    fn plain_line_unchanged() {
        assert_eq!(strip_ansi("no escapes here"), "no escapes here");
    }
}

/// Self-hosted liquidglass library (public/lib/): the dashboard must work on
/// the LAN without reaching liquidglass.dev. Allowlist only — no traversal.
async fn lib_file_handler(Path(file): Path<String>) -> impl IntoResponse {
    const ALLOWED: [&str; 2] = ["components.js", "liquid-glass.js"];
    if !ALLOWED.contains(&file.as_str()) {
        return (axum::http::StatusCode::NOT_FOUND, "not found").into_response();
    }
    match tokio::fs::read_to_string(format!("public/lib/{file}")).await {
        Ok(js) => (
            [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
            js,
        )
            .into_response(),
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Desktop-wallpaper backdrop (public/backdrop.jpg, resized): the glass
/// panels refract and frost this image, so the dashboard needs something
/// behind the glass. Brightness is client-controlled (header slider).
async fn backdrop_handler() -> impl IntoResponse {
    match tokio::fs::read("public/backdrop.jpg").await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn dashboard_html() -> Html<String> {
    match tokio::fs::read_to_string("public/index.html").await {
        Ok(html) => Html(html),
        Err(err) => {
            info!("public/index.html unavailable ({}); serving embedded fallback", err);
            Html(DASHBOARD_HTML.to_string())
        }
    }
}

const DASHBOARD_HTML: &str = r#"<!DOCTYPE html>
<html lang="en" class="dark">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>KAIROS // L2 Institutional Order Flow</title>
  <script src="https://cdn.tailwindcss.com"></script>
  <!-- Liquid Glass components (liquidglass.dev): real-glass controls for the desk UI.
       The dashboard degrades to plain DOM if this CDN script is unreachable on the LAN. -->
  <script type="module" src="/lib/components.js"></script>
  <style>
    @import url('https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;600;700&display=swap');

    :root {
      --oled-bg: #000000;
      --card-bg: rgba(14, 14, 16, 0.82);
      --card-border: rgba(255, 255, 255, 0.08);
      --card-border-top: rgba(255, 255, 255, 0.14);
      --green: #22c55e;
      --green-glow: rgba(34, 197, 94, 0.14);
      --red: #ef4444;
      --red-glow: rgba(239, 68, 68, 0.14);
    }

    * {
      box-sizing: border-box;
      -webkit-font-smoothing: antialiased;
      -moz-osx-font-smoothing: grayscale;
    }

    body {
      font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "SF Pro Display", "JetBrains Mono", system-ui, sans-serif;
      background-color: var(--oled-bg);
      color: #f4f4f5;
      letter-spacing: -0.01em;
    }

    .num-mono {
      font-family: 'JetBrains Mono', monospace;
      font-variant-numeric: tabular-nums;
    }

    /* Apple glass materials */
    .glass-surface {
      background: var(--card-bg);
      backdrop-filter: blur(28px) saturate(190%);
      -webkit-backdrop-filter: blur(28px) saturate(190%);
      border: 1px solid var(--card-border);
      border-top: 1px solid var(--card-border-top);
      box-shadow: 0 4px 24px -1px rgba(0, 0, 0, 0.7);
    }

    .glass-pill {
      background: rgba(255, 255, 255, 0.04);
      backdrop-filter: blur(16px);
      border: 1px solid rgba(255, 255, 255, 0.08);
    }

    /* Segmented Control */
    .segment-btn {
      transition: all 120ms cubic-bezier(0.16, 1, 0.3, 1);
    }
    .segment-btn:active {
      transform: scale(0.96);
    }
    .segment-active {
      background: #ffffff !important;
      color: #000000 !important;
      font-weight: 700 !important;
      box-shadow: 0 2px 10px rgba(255, 255, 255, 0.25);
    }

    /* Depth bars */
    .depth-bid-bar {
      background: linear-gradient(90deg, rgba(34, 197, 94, 0.18) 0%, rgba(34, 197, 94, 0.02) 100%);
    }
    .depth-ask-bar {
      background: linear-gradient(270deg, rgba(239, 68, 68, 0.18) 0%, rgba(239, 68, 68, 0.02) 100%);
    }

    /* Liquid Glass dark theme (liquidglass.dev, self-hosted at /lib/) */
    :root {
      --lg-accent: #ffffff; --lg-on: #22c55e; --lg-surface: transparent;
      --lg-track: rgb(255 255 255 / 0.07); --lg-track-off: rgb(255 255 255 / 0.14);
      --lg-text: #f4f4f5; --lg-text-muted: #a1a1aa; --lg-on-glass: #f4f4f5;
      --lg-tint: rgb(15 15 18 / 0.85); --lg-tint-strong: rgb(15 15 18 / 0.92);
      --lg-indicator: rgb(255 255 255 / 0.18); --lg-focus: #f4f4f5;
      --lg-shadow-1: 0 1px 3px rgb(0 0 0 / 0.45); --lg-shadow-2: 0 8px 28px rgb(0 0 0 / 0.5);
    }
    lg-segmented .segment-btn.segment-active { background: transparent !important; box-shadow: none; color: #ffffff !important; }
    .glass-surface { corner-shape: superellipse; }
    .bg-photo { position: fixed; inset: 0; width: 100%; height: 100%; object-fit: cover; object-position: center; z-index: -1; filter: brightness(var(--bg-bright, 0.26)); }
    #bg-slider { width: 120px; }

    ::-webkit-scrollbar { width: 3px; height: 3px; }
    ::-webkit-scrollbar-track { background: transparent; }
    ::-webkit-scrollbar-thumb { background: rgba(255, 255, 255, 0.12); border-radius: 9999px; }
  </style>
</head>
<body class="min-h-screen flex flex-col p-3 md:p-5 space-y-3.5 bg-black text-zinc-100">
  <img class="bg-photo" src="/backdrop.jpg" alt="" aria-hidden="true">

  <!-- Apple Institutional Header -->
  <header class="glass-surface rounded-2xl px-5 py-3.5 flex flex-wrap items-center justify-between gap-4">
    <!-- Brand & System State -->
    <div class="flex items-center space-x-4">
      <div class="flex items-center space-x-2.5">
        <div class="w-7 h-7 rounded-lg bg-zinc-100 flex items-center justify-center shadow-[0_0_16px_rgba(255,255,255,0.2)]">
          <!-- Geometric K Logo -->
          <svg class="w-4 h-4 text-black" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="4 4 4 20"></polyline>
            <path d="M18 4L4 12l14 8"></path>
          </svg>
        </div>
        <div>
          <div class="flex items-center space-x-2">
            <span class="text-base font-bold tracking-tight text-white">KAIROS</span>
            <span class="text-[10px] tracking-widest px-1.5 py-0.5 rounded bg-zinc-800/90 text-zinc-400 font-medium">L2 CORE</span>
          </div>
          <div class="flex items-center space-x-1.5 text-[11px] text-zinc-400">
            <span id="status-dot" class="w-1.5 h-1.5 rounded-full bg-emerald-500 animate-pulse"></span>
            <span id="connection-status">Synchronized with Binance Spot L2</span>
          </div>
        </div>
      </div>
    </div>

    <!-- Liquid Glass segmented control: asset switcher (liquidglass.dev) -->
    <lg-segmented value="BTCUSDT" label="Asset" class="flex items-center bg-zinc-900/90 p-1 rounded-xl border border-zinc-800/80 shadow-inner">
      <button value="BTCUSDT" onclick="selectSymbol('BTCUSDT')" id="tab-BTCUSDT" class="segment-btn segment-active px-3.5 py-1 text-xs rounded-lg font-medium text-zinc-400 hover:text-white">BTC</button>
      <button value="ETHUSDT" onclick="selectSymbol('ETHUSDT')" id="tab-ETHUSDT" class="segment-btn px-3.5 py-1 text-xs rounded-lg font-medium text-zinc-400 hover:text-white">ETH</button>
      <button value="SOLUSDT" onclick="selectSymbol('SOLUSDT')" id="tab-SOLUSDT" class="segment-btn px-3.5 py-1 text-xs rounded-lg font-medium text-zinc-400 hover:text-white">SOL</button>
      <button value="DOGEUSDT" onclick="selectSymbol('DOGEUSDT')" id="tab-DOGEUSDT" class="segment-btn px-3.5 py-1 text-xs rounded-lg font-medium text-zinc-400 hover:text-white">DOGE</button>
    </lg-segmented>

    <!-- Liquid Glass live-pause switch: pauses local rendering only; the engine
         keeps trading paper positions on the Pi either way. -->
    <div class="flex items-center gap-2" data-lg-backdrop>
      <span class="text-[11px] text-zinc-400">Backdrop</span>
      <lg-slider id="bg-slider" min="8" max="95" value="26" label="Backdrop brightness" title="Backdrop brightness"></lg-slider>
      <lg-switch id="lg-live" checked>Live</lg-switch>
    </div>

    <!-- Live Primary Metrics Ticker -->
    <div class="flex items-center space-x-5 text-right num-mono">
      <div>
        <div class="text-[10px] uppercase tracking-wider text-zinc-500 font-semibold">Mid Price</div>
        <div id="mid-price" class="text-lg font-bold text-white tracking-tight">--.--</div>
      </div>
      <div>
        <div class="text-[10px] uppercase tracking-wider text-zinc-500 font-semibold">Micro Skew</div>
        <div id="micro-skew" class="text-xs font-semibold text-zinc-300">0.00 bps</div>
      </div>
      <div>
        <div class="text-[10px] uppercase tracking-wider text-zinc-500 font-semibold">Spread</div>
        <div id="spread" class="text-xs font-semibold text-zinc-300">--</div>
      </div>
      <div class="border-l border-zinc-800/80 pl-4">
        <div class="text-[10px] uppercase tracking-wider text-zinc-500 font-semibold">Engine Velocity</div>
        <div id="event-rate" class="text-xs font-bold text-white">0 ev/s</div>
      </div>
    </div>
  </header>

  <!-- Multi-Asset Quick Ribbon -->
  <section class="grid grid-cols-2 md:grid-cols-4 gap-2.5">
    <div onclick="selectSymbol('BTCUSDT')" id="card-BTCUSDT" class="glass-surface cursor-pointer rounded-xl p-2.5 flex items-center justify-between border-l-2 border-l-white transition-all hover:bg-zinc-900/60">
      <div>
        <div class="text-[11px] font-bold text-zinc-300 flex items-center gap-1.5">
          <span>BTC/USDT</span>
          <span id="ribbon-pos-BTCUSDT" class="text-[9px] px-1 py-0.2 rounded font-semibold bg-zinc-800 text-zinc-400">FLAT</span>
        </div>
        <div id="ribbon-price-BTCUSDT" class="text-sm font-bold text-white num-mono">--</div>
      </div>
      <div class="text-right num-mono">
        <div id="ribbon-ofi-BTCUSDT" class="text-[10px] font-semibold text-zinc-400">OFI 0.00</div>
        <div id="ribbon-spread-BTCUSDT" class="text-[10px] text-zinc-500">0.00 bps</div>
      </div>
    </div>

    <div onclick="selectSymbol('ETHUSDT')" id="card-ETHUSDT" class="glass-surface cursor-pointer rounded-xl p-2.5 flex items-center justify-between border-l-2 border-l-transparent transition-all hover:bg-zinc-900/60">
      <div>
        <div class="text-[11px] font-bold text-zinc-300 flex items-center gap-1.5">
          <span>ETH/USDT</span>
          <span id="ribbon-pos-ETHUSDT" class="text-[9px] px-1 py-0.2 rounded font-semibold bg-zinc-800 text-zinc-400">FLAT</span>
        </div>
        <div id="ribbon-price-ETHUSDT" class="text-sm font-bold text-white num-mono">--</div>
      </div>
      <div class="text-right num-mono">
        <div id="ribbon-ofi-ETHUSDT" class="text-[10px] font-semibold text-zinc-400">OFI 0.00</div>
        <div id="ribbon-spread-ETHUSDT" class="text-[10px] text-zinc-500">0.00 bps</div>
      </div>
    </div>

    <div onclick="selectSymbol('SOLUSDT')" id="card-SOLUSDT" class="glass-surface cursor-pointer rounded-xl p-2.5 flex items-center justify-between border-l-2 border-l-transparent transition-all hover:bg-zinc-900/60">
      <div>
        <div class="text-[11px] font-bold text-zinc-300 flex items-center gap-1.5">
          <span>SOL/USDT</span>
          <span id="ribbon-pos-SOLUSDT" class="text-[9px] px-1 py-0.2 rounded font-semibold bg-zinc-800 text-zinc-400">FLAT</span>
        </div>
        <div id="ribbon-price-SOLUSDT" class="text-sm font-bold text-white num-mono">--</div>
      </div>
      <div class="text-right num-mono">
        <div id="ribbon-ofi-SOLUSDT" class="text-[10px] font-semibold text-zinc-400">OFI 0.00</div>
        <div id="ribbon-spread-SOLUSDT" class="text-[10px] text-zinc-500">0.00 bps</div>
      </div>
    </div>

    <div onclick="selectSymbol('DOGEUSDT')" id="card-DOGEUSDT" class="glass-surface cursor-pointer rounded-xl p-2.5 flex items-center justify-between border-l-2 border-l-transparent transition-all hover:bg-zinc-900/60">
      <div>
        <div class="text-[11px] font-bold text-zinc-300 flex items-center gap-1.5">
          <span>DOGE/USDT</span>
          <span id="ribbon-pos-DOGEUSDT" class="text-[9px] px-1 py-0.2 rounded font-semibold bg-zinc-800 text-zinc-400">FLAT</span>
        </div>
        <div id="ribbon-price-DOGEUSDT" class="text-sm font-bold text-white num-mono">--</div>
      </div>
      <div class="text-right num-mono">
        <div id="ribbon-ofi-DOGEUSDT" class="text-[10px] font-semibold text-zinc-400">OFI 0.00</div>
        <div id="ribbon-spread-DOGEUSDT" class="text-[10px] text-zinc-500">0.00 bps</div>
      </div>
    </div>
  </section>

  <!-- Main Grid Dashboard -->
  <main class="grid grid-cols-1 lg:grid-cols-12 gap-3.5 flex-1">

    <!-- Column 1: L2 Order Depth Ladder (7 Cols) -->
    <section class="lg:col-span-7 glass-surface rounded-2xl p-4 flex flex-col">
      <div class="flex justify-between items-center mb-3">
        <div class="flex items-center space-x-2">
          <span class="text-xs uppercase tracking-wider text-zinc-400 font-bold">L2 Depth Ladder</span>
          <span id="active-ladder-symbol" class="text-[10px] font-semibold px-2 py-0.5 rounded-full bg-zinc-800 text-zinc-300 num-mono">BTCUSDT</span>
        </div>
        <div class="text-[11px] text-zinc-500 num-mono">
          <span id="depth-summary">Top 15 Levels</span>
        </div>
      </div>

      <!-- Depth Table Headers -->
      <div class="grid grid-cols-3 text-[11px] text-zinc-500 border-b border-zinc-800/80 pb-2 px-2 uppercase tracking-wider font-semibold">
        <div>Price (USDT)</div>
        <div class="text-right">Size</div>
        <div class="text-right">Depth Accum</div>
      </div>

      <!-- Asks Ladder (Ascending from Mid) -->
      <div id="asks-ladder" class="flex flex-col-reverse overflow-hidden space-y-[1px] py-1 text-xs num-mono">
        <!-- Rendered Asks -->
      </div>

      <!-- Mid-Price & Spread Divider Bar -->
      <div class="bg-zinc-900/90 border-y border-zinc-800 py-1.5 px-3 my-1 flex justify-between items-center text-xs num-mono rounded-md">
        <div class="flex items-center gap-3">
          <span class="text-zinc-500 text-[10px] uppercase tracking-wider font-semibold">Spread</span>
          <span id="ladder-spread" class="font-bold text-white">$0.00</span>
          <span id="ladder-spread-bps" class="text-zinc-500 text-[11px]">(0.00 bps)</span>
        </div>
        <div class="flex items-center gap-2">
          <span class="text-zinc-500 text-[10px] uppercase tracking-wider font-semibold">Micro Bias:</span>
          <span id="micro-bias" class="font-bold text-zinc-300">NEUTRAL</span>
        </div>
      </div>

      <!-- Bids Ladder (Descending from Mid) -->
      <div id="bids-ladder" class="flex flex-col overflow-hidden space-y-[1px] py-1 text-xs num-mono">
        <!-- Rendered Bids -->
      </div>
    </section>

    <!-- Column 2: Paper Portfolio & Telemetry (5 Cols) -->
    <div class="lg:col-span-5 flex flex-col space-y-3.5">

      <!-- Paper Trading Portfolio Card -->
      <section class="glass-surface rounded-2xl p-4 flex flex-col space-y-3">
        <div class="flex justify-between items-center">
          <div class="flex items-center space-x-2">
            <span class="text-xs uppercase tracking-wider text-zinc-400 font-bold">Paper Portfolio</span>
            <span id="memory-badge" class="text-[9px] px-1.5 py-0.5 rounded bg-emerald-950/80 text-emerald-400 border border-emerald-800/80 font-bold tracking-wider flex items-center gap-1"><span class="w-1.5 h-1.5 rounded-full bg-emerald-400 animate-pulse"></span>PERSISTED</span>
          </div>
          <div class="flex items-center space-x-2">
            <span id="adaptive-regime-badge" class="text-[9px] px-1.5 py-0.5 rounded bg-zinc-800 text-zinc-300 font-semibold tracking-wider">REGIME: HIGH_ALPHA_CONVICTION</span>
            <span id="pos-status-badge" class="text-xs px-2 py-0.5 rounded-full font-bold bg-zinc-800 text-zinc-400">0 ACTIVE</span>
          </div>
        </div>

        <!-- Portfolio Overview Grid -->
        <div class="grid grid-cols-3 gap-2 bg-zinc-950/80 p-3 rounded-xl border border-zinc-800/80 text-xs num-mono">
          <div>
            <div class="text-zinc-500 text-[10px] uppercase tracking-wider font-semibold">Total Equity</div>
            <div id="port-equity" class="font-bold text-white text-sm tracking-tight">$100,000.00</div>
          </div>
          <div>
            <div class="text-zinc-500 text-[10px] uppercase tracking-wider font-semibold">Cash Available</div>
            <div id="port-cash" class="font-semibold text-zinc-300 text-sm tracking-tight">$100,000.00</div>
          </div>
          <div>
            <div class="text-zinc-500 text-[10px] uppercase tracking-wider font-semibold">Realized PnL</div>
            <div id="port-pnl" class="font-bold text-zinc-400 text-sm tracking-tight">$0.00 (+0.00%)</div>
          </div>
        </div>

        <!-- Learned Asset Allocation Weights Ribbon -->
        <div class="flex items-center justify-between text-[10px] num-mono bg-zinc-950/60 px-2.5 py-1.5 rounded-xl border border-zinc-900 text-zinc-400">
          <span class="text-zinc-500 font-semibold uppercase tracking-wider text-[9px]">Learned Multipliers:</span>
          <div id="asset-weights-display" class="flex items-center space-x-2">
            <span>BTC <span id="weight-BTCUSDT" class="text-white font-bold">1.00x</span></span>
            <span class="text-zinc-700">|</span>
            <span>ETH <span id="weight-ETHUSDT" class="text-white font-bold">1.00x</span></span>
            <span class="text-zinc-700">|</span>
            <span>SOL <span id="weight-SOLUSDT" class="text-white font-bold">1.00x</span></span>
            <span class="text-zinc-700">|</span>
            <span>DOGE <span id="weight-DOGEUSDT" class="text-white font-bold">1.00x</span></span>
          </div>
        </div>

        <!-- Active Multi-Asset Positions List -->
        <div>
          <div class="flex justify-between items-center text-[10px] uppercase tracking-wider text-zinc-500 font-semibold mb-1.5">
            <span>Open Risk Positions</span>
            <span id="active-positions-count" class="text-zinc-400 font-normal">0 open</span>
          </div>
          <div id="positions-list" class="space-y-1.5 max-h-[220px] overflow-y-auto pr-1">
            <div class="bg-zinc-950/60 rounded-xl border border-zinc-800/60 p-2.5 text-xs num-mono text-zinc-500 italic">
              Scanning OFI momentum setups across BTC, ETH, SOL, DOGE...
            </div>
          </div>
        </div>

        <!-- Performance & Rules Footer -->
        <div class="flex flex-col space-y-1 pt-1 border-t border-zinc-800/80 text-[11px] num-mono">
          <div class="flex justify-between text-zinc-400">
            <span id="port-adaptive-rules">TP: +0.30% | SL: -0.16% | OFI: ±0.28</span>
            <span id="port-compounding" class="text-zinc-300 font-semibold">Compounding: 1.00x</span>
          </div>
          <div class="flex justify-between text-zinc-500 text-[10px]">
            <span>Self-Learning Optimization: Active</span>
            <span id="port-winrate" class="font-medium text-zinc-300">Win Rate: 0.0% (0 trades)</span>
          </div>
        </div>
      </section>

      <!-- Order Flow Imbalance (OFI) Institutional Radar -->
      <section class="glass-surface rounded-2xl p-4 flex flex-col space-y-3">
        <div class="flex justify-between items-center">
          <div class="flex items-center space-x-2">
            <span class="text-xs uppercase tracking-wider text-zinc-400 font-bold">Order Flow Imbalance</span>
            <span id="ofi-asset-label" class="text-[10px] text-zinc-500 font-normal num-mono">(BTCUSDT)</span>
          </div>
          <span id="ofi-pill" class="text-[10px] px-2 py-0.5 rounded-full font-bold bg-zinc-800 text-zinc-400 uppercase tracking-wider">Neutral</span>
        </div>

        <!-- Minimalist Apple Slider Track -->
        <div class="relative w-full h-5 bg-zinc-950 rounded-full border border-zinc-800 overflow-hidden flex items-center px-1">
          <div class="absolute left-1/4 top-0 bottom-0 w-[1px] bg-zinc-800"></div>
          <div class="absolute left-1/2 top-0 bottom-0 w-[1px] bg-zinc-700"></div>
          <div class="absolute left-3/4 top-0 bottom-0 w-[1px] bg-zinc-800"></div>
          <div id="ofi-indicator" class="absolute h-3.5 w-2 bg-white rounded-full shadow-[0_0_8px_#ffffff] transition-all duration-100 ease-out" style="left: calc(50% - 4px);"></div>
        </div>

        <div class="flex justify-between text-[10px] text-zinc-500 uppercase tracking-wider font-semibold num-mono">
          <span class="text-red-400">Sell Aggression (-1.0)</span>
          <span id="ofi-value" class="text-white font-bold">0.000</span>
          <span class="text-emerald-400">Buy Aggression (+1.0)</span>
        </div>

        <!-- Depth Liquidity Split -->
        <div class="pt-2 border-t border-zinc-800/80">
          <div class="flex justify-between text-[11px] text-zinc-400 mb-1.5 num-mono">
            <span class="text-zinc-500 uppercase tracking-wider text-[10px]">Top 20 Liquidity Split</span>
            <span id="depth-ratio-text">50% : 50%</span>
          </div>
          <div class="w-full h-1.5 bg-zinc-950 rounded-full overflow-hidden flex border border-zinc-800/80">
            <div id="bid-depth-bar" class="h-full bg-emerald-500 transition-all duration-150" style="width: 50%;"></div>
            <div id="ask-depth-bar" class="h-full bg-red-500 transition-all duration-150" style="width: 50%;"></div>
          </div>
        </div>
      </section>

      <!-- Real-Time Execution Tape -->
      <section class="glass-surface rounded-2xl p-4 flex flex-col flex-1 min-h-[220px]">
        <div class="flex justify-between items-center mb-2">
          <div class="flex items-center space-x-2">
            <span class="text-xs uppercase tracking-wider text-zinc-400 font-bold">Execution Tape</span>
            <span id="tape-asset-label" class="text-[10px] text-zinc-500 num-mono">(BTCUSDT)</span>
          </div>
          <span class="text-[10px] text-zinc-500 uppercase tracking-wider">Tick Aggr</span>
        </div>

        <div class="grid grid-cols-4 text-[10px] uppercase tracking-wider text-zinc-500 border-b border-zinc-800 pb-1 px-1 font-semibold">
          <div>Time</div>
          <div>Side</div>
          <div class="text-right">Price</div>
          <div class="text-right">Size</div>
        </div>

        <div id="trades-feed" class="flex-1 overflow-y-auto max-h-[220px] text-xs num-mono space-y-0.5 pt-1">
          <!-- Real trades -->
        </div>
      </section>

    </div>
  </main>

  <script>
    let activeSymbol = 'BTCUSDT';
    let latestData = null;
    let livePaused = false;

    const elConnStatus = document.getElementById('connection-status');
    const elStatusDot = document.getElementById('status-dot');
    const elLadderSymbol = document.getElementById('active-ladder-symbol');
    const elMidPrice = document.getElementById('mid-price');
    const elMicroSkew = document.getElementById('micro-skew');
    const elSpread = document.getElementById('spread');
    const elEventRate = document.getElementById('event-rate');

    const elAsksLadder = document.getElementById('asks-ladder');
    const elBidsLadder = document.getElementById('bids-ladder');
    const elLadderSpread = document.getElementById('ladder-spread');
    const elLadderSpreadBps = document.getElementById('ladder-spread-bps');
    const elMicroBias = document.getElementById('micro-bias');

    const elOfiValue = document.getElementById('ofi-value');
    const elOfiIndicator = document.getElementById('ofi-indicator');
    const elOfiPill = document.getElementById('ofi-pill');
    const elOfiAssetLabel = document.getElementById('ofi-asset-label');
    const elTapeAssetLabel = document.getElementById('tape-asset-label');
    const elBidDepthBar = document.getElementById('bid-depth-bar');
    const elAskDepthBar = document.getElementById('ask-depth-bar');
    const elDepthRatioText = document.getElementById('depth-ratio-text');
    const elTradesFeed = document.getElementById('trades-feed');

    const elPortEquity = document.getElementById('port-equity');
    const elPortCash = document.getElementById('port-cash');
    const elPortPnl = document.getElementById('port-pnl');
    const elPortWinrate = document.getElementById('port-winrate');
    const elPosBadge = document.getElementById('pos-status-badge');
    const elPositionsList = document.getElementById('positions-list');
    const elActivePosCount = document.getElementById('active-positions-count');
    const elAdaptiveBadge = document.getElementById('adaptive-regime-badge');
    const elPortAdaptiveRules = document.getElementById('port-adaptive-rules');
    const elPortCompounding = document.getElementById('port-compounding');

    function selectSymbol(sym) {
      activeSymbol = sym;

      ['BTCUSDT', 'ETHUSDT', 'SOLUSDT', 'DOGEUSDT'].forEach(s => {
        const btn = document.getElementById('tab-' + s);
        const card = document.getElementById('card-' + s);
        if (btn) {
          // classList, not className: <lg-segmented> adds its own option class.
          btn.classList.toggle('segment-active', s === sym);
        }
        if (card) {
          if (s === sym) {
            card.className = 'glass-surface cursor-pointer rounded-xl p-2.5 flex items-center justify-between border-l-2 border-l-white bg-zinc-900/40 transition-all';
          } else {
            card.className = 'glass-surface cursor-pointer rounded-xl p-2.5 flex items-center justify-between border-l-2 border-l-transparent transition-all hover:bg-zinc-900/60';
          }
        }
      });

      elLadderSymbol.textContent = sym;
      elOfiAssetLabel.textContent = `(${sym})`;
      elTapeAssetLabel.textContent = `(${sym})`;

      if (latestData) {
        render(latestData);
      }
    }

    const wsProtocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const wsUrl = `${wsProtocol}//${window.location.host}/ws`;
    let ws;

    function connect() {
      ws = new WebSocket(wsUrl);

      ws.onopen = () => {
        elConnStatus.textContent = 'Synchronized with Binance Spot L2';
        elStatusDot.className = 'w-1.5 h-1.5 rounded-full bg-emerald-500 animate-pulse';
      };

      ws.onmessage = (event) => {
        try {
          latestData = JSON.parse(event.data);
          if (!livePaused) {
            render(latestData);
          }
        } catch (e) {
          console.error('Error parsing telemetry payload:', e);
        }
      };

      ws.onclose = () => {
        elConnStatus.textContent = 'Disconnected. Reconnecting...';
        elStatusDot.className = 'w-1.5 h-1.5 rounded-full bg-red-500';
        setTimeout(connect, 1000);
      };

      ws.onerror = () => ws.close();
    }

    // Liquid Glass switch (liquidglass.dev): the native checkbox inside
    // <lg-switch> bubbles a real `change` event; e.target.checked is the
    // source of truth whether or not the custom element has upgraded.
    const lgLive = document.getElementById('lg-live');
    if (lgLive) {
      lgLive.addEventListener('change', (event) => {
        livePaused = !event.target.checked;
        if (livePaused) {
          elConnStatus.textContent = 'View paused locally (engine still running)';
        } else {
          elConnStatus.textContent = 'Synchronized with Binance Spot L2';
          if (latestData) render(latestData);
        }
      });
    }

    // Backdrop brightness slider: dims the wallpaper the glass refracts.
    const bgSlider = document.getElementById('bg-slider');
    function applyBgBright(v) {
      document.documentElement.style.setProperty('--bg-bright', (Number(v) / 100).toFixed(2));
    }
    if (bgSlider) {
      const savedBg = localStorage.getItem('kairos-bg-bright');
      if (savedBg) {
        applyBgBright(savedBg);
        const syncBg = () => {
          const inp = bgSlider.querySelector('input');
          if (inp) { inp.value = savedBg; }
        };
        syncBg();
        window.addEventListener('load', syncBg);
      }
      bgSlider.addEventListener('input', (event) => {
        applyBgBright(event.target.value);
        localStorage.setItem('kairos-bg-bright', event.target.value);
      });
    }

    function formatPrice(sym, val) {
      if (val === null || val === undefined) return '--.--';
      return sym === 'DOGEUSDT' ? val.toFixed(5) : val.toFixed(2);
    }

    function render(data) {
      // 1. Update Ribbon for all coins
      if (data.symbols) {
        ['BTCUSDT', 'ETHUSDT', 'SOLUSDT', 'DOGEUSDT'].forEach(sym => {
          const mkt = data.symbols[sym];
          if (!mkt || !mkt.metrics) return;
          const m = mkt.metrics;

          const pEl = document.getElementById('ribbon-price-' + sym);
          const oEl = document.getElementById('ribbon-ofi-' + sym);
          const sEl = document.getElementById('ribbon-spread-' + sym);
          const posEl = document.getElementById('ribbon-pos-' + sym);

          if (pEl && m.mid_price) pEl.textContent = `$${formatPrice(sym, m.mid_price)}`;
          if (sEl && m.spread_bps) sEl.textContent = `${m.spread_bps.toFixed(2)} bps`;
          if (oEl) {
            const ofi = m.ofi_normalized || 0.0;
            oEl.textContent = `OFI ${ofi >= 0 ? '+' : ''}${ofi.toFixed(2)}`;
            oEl.className = ofi > 0.25 ? 'text-[10px] font-semibold text-emerald-400' : (ofi < -0.25 ? 'text-[10px] font-semibold text-red-400' : 'text-[10px] text-zinc-400');
          }

          if (posEl && data.portfolio && data.portfolio.positions) {
            const pos = data.portfolio.positions.find(p => p.symbol === sym);
            if (pos) {
              const isLong = pos.side === 'Bid';
              posEl.textContent = isLong ? 'LONG' : 'SHORT';
              posEl.className = isLong
                ? 'text-[9px] px-1 py-0.2 rounded font-semibold bg-emerald-950 text-emerald-400 border border-emerald-800 animate-pulse'
                : 'text-[9px] px-1 py-0.2 rounded font-semibold bg-red-950 text-red-400 border border-red-800 animate-pulse';
            } else {
              posEl.textContent = 'FLAT';
              posEl.className = 'text-[9px] px-1 py-0.2 rounded font-semibold bg-zinc-800 text-zinc-400';
            }
          }
        });
      }

      // 2. Resolve Active Market Data
      let activeMarket = null;
      if (data.symbols && data.symbols[activeSymbol]) {
        activeMarket = data.symbols[activeSymbol];
      } else {
        activeMarket = {
          symbol: activeSymbol,
          metrics: data.metrics,
          bids: data.bids || [],
          asks: data.asks || [],
          recent_trades: data.recent_trades || [],
        };
      }

      const m = activeMarket.metrics;
      if (!m) return;

      // Header Metrics
      if (m.mid_price) elMidPrice.textContent = `$${formatPrice(activeSymbol, m.mid_price)}`;
      if (m.spread) {
        const bps = m.spread_bps ? `${m.spread_bps.toFixed(2)} bps` : '';
        elSpread.textContent = `$${formatPrice(activeSymbol, m.spread)} (${bps})`;
        elLadderSpread.textContent = `$${formatPrice(activeSymbol, m.spread)}`;
        elLadderSpreadBps.textContent = `(${bps})`;
      }
      elEventRate.textContent = `${data.events_per_sec} ev/s`;

      // Micro Skew
      if (m.mid_price && m.micro_price) {
        const diff = m.micro_price - m.mid_price;
        const bpsSkew = (diff / m.mid_price) * 10000;
        const sign = diff >= 0 ? '+' : '';
        elMicroSkew.textContent = `${sign}${bpsSkew.toFixed(2)} bps`;
        elMicroSkew.className = diff >= 0 ? 'text-xs font-semibold text-emerald-400' : 'text-xs font-semibold text-red-400';

        const threshold = activeSymbol === 'DOGEUSDT' ? 0.00005 : 0.04;
        if (diff > threshold) {
          elMicroBias.textContent = `BUY SKEW (+${bpsSkew.toFixed(2)} bps)`;
          elMicroBias.className = 'font-bold text-emerald-400';
        } else if (diff < -threshold) {
          elMicroBias.textContent = `SELL SKEW (${bpsSkew.toFixed(2)} bps)`;
          elMicroBias.className = 'font-bold text-red-400';
        } else {
          elMicroBias.textContent = 'BALANCED';
          elMicroBias.className = 'font-bold text-zinc-400';
        }
      }

      // OFI Gauge
      const ofi = m.ofi_normalized || 0.0;
      elOfiValue.textContent = `${ofi >= 0 ? '+' : ''}${ofi.toFixed(3)}`;
      const gaugePos = ((ofi + 1.0) / 2.0) * 100;
      elOfiIndicator.style.left = `calc(${Math.max(2, Math.min(98, gaugePos))}% - 4px)`;

      if (ofi > 0.25) {
        elOfiPill.textContent = 'Aggressive Buying';
        elOfiPill.className = 'text-[10px] px-2 py-0.5 rounded-full font-bold bg-emerald-950 text-emerald-400 border border-emerald-800 uppercase tracking-wider';
      } else if (ofi < -0.25) {
        elOfiPill.textContent = 'Aggressive Selling';
        elOfiPill.className = 'text-[10px] px-2 py-0.5 rounded-full font-bold bg-red-950 text-red-400 border border-red-800 uppercase tracking-wider';
      } else {
        elOfiPill.textContent = 'Neutral Flow';
        elOfiPill.className = 'text-[10px] px-2 py-0.5 rounded-full font-bold bg-zinc-800 text-zinc-400 uppercase tracking-wider';
      }

      // Depth Imbalance Split
      const bidRatio = (m.depth_imbalance_ratio || 0.5) * 100;
      const askRatio = 100 - bidRatio;
      elBidDepthBar.style.width = `${bidRatio}%`;
      elAskDepthBar.style.width = `${askRatio}%`;
      elDepthRatioText.textContent = `${bidRatio.toFixed(1)}% Bids / ${askRatio.toFixed(1)}% Asks`;

      // Render Multi-Asset Paper Portfolio
      const port = data.portfolio;
      if (port) {
        elPortEquity.textContent = `$${port.total_equity.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
        elPortCash.textContent = `$${port.available_cash.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
        const pnlSign = port.total_realized_pnl >= 0 ? '+' : '';
        const pnlPct = (port.total_realized_pnl / port.initial_balance) * 100;
        elPortPnl.textContent = `${pnlSign}$${port.total_realized_pnl.toFixed(2)} (${pnlSign}${pnlPct.toFixed(2)}%)`;
        elPortPnl.className = port.total_realized_pnl >= 0 ? 'font-bold text-emerald-400 text-sm tracking-tight' : 'font-bold text-red-400 text-sm tracking-tight';

        if (elAdaptiveBadge) {
          elAdaptiveBadge.textContent = `REGIME: ${port.adaptive_regime || 'HIGH_ALPHA_CONVICTION'}`;
          if (port.adaptive_regime === 'HYPER_COMPOUNDING') {
            elAdaptiveBadge.className = 'text-[9px] px-1.5 py-0.5 rounded bg-emerald-950 text-emerald-400 border border-emerald-800 font-semibold tracking-wider';
          } else if (port.adaptive_regime === 'DEFENSIVE_SURVIVAL') {
            elAdaptiveBadge.className = 'text-[9px] px-1.5 py-0.5 rounded bg-zinc-850 text-amber-400 border border-amber-900/60 font-semibold tracking-wider';
          } else {
            elAdaptiveBadge.className = 'text-[9px] px-1.5 py-0.5 rounded bg-zinc-800 text-zinc-300 font-semibold tracking-wider';
          }
        }

        if (port.asset_weights) {
          for (const [sym, w] of Object.entries(port.asset_weights)) {
            const el = document.getElementById('weight-' + sym);
            if (el) {
              el.textContent = `${w.toFixed(2)}x`;
              if (w > 1.05) {
                el.className = 'text-emerald-400 font-bold';
              } else if (w < 0.95) {
                el.className = 'text-red-400 font-bold';
              } else {
                el.className = 'text-white font-bold';
              }
            }
          }
        }

        if (elPortAdaptiveRules) {
          const tp = ((port.dynamic_tp_pct || 0.016) * 100).toFixed(2);
          const sl = ((port.dynamic_sl_pct || -0.0075) * 100).toFixed(2);
          const ofi = (port.dynamic_ofi_threshold || 0.20).toFixed(2);
          elPortAdaptiveRules.textContent = `TP: +${tp}% | SL: ${sl}% | OFI: ±${ofi}`;
        }

        if (elPortCompounding) {
          elPortCompounding.textContent = `Compounding: ${(port.compounding_multiplier || 1.0).toFixed(2)}x`;
        }

        elPortWinrate.textContent = `Win Rate: ${port.win_rate.toFixed(1)}% (${port.total_trades} closed)`;

        const positions = port.positions || (port.position ? [port.position] : []);
        elActivePosCount.textContent = `${positions.length} open`;

        if (positions.length > 0) {
          elPosBadge.textContent = `${positions.length} ACTIVE`;
          elPosBadge.className = 'text-xs px-2 py-0.5 rounded-full font-bold bg-emerald-950 text-emerald-400 border border-emerald-800 animate-pulse';

          let posHtml = '';
          positions.forEach(pos => {
            const isLong = pos.side === 'Bid';
            const retPct = (pos.return_pct * 100).toFixed(2);
            const pnlColor = pos.unrealized_pnl >= 0 ? 'text-emerald-400' : 'text-red-400';
            const pnlSignStr = pos.unrealized_pnl >= 0 ? '+' : '';

            const ratchetBadge = (pos.ratchet_level && pos.ratchet_level > 0)
              ? `<span class="px-1.5 py-0.2 rounded bg-emerald-950 text-emerald-400 border border-emerald-800 text-[9px] font-bold">RATCHET L${pos.ratchet_level}</span>`
              : (pos.breakeven_locked
                ? `<span class="px-1.5 py-0.2 rounded bg-emerald-950 text-emerald-400 border border-emerald-800 text-[9px] font-bold">BE LOCKED</span>`
                : `<span class="text-zinc-500 text-[10px]">OFI: ${(pos.trigger_ofi || 0).toFixed(2)}</span>`);

            const trailingStopText = pos.trailing_stop_price
              ? `<span class="text-emerald-400 font-semibold">Stop: $${formatPrice(pos.symbol || activeSymbol, pos.trailing_stop_price)}</span>`
              : `<span>Mark: $${formatPrice(pos.symbol || activeSymbol, pos.current_price)}</span>`;

            posHtml += `
              <div class="bg-zinc-950/80 rounded-xl border border-zinc-800/80 p-2.5 text-xs num-mono space-y-1">
                <div class="flex justify-between items-center font-bold">
                  <div class="flex items-center space-x-1.5">
                    <span class="px-1.5 py-0.5 rounded ${isLong ? 'bg-emerald-950 text-emerald-400 border border-emerald-800' : 'bg-red-950 text-red-400 border border-red-800'} text-[10px]">
                      ${isLong ? 'LONG' : 'SHORT'}
                    </span>
                    <span class="text-white">${pos.symbol || activeSymbol}</span>
                    <span class="text-zinc-500 font-normal">× ${pos.quantity.toFixed(4)}</span>
                  </div>
                  <span class="${pnlColor}">${pnlSignStr}$${pos.unrealized_pnl.toFixed(2)} (${pnlSignStr}${retPct}%)</span>
                </div>
                <div class="flex justify-between items-center text-zinc-500 text-[10px] pt-0.5 border-t border-zinc-900">
                  <span>Entry: $${formatPrice(pos.symbol || activeSymbol, pos.entry_price)}</span>
                  ${trailingStopText}
                  ${ratchetBadge}
                </div>
              </div>
            `;
          });
          elPositionsList.innerHTML = posHtml;
        } else {
          elPosBadge.textContent = '0 ACTIVE';
          elPosBadge.className = 'text-xs px-2 py-0.5 rounded-full font-bold bg-zinc-800 text-zinc-400';
          elPositionsList.innerHTML = '<div class="bg-zinc-950/60 rounded-xl border border-zinc-800/60 p-2.5 text-xs num-mono text-zinc-500 italic">Scanning OFI momentum setups across BTC, ETH, SOL, DOGE...</div>';
        }
      }

      // Render Order Depth Ladders
      renderLadder(elAsksLadder, activeMarket.asks.slice(0, 15), 'ask');
      renderLadder(elBidsLadder, activeMarket.bids.slice(0, 15), 'bid');

      // Render Trades Tape
      if (activeMarket.recent_trades && activeMarket.recent_trades.length > 0) {
        renderTrades(activeMarket.recent_trades.slice(0, 20));
      }
    }

    function renderLadder(container, levels, side) {
      if (!levels || levels.length === 0) return;
      const maxCum = Math.max(...levels.map(l => l.cumulative_quantity || l.quantity), 1.0);

      let html = '';
      levels.forEach(lvl => {
        const pct = Math.min(100, ((lvl.cumulative_quantity || lvl.quantity) / maxCum) * 100);
        const barClass = side === 'ask' ? 'depth-ask-bar' : 'depth-bid-bar';
        const colorClass = side === 'ask' ? 'text-red-400 font-semibold' : 'text-emerald-400 font-semibold';

        html += `
          <div class="relative grid grid-cols-3 px-2 py-0.5 rounded hover:bg-zinc-900/60 transition-colors">
            <div class="absolute inset-y-0 ${side === 'ask' ? 'right-0' : 'left-0'} ${barClass} pointer-events-none rounded" style="width: ${pct}%;"></div>
            <div class="relative z-10 ${colorClass}">$${formatPrice(activeSymbol, lvl.price)}</div>
            <div class="relative z-10 text-right text-zinc-200">${lvl.quantity.toFixed(4)}</div>
            <div class="relative z-10 text-right text-zinc-500">${(lvl.cumulative_quantity || lvl.quantity).toFixed(4)}</div>
          </div>
        `;
      });
      container.innerHTML = html;
    }

    function renderTrades(trades) {
      let html = '';
      trades.forEach(t => {
        const timeStr = new Date(t.timestamp).toLocaleTimeString();
        const isSell = t.is_buyer_maker;
        const sideBadge = isSell
          ? '<span class="text-red-400 font-semibold">SELL</span>'
          : '<span class="text-emerald-400 font-semibold">BUY</span>';
        const priceColor = isSell ? 'text-red-300' : 'text-emerald-300';
        const price = (t.price / 100000);
        const qty = (t.quantity / 10000).toFixed(4);

        html += `
          <div class="grid grid-cols-4 px-1 py-0.5 border-b border-zinc-900/80 hover:bg-zinc-900/40">
            <div class="text-zinc-500 text-[11px]">${timeStr}</div>
            <div class="text-[11px]">${sideBadge}</div>
            <div class="text-right ${priceColor}">${formatPrice(activeSymbol, price)}</div>
            <div class="text-right text-zinc-300">${qty}</div>
          </div>
        `;
      });
      elTradesFeed.innerHTML = html;
    }

    connect();
  </script>
</body>
</html>
"#;
