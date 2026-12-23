use karta_core::Platform;
use karta_core::data::{AudioContent, Author, Content, ImageContent, ParseResult, VideoContent};

const DEFAULT_AUTHOR: &str = "TikTok User";

pub(super) fn build_from_sigi_state(
    data: &serde_json::Value,
    post_id: &str,
    url: &str,
) -> Option<ParseResult> {
    let item = data.pointer(&format!("/ItemModule/{post_id}"))?;

    Some(build_item_result(
        item,
        url,
        &[
            &["nickname"],
            &["author", "nickname"],
            &["authorMeta", "nickName"],
        ],
        &[&["authorMeta", "avatar"], &["author", "avatarThumb"]],
    ))
}

pub(super) fn build_from_universal_data(
    data: &serde_json::Value,
    url: &str,
) -> Option<ParseResult> {
    // Desktop and mobile pages keep the same item under different keys.
    let item = ["webapp.video-detail", "webapp.reflow.video.detail"]
        .iter()
        .find_map(|page| data.pointer(&format!("/__DEFAULT_SCOPE__/{page}/itemInfo/itemStruct")))?;

    Some(build_item_result(
        item,
        url,
        &[&["author", "nickname"], &["nickname"]],
        &[&["author", "avatarThumb"], &["authorMeta", "avatar"]],
    ))
}

fn build_item_result(
    item: &serde_json::Value,
    url: &str,
    author_name_paths: &[&[&str]],
    author_avatar_paths: &[&[&str]],
) -> ParseResult {
    let mut result = ParseResult::new(Platform::TikTok)
        .with_author(author_from_item(
            item,
            author_name_paths,
            author_avatar_paths,
        ))
        .with_url(url)
        .with_contents(collect_contents(item));

    // Only photo posts can have a title besides the caption.
    let title = item
        .get("imagePost")
        .and_then(|post| string_field(post, "title"));
    let caption = string_field(item, "desc");
    if let Some(heading) = title.or(caption) {
        result = result.with_title(heading);
    }
    if let Some(caption) = caption.filter(|_| title.is_some()) {
        result = result.with_text(caption);
    }

    if let Some(timestamp) = integer_field(item, "createTime") {
        result = result.with_timestamp(timestamp);
    }

    result
}

fn author_from_item(
    item: &serde_json::Value,
    name_paths: &[&[&str]],
    avatar_paths: &[&[&str]],
) -> Author {
    let name = first_string_path(item, name_paths).unwrap_or(DEFAULT_AUTHOR);
    let mut author = Author::new(name);

    if let Some(avatar) = first_string_path(item, avatar_paths) {
        author = author.with_avatar(avatar);
    }

    author
}

fn collect_contents(item: &serde_json::Value) -> Vec<Content> {
    // Photo posts have a `video` as well, but with nothing except a cover.
    let mut contents = photos(item);
    if contents.is_empty() {
        contents.extend(item.get("video").and_then(content_from_video));
    } else {
        contents.extend(item.get("music").and_then(content_from_music));
    }
    contents
}

fn photos(item: &serde_json::Value) -> Vec<Content> {
    let images = item
        .pointer("/imagePost/images")
        .and_then(|images| images.as_array());
    images
        .into_iter()
        .flatten()
        .filter_map(|image| {
            // The same picture on several hosts
            let urls: Vec<String> = image
                .pointer("/imageURL/urlList")?
                .as_array()?
                .iter()
                .filter_map(|url| url.as_str())
                .filter(|url| !url.is_empty())
                .map(str::to_string)
                .collect();
            (!urls.is_empty())
                .then(|| Content::Image(ImageContent::new().with_url_candidates(urls)))
        })
        .collect()
}

/// The music that plays along with the photos.
fn content_from_music(music: &serde_json::Value) -> Option<Content> {
    let mut audio = AudioContent::new().with_url(string_field(music, "playUrl")?);
    if let Some(title) = string_field(music, "title") {
        audio = audio.with_title(title);
    }
    if let Some(artist) = string_field(music, "authorName") {
        audio = audio.with_artist(artist);
    }
    if let Some(duration) =
        integer_field(music, "duration").and_then(|secs| u64::try_from(secs).ok())
    {
        audio = audio.with_duration(duration);
    }
    Some(Content::Audio(audio))
}

fn content_from_video(video: &serde_json::Value) -> Option<Content> {
    let video_urls: Vec<String> = ["downloadAddr", "playAddr"]
        .iter()
        .filter_map(|key| string_field(video, key))
        .map(str::to_string)
        .collect();
    let cover = string_field(video, "cover").or_else(|| string_field(video, "originCover"));
    let duration = integer_field(video, "duration").and_then(|secs| u64::try_from(secs).ok());

    if !video_urls.is_empty() {
        let mut video = VideoContent::new().with_url_candidates(video_urls);
        if let Some(cover) = cover {
            video = video.with_cover(cover);
        }
        if let Some(duration) = duration {
            video = video.with_duration(duration);
        }
        Some(Content::Video(video))
    } else {
        cover.map(|cover| Content::Image(ImageContent::new().with_url(cover)))
    }
}

fn string_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
}

fn integer_field(value: &serde_json::Value, key: &str) -> Option<i64> {
    value
        .get(key)
        .and_then(|value| value.as_i64().or_else(|| value.as_str()?.parse().ok()))
}

fn first_string_path<'a>(value: &'a serde_json::Value, paths: &[&[&str]]) -> Option<&'a str> {
    paths.iter().find_map(|path| {
        path.iter()
            .try_fold(value, |current, key| current.get(*key))
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
    })
}
