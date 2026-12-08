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

#[test]
fn x86_memory_requires_user_privilege_and_ordinary_user_page_fault_bits() {
    for cs in [0, 8, 0x21, 0x22, 0x23] {
        for error in 0..256 {
            for vector in [6, 13, 14, 32, u64::MAX] {
                assert_eq!(
                    user_fault::x86_memory(cs, vector, error),
                    cs & 3 == 3 && vector == 14 && [4, 5, 6, 7, 20, 21, 22, 23].contains(&error)
                );
            }
        }
    }
    for bit in 5..64 {
        assert!(!user_fault::x86_memory(0x23, 14, 4 | (1 << bit)));
    }
}

#[test]
fn riscv_memory_refuses_supervisor_interrupts_and_non_page_faults() {
    for cause in 0..256 {
        for status in [0, 1 << 5, 1 << 8, (1 << 8) | (1 << 5)] {
            let allowed = status & (1 << 8) == 0 && [12, 13, 15].contains(&cause);
            assert_eq!(user_fault::riscv_memory(status, cause), allowed);
            assert!(!user_fault::riscv_memory(status, (1 << 63) | cause));
        }
    }
    assert!(!user_fault::riscv_memory(0, 0x10D));
}

#[test]
fn arm_memory_refuses_same_el_external_alignment_and_non_aarch64_faults() {
    for mode in 0..32 {
        for ec in 0..64 {
            for fsc in 0..64 {
                let allowed = mode == 0
                    && [0x20, 0x24].contains(&ec)
                    && [4, 5, 6, 7, 12, 13, 14, 15].contains(&fsc);
                assert_eq!(user_fault::aarch64_memory(mode, ec << 26 | fsc), allowed);
            }
        }
    }
    assert!(user_fault::aarch64_memory(
        0x3C0,
        0x24 << 26 | 1 << 25 | 1 << 6 | 0xF
    ));
    assert!(!user_fault::aarch64_memory(0, 0xFFFF_FFFF));
}
