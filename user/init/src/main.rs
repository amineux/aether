//! Ring-3 `/init` — static ELF64 non-PIE at 0x0200_0000.
//!
//! Talks to the kernel only through `syscall` / `ecall` / `svc` (numbers 0–15).
//! Well-known CPtrs 0 (endpoint) and 1 (accel queue) are minted before
//! the drop. `SYS_CLONE` starts a sibling thread on this aspace.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use aether_core::demo::DEMO_B;
use aether_core::sysnr::{
    UserAccelJob, UserCompletion, UserIpcMsg, INIT_EP_CPTR, INIT_QUEUE_CPTR, MMAP_GROW_WORD,
    SYS_ACCEL_SUBMIT, SYS_ACCEL_WAIT, SYS_ARENA_ALLOC, SYS_CAP_GRANT, SYS_CAP_REVOKE, SYS_CLONE,
    SYS_DEBUG_PRINT, SYS_EP_CLOSE, SYS_EXIT, SYS_MAP, SYS_MMAP, SYS_RECV, SYS_SEND,
    SYS_THREAD_EXIT, SYS_UNMAP, SYS_YIELD,
};
#[cfg(target_arch = "x86_64")]
use aether_core::sysnr::{COW_PRIVATE_WORD, COW_TEMPLATE_WORD, USER_COW_BASE};

fn sys(nr: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    unsafe {
        #[cfg(target_arch = "x86_64")]
        {
            core::arch::asm!(
                "syscall",
                inout("rax") nr => ret,
                in("rdi") a0,
                in("rsi") a1,
                in("rdx") a2,
                out("rcx") _,
                out("r11") _,
                options(nostack)
            );
        }
        #[cfg(target_arch = "riscv64")]
        {
            core::arch::asm!(
                "ecall",
                in("a7") nr,
                inout("a0") a0 => ret,
                in("a1") a1,
                in("a2") a2,
                options(nostack)
            );
        }
        #[cfg(target_arch = "aarch64")]
        {
            core::arch::asm!(
                "svc #0",
                in("x8") nr,
                inout("x0") a0 => ret,
                in("x1") a1,
                in("x2") a2,
                options(nostack)
            );
        }
    }
    ret
}

fn debug_print(s: &[u8]) {
    let _ = sys(SYS_DEBUG_PRINT, s.as_ptr() as u64, s.len() as u64, 0);
}

fn yield_now() {
    let _ = sys(SYS_YIELD, 0, 0, 0);
}

/// SVC/timer return must not corrupt a user's live IP0/IP1 scratch values.
#[cfg(target_arch = "aarch64")]
fn scratch_register_probe() -> bool {
    for _ in 0..4 {
        let x16: u64;
        let x17: u64;
        // SAFETY: the fixed SYS_YIELD call passes no pointers; explicit operands
        // declare the two register sentinels and the syscall return register.
        unsafe {
            core::arch::asm!(
                "svc #0",
                in("x8") SYS_YIELD,
                inout("x0") 0u64 => _,
                inout("x16") 0x1616u64 => x16,
                inout("x17") 0x1717u64 => x17,
                options(nostack)
            );
        }
        if x16 != 0x1616 || x17 != 0x1717 {
            return false;
        }
    }
    true
}

/// Physical load address of this arch's kernel image — memory a ring-3
/// tenant must never be able to pin or map.
#[cfg(target_arch = "x86_64")]
const FOREIGN_PHYS: u64 = 0x0040_0000;
#[cfg(target_arch = "riscv64")]
const FOREIGN_PHYS: u64 = 0x8020_0000;
#[cfg(target_arch = "aarch64")]
const FOREIGN_PHYS: u64 = 0x4020_0000;

/// Regression for the SYS_MAP physical-address source check. SYS_MAP must
/// derive the pinned physical address from the caller's own arena
/// capability; a caller-supplied address (here the arch's kernel load
/// address) must be refused. We only observe accept vs refuse — we never
/// read or write the named memory.
fn map_user_phys_probe() -> bool {
    let cap = sys(SYS_ARENA_ALLOC, 256, 0, 0);
    if cap < 0 {
        debug_print(b"[init] map-user-phys arena FAIL\r\n");
        return false;
    }
    let rc = sys(SYS_MAP, cap as u64, FOREIGN_PHYS, 0);
    if rc >= 0 {
        debug_print(b"[init] map-user-phys FAIL (caller phys accepted)\r\n");
        return false;
    }
    debug_print(b"[init] attack=map-user-phys refused (phys from arena cap only)\r\n");
    true
}

