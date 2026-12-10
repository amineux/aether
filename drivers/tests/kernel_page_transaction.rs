//! Exercise the exact bounded journal used by the kernel's mmap path.
#[path = "../../kernel/src/page_transaction.rs"]
mod page_transaction;
use page_transaction::{PageTransaction, MAX_PAGES};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

#[test]
fn rollback_restores_repeated_leaf_and_parent_writes_before_freeing_frames() {
    let memory = RefCell::new(BTreeMap::from([(0x1000, 0x83), (0x2000, 0)]));
    let events = RefCell::new(Vec::new());
    let mut tx = PageTransaction::new();
    assert_eq!(tx.allocate(|| Some(0x3000)), Some(0x3000));
    assert_eq!(tx.allocate(|| Some(0x4000)), Some(0x4000));
    for (slot, value) in [(0x1000, 0x3001), (0x2000, 0x4007), (0x2000, 0x4005)] {
        assert!(tx.write(
            slot,
            value,
            |p| memory.borrow()[&p],
            |p, v| {
                memory.borrow_mut().insert(p, v);
            }
        ));
    }
    tx.rollback(
        |p, v| {
            events.borrow_mut().push(("restore", p));
            memory.borrow_mut().insert(p, v);
        },
        || events.borrow_mut().push(("invalidate", 0)),
        |p| events.borrow_mut().push(("free", p)),
    );
    assert_eq!(
        *memory.borrow(),
        BTreeMap::from([(0x1000, 0x83), (0x2000, 0)])
    );
    assert_eq!(
        *events.borrow(),
        [
            ("restore", 0x2000),
            ("restore", 0x2000),
            ("restore", 0x1000),
            ("invalidate", 0),
            ("free", 0x4000),
            ("free", 0x3000),
        ]
    );
    // A second rollback cannot free a frame twice or replay stale writes.
    tx.rollback(
        |_, _| panic!("stale write"),
        || {},
        |_| panic!("double free"),
    );
}

#[test]
fn allocator_failure_records_no_phantom_frame_but_releases_prior_allocations() {
    let mut tx = PageTransaction::new();
    assert_eq!(tx.allocate(|| Some(0x1000)), Some(0x1000));
    assert_eq!(tx.allocate(|| None), None);
    let mut freed = Vec::new();
    tx.rollback(|_, _| panic!("no edits"), || {}, |p| freed.push(p));
    assert_eq!(freed, [0x1000]);
}

#[test]
fn frame_capacity_refuses_before_allocating_and_rollback_returns_every_frame() {
    let mut tx = PageTransaction::new();
    // Covers 16 data pages plus up to one new table per page (more than the
    // current single-table grow windows need).
    for i in 1..=MAX_PAGES * 2 {
        assert_eq!(
            tx.allocate(|| Some(i as u64 * 0x1000)),
            Some(i as u64 * 0x1000)
        );
    }
    assert_eq!(
        tx.allocate(|| panic!("capacity checked after allocation")),
        None
    );
    let mut freed = Vec::new();
    tx.rollback(|_, _| {}, || {}, |p| freed.push(p));
    assert_eq!(
        freed,
        (1..=MAX_PAGES * 2)
            .rev()
            .map(|i| i as u64 * 0x1000)
            .collect::<Vec<_>>()
    );
}

#[test]
fn write_capacity_refuses_without_mutation_and_restores_full_prefix() {
    let mut tx = PageTransaction::new();
    let leaf = Cell::new(0);
    for i in 1..=MAX_PAGES * 4 {
        assert!(tx.write(0x1000, i as u64, |_| leaf.get(), |_, v| leaf.set(v)));
    }
    let last = leaf.get();
    assert!(!tx.write(
        0x1000,
        last + 1,
        |_| leaf.get(),
        |_, _| panic!("unrecorded write")
    ));
    assert_eq!(leaf.get(), last);
    // An unchanged PTE needs no journal space.
    assert!(tx.write(
        0x1000,
        last,
        |_| leaf.get(),
        |_, _| panic!("redundant write")
    ));
    tx.rollback(|_, v| leaf.set(v), || {}, |_| {});
    assert_eq!(leaf.get(), 0);
}

#[test]
fn commit_transfers_frames_and_mapping_ownership_without_later_undo() {
    let mut tx = PageTransaction::new();
    assert_eq!(tx.allocate(|| Some(0x1000)), Some(0x1000));
    let leaf = Cell::new(0);
    assert!(tx.write(0x2000, 0x1007, |_| leaf.get(), |_, v| leaf.set(v)));
    assert!(tx.commit(|_| true));
    tx.rollback(
        |_, _| panic!("committed mapping"),
        || {},
        |_| panic!("committed frame"),
    );
    assert_eq!(leaf.get(), 0x1007);
    // The bounded metadata can be reused for a later independent transaction.
    assert_eq!(tx.allocate(|| Some(0x3000)), Some(0x3000));
    let mut freed = Vec::new();
    tx.rollback(|_, _| {}, || {}, |p| freed.push(p));
    assert_eq!(freed, [0x3000]);
}
