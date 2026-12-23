//! Turns a [`VideoContent`] into message segments.
//!
//! The decision tree (local file / deferred / merge streams / decrypt / BGM
//! merge / plain download / cover fallback) is shared by every renderer.

use std::path::PathBuf;

use crate::constants::Platform;
use crate::data::{DeferredDownload, VideoContent};
use crate::download::SharedDownloader;
use crate::error::DownloadError;
use crate::http;
use crate::message::MessageSegment;

/// Shown when a video could not be fetched for a reason users can't act on.
const VIDEO_FAILED: &str = "视频下载失败，已跳过发送。";

/// The download strategy chosen for a [`VideoContent`], decided before any I/O.
///
/// URL fields are ranked candidate lists for the same media: the primary URL
/// followed by any backups the parser collected (e.g. a Bilibili CDN and its
/// mirrors). The downloader walks them in order until one succeeds.
#[derive(Debug)]
enum VideoAction {
    /// Use the already-downloaded local file.
    LocalFile(PathBuf),
    /// The parser supplied its own download.
    Deferred(DeferredDownload),
    /// DASH streams: download video + audio and merge.
    Merge {
        video_urls: Vec<String>,
        audio_urls: Vec<String>,
    },
    /// Encrypted single stream: download and decrypt.
    Decrypt { urls: Vec<String>, key: String },
    /// Single stream with a separate BGM track: merge, falling back to a
    /// plain download of the video stream.
    DownloadWithBgm { urls: Vec<String>, bgm_url: String },
    /// Plain single-stream download.
    Download { urls: Vec<String> },
    /// No downloadable stream: show the cover if present.
    CoverOnly,
}

/// Whether a video that could not be sent is replaced by its cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoverFallback {
    /// Send the cover image. Used by the text renderer, where nothing else
    /// shows it.
    Send,
    /// Leave the cover out: the card already displays it.
    Skip,
}

/// Whether there is anything to download or send for `video`.
pub(crate) fn has_stream(video: &VideoContent) -> bool {
    !matches!(plan_video_action(video), VideoAction::CoverOnly)
}

/// Pick the download strategy for a video.
fn plan_video_action(video: &VideoContent) -> VideoAction {
    if let Some(path) = &video.path {
        return VideoAction::LocalFile(path.clone());
    }
    if let Some(deferred) = &video.deferred {
        return VideoAction::Deferred(deferred.clone());
    }

    // Separate DASH streams take precedence over a combined URL.
    if video.video_url.is_some() && video.audio_url.is_some() {
        return VideoAction::Merge {
            video_urls: video.video_url_candidates(),
            audio_urls: video.audio_url_candidates(),
        };
    }

    if video.url.is_some() {
        if let Some(key) = &video.decryption_key {
            return VideoAction::Decrypt {
                urls: video.url_candidates(),
                key: key.clone(),
            };
        }
        // audio_url without video_url: a BGM track to merge into `url`.
        if let Some(bgm_url) = &video.audio_url {
            return VideoAction::DownloadWithBgm {
                urls: video.url_candidates(),
                bgm_url: bgm_url.clone(),
            };
        }
        return VideoAction::Download {
            urls: video.url_candidates(),
        };
    }

    VideoAction::CoverOnly
}

/// Resolve a video into message segments, downloading as needed.
///
/// A video that exists but can't be sent always yields a failure notice, so
/// the reply never looks complete when it isn't.
pub(crate) async fn resolve_video(
    video: VideoContent,
    downloader: SharedDownloader,
    platform: Platform,
    fallback: CoverFallback,
) -> Vec<MessageSegment> {
    let action = plan_video_action(&video);
    let notice = match action {
        VideoAction::LocalFile(path) => return vec![MessageSegment::video_file(path)],
        VideoAction::CoverOnly => None,
        action => match fetch_video(action, &video, &downloader, platform).await {
            Ok(path) => return vec![MessageSegment::video_file(path)],
            Err(error) => {
                tracing::warn!(platform = platform.slug(), "Failed to fetch video: {error}");
                Some(
                    error
                        .limit_notice()
                        .unwrap_or_else(|| VIDEO_FAILED.to_string()),
                )
            }
        },
    };

    let mut segments = Vec::new();
    if fallback == CoverFallback::Send {
        segments.extend(cover_segment(&video, &downloader, platform).await);
    }
    segments.extend(notice.map(MessageSegment::failure_notice));
    segments
}

