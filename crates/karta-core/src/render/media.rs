use std::collections::HashMap;

use futures::{StreamExt, stream};

use crate::data::{Content, ImageContent, ParseResult, VideoContent};
use crate::download::SharedDownloader;
use crate::error::RenderResult;
use crate::http;
use crate::message::{MessageOutput, MessageSegment, RenderOutput, SegmentType};

use super::video::{CoverFallback, VideoAction, plan_video_action, resolve_video_segment};
use super::{MAX_TEXT_SEGMENT_CHARS, RenderOptions, split_text_segments};

pub(crate) struct HydratedMedia {
    pub result: ParseResult,
    /// Videos already resolved during hydration (e.g. to extract a fallback
    /// cover frame), keyed by content index so `append_media_messages` never
    /// downloads or rejects them a second time.
    pub resolved_videos: HashMap<usize, Option<MessageSegment>>,
}

enum Patch {
    AuthorAvatar(String),
    VideoCover {
        idx: usize,
        path: String,
    },
    VideoResolved {
        idx: usize,
        segment: Option<MessageSegment>,
        cover: Option<String>,
    },
    ImagePath {
        idx: usize,
        path: std::path::PathBuf,
    },
    GraphicsImagePath {
        idx: usize,
        img_idx: usize,
        path: std::path::PathBuf,
    },
    DynamicGif {
        idx: usize,
        path: std::path::PathBuf,
    },
    DynamicCover {
        idx: usize,
        path: String,
    },
}

fn is_remote_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn remote_url_candidates(urls: Vec<String>) -> Vec<String> {
    urls.into_iter().filter(|url| is_remote_url(url)).collect()
}

async fn download_candidate_image(
    downloader: &SharedDownloader,
    platform: crate::constants::Platform,
    urls: &[String],
    label: &'static str,
) -> Option<std::path::PathBuf> {
    let primary_url = urls.first()?;
    let headers = http::download_headers_for_platform(platform);
    match downloader
        .download_image_candidates(urls, Some(headers))
        .await
    {
        Ok(path) => Some(path),
        Err(err) => {
            tracing::warn!(url = %primary_url, "Failed to download {label}: {err}");
            None
        }
    }
}

async fn download_dynamic_cover(
    downloader: &SharedDownloader,
    platform: crate::constants::Platform,
    idx: usize,
    cover_url: String,
) -> Option<Patch> {
    let path =
        download_candidate_image(downloader, platform, &[cover_url], "dynamic cover").await?;
    Some(Patch::DynamicCover {
        idx,
        path: path.to_string_lossy().to_string(),
    })
}

/// Apply option-driven mutations that hold for every render, whether or not
/// media downloads run. Currently: hide the URL section when `append_url` is
/// off (card renderers show the URL only when `result.url` is set).
fn apply_url_visibility(result: &mut ParseResult, options: &RenderOptions) {
    if !options.append_url {
        result.url = None;
    }
}

/// Download avatars, covers, and images into local paths.
///
/// Also applies [`apply_url_visibility`] so the produced result is ready for
/// card rendering. Takes `ParseResult` **by value** so callers that already
/// own it avoid an extra clone. Returns the mutated result with local paths
/// filled in.
pub(crate) async fn hydrate_media(
    result: ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
) -> RenderResult<ParseResult> {
    Ok(hydrate_media_inner(result, downloader, options, false)
        .await?
        .result)
}

/// Same as [`hydrate_media`], while also preserving any cover-less videos that
/// were resolved during hydration so [`append_media_messages`] can reuse them.
pub(crate) async fn hydrate_media_for_render(
    result: ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
) -> RenderResult<HydratedMedia> {
    hydrate_media_inner(result, downloader, options, true).await
}

