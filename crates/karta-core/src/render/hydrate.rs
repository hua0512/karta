//! Downloads the images a reply needs before it is built.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{StreamExt, stream};
use tokio::time::Instant;

use crate::constants::Platform;
use crate::data::{Content, ParseResult, VideoContent};
use crate::deadline;
use crate::download::SharedDownloader;
use crate::http;
use crate::message::SegmentType;

use super::RenderOptions;
use super::media::{SharedSegments, pending_video};
use super::video::{CoverFallback, has_stream};

/// Longest the images may take when the request has no time limit.
const UNLIMITED_IMAGE_BUDGET: Duration = Duration::from_secs(60);

/// Longest the card waits for a video that has no cover image, to use one of
/// its frames. The download goes on afterwards either way.
const COVER_FRAME_WAIT: Duration = Duration::from_secs(15);

/// Which pictures to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HydrateFor {
    /// Everything a card draws: images, avatars and covers.
    Card,
    /// Only the images sent as messages.
    Text,
}

pub(crate) struct Hydrated {
    pub result: ParseResult,
    /// Videos whose download began here to obtain a cover frame, by content
    /// index. Whoever sends them continues the same download.
    pub started_videos: HashMap<usize, SharedSegments>,
}

enum Patch {
    AuthorAvatar(String),
    VideoCover {
        idx: usize,
        path: String,
    },
    VideoFile {
        idx: usize,
        path: PathBuf,
    },
    ImagePath {
        idx: usize,
        path: PathBuf,
    },
    GraphicsImagePath {
        idx: usize,
        img_idx: usize,
        path: PathBuf,
    },
    DynamicGif {
        idx: usize,
        path: PathBuf,
    },
    DynamicCover {
        idx: usize,
        path: String,
    },
}

type PatchFuture = BoxFuture<'static, Vec<Patch>>;

