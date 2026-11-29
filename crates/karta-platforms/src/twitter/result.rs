use std::borrow::Cow;
use std::collections::HashSet;

use serde::{Deserialize, Deserializer};
use url::Url;

use karta_core::Platform;
use karta_core::data::{Author, Content, DynamicContent, ImageContent, ParseResult, VideoContent};

/// Maximum nesting depth when parsing quoted tweets.
pub(super) const MAX_QUOTE_DEPTH: u8 = 1;

/// Maximum duration (in seconds) when converting Twitter GIFs to animated GIF files.
const GIF_MAX_DURATION_SECS: u64 = 30;

// ---------------------------------------------------------------------------
// Normalized intermediate tweet model
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub(super) struct Tweet {
    pub(super) url: Option<String>,
    pub(super) title: Option<String>,
    pub(super) text: String,
    pub(super) author: TweetAuthor,
    pub(super) timestamp: Option<i64>,
    pub(super) stats: TweetStats,
    pub(super) media: Vec<TweetMedia>,
    pub(super) poll: Option<TweetPoll>,
    pub(super) quote: Option<Box<Tweet>>,
}

#[derive(Debug, Default)]
pub(super) struct TweetAuthor {
    pub(super) name: String,
    pub(super) screen_name: Option<String>,
    pub(super) avatar_url: Option<String>,
    pub(super) profile_url: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct TweetStats {
    pub(super) views: Option<u64>,
    pub(super) likes: Option<u64>,
    pub(super) retweets: Option<u64>,
    pub(super) replies: Option<u64>,
    pub(super) bookmarks: Option<u64>,
}

#[derive(Debug)]
pub(super) enum TweetMedia {
    Photo {
        url: String,
        width: Option<u32>,
        height: Option<u32>,
        alt: Option<String>,
    },
    Video {
        url: String,
        backup_urls: Vec<String>,
        thumbnail_url: Option<String>,
        duration_secs: Option<u64>,
        width: Option<u32>,
        height: Option<u32>,
    },
    Gif {
        url: String,
        thumbnail_url: Option<String>,
    },
}

#[derive(Debug)]
pub(super) struct TweetPoll {
    pub(super) choices: Vec<TweetPollChoice>,
    pub(super) total_votes: Option<u64>,
}

#[derive(Debug)]
pub(super) struct TweetPollChoice {
    pub(super) label: String,
    pub(super) percentage: Option<f64>,
    pub(super) count: Option<u64>,
}

impl Tweet {
    /// Convert this normalized tweet into a [`ParseResult`].
    pub(super) fn into_parse_result(self, fallback_url: Option<&str>) -> ParseResult {
        let author = build_author(self.author);
        let mut result = ParseResult::new(Platform::Twitter).with_author(author);

        if let Some(url) = non_empty(self.url)
            .map(|url| canonicalize_tweet_url(&url))
            .or_else(|| {
                fallback_url
                    .filter(|u| !u.trim().is_empty())
                    .map(str::to_string)
            })
        {
            result = result.with_url(url);
        }

        if let Some(title) = self
            .title
            .map(|t| unescape_twitter_text(&t).trim().to_string())
            .filter(|t| !t.is_empty())
        {
            result = result.with_title(title);
        }

        let body = format_body(&self.text, self.poll.as_ref());
        if !body.is_empty() {
            result = result.with_text(body);
        }

        if let Some(timestamp) = self.timestamp {
            result = result.with_timestamp(timestamp);
        }

        apply_stats(&mut result, &self.stats);
        apply_media(&mut result, self.media);

        if let Some(quote) = self.quote {
            result = result.with_repost(quote.into_parse_result(None));
        }

        result
    }
}

fn build_author(author: TweetAuthor) -> Author {
    let screen_name = non_empty(author.screen_name);
    let display_name = non_empty(Some(author.name))
        .or_else(|| screen_name.clone())
        .unwrap_or_else(|| "Twitter User".to_string());

    let mut out = Author::new(display_name);
    if let Some(avatar) = non_empty(author.avatar_url) {
        out = out.with_avatar(upgrade_avatar_url(&avatar));
    }
    if let Some(url) = non_empty(author.profile_url)
        .map(|u| canonicalize_tweet_url(&u))
        .or_else(|| screen_name.map(|handle| format!("https://x.com/{handle}")))
    {
        out = out.with_url(url);
    }
    out
}

fn format_body(raw_text: &str, poll: Option<&TweetPoll>) -> String {
    let mut body = unescape_twitter_text(raw_text).trim().to_string();

    if let Some(poll) = poll
        && !poll.choices.is_empty()
    {
        let mut lines = Vec::with_capacity(poll.choices.len() + 1);
        match poll.total_votes {
            Some(total) => lines.push(format!("投票（共 {total} 票）：")),
            None => lines.push("投票：".to_string()),
        }
        for choice in &poll.choices {
            let label = unescape_twitter_text(&choice.label);
            let label = label.trim();
            if let Some(pct) = choice.percentage {
                lines.push(format!("• {label} ({pct:.1}%)"));
            } else if let Some(count) = choice.count {
                lines.push(format!("• {label} ({count})"));
            } else {
                lines.push(format!("• {label}"));
            }
        }
        let poll_block = lines.join("\n");
        if body.is_empty() {
            body = poll_block;
        } else {
            body.push_str("\n\n");
            body.push_str(&poll_block);
        }
    }

    body
}

fn apply_stats(result: &mut ParseResult, stats: &TweetStats) {
    for (key, value) in [
        ("views", stats.views),
        ("likes", stats.likes),
        ("retweets", stats.retweets),
        ("comments", stats.replies),
        ("bookmarks", stats.bookmarks),
    ] {
        if let Some(count) = value {
            result.add_extra(key, format_count(count));
        }
    }
}

fn format_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.1}亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

