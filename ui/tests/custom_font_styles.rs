//! Draw stored reading lines through the firmware's SD custom-font page body
//! (`fw/src/custom_font.rs`) on the host. A synthetic pack gives each style
//! its own glyph and advance, so a run drawn or measured in the wrong face
//! shows in the pixels; the expected page is drawn here from the runs alone.
// Whole firmware modules come in: most of their items go unused here, and
// their `bench-serial` feature is not one of this crate's.
#![allow(dead_code, unused_imports, unexpected_cfgs)]
#[path = "../../fw/src/custom_font.rs"]
mod custom_font;
#[path = "support/fat.rs"]
mod fat;
#[path = "../../fw/src/reader_layout.rs"]
mod reader_layout;
#[path = "../../fw/src/reader_store.rs"]
mod reader_store;

use display::fb::Framebuffer;
use display::font::{
    style_marker_code, FontFamily, FontSize, FontStyle, TypeSettings, STYLE_MARKER,
};
use embedded_sdmmc::{Mode, VolumeIdx, VolumeManager};
use proto::cache::{PageRecord, CACHE_ROOT_DIR};
use proto::font_pack::{
    FontPackFaceRecord, FONT_PACK_DIR, FONT_PACK_FILE, FONT_PACK_METRIC_BYTES,
    FONT_PACK_SIZE_MEDIUM,
};
use proto::text::{TextAlign, TextRole};
use reader_store::ReaderStore;
use ui::reading::ReadingBlocks;

const STYLES: [FontStyle; 4] = [
    FontStyle::Regular,
    FontStyle::Italic,
    FontStyle::Bold,
    FontStyle::BoldItalic,
];
/// Printable ASCII, the start of every face's metric table.
const ASCII_GLYPHS: usize = 95;
const GLYPH_HEIGHT: usize = 8;
const GLYPH_WIDTH: u8 = 4;

/// Pack face index of a style at the Normal weight.
fn face_of(style: FontStyle) -> usize {
    STYLES.iter().position(|s| *s == style).unwrap()
}

/// Each face advances its glyphs and spaces by its own width.
fn advance(style: FontStyle, ch: char) -> i16 {
    let face = face_of(style) as i16;
    if ch == ' ' {
        3 + face
    } else {
        6 + face
    }
}

/// One row pattern per face; every glyph of a face draws the same 4x8 cell.
fn glyph_row(face: usize, row: usize) -> u8 {
    match face {
        0 => 0xF0,
        1 => [0xA0, 0x50][row % 2],
        2 => [0xF0, 0x00][row % 2],
        _ => 0x90,
    }
}

/// A pack with Regular, Italic, Bold, and BoldItalic at the medium size:
/// the face records for the store and the file bytes. Characters outside
/// ASCII fall back to the face's `?`, which draws the same cell.
fn synthetic_pack() -> ([FontPackFaceRecord; 4], Vec<u8>) {
    let metrics_bytes = ASCII_GLYPHS * FONT_PACK_METRIC_BYTES;
    let bitmaps_at = 4 * metrics_bytes;
    let mut bytes = vec![0u8; bitmaps_at + 4 * GLYPH_HEIGHT];
    let mut faces = [FontPackFaceRecord::EMPTY; 4];
    for (face, style) in STYLES.iter().enumerate() {
        for index in 0..ASCII_GLYPHS {
            let ch = char::from(0x20 + index as u8);
            let (len, width, height) = if ch == ' ' {
                (0u16, 0u8, 0u8)
            } else {
                (GLYPH_HEIGHT as u16, GLYPH_WIDTH, GLYPH_HEIGHT as u8)
            };
            let at = face * metrics_bytes + index * FONT_PACK_METRIC_BYTES;
            let record = &mut bytes[at..at + FONT_PACK_METRIC_BYTES];
            record[0..4].copy_from_slice(&0u32.to_le_bytes());
            record[4..6].copy_from_slice(&len.to_le_bytes());
            record[6] = width;
            record[7] = height;
            record[8] = 0;
            record[9] = (-(GLYPH_HEIGHT as i8)) as u8;
            record[10..12].copy_from_slice(&((advance(*style, ch) as u16) << 4).to_le_bytes());
        }
        for row in 0..GLYPH_HEIGHT {
            bytes[bitmaps_at + face * GLYPH_HEIGHT + row] = glyph_row(face, row);
        }
        faces[face] = FontPackFaceRecord {
            size_px: FONT_PACK_SIZE_MEDIUM,
            style: face as u8,
            line_height: 26,
            baseline: 20,
            flags: 0,
            metrics_offset: (face * metrics_bytes) as u32,
            metric_count: ASCII_GLYPHS as u32,
            bitmap_offset: (bitmaps_at + face * GLYPH_HEIGHT) as u32,
            bitmap_len: GLYPH_HEIGHT as u32,
            kerning_offset: 0,
            kerning_count: 0,
        };
    }
    (faces, bytes)
}

