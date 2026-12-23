//! Instagram end to end: the REST → GraphQL → embed fallback tiers of posts,
//! the CSRF / `x-ig-www-claim` header contract across them, share links, and
//! stories.

use karta_core::ParserEngine;
use karta_core::Platform;
use karta_core::data::Content;
use karta_core::error::ParserError;
use serde_json::json;
use test_harness::{CapturedRequest, FakeUpstream, Fixtures, Reply, Route, TempApp};

const FIXTURES: Fixtures = Fixtures(env!("CARGO_MANIFEST_DIR"));

/// `BQ0eAlwhDrw` decodes to this media pk.
const SHORTCODE: &str = "BQ0eAlwhDrw";
const PK: &str = "1455920561485265648";

/// The `csrftoken` cookie value, which `x-csrftoken` must repeat.
#[track_caller]
fn csrf_cookie(request: &CapturedRequest) -> String {
    let cookie = request.header("cookie").expect("cookie header");
    cookie
        .split("; ")
        .find_map(|pair| pair.strip_prefix("csrftoken="))
        .unwrap_or_else(|| panic!("no csrftoken in {cookie}"))
        .to_string()
}

#[track_caller]
fn assert_api_headers(request: &CapturedRequest, asbd_id: &str, www_claim: &str) {
    let token = csrf_cookie(request);
    assert_eq!(token.len(), 32, "{token}");
    assert_eq!(request.header("x-csrftoken"), Some(token.as_str()));
    assert_eq!(request.header("x-ig-www-claim"), Some(www_claim));
    assert_eq!(request.header("x-asbd-id"), Some(asbd_id));
    assert_eq!(request.header("x-ig-app-id"), Some("936619743392459"));
}

