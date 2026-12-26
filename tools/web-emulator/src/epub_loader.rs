//! Real EPUB parser, Knuth-Plass paragraph line breaker, and Atkinson-dithered
//! image decoder for the browser emulator.
//!
//! Uses the firmware's own `proto::epub` (ZIP, OPF, CSS, TOC, XHTML),
//! `proto::hyphen` (Liang English patterns), `proto::image` (PNG, baseline and
//! progressive JPEG, Atkinson dithering), and `ui::reading` (page boxes,
//! typography metrics, pagination, and drawing).

use std::collections::HashMap;

use display::fb::{Framebuffer, ImageRows};
use display::font::{style_marker_code, FontStyle, TypeSettings, STYLE_MARKER};
use proto::book::BookId;
use proto::cache::BlockRecord;
use proto::epub::{
    alt_is_initial, for_each_stylesheet_href, image_alt_text, load_epub_package, parse_css,
    parse_epub2_ncx_to_sink, parse_epub3_nav_to_sink, strip_fragment, xhtml_blocks_to_sink,
    CssRules, EpubTocSink, TocError, Token, XhtmlBlockSink, XhtmlError, XmlCursor, ZipArchive,
    ZipInflateScratch, CSS_SCRATCH_BYTES,
};
use proto::hyphen::{word_breaks, Hyphenation, WordBreak, MAX_WORD_BREAKS};
use proto::image::dither::Ditherer;
use proto::image::jpeg::{probe as probe_jpeg, JpegDecoder};
use proto::image::path::resolve_image_path;
use proto::image::png::{probe as probe_png, PngDecoder};
use proto::image::token::{
    encode_image_token, encode_inline_image_token, inline_image_tokens, InlineImageToken,
    IMAGE_TOKEN_MARK, INLINE_IMAGE_TOKEN_BYTES,
};
use proto::image::{LumaSink, SinkError};
use proto::text::{TextAlign, TextRole};
use ui::reading::{
    draw_image_placeholder, effective_align, fit_image, fit_inline_image, fits_inline,
    inline_line_ink_width, is_scene_break_text, justify_extra, justify_inline_extra,
    paragraph_indent, styled_text_ink_width, suppresses_following_indent, word_space_width,
    PageBox, ReaderImage, MAX_HYPHEN_RUN, READER_WRAP_SAFETY,
};

use crate::books::{Block, BookStore, Chapter, MAX_BOOK_BLOCKS};

/// One probed image entry from the EPUB archive.
#[derive(Clone)]
pub struct EpubImageEntry {
    pub zip_path: String,
    pub src_w: u32,
    pub src_h: u32,
    pub is_png: bool,
}

/// Decoded 1-bit Atkinson-dithered bitmap for a specific `(slot, width, height)`.
#[derive(Clone)]
pub struct DecodedImage {
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub bits: Vec<u8>,
}

/// A user-dropped `.epub` file kept in memory so layout changes (margins,
/// orientation, font size, family, spacing, alignment) re-paginate and
/// re-dither cleanly without re-uploading.
pub struct LoadedEpub {
    pub title: String,
    pub author: String,
    pub bytes: Vec<u8>,
    pub images: Vec<EpubImageEntry>,
    pub decoded_cache: HashMap<(u16, u16, u16), Option<DecodedImage>>,
}

impl LoadedEpub {
    /// Validate and parse metadata for a raw `.epub` byte slice.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        let zip = ZipArchive::new(&bytes).map_err(|e| format!("Invalid ZIP archive ({e:?})"))?;

        let mut container_buf = read_zip_entry(&zip, "META-INF/container.xml")
            .ok_or_else(|| "Missing META-INF/container.xml".to_string())?;
        // load_epub_package reads container.xml into container_scratch and OPF into opf_scratch.
        let container_xml =
            std::str::from_utf8(&container_buf).map_err(|_| "container.xml is not valid UTF-8")?;
        let opf_path = find_opf_path(container_xml)
            .ok_or_else(|| "Missing rootfile full-path in container.xml".to_string())?;
        let opf_raw = read_zip_entry(&zip, &opf_path)
            .ok_or_else(|| format!("Missing OPF package {opf_path}"))?;

        let mut opf_scratch = vec![0u8; opf_raw.len().max(4096)];
        let mut opf_arena = vec![0u8; 65_536];
        let pkg = load_epub_package(
            &bytes,
            &mut container_buf,
            &mut opf_scratch,
            &mut opf_arena,
            BookId(0),
            "uploaded.epub",
        )
        .map_err(|e| format!("Failed to parse EPUB package ({e:?})"))?;

        if pkg.spine.is_empty() {
            return Err("EPUB has no readable spine chapters".to_string());
        }

        let title = clean_meta(pkg.meta.title, "Untitled EPUB");
        let author = clean_meta(pkg.meta.author, "");

