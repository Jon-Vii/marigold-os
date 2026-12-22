#![allow(dead_code, unused_imports)]
extern crate self as esp_println;
extern crate self as hal_ext;
#[path = "../../hal-ext/src/nvm.rs"]
pub mod nvm;
pub use std::println;
#[path = "../../fw/src/book_images.rs"]
mod book_images;
#[path = "../../fw/src/library_sd/catalog_file.rs"]
mod catalog_file;
#[path = "support/fat.rs"]
mod fat;
#[path = "../../fw/src/reader_cache_files.rs"]
mod reader_cache_files;
#[path = "../../fw/src/reader_layout.rs"]
mod reader_layout;
#[path = "../../fw/src/reader_store.rs"]
mod reader_store;

mod sd_session {
    use embedded_sdmmc::{Directory, Mode, TimeSource};
    pub fn remove_file_reclaiming_clusters<
        D,
        T,
        const ND: usize,
        const NF: usize,
        const NV: usize,
    >(
        d: &Directory<'_, D, T, ND, NF, NV>,
        name: &str,
    ) -> bool
    where
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
    {
        let Ok(f) = d.open_file_in_dir(name, Mode::ReadWriteTruncate) else {
            return false;
        };
        if f.close().is_err() {
            return false;
        }
        d.delete_file_in_dir(name).is_ok()
    }
}

use embedded_sdmmc::{Mode, VolumeIdx, VolumeManager};
use proto::cache::BookV2SectionRecord;
use reader_store::{source_hash, ReaderStore, SectionTable};

#[test]
fn two_slot_block_cache_keeps_fat_sector_warm_across_data_cluster_reads() {
    // support/fat.rs uses 1 sector (512 B) per cluster and 256 FAT16 entries per
    // FAT sector. Reading a 64-cluster (32 KiB) file crosses 63 cluster
    // boundaries all living inside FAT sector 0. With a 1-slot BlockCache every
    // crossing evicted the FAT sector (63 FAT re-reads + 64 data reads = 127+).
    // With the 2-slot (FAT + Data) cache, FAT sector 0 is read once total!
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();

    let total_bytes = 64 * 512;
    let payload: Vec<u8> = (0..total_bytes)
        .map(|i| ((i * 17 + i / 512) & 0xFF) as u8)
        .collect();
    {
        let file = root
            .open_file_in_dir("SEQ.BIN", Mode::ReadWriteCreateOrTruncate)
            .unwrap();
        file.write(&payload).unwrap();
    }

    // Reopen through a fresh VolumeManager so the cache starts cold.
    drop(root);
    drop(volume);
    drop(manager);

    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    let file = root.open_file_in_dir("SEQ.BIN", Mode::ReadOnly).unwrap();

    disk.reads.set(0);
    let mut out = vec![0u8; total_bytes];
    let mut at = 0usize;
    while at < out.len() {
        let n = file.read(&mut out[at..]).unwrap();
        assert!(n > 0);
        at += n;
    }
    assert_eq!(out, payload);

    // 64 data sectors + at most 1 FAT sector read (never 63+ FAT evictions).
    let reads = disk.reads.get();
    assert!(
        reads <= 66,
        "expected <= 66 reads with 2-slot FAT+Data cache, got {reads}"
    );
}

