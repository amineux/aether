//! CP-shaped fence / timeline: submit → wait → complete (or timeout).
//!
//! This is a **software model** of what a command processor would retire:
//! a named [`TimelineId`], monotonic seq ([`FenceId`]), in-order retire,
//! and a credit limit on outstanding seqs. It is **not** a silicon
//! timeline, not a CUDA stream, not a Vulkan timeline product, and not
//! a hardware fence unit.
//!
//! Scoped (chiplet / package; Wave/Cu alias Chiplet) timelines, Fleet-shaped
//! hierarchical counters, and SoftCCT (CPElide-shaped last-writer
//! elision) live in [`crate::chipsync::SoftChipletSync`]. That is
//! **not** UCIe sync, not a coherence protocol, not a Vulkan / ROCm
//! product, and not ChipletFleet placement.
//!
//! Hardware-shaped (what a CP mailbox / IRQ would name):
//! - [`Timeline::submit`] allocates the next seq and takes a credit.
//! - [`Timeline::wait`] polls the retired watermark (`retired >= seq`).
//! - [`Timeline::complete`] is in-order retire (the IRQ path).
//!
//! Soft-only overlays (not what a device writes):
//! - [`Timeline::timeout`] releases a credit without claiming an IRQ.
//! - Credit accounting itself is the partition QoS meter.
//!
//! `wait_for` on submit records a predecessor. An already-issued but
//! not-yet-retired pred is allowed (the CP would stall). A never-issued
//! pred is refused. That is not the old "refuse submit until pred
//! completes" host-side shortcut.

use crate::partition::{PartitionError, PartitionId, PartitionProfile};

/// Named timeline a CP would address. Defaults to the partition id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimelineId(pub u32);

/// Monotonic sequence on a timeline.
///
/// This is the value stored in `AccelJobDesc.fence_id` and `CpCmd`
/// (`u64`, ABI-stable). It is a seq, not a CUDA event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FenceId(pub u64);

/// Software bound on outstanding seqs. Partition credits may be lower.
pub const MAX_IN_FLIGHT: u32 = 32;

/// A point on a named timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fence {
    pub id: FenceId,
    pub timeline: TimelineId,
    pub partition: PartitionId,
    pub wait_for: Option<FenceId>,
    pub submitted: bool,
    pub completed: bool,
    pub timed_out: bool,
}

impl Fence {
    pub const fn new(id: FenceId, timeline: TimelineId, partition: PartitionId) -> Self {
        Self {
            id,
            timeline,
            partition,
            wait_for: None,
            submitted: false,
            completed: false,
            timed_out: false,
        }
    }

    pub const fn after(mut self, pred: FenceId) -> Self {
        self.wait_for = Some(pred);
        self
    }

    /// Seq a CP would retire. Same as `id.0`.
    pub const fn seq(self) -> u64 {
        self.id.0
    }

    const fn after_opt(mut self, pred: Option<FenceId>) -> Self {
        self.wait_for = pred;
        self
    }
}

/// Per-partition credit + CP-shaped fence timeline.
pub struct Timeline {
    id: TimelineId,
    partition: PartitionId,
    next: u64,
    retired: u64,
    in_flight: u32,
    /// `wait_for` seq of outstanding jobs, index 0 = next to retire.
    preds: [Option<u64>; MAX_IN_FLIGHT as usize],
    /// Timeout outcomes for the most recent 32 retirements, newest in bit 0.
    timeout_bits: u32,
    /// Queries at/below an evicted timeout cannot safely infer success.
    forgotten_through: u64,
}

impl Timeline {
    /// Timeline id equals the partition id (the usual QEMU / Soft-CP case).
    pub const fn new(partition: PartitionId) -> Self {
        Self::named(TimelineId(partition.0), partition)
    }

    /// Named timeline. SoftChipletSync uses one id per [`crate::chipsync::SyncScope`].
    pub const fn named(id: TimelineId, partition: PartitionId) -> Self {
        Self {
            id,
            partition,
            next: 1,
            retired: 0,
            in_flight: 0,
            preds: [None; MAX_IN_FLIGHT as usize],
            timeout_bits: 0,
            forgotten_through: 0,
        }
    }

    pub const fn id(&self) -> TimelineId {
        self.id
    }

    pub const fn partition(&self) -> PartitionId {
        self.partition
    }

    /// Next seq a submit would allocate.
    pub const fn next_seq(&self) -> u64 {
        self.next
    }

    /// Retired watermark: every seq `<= retired` has complete or timeout.
    pub const fn retired(&self) -> u64 {
        self.retired
    }

    pub const fn in_flight(&self) -> u32 {
        self.in_flight
    }

    fn issued(&self, id: FenceId) -> bool {
        id.0 > 0 && id.0 < self.next
    }

