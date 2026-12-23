//! Bilibili live room request flow and [`ParseResult`] construction.

use std::path::PathBuf;
use std::sync::Arc;

use karta_core::constants::DEFAULT_USER_AGENT;
use karta_core::data::{
    Author, Content, DeferredDownload, ImageContent, ParseResult, VideoContent,
};
use karta_core::download::SharedDownloader;
use karta_core::error::{DownloadError, ParserError, Result};
use karta_core::{Platform, deadline, http};
use tokio::sync::Mutex;
use wreq::header::HeaderMap;

use super::BilibiliParser;
use super::api::{ApiResponse, LiveAnchorInfo, LivePlayUrl, LiveRoomInfo};

const API_LIVE_INFO: &str = "https://api.live.bilibili.com/room/v1/Room/get_info";
const API_LIVE_ANCHOR_INFO: &str =
    "https://api.live.bilibili.com/live_user/v1/UserInfo/get_anchor_in_room";
/// FLV pull URLs for a live room
const API_LIVE_PLAY_URL: &str = "https://api.live.bilibili.com/room/v1/Room/playUrl";

impl BilibiliParser {
    /// Parse live room
    pub(super) async fn fetch_live(&self, room_id: &str) -> Result<ParseResult> {
        let params = [("room_id", room_id)];
        let room: LiveRoomInfo = self
            .get_api(API_LIVE_INFO, &params)
            .await?
            .into_data("Live room data")?;

        let anchor = deadline::stage(2, async {
            self.get_api(API_LIVE_ANCHOR_INFO, &params)
                .await?
                .into_data::<LiveAnchorInfo>("Live anchor data")
        });
        let anchor = match anchor.await {
            Ok(anchor) => Some(anchor),
            Err(e) => {
                tracing::warn!(room_id, error = %e, "Live anchor lookup failed; leaving it out");
                None
            }
        };

        let mut result = build_live_result(&room, anchor.as_ref());

        // Only a running broadcast has a pullable stream.
        if self.live_record_seconds > 0 && room.live_status == 1 {
            let clip = LiveClip {
                downloader: self.downloader.clone(),
                headers: self.get_headers().await,
                room_id: room.room_id,
                seconds: self.live_record_seconds,
            };
            result.add_content(Content::Video(
                VideoContent::new()
                    .with_duration(clip.seconds)
                    .with_deferred(clip.into_download()),
            ));
        }

        Ok(result)
    }
}

/// A clip to record from a running broadcast.
struct LiveClip {
    downloader: SharedDownloader,
    /// Headers for the stream URL lookup.
    headers: HeaderMap,
    room_id: i64,
    seconds: u64,
}

impl LiveClip {
    /// Record once and reuse the file: every lookup returns another stream
    /// URL, so the downloader's cache cannot recognise the clip.
    fn into_download(self) -> DeferredDownload {
        let clip = Arc::new(self);
        let recorded = Arc::new(Mutex::new(None::<PathBuf>));
        DeferredDownload::new(move || {
            let (clip, recorded) = (clip.clone(), recorded.clone());
            async move {
                let mut recorded = recorded.lock().await;
                // The media cache may have dropped the file since.
                if let Some(path) = recorded.as_ref().filter(|path| path.is_file()) {
                    return Ok(path.clone());
                }
                let path = clip.record().await.map_err(|e| match e {
                    ParserError::Download(e) => e,
                    other => DownloadError::Parse(other.to_string()),
                })?;
                *recorded = Some(path.clone());
                Ok(path)
            }
        })
    }

    async fn record(&self) -> Result<PathBuf> {
        let room = self.room_id.to_string();
        let params = [
            ("cid", room.as_str()),
            ("qn", "0"),
            ("platform", "web"),
            ("https_url_req", "1"),
        ];
        let response = self
            .downloader
            .client()
            .get(API_LIVE_PLAY_URL)
            .headers(self.headers.clone())
            .query(&params)
            .send()
            .await?;
        let play: LivePlayUrl = http::checked_json::<ApiResponse>(response)
            .await?
            .into_data("Live stream data")?;

        let stream_url = play
            .durl
            .into_iter()
            .map(|durl| durl.url)
            .find(|url| !url.is_empty())
            .ok_or_else(|| ParserError::ContentNotFound("Live stream URL not found".to_string()))?;

        let path = self
            .downloader
            .download_stream_segment(
                &stream_url,
                self.seconds,
                Some(&[
                    ("Referer", "https://live.bilibili.com/"),
                    ("User-Agent", DEFAULT_USER_AGENT),
                ]),
            )
            .await?;
        Ok(path)
    }
}

fn build_live_result(room: &LiveRoomInfo, anchor: Option<&LiveAnchorInfo>) -> ParseResult {
    let mut result = ParseResult::new(Platform::Bilibili)
        .with_title(format!("直播 - {}", room.title))
        .with_url(format!("https://live.bilibili.com/{}", room.room_id));

    if !room.description.is_empty() {
        result = result.with_text(&room.description);
    }

    if let Some(anchor) = anchor {
        result = result.with_author(
            Author::new(&anchor.info.uname)
                .with_uid(anchor.info.uid.to_string())
                .with_avatar(&anchor.info.face)
                .with_url(format!("https://space.bilibili.com/{}", anchor.info.uid)),
        );
    }

    result.add_extra("status", live_status_label(room.live_status));

    if let (Some(area), Some(parent_area)) = (&room.area_name, &room.parent_area_name) {
        result.add_extra("area", format!("{parent_area} / {area}"));
    }

    if let Some(tags) = room.tags.as_deref().filter(|tags| !tags.is_empty()) {
        for tag in karta_core::data::tags::parse_tag_list(tags) {
            result.add_tag(tag);
        }
    }

    result.add_content(Content::Image(
        ImageContent::new().with_url(preferred_cover(room)),
    ));

    result
}

fn live_status_label(status: i32) -> &'static str {
    match status {
        1 => "直播中",
        2 => "轮播中",
        _ => "未开播",
    }
}

fn preferred_cover(room: &LiveRoomInfo) -> &str {
    if !room.keyframe.is_empty() {
        &room.keyframe
    } else {
        &room.user_cover
    }
}