async fn fetch_video(
    action: VideoAction,
    video: &VideoContent,
    downloader: &SharedDownloader,
    platform: Platform,
) -> Result<PathBuf, DownloadError> {
    if let Some(duration) = video.duration {
        downloader.check_duration(duration)?;
    }
    let headers = Some(video_download_headers(video, platform));
    match action {
        VideoAction::LocalFile(path) => Ok(path),
        VideoAction::Deferred(download) => download.run().await,
        VideoAction::Merge {
            video_urls,
            audio_urls,
        } => {
            downloader
                .download_and_merge_candidates(&video_urls, &audio_urls, headers)
                .await
        }
        VideoAction::Decrypt { urls, key } => {
            downloader
                .download_video_decrypt(&urls, &key, headers)
                .await
        }
        VideoAction::DownloadWithBgm { urls, bgm_url } => {
            let primary = urls.first().cloned().unwrap_or_default();
            match downloader
                .download_and_merge_bgm(&primary, &bgm_url, headers.clone())
                .await
            {
                Ok(path) => Ok(path),
                Err(error) => {
                    tracing::warn!("Failed to merge BGM into video: {error}");
                    downloader.download_video_candidates(&urls, headers).await
                }
            }
        }
        VideoAction::Download { urls } => {
            downloader.download_video_candidates(&urls, headers).await
        }
        VideoAction::CoverOnly => Err(DownloadError::InvalidUrl(
            "video has no stream URL".to_string(),
        )),
    }
}

/// The cover as an image segment: a local file after hydration, otherwise
/// downloaded now.
async fn cover_segment(
    video: &VideoContent,
    downloader: &SharedDownloader,
    platform: Platform,
) -> Option<MessageSegment> {
    let cover = video.cover.as_deref()?;
    let path = std::path::Path::new(cover);
    if path.is_file() {
        return Some(MessageSegment::image_file(path.to_path_buf()));
    }
    let headers = http::download_headers_for_platform(platform);
    match downloader
        .download_cover_candidates(&video.cover_url_candidates(), Some(headers))
        .await
    {
        Ok(path) => Some(MessageSegment::image_file(path)),
        Err(error) => {
            tracing::warn!("Failed to download video cover: {error}");
            None
        }
    }
}

/// Headers for downloading a video: the video's own `download_headers` when set
/// (e.g. an app `User-Agent` for a CDN that rejects browser agents), otherwise
/// the platform default.
fn video_download_headers(video: &VideoContent, platform: Platform) -> wreq::header::HeaderMap {
    match video.download_headers.as_deref() {
        Some(pairs) if !pairs.is_empty() => http::headers_from_pairs(pairs),
        _ => http::download_headers_for_platform(platform),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::Config;
    use crate::download::StreamDownloader;

    use super::*;

    fn downloader(dir: &tempfile::TempDir) -> SharedDownloader {
        let config = Config {
            duration_maximum: 60,
            ..Config::default()
        };
        Arc::new(StreamDownloader::new(&config, dir.path()).expect("downloader"))
    }

    #[tokio::test]
    async fn videos_over_the_duration_limit_are_not_downloaded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let video = VideoContent::new()
            .with_deferred(DeferredDownload::new(|| async {
                panic!("must not start a download")
            }))
            .with_duration(120);

        let segments = resolve_video(
            video,
            downloader(&dir),
            Platform::Weibo,
            CoverFallback::Send,
        )
        .await;

        let [notice] = segments.as_slice() else {
            panic!("expected one notice, got {segments:?}");
        };
        assert!(notice.is_failure_notice);
        assert!(notice.text.as_deref().unwrap().contains("上限 60 秒"));
    }

    #[tokio::test]
    async fn only_a_video_with_a_stream_can_fail() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (video, notices) in [
            (VideoContent::new().with_url("http://127.0.0.1:1/v.mp4"), 1),
            (VideoContent::new(), 0),
        ] {
            let segments = resolve_video(
                video,
                downloader(&dir),
                Platform::Weibo,
                CoverFallback::Skip,
            )
            .await;
            assert_eq!(segments.len(), notices, "{segments:?}");
            assert!(segments.iter().all(|segment| segment.is_failure_notice));
        }
    }
}