#[test]
fn seek_checkpoints_accelerate_backward_and_random_seeks_across_many_clusters() {
    // 200 clusters (100 KiB) on 1-sector-per-cluster FAT16.
    // Every sector carries a distinct pattern so any wrong cluster jump is
    // caught immediately.
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();

    let clusters = 200usize;
    let total_bytes = clusters * 512;
    let mut payload = vec![0u8; total_bytes];
    for c in 0..clusters {
        let start = c * 512;
        for j in 0..512 {
            payload[start + j] = ((c.wrapping_mul(37) ^ j.wrapping_mul(13)) & 0xFF) as u8;
        }
    }
    {
        // Also test dynamic growth compaction while writing past 16 clusters.
        let file = root
            .open_file_in_dir("BIG.BIN", Mode::ReadWriteCreateOrTruncate)
            .unwrap();
        file.write(&payload).unwrap();
        // Verify backward seeks work even on the same open handle that grew!
        for &target in &[95 * 512u32, 12 * 512, 175 * 512, 50 * 512, 0] {
            file.seek_from_start(target).unwrap();
            let mut buf = [0u8; 64];
            let n = file.read(&mut buf).unwrap();
            assert_eq!(n, 64);
            assert_eq!(&buf[..], &payload[target as usize..target as usize + 64]);
        }
    }

    // Reopen read-only and read to EOF once to populate the 16 checkpoints.
    let file = root.open_file_in_dir("BIG.BIN", Mode::ReadOnly).unwrap();
    file.seek_from_start((total_bytes - 16) as u32).unwrap();
    let mut tail = [0u8; 16];
    assert_eq!(file.read(&mut tail).unwrap(), 16);
    assert_eq!(&tail[..], &payload[total_bytes - 16..]);

    // Now perform backward and forward random seeks across the file.
    // Because FAT16 holds 256 entries per sector, all 200 clusters live in 1
    // FAT sector (already warm in slot 2), AND checkpoints bound the cluster
    // walk to <= ~12 hops per seek instead of walking from cluster 0!
    let offsets = [
        185 * 512 + 13,
        150 * 512 + 7,
        99 * 512 + 255,
        42 * 512 + 500,
        5 * 512 + 1,
        192 * 512 + 300,
        111 * 512,
        17 * 512 + 33,
        0,
        199 * 512 + 400,
    ];
    disk.reads.set(0);
    for &offset in &offsets {
        file.seek_from_start(offset as u32).unwrap();
        let mut buf = [0u8; 40];
        let n = file.read(&mut buf).unwrap();
        assert_eq!(n, 40);
        assert_eq!(&buf[..], &payload[offset..offset + 40], "offset {offset}");
    }
    // 10 seeks x ~1-2 data sectors each, with 0 FAT evictions!
    let reads = disk.reads.get();
    assert!(
        reads <= 15,
        "expected <= 15 sector reads for 10 random seeks, got {reads}"
    );
}

fn write_dummy_epub<D, T, const ND: usize, const NF: usize, const NV: usize>(
    dir: &embedded_sdmmc::Directory<'_, D, T, ND, NF, NV>,
    name: &str,
    size: usize,
) where
    D: embedded_sdmmc::BlockDevice,
    T: embedded_sdmmc::TimeSource,
{
    let file = dir
        .open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate)
        .unwrap();
    let data = vec![b'P'; size];
    file.write(&data).unwrap();
}

