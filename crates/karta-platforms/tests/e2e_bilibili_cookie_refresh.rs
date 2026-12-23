//! Bilibili web cookie refresh end to end against the fake upstream:
//! `cookie/info` → correspond page → `cookie/refresh` → `confirm/refresh`,
//! and what the credential, the shared store and `bilibili_cookies.json`
//! hold afterwards.

use std::time::{Duration, Instant};

use karta_core::ParserError;
use karta_platforms::{BiliCredential, CredentialManager, QrLoginState, RefreshOutcome};
use serde_json::json;
use test_harness::{CapturedRequest, FakeUpstream, Reply, Route, TempApp};

const API: &str = "api.bilibili.com";
const PASSPORT: &str = "passport.bilibili.com";
const WWW: &str = "www.bilibili.com";

const COOKIE_INFO: &str = "/x/passport-login/web/cookie/info";
const CORRESPOND: &str = "/correspond/1/";
const COOKIE_REFRESH: &str = "/x/passport-login/web/cookie/refresh";
const CONFIRM_REFRESH: &str = "/x/passport-login/web/confirm/refresh";
const QR_POLL: &str = "/x/passport-login/web/qrcode/poll?qrcode_key=key";

const OLD_COOKIE: &str =
    "SESSDATA=old-sess; bili_jct=old-csrf; buvid3=b3; DedeUserID=42; ac_time_value=old-token";

/// What requests send of [`OLD_COOKIE`]: everything but the refresh token.
const OLD_SENT: &str = "SESSDATA=old-sess; bili_jct=old-csrf; buvid3=b3; DedeUserID=42";
/// The same for the credential that [`refreshed`] leads to.
const NEW_SENT: &str = "SESSDATA=new-sess; bili_jct=new-csrf; buvid3=b3; DedeUserID=42";

/// `data.timestamp` the fake `cookie/info` hands out (the docs' example).
const TIMESTAMP: i64 = 1684466082562;
const REFRESH_CSRF: &str = "b0cc8411ded2f9db2cff2edb3123acac";

fn nav(logged_in: bool) -> Reply {
    Reply::ok().json(&json!({
        "code": if logged_in { 0 } else { -101 },
        "data": { "isLogin": logged_in }
    }))
}

fn cookie_info(refresh: bool) -> Reply {
    Reply::ok().json(&json!({
        "code": 0,
        "message": "0",
        "ttl": 1,
        "data": { "refresh": refresh, "timestamp": TIMESTAMP }
    }))
}

/// The correspond page as the docs show it, trimmed.
fn correspond_page() -> Reply {
    Reply::ok()
        .content_type("text/html; charset=utf-8")
        .body(format!(
            r#"<!DOCTYPE html><html lang="zh-Hans"><head><title>Correspond</title></head>
<body><div id="1-name">{REFRESH_CSRF}</div><div id="token-iframe-app"></div></body></html>"#
        ))
        .gzip()
}

/// A successful `cookie/refresh`: the new cookies and refresh token.
fn refreshed() -> Reply {
    let set = |cookie: &str| format!("{cookie}; Path=/; Domain=bilibili.com");
    Reply::ok()
        .set_cookie(&set("SESSDATA=new-sess"))
        .set_cookie(&set("bili_jct=new-csrf"))
        .set_cookie(&set("DedeUserID=42"))
        .set_cookie(&set("DedeUserID__ckMd5=md5"))
        .set_cookie(&set("sid=sid"))
        .json(&json!({
            "code": 0,
            "message": "0",
            "ttl": 1,
            "data": { "status": 0, "message": "", "refresh_token": "new-token" }
        }))
}

fn api_code(code: i64) -> Reply {
    Reply::ok().json(&json!({ "code": code, "message": "error", "ttl": 1 }))
}

/// A credential manager on the fake upstream, initialised from
/// `config_cookie` (which `init` validates and saves to the file).
struct Bili {
    fake: FakeUpstream,
    app: TempApp,
    cm: CredentialManager,
    nav: Route,
}

