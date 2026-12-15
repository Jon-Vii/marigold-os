//! Host tests for multi-font `/XTEINK/FONTS/*.FNT` discovery/selection/cache
//! invalidation, V5->V6 durable state upgrade, and `NextPage` staging across
//! background book preparation.
#![allow(dead_code, unused_imports, unexpected_cfgs)]
extern crate self as esp_println;
extern crate self as hal_ext;
#[path = "support/fat.rs"]
mod fat;
#[path = "../../fw/src/next_page/state.rs"]
mod next_page_state;
#[path = "../../hal-ext/src/nvm.rs"]
pub mod nvm;
pub use std::println;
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
        if let Ok(file) = d.open_file_in_dir(name, Mode::ReadWriteTruncate) {
            let _ = file.close();
        }
        d.delete_file_in_dir(name).is_ok()
    }
}

use app_core::{AppView, ReaderSource, ReaderState, RenderKind};
use display::font::{FontFamily, FontStyle, TypeSettings};
use embedded_sdmmc::{Mode, VolumeIdx, VolumeManager};
use next_page_state::{StageState, StageUse};
use proto::cache::{BookV2SectionRecord, CACHE_ROOT_DIR};
use proto::font_pack::{
    FONT_PACK_DIR, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_FILE, FONT_PACK_HEADER_BYTES,
    FONT_PACK_MAGIC, FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_MEDIUM, FONT_PACK_VERSION,
    MAX_CUSTOM_FONTS,
};
use proto::text::{TextAlign, TextRole};
use reader_store::{BookLoadStatus, ReaderStore};

/// Build a minimal valid X4FT font pack with one face and the given display
/// name and identity hash.
fn minimal_font_pack(name: &str, identity: u64) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let face_table_offset = FONT_PACK_HEADER_BYTES as u32;
    let codepoints_offset = face_table_offset + FONT_PACK_FACE_RECORD_BYTES as u32;
    let name_offset = codepoints_offset + 2; // 1 codepoint (0x0020)
    let data_offset = name_offset + name_bytes.len() as u32;
    let metrics_offset = data_offset;
    let bitmap_offset = metrics_offset + FONT_PACK_METRIC_BYTES as u32;
    let kerning_offset = bitmap_offset;
    let total_len = kerning_offset;

    let mut out = vec![0u8; total_len as usize];
    out[0..4].copy_from_slice(FONT_PACK_MAGIC);
    out[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    out[8..12].copy_from_slice(&total_len.to_le_bytes());
    out[12..20].copy_from_slice(&identity.to_le_bytes());
    out[20..22].copy_from_slice(&1u16.to_le_bytes()); // face_count
    out[22..24].copy_from_slice(&1u16.to_le_bytes()); // codepoint_count
    out[24..26].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes()); // style_bits
    out[28..32].copy_from_slice(&face_table_offset.to_le_bytes());
    out[32..36].copy_from_slice(&codepoints_offset.to_le_bytes());
    out[36..40].copy_from_slice(&name_offset.to_le_bytes());
    out[40..44].copy_from_slice(&data_offset.to_le_bytes());

    let face = &mut out[face_table_offset as usize..codepoints_offset as usize];
    face[0] = FONT_PACK_SIZE_MEDIUM;
    face[1] = 0; // Regular
    face[2] = 30;
    face[3] = 23;
    face[8..12].copy_from_slice(&metrics_offset.to_le_bytes());
    face[12..16].copy_from_slice(&1u32.to_le_bytes());
    face[16..20].copy_from_slice(&bitmap_offset.to_le_bytes());
    face[20..24].copy_from_slice(&0u32.to_le_bytes());
    face[24..28].copy_from_slice(&kerning_offset.to_le_bytes());
    face[28..32].copy_from_slice(&0u32.to_le_bytes());

    out[codepoints_offset as usize..name_offset as usize].copy_from_slice(&0x0020u16.to_le_bytes());
    out[name_offset as usize..data_offset as usize].copy_from_slice(name_bytes);
    out
}

