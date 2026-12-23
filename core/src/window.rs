//! Typed memory windows — CXL.mem-inspired nouns, **software stub only**.
//!
//! [`TypedWindow`] is a host/kernel range `{ base, len, kind, sid }` that
//! Soft SMMU can pin with Memory+MAP rights. Kinds are [`WindowKind::Hbm`],
//! [`WindowKind::CxlMemStub`], and [`WindowKind::Dram`].
//!
//! This is **Exploration E**, not a SpecForge Y2H1 calendar item:
//! - **Not** a CXL.mem HDM decoder, not QEMU `cxl-type3` / CXL.host, not
//!   silicon, not cache-coherent fabric memory.
//! - [`WindowKind::CxlMemStub`] borrows CXL.mem vocabulary for a typed
//!   fabric window. [`crate::space::MemorySpace::CxlRegion`] stays a
//!   typed place; this module is the pin/map stub that place lacked.
//! - Coherent remote load is still refused without `UNIFIED`.
//!
//! Soft SMMU: [`IommuMap::map_window`] / [`IommuMap::unmap_window`].
//! Wrong SID is [`MapError::WrongStream`]. A foreign-tenant window is
//! [`MapError::CrossTenant`] on the pin path and [`CutError::CrossCut`]
//! at SpectralCut bind ([`crate::cut::bind_window`]).

use crate::caps::Capability;
use crate::iommu::{IommuMap, MapError, MapRequest, MappedRegion, StreamId};
use crate::space::MemorySpace;
use crate::types::{PhysAddr, TenantId};

/// Kind of a typed window. CXL.mem is inspiration for the stub variant
/// only — never a claim of a Host-managed Device Memory decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WindowKind {
    /// On-package HBM stack (device-local). Not CXL.
    Hbm = 0,
    /// CXL.mem-inspired typed fabric window. Software stub only.
    CxlMemStub = 1,
    /// Host DRAM.
    Dram = 2,
}

impl WindowKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Hbm => "HBM",
            Self::CxlMemStub => "CXL_MEM_STUB",
            Self::Dram => "DRAM",
        }
    }

    /// Matching typed place. `CxlMemStub` maps to `CxlRegion` — still not
    /// a CXL.mem window in silicon.
    pub const fn space(self) -> MemorySpace {
        match self {
            Self::Hbm => MemorySpace::DeviceHbm,
            Self::CxlMemStub => MemorySpace::CxlRegion,
            Self::Dram => MemorySpace::Host,
        }
    }
}

/// A typed memory window Soft SMMU / AccelDevice can pin.
///
/// `sid` is a software [`StreamId`] (chiplet | tile | ssid), not a PCIe
/// BDF and not a CXL.mem decoder index. `tenant` is the owner; a foreign
/// tenant pin is `CrossTenant` / SpectralCut `CrossCut`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedWindow {
    pub base: PhysAddr,
    pub len: u64,
    pub kind: WindowKind,
    pub sid: StreamId,
    pub tenant: TenantId,
}

impl TypedWindow {
    pub const fn new(
        base: PhysAddr,
        len: u64,
        kind: WindowKind,
        sid: StreamId,
        tenant: TenantId,
    ) -> Self {
        Self {
            base,
            len,
            kind,
            sid,
            tenant,
        }
    }

    /// Soft-SMMU pin request on this window's SID.
    pub const fn request(self) -> MapRequest {
        MapRequest::pin_accel(self.base, self.len, self.sid)
    }
}

/// Result of [`IommuMap::map_window`]: the request plus the non-identity pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedWindow {
    pub window: TypedWindow,
    pub region: MappedRegion,
}

impl IommuMap {
    /// Pin a typed window through Soft SMMU.
    ///
    /// Requires Memory+MAP. The window's tenant must match the cap.
    /// IOVA is non-identity on the window's SID. This does **not**
    /// program a CXL.mem HDM decoder.
    pub fn map_window(
        &mut self,
        cap: &Capability,
        win: TypedWindow,
    ) -> Result<MappedWindow, MapError> {
        Self::check_cap(cap)?;
        if cap.tenant != win.tenant {
            return Err(MapError::CrossTenant);
        }
        if win.len == 0 {
            return Err(MapError::BadRange);
        }
        let region = self.map(cap, win.request())?;
        Ok(MappedWindow {
            window: win,
            region,
        })
    }

