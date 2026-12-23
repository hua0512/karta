use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use uuid::Uuid;
use wreq::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, ORIGIN};

use karta_core::Platform;
use karta_core::constants::DEFAULT_USER_AGENT;
use karta_core::data::ParseResult;
use karta_core::download::SharedDownloader;
use karta_core::error::{ParserError, Result};
use karta_core::http;
use karta_core::parser::{MatchResult, Parser, RegisteredPattern};

mod api;
mod id;
mod patterns;
mod result;

use api::{ArticleResponse, FidResponse, WeiboResponse};

/// Weibo parser
pub struct WeiboParser {
    downloader: SharedDownloader,
    patterns: Vec<RegisteredPattern>,
}

impl WeiboParser {
    pub fn new(downloader: SharedDownloader) -> Self {
        Self {
            downloader,
            patterns: patterns::registered_patterns(),
        }
    }

    fn get_headers(&self, weibo_id: &str) -> HeaderMap {
        let referer = format!("https://m.weibo.cn/detail/{weibo_id}");
        let mut headers = http::headers_with_dynamic_referer(DEFAULT_USER_AGENT, &referer);
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(ORIGIN, HeaderValue::from_static("https://m.weibo.cn"));
        headers.insert(
            "x-requested-with",
            HeaderValue::from_static("XMLHttpRequest"),
        );
        headers.insert("mweibo-pwa", HeaderValue::from_static("1"));
        headers
    }

    async fn parse_weibo_id(&self, weibo_id: &str) -> Result<ParseResult> {
        let client = self.downloader.client();

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        let url = format!("https://m.weibo.cn/statuses/show?id={}&_={}", weibo_id, ts);

        let response = client
            .get(&url)
            .headers(self.get_headers(weibo_id))
            .send()
            .await?;

        if response.status() == 403 || response.status() == 418 {
            return Err(ParserError::Api {
                code: response.status().as_u16() as i64,
                message: "被风控拦截".to_string(),
            });
        }

        let json: WeiboResponse = http::checked_json(response).await?;

        let data = json.data.ok_or_else(|| {
            // Says why: deleted, hidden by its author, …
            let reason = json
                .msg
                .unwrap_or_else(|| "Weibo data not found".to_string());
            ParserError::ContentNotFound(reason)
        })?;

        Ok(result::build_status_result(&data).with_url(result::status_url(weibo_id)))
    }

    /// Where a `mapp.api.weibo.cn` share link redirects to.
    async fn resolve_share_link(&self, full_match: &str) -> Result<String> {
        let resolved = http::resolve_redirect(
            self.downloader.client(),
            &format!("https://{full_match}"),
            http::headers_with_referer(DEFAULT_USER_AGENT, "https://m.weibo.cn/"),
        )
        .await?;
        Ok(resolved.final_url)
    }

    async fn dispatch(&self, matched: MatchResult<'_>) -> Result<ParseResult> {
        if matched.pattern != patterns::SHARE_LINK {
            return self.fetch(&matched).await;
        }

        let target = self.resolve_share_link(matched.full_match).await?;
        let matched = self
            .patterns
            .iter()
            .filter(|pattern| pattern.name != patterns::SHARE_LINK)
            .find_map(|pattern| pattern.find(&target, &[]))
            .ok_or_else(|| {
                let page = target.split(['?', '#']).next().unwrap_or_default();
                ParserError::PatternNotMatched(format!("Could not extract weibo ID from: {page}"))
            })?;
        self.fetch(&matched).await
    }

    /// Fetch what a match other than a share link points to.
    async fn fetch(&self, matched: &MatchResult<'_>) -> Result<ParseResult> {
        let id = matched.require_group(1)?;
        match matched.pattern {
            "weibo_tv" => {
                let weibo_id = id::mid_to_id(id)
                    .ok_or_else(|| ParserError::Parse(format!("Invalid weibo mid: {id}")))?;
                self.parse_weibo_id(&weibo_id).await
            }
            "video_weibo" => self.parse_fid(id).await,
            "article_ttarticle" | "article_id" | "article_card" => self.parse_article(id).await,
            _ => self.parse_weibo_id(id).await,
        }
    }

    /// Parse FID video (video.weibo.com)
    async fn parse_fid(&self, fid: &str) -> Result<ParseResult> {
        let client = self.downloader.client();

        let url = format!(
            "https://h5.video.weibo.com/api/component?page=/show/{}",
            fid
        );

        let referer = format!("https://h5.video.weibo.com/show/{fid}");
        let mut headers = http::headers_with_dynamic_referer(DEFAULT_USER_AGENT, &referer);
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );

        let post_body = format!(r#"data={{"Component_Play_Playinfo":{{"oid":"{}"}}}}"#, fid);

        let response = client
            .post(&url)
            .headers(headers)
            .body(post_body)
            .send()
            .await?;
        let response: FidResponse = http::checked_json(response).await?;

        let data = response
            .data
            .ok_or_else(|| ParserError::ContentNotFound("FID data not found".to_string()))?;

        let result = result::build_fid_result(&data)?;
        Ok(result.with_url(format!("https://video.weibo.com/show?fid={fid}")))
    }

    /// Parse article
    async fn parse_article(&self, article_id: &str) -> Result<ParseResult> {
        let client = self.downloader.client();

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        let url = "https://card.weibo.com/article/m/aj/detail";
        let rid = Uuid::new_v4().to_string();
        let ts = ts.to_string();
        let params = [
            ("_rid", rid.as_str()),
            ("id", article_id),
            ("_t", ts.as_str()),
        ];

        let headers = http::headers_with_referer(DEFAULT_USER_AGENT, "https://card.weibo.com/");

        let response = client
            .get(url)
            .headers(headers)
            .query(&params)
            .send()
            .await?;
        let response: ArticleResponse = http::checked_json(response).await?;

        if response.msg.as_deref() != Some("success") {
            return Err(ParserError::Api {
                code: -1,
                message: response
                    .msg
                    .unwrap_or_else(|| "Article request failed".to_string()),
            });
        }

        let data = response
            .data
            .ok_or_else(|| ParserError::ContentNotFound("Article data not found".to_string()))?;

        Ok(result::build_article_result(&data, article_id))
    }
}

#[async_trait]
impl Parser for WeiboParser {
    fn platform(&self) -> Platform {
        Platform::Weibo
    }

    fn patterns(&self) -> &[RegisteredPattern] {
        &self.patterns
    }

    async fn parse(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        tracing::debug!(
            pattern = match_result.pattern,
            matched = match_result.full_match,
            "Weibo: parsing"
        );
        self.dispatch(match_result).await
    }
}
