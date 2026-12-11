// SPDX-License-Identifier: MIT
//! Native integration regressions for the explicit startup HLE profile.
//! Every service is reached by executing an original hand-encoded ELF's SYSCALL;
//! no SDK startup code, BIOS, downloaded assets, or direct kernel mutation.

use extralife_ps2::bus::{
    BusError, GIF_CTRL, GIF_FIFO, RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE,
};
use extralife_ps2::gif::GifPath3;
use extralife_ps2::gs::GraphicsError;
use extralife_ps2::kernel::{Heap, MainThread, Semaphore};
use extralife_ps2::{
    Cpu, CpuFault, ElfError, FaultKind, HleLoadError, KernelError, Ps2, RunError,
    MAX_INSTRUCTION_BUDGET,
};

#[path = "support/kernel.rs"]
mod support;
use support::*;

// Reuse only the project's original graphics fixture, not an external asset.
#[path = "support/graphics.rs"]
mod scene;

const LIVE_GP: u32 = 0x0013_0060;
const LIVE_SP: u32 = 0x0014_0060;
const RESULTS: u32 = ARGS + 0x200;
const AUTO_STACK: u32 = RAM_SIZE as u32 - STACK_SIZE;
const AUTO_SP: u32 = RAM_SIZE as u32 - 16;
const HIGH_BSS: u32 = 0x0090_0000;
const IMAGE_END: u32 = HIGH_BSS + 0x1003;
const OVERLAY: u32 = 0x8025_4789;
const SEMA_SOURCE: u32 = AUTO_SP - 32;
const SEMA_FIRST: [u32; 6] = [0x8000_0000, 7, 3, u32::MAX, 0, 0x89ab_cdef];
const SEMA_SECOND: [u32; 6] = [
    u32::MAX,
    i32::MAX as u32,
    i32::MAX as u32,
    0x8000_0000,
    0,
    0x7654_3210,
];
const HANDLER: u32 = 0x0040_0000;
const HOOK_FIRST: u32 = 0xa000_0000 | HANDLER;
const HOOK_REPLACEMENT: u32 = 0x8000_0000 | (HANDLER + 16);

#[test]
fn startup_hle_is_opt_in_and_bare_syscalls_remain_precise_faults() {
    let mut code = Vec::new();
    li(&mut code, 3, 0x7f);
    code.push(syscall(0x3c)); // The instruction immediate is NOT the selector.
    code.push(i(0x09, 0, 8, 7)); // Must not consume another instruction of budget.
    let bytes = elf(&code);
    let mut bare = Ps2::default();
    let mut hle = Ps2::default();
    bare.load_elf(&bytes).unwrap();
    hle.load_elf_hle(&bytes, &["not copied until SetupThread"])
        .unwrap();
    assert!(bare.kernel().is_none());
    assert_eq!(bare.cpu(), &Cpu::new(ENTRY));
    assert_eq!(hle.cpu(), bare.cpu());
    assert_eq!(hle.kernel().unwrap().main_thread(), None);
    assert_eq!(hle.kernel().unwrap().heap(), None);
    assert_eq!(hle.kernel().unwrap().handled_syscalls(), 0);
    assert!(hle
        .bus()
        .read_bytes(ARGS, SARGS_SIZE)
        .unwrap()
        .iter()
        .all(|&b| b == 0));

    for ps2 in [&mut bare, &mut hle] {
        assert_eq!(ps2.run_instructions(2), Ok(2));
    }
    let before = Snapshot::take(&bare);
    let expected = RunError::Cpu(CpuFault {
        pc: ENTRY + 8,
        instruction: Some(syscall(0x3c)),
        in_delay_slot: false,
        kind: FaultKind::Syscall { code: 0x3c },
    });
    assert_eq!(bare.run_instructions(2), Err(expected));
    assert_eq!(bare.step(), Err(expected));
    before.assert_unchanged(&bare);

    let before = hle.cpu().clone();
    assert_eq!(hle.run_instructions(1), Ok(1));
    assert_completed(&hle, &before, Some(RAM_SIZE as u64));
    assert_eq!(hle.cpu().register(8), Some(0));
    assert_eq!(hle.kernel().unwrap().handled_syscalls(), 1);
    hle.step().unwrap();
    assert_eq!(hle.cpu().register(8), Some(7));
}

#[test]
fn a_real_startup_program_installs_returned_sp_reads_argv_and_uses_heap_bounds() {
    let program = startup_program();
    let arguments = ["boot.elf", "π", ""];
    let mut ps2 = loaded(&program.code, &arguments);
    // SetupThread may write sargs, but must not clear or synthesize stack bytes.
    let stack = vec![0xa5; STACK_SIZE as usize];
    ps2.bus_mut().write_bytes(AUTO_STACK, &stack).unwrap();
    ps2.run_instructions(program.thread_index as u32).unwrap();
    let before = Snapshot::take(&ps2);
    assert_eq!(ps2.cpu().register(28), Some(u128::from(LIVE_GP)));
    assert_eq!(ps2.cpu().register(29), Some(u128::from(LIVE_SP)));
    ps2.step().unwrap();
    assert_completed(&ps2, &before.cpu, Some(u64::from(AUTO_SP)));
    before.assert_only_sargs_written(&ps2, 0xa000_0000 | ARGS);
    assert_sargs(&ps2, 0xa000_0000 | ARGS, &arguments);
    assert_eq!(
        ps2.bus().read_bytes(AUTO_STACK, stack.len()).unwrap(),
        stack
    );
    assert_eq!(
        ps2.kernel().unwrap().main_thread(),
        Some(&MainThread {
            id: 1,
            gp: GP,
            stack_base: AUTO_STACK,
            stack_physical_base: AUTO_STACK,
            stack_size: STACK_SIZE,
            initial_sp: AUTO_SP,
            args: 0xa000_0000 | ARGS,
            argc: 3,
            root_func: ROOT,
        })
    );

    let remaining = program.heap_index - program.thread_index - 1;
    ps2.run_instructions(remaining as u32).unwrap();
    let before = Snapshot::take(&ps2);
    ps2.step().unwrap();
    assert_completed(&ps2, &before.cpu, None); // SetupHeap is void, including v0.
    before.assert_bus_unchanged(&ps2);
    assert_eq!(
        ps2.kernel().unwrap().heap(),
        Some(&Heap {
            base: 0x8000_0000 | HEAP_BASE,
            end: 0x8000_0000 | AUTO_STACK
        })
    );
    assert_ne!(
        ps2.kernel().unwrap().heap().unwrap().end,
        0x8000_0000 | AUTO_SP
    );
    let remaining = program.code.len() - program.heap_index - 2;
    assert_eq!(ps2.run_instructions(remaining as u32), Ok(remaining as u32));

    assert_startup_results(&ps2, &program);
    let before = Snapshot::take(&ps2);
    assert!(matches!(
        ps2.step(),
        Err(RunError::Cpu(CpuFault {
            kind: FaultKind::Breakpoint { code: 0 },
            ..
        }))
    ));
    before.assert_unchanged(&ps2);
}

#[test]
fn single_steps_batches_and_faulting_batches_count_each_handled_syscall_once() {
    let program = startup_program();
    let retired = program.code.len() as u32 - 1;
    let arguments = ["boot.elf", "π", ""];
    let bytes = elf(&program.code);
    let mut stepped = Ps2::default();
    let mut batched = Ps2::default();
    let mut chunked = Ps2::default();
    for ps2 in [&mut stepped, &mut batched, &mut chunked] {
        ps2.load_elf_hle(&bytes, &arguments).unwrap();
    }
    let mut calls = 0;
    for index in 0..retired {
        let instruction = stepped.bus().read_u32(stepped.cpu().pc()).unwrap();
        if instruction & 0xfc00_003f == 0x0c {
            calls += 1;
        }
        stepped.step().unwrap();
        assert_eq!(stepped.cpu().instructions_retired(), u64::from(index + 1));
        assert_eq!(stepped.kernel().unwrap().handled_syscalls(), calls);
    }
    assert_eq!(calls, 6);
    assert_eq!(batched.run_instructions(retired), Ok(retired));
    let chunks = [1, 2, 7, 1, 13, 3, 5];
    let mut done = 0;
    for size in chunks.into_iter().cycle() {
        let budget = size.min(retired - done);
        assert_eq!(chunked.run_instructions(budget), Ok(budget));
        done += budget;
        if done == retired {
            break;
        }
    }
    let before = Snapshot::take(&stepped);
    before.assert_unchanged(&batched);
    before.assert_unchanged(&chunked);
    assert_startup_results(&stepped, &program);

    // A run that reaches BREAK retains all earlier services and stores, but
    // neither retires the fault nor spends any hidden HLE instruction budget.
    chunked.load_elf_hle(&bytes, &arguments).unwrap();
    let error = chunked.run_instructions(retired + 10).unwrap_err();
    assert!(matches!(
        error,
        RunError::Cpu(CpuFault {
            kind: FaultKind::Breakpoint { code: 0 },
            ..
        })
    ));
    before.assert_unchanged(&chunked);
    assert_eq!(chunked.run_instructions(1), Err(error));
    before.assert_unchanged(&chunked);
}

