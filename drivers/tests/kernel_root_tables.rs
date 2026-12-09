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
