//! AETHFS01 boot disk: named files packed into a raw image.
//!
//! Documented subset — **not** a filesystem, **not** POSIX, **not**
//! GPT/FAT. virtio-blk copies sectors into a reserved window; the
//! kernel [`parse_bootfs`]s this header and [`crate::ramfs::RamFs::seed`]s
//! the same `/init` / `/probe` names the loader already opens.
//!
//! Layout (little-endian):
//!
//! ```text
//! 0x00  magic     8  b"AETHFS01"
//! 0x08  nfiles    4
//! 0x0C  flags     4  must be 0
//! 0x10  entries[n]
//!         name    16  '/' + [A-Za-z0-9._-]+, NUL-padded
//!         offset  4   byte offset from start of image
//!         size    4
//! then file payloads (no overlap; must sit inside the image)
//! ```

use crate::ramfs::{RamFs, RamFsError, INIT_PATH, PROBE_PATH};

/// On-disk magic. Frozen for `scripts/mkbootfs.py` + this parser.
pub const BOOTFS_MAGIC: [u8; 8] = *b"AETHFS01";
pub const BOOTFS_HDR: usize = 16;
pub const BOOTFS_ENT: usize = 24;
pub const BOOTFS_NAME: usize = 16;
pub const BOOTFS_MAX_FILES: usize = 8;
pub const BOOTFS_SECTOR: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootFsError {
    BadMagic,
    Truncated,
    BadFlags,
    BadEntry,
    TooMany,
    Empty,
    NoRoom,
}

/// One named payload borrowed from the image bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootFsFile<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// Parsed directory. Allocation-free; files borrow `image`.
#[derive(Clone, Copy, Debug)]
pub struct BootFs<'a> {
    files: [Option<BootFsFile<'a>>; BOOTFS_MAX_FILES],
    n: usize,
}

impl<'a> BootFs<'a> {
    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = BootFsFile<'a>> + '_ {
        self.files[..self.n].iter().filter_map(|f| *f)
    }

    pub fn get(&self, name: &str) -> Option<&'a [u8]> {
        self.iter().find(|f| f.name == name).map(|f| f.data)
    }

    /// Seed `/init` (and `/probe` if present). Missing `/init` is an error.
    pub fn seed_ramfs(&self, fs: &mut RamFs<'a>) -> Result<usize, RamFsError> {
        let init = self.get(INIT_PATH).ok_or(RamFsError::NotFound)?;
        fs.seed(INIT_PATH, init)?;
        let mut n = 1;
        if let Some(probe) = self.get(PROBE_PATH) {
            fs.seed(PROBE_PATH, probe)?;
            n += 1;
        }
        Ok(n)
    }
}

/// Parse an AETHFS01 image. Rejects overlap, OOB, empty names, and
/// `flags != 0`.
pub fn parse_bootfs(image: &[u8]) -> Result<BootFs<'_>, BootFsError> {
    if image.len() < BOOTFS_HDR {
        return Err(BootFsError::Truncated);
    }
    if image[..8] != BOOTFS_MAGIC {
        return Err(BootFsError::BadMagic);
    }
    let nfiles = u32::from_le_bytes(image[8..12].try_into().unwrap()) as usize;
    let flags = u32::from_le_bytes(image[12..16].try_into().unwrap());
    if flags != 0 {
        return Err(BootFsError::BadFlags);
    }
    if nfiles == 0 {
        return Err(BootFsError::Empty);
    }
    if nfiles > BOOTFS_MAX_FILES {
        return Err(BootFsError::TooMany);
    }
    let dir_end = BOOTFS_HDR
        .checked_add(
            nfiles
                .checked_mul(BOOTFS_ENT)
                .ok_or(BootFsError::Truncated)?,
        )
        .ok_or(BootFsError::Truncated)?;
    if image.len() < dir_end {
        return Err(BootFsError::Truncated);
    }

    let mut files: [Option<BootFsFile<'_>>; BOOTFS_MAX_FILES] = [None; BOOTFS_MAX_FILES];
    let mut spans: [(usize, usize); BOOTFS_MAX_FILES] = [(0, 0); BOOTFS_MAX_FILES];
    for i in 0..nfiles {
        let e = BOOTFS_HDR + i * BOOTFS_ENT;
        let raw_name = &image[e..e + BOOTFS_NAME];
        let name_len = raw_name.iter().position(|&b| b == 0).unwrap_or(BOOTFS_NAME);
        if !valid_name(&raw_name[..name_len]) || raw_name[name_len..].iter().any(|&b| b != 0) {
            return Err(BootFsError::BadEntry);
        }
        let name =
            core::str::from_utf8(&raw_name[..name_len]).map_err(|_| BootFsError::BadEntry)?;
        let off = u32::from_le_bytes(image[e + 16..e + 20].try_into().unwrap()) as usize;
        let size = u32::from_le_bytes(image[e + 20..e + 24].try_into().unwrap()) as usize;
        let end = off.checked_add(size).ok_or(BootFsError::BadEntry)?;
        if off < dir_end || end > image.len() {
            return Err(BootFsError::BadEntry);
        }
        for j in 0..i {
            let (a0, a1) = spans[j];
            if ranges_overlap(a0, a1, off, end) {
                return Err(BootFsError::BadEntry);
            }
            if files[j].map(|p| p.name) == Some(name) {
                return Err(BootFsError::BadEntry);
            }
        }
        spans[i] = (off, end);
        files[i] = Some(BootFsFile {
            name,
            data: &image[off..end],
        });
    }
    Ok(BootFs { files, n: nfiles })
}

