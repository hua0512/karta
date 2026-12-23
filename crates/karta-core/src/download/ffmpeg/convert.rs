use std::path::Path;

use crate::error::DownloadError;

use super::FFmpeg;

/// Number of *extra* BGM repetitions (`-stream_loop` value) needed so the
/// looped BGM covers the whole video. Zero when either duration is unknown
/// (`<= 0`) or the BGM is already at least as long as the video.
///
/// Example: 10 s video with a 3 s BGM -> `ceil(10 / 3) - 1 = 3` extra loops,
/// i.e. 4 plays (12 s), fully covering the video before `-shortest` clamps
/// the output back to 10 s.
fn bgm_loop_count(video_duration: f64, bgm_duration: f64) -> u32 {
    if video_duration <= 0.0 || bgm_duration <= 0.0 || video_duration <= bgm_duration {
        return 0;
    }
    ((video_duration / bgm_duration).ceil() as u32).saturating_sub(1)
}

/// Build the ffmpeg argument list for a BGM merge.
///
/// `loop_count` extra repetitions are applied to the BGM input via
/// `-stream_loop` (which must precede its `-i`). When the video has its own
/// audio the two tracks are blended with `amix` using `duration=longest` so
/// the mix is not cut to the shorter track; otherwise the BGM is mapped
/// directly as the sole audio track. `-shortest` clamps the output to the
/// video length in both cases.
fn bgm_merge_args(
    video: &str,
    audio: &str,
    output: &str,
    video_has_audio: bool,
    loop_count: u32,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["-y".into(), "-i".into(), video.into()];
    if loop_count > 0 {
        args.push("-stream_loop".into());
        args.push(loop_count.to_string());
    }
    args.push("-i".into());
    args.push(audio.into());
    if video_has_audio {
        args.extend([
            "-filter_complex".into(),
            "[0:a][1:a]amix=inputs=2:duration=longest:dropout_transition=3[aout]".into(),
            "-map".into(),
            "0:v".into(),
            "-map".into(),
            "[aout]".into(),
        ]);
    } else {
        args.extend(["-map".into(), "0:v".into(), "-map".into(), "1:a".into()]);
    }
    args.extend([
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "fast".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "192k".into(),
        "-shortest".into(),
        // Explicit container: the output may be a `.part` staging path,
        // so ffmpeg cannot infer the format from the extension.
        "-f".into(),
        "mp4".into(),
        output.into(),
    ]);
    args
}

impl FFmpeg {
    /// Merge video and audio streams into a single file.
    pub async fn merge_av(
        &self,
        video_path: &Path,
        audio_path: &Path,
        output_path: &Path,
    ) -> Result<(), DownloadError> {
        tracing::debug!(
            video = ?video_path,
            audio = ?audio_path,
            output = ?output_path,
            "FFmpeg merging A/V"
        );
        let video_path = video_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid video path".to_string()))?;
        let audio_path = audio_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid audio path".to_string()))?;
        let output_path = output_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid output path".to_string()))?;

        let output = self
            .exec([
                "-y",
                "-i",
                video_path,
                "-i",
                audio_path,
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-strict",
                "experimental",
                // Explicit container: the output may be a `.part` staging path,
                // so ffmpeg cannot infer the format from the extension.
                "-f",
                "mp4",
                output_path,
            ])
            .await?;

        Self::check(&output, "FFmpeg merge")
    }

