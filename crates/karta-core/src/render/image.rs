//! Advanced image card renderer
//!
//! This module provides a full-featured image renderer that creates
//! visually appealing cards for parsed social media content.

mod backdrop;
mod constants;
mod controls;
mod corners;
mod draw;
pub mod emoji;
mod fallback;
mod font;
mod metadata;
mod palette;
mod processing;
mod sections;
mod shadow;
mod text;
mod theme;
mod types;
mod utils;

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use image::{ImageFormat, RgbImage, RgbaImage};
use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::constants::Platform;
use crate::data::{Content, ParseResult};
use crate::deadline;
use crate::download::SharedDownloader;
use crate::error::RenderResult;
use crate::message::{MessageOutput, MessageSegment, RenderOutput};

use self::constants::*;
use self::draw::draw_sections;
use self::emoji::{EmojiConfig, EmojiSource};
use self::fallback::FallbackFonts;
use self::sections::{calculate_sections, calculate_total_height, limit_height};
use self::text::{EmojiImageMap, drawable_part};
use self::types::*;
use self::utils::*;

use super::hydrate::{HydrateFor, hydrate};
use super::media::card_media;
use super::{PendingMedia, RenderOptions, Rendered, Renderer, save_png_to_cache};

/// Global default resources (loaded once)
static RESOURCES: OnceLock<Arc<RenderResources>> = OnceLock::new();

/// Concurrent emoji CDN fetches per card render.
const EMOJI_FETCH_CONCURRENCY: usize = 4;

/// Cap on the total emoji prefetch time per card. A blackholed CDN (hangs
/// instead of refusing) must not gate the render: on expiry the card is drawn
/// with whatever fetched in time, text glyphs covering the rest.
const EMOJI_PREFETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Cards drawn at the same time in the whole process. A card whose request
/// timed out counts until it is finished, as nothing can stop its thread.
static CARD_SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, |count| count.get());
    Arc::new(Semaphore::new(cpus.min(4)))
});

/// Advanced image card renderer
pub struct ImageRenderer {
    data_path: PathBuf,
    options: RenderOptions,
    emoji_source: Arc<EmojiSource>,
    resources: Arc<RenderResources>,
}

impl ImageRenderer {
    /// Create a new image renderer.
    ///
    /// Emoji settings (enabled flag, style, and custom CDN URL) come from
    /// `options`; use [`Self::with_emoji_source`] for full control over the
    /// emoji source (e.g. a custom cache directory).
    pub fn new(data_path: PathBuf, options: RenderOptions) -> Self {
        let emoji_config = EmojiConfig {
            style: options.emoji_style.into(),
            custom_cdn_url: options.emoji_cdn_url.clone(),
            cache_dir: EmojiConfig::default_cache_dir(&data_path),
            enabled: options.emoji_enabled,
        };
        Self::with_emoji_source(data_path, options, EmojiSource::new(emoji_config))
    }

    /// Create a new image renderer that takes emoji images from `emoji_source`.
    pub fn with_emoji_source(
        data_path: PathBuf,
        options: RenderOptions,
        emoji_source: EmojiSource,
    ) -> Self {
        let default_resources =
            Arc::clone(RESOURCES.get_or_init(|| Arc::new(load_resources(&data_path))));
        let resources = options
            .custom_font
            .as_deref()
            .map(str::trim)
            .filter(|font| !font.is_empty())
            .and_then(|custom_font| {
                let default_font = default_resources.fonts.text.font.face().clone();
                let font = load_custom_font(&data_path, custom_font)?.with_fallback(
                    FallbackFonts::new(vec![default_font], FallbackFonts::default_dirs(&data_path)),
                );
                let fonts = FontSet::new(font);
                let repost_fonts = fonts.repost();
                Some(Arc::new(RenderResources {
                    fonts,
                    repost_fonts,
                    logos: Arc::clone(&default_resources.logos),
                }))
            })
            .unwrap_or(default_resources);
        Self {
            data_path,
            options,
            emoji_source: Arc::new(emoji_source),
            resources,
        }
    }

