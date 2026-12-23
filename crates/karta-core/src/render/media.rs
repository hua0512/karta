//! Turns the contents of a hydrated [`ParseResult`] into messages. Every
//! renderer uses the same steps, so none of them can lose content the others
//! keep.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, StreamExt, stream};

use crate::constants::Platform;
use crate::data::{AudioContent, Content, ImageContent, ParseResult, VideoContent};
use crate::download::SharedDownloader;
use crate::error::DownloadError;
use crate::http;
use crate::message::{MessageOutput, MessageSegment, RenderOutput};

use super::video::{CoverFallback, has_stream, resolve_video};
use super::{MAX_TEXT_SEGMENT_CHARS, RenderOptions, split_text_segments};

const AUDIO_FAILED: &str = "音频下载失败，已跳过发送。";

/// One download whose outcome several messages can wait for.
pub(crate) type SharedSegments = Shared<BoxFuture<'static, Vec<MessageSegment>>>;

/// Audio and video that is still to be fetched.
///
/// Nothing downloads until [`Self::resolve`] is awaited. Clones share the same
/// downloads, so replying to several identical messages fetches a file once.
#[derive(Clone, Default)]
pub struct PendingMedia {
    items: Vec<SharedSegments>,
    concurrency: usize,
}

impl PendingMedia {
    pub(crate) fn new(items: Vec<SharedSegments>, options: &RenderOptions) -> Self {
        Self {
            items,
            concurrency: options.download_concurrency.max(1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Fetch everything and return one message per file, in content order. A
    /// file that failed or ran out of time is replaced by a failure notice.
    pub async fn resolve(&self) -> Vec<RenderOutput> {
        stream::iter(self.items.clone())
            .buffered(self.concurrency.max(1))
            .flat_map(stream::iter)
            .map(|segment| RenderOutput::Message(MessageOutput::from_segment(segment)))
            .collect()
            .await
    }
}

impl std::fmt::Debug for PendingMedia {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingMedia")
            .field("items", &self.items.len())
            .finish()
    }
}

/// Bound `work` by the media time limit and apply `use_base64` to its output.
fn pending(
    label: &'static str,
    options: &RenderOptions,
    work: impl Future<Output = Vec<MessageSegment>> + Send + 'static,
) -> SharedSegments {
    let limit = options.media_deadline;
    let use_base64 = options.use_base64;
    async move {
        let mut segments = match limit {
            None => work.await,
            Some(limit) => tokio::time::timeout(limit, work)
                .await
                .unwrap_or_else(|_| vec![timeout_notice(label, limit)]),
        };
        if use_base64 {
            for segment in &mut segments {
                // Best effort: the file path still works for local clients.
                let _ = segment.to_base64().await;
            }
        }
        segments
    }
    .boxed()
    .shared()
}

fn timeout_notice(label: &str, limit: Duration) -> MessageSegment {
    tracing::warn!(limit = limit.as_secs(), "Media download timed out");
    MessageSegment::failure_notice(format!(
        "{label}下载超时（上限 {} 秒），已跳过发送。",
        limit.as_secs()
    ))
}

pub(crate) fn pending_video(
    video: VideoContent,
    downloader: &SharedDownloader,
    platform: Platform,
    fallback: CoverFallback,
    options: &RenderOptions,
) -> SharedSegments {
    let work = resolve_video(video, downloader.clone(), platform, fallback);
    pending("视频", options, work)
}

fn pending_audio(
    audio: &AudioContent,
    downloader: &SharedDownloader,
    platform: Platform,
    options: &RenderOptions,
) -> SharedSegments {
    let audio = audio.clone();
    let downloader = downloader.clone();
    pending("音频", options, async move {
        let segment = match fetch_audio(&audio, &downloader, platform).await {
            Ok(path) => MessageSegment::audio_file(path),
            Err(e) => {
                tracing::warn!(platform = platform.slug(), "Failed to fetch audio: {e}");
                MessageSegment::failure_notice(
                    e.limit_notice().unwrap_or_else(|| AUDIO_FAILED.to_string()),
                )
            }
        };
        vec![segment]
    })
}

async fn fetch_audio(
    audio: &AudioContent,
    downloader: &SharedDownloader,
    platform: Platform,
) -> Result<PathBuf, DownloadError> {
    if let Some(duration) = audio.duration {
        downloader.check_duration(duration)?;
    }
    if let Some(deferred) = &audio.deferred {
        return deferred.run().await;
    }
    let headers = http::download_headers_for_platform(platform);
    downloader
        .download_audio_candidates(&audio.url_candidates(), Some(headers))
        .await
}

/// Contents of a post, ready to be laid out by a renderer.
#[derive(Default)]
pub(crate) struct Collected {
    /// Text and images in document order.
    pub items: Vec<Item>,
    /// Audio and video in document order.
    pub pending: Vec<SharedSegments>,
    /// Images that could not be downloaded.
    pub failed_images: usize,
}

pub(crate) enum Item {
    Text(String),
    /// An image, with its caption in the same message.
    Image(MessageOutput),
}

impl Collected {
    pub fn push_text(&mut self, text: &str) {
        self.items.extend(
            split_text_segments(text, MAX_TEXT_SEGMENT_CHARS)
                .into_iter()
                .map(Item::Text),
        );
    }

    fn push_image(&mut self, image: &ImageContent, alt: Option<&str>, options: &RenderOptions) {
        let segment = match (&image.path, image.url_candidates().first()) {
            (Some(path), _) => MessageSegment::image_file(path.clone()),
            (None, Some(url)) if !options.download_media => MessageSegment::image_url(url),
            // Never hand a URL that failed here to the chat client: it would
            // time out on the same host and take the whole message with it.
            (None, Some(_)) => {
                self.failed_images += 1;
                return;
            }
            (None, None) => return,
        };
        let caption = image
            .alt
            .as_deref()
            .or(alt)
            .map(str::trim)
            .filter(|caption| !caption.is_empty())
            .map(MessageSegment::text);
        self.items.push(Item::Image(
            std::iter::once(segment).chain(caption).collect(),
        ));
    }

    /// Notice for images that are missing from the reply.
    pub fn failure_notice(&self) -> Option<RenderOutput> {
        (self.failed_images > 0).then(|| {
            RenderOutput::Message(MessageOutput::from_segment(MessageSegment::failure_notice(
                format!("{} 张图片下载失败。", self.failed_images),
            )))
        })
    }
}

/// The body of a post whose contents don't already include it as text.
pub(crate) fn body_text(result: &ParseResult) -> Option<&str> {
    let has_inline_text = result
        .contents
        .iter()
        .any(|content| matches!(content, Content::Text(text) if !text.trim().is_empty()));
    result
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !has_inline_text && !text.is_empty())
}

/// Append the contents of `result` (not its repost) to `collected`.
///
/// `started_videos` are downloads hydration already began, by content index.
pub(crate) fn collect_contents(
    collected: &mut Collected,
    result: &ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    fallback: CoverFallback,
    mut started_videos: HashMap<usize, SharedSegments>,
) {
    let platform = result.platform;
    for (idx, content) in result.contents.iter().enumerate() {
        match content {
            Content::Text(text) => collected.push_text(text),
            Content::Image(image) => collected.push_image(image, None, options),
            Content::Graphics(graphics) => {
                collected.push_text(graphics.description.as_deref().unwrap_or_default());
                for (img_idx, image) in graphics.images.iter().enumerate() {
                    let alt = graphics.alt_text.as_deref().filter(|_| img_idx == 0);
                    collected.push_image(image, alt, options);
                }
            }
            Content::Video(video) => {
                if let Some(started) = started_videos.remove(&idx) {
                    collected.pending.push(started);
                } else if options.download_media || video.path.is_some() {
                    if has_stream(video) || fallback == CoverFallback::Send {
                        collected.pending.push(pending_video(
                            video.clone(),
                            downloader,
                            platform,
                            fallback,
                            options,
                        ));
                    }
                } else if let Some(url) = &video.url {
                    push_remote(collected, MessageSegment::video_url(url));
                } else if let Some(cover) = &video.cover {
                    collected
                        .items
                        .push(Item::Image(MessageOutput::from_segment(
                            MessageSegment::image_url(cover),
                        )));
                }
            }
            Content::Audio(audio) => {
                if let Some(path) = &audio.path {
                    push_remote(collected, MessageSegment::audio_file(path.clone()));
                } else if options.download_media {
                    if audio.deferred.is_some() || !audio.url_candidates().is_empty() {
                        collected
                            .pending
                            .push(pending_audio(audio, downloader, platform, options));
                    }
                } else if let Some(url) = audio.url_candidates().first() {
                    push_remote(collected, MessageSegment::audio_url(url));
                }
            }
            Content::Dynamic(dynamic) => {
                if let Some(path) = &dynamic.gif_path {
                    collected
                        .items
                        .push(Item::Image(MessageOutput::from_segment(
                            MessageSegment::image_file(path.clone()),
                        )));
                } else if let Some(url) = &dynamic.video_url {
                    if options.download_media {
                        collected.pending.push(pending_video(
                            VideoContent::new().with_url(url),
                            downloader,
                            platform,
                            fallback,
                            options,
                        ));
                    } else {
                        push_remote(collected, MessageSegment::video_url(url));
                    }
                }
            }
        }
    }
}

/// Queue audio or video that needs no download, keeping its place in line.
fn push_remote(collected: &mut Collected, segment: MessageSegment) {
    collected
        .pending
        .push(async move { vec![segment] }.boxed().shared());
}

/// The messages that follow a card: images (with the text between them when
/// they form a bundle) now, audio and video later.
///
/// Images become one [`RenderOutput::Bundle`] when `forward_contents` is on or
/// there are more media than `forward_media_threshold`. How a bundle is
/// presented (QQ merged-forward, Telegram media group, ...) is the adapter's
/// call.
pub(crate) fn card_media(
    result: &ParseResult,
    downloader: &SharedDownloader,
    options: &RenderOptions,
    started_videos: HashMap<usize, SharedSegments>,
) -> (Vec<RenderOutput>, PendingMedia) {
    let mut collected = Collected::default();
    let card_text = body_text(result);
    collected.push_text(card_text.unwrap_or_default());
    collect_contents(
        &mut collected,
        result,
        downloader,
        options,
        CoverFallback::Skip,
        started_videos,
    );

    let notice = collected.failure_notice();
    let images = collected
        .items
        .iter()
        .filter(|item| matches!(item, Item::Image(_)))
        .count();
    let has_inline_text = result
        .contents
        .iter()
        .any(|content| matches!(content, Content::Text(text) if !text.trim().is_empty()));
    // The card shows `text`; inline text without it appears nowhere else.
    let card_has_text = result
        .text
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());