#[test]
fn catalog_v6_caches_resolved_titles_and_eliminates_library_window_probing() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();

    // Create /BOOKS with 3 books:
    // 1. BOOK1.EPU with an existing V2 cache index carrying its EPUB title
    // 2. BOOK2.EPU with a legacy /XTEINK/LABELS/BOOK2.TXT upload label
    // 3. BOOK3.EPU never opened (falls back to stem until opened)
    root.make_dir_in_dir("BOOKS").unwrap();
    {
        let books = root.open_dir("BOOKS").unwrap();
        write_dummy_epub(&books, "BOOK1.EPU", 1200);
        write_dummy_epub(&books, "BOOK2.EPU", 2300);
        write_dummy_epub(&books, "BOOK3.EPU", 3400);
    }

    // Seed BOOK1's V2 book index with a real EPUB title.
    let book1_path = "/books/BOOK1.EPU";
    let book1_id = (source_hash(book1_path, 1200), 1200);
    let book1_key = proto::cache::cache_key_for(book1_path, 1200);
    {
        let mut store = ReaderStore::new();
        store.set_book_labels("The Left Hand of Darkness", "Ursula K. Le Guin");
        let mut sections = SectionTable::new();
        assert!(sections.set_records(&[BookV2SectionRecord {
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: 5,
            partial: false,
        }]));
        assert!(reader_cache_files::write_v2_book_index(
            &root,
            book1_key.as_str(),
            book1_id,
            5,
            &sections,
            &store,
            false,
        ));
    }

    // Seed BOOK2's legacy upload label sidecar.
    {
        let xteink = root.open_dir("XTEINK").unwrap();
        xteink.make_dir_in_dir("LABELS").unwrap();
        let labels = xteink.open_dir("LABELS").unwrap();
        let label = labels
            .open_file_in_dir("BOOK2.TXT", Mode::ReadWriteCreateOrTruncate)
            .unwrap();
        label.write(b"Legacy Upload Title").unwrap();
    }

    // Scan and write CATALOG.BIN v6.
    let count = catalog_file::write_catalog_streaming(&root).unwrap();
    assert_eq!(count, 3);
    assert!(catalog_file::catalog_matches_card(&root));

    // Read the Library window in a fresh VolumeManager and verify zero per-book
    // CACHE2/LABELS probing occurs.
    drop(root);
    drop(volume);
    drop(manager);

    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();

    let mut store = ReaderStore::new();
    disk.reads.set(0);
    catalog_file::read_catalog_window_from_root(&root, &mut store, 0).unwrap();
    let window_reads = disk.reads.get();

    // Only root dir + XTEINK dir + CATALOG.BIN (header 16 + 3*160 = 496 B fits
    // in 1 sector!) — never opens CACHE2 or LABELS!
    assert!(
        window_reads <= 5,
        "expected <= 5 reads for read_catalog_window, got {window_reads}"
    );
    assert_eq!(store.catalog_count(), 3);
    // Unopened books are sorted case-insensitively A-Z by resolved display label:
    // "BOOK3" < "Legacy Upload Title" < "The Left Hand of Darkness".
    assert_eq!(
        store.catalog_entry(0).unwrap().display_label.as_str(),
        "BOOK3"
    );
    assert_eq!(
        store.catalog_entry(1).unwrap().display_label.as_str(),
        "Legacy Upload Title"
    );
    assert_eq!(
        store.catalog_entry(2).unwrap().display_label.as_str(),
        "The Left Hand of Darkness"
    );

    // Unopened A-Z records (seq == 0) must not be patched in place by
    // update_catalog_title_from_root (otherwise a cancelled open breaks A-Z
    // order). Once BOOK3 is promoted to the recent band (seq > 0), in-place
    // title updates patch CATALOG.BIN cleanly and skip writes when unchanged.
    let book3_entry = store.catalog_entry(0).unwrap();
    let book3_id = (book3_entry.source_hash, book3_entry.byte_size);
    disk.writes.set(0);
    assert!(!catalog_file::update_catalog_title_from_root(
        &root,
        0,
        book3_id,
        "Dune Messiah"
    ));
    assert_eq!(disk.writes.get(), 0);
    assert_eq!(
        catalog_file::promote_catalog_entry_from_root(&root, 0, book3_id, None),
        Some((false, None))
    );
    assert!(catalog_file::update_catalog_title_from_root(
        &root,
        0,
        book3_id,
        "Dune Messiah"
    ));

    // Repeating the update with the same title performs zero writes.
    disk.writes.set(0);
    assert!(catalog_file::update_catalog_title_from_root(
        &root,
        0,
        book3_id,
        "Dune Messiah"
    ));
    assert_eq!(disk.writes.get(), 0);

    // Reading the window and active entry now immediately returns "Dune Messiah".
    let mut reloaded = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut reloaded, 0).unwrap();
    assert_eq!(
        reloaded.catalog_entry(0).unwrap().display_label.as_str(),
        "Dune Messiah"
    );

    // Single-open boot resolution finds BOOK3 via hint AND without hint.
    let mut boot_store = ReaderStore::new();
    let resolved = catalog_file::load_catalog_and_resolve_from_root(
        &root,
        &mut boot_store,
        Some((book3_id.0, book3_id.1, Some(0))),
    )
    .unwrap();
    assert_eq!(resolved, Some(0));
    assert_eq!(boot_store.catalog_count(), 3);
    assert_eq!(
        boot_store.catalog_entry(0).unwrap().display_label.as_str(),
        "Dune Messiah"
    );

    // Wrong hint falls back to scanning inside the same open handle.
    let mut boot_store2 = ReaderStore::new();
    let resolved2 = catalog_file::load_catalog_and_resolve_from_root(
        &root,
        &mut boot_store2,
        Some((book3_id.0, book3_id.1, Some(2))),
    )
    .unwrap();
    assert_eq!(resolved2, Some(0));
    assert_eq!(
        boot_store2.catalog_entry(0).unwrap().display_label.as_str(),
        "Dune Messiah"
    );

    // Older v6 CATALOG.BIN fails validation cleanly so boot rebuilds it.
    {
        let xteink = root.open_dir("XTEINK").unwrap();
        let file = xteink
            .open_file_in_dir("CATALOG.BIN", Mode::ReadWriteAppend)
            .unwrap();
        file.seek_from_start(4).unwrap();
        file.write(&[6u8]).unwrap();
    }
    let mut stale_store = ReaderStore::new();
    assert!(
        catalog_file::load_catalog_and_resolve_from_root(&root, &mut stale_store, None).is_err()
    );
}

