//! Soft SMMU: a software stream-ID page-table for accelerator DMA.
//!
//! Shape matches a future hardware SMMU / IOMMU as far as QEMU allows:
//! a Memory cap authorizes a guest PA range, each stream is its own IOVA
//! namespace, and `walk` / `resolve` follow
//! **STE → CD (SSID) → Stage-1 → Stage-2**. This is **not** a hardware
//! SMMU and **not** a full SMMUv3 emulator (no MMIO register file, no
//! command/event queue, no silicon SID).
//!
//! StreamIDs are **accelerator / chiplet** identities
//! (`chiplet | tile | ssid`), not PCIe BDF. That is the intentional
//! hole versus CPU IOMMU emulators (QEMU / OpenVMM), which index the
//! stream table by guest RequesterID.
//!
//! Walk (software tables, not 4K hardware PTEs):
//! ```text
//! StreamID → STE (must be Bound, config ≠ Abort)
//!          → SSID ≤ S1CDMax, CD.valid
//!          → Stage-1: IOVA → IPA
//!          → Stage-2 (Nested / S2): IPA → PA
//! ```
//! Default `map` installs Nested with **identity Stage-2** (`IPA == PA`)
//! so SoftNPU still sees `resolve(iova) == guest_pa`. `bind_nested`
//! allocates a distinct IPA window (`SOFT_SMMU_IPA_BASE`) so a host
//! test can watch both stages. `unbind_stage2` drops S2 only — S1
//! remains and the next nested walk is `Stage2Fault`.
//!
//! Lifecycle (OpenVMM / smmuv3-accel shaped, software only):
//! - A SID starts **Unbound**. DMA translate **aborts** until it is Bound.
//! - **Capture** on first sighting records the STE; it does not authorize
//!   translation.
//! - **Bind** (Memory+MAP, or the first authorized `map`) installs a
//!   context descriptor (SSID → CD) and enables the stream.
//! - `invalidate` is ATS / TLBI / CFG-cache shaped (software ATC).
//! - `unbind_cd` drops one SSID. `unbind_stream` / `flr` drop the STE
//!   (all SSIDs) and its pins — the FLR analogue.
//!
//! Dump/replay (optional bring-up kit, not a redo): [`crate::smmu_bringup`]
//! plus `docs/bringup/`. [`IommuMap::dump`] copies these software tables.
//!
//! Policy:
//! - Overlap is **per full SID** (STE + SSID) on guest PA. Two SIDs may
//!   pin the same guest PA to different IOVAs.
//! - IOVAs are allocated from per-(STE, CD) windows above 4 GiB, so a
//!   typical QEMU guest PA is never identity-mapped (`iova != guest_pa`).
//! - Entries are block descriptors (one pin = one range), not 4K PTEs.
//! - SSID ≥ `MAX_CDS` / above `S1CDMax`, or a missing / invalid CD, is
//!   `StreamAbort` (SSID/CD walk hardening).
//! - `CrossTenant` / `WrongStream` / `StreamAbort` / `NotMapped` /
//!   `Stage2Fault` / `SubmitSid` / `SidBudget` as below.
//! - **SID-at-submit (Host1x-shaped):** [`IommuMap::set_sid`] programs
//!   the job-head StreamID. [`IommuMap::resolve_submit`] refuses DMA
//!   until that SET_SID is armed for the submit. Not a Tegra driver.
//! - **PASID / SVA (software):** [`IommuMap::bind_mm`] binds a process
//!   [`MmId`] to this AccelDevice's SSID (the PASID). [`IommuMap::map_va`]
//!   installs Stage-1 at the process VA so Soft-CP DMA uses that VA.
//!   Host [`IommuMap::unmap_va`] drops S1 and invalidates the SSID ATC
//!   (TLB). Skipping invalidate leaves a stale ATC hit — that is the
//!   negative test, not a product UVA. Linux SVA / PASID inspiration
//!   only. **Not** ARM SVA, **not** PCIe PASID/PRI, **not** CUDA UVA,
//!   **not** hardware SMMU, **not** zero-copy SVA without invalidate.
//! - Per-tenant SID budget ([`SID_BUDGET_PER_TENANT`]) — process/tenant
//!   contexts, not a silicon SID allocator.
//! - Typed windows ([`crate::window::TypedWindow`]) pin through
//!   [`IommuMap::map_window`]. That is a CXL.mem-inspired stub, not a
//!   HDM decoder.
//!
//! Bank QoS / bandwidth coloring is out of scope here.

use crate::caps::{CapKind, CapRights, Capability};
use crate::types::{ChipletId, PhysAddr, TenantId, TileId, PAGE_4K};

pub const MAX_MAPS: usize = 16;
/// Software stream-table size (STE slots). Not a hardware stream-table.
pub const MAX_STES: usize = 8;
/// Context descriptors per STE (SSID → CD). Not a hardware CD table.
pub const MAX_CDS: usize = 8;
/// Software Stage-1 / Stage-2 block slots per CD / STE.
pub const MAX_PTES: usize = 16;
/// Software ATS / ATC lines. Not a device ATC.
pub const MAX_ATC: usize = 16;

/// SoftNPU / default virtqueue stream: chiplet 0, tile 0, ssid 0.
pub const DEFAULT_STREAM: u32 = 0;

/// Soft-SMMU IOVA window base (4 GiB). Guest RAM in the QEMU 128 MiB
/// demo lives well below this, so allocated IOVAs are non-identity.
pub const SOFT_SMMU_IOVA_BASE: u64 = 0x0001_0000_0000;

/// Distinct Stage-2 IPA window (8 GiB). Used only after [`IommuMap::bind_nested`].
pub const SOFT_SMMU_IPA_BASE: u64 = 0x0002_0000_0000;

/// 256 MiB of IOVA / IPA per STE slot.
pub const SOFT_SMMU_STE_SHIFT: u32 = 28;
/// 4 MiB of IOVA / IPA per CD slot inside an STE window.
pub const SOFT_SMMU_CD_SHIFT: u32 = 22;

/// Software S1CDMax (SSID must be `<=` this). Matches [`MAX_CDS`] − 1.
pub const SOFT_SMMU_S1CDMAX: u8 = (MAX_CDS - 1) as u8;

/// Per-tenant software SID budget (Bound CDs). Process/tenant-level
/// contexts. Exhausting it is [`MapError::SidBudget`]. Not a silicon
/// SID allocator and not hardware-grade isolation.
pub const SID_BUDGET_PER_TENANT: usize = 4;

/// Host1x-shaped job-head opcode (software). Soft-CP / IreeShapedCp
/// stamp `stream_id` as the SET_SID operand at submit. **Not** a Tegra
/// class opcode and not [`crate::accel::AccelOp`].
pub const SET_SID: u16 = 0x0001;

/// Accelerator / chiplet StreamID. **Not** a PCIe BDF.
///
/// Packing: `[31:24] chiplet | [23:8] tile | [7:0] ssid`.
/// `ssid` indexes a software context descriptor on that STE.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamId(pub u32);

impl StreamId {
    /// Compose a chiplet/tile/substream SID. This is the Aether-shaped
    /// identity; do not treat it as `bus:dev.fn`.
    pub const fn accel(chiplet: ChipletId, tile: TileId, ssid: u8) -> Self {
        Self(((chiplet.0 as u32) << 24) | ((tile.0 as u32) << 8) | (ssid as u32))
    }

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    pub const fn chiplet(self) -> ChipletId {
        ChipletId((self.0 >> 24) as u8)
    }

    pub const fn tile(self) -> TileId {
        TileId(((self.0 >> 8) & 0xffff) as u16)
    }

    /// Substream / context-descriptor index (software SSID).
    pub const fn ssid(self) -> u8 {
        (self.0 & 0xff) as u8
    }

    /// STE key: chiplet + tile, SSID cleared.
    pub const fn stream_key(self) -> u32 {
        self.0 & !0xff
    }

    pub const fn with_ssid(self, ssid: u8) -> Self {
        Self(self.stream_key() | (ssid as u32))
    }
}

/// Software process aspace id bound to a Soft-SMMU SSID (PASID-shaped).
///
/// Linux SVA / `iommu_sva_bind_device` inspiration: one mm per
/// AccelDevice [`IommuMap`] (that table *is* the PASID space). **Not** a
/// Linux `mm_struct`, **not** a PCIe PASID, **not** ARM SVA, **not**
/// CUDA UVA. `0` is reserved (PASID 0 analogue).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MmId(pub u16);

impl MmId {
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u16 {
        self.0
    }

    /// PASID 0 analogue — never a bound mm.
    pub const fn is_reserved(self) -> bool {
        self.0 == 0
    }
}

impl From<u32> for StreamId {
    fn from(raw: u32) -> Self {
        Self(raw)
    }
}

/// STE lifecycle. DMA aborts until [`StreamState::Bound`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Unbound,
    Captured,
    Bound,
}

/// Software STE.Config (SMMUv3-shaped). Not a hardware STE word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteConfig {
    /// STE invalid / disabled — walk aborts.
    Abort = 0,
    /// Stage-1 only: IOVA → PA.
    Stage1 = 1,
    /// Stage-2 only: IPA → PA (device programs IPA as the address).
    Stage2 = 2,
    /// Nested: IOVA → IPA → PA.
    Nested = 3,
}

/// Software ATS / TLBI / CFG invalidate. Not a hardware command queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvCmd {
    /// CMD_ATC_INV-shaped: drop ATC lines for `sid` (optionally an IOVA range).
    Ats {
        sid: StreamId,
        iova: Option<PhysAddr>,
        len: u64,
    },
    /// CMD_TLBI-shaped: drop ATC for one SID, or all if `sid` is `None`.
    Tlbi { sid: Option<StreamId> },
    /// CMD_CFGI_STE-shaped: drop ATC for every SSID on this STE.
    CfgSte { sid: StreamId },
    /// CMD_CFGI_CD-shaped: drop ATC for this SSID.
    CfgCd { sid: StreamId },
    /// Drop the whole software ATC.
    All,
}

/// Result of an STE → CD → Stage-1 → Stage-2 walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkResult {
    /// Address that was walked (IOVA, or IPA when [`SteConfig::Stage2`]).
    pub iova: PhysAddr,
    /// Stage-1 output (IPA). Equals `pa` on Stage-1-only / identity S2.
    pub ipa: PhysAddr,
    /// Final guest PA.
    pub pa: PhysAddr,
    pub config: SteConfig,
    /// Contiguous bytes remaining from `iova` before either translation
    /// stage ends. A cached translation must not extend past this boundary.
    pub len: u64,
}

/// One software block PTE (Stage-1 or Stage-2). Not a hardware descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftPte {
    pub va: u64,
    pub out: u64,
    pub len: u64,
    pub writable: bool,
}

/// Observational dump of one software CD. Not a hardware CD word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdTableDump {
    pub ssid: u8,
    pub valid: bool,
    pub asid: u16,
    pub s1: [Option<SoftPte>; MAX_PTES],
}

/// Observational dump of one software STE + its CDs and Stage-2.
/// Not a hardware STE word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SteTableDump {
    pub key: u32,
    pub state: StreamState,
    pub tenant: TenantId,
    pub config: SteConfig,
    pub s1cdmax: u8,
    pub distinct_ipa: bool,
    pub s2_vmid: u16,
    pub cds: [Option<CdTableDump>; MAX_CDS],
    pub s2: [Option<SoftPte>; MAX_PTES],
}

/// One software ATC line. Not a device ATC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtcDumpLine {
    pub sid: u32,
    pub iova: u64,
    pub pa: u64,
    pub len: u64,
}

/// Software-table snapshot for the bring-up dump/replay kit.
/// Not silicon, not an SMMUv3 emulator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftSmmuDump {
    pub stes: [Option<SteTableDump>; MAX_STES],
    pub regions: [Option<MappedRegion>; MAX_MAPS],
    pub atc: [Option<AtcDumpLine>; MAX_ATC],
    pub atc_hits: u32,
    pub atc_misses: u32,
}

impl StreamState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unbound => "Unbound",
            Self::Captured => "Captured",
            Self::Bound => "Bound",
        }
    }
}

impl SteConfig {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Abort => "Abort",
            Self::Stage1 => "Stage1",
            Self::Stage2 => "Stage2",
            Self::Nested => "Nested",
        }
    }
}

/// Pin request. `stream_id` is a packed [`StreamId`] (chiplet/tile/ssid).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapRequest {
    pub guest_pa: PhysAddr,
    pub len: u64,
    pub stream_id: u32,
    pub writable: bool,
}

impl MapRequest {
    pub const fn pin(guest_pa: PhysAddr, len: u64) -> Self {
        Self::pin_stream(guest_pa, len, DEFAULT_STREAM)
    }

    pub const fn pin_stream(guest_pa: PhysAddr, len: u64, stream_id: u32) -> Self {
        Self {
            guest_pa,
            len,
            stream_id,
            writable: true,
        }
    }

    pub const fn pin_accel(guest_pa: PhysAddr, len: u64, sid: StreamId) -> Self {
        Self::pin_stream(guest_pa, len, sid.raw())
    }

    pub const fn stream(self) -> StreamId {
        StreamId(self.stream_id)
    }
}

/// One pinned Soft-SMMU block descriptor (host ledger; the walk uses S1/S2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappedRegion {
    pub guest_pa: PhysAddr,
    pub iova: PhysAddr,
    pub len: u64,
    pub tenant: TenantId,
    pub object: u32,
    pub stream_id: u32,
    pub writable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// No Memory cap, or the cap lacks [`CapRights::MAP`].
    NoMemoryCap,
    BadRange,
    /// Guest-PA overlap on the **same** SID (same tenant).
    Overlap,
    TableFull,
    NotMapped,
    /// Another tenant owns the window, or the authorizing cap's tenant
    /// does not match the pinned region / bound STE.
    CrossTenant,
    /// The PA / IOVA is mapped, but not on the requested SID.
    WrongStream,
    /// SID is Unbound or Captured, SSID is illegal, or its CD is missing.
    /// DMA must abort.
    StreamAbort,
    /// Nested / Stage-2 walk: Stage-1 hit, Stage-2 miss.
    Stage2Fault,
    /// DMA / walk on the submit path with no programmed SET_SID.
    /// Bind-at-map is not enough; Host1x-shaped submit must stamp SID.
    SubmitSid,
    /// Per-tenant SID pool exhausted ([`SID_BUDGET_PER_TENANT`]).
    SidBudget,
}