    /// Render a parse result to a PNG image
    async fn render_card(&self, result: &ParseResult) -> RenderResult<Vec<u8>> {
        self.render_card_with(result, |image| {
            let mut buffer = Cursor::new(Vec::new());
            // Cards are fully opaque: encode as RGB8 to skip compressing a constant alpha channel.
            into_opaque(image).write_to(&mut buffer, ImageFormat::Png)?;
            Ok(buffer.into_inner())
        })
        .await
    }

    /// Draw an already hydrated result into a pixel buffer, without PNG encoding.
    ///
    /// Media must have local paths. Emoji fetching follows the renderer options.
    pub async fn render_card_image(&self, result: &ParseResult) -> RenderResult<RgbaImage> {
        self.render_card_with(result, Ok).await
    }

    /// Resolve the media needed by the card using the normal downloader and cache.
    pub async fn prepare_card(
        &self,
        result: &ParseResult,
        downloader: &SharedDownloader,
    ) -> RenderResult<ParseResult> {
        let hydrated = hydrate(result.clone(), downloader, &self.options, HydrateFor::Card);
        Ok(hydrated.await.result)
    }

    async fn render_card_with<T, F>(&self, result: &ParseResult, finish: F) -> RenderResult<T>
    where
        T: Send + 'static,
        F: FnOnce(RgbaImage) -> RenderResult<T> + Send + 'static,
    {
        let resources = Arc::clone(&self.resources);

        // Fetch emoji images up front (network I/O) so the blocking draw
        // path below stays purely synchronous.
        let emoji_images = self.collect_emoji_images(result).await;

        // CPU-bound image creation + PNG encoding: keep it off the async executor.
        let result = result.clone();
        let header_style = self.options.image_header_style;
        let theme_mode = self.options.image_theme_mode;
        let slot = Arc::clone(&CARD_SLOTS).acquire_owned().await;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let img = create_card_image_sync(
                &result,
                &resources,
                true,
                &emoji_images,
                header_style,
                theme_mode,
            )?;

            finish(img)
        })
        .await
        .map_err(|e| crate::error::RenderError::Other(e.to_string()))?
    }

    /// Prefetch emoji images for every emoji appearing in card text.
    ///
    /// Any failed fetch simply leaves the emoji out of the map, degrading to
    /// the old text-glyph rendering for that emoji. The whole prefetch is
    /// bounded by [`EMOJI_PREFETCH_TIMEOUT`]; on expiry the partial map is
    /// returned so the card still renders.
    async fn collect_emoji_images(&self, result: &ParseResult) -> EmojiImageMap {
        if !self.emoji_source.is_enabled() {
            return EmojiImageMap::new();
        }

        // Without the `emoji` cargo feature `collect_unique_emojis` finds
        // nothing, so the pipeline short-circuits here.
        let emojis = collect_unique_emojis(result);
        if emojis.is_empty() {
            return EmojiImageMap::new();
        }

        // Completed fetches land in the map incrementally so a timeout still
        // keeps everything that resolved in time.
        let map = Mutex::new(EmojiImageMap::new());
        let prefetch = stream::iter(emojis.into_iter().map(|emoji| {
            let source = Arc::clone(&self.emoji_source);
            // A task of its own finishes after the card stopped waiting, so the
            // next card has the image or knows that the CDN is down.
            let fetch = tokio::spawn(async move {
                let image = source.get_emoji_image(&emoji).await;
                (emoji, image)
            });
            async move { fetch.await.unwrap_or_default() }
        }))
        .buffer_unordered(EMOJI_FETCH_CONCURRENCY)
        .for_each(|(emoji, image)| {
            if let Some(image) = image {
                map.lock().insert(emoji, image);
            }
            std::future::ready(())
        });

        // Drawing needs some of the request's time, too.
        let limit = deadline::remaining().map_or(EMOJI_PREFETCH_TIMEOUT, |left| {
            EMOJI_PREFETCH_TIMEOUT.min(left / 2)
        });
        if tokio::time::timeout(limit, prefetch).await.is_err() {
            tracing::warn!(
                "Emoji prefetch timed out after {limit:?}; \
                 rendering card with partial emoji set"
            );
        }
        map.into_inner()
    }
}

