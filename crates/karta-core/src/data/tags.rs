//! Platform-agnostic hashtag/topic normalization, deduplication, and extraction.
//!
//! Platform parsers only need to populate structured [`ParseResult::tags`] and
//! decode platform-proprietary markup (such as Xiaohongshu's `#名称[话题]#`).
//! This module then handles all shared behavior in one place:
//! - Draining legacy `extra["标签"]` / `extra["tags"]` strings into `tags`
//! - Stripping standalone tag-only lines and trailing hashtag runs from `title`,
//!   `text`, and `Content::Text` so tags are never duplicated between body copy
//!   and the card's tag-pill row
//! - Preserving hashtags that are part of a sentence, so prose stays intact
//! - Skipping speculative extraction on forum/article platforms where `#` marks
//!   floor numbers, preprocessor directives, or Markdown headings.

use crate::constants::Platform;

use super::{Content, ParseResult};

/// Maximum character length of an unknown generic hashtag token.
const MAX_GENERIC_TAG_CHARS: usize = 40;

#[derive(Debug, Clone, Copy)]
struct TagSpan<'a> {
    start: usize,
    end: usize,
    name: &'a str,
}

/// Result of stripping standalone and trailing tags from a text block.
pub enum StripOutcome<'a> {
    /// No lines or trailing tags were removed; caller can keep the original text
    /// without allocating.
    Unchanged,
    /// Tags were removed, leaving `cleaned` (`None` if only tags/whitespace
    /// remained) and the stripped tag names in document order.
    Stripped {
        cleaned: Option<String>,
        tags: Vec<&'a str>,
    },
}

/// Normalize a single raw tag string by trimming outer whitespace and any
/// leading `#` prefixes. Returns an empty slice if nothing remains.
pub fn normalize_tag_name(raw: &str) -> &str {
    raw.trim().trim_start_matches('#').trim()
}

/// Parse a serialized tag string (legacy `extra["标签"]` / `extra["tags"]`,
/// comma-separated lists like `"虚拟,直播"` or `"C#,直播"`, or `#`-prefixed
/// lists like `"#2026 vlog #C# #露营"`) into deduplicated bare tag names
/// without `#`.
pub fn parse_tag_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let tokens: Vec<&str> = if trimmed.starts_with('#') || has_prefixed_hashtag(trimmed) {
        split_hashtag_tokens(trimmed)
    } else if trimmed.contains(',') || trimmed.contains('，') {
        trimmed.split([',', '，']).collect()
    } else {
        trimmed.split_whitespace().collect()
    };

    let mut out = Vec::new();
    for token in tokens {
        let name = normalize_tag_name(token);
        if !name.is_empty() && !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    }
    out
}

/// True when `trimmed` contains a `#` at a hashtag-prefix position (preceded
/// by whitespace or a comma) rather than inside a bare tag like `C#,直播`.
fn has_prefixed_hashtag(trimmed: &str) -> bool {
    let mut prev: Option<char> = None;
    for ch in trimmed.chars() {
        if ch == '#' && prev.is_some_and(|p| p.is_whitespace() || matches!(p, ',' | '，')) {
            return true;
        }
        prev = Some(ch);
    }
    false
}

/// Split a `#`-prefixed tag string on `#` boundaries preceded by whitespace or
/// commas so multi-word tags (`#2026 vlog`), comma-containing tags (`#摄影,vlog`),
/// and tags containing `#` (`#C#`) stay intact.
fn split_hashtag_tokens(trimmed: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut prev: Option<char> = None;
    for (idx, ch) in trimmed.char_indices() {
        if ch == '#'
            && idx > start
            && prev.is_some_and(|p| p.is_whitespace() || matches!(p, ',' | '，'))
        {
            tokens.push(trimmed[start..idx].trim().trim_matches([',', '，']).trim());
            start = idx;
        }
        prev = Some(ch);
    }
    if start < trimmed.len() {
        tokens.push(trimmed[start..].trim().trim_matches([',', '，']).trim());
    }
    tokens
}

/// Whether a platform uses social-media hashtags where trailing/standalone
/// `#tag` and `#tag#` runs should be lifted into structured [`ParseResult::tags`].
///
/// Forum and article platforms (`Nga`, `V2ex`, `Wechat`, `Hongguo`) still
/// deduplicate against explicit `result.tags`, but never speculatively extract
/// unknown `#word` tokens.
pub const fn supports_generic_hashtags(platform: Platform) -> bool {
    !matches!(
        platform,
        Platform::Nga | Platform::V2ex | Platform::Wechat | Platform::Hongguo
    )
}

