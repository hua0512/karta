use karta_core::parser::RegisteredPattern;
use karta_core::patterns;

/// Name of the share-link pattern, which only redirects to one of the others.
pub(super) const SHARE_LINK: &str = "mapp_weibo";

/// Digits are `[0-9]` because `\d` also matches full-width ones, which no
/// Weibo id contains.
pub(super) fn registered_patterns() -> Vec<RegisteredPattern> {
    patterns![
        "weibo_tv"          => r"weibo\.com/tv/show/[0-9]+:[0-9]+\?mid=([0-9]+)",
        "video_weibo"       => r"video\.weibo\.com/show\?fid=([0-9]+:[0-9]+)",
        "article_ttarticle" => r"weibo\.com/ttarticle/p/show\?id=([0-9]+)",
        "article_id"        => r"weibo\.com/ttarticle/x/m/show(?:/id/|#/id=)([0-9]+)",
        "article_card"      => r"weibo\.com/article/m/show/id/([0-9]+)",
        "m_weibo"           => r"weibo\.cn/(?:status|detail|[0-9]+)/([0-9a-zA-Z]+)",
        "weibo_status"      => r"weibo\.com/[0-9]+/([0-9a-zA-Z]+)",
        "mapp_weibo"        => r"mapp\.api\.weibo\.cn/fx/[0-9A-Za-z]+\.html",
    ]
}
