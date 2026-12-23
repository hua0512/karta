//! Text rendering utilities with CJK and emoji support

use std::borrow::Cow;
use std::collections::HashMap;

use image::{RgbaImage, imageops};
use swash::text::cluster::Boundary;
use swash::text::{ClusterBreak, analyze};

use super::constants::{MAX_TEXT_CHARS, MAX_TEXT_LINES};
use super::emoji::{TextSegment, find_emojis, segment_text};
use super::types::FontInfo;

/// The character to draw for `c`: a plain space for every kind of space,
/// `None` for control and formatting characters, which have no glyph.
pub fn printable(c: char) -> Option<char> {
    match c {
        // The wide space indents Chinese paragraphs. Joiners shape the letters
        // around them and are dropped after that.
        '\u{3000}' | '\u{200C}' | '\u{200D}' => Some(c),
        // Blank Braille pattern and Hangul filler, used as spaces.
        '\u{2800}' | '\u{3164}' => Some(' '),
        '\u{AD}'
        | '\u{34F}'
        | '\u{61C}'
        | '\u{115F}'..='\u{1160}'
        | '\u{180B}'..='\u{180F}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}'
        | '\u{FFF9}'..='\u{FFFB}'
        | '\u{E0000}'..='\u{E0FFF}' => None,
        _ if c.is_whitespace() => Some(' '),
        _ if c.is_control() => None,
        _ => Some(c),
    }
}

/// Reduce a plain-text (non-emoji) run to the characters that are drawn.
fn sanitize_text_run(text: &str) -> Cow<'_, str> {
    if text.chars().all(|c| printable(c) == Some(c)) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.chars().filter_map(printable).collect())
}

/// Emoji string -> base emoji image, prefetched asynchronously before the
/// blocking draw path runs. An empty map means "draw text glyphs only".
pub type EmojiImageMap = HashMap<String, RgbaImage>;

/// Characters that should not appear at the start of a line
const NO_LINE_START_PUNCTUATION: &str = "，。！？；：、）】》〉」』〕〗〙〛”’…—·,.;:!?)]}";

/// The start of `text` that can end up on a card. Longer texts are cut before
/// any work is spent on them.
pub fn drawable_part(text: &str) -> &str {
    let text = text.trim_end();
    let mut lines = 1;
    for (count, (offset, c)) in text.char_indices().enumerate() {
        lines += usize::from(c == '\n');
        if lines > MAX_TEXT_LINES || count == MAX_TEXT_CHARS {
            return &text[..offset];
        }
    }
    text
}

/// A character with its marks, or an emoji: the smallest unit of a line.
struct Atom {
    /// Byte range in the cleaned text.
    start: usize,
    end: usize,
    width: u32,
    is_space: bool,
    /// Whether a line may start here.
    may_start: bool,
    /// Whether this is punctuation that belongs to the text before it.
    is_closing: bool,
}

/// Reduce one paragraph to what is drawn and measure it.
fn measure(paragraph: &str, font: &FontInfo) -> (String, Vec<Atom>) {
    let mut clean = String::with_capacity(paragraph.len());
    let mut atoms: Vec<Atom> = Vec::new();
    let mut emojis = find_emojis(paragraph).into_iter().peekable();
    let mut emoji_end = 0;
    let mut may_break = false;
    // Line break opportunities as defined by Unicode (UAX #14).
    let analysis = analyze(paragraph.chars());
    for ((offset, c), (properties, boundary)) in paragraph.char_indices().zip(analysis) {
        if offset < emoji_end {
            continue;
        }
        may_break |= boundary >= Boundary::Line;
        let start = clean.len();
        let width = if let Some(emoji) = emojis.next_if(|emoji| emoji.start == offset) {
            emoji_end = emoji.end;
            clean.push_str(&emoji.emoji);
            // Emoji are drawn as squares of the font size.
            font.size as u32
        } else {
            let Some(c) = printable(c) else { continue };
            clean.push(c);
            font.get_char_width(c)
        };
        let is_mark = matches!(
            properties.cluster_break(),
            ClusterBreak::EX | ClusterBreak::SM | ClusterBreak::ZWJ
        );
        if let Some(base) = atoms.last_mut().filter(|_| is_mark) {
            base.end = clean.len();
            base.width += width;
        } else {
            let is_closing = NO_LINE_START_PUNCTUATION.contains(c);
            atoms.push(Atom {
                start,
                end: clean.len(),
                width,
                is_space: clean[start..].trim().is_empty(),
                may_start: may_break && !is_closing,
                is_closing,
            });
        }
        may_break = false;
    }
    (clean, atoms)
}