/// Normalize a [`ParseResult`] in place (and any nested `repost`):
/// drains legacy `extra["标签"]`/`extra["tags"]`, strips standalone/trailing
/// hashtags from `title`, `text`, and `Content::Text`, and merges newly
/// extracted tags into `result.tags` in reading order.
///
/// Strictly idempotent and allocation-free when no `#` or legacy tag keys are
/// present.
pub fn normalize_result_tags(result: &mut ParseResult) {
    normalize_result_tags_with_hints(result, &[]);
}

/// Like [`normalize_result_tags`], with additional platform-supplied tag name
/// hints (e.g. multi-word Xiaohongshu topic names decoded from markup when
/// `tagList` was omitted). Hints are used for boundary matching without being
/// added to `result.tags` unless they are actually stripped from text.
pub fn normalize_result_tags_with_hints(result: &mut ParseResult, extra_hints: &[&str]) {
    drain_legacy_extra_tags(result);

    let extract_generic = supports_generic_hashtags(result.platform);
    let has_hash_anywhere = has_hash_in_result(result);

    if has_hash_anywhere && (extract_generic || !result.tags.is_empty() || !extra_hints.is_empty())
    {
        let mut known_owned = build_sorted_known(&result.tags, extra_hints);
        let mut extracted: Vec<String> = Vec::new();

        // 1. Title (e.g. TikTok / Kuaishou caption-in-title or YouTube `#shorts`).
        if let Some(title) = result.title.as_deref()
            && title.as_bytes().contains(&b'#')
        {
            let known_refs: Vec<&str> = known_owned.iter().map(String::as_str).collect();
            if let StripOutcome::Stripped { cleaned, tags } =
                strip_text_tags(title, &known_refs, extract_generic, true)
            {
                let mut added_known = false;
                for tag in tags {
                    append_unique_str(&mut extracted, tag);
                    added_known |= insert_known_tag(&mut known_owned, tag);
                }
                if added_known {
                    known_owned.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.len()));
                }
                result.title = cleaned;
            }
        }

        // 2. Body `text` + `Content::Text` synchronization.
        let single_text_mirrors_body = count_text_contents(&result.contents) == 1
            && result.text.as_deref().is_some_and(|body| {
                result
                    .contents
                    .iter()
                    .any(|c| matches!(c, Content::Text(t) if t == body))
            });

        let mut body_changed = false;
        if let Some(text) = result.text.as_deref()
            && text.as_bytes().contains(&b'#')
        {
            let known_refs: Vec<&str> = known_owned.iter().map(String::as_str).collect();
            if let StripOutcome::Stripped { cleaned, tags } =
                strip_text_tags(text, &known_refs, extract_generic, true)
            {
                let mut added_known = false;
                for tag in tags {
                    append_unique_str(&mut extracted, tag);
                    added_known |= insert_known_tag(&mut known_owned, tag);
                }
                if added_known {
                    known_owned.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.len()));
                }
                result.text = cleaned;
                body_changed = true;
            }
        }

        if single_text_mirrors_body {
            if body_changed {
                sync_single_text_content(&mut result.contents, result.text.as_deref());
            }
        } else if count_text_contents(&result.contents) > 0 {
            // Pass A: drop standalone tag-only lines across all `Content::Text`
            // blocks first, removing blocks that become empty so Pass B targets
            // the true final surviving text block (preserving sync & idempotency).
            let mut added_known = false;
            {
                let known_refs: Vec<&str> = known_owned.iter().map(String::as_str).collect();
                let mut newly_found: Vec<String> = Vec::new();
                result.contents.retain_mut(|content| {
                    let Content::Text(segment) = content else {
                        return true;
                    };
                    if !segment.as_bytes().contains(&b'#') {
                        return true;
                    }
                    match strip_text_tags(segment, &known_refs, extract_generic, false) {
                        StripOutcome::Unchanged => true,
                        StripOutcome::Stripped { cleaned, tags } => {
                            for tag in tags {
                                append_unique_str(&mut extracted, tag);
                                append_unique_str(&mut newly_found, tag);
                            }
                            match cleaned {
                                Some(new_text) => {
                                    *segment = new_text;
                                    true
                                }
                                None => false,
                            }
                        }
                    }
                });
                for tag in newly_found {
                    added_known |= insert_known_tag(&mut known_owned, &tag);
                }
            }
            if added_known {
                known_owned.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.len()));
            }

            // Pass B: strip trailing hashtags from the final surviving text block.
            if let Some(last_text_idx) = result
                .contents
                .iter()
                .rposition(|c| matches!(c, Content::Text(_)))
            {
                let remove_last = if let Content::Text(segment) =
                    &mut result.contents[last_text_idx]
                    && segment.as_bytes().contains(&b'#')
                {
                    let known_refs: Vec<&str> = known_owned.iter().map(String::as_str).collect();
                    match strip_text_tags(segment, &known_refs, extract_generic, true) {
                        StripOutcome::Unchanged => false,
                        StripOutcome::Stripped { cleaned, tags } => {
                            for tag in tags {
                                append_unique_str(&mut extracted, tag);
                            }
                            match cleaned {
                                Some(new_text) => {
                                    *segment = new_text;
                                    false
                                }
                                None => true,
                            }
                        }
                    }
                } else {
                    false
                };
                if remove_last {
                    result.contents.remove(last_text_idx);
                }
            }
        }

        for tag in extracted {
            result.add_tag(tag);
        }
    }

    if let Some(repost) = result.repost.as_deref_mut() {
        normalize_result_tags(repost);
    }
}

