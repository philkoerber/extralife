// SPDX-License-Identifier: MIT
//! Original synthetic ISO -> BOOT2 ELF -> EE LQ/SQ -> GIF/GS acceptance tests.
//! All image bytes are built here; no filesystem images, BIOS, SDK, or commercial
//! assets are used. Cursor exercises the shared native/WASM core on the host,
//! not CDVD hardware, browser file APIs, or a timed display.

use std::io::{self, Cursor, Read, Seek, SeekFrom};

use extralife_ps2::bus::{RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};
use extralife_ps2::disc::{BootExecutable, DiscError, Iso9660};
use extralife_ps2::gif::GifPath3;
use extralife_ps2::{Cpu, ElfError, Ps2};

#[path = "support/graphics.rs"]
mod scene;

const SECTOR_SIZE: usize = 2048;
const VOLUME_SECTORS: u32 = 64;
const ROOT_SECTOR: u32 = 20;
const ROOT_BYTES: usize = 496;
const NESTED_SECTOR: u32 = 21;
const NESTED_BYTES: usize = 112;
const CONFIG_SECTOR: u32 = 22;
const ELF_SECTOR: u32 = 23;
const ELF_BYTES: usize = 1056;
const READ_BUDGET: usize = 8 * 1024;
const CONFIG: &str = "BOOT2 = cdrom0:\\SCENE.ELF;1\r\nVER = 1.00\r\nVMODE = NTSC\r\n";

fn sector_offset(sector: u32) -> u64 {
    u64::from(sector) * SECTOR_SIZE as u64
}

fn both_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    bytes[offset + 2..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn both_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    bytes[offset + 4..offset + 8].copy_from_slice(&value.to_be_bytes());
}

fn record(name: &[u8], sector: u32, size: usize, directory: bool) -> Vec<u8> {
    let length = 33 + name.len() + usize::from(name.len().is_multiple_of(2));
    let mut bytes = vec![0; length];
    bytes[0] = u8::try_from(length).unwrap();
    both_u32(&mut bytes, 2, sector);
    both_u32(&mut bytes, 10, u32::try_from(size).unwrap());
    bytes[25] = if directory { 2 } else { 0 };
    both_u16(&mut bytes, 28, 1);
    bytes[32] = u8::try_from(name.len()).unwrap();
    bytes[33..33 + name.len()].copy_from_slice(name);
    bytes
}

fn put_directory(image: &mut [u8], sector: u32, size: usize, entries: &[Vec<u8>]) {
    assert!(size <= SECTOR_SIZE);
    let start = sector as usize * SECTOR_SIZE;
    let directory = &mut image[start..start + size];
    let mut position = 0;
    for entry in entries {
        directory[position..position + entry.len()].copy_from_slice(entry);
        position += entry.len();
    }
}

/// A complete 128 KiB cooked image, not a copy of a large/private disc. Both
/// paths point to the same original ELF; only the selected path is traversed.
fn synthetic_iso(config: &str, elf: &[u8]) -> Vec<u8> {
    assert!(config.len() <= SECTOR_SIZE);
    assert_eq!(elf.len(), ELF_BYTES);
    let mut image = vec![0; VOLUME_SECTORS as usize * SECTOR_SIZE];
    let root = record(&[0], ROOT_SECTOR, ROOT_BYTES, true);
    for (sector, kind) in [(16, 1), (17, 255)] {
        let start = sector * SECTOR_SIZE;
        let descriptor = &mut image[start..start + SECTOR_SIZE];
        descriptor[0] = kind;
        descriptor[1..6].copy_from_slice(b"CD001");
        descriptor[6] = 1;
        if kind == 1 {
            both_u32(descriptor, 80, VOLUME_SECTORS);
            both_u16(descriptor, 120, 1);
            both_u16(descriptor, 124, 1);
            both_u16(descriptor, 128, SECTOR_SIZE as u16);
            descriptor[156..190].copy_from_slice(&root);
            descriptor[881] = 1;
        }
    }
    put_directory(
        &mut image,
        ROOT_SECTOR,
        ROOT_BYTES,
        &[
            root,
            record(&[1], ROOT_SECTOR, ROOT_BYTES, true),
            record(b"SYSTEM.CNF;1", CONFIG_SECTOR, config.len(), false),
            record(b"SCENE.ELF;1", ELF_SECTOR, elf.len(), false),
            record(b"DIR", NESTED_SECTOR, NESTED_BYTES, true),
        ],
    );
    put_directory(
        &mut image,
        NESTED_SECTOR,
        NESTED_BYTES,
        &[
            record(&[0], NESTED_SECTOR, NESTED_BYTES, true),
            record(&[1], ROOT_SECTOR, ROOT_BYTES, true),
            record(b"SCENE.ELF;1", ELF_SECTOR, elf.len(), false),
        ],
    );
    let config_start = CONFIG_SECTOR as usize * SECTOR_SIZE;
    image[config_start..config_start + config.len()].copy_from_slice(config.as_bytes());
    let elf_start = ELF_SECTOR as usize * SECTOR_SIZE;
    image[elf_start..elf_start + elf.len()].copy_from_slice(elf);
    image
}