        Ok(Self {
            title,
            author,
            bytes,
            images: Vec::new(),
            decoded_cache: HashMap::new(),
        })
    }

    /// Parse all spine chapters, CSS stylesheets, TOC, and image placeholders
    /// under `settings` and `portrait`, returning a ready-to-render `BookStore`.
    pub fn build_store(
        &mut self,
        settings: TypeSettings,
        portrait: bool,
    ) -> Result<BookStore, String> {
        let zip = ZipArchive::new(&self.bytes).map_err(|e| format!("Invalid ZIP ({e:?})"))?;

        let mut container_buf = read_zip_entry(&zip, "META-INF/container.xml")
            .ok_or_else(|| "Missing META-INF/container.xml".to_string())?;
        let container_xml =
            std::str::from_utf8(&container_buf).map_err(|_| "Invalid container.xml UTF-8")?;
        let opf_path_owned = find_opf_path(container_xml)
            .ok_or_else(|| "Missing OPF path in container.xml".to_string())?;
        let opf_raw = read_zip_entry(&zip, &opf_path_owned)
            .ok_or_else(|| format!("Missing OPF {opf_path_owned}"))?;

        let mut opf_scratch = vec![0u8; opf_raw.len().max(4096)];
        let mut opf_arena = vec![0u8; 65_536];
        let pkg = load_epub_package(
            &self.bytes,
            &mut container_buf,
            &mut opf_scratch,
            &mut opf_arena,
            BookId(0),
            "uploaded.epub",
        )
        .map_err(|e| format!("Failed to parse EPUB OPF ({e:?})"))?;

        let hyphenation = pkg
            .language
            .map(Hyphenation::for_language)
            .unwrap_or(Hyphenation::EnglishUs);

        // Resolve spine paths relative to the OPF directory.
        let opf_path = pkg.opf_path;
        let mut spine_paths: Vec<String> = Vec::with_capacity(pkg.spine.len());
        for item in pkg.spine.iter() {
            let href = pkg.spine_href(&item);
            spine_paths.push(resolve_zip_path(opf_path, strip_fragment(href)));
        }

        // Parse TOC (EPUB3 nav preferred, else EPUB2 NCX).
        let mut toc_entries: Vec<(String, String)> = Vec::new();
        if let Some(nav_href) = pkg.nav_href {
            let nav_path = resolve_zip_path(opf_path, strip_fragment(nav_href));
            if let Some(raw) = read_zip_entry(&zip, &nav_path) {
                if let Ok(nav_str) = std::str::from_utf8(&raw) {
                    let mut sink = VecTocSink {
                        base_path: nav_path,
                        entries: Vec::new(),
                    };
                    let _ = parse_epub3_nav_to_sink(nav_str, &mut sink);
                    toc_entries = sink.entries;
                }
            }
        }
        if toc_entries.is_empty() {
            if let Some(ncx_href) = pkg.ncx_href {
                let ncx_path = resolve_zip_path(opf_path, strip_fragment(ncx_href));
                if let Some(raw) = read_zip_entry(&zip, &ncx_path) {
                    if let Ok(ncx_str) = std::str::from_utf8(&raw) {
                        let mut sink = VecTocSink {
                            base_path: ncx_path,
                            entries: Vec::new(),
                        };
                        let _ = parse_epub2_ncx_to_sink(ncx_str, &mut sink);
                        toc_entries = sink.entries;
                    }
                }
            }
        }

        // Map spine index -> TOC title (first TOC entry targeting that spine file).
        let mut spine_toc_title: HashMap<usize, String> = HashMap::new();
        for (title, resolved_href) in toc_entries {
            if let Some(idx) = spine_paths.iter().position(|p| p == &resolved_href) {
                spine_toc_title.entry(idx).or_insert(title);
            }
        }

        // Probe image entries lazily on demand into `image_slots`.
        let mut image_slots: Vec<EpubImageEntry> = Vec::new();
        let mut image_slot_by_path: HashMap<String, Option<u16>> = HashMap::new();

        let page_box = PageBox::for_layout(portrait, settings.margins);
        let mut blocks: Vec<Block> = Vec::new();
        let mut chapters: Vec<Chapter> = Vec::new();
        let mut chapter_blocks: Vec<usize> = Vec::new();

        // Cache parsed CSS buffers per stylesheet path to avoid re-inflating shared CSS.
        let mut css_file_cache: HashMap<String, String> = HashMap::new();

        for (spine_idx, spine_path) in spine_paths.iter().enumerate() {
            if blocks.len() >= MAX_BOOK_BLOCKS {
                break;
            }
            let Some(xhtml_bytes) = read_zip_entry(&zip, spine_path) else {
                continue;
            };
            let xhtml = String::from_utf8_lossy(&xhtml_bytes);

            // Load linked CSS rules for this spine item.
            let mut css_scratch = [0u8; CSS_SCRATCH_BYTES * 2];
            let mut css_rules = CssRules::new(&mut css_scratch);
            let mut css_hrefs: Vec<String> = Vec::new();
            for_each_stylesheet_href(xhtml.as_bytes(), |href| {
                css_hrefs.push(resolve_zip_path(spine_path, strip_fragment(href)));
            });
            let mut has_css = false;
            for css_path in &css_hrefs {
                if !css_file_cache.contains_key(css_path) {
                    if let Some(raw) = read_zip_entry(&zip, css_path) {
                        css_file_cache
                            .insert(css_path.clone(), String::from_utf8_lossy(&raw).into_owned());
                    }
                }
                if let Some(css_text) = css_file_cache.get(css_path) {
                    parse_css(css_text, &mut css_rules);
                    has_css = true;
                }
            }

            let start_block = blocks.len();
            let mut sink = EpubBlockSink::new(
                &zip,
                spine_path,
                settings,
                page_box,
                hyphenation,
                &mut image_slots,
                &mut image_slot_by_path,
                &mut blocks,
            );
            let _ = xhtml_blocks_to_sink(
                &xhtml,
                if has_css { Some(&mut css_rules) } else { None },
                &mut sink,
            );
            sink.finish_chapter();

            if blocks.len() > start_block {
                if start_block > 0 {
                    blocks[start_block].page_break_before = true;
                }
                if let Some(toc_title) = spine_toc_title.get(&spine_idx) {
                    chapter_blocks.push(start_block);
                    chapters.push(Chapter {
                        title: toc_title.clone(),
                        start_page: 0,
                    });
                } else if spine_toc_title.is_empty() {
                    // Fallback chapter title from the first heading in this spine or filename.
                    let heading = blocks[start_block..]
                        .iter()
                        .find(|b| matches!(b.record.role, TextRole::Heading1 | TextRole::Heading2))
                        .map(|b| strip_style_markers(&b.text).trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            spine_path
                                .rsplit('/')
                                .next()
                                .unwrap_or(spine_path)
                                .trim_end_matches(".xhtml")
                                .trim_end_matches(".html")
                                .to_string()
                        });
                    chapter_blocks.push(start_block);
                    chapters.push(Chapter {
                        title: heading,
                        start_page: 0,
                    });
                }
            }
        }

        if blocks.is_empty() {
            return Err("No readable text or images found in EPUB".to_string());
        }
        if chapters.is_empty() {
            chapter_blocks.push(0);
            chapters.push(Chapter {
                title: self.title.clone(),
                start_page: 0,
            });
        }

        self.images = image_slots;
        self.decoded_cache.clear();

        Ok(BookStore::from_prewrapped_blocks(
            blocks,
            chapters,
            &chapter_blocks,
            settings,
            portrait,
        ))
    }

    /// Draw a `ReaderImage` onto `fb` using `proto::image` PNG/JPEG decoding
    /// and Atkinson dithering (cached per `(slot, width, height)`).
    pub fn draw_image(&mut self, fb: &mut Framebuffer, image: &ReaderImage<'_>) {
        let Some(slot) = image.slot else {
            draw_image_placeholder(fb, image);
            return;
        };
        let key = (slot, image.width, image.height);
        if !self.decoded_cache.contains_key(&key) {
            let decoded = self.decode_slot(slot, image.width, image.height);
            self.decoded_cache.insert(key, decoded);
        }
        let Some(Some(decoded)) = self.decoded_cache.get(&key) else {
            draw_image_placeholder(fb, image);
            return;
        };
        let x = i32::from(image.x) + i32::from((image.width.saturating_sub(decoded.width)) / 2);
        let y = i32::from(image.y) + i32::from((image.height.saturating_sub(decoded.height)) / 2);
        fb.blit(
            x,
            y,
            ImageRows {
                width: usize::from(decoded.width),
                stride: decoded.stride,
                first_row: 0,
                bits: &decoded.bits,
            },
        );
    }

    fn decode_slot(&self, slot: u16, width: u16, height: u16) -> Option<DecodedImage> {
        let entry = self.images.get(usize::from(slot))?;
        let zip = ZipArchive::new(&self.bytes).ok()?;
        let raw = read_zip_entry(&zip, &entry.zip_path)?;
        if entry.is_png {
            decode_png_dithered(&raw, width, height)
        } else {
            decode_jpeg_dithered(&raw, width, height)
        }
    }
}