/// Refuse forged TIDs without indexing/truncating them, and reject endpoint
/// rights escalation, non-endpoint caps and same-root sharing before mutation.
fn endpoint_grant_probe() -> bool {
    for slot in [1, 2, 31, 1 << 16, u64::MAX] {
        if sys(SYS_CAP_REVOKE, slot, 0, 0) != -2 {
            return false;
        }
    }
    for (flags, reserved) in [(1, 0), (0, 1), (u64::MAX, u64::MAX)] {
        if sys(SYS_CAP_REVOKE, INIT_EP_CPTR as u64, flags, reserved) != -1 {
            return false;
        }
    }
    if sys(SYS_CAP_REVOKE, INIT_EP_CPTR as u64, 0, 0) != 0 {
        return false;
    }
    debug_print(b"[init] endpoint revocation refuses invalid authority and flags\r\n");
    for tid in [0, 1, 2, 8, u32::MAX as u64, (1 << 32) | 3, u64::MAX] {
        if sys(SYS_CAP_GRANT, INIT_EP_CPTR as u64, tid, 2) != -2 {
            return false;
        }
    }
    for (slot, rights) in [
        (1, 1),
        (2, 1),
        (1 << 16, 2),
        (0, 0),
        (0, 4),
        (0, 6),
        (0, (1 << 16) | 2),
        (0, u64::MAX),
    ] {
        if sys(SYS_CAP_GRANT, slot, 3, rights) != -2 {
            return false;
        }
    }
    debug_print(b"[init] endpoint grant refuses invalid targets and authority\r\n");
    #[cfg(target_arch = "x86_64")]
    {
        // The known boot protocol reserves /probe slot 1. Syscall returns a
        // destination CPtr; this is not the caller's slot or a raw object id.
        if sys(SYS_CAP_GRANT, INIT_EP_CPTR as u64, 3, 2) != 1 {
            return false;
        }
        let mut msg = UserIpcMsg::empty();
        if sys(
            SYS_RECV,
            INIT_EP_CPTR as u64,
            core::ptr::addr_of_mut!(msg) as u64,
            0,
        ) != 0
            || msg.badge != 0xA3
            || msg.flags != 2
            || msg.payload() != b"probe-write-only"
        {
            return false;
        }
        debug_print(b"[init] endpoint grant reaches separate root with WRITE only\r\n");
        // Reclaim the WRITE grant, reuse its slot for READ, and let /probe
        // enter a blocked receive on the now-empty endpoint. It detects READ
        // using a null-buffer refusal (Fault rather than NoCap), not shared RAM.
        if sys(SYS_CAP_REVOKE, INIT_EP_CPTR as u64, 0, 0) != 0
            || sys(SYS_CAP_GRANT, INIT_EP_CPTR as u64, 3, 1) != 1
        {
            return false;
        }
        for _ in 0..16 {
            yield_now();
        }
        // Revoke must complete the old waiter with NoCap before regranting the
        // same slot; a new cap must never revive that saved receive buffer.
        if sys(SYS_CAP_REVOKE, INIT_EP_CPTR as u64, 0, 0) != 0
            || sys(SYS_CAP_GRANT, INIT_EP_CPTR as u64, 3, 2) != 1
        {
            return false;
        }
        msg = UserIpcMsg::empty();
        if sys(
            SYS_RECV,
            INIT_EP_CPTR as u64,
            core::ptr::addr_of_mut!(msg) as u64,
            0,
        ) != 0
            || msg.badge != 0xA3
            || msg.payload() != b"probe-after-revoke"
        {
            return false;
        }
        debug_print(b"[init] revoked blocked receiver and reused target slot\r\n");
    }
    true
}

fn endpoint_close_probe() -> bool {
    for slot in [1, 2, 31, 1 << 16, u64::MAX] {
        if sys(SYS_EP_CLOSE, slot, 0, 0) != -2 {
            return false;
        }
    }
    for (flags, reserved) in [(1, 0), (0, 1), (u64::MAX, u64::MAX)] {
        if sys(SYS_EP_CLOSE, INIT_EP_CPTR as u64, flags, reserved) != -1 {
            return false;
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // Reuse the peer slot for a READ waiter; close must cancel it even
        // though endpoint teardown is different from retaining-root revocation.
        if sys(SYS_CAP_REVOKE, INIT_EP_CPTR as u64, 0, 0) != 0
            || sys(SYS_CAP_GRANT, INIT_EP_CPTR as u64, 3, 1) != 1
        {
            return false;
        }
        for _ in 0..16 {
            yield_now();
        }
    }
    if sys(SYS_EP_CLOSE, INIT_EP_CPTR as u64, 0, 0) != 0 {
        return false;
    }
    for nr in [SYS_EP_CLOSE, SYS_SEND, SYS_RECV, SYS_CAP_REVOKE] {
        if sys(nr, INIT_EP_CPTR as u64, 0, 0) != -2 {
            return false;
        }
    }
    if sys(SYS_CAP_GRANT, INIT_EP_CPTR as u64, 3, 2) != -2 {
        return false;
    }
    for _ in 0..16 {
        yield_now();
    }
    debug_print(b"[init] endpoint close invalidates handles\r\n");
    true
}

fn exit(code: u64) -> ! {
    let _ = sys(SYS_EXIT, code, 0, 0);
    loop {
        unsafe {
            #[cfg(target_arch = "x86_64")]
            core::arch::asm!("hlt");
            #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
            core::arch::asm!("wfi");
        }
    }
}

static SHARED_PIN: AtomicU64 = AtomicU64::new(0);
static SHARED_PIN_RESULT: AtomicI64 = AtomicI64::new(i64::MIN);

static IPC_COMMAND: AtomicU64 = AtomicU64::new(0);
static IPC_READY: AtomicU64 = AtomicU64::new(0);
static IPC_RESULT: AtomicI64 = AtomicI64::new(0);
static IPC_BAD_BUF: AtomicU64 = AtomicU64::new(0);

static ACCEL_COMMAND: AtomicU64 = AtomicU64::new(0);
static ACCEL_READY: AtomicU64 = AtomicU64::new(0);
static ACCEL_RESULT: AtomicI64 = AtomicI64::new(0);
static ACCEL_BAD_BUF: AtomicU64 = AtomicU64::new(0);
static ACCEL_LAST_SEQ: AtomicU64 = AtomicU64::new(0);

fn ipc_payload(phase: u64) -> &'static [u8] {
    match phase {
        1 => b"ipc-one",
        2 => b"ipc-copy-fault",
        _ => b"ipc-three",
    }
}

