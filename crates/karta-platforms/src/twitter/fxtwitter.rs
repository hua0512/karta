use std::collections::HashSet;

use serde::Deserialize;

use karta_core::error::{ParserError, Result};

use super::result::{
    MAX_QUOTE_DEPTH, Tweet, TweetAuthor, TweetMedia, TweetPoll, TweetPollChoice, TweetStats,
    dedup_urls, deserialize_null_default, is_bare_tco_link, non_empty, parse_twitter_timestamp,
    status_url,
};

#[derive(Debug, Deserialize)]
pub(super) struct FxResponse {
    #[serde(default)]
    pub(super) code: Option<u16>,
    #[serde(default)]
    pub(super) message: Option<String>,
    #[serde(default, alias = "tweet")]
    pub(super) status: Option<FxTweet>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FxTweet {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    text: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    author: FxAuthor,
    #[serde(default)]
    created_timestamp: Option<i64>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    views: Option<u64>,
    #[serde(default)]
    likes: Option<u64>,
    #[serde(default, alias = "retweets")]
    reposts: Option<u64>,
    #[serde(default)]
    replies: Option<u64>,
    #[serde(default)]
    bookmarks: Option<u64>,
    #[serde(default)]
    media: Option<FxMediaContainer>,
    #[serde(default)]
    article: Option<FxArticle>,
    #[serde(default)]
    poll: Option<FxPoll>,
    /// Kept as raw JSON because FxTwitter v2 returns either a nested tweet or
    /// a tombstone placeholder (`{"type": "tombstone", ...}`).
    #[serde(default)]
    quote: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct FxAuthor {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default)]
    screen_name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FxMediaContainer {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    all: Vec<FxMediaItem>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    photos: Vec<FxMediaItem>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    videos: Vec<FxMediaItem>,
}

#[derive(Debug, Deserialize)]
struct FxMediaItem {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    media_type: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    url: String,
    #[serde(default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default, rename = "altText", alias = "alt_text")]
    alt_text: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    formats: Vec<FxVideoFormat>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    variants: Vec<FxVideoVariant>,
}

#[derive(Debug, Deserialize)]
struct FxVideoFormat {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    url: String,
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    bitrate: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FxVideoVariant {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    url: String,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    bitrate: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FxArticle {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    preview_text: Option<String>,
    #[serde(default)]
    cover_media_img_url: Option<String>,
    #[serde(default)]
    cover_media: Option<FxArticleMedia>,
    #[serde(default)]
    content: Option<FxArticleContent>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    media_entities: Vec<FxArticleMedia>,
}

#[derive(Debug, Deserialize)]
struct FxArticleMedia {
    #[serde(default)]
    media_info: Option<FxArticleMediaInfo>,
}

#[derive(Debug, Deserialize)]
struct FxArticleMediaInfo {
    #[serde(default)]
    original_img_url: Option<String>,
    #[serde(default)]
    original_img_width: Option<u32>,
    #[serde(default)]
    original_img_height: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct FxArticleContent {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    blocks: Vec<FxArticleBlock>,
}

#[derive(Debug, Deserialize)]
struct FxArticleBlock {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    text: String,
}

#[derive(Debug, Deserialize)]
struct FxPoll {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    choices: Vec<FxPollChoice>,
    #[serde(default)]
    total_votes: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FxPollChoice {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    label: String,
    #[serde(default)]
    count: Option<u64>,
    #[serde(default)]
    percentage: Option<f64>,
}

pub(super) fn parse_response(resp: FxResponse) -> Result<Tweet> {
    if let Some(tweet) = resp.status {
        return Ok(tweet.into_tweet(0));
    }

    let detail = resp
        .message
        .unwrap_or_else(|| "FxTwitter returned no tweet".to_string());
    match resp.code {
        Some(404 | 401) => Err(ParserError::ContentNotFound(detail)),
        _ => Err(ParserError::Parse(format!(
            "FxTwitter error (code {:?}): {detail}",
            resp.code
        ))),
    }
}

impl FxTweet {
    fn into_tweet(self, depth: u8) -> Tweet {
        let url = non_empty(self.url)
            .or_else(|| status_url(self.author.screen_name.as_deref(), self.id.as_deref()));

        let timestamp = self
            .created_timestamp
            .or_else(|| self.created_at.as_deref().and_then(parse_twitter_timestamp));

        let mut media = extract_media(self.media);
        let mut title = None;
        let mut text = self.text;

        if let Some(article) = self.article {
            apply_article(article, &mut title, &mut text, &mut media);
        }

        let poll = self.poll.and_then(|p| {
            let choices: Vec<TweetPollChoice> = p
                .choices
                .into_iter()
                .filter(|c| !c.label.trim().is_empty())
                .map(|c| TweetPollChoice {
                    label: c.label,
                    percentage: c.percentage,
                    count: c.count,
                })
                .collect();
            (!choices.is_empty()).then_some(TweetPoll {
                choices,
                total_votes: p.total_votes,
            })
        });

        let quote = if depth < MAX_QUOTE_DEPTH {
            self.quote.and_then(|raw| parse_quote(raw, depth + 1))
        } else {
            None
        };

        Tweet {
            url,
            title,
            text,
            author: TweetAuthor {
                name: self.author.name,
                screen_name: self.author.screen_name,
                avatar_url: self.author.avatar_url,
                profile_url: self.author.url,
            },
            timestamp,
            stats: TweetStats {
                views: self.views,
                likes: self.likes,
                retweets: self.reposts,
                replies: self.replies,
                bookmarks: self.bookmarks,
            },
            media,
            poll,
            quote: quote.map(Box::new),
        }
    }
}

fn parse_quote(raw: serde_json::Value, depth: u8) -> Option<Tweet> {
    if raw.is_null() {
        return None;
    }
    if raw.get("type").and_then(|v| v.as_str()) == Some("tombstone") {
        return None;
    }
    match serde_json::from_value::<FxTweet>(raw) {
        Ok(tweet) => Some(tweet.into_tweet(depth)),
        Err(err) => {
            tracing::debug!("Ignoring unparseable FxTwitter quote payload: {err}");
            None
        }
    }
}

fn extract_media(container: Option<FxMediaContainer>) -> Vec<TweetMedia> {
    let Some(container) = container else {
        return Vec::new();
    };
    let items = if !container.all.is_empty() {
        container.all
    } else {
        container
            .photos
            .into_iter()
            .chain(container.videos)
            .collect()
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.media_type.as_str() {
            "photo" | "image" => {
                if !item.url.trim().is_empty() {
                    out.push(TweetMedia::Photo {
                        url: item.url,
                        width: item.width,
                        height: item.height,
                        alt: item.alt_text,
                    });
                }
            }
            "gif" | "animated_gif" => {
                if !item.url.trim().is_empty() {
                    out.push(TweetMedia::Gif {
                        url: item.url,
                        thumbnail_url: item.thumbnail_url,
                    });
                }
            }
            "video" => {
                let candidates = collect_video_candidates(&item);
                let mut iter = candidates.into_iter();
                if let Some(primary) = iter.next() {
                    let duration_secs = item
                        .duration
                        .filter(|&d| d > 0.0)
                        .map(|d| d.round().max(1.0) as u64);
                    out.push(TweetMedia::Video {
                        url: primary,
                        backup_urls: iter.collect(),
                        thumbnail_url: item.thumbnail_url,
                        duration_secs,
                        width: item.width,
                        height: item.height,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn collect_video_candidates(item: &FxMediaItem) -> Vec<String> {
    let mut ranked: Vec<(u64, String)> = Vec::new();

    for fmt in &item.formats {
        if fmt.container.as_deref() == Some("mp4") && !fmt.url.trim().is_empty() {
            ranked.push((fmt.bitrate.unwrap_or(0), fmt.url.clone()));
        }
    }
    for var in &item.variants {
        if var.content_type.as_deref() == Some("video/mp4") && !var.url.trim().is_empty() {
            ranked.push((var.bitrate.unwrap_or(0), var.url.clone()));
        }
    }

    ranked.sort_by_key(|(bitrate, _)| std::cmp::Reverse(*bitrate));
    dedup_urls(
        non_empty(Some(item.url.clone())),
        ranked.into_iter().map(|(_, url)| url),
    )
}

fn apply_article(
    article: FxArticle,
    title: &mut Option<String>,
    text: &mut String,
    media: &mut Vec<TweetMedia>,
) {
    *title = non_empty(article.title);

    let article_body = article
        .content
        .map(|content| {
            content
                .blocks
                .into_iter()
                .map(|b| b.text.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .filter(|s| !s.is_empty())
        .or_else(|| non_empty(article.preview_text));

    if let Some(body) = article_body
        && (text.trim().is_empty() || is_bare_tco_link(text))
    {
        *text = body;
    }

    let mut seen_urls: HashSet<String> = media
        .iter()
        .filter_map(|m| match m {
            TweetMedia::Photo { url, .. } => Some(url.clone()),
            _ => None,
        })
        .collect();

    let cover = article
        .cover_media
        .and_then(|m| m.media_info)
        .and_then(|info| {
            let url = non_empty(info.original_img_url)?;
            Some((url, info.original_img_width, info.original_img_height))
        })
        .or_else(|| non_empty(article.cover_media_img_url).map(|url| (url, None, None)));

    if let Some((url, width, height)) = cover
        && seen_urls.insert(url.clone())
    {
        media.insert(
            0,
            TweetMedia::Photo {
                url,
                width,
                height,
                alt: None,
            },
        );
    }

    for entity in article.media_entities {
        let Some(info) = entity.media_info else {
            continue;
        };
        if let Some(url) = non_empty(info.original_img_url)
            && seen_urls.insert(url.clone())
        {
            media.push(TweetMedia::Photo {
                url,
                width: info.original_img_width,
                height: info.original_img_height,
                alt: None,
            });
        }
    }
}
