//! Software NPU tile bound to the VirtIO-Accel MMIO virtqueue.
//!
//! SpecForge Y1H1 path B: this is the canonical demo behind the
//! in-kernel BAR. The kernel driver talks the MMIO + virtqueue ABI
//! (`submit` kicks the doorbell; `poll` reads the used ring). SoftNPU
//! is the device-side executor: [`SoftNpuDevice::service`] drains the
//! avail ring on IRQ (x86 LAPIC self-IPI / RISC-V PLIC / aarch64 GIC SPI
//! doorbell). Stock `make qemu` does not need a custom QEMU
//! device. Path A (`qemu/aether_accel.c`) is optional.

use aether_core::accel::{AccelError, AccelJobDesc, Completion, DmaView, SoftNpu};
use aether_core::caps::Capability;
use aether_core::fence::{Fence, FenceId, Timeline};
use aether_core::iommu::{IommuMap, MapError, MapRequest, StreamId, DEFAULT_STREAM};
use aether_core::partition::PartitionError;
use aether_core::types::{PhysAddr, TenantId};
use aether_core::window::{MappedWindow, TypedWindow};
use aether_hal::{AccelDevice, AccelInfo, HalError, ACCEL_BACKEND_VIRTIO_SOFTNPU};

use crate::mmio::AccelMmio;

/// Kernel CPU view of guest RAM after Soft SMMU resolve.
///
/// On x86 this is the higher-half alias (`KERNEL_VMA + PA`), not the
/// trampoline identity map. RISC-V / aarch64 still use PA=VA (their
/// kernel map *is* identity). SoftNPU must resolve IOVAs first —
/// this view never treats a Soft-SMMU IOVA as a load address.
pub struct KernelDma;

/// PA=VA DMA. Host tests and RISC-V / aarch64 kernel maps.
/// x86 SoftNPU uses [`KernelDma`] (HH) so identity 4 GiB can come down.
pub struct IdentityDma;

fn dma_kva(pa: u64) -> Result<u64, AccelError> {
    #[cfg(target_arch = "x86_64")]
    {
        aether_core::phys_to_kva(pa).ok_or(AccelError::Overflow)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        Ok(pa)
    }
}

macro_rules! impl_pa_dma {
    ($ty:ty, $va:ident) => {
        impl DmaView for $ty {
            fn load_i32(&self, addr: PhysAddr) -> Result<i32, AccelError> {
                let p = $va(addr.0)? as *const i32;
                // SAFETY: caller mapped + owns the arena (cap + Soft SMMU).
                Ok(unsafe { core::ptr::read_volatile(p) })
            }
            fn store_i32(&mut self, addr: PhysAddr, val: i32) -> Result<(), AccelError> {
                let p = $va(addr.0)? as *mut i32;
                unsafe { core::ptr::write_volatile(p, val) };
                Ok(())
            }
            fn load_u16(&self, addr: PhysAddr) -> Result<u16, AccelError> {
                let p = $va(addr.0)? as *const u16;
                Ok(unsafe { core::ptr::read_volatile(p) })
            }
            fn store_u16(&mut self, addr: PhysAddr, val: u16) -> Result<(), AccelError> {
                let p = $va(addr.0)? as *mut u16;
                unsafe { core::ptr::write_volatile(p, val) };
                Ok(())
            }
        }
    };
}

fn identity_va(pa: u64) -> Result<u64, AccelError> {
    Ok(pa)
}

impl_pa_dma!(KernelDma, dma_kva);
impl_pa_dma!(IdentityDma, identity_va);

/// DMA through a caller-provided buffer (demo / tests).
pub struct FnDma<L, S>
where
    L: Fn(PhysAddr) -> i32,
    S: FnMut(PhysAddr, i32),
{
    pub load: L,
    pub store: S,
}

impl<L, S> DmaView for FnDma<L, S>
where
    L: Fn(PhysAddr) -> i32,
    S: FnMut(PhysAddr, i32),
{
    fn load_i32(&self, addr: PhysAddr) -> Result<i32, aether_core::accel::AccelError> {
        Ok((self.load)(addr))
    }
    fn store_i32(
        &mut self,
        addr: PhysAddr,
        val: i32,
    ) -> Result<(), aether_core::accel::AccelError> {
        (self.store)(addr, val);
        Ok(())
    }
}

pub struct SoftNpuDevice<M: DmaView> {
    pub info: AccelInfo,
    pub mmio: AccelMmio,
    pub npu: SoftNpu,
    pub mem: M,
    pub iommu: IommuMap,
    last_fence: Option<u64>,
    fence_done: bool,
}

