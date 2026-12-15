//! News keyword corpus loading and case-insensitive scanning.
//!
//! Defensive use only: matching a headline here produces a [`Hit`] that
//! callers may turn into a halt/block/widen action (see `react`). Nothing
//! in this module generates trade entries.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use aho_corasick::{AhoCorasick, MatchKind};

/// Keyword groups in the corpus (`news-corpus/keywords.txt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Group {
    Macro,
    Regulation,
    HackExploit,
    ExchangeRisk,
    Delisting,
    EtfFlow,
    FraudRug,
    WhaleLiquidation,
    Listing,
    CompanyCrypto,
}

impl Group {
    /// All groups, in corpus order.
    pub const ALL: [Group; 10] = [
        Group::Macro,
        Group::Regulation,
        Group::HackExploit,
        Group::ExchangeRisk,
        Group::Delisting,
        Group::EtfFlow,
        Group::FraudRug,
        Group::WhaleLiquidation,
        Group::Listing,
        Group::CompanyCrypto,
    ];

    /// Canonical corpus id for this group.
    pub fn as_str(&self) -> &'static str {
        match self {
            Group::Macro => "MACRO",
            Group::Regulation => "REGULATION",
            Group::HackExploit => "HACK_EXPLOIT",
            Group::ExchangeRisk => "EXCHANGE_RISK",
            Group::Delisting => "DELISTING",
            Group::EtfFlow => "ETF_FLOW",
            Group::FraudRug => "FRAUD_RUG",
            Group::WhaleLiquidation => "WHALE_LIQUIDATION",
            Group::Listing => "LISTING",
            Group::CompanyCrypto => "COMPANY_CRYPTO",
        }
    }

    /// Parse a corpus group id. Case-insensitive; surrounding whitespace is
    /// ignored. Returns `None` for unknown ids.
    pub fn parse(s: &str) -> Option<Group> {
        match s.trim().to_ascii_uppercase().as_str() {
            "MACRO" => Some(Group::Macro),
            "REGULATION" => Some(Group::Regulation),
            "HACK_EXPLOIT" => Some(Group::HackExploit),
            "EXCHANGE_RISK" => Some(Group::ExchangeRisk),
            "DELISTING" => Some(Group::Delisting),
            "ETF_FLOW" => Some(Group::EtfFlow),
            "FRAUD_RUG" => Some(Group::FraudRug),
            "WHALE_LIQUIDATION" => Some(Group::WhaleLiquidation),
            "LISTING" => Some(Group::Listing),
            "COMPANY_CRYPTO" => Some(Group::CompanyCrypto),
            _ => None,
        }
    }
}

impl std::fmt::Display for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Group {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Group::parse(s).ok_or_else(|| format!("unknown news group: {s:?}"))
    }
}

/// One keyword match in scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub group: Group,
    /// Canonical (lowercase) corpus keyword that matched.
    pub keyword: String,
    /// Byte offset of the match in the scanned text.
    pub start: usize,
}

impl Hit {
    /// Byte offset one past the end of the match in ASCII text. Keywords
    /// are stored lowercase ASCII, so this is `start + keyword.len()`.
    pub fn end(&self) -> usize {
        self.start + self.keyword.len()
    }
}

/// Load statistics for a [`KeywordDb`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stats {
    /// Number of distinct usable patterns loaded.
    pub patterns: usize,
    /// Non-empty lines skipped because the group was unknown, the line had
    /// no tab separator, the keyword was empty, or the keyword contained
    /// an extra tab.
    pub unknown_lines: usize,
    /// Total lines read (excluding a trailing final newline).
    pub total_lines: usize,
    /// Per-group pattern counts.
    pub group_counts: HashMap<Group, usize>,
}

/// Compiled keyword database: an Aho-Corasick automaton over the corpus
/// patterns plus the group each pattern belongs to.
pub struct KeywordDb {
    automaton: Option<AhoCorasick>,
    patterns: Vec<String>,
    groups: Vec<Group>,
    unknown_lines: usize,
    total_lines: usize,
}