    let total = images + collected.pending.len();
    let should_bundle = options.forward_contents
        || (options.forward_media_threshold > 0 && total > options.forward_media_threshold);

    let mut outputs = Vec::new();
    if should_bundle && (images > 0 || has_inline_text) {
        let messages = collected.items.into_iter().map(Item::into_message);
        outputs.push(RenderOutput::Bundle(messages.collect()));
    } else {
        let keep_text = has_inline_text && !card_has_text;
        outputs.extend(
            collected
                .items
                .into_iter()
                .filter(|item| keep_text || matches!(item, Item::Image(_)))
                .map(|item| RenderOutput::Message(item.into_message())),
        );
    }
    outputs.extend(notice);
    (outputs, PendingMedia::new(collected.pending, options))
}

impl Item {
    pub fn into_message(self) -> MessageOutput {
        match self {
            Item::Text(text) => MessageOutput::from_text(text),
            Item::Image(message) => message,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::Config;
    use crate::data::{DeferredDownload, DynamicContent, GraphicsContent};
    use crate::download::StreamDownloader;
    use crate::message::SegmentType;

    use super::*;

    fn card_outputs(
        result: &ParseResult,
        options: &RenderOptions,
    ) -> (Vec<RenderOutput>, PendingMedia) {
        let dir = tempfile::tempdir().expect("tempdir");
        let downloader =
            Arc::new(StreamDownloader::new(&Config::default(), dir.path()).expect("downloader"));
        card_media(result, &downloader, options, HashMap::new())
    }

    fn forwarding(forward_contents: bool) -> RenderOptions {
        RenderOptions {
            forward_contents,
            ..RenderOptions::default()
        }
    }

    #[test]
    fn converted_gif_is_sent_as_an_image() {
        let gif_path = PathBuf::from("twitter_sample.gif");
        let mut dynamic = DynamicContent::new("twitter_gif_0", "GIF")
            .with_gif_conversion("https://example.com/a.mp4", 30);
        dynamic.gif_path = Some(gif_path.clone());
        let result = ParseResult::new(Platform::Twitter).with_content(Content::Dynamic(dynamic));

        let (messages, pending) = card_outputs(&result, &forwarding(false));

        assert!(pending.is_empty());
        let [RenderOutput::Message(msg)] = messages.as_slice() else {
            panic!("expected standalone message, got {messages:?}");
        };
        assert_eq!(msg.segments.len(), 1);
        assert_eq!(msg.segments[0].segment_type, SegmentType::Image);
        assert_eq!(msg.segments[0].file_path.as_ref(), Some(&gif_path));
    }

    #[test]
    fn bundle_keeps_document_order_captions_and_descriptions() {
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

        let (messages, _) = card_outputs(&result, &forwarding(true));

        let [RenderOutput::Bundle(items)] = messages.as_slice() else {
            panic!("expected bundle, got {messages:?}");
        };
        let texts: Vec<String> = items.iter().map(MessageOutput::plain_text).collect();
        assert_eq!(
            texts,
            [
                "第一段",
                "配图说明",
                "第二段",
                "收藏条目说明",
                "图集注脚",
                "第二张注脚"
            ]
        );
        let images: Vec<bool> = items
            .iter()
            .map(|item| item.segments[0].segment_type == SegmentType::Image)
            .collect();
        assert_eq!(images, [false, true, false, false, true, true]);
    }

    #[test]
    fn bundle_keeps_result_text_alongside_graphics_description() {
        let graphics = GraphicsContent::new()
            .with_description("条目说明")
            .with_images(vec![ImageContent::new().with_path(PathBuf::from("g1.jpg"))]);
        let result = ParseResult::new(Platform::Bilibili)
            .with_text("收藏夹简介")
            .with_content(Content::Graphics(graphics));

        let (messages, _) = card_outputs(&result, &forwarding(true));

        let [RenderOutput::Bundle(items)] = messages.as_slice() else {
            panic!("expected bundle, got {messages:?}");
        };
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].plain_text(), "收藏夹简介");
        assert_eq!(items[1].plain_text(), "条目说明");
        assert_eq!(items[2].segments[0].segment_type, SegmentType::Image);
    }