#[test]
fn zero_oversized_and_maximum_budgets_do_not_hide_extra_hle_work() {
    let mut code = Vec::new();
    li(&mut code, 3, 0x7f);
    code.extend([syscall(0), jump(ENTRY + 8), 0]);
    let mut ps2 = loaded(&code, &[]);
    ps2.run_instructions(2).unwrap(); // Next instruction is a handleable syscall.
    let before = Snapshot::take(&ps2);
    assert_eq!(ps2.run_instructions(0), Ok(0));
    for requested in [MAX_INSTRUCTION_BUDGET + 1, u32::MAX] {
        assert_eq!(
            ps2.run_instructions(requested),
            Err(RunError::BudgetTooLarge {
                requested,
                limit: MAX_INSTRUCTION_BUDGET,
            })
        );
        before.assert_unchanged(&ps2);
    }
    assert_eq!(
        ps2.run_instructions(MAX_INSTRUCTION_BUDGET),
        Ok(MAX_INSTRUCTION_BUDGET)
    );
    assert_eq!(
        ps2.cpu().instructions_retired(),
        u64::from(MAX_INSTRUCTION_BUDGET) + 2
    );
    assert_eq!(
        ps2.kernel().unwrap().handled_syscalls(),
        u64::from(MAX_INSTRUCTION_BUDGET.div_ceil(3))
    );
    assert_eq!(ps2.cpu().pc(), ENTRY + 12);
    assert!(!ps2.cpu().in_delay_slot());
    let before = Snapshot::take(&ps2);
    assert_eq!(ps2.run_instructions(0), Ok(0));
    before.assert_unchanged(&ps2);
}

#[test]
fn failed_loads_leave_an_unloaded_machine_unloaded_for_every_budget() {
    let mut ps2 = Ps2::default();
    ps2.bus_mut().write_u32(ARGS, 0xdead_beef).unwrap();
    ps2.bus_mut()
        .write_u32(SCRATCHPAD_BASE, 0x1234_5678)
        .unwrap();
    let before = Snapshot::take(&ps2);
    assert!(matches!(
        ps2.load_elf_hle(b"not an ELF", &[]),
        Err(HleLoadError::Elf(_))
    ));
    assert!(matches!(
        ps2.load_elf_hle(&elf(&[0]), &[""; 16]),
        Err(HleLoadError::Kernel(KernelError::InvalidLaunch { .. }))
    ));
    before.assert_unchanged(&ps2);
    assert_eq!(ps2.step(), Err(RunError::NotLoaded));
    for budget in [
        0,
        1,
        MAX_INSTRUCTION_BUDGET,
        MAX_INSTRUCTION_BUDGET + 1,
        u32::MAX,
    ] {
        assert_eq!(ps2.run_instructions(budget), Err(RunError::NotLoaded));
        before.assert_unchanged(&ps2);
    }
}

#[test]
fn empty_and_maximum_sargs_initialize_all_324_bytes_in_each_guest_alias() {
    // Fifteen arguments and exactly 256 encoded bytes, counting every NUL.
    let mut maximum = vec![String::new(); 14];
    maximum.push("x".repeat(241));
    let utf8 = format!("{}x", "é".repeat(127)); // 255 bytes, not 128 characters.
    let cases = [Vec::<String>::new(), maximum, vec![utf8]];
    for alias in [0, 0x8000_0000, 0xa000_0000] {
        for strings in &cases {
            let arguments: Vec<&str> = strings.iter().map(String::as_str).collect();
            let args = alias | ARGS;
            let config = ThreadArgs {
                args,
                stack: 0x8000_0000 | STACK_BASE,
                size: 32,
                ..ThreadArgs::default()
            };
            let mut code = Vec::new();
            config.emit(&mut code);
            code.push(i(0x23, 7, 9, 0)); // lw t1, argc(a3)
            code.push(i(0x23, 7, 11, (4 + arguments.len() * 4) as i16)); // Null argv slot.
            if !arguments.is_empty() {
                code.push(i(0x23, 7, 10, 4)); // lw t2, argv[0](a3)
                code.push(i(0x24, 10, 12, 0)); // lbu t4, 0(t2): dereference guest alias.
            }
            let mut ps2 = loaded(&code, &arguments);
            ps2.bus_mut()
                .write_bytes(args - 16, &[0xcc; SARGS_SIZE + 32])
                .unwrap();
            ps2.run_instructions(code.len() as u32).unwrap();
            assert_sargs(&ps2, args, &arguments);
            assert_eq!(ps2.bus().read_bytes(args - 16, 16).unwrap(), &[0xcc; 16]);
            assert_eq!(
                ps2.bus().read_bytes(args + SARGS_SIZE as u32, 16).unwrap(),
                &[0xcc; 16]
            );
            assert_eq!(ps2.cpu().register(9), Some(arguments.len() as u128));
            assert_eq!(ps2.cpu().register(11), Some(0));
            if let Some(first) = arguments.first() {
                assert_eq!(ps2.cpu().register(10).unwrap() as u32, args + 68);
                assert_eq!(
                    ps2.cpu().register(12),
                    Some(u128::from(first.as_bytes().first().copied().unwrap_or(0)))
                );
            }
            let thread = ps2.kernel().unwrap().main_thread().unwrap();
            assert_eq!(thread.stack_base, 0x8000_0000 | STACK_BASE);
            assert_eq!(thread.stack_physical_base, STACK_BASE);
            assert_eq!(thread.initial_sp, 0x8000_0000 | (STACK_BASE + 16));
            assert_eq!(thread.argc, arguments.len() as u32);
            assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
        }
    }
}

#[test]
fn every_service_uses_low_abi_words_and_preserves_unrelated_register_bits() {
    for (selector, initialize_thread, initialize_heap, result) in [
        (0x3c, false, false, Some(u64::from(AUTO_SP))),
        (0x3d, true, false, None),
        (0x3e, true, true, Some(u64::from(AUTO_STACK))),
        (0x2f, true, false, Some(1)),
        (0x7f, false, false, Some(RAM_SIZE as u64)),
        (0x64, false, false, None),
    ] {
        let mut code = Vec::new();
        if initialize_thread {
            ThreadArgs::default().emit(&mut code);
        }
        if initialize_heap {
            setup_heap(&mut code, HEAP_BASE, u32::MAX);
        }
        let mut words = [0x1234_5678; 32];
        words[3] = selector;
        words[4] = if selector == 0x3d { HEAP_BASE } else { GP };
        words[5] = u32::MAX;
        words[6] = STACK_SIZE;
        words[7] = 0xa000_0000 | ARGS;
        words[8] = ROOT;
        let patterns = seed_registers(&mut code, words);
        let prefix = code.len();
        code.extend([syscall(0xabcde), i(0x09, 0, 9, 99)]);
        let bytes = image(ENTRY, &[Load::code(ENTRY, &code), patterns]);
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&bytes, &["copied", "🦀"]).unwrap();
        ps2.run_instructions(prefix as u32).unwrap();
        let before = Snapshot::take(&ps2);
        let count = ps2.kernel().unwrap().handled_syscalls();
        ps2.step().unwrap();
        assert_completed(&ps2, &before.cpu, result);
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), count + 1);
        if selector == 0x3c {
            before.assert_only_sargs_written(&ps2, words[7]);
            assert_sargs(&ps2, words[7], &["copied", "🦀"]);
            assert_eq!(ps2.kernel().unwrap().main_thread().unwrap().gp, GP);
        } else {
            before.assert_bus_unchanged(&ps2);
        }
        // Neither bits 32..127 of v1 nor a nonzero SYSCALL immediate participate.
        assert_eq!(ps2.cpu().register(3), before.cpu.register(3));
        assert_eq!(ps2.cpu().register(9), before.cpu.register(9));
    }
}

#[test]
fn unsupported_and_negative_selectors_are_not_masked_or_made_absolute() {
    for selector in [
        0i32,
        1,
        0x3b,
        0x7e,
        0x80,
        0x17f,
        0x1000_007f,
        -1,
        -0x2f,
        -0x3c,
        -0x3d,
        -0x3e,
        -0x64,
        -0x7f,
        i32::MIN,
    ] {
        let mut code = Vec::new();
        ThreadArgs::default().emit(&mut code);
        setup_heap(&mut code, HEAP_BASE, u32::MAX);
        let mut words = [0xdead_beef; 32];
        words[3] = selector as u32;
        let patterns = seed_registers(&mut code, words);
        let prefix = code.len();
        code.push(syscall(0x7f)); // Even a supported immediate must not dispatch.
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(
            &image(ENTRY, &[Load::code(ENTRY, &code), patterns]),
            &["keep"],
        )
        .unwrap();
        ps2.run_instructions(prefix as u32).unwrap();
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 2);
        assert_eq!(
            assert_kernel_fault(&mut ps2, &format!("selector {selector}")),
            KernelError::UnsupportedSyscall { selector }
        );
    }
}

#[test]
fn flush_cache_modes_are_v0_preserving_coherent_memory_no_ops() {
    for mode in [0, 1, 2, 3, 4, 0x8000_0000, u32::MAX] {
        let mut code = Vec::new();
        let mut words = [0x1234_5678; 32];
        words[3] = 0x64;
        words[4] = mode;
        let patterns = seed_registers(&mut code, words);
        code.push(syscall(0));
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&image(ENTRY, &[Load::code(ENTRY, &code), patterns]), &[])
            .unwrap();
        ps2.bus_mut().write_bytes(0x4000, &[0x5a; 256]).unwrap();
        ps2.bus_mut()
            .write_bytes(SCRATCHPAD_BASE, &[0xa5; 256])
            .unwrap();
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        let before = Snapshot::take(&ps2);
        ps2.step().unwrap();
        assert_completed(&ps2, &before.cpu, None);
        before.assert_bus_unchanged(&ps2);
        assert!(ps2.kernel().unwrap().main_thread().is_none());
        assert!(ps2.kernel().unwrap().heap().is_none());
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
    }
}