struct VecDitherSink<'a> {
    ditherer: Ditherer<'a>,
    packed: Vec<u8>,
    out: Vec<u8>,
    rows: u32,
}

impl LumaSink for VecDitherSink<'_> {
    fn row(&mut self, _y: u32, luma: &[u8]) -> Result<(), SinkError> {
        self.ditherer
            .row(luma, &mut self.packed)
            .map_err(|_| SinkError::Io)?;
        self.out.extend_from_slice(&self.packed);
        self.rows += 1;
        Ok(())
    }
}

fn decode_png_dithered(raw: &[u8], width: u16, height: u16) -> Option<DecodedImage> {
    let w = u32::from(width);
    let h = u32::from(height);
    if w == 0 || h == 0 {
        return None;
    }
    let stride = Ditherer::packed_len(w);
    let mut dither_scratch = vec![0u8; Ditherer::scratch_bytes(w)];
    let ditherer = Ditherer::new(&mut dither_scratch, w).ok()?;
    let mut sink = VecDitherSink {
        ditherer,
        packed: vec![0u8; stride],
        out: Vec::with_capacity(stride * usize::from(height)),
        rows: 0,
    };
    // Generous scratch in WASM so even wide high-res PNGs decode cleanly.
    let mut decoder_scratch = vec![0u8; 256 * 1024];
    let mut inflate = ZipInflateScratch::new();
    let mut decoder = PngDecoder::new(&mut decoder_scratch, w, h).ok()?;
    for chunk in raw.chunks(4096) {
        decoder.feed(inflate.inflater(), chunk, &mut sink).ok()?;
        if decoder.is_complete() {
            break;
        }
    }
    decoder.finish(inflate.inflater(), &mut sink).ok()?;
    if sink.rows != h {
        return None;
    }
    Some(DecodedImage {
        width,
        height,
        stride,
        bits: sink.out,
    })
}

fn decode_jpeg_dithered(raw: &[u8], width: u16, height: u16) -> Option<DecodedImage> {
    let w = u32::from(width);
    let h = u32::from(height);
    if w == 0 || h == 0 {
        return None;
    }
    let stride = Ditherer::packed_len(w);
    let mut dither_scratch = vec![0u8; Ditherer::scratch_bytes(w)];
    let ditherer = Ditherer::new(&mut dither_scratch, w).ok()?;
    let mut sink = VecDitherSink {
        ditherer,
        packed: vec![0u8; stride],
        out: Vec::with_capacity(stride * usize::from(height)),
        rows: 0,
    };
    let mut decoder_scratch = vec![0u8; 256 * 1024];
    // Extra coefficient buffer for progressive JPEGs.
    let mut extra = vec![0u8; 2 * 1024 * 1024];
    let mut decoder = JpegDecoder::with_extra(&mut decoder_scratch, &mut extra, w, h).ok()?;
    for chunk in raw.chunks(4096) {
        decoder.feed(chunk, &mut sink).ok()?;
        if decoder.is_complete() {
            break;
        }
    }
    decoder.finish().ok()?;
    if sink.rows != h {
        return None;
    }
    Some(DecodedImage {
        width,
        height,
        stride,
        bits: sink.out,
    })
}

// ---------------------------------------------------------------------------
// TOC sink & ZIP helpers

struct VecTocSink {
    base_path: String,
    entries: Vec<(String, String)>,
}

impl EpubTocSink for VecTocSink {
    fn push_toc(&mut self, title: &str, href: &str, _level: u8) -> Result<(), TocError> {
        let title = title.trim();
        let target = strip_fragment(href);
        if !title.is_empty() && !target.is_empty() {
            let resolved = resolve_zip_path(&self.base_path, target);
            self.entries.push((title.to_string(), resolved));
        }
        Ok(())
    }
}

