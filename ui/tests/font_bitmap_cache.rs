#[path = "../../fw/src/custom_font/bitmap_cache.rs"]
mod bitmap_cache;

use bitmap_cache::{BitmapCache, ARENA_BYTES, SLOTS};

#[test]
fn repeated_glyphs_reuse_bytes_but_identity_offset_and_length_must_match() {
    let mut cache = Box::new(BitmapCache::new());
    let mut reads = 0;
    for (identity, offset, len) in [(1, 20, 5), (1, 20, 5), (2, 20, 5), (2, 21, 5), (2, 21, 6)] {
        let bytes = cache
            .get_or_load(identity, offset, len, |bytes| {
                reads += 1;
                bytes.fill(offset as u8);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, vec![offset as u8; len]);
    }
    assert_eq!(reads, 4);
    assert!(core::mem::size_of::<BitmapCache>() <= 8192);
}

#[test]
fn lru_eviction_preserves_hot_glyphs_across_arena_compaction() {
    let mut cache = Box::new(BitmapCache::new());
    let glyph_len = 512;
    let capacity = ARENA_BYTES / glyph_len;
    assert!(capacity >= 8);

    // Fill the entire arena with `capacity` glyphs (offsets 0..capacity).
    for offset in 0..capacity as u32 {
        let bytes = cache
            .get_or_load(1, offset, glyph_len, |b| {
                b.fill(offset as u8);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, vec![offset as u8; glyph_len]);
    }

    // Touch glyphs 0 and 1 (simulating hot glyphs like 'e', 't') so they are
    // most-recently-used; glyphs 2 and 3 become the oldest cold entries.
    for hot in [0u32, 1u32] {
        let bytes = cache
            .get_or_load(1, hot, glyph_len, |_| panic!("hot glyph evicted early"))
            .unwrap();
        assert_eq!(bytes, vec![hot as u8; glyph_len]);
    }

    // Load two new glyphs, forcing LRU eviction and arena compaction.
    for extra in 0..2u32 {
        let offset = capacity as u32 + extra;
        let bytes = cache
            .get_or_load(1, offset, glyph_len, |b| {
                b.fill(offset as u8);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, vec![offset as u8; glyph_len]);
    }

    // Hot glyphs 0 and 1 must survive compaction without re-reading.
    for hot in [0u32, 1u32] {
        let bytes = cache
            .get_or_load(1, hot, glyph_len, |_| panic!("hot glyph {hot} evicted"))
            .unwrap();
        assert_eq!(bytes, vec![hot as u8; glyph_len]);
    }

    // Cold glyphs 2 and 3 must have been the ones evicted.
    for cold in [2u32, 3u32] {
        let mut reloaded = false;
        let bytes = cache
            .get_or_load(1, cold, glyph_len, |b| {
                reloaded = true;
                b.fill(cold as u8);
                Some(())
            })
            .unwrap();
        assert!(reloaded, "cold glyph {cold} should have been evicted");
        assert_eq!(bytes, vec![cold as u8; glyph_len]);
    }
}

#[test]
fn slot_eviction_uses_lru_and_preserves_hot_small_glyphs() {
    let mut cache = Box::new(BitmapCache::new());
    for offset in 0..SLOTS as u32 {
        assert_eq!(
            cache
                .get_or_load(1, offset, 1, |b| {
                    b[0] = offset as u8;
                    Some(())
                })
                .unwrap(),
            &[offset as u8]
        );
    }
    // Re-access slots 0..5 so they outlive slots 5..10.
    for hot in 0..5u32 {
        assert_eq!(
            cache
                .get_or_load(1, hot, 1, |_| panic!("hot slot {hot} evicted"))
                .unwrap(),
            &[hot as u8]
        );
    }
    // Insert 5 more 1-byte glyphs: slots 5..10 (oldest) should be evicted.
    for extra in 0..5u32 {
        let offset = SLOTS as u32 + extra;
        assert_eq!(
            cache
                .get_or_load(1, offset, 1, |b| {
                    b[0] = (offset & 0xFF) as u8;
                    Some(())
                })
                .unwrap(),
            &[(offset & 0xFF) as u8]
        );
    }
    for hot in 0..5u32 {
        assert_eq!(
            cache
                .get_or_load(1, hot, 1, |_| panic!("hot slot {hot} evicted after fill"))
                .unwrap(),
            &[hot as u8]
        );
    }
    let mut reloaded = false;
    cache
        .get_or_load(1, 5, 1, |b| {
            reloaded = true;
            b[0] = 5;
            Some(())
        })
        .unwrap();
    assert!(reloaded, "oldest slot 5 should have been evicted");
}

#[test]
fn failed_reads_never_become_hits_or_corrupt_live_glyphs() {
    let mut cache = Box::new(BitmapCache::new());
    let glyph_len = 512;
    let capacity = ARENA_BYTES / glyph_len;

    for offset in 0..capacity as u32 {
        cache
            .get_or_load(1, offset, glyph_len, |b| {
                b.fill(offset as u8);
                Some(())
            })
            .unwrap();
    }
    // Keep offset 1..capacity hot; offset 0 is the LRU victim.
    for hot in 1..capacity as u32 {
        cache
            .get_or_load(1, hot, glyph_len, |_| panic!("unexpected miss"))
            .unwrap();
    }
    // Failed load when full triggers compaction (evicting LRU offset 0) and
    // writes junk into the free tail, then returns None.
    assert!(cache
        .get_or_load(1, 999, glyph_len, |b| {
            b.fill(0xAA);
            None
        })
        .is_none());

    // Surviving hot glyphs 1..capacity must still be intact and hit in RAM.
    for hot in 1..capacity as u32 {
        let bytes = cache
            .get_or_load(1, hot, glyph_len, |_| panic!("hot glyph corrupted"))
            .unwrap();
        assert_eq!(bytes, vec![hot as u8; glyph_len]);
    }
    // Failed offset 999 must NOT be cached.
    let mut loaded = false;
    let bytes = cache
        .get_or_load(1, 999, glyph_len, |b| {
            loaded = true;
            b.fill(42);
            Some(())
        })
        .unwrap();
    assert!(loaded);
    assert_eq!(bytes, vec![42; glyph_len]);
}

#[test]
fn empty_and_oversized_bitmaps_do_not_read() {
    let mut cache = Box::new(BitmapCache::new());
    assert_eq!(
        cache.get_or_load(1, 0, 0, |_| panic!("empty glyph read")),
        Some(&[][..])
    );
    assert!(cache
        .get_or_load(1, 0, ARENA_BYTES + 1, |_| panic!("oversized glyph read"))
        .is_none());
}

#[test]
fn clear_and_identity_switch_invalidate_all_entries() {
    let mut cache = Box::new(BitmapCache::new());
    cache
        .get_or_load(10, 100, 32, |b| {
            b.fill(1);
            Some(())
        })
        .unwrap();
    cache.clear();
    let mut reads = 0;
    cache
        .get_or_load(10, 100, 32, |b| {
            reads += 1;
            b.fill(2);
            Some(())
        })
        .unwrap();
    assert_eq!(reads, 1);

    // Switching identity (e.g., pack, size, or weight) clears immediately.
    cache
        .get_or_load(20, 100, 32, |b| {
            reads += 1;
            b.fill(3);
            Some(())
        })
        .unwrap();
    assert_eq!(reads, 2);
}

#[test]
fn persistent_cache_serves_second_page_with_zero_reloads_and_survives_tick_wrap() {
    let mut cache = Box::new(BitmapCache::new());
    let page1 = "the quick brown fox jumps over the lazy dog. ".repeat(15);
    let page2 = "the reader turns the page and reads another line. ".repeat(15);
    let mut page1_reads = 0;
    for ch in page1.bytes() {
        let expected = [ch; 48];
        let bytes = cache
            .get_or_load(1, u32::from(ch) * 48, 48, |b| {
                page1_reads += 1;
                b.copy_from_slice(&expected);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, expected);
    }
    assert!(
        page1_reads <= 30,
        "expected <= 30 unique glyphs, got {page1_reads}"
    );

    // Page 2 reuses every glyph seen on page 1 without touching SD.
    let mut page2_reads = 0;
    for ch in page2.bytes() {
        let expected = [ch; 48];
        let bytes = cache
            .get_or_load(1, u32::from(ch) * 48, 48, |b| {
                page2_reads += 1;
                b.copy_from_slice(&expected);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, expected);
    }
    assert_eq!(
        page2_reads, 0,
        "all page2 glyphs were already resident from page1"
    );

    // Drive the clock past u16::MAX to verify tick halving preserves hot hits.
    for _ in 0..70_000 {
        let bytes = cache
            .get_or_load(1, u32::from(b'e') * 48, 48, |_| panic!("'e' evicted"))
            .unwrap();
        assert_eq!(bytes, [b'e'; 48]);
    }
}
