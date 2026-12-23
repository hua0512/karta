use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use parking_lot::Mutex;
use wreq::Method;
use wreq::dns::{Addrs, Name, Resolve, Resolving};
use wreq::retry::Policy;

use super::guard::{BlockedAddress, is_public_ip};

/// Maximum retries per logical HTTP request on transient transport failures.
const TRANSPORT_MAX_RETRIES: u32 = 2;

/// Upper bound on distinct hostnames tracked by [`RotatingDnsResolver`].
const MAX_TRACKED_HOSTS: usize = 512;

/// DNS resolver that delegates to the system resolver and rotates multi-IP
/// results per hostname on each lookup.
///
/// Rotating addresses within each address family preserves the OS's IPv6/IPv4
/// preference (used by `wreq`'s Happy Eyeballs v2 connector) while ensuring
/// retries after a stalled TLS handshake or dead endpoint move to a different
/// A/AAAA record even when the stub resolver returns cached records in a fixed
/// order.
///
/// Addresses outside the public internet are dropped from the answer (see
/// [`super::guard`]), except for hosts the operator configured.
#[derive(Debug, Default, Clone)]
pub struct RotatingDnsResolver {
    offsets: Arc<Mutex<HashMap<String, usize>>>,
    trusted_hosts: HashSet<String>,
    allow_private: bool,
}

impl RotatingDnsResolver {
    /// Create a new rotating DNS resolver.
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept private addresses for `host`, which comes from the operator's
    /// configuration (a proxy, a self-hosted emoji CDN) rather than a post.
    pub fn trusting(mut self, host: &str) -> Self {
        self.trusted_hosts.insert(host.to_ascii_lowercase());
        self
    }

    /// Accept private addresses for every host.
    pub fn allow_private(mut self, allow: bool) -> Self {
        self.allow_private = allow;
        self
    }

    /// Drop the addresses `host` may not be reached at.
    fn permitted(
        &self,
        host: &str,
        mut addrs: Vec<SocketAddr>,
    ) -> Result<Vec<SocketAddr>, BlockedAddress> {
        if self.allow_private || self.trusted_hosts.contains(&host.to_ascii_lowercase()) {
            return Ok(addrs);
        }
        let resolved = !addrs.is_empty();
        addrs.retain(|addr| is_public_ip(addr.ip()));
        if resolved && addrs.is_empty() {
            return Err(BlockedAddress {
                host: host.to_owned(),
            });
        }
        Ok(addrs)
    }

    fn next_shift(&self, host: &str) -> usize {
        let key = host.to_ascii_lowercase();
        let mut offsets = self.offsets.lock();
        if offsets.len() >= MAX_TRACKED_HOSTS && !offsets.contains_key(&key) {
            offsets.clear();
        }
        let entry = offsets.entry(key).or_insert(0);
        let shift = *entry;
        *entry = entry.wrapping_add(1);
        shift
    }
}

impl Resolve for RotatingDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let this = self.clone();
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let addrs = this.permitted(&host, addrs)?;
            let addrs = if addrs.len() > 1 {
                let shift = this.next_shift(&host);
                rotate_addrs(addrs, shift)
            } else {
                addrs
            };
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Rotate `addrs` left by `shift` within each address family while preserving
/// which family appears first.
pub(crate) fn rotate_addrs(addrs: Vec<SocketAddr>, shift: usize) -> Vec<SocketAddr> {
    if addrs.len() <= 1 || shift == 0 {
        return addrs;
    }

    let prefer_v6 = addrs[0].is_ipv6();
    let (mut primary, mut secondary): (Vec<_>, Vec<_>) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv6() == prefer_v6);

    if primary.len() > 1 {
        let by = shift % primary.len();
        primary.rotate_left(by);
    }
    if secondary.len() > 1 {
        let by = shift % secondary.len();
        secondary.rotate_left(by);
    }

    primary.extend(secondary);
    primary
}

