//! Owned font data and CPU text rasterization using Swash/Fontations.

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;

use image::{Pixel, Rgba, RgbaImage};
use smallvec::SmallVec;
use swash::scale::{Render, ScaleContext, Source};
use swash::shape::cluster::Glyph;
use swash::shape::{Direction, ShapeContext};
use swash::text::cluster::{CharCluster, Parser, Status, Token};
use swash::text::{BidiClass, Codepoint, Script};
use swash::zeno::{Format, Vector};
use swash::{CacheKey, FontRef};

use super::fallback::FallbackFonts;

thread_local! {
    // Reuse font caches and scratch buffers across lines without serializing
    // independent cards rendered on different blocking-pool threads.
    static CONTEXTS: RefCell<(ShapeContext, ScaleContext)> =
        RefCell::new((ShapeContext::new(), ScaleContext::new()));
}

/// One font face held in memory.
#[derive(Clone)]
pub struct Face {
    data: Arc<[u8]>,
    offset: u32,
    key: CacheKey,
}

impl Face {
    pub fn new(data: impl Into<Arc<[u8]>>) -> Option<Self> {
        let data = data.into();
        let font = FontRef::from_index(&data, 0)?;
        let metrics = font.metrics(&[]);
        if metrics.units_per_em == 0 || metrics.ascent + metrics.descent <= 0.0 {
            return None;
        }
        let (offset, key) = (font.offset, font.key);
        Some(Self { data, offset, key })
    }

    fn as_ref(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }

    /// Bytes of font data held in memory.
    pub fn size(&self) -> usize {
        self.data.len()
    }

    // Card sizes historically describe ascent + descent, whereas Swash takes
    // pixels per em. Convert so existing card dimensions and wrapping stay stable.
    fn pixels_per_em(&self, size: f32) -> f32 {
        let metrics = self.as_ref().metrics(&[]);
        size * f32::from(metrics.units_per_em) / (metrics.ascent + metrics.descent)
    }

    fn has(&self, c: char) -> bool {
        self.as_ref().charmap().map(c) != 0
    }

    /// Whether the face has a glyph for `c` that leaves a mark on the card.
    pub fn draws(&self, c: char) -> bool {
        let font = self.as_ref();
        let glyph = font.charmap().map(c);
        glyph != 0
            && CONTEXTS.with_borrow_mut(|(_, scales)| {
                scales
                    .builder(font)
                    .build()
                    .scale_outline(glyph)
                    // Glyphs without a contour still count as one layer.
                    .is_some_and(|outline| !outline.points().is_empty())
            })
    }

    /// Draw text in one script and direction with the baseline at `y`.
    /// Returns the advance.
    fn draw_run(&self, canvas: &mut Canvas<'_>, x: f32, y: f32, ppem: f32, run: &Run<'_>) -> f32 {
        let font = self.as_ref();
        CONTEXTS.with_borrow_mut(|(shapes, scales)| {
            let mut shaper = shapes
                .builder(font)
                .script(run.script)
                .direction(if run.is_rtl() {
                    Direction::RightToLeft
                } else {
                    Direction::LeftToRight
                })
                .size(ppem)
                // Wrapping measures individual characters, so do not combine
                // them into optional ligatures when drawing a line.
                .features([("liga", 0), ("clig", 0)])
                .build();
            let charmap = font.charmap();
            run.for_each_cluster(|cluster| {
                cluster.map(|c| charmap.map(c));
                shaper.add_cluster(cluster);
            });
            let mut clusters: Vec<SmallVec<[Glyph; 2]>> = Vec::new();
            shaper.shape_with(|cluster| clusters.push(cluster.glyphs.iter().copied().collect()));
            // Clusters come in reading order, their glyphs in drawing order.
            if run.is_rtl() {
                clusters.reverse();
            }

            let mut scaler = scales.builder(font).size(ppem).hint(false).build();
            let mut pen_x = x;
            // Marks the font lacks come as glyph 0 on a base it has.
            for glyph in clusters.iter().flatten().filter(|glyph| glyph.id != 0) {
                let gx = pen_x + glyph.x;
                let gy = y - glyph.y;
                let mut render = Render::new(&[Source::Outline]);
                render
                    .format(Format::Alpha)
                    .offset(Vector::new(gx - gx.floor(), gy.floor() - gy));
                if let Some(bitmap) = render.render(&mut scaler, glyph.id)
                    && bitmap.placement.width > 0
                {
                    canvas.blend_glyph(
                        &bitmap.data,
                        bitmap.placement.width as usize,
                        bitmap.placement.height as usize,
                        gx.floor() as i32 + bitmap.placement.left,
                        gy.floor() as i32 - bitmap.placement.top,
                    );
                }
                pen_x += glyph.advance;
            }
            pen_x - x
        })
    }
}