#[test]
fn non_syscall_cpu_faults_are_never_intercepted_by_startup_hle() {
    for (instruction, kind) in [
        ((0x7f << 6) | BREAK, FaultKind::Breakpoint { code: 0x7f }),
        (0x4008_6000, FaultKind::UnsupportedInstruction), // mfc0 t0, Status
        (
            i(0x2b, 4, 2, 0),
            FaultKind::Memory(BusError::Unmapped {
                address: 0x1200_0000,
                size: 4,
            }),
        ),
        (i(0x08, 5, 5, 1), FaultKind::Overflow), // addi a1, a1, 1
    ] {
        let mut code = Vec::new();
        li(&mut code, 3, 0x7f);
        li(&mut code, 4, 0x1200_0000);
        li(&mut code, 5, 0x7fff_ffff);
        code.push(instruction);
        let mut ps2 = loaded(&code, &[]);
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        let before = Snapshot::take(&ps2);
        let expected = RunError::Cpu(CpuFault {
            pc: ENTRY + (code.len() as u32 - 1) * 4,
            instruction: Some(instruction),
            in_delay_slot: false,
            kind,
        });
        assert_eq!(ps2.step(), Err(expected));
        assert_eq!(ps2.run_instructions(2), Err(expected));
        before.assert_unchanged(&ps2);
    }

    let mut code = Vec::new();
    li(&mut code, 3, 0x7f);
    li(&mut code, 8, 0x0200_0000);
    code.extend([0x0100_0008, 0]); // jr t0; nop -> invalid instruction fetch.
    let mut ps2 = loaded(&code, &[]);
    ps2.run_instructions(code.len() as u32).unwrap();
    let before = Snapshot::take(&ps2);
    assert_eq!(
        ps2.step(),
        Err(RunError::Cpu(CpuFault {
            pc: 0x0200_0000,
            instruction: None,
            in_delay_slot: false,
            kind: FaultKind::Memory(BusError::Unmapped {
                address: 0x0200_0000,
                size: 4
            }),
        }))
    );
    before.assert_unchanged(&ps2);
}

#[test]
fn taken_and_untaken_delay_slot_syscalls_fault_without_losing_the_pending_branch() {
    for taken in [false, true] {
        for selector in [0x7fi32, -0x7f] {
            let mut code = Vec::new();
            call(&mut code, 0x7f); // Earlier successful service must survive.
            li(&mut code, 3, selector as u32);
            let branch = code.len();
            code.push(i(if taken { 0x04 } else { 0x05 }, 0, 0, 2));
            code.extend([
                syscall(0x54321),
                i(0x09, 0, 16, 1), // Executed only on the untaken path.
                i(0x09, 0, 17, 2),
                BREAK,
            ]);
            let mut ps2 = loaded(&code, &[]);
            ps2.run_instructions(branch as u32 + 1).unwrap();
            assert!(ps2.cpu().in_delay_slot());
            assert!(matches!(
                assert_kernel_fault(&mut ps2, "delay slot"),
                KernelError::InvalidContext { .. }
            ));
            assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
            let retired = ps2.cpu().instructions_retired();
            let slot = ps2.cpu().pc();
            ps2.bus_mut().write_u32(slot, 0).unwrap(); // Debugger repairs just the slot.
            ps2.step().unwrap();
            assert!(!ps2.cpu().in_delay_slot());
            assert_eq!(ps2.cpu().instructions_retired(), retired + 1);
            assert_eq!(
                ps2.cpu().pc(),
                ENTRY + (branch as u32 + if taken { 3 } else { 2 }) * 4
            );
            ps2.run_instructions(if taken { 1 } else { 2 }).unwrap();
            assert_eq!(ps2.cpu().register(16), Some(u128::from(!taken)));
            assert_eq!(ps2.cpu().register(17), Some(2));
            assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
        }
    }
}

#[test]
fn invalid_thread_sizes_and_spans_never_write_sargs_or_retire() {
    let valid = ThreadArgs {
        stack: STACK_BASE,
        ..ThreadArgs::default()
    };
    let cases = [
        ("zero size", ThreadArgs { size: 0, ..valid }),
        ("small size", ThreadArgs { size: 16, ..valid }),
        ("unaligned size", ThreadArgs { size: 33, ..valid }),
        (
            "negative size",
            ThreadArgs {
                size: u32::MAX,
                ..valid
            },
        ),
        (
            "minimum signed size",
            ThreadArgs {
                size: 0x8000_0000,
                ..valid
            },
        ),
        (
            "oversized automatic stack",
            ThreadArgs {
                stack: u32::MAX,
                size: RAM_SIZE as u32 + 16,
                ..valid
            },
        ),
        (
            "unaligned stack",
            ThreadArgs {
                stack: STACK_BASE + 1,
                ..valid
            },
        ),
        (
            "reserved stack",
            ThreadArgs {
                stack: 0x800f_fff0,
                ..valid
            },
        ),
        (
            "scratchpad stack",
            ThreadArgs {
                stack: SCRATCHPAD_BASE,
                ..valid
            },
        ),
        (
            "unsupported stack alias",
            ThreadArgs {
                stack: 0x9000_0000 | STACK_BASE,
                ..valid
            },
        ),
        (
            "stack crosses RAM end",
            ThreadArgs {
                stack: 0xa1ff_fff0,
                size: 32,
                ..valid
            },
        ),
        ("null sargs", ThreadArgs { args: 0, ..valid }),
        (
            "unaligned sargs",
            ThreadArgs {
                args: ARGS + 1,
                ..valid
            },
        ),
        (
            "reserved sargs",
            ThreadArgs {
                args: 0xa00f_fffc,
                ..valid
            },
        ),
        (
            "scratchpad sargs",
            ThreadArgs {
                args: SCRATCHPAD_BASE,
                ..valid
            },
        ),
        (
            "sargs crosses RAM end",
            ThreadArgs {
                args: 0x81ff_ff00,
                ..valid
            },
        ),
        (
            "unmapped sargs",
            ThreadArgs {
                args: 0x0200_0000,
                ..valid
            },
        ),
        ("null root", ThreadArgs { root: 0, ..valid }),
        (
            "unaligned root",
            ThreadArgs {
                root: ROOT + 1,
                ..valid
            },
        ),
        (
            "reserved root",
            ThreadArgs {
                root: 0x800f_fffc,
                ..valid
            },
        ),
        (
            "scratchpad root",
            ThreadArgs {
                root: SCRATCHPAD_BASE,
                ..valid
            },
        ),
        (
            "unmapped root",
            ThreadArgs {
                root: 0xa200_0000,
                ..valid
            },
        ),
    ];
    for (name, config) in cases {
        let mut code = Vec::new();
        config.emit(&mut code);
        let mut ps2 = loaded(&code, &["must not be written"]);
        ps2.bus_mut()
            .write_bytes(ARGS - 16, &[0xcc; SARGS_SIZE + 32])
            .unwrap();
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        assert!(
            matches!(
                assert_kernel_fault(&mut ps2, name),
                KernelError::InvalidArgument { selector: 0x3c, .. }
            ),
            "{name}"
        );
        assert!(ps2.kernel().unwrap().main_thread().is_none());
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 0);
    }
}

#[test]
fn sargs_overlap_checks_the_whole_physical_stack_but_allows_exact_adjacency() {
    for (physical_args, accepted) in [
        (STACK_BASE - SARGS_SIZE as u32, true),
        (STACK_BASE + STACK_SIZE, true),
        (STACK_BASE - SARGS_SIZE as u32 + 4, false),
        (STACK_BASE, false),
        (STACK_BASE + STACK_SIZE - 16, false), // The reserved call frame counts too.
        (STACK_BASE + STACK_SIZE - 4, false),
    ] {
        let config = ThreadArgs {
            stack: 0x8000_0000 | STACK_BASE,
            args: 0xa000_0000 | physical_args,
            ..ThreadArgs::default()
        };
        let mut code = Vec::new();
        config.emit(&mut code);
        let mut ps2 = loaded(&code, &["adjacent"]);
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        if accepted {
            let before = Snapshot::take(&ps2);
            ps2.step().unwrap();
            before.assert_only_sargs_written(&ps2, config.args);
            assert_sargs(&ps2, config.args, &["adjacent"]);
        } else {
            assert!(matches!(
                assert_kernel_fault(&mut ps2, "physical stack overlap"),
                KernelError::InvalidArgument { selector: 0x3c, .. }
            ));
        }
    }
}