fn record_display_label(rec: &catalog_file::CatalogRecord) -> String {
    if !rec.cached_title.is_empty() {
        return rec.cached_title.as_str().to_string();
    }
    let mut label = heapless::String::<64>::new();
    reader_store::derive_catalog_label(
        rec.display_name.as_str(),
        rec.open_name.as_str(),
        &mut label,
    );
    label.as_str().to_string()
}

fn assert_catalog_invariants<
    D: embedded_sdmmc::BlockDevice,
    T: embedded_sdmmc::TimeSource,
    const ND: usize,
    const NF: usize,
    const NV: usize,
>(
    root: &embedded_sdmmc::Directory<'_, D, T, ND, NF, NV>,
    total: usize,
    expected_recent: usize,
) {
    assert!(expected_recent <= app_core::RECENT_BOOK_CAP as usize);
    let mut prev_seq = u32::MAX;
    let mut prev_label = String::new();
    let mut prev_display = String::new();
    for idx in 0..total {
        let rec = catalog_file::read_catalog_record_at(root, idx).unwrap();
        let label = record_display_label(&rec);
        if idx < expected_recent {
            assert!(
                rec.last_opened_seq > 0,
                "expected active seq at recent slot {idx}, got 0 for {label:?}"
            );
            assert!(
                rec.last_opened_seq <= prev_seq,
                "recent band out of order at {idx}: {} > {prev_seq}",
                rec.last_opened_seq
            );
            prev_seq = rec.last_opened_seq;
        } else {
            assert_eq!(
                rec.last_opened_seq, 0,
                "expected seq 0 in A-Z tail at {idx} for {label:?}"
            );
            if idx > expected_recent {
                let ord = prev_label
                    .to_ascii_lowercase()
                    .cmp(&label.to_ascii_lowercase())
                    .then_with(|| {
                        prev_display
                            .to_ascii_lowercase()
                            .cmp(&rec.display_name.as_str().to_ascii_lowercase())
                    });
                assert!(
                    ord != std::cmp::Ordering::Greater,
                    "A-Z tail out of order at {idx}: {prev_label:?} ({prev_display:?}) > {label:?} ({:?})",
                    rec.display_name.as_str()
                );
            }
            prev_label = label;
            prev_display = rec.display_name.as_str().to_string();
        }
    }
}

