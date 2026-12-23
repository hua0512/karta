# Karta v0.2.0

Replies arrive faster, TikTok photo posts work, and links from strangers can no longer reach your network, fill your disk or exhaust memory.

## Before you upgrade

- **Invalid config:** Karta no longer starts with defaults when `config.json` has a syntax error or an invalid value. It logs what is wrong and stays off until you fix the file. Unknown option names only cause a warning.
- **Access control:** Karta now applies `access_control` itself and turns off Kovi's own list for the plugin. A message counts as listed when its sender is in `users` **or** its group is in `groups`, so a whitelisted user is served in every group.
- **Rate limit:** each user can have 20 links parsed per minute. Change it with `user_parses_per_minute` (`0` = unlimited).
- **Private addresses:** requests to private and loopback addresses are refused. If your DNS maps platform hosts to a gateway on your LAN, set `allow_private_addresses` to `true`. A proxy on a private address works either way.
- **Proxy:** `ffmpeg` only supports `http://` proxies, so with another kind, streams it reads itself (Bilibili live clips, some AcFun videos) are not downloaded.
- **Disk space:** downloaded media is kept to 2048 MiB, oldest deleted first. Change it with `cache_max_size` (`0` = no limit).

## Highlights

- **Replies**
  - The card and images are sent first; audio and video follow as soon as each is downloaded, with a time limit of their own (`media_timeout`).
  - Media that is skipped or fails is replaced by a notice.
  - Bilibili dynamics, NGA posts and Xiaoheihe posts send their first 20 images, and the card tells how many there are.
- **Platforms**
  - **TikTok:** works without `yt-dlp`, supports photo posts with their music, and follows `tiktok.com/t/…` links.
  - **Others:** many parser fixes, among them for Bilibili, Douyin, Instagram, AcFun, YouTube, Kuaishou and WeChat.
  - A slow first attempt now leaves time for the fallback after it.
- **Cards**
  - Characters the card font lacks are drawn with fonts installed on the system. The Docker image includes Noto.
  - The size of cards and of the pictures in them is limited, so one long post cannot use up the memory.
- **Reliability**
  - An internal error while handling one message no longer stops the bot.
  - The configured proxy is used for every request, including emoji.
  - Releases are published only after all checks pass.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.2.0
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
