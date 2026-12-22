use crate::reader_store::{derive_catalog_label, source_hash, ReaderStore, LIBRARY_WINDOW};
use embedded_sdmmc::{Directory, File, LfnBuffer, Mode, TimeSource};
use heapless::String;

pub(crate) const CATALOG_ROOT_DIR: &str = "XTEINK";
pub(crate) const CATALOG_FILE: &str = "CATALOG.BIN";
pub(crate) const CATALOG_MAGIC: &[u8; 4] = b"X4CT";
/// v3 widened the on-disk book count from a single byte to a `u16` at
/// `header[5..7]`, so the catalog (and the streamed Library list) is bounded by
/// the card, not 255. v4 rebuilds stale records written before long filenames
/// were safely bounded: those records could contain only `/`. An older catalog
/// fails the version check and is rebuilt by a fresh scan -- no migration code
/// needed. v5 adds a fingerprint of the scanned book set at `header[8..12]`, so
/// boot notices books added or removed with a computer and rescans. v6 stores
/// the resolved display title at `record[92..156]` so Library windows and
/// active entries read straight from `CATALOG.BIN` with zero per-book cache or
/// label directory probing.
pub(crate) const CATALOG_VERSION: u8 = 6;
pub(crate) const CATALOG_HEADER_BYTES: usize = 12;
pub(crate) const CATALOG_RECORD_BYTES: usize = 156;
pub(crate) const CATALOG_TITLE_OFFSET: usize = 92;
pub(crate) const CATALOG_TITLE_BYTES: usize = 64;

/// Books staged in RAM per pass of the multi-pass scan write. embedded-sdmmc
/// forbids writing to a file while a directory iteration holds its lock, so the
/// catalog cannot be streamed out during the walk; instead each pass collects
/// this many records into a stack batch, resolves any already-cached titles,
/// and appends them after the walk returns. 24 * 156 = 3,744 B on stack (under
/// the previous v5 batch size of 48 * 92 = 4,416 B).
const SCAN_BATCH: usize = 24;

/// One catalog record decoded into owned fields, so it outlives the file handle
/// it was read through.
pub(crate) struct CatalogRecord {
    pub(crate) display_name: String<64>,
    pub(crate) open_name: String<16>,
    pub(crate) cached_title: String<64>,
    pub(crate) in_books_dir: bool,
    pub(crate) byte_size: u32,
    pub(crate) source_hash: u32,
}

impl CatalogRecord {
    pub(crate) fn label_override(&self) -> Option<&str> {
        (!self.cached_title.is_empty()).then_some(self.cached_title.as_str())
    }
}

/// Order-sensitive fingerprint of the book set a walk visits: any added,
/// removed, renamed, or resized EPUB changes it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LibraryFingerprint {
    count: usize,
    hash: u32,
}

impl LibraryFingerprint {
    const fn new() -> Self {
        Self {
            count: 0,
            hash: 0x811c_9dc5,
        }
    }

    fn add(&mut self, display_path: &str, byte_size: u32) {
        for byte in display_path
            .as_bytes()
            .iter()
            .chain(byte_size.to_le_bytes().iter())
        {
            self.hash = (self.hash ^ *byte as u32).wrapping_mul(0x0100_0193);
        }
        self.count += 1;
    }
}

/// Whether CATALOG.BIN still describes the card's books.
pub(crate) fn catalog_matches_card<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(stored) = read_catalog_fingerprint(root) else {
        return false;
    };
    let mut current = LibraryFingerprint::new();
    if walk_epubs(root, &mut |path, _, _, size| current.add(path, size)).is_err() {
        return false;
    }
    let matches = (current.count.min(u16::MAX as usize) as u16, current.hash) == stored;
    if !matches {
        esp_println::println!("sd: catalog stale; books changed on the card");
    }
    matches
}