/// Strip standalone tag-only lines (and, when `strip_trailing` is true, trailing
/// hashtag runs on the final remaining line) from `text`.
///
/// Hashtags that are part of a sentence remain untouched, also at its end.
pub fn strip_text_tags<'a>(
    text: &'a str,
    sorted_known: &[&str],
    extract_generic: bool,
    strip_trailing: bool,
) -> StripOutcome<'a> {
    if !text.as_bytes().contains(&b'#') {
        return StripOutcome::Unchanged;
    }

    // Pass 1: identify and drop tag-only lines while collapsing blank lines that
    // become adjacent solely because a tag line between them was removed.
    let mut kept: Vec<(usize, &'a str, Vec<TagSpan<'a>>)> = Vec::new();
    let mut stripped: Vec<(usize, &'a str)> = Vec::new();
    let mut removed_tag_line_since_content = false;
    let mut any_change = false;

    for (line_idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            if removed_tag_line_since_content
                && kept
                    .last()
                    .is_some_and(|(_, prev, _)| prev.trim().is_empty())
            {
                any_change = true;
                continue;
            }
            kept.push((line_idx, line, Vec::new()));
            continue;
        }

        let spans = scan_line_tags(line, sorted_known, extract_generic);
        if is_tag_only_line(line, &spans) {
            for span in spans {
                stripped.push((line_idx, span.name));
            }
            removed_tag_line_since_content = true;
            any_change = true;
            continue;
        }

        kept.push((line_idx, line, spans));
        removed_tag_line_since_content = false;
    }

    // Trim leading and trailing blank lines exposed by tag-line removal.
    let start = kept
        .iter()
        .position(|(_, line, _)| !line.trim().is_empty())
        .unwrap_or(kept.len());
    let end = kept
        .iter()
        .rposition(|(_, line, _)| !line.trim().is_empty())
        .map_or(start, |idx| idx + 1);
    let kept = &mut kept[start..end];

    // Pass 2: strip trailing hashtag run on the final remaining line. If Pass 1
    // discovered new multi-word tags (e.g. a closed `#2026 vlog#` line), expand
    // the known list and re-scan the final line so open forms like `#2026 vlog`
    // match in one pass (keeping normalization strictly idempotent).
    if strip_trailing && let Some((line_idx, last_line, last_spans)) = kept.last_mut() {
        if last_line.as_bytes().contains(&b'#')
            && stripped
                .iter()
                .any(|(_, name)| !sorted_known.contains(name))
        {
            let mut expanded: Vec<&str> = sorted_known.to_vec();
            for &(_, name) in &stripped {
                if !expanded.contains(&name) {
                    expanded.push(name);
                }
            }
            expanded.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.len()));
            *last_spans = scan_line_tags(last_line, &expanded, extract_generic);
        }

        let mut cut = last_line.len();
        let mut trailing_rev: Vec<&'a str> = Vec::new();
        for span in last_spans.iter().rev() {
            if last_line[span.end..cut].trim().is_empty() {
                cut = span.start;
                trailing_rev.push(span.name);
            } else {
                break;
            }
        }
        if !trailing_rev.is_empty() && !needs_tag(&last_line[..cut], trailing_rev.len()) {
            *last_line = last_line[..cut].trim_end();
            for name in trailing_rev.into_iter().rev() {
                stripped.push((*line_idx, name));
            }
            any_change = true;
        }
    }

    if !any_change {
        return StripOutcome::Unchanged;
    }

    stripped.sort_by_key(|(line_idx, _)| *line_idx);
    let mut tags = Vec::with_capacity(stripped.len());
    for (_, name) in stripped {
        if !tags.contains(&name) {
            tags.push(name);
        }
    }

    let cleaned = if kept.is_empty() {
        None
    } else {
        let mut joined = String::with_capacity(text.len());
        for (i, (_, line, _)) in kept.iter().enumerate() {
            if i > 0 {
                joined.push('\n');
            }
            joined.push_str(line);
        }
        let trimmed = joined.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == joined.len() {
            Some(joined)
        } else {
            Some(trimmed.to_owned())
        }
    };

    StripOutcome::Stripped { cleaned, tags }
}

