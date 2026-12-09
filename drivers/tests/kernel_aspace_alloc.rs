//! The actual ownership helper used by all three native aspace constructors.
#[path = "../../kernel/src/aspace_alloc.rs"]
mod aspace_alloc;
use aspace_alloc::build_private;
use std::cell::{Cell, RefCell};

fn allocation_failures<const N: usize>() {
    for fail in 0..N {
        let attempted = Cell::new(0);
        let freed = RefCell::new(Vec::new());
        let result = build_private::<N>(
            || {
                let i = attempted.get();
                attempted.set(i + 1);
                (i != fail).then_some((i as u64 + 1) * 0x1000)
            },
            |p| freed.borrow_mut().push(p),
            |_| panic!("partial allocation must not start building"),
            |_, _| panic!("partial allocation must not record ownership"),
        );
        assert_eq!(result, None);
        assert_eq!(attempted.get(), fail + 1);
        assert_eq!(
            *freed.borrow(),
            (1..=fail)
                .rev()
                .map(|i| i as u64 * 0x1000)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn x86_allocation_failure_at_every_stage_releases_exact_owned_prefix() {
    allocation_failures::<4>();
}

#[test]
fn riscv_aarch64_allocation_failure_at_every_stage_releases_exact_owned_prefix() {
    allocation_failures::<2>();
}

#[test]
fn late_validation_refusal_releases_all_private_frames_after_building() {
    let next = Cell::new(0);
    let private = RefCell::new([0u64; 2]);
    let borrowed = [0xAAu64, 0xBB];
    let mut freed = Vec::new();
    let result = build_private::<2>(
        || {
            next.set(next.get() + 1);
            Some(next.get() * 0x1000)
        },
        |p| freed.push(p),
        |frames| {
            assert_eq!(frames, [0x1000, 0x2000]);
            // Represent writes into new tables before a missing-parent check.
            private.borrow_mut().copy_from_slice(&borrowed);
            None
        },
        |_, _| panic!("failed build must not record ownership"),
    );
    assert_eq!(result, None);
    assert_eq!(*private.borrow(), borrowed);
    assert_eq!(freed, [0x2000, 0x1000]);
}

#[test]
fn success_transfers_complete_owned_set_without_calling_free() {
    let frames = [0x1000, 0x2000, 0x3000, 0x4000];
    let mut allocated = 0;
    let result = build_private::<4>(
        || {
            let p = frames[allocated];
            allocated += 1;
            Some(p)
        },
        |_| panic!("committed frame freed"),
        |owned| {
            assert_eq!(owned, frames);
            Some(owned[0])
        },
        |root, owned| {
            assert_eq!(root, frames[0]);
            assert_eq!(owned, frames);
            true
        },
    );
    assert_eq!(allocated, 4);
    assert_eq!(result, Some(0x1000));
}