impl MapError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoMemoryCap => "NoMemoryCap",
            Self::BadRange => "BadRange",
            Self::Overlap => "Overlap",
            Self::TableFull => "TableFull",
            Self::NotMapped => "NotMapped",
            Self::CrossTenant => "CrossTenant",
            Self::WrongStream => "WrongStream",
            Self::StreamAbort => "StreamAbort",
            Self::Stage2Fault => "Stage2Fault",
            Self::SubmitSid => "SubmitSid",
            Self::SidBudget => "SidBudget",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ContextDesc {
    ssid: u8,
    valid: bool,
    asid: u16,
    /// Bound [`MmId`]. `0` = no SVA (IOVA pins only).
    mm: u16,
    s1: [Option<SoftPte>; MAX_PTES],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamTableEntry {
    key: u32,
    state: StreamState,
    tenant: TenantId,
    config: SteConfig,
    s1cdmax: u8,
    /// When true, `map` allocates IPA in [`SOFT_SMMU_IPA_BASE`].
    distinct_ipa: bool,
    s2_vmid: u16,
    s2: [Option<SoftPte>; MAX_PTES],
    cds: [Option<ContextDesc>; MAX_CDS],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AtsLine {
    sid: u32,
    iova: u64,
    pa: u64,
    len: u64,
}

/// Software IOMMU: STE → CD → Stage-1 → Stage-2.
#[derive(Clone, Debug)]
pub struct IommuMap {
    stes: [Option<StreamTableEntry>; MAX_STES],
    regions: [Option<MappedRegion>; MAX_MAPS],
    atc: [Option<AtsLine>; MAX_ATC],
    atc_hits: u32,
    atc_misses: u32,
    /// Host1x-shaped job-head StreamID. `None` until [`Self::set_sid`].
    submit_sid: Option<u32>,
}

impl IommuMap {
    /// Copy into existing storage without constructing a full table temporary.
    /// Exhaustive destructuring makes added state a compile-time obligation.
    pub(crate) fn copy_state_from(&mut self, source: &Self) {
        let Self {
            stes,
            regions,
            atc,
            atc_hits,
            atc_misses,
            submit_sid,
        } = self;
        stes.copy_from_slice(&source.stes);
        regions.copy_from_slice(&source.regions);
        atc.copy_from_slice(&source.atc);
        *atc_hits = source.atc_hits;
        *atc_misses = source.atc_misses;
        *submit_sid = source.submit_sid;
    }

    pub const fn new() -> Self {
        Self {
            stes: [None; MAX_STES],
            regions: [None; MAX_MAPS],
            atc: [None; MAX_ATC],
            atc_hits: 0,
            atc_misses: 0,
            submit_sid: None,
        }
    }

    pub fn len(&self) -> usize {
        self.regions.iter().filter(|r| r.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn ste_count(&self) -> usize {
        self.stes.iter().filter(|s| s.is_some()).count()
    }

    pub fn atc_len(&self) -> usize {
        self.atc.iter().filter(|l| l.is_some()).count()
    }

    pub fn atc_hits(&self) -> u32 {
        self.atc_hits
    }

    pub fn atc_misses(&self) -> u32 {
        self.atc_misses
    }

    pub fn ste_config(&self, sid: StreamId) -> SteConfig {
        self.ste(sid).map(|s| s.config).unwrap_or(SteConfig::Abort)
    }

    /// IOVA window for software STE slot `ste_idx` and CD slot `cd_slot`.
    pub const fn window_base(ste_idx: usize, cd_slot: usize) -> u64 {
        SOFT_SMMU_IOVA_BASE
            .wrapping_add((ste_idx as u64) << SOFT_SMMU_STE_SHIFT)
            .wrapping_add((cd_slot as u64) << SOFT_SMMU_CD_SHIFT)
    }

    /// IPA window for software STE slot `ste_idx` and CD slot `cd_slot`.
    pub const fn ipa_window_base(ste_idx: usize, cd_slot: usize) -> u64 {
        SOFT_SMMU_IPA_BASE
            .wrapping_add((ste_idx as u64) << SOFT_SMMU_STE_SHIFT)
            .wrapping_add((cd_slot as u64) << SOFT_SMMU_CD_SHIFT)
    }

    /// Authorize + pin. Refuses anything that is not a Memory cap with MAP.
    /// First authorized use **captures and binds** the SID, then allocates
    /// a non-identity IOVA in that stream namespace and installs S1 + S2.
    pub fn map(&mut self, cap: &Capability, req: MapRequest) -> Result<MappedRegion, MapError> {
        Self::check_cap(cap)?;
        if req.len == 0 {
            return Err(MapError::BadRange);
        }
        if req.guest_pa.0.checked_add(req.len).is_none() {
            return Err(MapError::BadRange);
        }
        self.bind_stream(cap, req.stream())?;
        if let Some(err) =
            self.guest_overlap_error(req.guest_pa, req.len, req.stream_id, cap.tenant)
        {
            return Err(err);
        }
        let slot = self
            .regions
            .iter()
            .position(|r| r.is_none())
            .ok_or(MapError::TableFull)?;
        let iova = self.alloc_iova(req.stream(), req.guest_pa, req.len)?;
        let ipa = self.alloc_ipa(req.stream(), req.guest_pa, req.len)?;
        self.install_s1(req.stream(), iova.0, ipa, req.len, req.writable)?;
        if let Err(e) = self.install_s2(req.stream(), ipa, req.guest_pa.0, req.len, req.writable) {
            self.remove_s1(req.stream(), iova.0);
            return Err(e);
        }
        let region = MappedRegion {
            guest_pa: req.guest_pa,
            iova,
            len: req.len,
            tenant: cap.tenant,
            object: cap.object,
            stream_id: req.stream_id,
            writable: req.writable,
        };
        self.regions[slot] = Some(region);
        self.invalidate_ats_range(req.stream(), iova, req.len);
        Ok(region)
    }

    pub fn check_cap(cap: &Capability) -> Result<(), MapError> {
        if cap.kind != CapKind::Memory {
            return Err(MapError::NoMemoryCap);
        }
        if !cap.rights.contains(CapRights::MAP) {
            return Err(MapError::NoMemoryCap);
        }
        Ok(())
    }

    /// Record first sighting of a SID. Does not authorize DMA.
    pub fn capture(&mut self, sid: StreamId) -> Result<StreamState, MapError> {
        if let Some(i) = self.ste_index(sid) {
            return Ok(self.stes[i].as_ref().unwrap().state);
        }
        let slot = self
            .stes
            .iter()
            .position(|s| s.is_none())
            .ok_or(MapError::TableFull)?;
        self.stes[slot] = Some(StreamTableEntry {
            key: sid.stream_key(),
            state: StreamState::Captured,
            tenant: TenantId(0),
            config: SteConfig::Abort,
            s1cdmax: SOFT_SMMU_S1CDMAX,
            distinct_ipa: false,
            s2_vmid: 0,
            s2: [None; MAX_PTES],
            cds: [None; MAX_CDS],
        });
        Ok(StreamState::Captured)
    }

    /// Bind a SID (STE + this SSID's CD). Requires Memory+MAP.
    /// Capture-only streams stay aborting until this succeeds.
    pub fn bind_stream(
        &mut self,
        cap: &Capability,
        sid: StreamId,
    ) -> Result<StreamState, MapError> {
        Self::check_cap(cap)?;
        Self::require_ssid_range(sid)?;
        let _ = self.capture(sid)?;
        let ste_i = self.ste_index(sid).ok_or(MapError::TableFull)?;
        {
            let ste = self.stes[ste_i].as_ref().unwrap();
            if sid.ssid() > ste.s1cdmax {
                return Err(MapError::StreamAbort);
            }
            if ste.state == StreamState::Bound && ste.tenant != cap.tenant {
                return Err(MapError::CrossTenant);
            }
        }
        let already = self.cd_slot_of(sid).is_some();
        if !already && self.tenant_sid_count(cap.tenant) >= SID_BUDGET_PER_TENANT {
            return Err(MapError::SidBudget);
        }
        {
            let ste = self.stes[ste_i].as_mut().unwrap();
            ste.tenant = cap.tenant;
            ste.state = StreamState::Bound;
            if ste.config == SteConfig::Abort {
                ste.config = SteConfig::Nested;
            }
        }
        self.ensure_cd(ste_i, sid.ssid())?;
        Ok(StreamState::Bound)
    }

    /// Bind process mm ↔ this SSID's CD. Per-[`IommuMap`] PASID space
    /// (each AccelDevice owns one table). The software PASID is the SSID.
    ///
    /// Requires Memory+MAP. One mm per table; re-bind of the same pair
    /// is idempotent. SID-at-submit is unchanged. Not ARM SVA / PCIe
    /// PASID / CUDA UVA.
    pub fn bind_mm(&mut self, cap: &Capability, sid: StreamId, mm: MmId) -> Result<u8, MapError> {
        if mm.is_reserved() {
            return Err(MapError::BadRange);
        }
        self.bind_stream(cap, sid)?;
        if let Some(existing) = self.sid_for_mm(mm) {
            if existing != sid {
                return Err(MapError::Overlap);
            }
            return Ok(sid.ssid());
        }
        if let Some(bound) = self.mm_of(sid) {
            if bound != mm {
                return Err(MapError::Overlap);
            }
            return Ok(sid.ssid());
        }
        let ste_i = self.ste_index(sid).ok_or(MapError::StreamAbort)?;
        let cd_i = self.cd_slot_of(sid).ok_or(MapError::StreamAbort)?;
        {
            let cd = self.stes[ste_i].as_mut().unwrap().cds[cd_i]
                .as_mut()
                .ok_or(MapError::StreamAbort)?;
            cd.mm = mm.0;
            cd.asid = mm.0;
        }
        Ok(sid.ssid())
    }

    /// Process mm bound on this SSID, if SVA is armed.
    pub fn mm_of(&self, sid: StreamId) -> Option<MmId> {
        let ste = self.ste(sid)?;
        let cd_i = self.cd_slot_of(sid)?;
        let cd = ste.cds[cd_i].as_ref()?;
        if cd.mm == 0 {
            None
        } else {
            Some(MmId(cd.mm))
        }
    }

    /// Reverse lookup in this AccelDevice PASID space.
    pub fn sid_for_mm(&self, mm: MmId) -> Option<StreamId> {
        if mm.is_reserved() {
            return None;
        }
        for ste in self.stes.iter().flatten() {
            for cd in ste.cds.iter().flatten() {
                if cd.valid && cd.mm == mm.0 {
                    return Some(StreamId(ste.key | u32::from(cd.ssid)));
                }
            }
        }
        None
    }

    /// SVA pin: Stage-1 VA is the process VA (DMA address), not an
    /// allocated IOVA above 4 GiB. Requires [`Self::bind_mm`] first.
    pub fn map_va(
        &mut self,
        cap: &Capability,
        sid: StreamId,
        va: PhysAddr,
        guest_pa: PhysAddr,
        len: u64,
    ) -> Result<MappedRegion, MapError> {
        Self::check_cap(cap)?;
        if len == 0 {
            return Err(MapError::BadRange);
        }
        if va.0.checked_add(len).is_none() || guest_pa.0.checked_add(len).is_none() {
            return Err(MapError::BadRange);
        }
        self.require_bound(sid)?;
        if self.mm_of(sid).is_none() {
            return Err(MapError::StreamAbort);
        }
        if self.ste(sid).is_some_and(|s| s.tenant != cap.tenant) {
            return Err(MapError::CrossTenant);
        }
        if let Some(err) = self.guest_overlap_error(guest_pa, len, sid.raw(), cap.tenant) {
            return Err(err);
        }
        if let Some(err) = self.va_overlap_error(va, len, sid.raw(), cap.tenant) {
            return Err(err);
        }
        let slot = self
            .regions
            .iter()
            .position(|r| r.is_none())
            .ok_or(MapError::TableFull)?;
        let ipa = self.alloc_ipa(sid, guest_pa, len)?;
        self.install_s1(sid, va.0, ipa, len, true)?;
        if let Err(e) = self.install_s2(sid, ipa, guest_pa.0, len, true) {
            self.remove_s1(sid, va.0);
            return Err(e);
        }
        let region = MappedRegion {
            guest_pa,
            iova: va,
            len,
            tenant: cap.tenant,
            object: cap.object,
            stream_id: sid.raw(),
            writable: true,
        };
        self.regions[slot] = Some(region);
        self.invalidate_ats_range(sid, va, len);
        Ok(region)
    }

    /// Drop the VA pin and invalidate this SSID's ATC (software TLB).
    ///
    /// That pairing is the product rule: unmap without invalidate is
    /// stale SVA, not zero-copy UVA.
    ///
    /// Tenant-checked (issue #161): needs Memory+MAP and the pin's owning
    /// tenant; another tenant's pin is [`MapError::CrossTenant`] and stays.
    pub fn unmap_va(
        &mut self,
        cap: &Capability,
        sid: StreamId,
        va: PhysAddr,
    ) -> Result<MappedRegion, MapError> {
        self.unmap_stream(cap, sid.raw(), va)
    }

    /// Fault injection: drop S1 / the pin ledger and **leave** the SSID
    /// ATC. `resolve_ats` then returns a stale PA until [`InvCmd::CfgCd`].
    /// Not a public submit path. Tenant-checked like [`Self::unmap_va`].
    pub fn unmap_va_keep_atc(
        &mut self,
        cap: &Capability,
        sid: StreamId,
        va: PhysAddr,
    ) -> Result<MappedRegion, MapError> {
        Self::check_cap(cap)?;
        let pos = match self.pin_pos_for_stream_unmap(sid.raw(), va) {
            Some(p) => p,
            None => return Err(MapError::NotMapped),
        };
        if self.regions[pos].as_ref().unwrap().tenant != cap.tenant {
            return Err(MapError::CrossTenant);
        }
        let mapped = self.regions[pos].as_ref().unwrap().stream_id;
        if mapped != sid.raw() {
            return Err(MapError::WrongStream);
        }
        let region = self.regions[pos].take().unwrap();
        self.drop_pin_tables_keep_atc(&region);
        Ok(region)
    }

    /// Bind for a nested walk whose Stage-1 IPA is **not** the guest PA.
    /// SoftNPU does not need this; host tests use it to watch S1 then S2.
    pub fn bind_nested(
        &mut self,
        cap: &Capability,
        sid: StreamId,
    ) -> Result<StreamState, MapError> {
        let st = self.bind_stream(cap, sid)?;
        if let Some(i) = self.ste_index(sid) {
            let ste = self.stes[i].as_mut().unwrap();
            ste.config = SteConfig::Nested;
            ste.distinct_ipa = true;
            ste.s2_vmid = sid.tile().0;
        }
        Ok(st)
    }

    /// FLR analogue: drop the STE (all SSIDs) and its pins. Next DMA aborts.
    pub fn unbind_stream(&mut self, sid: StreamId) -> Result<(), MapError> {
        let Some(ste_i) = self.ste_index(sid) else {
            return Err(MapError::NotMapped);
        };
        let key = sid.stream_key();
        for r in self.regions.iter_mut() {
            if r.as_ref()
                .is_some_and(|x| StreamId(x.stream_id).stream_key() == key)
            {
                *r = None;
            }
        }
        self.invalidate_ste_key(key);
        self.clear_submit_if(|s| s.stream_key() == key);
        self.stes[ste_i] = None;
        Ok(())
    }

    /// Function-level reset analogue. Same as [`Self::unbind_stream`].
    pub fn flr(&mut self, sid: StreamId) -> Result<(), MapError> {
        self.unbind_stream(sid)
    }

    /// Drop one SSID's CD + S1 + pins. Sibling SSIDs on the STE stay Bound.
    pub fn unbind_cd(&mut self, sid: StreamId) -> Result<(), MapError> {
        let ste_i = self.ste_index(sid).ok_or(MapError::NotMapped)?;
        let cd_i = self.cd_slot_of(sid).ok_or(MapError::NotMapped)?;
        let raw = sid.raw();
        for r in self.regions.iter_mut() {
            if r.as_ref().is_some_and(|x| x.stream_id == raw) {
                *r = None;
            }
        }
        self.stes[ste_i].as_mut().unwrap().cds[cd_i] = None;
        self.gc_s2(ste_i);
        self.clear_submit_if(|s| s.raw() == raw);
        let _ = self.invalidate(InvCmd::CfgCd { sid });
        let empty = self.stes[ste_i]
            .as_ref()
            .unwrap()
            .cds
            .iter()
            .all(|c| c.is_none());
        if empty {
            if let Some(ste) = self.stes[ste_i].as_mut() {
                ste.state = StreamState::Captured;
                ste.config = SteConfig::Abort;
                ste.s2 = [None; MAX_PTES];
                ste.distinct_ipa = false;
            }
        }
        Ok(())
    }

    /// Drop Stage-2 PTEs for this STE. S1 remains; a Nested walk faults.
    pub fn unbind_stage2(&mut self, sid: StreamId) -> Result<(), MapError> {
        let ste_i = self.ste_index(sid).ok_or(MapError::NotMapped)?;
        self.stes[ste_i].as_mut().unwrap().s2 = [None; MAX_PTES];
        self.invalidate_ste_key(sid.stream_key());
        Ok(())
    }

    /// ATS / TLBI / CFG-cache invalidate. Page tables are not dropped.
    pub fn invalidate(&mut self, cmd: InvCmd) -> Result<u32, MapError> {
        let before = self.atc_len();
        match cmd {
            InvCmd::All => {
                self.atc = [None; MAX_ATC];
            }
            InvCmd::Tlbi { sid: None } => {
                self.atc = [None; MAX_ATC];
            }
            InvCmd::Tlbi { sid: Some(sid) } => {
                self.drop_atc(|l| l.sid == sid.raw());
            }
            InvCmd::CfgCd { sid } => {
                self.drop_atc(|l| l.sid == sid.raw());
            }
            InvCmd::CfgSte { sid } => {
                let key = sid.stream_key();
                self.drop_atc(|l| StreamId(l.sid).stream_key() == key);
            }
            InvCmd::Ats { sid, iova, len } => match iova {
                None => self.drop_atc(|l| l.sid == sid.raw()),
                Some(base) => self.invalidate_ats_range(sid, base, len),
            },
        }
        Ok((before.saturating_sub(self.atc_len())) as u32)
    }

    pub fn stream_state(&self, sid: StreamId) -> StreamState {
        if Self::ssid_out_of_range(sid) {
            return StreamState::Unbound;
        }
        self.ste(sid)
            .map(|s| {
                if sid.ssid() > s.s1cdmax {
                    return StreamState::Unbound;
                }
                if s.state != StreamState::Bound || s.config == SteConfig::Abort {
                    return s.state;
                }
                if self.cd_slot_of(sid).is_some() {
                    StreamState::Bound
                } else {
                    StreamState::Captured
                }
            })
            .unwrap_or(StreamState::Unbound)
    }

    pub fn is_bound(&self, sid: StreamId) -> bool {
        self.stream_state(sid) == StreamState::Bound
    }

    /// Bound CDs charged to `tenant` (software SID pool).
    pub fn tenant_sid_count(&self, tenant: TenantId) -> usize {
        self.stes
            .iter()
            .flatten()
            .filter(|ste| ste.tenant == tenant)
            .map(|ste| ste.cds.iter().filter(|c| c.is_some()).count())
            .sum()
    }

    pub fn sid_budget_left(&self, tenant: TenantId) -> usize {
        SID_BUDGET_PER_TENANT.saturating_sub(self.tenant_sid_count(tenant))
    }

    /// Host1x-shaped SET_SID: program the job-head StreamID.
    ///
    /// Privileged: Memory+MAP. SID must already be Bound. Does not DMA.
    /// Soft-CP / IreeShapedCp call this (or [`Self::set_sid_bound`]) at
    /// submit before walking IOVAs. Not a Tegra Host1x class opcode.
    pub fn set_sid(&mut self, cap: &Capability, sid: StreamId) -> Result<StreamId, MapError> {
        Self::check_cap(cap)?;
        self.require_bound(sid)?;
        if self.ste(sid).is_some_and(|s| s.tenant != cap.tenant) {
            return Err(MapError::CrossTenant);
        }
        self.submit_sid = Some(sid.raw());
        Ok(sid)
    }

    /// SET_SID when the SID is already Bound. `AccelDevice::submit` has
    /// no cap; bind already required Memory+MAP.
    pub fn set_sid_bound(&mut self, sid: StreamId) -> Result<StreamId, MapError> {
        self.require_bound(sid)?;
        self.submit_sid = Some(sid.raw());
        Ok(sid)
    }

    /// Programmed job-head StreamID, if SET_SID has armed this submit.
    pub fn submit_sid(&self) -> Option<StreamId> {
        self.submit_sid.map(StreamId::from_raw)
    }

    /// Drop the submit latch (end of job / FLR analogue).
    pub fn clear_submit_sid(&mut self) {
        self.submit_sid = None;
    }

    fn clear_submit_if(&mut self, pred: impl Fn(StreamId) -> bool) {
        if self.submit_sid.is_some_and(|s| pred(StreamId(s))) {
            self.submit_sid = None;
        }
    }

    /// STE→CD→S1→S2 **for this submit**. Refuses until SET_SID is
    /// programmed; packet SID ≠ armed SID is [`MapError::WrongStream`].
    pub fn walk_submit(&self, sid: StreamId, addr: PhysAddr) -> Result<WalkResult, MapError> {
        let armed = self.submit_sid.ok_or(MapError::SubmitSid)?;
        if armed != sid.raw() {
            return Err(MapError::WrongStream);
        }
        self.walk(sid, addr)
    }

    /// IOVA → PA on the submit path. Bind-at-map is not enough.
    pub fn resolve_submit(
        &self,
        stream_id: u32,
        iova: PhysAddr,
        tenant: Option<TenantId>,
    ) -> Result<PhysAddr, MapError> {
        let armed = self.submit_sid.ok_or(MapError::SubmitSid)?;
        if armed != stream_id {
            return Err(MapError::WrongStream);
        }
        self.resolve_result(stream_id, iova, tenant)
    }

    /// Submit-path resolve through the software ATC (SSID TLB).
    ///
    /// SVA DMA uses this so a skipped SSID invalidate is a stale hit.
    /// SET_SID still required. Tables stay the source of truth on miss.
    pub fn resolve_submit_ats(
        &mut self,
        stream_id: u32,
        iova: PhysAddr,
        tenant: Option<TenantId>,
    ) -> Result<PhysAddr, MapError> {
        let armed = self.submit_sid.ok_or(MapError::SubmitSid)?;
        if armed != stream_id {
            return Err(MapError::WrongStream);
        }
        if let Some(t) = tenant {
            if self.ste(StreamId(stream_id)).is_some_and(|s| s.tenant != t) {
                return Err(MapError::CrossTenant);
            }
        }
        self.resolve_ats(stream_id, iova)
    }

    /// STE → CD → Stage-1 → Stage-2. Does not touch the ATC.
    pub fn walk(&self, sid: StreamId, addr: PhysAddr) -> Result<WalkResult, MapError> {
        self.require_bound(sid)?;
        let ste = self.ste(sid).ok_or(MapError::StreamAbort)?;
        let cd_i = self.cd_slot_of(sid).ok_or(MapError::StreamAbort)?;
        let cd = ste.cds[cd_i].as_ref().ok_or(MapError::StreamAbort)?;
        if !cd.valid {
            return Err(MapError::StreamAbort);
        }
        let config = ste.config;
        if config == SteConfig::Abort {
            return Err(MapError::StreamAbort);
        }
        let (ipa, leaf_len) = if config == SteConfig::Stage2 {
            (addr.0, 0)
        } else {
            let pte = Self::pte_hit(&cd.s1, addr.0).ok_or(MapError::NotMapped)?;
            let off = addr.0 - pte.va;
            (pte.out + off, pte.len - off)
        };
        if config == SteConfig::Stage1 {
            return Ok(WalkResult {
                iova: addr,
                ipa: PhysAddr(ipa),
                pa: PhysAddr(ipa),
                config,
                len: leaf_len,
            });
        }
        let s2 = Self::pte_hit(&ste.s2, ipa).ok_or(MapError::Stage2Fault)?;
        let off = ipa - s2.va;
        let pa = s2.out + off;
        let remaining = s2.len - off;
        let len = if leaf_len == 0 {
            remaining
        } else {
            leaf_len.min(remaining)
        };
        Ok(WalkResult {
            iova: addr,
            ipa: PhysAddr(ipa),
            pa: PhysAddr(pa),
            config,
            len,
        })
    }

    /// Resolve through the software ATC, then walk and fill. Tables stay.
    pub fn resolve_ats(&mut self, stream_id: u32, iova: PhysAddr) -> Result<PhysAddr, MapError> {
        let sid = StreamId(stream_id);
        self.require_bound(sid)?;
        if let Some(pa) = self.atc_lookup(stream_id, iova.0) {
            self.atc_hits = self.atc_hits.saturating_add(1);
            return Ok(pa);
        }
        self.atc_misses = self.atc_misses.saturating_add(1);
        let w = self.walk(sid, iova)?;
        self.atc_insert(stream_id, iova.0, w.pa.0, w.len);
        Ok(w.pa)
    }

    /// Resolve a nonempty contiguous DMA extent through the software ATC.
    /// Every cached/walked segment must exist and map to consecutive guest PAs.
    /// This deliberately retains stale hits after skipped-invalidate injection;
    /// callers must pair unmap with invalidation, as for `resolve_ats`.
    pub fn resolve_ats_range(
        &mut self,
        stream_id: u32,
        iova: PhysAddr,
        len: u64,
    ) -> Result<PhysAddr, MapError> {
        if len == 0 {
            return Err(MapError::BadRange);
        }
        let end = iova.0.checked_add(len).ok_or(MapError::BadRange)?;
        let mut cursor = iova.0;
        let mut first: Option<PhysAddr> = None;
        while cursor < end {
            let pa = self.resolve_ats(stream_id, PhysAddr(cursor))?;
            let base = *first.get_or_insert(pa);
            base.0.checked_add(len).ok_or(MapError::BadRange)?;
            if pa.0 != base.0 + (cursor - iova.0) {
                return Err(MapError::BadRange);
            }
            let (_, remaining) = self
                .atc_extent(stream_id, cursor)
                .ok_or(MapError::NotMapped)?;
            cursor += remaining.min(end - cursor);
        }
        first.ok_or(MapError::BadRange)
    }

    /// SET_SID/tenant-checked form of `resolve_ats_range` for queued DMA.
    pub fn resolve_submit_ats_range(
        &mut self,
        stream_id: u32,
        iova: PhysAddr,
        len: u64,
        tenant: Option<TenantId>,
    ) -> Result<PhysAddr, MapError> {
        let armed = self.submit_sid.ok_or(MapError::SubmitSid)?;
        if armed != stream_id {
            return Err(MapError::WrongStream);
        }
        if let Some(t) = tenant {
            if self.ste(StreamId(stream_id)).is_some_and(|s| s.tenant != t) {
                return Err(MapError::CrossTenant);
            }
        }
        self.resolve_ats_range(stream_id, iova, len)
    }

    fn ste_index(&self, sid: StreamId) -> Option<usize> {
        let key = sid.stream_key();
        self.stes
            .iter()
            .position(|s| s.as_ref().is_some_and(|e| e.key == key))
    }

    fn ste(&self, sid: StreamId) -> Option<&StreamTableEntry> {
        self.ste_index(sid).and_then(|i| self.stes[i].as_ref())
    }

    fn cd_slot_of(&self, sid: StreamId) -> Option<usize> {
        self.ste(sid).and_then(|e| {
            e.cds
                .iter()
                .position(|c| c.as_ref().is_some_and(|d| d.valid && d.ssid == sid.ssid()))
        })
    }

    fn ssid_out_of_range(sid: StreamId) -> bool {
        sid.ssid() as usize >= MAX_CDS
    }

    fn require_ssid_range(sid: StreamId) -> Result<(), MapError> {
        if Self::ssid_out_of_range(sid) {
            Err(MapError::StreamAbort)
        } else {
            Ok(())
        }
    }

    fn ensure_cd(&mut self, ste_i: usize, ssid: u8) -> Result<usize, MapError> {
        let s1cdmax = self.stes[ste_i].as_ref().unwrap().s1cdmax;
        if ssid > s1cdmax {
            return Err(MapError::StreamAbort);
        }
        if let Some(i) = self.stes[ste_i].as_ref().and_then(|e| {
            e.cds
                .iter()
                .position(|c| c.as_ref().is_some_and(|d| d.ssid == ssid))
        }) {
            if let Some(cd) = self.stes[ste_i].as_mut().unwrap().cds[i].as_mut() {
                cd.valid = true;
            }
            return Ok(i);
        }
        let slot = self.stes[ste_i]
            .as_ref()
            .unwrap()
            .cds
            .iter()
            .position(|c| c.is_none())
            .ok_or(MapError::TableFull)?;
        self.stes[ste_i].as_mut().unwrap().cds[slot] = Some(ContextDesc {
            ssid,
            valid: true,
            asid: ssid as u16,
            mm: 0,
            s1: [None; MAX_PTES],
        });
        Ok(slot)
    }

    fn require_bound(&self, sid: StreamId) -> Result<(), MapError> {
        Self::require_ssid_range(sid)?;
        if self.is_bound(sid) {
            Ok(())
        } else {
            Err(MapError::StreamAbort)
        }
    }

    fn page_align_up(len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let mask = PAGE_4K - 1;
        len.checked_add(mask).map(|x| x & !mask)
    }

    fn ranges_overlap(a: u64, a_len: u64, b: u64, b_len: u64) -> bool {
        let a_end = a.saturating_add(a_len);
        let b_end = b.saturating_add(b_len);
        a < b_end && b < a_end
    }

    fn pte_hit(table: &[Option<SoftPte>], va: u64) -> Option<SoftPte> {
        table
            .iter()
            .flatten()
            .copied()
            .find(|p| va >= p.va && va < p.va + p.len)
    }

    fn guest_overlap_error(
        &self,
        pa: PhysAddr,
        len: u64,
        stream_id: u32,
        tenant: TenantId,
    ) -> Option<MapError> {
        self.regions.iter().flatten().find_map(|r| {
            if r.stream_id != stream_id {
                return None;
            }
            if !Self::ranges_overlap(pa.0, len, r.guest_pa.0, r.len) {
                return None;
            }
            if r.tenant != tenant {
                Some(MapError::CrossTenant)
            } else {
                Some(MapError::Overlap)
            }
        })
    }

    fn va_overlap_error(
        &self,
        va: PhysAddr,
        len: u64,
        stream_id: u32,
        tenant: TenantId,
    ) -> Option<MapError> {
        self.regions.iter().flatten().find_map(|r| {
            if r.stream_id != stream_id {
                return None;
            }
            if !Self::ranges_overlap(va.0, len, r.iova.0, r.len) {
                return None;
            }
            if r.tenant != tenant {
                Some(MapError::CrossTenant)
            } else {
                Some(MapError::Overlap)
            }
        })
    }

    fn alloc_in_window(
        used: impl Iterator<Item = (u64, u64)>,
        base: u64,
        window: u64,
        guest_pa: PhysAddr,
        len: u64,
    ) -> Result<u64, MapError> {
        let span = Self::page_align_up(len).ok_or(MapError::BadRange)?;
        let mut next = base;
        for (va, rlen) in used {
            let rspan = Self::page_align_up(rlen).ok_or(MapError::BadRange)?;
            let end = va.checked_add(rspan).ok_or(MapError::BadRange)?;
            if end > next {
                next = end;
            }
        }
        if next == guest_pa.0 {
            next = next.checked_add(span).ok_or(MapError::BadRange)?;
        }
        let end = next.checked_add(span).ok_or(MapError::BadRange)?;
        if end.saturating_sub(base) > window {
            return Err(MapError::TableFull);
        }
        Ok(next)
    }

    fn alloc_iova(
        &self,
        sid: StreamId,
        guest_pa: PhysAddr,
        len: u64,
    ) -> Result<PhysAddr, MapError> {
        let ste_i = self.ste_index(sid).ok_or(MapError::StreamAbort)?;
        let cd_i = self.cd_slot_of(sid).ok_or(MapError::StreamAbort)?;
        let base = Self::window_base(ste_i, cd_i);
        let window = 1u64 << SOFT_SMMU_CD_SHIFT;
        let used = self.regions.iter().flatten().filter_map(|r| {
            if r.stream_id == sid.raw() {
                Some((r.iova.0, r.len))
            } else {
                None
            }
        });
        Ok(PhysAddr(Self::alloc_in_window(
            used, base, window, guest_pa, len,
        )?))
    }

    fn alloc_ipa(&self, sid: StreamId, guest_pa: PhysAddr, len: u64) -> Result<u64, MapError> {
        let ste = self.ste(sid).ok_or(MapError::StreamAbort)?;
        if !ste.distinct_ipa {
            return Ok(guest_pa.0);
        }
        let ste_i = self.ste_index(sid).ok_or(MapError::StreamAbort)?;
        let cd_i = self.cd_slot_of(sid).ok_or(MapError::StreamAbort)?;
        let base = Self::ipa_window_base(ste_i, cd_i);
        let window = 1u64 << SOFT_SMMU_CD_SHIFT;
        let cd = ste.cds[cd_i].as_ref().ok_or(MapError::StreamAbort)?;
        let used = cd.s1.iter().flatten().map(|p| (p.out, p.len));
        Self::alloc_in_window(used, base, window, guest_pa, len)
    }

    fn install_s1(
        &mut self,
        sid: StreamId,
        iova: u64,
        ipa: u64,
        len: u64,
        writable: bool,
    ) -> Result<(), MapError> {
        let ste_i = self.ste_index(sid).ok_or(MapError::StreamAbort)?;
        let cd_i = self.cd_slot_of(sid).ok_or(MapError::StreamAbort)?;
        let s1 = &mut self.stes[ste_i].as_mut().unwrap().cds[cd_i]
            .as_mut()
            .unwrap()
            .s1;
        if s1
            .iter()
            .flatten()
            .any(|p| Self::ranges_overlap(iova, len, p.va, p.len))
        {
            return Err(MapError::Overlap);
        }
        let slot = s1
            .iter()
            .position(|p| p.is_none())
            .ok_or(MapError::TableFull)?;
        s1[slot] = Some(SoftPte {
            va: iova,
            out: ipa,
            len,
            writable,
        });
        Ok(())
    }

    fn install_s2(
        &mut self,
        sid: StreamId,
        ipa: u64,
        pa: u64,
        len: u64,
        writable: bool,
    ) -> Result<(), MapError> {
        let ste_i = self.ste_index(sid).ok_or(MapError::StreamAbort)?;
        let s2 = &mut self.stes[ste_i].as_mut().unwrap().s2;
        if let Some(p) = s2
            .iter()
            .flatten()
            .find(|p| Self::ranges_overlap(ipa, len, p.va, p.len))
        {
            let off = ipa.saturating_sub(p.va);
            if p.out.saturating_add(off) == pa {
                return Ok(());
            }
            return Err(MapError::Overlap);
        }
        let slot = s2
            .iter()
            .position(|p| p.is_none())
            .ok_or(MapError::TableFull)?;
        s2[slot] = Some(SoftPte {
            va: ipa,
            out: pa,
            len,
            writable,
        });
        Ok(())
    }

    fn remove_s1(&mut self, sid: StreamId, iova: u64) -> Option<SoftPte> {
        let ste_i = self.ste_index(sid)?;
        let cd_i = self.cd_slot_of(sid)?;
        let s1 = &mut self.stes[ste_i].as_mut().unwrap().cds[cd_i]
            .as_mut()
            .unwrap()
            .s1;
        let pos = s1.iter().position(|p| {
            p.as_ref()
                .is_some_and(|x| iova >= x.va && iova < x.va + x.len)
        })?;
        s1[pos].take()
    }

    fn s1_still_uses_ipa(&self, ste_i: usize, ipa: u64, len: u64) -> bool {
        let Some(ste) = self.stes[ste_i].as_ref() else {
            return false;
        };
        ste.cds.iter().flatten().any(|cd| {
            cd.s1
                .iter()
                .flatten()
                .any(|p| Self::ranges_overlap(ipa, len, p.out, p.len))
        })
    }

    fn remove_s2_if_unused(&mut self, ste_i: usize, ipa: u64, len: u64) {
        if self.s1_still_uses_ipa(ste_i, ipa, len) {
            return;
        }
        if let Some(ste) = self.stes[ste_i].as_mut() {
            for p in ste.s2.iter_mut() {
                if p.as_ref()
                    .is_some_and(|x| Self::ranges_overlap(ipa, len, x.va, x.len))
                {
                    *p = None;
                }
            }
        }
    }

    fn gc_s2(&mut self, ste_i: usize) {
        let Some(ste) = self.stes[ste_i].as_ref() else {
            return;
        };
        let keep: [Option<SoftPte>; MAX_PTES] = ste.s2;
        for (i, p) in keep.iter().enumerate() {
            if let Some(pte) = p {
                if !self.s1_still_uses_ipa(ste_i, pte.va, pte.len) {
                    if let Some(ste) = self.stes[ste_i].as_mut() {
                        ste.s2[i] = None;
                    }
                }
            }
        }
    }

    fn s1_hit_any(&self, iova: u64) -> bool {
        self.stes.iter().flatten().any(|ste| {
            ste.cds
                .iter()
                .flatten()
                .any(|cd| Self::pte_hit(&cd.s1, iova).is_some())
        })
    }

    fn drop_atc(&mut self, pred: impl Fn(&AtsLine) -> bool) {
        for l in self.atc.iter_mut() {
            if l.as_ref().is_some_and(&pred) {
                *l = None;
            }
        }
    }

    fn invalidate_ste_key(&mut self, key: u32) {
        self.drop_atc(|l| StreamId(l.sid).stream_key() == key);
    }

    fn invalidate_ats_range(&mut self, sid: StreamId, iova: PhysAddr, len: u64) {
        let end = iova.0.saturating_add(len.max(1));
        self.drop_atc(|l| {
            l.sid == sid.raw()
                && Self::ranges_overlap(iova.0, end.saturating_sub(iova.0), l.iova, l.len)
        });
    }

    fn atc_lookup(&self, sid: u32, iova: u64) -> Option<PhysAddr> {
        self.atc_extent(sid, iova).map(|(pa, _)| pa)
    }

    fn atc_extent(&self, sid: u32, iova: u64) -> Option<(PhysAddr, u64)> {
        self.atc.iter().flatten().find_map(|l| {
            if l.sid != sid {
                return None;
            }
            let off = iova.checked_sub(l.iova)?;
            if off >= l.len {
                return None;
            }
            Some((PhysAddr(l.pa.checked_add(off)?), l.len - off))
        })
    }

    fn atc_insert(&mut self, sid: u32, iova: u64, pa: u64, len: u64) {
        if len == 0 {
            return;
        }
        if self.atc_lookup(sid, iova).is_some() {
            return;
        }
        // Free line if any; otherwise evict line 0.
        let slot = self.atc.iter().position(|l| l.is_none()).unwrap_or(0);
        self.atc[slot] = Some(AtsLine { sid, iova, pa, len });
    }

    fn offset_in(region: &MappedRegion, addr: PhysAddr, use_iova: bool) -> Option<u64> {
        let start = if use_iova {
            region.iova.0
        } else {
            region.guest_pa.0
        };
        if addr.0 >= start && addr.0 < start + region.len {
            Some(addr.0 - start)
        } else {
            None
        }
    }

    /// Translate guest PA → IOVA on [`DEFAULT_STREAM`].
    pub fn translate(&self, guest_pa: PhysAddr) -> Option<PhysAddr> {
        self.translate_stream(DEFAULT_STREAM, guest_pa)
    }

    /// Translate guest PA → IOVA on `stream_id`. `None` if unbound, unmapped,
    /// or pinned only on another SID.
    pub fn translate_stream(&self, stream_id: u32, guest_pa: PhysAddr) -> Option<PhysAddr> {
        self.translate_result(stream_id, guest_pa, None).ok()
    }

    /// Translate with explicit errors (abort / unmapped / wrong stream / tenant).
    /// Reverse lookup of the pin ledger — not a hardware SMMU operation.
    pub fn translate_result(
        &self,
        stream_id: u32,
        guest_pa: PhysAddr,
        tenant: Option<TenantId>,
    ) -> Result<PhysAddr, MapError> {
        let sid = StreamId(stream_id);
        self.require_bound(sid)?;
        if let Some(r) = self.region_at_stream(stream_id, guest_pa) {
            if let Some(t) = tenant {
                if r.tenant != t {
                    return Err(MapError::CrossTenant);
                }
            }
            let off = guest_pa.0 - r.guest_pa.0;
            return Ok(PhysAddr(r.iova.0 + off));
        }
        if self.region_at_any_guest(guest_pa).is_some() {
            return Err(MapError::WrongStream);
        }
        Err(MapError::NotMapped)
    }

    /// IOVA → guest PA on any bound stream (windows are disjoint).
    pub fn resolve(&self, iova: PhysAddr) -> Option<PhysAddr> {
        self.region_at_iova(iova)
            .and_then(|r| self.walk(StreamId(r.stream_id), iova).ok().map(|w| w.pa))
    }

    /// IOVA → guest PA on `stream_id`.
    pub fn resolve_stream(&self, stream_id: u32, iova: PhysAddr) -> Option<PhysAddr> {
        self.resolve_result(stream_id, iova, None).ok()
    }

    /// Resolve a fully pinned, nonempty IOVA extent to consecutive guest PAs.
    /// Unlike `covers_iova`, this also checks physical continuity across every
    /// S1/S2 leaf boundary. It walks current tables without using the ATC.
    pub fn resolve_range(
        &self,
        stream_id: u32,
        iova: PhysAddr,
        len: u64,
        tenant: Option<TenantId>,
    ) -> Result<PhysAddr, MapError> {
        if len == 0 {
            return Err(MapError::BadRange);
        }
        let end = iova.0.checked_add(len).ok_or(MapError::BadRange)?;
        let base = self.resolve_result(stream_id, iova, tenant)?;
        base.0.checked_add(len).ok_or(MapError::BadRange)?;
        if !self.covers_iova(stream_id, iova, len) {
            return Err(MapError::NotMapped);
        }
        let mut cursor = iova.0;
        while cursor < end {
            let w = self.walk(StreamId(stream_id), PhysAddr(cursor))?;
            if w.len == 0 || w.pa.0 != base.0 + (cursor - iova.0) {
                return Err(MapError::BadRange);
            }
            cursor += w.len.min(end - cursor);
        }
        Ok(base)
    }

    /// IOVA → guest PA via the STE → CD → S1 → S2 walk.
    pub fn resolve_result(
        &self,
        stream_id: u32,
        iova: PhysAddr,
        tenant: Option<TenantId>,
    ) -> Result<PhysAddr, MapError> {
        let sid = StreamId(stream_id);
        self.require_bound(sid)?;
        if let Some(t) = tenant {
            if self.ste(sid).is_some_and(|s| s.tenant != t) {
                return Err(MapError::CrossTenant);
            }
        }
        match self.walk(sid, iova) {
            Ok(w) => Ok(w.pa),
            Err(MapError::NotMapped) => {
                if self.s1_hit_any(iova.0) {
                    Err(MapError::WrongStream)
                } else {
                    Err(MapError::NotMapped)
                }
            }
            Err(e) => Err(e),
        }
    }

    pub fn covers(&self, pa: PhysAddr, len: u64) -> bool {
        self.covers_stream(DEFAULT_STREAM, pa, len)
    }

    pub fn covers_stream(&self, stream_id: u32, pa: PhysAddr, len: u64) -> bool {
        if !self.is_bound(StreamId(stream_id)) {
            return false;
        }
        self.covers_in(stream_id, pa, len, false)
    }

    /// True if every byte of `[iova, iova+len)` is pinned on `stream_id`.
    pub fn covers_iova(&self, stream_id: u32, iova: PhysAddr, len: u64) -> bool {
        if !self.is_bound(StreamId(stream_id)) {
            return false;
        }
        self.covers_in(stream_id, iova, len, true)
    }

    /// Guest-PA or IOVA coverage on any **bound** stream (device DMA after rewrite).
    pub fn covers_iova_any(&self, iova: PhysAddr, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let end = match iova.0.checked_add(len) {
            Some(e) => e,
            None => return false,
        };
        let mut cursor = iova.0;
        while cursor < end {
            let Some(r) = self.region_at_iova(PhysAddr(cursor)) else {
                return false;
            };
            if self.walk(StreamId(r.stream_id), PhysAddr(cursor)).is_err() {
                return false;
            }
            let re = r.iova.0 + r.len;
            if re <= cursor {
                return false;
            }
            cursor = re;
        }
        true
    }

    fn covers_in(&self, stream_id: u32, addr: PhysAddr, len: u64, use_iova: bool) -> bool {
        if len == 0 {
            return false;
        }
        let end = match addr.0.checked_add(len) {
            Some(e) => e,
            None => return false,
        };
        let mut cursor = addr.0;
        while cursor < end {
            let hit = self.regions.iter().flatten().find(|r| {
                if r.stream_id != stream_id {
                    return false;
                }
                Self::offset_in(r, PhysAddr(cursor), use_iova).is_some()
            });
            let Some(r) = hit else {
                return false;
            };
            if use_iova && self.walk(StreamId(stream_id), PhysAddr(cursor)).is_err() {
                return false;
            }
            let re = if use_iova {
                r.iova.0 + r.len
            } else {
                r.guest_pa.0 + r.len
            };
            if re <= cursor {
                return false;
            }
            cursor = re;
        }
        true
    }

    pub fn region_at(&self, pa: PhysAddr) -> Option<&MappedRegion> {
        self.region_at_stream(DEFAULT_STREAM, pa)
    }

    pub fn region_at_stream(&self, stream_id: u32, pa: PhysAddr) -> Option<&MappedRegion> {
        self.regions
            .iter()
            .flatten()
            .find(|r| r.stream_id == stream_id && Self::offset_in(r, pa, false).is_some())
    }

    pub fn region_at_any_guest(&self, pa: PhysAddr) -> Option<&MappedRegion> {
        self.regions
            .iter()
            .flatten()
            .find(|r| Self::offset_in(r, pa, false).is_some())
    }

    pub fn region_at_iova(&self, iova: PhysAddr) -> Option<&MappedRegion> {
        self.regions
            .iter()
            .flatten()
            .find(|r| Self::offset_in(r, iova, true).is_some())
    }

    /// Unmap by IOVA start (or any byte in the window) authorized by a
    /// Memory+MAP cap. Stream is implied by the disjoint IOVA windows.
    ///
    /// Tenant-checked (issue #161): a pin owned by another tenant is
    /// [`MapError::CrossTenant`] and the mapping is left untouched.
    pub fn unmap(&mut self, cap: &Capability, iova: PhysAddr) -> Result<MappedRegion, MapError> {
        self.unmap_for(cap, iova)
    }

    /// Unmap an IOVA only if it belongs to `stream_id` **and** to the
    /// tenant of `cap` (Memory+MAP).
    ///
    /// Select the pin on the requested stream first: SVA streams may share
    /// virtual addresses. Tenant is then checked first: another tenant's pin is
    /// [`MapError::CrossTenant`] whatever `stream_id` says (so a caller
    /// that knows A's raw SID + IOVA still cannot drop A's pin). For the
    /// owning tenant a wrong `stream_id` is [`MapError::WrongStream`].
    /// Refusals leave the mapping untouched (issue #161).
    pub fn unmap_stream(
        &mut self,
        cap: &Capability,
        stream_id: u32,
        iova: PhysAddr,
    ) -> Result<MappedRegion, MapError> {
        Self::check_cap(cap)?;
        let pos = self
            .pin_pos_for_stream_unmap(stream_id, iova)
            .ok_or(MapError::NotMapped)?;
        let r = self.regions[pos].as_ref().unwrap();
        if r.tenant != cap.tenant {
            return Err(MapError::CrossTenant);
        }
        if r.stream_id != stream_id {
            return Err(MapError::WrongStream);
        }
        let region = self.regions[pos].take().unwrap();
        self.drop_pin_tables(&region);
        Ok(region)
    }

    /// Unmap authorized by a Memory+MAP cap. Wrong tenant is `CrossTenant`.
    pub fn unmap_for(
        &mut self,
        cap: &Capability,
        iova: PhysAddr,
    ) -> Result<MappedRegion, MapError> {
        Self::check_cap(cap)?;
        let pos = self.pin_pos_at_iova(iova).ok_or(MapError::NotMapped)?;
        if self.regions[pos].as_ref().unwrap().tenant != cap.tenant {
            return Err(MapError::CrossTenant);
        }
        let region = self.regions[pos].take().unwrap();
        self.drop_pin_tables(&region);
        Ok(region)
    }

    fn pin_pos_at_iova(&self, iova: PhysAddr) -> Option<usize> {
        self.regions.iter().position(|r| {
            r.as_ref()
                .is_some_and(|x| Self::offset_in(x, iova, true).is_some())
        })
    }

    fn pin_pos_for_stream_unmap(&self, stream_id: u32, iova: PhysAddr) -> Option<usize> {
        // Keep existing CrossTenant/WrongStream diagnostics when only a pin
        // on another stream covers this address; callers still check authority.
        self.regions.iter().position(|r| {
            r.as_ref().is_some_and(|x| {
                x.stream_id == stream_id && Self::offset_in(x, iova, true).is_some()
            })
        }).or_else(|| self.pin_pos_at_iova(iova))
    }

    fn drop_pin_tables(&mut self, region: &MappedRegion) {
        let sid = StreamId(region.stream_id);
        let sva = self.mm_of(sid).is_some();
        self.drop_pin_tables_keep_atc(region);
        if sva {
            let _ = self.invalidate(InvCmd::CfgCd { sid });
        } else {
            self.invalidate_ats_range(sid, region.iova, region.len);
        }
    }

    fn drop_pin_tables_keep_atc(&mut self, region: &MappedRegion) {
        let sid = StreamId(region.stream_id);
        let pte = self.remove_s1(sid, region.iova.0);
        if let Some(ste_i) = self.ste_index(sid) {
            let (ipa, ilen) = pte
                .map(|p| (p.out, p.len))
                .unwrap_or((region.guest_pa.0, region.len));
            self.remove_s2_if_unused(ste_i, ipa, ilen);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = MappedRegion> + '_ {
        self.regions.iter().flatten().copied()
    }

    /// Observational snapshot of software STE / CD / S1 / S2 / ATC.
    /// Tables are copied; this is not a hardware probe and not a redo of the walk.
    pub fn dump(&self) -> SoftSmmuDump {
        let mut stes = [None; MAX_STES];
        for (i, ste) in self.stes.iter().enumerate() {
            let Some(s) = ste.as_ref() else {
                continue;
            };
            let mut cds = [None; MAX_CDS];
            for (j, cd) in s.cds.iter().enumerate() {
                let Some(c) = cd.as_ref() else {
                    continue;
                };
                cds[j] = Some(CdTableDump {
                    ssid: c.ssid,
                    valid: c.valid,
                    asid: c.asid,
                    s1: c.s1,
                });
            }
            stes[i] = Some(SteTableDump {
                key: s.key,
                state: s.state,
                tenant: s.tenant,
                config: s.config,
                s1cdmax: s.s1cdmax,
                distinct_ipa: s.distinct_ipa,
                s2_vmid: s.s2_vmid,
                cds,
                s2: s.s2,
            });
        }
        let mut atc = [None; MAX_ATC];
        for (i, line) in self.atc.iter().enumerate() {
            let Some(l) = line.as_ref() else {
                continue;
            };
            atc[i] = Some(AtcDumpLine {
                sid: l.sid,
                iova: l.iova,
                pa: l.pa,
                len: l.len,
            });
        }
        SoftSmmuDump {
            stes,
            regions: self.regions,
            atc,
            atc_hits: self.atc_hits,
            atc_misses: self.atc_misses,
        }
    }
}

impl Default for IommuMap {
    fn default() -> Self {
        Self::new()
    }
}

/// Host red-team report for Soft-SMMU nested Stage-2 drop refuse.
///
/// Sell line `[redteam] attack=stage2-fault` — existing [`IommuMap::unbind_stage2`]
/// / nested walk path only. After `bind_nested` + pin, dropping S2 yields
/// [`MapError::Stage2Fault`] while the SID stays Bound (S1 remains).
/// **Not** PASID stale / SubmitSid / StreamAbort / set-sid-unbound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage2FaultReport {
    /// Nested bind + pin + walk admits with distinct IPA.
    pub nested_ok: bool,
    /// `unbind_stage2` then walk → `MapError::Stage2Fault`.
    pub stage2_fault: bool,
    /// SID remains Bound after S2 drop (S1 still present).
    pub still_bound: bool,
}

impl Stage2FaultReport {
    pub fn all_ok(&self) -> bool {
        self.nested_ok && self.stage2_fault && self.still_bound
    }
}

/// Soft-SMMU `unbind_stage2` then nested walk → [`MapError::Stage2Fault`].
/// Nested Stage-1/2 honesty — not PASID / SubmitSid / StreamAbort / Soft-CP.
pub fn run_stage2_fault_demo() -> Stage2FaultReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(3), 1);

    let bound = iommu.bind_nested(&cap, sid) == Ok(StreamState::Bound);
    let pin = iommu.map(
        &cap,
        MapRequest::pin_accel(PhysAddr(0x5000), 0x1000, sid),
    );
    let nested_ok = match &pin {
        Ok(r) if bound => {
            let w = iommu.walk(sid, r.iova);
            match w {
                Ok(wr) => {
                    wr.config == SteConfig::Nested
                        && wr.pa.0 == 0x5000
                        && wr.ipa.0 >= SOFT_SMMU_IPA_BASE
                        && wr.ipa.0 != r.iova.0
                }
                Err(_) => false,
            }
        }
        _ => false,
    };

    let stage2_fault = match &pin {
        Ok(r) => {
            iommu.unbind_stage2(sid).is_ok()
                && iommu.walk(sid, r.iova) == Err(MapError::Stage2Fault)
                && iommu.resolve_result(sid.raw(), r.iova, None) == Err(MapError::Stage2Fault)
        }
        Err(_) => false,
    };
    let still_bound = iommu.is_bound(sid);

    Stage2FaultReport {
        nested_ok,
        stage2_fault,
        still_bound,
    }
}


/// Host red-team report for Soft-SMMU table-full refuse.
///
/// Sell line `[redteam] attack=smmu-table-full` — existing
/// [`IommuMap::map`] / [`IommuMap::bind_stream`] paths only. Filling past
/// [`MAX_MAPS`] regions or [`MAX_STES`] STE slots → [`MapError::TableFull`].
/// A valid smaller fill admits. **Not** Overlap / BadRange / CrossTenant /
/// SidBudget; Soft SMMU is software; not BAR0 / CXL silicon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuTableFullReport {
    /// Fewer than [`MAX_MAPS`] pins admit.
    pub maps_under_ok: bool,
    /// Pin past [`MAX_MAPS`] → `MapError::TableFull`.
    pub maps_full: bool,
    /// Fewer than [`MAX_STES`] binds admit (across tenant SID budgets).
    pub stes_under_ok: bool,
    /// Bind past [`MAX_STES`] → `MapError::TableFull`.
    pub stes_full: bool,
}

impl SmmuTableFullReport {
    pub fn all_ok(&self) -> bool {
        self.maps_under_ok && self.maps_full && self.stes_under_ok && self.stes_full
    }
}

/// Soft-SMMU `map` / `bind_stream` past table capacity → [`MapError::TableFull`].
/// Table-slot honesty — not Overlap / BadRange / CrossTenant / SidBudget.
pub fn run_smmu_table_full_demo() -> SmmuTableFullReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let mut maps_under_ok = true;
    for i in 0..MAX_MAPS {
        let pa = PhysAddr(0x1000 + (i as u64) * 0x2000);
        if iommu.map(&cap, MapRequest::pin(pa, 0x1000)).is_err() {
            maps_under_ok = false;
            break;
        }
    }
    let overflow_pa = PhysAddr(0x1000 + (MAX_MAPS as u64) * 0x2000);
    let maps_full =
        iommu.map(&cap, MapRequest::pin(overflow_pa, 0x1000)) == Err(MapError::TableFull);

    let mut iommu2 = IommuMap::new();
    let mut stes_under_ok = true;
    for i in 0..MAX_STES {
        let tenant = TenantId((i / SID_BUDGET_PER_TENANT) as u32 + 1);
        let c = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, tenant)
            .with_generation(1);
        let sid = StreamId::accel(ChipletId(0), TileId(i as u16), 0);
        if iommu2.bind_stream(&c, sid).is_err() {
            stes_under_ok = false;
            break;
        }
    }
    let cap3 = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(3))
        .with_generation(1);
    let stes_full = iommu2.bind_stream(
        &cap3,
        StreamId::accel(ChipletId(0), TileId(MAX_STES as u16), 0),
    ) == Err(MapError::TableFull);

    SmmuTableFullReport {
        maps_under_ok,
        maps_full,
        stes_under_ok,
        stes_full,
    }
}