impl Bili {
    async fn start(config_cookie: &str) -> Self {
        let fake = FakeUpstream::start().await;
        let nav = fake
            .route(API, "GET", "/x/web-interface/nav")
            .reply(nav(true));
        let app = TempApp::new(json!({}));
        let cm = CredentialManager::new(fake.client(app.config()), app.data_path());
        cm.init(Some(config_cookie)).await.expect("init");
        assert!(cm.has_credential().await);
        Self { fake, app, cm, nav }
    }

    /// A second process with the same data directory.
    async fn restart(&self, config_cookie: Option<&str>) -> CredentialManager {
        let cm = CredentialManager::new(self.fake.client(self.app.config()), self.app.data_path());
        cm.init(config_cookie).await.expect("init");
        cm
    }

    fn info(&self, refresh: bool) -> Route {
        self.fake
            .route(PASSPORT, "GET", COOKIE_INFO)
            .reply(cookie_info(refresh))
    }

    fn correspond(&self) -> Route {
        self.fake
            .route_prefix(WWW, "GET", CORRESPOND)
            .reply(correspond_page())
    }

    fn refresh(&self, reply: Reply) -> Route {
        self.fake
            .route(PASSPORT, "POST", COOKIE_REFRESH)
            .reply(reply)
    }

    fn confirm(&self, reply: Reply) -> Route {
        self.fake
            .route(PASSPORT, "POST", CONFIRM_REFRESH)
            .reply(reply)
    }

    fn saved(&self) -> String {
        std::fs::read_to_string(self.app.data_path().join("bilibili_cookies.json"))
            .expect("read bilibili_cookies.json")
    }

    async fn cookie(&self) -> String {
        self.cm.get_cookie_string().await.expect("credential")
    }

    /// Paths requested after `init` (which only calls nav).
    fn paths_after_init(&self) -> Vec<String> {
        self.fake
            .requests()
            .into_iter()
            .filter(|r| r.host != API)
            .map(|r| r.path)
            .collect()
    }
}

fn saved_credential(json: &str) -> BiliCredential {
    serde_json::from_str(json).expect("saved credential parses")
}

/// Form fields of a urlencoded request body.
fn form(request: &CapturedRequest) -> Vec<(String, String)> {
    url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect()
}

