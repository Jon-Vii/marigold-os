use crate::reader_store::{derive_catalog_label, source_hash, ReaderStore, LIBRARY_WINDOW};
use core::cmp::Ordering;
use embedded_sdmmc::{Directory, File, LfnBuffer, Mode, TimeSource};
use heapless::String;

pub(crate) const CATALOG_ROOT_DIR: &str = "XTEINK";
pub(crate) const CATALOG_FILE: &str = "CATALOG.BIN";
const CATALOG_TEMP_A: &str = "CATNEW.BIN";
const CATALOG_TEMP_B: &str = "CATWRK.BIN";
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
/// label directory probing. v7 adds recency order (`last_opened_seq: u32` at
/// `record[156..160]`, `max_open_seq: u32` at `header[12..16]`), adds a stale
/// flag at `header[7]` so wireless uploads and deletions force a rescan without
/// discarding existing recency, keeps a capped top-4 recent band (most recently
/// opened or newly added on rescan), and sorts the rest case-insensitive A-Z by
/// display label.
pub(crate) const CATALOG_VERSION: u8 = 7;
pub(crate) const CATALOG_HEADER_BYTES: usize = 16;
pub(crate) const CATALOG_RECORD_BYTES: usize = 160;
pub(crate) const CATALOG_TITLE_OFFSET: usize = 92;
pub(crate) const CATALOG_TITLE_BYTES: usize = 64;
pub(crate) const CATALOG_SEQ_OFFSET: usize = 156;
const CATALOG_FLAG_STALE: u8 = 0x01;
const RECENT_BOOK_CAP: usize = app_core::RECENT_BOOK_CAP as usize;
/// Temporary sort key assigned to books newly discovered during a rescan (when
/// a prior non-empty v7 catalog exists) so they float ahead of existing books
/// and break ties A-Z among themselves before `finalize_recent_band` assigns
/// monotonic sequences to the top `RECENT_BOOK_CAP` entries.
const NEW_BOOK_SEQ: u32 = u32::MAX;
/// Headroom below `NEW_BOOK_SEQ` so stored monotonic sequences never collide
/// with the rescan sentinel.
const MAX_STORED_SEQ: u32 = u32::MAX - 16;

/// Books staged in RAM per pass of the multi-pass scan write / initial run
/// sort. embedded-sdmmc forbids writing to a file while a directory iteration
/// holds its lock, so each pass collects this many records into a stack batch,
/// preserves existing recency, resolves cached titles, sorts the run in RAM,
/// and appends it to `CATNEW.BIN`. 24 * 160 = 3,840 B on stack.
const SCAN_BATCH: usize = 24;
/// Records buffered per stream during external 2-way merge passes:
/// 3 * 8 * 160 = 3,840 B on stack, bounded regardless of library size.
const MERGE_CHUNK: usize = 8;

/// One catalog record decoded into owned fields, so it outlives the file handle
/// it was read through.
pub(crate) struct CatalogRecord {
    pub(crate) display_name: String<64>,
    pub(crate) open_name: String<16>,
    pub(crate) cached_title: String<64>,
    pub(crate) in_books_dir: bool,
    pub(crate) byte_size: u32,
    pub(crate) source_hash: u32,
    #[allow(dead_code)]
    pub(crate) last_opened_seq: u32,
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

/// Mark `XTEINK/CATALOG.BIN` stale so the next boot rescans the card, while
/// keeping v7 records intact so existing books' recency (`last_opened_seq`)
/// survives wireless uploads/deletes. Falls back to removing the file if it is
/// not a valid v7 catalog.
pub(crate) fn mark_catalog_stale_in<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    xteink: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let marked = (|| -> Option<()> {
        let file = xteink
            .open_file_in_dir(CATALOG_FILE, Mode::ReadWriteAppend)
            .ok()?;
        file.seek_from_start(0).ok()?;
        let _ = validate_catalog_header_with_flags(&file, true)?;
        file.seek_from_start(7).ok()?;
        file.write(&[CATALOG_FLAG_STALE]).ok()?;
        Some(())
    })()
    .is_some();
    if !marked {
        let _ = crate::sd_session::remove_file_reclaiming_clusters(xteink, CATALOG_FILE);
    }
    marked
}