/// Collect every text the card will draw (see `sections.rs`): author name,
/// title, body text, extra info, graphics captions, and the repost's texts.
fn collect_card_texts(result: &ParseResult, texts: &mut Vec<String>) {
    if let Some(author) = &result.author {
        texts.push(author.name.clone());
    }
    if let Some(title) = &result.title {
        texts.push(title.clone());
    }
    if let Some(text) = &result.text {
        texts.push(text.clone());
    }
    for tag in &result.tags {
        texts.push(tag.clone());
    }
    for (key, value) in &result.extra {
        if super::extra::is_hidden_key(key)
            || (key == "stats" && metadata::parses_as_metrics(value))
        {
            continue;
        }
        texts.push(format!("{}: {}", key, value));
    }
    for content in &result.contents {
        if let Content::Graphics(graphics) = content {
            if let Some(description) = &graphics.description {
                texts.push(description.clone());
            }
            if let Some(alt_text) = &graphics.alt_text {
                texts.push(alt_text.clone());
            }
        }
    }
    if let Some(repost) = &result.repost {
        collect_card_texts(repost, texts);
    }
}

/// Deduplicated emojis across all card texts, in first-seen order.
fn collect_unique_emojis(result: &ParseResult) -> Vec<String> {
    let mut texts = Vec::new();
    collect_card_texts(result, &mut texts);

    let mut emojis: Vec<String> = Vec::new();
    for text in &texts {
        for found in emoji::find_emojis(drawable_part(text)) {
            if !emojis.contains(&found.emoji) {
                emojis.push(found.emoji);
            }
        }
    }
    emojis
}

fn create_card_image_sync(
    result: &ParseResult,
    resources: &RenderResources,
    is_main: bool,
    emoji_images: &EmojiImageMap,
    header_style: crate::config::ImageHeaderStyle,
    theme_mode: crate::config::ImageThemeMode,
) -> RenderResult<RgbaImage> {
    let card_width = CARD_WIDTH;
    let content_width = card_width - 2 * PADDING;

    // Calculate sections
    let stage_start = Instant::now();
    let mut sections = calculate_sections(result, content_width, resources, !is_main);

    // Calculate total height
    let brand_height = if is_main && result.author.is_none() {
        BRAND_HEADER_HEIGHT
    } else {
        0
    };
    let extra_height = brand_height + if is_main { SHADOW_BOTTOM_PADDING } else { 0 };
    limit_height(
        &mut sections,
        content_width,
        MAX_CARD_HEIGHT - extra_height,
        resources,
    );
    let card_height = calculate_total_height(&sections) + extra_height;
    let layout_time = stage_start.elapsed();

    // Create canvas
    let stage_start = Instant::now();
    let theme = palette::CardTheme::from_sections(result.platform, &sections, theme_mode);
    let palette_time = stage_start.elapsed();
    let bg_color = if is_main { theme.page } else { REPOST_BG_COLOR };
    let mut img = RgbaImage::from_pixel(card_width, card_height, bg_color);
    let stage_start = Instant::now();
    if is_main {
        theme::frame(
            &mut img,
            result.platform,
            &sections,
            resources,
            emoji_images,
            &theme,
            header_style.resolve(theme.seed),
        );
    }
    let frame_time = stage_start.elapsed();

    // Create render context
    let mut ctx = RenderContext::new(card_width, is_main);
    ctx.y_pos += brand_height;
    ctx.accent = theme.accent;
    ctx.is_dark = theme.is_dark;
    if theme.is_dark {
        ctx.extra_fill = backdrop::DARK_MUTED_TEXT;
    } else if header_style == crate::config::ImageHeaderStyle::BlurBackground {
        ctx.extra_fill = backdrop::MUTED_TEXT;
    }

    // Draw all sections
    let stage_start = Instant::now();
    draw_sections(&mut img, &sections, &mut ctx, resources, emoji_images);
    let draw_time = stage_start.elapsed();

    // The paper canvas is opaque. Floating-point compositing can round a few
    // fully composited alpha values down to 254; keep the finished card opaque.
    for pixel in img.pixels_mut() {
        pixel[3] = 255;
    }

    tracing::debug!(
        layout_us = layout_time.as_micros() as u64,
        palette_us = palette_time.as_micros() as u64,
        frame_us = frame_time.as_micros() as u64,
        draw_us = draw_time.as_micros() as u64,
        width = card_width,
        height = card_height,
        "Native card stages"
    );

    Ok(img)
}