async fn hydrate_media_inner(
    mut result: ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    resolve_coverless_remote_videos: bool,
) -> RenderResult<HydratedMedia> {
    apply_url_visibility(&mut result, options);

    if !options.download_media {
        return Ok(HydratedMedia {
            result,
            resolved_videos: HashMap::new(),
        });
    }

    let concurrency = options.download_concurrency.max(1);
    let downloader = downloader.clone();
    let platform = result.platform;

    let mut futures: Vec<
        std::pin::Pin<Box<dyn std::future::Future<Output = Option<Patch>> + Send>>,
    > = Vec::new();

    if let Some(author) = &result.author
        && author.avatar.as_deref().is_some_and(is_remote_url)
    {
        let avatar_urls = remote_url_candidates(author.avatar_url_candidates());
        let downloader = downloader.clone();
        futures.push(Box::pin(async move {
            let path =
                download_candidate_image(&downloader, platform, &avatar_urls, "avatar").await?;
            Some(Patch::AuthorAvatar(path.to_string_lossy().to_string()))
        }));
    }

    for (idx, content) in result.contents.iter().enumerate() {
        match content {
            Content::Video(video) => {
                let remote_cover = video
                    .cover
                    .as_ref()
                    .map(|url| url.trim())
                    .filter(|url| !url.is_empty());
                if let Some(cover_url) = remote_cover {
                    if is_remote_url(cover_url) {
                        let cover_urls = remote_url_candidates(video.cover_url_candidates());
                        let local_video = video.path.clone();
                        let downloader = downloader.clone();
                        futures.push(Box::pin(async move {
                            if let Some(path) = download_candidate_image(
                                &downloader,
                                platform,
                                &cover_urls,
                                "video cover",
                            )
                            .await
                            {
                                return Some(Patch::VideoCover {
                                    idx,
                                    path: path.to_string_lossy().to_string(),
                                });
                            }
                            let video_path = local_video?;
                            match downloader.extract_video_cover(&video_path).await {
                                Ok(path) => Some(Patch::VideoCover {
                                    idx,
                                    path: path.to_string_lossy().to_string(),
                                }),
                                Err(extract_err) => {
                                    tracing::warn!(
                                        path = ?video_path,
                                        "Failed to extract fallback video cover: {extract_err}"
                                    );
                                    None
                                }
                            }
                        }));
                    }
                } else if let Some(local_video) = video.path.clone() {
                    let downloader = downloader.clone();
                    futures.push(Box::pin(async move {
                        match downloader.extract_video_cover(&local_video).await {
                            Ok(path) => Some(Patch::VideoCover {
                                idx,
                                path: path.to_string_lossy().to_string(),
                            }),
                            Err(e) => {
                                tracing::warn!(
                                    path = ?local_video,
                                    "Failed to extract video cover: {e}"
                                );
                                None
                            }
                        }
                    }));
                } else if resolve_coverless_remote_videos
                    && !matches!(plan_video_action(video), VideoAction::CoverOnly)
                {
                    let video = video.clone();
                    let downloader = downloader.clone();
                    futures.push(Box::pin(async move {
                        let segment = resolve_video_segment(
                            video,
                            downloader.clone(),
                            platform,
                            CoverFallback::Skip,
                        )
                        .await;
                        let cover = if let Some(video_path) = segment
                            .as_ref()
                            .filter(|seg| seg.segment_type == SegmentType::Video)
                            .and_then(|seg| seg.file_path.as_deref())
                        {
                            match downloader.extract_video_cover(video_path).await {
                                Ok(path) => Some(path.to_string_lossy().to_string()),
                                Err(e) => {
                                    tracing::warn!(
                                        path = ?video_path,
                                        "Failed to extract cover from downloaded video: {e}"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        Some(Patch::VideoResolved {
                            idx,
                            segment,
                            cover,
                        })
                    }));
                }
            }
            Content::Image(image) => {
                let urls = image.url_candidates();
                if image.path.is_none() && !urls.is_empty() {
                    let downloader = downloader.clone();
                    futures.push(Box::pin(async move {
                        let path =
                            download_candidate_image(&downloader, platform, &urls, "image").await?;
                        Some(Patch::ImagePath { idx, path })
                    }));
                }
            }
            Content::Graphics(graphics) => {
                for (img_idx, image) in graphics.images.iter().enumerate() {
                    let urls = image.url_candidates();
                    if image.path.is_none() && !urls.is_empty() {
                        let downloader = downloader.clone();
                        futures.push(Box::pin(async move {
                            let path = download_candidate_image(
                                &downloader,
                                platform,
                                &urls,
                                "graphics image",
                            )
                            .await?;
                            Some(Patch::GraphicsImagePath { idx, img_idx, path })
                        }));
                    }
                }
            }
            Content::Dynamic(dynamic) => {
                let fallback_cover = dynamic
                    .cover_url
                    .as_ref()
                    .filter(|url| is_remote_url(url))
                    .cloned();

                if dynamic.should_convert_to_gif()
                    && dynamic.gif_path.is_none()
                    && let Some(video_url) = dynamic.video_url.clone()
                {
                    let max_duration = dynamic.gif_max_duration;
                    let downloader = downloader.clone();
                    futures.push(Box::pin(async move {
                        let headers = http::download_headers_for_platform(platform);
                        match downloader
                            .download_as_gif(&video_url, Some(headers), max_duration, None, None)
                            .await
                        {
                            Ok(path) => Some(Patch::DynamicGif { idx, path }),
                            Err(e) => {
                                tracing::warn!(
                                    url = %video_url,
                                    "Failed to convert dynamic cover to GIF: {e}"
                                );
                                download_dynamic_cover(&downloader, platform, idx, fallback_cover?)
                                    .await
                            }
                        }
                    }));
                } else if let Some(cover_url) = fallback_cover {
                    let downloader = downloader.clone();
                    futures.push(Box::pin(async move {
                        download_dynamic_cover(&downloader, platform, idx, cover_url).await
                    }));
                }
            }
            Content::Text(_) | Content::Audio(_) => {}
        }
    }

    let patches: Vec<Patch> = stream::iter(futures)
        .buffer_unordered(concurrency)
        .filter_map(|patch| async move { patch })
        .collect()
        .await;

    let mut resolved_videos = HashMap::new();
    for patch in patches {
        match patch {
            Patch::AuthorAvatar(path) => {
                if let Some(author) = &mut result.author {
                    author.avatar = Some(path);
                    author.avatar_backup_urls.clear();
                }
            }
            Patch::VideoCover { idx, path } => {
                if let Some(Content::Video(video)) = result.contents.get_mut(idx) {
                    video.cover = Some(path);
                    video.cover_backup_urls.clear();
                }
            }
            Patch::VideoResolved {
                idx,
                segment,
                cover,
            } => {
                if let Some(Content::Video(video)) = result.contents.get_mut(idx) {
                    if let Some(path) = cover {
                        video.cover = Some(path);
                    }
                    if let Some(video_path) = segment
                        .as_ref()
                        .filter(|seg| seg.segment_type == SegmentType::Video)
                        .and_then(|seg| seg.file_path.as_ref())
                    {
                        video.path = Some(video_path.clone());
                    }
                }
                resolved_videos.insert(idx, segment);
            }
            Patch::ImagePath { idx, path } => {
                if let Some(Content::Image(image)) = result.contents.get_mut(idx) {
                    image.path = Some(path);
                    image.url = None;
                    image.backup_urls.clear();
                }
            }
            Patch::GraphicsImagePath { idx, img_idx, path } => {
                if let Some(Content::Graphics(graphics)) = result.contents.get_mut(idx)
                    && let Some(image) = graphics.images.get_mut(img_idx)
                {
                    image.path = Some(path);
                    image.url = None;
                    image.backup_urls.clear();
                }
            }
            Patch::DynamicGif { idx, path } => {
                if let Some(Content::Dynamic(dynamic)) = result.contents.get_mut(idx) {
                    dynamic.cover_url = Some(path.to_string_lossy().to_string());
                    dynamic.gif_path = Some(path);
                }
            }
            Patch::DynamicCover { idx, path } => {
                if let Some(Content::Dynamic(dynamic)) = result.contents.get_mut(idx) {
                    dynamic.cover_url = Some(path);
                }
            }
        }
    }

    if let Some(repost) = result.repost.take() {
        let hydrated_repost = Box::pin(hydrate_media(*repost, &downloader, options)).await?;
        result.repost = Some(Box::new(hydrated_repost));
    }

    Ok(HydratedMedia {
        result,
        resolved_videos,
    })
}

type OrderKey = (usize, usize);
type MediaDownloadFuture = futures::future::BoxFuture<'static, (OrderKey, Option<OrderedItem>)>;

enum OrderedItem {
    /// Text chunks that stay interleaved inside a merged bundle.
    BundleText(String),
    /// Image or captioned-image message (mergeable into a bundle).
    MergeableMedia(MessageOutput),
    /// Standalone audio, video, or limit failure notice.
    Deferred(MessageSegment),
}

fn image_message_output(
    image: &ImageContent,
    fallback_alt: Option<&str>,
    allow_remote_url: bool,
) -> Option<MessageOutput> {
    let img_seg = if let Some(path) = &image.path {
        MessageSegment::image_file(path.clone())
    } else if allow_remote_url && let Some(url) = &image.url {
        MessageSegment::image_url(url)
    } else {
        return None;
    };

    let alt = image
        .alt
        .as_deref()
        .or(fallback_alt)
        .map(str::trim)
        .filter(|alt| !alt.is_empty());

    let mut segments = vec![img_seg];
    if let Some(alt) = alt {
        segments.push(MessageSegment::text(alt));
    }
    Some(MessageOutput::with_segments(segments))
}

/// Append downloaded media (video, image, audio) as separate outputs.
///
/// Used by [`super::image::ImageRenderer`]. Downloads run with bounded concurrency
/// (`download_concurrency`) while output order follows content order.
/// Mergeable segments (images and graphics) become one [`RenderOutput::Bundle`]
/// when `forward_contents` is enabled or the total media count exceeds
/// `forward_media_threshold`. Text content joins the bundle in document order so
/// captions stay with their photos; how a bundle is presented (QQ merged-forward,
/// Telegram media group, ...) is the adapter's call.
pub(crate) async fn append_media_messages(
    messages: &mut Vec<RenderOutput>,
    result: &ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    mut resolved_videos: HashMap<usize, Option<MessageSegment>>,
) {
    let platform = result.platform;
    // When `download_media` is on, hydration already attempted every image
    // candidate; forwarding a failed remote URL causes OneBot/NapCat to time
    // out on the same host and fail the whole forward chunk.
    let allow_remote_image_url = !options.download_media;

    let mut has_inline_text = false;
    let mut immediate: Vec<(OrderKey, OrderedItem)> = Vec::new();
    let mut downloads: Vec<MediaDownloadFuture> = Vec::new();

    for (order, content) in result.contents.iter().enumerate() {
        match content {
            Content::Video(video) => {
                if let Some(pre_resolved) = resolved_videos.remove(&order) {
                    if let Some(segment) = pre_resolved {
                        immediate.push(((order, 0), OrderedItem::Deferred(segment)));
                    }
                    continue;
                }
                let video = video.clone();
                let downloader = downloader.clone();
                downloads.push(Box::pin(async move {
                    // Skip the cover fallback: this runs after a card that
                    // already displays the cover, so emitting it again
                    // would duplicate the image.
                    let item =
                        resolve_video_segment(video, downloader, platform, CoverFallback::Skip)
                            .await
                            .map(OrderedItem::Deferred);
                    ((order, 0), item)
                }));
            }
            Content::Image(image) => {
                if let Some(msg) = image_message_output(image, None, allow_remote_image_url) {
                    immediate.push(((order, 0), OrderedItem::MergeableMedia(msg)));
                }
            }
            Content::Text(text) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    has_inline_text = true;
                    immediate.push(((order, 0), OrderedItem::BundleText(trimmed.to_string())));
                }
            }
            Content::Audio(audio) => {
                if let Some(path) = &audio.path {
                    immediate.push((
                        (order, 0),
                        OrderedItem::Deferred(MessageSegment::audio_file(path.clone())),
                    ));
                } else {
                    let urls = audio.url_candidates();
                    if let Some(primary_url) = urls.first().cloned() {
                        let downloader = downloader.clone();
                        downloads.push(Box::pin(async move {
                            let headers = http::download_headers_for_platform(platform);
                            let segment = match downloader
                                .download_audio_candidates(&urls, Some(headers))
                                .await
                            {
                                Ok(path) => MessageSegment::audio_file(path),
                                Err(e) => {
                                    tracing::warn!("Failed to download audio: {e}");
                                    MessageSegment::audio_url(&primary_url)
                                }
                            };
                            ((order, 0), Some(OrderedItem::Deferred(segment)))
                        }));
                    }
                }
            }
            Content::Dynamic(dynamic) => {
                if let Some(path) = &dynamic.gif_path {
                    immediate.push((
                        (order, 0),
                        OrderedItem::MergeableMedia(MessageOutput::from_segment(
                            MessageSegment::image_file(path.clone()),
                        )),
                    ));
                } else if let Some(url) = &dynamic.video_url {
                    let video = VideoContent::new().with_url(url);
                    let downloader = downloader.clone();
                    downloads.push(Box::pin(async move {
                        let item =
                            resolve_video_segment(video, downloader, platform, CoverFallback::Skip)
                                .await
                                .map(OrderedItem::Deferred);
                        ((order, 0), item)
                    }));
                }
            }
            Content::Graphics(graphics) => {
                let mut sub = 0usize;
                if let Some(desc) = graphics
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                {
                    immediate.push(((order, sub), OrderedItem::BundleText(desc.to_string())));
                    sub += 1;
                }
                for (img_idx, image) in graphics.images.iter().enumerate() {
                    let fallback_alt = (img_idx == 0)
                        .then_some(graphics.alt_text.as_deref())
                        .flatten();
                    if let Some(msg) =
                        image_message_output(image, fallback_alt, allow_remote_image_url)
                    {
                        immediate.push(((order, sub), OrderedItem::MergeableMedia(msg)));
                        sub += 1;
                    }
                }
            }
        }
    }

    let concurrency = options.download_concurrency.max(1);
    let downloaded: Vec<(OrderKey, Option<OrderedItem>)> = stream::iter(downloads)
        .buffer_unordered(concurrency)
        .collect()
        .await;

    let mut ordered = immediate;
    ordered.extend(
        downloaded
            .into_iter()
            .filter_map(|(key, item)| item.map(|item| (key, item))),
    );
    ordered.sort_by_key(|(key, _)| *key);

    let mut bundle_items: Vec<MessageOutput> = Vec::new();
    let mut mergeable_media: Vec<MessageOutput> = Vec::new();
    let mut deferred: Vec<MessageSegment> = Vec::new();

    if !has_inline_text
        && let Some(text) = result
            .text
            .as_ref()
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
    {
        for chunk in split_text_segments(text, MAX_TEXT_SEGMENT_CHARS) {
            bundle_items.push(MessageOutput::from_text(chunk));
        }
    }

    for (_, item) in ordered {
        match item {
            OrderedItem::BundleText(text) => {
                for chunk in split_text_segments(&text, MAX_TEXT_SEGMENT_CHARS) {
                    bundle_items.push(MessageOutput::from_text(chunk));
                }
            }
            OrderedItem::MergeableMedia(msg) => {
                bundle_items.push(msg.clone());
                mergeable_media.push(msg);
            }
            OrderedItem::Deferred(segment) => {
                deferred.push(segment);
            }
        }
    }

    let card_has_text = result
        .text
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());
    let total = mergeable_media.len() + deferred.len();
    let should_bundle = options.forward_contents
        || (options.forward_media_threshold > 0 && total > options.forward_media_threshold);

    if should_bundle && (!mergeable_media.is_empty() || has_inline_text) {
        messages.push(RenderOutput::Bundle(bundle_items));
    } else if has_inline_text && !card_has_text {
        for msg in bundle_items {
            messages.push(RenderOutput::Message(msg));
        }
    } else {
        for msg in mergeable_media {
            messages.push(RenderOutput::Message(msg));
        }
    }

    for segment in deferred {
        messages.push(RenderOutput::Message(MessageOutput::from_segment(segment)));
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::config::Config;
    use crate::constants::Platform;
    use crate::data::DynamicContent;
    use crate::download::StreamDownloader;

    use super::*;

    #[tokio::test]
    async fn append_media_messages_emits_hydrated_dynamic_gif() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config::default();
        let downloader = Arc::new(StreamDownloader::new(&config, dir.path()).expect("downloader"));
        let gif_path = PathBuf::from("twitter_sample.gif");

        let mut dynamic = DynamicContent::new("twitter_gif_0", "GIF")
            .with_gif_conversion("https://example.com/a.mp4", 30);
        dynamic.gif_path = Some(gif_path.clone());

        let result = ParseResult::new(Platform::Twitter).with_content(Content::Dynamic(dynamic));
        let options = RenderOptions {
            forward_contents: false,
            ..RenderOptions::default()
        };

        let mut messages = Vec::new();
        append_media_messages(
            &mut messages,
            &result,
            &downloader,
            &options,
            HashMap::new(),
        )
        .await;

        assert_eq!(messages.len(), 1);
        let RenderOutput::Message(msg) = &messages[0] else {
            panic!("expected standalone message, got {:?}", messages[0]);
        };
        assert_eq!(msg.segments.len(), 1);
        assert_eq!(msg.segments[0].segment_type, SegmentType::Image);
        assert_eq!(msg.segments[0].file_path.as_ref(), Some(&gif_path));
    }

    #[tokio::test]
    async fn append_media_messages_preserves_interleaving_alt_and_graphics() {
        use crate::data::GraphicsContent;

        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config::default();
        let downloader = Arc::new(StreamDownloader::new(&config, dir.path()).expect("downloader"));

        let graphics = GraphicsContent::new()
            .with_description("收藏条目说明")
            .with_alt_text("图集注脚")
            .with_images(vec![
                ImageContent::new().with_path(PathBuf::from("g1.jpg")),
                ImageContent::new()
                    .with_path(PathBuf::from("g2.jpg"))
                    .with_alt("第二张注脚"),
            ]);
        let result = ParseResult::new(Platform::Bilibili)
            .with_content(Content::Text("第一段".to_string()))
            .with_content(Content::Image(
                ImageContent::new()
                    .with_path(PathBuf::from("inline.jpg"))
                    .with_alt("配图说明"),
            ))
            .with_content(Content::Text("第二段".to_string()))
            .with_content(Content::Graphics(graphics));
        let options = RenderOptions {
            forward_contents: true,
            ..RenderOptions::default()
        };

        let mut messages = Vec::new();
        append_media_messages(
            &mut messages,
            &result,
            &downloader,
            &options,
            HashMap::new(),
        )
        .await;

        assert_eq!(messages.len(), 1);
        let RenderOutput::Bundle(items) = &messages[0] else {
            panic!("expected bundle, got {:?}", messages[0]);
        };
        assert_eq!(items.len(), 6, "{items:?}");
        assert_eq!(items[0].plain_text(), "第一段");
        assert_eq!(items[1].segments.len(), 2);
        assert_eq!(items[1].segments[0].segment_type, SegmentType::Image);
        assert_eq!(items[1].segments[1].text.as_deref(), Some("配图说明"));
        assert_eq!(items[2].plain_text(), "第二段");
        assert_eq!(items[3].plain_text(), "收藏条目说明");
        assert_eq!(items[4].segments.len(), 2);
        assert_eq!(items[4].segments[1].text.as_deref(), Some("图集注脚"));
        assert_eq!(items[5].segments.len(), 2);
        assert_eq!(items[5].segments[1].text.as_deref(), Some("第二张注脚"));
    }

    #[tokio::test]
    async fn append_media_messages_keeps_result_text_alongside_graphics_description() {
        use crate::data::GraphicsContent;

        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config::default();
        let downloader = Arc::new(StreamDownloader::new(&config, dir.path()).expect("downloader"));

        let graphics = GraphicsContent::new()
            .with_description("条目说明")
            .with_images(vec![ImageContent::new().with_path(PathBuf::from("g1.jpg"))]);
        let result = ParseResult::new(Platform::Bilibili)
            .with_text("收藏夹简介")
            .with_content(Content::Graphics(graphics));
        let options = RenderOptions {
            forward_contents: true,
            ..RenderOptions::default()
        };

        let mut messages = Vec::new();
        append_media_messages(
            &mut messages,
            &result,
            &downloader,
            &options,
            HashMap::new(),
        )
        .await;

        assert_eq!(messages.len(), 1);
        let RenderOutput::Bundle(items) = &messages[0] else {
            panic!("expected bundle, got {:?}", messages[0]);
        };
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].plain_text(), "收藏夹简介");
        assert_eq!(items[1].plain_text(), "条目说明");
        assert_eq!(items[2].segments[0].segment_type, SegmentType::Image);
    }

    #[tokio::test]
    async fn append_media_messages_preserves_inline_text_without_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = Config::default();
        let downloader = Arc::new(StreamDownloader::new(&config, dir.path()).expect("downloader"));

        let result = ParseResult::new(Platform::Bilibili)
            .with_content(Content::Text("第一段".to_string()))
            .with_content(Content::Text("第二段".to_string()));

        // Bundled when forward_contents is enabled.
        let mut bundled = Vec::new();
        append_media_messages(
            &mut bundled,
            &result,
            &downloader,
            &RenderOptions {
                forward_contents: true,
                ..RenderOptions::default()
            },
            HashMap::new(),
        )
        .await;
        let [RenderOutput::Bundle(items)] = bundled.as_slice() else {
            panic!("expected text bundle, got {bundled:?}");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].plain_text(), "第一段");
        assert_eq!(items[1].plain_text(), "第二段");

        // Standalone messages when forward_contents is off and result.text is absent.
        let mut unbundled = Vec::new();
        append_media_messages(
            &mut unbundled,
            &result,
            &downloader,
            &RenderOptions {
                forward_contents: false,
                ..RenderOptions::default()
            },
            HashMap::new(),
        )
        .await;
        assert_eq!(unbundled.len(), 2, "{unbundled:?}");
        assert_eq!(unbundled[0].messages()[0].plain_text(), "第一段");
        assert_eq!(unbundled[1].messages()[0].plain_text(), "第二段");
    }
}
