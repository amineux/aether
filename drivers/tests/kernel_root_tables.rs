//! Exercise the actual boot-root ownership record and native build helper.
#[path = "../../kernel/src/aspace_alloc.rs"]
mod aspace_alloc;
#[path = "../../kernel/src/root_tables.rs"]
mod root_tables;
use root_tables::RootTables;
use std::cell::RefCell;

#[test]
fn initial_private_sets_remain_distinct_from_borrowed_tables() {
    let mut records = RootTables::<2, 4>::new();
    assert!(records.record(0x1000, &[0x1000, 0x2000, 0x3000, 0x4000]));
    assert!(records.record(0x5000, &[0x5000, 0x6000]));
    assert_eq!(
        records.frames(0x1000),
        Some(&[0x1000, 0x2000, 0x3000, 0x4000][..])
    );
    assert_eq!(records.frames(0x5000), Some(&[0x5000, 0x6000][..]));
    // A borrowed kernel table's address is not inferred from copied PTEs.
    assert_eq!(records.frames(0xA000), None);
    assert_eq!(records.frames(0), None);
    assert_eq!(records.frames(0x1001), None);
    assert!(!records.record(0x7000, &[0x7000, 0x8000])); // Full root table.
    assert_eq!(records.frames(0x7000), None);
}

#[test]
fn malformed_overlap_duplicate_and_oversize_records_preserve_all_prior_ownership() {
    let mut records = RootTables::<2, 4>::new();
    let held = [0x1000, 0x2000];
    assert!(records.record(held[0], &held));
    for (root, frames) in [
        (0, vec![0x3000]),
        (0x3001, vec![0x3001]),
        (0x3000, vec![]),
        (0x3000, vec![0x4000]), // Root absent from owned set.
        (0x3000, vec![0x3000, 0]),
        (0x3000, vec![0x3000, 0x4001]),
        (0x3000, vec![0x3000, 0x3000]),
        (0x3000, vec![0x3000, 0x2000]), // Another root's private frame.
        (0x1000, vec![0x1000, 0x4000]), // Existing root cannot be overwritten.
        (0x3000, vec![0x3000, 0x4000, 0x5000, 0x6000, 0x7000]),
    ] {
        assert!(!records.record(root, &frames));
        assert_eq!(records.frames(held[0]), Some(&held[..]));
        assert_eq!(records.frames(0x3000), None);
    }
    // Refused preflights must leave capacity for a valid complete record.
    assert!(records.record(0x3000, &[0x3000, 0x4000]));
    assert_eq!(records.frames(0x3000), Some(&[0x3000, 0x4000][..]));
}

#[test]
fn full_record_after_native_build_returns_private_frames_without_publishing_root() {
    let mut records = RootTables::<1, 4>::new();
    assert!(records.record(0x1000, &[0x1000, 0x2000]));
    let events = RefCell::new(Vec::new());
    let mut next = 0x3000;
    let root = aspace_alloc::build_private::<4>(
        || {
            let pa = next;
            next += 0x1000;
            Some(pa)
        },
        |pa| events.borrow_mut().push(("free", pa)),
        |frames| {
            events.borrow_mut().push(("built", frames[0]));
            Some(frames[0])
        },
        |root, frames| {
            events.borrow_mut().push(("record", root));
            records.record(root, frames)
        },
    );
    assert_eq!(root, None); // Caller cannot register a PCID or publish a root.
    assert_eq!(
        *events.borrow(),
        [
            ("built", 0x3000),
            ("record", 0x3000),
            ("free", 0x6000),
            ("free", 0x5000),
            ("free", 0x4000),
            ("free", 0x3000),
        ]
    );
    assert_eq!(records.frames(0x1000), Some(&[0x1000, 0x2000][..]));
    assert_eq!(records.frames(0x3000), None);
}

