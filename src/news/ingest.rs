//! News ingestion for the defensive circuit breaker.
//!
//! Polls RSS headline feeds, scans titles against the grouped keyword
//! corpus, and publishes a directive (halt entries / blocked symbols) that
//! the trader consumes every tick. This module never opens trades: the
//! worst it can do is stop entries. On corpus load failure it publishes a
//! fail-closed directive (entries halted) and exits — a missing keyword
//! file must never silently disarm the breaker.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{error, info, warn};

use super::keywords::KeywordDb;
use super::react::{Action, NewsBreaker};

/// RSS headline sources polled by the breaker. Deliberately ordinary
/// republication feeds: the breaker reacts in minutes (halt/block), so
/// millisecond latency races against HFT are explicitly not attempted.
pub const DEFAULT_FEEDS: [&str; 4] = [
    // CoinDesk's RSS sits behind a Vercel bot checkpoint: script GETs get
    // HTTP 429 `x-vercel-mitigated: deny` from every IP (verified Pi +
    // workstation, Dec 2026) while HEAD returns a cached 200, so the old
    // feed failed forever. Cointelegraph's RSS serves script clients 200.
    "https://cointelegraph.com/rss",
    "https://decrypt.co/feed",
    "https://www.federalreserve.gov/feeds/press_all.xml",
    "https://www.sec.gov/news/pressreleases.rss",
];

const POLL_INTERVAL_SECS: u64 = 180;
/// Longest enforced per-feed backoff (30m) even if Retry-After asks longer;
/// the breaker re-probes after this rather than going dark for hours.
const MAX_BACKOFF_SECS: u64 = 1800;
pub const NEWS_LOG_PATH: &str = "data/news_log.jsonl";

fn action_label(action: &Action) -> String {
    match action {
        Action::LogOnly => "log only".to_string(),
        Action::HaltNewEntries { mins } => format!("halt entries {}m", mins),
        Action::BlockSymbol { mins } => format!("block symbol {}m", mins),
        Action::WidenStops { mult } => format!("widen stops x{:.1}", mult),
    }
}

fn append_news_log_at(path: &str, entry: &serde_json::Value) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{entry}")
}

fn append_news_log(entry: &serde_json::Value) {
    if let Err(e) = append_news_log_at(NEWS_LOG_PATH, entry) {
        warn!("news log append failed (continuing): {}", e);
    }
}
const KNOWN_SYMBOLS: [&str; 4] = ["BTCUSDT", "ETHUSDT", "SOLUSDT", "DOGEUSDT"];
const BARE_TICKERS: [(&str, &str); 4] = [
    ("BTC", "BTCUSDT"),
    ("ETH", "ETHUSDT"),
    ("SOL", "SOLUSDT"),
    ("DOGE", "DOGEUSDT"),
];

/// Snapshot of breaker state consumed by the trader each tick.
#[derive(Debug, Clone)]
pub struct NewsDirective {
    pub halt_entries: bool,
    pub blocked_symbols: Vec<String>,
}

impl NewsDirective {
    /// Fail-closed default: entries halted until the breaker proves armed.
    pub fn fail_closed() -> Self {
        Self {
            halt_entries: true,
            blocked_symbols: Vec::new(),
        }
    }
}

/// Extract `<title>...</title>` contents from RSS/Atom XML (hand-rolled,
/// dependency-free; headlines only). Feed-level channel titles are kept —
/// scanning them costs nothing and dedupe handles repeats.
fn extract_titles(xml: &str) -> Vec<String> {
    let mut titles = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<title") {
        let after_tag = &rest[start..];
        let Some(gt) = after_tag.find('>') else { break };
        let body = &after_tag[gt + 1..];
        let Some(end) = body.find("</title>") else { break };
        let raw = body[..end].trim();
        if !raw.is_empty() {
            titles.push(decode_entities(raw));
        }
        rest = &body[end..];
    }
    titles
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

