//! Host1x-shaped SID-at-submit clip — not a Tegra driver.
//!
//! Soft SMMU already binds StreamIDs at map. This clip programs /
//! validates SET_SID at the job head **before** DMA: two tenants, two
//! SIDs, refuse until the submit SID is armed, wrong-SID abort, per-tenant
//! budget. Host tests and the kernel self-check run the same path.
//! Serial: `[sid] …`.
//!
//! This is **not** hardware-grade isolation. The budget and fault
//! injection are software. A real Host1x / SMMU still needs partner
//! silicon.

use crate::caps::{CapKind, CapRights, Capability};
use crate::iommu::{IommuMap, MapError, MapRequest, StreamId, SID_BUDGET_PER_TENANT};
use crate::types::{ChipletId, PhysAddr, TenantId, TileId};

/// Soft-CP-shaped SSIDs (ssid = 1), distinct STEs. Not blast's ssid 0.
pub const SID_SUBMIT_A: u32 = StreamId::accel(ChipletId(0), TileId(2), 1).0;
pub const SID_SUBMIT_B: u32 = StreamId::accel(ChipletId(1), TileId(3), 1).0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidSubmitReport {
    pub abort_until_set: bool,
    pub two_sids: bool,
    pub wrong_sid: bool,
    pub cross_tenant: bool,
    pub budget_ok: bool,
}

impl SidSubmitReport {
    pub fn all_ok(&self) -> bool {
        self.abort_until_set
            && self.two_sids
            && self.wrong_sid
            && self.cross_tenant
            && self.budget_ok
    }
}

fn mem_cap(obj: u32, tenant: TenantId) -> Capability {
    Capability::new(CapKind::Memory, CapRights::MEM_FULL, obj, tenant).with_generation(1)
}

/// Host-identical SET_SID / two-SID refuse story. Kernel prints `[sid] …`.
pub fn run_sid_submit_demo() -> SidSubmitReport {
    let mut iommu = IommuMap::new();
    let cap_a = mem_cap(1, TenantId(1));
    let cap_b = mem_cap(2, TenantId(2));
    let sid_a = StreamId::from_raw(SID_SUBMIT_A);
    let sid_b = StreamId::from_raw(SID_SUBMIT_B);

    let pin_a = iommu
        .map(
            &cap_a,
            MapRequest::pin_accel(PhysAddr(0x0100_0000), 0x1000, sid_a),
        )
        .unwrap();
    let abort_until_set = iommu.resolve_submit(sid_a.raw(), pin_a.iova, None)
        == Err(MapError::SubmitSid)
        && iommu.walk(sid_a, pin_a.iova).is_ok();

    iommu.set_sid(&cap_a, sid_a).unwrap();
    let ok_a = iommu.resolve_submit(sid_a.raw(), pin_a.iova, None) == Ok(PhysAddr(0x0100_0000));

    let pin_b = iommu
        .map(
            &cap_b,
            MapRequest::pin_accel(PhysAddr(0x0180_0000), 0x1000, sid_b),
        )
        .unwrap();
    let wrong_while_a =
        iommu.resolve_submit(sid_b.raw(), pin_b.iova, None) == Err(MapError::WrongStream);
    let cross_tenant = iommu.set_sid(&cap_a, sid_b) == Err(MapError::CrossTenant);

    iommu.set_sid(&cap_b, sid_b).unwrap();
    let ok_b = iommu.resolve_submit(sid_b.raw(), pin_b.iova, None) == Ok(PhysAddr(0x0180_0000));
    let wrong_while_b =
        iommu.resolve_submit(sid_a.raw(), pin_a.iova, None) == Err(MapError::WrongStream);

    let two_sids = ok_a && ok_b && sid_a != sid_b;
    let wrong_sid = wrong_while_a && wrong_while_b;

    // Tenant A already holds one SID; fill the rest of the budget.
    let mut budget_ok = iommu.tenant_sid_count(TenantId(1)) == 1;
    for i in 0..(SID_BUDGET_PER_TENANT - 1) {
        let extra = StreamId::accel(ChipletId(2), TileId(i as u16), 1);
        budget_ok &= iommu.bind_stream(&cap_a, extra).is_ok();
    }
    budget_ok &= iommu.sid_budget_left(TenantId(1)) == 0;
    budget_ok &= iommu.bind_stream(&cap_a, StreamId::accel(ChipletId(3), TileId(0), 1))
        == Err(MapError::SidBudget);
    // Tenant B still has budget (one SID used).
    budget_ok &= iommu.sid_budget_left(TenantId(2)) == SID_BUDGET_PER_TENANT - 1;

    SidSubmitReport {
        abort_until_set,
        two_sids,
        wrong_sid,
        cross_tenant,
        budget_ok,
    }
}