/// Second user thread: same PML4/satp as `/init`, own stack. Does not
/// `SYS_EXIT` (that would take the guest down). Receives only when the parent
/// requests blocked IPC/accelerator regressions, after the initial ping is drained.
#[inline(never)]
extern "C" fn user_thread(_tid: u64) -> ! {
    debug_print(b"[init] user-thread share-aspace\r\n");
    loop {
        let phase = IPC_COMMAND.load(Ordering::Acquire);
        if phase != 0 {
            IPC_COMMAND.store(0, Ordering::Relaxed);
            let mut received = UserIpcMsg::empty();
            let dst = if phase == 2 {
                IPC_BAD_BUF.load(Ordering::Acquire)
            } else {
                core::ptr::addr_of_mut!(received) as u64
            };
            IPC_READY.store(phase, Ordering::Release);
            let rc = sys(SYS_RECV, INIT_EP_CPTR as u64, dst, 0);
            let ok = if phase == 2 {
                rc == -3 // actual copy to a known-window, unmapped page
            } else {
                rc == 0
                    && received.badge == 0xA3
                    && received.flags == 2
                    && received.payload() == ipc_payload(phase)
            };
            IPC_RESULT.store(if ok { phase as i64 } else { -1 }, Ordering::Release);
        }
        let phase = ACCEL_COMMAND.load(Ordering::Acquire);
        if phase != 0 {
            ACCEL_COMMAND.store(0, Ordering::Relaxed);
            let mut received = UserCompletion {
                job_seq: 0,
                status: 0,
                cycles: 0,
            };
            let dst = if phase == 2 {
                ACCEL_BAD_BUF.load(Ordering::Acquire)
            } else {
                core::ptr::addr_of_mut!(received) as u64
            };
            ACCEL_READY.store(phase, Ordering::Release);
            let rc = sys(SYS_ACCEL_WAIT, INIT_QUEUE_CPTR as u64, dst, 0);
            let ok = if phase == 2 {
                rc == -3
            } else {
                rc == 0
                    && received.status == 0
                    && received.cycles == 64
                    && u64::from(received.job_seq) > ACCEL_LAST_SEQ.load(Ordering::Acquire)
            };
            if ok && phase != 2 {
                ACCEL_LAST_SEQ.store(u64::from(received.job_seq), Ordering::Release);
            }
            ACCEL_RESULT.store(if ok { phase as i64 } else { -1 }, Ordering::Release);
        }
        let iova = SHARED_PIN.load(Ordering::Acquire);
        if iova != 0 {
            // One producer and one consumer; no RMW is needed while idle.
            SHARED_PIN.store(0, Ordering::Relaxed);
            let result = sys(SYS_UNMAP, iova, 256, 0);
            SHARED_PIN_RESULT.store(result, Ordering::Release);
        }
        yield_now();
    }
}

#[repr(align(16))]
#[allow(dead_code)]
struct ChildStack([u8; 8192]);

static mut CHILD_STACK: ChildStack = ChildStack([0; 8192]);

static mut EXIT_STACK: ChildStack = ChildStack([0; 8192]);
static EXIT_STARTED: AtomicU64 = AtomicU64::new(0);
static EXIT_RETURNED: AtomicU64 = AtomicU64::new(0);

extern "C" fn exiting_thread(tid: u64) -> ! {
    EXIT_STARTED.store(tid, Ordering::Release);
    let _ = sys(SYS_THREAD_EXIT, 37, 0, 0);
    EXIT_RETURNED.store(1, Ordering::Release);
    loop {
        yield_now();
    }
}

static mut FAULT_STACK: ChildStack = ChildStack([0; 8192]);
static FAULT_STARTED: AtomicU64 = AtomicU64::new(0);
static FAULT_RETURNED: AtomicU64 = AtomicU64::new(0);

extern "C" fn faulting_thread(tid: u64) -> ! {
    FAULT_STARTED.store(tid, Ordering::Release);
    // SAFETY: Deliberately fault in this test clone. The kernel must retire
    // it, leaving the parent and shared resources alive; no stack is modified.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("ud2", options(nostack));
        #[cfg(target_arch = "riscv64")]
        core::arch::asm!(".word 0", options(nostack));
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("udf #0", options(nostack));
    }
    FAULT_RETURNED.store(1, Ordering::Release);
    loop {
        yield_now();
    }
}

fn user_fault_probe() -> bool {
    let top = (core::ptr::addr_of_mut!(FAULT_STACK) as *mut u8)
        .wrapping_add(core::mem::size_of::<ChildStack>()) as u64;
    let tid = sys(SYS_CLONE, faulting_thread as usize as u64, top, 0);
    if tid <= 0 {
        return false;
    }
    for _ in 0..32 {
        yield_now();
    }
    if FAULT_STARTED.load(Ordering::Acquire) != tid as u64
        || FAULT_RETURNED.load(Ordering::Acquire) != 0
        || sys(SYS_THREAD_EXIT, 0, 0, 0) != -4
    {
        return false;
    }
    debug_print(b"[init] illegal-instruction clone retired; parent alive\r\n");
    true
}