impl KeywordDb {
    /// Load a corpus file of `<GROUP>\t<keyword>` lines.
    ///
    /// Keywords are lowercased. Duplicate `(group, keyword)` pairs are
    /// deduplicated. Blank lines are ignored; malformed or unknown-group
    /// lines are skipped and counted in [`Stats::unknown_lines`].
    pub fn load(path: impl AsRef<Path>) -> Result<KeywordDb, String> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read keyword corpus {}: {e}", path.display()))?;
        Ok(Self::from_str(&content))
    }

    /// Build a database from in-memory corpus text (same format as
    /// [`KeywordDb::load`]). Useful for tests and embedded corpora.
    pub fn from_str(content: &str) -> KeywordDb {
        let mut patterns: Vec<String> = Vec::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut seen: HashSet<(Group, String)> = HashSet::new();
        let mut unknown_lines = 0usize;
        let mut total_lines = 0usize;

        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            total_lines += 1;
            let mut parts = line.splitn(2, '\t');
            let (raw_group, raw_keyword) = match (parts.next(), parts.next()) {
                (Some(g), Some(k)) => (g, k),
                _ => {
                    unknown_lines += 1;
                    continue;
                }
            };
            let keyword = raw_keyword.trim().to_lowercase();
            if keyword.is_empty() || keyword.contains('\t') {
                unknown_lines += 1;
                continue;
            }
            let Some(group) = Group::parse(raw_group) else {
                unknown_lines += 1;
                continue;
            };
            if !seen.insert((group, keyword.clone())) {
                continue; // duplicate line: deduplicated, not malformed
            }
            patterns.push(keyword);
            groups.push(group);
        }

        let automaton = if patterns.is_empty() {
            None
        } else {
            Some(
                AhoCorasick::builder()
                    .match_kind(MatchKind::Standard)
                    .ascii_case_insensitive(true)
                    .build(&patterns)
                    .expect("aho-corasick build over non-empty distinct patterns"),
            )
        };

        KeywordDb {
            automaton,
            patterns,
            groups,
            unknown_lines,
            total_lines,
        }
    }

    /// Scan `text` for corpus keywords, case-insensitively.
    ///
    /// Overlapping matches are reported (defensive recall: a short keyword
    /// inside a longer phrase still counts). Hits are sorted by start
    /// offset, then by descending keyword length for determinism.
    /// Empty text yields no hits.
    pub fn scan(&self, text: &str) -> Vec<Hit> {
        let Some(ac) = &self.automaton else {
            return Vec::new();
        };
        if text.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<Hit> = ac
            .find_overlapping_iter(text)
            .map(|m| {
                let id = m.pattern().as_usize();
                Hit {
                    group: self.groups[id],
                    keyword: self.patterns[id].clone(),
                    start: m.start(),
                }
            })
            .collect();
        hits.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| b.keyword.len().cmp(&a.keyword.len()))
                .then_with(|| a.keyword.cmp(&b.keyword))
        });
        hits
    }

    /// Load statistics, including the unknown-line count.
    pub fn stats(&self) -> Stats {
        let mut group_counts: HashMap<Group, usize> = HashMap::new();
        for g in &self.groups {
            *group_counts.entry(*g).or_insert(0) += 1;
        }
        Stats {
            patterns: self.patterns.len(),
            unknown_lines: self.unknown_lines,
            total_lines: self.total_lines,
            group_counts,
        }
    }

    /// Number of non-empty malformed/unknown-group lines skipped at load.
    pub fn unknown_lines(&self) -> usize {
        self.unknown_lines
    }

    /// Number of distinct patterns loaded.
    pub fn len(&self) -> usize {
        self.patterns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_from(content: &str, tag: &str) -> KeywordDb {
        // Exercise the real file-loading path, not just from_str.
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!(
            "kairos_news_keywords_{}_{}.txt",
            std::process::id(),
            tag
        ));
        std::fs::create_dir_all(path.parent().unwrap()).expect("create test-tmp dir");
        std::fs::write(&path, content).expect("write temp corpus");
        let db = KeywordDb::load(&path).expect("load temp corpus");
        let _ = std::fs::remove_file(&path);
        db
    }

    const SAMPLE: &str = "REGULATION\tsec sues\n\
                          REGULATION\tban\n\
                          HACK_EXPLOIT\texploit\n\
                          HACK_EXPLOIT\tbridge drained\n\
                          HACK_EXPLOIT\tprivate key leaked\n\
                          MACRO\tcpi release\n";

    #[test]
    fn parses_and_hits_case_insensitively_on_sample_headline() {
        let db = db_from(SAMPLE, "sample");
        let hits = db.scan("SEC sues exchange after exploit drains bridge");
        let groups: HashSet<Group> = hits.iter().map(|h| h.group).collect();
        assert!(groups.contains(&Group::Regulation), "hits: {hits:?}");
        assert!(groups.contains(&Group::HackExploit), "hits: {hits:?}");
        assert!(
            hits.iter().any(|h| h.keyword == "sec sues" && h.group == Group::Regulation),
            "hits: {hits:?}"
        );
        assert!(
            hits.iter().any(|h| h.keyword == "exploit" && h.group == Group::HackExploit),
            "hits: {hits:?}"
        );
        // start offsets point at the matched text (case-insensitively)
        let text = "SEC sues exchange after exploit drains bridge";
        for h in &hits {
            assert_eq!(
                text[h.start..h.start + h.keyword.len()].to_lowercase(),
                h.keyword,
                "hit {h:?}"
            );
        }
    }

    #[test]
    fn empty_text_yields_no_hits() {
        let db = db_from(SAMPLE, "empty_text");
        assert!(db.scan("").is_empty());
        assert!(db.scan("calm sideways trading session").is_empty());
    }

    #[test]
    fn malformed_and_unknown_lines_skipped_without_panic_and_counted() {
        let content = "REGULATION\tsec sues\n\
                       REGULATION\tsec sues\n\
                       UNKNOWN_GROUP\twhatever\n\
                       NO_TAB_ON_THIS_LINE\n\
                       HACK_EXPLOIT\t\n\
                       \torphan keyword\n\
                       MACRO\tcpi release\textra tab\n\
                       \n\
                       HACK_EXPLOIT\tExPlOiT\n\
                       HACK_EXPLOIT\texploit\n";
        let db = db_from(content, "malformed");
        let stats = db.stats();
        // unknown group, no tab, empty keyword, empty group, extra tab = 5
        assert_eq!(stats.unknown_lines, 5, "stats: {stats:?}");
        assert_eq!(db.unknown_lines(), 5);
        // duplicates (including the case-variant) deduplicated
        assert_eq!(stats.patterns, 2, "stats: {stats:?}");
        assert_eq!(stats.group_counts[&Group::Regulation], 1);
        assert_eq!(stats.group_counts[&Group::HackExploit], 1);
        // keyword stored lowercase, matched case-insensitively
        let hits = db.scan("AN EXPLOIT WAS REPORTED");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].keyword, "exploit");
        assert_eq!(hits[0].start, 3);
    }

    #[test]
    fn empty_corpus_loads_and_scans_empty() {
        let db = db_from("", "empty_corpus");
        assert!(db.is_empty());
        assert_eq!(db.stats().unknown_lines, 0);
        assert!(db.scan("sec sues").is_empty());
    }

    #[test]
    fn group_parse_roundtrip() {
        for g in Group::ALL {
            assert_eq!(Group::parse(g.as_str()), Some(g));
            assert_eq!(g.as_str().parse::<Group>(), Ok(g));
        }
        assert_eq!(Group::parse("exchange_risk"), Some(Group::ExchangeRisk));
        assert_eq!(Group::parse("NOPE"), None);
    }
}