/// Drop the alpha channel within the same buffer: a tall card takes up to 50 MB.
fn into_opaque(image: RgbaImage) -> RgbImage {
    let (width, height) = image.dimensions();
    let mut pixels = image.into_raw();
    let count = pixels.len() / 4;
    for index in 0..count {
        pixels.copy_within(index * 4..index * 4 + 3, index * 3);
    }
    pixels.truncate(count * 3);
    RgbImage::from_raw(width, height, pixels).expect("three bytes per pixel")
}

#[async_trait]
impl Renderer for ImageRenderer {
    async fn render(
        &self,
        result: &ParseResult,
        downloader: &SharedDownloader,
    ) -> RenderResult<Rendered> {
        let hydrated = hydrate(result.clone(), downloader, &self.options, HydrateFor::Card).await;
        let post = hydrated.result;

        let card = match self.render_card(&post).await {
            Ok(png) => save_png_to_cache(png, &self.data_path).await,
            Err(e) => Err(e),
        };
        let card = match card {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!("Failed to render card, falling back to text: {e}");
                let text_renderer = super::text::TextRenderer::new(self.options.clone());
                return text_renderer.render(&post, downloader).await;
            }
        };

        let mut ready: Vec<RenderOutput> =
            vec![MessageOutput::from_segment(MessageSegment::image_file(card)).into()];
        if let Some(url) = post.url.as_ref().filter(|_| self.options.append_url) {
            ready.push(MessageOutput::from_text(url).into());
        }
        let mut pending = PendingMedia::default();
        if self.options.download_media {
            let (media, rest) =
                card_media(&post, downloader, &self.options, hydrated.started_videos);
            ready.extend(media);
            pending = rest;
        }
        if self.options.use_base64 {
            super::encode_base64(&mut ready).await;
        }
        Ok(Rendered { ready, pending })
    }
}

/// Load all resources (fonts and logos)
fn load_resources(data_path: &Path) -> RenderResources {
    // Load font
    let font = load_font(data_path).with_fallback(FallbackFonts::new(
        Vec::new(),
        FallbackFonts::default_dirs(data_path),
    ));
    let fonts = FontSet::new(font);
    let repost_fonts = fonts.repost();

    // Load platform logos (pre-scaled to header bounds)
    let logos = load_logos(data_path);

    RenderResources {
        fonts,
        repost_fonts,
        logos: Arc::new(logos),
    }
}

