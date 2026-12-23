use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(super) struct WeiboResponse {
    /// Why there is no `data`.
    pub(super) msg: Option<String>,
    pub(super) data: Option<WeiboData>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WeiboData {
    pub(super) bid: Option<String>,
    pub(super) text: Option<String>,
    /// Like `Mon Oct 21 18:30:00 +0800 2024`.
    pub(super) created_at: Option<String>,
    pub(super) user: Option<WeiboUser>,
    pub(super) page_info: Option<PageInfo>,
    pub(super) pics: Option<Vec<WeiboPic>>,
    pub(super) retweeted_status: Option<Box<WeiboData>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WeiboUser {
    pub(super) screen_name: Option<String>,
    pub(super) profile_image_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PageInfo {
    #[serde(rename = "type")]
    pub(super) page_type: Option<String>,
    pub(super) media_info: Option<MediaInfo>,
    #[serde(default, deserialize_with = "deserialize_opt_page_pic")]
    pub(super) page_pic: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_map")]
    pub(super) urls: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct MediaInfo {
    pub(super) stream_url: Option<String>,
    pub(super) stream_url_hd: Option<String>,
    pub(super) mp4_hd_url: Option<String>,
    pub(super) mp4_sd_url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_duration_secs")]
    pub(super) duration: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WeiboPic {
    pub(super) large: Option<PicInfo>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PicInfo {
    pub(super) url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ArticleResponse {
    pub(super) msg: Option<String>,
    pub(super) data: Option<ArticleData>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ArticleData {
    pub(super) url: Option<String>,
    pub(super) title: Option<String>,
    pub(super) content: Option<String>,
    pub(super) userinfo: Option<ArticleUserInfo>,
    pub(super) create_at_unix: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ArticleUserInfo {
    pub(super) screen_name: Option<String>,
    pub(super) profile_image_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FidResponse {
    pub(super) data: Option<FidData>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FidData {
    #[serde(rename = "Component_Play_Playinfo")]
    pub(super) play_info: Option<FidPlayInfo>,
    #[serde(rename = "Component_Reward")]
    pub(super) reward: Option<FidReward>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FidPlayInfo {
    pub(super) title: Option<String>,
    pub(super) text: Option<String>,
    pub(super) cover_image: Option<String>,
    pub(super) stream_url: Option<String>,
    pub(super) real_date: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_duration_secs")]
    pub(super) duration_time: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_duration_secs")]
    pub(super) duration: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_string_map")]
    pub(super) urls: Option<BTreeMap<String, String>>,
    pub(super) reward: Option<FidReward>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FidReward {
    pub(super) user: Option<FidUser>,
}

#[derive(Debug, Deserialize)]
pub(super) struct FidUser {
    pub(super) name: Option<String>,
    pub(super) screen_name: Option<String>,
    pub(super) profile_image_url: Option<String>,
    pub(super) description: Option<String>,
}

/// Deserialize Weibo `page_info.page_pic`, which may be either a plain image
/// URL string or an object containing a `url` field (e.g. `{ "url": "...", "width": ... }`).
/// Unrecognized or blank values become `None` instead of failing the whole response.
fn deserialize_opt_page_pic<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_page_pic_value))
}

fn parse_page_pic_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(raw) => non_empty_trimmed(raw),
        serde_json::Value::Object(map) => map
            .get("url")
            .and_then(serde_json::Value::as_str)
            .and_then(non_empty_trimmed),
        _ => None,
    }
}

/// Deserialize a map of string values (such as Weibo `urls` maps), ignoring
/// null/blank/non-string entries or unexpected container shapes (such as `[]`).
fn deserialize_opt_string_map<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(serde_json::Value::Object(map)) = value else {
        return Ok(None);
    };

    let entries: BTreeMap<String, String> = map
        .into_iter()
        .filter_map(|(key, val)| {
            let url = val.as_str().and_then(non_empty_trimmed)?;
            Some((key, url))
        })
        .collect();

    Ok((!entries.is_empty()).then_some(entries))
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Deserialize a video duration field that Weibo may return as seconds
/// (`233.755` or `"67"`), or as a clock string (`"03:53"`, `"1:02:03"`).
/// Unrecognized values become `None` instead of failing the whole response.
fn deserialize_opt_duration_secs<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(parse_duration_value))
}

fn parse_duration_value(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(num) => {
            if let Some(secs) = num.as_u64() {
                (secs > 0).then_some(secs)
            } else {
                parse_duration_f64(num.as_f64()?)
            }
        }
        serde_json::Value::String(raw) => parse_duration_str(raw),
        _ => None,
    }
}

fn parse_duration_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        return parse_duration_f64(secs);
    }

    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [mins, secs] => {
            let mins = parse_ascii_u64(mins)?;
            let secs = parse_non_negative_f64(secs)?;
            let base = mins.checked_mul(60)?;
            parse_duration_f64(base as f64 + secs)
        }
        [hours, mins, secs] => {
            let hours = parse_ascii_u64(hours)?;
            let mins = parse_ascii_u64(mins)?;
            let secs = parse_non_negative_f64(secs)?;
            let base = hours
                .checked_mul(3600)?
                .checked_add(mins.checked_mul(60)?)?;
            parse_duration_f64(base as f64 + secs)
        }
        _ => None,
    }
}

fn parse_ascii_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_non_negative_f64(raw: &str) -> Option<f64> {
    if raw.is_empty() || raw.starts_with(['+', '-']) {
        return None;
    }
    raw.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn parse_duration_f64(value: f64) -> Option<u64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    Some((value.round() as u64).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fid_play_info_deserializes_numeric_and_clock_string_durations() {
        let info: FidPlayInfo = serde_json::from_str(
            r#"{
                "duration_time": 233.755,
                "duration": "03:53"
            }"#,
        )
        .expect("real Weibo FID play info payload");
        assert_eq!(info.duration_time, Some(234));
        assert_eq!(info.duration, Some(233));

        let hhmmss: FidPlayInfo = serde_json::from_str(r#"{"duration": "01:02:03"}"#).unwrap();
        assert_eq!(hhmmss.duration_time, None);
        assert_eq!(hhmmss.duration, Some(3723));

        let numeric_str: FidPlayInfo = serde_json::from_str(r#"{"duration": "45.6"}"#).unwrap();
        assert_eq!(numeric_str.duration, Some(46));

        let short_clip: FidPlayInfo = serde_json::from_str(r#"{"duration_time": 0.3}"#).unwrap();
        assert_eq!(short_clip.duration_time, Some(1));

        for invalid in [
            r#"{"duration": 0, "duration_time": 0}"#,
            r#"{"duration": "00:00"}"#,
            r#"{"duration": "unknown", "duration_time": "bad"}"#,
            r#"{"duration": {"nested": 1}, "duration_time": [-1]}"#,
        ] {
            let parsed: FidPlayInfo =
                serde_json::from_str(invalid).expect("unexpected duration shape must not fail");
            assert_eq!(parsed.duration, None, "{invalid}");
            assert_eq!(parsed.duration_time, None, "{invalid}");
        }
    }

    #[test]
    fn page_info_deserializes_variant_and_malformed_fields() {
        let parsed: PageInfo = serde_json::from_str(
            r#"{
                "page_pic": { "url": "https://wx1.sinaimg.cn/orj480/cover.jpg" },
                "urls": {
                    "mp4_720p_mp4": "  https://f.video.weibocdn.com/720p.mp4  ",
                    "mp4_ld_mp4": null,
                    "empty": "   ",
                    "bad": 123
                }
            }"#,
        )
        .expect("object page_pic with mixed urls");
        assert_eq!(
            parsed.page_pic.as_deref(),
            Some("https://wx1.sinaimg.cn/orj480/cover.jpg")
        );
        assert_eq!(
            parsed.urls,
            Some(BTreeMap::from([(
                "mp4_720p_mp4".to_string(),
                "https://f.video.weibocdn.com/720p.mp4".to_string(),
            )]))
        );

        let string_pic: PageInfo =
            serde_json::from_str(r#"{"page_pic": "https://wx1.sinaimg.cn/orj480/str.jpg"}"#)
                .expect("string page_pic");
        assert_eq!(
            string_pic.page_pic.as_deref(),
            Some("https://wx1.sinaimg.cn/orj480/str.jpg")
        );

        for invalid in [
            r#"{"page_pic": "", "urls": []}"#,
            r#"{"page_pic": {}, "urls": {}}"#,
            r#"{"page_pic": {"url": "  "}, "urls": {"a": ""}}"#,
            r#"{"page_pic": [], "urls": "not-a-map"}"#,
            r#"{"page_pic": 42, "urls": null}"#,
        ] {
            let parsed: PageInfo =
                serde_json::from_str(invalid).expect("unexpected page_info shape must not fail");
            assert_eq!(parsed.page_pic, None, "{invalid}");
            assert_eq!(parsed.urls, None, "{invalid}");
        }
    }
}