/// Host red-team report for Soft-SMMU SSID-over-S1CDMax StreamAbort refuse.
///
/// Sell line `[redteam] attack=smmu-ssid-abort` — existing
/// [`IommuMap::bind_stream`] / [`IommuMap::map`] / [`IommuMap::walk`] paths
/// only. SSID ≥ [`MAX_CDS`] / above `S1CDMax` → [`MapError::StreamAbort`].
/// In-range SSID bind admits. **Not** `smmu-stream-abort` (unbound walk)
/// rehash; **not** TableFull; Soft SMMU is software.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuSsidAbortReport {
    /// In-range SSID bind admits.
    pub in_range_ok: bool,
    /// SSID ≥ MAX_CDS bind_stream → `MapError::StreamAbort`.
    pub bind_abort: bool,
    /// SSID ≥ MAX_CDS map → `MapError::StreamAbort`.
    pub map_abort: bool,
    /// SSID ≥ MAX_CDS walk → `MapError::StreamAbort`.
    pub walk_abort: bool,
}

impl SmmuSsidAbortReport {
    pub fn all_ok(&self) -> bool {
        self.in_range_ok && self.bind_abort && self.map_abort && self.walk_abort
    }
}

/// Soft-SMMU SSID ≥ MAX_CDS / above S1CDMax → [`MapError::StreamAbort`].
/// SSID-range honesty — not unbound-walk StreamAbort / TableFull.
pub fn run_smmu_ssid_abort_demo() -> SmmuSsidAbortReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let good = StreamId::accel(ChipletId(0), TileId(0), 0);
    let in_range_ok = iommu.bind_stream(&cap, good).is_ok();

    let bad = StreamId::accel(ChipletId(0), TileId(0), MAX_CDS as u8);
    let bind_abort = iommu.bind_stream(&cap, bad) == Err(MapError::StreamAbort);
    let map_abort = iommu.map(
        &cap,
        MapRequest::pin_accel(PhysAddr(0x1000), 0x1000, bad),
    ) == Err(MapError::StreamAbort);
    let walk_abort =
        iommu.walk(bad, PhysAddr(SOFT_SMMU_IOVA_BASE)) == Err(MapError::StreamAbort);

    SmmuSsidAbortReport {
        in_range_ok,
        bind_abort,
        map_abort,
        walk_abort,
    }
}