    fn snapshot(&self, id: FenceId, wait_for: Option<FenceId>) -> Fence {
        let settled = id.0 > 0 && id.0 <= self.retired;
        let timed_out = settled && self.retired - id.0 < 32
            && self.timeout_bits & (1u32 << (self.retired - id.0)) != 0;
        Fence {
            id,
            timeline: self.id,
            partition: self.partition,
            wait_for,
            submitted: self.issued(id) || settled,
            completed: settled && !timed_out,
            timed_out,
        }
    }

    /// Allocate the next seq and take a credit.
    ///
    /// `wait_for` must be a previously issued seq, or `None`. An issued
    /// but not-yet-retired pred is allowed (CP stall). A never-issued
    /// pred is [`PartitionError::FenceNotReady`].
    /// Sequence exhaustion also returns `FenceNotReady` without changing
    /// credits or predecessors. `u64::MAX` is reserved as the exhausted next
    /// sequence; issued IDs never wrap or reuse the zero/no-fence sentinel.
    pub fn submit(
        &mut self,
        profile: &PartitionProfile,
        wait_for: Option<FenceId>,
    ) -> Result<Fence, PartitionError> {
        if profile.id.0 != self.partition.0 {
            return Err(PartitionError::Unbound);
        }
        if self.in_flight >= profile.qos.credits || self.in_flight >= MAX_IN_FLIGHT {
            return Err(PartitionError::CreditExhausted);
        }
        if let Some(w) = wait_for {
            if !self.issued(w) && w.0 != 0 {
                return Err(PartitionError::FenceNotReady);
            }
            if w.0 == 0 {
                return Err(PartitionError::FenceNotReady);
            }
        }
        let next = self.next.checked_add(1).ok_or(PartitionError::FenceNotReady)?;
        let seq = FenceId(self.next);
        self.preds[self.in_flight as usize] = wait_for.map(|w| w.0);
        self.next = next;
        self.in_flight += 1;
        Ok(Fence {
            submitted: true,
            ..Fence::new(seq, self.id, self.partition).after_opt(wait_for)
        })
    }

    /// Poll the retired watermark. Does not consume a credit.
    /// Timeout outcomes are retained for 32 retirements. At/below the latest
    /// evicted timeout, return `FenceNotReady` rather than infer completion.
    /// Callers needing permanent outcomes must retain returned Fence records.
    pub fn wait(&self, id: FenceId) -> Result<Fence, PartitionError> {
        if id.0 == 0 || id.0 <= self.forgotten_through || id.0 > self.retired || id.0 >= self.next {
            return Err(PartitionError::FenceNotReady);
        }
        Ok(self.snapshot(id, None))
    }

    /// In-order CP retire. `id` must be `retired + 1`.
    ///
    /// If that seq named a `wait_for` that is not yet retired, refuse
    /// ([`PartitionError::FenceNotReady`]) — a CP would not retire it.
    pub fn complete(&mut self, id: FenceId) -> Result<Fence, PartitionError> {
        self.settle(id, false)
    }

    /// Software timeout: release the head credit without claiming an IRQ.
    ///
    /// Same in-order rule as [`Self::complete`]. The watermark advances
    /// so the timeline is not stuck; [`Self::wait`] reports `timed_out`
    /// and a later [`Self::complete`] of this seq is refused.
    pub fn timeout(&mut self, id: FenceId) -> Result<Fence, PartitionError> {
        self.settle(id, true)
    }

    /// IRQ helper: retire a named seq. `0` means the job named no fence.
    pub fn retire_seq(&mut self, fence_id: u64) -> Result<Option<Fence>, PartitionError> {
        if fence_id == 0 {
            return Ok(None);
        }
        self.complete(FenceId(fence_id)).map(Some)
    }

    fn settle(&mut self, id: FenceId, timed_out: bool) -> Result<Fence, PartitionError> {
        if self.in_flight == 0 || id.0 != self.retired + 1 || id.0 >= self.next {
            return Err(if id.0 > 0 && id.0 <= self.retired {
                PartitionError::Unbound
            } else {
                PartitionError::FenceNotReady
            });
        }
        let wait_for = self.preds[0].map(FenceId);
        if !timed_out {
            if let Some(pred) = wait_for {
                if pred.0 > self.retired {
                    return Err(PartitionError::FenceNotReady);
                }
            }
        }
        self.shift_preds();
        self.in_flight -= 1;
        self.retired = id.0;
        if self.timeout_bits & (1u32 << 31) != 0 {
            self.forgotten_through = id.0 - 32;
        }
        self.timeout_bits = (self.timeout_bits << 1) | u32::from(timed_out);
        Ok(Fence {
            id,
            timeline: self.id,
            partition: self.partition,
            wait_for,
            submitted: true,
            completed: !timed_out,
            timed_out,
        })
    }