#[test]
fn scan_custom_fonts_handles_lone_custom_fnt_and_multi_font_sorting_filtering_and_cap() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir(CACHE_ROOT_DIR).unwrap();
    let xteink = root.open_dir(CACHE_ROOT_DIR).unwrap();
    xteink.make_dir_in_dir(FONT_PACK_DIR).unwrap();
    let fonts = xteink.open_dir(FONT_PACK_DIR).unwrap();

    // 1. Lone CUSTOM.FNT works identically to single-slot mode.
    let f = fonts
        .open_file_in_dir(FONT_PACK_FILE, Mode::ReadWriteCreate)
        .unwrap();
    f.write(&minimal_font_pack("Charter", 0x1001)).unwrap();
    f.close().unwrap();

    let (entries, count) = reader_cache_files::scan_custom_fonts(&root);
    assert_eq!(count, 1);
    assert_eq!(entries[0].name.as_str(), "Charter");
    assert_eq!(entries[0].open_name.as_str(), FONT_PACK_FILE);
    assert_eq!(entries[0].identity, 0x1001);

    // 2. Add unsorted valid packs, duplicate identity, corrupt .FNT, and
    // non-.FNT files.
    let write_file = |name: &str, bytes: &[u8]| {
        let f = fonts
            .open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate)
            .unwrap();
        f.write(bytes).unwrap();
        f.close().unwrap();
    };
    write_file("ZEBRA.FNT", &minimal_font_pack("atkinson", 0x1002));
    write_file("ALPHA.FNT", &minimal_font_pack("Bookerly", 0x1003));
    write_file("DUP.FNT", &minimal_font_pack("Charter Copy", 0x1001)); // duplicate identity
    write_file("BROKEN.FNT", b"not a font pack");
    write_file("RAW.TTF", b"ignored ttf");
    write_file("NOTES.TXT", b"ignored txt");
    for extra in 0..8u64 {
        let fname = format!("F{extra}.FNT");
        let dname = format!("Pack {extra}");
        write_file(&fname, &minimal_font_pack(&dname, 0x2000 + extra));
    }

    let (entries, count) = reader_cache_files::scan_custom_fonts(&root);
    assert_eq!(count, MAX_CUSTOM_FONTS);
    // Must be sorted deterministically by case-insensitive display name.
    for pair in entries[..count].windows(2) {
        assert!(
            pair[0].name.to_ascii_lowercase() <= pair[1].name.to_ascii_lowercase(),
            "not sorted: {} vs {}",
            pair[0].name,
            pair[1].name
        );
    }
    // No duplicate identities, no broken/non-fnt files.
    let mut ids: Vec<u64> = entries[..count].iter().map(|e| e.identity).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), count);
    assert!(entries[..count].iter().any(|e| e.name == "Bookerly"));
    assert!(entries[..count].iter().any(|e| e.name == "Charter"));

    // Reading face records by open_name succeeds and rejects mismatched identity.
    let bookerly = entries[..count]
        .iter()
        .find(|e| e.name == "Bookerly")
        .unwrap();
    let (faces, face_count) = reader_cache_files::read_custom_font_faces(
        &root,
        bookerly.open_name.as_str(),
        bookerly.identity,
    )
    .expect("read faces");
    assert_eq!(face_count, 1);
    assert_eq!(faces[0].size_px, FONT_PACK_SIZE_MEDIUM);
    assert!(reader_cache_files::read_custom_font_faces(
        &root,
        bookerly.open_name.as_str(),
        0xDEAD_BEEF,
    )
    .is_none());
}