fn pairs(fields: &[(&str, &str)]) -> Vec<(String, String)> {
    fields
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Value of cookie `name` in the request's `Cookie` header.
fn cookie_value(request: &CapturedRequest, name: &str) -> Option<String> {
    request
        .header("cookie")?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

#[tokio::test]
async fn requested_refresh_swaps_cookies_everywhere_and_confirms_with_the_old_token() {
    let bili = Bili::start(OLD_COOKIE).await;
    let info = bili.info(true);
    let correspond = bili.correspond();
    let refresh = bili.refresh(refreshed());
    let confirm = bili.confirm(Reply::ok().json(&json!({ "code": 0, "message": "0", "ttl": 1 })));
    let shared = bili.cm.shared_credential();

    let outcome = bili.cm.refresh_if_requested().await.expect("refresh");
    assert_eq!(outcome, RefreshOutcome::Refreshed);
    bili.fake.assert_no_unmatched();
    assert_eq!(
        bili.paths_after_init(),
        [
            COOKIE_INFO.to_string(),
            correspond.last_request().path,
            COOKIE_REFRESH.to_string(),
            CONFIRM_REFRESH.to_string(),
        ]
    );

    // 1. cookie/info: the csrf of the current cookie.
    let info = info.last_request();
    assert_eq!(info.query_param("csrf").as_deref(), Some("old-csrf"));
    assert_eq!(cookie_value(&info, "SESSDATA").as_deref(), Some("old-sess"));

    // 2. correspond page: an RSA-1024 ciphertext as lowercase hex.
    let page = correspond.last_request();
    let path = page.path.strip_prefix(CORRESPOND).unwrap();
    assert_eq!(path.len(), 256, "{path}");
    assert!(
        path.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{path}"
    );
    assert_eq!(cookie_value(&page, "SESSDATA").as_deref(), Some("old-sess"));

    // 3. cookie/refresh: old cookie, old token, the page's refresh_csrf.
    let refresh = refresh.last_request();
    assert_eq!(
        form(&refresh),
        pairs(&[
            ("csrf", "old-csrf"),
            ("refresh_csrf", REFRESH_CSRF),
            ("source", "main_web"),
            ("refresh_token", "old-token"),
        ])
    );
    assert_eq!(
        cookie_value(&refresh, "SESSDATA").as_deref(),
        Some("old-sess")
    );

    // 4. confirm/refresh: new cookie and its csrf, but the OLD token.
    let confirm = confirm.last_request();
    assert_eq!(
        form(&confirm),
        pairs(&[("csrf", "new-csrf"), ("refresh_token", "old-token")])
    );
    assert_eq!(
        cookie_value(&confirm, "SESSDATA").as_deref(),
        Some("new-sess")
    );
    assert_eq!(
        cookie_value(&confirm, "bili_jct").as_deref(),
        Some("new-csrf")
    );

    // The new credential is live, shared with parsers, and saved.
    assert_eq!(bili.cookie().await, NEW_SENT);
    let live = shared.read().await.clone().expect("shared credential");
    assert_eq!(live.to_cookie_string(), NEW_SENT);
    assert_eq!(live.refresh_token.as_deref(), Some("new-token"));
    let saved = saved_credential(&bili.saved());
    assert_eq!(saved.to_cookie_string(), NEW_SENT);
    assert_eq!(saved.ac_time_value.as_deref(), Some("new-token"));

    // The refresh token travels in the forms above, never as a cookie.
    for request in bili.fake.requests() {
        let cookie = request.header("cookie").unwrap_or_default();
        assert!(!cookie.contains("ac_time_value"), "{}", request.path);
        assert!(!cookie.contains("-token"), "{}", request.path);
    }
}

#[tokio::test]
async fn no_refresh_requested_means_one_check_and_no_change() {
    let bili = Bili::start(OLD_COOKIE).await;
    let info = bili.info(false);
    let before = bili.saved();

    let outcome = bili.cm.refresh_if_requested().await.expect("check");
    assert_eq!(outcome, RefreshOutcome::NotNeeded);
    assert_eq!(info.hits(), 1);
    assert_eq!(bili.paths_after_init(), [COOKIE_INFO]);
    assert_eq!(bili.cookie().await, OLD_SENT);
    assert_eq!(bili.saved(), before);
}

#[tokio::test]
async fn rejected_refresh_keeps_the_old_credential_and_file() {
    let bili = Bili::start(OLD_COOKIE).await;
    bili.info(true);
    bili.correspond();
    let refresh = bili.refresh(api_code(86095));
    let confirm = bili.confirm(api_code(0));
    let before = bili.saved();

    let error = bili.cm.refresh_if_requested().await.unwrap_err();
    let ParserError::Context { source, url, .. } = &error else {
        panic!("unexpected error: {error}");
    };
    assert!(
        matches!(**source, ParserError::Api { code: 86095, .. }),
        "{error}"
    );
    assert!(url.ends_with(COOKIE_REFRESH), "{url}");
    assert!(!error.to_string().contains("old-csrf"), "{error}");

    assert_eq!(refresh.hits(), 1);
    assert_eq!(confirm.hits(), 0);
    assert_eq!(bili.cookie().await, OLD_SENT);
    assert_eq!(bili.saved(), before);
}

#[tokio::test]
async fn failed_confirm_keeps_the_new_credential() {
    let bili = Bili::start(OLD_COOKIE).await;
    bili.info(true);
    bili.correspond();
    bili.refresh(refreshed());
    let confirm = bili.confirm(api_code(-111));

    let error = bili.cm.refresh_if_requested().await.unwrap_err();
    assert!(error.to_string().contains("-111"), "{error}");
    assert_eq!(confirm.hits(), 1);

    // cookie/refresh spent the old token: only the new credential can be
    // refreshed again.
    assert_eq!(bili.cookie().await, NEW_SENT);
    let saved = saved_credential(&bili.saved());
    assert_eq!(saved.to_cookie_string(), NEW_SENT);
    assert_eq!(saved.ac_time_value.as_deref(), Some("new-token"));
}

#[tokio::test]
async fn cookie_without_ac_time_value_cannot_be_refreshed() {
    let bili = Bili::start("SESSDATA=old-sess; bili_jct=old-csrf; DedeUserID=42").await;
    bili.info(true);

    let outcome = bili.cm.refresh_if_requested().await.expect("check");
    assert_eq!(outcome, RefreshOutcome::MissingRefreshToken);
    assert!(bili.paths_after_init().is_empty());
}

/// The two requests of a QR login that succeeds at the first poll.
fn qr_login(fake: &FakeUpstream) -> Route {
    fake.route(PASSPORT, "GET", "/x/passport-login/web/qrcode/generate")
        .reply(Reply::ok().json(&json!({
            "code": 0,
            "data": { "url": "https://passport.example/qr", "qrcode_key": "key" }
        })));
    fake.route(PASSPORT, "GET", QR_POLL).reply(
        Reply::ok()
            .set_cookie("SESSDATA=qr-sess; Path=/; Domain=bilibili.com")
            .set_cookie("bili_jct=qr-csrf; Path=/; Domain=bilibili.com")
            .set_cookie("DedeUserID=42; Path=/; Domain=bilibili.com")
            .json(&json!({
                "code": 0,
                "data": { "code": 0, "message": "", "refresh_token": "qr-token" }
            })),
    )
}

#[tokio::test]
async fn saved_refresh_is_used_until_the_config_cookie_is_replaced() {
    let bili = Bili::start(OLD_COOKIE).await;
    bili.info(true);
    bili.correspond();
    bili.refresh(refreshed());
    bili.confirm(api_code(0));
    bili.cm.refresh_if_requested().await.expect("refresh");
    let refreshed_file = bili.saved();
    assert_eq!(bili.nav.hits(), 1);

    // Restart with the same cookie in config. Bilibili would still accept
    // it, but the saved one is its successor.
    let restarted = bili.restart(Some(OLD_COOKIE)).await;
    assert_eq!(bili.nav.hits(), 2);
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some(NEW_SENT)
    );
    assert_eq!(bili.saved(), refreshed_file);

    // A cookie newly pasted into config wins, and stays in use after that.
    let fresh = "SESSDATA=fresh-sess; bili_jct=fresh-csrf; ac_time_value=fresh-token";
    let fresh_sent = "SESSDATA=fresh-sess; bili_jct=fresh-csrf";
    for hits in [3, 4] {
        let restarted = bili.restart(Some(fresh)).await;
        assert_eq!(bili.nav.hits(), hits);
        assert_eq!(
            restarted.get_cookie_string().await.as_deref(),
            Some(fresh_sent)
        );
        let saved = saved_credential(&bili.saved());
        assert_eq!(saved.to_cookie_string(), fresh_sent);
        assert_eq!(saved.ac_time_value.as_deref(), Some("fresh-token"));
    }
}

#[tokio::test]
async fn qr_login_survives_a_restart_with_the_old_config_cookie() {
    let bili = Bili::start(OLD_COOKIE).await;
    qr_login(&bili.fake);
    bili.cm.generate_qr_code().await.expect("qr code");
    let state = bili.cm.poll_qr_state().await.expect("poll");
    assert_eq!(state, QrLoginState::Success);

    let restarted = bili.restart(Some(OLD_COOKIE)).await;
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some("SESSDATA=qr-sess; bili_jct=qr-csrf; DedeUserID=42")
    );
    let credential = restarted.get_credential().await.expect("credential");
    assert_eq!(credential.refresh_token.as_deref(), Some("qr-token"));
}