/// Wrap text to fit within a maximum width, with CJK and emoji support.
///
/// Words stay whole unless they are wider than a line. One closing punctuation
/// mark may hang over the edge; more of them take the character before them to
/// the next line. Text beyond `max_lines` is replaced by "…".
pub fn wrap_text(text: &str, max_width: u32, font: &FontInfo, max_lines: usize) -> Vec<String> {
    let drawable = drawable_part(text);
    let mut is_cut = drawable.len() < text.trim_end().len();
    let mut lines = Vec::new();
    for paragraph in drawable.lines() {
        wrap_paragraph(paragraph, max_width, font, max_lines, &mut lines);
        if lines.len() > max_lines {
            is_cut = true;
            break;
        }
    }
    if is_cut {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            *last = ellipsize(last, max_width, font);
        }
    }
    lines
}

/// Append the lines of one paragraph, stopping when there are more than
/// `max_lines`.
fn wrap_paragraph(
    paragraph: &str,
    max_width: u32,
    font: &FontInfo,
    max_lines: usize,
    lines: &mut Vec<String>,
) {
    let (clean, mut atoms) = measure(paragraph, font);

    // A word that is wider than a line can break at every character.
    for word in atoms.chunk_by_mut(|_, next| !next.may_start) {
        let width: u32 = word
            .iter()
            .filter(|atom| !atom.is_space)
            .map(|atom| atom.width)
            .sum();
        if width > max_width {
            let mut after_closing = false;
            for atom in word {
                // So can a long row of marks.
                atom.may_start = !atom.is_closing || after_closing;
                after_closing = atom.is_closing;
            }
        }
    }

    let mut line_start = 0;
    let mut width = 0;
    let mut last_break = None;
    let mut index = 0;
    let mut push = |atoms: &[Atom]| {
        let line = match atoms {
            [first, .., last] => &clean[first.start..last.end],
            [only] => &clean[only.start..only.end],
            [] => "",
        };
        lines.push(line.trim_end().to_string());
        lines.len() > max_lines
    };
    while index < atoms.len() {
        let atom = &atoms[index];
        if atom.may_start && index > line_start {
            last_break = Some(index);
        }
        let fits = width + atom.width <= max_width;
        let hangs = atom.is_space || (atom.is_closing && width <= max_width);
        if fits || hangs || index == line_start {
            width += atom.width;
            index += 1;
            continue;
        }

        let next = last_break.take().unwrap_or(index);
        if push(&atoms[line_start..next]) {
            return;
        }
        line_start = next;
        while line_start < index && atoms[line_start].is_space {
            line_start += 1;
        }
        width = atoms[line_start..index].iter().map(|atom| atom.width).sum();
    }
    push(&atoms[line_start..]);
}

/// Cut a line so that it fits into `max_width` with "…" at the end.
pub fn ellipsize(line: &str, max_width: u32, font: &FontInfo) -> String {
    let mut room = max_width.saturating_sub(font.get_text_width("…"));
    let (clean, atoms) = measure(line, font);
    let mut end = 0;
    for atom in atoms {
        if atom.width > room {
            break;
        }
        room -= atom.width;
        end = atom.end;
    }
    format!("{}…", clean[..end].trim_end())
}

/// Draw multiple lines of text, compositing prefetched emoji images.
///
/// # Returns
/// The total height of drawn text
pub fn draw_text_lines(
    img: &mut RgbaImage,
    x: u32,
    y: u32,
    lines: &[String],
    font: &FontInfo,
    emoji_images: &EmojiImageMap,
) -> u32 {
    let mut current_y = y as i32;

    for line in lines {
        draw_line(img, x as i32, current_y, line, font, emoji_images);
        current_y += font.line_height as i32;
    }

    (lines.len() as u32) * font.line_height
}

/// Draw a single line of text, compositing prefetched emoji images.
///
/// # Returns
/// The height of the drawn text (line height)
pub fn draw_single_line(
    img: &mut RgbaImage,
    x: u32,
    y: u32,
    text: &str,
    font: &FontInfo,
    emoji_images: &EmojiImageMap,
) -> u32 {
    draw_line(img, x as i32, y as i32, text, font, emoji_images);
    font.line_height
}

