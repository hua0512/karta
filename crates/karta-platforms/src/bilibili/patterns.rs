//! Bilibili URL and command pattern registration.

use karta_core::parser::RegisteredPattern;
use karta_core::patterns;

/// Domains whose URLs may contain a bare BV or av id; see
/// [`karta_core::parser::Parser::domains`].
pub(super) const DOMAINS: &[&str] = &["bilibili.com", "b23.tv", "bili2233.cn"];

/// Whether `pattern` is a short link that redirects to the actual page.
pub(super) fn is_short_link(pattern: &str) -> bool {
    matches!(pattern, "b23" | "bili2233")
}

/// Build Bilibili parser patterns in precedence order.
///
/// Ids are ASCII tokens. The ASCII word boundary `(?-u:\b)` rejects them
/// inside longer ones ("nav123", "ABV1xx411c7mD") while still matching next to
/// CJK text ("看av170001"), which Unicode `\b` treats as part of the word.
/// Digits are `[0-9]` because `\d` also matches full-width ones.
pub(super) fn registered_patterns() -> Vec<RegisteredPattern> {
    patterns![
        // Audio-only trigger (`bm` command).
        // This must stay before BV/AV patterns so "bm BV..." is audio.
        "bm" => r"(?-u:\b)bm\s+(BV[0-9a-zA-Z]{10})(?-u:\b)(?:\s+([0-9]+)(?-u:\b))?",
        "b23" => r"(?-u:\b)b23\.tv/([A-Za-z0-9._?%&+\-=/#]+)",
        "bili2233" => r"(?-u:\b)bili2233\.cn/([A-Za-z0-9._?%&+\-=/#]+)",
        "bv_page" => r"(?-u:\b)(BV[0-9a-zA-Z]{10})/?\?(?:[^#\s&]+&)*p=([0-9]+)",
        "bv_space" => r"(?-u:\b)(BV[0-9a-zA-Z]{10})\s+([0-9]+)(?-u:\b)",
        "bv" => r"(?-u:\b)(BV[0-9a-zA-Z]{10})(?-u:\b)",
        "av_page" => r"(?-u:\b)av([0-9]+)/?\?(?:[^#\s&]+&)*p=([0-9]+)",
        "av_space" => r"(?-u:\b)av([0-9]+)\s+([0-9]+)(?-u:\b)",
        "av" => r"(?-u:\b)av([0-9]+)(?-u:\b)",
        "dynamic" => r"t\.bilibili\.com/([0-9]+)",
        // `space.bilibili.com/<uid>/dynamic/<id>` has the uid in between, so
        // it cannot collide with this one and keeps its own pattern below.
        "dynamic_page" => r"bilibili\.com(?:/zh-Hans)?/dynamic/([0-9]+)",
        "opus" => r"bilibili\.com(?:/zh-Hans)?/opus/([0-9]+)",
        "live" => r"live\.bilibili\.com/([0-9]+)",
        "space_dynamic" => r"space\.bilibili\.com/[0-9]+/dynamic/([0-9]+)",
        "bangumi" => r"bilibili\.com(?:/zh-Hans)?/bangumi/play/ep([0-9]+)",
        "article" => r"bilibili\.com(?:/zh-Hans)?/read/cv([0-9]+)",
        "favorites" => r"favlist\?fid=([0-9]+)",
    ]
}
