//! Local-only ISO boot diagnostic. Never extracts assets or treats a fault as success.
use extralife_ps2::disc::Iso9660;
use extralife_ps2::{FaultKind, Ps2, RunError};
use std::collections::VecDeque;
use std::fs::File;
use std::process::ExitCode;

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args
        .next()
        .ok_or("usage: run_iso [--hle] <image.iso> [max-instructions]")?;
    let (hle, path) = if first == "--hle" {
        (true, args.next().ok_or("--hle requires an ISO path")?)
    } else {
        (false, first)
    };
    let budget = match args.next() {
        Some(value) => value
            .to_str()
            .ok_or("instruction budget must be UTF-8 digits")?
            .parse::<u64>()?,
        None => 1_000_000,
    };
    if args.next().is_some() || !(1..=100_000_000).contains(&budget) {
        return Err(
            "usage: run_iso [--hle] <image.iso> [max-instructions in 1..=100000000]".into(),
        );
    }
    let file = File::open(&path)?;
    println!(
        "ISO: {} ({} bytes)",
        path.to_string_lossy(),
        file.metadata()?.len()
    );
    let mut disc = Iso9660::open(file)?;
    let boot = disc.boot_executable()?;
    println!(
        "BOOT2: {}; mode: {}; ELF: {} bytes",
        boot.boot_path,
        boot.video_mode.as_deref().unwrap_or("unspecified"),
        boot.elf.len()
    );
    let mut ps2 = Ps2::default();
    if hle {
        ps2.load_elf_hle(&boot.elf, &[&boot.boot_path])?;
    } else {
        ps2.load_elf(&boot.elf)?;
    }
    println!(
        "Entry: {:#010x}; budget: {budget} instructions",
        ps2.cpu().pc()
    );
    if hle {
        println!("Explicit startup HLE profile: selected single-thread services, not BIOS or CDVD emulation.");
        println!("Launch argv[0]: {}; stack frame/layout is an HLE policy, not hardware-conformance evidence.", boot.boot_path);
    } else {
        println!(
            "Bare-metal ELF diagnostic: no kernel services; pass --hle to opt into startup HLE."
        );
    }
    let mut trace = VecDeque::with_capacity(16);
    for _ in 0..budget {
        if trace.len() == 16 {
            trace.pop_front();
        }
        let pc = ps2.cpu().pc();
        trace.push_back((pc, ps2.bus().read_u32(pc).ok(), ps2.cpu().in_delay_slot()));
        if let Err(error) = ps2.step() {
            eprintln!(
                "Stopped after {} retired instructions: {error}",
                ps2.cpu().instructions_retired()
            );
            eprintln!("Recent PCs / instruction words (last entry did not retire):");
            for (address, instruction, delay) in trace {
                eprintln!(
                    "  {address:#010x}: {}{}",
                    instruction
                        .map_or_else(|| "fetch failed".into(), |word| format!("{word:#010x}")),
                    if delay { " [delay slot]" } else { "" }
                );
            }
            for (name, index) in [
                ("v0", 2),
                ("v1", 3),
                ("a0", 4),
                ("a1", 5),
                ("a2", 6),
                ("a3", 7),
                ("t0", 8),
                ("gp", 28),
                ("sp", 29),
                ("ra", 31),
            ] {
                eprintln!(
                    "  {name} = {:#018x}",
                    ps2.cpu().register(index).unwrap() as u64
                );
            }
            if let Some(kernel) = ps2.kernel() {
                eprintln!(
                    "Handled HLE syscalls: {}; semaphore records: {}",
                    kernel.handled_syscalls(),
                    kernel.semaphores().len()
                );
                if let Some(thread) = kernel.main_thread() {
                    eprintln!(
                        "HLE thread {}: stack [{:#010x}, {:#010x}), initial SP {:#010x}, argc {}",
                        thread.id,
                        thread.stack_base,
                        thread.stack_base + thread.stack_size,
                        thread.initial_sp,
                        thread.argc
                    );
                }
                if let Some(heap) = kernel.heap() {
                    eprintln!("HLE heap: [{:#010x}, {:#010x})", heap.base, heap.end);
                }
            }
            let syscall_fault = match error {
                RunError::Cpu(fault) | RunError::Kernel { fault, .. } => {
                    matches!(fault.kind, FaultKind::Syscall { .. })
                }
                _ => false,
            };
            if syscall_fault {
                let number = ps2.cpu().register(3).unwrap() as u32 as i32;
                eprintln!(
                    "Stopped at EE kernel syscall selector (v1): {number} ({:#x})",
                    number.unsigned_abs()
                );
            }
            return Err("execution stopped; this is not a successful game boot".into());
        }
    }
    Err(format!(
        "instruction budget exhausted at PC {:#010x}; no game-boot success inferred",
        ps2.cpu().pc()
    )
    .into())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