#[test]
fn catalog_v7_sorts_top4_recent_then_case_insensitive_az_with_eviction_and_external_merge() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir("BOOKS").unwrap();

    // Create 60 books (> 2 * SCAN_BATCH = 48) across `/` and `/BOOKS` to
    // exercise multi-pass external 2-way merge sort, case-insensitive sorting,
    // and deterministic tie-breaking (same filename in `/` and `/BOOKS`).
    write_dummy_epub(&root, "DUP.EPU", 1111);
    {
        let books = root.open_dir("BOOKS").unwrap();
        write_dummy_epub(&books, "DUP.EPU", 2222);
        // Write in reverse order so sorting genuinely reorders them.
        for i in (0..58usize).rev() {
            let letter = (b'A' + (i % 26) as u8) as char;
            let name = format!("{letter}{:02}.EPU", i);
            write_dummy_epub(&books, &name, 1000 + i * 13);
        }
    }

    // Initial scan (no prior catalog) stays pure case-insensitive A-Z.
    let count = catalog_file::write_catalog_streaming(&root).unwrap();
    assert_eq!(count, 60);
    assert!(catalog_file::catalog_matches_card(&root));
    assert_catalog_invariants(&root, 60, 0);

    // Verify DUP.EPU tie-break is deterministic (`/books/DUP.EPU` < `/DUP.EPU`).
    let dup_positions: Vec<_> = (0..60)
        .filter_map(|idx| {
            let rec = catalog_file::read_catalog_record_at(&root, idx).unwrap();
            (rec.open_name.as_str() == "DUP.EPU").then_some((idx, rec.display_name))
        })
        .collect();
    assert_eq!(dup_positions.len(), 2);
    assert_eq!(dup_positions[0].1.as_str(), "/books/DUP.EPU");
    assert_eq!(dup_positions[1].1.as_str(), "/DUP.EPU");
    assert_eq!(dup_positions[0].0 + 1, dup_positions[1].0);

    // Fill the top-4 recent band from deep in the list (no eviction yet).
    // Give them distinct titles so later evictions test `target < from`,
    // `target == from`, and `target > from`.
    let titles = ["000 First", "Mmm Mid", "Zzz Last", "Bbb Early"];
    let picks = [45usize, 30, 50, 20];
    let mut recent_ids = Vec::new();
    for (&pick, &title) in picks.iter().zip(titles.iter()) {
        let rec = catalog_file::read_catalog_record_at(&root, pick).unwrap();
        let id = (rec.source_hash, rec.byte_size);
        recent_ids.push(id);
        assert_eq!(
            catalog_file::promote_catalog_entry_from_root(&root, pick, id, Some(title)),
            Some((true, None))
        );
    }
    assert_catalog_invariants(&root, 60, 4);
    // Top 4 order: Bbb Early (0), Zzz Last (1), Mmm Mid (2), 000 First (3).
    assert_eq!(
        catalog_file::read_catalog_record_at(&root, 3)
            .unwrap()
            .cached_title
            .as_str(),
        "000 First"
    );

    // Re-opening a book already inside slots 0..4 rotates without evicting.
    assert_eq!(
        catalog_file::promote_catalog_entry_from_root(&root, 2, recent_ids[1], None),
        Some((true, None))
    );
    assert_catalog_invariants(&root, 60, 4);
    // Top 4 order is now: Mmm Mid (0), Bbb Early (1), Zzz Last (2), 000 First (3).

    // Eviction case 1 (`target < from`): promote index 40 while evicting
    // slot 3 ("000 First"), which belongs at index 4 (before "A00").
    let pick5 = catalog_file::read_catalog_record_at(&root, 40).unwrap();
    let id5 = (pick5.source_hash, pick5.byte_size);
    let (_, evicted_to) =
        catalog_file::promote_catalog_entry_from_root(&root, 40, id5, Some("Ppp Fifth")).unwrap();
    let evicted_to = evicted_to.expect("5th book must evict slot 3");
    assert_eq!(evicted_to, 4, "000 First must land at the start of A-Z");
    assert!(usize::from(evicted_to) < 40);
    assert_eq!(
        catalog_file::read_catalog_record_at(&root, 4)
            .unwrap()
            .cached_title
            .as_str(),
        "000 First"
    );
    assert_catalog_invariants(&root, 60, 4);

    // Eviction case 2 (`target > from`): slot 3 is now "Zzz Last" (belongs at
    // index 59). Promote index 10 so target (59) > from (10).
    let pick6 = catalog_file::read_catalog_record_at(&root, 10).unwrap();
    let id6 = (pick6.source_hash, pick6.byte_size);
    let (_, evicted_to) =
        catalog_file::promote_catalog_entry_from_root(&root, 10, id6, Some("Qqq Sixth")).unwrap();
    let evicted_to = evicted_to.expect("6th book must evict slot 3");
    assert_eq!(evicted_to, 59, "Zzz Last must land at the end of A-Z");
    assert!(usize::from(evicted_to) > 10);
    assert_eq!(
        catalog_file::read_catalog_record_at(&root, 59)
            .unwrap()
            .cached_title
            .as_str(),
        "Zzz Last"
    );
    assert_catalog_invariants(&root, 60, 4);

    // Eviction case 3 (`target == from`): slot 3 is "Bbb Early". Find the exact
    // index where "Bbb Early" falls in 4..60 and promote the book sitting there.
    let mut target_idx = 4usize;
    for idx in 4..60 {
        let rec = catalog_file::read_catalog_record_at(&root, idx).unwrap();
        if record_display_label(&rec).to_ascii_lowercase().as_str() > "bbb early" {
            target_idx = idx;
            break;
        }
    }
    let pick7 = catalog_file::read_catalog_record_at(&root, target_idx).unwrap();
    let id7 = (pick7.source_hash, pick7.byte_size);
    let (_, evicted_to) =
        catalog_file::promote_catalog_entry_from_root(&root, target_idx, id7, Some("Rrr Seventh"))
            .unwrap();
    assert_eq!(evicted_to, Some(target_idx as u16));
    assert_eq!(
        catalog_file::read_catalog_record_at(&root, target_idx)
            .unwrap()
            .cached_title
            .as_str(),
        "Bbb Early"
    );
    assert_catalog_invariants(&root, 60, 4);
}

