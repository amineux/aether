//! Bump heap for optional driver growth. The fabric demo is allocation-free.

use crate::sync::SpinLock;

pub const HEAP_SIZE: usize = 64 * 1024;
#[repr(align(16))]
struct HeapBuf([u8; HEAP_SIZE]);
static mut HEAP_BUF: HeapBuf = HeapBuf([0; HEAP_SIZE]);

struct Bump {
    off: usize,
}

static BUMP: SpinLock<Bump> = SpinLock::new(Bump { off: 0 });

pub fn init() {
    BUMP.lock().off = 0;
}

/// Allocate `size` bytes with at least 16-byte alignment. No free (bump).
/// Alignment is raised to 16, then must be a power of two. Returns null on
/// invalid alignment, arithmetic overflow or OOM without consuming space.
///
/// # Safety
/// Use a non-null result only within its requested size. Do not use allocations
/// across `init`, which resets the entire heap; there is no individual free.
pub unsafe fn alloc(size: usize, align: usize) -> *mut u8 {
    let align = align.max(16);
    if !align.is_power_of_two() {
        return core::ptr::null_mut();
    }
    let mut b = BUMP.lock();
    let base = unsafe { core::ptr::addr_of_mut!(HEAP_BUF.0).cast::<u8>() as usize };
    let Some(cursor) = base.checked_add(b.off) else {
        return core::ptr::null_mut();
    };
    let Some(rounded) = cursor.checked_add(align - 1) else {
        return core::ptr::null_mut();
    };
    let addr = rounded & !(align - 1);
    let Some(end) = (addr - base).checked_add(size) else {
        return core::ptr::null_mut();
    };
    if end > HEAP_SIZE {
        return core::ptr::null_mut();
    }
    b.off = end;
    addr as *mut u8
}

pub fn remaining() -> usize {
    HEAP_SIZE.saturating_sub(BUMP.lock().off)
}
