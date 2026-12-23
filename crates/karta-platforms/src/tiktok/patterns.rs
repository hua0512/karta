use std::sync::LazyLock;

use karta_core::parser::RegisteredPattern;
use karta_core::patterns;

/// A video or photo page on TikTok itself, whatever the path before
/// `/video/` or `/photo/`.
pub(super) static POST_URL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^https?://(?:[a-z0-9-]+\.)*tiktok\.com/(?:[^?#]*/)?(video|photo)/([0-9]+)")
        .expect("valid tiktok post url regex")
});

pub(super) fn registered_patterns() -> Vec<RegisteredPattern> {
    patterns![
        "tiktok_short" => r"(?:vm|vt)\.tiktok\.com/[A-Za-z0-9\._\?%&+\-=/#@]+",
        "tiktok_share" => r"(?:www\.)?tiktok\.com/t/[A-Za-z0-9]+/?",
        "tiktok"       => r"(?:www\.)?tiktok\.com/@[^/\s]+/video/([0-9]+)",
        "tiktok_photo" => r"(?:www\.)?tiktok\.com/@[^/\s]+/photo/([0-9]+)",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_links_need_ascii_digits_and_an_unbroken_path() {
        for text in [
            "https://www.tiktok.com/@user/video/٧٤٧٢٥٨٤",
            "https://www.tiktok.com/@user/photo/٧٤٧٢٥٨٤",
            "https://www.tiktok.com/@user 看看 example.com/video/7472584144510373125",
        ] {
            assert!(
                registered_patterns()
                    .iter()
                    .all(|pattern| !pattern.regex.is_match(text)),
                "{text}"
            );
        }
    }
}