/// Pack named files into `out`. Returns bytes written (padded to a
/// sector so QEMU `-drive format=raw` has a whole number of blocks).
/// Validate every name, duplicate and on-disk extent before touching `out`;
/// every refusal leaves the complete output buffer unchanged.
pub fn pack_bootfs(files: &[(&str, &[u8])], out: &mut [u8]) -> Result<usize, BootFsError> {
    if files.is_empty() {
        return Err(BootFsError::Empty);
    }
    if files.len() > BOOTFS_MAX_FILES {
        return Err(BootFsError::TooMany);
    }
    let dir_end = BOOTFS_HDR + files.len() * BOOTFS_ENT;
    let mut cursor = dir_end;
    for (i, (name, data)) in files.iter().enumerate() {
        if !valid_name(name.as_bytes()) || files[..i].iter().any(|(prior, _)| prior == name) {
            return Err(BootFsError::BadEntry);
        }
        u32::try_from(data.len()).map_err(|_| BootFsError::NoRoom)?;
        cursor = cursor.checked_add(data.len()).ok_or(BootFsError::NoRoom)?;
        u32::try_from(cursor).map_err(|_| BootFsError::NoRoom)?;
    }
    let padded = cursor
        .checked_add(BOOTFS_SECTOR - 1)
        .ok_or(BootFsError::NoRoom)?
        & !(BOOTFS_SECTOR - 1);
    if out.len() < padded {
        return Err(BootFsError::NoRoom);
    }
    out[..padded].fill(0);
    out[..8].copy_from_slice(&BOOTFS_MAGIC);
    out[8..12].copy_from_slice(&(files.len() as u32).to_le_bytes());
    out[12..16].copy_from_slice(&0u32.to_le_bytes());
    let mut data_off = dir_end;
    for (i, (name, data)) in files.iter().enumerate() {
        let e = BOOTFS_HDR + i * BOOTFS_ENT;
        let nb = name.as_bytes();
        out[e..e + nb.len()].copy_from_slice(nb);
        out[e + 16..e + 20].copy_from_slice(&(data_off as u32).to_le_bytes());
        out[e + 20..e + 24].copy_from_slice(&(data.len() as u32).to_le_bytes());
        out[data_off..data_off + data.len()].copy_from_slice(data);
        data_off += data.len();
    }
    Ok(padded)
}

