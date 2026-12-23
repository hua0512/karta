use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use wreq::Client;
use wreq::header::HeaderMap;
use wreq_util::Emulation;

use crate::cache::FileCache;
use crate::config::Config;
use crate::constants::{DEFAULT_USER_AGENT, DOWNLOAD_TIMEOUT};
use crate::error::DownloadError;
use crate::http;

use super::ffmpeg::FFmpeg;

mod extensions;
mod single_flight;
mod transfer;

use extensions::{
    audio_extension_from_content, audio_extension_from_url, image_extension_from_url,
    video_extension_from_url,
};
pub(crate) use single_flight::SingleFlight;
use transfer::{DownloadTransfer, finalize_part, part_path};

/// Progress callback type for download progress reporting
pub type ProgressCallback = Box<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// Default GIF conversion frame rate.
const GIF_DEFAULT_FPS: u32 = 10;
/// Default GIF width in pixels; height is auto-calculated to keep the aspect.
const GIF_DEFAULT_WIDTH: u32 = 320;

/// Stream downloader with progress tracking and caching
pub struct StreamDownloader {
    client: Client,
    file_cache: FileCache,
    ffmpeg: FFmpeg,
    max_size: u64,
    max_duration: u64,
    /// Per-cache-entry locks so concurrent requests for the same media
    /// download it exactly once.
    flights: SingleFlight,
}

impl StreamDownloader {
    /// Create a new StreamDownloader
    pub fn new(config: &Config, data_path: &Path) -> Result<Self, DownloadError> {
        let client = Self::production_client_builder(config)?.build()?;
        Self::with_client(config, data_path, client)
    }

    /// The HTTP client builder `new` uses: browser emulation, redirect,
    /// transport retry, rotating DNS, timeout policy, and the configured proxy
    /// (an invalid proxy is an error).
    ///
    /// Exposed so tests can layer interception (DNS, TLS) on top of the
    /// production policy and pass the result to [`Self::with_client`].
    #[doc(hidden)]
    pub fn production_client_builder(
        config: &Config,
    ) -> Result<wreq::ClientBuilder, DownloadError> {
        Ok(
            http::client_builder(config, Duration::from_secs(DOWNLOAD_TIMEOUT))?
                .emulation(Emulation::Chrome131)
                .redirect(http::guard::redirect_policy(20))
                .gzip(true)
                .brotli(true),
        )
    }

    /// Create a new StreamDownloader with a custom HTTP client (for testing)
    pub fn with_client(
        config: &Config,
        data_path: &Path,
        client: Client,
    ) -> Result<Self, DownloadError> {
        let cache_dir = Config::cache_dir(data_path);
        let file_cache = FileCache::new(cache_dir)?;
        let ffmpeg = FFmpeg::new(config.ffmpeg_path.clone()).with_proxy(config.proxy_url());

        Ok(Self {
            client,
            file_cache,
            ffmpeg,
            max_size: config.max_size_bytes(),
            max_duration: config.duration_maximum,
            flights: SingleFlight::default(),
        })
    }

    /// Get the HTTP client
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Get the FFmpeg instance
    pub fn ffmpeg(&self) -> &FFmpeg {
        &self.ffmpeg
    }

    /// Get maximum allowed media duration in seconds (0 = unlimited)
    pub fn max_duration(&self) -> u64 {
        self.max_duration
    }

    /// Get the maximum allowed media size in bytes (0 = unlimited).
    pub fn max_size(&self) -> u64 {
        self.max_size
    }

    /// Get the file cache
    pub fn file_cache(&self) -> &FileCache {
        &self.file_cache
    }

    /// Download a file from URL
    pub async fn download(
        &self,
        url: &str,
        extension: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.transfer()
            .download_to_cache(url, extension, headers, None)
            .await
    }

    /// Download a video file
    pub async fn download_video(
        &self,
        url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let extension = video_extension_from_url(url);
        self.download(url, extension, headers).await
    }