fn is_remote_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn path_string(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

async fn download_image(
    downloader: &SharedDownloader,
    platform: Platform,
    urls: Vec<String>,
    label: &'static str,
) -> Option<PathBuf> {
    let urls: Vec<String> = urls.into_iter().filter(|url| is_remote_url(url)).collect();
    let primary_url = urls.first()?;
    let headers = http::download_headers_for_platform(platform);
    match downloader
        .download_image_candidates(&urls, Some(headers))
        .await
    {
        Ok(path) => Some(path),
        Err(err) => {
            tracing::warn!(url = %primary_url, "Failed to download {label}: {err}");
            None
        }
    }
}

async fn extract_cover(downloader: &SharedDownloader, video: PathBuf) -> Option<String> {
    match downloader.extract_video_cover(&video).await {
        Ok(path) => Some(path_string(path)),
        Err(e) => {
            tracing::warn!(path = ?video, "Failed to extract video cover: {e}");
            None
        }
    }
}

/// Fill in local paths for the pictures of `result` and its reposts.
///
/// Stops when three quarters of the request's time are used and returns what
/// is there by then, so one slow image cannot cost the whole reply. Also hides
/// the URL unless `append_url` is on.
pub(crate) async fn hydrate(
    result: ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    purpose: HydrateFor,
) -> Hydrated {
    let budget = deadline::remaining().map_or(UNLIMITED_IMAGE_BUDGET, |left| left * 3 / 4);
    hydrate_until(
        result,
        downloader,
        options,
        purpose,
        Instant::now() + budget,
    )
    .await
}

async fn hydrate_until(
    mut result: ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    purpose: HydrateFor,
    deadline: Instant,
) -> Hydrated {
    if !options.append_url {
        result.url = None;
    }
    let mut started_videos = HashMap::new();

    if options.download_media {
        let downloads = plan_downloads(&result, downloader, options, purpose, &mut started_videos);
        let mut downloads =
            stream::iter(downloads).buffer_unordered(options.download_concurrency.max(1));
        loop {
            match tokio::time::timeout_at(deadline, downloads.next()).await {
                Ok(Some(patches)) => {
                    for patch in patches {
                        apply(&mut result, patch);
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    tracing::warn!(
                        platform = result.platform.slug(),
                        "Out of time for images, continuing with the ones that arrived"
                    );
                    break;
                }
            }
        }
    }

    if let Some(repost) = result.repost.take() {
        let repost = Box::pin(hydrate_until(
            *repost, downloader, options, purpose, deadline,
        ))
        .await;
        result.repost = Some(Box::new(repost.result));
    }

    Hydrated {
        result,
        started_videos,
    }
}

fn plan_downloads(
    result: &ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    purpose: HydrateFor,
    started_videos: &mut HashMap<usize, SharedSegments>,
) -> Vec<PatchFuture> {
    let platform = result.platform;
    let for_card = purpose == HydrateFor::Card;
    let mut futures: Vec<PatchFuture> = Vec::new();

    if for_card
        && let Some(author) = &result.author
        && author.avatar.as_deref().is_some_and(is_remote_url)
    {
        let urls = author.avatar_url_candidates();
        let downloader = downloader.clone();
        futures.push(Box::pin(async move {
            download_image(&downloader, platform, urls, "avatar")
                .await
                .map(|path| Patch::AuthorAvatar(path_string(path)))
                .into_iter()
                .collect()
        }));
    }

    for (idx, content) in result.contents.iter().enumerate() {
        match content {
            Content::Video(video) if for_card => {
                futures.extend(plan_video_cover(
                    idx,
                    video,
                    platform,
                    downloader,
                    options,
                    started_videos,
                ));
            }
            Content::Image(image) if image.path.is_none() => {
                let urls = image.url_candidates();
                let downloader = downloader.clone();
                futures.push(Box::pin(async move {
                    download_image(&downloader, platform, urls, "image")
                        .await
                        .map(|path| Patch::ImagePath { idx, path })
                        .into_iter()
                        .collect()
                }));
            }
            Content::Graphics(graphics) => {
                for (img_idx, image) in graphics.images.iter().enumerate() {
                    if image.path.is_some() {
                        continue;
                    }
                    let urls = image.url_candidates();
                    let downloader = downloader.clone();
                    futures.push(Box::pin(async move {
                        download_image(&downloader, platform, urls, "graphics image")
                            .await
                            .map(|path| Patch::GraphicsImagePath { idx, img_idx, path })
                            .into_iter()
                            .collect()
                    }));
                }
            }
            Content::Dynamic(dynamic) => {
                let gif_source = dynamic
                    .video_url
                    .clone()
                    .filter(|_| dynamic.should_convert_to_gif() && dynamic.gif_path.is_none());
                let cover = dynamic
                    .cover_url
                    .clone()
                    .filter(|url| for_card && is_remote_url(url));
                if gif_source.is_none() && cover.is_none() {
                    continue;
                }
                let max_duration = dynamic.gif_max_duration;
                let downloader = downloader.clone();
                futures.push(Box::pin(async move {
                    if let Some(url) = gif_source {
                        let headers = http::download_headers_for_platform(platform);
                        match downloader
                            .download_as_gif(&url, Some(headers), max_duration, None, None)
                            .await
                        {
                            Ok(path) => return vec![Patch::DynamicGif { idx, path }],
                            Err(e) => {
                                tracing::warn!(%url, "Failed to convert dynamic to GIF: {e}");
                            }
                        }
                    }
                    let urls = cover.into_iter().collect();
                    download_image(&downloader, platform, urls, "dynamic cover")
                        .await
                        .map(|path| Patch::DynamicCover {
                            idx,
                            path: path_string(path),
                        })
                        .into_iter()
                        .collect()
                }));
            }
            Content::Video(_) | Content::Image(_) | Content::Text(_) | Content::Audio(_) => {}
        }
    }
    futures
}

/// Download a video's cover, or take a frame from the video when it has none.
fn plan_video_cover(
    idx: usize,
    video: &VideoContent,
    platform: Platform,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    started_videos: &mut HashMap<usize, SharedSegments>,
) -> Option<PatchFuture> {
    let downloader = downloader.clone();
    let local_video = video.path.clone();
    let cover_urls = video.cover_url_candidates();

    if let Some(cover) = cover_urls.first() {
        if !is_remote_url(cover) {
            return None;
        }
        return Some(Box::pin(async move {
            let cover = download_image(&downloader, platform, cover_urls, "video cover").await;
            let cover = match (cover, local_video) {
                (Some(path), _) => Some(path_string(path)),
                (None, Some(video)) => extract_cover(&downloader, video).await,
                (None, None) => None,
            };
            cover
                .map(|path| Patch::VideoCover { idx, path })
                .into_iter()
                .collect()
        }));
    }

    if !has_stream(video) {
        return None;
    }
    let download = pending_video(
        video.clone(),
        &downloader,
        platform,
        CoverFallback::Skip,
        options,
    );
    started_videos.insert(idx, download.clone());
    Some(Box::pin(async move {
        let Ok(segments) = tokio::time::timeout(COVER_FRAME_WAIT, download).await else {
            tracing::debug!("Video still downloading, drawing the card without a cover");
            return Vec::new();
        };
        let Some(video) = segments
            .into_iter()
            .find(|segment| segment.segment_type == SegmentType::Video)
            .and_then(|segment| segment.file_path)
        else {
            return Vec::new();
        };
        let mut patches = vec![Patch::VideoFile {
            idx,
            path: video.clone(),
        }];
        patches.extend(
            extract_cover(&downloader, video)
                .await
                .map(|path| Patch::VideoCover { idx, path }),
        );
        patches
    }))
}

fn apply(result: &mut ParseResult, patch: Patch) {
    let contents = &mut result.contents;
    match patch {
        Patch::AuthorAvatar(path) => {
            if let Some(author) = &mut result.author {
                author.avatar = Some(path);
                author.avatar_backup_urls.clear();
            }
        }
        Patch::VideoCover { idx, path } => {
            if let Some(Content::Video(video)) = contents.get_mut(idx) {
                video.cover = Some(path);
                video.cover_backup_urls.clear();
            }
        }
        Patch::VideoFile { idx, path } => {
            if let Some(Content::Video(video)) = contents.get_mut(idx) {
                video.path = Some(path);
            }
        }
        Patch::ImagePath { idx, path } => {
            if let Some(Content::Image(image)) = contents.get_mut(idx) {
                image.path = Some(path);
                image.url = None;
                image.backup_urls.clear();
            }
        }
        Patch::GraphicsImagePath { idx, img_idx, path } => {
            if let Some(Content::Graphics(graphics)) = contents.get_mut(idx)
                && let Some(image) = graphics.images.get_mut(img_idx)
            {
                image.path = Some(path);
                image.url = None;
                image.backup_urls.clear();
            }
        }
        Patch::DynamicGif { idx, path } => {
            if let Some(Content::Dynamic(dynamic)) = contents.get_mut(idx) {
                dynamic.cover_url = Some(path_string(path.clone()));
                dynamic.gif_path = Some(path);
            }
        }
        Patch::DynamicCover { idx, path } => {
            if let Some(Content::Dynamic(dynamic)) = contents.get_mut(idx) {
                dynamic.cover_url = Some(path);
            }
        }
    }
}