    /// Pin `win` only if `sid` equals `win.sid`. Mismatch is `WrongStream`.
    pub fn map_window_sid(
        &mut self,
        cap: &Capability,
        win: TypedWindow,
        sid: StreamId,
    ) -> Result<MappedWindow, MapError> {
        if sid != win.sid {
            return Err(MapError::WrongStream);
        }
        self.map_window(cap, win)
    }

    /// Unmap a window IOVA on `sid`. Wrong SID is `WrongStream`; wrong
    /// tenant is `CrossTenant`. Memory+MAP is required.
    /// Select the requested stream before checking ownership: an SVA pin on
    /// another stream may cover the same numeric address. Like `unmap_stream`,
    /// a foreign owner takes precedence over a wrong SID on the fallback pin.
    pub fn unmap_window(
        &mut self,
        cap: &Capability,
        sid: StreamId,
        iova: PhysAddr,
    ) -> Result<MappedRegion, MapError> {
        self.unmap_stream(cap, sid.raw(), iova)
    }
}

/// Host red-team report for TypedWindow SID pin/map.
///
/// Sell line `[redteam] attack=typed-window-sid` — existing
/// `map_window_sid` / `unmap_window` path only. Exploration stub, **not**
/// CXL.mem silicon / QEMU CXL / BAR0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedWindowSidReport {
    pub match_ok: bool,
    pub wrong_stream: bool,
    pub cross_tenant: bool,
}

impl TypedWindowSidReport {
    pub fn all_ok(&self) -> bool {
        self.match_ok && self.wrong_stream && self.cross_tenant
    }
}

/// Matching SID admits; mismatched SID → `WrongStream`; foreign tenant
/// pin → `CrossTenant`. Reuses [`IommuMap::map_window_sid`] /
/// [`IommuMap::map_window`] only.
pub fn run_typed_window_sid_demo() -> TypedWindowSidReport {
    use crate::caps::{CapKind, CapRights};
    use crate::types::{ChipletId, TileId};

    let mut iommu = IommuMap::new();
    let tenant = TenantId(1);
    let foreign = TenantId(2);
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, tenant).with_generation(1);
    let foreign_cap =
        Capability::new(CapKind::Memory, CapRights::MEM_FULL, 2, foreign).with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
    let other = StreamId::accel(ChipletId(0), TileId(2), 3);
    let win = TypedWindow::new(PhysAddr(0xB000), 0x1000, WindowKind::Hbm, sid, tenant);

    let mapped = iommu.map_window_sid(&cap, win, sid);
    let match_ok = match &mapped {
        Ok(m) => {
            m.window.kind == WindowKind::Hbm
                && m.region.stream_id == sid.raw()
                && m.region.iova != win.base
        }
        Err(_) => false,
    };

    let pin_wrong = iommu.map_window_sid(&cap, win, other) == Err(MapError::WrongStream);
    let unmap_wrong = match &mapped {
        Ok(m) => iommu.unmap_window(&cap, other, m.region.iova) == Err(MapError::WrongStream),
        Err(_) => false,
    };
    let wrong_stream = pin_wrong && unmap_wrong;

    let cross_tenant = iommu.map_window(&foreign_cap, win) == Err(MapError::CrossTenant);

    TypedWindowSidReport {
        match_ok,
        wrong_stream,
        cross_tenant,
    }
}

