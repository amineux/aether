//! LeaseLab host-model admission and locality planner.
//!
//! This is executable host logic for the epoch-scoped locality lease in
//! `docs/research/LEASELAB.md`. It is **not** a kernel feature, not hardware
//! isolation, and not a measured accelerator result. Soft SMMU and the
//! existing KV-grant demo remain software.
//!
//! Lease tuple (doc names):
//! `(tenant, region, byte_range, rights, epoch, completion_fence)`.
//!
//! The browser sketch in `site/js/lease-model.mjs` checks tenant, epoch,
//! write permission and a `[0, bytes)` grant. Where that sketch disagrees
//! with the doc, this module follows the doc: the grant carries a region
//! and an explicit byte range, rights are read/write, and admission also
//! checks the completion fence. Fence id `0` is the invalid / no-fence
//! sentinel used by [`crate::fence`].
//!
//! [`verify_lease_admission`] refusal order, first match wins:
//! 1. [`LeaseAdmissionError::TenantMismatch`]
//! 2. [`LeaseAdmissionError::RegionMismatch`]
//! 3. [`LeaseAdmissionError::ReadNotGranted`] /
//!    [`LeaseAdmissionError::ReadOnlyWrite`]
//! 4. [`LeaseAdmissionError::RangeOverflow`] /
//!    [`LeaseAdmissionError::RangeOutOfBounds`]
//! 5. [`LeaseAdmissionError::StaleEpoch`]
//! 6. [`LeaseAdmissionError::InvalidCompletionFence`] /
//!    [`LeaseAdmissionError::UnsignalledCompletionFence`]
//!
//! [`plan_locality`] compares integer-scaled completion estimates from the
//! analytical model and, on equal cost, prefers [`PlacementPath::CopyLocal`],
//! then [`PlacementPath::ExecNearState`], then [`PlacementPath::RemoteRead`].

use crate::types::TenantId;

/// Compute microseconds per read pass. Scenario assumption from the
/// LeaseLab proposal, held equal across placement paths. Not a measurement.
pub const COMPUTE_US_PER_PASS: u64 = 200;

/// Half-open byte range `[offset, offset + length)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub offset: u64,
    pub length: u64,
}

impl ByteRange {
    pub const fn new(offset: u64, length: u64) -> Self {
        Self { offset, length }
    }

    /// Exclusive end, or `None` if `offset + length` overflows `u64`.
    pub const fn end(self) -> Option<u64> {
        self.offset.checked_add(self.length)
    }
}

/// Read / write rights named by the lease tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseRights {
    pub read: bool,
    pub write: bool,
}

impl LeaseRights {
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
    };
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
    };
}

/// Epoch-scoped locality lease.
///
/// `(tenant, region, byte_range, rights, epoch, completion_fence)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseTuple {
    pub tenant: TenantId,
    pub region: u32,
    pub byte_range: ByteRange,
    pub rights: LeaseRights,
    pub epoch: u64,
    pub completion_fence: u64,
}

/// Access a consumer asks to admit against a [`LeaseTuple`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseRequest {
    pub tenant: TenantId,
    pub region: u32,
    pub byte_range: ByteRange,
    pub write: bool,
}

/// Observed region state at admission. Host model only: `fence_watermark`
/// is the highest completion fence already signalled (`0` = none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseWorld {
    pub current_epoch: u64,
    pub fence_watermark: u64,
}

/// Named admission refusals. Fail closed; none of these grant access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseAdmissionError {
    TenantMismatch,
    RegionMismatch,
    ReadNotGranted,
    ReadOnlyWrite,
    RangeOutOfBounds,
    RangeOverflow,
    StaleEpoch,
    InvalidCompletionFence,
    UnsignalledCompletionFence,
}

/// Placement alternatives the cost comparator may select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementPath {
    /// Copy the KV bytes to a free tile, then compute there.
    CopyLocal,
    /// Execute next to the resident state under a local lease.
    ExecNearState,
    /// Keep the consumer remote and read the bytes across the fabric.
    RemoteRead,
}

/// Analytical planner inputs. Same units as the LeaseLab proposal:
/// binary bytes, decimal GB/s, contention as a percent in `0..100`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalityPlanInput {
    pub kv_bytes: u64,
    pub bandwidth_gb_s: u32,
    pub reuse: u32,
    pub contention_pct: u32,
    pub setup_us: u64,
}