#[test]
fn root_is_returned_only_after_the_complete_private_set_is_recorded() {
    for count in [2, 4] {
        let mut records = RootTables::<1, 4>::new();
        let mut next = 0x1000;
        macro_rules! build {
            ($n:literal) => {
                aspace_alloc::build_private::<$n>(
                    || {
                        let pa = next;
                        next += 0x1000;
                        Some(pa)
                    },
                    |_| panic!("successful private frame freed"),
                    |frames| Some(frames[0]),
                    |root, frames| records.record(root, frames),
                )
            };
        }
        let root = if count == 2 { build!(2) } else { build!(4) }.unwrap();
        assert_eq!(root, 0x1000);
        let expected: Vec<_> = (1..=count).map(|i| i * 0x1000).collect();
        assert_eq!(records.frames(root), Some(expected.as_slice()));
    }
}

#[path = "../../kernel/src/page_transaction.rs"]
mod page_transaction;

#[test]
fn appended_batches_are_atomic_root_scoped_and_cannot_duplicate_any_owned_frame() {
    let mut records = RootTables::<2, 5>::new();
    assert!(records.record(0x1000, &[0x1000, 0x2000]));
    assert!(records.record(0x8000, &[0x8000, 0x9000]));
    for frames in [
        vec![0x3000, 0],
        vec![0x3000, 0x4001],
        vec![0x3000, 0x3000],
        vec![0x3000, 0x2000],
        vec![0x3000, 0x9000],
        vec![0x3000, 0x4000, 0x5000, 0x6000],
    ] {
        assert!(!records.append(0x1000, &frames));
        assert_eq!(records.frames(0x1000), Some(&[0x1000, 0x2000][..]));
        assert_eq!(records.frames(0x8000), Some(&[0x8000, 0x9000][..]));
    }
    for root in [0, 0x1001, 0xA000, (1u64 << 32) | 0x1000] {
        assert!(!records.append(root, &[0x3000]));
    }
    assert!(records.append(0x1000, &[0x3000, 0x4000, 0x5000]));
    assert!(!records.append(0x1000, &[0x6000])); // Exactly full.
    assert_eq!(
        records.frames(0x1000),
        Some(&[0x1000, 0x2000, 0x3000, 0x4000, 0x5000][..])
    );
    assert!(records.append(0x8000, &[0x6000])); // Peer capacity survives refusal.
    assert!(records.append(0x1000, &[]));
}

#[test]
fn refused_commit_preserves_the_journal_until_restore_invalidate_and_free() {
    let mut records = RootTables::<1, 2>::new();
    assert!(records.record(0x1000, &[0x1000, 0x2000]));
    let mut tx = page_transaction::PageTransaction::new();
    tx.allocate(|| Some(0x3000)).unwrap(); // Anonymous data.
    tx.allocate(|| Some(0x4000)).unwrap(); // Its new page table.
    let leaf = std::cell::Cell::new(0);
    assert!(tx.write(0x2000, 0x4007, |_| leaf.get(), |_, v| leaf.set(v)));
    assert!(!tx.commit(|frames| records.append(0x1000, frames)));
    assert_eq!(leaf.get(), 0x4007); // A refusal did not discard the undo entry.
    let events = RefCell::new(Vec::new());
    tx.rollback(
        |slot, old| {
            leaf.set(old);
            events.borrow_mut().push(("restore", slot));
        },
        || {
            assert_eq!(leaf.get(), 0);
            events.borrow_mut().push(("invalidate", 0));
        },
        |pa| events.borrow_mut().push(("free", pa)),
    );
    assert_eq!(
        *events.borrow(),
        [
            ("restore", 0x2000),
            ("invalidate", 0),
            ("free", 0x4000),
            ("free", 0x3000)
        ]
    );
    assert_eq!(records.frames(0x1000), Some(&[0x1000, 0x2000][..]));
    tx.rollback(
        |_, _| panic!("stale undo"),
        || {},
        |_| panic!("double free"),
    );
}

