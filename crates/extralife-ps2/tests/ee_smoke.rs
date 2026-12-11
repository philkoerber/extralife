use extralife_ps2::bus::{BusError, RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};
use extralife_ps2::{FaultKind, Ps2, RunError, MAX_INSTRUCTION_BUDGET};
mod support;
use support::*;

#[test]
fn elf_to_cpu_to_memory_executes_real_instructions_without_a_bios() {
    let mut ps2 = Ps2::default();
    ps2.load_elf(&smoke_elf()).unwrap();
    assert_eq!(ps2.cpu().pc(), ENTRY);
    assert_eq!(ps2.run_instructions(RETIRED), Ok(RETIRED));
    assert_eq!(ps2.cpu().pc(), BREAK_PC);
    assert_eq!(ps2.cpu().register(8), Some(0));
    assert_eq!(ps2.cpu().register(9), Some(15));
    assert_eq!(ps2.cpu().register(10), Some(5));
    assert_eq!(ps2.bus().read_u32(SCRATCHPAD_BASE), Ok(15));
    assert_eq!(ps2.bus().read_u32(0x2000), Ok(5));
    assert_eq!(ps2.bus().read_u32(0xa000_2000), Ok(5));
    let cpu = ps2.cpu().clone();
    let error = ps2.step().unwrap_err();
    assert!(matches!(error, RunError::Cpu(fault)
        if fault.pc == BREAK_PC && fault.kind == FaultKind::Breakpoint { code: 0 }));
    assert_eq!(ps2.cpu(), &cpu);
    assert_eq!(ps2.step(), Err(error));
}

#[test]
fn batching_and_single_stepping_are_identical() {
    let mut batched = Ps2::default();
    let mut stepped = Ps2::default();
    for ps2 in [&mut batched, &mut stepped] {
        ps2.load_elf(&smoke_elf()).unwrap();
    }
    batched.run_instructions(RETIRED).unwrap();
    for _ in 0..RETIRED {
        stepped.step().unwrap();
    }
    assert_eq!(batched.cpu(), stepped.cpu());
    assert_eq!(
        batched.bus().read_bytes(0, RAM_SIZE),
        stepped.bus().read_bytes(0, RAM_SIZE)
    );
    assert_eq!(
        batched.bus().read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE),
        stepped.bus().read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
    );
}

#[test]
fn rejected_reload_is_atomic_even_after_a_valid_first_segment_and_pending_branch() {
    let mut ps2 = Ps2::default();
    let good = smoke_elf();
    ps2.load_elf(&good).unwrap();
    ps2.run_instructions(5).unwrap();
    assert!(ps2.cpu().in_delay_slot());
    ps2.bus_mut().write_u32(0x3500, 0xdead_beef).unwrap();
    ps2.bus_mut()
        .write_u32(SCRATCHPAD_BASE, 0xbeef_dead)
        .unwrap();
    let cpu = ps2.cpu().clone();
    let ram = ps2.bus().read_bytes(0, RAM_SIZE).unwrap().to_vec();
    let scratchpad = ps2
        .bus()
        .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
        .unwrap()
        .to_vec();
    let mut bad = good.clone();
    bad[44..46].copy_from_slice(&2u16.to_le_bytes());
    put_u32(&mut bad, 84, 1); // Second PT_LOAD: invalid file range, after valid code segment.
    put_u32(&mut bad, 88, 0xffff_fff0);
    put_u32(&mut bad, 92, 0x4000);
    put_u32(&mut bad, 100, 16);
    put_u32(&mut bad, 104, 16);
    assert!(ps2.load_elf(&bad).is_err());
    assert!(ps2.is_loaded());
    assert_eq!(ps2.cpu(), &cpu);
    assert_eq!(ps2.bus().read_bytes(0, RAM_SIZE).unwrap(), ram);
    assert_eq!(
        ps2.bus()
            .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
            .unwrap(),
        scratchpad
    );
    ps2.step().unwrap(); // Pending branch still reaches the loop after its slot.
    assert_eq!(ps2.cpu().pc(), ENTRY + 8);
    assert_eq!(ps2.cpu().register(10), Some(1));
}

