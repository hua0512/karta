use karta_core::Platform;
use karta_core::data::{Author, Content, ImageContent, ParseResult, VideoContent};
use karta_core::error::{ParserError, Result};

use super::api::{ApiMediaItem, EmbedContext, MediaNode, MediaVersion, ReelMedia, User};

/// Most items of a highlight to show; it can hold a hundred.
const MAX_HIGHLIGHT_ITEMS: usize = 20;

/// What a result is built from, whichever API answered.
#[derive(Default)]
struct Post<'a> {
    user: Option<&'a User>,
    caption: Option<&'a str>,
    timestamp: Option<i64>,
    likes: Option<i64>,
    comments: Option<i64>,
    contents: Vec<Content>,
}

impl Post<'_> {
    fn into_result(self, url: &str) -> ParseResult {
        let mut result = ParseResult::new(Platform::Instagram)
            .with_url(url)
            .with_contents(self.contents);
        if let Some(user) = self.user {
            result = result.with_author(build_author(user));
        }
        if let Some(text) = self.caption {
            result = result.with_text(text);
        }
        if let Some(timestamp) = self.timestamp {
            result = result.with_timestamp(timestamp);
        }
        for (key, count) in [("likes", self.likes), ("comments", self.comments)] {
            // Instagram sends -1 for a count the author hides.
            if let Some(count) = count.filter(|count| *count >= 0) {
                result.add_extra(key, count.to_string());
            }
        }
        result
    }
}

fn build_author(user: &User) -> Author {
    let name = user
        .full_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .or(user.username.as_deref())
        .unwrap_or("Instagram User");

    let mut author = Author::new(name);
    if let Some(avatar) = &user.profile_pic_url {
        author = author.with_avatar(avatar);
    }
    if let Some(username) = &user.username {
        author = author.with_url(format!("https://www.instagram.com/{username}/"));
    }
    author
}

/// Whether the answer has media, and a stream for every video. Some sources
/// leave out `video_url` where another one has it.
pub(super) fn is_complete(result: &ParseResult) -> bool {
    !result.contents.is_empty()
        && result
            .contents
            .iter()
            .all(|content| !matches!(content, Content::Video(video) if video.url.is_none()))
}

/// Builds a [`ParseResult`] from Instagram embed context data.
pub(super) fn build_result_from_context(
    ctx: EmbedContext,
    canonical_url: &str,
) -> Result<ParseResult> {
    let media = ctx
        .gql_data
        .and_then(|g| g.shortcode_media)
        .or(ctx.media)
        .ok_or_else(|| {
            ParserError::ContentNotFound("Instagram embed contains no media data".to_string())
        })?;

    Ok(build_result_from_media(&media, canonical_url))
}

/// Builds a [`ParseResult`] from an embed or GraphQL media node.
pub(super) fn build_result_from_media(media: &MediaNode, canonical_url: &str) -> ParseResult {
    Post {
        user: media.owner.as_ref(),
        caption: media
            .edge_media_to_caption
            .as_ref()
            .and_then(|container| container.edges.first())
            .and_then(|edge| edge.node.text.as_deref()),
        timestamp: media.taken_at_timestamp,
        likes: media
            .edge_media_preview_like
            .as_ref()
            .and_then(|like| like.count),
        comments: media.commenter_count,
        contents: collect_media_contents(media),
    }
    .into_result(canonical_url)
}

/// Builds a [`ParseResult`] from Instagram's REST media item shape.
pub(super) fn build_result_from_api_item(item: &ApiMediaItem, canonical_url: &str) -> ParseResult {
    Post {
        user: item.user.as_ref(),
        caption: item
            .caption
            .as_ref()
            .and_then(|caption| caption.text.as_deref()),
        timestamp: item.taken_at,
        likes: item.like_count,
        comments: item.comment_count,
        contents: collect_api_contents(item),
    }
    .into_result(canonical_url)
}

/// Builds a [`ParseResult`] from one story of a user.
pub(super) fn build_story_result(reel: &ReelMedia, item: &ApiMediaItem, url: &str) -> ParseResult {
    Post {
        user: reel.user.as_ref(),
        timestamp: item.taken_at,
        contents: api_item_to_content(item).into_iter().collect(),
        ..Post::default()
    }
    .into_result(url)
}

/// Builds a [`ParseResult`] from the stories a user collected in a highlight.
pub(super) fn build_highlight_result(reel: &ReelMedia, url: &str) -> ParseResult {
    let mut result = Post {
        user: reel.user.as_ref(),
        timestamp: reel.items.first().and_then(|item| item.taken_at),
        contents: reel
            .items
            .iter()
            .take(MAX_HIGHLIGHT_ITEMS)
            .filter_map(api_item_to_content)
            .collect(),
        ..Post::default()
    }
    .into_result(url);
    if let Some(title) = &reel.title {
        result = result.with_title(title);
    }
    if reel.items.len() > MAX_HIGHLIGHT_ITEMS {
        result.add_extra(
            "media_count",
            format!("{}（显示前 {MAX_HIGHLIGHT_ITEMS} 条）", reel.items.len()),
        );
    }
    result
}

fn collect_media_contents(media: &MediaNode) -> Vec<Content> {
    // Carousels carry their slides in `edge_sidecar_to_children`. The
    // `__typename` differs between GraphQL shapes (`GraphSidecar`,
    // `XDTGraphSidecar`), so the children decide.
    if let Some(sidecar) = &media.edge_sidecar_to_children
        && !sidecar.edges.is_empty()
    {
        return sidecar
            .edges
            .iter()
            .filter_map(|edge| media_node_to_content(&edge.node))
            .collect();
    }

    media_node_to_content(media).into_iter().collect()
}

fn media_node_to_content(node: &MediaNode) -> Option<Content> {
    if node.is_video {
        build_video(
            node.video_url.as_deref(),
            best_display_url(node),
            node.video_duration,
        )
    } else {
        best_display_url(node).map(|url| Content::Image(ImageContent::new().with_url(url)))
    }
}

fn collect_api_contents(item: &ApiMediaItem) -> Vec<Content> {
    if item.media_type == Some(8)
        && let Some(children) = &item.carousel_media
    {
        return children.iter().filter_map(api_item_to_content).collect();
    }

    api_item_to_content(item).into_iter().collect()
}

fn api_item_to_content(item: &ApiMediaItem) -> Option<Content> {
    let image = item
        .image_versions2
        .as_ref()
        .and_then(|versions| widest(&versions.candidates));
    if item.media_type == Some(2) {
        let video = item.video_versions.as_deref().and_then(widest);
        build_video(video, image, item.video_duration)
    } else {
        image.map(|url| Content::Image(ImageContent::new().with_url(url)))
    }
}

/// A video, or just its cover when Instagram withholds the stream.
fn build_video(url: Option<&str>, cover: Option<&str>, duration: Option<f64>) -> Option<Content> {
    let mut video = VideoContent::new();
    video.url = url.map(str::to_string);
    video.cover = cover.map(str::to_string);
    video.duration = duration.map(|duration| duration as u64);
    (video.url.is_some() || video.cover.is_some()).then_some(Content::Video(video))
}

fn widest(versions: &[MediaVersion]) -> Option<&str> {
    versions
        .iter()
        .max_by_key(|version| version.width)
        .map(|version| version.url.as_str())
}

fn best_display_url(node: &MediaNode) -> Option<&str> {
    node.display_resources
        .iter()
        .max_by_key(|resource| resource.config_width)
        .map(|resource| resource.src.as_str())
        .or(node.display_url.as_deref())
}
