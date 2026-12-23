use karta_core::Platform;
use karta_core::data::tags::{StripOutcome, strip_text_tags};
use karta_core::data::{AudioContent, Author, Content, ImageContent, ParseResult, VideoContent};

use super::api::{
    ApiMusic, AwemeDetail, LiveRoom, LiveUser, PlayAddr, SlideDetail, VideoAuthor, VideoItem,
};
use super::article::build_article_result;
use super::caption::{complete_desc, split_desc};

/// Author of an official API item, with the fields the card renderers use.
pub(super) fn aweme_author(item: &AwemeDetail) -> Author {
    item.author
        .as_ref()
        .map(|author| {
            let mut result = Author::new(author.nickname.as_deref().unwrap_or("抖音用户"));
            if let Some(uid) = author.uid.as_deref().filter(|uid| !uid.is_empty()) {
                result = result.with_uid(uid);
            }
            result = result.with_avatar_candidates(collect_urls(
                author
                    .avatar_thumb
                    .as_ref()
                    .and_then(|thumb| thumb.url_list.as_deref()),
            ));
            if let Some(signature) = author
                .signature
                .as_deref()
                .filter(|signature| !signature.is_empty())
            {
                result = result.with_description(signature);
            }
            result
        })
        .unwrap_or_else(|| Author::new("抖音用户"))
}

/// The item's share URL with its tracking query stripped.
pub(super) fn aweme_share_url(item: &AwemeDetail) -> Option<String> {
    item.share_url
        .as_deref()
        .and_then(|url| url.split('?').next())
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
}

/// Builds a [`ParseResult`] from an official API item.
pub(super) fn build_aweme_result(item: &AwemeDetail) -> ParseResult {
    // Long articles reuse the aweme envelope with a placeholder video; the
    // `article_info` block is the discriminator (`aweme_type` is 0 on the
    // anonymous endpoint and 163 on the signed one).
    if let Some(info) = item.article_info.as_ref().filter(|info| info.has_content()) {
        return build_article_result(item, info);
    }

    let author = aweme_author(item);

    // Current API payloads can report `aweme_type = 0` while carrying a full
    // live-photo `images` array. Usable image media is the authoritative
    // discriminator; the numeric type is not stable enough for dispatch.
    let contents = if item
        .images
        .as_ref()
        .is_some_and(|images| !images.is_empty())
    {
        let mut contents = build_aweme_image_contents(item);
        if !contents
            .iter()
            .any(|content| matches!(content, Content::Image(_) | Content::Video(_)))
        {
            // Placeholder image entries (and their BGM) must not hide the
            // playable root video. Keep any soundtrack after the video.
            let mut video_contents = build_aweme_video_contents(item);
            video_contents.append(&mut contents);
            video_contents
        } else {
            contents
        }
    } else {
        build_aweme_video_contents(item)
    };

    let mut result = assemble_post_result(
        &complete_desc(
            item.desc.as_deref(),
            item.item_title.as_deref(),
            item.caption.as_deref(),
        ),
        item.create_time,
        author,
        contents,
    );
    if let Some(url) = aweme_share_url(item) {
        result = result.with_url(url);
    }
    result
}

fn video_author(author: Option<&VideoAuthor>) -> Author {
    let nickname = author
        .and_then(|author| author.nickname.as_deref())
        .unwrap_or("抖音用户");
    let avatars = collect_urls(
        author
            .and_then(|author| author.avatar_thumb.as_ref())
            .and_then(|thumb| thumb.url_list.as_deref()),
    );
    Author::new(nickname).with_avatar_candidates(avatars)
}

/// Builds a [`ParseResult`] from fallback `_ROUTER_DATA` video data.
pub(super) fn build_router_item_result(item: &VideoItem) -> ParseResult {
    assemble_post_result(
        &complete_desc(
            item.desc.as_deref(),
            item.item_title.as_deref(),
            item.caption.as_deref(),
        ),
        item.create_time,
        video_author(item.author.as_ref()),
        build_router_item_contents(item),
    )
}

