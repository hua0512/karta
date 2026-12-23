//! Finds installed fonts for characters the card font has no glyph for.
//!
//! Nothing is read until such a character turns up. Then only the character
//! maps of the font files are read, one file at a time, and a font is loaded
//! once one of them has the glyph.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use swash::FontRef;

use super::font::Face;

const SYSTEM_FONT_DIRS: [&str; 5] = [
    "/usr/share/fonts",
    "/usr/local/share/fonts",
    "/System/Library/Fonts",
    "/Library/Fonts",
    "C:\\Windows\\Fonts",
];

/// How deep font directories are searched.
const MAX_DIR_DEPTH: usize = 4;

/// Font data kept in memory between cards. Room for one large CJK font and
/// several small ones, so a card in several scripts reads each file once.
const MAX_LOADED_BYTES: usize = 48 << 20;

/// Fonts larger than this are ignored.
const MAX_FONT_BYTES: u64 = 40 << 20;

/// The tables shaping and drawing use. Font collections and vertical metrics
/// make up much of a CJK font file and are not needed.
const DRAWING_TABLES: [&[u8; 4]; 19] = [
    b"CFF ", b"CFF2", b"GDEF", b"GPOS", b"GSUB", b"HVAR", b"OS/2", b"cmap", b"fvar", b"avar",
    b"glyf", b"gvar", b"head", b"hhea", b"hmtx", b"kern", b"loca", b"maxp", b"morx",
];

/// Fonts that fill in for missing glyphs, in order of preference.
#[derive(Default)]
pub struct FallbackFonts {
    /// Fonts that are in memory anyway, tried first.
    loaded: Vec<Face>,
    dirs: Vec<PathBuf>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Listed when the first glyph is missing.
    files: Option<Vec<FontFile>>,
    /// Which file draws a character; `None` if there is no such file.
    choices: HashMap<char, Option<usize>>,
    /// Faces in memory, least recently used first.
    open: Vec<(usize, Face)>,
}

struct FontFile {
    path: PathBuf,
    /// Code points the font maps, as inclusive ranges. Read on first use.
    coverage: Option<Vec<(u32, u32)>>,
}

impl FallbackFonts {
    pub fn new(loaded: Vec<Face>, dirs: Vec<PathBuf>) -> Self {
        Self {
            loaded,
            dirs,
            state: Mutex::default(),
        }
    }

    /// The font directories of the bot, then those of the system.
    pub fn default_dirs(data_path: &Path) -> Vec<PathBuf> {
        [
            data_path.join("resources/fonts"),
            PathBuf::from("resources/fonts"),
        ]
        .into_iter()
        .chain(SYSTEM_FONT_DIRS.map(PathBuf::from))
        .collect()
    }

    /// The preferred font that has a visible glyph for `c`.
    pub fn find(&self, c: char) -> Option<Face> {
        if let Some(face) = self.loaded.iter().find(|face| face.draws(c)) {
            return Some(face.clone());
        }
        let mut state = self.state.lock();
        if let Some(&choice) = state.choices.get(&c) {
            return state.open(choice?);
        }
        let count = state
            .files
            .get_or_insert_with(|| list_fonts(&self.dirs))
            .len();
        // Colour fonts map characters to empty outlines, so look at the glyph.
        let choice = (0..count).find(|&index| {
            state.covers(index, c) && state.open(index).is_some_and(|face| face.draws(c))
        });
        if choice.is_none() {
            tracing::debug!("No installed font has a glyph for U+{:04X}", u32::from(c));
        }
        state.choices.insert(c, choice);
        state.open(choice?)
    }
}

impl State {
    fn covers(&mut self, index: usize, c: char) -> bool {
        let Some(file) = self.files.as_mut().and_then(|files| files.get_mut(index)) else {
            return false;
        };
        let path = &file.path;
        file.coverage
            .get_or_insert_with(|| read_coverage(path))
            .iter()
            .any(|&(first, last)| (first..=last).contains(&u32::from(c)))
    }

    fn open(&mut self, index: usize) -> Option<Face> {
        let entry = match self.open.iter().position(|(open, _)| *open == index) {
            Some(position) => self.open.remove(position),
            None => {
                let path = &self.files.as_ref()?.get(index)?.path;
                let face = Face::new(read_tables(path, &DRAWING_TABLES)?)?;
                tracing::info!("Loaded fallback font {path:?}");
                (index, face)
            }
        };
        let face = entry.1.clone();
        self.open.push(entry);
        let mut total: usize = self.open.iter().map(|(_, face)| face.size()).sum();
        while total > MAX_LOADED_BYTES && self.open.len() > 1 {
            total -= self.open.remove(0).1.size();
        }
        Some(face)
    }
}

