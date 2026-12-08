# Karta v0.1.4

Reliability release adding client-wide HTTP transport retry, multi-IP DNS failover, multi-CDN media fallback, resilient forward delivery, and Xiaohongshu short-link discovery reuse.

## Highlights

- **Client-Wide HTTP Transport Resilience**
  - **Faster Connect Failover**: Split a dedicated `CONNECT_TIMEOUT` (10s) from `DEFAULT_TIMEOUT` (30s) so stalled TCP or TLS handshakes fail fast within the parse budget.
  - **Rotating Multi-IP DNS Failover**: Added `RotatingDnsResolver` to rotate resolved addresses per hostname within each address family, preserving IPv6/IPv4 preference for Happy Eyeballs v2 while ensuring retries move to another A/AAAA record even when the system stub resolver returns cached records in a fixed order.
  - **Safe Transport Retry Policy**: Wired `transport_retry_policy()` (up to 2 retries) into both `StreamDownloader` (covering all 16 platform parsers, short-link redirects, and media downloads) and the Bilibili credential client. Retries connect/proxy-connect timeouts, transient I/O failures, HTTP/2 remote `GOAWAY(NO_ERROR)` / `RST_STREAM(REFUSED_STREAM)`, and post-connect EOFs on idempotent methods (`GET` / `HEAD` / `OPTIONS`) only—never retrying HTTP error statuses, redirect loops, TLS certificate errors, proxy auth errors, or post-connect `POST` failures.
- **Multi-CDN Media Fallback & Resilient Forward Delivery**
  - **Multi-CDN Candidate Failover**: Preserved full `url_list` / mirror candidate lists for images, video covers, avatars, and audio across Douyin (live rooms, posts, slides, and articles) and Kuaishou. `StreamDownloader` prioritizes distinct `(host, port)` endpoints before repeating hosts and skips endpoints that already failed TCP/TLS connection establishment within the same download attempt.
  - **No Dead Image URLs in Merged Forwards**: When `download_media` is enabled in image card mode, images whose downloads failed across all candidates are omitted from follow-up media bundles instead of passing unreachable remote URLs to OneBot/NapCat (which previously triggered secondary connect timeouts, `retcode=1200`, and dropped entire forward chunks).
  - **Douyin Live Room Metadata & Offline Cover Recovery**: Parsed live streamer profile (`data.user` / `room.owner` nickname, UID, bio, multi-CDN avatar), live status (`直播中` / `未开播`), and viewer stats (`在线观看` / `累计观看`), and added best-effort `reflow/info` enrichment when `web/enter` omits cover images on offline rooms.
- **Xiaohongshu Short-Link Optimization**
  - Reuses the `/discovery/item/<id>` HTML already fetched while following `xhslink` redirects when explore mode falls back to discovery mode, avoiding a redundant round-trip.
- **Unified Platform-Agnostic Tag Handling & Portrait Video Card Layout**
  - **First-Class `ParseResult::tags` & Automatic Deduplication**: Added `ParseResult::tags` and core-level tag normalization (`karta_core::data::tags`) to strip standalone tag-only lines and trailing `#tag` / `#tag#` runs across social platforms into unified tag pills, eliminating duplicate body/pill tags while preserving inline prose hashtags and avoiding false positives on URLs, `C#`/`F#`, Markdown headings, and forum posts. Xiaohongshu now decodes proprietary `#名称[话题]#` / `#名称[地点]#` markup into standard tags before core normalization, and Xiaoheihe, Bilibili live, and Hongguo emit structured `tags` directly.
  - **Balanced Portrait Video Cards**: `SplitHero` now falls back to the vertical `Title -> Cover -> Text` stack when text is too sparse (`< 40%` of poster height) or overflows the right column, and standard portrait video covers fill the full card `content_width` up to a 3:4 frame (`704×938`) so edges align cleanly with the header, title, and tag row.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.1.4
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
