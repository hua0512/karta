# Karta v0.1.1

Maintenance release upgrading the Twitter/X parser and fixing animated GIF delivery in image-card mode.

## Highlights

- **Twitter / X 3-Tier Parser Pipeline (`FxTwitter v2` → `VxTwitter` → `Syndication`)**
  - Switched primary upstream to FxTwitter API v2 (`/2/status/{id}`) for richer metadata (`views`, `likes`, `retweets`, `comments`, `bookmarks` formatted cleanly with `万`/`亿`), native polls, X Articles (title, body blocks/preview, cover & inline images), ordered multi-media, video backup candidates, and resilient quoted tweet handling (gracefully skipping deleted `tombstone` quotes).
  - Hardened `VxTwitter` against `null` JSON fields (`media_extended`, avatars, text) and missing `qrtURL`.
  - Fixed `Syndication` fallback to parse ISO 8601 / RFC 3339 timestamps, reject empty `{}` payloads instead of emitting placeholder cards, clean trailing `t.co` media links / expand URLs, and parse `quoted_tweet`, `note_tweet`, stats, and video durations.
  - Preserved original image formats (PNG/WEBP/JPG) when requesting `name=orig` on `pbs.twimg.com/media/`, upgraded `_normal` avatars to `_400x400`, decoded HTML entities safely, and tightened Twitter/X URL patterns (supporting `/i/web/status/`, `/statuses/`, `fxtwitter`/`vxtwitter`/`fixupx`/`fixvx`, and avoiding unrelated domain false matches).
- **Fixed Twitter GIF Delivery in Image Card Renderer**
  - Hydrated `DynamicContent` GIFs are now stored in `gif_path` and emitted in `append_media_messages` (falling back to the cover image / original MP4 if GIF conversion fails), and reused by `TextRenderer` without redundant transcoding.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.1.1
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
