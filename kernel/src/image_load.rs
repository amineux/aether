//! Exclusive, bounded boot-image reservation and prepare-before-copy ordering.
const PAGE: u64 = 4096;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;

pub struct Reservation {
    first: usize,
    pages: usize,
}

impl Reservation {
    /// The caller serializes access to the allocator bitmap. Preflight the
    /// entire span before setting any bit: occupied/unmanaged windows refuse.
    pub fn claim(
        bits: &mut [u64],
        allocator_base: u64,
        nframes: usize,
        start: u64,
        end: u64,
    ) -> Option<Self> {
        let len = end.checked_sub(start)?;
        if allocator_base & (PAGE - 1) != 0
            || start & (PAGE - 1) != 0
            || end & (PAGE - 1) != 0
            || len == 0
            || len > MAX_IMAGE_BYTES
            || nframes > bits.len().checked_mul(64)?
        {
            return None;
        }
        let first = usize::try_from(start.checked_sub(allocator_base)? / PAGE).ok()?;
        let pages = usize::try_from(len / PAGE).ok()?;
        let limit = first.checked_add(pages)?;
        if limit > nframes || (first..limit).any(|i| bits[i / 64] & (1u64 << (i % 64)) != 0) {
            return None;
        }
        for i in first..limit {
            bits[i / 64] |= 1u64 << (i % 64);
        }
        Some(Self { first, pages })
    }

    pub fn pages(&self) -> usize {
        self.pages
    }

    /// Consume this exclusive reservation exactly once. The allocator must
    /// retain its geometry, and nobody may free/repurpose held pages meanwhile.
    pub fn release(self, bits: &mut [u64]) -> usize {
        for i in self.first..self.first + self.pages {
            bits[i / 64] &= !(1u64 << (i % 64));
        }
        self.pages
    }
}

/// Dropping R must undo the reservation. A failed preparation never calls
/// copy/commit; success copies only after a root exists, then retains the span.
pub fn finish_load<R>(
    reservation: R,
    prepare: impl FnOnce() -> Option<u64>,
    copy: impl FnOnce(),
    commit: impl FnOnce(R),
) -> Option<u64> {
    let root = prepare()?;
    copy();
    commit(reservation);
    Some(root)
}
