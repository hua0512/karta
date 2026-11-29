use serde::Deserialize;

use karta_core::error::{ParserError, Result};

use super::result::{
    MAX_QUOTE_DEPTH, Tweet, TweetAuthor, TweetMedia, TweetStats, deserialize_null_default,
    duration_millis_to_secs, is_bare_tco_link, non_empty, parse_twitter_timestamp, status_url,
};

#[derive(Debug, Deserialize)]
pub(super) struct VxMediaSize {
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct VxMediaElement {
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
    duration_millis: Option<u64>,
    #[serde(default, rename = "altText", alias = "alt_text")]
    alt_text: Option<String>,
    #[serde(default)]
    size: Option<VxMediaSize>,
}

#[derive(Debug, Deserialize)]
pub(super) struct VxTwitterResponse {
    #[serde(default, rename = "tweetID")]
    tweet_id: Option<String>,
    #[serde(default, rename = "tweetURL")]
    tweet_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    text: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    user_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    user_screen_name: String,
    #[serde(default)]
    user_profile_image_url: Option<String>,
    #[serde(default)]
    date_epoch: Option<i64>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    likes: Option<u64>,
    #[serde(default)]
    retweets: Option<u64>,
    #[serde(default)]
    replies: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    media_extended: Vec<VxMediaElement>,
    #[serde(default)]
    qrt: Option<Box<VxTwitterResponse>>,
    #[serde(default, rename = "qrtURL")]
    qrt_url: Option<String>,
    #[serde(default)]
    article: Option<serde_json::Value>,
}

pub(super) fn parse_response(data: VxTwitterResponse) -> Result<Tweet> {
    if data.user_name.trim().is_empty()
        && data.user_screen_name.trim().is_empty()
        && data.text.trim().is_empty()
        && data.media_extended.is_empty()
        && data.article.is_none()
        && data.qrt.is_none()
    {
        return Err(ParserError::Parse(
            "VxTwitter returned an empty tweet payload".to_string(),
        ));
    }
    Ok(data.into_tweet(0, None))
}

impl VxTwitterResponse {
    fn canonical_url(&self) -> Option<String> {
        non_empty(self.tweet_url.clone())
            .or_else(|| status_url(Some(&self.user_screen_name), self.tweet_id.as_deref()))
    }

    fn into_tweet(self, depth: u8, override_url: Option<String>) -> Tweet {
        let url = non_empty(override_url).or_else(|| self.canonical_url());
        let timestamp = self
            .date_epoch
            .or_else(|| self.date.as_deref().and_then(parse_twitter_timestamp));

        let mut title = None;
        let mut text = self.text;
        let mut media = Vec::with_capacity(self.media_extended.len());

        for item in self.media_extended {
            if item.url.trim().is_empty() {
                continue;
            }
            let width = item.size.as_ref().and_then(|s| s.width);
            let height = item.size.as_ref().and_then(|s| s.height);
            match item.media_type.as_str() {
                "image" | "photo" => {
                    media.push(TweetMedia::Photo {
                        url: item.url,
                        width,
                        height,
                        alt: item.alt_text,
                    });
                }
                "gif" | "animated_gif" => {
                    media.push(TweetMedia::Gif {
                        url: item.url,
                        thumbnail_url: item.thumbnail_url,
                    });
                }
                "video" => {
                    // Older BetterTwitFix versions classify native Twitter GIFs
                    // (`video.twimg.com/tweet_video/...`) as "video" with duration 0.
                    if item.url.contains("/tweet_video/") && item.duration_millis.unwrap_or(0) == 0
                    {
                        media.push(TweetMedia::Gif {
                            url: item.url,
                            thumbnail_url: item.thumbnail_url,
                        });
                    } else {
                        media.push(TweetMedia::Video {
                            url: item.url,
                            backup_urls: Vec::new(),
                            thumbnail_url: item.thumbnail_url,
                            duration_secs: item.duration_millis.and_then(duration_millis_to_secs),
                            width,
                            height,
                        });
                    }
                }
                _ => {}
            }
        }

        if let Some(article) = &self.article {
            apply_vx_article(article, &mut title, &mut text, &mut media);
        }

        let quote = if depth < MAX_QUOTE_DEPTH {
            self.qrt
                .map(|quote| Box::new(quote.into_tweet(depth + 1, self.qrt_url)))
        } else {
            None
        };

        Tweet {
            url,
            title,
            text,
            author: TweetAuthor {
                name: self.user_name,
                screen_name: non_empty(Some(self.user_screen_name)),
                avatar_url: self.user_profile_image_url,
                profile_url: None,
            },
            timestamp,
            stats: TweetStats {
                views: None,
                likes: self.likes,
                retweets: self.retweets,
                replies: self.replies,
                bookmarks: None,
            },
            media,
            poll: None,
            quote,
        }
    }
}

fn apply_vx_article(
    value: &serde_json::Value,
    title: &mut Option<String>,
    text: &mut String,
    media: &mut Vec<TweetMedia>,
) {
    *title = value
        .as_str()
        .map(ToOwned::to_owned)
        .or_else(|| {
            value
                .get("title")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
        })
        .filter(|s| !s.trim().is_empty());

    if (text.trim().is_empty() || is_bare_tco_link(text))
        && let Some(preview) = value
            .get("full_text")
            .or_else(|| value.get("preview_text"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
    {
        *text = preview.to_string();
    }

    if media.is_empty()
        && let Some(image_url) = value
            .get("image")
            .or_else(|| value.get("cover_media_img_url"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
    {
        media.push(TweetMedia::Photo {
            url: image_url.to_string(),
            width: None,
            height: None,
            alt: None,
        });
    }
}
