use karta_core::parser::RegisteredPattern;
use karta_core::patterns;

pub(super) fn registered_patterns(has_cookie: bool) -> Vec<RegisteredPattern> {
    // The post pattern also accepts `/<user>/reel/<code>`, which a share link
    // looks like, so the share pattern must come first.
    let mut patterns = patterns![
        "instagram_share" => r"instagram\.com/share/(?:(?:p|reels?|tv)/)?[A-Za-z0-9_-]+",
        "instagram_post" => r"instagram\.com/(?:[A-Za-z0-9._]+/)?(?:p|reel|tv)/([A-Za-z0-9_-]+)",
        // Shortcodes of reels are longer than this. The minimum keeps out
        // `/reels/audio/<id>`, the page of a soundtrack.
        "instagram_reels" => r"instagram\.com/(?:[A-Za-z0-9._]+/)?reels/([A-Za-z0-9_-]{6,})",
    ];

    if has_cookie {
        // `highlights` would also pass for a username.
        patterns.extend(patterns![
            "instagram_highlight" => r"instagram\.com/stories/highlights/([0-9]+)",
            "instagram_story" => r"instagram\.com/stories/([A-Za-z0-9._]+)/([0-9]+)",
        ]);
    }

    patterns
}
