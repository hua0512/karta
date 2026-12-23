use karta_core::Platform;
use karta_core::data::tags::normalize_result_tags_with_hints;
use karta_core::data::{Author, Content, ImageContent, ParseResult, VideoContent};
use karta_core::error::{ParserError, Result};

use super::caption::decode_topic_markup;

pub(super) fn build_from_explore_data(
    data: &serde_json::Value,
    note_id: &str,
) -> Result<ParseResult> {
    let note = data
        .pointer("/note/noteDetailMap")
        .and_then(|map| map.as_object())
        .and_then(|map| map.get(note_id))
        .and_then(|note| note.get("note"))
        .ok_or_else(|| ParserError::ContentNotFound("Note data not found".to_string()))?;

    build_result_from_note(note)
}

pub(super) fn build_from_discovery_data(data: &serde_json::Value) -> Result<ParseResult> {
    let note_data = data
        .pointer("/noteData/data/noteData")
        .ok_or_else(|| ParserError::ContentNotFound("Discovery note data not found".to_string()))?;
    let preload_data = data.pointer("/noteData/normalNotePreloadData");

    build_result_from_discovery(note_data, preload_data)
}

fn build_result_from_note(note: &serde_json::Value) -> Result<ParseResult> {
    let desc = string_field(note, "desc").unwrap_or_default().to_owned();

    let mut result = ParseResult::new(Platform::Xiaohongshu)
        .with_author(author_from_user(note.get("user"), "nickname"))
        .with_contents(collect_explore_contents(note));
    if let Some(title) = string_field(note, "title") {
        result = result.with_title(title);
    }
    if let Some(timestamp) = timestamp_seconds(note) {
        result = result.with_timestamp(timestamp);
    }

    add_description_and_metadata(&mut result, &desc, note);

    Ok(result)
}

fn build_result_from_discovery(
    note_data: &serde_json::Value,
    preload_data: Option<&serde_json::Value>,
) -> Result<ParseResult> {
    let desc = string_field(note_data, "desc")
        .unwrap_or_default()
        .to_owned();

    let mut result = ParseResult::new(Platform::Xiaohongshu)
        .with_author(author_from_user(note_data.get("user"), "nickName"))
        .with_contents(collect_discovery_contents(note_data, preload_data));
    if let Some(title) = string_field(note_data, "title") {
        result = result.with_title(title);
    }
    if let Some(timestamp) = timestamp_seconds(note_data) {
        result = result.with_timestamp(timestamp);
    }

    add_description_and_metadata(&mut result, &desc, note_data);

    Ok(result)
}

fn author_from_user(user: Option<&serde_json::Value>, name_key: &str) -> Author {
    let field = |key| user.and_then(|user| string_field(user, key));
    let mut author = Author::new(field(name_key).unwrap_or("小红书用户"));
    if let Some(avatar_url) = field("avatar") {
        author = author.with_avatar(avatar_url);
    }
    author
}

fn collect_explore_contents(note: &serde_json::Value) -> Vec<Content> {
    let mut contents = Vec::new();
    let note_type = string_field(note, "type").unwrap_or_default();

    if note_type == "video"
        && let Some(stream) = note.pointer("/video/media/stream")
        && let Some((video_url, stream_duration)) = best_stream(stream)
    {
        let mut video = VideoContent::new().with_url(video_url);
        if let Some(cover) = note
            .get("imageList")
            .and_then(|images| images.as_array())
            .and_then(|images| images.first())
            .and_then(|image| string_field(image, "urlDefault"))
        {
            video = video.with_cover(cover);
        }
        if let Some(duration) = stream_duration.or_else(|| video_duration_secs(note.get("video"))) {
            video = video.with_duration(duration);
        }
        contents.push(Content::Video(video));
    }

    if contents.is_empty()
        && let Some(images) = note.get("imageList").and_then(|value| value.as_array())
    {
        contents.extend(images.iter().filter_map(|image| {
            string_field(image, "urlSizeLarge")
                .or_else(|| string_field(image, "urlDefault"))
                .map(|url| Content::Image(ImageContent::new().with_url(url)))
        }));
    }

    contents
}