#[test]
fn invalid_heap_spans_preserve_the_initialized_thread_and_all_memory() {
    for (base, size) in [
        (0, 16),
        (0x800f_fff0, 16),
        (HEAP_BASE + 1, 16),
        (SCRATCHPAD_BASE, 16),
        (0x9000_0000 | HEAP_BASE, 16),
        (HEAP_BASE, 0),
        (HEAP_BASE, (-2i32) as u32),
        (HEAP_BASE, 0x8000_0000),
        (HEAP_BASE, STACK_BASE - HEAP_BASE + 1),
        (0xa1ff_fff0, 32),
        (STACK_BASE, u32::MAX),
        (STACK_BASE + 16, u32::MAX),
    ] {
        let mut code = Vec::new();
        ThreadArgs {
            stack: STACK_BASE,
            ..ThreadArgs::default()
        }
        .emit(&mut code);
        setup_heap(&mut code, base, size);
        let mut ps2 = loaded(&code, &["preserved"]);
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        assert!(matches!(
            assert_kernel_fault(&mut ps2, &format!("heap {base:#x}, size {size:#x}")),
            KernelError::InvalidArgument { selector: 0x3d, .. }
        ));
        assert!(ps2.kernel().unwrap().main_thread().is_some());
        assert!(ps2.kernel().unwrap().heap().is_none());
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
    }
}

#[test]
fn automatic_heap_bounds_use_stack_allocation_and_heap_alias_while_positive_sizes_are_exact() {
    for stack_alias in [0, 0x8000_0000, 0xa000_0000] {
        for heap_alias in [0, 0x8000_0000, 0xa000_0000] {
            for size in [1, 17, u32::MAX] {
                let mut code = Vec::new();
                ThreadArgs {
                    stack: stack_alias | STACK_BASE,
                    size: 32,
                    ..ThreadArgs::default()
                }
                .emit(&mut code);
                setup_heap(&mut code, heap_alias | HEAP_BASE, size);
                call(&mut code, 0x3e);
                let mut ps2 = loaded(&code, &[]);
                ps2.run_instructions(code.len() as u32).unwrap();
                let end = heap_alias
                    | if size == u32::MAX {
                        STACK_BASE
                    } else {
                        HEAP_BASE + size
                    };
                assert_eq!(
                    ps2.kernel().unwrap().heap(),
                    Some(&Heap {
                        base: heap_alias | HEAP_BASE,
                        end
                    })
                );
                assert_eq!(ps2.cpu().register(2), Some(u128::from(end)));
                assert_eq!(
                    ps2.kernel().unwrap().main_thread().unwrap().initial_sp,
                    stack_alias | (STACK_BASE + 16)
                );
                assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 3);
            }
        }
    }
}

#[test]
fn thread_and_heap_queries_require_state_and_initialization_cannot_repeat() {
    for (selector, thread, heap) in [
        (0x2f, false, false),
        (0x3d, false, false),
        (0x3e, false, false),
        (0x3e, true, false),
        (0x3c, true, false),
        (0x3d, true, true),
    ] {
        let mut code = Vec::new();
        if thread {
            ThreadArgs::default().emit(&mut code);
        }
        if heap {
            setup_heap(&mut code, HEAP_BASE, u32::MAX);
        }
        if selector == 0x3c {
            // Even a different otherwise-valid argument buffer cannot reinitialize.
            ThreadArgs {
                args: ARGS + 0x1000,
                ..ThreadArgs::default()
            }
            .emit(&mut code);
        } else {
            call(&mut code, selector);
        }
        let mut ps2 = loaded(&code, &["original"]);
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        assert!(matches!(
            assert_kernel_fault(&mut ps2, "initialization order/repetition"),
            KernelError::InvalidContext { .. }
        ));
        assert_eq!(
            ps2.kernel().unwrap().handled_syscalls(),
            u64::from(thread) + u64::from(heap)
        );
    }
}

#[test]
fn all_pt_load_memsz_spans_including_high_aliased_bss_protect_the_stack_floor() {
    for (stack, size, accepted) in [
        (IMAGE_END & !15, 32, false),
        (0x8000_0000 | (IMAGE_END & !15), 32, false),
        (0xa000_0000 | (IMAGE_END & !15), 32, false),
        (0x8000_0000 | IMAGE_END.next_multiple_of(16), 32, true),
        (u32::MAX, RAM_SIZE as u32 - (IMAGE_END & !15), false),
        (
            u32::MAX,
            RAM_SIZE as u32 - IMAGE_END.next_multiple_of(16),
            true,
        ),
    ] {
        let config = ThreadArgs {
            stack,
            size,
            args: 0xa000_0000 | (HIGH_BSS + 0x100),
            root: 0x8000_0000 | HIGH_BSS,
            ..ThreadArgs::default()
        };
        let mut code = Vec::new();
        config.emit(&mut code);
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&high_image(&code), &["BSS is a valid sargs destination"])
            .unwrap();
        assert_eq!(ps2.cpu(), &Cpu::new(ENTRY));
        assert!(ps2
            .bus()
            .read_bytes(HIGH_BSS, 0x1003)
            .unwrap()
            .iter()
            .all(|&b| b == 0));
        assert_eq!(ps2.bus().read_bytes(0x0080_0000, 5).unwrap(), b"LOAD!");
        assert!(ps2
            .bus()
            .read_bytes(0x0080_0005, 0x1003 - 5)
            .unwrap()
            .iter()
            .all(|&b| b == 0));
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        if accepted {
            ps2.step().unwrap();
            let thread = ps2.kernel().unwrap().main_thread().unwrap();
            assert_eq!(thread.stack_physical_base, IMAGE_END.next_multiple_of(16));
            assert_eq!(thread.stack_size, size);
            assert_sargs(&ps2, config.args, &["BSS is a valid sargs destination"]);
        } else {
            assert!(matches!(
                assert_kernel_fault(&mut ps2, "PT_LOAD stack floor"),
                KernelError::InvalidArgument { selector: 0x3c, .. }
            ));
        }
    }
}

#[test]
fn the_heap_floor_uses_high_segment_memory_end_not_entry_filesz_or_paddr() {
    for (base, accepted) in [
        (0x0080_1010, false), // Beyond the file-backed high segment, below later BSS.
        (0x8000_0000 | (IMAGE_END & !15), false),
        (0xa000_0000 | IMAGE_END.next_multiple_of(16), true),
    ] {
        let mut code = Vec::new();
        ThreadArgs::default().emit(&mut code);
        setup_heap(&mut code, base, 1);
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&high_image(&code), &[]).unwrap();
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        if accepted {
            ps2.step().unwrap();
            assert_eq!(
                ps2.kernel().unwrap().heap(),
                Some(&Heap {
                    base,
                    end: base + 1
                })
            );
        } else {
            assert!(matches!(
                assert_kernel_fault(&mut ps2, "PT_LOAD heap floor"),
                KernelError::InvalidArgument { selector: 0x3d, .. }
            ));
        }
    }
}

#[test]
fn the_first_mebibyte_stays_reserved_even_when_the_elf_is_entirely_below_it() {
    let entry = 0x4000;
    let valid = ThreadArgs {
        stack: STACK_BASE,
        root: 0x0010_0800,
        ..ThreadArgs::default()
    };
    for (config, heap_base, accepted) in [
        (
            ThreadArgs {
                stack: 0x000f_ffe0,
                size: 32,
                ..valid
            },
            None,
            false,
        ),
        (
            ThreadArgs {
                stack: 0x0010_0000,
                size: 32,
                ..valid
            },
            None,
            true,
        ),
        (
            ThreadArgs {
                args: 0xa00f_fffc,
                ..valid
            },
            None,
            false,
        ),
        (
            ThreadArgs {
                args: 0xa010_0000,
                ..valid
            },
            None,
            true,
        ),
        (
            ThreadArgs {
                root: 0x800f_fffc,
                ..valid
            },
            None,
            false,
        ),
        (
            ThreadArgs {
                root: 0x8010_0000,
                ..valid
            },
            None,
            true,
        ),
        (valid, Some(0x800f_fff0), false),
        (valid, Some(0x8010_0000), true),
    ] {
        let mut code = Vec::new();
        config.emit(&mut code);
        if let Some(base) = heap_base {
            setup_heap(&mut code, base, 1);
        }
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&image(entry, &[Load::code(entry, &code)]), &[])
            .unwrap();
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        if accepted {
            ps2.step().unwrap();
        } else {
            let selector = if heap_base.is_some() { 0x3d } else { 0x3c };
            assert!(
                matches!(assert_kernel_fault(&mut ps2, "reserved low RAM"), KernelError::InvalidArgument { selector: actual, .. } if actual == selector)
            );
        }
    }
}

