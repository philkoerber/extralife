// SPDX-License-Identifier: MIT
//! Acceptance tests for original ELF -> EE LQ/SQ -> GIF -> swizzled GS VRAM.
//! No graphics are injected directly into Gs; recovery/debug operations use Bus.

use extralife_ps2::bus::{Bus, BusError, RAM_SIZE, SCRATCHPAD_BASE};
use extralife_ps2::gif::GifPath3;
use extralife_ps2::gs::GraphicsError;
use extralife_ps2::{Cpu, CpuFault, ElfError, FaultKind, Ps2, RunError};

#[path = "support/graphics.rs"]
mod scene;

const FIFO: u32 = 0x1000_6000;
const FIFO_ALIASES: [u32; 3] = [FIFO, 0x9000_6000, 0xb000_6000];
const STORE_PC: u32 = scene::ENTRY + 24;
const SQ: u32 = 0x7d2b_0000;

struct Snapshot {
    cpu: Cpu,
    gif: GifPath3,
    vram: Vec<u8>,
}

impl Snapshot {
    fn take(ps2: &Ps2) -> Self {
        Self {
            cpu: ps2.cpu().clone(),
            gif: *ps2.bus().gif(),
            vram: ps2.bus().gs().vram().to_vec(),
        }
    }
    fn assert_unchanged(&self, ps2: &Ps2) {
        assert_eq!(ps2.cpu(), &self.cpu);
        assert_eq!(ps2.bus().gif(), &self.gif);
        assert!(
            ps2.bus().gs().vram() == self.vram,
            "at least one VRAM byte changed"
        );
    }
}

fn run_scene() -> Ps2 {
    let mut ps2 = Ps2::default();
    ps2.load_elf(&scene::scene_elf()).unwrap();
    ps2.run_instructions(scene::SCENE_RETIRED).unwrap();
    ps2
}

fn tag(payloads: u16, prim: Option<u16>) -> u128 {
    u128::from(payloads)
        | (1 << 15)
        | (1 << 60)
        | (0xe << 64)
        | prim.map_or(0, |p| (1 << 46) | (u128::from(p) << 47))
}
fn ad(register: u8, data: u64) -> u128 {
    u128::from(data) | (u128::from(register) << 64)
}
fn vertex(x: u16, y: u16) -> u64 {
    (0x8000 + u64::from(x) * 16) | ((0x8000 + u64::from(y) * 16) << 16)
}
fn before_store(qword_index: usize) -> u32 {
    6 + 6 * qword_index as u32
}

fn pending_sprite(bus: &mut Bus, color: u32) {
    for q in [
        tag(3, Some(6)),
        ad(1, u64::from(color)),
        ad(5, vertex(0, 0)),
    ] {
        bus.write_u128(FIFO, q).unwrap();
    }
    assert!(!bus.gif().is_idle());
}

fn assert_overlay(ps2: &Ps2, mut original: Vec<u8>, width: usize, height: usize, color: u32) {
    for y in 0..height {
        for x in 0..width {
            let offset = (y * usize::from(scene::SCENE_WIDTH) + x) * 4;
            original[offset..offset + 4].copy_from_slice(&color.to_le_bytes());
        }
    }
    assert_eq!(
        ps2.bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(false))
            .unwrap(),
        original
    );
}

#[test]
fn original_elf_executes_lq_sq_and_renders_the_whole_golden_scene() {
    let elf = scene::scene_elf();
    let packet = scene::scene_packet();
    assert_eq!(packet.len(), scene::SCENE_QWORDS);
    assert_eq!(scene::SCENE_RETIRED, 209);
    let mut ps2 = Ps2::default();
    ps2.load_elf(&elf).unwrap();
    assert_eq!(ps2.cpu().pc(), scene::ENTRY);
    assert_eq!(ps2.cpu().instructions_retired(), 0);
    assert!(ps2.bus().gif().is_idle());
    assert!(ps2.bus().gs().vram().iter().all(|&b| b == 0));
    assert_eq!(ps2.bus().read_u128(scene::DATA_ADDRESS), Ok(packet[0]));
    let original_ram = ps2
        .bus()
        .read_bytes(scene::ENTRY, elf.len() - 0x100 + 16)
        .unwrap()
        .to_vec();

    assert_eq!(
        ps2.run_instructions(scene::SCENE_RETIRED),
        Ok(scene::SCENE_RETIRED)
    );
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    assert_eq!(
        ps2.cpu().register(8),
        Some(u128::from(scene::DATA_ADDRESS) + packet.len() as u128 * 16)
    );
    assert_eq!(ps2.cpu().register(9), Some(u128::from(FIFO)));
    assert_eq!(ps2.cpu().register(10), Some(0));
    assert_eq!(ps2.cpu().register(11), packet.last().copied()); // Includes the upper 64-bit A+D address.
    assert!(ps2.bus().gif().is_idle());
    assert_eq!(
        ps2.bus()
            .read_bytes(scene::ENTRY, original_ram.len())
            .unwrap(),
        original_ram
    );
    scene::assert_scene_vram(ps2.bus().gs().vram());
    for opaque in [false, true] {
        let rgba = ps2
            .bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(opaque))
            .unwrap();
        scene::assert_scene_pixels(&rgba, opaque);
    }

    let before = Snapshot::take(&ps2);
    let error = RunError::Cpu(CpuFault {
        pc: scene::BREAK_PC,
        instruction: Some(0x0000_000d),
        in_delay_slot: false,
        kind: FaultKind::Breakpoint { code: 0 },
    });
    for _ in 0..2 {
        assert_eq!(ps2.step(), Err(error));
        before.assert_unchanged(&ps2);
    }
}