/// Write `CATALOG.BIN` from the card without ever holding the whole library in
/// RAM. Preserves recency (`last_opened_seq`) from any prior valid or stale v7
/// `CATALOG.BIN` (falling back to `CACHE2` position files on upgrade/rebuild),
/// floats newly added books into the top-4 recent band on rescans (`old_count >
/// 0`), caps the recent band to `RECENT_BOOK_CAP`, sorts the rest
/// case-insensitive A-Z via bounded-RAM external merge sort, and commits
/// `CATALOG.BIN` last so an interrupted scan never destroys the previous
/// catalog's metadata.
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

    let mut fingerprint = LibraryFingerprint::new();
    walk_epubs(root, &mut |path, _, _, size| fingerprint.add(path, size))?;
    let counted = fingerprint.count;
    let count = counted.min(u16::MAX as usize) as u16;
    let total = count as usize;

    // Inspect any existing v7 catalog (valid or stale-marked) before writing
    // temp files so recency and `max_open_seq` survive rescans and wireless
    // uploads/deletes.
    let (old_count, mut max_open_seq) = inspect_existing_catalog(&xteink).unwrap_or((0, 0));

    if total == 0 {
        commit_empty_catalog(&xteink, fingerprint.hash, max_open_seq)?;
        cleanup_temp_catalogs(&xteink);
        return Ok(0);
    }

    let active_state_identity = if old_count == 0 {
        crate::reader_cache_files::read_state_file(root)
            .filter(|rec| !(rec.source_hash == 0 && rec.source_size == 0))
            .map(|rec| (rec.source_hash, rec.source_size))
    } else {
        None
    };

    if collect_sorted_runs(
        root,
        &xteink,
        total,
        old_count,
        active_state_identity,
        &mut max_open_seq,
    )
    .is_err()
    {
        cleanup_temp_catalogs(&xteink);
        return Err(());
    }

    let mut src_name = CATALOG_TEMP_A;
    let mut dst_name = CATALOG_TEMP_B;
    if external_merge_runs(&xteink, &mut src_name, &mut dst_name, total).is_err() {
        cleanup_temp_catalogs(&xteink);
        return Err(());
    }

    match finalize_recent_band(&xteink, src_name, dst_name, total, &mut max_open_seq) {
        Ok(FinalizeOutcome::Unchanged) => {}
        Ok(FinalizeOutcome::UpdatedOnly) => {
            core::mem::swap(&mut src_name, &mut dst_name);
        }
        Ok(FinalizeOutcome::NeedsResort) => {
            core::mem::swap(&mut src_name, &mut dst_name);
            if sort_temp_file_runs(&xteink, src_name, dst_name, total).is_err() {
                cleanup_temp_catalogs(&xteink);
                return Err(());
            }
            core::mem::swap(&mut src_name, &mut dst_name);
            if external_merge_runs(&xteink, &mut src_name, &mut dst_name, total).is_err() {
                cleanup_temp_catalogs(&xteink);
                return Err(());
            }
        }
        Err(()) => {
            cleanup_temp_catalogs(&xteink);
            return Err(());
        }
    }

    let committed = commit_sorted_catalog(&xteink, src_name, count, fingerprint.hash, max_open_seq);
    cleanup_temp_catalogs(&xteink);
    committed?;
    Ok(count)
}

fn external_merge_runs<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    src_name: &mut &'static str,
    dst_name: &mut &'static str,
    total: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut run_len = SCAN_BATCH;
    while run_len < total {
        merge_pass(xteink, src_name, dst_name, total, run_len)?;
        core::mem::swap(src_name, dst_name);
        run_len = run_len.saturating_mul(2);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FinalizeOutcome {
    Unchanged,
    UpdatedOnly,
    NeedsResort,
}

/// Assign real descending sequences to any newly added books in the top
/// `RECENT_BOOK_CAP` slots and evict any records past `RECENT_BOOK_CAP` back to
/// `seq = 0` so they sort into A-Z order.
#[inline(never)]
fn finalize_recent_band<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    src_name: &str,
    dst_name: &str,
    total: usize,
    max_open_seq: &mut u32,
) -> Result<FinalizeOutcome, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let src = xteink
        .open_file_in_dir(src_name, Mode::ReadOnly)
        .map_err(|_| ())?;
    let top_len = RECENT_BOOK_CAP.min(total);
    let mut top = [[0u8; CATALOG_RECORD_BYTES]; RECENT_BOOK_CAP];
    for slot in &mut top[..top_len] {
        read_exact_file(&src, slot)?;
    }

    let mut new_top = 0usize;
    let mut active_top = 0usize;
    for rec in &top[..top_len] {
        let seq = record_open_seq(rec);
        if seq == NEW_BOOK_SEQ {
            new_top += 1;
        }
        if seq > 0 {
            active_top += 1;
        }
    }

    // Because `src` is sorted by `seq` descending, records past `RECENT_BOOK_CAP`
    // have `seq > 0` iff the very first record after the band has `seq > 0`.
    let has_overflow = if total > RECENT_BOOK_CAP {
        let mut first_tail = [0u8; CATALOG_RECORD_BYTES];
        read_exact_file(&src, &mut first_tail)?;
        record_open_seq(&first_tail) > 0
    } else {
        false
    };

    let needs_compact = (*max_open_seq as u64) + (new_top as u64) > MAX_STORED_SEQ as u64;
    if new_top == 0 && !has_overflow && !needs_compact {
        return Ok(FinalizeOutcome::Unchanged);
    }

    if needs_compact {
        for (i, rec) in top[..active_top].iter_mut().enumerate() {
            let seq = (active_top - i) as u32;
            rec[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4].copy_from_slice(&seq.to_le_bytes());
        }
        *max_open_seq = active_top as u32;
    } else if new_top > 0 {
        let base = *max_open_seq;
        for (i, rec) in top[..new_top].iter_mut().enumerate() {
            let seq = base + (new_top - i) as u32;
            rec[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4].copy_from_slice(&seq.to_le_bytes());
        }
        *max_open_seq = base + new_top as u32;
    }

    let dst = xteink
        .open_file_in_dir(dst_name, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;
    flush_record_chunk(&dst, &top[..top_len])?;

    let mut evicted_any = false;
    if total > top_len {
        src.seek_from_start((top_len * CATALOG_RECORD_BYTES) as u32)
            .map_err(|_| ())?;
        const COPY_BATCH: usize = 16;
        let mut chunk = [[0u8; CATALOG_RECORD_BYTES]; COPY_BATCH];
        let mut remaining = total - top_len;
        while remaining > 0 {
            let take = COPY_BATCH.min(remaining);
            for slot in &mut chunk[..take] {
                read_exact_file(&src, slot)?;
                if record_open_seq(slot) != 0 {
                    slot[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4].fill(0);
                    evicted_any = true;
                }
            }
            flush_record_chunk(&dst, &chunk[..take])?;
            remaining -= take;
        }
    }

    Ok(if evicted_any {
        FinalizeOutcome::NeedsResort
    } else {
        FinalizeOutcome::UpdatedOnly
    })
}