#[test]
fn committed_data_and_table_frames_remain_owned_after_journal_reset() {
    let mut records = RootTables::<1, 4>::new();
    assert!(records.record(0x1000, &[0x1000, 0x2000]));
    let mut tx = page_transaction::PageTransaction::new();
    tx.allocate(|| Some(0x3000)).unwrap();
    tx.allocate(|| Some(0x4000)).unwrap();
    assert!(tx.write(0x2000, 0x4007, |_| 0, |_, _| {}));
    assert!(tx.commit(|frames| records.append(0x1000, frames)));
    assert_eq!(
        records.frames(0x1000),
        Some(&[0x1000, 0x2000, 0x3000, 0x4000][..])
    );
    tx.rollback(
        |_, _| panic!("committed PTE undone"),
        || {},
        |_| panic!("live frame freed"),
    );
    // Refused transaction capacity cannot overwrite the already committed set.
    tx.allocate(|| Some(0x5000)).unwrap();
    assert!(!tx.commit(|frames| records.append(0x1000, frames)));
    let mut freed = Vec::new();
    tx.rollback(|_, _| {}, || {}, |pa| freed.push(pa));
    assert_eq!(freed, [0x5000]);
    assert_eq!(
        records.frames(0x1000),
        Some(&[0x1000, 0x2000, 0x3000, 0x4000][..])
    );
}

#[test]
fn second_root_refusal_cannot_publish_first_root_prefix() {
    let mut r = RootTables::<2, 3>::new();
    assert!(r.record(0x1000, &[0x1000, 0x2000]));
    assert!(r.record(0x8000, &[0x8000, 0x9000, 0xA000]));
    assert!(!r.append_pair((0x1000, &[0x3000]), Some((0x8000, &[0xB000]))));
    assert_eq!(r.frames(0x1000), Some(&[0x1000, 0x2000][..]));
    assert_eq!(r.frames(0x8000), Some(&[0x8000, 0x9000, 0xA000][..]));
    assert!(r.append_pair((0x1000, &[0x3000]), Some((0x8000, &[]))));
    assert_eq!(r.frames(0x1000), Some(&[0x1000, 0x2000, 0x3000][..]));
}

#[test]
fn pair_checks_pending_aliases_unknown_roots_and_same_root_before_publishing() {
    let mut r = RootTables::<2, 4>::new();
    assert!(r.record(0x1000, &[0x1000, 0x2000]));
    assert!(r.record(0x8000, &[0x8000, 0x9000]));
    for (root, frames) in [
        (0x8000, vec![0x3000]),
        (0xA000, vec![0x4000]),
        (0x1000, vec![0x4000]),
    ] {
        assert!(!r.append_pair((0x1000, &[0x3000]), Some((root, &frames))));
        assert_eq!(r.frames(0x1000), Some(&[0x1000, 0x2000][..]));
        assert_eq!(r.frames(0x8000), Some(&[0x8000, 0x9000][..]));
    }
    assert!(r.append_pair((0x1000, &[0x3000]), Some((0x8000, &[0x4000]))));
    assert!(r.append_pair((0x1000, &[]), None));
}

#[test]
fn refused_shared_setup_restores_both_roots_before_freeing_template_and_tables() {
    let mut r = RootTables::<2, 2>::new();
    assert!(r.record(0x1000, &[0x1000]));
    assert!(r.record(0x8000, &[0x8000, 0x9000]));
    let mut tx = page_transaction::PageTransaction::new();
    for pa in [0x7000, 0x3000, 0x4000] {
        assert_eq!(tx.allocate(|| Some(pa)), Some(pa));
    }
    assert!(tx.write(0x1010, 0x3007, |_| 0, |_, _| {}));
    assert!(tx.write(0x8010, 0x4007, |_| 0, |_, _| {}));
    assert!(!tx.commit(|_| r.record_cow(0x7000, (0x1000, &[0x3000]), Some((0x8000, &[0x4000])))));
    let events = RefCell::new(Vec::new());
    tx.rollback(
        |slot, _| events.borrow_mut().push(("restore", slot)),
        || {
            events.borrow_mut().push(("invalidate", 0x1000));
            events.borrow_mut().push(("invalidate", 0x8000));
        },
        |pa| events.borrow_mut().push(("free", pa)),
    );
    assert_eq!(
        *events.borrow(),
        [
            ("restore", 0x8010),
            ("restore", 0x1010),
            ("invalidate", 0x1000),
            ("invalidate", 0x8000),
            ("free", 0x4000),
            ("free", 0x3000),
            ("free", 0x7000)
        ]
    );
    assert_eq!(r.template_frame(), None);
    assert_eq!(r.template_refs(), 0);
    assert_eq!(r.frames(0x1000), Some(&[0x1000][..]));
    assert_eq!(r.frames(0x8000), Some(&[0x8000, 0x9000][..]));
}

