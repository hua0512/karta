use async_trait::async_trait;
use wreq::StatusCode;
use wreq::header::{ACCEPT, HeaderMap, HeaderValue, USER_AGENT};

use karta_core::Platform;
use karta_core::constants::DEFAULT_USER_AGENT;
use karta_core::data::ParseResult;
use karta_core::download::SharedDownloader;
use karta_core::error::{ParserError, Result};
use karta_core::http;
use karta_core::parser::{MatchResult, Parser, RegisteredPattern};

mod fxtwitter;
mod patterns;
mod result;
mod syndication;
mod vxtwitter;

use fxtwitter::FxResponse;
use syndication::syndication_token;
use vxtwitter::VxTwitterResponse;

const FXTWITTER_API: &str = "https://api.fxtwitter.com/2/status";
const VXTWITTER_API: &str = "https://api.vxtwitter.com/i/status";
const SYNDICATION_API: &str = "https://cdn.syndication.twimg.com/tweet-result";
const FXTWITTER_USER_AGENT: &str = concat!("karta/", env!("CARGO_PKG_VERSION"));

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Twitter/X parser using FxTwitter API v2, falling back to VxTwitter and
/// Twitter's embed syndication API.
pub struct TwitterParser {
    downloader: SharedDownloader,
    patterns: Vec<RegisteredPattern>,
}

impl TwitterParser {
    pub fn new(downloader: SharedDownloader) -> Self {
        Self {
            downloader,
            patterns: patterns::registered_patterns(),
        }
    }

    async fn parse_tweet(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        let status_id = match_result.require_group(1)?;
        let fallback_url = format!("https://x.com/i/status/{status_id}");

        self.fetch_tweet(status_id)
            .await
            .map(|tweet| tweet.into_parse_result(Some(&fallback_url)))
    }

    async fn fetch_tweet(&self, status_id: &str) -> Result<result::Tweet> {
        // Try FxTwitter -> VxTwitter -> Syndication. Every backend is attempted
        // because a 404/error on one proxy may not hold on another. If all
        // three fail, preserve an authoritative ContentNotFound (preferring
        // X's own syndication tombstone, then FxTwitter's 404/401); otherwise
        // report the primary FxTwitter error.
        let fx_err = match self.fetch_via_fxtwitter(status_id).await {
            Ok(tweet) => return Ok(tweet),
            Err(err) => {
                tracing::debug!("fxtwitter failed ({err}), trying vxtwitter");
                err
            }
        };

        if let Ok(tweet) = self
            .fetch_via_vxtwitter(status_id)
            .await
            .inspect_err(|err| {
                tracing::debug!("vxtwitter failed ({err}), trying syndication API");
            })
        {
            return Ok(tweet);
        }

        match self.fetch_via_syndication(status_id).await {
            Ok(tweet) => Ok(tweet),
            Err(synd_err) => {
                tracing::debug!("syndication API also failed: {synd_err}");
                match synd_err {
                    ParserError::ContentNotFound(_) => Err(synd_err),
                    _ => Err(fx_err),
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Primary: FxTwitter API v2
    // -----------------------------------------------------------------------

    async fn fetch_via_fxtwitter(&self, status_id: &str) -> Result<result::Tweet> {
        let api_url = format!("{FXTWITTER_API}/{status_id}");
        let client = self.downloader.client();

        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(FXTWITTER_USER_AGENT));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        let response = client.get(&api_url).headers(headers).send().await?;
        match response.status() {
            StatusCode::NOT_FOUND => {
                return Err(ParserError::ContentNotFound("Tweet not found".to_string()));
            }
            StatusCode::UNAUTHORIZED => {
                return Err(ParserError::ContentNotFound(
                    "Tweet is private or unavailable".to_string(),
                ));
            }
            _ => http::check_status(&response)?,
        }

        let data: FxResponse = response
            .json()
            .await
            .map_err(|e| ParserError::Parse(format!("Failed to parse fxtwitter response: {e}")))?;

        fxtwitter::parse_response(data)
    }

    // -----------------------------------------------------------------------
    // Secondary: VxTwitter API
    // -----------------------------------------------------------------------

    async fn fetch_via_vxtwitter(&self, status_id: &str) -> Result<result::Tweet> {
        let api_url = format!("{VXTWITTER_API}/{status_id}");
        let client = self.downloader.client();

        let headers = http::headers_with_referer(DEFAULT_USER_AGENT, "https://x.com/");

        let response = client.get(&api_url).headers(headers).send().await?;
        http::check_status(&response)?;

        let data: VxTwitterResponse = response
            .json()
            .await
            .map_err(|e| ParserError::Parse(format!("Failed to parse vxtwitter response: {e}")))?;

        vxtwitter::parse_response(data)
    }

    // -----------------------------------------------------------------------
    // Fallback: Twitter embed syndication API
    // -----------------------------------------------------------------------

    async fn fetch_via_syndication(&self, status_id: &str) -> Result<result::Tweet> {
        let tweet_id: u64 = status_id
            .parse()
            .map_err(|_| ParserError::Parse("Invalid tweet ID".to_string()))?;
        let token = syndication_token(tweet_id);

        let api_url = format!("{SYNDICATION_API}?id={status_id}&token={token}&dnt=1");
        let client = self.downloader.client();

        let headers =
            http::headers_with_referer(DEFAULT_USER_AGENT, "https://platform.twitter.com/");

        let response = client.get(&api_url).headers(headers).send().await?;
        http::check_status(&response)?;

        let data: serde_json::Value = response.json().await.map_err(|e| {
            ParserError::Parse(format!("Failed to parse syndication response: {e}"))
        })?;

        syndication::parse_tweet(&data)
    }
}

#[async_trait]
impl Parser for TwitterParser {
    fn platform(&self) -> Platform {
        Platform::Twitter
    }

    fn patterns(&self) -> &[RegisteredPattern] {
        &self.patterns
    }

    async fn parse(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        tracing::debug!(
            pattern = match_result.pattern,
            matched = match_result.full_match,
            "Twitter: parsing"
        );
        self.parse_tweet(match_result).await
    }
}
