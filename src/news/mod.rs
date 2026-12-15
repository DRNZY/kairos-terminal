//! Defensive news circuit breaker.
//!
//! Scans headlines against a keyword corpus and, on a hit, halts new
//! entries, blocks a symbol, widens stops, or logs. News never generates
//! trade entries in this module.

pub mod keywords;
pub mod react;
pub mod ingest;

pub use keywords::{Group, Hit, KeywordDb, Stats};
pub use react::{reaction_for, Action, NewsBreaker};
