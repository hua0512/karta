use std::path::PathBuf;
use std::time::Duration;

use image::RgbaImage;
use tokio::fs;
use tracing::{debug, warn};
use wreq::StatusCode;

use crate::cache::Cache;
use crate::error::{DownloadError, ParserError};
use crate::http;
use crate::render::image::processing;

use super::config::EmojiConfig;
use super::detection::emoji_to_cdn_codepoints;

/// Upper bound on in-memory emoji images (LRU-evicted beyond this; evicted
/// entries reload from the disk cache).
const MEMORY_CACHE_CAPACITY: usize = 128;

/// Connect timeout for emoji CDN fetches. The default CDNs may be blackholed
/// (hang, not refuse) in some regions, so an unbounded client would stall the
/// whole card render.
const EMOJI_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Total per-request timeout for a single emoji CDN fetch. Two CDNs in a row
/// should fit in the card's emoji prefetch limit.
const EMOJI_FETCH_TIMEOUT: Duration = Duration::from_secs(4);

/// Upper bound on remembered failed codepoint fetches.
const NEGATIVE_CACHE_CAPACITY: usize = 256;

/// How long a missing emoji or a CDN that is down is remembered before the
/// next try.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// HTTP client for the emoji CDN with the configured proxy. The operator
/// chose `emoji_cdn_url`, so it may be on the local network.
fn cdn_client(config: &crate::config::Config) -> Result<wreq::Client, DownloadError> {
    let mut resolver = crate::http::dns_resolver(config);
    if let Some(host) = config
        .emoji_cdn_url
        .as_deref()
        .and_then(|url| url::Url::parse(url).ok())
        .and_then(|url| url.host_str().map(str::to_string))
    {
        resolver = resolver.trusting(&host);
    }
    let client = crate::http::client_builder(config, EMOJI_FETCH_TIMEOUT)?
        .connect_timeout(EMOJI_CONNECT_TIMEOUT)
        // One try per CDN: a missing emoji is drawn as text.
        .retry(wreq::retry::Policy::never())
        .dns_resolver(resolver)
        .build()?;
    Ok(client)
}

/// Emoji source for fetching and caching emoji images
pub struct EmojiSource {
    config: EmojiConfig,
    client: wreq::Client,
    /// Bounded in-memory LRU cache of loaded emoji images
    cache: Cache<String, RgbaImage>,
    /// Codepoints a CDN recently said it does not have.
    failed: Cache<String, ()>,
    /// Base URLs of CDNs that recently did not answer. One emoji finds that
    /// out for all others.
    down: Cache<String, ()>,
}

/// Why a CDN gave no image.
enum FetchError {
    /// It answered: there is no usable image for this emoji.
    Missing(String),
    /// It did not answer, or not in working order.
    Down(String),
}

impl EmojiSource {
    /// Create a new emoji source with the given configuration
    pub fn new(config: EmojiConfig) -> Self {
        let client = wreq::Client::builder()
            .connect_timeout(EMOJI_CONNECT_TIMEOUT)
            .timeout(EMOJI_FETCH_TIMEOUT)
            .build()
            .unwrap_or_else(|e| {
                warn!("Failed to build emoji HTTP client with timeouts: {e}");
                wreq::Client::new()
            });
        Self::with_client(config, client)
    }

    /// The source the bot uses: settings and proxy from its config.
    ///
    /// Emoji are turned off if the client cannot be built, rather than
    /// fetched without the configured proxy.
    pub fn from_config(config: &crate::config::Config, data_path: &std::path::Path) -> Self {
        let mut emoji_config = EmojiConfig::from_config(config, data_path);
        let client = cdn_client(config).unwrap_or_else(|e| {
            warn!("Emoji images are off: {e}");
            emoji_config.enabled = false;
            wreq::Client::new()
        });
        Self::with_client(emoji_config, client)
    }

    /// Create a new emoji source with a custom HTTP client
    pub fn with_client(config: EmojiConfig, client: wreq::Client) -> Self {
        Self {
            config,
            client,
            cache: Cache::new(MEMORY_CACHE_CAPACITY),
            failed: Cache::with_ttl(NEGATIVE_CACHE_CAPACITY, NEGATIVE_CACHE_TTL),
            down: Cache::with_ttl(NEGATIVE_CACHE_CAPACITY, NEGATIVE_CACHE_TTL),
        }
    }