impl<M: DmaView> SoftNpuDevice<M> {
    pub fn new(mem: M) -> Self {
        Self {
            info: AccelInfo {
                vendor: 0xAE7E,
                device: 0x0001,
                n_queues: 1,
                max_wave: 64,
                backend: ACCEL_BACKEND_VIRTIO_SOFTNPU,
                sm_count: 0,
                wq_count: 0,
            },
            mmio: AccelMmio::new(),
            npu: SoftNpu::new(),
            mem,
            iommu: IommuMap::new(),
            last_fence: None,
            fence_done: false,
        }
    }

    /// Fence id retired by the last used-ring IRQ, if the job named one.
    pub fn completed_fence(&self) -> Option<u64> {
        if self.fence_done {
            self.last_fence
        } else {
            None
        }
    }

    /// Retire the IRQ seq into a CP-shaped [`Timeline`].
    pub fn retire_into(&self, timeline: &mut Timeline) -> Result<Option<Fence>, PartitionError> {
        match self.completed_fence() {
            Some(id) => timeline.complete(FenceId(id)).map(Some),
            None => Ok(None),
        }
    }

    /// Authorize + pin through the software IOMMU, then program the device.
    pub fn map_with_cap(
        &mut self,
        cap: &Capability,
        req: MapRequest,
    ) -> Result<PhysAddr, HalError> {
        let region = self.iommu.map(cap, req).map_err(map_hal_error)?;
        Ok(region.iova)
    }

    /// Tenant-checked unmap (Memory+MAP). Another tenant's pin is refused
    /// (`HalError::Fault`) and left mapped. All pins remain held while the
    /// software queue has submitted or unconsumed work (`HalError::Busy`).
    /// Dropping the last pin on a stream unbinds that CD so a later tenant
    /// can bind the same SoftNPU stream.
    pub fn unmap_with_cap(&mut self, cap: &Capability, iova: PhysAddr) -> Result<(), HalError> {
        if !self.mmio.queue_idle() {
            return Err(HalError::Busy);
        }
        let region = self.iommu.unmap(cap, iova).map_err(map_hal_error)?;
        let still_pinned = self
            .iommu
            .iter()
            .any(|pin| pin.stream_id == region.stream_id);
        if !still_pinned {
            let _ = self.iommu.unbind_cd(StreamId::from_raw(region.stream_id));
        }
        Ok(())
    }

    /// Pin a typed window (SID + Memory+MAP). Not a CXL.mem decoder.
    pub fn map_window_with_cap(
        &mut self,
        cap: &Capability,
        win: TypedWindow,
    ) -> Result<MappedWindow, HalError> {
        self.iommu.map_window(cap, win).map_err(map_hal_error)
    }

    /// Resolve one complete operand on its bound stream (IOVAs are disjoint).
    /// A single guest-PA base is safe only if the entire span is contiguous.
    /// The job tenant must own the stream; a foreign tenant is refused.
    fn dma_guest_pa(&self, addr: PhysAddr, len: u64, tenant: TenantId) -> Option<PhysAddr> {
        let sid = self.iommu.region_at_iova(addr)?.stream_id;
        self.iommu.resolve_range(sid, addr, len, Some(tenant)).ok()
    }

    /// Pin owner for a submit operand: IOVA first, then the default-stream
    /// guest PA, then any other bound stream that holds that guest PA.
    fn pin_tenant_for_operand(&self, addr: PhysAddr) -> Option<TenantId> {
        if let Some(region) = self.iommu.region_at_iova(addr) {
            return Some(region.tenant);
        }
        if let Some(iova) = self.iommu.translate_stream(DEFAULT_STREAM, addr) {
            return self.iommu.region_at_iova(iova).map(|region| region.tenant);
        }
        self.iommu.iter().find_map(|region| {
            let start = region.guest_pa.0;
            let end = start.saturating_add(region.len);
            (addr.0 >= start && addr.0 < end).then_some(region.tenant)
        })
    }

    /// Foreign-tenant operands are refused before the avail ring or doorbell.
    fn refuse_foreign_operands(&self, job: &AccelJobDesc) -> Result<(), HalError> {
        if self.iommu.is_empty() {
            return Ok(());
        }
        let Ok(spans) = job.dma_spans() else {
            return Ok(());
        };
        let tenant = TenantId(job.tenant);
        for span in spans.into_iter().flatten() {
            if self
                .pin_tenant_for_operand(span.base)
                .is_some_and(|owner| owner != tenant)
            {
                return Err(HalError::Fault);
            }
        }
        Ok(())
    }

    fn job_to_iova(&self, job: &AccelJobDesc) -> AccelJobDesc {
        let mut wired = *job;
        if self.iommu.is_empty() {
            return wired;
        }
        // Invalid descriptors still complete asynchronously with status -2.
        let Ok(spans) = job.dma_spans() else {
            return wired;
        };
        for (address, span) in [&mut wired.a, &mut wired.b, &mut wired.c, &mut wired.bias]
            .into_iter()
            .zip(spans)
        {
            if span.is_some() {
                if let Some(iova) = self.iommu.translate_stream(DEFAULT_STREAM, *address) {
                    *address = iova;
                }
            }
        }
        wired
    }

