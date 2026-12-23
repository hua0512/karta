//! `ParserEngine` end to end with fake parsers: matching, the parse cache and
//! timeout, config loading, and the HTTP retry helper parsers share.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use karta_core::config::{AccessMode, BiliVideoCodec, BiliVideoQuality, EmojiStyleConfig};
use karta_core::download::StreamDownloader;
use karta_core::{Config, ParseResult, ParserEngine, ParserError, Platform, RenderType};
use serde_json::json;
use test_harness::{FakeParser, FakeUpstream, Reply, TempApp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use wreq::dns::{Addrs, Name, Resolve, Resolving};
use wreq::header::HeaderMap;

const LINK: &str = "https://www.bilibili.com/video/BV1xx411c7mD";

fn bilibili_parser() -> FakeParser {
    FakeParser::new(Platform::Bilibili, &[("bv", r"BV[0-9A-Za-z]{10}")])
}

fn offline_downloader(app: &TempApp) -> Arc<StreamDownloader> {
    Arc::new(StreamDownloader::new(app.config(), app.data_path()).unwrap())
}

#[tokio::test]
async fn repeated_link_is_served_from_the_parse_cache() {
    let app = TempApp::new(json!({}));
    let parser = Arc::new(bilibili_parser().returning(ParseResult::new(Platform::Bilibili)));
    let engine = app.engine(offline_downloader(&app), vec![parser.clone()]);

    let first = engine.parse(LINK).await.unwrap().unwrap();
    let second = engine
        .parse(&format!("again: {LINK} !"))
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(parser.calls(), 1);

    engine.clear_cache();
    engine.parse(LINK).await.unwrap().unwrap();
    assert_eq!(parser.calls(), 2);
}

#[tokio::test]
async fn expired_cache_entries_are_parsed_again() {
    let app = TempApp::new(json!({}));
    let parser = Arc::new(bilibili_parser().returning(ParseResult::new(Platform::Bilibili)));
    let engine = app
        .engine(offline_downloader(&app), vec![parser.clone()])
        .with_parse_cache_ttl(Duration::ZERO);

    engine.parse(LINK).await.unwrap().unwrap();
    engine.parse(LINK).await.unwrap().unwrap();
    assert_eq!(parser.calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn hanging_parser_hits_parse_timeout() {
    let app = TempApp::new(json!({ "parse_timeout": 5 }));
    let parser = Arc::new(bilibili_parser().hanging());
    let engine = app.engine(offline_downloader(&app), vec![parser.clone()]);

    // The outer bound turns a missing timeout into a failure, not a hang.
    let error = tokio::time::timeout(Duration::from_secs(60), engine.parse(LINK))
        .await
        .expect("parse_timeout fires before the outer bound")
        .unwrap_err();

    assert!(
        matches!(error, ParserError::Timeout { seconds: 5 }),
        "{error:?}"
    );
    assert_eq!(parser.calls(), 1);
}

#[tokio::test]
async fn first_registered_pattern_wins_over_text_position() {
    let app = TempApp::new(json!({}));
    let bilibili = Arc::new(FakeParser::new(
        Platform::Bilibili,
        &[
            ("bv_with_page", r"BV[0-9A-Za-z]{10}\?p=\d+"),
            ("bv", r"BV[0-9A-Za-z]{10}"),
        ],
    ));
    // Also matches every BV link, but registers after `bilibili`.
    let catch_all = Arc::new(FakeParser::new(
        Platform::Douyin,
        &[("any", r"BV\w+|v\.douyin\.com/\w+")],
    ));
    let engine = app.engine(
        offline_downloader(&app),
        vec![bilibili.clone(), catch_all.clone()],
    );

    let cases = [
        ("BV1xx411c7mD?p=2", Platform::Bilibili, "BV1xx411c7mD?p=2"),
        ("BV1xx411c7mD", Platform::Bilibili, "BV1xx411c7mD"),
        // Registration order decides, not the position in the text.
        (
            "v.douyin.com/abc then BV1xx411c7mD",
            Platform::Bilibili,
            "BV1xx411c7mD",
        ),
        (
            "only v.douyin.com/abc",
            Platform::Douyin,
            "v.douyin.com/abc",
        ),
    ];
    for (text, platform, matched) in cases {
        engine.clear_cache();
        assert!(engine.would_match(text), "{text}");
        assert_eq!(engine.match_platform(text), Some(platform), "{text}");
        let result = engine.parse(text).await.unwrap().expect(text);
        assert_eq!(result.platform, platform, "{text}");
        let parser = if platform == Platform::Bilibili {
            &bilibili
        } else {
            &catch_all
        };
        assert_eq!(
            parser.inputs().last().map(String::as_str),
            Some(matched),
            "{text}"
        );
    }
    assert_eq!(bilibili.calls() + catch_all.calls(), cases.len());

    let text = "no links here";
    assert!(!engine.would_match(text));
    assert_eq!(engine.match_platform(text), None);
    assert!(engine.parse(text).await.unwrap().is_none());
    assert!(engine.parse_and_render(text).await.unwrap().is_none());
    assert_eq!(bilibili.calls() + catch_all.calls(), cases.len());
}

#[tokio::test]
async fn legacy_config_file_loads_and_builds_the_engine() {
    let app = TempApp::new(json!({}));
    let fixture = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/legacy_config.json"
    ))
    .unwrap();
    std::fs::write(app.data_path().join("config.json"), &fixture).unwrap();

    let config = Config::load(app.data_path()).expect("the legacy file must parse");

    assert_eq!(
        std::fs::read(app.data_path().join("config.json")).unwrap(),
        fixture,
        "loading must not rewrite the user's file"
    );
    assert_eq!(config.render_type, RenderType::Image);
    assert_eq!(config.bili_video_quality, BiliVideoQuality::Q1080P60);
    assert_eq!(
        config.bili_video_codecs,
        vec![BiliVideoCodec::HEVC, BiliVideoCodec::AV1]
    );
    assert_eq!(config.emoji_style, EmojiStyleConfig::Google);
    assert_eq!(config.disabled_platforms, vec![Platform::Weibo]);
    assert!(config.access_control.enabled);
    assert_eq!(config.access_control.mode, AccessMode::Whitelist);
    assert_eq!(config.access_control.users, vec![10001]);
    assert_eq!(config.access_control.groups, vec![20002]);
    assert_eq!(config.max_size_bytes(), 50 * 1024 * 1024);
    assert_eq!(config.bili_cookie.as_deref(), Some("SESSDATA=legacy"));

    let engine = ParserEngine::new(config, app.data_path().to_path_buf())
        .expect("the engine builds from the legacy config");
    assert_eq!(engine.config().cache_size, 32);
    assert_eq!(engine.config().parse_timeout, 30);
}

// `get_with_retry` sleeps between attempts; paused time skips the back-off.
// The client has no timeouts that auto-advancing time could trip.
#[tokio::test(start_paused = true)]
async fn get_with_retry_retries_transient_statuses_with_backoff() {
    let fake = FakeUpstream::start().await;
    let client = fake.intercept(wreq::Client::builder()).build().unwrap();
    let get = |path: &str| {
        let url = format!("https://api.example.com{path}");
        let client = client.clone();
        async move {
            karta_core::http::get_with_retry(&client, &url, HeaderMap::new())
                .await
                .expect("a response")
        }
    };

    let flaky = fake
        .route("api.example.com", "GET", "/flaky")
        .reply(Reply::status(503))
        .reply(Reply::status(503))
        .reply(Reply::ok().body("ok"));
    let response = get("/flaky").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert_eq!(flaky.hits(), 3);

    // After the last attempt the retryable status itself is returned.
    let down = fake
        .route("api.example.com", "GET", "/down")
        .reply(Reply::status(503));
    assert_eq!(get("/down").await.status(), 503);
    assert_eq!(down.hits(), 3);

    for (status, retried) in [
        (429, true),
        (500, true),
        (502, true),
        (504, true),
        (403, false),
        (404, false),
    ] {
        let path = format!("/status/{status}");
        let route = fake
            .route("api.example.com", "GET", &path)
            .reply(Reply::status(status))
            .reply(Reply::ok());
        let expected = if retried { (200, 2) } else { (status, 1) };
        let response = get(&path).await;
        assert_eq!(
            (response.status().as_u16(), route.hits()),
            expected,
            "status {status}"
        );
    }
    fake.assert_no_unmatched();
}

async fn redirect_fixture() -> FakeUpstream {
    let fake = FakeUpstream::start().await;
    fake.route("example.com", "GET", "/short")
        .reply(Reply::redirect("/final").set_cookie("ttwid=abc123; Path=/"));
    fake.route("example.com", "GET", "/final")
        .reply(Reply::ok().body("ok"));
    fake
}

#[tokio::test]
async fn resolve_redirect_collects_hop_cookies() {
    let fake = redirect_fixture().await;
    let client = fake.intercept(wreq::Client::builder()).build().unwrap();
    let resolved =
        karta_core::http::resolve_redirect(&client, "https://example.com/short", HeaderMap::new())
            .await
            .unwrap();

    assert_eq!(resolved.final_url, "https://example.com/final");
    assert_eq!(resolved.set_cookies, ["ttwid=abc123; Path=/"]);
    assert_eq!(fake.requests().len(), 2);
    fake.assert_no_unmatched();
}

/// Short links lead wherever their creator chose; the login cookie must stay
/// with the site it belongs to, and the bot's own network off limits.
#[tokio::test]
async fn resolve_redirect_keeps_credentials_and_requests_where_they_belong() {
    let fake = FakeUpstream::start().await;
    let client = fake.intercept(wreq::Client::builder()).build().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("cookie", "SESSDATA=secret".parse().unwrap());
    headers.insert("authorization", "Bearer secret".parse().unwrap());
    headers.insert("user-agent", "agent/1.0".parse().unwrap());

    let first = fake
        .route("short.example", "GET", "/a")
        .reply(Reply::redirect("/b"));
    let same_origin = fake
        .route("short.example", "GET", "/b")
        .reply(Reply::redirect("https://elsewhere.example/c"));
    let elsewhere = fake
        .route("elsewhere.example", "GET", "/c")
        .reply(Reply::redirect("https://short.example/d"));
    let back = fake.route("short.example", "GET", "/d").reply(Reply::ok());

    karta_core::http::resolve_redirect(&client, "https://short.example/a", headers.clone())
        .await
        .unwrap();

    for (route, has_credentials) in [
        (&first, true),
        (&same_origin, true),
        (&elsewhere, false),
        // The other site chose this URL, so they stay off.
        (&back, false),
    ] {
        let request = route.last_request();
        assert_eq!(request.header("cookie").is_some(), has_credentials);
        assert_eq!(request.header("authorization").is_some(), has_credentials);
        assert_eq!(request.header("user-agent"), Some("agent/1.0"));
    }

    fake.route("short.example", "GET", "/inside")
        .reply(Reply::redirect("http://169.254.169.254/latest/meta-data"));
    let url = "https://short.example/inside";
    let error = karta_core::http::resolve_redirect(&client, url, headers.clone())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("not a public address"),
        "{error}"
    );
    let error = karta_core::http::get_with_redirect(&client, url, headers)
        .await
        .unwrap_err();
    assert!(matches!(error, ParserError::Http(_)), "{error:?}");
    fake.assert_no_unmatched();
}