/// Builds a [`ParseResult`] from the fallback slides API.
pub(super) fn build_slide_result(detail: &SlideDetail) -> ParseResult {
    assemble_post_result(
        &complete_desc(
            detail.desc.as_deref(),
            detail.item_title.as_deref(),
            detail.caption.as_deref(),
        ),
        detail.create_time,
        video_author(detail.author.as_ref()),
        build_slide_contents(detail),
    )
}

fn live_author(owner: Option<&LiveUser>, fallback: Option<&LiveUser>) -> Option<Author> {
    let nickname = [owner, fallback]
        .into_iter()
        .flatten()
        .filter_map(|user| user.nickname.as_deref())
        .map(str::trim)
        .find(|name| !name.is_empty())?;

    let mut author = Author::new(nickname);
    if let Some(uid) = [owner, fallback]
        .into_iter()
        .flatten()
        .find_map(LiveUser::uid)
    {
        author = author.with_uid(uid);
    }
    let avatars = collect_url_slices(&[
        owner
            .and_then(|user| user.avatar_thumb.as_ref())
            .and_then(|thumb| thumb.url_list.as_deref()),
        fallback
            .and_then(|user| user.avatar_thumb.as_ref())
            .and_then(|thumb| thumb.url_list.as_deref()),
    ]);
    author = author.with_avatar_candidates(avatars);
    if let Some(signature) = [owner, fallback]
        .into_iter()
        .flatten()
        .filter_map(|user| user.signature.as_deref())
        .map(str::trim)
        .find(|sig| !sig.is_empty())
    {
        author = author.with_description(signature);
    }
    Some(author)
}

fn live_status_label(
    room_status: Option<i32>,
    enter_room_status: Option<i32>,
) -> Option<&'static str> {
    match room_status {
        Some(2) => Some("直播中"),
        Some(4) => Some("未开播"),
        _ => match enter_room_status {
            Some(0) => Some("直播中"),
            Some(2) => Some("未开播"),
            _ => None,
        },
    }
}

/// Builds a [`ParseResult`] from either live response shape.
pub(super) fn build_live_result(
    room: &LiveRoom,
    fallback_user: Option<&LiveUser>,
    enter_room_status: Option<i32>,
) -> ParseResult {
    let title = room
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or("抖音直播");
    let mut result = ParseResult::new(Platform::Douyin).with_title(title);

    if let Some(author) = live_author(room.owner.as_ref(), fallback_user) {
        result = result.with_author(author);
    }

    let cover_urls = collect_urls(
        room.cover
            .as_ref()
            .and_then(|cover| cover.url_list.as_deref()),
    );
    if !cover_urls.is_empty() {
        result.add_content(Content::Image(
            ImageContent::new().with_url_candidates(cover_urls),
        ));
    }

    let status = live_status_label(room.status, enter_room_status);
    let is_offline = status == Some("未开播");
    if let Some(status) = status {
        result.add_extra("status", status);
    }

    if let Some(count) = room.user_count.filter(|&count| count > 0 || !is_offline) {
        result.add_extra("在线观看", format!("{count}人"));
    } else if !is_offline
        && let Some(viewers) = room
            .stats
            .as_ref()
            .and_then(|stats| stats.user_count_str.as_deref())
            .map(str::trim)
            .filter(|val| !val.is_empty() && *val != "0")
    {
        result.add_extra("在线观看", format!("{viewers}人"));
    }

    if let Some(total) = room
        .stats
        .as_ref()
        .and_then(|stats| stats.total_user_str.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty() && *val != "0")
    {
        result.add_extra("累计观看", total);
    }

    result.add_extra("类型", "直播");

    result
}

/// CDN play ratio URLs are optimistically built with; the async layer probes
/// the CDN afterwards and rewrites to a lower ratio when 1080p is not served.
pub(super) const DEFAULT_PLAY_RATIO: &str = "1080p";

/// Builds a Toutiao CDN play URL for a `video_id` (play_addr uri) at `ratio`.
pub(super) fn cdn_play_url(video_id: &str, ratio: &str) -> String {
    format!(
        "{}?video_id={}&ratio={}&line=0",
        super::CDN_VIDEO_PLAY,
        video_id,
        ratio
    )
}