/// Re-chunk and sort `src_name` into `SCAN_BATCH`-sized sorted runs in
/// `dst_name` (used only when `finalize_recent_band` evicted records past
/// `RECENT_BOOK_CAP` back to `seq = 0`).
#[inline(never)]
fn sort_temp_file_runs<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    src_name: &str,
    dst_name: &str,
    total: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let src = xteink
        .open_file_in_dir(src_name, Mode::ReadOnly)
        .map_err(|_| ())?;
    let dst = xteink
        .open_file_in_dir(dst_name, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;
    let mut batch = [[0u8; CATALOG_RECORD_BYTES]; SCAN_BATCH];
    let mut remaining = total;
    while remaining > 0 {
        let take = SCAN_BATCH.min(remaining);
        for slot in &mut batch[..take] {
            read_exact_file(&src, slot)?;
        }
        sort_records_in_ram(&mut batch[..take]);
        flush_record_chunk(&dst, &batch[..take])?;
        remaining -= take;
    }
    Ok(())
}

fn cleanup_temp_catalogs<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let _ = crate::sd_session::remove_file_reclaiming_clusters(xteink, CATALOG_TEMP_A);
    let _ = crate::sd_session::remove_file_reclaiming_clusters(xteink, CATALOG_TEMP_B);
}

fn inspect_existing_catalog<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
) -> Option<(usize, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = xteink.open_file_in_dir(CATALOG_FILE, Mode::ReadOnly).ok()?;
    let (count, max_seq) = validate_catalog_header_with_flags(&file, true)?;
    Some((count as usize, max_seq))
}

#[inline(never)]
fn commit_empty_catalog<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    fingerprint_hash: u32,
    max_open_seq: u32,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = xteink
        .open_file_in_dir(CATALOG_FILE, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;
    let header = encode_catalog_header(CATALOG_VERSION, 0, 0, fingerprint_hash, max_open_seq);
    file.write(&header).map_err(|_| ())?;
    Ok(())
}

/// Pass 1 of external sort: walk the card in bounded stack batches of
/// `SCAN_BATCH` records, preserve metadata from any prior v7 `CATALOG.BIN` (or
/// backfill from `CACHE2` on upgrade), resolve titles, sort each batch in RAM,
/// and append the sorted runs to `CATNEW.BIN`.
#[inline(never)]
fn collect_sorted_runs<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    xteink: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    total: usize,
    old_count: usize,
    active_state_identity: Option<(u32, u32)>,
    max_open_seq: &mut u32,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let out = xteink
        .open_file_in_dir(CATALOG_TEMP_A, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;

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
                        0,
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
        if old_count > 0 {
            preserve_batch_from_old_catalog(
                xteink,
                old_count,
                &mut batch[..batch_len],
                max_open_seq,
            );
        }
        populate_batch_metadata(
            xteink,
            &mut batch[..batch_len],
            old_count == 0,
            active_state_identity,
            max_open_seq,
        );
        sort_records_in_ram(&mut batch[..batch_len]);
        for record in &batch[..batch_len] {
            out.write(record).map_err(|_| ())?;
        }
        cursor += batch_len;
    }
    if cursor != total {
        return Err(());
    }
    Ok(())
}

/// Stream through the existing v7 `CATALOG.BIN` once for this batch, carrying
/// over `(last_opened_seq, cached_title)` for matching books and tagging any
/// brand-new books with `NEW_BOOK_SEQ` so they float into the top-4 recent band.
#[inline(never)]
fn preserve_batch_from_old_catalog<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    old_count: usize,
    batch: &mut [[u8; CATALOG_RECORD_BYTES]],
    max_open_seq: &mut u32,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(file) = xteink.open_file_in_dir(CATALOG_FILE, Mode::ReadOnly) else {
        return;
    };
    if seek_to_record(&file, 0).is_err() {
        return;
    }
    let mut matched = [false; SCAN_BATCH];
    let mut old = [0u8; CATALOG_RECORD_BYTES];
    for _ in 0..old_count {
        if read_exact_file(&file, &mut old).is_err() {
            return;
        }
        let old_size = &old[4..8];
        let old_hash = &old[8..12];
        let old_name = &old[12..76];
        for (i, record) in batch.iter_mut().enumerate() {
            if !matched[i]
                && &record[8..12] == old_hash
                && &record[4..8] == old_size
                && &record[12..76] == old_name
            {
                matched[i] = true;
                let seq = record_open_seq(&old).min(MAX_STORED_SEQ);
                record[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4]
                    .copy_from_slice(&seq.to_le_bytes());
                if seq > *max_open_seq {
                    *max_open_seq = seq;
                }
                if record[CATALOG_TITLE_OFFSET] == 0 && old[CATALOG_TITLE_OFFSET] != 0 {
                    record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES]
                        .copy_from_slice(
                            &old[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES],
                        );
                }
                break;
            }
        }
    }
    for (i, record) in batch.iter_mut().enumerate() {
        if !matched[i] {
            record[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4]
                .copy_from_slice(&NEW_BOOK_SEQ.to_le_bytes());
        }
    }
}

