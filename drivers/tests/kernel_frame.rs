//! Exercise the actual kernel frame allocator, not a second bitmap model.
#[path = "../../kernel/src/image_load.rs"]
#[allow(dead_code)]
mod image_load;
mod sync {
    pub struct SpinLock<T>(std::sync::Mutex<T>);
    impl<T> SpinLock<T> {
        pub const fn new(value: T) -> Self {
            Self(std::sync::Mutex::new(value))
        }
        pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.0.lock().unwrap()
        }
    }
}
#[path = "../../kernel/src/mm/frame.rs"]
#[allow(dead_code)]
mod frame;
use aether_core::mmap::{PhysRegion, MAX_MANAGED_FRAMES};
use aether_core::types::PhysAddr;

// One test owns the allocator's global state for this integration-test binary.
#[test]
fn first_fit_covers_word_edges_capacity_holes_reservations_and_reuse() {
    const BASE: u64 = 0x1000;
    const PAGE: u64 = 4096;
    // A top-of-address-space fragment has no complete frame. Once clipped
    // outside the bitmap it must not wrap to zero and free reserved holes.
    frame::init_from_regions(&[
        PhysRegion::new(BASE, BASE + PAGE).unwrap(),
        PhysRegion::new(u64::MAX - 7, u64::MAX).unwrap(),
    ]);
    assert_eq!(frame::alloc(), Some(PhysAddr(BASE)));
    assert_eq!(frame::alloc(), None, "clipped high fragment released holes");
    assert_eq!(frame::used(), frame::nframes());

    frame::init(u64::MAX - 7, u64::MAX);
    assert_eq!((frame::nframes(), frame::used()), (0, 0));
    assert_eq!(frame::alloc(), None);

    // The highest complete frame remains usable; the trailing partial page
    // does not become a second allocation. This is allocator arithmetic only.
    let high = u64::MAX - 2 * PAGE + 1;
    frame::init(high, u64::MAX);
    assert_eq!(frame::nframes(), 1);
    assert_eq!(frame::alloc(), Some(PhysAddr(high)));
    assert_eq!(frame::alloc(), None);
    frame::free(PhysAddr(high));
    assert_eq!(frame::alloc(), Some(PhysAddr(high)));

    // Public region fields can also describe empty/reversed input. Neither
    // may release any clipped hole or erase a valid low usable frame.
    frame::init_from_regions(&[
        PhysRegion::new(BASE, BASE + PAGE).unwrap(),
        PhysRegion { start: u64::MAX - 7, end: BASE },
        PhysRegion { start: u64::MAX, end: u64::MAX },
    ]);
    assert_eq!(frame::nframes(), 1);
    assert_eq!(frame::alloc(), Some(PhysAddr(BASE)));
    assert_eq!(frame::alloc(), None);

    for count in [
        0,
        1,
        63,
        64,
        65,
        127,
        128,
        129,
        511,
        512,
        513,
        MAX_MANAGED_FRAMES,
    ] {
        frame::init(BASE, BASE + count as u64 * PAGE);
        assert_eq!(frame::nframes(), count);
        assert_eq!(frame::used(), 0);
        for index in 0..count {
            assert_eq!(frame::alloc(), Some(PhysAddr(BASE + index as u64 * PAGE)));
            assert_eq!(frame::used(), index + 1);
        }
        assert_eq!(frame::alloc(), None);
        assert_eq!(frame::alloc(), None); // Exhaustion cannot change accounting.
        assert_eq!(frame::used(), count);
        if count != 0 {
            // Reopen slots across both word boundaries and the final partial
            // word, in descending order. Allocation must still be first-fit.
            let mut freed = vec![0, count - 1];
            freed.extend([63, 64, 127, 128].into_iter().filter(|i| *i < count));
            freed.sort_unstable();
            freed.dedup();
            for &i in freed.iter().rev() {
                frame::free(PhysAddr(BASE + i as u64 * PAGE));
            }
            for i in freed {
                assert_eq!(frame::alloc(), Some(PhysAddr(BASE + i as u64 * PAGE)));
            }
            assert_eq!(frame::alloc(), None);
            assert_eq!(frame::used(), count);
        }
    }

    // A full reserved word, followed by one usable frame. The partial final
    // word's padding must not be returned after that last frame is allocated.
    frame::init_from_regions(&[
        PhysRegion::new(BASE, BASE + PAGE).unwrap(),
        PhysRegion::new(BASE + 128 * PAGE, BASE + 129 * PAGE).unwrap(),
    ]);
    assert_eq!(frame::nframes(), 129);
    assert_eq!(frame::used(), 127);
    assert_eq!(frame::alloc(), Some(PhysAddr(BASE)));
    assert_eq!(frame::alloc(), Some(PhysAddr(BASE + 128 * PAGE)));
    assert_eq!(frame::alloc(), None);
    assert_eq!(frame::used(), 129);

    // Image reservation rollback clears bits in multiple words. Reallocation
    // must see the newly free lowest frame rather than keep a stale cursor.
    frame::init(BASE, BASE + 130 * PAGE);
    let held = frame::reserve_image_window(BASE + 63 * PAGE, BASE + 129 * PAGE).unwrap();
    assert_eq!(frame::used(), 66);
    for i in 0..63 {
        assert_eq!(frame::alloc(), Some(PhysAddr(BASE + i * PAGE)));
    }
    assert_eq!(frame::alloc(), Some(PhysAddr(BASE + 129 * PAGE)));
    assert_eq!(frame::alloc(), None);
    drop(held);
    assert_eq!(frame::used(), 64);
    for i in 63..129 {
        assert_eq!(frame::alloc(), Some(PhysAddr(BASE + i * PAGE)));
    }
    assert_eq!(frame::used(), 130);
    assert_eq!(frame::alloc(), None);

    // An interior address is not the frame returned by alloc. Reject every
    // possible nonzero offset at the pool edges and across a bitmap boundary.
    // Otherwise integer division in free rounds down and exposes a live page.
    for offset in 1..PAGE {
        for index in [0, 63, 64, 129] {
            frame::free(PhysAddr(BASE + index * PAGE + offset));
            assert_eq!(
                frame::used(),
                130,
                "interior free: frame {index}, offset {offset}"
            );
        }
    }
    for invalid in [
        0,
        BASE - 1,
        BASE + 130 * PAGE,
        u64::MAX & !(PAGE - 1),
        u64::MAX,
    ] {
        frame::free(PhysAddr(invalid));
        assert_eq!(frame::used(), 130);
    }
    assert_eq!(frame::alloc(), None); // All original frames remain allocated.

    // Exact frame addresses still release once and become first-fit again.
    for index in [0, 63, 64, 129] {
        let page = PhysAddr(BASE + index * PAGE);
        frame::free(page);
        assert_eq!(frame::used(), 129);
        frame::free(page);
        assert_eq!(frame::used(), 129); // Duplicate free is still a no-op.
        assert_eq!(frame::alloc(), Some(page));
        assert_eq!(frame::used(), 130);
        assert_eq!(frame::alloc(), None);
    }

    // Reversed byte ranges must not claim the page containing both endpoints.
    frame::init(BASE, BASE + 4 * PAGE);
    frame::reserve_range(BASE + 100, BASE + 50);
    assert_eq!(frame::used(), 0, "reversed reservation changed the bitmap");

    frame::reserve_range(BASE + 100, BASE + 100);
    assert_eq!(frame::used(), 0, "empty reservation changed the bitmap");

    // Compare exact allocated addresses with byte-range intersection, including
    // clipping, partial pages, repeated reservations and already-held frames.
    // The high window exercises arithmetic near u64::MAX; enormous input
    // ranges must finish after visiting at most the eight managed frames.
    for base in [BASE, (u64::MAX & !(PAGE - 1)) - 8 * PAGE] {
        let end = base + 8 * PAGE;
        let bounds = [
            0,
            base - 1,
            base,
            base + 1,
            base + PAGE - 1,
            base + PAGE,
            base + PAGE + 1,
            end - 1,
            end,
            end + 1,
            u64::MAX,
        ];
        for start in bounds {
            for stop in bounds {
                frame::init(base, end);
                assert_eq!(frame::alloc(), Some(PhysAddr(base)));
                let reserved = |i: u64| {
                    start < stop && start < base + (i + 1) * PAGE && base + i * PAGE < stop
                };
                let used = (0..8).filter(|&i| i == 0 || reserved(i)).count();
                frame::reserve_range(start, stop);
                assert_eq!(frame::used(), used, "range {start:#x}..{stop:#x}");
                frame::reserve_range(start, stop);
                assert_eq!(frame::used(), used, "reservation is idempotent");
                for i in (1..8).filter(|&i| !reserved(i)) {
                    assert_eq!(frame::alloc(), Some(PhysAddr(base + i * PAGE)));
                }
                assert_eq!(frame::alloc(), None);
                assert_eq!(frame::used(), 8);
            }
        }
    }
    frame::init(0, 0);
    frame::reserve_range(0, u64::MAX);
    assert_eq!(frame::used(), 0);
    assert_eq!(frame::alloc(), None);
}