static MEMORY_FAULT_KIND: AtomicU64 = AtomicU64::new(0);
static MEMORY_FAULT_STARTED: AtomicU64 = AtomicU64::new(0);
static MEMORY_FAULT_RETURNED: AtomicU64 = AtomicU64::new(0);

extern "C" fn memory_faulting_thread(tid: u64) -> ! {
    MEMORY_FAULT_STARTED.store(tid, Ordering::Release);
    let kind = MEMORY_FAULT_KIND.load(Ordering::Acquire);
    // SAFETY: Intentional invalid accesses in a disposable user clone. Use
    // assembly so no invalid Rust pointer is dereferenced or called. This
    // address has no user permission; the shared-root parent must survive.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        match kind {
            0 => {
                core::arch::asm!("mov rax, qword ptr [{addr}]", addr = in(reg) 0x1000u64, out("rax") _, options(nostack))
            }
            1 => {
                core::arch::asm!("mov qword ptr [{addr}], 1", addr = in(reg) 0x1000u64, options(nostack))
            }
            _ => core::arch::asm!("jmp {addr}", addr = in(reg) 0x1000u64, options(nostack)),
        }
        #[cfg(target_arch = "riscv64")]
        match kind {
            0 => core::arch::asm!("ld zero, 0({addr})", addr = in(reg) 0x1000u64, options(nostack)),
            1 => core::arch::asm!("sd zero, 0({addr})", addr = in(reg) 0x1000u64, options(nostack)),
            _ => core::arch::asm!("jr {addr}", addr = in(reg) 0x1000u64, options(nostack)),
        }
        #[cfg(target_arch = "aarch64")]
        match kind {
            0 => core::arch::asm!("ldr xzr, [{addr}]", addr = in(reg) 0x1000u64, options(nostack)),
            1 => core::arch::asm!("str xzr, [{addr}]", addr = in(reg) 0x1000u64, options(nostack)),
            _ => core::arch::asm!("br {addr}", addr = in(reg) 0x1000u64, options(nostack)),
        }
    }
    MEMORY_FAULT_RETURNED.store(1, Ordering::Release);
    loop {
        yield_now();
    }
}

fn user_memory_fault_probe() -> bool {
    let top = (core::ptr::addr_of_mut!(FAULT_STACK) as *mut u8)
        .wrapping_add(core::mem::size_of::<ChildStack>()) as u64;
    for kind in 0..3 {
        MEMORY_FAULT_KIND.store(kind, Ordering::Release);
        MEMORY_FAULT_STARTED.store(0, Ordering::Release);
        let tid = sys(SYS_CLONE, memory_faulting_thread as usize as u64, top, 0);
        if tid <= 0 {
            return false;
        }
        for _ in 0..32 {
            yield_now();
        }
        if MEMORY_FAULT_STARTED.load(Ordering::Acquire) != tid as u64
            || MEMORY_FAULT_RETURNED.load(Ordering::Acquire) != 0
            || sys(SYS_THREAD_EXIT, 0, 0, 0) != -4
        {
            return false;
        }
    }
    debug_print(b"[init] read/write/execute fault clones retired; parent alive\r\n");
    true
}

static RECYCLE_STARTED: AtomicU64 = AtomicU64::new(0);
static RECYCLE_RETURNED: AtomicU64 = AtomicU64::new(0);

extern "C" fn recycling_thread(tid: u64) -> ! {
    RECYCLE_STARTED.store(tid, Ordering::Release);
    let _ = sys(SYS_THREAD_EXIT, 38, 0, 0);
    RECYCLE_RETURNED.store(1, Ordering::Release);
    loop {
        yield_now();
    }
}

fn thread_reuse_probe() -> bool {
    let top = (core::ptr::addr_of_mut!(EXIT_STACK) as *mut u8)
        .wrapping_add(core::mem::size_of::<ChildStack>()) as u64;
    let mut seen = [0u64; 12];
    for round in 0..seen.len() {
        RECYCLE_STARTED.store(0, Ordering::Release);
        let tid = sys(SYS_CLONE, recycling_thread as usize as u64, top, 0);
        if tid <= 0 || seen[..round].contains(&(tid as u64)) {
            return false;
        }
        seen[round] = tid as u64;
        for _ in 0..32 {
            yield_now();
        }
        if RECYCLE_STARTED.load(Ordering::Acquire) != tid as u64
            || RECYCLE_RETURNED.load(Ordering::Acquire) != 0
            || sys(SYS_THREAD_EXIT, 0, 0, 0) != -4
        {
            return false;
        }
    }
    // A second native fault now runs after slot reuse, with a generation TID.
    if !user_fault_probe() {
        return false;
    }
    debug_print(b"[init] retired thread slots reused with fresh tids; parent alive\r\n");
    true
}

fn clone_mapping_probe() -> bool {
    use aether_core::sysnr::{
        USER_AA_IMAGE_BASE, USER_AA_IMAGE_END, USER_IMAGE_BASE, USER_IMAGE_END, USER_PROBE_BASE,
        USER_PROBE_END, USER_RV_IMAGE_BASE, USER_RV_IMAGE_END,
    };
    let entry = exiting_thread as usize as u64;
    // Foreign boot/architecture windows pass the range-only gate, but are not
    // mapped in this caller's root. Repeated refusals must consume no TID.
    for (lo, hi) in [
        (USER_IMAGE_BASE, USER_IMAGE_END),
        (USER_PROBE_BASE, USER_PROBE_END),
        (USER_RV_IMAGE_BASE, USER_RV_IMAGE_END),
        (USER_AA_IMAGE_BASE, USER_AA_IMAGE_END),
    ] {
        if entry >= lo && entry < hi {
            continue;
        }
        for _ in 0..3 {
            if sys(SYS_CLONE, lo, hi, 0) != -3 {
                return false;
            }
        }
    }
    debug_print(b"[init] clone refuses unmapped windows before allocating tids\r\n");
    true
}

