//! TikTok end to end: short links resolved to the video page, the embedded
//! state formats that page may carry, and yt-dlp when it is installed.

use karta_core::constants::MOBILE_USER_AGENT;
use karta_core::data::{Content, VideoContent};
use karta_core::{ParseResult, Platform};
use serde_json::{Value, json};
use test_harness::{FakeUpstream, Fixtures, Reply, TempApp};

const FIXTURES: Fixtures = Fixtures(env!("CARGO_MANIFEST_DIR"));

const VIDEO_PATH: &str = "/@test/video/7300000000000000001";
const VIDEO_LINK: &str = "https://www.tiktok.com/@test/video/7300000000000000001";
const PHOTO_PATH: &str = "/@test/photo/7300000000000000001";
const PHOTO_LINK: &str = "https://www.tiktok.com/@test/photo/7300000000000000001";

fn config() -> Value {
    // A missing yt-dlp keeps `--features ytdlp` runs on the page scraper.
    json!({ "download_media": false, "ytdlp_path": "/nonexistent/yt-dlp" })
}

fn script(id: &str, state: &Value) -> String {
    format!("<script id=\"{id}\" type=\"application/json\">\n{state:#}\n</script>")
}

fn page(scripts: &[String]) -> Reply {
    Reply::ok()
        .content_type("text/html")
        .body(format!("<html><body>{}</body></html>", scripts.concat()))
}

fn item(caption: &str) -> Value {
    json!({
        "desc": caption,
        "createTime": "1704067200",
        "author": { "nickname": "Page User" },
        "video": {
            "playAddr": "https://v16m-default.akamaized.net/play.mp4",
            "cover": "https://p16-sign.tiktokcdn-us.com/cover.jpeg",
            "duration": 9
        }
    })
}

/// A photo post as its page describes it.
fn photo_item() -> Value {
    let image = |name: &str| {
        let on = |host: &str| format!("https://{host}-common-sign.tiktokcdn-eu.com/{name}.jpeg");
        json!({
            "imageURL": { "urlList": [on("p16"), on("p19")] },
            "imageWidth": 1080,
            "imageHeight": 1440,
        })
    };
    let mut item = item("Three days away #travel");
    item["video"] = json!({
        "duration": 0,
        "cover": "https://p16-common-sign.tiktokcdn-eu.com/one.jpeg",
        "playAddr": "",
        "downloadAddr": "",
    });
    item["imagePost"] = json!({ "images": [image("one"), image("two")], "title": "" });
    item["music"] = json!({
        "title": "Frozen",
        "playUrl": "https://sf16-music.tiktokcdn-eu.com/obj/song",
        "authorName": "Some Band",
        "duration": 12,
    });
    item
}

fn photo_page(item: &Value) -> Reply {
    let state = json!({ "__DEFAULT_SCOPE__": {
        "webapp.reflow.video.detail": { "itemInfo": { "itemStruct": item } }
    } });
    page(&[script("__UNIVERSAL_DATA_FOR_REHYDRATION__", &state)])
}

fn assert_photos_and_music(result: &ParseResult) {
    let [
        Content::Image(one),
        Content::Image(two),
        Content::Audio(music),
    ] = result.contents.as_slice()
    else {
        panic!("expected two photos and music: {:?}", result.contents);
    };
    for (image, name) in [(one, "one"), (two, "two")] {
        assert_eq!(
            image.url_candidates(),
            ["p16", "p19"]
                .map(|host| format!("https://{host}-common-sign.tiktokcdn-eu.com/{name}.jpeg"))
        );
    }
    assert_eq!(
        music.url_candidates(),
        ["https://sf16-music.tiktokcdn-eu.com/obj/song"]
    );
    assert_eq!(music.title.as_deref(), Some("Frozen"));
    assert_eq!(music.artist.as_deref(), Some("Some Band"));
    assert_eq!(music.duration, Some(12));
}

fn video(result: &ParseResult) -> &VideoContent {
    let [Content::Video(video)] = result.contents.as_slice() else {
        panic!("expected one video: {:?}", result.contents);
    };
    video
}

