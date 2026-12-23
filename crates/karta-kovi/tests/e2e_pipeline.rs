//! End-to-end message pipeline: OneBot event in, OneBot API calls out.
//!
//! Every API action answers with success unless a test scripts otherwise,
//! so the process-global reaction and forward-variant latches settle on
//! their first variant here; scenarios that need them unsettled live in
//! their own test files.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use karta_core::data::{AudioContent, Content, DeferredDownload, ImageContent, VideoContent};
use karta_core::{ParseResult, ParserError, Platform};
use serde_json::json;
use test_harness::onebot::{ApiReply, FakeBot, SELF_ID, group_msg, private_msg};
use test_harness::{FakeParser, FakeUpstream, Reply, TempApp, WAIT};
use tokio::sync::Notify;

#[tokio::test]
async fn group_link_acks_replies_then_reacts_success() {
    let parser = Arc::new(bili_parser().returning(bili_result("hello title")));
    let adapter = start(json!({}), vec![parser.clone()]).await;

    let event = group_msg(100, 200, &format!("look {BILI_LINK}"));
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    let calls = adapter.bot.calls();
    let actions: Vec<&str> = calls.iter().map(|call| call.action.as_str()).collect();
    assert_eq!(
        actions,
        ["set_msg_emoji_like", "send_msg", "set_msg_emoji_like"]
    );
    assert_eq!(reactions_for(&calls, id), [REACTION_ACK, REACTION_SUCCESS]);

    let send = &calls[1].params;
    assert_eq!(send["message_type"], "group");
    assert_eq!(send["group_id"], 100);
    // OneBot wire shape: segments carry `type`, never kovi's `kind`.
    assert_eq!(send["message"][0]["type"], "text");
    assert!(send["message"][0].get("kind").is_none());
    assert!(sent_text(&calls[1]).contains("hello title"));

    assert_eq!(parser.inputs(), ["BV1xx411c7mD"]);
}

#[tokio::test]
async fn private_link_replies_to_the_sender() {
    let parser = Arc::new(bili_parser().returning(bili_result("private title")));
    let adapter = start(json!({}), vec![parser]).await;

    let event = private_msg(300, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    let calls = adapter.bot.calls();
    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].params["message_type"], "private");
    assert_eq!(sends[0].params["user_id"], 300);
    assert!(sends[0].params.get("group_id").is_none());
    assert!(sent_text(&sends[0]).contains("private title"));
    assert_eq!(reactions_for(&calls, id), [REACTION_ACK, REACTION_SUCCESS]);
}

#[tokio::test]
async fn rejected_send_reacts_failure() {
    let parser = Arc::new(bili_parser().returning(bili_result("t")));
    let adapter = start(json!({}), vec![parser]).await;
    adapter.bot.script("send_msg", ApiReply::Failed(100));

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_FAILURE)
        .await;

    let calls = adapter.bot.calls();
    assert_eq!(adapter.bot.calls_of("send_msg").len(), 1);
    assert_eq!(reactions_for(&calls, id), [REACTION_ACK, REACTION_FAILURE]);
}