/// Host red-team report for Soft-SMMU SET_SID-at-submit refuse.
///
/// Sell line `[redteam] attack=submit-sid` — existing [`IommuMap::resolve_submit`]
/// path only. Bound stream without armed SET_SID latch → [`MapError::SubmitSid`].
/// Plain `walk` still admits (DMA map path). **Not** set-sid-unbound
/// (`StreamAbort` / Soft-CP Fault), **not** xqueue-sid-override / PASID / SidBudget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmitSidReport {
    /// `resolve_submit` before SET_SID → `MapError::SubmitSid`.
    pub abort_until_set: bool,
    /// Bound `walk` without SET_SID still admits (distinct from StreamAbort).
    pub walk_without_set_ok: bool,
    /// After `set_sid`, `resolve_submit` admits.
    pub after_set_ok: bool,
}

impl SubmitSidReport {
    pub fn all_ok(&self) -> bool {
        self.abort_until_set && self.walk_without_set_ok && self.after_set_ok
    }
}

/// Soft-SMMU `resolve_submit` without SET_SID → [`MapError::SubmitSid`].
/// Host1x-shaped SID-at-submit foundation — not Soft-CP unbound Fault,
/// not SidBudget / xqueue override / PASID.
pub fn run_submit_sid_demo() -> SubmitSidReport {
    let mut iommu = IommuMap::new();
    let cap = mem_cap(1, TenantId(1));
    let sid = StreamId::from_raw(SID_SUBMIT_A);

    let pin = iommu
        .map(
            &cap,
            MapRequest::pin_accel(PhysAddr(0x0100_0000), 0x1000, sid),
        )
        .unwrap();

    let abort_until_set =
        iommu.resolve_submit(sid.raw(), pin.iova, None) == Err(MapError::SubmitSid);
    let walk_without_set_ok = iommu.walk(sid, pin.iova).is_ok();

    iommu.set_sid(&cap, sid).unwrap();
    let after_set_ok = iommu.resolve_submit(sid.raw(), pin.iova, None) == Ok(PhysAddr(0x0100_0000));

    SubmitSidReport {
        abort_until_set,
        walk_without_set_ok,
        after_set_ok,
    }
}

/// Host red-team report for Soft-SMMU per-tenant SID pool refuse.
///
/// Sell line `[redteam] attack=sid-budget` — existing [`IommuMap::bind_stream`]
/// path only. Filling [`SID_BUDGET_PER_TENANT`] then one more →
/// [`MapError::SidBudget`]. Peer tenant still has budget. **Not**
/// set-sid-unbound / SubmitSid / xqueue-sid-override Busy / PASID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidBudgetReport {
    /// In-budget binds admit up to the pool size.
    pub fill_ok: bool,
    /// One over pool → `MapError::SidBudget`.
    pub over_budget: bool,
    /// Other tenant still has remaining budget.
    pub peer_budget_left: bool,
}

impl SidBudgetReport {
    pub fn all_ok(&self) -> bool {
        self.fill_ok && self.over_budget && self.peer_budget_left
    }
}