#[tokio::test]
async fn short_link_resolves_to_the_mobile_page() {
    let fake = FakeUpstream::start().await;
    let short = fake
        .route("vm.tiktok.com", "GET", "/ZMabc123/")
        .reply(Reply::redirect(&format!("{VIDEO_LINK}?_r=1&u_code=x")));
    let page = fake.route("www.tiktok.com", "GET", VIDEO_PATH).reply(
        FIXTURES
            .html("tiktok/mobile_video.html")
            .set_cookie("ttwid=visitor; Path=/; Domain=tiktok.com; HttpOnly")
            .set_cookie("tt_chain_token=chain==; Path=/; Domain=tiktok.com; HttpOnly"),
    );
    let (_app, engine) = TempApp::with_platforms(&fake, config());

    let result = engine
        .parse("https://vm.tiktok.com/ZMabc123/")
        .await
        .unwrap()
        .expect("tiktok short link matches");

    assert_eq!(result.platform, Platform::TikTok);
    assert_eq!(
        result.url.as_deref(),
        Some("https://www.tiktok.com/@test/video/7300000000000000001?_r=1&u_code=x")
    );
    assert_eq!(
        result.title.as_deref(),
        Some("This is a test TikTok video description")
    );
    assert_eq!(result.tags, ["fyp", "viral"]);
    assert_eq!(result.timestamp, Some(1_739_846_584));
    assert_eq!(
        result.author.as_ref().map(|a| a.name.as_str()),
        Some("TestTikTokUser")
    );
    let video = video(&result);
    let media = "https://v16-webapp-prime.tiktok.com/video/tos/alisg/tos-alisg-ve-0068c800-sg";
    let query = "mime_type=video_mp4&tk=tt_chain_token";
    assert_eq!(
        video.url_candidates(),
        [
            format!("{media}/download/?a=1988&bt=1860&{query}"),
            format!("{media}/play/?a=1988&bt=1798&{query}"),
        ]
    );
    assert_eq!(video.duration, Some(6));
    // The CDN needs this one cookie; the rest of the jar stays behind.
    assert_eq!(
        video.download_headers.as_deref(),
        Some(
            [
                ("user-agent", MOBILE_USER_AGENT),
                ("referer", "https://www.tiktok.com/"),
                ("cookie", "tt_chain_token=chain=="),
            ]
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .as_slice()
        )
    );

    assert_eq!(short.hits(), 1);
    // One hit ends the redirect walk, the next fetches the page to scrape.
    assert_eq!(page.hits(), 2);
    let request = page.last_request();
    assert_eq!(request.header("user-agent"), Some(MOBILE_USER_AGENT));
    assert_eq!(request.header("referer"), Some("https://www.tiktok.com/"));
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn short_link_leaving_tiktok_is_rejected() {
    let fake = FakeUpstream::start().await;
    for (idx, target) in [
        "https://example.com/@test/video/7300000000000000001",
        "https://tiktok.com.example.com/@test/video/7300000000000000001",
        "https://www.tiktok.com/login?next=/video/7300000000000000001",
    ]
    .into_iter()
    .enumerate()
    {
        fake.route("vm.tiktok.com", "GET", &format!("/ZM{idx}/"))
            .reply(Reply::redirect(target));
        let host = target.split('/').nth(2).unwrap();
        let landing = fake
            .route_prefix(host, "GET", "/")
            .reply(FIXTURES.html("tiktok/mobile_video.html"));
        let (_app, engine) = TempApp::with_platforms(&fake, config());

        let error = engine
            .parse(&format!("https://vm.tiktok.com/ZM{idx}/"))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("does not lead to"), "{error}");
        // The end of the redirect walk; the page is not fetched again.
        assert_eq!(landing.hits(), 1, "{target}");
    }
}