#[test]
fn refused_private_copy_restores_readonly_leaf_without_freeing_shared_template() {
    let mut r = RootTables::<1, 1>::new();
    assert!(r.record(0x1000, &[0x1000]));
    assert!(r.record_cow(0x7000, (0x1000, &[]), None));
    let mut tx = page_transaction::PageTransaction::new();
    assert_eq!(tx.allocate(|| Some(0x3000)), Some(0x3000));
    let leaf = std::cell::Cell::new(0x7005);
    assert!(tx.write(0x2000, 0x3007, |_| leaf.get(), |_, v| leaf.set(v)));
    assert!(!tx.commit(|frames| r.break_cow(0x1000, 0x7000, frames)));
    let mut freed = Vec::new();
    tx.rollback(
        |_, old| leaf.set(old),
        || assert_eq!(leaf.get(), 0x7005),
        |pa| freed.push(pa),
    );
    assert_eq!(freed, [0x3000]);
    assert_eq!(r.template_for(0x1000), Some(0x7000));
    assert_eq!(r.template_refs(), 1);
    assert_eq!(r.frames(0x1000), Some(&[0x1000][..]));
}

#[test]
fn image_spans_are_exact_adjacent_and_separate_from_private_frame_capacity() {
    let mut r = RootTables::<2, 2>::new();
    let image = (0x20_0000, 0x40_0000);
    assert!(r.record_image(0x1000, &[0x1000], image));
    assert!(r.record_image(0x2000, &[0x2000], (image.1, image.1 + 0x1000)));
    assert_eq!(r.image(0x1000), Some(image));
    assert_eq!(r.image(0x2000), Some((image.1, image.1 + 0x1000)));
    for root in [0, 0x1001, 0x3000] {
        assert_eq!(r.image(root), None);
    }
    for pa in [image.0, image.1 - 0x1000, image.1] {
        assert!(!r.append(0x1000, &[pa])); // Includes peer image.
    }
    assert!(r.append(0x1000, &[image.1 + 0x1000])); // Exclusive endpoint.
    assert_eq!(r.frames(0x1000), Some(&[0x1000, image.1 + 0x1000][..]));
    assert_eq!(r.image(0x1000), Some(image));
}

#[test]
fn invalid_or_aliased_image_records_publish_neither_tables_nor_spans() {
    let mut r = RootTables::<2, 4>::new();
    let image = (0x20_0000, 0x40_0000);
    assert!(r.record_image(0x1000, &[0x1000, 0x2000], image));
    for span in [
        (0, 0x1000),
        (0x5001, 0x6000),
        (0x5000, 0x6001),
        (0x6000, 0x5000),
        (0x5000, 0x5000),
        (0x50_0000, 0x70_1000),
        (0x20_0000, 0x20_1000),
        (0x3F_F000, 0x40_1000),
        (0x1F_F000, 0x20_1000), // Overlap either end of prior image.
        (0x1000, 0x3000),       // Prior private tables.
        (0x8000, 0xA000),       // Incoming private tables.
        (u64::MAX - 0xFFF, 0),
    ] {
        assert!(!r.record_image(0x8000, &[0x8000, 0x9000], span));
        assert_eq!(r.frames(0x8000), None);
        assert_eq!(r.image(0x8000), None);
        assert_eq!(r.frames(0x1000), Some(&[0x1000, 0x2000][..]));
        assert_eq!(r.image(0x1000), Some(image));
    }
    // Table-only and image-bearing records must both refuse prior image aliases.
    assert!(!r.record(image.0, &[image.0]));
    assert!(!r.record_image(0x8000, &[0x8000, image.0], (0x50_0000, 0x60_0000)));
    assert!(r.record_image(0x8000, &[0x8000, 0x9000], (0x50_0000, 0x60_0000)));
}