/// Populate `record[92..156]` for a scan batch from any already-cached EPUB
/// index (`XTEINK/CACHE2/<key>/BOOK*.BIN`) or legacy upload label
/// (`XTEINK/LABELS/<stem>.TXT`). When `backfill_from_cache` is true (upgrade
/// from v6 or rebuilt after an external delete), also backfills previously
/// opened books from `POSA/B` while each `CACHE2/<key>` dir is already open.
fn populate_batch_metadata<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    xteink: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    batch: &mut [[u8; CATALOG_RECORD_BYTES]],
    backfill_from_cache: bool,
    active_state_identity: Option<(u32, u32)>,
    max_open_seq: &mut u32,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut title = String::<64>::new();
    if let Ok(cache) = xteink.open_dir(proto::cache::CACHE_V2_DIR) {
        for record in batch.iter_mut() {
            let needs_title = record[CATALOG_TITLE_OFFSET] == 0;
            let needs_recency = backfill_from_cache && record_open_seq(record) == 0;
            if !needs_title && !needs_recency {
                continue;
            }
            let display_name = fixed_str(&record[12..76]);
            let byte_size = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
            let source_hash = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
            let key = proto::cache::cache_key_for(display_name, byte_size);
            title.clear();
            let (title_ok, has_position) = crate::reader_cache_files::read_cached_book_meta_in(
                &cache,
                key.as_str(),
                (source_hash, byte_size),
                &mut title,
                needs_recency,
            );
            if needs_title && title_ok {
                copy_fixed_str(
                    title.as_str(),
                    &mut record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES],
                );
            }
            if has_position {
                let seq = if active_state_identity == Some((source_hash, byte_size)) {
                    2u32
                } else {
                    1u32
                };
                record[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4]
                    .copy_from_slice(&seq.to_le_bytes());
                if seq > *max_open_seq {
                    *max_open_seq = seq;
                }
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
                copy_fixed_str(
                    title.as_str(),
                    &mut record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES],
                );
            }
        }
    }
}

/// One bottom-up 2-way external merge pass: merges adjacent sorted runs of
/// `run_len` records from `src_name` into `dst_name` using bounded stack
/// buffers (`3 * MERGE_CHUNK * CATALOG_RECORD_BYTES = 3,840 B`).
#[inline(never)]
fn merge_pass<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    src_name: &str,
    dst_name: &str,
    total: usize,
    run_len: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let src = xteink
        .open_file_in_dir(src_name, Mode::ReadOnly)
        .map_err(|_| ())?;
    let dst = xteink
        .open_file_in_dir(dst_name, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;

    let mut left_buf = [[0u8; CATALOG_RECORD_BYTES]; MERGE_CHUNK];
    let mut right_buf = [[0u8; CATALOG_RECORD_BYTES]; MERGE_CHUNK];
    let mut out_buf = [[0u8; CATALOG_RECORD_BYTES]; MERGE_CHUNK];

    let mut pair_start = 0usize;
    while pair_start < total {
        let left_end = (pair_start + run_len).min(total);
        let right_end = (left_end + run_len).min(total);
        let mut li = pair_start;
        let mut l_pos = 0usize;
        let mut l_len = 0usize;
        let mut ri = left_end;
        let mut r_pos = 0usize;
        let mut r_len = 0usize;
        let mut out_len = 0usize;

        while (l_pos < l_len || li < left_end) && (r_pos < r_len || ri < right_end) {
            if l_pos == l_len {
                l_len = read_temp_chunk(&src, li, left_end - li, &mut left_buf)?;
                li += l_len;
                l_pos = 0;
            }
            if r_pos == r_len {
                r_len = read_temp_chunk(&src, ri, right_end - ri, &mut right_buf)?;
                ri += r_len;
                r_pos = 0;
            }
            if compare_catalog_records(&left_buf[l_pos], &right_buf[r_pos]) != Ordering::Greater {
                out_buf[out_len] = left_buf[l_pos];
                l_pos += 1;
            } else {
                out_buf[out_len] = right_buf[r_pos];
                r_pos += 1;
            }
            out_len += 1;
            if out_len == MERGE_CHUNK {
                flush_record_chunk(&dst, &out_buf[..out_len])?;
                out_len = 0;
            }
        }
        while l_pos < l_len || li < left_end {
            if l_pos == l_len {
                l_len = read_temp_chunk(&src, li, left_end - li, &mut left_buf)?;
                li += l_len;
                l_pos = 0;
            }
            out_buf[out_len] = left_buf[l_pos];
            l_pos += 1;
            out_len += 1;
            if out_len == MERGE_CHUNK {
                flush_record_chunk(&dst, &out_buf[..out_len])?;
                out_len = 0;
            }
        }
        while r_pos < r_len || ri < right_end {
            if r_pos == r_len {
                r_len = read_temp_chunk(&src, ri, right_end - ri, &mut right_buf)?;
                ri += r_len;
                r_pos = 0;
            }
            out_buf[out_len] = right_buf[r_pos];
            r_pos += 1;
            out_len += 1;
            if out_len == MERGE_CHUNK {
                flush_record_chunk(&dst, &out_buf[..out_len])?;
                out_len = 0;
            }
        }
        if out_len > 0 {
            flush_record_chunk(&dst, &out_buf[..out_len])?;
        }
        pair_start = right_end;
    }
    Ok(())
}

