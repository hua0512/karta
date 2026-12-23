use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::process::Command;

use crate::cache::cache_key;
use crate::error::{DownloadError, DownloadResult};

use super::{VideoInfo, YtdlpDownloader};

/// Generous upper bound for one yt-dlp invocation: fetching a
/// `max_duration`-length video at the `--max-filesize` cap over a slow link,
/// plus ffmpeg merge/extract post-processing.
const YTDLP_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DownloadKind {
    Video,
    Audio,
}

impl DownloadKind {
    fn output_extension(self) -> &'static str {
        match self {
            Self::Video => "mp4",
            Self::Audio => "flac",
        }
    }

    fn template_extension(self) -> &'static str {
        match self {
            Self::Video => "mp4",
            Self::Audio => "%(ext)s",
        }
    }

    fn add_format_args(self, cmd: &mut Command, max_size: u64) {
        match self {
            Self::Video => {
                cmd.arg("-f")
                    .arg(video_format(max_size))
                    .arg("--merge-output-format")
                    .arg("mp4");
            }
            Self::Audio => {
                cmd.arg("-f")
                    .arg("bestaudio/best")
                    .arg("-x")
                    .arg("--audio-format")
                    .arg("flac")
                    .arg("--audio-quality")
                    .arg("0");
            }
        }
    }

    fn failure_context(self) -> &'static str {
        match self {
            Self::Video => "yt-dlp download failed",
            Self::Audio => "yt-dlp audio extraction failed",
        }
    }
}

/// Format selector for the best video that fits into `max_size` bytes (0 = any).
///
/// yt-dlp filters each stream before it merges them and cannot filter on the
/// sum, so video and audio get separate shares of the limit. Streams of unknown
/// size only count (`<=?`) when no stream is known to fit: YouTube lists an HLS
/// variant without a size next to every file, up to 4K. When nothing fits, the
/// lowest quality is left for `--max-filesize` to accept or report.
fn video_format(max_size: u64) -> String {
    if max_size == 0 {
        return "bv*+ba/b".to_string();
    }
    let audio = max_size / 5;
    let video = max_size - audio;
    let known = ["filesize", "filesize_approx"]
        .map(|size| format!("bv*[{size}<={video}]+ba[{size}<={audio}]/b[{size}<={max_size}]"));
    let maybe = |limit: u64| format!("[filesize<=?{limit}][filesize_approx<=?{limit}]");
    format!(
        "{}/bv*{}+ba{}/b{}/wv*+wa/w",
        known.join("/"),
        maybe(video),
        maybe(audio),
        maybe(max_size),
    )
}

impl YtdlpDownloader {
    fn add_cookie_proxy_args(&self, cmd: &mut Command) {
        if let Some(cookies) = &self.config.cookies_file {
            cmd.arg("--cookies").arg(cookies);
        }

        if let Some(proxy) = &self.config.proxy {
            cmd.arg("--proxy").arg(proxy);
        }
    }

    fn add_quiet_args(cmd: &mut Command) {
        cmd.arg("--no-warnings").arg("--quiet");
    }

    pub(super) fn build_info_command(&self, url: &str) -> Command {
        let mut cmd = Command::new(&self.config.ytdlp_path);
        cmd.arg("--dump-json").arg("--no-download");
        self.add_cookie_proxy_args(&mut cmd);
        Self::add_quiet_args(&mut cmd);
        // `--` so an attacker-shaped URL can never be parsed as an option
        cmd.arg("--").arg(url);
        cmd
    }

    fn output_path(&self, url: &str, kind: DownloadKind) -> PathBuf {
        self.config
            .output_dir
            .join(generate_filename(url, kind.output_extension()))
    }

    fn build_download_command(
        &self,
        url: &str,
        kind: DownloadKind,
        output_template: &Path,
    ) -> Command {
        let mut cmd = Command::new(&self.config.ytdlp_path);
        cmd.arg("-o").arg(output_template);
        kind.add_format_args(&mut cmd, self.config.max_size);
        if self.config.max_size > 0 {
            cmd.arg("--max-filesize")
                .arg(self.config.max_size.to_string());
        }
        self.add_cookie_proxy_args(&mut cmd);
        // Not `--quiet`: it also suppresses the max-filesize skip marker,
        // the only place yt-dlp reports the oversize media's actual size.
        cmd.arg("--no-warnings").arg("--no-progress");
        // `--` so an attacker-shaped URL can never be parsed as an option
        cmd.arg("--").arg(url);
        cmd
    }