    #[test]
    fn inline_text_is_sent_even_without_images() {
        let result = ParseResult::new(Platform::Bilibili)
            .with_content(Content::Text("第一段".to_string()))
            .with_content(Content::Text("第二段".to_string()));

        for bundled in [true, false] {
            let (messages, _) = card_outputs(&result, &forwarding(bundled));
            assert_eq!(messages.len(), if bundled { 1 } else { 2 }, "{messages:?}");
            let texts: Vec<String> = messages
                .iter()
                .flat_map(|output| output.messages())
                .map(MessageOutput::plain_text)
                .collect();
            assert_eq!(texts, ["第一段", "第二段"]);
        }
    }

    #[test]
    fn failed_images_are_counted_in_one_notice() {
        let failed = || Content::Image(ImageContent::new().with_url("https://cdn.example/a.jpg"));
        let result = ParseResult::new(Platform::Weibo)
            .with_content(failed())
            .with_content(failed());

        let (messages, _) = card_outputs(&result, &forwarding(false));

        let [RenderOutput::Message(notice)] = messages.as_slice() else {
            panic!("expected one notice, got {messages:?}");
        };
        assert!(notice.segments[0].is_failure_notice);
        assert_eq!(notice.plain_text(), "2 张图片下载失败。");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_video_is_cut_off_without_affecting_the_next() {
        let hanging = VideoContent::new().with_deferred(DeferredDownload::new(|| async {
            std::future::pending().await
        }));
        let result = ParseResult::new(Platform::YouTube)
            .with_content(Content::Video(hanging))
            .with_content(Content::Video(
                VideoContent::new().with_path(PathBuf::from("b.mp4")),
            ));
        let options = RenderOptions {
            media_deadline: Some(Duration::from_secs(30)),
            ..RenderOptions::default()
        };

        let (ready, pending) = card_outputs(&result, &options);
        assert!(ready.is_empty(), "{ready:?}");
        // Clones wait for the same download.
        let started = tokio::time::Instant::now();
        let (outputs, _) = tokio::join!(pending.resolve(), pending.resolve());

        assert_eq!(started.elapsed(), Duration::from_secs(30));
        let [timed_out, sent] = outputs.as_slice() else {
            panic!("expected two outputs, got {outputs:?}");
        };
        let notice = &timed_out.messages()[0].segments[0];
        assert!(notice.is_failure_notice);
        assert!(notice.text.as_deref().unwrap().contains("上限 30 秒"));
        assert_eq!(
            sent.messages()[0].segments[0].segment_type,
            SegmentType::Video
        );
    }

    #[tokio::test]
    async fn deferred_audio_is_fetched_within_the_duration_limit() {
        let audio = || {
            Content::Audio(
                AudioContent::new().with_deferred(DeferredDownload::new(|| async {
                    Ok(PathBuf::from("a.m4a"))
                })),
            )
        };
        let mut too_long = audio();
        if let Content::Audio(audio) = &mut too_long {
            audio.duration = Some(u64::MAX);
        }
        let result = ParseResult::new(Platform::YouTube)
            .with_content(audio())
            .with_content(too_long);

        let (_, pending) = card_outputs(&result, &RenderOptions::default());
        let outputs = pending.resolve().await;

        let [sent, refused] = outputs.as_slice() else {
            panic!("expected two outputs, got {outputs:?}");
        };
        assert_eq!(
            sent.messages()[0].segments[0].segment_type,
            SegmentType::Audio
        );
        assert!(refused.messages()[0].segments[0].is_failure_notice);
    }
}
