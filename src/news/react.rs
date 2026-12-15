//! Defensive reactions to news keyword hits.
//!
//! This module can only halt new entries, block a symbol, widen stops, or
//! log. It deliberately has no variant that opens a trade: news is a
//! circuit breaker here, never a signal source.

use std::collections::HashMap;

use super::keywords::Group;

/// What to do after a news hit. Defensive actions only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Record the hit; change nothing.
    LogOnly,
    /// Halt opening new entries for `mins` minutes.
    HaltNewEntries { mins: u32 },
    /// Block one symbol (extracted by the caller) for `mins` minutes.
    BlockSymbol { mins: u32 },
    /// Widen stops by `mult` (e.g. 1.5 = 50% wider) while active.
    WidenStops { mult: f64 },
}

impl Action {
    /// Halt/block duration in minutes, if this action has one.
    pub fn mins(&self) -> Option<u32> {
        match self {
            Action::HaltNewEntries { mins } => Some(*mins),
            Action::BlockSymbol { mins } => Some(*mins),
            _ => None,
        }
    }
}

/// Map a news group to its defensive action and a severity in `0.0..=1.0`.
///
/// - `REGULATION` / `HACK_EXPLOIT` / `EXCHANGE_RISK`: halt new entries,
///   scaled by severity (60-240 minutes).
/// - `DELISTING`: block the affected symbol (caller extracts it and calls
///   [`NewsBreaker::block_symbol`]); 24h by default.
/// - `MACRO`: halt new entries for 30 minutes around the event.
/// - `FRAUD_RUG`: halt new entries for 120 minutes.
/// - `ETF_FLOW` / `WHALE_LIQUIDATION` / `LISTING` / `COMPANY_CRYPTO`:
///   log only.
pub fn reaction_for(group: Group) -> (Action, f64) {
    match group {
        Group::HackExploit => (Action::HaltNewEntries { mins: 240 }, 1.0),
        Group::Regulation => (Action::HaltNewEntries { mins: 240 }, 0.9),
        Group::ExchangeRisk => (Action::HaltNewEntries { mins: 180 }, 0.85),
        Group::Delisting => (Action::BlockSymbol { mins: 1440 }, 0.6),
        Group::Macro => (Action::HaltNewEntries { mins: 30 }, 0.5),
        Group::FraudRug => (Action::HaltNewEntries { mins: 120 }, 0.7),
        Group::WhaleLiquidation => (Action::LogOnly, 0.35),
        Group::EtfFlow => (Action::LogOnly, 0.2),
        Group::CompanyCrypto => (Action::LogOnly, 0.15),
        Group::Listing => (Action::LogOnly, 0.1),
    }
}

fn normalize_symbol(symbol: &str) -> String {
    symbol.trim().to_ascii_uppercase()
}

/// Active circuit-breaker state with expiry timestamps.
///
/// All times are injected epoch seconds (`now_secs`); this struct never
/// reads a wall clock, so behaviour is fully deterministic in tests.
/// A block is active while `now_secs < expiry`; at the expiry second it
/// has lapsed.
#[derive(Debug, Default)]
pub struct NewsBreaker {
    halt_until_secs: Option<i64>,
    blocked_symbols: HashMap<String, i64>,
    widen: Option<(f64, i64)>, // (multiplier, expiry_secs)
}

