//! Run an original hand-encoded ELF, with no BIOS, SDK, or downloaded ROM.
use extralife_ps2::bus::SCRATCHPAD_BASE;
use extralife_ps2::{FaultKind, Ps2, RunError};

#[path = "../tests/support/mod.rs"]
mod support;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut ps2 = Ps2::default();
    ps2.load_elf(&support::smoke_elf())?;
    ps2.run_instructions(support::RETIRED)?;
    let sum = ps2.bus().read_u32(SCRATCHPAD_BASE)?;
    let delay_slots = ps2.bus().read_u32(0x2000)?;
    assert_eq!((sum, delay_slots), (15, 5));
    assert_eq!(ps2.cpu().pc(), support::BREAK_PC);
    assert!(matches!(ps2.step(), Err(RunError::Cpu(fault))
        if fault.kind == FaultKind::Breakpoint { code: 0 }));
    println!(
        "PS2 EE smoke passed: {} instructions; sum={sum}; delay slots={delay_slots}; BREAK at {:#010x}",
        ps2.cpu().instructions_retired(), ps2.cpu().pc(),
    );
    Ok(())
}
