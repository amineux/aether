//! Test the same bounded pin authority table used by kernel SYS_MAP/SYS_UNMAP.
#[path = "../../kernel/src/dma_pins.rs"]
mod dma_pins;
use aether_core::accel::SliceMem;
use aether_core::caps::{CapKind, CapRights, Capability};
use aether_core::iommu::MapRequest;
use aether_core::types::{PhysAddr, TenantId};
use aether_drivers::SoftNpuDevice;
use aether_hal::HalError;
use dma_pins::DmaPins;

fn cap(tenant: u32, rights: CapRights) -> Capability {
    Capability::new(CapKind::Memory, rights, 1, TenantId(tenant)).with_generation(1)
}
fn device(bytes: &mut [u8]) -> SoftNpuDevice<SliceMem<'_>> {
    SoftNpuDevice::new(SliceMem {
        base: PhysAddr(0),
        bytes,
    })
}

#[test]
fn every_tracked_pin_can_be_unmapped_without_authorizing_boot_or_interior_addresses() {
    for reverse in [false, true] {
        let mut bytes = [0u8; 1];
        let mut npu = device(&mut bytes);
        let owner = cap(1, CapRights::MEM_FULL);
        let boot = npu
            .map_with_cap(&owner, MapRequest::pin(PhysAddr(0x8000), 64))
            .unwrap();
        let mut pins = DmaPins::<2>::new();
        let a = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
        let b = pins
            .map(&mut npu, 0x1000, &owner, PhysAddr(4096), 64)
            .unwrap();
        for address in [boot, PhysAddr(a.0 + 4), PhysAddr(0)] {
            assert_eq!(pins.unmap(&mut npu, 0x1000, address), Err(HalError::Fault));
        }
        let [first, second] = if reverse { [b, a] } else { [a, b] };
        pins.unmap(&mut npu, 0x1000, first).unwrap();
        assert!(npu.iommu.resolve(first).is_none());
        assert!(npu.iommu.resolve(second).is_some());
        assert_eq!(pins.unmap(&mut npu, 0x1000, first), Err(HalError::Fault));
        pins.unmap(&mut npu, 0x1000, second).unwrap();
        assert!(pins.is_empty());
        assert!(
            npu.iommu.resolve(boot).is_some(),
            "boot pin remains separate"
        );
    }
}

#[test]
fn full_tracking_table_refuses_before_pinning_and_reuses_a_released_slot() {
    let mut bytes = [0u8; 1];
    let mut npu = device(&mut bytes);
    let owner = cap(1, CapRights::MEM_FULL);
    let mut pins = DmaPins::<2>::new();
    let a = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
    let b = pins
        .map(&mut npu, 0x1000, &owner, PhysAddr(4096), 64)
        .unwrap();
    assert_eq!(
        pins.map(&mut npu, 0x1000, &owner, PhysAddr(8192), 64),
        Err(HalError::Busy)
    );
    assert_eq!(npu.iommu.iter().count(), 2);
    assert!(npu.iommu.translate(PhysAddr(8192)).is_none());
    pins.unmap(&mut npu, 0x1000, a).unwrap();
    let c = pins
        .map(&mut npu, 0x1000, &owner, PhysAddr(8192), 64)
        .unwrap();
    assert_eq!(npu.iommu.iter().count(), 2);
    pins.unmap(&mut npu, 0x1000, b).unwrap();
    pins.unmap(&mut npu, 0x1000, c).unwrap();
    assert!(pins.is_empty());
    assert!(npu.iommu.is_empty());
}