#[test]
fn physical_kseg0_and_kseg1_fifo_addresses_render_identical_vram_through_ee() {
    let packet = scene::scene_packet();
    let mut reference = None;
    for address in FIFO_ALIASES {
        let mut ps2 = Ps2::default();
        ps2.load_elf(&scene::fifo_elf(&packet, address)).unwrap();
        ps2.run_instructions(scene::retired_instructions(packet.len()))
            .unwrap();
        assert_eq!(ps2.cpu().register(9).unwrap() as u32, address);
        assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
        assert_eq!(
            ps2.cpu().instructions_retired(),
            u64::from(scene::SCENE_RETIRED)
        );
        scene::assert_scene_vram(ps2.bus().gs().vram());
        scene::assert_scene_pixels(
            &ps2.bus()
                .gs()
                .read_psmct32_rect(scene::scene_view(false))
                .unwrap(),
            false,
        );
        if let Some((vram, gif)) = &reference {
            assert!(ps2.bus().gs().vram() == vram);
            assert_eq!(ps2.bus().gif(), gif);
        } else {
            reference = Some((ps2.bus().gs().vram().to_vec(), *ps2.bus().gif()));
        }
    }
}

#[test]
fn instruction_chunking_and_single_steps_preserve_partial_gif_and_final_machine_state() {
    let baseline = run_scene();
    let elf = scene::scene_elf();
    for chunks in [
        &[1u32][..],
        &[2, 7, 1, 3, 8, 5],
        &[5, 1, 0, 1, 3, 16, 2, 27],
        &[97, 11, 23],
    ] {
        let mut ps2 = Ps2::default();
        ps2.load_elf(&elf).unwrap();
        let mut retired = 0;
        let mut index = 0;
        while retired < scene::SCENE_RETIRED {
            let count = chunks[index % chunks.len()].min(scene::SCENE_RETIRED - retired);
            if chunks == [1] {
                ps2.step().unwrap();
            } else {
                assert_eq!(ps2.run_instructions(count), Ok(count));
            }
            retired += count;
            index += 1;
        }
        assert_eq!(ps2.cpu(), baseline.cpu());
        assert_eq!(ps2.bus().gif(), baseline.bus().gif());
        assert!(ps2.bus().gs().vram() == baseline.bus().gs().vram());
        assert_eq!(
            ps2.bus().read_bytes(0, RAM_SIZE),
            baseline.bus().read_bytes(0, RAM_SIZE)
        );
    }
}

#[test]
fn unknown_ad_qword_returns_precise_cpu_fault_without_losing_prior_stores() {
    let mut packet = scene::scene_packet();
    packet.extend([tag(1, None), ad(0xff, 0x1234_5678)]);
    let mut ps2 = Ps2::default();
    ps2.load_elf(&scene::fifo_elf(&packet, FIFO)).unwrap();
    let retired = before_store(packet.len() - 1);
    ps2.run_instructions(retired).unwrap();
    assert!(!ps2.bus().gif().is_idle());
    scene::assert_scene_vram(ps2.bus().gs().vram());
    let before = Snapshot::take(&ps2);
    let expected = RunError::Cpu(CpuFault {
        pc: STORE_PC,
        instruction: Some(SQ),
        in_delay_slot: false,
        kind: FaultKind::Memory(BusError::Graphics(GraphicsError::UnsupportedRegister {
            register: 0xff,
        })),
    });
    for _ in 0..2 {
        assert_eq!(ps2.step(), Err(expected));
        assert_eq!(ps2.cpu().instructions_retired(), u64::from(retired));
        before.assert_unchanged(&ps2);
    }
    scene::assert_scene_pixels(
        &ps2.bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(false))
            .unwrap(),
        false,
    );
}