/// Draw one line: plain glyphs when no emoji images are available, otherwise
/// text runs interleaved with composited emoji bitmaps. An emoji missing from
/// the map degrades to a font glyph (the pre-emoji behavior).
fn draw_line(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    line: &str,
    font: &FontInfo,
    emoji_images: &EmojiImageMap,
) {
    if emoji_images.is_empty() {
        let clean = sanitize_text_run(line);
        font.font
            .draw_weighted(img, font.fill, x, y, font.size, font.embolden, &clean);
        return;
    }

    let emoji_size = font.size as u32;
    let mut current_x = x;

    for segment in segment_text(line) {
        match segment {
            TextSegment::Text(text) => {
                let clean = sanitize_text_run(&text);
                let advance = font.font.draw_weighted(
                    img,
                    font.fill,
                    current_x,
                    y,
                    font.size,
                    font.embolden,
                    &clean,
                );
                current_x += advance;
            }
            TextSegment::Emoji { emoji, .. } => {
                if let Some(base) = emoji_images.get(&emoji) {
                    let sized;
                    let emoji_img = if base.width() == emoji_size && base.height() == emoji_size {
                        base
                    } else {
                        sized = imageops::resize(
                            base,
                            emoji_size,
                            emoji_size,
                            imageops::FilterType::Lanczos3,
                        );
                        &sized
                    };
                    // `Font::draw_weighted` top-aligns the `ascent + descent == font.size` glyph
                    // box at `y` (extra leading stays below), so align emoji to `font.size` rather
                    // than centering inside `font.line_height`.
                    let emoji_y = y + (font.size.round() as i32 - emoji_size as i32) / 2;
                    imageops::overlay(img, emoji_img, current_x as i64, emoji_y.max(0) as i64);
                    current_x += emoji_size as i32;
                } else {
                    let clean = sanitize_text_run(&emoji);
                    let advance = font.font.draw_weighted(
                        img,
                        font.fill,
                        current_x,
                        y,
                        font.size,
                        font.embolden,
                        &clean,
                    );
                    current_x += advance.max(emoji_size as i32);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::image::font::Font;
    use image::Rgba;

    fn test_font() -> FontInfo {
        let font = Font::new(
            include_bytes!("../../../../../resources/fonts/HYSongYunLangHeiW-1.ttf").as_slice(),
        )
        .expect("Failed to load embedded font");
        // CJK characters take 20 px and emoji 24 px at this size.
        FontInfo::new(font, Rgba([0, 0, 0, 255]), 24.0)
    }

    #[test]
    fn test_wrap_text_newlines() {
        // (case, text, max width, lines)
        let mut cases: Vec<(&str, &str, u32, &[&str])> = vec![
            (
                "paragraphs",
                "Line 1\nLine 2\n\nLine 3",
                1000,
                &["Line 1", "Line 2", "", "Line 3"],
            ),
            ("wraps at the width", "你好世界", 48, &["你好", "世界"]),
            (
                "punctuation never starts a line",
                "你好。世界",
                48,
                &["你好。", "世界"],
            ),
            (
                "one closing mark hangs over the edge",
                "你好世界。",
                96,
                &["你好世界。"],
            ),
            (
                "more of them take a character along",
                "你好世界）。”",
                96,
                &["你好世", "界）。”"],
            ),
            (
                "a row of marks wraps, too",
                "你好！！！！！！",
                96,
                &["你好！！！", "！！！"],
            ),
            (
                "opening marks do not end a line",
                "你好世《界》",
                96,
                &["你好世", "《界》"],
            ),
            (
                "Latin words stay whole",
                "I do not split words",
                96,
                &["I do not", "split", "words"],
            ),
            (
                "a word next to Chinese text moves to the next line",
                "你好世界Rust语言",
                120,
                &["你好世界", "Rust语言"],
            ),
            (
                "words wider than a line break anywhere",
                "WWWWWWWWWW",
                96,
                &["WWWWW", "WWWWW"],
            ),
            (
                "all kinds of spaces are plain spaces, invisible characters are dropped",
                "a\u{A0}b\u{2009}c\u{200B}d\u{FEFF}e\u{202E}f",
                1000,
                &["a b cdef"],
            ),
            (
                "tabs become spaces and stray variation selectors are stripped",
                "a\tb\u{FE0F}c",
                1000,
                &["a bc"],
            ),
        ];
        if cfg!(feature = "emoji") {
            cases.push(("emoji fits", "Hello 😀 World", 1000, &["Hello 😀 World"]));
            cases.push(("emoji wraps", "😀😀", 24, &["😀", "😀"]));
            cases.push(("emoji keeps its variation selector", "❤️", 1000, &["❤️"]));
        }
        let font = test_font();
        for (case, text, width, expected) in cases {
            assert_eq!(wrap_text(text, width, &font, 100), expected, "{case}");
        }
    }

    #[test]
    fn long_texts_are_cut_with_a_visible_mark() {
        let font = test_font();
        assert_eq!(wrap_text("一\n二\n三", 96, &font, 3), ["一", "二", "三"]);
        assert_eq!(wrap_text("一\n二\n三\n", 96, &font, 3).len(), 3);
        assert_eq!(wrap_text("一\n二\n三\n四", 96, &font, 3)[2], "三…");
        // The mark takes the place of text in a line that is full.
        let lines = wrap_text(&"字".repeat(100), 96, &font, 2);
        assert_eq!(lines, ["字字字字", "字字字…"]);

        // Texts too long to be measured in full are marked as well.
        let lines = wrap_text(&"a\n".repeat(5_000), 96, &font, 1_000);
        assert_eq!(lines.len(), MAX_TEXT_LINES);
        assert_eq!(lines.last().unwrap(), "a…");
        let lines = wrap_text(&"字".repeat(MAX_TEXT_CHARS + 1), 240_000, &font, 1_000);
        assert!(lines.last().unwrap().ends_with("字…"));
    }
}