#[tokio::test]
async fn downloads_never_reach_private_addresses() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = TempApp::new(json!({}));
    let downloader = offline_downloader(&app);

    for url in [
        format!("http://127.0.0.1:{port}/a.jpg"),
        // Resolved by the production resolver.
        format!("http://localhost:{port}/a.jpg"),
    ] {
        let error = downloader.download_image(&url, None).await.unwrap_err();
        assert!(error.is_retriable(), "a backup URL may still work: {error}");
    }
    let connected = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
    assert!(connected.is_err(), "a download connected to loopback");
}

#[tokio::test]
async fn audio_is_named_after_its_content_when_the_url_does_not_tell() {
    const CDN: &str = "sf16-music.tiktokcdn-eu.com";
    const MP4: &[u8] = b"\0\0\0\x1cftypM4A music";
    let fake = FakeUpstream::start().await;
    let app = TempApp::new(json!({}));
    let downloader = fake.downloader(app.config(), app.data_path());

    for (path, body, extension) in [
        ("/obj/mp4", MP4, "m4a"),
        ("/obj/mp3", b"ID3\x04 music", "mp3"),
        ("/obj/tiny", b"ID3", "mp3"),
        // A type in the URL is taken at its word.
        ("/obj/song.mp3", MP4, "mp3"),
    ] {
        let route = fake
            .route(CDN, "GET", path)
            .reply(Reply::ok().body(body.to_vec()));
        let url = format!("https://{CDN}{path}");

        // Two requests at once and a later one share a single download.
        let (one, two) = tokio::join!(
            downloader.download_audio(&url, None),
            downloader.download_audio(&url, None),
        );
        let file = one.unwrap();
        assert_eq!(two.unwrap(), file, "{path}");
        assert_eq!(downloader.download_audio(&url, None).await.unwrap(), file);

        assert_eq!(file.extension().unwrap(), extension, "{path}");
        assert_eq!(std::fs::read(&file).unwrap(), body, "{path}");
        assert_eq!(route.hits(), 1, "{path}");
    }
    assert_eq!(app.cache_entries().len(), 4, "{:?}", app.cache_entries());
}

