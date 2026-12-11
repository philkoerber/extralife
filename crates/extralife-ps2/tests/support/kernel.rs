// SPDX-License-Identifier: MIT
//! Original test-only ELF32/MIPS encodings. No SDK, assembler, BIOS, or ROM assets.

use extralife_ps2::bus::{RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};
use extralife_ps2::gif::GifPath3;
use extralife_ps2::{Cpu, CpuFault, FaultKind, Kernel, KernelError, Ps2, RunError};

pub const ENTRY: u32 = 0x0010_0000;
pub const ARGS: u32 = 0x0020_0000;
pub const ROOT: u32 = ENTRY;
pub const GP: u32 = 0x1357_2468;
pub const HEAP_BASE: u32 = 0x0060_0000;
pub const STACK_BASE: u32 = 0x0100_0000;
pub const STACK_SIZE: u32 = 0x2000;
pub const SARGS_SIZE: usize = 324;
pub const BREAK: u32 = 0x0000_000d;
const PATTERNS: u32 = 0x0030_0000;

pub struct Load {
    pub address: u32,
    pub data: Vec<u8>,
    pub memory_size: u32,
    pub flags: u32,
}

impl Load {
    pub fn code(address: u32, words: &[u32]) -> Self {
        let data: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        Self {
            address,
            memory_size: data.len() as u32 + 16,
            data,
            flags: 5,
        }
    }

    pub fn data(address: u32, data: &[u8], memory_size: u32) -> Self {
        assert!(data.len() <= memory_size as usize);
        Self {
            address,
            data: data.to_vec(),
            memory_size,
            flags: 6,
        }
    }
}

pub fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

pub fn image(entry: u32, loads: &[Load]) -> Vec<u8> {
    let start = (52 + 32 * loads.len()).max(0x100).next_multiple_of(16);
    let mut bytes = vec![0; start];
    bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&8u16.to_le_bytes()); // EM_MIPS
    put_u32(&mut bytes, 20, 1);
    put_u32(&mut bytes, 24, entry);
    put_u32(&mut bytes, 28, 52);
    bytes[40..42].copy_from_slice(&52u16.to_le_bytes());
    bytes[42..44].copy_from_slice(&32u16.to_le_bytes());
    bytes[44..46].copy_from_slice(&(loads.len() as u16).to_le_bytes());
    for (index, load) in loads.iter().enumerate() {
        let offset = bytes.len().next_multiple_of(16);
        bytes.resize(offset, 0);
        let ph = 52 + index * 32;
        for (field, value) in [
            (0, 1), // PT_LOAD
            (4, offset as u32),
            (8, load.address),
            (12, 0), // p_paddr is deliberately not the virtual/physical RAM address.
            (16, load.data.len() as u32),
            (20, load.memory_size),
            (24, load.flags),
            (28, 1), // Byte alignment keeps odd-sized BSS ends exact.
        ] {
            put_u32(&mut bytes, ph + field, value);
        }
        bytes.extend_from_slice(&load.data);
    }
    bytes
}

pub fn elf(code: &[u32]) -> Vec<u8> {
    image(ENTRY, &[Load::code(ENTRY, code)])
}

pub const fn i(op: u32, base: u32, rt: u32, offset: i16) -> u32 {
    (op << 26) | (base << 21) | (rt << 16) | offset as u16 as u32
}

pub const fn addu(rd: u32, rs: u32, rt: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | 0x21
}

pub const fn jump(address: u32) -> u32 {
    0x0800_0000 | ((address >> 2) & 0x03ff_ffff)
}

pub const fn syscall(code: u32) -> u32 {
    assert!(code <= 0x000f_ffff);
    (code << 6) | 0x0c
}

pub fn li(code: &mut Vec<u32>, rt: u32, value: u32) {
    code.push(i(0x0f, 0, rt, (value >> 16) as i16)); // lui
    code.push(i(0x0d, rt, rt, value as i16)); // ori
}

pub fn call(code: &mut Vec<u32>, selector: i32) {
    li(code, 3, selector as u32);
    code.push(syscall(0));
}

