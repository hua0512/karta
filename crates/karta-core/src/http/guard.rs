//! Keeps requests for untrusted URLs off the bot's own network.
//!
//! Media URLs come from posts anyone can write, so a post can point one at
//! `http://192.168.1.1/` or at a hostname that resolves there. Hostnames are
//! checked after DNS resolution (see [`super::RotatingDnsResolver`]); IP
//! literals never reach DNS, so they are checked here, before the first
//! request and again on every redirect hop.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use wreq::redirect::Policy;

/// A URL or hostname that leads to a non-public address.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{host} is not a public address")]
pub struct BlockedAddress {
    pub host: String,
}

/// Whether `ip` is reachable on the public internet.
///
/// `198.18.0.0/15` counts as public although it is reserved for benchmarking:
/// proxy clients in fake-IP mode answer every DNS query from that range, so
/// refusing it would break all downloads behind them.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(a == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        // Carrier-grade NAT, which also hosts some cloud metadata services.
        || (a == 100 && (64..128).contains(&b))
        // Reserved, including the broadcast address.
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    // Forms that carry an IPv4 address: mapped (::ffff:0:0/96),
    // NAT64 (64:ff9b::/96) and 6to4 (2002::/16).
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_public_v4(v4_from_segments(segments[6], segments[7]));
    }
    if segments[0] == 0x2002 {
        return is_public_v4(v4_from_segments(segments[1], segments[2]));
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local())
}

fn v4_from_segments(high: u16, low: u16) -> Ipv4Addr {
    Ipv4Addr::from((u32::from(high) << 16) | u32::from(low))
}

/// Reject a URL whose host is an IP literal outside the public internet.
///
/// Hostnames pass: they are checked when they are resolved. A URL that does
/// not parse also passes, leaving the error to the HTTP client.
pub fn check_url(url: &str) -> Result<(), BlockedAddress> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(());
    };
    // `url` normalizes the alternative IPv4 spellings (`2130706433`, `0x7f.1`).
    let ip = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(url::Host::Domain(_)) | None => return Ok(()),
    };
    if is_public_ip(ip) {
        Ok(())
    } else {
        Err(BlockedAddress {
            host: ip.to_string(),
        })
    }
}

/// Follow up to `max` redirects, refusing hops to non-public IP literals.
pub fn redirect_policy(max: usize) -> Policy {
    Policy::custom(move |attempt| match check_url(&attempt.uri.to_string()) {
        Ok(()) => Policy::limited(max).redirect(attempt),
        Err(blocked) => attempt.error(blocked),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        for blocked in [
            "0.0.0.0",
            "10.0.0.1",
            "100.100.100.200",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2002:c0a8:101::1",
            "fd00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public_ip(blocked.parse().unwrap()), "{blocked}");
        }
        for public in [
            "1.1.1.1",
            "100.63.255.255",
            "172.32.0.1",
            // Fake-IP DNS range of proxy clients.
            "198.18.0.1",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
        ] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn urls_are_checked_by_ip_literal_only() {
        for blocked in [
            "http://127.0.0.1:8080/x",
            "http://2130706433/",
            "http://0x7f.1/",
            "https://[::1]/",
            "http://user@192.168.0.1/",
        ] {
            assert!(check_url(blocked).is_err(), "{blocked}");
        }
        for allowed in [
            "https://1.1.1.1/",
            "https://i0.hdslb.com/a.jpg",
            "https://localhost/",
            "not a url",
        ] {
            assert!(check_url(allowed).is_ok(), "{allowed}");
        }
    }
}
