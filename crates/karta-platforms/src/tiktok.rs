use async_trait::async_trait;
use karta_core::Platform;
use karta_core::constants::MOBILE_USER_AGENT;
use karta_core::data::{Content, ParseResult};
use karta_core::deadline;
use karta_core::download::SharedDownloader;
use karta_core::error::{ParserError, Result};
use karta_core::extract;
use karta_core::http;
use karta_core::parser::{MatchResult, Parser, RegisteredPattern};
use wreq::header::{HeaderMap, SET_COOKIE};

#[cfg(feature = "ytdlp")]
use karta_core::data::{Author, DeferredDownload, VideoContent};
#[cfg(feature = "ytdlp")]
use karta_core::download::YtdlpDownloader;

mod patterns;
mod result;

use patterns::POST_URL_RE;
use result::{build_from_sigi_state, build_from_universal_data};

/// Markers anchoring the embedded-state `<script>` tags; the balanced-brace
/// scanner picks up the JSON object that follows the opening tag.
const SIGI_STATE_MARKER: &str = r#"<script id="SIGI_STATE""#;
const UNIVERSAL_DATA_MARKER: &str = r#"<script id="__UNIVERSAL_DATA_FOR_REHYDRATION__""#;

const REFERER: &str = "https://www.tiktok.com/";

/// Cookie the page sets for its media: the video URLs are signed for it
/// (`tk=tt_chain_token`) and answer 403 without it.
const MEDIA_COOKIE: &str = "tt_chain_token=";

/// TikTok parser
pub struct TikTokParser {
    downloader: SharedDownloader,
    patterns: Vec<RegisteredPattern>,
    #[cfg(feature = "ytdlp")]
    ytdlp: Option<YtdlpDownloader>,
}

impl TikTokParser {
    pub fn new(downloader: SharedDownloader) -> Self {
        Self {
            downloader,
            patterns: patterns::registered_patterns(),
            #[cfg(feature = "ytdlp")]
            ytdlp: None,
        }
    }

    /// Configure yt-dlp for TikTok downloads.
    #[cfg(feature = "ytdlp")]
    pub fn with_ytdlp(mut self, ytdlp: YtdlpDownloader) -> Self {
        self.ytdlp = Some(ytdlp);
        self
    }

    fn get_headers(&self) -> HeaderMap {
        http::headers_with_referer(MOBILE_USER_AGENT, REFERER)
    }

    async fn parse_short_url(&self, url: &str) -> Result<ParseResult> {
        let client = self.downloader.client();

        let final_url = http::resolve_redirect(client, url, self.get_headers())
            .await?
            .final_url;

        // Short links lead wherever their creator pointed them.
        let (_, [kind, id]) = POST_URL_RE
            .captures(&final_url)
            .ok_or_else(|| {
                ParserError::PatternNotMatched(
                    "TikTok short link does not lead to a TikTok post".to_string(),
                )
            })?
            .extract();
        match kind {
            "photo" => self.parse_page(id, &final_url).await,
            _ => self.parse_video(id, &final_url).await,
        }
    }

    async fn parse_video(&self, video_id: &str, url: &str) -> Result<ParseResult> {
        // Prefer yt-dlp when available.
        #[cfg(feature = "ytdlp")]
        if let Some(ytdlp) = &self.ytdlp {
            let attempt = async {
                if !ytdlp.is_available().await {
                    return Ok(None);
                }
                self.parse_with_ytdlp(ytdlp, url).await
            };
            match deadline::stage(2, attempt).await {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    video_id,
                    error = %e,
                    "TikTok yt-dlp extraction failed; falling back to HTML scraping"
                ),
            }
        }

