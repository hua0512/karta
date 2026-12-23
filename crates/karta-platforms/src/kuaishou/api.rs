use serde::Deserialize;

/// A photo payload inside the `window.INIT_STATE` blob.
///
/// The state object maps request keys to heterogeneous values (strings,
/// objects), so the payload is located dynamically and only this node is
/// deserialized — see `result::build_state_result`.
#[derive(Debug, Deserialize)]
pub(super) struct PhotoInfo {
    pub(super) caption: Option<String>,
    pub(super) timestamp: Option<i64>,
    #[serde(rename = "headUrl")]
    pub(super) head_url: Option<String>,
    #[serde(rename = "userName")]
    pub(super) user_name: Option<String>,
    /// The same video on several CDNs; empty for image posts.
    #[serde(rename = "mainMvUrls")]
    pub(super) main_mv_urls: Option<Vec<UrlInfo>>,
    /// The same cover on several CDNs.
    #[serde(rename = "coverUrls")]
    pub(super) cover_urls: Option<Vec<UrlInfo>>,
    /// Milliseconds.
    pub(super) duration: Option<i64>,
    pub(super) ext_params: Option<ExtParams>,
}

#[derive(Debug, Deserialize)]
pub(super) struct UrlInfo {
    pub(super) url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ExtParams {
    pub(super) atlas: Option<Atlas>,
}

/// Images of an image post: each path in `list` exists on every CDN.
#[derive(Debug, Deserialize)]
pub(super) struct Atlas {
    #[serde(rename = "cdnList", default)]
    pub(super) cdn_list: Vec<AtlasCdn>,
    #[serde(default)]
    pub(super) list: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct AtlasCdn {
    /// Host name.
    pub(super) cdn: String,
}