#[tokio::test]
async fn oversized_video_sends_a_notice_and_failure_reaction_after_the_card() {
    let fake = FakeUpstream::start().await;
    let video = fake
        .route("cdn.example", "GET", "/video.mp4")
        .reply(Reply::ok().body(vec![0; 1024 * 1024 + 1]));
    let app = TempApp::new(json!({
        "render_type": "image", "emoji_enabled": false, "max_size": 1,
        "forward_contents": true,
    }));
    let result = bili_result("oversized video").with_content(Content::Video(
        VideoContent::new().with_url("https://cdn.example/video.mp4"),
    ));
    let options = karta_kovi::PluginOptions {
        data_path: Some(app.data_path().to_path_buf()),
        parsers: Some(vec![Arc::new(bili_parser().returning(result))]),
        downloader: Some(fake.downloader(app.config(), app.data_path())),
    };
    let bot = FakeBot::start(move || {
        let options = options.clone();
        async move { karta_kovi::register_plugin_with(options).await }
    })
    .await;
    let adapter = Adapter { bot, app };
    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_FAILURE)
        .await;

    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].params["message"][0]["type"], "image");
    assert!(sent_text(&sends[1]).contains("上限 1 MiB"));
    assert!(adapter.bot.calls_of("send_group_forward_msg").is_empty());
    assert!(adapter.bot.calls_of("upload_group_file").is_empty());
    assert_eq!(
        reactions_for(&adapter.bot.calls(), id),
        [REACTION_ACK, REACTION_FAILURE]
    );
    assert_eq!(video.hits(), 1);
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn failed_file_upload_is_not_hidden_by_a_delivered_header_or_notice() {
    let result = bili_result("video").with_content(Content::Video(
        VideoContent::new().with_path("/tmp/video.mp4".into()),
    ));
    let adapter = start(
        json!({ "need_upload": true }),
        vec![Arc::new(bili_parser().returning(result))],
    )
    .await;
    adapter
        .bot
        .script("upload_group_file", ApiReply::Failed(1200));
    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_FAILURE)
        .await;

    let uploads = adapter.bot.calls_of("upload_group_file");
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].params["name"], "video.mp4");
    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 2);
    assert!(sent_text(&sends[1]).contains("视频发送失败或未获确认"));
    assert_eq!(
        reactions_for(&adapter.bot.calls(), id),
        [REACTION_ACK, REACTION_FAILURE]
    );
}

#[tokio::test]
async fn parse_error_reacts_failure_without_replying() {
    let parser = Arc::new(bili_parser().failing(|| ParserError::Parse("boom".into())));
    let adapter = start(json!({}), vec![parser.clone()]).await;

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_FAILURE)
        .await;

    let calls = adapter.bot.calls();
    assert!(adapter.bot.calls_of("send_msg").is_empty(), "{calls:#?}");
    assert_eq!(reactions_for(&calls, id), [REACTION_ACK, REACTION_FAILURE]);
    assert_eq!(parser.calls(), 1);
}

#[tokio::test]
async fn parse_time_media_limit_sends_a_safe_notice() {
    let parser = bili_parser().failing(|| {
        ParserError::Download(karta_core::error::DownloadError::DurationTooLong {
            duration: 600,
            limit: 480,
        })
        .with_context(
            karta_core::Platform::Bilibili,
            "https://cdn.example/?token=private",
        )
    });
    let adapter = start(json!({}), vec![Arc::new(parser)]).await;
    adapter
        .push_and_wait_reaction(group_msg(100, 200, BILI_LINK), REACTION_FAILURE)
        .await;

    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 1);
    let notice = sent_text(&sends[0]);
    assert!(notice.contains("上限 480 秒"));
    assert!(!notice.contains("token=private"));
}

#[tokio::test]
async fn bundle_is_sent_as_a_group_forward() {
    let result = bili_result("bundle title")
        .with_text("body text")
        .with_content(Content::Image(
            ImageContent::new().with_url("https://img.example/a.jpg"),
        ));
    let parser = Arc::new(bili_parser().returning(result));
    let adapter = start(json!({ "forward_contents": true }), vec![parser]).await;

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    let calls = adapter.bot.calls();
    assert!(adapter.bot.calls_of("send_msg").is_empty(), "{calls:#?}");
    let forwards = adapter.bot.calls_of("send_group_forward_msg");
    assert_eq!(forwards.len(), 1);
    let params = &forwards[0].params;
    assert_eq!(params["group_id"], 100);

    // Header, body text, image: one node each, with typed OneBot content.
    let nodes = params["messages"]
        .as_array()
        .expect("nodes under `messages`");
    assert_eq!(nodes.len(), 3, "{nodes:#?}");
    assert!(nodes.iter().all(|node| node["type"] == "node"));
    let content = |i: usize| &nodes[i]["data"]["content"][0];
    assert_eq!(content(0)["type"], "text");
    assert!(
        content(0)["data"]["text"]
            .as_str()
            .unwrap()
            .contains("bundle title")
    );
    assert_eq!(content(1)["type"], "text");
    assert_eq!(content(1)["data"]["text"], "body text");
    assert_eq!(content(2)["type"], "image");
    assert_eq!(content(2)["data"]["file"], "https://img.example/a.jpg");
    assert!(content(2).get("kind").is_none());

    assert_eq!(reactions_for(&calls, id), [REACTION_ACK, REACTION_SUCCESS]);
}