    fn shift_preds(&mut self) {
        let n = self.in_flight as usize;
        if n <= 1 {
            self.preds[0] = None;
            return;
        }
        for i in 0..n - 1 {
            self.preds[i] = self.preds[i + 1];
        }
        self.preds[n - 1] = None;
    }
}

/// Host red-team fence-not-ready clip: wait before complete on
/// [`Timeline`]. Issued-but-not-retired → [`PartitionError::FenceNotReady`].
/// Sell needle is `[redteam] attack=fence-not-ready` — existing path only;
/// **not** [`PartitionError::CreditExhausted`] / qos-credits (different
/// error, different trigger), not the fence-timeout-frees-credit stretch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FenceNotReadyReport {
    pub submitted: bool,
    pub wait_before: bool,
    pub after_complete: bool,
}

impl FenceNotReadyReport {
    pub fn all_ok(&self) -> bool {
        self.submitted && self.wait_before && self.after_complete
    }
}

/// Thin wait-before-complete demo. Uses [`Timeline`] + [`PartitionProfile`]
/// only — no CapTable, no opcodes, no BAR0.
pub fn run_fence_not_ready_demo() -> FenceNotReadyReport {
    use crate::partition::{BlastRadius, PartitionId, PartitionProfile, QosBudget, SpatialSlice};
    use crate::types::ChipletId;

    let p = PartitionProfile::new(
        PartitionId(1),
        SpatialSlice::single_chiplet(ChipletId(0), 0b1, 0b1),
        QosBudget {
            bw_mbps: 1000,
            credits: 4,
        },
        BlastRadius {
            max_nodes: 4,
            max_hops: 1,
        },
    );
    let mut t = Timeline::new(PartitionId(1));

    let a = t.submit(&p, None);
    let submitted = a.is_ok() && t.in_flight() == 1;

    // Wait before retire → FenceNotReady (watermark not advanced).
    let wait_before = match &a {
        Ok(af) => t.wait(af.id) == Err(PartitionError::FenceNotReady),
        Err(_) => false,
    };

    // Complete then wait succeeds — not a stuck timeline.
    let after_complete = match a {
        Ok(af) => {
            t.complete(af.id).is_ok()
                && t.wait(af.id).map(|f| f.completed).unwrap_or(false)
                && t.retired() == 1
                && t.in_flight() == 0
        }
        Err(_) => false,
    };

    FenceNotReadyReport {
        submitted,
        wait_before,
        after_complete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition::{BlastRadius, PartitionId, PartitionProfile, QosBudget, SpatialSlice};
    use crate::types::ChipletId;

    fn profile(credits: u32) -> PartitionProfile {
        PartitionProfile::new(
            PartitionId(1),
            SpatialSlice::single_chiplet(ChipletId(0), 2, 0b1),
            QosBudget {
                bw_mbps: 100,
                credits,
            },
            BlastRadius {
                max_nodes: 2,
                max_hops: 1,
            },
        )
    }

    #[test]
    fn submit_wait_complete() {
        let p = profile(2);
        let mut t = Timeline::new(PartitionId(1));
        assert_eq!(t.id(), TimelineId(1));
        let a = t.submit(&p, None).unwrap();
        assert!(a.submitted);
        assert_eq!(a.seq(), 1);
        assert_eq!(a.timeline, TimelineId(1));
        assert_eq!(t.wait(a.id), Err(PartitionError::FenceNotReady));
        let done = t.complete(a.id).unwrap();
        assert!(done.completed);
        assert!(!done.timed_out);
        let ready = t.wait(a.id).unwrap();
        assert!(ready.completed);
        assert_eq!(t.retired(), 1);
        assert_eq!(t.in_flight(), 0);
    }

    #[test]
    fn sequence_exhaustion_preserves_pending_fence_and_credit() {
        let p = profile(2);
        let mut t = Timeline::new(PartitionId(1));
        t.next = u64::MAX - 1;
        t.retired = u64::MAX - 2;
        let last = t.submit(&p, Some(FenceId(t.retired))).unwrap();
        assert_eq!(last.id, FenceId(u64::MAX - 1));
        let preds = t.preds;
        assert_eq!(t.submit(&p, Some(last.id)), Err(PartitionError::FenceNotReady));
        assert_eq!(t.next_seq(), u64::MAX);
        assert_eq!(t.in_flight(), 1);
        assert_eq!(t.preds, preds);
        assert!(t.complete(last.id).unwrap().completed);
        assert!(t.wait(last.id).unwrap().completed);
        assert_eq!(t.in_flight(), 0);
        assert_eq!(t.submit(&p, None), Err(PartitionError::FenceNotReady));
        assert_eq!(t.retired(), u64::MAX - 1);
        assert_eq!(t.next_seq(), u64::MAX);
        assert_eq!(t.in_flight(), 0);
        assert!(t.preds.iter().all(Option::is_none));
        assert_eq!(t.wait(FenceId(0)), Err(PartitionError::FenceNotReady));
        assert_eq!(t.wait(FenceId(u64::MAX)), Err(PartitionError::FenceNotReady));
    }

    #[test]
    fn credit_exhausted_refuses() {
        let p = profile(1);
        let mut t = Timeline::new(PartitionId(1));
        let a = t.submit(&p, None).unwrap();
        assert_eq!(t.submit(&p, None), Err(PartitionError::CreditExhausted));
        t.complete(a.id).unwrap();
        assert!(t.submit(&p, Some(a.id)).unwrap().submitted);
    }

    #[test]
    fn timeout_refuses_later_complete() {
        let p = profile(2);
        let mut t = Timeline::new(PartitionId(1));
        let a = t.submit(&p, None).unwrap();
        let timed = t.timeout(a.id).unwrap();
        assert!(timed.timed_out);
        assert!(!timed.completed);
        assert_eq!(t.complete(a.id), Err(PartitionError::Unbound));
        let seen = t.wait(a.id).unwrap();
        assert!(seen.timed_out);
        assert!(!seen.completed);
        assert_eq!(t.in_flight(), 0);
    }

    #[test]
    fn multiple_timeouts_never_become_successful_completions() {
        let p = profile(4);
        let mut t = Timeline::new(PartitionId(1));
        let a = t.submit(&p, None).unwrap();
        let b = t.submit(&p, Some(a.id)).unwrap();
        let c = t.submit(&p, Some(b.id)).unwrap();
        t.timeout(a.id).unwrap();
        t.complete(b.id).unwrap();
        t.timeout(c.id).unwrap();
        for id in [a.id, c.id] {
            let seen = t.wait(id).unwrap();
            assert!(seen.timed_out);
            assert!(!seen.completed);
            assert_eq!(t.complete(id), Err(PartitionError::Unbound));
        }
        assert!(t.wait(b.id).unwrap().completed);
        assert_eq!(t.in_flight(), 0);
    }

    #[test]
    fn evicted_timeout_status_is_refused_not_reported_successful() {
        let p = profile(1);
        let mut t = Timeline::new(PartitionId(1));
        let success = t.submit(&p, None).unwrap();
        t.complete(success.id).unwrap();
        let first = t.submit(&p, None).unwrap();
        t.timeout(first.id).unwrap();
        for _ in 0..31 {
            let f = t.submit(&p, None).unwrap();
            t.complete(f.id).unwrap();
        }
        assert!(t.wait(first.id).unwrap().timed_out);
        let f = t.submit(&p, None).unwrap();
        t.complete(f.id).unwrap();
        assert_eq!(t.wait(first.id), Err(PartitionError::FenceNotReady));
        assert_eq!(t.wait(success.id), Err(PartitionError::FenceNotReady));
        assert!(t.wait(FenceId(3)).unwrap().completed);
        assert!(t.wait(f.id).unwrap().completed);
        assert_eq!(t.retired(), 34);
        assert_eq!(t.in_flight(), 0);
    }

    #[test]
    fn successful_history_survives_without_evicted_timeouts() {
        let p = profile(1);
        let mut t = Timeline::new(PartitionId(1));
        for _ in 0..70 {
            let f = t.submit(&p, None).unwrap();
            t.complete(f.id).unwrap();
        }
        assert!(t.wait(FenceId(1)).unwrap().completed);
    }

    #[test]
    fn never_issued_wait_for_refused() {
        let p = profile(4);
        let mut t = Timeline::new(PartitionId(1));
        assert_eq!(
            t.submit(&p, Some(FenceId(99))),
            Err(PartitionError::FenceNotReady)
        );
        assert_eq!(t.wait(FenceId(99)), Err(PartitionError::FenceNotReady));
    }

    #[test]
    fn multi_job_in_order() {
        let p = profile(4);
        let mut t = Timeline::named(TimelineId(7), PartitionId(1));
        let a = t.submit(&p, None).unwrap();
        // Issued-but-not-retired pred is allowed (CP stall). Soft-only
        // "refuse submit until pred completes" is not the model.
        let b = t.submit(&p, Some(a.id)).unwrap();
        assert_eq!(b.wait_for, Some(a.id));
        assert_eq!(t.wait(a.id), Err(PartitionError::FenceNotReady));
        assert_eq!(t.wait(b.id), Err(PartitionError::FenceNotReady));
        assert_eq!(t.complete(b.id), Err(PartitionError::FenceNotReady));
        t.complete(a.id).unwrap();
        assert!(t.wait(a.id).unwrap().completed);
        assert_eq!(t.wait(b.id), Err(PartitionError::FenceNotReady));
        t.complete(b.id).unwrap();
        assert!(t.wait(b.id).unwrap().completed);
        assert_eq!(t.retired(), 2);
        assert_eq!(t.in_flight(), 0);
    }

    #[test]
    fn retire_seq_zero_is_noop() {
        let p = profile(1);
        let mut t = Timeline::new(PartitionId(1));
        let a = t.submit(&p, None).unwrap();
        assert!(t.retire_seq(0).unwrap().is_none());
        assert_eq!(t.in_flight(), 1);
        assert!(t.retire_seq(a.seq()).unwrap().unwrap().completed);
    }

    #[test]
    fn unbound_profile_refused() {
        let p = profile(2);
        let mut t = Timeline::new(PartitionId(2));
        assert_eq!(t.submit(&p, None), Err(PartitionError::Unbound));
    }

    #[test]
    fn fence_not_ready_demo_wait_before_complete() {
        let r = run_fence_not_ready_demo();
        assert!(r.submitted, "submit admits");
        assert!(r.wait_before, "wait before retire → FenceNotReady");
        assert!(r.after_complete, "complete then wait succeeds");
        assert!(r.all_ok());
    }

    #[test]
    fn refused_submits_consume_no_seq_or_credit() {
        let p = profile(2);
        let mut t = Timeline::new(PartitionId(1));
        // FenceId(0) is "no fence", never a predecessor.
        assert_eq!(
            t.submit(&p, Some(FenceId(0))),
            Err(PartitionError::FenceNotReady)
        );
        let other = PartitionProfile::new(
            PartitionId(2),
            SpatialSlice::single_chiplet(ChipletId(0), 2, 0b1),
            QosBudget {
                bw_mbps: 100,
                credits: 2,
            },
            BlastRadius {
                max_nodes: 2,
                max_hops: 1,
            },
        );
        assert_eq!(t.submit(&other, None), Err(PartitionError::Unbound));
        assert_eq!(t.next_seq(), 1);
        assert_eq!(t.in_flight(), 0);
        let a = t.submit(&p, None).unwrap();
        assert_eq!(a.seq(), 1);
        // The just-issued head is a valid pred; one past it is not.
        assert_eq!(
            t.submit(&p, Some(FenceId(2))),
            Err(PartitionError::FenceNotReady)
        );
        let b = t.submit(&p, Some(a.id)).unwrap();
        assert_eq!(b.seq(), 2);
        assert_eq!(t.submit(&p, None), Err(PartitionError::CreditExhausted));
        assert_eq!(t.next_seq(), 3);
        assert_eq!(t.in_flight(), 2);
    }

    #[test]
    fn software_cap_bounds_in_flight_above_partition_credits() {
        let p = profile(MAX_IN_FLIGHT * 2);
        let mut t = Timeline::new(PartitionId(1));
        for i in 0..MAX_IN_FLIGHT {
            let pred = if i == 0 {
                None
            } else {
                Some(FenceId(i as u64))
            };
            assert!(t.submit(&p, pred).is_ok(), "submit {i}");
        }
        assert_eq!(t.in_flight(), MAX_IN_FLIGHT);
        assert_eq!(t.submit(&p, None), Err(PartitionError::CreditExhausted));
        // Retiring all of them in order drains the pred queue end to end.
        for seq in 1..=MAX_IN_FLIGHT as u64 {
            let done = t.complete(FenceId(seq)).unwrap();
            let want = if seq == 1 {
                None
            } else {
                Some(FenceId(seq - 1))
            };
            assert_eq!(done.wait_for, want, "seq {seq}");
        }
        assert_eq!(t.in_flight(), 0);
        assert_eq!(t.retired(), MAX_IN_FLIGHT as u64);
        assert!(t.submit(&p, None).is_ok());
    }

    #[test]
    fn settle_refusal_order_and_errors() {
        let p = profile(4);
        let mut t = Timeline::new(PartitionId(1));
        // Empty timeline: nothing to retire.
        assert_eq!(t.complete(FenceId(1)), Err(PartitionError::FenceNotReady));
        assert_eq!(t.timeout(FenceId(1)), Err(PartitionError::FenceNotReady));
        let a = t.submit(&p, None).unwrap();
        let b = t.submit(&p, None).unwrap();
        // Seq 0, out-of-order head and never-issued seqs are not ready.
        assert_eq!(t.complete(FenceId(0)), Err(PartitionError::FenceNotReady));
        assert_eq!(t.complete(b.id), Err(PartitionError::FenceNotReady));
        assert_eq!(t.timeout(b.id), Err(PartitionError::FenceNotReady));
        assert_eq!(t.complete(FenceId(3)), Err(PartitionError::FenceNotReady));
        assert_eq!(t.retired(), 0);
        assert_eq!(t.in_flight(), 2);
        t.complete(a.id).unwrap();
        // Already retired: Unbound, whether or not work is still in flight.
        assert_eq!(t.complete(a.id), Err(PartitionError::Unbound));
        assert_eq!(t.timeout(a.id), Err(PartitionError::Unbound));
        assert_eq!(t.retire_seq(a.seq()), Err(PartitionError::Unbound));
        t.complete(b.id).unwrap();
        assert_eq!(t.in_flight(), 0);
        assert_eq!(t.complete(b.id), Err(PartitionError::Unbound));
        assert_eq!(t.retired(), 2);
    }

    #[test]
    fn timeout_then_complete_keeps_both_states_and_preds() {
        let p = profile(4);
        let mut t = Timeline::named(TimelineId(9), PartitionId(1));
        assert_eq!(t.id(), TimelineId(9));
        assert_eq!(t.partition(), PartitionId(1));
        let a = t.submit(&p, None).unwrap();
        let b = t.submit(&p, Some(a.id)).unwrap();
        assert_eq!(b.timeline, TimelineId(9));
        assert_eq!(b.partition, PartitionId(1));
        let timed = t.timeout(a.id).unwrap();
        assert_eq!(timed.wait_for, None);
        // The timed-out pred is settled, so its successor can retire.
        let done = t.complete(b.id).unwrap();
        assert_eq!(done.wait_for, Some(a.id));
        assert!(done.completed && !done.timed_out);
        let seen_a = t.wait(a.id).unwrap();
        assert!(seen_a.submitted && seen_a.timed_out && !seen_a.completed);
        let seen_b = t.wait(b.id).unwrap();
        assert!(seen_b.submitted && seen_b.completed && !seen_b.timed_out);
        assert_eq!(seen_b.timeline, TimelineId(9));
        assert_eq!(t.wait(FenceId(0)), Err(PartitionError::FenceNotReady));
        assert_eq!(t.wait(FenceId(3)), Err(PartitionError::FenceNotReady));
    }

    #[test]
    fn fence_builders_and_report_gating() {
        let f = Fence::new(FenceId(5), TimelineId(2), PartitionId(3));
        assert_eq!(f.seq(), 5);
        assert_eq!(f.wait_for, None);
        assert!(!f.submitted && !f.completed && !f.timed_out);
        assert_eq!(f.after(FenceId(4)).wait_for, Some(FenceId(4)));
        assert_eq!(f.after(FenceId(4)).seq(), 5);

        let full = FenceNotReadyReport {
            submitted: true,
            wait_before: true,
            after_complete: true,
        };
        assert!(full.all_ok());
        for i in 0..3 {
            let mut r = full;
            match i {
                0 => r.submitted = false,
                1 => r.wait_before = false,
                _ => r.after_complete = false,
            }
            assert!(!r.all_ok(), "FenceNotReadyReport field {i}");
        }
        assert_eq!(run_fence_not_ready_demo(), run_fence_not_ready_demo());
    }

    fn profile_for(id: u32, credits: u32) -> PartitionProfile {
        PartitionProfile::new(
            PartitionId(id),
            SpatialSlice::single_chiplet(ChipletId(0), 2, 0b1),
            QosBudget {
                bw_mbps: 100,
                credits,
            },
            BlastRadius {
                max_nodes: 2,
                max_hops: 1,
            },
        )
    }

    fn snap(t: &Timeline) -> (TimelineId, PartitionId, u64, u64, u32) {
        (
            t.id(),
            t.partition(),
            t.next_seq(),
            t.retired(),
            t.in_flight(),
        )
    }

    #[test]
    fn overlap_two_timelines_keep_independent_seq_and_credits() {
        let pa = profile_for(1, 2);
        let pb = profile_for(2, 3);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let a0 = ta.submit(&pa, None).unwrap();
        let a1 = ta.submit(&pa, Some(a0.id)).unwrap();
        let b0 = tb.submit(&pb, None).unwrap();

        assert_eq!(a0.seq(), 1);
        assert_eq!(a1.seq(), 2);
        assert_eq!(b0.seq(), 1);
        assert_eq!(a0.partition, PartitionId(1));
        assert_eq!(b0.partition, PartitionId(2));
        assert_eq!(ta.in_flight(), 2);
        assert_eq!(tb.in_flight(), 1);
        assert_eq!(ta.next_seq(), 3);
        assert_eq!(tb.next_seq(), 2);
        assert_eq!(ta.retired(), 0);
        assert_eq!(tb.retired(), 0);
    }

    #[test]
    fn overlap_credit_exhaustion_on_a_leaves_b_budget() {
        let pa = profile_for(1, 1);
        let pb = profile_for(2, 2);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let a0 = ta.submit(&pa, None).unwrap();
        assert_eq!(ta.submit(&pa, None), Err(PartitionError::CreditExhausted));
        assert_eq!(ta.in_flight(), 1);
        assert_eq!(ta.next_seq(), 2);

        let b0 = tb.submit(&pb, None).unwrap();
        let b1 = tb.submit(&pb, None).unwrap();
        assert_eq!(b0.seq(), 1);
        assert_eq!(b1.seq(), 2);
        assert_eq!(tb.in_flight(), 2);
        assert_eq!(tb.submit(&pb, None), Err(PartitionError::CreditExhausted));

        // A's exhausted meter did not consume or restore B's remaining credit.
        assert_eq!(ta.in_flight(), 1);
        assert_eq!(ta.wait(a0.id), Err(PartitionError::FenceNotReady));
        ta.complete(a0.id).unwrap();
        assert!(ta.submit(&pa, None).is_ok());
        assert_eq!(tb.in_flight(), 2);
        assert_eq!(tb.next_seq(), 3);
        assert_eq!(tb.retired(), 0);
    }

    #[test]
    fn overlap_complete_and_timeout_on_a_do_not_advance_b() {
        let pa = profile_for(1, 2);
        let pb = profile_for(2, 2);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let a0 = ta.submit(&pa, None).unwrap();
        let a1 = ta.submit(&pa, None).unwrap();
        let b0 = tb.submit(&pb, None).unwrap();
        let before_b = snap(&tb);

        ta.complete(a0.id).unwrap();
        ta.timeout(a1.id).unwrap();
        assert_eq!(ta.retired(), 2);
        assert_eq!(ta.in_flight(), 0);
        assert!(ta.wait(a0.id).unwrap().completed);
        assert!(ta.wait(a1.id).unwrap().timed_out);

        assert_eq!(snap(&tb), before_b);
        assert_eq!(tb.wait(b0.id), Err(PartitionError::FenceNotReady));
        tb.complete(b0.id).unwrap();
        assert!(tb.wait(b0.id).unwrap().completed);
        assert_eq!(tb.retired(), 1);
        assert_eq!(ta.retired(), 2);
    }

    #[test]
    fn overlap_wait_on_b_cannot_observe_a_seqs() {
        let pa = profile_for(1, 2);
        let pb = profile_for(2, 2);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let a0 = ta.submit(&pa, None).unwrap();
        ta.complete(a0.id).unwrap();
        assert!(ta.wait(a0.id).unwrap().completed);

        // B has issued nothing: A's retired seq 1 is not visible on B.
        assert_eq!(tb.wait(a0.id), Err(PartitionError::FenceNotReady));
        assert_eq!(tb.retired(), 0);
        assert_eq!(tb.next_seq(), 1);

        let b0 = tb.submit(&pb, None).unwrap();
        assert_eq!(b0.seq(), a0.seq());
        // Same numeric seq, independent records: B still cannot wait until B retires.
        assert_eq!(tb.wait(b0.id), Err(PartitionError::FenceNotReady));
        tb.complete(b0.id).unwrap();
        let seen_b = tb.wait(b0.id).unwrap();
        assert!(seen_b.completed);
        assert_eq!(seen_b.partition, PartitionId(2));
        assert_eq!(seen_b.timeline, TimelineId(2));
        let seen_a = ta.wait(a0.id).unwrap();
        assert_eq!(seen_a.partition, PartitionId(1));
        assert_eq!(seen_a.timeline, TimelineId(1));
    }

    #[test]
    fn overlap_foreign_profile_submit_leaves_both_timelines() {
        let pa = profile_for(1, 2);
        let pb = profile_for(2, 2);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let a0 = ta.submit(&pa, None).unwrap();
        let b0 = tb.submit(&pb, None).unwrap();
        let before_a = snap(&ta);
        let before_b = snap(&tb);

        assert_eq!(ta.submit(&pb, None), Err(PartitionError::Unbound));
        assert_eq!(tb.submit(&pa, None), Err(PartitionError::Unbound));
        assert_eq!(ta.submit(&pb, Some(a0.id)), Err(PartitionError::Unbound));
        assert_eq!(tb.submit(&pa, Some(b0.id)), Err(PartitionError::Unbound));

        assert_eq!(snap(&ta), before_a);
        assert_eq!(snap(&tb), before_b);
        assert_eq!(ta.wait(a0.id), Err(PartitionError::FenceNotReady));
        assert_eq!(tb.wait(b0.id), Err(PartitionError::FenceNotReady));

        // Owner submits still allocate the next seq; refusal left no hole.
        let a1 = ta.submit(&pa, Some(a0.id)).unwrap();
        let b1 = tb.submit(&pb, Some(b0.id)).unwrap();
        assert_eq!(a1.seq(), 2);
        assert_eq!(b1.seq(), 2);
    }

    #[test]
    fn overlap_max_in_flight_on_a_does_not_delay_b() {
        let pa = profile_for(1, MAX_IN_FLIGHT * 2);
        let pb = profile_for(2, 2);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        for _ in 0..MAX_IN_FLIGHT {
            ta.submit(&pa, None).unwrap();
        }
        assert_eq!(ta.in_flight(), MAX_IN_FLIGHT);
        assert_eq!(ta.submit(&pa, None), Err(PartitionError::CreditExhausted));

        let b0 = tb.submit(&pb, None).unwrap();
        let b1 = tb.submit(&pb, None).unwrap();
        assert_eq!(b0.seq(), 1);
        assert_eq!(b1.seq(), 2);
        assert_eq!(tb.in_flight(), 2);
        tb.complete(b0.id).unwrap();
        tb.complete(b1.id).unwrap();
        assert_eq!(tb.retired(), 2);
        assert_eq!(tb.in_flight(), 0);

        // A's software cap is unchanged by B draining its own timeline.
        assert_eq!(ta.in_flight(), MAX_IN_FLIGHT);
        assert_eq!(ta.next_seq(), MAX_IN_FLIGHT as u64 + 1);
        assert_eq!(ta.retired(), 0);
        assert_eq!(ta.complete(FenceId(1)).unwrap().seq(), 1);
        assert!(ta.submit(&pa, None).is_ok());
    }

    #[test]
    fn overlap_refused_complete_on_a_leaves_b_ready_to_retire() {
        let pa = profile_for(1, 3);
        let pb = profile_for(2, 2);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let a0 = ta.submit(&pa, None).unwrap();
        let a1 = ta.submit(&pa, Some(a0.id)).unwrap();
        let b0 = tb.submit(&pb, None).unwrap();
        let before_a = snap(&ta);
        let before_b = snap(&tb);

        // Out-of-order and predecessor-not-ready refuses stay on A.
        assert_eq!(ta.complete(a1.id), Err(PartitionError::FenceNotReady));
        assert_eq!(ta.timeout(a1.id), Err(PartitionError::FenceNotReady));
        assert_eq!(snap(&ta), before_a);
        assert_eq!(snap(&tb), before_b);

        tb.complete(b0.id).unwrap();
        assert!(tb.wait(b0.id).unwrap().completed);
        assert_eq!(tb.in_flight(), 0);
        assert_eq!(snap(&ta), before_a);

        ta.complete(a0.id).unwrap();
        ta.complete(a1.id).unwrap();
        assert_eq!(ta.retired(), 2);
        assert_eq!(tb.retired(), 1);
    }

    #[test]
    fn overlap_timeout_history_on_a_does_not_poison_b_wait() {
        let pa = profile_for(1, 1);
        let pb = profile_for(2, 1);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        let b_ok = tb.submit(&pb, None).unwrap();
        tb.complete(b_ok.id).unwrap();
        assert!(tb.wait(b_ok.id).unwrap().completed);

        let first = ta.submit(&pa, None).unwrap();
        ta.timeout(first.id).unwrap();
        for _ in 0..32 {
            let f = ta.submit(&pa, None).unwrap();
            ta.complete(f.id).unwrap();
        }
        // A's timeout bit has been evicted; A refuses to infer success.
        assert_eq!(ta.wait(first.id), Err(PartitionError::FenceNotReady));
        assert_eq!(ta.retired(), 33);

        // B's earlier successful seq is still observable on B.
        let seen = tb.wait(b_ok.id).unwrap();
        assert!(seen.completed);
        assert!(!seen.timed_out);
        assert_eq!(tb.retired(), 1);
        assert_eq!(tb.next_seq(), 2);
        let b_next = tb.submit(&pb, None).unwrap();
        assert_eq!(b_next.seq(), 2);
        tb.complete(b_next.id).unwrap();
        assert!(tb.wait(b_next.id).unwrap().completed);
    }

    #[test]
    fn overlap_exact_credit_boundary_is_per_timeline() {
        let pa = profile_for(1, 2);
        let pb = profile_for(2, 4);
        let mut ta = Timeline::new(PartitionId(1));
        let mut tb = Timeline::new(PartitionId(2));

        ta.submit(&pa, None).unwrap();
        assert_eq!(ta.in_flight(), 1);
        // A still has one credit; B has a larger unused budget.
        let a_last = ta.submit(&pa, None).unwrap();
        assert_eq!(a_last.seq(), 2);
        assert_eq!(ta.submit(&pa, None), Err(PartitionError::CreditExhausted));
        assert_eq!(ta.in_flight(), pa.qos.credits);

        for i in 1..=pb.qos.credits {
            let f = tb.submit(&pb, None).unwrap();
            assert_eq!(f.seq(), i as u64);
        }
        assert_eq!(tb.in_flight(), pb.qos.credits);
        assert_eq!(tb.submit(&pb, None), Err(PartitionError::CreditExhausted));
        assert_eq!(ta.in_flight(), 2);
        assert_eq!(ta.next_seq(), 3);

        tb.timeout(FenceId(1)).unwrap();
        assert!(tb.submit(&pb, None).is_ok());
        assert_eq!(tb.in_flight(), 4);
        // Freeing B's credit does not reopen A's exhausted meter.
        assert_eq!(ta.submit(&pa, None), Err(PartitionError::CreditExhausted));
        assert_eq!(ta.in_flight(), 2);
    }
}