fn read_zip_entry(zip: &ZipArchive<'_>, path: &str) -> Option<Vec<u8>> {
    let entry = zip.find(path).ok()?;
    // Cap per-entry inflation at 16 MB for browser safety.
    let size = (entry.uncompressed_size as usize).min(16 * 1024 * 1024);
    let mut buf = vec![0u8; size.max(1)];
    let len = zip.read_entry(entry, &mut buf).ok()?;
    buf.truncate(len);
    Some(buf)
}

fn find_opf_path(container_xml: &str) -> Option<String> {
    let mut cursor = XmlCursor::new(container_xml);
    while let Some(token) = cursor.next_token() {
        let Token::Start(tag) = token else {
            continue;
        };
        let tag_end = tag
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(tag.len());
        let name = &tag[..tag_end];
        let local = name.rsplit(':').next().unwrap_or(name);
        if !local.eq_ignore_ascii_case("rootfile") {
            continue;
        }
        let attrs = &tag[tag_end..];
        if let Some(path) = parse_xml_attr(attrs, "full-path") {
            return Some(path);
        }
    }
    None
}

fn parse_xml_attr(mut attrs: &str, target: &str) -> Option<String> {
    while !attrs.is_empty() {
        attrs = attrs.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if attrs.is_empty() {
            break;
        }
        let name_end = attrs
            .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == '/')
            .unwrap_or(attrs.len());
        let name = &attrs[..name_end];
        attrs = attrs[name_end..].trim_start();
        let Some(after_eq) = attrs.strip_prefix('=') else {
            continue;
        };
        let rest = after_eq.trim_start();
        let Some(quote) = rest.as_bytes().first().copied() else {
            break;
        };
        if quote != b'"' && quote != b'\'' {
            break;
        }
        let body = &rest[1..];
        let Some(end) = body.find(quote as char) else {
            break;
        };
        let value = &body[..end];
        attrs = &body[end + 1..];
        if name.eq_ignore_ascii_case(target) {
            return Some(value.to_string());
        }
    }
    None
}

fn resolve_zip_path(base_file: &str, href: &str) -> String {
    let mut out = [0u8; 512];
    if let Ok(resolved) = resolve_image_path(base_file, href, &mut out) {
        return resolved.to_string();
    }
    // Fallback manual resolution.
    let dir = base_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let href = href.trim_start_matches('/');
    if dir.is_empty() {
        href.to_string()
    } else {
        format!("{dir}/{href}")
    }
}

fn clean_meta(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn strip_style_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            let _ = chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// XHTML -> styled runs -> Knuth-Plass optimal line breaking -> Block records

#[derive(Clone)]
struct StyledSpan {
    style: FontStyle,
    text: String,
    /// An image between the runs of text around it; `text` is then empty.
    image: Option<SpanImage>,
}

/// An image in an open paragraph: inside its line when the paragraph has
/// text, or the block it is alone (`fw::block_sink`).
#[derive(Clone)]
struct SpanImage {
    token: InlineImageToken,
    block: (u16, u16),
    alt: Option<String>,
    drop_cap: bool,
}

struct EpubBlockSink<'a> {
    zip: &'a ZipArchive<'a>,
    chapter_path: &'a str,
    settings: TypeSettings,
    page_box: PageBox,
    hyphenation: Hyphenation,
    image_slots: &'a mut Vec<EpubImageEntry>,
    image_slot_by_path: &'a mut HashMap<String, Option<u16>>,
    blocks: &'a mut Vec<Block>,

    // Open paragraph accumulator
    para_role: TextRole,
    para_align: TextAlign,
    para_no_indent: bool,
    para_spans: Vec<StyledSpan>,
    /// A drop cap floated in a block of its own, for the next paragraph.
    carried: Option<SpanImage>,
}