#[test]
fn catalog_v7_preserves_recency_and_floats_newly_added_books_capped_at_four() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir("BOOKS").unwrap();
    {
        let books = root.open_dir("BOOKS").unwrap();
        write_dummy_epub(&books, "CHARLIE.EPU", 1100);
        write_dummy_epub(&books, "ALPHA.EPU", 1200);
        write_dummy_epub(&books, "DELTA.EPU", 1300);
        write_dummy_epub(&books, "BRAVO.EPU", 1400);
        write_dummy_epub(&books, "ECHO.EPU", 1500);
    }

    assert_eq!(catalog_file::write_catalog_streaming(&root).unwrap(), 5);
    assert_catalog_invariants(&root, 5, 0);

    // Initial A-Z: ALPHA(0), BRAVO(1), CHARLIE(2), DELTA(3), ECHO(4).
    let charlie = catalog_file::read_catalog_record_at(&root, 2).unwrap();
    let charlie_id = (charlie.source_hash, charlie.byte_size);
    let bravo = catalog_file::read_catalog_record_at(&root, 1).unwrap();
    let bravo_id = (bravo.source_hash, bravo.byte_size);

    assert_eq!(
        catalog_file::promote_catalog_entry_from_root(&root, 2, charlie_id, Some("Charlie")),
        Some((true, None))
    );
    assert_eq!(
        catalog_file::promote_catalog_entry_from_root(&root, 2, bravo_id, Some("Bravo")),
        Some((true, None))
    );

    // Wireless shelf delete (DELTA) + upload 2 new books (ZEBRA, AARDVARK) +
    // stale mark (never deletes CATALOG.BIN).
    {
        let books = root.open_dir("BOOKS").unwrap();
        assert!(sd_session::remove_file_reclaiming_clusters(
            &books,
            "DELTA.EPU"
        ));
        write_dummy_epub(&books, "ZEBRA.EPU", 1600);
        write_dummy_epub(&books, "AARDVARK.EPU", 1700);
    }
    {
        let xteink = root.open_dir("XTEINK").unwrap();
        assert!(catalog_file::mark_catalog_stale_in(&xteink));
    }

    // Stale catalog fails normal validation and forces a rescan.
    assert!(!catalog_file::catalog_matches_card(&root));
    let mut store = ReaderStore::new();
    assert!(catalog_file::load_catalog_and_resolve_from_root(&root, &mut store, None).is_err());

    // Rescan floats the 2 newly added books to the top (A-Z within the batch),
    // followed by the 2 previously opened books (Bravo, Charlie), then A-Z.
    assert_eq!(catalog_file::write_catalog_streaming(&root).unwrap(), 6);
    assert!(catalog_file::catalog_matches_card(&root));
    assert_catalog_invariants(&root, 6, 4);

    let mut reloaded = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut reloaded, 0).unwrap();
    assert_eq!(reloaded.catalog_count(), 6);
    assert_eq!(reloaded.recent_count(), 4);
    let labels: Vec<&str> = (0..6)
        .map(|i| reloaded.catalog_entry(i).unwrap().display_label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["AARDVARK", "ZEBRA", "Bravo", "Charlie", "ALPHA", "ECHO"]
    );

    // Now add 6 books at once (exceeding RECENT_BOOK_CAP = 4) and rescan:
    // the top 4 of the new batch (A-Z: BOOK1..BOOK4) occupy 0..4, while
    // BOOK5, BOOK6, and all evicted prior recents sort cleanly into A-Z!
    {
        let books = root.open_dir("BOOKS").unwrap();
        for n in (1..=6usize).rev() {
            write_dummy_epub(&books, &format!("BOOK{n}.EPU"), 2000 + n * 10);
        }
    }
    {
        let xteink = root.open_dir("XTEINK").unwrap();
        assert!(catalog_file::mark_catalog_stale_in(&xteink));
    }
    assert_eq!(catalog_file::write_catalog_streaming(&root).unwrap(), 12);
    assert!(catalog_file::catalog_matches_card(&root));
    assert_catalog_invariants(&root, 12, 4);

    let mut reloaded2 = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut reloaded2, 0).unwrap();
    let labels2: Vec<&str> = (0..12)
        .map(|i| reloaded2.catalog_entry(i).unwrap().display_label.as_str())
        .collect();
    assert_eq!(
        labels2,
        vec![
            "BOOK1", "BOOK2", "BOOK3", "BOOK4", "AARDVARK", "ALPHA", "BOOK5", "BOOK6", "Bravo",
            "Charlie", "ECHO", "ZEBRA"
        ]
    );

    // Opening ECHO (index 10) gets a strictly higher seq than BOOK1 and evicts
    // BOOK4 cleanly into A-Z right between ALPHA and BOOK5 (index 6)!
    let echo = reloaded2.catalog_entry(10).unwrap();
    let echo_id = (echo.source_hash, echo.byte_size);
    assert_eq!(
        catalog_file::promote_catalog_entry_from_root(&root, 10, echo_id, None),
        Some((true, Some(6)))
    );
    assert_catalog_invariants(&root, 12, 4);
    let r0 = catalog_file::read_catalog_record_at(&root, 0).unwrap();
    let r1 = catalog_file::read_catalog_record_at(&root, 1).unwrap();
    assert_eq!((r0.source_hash, r0.byte_size), echo_id);
    assert!(r0.last_opened_seq > r1.last_opened_seq);
    assert_eq!(
        record_display_label(&catalog_file::read_catalog_record_at(&root, 6).unwrap()),
        "BOOK4"
    );
}