#[test]
fn successful_reload_clears_cpu_bss_ram_scratchpad_and_pending_branches() {
    let mut ps2 = Ps2::default();
    let bytes = smoke_elf();
    ps2.load_elf(&bytes).unwrap();
    ps2.run_instructions(5).unwrap();
    ps2.bus_mut().write_u32(ENTRY + 48, u32::MAX).unwrap(); // BSS
    ps2.bus_mut()
        .write_u32(RAM_SIZE as u32 - 4, u32::MAX)
        .unwrap();
    ps2.bus_mut().write_u32(SCRATCHPAD_BASE, u32::MAX).unwrap();
    ps2.load_elf(&bytes).unwrap();
    assert_eq!(ps2.cpu().pc(), ENTRY);
    assert!(!ps2.cpu().in_delay_slot());
    assert_eq!(ps2.cpu().instructions_retired(), 0);
    for index in 0..32 {
        assert_eq!(ps2.cpu().register(index), Some(0));
    }
    assert_eq!(ps2.cpu().hi(), 0);
    assert_eq!(ps2.cpu().lo(), 0);
    assert_eq!(ps2.bus().read_bytes(ENTRY + 48, 16).unwrap(), &[0; 16]);
    assert_eq!(ps2.bus().read_u32(RAM_SIZE as u32 - 4), Ok(0));
    assert_eq!(ps2.bus().read_u32(SCRATCHPAD_BASE), Ok(0));
    ps2.run_instructions(RETIRED).unwrap();
    assert_eq!(ps2.bus().read_u32(SCRATCHPAD_BASE), Ok(15));
}

#[test]
fn only_a_successful_load_enables_execution() {
    let mut ps2 = Ps2::default();
    assert!(!ps2.is_loaded());
    assert_eq!(ps2.step(), Err(RunError::NotLoaded));
    assert_eq!(ps2.run_instructions(0), Err(RunError::NotLoaded));
    assert!(ps2.load_elf(b"not an ELF or supported disc image").is_err());
    assert!(!ps2.is_loaded());
    ps2.load_elf(&smoke_elf()).unwrap();
    let cpu = ps2.cpu().clone();
    assert_eq!(ps2.run_instructions(0), Ok(0));
    assert_eq!(
        ps2.run_instructions(MAX_INSTRUCTION_BUDGET + 1),
        Err(RunError::BudgetTooLarge {
            requested: MAX_INSTRUCTION_BUDGET + 1,
            limit: MAX_INSTRUCTION_BUDGET
        })
    );
    assert_eq!(ps2.cpu(), &cpu);
}

#[test]
fn infinite_guest_loop_obeys_the_instruction_budget() {
    let mut ps2 = Ps2::default();
    ps2.load_elf(&elf(&[0x0800_0000 | (ENTRY >> 2), 0]))
        .unwrap();
    assert_eq!(ps2.run_instructions(1_000), Ok(1_000));
    assert_eq!(ps2.cpu().instructions_retired(), 1_000);
    assert_eq!(ps2.cpu().pc(), ENTRY);
}

#[test]
fn unimplemented_hardware_is_a_fault_not_a_silent_success() {
    let mut ps2 = Ps2::default();
    ps2.load_elf(&elf(&[0x3c08_1200, 0xad00_0000])).unwrap(); // GS MMIO store
    let error = ps2.run_instructions(2).unwrap_err();
    assert!(matches!(error, RunError::Cpu(fault)
        if fault.pc == ENTRY + 4 && fault.kind == FaultKind::Memory(BusError::Unmapped { address: 0x1200_0000, size: 4 })));
    assert_eq!(ps2.cpu().instructions_retired(), 1);
    assert!(error.to_string().contains("0x12000000"));
    ps2.load_elf(&elf(&[0x4008_6000])).unwrap(); // MFC0 is not implemented.
    assert!(matches!(ps2.step(), Err(RunError::Cpu(fault))
        if fault.pc == ENTRY && fault.kind == FaultKind::UnsupportedInstruction));
    assert_eq!(ps2.cpu().instructions_retired(), 0);
}