fn apply_media(result: &mut ParseResult, media_items: Vec<TweetMedia>) {
    for item in media_items {
        match item {
            TweetMedia::Photo {
                url,
                width,
                height,
                alt,
            } => {
                if url.trim().is_empty() {
                    continue;
                }
                let mut image = ImageContent::new().with_url(twitter_original_image_url(&url));
                if let (Some(w), Some(h)) = (width.filter(|&v| v > 0), height.filter(|&v| v > 0)) {
                    image = image.with_dimensions(w, h);
                }
                if let Some(alt) = alt
                    .map(|a| unescape_twitter_text(&a).trim().to_string())
                    .filter(|a| !a.is_empty())
                {
                    image = image.with_alt(alt);
                }
                result.add_content(Content::Image(image));
            }
            TweetMedia::Video {
                url,
                backup_urls,
                thumbnail_url,
                duration_secs,
                width,
                height,
            } => {
                let candidates = dedup_urls(Some(url), backup_urls);
                if candidates.is_empty() {
                    continue;
                }
                let mut video = VideoContent::new().with_url_candidates(candidates);
                if let Some(thumb) = non_empty(thumbnail_url) {
                    video = video.with_cover(thumb);
                }
                if let Some(duration) = duration_secs.filter(|&d| d > 0) {
                    video = video.with_duration(duration);
                }
                if let (Some(w), Some(h)) = (width.filter(|&v| v > 0), height.filter(|&v| v > 0)) {
                    video = video.with_dimensions(w, h);
                }
                result.add_content(Content::Video(video));
            }
            TweetMedia::Gif { url, thumbnail_url } => {
                if url.trim().is_empty() {
                    continue;
                }
                let idx = result.contents.len();
                let mut dynamic = DynamicContent::new(format!("twitter_gif_{idx}"), "GIF")
                    .with_gif_conversion(url, GIF_MAX_DURATION_SECS);
                if let Some(thumb) = non_empty(thumbnail_url) {
                    dynamic = dynamic.with_cover(thumb);
                }
                result.add_content(Content::Dynamic(dynamic));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared normalization & serde helpers
// ---------------------------------------------------------------------------

/// Deserialize a field that may be JSON `null` using `T::default()`.
pub(super) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub(super) fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) fn status_url(screen_name: Option<&str>, id: Option<&str>) -> Option<String> {
    let handle = screen_name?.trim();
    let id = id?.trim();
    if handle.is_empty() || id.is_empty() {
        return None;
    }
    Some(format!("https://x.com/{handle}/status/{id}"))
}

pub(super) fn is_bare_tco_link(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.contains(char::is_whitespace)
        && (trimmed.starts_with("https://t.co/") || trimmed.starts_with("http://t.co/"))
}

pub(super) fn duration_millis_to_secs(ms: u64) -> Option<u64> {
    if ms == 0 {
        None
    } else {
        Some(((ms + 500) / 1000).max(1))
    }
}

pub(super) fn dedup_urls(
    primary: Option<String>,
    extras: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for url in primary.into_iter().chain(extras) {
        let trimmed = url.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub(super) fn canonicalize_tweet_url(url: &str) -> String {
    if let Some(rest) = url
        .strip_prefix("https://twitter.com/")
        .or_else(|| url.strip_prefix("http://twitter.com/"))
        .or_else(|| url.strip_prefix("https://www.twitter.com/"))
        .or_else(|| url.strip_prefix("http://x.com/"))
    {
        format!("https://x.com/{rest}")
    } else {
        url.to_string()
    }
}

/// Request original resolution for `pbs.twimg.com/media/` URLs without
/// forcing format conversion (preserving PNG/WEBP) or duplicating query params.
pub(super) fn twitter_original_image_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_string();
    };
    if parsed.host_str() != Some("pbs.twimg.com") || !parsed.path().starts_with("/media/") {
        return raw.to_string();
    }

    let existing_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(key, _)| key != "name")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let has_format_param = existing_pairs.iter().any(|(key, _)| key == "format");
    let path_lower = parsed.path().to_ascii_lowercase();
    let has_extension = [".jpg", ".jpeg", ".png", ".webp", ".gif"]
        .iter()
        .any(|ext| path_lower.ends_with(ext));

    {
        let mut query = parsed.query_pairs_mut();
        query.clear();
        for (key, value) in &existing_pairs {
            query.append_pair(key, value);
        }
        if !has_format_param && !has_extension {
            query.append_pair("format", "jpg");
        }
        query.append_pair("name", "orig");
    }

    parsed.into()
}

/// Upgrade Twitter's tiny 48x48 `_normal` avatar URLs to crisp 400x400 avatars.
pub(super) fn upgrade_avatar_url(raw: &str) -> String {
    if raw.contains("pbs.twimg.com/profile_images/") {
        raw.replace("_normal.", "_400x400.")
    } else {
        raw.to_string()
    }
}

/// Decode HTML entities commonly present in Twitter API plain-text fields
/// without stripping literal `<...>` sequences (e.g. `<3` or code snippets).
pub(super) fn unescape_twitter_text(input: &str) -> Cow<'_, str> {
    if !input.contains('&') {
        return Cow::Borrowed(input);
    }

    let mut text = Cow::Borrowed(input);
    for (from, to) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&nbsp;", " "),
    ] {
        if text.contains(from) {
            text = Cow::Owned(text.replace(from, to));
        }
    }
    // Decode `&amp;` last so double-encoded text like `&amp;lt;` becomes `&lt;`.
    if text.contains("&amp;") {
        text = Cow::Owned(text.replace("&amp;", "&"));
    }
    text
}