#[derive(Clone, Copy, Debug)]
pub struct ThreadArgs {
    pub gp: u32,
    pub stack: u32,
    pub size: u32,
    pub args: u32,
    pub root: u32,
}

impl Default for ThreadArgs {
    fn default() -> Self {
        Self {
            gp: GP,
            stack: u32::MAX,
            size: STACK_SIZE,
            args: ARGS,
            root: ROOT,
        }
    }
}

impl ThreadArgs {
    pub fn emit(self, code: &mut Vec<u32>) {
        for (rt, value) in [
            (4, self.gp),
            (5, self.stack),
            (6, self.size),
            (7, self.args),
            (8, self.root),
        ] {
            li(code, rt, value);
        }
        call(code, 0x3c);
    }
}

pub fn setup_heap(code: &mut Vec<u32>, base: u32, size: u32) {
    li(code, 4, base);
    li(code, 5, size);
    call(code, 0x3d);
}

/// Write the 24-byte CreateSema structure through the guest pointer in a0.
/// The two input-only ignored fields are count (word 0) and wait_threads (word 3).
pub fn sema_parameters(code: &mut Vec<u32>, words: [u32; 6]) {
    for (index, word) in words.into_iter().enumerate() {
        li(code, 9, word);
        code.push(i(0x2b, 4, 9, (index * 4) as i16)); // sw t1, field(a0)
    }
}

pub fn set_syscall(code: &mut Vec<u32>, index: u32, address: u32) {
    li(code, 4, index);
    li(code, 5, address);
    call(code, 0x74);
}

pub fn loaded(code: &[u32], arguments: &[&str]) -> Ps2 {
    let mut ps2 = Ps2::default();
    ps2.load_elf_hle(&elf(code), arguments).unwrap();
    ps2
}

/// Load all writable GPRs through real LQ instructions, including nontrivial
/// bits 32..127. k0 holds the input address until its own final LQ.
pub fn seed_registers(code: &mut Vec<u32>, low_words: [u32; 32]) -> Load {
    let mut data = Vec::new();
    for (index, low) in low_words.into_iter().enumerate() {
        let value = (u128::from(0x9876_5432_1020_3000u64 + index as u64) << 64)
            | (u128::from(0xfedc_ba98u32) << 32)
            | u128::from(low);
        data.extend_from_slice(&value.to_le_bytes());
    }
    li(code, 26, PATTERNS);
    for rt in (1..32).filter(|&rt| rt != 26).chain(std::iter::once(26)) {
        code.push(i(0x1e, 26, rt, (rt * 16) as i16)); // lq
    }
    Load::data(PATTERNS, &data, data.len() as u32)
}

pub struct Snapshot {
    pub cpu: Cpu,
    pub kernel: Option<Kernel>,
    loaded: bool,
    ram: Vec<u8>,
    scratchpad: Vec<u8>,
    vram: Vec<u8>,
    gif: GifPath3,
}

impl Snapshot {
    pub fn take(ps2: &Ps2) -> Self {
        Self {
            cpu: ps2.cpu().clone(),
            kernel: ps2.kernel().cloned(),
            loaded: ps2.is_loaded(),
            ram: ps2.bus().read_bytes(0, RAM_SIZE).unwrap().to_vec(),
            scratchpad: ps2
                .bus()
                .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                .unwrap()
                .to_vec(),
            vram: ps2.bus().gs().vram().to_vec(),
            gif: *ps2.bus().gif(),
        }
    }

    pub fn assert_unchanged(&self, ps2: &Ps2) {
        assert_eq!(ps2.is_loaded(), self.loaded);
        assert_eq!(ps2.cpu(), &self.cpu);
        assert_eq!(ps2.kernel(), self.kernel.as_ref());
        self.assert_bus_unchanged(ps2);
    }

    fn assert_non_ram_unchanged(&self, ps2: &Ps2) {
        assert!(
            ps2.bus()
                .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                .unwrap()
                == self.scratchpad,
            "scratchpad changed"
        );
        assert!(ps2.bus().gs().vram() == self.vram, "VRAM changed");
        assert_eq!(ps2.bus().gif(), &self.gif);
    }

