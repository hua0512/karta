//! yt-dlp end to end against a fake `yt-dlp` script that answers
//! `--dump-json` and writes the `-o` target like the real tool.
#![cfg(all(feature = "ytdlp", unix))]

use std::path::{Path, PathBuf};

use karta_core::download::{YtdlpConfig, YtdlpDownloader};
use karta_core::error::DownloadError;
use test_harness::tools::{FakeTool, InstalledTool, OutputArg};
use test_harness::{WAIT, eventually};

/// Starts with `-`: only the `--` separator keeps it from being an option.
const URL: &str = "--exec=touch pwned";

fn fake_ytdlp(dir: &Path) -> InstalledTool {
    FakeTool::new()
        .stdout(r#"{"title":"t","duration":5}"#)
        .writes(OutputArg::After("-o"), "media")
        .install(dir, "yt-dlp")
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// Install `script` as an executable, for behaviour [`FakeTool`] cannot script.
fn install_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Wait out any transient ETXTBSY if a sibling test forked while the script
    // was open for writing.
    for _ in 0..1000 {
        match std::process::Command::new(path).arg("--dump-json").output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::yield_now();
            }
            result => {
                result.unwrap();
                break;
            }
        }
    }
}

fn value_after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

#[tokio::test]
async fn downloads_pass_the_config_and_keep_the_url_out_of_option_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let ytdlp = fake_ytdlp(dir.path());
    let cookies = dir.path().join("cookies.txt");
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: ytdlp.path_string(),
        cookies_file: Some(cookies.clone()),
        proxy: Some("http://127.0.0.1:8080".to_string()),
        max_size: 1000,
        output_dir: dir.path().join("out"),
        ..YtdlpConfig::default()
    });

    let audio = downloader.download_audio(URL).await.unwrap();
    let video = downloader.download_video(URL).await.unwrap();
    // Already downloaded: no further yt-dlp run.
    assert_eq!(downloader.download_audio(URL).await.unwrap(), audio);

    assert_eq!(audio.extension().unwrap(), "flac");
    assert_eq!(video.extension().unwrap(), "mp4");
    for path in [&audio, &video] {
        assert!(path.starts_with(dir.path().join("out")), "{path:?}");
        assert_eq!(std::fs::read(path).unwrap(), b"media");
    }

    let runs = ytdlp.invocations();
    // One metadata lookup (cached per URL), then one run per download.
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert!(runs[0].contains(&"--dump-json".to_string()));
    for argv in &runs {
        assert_eq!(&argv[argv.len() - 2..], ["--", URL], "{argv:?}");
        assert_eq!(value_after(argv, "--cookies"), cookies.to_str());
        assert_eq!(value_after(argv, "--proxy"), Some("http://127.0.0.1:8080"));
    }
    for argv in &runs[1..] {
        assert_eq!(value_after(argv, "--max-filesize"), Some("1000"));
    }
    assert_eq!(value_after(&runs[1], "--audio-format"), Some("flac"));
    assert_eq!(value_after(&runs[2], "--merge-output-format"), Some("mp4"));
    // yt-dlp filters streams before merging, so each gets a share of the cap.
    // Streams that are known to fit come before those of unknown size.
    assert_eq!(
        value_after(&runs[2], "-f"),
        Some(
            "bv*[filesize<=800]+ba[filesize<=200]/b[filesize<=1000]\
             /bv*[filesize_approx<=800]+ba[filesize_approx<=200]/b[filesize_approx<=1000]\
             /bv*[filesize<=?800][filesize_approx<=?800]\
             +ba[filesize<=?200][filesize_approx<=?200]\
             /b[filesize<=?1000][filesize_approx<=?1000]\
             /wv*+wa/w"
        )
    );
}

#[tokio::test]
async fn unlimited_size_sends_no_filesize_cap() {
    let dir = tempfile::tempdir().unwrap();
    let ytdlp = fake_ytdlp(dir.path());
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: ytdlp.path_string(),
        max_size: 0,
        output_dir: dir.path().join("out"),
        ..YtdlpConfig::default()
    });

    downloader.download_video(URL).await.unwrap();

    let runs = ytdlp.invocations();
    assert_eq!(runs.len(), 2);
    assert!(
        !runs[1].contains(&"--max-filesize".to_string()),
        "{:?}",
        runs[1]
    );
    assert_eq!(value_after(&runs[1], "-f"), Some("bv*+ba/b"));
}

#[tokio::test]
async fn a_merged_video_over_the_cap_is_rejected_with_its_real_size() {
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("out");
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: fake_ytdlp(dir.path()).path_string(),
        max_size: 4,
        output_dir: out_dir.clone(),
        ..YtdlpConfig::default()
    });

    let error = downloader.download_video(URL).await.unwrap_err();

    assert!(
        matches!(error, DownloadError::FileTooLarge { size: 5, limit: 4 }),
        "{error:?}"
    );
    assert_eq!(entries(&out_dir), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn live_streams_are_refused_before_any_download() {
    for info in [
        r#"{"title":"t","is_live":true}"#,
        r#"{"title":"t","live_status":"is_live"}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ytdlp = FakeTool::new()
            .stdout(info)
            .writes(OutputArg::After("-o"), "media")
            .install(dir.path(), "yt-dlp");
        let downloader = YtdlpDownloader::with_config(YtdlpConfig {
            ytdlp_path: ytdlp.path_string(),
            output_dir: dir.path().join("out"),
            ..YtdlpConfig::default()
        });

        let error = downloader.download_video(URL).await.unwrap_err();

        assert!(error.to_string().contains("live"), "{info}: {error}");
        assert_eq!(ytdlp.invocations().len(), 1, "{info}: metadata only");
    }
}

#[tokio::test]
async fn availability_is_probed_until_ytdlp_answers_and_then_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: dir.path().join("yt-dlp").to_string_lossy().into_owned(),
        output_dir: dir.path().join("out"),
        ..YtdlpConfig::default()
    });
    assert!(!downloader.is_available().await);

    // Installing yt-dlp needs no restart.
    let ytdlp = fake_ytdlp(dir.path());
    assert!(downloader.is_available().await);
    assert!(downloader.is_available().await);
    assert_eq!(ytdlp.invocations().len(), 1);
}

