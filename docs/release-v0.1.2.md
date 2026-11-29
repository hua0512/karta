# Karta v0.1.2

Maintenance & security release migrating direct date-time handling from `chrono` to `jiff` and updating workspace dependencies to resolve all `cargo audit` vulnerabilities.

## Highlights

- **Security & Dependency Updates (`cargo audit` clean)**
  - Updated `cookie` (`0.18.2` → `0.18.3`, resolving `RUSTSEC-2026-0594`), `url` (`2.5.8` → `2.5.9`, resolving `RUSTSEC-2026-0592`), and `rustix` (`1.1.5` → `1.1.6`, resolving `RUSTSEC-2026-0486`).
  - Upgraded workspace and transitive dependencies to latest stable releases, including `wreq 0.16.5`, `wreq-util 0.2.1`, `qrcode 0.15`, `fast_image_resize 6.2`, `libwebp-sys 0.14.5`, and `aes 0.9.4`.
- **Migrated `chrono` → `jiff`**
  - Replaced all direct `chrono` usages in `karta-core` and `karta-platforms` with `jiff 1.0` (`default-features = false, features = ["std"]`) for timestamp formatting and NGA / Twitter timestamp parsing.

## Installation

### Docker (Multi-Arch)

```bash
docker pull ghcr.io/hua0512/karta:0.1.2
```

### Prebuilt Binaries

Release archives include `karta` and `karta-cli` for `linux-gnu`, `linux-musl` (`x86_64` / `aarch64`), and `x86_64-pc-windows-msvc`.