fn read_temp_chunk<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    start_record: usize,
    remaining: usize,
    buf: &mut [[u8; CATALOG_RECORD_BYTES]; MERGE_CHUNK],
) -> Result<usize, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let take = MERGE_CHUNK.min(remaining);
    file.seek_from_start((start_record * CATALOG_RECORD_BYTES) as u32)
        .map_err(|_| ())?;
    for slot in &mut buf[..take] {
        read_exact_file(file, slot)?;
    }
    Ok(take)
}

fn flush_record_chunk<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    records: &[[u8; CATALOG_RECORD_BYTES]],
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    for record in records {
        file.write(record).map_err(|_| ())?;
    }
    Ok(())
}

/// Stream the final sorted temp file into `CATALOG.BIN` and commit its valid v7
/// header only after every record is durable on disk.
#[inline(never)]
fn commit_sorted_catalog<D, T, const ND: usize, const NF: usize, const NV: usize>(
    xteink: &Directory<'_, D, T, ND, NF, NV>,
    src_name: &str,
    count: u16,
    fingerprint_hash: u32,
    max_open_seq: u32,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    const COPY_BATCH: usize = 16;
    let src = xteink
        .open_file_in_dir(src_name, Mode::ReadOnly)
        .map_err(|_| ())?;
    let dst = xteink
        .open_file_in_dir(CATALOG_FILE, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| ())?;

    // Keep header deliberately invalid (version=0, count=0) until all records
    // are written.
    let uncommitted = encode_catalog_header(0, 0, 0, 0, 0);
    dst.write(&uncommitted).map_err(|_| ())?;

    let mut chunk = [[0u8; CATALOG_RECORD_BYTES]; COPY_BATCH];
    let mut remaining = count as usize;
    while remaining > 0 {
        let take = COPY_BATCH.min(remaining);
        for slot in &mut chunk[..take] {
            read_exact_file(&src, slot)?;
        }
        flush_record_chunk(&dst, &chunk[..take])?;
        remaining -= take;
    }

    let committed =
        encode_catalog_header(CATALOG_VERSION, count, 0, fingerprint_hash, max_open_seq);
    dst.seek_from_start(0).map_err(|_| ())?;
    dst.write(&committed).map_err(|_| ())?;
    Ok(())
}

fn encode_catalog_header(
    version: u8,
    count: u16,
    flags: u8,
    fingerprint_hash: u32,
    max_open_seq: u32,
) -> [u8; CATALOG_HEADER_BYTES] {
    let mut header = [0u8; CATALOG_HEADER_BYTES];
    header[..4].copy_from_slice(CATALOG_MAGIC);
    header[4] = version;
    header[5..7].copy_from_slice(&count.to_le_bytes());
    header[7] = flags;
    header[8..12].copy_from_slice(&fingerprint_hash.to_le_bytes());
    header[12..16].copy_from_slice(&max_open_seq.to_le_bytes());
    header
}

fn sort_records_in_ram(records: &mut [[u8; CATALOG_RECORD_BYTES]]) {
    for i in 1..records.len() {
        let mut j = i;
        while j > 0 && compare_catalog_records(&records[j - 1], &records[j]) == Ordering::Greater {
            records.swap(j - 1, j);
            j -= 1;
        }
    }
}

/// Total order for Library rows:
/// 1. Started books first, ordered by `last_opened_seq` descending (0 = unopened).
/// 2. Case-insensitive A-Z by resolved display label (what Library renders).
/// 3. Deterministic tie-breakers: exact label, `display_name`, `open_name`, size, hash.
fn compare_catalog_records(
    a: &[u8; CATALOG_RECORD_BYTES],
    b: &[u8; CATALOG_RECORD_BYTES],
) -> Ordering {
    let seq_a = record_open_seq(a);
    let seq_b = record_open_seq(b);
    let seq_ord = seq_b.cmp(&seq_a);
    if seq_ord != Ordering::Equal {
        return seq_ord;
    }

    let mut derived_a = String::<64>::new();
    let mut derived_b = String::<64>::new();
    let label_a = resolved_record_label(a, &mut derived_a);
    let label_b = resolved_record_label(b, &mut derived_b);
    let label_ord = cmp_ascii_ignore_case(label_a, label_b).then_with(|| label_a.cmp(label_b));
    if label_ord != Ordering::Equal {
        return label_ord;
    }

    let name_a = fixed_str(&a[12..76]);
    let name_b = fixed_str(&b[12..76]);
    cmp_ascii_ignore_case(name_a, name_b)
        .then_with(|| name_a.cmp(name_b))
        .then_with(|| fixed_str(&a[76..92]).cmp(fixed_str(&b[76..92])))
        .then_with(|| {
            u32::from_le_bytes([a[4], a[5], a[6], a[7]])
                .cmp(&u32::from_le_bytes([b[4], b[5], b[6], b[7]]))
        })
        .then_with(|| {
            u32::from_le_bytes([a[8], a[9], a[10], a[11]])
                .cmp(&u32::from_le_bytes([b[8], b[9], b[10], b[11]]))
        })
}