#[test]
fn failed_maps_preserve_prior_pins_and_leave_capacity_for_retry() {
    let mut bytes = [0u8; 1];
    let mut npu = device(&mut bytes);
    let owner = cap(1, CapRights::MEM_FULL);
    let mut pins = DmaPins::<2>::new();
    let a = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
    assert_eq!(
        pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64),
        Err(HalError::BadArg)
    );
    assert_eq!(
        pins.map(
            &mut npu,
            0x1000,
            &cap(1, CapRights(CapRights::READ)),
            PhysAddr(4096),
            64
        ),
        Err(HalError::NoMemoryCap)
    );
    assert_eq!(
        pins.map(
            &mut npu,
            0x1000,
            &cap(2, CapRights::MEM_FULL),
            PhysAddr(4096),
            64
        ),
        Err(HalError::Fault)
    );
    assert_eq!(npu.iommu.iter().count(), 1);
    let b = pins
        .map(&mut npu, 0x1000, &owner, PhysAddr(4096), 64)
        .unwrap();
    pins.unmap(&mut npu, 0x1000, a).unwrap();
    pins.unmap(&mut npu, 0x1000, b).unwrap();
    assert!(pins.is_empty());
}

#[test]
fn refused_device_unmap_keeps_authority_for_a_corrected_retry() {
    let mut bytes = [0u8; 1];
    let mut npu = device(&mut bytes);
    let mut pins = DmaPins::<2>::new();
    let a = pins
        .map(
            &mut npu,
            0x1000,
            &cap(1, CapRights::MEM_FULL),
            PhysAddr(0),
            64,
        )
        .unwrap();
    // Explicit public-table replacement fault control, not ordinary unmap/map.
    let saved = core::mem::replace(&mut npu.iommu, aether_core::iommu::IommuMap::new());
    assert_eq!(pins.unmap(&mut npu, 0x1000, a), Err(HalError::Fault));
    assert!(!pins.is_empty());
    npu.iommu = saved;
    pins.unmap(&mut npu, 0x1000, a).unwrap();
    assert!(pins.is_empty());
}

#[test]
fn one_address_space_cannot_consume_another_spaces_pin_authority() {
    let mut bytes = [0u8; 1];
    let mut npu = device(&mut bytes);
    // Same tenant and same capability: the address-space check is additional
    // to the existing tenant check, and cannot rely on differing cap rights.
    let owner = cap(1, CapRights::MEM_FULL);
    let mut pins = DmaPins::<2>::new();
    let a = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
    let b = pins
        .map(&mut npu, 0x2000, &owner, PhysAddr(4096), 64)
        .unwrap();
    assert_eq!(pins.unmap(&mut npu, 0x2000, a), Err(HalError::Fault));
    assert_eq!(pins.unmap(&mut npu, 0x1000, b), Err(HalError::Fault));
    assert_eq!(npu.iommu.iter().count(), 2);
    assert!(npu.iommu.resolve(a).is_some());
    assert!(npu.iommu.resolve(b).is_some());
    pins.unmap(&mut npu, 0x1000, a).unwrap();
    assert!(npu.iommu.resolve(b).is_some());
    pins.unmap(&mut npu, 0x2000, b).unwrap();
    assert!(pins.is_empty());
}

#[test]
fn submitted_dma_pin_survives_until_its_completion_is_consumed() {
    use aether_core::accel::AccelJobDesc;
    use aether_hal::AccelDevice;
    let mut bytes = [0u8; 64];
    bytes[..4].copy_from_slice(&3i32.to_le_bytes());
    bytes[16..20].copy_from_slice(&7i32.to_le_bytes());
    let mut npu = device(&mut bytes);
    let owner = cap(1, CapRights::MEM_FULL);
    let mut pins = DmaPins::<1>::new();
    let pin = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
    let job = AccelJobDesc::matmul_i32(1, 1, 1, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1);
    npu.submit(&job).unwrap();
    assert_eq!(pins.unmap(&mut npu, 0x1000, pin), Err(HalError::Busy));
    assert!(!pins.is_empty());
    assert_eq!(npu.iommu.resolve(pin), Some(PhysAddr(0)));
    assert_eq!(npu.service().unwrap().status, 0);
    // Device execution finished, but driver retirement is still outstanding.
    assert_eq!(pins.unmap(&mut npu, 0x1000, pin), Err(HalError::Busy));
    assert_eq!(npu.poll().unwrap().status, 0);
    pins.unmap(&mut npu, 0x1000, pin).unwrap();
    assert!(pins.is_empty());
    assert!(npu.iommu.is_empty());
    assert_eq!(
        i32::from_le_bytes(npu.mem.bytes[32..36].try_into().unwrap()),
        21
    );
}