/// Resolve and load a user-configured custom font path.
///
/// Absolute paths are tried directly; relative paths are searched under
/// `data_path`, `data_path/resources/fonts`, the current working directory,
/// and `resources/fonts`.
fn load_custom_font(data_path: &Path, configured: &str) -> Option<font::Font> {
    let path = Path::new(configured);
    let candidates: Vec<PathBuf> = if path.is_absolute() {
        vec![path.to_path_buf()]
    } else {
        vec![
            data_path.join(path),
            data_path.join("resources/fonts").join(path),
            path.to_path_buf(),
            PathBuf::from("resources/fonts").join(path),
        ]
    };

    for candidate in &candidates {
        if let Ok(font_data) = std::fs::read(candidate)
            && let Some(font) = font::Font::new(font_data)
        {
            tracing::info!("Loaded custom font from {:?}", candidate);
            return Some(font);
        }
    }

    tracing::warn!(
        custom_font = configured,
        "Failed to load custom font; falling back to default font"
    );
    None
}

/// Load the font: an override under `data_path` or the working directory,
/// falling back directly to the embedded copy.
fn load_font(data_path: &Path) -> font::Font {
    let candidates = [
        data_path
            .join("resources/fonts")
            .join(DEFAULT_FONT_FILENAME),
        PathBuf::from("resources/fonts").join(DEFAULT_FONT_FILENAME),
    ];
    load_first_font(&candidates)
}

/// The first candidate that reads and parses as a font, else the embedded
/// font.
fn load_first_font(candidates: &[PathBuf]) -> font::Font {
    for path in candidates {
        if let Ok(font_data) = std::fs::read(path)
            && let Some(font) = font::Font::new(font_data)
        {
            tracing::info!("Loaded font from {:?}", path);
            return font;
        }
    }

    tracing::info!("Using embedded font");
    font::Font::new(
        include_bytes!("../../../../resources/fonts/HYSongYunLangHeiW-1.ttf").as_slice(),
    )
    .expect("Failed to load embedded font")
}