/// Host red-team report for Soft-SMMU per-CD IOVA window-full refuse.
///
/// Sell line `[redteam] attack=smmu-window-full` — existing
/// [`IommuMap::map`] → `alloc_in_window` path only. A pin whose page-aligned
/// span exceeds the per-CD IOVA window (`1 << SOFT_SMMU_CD_SHIFT` = 4 MiB) →
/// [`MapError::TableFull`]. Small pin admits. **Not** `smmu-table-full`
/// (MAX_MAPS/MAX_STES slot count) rehash; Soft SMMU software only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuWindowFullReport {
    /// Small pin (well under the 4 MiB CD window) admits.
    pub small_ok: bool,
    /// Pin with page-aligned span past the CD window → `MapError::TableFull`.
    pub window_full: bool,
}

impl SmmuWindowFullReport {
    pub fn all_ok(&self) -> bool {
        self.small_ok && self.window_full
    }
}

/// Soft-SMMU `alloc_in_window` past per-CD IOVA window → [`MapError::TableFull`].
/// Window-span honesty — not MAX_MAPS/MAX_STES slot-count TableFull.
pub fn run_smmu_window_full_demo() -> SmmuWindowFullReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(1), 0);
    iommu.bind_stream(&cap, sid).unwrap();

    let small_ok = iommu
        .map(&cap, MapRequest::pin_accel(PhysAddr(0x1000), 0x1000, sid))
        .is_ok();

    // Fresh map so the oversize pin is alone in the CD window.
    let mut iommu2 = IommuMap::new();
    let sid2 = StreamId::accel(ChipletId(0), TileId(2), 0);
    iommu2.bind_stream(&cap, sid2).unwrap();
    // 0x400001 page-aligns past 1<<SOFT_SMMU_CD_SHIFT (4 MiB).
    let window_full = iommu2.map(
        &cap,
        MapRequest::pin_accel(PhysAddr(0x2000), 0x400001, sid2),
    ) == Err(MapError::TableFull);

    SmmuWindowFullReport {
        small_ok,
        window_full,
    }
}



