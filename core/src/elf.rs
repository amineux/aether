//! Minimal ELF64 static-executable parser (no relocations).
//!
//! `/init` is a **static non-PIE** `ET_EXEC` for `EM_X86_64`,
//! `EM_RISCV`, or `EM_AARCH64`. The kernel copies `PT_LOAD` segments to their `p_vaddr`
//! (identity-mapped user window). PIE / `ET_DYN` is rejected so we do
//! not invent a relocator.

pub const ELFMAG: [u8; 4] = [0x7F, b'E', b'L', b'F'];
pub const ELFCLASS64: u8 = 2;
pub const ELFDATA2LSB: u8 = 1;
pub const ELFOSABI_NONE: u8 = 0;
pub const ET_EXEC: u16 = 2;
pub const EM_X86_64: u16 = 62;
pub const EM_AARCH64: u16 = 183;
pub const EM_RISCV: u16 = 243;
pub const PT_LOAD: u32 = 1;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

pub const EI_CLASS: usize = 4;
pub const EI_DATA: usize = 5;
pub const EI_VERSION: usize = 6;
pub const EI_OSABI: usize = 7;

pub const EHDR_SIZE: usize = 64;
pub const PHDR_SIZE: usize = 56;
pub const MAX_LOADS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    Truncated,
    BadMagic,
    Not64,
    NotLe,
    NotExec,
    BadMachine,
    BadVersion,
    BadPhdr,
    TooManyLoads,
    BadSegment,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadSeg {
    pub vaddr: u64,
    pub memsz: u64,
    pub filesz: u64,
    pub offset: u64,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElfImage {
    pub entry: u64,
    pub n_loads: usize,
    pub loads: [LoadSeg; MAX_LOADS],
}

impl ElfImage {
    pub fn loads(&self) -> &[LoadSeg] {
        &self.loads[..self.n_loads]
    }

    pub fn load_span(&self) -> Option<(u64, u64)> {
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        if self.n_loads == 0 {
            return None;
        }
        for s in self.loads() {
            lo = lo.min(s.vaddr);
            hi = hi.max(s.vaddr.saturating_add(s.memsz));
        }
        Some((lo, hi))
    }
}

fn r16(b: &[u8], off: usize) -> Result<u16, ElfError> {
    let s = b.get(off..off + 2).ok_or(ElfError::Truncated)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn r32(b: &[u8], off: usize) -> Result<u32, ElfError> {
    let s = b.get(off..off + 4).ok_or(ElfError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn r64(b: &[u8], off: usize) -> Result<u64, ElfError> {
    let s = b.get(off..off + 8).ok_or(ElfError::Truncated)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Parse a static ELF64 executable. Does not relocate.
pub fn parse_elf64(bytes: &[u8]) -> Result<ElfImage, ElfError> {
    if bytes.len() < EHDR_SIZE {
        return Err(ElfError::Truncated);
    }
    if bytes[0..4] != ELFMAG {
        return Err(ElfError::BadMagic);
    }
    if bytes[EI_CLASS] != ELFCLASS64 {
        return Err(ElfError::Not64);
    }
    if bytes[EI_DATA] != ELFDATA2LSB {
        return Err(ElfError::NotLe);
    }
    if bytes[EI_VERSION] != 1 {
        return Err(ElfError::BadVersion);
    }
    let e_type = r16(bytes, 16)?;
    if e_type != ET_EXEC {
        return Err(ElfError::NotExec);
    }
    let e_machine = r16(bytes, 18)?;
    if e_machine != EM_X86_64 && e_machine != EM_RISCV && e_machine != EM_AARCH64 {
        return Err(ElfError::BadMachine);
    }
    let e_version = r32(bytes, 20)?;
    if e_version != 1 {
        return Err(ElfError::BadVersion);
    }
    let entry = r64(bytes, 24)?;
    let phoff = r64(bytes, 32)?;
    let ehsize = r16(bytes, 52)?;
    let phentsize = r16(bytes, 54)?;
    let phnum = r16(bytes, 56)?;
    if ehsize as usize != EHDR_SIZE || phentsize as usize != PHDR_SIZE {
        return Err(ElfError::BadPhdr);
    }
    if phnum == 0 {
        return Err(ElfError::Empty);
    }
    if phnum as usize > 32 {
        return Err(ElfError::BadPhdr);
    }

    let mut image = ElfImage {
        entry,
        n_loads: 0,
        loads: [LoadSeg {
            vaddr: 0,
            memsz: 0,
            filesz: 0,
            offset: 0,
            flags: 0,
        }; MAX_LOADS],
    };

    let table_start = usize::try_from(phoff).map_err(|_| ElfError::Truncated)?;
    let table_len = usize::from(phnum) * PHDR_SIZE; // phnum is bounded above.
    let table_end = table_start
        .checked_add(table_len)
        .ok_or(ElfError::Truncated)?;
    let table = bytes
        .get(table_start..table_end)
        .ok_or(ElfError::Truncated)?;
    for phdr in table.chunks_exact(PHDR_SIZE) {
        let p_type = r32(phdr, 0)?;
        if p_type != PT_LOAD {
            continue;
        }
        if image.n_loads >= MAX_LOADS {
            return Err(ElfError::TooManyLoads);
        }
        let flags = r32(phdr, 4)?;
        let offset = r64(phdr, 8)?;
        let vaddr = r64(phdr, 16)?;
        let filesz = r64(phdr, 32)?;
        let memsz = r64(phdr, 40)?;
        if memsz < filesz {
            return Err(ElfError::BadSegment);
        }
        let file_end = offset.checked_add(filesz).ok_or(ElfError::BadSegment)?;
        if file_end > bytes.len() as u64 {
            return Err(ElfError::BadSegment);
        }
        if vaddr.checked_add(memsz).is_none() || (vaddr == 0 && memsz > 0) {
            return Err(ElfError::BadSegment);
        }
        image.loads[image.n_loads] = LoadSeg {
            vaddr,
            memsz,
            filesz,
            offset,
            flags,
        };
        image.n_loads += 1;
    }
    if image.n_loads == 0 {
        return Err(ElfError::Empty);
    }
    Ok(image)
}

/// Preflight the kernel's static image load before reservation, zeroing or
/// copying. Bind to the running machine, require a file-backed executable
/// entry, and reject overlapping memory ranges (including zero-filled tails).
/// Segment flags describe the image here; this does not install W^X mappings,
/// decode instructions, authenticate an image or apply relocations.
pub fn parse_elf64_for_load(
    bytes: &[u8],
    machine: u16,
    base: u64,
    end: u64,
) -> Result<ElfImage, ElfError> {
    let image = parse_elf64(bytes)?;
    if r16(bytes, 18)? != machine {
        return Err(ElfError::BadMachine);
    }
    if base >= end || !loads_in_window(&image, base, end) {
        return Err(ElfError::BadSegment);
    }
    let mut entry_loaded = false;
    for (i, seg) in image.loads().iter().enumerate() {
        let seg_end = seg
            .vaddr
            .checked_add(seg.memsz)
            .ok_or(ElfError::BadSegment)?;
        let file_end = seg
            .vaddr
            .checked_add(seg.filesz)
            .ok_or(ElfError::BadSegment)?;
        entry_loaded |= seg.flags & PF_X != 0 && image.entry >= seg.vaddr && image.entry < file_end;
        if seg.memsz == 0 {
            continue;
        }
        for prior in &image.loads()[..i] {
            let prior_end = prior
                .vaddr
                .checked_add(prior.memsz)
                .ok_or(ElfError::BadSegment)?;
            if prior.memsz != 0 && seg.vaddr < prior_end && prior.vaddr < seg_end {
                return Err(ElfError::BadSegment);
            }
        }
    }
    if !entry_loaded {
        return Err(ElfError::BadSegment);
    }
    Ok(image)
}

/// True if every load segment (and the entry) sits in `[base, end)`.
pub fn loads_in_window(image: &ElfImage, base: u64, end: u64) -> bool {
    if image.entry < base || image.entry >= end {
        return false;
    }
    for s in image.loads() {
        if s.vaddr < base {
            return false;
        }
        match s.vaddr.checked_add(s.memsz) {
            Some(seg_end) if seg_end <= end => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write16(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn write32(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn write64(buf: &mut [u8], off: usize, v: u64) {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn minimal_exec_machine(entry: u64, vaddr: u64, payload: &[u8], machine: u16) -> [u8; 256] {
        let mut b = [0u8; 256];
        b[0..4].copy_from_slice(&ELFMAG);
        b[EI_CLASS] = ELFCLASS64;
        b[EI_DATA] = ELFDATA2LSB;
        b[EI_VERSION] = 1;
        b[EI_OSABI] = ELFOSABI_NONE;
        write16(&mut b, 16, ET_EXEC);
        write16(&mut b, 18, machine);
        write32(&mut b, 20, 1);
        write64(&mut b, 24, entry);
        write64(&mut b, 32, EHDR_SIZE as u64); // e_phoff
        write16(&mut b, 52, EHDR_SIZE as u16);
        write16(&mut b, 54, PHDR_SIZE as u16);
        write16(&mut b, 56, 1);
        // phdr at 64
        write32(&mut b, 64, PT_LOAD);
        write32(&mut b, 68, PF_R | PF_X);
        write64(&mut b, 72, 128); // p_offset
        write64(&mut b, 80, vaddr);
        write64(&mut b, 88, vaddr);
        write64(&mut b, 96, payload.len() as u64);
        write64(&mut b, 104, payload.len() as u64 + 8);
        write64(&mut b, 112, 0x1000);
        b[128..128 + payload.len()].copy_from_slice(payload);
        b
    }

    fn minimal_exec(entry: u64, vaddr: u64, payload: &[u8]) -> [u8; 256] {
        minimal_exec_machine(entry, vaddr, payload, EM_X86_64)
    }

    #[test]
    fn parse_static_exec() {
        let bytes = minimal_exec(0x0200_0100, 0x0200_0000, b"\x90\x90\x90\x90");
        let img = parse_elf64(&bytes).unwrap();
        assert_eq!(img.entry, 0x0200_0100);
        assert_eq!(img.n_loads, 1);
        assert_eq!(img.loads[0].vaddr, 0x0200_0000);
        assert_eq!(img.loads[0].filesz, 4);
        assert_eq!(img.loads[0].memsz, 12);
        assert!(loads_in_window(&img, 0x0200_0000, 0x0220_0000));
    }

    #[test]
    fn reject_pie_dyn() {
        let mut bytes = minimal_exec(0x1000, 0x1000, b"abcd");
        write16(&mut bytes, 16, 3); // ET_DYN
        assert_eq!(parse_elf64(&bytes).unwrap_err(), ElfError::NotExec);
    }

    #[test]
    fn reject_bad_magic() {
        let mut bytes = minimal_exec(0x1000, 0x1000, b"abcd");
        bytes[0] = 0;
        assert_eq!(parse_elf64(&bytes).unwrap_err(), ElfError::BadMagic);
    }

    #[test]
    fn reject_window() {
        let bytes = minimal_exec(0x1000, 0x1000, b"abcd");
        let img = parse_elf64(&bytes).unwrap();
        assert!(!loads_in_window(&img, 0x0200_0000, 0x0220_0000));
    }

    #[test]
    fn reject_truncated() {
        assert_eq!(parse_elf64(&[0x7F, b'E', b'L']), Err(ElfError::Truncated));
    }

    #[test]
    fn parse_static_riscv_exec() {
        let bytes = minimal_exec_machine(0x8200_0100, 0x8200_0000, b"\x13\x00\x00\x00", EM_RISCV);
        let img = parse_elf64(&bytes).unwrap();
        assert_eq!(img.entry, 0x8200_0100);
        assert_eq!(img.loads[0].vaddr, 0x8200_0000);
        assert!(loads_in_window(&img, 0x8200_0000, 0x8220_0000));
    }

    #[test]
    fn parse_static_aarch64_exec() {
        let bytes = minimal_exec_machine(0x4200_0100, 0x4200_0000, b"\x00\x00\x20\xd4", EM_AARCH64);
        let img = parse_elf64(&bytes).unwrap();
        assert_eq!(img.entry, 0x4200_0100);
        assert_eq!(img.loads[0].vaddr, 0x4200_0000);
        assert!(loads_in_window(&img, 0x4200_0000, 0x4220_0000));
    }

    #[test]
    fn reject_bad_ident() {
        let good = minimal_exec(0x1000, 0x1000, b"abcd");
        let mut b = good;
        b[EI_CLASS] = 1; // ELFCLASS32
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::Not64);
        let mut b = good;
        b[EI_DATA] = 2; // ELFDATA2MSB
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::NotLe);
        let mut b = good;
        b[EI_VERSION] = 0;
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadVersion);
        let mut b = good;
        write32(&mut b, 20, 2); // e_version
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadVersion);
    }

    #[test]
    fn reject_bad_phdr_table() {
        let good = minimal_exec(0x1000, 0x1000, b"abcd");
        let mut b = good;
        write16(&mut b, 52, 52); // e_ehsize
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadPhdr);
        let mut b = good;
        write16(&mut b, 54, 32); // e_phentsize
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadPhdr);
        let mut b = good;
        write16(&mut b, 56, 33); // e_phnum > 32
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadPhdr);
    }

    #[test]
    fn reject_empty_image() {
        let good = minimal_exec(0x1000, 0x1000, b"abcd");
        let mut b = good;
        write16(&mut b, 56, 0); // no program headers
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::Empty);
        let mut b = good;
        write32(&mut b, 64, 4); // only phdr is PT_NOTE, no PT_LOAD
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::Empty);
    }

    #[test]
    fn reject_too_many_loads() {
        let n = MAX_LOADS + 1;
        let mut b = [0u8; EHDR_SIZE + PHDR_SIZE * (MAX_LOADS + 1)];
        b[..EHDR_SIZE].copy_from_slice(&minimal_exec(0x1000, 0x1000, b"")[..EHDR_SIZE]);
        write16(&mut b, 56, n as u16);
        for i in 0..n {
            // Empty PT_LOAD (filesz = memsz = 0) is otherwise accepted.
            write32(&mut b, EHDR_SIZE + i * PHDR_SIZE, PT_LOAD);
        }
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::TooManyLoads);
        write16(&mut b, 56, MAX_LOADS as u16);
        assert_eq!(parse_elf64(&b).unwrap().n_loads, MAX_LOADS);
    }

    #[test]
    fn reject_bad_segment() {
        let good = minimal_exec(0x1000, 0x1000, b"abcd");
        let mut b = good;
        write64(&mut b, 104, 2); // p_memsz < p_filesz
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadSegment);
        let mut b = good;
        write64(&mut b, 72, 254); // p_offset + p_filesz = 258 > 256-byte file
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadSegment);
        let mut b = good;
        write64(&mut b, 72, u64::MAX); // p_offset + p_filesz overflows
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadSegment);
        let mut b = good;
        write64(&mut b, 80, 0); // p_vaddr 0 with memsz > 0
        assert_eq!(parse_elf64(&b).unwrap_err(), ElfError::BadSegment);
    }

    #[test]
    fn reject_other_machine() {
        let bytes = minimal_exec_machine(0x1000, 0x1000, b"abcd", 3); // EM_386
        assert_eq!(parse_elf64(&bytes).unwrap_err(), ElfError::BadMachine);
    }

    #[test]
    fn program_header_offsets_cannot_wrap_or_panic() {
        for offset in [
            u64::MAX,
            u64::MAX - PHDR_SIZE as u64 + 1,
            u32::MAX as u64,
            240,
        ] {
            let mut bytes = minimal_exec(0x1000, 0x1000, b"code");
            write64(&mut bytes, 32, offset);
            assert_eq!(parse_elf64(&bytes), Err(ElfError::Truncated));
        }
        let mut bytes = minimal_exec(0x1000, 0x1000, b"code");
        write64(&mut bytes, 32, 256 - PHDR_SIZE as u64);
        write16(&mut bytes, 56, 2); // First header fits; the complete table does not.
        assert_eq!(parse_elf64(&bytes), Err(ElfError::Truncated));
    }

    #[test]
    fn wrapping_segment_memory_span_is_rejected_by_parser() {
        let mut bytes = minimal_exec(u64::MAX - 3, u64::MAX - 3, b"code");
        assert_eq!(parse_elf64(&bytes), Err(ElfError::BadSegment));
        write64(&mut bytes, 80, u64::MAX - 12);
        assert!(parse_elf64(&bytes).is_ok()); // Exclusive end may equal u64::MAX.
    }

    #[test]
    fn boot_preflight_binds_each_supported_machine_to_native_image() {
        let machines = [
            (EM_X86_64, 0x0200_0000),
            (EM_RISCV, 0x8200_0000),
            (EM_AARCH64, 0x4200_0000),
        ];
        for (machine, base) in machines {
            let bytes = minimal_exec_machine(base, base, b"code", machine);
            for (expected, _) in machines {
                let result = parse_elf64_for_load(&bytes, expected, base, base + 0x20_0000);
                if expected == machine {
                    assert!(result.is_ok());
                } else {
                    assert_eq!(result, Err(ElfError::BadMachine));
                }
            }
        }
    }

    #[test]
    fn boot_entry_must_be_file_backed_and_executable() {
        let good = minimal_exec(0x1000, 0x1000, b"code");
        for entry in [0x1000, 0x1003] {
            let mut bytes = good;
            write64(&mut bytes, 24, entry);
            assert!(parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000).is_ok());
        }
        for entry in [0x1004, 0x100B, 0x1010, 0x2FFF] {
            let mut bytes = good;
            write64(&mut bytes, 24, entry); // BSS, exclusive tail, or an image gap.
            assert_eq!(
                parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000),
                Err(ElfError::BadSegment)
            );
        }
        for flags in [PF_R, PF_R | PF_W, 0] {
            let mut bytes = good;
            write32(&mut bytes, 68, flags);
            assert_eq!(
                parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000),
                Err(ElfError::BadSegment)
            );
        }
        let mut bytes = good;
        write64(&mut bytes, 96, 0); // An executable zero-fill-only segment is not code.
        assert_eq!(
            parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000),
            Err(ElfError::BadSegment)
        );
    }

    fn two_loads(second: u64) -> [u8; 512] {
        let mut bytes = [0; 512];
        bytes[..EHDR_SIZE + PHDR_SIZE]
            .copy_from_slice(&minimal_exec(0x1000, 0x1000, b"code")[..EHDR_SIZE + PHDR_SIZE]);
        write16(&mut bytes, 56, 2);
        write64(&mut bytes, 72, 256);
        write64(&mut bytes, 104, 16);
        let off = EHDR_SIZE + PHDR_SIZE;
        write32(&mut bytes, off, PT_LOAD);
        write32(&mut bytes, off + 4, PF_R | PF_X);
        write64(&mut bytes, off + 8, 320);
        write64(&mut bytes, off + 16, second);
        write64(&mut bytes, off + 32, 4);
        write64(&mut bytes, off + 40, 16);
        bytes[256..260].copy_from_slice(b"code");
        bytes[320..324].copy_from_slice(b"next");
        bytes
    }

    #[test]
    fn boot_loads_reject_file_and_zero_fill_overlaps_but_allow_adjacency() {
        for second in [0x1000, 0x1002, 0x1004, 0x100F] {
            let bytes = two_loads(second);
            assert_eq!(
                parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000),
                Err(ElfError::BadSegment)
            );
        }
        for second in [0x1010, 0x1020] {
            let mut bytes = two_loads(second);
            assert!(parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000).is_ok());
            // Program-header order need not match address order; entry can be
            // in a later executable segment while the first is read-only.
            write32(&mut bytes, 68, PF_R);
            write64(&mut bytes, 24, second);
            assert!(parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000).is_ok());
            let (first, rest) = bytes[EHDR_SIZE..EHDR_SIZE + 2 * PHDR_SIZE].split_at_mut(PHDR_SIZE);
            first.swap_with_slice(rest);
            assert!(parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000).is_ok());
        }
    }

    #[test]
    fn boot_preflight_checks_complete_window_and_empty_segments() {
        let bytes = two_loads(0x2000);
        for (base, end) in [
            (0x1000, 0x200F),
            (0x1001, 0x3000),
            (0x1000, 0x1000),
            (0x3000, 0x1000),
        ] {
            assert_eq!(
                parse_elf64_for_load(&bytes, EM_X86_64, base, end),
                Err(ElfError::BadSegment)
            );
        }
        let mut bytes = two_loads(0x1002);
        write64(&mut bytes, EHDR_SIZE + PHDR_SIZE + 32, 0);
        write64(&mut bytes, EHDR_SIZE + PHDR_SIZE + 40, 0);
        // Empty PT_LOAD cannot overwrite code and does not overlap its range.
        assert!(parse_elf64_for_load(&bytes, EM_X86_64, 0x1000, 0x3000).is_ok());
    }

}