/// Whether the text before `count` trailing hashtags is incomplete without
/// them, as in "Live from #Tokyo" or "欢迎来到#上海".
///
/// When in doubt the text wins: a tag left in it is still readable, a sentence
/// without its object is not.
fn needs_tag(before: &str, count: usize) -> bool {
    const CONNECTING_CHARS: &str = "在到和与跟及或是去从叫给把被对向用于为像：:，,、（(“「《【&+";
    const CONNECTING_WORDS: [&str; 32] = [
        "a", "an", "the", "this", "that", "my", "our", "your", "his", "her", "their", "its", "of",
        "in", "on", "at", "to", "from", "for", "with", "by", "about", "into", "and", "or", "is",
        "are", "was", "be", "as", "like", "than",
    ];

    let text = before.trim_end();
    let Some(last) = text.chars().next_back() else {
        return false;
    };
    // Written without a space, a single tag replaces a word of the sentence.
    // Several tags are a list, however they are attached.
    let is_attached = text.len() == before.len() && last.is_alphanumeric();
    if count == 1 && (is_attached || last == '的') {
        return true;
    }
    let word = text
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    CONNECTING_CHARS.contains(last)
        || CONNECTING_WORDS
            .iter()
            .any(|connecting| word.eq_ignore_ascii_case(connecting))
}

fn drain_legacy_extra_tags(result: &mut ParseResult) {
    for key in ["标签", "tags"] {
        if let Some(raw) = result.extra.remove(key) {
            for tag in parse_tag_list(&raw) {
                result.add_tag(tag);
            }
        }
    }
}

fn has_hash_in_result(result: &ParseResult) -> bool {
    result
        .title
        .as_deref()
        .is_some_and(|s| s.as_bytes().contains(&b'#'))
        || result
            .text
            .as_deref()
            .is_some_and(|s| s.as_bytes().contains(&b'#'))
        || result
            .contents
            .iter()
            .any(|c| matches!(c, Content::Text(s) if s.as_bytes().contains(&b'#')))
}

fn count_text_contents(contents: &[Content]) -> usize {
    contents
        .iter()
        .filter(|c| matches!(c, Content::Text(_)))
        .count()
}

fn sync_single_text_content(contents: &mut Vec<Content>, cleaned: Option<&str>) {
    match cleaned {
        Some(text) => {
            if let Some(Content::Text(existing)) =
                contents.iter_mut().find(|c| matches!(c, Content::Text(_)))
            {
                existing.clear();
                existing.push_str(text);
            }
        }
        None => {
            contents.retain(|c| !matches!(c, Content::Text(_)));
        }
    }
}

fn build_sorted_known(tags: &[String], extra_hints: &[&str]) -> Vec<String> {
    let mut known: Vec<String> = Vec::with_capacity(tags.len() + extra_hints.len());
    for raw in tags
        .iter()
        .map(String::as_str)
        .chain(extra_hints.iter().copied())
    {
        insert_known_tag(&mut known, raw);
    }
    known.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.len()));
    known
}

fn insert_known_tag(known: &mut Vec<String>, raw: &str) -> bool {
    let name = normalize_tag_name(raw);
    if !name.is_empty() && !known.iter().any(|existing| existing == name) {
        known.push(name.to_owned());
        true
    } else {
        false
    }
}

fn append_unique_str(dest: &mut Vec<String>, item: &str) {
    if !item.is_empty() && !dest.iter().any(|existing| existing == item) {
        dest.push(item.to_owned());
    }
}

