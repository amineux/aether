//! Exercise the actual MMIO ring and SoftNPU driver completion lifetime.
use aether_core::accel::{AccelJobDesc, AccelOp, Completion, SliceMem};
use aether_core::types::PhysAddr;
use aether_drivers::mmio::AccelMmio;
use aether_drivers::SoftNpuDevice;
use aether_hal::{AccelDevice, HalError};

fn job(seq: u32) -> AccelJobDesc {
    AccelJobDesc::matmul_i32(seq, 1, 1, PhysAddr(0), PhysAddr(16), PhysAddr(32), 1)
}

#[test]
fn unread_completions_hold_capacity_and_survive_a_wrapped_slot_reuse() {
    for status in [0, -2] {
        let mut ring = AccelMmio::new();
        for seq in 1..=8 {
            assert_eq!(ring.driver_submit(&job(seq)), Ok(seq - 1));
            let (token, got) = ring.device_take_avail().unwrap();
            assert_eq!(u32::from(got.m), seq);
            ring.device_complete(
                token,
                Completion {
                    job_seq: seq,
                    status,
                    cycles: seq,
                },
            );
        }
        let before = ring.as_bytes().to_vec();
        assert!(
            ring.driver_submit(&job(9)).is_err(),
            "unread used entries still occupy the ring"
        );
        assert_eq!(ring.as_bytes(), before);
        assert!(!ring.queue_idle());
        assert_eq!(ring.driver_poll_used().unwrap().job_seq, 1);
        assert_eq!(ring.driver_submit(&job(9)), Ok(8));
        let (token, got) = ring.device_take_avail().unwrap();
        assert_eq!(got.m, 9);
        ring.device_complete(
            token,
            Completion {
                job_seq: 9,
                status,
                cycles: 9,
            },
        );
        for seq in 2..=9 {
            let c = ring.driver_poll_used().unwrap();
            assert_eq!((c.job_seq, c.status, c.cycles), (seq, status, seq));
        }
        assert!(ring.driver_poll_used().is_none());
        assert!(ring.queue_idle());
    }
}

#[test]
fn completed_and_inflight_jobs_share_one_bounded_ring_budget() {
    let mut ring = AccelMmio::new();
    for seq in 1..=8 {
        ring.driver_submit(&job(seq)).unwrap();
    }
    for seq in 1..=3 {
        let (token, got) = ring.device_take_avail().unwrap();
        assert_eq!(got.m, seq);
        ring.device_complete(
            token,
            Completion {
                job_seq: seq,
                status: 0,
                cycles: seq,
            },
        );
    }
    let before = ring.as_bytes().to_vec();
    for _ in 0..4 {
        assert!(ring.driver_submit(&job(9)).is_err());
        assert_eq!(ring.as_bytes(), before);
    }
    assert_eq!(ring.driver_poll_used().unwrap().job_seq, 1);
    ring.driver_submit(&job(9)).unwrap();
    // A single consumed completion releases only one slot.
    assert!(ring.driver_submit(&job(10)).is_err());
    for seq in 4..=9 {
        let (token, got) = ring.device_take_avail().unwrap();
        assert_eq!(got.m, seq);
        ring.device_complete(
            token,
            Completion {
                job_seq: seq,
                status: 0,
                cycles: seq,
            },
        );
    }
    for seq in 2..=9 {
        assert_eq!(ring.driver_poll_used().unwrap().job_seq, seq);
    }
    assert!(ring.driver_poll_used().is_none());
    assert!(ring.queue_idle());
}

#[path = "../../kernel/src/dma_pins.rs"]
mod dma_pins;

#[test]
fn busy_submit_preserves_completed_fence_results_and_dma_pin_authority() {
    use aether_core::caps::{CapKind, CapRights, Capability};
    use aether_core::types::TenantId;
    let mut bytes = [0u8; 64];
    let mut dev = SoftNpuDevice::new(SliceMem {
        base: PhysAddr(0),
        bytes: &mut bytes,
    });
    let cap = Capability::new(CapKind::Memory, CapRights::MEM_FULL, 1, TenantId(1));
    let mut pins = dma_pins::DmaPins::<1>::new();
    let pin = pins.map(&mut dev, 0x1000, &cap, PhysAddr(0), 64).unwrap();
    let mut nop = job(1);
    nop.op = AccelOp::Nop;
    let mut completions = Vec::new();
    for seq in 1..=8 {
        nop.fence_id = seq;
        dev.submit(&nop).unwrap();
        completions.push(dev.service().unwrap());
    }
    assert_eq!(dev.completed_fence(), Some(8));
    let before = dev.mmio.as_bytes().to_vec();
    let sequence = dev.npu.seq;
    for fence in [99, 0, 99] {
        nop.fence_id = fence;
        assert_eq!(dev.submit(&nop), Err(HalError::Busy));
        assert_eq!(dev.completed_fence(), Some(8));
        assert_eq!(dev.mmio.as_bytes(), before);
        assert_eq!(dev.npu.seq, sequence);
    }
    assert_eq!(pins.unmap(&mut dev, 0x1000, pin), Err(HalError::Busy));
    assert_eq!(dev.poll().unwrap(), completions[0]);
    dev.submit(&nop).unwrap();
    let ninth = dev.service().unwrap();
    for &expected in &completions[1..] {
        assert_eq!(dev.poll().unwrap(), expected);
    }
    assert_eq!(pins.unmap(&mut dev, 0x1000, pin), Err(HalError::Busy));
    assert_eq!(dev.poll().unwrap(), ninth);
    assert_eq!(dev.completed_fence(), Some(99));
    pins.unmap(&mut dev, 0x1000, pin).unwrap();
    assert!(pins.is_empty());
    assert!(dev.mmio.queue_idle());
}