    /// Download the first URL in `urls` that succeeds.
    ///
    /// `urls` is a ranked candidate list for the *same* media (a primary CDN
    /// followed by its backups). Distinct `(host, port)` endpoints are tried
    /// before repeating an already-tried endpoint, and an endpoint that fails
    /// TCP/TLS connection establishment is skipped for the rest of this call so
    /// alternate variants on the same blackholed host do not burn the render
    /// timeout. Only [`DownloadError::is_retriable`] failures advance to the
    /// next candidate; a size or duration rejection aborts immediately because
    /// every mirror serves identical bytes.
    ///
    /// `extension_for_url` returns `None` for audio whose URL does not tell its
    /// type; see [`Self::download_untyped_audio`].
    async fn download_first_available(
        &self,
        urls: &[String],
        extension_for_url: impl Fn(&str) -> Option<&'static str>,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let candidates = prioritize_distinct_endpoints(urls);
        let mut dead_endpoints: HashSet<EndpointKey> = HashSet::new();
        let mut last_error: Option<DownloadError> = None;

        for (index, candidate) in candidates.iter().enumerate() {
            if candidate
                .endpoint
                .as_ref()
                .is_some_and(|ep| dead_endpoints.contains(ep))
            {
                tracing::debug!(
                    url = %candidate.url,
                    "Skipping backup URL on endpoint that already failed to connect"
                );
                continue;
            }

            let download = match extension_for_url(&candidate.url) {
                Some(extension) => {
                    self.download(&candidate.url, extension, headers.clone())
                        .await
                }
                None => {
                    self.download_untyped_audio(&candidate.url, headers.clone())
                        .await
                }
            };
            match download {
                Ok(path) => {
                    if index > 0 {
                        tracing::debug!(index, url = %candidate.url, "Fell back to a backup download URL");
                    }
                    return Ok(path);
                }
                Err(e) if e.is_retriable() => {
                    if is_connect_error(&e)
                        && let Some(ep) = &candidate.endpoint
                    {
                        dead_endpoints.insert(ep.clone());
                    }
                    let has_remaining = candidates[index + 1..].iter().any(|next| {
                        next.endpoint
                            .as_ref()
                            .is_none_or(|ep| !dead_endpoints.contains(ep))
                    });
                    if has_remaining {
                        tracing::warn!(
                            error = %e,
                            url = %candidate.url,
                            "Download URL failed, trying the next candidate"
                        );
                        last_error = Some(e);
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }

        Err(last_error
            .unwrap_or_else(|| DownloadError::InvalidUrl("no download URL provided".to_string())))
    }

    /// Download a video, falling back through backup URLs.
    pub async fn download_video_candidates(
        &self,
        urls: &[String],
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_first_available(urls, |url| Some(video_extension_from_url(url)), headers)
            .await
    }

    /// Download an encrypted video file and decrypt it with FFmpeg.
    ///
    /// `urls` lists the same file, best first. `decryption_key` is the 32
    /// lowercase hex characters of the CENC-AES-CTR key.
    pub async fn download_video_decrypt(
        &self,
        urls: &[String],
        decryption_key: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let url = urls.first().map(String::as_str).unwrap_or_default();
        let cache_key = FileCache::key_from_url(&format!("decrypt:{}", url));
        let output_path = self.file_cache.get_path(&cache_key, "mp4");

        // Hold the per-entry flight across check + download + decrypt so a
        // concurrent request waits and then re-checks the cache.
        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;

        // Check cache first
        if let Some(cached_path) = self.file_cache.get(&cache_key, "mp4") {
            tracing::debug!("Cache hit for decrypted video");
            return Ok(cached_path);
        }

        // Download the encrypted file first
        let encrypted_path = self
            .download_first_available(urls, |_| Some("enc"), headers)
            .await?;

        // Ensure parent directory exists
        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // ffmpeg writes to a `.part` file that is only renamed into the cache
        // on success, so an interrupted run is never served as a cache hit.
        let part = part_path(&output_path);
        let result = match self
            .ffmpeg
            .decrypt(&encrypted_path, &part, decryption_key)
            .await
        {
            Ok(()) => self.check_output_size(&part).await,
            Err(e) => Err(e),
        };

        // Only this method downloads the `enc` entry, and it does so
        // under the flight held above, so no other request can be reading it.
        let _ = tokio::fs::remove_file(&encrypted_path).await;

        finalize_part(result, &part, &output_path).await
    }

    /// Download an image file
    pub async fn download_image(
        &self,
        url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let extension = image_extension_from_url(url);
        self.download(url, extension, headers).await
    }

    /// Download an image, falling back through backup URLs.
    pub async fn download_image_candidates(
        &self,
        urls: &[String],
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_first_available(urls, |url| Some(image_extension_from_url(url)), headers)
            .await
    }

    /// Download an audio file
    pub async fn download_audio(
        &self,
        url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_audio_candidates(&[url.to_string()], headers)
            .await
    }

    /// Download an audio file, falling back through backup URLs.
    pub async fn download_audio_candidates(
        &self,
        urls: &[String],
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_first_available(urls, audio_extension_from_url, headers)
            .await
    }

    /// Download audio whose URL does not tell its type, and name the file after
    /// what it contains.
    async fn download_untyped_audio(
        &self,
        url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let cache_key = FileCache::key_from_url(url);

        // Only this method uses the `audio` entry, and it does so under this
        // flight, so no other request can be reading the file it renames.
        let flight_key = self.file_cache.get_path(&cache_key, "untyped");
        let _flight = self.flights.acquire(&flight_key.to_string_lossy()).await;

        if let Some(cached_path) = ["m4a", "mp3"]
            .iter()
            .find_map(|extension| self.file_cache.get(&cache_key, extension))
        {
            tracing::debug!("Cache hit for {}", url);
            return Ok(cached_path);
        }

        let downloaded = self.download(url, "audio", headers).await?;
        let mut head = Vec::new();
        tokio::fs::File::open(&downloaded)
            .await?
            .take(8)
            .read_to_end(&mut head)
            .await?;
        let output_path = self
            .file_cache
            .get_path(&cache_key, audio_extension_from_content(&head));
        finalize_part(Ok(()), &downloaded, &output_path).await
    }

    /// Download and merge video + audio streams
    pub async fn download_and_merge(
        &self,
        video_url: &str,
        audio_url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let video_urls = [video_url.to_string()];
        let audio_urls = [audio_url.to_string()];
        self.download_and_merge_candidates(&video_urls, &audio_urls, headers)
            .await
    }

    /// Download and merge video + audio streams, falling back through backup
    /// URLs on either side.
    ///
    /// The cache key is derived from the primary URLs only, so a run that had
    /// to fall back to a backup CDN still populates (and later hits) the same
    /// merged entry.
    pub async fn download_and_merge_candidates(
        &self,
        video_urls: &[String],
        audio_urls: &[String],
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let (Some(primary_video), Some(primary_audio)) = (video_urls.first(), audio_urls.first())
        else {
            return Err(DownloadError::InvalidUrl(
                "missing video or audio stream URL".to_string(),
            ));
        };

        // Generate cache key from both primary URLs
        let cache_key = FileCache::key_from_url(&format!("{}|{}", primary_video, primary_audio));
        let output_path = self.file_cache.get_path(&cache_key, "mp4");

        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;

        // Check cache first
        if let Some(cached_path) = self.file_cache.get(&cache_key, "mp4") {
            tracing::debug!("Cache hit for merged video");
            return Ok(cached_path);
        }

        // Ensure parent directory exists
        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Download video and audio in parallel
        let video_headers = headers.clone();
        let audio_headers = headers;

        let (video_result, audio_result) = tokio::join!(
            self.download_first_available(video_urls, |_| Some("m4v"), video_headers),
            self.download_first_available(audio_urls, |_| Some("m4a"), audio_headers)
        );

        let video_path = video_result?;
        let audio_path = audio_result?;

        // Merge with FFmpeg into a `.part` file, promoted only on success
        let part = part_path(&output_path);
        let result = match self.ffmpeg.merge_av(&video_path, &audio_path, &part).await {
            // The per-stream cap bounds each input separately; the merged file
            // is what actually gets sent, so it needs its own check.
            Ok(()) => self.check_output_size(&part).await,
            Err(e) => Err(e),
        };

        // The inputs are URL-keyed cache entries that other requests may be
        // reading right now, so they stay for the periodic cache cleanup.
        finalize_part(result, &part, &output_path).await
    }

    /// Download video + BGM and merge with audio mixing (amix).
    ///
    /// Unlike [`Self::download_and_merge`] which simply muxes separate streams, this
    /// overlays the BGM onto the video's existing audio track using ffmpeg's
    /// `amix` filter, falling back to a simple merge if the video has no audio.
    pub async fn download_and_merge_bgm(
        &self,
        video_url: &str,
        bgm_url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        let cache_key = FileCache::key_from_url(&format!("{}|bgm|{}", video_url, bgm_url));
        let output_path = self.file_cache.get_path(&cache_key, "mp4");

        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;

        if let Some(cached_path) = self.file_cache.get(&cache_key, "mp4") {
            tracing::debug!("Cache hit for BGM-merged video");
            return Ok(cached_path);
        }

        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let (video_result, audio_result) = tokio::join!(
            self.download(video_url, "mp4", headers.clone()),
            self.download(bgm_url, "mp3", headers)
        );

        let video_path = video_result?;
        let audio_path = audio_result?;

        let part = part_path(&output_path);
        let result = match self
            .ffmpeg
            .merge_with_bgm(&video_path, &audio_path, &part)
            .await
        {
            Ok(()) => self.check_output_size(&part).await,
            Err(e) => Err(e),
        };

        // Inputs are shared cache entries; see `download_and_merge_candidates`.
        finalize_part(result, &part, &output_path).await
    }

    /// Record a bounded clip from a live stream URL.
    ///
    /// Live streams have no end and no `Content-Length`, so the normal
    /// download path cannot bound them; `seconds` is the only limit, and the
    /// resulting clip is still checked against the size cap.
    pub async fn download_stream_segment(
        &self,
        stream_url: &str,
        seconds: u64,
        headers: Option<&[(&str, &str)]>,
    ) -> Result<PathBuf, DownloadError> {
        let cache_key = FileCache::key_from_url(&format!("live:{seconds}:{stream_url}"));
        let output_path = self.file_cache.get_path(&cache_key, "mp4");

        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;

        if let Some(cached_path) = self.file_cache.get(&cache_key, "mp4") {
            tracing::debug!("Cache hit for live stream clip");
            return Ok(cached_path);
        }

        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let part = part_path(&output_path);
        let result = match self
            .ffmpeg
            .record_stream(stream_url, &part, seconds, headers)
            .await
        {
            Ok(()) => self.check_output_size(&part).await,
            Err(e) => Err(e),
        };

        finalize_part(result, &part, &output_path).await
    }

    /// Reject an ffmpeg output file that exceeds the configured size cap.
    ///
    /// Streaming downloads are capped as they arrive, but a merged, decrypted
    /// or transcoded file is produced locally and can land above the limit even
    /// when every input stayed under it.
    async fn check_output_size(&self, path: &Path) -> Result<(), DownloadError> {
        let size = tokio::fs::metadata(path).await?.len();
        if self.max_size > 0 && size > self.max_size {
            tracing::warn!(
                size,
                limit = self.max_size,
                "FFmpeg output exceeds the size limit"
            );
            return Err(DownloadError::FileTooLarge {
                size,
                limit: self.max_size,
            });
        }
        Ok(())
    }

    /// Check if duration is within limits
    pub fn check_duration(&self, duration: u64) -> Result<(), DownloadError> {
        if self.max_duration > 0 && duration > self.max_duration {
            return Err(DownloadError::DurationTooLong {
                duration,
                limit: self.max_duration,
            });
        }
        Ok(())
    }

    /// Create headers with referer
    pub fn headers_with_referer(referer: &str) -> HeaderMap {
        http::headers_with_dynamic_referer(DEFAULT_USER_AGENT, referer)
    }

    /// Download a file with progress callback
    pub async fn download_with_progress(
        &self,
        url: &str,
        extension: &str,
        headers: Option<HeaderMap>,
        progress: Option<ProgressCallback>,
    ) -> Result<PathBuf, DownloadError> {
        self.transfer()
            .download_to_cache(url, extension, headers, progress)
            .await
    }

    fn transfer(&self) -> DownloadTransfer<'_> {
        DownloadTransfer::new(&self.client, &self.file_cache, self.max_size, &self.flights)
    }

    /// Convert a video to GIF (for short clips)
    ///
    /// # Arguments
    /// * `video_url` - URL of the video to convert
    /// * `headers` - Optional headers for the request
    /// * `max_duration` - Maximum duration in seconds (videos longer than this will fail)
    /// * `fps` - Frames per second for the GIF (default: 10)
    /// * `width` - Width of the GIF (default: 320, height is auto-calculated)
    pub async fn download_as_gif(
        &self,
        video_url: &str,
        headers: Option<HeaderMap>,
        max_duration: Option<u64>,
        fps: Option<u32>,
        width: Option<u32>,
    ) -> Result<PathBuf, DownloadError> {
        let cache_key = FileCache::key_from_url(&format!("gif:{}", video_url));
        let output_path = self.file_cache.get_path(&cache_key, "gif");

        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;

        // Check cache first
        if let Some(cached_path) = self.file_cache.get(&cache_key, "gif") {
            tracing::debug!("Cache hit for GIF");
            return Ok(cached_path);
        }

        // Download the video first
        let video_path = self.download(video_url, "mp4", headers).await?;

        // Check duration if specified
        if let Some(max_dur) = max_duration {
            match self.ffmpeg.get_duration(video_path.as_path()).await {
                Ok(duration) if duration > max_dur => {
                    return Err(DownloadError::DurationTooLong {
                        duration,
                        limit: max_dur,
                    });
                }
                Ok(_) => {}
                // The size cap in download() still bounds the GIF source.
                Err(e) => {
                    tracing::warn!(error = %e, "ffprobe failed, skipping GIF duration check");
                }
            }
        }

        // Ensure parent directory exists
        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Convert to GIF via a `.part` file, promoted only on success
        let part = part_path(&output_path);
        let result = match self
            .ffmpeg
            .video_to_gif(
                &video_path,
                &part,
                fps.unwrap_or(GIF_DEFAULT_FPS),
                width.unwrap_or(GIF_DEFAULT_WIDTH),
            )
            .await
        {
            Ok(()) => self.check_output_size(&part).await,
            Err(e) => Err(e),
        };

        // The source video is a shared cache entry; see
        // `download_and_merge_candidates`.
        finalize_part(result, &part, &output_path).await
    }

    /// Download an avatar image and process it for rendering
    pub async fn download_avatar(
        &self,
        url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_image(url, headers).await
    }

    /// Download an avatar image, falling back through backup URLs.
    pub async fn download_avatar_candidates(
        &self,
        urls: &[String],
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_image_candidates(urls, headers).await
    }

    /// Download a cover image for rendering
    pub async fn download_cover(
        &self,
        url: &str,
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_image(url, headers).await
    }

    /// Download a cover image, falling back through backup URLs.
    pub async fn download_cover_candidates(
        &self,
        urls: &[String],
        headers: Option<HeaderMap>,
    ) -> Result<PathBuf, DownloadError> {
        self.download_image_candidates(urls, headers).await
    }

    /// Extract and cache a JPEG cover frame from a local video file.
    pub async fn extract_video_cover(&self, video_path: &Path) -> Result<PathBuf, DownloadError> {
        let cache_key = FileCache::key_from_url(&format!("cover:{}", video_path.to_string_lossy()));
        let output_path = self.file_cache.get_path(&cache_key, "jpg");

        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;

        if let Some(cached_path) = self.file_cache.get(&cache_key, "jpg") {
            tracing::debug!("Cache hit for extracted video cover");
            return Ok(cached_path);
        }

        if let Some(parent) = output_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let part = part_path(&output_path);
        let result = match self.ffmpeg.extract_video_cover(video_path, &part).await {
            Ok(()) => self.check_output_size(&part).await,
            Err(e) => Err(e),
        };

        finalize_part(result, &part, &output_path).await
    }
}

/// Shared downloader type
pub type SharedDownloader = Arc<StreamDownloader>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EndpointKey {
    host: String,
    port: Option<u16>,
}

impl EndpointKey {
    fn from_url(raw: &str) -> Option<Self> {
        let parsed = url::Url::parse(raw).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        Some(Self {
            host,
            port: parsed.port_or_known_default(),
        })
    }
}

struct DownloadCandidate {
    url: String,
    endpoint: Option<EndpointKey>,
}

fn is_connect_error(error: &DownloadError) -> bool {
    match error {
        DownloadError::Http(error) => error.is_connect(),
        DownloadError::Blocked(_) => true,
        _ => false,
    }
}

/// Deduplicate `urls` and place the first candidate of each distinct
/// `(host, port)` endpoint before alternate URLs on already-seen endpoints.
///
/// The primary URL (`urls[0]`) is always kept first, while secondary variants
/// hosted on the same CDN domain move behind distinct CDN hosts so a single
/// blackholed CDN host fails over immediately.
fn prioritize_distinct_endpoints(urls: &[String]) -> Vec<DownloadCandidate> {
    let mut seen_urls = HashSet::new();
    let mut seen_endpoints = HashSet::new();
    let mut primary_hosts = Vec::with_capacity(urls.len());
    let mut repeat_hosts = Vec::new();

    for raw in urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen_urls.insert(trimmed) {
            continue;
        }
        let endpoint = EndpointKey::from_url(trimmed);
        let is_repeat = endpoint
            .as_ref()
            .is_some_and(|ep| !seen_endpoints.insert(ep.clone()));
        let candidate = DownloadCandidate {
            url: trimmed.to_owned(),
            endpoint,
        };
        if is_repeat {
            repeat_hosts.push(candidate);
        } else {
            primary_hosts.push(candidate);
        }
    }

    primary_hosts.extend(repeat_hosts);
    primary_hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_proxy_is_rejected_instead_of_ignored() {
        let temp_dir = tempfile::tempdir().unwrap();
        for proxy in ["not a proxy", "http://user:secret@[::1", "http://[::1"] {
            let config = Config {
                proxy: Some(proxy.to_string()),
                ..Config::default()
            };
            let err = match StreamDownloader::new(&config, temp_dir.path()) {
                Ok(_) => panic!("invalid proxy {proxy:?} must not fall back to direct downloads"),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("proxy"), "{err}");
            assert!(!err.contains("secret"), "proxy credentials leaked: {err}");
        }
    }

    #[test]
    fn prioritize_distinct_endpoints_keeps_primary_and_diversifies_hosts() {
        let urls = vec![
            "https://p3.douyinpic.com/a.webp".to_string(),
            "https://p3.douyinpic.com/a.webp".to_string(),
            "https://p3.douyinpic.com/a.jpg".to_string(),
            "https://p11.douyinpic.com/a.webp".to_string(),
            "http://127.0.0.1:8080/a.jpg".to_string(),
            "http://127.0.0.1:8081/a.jpg".to_string(),
            "https://p6.douyinpic.com/a.webp".to_string(),
            "https://p11.douyinpic.com/a.jpg".to_string(),
        ];

        let ordered: Vec<String> = prioritize_distinct_endpoints(&urls)
            .into_iter()
            .map(|c| c.url)
            .collect();
        assert_eq!(
            ordered,
            vec![
                "https://p3.douyinpic.com/a.webp",
                "https://p11.douyinpic.com/a.webp",
                "http://127.0.0.1:8080/a.jpg",
                "http://127.0.0.1:8081/a.jpg",
                "https://p6.douyinpic.com/a.webp",
                "https://p3.douyinpic.com/a.jpg",
                "https://p11.douyinpic.com/a.jpg",
            ]
        );
    }
}