#[test]
fn catalog_v7_backfills_recency_on_v6_upgrade_capped_at_four_and_keeps_active_book_stable() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir("BOOKS").unwrap();
    {
        let books = root.open_dir("BOOKS").unwrap();
        for name in [
            "FIRST.EPU",
            "OPEN1.EPU",
            "OPEN2.EPU",
            "OPEN3.EPU",
            "OPEN4.EPU",
            "OPEN5.EPU",
            "LAST.EPU",
        ] {
            write_dummy_epub(&books, name, 1000 + name.len() as usize * 100);
        }
    }

    let seed_cached = |path: &str, size: u32, title: &str, screen: u32| {
        let id = (source_hash(path, size), size);
        let key = proto::cache::cache_key_for(path, size);
        let mut store = ReaderStore::new();
        store.set_book_labels(title, "Author");
        let mut sections = SectionTable::new();
        assert!(sections.set_records(&[BookV2SectionRecord {
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: 20,
            partial: false,
        }]));
        assert!(reader_cache_files::write_v2_book_index(
            &root,
            key.as_str(),
            id,
            20,
            &sections,
            &store,
            false,
        ));
        reader_cache_files::write_position_file(&root, key.as_str(), 0, screen).unwrap();
        id
    };

    let open1_id = seed_cached("/books/OPEN1.EPU", 1900, "Open One", 3);
    let _ = seed_cached("/books/OPEN2.EPU", 1900, "Open Two", 4);
    let _ = seed_cached("/books/OPEN3.EPU", 1900, "Open Three", 5);
    let _ = seed_cached("/books/OPEN4.EPU", 1900, "Open Four", 6);
    let _ = seed_cached("/books/OPEN5.EPU", 1900, "Open Five", 7);
    let last_id = seed_cached("/books/LAST.EPU", 1800, "Last Book", 19);

    let mut state = nvm::AppStateRecord::new(2);
    state.source_hash = last_id.0;
    state.source_size = last_id.1;
    state.screen = 19;
    reader_cache_files::write_state_file(&root, state).unwrap();

    // Fresh v7 scan with no prior v7 CATALOG.BIN backfills previously opened
    // books, puts the active STATEA book at index 0, caps the recent band at 4,
    // and sorts the remaining backfilled + unopened books cleanly in A-Z.
    assert_eq!(catalog_file::write_catalog_streaming(&root).unwrap(), 7);
    assert_catalog_invariants(&root, 7, 4);
    let mut store = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut store, 0).unwrap();
    assert_eq!(
        store.catalog_entry(0).unwrap().display_label.as_str(),
        "Last Book"
    );

    // Find Open One's index, load it as active, promote it to 0, and verify
    // ReaderStore + boot resolution stay 100% consistent.
    let open1_idx = (0..7)
        .find(|&i| store.catalog_entry(i).unwrap().source_hash == open1_id.0)
        .unwrap();
    assert!(catalog_file::load_active_entry_from_root(
        &root, &mut store, open1_idx
    ));
    store.loaded_index = Some(open1_idx);
    let (moved, evicted_to) =
        catalog_file::promote_catalog_entry_from_root(&root, open1_idx, open1_id, None).unwrap();
    assert!(moved);
    store.remap_promoted_book(open1_idx, evicted_to.map(usize::from));
    assert_eq!(store.active_index(), Some(0));
    assert_eq!(store.loaded_index, Some(0));
    assert_eq!(store.catalog_entry(0).unwrap().source_hash, open1_id.0);

    // Boot resolution with stale hint still finds Open One at new index 0.
    let mut boot_store = ReaderStore::new();
    let resolved = catalog_file::load_catalog_and_resolve_from_root(
        &root,
        &mut boot_store,
        Some((open1_id.0, open1_id.1, Some(open1_idx as u16))),
    )
    .unwrap();
    assert_eq!(resolved, Some(0));
    assert_eq!(boot_store.active_index(), Some(0));
    assert_eq!(
        boot_store.catalog_entry(0).unwrap().display_label.as_str(),
        "Open One"
    );
}