#[tokio::test]
async fn rejected_credential_falls_back_to_the_other_one() {
    // The saved one expired: the config cookie takes over and is saved.
    let bili = Bili::start(OLD_COOKIE).await;
    bili.info(true);
    bili.correspond();
    bili.refresh(refreshed());
    bili.confirm(api_code(0));
    bili.cm.refresh_if_requested().await.expect("refresh");
    bili.nav.clone().reply(nav(false)).reply(nav(true));
    let restarted = bili.restart(Some(OLD_COOKIE)).await;
    assert_eq!(bili.nav.hits(), 3);
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some(OLD_SENT)
    );
    let good_file = bili.saved();
    assert_eq!(saved_credential(&good_file).to_cookie_string(), OLD_SENT);

    // A new config cookie that Bilibili refuses leaves the saved one in use.
    bili.nav.clone().reply(nav(false)).reply(nav(true));
    let restarted = bili
        .restart(Some("SESSDATA=typo; bili_jct=typo-csrf"))
        .await;
    assert_eq!(bili.nav.hits(), 5);
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some(OLD_SENT)
    );
    assert_eq!(bili.saved(), good_file);

    // Neither is accepted: no login.
    bili.nav.clone().reply(nav(false));
    let restarted = bili.restart(Some(OLD_COOKIE)).await;
    assert!(!restarted.has_credential().await);
}