fn valid_name(name: &[u8]) -> bool {
    (2..=BOOTFS_NAME).contains(&name.len())
        && name[0] == b'/'
        && name[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}

fn ranges_overlap(a0: usize, a1: usize, b0: usize, b1: usize) -> bool {
    a0 < b1 && b0 < a1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_parse_seed_init_and_probe() {
        let init = b"\x7fELF-init-bytes";
        let probe = b"\x7fELF-probe-bytes";
        let mut img = [0u8; 512];
        let n = pack_bootfs(&[(INIT_PATH, init), (PROBE_PATH, probe)], &mut img).unwrap();
        assert_eq!(n, 512);
        assert_eq!(&img[..8], &BOOTFS_MAGIC);

        let fs_img = parse_bootfs(&img[..n]).unwrap();
        assert_eq!(fs_img.len(), 2);
        assert_eq!(fs_img.get(INIT_PATH), Some(init.as_slice()));
        assert_eq!(fs_img.get(PROBE_PATH), Some(probe.as_slice()));

        let mut ram = RamFs::new();
        assert_eq!(fs_img.seed_ramfs(&mut ram).unwrap(), 2);
        assert_eq!(ram.bytes(INIT_PATH).unwrap(), init);
        assert_eq!(ram.bytes(PROBE_PATH).unwrap(), probe);
    }

    #[test]
    fn pack_parse_init_only() {
        let init = b"just-init";
        let mut img = [0u8; 512];
        let n = pack_bootfs(&[(INIT_PATH, init)], &mut img).unwrap();
        let fs_img = parse_bootfs(&img[..n]).unwrap();
        let mut ram = RamFs::new();
        assert_eq!(fs_img.seed_ramfs(&mut ram).unwrap(), 1);
        assert!(ram.contains(INIT_PATH));
        assert!(!ram.contains(PROBE_PATH));
    }

    #[test]
    fn refuse_bad_magic_and_flags() {
        let mut img = [0u8; 64];
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadMagic);
        img[..8].copy_from_slice(&BOOTFS_MAGIC);
        img[8..12].copy_from_slice(&1u32.to_le_bytes());
        img[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadFlags);
    }

    #[test]
    fn refuse_truncated_and_oob() {
        assert_eq!(parse_bootfs(b"AETHFS").unwrap_err(), BootFsError::Truncated);
        let mut img = [0u8; 32];
        img[..8].copy_from_slice(&BOOTFS_MAGIC);
        img[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::Truncated);

        let mut img = [0u8; 64];
        img[..8].copy_from_slice(&BOOTFS_MAGIC);
        img[8..12].copy_from_slice(&1u32.to_le_bytes());
        img[16] = b'/';
        img[17] = b'a';
        img[32..36].copy_from_slice(&100u32.to_le_bytes());
        img[36..40].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadEntry);
    }

    #[test]
    fn refuse_empty_and_too_many() {
        let mut img = [0u8; 16];
        img[..8].copy_from_slice(&BOOTFS_MAGIC);
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::Empty);
        img[8..12].copy_from_slice(&9u32.to_le_bytes());
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::TooMany);
        assert_eq!(pack_bootfs(&[], &mut img).unwrap_err(), BootFsError::Empty);
    }

    #[test]
    fn refuse_duplicate_names() {
        let mut img = [0u8; 512];
        assert_eq!(
            pack_bootfs(&[(INIT_PATH, b"a"), (INIT_PATH, b"b")], &mut img),
            Err(BootFsError::BadEntry)
        );
        let n = pack_bootfs(&[(INIT_PATH, b"a"), (PROBE_PATH, b"b")], &mut img).unwrap();
        let name = img[BOOTFS_HDR..BOOTFS_HDR + BOOTFS_NAME].to_vec();
        img[BOOTFS_HDR + BOOTFS_ENT..BOOTFS_HDR + BOOTFS_ENT + BOOTFS_NAME].copy_from_slice(&name);
        assert_eq!(parse_bootfs(&img[..n]).unwrap_err(), BootFsError::BadEntry);
    }

    #[test]
    fn pack_refusals_leave_every_output_byte_unchanged() {
        let mut img = [0xa5; 512];
        for bad in [
            "bad",
            "/",
            "/bad/name",
            "/bad name",
            "/bad\0tail",
            "/é",
            "/0123456789abcdef",
        ] {
            assert_eq!(
                pack_bootfs(&[(INIT_PATH, b"ok"), (bad, b"bad")], &mut img),
                Err(BootFsError::BadEntry)
            );
            assert_eq!(img, [0xa5; 512]);
        }
        assert_eq!(
            pack_bootfs(&[(INIT_PATH, b"a"), (INIT_PATH, b"b")], &mut img),
            Err(BootFsError::BadEntry)
        );
        assert_eq!(img, [0xa5; 512]);
        assert_eq!(
            pack_bootfs(&[(INIT_PATH, &[0; 512])], &mut img),
            Err(BootFsError::NoRoom)
        );
        assert_eq!(img, [0xa5; 512]);
        assert_eq!(pack_bootfs(&[], &mut img), Err(BootFsError::Empty));
        assert_eq!(img, [0xa5; 512]);
        assert_eq!(
            pack_bootfs(
                &[(INIT_PATH, b"x".as_slice()); BOOTFS_MAX_FILES + 1],
                &mut img
            ),
            Err(BootFsError::TooMany)
        );
        assert_eq!(img, [0xa5; 512]);
    }

    #[test]
    fn parser_refuses_noncanonical_names_and_nonzero_padding() {
        for bad in [b"xinit".as_slice(), b"/a/b", b"/a b", b"/\xff", b"/a\0tail"] {
            let mut img = [0; 512];
            pack_bootfs(&[(INIT_PATH, b"ok")], &mut img).unwrap();
            img[BOOTFS_HDR..BOOTFS_HDR + BOOTFS_NAME].fill(0);
            img[BOOTFS_HDR..BOOTFS_HDR + bad.len()].copy_from_slice(bad);
            assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadEntry);
        }
    }

    #[test]
    fn full_width_and_punctuation_names_roundtrip_without_truncation() {
        let mut img = [0; 512];
        for name in ["/0123456789abcde", "/A_z-9.bin"] {
            let n = pack_bootfs(&[(name, b"payload")], &mut img).unwrap();
            assert_eq!(
                parse_bootfs(&img[..n]).unwrap().get(name),
                Some(b"payload".as_slice())
            );
        }
    }

    #[test]
    fn packer_matches_the_python_two_file_golden_layout() {
        // Same independent byte assertions as scripts/test_mkbootfs.py.
        // Keep the frozen producer contract aligned without a new dependency.
        let mut img = [0xa5; 512];
        assert_eq!(
            pack_bootfs(&[(INIT_PATH, b"abc"), (PROBE_PATH, b"defg")], &mut img),
            Ok(512)
        );
        assert_eq!(&img[..8], &BOOTFS_MAGIC);
        assert_eq!(&img[8..16], &[2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&img[16..32], b"/init\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&img[32..40], &[64, 0, 0, 0, 3, 0, 0, 0]);
        assert_eq!(&img[40..56], b"/probe\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(&img[56..64], &[67, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(&img[64..71], b"abcdefg");
        assert!(img[71..].iter().all(|&b| b == 0));
    }

    fn entry(img: &mut [u8], i: usize, name: &[u8], off: u32, size: u32) {
        let e = BOOTFS_HDR + i * BOOTFS_ENT;
        img[e..e + BOOTFS_NAME].fill(0);
        img[e..e + name.len()].copy_from_slice(name);
        img[e + 16..e + 20].copy_from_slice(&off.to_le_bytes());
        img[e + 20..e + 24].copy_from_slice(&size.to_le_bytes());
    }

    fn header(img: &mut [u8], nfiles: u32) {
        img[..8].copy_from_slice(&BOOTFS_MAGIC);
        img[8..12].copy_from_slice(&nfiles.to_le_bytes());
        img[12..16].fill(0);
    }

    #[test]
    fn parser_refuses_overlapping_payloads_but_admits_adjacent_ones() {
        // Directory for two files ends at 16 + 2 * 24 = 64.
        let mut img = [0u8; 128];
        header(&mut img, 2);
        entry(&mut img, 0, b"/init", 64, 8);
        entry(&mut img, 1, b"/probe", 71, 8);
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadEntry);
        // Same pair in the other directory order is refused too.
        entry(&mut img, 0, b"/probe", 71, 8);
        entry(&mut img, 1, b"/init", 64, 8);
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadEntry);
        // Touching end-to-start is not an overlap.
        entry(&mut img, 1, b"/init", 71, 8);
        entry(&mut img, 0, b"/probe", 64, 7);
        let fs_img = parse_bootfs(&img).unwrap();
        assert_eq!(fs_img.get(PROBE_PATH).unwrap().len(), 7);
        assert_eq!(fs_img.get(INIT_PATH).unwrap().len(), 8);
    }

    #[test]
    fn parser_refuses_payload_starting_inside_the_directory() {
        let mut img = [0u8; 128];
        header(&mut img, 1);
        // dir_end = 40: a payload at 39 would alias the last entry byte.
        entry(&mut img, 0, b"/init", 39, 4);
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadEntry);
        entry(&mut img, 0, b"/init", 0, 4);
        assert_eq!(parse_bootfs(&img).unwrap_err(), BootFsError::BadEntry);
        entry(&mut img, 0, b"/init", 40, 4);
        assert_eq!(
            parse_bootfs(&img).unwrap().get(INIT_PATH),
            Some(&img[40..44])
        );
    }

    #[test]
    fn parser_refuses_payload_ending_past_a_truncated_image() {
        let mut img = [0u8; 512];
        pack_bootfs(&[(INIT_PATH, b"0123456789")], &mut img).unwrap();
        // Payload is img[40..50]; a copy cut at 49 bytes loses its last byte.
        assert_eq!(parse_bootfs(&img[..49]).unwrap_err(), BootFsError::BadEntry);
        assert_eq!(
            parse_bootfs(&img[..50]).unwrap().get(INIT_PATH),
            Some(b"0123456789".as_slice())
        );
        // A cut inside the directory is Truncated, not BadEntry.
        let mut two = [0u8; 512];
        pack_bootfs(&[(INIT_PATH, b"a"), (PROBE_PATH, b"b")], &mut two).unwrap();
        assert_eq!(
            parse_bootfs(&two[..63]).unwrap_err(),
            BootFsError::Truncated
        );
    }

    #[test]
    fn seed_without_init_is_not_found_and_seeds_nothing() {
        let mut img = [0u8; 512];
        let n = pack_bootfs(&[(PROBE_PATH, b"probe-only")], &mut img).unwrap();
        let fs_img = parse_bootfs(&img[..n]).unwrap();
        assert_eq!(fs_img.get(INIT_PATH), None);
        let mut ram = RamFs::new();
        assert_eq!(fs_img.seed_ramfs(&mut ram), Err(RamFsError::NotFound));
        assert!(ram.is_empty());
        assert!(!ram.contains(PROBE_PATH));
    }

    #[test]
    fn max_files_roundtrip_in_directory_order() {
        let names = [
            "/init", "/probe", "/a", "/b", "/c.bin", "/d_e", "/f-g", "/Z9",
        ];
        let mut files = [("", b"".as_slice()); BOOTFS_MAX_FILES];
        for (i, name) in names.iter().enumerate() {
            files[i] = (name, &b"01234567"[..=i]);
        }
        let mut img = [0u8; 512];
        let n = pack_bootfs(&files, &mut img).unwrap();
        let fs_img = parse_bootfs(&img[..n]).unwrap();
        assert_eq!(fs_img.len(), BOOTFS_MAX_FILES);
        assert!(!fs_img.is_empty());
        for (i, f) in fs_img.iter().enumerate() {
            assert_eq!(f.name, names[i]);
            assert_eq!(f.data.len(), i + 1);
        }
        assert_eq!(fs_img.get("/missing"), None);
        let mut ram = RamFs::new();
        assert_eq!(fs_img.seed_ramfs(&mut ram), Ok(2));
        assert!(!ram.contains("/a"), "only /init and /probe are seeded");
    }

    #[test]
    fn pack_pads_to_whole_sectors_and_refuses_one_byte_short() {
        // Header + one entry = 40 bytes; 472-byte payload ends exactly at 512.
        let exact = [7u8; 472];
        let mut img = [0xa5u8; 1024];
        assert_eq!(pack_bootfs(&[(INIT_PATH, &exact)], &mut img), Ok(512));
        assert!(
            img[512..].iter().all(|&b| b == 0xa5),
            "bytes past the image untouched"
        );

        // One more byte spills into a second sector, zero-padded.
        let spill = [7u8; 473];
        assert_eq!(pack_bootfs(&[(INIT_PATH, &spill)], &mut img), Ok(1024));
        assert!(img[513..1024].iter().all(|&b| b == 0));
        assert_eq!(
            parse_bootfs(&img).unwrap().get(INIT_PATH),
            Some(spill.as_slice())
        );

        let mut short = [0xa5u8; 1023];
        assert_eq!(
            pack_bootfs(&[(INIT_PATH, &spill)], &mut short),
            Err(BootFsError::NoRoom)
        );
        assert!(short.iter().all(|&b| b == 0xa5));
    }

    #[test]
    fn zero_length_files_roundtrip_and_seed() {
        let mut img = [0u8; 512];
        let n = pack_bootfs(&[(INIT_PATH, b""), (PROBE_PATH, b"")], &mut img).unwrap();
        assert_eq!(n, 512);
        let fs_img = parse_bootfs(&img[..n]).unwrap();
        assert_eq!(fs_img.get(INIT_PATH), Some(b"".as_slice()));
        assert_eq!(fs_img.get(PROBE_PATH), Some(b"".as_slice()));
        let mut ram = RamFs::new();
        assert_eq!(fs_img.seed_ramfs(&mut ram), Ok(2));
        assert_eq!(ram.bytes(INIT_PATH), Ok(b"".as_slice()));
    }

    #[test]
    fn layout_constants_frozen() {
        assert_eq!(&BOOTFS_MAGIC, b"AETHFS01");
        assert_eq!(BOOTFS_HDR, 16);
        assert_eq!(BOOTFS_ENT, 24);
        assert_eq!(BOOTFS_NAME, 16);
        assert_eq!(BOOTFS_MAX_FILES, 8);
        assert_eq!(BOOTFS_SECTOR, 512);
    }
}
