//! Bitmap frame allocator. 4 KiB frames, no coalescing.
//!
//! The bitmap covers a single span (holes marked used). Usable ranges
//! come from the Multiboot mmap planner, or the arch fallback window.

use crate::sync::SpinLock;
use aether_core::mmap::{PhysRegion, FRAME_SIZE as FRAME, MAX_MANAGED_FRAMES as MAX_FRAMES};
use aether_core::types::PhysAddr;

const BITMAP_WORDS: usize = MAX_FRAMES / 64;

struct Inner {
    bits: [u64; BITMAP_WORDS],
    base: u64,
    nframes: usize,
    used: usize,
}

static ALLOC: SpinLock<Inner> = SpinLock::new(Inner {
    bits: [u64::MAX; BITMAP_WORDS],
    base: 0,
    nframes: 0,
    used: 0,
});

fn reset_empty(a: &mut Inner) {
    a.bits = [u64::MAX; BITMAP_WORDS];
    a.base = 0;
    a.nframes = 0;
    a.used = 0;
}

/// Single contiguous window. Prefer [`init_from_regions`] when the
/// bootloader provided a real map.
pub fn init(phys_start: u64, phys_end: u64) {
    match PhysRegion::new(phys_start, phys_end) {
        Some(r) => init_from_regions(&[r]),
        None => {
            let mut a = ALLOC.lock();
            reset_empty(&mut a);
        }
    }
}

/// Mark the span used, then free each usable region that intersects it.
/// Holes (reserved / ACPI / clipped) stay allocated so they are never
/// handed out.
pub fn init_from_regions(regions: &[PhysRegion]) {
    let mut a = ALLOC.lock();
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    for r in regions {
        if r.end > r.start {
            lo = lo.min(r.start);
            hi = hi.max(r.end);
        }
    }
    if lo >= hi {
        reset_empty(&mut a);
        return;
    }
    let Some(rounded) = lo.checked_add(FRAME - 1) else {
        reset_empty(&mut a);
        return;
    };
    let start = rounded & !(FRAME - 1);
    let end = hi & !(FRAME - 1);
    if end <= start {
        reset_empty(&mut a);
        return;
    }
    let n = ((end - start) / FRAME) as usize;
    let n = n.min(MAX_FRAMES);
    a.bits = [u64::MAX; BITMAP_WORDS];
    a.base = start;
    a.nframes = n;
    a.used = n;
    let span_end = start + n as u64 * FRAME;
    for r in regions {
        let rs = r.start.max(start);
        let re = r.end.min(span_end);
        // A region outside the bitmap (or reversed) has no intersection.
        // Reject it before rounding: a high address could wrap to low RAM.
        if rs >= re {
            continue;
        }
        let mut addr = (rs + FRAME - 1) & !(FRAME - 1);
        let re = re & !(FRAME - 1);
        while addr < re {
            let i = ((addr - start) / FRAME) as usize;
            if i < n && test(&a.bits, i) {
                clear(&mut a.bits, i);
                a.used -= 1;
            }
            addr += FRAME;
        }
    }
}

fn test(bits: &[u64; BITMAP_WORDS], i: usize) -> bool {
    bits[i / 64] & (1u64 << (i % 64)) != 0
}

fn set(bits: &mut [u64; BITMAP_WORDS], i: usize) {
    bits[i / 64] |= 1u64 << (i % 64);
}

fn clear(bits: &mut [u64; BITMAP_WORDS], i: usize) {
    bits[i / 64] &= !(1u64 << (i % 64));
}

pub fn alloc() -> Option<PhysAddr> {
    let mut a = ALLOC.lock();
    // One word covers 64 frames. Invert it so trailing_zeros selects the
    // lowest free frame, preserving first-fit ordering and reserved holes.
    let words = a.nframes.div_ceil(64);
    for word in 0..words {
        let free = !a.bits[word];
        if free == 0 {
            continue;
        }
        let i = word * 64 + free.trailing_zeros() as usize;
        if i >= a.nframes {
            // The last word may be partial; padding is never managed RAM.
            return None;
        }
        set(&mut a.bits, i);
        a.used += 1;
        return Some(PhysAddr(a.base + i as u64 * FRAME));
    }
    None
}

/// Release an exact page-aligned frame address. Malformed/out-of-range frees
/// are ignored; the caller remains responsible for ownership of aligned frames.
pub fn free(p: PhysAddr) {
    if p.0 & (FRAME - 1) != 0 {
        return;
    }
    let mut a = ALLOC.lock();
    if p.0 < a.base {
        return;
    }
    let i = ((p.0 - a.base) / FRAME) as usize;
    if i < a.nframes && test(&a.bits, i) {
        clear(&mut a.bits, i);
        a.used -= 1;
    }
}

pub fn used() -> usize {
    ALLOC.lock().used
}

pub fn nframes() -> usize {
    ALLOC.lock().nframes
}

/// Reserve managed frames intersecting the nonempty byte range `[start, end)`.
/// Clip before rounding/indexing: malformed ranges are no-ops and work is
/// bounded by the managed pool, even when the supplied end is `u64::MAX`.
pub fn reserve_range(phys_start: u64, phys_end: u64) {
    if phys_start >= phys_end {
        return;
    }
    let mut a = ALLOC.lock();
    let span_end = a.base + a.nframes as u64 * FRAME;
    let start = phys_start.max(a.base);
    let end = phys_end.min(span_end);
    if start >= end {
        return;
    }
    let first = ((start - a.base) / FRAME) as usize;
    let past_last = ((end - 1 - a.base) / FRAME) as usize + 1;
    for i in first..past_last {
        if !test(&a.bits, i) {
            set(&mut a.bits, i);
            a.used += 1;
        }
    }
}

/// Exclusive boot-image window. Uncommitted guards release only the pages
/// they claimed; existing allocations/holes are refused before any mutation.
pub struct ImageReservation {
    claim: Option<crate::image_load::Reservation>,
}

impl ImageReservation {
    /// The loader first records this exact span with its private root, then
    /// copies the image. Keep the bitmap claim; ownership survives in that record.
    pub fn commit(mut self) {
        let _ = self.claim.take();
    }
}

impl Drop for ImageReservation {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            let mut a = ALLOC.lock();
            let pages = claim.release(&mut a.bits);
            a.used -= pages;
        }
    }
}

pub fn reserve_image_window(start: u64, end: u64) -> Option<ImageReservation> {
    let mut a = ALLOC.lock();
    let base = a.base;
    let nframes = a.nframes;
    let claim = crate::image_load::Reservation::claim(&mut a.bits, base, nframes, start, end)?;
    a.used += claim.pages();
    Some(ImageReservation { claim: Some(claim) })
}