impl<'a> EpubBlockSink<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        zip: &'a ZipArchive<'a>,
        chapter_path: &'a str,
        settings: TypeSettings,
        page_box: PageBox,
        hyphenation: Hyphenation,
        image_slots: &'a mut Vec<EpubImageEntry>,
        image_slot_by_path: &'a mut HashMap<String, Option<u16>>,
        blocks: &'a mut Vec<Block>,
    ) -> Self {
        Self {
            zip,
            chapter_path,
            settings,
            page_box,
            hyphenation,
            image_slots,
            image_slot_by_path,
            blocks,
            para_role: TextRole::Body,
            para_align: TextAlign::Justify,
            para_no_indent: false,
            para_spans: Vec::new(),
            carried: None,
        }
    }

    fn finish_chapter(&mut self) {
        self.flush_paragraph();
        self.commit_carried();
    }

    /// A drop cap no word follows is the block it would be alone.
    fn commit_carried(&mut self) {
        if let Some(image) = self.carried.take() {
            self.push_span_image_block(&image);
        }
    }

    fn push_span_image_block(&mut self, image: &SpanImage) {
        let (width, height) = image.block;
        self.push_image_block(image.token.slot, width, height, image.alt.as_deref());
    }

    fn paragraph_has_text(&self) -> bool {
        self.para_spans
            .iter()
            .any(|span| has_visible_text(&span.text))
    }

    fn push_paragraph_image(
        &mut self,
        src: &str,
        alt: Option<&str>,
        floated: bool,
    ) -> Result<(), XhtmlError> {
        let Some((slot, block)) = self.probe_image(src) else {
            if !self.paragraph_has_text() {
                self.flush_paragraph();
                self.commit_carried();
                return proto::epub::push_image_placeholder(self, alt);
            }
            // Its alt text stands in the line, in italics.
            let mut buf = [0u8; 160];
            let n = image_alt_text(alt, &mut buf);
            self.para_spans.push(StyledSpan {
                style: FontStyle::Italic,
                text: std::str::from_utf8(&buf[..n]).unwrap_or("").to_string(),
                image: None,
            });
            return Ok(());
        };
        self.commit_carried();
        let entry = &self.image_slots[usize::from(slot)];
        if !fits_inline(entry.src_w, entry.src_h) {
            self.flush_paragraph();
            self.push_image_block(slot, block.0, block.1, alt);
            return Ok(());
        }
        let (width, height) = fit_inline_image(self.page_box.frame_box(), entry.src_w, entry.src_h);
        let drop_cap = floated && self.para_spans.is_empty() && alt.is_some_and(alt_is_initial);
        self.para_spans.push(StyledSpan {
            style: FontStyle::Regular,
            text: String::new(),
            image: Some(SpanImage {
                token: InlineImageToken {
                    slot,
                    width,
                    height,
                },
                block,
                alt: alt.map(str::to_string),
                drop_cap,
            }),
        });
        Ok(())
    }

    fn probe_image(&mut self, src: &str) -> Option<(u16, (u16, u16))> {
        let mut path_buf = [0u8; 512];
        let resolved = resolve_image_path(self.chapter_path, src, &mut path_buf)
            .ok()?
            .to_string();

        let slot = if let Some(&cached) = self.image_slot_by_path.get(&resolved) {
            cached?
        } else {
            let probed = self.probe_zip_image(&resolved);
            let slot_opt = probed.map(|entry| {
                let id = self.image_slots.len() as u16;
                self.image_slots.push(entry);
                id
            });
            self.image_slot_by_path.insert(resolved, slot_opt);
            slot_opt?
        };

        let entry = &self.image_slots[usize::from(slot)];
        let fitted = fit_image(self.page_box.frame_box(), entry.src_w, entry.src_h);
        Some((slot, fitted))
    }

    fn probe_zip_image(&self, zip_path: &str) -> Option<EpubImageEntry> {
        let raw = read_zip_entry(self.zip, zip_path)?;
        if let Ok(info) = probe_png(&raw) {
            return Some(EpubImageEntry {
                zip_path: zip_path.to_string(),
                src_w: info.width,
                src_h: info.height,
                is_png: true,
            });
        }
        if let Ok(info) = probe_jpeg(&raw) {
            return Some(EpubImageEntry {
                zip_path: zip_path.to_string(),
                src_w: info.width,
                src_h: info.height,
                is_png: false,
            });
        }
        None
    }

    fn push_image_block(&mut self, slot: u16, width: u16, height: u16, alt: Option<&str>) {
        let mut alt_buf = [0u8; 160];
        let alt_clean = alt.map(|a| {
            let n = image_alt_text(Some(a), &mut alt_buf);
            std::str::from_utf8(&alt_buf[..n]).unwrap_or("").trim()
        });
        let mut tok_buf = [0u8; 200];
        let Some(token) = encode_image_token(slot, width, alt_clean, &mut tok_buf) else {
            return;
        };
        self.blocks.push(Block {
            record: BlockRecord {
                text_offset: 0,
                text_len: token.len() as u16,
                line_count: 1,
                role: TextRole::Body,
                style: proto::text::FontStyle::Regular,
                align: TextAlign::Center,
                image_height: height,
            },
            text: token.to_string(),
            style: FontStyle::Regular,
            page_break_before: false,
            paragraph_end: true,
            paragraph_start: false,
        });
    }

    fn flush_paragraph(&mut self) {
        if self.para_spans.is_empty() {
            return;
        }
        let spans = core::mem::take(&mut self.para_spans);
        let role = self.para_role;
        let mut align = self.para_align;
        let no_indent = self.para_no_indent;

        // Build plain text check for empty / scene-break detection.
        let mut plain = String::new();
        for s in &spans {
            plain.push_str(&s.text);
        }
        let trimmed_plain = plain.trim();
        if !has_visible_text(trimmed_plain) {
            // Images with no text beside them are blocks, but a lone drop cap
            // waits for the paragraph it opens.
            let mut images: Vec<SpanImage> = spans.into_iter().filter_map(|s| s.image).collect();
            if images.len() == 1 && images[0].drop_cap {
                self.carried = images.pop();
            }
            for image in &images {
                self.push_span_image_block(image);
            }
            return;
        }
        if is_scene_break_text(trimmed_plain) {
            align = TextAlign::Center;
        }

        // Determine first-line indent matching ui::reading::block_first_line_indent.
        let prev_suppresses = self.blocks.last().is_none_or(|prev| {
            prev.record.is_image()
                || suppresses_following_indent(
                    prev.record.role,
                    prev.record.align,
                    &strip_style_markers(&prev.text),
                )
        });
        let first_indent = if role == TextRole::Body
            && !no_indent
            && !matches!(align, TextAlign::Center | TextAlign::Right)
            && !prev_suppresses
        {
            paragraph_indent(self.settings.size)
        } else {
            0
        };

        let left_x = if matches!(align, TextAlign::Center | TextAlign::Right) {
            self.page_box.left
        } else {
            self.page_box.x_for(role)
        };
        let max_width = (self.page_box.right - left_x - READER_WRAP_SAFETY).max(40);

        let justified = matches!(effective_align(align, self.settings), TextAlign::Justify)
            && role == TextRole::Body;

        let lines = break_paragraph_knuth_plass(
            &spans,
            self.settings,
            max_width,
            first_indent,
            justified,
            self.hyphenation,
        );
        let line_count = lines.len();
        for (idx, (line_text, open_style)) in lines.into_iter().enumerate() {
            if self.blocks.len() >= MAX_BOOK_BLOCKS {
                break;
            }
            let is_last = idx + 1 == line_count;
            let tallest = inline_image_tokens(&line_text)
                .map(|token| token.height)
                .max();
            self.blocks.push(Block {
                record: BlockRecord {
                    text_offset: 0,
                    text_len: line_text.len() as u16,
                    line_count: 1,
                    role,
                    style: to_proto_style(open_style),
                    align,
                    image_height: tallest.map_or(0, BlockRecord::inline_image_field),
                },
                text: line_text,
                style: open_style,
                page_break_before: false,
                paragraph_end: is_last,
                paragraph_start: idx == 0 && first_indent > 0,
            });
        }
    }
}