    fn job_from_iova(&self, job: AccelJobDesc) -> Option<AccelJobDesc> {
        // An empty table never authorizes identity DMA. Nop has no spans,
        // so it remains legal without pins; every data operand must resolve.
        let spans = job.dma_spans().ok()?;
        let tenant = TenantId(job.tenant);
        let mut pa = job;
        for (address, span) in [&mut pa.a, &mut pa.b, &mut pa.c, &mut pa.bias]
            .into_iter()
            .zip(spans)
        {
            if let Some(span) = span {
                *address = self.dma_guest_pa(span.base, span.len, tenant)?;
            }
        }
        Some(pa)
    }

    pub fn doorbell_pending(&self) -> bool {
        self.mmio.doorbell_pending()
    }

    pub fn irq_pending(&self) -> bool {
        self.mmio.irq_pending()
    }

    /// Device-side: drain one kicked job into SoftNPU and raise used-ring IRQ.
    /// Avail-ring addresses are Soft-SMMU IOVAs. Preflight every full operand
    /// before DMA; short or discontinuous spans complete with status -2.
    pub fn service(&mut self) -> Option<Completion> {
        let (token, job) = self.mmio.device_take_avail()?;
        let fence_id = job.fence_id;
        self.fence_done = false;
        self.last_fence = if fence_id != 0 { Some(fence_id) } else { None };
        let Some(job) = self.job_from_iova(job) else {
            let cpl = Completion {
                job_seq: self.npu.seq,
                status: -2,
                cycles: 0,
            };
            self.mmio.device_complete(token, cpl);
            return Some(self.note_fence(fence_id, cpl));
        };
        match self.npu.execute(&job, &mut self.mem) {
            Ok(cpl) => {
                self.mmio.device_complete(token, cpl);
                Some(self.note_fence(job.fence_id, cpl))
            }
            Err(_) => {
                let cpl = Completion {
                    job_seq: self.npu.seq,
                    status: -1,
                    cycles: 0,
                };
                self.mmio.device_complete(token, cpl);
                Some(self.note_fence(job.fence_id, cpl))
            }
        }
    }

    fn note_fence(&mut self, fence_id: u64, cpl: Completion) -> Completion {
        if fence_id != 0 {
            self.last_fence = Some(fence_id);
            self.fence_done = true;
        }
        cpl
    }
}

fn map_hal_error(e: MapError) -> HalError {
    match e {
        MapError::NoMemoryCap => HalError::NoMemoryCap,
        MapError::BadRange | MapError::Overlap => HalError::BadArg,
        MapError::TableFull => HalError::Busy,
        MapError::NotMapped
        | MapError::CrossTenant
        | MapError::WrongStream
        | MapError::StreamAbort
        | MapError::Stage2Fault
        | MapError::SubmitSid => HalError::Fault,
        MapError::SidBudget => HalError::Busy,
    }
}

impl<M: DmaView> AccelDevice for SoftNpuDevice<M> {
    fn probe(&mut self) -> Result<AccelInfo, HalError> {
        if !self.mmio.negotiate() {
            return Err(HalError::NotFound);
        }
        Ok(self.info)
    }

    fn submit(&mut self, job: &AccelJobDesc) -> Result<u32, HalError> {
        self.refuse_foreign_operands(job)?;
        let wired = self.job_to_iova(job);
        let token = self
            .mmio
            .driver_submit(&wired)
            .map_err(|_| HalError::Busy)?;
        // Refusal must not erase the fence of already completed work.
        self.fence_done = false;
        self.last_fence = if job.fence_id != 0 {
            Some(job.fence_id)
        } else {
            None
        };
        Ok(token)
    }

    fn poll(&mut self) -> Option<Completion> {
        self.mmio.driver_poll_used()
    }

    fn map(&mut self, req: MapRequest) -> Result<PhysAddr, HalError> {
        // Device pin without a cap is refused. Use [`Self::map_with_cap`].
        let _ = req;
        Err(HalError::NoMemoryCap)
    }

    fn unmap(&mut self, iova: PhysAddr) -> Result<(), HalError> {
        // Tenant-less unmap is refused (issue #161). Use [`Self::unmap_with_cap`].
        let _ = iova;
        Err(HalError::NoMemoryCap)
    }

    fn translate(&self, guest_pa: PhysAddr) -> Option<PhysAddr> {
        self.iommu.translate(guest_pa)
    }

