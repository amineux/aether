//! Generation-tagged handles for the fixed BSP thread slots.
pub const SLOTS: usize = aether_core::preempt::MAX_THREADS;
const _: () = assert!(SLOTS.is_power_of_two());

pub fn slot(id: u32) -> usize {
    id as usize & (SLOTS - 1)
}

pub fn matches(untrusted: u64, installed: u32) -> bool {
    installed != 0 && untrusted == u64::from(installed)
}

/// Only for an already-retired slot at a later IRQ-masked BSP user trap.
/// The caller proves retirement and the post-return entry boundary; this
/// additionally excludes the current slot and any overlapping active frame.
/// Never wrap a generation: an exhausted handle leaves its slot quarantined.
pub fn reuse(
    retired: u32,
    current: u32,
    stack_lo: u64,
    stack_hi: u64,
    frame_lo: u64,
    frame_size: u64,
) -> Option<u32> {
    let frame_hi = frame_lo.checked_add(frame_size)?;
    if retired == 0
        || slot(retired) == 0
        || slot(retired) == slot(current)
        || stack_lo >= stack_hi
        || frame_lo == 0
        || frame_size == 0
        || (frame_lo < stack_hi && stack_lo < frame_hi)
    {
        return None;
    }
    retired.checked_add(SLOTS as u32)
}