#[tokio::test]
async fn file_without_a_config_record_yields_to_the_config_cookie() {
    let bili = Bili::start(OLD_COOKIE).await;
    let file = bili.app.data_path().join("bilibili_cookies.json");
    let legacy = json!({
        "sessdata": "file-sess", "bili_jct": "file-csrf", "buvid3": null,
        "dedeuserid": null, "ac_time_value": null, "refresh_token": null,
        "expires_at": null
    });
    std::fs::write(&file, legacy.to_string()).unwrap();

    let restarted = bili.restart(None).await;
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some("SESSDATA=file-sess; bili_jct=file-csrf")
    );
    let restarted = bili.restart(Some(OLD_COOKIE)).await;
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some(OLD_SENT)
    );
}

#[tokio::test]
async fn failed_login_check_keeps_the_saved_credential_in_use() {
    let bili = Bili::start(OLD_COOKIE).await;
    let before = bili.saved();

    for reply in [
        Reply::status(502),
        api_code(-352),
        Reply::ok().body("<html>"),
    ] {
        bili.nav.clone().reply(reply);
        let hits = bili.nav.hits();
        let restarted = bili.restart(Some(OLD_COOKIE)).await;
        assert_eq!(bili.nav.hits(), hits + 1);
        assert_eq!(
            restarted.get_cookie_string().await.as_deref(),
            Some(OLD_SENT)
        );
    }

    // An unchecked config cookie is used, but does not replace the file.
    let restarted = bili
        .restart(Some("SESSDATA=fresh-sess; bili_jct=fresh-csrf"))
        .await;
    assert_eq!(
        restarted.get_cookie_string().await.as_deref(),
        Some("SESSDATA=fresh-sess; bili_jct=fresh-csrf")
    );
    assert_eq!(bili.saved(), before);
}

#[tokio::test]
async fn startup_does_not_wait_for_a_login_check_that_hangs() {
    let bili = Bili::start(OLD_COOKIE).await;
    bili.nav.clone().reply(Reply::hang());

    let started = Instant::now();
    let restarted = bili.restart(Some(OLD_COOKIE)).await;
    assert!(started.elapsed() < Duration::from_secs(9));
    assert!(restarted.has_credential().await);
}

#[tokio::test]
async fn qr_login_during_a_refresh_is_not_overwritten() {
    let bili = Bili::start(OLD_COOKIE).await;
    let poll = qr_login(&bili.fake);
    bili.cm.generate_qr_code().await.expect("qr code");
    let info = bili.info(true);
    bili.correspond();
    bili.refresh(refreshed());
    bili.confirm(api_code(0));

    let login = async {
        // One request here, three more there: the login is answered first.
        while info.hits() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        bili.cm.poll_qr_state().await
    };
    let (refresh, login) = tokio::join!(bili.cm.refresh_if_requested(), login);

    assert_eq!(refresh.expect("refresh"), RefreshOutcome::Refreshed);
    assert_eq!(login.expect("login"), QrLoginState::Success);
    assert_eq!(poll.hits(), 1);
    let expected = "SESSDATA=qr-sess; bili_jct=qr-csrf; DedeUserID=42";
    assert_eq!(bili.cookie().await, expected);
    assert_eq!(saved_credential(&bili.saved()).to_cookie_string(), expected);
}

#[cfg(unix)]
#[tokio::test]
async fn credential_file_is_private_and_debug_output_has_no_secrets() {
    use std::os::unix::fs::PermissionsExt;

    let bili = Bili::start(OLD_COOKIE).await;
    let file = bili.app.data_path().join("bilibili_cookies.json");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");

    let debug = format!("{:?}", bili.cm.get_credential().await);
    assert!(debug.contains("42"), "{debug}");
    assert!(!debug.contains("old-"), "{debug}");
}