/// Symbols mentioned in a headline: full `BTCUSDT`-style tickers anywhere,
/// bare tickers (`BTC`, `ETH`, ...) only as whole words.
fn extract_symbols(text: &str) -> Vec<String> {
    let upper = text.to_ascii_uppercase();
    let mut found: Vec<String> = Vec::new();
    for sym in KNOWN_SYMBOLS {
        if upper.contains(sym) && !found.contains(&sym.to_string()) {
            found.push(sym.to_string());
        }
    }
    let tokens: Vec<&str> = upper.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    for (bare, full) in BARE_TICKERS {
        if tokens.contains(&bare) && !found.contains(&full.to_string()) {
            found.push(full.to_string());
        }
    }
    found.sort();
    found
}

/// A corpus that parses to zero patterns (empty file, or every line
/// unknown/malformed) must be treated as a load failure: publishing a
/// normal directive from it would silently disarm the breaker.
fn validate_db(db: &KeywordDb) -> Result<(), String> {
    if db.is_empty() {
        return Err("corpus contains zero patterns".to_string());
    }
    Ok(())
}

/// Directive for one poll cycle. A cycle where every feed failed forces a
/// halt regardless of breaker state: publishing "not halted" from a blind
/// breaker would silently disarm it (fail-open), which the module contract
/// forbids.
fn compute_directive(breaker_halted: bool, cycle_ok: bool, blocked: Vec<String>) -> NewsDirective {
    NewsDirective {
        halt_entries: breaker_halted || !cycle_ok,
        blocked_symbols: blocked,
    }
}

/// Freshness window for feed items: at most 6h old, at most 1h in the
/// future. Undated items are processed (cannot judge their age).
const MAX_ITEM_AGE_SECS: i64 = 6 * 3_600;
const MAX_FUTURE_SKEW_SECS: i64 = 3_600;

fn is_fresh(published_secs: Option<i64>, now: i64) -> bool {
    match published_secs {
        None => true,
        Some(ts) => ts >= now - MAX_ITEM_AGE_SECS && ts <= now + MAX_FUTURE_SKEW_SECS,
    }
}

/// Per-feed failure backoff in poll cycles: 1->2, 2->4, 3->8, then capped.
fn backoff_cycles(streak: u32) -> u32 {
    if streak == 0 {
        0
    } else {
        (1u32 << streak.min(4)).min(16)
    }
}

/// Backoff seconds for a failure streak, honoring Retry-After when the
/// server sends one (the old loop ignored it and re-hammered 429s every
/// ~10m forever). Jitter (streak-derived, <=29s) keeps feeds out of sync.
fn backoff_secs(streak: u32, retry_after_secs: Option<u64>) -> u64 {
    let base = (POLL_INTERVAL_SECS * u64::from(backoff_cycles(streak))).min(MAX_BACKOFF_SECS);
    let jitter = u64::from(streak.wrapping_mul(7) % 30);
    base.max(retry_after_secs.unwrap_or(0)).min(MAX_BACKOFF_SECS) + jitter
}

/// Success streak decay: one lucky 200 between 429s must NOT reset the
/// backoff (that reset loop is why CoinDesk was retried at full rate for
/// days). Two consecutive successes clear the streak.
fn streak_after_success(streak: u32, consec_ok: u32) -> (u32, u32) {
    if consec_ok + 1 >= 2 {
        (0, 0)
    } else {
        (streak, consec_ok + 1)
    }
}

fn parse_retry_after(value: &str, now_secs: i64) -> Option<u64> {
    let v = value.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(secs);
    }
    // HTTP-date form.
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(v) {
        let d = dt.timestamp() - now_secs;
        if d > 0 {
            return Some(d as u64);
        }
    }
    None
}

/// A 200 whose body is an HTML bot-checkpoint page (Vercel/Cloudflare)
/// is a failure, not an empty feed: treating it as success reset the
/// backoff streak and marked the cycle healthy while blind.
fn is_html_checkpoint(body: &str) -> bool {
    let head = body.trim_start().to_ascii_lowercase();
    head.starts_with("<!doctype") || head.starts_with("<html")
}