fn thread_exit_probe() -> bool {
    for (flags, reserved) in [(1, 0), (0, 1)] {
        if sys(SYS_THREAD_EXIT, 0, flags, reserved) != -1 {
            return false;
        }
    }
    // /probe has another root. Only an actual sibling may keep ours alive.
    if sys(SYS_THREAD_EXIT, 0, 0, 0) != -4 {
        return false;
    }
    let mut prior = 0;
    for _ in 0..2 {
        EXIT_STARTED.store(0, Ordering::Release);
        let top = (core::ptr::addr_of_mut!(EXIT_STACK) as *mut u8)
            .wrapping_add(core::mem::size_of::<ChildStack>()) as u64;
        let tid = sys(SYS_CLONE, exiting_thread as usize as u64, top, 0);
        if tid <= 0 || tid as u64 == prior {
            return false;
        }
        for _ in 0..32 {
            yield_now();
        }
        if EXIT_STARTED.load(Ordering::Acquire) != tid as u64
            || EXIT_RETURNED.load(Ordering::Acquire) != 0
        {
            return false;
        }
        prior = tid as u64;
    }
    // Retired handles must not count as live siblings or alias a new thread.
    if sys(SYS_THREAD_EXIT, 0, 0, 0) != -4 {
        return false;
    }
    debug_print(b"[init] clone thread exit preserves parent and quarantines tids\r\n");
    true
}

fn spawn_user_thread() -> bool {
    let stack = unsafe {
        (core::ptr::addr_of_mut!(CHILD_STACK) as *mut u8).add(core::mem::size_of::<ChildStack>())
            as u64
    };
    let tid = sys(SYS_CLONE, user_thread as usize as u64, stack, 0);
    if tid < 0 {
        debug_print(b"[init] clone FAIL\r\n");
        return false;
    }
    debug_print(b"[init] clone ok (shared aspace)\r\n");
    true
}

/// Page-crossing user copies in the SYS_MMAP window. `va` and `va + 4096`
/// are mapped (separate frames); `va + 8192` is not. The kernel must copy
/// each 4 KiB page through its own translation and refuse a range whose
/// tail runs onto an unmapped page.
fn straddle_probe(va: u64) -> bool {
    unsafe {
        for i in 0..16u64 {
            core::ptr::write_volatile((va + 4096 - 16 + i) as *mut u8, b'A');
            core::ptr::write_volatile((va + 4096 + i) as *mut u8, b'B');
        }
        for i in 0..8u64 {
            core::ptr::write_volatile((va + 8192 - 8 + i) as *mut u8, b'C');
        }
    }
    // Golden grep checks the bytes between < > (16 A then 16 B).
    debug_print(b"[init] straddle read: <");
    let r1 = sys(SYS_DEBUG_PRINT, va + 4096 - 16, 32, 0);
    debug_print(b">\r\n");
    // 8 mapped bytes + 8 on the unmapped page: must be refused whole.
    let r2 = sys(SYS_DEBUG_PRINT, va + 8192 - 8, 16, 0);
    if r1 != 0 || r2 >= 0 {
        debug_print(b"[init] straddle FAIL\r\n");
        return false;
    }
    true
}

fn blocked_ipc_smoke(msg: &mut UserIpcMsg, mmap_base: u64) -> bool {
    // Consume our queued ack, leaving no stale ping/ack for the child.
    let mut ack = UserIpcMsg::empty();
    if sys(
        SYS_RECV,
        INIT_EP_CPTR as u64,
        core::ptr::addr_of_mut!(ack) as u64,
        0,
    ) != 0
        || ack.payload() != b"init-ack"
    {
        return false;
    }
    // grow_mmap mapped two pages. The third is inside the allowed ABI window
    // but unmapped, so the blocked receiver must see the eventual copy fault.
    IPC_BAD_BUF.store(mmap_base + 2 * 4096, Ordering::Release);
    for phase in 1..=3 {
        IPC_RESULT.store(0, Ordering::Release);
        IPC_COMMAND.store(phase, Ordering::Release);
        for _ in 0..1024 {
            if IPC_READY.load(Ordering::Acquire) == phase {
                break;
            }
            yield_now();
        }
        if IPC_READY.load(Ordering::Acquire) != phase {
            return false;
        }
        // Give the sibling its next slice to enter SYS_RECV. A required
        // kernel serial marker separately proves queued blocked delivery.
        for _ in 0..16 {
            yield_now();
        }
        if IPC_RESULT.load(Ordering::Acquire) != 0 {
            return false; // no receive may complete before this phase's send
        }
        msg.badge = 0; // queued header must resolve the endpoint cap's badge
        msg.flags = 2;
        if !msg.set_payload(ipc_payload(phase))
            || sys(
                SYS_SEND,
                INIT_EP_CPTR as u64,
                msg as *mut UserIpcMsg as u64,
                0,
            ) != 0
        {
            return false;
        }
        for _ in 0..1024 {
            if IPC_RESULT.load(Ordering::Acquire) != 0 {
                break;
            }
            yield_now();
        }
        if IPC_RESULT.load(Ordering::Acquire) != phase as i64 {
            return false;
        }
    }
    debug_print(b"[init] blocked IPC delivers once and reports copy faults\r\n");
    true
}