fn read_catalog_fingerprint<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<(u16, u32), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_catalog_file(root, |file, count| {
        file.seek_from_start(8).map_err(|_| ())?;
        let mut hash = [0u8; 4];
        read_exact_file(file, &mut hash)?;
        Ok((count, u32::from_le_bytes(hash)))
    })
}

/// Walk both book locations (card root and `/BOOKS`), invoking `visit` with
/// each EPUB's `(display_path, open_name, in_books_dir, byte_size)`.
fn walk_epubs<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    visit: &mut impl FnMut(&str, &str, bool, u32),
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    collect_epubs(root, "/", false, visit)?;
    if let Ok(books) = root.open_dir("BOOKS") {
        collect_epubs(&books, "/books/", true, visit)?;
    }
    Ok(())
}

/// Write CATALOG.BIN from the card without ever holding the whole library in
/// RAM. embedded-sdmmc locks the volume across a directory walk, so records
/// cannot be written mid-iteration; instead one walk counts the books (for the
/// header), then each later walk stages the next `SCAN_BATCH` records into a
/// stack buffer, resolves any cached EPUB title or legacy upload label once
/// per book, and appends them once the walk has returned. Returns the book
/// count actually written.
pub(crate) fn write_catalog_streaming<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<u16, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let xteink = open_or_make_dir(root, CATALOG_ROOT_DIR)?;
    let file = xteink
        .open_file_in_dir(CATALOG_FILE, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;

    let mut fingerprint = LibraryFingerprint::new();
    walk_epubs(root, &mut |path, _, _, size| fingerprint.add(path, size))?;
    let counted = fingerprint.count;
    let count = counted.min(u16::MAX as usize) as u16;

    let mut header = [0u8; CATALOG_HEADER_BYTES];
    header[..4].copy_from_slice(CATALOG_MAGIC);
    // Version zero is never accepted by readers; the valid version byte is
    // the final commit after every record is durable.
    header[4] = 0;
    // Keep the header deliberately invalid while records are being written.
    // For a non-empty partial file, count=0 cannot agree with its length.
    // The real count is committed only after every directory pass succeeded.
    header[5..7].copy_from_slice(&0u16.to_le_bytes());
    file.write(&header).map_err(|_| ())?;

    let total = count as usize;
    let mut cursor = 0usize;
    while cursor < total {
        let mut batch = [[0u8; CATALOG_RECORD_BYTES]; SCAN_BATCH];
        let mut batch_len = 0usize;
        let mut seen = 0usize;
        {
            let mut collect = |path: &str, open_name: &str, in_books_dir: bool, byte_size: u32| {
                if seen >= cursor && batch_len < SCAN_BATCH {
                    encode_record(
                        &mut batch[batch_len],
                        path,
                        open_name,
                        in_books_dir,
                        byte_size,
                        None,
                    );
                    batch_len += 1;
                }
                seen += 1;
            };
            walk_epubs(root, &mut collect)?;
        }
        let expected = SCAN_BATCH.min(total - cursor);
        if batch_len != expected || seen < total {
            return Err(());
        }
        populate_batch_titles(&xteink, &mut batch[..batch_len]);
        for record in &batch[..batch_len] {
            file.write(record).map_err(|_| ())?;
        }
        cursor += batch_len;
    }
    if cursor != total {
        return Err(());
    }
    header[4] = CATALOG_VERSION;
    header[5..7].copy_from_slice(&count.to_le_bytes());
    header[8..12].copy_from_slice(&fingerprint.hash.to_le_bytes());
    file.seek_from_start(0).map_err(|_| ())?;
    file.write(&header).map_err(|_| ())?;
    Ok(count)
}