    pub fn assert_bus_unchanged(&self, ps2: &Ps2) {
        assert!(
            ps2.bus().read_bytes(0, RAM_SIZE).unwrap() == self.ram,
            "RAM changed"
        );
        self.assert_non_ram_unchanged(ps2);
    }

    pub fn assert_only_sargs_written(&self, ps2: &Ps2, address: u32) {
        let start = (address & 0x1fff_ffff) as usize;
        let end = start + SARGS_SIZE;
        let ram = ps2.bus().read_bytes(0, RAM_SIZE).unwrap();
        assert!(
            ram[..start] == self.ram[..start],
            "RAM before sargs changed"
        );
        assert!(ram[end..] == self.ram[end..], "RAM after sargs changed");
        self.assert_non_ram_unchanged(ps2);
    }
}

pub fn assert_completed(ps2: &Ps2, before: &Cpu, result: Option<u64>) {
    assert_eq!(ps2.cpu().pc(), before.pc() + 4);
    assert!(!ps2.cpu().in_delay_slot());
    assert_eq!(
        ps2.cpu().instructions_retired(),
        before.instructions_retired() + 1
    );
    for index in 0..32 {
        let old = before.register(index).unwrap();
        let expected = if index == 2 {
            result.map_or(old, |value| (old & (u128::MAX << 64)) | u128::from(value))
        } else {
            old
        };
        assert_eq!(ps2.cpu().register(index), Some(expected), "GPR {index}");
        assert_eq!(
            ps2.cpu().fpr_bits(index),
            before.fpr_bits(index),
            "FPR {index}"
        );
    }
    assert_eq!(ps2.cpu().hi(), before.hi());
    assert_eq!(ps2.cpu().lo(), before.lo());
    assert_eq!(ps2.cpu().hi1(), before.hi1());
    assert_eq!(ps2.cpu().lo1(), before.lo1());
    assert_eq!(ps2.cpu().sa(), before.sa());
    assert_eq!(ps2.cpu().fcr31(), before.fcr31());
    assert_eq!(ps2.cpu().fpu_acc_bits(), before.fpu_acc_bits());
}

pub fn assert_kernel_fault(ps2: &mut Ps2, context: &str) -> KernelError {
    let before = Snapshot::take(ps2);
    let instruction = ps2.bus().read_u32(ps2.cpu().pc()).unwrap();
    let error = ps2.step().expect_err(context);
    let kernel_error = match error {
        RunError::Kernel { fault, error } => {
            assert_eq!(
                fault,
                CpuFault {
                    pc: before.cpu.pc(),
                    instruction: Some(instruction),
                    in_delay_slot: before.cpu.in_delay_slot(),
                    kind: FaultKind::Syscall {
                        code: (instruction >> 6) & 0x000f_ffff
                    },
                },
                "{context}"
            );
            error
        }
        other => panic!("{context}: expected a kernel fault, got {other:?}"),
    };
    before.assert_unchanged(ps2);
    assert_eq!(ps2.step(), Err(error), "{context}: repeated step");
    assert_eq!(
        ps2.run_instructions(2),
        Err(error),
        "{context}: batched retry"
    );
    before.assert_unchanged(ps2);
    kernel_error
}

pub fn assert_sargs(ps2: &Ps2, address: u32, arguments: &[&str]) {
    let mut expected = [0; SARGS_SIZE];
    expected[..4].copy_from_slice(&(arguments.len() as u32).to_le_bytes());
    let mut payload = 68;
    for (index, argument) in arguments.iter().enumerate() {
        let pointer = address + payload as u32;
        expected[4 + index * 4..8 + index * 4].copy_from_slice(&pointer.to_le_bytes());
        expected[payload..payload + argument.len()].copy_from_slice(argument.as_bytes());
        payload += argument.len() + 1;
    }
    assert_eq!(ps2.bus().read_bytes(address, SARGS_SIZE).unwrap(), expected);
}
