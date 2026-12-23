//! AcFun end to end: the `ajaxpipe=1` video page and its JSON envelope.

use karta_core::Platform;
use karta_core::data::Content;
use serde_json::{Value, json};
use test_harness::{FakeUpstream, Fixtures, Reply, TempApp};

const FIXTURES: Fixtures = Fixtures(env!("CARGO_MANIFEST_DIR"));

#[tokio::test]
async fn ajaxpipe_page_builds_the_video_result() {
    let fake = FakeUpstream::start().await;
    let page = fake
        .route(
            "www.acfun.cn",
            "GET",
            "/v/ac12345678?quickViewId=videoInfo_new&ajaxpipe=1",
        )
        .reply(FIXTURES.html("acfun/ajaxpipe_video_info.txt"));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("看 https://m.acfun.cn/v/?ac=12345678 这个")
        .await
        .unwrap()
        .expect("acfun link matches");

    assert_eq!(result.platform, Platform::AcFun);
    assert_eq!(
        result.url.as_deref(),
        Some("https://www.acfun.cn/v/ac12345678")
    );
    assert_eq!(result.title.as_deref(), Some(r#"测试"AcFun"视频 {第1集}"#));
    assert_eq!(result.text.as_deref(), Some("这是AcFun测试视频描述"));
    assert_eq!(result.timestamp, Some(1_704_067_200));
    assert_eq!(
        result.author.as_ref().map(|a| a.name.as_str()),
        Some("AC测试用户")
    );
    assert_eq!(
        result.author.as_ref().and_then(|a| a.avatar.as_deref()),
        Some("https://imgs.aixifan.com/test_avatar.jpg")
    );
    let Some(Content::Video(video)) = result.contents.first() else {
        panic!("video content: {:?}", result.contents);
    };
    assert_eq!(
        video.url.as_deref(),
        Some("https://tx-safety-video.acfun.cn/test_video.mp4")
    );
    assert_eq!(video.duration, Some(180));
    assert_eq!(
        video.cover.as_deref(),
        Some("https://imgs.aixifan.com/test_cover.jpg")
    );

    assert_eq!(
        page.last_request().header("referer"),
        Some("https://www.acfun.cn/")
    );
    fake.assert_no_unmatched();
}

/// An `ajaxpipe=1` page around `info`.
fn page(info: &Value) -> Reply {
    let html = format!("<script>window.pageInfo = window.videoInfo = {info};</script>");
    let envelope = json!({ "html": html, "js": [] });
    Reply::ok().body(format!("{envelope}/*<!-- fetch-stream -->*/"))
}

/// Two parts, with `url` as the stream of the current one.
fn two_part_info(url: &str) -> Value {
    let play = json!({ "adaptationSet": [{ "representation": [{ "url": url }] }] });
    json!({
        "title": "测试视频",
        "coverUrl": "https://imgs.aixifan.com/test_cover.jpg",
        "videoList": [{ "id": "1", "title": "Part1" }, { "id": "2", "title": "Part2" }],
        "currentVideoInfo": { "durationMillis": 61500, "ksPlayJson": play.to_string() }
    })
}

#[cfg(unix)]
#[tokio::test]
async fn part_link_fetches_that_part_and_remuxes_its_playlist() {
    use test_harness::tools::{FakeTool, OutputArg};

    let playlist = "https://tx-safety-video.acfun.cn/hls/p2.m3u8?pkey=1";
    let tools = tempfile::tempdir().unwrap();
    let ffmpeg = FakeTool::new()
        .writes(OutputArg::Last, "remuxed")
        .install(tools.path(), "ffmpeg");
    let fake = FakeUpstream::start().await;
    fake.route(
        "www.acfun.cn",
        "GET",
        "/v/ac12345678_2?quickViewId=videoInfo_new&ajaxpipe=1",
    )
    .reply(page(&two_part_info(playlist)));
    let (_app, engine) =
        TempApp::with_platforms(&fake, json!({ "ffmpeg_path": ffmpeg.path_string() }));

    let result = engine
        .parse("https://www.acfun.cn/v/ac12345678_2")
        .await
        .unwrap()
        .expect("acfun link matches");

    assert_eq!(
        result.url.as_deref(),
        Some("https://www.acfun.cn/v/ac12345678_2")
    );
    assert_eq!(result.title.as_deref(), Some("测试视频 | 分集 - Part2"));
    let [Content::Video(video)] = result.contents.as_slice() else {
        panic!("expected one video: {:?}", result.contents);
    };
    // A playlist is text: downloading it as the video would send that.
    assert_eq!(video.url, None);
    assert_eq!(video.duration, Some(61));
    assert!(ffmpeg.invocations().is_empty());

    let download = video.deferred.as_ref().expect("a deferred download");
    let path = download.run().await.expect("remux");
    assert_eq!(std::fs::read(path).unwrap(), b"remuxed");
    let argv = ffmpeg.invocations().concat();
    let after = |flag: &str| {
        let at = argv.iter().position(|arg| arg == flag);
        at.and_then(|at| argv.get(at + 1)).map(String::as_str)
    };
    assert_eq!(after("-i"), Some(playlist), "{argv:?}");
    assert_eq!(after("-t"), Some("62"), "{argv:?}");
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn video_without_a_stream_keeps_its_cover() {
    let fake = FakeUpstream::start().await;
    let mut info = two_part_info("");
    info["currentVideoInfo"] = Value::Null;
    fake.route("www.acfun.cn", "GET", "/v/ac12345678")
        .reply(page(&info));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({ "download_media": false }));

    let result = engine
        .parse("https://www.acfun.cn/v/ac12345678")
        .await
        .unwrap()
        .expect("acfun link matches");

    assert_eq!(result.title.as_deref(), Some("测试视频 | 分集 - Part1"));
    let [Content::Image(cover)] = result.contents.as_slice() else {
        panic!("expected the cover: {:?}", result.contents);
    };
    assert_eq!(
        cover.url.as_deref(),
        Some("https://imgs.aixifan.com/test_cover.jpg")
    );
}

/// Run `tool` and return its output.
fn run(tool: &str, args: &[&str]) -> String {
    let output = std::process::Command::new(tool)
        .args(["-v", "error"])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run {tool}: {e}"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{tool}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "needs ffmpeg and ffprobe; CI step Test (external tools)"]
async fn real_ffmpeg_turns_a_playlist_into_a_playable_file() {
    use test_harness::tools::require_tool;

    if !(require_tool("ffmpeg") && require_tool("ffprobe")) {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let playlist = media.path().join("p.m3u8");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-f", "lavfi", "-i", "testsrc=size=64x64:rate=10",
        "-f", "lavfi", "-i", "sine=frequency=440",
        "-t", "4", "-c:v", "mpeg2video", "-g", "10", "-c:a", "aac",
        "-f", "hls", "-hls_time", "2", "-hls_list_size", "0",
        playlist.to_str().unwrap(),
    ]);
    let fake = FakeUpstream::start().await;
    let mut segments = 0;
    for entry in std::fs::read_dir(media.path()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        segments += usize::from(name.ends_with(".ts"));
        fake.route("127.0.0.1", "GET", &format!("/hls/{name}"))
            .reply(Reply::ok().fixture(entry.path()));
    }
    assert!(segments > 1);
    let mut info = two_part_info(&format!("{}/hls/p.m3u8", fake.base_url()));
    info["currentVideoInfo"]["durationMillis"] = json!(4000);
    fake.route("www.acfun.cn", "GET", "/v/ac12345678")
        .reply(page(&info));
    let (_app, engine) = TempApp::with_platforms(&fake, json!({}));
    let result = engine
        .parse("https://www.acfun.cn/v/ac12345678")
        .await
        .unwrap()
        .expect("acfun link matches");
    let [Content::Video(video)] = result.contents.as_slice() else {
        panic!("expected one video: {:?}", result.contents);
    };

    let download = video.deferred.as_ref().expect("a deferred download");
    let path = download.run().await.expect("remux");

    let probe = run(
        "ffprobe",
        &[
            "-show_entries",
            "format=duration:stream=codec_type",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path.to_str().unwrap(),
        ],
    );
    let lines: Vec<&str> = probe.lines().collect();
    assert!(
        lines.contains(&"video") && lines.contains(&"audio"),
        "{probe}"
    );
    let duration = lines.iter().find_map(|line| line.parse::<f64>().ok());
    assert!(
        duration.is_some_and(|seconds| (seconds - 4.0).abs() < 0.5),
        "{probe}"
    );
    let media_requests: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|request| request.path.starts_with("/hls/"))
        .collect();
    assert_eq!(media_requests.len(), segments + 1);
    for request in media_requests {
        assert_eq!(request.header("referer"), Some("https://www.acfun.cn/"));
    }
    fake.assert_no_unmatched();
}
