use karta_core::Platform;
use karta_core::data::{Author, Content, ImageContent, ParseResult, VideoContent};
use karta_core::error::{ParserError, Result};
use karta_core::html;

use super::api::{ArticleData, FidData, FidPlayInfo, FidReward, PageInfo, WeiboData};

/// Link to a status. The mobile site shows it without a login.
pub(super) fn status_url(id: &str) -> String {
    format!("https://m.weibo.cn/detail/{id}")
}

pub(super) fn build_status_result(data: &WeiboData) -> ParseResult {
    let mut result = ParseResult::new(Platform::Weibo);

    if let Some(bid) = &data.bid {
        result = result.with_url(status_url(bid));
    }
    if let Some(timestamp) = data.created_at.as_deref().and_then(parse_created_at) {
        result = result.with_timestamp(timestamp);
    }

    if let Some(text) = data.text.as_ref().map(|text| html::html_to_text(text)) {
        result = result.with_text(text);
    }
    if let Some(author) = data.user.as_ref().map(|user| {
        let mut author = Author::new(user.screen_name.as_deref().unwrap_or("微博用户"));
        if let Some(avatar) = &user.profile_image_url {
            author = author.with_avatar(avatar);
        }
        author
    }) {
        result = result.with_author(author);
    }

    result = result.with_contents(collect_status_contents(data));

    if let Some(repost_data) = &data.retweeted_status {
        result = result.with_repost(build_status_result(repost_data));
    }

    result
}

fn parse_created_at(created_at: &str) -> Option<i64> {
    jiff::Timestamp::strptime("%a %b %d %H:%M:%S %z %Y", created_at.trim())
        .ok()
        .map(jiff::Timestamp::as_second)
}

pub(super) fn build_fid_result(data: &FidData) -> Result<ParseResult> {
    let play_info = data
        .play_info
        .as_ref()
        .ok_or_else(|| ParserError::ContentNotFound("Play info not found".to_string()))?;

    let mut result = ParseResult::new(Platform::Weibo);

    if let Some(title) = &play_info.title {
        result = result.with_title(title);
    }
    if let Some(text) = &play_info.text {
        result = result.with_text(text);
    }
    if let Some(timestamp) = play_info.real_date {
        result = result.with_timestamp(timestamp);
    }
    if let Some(author) = data
        .reward
        .as_ref()
        .or(play_info.reward.as_ref())
        .and_then(build_fid_author)
    {
        result = result.with_author(author);
    }
    if let Some(video) = build_fid_video(play_info) {
        result.add_content(Content::Video(video));
    }

    Ok(result)
}

pub(super) fn build_article_result(data: &ArticleData, article_id: &str) -> ParseResult {
    let mut result = ParseResult::new(Platform::Weibo).with_url(format!(
        "https://weibo.com/ttarticle/p/show?id={article_id}"
    ));

    if let Some(title) = &data.title {
        result = result.with_title(title);
    }
    if let Some(url) = &data.url {
        result = result.with_url(url);
    }
    if let Some(timestamp) = data.create_at_unix {
        result = result.with_timestamp(timestamp);
    }
    if let Some(userinfo) = &data.userinfo {
        let mut author = Author::new(userinfo.screen_name.as_deref().unwrap_or("微博用户"));
        if let Some(avatar) = &userinfo.profile_image_url {
            author = author.with_avatar(avatar);
        }
        result = result.with_author(author);
    }

    if let Some(content) = &data.content {
        for url in html::extract_img_urls(content)
            .into_iter()
            .filter(|url| !url.contains("face/") && !url.contains("emoticon/"))
            .take(9)
        {
            result.add_content(Content::Image(ImageContent::new().with_url(&url)));
        }

        let text = html::html_to_text(content);
        if !text.is_empty() {
            result = result.with_text(text);
        }
    }

    result
}

fn collect_status_contents(data: &WeiboData) -> Vec<Content> {
    let mut contents = Vec::new();

    if let Some(page_info) = &data.page_info
        && let Some(video) = build_status_video(page_info)
    {
        contents.push(Content::Video(video));
    }

    if let Some(pics) = &data.pics {
        contents.extend(pics.iter().filter_map(|pic| {
            pic.large
                .as_ref()
                .and_then(|large| large.url.as_deref())
                .and_then(normalize_weibo_url)
                .map(|url| Content::Image(ImageContent::new().with_url(url)))
        }));
    }

    contents
}

fn build_status_video(page_info: &PageInfo) -> Option<VideoContent> {
    let candidates = status_video_url_candidates(page_info);
    if candidates.is_empty() {
        return None;
    }

    let mut video = VideoContent::new().with_url_candidates(candidates);
    if let Some(cover) = page_info.page_pic.as_deref().and_then(normalize_weibo_url) {
        video = video.with_cover(cover);
    }
    if let Some(duration) = page_info
        .media_info
        .as_ref()
        .and_then(|media| media.duration)
    {
        video = video.with_duration(duration);
    }
    Some(video)
}

