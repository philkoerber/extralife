// SPDX-License-Identifier: MIT

//! Validated ELF32 loading plans for flat PS2 RAM boot, not the hardware BIOS.
//!
//! Independently implemented from the ELF gABI header and program-header formats:
//! <https://gabi.xinuos.com/elf/02-eheader.html> and
//! <https://gabi.xinuos.com/elf/07-pheader.html>.
//! We use `p_vaddr`, deliberately ignore `p_paddr`, and treat RAM aliases as the
//! same physical bytes (including when checking the entry instruction). Section
//! headers and MIPS `e_flags` are not interpreted; R5900 toolchain flags vary.
//! There is no relocation or dynamic-linking support.
//!
//! Parsing never writes RAM. The caller must clear ALL RAM after parsing succeeds
//! and before copying ANY segment, thereby zeroing BSS without erasing another
//! segment's initialized bytes. Overlapping nonempty `p_memsz` ranges are rejected.

use crate::bus::{ram_offset, RAM_SIZE};
use std::fmt;

const ELF_HEADER_SIZE: usize = 52;
const PROGRAM_HEADER_SIZE: usize = 32;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PF_X: u32 = 1;

#[derive(Debug)]
pub(crate) struct ElfImage<'a> {
    /// Original virtual entry address, including any RAM alias bits.
    pub entry: u32,
    /// Exclusive highest physical PT_LOAD memory end, including BSS. Startup
    /// HLE uses this to keep stack/heap allocations out of the loaded image.
    pub memory_end: u32,
    /// Load segments in program-header order, including valid empty segments.
    pub segments: Vec<Segment<'a>>,
}

#[derive(Debug)]
pub(crate) struct Segment<'a> {
    /// Physical byte offset in main RAM, not an ELF file offset.
    pub offset: usize,
    /// Borrowed initialized bytes; BSS is supplied by the caller's RAM clear.
    pub data: &'a [u8],
}

/// Invalid or unsupported flat-boot ELF input. Segment indices are zero-based
/// program-header indices, including intervening non-load headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElfError {
    HeaderTooShort {
        len: usize,
    },
    InvalidMagic,
    UnsupportedClass(u8),
    UnsupportedEncoding(u8),
    UnsupportedIdentVersion(u8),
    UnsupportedType(u16),
    UnsupportedMachine(u16),
    UnsupportedVersion(u32),
    InvalidHeaderSize(u16),
    InvalidProgramHeaderSize(u16),
    InvalidProgramHeaderCount(u16),
    InvalidProgramHeaderOffset(u32),
    ProgramHeaderTableOutOfBounds {
        offset: u32,
        count: u16,
        file_size: usize,
    },
    DynamicLinkingUnsupported {
        index: usize,
        kind: u32,
    },
    FileSizeExceedsMemory {
        index: usize,
        filesz: u32,
        memsz: u32,
    },
    InvalidAlignment {
        index: usize,
        align: u32,
    },
    MisalignedSegment {
        index: usize,
        offset: u32,
        address: u32,
        align: u32,
    },
    SegmentFileOutOfBounds {
        index: usize,
        offset: u32,
        size: u32,
        file_size: usize,
    },
    SegmentOutsideRam {
        index: usize,
        address: u32,
        size: u32,
    },
    OverlappingSegments {
        first: usize,
        second: usize,
    },
    NoLoadSegments,
    MisalignedEntry {
        entry: u32,
    },
    EntryOutsideRam {
        entry: u32,
    },
    EntryNotExecutable {
        entry: u32,
    },
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeaderTooShort { len } => {
                write!(f, "ELF header needs {ELF_HEADER_SIZE} bytes, file has {len}")
            }
            Self::InvalidMagic => write!(f, "invalid ELF magic"),
            Self::UnsupportedClass(value) => write!(f, "ELF class {value} is not ELF32 (1)"),
            Self::UnsupportedEncoding(value) => {
                write!(f, "ELF encoding {value} is not little endian (1)")
            }
            Self::UnsupportedIdentVersion(value) => {
                write!(f, "ELF identification version {value} is not 1")
            }
            Self::UnsupportedType(value) => {
                write!(f, "ELF type {value:#x} is not ET_EXEC (2)")
            }
            Self::UnsupportedMachine(value) => {
                write!(f, "ELF machine {value} is not EM_MIPS (8)")
            }
            Self::UnsupportedVersion(value) => write!(f, "ELF header version {value} is not 1"),
            Self::InvalidHeaderSize(value) => {
                write!(f, "ELF header size {value} is not {ELF_HEADER_SIZE}")
            }
            Self::InvalidProgramHeaderSize(value) => {
                write!(f, "ELF program-header size {value} is not {PROGRAM_HEADER_SIZE}")
            }
            Self::InvalidProgramHeaderCount(value) => {
                write!(f, "invalid ELF program-header count {value}: zero and PN_XNUM are unsupported")
            }
            Self::InvalidProgramHeaderOffset(value) => {
                write!(f, "ELF program-header offset {value:#x} overlaps the ELF header")
            }
            Self::ProgramHeaderTableOutOfBounds { offset, count, file_size } => write!(
                f,
                "ELF program-header table at {offset:#x} with {count} entries exceeds file size {file_size:#x}"
            ),
            Self::DynamicLinkingUnsupported { index, kind } => write!(
                f,
                "ELF program header {index} has dynamic-linking type {kind} (PT_DYNAMIC/PT_INTERP)"
            ),
            Self::FileSizeExceedsMemory { index, filesz, memsz } => write!(
                f,
                "ELF segment {index} file size {filesz:#x} exceeds memory size {memsz:#x}"
            ),
            Self::InvalidAlignment { index, align } => write!(
                f,
                "ELF segment {index} alignment {align:#x} is not zero or a power of two"
            ),
            Self::MisalignedSegment { index, offset, address, align } => write!(
                f,
                "ELF segment {index} file offset {offset:#x} and virtual address {address:#010x} are not congruent modulo {align:#x}"
            ),
            Self::SegmentFileOutOfBounds { index, offset, size, file_size } => write!(
                f,
                "ELF segment {index} file span at {offset:#x} of size {size:#x} exceeds file size {file_size:#x}"
            ),
            Self::SegmentOutsideRam { index, address, size } => write!(
                f,
                "ELF segment {index} virtual range at {address:#010x} of size {size:#x} is not wholly in main RAM"
            ),
            Self::OverlappingSegments { first, second } => {
                write!(f, "ELF segments {first} and {second} have overlapping physical RAM ranges")
            }
            Self::NoLoadSegments => write!(f, "ELF has no nonempty PT_LOAD memory segment"),
            Self::MisalignedEntry { entry } => {
                write!(f, "ELF entry {entry:#010x} is not four-byte aligned")
            }
            Self::EntryOutsideRam { entry } => {
                write!(f, "ELF entry instruction at {entry:#010x} is not wholly in main RAM")
            }
            Self::EntryNotExecutable { entry } => write!(
                f,
                "ELF entry instruction at {entry:#010x} is not wholly inside the file-backed bytes of an executable PT_LOAD segment"
            ),
        }
    }
}

