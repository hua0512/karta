use async_trait::async_trait;
use serde::Deserialize;
use wreq::header::HeaderMap;

use karta_core::Platform;
use karta_core::constants::DEFAULT_USER_AGENT;
#[cfg(feature = "ytdlp")]
use karta_core::data::{AudioContent, DeferredDownload, VideoContent};
use karta_core::data::{Author, Content, ImageContent, ParseResult};
use karta_core::deadline;
use karta_core::download::SharedDownloader;
#[cfg(feature = "ytdlp")]
use karta_core::download::{YtdlpDownloader, YtdlpVideoInfo};
use karta_core::error::{ParserError, Result};
use karta_core::http;
use karta_core::parser::{MatchResult, Parser, RegisteredPattern};
use karta_core::patterns;

/// Longest video description shown, in characters. Descriptions often end in
/// pages of links.
#[cfg(feature = "ytdlp")]
const MAX_DESCRIPTION_CHARS: usize = 500;

/// YouTube oEmbed response
#[derive(Debug, Deserialize)]
struct OEmbedResponse {
    title: Option<String>,
    author_name: Option<String>,
    author_url: Option<String>,
    thumbnail_url: Option<String>,
}

/// What a link asks for: `ym <url>` wants the sound only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Media {
    Video,
    Audio,
}

/// YouTube parser
pub struct YouTubeParser {
    downloader: SharedDownloader,
    cookie: Option<String>,
    patterns: Vec<RegisteredPattern>,
    #[cfg_attr(not(feature = "ytdlp"), allow(dead_code))]
    download_media: bool,
    #[cfg(feature = "ytdlp")]
    ytdlp: Option<YtdlpDownloader>,
}

impl YouTubeParser {
    pub fn new(downloader: SharedDownloader, cookie: Option<String>, download_media: bool) -> Self {
        // The registry picks the first matching pattern in list order. The
        // video patterns also match the URL inside "ym <url>", so the audio
        // pattern must come first.
        let patterns = patterns![
            "youtube_audio" => r"\bym\s+(?:https?://)?(?:(?:www|m|music)\.)?(?:youtube\.com/(?:watch\?(?:[^\s#]*?&)?v=|shorts/|live/)|youtu\.be/)([a-zA-Z0-9_-]{11})",
            "youtu_be"      => r"youtu\.be/([a-zA-Z0-9_-]{11})",
            "youtube_watch" => r"youtube\.com/watch\?(?:[^\s#]*?&)?v=([a-zA-Z0-9_-]{11})",
            "youtube_shorts" => r"youtube\.com/shorts/([a-zA-Z0-9_-]{11})",
            "youtube_live"  => r"youtube\.com/live/([a-zA-Z0-9_-]{11})",
        ];

        Self {
            downloader,
            cookie,
            patterns,
            download_media,
            #[cfg(feature = "ytdlp")]
            ytdlp: None,
        }
    }

    /// Configure yt-dlp for video downloads
    #[cfg(feature = "ytdlp")]
    pub fn with_ytdlp(mut self, ytdlp: YtdlpDownloader) -> Self {
        self.ytdlp = Some(ytdlp);
        self
    }

    fn get_headers(&self) -> HeaderMap {
        http::headers_with_referer_and_cookie(
            DEFAULT_USER_AGENT,
            "https://www.youtube.com/",
            self.cookie.as_deref(),
        )
    }

    async fn parse_media(&self, video_id: &str, media: Media) -> Result<ParseResult> {
        #[cfg(feature = "ytdlp")]
        if let Some(ytdlp) = &self.ytdlp
            && ytdlp.is_available().await
        {
            // oEmbed has no media, so only a video card can fall back to it.
            let stages_left = if media == Media::Video { 2 } else { 1 };
            let video_url = watch_url(video_id);
            let info = deadline::stage(stages_left, async {
                Ok(ytdlp.extract_info(&video_url).await?)
            })
            .await;
            match info {
                Ok(info) => return Ok(self.result_from_info(ytdlp, info, video_id, media)),
                Err(e) if media == Media::Audio => return Err(e),
                Err(e) => tracing::warn!(video_id, "yt-dlp failed, falling back to oEmbed: {e}"),
            }
        }

        if media == Media::Audio {
            return Err(ParserError::Parse(
                "YouTube audio needs yt-dlp, which is not available".to_string(),
            ));
        }
        deadline::stage(1, self.parse_with_oembed(video_id)).await
    }