#[test]
fn failed_draw_preserves_all_vram_and_pending_vertex_and_can_retry_same_sq() {
    let color = 0x8060_20f0u32;
    let mut packet = scene::scene_packet();
    packet.extend([
        tag(4, Some(6)),
        ad(1, u64::from(color)),
        ad(0x4c, 511 | (2 << 16)),
        ad(5, vertex(0, 0)),
        ad(5, vertex(16, 48)),
    ]);
    let mut ps2 = Ps2::default();
    ps2.load_elf(&scene::fifo_elf(&packet, FIFO)).unwrap();
    ps2.run_instructions(before_store(packet.len() - 1))
        .unwrap();
    let original = ps2
        .bus()
        .gs()
        .read_psmct32_rect(scene::scene_view(false))
        .unwrap();
    scene::assert_scene_pixels(&original, false);
    let before = Snapshot::take(&ps2);
    let expected = RunError::Cpu(CpuFault {
        pc: STORE_PC,
        instruction: Some(SQ),
        in_delay_slot: false,
        kind: FaultKind::Memory(BusError::Graphics(GraphicsError::VramOutOfBounds)),
    });
    for _ in 0..2 {
        assert_eq!(ps2.step(), Err(expected));
        before.assert_unchanged(&ps2);
    }

    // Debugger repair via real Bus/GIF writes, without replacing CPU registers or
    // the pending GS vertex. Resetting GIF must not clear GS assembly or VRAM.
    ps2.bus_mut().write_u32(0x1000_3000, 1).unwrap();
    for q in [tag(1, None), ad(0x4c, 3 | (2 << 16)), tag(1, None)] {
        ps2.bus_mut().write_u128(FIFO, q).unwrap();
    }
    assert_eq!(ps2.cpu(), &before.cpu);
    assert!(ps2.bus().gs().vram() == before.vram);
    ps2.step().unwrap(); // Retry the original SQ and original loaded XYZ2 qword.
    assert!(ps2.bus().gif().is_idle());
    assert_overlay(&ps2, original, 16, 48, color);
    ps2.run_instructions(4).unwrap();
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    assert_eq!(
        ps2.cpu().instructions_retired(),
        u64::from(scene::retired_instructions(packet.len()))
    );
}

#[test]
fn rejected_reload_preserves_rendering_and_a_partial_packet_after_valid_first_segment() {
    let mut ps2 = run_scene();
    let original = ps2
        .bus()
        .gs()
        .read_psmct32_rect(scene::scene_view(false))
        .unwrap();
    let color = 0x8025_4789;
    pending_sprite(ps2.bus_mut(), color);
    ps2.bus_mut().write_u32(0x4000, 0xdead_beef).unwrap();
    let before = Snapshot::take(&ps2);
    let mut bad = scene::scene_elf();
    let ram = ps2
        .bus()
        .read_bytes(scene::ENTRY, bad.len() - 0x100 + 16)
        .unwrap()
        .to_vec();
    bad[44..46].copy_from_slice(&2u16.to_le_bytes());
    // The first PT_LOAD is valid. A later segment must fail before ANY reset/load.
    for (offset, value) in [
        (84, 1u32),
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
    assert!(matches!(
        ps2.load_elf(&bad),
        Err(ElfError::SegmentFileOutOfBounds { index: 1, .. })
    ));
    assert!(ps2.is_loaded());
    before.assert_unchanged(&ps2);
    assert_eq!(ps2.bus().read_bytes(scene::ENTRY, ram.len()).unwrap(), ram);
    assert_eq!(ps2.bus().read_u32(0x4000), Ok(0xdead_beef));
    ps2.bus_mut().write_u128(FIFO, ad(5, vertex(4, 4))).unwrap();
    assert!(ps2.bus().gif().is_idle());
    assert_overlay(&ps2, original, 4, 4, color);
}

#[test]
fn successful_reload_clears_graphics_registers_parser_vram_and_cpu() {
    let mut ps2 = run_scene();
    pending_sprite(ps2.bus_mut(), 0x8025_4789);
    ps2.bus_mut().write_u32(0x4000, 0xdead_beef).unwrap();
    ps2.bus_mut()
        .write_u32(SCRATCHPAD_BASE, 0x1234_5678)
        .unwrap();
    ps2.load_elf(&scene::scene_elf()).unwrap();
    assert_eq!(ps2.cpu(), &Cpu::new(scene::ENTRY));
    assert_eq!(ps2.bus().gif(), &GifPath3::default());
    assert!(ps2.bus().gs().vram().iter().all(|&b| b == 0));
    assert_eq!(ps2.bus().read_u32(0x4000), Ok(0));
    assert_eq!(ps2.bus().read_u32(SCRATCHPAD_BASE), Ok(0));
    // FRAME/TEST/ZBUF must be unconfigured, not just the image cleared.
    ps2.bus_mut().write_u128(FIFO, tag(1, None)).unwrap();
    assert!(matches!(
        ps2.bus_mut().write_u128(FIFO, ad(5, 0)),
        Err(BusError::Graphics(GraphicsError::InvalidState { .. }))
    ));
    ps2.bus_mut().write_u32(0x1000_3000, 1).unwrap();
    ps2.run_instructions(scene::SCENE_RETIRED).unwrap();
    scene::assert_scene_vram(ps2.bus().gs().vram());
    scene::assert_scene_pixels(
        &ps2.bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(false))
            .unwrap(),
        false,
    );
}

