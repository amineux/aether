//! Soft-CP host for SoftNoI-IS admit on a shared fake NoI.
//!
//! Lives **beside** [`crate::fakecp`] so SoftGreenCtx / SoftCCT can keep
//! editing the CP. PARL / NoI inspiration: Interference Score
//! `IS = max T_solo / T_con`. SoftChipletSync advertises the per-tenant
//! estimate; XQueue submit refuses when projected IS > budget.
//! Descriptors may carry a software [`FlowClass`] tag at submit
//! (allreduce/tree → Gradient, ring-exchange → Curl, persistent →
//! Harmonic). Curl needs reserved ring capacity. **Admit control, not
//! topology synthesis, not UniCNet, not a vendor header.**

use aether_core::accel::{AccelJobDesc, AccelOp, DmaView};
use aether_core::hodge::FlowClass;
use aether_core::noi::{IsEstimate, SoftNoI};
use aether_core::opkernel::CollectiveKind;
use aether_core::types::{ChipletId, PhysAddr, TenantId};
use aether_hal::HalError;

use crate::fakecp::{map_noi_error, SoftCommandProcessor};

impl<M: DmaView> SoftCommandProcessor<M> {
    /// SoftChipletSync's fake NoI (IS advertisement + admit).
    pub fn noi(&self) -> &SoftNoI {
        self.chipsync.noi()
    }

    pub fn enable_noi(&mut self, on: bool) {
        self.chipsync.enable_noi(on);
    }

    /// Per-tenant IS milli advertised by SoftChipletSync. `None` if empty.
    pub fn advertised_is_milli(&self, tenant: TenantId) -> Option<u32> {
        self.chipsync.advertised_is_milli(tenant)
    }

    /// Admit `tenant` onto the fake NoI. Does not enqueue an XQueue slot.
    pub fn admit_noi(&mut self, tenant: TenantId, demand: u32) -> Result<IsEstimate, HalError> {
        self.chipsync
            .admit_noi(tenant, demand)
            .map_err(map_noi_error)
    }

    /// Admit with a fabric class tag. Curl also needs reserved ring capacity.
    pub fn admit_noi_class(
        &mut self,
        tenant: TenantId,
        demand: u32,
        class: FlowClass,
    ) -> Result<IsEstimate, HalError> {
        self.chipsync
            .admit_noi_class(tenant, demand, class)
            .map_err(map_noi_error)
    }

    pub fn release_noi(&mut self, tenant: TenantId) -> Result<(), HalError> {
        self.chipsync.release_noi(tenant).map_err(map_noi_error)
    }

    /// XQueue submit gated by SoftNoI-IS. Refuses when projected IS > budget.
    ///
    /// Class is taken from [`AccelJobDesc::flow`] (tagged at submit from
    /// collective type). [`SoftCommandProcessor::submit_xqueue`] stays
    /// ungated (SID / XQueue path unchanged when NoI is off).
    pub fn submit_xqueue_noi(
        &mut self,
        queue: u16,
        job: &AccelJobDesc,
        demand: u32,
    ) -> Result<u32, HalError> {
        let tenant = TenantId(job.tenant);
        // A later enqueue failure must not drop a tenant that already occupied
        // the NoI, and must not leave a rewritten demand from this attempt.
        let prior = self.chipsync.noi().occupant(tenant);
        self.chipsync
            .admit_noi_class(tenant, demand, job.flow)
            .map_err(map_noi_error)?;
        match self.submit_xqueue(queue, job) {
            Ok(seq) => Ok(seq),
            Err(e) => {
                match prior {
                    Some(occ) => self.chipsync.noi_mut().restore_occupant(occ),
                    None => {
                        let _ = self.chipsync.release_noi(tenant);
                    }
                }
                Err(e)
            }
        }
    }
}

/// Host-tested two-tenant clip on Soft-CP (Nop jobs; no DMA).
pub fn two_tenant_nop(tenant: u32, chiplet: u8, tile: u16) -> AccelJobDesc {
    let mut job = AccelJobDesc::matmul_i32(1, 1, 1, PhysAddr(0), PhysAddr(0), PhysAddr(0), tenant);
    job.op = AccelOp::Nop;
    job.place.chiplet = ChipletId(chiplet);
    job.place = job.place.with_tile(tile);
    job
}