#[test]
fn failed_bare_and_hle_reloads_preserve_mode_cpu_kernel_all_memory_and_pending_graphics() {
    let good = elf(&[i(0x09, 0, 8, 42), BREAK]);
    let bad = late_invalid_image();
    let too_long = "x".repeat(256);
    let too_many_utf8_bytes = "é".repeat(128);
    for hle in [false, true] {
        let mut ps2 = rich_machine(hle);
        let before = Snapshot::take(&ps2);
        assert!(matches!(
            ps2.load_elf(&bad),
            Err(ElfError::SegmentFileOutOfBounds { index: 1, .. })
        ));
        before.assert_unchanged(&ps2);
        assert!(matches!(
            ps2.load_elf_hle(&bad, &["new"]),
            Err(HleLoadError::Elf(ElfError::SegmentFileOutOfBounds {
                index: 1,
                ..
            }))
        ));
        before.assert_unchanged(&ps2);
        // An invalid ELF is still checked when launch arguments are also invalid.
        assert!(matches!(
            ps2.load_elf_hle(&bad, &[""; 16]),
            Err(HleLoadError::Elf(_))
        ));
        before.assert_unchanged(&ps2);
        for arguments in [
            vec![""; 16],
            vec![too_long.as_str()],
            vec![too_many_utf8_bytes.as_str()],
            vec!["before\0after"],
        ] {
            assert!(matches!(
                ps2.load_elf_hle(&good, &arguments),
                Err(HleLoadError::Kernel(KernelError::InvalidLaunch { .. }))
            ));
            before.assert_unchanged(&ps2);
        }
        // Public snapshots cannot see private GS registers/pending vertices.
        // Completing the partial sprite proves those survived too.
        finish_overlay(&mut ps2);
        let retired = ps2.cpu().instructions_retired();
        assert!(ps2.cpu().in_delay_slot());
        ps2.step().unwrap();
        assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
        assert!(!ps2.cpu().in_delay_slot());
        assert_eq!(ps2.cpu().instructions_retired(), retired + 1);
        assert_eq!(ps2.kernel(), before.kernel.as_ref());
    }
}

#[test]
fn successful_reloads_replace_or_disable_hle_and_reset_cpu_all_ram_scratchpad_gs_and_gif() {
    let mut code = Vec::new();
    ThreadArgs::default().emit(&mut code);
    code.push(BREAK);
    let loads = [
        Load::code(ENTRY, &code),
        Load::data(0xa040_0000, b"new segment", 0x103),
        Load::data(0x8050_0000, &[], 0x207),
    ];
    let bytes = image(ENTRY, &loads);
    let mut expected_ram = vec![0; RAM_SIZE];
    for load in &loads {
        let start = (load.address & 0x1fff_ffff) as usize;
        expected_ram[start..start + load.data.len()].copy_from_slice(&load.data);
    }
    for old_hle in [false, true] {
        for new_hle in [false, true] {
            let mut ps2 = rich_machine(old_hle);
            if new_hle {
                let mut argument = String::from("replacement");
                ps2.load_elf_hle(&bytes, &[&argument, "新"]).unwrap();
                argument.clear(); // Launch strings must be owned/copied at load time.
            } else {
                ps2.load_elf(&bytes).unwrap();
            }
            assert!(ps2.is_loaded());
            assert_eq!(ps2.cpu(), &Cpu::new(ENTRY));
            assert!(
                ps2.bus().read_bytes(0, RAM_SIZE).unwrap() == expected_ram,
                "reload did not reconstruct all RAM"
            );
            assert!(ps2
                .bus()
                .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                .unwrap()
                .iter()
                .all(|&b| b == 0));
            assert!(ps2.bus().gs().vram().iter().all(|&b| b == 0));
            assert_eq!(ps2.bus().gif(), &GifPath3::default());
            assert_eq!(ps2.kernel().is_some(), new_hle);
            if let Some(kernel) = ps2.kernel() {
                assert_eq!(kernel.main_thread(), None);
                assert_eq!(kernel.heap(), None);
                assert_eq!(kernel.handled_syscalls(), 0);
            }
            // Reset must discard configured GS registers and the pending vertex,
            // not just clear VRAM and the GIF parser.
            ps2.bus_mut().write_u128(GIF_FIFO, tag(1, None)).unwrap();
            assert!(matches!(
                ps2.bus_mut().write_u128(GIF_FIFO, ad(5, 0)),
                Err(BusError::Graphics(GraphicsError::InvalidState { .. }))
            ));
            ps2.bus_mut().write_u32(GIF_CTRL, 1).unwrap();
            if new_hle {
                ps2.run_instructions(code.len() as u32 - 1).unwrap();
                assert_sargs(&ps2, ARGS, &["replacement", "新"]);
                assert_eq!(ps2.kernel().unwrap().main_thread().unwrap().argc, 2);
                assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
            } else {
                ps2.run_instructions(code.len() as u32 - 2).unwrap();
                let before = Snapshot::take(&ps2);
                assert!(matches!(
                    ps2.step(),
                    Err(RunError::Cpu(CpuFault {
                        kind: FaultKind::Syscall { code: 0 },
                        ..
                    }))
                ));
                before.assert_unchanged(&ps2);
            }
        }
    }
}

#[test]
fn create_sema_returns_ids_one_and_two_and_copies_stack_parameters_by_value() {
    let (mut code, [first, second]) = semaphore_program();
    code.push(BREAK);
    let retired = code.len() as u32 - 1;
    let mut ps2 = loaded(&code, &["semaphores"]);
    ps2.run_instructions(first as u32).unwrap();
    assert_eq!(ps2.cpu().register(29), Some(u128::from(SEMA_SOURCE)));
    assert!(ps2.kernel().unwrap().semaphores().is_empty());
    let before = Snapshot::take(&ps2);
    assert_eq!(ps2.run_instructions(1), Ok(1));
    assert_completed(&ps2, &before.cpu, Some(1));
    before.assert_bus_unchanged(&ps2);
    assert_eq!(
        ps2.kernel().unwrap().semaphores(),
        &expected_semaphores()[..1]
    );
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 3);

    ps2.run_instructions((second - first - 1) as u32).unwrap();
    assert_eq!(
        ps2.cpu().register(4).unwrap() as u32,
        0xa000_0000 | SEMA_SOURCE
    );
    assert_eq!(
        ps2.kernel().unwrap().semaphores(),
        &expected_semaphores()[..1]
    );
    let before = Snapshot::take(&ps2);
    ps2.step().unwrap();
    assert_completed(&ps2, &before.cpu, Some(2));
    before.assert_bus_unchanged(&ps2);
    assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());

    ps2.run_instructions((code.len() - second - 2) as u32)
        .unwrap();
    assert_eq!(ps2.bus().read_bytes(SEMA_SOURCE, 24).unwrap(), &[0xff; 24]);
    assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
    assert_eq!(ps2.cpu().register(16), Some(1));
    assert_eq!(ps2.cpu().register(17), Some(2));
    assert_eq!(ps2.cpu().instructions_retired(), u64::from(retired));
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 4);

    let mut batched = loaded(&code, &["semaphores"]);
    assert_eq!(batched.run_instructions(retired), Ok(retired));
    Snapshot::take(&ps2).assert_unchanged(&batched);
}

#[test]
fn create_sema_requires_a_thread_and_invalid_parameters_preserve_records_and_hooks() {
    for (name, thread, address, words) in [
        ("main thread required", false, SEMA_SOURCE, SEMA_FIRST),
        ("null parameters", true, 0, SEMA_FIRST),
        ("reserved parameters", true, 0x800f_fffc, SEMA_FIRST),
        ("unaligned parameters", true, SEMA_SOURCE + 2, SEMA_FIRST),
        ("short RAM tail", true, RAM_SIZE as u32 - 20, SEMA_FIRST),
        ("scratchpad parameters", true, SCRATCHPAD_BASE, SEMA_FIRST),
        ("unsupported alias", true, 0x9000_0000 | ARGS, SEMA_FIRST),
        ("unmapped parameters", true, 0xa200_0000, SEMA_FIRST),
        ("wrapping parameters", true, 0xffff_fff8, SEMA_FIRST),
        ("zero max", true, SEMA_SOURCE, [0, 0, 0, 0, 0, 0]),
        ("negative max", true, SEMA_SOURCE, [0, u32::MAX, 0, 0, 0, 0]),
        (
            "signed max boundary",
            true,
            SEMA_SOURCE,
            [0, 0x8000_0000, 0, 0, 0, 0],
        ),
        (
            "negative init",
            true,
            SEMA_SOURCE,
            [0, 7, u32::MAX, 0, 0, 0],
        ),
        ("init exceeds max", true, SEMA_SOURCE, [0, 7, 8, 0, 0, 0]),
        ("unsupported attr", true, SEMA_SOURCE, [0, 7, 3, 0, 1, 0]),
        (
            "high attr bits",
            true,
            SEMA_SOURCE,
            [0, 7, 3, 0, 0x8000_0000, 0],
        ),
    ] {
        let mut code = Vec::new();
        if thread {
            ThreadArgs::default().emit(&mut code);
            li(&mut code, 4, SEMA_SOURCE);
            sema_parameters(&mut code, SEMA_FIRST);
            call(&mut code, 0x40);
        }
        set_syscall(&mut code, 0x7f, HOOK_FIRST);
        li(&mut code, 4, SEMA_SOURCE);
        sema_parameters(&mut code, words);
        li(&mut code, 4, address);
        call(&mut code, 0x40);
        let mut ps2 = loaded(&code, &[]);
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        let error = assert_kernel_fault(&mut ps2, name);
        if thread {
            assert!(
                matches!(error, KernelError::InvalidArgument { selector: 0x40, .. }),
                "{name}: {error:?}"
            );
            assert_eq!(
                ps2.kernel().unwrap().semaphores(),
                &expected_semaphores()[..1]
            );
        } else {
            assert!(
                matches!(error, KernelError::InvalidContext { .. }),
                "{name}: {error:?}"
            );
            assert!(ps2.kernel().unwrap().semaphores().is_empty());
        }
        assert_eq!(
            ps2.kernel().unwrap().syscall_handler(0x7f),
            Some(HOOK_FIRST)
        );
    }
}

