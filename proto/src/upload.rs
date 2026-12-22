//! Allocation-free naming, HTTP routing, and listing helpers for browser-to-SD
//! wireless shelf transfers (books, custom fonts, and OTA firmware images).

use core::fmt::Write;
use heapless::String;

pub const UPLOAD_FILENAME_BYTES: usize = 64;
pub type UploadFilename = String<UPLOAD_FILENAME_BYTES>;
pub type UploadShortName = String<12>;

const EPUB_SUFFIX: &str = ".epub";
const FONT_SUFFIX: &str = ".fnt";
const FIRMWARE_SUFFIX: &str = ".bin";
const MAX_DECODED_BASENAME_BYTES: usize = 256;
const FNV_OFFSET: u32 = 0x811C_9DC5;
const FNV_PRIME: u32 = 0x0100_0193;

/// Parsed wireless shelf HTTP route (sans-IO, borrows directly from the
/// request path slice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShelfRoute<'a> {
    /// Default landing page (`/` or captive probe URL).
    Landing,
    /// Explicit shelf UI (`/shelf`).
    ShelfPage,
    /// Explicit Wi-Fi setup page (`/wifi`).
    WifiSetupPage,
    /// Streamed book catalog listing (`GET /list`).
    ListBooks,
    /// Streamed book upload (`POST /upload?name=...`).
    UploadBook { raw_name: &'a [u8] },
    /// Book removal (`POST /delete?name=...[&root=1]`).
    DeleteBook { raw_name: &'a [u8], in_books: bool },
    /// Streamed custom font pack listing (`GET /fonts`).
    ListFonts,
    /// Streamed custom font pack upload (`POST /font?name=...`).
    UploadFont { raw_name: &'a [u8] },
    /// Custom font pack removal (`POST /font-delete?name=...`).
    DeleteFont { raw_name: &'a [u8] },
    /// Streamed card-root firmware listing (`GET /firmware`).
    ListFirmware,
    /// Streamed firmware image upload (`POST /firmware?name=...`).
    UploadFirmware { raw_name: &'a [u8] },
    /// Card-root firmware image removal (`POST /firmware-delete?name=...`).
    DeleteFirmware { raw_name: &'a [u8] },
    /// Onboarding credential form submission (`POST /save`).
    SaveWifi,
}

/// Route an HTTP method + path slice into a typed [`ShelfRoute`].
pub fn parse_shelf_route<'a>(method: &[u8], path: &'a [u8]) -> ShelfRoute<'a> {
    let base = path.split(|b| *b == b'?').next().unwrap_or(path);
    if method == b"POST" {
        return match base {
            b"/upload" => ShelfRoute::UploadBook {
                raw_name: raw_query_param(path, b"name").unwrap_or(b"book"),
            },
            b"/delete" => ShelfRoute::DeleteBook {
                raw_name: raw_query_param(path, b"name").unwrap_or(b""),
                in_books: !query_has_flag(path, b"root=1"),
            },
            b"/font" => ShelfRoute::UploadFont {
                raw_name: raw_query_param(path, b"name").unwrap_or(b"font"),
            },
            b"/font-delete" => ShelfRoute::DeleteFont {
                raw_name: raw_query_param(path, b"name").unwrap_or(b""),
            },
            b"/firmware" => ShelfRoute::UploadFirmware {
                raw_name: raw_query_param(path, b"name").unwrap_or(b"firmware"),
            },
            b"/firmware-delete" => ShelfRoute::DeleteFirmware {
                raw_name: raw_query_param(path, b"name").unwrap_or(b""),
            },
            b"/save" => ShelfRoute::SaveWifi,
            _ => ShelfRoute::Landing,
        };
    }

    match base {
        b"/list" => ShelfRoute::ListBooks,
        b"/fonts" => ShelfRoute::ListFonts,
        b"/firmware" => ShelfRoute::ListFirmware,
        b"/shelf" => ShelfRoute::ShelfPage,
        b"/wifi" => ShelfRoute::WifiSetupPage,
        _ => ShelfRoute::Landing,
    }
}

/// Extract a raw (undecoded) query parameter value for `key` from `path`.
pub fn raw_query_param<'a>(path: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let query_at = path.iter().position(|byte| *byte == b'?')? + 1;
    path[query_at..]
        .split(|byte| *byte == b'&')
        .find_map(|pair| {
            let rest = pair.strip_prefix(key)?;
            rest.strip_prefix(b"=")
        })
}

fn query_has_flag(path: &[u8], flag: &[u8]) -> bool {
    let Some(query_at) = path.iter().position(|byte| *byte == b'?') else {
        return false;
    };
    path[query_at + 1..]
        .split(|byte| *byte == b'&')
        .any(|pair| pair == flag)
}

/// Turn the percent-encoded browser filename into a portable VFAT long name.
///
/// Path components and the supplied extension are discarded, FAT-invalid
/// characters are replaced, and the result always ends in lowercase `.epub`.
pub fn wireless_epub_filename(client_name: &[u8]) -> UploadFilename {
    sanitize_upload_filename(client_name, EPUB_SUFFIX, "Book")
}

/// Turn the percent-encoded browser filename into a portable VFAT `.fnt` name
/// for `/XTEINK/FONTS/`.
pub fn wireless_font_filename(client_name: &[u8]) -> UploadFilename {
    sanitize_upload_filename(client_name, FONT_SUFFIX, "Font")
}

/// Turn the percent-encoded browser filename into a portable VFAT `.bin` name
/// for card-root firmware images.
///
/// Legacy one-shot boot triggers (`FWUPDATE.BIN` / `FWUPDX3.BIN`) are renamed
/// so an HTTP upload can never trigger an unattended flash on the next boot.
pub fn wireless_firmware_filename(client_name: &[u8]) -> UploadFilename {
    let mut name = sanitize_upload_filename(client_name, FIRMWARE_SUFFIX, "firmware");
    if crate::ota::is_legacy_trigger_alias(name.as_str()) {
        name.clear();
        let _ = name.push_str("uploaded-fw.bin");
    }
    name
}

fn sanitize_upload_filename(
    client_name: &[u8],
    suffix: &str,
    fallback_stem: &str,
) -> UploadFilename {
    let mut basename = [0u8; MAX_DECODED_BASENAME_BYTES];
    let mut basename_len = 0;
    let mut at = 0;
    while at < client_name.len() {
        let byte = if client_name[at] == b'%' && at + 2 < client_name.len() {
            match (
                hex_nibble(client_name[at + 1]),
                hex_nibble(client_name[at + 2]),
            ) {
                (Some(high), Some(low)) => {
                    at += 2;
                    (high << 4) | low
                }
                _ => client_name[at],
            }
        } else {
            client_name[at]
        };
        at += 1;

        if byte == b'/' || byte == b'\\' {
            basename_len = 0;
        } else if basename_len < basename.len() {
            basename[basename_len] = byte;
            basename_len += 1;
        }
    }

    let decoded = match core::str::from_utf8(&basename[..basename_len]) {
        Ok(text) => text,
        Err(error) => core::str::from_utf8(&basename[..error.valid_up_to()]).unwrap_or(""),
    };
    let decoded = decoded.trim_matches(|ch| ch == ' ' || ch == '.');
    let stem = decoded
        .rfind('.')
        .map(|extension_at| &decoded[..extension_at])
        .unwrap_or(decoded)
        .trim_matches(|ch| ch == ' ' || ch == '.');

    let mut out = UploadFilename::new();
    for ch in stem.chars() {
        let ch = if ch.is_control()
            || matches!(ch, '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|')
        {
            '_'
        } else {
            ch
        };
        if out.len() + ch.len_utf8() + suffix.len() > out.capacity() {
            break;
        }
        let _ = out.push(ch);
    }
    while out.ends_with([' ', '.']) {
        out.pop();
    }
    if out.is_empty() {
        let _ = out.push_str(fallback_stem);
    }
    let _ = out.push_str(suffix);
    out
}

/// Build a deterministic, legal 8.3 alias for a long upload filename.
///
/// `probe` is incremented only if that alias is already occupied by another
/// directory entry. The `.EPU` extension keeps the file readable by older
/// MarigoldOS releases if its long-name records are ever damaged.
pub fn upload_short_alias(long_name: &str, probe: u16) -> UploadShortName {
    hashed_short_alias(long_name, probe, "EPU")
}

/// Build a deterministic, legal 8.3 `.FNT` alias for `/XTEINK/FONTS/`.
pub fn upload_font_short_alias(long_name: &str, probe: u16) -> UploadShortName {
    hashed_short_alias(long_name, probe, "FNT")
}

/// Build a deterministic, legal 8.3 `.BIN` alias for card-root firmware.
///
/// Because the stem is 8 hex digits (`0-9A-F`), it can never collide with
/// legacy boot triggers (`FWUPDATE.BIN` / `FWUPDX3.BIN`).
pub fn upload_firmware_short_alias(long_name: &str, probe: u16) -> UploadShortName {
    hashed_short_alias(long_name, probe, "BIN")
}

fn hashed_short_alias(long_name: &str, probe: u16, ext: &str) -> UploadShortName {
    let mut hash = FNV_OFFSET;
    for byte in long_name
        .as_bytes()
        .iter()
        .copied()
        .chain(probe.to_le_bytes())
    {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    let mut out = UploadShortName::new();
    write!(out, "{hash:08X}.{ext}").expect("8.3 alias always fits");
    out
}

/// Validate an existing 8.3 book open-name for deletion (must end in `.EPU`).
pub fn valid_book_short_name(raw: &[u8]) -> Option<UploadShortName> {
    valid_short_name_with_ext(raw, b".EPU")
}

/// Validate an existing 8.3 custom font open-name for deletion (must end in `.FNT`).
pub fn valid_font_short_name(raw: &[u8]) -> Option<UploadShortName> {
    valid_short_name_with_ext(raw, b".FNT")
}

/// Validate an existing 8.3 card-root firmware open-name for deletion (must end
/// in `.BIN` and never name a legacy boot-trigger alias).
pub fn valid_firmware_short_name(raw: &[u8]) -> Option<UploadShortName> {
    let name = valid_short_name_with_ext(raw, b".BIN")?;
    if crate::ota::is_legacy_trigger_alias(name.as_str()) {
        return None;
    }
    Some(name)
}

fn valid_short_name_with_ext(raw: &[u8], expected_ext: &[u8; 4]) -> Option<UploadShortName> {
    let mut decoded = [0u8; 12];
    let mut len = 0usize;
    let mut at = 0usize;
    while at < raw.len() {
        let byte = if raw[at] == b'%' && at + 2 < raw.len() {
            let high = hex_nibble(raw[at + 1])?;
            let low = hex_nibble(raw[at + 2])?;
            at += 2;
            (high << 4) | low
        } else {
            raw[at]
        };
        at += 1;
        if len >= decoded.len() || !byte.is_ascii_graphic() || byte == b'/' || byte == b'\\' {
            return None;
        }
        decoded[len] = byte;
        len += 1;
    }
    if len < 5 || !decoded[len - 4..len].eq_ignore_ascii_case(expected_ext) {
        return None;
    }
    let mut name = UploadShortName::new();
    for &byte in &decoded[..len] {
        let _ = name.push(byte as char);
    }
    Some(name)
}

/// Format one `/list` line (`B|open_name|label\n` or `R|open_name|label\n`) into
/// `out`, replacing any delimiter or newline characters in `label`. Returns
/// `None` if the line does not fit in `out`.
pub fn format_book_list_line(
    in_books_dir: bool,
    open_name: &str,
    label: &str,
    out: &mut [u8],
) -> Option<usize> {
    let open = open_name.as_bytes();
    let label_bytes = label.as_bytes();
    let line_len = 1 + 1 + open.len() + 1 + label_bytes.len() + 1;
    if line_len > out.len() {
        return None;
    }
    let mut at = 0usize;
    out[at] = if in_books_dir { b'B' } else { b'R' };
    at += 1;
    out[at] = b'|';
    at += 1;
    out[at..at + open.len()].copy_from_slice(open);
    at += open.len();
    out[at] = b'|';
    at += 1;
    for &byte in label_bytes {
        out[at] = if matches!(byte, b'|' | b'\r' | b'\n') {
            b' '
        } else {
            byte
        };
        at += 1;
    }
    out[at] = b'\n';
    at += 1;
    Some(at)
}

/// Format one `/fonts` or `/firmware` line (`open_name|display_name|byte_size\n`)
/// into `out`. Returns `None` if the line does not fit in `out`.
pub fn format_asset_list_line(
    open_name: &str,
    display_name: &str,
    byte_size: u32,
    out: &mut [u8],
) -> Option<usize> {
    let mut size_buf = [0u8; 10];
    let size_bytes = format_u32_decimal(byte_size, &mut size_buf);
    let open = open_name.as_bytes();
    let label_bytes = display_name.as_bytes();
    let line_len = open.len() + 1 + label_bytes.len() + 1 + size_bytes.len() + 1;
    if line_len > out.len() {
        return None;
    }
    let mut at = 0usize;
    out[at..at + open.len()].copy_from_slice(open);
    at += open.len();
    out[at] = b'|';
    at += 1;
    for &byte in label_bytes {
        out[at] = if matches!(byte, b'|' | b'\r' | b'\n') {
            b' '
        } else {
            byte
        };
        at += 1;
    }
    out[at] = b'|';
    at += 1;
    out[at..at + size_bytes.len()].copy_from_slice(size_bytes);
    at += size_bytes.len();
    out[at] = b'\n';
    at += 1;
    Some(at)
}

/// Encode an HTTP/1.1 `Transfer-Encoding: chunked` size line (`<hex>\r\n`).
pub fn encode_chunk_header(len: usize, out: &mut [u8; 10]) -> &[u8] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out[8] = b'\r';
    out[9] = b'\n';
    let mut at = 8usize;
    let mut val = len;
    loop {
        at -= 1;
        out[at] = HEX[val & 0xF];
        val >>= 4;
        if val == 0 || at == 0 {
            break;
        }
    }
    &out[at..10]
}

fn format_u32_decimal(mut val: u32, out: &mut [u8; 10]) -> &[u8] {
    let mut at = out.len();
    loop {
        at -= 1;
        out[at] = b'0' + (val % 10) as u8;
        val /= 10;
        if val == 0 {
            break;
        }
    }
    &out[at..]
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_readable_epub_long_name() {
        assert_eq!(
            wireless_epub_filename(b"The%20Left%20Hand%20of%20Darkness.epub"),
            "The Left Hand of Darkness.epub"
        );
        assert_eq!(
            wireless_epub_filename("Märchen 😀.EPUB".as_bytes()),
            "Märchen 😀.epub"
        );
    }

    #[test]
    fn removes_paths_and_sanitizes_fat_characters() {
        assert_eq!(
            wireless_epub_filename(b"..%2Funsafe%3Abook%3F.epub"),
            "unsafe_book_.epub"
        );
        assert_eq!(
            wireless_epub_filename(b"C%3A%5Cfakepath%5CNovel.zip"),
            "Novel.epub"
        );
        assert_eq!(wireless_epub_filename(b"..."), "Book.epub");
    }

    #[test]
    fn truncates_on_a_utf8_boundary_and_keeps_the_suffix() {
        let name =
            wireless_epub_filename("😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀.epub".as_bytes());
        assert!(name.len() <= UPLOAD_FILENAME_BYTES);
        assert!(name.ends_with(EPUB_SUFFIX));
        assert!(core::str::from_utf8(name.as_bytes()).is_ok());
    }

    #[test]
    fn aliases_are_legal_deterministic_and_probeable() {
        let first = upload_short_alias("A Book.epub", 0);
        assert_eq!(first, upload_short_alias("A Book.epub", 0));
        assert_ne!(first, upload_short_alias("A Book.epub", 1));
        assert_eq!(first.len(), 12);
        assert!(first.ends_with(".EPU"));
        assert!(first[..8].bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn sanitizes_font_and_firmware_names_and_blocks_legacy_triggers() {
        assert_eq!(
            wireless_font_filename(b"EB%20Garamond.FNT"),
            "EB Garamond.fnt"
        );
        assert_eq!(wireless_font_filename(b"../bad:font.ttf"), "bad_font.fnt");
        assert_eq!(wireless_font_filename(b"..."), "Font.fnt");

        let font_alias = upload_font_short_alias("EB Garamond.fnt", 0);
        assert_eq!(font_alias.len(), 12);
        assert!(font_alias.ends_with(".FNT"));
        assert_ne!(font_alias, upload_font_short_alias("EB Garamond.fnt", 1));

        assert_eq!(
            wireless_firmware_filename(b"marigold-v0.10.0-x4.bin"),
            "marigold-v0.10.0-x4.bin"
        );
        // Legacy boot triggers are rewritten so HTTP uploads never auto-flash.
        assert_eq!(
            wireless_firmware_filename(b"FWUPDATE.BIN"),
            "uploaded-fw.bin"
        );
        assert_eq!(
            wireless_firmware_filename(b"fwupdx3.bin"),
            "uploaded-fw.bin"
        );

        let fw_alias = upload_firmware_short_alias("marigold-x4.bin", 0);
        assert_eq!(fw_alias.len(), 12);
        assert!(fw_alias.ends_with(".BIN"));
        assert!(!crate::ota::is_legacy_trigger_alias(fw_alias.as_str()));
    }

    #[test]
    fn validates_delete_short_names_strictly_by_extension() {
        assert_eq!(
            valid_book_short_name(b"1234ABCD.EPU").as_deref(),
            Some("1234ABCD.EPU")
        );
        assert_eq!(valid_book_short_name(b"FONT.FNT"), None);
        assert_eq!(valid_book_short_name(b"../A.EPU"), None);

        assert_eq!(
            valid_font_short_name(b"CUSTOM.FNT").as_deref(),
            Some("CUSTOM.FNT")
        );
        assert_eq!(valid_font_short_name(b"BOOK.EPU"), None);

        assert_eq!(
            valid_firmware_short_name(b"3A7F12C0.BIN").as_deref(),
            Some("3A7F12C0.BIN")
        );
        assert_eq!(valid_firmware_short_name(b"FWUPDATE.BIN"), None);
        assert_eq!(valid_firmware_short_name(b"fwupdx3.bin"), None);
        assert_eq!(valid_firmware_short_name(b"BOOK.EPU"), None);
    }

    #[test]
    fn parses_all_shelf_and_portal_routes() {
        assert_eq!(parse_shelf_route(b"GET", b"/"), ShelfRoute::Landing);
        assert_eq!(parse_shelf_route(b"GET", b"/shelf"), ShelfRoute::ShelfPage);
        assert_eq!(
            parse_shelf_route(b"GET", b"/wifi"),
            ShelfRoute::WifiSetupPage
        );
        assert_eq!(parse_shelf_route(b"GET", b"/list"), ShelfRoute::ListBooks);
        assert_eq!(parse_shelf_route(b"GET", b"/fonts"), ShelfRoute::ListFonts);
        assert_eq!(
            parse_shelf_route(b"GET", b"/firmware"),
            ShelfRoute::ListFirmware
        );
        assert_eq!(
            parse_shelf_route(b"POST", b"/upload?name=Dune.epub"),
            ShelfRoute::UploadBook {
                raw_name: b"Dune.epub"
            }
        );
        assert_eq!(
            parse_shelf_route(b"POST", b"/delete?name=DUNE.EPU&root=1"),
            ShelfRoute::DeleteBook {
                raw_name: b"DUNE.EPU",
                in_books: false
            }
        );
        assert_eq!(
            parse_shelf_route(b"POST", b"/font?name=Literata.fnt"),
            ShelfRoute::UploadFont {
                raw_name: b"Literata.fnt"
            }
        );
        assert_eq!(
            parse_shelf_route(b"POST", b"/font-delete?name=ABCD1234.FNT"),
            ShelfRoute::DeleteFont {
                raw_name: b"ABCD1234.FNT"
            }
        );
        assert_eq!(
            parse_shelf_route(b"POST", b"/firmware?name=marigold-x3.bin"),
            ShelfRoute::UploadFirmware {
                raw_name: b"marigold-x3.bin"
            }
        );
        assert_eq!(
            parse_shelf_route(b"POST", b"/firmware-delete?name=ABCD1234.BIN"),
            ShelfRoute::DeleteFirmware {
                raw_name: b"ABCD1234.BIN"
            }
        );
        assert_eq!(parse_shelf_route(b"POST", b"/save"), ShelfRoute::SaveWifi);
    }

    #[test]
    fn formats_streamed_list_lines_and_chunk_headers() {
        let mut buf = [0u8; 64];
        let n = format_book_list_line(true, "12345678.EPU", "A|B\nTitle", &mut buf).unwrap();
        assert_eq!(&buf[..n], b"B|12345678.EPU|A B Title\n");

        let n = format_book_list_line(false, "ROOT.EPU", "Root Book", &mut buf).unwrap();
        assert_eq!(&buf[..n], b"R|ROOT.EPU|Root Book\n");
        assert_eq!(
            format_book_list_line(true, "12345678.EPU", "Title", &mut buf[..5]),
            None
        );

        let n = format_asset_list_line("ABCD1234.FNT", "EB Garamond", 245_760, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"ABCD1234.FNT|EB Garamond|245760\n");

        let mut hdr = [0u8; 10];
        assert_eq!(encode_chunk_header(0, &mut hdr), b"0\r\n");
        assert_eq!(encode_chunk_header(15, &mut hdr), b"f\r\n");
        assert_eq!(encode_chunk_header(4096, &mut hdr), b"1000\r\n");
    }
}