#[tokio::test]
async fn video_link_reads_every_state_format() {
    let universal = |key: &str| json!({ "__DEFAULT_SCOPE__": { key: { "itemInfo": { "itemStruct": item(key) } } } });
    let sigi = json!({ "ItemModule": { "7300000000000000001": item("sigi") } });
    let other_sigi = json!({ "ItemModule": { "1": item("another video") } });
    const SIGI: &str = "SIGI_STATE";
    const UNIVERSAL: &str = "__UNIVERSAL_DATA_FOR_REHYDRATION__";

    for (caption, scripts) in [
        ("sigi", vec![script(SIGI, &sigi)]),
        (
            "webapp.video-detail",
            vec![script(UNIVERSAL, &universal("webapp.video-detail"))],
        ),
        // A state without the requested video does not end the search.
        (
            "webapp.reflow.video.detail",
            vec![
                script(SIGI, &other_sigi),
                script(UNIVERSAL, &universal("webapp.reflow.video.detail")),
            ],
        ),
    ] {
        let fake = FakeUpstream::start().await;
        let route = fake
            .route("www.tiktok.com", "GET", VIDEO_PATH)
            .reply(page(&scripts));
        let (_app, engine) = TempApp::with_platforms(&fake, config());

        let result = engine
            .parse(&format!("{VIDEO_LINK}?is_from_webapp=1"))
            .await
            .unwrap()
            .expect("tiktok video link matches");

        assert_eq!(result.title.as_deref(), Some(caption));
        assert_eq!(
            result.author.as_ref().map(|a| a.name.as_str()),
            Some("Page User")
        );
        let video = video(&result);
        assert_eq!(
            video.url.as_deref(),
            Some("https://v16m-default.akamaized.net/play.mp4")
        );
        assert_eq!(video.duration, Some(9));
        // Without the cookie the platform's default headers apply.
        assert_eq!(video.download_headers, None);
        assert_eq!(route.hits(), 1);
        fake.assert_no_unmatched();
    }
}

#[tokio::test]
async fn photo_posts_have_all_photos_and_the_music() {
    let mut titled = photo_item();
    titled["imagePost"]["title"] = json!("Lisbon");
    let mut silent = photo_item();
    silent["music"]["playUrl"] = json!("");

    for (link, path, item, title, text) in [
        (
            "https://www.tiktok.com/@test/photo/7300000000000000001?_r=1",
            PHOTO_PATH,
            photo_item(),
            "Three days away",
            None,
        ),
        (
            PHOTO_LINK,
            PHOTO_PATH,
            titled,
            "Lisbon",
            Some("Three days away"),
        ),
        // Links from before `/photo/` existed still work on TikTok.
        (
            VIDEO_LINK,
            VIDEO_PATH,
            photo_item(),
            "Three days away",
            None,
        ),
    ] {
        let fake = FakeUpstream::start().await;
        fake.route("www.tiktok.com", "GET", path)
            .reply(photo_page(&item));
        let (_app, engine) = TempApp::with_platforms(&fake, config());

        let result = engine.parse(link).await.unwrap().expect("link matches");

        assert_photos_and_music(&result);
        assert_eq!(result.title.as_deref(), Some(title));
        assert_eq!(result.text.as_deref(), text);
        assert_eq!(result.tags, ["travel"]);
        fake.assert_no_unmatched();
    }

    let fake = FakeUpstream::start().await;
    fake.route("www.tiktok.com", "GET", PHOTO_PATH)
        .reply(photo_page(&silent));
    let (_app, engine) = TempApp::with_platforms(&fake, config());
    let result = engine.parse(PHOTO_LINK).await.unwrap().unwrap();
    assert!(
        matches!(
            result.contents.as_slice(),
            [Content::Image(_), Content::Image(_)]
        ),
        "{:?}",
        result.contents
    );
}

#[tokio::test]
async fn short_links_to_a_photo_post_are_followed() {
    for (host, path) in [
        ("vt.tiktok.com", "/ZSabc123/"),
        ("www.tiktok.com", "/t/ZTabc123/"),
        ("www.tiktok.com", "/t/ZTabc123"),
    ] {
        let fake = FakeUpstream::start().await;
        fake.route(host, "GET", path)
            .reply(Reply::redirect(&format!("{PHOTO_LINK}?_r=1")));
        fake.route("www.tiktok.com", "GET", PHOTO_PATH)
            .reply(photo_page(&photo_item()));
        let (_app, engine) = TempApp::with_platforms(&fake, config());

        let result = engine
            .parse(&format!("https://{host}{path}"))
            .await
            .unwrap()
            .expect("short link matches");

        assert_photos_and_music(&result);
        fake.assert_no_unmatched();
    }
}

#[tokio::test]
async fn negative_duration_is_ignored() {
    let fake = FakeUpstream::start().await;
    let mut item = item("odd");
    item["video"]["duration"] = json!(-1);
    let state = json!({ "ItemModule": { "7300000000000000001": item } });
    fake.route("www.tiktok.com", "GET", VIDEO_PATH)
        .reply(page(&[script("SIGI_STATE", &state)]));
    let (_app, engine) = TempApp::with_platforms(&fake, config());

    let result = engine.parse(VIDEO_LINK).await.unwrap().unwrap();

    assert_eq!(video(&result).duration, None);
}