fn blocked_accel_smoke(job: &UserAccelJob, mmap_base: u64) -> bool {
    // The third page is a valid ABI-window address but remains unmapped.
    ACCEL_BAD_BUF.store(mmap_base + 2 * 4096, Ordering::Release);
    for phase in 1..=3 {
        ACCEL_RESULT.store(0, Ordering::Release);
        ACCEL_COMMAND.store(phase, Ordering::Release);
        for _ in 0..1024 {
            if ACCEL_READY.load(Ordering::Acquire) == phase {
                break;
            }
            yield_now();
        }
        if ACCEL_READY.load(Ordering::Acquire) != phase {
            return false;
        }
        for _ in 0..16 {
            yield_now();
        }
        if ACCEL_RESULT.load(Ordering::Acquire) != 0 {
            return false; // no stale completion may satisfy the next wait
        }
        if sys(
            SYS_ACCEL_SUBMIT,
            INIT_QUEUE_CPTR as u64,
            job as *const UserAccelJob as u64,
            0,
        ) != 0
        {
            return false;
        }
        for _ in 0..1024 {
            if ACCEL_RESULT.load(Ordering::Acquire) != 0 {
                break;
            }
            yield_now();
        }
        if ACCEL_RESULT.load(Ordering::Acquire) != phase as i64 {
            return false;
        }
    }
    debug_print(b"[init] blocked accel consumes once and reports copy faults\r\n");
    true
}

/// Returns the base of the two grown pages.
fn grow_mmap() -> Option<u64> {
    let va = sys(SYS_MMAP, 0, 4096, 0);
    if va < 0 {
        debug_print(b"[init] mmap FAIL\r\n");
        return None;
    }
    let p = va as *mut u64;
    unsafe {
        core::ptr::write_volatile(p, MMAP_GROW_WORD);
    }
    let got = unsafe { core::ptr::read_volatile(p) };
    if got != MMAP_GROW_WORD {
        debug_print(b"[init] mmap write FAIL\r\n");
        return None;
    }
    let va2 = sys(SYS_MMAP, 0, 4096, 0);
    if va2 != va + 4096 {
        debug_print(b"[init] mmap grow FAIL\r\n");
        return None;
    }
    debug_print(b"[init] mmap grow ok (anon pages)\r\n");
    Some(va as u64)
}

