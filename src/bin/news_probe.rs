//! TEMPORARY verification probe for the news circuit breaker.
//!
//! This file exists only so the `src/news` modules can be exercised via
//! `cargo test --bin news_probe` / `cargo run --bin news_probe` without
//! wiring `mod news;` into `src/main.rs`. It will be deleted at
//! integration. Do not ship it.
//!
//! Usage: news_probe <corpus> <text...>

#[path = "../news/keywords.rs"]
mod keywords;
#[path = "../news/react.rs"]
mod react;

use keywords::KeywordDb;
use react::{reaction_for, NewsBreaker};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: {} <corpus> <text...>", args.first().map(|s| s.as_str()).unwrap_or("news_probe"));
        std::process::exit(2);
    }
    let corpus = &args[1];
    let text = args[2..].join(" ");

    let db = match KeywordDb::load(corpus) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let stats = db.stats();
    println!(
        "corpus={corpus} patterns={} unknown_lines={} total_lines={}",
        stats.patterns, stats.unknown_lines, stats.total_lines
    );
    println!("text={text:?}");

    let hits = db.scan(&text);
    if hits.is_empty() {
        println!("hits=0");
        println!("no hits");
        return;
    }
    println!("hits={}", hits.len());

    // Apply reactions at a fixed epoch (0) so probe output is deterministic.
    let mut breaker = NewsBreaker::new();
    for hit in &hits {
        let (action, severity) = reaction_for(hit.group);
        breaker.record(hit.group, 0);
        println!(
            "HIT group={} keyword={:?} start={} action={action:?} severity={severity}",
            hit.group, hit.keyword, hit.start
        );
    }
    println!(
        "entries_halted_at_0={} halt_until={:?}",
        breaker.entries_halted(0),
        breaker.halt_until()
    );
}