/// Load platform logos from disk, falling back to embedded copies for bundled platforms.
fn load_logos(data_path: &Path) -> HashMap<Platform, RgbaImage> {
    let mut logos = HashMap::new();

    let logo_dirs = [
        data_path.join("resources/logos"),
        PathBuf::from("resources/logos"),
    ];

    for logo_dir in &logo_dirs {
        for &platform in Platform::ALL {
            if logos.contains_key(&platform) {
                continue;
            }
            let logo_path = logo_dir.join(format!("{}.png", platform.slug()));
            if let Some(img) = load_image(&logo_path) {
                logos.insert(platform, img);
            }
        }
    }

    let embedded: [(Platform, &[u8]); 10] = [
        (
            Platform::Bilibili,
            include_bytes!("../../../../resources/logos/bilibili.png"),
        ),
        (
            Platform::Douyin,
            include_bytes!("../../../../resources/logos/douyin.png"),
        ),
        (
            Platform::Instagram,
            include_bytes!("../../../../resources/logos/instagram.png"),
        ),
        (
            Platform::Kuaishou,
            include_bytes!("../../../../resources/logos/kuaishou.png"),
        ),
        (
            Platform::TikTok,
            include_bytes!("../../../../resources/logos/tiktok.png"),
        ),
        (
            Platform::Twitter,
            include_bytes!("../../../../resources/logos/twitter.png"),
        ),
        (
            Platform::Weibo,
            include_bytes!("../../../../resources/logos/weibo.png"),
        ),
        (
            Platform::Xiaoheihe,
            include_bytes!("../../../../resources/logos/xiaoheihe.png"),
        ),
        (
            Platform::Xiaohongshu,
            include_bytes!("../../../../resources/logos/xiaohongshu.png"),
        ),
        (
            Platform::YouTube,
            include_bytes!("../../../../resources/logos/youtube.png"),
        ),
    ];

    for (platform, bytes) in embedded {
        logos.entry(platform).or_insert_with(|| {
            image::load_from_memory(bytes)
                .expect("bundled platform logo must be a valid PNG")
                .into_rgba8()
        });
    }

    // Pre-scale oversized logos (e.g. high-res icons or disk overrides) once at startup so
    // per-card rendering avoids repeated large downscales and extra memory retention.
    for logo in logos.values_mut() {
        let scale =
            (116.0 / f64::from(logo.width().max(1))).min(30.0 / f64::from(logo.height().max(1)));
        if scale < 1.0 {
            let w = (f64::from(logo.width()) * scale).round().max(1.0) as u32;
            let h = (f64::from(logo.height()) * scale).round().max(1.0) as u32;
            *logo = processing::resize(logo, w, h, fast_image_resize::FilterType::Lanczos3);
        }
    }

    tracing::info!("Loaded {} platform logos", logos.len());
    logos
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMBEDDED_FONT: &[u8] =
        include_bytes!("../../../../resources/fonts/HYSongYunLangHeiW-1.ttf");

    #[test]
    fn load_custom_font_resolves_data_dir_and_absolute_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fonts_dir = dir.path().join("resources/fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        let rel_font = fonts_dir.join("custom.ttf");
        std::fs::write(&rel_font, EMBEDDED_FONT).unwrap();

        assert!(load_custom_font(dir.path(), "custom.ttf").is_some());
        assert!(load_custom_font(dir.path(), rel_font.to_str().unwrap()).is_some());

        let broken = dir.path().join("broken.ttf");
        std::fs::write(&broken, b"not a font").unwrap();
        assert!(load_custom_font(dir.path(), "broken.ttf").is_none());
        assert!(load_custom_font(dir.path(), "missing.ttf").is_none());
    }

    #[test]
    fn default_font_fills_in_for_a_custom_font() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin.ttf");
        std::fs::write(&path, fallback::tests::font_with(&[('A', '国')])).unwrap();
        let line = |custom_font: Option<&Path>, text: &str| {
            let options = RenderOptions {
                custom_font: custom_font.map(|path| path.to_string_lossy().into_owned()),
                ..Default::default()
            };
            let renderer = ImageRenderer::new(dir.path().to_path_buf(), options);
            let mut image = RgbaImage::new(200, 40);
            let ink = image::Rgba([0, 0, 0, 255]);
            let font = &renderer.resources.fonts.text.font;
            font.draw(&mut image, ink, 0, 0, 24.0, text);
            image
        };
        assert_eq!(line(Some(&path), "中A文"), line(None, "中国文"));
    }

    #[tokio::test]
    async fn abandoned_cards_count_until_they_are_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let options = RenderOptions {
            emoji_enabled: false,
            ..Default::default()
        };
        let renderer = ImageRenderer::new(dir.path().to_path_buf(), options);
        let post = ParseResult::new(Platform::Weibo).with_text("正文");

        // Take every slot with a card that nobody waits for any more.
        let cpus = std::thread::available_parallelism().map_or(1, |count| count.get());
        let mut unfinished = Vec::new();
        for _ in 0..cpus.min(4) {
            let (started, has_started) = tokio::sync::oneshot::channel();
            let (finish, may_finish) = std::sync::mpsc::channel::<()>();
            let card = renderer.render_card_with(&post, move |_| {
                started.send(()).unwrap();
                may_finish.recv().unwrap();
                Ok(())
            });
            tokio::select! {
                _ = card => unreachable!("the card waits for `finish`"),
                started = has_started => started.unwrap(),
            }
            unfinished.push(finish);
        }

        let mut next = std::pin::pin!(renderer.render_card(&post));
        let wait = Duration::from_millis(300);
        assert!(tokio::time::timeout(wait, &mut next).await.is_err());
        unfinished.pop().unwrap().send(()).unwrap();
        next.await.unwrap();
        for finish in unfinished {
            finish.send(()).unwrap();
        }
    }

    #[test]
    fn dropping_the_alpha_channel_keeps_the_colours() {
        let image = RgbaImage::from_fn(7, 5, |x, y| image::Rgba([x as u8, y as u8, 9, 255]));
        let expected = image::DynamicImage::from(image.clone()).into_rgb8();
        assert_eq!(into_opaque(image), expected);
    }
}
