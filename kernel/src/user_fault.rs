//! Narrow, saved-privilege checks for recoverable user illegal instructions.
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
