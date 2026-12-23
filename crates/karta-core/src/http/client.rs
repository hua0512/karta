//! The one place HTTP clients are configured, so every client honours the
//! proxy and keeps off private addresses.

use std::time::Duration;

use wreq::{Client, ClientBuilder};

use crate::config::Config;
use crate::constants::CONNECT_TIMEOUT;
use crate::error::DownloadError;

use super::{RotatingDnsResolver, transport_retry_policy};

/// Environment variables the HTTP client reads a proxy from.
const PROXY_ENV_VARS: [&str; 3] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"];

/// A client builder with the configured proxy, guarded DNS, transport retries
/// and timeouts; `timeout` bounds each request including its body.
///
/// Redirects are not followed unless the caller adds
/// [`guard::redirect_policy`](super::guard::redirect_policy). An invalid proxy
/// is an error: connecting directly would expose the traffic the operator
/// wanted proxied.
pub fn client_builder(config: &Config, timeout: Duration) -> Result<ClientBuilder, DownloadError> {
    let mut builder = Client::builder()
        .retry(transport_retry_policy())
        .dns_resolver(dns_resolver(config))
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT));

    if let Some(proxy_url) = config.proxy_url() {
        let proxy = wreq::Proxy::all(&proxy_url).map_err(|e| invalid_proxy_error(&e))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder)
}

/// The resolver [`client_builder`] installs. Proxies are often on the local
/// network, so their hosts are exempt from the private-address filter.
pub fn dns_resolver(config: &Config) -> RotatingDnsResolver {
    let from_env = PROXY_ENV_VARS
        .iter()
        .flat_map(|name| [name.to_string(), name.to_ascii_lowercase()])
        .filter_map(|name| std::env::var(name).ok());

    config
        .proxy_url()
        .into_iter()
        .chain(from_env)
        .filter_map(|url| host_of(&url))
        .fold(
            RotatingDnsResolver::new().allow_private(config.allow_private_addresses),
            |resolver, host| resolver.trusting(&host),
        )
}

/// Host of a URL; a bare `host:port` counts as an HTTP URL.
fn host_of(url: &str) -> Option<String> {
    let parsed = if url.contains("://") {
        url::Url::parse(url)
    } else {
        url::Url::parse(&format!("http://{url}"))
    };
    parsed.ok()?.host_str().map(str::to_string)
}

/// Describe an unusable `proxy` setting without echoing the URL itself,
/// which may carry credentials.
fn invalid_proxy_error(error: &wreq::Error) -> DownloadError {
    let reason = std::error::Error::source(error)
        .map(ToString::to_string)
        .unwrap_or_else(|| "unparsable URL".to_string());
    DownloadError::InvalidUrl(format!(
        "config `proxy` is not a valid proxy URL ({reason}); expected e.g. \
         http://127.0.0.1:7890 or socks5://127.0.0.1:1080"
    ))
}