#[tokio::test]
async fn own_and_sent_messages_make_no_api_calls() {
    let parser = Arc::new(bili_parser().returning(bili_result("t")));
    let adapter = start(json!({}), vec![parser.clone()]).await;

    // The bot's own message, as some implementations echo it back.
    adapter
        .assert_ignored(
            group_msg(100, SELF_ID, BILI_LINK),
            group_msg(100, 200, BILI_LINK),
        )
        .await;

    // NapCat's `message_sent` report of an outgoing message.
    let mut sent = group_msg(100, 201, OTHER_BILI_LINK);
    sent["post_type"] = json!("message_sent");
    adapter
        .assert_ignored(sent, private_msg(300, BILI_LINK))
        .await;

    // Only the probe was parsed; the second probe hit the parse cache.
    assert_eq!(parser.inputs(), ["BV1xx411c7mD"]);
}

#[tokio::test]
async fn json_card_url_is_parsed() {
    let parser = Arc::new(bili_parser().returning(bili_result("card title")));
    let adapter = start(json!({}), vec![parser.clone()]).await;

    let card = json!({ "meta": { "detail_1": {
        "title": "哔哩哔哩",
        "qqdocurl": BILI_LINK,
    } } });
    let mut event = group_msg(100, 200, "");
    event["message"] = json!([{ "type": "json", "data": { "data": card.to_string() } }]);
    event["raw_message"] = json!("[CQ:json]");
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    assert_eq!(parser.inputs(), ["BV1xx411c7mD"]);
    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 1);
    assert!(sent_text(&sends[0]).contains("card title"));
}

#[tokio::test]
async fn forward_all_messages_flattens_card_bundle_and_video_into_one_forward() {
    let result = bili_result("all-in-one title")
        .with_text("post body")
        .with_content(Content::Image(
            ImageContent::new().with_url("https://img.example/a.jpg"),
        ))
        .with_content(Content::Video(
            VideoContent::new().with_path("/tmp/demo.mp4".into()),
        ));
    let parser = Arc::new(bili_parser().returning(result));
    let adapter = start(
        json!({
            "forward_contents": true,
            "forward_all_messages": true,
        }),
        vec![parser],
    )
    .await;

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    assert!(adapter.bot.calls_of("send_msg").is_empty());
    let forwards = adapter.bot.calls_of("send_group_forward_msg");
    assert_eq!(forwards.len(), 1);
    let nodes = forwards[0].params["messages"]
        .as_array()
        .expect("nodes under `messages`");
    // Flattened without nested forwards: header, body text, image, video.
    assert_eq!(nodes.len(), 4, "{nodes:#?}");
    assert_eq!(nodes[0]["data"]["content"][0]["type"], "text");
    assert_eq!(nodes[1]["data"]["content"][0]["type"], "text");
    assert_eq!(nodes[2]["data"]["content"][0]["type"], "image");
    assert_eq!(nodes[3]["data"]["content"][0]["type"], "video");
    assert_eq!(
        reactions_for(&adapter.bot.calls(), id),
        [REACTION_ACK, REACTION_SUCCESS]
    );
}

#[tokio::test]
async fn forward_all_messages_keeps_audio_and_uploaded_video_standalone() {
    // Audio (`record`) cannot be placed inside QQ merged-forward nodes.
    let audio_result = bili_result("audio title").with_content(Content::Audio(
        AudioContent::new().with_path("/tmp/voice.mp3".into()),
    ));
    let adapter = start(
        json!({ "forward_all_messages": true }),
        vec![Arc::new(bili_parser().returning(audio_result))],
    )
    .await;

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    let forwards = adapter.bot.calls_of("send_group_forward_msg");
    assert_eq!(forwards.len(), 1);
    let nodes = forwards[0].params["messages"].as_array().unwrap();
    assert_eq!(
        nodes.len(),
        1,
        "only header should be forwarded: {nodes:#?}"
    );
    assert_eq!(nodes[0]["data"]["content"][0]["type"], "text");
    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].params["message"][0]["type"], "record");
    assert_eq!(
        reactions_for(&adapter.bot.calls(), id),
        [REACTION_ACK, REACTION_SUCCESS]
    );

    // `need_upload: true` must still deliver videos through upload_group_file.
    let video_result = bili_result("video title").with_content(Content::Video(
        VideoContent::new().with_path("/tmp/clip.mp4".into()),
    ));
    let adapter = start(
        json!({ "forward_all_messages": true, "need_upload": true }),
        vec![Arc::new(bili_parser().returning(video_result))],
    )
    .await;

    let event = group_msg(100, 200, OTHER_BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_SUCCESS)
        .await;

    let forwards = adapter.bot.calls_of("send_group_forward_msg");
    assert_eq!(forwards.len(), 1);
    let nodes = forwards[0].params["messages"].as_array().unwrap();
    assert_eq!(
        nodes.len(),
        1,
        "video must not be put into forward: {nodes:#?}"
    );
    let uploads = adapter.bot.calls_of("upload_group_file");
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].params["name"], "clip.mp4");
    assert_eq!(
        reactions_for(&adapter.bot.calls(), id),
        [REACTION_ACK, REACTION_SUCCESS]
    );
}