/// Font files below `dirs`, best first: by directory, then regular upright
/// sans-serif fonts before all others.
fn list_fonts(dirs: &[PathBuf]) -> Vec<FontFile> {
    fn visit(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth < MAX_DIR_DEPTH {
                    visit(&path, depth + 1, found);
                }
            } else if path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    ["ttf", "otf", "ttc", "otc"]
                        .iter()
                        .any(|known| extension.eq_ignore_ascii_case(known))
                })
            {
                found.push(path);
            }
        }
    }

    let mut files = Vec::new();
    for dir in dirs {
        let mut found = Vec::new();
        visit(dir, 0, &mut found);
        found.sort_by_cached_key(|path| (is_special_style(path), path.clone()));
        files.extend(found.into_iter().map(|path| FontFile {
            path,
            coverage: None,
        }));
    }
    files
}

/// Whether the file name announces something else than a regular text font.
fn is_special_style(path: &Path) -> bool {
    const STYLES: [&str; 11] = [
        "bold",
        "black",
        "heavy",
        "light",
        "thin",
        "medium",
        "italic",
        "oblique",
        "condensed",
        "mono",
        "serif",
    ];
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    STYLES.iter().any(|style| name.contains(style))
}

fn read_coverage(path: &Path) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let Some(data) = read_tables(path, &[b"cmap"]) else {
        return ranges;
    };
    if let Some(font) = FontRef::from_index(&data, 0) {
        font.charmap().enumerate(|code, glyph| {
            if glyph == 0 {
                return;
            }
            match ranges.last_mut() {
                Some((_, last)) if *last + 1 == code => *last = code,
                _ => ranges.push((code, code)),
            }
        });
    }
    ranges
}

