use karta_core::data::ParseResult;
use karta_core::deadline;
use karta_core::error::{ParserError, Result};
use karta_core::http;

use super::DouyinParser;
use super::api::{LiveReflowResponse, LiveResponse, LiveRoom};
use super::result::build_live_result;
use super::token::gen_verify_fp;

/// Live stream enter room API.
const API_LIVE_ENTER: &str = "https://live.douyin.com/webcast/room/web/enter/";
const API_LIVE_ENTER_PARAMS: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=190500&version_name=19.5.0&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Firefox&browser_version=124.0&browser_online=true&engine_name=Gecko&engine_version=122.0.0.0&os_name=Windows&os_version=10&cpu_core_num=12&device_memory=8&platform=PC";

/// Live stream type 2 — reflow info (webcast.amemv.com).
const API_LIVE_REFLOW: &str = "https://webcast.amemv.com/webcast/room/reflow/info/";
const API_LIVE_REFLOW_PARAMS: &str =
    "type_id=0&live_id=1&sec_user_id=&version_code=99.99.99&app_id=1128";

impl DouyinParser {
    pub(super) async fn parse_live(&self, room_id: &str) -> Result<ParseResult> {
        let query = format!(
            "{}&web_rid={}&room_id_str={}",
            API_LIVE_ENTER_PARAMS, room_id, room_id
        );
        let url = Self::sign_url(API_LIVE_ENTER, &query);

        let client = self.downloader.client();
        let response = client.get(&url).headers(self.api_headers()).send().await?;
        let data: LiveResponse = http::checked_json(response).await?;

        let live_data = data
            .data
            .ok_or_else(|| ParserError::ContentNotFound("Live room data not found".into()))?;
        let enter_room_status = live_data.room_status;
        let fallback_user = live_data.user;
        let enter_room_id = live_data.enter_room_id;
        let mut room = live_data
            .data
            .and_then(|v| v.into_iter().next())
            .ok_or_else(|| ParserError::ContentNotFound("Live room data not found".into()))?;

        // Offline rooms from `web/enter/` omit `cover`, `owner`, and `stats`,
        // while the reflow endpoint still returns them for the numeric room ID.
        if !room.has_cover()
            && let Some(reflow_id) = room
                .id_str
                .as_deref()
                .or(enter_room_id.as_deref())
                .map(str::trim)
                .filter(|id| !id.is_empty())
        {
            // A stage of its own: the response in hand is worth sending even
            // when this one never arrives.
            match deadline::stage(2, self.fetch_live_reflow_room(reflow_id, "")).await {
                Ok(reflow_room) => room.merge_missing(reflow_room),
                Err(err) => {
                    tracing::debug!(
                        room_id = reflow_id,
                        error = %err,
                        "Douyin live reflow enrichment failed; keeping enter response"
                    );
                }
            }
        }

        Ok(
            build_live_result(&room, fallback_user.as_ref(), enter_room_status)
                .with_url(format!("https://live.douyin.com/{room_id}")),
        )
    }

    /// Live stream type 2 — webcast.amemv.com reflow API.
    ///
    /// Uses `DY_LIVE_INFO_2` with `verifyFp` and `msToken` parameters.
    /// The response structure differs: `data.room` instead of `data.data[0]`.
    pub(super) async fn parse_live_reflow(
        &self,
        room_id: &str,
        ttwid: &str,
    ) -> Result<ParseResult> {
        let room = self.fetch_live_reflow_room(room_id, ttwid).await?;
        Ok(build_live_result(&room, None, None).with_url(format!(
            "https://webcast.amemv.com/douyin/webcast/reflow/{room_id}"
        )))
    }

    async fn fetch_live_reflow_room(&self, room_id: &str, ttwid: &str) -> Result<LiveRoom> {
        let verify_fp = gen_verify_fp();
        let url = format!(
            "{}?{}&room_id={}&verifyFp={}&msToken={}",
            API_LIVE_REFLOW, API_LIVE_REFLOW_PARAMS, room_id, verify_fp, ttwid,
        );

        let client = self.downloader.client();
        // The configured cookie belongs to douyin.com, not to this site.
        let headers = Self::detail_headers(None);
        let response = client.get(&url).headers(headers).send().await?;
        let data: LiveReflowResponse = http::checked_json(response).await?;

        data.data
            .and_then(|d| d.room)
            .ok_or_else(|| ParserError::ContentNotFound("Live reflow room data not found".into()))
    }
}

/// Pick the `ttwid` value out of the `Set-Cookie` headers collected across
/// all redirect hops (needed for live type 2).
pub(super) fn ttwid_from_set_cookies(set_cookies: &[String]) -> String {
    set_cookies
        .iter()
        .find_map(|cookie| {
            cookie
                .split(';')
                .next()
                .and_then(|kv| kv.trim().strip_prefix("ttwid="))
                .map(str::to_string)
        })
        .unwrap_or_default()
}