/// One stored line, given as its true style runs. A run's spaces end it, as
/// the line builder writes them.
struct Line {
    runs: &'static [(FontStyle, &'static str)],
    align: TextAlign,
    paragraph_end: bool,
}

const LINES: &[Line] = &[
    // A plain lead-in, then italic, opening a paragraph (justified).
    Line {
        runs: &[
            (
                FontStyle::Regular,
                "At last the Mouse, who seemed to be a person of some authority among them, \
                 called out to them all ",
            ),
            (FontStyle::Italic, "Sit down, all of you, "),
            (FontStyle::Regular, "and"),
        ],
        align: TextAlign::Justify,
        paragraph_end: false,
    },
    // An italic run continued from the line before.
    Line {
        runs: &[
            (FontStyle::Italic, "listen to me! "),
            (
                FontStyle::Regular,
                "I will soon make you dry enough! They all sat down at once, in a large ring, \
                 with the Mouse in the middle.",
            ),
        ],
        align: TextAlign::Justify,
        paragraph_end: false,
    },
    // A plain lead-in, then bold.
    Line {
        runs: &[
            (FontStyle::Regular, "Alice kept her eyes "),
            (FontStyle::Bold, "anxiously fixed on it, "),
            (
                FontStyle::Regular,
                "for she felt sure she would catch a bad cold if she did not get dry very soon,",
            ),
        ],
        align: TextAlign::Justify,
        paragraph_end: false,
    },
    // A plain lead-in, then bold italic, ending the paragraph.
    Line {
        runs: &[
            (FontStyle::Regular, "and she would catch a "),
            (FontStyle::BoldItalic, "bad cold "),
            (FontStyle::Regular, "after all."),
        ],
        align: TextAlign::Justify,
        paragraph_end: true,
    },
    // Centred, plain lead-in, then italic.
    Line {
        runs: &[
            (FontStyle::Regular, "The "),
            (FontStyle::Italic, "Mouse's "),
            (FontStyle::Regular, "Long and Sad Tale"),
        ],
        align: TextAlign::Center,
        paragraph_end: true,
    },
    // Only emphasis, opening a paragraph.
    Line {
        runs: &[(
            FontStyle::Italic,
            "Ahem! said the Mouse with an important air, are you all ready? This is the \
             driest thing I know. Silence",
        )],
        align: TextAlign::Justify,
        paragraph_end: false,
    },
    // A plain lead-in, then italic, at natural spacing (paragraph end).
    Line {
        runs: &[
            (FontStyle::Regular, "all round, if you "),
            (FontStyle::Italic, "please!"),
        ],
        align: TextAlign::Justify,
        paragraph_end: true,
    },
];

fn push_marker(out: &mut String, style: FontStyle) {
    out.push(STYLE_MARKER);
    out.push(style_marker_code(style));
}

/// The line as the builder stores it: it opens in Regular and marks a run
/// only where the style changes.
fn builder_text(runs: &[(FontStyle, &str)]) -> String {
    let mut out = String::new();
    let mut current = FontStyle::Regular;
    for (style, text) in runs {
        if *style != current {
            push_marker(&mut out, *style);
            current = *style;
        }
        out.push_str(text);
    }
    out
}

/// The block style v0.6.1's builder stored: the line's first marker.
fn v061_block_style(text: &str) -> FontStyle {
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            return chars
                .next()
                .and_then(display::font::style_from_marker_code)
                .unwrap_or(FontStyle::Regular);
        }
    }
    FontStyle::Regular
}

fn custom_settings() -> TypeSettings {
    TypeSettings {
        family: FontFamily::Custom,
        size: FontSize::Medium,
        ..TypeSettings::DEFAULT
    }
}