#[test]
fn refused_image_metadata_preserves_capacity_and_two_root_cow_atomicity() {
    let mut r = RootTables::<2, 2>::new();
    assert!(r.record_image(0x1000, &[0x1000], (0x20_0000, 0x40_0000)));
    // Ordinary record validation must also leave no span on failure.
    for (root, frames) in [
        (0x8000, vec![]),
        (0x8000, vec![0x9000]),
        (0x8000, vec![0x8000, 0x9000, 0xA000]),
        (0x1000, vec![0x1000]),
    ] {
        assert!(!r.record_image(root, &frames, (0x50_0000, 0x60_0000)));
        assert_eq!(r.image(0x8000), None);
    }
    assert!(r.record_image(0x8000, &[0x8000], (0x50_0000, 0x60_0000)));
    assert!(!r.record_image(0xA000, &[0xA000], (0x70_0000, 0x80_0000)));
    assert!(!r.append_pair((0x1000, &[0x3000]), Some((0x8000, &[0x50_0000]))));
    assert_eq!(r.frames(0x1000), Some(&[0x1000][..]));
    assert_eq!(r.image(0x1000), Some((0x20_0000, 0x40_0000)));
    assert_eq!(r.image(0x8000), Some((0x50_0000, 0x60_0000)));
    assert_eq!(r.image(0xA000), None);
    assert!(r.append_pair((0x1000, &[0x3000]), Some((0x8000, &[0x9000]))));
}

#[test]
fn cow_root_references_detach_once_and_zero_references_do_not_release_template() {
    let mut r = RootTables::<3, 4>::new();
    assert!(r.record_image(0x1000, &[0x1000], (0x20_0000, 0x40_0000)));
    assert!(r.record(0x8000, &[0x8000]));
    assert!(r.record_cow(0x7000, (0x1000, &[0x2000]), Some((0x8000, &[0x9000]))));
    assert_eq!(r.template_frame(), Some(0x7000));
    for _ in 0..4 {
        assert_eq!(r.template_for(0x1000), Some(0x7000));
        assert_eq!(r.template_refs(), 2); // Reading/shared-root threads add no reference.
    }
    assert_eq!(r.template_for(0xA000), None);
    assert!(r.break_cow(0x1000, 0x7000, &[0x3000]));
    assert_eq!(r.template_for(0x1000), None);
    assert_eq!(r.template_for(0x8000), Some(0x7000));
    assert_eq!(r.template_refs(), 1);
    assert!(!r.break_cow(0x1000, 0x7000, &[0x4000])); // No double detach/append.
    assert_eq!(r.frames(0x1000), Some(&[0x1000, 0x2000, 0x3000][..]));
    assert!(r.break_cow(0x8000, 0x7000, &[0xA000]));
    assert_eq!(r.template_refs(), 0);
    assert_eq!(r.template_frame(), Some(0x7000)); // Global owner remains.
    assert!(!r.append(0x1000, &[0x7000]));
    assert!(!r.record(0x7000, &[0x7000]));
    assert!(!r.record_image(0xB000, &[0xB000], (0x7000, 0x8000)));
    assert!(!r.record_cow(0x6000, (0x1000, &[]), None)); // No template reuse.
    assert_eq!(r.image(0x1000), Some((0x20_0000, 0x40_0000)));
}

