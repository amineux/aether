//! Exact handle/reuse guards called by task::alloc_tid and user_root.
#[path = "../../kernel/src/thread_exit.rs"]
mod thread_exit;
#[path = "../../kernel/src/thread_id.rs"]
mod thread_id;

#[test]
fn generations_keep_the_slot_but_never_accept_a_stale_or_truncated_handle() {
    for slot in 1..thread_id::SLOTS as u32 {
        let mut id = slot;
        for _ in 0..1000 {
            let next = thread_id::reuse(id, 8, 0x1000, 0x5000, 0x8000, 288).unwrap();
            assert_eq!(thread_id::slot(next), slot as usize);
            assert!(thread_id::matches(u64::from(next), next));
            assert!(!thread_id::matches(u64::from(id), next));
            assert!(!thread_id::matches((1 << 32) | u64::from(next), next));
            id = next;
        }
    }
    assert!(!thread_id::matches(0, 0));
    assert!(!thread_id::matches(u64::MAX, 7));
}

#[test]
fn current_stack_overlap_bad_bounds_and_wrap_refuse_reuse() {
    for current in [4, 12, 20] {
        assert_eq!(
            thread_id::reuse(4, current, 0x1000, 0x5000, 0x8000, 176),
            None
        );
    }
    for (lo, size) in [
        (0, 176),
        (0xFFF, 2),
        (0x1000, 176),
        (0x4FFF, 176),
        (0x8000, 0),
        (u64::MAX, 2),
    ] {
        assert_eq!(thread_id::reuse(4, 2, 0x1000, 0x5000, lo, size), None);
    }
    assert_eq!(thread_id::reuse(4, 2, 0x1000, 0x1000, 0x8000, 176), None);
    assert_eq!(thread_id::reuse(0, 2, 0x1000, 0x5000, 0x8000, 176), None);
    assert_eq!(thread_id::reuse(8, 2, 0x1000, 0x5000, 0x8000, 176), None);
    for id in u32::MAX - 7..=u32::MAX {
        assert_eq!(thread_id::reuse(id, 0, 0x1000, 0x5000, 0x8000, 176), None);
    }
    assert_eq!(
        thread_id::reuse(4, 2, 0x1000, 0x5000, 0x5000, 176),
        Some(12)
    );
    assert_eq!(thread_id::reuse(4, 2, 0x1000, 0x5000, 0xF00, 256), Some(12));
}

#[test]
fn queue_retirement_and_repeated_generations_cannot_wake_an_old_handle() {
    use aether_core::fabric::EndpointId;
    use aether_core::preempt::CpuQueue;
    let mut q = CpuQueue::new();
    q.spawn(2);
    q.spawn(4);
    q.ensure_running();
    let mut child = 4;
    for _ in 0..1000 {
        assert_eq!(q.yield_now(), Some(child));
        assert_eq!(
            thread_exit::retire_shared(&mut q, child, 0x1000, |_| Some(0x1000)),
            Some(2)
        );
        let next = thread_id::reuse(child, 2, 0x1000, 0x5000, 0x8000, 288).unwrap();
        assert!(q.spawn(next));
        assert!(!q.wake_recv_one(EndpointId(1), child));
        assert!(!q.wake_accel_one(1, child));
        assert!(!q.slots.iter().any(|s| s.id == child));
        child = next;
    }
}