/// Populate `record[92..156]` for a scan batch from any already-cached EPUB
/// index (`XTEINK/CACHE2/<key>/BOOK*.BIN`) or legacy upload label
/// (`XTEINK/LABELS/<stem>.TXT`). Opens `CACHE2` and `LABELS` at most once per
/// batch and stays within 4 simultaneous directory handles (`root`, `xteink`,
/// `cache2`, `<key>`).
fn populate_batch_titles<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    xteink: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    batch: &mut [[u8; CATALOG_RECORD_BYTES]],
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut title = String::<64>::new();
    if let Ok(cache) = xteink.open_dir(proto::cache::CACHE_V2_DIR) {
        for record in batch.iter_mut() {
            let display_name = fixed_str(&record[12..76]);
            let byte_size = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
            let source_hash = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
            let key = proto::cache::cache_key_for(display_name, byte_size);
            title.clear();
            if crate::reader_cache_files::read_cached_book_title_in(
                &cache,
                key.as_str(),
                (source_hash, byte_size),
                &mut title,
            ) {
                copy_fixed_str(title.as_str(), &mut record[CATALOG_TITLE_OFFSET..]);
            }
        }
    }
    if let Ok(labels) = xteink.open_dir("LABELS") {
        for record in batch.iter_mut() {
            if record[CATALOG_TITLE_OFFSET] != 0 {
                continue;
            }
            let open_name = fixed_str(&record[76..92]);
            title.clear();
            if crate::reader_cache_files::read_upload_label_in(&labels, open_name, &mut title) {
                copy_fixed_str(title.as_str(), &mut record[CATALOG_TITLE_OFFSET..]);
            }
        }
    }
}

/// Update one catalog record's cached display title in place inside
/// `XTEINK/CATALOG.BIN`. Verifies the header, record count, and book identity
/// before writing, and skips the write entirely when the stored title already
/// matches. Returns `true` when `CATALOG.BIN` now holds `title` for this book.
pub(crate) fn update_catalog_title_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: usize,
    source_identity: (u32, u32),
    title: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if title.is_empty() {
        return false;
    }
    let Ok(xteink) = root.open_dir(CATALOG_ROOT_DIR) else {
        return false;
    };
    let Ok(file) = xteink.open_file_in_dir(CATALOG_FILE, Mode::ReadWriteAppend) else {
        return false;
    };
    if file.seek_from_start(0).is_err() {
        return false;
    }
    let Some(count) = validate_catalog_header(&file) else {
        return false;
    };
    if index >= count as usize {
        return false;
    }
    if seek_to_record(&file, index).is_err() {
        return false;
    }
    let mut record = [0u8; CATALOG_RECORD_BYTES];
    if read_exact_file(&file, &mut record).is_err() {
        return false;
    }
    let rh = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
    let rs = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
    if (rh, rs) != source_identity {
        return false;
    }
    let mut encoded = [0u8; CATALOG_TITLE_BYTES];
    copy_fixed_str(title, &mut encoded);
    if record[CATALOG_TITLE_OFFSET..] == encoded {
        return true;
    }
    let title_offset =
        (CATALOG_HEADER_BYTES + index * CATALOG_RECORD_BYTES + CATALOG_TITLE_OFFSET) as u32;
    if file.seek_from_start(title_offset).is_err() {
        return false;
    }
    file.write(&encoded).is_ok()
}

fn validate_catalog_header<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Option<u16>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut header = [0u8; CATALOG_HEADER_BYTES];
    read_exact_file(file, &mut header).ok()?;
    if &header[..4] != CATALOG_MAGIC || header[4] != CATALOG_VERSION {
        return None;
    }
    let count = u16::from_le_bytes([header[5], header[6]]);
    let expected_len =
        CATALOG_HEADER_BYTES.checked_add((count as usize).saturating_mul(CATALOG_RECORD_BYTES))?;
    if file.length() as usize != expected_len {
        return None;
    }
    Some(count)
}

