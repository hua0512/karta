# Configuration

Karta reads `config.json` from its plugin data directory (`<working dir>/data/karta/config.json`). A default file is generated on first start.

- If `config.json` has a syntax error or an invalid value, the Karta plugin logs what is wrong and does not start (Kovi itself keeps running). It never falls back to defaults, which would silently drop your proxy and access control. Fix the file and restart.
- Option names Karta does not know, such as typos, are ignored with a warning in the log.
- `config.json` is **never modified at runtime**. Changes made through [admin commands](commands.md) are saved to [`state.json`](#runtime-state) instead.

## Quick Config Builder

Pick common options below and copy the generated snippet into `data/karta/config.json`:

<KartaConfigPlayground />

## Common Settings

### Rendering & Cards

| Option | Default | Description |
|---|---|---|
| `render_type` | `"text"` | Output format: `"text"` (plain text + media) or `"image"` (native image card) |
| `image_header_style` | `"blur_background"` | Card backdrop style. `"blur_background"` renders a full-card frosted backdrop with no header art. `"mesh_glow"` (ambient multi-lobe glow), `"blur"` (header only), and `"soft_prism"` (layered glass arcs with specular rims) use procedural decorative top headers; `"auto"` picks a stable variant among those three. All styles support text-only posts. |
| `image_theme_mode` | `"auto"` | Card color polarity: `"auto"` (obsidian dark frosted glass with 1px rim for dark/moody media, warm light paper otherwise), `"light"`, or `"dark"`. |
| `emoji_enabled` | `true` | Render emoji as crisp images on cards |
| `emoji_style` | `"twemoji"` | Emoji artwork set: `"twemoji"`, `"apple"`, `"google"`, or `"facebook"` |
| `emoji_cdn_url` | `null` | Custom emoji CDN URL (overrides `emoji_style`) |
| `custom_font` | `null` | Font file for cards. A relative path is looked up in the data directory, its `resources/fonts/`, the working directory, and its `resources/fonts/`. When unset or unreadable, cards use `resources/fonts/HYSongYunLangHeiW-1.ttf` if present, otherwise the embedded font. |

Native image cards automatically adapt their layout to the content: portrait video covers (aspect ratio `> 1.15`, e.g. 9:16 Douyin/TikTok) use a compact left-poster / right-info split layout, multi-image galleries (2–9 photos) use a hole-free Bento collage with a frosted count badge, tags render as tinted pills, and reposts render natively at full resolution.

Characters the card font lacks are drawn with fonts installed on the system. A character that no font has appears as a hollow box, so install fonts for the languages you expect (the Docker image includes Noto).

Cards have limits, so that one long post cannot use up the memory. What is cut off ends in "…":

| Part of the card | Limit |
|---|---|
| Body text | 120 lines |
| Title | 20 lines |
| Caption or extra detail | 12 lines |
| Pictures | 9, with "+N" on the last one |
| Whole card | 16,000 pixels high |
| Size of one picture | 89 megapixels, or 30–44 for a progressive JPEG; larger ones appear as a grey placeholder |

### Media Limits & Proxy

| Option | Default | Description |
|---|---|---|
| `download_media` | `true` | Download and attach media files (video, images, audio) |
| `max_size` | `90` | Max size of one downloaded file in MiB; media over this limit sends a text notice instead (`0` = unlimited) |
| `duration_maximum` | `480` | Max video/audio duration in seconds (`0` disables the check on supported platforms) |
| `proxy` | `null` | Proxy URL, e.g. `http://127.0.0.1:7890` or `socks5://127.0.0.1:1080`. A bare `host:port` defaults to HTTP. Used for every request, including emoji and `yt-dlp`. Streams that `ffmpeg` reads itself (Bilibili live clips, some AcFun videos) need an `http://` proxy; with any other kind they are not downloaded. |
| `allow_private_addresses` | `false` | Allow requests to private and loopback addresses. Leave it off: links come from posts anyone can write, and must not reach your own network. Turn it on only if your DNS maps platform hosts to a gateway on your LAN. A proxy on a private address works either way. |
| `disabled_platforms` | `[]` | Lowercase platform slugs to disable globally, e.g. `["youtube", "wechatchannel"]` |

::: warning Invalid proxy URLs
In the `karta` bot, an invalid `proxy` value causes the Karta plugin to log an error and fail to register its listeners (while Kovi itself stays running). In `karta-cli`, an invalid proxy exits immediately with an error.
:::

### Forwarding, Delivery & Reactions

| Option | Default | Description |
|---|---|---|
| `forward_contents` | `true` | Bundle multi-image galleries (with captions) into a QQ merged-forward message |
| `forward_all_messages` | `false` | Aggregate forwardable outputs of a single parse (card, text, images, video, and notices) into one QQ merged-forward message; audio (`record`) and `need_upload` files stay standalone |
| `forward_text_threshold` | `300` | Character count above which text replies auto-bundle into a merged-forward (`0` disables) |
| `forward_media_threshold` | `4` | Media item count above which replies auto-bundle into a merged-forward (`0` disables) |
| `append_url` | `false` | Append the original link to parsed replies |
| `use_base64` | `false` | Send images, audio, and video as base64 instead of local file paths (needed when OneBot runs on another machine or container without shared mounts) |
| `need_upload` | `false` | Upload standalone audio/video via the group/private file API instead of sending inline media |
| `reaction_enabled` | `true` | React to matched messages while parsing, then update to a success (QQ face 144) or failure (❌) reaction when finished |

The card and images are sent first; audio and video follow as soon as each finishes downloading. With `forward_all_messages`, everything goes into one message, so it is sent only when the slowest file is ready.

Media that is skipped (over `max_size` or `duration_maximum`) or fails to download is replaced by a text notice, and the reaction is marked as failed even when the card itself succeeds.

When `need_upload` is `false`, Karta only falls back to a file upload if the OneBot server rejects the inline media request before delivery. Runtime errors and timeouts produce a notice without automatically resending, to avoid duplicate messages. Set `"need_upload": true` if you always prefer file uploads.

### Access Control

| Option | Default | Description |
|---|---|---|
| `access_control` | disabled | Who may use the bot: `{"enabled": false, "mode": "blacklist"\|"whitelist", "users": [], "groups": []}` |
| `user_parses_per_minute` | `20` | Links one user may have parsed per minute; further ones are ignored (`0` = unlimited) |
| `group_blacklist_enabled` | `true` | Controls `/karta on\|off`: `true` = blacklist mode (every group parses unless turned off); `false` = whitelist mode (only groups turned on parse). Both modes share the same persisted group list, so flipping this inverts existing entries. |

A message counts as *listed* when its sender is in `users` **or** its group is in `groups`. `"blacklist"` ignores listed messages; `"whitelist"` ignores all others. So a whitelisted user is served in every group, and a whitelisted group serves all of its members. [Admin commands](commands.md) work regardless. This list replaces Kovi's own access control for the plugin, which Karta turns off.

## Platform Auth & Cookies {#platform-credentials}

Every credential option defaults to `null` (anonymous). See [Platforms](platforms.md) for what each credential unlocks and how to obtain it.

| Option | Platform | Notes |
|---|---|---|
| `bili_cookie` | Bilibili | Or use `/login bilibili` QR login in chat |
| `douyin_cookie` | Douyin | Enables the authenticated web API |
| `douyin_mobile` | Douyin | Optional Android detail fallback: `{"auto_register": true}` or explicit `device_id`/`install_id` ([details](platforms.md#douyin)) |
| `ytb_cookie` | YouTube | Sent **only** with the oEmbed fallback, which works without it; for `yt-dlp` (primary path), configure `ytdlp_cookies_file` instead |
| `xhs_cookie` | Xiaohongshu | Recommended to avoid captcha walls |
| `instagram_cookie` | Instagram | Enables the logged-in API, stories, and highlights |
| `xhh_cookie` | Xiaoheihe | Optional web cookie for BBS and game endpoints |
| `hongguo_api_auth` | Hongguo | Object with authorized ByteDance app session for motion-comic videos ([details](platforms.md#hongguo)) |
| `wechat_channel_cookie` | WeChat Channels | Required — Tencent Yuanbao web cookie ([setup](platforms.md#wechatchannel)) |
| `twitter_cookie`, `weibo_cookie` | Twitter/X, Weibo | **Currently unused / reserved.** Accepted and shown in `/status`, but both parsers run anonymously. |

### Bilibili cookie refresh {#bilibili-cookie-refresh}

| Option | Default | Description |
|---|---|---|
| `bili_cookie_auto_refresh` | `true` | Automatically refresh the Bilibili cookie when Bilibili requests rotation (checked at startup and every 12 hours at 00:00 / 12:00) |

::: tip Recommended: use `/login bilibili`
Running `/login bilibili` in chat creates a dedicated session with its own refresh token, stored in `bilibili_cookies.json`. Auto-refreshes keep it alive without logging out your browser.
:::

::: details Manual refresh with ac_time_value
When Bilibili rotates a cookie, the old cookie is retired immediately — so a cookie copied from your browser will log that browser out once refreshed (and vice versa). If you prefer pasting `bili_cookie` manually:

1. On `www.bilibili.com`, open DevTools → Application → Local Storage → `https://www.bilibili.com` (or run `localStorage.getItem("ac_time_value")` in the console).
2. Append `; ac_time_value=<value>` to `bili_cookie` in `config.json`. Without it, the cookie is used as-is until it expires.
3. After a refresh or a QR login, Karta keeps using the newer saved cookie in `bilibili_cookies.json`, also after a restart. If you change `bili_cookie` in `config.json`, the new value takes precedence as long as it works.
4. Set `"bili_cookie_auto_refresh": false` to disable automatic rotation completely.
:::

### Bilibili quality {#bilibili-quality}

| Option | Default | Description |
|---|---|---|
| `bili_video_quality` | `"1080p"` | Preferred quality: `"240p"`, `"360p"`, `"480p"`, `"720p"`, `"720p60"`, `"1080p"`, `"1080p_plus"`, `"1080p60"`, `"4k"`, `"hdr"`, `"dolby"`, `"8k"` (above 1080p requires a VIP cookie; `"hdr"` and `"dolby"` are only chosen when requested explicitly) |
| `bili_video_codecs` | `["avc", "av1", "hevc"]` | Codec preference order within the chosen resolution |
| `bili_cdn_mode` | `"auto"` | CDN selection: `"auto"` avoids slow `mcdn` nodes, `"original"` keeps API order, `"mirror"` rewrites known-slow hosts to upstream mirrors |
| `bili_smart_resolution` | `false` | Step resolution down automatically until the estimated merged size fits `max_size` (no effect when `max_size` is `0`) |
| `bili_live_record_seconds` | `0` | Seconds of a live stream to record and send after the card (`0` sends room info and cover only). Needs `ffmpeg` |

## Advanced: Concurrency, Caching & Tools

| Option | Default | Description |
|---|---|---|
| `cache_size` | `50` | Number of parsed results kept in the in-memory LRU cache |
| `cache_max_size` | `2048` | Disk space for downloaded media in MiB. The oldest files are deleted first; files older than 7 days are always deleted (`0` = no size limit). |
| `parse_timeout` | `60` | Time limit in seconds for parsing a link, and again for preparing its card and images (`0` disables both) |
| `media_timeout` | `300` | Time limit in seconds for each audio or video file, including `ffmpeg` and `yt-dlp` work (`0` = no limit) |
| `max_concurrent_parses` | `8` | Max messages parsed and rendered concurrently bot-wide; identical in-flight links share one parse. Audio and video downloads have a separate limit of the same size (`0` = unlimited). |
| `download_concurrency` | `4` | Max concurrent media downloads per render |
| `ffmpeg_path` | `null` | Explicit path to `ffmpeg` (when not on `PATH`) |
| `ytdlp_path` | `null` | Explicit path to `yt-dlp` (when not on `PATH`; requires the `ytdlp` build feature) |
| `ytdlp_cookies_file` | `null` | Path to a Netscape-format cookies file passed to `yt-dlp` (used for YouTube/TikTok auth via `yt-dlp`) |

## Runtime State (`state.json`) {#runtime-state}

Changes made via [admin commands](commands.md) are persisted in `data/karta/state.json` and survive restarts:

| Field | Managed by | Description |
|---|---|---|
| `banned_users` | `/ban`, `/unban` | Globally banned QQ user IDs |
| `disabled_groups` | `/karta on\|off` | Group IDs toggled by `/karta` (disabled groups in blacklist mode; enabled groups in whitelist mode) |
| `group_disabled_platforms` | `/enable`, `/disable` | Per-group disabled platform slugs |