#[test]
fn create_sema_capacity_is_a_retired_sign_extended_minus_one_not_an_extra_record() {
    let mut code = Vec::new();
    ThreadArgs::default().emit(&mut code);
    code.extend([addu(29, 2, 0), i(0x09, 29, 29, -32), addu(4, 29, 0)]);
    sema_parameters(&mut code, [u32::MAX, 1, 0, u32::MAX, 0, 0x1020_3040]);
    li(&mut code, 8, 256);
    li(&mut code, 3, 0x40);
    let loop_index = code.len();
    code.extend([syscall(0), i(0x09, 8, 8, -1), i(0x05, 8, 0, -3), 0]);
    let mut words = [0x1234_5678; 32];
    words[3] = 0x40;
    words[4] = SEMA_SOURCE;
    let patterns = seed_registers(&mut code, words);
    let capacity_index = code.len();
    code.push(syscall(0x7f));
    li(&mut code, 9, 1);
    code.push(i(0x2b, 4, 9, 16)); // Invalid attr must still fault at capacity.
    call(&mut code, 0x40);
    let invalid_index = code.len() - 1;
    let mut ps2 = Ps2::default();
    ps2.load_elf_hle(&image(ENTRY, &[Load::code(ENTRY, &code), patterns]), &[])
        .unwrap();
    let loop_budget = loop_index as u32 + 4 * 256;
    assert_eq!(ps2.run_instructions(loop_budget), Ok(loop_budget));
    assert_eq!(ps2.cpu().register(2), Some(256));
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 257);
    assert_eq!(ps2.kernel().unwrap().semaphores().len(), 256);
    for (index, semaphore) in ps2.kernel().unwrap().semaphores().iter().enumerate() {
        assert_eq!(
            *semaphore,
            Semaphore {
                id: index as u32 + 1,
                count: 0,
                max_count: 1,
                init_count: 0,
                attr: 0,
                option: 0x1020_3040,
            }
        );
    }
    ps2.run_instructions((capacity_index - loop_index - 4) as u32)
        .unwrap();
    let before = Snapshot::take(&ps2);
    assert_eq!(ps2.run_instructions(1), Ok(1));
    assert_completed(&ps2, &before.cpu, Some(u64::MAX));
    before.assert_bus_unchanged(&ps2);
    assert_eq!(
        ps2.kernel().unwrap().semaphores(),
        before.kernel.as_ref().unwrap().semaphores()
    );
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 258);
    ps2.run_instructions((invalid_index - capacity_index - 1) as u32)
        .unwrap();
    assert!(matches!(
        assert_kernel_fault(&mut ps2, "invalid CreateSema at capacity"),
        KernelError::InvalidArgument { selector: 0x40, .. }
    ));
    assert_eq!(ps2.kernel().unwrap().semaphores().len(), 256);
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 258);
}

#[test]
fn set_syscall_registers_and_replaces_aliases_without_a_thread_or_register_clobbers() {
    for (index, first_address, replacement) in [
        (0, HANDLER, HOOK_REPLACEMENT),
        (0x7f, HOOK_FIRST, HOOK_REPLACEMENT),
        (255, 0xa1ff_fffc, 0x8010_0000),
    ] {
        let mut code = Vec::new();
        let mut words = [0x1234_5678; 32];
        words[3] = 0x74;
        words[4] = index;
        words[5] = first_address;
        let patterns = seed_registers(&mut code, words);
        let first = code.len();
        code.push(syscall(0x40));
        set_syscall(&mut code, index, replacement);
        let second = code.len() - 1;
        code.push(i(0x09, 0, 16, 99));
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&image(ENTRY, &[Load::code(ENTRY, &code), patterns]), &[])
            .unwrap();
        for slot in 0..256 {
            assert_eq!(ps2.kernel().unwrap().syscall_handler(slot), None);
        }
        ps2.run_instructions(first as u32).unwrap();
        let before = Snapshot::take(&ps2);
        assert_eq!(ps2.run_instructions(1), Ok(1));
        assert_completed(&ps2, &before.cpu, None);
        before.assert_bus_unchanged(&ps2);
        assert_eq!(
            ps2.kernel().unwrap().syscall_handler(index as usize),
            Some(first_address)
        );
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 1);
        ps2.run_instructions((second - first - 1) as u32).unwrap();
        let before = Snapshot::take(&ps2);
        ps2.step().unwrap();
        assert_completed(&ps2, &before.cpu, None);
        before.assert_bus_unchanged(&ps2);
        let kernel = ps2.kernel().unwrap();
        for slot in 0..256 {
            assert_eq!(
                kernel.syscall_handler(slot),
                if slot == index as usize {
                    Some(replacement)
                } else {
                    None
                }
            );
        }
        assert_eq!(kernel.syscall_handler(256), None);
        assert_eq!(kernel.syscall_handler(usize::MAX), None);
        assert!(kernel.main_thread().is_none());
        assert!(kernel.heap().is_none());
        assert!(kernel.semaphores().is_empty());
        assert_eq!(kernel.handled_syscalls(), 2);
    }
}

#[test]
fn invalid_set_syscall_indices_and_handler_spans_preserve_all_records_and_hooks() {
    for (index, address) in [
        (256, HOOK_REPLACEMENT),
        (u32::MAX, HOOK_REPLACEMENT),
        (0x8000_007f, HOOK_REPLACEMENT),
        (0x7f, 0),
        (0x7f, HANDLER + 2),
        (0x7f, 0x800f_fffc),
        (0x7f, SCRATCHPAD_BASE),
        (0x7f, 0x9000_0000 | HANDLER),
        (0x7f, 0xa200_0000),
        (0x7f, 0xa1ff_ffff),
        (0x7f, 0xffff_fffc),
    ] {
        let (mut code, _) = semaphore_program();
        set_syscall(&mut code, 0x7f, HOOK_FIRST);
        set_syscall(&mut code, index, address);
        let mut ps2 = loaded(&code, &["keep records"]);
        ps2.run_instructions(code.len() as u32 - 1).unwrap();
        assert!(matches!(
            assert_kernel_fault(&mut ps2, &format!("SetSyscall {index:#x}, {address:#x}")),
            KernelError::InvalidArgument { selector: 0x74, .. }
        ));
        assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
        assert_eq!(
            ps2.kernel().unwrap().syscall_handler(0x7f),
            Some(HOOK_FIRST)
        );
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 5);
    }
}

#[test]
fn guest_hooks_stop_before_every_builtin_or_unknown_dispatch_without_execution_or_fallback() {
    for selector in [0, 0x2f, 0x3c, 0x3d, 0x3e, 0x40, 0x64, 0x74, 0x7f, 0xff] {
        let (mut code, _) = semaphore_program();
        set_syscall(&mut code, selector, HOOK_FIRST);
        let address = if selector == 0x74 {
            HOOK_FIRST // Once hooked, SetSyscall cannot replace even its own entry.
        } else {
            set_syscall(&mut code, selector, HOOK_REPLACEMENT);
            HOOK_REPLACEMENT
        };
        let mut words = [0xdead_beef; 32];
        words[3] = selector;
        // If the patched SetSyscall incorrectly falls back, it would install 7f.
        words[4] = if selector == 0x74 { 0x7f } else { u32::MAX };
        words[5] = HOOK_REPLACEMENT;
        let patterns = seed_registers(&mut code, words);
        let prefix = code.len();
        code.push(syscall(0x7f));
        let marker = 0xcafe_babeu32.to_le_bytes();
        let bytes = image(
            ENTRY,
            &[
                Load::code(ENTRY, &code),
                patterns,
                guest_handler(),
                Load::data(0x4000, &marker, 4),
            ],
        );
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&bytes, &[]).unwrap();
        ps2.run_instructions(prefix as u32).unwrap();
        assert_eq!(
            assert_kernel_fault(&mut ps2, &format!("hooked selector {selector:#x}")),
            KernelError::GuestSyscallHook {
                selector: selector as i32,
                address
            }
        );
        assert_eq!(
            ps2.kernel().unwrap().syscall_handler(selector as usize),
            Some(address)
        );
        assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
        assert_eq!(ps2.bus().read_u32(0x4000), Ok(0xcafe_babe));
        if selector == 0x74 {
            assert_eq!(ps2.kernel().unwrap().syscall_handler(0x7f), None);
        }
    }
}

#[test]
fn negative_selectors_do_not_hit_positive_hooks_and_other_semaphore_operations_stay_unsupported() {
    for selector in [
        0x41i32,
        0x42,
        0x43,
        0x44,
        0x45,
        0x46,
        0x47,
        -0x40,
        -0x74,
        -0x7f,
        -0xff,
        i32::MIN,
    ] {
        let (mut code, _) = semaphore_program();
        for (index, address) in [
            (0x40, HOOK_FIRST),
            (0x7f, HOOK_REPLACEMENT),
            (0xff, 0xa1ff_fffc),
            (0x74, HOOK_FIRST),
        ] {
            set_syscall(&mut code, index, address);
        }
        let mut words = [0x1234_5678; 32];
        words[3] = selector as u32;
        let patterns = seed_registers(&mut code, words);
        let prefix = code.len();
        code.push(syscall(0x40));
        let mut ps2 = Ps2::default();
        ps2.load_elf_hle(&image(ENTRY, &[Load::code(ENTRY, &code), patterns]), &[])
            .unwrap();
        ps2.run_instructions(prefix as u32).unwrap();
        assert_eq!(
            assert_kernel_fault(&mut ps2, &format!("unimplemented selector {selector}")),
            KernelError::UnsupportedSyscall { selector }
        );
        assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
        assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 8);
    }
}