/// A store holding `LINES` as one page, each line stored as `stored` makes
/// it from the builder's text: the text to store and its block style.
fn store_lines(stored: impl Fn(&str) -> (String, FontStyle)) -> Box<ReaderStore> {
    let (faces, _) = synthetic_pack();
    let mut store = Box::new(ReaderStore::new());
    store.set_layout(custom_settings(), false);
    store.set_custom_font(Some("Synthetic"), 0x5157_4c45, &faces);
    for line in LINES {
        let (text, style) = stored(&builder_text(line.runs));
        assert!(store.push_line_block(
            &text,
            style,
            TextRole::Body,
            line.align,
            line.paragraph_end,
            0,
        ));
    }
    reader_layout::rebuild_page_index(&mut store);
    assert_eq!(store.pages[0].block_count as usize, LINES.len());
    store
}

/// Draw the store's first page through the custom-font page body, reading
/// the pack from an in-memory card.
fn draw_custom_page(store: &ReaderStore) -> Box<Framebuffer> {
    let (_, pack) = synthetic_pack();
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir(CACHE_ROOT_DIR).unwrap();
    let xteink = root.open_dir(CACHE_ROOT_DIR).unwrap();
    xteink.make_dir_in_dir(FONT_PACK_DIR).unwrap();
    let fonts = xteink.open_dir(FONT_PACK_DIR).unwrap();
    let file = fonts
        .open_file_in_dir(FONT_PACK_FILE, Mode::ReadWriteCreate)
        .unwrap();
    file.write(&pack).unwrap();
    file.close().unwrap();
    drop(fonts);
    drop(xteink);

    let mut fb = Box::new(Framebuffer::new());
    let mut metrics = Box::new(custom_font::MetricCache::new());
    let mut bitmaps = Box::new(custom_font::BitmapCache::new());
    assert!(custom_font::draw_reading_page_body(
        &root,
        &mut fb,
        store,
        &mut metrics,
        &mut bitmaps,
        store.pages[0],
        |_, _| {},
    ));
    fb
}

/// The page as it should look, drawn from the runs: each character in its
/// run's face at that face's advance, with the justified lines' leftover
/// width spread over their gaps by `ui::reading`'s rule, the opening run's
/// space setting the stretch limit.
fn expected_page(store: &ReaderStore) -> (Box<Framebuffer>, usize) {
    let page_box = store.page_box();
    let mut baselines = Vec::new();
    ui::reading::for_each_drawable_block(store, store.pages[0], |block| {
        baselines.push((block.y, block.indent));
        true
    });
    let mut fb = Box::new(Framebuffer::new());
    let mut justified = 0;
    for (line, (baseline, indent)) in LINES.iter().zip(baselines) {
        let chars: Vec<(FontStyle, char)> = line
            .runs
            .iter()
            .flat_map(|(style, text)| text.chars().map(move |ch| (*style, ch)))
            .collect();
        let natural: i16 = chars.iter().map(|(style, ch)| advance(*style, *ch)).sum();
        let gaps = chars.iter().filter(|(_, ch)| *ch == ' ').count();
        let mut x = match line.align {
            TextAlign::Center => {
                let width = natural.min(page_box.right - page_box.left);
                ((page_box.left + page_box.right - width) / 2).max(page_box.left)
            }
            TextAlign::Right => {
                let width = natural.min(page_box.right - page_box.left);
                (page_box.right - width).max(page_box.left)
            }
            TextAlign::Left | TextAlign::Justify => page_box.x_for(TextRole::Body) + indent,
        };
        let overhang = chars
            .iter()
            .rev()
            .find(|(_, ch)| !ch.is_ascii_whitespace())
            .map(|(style, ch)| {
                let width = advance(*style, *ch);
                ui::reading::hanging_punctuation_overhang_for_width(*ch, width)
            })
            .unwrap_or(0);
        let extra = (line.align == TextAlign::Justify && !line.paragraph_end)
            .then(|| {
                let space = advance(line.runs[0].0, ' ');
                ui::reading::justify_extra(x, natural, page_box.right + overhang, gaps, space)
            })
            .flatten();
        justified += usize::from(extra.is_some());
        let mut gap_index = 0usize;
        for (style, ch) in chars {
            if ch == ' ' {
                if let Some(extra) = extra {
                    x += ui::reading::justified_gap_extra(extra, gaps, gap_index);
                    gap_index += 1;
                }
            } else {
                let face = face_of(style);
                for row in 0..GLYPH_HEIGHT {
                    let bits = glyph_row(face, row);
                    for column in 0..GLYPH_WIDTH as usize {
                        if bits & (0x80 >> column) != 0 {
                            let px = x as usize + column;
                            let py = (baseline as usize) - GLYPH_HEIGHT + row;
                            fb.set_pixel(px, py, false);
                        }
                    }
                }
            }
            x += advance(style, ch);
        }
    }
    (fb, justified)
}