fn looks_like_feed(body: &str) -> bool {
    body.contains("<item") || body.contains("<entry") || body.contains("<rss") || body.contains("<feed")
}

/// Per-feed runtime state: backoff circuit breaker + conditional-GET
/// validators. A feed that 404s three cycles running is disabled outright
/// (the old loop retried the dead Fed URL forever at full rate).
#[derive(Debug, Default)]
struct FeedState {
    streak: u32,
    consec_ok: u32,
    not_found_streak: u32,
    disabled: bool,
    skip_until: Option<Instant>,
    etag: Option<String>,
    last_modified: Option<String>,
}

enum FetchOk {
    Items(Vec<FeedItem>, Option<String>, Option<String>),
    NotModified(Option<String>, Option<String>),
}

struct FetchFail {
    msg: String,
    retry_after_secs: Option<u64>,
    status: Option<u16>,
}

#[derive(Debug, Clone)]
struct FeedItem {
    title: String,
    published_secs: Option<i64>,
}

fn parse_pub_date(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(s) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    // Fallback for feeds with wrong/missing weekday labels: drop the
    // weekday field and parse the numeric core directly.
    let no_weekday = s.split_once(", ").map(|(_, rest)| rest).unwrap_or(s);
    let normalized = no_weekday.replace(" GMT", " +0000").replace(" UT", " +0000");
    if let Ok(dt) = chrono::DateTime::parse_from_str(&normalized, "%d %b %Y %H:%M:%S %z") {
        return Some(dt.timestamp());
    }
    None
}

/// Extract per-item (title, optional publish epoch) pairs from RSS <item>
/// or Atom <entry> segments.
fn extract_items(xml: &str) -> Vec<FeedItem> {
    let mut items = Vec::new();
    let mut rest = xml;
    loop {
        let next_item = rest.find("<item").map(|i| i);
        let next_entry = rest.find("<entry").map(|i| i);
        let start = match (next_item, next_entry) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let segment = &rest[start..];
        let end = segment
            .find("</item>")
            .map(|i| i + 7)
            .or_else(|| segment.find("</entry>").map(|i| i + 8))
            .unwrap_or(segment.len());
        let seg = &segment[..end];
        if let Some(title) = extract_tag_text(seg, "title") {
            let published = ["pubDate", "published", "updated", "dc:date"]
                .iter()
                .find_map(|tag| extract_tag_text(seg, tag))
                .and_then(|d| parse_pub_date(&d));
            items.push(FeedItem {
                title: decode_entities(title.trim()),
                published_secs: published,
            });
        }
        rest = &segment[end..];
        if rest.is_empty() {
            break;
        }
    }
    items
}