fn scan_line_tags<'a>(
    line: &'a str,
    sorted_known: &[&str],
    extract_generic: bool,
) -> Vec<TagSpan<'a>> {
    if !line.as_bytes().contains(&b'#') {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut pos = 0;
    let mut prev_was_tag = false;
    while pos < line.len() {
        if line.as_bytes()[pos] == b'#'
            && let Some(span) = parse_tag_at(line, pos, prev_was_tag, sorted_known, extract_generic)
        {
            pos = span.end;
            spans.push(span);
            prev_was_tag = true;
            continue;
        }
        let ch = line[pos..].chars().next().expect("pos < line.len()");
        pos += ch.len_utf8();
        prev_was_tag = false;
    }
    spans
}

fn parse_tag_at<'a>(
    line: &'a str,
    pos: usize,
    prev_was_tag: bool,
    sorted_known: &[&str],
    extract_generic: bool,
) -> Option<TagSpan<'a>> {
    let rest = line.get(pos..)?.strip_prefix('#')?;
    if rest.is_empty() {
        return None;
    }

    // Never strip URL fragments like `https://zh.wikipedia.org/wiki/条目#历史`
    // or `https://example.com/~user#bio`.
    if !prev_was_tag && pos > 0 {
        let token_prefix = line[..pos].rsplit(char::is_whitespace).next().unwrap_or("");
        if token_prefix.contains("://") || token_prefix.starts_with("www.") {
            return None;
        }
    }

    let at_prefix_boundary = pos == 0
        || prev_was_tag
        || line[..pos]
            .chars()
            .next_back()
            .is_some_and(is_tag_prefix_boundary);
    if !at_prefix_boundary {
        return None;
    }

    // 1. Exact match against known structured tags (sorted longest-first) so
    // multi-word (`#2026 vlog`), comma-bearing (`#摄影,vlog`), or `#`-bearing
    // (`#C#`) tags match unambiguously.
    for &tag in sorted_known {
        let Some(after) = rest.strip_prefix(tag) else {
            continue;
        };
        let name = &rest[..tag.len()];
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            return Some(TagSpan {
                start: pos,
                end: pos + 1 + tag.len(),
                name,
            });
        }
        if let Some(after_close) = after.strip_prefix('#') {
            if after_close.is_empty()
                || after_close.starts_with(char::is_whitespace)
                || after_close.starts_with('#')
            {
                return Some(TagSpan {
                    start: pos,
                    end: pos + 1 + tag.len() + 1,
                    name,
                });
            }
            // Immediately followed by another `#next_tag` without whitespace (`#a#b`).
            return Some(TagSpan {
                start: pos,
                end: pos + 1 + tag.len(),
                name,
            });
        }
    }

    if !extract_generic {
        return None;
    }

    // Markdown headings (`# 标题`) start with whitespace after `#` and are never tags.
    if rest.starts_with(char::is_whitespace) {
        return None;
    }

    // 2. Closed hashtag `#<name>#` (Weibo / Bilibili / multi-word closed tags).
    // Only treat the next `#` as a closing delimiter when what follows it is
    // end-of-line, whitespace, or another `#` — otherwise `#a#b` is two adjacent
    // open hashtags (common on Douyin) — and never bridge across prose into `C#` / `F#`.
    if let Some(close_idx) = rest.find('#') {
        let inner = &rest[..close_idx];
        let after_close = &rest[close_idx + 1..];
        let valid_close_boundary = after_close.is_empty()
            || after_close.starts_with(char::is_whitespace)
            || after_close.starts_with('#');
        if valid_close_boundary
            && !inner.is_empty()
            && !inner.ends_with(char::is_whitespace)
            && !ends_with_sharp_language(inner)
            && !inner.contains(is_closed_tag_forbidden)
            && is_valid_generic_tag_name(inner)
        {
            return Some(TagSpan {
                start: pos,
                end: pos + 1 + close_idx + 1,
                name: inner,
            });
        }
    }

    // 3. Open hashtag `#<name>` (Douyin / TikTok / Instagram / Twitter / Kuaishou).
    let end_rel = rest.find(is_open_tag_stop).unwrap_or(rest.len());
    let candidate = &rest[..end_rel];
    if candidate.is_empty() || candidate.ends_with('.') || !is_valid_generic_tag_name(candidate) {
        return None;
    }
    let after = &rest[end_rel..];
    if !(after.is_empty() || after.starts_with(char::is_whitespace) || after.starts_with('#')) {
        return None;
    }

    Some(TagSpan {
        start: pos,
        end: pos + 1 + candidate.len(),
        name: candidate,
    })
}