/// Lines stored as caches before the fix stored them (block style = first
/// marker) and as the builder stores them now both draw each run in its own
/// face, measured and justified by the true styles.
#[test]
fn custom_font_lines_draw_every_run_in_its_own_style() {
    for (label, store) in [
        (
            "first marker",
            store_lines(|text| (text.into(), v061_block_style(text))),
        ),
        (
            "opening style",
            store_lines(|text| {
                let style = ui::reading::line_opening_style(text, FontStyle::Regular);
                (text.into(), style)
            }),
        ),
    ] {
        let (want, justified) = expected_page(&store);
        assert_eq!(justified, 4, "{label}: the mid-paragraph lines stretch");
        let got = draw_custom_page(&store);
        let differing = (0..got.frame_height())
            .flat_map(|y| (0..got.frame_width()).map(move |x| (x, y)))
            .filter(|&(x, y)| got.pixel(x, y) != want.pixel(x, y))
            .count();
        assert_eq!(differing, 0, "{label}: {differing} pixels differ");
    }
}

/// The fixture would catch the bug: starting each line in its stored first
/// marker, as the drawer used to, draws a different page.
#[test]
fn custom_font_old_start_style_differs() {
    let fixed = draw_custom_page(&store_lines(|text| (text.into(), v061_block_style(text))));
    // A leading marker makes a line open in its stored style whatever the
    // drawer derives, as the old drawer did.
    let old = draw_custom_page(&store_lines(|text| {
        let style = v061_block_style(text);
        let mut prefixed = String::new();
        push_marker(&mut prefixed, style);
        prefixed.push_str(text);
        (prefixed, style)
    }));
    assert!(
        old.bytes() != fixed.bytes(),
        "the old start style should draw differently"
    );
}

/// A synthetic pack with explicit kerning tables per style so we can verify
/// bit-exact kerning parity across layout measurement (`for_each_metric` /
/// `kerning_adjust_fp`), centered/justified line widths, and pixel rendering.
fn synthetic_kerned_pack() -> ([FontPackFaceRecord; 4], Vec<u8>) {
    let (mut faces, mut bytes) = synthetic_pack();
    let per_face_kern: [&[(u16, u16, i16)]; 4] = [
        // Regular: sorted by (left, right)
        &[
            (b'A' as u16, b'V' as u16, -32), // -2 px
            (b'T' as u16, b'o' as u16, -16), // -1 px
            (b'f' as u16, b'i' as u16, 16),  // +1 px
        ],
        // Italic: sorted by (left, right)
        &[
            (b'A' as u16, b'V' as u16, -48), // -3 px
            (b'W' as u16, b'a' as u16, -32), // -2 px
        ],
        // Bold: empty
        &[],
        // BoldItalic: empty
        &[],
    ];
    for (face_idx, pairs) in per_face_kern.iter().enumerate() {
        let kern_offset = bytes.len() as u32;
        for &(left, right, adjust_fp) in *pairs {
            bytes.extend_from_slice(&left.to_le_bytes());
            bytes.extend_from_slice(&right.to_le_bytes());
            bytes.extend_from_slice(&adjust_fp.to_le_bytes());
        }
        faces[face_idx].kerning_offset = kern_offset;
        faces[face_idx].kerning_count = pairs.len() as u32;
    }
    (faces, bytes)
}

fn expected_kern_fp(style: FontStyle, left: u16, right: u16) -> i16 {
    match (style, left, right) {
        (FontStyle::Regular, 0x41, 0x56) => -32, // A V
        (FontStyle::Regular, 0x54, 0x6F) => -16, // T o
        (FontStyle::Regular, 0x66, 0x69) => 16,  // f i
        (FontStyle::Italic, 0x41, 0x56) => -48,  // A V
        (FontStyle::Italic, 0x57, 0x61) => -32,  // W a
        _ => 0,
    }
}