#[test]
fn cow_setup_refusals_preserve_all_tables_images_and_reference_capacity() {
    let mut r = RootTables::<2, 2>::new();
    assert!(r.record_image(0x1000, &[0x1000], (0x20_0000, 0x40_0000)));
    assert!(r.record(0x8000, &[0x8000, 0x9000]));
    for template in [0, 0x7001, 0x1000, 0x9000, 0x20_0000, 0x3F_F000, 0x3000] {
        assert!(!r.record_cow(template, (0x1000, &[0x3000]), Some((0x8000, &[]))));
        assert_eq!(r.template_frame(), None);
        assert_eq!(r.template_refs(), 0);
        assert_eq!(r.frames(0x1000), Some(&[0x1000][..]));
    }
    for (root, frames) in [
        (0x8000, vec![0xB000]),
        (0xA000, vec![]),
        (0, vec![]),
        (0x1000, vec![]),
    ] {
        assert!(!r.record_cow(0x7000, (0x1000, &[0x3000]), Some((root, &frames))));
        assert_eq!(r.template_frame(), None);
        assert_eq!(r.template_for(0x1000), None);
        assert_eq!(r.frames(0x1000), Some(&[0x1000][..]));
        assert_eq!(r.frames(0x8000), Some(&[0x8000, 0x9000][..]));
    }
    assert!(!r.record_cow(0x7000, (0xA000, &[]), None));
    assert!(r.record_cow(0x7000, (0x1000, &[0x3000]), Some((0x8000, &[]))));
    assert_eq!(r.template_refs(), 2);
    assert_eq!(r.image(0x1000), Some((0x20_0000, 0x40_0000)));
}

#[test]
fn refused_cow_copies_preserve_reference_and_private_records() {
    let mut r = RootTables::<2, 4>::new();
    assert!(r.record(0x1000, &[0x1000]));
    assert!(r.record(0x8000, &[0x8000]));
    assert!(r.record_cow(0x7000, (0x1000, &[]), Some((0x8000, &[]))));
    for (root, template, frames) in [
        (0x1000, 0x6000, vec![0x3000]),
        (0xA000, 0x7000, vec![0x3000]),
        (0x1000, 0x7000, vec![]),
        (0x1000, 0x7000, vec![0x3000, 0x4000]),
        (0x1000, 0x7000, vec![0x7000]),
        (0x1000, 0x7000, vec![0x8000]),
        (0x1000, 0x7000, vec![0x3001]),
        (0x1000, 0x7000, vec![0]),
    ] {
        assert!(!r.break_cow(root, template, &frames));
        assert_eq!(r.template_refs(), 2);
        assert_eq!(r.template_for(0x1000), Some(0x7000));
        assert_eq!(r.template_for(0x8000), Some(0x7000));
        assert_eq!(r.frames(0x1000), Some(&[0x1000][..]));
    }
    assert!(r.break_cow(0x1000, 0x7000, &[0x3000]));
    assert_eq!(r.template_refs(), 1);
}

#[test]
fn journal_commit_transfers_private_copy_and_template_reference_together() {
    let mut r = RootTables::<1, 2>::new();
    assert!(r.record(0x1000, &[0x1000]));
    assert!(r.record_cow(0x7000, (0x1000, &[]), None));
    let mut tx = page_transaction::PageTransaction::new();
    assert_eq!(tx.allocate(|| Some(0x3000)), Some(0x3000));
    let leaf = std::cell::Cell::new(0x7005);
    assert!(tx.write(0x2000, 0x3007, |_| leaf.get(), |_, v| leaf.set(v)));
    assert_eq!(r.template_refs(), 1); // Until PTE write/invalidation can commit.
    assert!(tx.commit(|frames| r.break_cow(0x1000, 0x7000, frames)));
    assert_eq!(r.frames(0x1000), Some(&[0x1000, 0x3000][..]));
    assert_eq!(r.template_for(0x1000), None);
    assert_eq!(r.template_refs(), 0);
    assert_eq!(r.template_frame(), Some(0x7000));
    tx.rollback(
        |_, _| panic!("committed copy undone"),
        || {},
        |_| panic!("live frame freed"),
    );
    assert_eq!(leaf.get(), 0x3007);
}