/// Host red-team report for Soft-SMMU bad-range refuse.
///
/// Sell line `[redteam] attack=smmu-bad-range` — existing
/// [`IommuMap::map_window`] / [`IommuMap::bind_mm`] only. A zero-length
/// window, a window whose `base + len` overflows, and the reserved
/// PASID-0 [`crate::iommu::MmId`] are all [`MapError::BadRange`]. A valid
/// window and a valid mm admit. **Not** CrossTenant / WrongStream /
/// Overlap / TableFull; not CXL.mem silicon / BAR0; not hardware SMMU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuBadRangeReport {
    /// Valid window pin and valid mm bind admit.
    pub valid_ok: bool,
    /// `map_window` with `len == 0` → `BadRange`.
    pub zero_len: bool,
    /// `map_window` with `base + len` overflowing `u64` → `BadRange`.
    pub overflow: bool,
    /// `bind_mm` with reserved `MmId(0)` → `BadRange`.
    pub reserved_mm: bool,
}

impl SmmuBadRangeReport {
    pub fn all_ok(&self) -> bool {
        self.valid_ok && self.zero_len && self.overflow && self.reserved_mm
    }
}

/// Zero / overflowing window and reserved mm → [`MapError::BadRange`].
/// Reuses [`IommuMap::map_window`] / [`IommuMap::bind_mm`] only.
pub fn run_smmu_bad_range_demo() -> SmmuBadRangeReport {
    use crate::caps::{CapKind, CapRights};
    use crate::iommu::MmId;
    use crate::types::{ChipletId, TileId};

    let mut iommu = IommuMap::new();
    let tenant = TenantId(1);
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, tenant).with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
    let good = TypedWindow::new(PhysAddr(0xB000), 0x1000, WindowKind::Hbm, sid, tenant);
    let zero = TypedWindow::new(PhysAddr(0xC000), 0, WindowKind::Hbm, sid, tenant);
    let over = TypedWindow::new(
        PhysAddr(u64::MAX - 0xFFF),
        0x2000,
        WindowKind::Hbm,
        sid,
        tenant,
    );

    let valid_ok = iommu.map_window(&cap, good).is_ok()
        && iommu
            .bind_mm(
                &cap,
                StreamId::accel(ChipletId(0), TileId(2), 3),
                MmId(0x0100),
            )
            .is_ok();
    let zero_len = iommu.map_window(&cap, zero) == Err(MapError::BadRange);
    let overflow = iommu.map_window(&cap, over) == Err(MapError::BadRange);
    let reserved_mm = iommu.bind_mm(&cap, sid, MmId(0)) == Err(MapError::BadRange);

    SmmuBadRangeReport {
        valid_ok,
        zero_len,
        overflow,
        reserved_mm,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::{CapKind, CapRights, CapTable};
    use crate::cut::{bind_window, CutError, SpectralCut};
    use crate::space::{map_place, FabricAddr, Place, SpaceError};
    use crate::types::{ChipletId, TileId};

    fn mem_cap(obj: u32, tenant: TenantId) -> Capability {
        Capability::new(CapKind::Memory, CapRights::MEM_FULL, obj, tenant).with_generation(1)
    }

    fn win(kind: WindowKind, sid: StreamId, tenant: TenantId) -> TypedWindow {
        TypedWindow::new(PhysAddr(0xB000), 0x1000, kind, sid, tenant)
    }

    #[test]
    fn smmu_bad_range_demo_all_ok() {
        let r = run_smmu_bad_range_demo();
        assert!(r.valid_ok, "valid window + mm admit");
        assert!(r.zero_len, "zero-length window → BadRange");
        assert!(r.overflow, "base+len overflow → BadRange");
        assert!(r.reserved_mm, "MmId(0) → BadRange");
        assert!(r.all_ok());
    }

    #[test]
    fn kinds_are_honest_nouns() {
        assert_eq!(WindowKind::Hbm.name(), "HBM");
        assert_eq!(WindowKind::CxlMemStub.name(), "CXL_MEM_STUB");
        assert_eq!(WindowKind::Dram.name(), "DRAM");
        assert_eq!(WindowKind::Hbm.space(), MemorySpace::DeviceHbm);
        assert_eq!(WindowKind::CxlMemStub.space(), MemorySpace::CxlRegion);
        assert_eq!(WindowKind::Dram.space(), MemorySpace::Host);
        assert!(!WindowKind::CxlMemStub.space().allows_host_load());
    }

    #[test]
    fn unmap_window_selects_stream_with_overlapping_sva_addresses() {
        use crate::iommu::MmId;
        for separate_tenant in [false, true] {
            let mut iommu = IommuMap::new();
            let a = mem_cap(1, TenantId(1));
            let b = mem_cap(2, TenantId(if separate_tenant { 2 } else { 1 }));
            let foreign = mem_cap(3, TenantId(3));
            let sid_a = StreamId::accel(ChipletId(0), TileId(0), 0);
            let sid_b = StreamId::accel(ChipletId(0), TileId(u16::from(separate_tenant)), 1);
            let va = PhysAddr(0x4000);
            iommu.bind_mm(&a, sid_a, MmId(1)).unwrap();
            iommu.bind_mm(&b, sid_b, MmId(2)).unwrap();
            let first = iommu.map_va(&a, sid_a, va, PhysAddr(0x1000), 128).unwrap();
            let second = iommu.map_va(&b, sid_b, va, PhysAddr(0x2000), 128).unwrap();
            assert_eq!(iommu.resolve_ats(sid_a.raw(), va), Ok(PhysAddr(0x1000)));
            assert_eq!(iommu.resolve_ats(sid_b.raw(), va), Ok(PhysAddr(0x2000)));
            assert_eq!(
                iommu.unmap_window(&foreign, sid_b, va),
                Err(MapError::CrossTenant)
            );
            if separate_tenant {
                assert_eq!(
                    iommu.unmap_window(&a, sid_b, va),
                    Err(MapError::CrossTenant)
                );
            }
            assert_eq!(iommu.len(), 2);
            assert_eq!(iommu.atc_len(), 2);
            assert_eq!(
                iommu.unmap_window(&b, sid_b, PhysAddr(va.0 + 8)),
                Ok(second)
            );
            assert_eq!(iommu.len(), 1);
            assert_eq!(iommu.walk(sid_a, va).unwrap().pa, PhysAddr(0x1000));
            assert_eq!(iommu.resolve_ats(sid_a.raw(), va), Ok(PhysAddr(0x1000)));
            assert_eq!(iommu.walk(sid_b, va), Err(MapError::NotMapped));
            assert_eq!(iommu.resolve_ats(sid_b.raw(), va), Err(MapError::NotMapped));
            assert_eq!(
                iommu.unmap_window(&a, sid_b, va),
                Err(MapError::WrongStream)
            );
            assert_eq!(
                iommu.unmap_window(&foreign, sid_b, va),
                Err(MapError::CrossTenant)
            );
            assert_eq!(iommu.len(), 1);
            assert_eq!(iommu.unmap_window(&a, sid_a, va), Ok(first));
            assert!(iommu.is_empty());
            assert_eq!(iommu.atc_len(), 0);
        }
    }

    #[test]
    fn unmap_window_selects_typed_pin_after_overlapping_sva_pin() {
        use crate::iommu::MmId;
        // Discover the allocator-selected IOVA without relying on its formula.
        let a = mem_cap(1, TenantId(1));
        let b = mem_cap(2, TenantId(2));
        let sid_a = StreamId::accel(ChipletId(0), TileId(0), 0);
        let sid_b = StreamId::accel(ChipletId(0), TileId(1), 1);
        let window = win(WindowKind::Hbm, sid_b, b.tenant);
        let mut probe = IommuMap::new();
        probe.bind_mm(&a, sid_a, MmId(1)).unwrap();
        let iova = probe.map_window(&b, window).unwrap().region.iova;

        let mut iommu = IommuMap::new();
        iommu.bind_mm(&a, sid_a, MmId(1)).unwrap();
        let first = iommu.map_va(&a, sid_a, iova, PhysAddr(0x1000), 128).unwrap();
        let typed = iommu.map_window(&b, window).unwrap();
        assert_eq!(typed.region.iova, iova);
        assert_eq!(iommu.resolve_ats(sid_a.raw(), iova), Ok(first.guest_pa));
        assert_eq!(iommu.resolve_ats(sid_b.raw(), iova), Ok(window.base));
        assert_eq!(
            iommu.unmap_window(&b, sid_b, PhysAddr(iova.0 + 16)),
            Ok(typed.region)
        );
        assert_eq!(iommu.len(), 1);
        assert_eq!(iommu.resolve_ats(sid_a.raw(), iova), Ok(first.guest_pa));
        assert_eq!(iommu.resolve_ats(sid_b.raw(), iova), Err(MapError::NotMapped));
        assert_eq!(iommu.unmap_window(&a, sid_a, iova), Ok(first));
        assert!(iommu.is_empty());
    }

    #[test]
    fn map_window_non_identity_and_unmap() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let w = win(WindowKind::CxlMemStub, sid, TenantId(1));
        let mapped = iommu.map_window(&cap, w).unwrap();
        assert_eq!(mapped.window.kind, WindowKind::CxlMemStub);
        assert_ne!(mapped.region.iova.0, w.base.0);
        assert_eq!(mapped.region.stream_id, sid.raw());
        assert_eq!(
            iommu.resolve_stream(sid.raw(), mapped.region.iova).unwrap(),
            w.base
        );
        let gone = iommu.unmap_window(&cap, sid, mapped.region.iova).unwrap();
        assert_eq!(gone.stream_id, sid.raw());
        assert!(iommu
            .resolve_stream(sid.raw(), mapped.region.iova)
            .is_none());
    }

    #[test]
    fn map_window_wrong_sid_and_rights() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let other = StreamId::accel(ChipletId(0), TileId(2), 3);
        let w = win(WindowKind::Hbm, sid, TenantId(1));
        assert_eq!(
            iommu.map_window_sid(&cap, w, other),
            Err(MapError::WrongStream)
        );
        let mapped = iommu.map_window_sid(&cap, w, sid).unwrap();
        assert_eq!(
            iommu.unmap_window(&cap, other, mapped.region.iova),
            Err(MapError::WrongStream)
        );
        assert_eq!(
            iommu.resolve_result(other.raw(), mapped.region.iova, None),
            Err(MapError::StreamAbort)
        );
        let no_map = Capability::new(
            CapKind::Memory,
            CapRights(CapRights::READ | CapRights::WRITE),
            1,
            TenantId(1),
        )
        .with_generation(1);
        assert_eq!(
            iommu.map_window(&no_map, win(WindowKind::Dram, sid, TenantId(1))),
            Err(MapError::NoMemoryCap)
        );
        assert!(iommu.region_at_iova(mapped.region.iova).is_some());
    }

    #[test]
    fn foreign_tenant_pin_and_crosscut() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, TenantId(1));
        let b = mem_cap(2, TenantId(2));
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let win_a = win(WindowKind::CxlMemStub, sid, TenantId(1));
        let win_b = TypedWindow::new(
            PhysAddr(0xC000),
            0x1000,
            WindowKind::Dram,
            StreamId::accel(ChipletId(1), TileId(1), 0),
            TenantId(2),
        );
        assert_eq!(iommu.map_window(&b, win_a), Err(MapError::CrossTenant));
        let mapped = iommu.map_window(&a, win_a).unwrap();
        assert_eq!(
            iommu.unmap_window(&b, sid, mapped.region.iova),
            Err(MapError::CrossTenant)
        );

        let mut caps = CapTable::new(TenantId(1));
        let (_g, cut) = SpectralCut::qemu_chiplet_cut(400).unwrap();
        let cptr = caps
            .mint(crate::caps::Capability::new(
                CapKind::SpectralCut,
                CapRights::CUT_FULL,
                cut.id.0,
                TenantId(1),
            ))
            .unwrap();
        assert_eq!(
            bind_window(&caps, cptr, &cut, &win_b, TenantId(1)),
            Err(CutError::CrossCut)
        );
        assert!(bind_window(&caps, cptr, &cut, &win_a, TenantId(1)).is_ok());
        assert_eq!(
            cut.allow_window(&win_b, TenantId(1)),
            Err(CutError::CrossCut)
        );
    }

    #[test]
    fn cxl_stub_is_not_a_silent_load() {
        let here = Place::new(ChipletId(0), MemorySpace::TileSram);
        let there = FabricAddr::new(
            Place::new(ChipletId(1), WindowKind::CxlMemStub.space()),
            0x80,
        );
        assert_eq!(map_place(here, there), Err(SpaceError::SilentRemoteLoad));
    }

    #[test]
    fn typed_window_sid_demo_match_and_refuse() {
        let r = run_typed_window_sid_demo();
        assert!(r.match_ok, "matching SID map_window_sid admits");
        assert!(r.wrong_stream, "mismatched SID → WrongStream");
        assert!(r.cross_tenant, "foreign tenant pin → CrossTenant");
        assert!(r.all_ok());
    }

    #[test]
    fn request_and_region_carry_the_window_fields() {
        let sid = StreamId::accel(ChipletId(1), TileId(3), 4);
        let w = TypedWindow::new(PhysAddr(0xD000), 0x2000, WindowKind::Dram, sid, TenantId(5));
        let req = w.request();
        assert_eq!(req, MapRequest::pin_accel(PhysAddr(0xD000), 0x2000, sid));
        assert_eq!(req.stream(), sid);
        assert!(req.writable);

        let mut iommu = IommuMap::new();
        let cap = mem_cap(9, TenantId(5));
        let m = iommu.map_window(&cap, w).unwrap();
        assert_eq!(m.window, w);
        assert_eq!(m.region.guest_pa, w.base);
        assert_eq!(m.region.len, w.len);
        assert_eq!(m.region.tenant, TenantId(5));
        assert_eq!(m.region.object, 9);
        assert!(m.region.writable);
        assert_eq!(
            iommu.resolve_stream(sid.raw(), PhysAddr(m.region.iova.0 + 0x1800)),
            Some(PhysAddr(0xD000 + 0x1800))
        );
    }

    #[test]
    fn map_window_checks_cap_then_tenant_then_range() {
        let mut iommu = IommuMap::new();
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let zero_foreign = TypedWindow::new(PhysAddr(0xB000), 0, WindowKind::Hbm, sid, TenantId(2));
        let not_memory =
            Capability::new(CapKind::Activity, CapRights(CapRights::MAP), 1, TenantId(1))
                .with_generation(1);
        assert_eq!(
            iommu.map_window(&not_memory, zero_foreign),
            Err(MapError::NoMemoryCap)
        );
        let cap = mem_cap(1, TenantId(1));
        assert_eq!(
            iommu.map_window(&cap, zero_foreign),
            Err(MapError::CrossTenant)
        );
        let zero_own = TypedWindow {
            tenant: TenantId(1),
            ..zero_foreign
        };
        assert_eq!(iommu.map_window(&cap, zero_own), Err(MapError::BadRange));
        assert!(iommu.region_at_any_guest(PhysAddr(0xB000)).is_none());
        assert_eq!(
            iommu
                .map_window(&cap, win(WindowKind::Hbm, sid, TenantId(1)))
                .map(|m| m.region.len),
            Ok(0x1000)
        );
    }

    #[test]
    fn map_window_sid_mismatch_is_checked_first_and_pins_nothing() {
        let mut iommu = IommuMap::new();
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let other = StreamId::accel(ChipletId(1), TileId(2), 2);
        let no_map = Capability::new(CapKind::Memory, CapRights(CapRights::READ), 1, TenantId(1))
            .with_generation(1);
        let w = win(WindowKind::Hbm, sid, TenantId(1));
        assert_eq!(
            iommu.map_window_sid(&no_map, w, other),
            Err(MapError::WrongStream)
        );
        assert_eq!(
            iommu.map_window_sid(&no_map, w, sid),
            Err(MapError::NoMemoryCap)
        );
        assert!(iommu.region_at_any_guest(w.base).is_none());
        assert!(iommu.resolve_stream(sid.raw(), w.base).is_none());
    }

    #[test]
    fn remapping_a_pinned_window_on_its_sid_is_overlap() {
        let mut iommu = IommuMap::new();
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let cap = mem_cap(1, TenantId(1));
        let w = win(WindowKind::Hbm, sid, TenantId(1));
        let first = iommu.map_window(&cap, w).unwrap();
        assert_eq!(iommu.map_window(&cap, w), Err(MapError::Overlap));
        let tail = TypedWindow::new(PhysAddr(0xBFFF), 0x10, WindowKind::Hbm, sid, TenantId(1));
        assert_eq!(iommu.map_window(&cap, tail), Err(MapError::Overlap));
        let adjacent =
            TypedWindow::new(PhysAddr(0xC000), 0x1000, WindowKind::Hbm, sid, TenantId(1));
        let second = iommu.map_window(&cap, adjacent).unwrap();
        assert_ne!(first.region.iova, second.region.iova);
        assert_eq!(
            iommu.region_at_iova(first.region.iova).map(|r| r.guest_pa),
            Some(w.base)
        );
    }

    #[test]
    fn unmap_window_refusals_leave_the_pin_live() {
        let mut iommu = IommuMap::new();
        let sid = StreamId::accel(ChipletId(0), TileId(2), 2);
        let cap = mem_cap(1, TenantId(1));
        let mapped = iommu
            .map_window(&cap, win(WindowKind::Hbm, sid, TenantId(1)))
            .unwrap();
        let iova = mapped.region.iova;

        let unmapped_iova = PhysAddr(iova.0 + 0x1000);
        assert!(iommu.region_at_iova(unmapped_iova).is_none());
        assert_eq!(
            iommu.unmap_window(&cap, sid, unmapped_iova),
            Err(MapError::NotMapped)
        );
        let read_only = Capability::new(
            CapKind::Memory,
            CapRights(CapRights::READ | CapRights::WRITE),
            1,
            TenantId(1),
        )
        .with_generation(1);
        assert_eq!(
            iommu.unmap_window(&read_only, sid, iova),
            Err(MapError::NoMemoryCap)
        );
        assert_eq!(
            iommu.resolve_stream(sid.raw(), iova),
            Some(PhysAddr(0xB000))
        );

        let gone = iommu
            .unmap_window(&cap, sid, PhysAddr(iova.0 + 0x10))
            .unwrap();
        assert_eq!(gone.iova, iova);
        assert_eq!(
            iommu.unmap_window(&cap, sid, iova),
            Err(MapError::NotMapped)
        );
        assert!(iommu.resolve_stream(sid.raw(), iova).is_none());
    }

    #[test]
    fn reports_need_every_flag() {
        let sid = TypedWindowSidReport {
            match_ok: true,
            wrong_stream: true,
            cross_tenant: true,
        };
        assert!(sid.all_ok());
        for r in [
            TypedWindowSidReport {
                match_ok: false,
                ..sid
            },
            TypedWindowSidReport {
                wrong_stream: false,
                ..sid
            },
            TypedWindowSidReport {
                cross_tenant: false,
                ..sid
            },
        ] {
            assert!(!r.all_ok(), "{r:?}");
        }
        let bad = SmmuBadRangeReport {
            valid_ok: true,
            zero_len: true,
            overflow: true,
            reserved_mm: true,
        };
        assert!(bad.all_ok());
        for r in [
            SmmuBadRangeReport {
                valid_ok: false,
                ..bad
            },
            SmmuBadRangeReport {
                zero_len: false,
                ..bad
            },
            SmmuBadRangeReport {
                overflow: false,
                ..bad
            },
            SmmuBadRangeReport {
                reserved_mm: false,
                ..bad
            },
        ] {
            assert!(!r.all_ok(), "{r:?}");
        }
    }
}