fn resolved_record_label<'a>(
    record: &'a [u8; CATALOG_RECORD_BYTES],
    derived: &'a mut String<64>,
) -> &'a str {
    let cached =
        fixed_str(&record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES]);
    if !cached.is_empty() {
        return cached;
    }
    derived.clear();
    derive_catalog_label(
        fixed_str(&record[12..76]),
        fixed_str(&record[76..92]),
        derived,
    );
    derived.as_str()
}

fn record_open_seq(record: &[u8; CATALOG_RECORD_BYTES]) -> u32 {
    u32::from_le_bytes([
        record[CATALOG_SEQ_OFFSET],
        record[CATALOG_SEQ_OFFSET + 1],
        record[CATALOG_SEQ_OFFSET + 2],
        record[CATALOG_SEQ_OFFSET + 3],
    ])
}

fn cmp_ascii_ignore_case(a: &str, b: &str) -> Ordering {
    for (ca, cb) in a.bytes().zip(b.bytes()) {
        let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Update one catalog record's cached display title in place inside
/// `XTEINK/CATALOG.BIN`. Verifies the header, record count, and book identity
/// before writing, and skips the write entirely when the stored title already
/// matches.
///
/// Only recent-band records (`last_opened_seq > 0`, ordered by recency rather
/// than title) are patched in place: overwriting a `seq == 0` record's title
/// in the A-Z tail without relocating it would violate the sorted-tail
/// invariant if a multi-pass open is cancelled before promotion. Completed
/// opens persist the resolved title atomically inside
/// [`promote_catalog_entry_from_root`].
///
/// Returns `true` when `CATALOG.BIN` now holds `title` for this book.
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
    if record_open_seq(&record) == 0 {
        return false;
    }
    let mut encoded = [0u8; CATALOG_TITLE_BYTES];
    copy_fixed_str(title, &mut encoded);
    if record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES] == encoded {
        return true;
    }
    let title_offset =
        (CATALOG_HEADER_BYTES + index * CATALOG_RECORD_BYTES + CATALOG_TITLE_OFFSET) as u32;
    if file.seek_from_start(title_offset).is_err() {
        return false;
    }
    file.write(&encoded).is_ok()
}

/// Promote the book at `index` to index 0 (most recently active) inside
/// `XTEINK/CATALOG.BIN`, bumping `last_opened_seq`, optionally syncing its
/// cached EPUB title in the same write, and enforcing the `RECENT_BOOK_CAP`
/// (top-4) recent band: when `index >= RECENT_BOOK_CAP` and slot
/// `RECENT_BOOK_CAP - 1` is already active (`seq > 0`), that evicted book is
/// cleared to `seq = 0` and inserted at its exact case-insensitive A-Z position
/// in `RECENT_BOOK_CAP..count`.
///
/// Returns `Some((moved_to_zero, evicted_to))` on success, where
/// `moved_to_zero` is `true` iff `index > 0` rotated into slot 0 and
/// `evicted_to` is `Some(target)` when slot `RECENT_BOOK_CAP - 1` was evicted
/// into index `target`.
#[inline(never)]
pub(crate) fn promote_catalog_entry_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: usize,
    source_identity: (u32, u32),
    title: Option<&str>,
) -> Option<(bool, Option<u16>)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let xteink = root.open_dir(CATALOG_ROOT_DIR).ok()?;
    let file = xteink
        .open_file_in_dir(CATALOG_FILE, Mode::ReadWriteAppend)
        .ok()?;
    file.seek_from_start(0).ok()?;
    let (count, mut max_open_seq) = validate_catalog_header_with_flags(&file, false)?;
    if index >= count as usize {
        return None;
    }
    seek_to_record(&file, index).ok()?;
    let mut record = [0u8; CATALOG_RECORD_BYTES];
    read_exact_file(&file, &mut record).ok()?;
    let rh = u32::from_le_bytes([record[8], record[9], record[10], record[11]]);
    let rs = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
    if (rh, rs) != source_identity {
        return None;
    }

    let old_seq = record_open_seq(&record);
    let mut encoded_title = [0u8; CATALOG_TITLE_BYTES];
    let title_changed = match title {
        Some(t) if !t.is_empty() => {
            copy_fixed_str(t, &mut encoded_title);
            record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES]
                != encoded_title
        }
        _ => false,
    };

    let already_top = index == 0 && old_seq > 0 && old_seq == max_open_seq;
    if already_top && !title_changed {
        return Some((false, None));
    }

    let mut header_seq_changed = false;
    let new_seq = if already_top {
        old_seq
    } else {
        if max_open_seq >= MAX_STORED_SEQ {
            max_open_seq = compact_top_recent_seqs(&file, count as usize).ok()?;
        }
        max_open_seq += 1;
        header_seq_changed = true;
        max_open_seq
    };
    record[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4].copy_from_slice(&new_seq.to_le_bytes());
    if title_changed {
        record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES]
            .copy_from_slice(&encoded_title);
    }

    let mut evicted_to: Option<u16> = None;
    if index >= RECENT_BOOK_CAP {
        let mut evicted = [0u8; CATALOG_RECORD_BYTES];
        seek_to_record(&file, RECENT_BOOK_CAP - 1).ok()?;
        read_exact_file(&file, &mut evicted).ok()?;
        if record_open_seq(&evicted) > 0 {
            evicted[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4].fill(0);
            let target = find_evicted_insert_index(&file, count as usize, index, &evicted).ok()?;
            shift_records_right(&file, 0, RECENT_BOOK_CAP - 1).ok()?;
            seek_to_record(&file, 0).ok()?;
            file.write(&record).ok()?;
            if target < index {
                shift_records_right(&file, target, index).ok()?;
            } else if target > index {
                shift_records_left(&file, index + 1, target + 1).ok()?;
            }
            seek_to_record(&file, target).ok()?;
            file.write(&evicted).ok()?;
            evicted_to = Some(target as u16);
        } else {
            shift_records_right(&file, 0, index).ok()?;
            seek_to_record(&file, 0).ok()?;
            file.write(&record).ok()?;
        }
    } else {
        if index > 0 {
            shift_records_right(&file, 0, index).ok()?;
        }
        seek_to_record(&file, 0).ok()?;
        file.write(&record).ok()?;
    }

    if header_seq_changed {
        file.seek_from_start(12).ok()?;
        file.write(&max_open_seq.to_le_bytes()).ok()?;
    }
    Some((index > 0, evicted_to))
}