impl LocalityPlanInput {
    /// Default scenario: 256 MiB, 64 GB/s, 4 passes, 25% contention, 20 μs setup.
    pub const DEFAULT: Self = Self {
        kv_bytes: 256 * 1_048_576,
        bandwidth_gb_s: 64,
        reuse: 4,
        contention_pct: 25,
        setup_us: 20,
    };
}

/// Selected path plus the integer-scaled costs used to compare alternatives.
///
/// Costs share the denominator `bandwidth_gb_s * 1000 * (100 - contention_pct)`
/// so the comparison stays in integers. They are not truncated microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalityPlan {
    pub selected: PlacementPath,
    pub copy_cost: u128,
    pub exec_near_cost: u128,
    pub remote_cost: u128,
}

fn range_contained(grant: ByteRange, request: ByteRange) -> Result<(), LeaseAdmissionError> {
    if grant.length == 0 || request.length == 0 {
        return Err(LeaseAdmissionError::RangeOutOfBounds);
    }
    let grant_end = grant.end().ok_or(LeaseAdmissionError::RangeOverflow)?;
    let request_end = request.end().ok_or(LeaseAdmissionError::RangeOverflow)?;
    if request.offset < grant.offset || request_end > grant_end {
        return Err(LeaseAdmissionError::RangeOutOfBounds);
    }
    Ok(())
}

/// Admit `request` against `lease` in `world`.
///
/// Checks follow the documented refusal order. A successful return is
/// host-model admission only; it does not install a translation, wait on
/// DMA, or prove hardware isolation.
pub fn verify_lease_admission(
    lease: &LeaseTuple,
    request: &LeaseRequest,
    world: LeaseWorld,
) -> Result<(), LeaseAdmissionError> {
    if request.tenant != lease.tenant {
        return Err(LeaseAdmissionError::TenantMismatch);
    }
    if request.region != lease.region {
        return Err(LeaseAdmissionError::RegionMismatch);
    }
    if request.write {
        if !lease.rights.write {
            return Err(LeaseAdmissionError::ReadOnlyWrite);
        }
    } else if !lease.rights.read {
        return Err(LeaseAdmissionError::ReadNotGranted);
    }
    range_contained(lease.byte_range, request.byte_range)?;
    if lease.epoch != world.current_epoch {
        return Err(LeaseAdmissionError::StaleEpoch);
    }
    if lease.completion_fence == 0 {
        return Err(LeaseAdmissionError::InvalidCompletionFence);
    }
    if lease.completion_fence > world.fence_watermark {
        return Err(LeaseAdmissionError::UnsignalledCompletionFence);
    }
    Ok(())
}

fn scaled_costs(input: LocalityPlanInput) -> Option<(u128, u128, u128)> {
    if input.kv_bytes == 0
        || input.bandwidth_gb_s == 0
        || input.reuse == 0
        || input.contention_pct >= 100
    {
        return None;
    }
    let bytes = input.kv_bytes as u128;
    let bandwidth = input.bandwidth_gb_s as u128;
    let reuse = input.reuse as u128;
    let contention = input.contention_pct as u128;
    let setup = input.setup_us as u128;
    let idle = 100u128.checked_sub(contention)?;
    // T_us = bytes / (bandwidth * 1000); W_us = C * q / (100 - q).
    let denom = bandwidth.checked_mul(1000)?.checked_mul(idle)?;
    let compute = (COMPUTE_US_PER_PASS as u128).checked_mul(reuse)?;
    let compute_scaled = compute.checked_mul(denom)?;
    let copy = bytes.checked_mul(idle)?.checked_add(compute_scaled)?;
    let wait_scaled = compute
        .checked_mul(contention)?
        .checked_mul(bandwidth)?
        .checked_mul(1000)?;
    let setup_scaled = setup.checked_mul(denom)?;
    let exec_near = setup_scaled
        .checked_add(wait_scaled)?
        .checked_add(compute_scaled)?;
    let remote = setup_scaled
        .checked_add(reuse.checked_mul(bytes)?.checked_mul(idle)?)?
        .checked_add(compute_scaled)?;
    Some((copy, exec_near, remote))
}