#[test]
fn taken_work_blocks_unmap_even_when_notification_flags_are_clear() {
    use aether_core::accel::{AccelJobDesc, Completion};
    use aether_hal::AccelDevice;
    let mut bytes = [0u8; 64];
    let mut npu = device(&mut bytes);
    let owner = cap(1, CapRights::MEM_FULL);
    let pin = npu
        .map_with_cap(&owner, MapRequest::pin(PhysAddr(0), 64))
        .unwrap();
    npu.submit(&AccelJobDesc::matmul_i32(
        1,
        1,
        1,
        PhysAddr(0),
        PhysAddr(16),
        PhysAddr(32),
        1,
    ))
    .unwrap();
    let (token, _) = npu.mmio.device_take_avail().unwrap();
    assert!(!npu.doorbell_pending());
    assert!(!npu.irq_pending());
    assert_eq!(npu.unmap_with_cap(&owner, pin), Err(HalError::Busy));
    assert!(npu.iommu.resolve(pin).is_some());
    npu.mmio.device_complete(
        token,
        Completion {
            job_seq: 1,
            status: 0,
            cycles: 0,
        },
    );
    assert_eq!(npu.unmap_with_cap(&owner, pin), Err(HalError::Busy));
    npu.poll().unwrap();
    npu.unmap_with_cap(&owner, pin).unwrap();
}

#[test]
fn every_queued_completion_must_retire_before_unmap_can_retry() {
    use aether_core::accel::{AccelJobDesc, AccelOp};
    use aether_hal::AccelDevice;
    let mut bytes = [0u8; 64];
    let mut npu = device(&mut bytes);
    let owner = cap(1, CapRights::MEM_FULL);
    let mut pins = DmaPins::<1>::new();
    let pin = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
    let mut nop = AccelJobDesc::matmul_i32(1, 1, 1, PhysAddr(0), PhysAddr(0), PhysAddr(0), 1);
    nop.op = AccelOp::Nop;
    for _ in 0..2 {
        npu.submit(&nop).unwrap();
    }
    for _ in 0..2 {
        assert_eq!(npu.service().unwrap().status, 0);
    }
    npu.poll().unwrap();
    assert_eq!(pins.unmap(&mut npu, 0x1000, pin), Err(HalError::Busy));
    assert!(!pins.is_empty());
    npu.poll().unwrap();
    pins.unmap(&mut npu, 0x1000, pin).unwrap();
    assert!(pins.is_empty());
}

#[test]
fn failed_dma_job_keeps_pin_until_error_completion_is_consumed() {
    use aether_core::accel::AccelJobDesc;
    use aether_hal::AccelDevice;
    let mut bytes = [0u8; 64];
    let mut npu = device(&mut bytes);
    let owner = cap(1, CapRights::MEM_FULL);
    let mut pins = DmaPins::<1>::new();
    let pin = pins.map(&mut npu, 0x1000, &owner, PhysAddr(0), 64).unwrap();
    let bad = AccelJobDesc::matmul_i32(1, 1, 1, PhysAddr(4096), PhysAddr(16), PhysAddr(32), 1);
    npu.submit(&bad).unwrap();
    assert_eq!(npu.service().unwrap().status, -2);
    assert_eq!(pins.unmap(&mut npu, 0x1000, pin), Err(HalError::Busy));
    assert_eq!(npu.poll().unwrap().status, -2);
    pins.unmap(&mut npu, 0x1000, pin).unwrap();
    assert!(pins.is_empty());
}