#[inline(never)]
fn compact_top_recent_seqs<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    count: usize,
) -> Result<u32, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let top_len = RECENT_BOOK_CAP.min(count);
    let mut top = [[0u8; CATALOG_RECORD_BYTES]; RECENT_BOOK_CAP];
    seek_to_record(file, 0)?;
    for slot in &mut top[..top_len] {
        read_exact_file(file, slot)?;
    }
    let active = top[..top_len]
        .iter()
        .take_while(|rec| record_open_seq(rec) > 0)
        .count();
    for (i, rec) in top[..active].iter_mut().enumerate() {
        let seq = (active - i) as u32;
        rec[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4].copy_from_slice(&seq.to_le_bytes());
    }
    seek_to_record(file, 0)?;
    flush_record_chunk(file, &top[..active])?;
    Ok(active as u32)
}

/// Find the A-Z insertion index for `evicted` (`seq == 0`) within the sorted
/// tail `RECENT_BOOK_CAP..count`, skipping `vacated` (the record being
/// promoted out of the tail).
#[inline(never)]
fn find_evicted_insert_index<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    count: usize,
    vacated: usize,
    evicted: &[u8; CATALOG_RECORD_BYTES],
) -> Result<usize, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut rank = 0usize;
    let mut probe = [0u8; CATALOG_RECORD_BYTES];
    seek_to_record(file, RECENT_BOOK_CAP)?;
    for k in RECENT_BOOK_CAP..count {
        read_exact_file(file, &mut probe)?;
        if k == vacated {
            continue;
        }
        if compare_catalog_records(&probe, evicted) != Ordering::Greater {
            rank += 1;
        }
    }
    Ok(RECENT_BOOK_CAP + rank)
}

/// Shift records `[start..end)` right by 1 to `[start + 1..end + 1)` using a
/// bounded stack chunk (reverse order so reads never clobber unread records).
#[inline(never)]
fn shift_records_right<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    start: usize,
    end: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    const SHIFT_BATCH: usize = 8;
    let mut chunk = [[0u8; CATALOG_RECORD_BYTES]; SHIFT_BATCH];
    let mut remaining = end.saturating_sub(start);
    while remaining > 0 {
        let take = SHIFT_BATCH.min(remaining);
        let src_start = start + remaining - take;
        seek_to_record(file, src_start)?;
        for slot in &mut chunk[..take] {
            read_exact_file(file, slot)?;
        }
        seek_to_record(file, src_start + 1)?;
        flush_record_chunk(file, &chunk[..take])?;
        remaining -= take;
    }
    Ok(())
}

/// Shift records `[start..end)` left by 1 to `[start - 1..end - 1)` using a
/// bounded stack chunk (forward order so reads never clobber unread records).
#[inline(never)]
fn shift_records_left<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    start: usize,
    end: usize,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    const SHIFT_BATCH: usize = 8;
    let mut chunk = [[0u8; CATALOG_RECORD_BYTES]; SHIFT_BATCH];
    let mut cursor = start;
    while cursor < end {
        let take = SHIFT_BATCH.min(end - cursor);
        seek_to_record(file, cursor)?;
        for slot in &mut chunk[..take] {
            read_exact_file(file, slot)?;
        }
        seek_to_record(file, cursor - 1)?;
        flush_record_chunk(file, &chunk[..take])?;
        cursor += take;
    }
    Ok(())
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
    validate_catalog_header_with_flags(file, false).map(|(count, _)| count)
}