/// Select the minimum-cost placement path.
///
/// Tie-break, documented and deterministic: equal costs prefer
/// [`PlacementPath::CopyLocal`], then [`PlacementPath::ExecNearState`],
/// then [`PlacementPath::RemoteRead`]. Invalid inputs (`kv_bytes == 0`,
/// `bandwidth_gb_s == 0`, `reuse == 0`, `contention_pct >= 100`, or cost
/// overflow) return `None`.
pub fn plan_locality(input: LocalityPlanInput) -> Option<LocalityPlan> {
    let (copy_cost, exec_near_cost, remote_cost) = scaled_costs(input)?;
    let selected = if copy_cost <= exec_near_cost && copy_cost <= remote_cost {
        PlacementPath::CopyLocal
    } else if exec_near_cost <= remote_cost {
        PlacementPath::ExecNearState
    } else {
        PlacementPath::RemoteRead
    };
    Some(LocalityPlan {
        selected,
        copy_cost,
        exec_near_cost,
        remote_cost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease() -> LeaseTuple {
        LeaseTuple {
            tenant: TenantId(1),
            region: 7,
            byte_range: ByteRange::new(0, 128),
            rights: LeaseRights::READ_ONLY,
            epoch: 3,
            completion_fence: 4,
        }
    }

    fn request() -> LeaseRequest {
        LeaseRequest {
            tenant: TenantId(1),
            region: 7,
            byte_range: ByteRange::new(64, 64),
            write: false,
        }
    }

    fn world() -> LeaseWorld {
        LeaseWorld {
            current_epoch: 3,
            fence_watermark: 4,
        }
    }

    #[test]
    fn valid_grant_admits_exact_end_boundary() {
        assert_eq!(
            verify_lease_admission(&lease(), &request(), world()),
            Ok(())
        );
        let full = LeaseRequest {
            byte_range: ByteRange::new(0, 128),
            ..request()
        };
        assert_eq!(verify_lease_admission(&lease(), &full, world()), Ok(()));
        let write_lease = LeaseTuple {
            rights: LeaseRights::READ_WRITE,
            ..lease()
        };
        let write_req = LeaseRequest {
            write: true,
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&write_lease, &write_req, world()),
            Ok(())
        );
    }

    #[test]
    fn tenant_mismatch_is_refused() {
        let foreign = LeaseRequest {
            tenant: TenantId(2),
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &foreign, world()),
            Err(LeaseAdmissionError::TenantMismatch)
        );
    }

    #[test]
    fn region_mismatch_is_refused() {
        let other = LeaseRequest {
            region: 8,
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &other, world()),
            Err(LeaseAdmissionError::RegionMismatch)
        );
    }

    #[test]
    fn read_not_granted_is_refused() {
        let write_only = LeaseTuple {
            rights: LeaseRights {
                read: false,
                write: true,
            },
            ..lease()
        };
        assert_eq!(
            verify_lease_admission(&write_only, &request(), world()),
            Err(LeaseAdmissionError::ReadNotGranted)
        );
    }

    #[test]
    fn write_on_read_only_rights_is_refused() {
        let write_req = LeaseRequest {
            write: true,
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &write_req, world()),
            Err(LeaseAdmissionError::ReadOnlyWrite)
        );
    }

    #[test]
    fn byte_range_out_of_bounds_is_refused() {
        let past_end = LeaseRequest {
            byte_range: ByteRange::new(64, 65),
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &past_end, world()),
            Err(LeaseAdmissionError::RangeOutOfBounds)
        );
        let zero_len = LeaseRequest {
            byte_range: ByteRange::new(0, 0),
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &zero_len, world()),
            Err(LeaseAdmissionError::RangeOutOfBounds)
        );
        let before = LeaseTuple {
            byte_range: ByteRange::new(16, 32),
            ..lease()
        };
        let req = LeaseRequest {
            byte_range: ByteRange::new(8, 8),
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&before, &req, world()),
            Err(LeaseAdmissionError::RangeOutOfBounds)
        );
    }

    #[test]
    fn byte_range_overflow_at_u64_max_is_refused() {
        let grant = LeaseTuple {
            byte_range: ByteRange::new(0, u64::MAX),
            ..lease()
        };
        let last = LeaseRequest {
            byte_range: ByteRange::new(u64::MAX - 1, 1),
            ..request()
        };
        assert_eq!(verify_lease_admission(&grant, &last, world()), Ok(()));
        let whole = LeaseRequest {
            byte_range: ByteRange::new(0, u64::MAX),
            ..request()
        };
        assert_eq!(verify_lease_admission(&grant, &whole, world()), Ok(()));

        let wraps = LeaseRequest {
            byte_range: ByteRange::new(u64::MAX, 1),
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&grant, &wraps, world()),
            Err(LeaseAdmissionError::RangeOverflow)
        );
        let grant_wraps = LeaseTuple {
            byte_range: ByteRange::new(1, u64::MAX),
            ..lease()
        };
        assert_eq!(
            verify_lease_admission(&grant_wraps, &request(), world()),
            Err(LeaseAdmissionError::RangeOverflow)
        );
        let past = LeaseRequest {
            byte_range: ByteRange::new(u64::MAX - 1, 2),
            ..request()
        };
        assert_eq!(
            verify_lease_admission(&grant, &past, world()),
            Err(LeaseAdmissionError::RangeOverflow)
        );
    }

    #[test]
    fn stale_epoch_is_refused() {
        let later = LeaseWorld {
            current_epoch: 4,
            ..world()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &request(), later),
            Err(LeaseAdmissionError::StaleEpoch)
        );
    }

    #[test]
    fn invalid_completion_fence_is_refused() {
        let no_fence = LeaseTuple {
            completion_fence: 0,
            ..lease()
        };
        assert_eq!(
            verify_lease_admission(&no_fence, &request(), world()),
            Err(LeaseAdmissionError::InvalidCompletionFence)
        );
    }

    #[test]
    fn unsignalled_completion_fence_is_refused() {
        let pending = LeaseWorld {
            fence_watermark: 3,
            ..world()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &request(), pending),
            Err(LeaseAdmissionError::UnsignalledCompletionFence)
        );
        let none = LeaseWorld {
            fence_watermark: 0,
            ..world()
        };
        assert_eq!(
            verify_lease_admission(&lease(), &request(), none),
            Err(LeaseAdmissionError::UnsignalledCompletionFence)
        );
    }

    #[test]
    fn refusal_order_reports_the_first_failing_gate() {
        let broken_lease = LeaseTuple {
            rights: LeaseRights::READ_ONLY,
            epoch: 1,
            completion_fence: 0,
            byte_range: ByteRange::new(1, u64::MAX),
            ..lease()
        };
        let broken_req = LeaseRequest {
            tenant: TenantId(9),
            region: 99,
            byte_range: ByteRange::new(u64::MAX, 1),
            write: true,
        };
        let stale_world = LeaseWorld {
            current_epoch: 8,
            fence_watermark: 0,
        };
        assert_eq!(
            verify_lease_admission(&broken_lease, &broken_req, stale_world),
            Err(LeaseAdmissionError::TenantMismatch)
        );

        let same_tenant = LeaseRequest {
            tenant: TenantId(1),
            ..broken_req
        };
        assert_eq!(
            verify_lease_admission(&broken_lease, &same_tenant, stale_world),
            Err(LeaseAdmissionError::RegionMismatch)
        );

        let same_region = LeaseRequest {
            region: 7,
            ..same_tenant
        };
        assert_eq!(
            verify_lease_admission(&broken_lease, &same_region, stale_world),
            Err(LeaseAdmissionError::ReadOnlyWrite)
        );

        let read_req = LeaseRequest {
            write: false,
            ..same_region
        };
        assert_eq!(
            verify_lease_admission(&broken_lease, &read_req, stale_world),
            Err(LeaseAdmissionError::RangeOverflow)
        );

        let bounded = LeaseTuple {
            byte_range: ByteRange::new(0, 128),
            ..broken_lease
        };
        let oob = LeaseRequest {
            byte_range: ByteRange::new(64, 65),
            write: false,
            ..same_region
        };
        assert_eq!(
            verify_lease_admission(&bounded, &oob, stale_world),
            Err(LeaseAdmissionError::RangeOutOfBounds)
        );

        assert_eq!(
            verify_lease_admission(&bounded, &request(), stale_world),
            Err(LeaseAdmissionError::StaleEpoch)
        );

        let epoch_ok = LeaseWorld {
            current_epoch: 1,
            fence_watermark: 0,
        };
        assert_eq!(
            verify_lease_admission(&bounded, &request(), epoch_ok),
            Err(LeaseAdmissionError::InvalidCompletionFence)
        );

        let unsignalled = LeaseTuple {
            completion_fence: 4,
            ..bounded
        };
        assert_eq!(
            verify_lease_admission(&unsignalled, &request(), epoch_ok),
            Err(LeaseAdmissionError::UnsignalledCompletionFence)
        );
    }

    #[test]
    fn default_scenario_selects_exec_near_state() {
        let plan = plan_locality(LocalityPlanInput::DEFAULT).expect("default inputs");
        assert_eq!(plan.selected, PlacementPath::ExecNearState);
        assert!(plan.exec_near_cost < plan.copy_cost);
        assert!(plan.copy_cost < plan.remote_cost);
    }

    #[test]
    fn small_payload_and_busy_tile_select_copy_local() {
        let small = LocalityPlanInput {
            kv_bytes: 1_048_576,
            bandwidth_gb_s: 64,
            reuse: 4,
            contention_pct: 0,
            setup_us: 20,
        };
        assert_eq!(
            plan_locality(small).map(|p| p.selected),
            Some(PlacementPath::CopyLocal)
        );
        let busy = LocalityPlanInput {
            kv_bytes: 64 * 1_048_576,
            contention_pct: 90,
            ..LocalityPlanInput::DEFAULT
        };
        assert_eq!(
            plan_locality(busy).map(|p| p.selected),
            Some(PlacementPath::CopyLocal)
        );
    }

    #[test]
    fn remote_read_wins_only_when_strictly_cheapest() {
        // Remote cannot beat copy under the published model when reuse >= 1
        // and setup >= 0. Keep a constructed cost check: if local wait is
        // huge and copy transfer is huge, remote still loses to copy.
        let plan = plan_locality(LocalityPlanInput {
            kv_bytes: 1_048_576,
            bandwidth_gb_s: 1,
            reuse: 1,
            contention_pct: 0,
            setup_us: 0,
        })
        .unwrap();
        assert!(plan.remote_cost >= plan.copy_cost);
        assert_ne!(plan.selected, PlacementPath::RemoteRead);
    }

    #[test]
    fn placement_ties_prefer_copy_then_exec_near_state() {
        // JS: 1 MiB, 256 GB/s, 1 pass, 95% contention, 0 setup.
        // Copy and remote estimates are equal; copying wins.
        let copy_remote_tie = LocalityPlanInput {
            kv_bytes: 1_048_576,
            bandwidth_gb_s: 256,
            reuse: 1,
            contention_pct: 95,
            setup_us: 0,
        };
        let plan = plan_locality(copy_remote_tie).unwrap();
        assert_eq!(plan.copy_cost, plan.remote_cost);
        assert!(plan.copy_cost < plan.exec_near_cost);
        assert_eq!(plan.selected, PlacementPath::CopyLocal);

        // Three-way tie: H = 0, R = 1, W = T. T = 200 us when bytes =
        // 200_000 and G = 1; W = T when q = 50. Copy still wins.
        let three_way = LocalityPlanInput {
            kv_bytes: 200_000,
            bandwidth_gb_s: 1,
            reuse: 1,
            contention_pct: 50,
            setup_us: 0,
        };
        let plan = plan_locality(three_way).unwrap();
        assert_eq!(plan.copy_cost, plan.exec_near_cost);
        assert_eq!(plan.exec_near_cost, plan.remote_cost);
        assert_eq!(plan.selected, PlacementPath::CopyLocal);

        // Copy == local < remote: H = T, q = 0, R = 1. Copy wins the tie.
        // With reuse >= 1 and setup >= 0, local == remote < copy is not
        // reachable; the comparator still prefers ExecNearState over
        // RemoteRead when those two costs are equal.
        let copy_local_tie = LocalityPlanInput {
            kv_bytes: 200_000,
            bandwidth_gb_s: 1,
            reuse: 1,
            contention_pct: 0,
            setup_us: 200,
        };
        let plan = plan_locality(copy_local_tie).unwrap();
        assert_eq!(plan.copy_cost, plan.exec_near_cost);
        assert!(plan.copy_cost < plan.remote_cost);
        assert_eq!(plan.selected, PlacementPath::CopyLocal);
    }

    #[test]
    fn invalid_planner_inputs_return_none() {
        assert!(plan_locality(LocalityPlanInput {
            kv_bytes: 0,
            ..LocalityPlanInput::DEFAULT
        })
        .is_none());
        assert!(plan_locality(LocalityPlanInput {
            bandwidth_gb_s: 0,
            ..LocalityPlanInput::DEFAULT
        })
        .is_none());
        assert!(plan_locality(LocalityPlanInput {
            reuse: 0,
            ..LocalityPlanInput::DEFAULT
        })
        .is_none());
        assert!(plan_locality(LocalityPlanInput {
            contention_pct: 100,
            ..LocalityPlanInput::DEFAULT
        })
        .is_none());
    }

    #[test]
    fn planner_is_deterministic_across_repeated_calls() {
        let a = plan_locality(LocalityPlanInput::DEFAULT);
        let b = plan_locality(LocalityPlanInput::DEFAULT);
        assert_eq!(a, b);
        assert_eq!(
            verify_lease_admission(&lease(), &request(), world()),
            verify_lease_admission(&lease(), &request(), world())
        );
    }
}