/// Parse timestamps returned by Twitter APIs:
/// - ISO 8601 / RFC 3339 (`"2025-03-24T14:00:00.000Z"`, used by syndication)
/// - Legacy v1.1 format (`"Mon Mar 24 14:00:00 +0000 2025"`, used by fx/vxtwitter)
pub(super) fn parse_twitter_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }

    chrono::DateTime::parse_from_str(s, "%a %b %d %H:%M:%S %z %Y")
        .ok()
        .map(|dt| dt.timestamp())
        .or_else(|| {
            let parts: Vec<&str> = s.splitn(6, ' ').collect();
            if parts.len() == 6 {
                let naive_str = format!("{} {} {} {}", parts[1], parts[2], parts[3], parts[5]);
                chrono::NaiveDateTime::parse_from_str(&naive_str, "%b %d %H:%M:%S %Y")
                    .ok()
                    .map(|dt| dt.and_utc().timestamp())
            } else {
                None
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_image_url_preserves_format_and_is_idempotent() {
        assert_eq!(
            twitter_original_image_url("https://pbs.twimg.com/media/abc.jpg"),
            "https://pbs.twimg.com/media/abc.jpg?name=orig"
        );
        assert_eq!(
            twitter_original_image_url("https://pbs.twimg.com/media/abc.png"),
            "https://pbs.twimg.com/media/abc.png?name=orig"
        );
        assert_eq!(
            twitter_original_image_url("https://pbs.twimg.com/media/abc.jpg?name=orig"),
            "https://pbs.twimg.com/media/abc.jpg?name=orig"
        );
        assert_eq!(
            twitter_original_image_url("https://pbs.twimg.com/media/abc?format=png&name=large"),
            "https://pbs.twimg.com/media/abc?format=png&name=orig"
        );
        assert_eq!(
            twitter_original_image_url("https://pbs.twimg.com/media/abc"),
            "https://pbs.twimg.com/media/abc?format=jpg&name=orig"
        );
        assert_eq!(
            twitter_original_image_url("https://cdn.example.com/pic.png?token=1"),
            "https://cdn.example.com/pic.png?token=1"
        );
    }

    #[test]
    fn parse_timestamp_supports_iso8601_and_legacy_formats() {
        assert_eq!(
            parse_twitter_timestamp("2025-03-24T14:00:00.000Z"),
            Some(1_742_824_800)
        );
        assert_eq!(
            parse_twitter_timestamp("Mon Mar 24 14:00:00 +0000 2025"),
            Some(1_742_824_800)
        );
        assert_eq!(
            parse_twitter_timestamp("Thu Jan 01 12:00:00 +0000 2024"),
            Some(1_704_110_400)
        );
        assert_eq!(parse_twitter_timestamp("not a date"), None);
    }

    #[test]
    fn upgrade_avatar_replaces_normal_only_on_twimg() {
        assert_eq!(
            upgrade_avatar_url("https://pbs.twimg.com/profile_images/1/abc_normal.jpg"),
            "https://pbs.twimg.com/profile_images/1/abc_400x400.jpg"
        );
        assert_eq!(
            upgrade_avatar_url("https://pbs.twimg.com/profile_images/1/abc_200x200.jpg"),
            "https://pbs.twimg.com/profile_images/1/abc_200x200.jpg"
        );
        assert_eq!(
            upgrade_avatar_url("https://example.com/avatar_normal.jpg"),
            "https://example.com/avatar_normal.jpg"
        );
    }

    #[test]
    fn unescape_decodes_entities_without_stripping_angle_brackets() {
        assert_eq!(
            unescape_twitter_text("a &lt; b &amp; c &gt; d &quot;hi&quot; &amp;lt;3 <3"),
            "a < b & c > d \"hi\" &lt;3 <3"
        );
    }
}