#[tokio::test]
async fn image_mode_reports_an_unreachable_image_instead_of_forwarding_its_url() {
    // Mirrors the live-room failure: image mode + download_media +
    // forward_contents where the single cover image cannot be downloaded.
    // Its URL must not go into a forward request, which would fail as a whole;
    // the sender is told about it instead.
    let result = bili_result("unreachable cover").with_content(Content::Image(
        ImageContent::new().with_url("http://127.0.0.1:1/dead-cover.jpg"),
    ));
    let adapter = start(
        json!({
            "render_type": "image",
            "download_media": true,
            "forward_contents": true,
            "emoji_enabled": false,
            "append_url": false,
        }),
        vec![Arc::new(bili_parser().returning(result))],
    )
    .await;

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter
        .push_and_wait_reaction(event, REACTION_FAILURE)
        .await;

    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 2, "{sends:#?}");
    assert_eq!(sends[0].params["message"][0]["type"], "image");
    assert_eq!(sent_text(&sends[1]), "1 张图片下载失败。");
    assert!(
        adapter.bot.calls_of("send_group_forward_msg").is_empty(),
        "dead image URL must not trigger a forward send"
    );
    assert_eq!(
        reactions_for(&adapter.bot.calls(), id),
        [REACTION_ACK, REACTION_FAILURE]
    );
}

/// A video whose download finishes once `release` is notified.
fn slow_video(release: &Arc<Notify>) -> Content {
    let release = release.clone();
    let download = DeferredDownload::new(move || {
        let release = release.clone();
        async move {
            release.notified().await;
            Ok(PathBuf::from("/tmp/slow.mp4"))
        }
    });
    Content::Video(VideoContent::new().with_deferred(download))
}

#[tokio::test]
async fn slow_video_delays_neither_its_card_nor_other_links() {
    let release = Arc::new(Notify::new());
    let slow = Arc::new(
        FakeParser::new(Platform::Bilibili, &[("bv", r"BV1xx411c7mD")])
            .returning(bili_result("slow one").with_content(slow_video(&release))),
    );
    let quick = Arc::new(
        FakeParser::new(Platform::Weibo, &[("weibo", r"weibo\.com/\d+")])
            .returning(ParseResult::new(Platform::Weibo).with_title("quick one")),
    );
    let adapter = start(
        json!({ "download_media": true, "max_concurrent_parses": 1 }),
        vec![slow, quick],
    )
    .await;

    let event = group_msg(100, 200, BILI_LINK);
    let id = message_id(&event);
    adapter.bot.push(event);
    let card = adapter.bot.wait_for_call("send_msg", 1, WAIT).await;
    assert!(sent_text(&card).contains("slow one"));

    // The video still downloads, and the only parse slot is free again.
    adapter
        .push_and_wait_reaction(group_msg(100, 201, "https://weibo.com/1"), REACTION_SUCCESS)
        .await;
    assert_eq!(reactions_for(&adapter.bot.calls(), id), [REACTION_ACK]);

    release.notify_one();
    adapter.wait_reaction(id, REACTION_SUCCESS).await;
    let sends = adapter.bot.calls_of("send_msg");
    assert_eq!(sends.len(), 3, "{sends:#?}");
    assert_eq!(sends[2].params["message"][0]["type"], "video");
}