#[tokio::test]
async fn http_errors_do_not_reveal_the_request_url() {
    let app = TempApp::new(json!({}));
    let downloader = offline_downloader(&app);
    let sent = downloader
        .client()
        .get("http://localhost:1/api?token=secret")
        .send()
        .await;
    let error = ParserError::from(sent.unwrap_err());
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains("secret"), "{shown}");
}

#[tokio::test]
async fn get_with_redirect_follows_despite_client_policy() {
    let fake = redirect_fixture().await;
    // The builder does not follow redirects by default; the helper must.
    let client = fake.intercept(wreq::Client::builder()).build().unwrap();
    let response =
        karta_core::http::get_with_redirect(&client, "https://example.com/short", HeaderMap::new())
            .await
            .unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(response.uri().to_string(), "https://example.com/final");
    assert_eq!(fake.requests().len(), 2);
    fake.assert_no_unmatched();
}

/// Test resolver that hands out `addrs` rotated by one position on each lookup,
/// simulating a multi-IP host whose first record blackholes TLS handshakes.
struct SequenceResolver {
    addrs: Vec<SocketAddr>,
    calls: Arc<AtomicUsize>,
}

impl Resolve for SequenceResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let shift = self.calls.fetch_add(1, Ordering::SeqCst) % self.addrs.len();
        let mut rotated = self.addrs.clone();
        rotated.rotate_left(shift);
        Box::pin(async move { Ok(Box::new(rotated.into_iter()) as Addrs) })
    }
}

