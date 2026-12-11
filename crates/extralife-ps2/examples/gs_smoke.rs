// SPDX-License-Identifier: MIT
//! Render an original hand-encoded scene through EE -> GIF -> GS VRAM.
//! Usage: gs_smoke [output.png] [output.elf]
//! No arguments means validation only. Exports refuse to overwrite files.
//! PNG is an opaque-alpha PSMCT32 debugger view, not a timed GS scanout.

use extralife_ps2::{CpuFault, FaultKind, Ps2, RunError};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;

#[path = "../tests/support/graphics.rs"]
mod scene;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let png_path = args.next().map(PathBuf::from);
    let elf_path = args.next().map(PathBuf::from);
    if args.next().is_some() || (png_path.is_some() && png_path == elf_path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: gs_smoke [output.png] [output.elf]; output paths must differ",
        )
        .into());
    }

    let elf = scene::scene_elf();
    let mut ps2 = Ps2::default();
    ps2.load_elf(&elf)?;
    ps2.run_instructions(scene::SCENE_RETIRED)?;
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    let cpu = ps2.cpu().clone();
    assert_eq!(
        ps2.step(),
        Err(RunError::Cpu(CpuFault {
            pc: scene::BREAK_PC,
            instruction: Some(0x0000_000d),
            in_delay_slot: false,
            kind: FaultKind::Breakpoint { code: 0 },
        }))
    );
    assert_eq!(ps2.cpu(), &cpu);
    assert!(ps2.bus().gif().is_idle());

    let rgba = ps2.bus().gs().read_psmct32_rect(scene::scene_view(true))?;
    scene::assert_scene_pixels(&rgba, true);
    scene::assert_scene_vram(ps2.bus().gs().vram());
    println!(
        "GS smoke passed: {} EE instructions, {} GIF qwords, {}x{} PSMCT32 debugger view; BREAK at {:#010x}",
        ps2.cpu().instructions_retired(), scene::SCENE_QWORDS,
        scene::SCENE_WIDTH, scene::SCENE_HEIGHT, ps2.cpu().pc(),
    );
    println!("Every pixel and swizzled golden offsets verified. PNG alpha is forced opaque only in the view; no scanout/frame timing is synthesized.");

    if let Some(path) = png_path {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        PngEncoder::new(&mut file).write_image(
            &rgba,
            u32::from(scene::SCENE_WIDTH),
            u32::from(scene::SCENE_HEIGHT),
            ExtendedColorType::Rgba8,
        )?;
        println!("Wrote original-scene debugger PNG: {}", path.display());
    }
    if let Some(path) = elf_path {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(&elf)?;
        println!(
            "Wrote original hand-encoded ELF: {} ({} bytes)",
            path.display(),
            elf.len()
        );
    }
    Ok(())
}