#[test]
fn cancelled_open_in_az_tail_never_breaks_sort_order_or_evictions() {
    let disk = fat::Disk::new();
    let mgr: VolumeManager<_, _, 8, 8, 1> = VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = mgr.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir("BOOKS").unwrap();
    {
        let books = root.open_dir("BOOKS").unwrap();
        for (name, len) in [
            ("ACCEL.EPU", 1200usize),
            ("ALICE.EPU", 1300),
            ("BLIND.EPU", 1400),
            ("DEATH.EPU", 1500),
            ("EUCLID.EPU", 1600),
            ("FACING.EPU", 1700),
            ("FRANK.EPU", 1800),
            ("WALDEN.EPU", 1900),
        ] {
            write_dummy_epub(&books, name, len);
        }
    }
    assert_eq!(catalog_file::write_catalog_streaming(&root).unwrap(), 8);

    // Fill the top-4 recent band so FRANK sits at slot 3 (next to be evicted):
    // open order FRANK -> ALICE -> BLIND -> ACCEL puts ACCEL at 0 and FRANK at 3.
    let promote_by_name = |open_name: &str, title: &str| {
        let mut s = ReaderStore::new();
        catalog_file::read_catalog_window_from_root(&root, &mut s, 0).unwrap();
        let idx = (0..8)
            .find(|&i| s.catalog_entry(i).unwrap().open_name.as_str() == open_name)
            .unwrap();
        let entry = s.catalog_entry(idx).unwrap();
        let id = (entry.source_hash, entry.byte_size);
        catalog_file::promote_catalog_entry_from_root(&root, idx, id, Some(title)).unwrap()
    };
    promote_by_name("FRANK.EPU", "Frankenstein; or, the modern prometheus");
    promote_by_name("ALICE.EPU", "Alice in Wonderland");
    promote_by_name("BLIND.EPU", "Blindsight");
    promote_by_name("ACCEL.EPU", "Accelerando");
    assert_catalog_invariants(&root, 8, 4);

    // Find EUCLID in the A-Z tail (between DEATH and FACING).
    let mut store = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut store, 0).unwrap();
    let euclid_idx = (4..8)
        .find(|&i| store.catalog_entry(i).unwrap().open_name.as_str() == "EUCLID.EPU")
        .unwrap();
    let euclid_entry = store.catalog_entry(euclid_idx).unwrap();
    let euclid_id = (euclid_entry.source_hash, euclid_entry.byte_size);

    // Simulate a cancelled multi-pass open where OPF title is resolved before
    // promotion: update_catalog_title_from_root must refuse to mutate the
    // seq == 0 A-Z tail record in place.
    disk.writes.set(0);
    assert!(!catalog_file::update_catalog_title_from_root(
        &root,
        euclid_idx,
        euclid_id,
        "The First Six Books of the Elements"
    ));
    assert_eq!(disk.writes.get(), 0);
    assert_catalog_invariants(&root, 8, 4);

    // Now promote WALDEN to completion, evicting Frankenstein into the A-Z tail.
    // Frankenstein must land strictly AFTER FACING (not before it).
    promote_by_name("WALDEN.EPU", "Walden");
    assert_catalog_invariants(&root, 8, 4);
    let mut after_evict = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut after_evict, 0).unwrap();
    let tail_labels: Vec<&str> = (4..8)
        .map(|i| after_evict.catalog_entry(i).unwrap().display_label.as_str())
        .collect();
    assert_eq!(
        tail_labels,
        vec![
            "DEATH",
            "EUCLID",
            "FACING",
            "Frankenstein; or, the modern prometheus",
        ]
    );

    // Completing the open of EUCLID promotes it to slot 0 and writes its OPF
    // title atomically, and subsequent eviction places it cleanly at 'T'.
    promote_by_name("EUCLID.EPU", "The First Six Books of the Elements");
    assert_catalog_invariants(&root, 8, 4);
    let mut after_open = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut after_open, 0).unwrap();
    assert_eq!(
        after_open.catalog_entry(0).unwrap().display_label.as_str(),
        "The First Six Books of the Elements"
    );
}