/// Host red-team report for Soft-SMMU same-SID guest-PA overlap refuse.
///
/// Sell line `[redteam] attack=smmu-overlap` — existing [`IommuMap::map`] path
/// only. Second pin overlapping guest PA on the **same** SID →
/// [`MapError::Overlap`]. Non-overlapping pin admits; peer SID may share PA.
/// **Not** CrossTenant / WrongStream / Stage2Fault / SubmitSid / SidBudget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuOverlapReport {
    /// First in-range pin on SID admits.
    pub first_ok: bool,
    /// Overlapping guest-PA pin on same SID → `MapError::Overlap`.
    pub overlap: bool,
    /// Non-overlapping pin on same SID still admits (sibling contrast).
    pub disjoint_ok: bool,
}

impl SmmuOverlapReport {
    pub fn all_ok(&self) -> bool {
        self.first_ok && self.overlap && self.disjoint_ok
    }
}

/// Soft-SMMU `map` same-SID overlapping guest PA → [`MapError::Overlap`].
/// Per-STE overlap honesty — not CrossTenant / WrongStream / Stage2Fault.
pub fn run_smmu_overlap_demo() -> SmmuOverlapReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::TenantId;

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);

    let first = iommu.map(&cap, MapRequest::pin(PhysAddr(0x1000), 0x1000));
    let first_ok = first.is_ok();
    let overlap = iommu.map(&cap, MapRequest::pin(PhysAddr(0x1800), 0x1000))
        == Err(MapError::Overlap);
    let disjoint_ok = iommu
        .map(&cap, MapRequest::pin(PhysAddr(0x3000), 0x1000))
        .is_ok();

    SmmuOverlapReport {
        first_ok,
        overlap,
        disjoint_ok,
    }
}


/// Host red-team report for Soft-SMMU Bound walk with no S1 PTE.
///
/// Sell line `[redteam] attack=smmu-not-mapped` — existing [`IommuMap::walk`] /
/// [`IommuMap::resolve_result`] path only. Bound SID, IOVA with no S1 PTE →
/// [`MapError::NotMapped`]. Mapped IOVA admits. **Not** WrongStream /
/// Stage2Fault / StreamAbort / SubmitSid / Overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuNotMappedReport {
    /// Bound + pin + walk of mapped IOVA admits.
    pub mapped_ok: bool,
    /// Walk of a hole on the same Bound SID → `MapError::NotMapped`.
    pub not_mapped: bool,
    /// `resolve_result` on the hole also → NotMapped (submit-path sibling).
    pub resolve_not_mapped: bool,
}

impl SmmuNotMappedReport {
    pub fn all_ok(&self) -> bool {
        self.mapped_ok && self.not_mapped && self.resolve_not_mapped
    }
}

/// Soft-SMMU Bound walk / resolve with no S1 PTE → [`MapError::NotMapped`].
/// Hole-on-bound-SID honesty — not WrongStream / Stage2Fault / StreamAbort.
pub fn run_smmu_not_mapped_demo() -> SmmuNotMappedReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(2), 1);
    iommu.bind_stream(&cap, sid).unwrap();
    let pin = iommu
        .map(&cap, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid))
        .unwrap();

    let mapped_ok = iommu.walk(sid, pin.iova).is_ok()
        && iommu.resolve_result(sid.raw(), pin.iova, None).is_ok();
    let hole = PhysAddr(pin.iova.0.wrapping_add(0x8000));
    let not_mapped = iommu.walk(sid, hole) == Err(MapError::NotMapped);
    let resolve_not_mapped =
        iommu.resolve_result(sid.raw(), hole, None) == Err(MapError::NotMapped);

    SmmuNotMappedReport {
        mapped_ok,
        not_mapped,
        resolve_not_mapped,
    }
}


/// Host red-team report for Soft-SMMU submit-path WrongStream refuse.
///
/// Sell line `[redteam] attack=smmu-wrong-stream` — existing
/// [`IommuMap::resolve_submit`] path only. Armed `submit_sid` ≠ packet
/// StreamId → [`MapError::WrongStream`]. Matching armed SID admits.
/// **Not** SubmitSid (no latch), **not** Stage2Fault / NotMapped / Overlap /
/// CrossTenant / set-sid-unbound StreamAbort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuWrongStreamReport {
    /// After `set_sid(A)`, `resolve_submit(A, …)` admits.
    pub armed_ok: bool,
    /// Armed A, packet B → `MapError::WrongStream`.
    pub wrong_stream: bool,
    /// Contrast: no `set_sid` yet → `MapError::SubmitSid` (sibling needle).
    pub contrast_submit_sid: bool,
}

impl SmmuWrongStreamReport {
    pub fn all_ok(&self) -> bool {
        self.armed_ok && self.wrong_stream && self.contrast_submit_sid
    }
}

/// Soft-SMMU `resolve_submit` armed SID ≠ packet → [`MapError::WrongStream`].
/// SID-at-submit mismatch — not SubmitSid / Stage2Fault / NotMapped / Soft-CP.
pub fn run_smmu_wrong_stream_demo() -> SmmuWrongStreamReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap_a = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let cap_b = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 2, TenantId(2))
        .with_generation(1);
    let sid_a = StreamId::accel(ChipletId(0), TileId(1), 1);
    let sid_b = StreamId::accel(ChipletId(0), TileId(2), 1);

    iommu.bind_stream(&cap_a, sid_a).unwrap();
    let pin_a = iommu
        .map(
            &cap_a,
            MapRequest::pin_accel(PhysAddr(0x0100_0000), 0x1000, sid_a),
        )
        .unwrap();
    iommu.bind_stream(&cap_b, sid_b).unwrap();
    let pin_b = iommu
        .map(
            &cap_b,
            MapRequest::pin_accel(PhysAddr(0x0180_0000), 0x1000, sid_b),
        )
        .unwrap();

    let contrast_submit_sid =
        iommu.resolve_submit(sid_a.raw(), pin_a.iova, None) == Err(MapError::SubmitSid);

    iommu.set_sid(&cap_a, sid_a).unwrap();
    let armed_ok =
        iommu.resolve_submit(sid_a.raw(), pin_a.iova, None) == Ok(PhysAddr(0x0100_0000));
    let wrong_stream =
        iommu.resolve_submit(sid_b.raw(), pin_b.iova, None) == Err(MapError::WrongStream);

    SmmuWrongStreamReport {
        armed_ok,
        wrong_stream,
        contrast_submit_sid,
    }
}


/// Host red-team report for Soft-SMMU foreign-tenant bind refuse.
///
/// Sell line `[redteam] attack=smmu-cross-tenant` — existing
/// [`IommuMap::bind_stream`] path only. Tenant A binds + pins; Tenant B
/// `bind_stream` on the same Bound STE → [`MapError::CrossTenant`].
/// Same-tenant re-bind admits. **Not** WrongStream / Overlap / NotMapped /
/// CapError::CrossTenant mint / set-sid-unbound Soft-CP Fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuCrossTenantReport {
    /// Tenant A bind + pin admits.
    pub owner_ok: bool,
    /// Tenant B bind_stream on A's Bound STE → `MapError::CrossTenant`.
    pub cross_tenant: bool,
    /// Same-tenant re-bind still admits (sibling contrast).
    pub same_tenant_ok: bool,
}

impl SmmuCrossTenantReport {
    pub fn all_ok(&self) -> bool {
        self.owner_ok && self.cross_tenant && self.same_tenant_ok
    }
}

/// Soft-SMMU `bind_stream` foreign tenant on Bound STE → [`MapError::CrossTenant`].
/// STE-tenant honesty — not WrongStream / Overlap / CapError::CrossTenant mint.
pub fn run_smmu_cross_tenant_demo() -> SmmuCrossTenantReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap_a = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let cap_b = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 2, TenantId(2))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(3), 1);

    iommu.bind_stream(&cap_a, sid).unwrap();
    let pin = iommu
        .map(
            &cap_a,
            MapRequest::pin_accel(PhysAddr(0x0200_0000), 0x1000, sid),
        )
        .unwrap();
    let owner_ok = iommu.walk(sid, pin.iova).is_ok();
    let cross_tenant =
        iommu.bind_stream(&cap_b, sid) == Err(MapError::CrossTenant);
    let same_tenant_ok = iommu.bind_stream(&cap_a, sid) == Ok(StreamState::Bound);

    SmmuCrossTenantReport {
        owner_ok,
        cross_tenant,
        same_tenant_ok,
    }
}

/// Host red-team report for Soft-SMMU tenant-checked unmap (issue #161).
///
/// Sell line `[redteam] attack=smmu-unmap-cross-tenant` — the unmap path
/// only ([`IommuMap::unmap_stream`] / [`IommuMap::unmap`] /
/// [`IommuMap::unmap_va`]). Tenant A pins; Tenant B unmaps A's IOVA with
/// A's raw SID → [`MapError::CrossTenant`], A's pin untouched. The owner
/// still unmaps. **Not** the bind-time `smmu-cross-tenant` (bind_stream) /
/// WrongStream / NotMapped lines. Soft SMMU is software; not a hardware
/// SMMU claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuUnmapCrossTenantReport {
    /// Tenant A bind + pin admits and translates.
    pub owner_ok: bool,
    /// B `unmap_stream(A's SID, A's IOVA)` → `MapError::CrossTenant`.
    pub unmap_stream_refused: bool,
    /// B `unmap(A's IOVA)` → `MapError::CrossTenant`.
    pub unmap_refused: bool,
    /// After both refusals A's pin is still mapped and translates.
    pub pin_intact: bool,
    /// Owner A `unmap_stream` still succeeds (sibling contrast).
    pub owner_unmap_ok: bool,
}

impl SmmuUnmapCrossTenantReport {
    pub fn all_ok(&self) -> bool {
        self.owner_ok
            && self.unmap_stream_refused
            && self.unmap_refused
            && self.pin_intact
            && self.owner_unmap_ok
    }
}

/// Soft-SMMU foreign-tenant unmap → [`MapError::CrossTenant`], pin intact.
pub fn run_smmu_unmap_cross_tenant_demo() -> SmmuUnmapCrossTenantReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap_a = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let cap_b = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 2, TenantId(2))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(3), 1);

    let pin = iommu
        .map(
            &cap_a,
            MapRequest::pin_accel(PhysAddr(0x0200_0000), 0x1000, sid),
        )
        .unwrap();
    let owner_ok = iommu.translate_stream(sid.raw(), PhysAddr(0x0200_0000)).is_some();

    let unmap_stream_refused =
        iommu.unmap_stream(&cap_b, sid.raw(), pin.iova) == Err(MapError::CrossTenant);
    let unmap_refused = iommu.unmap(&cap_b, pin.iova) == Err(MapError::CrossTenant);
    let pin_intact = iommu.len() == 1
        && iommu.region_at_iova(pin.iova).is_some()
        && iommu.translate_stream(sid.raw(), PhysAddr(0x0200_0000)).is_some();
    let owner_unmap_ok = iommu.unmap_stream(&cap_a, sid.raw(), pin.iova).is_ok()
        && iommu.is_empty();

    SmmuUnmapCrossTenantReport {
        owner_ok,
        unmap_stream_refused,
        unmap_refused,
        pin_intact,
        owner_unmap_ok,
    }
}

/// Host red-team report for Soft-SMMU unbound-walk StreamAbort refuse.
///
/// Sell line `[redteam] attack=smmu-stream-abort` — existing
/// [`IommuMap::walk`] / [`IommuMap::translate_result`] /
/// [`IommuMap::resolve_result`] path only. Unbound SID →
/// [`MapError::StreamAbort`]. Bound+pin admits; after `unbind_stream`
/// walk aborts again. **Not** set-sid-unbound Soft-CP `HalError::Fault`,
/// **not** SubmitSid / NotMapped / WrongStream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmmuStreamAbortReport {
    /// Unbound walk / translate_result / resolve_result → StreamAbort.
    pub unbound_abort: bool,
    /// After bind+pin, mapped walk admits.
    pub mapped_ok: bool,
    /// After `unbind_stream`, walk again → StreamAbort.
    pub after_unbind: bool,
}

impl SmmuStreamAbortReport {
    pub fn all_ok(&self) -> bool {
        self.unbound_abort && self.mapped_ok && self.after_unbind
    }
}