/// The font of a card, with others to fill in for glyphs it lacks.
#[derive(Clone)]
pub struct Font {
    face: Face,
    fallback: Arc<FallbackFonts>,
}

impl Font {
    pub fn new(data: impl Into<Arc<[u8]>>) -> Option<Self> {
        Some(Self {
            face: Face::new(data)?,
            fallback: Arc::default(),
        })
    }

    pub fn with_fallback(mut self, fallback: FallbackFonts) -> Self {
        self.fallback = Arc::new(fallback);
        self
    }

    /// The font itself, without its fallbacks.
    pub fn face(&self) -> &Face {
        &self.face
    }

    pub fn advance(&self, c: char, size: f32) -> f32 {
        let ppem = self.face.pixels_per_em(size);
        let advance = |face: &Face| {
            let font = face.as_ref();
            font.glyph_metrics(&[])
                .scale(ppem)
                .advance_width(font.charmap().map(c))
        };
        if self.face.has(c) {
            advance(&self.face)
        } else {
            self.find_fallback(c)
                .map_or_else(|| missing_advance(c, ppem), |face| advance(&face))
        }
    }

    fn find_fallback(&self, c: char) -> Option<Face> {
        // A space needs no glyph.
        (!c.is_whitespace())
            .then(|| self.fallback.find(c))
            .flatten()
    }

    #[cfg(test)]
    pub fn draw(
        &self,
        image: &mut RgbaImage,
        color: Rgba<u8>,
        x: i32,
        y: i32,
        size: f32,
        text: &str,
    ) {
        self.draw_weighted(image, color, x, y, size, 0.0, text);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_weighted(
        &self,
        image: &mut RgbaImage,
        color: Rgba<u8>,
        x: i32,
        y: i32,
        size: f32,
        embolden: f32,
        text: &str,
    ) -> i32 {
        // Fallback fonts share the scale and baseline of the card font.
        let ppem = self.face.pixels_per_em(size);
        let baseline = self.face.as_ref().metrics(&[]).scale(ppem).ascent;
        let mut canvas = Canvas {
            image,
            color,
            x,
            y,
            embolden,
        };
        let mut pen_x = 0.0;
        for run in self.runs(text) {
            pen_x += match &run.face {
                Some(face) => face.draw_run(&mut canvas, pen_x, baseline, ppem, &run),
                None => {
                    let c = run.text.chars().next().unwrap_or(' ');
                    let advance = missing_advance(c, ppem);
                    if !c.is_whitespace() {
                        canvas.draw_missing(pen_x, baseline, advance, ppem);
                    }
                    advance
                }
            };
        }
        pen_x.round() as i32
    }

    /// Split a line into pieces that one font can shape, from left to right.
    fn runs<'a>(&self, text: &'a str) -> Vec<Run<'a>> {
        let charmap = self.face.as_ref().charmap();
        if text
            .chars()
            .all(|c| charmap.map(c) != 0 && !needs_own_script(c.script()))
        {
            return vec![Run {
                text,
                start: 0,
                face: Some(self.face.clone()),
                script: Script::Latin,
                level: 0,
            }];
        }

        let mut runs: Vec<Run<'a>> = Vec::new();
        for (script, level, range) in script_spans(text) {
            let span = Run {
                text: &text[range.clone()],
                start: range.start,
                face: None,
                script,
                level,
            };
            let first = runs.len();
            span.for_each_cluster(|cluster| {
                let range = cluster.range().to_range();
                let (start, end) = (span.start + range.start, span.start + range.end);
                let face = self.face_for_cluster(cluster);
                match runs[first..].last_mut() {
                    Some(run)
                        if run.face.is_some()
                            && run.face.as_ref().map(|face| face.key)
                                == face.as_ref().map(|face| face.key) =>
                    {
                        run.text = &text[run.start..end];
                    }
                    _ => runs.push(Run {
                        text: &text[start..end],
                        start,
                        face,
                        script,
                        level,
                    }),
                }
            });
        }
        // Right-to-left stretches run backwards, numbers inside them forwards.
        for level in [2, 1] {
            for stretch in runs.chunk_by_mut(|a, b| a.level >= level && b.level >= level) {
                if stretch[0].level >= level {
                    stretch.reverse();
                }
            }
        }
        runs
    }

    /// The first font with all glyphs of a cluster, else the one that has its
    /// base character.
    fn face_for_cluster(&self, cluster: &mut CharCluster) -> Option<Face> {
        let mut complete = |face: &Face| {
            let charmap = face.as_ref().charmap();
            cluster.map(|c| charmap.map(c)) == Status::Complete
        };
        if complete(&self.face) {
            return Some(self.face.clone());
        }
        let chars: SmallVec<[char; 4]> = cluster.chars().iter().map(|c| c.ch).collect();
        let mut found: SmallVec<[Face; 2]> = SmallVec::new();
        for &c in chars.iter().filter(|&&c| !self.face.has(c)) {
            if let Some(face) = self.find_fallback(c) {
                let charmap = face.as_ref().charmap();
                if cluster.map(|c| charmap.map(c)) == Status::Complete {
                    return Some(face.clone());
                }
                found.push(face);
            }
        }
        let base = *chars.first()?;
        std::iter::once(self.face.clone())
            .chain(found)
            .find(|face| face.has(base))
    }
}