impl XhtmlBlockSink for EpubBlockSink<'_> {
    fn push_block(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
    ) -> Result<(), XhtmlError> {
        self.push_block_with_indent(text, role, style, align, paragraph_end, false)
    }

    fn push_block_with_indent(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        no_indent: bool,
    ) -> Result<(), XhtmlError> {
        let display_style = map_style(style, role);
        // The mark names an image in a line; a book's own never does.
        let mut text = text.replace(IMAGE_TOKEN_MARK, "");
        let mut no_indent = no_indent;
        if self.carried.is_some() && has_visible_text(&text) {
            // The first letter of the word after it, or no drop cap at all.
            let opens = role == TextRole::Body
                && align != TextAlign::Center
                && !is_scene_break_text(text.trim())
                && text.trim_start().starts_with(char::is_alphabetic);
            if opens {
                self.para_spans.clear();
                self.para_spans.push(StyledSpan {
                    style: display_style,
                    text: String::new(),
                    image: self.carried.take(),
                });
                text = text.trim_start().to_string();
                no_indent = true;
            } else {
                self.commit_carried();
            }
        }
        if !self.paragraph_has_text() {
            self.para_role = role;
            self.para_align = align;
            self.para_no_indent = no_indent;
        } else if self.para_role != role || self.para_align != align {
            self.flush_paragraph();
            self.para_role = role;
            self.para_align = align;
            self.para_no_indent = no_indent;
        }
        if !text.is_empty() {
            self.para_spans.push(StyledSpan {
                style: display_style,
                text,
                image: None,
            });
        }
        if paragraph_end {
            self.flush_paragraph();
        }
        Ok(())
    }

    fn push_image(&mut self, src: &str, alt: Option<&str>) -> Result<(), XhtmlError> {
        self.push_paragraph_image(src, alt, false)
    }

    fn push_floated_image(&mut self, src: &str, alt: Option<&str>) -> Result<(), XhtmlError> {
        self.push_paragraph_image(src, alt, true)
    }

    fn wants_inline_images(&self) -> bool {
        true
    }

    fn push_svg_image(&mut self, href: &str) -> Result<(), XhtmlError> {
        if let Some((slot, (w, h))) = self.probe_image(href) {
            self.flush_paragraph();
            self.commit_carried();
            self.push_image_block(slot, w, h, None);
        }
        Ok(())
    }

    fn wants_svg_images(&self) -> bool {
        true
    }
}

/// Whether a run holds anything but whitespace, so that an image in the same
/// paragraph goes inside its line.
fn has_visible_text(text: &str) -> bool {
    text.chars().any(|ch| !ch.is_whitespace())
}

fn map_style(style: proto::text::FontStyle, role: TextRole) -> FontStyle {
    match (role, style) {
        (TextRole::Heading1 | TextRole::Heading2, proto::text::FontStyle::Italic) => {
            FontStyle::BoldItalic
        }
        (TextRole::Heading1 | TextRole::Heading2, _) => FontStyle::Bold,
        (_, proto::text::FontStyle::Regular) => FontStyle::Regular,
        (_, proto::text::FontStyle::Italic) => FontStyle::Italic,
        (_, proto::text::FontStyle::Bold) => FontStyle::Bold,
        (_, proto::text::FontStyle::BoldItalic) => FontStyle::BoldItalic,
    }
}

fn to_proto_style(style: FontStyle) -> proto::text::FontStyle {
    match style {
        FontStyle::Regular => proto::text::FontStyle::Regular,
        FontStyle::Italic => proto::text::FontStyle::Italic,
        FontStyle::Bold => proto::text::FontStyle::Bold,
        FontStyle::BoldItalic => proto::text::FontStyle::BoldItalic,
    }
}

// ---------------------------------------------------------------------------
// Knuth-Plass optimal paragraph line breaking with TeX English hyphenation

#[derive(Clone)]
struct Atom {
    /// Text encoded with inline `STYLE_MARKER` codes whenever style switches.
    text: String,
    opening_style: FontStyle,
    closing_style: FontStyle,
    width: i16,
    /// Space width before this atom if it is not the first atom on a line.
    space_before: i16,
    /// True if this atom ends with an inserted soft hyphen break (adds `-` at EOL).
    trailing_hyphen: bool,
    /// True if breaking right after this atom is inside a hyphenated word.
    is_hyphen_break: bool,
    /// Width of `-` in closing_style if `trailing_hyphen`.
    hyphen_width: i16,
    /// Holds an inline image, so its line justifies by those rules.
    has_image: bool,
}