impl std::error::Error for ElfError {}

impl<'a> ElfImage<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ElfError> {
        let header = bytes
            .get(..ELF_HEADER_SIZE)
            .ok_or(ElfError::HeaderTooShort { len: bytes.len() })?;
        if &header[..4] != b"\x7fELF" {
            return Err(ElfError::InvalidMagic);
        }
        if header[4] != 1 {
            return Err(ElfError::UnsupportedClass(header[4]));
        }
        if header[5] != 1 {
            return Err(ElfError::UnsupportedEncoding(header[5]));
        }
        if header[6] != 1 {
            return Err(ElfError::UnsupportedIdentVersion(header[6]));
        }
        let elf_type = read_u16(header, 16);
        if elf_type != 2 {
            return Err(ElfError::UnsupportedType(elf_type));
        }
        let machine = read_u16(header, 18);
        if machine != 8 {
            return Err(ElfError::UnsupportedMachine(machine));
        }
        let version = read_u32(header, 20);
        if version != 1 {
            return Err(ElfError::UnsupportedVersion(version));
        }
        let ehsize = read_u16(header, 40);
        if usize::from(ehsize) != ELF_HEADER_SIZE {
            return Err(ElfError::InvalidHeaderSize(ehsize));
        }
        let phentsize = read_u16(header, 42);
        if usize::from(phentsize) != PROGRAM_HEADER_SIZE {
            return Err(ElfError::InvalidProgramHeaderSize(phentsize));
        }
        let phnum = read_u16(header, 44);
        if phnum == 0 || phnum == u16::MAX {
            return Err(ElfError::InvalidProgramHeaderCount(phnum));
        }
        let phoff = read_u32(header, 28);
        if phoff < ELF_HEADER_SIZE as u32 {
            return Err(ElfError::InvalidProgramHeaderOffset(phoff));
        }
        let table = usize::from(phnum)
            .checked_mul(PROGRAM_HEADER_SIZE)
            .and_then(|size| file_span(bytes, phoff, size))
            .ok_or(ElfError::ProgramHeaderTableOutOfBounds {
                offset: phoff,
                count: phnum,
                file_size: bytes.len(),
            })?;

        let entry = read_u32(header, 24);
        if entry & 3 != 0 {
            return Err(ElfError::MisalignedEntry { entry });
        }
        let (entry_start, entry_end) =
            ram_range(entry, 4).ok_or(ElfError::EntryOutsideRam { entry })?;
        let mut executable_entry = false;
        let mut segments = Vec::new();
        let mut memory_ranges = Vec::new();

        for (index, ph) in table.chunks_exact(PROGRAM_HEADER_SIZE).enumerate() {
            let kind = read_u32(ph, 0);
            if kind == PT_DYNAMIC || kind == PT_INTERP {
                return Err(ElfError::DynamicLinkingUnsupported { index, kind });
            }
            if kind != PT_LOAD {
                continue;
            }
            let file_offset = read_u32(ph, 4);
            let address = read_u32(ph, 8);
            // p_paddr (offset 12) is intentionally unused for flat ELF boot.
            let filesz = read_u32(ph, 16);
            let memsz = read_u32(ph, 20);
            let flags = read_u32(ph, 24);
            let align = read_u32(ph, 28);
            if filesz > memsz {
                return Err(ElfError::FileSizeExceedsMemory {
                    index,
                    filesz,
                    memsz,
                });
            }
            if align > 1 {
                if !align.is_power_of_two() {
                    return Err(ElfError::InvalidAlignment { index, align });
                }
                if file_offset % align != address % align {
                    return Err(ElfError::MisalignedSegment {
                        index,
                        offset: file_offset,
                        address,
                        align,
                    });
                }
            }
            // Empty spans may point at EOF, but never beyond it.
            let data = usize::try_from(filesz)
                .ok()
                .and_then(|size| file_span(bytes, file_offset, size))
                .ok_or(ElfError::SegmentFileOutOfBounds {
                    index,
                    offset: file_offset,
                    size: filesz,
                    file_size: bytes.len(),
                })?;
            let (offset, end) = ram_range(address, memsz).ok_or(ElfError::SegmentOutsideRam {
                index,
                address,
                size: memsz,
            })?;
            if memsz != 0 {
                memory_ranges.push((offset, end, index));
            }
            // This addition is bounded by the validated p_memsz range because
            // p_filesz <= p_memsz. All four instruction bytes must be file-backed.
            if flags & PF_X != 0 && entry_start >= offset && entry_end <= offset + data.len() {
                executable_entry = true;
            }
            segments.push(Segment { offset, data });
        }

        if memory_ranges.is_empty() {
            return Err(ElfError::NoLoadSegments);
        }
        // Sorting a separate range list preserves load order and avoids quadratic
        // work on hostile files with many program headers.
        memory_ranges.sort_unstable_by_key(|&(start, _, _)| start);
        for pair in memory_ranges.windows(2) {
            let (_, end, first) = pair[0];
            let (start, _, second) = pair[1];
            if start < end {
                return Err(ElfError::OverlappingSegments {
                    first: first.min(second),
                    second: first.max(second),
                });
            }
        }
        if !executable_entry {
            return Err(ElfError::EntryNotExecutable { entry });
        }
        let memory_end = memory_ranges.last().ok_or(ElfError::NoLoadSegments)?.1 as u32;
        Ok(Self {
            entry,
            memory_end,
            segments,
        })
    }
}

