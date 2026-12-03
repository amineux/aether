//! Exact privilege/syndrome predicates used by the three native trap handlers.
#[path = "../../kernel/src/user_fault.rs"]
mod user_fault;

#[test]
fn x86_recovers_only_ring_three_invalid_opcode() {
    for cs in [0x08, 0x09, 0x0A, 0x23] {
        for vector in 0..=255 {
            assert_eq!(user_fault::x86(cs, vector), cs & 3 == 3 && vector == 6);
        }
    }
    assert!(!user_fault::x86(0x23, u64::MAX));
}

#[test]
fn riscv_supervisor_interrupts_ecalls_and_page_faults_are_excluded() {
    assert!(user_fault::riscv(0, 2));
    assert!(user_fault::riscv(1 << 5, 2)); // SPIE does not change previous mode.
    for cause in [0, 1, 5, 7, 8, 9, 12, 13, 15, (1 << 63) | 2, u64::MAX] {
        assert!(!user_fault::riscv(0, cause));
    }
    assert!(!user_fault::riscv(1 << 8, 2));
    assert!(!user_fault::riscv((1 << 8) | (1 << 5), 2));
}

#[test]
fn aarch64_accepts_only_aarch64_el0_unknown_instruction_class() {
    for mode in 0..32 {
        for ec in 0..64 {
            assert_eq!(user_fault::aarch64(mode, ec << 26), mode == 0 && ec == 0);
        }
    }
    assert!(user_fault::aarch64(0x3C0, 0x1234)); // Interrupt masks / ISS retained.
    assert!(!user_fault::aarch64(0, 0xFFFF_FFFF)); // IRQ sentinel.
    assert!(!user_fault::aarch64(0x10, 0)); // AArch32 user mode.
}
