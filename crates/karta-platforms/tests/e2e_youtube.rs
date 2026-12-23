//! YouTube end to end: metadata from the oEmbed API without yt-dlp, and
//! metadata, video and audio from a fake `yt-dlp` with it.

use karta_core::Platform;
use karta_core::data::Content;
use karta_core::error::ParserError;
use serde_json::json;
use test_harness::{FakeUpstream, Fixtures, Reply, TempApp};

const FIXTURES: Fixtures = Fixtures(env!("CARGO_MANIFEST_DIR"));

#[tokio::test]
async fn short_link_reads_oembed_metadata_and_a_thumbnail_with_a_backup() {
    let fake = FakeUpstream::start().await;
    let oembed = fake
        .route(
            "www.youtube.com",
            "GET",
            "/oembed?url=https://www.youtube.com/watch?v=EKkzbbLYPuI&format=json",
        )
        .reply(FIXTURES.json("youtube_oembed.json"));
    // A missing yt-dlp keeps `--features ytdlp` runs on the oEmbed path.
    let (_app, engine) = TempApp::with_platforms(
        &fake,
        json!({
            "download_media": false,
            "ytb_cookie": "VISITOR_INFO1_LIVE=abc",
            "ytdlp_path": "/nonexistent/yt-dlp",
        }),
    );

    let result = engine
        .parse("https://youtu.be/EKkzbbLYPuI?si=share")
        .await
        .unwrap()
        .expect("youtube link matches");

    assert_eq!(result.platform, Platform::YouTube);
    assert_eq!(result.title.as_deref(), Some("Test YouTube Video Title"));
    assert_eq!(
        result.url.as_deref(),
        Some("https://www.youtube.com/watch?v=EKkzbbLYPuI")
    );
    let author = result.author.as_ref().expect("author");
    assert_eq!(author.name, "TestYouTubeChannel");
    assert_eq!(
        author.url.as_deref(),
        Some("https://www.youtube.com/@TestChannel")
    );
    let Some(Content::Image(thumbnail)) = result.contents.first() else {
        panic!("thumbnail image: {:?}", result.contents);
    };
    // Many videos have no maxresdefault: it answers 404.
    assert_eq!(
        thumbnail.url_candidates(),
        [
            "https://i.ytimg.com/vi/EKkzbbLYPuI/maxresdefault.jpg",
            "https://i.ytimg.com/vi/EKkzbbLYPuI/hqdefault.jpg",
        ]
    );

    let request = oembed.last_request();
    assert_eq!(request.header("cookie"), Some("VISITOR_INFO1_LIVE=abc"));
    assert_eq!(request.header("referer"), Some("https://www.youtube.com/"));
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn an_oembed_answer_without_a_title_is_no_blank_card() {
    let fake = FakeUpstream::start().await;
    fake.route("www.youtube.com", "GET", "/oembed")
        .reply(Reply::ok().json(&json!({
            "type": "video",
            "provider_name": "YouTube",
            "html": "<iframe title=\"gone\"></iframe>",
        })));
    let (_app, engine) = TempApp::with_platforms(
        &fake,
        json!({ "download_media": false, "ytdlp_path": "/nonexistent/yt-dlp" }),
    );

    let error = engine
        .parse("https://www.youtube.com/live/EKkzbbLYPuI")
        .await
        .unwrap_err();

    assert!(
        matches!(error, ParserError::ContentNotFound(_)),
        "{error:?}"
    );
}

#[cfg(all(feature = "ytdlp", unix))]
mod ytdlp {
    use std::path::Path;
    use std::sync::Arc;

    use karta_core::ParserEngine;
    use karta_core::data::{AudioContent, ParseResult, VideoContent};
    use karta_core::message::RenderOutput;
    use test_harness::tools::{FakeTool, InstalledTool, OutputArg};

    use super::*;

    const VIDEO_URL: &str = "https://www.youtube.com/watch?v=EKkzbbLYPuI";
    const OEMBED: &str = "/oembed?url=https://www.youtube.com/watch?v=EKkzbbLYPuI&format=json";

    fn info(overrides: serde_json::Value) -> String {
        let mut info = json!({
            "id": "EKkzbbLYPuI",
            "title": "Test video",
            "channel": "Test Channel",
            "uploader": "Test Channel",
            "channel_url": "https://www.youtube.com/channel/UC123",
            "uploader_url": "https://www.youtube.com/@test",
            "duration": 65,
            "timestamp": 1700000000,
            "thumbnail": "https://i.ytimg.com/vi/EKkzbbLYPuI/maxresdefault.jpg",
            "live_status": "not_live",
        });
        info.as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());
        info.to_string()
    }

    fn fake_ytdlp(dir: &Path, info: &str, media: impl Into<Vec<u8>>) -> InstalledTool {
        FakeTool::new()
            .stdout(info)
            .writes(OutputArg::After("-o"), media)
            .install(dir, "yt-dlp")
    }

    fn engine(
        fake: &FakeUpstream,
        ytdlp_path: &str,
        overrides: serde_json::Value,
    ) -> (TempApp, ParserEngine) {
        let mut config = json!({ "ytdlp_path": ytdlp_path });
        config
            .as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());
        TempApp::with_platforms(fake, config)
    }

    async fn parse(engine: &ParserEngine, text: &str) -> Arc<ParseResult> {
        engine.parse(text).await.unwrap().expect("link matches")
    }

    fn video(result: &ParseResult) -> &VideoContent {
        match result.contents.as_slice() {
            [Content::Video(video)] => video,
            other => panic!("one video: {other:?}"),
        }
    }

    fn audio(result: &ParseResult) -> &AudioContent {
        match result.contents.as_slice() {
            [Content::Image(_), Content::Audio(audio)] => audio,
            other => panic!("thumbnail and audio: {other:?}"),
        }
    }

    /// Runs that were not the `--version` probe or the metadata lookup.
    fn downloads(tool: &InstalledTool) -> usize {
        tool.invocations()
            .iter()
            .filter(|argv| argv.iter().any(|arg| arg == "-o"))
            .count()
    }

    #[tokio::test]
    async fn parsing_reads_metadata_only_and_leaves_the_download_for_later() {
        let fake = FakeUpstream::start().await;
        let dir = tempfile::tempdir().unwrap();
        let description = format!("{} tail", "简介".repeat(300));
        let tool = fake_ytdlp(
            dir.path(),
            &info(json!({ "description": description })),
            "media",
        );
        let (_app, engine) = engine(&fake, &tool.path_string(), json!({}));

        let result = parse(&engine, VIDEO_URL).await;

        assert_eq!(downloads(&tool), 0, "{:?}", tool.invocations());
        assert_eq!(result.title.as_deref(), Some("Test video"));
        let author = result.author.as_ref().unwrap();
        assert_eq!(author.name, "Test Channel");
        assert_eq!(
            author.url.as_deref(),
            Some("https://www.youtube.com/channel/UC123")
        );
        assert_eq!(
            result.text.as_deref(),
            Some(format!("{}…", "简介".repeat(250)).as_str())
        );
        let content = video(&result);
        assert_eq!(content.duration, Some(65));
        assert_eq!(
            content.cover_url_candidates(),
            [
                "https://i.ytimg.com/vi/EKkzbbLYPuI/maxresdefault.jpg",
                "https://i.ytimg.com/vi/EKkzbbLYPuI/hqdefault.jpg",
            ]
        );

        let path = content.deferred.as_ref().unwrap().run().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"media");
        assert_eq!(downloads(&tool), 1);
        fake.assert_no_unmatched();
    }

    #[tokio::test]
    async fn ym_defers_the_audio_download_too() {
        let fake = FakeUpstream::start().await;
        let dir = tempfile::tempdir().unwrap();
        let tool = fake_ytdlp(dir.path(), &info(json!({})), "media");
        let (_app, engine) = engine(&fake, &tool.path_string(), json!({}));

        let result = parse(
            &engine,
            "ym https://music.youtube.com/watch?v=EKkzbbLYPuI&list=RD1",
        )
        .await;

        assert_eq!(downloads(&tool), 0, "{:?}", tool.invocations());
        let content = audio(&result);
        assert_eq!(content.duration, Some(65));
        let path = content.deferred.as_ref().unwrap().run().await.unwrap();
        assert_eq!(path.extension().unwrap(), "flac");
    }

    #[tokio::test]
    async fn live_streams_get_a_card_that_says_so_and_no_download() {
        let fake = FakeUpstream::start().await;
        let dir = tempfile::tempdir().unwrap();
        let live = info(json!({ "is_live": true, "live_status": "is_live", "duration": null }));
        let tool = fake_ytdlp(dir.path(), &live, "media");
        let (_app, engine) = engine(&fake, &tool.path_string(), json!({}));

        for text in [
            "https://www.youtube.com/live/EKkzbbLYPuI",
            "ym https://www.youtube.com/live/EKkzbbLYPuI",
        ] {
            let result = parse(&engine, text).await;
            assert_eq!(
                result.extra.get("status").map(|v| v.as_str()),
                Some("直播中，暂不支持下载"),
                "{text}"
            );
            assert!(
                matches!(result.contents.as_slice(), [Content::Image(_)]),
                "{text}: {:?}",
                result.contents
            );
        }
        assert_eq!(downloads(&tool), 0);
    }

    #[tokio::test]
    async fn size_and_duration_limits_reach_the_user() {
        let two_mib = vec![0u8; 2 * 1024 * 1024];
        for (name, text, limits, notice, runs) in [
            (
                "size",
                VIDEO_URL.to_string(),
                json!({ "max_size": 1 }),
                "超过大小限制（上限 1 MiB）",
                1,
            ),
            (
                "video duration",
                VIDEO_URL.to_string(),
                json!({ "duration_maximum": 60 }),
                "超过时长限制（上限 60 秒）",
                0,
            ),
            (
                "audio duration",
                format!("ym {VIDEO_URL}"),
                json!({ "duration_maximum": 60 }),
                "超过时长限制（上限 60 秒）",
                0,
            ),
        ] {
            let fake = FakeUpstream::start().await;
            for thumbnail in ["maxresdefault", "hqdefault"] {
                fake.route(
                    "i.ytimg.com",
                    "GET",
                    &format!("/vi/EKkzbbLYPuI/{thumbnail}.jpg"),
                )
                .reply(Reply::status(404));
            }
            let dir = tempfile::tempdir().unwrap();
            let tool = fake_ytdlp(dir.path(), &info(json!({})), two_mib.clone());
            let (_app, engine) = engine(&fake, &tool.path_string(), limits);

            let result = parse(&engine, &text).await;
            let media = engine
                .render_parts(&result)
                .await
                .unwrap()
                .pending
                .resolve()
                .await;

            let notices: Vec<String> = media
                .iter()
                .flat_map(|output| match output {
                    RenderOutput::Message(message) => message.segments.iter(),
                    other => panic!("{name}: one message per file: {other:?}"),
                })
                .map(|segment| {
                    assert!(segment.is_failure_notice, "{name}: {segment:?}");
                    segment.text.clone().unwrap_or_default()
                })
                .collect();
            assert_eq!(notices.len(), 1, "{name}: {notices:?}");
            assert!(notices[0].contains(notice), "{name}: {notices:?}");
            assert_eq!(downloads(&tool), runs, "{name}");
        }
    }

    #[tokio::test]
    async fn a_failing_ytdlp_falls_back_to_oembed_for_videos_only() {
        let fake = FakeUpstream::start().await;
        fake.route("www.youtube.com", "GET", OEMBED)
            .reply(FIXTURES.json("youtube_oembed.json"));
        let dir = tempfile::tempdir().unwrap();
        let tool = fake_ytdlp(dir.path(), "not json", "media");
        let (_app, engine) = engine(&fake, &tool.path_string(), json!({}));

        let result = parse(&engine, VIDEO_URL).await;
        assert_eq!(result.title.as_deref(), Some("Test YouTube Video Title"));

        engine
            .parse(&format!("ym {VIDEO_URL}"))
            .await
            .expect_err("oEmbed has no audio");
    }

    #[tokio::test]
    async fn a_hanging_ytdlp_leaves_time_for_oembed() {
        use std::os::unix::fs::PermissionsExt;

        let fake = FakeUpstream::start().await;
        fake.route("www.youtube.com", "GET", OEMBED)
            .reply(FIXTURES.json("youtube_oembed.json"));
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hanging-yt-dlp");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A sibling test that forked while the script was open keeps it busy.
        while std::process::Command::new(&script)
            .arg("--version")
            .status()
            .is_err()
        {
            std::thread::yield_now();
        }
        let (_app, engine) = engine(
            &fake,
            &script.to_string_lossy(),
            json!({ "parse_timeout": 2 }),
        );

        let result = parse(&engine, VIDEO_URL).await;

        assert_eq!(result.title.as_deref(), Some("Test YouTube Video Title"));
    }
}
