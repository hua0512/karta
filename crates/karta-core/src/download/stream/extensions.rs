pub(super) fn image_extension_from_url(url: &str) -> &'static str {
    let Some(extension) = url_extension(url) else {
        return "jpg";
    };
    if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        "jpg"
    } else if extension.eq_ignore_ascii_case("png") {
        "png"
    } else if extension.eq_ignore_ascii_case("gif") {
        "gif"
    } else if extension.eq_ignore_ascii_case("webp") {
        "webp"
    } else {
        "jpg"
    }
}

/// `None` when the URL does not tell the type.
pub(super) fn audio_extension_from_url(url: &str) -> Option<&'static str> {
    let extension = url_extension(url)?;
    if extension.eq_ignore_ascii_case("mp3") {
        Some("mp3")
    } else if extension.eq_ignore_ascii_case("m4a") || extension.eq_ignore_ascii_case("m4s") {
        // DASH segments (.m4s) are MP4 files.
        Some("m4a")
    } else if extension.eq_ignore_ascii_case("aac") {
        Some("aac")
    } else if extension.eq_ignore_ascii_case("flac") {
        Some("flac")
    } else if extension.eq_ignore_ascii_case("wav") {
        Some("wav")
    } else {
        None
    }
}

/// Extension for audio that starts with `head`, for URLs that do not tell.
pub(super) fn audio_extension_from_content(head: &[u8]) -> &'static str {
    // MP4 files start with the size of their `ftyp` box.
    if head.get(4..8) == Some(b"ftyp") {
        "m4a"
    } else {
        "mp3"
    }
}

pub(super) fn video_extension_from_url(url: &str) -> &'static str {
    let Some(extension) = url_extension(url) else {
        return "mp4";
    };
    if extension.eq_ignore_ascii_case("mp4") {
        "mp4"
    } else if extension.eq_ignore_ascii_case("mov") {
        "mov"
    } else if extension.eq_ignore_ascii_case("webm") {
        "webm"
    } else if extension.eq_ignore_ascii_case("m4v") {
        "m4v"
    } else if extension.eq_ignore_ascii_case("mkv") {
        "mkv"
    } else if extension.eq_ignore_ascii_case("flv") {
        "flv"
    } else if extension.eq_ignore_ascii_case("ts") {
        "ts"
    } else {
        "mp4"
    }
}

fn url_extension(url: &str) -> Option<&str> {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let extension = path.rsplit('.').next()?;
    if extension.is_empty() || extension == path || extension.contains('/') {
        return None;
    }
    Some(extension)
}