fn status_video_url_candidates(page_info: &PageInfo) -> Vec<String> {
    let mut candidates = Vec::new();
    let urls = page_info.urls.as_ref();
    let media = page_info.media_info.as_ref();
    let url_by_key = |key: &str| urls.and_then(|map| map.get(key)).map(String::as_str);

    for key in ["mp4_2160p_mp4", "mp4_1080p_mp4", "mp4_720p_mp4"] {
        push_unique_url(&mut candidates, url_by_key(key));
    }

    push_unique_url(&mut candidates, media.and_then(|m| m.mp4_hd_url.as_deref()));
    for key in ["mp4_hd_url", "mp4_hd_mp4"] {
        push_unique_url(&mut candidates, url_by_key(key));
    }

    push_unique_url(
        &mut candidates,
        media.and_then(|m| m.stream_url_hd.as_deref()),
    );
    push_unique_url(&mut candidates, url_by_key("stream_url_hd"));

    push_unique_url(&mut candidates, media.and_then(|m| m.stream_url.as_deref()));
    push_unique_url(&mut candidates, url_by_key("stream_url"));

    push_unique_url(&mut candidates, media.and_then(|m| m.mp4_sd_url.as_deref()));
    for key in ["mp4_sd_url", "mp4_ld_mp4"] {
        push_unique_url(&mut candidates, url_by_key(key));
    }

    let is_video_page = media.is_some() || page_info.page_type.as_deref() == Some("video");
    if is_video_page && let Some(urls) = urls {
        for url in urls.values() {
            push_unique_url(&mut candidates, Some(url.as_str()));
        }
    }

    candidates
}

fn build_fid_author(reward: &FidReward) -> Option<Author> {
    let user = reward.user.as_ref()?;
    let name = user
        .name
        .as_deref()
        .or(user.screen_name.as_deref())
        .unwrap_or("微博用户");
    let mut author = Author::new(name);
    if let Some(avatar) = &user.profile_image_url {
        author = author.with_avatar(avatar);
    }
    if let Some(description) = user.description.as_deref().filter(|desc| !desc.is_empty()) {
        author = author.with_description(description);
    }
    Some(author)
}

fn build_fid_video(play_info: &FidPlayInfo) -> Option<VideoContent> {
    let candidates = fid_video_url_candidates(play_info);
    if candidates.is_empty() {
        return None;
    }

    let mut video = VideoContent::new().with_url_candidates(candidates);
    if let Some(cover) = play_info
        .cover_image
        .as_deref()
        .and_then(normalize_weibo_url)
    {
        video = video.with_cover(cover);
    }
    if let Some(duration) = play_info.duration_time.or(play_info.duration) {
        video = video.with_duration(duration);
    }
    Some(video)
}

fn fid_video_url_candidates(play_info: &FidPlayInfo) -> Vec<String> {
    const PREFERRED_KEYS: &[&str] = &[
        "mp4_2160p_mp4",
        "mp4_1080p_mp4",
        "mp4_720p_mp4",
        "mp4_hd_url",
        "mp4_hd_mp4",
        "mp4_sd_url",
        "mp4_ld_mp4",
        "stream_url_hd",
        "stream_url",
    ];

    let mut candidates = Vec::new();
    if let Some(urls) = &play_info.urls {
        for key in PREFERRED_KEYS {
            push_unique_url(&mut candidates, urls.get(*key).map(String::as_str));
        }
        for url in urls.values() {
            push_unique_url(&mut candidates, Some(url.as_str()));
        }
    }
    push_unique_url(&mut candidates, play_info.stream_url.as_deref());
    candidates
}

fn push_unique_url(out: &mut Vec<String>, raw: Option<&str>) {
    let Some(url) = raw.and_then(normalize_weibo_url) else {
        return;
    };
    if !out.contains(&url) {
        out.push(url);
    }
}

fn normalize_weibo_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed.to_string())
    } else if trimmed.starts_with("//") {
        Some(format!("https:{trimmed}"))
    } else {
        Some(format!("https://{trimmed}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_video_supports_page_info_urls_without_media_info() {
        let data: WeiboData = serde_json::from_str(
            r#"{
                "text": "仅 urls 视频",
                "page_info": {
                    "type": "video",
                    "urls": {
                        "mp4_1080p_mp4": "//f.video.weibocdn.com/1080p.mp4"
                    }
                }
            }"#,
        )
        .expect("urls-only video status");

        let result = build_status_result(&data);
        let Some(Content::Video(video)) = result.contents.first() else {
            panic!("expected video content: {:?}", result.contents);
        };
        assert_eq!(
            video.url.as_deref(),
            Some("https://f.video.weibocdn.com/1080p.mp4")
        );
        assert_eq!(video.cover, None);
        assert_eq!(video.duration, None);
    }

    #[test]
    fn status_video_ranks_media_info_hd_above_urls_ld() {
        let data: WeiboData = serde_json::from_str(
            r#"{
                "page_info": {
                    "type": "video",
                    "media_info": {
                        "mp4_hd_url": "https://f.video.weibocdn.com/hd.mp4"
                    },
                    "urls": {
                        "mp4_ld_mp4": "https://f.video.weibocdn.com/ld.mp4"
                    }
                }
            }"#,
        )
        .expect("mixed media_info and urls");

        let result = build_status_result(&data);
        let Some(Content::Video(video)) = result.contents.first() else {
            panic!("expected video content: {:?}", result.contents);
        };
        assert_eq!(
            video.url_candidates(),
            vec![
                "https://f.video.weibocdn.com/hd.mp4",
                "https://f.video.weibocdn.com/ld.mp4",
            ]
        );
    }

    #[test]
    fn non_video_page_info_ignores_arbitrary_urls() {
        let data: WeiboData = serde_json::from_str(
            r#"{
                "text": "普通网页卡片",
                "page_info": {
                    "type": "webpage",
                    "page_pic": {
                        "url": "https://wx1.sinaimg.cn/orj480/card.jpg"
                    },
                    "urls": {
                        "homepage": "https://example.com"
                    }
                }
            }"#,
        )
        .expect("webpage page_info");

        let result = build_status_result(&data);
        assert!(result.contents.is_empty(), "{:?}", result.contents);
    }
}
