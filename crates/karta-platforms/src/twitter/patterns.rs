use karta_core::parser::RegisteredPattern;
use karta_core::patterns;

pub(super) fn registered_patterns() -> Vec<RegisteredPattern> {
    patterns![
        "twitter" => r"(?i)(?:https?://|(?-u:\b))(?:(?:www|mobile|m)\.)?(?:(?:fx|vx)?twitter\.com|fix(?:up|v)x\.com|x\.com|r\.com)/(?:i/web|[0-9a-z_]{1,20})/status(?:es)?/([0-9]+)",
    ]
}
