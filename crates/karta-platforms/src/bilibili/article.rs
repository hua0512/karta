//! Bilibili article request flow and result construction.

use std::sync::LazyLock;

use karta_core::data::{Author, Content, ImageContent, ParseResult};
use karta_core::error::{ParserError, Result};
use karta_core::{Platform, deadline, extract, http};
use serde_json::Value;

use super::BilibiliParser;
use super::api::ArticleStats;
use super::format::format_article_stats;

const API_ARTICLE_VIEW: &str = "https://api.bilibili.com/x/article/view";

static OPUS_URL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"bilibili\.com(?:/zh-Hans)?/opus/([0-9]+)").expect("valid opus url regex")
});

impl BilibiliParser {
    /// Parse article (CV)
    ///
    /// Tries the opus body first: it keeps the article's text and images
    /// interleaved as written, while the article API returns them as a
    /// summary plus a flat image list. Scraping `__INITIAL_STATE__` from the
    /// page is the last resort.
    pub(super) async fn fetch_article(&self, cv_id: &str) -> Result<ParseResult> {
        let article_url = format!("https://www.bilibili.com/read/cv{cv_id}");

        let redirect = deadline::stage(4, self.resolve_redirect(&article_url)).await;
        let opus_id = redirect.as_deref().ok().and_then(opus_id_from_url);
        if let Some(opus_id) = opus_id
            && let Some(result) = self.try_article_opus(3, &article_url, opus_id).await
        {
            return Ok(result);
        }

        let api_error = match deadline::stage(2, self.fetch_article_data(cv_id)).await {
            Ok(data) => {
                if let Some(dyn_id) = article_dyn_id(&data)
                    && opus_id != Some(dyn_id.as_str())
                    && let Some(result) = self.try_article_opus(2, &article_url, &dyn_id).await
                {
                    return Ok(result);
                }
                return Ok(build_article_result(&data, cv_id));
            }
            Err(e) => e,
        };
        tracing::warn!(cv_id, error = %api_error, "Article API failed; trying the page");

        match self.fetch_article_page(&article_url).await {
            Ok(read_info) => Ok(build_article_result(&read_info, cv_id)),
            Err(e) => {
                tracing::warn!(cv_id, error = %e, "Article page failed");
                // Says more than the page does: deleted, too many requests, …
                Err(api_error)
            }
        }
    }

    /// The `readInfo` embedded in the article's page. Bilibili often sends the
    /// page without it.
    async fn fetch_article_page(&self, article_url: &str) -> Result<Value> {
        let response = self
            .downloader
            .client()
            .get(article_url)
            .headers(self.get_headers().await)
            .send()
            .await?;
        let html = http::checked_text(response).await?;
        extract_initial_state_read_info(&html)
            .ok_or_else(|| ParserError::ContentNotFound("Article page has no data".to_string()))
    }

    /// The opus behind an article under the article's own link, or `None` to
    /// go on with the other sources (see [`deadline::stage`] for `stages_left`).
    async fn try_article_opus(
        &self,
        stages_left: u32,
        article_url: &str,
        opus_id: &str,
    ) -> Option<ParseResult> {
        match deadline::stage(stages_left, self.fetch_opus(opus_id)).await {
            Ok(result) => Some(result.with_url(article_url)),
            Err(e) => {
                tracing::warn!(
                    article_url,
                    opus_id,
                    error = %e,
                    "Opus detail failed for an article; falling back"
                );
                None
            }
        }
    }

    async fn fetch_article_data(&self, cv_id: &str) -> Result<Value> {
        self.get_api(API_ARTICLE_VIEW, &[("id", cv_id)])
            .await?
            .into_data("Article data")
    }
}

/// The opus id a 专栏 URL resolves to, when the article is opus-backed.
///
/// Bilibili folded 专栏 into 图文, so `/read/cv<id>` now redirects to
/// `/opus/<id>`; only that endpoint still returns the body in its original
/// text/image order.
fn opus_id_from_url(url: &str) -> Option<&str> {
    OPUS_URL_RE
        .captures(url)
        .and_then(|captures| captures.get(1))
        .map(|id| id.as_str())
}

/// Extract the dynamic/opus ID from `x/article/view` metadata when available.
fn article_dyn_id(data: &Value) -> Option<String> {
    data.get("dyn_id_str")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "0")
        .map(ToOwned::to_owned)
        .or_else(|| {
            data.get("dyn_id")
                .and_then(|v| v.as_i64())
                .filter(|&id| id > 0)
                .map(|id| id.to_string())
        })
}

/// Extract article `readInfo` JSON from an HTML page.
fn extract_initial_state_read_info(html: &str) -> Option<Value> {
    let mut state = extract::extract_json_value(html, "window.__INITIAL_STATE__")?;
    Some(state.get_mut("readInfo")?.take())
}

/// Build article result from JSON data.
fn build_article_result(data: &Value, cv_id: &str) -> ParseResult {
    let title = data
        .get("title")
        .and_then(|value| value.as_str())
        .unwrap_or("无标题");
    let summary = data
        .get("summary")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let author_name = data
        .pointer("/author/name")
        .and_then(|value| value.as_str())
        .unwrap_or("未知作者");
    let author_face = data
        .pointer("/author/face")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let author_mid = data
        .pointer("/author/mid")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    let timestamp = data
        .get("publish_time")
        .and_then(|value| value.as_i64())
        .filter(|&ts| ts > 0);

    let mut result = ParseResult::new(Platform::Bilibili)
        .with_title(title)
        .with_text(summary)
        .with_url(format!("https://www.bilibili.com/read/cv{}", cv_id))
        .with_author(
            Author::new(author_name)
                .with_uid(author_mid.to_string())
                .with_avatar(author_face)
                .with_url(format!("https://space.bilibili.com/{}", author_mid)),
        );
    // A missing or zero publish_time stays unknown rather than becoming 1970.
    if let Some(timestamp) = timestamp {
        result = result.with_timestamp(timestamp);
    }

    if let Some(stats) = data.get("stats") {
        let get = |key: &str| stats.get(key).and_then(|value| value.as_i64()).unwrap_or(0);
        let stat = ArticleStats {
            view: get("view"),
            favorite: get("favorite"),
            like: get("like"),
            reply: get("reply"),
            share: get("share"),
            coin: get("coin"),
        };
        result.add_extra("stats", format_article_stats(&stat));
    }

    if let Some(image_urls) = data.get("image_urls").and_then(|value| value.as_array()) {
        for image_url in image_urls.iter().take(9) {
            if let Some(url) = image_url.as_str() {
                result.add_content(Content::Image(ImageContent::new().with_url(url)));
            }
        }
    } else if let Some(banner_url) = data.get("banner_url").and_then(|value| value.as_str())
        && !banner_url.is_empty()
    {
        result.add_content(Content::Image(ImageContent::new().with_url(banner_url)));
    }

    result
}