#[tokio::test]
async fn dropping_a_download_kills_ytdlp_and_removes_its_staging_dir() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("hanging-yt-dlp");
    let pid_file = dir.path().join("pid");
    let stop = dir.path().join("stop");
    // The background loop stands in for the ffmpeg yt-dlp starts: it outlives
    // its parent and keeps creating files in the staging directory.
    install_script(
        &script,
        &format!(
            r#"#!/bin/sh
prev=""
for arg in "$@"; do
    if [ "$arg" = "--dump-json" ]; then
        echo '{{"title":"t","duration":5}}'
        exit 0
    fi
    if [ "$prev" = "-o" ]; then
        out="$arg"
    fi
    prev="$arg"
done
staging=$(dirname "$out")
(
    i=0
    while [ ! -e "{stop}" ]; do
        : > "$staging/$((i % 50))" || exit
        i=$((i + 1))
    done
) 2>/dev/null &
echo $$ > "{pid}.tmp"
mv "{pid}.tmp" "{pid}"
exec sleep 60
"#,
            stop = stop.display(),
            pid = pid_file.display(),
        ),
    );
    let out_dir = dir.path().join("out");
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: script.to_string_lossy().into_owned(),
        output_dir: out_dir.clone(),
        ..YtdlpConfig::default()
    });

    tokio::select! {
        result = downloader.download_video(URL) => panic!("must hang: {result:?}"),
        () = eventually(WAIT, async || pid_file.exists()) => {}
    }

    let pid = std::fs::read_to_string(&pid_file).unwrap();
    eventually(WAIT, async || {
        !std::process::Command::new("sh")
            .args(["-c", "kill -0 \"$1\" 2>/dev/null", "sh", pid.trim()])
            .status()
            .unwrap()
            .success()
    })
    .await;
    std::fs::write(&stop, "").unwrap();
    eventually(WAIT, async || entries(&out_dir).is_empty()).await;
}

#[tokio::test]
async fn concurrent_downloads_for_the_same_url_coalesce_to_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let ytdlp = fake_ytdlp(dir.path());
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: ytdlp.path_string(),
        output_dir: dir.path().join("out"),
        ..YtdlpConfig::default()
    });

    let (first, second, third) = tokio::join!(
        downloader.download_video(URL),
        downloader.download_video(URL),
        downloader.download_video(URL),
    );
    let first = first.unwrap();
    assert_eq!(first, second.unwrap());
    assert_eq!(first, third.unwrap());
    assert_eq!(std::fs::read(&first).unwrap(), b"media");

    // One `--dump-json` plus one download invocation shared by all callers.
    let runs = ytdlp.invocations();
    assert_eq!(runs.len(), 2, "{runs:?}");
}

#[tokio::test]
async fn failed_download_does_not_poison_output_path_or_leave_staging_dir() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("flaky-yt-dlp");
    let marker = dir.path().join("failed-once");
    install_script(
        &script,
        &format!(
            r#"#!/bin/sh
out=""
ext="flac"
prev=""
for arg in "$@"; do
    if [ "$arg" = "--dump-json" ]; then
        echo '{{"title":"t","duration":5}}'
        exit 0
    fi
    if [ "$prev" = "-o" ]; then
        out="$arg"
    fi
    prev="$arg"
done
target=$(printf '%s' "$out" | sed "s/%(ext)s/$ext/g")
if [ ! -f "{marker}" ]; then
    touch "{marker}"
    printf 'partial' > "$target"
    echo "simulated failure" >&2
    exit 1
fi
printf 'complete' > "$target"
exit 0
"#,
            marker = marker.display()
        ),
    );

    let out_dir = dir.path().join("out");
    let downloader = YtdlpDownloader::with_config(YtdlpConfig {
        ytdlp_path: script.to_string_lossy().into_owned(),
        output_dir: out_dir.clone(),
        ..YtdlpConfig::default()
    });

    // First attempt writes partial data into staging and fails.
    downloader
        .download_audio(URL)
        .await
        .expect_err("first run must fail");
    let leftovers = entries(&out_dir);
    assert!(
        leftovers.is_empty(),
        "failed run must leave neither output nor staging dir: {leftovers:?}"
    );

    // Retry must succeed cleanly without seeing the partial write.
    let audio = downloader.download_audio(URL).await.unwrap();
    assert_eq!(std::fs::read(&audio).unwrap(), b"complete");
    assert_eq!(entries(&out_dir), vec![audio]);
}
