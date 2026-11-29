use karta_core::error::{ParserError, Result};

use super::result::{
    MAX_QUOTE_DEPTH, Tweet, TweetAuthor, TweetMedia, TweetStats, dedup_urls,
    duration_millis_to_secs, parse_twitter_timestamp, status_url,
};

/// Parse a tweet JSON payload from Twitter's `cdn.syndication.twimg.com/tweet-result` endpoint.
pub(super) fn parse_tweet(data: &serde_json::Value) -> Result<Tweet> {
    parse_tweet_inner(data, 0)
}

fn parse_tweet_inner(data: &serde_json::Value, depth: u8) -> Result<Tweet> {
    match data.get("__typename").and_then(|v| v.as_str()) {
        Some("TweetTombstone") => {
            return Err(ParserError::ContentNotFound(
                "Tweet was deleted or is unavailable".to_string(),
            ));
        }
        Some("TweetUnavailable") => {
            return Err(ParserError::ContentNotFound(
                "Tweet is unavailable".to_string(),
            ));
        }
        _ => {}
    }

    let user = data.get("user").and_then(|v| v.as_object());
    let has_user = user.is_some_and(|u| {
        u.get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
            || u.get("screen_name")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
    });
    let has_content = data
        .get("text")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
        || data
            .get("mediaDetails")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| !arr.is_empty())
        || data.get("quoted_tweet").is_some_and(|v| v.is_object());

    if !has_user && !has_content {
        return Err(ParserError::Parse(
            "Syndication API returned an empty or invalid tweet payload".to_string(),
        ));
    }

    let author_name = user
        .and_then(|u| u.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let screen_name = user
        .and_then(|u| u.get("screen_name"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let avatar_url = user
        .and_then(|u| u.get("profile_image_url_https"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);

    let id_str = data.get("id_str").and_then(|v| v.as_str());
    let url = status_url(screen_name.as_deref(), id_str);

    let quoted_id = data
        .pointer("/quoted_tweet/id_str")
        .and_then(|v| v.as_str());
    let text = clean_syndication_text(data, quoted_id);

    let timestamp = data
        .get("created_at")
        .and_then(|v| v.as_str())
        .and_then(parse_twitter_timestamp);

    let stats = TweetStats {
        views: None,
        likes: data.get("favorite_count").and_then(|v| v.as_u64()),
        retweets: data.get("retweet_count").and_then(|v| v.as_u64()),
        replies: data
            .get("conversation_count")
            .or_else(|| data.get("reply_count"))
            .and_then(|v| v.as_u64()),
        bookmarks: None,
    };

    let media = extract_syndication_media(data);

    let quote = if depth < MAX_QUOTE_DEPTH {
        data.get("quoted_tweet")
            .filter(|v| v.is_object())
            .and_then(|quoted| parse_tweet_inner(quoted, depth + 1).ok())
            .map(Box::new)
    } else {
        None
    };

    Ok(Tweet {
        url,
        title: None,
        text,
        author: TweetAuthor {
            name: author_name,
            screen_name,
            avatar_url,
            profile_url: None,
        },
        timestamp,
        stats,
        media,
        poll: None,
        quote,
    })
}

fn clean_syndication_text(data: &serde_json::Value, quoted_id: Option<&str>) -> String {
    let raw = data
        .pointer("/note_tweet/text")
        .or_else(|| data.pointer("/note_tweet/note_tweet_results/result/text"))
        .or_else(|| data.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut text = raw.to_string();

    if let Some(media_entities) = data.pointer("/entities/media").and_then(|v| v.as_array()) {
        for entity in media_entities {
            if let Some(short_url) = entity.get("url").and_then(|v| v.as_str())
                && !short_url.is_empty()
            {
                text = text.replace(short_url, "");
            }
        }
    }

    if let Some(url_entities) = data.pointer("/entities/urls").and_then(|v| v.as_array()) {
        for entity in url_entities {
            let Some(short_url) = entity.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(expanded) = entity.get("expanded_url").and_then(|v| v.as_str()) else {
                continue;
            };
            if short_url.is_empty() {
                continue;
            }
            if quoted_id.is_some_and(|qid| expanded.contains(&format!("/status/{qid}"))) {
                text = text.replace(short_url, "");
            } else if !expanded.is_empty() {
                text = text.replace(short_url, expanded);
            }
        }
    }

    text.trim().to_string()
}

fn extract_syndication_media(data: &serde_json::Value) -> Vec<TweetMedia> {
    let Some(media_array) = data.get("mediaDetails").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(media_array.len());
    for media in media_array {
        let media_type = media.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let thumb = media
            .get("media_url_https")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let width = media
            .pointer("/original_info/width")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let height = media
            .pointer("/original_info/height")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());

        match media_type {
            "photo" => {
                if let Some(url) = thumb {
                    let alt = media
                        .get("ext_alt_text")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    out.push(TweetMedia::Photo {
                        url,
                        width,
                        height,
                        alt,
                    });
                }
            }
            "video" => {
                let candidates = mp4_variants_by_bitrate(media);
                let mut iter = candidates.into_iter();
                if let Some(primary) = iter.next() {
                    let duration_secs = media
                        .pointer("/video_info/duration_millis")
                        .and_then(|v| v.as_u64())
                        .and_then(duration_millis_to_secs);
                    out.push(TweetMedia::Video {
                        url: primary,
                        backup_urls: iter.collect(),
                        thumbnail_url: thumb,
                        duration_secs,
                        width,
                        height,
                    });
                } else if let Some(url) = thumb {
                    out.push(TweetMedia::Photo {
                        url,
                        width,
                        height,
                        alt: None,
                    });
                }
            }
            "animated_gif" => {
                if let Some(gif_url) = mp4_variants_by_bitrate(media).into_iter().next() {
                    out.push(TweetMedia::Gif {
                        url: gif_url,
                        thumbnail_url: thumb,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn mp4_variants_by_bitrate(media: &serde_json::Value) -> Vec<String> {
    let Some(variants) = media
        .pointer("/video_info/variants")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    let mut ranked: Vec<(i64, String)> = variants
        .iter()
        .filter(|variant| variant.get("content_type").and_then(|v| v.as_str()) == Some("video/mp4"))
        .filter_map(|variant| {
            let url = variant.get("url").and_then(|v| v.as_str())?;
            let bitrate = variant.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0);
            Some((bitrate, url.to_string()))
        })
        .collect();

    ranked.sort_by_key(|(bitrate, _)| std::cmp::Reverse(*bitrate));
    dedup_urls(None, ranked.into_iter().map(|(_, url)| url))
}

/// Generate an authentication token for Twitter's syndication API.
///
/// Computes `((id / 1e15) * π)` formatted in radix 36 with `0` and `.` stripped.
pub(super) fn syndication_token(id: u64) -> String {
    let val = (id as f64 / 1e15) * std::f64::consts::PI;
    f64_to_radix_string(val, 36).replace(['.', '0'], "")
}

/// Format a finite `f64` in `radix` using IEEE-754 shortest-representation
/// rounding rules: fraction digits stop once they fall below the input's
/// precision, with round-half-to-even on the last digit.
fn f64_to_radix_string(value: f64, radix: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

    if value == 0.0 {
        return "0".to_string();
    }
    let radix_f = f64::from(radix);
    let negative = value < 0.0;
    let value = value.abs();

    let mut integer = value.floor();
    let mut fraction = value - integer;
    // Half the gap to the next representable double, at least the smallest one.
    let mut delta = (0.5 * (next_double(value) - value)).max(f64::from_bits(1));

    let mut fraction_digits = Vec::new();
    if fraction >= delta {
        loop {
            fraction *= radix_f;
            delta *= radix_f;
            let digit = fraction as u32;
            fraction_digits.push(digit);
            fraction -= f64::from(digit);
            if (fraction > 0.5 || (fraction == 0.5 && digit & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, carrying through trailing radix-1 digits.
                loop {
                    match fraction_digits.pop() {
                        None => {
                            integer += 1.0;
                            break;
                        }
                        Some(last) if last + 1 < radix => {
                            fraction_digits.push(last + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }

    // Digits below the double's precision are written as zeros.
    let mut integer_digits = Vec::new();
    while double_exponent(integer / radix_f) > 0 {
        integer /= radix_f;
        integer_digits.push(0);
    }
    loop {
        let remainder = integer % radix_f;
        integer_digits.push(remainder as u32);
        integer = (integer - remainder) / radix_f;
        if integer <= 0.0 {
            break;
        }
    }

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.extend(
        integer_digits
            .iter()
            .rev()
            .map(|&digit| DIGITS[digit as usize] as char),
    );
    if !fraction_digits.is_empty() {
        out.push('.');
        out.extend(
            fraction_digits
                .iter()
                .map(|&digit| DIGITS[digit as usize] as char),
        );
    }
    out
}

/// The next representable double above a finite, non-negative `value`.
fn next_double(value: f64) -> f64 {
    f64::from_bits(value.to_bits() + 1)
}

/// Unbiased exponent of the 53-bit significand, so values of 2^53 and above
/// are positive.
fn double_exponent(value: f64) -> i32 {
    const EXPONENT_BIAS: i32 = 0x3FF + 52;
    let biased = ((value.to_bits() >> 52) & 0x7FF) as i32;
    if biased == 0 {
        1 - EXPONENT_BIAS
    } else {
        biased - EXPONENT_BIAS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Known tweet ID to syndication token test vectors.
    const WIDGET_TOKENS: [(u64, &str); 16] = [
        (0, ""),
        (1, "bhi2ay3f28n"),
        (20, "6dq1a2xwd93"),
        (34567, "8icy3ydbsbv"),
        (1000000000, "59yka5rnu5w"),
        (20000000000, "2xj79n7d8rc"),
        (999999999999999, "353i5ab8p54"),
        (1000000000000000, "353i5ab8p5f"),
        (9007199254740993, "saoujnx4as"),
        (463440424141459456, "14fxvks611f"),
        (1234567890123456789, "2zqic77uqyk"),
        (1585341984679469056, "3uchycv2wqc"),
        (1790000000000000000, "4c7g8auqyik"),
        (1850000000000000001, "4hfy2jnxph"),
        (1980000000000000123, "4sscq2r6afb"),
        (u64::MAX, "18ps5lqos4lc"),
    ];

    #[test]
    fn syndication_token_equals_the_embed_widget_token() {
        for (id, token) in WIDGET_TOKENS {
            assert_eq!(syndication_token(id), token, "tweet {id}");
        }
    }

    #[test]
    fn empty_payload_is_rejected_instead_of_returning_placeholder_tweet() {
        assert!(matches!(
            parse_tweet(&json!({})),
            Err(ParserError::Parse(_))
        ));
        assert!(matches!(
            parse_tweet(&json!({"__typename": "TweetTombstone"})),
            Err(ParserError::ContentNotFound(_))
        ));
    }

    #[test]
    fn syndication_cleans_media_tco_and_expands_urls() {
        let payload = json!({
            "__typename": "Tweet",
            "id_str": "42",
            "text": "Read https://t.co/link1 here https://t.co/media1",
            "created_at": "2025-03-24T14:00:00.000Z",
            "user": { "name": "Alice", "screen_name": "alice" },
            "entities": {
                "media": [{ "url": "https://t.co/media1" }],
                "urls": [{ "url": "https://t.co/link1", "expanded_url": "https://example.com/post" }]
            }
        });
        let tweet = parse_tweet(&payload).expect("valid syndication tweet");
        assert_eq!(tweet.text, "Read https://example.com/post here");
        assert_eq!(tweet.timestamp, Some(1_742_824_800));
        assert_eq!(tweet.url.as_deref(), Some("https://x.com/alice/status/42"));
    }
}