#[tokio::test]
async fn production_client_retries_stalled_tls_handshake_onto_next_address() {
    // Listener 1 accepts TCP and ignores the TLS ClientHello until dropped,
    // reproducing a blackholed A record that passes TCP SYN/SYN-ACK.
    let blackhole = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blackhole_addr = blackhole.local_addr().unwrap();
    let blackhole_hits = Arc::new(AtomicUsize::new(0));
    let blackhole_counter = Arc::clone(&blackhole_hits);
    let blackhole_task = tokio::spawn(async move {
        let mut parked = Vec::new();
        while let Ok((socket, _)) = blackhole.accept().await {
            blackhole_counter.fetch_add(1, Ordering::SeqCst);
            parked.push(socket);
        }
    });

    // Listener 2 is a healthy HTTPS upstream.
    let fake = FakeUpstream::start().await;
    let get_route = fake
        .route("flaky.example", "GET", "/short")
        .reply(Reply::ok().body("recovered-get"));
    let post_route = fake
        .route("flaky-post.example", "POST", "/submit")
        .reply(Reply::ok().body("recovered-post"));

    let resolve_calls = Arc::new(AtomicUsize::new(0));
    let client = StreamDownloader::production_client_builder(&Config::default())
        .unwrap()
        .connect_timeout(Duration::from_millis(250))
        .dns_resolver(SequenceResolver {
            addrs: vec![blackhole_addr, fake.addr()],
            calls: Arc::clone(&resolve_calls),
        })
        .tls_cert_verification(false)
        .no_proxy()
        .build()
        .unwrap();

    // GET fails on the stalled TLS listener, retries onto the healthy one.
    let resp = client
        .get("https://flaky.example/short")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "recovered-get");
    assert_eq!(get_route.hits(), 1);
    assert_eq!(blackhole_hits.load(Ordering::SeqCst), 1);

    // Connect-phase timeout happens before any HTTP bytes leave the client, so
    // a POST with a reusable body also fails over cleanly to the healthy IP.
    // Use a fresh host so the connection pool does not reuse the GET socket.
    assert_eq!(resolve_calls.load(Ordering::SeqCst) % 2, 0);
    let resp = client
        .post("https://flaky-post.example/submit")
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "recovered-post");
    assert_eq!(post_route.hits(), 1);
    assert_eq!(post_route.last_request().body_str(), "payload");
    assert_eq!(blackhole_hits.load(Ordering::SeqCst), 2);

    blackhole_task.abort();
    fake.assert_no_unmatched();
}

