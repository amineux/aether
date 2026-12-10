//! Bounded undo journal for anonymous page-table updates. The caller serializes
//! walks/updates, restores entries and invalidates translations before freeing
//! any frame. Ownership recording must succeed before commit discards the journal.

pub const MAX_PAGES: usize = 16;
const MAX_FRAMES: usize = MAX_PAGES * 2;
const MAX_WRITES: usize = MAX_PAGES * 4;

pub struct PageTransaction {
    changes: [(u64, u64); MAX_WRITES],
    frames: [u64; MAX_FRAMES],
    nchanges: usize,
    nframes: usize,
}

impl PageTransaction {
    pub const fn new() -> Self {
        Self {
            changes: [(0, 0); MAX_WRITES],
            frames: [0; MAX_FRAMES],
            nchanges: 0,
            nframes: 0,
        }
    }

    /// Refuse a full journal before calling the allocator.
    pub fn allocate(&mut self, alloc: impl FnOnce() -> Option<u64>) -> Option<u64> {
        if self.nframes == self.frames.len() {
            return None;
        }
        let frame = alloc()?;
        self.frames[self.nframes] = frame;
        self.nframes += 1;
        Some(frame)
    }

    /// Record the previous value before each actual write. Repeated writes to
    /// one slot are legal: reverse replay restores the original value.
    pub fn write(
        &mut self,
        slot: u64,
        value: u64,
        read: impl FnOnce(u64) -> u64,
        write: impl FnOnce(u64, u64),
    ) -> bool {
        let old = read(slot);
        if old == value {
            return true;
        }
        if self.nchanges == self.changes.len() {
            return false;
        }
        self.changes[self.nchanges] = (slot, old);
        self.nchanges += 1;
        write(slot, value);
        true
    }

    pub fn rollback(
        &mut self,
        mut write: impl FnMut(u64, u64),
        invalidate: impl FnOnce(),
        mut free: impl FnMut(u64),
    ) {
        while self.nchanges != 0 {
            self.nchanges -= 1;
            let (slot, old) = self.changes[self.nchanges];
            write(slot, old);
        }
        // New tables/data cannot be recycled while a translation can use them.
        invalidate();
        while self.nframes != 0 {
            self.nframes -= 1;
            free(self.frames[self.nframes]);
        }
    }

    /// The record callback must be metadata-only and all-or-nothing. On
    /// refusal retain the complete journal so PTE restore/invalidate/free can
    /// still run. On success the caller retains the exact private frame set.
    pub fn commit(&mut self, record: impl FnOnce(&[u64]) -> bool) -> bool {
        if !record(&self.frames[..self.nframes]) {
            return false;
        }
        self.nchanges = 0;
        self.nframes = 0;
        true
    }
}