struct CountedImage {
    cursor: Cursor<Vec<u8>>,
    bytes_read: usize,
    reads: Vec<(u64, usize)>,
    seeks: Vec<SeekFrom>,
}

impl CountedImage {
    fn new(config: &str, elf: &[u8]) -> Self {
        Self {
            cursor: Cursor::new(synthetic_iso(config, elf)),
            bytes_read: 0,
            reads: Vec::new(),
            seeks: Vec::new(),
        }
    }

    fn assert_reads(&self, expected: &[(u64, usize)]) {
        assert_eq!(self.reads, expected);
        assert_eq!(
            self.bytes_read,
            expected.iter().map(|(_, size)| size).sum::<usize>()
        );
        let expected_seeks: Vec<_> = std::iter::once(SeekFrom::End(0))
            .chain(expected.iter().map(|(offset, _)| SeekFrom::Start(*offset)))
            .collect();
        assert_eq!(self.seeks, expected_seeks);
        assert!(self.bytes_read < self.cursor.get_ref().len() / 16);
    }
}

impl Read for CountedImage {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.len() > READ_BUDGET.saturating_sub(self.bytes_read) {
            return Err(io::Error::other("synthetic ISO read budget exceeded"));
        }
        let offset = self.cursor.position();
        let size = self.cursor.read(bytes)?;
        self.bytes_read += size;
        self.reads.push((offset, size));
        Ok(size)
    }
}

impl Seek for CountedImage {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.seeks.push(from);
        self.cursor.seek(from)
    }
}

fn config_reads(config: &str) -> Vec<(u64, usize)> {
    vec![
        (sector_offset(16), SECTOR_SIZE),
        (sector_offset(17), SECTOR_SIZE),
        (sector_offset(ROOT_SECTOR), ROOT_BYTES),
        (sector_offset(CONFIG_SECTOR), config.len()),
    ]
}

fn boot_reads(config: &str, nested: bool) -> Vec<(u64, usize)> {
    let mut reads = config_reads(config);
    reads.push((sector_offset(ROOT_SECTOR), ROOT_BYTES));
    if nested {
        reads.push((sector_offset(NESTED_SECTOR), NESTED_BYTES));
    }
    reads.push((sector_offset(ELF_SECTOR), ELF_BYTES));
    reads
}

fn assert_scene(ps2: &Ps2) {
    scene::assert_scene_vram(ps2.bus().gs().vram());
    for opaque in [false, true] {
        let pixels = ps2
            .bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(opaque))
            .unwrap();
        scene::assert_scene_pixels(&pixels, opaque);
    }
}

fn render_boot_executable(boot: &BootExecutable) -> Ps2 {
    assert_eq!(boot.elf.len(), ELF_BYTES);
    assert_eq!(scene::SCENE_RETIRED, 209);
    let mut ps2 = Ps2::default();
    ps2.load_elf(&boot.elf).unwrap();
    assert!(ps2.is_loaded());
    assert_eq!(ps2.cpu().pc(), scene::ENTRY);
    assert_eq!(ps2.cpu().instructions_retired(), 0);
    assert_eq!(ps2.run_instructions(209), Ok(209));
    assert_eq!(ps2.cpu().instructions_retired(), 209);
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    assert!(ps2.bus().gif().is_idle());
    assert_scene(&ps2);
    ps2
}

fn existing_machine() -> Ps2 {
    let mut reader = CountedImage::new(CONFIG, &scene::scene_elf());
    let boot = Iso9660::open(&mut reader)
        .unwrap()
        .boot_executable()
        .unwrap();
    reader.assert_reads(&boot_reads(CONFIG, false));
    let mut ps2 = render_boot_executable(&boot);
    ps2.bus_mut().write_u32(0x4000, 0xdead_beef).unwrap();
    ps2.bus_mut()
        .write_u32(SCRATCHPAD_BASE, 0x1234_5678)
        .unwrap();
    ps2
}

struct Snapshot {
    loaded: bool,
    cpu: Cpu,
    gif: GifPath3,
    ram: Vec<u8>,
    scratchpad: Vec<u8>,
    vram: Vec<u8>,
}

impl Snapshot {
    fn take(ps2: &Ps2) -> Self {
        Self {
            loaded: ps2.is_loaded(),
            cpu: ps2.cpu().clone(),
            gif: *ps2.bus().gif(),
            ram: ps2.bus().read_bytes(0, RAM_SIZE).unwrap().to_vec(),
            scratchpad: ps2
                .bus()
                .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                .unwrap()
                .to_vec(),
            vram: ps2.bus().gs().vram().to_vec(),
        }
    }

