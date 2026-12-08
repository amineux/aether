//! Narrow, saved-privilege checks for recoverable user instruction/memory faults.
//! Retirement still requires a live same-root sibling and a ready successor.
#![allow(dead_code)]

pub fn x86(cs: u64, vector: u64) -> bool {
    cs & 3 == 3 && vector == 6
}

pub fn riscv(sstatus: u64, scause: u64) -> bool {
    sstatus & (1 << 8) == 0 && scause == 2
}

pub fn aarch64(spsr: u64, esr: u64) -> bool {
    // Include bit 4: AArch32 user mode is not this EL0 AArch64 return path.
    spsr & 0x1F == 0 && (esr >> 26) & 0x3F == 0
}

/// Ordinary user #PF only. Reserved-bit, protection-key, shadow-stack and
/// unknown syndromes may signal unsupported hardware or kernel table bugs.
/// The dispatcher attempts COW repair before calling this retirement policy.
pub fn x86_memory(cs: u64, vector: u64, error: u64) -> bool {
    cs & 3 == 3 && vector == 14 && error & 4 != 0 && error & !0x17 == 0
}

/// Exact synchronous U-mode instruction/load/store page-fault causes only.
pub fn riscv_memory(sstatus: u64, scause: u64) -> bool {
    sstatus & (1 << 8) == 0 && matches!(scause, 12 | 13 | 15)
}

/// AArch64 EL0 instruction/data abort from a lower EL. Restrict FSC to
/// translation or permission faults; external, alignment and table-walk
/// hardware errors do not become recoverable user-thread faults.
pub fn aarch64_memory(spsr: u64, esr: u64) -> bool {
    let ec = (esr >> 26) & 0x3F;
    let fsc = esr & 0x3F;
    spsr & 0x1F == 0 && matches!(ec, 0x20 | 0x24) && matches!(fsc, 4..=7 | 12..=15)
}