/// Soft-SMMU unbound walk → [`MapError::StreamAbort`].
/// Abort-until-bound honesty — not set-sid-unbound Soft-CP Fault / SubmitSid.
pub fn run_smmu_stream_abort_demo() -> SmmuStreamAbortReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(4), 1);
    let probe = PhysAddr(0x0300_0000);

    let unbound_abort = iommu.walk(sid, probe) == Err(MapError::StreamAbort)
        && iommu.translate_result(sid.raw(), probe, None) == Err(MapError::StreamAbort)
        && iommu.resolve_result(sid.raw(), probe, None) == Err(MapError::StreamAbort);

    iommu.bind_stream(&cap, sid).unwrap();
    let pin = iommu
        .map(&cap, MapRequest::pin_accel(probe, 0x1000, sid))
        .unwrap();
    let mapped_ok = iommu.walk(sid, pin.iova).is_ok()
        && iommu.resolve_result(sid.raw(), pin.iova, None).is_ok();

    iommu.unbind_stream(sid).unwrap();
    let after_unbind = iommu.walk(sid, pin.iova) == Err(MapError::StreamAbort)
        && iommu.translate_result(sid.raw(), pin.iova, None) == Err(MapError::StreamAbort);

    SmmuStreamAbortReport {
        unbound_abort,
        mapped_ok,
        after_unbind,
    }
}

/// Host red-team report for Soft-SMMU SET_SID foreign-tenant refuse.
///
/// Sell line `[redteam] attack=set-sid-cross-tenant` — existing
/// [`IommuMap::set_sid`] path only. Tenant A binds Bound STE; Tenant B
/// `set_sid` on A's Bound SID → [`MapError::CrossTenant`]. Same-tenant
/// `set_sid` admits. **Not** `smmu-cross-tenant` (`bind_stream`), **not**
/// set-sid-unbound Soft-CP Fault / SubmitSid / WrongStream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetSidCrossTenantReport {
    /// Tenant A bind + set_sid admits.
    pub owner_ok: bool,
    /// Tenant B set_sid on A's Bound SID → `MapError::CrossTenant`.
    pub cross_tenant: bool,
    /// Same-tenant set_sid still admits (sibling contrast).
    pub same_tenant_ok: bool,
}

impl SetSidCrossTenantReport {
    pub fn all_ok(&self) -> bool {
        self.owner_ok && self.cross_tenant && self.same_tenant_ok
    }
}