    /// Build the reply from yt-dlp metadata. The media itself downloads after
    /// the card is sent.
    #[cfg(feature = "ytdlp")]
    fn result_from_info(
        &self,
        ytdlp: &YtdlpDownloader,
        info: YtdlpVideoInfo,
        video_id: &str,
        media: Media,
    ) -> ParseResult {
        let video_url = watch_url(video_id);
        let duration = info.duration_secs();
        let live = info.is_live();

        let mut author = Author::new(info.author_name());
        if let Some(url) = info.author_url() {
            author = author.with_url(url);
        }

        let mut result = ParseResult::new(Platform::YouTube)
            .with_title(&info.title)
            .with_author(author)
            .with_url(&video_url);
        if let Some(ts) = info.timestamp {
            result = result.with_timestamp(ts);
        }
        if media == Media::Video
            && let Some(text) = info.description.as_deref().and_then(clip_description)
        {
            result = result.with_text(text);
        }
        if let Some(duration) = duration {
            result.add_extra("时长", format!("{}:{:02}", duration / 60, duration % 60));
        }
        if live {
            result.add_extra("status", "直播中，暂不支持下载");
        }

        let thumbnails = thumbnail_candidates(video_id, info.thumbnail);
        // A running stream has no end: yt-dlp would record until it is killed.
        if !self.download_media || live {
            result.add_content(thumbnail_image(thumbnails));
            return result;
        }

        let ytdlp = ytdlp.clone();
        match media {
            Media::Video => {
                let mut video = VideoContent::new()
                    .with_cover_candidates(thumbnails)
                    .with_deferred(DeferredDownload::new(move || {
                        let (ytdlp, video_url) = (ytdlp.clone(), video_url.clone());
                        async move { ytdlp.download_video(&video_url).await }
                    }));
                video.duration = duration;
                result.add_content(Content::Video(video));
            }
            Media::Audio => {
                let mut audio =
                    AudioContent::new().with_deferred(DeferredDownload::new(move || {
                        let (ytdlp, video_url) = (ytdlp.clone(), video_url.clone());
                        async move { ytdlp.download_audio(&video_url).await }
                    }));
                audio.duration = duration;
                result.add_content(thumbnail_image(thumbnails));
                result.add_content(Content::Audio(audio));
            }
        }
        result
    }

    /// Parse using oEmbed API (basic info only)
    async fn parse_with_oembed(&self, video_id: &str) -> Result<ParseResult> {
        let video_url = watch_url(video_id);
        let response = self
            .downloader
            .client()
            .get(format!(
                "https://www.youtube.com/oembed?url={video_url}&format=json"
            ))
            .headers(self.get_headers())
            .send()
            .await?;
        let oembed: OEmbedResponse = http::checked_json(response).await?;
        // Streams that are gone still answer 200, with nothing but a player.
        let title = oembed
            .title
            .filter(|title| !title.is_empty())
            .ok_or_else(|| {
                ParserError::ContentNotFound("YouTube video is unavailable".to_string())
            })?;

        let mut author = Author::new(oembed.author_name.as_deref().unwrap_or("YouTube"));
        if let Some(author_url) = oembed.author_url {
            author = author.with_url(author_url);
        }

        Ok(ParseResult::new(Platform::YouTube)
            .with_title(title)
            .with_author(author)
            .with_url(video_url)
            .with_content(thumbnail_image(thumbnail_candidates(
                video_id,
                oembed.thumbnail_url,
            ))))
    }
}

fn watch_url(video_id: &str) -> String {
    format!("https://www.youtube.com/watch?v={video_id}")
}

/// Thumbnail URLs, best first. Many videos have no `maxresdefault`, but hardly
/// any lacks `hqdefault`.
fn thumbnail_candidates(video_id: &str, reported: Option<String>) -> Vec<String> {
    let hqdefault = format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg");
    let mut urls = Vec::with_capacity(3);
    if let Some(reported) = reported {
        if reported.contains("/hqdefault.") {
            urls.push(reported.replace("/hqdefault.", "/maxresdefault."));
        }
        urls.push(reported);
    }
    if !urls.contains(&hqdefault) {
        urls.push(hqdefault);
    }
    urls
}

fn thumbnail_image(candidates: Vec<String>) -> Content {
    Content::Image(ImageContent::new().with_url_candidates(candidates))
}

/// The start of a description, or `None` when it is blank.
#[cfg(feature = "ytdlp")]
fn clip_description(description: &str) -> Option<String> {
    let text = description.trim();
    match text.char_indices().nth(MAX_DESCRIPTION_CHARS) {
        Some((end, _)) => Some(format!("{}…", text[..end].trim_end())),
        None => (!text.is_empty()).then(|| text.to_string()),
    }
}

#[async_trait]
impl Parser for YouTubeParser {
    fn platform(&self) -> Platform {
        Platform::YouTube
    }

    fn patterns(&self) -> &[RegisteredPattern] {
        &self.patterns
    }

    async fn parse(&self, match_result: MatchResult<'_>) -> Result<ParseResult> {
        tracing::debug!(
            pattern = match_result.pattern,
            matched = match_result.full_match,
            "YouTube: parsing"
        );
        let video_id = match_result.require_group(1)?;
        let media = match match_result.pattern {
            "youtube_audio" => Media::Audio,
            _ => Media::Video,
        };
        self.parse_media(video_id, media).await
    }
}