    fn translate_stream(&self, stream_id: u32, guest_pa: PhysAddr) -> Option<PhysAddr> {
        self.iommu.translate_stream(stream_id, guest_pa)
    }

    fn name(&self) -> &'static str {
        "softnpu+virtio-accel-mmio"
    }
}

/// Host red-team report for AccelDevice probe NotFound refuse.
///
/// Sell line `[redteam] attack=accel-not-found` — existing
/// [`SoftNpuDevice::probe`] only. When VirtIO-Accel MMIO negotiate fails
/// (bad magic / bad qsize) → [`HalError::NotFound`]. A fresh BAR still
/// probes. **Not** BadOp / BadShape / UnsupportedDType / NoMemoryCap;
/// software SoftNpu + frozen MMIO only; no new SoftNPU opcodes; not BAR0
/// productization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccelNotFoundReport {
    /// Fresh SoftNpuDevice probe admits.
    pub probe_ok: bool,
    /// Corrupted REG_MAGIC → `HalError::NotFound`.
    pub bad_magic_refused: bool,
    /// Corrupted REG_QSIZE → `HalError::NotFound`.
    pub bad_qsize_refused: bool,
}

impl AccelNotFoundReport {
    pub fn all_ok(&self) -> bool {
        self.probe_ok && self.bad_magic_refused && self.bad_qsize_refused
    }
}