#[test]
fn custom_font_kerning_matches_between_layout_measurement_and_draw() {
    let (faces, pack) = synthetic_kerned_pack();
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir(CACHE_ROOT_DIR).unwrap();
    let xteink = root.open_dir(CACHE_ROOT_DIR).unwrap();
    xteink.make_dir_in_dir(FONT_PACK_DIR).unwrap();
    let fonts = xteink.open_dir(FONT_PACK_DIR).unwrap();
    let file = fonts
        .open_file_in_dir(FONT_PACK_FILE, Mode::ReadWriteCreate)
        .unwrap();
    file.write(&pack).unwrap();
    file.close().unwrap();
    drop(fonts);
    drop(xteink);

    let mut store = Box::new(ReaderStore::new());
    store.set_layout(custom_settings(), false);
    store.set_custom_font(Some("Kerned"), 0xCAFE_BABE_1234_5678, &faces);

    // Line 0: Left-aligned Regular + Italic kerned pairs + style-boundary pair
    // (`A` Regular then `V` Italic MUST NOT kern across the style change!).
    let line0_runs: &[(FontStyle, &str)] = &[
        (FontStyle::Regular, "AV To fi A"),
        (FontStyle::Italic, "V AV Wa"),
    ];
    // Line 1: Centered kerned text (tests CustomInkCursor centering math).
    let line1_runs: &[(FontStyle, &str)] = &[
        (FontStyle::Regular, "AVAV To "),
        (FontStyle::Italic, "AVWa"),
    ];
    let text0 = builder_text(line0_runs);
    let text1 = builder_text(line1_runs);
    assert!(store.push_line_block(
        &text0,
        FontStyle::Regular,
        TextRole::Body,
        TextAlign::Left,
        true,
        0,
    ));
    assert!(store.push_line_block(
        &text1,
        FontStyle::Regular,
        TextRole::Body,
        TextAlign::Center,
        true,
        0,
    ));
    reader_layout::rebuild_page_index(&mut store);

    let mut fb = Box::new(Framebuffer::new());
    let mut metrics = Box::new(custom_font::MetricCache::new());
    let mut bitmaps = Box::new(custom_font::BitmapCache::new());
    assert!(custom_font::draw_reading_page_body(
        &root,
        &mut fb,
        &store,
        &mut metrics,
        &mut bitmaps,
        store.pages[0],
        |_, _| {},
    ));

    // Build an independent pixel-exact reference using the same kerning rules.
    let page_box = store.page_box();
    let mut baselines = Vec::new();
    ui::reading::for_each_drawable_block(&*store, store.pages[0], |block| {
        baselines.push((block.y, block.indent));
        true
    });
    let mut want = Box::new(Framebuffer::new());
    let measure_runs = |runs: &[(FontStyle, &str)]| -> i16 {
        let mut cursor_fp = 0i32;
        let mut right = 0i16;
        for &(style, run) in runs {
            let mut prev = None;
            for ch in run.chars() {
                let cp = ch as u16;
                if let Some(left) = prev {
                    cursor_fp += expected_kern_fp(style, left, cp) as i32;
                }
                let x = display::font::fixed_round(cursor_fp);
                let w = if ch == ' ' { 0 } else { GLYPH_WIDTH as i16 };
                right = right.max(x + w);
                cursor_fp += (advance(style, ch) as i32) << 4;
                prev = Some(cp);
            }
        }
        right.max(display::font::fixed_ceil(cursor_fp))
    };

    for ((runs, align), (baseline, indent)) in [
        (line0_runs, TextAlign::Left),
        (line1_runs, TextAlign::Center),
    ]
    .into_iter()
    .zip(baselines)
    {
        let width = measure_runs(runs);
        let mut cursor_x = match align {
            TextAlign::Center => {
                let clamped = width.min(page_box.right - page_box.left);
                ((page_box.left + page_box.right - clamped) / 2).max(page_box.left)
            }
            _ => page_box.x_for(TextRole::Body) + indent,
        };
        for &(style, run) in runs {
            let mut cursor_fp = (cursor_x as i32) << 4;
            let mut prev = None;
            let face = face_of(style);
            for ch in run.chars() {
                let cp = ch as u16;
                if let Some(left) = prev {
                    cursor_fp += expected_kern_fp(style, left, cp) as i32;
                }
                let x = display::font::fixed_round(cursor_fp);
                if ch != ' ' {
                    for row in 0..GLYPH_HEIGHT {
                        let bits = glyph_row(face, row);
                        for col in 0..GLYPH_WIDTH as usize {
                            if bits & (0x80 >> col) != 0 {
                                want.set_pixel(
                                    x as usize + col,
                                    (baseline as usize) - GLYPH_HEIGHT + row,
                                    false,
                                );
                            }
                        }
                    }
                }
                cursor_fp += (advance(style, ch) as i32) << 4;
                prev = Some(cp);
            }
            cursor_x = display::font::fixed_round(cursor_fp);
        }
    }

    let differing = (0..fb.frame_height())
        .flat_map(|y| (0..fb.frame_width()).map(move |x| (x, y)))
        .filter(|&(x, y)| fb.pixel(x, y) != want.pixel(x, y))
        .count();
    assert_eq!(differing, 0, "kerned custom draw differs by {differing} px");

    // Verify `for_each_metric` (used by `block_sink` layout) measures the exact
    // same kerned advance as `draw_reading_page_body` and `measure_runs`.
    for (text, runs) in [(&text0, line0_runs), (&text1, line1_runs)] {
        let mut advance_fp = 0i32;
        let mut right = 0i16;
        let mut previous = None;
        custom_font::for_each_metric(
            &root,
            &store,
            &mut metrics,
            FontSize::Medium,
            display::font::FontWeight::Normal,
            FontStyle::Regular,
            &mut previous,
            text,
            |_, _, kern_fp, metric| {
                let metric = metric.expect("metric");
                advance_fp += kern_fp as i32;
                let x = display::font::fixed_round(advance_fp);
                right = right.max(x + metric.x_offset as i16 + metric.width as i16);
                advance_fp += metric.advance_fp as i32;
            },
        );
        let measured = right.max(display::font::fixed_ceil(advance_fp));
        assert_eq!(measured, measure_runs(runs));
    }

    // Verify `kerning_adjust_fp` directly for Regular and Italic.
    assert_eq!(
        custom_font::kerning_adjust_fp(
            &root,
            &store,
            &mut metrics,
            FontSize::Medium,
            display::font::FontWeight::Normal,
            FontStyle::Regular,
            b'A' as u16,
            b'V' as u16,
        ),
        -32
    );
    assert_eq!(
        custom_font::kerning_adjust_fp(
            &root,
            &store,
            &mut metrics,
            FontSize::Medium,
            display::font::FontWeight::Normal,
            FontStyle::Italic,
            b'A' as u16,
            b'V' as u16,
        ),
        -48
    );
    assert_eq!(
        custom_font::kerning_adjust_fp(
            &root,
            &store,
            &mut metrics,
            FontSize::Medium,
            display::font::FontWeight::Normal,
            FontStyle::Regular,
            b'W' as u16,
            b'a' as u16,
        ),
        0
    );
}

