//! News ingestion for the defensive circuit breaker.
//!
//! Polls RSS headline feeds, scans titles against the grouped keyword
//! corpus, and publishes a directive (halt entries / blocked symbols) that
//! the trader consumes every tick. This module never opens trades: the
//! worst it can do is stop entries. On corpus load failure it publishes a
//! fail-closed directive (entries halted) and exits — a missing keyword
//! file must never silently disarm the breaker.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::watch;
use tracing::{error, info, warn};

use super::keywords::KeywordDb;
use super::react::{Action, NewsBreaker};

/// RSS headline sources polled by the breaker. Deliberately ordinary
/// republication feeds: the breaker reacts in minutes (halt/block), so
/// millisecond latency races against HFT are explicitly not attempted.
pub const DEFAULT_FEEDS: [&str; 4] = [
    "https://www.coindesk.com/arc/outboundfeeds/rss/",
    "https://decrypt.co/feed",
    "https://www.federalreserve.gov/feeds/press_all.xml",
    "https://www.sec.gov/news/pressreleases.rss",
];

const POLL_INTERVAL_SECS: u64 = 120;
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
        .timeout(Duration::from_secs(10))
        .user_agent("kairos-news-breaker/1.0")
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
    let mut blocked_mirror: HashMap<String, i64> = HashMap::new();

    loop {
        let now = now_secs();
        let mut cycle_ok = false;
        for feed in DEFAULT_FEEDS {
            match fetch_titles(&client, feed).await {
                Ok(titles) => {
                    cycle_ok = true;
                    for title in titles {
                        if !seen.insert(title.clone()) {
                            continue;
                        }
                        process_headline(&title, &db, &mut breaker, &mut blocked_mirror, now);
                    }
                }
                Err(e) => warn!("NEWS feed {} fetch failed: {}", feed, e),
            }
        }
        if seen.len() > 10_000 {
            seen.clear();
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

async fn fetch_titles(client: &reqwest::Client, url: &str) -> Result<Vec<String>, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("http {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| e.to_string())?;
    Ok(extract_titles(&body))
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
    fn fail_closed_directive_halts() {
        assert!(NewsDirective::fail_closed().halt_entries);
    }
}
