use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use regex::{Regex, RegexSet};
use smallvec::SmallVec;

use crate::constants::Platform;
use crate::data::ParseResult;
use crate::error::{ParserError, Result};

/// Typed match result that decouples parsers from `regex::Captures`.
pub struct MatchResult<'a> {
    /// Pattern name (e.g. "bv", "b23", "douyin").
    pub pattern: &'a str,
    /// Entire matched text (group 0).
    pub full_match: &'a str,
    /// Capture groups (index 1+). `None` for non-participating groups.
    groups: SmallVec<[Option<&'a str>; 4]>,
}

impl<'a> MatchResult<'a> {
    /// Build from a pattern name and regex captures.
    pub fn from_captures(pattern: &'a str, captures: &regex::Captures<'a>) -> Self {
        let full_match = captures.get(0).map(|m| m.as_str()).unwrap_or("");
        let mut groups = SmallVec::new();
        // Store groups 1..N
        for i in 1..captures.len() {
            groups.push(captures.get(i).map(|m| m.as_str()));
        }
        Self {
            pattern,
            full_match,
            groups,
        }
    }

    /// Get capture group by index (1-based, matching regex convention).
    /// Returns `None` if the group doesn't exist or didn't participate.
    pub fn group(&self, index: usize) -> Option<&'a str> {
        if index == 0 {
            return Some(self.full_match);
        }
        self.groups.get(index - 1).copied().flatten()
    }

    /// Get a required capture group, returning an error if missing.
    pub fn require_group(&self, index: usize) -> Result<&'a str> {
        self.group(index).ok_or_else(|| {
            ParserError::Parse(format!(
                "Missing capture group {} in pattern '{}'",
                index, self.pattern
            ))
        })
    }
}

/// Parser trait for all platform parsers.
#[async_trait]
pub trait Parser: Send + Sync {
    /// Get the platform this parser handles.
    fn platform(&self) -> Platform;

    /// Patterns this parser recognizes in input text.
    fn patterns(&self) -> &[RegisteredPattern];

    /// Domains this parser reads, when it also accepts ids without a host
    /// (`BV1xx411c7mD`).
    ///
    /// Tokens in other sites' URLs can look like such an id, so with domains
    /// given, a match inside the URL of any other site is ignored. Leave it
    /// empty when every pattern names its host.
    fn domains(&self) -> &'static [&'static str] {
        &[]
    }

    /// Parse content from a match result.
    async fn parse(&self, match_result: MatchResult<'_>) -> Result<ParseResult>;
}

#[derive(Clone)]
struct PatternEntry {
    // Hold a clone of the Arc so search() can return it cheaply.
    parser: Arc<dyn Parser>,
    // Cheap to clone: `Regex` is an Arc internally.
    pattern: RegisteredPattern,
}

/// Parser registry that holds all platform parsers
pub struct ParserRegistry {
    parsers: Vec<Arc<dyn Parser>>,
    // Fast first-pass matching across all patterns.
    pattern_set: RegexSet,
    // Flattened patterns in precedence order: parser order, then pattern
    // order within each parser.
    patterns: Vec<PatternEntry>,
}

impl ParserRegistry {
    /// Create a new parser registry from a pre-built list of parsers.
    pub fn new(parsers: Vec<Arc<dyn Parser>>) -> Self {
        // Build a flattened pattern list in precedence order and a RegexSet for fast filtering.
        let mut pattern_strs: Vec<&str> = Vec::new();
        let mut patterns: Vec<PatternEntry> = Vec::new();
        for parser in &parsers {
            for pat in parser.patterns() {
                pattern_strs.push(pat.regex.as_str());
                patterns.push(PatternEntry {
                    parser: parser.clone(),
                    pattern: pat.clone(),
                });
            }
        }

        let pattern_set = RegexSet::new(pattern_strs).expect("valid parser regex set");

        tracing::info!(
            parsers = parsers.len(),
            patterns = patterns.len(),
            "Parser registry initialized"
        );

        Self {
            parsers,
            pattern_set,
            patterns,
        }
    }

    /// Search for a matching parser and pattern in the text.
    ///
    /// Returns the parser and a `MatchResult` on success. The `MatchResult`
    /// borrows only from `text`, not from the registry.
    pub fn search<'t>(&self, text: &'t str) -> Option<(Arc<dyn Parser>, MatchResult<'t>)> {
        let found = self.pattern_set.matches(text).iter().find_map(|idx| {
            let entry = &self.patterns[idx];
            let matched = entry.pattern.find(text, entry.parser.domains())?;
            Some((entry.parser.clone(), matched))
        });
        if found.is_none() {
            tracing::trace!("No pattern matched");
        }
        found
    }

    /// Check whether [`Self::search`] finds anything.
    pub fn is_match(&self, text: &str) -> bool {
        self.search(text).is_some()
    }

    /// Platform of the parser [`Self::search`] picks.
    pub fn matched_platform(&self, text: &str) -> Option<Platform> {
        self.search(text).map(|(parser, _)| parser.platform())
    }

    /// Get all registered parsers
    pub fn parsers(&self) -> &[Arc<dyn Parser>] {
        &self.parsers
    }
}

