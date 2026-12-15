//! Persistent LRU glyph bitmap working set. FAT reads stay with the
//! font-file adapter; incomplete reads never become cache hits.

pub(crate) const ARENA_BYTES: usize = 6144;
pub(crate) const SLOTS: usize = 128;

const _: () = assert!(ARENA_BYTES <= u16::MAX as usize);
const _: () = assert!(SLOTS <= u8::MAX as usize);

pub(crate) struct BitmapCache {
    identity: u64,
    bytes: [u8; ARENA_BYTES],
    offsets: [u32; SLOTS],
    starts: [u16; SLOTS],
    lens: [u16; SLOTS],
    ticks: [u16; SLOTS],
    next_byte: u16,
    clock: u16,
}

impl BitmapCache {
    pub(crate) const fn new() -> Self {
        Self {
            identity: 0,
            bytes: [0; ARENA_BYTES],
            offsets: [0; SLOTS],
            starts: [0; SLOTS],
            lens: [0; SLOTS],
            ticks: [0; SLOTS],
            next_byte: 0,
            clock: 0,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.identity = 0;
        self.lens.fill(0);
        self.next_byte = 0;
        self.clock = 0;
    }

    pub(crate) fn get_or_load(
        &mut self,
        identity: u64,
        offset: u32,
        len: usize,
        load: impl FnOnce(&mut [u8]) -> Option<()>,
    ) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        if len > ARENA_BYTES {
            return None;
        }
        if self.identity != identity {
            self.clear();
            self.identity = identity;
        }
        for i in 0..SLOTS {
            if usize::from(self.lens[i]) == len && self.offsets[i] == offset {
                let tick = self.next_tick();
                self.ticks[i] = tick;
                let start = usize::from(self.starts[i]);
                return Some(&self.bytes[start..start + len]);
            }
        }
        if usize::from(self.next_byte) + len > ARENA_BYTES {
            self.reclaim_for(len);
        }
        let start = usize::from(self.next_byte);
        let end = start + len;
        // Load into the free tail before installing metadata so a failed read
        // never corrupts a live entry or becomes a cache hit.
        load(&mut self.bytes[start..end])?;
        let slot = self
            .lens
            .iter()
            .position(|&slot_len| slot_len == 0)
            .unwrap_or_else(|| {
                let victim = self.lru_slot().expect("full table has a live slot");
                self.lens[victim] = 0;
                victim
            });
        let tick = self.next_tick();
        self.offsets[slot] = offset;
        self.starts[slot] = start as u16;
        self.lens[slot] = len as u16;
        self.ticks[slot] = tick;
        self.next_byte = end as u16;
        Some(&self.bytes[start..end])
    }

    fn next_tick(&mut self) -> u16 {
        if self.clock == u16::MAX {
            let mut max_tick = 0u16;
            for i in 0..SLOTS {
                if self.lens[i] > 0 {
                    let scaled = (self.ticks[i] >> 1).max(1);
                    self.ticks[i] = scaled;
                    if scaled > max_tick {
                        max_tick = scaled;
                    }
                }
            }
            self.clock = max_tick;
        }
        self.clock += 1;
        self.clock
    }

    fn lru_slot(&self) -> Option<usize> {
        let mut victim = None;
        let mut oldest = u16::MAX;
        for i in 0..SLOTS {
            if self.lens[i] > 0 && (victim.is_none() || self.ticks[i] < oldest) {
                oldest = self.ticks[i];
                victim = Some(i);
            }
        }
        victim
    }

    fn reclaim_for(&mut self, needed: usize) {
        let mut live_bytes = 0usize;
        for i in 0..SLOTS {
            live_bytes += usize::from(self.lens[i]);
        }
        while live_bytes + needed > ARENA_BYTES {
            let Some(victim) = self.lru_slot() else {
                break;
            };
            live_bytes -= usize::from(self.lens[victim]);
            self.lens[victim] = 0;
        }
        self.compact();
    }

    fn compact(&mut self) {
        let mut order = [0u8; SLOTS];
        let mut count = 0usize;
        for i in 0..SLOTS {
            if self.lens[i] > 0 {
                order[count] = i as u8;
                count += 1;
            }
        }
        // Sort surviving entries by arena start offset so every `copy_within`
        // moves toward offset 0 without overlapping any uncompacted glyph.
        for i in 1..count {
            let idx = order[i];
            let key = self.starts[usize::from(idx)];
            let mut j = i;
            while j > 0 && self.starts[usize::from(order[j - 1])] > key {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = idx;
        }
        let mut write = 0usize;
        for &raw in &order[..count] {
            let slot = usize::from(raw);
            let old_start = usize::from(self.starts[slot]);
            let len = usize::from(self.lens[slot]);
            if old_start != write {
                self.bytes.copy_within(old_start..old_start + len, write);
                self.starts[slot] = write as u16;
            }
            write += len;
        }
        self.next_byte = write as u16;
    }
}