    fn assert_unchanged(&self, ps2: &Ps2) {
        assert_eq!(ps2.is_loaded(), self.loaded);
        assert_eq!(ps2.cpu(), &self.cpu);
        assert_eq!(ps2.bus().gif(), &self.gif);
        // Avoid dumping tens of MiB of buffers on a failed atomicity assertion.
        assert!(
            ps2.bus().read_bytes(0, RAM_SIZE).unwrap() == self.ram,
            "RAM changed"
        );
        assert!(
            ps2.bus()
                .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                .unwrap()
                == self.scratchpad,
            "scratchpad changed"
        );
        assert!(ps2.bus().gs().vram() == self.vram, "VRAM changed");
    }
}

#[test]
fn original_iso_boots_scene_through_ee_gif_and_gs_with_bounded_reads() {
    let elf = scene::scene_elf();
    let mut reader = CountedImage::new(CONFIG, &elf);
    let boot = Iso9660::open(&mut reader)
        .unwrap()
        .boot_executable()
        .unwrap();
    assert_eq!(boot.boot_path, "cdrom0:\\SCENE.ELF;1");
    assert_eq!(boot.video_mode.as_deref(), Some("NTSC"));
    assert_eq!(boot.elf, elf);
    reader.assert_reads(&boot_reads(CONFIG, false));
    render_boot_executable(&boot);
}

#[test]
fn nested_boot2_path_renders_the_original_scene_with_bounded_reads() {
    let config = "bOoT2 = CdRoM0:\\dIr\\scene.elf;1\nVMODE = pAl\n";
    let elf = scene::scene_elf();
    let mut reader = CountedImage::new(config, &elf);
    let boot = Iso9660::open(&mut reader)
        .unwrap()
        .boot_executable()
        .unwrap();
    assert_eq!(boot.boot_path, "CdRoM0:\\dIr\\scene.elf;1");
    assert_eq!(boot.video_mode.as_deref(), Some("PAL"));
    assert_eq!(boot.elf, elf);
    reader.assert_reads(&boot_reads(config, true));
    render_boot_executable(&boot);
}

#[test]
fn iso_accepted_but_invalid_elf_preserves_existing_machine_and_all_vram() {
    let mut ps2 = existing_machine();
    let before = Snapshot::take(&ps2);
    let mut bad = scene::scene_elf();
    bad[44..46].copy_from_slice(&2u16.to_le_bytes());
    // A valid first PT_LOAD with different code must not be installed before a
    // later invalid segment is rejected. ELF magic and the ISO remain valid.
    bad[0x100..0x104].fill(0);
    for (offset, value) in [
        (84, 1_u32),
        (88, 0xffff_fff0),
        (92, 0x4000),
        (96, 0x4000),
        (100, 16),
        (104, 16),
        (108, 4),
        (112, 16),
    ] {
        bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut reader = CountedImage::new(CONFIG, &bad);
    let boot = Iso9660::open(&mut reader)
        .unwrap()
        .boot_executable()
        .unwrap();
    reader.assert_reads(&boot_reads(CONFIG, false));
    assert_eq!(boot.elf, bad);
    before.assert_unchanged(&ps2);
    assert!(matches!(
        ps2.load_elf(&boot.elf),
        Err(ElfError::SegmentFileOutOfBounds { index: 1, .. })
    ));
    before.assert_unchanged(&ps2);
    assert_scene(&ps2);
}

#[test]
fn malformed_system_cnf_rejects_before_elf_read_without_machine_changes() {
    let ps2 = existing_machine();
    let before = Snapshot::take(&ps2);
    for config in [
        "VER = 1.00\nVMODE = NTSC\n",
        "BOOT2 cdrom0:\\SCENE.ELF;1\n",
        "BOOT2=cdrom0:\\SCENE.ELF;1\nboot2=cdrom0:\\SCENE.ELF;1\n",
    ] {
        let mut reader = CountedImage::new(config, &scene::scene_elf());
        let result = Iso9660::open(&mut reader).unwrap().boot_executable();
        assert!(matches!(result, Err(DiscError::InvalidConfig(_))));
        reader.assert_reads(&config_reads(config));
        before.assert_unchanged(&ps2);
    }
    assert_scene(&ps2);
}

#[test]
fn traversal_boot2_rejects_before_elf_read_without_machine_changes() {
    let ps2 = existing_machine();
    let before = Snapshot::take(&ps2);
    let config = "BOOT2=cdrom0:\\DIR\\..\\SCENE.ELF;1\n";
    let mut reader = CountedImage::new(config, &scene::scene_elf());
    let result = Iso9660::open(&mut reader).unwrap().boot_executable();
    assert!(matches!(result, Err(DiscError::InvalidPath(_))));
    reader.assert_reads(&config_reads(config));
    before.assert_unchanged(&ps2);
    assert_scene(&ps2);
}