/// Client-wide retry policy for transient transport failures.
///
/// Covers every platform parser, redirect hop, and media download sharing the
/// `wreq::Client`:
///
/// - **Connect / proxy-connect timeouts and transient I/O errors** (e.g. a
///   stalled TLS handshake or dropped SYN) are retried for any method with a
///   reusable body because no HTTP request bytes reached the server.
/// - **HTTP/2 remote `GOAWAY(NO_ERROR)` and `RST_STREAM(REFUSED_STREAM)`** are
///   retried for any method (preserving `wreq`'s default `ProtocolNacks`
///   behavior).
/// - **Post-connect disconnects** (stale keep-alive resets, unexpected EOF
///   before response headers) are retried only for idempotent methods
///   (`GET`, `HEAD`, `OPTIONS`).
/// - **HTTP status codes, redirect loops, TLS certificate errors, and proxy
///   auth failures** are never retried here.
pub fn transport_retry_policy() -> Policy {
    Policy::default()
        .max_retries_per_request(TRANSPORT_MAX_RETRIES)
        .classify_fn(|req_rep| {
            let Some(err) = req_rep.error() else {
                return req_rep.success();
            };

            if is_retryable_transport_error(req_rep.method(), err) {
                tracing::warn!(
                    method = %req_rep.method(),
                    host = req_rep.uri().host().unwrap_or(""),
                    path = req_rep.uri().path(),
                    error = %err,
                    "Transient HTTP transport error, retrying"
                );
                req_rep.retryable()
            } else {
                req_rep.success()
            }
        })
}