/// Open CATALOG.BIN read-only, validate its header, and hand the file plus its
/// book count to `f`. Keeps the directory and file handles alive across the
/// call so the borrowed `File` stays valid.
pub(crate) fn with_catalog_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
    R,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    f: impl FnOnce(&File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, u16) -> Result<R, ()>,
) -> Result<R, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let xteink = root.open_dir(CATALOG_ROOT_DIR).map_err(|_| ())?;
    let file = xteink
        .open_file_in_dir(CATALOG_FILE, Mode::ReadOnly)
        .map_err(|_| ())?;
    let count = validate_catalog_header(&file).ok_or(())?;
    f(&file, count)
}

/// Open `CATALOG.BIN` once to validate its count, resolve an optional saved
/// book `(source_hash, byte_size, hint)` to its catalog index, and stage the
/// active entry (or record 0 when nothing matched and the catalog is
/// non-empty). Used by single-session boot/wake restore to avoid opening
/// `CATALOG.BIN` three separate times.
pub(crate) fn load_catalog_and_resolve_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
    identity: Option<(u32, u32, Option<u16>)>,
) -> Result<Option<u16>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_catalog_file(root, |file, count| {
        library.set_catalog_total(count);
        library.begin_window(0);
        if count == 0 {
            return Ok(None);
        }
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        if let Some((source_hash, byte_size, hint)) = identity {
            if !(source_hash == 0 && byte_size == 0) {
                if let Some(h) = hint {
                    if (h as usize) < count as usize
                        && seek_to_record(file, h as usize).is_ok()
                        && read_exact_file(file, &mut record).is_ok()
                    {
                        let rh = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
                        let rs = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
                        if rh == source_hash && rs == byte_size {
                            let decoded = decode_record(&record);
                            library.set_active_entry(
                                h as usize,
                                decoded.display_name.as_str(),
                                decoded.open_name.as_str(),
                                decoded.in_books_dir,
                                decoded.byte_size,
                                decoded.source_hash,
                                decoded.label_override(),
                            );
                            return Ok(Some(h));
                        }
                    }
                }
                seek_to_record(file, 0)?;
                for index in 0..count as usize {
                    read_exact_file(file, &mut record)?;
                    let rh = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
                    let rs = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
                    if rh == source_hash && rs == byte_size {
                        let decoded = decode_record(&record);
                        library.set_active_entry(
                            index,
                            decoded.display_name.as_str(),
                            decoded.open_name.as_str(),
                            decoded.in_books_dir,
                            decoded.byte_size,
                            decoded.source_hash,
                            decoded.label_override(),
                        );
                        return Ok(Some(index as u16));
                    }
                }
            }
        }
        // Nothing restored matched: stage record 0 for the Home title page.
        seek_to_record(file, 0)?;
        read_exact_file(file, &mut record)?;
        let decoded = decode_record(&record);
        library.set_active_entry(
            0,
            decoded.display_name.as_str(),
            decoded.open_name.as_str(),
            decoded.in_books_dir,
            decoded.byte_size,
            decoded.source_hash,
            decoded.label_override(),
        );
        Ok(None)
    })
}

/// Load the list window `[start, start+LIBRARY_WINDOW)` straight from
/// `CATALOG.BIN` in 1 open + 1 seek + sequential reads (zero per-row cache or
/// label directory probing).
pub(crate) fn read_catalog_window_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
    start: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_catalog_file(root, |file, count| {
        library.set_catalog_total(count);
        library.begin_window(start);
        if start >= count as usize {
            return Ok(());
        }
        seek_to_record(file, start)?;
        let take = LIBRARY_WINDOW.min(count as usize - start);
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        for _ in 0..take {
            read_exact_file(file, &mut record)?;
            let decoded = decode_record(&record);
            library.push_window_entry(
                decoded.display_name.as_str(),
                decoded.open_name.as_str(),
                decoded.in_books_dir,
                decoded.byte_size,
                decoded.source_hash,
                decoded.label_override(),
            );
        }
        Ok(())
    })
}

/// Read a single catalog record by absolute index straight from `CATALOG.BIN`.
pub(crate) fn read_catalog_record_at<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: usize,
) -> Option<CatalogRecord>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_catalog_file(root, |file, count| {
        if index >= count as usize {
            return Err(());
        }
        seek_to_record(file, index)?;
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        read_exact_file(file, &mut record)?;
        Ok(decode_record(&record))
    })
    .ok()
}

