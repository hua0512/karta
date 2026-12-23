//! Twitter/X parser end to end against the fake upstream.

use karta_core::Platform;
use karta_core::constants::DEFAULT_USER_AGENT;
use karta_core::data::Content;
use karta_core::error::ParserError;
use serde_json::json;
use test_harness::{FakeUpstream, Fixtures, Reply, TempApp};

const FIXTURES: Fixtures = Fixtures(env!("CARGO_MANIFEST_DIR"));

#[tokio::test]
async fn fxtwitter_primary_parses_rich_media_stats_poll_and_quote() {
    let fake = FakeUpstream::start().await;
    let fx = fake
        .route("api.fxtwitter.com", "GET", "/2/status/1904171341735178552")
        .reply(FIXTURES.json("twitter_fxtwitter.json"));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("https://x.com/Fortnite/status/1904171341735178552")
        .await
        .unwrap()
        .expect("twitter link matches");

    assert_eq!(result.platform, Platform::Twitter);
    assert_eq!(
        result.url.as_deref(),
        Some("https://x.com/Fortnite/status/1904171341735178552")
    );
    assert_eq!(
        result.text.as_deref(),
        Some(
            "OG Season 3 launches tomorrow & more!\n\n投票（共 1000 票）：\n• Drop Tilted (62.5%)\n• Drop Lucky (37.5%)"
        )
    );
    let author = result.author.as_ref().expect("author");
    assert_eq!(author.name, "Fortnite");
    assert_eq!(
        author.avatar.as_deref(),
        Some("https://pbs.twimg.com/profile_images/2124553117316591616/Fy42EbVP_200x200.jpg")
    );
    assert_eq!(author.url.as_deref(), Some("https://x.com/Fortnite"));
    assert_eq!(result.timestamp, Some(1_742_824_800));
    assert_eq!(
        result.extra.get("views").map(String::as_str),
        Some("326.9万")
    );
    assert_eq!(result.extra.get("likes").map(String::as_str), Some("1.4万"));
    assert_eq!(
        result.extra.get("retweets").map(String::as_str),
        Some("1228")
    );
    assert_eq!(
        result.extra.get("comments").map(String::as_str),
        Some("757")
    );
    assert_eq!(
        result.extra.get("bookmarks").map(String::as_str),
        Some("862")
    );

    assert_eq!(result.contents.len(), 2);
    let Content::Image(image) = &result.contents[0] else {
        panic!("first media is photo: {:?}", result.contents);
    };
    assert_eq!(
        image.url.as_deref(),
        Some("https://pbs.twimg.com/media/GfVLtIKWEAAC7vS.png?name=orig")
    );
    assert_eq!((image.width, image.height), (Some(1920), Some(1080)));
    assert_eq!(image.alt.as_deref(), Some("Key art"));

    let Content::Video(video) = &result.contents[1] else {
        panic!("second media is video: {:?}", result.contents);
    };
    assert_eq!(
        video.url.as_deref(),
        Some("https://video.twimg.com/amplify_video/1903993607792607232/vid/avc1/1280x720/hi.mp4")
    );
    assert_eq!(
        video.backup_urls,
        vec!["https://video.twimg.com/amplify_video/1903993607792607232/vid/avc1/640x360/mid.mp4"]
    );
    assert_eq!(video.duration, Some(7));
    assert_eq!((video.width, video.height), (Some(1280), Some(720)));

    let repost = result.repost.as_deref().expect("quoted tweet");
    assert_eq!(
        repost.url.as_deref(),
        Some("https://x.com/EpicGames/status/1904100000000000000")
    );
    assert_eq!(
        repost.author.as_ref().and_then(|a| a.avatar.as_deref()),
        Some("https://pbs.twimg.com/profile_images/1/epic_400x400.jpg")
    );
    let Content::Dynamic(gif) = &repost.contents[0] else {
        panic!("quoted media is gif: {:?}", repost.contents);
    };
    assert!(gif.should_convert_to_gif());
    assert_eq!(
        gif.video_url.as_deref(),
        Some("https://video.twimg.com/tweet_video/HBpl9gCbgAMvjgS.mp4")
    );

    assert_eq!(fx.hits(), 1);
    let request = fx.last_request();
    assert_eq!(request.header("accept"), Some("application/json"));
    assert!(
        request
            .header("user-agent")
            .is_some_and(|ua| ua.starts_with("karta/"))
    );
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn fxtwitter_article_and_tombstone_quote_are_handled_gracefully() {
    let fake = FakeUpstream::start().await;
    let _fx = fake
        .route("api.fxtwitter.com", "GET", "/2/status/2000000000000000001")
        .reply(Reply::ok().json(&json!({
            "code": 200,
            "status": {
                "id": "2000000000000000001",
                "url": "https://x.com/author/status/2000000000000000001",
                "text": "https://t.co/articlelink",
                "author": { "name": "Writer", "screen_name": "author" },
                "created_timestamp": 1750000000,
                "article": {
                    "title": "Deep Dive &amp; Notes",
                    "preview_text": "Preview fallback",
                    "cover_media": {
                        "media_info": {
                            "original_img_url": "https://pbs.twimg.com/media/article_cover.jpg",
                            "original_img_width": 1600,
                            "original_img_height": 900
                        }
                    },
                    "content": {
                        "blocks": [
                            { "text": "Paragraph one." },
                            { "text": "   " },
                            { "text": "Paragraph two." }
                        ]
                    }
                },
                "quote": {
                    "type": "tombstone",
                    "provider": "twitter",
                    "reason": "deleted",
                    "message": "This post was deleted."
                }
            }
        })));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("https://x.com/author/status/2000000000000000001")
        .await
        .unwrap()
        .expect("twitter link matches");

    assert_eq!(result.title.as_deref(), Some("Deep Dive & Notes"));
    assert_eq!(
        result.text.as_deref(),
        Some("Paragraph one.\n\nParagraph two.")
    );
    assert!(result.repost.is_none());
    let Content::Image(cover) = &result.contents[0] else {
        panic!("article cover should be prepended: {:?}", result.contents);
    };
    assert_eq!(
        cover.url.as_deref(),
        Some("https://pbs.twimg.com/media/article_cover.jpg?name=orig")
    );
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn fxtwitter_failure_falls_back_to_vxtwitter_with_null_safe_fields() {
    let fake = FakeUpstream::start().await;
    let fx = fake
        .route("api.fxtwitter.com", "GET", "/2/status/1870484479980052921")
        .reply(Reply::status(500));
    let vx = fake
        .route("api.vxtwitter.com", "GET", "/i/status/1870484479980052921")
        .reply(FIXTURES.json("twitter_vxtwitter.json"));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("https://x.com/Fortnite/status/1870484479980052921")
        .await
        .unwrap()
        .expect("twitter link matches");

    assert_eq!(
        result.url.as_deref(),
        Some("https://x.com/Fortnite/status/1870484479980052921")
    );
    assert_eq!(result.text.as_deref(), Some("To-knight <3"));
    assert_eq!(
        result.author.as_ref().and_then(|a| a.avatar.as_deref()),
        Some("https://pbs.twimg.com/profile_images/1/avatar_400x400.jpg")
    );
    assert_eq!(result.extra.get("likes").map(String::as_str), Some("2.6万"));
    assert_eq!(
        result.extra.get("retweets").map(String::as_str),
        Some("921")
    );
    assert_eq!(
        result.extra.get("comments").map(String::as_str),
        Some("488")
    );
    assert_eq!(result.contents.len(), 2);
    assert!(matches!(&result.contents[0], Content::Image(_)));
    assert!(matches!(&result.contents[1], Content::Dynamic(_)));

    let repost = result.repost.as_deref().expect("quoted tweet");
    assert_eq!(
        repost.url.as_deref(),
        Some("https://x.com/quoted_user/status/1870000000000000000")
    );
    assert_eq!(repost.text.as_deref(), Some("Quoted with null media"));
    assert!(repost.contents.is_empty());

    assert_eq!((fx.hits(), vx.hits()), (1, 1));
    let vx_req = vx.last_request();
    assert_eq!(vx_req.header("referer"), Some("https://x.com/"));
    assert_eq!(vx_req.header("user-agent"), Some(DEFAULT_USER_AGENT));
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn fxtwitter_and_vxtwitter_failure_falls_back_to_syndication_api() {
    let fake = FakeUpstream::start().await;
    let fx = fake
        .route("api.fxtwitter.com", "GET", "/2/status/1234567890")
        .reply(Reply::status(500));
    let vx = fake
        .route("api.vxtwitter.com", "GET", "/i/status/1234567890")
        .reply(Reply::status(500));
    let syndication = fake
        .route(
            "cdn.syndication.twimg.com",
            "GET",
            "/tweet-result?id=1234567890&dnt=1",
        )
        .reply(FIXTURES.json("twitter_syndication.json"));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("https://x.com/testuser/status/1234567890")
        .await
        .unwrap()
        .expect("twitter link matches");

    assert_eq!(result.platform, Platform::Twitter);
    assert_eq!(
        result.url.as_deref(),
        Some("https://x.com/testuser/status/1234567890")
    );
    assert_eq!(
        result.text.as_deref(),
        Some("This is a test tweet & media 🎉")
    );
    let author = result.author.as_ref().expect("author");
    assert_eq!(author.name, "Test Twitter User");
    assert_eq!(
        author.avatar.as_deref(),
        Some("https://pbs.twimg.com/profile_images/test/photo_400x400.jpg")
    );
    assert_eq!(author.url.as_deref(), Some("https://x.com/testuser"));
    assert_eq!(result.title, None);
    assert_eq!(result.timestamp, Some(1_704_110_400));
    assert_eq!(result.extra.get("likes").map(String::as_str), Some("42"));
    assert_eq!(result.extra.get("comments").map(String::as_str), Some("7"));
    assert_eq!(result.contents.len(), 2);

    let Content::Image(image) = &result.contents[0] else {
        panic!("first media is the photo: {:?}", result.contents);
    };
    assert_eq!(
        image.url.as_deref(),
        Some("https://pbs.twimg.com/media/test_photo1.png?name=orig")
    );
    assert_eq!(image.alt.as_deref(), Some("Diagram <v1>"));
    assert_eq!((image.width, image.height), (Some(1200), Some(800)));

    let Content::Video(video) = &result.contents[1] else {
        panic!("second media is the video: {:?}", result.contents);
    };
    assert_eq!(
        video.url.as_deref(),
        Some("https://video.twimg.com/ext_tw_video/test/pu/vid/1080x1920/test_1080.mp4")
    );
    assert_eq!(
        video.backup_urls,
        vec![
            "https://video.twimg.com/ext_tw_video/test/pu/vid/720x1280/test_720.mp4",
            "https://video.twimg.com/ext_tw_video/test/pu/vid/480x852/test_480.mp4",
        ]
    );
    assert_eq!(video.duration, Some(13));
    assert_eq!((video.width, video.height), (Some(1080), Some(1920)));

    assert_eq!((fx.hits(), vx.hits(), syndication.hits()), (1, 1, 1));
    let request = syndication.last_request();
    assert!(request.tls);
    assert!(request.query_param("token").is_some_and(|t| !t.is_empty()));
    assert_eq!(
        request.header("referer"),
        Some("https://platform.twitter.com/")
    );
    assert_eq!(request.header("user-agent"), Some(DEFAULT_USER_AGENT));
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn tombstoned_tweet_is_reported_as_unavailable_after_trying_all_apis() {
    let fake = FakeUpstream::start().await;
    let fx = fake
        .route("api.fxtwitter.com", "GET", "/2/status/1234567890")
        .reply(Reply::status(500));
    let vx = fake
        .route("api.vxtwitter.com", "GET", "/i/status/1234567890")
        .reply(Reply::status(500));
    let syndication = fake
        .route(
            "cdn.syndication.twimg.com",
            "GET",
            "/tweet-result?id=1234567890",
        )
        .reply(Reply::ok().json(&json!({
            "__typename": "TweetTombstone",
            "tombstone": { "text": { "text": "This Post was deleted by the Post author." } }
        })));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let outcome = engine
        .parse("https://twitter.com/testuser/status/1234567890")
        .await;
    fake.assert_no_unmatched();
    assert_eq!((fx.hits(), vx.hits(), syndication.hits()), (1, 1, 1));
    assert!(
        matches!(outcome, Err(ParserError::ContentNotFound(_))),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn fxtwitter_404_and_empty_syndication_reports_not_found_instead_of_blank_card() {
    let fake = FakeUpstream::start().await;
    let fx = fake
        .route("api.fxtwitter.com", "GET", "/2/status/1234567890")
        .reply(Reply::status(404).json(&json!({ "status": null, "code": 404 })));
    let vx = fake
        .route("api.vxtwitter.com", "GET", "/i/status/1234567890")
        .reply(Reply::status(404));
    let syndication = fake
        .route(
            "cdn.syndication.twimg.com",
            "GET",
            "/tweet-result?id=1234567890",
        )
        .reply(Reply::ok().json(&json!({})));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let outcome = engine
        .parse("https://x.com/testuser/status/1234567890")
        .await;
    fake.assert_no_unmatched();
    assert_eq!((fx.hits(), vx.hits(), syndication.hits()), (1, 1, 1));
    assert!(
        matches!(outcome, Err(ParserError::ContentNotFound(_))),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn hanging_apis_leave_time_for_the_last_one() {
    let fake = FakeUpstream::start().await;
    fake.route("api.fxtwitter.com", "GET", "/2/status/1904171341735178552")
        .reply(Reply::hang());
    fake.route("api.vxtwitter.com", "GET", "/i/status/1904171341735178552")
        .reply(Reply::hang());
    let syndication = fake
        .route("cdn.syndication.twimg.com", "GET", "/tweet-result")
        .reply(Reply::ok().json(&json!({
            "__typename": "Tweet",
            "id_str": "1904171341735178552",
            "text": "still here",
            "user": { "name": "Fortnite", "screen_name": "Fortnite" },
        })));
    let (_app, engine) = TempApp::with_platforms(
        &fake,
        json!({ "download_media": false, "parse_timeout": 3 }),
    );

    let result = engine
        .parse("https://x.com/Fortnite/status/1904171341735178552")
        .await
        .expect("the third API answers in time")
        .expect("twitter link matches");

    assert_eq!(result.text.as_deref(), Some("still here"));
    assert_eq!(syndication.hits(), 1);
}