/// SoftNpuDevice probe with failed MMIO negotiate → [`HalError::NotFound`].
/// Hits the existing `if !self.mmio.negotiate()` refuse; no new opcodes.
pub fn run_accel_not_found_demo() -> AccelNotFoundReport {
    use crate::mmio::{REG_MAGIC, REG_QSIZE};

    let mut ok = SoftNpuDevice::new(IdentityDma);
    let probe_ok = ok.probe().is_ok();

    let mut bad_magic = SoftNpuDevice::new(IdentityDma);
    bad_magic.mmio.write_u32(REG_MAGIC, 0);
    let bad_magic_refused = bad_magic.probe() == Err(HalError::NotFound);

    let mut bad_qsize = SoftNpuDevice::new(IdentityDma);
    bad_qsize.mmio.write_u32(REG_QSIZE, 3);
    let bad_qsize_refused = bad_qsize.probe() == Err(HalError::NotFound);

    AccelNotFoundReport {
        probe_ok,
        bad_magic_refused,
        bad_qsize_refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::accel::SliceMem;
    use aether_core::caps::{CapKind, CapRights, Capability};
    use aether_core::types::TenantId;
    use aether_hal::AccelDevice;

    fn mem_cap() -> Capability {
        Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1)).with_generation(1)
    }

    #[test]
    fn accel_not_found_demo_all_ok() {
        let r = run_accel_not_found_demo();
        assert!(r.probe_ok, "fresh SoftNpuDevice probe admits: {r:?}");
        assert!(r.bad_magic_refused, "bad magic → HalError::NotFound");
        assert!(r.bad_qsize_refused, "bad qsize → HalError::NotFound");
        assert!(r.all_ok());
    }

    #[test]
    fn unmap_is_tenant_checked_and_hal_unmap_refused() {
        let mut backing = [0u8; 256];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        let cap_b = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 2, TenantId(2))
            .with_generation(1);
        let iova = dev
            .map_with_cap(&mem_cap(), MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        // Tenant-less HAL unmap no longer drops a pin (issue #161).
        assert_eq!(dev.unmap(iova).unwrap_err(), HalError::NoMemoryCap);
        // Tenant B cannot unmap tenant A's pin; A's translate still works.
        assert_eq!(
            dev.unmap_with_cap(&cap_b, iova).unwrap_err(),
            HalError::Fault
        );
        assert!(dev.translate(PhysAddr(16)).is_some());
        // Owner unmap works.
        dev.unmap_with_cap(&mem_cap(), iova).unwrap();
        assert!(dev.translate(PhysAddr(16)).is_none());
    }

    #[test]
    fn submit_kicks_doorbell_service_raises_irq() {
        let mut backing = [0u8; 256];
        for (i, v) in [1i32, 2, 3, 4].iter().enumerate() {
            backing[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [5i32, 6, 7, 8].iter().enumerate() {
            backing[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        assert!(dev.probe().is_ok());
        assert_eq!(
            dev.map(MapRequest::pin(PhysAddr(0), 256)).unwrap_err(),
            HalError::NoMemoryCap
        );
        let iova = dev
            .map_with_cap(&mem_cap(), MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        assert_ne!(iova.0, 0, "Soft SMMU IOVA is not identity");
        assert_eq!(dev.translate(PhysAddr(16)).unwrap().0, iova.0 + 16);
        assert_eq!(dev.iommu.resolve(PhysAddr(iova.0 + 16)).unwrap().0, 16);

        let job = AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        dev.submit(&job).unwrap();
        // Avail ring carries Soft-SMMU IOVAs, not guest PAs.
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&dev.mmio.as_bytes()[0x80 + 24..0x80 + 32]);
        assert_eq!(u64::from_le_bytes(raw), iova.0);
        assert!(dev.doorbell_pending());
        assert!(
            dev.poll().is_none(),
            "completions come from used ring / IRQ"
        );

        let serviced = dev.service().unwrap();
        assert_eq!(serviced.status, 0);
        assert!(dev.irq_pending());
        let c = dev.poll().unwrap();
        assert_eq!(c.status, 0);
        assert!(!dev.irq_pending());
        let out0 = i32::from_le_bytes(backing[32..36].try_into().unwrap());
        assert_eq!(out0, 19);
    }

    #[test]
    fn service_refuses_guest_pa_when_smmu_bound() {
        let mut backing = [0u8; 256];
        for (i, v) in [1i32, 2, 3, 4].iter().enumerate() {
            backing[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [5i32, 6, 7, 8].iter().enumerate() {
            backing[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        assert!(dev.probe().is_ok());
        let _ = dev
            .map_with_cap(&mem_cap(), MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        let job = AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        dev.submit(&job).unwrap();
        // Guest PA in the avail ring is not a Soft-SMMU IOVA.
        dev.mmio.poke_avail_a(0, 0);
        let serviced = dev.service().unwrap();
        assert_eq!(serviced.status, -2);
    }

    #[test]
    fn golden_mmio_trace_softnpu_submit_complete() {
        use crate::mmio::GOLDEN_SOFTNPU_SUBMIT_COMPLETE;

        let mut backing = [0u8; 256];
        for (i, v) in [1i32, 2, 3, 4].iter().enumerate() {
            backing[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [5i32, 6, 7, 8].iter().enumerate() {
            backing[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        dev.map_with_cap(&mem_cap(), MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        // Map does not poke the BAR; leave extra observers out of the
        // golden so the sequence is probe → submit → service → poll
        // against the frozen layout.
        assert!(dev.probe().is_ok());
        let job = AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        dev.submit(&job).unwrap();
        let serviced = dev.service().unwrap();
        assert_eq!(serviced.status, 0);
        assert_eq!(serviced.job_seq, 1);
        let c = dev.poll().unwrap();
        assert_eq!(c.status, 0);
        assert_eq!(c.cycles, 8);
        assert_eq!(
            dev.mmio.golden_cfg_trace().as_slice(),
            GOLDEN_SOFTNPU_SUBMIT_COMPLETE
        );
        let out0 = i32::from_le_bytes(backing[32..36].try_into().unwrap());
        assert_eq!(out0, 19);
    }

    #[test]
    fn used_ring_retires_partition_fence() {
        use aether_core::partition::{
            BlastRadius, PartitionId, PartitionProfile, QosBudget, SpatialSlice,
        };
        use aether_core::types::ChipletId;

        let mut backing = [0u8; 256];
        for (i, v) in [1i32, 2, 3, 4].iter().enumerate() {
            backing[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [5i32, 6, 7, 8].iter().enumerate() {
            backing[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let part = PartitionProfile::new(
            PartitionId(1),
            SpatialSlice::single_chiplet(ChipletId(0), 0b1, 0b1),
            QosBudget {
                bw_mbps: 100,
                credits: 2,
            },
            BlastRadius {
                max_nodes: 2,
                max_hops: 1,
            },
        );
        let mut timeline = Timeline::new(PartitionId(1));
        let fence = timeline.submit(&part, None).unwrap();
        let mut job = AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        job.fence_id = fence.id.0;

        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        dev.map_with_cap(&mem_cap(), MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        dev.submit(&job).unwrap();
        assert!(dev.completed_fence().is_none());
        dev.service().unwrap();
        assert_eq!(dev.completed_fence(), Some(fence.id.0));
        let done = dev.retire_into(&mut timeline).unwrap().unwrap();
        assert!(done.completed);
        assert!(timeline.wait(fence.id).unwrap().completed);
        assert_eq!(timeline.in_flight(), 0);
    }

    #[test]
    fn invalidate_does_not_break_softnpu_resolve() {
        use aether_core::iommu::InvCmd;

        let mut backing = [0u8; 256];
        for (i, v) in [1i32, 2, 3, 4].iter().enumerate() {
            backing[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [5i32, 6, 7, 8].iter().enumerate() {
            backing[16 + i * 4..16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        let iova = dev
            .map_with_cap(&mem_cap(), MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        let _ = dev.iommu.invalidate(InvCmd::All).unwrap();
        assert_eq!(dev.iommu.resolve(iova).unwrap().0, 0);
        let job = AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        dev.submit(&job).unwrap();
        let serviced = dev.service().unwrap();
        assert_eq!(serviced.status, 0);
        let out0 = i32::from_le_bytes(backing[32..36].try_into().unwrap());
        assert_eq!(out0, 19);
    }

    #[test]
    fn map_window_with_cap_pins_cxl_stub() {
        use aether_core::iommu::StreamId;
        use aether_core::types::{ChipletId, TileId};
        use aether_core::window::{TypedWindow, WindowKind};

        let mut backing = [0u8; 16];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        let sid = StreamId::accel(ChipletId(0), TileId(0), 0);
        let win = TypedWindow::new(
            PhysAddr(0xB000),
            0x1000,
            WindowKind::CxlMemStub,
            sid,
            TenantId(1),
        );
        assert_eq!(dev.map_window(win).unwrap_err(), HalError::NoMemoryCap);
        let mapped = dev.map_window_with_cap(&mem_cap(), win).unwrap();
        assert_ne!(mapped.region.iova.0, 0xB000);
        assert_eq!(
            dev.translate_stream(sid.raw(), PhysAddr(0xB400)).unwrap().0,
            mapped.region.iova.0 + 0x400
        );
    }

    fn tenant_cap(object: u32, tenant: u32) -> Capability {
        Capability::new(
            CapKind::Memory,
            CapRights::MEM_FULL,
            object,
            TenantId(tenant),
        )
        .with_generation(1)
    }

    fn fill_matmul(backing: &mut [u8], a_off: usize, b_off: usize) {
        for (i, v) in [1i32, 2, 3, 4].iter().enumerate() {
            backing[a_off + i * 4..a_off + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [5i32, 6, 7, 8].iter().enumerate() {
            backing[b_off + i * 4..b_off + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
    }

    fn c_word(backing: &[u8], off: usize) -> i32 {
        i32::from_le_bytes(backing[off..off + 4].try_into().unwrap())
    }

    #[test]
    fn foreign_tenant_map_on_bound_default_stream_is_refused_without_a_new_pin() {
        let mut backing = [0u8; 256];
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        let owner = tenant_cap(1, 1);
        let foreign = tenant_cap(2, 2);
        let iova = dev
            .map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        let len_before = dev.iommu.len();
        assert_eq!(
            dev.map_with_cap(&foreign, MapRequest::pin(PhysAddr(0), 256))
                .unwrap_err(),
            HalError::Fault
        );
        assert_eq!(dev.iommu.len(), len_before);
        assert_eq!(dev.translate(PhysAddr(0)), Some(iova));
        assert!(dev.iommu.is_bound(aether_core::iommu::StreamId::from_raw(
            aether_core::iommu::DEFAULT_STREAM
        )));
    }

    #[test]
    fn foreign_tenant_submit_of_owner_pas_is_refused_without_doorbell_or_dma() {
        let mut backing = [0u8; 256];
        fill_matmul(&mut backing, 0, 16);
        backing[32..48].fill(0);
        let owner = tenant_cap(1, 1);
        {
            let mem = SliceMem {
                base: PhysAddr(0),
                bytes: &mut backing,
            };
            let mut dev = SoftNpuDevice::new(mem);
            assert!(dev.probe().is_ok());
            dev.map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
                .unwrap();
            let foreign_job =
                AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 2);
            assert_eq!(dev.submit(&foreign_job).unwrap_err(), HalError::Fault);
            assert!(!dev.doorbell_pending());
            assert!(dev.service().is_none());
            assert!(dev.poll().is_none());
            let owner_job =
                AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
            dev.submit(&owner_job).unwrap();
            assert_eq!(dev.service().unwrap().status, 0);
            assert_eq!(dev.poll().unwrap().status, 0);
        }
        assert_eq!(c_word(&backing, 32), 19);
    }

    #[test]
    fn foreign_tenant_submit_of_owner_iovas_is_refused_without_dma() {
        let mut backing = [0u8; 256];
        fill_matmul(&mut backing, 0, 16);
        backing[32..48].fill(0);
        let owner = tenant_cap(1, 1);
        {
            let mem = SliceMem {
                base: PhysAddr(0),
                bytes: &mut backing,
            };
            let mut dev = SoftNpuDevice::new(mem);
            assert!(dev.probe().is_ok());
            let iova = dev
                .map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
                .unwrap();
            let stolen = AccelJobDesc::matmul_i32(
                2,
                2,
                2,
                iova,
                PhysAddr(iova.0 + 16),
                PhysAddr(iova.0 + 32),
                2,
            );
            assert_eq!(dev.submit(&stolen).unwrap_err(), HalError::Fault);
            assert!(!dev.doorbell_pending());
            assert_eq!(dev.iommu.len(), 1);
            assert_eq!(dev.translate(PhysAddr(0)), Some(iova));
        }
        assert_eq!(c_word(&backing, 32), 0);
    }

    #[test]
    fn poked_foreign_tenant_on_queued_iova_job_refuses_dma() {
        let mut backing = [0u8; 256];
        fill_matmul(&mut backing, 0, 16);
        backing[32..48].fill(0);
        let owner = tenant_cap(1, 1);
        {
            let mem = SliceMem {
                base: PhysAddr(0),
                bytes: &mut backing,
            };
            let mut dev = SoftNpuDevice::new(mem);
            assert!(dev.probe().is_ok());
            dev.map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
                .unwrap();
            let owner_job =
                AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
            dev.submit(&owner_job).unwrap();
            // Avail-ring tenant sits at wire offset 20. Submit already copied
            // IOVAs; rewrite only the tenant so service must re-check ownership.
            dev.mmio.write_u32(crate::mmio::AVAIL_BASE + 20, 2);
            let seq_before = dev.npu.seq;
            let refused = dev.service().unwrap();
            assert_eq!(refused.status, -2);
            assert_eq!(dev.npu.seq, seq_before);
            assert_eq!(dev.poll().unwrap().status, -2);
        }
        assert_eq!(c_word(&backing, 32), 0);
    }

    #[test]
    fn refused_foreign_map_and_submit_consume_neither_table_nor_queue_slots() {
        use crate::virtio_accel::VIRTQ_SIZE;

        let mut backing = [0u8; 256];
        fill_matmul(&mut backing, 0, 16);
        let owner = tenant_cap(1, 1);
        let foreign = tenant_cap(2, 2);
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        assert!(dev.probe().is_ok());
        dev.map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        for _ in 0..4 {
            assert_eq!(
                dev.map_with_cap(&foreign, MapRequest::pin(PhysAddr(0), 256))
                    .unwrap_err(),
                HalError::Fault
            );
            let foreign_job =
                AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 2);
            assert_eq!(dev.submit(&foreign_job).unwrap_err(), HalError::Fault);
        }
        assert_eq!(dev.iommu.len(), 1);
        assert!(!dev.doorbell_pending());
        let owner_job =
            AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        for i in 0..VIRTQ_SIZE {
            assert_eq!(dev.submit(&owner_job).unwrap(), i as u32);
        }
        assert_eq!(dev.submit(&owner_job).unwrap_err(), HalError::Busy);
        let foreign_job =
            AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 2);
        assert_eq!(dev.submit(&foreign_job).unwrap_err(), HalError::Fault);
        assert_eq!(dev.iommu.len(), 1);
    }

    #[test]
    fn owner_ring_saturation_does_not_drop_a_peer_window_pin() {
        use crate::virtio_accel::VIRTQ_SIZE;
        use aether_core::iommu::StreamId;
        use aether_core::types::{ChipletId, TileId};
        use aether_core::window::{TypedWindow, WindowKind};

        let mut backing = [0u8; 256];
        fill_matmul(&mut backing, 0, 16);
        let owner = tenant_cap(1, 1);
        let peer = tenant_cap(2, 2);
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        assert!(dev.probe().is_ok());
        let owner_iova = dev
            .map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        let peer_sid = StreamId::accel(ChipletId(0), TileId(1), 0);
        let peer_win = TypedWindow::new(
            PhysAddr(0xC000),
            0x1000,
            WindowKind::Hbm,
            peer_sid,
            TenantId(2),
        );
        let peer_map = dev.map_window_with_cap(&peer, peer_win).unwrap();
        let owner_job =
            AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        for _ in 0..VIRTQ_SIZE {
            dev.submit(&owner_job).unwrap();
        }
        assert_eq!(dev.submit(&owner_job).unwrap_err(), HalError::Busy);
        assert_eq!(
            dev.unmap_with_cap(&peer, owner_iova).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(
            dev.translate_stream(peer_sid.raw(), PhysAddr(0xC000)),
            Some(peer_map.region.iova)
        );
        for _ in 0..VIRTQ_SIZE {
            assert_eq!(dev.service().unwrap().status, 0);
        }
        for _ in 0..VIRTQ_SIZE {
            assert_eq!(dev.poll().unwrap().status, 0);
        }
        assert_eq!(
            dev.translate_stream(peer_sid.raw(), PhysAddr(0xC000)),
            Some(peer_map.region.iova)
        );
        assert_eq!(
            dev.unmap_with_cap(&peer, owner_iova).unwrap_err(),
            HalError::Fault
        );
        dev.unmap_with_cap(&owner, owner_iova).unwrap();
        assert_eq!(
            dev.translate_stream(peer_sid.raw(), PhysAddr(0xC000)),
            Some(peer_map.region.iova)
        );
        dev.unmap_with_cap(&peer, peer_map.region.iova).unwrap();
    }

    #[test]
    fn owner_teardown_releases_default_stream_so_peer_can_pin_and_run() {
        use aether_core::iommu::{StreamId, DEFAULT_STREAM};

        let mut backing = [0u8; 512];
        fill_matmul(&mut backing, 0, 16);
        fill_matmul(&mut backing, 256, 272);
        backing[32..48].fill(0);
        backing[288..304].fill(0);
        let owner = tenant_cap(1, 1);
        let peer = tenant_cap(2, 2);
        {
            let mem = SliceMem {
                base: PhysAddr(0),
                bytes: &mut backing,
            };
            let mut dev = SoftNpuDevice::new(mem);
            assert!(dev.probe().is_ok());
            let owner_iova = dev
                .map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
                .unwrap();
            let owner_job =
                AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
            dev.submit(&owner_job).unwrap();
            assert_eq!(dev.service().unwrap().status, 0);
            assert_eq!(dev.poll().unwrap().status, 0);
            dev.unmap_with_cap(&owner, owner_iova).unwrap();
            assert!(!dev.iommu.is_bound(StreamId::from_raw(DEFAULT_STREAM)));
            assert!(dev.iommu.is_empty());
            let peer_iova = dev
                .map_with_cap(&peer, MapRequest::pin(PhysAddr(256), 256))
                .unwrap();
            let peer_job =
                AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(256), PhysAddr(272), PhysAddr(288), 2);
            dev.submit(&peer_job).unwrap();
            assert_eq!(dev.service().unwrap().status, 0);
            assert_eq!(dev.poll().unwrap().status, 0);
            assert_eq!(dev.translate(PhysAddr(256)), Some(peer_iova));
            assert!(dev.translate(PhysAddr(0)).is_none());
        }
        assert_eq!(c_word(&backing, 32), 19);
        assert_eq!(c_word(&backing, 288), 19);
    }

    #[test]
    fn zero_length_and_overflow_maps_leave_the_table_empty() {
        use aether_core::iommu::StreamId;
        use aether_core::types::{ChipletId, TileId};
        use aether_core::window::{TypedWindow, WindowKind};

        let mut backing = [0u8; 16];
        let owner = tenant_cap(1, 1);
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        assert_eq!(
            dev.map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 0))
                .unwrap_err(),
            HalError::BadArg
        );
        assert_eq!(
            dev.map_with_cap(&owner, MapRequest::pin(PhysAddr(u64::MAX - 8), 16))
                .unwrap_err(),
            HalError::BadArg
        );
        let sid = StreamId::accel(ChipletId(0), TileId(0), 0);
        let overflow = TypedWindow::new(
            PhysAddr(u64::MAX - 8),
            16,
            WindowKind::Dram,
            sid,
            TenantId(1),
        );
        assert_eq!(
            dev.map_window_with_cap(&owner, overflow).unwrap_err(),
            HalError::BadArg
        );
        let zero = TypedWindow::new(PhysAddr(0), 0, WindowKind::Dram, sid, TenantId(1));
        assert_eq!(
            dev.map_window_with_cap(&owner, zero).unwrap_err(),
            HalError::BadArg
        );
        assert!(dev.iommu.is_empty());
        assert_eq!(dev.iommu.ste_count(), 0);
        assert!(!dev.doorbell_pending());
    }

    #[test]
    fn foreign_unmap_while_busy_or_idle_leaves_the_owner_pin() {
        let mut backing = [0u8; 256];
        fill_matmul(&mut backing, 0, 16);
        let owner = tenant_cap(1, 1);
        let foreign = tenant_cap(2, 2);
        let mem = SliceMem {
            base: PhysAddr(0),
            bytes: &mut backing,
        };
        let mut dev = SoftNpuDevice::new(mem);
        assert!(dev.probe().is_ok());
        let iova = dev
            .map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 256))
            .unwrap();
        let job = AccelJobDesc::matmul_i32(2, 2, 2, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
        dev.submit(&job).unwrap();
        assert_eq!(
            dev.unmap_with_cap(&foreign, iova).unwrap_err(),
            HalError::Busy
        );
        assert_eq!(dev.translate(PhysAddr(0)), Some(iova));
        assert_eq!(dev.service().unwrap().status, 0);
        assert_eq!(dev.poll().unwrap().status, 0);
        assert_eq!(
            dev.unmap_with_cap(&foreign, iova).unwrap_err(),
            HalError::Fault
        );
        assert_eq!(dev.translate(PhysAddr(16)), Some(PhysAddr(iova.0 + 16)));
        dev.unmap_with_cap(&owner, iova).unwrap();
        assert!(dev.translate(PhysAddr(0)).is_none());
    }
}