/// Stage `index` as the active entry from an already-open SD root.
pub(crate) fn load_active_entry_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
    index: usize,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if library.active_index() == Some(index) {
        return true;
    }
    let Some(record) = read_catalog_record_at(root, index) else {
        return false;
    };
    library.set_active_entry(
        index,
        record.display_name.as_str(),
        record.open_name.as_str(),
        record.in_books_dir,
        record.byte_size,
        record.source_hash,
        record.label_override(),
    );
    true
}

/// Find the catalog index of the book with the given (path-hash, byte-size).
/// Tries `hint` (last-known index) first so an unchanged catalog resolves in
/// one read; only a miss streams the whole file.
pub(crate) fn find_in_catalog<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source_hash: u32,
    byte_size: u32,
    hint: Option<u16>,
) -> Option<u16>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if source_hash == 0 && byte_size == 0 {
        return None;
    }
    with_catalog_file(root, |file, count| {
        if let Some(h) = hint {
            if (h as usize) < count as usize {
                if let Ok((rh, rs)) = record_identity(file, h as usize) {
                    if rh == source_hash && rs == byte_size {
                        return Ok(Some(h));
                    }
                }
            }
        }
        seek_to_record(file, 0)?;
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        for index in 0..count as usize {
            read_exact_file(file, &mut record)?;
            let rh = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
            let rs = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
            if rh == source_hash && rs == byte_size {
                return Ok(Some(index as u16));
            }
        }
        Ok(None)
    })
    .ok()
    .flatten()
}

fn record_identity<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: usize,
) -> Result<(u32, u32), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    seek_to_record(file, index)?;
    let mut record = [0u8; CATALOG_RECORD_BYTES];
    read_exact_file(file, &mut record)?;
    Ok((
        u32::from_le_bytes([record[8], record[9], record[10], record[11]]),
        u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
    ))
}

pub(crate) fn seek_to_record<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let offset = (CATALOG_HEADER_BYTES + index * CATALOG_RECORD_BYTES) as u32;
    file.seek_from_start(offset).map_err(|_| ())
}

fn encode_record(
    record: &mut [u8; CATALOG_RECORD_BYTES],
    display_name: &str,
    open_name: &str,
    in_books_dir: bool,
    byte_size: u32,
    cached_title: Option<&str>,
) {
    record.fill(0);
    record[0] = in_books_dir as u8;
    record[4..8].copy_from_slice(&byte_size.to_le_bytes());
    record[8..12].copy_from_slice(&source_hash(display_name, byte_size).to_le_bytes());
    copy_fixed_str(display_name, &mut record[12..76]);
    copy_fixed(open_name.as_bytes(), &mut record[76..92]);
    if let Some(title) = cached_title {
        copy_fixed_str(title, &mut record[CATALOG_TITLE_OFFSET..]);
    }
}

pub(crate) fn decode_record(record: &[u8; CATALOG_RECORD_BYTES]) -> CatalogRecord {
    let mut display_name = String::<64>::new();
    let _ = display_name.push_str(fixed_str(&record[12..76]));
    let mut open_name = String::<16>::new();
    let _ = open_name.push_str(fixed_str(&record[76..92]));
    let mut cached_title = String::<64>::new();
    let _ = cached_title.push_str(fixed_str(&record[CATALOG_TITLE_OFFSET..]));
    CatalogRecord {
        display_name,
        open_name,
        cached_title,
        in_books_dir: record[0] != 0,
        byte_size: u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
        source_hash: u32::from_le_bytes([record[8], record[9], record[10], record[11]]),
    }
}