#[tokio::test]
async fn an_error_page_is_reported_by_its_status() {
    let fake = FakeUpstream::start().await;
    fake.route("www.tiktok.com", "GET", VIDEO_PATH)
        .reply(Reply::status(403).body("<html>denied</html>"));
    let (_app, engine) = TempApp::with_platforms(&fake, config());

    let error = engine.parse(VIDEO_LINK).await.unwrap_err();

    assert!(error.to_string().contains("403"), "{error}");
}

#[cfg(all(unix, feature = "ytdlp"))]
mod ytdlp {
    use std::os::unix::fs::PermissionsExt;

    use test_harness::tools::{FakeTool, OutputArg};

    use super::*;

    #[tokio::test]
    async fn the_download_waits_until_the_video_is_sent() {
        let fake = FakeUpstream::start().await;
        let tools = tempfile::tempdir().unwrap();
        let info = json!({
            "title": "from yt-dlp",
            "uploader": "Page User",
            "duration": 9.2,
            "timestamp": 1_704_067_200,
            "thumbnail": "https://p16-sign.tiktokcdn-us.com/cover.jpeg",
        });
        let tool = FakeTool::new()
            .stdout(info.to_string())
            .writes(OutputArg::After("-o"), b"video".to_vec())
            .install(tools.path(), "yt-dlp");
        let (_app, engine) =
            TempApp::with_platforms(&fake, json!({ "ytdlp_path": tool.path_string() }));

        let result = engine.parse(VIDEO_LINK).await.unwrap().unwrap();

        assert_eq!(result.title.as_deref(), Some("from yt-dlp"));
        let video = video(&result);
        assert_eq!(video.duration, Some(10));
        assert_eq!(
            video.cover.as_deref(),
            Some("https://p16-sign.tiktokcdn-us.com/cover.jpeg")
        );
        let downloads = || {
            tool.invocations()
                .iter()
                .filter(|args| args.iter().any(|arg| arg == "-o"))
                .count()
        };
        assert_eq!(downloads(), 0, "parsing must not download");

        let path = video.deferred.as_ref().expect("deferred").run().await;
        assert_eq!(std::fs::read(path.unwrap()).unwrap(), b"video");
        assert_eq!(downloads(), 1);
        fake.assert_no_unmatched();
    }

    /// yt-dlp rejects photo links, and finds nothing but the music behind a
    /// `/video/` link to photos.
    #[tokio::test]
    async fn photo_posts_are_read_from_the_page() {
        for (link, path, lookups) in [(PHOTO_LINK, PHOTO_PATH, 0), (VIDEO_LINK, VIDEO_PATH, 1)] {
            let fake = FakeUpstream::start().await;
            fake.route("www.tiktok.com", "GET", path)
                .reply(photo_page(&photo_item()));
            let tools = tempfile::tempdir().unwrap();
            let info = json!({ "title": "TikTok video #1", "duration": 12, "vcodec": "none" });
            let tool = FakeTool::new()
                .stdout(info.to_string())
                .install(tools.path(), "yt-dlp");
            let (_app, engine) =
                TempApp::with_platforms(&fake, json!({ "ytdlp_path": tool.path_string() }));

            let result = engine.parse(link).await.unwrap().unwrap();

            assert_photos_and_music(&result);
            let is_lookup = |args: &&Vec<String>| args.iter().any(|arg| arg == "--dump-json");
            let invocations = tool.invocations();
            assert_eq!(invocations.iter().filter(is_lookup).count(), lookups);
        }
    }

    #[tokio::test]
    async fn a_hanging_tool_leaves_time_for_the_page() {
        let fake = FakeUpstream::start().await;
        fake.route("www.tiktok.com", "GET", VIDEO_PATH)
            .reply(FIXTURES.html("tiktok/mobile_video.html"));
        let tools = tempfile::tempdir().unwrap();
        let tool = tools.path().join("yt-dlp");
        std::fs::write(&tool, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_app, engine) =
            TempApp::with_platforms(&fake, json!({ "ytdlp_path": tool, "parse_timeout": 4 }));

        let result = engine.parse(VIDEO_LINK).await.unwrap().unwrap();

        assert_eq!(video(&result).duration, Some(6));
    }
}