/// Part of a line that is shaped in one go.
struct Run<'a> {
    text: &'a str,
    /// Byte offset of `text` in the line.
    start: usize,
    /// `None` if no font has the glyph; the run is a single cluster then.
    face: Option<Face>,
    script: Script,
    /// Bidirectional level: 0 left to right, 1 right to left, 2 a number
    /// within right-to-left text.
    level: u8,
}

impl Run<'_> {
    fn is_rtl(&self) -> bool {
        self.level == 1
    }

    fn for_each_cluster(&self, mut visit: impl FnMut(&mut CharCluster)) {
        let mut parser = Parser::new(
            self.script,
            self.text.char_indices().map(|(offset, c)| {
                // Brackets face the other way in right-to-left text.
                let ch = self.is_rtl().then(|| c.mirror()).flatten().unwrap_or(c);
                Token {
                    ch,
                    offset: offset as u32,
                    len: c.len_utf8() as u8,
                    info: ch.properties().into(),
                    data: 0,
                }
            }),
        );
        let mut cluster = CharCluster::new();
        while parser.next(&mut cluster) {
            visit(&mut cluster);
        }
    }
}

/// Whether a script has shaping rules of its own. The others look the same
/// when shaped as Latin, which keeps mixed text in one run.
fn needs_own_script(script: Script) -> bool {
    !matches!(
        script,
        Script::Common
            | Script::Inherited
            | Script::Unknown
            | Script::Latin
            | Script::Cyrillic
            | Script::Greek
            | Script::Han
            | Script::Hiragana
            | Script::Katakana
            | Script::Bopomofo
            | Script::Hangul
    )
}

/// Split a line by script and direction, in reading order.
///
/// Levels follow the Unicode bidirectional algorithm for left-to-right
/// paragraphs, reduced to letters, numbers and what is between them.
fn script_spans(text: &str) -> Vec<(Script, u8, Range<usize>)> {
    /// Spaces and punctuation after right-to-left text belong to it only if
    /// more of it follows.
    const UNDECIDED: u8 = u8::MAX;
    fn decide(spans: &mut [(Script, u8, Range<usize>)], level: u8) {
        for span in spans.iter_mut().rev() {
            if span.1 != UNDECIDED {
                break;
            }
            span.1 = level;
        }
    }

    let mut spans: Vec<(Script, u8, Range<usize>)> = Vec::new();
    let mut script = Script::Latin;
    let mut in_rtl = false;
    let mut chars = text.char_indices().peekable();
    while let Some((offset, c)) = chars.next() {
        script = match c.script() {
            Script::Common | Script::Inherited | Script::Unknown => script,
            own if needs_own_script(own) => own,
            _ => Script::Latin,
        };
        let previous = spans.last().map_or(0, |span| span.1);
        let level = match c.bidi_class() {
            BidiClass::NSM => previous,
            BidiClass::R | BidiClass::AL => 1,
            BidiClass::L => 0,
            _ if !in_rtl => 0,
            BidiClass::EN | BidiClass::AN => 2,
            // The point in 3.14
            BidiClass::CS | BidiClass::ES
                if previous == 2
                    && chars.peek().is_some_and(|(_, next)| {
                        matches!(next.bidi_class(), BidiClass::EN | BidiClass::AN)
                    }) =>
            {
                2
            }
            _ => UNDECIDED,
        };
        if level != UNDECIDED {
            in_rtl = level > 0;
            decide(&mut spans, level.min(1));
        }
        let end = offset + c.len_utf8();
        match spans.last_mut() {
            Some(span) if span.0 == script && span.1 == level => span.2.end = end,
            _ => spans.push((script, level, offset..end)),
        }
    }
    decide(&mut spans, 0);
    spans
}