/// Delete the caches of books no longer on the card.
pub(crate) fn sweep_orphan_caches<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use core::fmt::Write;
    const SWEEP_BATCH: usize = 48;
    const SWEEP_MAX_ROUNDS: usize = 16;
    let mut kept = 0usize;
    let mut swept = 0u32;
    for _ in 0..SWEEP_MAX_ROUNDS {
        let mut keys: heapless::Vec<String<8>, SWEEP_BATCH> = heapless::Vec::new();
        let Ok(xteink) = root.open_dir(proto::cache::CACHE_ROOT_DIR) else {
            return;
        };
        let Ok(cache) = xteink.open_dir(proto::cache::CACHE_V2_DIR) else {
            return;
        };
        let mut seen = 0usize;
        let _ = cache.iterate_dir(|entry| {
            if !entry.attributes.is_directory() {
                return;
            }
            let mut name = String::<8>::new();
            let _ = write!(name, "{}", entry.name);
            if name.is_empty() || name.as_str() == "." || name.as_str() == ".." {
                return;
            }
            seen += 1;
            if seen > kept {
                let _ = keys.push(name);
            }
        });
        drop(cache);
        drop(xteink);
        if keys.is_empty() {
            break;
        }
        let mut live = [false; SWEEP_BATCH];
        if mark_live_cache_keys(root, &keys, &mut live).is_err() {
            return;
        }
        for (key, is_live) in keys.iter().zip(live) {
            if !is_live && crate::reader_cache_files::empty_cache_dir(root, key.as_str()) {
                swept += 1;
            } else {
                kept += 1;
            }
        }
        if keys.len() < SWEEP_BATCH {
            break;
        }
    }
    if swept > 0 {
        esp_println::println!("cache: swept {} orphan cache(s)", swept);
    }
}

fn mark_live_cache_keys<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    keys: &[String<8>],
    live: &mut [bool],
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_catalog_file(root, |file, count| {
        seek_to_record(file, 0)?;
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        for _ in 0..count as usize {
            read_exact_file(file, &mut record)?;
            let book = decode_record(&record);
            let key = proto::cache::cache_key_for(book.display_name.as_str(), book.byte_size);
            for (candidate, is_live) in keys.iter().zip(live.iter_mut()) {
                if candidate.as_str().eq_ignore_ascii_case(key.as_str()) {
                    *is_live = true;
                }
            }
        }
        Ok(())
    })
}

/// Stream the whole catalog into the browser shelf buffer as
/// `flag|open_name|label` lines (B = /BOOKS, R = card root).
pub(crate) fn write_catalog_listing_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    out: &mut [u8],
) -> Result<usize, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    with_catalog_file(root, |file, count| {
        seek_to_record(file, 0)?;
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        let mut at = 0usize;
        for _ in 0..count as usize {
            if read_exact_file(file, &mut record).is_err() {
                break;
            }
            let decoded = decode_record(&record);
            let mut label = String::<64>::new();
            if !decoded.cached_title.is_empty() {
                for ch in decoded.cached_title.chars() {
                    let ch = match ch {
                        '|' | '\r' | '\n' => ' ',
                        other => other,
                    };
                    if label.push(ch).is_err() {
                        break;
                    }
                }
            } else {
                derive_catalog_label(
                    decoded.display_name.as_str(),
                    decoded.open_name.as_str(),
                    &mut label,
                );
            }
            let open_name = decoded.open_name.as_bytes();
            let line_len = 1 + 1 + open_name.len() + 1 + label.len() + 1;
            if at + line_len > out.len() {
                break;
            }
            out[at] = if decoded.in_books_dir { b'B' } else { b'R' };
            at += 1;
            out[at] = b'|';
            at += 1;
            out[at..at + open_name.len()].copy_from_slice(open_name);
            at += open_name.len();
            out[at] = b'|';
            at += 1;
            out[at..at + label.len()].copy_from_slice(label.as_bytes());
            at += label.len();
            out[at] = b'\n';
            at += 1;
        }
        Ok(at)
    })
}

