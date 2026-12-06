# Karta v0.1.4

Reliability release adding client-wide HTTP transport retry, multi-IP DNS failover, and Xiaohongshu short-link discovery reuse.

## Highlights

- **Client-Wide HTTP Transport Resilience**
  - **Faster Connect Failover**: Split a dedicated `CONNECT_TIMEOUT` (10s) from `DEFAULT_TIMEOUT` (30s) so stalled TCP or TLS handshakes fail fast within the parse budget.
  - **Rotating Multi-IP DNS Failover**: Added `RotatingDnsResolver` to rotate resolved addresses per hostname within each address family, preserving IPv6/IPv4 preference for Happy Eyeballs v2 while ensuring retries move to another A/AAAA record even when the system stub resolver returns cached records in a fixed order.
  - **Safe Transport Retry Policy**: Wired `transport_retry_policy()` (up to 2 retries) into both `StreamDownloader` (covering all 16 platform parsers, short-link redirects, and media downloads) and the Bilibili credential client. Retries connect/proxy-connect timeouts, transient I/O failures, HTTP/2 remote `GOAWAY(NO_ERROR)` / `RST_STREAM(REFUSED_STREAM)`, and post-connect EOFs on idempotent methods (`GET` / `HEAD` / `OPTIONS`) only—never retrying HTTP error statuses, redirect loops, TLS certificate errors, proxy auth errors, or post-connect `POST` failures.
- **Xiaohongshu Short-Link Optimization**
  - Reuses the `/discovery/item/<id>` HTML already fetched while following `xhslink` redirects when explore mode falls back to discovery mode, avoiding a redundant round-trip.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.1.4
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