#[test]
fn fifo_reads_wrong_widths_holes_and_arbitrary_byte_spans_cannot_feed_the_parser() {
    let mut ps2 = run_scene();
    pending_sprite(ps2.bus_mut(), 0x8025_4789);
    let before = Snapshot::take(&ps2);
    for address in FIFO_ALIASES {
        let bus = ps2.bus_mut();
        for (size, result) in [
            (1, bus.write_u8(address, 0)),
            (2, bus.write_u16(address, 0)),
            (4, bus.write_u32(address, 0)),
            (8, bus.write_u64(address, 0)),
            (
                16,
                bus.write_bytes(address, &ad(5, vertex(4, 4)).to_le_bytes()),
            ),
            (0, bus.write_bytes(address, &[])),
        ] {
            assert_eq!(result, Err(BusError::Unmapped { address, size }));
        }
        for (size, result) in [
            (1, bus.read_u8(address).map(|_| ())),
            (2, bus.read_u16(address).map(|_| ())),
            (4, bus.read_u32(address).map(|_| ())),
            (8, bus.read_u64(address).map(|_| ())),
            (16, bus.read_u128(address).map(|_| ())),
            (16, bus.read_bytes(address, 16).map(|_| ())),
        ] {
            assert_eq!(result, Err(BusError::Unmapped { address, size }));
        }
        assert_eq!(
            bus.write_u128(address + 8, 0),
            Err(BusError::Unaligned {
                address: address + 8,
                alignment: 16
            })
        );
        assert_eq!(
            bus.write_u128(address + 16, 0),
            Err(BusError::Unmapped {
                address: address + 16,
                size: 16
            })
        );
        before.assert_unchanged(&ps2);
    }
}

#[test]
fn ee_narrow_stores_to_fifo_fault_before_consuming_a_qword() {
    let mut ps2 = Ps2::default();
    for address in FIFO_ALIASES {
        for (instruction, size) in [
            (0xa12b_0000u32, 1),
            (0xa52b_0000, 2),
            (0xad2b_0000, 4),
            (0xfd2b_0000, 8),
        ] {
            let mut elf = scene::fifo_elf(&scene::scene_packet(), address);
            // Replace only SQ with SB/SH/SW/SD t3,0(t1) in the original loop.
            elf[0x118..0x11c].copy_from_slice(&instruction.to_le_bytes());
            ps2.load_elf(&elf).unwrap();
            ps2.run_instructions(before_store(0)).unwrap();
            let before = Snapshot::take(&ps2);
            assert_eq!(
                ps2.step(),
                Err(RunError::Cpu(CpuFault {
                    pc: STORE_PC,
                    instruction: Some(instruction),
                    in_delay_slot: false,
                    kind: FaultKind::Memory(BusError::Unmapped { address, size }),
                }))
            );
            before.assert_unchanged(&ps2);
            assert!(ps2.bus().gif().is_idle());
        }
    }
}

#[test]
fn gif_control_aliases_reset_only_parser_and_unsupported_modes_are_atomic() {
    let mut ps2 = run_scene();
    for (index, ctrl) in [0x1000_3000, 0x9000_3000, 0xb000_3000]
        .into_iter()
        .enumerate()
    {
        let color = 0x8025_4700 | index as u32;
        let original = ps2
            .bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(false))
            .unwrap();
        pending_sprite(ps2.bus_mut(), color);
        let before = Snapshot::take(&ps2);
        ps2.bus_mut().write_u32(ctrl, 0).unwrap();
        ps2.bus_mut().write_u32(ctrl + 16, 0).unwrap();
        before.assert_unchanged(&ps2);
        for (address, value) in [(ctrl, 2), (ctrl, 8), (ctrl + 16, 1), (ctrl + 16, 4)] {
            assert!(matches!(
                ps2.bus_mut().write_u32(address, value),
                Err(BusError::Graphics(GraphicsError::UnsupportedState { .. }))
            ));
            before.assert_unchanged(&ps2);
        }
        ps2.bus_mut().write_u32(ctrl, 1).unwrap();
        assert_eq!(ps2.bus().gif(), &GifPath3::default());
        assert_eq!(ps2.cpu(), &before.cpu);
        assert!(ps2.bus().gs().vram() == before.vram);
        for q in [tag(1, None), ad(5, vertex(4, 4))] {
            ps2.bus_mut().write_u128(FIFO, q).unwrap();
        }
        assert_overlay(&ps2, original, 4, 4, color);
    }
}