    fn check_limits(&self, info: &VideoInfo) -> DownloadResult<()> {
        if info.is_live() {
            return Err(DownloadError::Ytdlp(
                "live streams cannot be downloaded".to_string(),
            ));
        }
        if self.config.max_duration > 0
            && let Some(duration) = info.duration_secs()
            && duration > self.config.max_duration
        {
            return Err(DownloadError::DurationTooLong {
                duration,
                limit: self.config.max_duration,
            });
        }
        Ok(())
    }

    pub(super) async fn run_command(
        mut cmd: Command,
        failure_context: &str,
    ) -> DownloadResult<Output> {
        // Reap yt-dlp when the timeout fires or the caller's future is dropped
        cmd.kill_on_drop(true);
        let output = tokio::time::timeout(YTDLP_TIMEOUT, cmd.output())
            .await
            .map_err(|_| {
                DownloadError::Ytdlp(format!(
                    "{}: timed out after {}s",
                    failure_context,
                    YTDLP_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| DownloadError::Ytdlp(format!("Failed to run yt-dlp: {}", e)))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DownloadError::Ytdlp(format!(
                "{}: {}",
                failure_context,
                stderr.trim()
            )));
        }

        Ok(output)
    }

    pub(super) async fn download_media(
        &self,
        url: &str,
        kind: DownloadKind,
    ) -> DownloadResult<PathBuf> {
        let info = self.extract_info(url).await?;
        self.check_limits(&info)?;

        let output_path = self.output_path(url, kind);
        let _flight = self.flights.acquire(&output_path.to_string_lossy()).await;
        if tokio::fs::try_exists(&output_path).await.unwrap_or(false) {
            return Ok(output_path);
        }

        tokio::fs::create_dir_all(&self.config.output_dir).await?;

        // Stage inside `output_dir` (same filesystem for atomic rename) so
        // concurrent callers or failed/killed yt-dlp runs can never observe or
        // leave behind a partial file at `output_path`.
        let stem = cache_key(url);
        let staging = StagingDir::create_in(&self.config.output_dir, &stem).await?;
        let staged_template = staging
            .path()
            .join(generate_filename(url, kind.template_extension()));
        let staged_output = staging
            .path()
            .join(generate_filename(url, kind.output_extension()));

        let cmd = self.build_download_command(url, kind, &staged_template);
        let output = Self::run_command(cmd, kind.failure_context()).await?;

        if !tokio::fs::try_exists(&staged_output).await.unwrap_or(false) {
            return Err(missing_output_error(
                self.config.max_size,
                &output.stdout,
                &output.stderr,
            ));
        }

        // `--max-filesize` covers neither fragmented formats nor the sum of
        // the merged streams. Extracted audio is exempt: FLAC is larger than
        // the source the cap was applied to.
        if kind == DownloadKind::Video && self.config.max_size > 0 {
            let size = tokio::fs::metadata(&staged_output).await?.len();
            if size > self.config.max_size {
                return Err(DownloadError::FileTooLarge {
                    size,
                    limit: self.config.max_size,
                });
            }
        }

        tokio::fs::rename(&staged_output, &output_path).await?;
        staging.cleanup().await;

        Ok(output_path)
    }
}

/// Per-invocation staging directory inside `output_dir`.
///
/// Removed asynchronously on the normal path via [`Self::cleanup`], with a
/// `Drop` fallback so errors, timeouts, and dropped futures never leave
/// partial yt-dlp outputs behind.
struct StagingDir {
    path: PathBuf,
    cleaned: bool,
}

impl StagingDir {
    async fn create_in(parent: &Path, stem: &str) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        loop {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".karta-ytdlp-{stem}-{pid}-{seq}"));
            match tokio::fs::create_dir(&path).await {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        cleaned: false,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    async fn cleanup(mut self) {
        self.cleaned = true;
        let _ = tokio::fs::remove_dir_all(&self.path).await;
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if !self.cleaned && !remove_staging(&self.path) {
            // A dropped download kills yt-dlp without waiting for it, and the
            // ffmpeg it started lives on: either can add a file while the
            // directory is being removed. Retry off the async threads.
            let path = std::mem::take(&mut self.path);
            let _ = std::thread::Builder::new()
                .name("ytdlp-cleanup".to_string())
                .spawn(move || {
                    for _ in 0..CLEANUP_RETRIES {
                        std::thread::sleep(CLEANUP_RETRY_DELAY);
                        if remove_staging(&path) {
                            return;
                        }
                    }
                    tracing::warn!(path = %path.display(), "Failed to remove yt-dlp staging directory");
                });
        }
    }
}

const CLEANUP_RETRIES: u32 = 20;
const CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Remove a staging directory; `true` when it is gone.
fn remove_staging(path: &Path) -> bool {
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn generate_filename(url: &str, ext: &str) -> String {
    format!("{}.{}", cache_key(url), ext)
}

/// Marker yt-dlp prints after skipping an oversize download (suppressed by
/// `--quiet`): `[download] File is larger than max-filesize (N bytes > M bytes)`.
const MAX_FILESIZE_MARKER: &str = "File is larger than max-filesize";

/// Classify a successful yt-dlp exit that left no output file behind.
///
/// yt-dlp SKIPS media exceeding `--max-filesize` with exit code 0, so
/// `run_command` returns `Ok` and the only evidence is the missing file
/// (plus the stdout marker carrying the media size). Map that case to
/// the same size-limit error the stream downloader raises instead of a
/// misleading "output file not found".
fn missing_output_error(max_size: u64, stdout: &[u8], stderr: &[u8]) -> DownloadError {
    if max_size > 0 {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(stdout),
            String::from_utf8_lossy(stderr)
        );
        if let Some(size) = parse_skipped_size(&combined) {
            return DownloadError::FileTooLarge {
                size,
                limit: max_size,
            };
        }
        // Without the marker (no size to report), a clean exit producing
        // no file with a cap set still means yt-dlp refused the media.
        return DownloadError::Ytdlp(format!(
            "yt-dlp produced no output file: media exceeds the --max-filesize cap of {} bytes",
            max_size
        ));
    }
    DownloadError::Ytdlp("yt-dlp completed but output file not found".to_string())
}

/// Extract the actual media size from the max-filesize skip marker, if present.
fn parse_skipped_size(text: &str) -> Option<u64> {
    let rest = &text[text.find(MAX_FILESIZE_MARKER)? + MAX_FILESIZE_MARKER.len()..];
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::download::ytdlp::YtdlpConfig;

    /// Write an executable stand-in for yt-dlp that answers `--dump-json`
    /// with minimal metadata and, for downloads, behaves like yt-dlp skipping
    /// oversize media: exit 0, no output file, and the skip marker on stdout
    /// unless `--quiet` is passed.
    fn fake_ytdlp(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join("fake-yt-dlp");
        std::fs::write(
            &path,
            r#"#!/bin/sh
quiet=0
for arg in "$@"; do
    case "$arg" in
        --dump-json) echo '{"title":"t","duration":5}'; exit 0 ;;
        --quiet) quiet=1 ;;
    esac
done
case " $* " in
    *" --max-filesize "*)
        if [ "$quiet" = 0 ]; then
            printf '\r[download] File is larger than max-filesize (2000 bytes > 1000 bytes). Aborting.\n'
        fi ;;
esac
exit 0
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A process forked by a concurrent test while the script was open
        // for writing keeps it busy (ETXTBSY) until that child execs. Once
        // one exec succeeds no such descriptor remains.
        for _ in 0..1000 {
            match std::process::Command::new(&path).output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::yield_now();
                }
                result => {
                    result.unwrap();
                    break;
                }
            }
        }
        path
    }

    #[tokio::test]
    async fn oversize_download_reports_file_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let config = YtdlpConfig {
            ytdlp_path: fake_ytdlp(dir.path()).to_string_lossy().into_owned(),
            max_size: 1000,
            output_dir: dir.path().join("out"),
            ..YtdlpConfig::default()
        };
        let downloader = YtdlpDownloader::with_config(config);

        for kind in [DownloadKind::Video, DownloadKind::Audio] {
            let err = downloader
                .download_media("https://example.test/video", kind)
                .await
                .expect_err("oversize media must not download");
            assert!(
                matches!(
                    err,
                    DownloadError::FileTooLarge {
                        size: 2000,
                        limit: 1000
                    }
                ),
                "{kind:?}: expected FileTooLarge, got: {err:?}"
            );
        }
    }
}