fn assemble_post_result(
    desc: &str,
    create_time: Option<i64>,
    author: Author,
    contents: Vec<Content>,
) -> ParseResult {
    // Strip standalone/trailing hashtags before `split_desc` so a single-line
    // caption followed by `\n#tag` stays body text instead of being promoted to
    // a headline, and a leading `#tag\n标题\n正文` line still splits its title.
    let (cleaned_desc, extracted_tags): (Option<std::borrow::Cow<'_, str>>, Vec<&str>) =
        match strip_text_tags(desc, &[], true, true) {
            StripOutcome::Unchanged => (Some(std::borrow::Cow::Borrowed(desc)), Vec::new()),
            StripOutcome::Stripped { cleaned, tags } => {
                (cleaned.map(std::borrow::Cow::Owned), tags)
            }
        };
    let (title, text) = cleaned_desc
        .as_deref()
        .map(split_desc)
        .unwrap_or((None, None));
    let mut result = ParseResult::new(Platform::Douyin)
        .with_author(author)
        .with_contents(contents)
        .with_tags(extracted_tags);
    // A missing or zero create_time stays unknown rather than becoming 1970.
    if let Some(create_time) = create_time.filter(|&ts| ts > 0) {
        result = result.with_timestamp(create_time);
    }
    if let Some(title) = title {
        result = result.with_title(title);
    }
    if let Some(text) = text {
        result = result.with_text(text);
    }
    result
}

fn push_unique_url(dest: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !dest.iter().any(|existing| existing == trimmed) {
        dest.push(trimmed.to_owned());
    }
}

fn collect_urls(urls: Option<&[String]>) -> Vec<String> {
    collect_url_slices(&[urls])
}

fn collect_url_slices(lists: &[Option<&[String]>]) -> Vec<String> {
    let mut out = Vec::new();
    for url in lists.iter().flatten().copied().flatten() {
        push_unique_url(&mut out, url);
    }
    out
}

/// Durations arrive in milliseconds.
fn whole_seconds(millis: i64) -> u64 {
    (millis / 1000).max(0) as u64
}

fn build_aweme_image_contents(item: &AwemeDetail) -> Vec<Content> {
    let bgm_urls = item
        .music
        .as_ref()
        .map(aweme_music_urls)
        .unwrap_or_default();

    let mut contents = Vec::new();
    if let Some(images) = &item.images {
        for image in images {
            let live_photo = !matches!(image.clip_type, None | Some(2));
            let image_video = live_photo.then_some(image.video.as_ref()).flatten();
            if let Some((image_video, video_urls)) = image_video.and_then(|video| {
                let urls = [video.play_addr_h264.as_ref(), video.play_addr.as_ref()]
                    .into_iter()
                    .flatten()
                    .map(play_address_urls)
                    .find(|urls| !urls.is_empty())?;
                Some((video, urls))
            }) {
                let covers = collect_url_slices(&[
                    image_video
                        .cover_original_scale
                        .as_ref()
                        .and_then(|cover| cover.url_list.as_deref()),
                    image_video
                        .cover
                        .as_ref()
                        .and_then(|cover| cover.url_list.as_deref()),
                    image.url_list.as_deref(),
                ]);
                let mut video = VideoContent::new()
                    .with_url_candidates(video_urls)
                    .with_cover_candidates(covers);
                if let Some(duration) = image_video.duration {
                    video = video.with_duration(whole_seconds(duration));
                }
                if let Some(bgm_url) = bgm_urls.first() {
                    video.audio_url = Some(bgm_url.clone());
                }
                contents.push(Content::Video(video));
            } else {
                let urls = collect_urls(image.url_list.as_deref());
                if !urls.is_empty() {
                    contents.push(Content::Image(
                        ImageContent::new().with_url_candidates(urls),
                    ));
                }
            }
        }
    }

    if !bgm_urls.is_empty()
        && let Some(music) = item.music.as_ref()
    {
        let title = music
            .matched_pgc_sound
            .as_ref()
            .and_then(|sound| sound.title.as_deref())
            .or(music.title.as_deref())
            .unwrap_or("抖音BGM");
        let artist = music
            .matched_pgc_sound
            .as_ref()
            .and_then(|sound| sound.author.as_deref())
            .or(music.author.as_deref());

        let mut audio = AudioContent::new()
            .with_url_candidates(bgm_urls)
            .with_title(title);
        if let Some(artist) = artist {
            audio = audio.with_artist(artist);
        }
        if let Some(duration) = music.duration {
            audio = audio.with_duration(duration);
        }
        contents.push(Content::Audio(audio));
    }

    contents
}

/// Select playable non-original soundtrack URL candidates from the current API
/// shape. Douyin sometimes leaves `play_url.uri` empty and stores the signed
/// URL in the JSON-encoded `extra.original_song_url` field instead.
fn aweme_music_urls(music: &ApiMusic) -> Vec<String> {
    if music.is_original_sound.unwrap_or(false) {
        return Vec::new();
    }

    fn push_http(urls: &mut Vec<String>, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            push_unique_url(urls, trimmed);
        }
    }

    let mut urls = Vec::new();
    if let Some(play) = music.play_url.as_ref() {
        if let Some(list) = play.url_list.as_ref() {
            for url in list {
                push_http(&mut urls, url);
            }
        }
        if let Some(uri) = play.uri.as_deref() {
            push_http(&mut urls, uri);
        }
    }

    if urls.is_empty()
        && let Some(extra) = music.extra.as_deref()
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(extra)
        && let Some(url) = parsed.get("original_song_url").and_then(|v| v.as_str())
    {
        push_http(&mut urls, url);
    }

    urls
}