#[test]
fn custom_font_draw_while_aborts_cleanly_on_press() {
    let store = store_lines(|text| {
        let style = ui::reading::line_opening_style(text, FontStyle::Regular);
        (text.into(), style)
    });
    let (_, pack) = synthetic_pack();
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir(CACHE_ROOT_DIR).unwrap();
    let xteink = root.open_dir(CACHE_ROOT_DIR).unwrap();
    xteink.make_dir_in_dir(FONT_PACK_DIR).unwrap();
    let fonts = xteink.open_dir(FONT_PACK_DIR).unwrap();
    let file = fonts
        .open_file_in_dir(FONT_PACK_FILE, Mode::ReadWriteCreate)
        .unwrap();
    file.write(&pack).unwrap();
    file.close().unwrap();
    drop(fonts);
    drop(xteink);

    let mut fb = Box::new(Framebuffer::new());
    let mut metrics = Box::new(custom_font::MetricCache::new());
    let mut bitmaps = Box::new(custom_font::BitmapCache::new());
    let mut checks = 0usize;
    let outcome = custom_font::draw_reading_page_body_while(
        &root,
        &mut fb,
        &store,
        &mut metrics,
        &mut bitmaps,
        store.pages[0],
        |_, _| {},
        || {
            checks += 1;
            checks < 3
        },
    );
    assert_eq!(outcome, custom_font::DrawOutcome::Aborted);
    assert_eq!(checks, 3);
}
