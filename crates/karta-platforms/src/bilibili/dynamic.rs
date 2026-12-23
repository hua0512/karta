//! Bilibili dynamic request flow and result construction.

use karta_core::data::{Author, Content, GraphicsContent, ImageContent, ParseResult};
use karta_core::error::Result;
use karta_core::{Platform, deadline};

use super::BilibiliParser;
use super::api::{DynamicDetail, DynamicItem, DynamicMajor, ModuleAuthor};
use crate::gallery::limit_images;

const API_DYNAMIC_INFO: &str = "https://api.bilibili.com/x/polymer/web-dynamic/v1/detail";
pub(super) const DYNAMIC_FEATURES: &str = "itemOpusStyle,opusBigCover,onlyfansVote,endFooterHidden,decorationCard,onlyfansAssetsV2,ugcDelete";

impl BilibiliParser {
    /// Parse dynamic
    pub(super) async fn fetch_dynamic(&self, dynamic_id: &str) -> Result<ParseResult> {
        let item = self.fetch_dynamic_item(dynamic_id).await?;

        // An article posted as a dynamic keeps its text/image order only on
        // the opus endpoint; the dynamic payload has already flattened it.
        if is_opus_like(&item) {
            match deadline::stage(2, self.fetch_opus(dynamic_id)).await {
                Ok(result) => return Ok(result),
                Err(e) => tracing::warn!(
                    dynamic_id,
                    error = %e,
                    "Opus detail failed for an article dynamic; using the dynamic payload"
                ),
            }
        }

        Ok(self.build_dynamic(&item).await)
    }

    pub(super) async fn fetch_dynamic_item(&self, dynamic_id: &str) -> Result<DynamicItem> {
        let params = [
            ("id", dynamic_id),
            ("timezone_offset", "-480"),
            ("platform", "web"),
            ("features", DYNAMIC_FEATURES),
            ("web_location", "333.1368"),
        ];
        let detail: DynamicDetail = self
            .get_wbi_signed(API_DYNAMIC_INFO, &params, "Dynamic data")
            .await?;
        Ok(detail.item)
    }

    /// Build a dynamic's result, looking up a shared video when there is one.
    ///
    /// Boxed because reposts recurse: a forwarded dynamic may itself share a
    /// video that needs the same treatment.
    pub(super) fn build_dynamic<'a>(
        &'a self,
        item: &'a DynamicItem,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ParseResult> + Send + 'a>> {
        Box::pin(async move {
            if let Some(bvid) = archive_bvid(item) {
                match deadline::stage(2, self.fetch_video_info(bvid, None, 1)).await {
                    Ok(mut result) => {
                        // Keep the video's own metadata, but show what the
                        // poster actually wrote above it.
                        if let Some(text) = item.text() {
                            result.text = Some(text.to_string());
                        }
                        result.add_extra("content_type", "动态");
                        return result;
                    }
                    Err(e) => tracing::warn!(
                        bvid,
                        error = %e,
                        "Failed to fetch the video shared by a dynamic; using its cover"
                    ),
                }
            }

            let mut result = build_dynamic_result_shallow(item);
            if let Some(orig) = &item.orig {
                result = result.with_repost(self.build_dynamic(orig).await);
            }
            result
        })
    }
}

/// Build a dynamic's own [`ParseResult`], leaving its repost unresolved.
///
/// The parser recurses over reposts itself so a reposted video can be fetched
/// (an async step this pure builder cannot take).
fn build_dynamic_result_shallow(item: &DynamicItem) -> ParseResult {
    let mut result = ParseResult::new(Platform::Bilibili);

    if let Some(id) = &item.id {
        result = result.with_url(format!("https://t.bilibili.com/{id}"));
    }
    if let Some(author) = &item.modules.module_author {
        result = with_author(result, author);
    }
    if let Some(text) = item.text() {
        result = result.with_text(text);
    }
    if let Some(major) = item.major() {
        add_major_content(&mut result, major);
    }

    limit_images(&mut result);
    result
}

/// Set the author and publish time of a dynamic or an opus.
pub(super) fn with_author(result: ParseResult, author: &ModuleAuthor) -> ParseResult {
    let result = result.with_author(
        Author::new(&author.name)
            .with_uid(author.mid.to_string())
            .with_avatar(&author.face)
            .with_url(format!("https://space.bilibili.com/{}", author.mid)),
    );
    match author.pub_ts {
        Some(timestamp) => result.with_timestamp(timestamp),
        None => result,
    }
}