#[link_section = ".text.boot"]
#[no_mangle]
pub extern "C" fn _start() -> ! {
    #[cfg(target_arch = "x86_64")]
    debug_print(b"[init] ring-3 /init (static ELF64 non-PIE @ 0x2000000, own PML4)\r\n");
    #[cfg(target_arch = "riscv64")]
    debug_print(b"[init] U-mode /init (static ELF64 non-PIE @ 0x82000000, own satp)\r\n");
    #[cfg(target_arch = "aarch64")]
    debug_print(b"[init] EL0 /init (static ELF64 non-PIE @ 0x42000000, own TTBR0)\r\n");
    #[cfg(target_arch = "x86_64")]
    debug_print(b"[init] syscall debug_print ok\r\n");
    #[cfg(target_arch = "riscv64")]
    debug_print(b"[init] ecall debug_print ok\r\n");
    #[cfg(target_arch = "aarch64")]
    debug_print(b"[init] svc debug_print ok\r\n");

    #[cfg(target_arch = "aarch64")]
    {
        if !scratch_register_probe() {
            debug_print(b"[init] AArch64 x16/x17 preservation FAIL\r\n");
            exit(1);
        }
        debug_print(b"[init] AArch64 x16/x17 preserved\r\n");
    }

    if !clone_mapping_probe() {
        debug_print(b"[init] clone mapping FAIL\r\n");
        exit(1);
    }
    if !thread_exit_probe() {
        debug_print(b"[init] thread exit FAIL\r\n");
        exit(1);
    }
    if !user_fault_probe() {
        debug_print(b"[init] user fault containment FAIL\r\n");
        exit(1);
    }
    if !thread_reuse_probe() {
        debug_print(b"[init] thread slot reuse FAIL\r\n");
        exit(1);
    }
    if !user_memory_fault_probe() {
        debug_print(b"[init] memory fault containment FAIL\r\n");
        exit(1);
    }
    if !spawn_user_thread() {
        exit(1);
    }
    // Give the sibling a few slices before we block on recv so the
    // serial proof is not a race with kthread-B's ping.
    for _ in 0..4 {
        yield_now();
    }

    #[cfg(target_arch = "x86_64")]
    {
        // Shared RO template with /probe. The store #PFs; the kernel
        // copies the page and this aspace becomes private. /probe
        // still names the template.
        let p = USER_COW_BASE as *mut u64;
        let before = unsafe { core::ptr::read_volatile(p) };
        unsafe {
            core::ptr::write_volatile(p, COW_PRIVATE_WORD);
        }
        let after = unsafe { core::ptr::read_volatile(p) };
        if before != COW_TEMPLATE_WORD || after != COW_PRIVATE_WORD {
            debug_print(b"[init] cow FAIL\r\n");
            exit(1);
        }
        debug_print(b"[init] cow write ok (private page)\r\n");
    }

    let mm = match grow_mmap() {
        Some(va) => va,
        None => exit(1),
    };
    if !straddle_probe(mm) {
        exit(1);
    }

    // Recv: empty inbox → block until kthread-B sends ping-fabric. The
    // buffer straddles the two mmap pages (payload starts 4 bytes before
    // the boundary), so the wake-side copy-out is per-page too.
    debug_print(b"[init] recv inbox (blocks until kthread-B send)\r\n");
    let rbuf = (mm + 4096 - 16) as *mut UserIpcMsg;
    unsafe { core::ptr::write_volatile(rbuf, UserIpcMsg::empty()) };
    let rc = sys(SYS_RECV, INIT_EP_CPTR as u64, rbuf as u64, 0);
    if rc < 0 {
        debug_print(b"[init] recv FAIL\r\n");
        exit(1);
    }
    let mut msg = unsafe { core::ptr::read_volatile(rbuf) };
    if msg.payload() != b"ping-fabric" {
        debug_print(b"[init] straddle FAIL (recv payload)\r\n");
        exit(1);
    }
    debug_print(b"[init] user copy straddle ok (per-page; unmapped tail refused)\r\n");
    debug_print(b"[init] fabric recv: ");
    debug_print(msg.payload());
    debug_print(b"\r\n");

    for _ in 0..4 {
        debug_print(b"[init] user-A slice\r\n");
        yield_now();
    }
    debug_print(b"[init] yield returned\r\n");

    msg.badge = 0xA3;
    msg.flags = 2; // ASYNC
    if !msg.set_payload(b"init-ack") {
        debug_print(b"[init] send payload FAIL\r\n");
        exit(1);
    }
    let rc = sys(
        SYS_SEND,
        INIT_EP_CPTR as u64,
        core::ptr::addr_of!(msg) as u64,
        0,
    );
    if rc < 0 {
        debug_print(b"[init] send FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] fabric send/recv ok\r\n");
    if !blocked_ipc_smoke(&mut msg, mm) {
        debug_print(b"[init] blocked IPC FAIL\r\n");
        exit(1);
    }

    let cap = sys(SYS_ARENA_ALLOC, 256, 0, 0);
    if cap < 0 {
        debug_print(b"[init] arena_alloc FAIL\r\n");
        exit(1);
    }
    // All cap-bearing syscalls must reject a wide argument before reading
    // user pointers or performing work. The low bits deliberately name live
    // endpoint, queue and memory slots; this is not merely an empty-slot test.
    for (nr, slot) in [
        (SYS_SEND, INIT_EP_CPTR as u64),
        (SYS_RECV, INIT_EP_CPTR as u64),
        (SYS_MAP, cap as u64),
        (SYS_ACCEL_SUBMIT, INIT_QUEUE_CPTR as u64),
        (SYS_ACCEL_WAIT, INIT_QUEUE_CPTR as u64),
    ] {
        for high in [1u64 << 16, 1u64 << 63] {
            if sys(nr, high | slot, 0, 0) != -2 {
                debug_print(b"[init] wide cptr FAIL\r\n");
                exit(1);
            }
        }
    }
    // This must not allocate from bank 0 through a narrowing conversion.
    if sys(SYS_ARENA_ALLOC, 256, 0, 256) != -1 {
        debug_print(b"[init] wide bank FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] wide syscall arguments refused\r\n");
    // A later allocation must not invalidate the first live arena handle.
    let newer_cap = sys(SYS_ARENA_ALLOC, 256, 0, 0);
    if newer_cap < 0 {
        debug_print(b"[init] second arena_alloc FAIL\r\n");
        exit(1);
    }
    let mapped = sys(SYS_MAP, cap as u64, 0, 0);
    if mapped < 0 {
        debug_print(b"[init] map FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] arena_alloc + map ok\r\n");
    let newer_mapped = sys(SYS_MAP, newer_cap as u64, 0, 0);
    if newer_mapped < 0 {
        debug_print(b"[init] second arena map FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] older arena capability survives allocation\r\n");
    // An unknown/interior address cannot consume either pin's authority.
    // Both pins must remain independently removable, including the older one.
    if sys(SYS_UNMAP, mapped as u64 + 4, 256, 0) != -3
        || sys(SYS_UNMAP, 0, 256, 0) != -3
        || sys(SYS_UNMAP, mapped as u64, 256, 0) != 0
        || sys(SYS_UNMAP, mapped as u64, 256, 0) != -3
        || sys(SYS_UNMAP, newer_mapped as u64, 256, 0) != 0
        || sys(SYS_UNMAP, newer_mapped as u64, 256, 0) != -2
    {
        debug_print(b"[init] tracked unmap FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] tracked unmap refusal preserves pin\r\n");
    // Reuse a released arena pin slot through the unchanged syscall ABI.
    let remapped = sys(SYS_MAP, cap as u64, 0, 0);
    if remapped < 0 || sys(SYS_UNMAP, remapped as u64, 256, 0) != 0 {
        debug_print(b"[init] pin reuse FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] multiple DMA pins independently unmapped\r\n");
    // SYS_CLONE shares the root and therefore the pin authority, even though
    // the sibling has a different thread ID and its own kernel/user stack.
    let shared = sys(SYS_MAP, cap as u64, 0, 0);
    if shared < 0 {
        debug_print(b"[init] shared pin map FAIL\r\n");
        exit(1);
    }
    SHARED_PIN.store(shared as u64, Ordering::Release);
    for _ in 0..1024 {
        if SHARED_PIN_RESULT.load(Ordering::Acquire) != i64::MIN {
            break;
        }
        yield_now();
    }
    if SHARED_PIN_RESULT.load(Ordering::Acquire) != 0 {
        debug_print(b"[init] clone pin authority FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] clone shares DMA pin authority\r\n");

    if !map_user_phys_probe() {
        exit(1);
    }

    let mut tensors = [0u8; 256];
    let ident = [1i32, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
    for (i, v) in ident.iter().enumerate() {
        tensors[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in DEMO_B.iter().enumerate() {
        tensors[64 + i * 4..64 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }

    let base = tensors.as_ptr() as u64;
    let job = UserAccelJob {
        op: 1, // MatMul
        m: 4,
        n: 4,
        k: 4,
        a: base,
        b: base + 64,
        c: base + 128,
    };
    if !blocked_accel_smoke(&job, mm) {
        debug_print(b"[init] blocked accel FAIL\r\n");
        exit(1);
    }
    let rc = sys(
        SYS_ACCEL_SUBMIT,
        INIT_QUEUE_CPTR as u64,
        core::ptr::addr_of!(job) as u64,
        0,
    );
    if rc < 0 {
        debug_print(b"[init] accel_submit FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] accel_submit matmul 4x4 i32\r\n");
    // Leave the result unread. Repeated valid submits must refuse without
    // replacing it or spending fence/device capacity (credits are only four).
    for _ in 0..16 {
        yield_now();
    }
    for _ in 0..6 {
        if sys(
            SYS_ACCEL_SUBMIT,
            INIT_QUEUE_CPTR as u64,
            core::ptr::addr_of!(job) as u64,
            0,
        ) != -4
        {
            debug_print(b"[init] unread completion backpressure FAIL\r\n");
            exit(1);
        }
    }

    let mut cpl = UserCompletion {
        job_seq: 0,
        status: 0,
        cycles: 0,
    };
    let rc = sys(
        SYS_ACCEL_WAIT,
        INIT_QUEUE_CPTR as u64,
        core::ptr::addr_of_mut!(cpl) as u64,
        0,
    );
    if rc < 0
        || cpl.status != 0
        || u64::from(cpl.job_seq) != ACCEL_LAST_SEQ.load(Ordering::Acquire) + 1
    {
        debug_print(b"[init] accel_wait FAIL\r\n");
        exit(1);
    }

    // Consuming the old result releases capacity. The retry must be accepted
    // and produce the next device sequence, not replay or skip the old one.
    let prior_sequence = cpl.job_seq;
    if sys(
        SYS_ACCEL_SUBMIT,
        INIT_QUEUE_CPTR as u64,
        core::ptr::addr_of!(job) as u64,
        0,
    ) != 0
    {
        debug_print(b"[init] submit retry FAIL\r\n");
        exit(1);
    }
    cpl = UserCompletion {
        job_seq: 0,
        status: 0,
        cycles: 0,
    };
    if sys(
        SYS_ACCEL_WAIT,
        INIT_QUEUE_CPTR as u64,
        core::ptr::addr_of_mut!(cpl) as u64,
        0,
    ) != 0
        || cpl.status != 0
        || cpl.job_seq != prior_sequence + 1
    {
        debug_print(b"[init] retry completion FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] accel backpressure preserves result and retries\r\n");

    let c00 = i32::from_le_bytes(tensors[128..132].try_into().unwrap_or([0; 4]));
    let c11 = i32::from_le_bytes(tensors[148..152].try_into().unwrap_or([0; 4]));
    if c00 != DEMO_B[0] || c11 != DEMO_B[5] {
        debug_print(b"[init] SoftNPU VERIFY FAIL\r\n");
        exit(1);
    }
    debug_print(b"[init] SoftNPU C[0,0]=2 C[1,1]=13 (I @ B = B)\r\n");
    if !endpoint_grant_probe() {
        debug_print(b"[init] endpoint grant FAIL\r\n");
        exit(1);
    }

    if !endpoint_close_probe() {
        debug_print(b"[init] endpoint close FAIL\r\n");
        exit(1);
    }
    debug_print(b"\r\n====================================================\r\n");
    debug_print(b"  FABRIC IPC + TENSOR ARENA + ACCEL JOB COMPLETE\r\n");
    debug_print(b"  CUT BIND + HODGE FLOW CLASS ENFORCED\r\n");
    debug_print(b"  TYPED SPACE + ACTIVITY ENDPOINT + FENCE-ORDERED JOB\r\n");
    #[cfg(target_arch = "x86_64")]
    debug_print(b"  RING-3 /init VIA SYSCALL/SYSRET\r\n");
    #[cfg(target_arch = "riscv64")]
    debug_print(b"  U-MODE /init VIA ECALL/SRET\r\n");
    #[cfg(target_arch = "aarch64")]
    debug_print(b"  EL0 /init VIA SVC/ERET\r\n");
    debug_print(b"  VIRTQUEUE MMIO + IOMMU MAP + BANK COLOR\r\n");
    debug_print(b"====================================================\r\n");

    yield_now();
    exit(0);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    debug_print(b"[init] PANIC\r\n");
    exit(1);
}
