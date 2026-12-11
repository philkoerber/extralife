// SPDX-License-Identifier: MIT
//! Original hand-encoded ELF and scene oracle, shared by graphics tests and the
//! GS smoke example. No SDK, BIOS, commercial assets, or host-side drawing.
//! The executable loads its own GIF data with LQ and sends it with SQ.

use extralife_ps2::gs::{VramView, VRAM_SIZE};

pub const ENTRY: u32 = 0x0010_0000;
pub const DATA_ADDRESS: u32 = ENTRY + 0x100;
pub const BREAK_PC: u32 = ENTRY + 44;
pub const SCENE_WIDTH: u16 = 128;
pub const SCENE_HEIGHT: u16 = 96;
pub const SCENE_BASE_POINTER: u16 = 3;
pub const SCENE_BUFFER_WIDTH: u8 = 2;

const BACKGROUND: u32 = 0x8030_2018;
const SPRITE: u32 = 0x80a0_b820;
const TRIANGLE: u32 = 0x8030_98f0;
const WHITE: u32 = 0x80f0_f0f0;
const MAGENTA: u32 = 0x40d0_50e0;
const LIME: u32 = 0x2040_e0a0;

const fn rgbaq(color: u32) -> u64 {
    (0x3f80_0000u64 << 32) | color as u64
}

const fn vertex(x: u16, y: u16) -> u64 {
    (0x8000 + x as u64 * 16) | ((0x8000 + y as u64 * 16) << 16)
}

const SCENE_WRITES: &[(u8, u64)] = &[
    (0x1a, 1), // Attributes from PRIM.
    (
        0x4c,
        SCENE_BASE_POINTER as u64 | ((SCENE_BUFFER_WIDTH as u64) << 16),
    ),
    (0x18, 0x8000 | (0x8000 << 32)), // Primitive origin at (2048,2048).
    (0x40, (127 << 16) | (95 << 48)),
    (0x47, 0x30000), // ZTE=1, ZTST=ALWAYS; alpha/DATE disabled.
    (0x4e, 1 << 32), // ZMSK masks depth writes, not color writes.
    (0x4a, 0),
    (0x22, 0),
    (0x45, 0),
    (0x49, 0),
    (0x46, 1),
    (0x00, 6),
    (0x01, rgbaq(BACKGROUND)),
    (0x05, vertex(0, 0)),
    (0x05, vertex(128, 96)),
    (0x00, 6),
    (0x01, rgbaq(SPRITE)),
    (0x05, vertex(12, 12)),
    (0x05, vertex(84, 68)),
    (0x00, 3),
    (0x01, rgbaq(WHITE)), // Flat shading must ignore the first two colors.
    (0x05, vertex(40, 24)),
    (0x01, rgbaq(SPRITE)),
    (0x05, vertex(112, 24)),
    (0x01, rgbaq(TRIANGLE)),
    (0x05, vertex(40, 88)),
    (0x00, 0),
    (0x01, rgbaq(WHITE)),
    (0x05, vertex(63, 31)),
    (0x01, rgbaq(MAGENTA)),
    (0x05, vertex(64, 32)),
    (0x01, rgbaq(LIME)),
    (0x05, vertex(96, 80)),
];

pub const SCENE_QWORDS: usize = SCENE_WRITES.len() + 1;
pub const SCENE_RETIRED: u32 = retired_instructions(SCENE_QWORDS);

/// Five setup instructions, then six per qword including every branch delay
/// slot. BREAK is a precise debugger fault and is not a retired instruction.
pub const fn retired_instructions(qword_count: usize) -> u32 {
    assert!(qword_count > 0 && qword_count <= 0x7fff);
    5 + 6 * qword_count as u32
}

pub fn scene_packet() -> Vec<u128> {
    let mut packet = Vec::with_capacity(SCENE_QWORDS);
    // One PACKED tag: NREG=1, descriptor A+D, PRE=0, EOP=1.
    packet.push(SCENE_WRITES.len() as u128 | (1 << 15) | (1 << 60) | (0xe << 64));
    packet.extend(
        SCENE_WRITES
            .iter()
            .map(|&(reg, data)| u128::from(data) | (u128::from(reg) << 64)),
    );
    packet
}

pub fn scene_elf() -> Vec<u8> {
    fifo_elf(&scene_packet(), 0x1000_6000)
}

