use async_trait::async_trait;
use wreq::header::HeaderMap;

use karta_core::Platform;
use karta_core::config::{BiliCdnMode, BiliVideoCodec, BiliVideoQuality, Config};
use karta_core::data::ParseResult;
use karta_core::download::SharedDownloader;
use karta_core::error::{ParserError, Result};
use karta_core::parser::{MatchResult, Parser, RegisteredPattern};
use karta_core::{deadline, http};

mod api;
mod article;
mod bangumi;
mod cdn;
pub mod credential;
mod dynamic;
mod favorites;
mod format;
mod live;
mod opus;
mod patterns;
mod stream;
mod video;
mod wbi;
use api::ApiResponse;
use credential::SharedBiliCredential;
pub use credential::{BiliCredential, CredentialManager, QrLoginState, RefreshOutcome};
use patterns::registered_patterns;
use stream::StreamOptions;
use wbi::WbiSigner;

/// Bilibili's anti-bot edge rejects browser user agents when their advertised
/// browser does not exactly match the connection fingerprint. API requests do
/// not need a browser identity, so use the OpenAI agent identifier.
const API_USER_AGENT: &str = "ChatGPT-User/1.0";
const REFERER: &str = "https://www.bilibili.com";

/// Bilibili parser
pub struct BilibiliParser {
    downloader: SharedDownloader,
    cookie: Option<String>,
    credential: Option<SharedBiliCredential>,
    patterns: Vec<RegisteredPattern>,
    video_quality: BiliVideoQuality,
    video_codecs: Vec<BiliVideoCodec>,
    cdn_mode: BiliCdnMode,
    smart_resolution: bool,
    live_record_seconds: u64,
    wbi_signer: WbiSigner,
}

impl BilibiliParser {
    /// Create a new Bilibili parser
    pub fn new(downloader: SharedDownloader, config: &Config) -> Self {
        Self {
            downloader,
            cookie: config
                .bili_cookie
                .as_deref()
                .map(credential::request_cookie),
            credential: None,
            patterns: registered_patterns(),
            video_quality: config.bili_video_quality,
            video_codecs: config.bili_video_codecs.clone(),
            cdn_mode: config.bili_cdn_mode,
            smart_resolution: config.bili_smart_resolution,
            live_record_seconds: config.bili_live_record_seconds,
            wbi_signer: WbiSigner::new(),
        }
    }