/// The BV id of the video a dynamic shares, when it is a video share.
///
/// Callers fetch it so a shared video is downloaded like a direct BV link,
/// rather than degrading to its cover image.
fn archive_bvid(item: &DynamicItem) -> Option<&str> {
    let major = item.major()?;
    if major.major_type != "MAJOR_TYPE_ARCHIVE" {
        return None;
    }
    let bvid = major.archive.as_ref()?.bvid.as_str();
    (!bvid.is_empty()).then_some(bvid)
}

/// Whether this dynamic needs the opus endpoint to preserve interleaved
/// text/image order or recover an empty inline payload.
///
/// Passing `features=itemOpusStyle` causes Bilibili to wrap ordinary untitled
/// `DYNAMIC_TYPE_WORD` / `DYNAMIC_TYPE_DRAW` posts as `MAJOR_TYPE_OPUS` with
/// their full text and picture list already inline (and a static
/// `fold_action: ["展开", "收起"]` UI label array); avoid an extra opus fetch
/// for those unless the inline payload is absent/empty or carries a title.
fn is_opus_like(item: &DynamicItem) -> bool {
    if item.dynamic_type == "DYNAMIC_TYPE_ARTICLE" {
        return true;
    }
    let Some(major) = item.major() else {
        return false;
    };
    match major.major_type.as_str() {
        "MAJOR_TYPE_ARTICLE" => true,
        "MAJOR_TYPE_OPUS" => match &major.opus {
            None => true,
            Some(opus) => {
                let has_title = opus.title.as_deref().is_some_and(|t| !t.trim().is_empty());
                let has_summary = opus
                    .summary
                    .as_ref()
                    .is_some_and(|s| !s.text.trim().is_empty());
                has_title || (!has_summary && opus.pics.is_empty())
            }
        },
        _ => false,
    }
}

fn add_major_content(result: &mut ParseResult, major: &DynamicMajor) {
    match major.major_type.as_str() {
        "MAJOR_TYPE_ARCHIVE" => {
            if let Some(archive) = &major.archive {
                result.title = Some(archive.title.clone());
                result.add_content(Content::Image(ImageContent::new().with_url(&archive.cover)));
                result.add_extra("duration", &archive.duration_text);
            }
        }
        "MAJOR_TYPE_DRAW" => {
            if let Some(draw) = &major.draw {
                let images: Vec<ImageContent> = draw
                    .items
                    .iter()
                    .map(|it| {
                        ImageContent::new()
                            .with_url(&it.src)
                            .with_dimensions(it.width, it.height)
                    })
                    .collect();

                if !images.is_empty() {
                    result.add_content(Content::Graphics(
                        GraphicsContent::new().with_images(images),
                    ));
                }
            }
        }
        "MAJOR_TYPE_OPUS" => {
            if let Some(opus) = &major.opus {
                if let Some(title) = opus.title.as_deref().filter(|t| !t.is_empty()) {
                    result.title = Some(title.to_string());
                }
                if result.text.as_deref().is_none_or(str::is_empty)
                    && let Some(summary) = opus
                        .summary
                        .as_ref()
                        .map(|s| s.text.as_str())
                        .filter(|s| !s.is_empty())
                {
                    result.text = Some(summary.to_string());
                }
                let images: Vec<ImageContent> = opus
                    .pics
                    .iter()
                    .map(|pic| {
                        let mut image = ImageContent::new().with_url(&pic.url);
                        if let (Some(width), Some(height)) = (pic.width, pic.height) {
                            image = image.with_dimensions(width, height);
                        }
                        image
                    })
                    .collect();
                if !images.is_empty() {
                    result.add_content(Content::Graphics(
                        GraphicsContent::new().with_images(images),
                    ));
                }
            }
        }
        // Deleted or hidden: the only thing left to show is the reason.
        "MAJOR_TYPE_NONE" => {
            if let Some(tips) = major.none.as_ref().and_then(|none| none.tips.as_ref())
                && result.text.is_none()
            {
                result.text = Some(tips.clone());
            }
        }
        _ => {}
    }
}