        deadline::stage(1, self.parse_page(video_id, url)).await
    }

    /// Read the state embedded in the page of a video or photo post.
    async fn parse_page(&self, post_id: &str, url: &str) -> Result<ParseResult> {
        let client = self.downloader.client();
        let response = client.get(url).headers(self.get_headers()).send().await?;
        let media_headers = media_headers(response.headers());
        let html = http::checked_text(response).await?;

        // Surface a page without either state format instead of masking it
        // behind an empty placeholder result.
        let mut result = extract::extract_json_value(&html, SIGI_STATE_MARKER)
            .and_then(|data| build_from_sigi_state(&data, post_id, url))
            .or_else(|| {
                extract::extract_json_value(&html, UNIVERSAL_DATA_MARKER)
                    .and_then(|data| build_from_universal_data(&data, url))
            })
            .ok_or_else(|| {
                ParserError::ContentNotFound(format!(
                    "TikTok page carries no data for post {post_id}"
                ))
            })?;

        for content in &mut result.contents {
            if let Content::Video(video) = content {
                video.download_headers = media_headers.clone();
            }
        }
        Ok(result)
    }

    /// `None` for a photo post, which can have a `/video/` link, too: yt-dlp
    /// only finds its music.
    #[cfg(feature = "ytdlp")]
    async fn parse_with_ytdlp(
        &self,
        ytdlp: &YtdlpDownloader,
        url: &str,
    ) -> Result<Option<ParseResult>> {
        let info = ytdlp
            .extract_info(url)
            .await
            .map_err(|e| ParserError::Parse(format!("yt-dlp failed: {}", e)))?;
        if info.is_audio_only() {
            return Ok(None);
        }

        let mut author = Author::new(info.author_name());
        let mut video = VideoContent::new().with_deferred(DeferredDownload::new({
            let ytdlp = ytdlp.clone();
            let url = url.to_string();
            move || {
                let ytdlp = ytdlp.clone();
                let url = url.clone();
                async move { ytdlp.download_video(&url).await }
            }
        }));
        if let Some(thumb) = &info.thumbnail {
            // Some renderers use author.avatar; keep it optional.
            author = author.with_avatar(thumb);
            video = video.with_cover(thumb);
        }
        if let Some(duration) = info.duration_secs() {
            video = video.with_duration(duration);
        }

        let mut result = ParseResult::new(Platform::TikTok)
            .with_title(&info.title)
            .with_author(author)
            .with_url(url)
            .with_contents(vec![Content::Video(video)]);

        if let Some(ts) = info.timestamp {
            result = result.with_timestamp(ts);
        }

        Ok(Some(result))
    }

    async fn dispatch(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        let url = format!("https://{}", match_result.full_match);
        match match_result.pattern {
            "tiktok_short" | "tiktok_share" => self.parse_short_url(&url).await,
            "tiktok" => self.parse_video(match_result.require_group(1)?, &url).await,
            // yt-dlp does not support photo links.
            "tiktok_photo" => self.parse_page(match_result.require_group(1)?, &url).await,
            _ => Err(ParserError::PatternNotMatched(format!(
                "Unknown pattern: {}",
                match_result.pattern
            ))),
        }
    }
}

/// Download headers for the media of a page that set [`MEDIA_COOKIE`]. They
/// replace the platform defaults, so those are repeated here.
fn media_headers(page_headers: &HeaderMap) -> Option<Vec<(String, String)>> {
    let cookie = page_headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .find(|pair| pair.starts_with(MEDIA_COOKIE))?;
    Some(
        [
            ("user-agent", MOBILE_USER_AGENT),
            ("referer", REFERER),
            ("cookie", cookie),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .to_vec(),
    )
}

#[async_trait]
impl Parser for TikTokParser {
    fn platform(&self) -> Platform {
        Platform::TikTok
    }

    fn patterns(&self) -> &[RegisteredPattern] {
        &self.patterns
    }

    async fn parse(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        tracing::debug!(
            pattern = match_result.pattern,
            matched = match_result.full_match,
            "TikTok: parsing"
        );
        self.dispatch(match_result).await
    }
}