fn collect_discovery_contents(
    note_data: &serde_json::Value,
    preload_data: Option<&serde_json::Value>,
) -> Vec<Content> {
    let mut contents = Vec::new();
    let note_type = string_field(note_data, "type").unwrap_or_default();

    if note_type == "video"
        && let Some(video) = note_data.get("video")
        && let Some((video_url, stream_duration)) = string_field(video, "url")
            .map(|url| (url, None))
            .or_else(|| video.pointer("/media/stream").and_then(best_stream))
    {
        let mut video_content = VideoContent::new().with_url(video_url);
        if let Some(cover) = discovery_cover_url(note_data, preload_data) {
            video_content = video_content.with_cover(cover);
        }
        if let Some(duration) = stream_duration.or_else(|| video_duration_secs(Some(video))) {
            video_content = video_content.with_duration(duration);
        }
        contents.push(Content::Video(video_content));
    }

    if contents.is_empty() {
        contents.extend(
            discovery_image_urls(note_data, preload_data)
                .into_iter()
                .map(|url| Content::Image(ImageContent::new().with_url(url))),
        );
    }

    contents
}

fn discovery_image_urls(
    note_data: &serde_json::Value,
    preload_data: Option<&serde_json::Value>,
) -> Vec<String> {
    let preload_images = preload_data
        .and_then(|preload| preload.get("imagesList"))
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let note_images = note_data
        .get("imageList")
        .and_then(|value| value.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let count = preload_images.len().max(note_images.len());
    (0..count)
        .filter_map(|index| {
            preload_images
                .get(index)
                .and_then(discovery_image_url)
                .or_else(|| note_images.get(index).and_then(discovery_image_url))
                .map(str::to_owned)
        })
        .collect()
}

fn discovery_image_url(image: &serde_json::Value) -> Option<&str> {
    string_field(image, "urlSizeLarge")
        .or_else(|| string_field(image, "url"))
        .or_else(|| string_field(image, "urlDefault"))
        .or_else(|| {
            image
                .get("infoList")
                .and_then(|value| value.as_array())
                .and_then(|infos| {
                    infos
                        .iter()
                        .find(|info| string_field(info, "imageScene") == Some("H5_DTL"))
                        .or_else(|| infos.first())
                })
                .and_then(|info| string_field(info, "url"))
        })
}

fn best_stream(stream: &serde_json::Value) -> Option<(&str, Option<u64>)> {
    const PREFERRED_GROUPS: [&str; 6] = ["h265", "h264", "av1", "h266", "EF5", "EF4"];
    let groups = stream.as_object()?;

    PREFERRED_GROUPS
        .into_iter()
        .filter_map(|name| groups.get(name))
        .chain(
            groups
                .iter()
                .filter(|(name, _)| !PREFERRED_GROUPS.contains(&name.as_str()))
                .map(|(_, group)| group),
        )
        .filter_map(|group| group.as_array())
        .flatten()
        .find_map(|entry| {
            let url = string_field(entry, "masterUrl")?;
            let duration = entry.get("duration").and_then(duration_millis_to_secs);
            Some((url, duration))
        })
}

fn video_duration_secs(video: Option<&serde_json::Value>) -> Option<u64> {
    let video = video?;
    video
        .pointer("/capa/duration")
        .and_then(duration_secs_value)
        .or_else(|| {
            video
                .pointer("/media/video/duration")
                .and_then(duration_secs_value)
        })
        .or_else(|| video.get("duration").and_then(duration_secs_value))
}

fn duration_millis_to_secs(value: &serde_json::Value) -> Option<u64> {
    let ms = value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| v.round() as u64)
        })
        .filter(|&v| v > 0)?;
    Some((ms / 1000).max(1))
}

fn duration_secs_value(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| v.round() as u64)
        })
        .filter(|&v| v > 0)
}

fn discovery_cover_url<'a>(
    note_data: &'a serde_json::Value,
    preload_data: Option<&'a serde_json::Value>,
) -> Option<&'a str> {
    preload_data
        .and_then(|preload| preload.get("imagesList"))
        .and_then(|images| images.as_array())
        .and_then(|images| images.first())
        .and_then(discovery_image_url)
        .or_else(|| {
            note_data
                .get("imageList")
                .and_then(|images| images.as_array())
                .and_then(|images| images.first())
                .and_then(discovery_image_url)
        })
}

fn add_description_and_metadata(result: &mut ParseResult, desc: &str, note: &serde_json::Value) {
    for tag in extract_note_tags(note) {
        result.add_tag(tag);
    }
    let (decoded_desc, markup_hints) = decode_topic_markup(desc, &result.tags);
    if !decoded_desc.is_empty() {
        let text = decoded_desc.into_owned();
        result.contents.push(Content::Text(text.clone()));
        result.text = Some(text);
    }
    let hint_refs: Vec<&str> = markup_hints.iter().map(String::as_str).collect();
    normalize_result_tags_with_hints(result, &hint_refs);
    add_common_metadata(result, note);
}