#[test]
fn new_services_and_registered_hooks_do_not_run_in_branch_delay_slots() {
    for selector in [0x40, 0x74] {
        for hooked in [false, true] {
            let (mut code, _) = semaphore_program();
            if hooked {
                set_syscall(&mut code, selector, HOOK_FIRST);
            }
            if selector == 0x40 {
                li(&mut code, 4, SEMA_SOURCE);
                sema_parameters(&mut code, SEMA_FIRST);
            } else {
                li(&mut code, 4, 0x7f);
                li(&mut code, 5, HOOK_REPLACEMENT);
            }
            li(&mut code, 3, selector);
            code.extend([i(0x04, 0, 0, 2), syscall(0), 0, 0]);
            let mut ps2 = loaded(&code, &[]);
            ps2.run_instructions(code.len() as u32 - 3).unwrap();
            assert!(ps2.cpu().in_delay_slot());
            assert!(matches!(
                assert_kernel_fault(&mut ps2, "new service in a delay slot"),
                KernelError::InvalidContext { .. }
            ));
            assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
            assert_eq!(
                ps2.kernel().unwrap().handled_syscalls(),
                4 + u64::from(hooked)
            );
        }
    }
}

#[test]
fn rejected_reloads_preserve_semaphores_and_hooks_alongside_the_entire_machine() {
    let mut ps2 = machine_with_semaphores_and_hooks();
    assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
    assert_eq!(
        ps2.kernel().unwrap().syscall_handler(0x7f),
        Some(HOOK_REPLACEMENT)
    );
    assert_eq!(
        ps2.kernel().unwrap().syscall_handler(0x74),
        Some(HOOK_FIRST)
    );
    let before = Snapshot::take(&ps2);
    let bad = late_invalid_image();
    assert!(matches!(
        ps2.load_elf(&bad),
        Err(ElfError::SegmentFileOutOfBounds { index: 1, .. })
    ));
    before.assert_unchanged(&ps2);
    assert!(matches!(
        ps2.load_elf_hle(&bad, &["new"]),
        Err(HleLoadError::Elf(ElfError::SegmentFileOutOfBounds {
            index: 1,
            ..
        }))
    ));
    before.assert_unchanged(&ps2);
    assert!(matches!(
        ps2.load_elf_hle(&elf(&[0]), &[""; 16]),
        Err(HleLoadError::Kernel(KernelError::InvalidLaunch { .. }))
    ));
    before.assert_unchanged(&ps2);
    finish_overlay(&mut ps2);
    ps2.step().unwrap();
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    assert_eq!(ps2.kernel(), before.kernel.as_ref());
}

#[test]
fn successful_bare_and_hle_reloads_clear_semaphores_and_hooks_and_restart_ids_at_one() {
    let mut code = Vec::new();
    ThreadArgs::default().emit(&mut code);
    let thread_index = code.len() - 1;
    li(&mut code, 4, SEMA_SOURCE);
    sema_parameters(&mut code, SEMA_FIRST);
    call(&mut code, 0x40);
    code.push(addu(16, 2, 0));
    call(&mut code, 0x7f);
    set_syscall(&mut code, 0x55, HANDLER);
    code.push(BREAK);
    let bytes = elf(&code);
    for hle in [false, true] {
        let mut ps2 = machine_with_semaphores_and_hooks();
        let mut fresh = Ps2::default();
        if hle {
            ps2.load_elf_hle(&bytes, &["new records"]).unwrap();
            fresh.load_elf_hle(&bytes, &["new records"]).unwrap();
        } else {
            ps2.load_elf(&bytes).unwrap();
            fresh.load_elf(&bytes).unwrap();
        }
        Snapshot::take(&fresh).assert_unchanged(&ps2);
        if let Some(kernel) = ps2.kernel() {
            assert!(kernel.semaphores().is_empty());
            for index in 0..256 {
                assert_eq!(kernel.syscall_handler(index), None);
            }
            assert_eq!(kernel.handled_syscalls(), 0);
            ps2.run_instructions(code.len() as u32 - 1).unwrap();
            assert_eq!(
                ps2.kernel().unwrap().semaphores(),
                &expected_semaphores()[..1]
            );
            assert_eq!(ps2.cpu().register(16), Some(1));
            assert_eq!(ps2.cpu().register(2), Some(RAM_SIZE as u128));
            assert_eq!(ps2.kernel().unwrap().syscall_handler(0x55), Some(HANDLER));
            for index in [0x40, 0x74, 0x7f, 0xff] {
                assert_eq!(ps2.kernel().unwrap().syscall_handler(index), None);
            }
            assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 4);
            assert_sargs(&ps2, ARGS, &["new records"]);
        } else {
            ps2.run_instructions(thread_index as u32).unwrap();
            let before = Snapshot::take(&ps2);
            assert!(matches!(
                ps2.step(),
                Err(RunError::Cpu(CpuFault {
                    kind: FaultKind::Syscall { code: 0 },
                    ..
                }))
            ));
            before.assert_unchanged(&ps2);
        }
    }
}

struct StartupProgram {
    code: Vec<u32>,
    thread_index: usize,
    heap_index: usize,
}

fn startup_program() -> StartupProgram {
    let mut code = Vec::new();
    li(&mut code, 28, LIVE_GP);
    li(&mut code, 29, LIVE_SP);
    li(&mut code, 31, 0x1234_5678);
    ThreadArgs {
        args: 0xa000_0000 | ARGS,
        ..ThreadArgs::default()
    }
    .emit(&mut code);
    let thread_index = code.len() - 1;
    code.extend([
        addu(29, 2, 0), // Caller, NOT SetupThread, installs returned SP.
        i(0x09, 29, 29, -32),
        i(0x2b, 29, 31, 28), // Save/restore a real return address through the stack.
        addu(31, 0, 0),
        i(0x23, 29, 31, 28),
    ]);
    li(&mut code, 9, 0x7654_3210);
    code.extend([
        i(0x2b, 29, 9, 0),
        i(0x23, 29, 16, 0),
        i(0x23, 7, 17, 0), // argc
        i(0x23, 7, 18, 4), // argv[0]
        i(0x24, 18, 19, 0),
        i(0x23, 7, 20, 8), // argv[1], UTF-8 π
        i(0x24, 20, 21, 0),
        i(0x24, 20, 22, 1),
        i(0x24, 20, 23, 2),
    ]);
    li(&mut code, 24, RESULTS);
    li(&mut code, 2, 0x2468_1357);
    setup_heap(&mut code, 0x8000_0000 | HEAP_BASE, u32::MAX);
    let heap_index = code.len() - 1;
    code.push(i(0x2b, 24, 2, 0));
    call(&mut code, 0x3e);
    code.push(i(0x2b, 24, 2, 4));
    li(&mut code, 9, 0x7654_3210);
    code.extend([
        i(0x09, 2, 10, -4), // Last heap word, not a word inside the stack.
        i(0x2b, 10, 9, 0),
        i(0x23, 10, 11, 0),
        i(0x2b, 4, 9, 0), // First heap word through the heap's independent alias.
        i(0x23, 4, 12, 0),
    ]);
    call(&mut code, 0x2f);
    code.push(i(0x2b, 24, 2, 8));
    call(&mut code, 0x7f);
    code.push(i(0x2b, 24, 2, 12));
    li(&mut code, 4, 0);
    call(&mut code, 0x64);
    code.extend([i(0x2b, 24, 2, 16), i(0x09, 29, 29, 32), BREAK]);
    StartupProgram {
        code,
        thread_index,
        heap_index,
    }
}

fn assert_startup_results(ps2: &Ps2, program: &StartupProgram) {
    assert_eq!(ps2.cpu().pc(), ENTRY + (program.code.len() as u32 - 1) * 4);
    assert_eq!(
        ps2.cpu().instructions_retired(),
        program.code.len() as u64 - 1
    );
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 6);
    for (register, value) in [
        (16, 0x7654_3210),
        (17, 3),
        (18, 0xa000_0000 | (ARGS + 68)),
        (19, u32::from(b'b')),
        (20, 0xa000_0000 | (ARGS + 77)),
        (21, 0xcf),
        (22, 0x80),
        (23, 0),
        (11, 0x7654_3210),
        (12, 0x7654_3210),
        (28, LIVE_GP),
        (29, AUTO_SP),
        (31, 0x1234_5678),
    ] {
        assert_eq!(
            ps2.cpu().register(register).unwrap() as u32,
            value,
            "GPR {register}"
        );
    }
    for (offset, value) in [
        (0, 0x2468_1357),
        (4, 0x8000_0000 | AUTO_STACK),
        (8, 1),
        (12, RAM_SIZE as u32),
        (16, RAM_SIZE as u32),
    ] {
        assert_eq!(ps2.bus().read_u32(RESULTS + offset), Ok(value));
    }
    assert_eq!(ps2.bus().read_u32(AUTO_SP - 32), Ok(0x7654_3210));
    assert_eq!(ps2.bus().read_u32(AUTO_SP - 4), Ok(0x1234_5678));
    assert_eq!(ps2.bus().read_u32(HEAP_BASE), Ok(0x7654_3210));
    assert_eq!(ps2.bus().read_u32(AUTO_STACK - 4), Ok(0x7654_3210));
    let heap = ps2.kernel().unwrap().heap().unwrap();
    let thread = ps2.kernel().unwrap().main_thread().unwrap();
    assert_eq!(heap.end & 0x1fff_ffff, thread.stack_physical_base);
    assert!(HEAP_BASE < thread.stack_physical_base);
    assert!(thread.stack_physical_base < thread.initial_sp);
}