fn validate_catalog_header_with_flags<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    allow_stale: bool,
) -> Option<(u16, u32)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut header = [0u8; CATALOG_HEADER_BYTES];
    read_exact_file(file, &mut header).ok()?;
    if &header[..4] != CATALOG_MAGIC || header[4] != CATALOG_VERSION {
        return None;
    }
    let flags = header[7];
    if flags != 0 && !(allow_stale && flags == CATALOG_FLAG_STALE) {
        return None;
    }
    let count = u16::from_le_bytes([header[5], header[6]]);
    let expected_len =
        CATALOG_HEADER_BYTES.checked_add((count as usize).saturating_mul(CATALOG_RECORD_BYTES))?;
    if file.length() as usize != expected_len {
        return None;
    }
    let max_open_seq = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    Some((count, max_open_seq))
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
            library.set_recent_count(0);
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
            if start == 0 {
                library.set_recent_count(0);
            }
            return Ok(());
        }
        seek_to_record(file, start)?;
        let take = LIBRARY_WINDOW.min(count as usize - start);
        let mut record = [0u8; CATALOG_RECORD_BYTES];
        let mut recent = 0u8;
        for idx in 0..take {
            read_exact_file(file, &mut record)?;
            let decoded = decode_record(&record);
            if start == 0 && idx < RECENT_BOOK_CAP && decoded.last_opened_seq > 0 {
                recent += 1;
            }
            library.push_window_entry(
                decoded.display_name.as_str(),
                decoded.open_name.as_str(),
                decoded.in_books_dir,
                decoded.byte_size,
                decoded.source_hash,
                decoded.label_override(),
            );
        }
        if start == 0 {
            library.set_recent_count(recent);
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

#[allow(clippy::too_many_arguments)]
fn encode_record(
    record: &mut [u8; CATALOG_RECORD_BYTES],
    display_name: &str,
    open_name: &str,
    in_books_dir: bool,
    byte_size: u32,
    cached_title: Option<&str>,
    last_opened_seq: u32,
) {
    record.fill(0);
    record[0] = in_books_dir as u8;
    record[4..8].copy_from_slice(&byte_size.to_le_bytes());
    record[8..12].copy_from_slice(&source_hash(display_name, byte_size).to_le_bytes());
    copy_fixed_str(display_name, &mut record[12..76]);
    copy_fixed(open_name.as_bytes(), &mut record[76..92]);
    if let Some(title) = cached_title {
        copy_fixed_str(
            title,
            &mut record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES],
        );
    }
    record[CATALOG_SEQ_OFFSET..CATALOG_SEQ_OFFSET + 4]
        .copy_from_slice(&last_opened_seq.to_le_bytes());
}

pub(crate) fn decode_record(record: &[u8; CATALOG_RECORD_BYTES]) -> CatalogRecord {
    let mut display_name = String::<64>::new();
    let _ = display_name.push_str(fixed_str(&record[12..76]));
    let mut open_name = String::<16>::new();
    let _ = open_name.push_str(fixed_str(&record[76..92]));
    let mut cached_title = String::<64>::new();
    let _ = cached_title.push_str(fixed_str(
        &record[CATALOG_TITLE_OFFSET..CATALOG_TITLE_OFFSET + CATALOG_TITLE_BYTES],
    ));
    CatalogRecord {
        display_name,
        open_name,
        cached_title,
        in_books_dir: record[0] != 0,
        byte_size: u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
        source_hash: u32::from_le_bytes([record[8], record[9], record[10], record[11]]),
        last_opened_seq: record_open_seq(record),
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

/// Stream one batch of live book entries (`B|open_name|label\n` or
/// `R|open_name|label\n`) from `/` and `/BOOKS` into `out`, skipping the first
/// `skip` books. Returns `(bytes_written, emitted_count, has_more)`.
///
/// Walking the live directories rather than reading a pre-built snapshot keeps
/// `/list` unbounded (no 4 KB truncation) and reflects newly uploaded or
/// deleted books immediately on refresh.
#[inline(never)]
pub(crate) fn write_book_list_batch<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    skip: usize,
    out: &mut [u8],
) -> Result<(usize, usize, bool), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut at = 0usize;
    let mut seen = 0usize;
    let mut emitted = 0usize;
    let mut has_more = false;
    walk_epubs(root, &mut |display_path, open_name, in_books_dir, _| {
        let index = seen;
        seen += 1;
        if index < skip {
            return;
        }
        if has_more {
            return;
        }
        let mut label = String::<64>::new();
        derive_catalog_label(display_path, open_name, &mut label);
        match proto::upload::format_book_list_line(
            in_books_dir,
            open_name,
            label.as_str(),
            &mut out[at..],
        ) {
            Some(written) => {
                at += written;
                emitted += 1;
            }
            None => {
                has_more = true;
            }
        }
    })?;
    Ok((at, emitted, has_more))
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