#[tokio::test]
async fn forward_all_messages_waits_for_the_video() {
    let release = Arc::new(Notify::new());
    release.notify_one();
    let result = bili_result("with video").with_content(slow_video(&release));
    let adapter = start(
        json!({ "download_media": true, "forward_all_messages": true }),
        vec![Arc::new(bili_parser().returning(result))],
    )
    .await;

    adapter
        .push_and_wait_reaction(group_msg(100, 200, BILI_LINK), REACTION_SUCCESS)
        .await;

    assert_eq!(adapter.bot.calls_of("send_group_forward_msg").len(), 1);
    assert!(adapter.bot.calls_of("send_msg").is_empty());
}

#[tokio::test]
async fn parser_panic_reacts_failure_and_later_links_still_work() {
    let broken = Arc::new(
        FakeParser::new(Platform::Weibo, &[("weibo", r"weibo\.com/\d+")])
            .failing(|| -> ParserError { panic!("parser bug") }),
    );
    let working = Arc::new(bili_parser().returning(bili_result("fine")));
    let adapter = start(json!({ "max_concurrent_parses": 1 }), vec![broken, working]).await;

    adapter
        .push_and_wait_reaction(group_msg(100, 200, "https://weibo.com/1"), REACTION_FAILURE)
        .await;
    adapter
        .push_and_wait_reaction(group_msg(100, 200, BILI_LINK), REACTION_SUCCESS)
        .await;
}

#[tokio::test]
async fn whitelist_accepts_listed_users_and_listed_groups() {
    let parser = Arc::new(bili_parser().returning(bili_result("t")));
    let adapter = start(
        json!({ "access_control": {
            "enabled": true, "mode": "whitelist", "users": [200], "groups": [100],
        }}),
        vec![parser],
    )
    .await;

    // Accepted: listed user anywhere, anyone in a listed group.
    for event in [
        private_msg(200, BILI_LINK),
        group_msg(101, 200, BILI_LINK),
        group_msg(100, 201, BILI_LINK),
    ] {
        adapter
            .push_and_wait_reaction(event, REACTION_SUCCESS)
            .await;
    }
    for event in [group_msg(101, 201, BILI_LINK), private_msg(201, BILI_LINK)] {
        adapter
            .assert_ignored(event, group_msg(100, 200, BILI_LINK))
            .await;
    }
    // Admins are not locked out by a list that lacks them.
    let reply = adapter.admin_command(admin_msg(None, "/status")).await;
    assert!(!reply.is_empty());
}

#[tokio::test]
async fn blacklisted_user_is_ignored_in_groups_too() {
    let parser = Arc::new(bili_parser().returning(bili_result("t")));
    let adapter = start(
        json!({ "access_control": {
            "enabled": true, "mode": "blacklist", "users": [200], "groups": [101],
        }}),
        vec![parser],
    )
    .await;

    for event in [
        group_msg(100, 200, BILI_LINK),
        private_msg(200, BILI_LINK),
        group_msg(101, 201, BILI_LINK),
    ] {
        adapter
            .assert_ignored(event, group_msg(100, 201, BILI_LINK))
            .await;
    }
}

#[tokio::test]
async fn user_over_the_rate_limit_is_ignored() {
    let parser = Arc::new(bili_parser().returning(bili_result("t")));
    let adapter = start(json!({ "user_parses_per_minute": 1 }), vec![parser]).await;

    adapter
        .push_and_wait_reaction(group_msg(100, 200, BILI_LINK), REACTION_SUCCESS)
        .await;
    adapter
        .assert_ignored(
            group_msg(100, 200, BILI_LINK),
            group_msg(100, 201, BILI_LINK),
        )
        .await;
}

#[tokio::test]
async fn invalid_config_keeps_the_plugin_from_answering() {
    let app = TempApp::new(json!({}));
    let config = app.data_path().join("config.json");
    std::fs::write(&config, "{ \"max_size\": ").unwrap();
    let parser = Arc::new(bili_parser().returning(bili_result("t")));
    let bot = start_on(&app, vec![parser.clone()]).await;

    bot.push(group_msg(100, 200, BILI_LINK));
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(bot.calls().is_empty(), "{:#?}", bot.calls());
    assert_eq!(parser.calls(), 0);
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "{ \"max_size\": ",
        "the operator's file is left for them to fix"
    );
}