/// Tag a Nop from collective type at submit. Software enum, not a vendor header.
pub fn tagged_nop(tenant: u32, chiplet: u8, tile: u16, kind: CollectiveKind) -> AccelJobDesc {
    two_tenant_nop(tenant, chiplet, tile).with_flow(kind.fabric_class())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakecp::{SoftCommandProcessor, CP_SSID, SOFT_CP_XQUEUES, XQUEUE_DEPTH};
    use aether_core::accel::SliceMem;
    use aether_core::iommu::StreamId;
    use aether_core::noi::{
        run_softnoi_demo, DEMO_HEAVY_DEMAND, DEMO_LIGHT_DEMAND, IS_BUDGET_MILLI, IS_SOLO_MILLI,
        NOI_RING_CAPACITY,
    };
    use aether_core::types::{ChipletId, TileId};
    use aether_hal::AccelDevice;

    fn two_queues(d: &mut SoftCommandProcessor<SliceMem<'_>>) {
        let sid_a = StreamId::accel(ChipletId(0), TileId(2), CP_SSID);
        let sid_b = StreamId::accel(ChipletId(1), TileId(3), CP_SSID);
        d.create_xqueue(0, sid_a, 0).unwrap();
        d.create_xqueue(1, sid_b, 0).unwrap();
    }

    #[test]
    fn softnoi_solo_vs_concurrent_then_xqueue_refuse() {
        let r = run_softnoi_demo();
        assert!(r.all_ok());
        assert_eq!(r.light_is_milli, IS_SOLO_MILLI);
        assert!(r.heavy_is_milli > IS_BUDGET_MILLI);

        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut d = SoftCommandProcessor::new(mem);
        two_queues(&mut d);
        d.enable_noi(true);
        assert!(d.noi().enabled());

        let job_a = two_tenant_nop(1, 0, 2);
        let job_b = two_tenant_nop(2, 1, 3);
        d.submit_xqueue_noi(0, &job_a, DEMO_LIGHT_DEMAND).unwrap();
        d.submit_xqueue_noi(1, &job_b, DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(d.advertised_is_milli(TenantId(1)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(2)), Some(IS_SOLO_MILLI));
        assert_eq!(AccelDevice::noi_is_milli(&d, 1), Some(IS_SOLO_MILLI));
        assert_eq!(d.service().unwrap().status, 0);
        assert_eq!(d.service().unwrap().status, 0);

        d.release_noi(TenantId(1)).unwrap();
        d.release_noi(TenantId(2)).unwrap();
        assert_eq!(d.noi().occupancy(), 0);

        d.submit_xqueue_noi(0, &job_a, DEMO_HEAVY_DEMAND).unwrap();
        assert_eq!(
            d.submit_xqueue_noi(1, &job_b, DEMO_HEAVY_DEMAND)
                .unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(d.noi().refused(), 1);
        assert_eq!(d.advertised_is_milli(TenantId(1)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(2)), None);
        // Ungated XQueue path still enqueues when NoI refuse already fired.
        d.submit_xqueue(1, &job_b).unwrap();
        assert!(!d.xqueue(1).unwrap().is_empty());

        let (worst, tput) = d
            .noi()
            .measure(&[DEMO_HEAVY_DEMAND, DEMO_HEAVY_DEMAND])
            .unwrap();
        assert_eq!(worst, 1600);
        assert_eq!(tput.solo, DEMO_HEAVY_DEMAND);
        assert_eq!(tput.concurrent, 500);
        assert_eq!(tput.demand, DEMO_HEAVY_DEMAND);
    }

    #[test]
    fn softnoi_hal_admit_refuse_over_budget() {
        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut d = SoftCommandProcessor::new(mem);
        d.enable_noi(true);
        assert_eq!(
            AccelDevice::admit_noi(&mut d, 1, DEMO_HEAVY_DEMAND).unwrap(),
            IS_SOLO_MILLI
        );
        assert_eq!(
            AccelDevice::admit_noi(&mut d, 2, DEMO_HEAVY_DEMAND).unwrap_err(),
            HalError::Busy
        );
    }

    #[test]
    fn default_submit_xqueue_ignores_noi() {
        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut d = SoftCommandProcessor::new(mem);
        two_queues(&mut d);
        // NoI off: two heavy submits are ordinary XQueue work.
        d.submit_xqueue(0, &two_tenant_nop(1, 0, 2)).unwrap();
        d.submit_xqueue(1, &two_tenant_nop(2, 1, 3)).unwrap();
        assert_eq!(d.noi().occupancy(), 0);
        assert!(!d.noi().enabled());
    }

    #[test]
    fn class_tag_at_submit_changes_admit() {
        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut d = SoftCommandProcessor::new(mem);
        two_queues(&mut d);
        d.enable_noi(true);

        let tree_a = tagged_nop(1, 0, 2, CollectiveKind::Tree);
        let tree_b = tagged_nop(2, 1, 3, CollectiveKind::Tree);
        assert_eq!(tree_a.flow, FlowClass::Gradient);
        d.submit_xqueue_noi(0, &tree_a, DEMO_LIGHT_DEMAND).unwrap();
        d.submit_xqueue_noi(1, &tree_b, DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(d.noi().occupancy(), 2);
        assert_eq!(d.noi().admitted_class(FlowClass::Gradient), 2);
        assert_eq!(d.noi().refused(), 0);
        d.release_noi(TenantId(1)).unwrap();
        d.release_noi(TenantId(2)).unwrap();

        let ring_a = tagged_nop(1, 0, 2, CollectiveKind::Ring);
        let ring_b = tagged_nop(2, 1, 3, CollectiveKind::Ring);
        assert_eq!(ring_a.flow, FlowClass::Curl);
        d.submit_xqueue_noi(0, &ring_a, DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(
            d.submit_xqueue_noi(1, &ring_b, DEMO_LIGHT_DEMAND)
                .unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(d.noi().ring_demand(), DEMO_LIGHT_DEMAND);
        assert_eq!(d.noi().admitted_class(FlowClass::Curl), 1);
        assert_eq!(d.noi().refused_class(FlowClass::Curl), 1);
        // Same demand as the Gradient pair; IS would still be 1.0.
        assert_eq!(
            d.noi().project_is_milli(TenantId(2), DEMO_LIGHT_DEMAND),
            Ok(IS_SOLO_MILLI)
        );
        d.release_noi(TenantId(1)).unwrap();

        let persist_a = tagged_nop(1, 0, 2, CollectiveKind::Torus);
        let persist_b = tagged_nop(2, 1, 3, CollectiveKind::Torus);
        assert_eq!(persist_a.flow, FlowClass::Harmonic);
        d.submit_xqueue_noi(0, &persist_a, DEMO_LIGHT_DEMAND)
            .unwrap();
        d.submit_xqueue_noi(1, &persist_b, DEMO_LIGHT_DEMAND)
            .unwrap();
        assert_eq!(d.noi().occupancy(), 2);
        assert_eq!(d.noi().ring_demand(), 0);
        assert_eq!(d.noi().admitted_class(FlowClass::Harmonic), 2);
        d.release_noi(TenantId(1)).unwrap();
        d.release_noi(TenantId(2)).unwrap();

        assert_eq!(
            AccelDevice::admit_noi_class(&mut d, 1, DEMO_LIGHT_DEMAND, FlowClass::Curl).unwrap(),
            IS_SOLO_MILLI
        );
        assert_eq!(
            AccelDevice::admit_noi_class(&mut d, 2, DEMO_LIGHT_DEMAND, FlowClass::Curl)
                .unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().refused_class(FlowClass::Curl), 2);
    }

    #[test]
    fn submit_xqueue_noi_releases_admit_when_queue_missing() {
        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut d = SoftCommandProcessor::new(mem);
        two_queues(&mut d);
        d.enable_noi(true);
        let job = two_tenant_nop(1, 0, 2);
        assert_eq!(
            d.submit_xqueue_noi(SOFT_CP_XQUEUES as u16, &job, DEMO_LIGHT_DEMAND)
                .unwrap_err(),
            HalError::BadArg
        );
        // Admit succeeded; XQueue then failed. Occupancy must not leak.
        assert_eq!(d.noi().occupancy(), 0);
        assert_eq!(d.advertised_is_milli(TenantId(1)), None);
        assert_eq!(d.noi().refused(), 0);
    }

    #[test]
    fn submit_xqueue_noi_releases_admit_when_queue_full() {
        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut d = SoftCommandProcessor::new(mem);
        two_queues(&mut d);
        d.enable_noi(true);
        let job = two_tenant_nop(1, 0, 2);
        for _ in 0..XQUEUE_DEPTH {
            d.submit_xqueue(0, &job).unwrap();
        }
        assert!(d.xqueue(0).unwrap().is_full());
        assert_eq!(d.noi().occupancy(), 0);
        assert_eq!(
            d.submit_xqueue_noi(0, &job, DEMO_LIGHT_DEMAND).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 0);
        assert_eq!(d.advertised_is_milli(TenantId(1)), None);
        assert_eq!(d.xqueue(0).unwrap().pending(), XQUEUE_DEPTH as u8);
        assert_eq!(d.noi().refused(), 0);
    }

    fn fresh_cp(backing: &mut [u8]) -> SoftCommandProcessor<SliceMem<'_>> {
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: backing,
        };
        SoftCommandProcessor::new(mem)
    }

    #[test]
    fn zero_demand_is_bad_arg_and_charges_nothing() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        two_queues(&mut d);
        d.enable_noi(true);
        assert_eq!(d.admit_noi(TenantId(1), 0).unwrap_err(), HalError::BadArg);
        assert_eq!(
            d.admit_noi_class(TenantId(1), 0, FlowClass::Curl)
                .unwrap_err(),
            HalError::BadArg
        );
        let job = two_tenant_nop(1, 0, 2);
        assert_eq!(
            d.submit_xqueue_noi(0, &job, 0).unwrap_err(),
            HalError::BadArg
        );
        assert_eq!(d.noi().occupancy(), 0);
        assert_eq!(d.noi().admitted(), 0);
        assert_eq!(d.noi().refused(), 0);
        assert_eq!(d.advertised_is_milli(TenantId(1)), None);
        assert!(d.xqueue(0).unwrap().is_empty());
    }

    #[test]
    fn exact_is_budget_admits_and_one_milli_over_refuses() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        d.admit_noi(TenantId(1), 800).unwrap();
        // 800+700 = 1500 → IS = 1.5, equal to the budget, so admit.
        d.admit_noi(TenantId(2), 700).unwrap();
        assert_eq!(d.noi().worst_is_milli(), IS_BUDGET_MILLI);
        assert_eq!(d.noi().occupancy(), 2);
        d.release_noi(TenantId(2)).unwrap();
        // 800+701 = 1501 → IS above 1.5; tenant 1 stays, tenant 2 is not advertised.
        assert_eq!(d.admit_noi(TenantId(2), 701).unwrap_err(), HalError::Busy);
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(d.noi().occupant(TenantId(1)).unwrap().demand, 800);
        assert_eq!(d.advertised_is_milli(TenantId(1)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(2)), None);
        assert_eq!(d.noi().refused(), 1);
    }

    #[test]
    fn release_returns_capacity_so_peer_heavy_admits() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        d.admit_noi(TenantId(1), DEMO_HEAVY_DEMAND).unwrap();
        assert_eq!(
            d.admit_noi(TenantId(2), DEMO_HEAVY_DEMAND).unwrap_err(),
            HalError::Busy
        );
        d.release_noi(TenantId(1)).unwrap();
        assert_eq!(d.noi().occupancy(), 0);
        d.admit_noi(TenantId(2), DEMO_HEAVY_DEMAND).unwrap();
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(d.advertised_is_milli(TenantId(2)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(1)), None);
        assert_eq!(d.release_noi(TenantId(1)).unwrap_err(), HalError::Fault);
        assert_eq!(d.noi().occupancy(), 1);
    }

    #[test]
    fn third_tenant_exhausted_leaves_occupants_untouched() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        d.admit_noi(TenantId(1), DEMO_LIGHT_DEMAND).unwrap();
        d.admit_noi(TenantId(2), DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(
            d.admit_noi(TenantId(3), DEMO_LIGHT_DEMAND).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 2);
        assert_eq!(d.noi().demand_sum(), DEMO_LIGHT_DEMAND * 2);
        assert_eq!(d.advertised_is_milli(TenantId(1)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(2)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(3)), None);
        assert_eq!(d.noi().refused(), 1);
    }

    #[test]
    fn one_tenant_release_does_not_drop_or_reveal_peer_budget() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        d.admit_noi(TenantId(1), DEMO_LIGHT_DEMAND).unwrap();
        d.admit_noi(TenantId(2), DEMO_LIGHT_DEMAND).unwrap();
        d.release_noi(TenantId(1)).unwrap();
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(
            d.noi().occupant(TenantId(2)).unwrap().demand,
            DEMO_LIGHT_DEMAND
        );
        assert_eq!(d.advertised_is_milli(TenantId(1)), None);
        assert_eq!(d.advertised_is_milli(TenantId(2)), Some(IS_SOLO_MILLI));
        // Tenant 1 cannot consume tenant 2's remaining slot by releasing twice.
        assert_eq!(d.release_noi(TenantId(1)).unwrap_err(), HalError::Fault);
        assert_eq!(
            d.noi().occupant(TenantId(2)).unwrap().demand,
            DEMO_LIGHT_DEMAND
        );
        d.admit_noi(TenantId(1), DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(d.noi().occupancy(), 2);
    }

    #[test]
    fn saturating_demand_refuses_without_wrapping_under_budget() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        assert_eq!(
            d.admit_noi(TenantId(1), u32::MAX).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 0);
        d.admit_noi(TenantId(1), DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(
            d.admit_noi(TenantId(2), u32::MAX).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(
            d.noi().occupant(TenantId(1)).unwrap().demand,
            DEMO_LIGHT_DEMAND
        );
        assert_eq!(d.advertised_is_milli(TenantId(1)), Some(IS_SOLO_MILLI));
        assert_eq!(d.advertised_is_milli(TenantId(2)), None);
        assert_eq!(d.noi().demand_sum(), DEMO_LIGHT_DEMAND);
    }

    #[test]
    fn curl_ring_exact_capacity_admits_and_one_over_refuses() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        d.admit_noi_class(TenantId(1), NOI_RING_CAPACITY, FlowClass::Curl)
            .unwrap();
        assert_eq!(d.noi().ring_demand(), NOI_RING_CAPACITY);
        assert_eq!(
            d.admit_noi_class(TenantId(2), 1, FlowClass::Curl)
                .unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(d.noi().ring_demand(), NOI_RING_CAPACITY);
        // Same demand as Gradient still admits: the ring, not IS, is the ceiling.
        d.admit_noi_class(TenantId(2), 1, FlowClass::Gradient)
            .unwrap();
        assert_eq!(d.noi().occupancy(), 2);
        assert_eq!(d.noi().ring_demand(), NOI_RING_CAPACITY);
        d.release_noi(TenantId(1)).unwrap();
        d.release_noi(TenantId(2)).unwrap();
        assert_eq!(
            d.admit_noi_class(TenantId(1), NOI_RING_CAPACITY + 1, FlowClass::Curl)
                .unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 0);
        assert_eq!(d.noi().ring_demand(), 0);
    }

    #[test]
    fn failed_resubmit_keeps_prior_tenant_occupancy() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        two_queues(&mut d);
        d.enable_noi(true);
        let job = two_tenant_nop(1, 0, 2);
        d.submit_xqueue_noi(0, &job, DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(
            d.noi().occupant(TenantId(1)).unwrap().demand,
            DEMO_LIGHT_DEMAND
        );
        for _ in 0..XQUEUE_DEPTH - 1 {
            d.submit_xqueue(0, &job).unwrap();
        }
        assert!(d.xqueue(0).unwrap().is_full());
        assert_eq!(
            d.submit_xqueue_noi(0, &job, DEMO_HEAVY_DEMAND).unwrap_err(),
            HalError::Busy
        );
        // The failed enqueue must not drop or rewrite the earlier admit.
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(
            d.noi().occupant(TenantId(1)).unwrap().demand,
            DEMO_LIGHT_DEMAND
        );
        assert_eq!(d.advertised_is_milli(TenantId(1)), Some(IS_SOLO_MILLI));
        assert_eq!(d.xqueue(0).unwrap().pending(), XQUEUE_DEPTH as u8);
    }

    #[test]
    fn refused_peer_admit_does_not_consume_owner_budget() {
        let mut backing = [0u8; 16];
        let mut d = fresh_cp(&mut backing);
        d.enable_noi(true);
        d.admit_noi(TenantId(1), DEMO_HEAVY_DEMAND).unwrap();
        let owner_is = d.advertised_is_milli(TenantId(1));
        assert_eq!(
            d.admit_noi(TenantId(2), DEMO_HEAVY_DEMAND).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(d.noi().occupancy(), 1);
        assert_eq!(
            d.noi().occupant(TenantId(1)).unwrap().demand,
            DEMO_HEAVY_DEMAND
        );
        assert_eq!(d.advertised_is_milli(TenantId(1)), owner_is);
        assert_eq!(d.advertised_is_milli(TenantId(2)), None);
        assert!(d.noi().occupant(TenantId(2)).is_none());
        // Owner still holds the slot; a later light peer fits after the owner stays.
        assert_eq!(d.noi().refused(), 1);
        d.admit_noi(TenantId(2), DEMO_LIGHT_DEMAND).unwrap();
        assert_eq!(d.noi().occupancy(), 2);
        assert_eq!(
            d.noi().occupant(TenantId(1)).unwrap().demand,
            DEMO_HEAVY_DEMAND
        );
    }
}