fn high_image(code: &[u32]) -> Vec<u8> {
    // Unsorted program headers, physical aliases, a separate file-backed high
    // segment, then higher pure BSS with an intentionally unaligned memory end.
    image(
        ENTRY,
        &[
            Load::data(0x8000_0000 | HIGH_BSS, &[], 0x1003),
            Load::code(ENTRY, code),
            Load::data(0xa080_0000, b"LOAD!", 0x1003),
        ],
    )
}

fn late_invalid_image() -> Vec<u8> {
    let mut bytes = image(
        ENTRY,
        &[
            Load::code(ENTRY, &[i(0x09, 0, 8, 99)]),
            Load::data(0x0040_0000, &[0xaa; 16], 16),
        ],
    );
    put_u32(&mut bytes, 52 + 32 + 4, 0xffff_fff0);
    bytes
}

fn tag(payloads: u16, primitive: Option<u16>) -> u128 {
    u128::from(payloads)
        | (1 << 15)
        | (1 << 60)
        | (0xe << 64)
        | primitive.map_or(0, |p| (1 << 46) | (u128::from(p) << 47))
}

fn ad(register: u8, data: u64) -> u128 {
    u128::from(data) | (u128::from(register) << 64)
}

fn vertex(x: u16, y: u16) -> u64 {
    (0x8000 + u64::from(x) * 16) | ((0x8000 + u64::from(y) * 16) << 16)
}

fn rich_machine(hle: bool) -> Ps2 {
    let boot = 0x0012_0000;
    let mut code = Vec::new();
    li(&mut code, 28, LIVE_GP);
    li(&mut code, 29, LIVE_SP);
    if hle {
        ThreadArgs::default().emit(&mut code);
        setup_heap(&mut code, HEAP_BASE, u32::MAX);
    }
    code.extend([jump(scene::ENTRY), 0]);
    let graphics = scene::scene_elf();
    // The shared fixture documents its PT_LOAD file span at 0x100, including
    // the scene program and packet. Keep their original guest addresses.
    let mut scene_load = Load::data(
        scene::ENTRY,
        &graphics[0x100..],
        (graphics.len() - 0x100 + 16) as u32,
    );
    scene_load.flags = 5;
    let bytes = image(boot, &[Load::code(boot, &code), scene_load]);
    let mut ps2 = Ps2::default();
    if hle {
        ps2.load_elf_hle(&bytes, &["old launch", "kept"]).unwrap();
    } else {
        ps2.load_elf(&bytes).unwrap();
    }
    ps2.run_instructions(code.len() as u32 + scene::SCENE_RETIRED)
        .unwrap();
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    scene::assert_scene_vram(ps2.bus().gs().vram());
    scene::assert_scene_pixels(
        &ps2.bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(false))
            .unwrap(),
        false,
    );
    for (address, value) in [
        (0x4000, 0xdead_beef),
        (ARGS + 0x800, 0x1234_5678),
        (RAM_SIZE as u32 - 4, 0x89ab_cdef),
    ] {
        ps2.bus_mut().write_u32(address, value).unwrap();
    }
    ps2.bus_mut()
        .write_bytes(SCRATCHPAD_BASE, &vec![0x5a; SCRATCHPAD_SIZE])
        .unwrap();
    for qword in [
        tag(3, Some(6)),
        ad(1, u64::from(OVERLAY)),
        ad(5, vertex(0, 0)),
    ] {
        ps2.bus_mut().write_u128(GIF_FIFO, qword).unwrap();
    }
    assert!(!ps2.bus().gif().is_idle());
    // Leave both a pending CPU branch and an incomplete GIF sprite at reload.
    ps2.bus_mut()
        .write_u32(scene::BREAK_PC, jump(scene::BREAK_PC))
        .unwrap();
    ps2.bus_mut().write_u32(scene::BREAK_PC + 4, 0).unwrap();
    ps2.step().unwrap();
    assert!(ps2.cpu().in_delay_slot());
    ps2
}

fn expected_semaphores() -> [Semaphore; 2] {
    [
        Semaphore {
            id: 1,
            count: 3,
            max_count: 7,
            init_count: 3,
            attr: 0,
            option: 0x89ab_cdef,
        },
        Semaphore {
            id: 2,
            count: i32::MAX,
            max_count: i32::MAX,
            init_count: i32::MAX,
            attr: 0,
            option: 0x7654_3210,
        },
    ]
}

fn semaphore_program() -> (Vec<u32>, [usize; 2]) {
    let mut code = Vec::new();
    ThreadArgs::default().emit(&mut code);
    code.extend([addu(29, 2, 0), i(0x09, 29, 29, -32)]);
    setup_heap(&mut code, HEAP_BASE, u32::MAX);
    code.push(addu(4, 29, 0));
    sema_parameters(&mut code, SEMA_FIRST);
    call(&mut code, 0x40);
    let first = code.len() - 1;
    code.push(addu(16, 2, 0));
    sema_parameters(&mut code, SEMA_SECOND);
    li(&mut code, 4, 0xa000_0000 | SEMA_SOURCE);
    call(&mut code, 0x40);
    let second = code.len() - 1;
    code.push(addu(17, 2, 0));
    // Reuse the same source for both calls, then invalidate all six words.
    // Neither record may retain a guest pointer or read the structure lazily.
    li(&mut code, 9, u32::MAX);
    for offset in (0..24).step_by(4) {
        code.push(i(0x2b, 4, 9, offset));
    }
    (code, [first, second])
}

fn guest_handler() -> Load {
    Load::code(
        HANDLER,
        &[
            i(0x2b, 0, 0, 0x4000),
            BREAK,
            0,
            0,
            i(0x2b, 0, 0, 0x4000),
            BREAK,
        ],
    )
}

fn machine_with_semaphores_and_hooks() -> Ps2 {
    let boot = 0x0012_0000;
    let (mut code, _) = semaphore_program();
    for (index, address) in [
        (0x7f, HOOK_FIRST),
        (0x7f, HOOK_REPLACEMENT),
        (0x40, HOOK_FIRST),
        (0xff, 0xa1ff_fffc),
        (0x74, HOOK_FIRST),
    ] {
        set_syscall(&mut code, index, address);
    }
    code.extend([jump(scene::ENTRY), 0]);
    let graphics = scene::scene_elf();
    let mut scene_load = Load::data(
        scene::ENTRY,
        &graphics[0x100..],
        (graphics.len() - 0x100 + 16) as u32,
    );
    scene_load.flags = 5;
    let bytes = image(
        boot,
        &[Load::code(boot, &code), scene_load, guest_handler()],
    );
    let mut ps2 = Ps2::default();
    ps2.load_elf_hle(&bytes, &["semaphores", "hooks"]).unwrap();
    ps2.run_instructions(code.len() as u32 + scene::SCENE_RETIRED)
        .unwrap();
    assert_eq!(ps2.cpu().pc(), scene::BREAK_PC);
    assert_eq!(ps2.kernel().unwrap().semaphores(), expected_semaphores());
    assert_eq!(ps2.kernel().unwrap().handled_syscalls(), 9);
    scene::assert_scene_vram(ps2.bus().gs().vram());
    ps2.bus_mut().write_u32(0x4000, 0xdead_beef).unwrap();
    ps2.bus_mut()
        .write_bytes(SCRATCHPAD_BASE, &vec![0x5a; SCRATCHPAD_SIZE])
        .unwrap();
    for qword in [
        tag(3, Some(6)),
        ad(1, u64::from(OVERLAY)),
        ad(5, vertex(0, 0)),
    ] {
        ps2.bus_mut().write_u128(GIF_FIFO, qword).unwrap();
    }
    assert!(!ps2.bus().gif().is_idle());
    ps2.bus_mut()
        .write_u32(scene::BREAK_PC, jump(scene::BREAK_PC))
        .unwrap();
    ps2.bus_mut().write_u32(scene::BREAK_PC + 4, 0).unwrap();
    ps2.step().unwrap();
    assert!(ps2.cpu().in_delay_slot());
    ps2
}

fn finish_overlay(ps2: &mut Ps2) {
    let mut expected = ps2
        .bus()
        .gs()
        .read_psmct32_rect(scene::scene_view(false))
        .unwrap();
    for y in 0..4 {
        for x in 0..4 {
            let offset = (y * usize::from(scene::SCENE_WIDTH) + x) * 4;
            expected[offset..offset + 4].copy_from_slice(&OVERLAY.to_le_bytes());
        }
    }
    ps2.bus_mut()
        .write_u128(GIF_FIFO, ad(5, vertex(4, 4)))
        .unwrap();
    assert!(ps2.bus().gif().is_idle());
    assert_eq!(
        ps2.bus()
            .gs()
            .read_psmct32_rect(scene::scene_view(false))
            .unwrap(),
        expected
    );
}