fn tokenize_paragraph(
    spans: &[StyledSpan],
    settings: TypeSettings,
    hyphenation: Hyphenation,
    allow_hyphenation: bool,
    max_width: i16,
    first_line_limit: i16,
) -> Vec<Atom> {
    // Group contiguous non-ASCII-whitespace characters across adjacent inline
    // style spans into whole words so `<i>foo</i>,` and U+00A0 (`&nbsp;`)
    // stay glued, matching `fw/src/block_sink.rs`.
    // An image is a piece of the word it touches: its token, whole.
    struct WordPiece {
        style: FontStyle,
        text: String,
        image: bool,
    }
    let mut words: Vec<Vec<WordPiece>> = Vec::new();
    let mut current_word: Vec<WordPiece> = Vec::new();

    for span in spans {
        if let Some(image) = &span.image {
            let mut token = [0u8; INLINE_IMAGE_TOKEN_BYTES];
            // The style carries on past an image.
            let style = current_word.last().map_or(span.style, |piece| piece.style);
            current_word.push(WordPiece {
                style,
                text: encode_inline_image_token(image.token, &mut token).to_string(),
                image: true,
            });
            continue;
        }
        let mut piece = String::new();
        for ch in span.text.chars() {
            if ch.is_ascii_whitespace() {
                if !piece.is_empty() {
                    current_word.push(WordPiece {
                        style: span.style,
                        text: core::mem::take(&mut piece),
                        image: false,
                    });
                }
                if !current_word.is_empty() {
                    words.push(core::mem::take(&mut current_word));
                }
            } else {
                piece.push(ch);
            }
        }
        if !piece.is_empty() {
            current_word.push(WordPiece {
                style: span.style,
                text: piece,
                image: false,
            });
        }
    }
    if !current_word.is_empty() {
        words.push(current_word);
    }

    let mut atoms: Vec<Atom> = Vec::new();
    for word in words {
        let chunk_limit = if atoms.is_empty() {
            first_line_limit
        } else {
            max_width
        }
        .max(32);

        // Single-style words can be split at hyphenation points for Knuth-Plass!
        if allow_hyphenation && word.len() == 1 && !word[0].image {
            let style = word[0].style;
            let text = &word[0].text;
            let mut breaks = heapless::Vec::<WordBreak, MAX_WORD_BREAKS>::new();
            word_breaks(text, hyphenation, text.len(), &mut breaks);
            if !breaks.is_empty() {
                let mut pos = 0usize;
                let space_w = word_space_width(settings, style);
                let hyph_w = styled_text_ink_width("-", settings, style);
                for brk in &breaks {
                    if brk.head_end <= pos || brk.tail_start > text.len() {
                        continue;
                    }
                    let slice = &text[pos..brk.head_end];
                    let w = styled_text_ink_width(slice, settings, style);
                    let space = if pos == 0 { space_w } else { 0 };
                    if w + if brk.hyphen { hyph_w } else { 0 } > chunk_limit {
                        push_char_broken_atoms(
                            &mut atoms,
                            &[(style, slice)],
                            settings,
                            space,
                            chunk_limit,
                            brk.hyphen,
                            true,
                            if brk.hyphen { hyph_w } else { 0 },
                        );
                    } else {
                        atoms.push(Atom {
                            text: slice.to_string(),
                            opening_style: style,
                            closing_style: style,
                            width: w,
                            space_before: space,
                            trailing_hyphen: brk.hyphen,
                            is_hyphen_break: true,
                            hyphen_width: if brk.hyphen { hyph_w } else { 0 },
                            has_image: false,
                        });
                    }
                    pos = brk.tail_start;
                }
                if pos < text.len() {
                    let slice = &text[pos..];
                    let w = styled_text_ink_width(slice, settings, style);
                    let space = if pos == 0 { space_w } else { 0 };
                    if w > chunk_limit {
                        push_char_broken_atoms(
                            &mut atoms,
                            &[(style, slice)],
                            settings,
                            space,
                            chunk_limit,
                            false,
                            false,
                            0,
                        );
                    } else {
                        atoms.push(Atom {
                            text: slice.to_string(),
                            opening_style: style,
                            closing_style: style,
                            width: w,
                            space_before: space,
                            trailing_hyphen: false,
                            is_hyphen_break: false,
                            hyphen_width: 0,
                            has_image: false,
                        });
                    }
                }
                continue;
            }
        }

        // Encode multi-style word with inline STYLE_MARKER transitions.
        let opening_style = word[0].style;
        let closing_style = word.last().unwrap().style;
        let mut encoded = String::new();
        let mut cur_style = opening_style;
        for part in &word {
            if part.style != cur_style {
                encoded.push(STYLE_MARKER);
                encoded.push(style_marker_code(part.style));
                cur_style = part.style;
            }
            encoded.push_str(&part.text);
        }
        let has_image = word.iter().any(|piece| piece.image);
        let width = if has_image {
            inline_line_ink_width(&encoded, settings, opening_style)
        } else {
            styled_text_ink_width(&encoded, settings, opening_style)
        };
        let space_before = word_space_width(settings, opening_style);
        if width > chunk_limit && !has_image {
            let slices: Vec<(FontStyle, &str)> =
                word.iter().map(|p| (p.style, p.text.as_str())).collect();
            push_char_broken_atoms(
                &mut atoms,
                &slices,
                settings,
                space_before,
                chunk_limit,
                false,
                false,
                0,
            );
        } else {
            atoms.push(Atom {
                text: encoded,
                opening_style,
                closing_style,
                width,
                space_before,
                trailing_hyphen: false,
                is_hyphen_break: false,
                hyphen_width: 0,
                has_image,
            });
        }
    }
    atoms
}

/// Character-break an unbreakable token wider than `max_width` (such as a long
/// URL) so no single line overflows the right margin.
#[allow(clippy::too_many_arguments)]
fn push_char_broken_atoms(
    atoms: &mut Vec<Atom>,
    parts: &[(FontStyle, &str)],
    settings: TypeSettings,
    first_space_before: i16,
    max_width: i16,
    last_trailing_hyphen: bool,
    last_is_hyphen_break: bool,
    last_hyphen_width: i16,
) {
    let mut chars: Vec<(FontStyle, char)> = Vec::new();
    for &(style, text) in parts {
        for ch in text.chars() {
            chars.push((style, ch));
        }
    }
    if chars.is_empty() {
        return;
    }

    let mut idx = 0usize;
    let mut is_first = true;
    while idx < chars.len() {
        let opening_style = chars[idx].0;
        let mut cur_style = opening_style;
        let mut chunk = String::new();
        let mut chunk_w = 0i16;
        let mut closing_style = opening_style;

        while idx < chars.len() {
            let (st, ch) = chars[idx];
            let mut candidate = chunk.clone();
            if st != cur_style {
                candidate.push(STYLE_MARKER);
                candidate.push(style_marker_code(st));
            }
            candidate.push(ch);
            let w = styled_text_ink_width(&candidate, settings, opening_style);
            if !chunk.is_empty() && w > max_width {
                break;
            }
            chunk = candidate;
            chunk_w = w;
            cur_style = st;
            closing_style = st;
            idx += 1;
        }

        let is_last = idx >= chars.len();
        atoms.push(Atom {
            text: chunk,
            opening_style,
            closing_style,
            width: chunk_w,
            space_before: if is_first { first_space_before } else { 0 },
            trailing_hyphen: is_last && last_trailing_hyphen,
            // Allow breaking between character-split chunks so Knuth-Plass wraps cleanly.
            is_hyphen_break: if is_last { last_is_hyphen_break } else { true },
            hyphen_width: if is_last { last_hyphen_width } else { 0 },
            has_image: false,
        });
        is_first = false;
    }
}

