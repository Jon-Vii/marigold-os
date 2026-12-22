#[path = "library_sd/catalog_file.rs"]
pub(crate) mod catalog_file;

use crate::display_flush::Epd;
use crate::reader_store::{LibraryScanStatus, ReaderStore};
use crate::sd_session;
use embassy_time::Instant;
use embedded_sdmmc::{Directory, TimeSource};
use esp_hal::gpio::Output;

pub(crate) use catalog_file::{
    catalog_matches_card, load_active_entry_from_root, load_catalog_and_resolve_from_root,
    mark_catalog_stale_in, promote_catalog_entry_from_root, read_catalog_window_from_root,
    sweep_orphan_caches, update_catalog_title_from_root, write_book_list_batch,
    write_catalog_streaming,
};

#[inline(never)]
pub(crate) fn scan_books_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
) -> LibraryScanStatus
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    esp_println::println!("sd: card init begin");
    esp_println::println!("sd: open root");
    library.clear_catalog();
    library.status = LibraryScanStatus::Scanning;
    match write_catalog_streaming(root) {
        Ok(0) => LibraryScanStatus::Empty,
        Ok(count) => {
            esp_println::println!("sd: catalog written, {} epub(s)", count);
            // Re-open and fully validate the finalized catalog before it
            // is allowed to drive destructive orphan reclamation.
            if read_catalog_window(root, library, 0).is_err() {
                return LibraryScanStatus::Error;
            }
            // Drop the cached data of books no longer on the card before
            // reloading the window: this is the one moment the full book
            // set is known and the catalog is fresh.
            sweep_orphan_caches(root);
            LibraryScanStatus::Ready
        }
        Err(()) => LibraryScanStatus::Error,
    }
}

#[inline(never)]
pub(crate) fn scan_books(epd: &mut Epd, sd_cs: &mut Output<'static>, library: &mut ReaderStore) {
    let start = Instant::now();
    esp_println::println!("sd: scan start");
    library.status = LibraryScanStatus::Scanning;

    let status = sd_session::with_root(epd, sd_cs, |root| scan_books_from_root(root, library))
        .unwrap_or_else(|err| {
            esp_println::println!("sd: session failed: {:?}", err);
            LibraryScanStatus::Error
        });
    library.status = if status == LibraryScanStatus::Error && !library.catalog_is_empty() {
        LibraryScanStatus::Ready
    } else {
        status
    };
    esp_println::println!("sd: scan complete, {} epub(s)", library.catalog_count());
    esp_println::println!(
        "bench: storage_catalog action=scan status={:?} count={} elapsed_ms={} t_ms={}",
        library.status,
        library.catalog_count(),
        start.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
}

pub(crate) fn finish_catalog_load(library: &mut ReaderStore, loaded: bool, start: Instant) {
    library.status = if !loaded {
        LibraryScanStatus::NotScanned
    } else if library.catalog_is_empty() {
        LibraryScanStatus::Empty
    } else {
        LibraryScanStatus::Ready
    };
    if loaded {
        esp_println::println!(
            "sd: catalog cache loaded {} epub(s)",
            library.catalog_count()
        );
    } else {
        esp_println::println!("sd: catalog cache unavailable");
    }
    esp_println::println!(
        "bench: storage_catalog action=load ok={} count={} elapsed_ms={} t_ms={}",
        loaded,
        library.catalog_count(),
        start.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
}

fn read_catalog_window<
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
    #[cfg(feature = "bench-serial")]
    let window_start = (Instant::now(), crate::sd_session::sd_stats::snapshot());
    let result = read_catalog_window_from_root(root, library, start);
    #[cfg(feature = "bench-serial")]
    {
        let elapsed_us = window_start.0.elapsed().as_micros();
        let reads = crate::sd_session::sd_stats::snapshot().since(window_start.1);
        esp_println::println!(
            "bench: catalog_window start={} ok={} elapsed_us={} record_us={} label_us=0 rd_calls={} rd_blocks={}",
            start,
            result.is_ok(),
            elapsed_us,
            elapsed_us,
            reads.read_calls,
            reads.read_blocks,
        );
    }
    result
}

/// Refill the resident list window so it covers the visible rows around
/// `selection`, reading from the card only when the window doesn't already
/// cover them. Called before each Library render; cheap behind the panel.
#[inline(never)]
pub(crate) fn ensure_library_window(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    library: &mut ReaderStore,
    selection: u16,
    portrait: bool,
) {
    let total = library.catalog_count();
    if total == 0 {
        library.begin_window(0);
        return;
    }
    let selection = (selection as usize).min(total - 1);
    let start = ui::render::library_scroll_start(selection, total, portrait);
    let need = ui::render::library_visible_rows(portrait).min(total - start);
    if library.window_covers(start, need) {
        return;
    }
    let _ = sd_session::with_root(epd, sd_cs, |root| read_catalog_window(root, library, start));
}

/// Make `index` the active book by reading its catalog record into the store,
/// so the reading path's `catalog_entry(index)` resolves without depending on
/// the list window. Idempotent when already active.
#[inline(never)]
pub(crate) fn load_active_entry(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    library: &mut ReaderStore,
    index: usize,
) -> bool {
    if library.active_index() == Some(index) {
        return true;
    }
    sd_session::with_root(epd, sd_cs, |root| {
        load_active_entry_from_root(root, library, index)
    })
    .unwrap_or(false)
}

/// Promote the newly opened book at `index` to index 0 in `CATALOG.BIN` (most
/// recently active), keeping `ReaderStore` indices aligned. Returns
/// `Some(evicted_to)` when `index > 0` rotated into slot 0 (where `evicted_to`
/// names the A-Z slot that received an evicted slot-3 book, if any), or `None`
/// when `index` did not move.
#[inline(never)]
pub(crate) fn promote_book_on_open(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    library: &mut ReaderStore,
    index: usize,
) -> Option<Option<u16>> {
    let entry = library.catalog_entry(index)?;
    let source_identity = (entry.source_hash, entry.byte_size);
    let title_override = if library.loaded_index == Some(index) && !library.title.is_empty() {
        Some(library.title.as_str())
    } else {
        None
    };
    let (moved_to_zero, evicted_to) = sd_session::with_root(epd, sd_cs, |root| {
        promote_catalog_entry_from_root(root, index, source_identity, title_override)
    })
    .ok()
    .flatten()?;
    if !moved_to_zero {
        library.note_book_zero_opened();
        return None;
    }
    library.remap_promoted_book(index, evicted_to.map(usize::from));
    Some(evicted_to)
}