/// Declare parser patterns concisely.
///
/// # Example
/// ```ignore
/// let patterns = karta_core::patterns![
///     "bv" => r"BV[0-9a-zA-Z]{10}",
///     "av" => r"av([0-9]+)",
/// ];
/// ```
#[macro_export]
macro_rules! patterns {
    ($($name:literal => $regex:literal),+ $(,)?) => {
        vec![$($crate::parser::RegisteredPattern::new_static($name, $regex)),+]
    };
}

/// A registered pattern
#[derive(Clone)]
pub struct RegisteredPattern {
    pub name: &'static str,
    pub regex: Regex,
}

impl RegisteredPattern {
    /// Create a new pattern from static strings.
    ///
    /// Panics if the regex is invalid — this surfaces invalid regexes immediately.
    pub fn new_static(name: &'static str, pattern: &'static str) -> Self {
        let regex = Regex::new(pattern).expect("valid registered pattern regex");
        Self { name, regex }
    }

    /// First match in `text` that is not part of another site's URL.
    ///
    /// `domains` are the parser's own (see [`Parser::domains`]); when empty,
    /// the first match counts wherever it is.
    pub fn find<'t>(&self, text: &'t str, domains: &[&str]) -> Option<MatchResult<'t>> {
        self.regex
            .captures_iter(text)
            .find(|captures| {
                domains.is_empty()
                    || captures
                        .get(0)
                        .is_some_and(|matched| !in_foreign_url(text, matched.range(), domains))
            })
            .map(|captures| MatchResult::from_captures(self.name, &captures))
    }
}

/// Whether `range` lies in the path or query of a URL outside `domains`.
///
/// A match that names one of `domains` itself is a link of its own, even as a
/// parameter of another URL.
fn in_foreign_url(text: &str, range: Range<usize>, domains: &[&str]) -> bool {
    let matched = &text[range.clone()];
    if domains.iter().any(|domain| matched.contains(domain)) {
        return false;
    }
    url_host_before(text, range.start).is_some_and(|host| {
        !domains.iter().any(|domain| {
            host.strip_suffix(domain)
                .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
        })
    })
}

/// Lower-case host of the URL whose path or query contains byte `position`.
///
/// URLs may lack a scheme (`www.example.com/x`), and one nested in another
/// URL's query counts as the innermost.
fn url_host_before(text: &str, position: usize) -> Option<String> {
    let before = &text[..position];
    // Whitespace, quotes and CJK text end a URL.
    let start = before
        .rfind(|c: char| !c.is_ascii_graphic() || matches!(c, '"' | '<' | '>'))
        .map_or(0, |index| {
            index + before[index..].chars().next().map_or(0, char::len_utf8)
        });
    let url = &before[start..];

    let (authority, has_scheme) = match url.rfind("://") {
        Some(index) => (&url[index + 3..], true),
        None => (
            url.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()),
            false,
        ),
    };
    let end = authority.find(['/', '?', '#'])?;
    let host = authority[..end].rsplit('@').next()?;
    let host = host.split(':').next()?.to_ascii_lowercase();

    let is_domain = host.rsplit_once('.').is_some_and(|(_, tld)| {
        tld.len() >= 2 && tld.bytes().all(|byte| byte.is_ascii_alphabetic())
    });
    (has_scheme || is_domain).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BareIds(Vec<RegisteredPattern>);

    #[async_trait]
    impl Parser for BareIds {
        fn platform(&self) -> Platform {
            Platform::Bilibili
        }

        fn patterns(&self) -> &[RegisteredPattern] {
            &self.0
        }

        fn domains(&self) -> &'static [&'static str] {
            &["home.com"]
        }

        async fn parse(&self, _: MatchResult<'_>) -> Result<ParseResult> {
            unreachable!("only matching is tested")
        }
    }

    #[test]
    fn bare_ids_are_ignored_inside_other_sites_urls() {
        let registry = ParserRegistry::new(vec![Arc::new(BareIds(crate::patterns![
            "bare" => r"ID([0-9])",
            "page" => r"home\.com/page/([0-9])",
        ]))]);

        for (text, id) in [
            ("ID1", "1"),
            ("看ID1这个", "1"),
            ("and/or ID1", "1"),
            ("v1.2/ID1", "1"),
            ("https://home.com/v/ID1", "1"),
            ("https://WWW.Home.com:443/v?id=ID1", "1"),
            ("www.home.com/ID1", "1"),
            // The bare id after a foreign link is still found.
            ("https://other.com/?t=ID1 ID2", "2"),
            ("https://other.com/x，ID2", "2"),
            // Links to the parser's own site inside another URL.
            ("https://other.com/?to=https://home.com/v/ID1", "1"),
            ("https://other.com/?to=home.com/page/3", "3"),
        ] {
            let (_, matched) = registry
                .search(text)
                .unwrap_or_else(|| panic!("no match in {text:?}"));
            assert_eq!(matched.group(1), Some(id), "{text:?}");
            assert!(registry.is_match(text), "{text:?}");
        }

        for text in [
            "https://other.com/v/ID1",
            "看https://other.com/?t=ID1",
            "(www.other.com/v/ID1)",
            "https://nothome.com/ID1",
            "https://home.com.other.net/ID1",
            "https://home.com@other.net/ID1",
            "http://127.0.0.1/ID1",
        ] {
            assert!(registry.search(text).is_none(), "{text:?}");
            assert!(!registry.is_match(text), "{text:?}");
            assert_eq!(registry.matched_platform(text), None, "{text:?}");
        }
    }
}