#[test]
fn switching_custom_font_invalidates_layout_coverage_and_book_cache() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir(CACHE_ROOT_DIR).unwrap();
    let xteink = root.open_dir(CACHE_ROOT_DIR).unwrap();
    xteink.make_dir_in_dir(FONT_PACK_DIR).unwrap();
    let fonts = xteink.open_dir(FONT_PACK_DIR).unwrap();
    for (fname, dname, id) in [
        ("A.FNT", "Atkinson", 0xAAAA_0001u64),
        ("B.FNT", "Bookerly", 0xBBBB_0002u64),
    ] {
        let f = fonts
            .open_file_in_dir(fname, Mode::ReadWriteCreate)
            .unwrap();
        f.write(&minimal_font_pack(dname, id)).unwrap();
        f.close().unwrap();
    }
    drop(fonts);
    drop(xteink);

    let (entries, count) = reader_cache_files::scan_custom_fonts(&root);
    assert_eq!(count, 2);

    let mut store = Box::new(ReaderStore::new());
    store.set_custom_fonts(&entries[..count]);
    let settings = TypeSettings {
        family: FontFamily::Custom,
        ..TypeSettings::DEFAULT
    };
    store.set_layout(settings, false);
    assert_eq!(store.custom_font_name_at(0), "Atkinson");
    assert_eq!(store.custom_font_name_at(1), "Bookerly");
    assert_eq!(store.custom_font_identity(), 0xAAAA_0001);
    assert_eq!(store.find_custom_font_by_identity(0xBBBB_0002), Some(1));

    // Populate a page and write a V2 book index under Font 0 (Atkinson).
    assert!(store.push_line_block(
        "Hello world",
        FontStyle::Regular,
        TextRole::Body,
        TextAlign::Left,
        true,
        0,
    ));
    reader_layout::rebuild_page_index(&mut store);
    store.set_current_section_range(0, 1);
    store.loaded_index = Some(0);
    store.set_reader_status(BookLoadStatus::Ready);
    store.set_book_index(
        1,
        false,
        &[BookV2SectionRecord {
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: 1,
            partial: false,
        }],
    );
    let source = (0x1234_5678, 9999);
    let key = "00000001";
    reader_cache_files::ensure_v2_cache_dirs(&root, key).unwrap();
    let sections = store.book_sections.clone();
    assert!(reader_cache_files::write_v2_book_index(
        &root, key, source, 1, &sections, &store, false,
    ));
    assert!(store.covers_global_page(0, 0));

    // Selecting Font 1 (Bookerly) drops in-RAM coverage and invalidates the
    // cached book index on disk so the book reflows under Bookerly.
    assert!(store.select_custom_font(1));
    assert_eq!(store.custom_font_identity(), 0xBBBB_0002);
    assert_eq!(store.custom_font_open_name(), Some("B.FNT"));
    assert!(!store.covers_global_page(0, 0));
    assert_eq!(
        reader_cache_files::load_v2_book_index(&root, key, source, &mut store),
        reader_cache_files::BookIndexLoadResult::Invalid
    );
}

