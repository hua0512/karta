use karta_core::Platform;
use karta_core::constants::DEFAULT_USER_AGENT;
use karta_core::data::{
    Author, Content, DeferredDownload, ImageContent, ParseResult, VideoContent,
};
use karta_core::download::SharedDownloader;

use super::api::{KsPlayInfo, VideoInfo};

/// Build the result for one `part` (from 1) of a video.
pub(super) fn build_video_result(
    page_url: &str,
    part: u32,
    info: &VideoInfo,
    downloader: &SharedDownloader,
) -> ParseResult {
    let mut author = Author::new(
        info.user
            .as_ref()
            .and_then(|user| user.name.as_deref())
            .unwrap_or("AcFun用户"),
    );
    if let Some(avatar) = info.user.as_ref().and_then(|user| user.head_url.as_deref()) {
        author = author.with_avatar(avatar);
    }

    let mut result = ParseResult::new(Platform::AcFun)
        .with_title(title(info, part))
        .with_author(author)
        .with_url(page_url);

    if let Some(millis) = info.create_time_millis {
        result = result.with_timestamp(millis / 1000);
    }

    if let Some(video) = build_video_content(info, downloader) {
        result.add_content(Content::Video(video));
    } else if let Some(cover) = &info.cover_url {
        // No stream for this visitor, e.g. a region-locked video.
        result.add_content(Content::Image(ImageContent::new().with_url(cover)));
    }

    if let Some(desc) = &info.description {
        result = result.with_text(desc);
    }

    result
}

/// The video's title, with that of the part when there are several.
fn title(info: &VideoInfo, part: u32) -> String {
    let title = info.title.as_deref().unwrap_or_default();
    let part_title = info
        .video_list
        .get(part as usize - 1)
        .filter(|_| info.video_list.len() > 1)
        .and_then(|part| part.title.as_deref());
    match part_title {
        Some(part_title) => format!("{title} | 分集 - {part_title}"),
        None => title.to_string(),
    }
}

fn build_video_content(info: &VideoInfo, downloader: &SharedDownloader) -> Option<VideoContent> {
    let current = info.current_video_info.as_ref()?;
    let play: KsPlayInfo = serde_json::from_str(current.ks_play_json.as_deref()?).ok()?;
    let url = first_stream_url(&play)?;
    let millis = current
        .duration_millis
        .and_then(|millis| u64::try_from(millis).ok());

    let mut video = if is_playlist(&url) {
        // Rounded up so the end is not cut off.
        VideoContent::new().with_deferred(playlist_download(
            downloader.clone(),
            url,
            millis?.div_ceil(1000),
        ))
    } else {
        VideoContent::new().with_url(url)
    };
    if let Some(cover) = &info.cover_url {
        video = video.with_cover(cover);
    }
    if let Some(millis) = millis {
        video = video.with_duration(millis / 1000);
    }
    Some(video)
}

/// Whether `url` is an HLS playlist rather than a video file.
fn is_playlist(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.ends_with(".m3u8")
}

/// Fetch the segments of an HLS playlist and remux them into one file.
fn playlist_download(downloader: SharedDownloader, url: String, seconds: u64) -> DeferredDownload {
    DeferredDownload::new(move || {
        let (downloader, url) = (downloader.clone(), url.clone());
        async move {
            let headers = [
                ("Referer", "https://www.acfun.cn/"),
                ("User-Agent", DEFAULT_USER_AGENT),
            ];
            downloader
                .download_stream_segment(&url, seconds, Some(&headers))
                .await
        }
    })
}

/// URL of the first adaptation set whose *first* representation exposes a
/// direct URL.
fn first_stream_url(play: &KsPlayInfo) -> Option<String> {
    play.adaptation_set
        .as_ref()?
        .iter()
        .find_map(|set| set.representation.as_ref()?.first()?.url.clone())
}