fn play_address_urls(play: &PlayAddr) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(uri) = play
        .uri
        .as_deref()
        .map(str::trim)
        .filter(|uri| !uri.is_empty())
    {
        urls.push(cdn_play_url(uri, DEFAULT_PLAY_RATIO));
    }
    if let Some(list) = play.url_list.as_deref() {
        for value in list {
            let value = value.trim();
            if let Ok(url) = url::Url::parse(value)
                && matches!(url.scheme(), "http" | "https")
                && url.has_host()
            {
                push_unique_url(&mut urls, value);
            }
        }
    }
    urls
}

fn build_aweme_video_contents(item: &AwemeDetail) -> Vec<Content> {
    let mut contents = Vec::new();
    if let Some(video) = &item.video {
        let video_urls = video
            .play_addr
            .as_ref()
            .map(play_address_urls)
            .unwrap_or_default();
        if !video_urls.is_empty() {
            let covers = collect_url_slices(&[
                video
                    .cover_original_scale
                    .as_ref()
                    .and_then(|cover| cover.url_list.as_deref()),
                video
                    .cover
                    .as_ref()
                    .and_then(|cover| cover.url_list.as_deref()),
            ]);
            let duration = video.duration.map(whole_seconds);

            let mut video = VideoContent::new()
                .with_url_candidates(video_urls)
                .with_cover_candidates(covers);
            if let Some(duration) = duration {
                video = video.with_duration(duration);
            }
            contents.push(Content::Video(video));
        }
    }
    contents
}

fn build_router_item_contents(item: &VideoItem) -> Vec<Content> {
    let mut contents = Vec::new();

    if let Some(images) = &item.images {
        contents.extend(images.iter().filter_map(|image| {
            let urls = collect_urls(image.url_list.as_deref());
            (!urls.is_empty())
                .then(|| Content::Image(ImageContent::new().with_url_candidates(urls)))
        }));
    }

    if contents.is_empty()
        && let Some(video_info) = item.video.as_ref()
    {
        let mut video_urls = Vec::new();
        for url in collect_urls(
            video_info
                .play_addr
                .as_ref()
                .and_then(|play| play.url_list.as_deref()),
        ) {
            push_unique_url(&mut video_urls, &url.replace("playwm", "play"));
        }
        if !video_urls.is_empty() {
            let cover_urls = collect_urls(
                video_info
                    .cover
                    .as_ref()
                    .and_then(|cover| cover.url_list.as_deref()),
            );
            let duration = video_info.duration.map(whole_seconds);

            let mut video = VideoContent::new()
                .with_url_candidates(video_urls)
                .with_cover_candidates(cover_urls);
            if let Some(duration) = duration {
                video = video.with_duration(duration);
            }
            contents.push(Content::Video(video));
        }
    }

    contents
}