    /// Stream-selection knobs for this parser's configuration.
    ///
    /// The size budget is only applied when smart resolution is enabled and
    /// there is a size cap; otherwise selection picks by quality first and
    /// codec second, letting oversized videos fail against the cap.
    fn stream_options(&self) -> StreamOptions<'_> {
        let max_size = self.downloader.max_size();
        StreamOptions {
            cdn_mode: self.cdn_mode,
            size_budget: (self.smart_resolution && max_size > 0).then_some(max_size),
            ..StreamOptions::new(self.video_quality, &self.video_codecs)
        }
    }

    /// Attach the live credential store used by QR login and refresh.
    pub fn with_shared_credential(mut self, credential: SharedBiliCredential) -> Self {
        self.credential = Some(credential);
        self
    }

    async fn cookie_string(&self) -> Option<String> {
        if let Some(credential) = &self.credential
            && let Some(credential) = credential.read().await.as_ref()
        {
            return Some(credential.to_cookie_string());
        }
        self.cookie.clone()
    }

    /// Get default headers for Bilibili API requests
    async fn get_headers(&self) -> HeaderMap {
        let cookie = self.cookie_string().await;
        http::headers_with_referer_and_cookie(API_USER_AGENT, REFERER, cookie.as_deref())
    }

    /// GET an API endpoint that needs no WBI signature.
    async fn get_api(&self, url: &str, params: &[(&str, &str)]) -> Result<ApiResponse> {
        let response = self
            .downloader
            .client()
            .get(url)
            .headers(self.get_headers().await)
            .query(params)
            .send()
            .await?;
        http::checked_json(response).await
    }

    /// Where a short or outdated link redirects to.
    ///
    /// Sent without the login cookie: anyone can create a short link, and the
    /// redirect does not depend on who asks.
    async fn resolve_redirect(&self, url: &str) -> Result<String> {
        let headers = http::headers_with_referer(API_USER_AGENT, REFERER);
        let resolved = http::resolve_redirect(self.downloader.client(), url, headers).await?;
        Ok(resolved.final_url)
    }

    /// Fetch WBI signing keys when they are missing or older than [`wbi::KEY_TTL`].
    ///
    /// Requests still go out, unsigned, when this fails, so it may not use up
    /// the time they need.
    async fn ensure_wbi(&self) {
        if self.wbi_signer.needs_refresh()
            && let Err(e) = deadline::stage(3, async { Ok(self.refresh_wbi_keys().await) }).await
        {
            tracing::warn!(error = %e, "WBI key refresh failed; keeping current keys");
        }
    }

    /// Fetch fresh WBI signing keys from the nav API.
    ///
    /// nav returns the keys to anonymous visitors too (with code -101), and
    /// WBI endpoints check the signature either way, so no cookie is needed.
    /// On failure the previous keys, if any, stay in use. Returns whether the
    /// keys were updated.
    async fn refresh_wbi_keys(&self) -> bool {
        let json = async {
            let response = self
                .downloader
                .client()
                .get("https://api.bilibili.com/x/web-interface/nav")
                .headers(self.get_headers().await)
                .send()
                .await?;
            http::checked_json::<serde_json::Value>(response).await
        };
        let json = match json.await {
            Ok(json) => json,
            Err(e) => {
                tracing::warn!(error = %e, "WBI nav request failed; keeping current keys");
                return false;
            }
        };

        let img_url = json
            .pointer("/data/wbi_img/img_url")
            .and_then(|v| v.as_str());
        let sub_url = json
            .pointer("/data/wbi_img/sub_url")
            .and_then(|v| v.as_str());

        if let (Some(img), Some(sub)) = (img_url, sub_url) {
            self.wbi_signer.update_keys(img, sub);
            tracing::debug!("WBI signing keys updated");
            true
        } else {
            tracing::warn!(
                code = json.get("code").and_then(|v| v.as_i64()),
                "WBI nav response lacks wbi_img keys; keeping current keys"
            );
            false
        }
    }

    /// Sign query parameters with WBI if available, otherwise return original params.
    fn wbi_sign<'a>(&self, params: &[(&'a str, &'a str)]) -> Vec<(String, String)> {
        self.wbi_signer.sign_params(params).unwrap_or_else(|| {
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        })
    }

    /// GET the payload of a WBI-signed API endpoint; `what` names it in the
    /// error for a response without one.
    ///
    /// Keys can rotate between scheduled refreshes, so when Bilibili rejects
    /// the signature the keys are fetched again and the request is retried
    /// once.
    async fn get_wbi_signed<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        params: &[(&str, &str)],
        what: &str,
    ) -> Result<T> {
        let mut response = self.send_wbi_signed(url, params).await?;
        if wbi::is_signature_rejection(&response) && self.refresh_wbi_keys().await {
            tracing::debug!(url, "WBI signature rejected; retrying with fresh keys");
            response = self.send_wbi_signed(url, params).await?;
        }
        serde_json::from_value::<ApiResponse>(response)?.into_data(what)
    }

    async fn send_wbi_signed(
        &self,
        url: &str,
        params: &[(&str, &str)],
    ) -> Result<serde_json::Value> {
        let response = self
            .downloader
            .client()
            .get(url)
            .headers(self.get_headers().await)
            .query(&self.wbi_sign(params))
            .send()
            .await?;
        http::checked_json(response).await
    }

    /// Parse a match, following a short link to its page first.
    async fn dispatch(&self, matched: MatchResult<'_>) -> Result<ParseResult> {
        self.ensure_wbi().await;

        if !patterns::is_short_link(matched.pattern) {
            return self.fetch(&matched).await;
        }

        let host = match matched.pattern {
            "bili2233" => "bili2233.cn",
            _ => "b23.tv",
        };
        let short_url = format!("https://{host}/{}", matched.require_group(1)?);
        let target = self.resolve_redirect(&short_url).await?;
        let matched = self
            .patterns
            .iter()
            .filter(|pattern| !patterns::is_short_link(pattern.name))
            .find_map(|pattern| pattern.find(&target, patterns::DOMAINS))
            .ok_or_else(|| {
                // The query can carry the sharer's session ids.
                let page = target.split(['?', '#']).next().unwrap_or_default();
                ParserError::PatternNotMatched(format!("Could not parse redirected URL: {page}"))
            })?;
        self.fetch(&matched).await
    }

    /// Fetch what a match other than a short link points to.
    async fn fetch(&self, matched: &MatchResult<'_>) -> Result<ParseResult> {
        let id = matched.require_group(1)?;
        // Too large for a u32 means out of range, which is reported as such.
        let page = matched
            .group(2)
            .map_or(1, |page| page.parse().unwrap_or(u32::MAX));

        match matched.pattern {
            "bv" | "bv_page" | "bv_space" => self.fetch_video_info(id, None, page).await,
            "av" | "av_page" | "av_space" => self.fetch_video_info("", Some(id), page).await,
            "bm" => self.parse_audio(id, page).await,
            "dynamic" | "dynamic_page" | "space_dynamic" => self.fetch_dynamic(id).await,
            "opus" => self.fetch_opus_link(id).await,
            "live" => self.fetch_live(id).await,
            "article" => self.fetch_article(id).await,
            "favorites" => self.fetch_favorites(id).await,
            "bangumi" => self.fetch_bangumi(id).await,
            other => Err(ParserError::PatternNotMatched(format!(
                "Unknown pattern: {other}"
            ))),
        }
    }
}

#[async_trait]
impl Parser for BilibiliParser {
    fn platform(&self) -> Platform {
        Platform::Bilibili
    }

    fn patterns(&self) -> &[RegisteredPattern] {
        &self.patterns
    }

    fn domains(&self) -> &'static [&'static str] {
        patterns::DOMAINS
    }

    async fn parse(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        tracing::debug!(
            pattern = match_result.pattern,
            matched = match_result.full_match,
            "Bilibili: parsing"
        );
        self.dispatch(match_result).await
    }
}
