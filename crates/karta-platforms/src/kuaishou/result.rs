use karta_core::Platform;
use karta_core::data::{Author, Content, ImageContent, ParseResult, VideoContent};
use karta_core::error::{ParserError, Result};
use karta_core::extract;

use super::api::{Atlas, PhotoInfo, UrlInfo};

/// Marker preceding the embedded JSON state on Kuaishou share pages.
const INIT_STATE_MARKER: &str = "window.INIT_STATE";

/// Extract the `window.INIT_STATE` JSON object from a share page.
pub(super) fn extract_init_state(html: &str) -> Result<serde_json::Value> {
    let raw = extract::extract_json_after(html, INIT_STATE_MARKER)
        .ok_or_else(|| ParserError::Parse("Cannot find INIT_STATE".to_string()))?;
    serde_json::from_str(raw)
        .map_err(|e| ParserError::Parse(format!("Failed to parse Kuaishou data: {}", e)))
}

/// Build a [`ParseResult`] from the `INIT_STATE` blob.
///
/// The photo payload lives under the first state entry with a non-null
/// `photo` value; the surrounding entries are heterogeneous and skipped.
pub(super) fn build_state_result(state: &serde_json::Value) -> Result<ParseResult> {
    let photo = state
        .as_object()
        .and_then(|obj| {
            obj.values()
                .find_map(|v| v.get("photo").filter(|p| !p.is_null()))
        })
        .ok_or_else(|| ParserError::ContentNotFound("Photo data not found".to_string()))?;

    let photo: PhotoInfo = serde_json::from_value(photo.clone())
        .map_err(|e| ParserError::Parse(format!("Failed to parse Kuaishou data: {}", e)))?;

    Ok(build_photo_result(&photo))
}

fn build_photo_result(photo: &PhotoInfo) -> ParseResult {
    let mut author = Author::new(photo.user_name.as_deref().unwrap_or("快手用户"));
    if let Some(avatar) = &photo.head_url {
        author = author.with_avatar(avatar);
    }

    let video_urls = unique_urls(photo.main_mv_urls.as_deref());
    let cover_urls = unique_urls(photo.cover_urls.as_deref());
    let atlas = photo
        .ext_params
        .as_ref()
        .and_then(|ext| ext.atlas.as_ref())
        .map(atlas_images)
        .unwrap_or_default();

    let contents = if !video_urls.is_empty() {
        let mut video = VideoContent::new()
            .with_url_candidates(video_urls)
            .with_cover_candidates(cover_urls);
        if let Some(duration) = photo.duration.and_then(|millis| u64::try_from(millis).ok()) {
            video = video.with_duration(duration / 1000);
        }
        vec![Content::Video(video)]
    } else if !atlas.is_empty() {
        atlas
    } else if !cover_urls.is_empty() {
        vec![Content::Image(
            ImageContent::new().with_url_candidates(cover_urls),
        )]
    } else {
        Vec::new()
    };

    let mut result = ParseResult::new(Platform::Kuaishou)
        .with_title(photo.caption.as_deref().unwrap_or(""))
        .with_author(author)
        .with_contents(contents);
    if let Some(timestamp) = photo.timestamp {
        result = result.with_timestamp(timestamp / 1000);
    }
    result
}

fn unique_urls(infos: Option<&[UrlInfo]>) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    let infos = infos.unwrap_or_default().iter();
    for url in infos.filter_map(|info| info.url.as_deref()) {
        let url = url.trim();
        if !url.is_empty() && !urls.iter().any(|known| known == url) {
            urls.push(url.to_string());
        }
    }
    urls
}

fn atlas_images(atlas: &Atlas) -> Vec<Content> {
    atlas
        .list
        .iter()
        .map(|path| {
            let path = path.trim_start_matches('/');
            atlas
                .cdn_list
                .iter()
                .map(|host| format!("https://{}/{path}", host.cdn))
                .collect::<Vec<_>>()
        })
        .filter(|urls| !urls.is_empty())
        .map(|urls| Content::Image(ImageContent::new().with_url_candidates(urls)))
        .collect()
}