fn build_slide_contents(detail: &SlideDetail) -> Vec<Content> {
    let mut contents = Vec::new();

    if let Some(images) = &detail.images {
        for slide in images {
            let play_urls = collect_urls(
                slide
                    .video
                    .as_ref()
                    .and_then(|video| video.play_addr.as_ref())
                    .and_then(|play| play.url_list.as_deref()),
            );
            let image_urls = collect_urls(slide.url_list.as_deref());
            if !play_urls.is_empty() {
                let video = VideoContent::new()
                    .with_url_candidates(play_urls)
                    .with_cover_candidates(image_urls);
                contents.push(Content::Video(video));
            } else if !image_urls.is_empty() {
                contents.push(Content::Image(
                    ImageContent::new().with_url_candidates(image_urls),
                ));
            }
        }
    }

    contents
}

#[cfg(test)]
mod tests {
    use super::super::api::ApiResponse;
    use super::*;

    #[test]
    fn aweme_image_result_keeps_static_and_animated_slides_plus_bgm() {
        let json = r#"{
            "aweme_detail": {
                "aweme_type": 0,
                "desc": "标题\n正文",
                "create_time": 123,
                "share_url": "https://www.douyin.com/note/123?from=share",
                "author": {
                    "uid": "author-id",
                    "nickname": "作者",
                    "signature": "作者签名",
                    "avatar_thumb": {"url_list": ["avatar.jpg"]}
                },
                "images": [
                    {"clip_type": 2, "url_list": ["image-1.jpg"]},
                    {
                        "clip_type": 4,
                        "url_list": ["cover.jpg"],
                        "video": {
                            "play_addr": {"uri": "slide-video-uri"},
                            "cover": {"url_list": ["video-cover.jpg"]},
                            "duration": 9000
                        }
                    },
                    {
                        "clip_type": 4,
                        "url_list": ["h264-cover.jpg"],
                        "video": {"play_addr_h264": {"uri": "h264-only-uri"}}
                    }
                ],
                "music": {
                    "title": "BGM",
                    "author": "歌手",
                    "duration": 60,
                    "is_original_sound": false,
                    "play_url": {"uri": ""},
                    "extra": "{\"original_song_url\":\"https://audio.example/bgm.mp3\"}"
                }
            }
        }"#;
        let data: ApiResponse = serde_json::from_str(json).unwrap();
        let detail = data.aweme_detail.unwrap();

        let result = build_aweme_result(&detail);
        assert_eq!(result.contents.len(), 4);
        assert!(matches!(result.contents[0], Content::Image(_)));

        let Content::Video(video) = &result.contents[1] else {
            panic!("expected animated slide video");
        };
        assert!(video.url.as_deref().unwrap().contains("slide-video-uri"));
        assert_eq!(video.cover.as_deref(), Some("video-cover.jpg"));
        assert_eq!(video.duration, Some(9));
        assert_eq!(
            video.audio_url.as_deref(),
            Some("https://audio.example/bgm.mp3")
        );

        // A live photo with only an H.264 stream, and the image as its cover.
        let Content::Video(h264) = &result.contents[2] else {
            panic!("expected the H.264-only live photo");
        };
        assert!(h264.url.as_deref().unwrap().contains("h264-only-uri"));
        assert_eq!(h264.cover.as_deref(), Some("h264-cover.jpg"));

