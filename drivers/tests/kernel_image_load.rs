//! Shared image transaction plus the actual kernel bitmap/guard implementation.
#[path = "../../kernel/src/image_load.rs"]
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
#[path = "../../kernel/src/aspace_alloc.rs"]
mod aspace_alloc;
#[allow(dead_code)]
#[path = "../../kernel/src/mm/frame.rs"]
mod frame;
#[path = "../../kernel/src/root_tables.rs"]
mod root_tables;
use image_load::{finish_load, Reservation};
use std::cell::{Cell, RefCell};

#[test]
fn reservation_refusals_are_atomic_for_occupied_holes_and_bad_bounds() {
    let initial = [0, 1 << 10, 0, 0, 0, 0, 0, 0];
    for (start, end, nframes) in [
        (0x1000, 0x201000, 512), // Occupied frame in the middle.
        (0x1001, 0x2000, 512),
        (0x1000, 0x2001, 512),
        (0x2000, 0x1000, 512),
        (0x1000, 0x1000, 512),
        (0, 0x1000, 512),
        (0x1000, 0x202000, 512),
        (0x1000, 0x201000, 511),
        (0x1000, 0x2000, 513),
        (u64::MAX - 4095, u64::MAX, 512),
    ] {
        let mut bits = initial;
        assert!(Reservation::claim(&mut bits, 0x1000, nframes, start, end).is_none());
        assert_eq!(bits, initial);
    }
}

#[test]
fn full_window_release_restores_exact_bitmap_without_touching_neighbors() {
    let mut bits = [0u64; 9];
    bits[8] = 0xF0;
    let initial = bits;
    let held = Reservation::claim(&mut bits, 0x1000, 576, 0x1000, 0x201000).unwrap();
    assert_eq!(held.pages(), 512);
    assert_eq!(bits[..8], [u64::MAX; 8]);
    assert_eq!(bits[8], initial[8]);
    assert_eq!(held.release(&mut bits), 512);
    assert_eq!(bits, initial);
}

#[test]
fn a_short_reservation_across_bitmap_words_leaves_both_neighbors_intact() {
    let mut bits = [1, 1 << 63];
    let original = bits;
    let held = Reservation::claim(&mut bits, 0, 128, 63 * 4096, 65 * 4096).unwrap();
    assert_eq!(bits, [1 | (1 << 63), (1 << 63) | 1]);
    held.release(&mut bits);
    assert_eq!(bits, original);
}

#[test]
fn real_allocator_reservation_rolls_back_refusal_and_commits_after_copy() {
    const LO: u64 = 0x2000;
    const HI: u64 = LO + 0x20_0000;
    frame::init(0x1000, 0x401000);
    let borrowed = frame::alloc().unwrap();
    assert_eq!(borrowed.0, 0x1000);
    let baseline = frame::used();
    assert!(frame::reserve_image_window(0x1000, 0x201000).is_none());
    assert_eq!(frame::used(), baseline);
    let sentinel = Cell::new([0xA5u8; 4]);
    let held = frame::reserve_image_window(LO, HI).unwrap();
    assert_eq!(frame::used(), baseline + 512);
    let refused = finish_load(
        held,
        || {
            let table = frame::alloc().unwrap();
            assert!(table.0 >= HI); // Reserved image pages cannot become page tables.
            frame::free(table);
            None
        },
        || {
            sentinel.set([0; 4]);
            panic!("refused preparation copied image");
        },
        frame::ImageReservation::commit,
    );
    assert_eq!(refused, None);
    assert_eq!(sentinel.get(), [0xA5; 4]);
    assert_eq!(frame::used(), baseline);
    // A dropped guard also rolls back before finish_load is even called.
    {
        let _held = frame::reserve_image_window(LO, HI).unwrap();
    }
    assert_eq!(frame::used(), baseline);
    // Refuse metadata after real private-table allocation/build. Both the
    // tables and image guard must return, without copy or an ownership prefix.
    let mut full = root_tables::RootTables::<0, 2>::new();
    let held = frame::reserve_image_window(LO, HI).unwrap();
    let refused = finish_load(
        held,
        || {
            aspace_alloc::build_private::<2>(
                || frame::alloc().map(|p| p.0),
                |pa| frame::free(aether_core::types::PhysAddr(pa)),
                |tables| Some(tables[0]),
                |root, tables| full.record_image(root, tables, (LO, HI)),
            )
        },
        || panic!("metadata refusal copied image"),
        frame::ImageReservation::commit,
    );
    assert_eq!(refused, None);
    assert_eq!(frame::used(), baseline);
    assert_eq!(sentinel.get(), [0xA5; 4]);
    let records = RefCell::new(root_tables::RootTables::<1, 2>::new());
    let events = RefCell::new(Vec::new());
    let held = frame::reserve_image_window(LO, HI).unwrap();
    let root = finish_load(
        held,
        || {
            events.borrow_mut().push("prepare");
            let root = frame::alloc().unwrap().0;
            assert!(records.borrow_mut().record_image(root, &[root], (LO, HI)));
            Some(root)
        },
        || {
            events.borrow_mut().push("copy");
            let r = records.borrow();
            // The span is queryable before copying any image byte.
            let root = HI;
            assert_eq!(r.image(root), Some((LO, HI)));
            assert_eq!(r.frames(root), Some(&[root][..]));
            sentinel.set([0x5A; 4]);
        },
        |held| {
            events.borrow_mut().push("commit");
            held.commit();
        },
    )
    .unwrap();
    assert_eq!(*events.borrow(), ["prepare", "copy", "commit"]);
    assert_eq!(sentinel.get(), [0x5A; 4]);
    assert_eq!(root, HI);
    assert_eq!(records.borrow().image(root), Some((LO, HI)));
    assert_eq!(frame::used(), baseline + 513);
    assert!(frame::reserve_image_window(LO, HI).is_none());
    assert!(frame::reserve_image_window(HI, 0x402000).is_none());
    assert_eq!(frame::used(), baseline + 513);
    frame::free(borrowed);
    frame::free(aether_core::types::PhysAddr(root));
    assert_eq!(frame::used(), 512); // Committed image pages stay reserved.
}