fn is_idempotent(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn is_transient_io_error(io: &io::Error) -> bool {
    matches!(
        io.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::AddrNotAvailable
    )
}

/// Classify a `wreq` middleware error chain for transport-level retryability.
///
/// `wreq`'s `RetryPolicy` runs inside `Pending::poll`, so `err` is the inner
/// `BoxError` from `FollowRedirect` / `HttpClient` rather than a wrapped
/// `wreq::Error` (except redirect errors, which are `wreq::Error`).
fn is_retryable_transport_error(method: &Method, err: &(dyn StdError + 'static)) -> bool {
    if err
        .downcast_ref::<wreq::Error>()
        .is_some_and(|e| e.is_redirect())
    {
        return false;
    }

    let top = err.to_string();
    let is_connect_phase = top == "client error (Connect)" || top == "client error (ProxyConnect)";
    let idempotent = is_idempotent(method);

    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(cause) = current {
        if let Some(io) = cause.downcast_ref::<io::Error>()
            && is_transient_io_error(io)
        {
            return is_connect_phase || idempotent;
        }

        let msg = cause.to_string();
        // `wreq::error::TimedOut` / `wreq_proto::error::TimedOut`
        if msg == "operation timed out" {
            return is_connect_phase || idempotent;
        }

        // Preserve `wreq`'s default HTTP/2 ProtocolNacks retries (RFC 9113
        // guarantees the peer processed nothing for both cases).
        if msg.starts_with("connection error received: not a result of an error")
            || msg
                == "stream error received: refused stream before processing any application logic"
        {
            return true;
        }

        // Stale HTTP/1.1 keep-alive connection dropped before response headers.
        if idempotent
            && (msg == "connection closed before message completed" || msg == "channel closed")
        {
            return true;
        }

        current = cause.source();
    }

    false
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[derive(Debug)]
    struct DummyError {
        msg: &'static str,
        source: Option<Box<dyn StdError + Send + Sync>>,
    }

    impl DummyError {
        fn leaf(msg: &'static str) -> Self {
            Self { msg, source: None }
        }

        fn wrap(msg: &'static str, source: impl StdError + Send + Sync + 'static) -> Self {
            Self {
                msg,
                source: Some(Box::new(source)),
            }
        }
    }

    impl fmt::Display for DummyError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.msg)
        }
    }

    impl StdError for DummyError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.source
                .as_deref()
                .map(|e| e as &(dyn StdError + 'static))
        }
    }

    fn v4(last: u8) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::new(198, 51, 100, last), 443))
    }

    fn v6(last: u16) -> SocketAddr {
        SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last), 443))
    }

    #[test]
    fn rotate_addrs_cycles_ipv4_and_preserves_family_preference() {
        let single = vec![v4(1)];
        assert_eq!(rotate_addrs(single.clone(), 3), single);

        let pair = vec![v4(1), v4(2)];
        assert_eq!(rotate_addrs(pair.clone(), 0), vec![v4(1), v4(2)]);
        assert_eq!(rotate_addrs(pair.clone(), 1), vec![v4(2), v4(1)]);
        assert_eq!(rotate_addrs(pair, 2), vec![v4(1), v4(2)]);

        let mixed = vec![v6(1), v6(2), v4(1), v4(2), v4(3)];
        assert_eq!(
            rotate_addrs(mixed.clone(), 1),
            vec![v6(2), v6(1), v4(2), v4(3), v4(1)]
        );
        assert_eq!(
            rotate_addrs(mixed, 2),
            vec![v6(1), v6(2), v4(3), v4(1), v4(2)]
        );
    }

    #[test]
    fn resolver_tracks_shifts_independently_per_host_with_cap() {
        let resolver = RotatingDnsResolver::new();
        assert_eq!(resolver.next_shift("xhslink.cn"), 0);
        assert_eq!(resolver.next_shift("XHSLINK.CN"), 1);
        assert_eq!(resolver.next_shift("b23.tv"), 0);
        assert_eq!(resolver.next_shift("xhslink.cn"), 2);

        for i in 0..MAX_TRACKED_HOSTS {
            resolver.next_shift(&format!("host-{i}.example"));
        }
        assert!(resolver.offsets.lock().len() <= MAX_TRACKED_HOSTS);
    }

    #[test]
    fn private_answers_are_dropped_unless_the_host_is_trusted() {
        let private = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 1), 0));
        let public = SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 0));
        let resolver = RotatingDnsResolver::new().trusting("Proxy.lan");

        assert_eq!(
            resolver.permitted("cdn.example", vec![private, public]),
            Ok(vec![public])
        );
        assert_eq!(
            resolver.permitted("rebind.example", vec![private]),
            Err(BlockedAddress {
                host: "rebind.example".to_string()
            })
        );
        assert_eq!(
            resolver.permitted("proxy.LAN", vec![private]),
            Ok(vec![private])
        );
        assert_eq!(resolver.permitted("empty.example", vec![]), Ok(vec![]));
        assert_eq!(
            resolver
                .allow_private(true)
                .permitted("nas.example", vec![private]),
            Ok(vec![private])
        );
    }

    #[test]
    fn classifier_retries_connect_timeouts_and_transient_io_even_for_post() {
        let connect_timeout = DummyError::wrap(
            "client error (Connect)",
            DummyError::leaf("operation timed out"),
        );
        assert!(is_retryable_transport_error(&Method::GET, &connect_timeout));
        assert!(is_retryable_transport_error(
            &Method::POST,
            &connect_timeout
        ));

        let connect_reset = DummyError::wrap(
            "client error (Connect)",
            io::Error::from(io::ErrorKind::ConnectionReset),
        );
        assert!(is_retryable_transport_error(&Method::GET, &connect_reset));
        assert!(is_retryable_transport_error(&Method::POST, &connect_reset));

        let proxy_timeout = DummyError::wrap(
            "client error (ProxyConnect)",
            DummyError::leaf("operation timed out"),
        );
        assert!(is_retryable_transport_error(&Method::GET, &proxy_timeout));
    }

    #[test]
    fn classifier_rejects_tls_cert_proxy_auth_and_dns_other_errors() {
        let cert_error = DummyError::wrap(
            "client error (Connect)",
            DummyError::leaf("error:1000007d:SSL routines:CERTIFICATE_VERIFY_FAILED"),
        );
        assert!(!is_retryable_transport_error(&Method::GET, &cert_error));

        let proxy_auth = DummyError::wrap(
            "client error (ProxyConnect)",
            DummyError::leaf("proxy authentication required"),
        );
        assert!(!is_retryable_transport_error(&Method::GET, &proxy_auth));

        let nxdomain = DummyError::wrap(
            "client error (Connect)",
            io::Error::other("failed to lookup address information"),
        );
        assert!(!is_retryable_transport_error(&Method::GET, &nxdomain));
    }

    #[test]
    fn classifier_limits_post_connect_retries_to_idempotent_methods_and_h2_nacks() {
        let eof = DummyError::wrap(
            "client error (SendRequest)",
            DummyError::leaf("connection closed before message completed"),
        );
        assert!(is_retryable_transport_error(&Method::GET, &eof));
        assert!(is_retryable_transport_error(&Method::HEAD, &eof));
        assert!(!is_retryable_transport_error(&Method::POST, &eof));

        let reset = DummyError::wrap(
            "client error (SendRequest)",
            io::Error::from(io::ErrorKind::ConnectionReset),
        );
        assert!(is_retryable_transport_error(&Method::GET, &reset));
        assert!(!is_retryable_transport_error(&Method::POST, &reset));

        let goaway = DummyError::wrap(
            "client error (SendRequest)",
            DummyError::leaf("connection error received: not a result of an error (b\"bye\")"),
        );
        assert!(is_retryable_transport_error(&Method::POST, &goaway));

        let refused = DummyError::wrap(
            "client error (SendRequest)",
            DummyError::leaf(
                "stream error received: refused stream before processing any application logic",
            ),
        );
        assert!(is_retryable_transport_error(&Method::POST, &refused));
    }
}