/// Soft-SMMU `set_sid` foreign tenant on Bound SID → [`MapError::CrossTenant`].
/// SET_SID tenant honesty — not bind_stream CrossTenant / set-sid-unbound Soft-CP Fault.
pub fn run_set_sid_cross_tenant_demo() -> SetSidCrossTenantReport {
    use crate::caps::{CapKind, CapRights, Capability};
    use crate::types::{ChipletId, TenantId, TileId};

    let mut iommu = IommuMap::new();
    let cap_a = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1))
        .with_generation(1);
    let cap_b = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 2, TenantId(2))
        .with_generation(1);
    let sid = StreamId::accel(ChipletId(0), TileId(5), 1);

    iommu.bind_stream(&cap_a, sid).unwrap();
    let owner_ok = iommu.set_sid(&cap_a, sid) == Ok(sid);
    let cross_tenant = iommu.set_sid(&cap_b, sid) == Err(MapError::CrossTenant);
    let same_tenant_ok = iommu.set_sid(&cap_a, sid) == Ok(sid);

    SetSidCrossTenantReport {
        owner_ok,
        cross_tenant,
        same_tenant_ok,
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::CapRights;
    use crate::types::TenantId;

    fn mem_cap(obj: u32, rights: u16, tenant: TenantId) -> Capability {
        Capability::new(CapKind::Memory, CapRights(rights), obj, tenant).with_generation(1)
    }

    #[test]
    fn sva_unmap_selects_stream_before_overlapping_virtual_address() {
        same_va_unmap(false);
    }

    #[test]
    fn sva_keep_atc_unmap_selects_stream_before_overlapping_virtual_address() {
        same_va_unmap(true);
    }

    fn same_va_unmap(keep_atc: bool) {
        // Same-tenant SSIDs can share an STE; different tenants use separate STEs.
        for separate_tenant in [false, true] {
            let mut iommu = IommuMap::new();
            let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
            let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(if separate_tenant { 2 } else { 1 }));
            let sid_a = StreamId::accel(ChipletId(0), TileId(0), 0);
            let sid_b = StreamId::accel(ChipletId(0), TileId(u16::from(separate_tenant)), 1);
            let va = PhysAddr(0x4000);
            iommu.bind_mm(&a, sid_a, MmId(1)).unwrap();
            iommu.bind_mm(&b, sid_b, MmId(2)).unwrap();
            let first = iommu.map_va(&a, sid_a, va, PhysAddr(0x1000), 128).unwrap();
            let second = iommu.map_va(&b, sid_b, va, PhysAddr(0x2000), 128).unwrap();
            assert_eq!(iommu.resolve_ats(sid_a.raw(), va), Ok(PhysAddr(0x1000)));
            assert_eq!(iommu.resolve_ats(sid_b.raw(), va), Ok(PhysAddr(0x2000)));
            let foreign = mem_cap(3, CapRights::MEM_FULL.0, TenantId(3));
            let refused = if keep_atc {
                iommu.unmap_va_keep_atc(&foreign, sid_b, va)
            } else {
                iommu.unmap_va(&foreign, sid_b, va)
            };
            assert_eq!(refused, Err(MapError::CrossTenant));
            if separate_tenant {
                assert_eq!(iommu.unmap_va(&a, sid_b, va), Err(MapError::CrossTenant));
            }
            assert_eq!(iommu.len(), 2);
            assert_eq!(iommu.atc_len(), 2);
            // An interior VA still names the entire pin, within the specified SID.
            let interior = PhysAddr(va.0 + 8);
            let result = if keep_atc {
                iommu.unmap_va_keep_atc(&b, sid_b, interior)
            } else {
                iommu.unmap_va(&b, sid_b, interior)
            };
            assert_eq!(result, Ok(second));
            assert_eq!(iommu.len(), 1);
            assert_eq!(iommu.walk(sid_a, va).unwrap().pa, PhysAddr(0x1000));
            assert_eq!(iommu.walk(sid_b, va), Err(MapError::NotMapped));
            assert_eq!(iommu.resolve_ats(sid_a.raw(), va), Ok(PhysAddr(0x1000)));
            if keep_atc {
                assert_eq!(iommu.resolve_ats(sid_b.raw(), va), Ok(PhysAddr(0x2000)));
                assert_eq!(iommu.invalidate(InvCmd::CfgCd { sid: sid_b }), Ok(1));
            }
            assert_eq!(iommu.resolve_ats(sid_b.raw(), va), Err(MapError::NotMapped));
            assert_eq!(iommu.unmap_va(&foreign, sid_a, va), Err(MapError::CrossTenant));
            assert_eq!(iommu.unmap_va(&a, sid_b, va), Err(MapError::WrongStream));
            assert_eq!(iommu.len(), 1);
            assert_eq!(iommu.unmap_va(&a, sid_a, va), Ok(first));
            assert!(iommu.is_empty());
            assert_eq!(iommu.atc_len(), 0);
        }
    }

    #[test]
    fn stream_id_is_chiplet_not_bdf() {
        let sid = StreamId::accel(ChipletId(1), TileId(2), 3);
        assert_eq!(sid.chiplet(), ChipletId(1));
        assert_eq!(sid.tile(), TileId(2));
        assert_eq!(sid.ssid(), 3);
        // Packed as chiplet<<24 | tile<<8 | ssid — not PCI bus:dev.fn.
        assert_eq!(sid.raw(), 0x0100_0203);
        assert_ne!(sid.raw() & 0xff, ((2u32) << 3));
        assert_eq!(
            StreamId::from_raw(DEFAULT_STREAM),
            StreamId::accel(ChipletId(0), TileId(0), 0)
        );
    }

    #[test]
    fn abort_until_bound_capture_then_bind() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let sid = StreamId::from_raw(DEFAULT_STREAM);
        assert_eq!(iommu.stream_state(sid), StreamState::Unbound);
        assert_eq!(
            iommu.translate_result(DEFAULT_STREAM, PhysAddr(0x1000), None),
            Err(MapError::StreamAbort)
        );
        assert_eq!(iommu.capture(sid).unwrap(), StreamState::Captured);
        assert_eq!(iommu.stream_state(sid), StreamState::Captured);
        assert_eq!(iommu.ste_config(sid), SteConfig::Abort);
        assert_eq!(
            iommu.translate_result(DEFAULT_STREAM, PhysAddr(0x1000), None),
            Err(MapError::StreamAbort)
        );
        let no_map = mem_cap(1, CapRights::READ | CapRights::WRITE, TenantId(1));
        assert_eq!(iommu.bind_stream(&no_map, sid), Err(MapError::NoMemoryCap));
        assert_eq!(iommu.bind_stream(&cap, sid).unwrap(), StreamState::Bound);
        assert!(iommu.is_bound(sid));
        assert_eq!(iommu.ste_config(sid), SteConfig::Nested);
        assert_eq!(
            iommu.translate_result(DEFAULT_STREAM, PhysAddr(0x1000), None),
            Err(MapError::NotMapped)
        );
    }

    #[test]
    fn soft_smmu_non_identity_iova() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(7, CapRights::MEM_FULL.0, TenantId(1));
        let r = iommu
            .map(&cap, MapRequest::pin(PhysAddr(0x1000), 0x2000))
            .unwrap();
        assert_ne!(r.iova.0, 0x1000, "Soft SMMU must not identity-map");
        assert_eq!(r.iova.0, IommuMap::window_base(0, 0));
        assert_eq!(r.object, 7);
        assert_eq!(
            iommu.translate(PhysAddr(0x1800)).unwrap().0,
            r.iova.0 + 0x800
        );
        assert_eq!(iommu.resolve(PhysAddr(r.iova.0 + 0x800)).unwrap().0, 0x1800);
        let w = iommu
            .walk(
                StreamId::from_raw(DEFAULT_STREAM),
                PhysAddr(r.iova.0 + 0x800),
            )
            .unwrap();
        assert_eq!(w.pa.0, 0x1800);
        assert_eq!(w.ipa.0, 0x1800, "default Nested uses identity Stage-2");
        assert_eq!(w.config, SteConfig::Nested);
        assert!(iommu.covers(PhysAddr(0x1000), 0x2000));
        assert!(!iommu.covers(PhysAddr(0x1000), 0x2001));
        assert!(iommu.covers_iova(DEFAULT_STREAM, r.iova, 0x2000));
        assert!(iommu.is_bound(StreamId::from_raw(DEFAULT_STREAM)));
    }

    #[test]
    fn stream_a_and_b_pin_same_guest_pa() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let a = iommu
            .map(&cap, MapRequest::pin_stream(PhysAddr(0x2000), 0x1000, 1))
            .unwrap();
        let b = iommu
            .map(&cap, MapRequest::pin_stream(PhysAddr(0x2000), 0x1000, 2))
            .unwrap();
        assert_ne!(a.iova, b.iova);
        assert_ne!(a.iova.0, 0x2000);
        assert_ne!(b.iova.0, 0x2000);
        assert_eq!(
            iommu.translate_stream(1, PhysAddr(0x2400)).unwrap(),
            PhysAddr(a.iova.0 + 0x400)
        );
        assert_eq!(
            iommu.translate_stream(2, PhysAddr(0x2400)).unwrap(),
            PhysAddr(b.iova.0 + 0x400)
        );
        assert!(iommu.translate_stream(1, PhysAddr(0x2000)).is_some());
        // Same STE (chiplet0/tile0), SSID 3 has no CD → abort, not a hit.
        assert_eq!(
            iommu.stream_state(StreamId::from_raw(3)),
            StreamState::Captured
        );
        assert_eq!(
            iommu.translate_result(3, PhysAddr(0x2000), None),
            Err(MapError::StreamAbort)
        );
        assert_eq!(
            iommu.translate_result(1, PhysAddr(0x9000), None),
            Err(MapError::NotMapped)
        );
    }

    #[test]
    fn chiplet_stream_ids_are_distinct_stes() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let a = StreamId::accel(ChipletId(0), TileId(2), 0);
        let b = StreamId::accel(ChipletId(1), TileId(2), 0);
        let ra = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x8000), 0x1000, a))
            .unwrap();
        let rb = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x8000), 0x1000, b))
            .unwrap();
        assert_ne!(ra.iova, rb.iova);
        assert_eq!(iommu.ste_count(), 2);
        assert_eq!(
            iommu.translate_stream(a.raw(), PhysAddr(0x8400)).unwrap(),
            PhysAddr(ra.iova.0 + 0x400)
        );
        assert_eq!(
            iommu.translate_result(b.raw(), PhysAddr(0x9000), None),
            Err(MapError::NotMapped)
        );
        assert_eq!(
            iommu.translate_result(b.raw(), PhysAddr(0x8000), Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        iommu.unbind_stream(a).unwrap();
        assert_eq!(
            iommu.translate_result(a.raw(), PhysAddr(0x8000), None),
            Err(MapError::StreamAbort)
        );
        assert!(iommu.translate_stream(b.raw(), PhysAddr(0x8000)).is_some());
    }

    #[test]
    fn translate_hit_miss_and_unmap() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let r = iommu
            .map(&cap, MapRequest::pin(PhysAddr(0x2000), 0x1000))
            .unwrap();
        assert!(iommu.translate(PhysAddr(0x2000)).is_some());
        assert!(iommu.translate(PhysAddr(0x2FFF)).is_some());
        assert!(iommu.translate(PhysAddr(0x3000)).is_none());
        iommu.unmap(&cap, r.iova).unwrap();
        assert!(iommu.translate(PhysAddr(0x2000)).is_none());
        assert_eq!(iommu.resolve(r.iova), None);
        assert_eq!(iommu.len(), 0);
        assert_eq!(iommu.unmap(&cap, r.iova), Err(MapError::NotMapped));
        // STE stays Bound after unmap; next pin does not re-abort.
        let r2 = iommu
            .map(&cap, MapRequest::pin(PhysAddr(0x4000), 0x1000))
            .unwrap();
        assert_ne!(r2.iova.0, 0x4000);
    }

    #[test]
    fn refuse_without_memory_cap() {
        let mut iommu = IommuMap::new();
        let ep = Capability::new(CapKind::Endpoint, CapRights::EP_FULL, 1, TenantId(1))
            .with_generation(1);
        assert_eq!(
            iommu
                .map(&ep, MapRequest::pin(PhysAddr(0x1000), 0x1000))
                .unwrap_err(),
            MapError::NoMemoryCap
        );
        let no_map = mem_cap(1, CapRights::READ | CapRights::WRITE, TenantId(1));
        assert_eq!(
            iommu
                .map(&no_map, MapRequest::pin(PhysAddr(0x1000), 0x1000))
                .unwrap_err(),
            MapError::NoMemoryCap
        );
        assert_eq!(
            iommu.stream_state(StreamId::from_raw(0)),
            StreamState::Unbound
        );
    }

    #[test]
    fn smmu_table_full_demo_all_ok() {
        let r = run_smmu_table_full_demo();
        assert!(r.maps_under_ok, "MAX_MAPS pins admit");
        assert!(r.maps_full, "map past MAX_MAPS → TableFull");
        assert!(r.stes_under_ok, "MAX_STES binds admit");
        assert!(r.stes_full, "bind past MAX_STES → TableFull");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_ssid_abort_demo_all_ok() {
        let r = run_smmu_ssid_abort_demo();
        assert!(r.in_range_ok, "in-range SSID bind admits");
        assert!(r.bind_abort, "SSID≥MAX_CDS bind → StreamAbort");
        assert!(r.map_abort, "SSID≥MAX_CDS map → StreamAbort");
        assert!(r.walk_abort, "SSID≥MAX_CDS walk → StreamAbort");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_window_full_demo_all_ok() {
        let r = run_smmu_window_full_demo();
        assert!(r.small_ok, "small pin under CD window admits");
        assert!(r.window_full, "pin past CD window → TableFull");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_overlap_demo_refuses_same_sid_guest_pa() {
        let r = run_smmu_overlap_demo();
        assert!(r.first_ok, "first pin admits");
        assert!(r.overlap, "overlapping guest PA → Overlap");
        assert!(r.disjoint_ok, "disjoint pin admits");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_not_mapped_demo_refuses_hole_on_bound_sid() {
        let r = run_smmu_not_mapped_demo();
        assert!(r.mapped_ok, "mapped IOVA admits");
        assert!(r.not_mapped, "hole → NotMapped");
        assert!(r.resolve_not_mapped, "resolve hole → NotMapped");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_wrong_stream_demo_refuses_mismatched_submit_sid() {
        let r = run_smmu_wrong_stream_demo();
        assert!(r.armed_ok, "armed matching SID admits");
        assert!(r.wrong_stream, "armed≠packet → WrongStream");
        assert!(r.contrast_submit_sid, "no latch → SubmitSid contrast");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_cross_tenant_demo_refuses_foreign_bind() {
        let r = run_smmu_cross_tenant_demo();
        assert!(r.owner_ok, "owner bind+pin admits");
        assert!(r.cross_tenant, "foreign bind_stream → CrossTenant");
        assert!(r.same_tenant_ok, "same-tenant re-bind admits");
        assert!(r.all_ok());
    }

    fn pin_for_a(iommu: &mut IommuMap, a: &Capability) -> (StreamId, MappedRegion) {
        let sid = StreamId::accel(ChipletId(0), TileId(3), 1);
        let r = iommu
            .map(a, MapRequest::pin_accel(PhysAddr(0x0200_0000), 0x1000, sid))
            .unwrap();
        (sid, r)
    }

    #[test]
    fn unmap_stream_cross_tenant_refused_pin_intact() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(2));
        let (sid, r) = pin_for_a(&mut iommu, &a);
        // B knows A's raw SID and IOVA (issue #161 repro).
        assert_eq!(
            iommu.unmap_stream(&b, sid.raw(), r.iova),
            Err(MapError::CrossTenant)
        );
        // B guessing a wrong SID still gets CrossTenant, not a pin oracle.
        assert_eq!(
            iommu.unmap_stream(&b, 5, r.iova),
            Err(MapError::CrossTenant)
        );
        assert_eq!(iommu.len(), 1);
        assert_eq!(iommu.region_at_iova(r.iova).map(|x| x.tenant), Some(TenantId(1)));
        assert!(iommu
            .translate_stream(sid.raw(), PhysAddr(0x0200_0000))
            .is_some());
        assert!(iommu.walk(sid, r.iova).is_ok());
        // Owner still unmaps.
        let gone = iommu.unmap_stream(&a, sid.raw(), r.iova).unwrap();
        assert_eq!(gone.tenant, TenantId(1));
        assert!(iommu.is_empty());
        assert!(iommu
            .translate_stream(sid.raw(), PhysAddr(0x0200_0000))
            .is_none());
    }

    #[test]
    fn unmap_cross_tenant_refused_pin_intact() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(2));
        let (sid, r) = pin_for_a(&mut iommu, &a);
        assert_eq!(iommu.unmap(&b, r.iova), Err(MapError::CrossTenant));
        // Any byte inside the window is covered too.
        assert_eq!(
            iommu.unmap(&b, PhysAddr(r.iova.0 + 0x10)),
            Err(MapError::CrossTenant)
        );
        assert_eq!(iommu.len(), 1);
        assert!(iommu
            .translate_stream(sid.raw(), PhysAddr(0x0200_0000))
            .is_some());
        let gone = iommu.unmap(&a, r.iova).unwrap();
        assert_eq!(gone.tenant, TenantId(1));
        assert!(iommu.is_empty());
    }

    #[test]
    fn unmap_va_cross_tenant_refused_and_needs_mem_cap() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(2));
        let (sid, r) = pin_for_a(&mut iommu, &a);
        assert_eq!(iommu.unmap_va(&b, sid, r.iova), Err(MapError::CrossTenant));
        assert_eq!(
            iommu.unmap_va_keep_atc(&b, sid, r.iova),
            Err(MapError::CrossTenant)
        );
        let ep = Capability::new(CapKind::Endpoint, CapRights::EP_FULL, 1, TenantId(1))
            .with_generation(1);
        assert_eq!(
            iommu.unmap_stream(&ep, sid.raw(), r.iova),
            Err(MapError::NoMemoryCap)
        );
        assert_eq!(iommu.unmap(&ep, r.iova), Err(MapError::NoMemoryCap));
        assert_eq!(iommu.len(), 1);
        assert!(iommu.unmap_va(&a, sid, r.iova).is_ok());
    }

    #[test]
    fn smmu_unmap_cross_tenant_demo_refuses_foreign_unmap() {
        let r = run_smmu_unmap_cross_tenant_demo();
        assert!(r.owner_ok, "owner pin translates");
        assert!(r.unmap_stream_refused, "foreign unmap_stream → CrossTenant");
        assert!(r.unmap_refused, "foreign unmap → CrossTenant");
        assert!(r.pin_intact, "A's pin untouched after refusals");
        assert!(r.owner_unmap_ok, "owner unmap admits");
        assert!(r.all_ok());
    }

    #[test]
    fn smmu_stream_abort_demo_refuses_unbound_walk() {
        let r = run_smmu_stream_abort_demo();
        assert!(r.unbound_abort, "unbound walk → StreamAbort");
        assert!(r.mapped_ok, "bound+pin walk admits");
        assert!(r.after_unbind, "after unbind → StreamAbort");
        assert!(r.all_ok());
    }

    #[test]
    fn set_sid_cross_tenant_demo_refuses_foreign_set() {
        let r = run_set_sid_cross_tenant_demo();
        assert!(r.owner_ok, "owner bind+set_sid admits");
        assert!(r.cross_tenant, "foreign set_sid → CrossTenant");
        assert!(r.same_tenant_ok, "same-tenant set_sid admits");
        assert!(r.all_ok());
    }

    #[test]
    fn refuse_bad_range_and_same_stream_overlap() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        assert_eq!(
            iommu
                .map(&cap, MapRequest::pin(PhysAddr(0x1000), 0))
                .unwrap_err(),
            MapError::BadRange
        );
        iommu
            .map(&cap, MapRequest::pin(PhysAddr(0x1000), 0x1000))
            .unwrap();
        assert_eq!(
            iommu
                .map(&cap, MapRequest::pin(PhysAddr(0x1800), 0x1000))
                .unwrap_err(),
            MapError::Overlap
        );
    }

    #[test]
    fn refuse_cross_tenant_and_wrong_stream_unmap() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(2));
        let r = iommu
            .map(&a, MapRequest::pin_stream(PhysAddr(0x4000), 0x1000, 4))
            .unwrap();
        assert_eq!(
            iommu
                .map(&b, MapRequest::pin_stream(PhysAddr(0x4000), 0x1000, 4))
                .unwrap_err(),
            MapError::CrossTenant
        );
        assert_eq!(
            iommu.translate_result(4, PhysAddr(0x4000), Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.unmap_stream(&a, 5, r.iova),
            Err(MapError::WrongStream)
        );
        assert_eq!(iommu.unmap_for(&b, r.iova), Err(MapError::CrossTenant));
        let gone = iommu.unmap_for(&a, r.iova).unwrap();
        assert_eq!(gone.stream_id, 4);
        assert!(iommu.is_empty());
    }

    #[test]
    fn ssid_over_s1cdmax_aborts() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let bad = StreamId::accel(ChipletId(0), TileId(0), MAX_CDS as u8);
        assert_eq!(iommu.bind_stream(&cap, bad), Err(MapError::StreamAbort));
        assert_eq!(
            iommu.map(&cap, MapRequest::pin_accel(PhysAddr(0x1000), 0x1000, bad)),
            Err(MapError::StreamAbort)
        );
        assert_eq!(iommu.stream_state(bad), StreamState::Unbound);
        assert_eq!(
            iommu.walk(bad, PhysAddr(SOFT_SMMU_IOVA_BASE)),
            Err(MapError::StreamAbort)
        );
    }

    #[test]
    fn ats_cache_fill_stops_at_both_translation_boundaries() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(3), 1);
        iommu.bind_nested(&cap, sid).unwrap();
        let r = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x5000), 64, sid))
            .unwrap();
        let ste_i = iommu.ste_index(sid).unwrap();
        // Stage 1 still spans 64 bytes, but the stage-2 leaf ends after 8.
        let s2 = iommu.stes[ste_i]
            .as_mut()
            .unwrap()
            .s2
            .iter_mut()
            .flatten()
            .find(|p| p.out == 0x5000)
            .unwrap();
        s2.len = 8;
        let middle = PhysAddr(r.iova.0 + 4);
        assert_eq!(iommu.walk(sid, middle).unwrap().len, 4);
        assert_eq!(
            iommu.resolve_range(sid.raw(), middle, 4, None),
            Ok(PhysAddr(0x5004))
        );
        assert_eq!(
            iommu.resolve_range(sid.raw(), middle, 5, None),
            Err(MapError::Stage2Fault)
        );
        assert_eq!(iommu.resolve_ats(sid.raw(), middle), Ok(PhysAddr(0x5004)));
        assert_eq!(iommu.atc.iter().flatten().next().unwrap().len, 4);
        assert_eq!(
            iommu.resolve_ats(sid.raw(), PhysAddr(r.iova.0 + 8)),
            Err(MapError::Stage2Fault)
        );
        assert_eq!(
            iommu.resolve_ats_range(sid.raw(), middle, 5),
            Err(MapError::Stage2Fault)
        );
    }

    #[test]
    fn ats_ranges_require_complete_contiguous_guest_pa_translations() {
        for second_pa in [0x1008, 0x2000] {
            let mut iommu = IommuMap::new();
            let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
            let sid = StreamId::accel(ChipletId(0), TileId(0), 1);
            iommu.bind_mm(&cap, sid, MmId(7)).unwrap();
            iommu
                .map_va(&cap, sid, PhysAddr(0x10000), PhysAddr(0x1000), 8)
                .unwrap();
            iommu
                .map_va(&cap, sid, PhysAddr(0x10008), PhysAddr(second_pa), 8)
                .unwrap();
            let result = iommu.resolve_ats_range(sid.raw(), PhysAddr(0x10000), 16);
            if second_pa == 0x1008 {
                assert_eq!(result, Ok(PhysAddr(0x1000)));
            } else {
                assert_eq!(result, Err(MapError::BadRange));
            }
            assert!(iommu
                .resolve_ats_range(sid.raw(), PhysAddr(0x10000), 17)
                .is_err());
            assert_eq!(
                iommu.resolve_ats_range(sid.raw(), PhysAddr(0x10000), 0),
                Err(MapError::BadRange)
            );
            assert_eq!(
                iommu.resolve_ats_range(sid.raw(), PhysAddr(u64::MAX), 2),
                Err(MapError::BadRange)
            );
        }
    }

    #[test]
    fn ats_range_submit_checks_and_invalidation_keep_stale_control_explicit() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(0), 1);
        let other = StreamId::accel(ChipletId(0), TileId(1), 1);
        let va = PhysAddr(0x10000);
        iommu.bind_mm(&cap, sid, MmId(7)).unwrap();
        iommu.map_va(&cap, sid, va, PhysAddr(0x1000), 16).unwrap();
        assert_eq!(
            iommu.resolve_submit_ats_range(sid.raw(), va, 16, None),
            Err(MapError::SubmitSid)
        );
        iommu.set_sid_bound(sid).unwrap();
        assert_eq!(
            iommu.resolve_submit_ats_range(other.raw(), va, 16, None),
            Err(MapError::WrongStream)
        );
        assert_eq!(
            iommu.resolve_submit_ats_range(sid.raw(), va, 16, Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.resolve_submit_ats_range(sid.raw(), va, 16, Some(TenantId(1))),
            Ok(PhysAddr(0x1000))
        );
        iommu.unmap_va_keep_atc(&cap, sid, va).unwrap();
        assert_eq!(
            iommu.resolve_ats_range(sid.raw(), va, 16),
            Ok(PhysAddr(0x1000)),
            "explicit skipped invalidate still exposes stale cache"
        );
        iommu.invalidate(InvCmd::CfgCd { sid }).unwrap();
        assert!(iommu.resolve_ats_range(sid.raw(), va, 16).is_err());
        iommu.map_va(&cap, sid, va, PhysAddr(0x1000), 16).unwrap();
        assert_eq!(
            iommu.resolve_ats_range(sid.raw(), va, 16),
            Ok(PhysAddr(0x1000))
        );
    }

    #[test]
    fn nested_s1_s2_walk_and_s2_fault() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(3), 1);
        assert_eq!(iommu.bind_nested(&cap, sid).unwrap(), StreamState::Bound);
        assert!(iommu.ste(sid).unwrap().distinct_ipa);
        let r = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x5000), 0x1000, sid))
            .unwrap();
        assert_ne!(r.iova.0, 0x5000);
        let w = iommu.walk(sid, r.iova).unwrap();
        assert_eq!(w.config, SteConfig::Nested);
        assert_eq!(w.pa.0, 0x5000);
        assert_ne!(w.ipa.0, 0x5000);
        assert_ne!(w.ipa.0, r.iova.0);
        assert!(w.ipa.0 >= SOFT_SMMU_IPA_BASE);
        assert_eq!(iommu.resolve_stream(sid.raw(), r.iova).unwrap().0, 0x5000);
        iommu.unbind_stage2(sid).unwrap();
        assert_eq!(iommu.walk(sid, r.iova), Err(MapError::Stage2Fault));
        assert_eq!(
            iommu.resolve_result(sid.raw(), r.iova, None),
            Err(MapError::Stage2Fault)
        );
        assert!(iommu.is_bound(sid));
    }

    #[test]
    fn stage2_fault_demo_unbind_then_walk() {
        let r = run_stage2_fault_demo();
        assert!(r.nested_ok, "nested bind+pin+walk admits");
        assert!(r.stage2_fault, "unbind_stage2 → Stage2Fault");
        assert!(r.still_bound, "SID stays Bound after S2 drop");
        assert!(r.all_ok());
    }

    #[test]
    fn ats_invalidate_unbind_cd_and_flr() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let a = StreamId::accel(ChipletId(2), TileId(1), 0);
        let b = StreamId::accel(ChipletId(2), TileId(1), 1);
        let ra = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x1000), 0x1000, a))
            .unwrap();
        let rb = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x3000), 0x1000, b))
            .unwrap();
        assert_eq!(iommu.resolve_ats(a.raw(), ra.iova).unwrap().0, 0x1000);
        assert_eq!(iommu.atc_misses(), 1);
        assert_eq!(iommu.atc_hits(), 0);
        assert_eq!(
            iommu
                .resolve_ats(a.raw(), PhysAddr(ra.iova.0 + 0x10))
                .unwrap()
                .0,
            0x1010
        );
        assert_eq!(iommu.atc_hits(), 1);
        assert_eq!(iommu.atc_len(), 1);
        let dropped = iommu
            .invalidate(InvCmd::Ats {
                sid: a,
                iova: Some(ra.iova),
                len: 0x1000,
            })
            .unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(iommu.atc_len(), 0);
        assert_eq!(iommu.resolve_ats(a.raw(), ra.iova).unwrap().0, 0x1000);
        assert_eq!(iommu.atc_misses(), 2);
        let _ = iommu.invalidate(InvCmd::All).unwrap();
        iommu.unbind_cd(a).unwrap();
        assert_eq!(iommu.stream_state(a), StreamState::Captured);
        assert!(iommu.is_bound(b));
        assert_eq!(
            iommu.resolve_result(a.raw(), ra.iova, None),
            Err(MapError::StreamAbort)
        );
        assert_eq!(iommu.resolve_stream(b.raw(), rb.iova).unwrap().0, 0x3000);
        iommu.flr(b).unwrap();
        assert_eq!(iommu.stream_state(b), StreamState::Unbound);
        assert_eq!(iommu.walk(b, rb.iova), Err(MapError::StreamAbort));
        assert!(iommu.is_empty());
    }

    #[test]
    fn invalidate_does_not_drop_page_tables() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let r = iommu
            .map(&cap, MapRequest::pin(PhysAddr(0x8000), 0x1000))
            .unwrap();
        let _ = iommu.resolve_ats(DEFAULT_STREAM, r.iova).unwrap();
        iommu.invalidate(InvCmd::Tlbi { sid: None }).unwrap();
        iommu
            .invalidate(InvCmd::CfgSte {
                sid: StreamId::from_raw(DEFAULT_STREAM),
            })
            .unwrap();
        assert_eq!(iommu.resolve(r.iova).unwrap().0, 0x8000);
        assert_eq!(
            iommu
                .walk(StreamId::from_raw(DEFAULT_STREAM), r.iova)
                .unwrap()
                .pa
                .0,
            0x8000
        );
    }

    #[test]
    fn set_sid_required_for_submit_walk() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(2), 1);
        let r = iommu
            .map(&cap, MapRequest::pin_accel(PhysAddr(0x1000), 0x1000, sid))
            .unwrap();
        // Bind-at-map is not enough for the Host1x-shaped submit path.
        assert_eq!(iommu.submit_sid(), None);
        assert_eq!(
            iommu.resolve_submit(sid.raw(), r.iova, None),
            Err(MapError::SubmitSid)
        );
        assert_eq!(iommu.walk_submit(sid, r.iova), Err(MapError::SubmitSid));
        // Ordinary walk still works (SoftNPU path B).
        assert_eq!(iommu.walk(sid, r.iova).unwrap().pa.0, 0x1000);

        let no_map = mem_cap(1, CapRights::READ | CapRights::WRITE, TenantId(1));
        assert_eq!(iommu.set_sid(&no_map, sid), Err(MapError::NoMemoryCap));
        assert_eq!(iommu.set_sid(&cap, sid).unwrap(), sid);
        assert_eq!(iommu.submit_sid(), Some(sid));
        assert_eq!(
            iommu.resolve_submit(sid.raw(), r.iova, None).unwrap().0,
            0x1000
        );
        assert_eq!(iommu.walk_submit(sid, r.iova).unwrap().pa.0, 0x1000);

        let other = StreamId::accel(ChipletId(0), TileId(2), 2);
        assert_eq!(
            iommu.resolve_submit(other.raw(), r.iova, None),
            Err(MapError::WrongStream)
        );
        iommu.clear_submit_sid();
        assert_eq!(
            iommu.resolve_submit(sid.raw(), r.iova, None),
            Err(MapError::SubmitSid)
        );
    }

    #[test]
    fn two_tenants_two_sids_set_sid() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(2));
        let sid_a = StreamId::accel(ChipletId(0), TileId(2), 1);
        let sid_b = StreamId::accel(ChipletId(1), TileId(3), 1);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sid_b))
            .unwrap();
        assert_eq!(iommu.set_sid(&a, sid_b), Err(MapError::CrossTenant));
        iommu.set_sid(&a, sid_a).unwrap();
        assert_eq!(
            iommu.resolve_submit(sid_a.raw(), ra.iova, None).unwrap().0,
            0x2000
        );
        assert_eq!(
            iommu.resolve_submit(sid_b.raw(), rb.iova, None),
            Err(MapError::WrongStream)
        );
        iommu.set_sid(&b, sid_b).unwrap();
        assert_eq!(
            iommu.resolve_submit(sid_b.raw(), rb.iova, None).unwrap().0,
            0x4000
        );
        assert_eq!(
            iommu.resolve_submit(sid_a.raw(), ra.iova, None),
            Err(MapError::WrongStream)
        );
    }

    #[test]
    fn sid_budget_per_tenant() {
        let mut iommu = IommuMap::new();
        let a = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let b = mem_cap(2, CapRights::MEM_FULL.0, TenantId(2));
        for i in 0..SID_BUDGET_PER_TENANT {
            let sid = StreamId::accel(ChipletId(0), TileId(0), i as u8);
            assert_eq!(iommu.bind_stream(&a, sid).unwrap(), StreamState::Bound);
        }
        assert_eq!(iommu.tenant_sid_count(TenantId(1)), SID_BUDGET_PER_TENANT);
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 0);
        assert_eq!(
            iommu.bind_stream(&a, StreamId::accel(ChipletId(0), TileId(0), 4)),
            Err(MapError::SidBudget)
        );
        // Re-bind of an existing SID does not consume another slot.
        assert_eq!(
            iommu.bind_stream(&a, StreamId::accel(ChipletId(0), TileId(0), 0)),
            Ok(StreamState::Bound)
        );
        // Other tenant has its own budget.
        assert_eq!(
            iommu.bind_stream(&b, StreamId::accel(ChipletId(1), TileId(0), 0)),
            Ok(StreamState::Bound)
        );
        iommu
            .unbind_cd(StreamId::accel(ChipletId(0), TileId(0), 3))
            .unwrap();
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 1);
        assert_eq!(
            iommu.bind_stream(&a, StreamId::accel(ChipletId(0), TileId(0), 4)),
            Ok(StreamState::Bound)
        );
    }

    #[test]
    fn set_sid_unbound_aborts() {
        let mut iommu = IommuMap::new();
        let cap = mem_cap(1, CapRights::MEM_FULL.0, TenantId(1));
        let sid = StreamId::accel(ChipletId(0), TileId(1), 1);
        assert_eq!(iommu.set_sid(&cap, sid), Err(MapError::StreamAbort));
        assert_eq!(iommu.set_sid_bound(sid), Err(MapError::StreamAbort));
        assert_eq!(iommu.capture(sid).unwrap(), StreamState::Captured);
        assert_eq!(iommu.set_sid(&cap, sid), Err(MapError::StreamAbort));
        iommu.bind_stream(&cap, sid).unwrap();
        assert_eq!(iommu.set_sid_bound(sid).unwrap(), sid);
        iommu.flr(sid).unwrap();
        assert_eq!(iommu.submit_sid(), None);
        assert_eq!(iommu.set_sid_bound(sid), Err(MapError::StreamAbort));
    }

    fn overlap_cap(obj: u32, tenant: u32) -> Capability {
        mem_cap(obj, CapRights::MEM_FULL.0, TenantId(tenant))
    }

    fn overlap_sid(chiplet: u8, tile: u16) -> StreamId {
        StreamId::accel(ChipletId(chiplet), TileId(tile), 1)
    }

    #[test]
    fn overlap_same_guest_pa_keeps_distinct_tenant_pas() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let guest = PhysAddr(0x2000);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(guest, 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(guest, 0x1000, sid_b))
            .unwrap();
        assert_ne!(ra.iova, rb.iova);
        assert_eq!(ra.tenant, TenantId(1));
        assert_eq!(rb.tenant, TenantId(2));
        assert_eq!(iommu.walk(sid_a, ra.iova).unwrap().pa, guest);
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, guest);
        assert_eq!(
            iommu.resolve_result(sid_a.raw(), rb.iova, None),
            Err(MapError::WrongStream)
        );
        assert_eq!(
            iommu.resolve_result(sid_b.raw(), ra.iova, None),
            Err(MapError::WrongStream)
        );
        assert_eq!(
            iommu.translate_result(sid_a.raw(), guest, Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.translate_result(sid_b.raw(), guest, Some(TenantId(1))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.translate_result(sid_a.raw(), guest, Some(TenantId(1))),
            Ok(ra.iova)
        );
        assert_eq!(
            iommu.translate_result(sid_b.raw(), guest, Some(TenantId(2))),
            Ok(rb.iova)
        );
    }

    #[test]
    fn overlap_foreign_resolve_cannot_observe_peer_mapping() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sid_b))
            .unwrap();
        assert_eq!(
            iommu.resolve_result(sid_a.raw(), ra.iova, Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.resolve_result(sid_b.raw(), rb.iova, Some(TenantId(1))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.resolve_range(sid_a.raw(), ra.iova, 0x1000, Some(TenantId(2))),
            Err(MapError::CrossTenant)
        );
        assert_eq!(
            iommu.resolve_result(sid_a.raw(), ra.iova, Some(TenantId(1))),
            Ok(PhysAddr(0x2000))
        );
        assert_eq!(
            iommu.resolve_result(sid_b.raw(), rb.iova, Some(TenantId(2))),
            Ok(PhysAddr(0x4000))
        );
        assert_eq!(iommu.len(), 2);
    }

    #[test]
    fn overlap_set_sid_latch_stays_on_owner_stream() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sid_b))
            .unwrap();
        iommu.set_sid(&a, sid_a).unwrap();
        assert_eq!(iommu.submit_sid(), Some(sid_a));
        assert_eq!(iommu.set_sid(&b, sid_a), Err(MapError::CrossTenant));
        assert_eq!(
            iommu.submit_sid(),
            Some(sid_a),
            "refused foreign SET_SID keeps the owner latch"
        );
        assert_eq!(
            iommu.resolve_submit(sid_a.raw(), ra.iova, Some(TenantId(1))),
            Ok(PhysAddr(0x2000))
        );
        assert_eq!(
            iommu.resolve_submit(sid_b.raw(), rb.iova, Some(TenantId(2))),
            Err(MapError::WrongStream)
        );
        iommu.set_sid(&b, sid_b).unwrap();
        assert_eq!(iommu.submit_sid(), Some(sid_b));
        assert_eq!(
            iommu.resolve_submit(sid_b.raw(), rb.iova, Some(TenantId(2))),
            Ok(PhysAddr(0x4000))
        );
        assert_eq!(
            iommu.resolve_submit(sid_a.raw(), ra.iova, Some(TenantId(1))),
            Err(MapError::WrongStream)
        );
        assert_eq!(iommu.walk(sid_a, ra.iova).unwrap().pa, PhysAddr(0x2000));
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x4000));
    }

    #[test]
    fn overlap_sid_budget_exhaustion_leaves_peer_budget() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        for i in 0..SID_BUDGET_PER_TENANT {
            iommu
                .bind_stream(&a, StreamId::accel(ChipletId(0), TileId(i as u16), 1))
                .unwrap();
        }
        assert_eq!(iommu.sid_budget_left(TenantId(1)), 0);
        assert_eq!(iommu.sid_budget_left(TenantId(2)), SID_BUDGET_PER_TENANT);
        assert_eq!(
            iommu.bind_stream(&a, StreamId::accel(ChipletId(0), TileId(4), 1)),
            Err(MapError::SidBudget)
        );
        assert_eq!(iommu.sid_budget_left(TenantId(2)), SID_BUDGET_PER_TENANT);
        let sid_b = overlap_sid(1, 3);
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sid_b))
            .unwrap();
        assert_eq!(iommu.tenant_sid_count(TenantId(2)), 1);
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x4000));
        let sid_a = StreamId::accel(ChipletId(0), TileId(0), 1);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid_a))
            .unwrap();
        assert_eq!(iommu.walk(sid_a, ra.iova).unwrap().pa, PhysAddr(0x2000));
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x4000));
    }

    #[test]
    fn overlap_flr_drops_only_owner_ste_pins_and_atc() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sid_b))
            .unwrap();
        assert_eq!(iommu.resolve_ats(sid_a.raw(), ra.iova).unwrap().0, 0x2000);
        assert_eq!(iommu.resolve_ats(sid_b.raw(), rb.iova).unwrap().0, 0x4000);
        iommu.set_sid(&b, sid_b).unwrap();
        let b_budget = iommu.sid_budget_left(TenantId(2));
        iommu.flr(sid_a).unwrap();
        assert_eq!(iommu.stream_state(sid_a), StreamState::Unbound);
        assert_eq!(iommu.walk(sid_a, ra.iova), Err(MapError::StreamAbort));
        assert!(iommu.is_bound(sid_b));
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x4000));
        assert_eq!(iommu.resolve_ats(sid_b.raw(), rb.iova).unwrap().0, 0x4000);
        assert_eq!(iommu.sid_budget_left(TenantId(1)), SID_BUDGET_PER_TENANT);
        assert_eq!(iommu.sid_budget_left(TenantId(2)), b_budget);
        assert_eq!(iommu.submit_sid(), Some(sid_b));
        assert_eq!(
            iommu.resolve_submit(sid_b.raw(), rb.iova, Some(TenantId(2))),
            Ok(PhysAddr(0x4000))
        );
        assert_eq!(iommu.len(), 1);
        assert_eq!(
            iommu.region_at_iova(rb.iova).map(|r| r.tenant),
            Some(TenantId(2))
        );
    }

    #[test]
    fn overlap_sid_invalidate_keeps_peer_atc_hits() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sid_b))
            .unwrap();
        assert_eq!(iommu.resolve_ats(sid_a.raw(), ra.iova).unwrap().0, 0x2000);
        assert_eq!(iommu.resolve_ats(sid_b.raw(), rb.iova).unwrap().0, 0x4000);
        assert_eq!(iommu.atc_len(), 2);
        let hits_before = iommu.atc_hits();
        let dropped = iommu.invalidate(InvCmd::Tlbi { sid: Some(sid_a) }).unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(iommu.atc_len(), 1);
        assert_eq!(iommu.resolve_ats(sid_b.raw(), rb.iova).unwrap().0, 0x4000);
        assert_eq!(iommu.atc_hits(), hits_before + 1);
        assert_eq!(iommu.resolve_ats(sid_a.raw(), ra.iova).unwrap().0, 0x2000);
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x4000));
        let dropped_ste = iommu.invalidate(InvCmd::CfgSte { sid: sid_a }).unwrap();
        assert_eq!(dropped_ste, 1);
        assert_eq!(iommu.resolve_ats(sid_b.raw(), rb.iova).unwrap().0, 0x4000);
        assert_eq!(iommu.atc_hits(), hits_before + 2);
    }

    #[test]
    fn overlap_shared_map_table_full_is_max_maps_bound() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let mut pins_a = [PhysAddr(0); MAX_MAPS / 2];
        let mut pins_b = [PhysAddr(0); MAX_MAPS / 2];
        for i in 0..(MAX_MAPS / 2) {
            let pa_a = PhysAddr(0x1000 + (i as u64) * 0x2000);
            let pa_b = PhysAddr(0x10_0000 + (i as u64) * 0x2000);
            pins_a[i] = iommu
                .map(&a, MapRequest::pin_accel(pa_a, 0x1000, sid_a))
                .unwrap()
                .iova;
            pins_b[i] = iommu
                .map(&b, MapRequest::pin_accel(pa_b, 0x1000, sid_b))
                .unwrap()
                .iova;
        }
        assert_eq!(iommu.len(), MAX_MAPS);
        assert_eq!(
            iommu.map(
                &a,
                MapRequest::pin_accel(PhysAddr(0x20_0000), 0x1000, sid_a)
            ),
            Err(MapError::TableFull)
        );
        assert_eq!(
            iommu.map(
                &b,
                MapRequest::pin_accel(PhysAddr(0x30_0000), 0x1000, sid_b)
            ),
            Err(MapError::TableFull)
        );
        assert_eq!(iommu.walk(sid_a, pins_a[0]).unwrap().pa, PhysAddr(0x1000));
        assert_eq!(
            iommu.walk(sid_b, pins_b[0]).unwrap().pa,
            PhysAddr(0x10_0000)
        );
        iommu.unmap(&a, pins_a[0]).unwrap();
        let reused = iommu
            .map(
                &b,
                MapRequest::pin_accel(PhysAddr(0x30_0000), 0x1000, sid_b),
            )
            .unwrap();
        assert_eq!(
            iommu.walk(sid_b, reused.iova).unwrap().pa,
            PhysAddr(0x30_0000)
        );
        assert_eq!(
            iommu.walk(sid_b, pins_b[0]).unwrap().pa,
            PhysAddr(0x10_0000)
        );
        assert_eq!(iommu.walk(sid_a, pins_a[1]).unwrap().pa, PhysAddr(0x3000));
    }

    #[test]
    fn overlap_shared_ste_table_full_is_max_stes_bound() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let c = overlap_cap(3, 3);
        let mut sids_a = [StreamId(0); SID_BUDGET_PER_TENANT];
        let mut sids_b = [StreamId(0); SID_BUDGET_PER_TENANT];
        for i in 0..SID_BUDGET_PER_TENANT {
            sids_a[i] = StreamId::accel(ChipletId(0), TileId(i as u16), 1);
            sids_b[i] = StreamId::accel(ChipletId(1), TileId(i as u16), 1);
            iommu.bind_stream(&a, sids_a[i]).unwrap();
            iommu.bind_stream(&b, sids_b[i]).unwrap();
        }
        assert_eq!(iommu.ste_count(), MAX_STES);
        assert_eq!(
            iommu.bind_stream(&c, StreamId::accel(ChipletId(2), TileId(0), 1)),
            Err(MapError::TableFull)
        );
        let ra = iommu
            .map(
                &a,
                MapRequest::pin_accel(PhysAddr(0x2000), 0x1000, sids_a[0]),
            )
            .unwrap();
        let rb = iommu
            .map(
                &b,
                MapRequest::pin_accel(PhysAddr(0x4000), 0x1000, sids_b[0]),
            )
            .unwrap();
        assert_eq!(iommu.walk(sids_a[0], ra.iova).unwrap().pa, PhysAddr(0x2000));
        assert_eq!(iommu.walk(sids_b[0], rb.iova).unwrap().pa, PhysAddr(0x4000));
        iommu.flr(sids_a[0]).unwrap();
        iommu
            .bind_stream(&c, StreamId::accel(ChipletId(2), TileId(0), 1))
            .unwrap();
        assert_eq!(iommu.walk(sids_b[0], rb.iova).unwrap().pa, PhysAddr(0x4000));
        assert_eq!(iommu.ste_count(), MAX_STES);
    }

    #[test]
    fn overlap_atc_eviction_does_not_corrupt_peer_walks() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        let mut pins_a = [PhysAddr(0); MAX_MAPS / 2];
        let mut pins_b = [PhysAddr(0); MAX_MAPS / 2];
        for i in 0..(MAX_MAPS / 2) {
            pins_a[i] = iommu
                .map(
                    &a,
                    MapRequest::pin_accel(PhysAddr(0x1000 + (i as u64) * 0x2000), 0x1000, sid_a),
                )
                .unwrap()
                .iova;
            pins_b[i] = iommu
                .map(
                    &b,
                    MapRequest::pin_accel(PhysAddr(0x10_0000 + (i as u64) * 0x2000), 0x1000, sid_b),
                )
                .unwrap()
                .iova;
        }
        for (iova_a, iova_b) in pins_a.iter().zip(pins_b.iter()) {
            iommu.resolve_ats(sid_a.raw(), *iova_a).unwrap();
            iommu.resolve_ats(sid_b.raw(), *iova_b).unwrap();
        }
        assert_eq!(iommu.atc_len(), MAX_ATC);
        iommu.unmap(&a, pins_a[0]).unwrap();
        let replacement = iommu
            .map(
                &a,
                MapRequest::pin_accel(PhysAddr(0x20_0000), 0x1000, sid_a),
            )
            .unwrap();
        assert_eq!(
            iommu.resolve_ats(sid_a.raw(), replacement.iova).unwrap().0,
            0x20_0000
        );
        assert_eq!(iommu.atc_len(), MAX_ATC);
        for (i, iova) in pins_a.iter().enumerate().skip(1) {
            assert_eq!(
                iommu.walk(sid_a, *iova).unwrap().pa,
                PhysAddr(0x1000 + (i as u64) * 0x2000)
            );
        }
        for (i, iova) in pins_b.iter().enumerate() {
            assert_eq!(
                iommu.walk(sid_b, *iova).unwrap().pa,
                PhysAddr(0x10_0000 + (i as u64) * 0x2000)
            );
            assert_eq!(
                iommu.resolve_result(sid_b.raw(), *iova, Some(TenantId(2))),
                Ok(PhysAddr(0x10_0000 + (i as u64) * 0x2000))
            );
        }
    }

    #[test]
    fn overlap_unbind_stage2_faults_only_owner_ste() {
        let mut iommu = IommuMap::new();
        let a = overlap_cap(1, 1);
        let b = overlap_cap(2, 2);
        let sid_a = overlap_sid(0, 2);
        let sid_b = overlap_sid(1, 3);
        iommu.bind_nested(&a, sid_a).unwrap();
        iommu.bind_nested(&b, sid_b).unwrap();
        let ra = iommu
            .map(&a, MapRequest::pin_accel(PhysAddr(0x5000), 0x1000, sid_a))
            .unwrap();
        let rb = iommu
            .map(&b, MapRequest::pin_accel(PhysAddr(0x7000), 0x1000, sid_b))
            .unwrap();
        assert_eq!(iommu.walk(sid_a, ra.iova).unwrap().pa, PhysAddr(0x5000));
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x7000));
        iommu.unbind_stage2(sid_a).unwrap();
        assert_eq!(iommu.walk(sid_a, ra.iova), Err(MapError::Stage2Fault));
        assert!(iommu.is_bound(sid_a));
        assert_eq!(iommu.walk(sid_b, rb.iova).unwrap().pa, PhysAddr(0x7000));
        assert_eq!(
            iommu.resolve_result(sid_b.raw(), rb.iova, Some(TenantId(2))),
            Ok(PhysAddr(0x7000))
        );
        assert_eq!(iommu.len(), 2);
    }
}