/// Copy the given tables of the first font in a file into a font of its own.
///
/// `None` if the file is not a font or has no outlines, only bitmaps.
fn read_tables(path: &Path, wanted: &[&[u8; 4]]) -> Option<Vec<u8>> {
    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    let mut file = File::open(path).ok()?;
    let mut header = [0; 16];
    file.read_exact(&mut header).ok()?;
    let start = if header.starts_with(b"ttcf") {
        u32_at(&header, 12)
    } else {
        0
    };
    file.seek(SeekFrom::Start(start.into())).ok()?;
    let mut directory = [0; 12];
    file.read_exact(&mut directory).ok()?;
    let count = u16::from_be_bytes([directory[4], directory[5]]);
    let mut records = vec![0; usize::from(count) * 16];
    file.read_exact(&mut records).ok()?;
    let records = records.as_chunks::<16>().0;
    if !records
        .iter()
        .any(|record| [b"glyf", b"CFF ", b"CFF2"].contains(&record.first_chunk().unwrap()))
    {
        return None;
    }

    // Records stay in their order, which has to be sorted by tag.
    let kept: Vec<_> = records
        .iter()
        .filter(|record| wanted.contains(&record.first_chunk().unwrap()))
        .collect();
    let padded = |record: &[u8; 16]| u64::from(u32_at(record, 12)).next_multiple_of(4);
    let tables = 12 + 16 * kept.len();
    let size = tables as u64 + kept.iter().map(|record| padded(record)).sum::<u64>();
    if size > MAX_FONT_BYTES {
        return None;
    }

    let mut font = Vec::with_capacity(size as usize);
    font.extend_from_slice(&directory[..4]);
    font.extend_from_slice(&(kept.len() as u16).to_be_bytes());
    // Binary search hints, which nothing here reads.
    font.extend_from_slice(&[0; 6]);
    let mut offset = tables as u64;
    for record in &kept {
        font.extend_from_slice(&record[..8]);
        font.extend_from_slice(&(offset as u32).to_be_bytes());
        font.extend_from_slice(&record[12..]);
        offset += padded(record);
    }
    for record in &kept {
        file.seek(SeekFrom::Start(u32_at(&record[..], 8).into()))
            .ok()?;
        let length = u64::from(u32_at(&record[..], 12));
        let read = (&mut file).take(length).read_to_end(&mut font).ok()?;
        if read as u64 != length {
            return None;
        }
        font.resize(font.len().next_multiple_of(4), 0);
    }
    Some(font)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const FONT_DATA: &[u8] =
        include_bytes!("../../../../../resources/fonts/HYSongYunLangHeiW-1.ttf");

    /// The bundled font reduced to the given characters, each drawn with the
    /// glyph of another one.
    pub fn font_with(characters: &[(char, char)]) -> Vec<u8> {
        let glyphs = FontRef::from_index(FONT_DATA, 0).unwrap().charmap();
        let mut groups: Vec<[u32; 3]> = characters
            .iter()
            .map(|&(c, look)| [c.into(), c.into(), glyphs.map(look).into()])
            .collect();
        groups.sort_unstable();

        // A character map in format 12, for all of Unicode.
        let mut cmap = Vec::new();
        for value in [0u16, 1, 3, 10, 0, 12, 12, 0] {
            cmap.extend(value.to_be_bytes());
        }
        for value in [16 + 12 * groups.len() as u32, 0, groups.len() as u32] {
            cmap.extend(value.to_be_bytes());
        }
        cmap.extend(
            groups
                .iter()
                .flatten()
                .flat_map(|value| value.to_be_bytes()),
        );

        let mut font = FONT_DATA.to_vec();
        let record = table_record(&font, b"cmap");
        let (offset, length) = (font.len() as u32, cmap.len() as u32);
        font[record + 8..record + 12].copy_from_slice(&offset.to_be_bytes());
        font[record + 12..record + 16].copy_from_slice(&length.to_be_bytes());
        font.extend(cmap);
        font
    }

    /// Where the directory entry of a table starts.
    fn table_record(font: &[u8], tag: &[u8; 4]) -> usize {
        (12..)
            .step_by(16)
            .find(|&at| &font[at..at + 4] == tag)
            .unwrap()
    }

    /// Put a font into a collection that holds nothing else.
    pub fn collection_of(font: &[u8]) -> Vec<u8> {
        let mut collection = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x10".to_vec();
        collection.extend_from_slice(font);
        let count = u16::from_be_bytes([font[4], font[5]]);
        // Table offsets are relative to the start of the file.
        for table in 0..usize::from(count) {
            let at = 16 + 12 + table * 16 + 8;
            let offset = u32::from_be_bytes(collection[at..at + 4].try_into().unwrap());
            collection[at..at + 4].copy_from_slice(&(offset + 16).to_be_bytes());
        }
        collection
    }

    #[test]
    fn fonts_are_tried_in_order_and_read_when_needed() {
        let root = tempfile::tempdir().unwrap();
        let (own, system) = (root.path().join("own"), root.path().join("system"));
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(system.join("opentype/noto")).unwrap();

        let mut bitmaps = font_with(&[('한', '中')]);
        let record = table_record(&bitmaps, b"glyf");
        bitmaps[record..record + 4].copy_from_slice(b"CBDT");
        for (path, font) in [
            (own.join("A-Bitmaps.ttf"), bitmaps),
            (own.join("B-Broken.ttf"), b"not a font".to_vec()),
            // Colour fonts have an empty outline in place of the picture.
            (own.join("C-Color.ttf"), font_with(&[('한', ' ')])),
            (
                own.join("Sans-Bold.ttf"),
                font_with(&[('한', '中'), ('글', '文')]),
            ),
            (own.join("Sans-Regular.TTF"), font_with(&[('한', '中')])),
            (own.join("readme.txt"), font_with(&[('ก', '中')])),
            (
                system.join("opentype/noto/Other.ttc"),
                collection_of(&font_with(&[('한', '中'), ('ก', '文')])),
            ),
        ] {
            std::fs::write(path, font).unwrap();
        }

        let fonts = FallbackFonts::new(Vec::new(), vec![own.clone(), system]);
        let chosen = |c: char| {
            let face = fonts.find(c)?;
            assert!(face.draws(c));
            let state = fonts.state.lock();
            let file = &state.files.as_ref()?[state.choices[&c]?];
            Some(file.path.file_name()?.to_str()?.to_string())
        };
        let files_read = || {
            let state = fonts.state.lock();
            let files = state.files.iter().flatten();
            files.filter(|file| file.coverage.is_some()).count()
        };
        assert!(
            fonts.state.lock().files.is_none(),
            "no glyph is missing yet"
        );
        assert_eq!(chosen('한').as_deref(), Some("Sans-Regular.TTF"));
        assert_eq!(files_read(), 4, "the search ends at the first match");
        assert_eq!(chosen('글').as_deref(), Some("Sans-Bold.ttf"));
        assert_eq!(chosen('ก').as_deref(), Some("Other.ttc"));
        assert_eq!(chosen('ع'), None);

        // Neither a match nor a miss is looked up twice.
        std::fs::remove_dir_all(own).unwrap();
        assert_eq!(chosen('한').as_deref(), Some("Sans-Regular.TTF"));
        assert_eq!(chosen('ع'), None);
    }

    #[test]
    fn only_the_tables_that_drawing_needs_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("font.ttf");
        std::fs::write(&path, FONT_DATA).unwrap();
        let length = |tag| {
            let record = table_record(FONT_DATA, tag);
            u32::from_be_bytes(FONT_DATA[record + 12..record + 16].try_into().unwrap()) as usize
        };
        let coverage = read_tables(&path, &[b"cmap"]).unwrap();
        assert!(coverage.len() < length(b"cmap") + 40);
        let drawing = read_tables(&path, &DRAWING_TABLES).unwrap();
        assert!(drawing.len() < FONT_DATA.len() - length(b"vmtx"));
        assert!(Face::new(drawing).unwrap().draws('中'));

        // A file that ends early is no font.
        std::fs::write(&path, &FONT_DATA[..FONT_DATA.len() / 2]).unwrap();
        assert!(read_tables(&path, &DRAWING_TABLES).is_none());
    }
}
