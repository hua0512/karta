# Karta v0.1.5

Patch release fixing Weibo video status parsing when `page_info.page_pic` is returned as an object and adding `page_info.urls` video candidate support.

## Highlights

- **Weibo Status Video Parsing Fix**
  - **Object & String `page_pic` Support**: Deserializes `page_info.page_pic` leniently to accept both plain URL strings and `{ "url": "..." }` objects (such as video cards from `m.weibo.cn/statuses/show`), falling back to `None` on blank or unexpected shapes instead of failing the whole status response.
  - **Higher-Resolution `page_info.urls` & Fallback Candidates**: Parses `page_info.urls` (tolerating `null`, blank entries, or empty PHP arrays `[]`) alongside `media_info`, preferring higher-resolution MP4 variants (`mp4_2160p_mp4` / `mp4_1080p_mp4` / `mp4_720p_mp4`) and keeping deduplicated lower-tier streams as fallback candidates via `VideoContent::with_url_candidates`.
  - **Safe Non-Video Guard & URL Normalization**: Ensures non-video `page_info` cards ignore arbitrary `urls` maps, omits empty cover strings, and normalizes protocol-relative Weibo URLs cleanly across both status and FID videos.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.1.5
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