/// Spawn a plain-HTTP listener that drops the first connection right after
/// reading the request headers and answers `200 ok` on subsequent connections.
async fn spawn_drop_first_server() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let attempt = counter.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                if attempt == 1 {
                    // Close before sending response headers.
                    drop(socket);
                    return;
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, hits, task)
}

#[tokio::test]
async fn production_client_retries_post_connect_eof_only_for_idempotent_methods() {
    let (get_addr, get_hits, get_task) = spawn_drop_first_server().await;
    let (post_addr, post_hits, post_task) = spawn_drop_first_server().await;

    let client = StreamDownloader::production_client_builder(&Config::default())
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();

    // Idempotent GET retries after the server closes before sending headers.
    let resp = client
        .get(format!("http://{get_addr}/retry"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");
    assert_eq!(get_hits.load(Ordering::SeqCst), 2);

    // Non-idempotent POST must NOT retry once the request was written.
    let err = client
        .post(format!("http://{post_addr}/once"))
        .body("mutating")
        .send()
        .await
        .unwrap_err();
    assert!(err.is_request(), "{err:?}");
    assert_eq!(post_hits.load(Ordering::SeqCst), 1);

    get_task.abort();
    post_task.abort();
}

#[tokio::test]
async fn production_client_does_not_retry_tls_certificate_errors() {
    // Proxy TCP connections to FakeUpstream (whose self-signed cert fails
    // verification) while counting accepted connections.
    let fake = FakeUpstream::start().await;
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepts);
    let upstream_addr = fake.addr();
    let proxy_task = tokio::spawn(async move {
        while let Ok((mut client_io, _)) = proxy.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut server_io) = tokio::net::TcpStream::connect(upstream_addr).await {
                    let _ = tokio::io::copy_bidirectional(&mut client_io, &mut server_io).await;
                }
            });
        }
    });

    let client = StreamDownloader::production_client_builder(&Config::default())
        .unwrap()
        .dns_resolver(SequenceResolver {
            addrs: vec![proxy_addr],
            calls: Arc::new(AtomicUsize::new(0)),
        })
        .tls_cert_verification(true)
        .no_proxy()
        .build()
        .unwrap();

    let err = client
        .get("https://bad-cert.example/")
        .send()
        .await
        .unwrap_err();
    assert!(err.is_connect(), "{err:?}");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "TLS certificate errors must not be retried"
    );

    proxy_task.abort();
}
