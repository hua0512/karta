# Karta v0.1.3

Feature and reliability release hardening platform parsers, media downloads, card rendering, and OneBot forward aggregation.

## Highlights

- **Platform Parser Hardening**
  - **Bilibili**: WBI-signed dynamic and opus detail requests with polymer feature flags, `MAJOR_TYPE_OPUS` inline fallback and card summary population, `x/article/view` `dyn_id_str` resolution (without duplicate opus fetches), safe multi-page index bounds checking, and `/zh-Hans/` URL pattern support.
  - **Weibo & Xiaohongshu**: Extracted video durations (with lenient numeric and `MM:SS` / `HH:MM:SS` parsing for Weibo FID play info) and enforced pre-download `duration_maximum` checks before fetching streams.
  - **NGA**: Normalized relative `./` attachment image URLs cleanly against `https://img.nga.178.com/attachments/`.
- **Download & Media Pipeline**
  - **yt-dlp Single-Flight & Atomic Staging**: Coalesced concurrent metadata lookups and media downloads per URL/output path, staging outputs in per-invocation directories before atomic promotion so failed or concurrent runs never expose partial files.
  - **FFmpeg Fallback Video Covers**: Automatically extract a JPEG frame (`-f image2 -update 1`) for coverless videos using the already-downloaded video without fetching it twice.
- **Rendering & OneBot Delivery**
  - **Card Rendering**: Wired `custom_font` into `ImageRenderer` (supporting both `data/karta` relative and absolute paths) and sanitized `\t` and stray `\u{FE0F}` variation selectors in text layout.
  - **Rich Media Bundles**: Preserved image `alt` captions, `Content::Graphics` descriptions, and interleaved text/image ordering in image-mode bundles without dropping top-level text.
  - **`forward_all_messages` Option**: Added an opt-in config flag to aggregate forwardable parse outputs (card, text, images, video, notices) into a single QQ merged-forward message while keeping `record` audio and `need_upload` files standalone with resilient per-item fallback.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.1.3
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