fn extract_tag_text<'a>(seg: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let start = seg.find(&open)?;
    let after = &seg[start..];
    let gt = after.find('>')?;
    let body = &after[gt + 1..];
    let close = format!("</{tag}>");
    let end = body.find(&close)?;
    Some(&body[..end])
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Long-running ingest loop. Owns the keyword DB and breaker; publishes
/// directives on `tx`. Returns only if the corpus fails to load (after
/// publishing the fail-closed directive) or the receiver hangs up.
pub async fn run_ingest(corpus_path: String, tx: watch::Sender<NewsDirective>) {
    let db = match KeywordDb::load(&corpus_path) {
        Ok(db) => db,
        Err(e) => {
            error!(
                "NEWS BREAKER corpus load failed ({}): {}; entries FAIL-CLOSED halted",
                corpus_path, e
            );
            let _ = tx.send(NewsDirective::fail_closed());
            return;
        }
    };
    if let Err(e) = validate_db(&db) {
        error!("NEWS BREAKER corpus validation failed ({}): {}; entries FAIL-CLOSED halted", corpus_path, e);
        let _ = tx.send(NewsDirective::fail_closed());
        return;
    }
    let stats = db.stats();
    info!(
        "NEWS BREAKER armed: {} patterns from {} ({} unknown lines skipped)",
        db.len(),
        corpus_path,
        stats.unknown_lines
    );

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent("KairosNewsBreaker/1.0 (paper-trading circuit breaker; contact: local@localhost)")
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            error!("NEWS BREAKER http client failed: {}; entries FAIL-CLOSED", e);
            let _ = tx.send(NewsDirective::fail_closed());
            return;
        }
    };

    let mut breaker = NewsBreaker::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut seen_order: VecDeque<String> = VecDeque::new();
    let mut blocked_mirror: HashMap<String, i64> = HashMap::new();
    let mut feed_state: HashMap<&'static str, FeedState> = HashMap::new();

    loop {
        let now = now_secs();
        let mut cycle_ok = false;
        let mut stale_skipped: usize = 0;

        // Fetch all due feeds concurrently (was sequential: one slow/dead
        // feed at the 10s timeout delayed every other feed each cycle).
        let mut tasks = tokio::task::JoinSet::new();
        for feed in DEFAULT_FEEDS {
            let state = feed_state.entry(feed).or_default();
            if state.disabled {
                continue;
            }
            if state.skip_until.map_or(false, |until| Instant::now() < until) {
                continue;
            }
            let client = client.clone();
            let etag = state.etag.clone();
            let last_modified = state.last_modified.clone();
            tasks.spawn(async move {
                let r = fetch_feed(&client, feed, etag.as_deref(), last_modified.as_deref()).await;
                (feed, r)
            });
        }
        let mut results: Vec<(&'static str, Result<FetchOk, FetchFail>)> = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok(pair) = joined {
                results.push(pair);
            }
        }
        for (feed, result) in results {
            let state = feed_state.entry(feed).or_default();
            match result {
                Ok(FetchOk::Items(items, etag, last_modified)) => {
                    cycle_ok = true;
                    let (s, c) = streak_after_success(state.streak, state.consec_ok);
                    state.streak = s;
                    state.consec_ok = c;
                    state.skip_until = None;
                    state.not_found_streak = 0;
                    if etag.is_some() {
                        state.etag = etag;
                    }
                    if last_modified.is_some() {
                        state.last_modified = last_modified;
                    }
                    for item in items {
                        if !seen.insert(item.title.clone()) {
                            continue;
                        }
                        seen_order.push_back(item.title.clone());
                        if !is_fresh(item.published_secs, now) {
                            stale_skipped += 1;
                            continue;
                        }
                        process_headline(&item.title, &db, &mut breaker, &mut blocked_mirror, now);
                    }
                }
                Ok(FetchOk::NotModified(etag, last_modified)) => {
                    cycle_ok = true;
                    let (s, c) = streak_after_success(state.streak, state.consec_ok);
                    state.streak = s;
                    state.consec_ok = c;
                    state.skip_until = None;
                    state.not_found_streak = 0;
                    if etag.is_some() {
                        state.etag = etag;
                    }
                    if last_modified.is_some() {
                        state.last_modified = last_modified;
                    }
                }
                Err(e) => {
                    state.consec_ok = 0;
                    state.streak += 1;
                    if e.status == Some(404) {
                        state.not_found_streak += 1;
                    } else {
                        state.not_found_streak = 0;
                    }
                    let secs = backoff_secs(state.streak, e.retry_after_secs);
                    state.skip_until = Some(Instant::now() + Duration::from_secs(secs));
                    warn!(
                        "NEWS feed {} fetch failed: {} (backing off {}s, streak {})",
                        feed, e.msg, secs, state.streak
                    );
                    if state.not_found_streak >= 3 {
                        state.disabled = true;
                        error!(
                            "NEWS feed {} returned 404 three cycles running; feed disabled (remove/fix URL in DEFAULT_FEEDS)",
                            feed
                        );
                    }
                }
            }
        }
        if stale_skipped > 0 {
            info!("NEWS cycle: skipped {} stale headlines (>{}h old)", stale_skipped, MAX_ITEM_AGE_SECS / 3600);
        }
        // Evict oldest titles instead of clearing the whole seen set (a full
        // clear re-scanned every backlog headline and re-fired stale halts).
        while seen.len() > 10_000 {
            match seen_order.pop_front() {
                Some(old) => {
                    seen.remove(&old);
                }
                None => break,
            }
        }

        breaker.purge_expired(now);
        blocked_mirror.retain(|sym, _| breaker.symbol_blocked(sym, now));
        let directive = compute_directive(
            breaker.entries_halted(now),
            cycle_ok,
            blocked_mirror.keys().cloned().collect(),
        );
        if tx.send(directive).is_err() {
            info!("NEWS BREAKER receiver dropped; ingest task ending");
            return;
        }

        tokio::time::sleep(Duration::from_secs(POLL_INTERVAL_SECS)).await;
    }
}