/// Original test-only ELF builder. Code starts at file offset 0x100, packet data
/// at file offset 0x200 / ENTRY+0x100, followed by 16 bytes of BSS. The single
/// PT_LOAD is 16-byte aligned, readable/executable, and contains code and data.
/// This deliberately does not include support/mod.rs and its unrelated program.
pub fn fifo_elf(packet: &[u128], fifo_address: u32) -> Vec<u8> {
    let _ = retired_instructions(packet.len()); // Bounds the signed ADDIU loop count.
    assert_eq!(fifo_address & 15, 0);
    let code = [
        0x3c08_0000 | (DATA_ADDRESS >> 16),    // lui   t0, data high
        0x3508_0000 | (DATA_ADDRESS & 0xffff), // ori   t0, t0, data low
        0x3c09_0000 | (fifo_address >> 16),    // lui   t1, FIFO high
        0x3529_0000 | (fifo_address & 0xffff), // ori   t1, t1, FIFO low
        0x240a_0000 | packet.len() as u32,     // addiu t2, zero, qword count
        0x790b_0000,                           // loop: lq t3, 0(t0)
        0x7d2b_0000,                           //       sq t3, 0(t1)
        0x2508_0010,                           // addiu t0, t0, 16
        0x254a_ffff,                           // addiu t2, t2, -1
        0x1540_fffb,                           // bne   t2, zero, loop
        0x0000_0000,                           // delay slot: nop
        0x0000_000d,                           // break
    ];
    let segment_size = 0x100 + packet.len() * 16;
    let mut elf = vec![0; 0x100 + segment_size];
    elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    elf[16..18].copy_from_slice(&2u16.to_le_bytes());
    elf[18..20].copy_from_slice(&8u16.to_le_bytes());
    put_u32(&mut elf, 20, 1);
    put_u32(&mut elf, 24, ENTRY);
    put_u32(&mut elf, 28, 52);
    elf[40..42].copy_from_slice(&52u16.to_le_bytes());
    elf[42..44].copy_from_slice(&32u16.to_le_bytes());
    elf[44..46].copy_from_slice(&1u16.to_le_bytes());
    for (offset, value) in [
        (52, 1),
        (56, 0x100),
        (60, ENTRY),
        (64, ENTRY),
        (68, segment_size as u32),
        (72, segment_size as u32 + 16),
        (76, 5),
        (80, 16),
    ] {
        put_u32(&mut elf, offset, value);
    }
    for (i, word) in code.into_iter().enumerate() {
        put_u32(&mut elf, 0x100 + i * 4, word);
    }
    for (i, qword) in packet.iter().enumerate() {
        elf[0x200 + i * 16..0x210 + i * 16].copy_from_slice(&qword.to_le_bytes());
    }
    elf
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Explicit PSMCT32 debugger view, not a PCRTC or a timed frame.
pub fn scene_view(opaque_alpha: bool) -> VramView {
    VramView {
        base_pointer: SCENE_BASE_POINTER,
        buffer_width: SCENE_BUFFER_WIDTH,
        x: 0,
        y: 0,
        width: SCENE_WIDTH,
        height: SCENE_HEIGHT,
        opaque_alpha,
    }
}

fn expected_pixel(x: u16, y: u16) -> u32 {
    match (x, y) {
        (63, 31) => WHITE,
        (64, 32) => MAGENTA,
        (96, 80) => LIME,
        // Independent scene-specific oracle, not the GS edge-function rasterizer.
        // Top/left edges included; the sloping right edge is excluded.
        _ if x >= 40 && y >= 24 && 8 * u32::from(x - 40) + 9 * u32::from(y - 24) < 576 => TRIANGLE,
        _ if (12..84).contains(&x) && (12..68).contains(&y) => SPRITE,
        _ => BACKGROUND,
    }
}

pub fn assert_scene_pixels(rgba: &[u8], opaque_alpha: bool) {
    assert_eq!(
        rgba.len(),
        usize::from(SCENE_WIDTH) * usize::from(SCENE_HEIGHT) * 4
    );
    for y in 0..SCENE_HEIGHT {
        for x in 0..SCENE_WIDTH {
            let mut expected = expected_pixel(x, y).to_le_bytes();
            if opaque_alpha {
                expected[3] = 255;
            }
            let offset = (usize::from(y) * usize::from(SCENE_WIDTH) + usize::from(x)) * 4;
            assert_eq!(&rgba[offset..offset + 4], expected, "scene pixel ({x},{y})");
        }
    }
}

/// Absolute byte offsets calculated separately from the documented PSMCT32
/// layout. Do not use the renderer's address routine to generate golden values.
pub fn assert_scene_vram(vram: &[u8]) {
    assert_eq!(vram.len(), VRAM_SIZE);
    for (address, color) in [
        (0x06000, BACKGROUND), // (0,0), FBP=3
        (0x063a0, SPRITE),     // (12,12), included upper-left sprite edge
        (0x07b00, TRIANGLE),   // (40,24), included upper-left triangle vertex
        (0x07ffc, WHITE),      // (63,31), final word in the first page
        (0x0c000, MAGENTA),    // (64,32), first word in the diagonally next page
        (0x1045c, SPRITE),     // (83,67), final included sprite row/column
        (0x11800, LIME),       // (96,80), last page row
        (0x11ffc, BACKGROUND), // (127,95), last word of the displayed allocation
    ] {
        assert_eq!(
            &vram[address..address + 4],
            color.to_le_bytes(),
            "VRAM byte offset {address:#x}"
        );
    }
    assert!(
        vram[..0x6000].iter().all(|&b| b == 0),
        "draw wrote before FBP"
    );
    assert!(
        vram[0x12000..].iter().all(|&b| b == 0),
        "draw wrote beyond the six scene pages"
    );
}