#[tokio::test]
async fn rest_and_graphql_failures_fall_back_to_the_embed_page() {
    let fake = FakeUpstream::start().await;
    let rest = fake
        .route(
            "www.instagram.com",
            "GET",
            &format!("/api/v1/media/{PK}/info/"),
        )
        .reply(
            Reply::status(401)
                .header("x-ig-set-www-claim", "hmac.AR3-claim")
                .json(&json!({ "message": "login_required", "status": "fail" })),
        );
    let graphql = fake
        .route("www.instagram.com", "GET", "/graphql/query/")
        .reply(Reply::ok().json(&json!({ "data": { "shortcode_media": null }, "status": "ok" })));
    let embed = fake
        .route(
            "www.instagram.com",
            "GET",
            &format!("/p/{SHORTCODE}/embed/captioned/"),
        )
        .reply(FIXTURES.html("instagram/embed_captioned_image.html"));
    let (_app, engine) = TempApp::with_platforms(
        &fake,
        json!({
            "download_media": false,
            "instagram_cookie": "sessionid=SESS; ds_user_id=1",
        }),
    );

    let result = engine
        .parse(&format!(
            "https://www.instagram.com/p/{SHORTCODE}/?igsh=abc"
        ))
        .await
        .unwrap()
        .expect("instagram link matches");

    assert_eq!(result.platform, Platform::Instagram);
    assert_eq!(
        result.url.as_deref(),
        Some("https://www.instagram.com/p/BQ0eAlwhDrw/")
    );
    assert_eq!(result.text.as_deref(), Some("Hello Instagram!"));
    assert_eq!(
        result.author.as_ref().map(|a| a.name.as_str()),
        Some("Test User")
    );
    assert!(matches!(
        result.contents.first(),
        Some(Content::Image(image)) if image.url.as_deref() == Some("https://example.com/photo_hd.jpg")
    ));

    let rest = rest.last_request();
    assert_api_headers(&rest, "129477", "0");
    assert_eq!(
        rest.header("cookie"),
        Some(
            format!(
                "csrftoken={}; sessionid=SESS; ds_user_id=1",
                csrf_cookie(&rest)
            )
            .as_str()
        )
    );
    let graphql = graphql.last_request();
    // The claim the REST response set is sent with the next call.
    assert_api_headers(&graphql, "198387", "hmac.AR3-claim");
    assert_eq!(csrf_cookie(&graphql), csrf_cookie(&rest));
    assert_eq!(graphql.header("x-instagram-ajax"), Some("1006267176"));
    assert_eq!(
        graphql.query_param("query_hash").as_deref(),
        Some("9f8827793ef34641b2fb195d4d41151c")
    );
    assert!(
        graphql
            .query_param("variables")
            .is_some_and(|v| v.contains(SHORTCODE)),
        "{}",
        graphql.uri()
    );
    // The embed page is fetched like a browser: the user's cookie only.
    let embed = embed.last_request();
    assert_eq!(embed.header("cookie"), Some("sessionid=SESS; ds_user_id=1"));
    assert_eq!(embed.header("x-csrftoken"), None);
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn without_cookie_graphql_is_tried_first() {
    let fake = FakeUpstream::start().await;
    let graphql = fake
        .route("www.instagram.com", "GET", "/graphql/query/")
        .reply(Reply::ok().json(&json!({
            "data": { "xdt_shortcode_media": {
                "__typename": "XDTGraphVideo",
                "display_url": "https://example.com/reel_cover.jpg",
                "is_video": true,
                "video_url": "https://example.com/reel.mp4",
                "video_duration": 12.4,
                "taken_at_timestamp": 1704110400,
                "owner": { "username": "reeler", "full_name": "Reel Maker" },
                "edge_media_to_caption": { "edges": [{ "node": { "text": "New reel" } }] }
            } },
            "status": "ok"
        })));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse(&format!("https://www.instagram.com/reel/{SHORTCODE}/"))
        .await
        .unwrap()
        .expect("instagram reel link matches");

    assert_eq!(result.text.as_deref(), Some("New reel"));
    let Some(Content::Video(video)) = result.contents.first() else {
        panic!("reel video: {:?}", result.contents);
    };
    assert_eq!(video.url.as_deref(), Some("https://example.com/reel.mp4"));
    assert_eq!(video.duration, Some(12));

    let request = graphql.last_request();
    assert_api_headers(&request, "198387", "0");
    assert_eq!(
        request.header("cookie"),
        Some(format!("csrftoken={}", csrf_cookie(&request)).as_str())
    );
    fake.assert_no_unmatched();
}

fn with_cookie(fake: &FakeUpstream) -> (TempApp, ParserEngine) {
    TempApp::with_platforms(
        fake,
        json!({ "download_media": false, "instagram_cookie": "sessionid=SESS" }),
    )
}

fn rest_route(fake: &FakeUpstream) -> Route {
    fake.route(
        "www.instagram.com",
        "GET",
        &format!("/api/v1/media/{PK}/info/"),
    )
}

fn graphql_route(fake: &FakeUpstream) -> Route {
    fake.route("www.instagram.com", "GET", "/graphql/query/")
}

fn embed_route(fake: &FakeUpstream) -> Route {
    fake.route(
        "www.instagram.com",
        "GET",
        &format!("/p/{SHORTCODE}/embed/captioned/"),
    )
}

fn no_post() -> Reply {
    Reply::ok().json(&json!({ "data": { "shortcode_media": null }, "status": "ok" }))
}

/// Error of a request that matched, without the platform context.
async fn parse_error(engine: &ParserEngine, url: &str) -> ParserError {
    match engine.parse(url).await.expect_err("must fail") {
        ParserError::Context { source, .. } => *source,
        error => error,
    }
}

/// `(kind, url, cover)` of every content.
fn media(contents: &[Content]) -> Vec<(&str, Option<&str>, Option<&str>)> {
    contents
        .iter()
        .map(|content| match content {
            Content::Image(image) => ("image", image.url.as_deref(), None),
            Content::Video(video) => ("video", video.url.as_deref(), video.cover.as_deref()),
            other => panic!("unexpected content: {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn rest_carousel_keeps_every_slide_and_hides_negative_counts() {
    let fake = FakeUpstream::start().await;
    rest_route(&fake).reply(Reply::ok().json(&json!({
        "items": [{
            "pk": PK,
            "media_type": 8,
            "taken_at": 1704110400,
            "caption": { "text": "Three slides" },
            "user": {
                "username": "slider",
                "full_name": "",
                "profile_pic_url": "https://example.com/avatar.jpg"
            },
            "like_count": -1,
            "comment_count": 7,
            "carousel_media": [
                {
                    "media_type": 1,
                    "image_versions2": { "candidates": [
                        { "width": 320, "url": "https://example.com/1_small.jpg" },
                        { "width": 1080, "url": "https://example.com/1.jpg" }
                    ] }
                },
                {
                    "media_type": 2,
                    "video_duration": 9.5,
                    "video_versions": [
                        { "width": 480, "url": "https://example.com/2_small.mp4" },
                        { "width": 720, "url": "https://example.com/2.mp4" }
                    ],
                    "image_versions2": { "candidates": [
                        { "width": 720, "url": "https://example.com/2.jpg" }
                    ] }
                },
                { "media_type": 1, "image_versions2": { "candidates": null } }
            ]
        }],
        "status": "ok"
    })));
    let (_app, engine) = with_cookie(&fake);

    let result = engine
        .parse(&format!(
            "https://www.instagram.com/slider/reel/{SHORTCODE}/"
        ))
        .await
        .unwrap()
        .expect("instagram link matches");

    assert_eq!(result.text.as_deref(), Some("Three slides"));
    assert_eq!(result.timestamp, Some(1_704_110_400));
    let author = result.author.as_ref().unwrap();
    assert_eq!(author.name, "slider");
    assert_eq!(
        author.url.as_deref(),
        Some("https://www.instagram.com/slider/")
    );
    assert_eq!(
        media(&result.contents),
        [
            ("image", Some("https://example.com/1.jpg"), None),
            (
                "video",
                Some("https://example.com/2.mp4"),
                Some("https://example.com/2.jpg")
            ),
        ]
    );
    assert_eq!(result.extra.get("likes"), None);
    assert_eq!(result.extra.get("comments").map(String::as_str), Some("7"));
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn a_video_without_a_stream_is_looked_up_further_and_else_shows_its_cover() {
    let without_stream = json!({
        "data": { "shortcode_media": {
            "display_url": "https://example.com/cover.jpg",
            "display_resources": null,
            "is_video": true,
            "video_url": null
        } }
    });
    let embed_with_stream = format!(
        r#"<script>{{"gql_data":{}}}</script>"#,
        json!({ "shortcode_media": {
            "display_url": "https://example.com/cover.jpg",
            "is_video": true,
            "video_url": "https://example.com/reel.mp4"
        } })
    );
    for (embed, expected_url) in [
        (
            Reply::ok().body(embed_with_stream),
            Some("https://example.com/reel.mp4"),
        ),
        (Reply::ok().body("<html></html>"), None),
    ] {
        let fake = FakeUpstream::start().await;
        graphql_route(&fake).reply(Reply::ok().json(&without_stream));
        embed_route(&fake).reply(embed);
        let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

        let result = engine
            .parse(&format!("https://www.instagram.com/p/{SHORTCODE}/"))
            .await
            .unwrap()
            .expect("instagram link matches");

        assert_eq!(
            media(&result.contents),
            [("video", expected_url, Some("https://example.com/cover.jpg"))]
        );
    }
}

#[tokio::test]
async fn a_rejected_cookie_is_the_reported_reason() {
    for (case, rest) in [
        ("refused", Reply::status(403)),
        ("sent to login", Reply::redirect("/accounts/login/?next=x")),
    ] {
        let fake = FakeUpstream::start().await;
        rest_route(&fake).reply(rest);
        fake.route("www.instagram.com", "GET", "/accounts/login/")
            .reply(Reply::ok().body("<html>login</html>"));
        graphql_route(&fake).reply(no_post());
        embed_route(&fake).reply(Reply::ok().body("<html></html>"));
        let (_app, engine) = with_cookie(&fake);

        let error = parse_error(
            &engine,
            &format!("https://www.instagram.com/p/{SHORTCODE}/"),
        )
        .await;

        assert!(
            matches!(&error, ParserError::Api { message, .. } if message.contains("cookie")),
            "{case}: {error:?}"
        );
    }
}

#[tokio::test]
async fn hanging_sources_leave_time_for_the_embed_page() {
    let fake = FakeUpstream::start().await;
    rest_route(&fake).reply(Reply::hang());
    graphql_route(&fake).reply(Reply::hang());
    embed_route(&fake).reply(FIXTURES.html("instagram/embed_captioned_image.html"));
    let (_app, engine) = TempApp::with_platforms(
        &fake,
        json!({
            "download_media": false,
            "instagram_cookie": "sessionid=SESS",
            "parse_timeout": 3,
        }),
    );

    let result = engine
        .parse(&format!("https://www.instagram.com/p/{SHORTCODE}/"))
        .await
        .expect("the embed page answers in time")
        .expect("instagram link matches");

    assert_eq!(result.text.as_deref(), Some("Hello Instagram!"));
}

#[tokio::test]
async fn share_links_lead_to_the_post_behind_the_first_redirect() {
    let fake = FakeUpstream::start().await;
    let share = fake
        .route("www.instagram.com", "GET", "/share/reel/BARSSL4rTu")
        .reply(Reply::redirect(&format!(
            "https://www.instagram.com/reel/{SHORTCODE}/?igsh=abc"
        )));
    // An unknown link gets the app shell, not a redirect.
    fake.route("www.instagram.com", "GET", "/share/BAzzzzzzzz")
        .reply(Reply::ok().body("<html></html>"));
    graphql_route(&fake).reply(no_post());
    embed_route(&fake).reply(FIXTURES.html("instagram/embed_captioned_image.html"));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("https://www.instagram.com/share/reel/BARSSL4rTu")
        .await
        .unwrap()
        .expect("share link matches");
    assert_eq!(
        result.url.as_deref(),
        Some("https://www.instagram.com/p/BQ0eAlwhDrw/")
    );
    assert_eq!(result.text.as_deref(), Some("Hello Instagram!"));
    // Instagram redirects page navigations only.
    assert_eq!(
        share.last_request().header("sec-fetch-mode"),
        Some("navigate")
    );

    let error = parse_error(&engine, "https://www.instagram.com/share/BAzzzzzzzz").await;
    assert!(
        matches!(error, ParserError::ContentNotFound(_)),
        "{error:?}"
    );
    fake.assert_no_unmatched();
}

/// A reel of two stories; `pk` arrives as a string or a number.
fn reel(title: Option<&str>) -> serde_json::Value {
    json!({
        "reels_media": [{
            "title": title,
            "user": { "username": "teller", "full_name": "Story Teller" },
            "items": [
                {
                    "pk": "3001",
                    "media_type": 1,
                    "taken_at": 1704110400,
                    "image_versions2": { "candidates": [
                        { "width": 1080, "url": "https://example.com/first.jpg" }
                    ] }
                },
                {
                    "pk": 3002,
                    "media_type": 2,
                    "taken_at": 1704110500,
                    "video_versions": [{ "width": 720, "url": "https://example.com/second.mp4" }],
                    "image_versions2": { "candidates": [
                        { "width": 720, "url": "https://example.com/second.jpg" }
                    ] }
                }
            ]
        }],
        "status": "ok"
    })
}

const FIRST: (&str, Option<&str>, Option<&str>) =
    ("image", Some("https://example.com/first.jpg"), None);
const SECOND: (&str, Option<&str>, Option<&str>) = (
    "video",
    Some("https://example.com/second.mp4"),
    Some("https://example.com/second.jpg"),
);

#[tokio::test]
async fn a_story_link_shows_that_story_or_fails() {
    let fake = FakeUpstream::start().await;
    fake.route(
        "www.instagram.com",
        "GET",
        "/api/v1/users/web_profile_info/?username=teller",
    )
    .reply(Reply::ok().json(&json!({ "data": { "user": { "id": "42" } } })));
    fake.route(
        "www.instagram.com",
        "GET",
        "/api/v1/feed/reels_media/?reel_ids=42",
    )
    .reply(Reply::ok().json(&reel(None)));
    let (_app, engine) = with_cookie(&fake);

    for (story_id, expected) in [("3001", FIRST), ("3002", SECOND)] {
        let url = format!("https://www.instagram.com/stories/teller/{story_id}/");
        let result = engine.parse(&url).await.unwrap().expect("story matches");
        assert_eq!(result.url.as_deref(), Some(url.as_str()));
        assert_eq!(result.author.as_ref().unwrap().name, "Story Teller");
        assert_eq!(media(&result.contents), [expected], "{story_id}");
    }

    // Never the other stories of the same user.
    let error = parse_error(&engine, "https://www.instagram.com/stories/teller/2999/").await;
    assert!(
        matches!(error, ParserError::ContentNotFound(_)),
        "{error:?}"
    );
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn a_highlight_link_shows_its_stories_instead_of_a_user_named_highlights() {
    let fake = FakeUpstream::start().await;
    fake.route(
        "www.instagram.com",
        "GET",
        "/api/v1/feed/reels_media/?reel_ids=highlight%3A17900000000000000",
    )
    .reply(Reply::ok().json(&reel(Some("Travel"))));
    let (_app, engine) = with_cookie(&fake);

    let result = engine
        .parse("https://www.instagram.com/stories/highlights/17900000000000000/")
        .await
        .unwrap()
        .expect("highlight matches");

    assert_eq!(result.title.as_deref(), Some("Travel"));
    assert_eq!(media(&result.contents), [FIRST, SECOND]);
    fake.assert_no_unmatched();
}