/// Soft-SMMU `bind_stream` over [`SID_BUDGET_PER_TENANT`] → [`MapError::SidBudget`].
/// Software SID pool — not set-sid-unbound / SubmitSid / xqueue Busy / PASID.
pub fn run_sid_budget_demo() -> SidBudgetReport {
    let mut iommu = IommuMap::new();
    let cap_a = mem_cap(1, TenantId(1));
    let cap_b = mem_cap(2, TenantId(2));

    let mut fill_ok = true;
    for i in 0..SID_BUDGET_PER_TENANT {
        let sid = StreamId::accel(ChipletId(0), TileId(i as u16), 1);
        fill_ok &= iommu.bind_stream(&cap_a, sid).is_ok();
    }
    fill_ok &= iommu.tenant_sid_count(TenantId(1)) == SID_BUDGET_PER_TENANT;
    fill_ok &= iommu.sid_budget_left(TenantId(1)) == 0;

    let over_budget = iommu.bind_stream(&cap_a, StreamId::accel(ChipletId(1), TileId(0), 1))
        == Err(MapError::SidBudget);

    let peer = iommu.bind_stream(&cap_b, StreamId::accel(ChipletId(2), TileId(0), 1));
    let peer_budget_left =
        peer.is_ok() && iommu.sid_budget_left(TenantId(2)) == SID_BUDGET_PER_TENANT - 1;

    SidBudgetReport {
        fill_ok,
        over_budget,
        peer_budget_left,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sid_submit_demo_two_tenants() {
        let r = run_sid_submit_demo();
        assert!(r.abort_until_set, "refuse until SET_SID");
        assert!(r.two_sids, "two SIDs");
        assert!(r.wrong_sid, "wrong SID");
        assert!(r.cross_tenant, "cross-tenant SET_SID");
        assert!(r.budget_ok, "SID budget");
        assert!(r.all_ok());
        assert_ne!(SID_SUBMIT_A, SID_SUBMIT_B);
    }
    #[test]
    fn submit_sid_demo_refuses_until_set() {
        let r = run_submit_sid_demo();
        assert!(
            r.abort_until_set,
            "resolve_submit before SET_SID → SubmitSid"
        );
        assert!(r.walk_without_set_ok, "walk without SET_SID still admits");
        assert!(r.after_set_ok, "after set_sid resolve_submit admits");
        assert!(r.all_ok());
    }

    #[test]
    fn sid_budget_demo_refuses_fifth_bind() {
        let r = run_sid_budget_demo();
        assert!(r.fill_ok, "in-budget binds fill the pool");
        assert!(r.over_budget, "one over → SidBudget");
        assert!(r.peer_budget_left, "peer tenant still has budget");
        assert!(r.all_ok());
    }

    #[test]
    fn rebinding_held_sid_at_full_budget_is_not_charged_again() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let first = StreamId::accel(ChipletId(0), TileId(0), 1);
        for i in 0..SID_BUDGET_PER_TENANT {
            let sid = StreamId::accel(ChipletId(0), TileId(i as u16), 1);
            assert!(iommu.bind_stream(&cap, sid).is_ok());
        }
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 0);
        // Re-binding a SID the tenant already holds is idempotent, not a new charge.
        assert!(iommu.bind_stream(&cap, first).is_ok());
        assert_eq!(iommu.tenant_sid_count(TenantId(1)), SID_BUDGET_PER_TENANT);
        // A genuinely new SID is still refused.
        assert_eq!(
            iommu.bind_stream(&cap, StreamId::accel(ChipletId(1), TileId(0), 1)),
            Err(MapError::SidBudget)
        );
    }

    #[test]
    fn clearing_submit_latch_refuses_resolve_again() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sid = StreamId::from_raw(SID_SUBMIT_A);
        let pin = iommu
            .map(
                &cap,
                MapRequest::pin_accel(PhysAddr(0x0100_0000), 0x1000, sid),
            )
            .unwrap();
        iommu.set_sid(&cap, sid).unwrap();
        assert_eq!(iommu.submit_sid(), Some(sid));
        assert_eq!(
            iommu.resolve_submit(sid.raw(), pin.iova, None),
            Ok(PhysAddr(0x0100_0000))
        );
        iommu.clear_submit_sid();
        assert_eq!(iommu.submit_sid(), None);
        assert_eq!(
            iommu.resolve_submit(sid.raw(), pin.iova, None),
            Err(MapError::SubmitSid)
        );
        // The mapping itself survives the end-of-job latch drop.
        assert!(iommu.walk(sid, pin.iova).is_ok());
    }

    #[test]
    fn every_report_field_gates_all_ok() {
        let full = SidSubmitReport {
            abort_until_set: true,
            two_sids: true,
            wrong_sid: true,
            cross_tenant: true,
            budget_ok: true,
        };
        assert!(full.all_ok());
        for i in 0..5 {
            let mut r = full;
            match i {
                0 => r.abort_until_set = false,
                1 => r.two_sids = false,
                2 => r.wrong_sid = false,
                3 => r.cross_tenant = false,
                _ => r.budget_ok = false,
            }
            assert!(!r.all_ok(), "SidSubmitReport field {i}");
        }

        let full = SubmitSidReport {
            abort_until_set: true,
            walk_without_set_ok: true,
            after_set_ok: true,
        };
        assert!(full.all_ok());
        for i in 0..3 {
            let mut r = full;
            match i {
                0 => r.abort_until_set = false,
                1 => r.walk_without_set_ok = false,
                _ => r.after_set_ok = false,
            }
            assert!(!r.all_ok(), "SubmitSidReport field {i}");
        }

        let full = SidBudgetReport {
            fill_ok: true,
            over_budget: true,
            peer_budget_left: true,
        };
        assert!(full.all_ok());
        for i in 0..3 {
            let mut r = full;
            match i {
                0 => r.fill_ok = false,
                1 => r.over_budget = false,
                _ => r.peer_budget_left = false,
            }
            assert!(!r.all_ok(), "SidBudgetReport field {i}");
        }
    }

    fn pinned(iommu: &mut IommuMap, cap: &Capability, sid: StreamId, pa: u64) -> PhysAddr {
        iommu
            .map(cap, MapRequest::pin_accel(PhysAddr(pa), 0x1000, sid))
            .unwrap()
            .iova
    }

    #[test]
    fn submit_sid_constants_pack_chiplet_tile_ssid() {
        let a = StreamId::from_raw(SID_SUBMIT_A);
        let b = StreamId::from_raw(SID_SUBMIT_B);
        assert_eq!(
            (a.chiplet(), a.tile(), a.ssid()),
            (ChipletId(0), TileId(2), 1)
        );
        assert_eq!(
            (b.chiplet(), b.tile(), b.ssid()),
            (ChipletId(1), TileId(3), 1)
        );
        // Distinct STEs, not two SSIDs on one STE.
        assert_ne!(a.stream_key(), b.stream_key());
        assert_eq!(a.with_ssid(0).raw(), SID_SUBMIT_A & !0xff);
    }

    #[test]
    fn demos_are_deterministic() {
        assert_eq!(run_sid_submit_demo(), run_sid_submit_demo());
        assert_eq!(run_submit_sid_demo(), run_submit_sid_demo());
        assert_eq!(run_sid_budget_demo(), run_sid_budget_demo());
    }

    #[test]
    fn set_sid_refuses_unbound_captured_and_out_of_range_sids() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sid = StreamId::from_raw(SID_SUBMIT_A);
        // Never seen.
        assert_eq!(iommu.set_sid(&cap, sid), Err(MapError::StreamAbort));
        assert_eq!(iommu.set_sid_bound(sid), Err(MapError::StreamAbort));
        // Captured but not bound still aborts.
        assert_eq!(iommu.capture(sid), Ok(crate::iommu::StreamState::Captured));
        assert_eq!(iommu.set_sid(&cap, sid), Err(MapError::StreamAbort));
        // SSID past the CD table is refused before any lookup.
        let wide = sid.with_ssid(crate::iommu::MAX_CDS as u8);
        assert_eq!(iommu.set_sid(&cap, wide), Err(MapError::StreamAbort));
        assert_eq!(iommu.submit_sid(), None);
    }

    #[test]
    fn set_sid_requires_memory_map_cap_before_touching_latch() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sid = StreamId::from_raw(SID_SUBMIT_A);
        let _ = pinned(&mut iommu, &cap, sid, 0x0100_0000);
        let no_map = Capability::new(
            CapKind::Memory,
            CapRights(CapRights::READ | CapRights::WRITE),
            1,
            TenantId(1),
        )
        .with_generation(1);
        let not_mem = Capability::new(CapKind::Endpoint, CapRights::MEM_FULL, 1, TenantId(1))
            .with_generation(1);
        assert_eq!(iommu.set_sid(&no_map, sid), Err(MapError::NoMemoryCap));
        assert_eq!(iommu.set_sid(&not_mem, sid), Err(MapError::NoMemoryCap));
        assert_eq!(iommu.submit_sid(), None);
        // The cap-less path (bind already checked MAP) arms the same latch.
        assert_eq!(iommu.set_sid_bound(sid), Ok(sid));
        assert_eq!(iommu.submit_sid(), Some(sid));
    }

    #[test]
    fn refused_set_sid_keeps_previously_armed_latch() {
        let mut iommu = IommuMap::new();
        let cap_a = mem_cap(1, TenantId(1));
        let cap_b = mem_cap(2, TenantId(2));
        let sid_a = StreamId::from_raw(SID_SUBMIT_A);
        let sid_b = StreamId::from_raw(SID_SUBMIT_B);
        let iova_a = pinned(&mut iommu, &cap_a, sid_a, 0x0100_0000);
        let _ = pinned(&mut iommu, &cap_b, sid_b, 0x0180_0000);
        iommu.set_sid(&cap_a, sid_a).unwrap();
        // Cross-tenant and unbound SET_SID are refused without re-arming.
        assert_eq!(iommu.set_sid(&cap_a, sid_b), Err(MapError::CrossTenant));
        assert_eq!(
            iommu.set_sid(&cap_a, StreamId::accel(ChipletId(5), TileId(0), 1)),
            Err(MapError::StreamAbort)
        );
        assert_eq!(iommu.submit_sid(), Some(sid_a));
        assert_eq!(
            iommu.resolve_submit(sid_a.raw(), iova_a, Some(TenantId(1))),
            Ok(PhysAddr(0x0100_0000))
        );
    }

    #[test]
    fn submit_path_refusal_order_and_tenant_check() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sid = StreamId::from_raw(SID_SUBMIT_A);
        let iova = pinned(&mut iommu, &cap, sid, 0x0100_0000);
        // Unarmed beats every other check, including an unknown stream.
        assert_eq!(
            iommu.resolve_submit(0xdead_beef, iova, Some(TenantId(9))),
            Err(MapError::SubmitSid)
        );
        assert_eq!(
            iommu.walk_submit(sid, iova).err(),
            Some(MapError::SubmitSid)
        );
        iommu.set_sid(&cap, sid).unwrap();
        // Armed: a different SSID on the same STE is still the wrong stream.
        let sibling = sid.with_ssid(2);
        assert_eq!(
            iommu.resolve_submit(sibling.raw(), iova, None),
            Err(MapError::WrongStream)
        );
        assert_eq!(
            iommu.walk_submit(sibling, iova).err(),
            Some(MapError::WrongStream)
        );
        // Matching SID but a foreign tenant claim is refused.
        assert_eq!(
            iommu.resolve_submit(sid.raw(), iova, Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.walk_submit(sid, iova).map(|w| w.pa),
            Ok(PhysAddr(0x0100_0000))
        );
    }

    #[test]
    fn unbind_cd_returns_budget_and_drops_matching_latch() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sids: [StreamId; SID_BUDGET_PER_TENANT] =
            core::array::from_fn(|i| StreamId::accel(ChipletId(0), TileId(i as u16), 1));
        for &sid in &sids {
            iommu.bind_stream(&cap, sid).unwrap();
        }
        iommu.set_sid(&cap, sids[0]).unwrap();
        // Dropping a CD that is not armed leaves the latch alone.
        iommu.unbind_cd(sids[1]).unwrap();
        assert_eq!(iommu.submit_sid(), Some(sids[0]));
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 1);
        // Dropping the armed CD clears the latch and frees another slot.
        iommu.unbind_cd(sids[0]).unwrap();
        assert_eq!(iommu.submit_sid(), None);
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 2);
        assert_eq!(iommu.unbind_cd(sids[0]), Err(MapError::NotMapped));
        // Freed budget is reusable.
        for t in 10..12 {
            assert!(iommu
                .bind_stream(&cap, StreamId::accel(ChipletId(1), TileId(t), 1))
                .is_ok());
        }
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 0);
    }

    #[test]
    fn flr_drops_all_ssids_on_ste_and_latch_but_not_peer() {
        let mut iommu = IommuMap::new();
        let cap_a = mem_cap(1, TenantId(1));
        let cap_b = mem_cap(2, TenantId(2));
        let sid_a = StreamId::from_raw(SID_SUBMIT_A);
        let sid_b = StreamId::from_raw(SID_SUBMIT_B);
        let iova_a = pinned(&mut iommu, &cap_a, sid_a, 0x0100_0000);
        iommu.bind_stream(&cap_a, sid_a.with_ssid(3)).unwrap();
        let iova_b = pinned(&mut iommu, &cap_b, sid_b, 0x0180_0000);
        assert_eq!(iommu.tenant_sid_count(TenantId(1)), 2);
        // Arm a sibling SSID: FLR is keyed on the STE, so it clears too.
        iommu.set_sid(&cap_a, sid_a.with_ssid(3)).unwrap();
        iommu.flr(sid_a).unwrap();
        assert_eq!(iommu.submit_sid(), None);
        assert_eq!(iommu.tenant_sid_count(TenantId(1)), 0);
        assert!(!iommu.is_bound(sid_a));
        assert_eq!(iommu.walk(sid_a, iova_a).err(), Some(MapError::StreamAbort));
        assert_eq!(iommu.flr(sid_a), Err(MapError::NotMapped));
        // Tenant B's STE, pin and budget are untouched.
        assert_eq!(iommu.tenant_sid_count(TenantId(2)), 1);
        iommu.set_sid(&cap_b, sid_b).unwrap();
        assert_eq!(
            iommu.resolve_submit(sid_b.raw(), iova_b, None),
            Ok(PhysAddr(0x0180_0000))
        );
    }
}