/// Width of a character no font has: that of the box drawn in its place.
fn missing_advance(c: char, ppem: f32) -> f32 {
    let is_wide = matches!(
        u32::from(c),
        0x1100..=0x115F
            // Symbols that are mostly used as emoji
            | 0x2600..=0x27BF
            | 0x2B1B..=0x2B55
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F000..=0x1FAFF
            | 0x20000..=0x3FFFD
    );
    if is_wide { ppem } else { ppem * 0.6 }
}

/// Where and how a line of text is painted.
struct Canvas<'a> {
    image: &'a mut RgbaImage,
    color: Rgba<u8>,
    /// Position of the line. Glyph positions are relative to it.
    x: i32,
    y: i32,
    embolden: f32,
}

impl Canvas<'_> {
    /// Draw a hollow box in place of a missing glyph.
    fn draw_missing(&mut self, x: f32, baseline: f32, advance: f32, ppem: f32) {
        let stroke = (ppem / 16.0).round().max(1.0) as usize;
        let width = ((advance - ppem * 0.16).round() as usize).max(2 * stroke + 1);
        let height = ((ppem * 0.78).round() as usize).max(2 * stroke + 1);
        let coverage: Vec<u8> = (0..width * height)
            .map(|index| {
                let (column, row) = (index % width, index / width);
                let is_edge = column < stroke
                    || row < stroke
                    || column >= width - stroke
                    || row >= height - stroke;
                // Lighter than text, to not outshine it.
                if is_edge { 150 } else { 0 }
            })
            .collect();
        let left = (x + ppem * 0.08).round() as i32;
        let top = (baseline + ppem * 0.06).round() as i32 - height as i32;
        self.blend_glyph(&coverage, width, height, left, top);
    }

    /// Blend a coverage mask of `bw` by `bh` pixels into the image.
    fn blend_glyph(&mut self, data: &[u8], bw: usize, bh: usize, left: i32, top: i32) {
        let (color, embolden) = (self.color, self.embolden);
        let (left, top) = (self.x + left, self.y + top);
        let image = &mut *self.image;
        if embolden <= 0.0 {
            for (row, pixels) in data.chunks(bw).enumerate() {
                let py = top + row as i32;
                if py < 0 || py >= image.height() as i32 {
                    continue;
                }
                for (column, &coverage) in pixels.iter().enumerate() {
                    if coverage == 0 {
                        continue;
                    }
                    let px = left + column as i32;
                    if px >= 0 && px < image.width() as i32 {
                        let mut ink = color;
                        ink[3] = (u16::from(color[3]) * u16::from(coverage) / 255) as u8;
                        image.get_pixel_mut(px as u32, py as u32).blend(&ink);
                    }
                }
            }
        } else {
            // Subpixel coverage emboldening avoids contour-winding erosion on CJK
            // glyphs while adding uniform stem weight at negligible CPU cost.
            let sx = (embolden.clamp(0.0, 1.0) * 255.0).round() as u32;
            let sy = ((embolden * 0.35).clamp(0.0, 0.5) * 255.0).round() as u32;
            for row in 0..=bh {
                let py = top + row as i32;
                if py < 0 || py >= image.height() as i32 {
                    continue;
                }
                let cur_row = if row < bh {
                    &data[row * bw..(row + 1) * bw]
                } else {
                    &[]
                };
                let prev_row = if row > 0 {
                    &data[(row - 1) * bw..row * bw]
                } else {
                    &[]
                };
                let mut prev_h = 0u32;
                for column in 0..=bw {
                    let c = if column < cur_row.len() {
                        u32::from(cur_row[column])
                    } else {
                        0
                    };
                    // Porter-Duff `over` with horizontally shifted glyph
                    let h_shifted = prev_h * sx / 255;
                    let mut cov = c + (255 - c) * h_shifted / 255;
                    if sy > 0 && column < prev_row.len() {
                        let v_shifted = u32::from(prev_row[column]) * sy / 255;
                        cov = cov + (255 - cov) * v_shifted / 255;
                    }
                    prev_h = c;
                    if cov == 0 {
                        continue;
                    }
                    let px = left + column as i32;
                    if px >= 0 && px < image.width() as i32 {
                        let mut ink = color;
                        ink[3] = (u32::from(color[3]) * cov / 255) as u8;
                        image.get_pixel_mut(px as u32, py as u32).blend(&ink);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fallback::tests::{collection_of, font_with};
    use super::*;

    const FONT_DATA: &[u8] =
        include_bytes!("../../../../../resources/fonts/HYSongYunLangHeiW-1.ttf");

    #[test]
    fn clips_glyphs_and_blends_text_alpha() {
        let font = Font::new(FONT_DATA).unwrap();
        let ink = Rgba([40, 60, 90, 128]);
        let mut full = RgbaImage::new(200, 80);
        font.draw(&mut full, ink, 20, 20, 24.0, "中文 Agj");
        assert!(full.pixels().any(|p| p[3] > 0));
        assert!(full.pixels().all(|p| p[3] <= 128));

        let mut clipped = RgbaImage::new(40, 20);
        font.draw(&mut clipped, ink, -10, -5, 24.0, "中文 Agj");
        assert_eq!(
            clipped,
            image::imageops::crop_imm(&full, 30, 25, 40, 20).to_image()
        );

        let mut regular = RgbaImage::new(120, 60);
        let mut bold = RgbaImage::new(120, 60);
        font.draw(&mut regular, Rgba([20, 20, 20, 255]), 10, 10, 34.0, "摄影");
        font.draw_weighted(
            &mut bold,
            Rgba([20, 20, 20, 255]),
            10,
            10,
            34.0,
            0.85,
            "摄影",
        );
        let regular_alpha: u64 = regular.pixels().map(|p| u64::from(p[3])).sum();
        let bold_alpha: u64 = bold.pixels().map(|p| u64::from(p[3])).sum();
        assert!(
            bold_alpha > regular_alpha,
            "weighted text must increase ink coverage without eroding CJK glyphs"
        );
    }

    #[test]
    fn loads_font_collections_and_rejects_invalid_data() {
        assert!(Font::new(b"not a font".as_slice()).is_none());
        // The Windows and macOS fallback fonts are collections.
        let collection = collection_of(FONT_DATA);
        let font = Font::new(collection).unwrap();
        assert!((font.advance('W', 24.0) - 18.95152).abs() < 0.0001);
        let mut image = RgbaImage::new(40, 40);
        font.draw(&mut image, Rgba([0, 0, 0, 255]), 0, 0, 24.0, "中");
        assert!(image.pixels().any(|p| p[3] > 0));
    }

    /// Draw a line, and check that it is as wide as wrapping assumes.
    fn line(font: &Font, text: &str) -> RgbaImage {
        let mut image = RgbaImage::new(400, 50);
        let ink = Rgba([0, 0, 0, 255]);
        let drawn = font.draw_weighted(&mut image, ink, 5, 5, 24.0, 0.0, text);
        let measured: f32 = text.chars().map(|c| font.advance(c, 24.0)).sum();
        assert!((drawn as f32 - measured).abs() <= 1.0, "{text}: {drawn} px");
        image
    }

    #[test]
    fn missing_glyphs_come_from_other_fonts_or_leave_a_box() {
        let other = Face::new(font_with(&[('한', '中'), ('א', '一'), ('ב', '二')])).unwrap();
        let fallback = FallbackFonts::new(vec![other], Vec::new());
        let font = Font::new(FONT_DATA).unwrap().with_fallback(fallback);
        assert_eq!(line(&font, "中文한a"), line(&font, "中文中a"));
        // Right-to-left text starts at its right end, numbers in it do not.
        assert_eq!(line(&font, "中אב文"), line(&font, "中二一文"));
        assert_eq!(line(&font, "אב 12.5 א"), line(&font, "一 12.5 二一"));

        for (text, wide) in [("中ก", false), ("中한", true), ("中🔥", true)] {
            // Without fallback fonts.
            let font = Font::new(FONT_DATA).unwrap();
            let c = text.chars().last().unwrap();
            let is_wide = font.advance(c, 24.0) >= font.advance('中', 24.0);
            assert_eq!(is_wide, wide, "{text}");
            let (with, without) = (line(&font, text), line(&font, "中"));
            let ink = |image: &RgbaImage| image.pixels().filter(|pixel| pixel[3] > 0).count();
            assert!(ink(&with) > ink(&without) + 40, "{text} leaves no trace");
        }
        // A mark that no font has must not push the text apart.
        let plain = Font::new(FONT_DATA).unwrap();
        let mut image = RgbaImage::new(400, 50);
        let ink = Rgba([0, 0, 0, 255]);
        let widths = ["ab", "a\u{489}b"]
            .map(|text| plain.draw_weighted(&mut image, ink, 5, 5, 24.0, 0.0, text));
        assert_eq!(widths[0], widths[1]);
    }
}