fn open_or_make_dir<
    'a,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    parent: &'a Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match parent.open_dir(name) {
        Ok(dir) => Ok(dir),
        Err(_) => {
            let _ = parent.make_dir_in_dir(name);
            parent.open_dir(name).map_err(|_| ())
        }
    }
}

pub(crate) fn read_exact_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    mut out: &mut [u8],
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    while !out.is_empty() {
        let read = file.read(out).map_err(|_| ())?;
        if read == 0 {
            return Err(());
        }
        let tmp = out;
        out = &mut tmp[read..];
    }
    Ok(())
}

fn copy_fixed(src: &[u8], dst: &mut [u8]) {
    let len = src.len().min(dst.len());
    dst[..len].copy_from_slice(&src[..len]);
}

/// Copy UTF-8 text into a fixed NUL-padded field without splitting a multi-byte
/// code point.
fn copy_fixed_str(text: &str, dst: &mut [u8]) {
    let mut len = 0usize;
    for ch in text.chars() {
        let ch_len = ch.len_utf8();
        if len + ch_len > dst.len() {
            break;
        }
        len += ch_len;
    }
    dst[..len].copy_from_slice(&text.as_bytes()[..len]);
    dst[len..].fill(0);
}

fn fixed_str(bytes: &[u8]) -> &str {
    let len = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    core::str::from_utf8(&bytes[..len]).unwrap_or("")
}

fn collect_epubs<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    dir: &embedded_sdmmc::Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    prefix: &str,
    in_books_dir: bool,
    visit: &mut impl FnMut(&str, &str, bool, u32),
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut lfn_storage = [0u8; 192];
    let mut lfn_buffer = LfnBuffer::new(&mut lfn_storage);
    dir.iterate_dir_lfn(&mut lfn_buffer, |entry, long_name| {
        // An empty file is never a book: an upload cut off by power loss
        // leaves one behind (its size lands only when the file closes).
        if entry.attributes.is_directory() || entry.attributes.is_volume() || entry.size == 0 {
            return;
        }

        let mut name = String::<64>::new();
        let mut open_name = String::<16>::new();
        use core::fmt::Write;
        let _ = write!(open_name, "{}", entry.name);
        let Some(file_name) = long_name else {
            let _ = write!(name, "{}", entry.name);
            if !is_epub_name(&name) {
                return;
            }
            visit_prefixed(prefix, &name, &open_name, in_books_dir, entry.size, visit);
            return;
        };

        if is_epub_name(file_name) {
            visit_prefixed(
                prefix,
                file_name,
                &open_name,
                in_books_dir,
                entry.size,
                visit,
            );
        }
    })
    .map_err(|_| ())
}

fn visit_prefixed(
    prefix: &str,
    name: &str,
    open_name: &str,
    in_books_dir: bool,
    byte_size: u32,
    visit: &mut impl FnMut(&str, &str, bool, u32),
) {
    let mut path = String::<64>::new();
    proto::storage::catalog_display_path(prefix, name, &mut path);
    visit(&path, open_name, in_books_dir, byte_size);
}

fn is_epub_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    // Uploaded books carry 8.3 names whose extension truncates to ".epu".
    if bytes.len() >= 4 {
        let tail = &bytes[bytes.len() - 4..];
        if tail[0] == b'.'
            && tail[1].eq_ignore_ascii_case(&b'e')
            && tail[2].eq_ignore_ascii_case(&b'p')
            && tail[3].eq_ignore_ascii_case(&b'u')
        {
            return true;
        }
    }
    if bytes.len() >= 5 {
        let ext = &bytes[bytes.len() - 5..];
        if ext[0] == b'.'
            && ext[1].eq_ignore_ascii_case(&b'e')
            && ext[2].eq_ignore_ascii_case(&b'p')
            && ext[3].eq_ignore_ascii_case(&b'u')
            && ext[4].eq_ignore_ascii_case(&b'b')
        {
            return true;
        }
    }
    false
}