impl NewsBreaker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a hit group at `now_secs`, apply its [`reaction_for`]
    /// action, and return that action so the caller can act on
    /// symbol-specific variants (e.g. extract the ticker for
    /// `BlockSymbol` and call [`NewsBreaker::block_symbol`]).
    ///
    /// Repeated halts extend to the latest expiry, never shorten it.
    pub fn record(&mut self, group: Group, now_secs: i64) -> Action {
        let (action, _severity) = reaction_for(group);
        self.apply(action, now_secs);
        action
    }

    /// Apply an explicit action at `now_secs`. `BlockSymbol` is a no-op
    /// here because this breaker needs a symbol; use
    /// [`NewsBreaker::block_symbol`] for that variant.
    pub fn apply(&mut self, action: Action, now_secs: i64) {
        match action {
            Action::LogOnly => {}
            Action::BlockSymbol { .. } => {}
            Action::HaltNewEntries { mins } => {
                self.halt_new_entries(mins, now_secs);
            }
            Action::WidenStops { mult } => {
                // No duration is carried by WidenStops; keep the widening
                // until an explicit halt/expiry replaces it. Callers that
                // need a timed widening should purge it via
                // `purge_expired` at a chosen horizon or reset with a
                // fresh breaker. Store with a far-future expiry is wrong,
                // so instead this is held until `clear_widen`.
                self.widen = Some((mult, i64::MAX));
            }
        }
    }

    /// Halt new entries for `mins` minutes starting at `now_secs`.
    /// Extends an existing halt if the new expiry is later.
    pub fn halt_new_entries(&mut self, mins: u32, now_secs: i64) {
        let expiry = now_secs.saturating_add(i64::from(mins).saturating_mul(60));
        self.halt_until_secs = Some(match self.halt_until_secs {
            Some(existing) => existing.max(expiry),
            None => expiry,
        });
    }

    /// Block `symbol` (case-insensitive) for `mins` minutes from
    /// `now_secs`. Extends an existing block if the new expiry is later.
    pub fn block_symbol(&mut self, symbol: &str, mins: u32, now_secs: i64) {
        let key = normalize_symbol(symbol);
        if key.is_empty() {
            return;
        }
        let expiry = now_secs.saturating_add(i64::from(mins).saturating_mul(60));
        let entry = self.blocked_symbols.entry(key).or_insert(expiry);
        *entry = (*entry).max(expiry);
    }

    /// True while a halt recorded via [`NewsBreaker::record`] /
    /// [`NewsBreaker::halt_new_entries`] is still active at `now_secs`.
    pub fn entries_halted(&self, now_secs: i64) -> bool {
        matches!(self.halt_until_secs, Some(until) if now_secs < until)
    }

    /// Expiry (epoch secs) of the current entry halt, if any.
    pub fn halt_until(&self) -> Option<i64> {
        self.halt_until_secs
    }

    /// True while `symbol` is blocked at `now_secs` (case-insensitive).
    pub fn symbol_blocked(&self, symbol: &str, now_secs: i64) -> bool {
        let key = normalize_symbol(symbol);
        matches!(self.blocked_symbols.get(&key), Some(until) if now_secs < *until)
    }

    /// Active stop-widening multiplier at `now_secs`, if any.
    pub fn widen_mult(&self, now_secs: i64) -> Option<f64> {
        match self.widen {
            Some((mult, until)) if now_secs < until => Some(mult),
            _ => None,
        }
    }

    /// Clear any active stop-widening.
    pub fn clear_widen(&mut self) {
        self.widen = None;
    }

    /// Number of symbols currently held in the blocked map (including
    /// expired entries not yet purged).
    pub fn blocked_symbol_count(&self) -> usize {
        self.blocked_symbols.len()
    }

    /// Drop the entry halt and any symbol blocks expired at `now_secs`.
    pub fn purge_expired(&mut self, now_secs: i64) {
        if matches!(self.halt_until_secs, Some(until) if now_secs >= until) {
            self.halt_until_secs = None;
        }
        self.blocked_symbols.retain(|_, until| now_secs < *until);
        if matches!(self.widen, Some((_, until)) if now_secs >= until) {
            self.widen = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaction_mapping_is_defensive_only() {
        // Halt groups, within the specified 60-240 minute band.
        for g in [Group::Regulation, Group::HackExploit, Group::ExchangeRisk] {
            let (action, severity) = reaction_for(g);
            match action {
                Action::HaltNewEntries { mins } => {
                    assert!((60..=240).contains(&mins), "{g:?} mins={mins}");
                }
                other => panic!("{g:?} expected HaltNewEntries, got {other:?}"),
            }
            assert!((0.0..=1.0).contains(&severity), "{g:?} severity={severity}");
        }
        assert_eq!(
            reaction_for(Group::Macro),
            (Action::HaltNewEntries { mins: 30 }, 0.5)
        );
        assert_eq!(
            reaction_for(Group::FraudRug),
            (Action::HaltNewEntries { mins: 120 }, 0.7)
        );
        match reaction_for(Group::Delisting) {
            (Action::BlockSymbol { mins }, severity) => {
                assert!(mins > 0);
                assert!((0.0..=1.0).contains(&severity));
            }
            other => panic!("Delisting expected BlockSymbol, got {other:?}"),
        }
        for g in [
            Group::EtfFlow,
            Group::WhaleLiquidation,
            Group::Listing,
            Group::CompanyCrypto,
        ] {
            let (action, severity) = reaction_for(g);
            assert_eq!(action, Action::LogOnly, "{g:?}");
            assert!((0.0..=1.0).contains(&severity), "{g:?} severity={severity}");
        }
    }

    #[test]
    fn macro_hit_halts_for_30_minutes_then_expires() {
        let mut b = NewsBreaker::new();
        assert!(!b.entries_halted(1_000));
        let action = b.record(Group::Macro, 1_000);
        assert_eq!(action, Action::HaltNewEntries { mins: 30 });
        assert!(b.entries_halted(1_000));
        assert!(b.entries_halted(1_000 + 29 * 60));
        assert!(!b.entries_halted(1_000 + 30 * 60), "halt lapses at expiry");
        assert!(!b.entries_halted(1_000 + 3_600));
    }

    #[test]
    fn severe_hit_halts_longer_and_extends_not_shortens() {
        let mut b = NewsBreaker::new();
        b.record(Group::HackExploit, 0);
        assert!(b.entries_halted(239 * 60));
        assert!(!b.entries_halted(240 * 60));
        // A later short halt must not shorten the active long halt.
        b.record(Group::Macro, 60);
        assert!(b.entries_halted(239 * 60));
        // A later severe hit extends from its own timestamp.
        b.record(Group::Regulation, 10_000);
        assert!(b.entries_halted(10_000 + 239 * 60));
        assert!(!b.entries_halted(10_000 + 240 * 60));
    }

    #[test]
    fn log_only_groups_never_halt() {
        let mut b = NewsBreaker::new();
        for g in [Group::EtfFlow, Group::Listing, Group::CompanyCrypto, Group::WhaleLiquidation] {
            assert_eq!(b.record(g, 5_000), Action::LogOnly);
            assert!(!b.entries_halted(5_000), "{g:?} must not halt");
        }
    }

    #[test]
    fn delisting_record_does_not_halt_entries_but_block_symbol_blocks() {
        let mut b = NewsBreaker::new();
        let (action, _) = reaction_for(Group::Delisting);
        let mins = action.mins().expect("delisting has a duration");
        assert_eq!(b.record(Group::Delisting, 0), Action::BlockSymbol { mins });
        assert!(!b.entries_halted(0), "no symbol known -> no global halt");

        b.block_symbol("btcusdt", mins, 0);
        assert!(b.symbol_blocked("BTCUSDT", 0));
        assert!(b.symbol_blocked("BtcUsdt", 60));
        assert!(!b.symbol_blocked("ETHUSDT", 60));
        assert!(b.symbol_blocked("BTCUSDT", (mins as i64) * 60 - 1));
        assert!(!b.symbol_blocked("BTCUSDT", (mins as i64) * 60));
    }

    #[test]
    fn purge_expired_clears_halt_and_symbol_blocks() {
        let mut b = NewsBreaker::new();
        b.record(Group::FraudRug, 0); // 120m halt
        b.block_symbol("SOLUSDT", 60, 0);
        assert_eq!(b.blocked_symbol_count(), 1);
        assert!(b.entries_halted(3_600));
        assert!(!b.symbol_blocked("SOLUSDT", 3_600), "symbol block lapsed at expiry");
        assert!(b.symbol_blocked("SOLUSDT", 3_599));

        b.purge_expired(3_600);
        assert_eq!(b.blocked_symbol_count(), 0, "expired symbol removed");
        assert!(b.entries_halted(3_600), "120m halt still active at 60m");
        assert!(!b.symbol_blocked("SOLUSDT", 0), "purged entry stays gone");

        b.purge_expired(120 * 60);
        assert!(!b.entries_halted(120 * 60));
        assert_eq!(b.halt_until(), None);
    }

    #[test]
    fn widen_stops_is_defensive_and_clearable() {
        let mut b = NewsBreaker::new();
        b.apply(Action::WidenStops { mult: 1.5 }, 100);
        assert_eq!(b.widen_mult(100), Some(1.5));
        assert!(!b.entries_halted(100));
        b.clear_widen();
        assert_eq!(b.widen_mult(100), None);
    }
}