/// Prevent `#tag` matching from eating URL fragments, double-hash typos (`##tag`),
/// inline identifiers (`foo#bar`), or CSS values (`color:#fff`), while recognizing
/// tags after whitespace, CJK prose, or punctuation.
fn is_tag_prefix_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || (!ch.is_ascii_alphanumeric()
            && !matches!(ch, '#' | '_' | '/' | ':' | '.' | '?' | '&' | '=' | '-'))
}

/// True when `inner` ends with a standalone `C`/`c`/`F`/`f` before `#` (e.g.
/// `Rust vs C#`, `Java和C#`, `ML/F#`), so `#` belongs to the language name
/// rather than closing an earlier hashtag. Words like `#NYC#` or `#GIF#` stay valid.
fn ends_with_sharp_language(inner: &str) -> bool {
    let mut chars = inner.chars();
    let Some(last) = chars.next_back() else {
        return false;
    };
    if !matches!(last, 'C' | 'c' | 'F' | 'f') {
        return false;
    }
    chars
        .next_back()
        .is_some_and(|prev| !prev.is_ascii_alphanumeric())
}

fn is_closed_tag_forbidden(ch: char) -> bool {
    matches!(
        ch,
        '\r' | '\n'
            | ','
            | '，'
            | '。'
            | '、'
            | ';'
            | '；'
            | ':'
            | '：'
            | '!'
            | '！'
            | '?'
            | '？'
            | '('
            | ')'
            | '（'
            | '）'
            | '['
            | ']'
            | '【'
            | '】'
            | '{'
            | '}'
            | '<'
            | '>'
            | '"'
            | '\''
            | '“'
            | '”'
            | '‘'
            | '’'
            | '`'
            | '|'
            | '\\'
            | '/'
    )
}

fn is_open_tag_stop(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '#' | ','
                | '，'
                | '。'
                | '、'
                | ';'
                | '；'
                | ':'
                | '：'
                | '!'
                | '！'
                | '?'
                | '？'
                | '('
                | ')'
                | '（'
                | '）'
                | '['
                | ']'
                | '【'
                | '】'
                | '{'
                | '}'
                | '<'
                | '>'
                | '《'
                | '》'
                | '"'
                | '\''
                | '“'
                | '”'
                | '‘'
                | '’'
                | '`'
                | '|'
                | '\\'
                | '/'
        )
}

fn is_valid_generic_tag_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let char_count = name.chars().count();
    if char_count > MAX_GENERIC_TAG_CHARS {
        return false;
    }
    // Must contain at least one alphanumeric or non-ASCII (CJK / emoji) character.
    if !name.chars().any(|c| c.is_alphanumeric() || !c.is_ascii()) {
        return false;
    }
    // Reject bare numeric references like `#1` or `#123`.
    if name.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // Reject 6- or 8-char hex color codes containing digits (e.g. `#ff2442`),
    // while keeping pure-letter words like `#cafe` or `#facade`.
    if matches!(name.len(), 6 | 8)
        && name.bytes().all(|b| b.is_ascii_hexdigit())
        && name.bytes().any(|b| b.is_ascii_digit())
    {
        return false;
    }
    // Reject common C/C++/C# preprocessor directives.
    const PREPROCESSOR: &[&str] = &[
        "include",
        "define",
        "undef",
        "pragma",
        "ifdef",
        "ifndef",
        "endif",
        "elif",
        "region",
        "endregion",
    ];
    !PREPROCESSOR.iter().any(|kw| name.eq_ignore_ascii_case(kw))
}