#[test]
fn state_file_upgrades_seamlessly_from_v5_two_generation_to_v6() {
    let disk = fat::Disk::new();
    let manager: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(&disk, fat::Clock, 0);
    let volume = manager.open_volume(VolumeIdx(0)).unwrap();
    let root = volume.open_root_dir().unwrap();
    root.make_dir_in_dir(CACHE_ROOT_DIR).unwrap();
    let xteink = root.open_dir(CACHE_ROOT_DIR).unwrap();

    // Write a legacy 36-byte V5 payload wrapped in STATEA.BIN durable framing.
    let v5_record = nvm::AppStateRecord {
        book_id: 2,
        chapter: 3,
        screen: 17,
        font_family: FontFamily::Custom as u8,
        custom_font_identity: 0,
        ..nvm::AppStateRecord::new(2)
    };
    let mut v5_payload = [0u8; nvm::AppStateRecord::V5_ENCODED_LEN];
    let v6_tmp = v5_record.encode();
    v5_payload[..32].copy_from_slice(&v6_tmp[..32]);
    v5_payload[4] = 5; // V5
    let mut hash = 0x811C_9DC5u32;
    for b in &v5_payload[..32] {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    v5_payload[32..36].copy_from_slice(&hash.to_le_bytes());

    let mut durable = Vec::new();
    durable.extend_from_slice(b"MGST");
    durable.push(1); // DURABLE_VERSION
    durable.extend_from_slice(&5u32.to_le_bytes()); // generation 5
    durable.extend_from_slice(&v5_payload);
    let mut dsum = 0x811C_9DC5u32;
    for b in &durable {
        dsum ^= *b as u32;
        dsum = dsum.wrapping_mul(0x0100_0193);
    }
    durable.extend_from_slice(&dsum.to_le_bytes());

    let file = xteink
        .open_file_in_dir("STATEA.BIN", Mode::ReadWriteCreateOrTruncate)
        .unwrap();
    file.write(&durable).unwrap();
    file.close().unwrap();
    drop(xteink);

    // Reading the legacy V5 STATEA.BIN succeeds with custom_font_identity == 0.
    let read_v5 = reader_cache_files::read_state_file(&root).expect("v5 state reads");
    assert_eq!(read_v5.book_id, 2);
    assert_eq!(read_v5.screen, 17);
    assert_eq!(read_v5.font_family, FontFamily::Custom as u8);
    assert_eq!(read_v5.custom_font_identity, 0);

    // Writing a V6 record advances generation cleanly onto STATEB.BIN and
    // persists custom_font_identity.
    let v6_record = nvm::AppStateRecord {
        screen: 18,
        custom_font_identity: 0xDEAD_BEEF_CAFE_BABE,
        ..v5_record
    };
    reader_cache_files::write_state_file(&root, v6_record).expect("v6 state writes");
    let read_v6 = reader_cache_files::read_state_file(&root).expect("v6 state reads");
    assert_eq!(read_v6, v6_record);
}

#[test]
fn next_page_staging_survives_unrelated_background_spines_and_invalidates_on_relevant_changes() {
    let mut store = Box::new(ReaderStore::new());
    store.set_layout(TypeSettings::DEFAULT, false);
    for _ in 0..30 {
        assert!(store.push_line_block(
            "A line of prose in chapter one that stays constant while later chapters prepare.",
            FontStyle::Regular,
            TextRole::Body,
            TextAlign::Left,
            true,
            0,
        ));
    }
    reader_layout::rebuild_page_index(&mut store);
    assert!(store.page_count >= 2);
    let pages_in_section = store.page_count as u16;
    store.set_current_section_range(0, usize::from(pages_in_section));
    store.loaded_index = Some(0);
    store.set_reader_status(BookLoadStatus::Ready);
    store.set_book_index(
        pages_in_section as u32,
        false,
        &[BookV2SectionRecord {
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: pages_in_section,
            partial: false,
        }],
    );
    store.set_book_next_spine(Some(1));

    let mut state = ReaderState::boot();
    state.view = AppView::Reading;
    state.book_id = ReaderSource::sd(0).book_id();
    state.page = 1;
    let request = state.render_request(RenderKind::Page);
    let key = request.reading_page_key().unwrap();

    let mut stage = StageState::new();
    stage.offer(request, 10);
    assert!(
        stage.due(true),
        "fresh offer stages even while idle_pending"
    );

    // Simulate staging page 1.
    let fp_before = store.page_fingerprint(1);
    stage.staged = Some(next_page_state::Staged {
        page: key,
        store: fp_before,
    });
    assert!(!stage.due(true));

    // Background idle preparation adds Spine 1 and Spine 2 (far ahead of page 1).
    store.set_book_index(
        pages_in_section as u32 + 25,
        false,
        &[
            BookV2SectionRecord {
                section: 0,
                spine: 0,
                start_page: 0,
                page_count: pages_in_section,
                partial: false,
            },
            BookV2SectionRecord {
                section: 1,
                spine: 1,
                start_page: pages_in_section as u32,
                page_count: 12,
                partial: false,
            },
            BookV2SectionRecord {
                section: 2,
                spine: 2,
                start_page: pages_in_section as u32 + 12,
                page_count: 13,
                partial: false,
            },
        ],
    );
    store.set_book_next_spine(Some(3));
    assert_eq!(
        store.page_fingerprint(1),
        fp_before,
        "unrelated later spines must not change page 1's fingerprint"
    );

    // idle_ran keeps the staged page intact, and a Next press hits it!
    stage.idle_ran(10, |p| store.page_fingerprint(p));
    assert!(stage.staged.is_some());
    assert!(!stage.due(true));
    assert_eq!(
        stage.take(request, true, |p| store.page_fingerprint(p)),
        StageUse::Hit
    );

    // Now test the converse: extending page 1's OWN spine (changing its footer
    // chapter total) MUST invalidate the staged page!
    stage.offer(request, 11);
    stage.staged = Some(next_page_state::Staged {
        page: key,
        store: store.page_fingerprint(1),
    });
    store.set_book_index(
        pages_in_section as u32 + 30,
        false,
        &[
            BookV2SectionRecord {
                section: 0,
                spine: 0,
                start_page: 0,
                page_count: pages_in_section,
                partial: false,
            },
            BookV2SectionRecord {
                section: 1,
                spine: 0, // Same spine as page 1 -> changes chapter_page_position!
                start_page: pages_in_section as u32,
                page_count: 5,
                partial: false,
            },
        ],
    );
    assert_ne!(store.page_fingerprint(1), fp_before);
    stage.idle_ran(11, |p| store.page_fingerprint(p));
    assert!(stage.staged.is_none(), "same-spine change must drop stage");
    assert!(
        !stage.due(true),
        "after idle invalidated this offer, wait for idle_pending to clear"
    );
    assert!(
        stage.due(false),
        "once idle preparation finishes, the offer becomes due again"
    );
}