/// Added cost of a justified line the page leaves ragged; a justified one
/// costs some 20,000 at the most its spaces may stretch.
const RAGGED_PENALTY: i64 = 100_000;
/// One under two thirds of the measure reads as a paragraph's end, so several
/// ragged lines are better: the ratio of the firmware's demerits.
const SHORT_PENALTY: i64 = 9 * RAGGED_PENALTY;

fn break_paragraph_knuth_plass(
    spans: &[StyledSpan],
    settings: TypeSettings,
    max_width: i16,
    first_indent: i16,
    justified: bool,
    hyphenation: Hyphenation,
) -> Vec<(String, FontStyle)> {
    let first_line_limit = (max_width - first_indent).max(32);
    let atoms = tokenize_paragraph(
        spans,
        settings,
        hyphenation,
        justified,
        max_width,
        first_line_limit,
    );
    let n = atoms.len();
    if n == 0 {
        return Vec::new();
    }

    // For very long paragraphs (> 250 atoms), slice DP or run O(n * window) DP.
    // Even for 2,000 atoms, since each line holds at most ~35 atoms, inner loop
    // breaks immediately when width exceeds max_width, making total work O(n * 35)!
    const INF: i64 = i64::MAX / 4;
    let mut dp = vec![INF; n + 1];
    let mut prev = vec![0usize; n + 1];
    let mut hyph_run = vec![0u8; n + 1];
    dp[0] = 0;

    for i in 0..n {
        if dp[i] >= INF {
            continue;
        }
        let line_limit = if i == 0 {
            (max_width - first_indent).max(32)
        } else {
            max_width
        };

        let mut width: i32 = 0;
        let mut gaps: usize = 0;
        let mut has_image = false;

        for j in i..n {
            let atom = &atoms[j];
            if j > i {
                width += i32::from(atom.space_before);
                if atom.space_before > 0 {
                    gaps += 1;
                }
            }
            width += i32::from(atom.width);
            has_image |= atom.has_image;

            let line_w = width + i32::from(atom.hyphen_width);
            let is_last_line = j + 1 == n;

            // Cannot break inside a word unless it's a valid hyphen break or end of word.
            let can_break_after =
                is_last_line || atoms[j + 1].space_before > 0 || atom.is_hyphen_break;
            if line_w > i32::from(line_limit) {
                if j == i {
                    // Single overlong atom must still make progress.
                    let cost = dp[i] + 1_000_000;
                    if cost < dp[j + 1] {
                        dp[j + 1] = cost;
                        prev[j + 1] = i;
                        hyph_run[j + 1] = 0;
                    }
                }
                break;
            }
            if !can_break_after {
                continue;
            }

            let slack = i32::from(line_limit) - line_w;
            let mut badness: i64 = if is_last_line {
                // Avoid single-word widow stub on last line when avoidable.
                if j == i && i > 0 && slack > i32::from(line_limit) * 3 / 4 {
                    3_500
                } else {
                    0
                }
            } else if justified {
                let effective_gaps = gaps.max(1) as i64;
                let per_gap = (slack as i64 * 10) / effective_gaps;
                let stretch = per_gap * per_gap + (slack as i64) * 2;
                // A line too loose to stretch is drawn ragged: worse than any
                // the page justifies, as `fw/src/line_window.rs` weighs it.
                let space = word_space_width(settings, atoms[i].opening_style);
                let right = line_limit + READER_WRAP_SAFETY;
                let extra = if has_image {
                    justify_inline_extra(0, line_w as i16, right, gaps)
                } else {
                    justify_extra(0, line_w as i16, right, gaps, space)
                };
                if slack * 3 > i32::from(line_limit) {
                    stretch + SHORT_PENALTY
                } else if slack > 0 && extra.is_none() {
                    stretch + RAGGED_PENALTY
                } else {
                    stretch
                }
            } else {
                // Ragged-right / centered: gentle cubic slack penalty.
                let s = (slack as i64) / 4;
                s * s
            };

            let next_run = if atom.is_hyphen_break && !is_last_line {
                // Penalize hyphenation, and strongly penalize > MAX_HYPHEN_RUN consecutive hyphens.
                let r = hyph_run[i].saturating_add(1);
                badness += if r > MAX_HYPHEN_RUN { 250_000 } else { 4_500 };
                r
            } else {
                0
            };

            let cost = dp[i] + badness + 100;
            if cost < dp[j + 1] {
                dp[j + 1] = cost;
                prev[j + 1] = i;
                hyph_run[j + 1] = next_run;
            }
        }
    }

    // Reconstruct optimal line ranges.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut end = n;
    while end > 0 {
        let start = prev[end];
        if start >= end {
            ranges.push((end - 1, end));
            end -= 1;
        } else {
            ranges.push((start, end));
            end = start;
        }
    }
    ranges.reverse();

    // Assemble each line string with inline STYLE_MARKER codes.
    let mut lines: Vec<(String, FontStyle)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let open_style = atoms[start].opening_style;
        let mut line = String::new();
        let mut cur_style = open_style;
        for (idx, atom) in atoms[start..end].iter().enumerate() {
            if idx > 0 && atom.space_before > 0 {
                line.push(' ');
            }
            if atom.opening_style != cur_style {
                line.push(STYLE_MARKER);
                line.push(style_marker_code(atom.opening_style));
            }
            line.push_str(&atom.text);
            cur_style = atom.closing_style;
        }
        if atoms[end - 1].trailing_hyphen {
            line.push('-');
        }
        lines.push((line, open_style));
    }
    lines
}