fn is_tag_only_line(line: &str, spans: &[TagSpan<'_>]) -> bool {
    if spans.is_empty() {
        return false;
    }
    if !line[..spans[0].start].trim().is_empty() {
        return false;
    }
    for pair in spans.windows(2) {
        if !line[pair[0].end..pair[1].start].trim().is_empty() {
            return false;
        }
    }
    line[spans.last().unwrap().end..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::ImageContent;

    #[test]
    fn parse_tag_list_handles_multiword_commas_and_bare_lists() {
        assert_eq!(parse_tag_list("#川西 #日落 #川西"), vec!["川西", "日落"]);
        assert_eq!(
            parse_tag_list("虚拟,直播，杂谈"),
            vec!["虚拟", "直播", "杂谈"]
        );
        assert_eq!(parse_tag_list("C#,直播"), vec!["C#", "直播"]);
        assert_eq!(
            parse_tag_list("#摄影,vlog #川西"),
            vec!["摄影,vlog", "川西"]
        );
        assert_eq!(
            parse_tag_list("#2026 vlog #C# #露营"),
            vec!["2026 vlog", "C#", "露营"]
        );
        assert_eq!(parse_tag_list("# #有效"), vec!["有效"]);
    }

    #[test]
    fn generic_extraction_lifts_trailing_and_standalone_hashtags() {
        let mut douyin = ParseResult::new(Platform::Douyin).with_text("测试视频描述 #抖音 #搞笑");
        douyin.normalize_tags();
        assert_eq!(douyin.text.as_deref(), Some("测试视频描述"));
        assert_eq!(douyin.tags, vec!["抖音", "搞笑"]);

        // Adjacent hashtags without whitespace (`#a#b#c`), common on Douyin.
        let mut adjacent = ParseResult::new(Platform::Douyin).with_text("绝美落日#川西#日落#摄影");
        adjacent.normalize_tags();
        assert_eq!(adjacent.text.as_deref(), Some("绝美落日"));
        assert_eq!(adjacent.tags, vec!["川西", "日落", "摄影"]);

        // TikTok caption-in-title.
        let mut tiktok = ParseResult::new(Platform::TikTok)
            .with_title("This is a test TikTok video description #fyp #viral");
        tiktok.normalize_tags();
        assert_eq!(
            tiktok.title.as_deref(),
            Some("This is a test TikTok video description")
        );
        assert_eq!(tiktok.tags, vec!["fyp", "viral"]);

        // Weibo closed `#topic#`.
        let mut weibo = ParseResult::new(Platform::Weibo).with_text("今天的落日真美 #旅行日记#");
        weibo.normalize_tags();
        assert_eq!(weibo.text.as_deref(), Some("今天的落日真美"));
        assert_eq!(weibo.tags, vec!["旅行日记"]);
    }

    #[test]
    fn hashtags_that_complete_a_sentence_stay_in_it() {
        for (text, cleaned) in [
            ("Live from #Tokyo", None),
            ("Thanks to the #OpenSource #community", None),
            ("欢迎来到#上海", None),
            ("今天聊聊 Rust 和 #Go", None),
            ("最喜欢的 #川西", None),
            ("本期话题：#旅行 #摄影", None),
            ("我爱#上海", None),
            // Lists after a complete sentence are still lifted.
            ("Sunset over the bay #travel", Some("Sunset over the bay")),
            ("终于到家了！#日常", Some("终于到家了！")),
            ("我爱上海#旅行 #周末", Some("我爱上海")),
        ] {
            let mut post = ParseResult::new(Platform::Douyin).with_text(text);
            post.normalize_tags();
            assert_eq!(post.text.as_deref(), Some(cleaned.unwrap_or(text)));
            assert_eq!(post.tags.is_empty(), cleaned.is_none(), "{text}");
            let once = post.clone();
            post.normalize_tags();
            assert_eq!((post.text, post.tags), (once.text, once.tags));
        }
    }

    #[test]
    fn inline_hashtags_sharp_languages_urls_and_typos_remain_safe() {
        let mut inline =
            ParseResult::new(Platform::Weibo).with_text("#每日一图# 今天的落日真美 #摄影#");
        inline.normalize_tags();
        assert_eq!(inline.text.as_deref(), Some("#每日一图# 今天的落日真美"));
        assert_eq!(inline.tags, vec!["摄影"]);

        // Open hashtag must not bridge across prose into `C#` / `F#`.
        for sample in [
            "#Rust vs C#",
            "今天聊聊 #Rust 和 C#",
            "#今日话题：你更喜欢 Java 还是 C#",
            "参考 https://zh.wikipedia.org/wiki/条目#历史",
            "https://example.com/~user#bio",
            "正文 ##抖音",
            "Check out #rust.",
        ] {
            let mut post = ParseResult::new(Platform::Twitter).with_text(sample);
            post.normalize_tags();
            assert_eq!(post.text.as_deref(), Some(sample), "{sample}");
            assert!(post.tags.is_empty(), "{sample}: {:?}", post.tags);
        }

        // Valid closed words ending in C/F still match.
        let mut nyc = ParseResult::new(Platform::Weibo).with_text("夜色 #NYC# #GIF#");
        nyc.normalize_tags();
        assert_eq!(nyc.text.as_deref(), Some("夜色"));
        assert_eq!(nyc.tags, vec!["NYC", "GIF"]);

        let mut tech = ParseResult::new(Platform::Twitter)
            .with_text("# 标题\n参考 https://example.com/#section 第#1条 颜色 #ff2442 #include");
        tech.normalize_tags();
        assert_eq!(
            tech.text.as_deref(),
            Some("# 标题\n参考 https://example.com/#section 第#1条 颜色 #ff2442 #include")
        );
        assert!(tech.tags.is_empty());

        // Forum platforms skip speculative extraction.
        let mut v2ex = ParseResult::new(Platform::V2ex).with_text("讨论一下新版本 #rust #async");
        v2ex.normalize_tags();
        assert_eq!(v2ex.text.as_deref(), Some("讨论一下新版本 #rust #async"));
        assert!(v2ex.tags.is_empty());
    }

    #[test]
    fn multi_block_contents_and_cross_field_multiword_tags_stay_synced_and_idempotent() {
        let mut multi = ParseResult::new(Platform::Xiaoheihe)
            .with_text("第一段 #标签A\n\n#标签B")
            .with_contents(vec![
                Content::Text("第一段 #标签A".to_owned()),
                Content::Image(ImageContent::new().with_url("https://example.com/1.jpg")),
                Content::Text("#标签B".to_owned()),
            ]);
        multi.normalize_tags();

        assert_eq!(multi.text.as_deref(), Some("第一段"));
        assert_eq!(multi.tags, vec!["标签A", "标签B"]);
        assert_eq!(multi.contents.len(), 2);
        assert!(matches!(&multi.contents[0], Content::Text(t) if t == "第一段"));
        assert!(matches!(&multi.contents[1], Content::Image(_)));

        // Strictly idempotent on a second call.
        let snapshot_text = multi.text.clone();
        let snapshot_tags = multi.tags.clone();
        let snapshot_len = multi.contents.len();
        multi.normalize_tags();
        assert_eq!(multi.text, snapshot_text);
        assert_eq!(multi.tags, snapshot_tags);
        assert_eq!(multi.contents.len(), snapshot_len);

        // Multi-word closed tag discovered in Pass 1 / title also matches open form on Pass 1.
        let mut cross = ParseResult::new(Platform::Weibo).with_text("#2026 vlog#\n正文 #2026 vlog");
        cross.normalize_tags();
        assert_eq!(cross.text.as_deref(), Some("正文"));
        assert_eq!(cross.tags, vec!["2026 vlog"]);
    }

    #[test]
    fn known_tags_dedupe_across_body_and_mirroring_content_text() {
        let mut post = ParseResult::new(Platform::Xiaohongshu)
            .with_title("标题")
            .with_text("#海缸 #海参 #2026 vlog")
            .with_content(Content::Text("#海缸 #海参 #2026 vlog".to_owned()))
            .with_tags(["海缸", "海参", "2026 vlog"]);
        post.normalize_tags();
        assert_eq!(post.text, None);
        assert!(post.contents.is_empty());
        assert_eq!(post.tags, vec!["海缸", "海参", "2026 vlog"]);

        post.normalize_tags();
        assert_eq!(post.text, None);
        assert_eq!(post.tags, vec!["海缸", "海参", "2026 vlog"]);
    }

    #[test]
    fn legacy_extra_tags_and_repost_tags_are_normalized() {
        let repost = ParseResult::new(Platform::Weibo).with_text("原博正文 #转发话题#");
        let mut post = ParseResult::new(Platform::Bilibili)
            .with_text("转发看看 #围观")
            .with_extra("标签", "#川西 #围观")
            .with_repost(repost);
        post.normalize_tags();

        assert_eq!(post.text.as_deref(), Some("转发看看"));
        assert_eq!(post.tags, vec!["川西", "围观"]);
        assert!(!post.extra.contains_key("标签"));

        let repost = post.repost.as_ref().unwrap();
        assert_eq!(repost.text.as_deref(), Some("原博正文"));
        assert_eq!(repost.tags, vec!["转发话题"]);
    }

    #[test]
    fn tag_only_middle_lines_collapse_without_doubling_blank_lines() {
        let mut post =
            ParseResult::new(Platform::Instagram).with_text("第一段\n\n#sunset #tokyo\n\n第二段");
        post.normalize_tags();
        assert_eq!(post.text.as_deref(), Some("第一段\n\n第二段"));
        assert_eq!(post.tags, vec!["sunset", "tokyo"]);
    }
}