fn file_span(bytes: &[u8], offset: u32, size: usize) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(size)?;
    bytes.get(start..end)
}

fn ram_range(address: u32, size: u32) -> Option<(usize, usize)> {
    address.checked_add(size)?;
    let size = usize::try_from(size).ok()?;
    let start = ram_offset(address, size)?;
    let end = start.checked_add(size)?;
    (end <= RAM_SIZE).then_some((start, end))
}

// Only called with a bounds-checked fixed-size header and constant field offsets.
fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHOFF: usize = 0x80;
    const FILE_SIZE: usize = 0x240;
    const ENTRY: u32 = 0x1000;

    #[derive(Clone, Copy)]
    struct Phdr {
        kind: u32,
        offset: u32,
        vaddr: u32,
        paddr: u32,
        filesz: u32,
        memsz: u32,
        flags: u32,
        align: u32,
    }

    impl Default for Phdr {
        fn default() -> Self {
            Self {
                kind: PT_LOAD,
                offset: 0x200,
                vaddr: ENTRY,
                paddr: ENTRY,
                filesz: 8,
                memsz: 16,
                flags: 5,
                align: 0x100,
            }
        }
    }

    fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    // Allocate independently of segment fields so malformed offsets and sizes
    // can be tested without allocating attacker-sized buffers in the fixture.
    fn fixture(headers: &[Phdr]) -> Vec<u8> {
        let mut bytes = vec![0; FILE_SIZE.max(PHOFF + headers.len() * PROGRAM_HEADER_SIZE)];
        bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        put_u16(&mut bytes, 16, 2);
        put_u16(&mut bytes, 18, 8);
        put_u32(&mut bytes, 20, 1);
        put_u32(&mut bytes, 24, ENTRY);
        put_u32(&mut bytes, 28, PHOFF as u32);
        put_u16(&mut bytes, 40, ELF_HEADER_SIZE as u16);
        put_u16(&mut bytes, 42, PROGRAM_HEADER_SIZE as u16);
        put_u16(&mut bytes, 44, headers.len() as u16);
        for (index, ph) in headers.iter().enumerate() {
            let fields = [
                ph.kind, ph.offset, ph.vaddr, ph.paddr, ph.filesz, ph.memsz, ph.flags, ph.align,
            ];
            for (field, value) in fields.into_iter().enumerate() {
                put_u32(
                    &mut bytes,
                    PHOFF + index * PROGRAM_HEADER_SIZE + field * 4,
                    value,
                );
            }
        }
        bytes
    }

    fn assert_error(bytes: &[u8], expected: ElfError) {
        let actual = ElfImage::parse(bytes).unwrap_err();
        assert_eq!(actual, expected);
        assert_eq!(actual.clone(), expected);
        assert!(!actual.to_string().is_empty());
        assert!(!format!("{actual:?}").is_empty());
        let error: &dyn std::error::Error = &actual;
        assert!(error.source().is_none());
    }

    #[test]
    fn multi_segment_bss_aliases_and_relocated_table() {
        let headers = [
            Phdr {
                offset: 0x210,
                vaddr: 0xa000_2000,
                paddr: 0x7000_0000,
                filesz: 4,
                memsz: 24,
                flags: 6,
                align: 1,
                ..Phdr::default()
            },
            Phdr {
                vaddr: 0x8000_1000,
                paddr: u32::MAX,
                memsz: 32,
                ..Phdr::default()
            },
            Phdr {
                offset: FILE_SIZE as u32,
                vaddr: 0x3000,
                paddr: 0,
                filesz: 0,
                memsz: 16,
                flags: 6,
                align: 0,
                ..Phdr::default()
            },
        ];
        let mut bytes = fixture(&headers);
        put_u32(&mut bytes, 24, 0x8000_1004);
        // No assumption that the table immediately follows the ELF header,
        // or even that its file offset is naturally aligned.
        bytes.copy_within(PHOFF..PHOFF + headers.len() * PROGRAM_HEADER_SIZE, 0x93);
        put_u32(&mut bytes, 28, 0x93);
        bytes[0x200..0x208].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        bytes[0x210..0x214].copy_from_slice(&[9, 10, 11, 12]);
        let original = bytes.clone();
        let image = ElfImage::parse(&bytes).unwrap();
        assert_eq!(image.entry, 0x8000_1004);
        // The highest segment contains only BSS; aliases and file-backed ends
        // must not hide it from the HLE stack/heap reservation floor.
        assert_eq!(image.memory_end, 0x3010);
        assert_eq!(image.segments.len(), 3);
        assert_eq!(image.segments[0].offset, 0x2000);
        assert_eq!(image.segments[0].data, &[9, 10, 11, 12]);
        assert_eq!(image.segments[1].offset, 0x1000);
        assert_eq!(image.segments[1].data, &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(image.segments[1].data.as_ptr(), bytes[0x200..].as_ptr());
        assert_eq!(image.segments[2].offset, 0x3000);
        assert!(image.segments[2].data.is_empty());
        assert_eq!(bytes, original);

        let mut ram = vec![0; 0x4000];
        for segment in &image.segments {
            ram[segment.offset..segment.offset + segment.data.len()].copy_from_slice(segment.data);
        }
        assert_eq!(&ram[0x1000..0x1008], &bytes[0x200..0x208]);
        assert_eq!(&ram[0x2000..0x2004], &bytes[0x210..0x214]);
        assert!(ram[0x1008..0x1020].iter().all(|&byte| byte == 0));
        assert!(ram[0x2004..0x2018].iter().all(|&byte| byte == 0));
        assert!(ram[0x3000..0x3010].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn entry_and_segments_can_use_any_ram_alias() {
        for segment_base in [0, 0x8000_0000, 0xa000_0000] {
            for entry_base in [0, 0x8000_0000, 0xa000_0000] {
                let mut bytes = fixture(&[Phdr {
                    vaddr: segment_base + ENTRY,
                    paddr: 0x1200_0000,
                    ..Phdr::default()
                }]);
                put_u32(&mut bytes, 24, entry_base + ENTRY + 4);
                let image = ElfImage::parse(&bytes).unwrap();
                assert_eq!(image.entry, entry_base + ENTRY + 4);
                assert_eq!(image.segments[0].offset, ENTRY as usize);
            }
        }
    }

    #[test]
    fn ram_edges_and_last_complete_instruction_are_valid() {
        for base in [0, 0x8000_0000, 0xa000_0000] {
            for offset in [0, RAM_SIZE as u32 - 4] {
                let address = base + offset;
                let mut bytes = fixture(&[Phdr {
                    vaddr: address,
                    filesz: 4,
                    memsz: 4,
                    align: 1,
                    ..Phdr::default()
                }]);
                put_u32(&mut bytes, 24, address);
                let image = ElfImage::parse(&bytes).unwrap();
                assert_eq!(image.segments[0].offset, offset as usize);
            }
        }
    }

    #[test]
    fn valid_alignments_include_zero_one_and_large_powers_of_two() {
        for align in [0, 1, 2, 4, 16, 0x100, 0x1000, 0x8000_0000] {
            let mut bytes = fixture(&[Phdr {
                vaddr: 0x8000_0200,
                align,
                ..Phdr::default()
            }]);
            put_u32(&mut bytes, 24, 0x8000_0200);
            ElfImage::parse(&bytes).unwrap();
        }
        // Congruence does not require either address to be a multiple of align.
        let mut bytes = fixture(&[Phdr {
            offset: 0x201,
            vaddr: ENTRY + 1,
            align: 4,
            ..Phdr::default()
        }]);
        put_u32(&mut bytes, 24, ENTRY + 4);
        ElfImage::parse(&bytes).unwrap();
    }

    #[test]
    fn empty_loads_are_validated_but_do_not_overlap() {
        let bytes = fixture(&[
            Phdr::default(),
            Phdr {
                offset: FILE_SIZE as u32,
                vaddr: ENTRY + 4,
                filesz: 0,
                memsz: 0,
                align: 1,
                ..Phdr::default()
            },
        ]);
        let image = ElfImage::parse(&bytes).unwrap();
        assert_eq!(image.segments.len(), 2);
        assert!(image.segments[1].data.is_empty());
    }

    #[test]
    fn unrelated_program_headers_are_not_interpreted_as_loads() {
        let mut headers = vec![Phdr::default()];
        for kind in [0, 4, 6, 7, 0x7000_0000, 0x7000_0003, u32::MAX] {
            headers.push(Phdr {
                kind,
                offset: u32::MAX,
                vaddr: u32::MAX,
                paddr: u32::MAX,
                filesz: u32::MAX,
                memsz: 0,
                flags: u32::MAX,
                align: 3,
            });
        }
        let bytes = fixture(&headers);
        assert_eq!(ElfImage::parse(&bytes).unwrap().segments.len(), 1);
    }

    #[test]
    fn mips_flags_and_unused_section_metadata_are_not_restricted() {
        for flags in [0, 0x2092_4001, u32::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 36, flags);
            put_u32(&mut bytes, 32, u32::MAX);
            put_u16(&mut bytes, 46, u16::MAX);
            put_u16(&mut bytes, 48, u16::MAX);
            put_u16(&mut bytes, 50, u16::MAX);
            bytes[9..16].fill(0xa5);
            ElfImage::parse(&bytes).unwrap();
        }
    }

    #[test]
    fn every_short_header_is_rejected() {
        let bytes = fixture(&[Phdr::default()]);
        for len in 0..ELF_HEADER_SIZE {
            assert_error(&bytes[..len], ElfError::HeaderTooShort { len });
        }
    }

    #[test]
    fn magic_and_identification_must_match() {
        for offset in 0..4 {
            let mut bytes = fixture(&[Phdr::default()]);
            bytes[offset] ^= 0xff;
            assert_error(&bytes, ElfError::InvalidMagic);
        }
        for value in [0, 2, u8::MAX] {
            for (offset, error) in [
                (4, ElfError::UnsupportedClass(value)),
                (5, ElfError::UnsupportedEncoding(value)),
                (6, ElfError::UnsupportedIdentVersion(value)),
            ] {
                let mut bytes = fixture(&[Phdr::default()]);
                bytes[offset] = value;
                assert_error(&bytes, error);
            }
        }
    }

    #[test]
    fn only_mips_exec_version_one_is_supported() {
        for value in [0, 1, 3, 4, 0xff80, u16::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u16(&mut bytes, 16, value);
            assert_error(&bytes, ElfError::UnsupportedType(value));
        }
        for value in [0, 3, 10, 62, u16::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u16(&mut bytes, 18, value);
            assert_error(&bytes, ElfError::UnsupportedMachine(value));
        }
        for value in [0, 2, u32::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 20, value);
            assert_error(&bytes, ElfError::UnsupportedVersion(value));
        }
    }

    #[test]
    fn header_sizes_are_exact() {
        for value in [0, 51, 53, u16::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u16(&mut bytes, 40, value);
            assert_error(&bytes, ElfError::InvalidHeaderSize(value));
        }
        for value in [0, 31, 33, u16::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u16(&mut bytes, 42, value);
            assert_error(&bytes, ElfError::InvalidProgramHeaderSize(value));
        }
    }

    #[test]
    fn program_header_count_cannot_be_zero_or_extended() {
        for value in [0, u16::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u16(&mut bytes, 44, value);
            assert_error(&bytes, ElfError::InvalidProgramHeaderCount(value));
        }
    }

    #[test]
    fn program_headers_cannot_overlap_the_elf_header() {
        for value in [0, 1, ELF_HEADER_SIZE as u32 - 1] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 28, value);
            assert_error(&bytes, ElfError::InvalidProgramHeaderOffset(value));
        }
    }

    #[test]
    fn entire_program_header_table_must_fit_without_overflow() {
        for offset in [
            FILE_SIZE as u32,
            FILE_SIZE as u32 - 31,
            u32::MAX - 15,
            u32::MAX,
        ] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 28, offset);
            assert_error(
                &bytes,
                ElfError::ProgramHeaderTableOutOfBounds {
                    offset,
                    count: 1,
                    file_size: bytes.len(),
                },
            );
        }
        let mut bytes = fixture(&[Phdr::default()]);
        put_u16(&mut bytes, 44, u16::MAX - 1);
        assert_error(
            &bytes,
            ElfError::ProgramHeaderTableOutOfBounds {
                offset: PHOFF as u32,
                count: u16::MAX - 1,
                file_size: bytes.len(),
            },
        );
        let mut bytes = fixture(&[Phdr::default(), Phdr::default()]);
        bytes.truncate(PHOFF + 2 * PROGRAM_HEADER_SIZE - 1);
        assert_error(
            &bytes,
            ElfError::ProgramHeaderTableOutOfBounds {
                offset: PHOFF as u32,
                count: 2,
                file_size: bytes.len(),
            },
        );
    }

    #[test]
    fn maximum_non_extended_program_header_count_is_accepted() {
        let mut headers = vec![
            Phdr {
                kind: 0,
                ..Phdr::default()
            };
            usize::from(u16::MAX - 1)
        ];
        *headers.last_mut().unwrap() = Phdr::default();
        let bytes = fixture(&headers);
        assert_eq!(ElfImage::parse(&bytes).unwrap().segments.len(), 1);
    }

    #[test]
    fn dynamic_headers_are_rejected_even_after_a_valid_entry_segment() {
        for kind in [PT_DYNAMIC, PT_INTERP] {
            let bytes = fixture(&[
                Phdr::default(),
                Phdr {
                    kind,
                    ..Phdr::default()
                },
            ]);
            assert_error(
                &bytes,
                ElfError::DynamicLinkingUnsupported { index: 1, kind },
            );
        }
    }

    #[test]
    fn at_least_one_nonempty_load_is_required() {
        for ph in [
            Phdr {
                kind: 0,
                ..Phdr::default()
            },
            Phdr {
                filesz: 0,
                memsz: 0,
                ..Phdr::default()
            },
        ] {
            assert_error(&fixture(&[ph]), ElfError::NoLoadSegments);
        }
        assert_error(
            &fixture(&[Phdr {
                filesz: 0,
                ..Phdr::default()
            }]),
            ElfError::EntryNotExecutable { entry: ENTRY },
        );
    }

    #[test]
    fn file_size_cannot_exceed_memory_size_even_for_empty_memory() {
        for (filesz, memsz) in [(1, 0), (9, 8), (u32::MAX, 16)] {
            let bytes = fixture(&[Phdr {
                filesz,
                memsz,
                ..Phdr::default()
            }]);
            assert_error(
                &bytes,
                ElfError::FileSizeExceedsMemory {
                    index: 0,
                    filesz,
                    memsz,
                },
            );
        }
    }

    #[test]
    fn segment_file_spans_are_bounded_including_empty_and_wrapping_spans() {
        for (offset, filesz) in [
            (FILE_SIZE as u32 - 3, 4),
            (FILE_SIZE as u32 + 1, 0),
            (u32::MAX, 0),
            (u32::MAX - 1, 4),
            (1, u32::MAX),
        ] {
            let bytes = fixture(&[Phdr {
                offset,
                filesz,
                memsz: filesz,
                align: 1,
                ..Phdr::default()
            }]);
            assert_error(
                &bytes,
                ElfError::SegmentFileOutOfBounds {
                    index: 0,
                    offset,
                    size: filesz,
                    file_size: bytes.len(),
                },
            );
        }
    }

    #[test]
    fn every_load_must_fit_main_ram_even_if_it_has_no_file_bytes() {
        let cases = [
            (RAM_SIZE as u32, 0),
            (0x8200_0000, 0),
            (0xa200_0000, 0),
            (0x1000_0000, 4),
            (0x1200_0000, 4),
            (0x1fc0_0000, 4),
            (0x7000_0000, 4),
            (0xc000_1000, 4),
            (RAM_SIZE as u32 - 4, 8),
            (0x81ff_fffc, 8),
            (0xa1ff_fffc, 8),
            (0xffff_fffc, 8),
            (0, u32::MAX),
            (0x8000_0000, u32::MAX),
            (u32::MAX, 0),
        ];
        for (address, size) in cases {
            let bytes = fixture(&[
                Phdr::default(),
                Phdr {
                    offset: FILE_SIZE as u32,
                    vaddr: address,
                    filesz: 0,
                    memsz: size,
                    align: 1,
                    ..Phdr::default()
                },
            ]);
            assert_error(
                &bytes,
                ElfError::SegmentOutsideRam {
                    index: 1,
                    address,
                    size,
                },
            );
        }
    }

    #[test]
    fn non_power_of_two_alignment_is_rejected_even_on_empty_loads() {
        for align in [3, 6, u32::MAX] {
            for size in [0, 8] {
                let bytes = fixture(&[Phdr {
                    align,
                    filesz: size,
                    memsz: size,
                    ..Phdr::default()
                }]);
                assert_error(&bytes, ElfError::InvalidAlignment { index: 0, align });
            }
        }
    }

    #[test]
    fn file_and_virtual_address_alignment_must_be_congruent() {
        for align in [2, 4, 0x1000, 0x8000_0000] {
            let bytes = fixture(&[Phdr {
                offset: 0x201,
                align,
                ..Phdr::default()
            }]);
            assert_error(
                &bytes,
                ElfError::MisalignedSegment {
                    index: 0,
                    offset: 0x201,
                    address: ENTRY,
                    align,
                },
            );
        }
    }

    #[test]
    fn physical_memory_overlap_including_bss_and_aliases_is_rejected() {
        for base in [0, 0x8000_0000, 0xa000_0000] {
            for (relative, filesz, memsz) in [(0, 8, 16), (4, 4, 4), (8, 4, 16), (8, 0, 8)] {
                let bytes = fixture(&[
                    Phdr::default(),
                    Phdr {
                        vaddr: base + ENTRY + relative,
                        filesz,
                        memsz,
                        align: 1,
                        ..Phdr::default()
                    },
                ]);
                assert_error(
                    &bytes,
                    ElfError::OverlappingSegments {
                        first: 0,
                        second: 1,
                    },
                );
            }
        }
    }

    #[test]
    fn overlap_checks_do_not_assume_sorted_or_adjacent_program_headers() {
        let bytes = fixture(&[
            Phdr::default(),
            Phdr {
                vaddr: 0x4000,
                ..Phdr::default()
            },
            Phdr {
                vaddr: ENTRY - 8,
                filesz: 0,
                align: 1,
                ..Phdr::default()
            },
        ]);
        assert_error(
            &bytes,
            ElfError::OverlappingSegments {
                first: 0,
                second: 2,
            },
        );
    }

    #[test]
    fn touching_memory_ranges_and_shared_file_bytes_are_allowed() {
        let bytes = fixture(&[
            Phdr {
                vaddr: 0xa000_1010,
                align: 1,
                ..Phdr::default()
            },
            Phdr::default(),
        ]);
        let image = ElfImage::parse(&bytes).unwrap();
        assert_eq!(image.segments[0].offset, 0x1010);
        assert_eq!(image.segments[1].offset, 0x1000);
        assert_eq!(
            image.segments[0].data.as_ptr(),
            image.segments[1].data.as_ptr()
        );
    }

    #[test]
    fn entry_requires_four_byte_alignment() {
        for entry in [ENTRY + 1, ENTRY + 2, ENTRY + 3, u32::MAX] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 24, entry);
            assert_error(&bytes, ElfError::MisalignedEntry { entry });
        }
    }

    #[test]
    fn entry_requires_main_ram_mapping() {
        for entry in [
            RAM_SIZE as u32,
            0x8200_0000,
            0xa200_0000,
            0x1000_0000,
            0x1200_0000,
            0x1fc0_0000,
            0x7000_0000,
            0xc000_1000,
            0xffff_fffc,
        ] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 24, entry);
            assert_error(&bytes, ElfError::EntryOutsideRam { entry });
        }
    }

    #[test]
    fn entry_segment_must_have_execute_permission() {
        for flags in [0, 2, 4, 6] {
            let bytes = fixture(&[
                Phdr {
                    flags,
                    ..Phdr::default()
                },
                Phdr {
                    vaddr: 0x2000,
                    ..Phdr::default()
                },
            ]);
            assert_error(&bytes, ElfError::EntryNotExecutable { entry: ENTRY });
        }
        let bytes = fixture(&[Phdr {
            flags: PF_X,
            ..Phdr::default()
        }]);
        ElfImage::parse(&bytes).unwrap();
    }

    #[test]
    fn entry_cannot_be_in_bss_a_gap_or_outside_a_load() {
        for entry in [ENTRY - 4, ENTRY + 8, ENTRY + 12, ENTRY + 16, ENTRY + 0x100] {
            let mut bytes = fixture(&[Phdr::default()]);
            put_u32(&mut bytes, 24, entry);
            assert_error(&bytes, ElfError::EntryNotExecutable { entry });
        }
    }

    #[test]
    fn entry_instruction_must_be_wholly_file_backed_by_one_segment() {
        for (filesz, entry) in [
            (1, ENTRY),
            (2, ENTRY),
            (3, ENTRY),
            (5, ENTRY + 4),
            (6, ENTRY + 4),
            (7, ENTRY + 4),
        ] {
            let mut bytes = fixture(&[Phdr {
                filesz,
                ..Phdr::default()
            }]);
            put_u32(&mut bytes, 24, entry);
            assert_error(&bytes, ElfError::EntryNotExecutable { entry });
        }
        let bytes = fixture(&[
            Phdr {
                filesz: 2,
                memsz: 2,
                ..Phdr::default()
            },
            Phdr {
                vaddr: ENTRY + 2,
                filesz: 2,
                memsz: 2,
                align: 1,
                ..Phdr::default()
            },
        ]);
        assert_error(&bytes, ElfError::EntryNotExecutable { entry: ENTRY });
    }

    #[test]
    fn every_truncation_is_panic_free_and_trailing_padding_is_optional() {
        let bytes = fixture(&[Phdr::default()]);
        for len in 0..=bytes.len() {
            let result = ElfImage::parse(&bytes[..len]);
            assert_eq!(result.is_ok(), len >= 0x208, "truncated length {len}");
        }
    }

    #[test]
    fn extreme_word_values_in_each_header_field_are_panic_free() {
        let original = fixture(&[Phdr::default()]);
        for offset in (16..ELF_HEADER_SIZE)
            .step_by(4)
            .chain((PHOFF..PHOFF + PROGRAM_HEADER_SIZE).step_by(4))
        {
            for value in [
                0,
                1,
                31,
                32,
                51,
                52,
                0xffff,
                0x8000_0000,
                u32::MAX - 3,
                u32::MAX,
            ] {
                let mut bytes = original.clone();
                put_u32(&mut bytes, offset, value);
                let _ = ElfImage::parse(&bytes);
            }
        }
    }

    fn random(state: &mut u64) -> u32 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 32) as u32
    }

    #[test]
    fn deterministic_random_and_mutated_buffers_are_panic_free() {
        let original = fixture(&[
            Phdr::default(),
            Phdr {
                vaddr: 0xa000_2000,
                flags: 6,
                ..Phdr::default()
            },
        ]);
        let mut state = 0x91d8_31ab_5c40_7e26;
        for iteration in 0..4096 {
            let mut bytes = vec![0; (random(&mut state) % 1025) as usize];
            for byte in &mut bytes {
                *byte = random(&mut state) as u8;
            }
            if iteration % 2 == 0 && bytes.len() >= ELF_HEADER_SIZE {
                bytes[..ELF_HEADER_SIZE].copy_from_slice(&original[..ELF_HEADER_SIZE]);
            }
            let _ = ElfImage::parse(&bytes);

            let mut bytes = original.clone();
            for _ in 0..1 + random(&mut state) % 8 {
                let offset = random(&mut state) as usize % bytes.len();
                bytes[offset] = random(&mut state) as u8;
            }
            // Keep PT_LOAD headers reachable while randomizing their fields.
            if iteration % 3 == 0 {
                let field = PHOFF + 4 + (random(&mut state) % 7) as usize * 4;
                put_u32(&mut bytes, field, random(&mut state));
            }
            if let Ok(image) = ElfImage::parse(&bytes) {
                assert_eq!(image.entry & 3, 0);
                assert!(ram_offset(image.entry, 4).is_some());
                assert!(!image.segments.is_empty());
                for segment in image.segments {
                    assert!(segment.offset < RAM_SIZE);
                    assert!(segment.data.len() <= RAM_SIZE - segment.offset);
                }
            }
        }
    }
}