async fn fetch_feed(
    client: &reqwest::Client,
    url: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<FetchOk, FetchFail> {
    let mut req = client.get(url);
    if let Some(e) = etag {
        req = req.header("If-None-Match", e);
    }
    if let Some(lm) = last_modified {
        req = req.header("If-Modified-Since", lm);
    }
    let resp = req.send().await.map_err(|e| FetchFail {
        msg: e.to_string(),
        retry_after_secs: None,
        status: None,
    })?;
    let status = resp.status();
    let fresh_etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let fresh_lm = resp
        .headers()
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    if status.as_u16() == 304 {
        return Ok(FetchOk::NotModified(fresh_etag, fresh_lm));
    }
    if !status.is_success() {
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_retry_after(v, now_secs()));
        return Err(FetchFail {
            msg: format!("http {}", status),
            retry_after_secs: retry_after,
            status: Some(status.as_u16()),
        });
    }
    let body = resp.text().await.map_err(|e| FetchFail {
        msg: e.to_string(),
        retry_after_secs: None,
        status: None,
    })?;
    if is_html_checkpoint(&body) {
        return Err(FetchFail {
            msg: "http 200 but HTML bot-checkpoint body (not a feed)".to_string(),
            retry_after_secs: None,
            status: Some(429),
        });
    }
    if !looks_like_feed(&body) {
        return Err(FetchFail {
            msg: "http 200 but body has no RSS/Atom items (not a feed)".to_string(),
            retry_after_secs: None,
            status: Some(502),
        });
    }
    Ok(FetchOk::Items(extract_items(&body), fresh_etag, fresh_lm))
}