fn extract_note_tags(note: &serde_json::Value) -> Vec<&str> {
    let Some(tags) = note.get("tagList").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    tags.iter()
        .filter_map(|tag| string_field(tag, "name"))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

fn add_common_metadata(result: &mut ParseResult, note: &serde_json::Value) {
    if let Some(interact_info) = note.get("interactInfo") {
        for (key, label) in [
            ("likedCount", "点赞"),
            ("collectedCount", "收藏"),
            ("commentCount", "评论"),
            ("shareCount", "分享"),
        ] {
            if let Some(value) = string_field(interact_info, key) {
                result.add_extra(label, value);
            }
        }
    }

    if let Some(ip_location) = string_field(note, "ipLocation") {
        result.add_extra("IP属地", ip_location);
    }
}

fn timestamp_seconds(note: &serde_json::Value) -> Option<i64> {
    note.get("time")
        .and_then(|value| value.as_i64())
        .map(|time| time / 1000)
}

/// Non-empty string field.
fn string_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_result_keeps_note_images_when_preload_has_only_cover() {
        let data = serde_json::json!({
            "noteData": {
                "data": {
                    "noteData": {
                        "title": "Discovery title",
                        "type": "normal",
                        "user": {"nickName": "Mobile Author"},
                        "imageList": [
                            {"url": "https://example.com/watermarked-cover.jpg"},
                            {"url": "https://example.com/slide2.jpg"},
                            {"infoList": [
                                {"imageScene": "H5_PRV", "url": "https://example.com/slide3-preview.jpg"},
                                {"imageScene": "H5_DTL", "url": "https://example.com/slide3-detail.jpg"}
                            ]}
                        ]
                    }
                },
                "normalNotePreloadData": {
                    "imagesList": [{"urlSizeLarge": "https://example.com/preload-cover.jpg"}]
                }
            }
        });

        let result = build_from_discovery_data(&data).unwrap();
        let urls = result
            .images()
            .into_iter()
            .filter_map(|image| image.url.as_deref())
            .collect::<Vec<_>>();

        assert_eq!(
            urls,
            vec![
                "https://example.com/preload-cover.jpg",
                "https://example.com/slide2.jpg",
                "https://example.com/slide3-detail.jpg"
            ]
        );
    }

    #[test]
    fn empty_strings_count_as_missing() {
        let images = serde_json::json!([
            {"urlSizeLarge": "", "urlDefault": "https://example.com/1.jpg"},
            {"urlSizeLarge": "", "urlDefault": ""}
        ]);
        let explore = serde_json::json!({
            "note": {"noteDetailMap": {"n1": {"note": {
                "title": "",
                "type": "normal",
                "user": {"nickname": "", "avatar": ""},
                "imageList": images
            }}}}
        });
        let discovery = serde_json::json!({
            "noteData": {"data": {"noteData": {
                "title": "",
                "type": "normal",
                "user": {"nickName": "", "avatar": ""},
                "imageList": images
            }}}
        });

        for result in [
            build_from_explore_data(&explore, "n1").unwrap(),
            build_from_discovery_data(&discovery).unwrap(),
        ] {
            assert_eq!(result.title, None);
            let author = result.author.as_ref().unwrap();
            assert_eq!(author.name, "小红书用户");
            assert_eq!(author.avatar, None);
            let [Content::Image(image)] = result.contents.as_slice() else {
                panic!("expected one image: {:?}", result.contents);
            };
            assert_eq!(image.url.as_deref(), Some("https://example.com/1.jpg"));
        }
    }

    #[test]
    fn explore_and_discovery_videos_extract_duration_in_seconds() {
        let explore = serde_json::json!({
            "note": {
                "noteDetailMap": {
                    "n1": {
                        "note": {
                            "type": "video",
                            "title": "Explore video",
                            "user": {"nickname": "Author"},
                            "video": {
                                "media": {
                                    "stream": {
                                        "h265": [{"masterUrl": "https://example.com/v.mp4", "duration": 23400}]
                                    }
                                }
                            },
                            "imageList": [{"urlDefault": "https://example.com/cover.jpg"}]
                        }
                    }
                }
            }
        });
        let explore_res = build_from_explore_data(&explore, "n1").unwrap();
        let Some(Content::Video(video)) = explore_res.contents.first() else {
            panic!("expected explore video");
        };
        assert_eq!(video.duration, Some(23));

        let discovery = serde_json::json!({
            "noteData": {
                "data": {
                    "noteData": {
                        "type": "video",
                        "title": "Discovery video",
                        "user": {"nickName": "Author"},
                        "video": {
                            "url": "https://example.com/direct.mp4",
                            "capa": {"duration": 51}
                        }
                    }
                }
            }
        });
        let discovery_res = build_from_discovery_data(&discovery).unwrap();
        let Some(Content::Video(video)) = discovery_res.contents.first() else {
            panic!("expected discovery video");
        };
        assert_eq!(video.duration, Some(51));
    }

    #[test]
    fn tag_only_desc_omits_body_text_and_keeps_tag_pills() {
        let discovery = serde_json::json!({
            "noteData": {
                "data": {
                    "noteData": {
                        "type": "video",
                        "title": "代入其他鱼很绝望了，但这把哨兵鱼也冤得很",
                        "desc": "#海缸[话题]# #海参[话题]# #哨兵鱼[话题]# #搞笑[话题]# #养鱼日记[话题]#",
                        "user": {"nickName": "冲浪少女杨美丽"},
                        "video": {
                            "url": "https://example.com/fish.mp4",
                            "capa": {"duration": 77}
                        },
                        "tagList": [
                            {"id": "1", "name": "海缸", "type": "topic"},
                            {"id": "2", "name": "海参", "type": "topic"},
                            {"id": "3", "name": "哨兵鱼", "type": "topic"},
                            {"id": "4", "name": "搞笑", "type": "topic"},
                            {"id": "5", "name": "养鱼日记", "type": "topic"}
                        ]
                    }
                }
            }
        });

        let result = build_from_discovery_data(&discovery).unwrap();
        assert_eq!(result.text, None);
        assert!(
            !result
                .contents
                .iter()
                .any(|content| matches!(content, Content::Text(_))),
            "tag-only description should not emit a duplicate Content::Text"
        );
        assert_eq!(
            result.tags,
            vec!["海缸", "海参", "哨兵鱼", "搞笑", "养鱼日记"]
        );
        assert!(!result.extra.contains_key("标签"));
    }

    #[test]
    fn explore_desc_normalizes_inline_topics_and_merges_stripped_tags() {
        let explore = serde_json::json!({
            "note": {
                "noteDetailMap": {
                    "n1": {
                        "note": {
                            "type": "normal",
                            "title": "成都探店",
                            "desc": "今天去 #成都[话题]# 吃火锅\n#美食[话题]# #夜宵[话题]#",
                            "user": {"nickname": "吃货"},
                            "tagList": [
                                {"id": "1", "name": "成都", "type": "topic"},
                                {"id": "2", "name": "美食", "type": "topic"}
                            ]
                        }
                    }
                }
            }
        });

        let result = build_from_explore_data(&explore, "n1").unwrap();
        assert_eq!(result.text.as_deref(), Some("今天去 #成都 吃火锅"));
        assert!(
            matches!(result.contents.as_slice(), [Content::Text(text)] if text == "今天去 #成都 吃火锅")
        );
        assert_eq!(result.tags, vec!["成都", "美食", "夜宵"]);
    }

    #[test]
    fn unspaced_inline_xhs_topics_and_emojis_keep_prose_intact() {
        for (desc, expected_text, expected_tags) in [
            ("#成都[话题]#真好玩", Some("#成都 真好玩"), vec!["成都"]),
            (
                "周末计划\n今天去#成都[话题]#吃火锅",
                Some("周末计划\n今天去#成都 吃火锅"),
                vec!["成都"],
            ),
            (
                "#成都[笑哭R]#火锅[话题]#",
                Some("#成都[笑哭R]"),
                vec!["成都", "火锅"],
            ),
            ("#海缸[话题]##海参[话题]#", None, vec!["海缸", "海参"]),
        ] {
            let explore = serde_json::json!({
                "note": {
                    "noteDetailMap": {
                        "n1": {
                            "note": {
                                "type": "normal",
                                "title": "测试",
                                "desc": desc,
                                "user": {"nickname": "测试用户"},
                                "tagList": expected_tags
                                    .iter()
                                    .map(|name| serde_json::json!({"id": name, "name": name, "type": "topic"}))
                                    .collect::<Vec<_>>()
                            }
                        }
                    }
                }
            });
            let result = build_from_explore_data(&explore, "n1").unwrap();
            assert_eq!(result.text.as_deref(), expected_text, "{desc}");
            assert_eq!(result.tags, expected_tags, "{desc}");
        }
    }
}