    /// Check if emoji rendering is enabled
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// The emoji configuration in effect for this source
    pub fn config(&self) -> &EmojiConfig {
        &self.config
    }

    /// Get the emoji image for a given emoji string
    ///
    /// Returns None if the emoji cannot be fetched or loaded
    pub async fn get_emoji_image(&self, emoji: &str) -> Option<RgbaImage> {
        if !self.config.enabled {
            return None;
        }

        let codepoints = emoji_to_cdn_codepoints(emoji, self.config.style);

        if let Some(img) = self.cache.get_cloned(&codepoints) {
            return Some(img);
        }

        // (Checked before the disk cache: an emoji no CDN has was never
        // written to disk.)
        if self.failed.contains_key(&codepoints) {
            return None;
        }

        let cached = match fs::read(self.get_cache_path(&codepoints)).await {
            Ok(bytes) => decode(bytes).await,
            Err(_) => None,
        };
        let image = match cached {
            Some(image) => image,
            None => self.fetch_emoji(&codepoints).await?,
        };
        self.cache.insert(codepoints, image.clone());
        Some(image)
    }

    /// Clear the in-memory cache
    pub fn clear_memory_cache(&self) {
        self.cache.clear();
    }

    /// Clear both memory and disk cache
    pub async fn clear_all_cache(&self) -> Result<(), String> {
        self.clear_memory_cache();

        if self.config.cache_dir.exists() {
            fs::remove_dir_all(&self.config.cache_dir)
                .await
                .map_err(|e| format!("Failed to remove cache dir: {}", e))?;
        }

        Ok(())
    }

    fn get_cache_path(&self, codepoints: &str) -> PathBuf {
        self.config.source_cache_dir().join(format!(
            "{}{}",
            codepoints,
            self.config.style.extension()
        ))
    }

    async fn fetch_emoji(&self, codepoints: &str) -> Option<RgbaImage> {
        let base_urls = match &self.config.custom_cdn_url {
            Some(url) => vec![url.as_str()],
            None => self.config.style.fallback_cdn_urls(),
        };
        let mut is_missing = false;
        for base_url in base_urls {
            let cdn = base_url.to_string();
            if self.down.contains_key(&cdn) {
                continue;
            }
            let url = format!("{base_url}/{codepoints}{}", self.config.style.extension());
            match self.fetch_from_url(&url, codepoints).await {
                Ok(image) => {
                    // It may have been slow for another emoji only.
                    self.down.remove(&cdn);
                    return Some(image);
                }
                Err(FetchError::Missing(e)) => {
                    debug!("CDN {base_url} has no emoji {codepoints}: {e}");
                    is_missing = true;
                }
                Err(FetchError::Down(e)) => {
                    warn!("Emoji CDN {base_url} is down, not using it for a while: {e}");
                    self.down.insert(cdn, ());
                }
            }
        }
        if is_missing {
            self.failed.insert(codepoints.to_string(), ());
        }
        None
    }

    async fn fetch_from_url(&self, url: &str, codepoints: &str) -> Result<RgbaImage, FetchError> {
        debug!("Fetching emoji from: {}", url);

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| FetchError::Down(ParserError::from(e).to_string()))?;
        let status = response.status();
        if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
            return Err(FetchError::Missing(status.to_string()));
        }
        let bytes = http::checked_bytes(response)
            .await
            .map_err(|e| FetchError::Down(e.to_string()))?;

        // Decode before caching so a non-image 200 (e.g. a captive portal
        // page) is never persisted.
        let image = decode(bytes.clone())
            .await
            .ok_or_else(|| FetchError::Missing("not an image".to_string()))?;

        if let Err(e) = self.save_to_cache(codepoints, &bytes).await {
            warn!("Failed to cache emoji: {}", e);
        }

        Ok(image)
    }

    async fn save_to_cache(&self, codepoints: &str, data: &[u8]) -> Result<(), String> {
        fs::create_dir_all(self.config.source_cache_dir())
            .await
            .map_err(|e| format!("Failed to create cache dir: {}", e))?;

        let cache_path = self.get_cache_path(codepoints);
        fs::write(&cache_path, data)
            .await
            .map_err(|e| format!("Failed to write cache file: {}", e))?;

        Ok(())
    }
}

async fn decode(bytes: Vec<u8>) -> Option<RgbaImage> {
    tokio::task::spawn_blocking(move || {
        let (image, _memory) = processing::decode(&bytes)?;
        Some(image.into_rgba8())
    })
    .await
    .ok()?
}