        let Content::Audio(audio) = &result.contents[3] else {
            panic!("expected bgm audio");
        };
        assert_eq!(audio.title.as_deref(), Some("BGM"));
        assert_eq!(audio.artist.as_deref(), Some("歌手"));
        assert_eq!(audio.duration, Some(60));
    }

    #[test]
    fn aweme_preserves_backup_urls_for_avatar_images_covers_and_audio() {
        let json = r#"{
            "aweme_detail": {
                "aweme_type": 0,
                "desc": "多 CDN 候选",
                "author": {
                    "nickname": "作者",
                    "avatar_thumb": {"url_list": ["https://p3.douyinpic.com/av.jpg", "https://p11.douyinpic.com/av.jpg"]}
                },
                "images": [
                    {
                        "clip_type": 2,
                        "url_list": [
                            "https://p3.douyinpic.com/img1.webp",
                            "https://p11.douyinpic.com/img1.webp",
                            "https://p3.douyinpic.com/img1.webp"
                        ]
                    },
                    {
                        "clip_type": 4,
                        "url_list": ["https://p6.douyinpic.com/fallback-cover.jpg"],
                        "video": {
                            "play_addr": {
                                "uri": "live-photo-uri",
                                "url_list": ["https://v26.douyinvod.com/lp.mp4"]
                            },
                            "cover_original_scale": {
                                "url_list": ["https://p3.douyinpic.com/orig.jpg", "https://p11.douyinpic.com/orig.jpg"]
                            },
                            "cover": {
                                "url_list": ["https://p9.douyinpic.com/cover.jpg"]
                            }
                        }
                    }
                ],
                "music": {
                    "title": "BGM",
                    "is_original_sound": false,
                    "play_url": {
                        "url_list": [
                            "https://sf3.douyinstatic.com/bgm.mp3",
                            "https://sf11.douyinstatic.com/bgm.mp3"
                        ]
                    }
                }
            }
        }"#;
        let data: ApiResponse = serde_json::from_str(json).unwrap();
        let result = build_aweme_result(&data.aweme_detail.unwrap());

        let author = result.author.as_ref().unwrap();
        assert_eq!(
            author.avatar_url_candidates(),
            [
                "https://p3.douyinpic.com/av.jpg",
                "https://p11.douyinpic.com/av.jpg",
            ]
        );

        let Content::Image(img) = &result.contents[0] else {
            panic!("expected static image");
        };
        assert_eq!(
            img.url_candidates(),
            [
                "https://p3.douyinpic.com/img1.webp",
                "https://p11.douyinpic.com/img1.webp",
            ]
        );

        let Content::Video(video) = &result.contents[1] else {
            panic!("expected live photo video");
        };
        assert_eq!(video.backup_urls, ["https://v26.douyinvod.com/lp.mp4"]);
        assert_eq!(
            video.cover_url_candidates(),
            [
                "https://p3.douyinpic.com/orig.jpg",
                "https://p11.douyinpic.com/orig.jpg",
                "https://p9.douyinpic.com/cover.jpg",
                "https://p6.douyinpic.com/fallback-cover.jpg",
            ]
        );

        let Content::Audio(audio) = &result.contents[2] else {
            panic!("expected bgm audio");
        };
        assert_eq!(
            audio.url_candidates(),
            [
                "https://sf3.douyinstatic.com/bgm.mp3",
                "https://sf11.douyinstatic.com/bgm.mp3",
            ]
        );
    }

    #[test]
    fn negative_durations_become_zero() {
        let detail: AwemeDetail = serde_json::from_str(
            r#"{"video": {"duration": -1000, "play_addr": {"uri": "video-uri"}}}"#,
        )
        .unwrap();
        let share_page: VideoItem = serde_json::from_str(
            r#"{"video": {"duration": -1000, "play_addr": {"url_list": ["https://a.example/v"]}}}"#,
        )
        .unwrap();
        for result in [
            build_aweme_result(&detail),
            build_router_item_result(&share_page),
        ] {
            let [Content::Video(video)] = result.contents.as_slice() else {
                panic!("expected one video: {:?}", result.contents);
            };
            assert_eq!(video.duration, Some(0));
        }
    }

    #[test]
    fn assemble_post_strips_hashtag_lines_before_headline_split() {
        let single = assemble_post_result(
            "测试视频描述\n#抖音 #搞笑",
            None,
            Author::new("作者"),
            Vec::new(),
        );
        assert_eq!(single.title, None);
        assert_eq!(single.text.as_deref(), Some("测试视频描述"));
        assert_eq!(single.tags, vec!["抖音", "搞笑"]);

        let leading = assemble_post_result(
            "#抖音\n标题行\n正文内容",
            None,
            Author::new("作者"),
            Vec::new(),
        );
        assert_eq!(leading.title.as_deref(), Some("标题行"));
        assert_eq!(leading.text.as_deref(), Some("正文内容"));
        assert_eq!(leading.tags, vec!["抖音"]);
    }
}
