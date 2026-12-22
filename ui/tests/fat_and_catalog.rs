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

    // Only root dir + XTEINK dir + CATALOG.BIN (header + 3*156 = 480 B fits in 1
    // sector!) — never opens CACHE2 or LABELS!
    assert!(
        window_reads <= 5,
        "expected <= 5 reads for read_catalog_window, got {window_reads}"
    );
    assert_eq!(store.catalog_count(), 3);
    assert_eq!(
        store.catalog_entry(0).unwrap().display_label.as_str(),
        "The Left Hand of Darkness"
    );
    assert_eq!(
        store.catalog_entry(1).unwrap().display_label.as_str(),
        "Legacy Upload Title"
    );
    assert_eq!(
        store.catalog_entry(2).unwrap().display_label.as_str(),
        "BOOK3"
    );

    // Simulate opening BOOK3 for the first time and learning its EPUB title:
    // update_catalog_title_from_root patches CATALOG.BIN in place.
    let book3_entry = store.catalog_entry(2).unwrap();
    let book3_id = (book3_entry.source_hash, book3_entry.byte_size);
    assert!(catalog_file::update_catalog_title_from_root(
        &root,
        2,
        book3_id,
        "Dune Messiah"
    ));

    // Repeating the update with the same title performs zero writes.
    disk.writes.set(0);
    assert!(catalog_file::update_catalog_title_from_root(
        &root,
        2,
        book3_id,
        "Dune Messiah"
    ));
    assert_eq!(disk.writes.get(), 0);

    // Reading the window and active entry now immediately returns "Dune Messiah".
    let mut reloaded = ReaderStore::new();
    catalog_file::read_catalog_window_from_root(&root, &mut reloaded, 0).unwrap();
    assert_eq!(
        reloaded.catalog_entry(2).unwrap().display_label.as_str(),
        "Dune Messiah"
    );

    // Single-open boot resolution finds BOOK3 via hint AND without hint.
    let mut boot_store = ReaderStore::new();
    let resolved = catalog_file::load_catalog_and_resolve_from_root(
        &root,
        &mut boot_store,
        Some((book3_id.0, book3_id.1, Some(2))),
    )
    .unwrap();
    assert_eq!(resolved, Some(2));
    assert_eq!(boot_store.catalog_count(), 3);
    assert_eq!(
        boot_store.catalog_entry(2).unwrap().display_label.as_str(),
        "Dune Messiah"
    );

    // Wrong hint falls back to scanning inside the same open handle.
    let mut boot_store2 = ReaderStore::new();
    let resolved2 = catalog_file::load_catalog_and_resolve_from_root(
        &root,
        &mut boot_store2,
        Some((book3_id.0, book3_id.1, Some(0))),
    )
    .unwrap();
    assert_eq!(resolved2, Some(2));
    assert_eq!(
        boot_store2.catalog_entry(2).unwrap().display_label.as_str(),
        "Dune Messiah"
    );

    // Older v5 CATALOG.BIN fails validation cleanly so boot rebuilds it.
    {
        let xteink = root.open_dir("XTEINK").unwrap();
        let file = xteink
            .open_file_in_dir("CATALOG.BIN", Mode::ReadWriteAppend)
            .unwrap();
        file.seek_from_start(4).unwrap();
        file.write(&[5u8]).unwrap();
    }
    let mut stale_store = ReaderStore::new();
    assert!(
        catalog_file::load_catalog_and_resolve_from_root(&root, &mut stale_store, None).is_err()
    );
}