    /// Merge a video with background music, mixing both audio tracks.
    ///
    /// Uses `amix` to overlay the BGM onto the video's existing audio. If the
    /// video has no audio stream, falls back to adding the BGM as the sole audio
    /// track. A BGM shorter than the video is looped (`-stream_loop`) to cover
    /// the full video length; `-shortest` then clamps the output back to the
    /// video, so a short BGM no longer truncates it (douyin live-photos).
    pub async fn merge_with_bgm(
        &self,
        video_path: &Path,
        audio_path: &Path,
        output_path: &Path,
    ) -> Result<(), DownloadError> {
        let video = video_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid video path".to_string()))?;
        let audio = audio_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid audio path".to_string()))?;
        let output = output_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid output path".to_string()))?;

        // Probe both inputs; on failure fall back to defaults that reproduce
        // the pre-probe behavior (no loop, amix first with direct-map retry).
        let video_duration = match self.duration_secs(video_path).await {
            Ok(duration) => duration,
            Err(e) => {
                tracing::warn!(error = %e, "ffprobe failed for video duration, skipping BGM loop");
                0.0
            }
        };
        let bgm_duration = match self.duration_secs(audio_path).await {
            Ok(duration) => duration,
            Err(e) => {
                tracing::warn!(error = %e, "ffprobe failed for BGM duration, skipping BGM loop");
                0.0
            }
        };
        let video_has_audio = match self.has_audio_stream(video_path).await {
            Ok(has_audio) => has_audio,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "ffprobe audio-stream check failed, assuming video has audio"
                );
                true
            }
        };
        let loop_count = bgm_loop_count(video_duration, bgm_duration);

        tracing::debug!(
            video = ?video_path,
            audio = ?audio_path,
            output = ?output_path,
            video_duration,
            bgm_duration,
            video_has_audio,
            loop_count,
            "FFmpeg merging video with BGM"
        );

        let result = self
            .exec(bgm_merge_args(
                video,
                audio,
                output,
                video_has_audio,
                loop_count,
            ))
            .await?;

        if result.status.success() {
            return Ok(());
        }
        if !video_has_audio {
            return Self::check(&result, "FFmpeg BGM merge");
        }

        // The probe can misreport an audio stream with no decodable frames;
        // retry with the BGM mapped as the sole audio track.
        let stderr = String::from_utf8_lossy(&result.stderr);
        tracing::debug!(
            stderr = %stderr,
            "amix failed, falling back to simple merge"
        );

        let result = self
            .exec(bgm_merge_args(video, audio, output, false, loop_count))
            .await?;

        Self::check(&result, "FFmpeg BGM merge")
    }

    /// Record the first `seconds` of a live stream into a playable file.
    ///
    /// A live URL never ends on its own, so `-t` is what bounds the transfer:
    /// without it ffmpeg would run until the global `FFMPEG_TIMEOUT`. Streams
    /// are copied, not re-encoded, so the clip stays cheap to produce.
    ///
    /// Fails when the configured proxy is one ffmpeg cannot use: connecting
    /// directly would expose the traffic the operator wanted proxied.
    pub async fn record_stream(
        &self,
        stream_url: &str,
        output_path: &Path,
        seconds: u64,
        headers: Option<&[(&str, &str)]>,
    ) -> Result<(), DownloadError> {
        if self
            .proxy
            .as_ref()
            .is_some_and(|proxy| !proxy.starts_with("http://"))
        {
            return Err(DownloadError::FFmpeg(
                "cannot record a stream: ffmpeg only supports http:// proxies".to_string(),
            ));
        }
        let output_path = output_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid output path".to_string()))?
            .to_string();

        let mut args = vec!["-y".to_string()];
        if let Some(headers) = headers {
            // ffmpeg keeps only the last `-headers`, so all lines go in one.
            args.push("-headers".to_string());
            args.push(
                headers
                    .iter()
                    .map(|(key, value)| format!("{key}: {value}\r\n"))
                    .collect(),
            );
        }

        args.extend([
            "-i".to_string(),
            stream_url.to_string(),
            "-t".to_string(),
            seconds.to_string(),
            "-c".to_string(),
            "copy".to_string(),
            // The output may be a `.part` staging path, so the container
            // cannot be inferred from the extension.
            "-f".to_string(),
            "mp4".to_string(),
            // FLV pulled from a live edge has no seekable index; without this
            // the moov atom cannot be written at the end of a copy remux.
            // Not `empty_moov`: it writes the header before the first packet,
            // too early to notice that the AAC of HLS segments needs
            // converting, and the remux then fails.
            "-movflags".to_string(),
            "frag_keyframe".to_string(),
            output_path,
        ]);

        let output = self.exec(&args).await?;
        Self::check(&output, "FFmpeg stream recording")
    }

    /// Re-encode video to H.264 for compatibility.
    pub async fn encode_to_h264(
        &self,
        input_path: &Path,
        output_path: &Path,
    ) -> Result<(), DownloadError> {
        let input_path = input_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid input path".to_string()))?;
        let output_path = output_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid output path".to_string()))?;

        let output = self
            .exec([
                "-y",
                "-i",
                input_path,
                "-c:v",
                "libx264",
                "-preset",
                "fast",
                "-crf",
                "23",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                output_path,
            ])
            .await?;

        Self::check(&output, "FFmpeg encode")
    }

    /// Extract audio from video.
    pub async fn extract_audio(
        &self,
        input_path: &Path,
        output_path: &Path,
    ) -> Result<(), DownloadError> {
        let input_path = input_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid input path".to_string()))?;
        let output_path = output_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid output path".to_string()))?;

        let output = self
            .exec([
                "-y",
                "-i",
                input_path,
                "-vn",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "192k",
                output_path,
            ])
            .await?;

        Self::check(&output, "FFmpeg audio extraction")
    }

    /// Extract a single JPEG frame from a video for use as a fallback cover.
    ///
    /// Seeks to 1 second first to avoid leading black fade-in frames, then
    /// falls back to the opening frame (`00:00:00`) for clips shorter than a
    /// second.
    pub async fn extract_video_cover(
        &self,
        input_path: &Path,
        output_path: &Path,
    ) -> Result<(), DownloadError> {
        let input_str = input_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid input path".to_string()))?;
        let output_str = output_path
            .to_str()
            .ok_or_else(|| DownloadError::FFmpeg("Invalid output path".to_string()))?;

        let mut last_output = None;
        for seek in ["00:00:01", "00:00:00"] {
            let output = self
                .exec([
                    "-y", "-ss", seek, "-i", input_str, "-vframes", "1", "-q:v", "2",
                    // Explicit format/codec + `-update 1` so staging `.part`
                    // paths and `%` characters in `data_path` work cleanly.
                    "-f", "image2", "-update", "1", "-c:v", "mjpeg", output_str,
                ])
                .await?;

            if output.status.success()
                && tokio::fs::metadata(output_path)
                    .await
                    .is_ok_and(|meta| meta.len() > 0)
            {
                return Ok(());
            }
            last_output = Some(output);
        }

        if let Some(output) = last_output {
            Self::check(&output, "FFmpeg cover extraction")?;
        }
        Err(DownloadError::FFmpeg(
            "FFmpeg cover extraction produced no frame".to_string(),
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use test_harness::tools::{FakeTool, OutputArg};

    use super::*;

    #[tokio::test]
    async fn recording_sends_every_header_in_one_argument() {
        let dir = tempfile::tempdir().unwrap();
        let tool = FakeTool::new()
            .writes(OutputArg::Last, "clip")
            .install(dir.path(), "ffmpeg");
        let output = dir.path().join("clip.mp4.part");
        let headers = [
            ("Referer", "https://live.example/"),
            ("User-Agent", "agent"),
        ];

        FFmpeg::new(Some(tool.path_string()))
            .record_stream("https://cdn.example/a.flv", &output, 7, Some(&headers))
            .await
            .unwrap();

        assert_eq!(std::fs::read(&output).unwrap(), b"clip");
        let args = &tool.invocations()[0];
        assert_eq!(
            args[..5],
            [
                "-y",
                "-headers",
                "Referer: https://live.example/\r\nUser-Agent: agent\r\n",
                "-i",
                "https://cdn.example/a.flv",
            ]
        );
        assert!(!args[5..].iter().any(|arg| arg == "-headers"), "{args:?}");
    }

    #[tokio::test]
    async fn recording_uses_the_proxy_or_fails() {
        let dir = tempfile::tempdir().unwrap();
        let tool = FakeTool::new()
            .writes(OutputArg::Last, "clip")
            .install(dir.path(), "ffmpeg");
        let output = dir.path().join("clip.mp4.part");
        let record = async |proxy: &str| {
            FFmpeg::new(Some(tool.path_string()))
                .with_proxy(Some(proxy.to_string()))
                .record_stream("https://cdn.example/a.flv", &output, 7, None)
                .await
        };

        let proxy = "http://user:secret@127.0.0.1:7890";
        record(proxy).await.unwrap();
        assert_eq!(tool.env("http_proxy").as_deref(), Some(proxy));
        assert!(!format!("{:?}", tool.invocations()).contains("secret"));

        let error = record("socks5://user:secret@127.0.0.1:1080")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("http:// proxies"), "{error}");
        assert!(!error.contains("secret"), "{error}");
        assert_eq!(tool.invocations().len(), 1);
    }
}