fn process_headline(
    title: &str,
    db: &KeywordDb,
    breaker: &mut NewsBreaker,
    blocked_mirror: &mut HashMap<String, i64>,
    now: i64,
) {
    let hits = db.scan(title);
    if hits.is_empty() {
        return;
    }
    let mut groups_seen: Vec<super::keywords::Group> = Vec::new();
    for hit in &hits {
        if groups_seen.contains(&hit.group) {
            continue;
        }
        groups_seen.push(hit.group);
        let action = breaker.record(hit.group, now);
        info!(
            "NEWS HIT group={:?} keyword={:?} action={:?} title={:?}",
            hit.group, hit.keyword, action, title
        );
        append_news_log(&serde_json::json!({
            "event": "hit",
            "ts_ms": now * 1000,
            "group": format!("{:?}", hit.group),
            "keyword": hit.keyword,
            "action": action_label(&action),
            "title": title,
        }));
        if let Action::BlockSymbol { mins } = action {
            let symbols = extract_symbols(title);
            if symbols.is_empty() {
                let fallback = 60u32;
                info!(
                    "NEWS BLOCK no symbol in headline; halting all entries {}m: {:?}",
                    fallback, title
                );
                breaker.halt_new_entries(fallback, now);
            } else {
                for sym in symbols {
                    breaker.block_symbol(&sym, mins, now);
                    blocked_mirror.insert(sym.clone(), now + i64::from(mins) * 60);
                    info!("NEWS BLOCK symbol={} for {}m (delisting headline)", sym, mins);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_titles_and_decodes_entities() {
        let xml = "<rss><channel><title>Feed &amp; News</title>\
                   <item><title>SEC sues exchange</title></item>\
                   <item><title>Fed&#39;s rate &#39;hike&#39; fears</title></item></channel></rss>";
        let titles = extract_titles(xml);
        assert_eq!(titles.len(), 3);
        assert_eq!(titles[0], "Feed & News");
        assert_eq!(titles[1], "SEC sues exchange");
        assert_eq!(titles[2], "Fed's rate 'hike' fears");
    }

    #[test]
    fn extract_symbols_full_and_bare_tickers() {
        assert_eq!(extract_symbols("Coinbase to delist Cardano"), Vec::<String>::new());
        assert_eq!(extract_symbols("ETHUSDT pair suspended"), vec!["ETHUSDT".to_string()]);
        assert_eq!(
            extract_symbols("btc and sol both halted"),
            vec!["BTCUSDT".to_string(), "SOLUSDT".to_string()]
        );
        // bare ticker inside a word must not match ("SOLANA" token != "SOL")
        assert_eq!(extract_symbols("Solana network upgrade"), Vec::<String>::new());
    }

    #[test]
    fn delisting_headline_blocks_extracted_symbol() {
        let db = KeywordDb::from_str("DELISTING\tto delist\n");
        let mut breaker = NewsBreaker::new();
        let mut mirror: HashMap<String, i64> = HashMap::new();
        process_headline("Coinbase to delist DOGEUSDT pair", &db, &mut breaker, &mut mirror, 1_000);
        assert!(breaker.symbol_blocked("DOGEUSDT", 1_001));
        assert!(!breaker.symbol_blocked("BTCUSDT", 1_001));
        assert!(mirror.contains_key("DOGEUSDT"));
    }

    #[test]
    fn severe_headline_halts_entries() {
        let db = KeywordDb::from_str("HACK_EXPLOIT\texploit drains bridge\n");
        let mut breaker = NewsBreaker::new();
        let mut mirror: HashMap<String, i64> = HashMap::new();
        process_headline("Attackers exploit drains bridge vault", &db, &mut breaker, &mut mirror, 1_000);
        assert!(breaker.entries_halted(1_001));
    }

    #[test]
    fn zero_pattern_corpus_is_rejected() {
        let empty = KeywordDb::from_str("");
        assert!(validate_db(&empty).is_err());
        let ok = KeywordDb::from_str("MACRO\tcpi release\n");
        assert!(validate_db(&ok).is_ok());
    }

    #[test]
    fn failed_poll_cycle_forces_halt() {
        assert!(compute_directive(false, false, vec![]).halt_entries);
        assert!(!compute_directive(false, true, vec![]).halt_entries);
        assert!(compute_directive(true, true, vec![]).halt_entries);
    }

    #[test]
    fn shipped_corpus_has_no_bare_ban() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/news-corpus/keywords.txt");
        let text = std::fs::read_to_string(path).expect("corpus file must exist in repo");
        assert!(text.len() >= 1_048_576, "corpus shrank below 1MiB: {}", text.len());
        assert!(!text.lines().any(|l| l == "REGULATION\tban"),
            "bare 'ban' substring-matches bank/banking/banner -> spurious 4h halts");
    }

    #[test]
    fn freshness_window_rejects_stale_and_future() {
        let now = 1_700_000_000;
        assert!(is_fresh(Some(now - 3_600), now)); // 1h old: fresh
        assert!(!is_fresh(Some(now - 7 * 3_600), now)); // 7h old: stale backlog
        assert!(!is_fresh(Some(now + 7_200), now)); // 2h in future: junk
        assert!(is_fresh(None, now)); // undated: cannot judge, process
    }

    #[test]
    fn extract_items_pairs_title_with_pubdate() {
        let xml = "<rss><channel><item><title>Fresh story</title>                   <pubDate>Tue, 15 Dec 2026 17:00:00 GMT</pubDate></item>                   <item><title>Old story</title>                   <pubDate>Fri, 11 Dec 2026 17:00:00 GMT</pubDate></item>                   <item><title>Undated story</title></item></channel></rss>";
        let items = extract_items(xml);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].title, "Fresh story");
        assert!(items[0].published_secs.is_some());
        assert!(items[1].published_secs.unwrap() < items[0].published_secs.unwrap() - 3 * 86_400);
        assert!(items[2].published_secs.is_none());
    }

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        assert_eq!(backoff_cycles(1), 2);
        assert_eq!(backoff_cycles(2), 4);
        assert_eq!(backoff_cycles(3), 8);
        assert_eq!(backoff_cycles(10), 16);
        assert_eq!(backoff_cycles(0), 0);
    }

    #[test]
    fn shipped_corpus_has_no_generic_bare_tokens() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/news-corpus/keywords.txt");
        let text = std::fs::read_to_string(path).expect("corpus file must exist in repo");
        for banned in [
            "HACK_EXPLOIT\thack", "HACK_EXPLOIT\thacked", "HACK_EXPLOIT\tbreach", "HACK_EXPLOIT\texploit", "FRAUD_RUG\tscam",
            "REGULATION\tenforcement action", "REGULATION\tsec charges", "REGULATION\tsec lawsuit",
            "REGULATION\tsec sues", "REGULATION\tcftc charges", "REGULATION\tcftc bans",
            "REGULATION\tdoj charges", "REGULATION\tftc charges",
        ] {
            assert!(!text.lines().any(|l| l == banned), "generic bare token still present: {banned}");
        }
    }

    #[test]
    fn fail_closed_directive_halts() {
        assert!(NewsDirective::fail_closed().halt_entries);
    }

    #[test]
    fn news_log_appends_valid_jsonl() {
        let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        path.push(format!("kairos-newslog-test-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let ps = path.to_str().unwrap();
        append_news_log_at(ps, &serde_json::json!({"event": "hit", "group": "Macro"})).unwrap();
        append_news_log_at(ps, &serde_json::json!({"event": "hit", "group": "Regulation"})).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            assert!(serde_json::from_str::<serde_json::Value>(line).is_ok());
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn action_labels_are_human_readable() {
        assert_eq!(action_label(&Action::LogOnly), "log only");
        assert_eq!(action_label(&Action::HaltNewEntries { mins: 240 }), "halt entries 240m");
        assert_eq!(action_label(&Action::BlockSymbol { mins: 1440 }), "block symbol 1440m");
    }

    #[test]
    fn retry_after_parses_seconds_and_http_date() {
        assert_eq!(parse_retry_after("120", 1_700_000_000), Some(120));
        assert_eq!(parse_retry_after("Tue, 14 Nov 2023 22:15:20 GMT", 1_700_000_000), Some(120));
        assert_eq!(parse_retry_after("garbage", 1_700_000_000), None);
    }

    #[test]
    fn html_checkpoint_is_not_a_feed() {
        assert!(is_html_checkpoint("<!DOCTYPE html><html>checkpoint</html>"));
        assert!(is_html_checkpoint("  <html lang=en>nope"));
        assert!(!is_html_checkpoint("<?xml version=\"1.0\"?><rss><channel/></rss>"));
        assert!(looks_like_feed("<rss><channel><item><title>x</title></item></channel></rss>"));
        assert!(!looks_like_feed("<html><body>denied</body></html>"));
    }

    #[test]
    fn single_success_does_not_reset_backoff_streak() {
        // One lucky 200 between 429s: streak survives (this reset loop caused
        // the CoinDesk hammering). Two consecutive successes clear it.
        let (s, c) = streak_after_success(3, 0);
        assert_eq!((s, c), (3, 1));
        let (s, c) = streak_after_success(s, c);
        assert_eq!((s, c), (0, 0));
    }

    #[test]
    fn backoff_honors_retry_after_and_caps() {
        assert_eq!(backoff_secs(1, Some(600)), 607); // honored, +7s jitter
        assert!(backoff_secs(1, Some(3600)) >= MAX_BACKOFF_SECS); // capped at 30m
        assert!(backoff_secs(1, Some(999_999)) <= MAX_BACKOFF_SECS + 29);
        assert_eq!(backoff_cycles(1), 2);
    }

    #[test]
    fn dummy_placeholder() {
    }
}
