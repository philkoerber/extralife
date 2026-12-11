// SPDX-License-Identifier: MIT
// Scalar interpreter reference: RustEE, Copyright (c) 2025 Joel Bueno (MIT),
// commit 4e97a47af00fcd7c5589e21498407065c6f76773:
// https://github.com/cakehonolulu/RustEE/blob/4e97a47af00fcd7c5589e21498407065c6f76773/librustee/src/ee/interpreter.rs
// and ee/mod.rs. See ../THIRD_PARTY_NOTICES.md for the retained notice.
// Reimplemented for the checked, safe bus; no upstream fastmem or host pointers.
// Opcode tables cross-checked with https://psi-rockin.github.io/ps2tek/.
// Hardware semantics: EE Core Instruction Set Manual v6.0,
// https://docs.alexrp.com/mips/ee_insns.pdf (links pp.33–42,66–67;
// SYNC p.121; LQ/SQ pp.141,287; merge accesses pp.72–75,80–83,99–102,
// 117–120). MMI semantics and provenance are also documented in cpu_mmi.rs.
// PC width: EE Core User's Manual v6.0,
// https://docs.alexrp.com/mips/ee.pdf, pp.16,60.

//! Experimental R5900 integer interpreter for a headless ELF runner, not a PS2.
//!
//! Each successful step retires exactly one instruction, including delay slots.
//! Faults stop at the offending instruction without entering exception vectors.
//! Scalar operations preserve GPR bits 64..127; word results sign-extend to 64.
//! There is no BIOS, COP0 privilege, cache, interrupt, or timing emulation.
//! Supported COP1 operations are always enabled in this flat ELF debug
//! environment (no CU1 check); FPRs/ACC hold bits, not host floating-point values.
//! Memory and device accesses use the checked bus. See cpu_cop1.rs for coverage
//! and reset policy, and cpu_float.rs for the integer add/subtract model and its
//! documented hardware-rounding uncertainty; this is not a hardware-exact FPU.
//! Supports merge accesses, packed integer arithmetic, comparisons, shifts,
//! selected packed data operations, and both HI/LO banks. Other MMI operations
//! and opaque MFSA/MTSA save encodings remain explicitly unsupported.
//! LQ/SQ transfer all 128 bits and align effective addresses down to 16 bytes.

use crate::bus::{Bus, BusError};
use std::fmt;

#[path = "cpu_cop1.rs"]
mod cop1;
#[path = "cpu_float.rs"]
mod float;
#[path = "cpu_mmi.rs"]
mod mmi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    Memory(BusError),
    UnsupportedInstruction,
    Overflow,
    Syscall { code: u32 },
    Breakpoint { code: u32 },
    BranchInDelaySlot,
}

impl fmt::Display for FaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(error) => write!(f, "{error}"),
            Self::UnsupportedInstruction => f.write_str("unsupported or invalid instruction"),
            Self::Overflow => f.write_str("signed integer overflow"),
            Self::Syscall { code } => write!(f, "syscall (code 0x{code:05x})"),
            Self::Breakpoint { code } => write!(f, "breakpoint (code 0x{code:05x})"),
            Self::BranchInDelaySlot => f.write_str("branch/jump in a delay slot is unsupported"),
        }
    }
}

/// A precise stop, not an emulated EE exception. `instruction` is `None` only
/// when instruction fetch itself failed; `pc` is always the faulting address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuFault {
    pub pc: u32,
    pub instruction: Option<u32>,
    pub in_delay_slot: bool,
    pub kind: FaultKind,
}

impl fmt::Display for CpuFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "R5900 fault at 0x{:08x}", self.pc)?;
        match self.instruction {
            Some(instruction) => write!(f, " (instruction 0x{instruction:08x})")?,
            None => f.write_str(" (instruction fetch)")?,
        }
        if self.in_delay_slot {
            f.write_str(" in delay slot")?;
        }
        write!(f, ": {}", self.kind)
    }
}

impl std::error::Error for CpuFault {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            FaultKind::Memory(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cpu {
    registers: [u128; 32],
    fprs: [u32; 32],
    fcr31: u32,
    fpu_acc: u32,
    hi: u64,
    lo: u64,
    hi1: u64,
    lo1: u64,
    // Logical funnel shift count in bits, not the opaque MFSA/MTSA encoding.
    sa: u32,
    pc: u32,
    next_pc: u32,
    in_delay_slot: bool,
    instructions_retired: u64,
}

impl Cpu {
    pub fn new(entry: u32) -> Self {
        Self {
            registers: [0; 32],
            // Deterministic flat-ELF initialization, not a claim about the
            // contents of hardware FPRs/ACC at power-on. FCR31 follows its manual.
            fprs: [0; 32],
            fcr31: cop1::FCR31_RESET,
            fpu_acc: 0,
            hi: 0,
            lo: 0,
            hi1: 0,
            lo1: 0,
            sa: 0,
            pc: entry,
            next_pc: entry.wrapping_add(4),
            in_delay_slot: false,
            instructions_retired: 0,
        }
    }

    pub fn pc(&self) -> u32 {
        self.pc
    }

    pub fn register(&self, index: usize) -> Option<u128> {
        self.registers.get(index).copied()
    }

    /// Raw COP1 register bits. Unlike GPR zero, FPR zero is writable.
    pub fn fpr_bits(&self, index: usize) -> Option<u32> {
        self.fprs.get(index).copied()
    }

    /// Raw 32-bit COP1 accumulator, independent of the GPR HI/LO banks.
    pub fn fpu_acc_bits(&self) -> u32 {
        self.fpu_acc
    }

    /// EE control/status bits; unsupported arithmetic never updates this state.
    pub fn fcr31(&self) -> u32 {
        self.fcr31
    }

    pub fn hi(&self) -> u64 {
        self.hi
    }

    pub fn lo(&self) -> u64 {
        self.lo
    }

    pub fn hi1(&self) -> u64 {
        self.hi1
    }

    pub fn lo1(&self) -> u64 {
        self.lo1
    }

    /// Logical funnel shift count in bits (not an MFSA save-format value).
    pub fn sa(&self) -> u32 {
        self.sa
    }

    /// Whether the instruction at `pc()` is a branch/jump delay slot.
    pub fn in_delay_slot(&self) -> bool {
        self.in_delay_slot
    }

    /// Retired instructions, not cycles; wraps on u64 overflow.
    pub fn instructions_retired(&self) -> u64 {
        self.instructions_retired
    }

    /// Execute one instruction. On error the CPU and bus are unchanged.
    pub fn step(&mut self, bus: &mut Bus) -> Result<(), CpuFault> {
        let instruction = bus
            .read_u32(self.pc)
            .map_err(|error| self.fault(None, FaultKind::Memory(error)))?;

        // Stage the entire small CPU state, including the pending branch. Stores
        // make one checked bus write, which validates the whole access before
        // mutation; nothing fallible follows a successful store.
        let mut next = self.clone();
        next.pc = self.next_pc;
        next.next_pc = self.next_pc.wrapping_add(4);
        next.in_delay_slot = false;
        next.execute(bus, instruction, self.pc, self.in_delay_slot)
            .map_err(|kind| self.fault(Some(instruction), kind))?;
        next.instructions_retired = self.instructions_retired.wrapping_add(1);
        *self = next;
        Ok(())
    }

    /// Commit a syscall already validated and serviced by the startup HLE.
    /// The kernel validates context and every memory write before calling this;
    /// unsupported calls must never use it. Preserve scalar destination upper bits.
    pub(crate) fn complete_hle_syscall(&mut self, result: Option<u64>) {
        if let Some(value) = result {
            self.write_scalar(2, value);
        }
        self.pc = self.next_pc;
        self.next_pc = self.next_pc.wrapping_add(4);
        self.in_delay_slot = false;
        self.instructions_retired = self.instructions_retired.wrapping_add(1);
    }

    fn fault(&self, instruction: Option<u32>, kind: FaultKind) -> CpuFault {
        CpuFault {
            pc: self.pc,
            instruction,
            in_delay_slot: self.in_delay_slot,
            kind,
        }
    }

    fn write_scalar(&mut self, index: usize, value: u64) {
        if index != 0 {
            self.registers[index] =
                (self.registers[index] & !(u64::MAX as u128)) | u128::from(value);
        }
    }

    fn write_word(&mut self, index: usize, value: u32) {
        self.write_scalar(index, sign_extend_word(value));
    }

    fn load_merge(
        &mut self,
        bus: &mut Bus,
        address: u32,
        rt: usize,
        width: usize,
        left: bool,
    ) -> Result<(), FaultKind> {
        let (start, register_offset, count) = merge_span(address, width, left);
        let mut bytes = (self.registers[rt] as u64).to_le_bytes();
        // Access memory even for r0. Copy only the selected bytes; no access to
        // an adjacent aligned block is needed by a single merge instruction.
        bytes[register_offset..register_offset + count]
            .copy_from_slice(bus.read_bytes(start, count).map_err(FaultKind::Memory)?);
        let value = u64::from_le_bytes(bytes);
        if width == 4 && (left || count == 4) {
            self.write_word(rt, value as u32);
        } else {
            // Partial LWR does NOT sign-extend: pp.82–83 preserve bits 63..32
            // unless bit 31 was loaded (offset zero). The pseudocode's byte=4
            // condition is a typo; the description and offset table agree.
            self.write_scalar(rt, value);
        }
        Ok(())
    }

    fn store_merge(
        &self,
        bus: &mut Bus,
        address: u32,
        value: u64,
        width: usize,
        left: bool,
    ) -> Result<(), FaultKind> {
        let (start, register_offset, count) = merge_span(address, width, left);
        // A single checked span write validates every selected byte before any
        // mutation. No read/modify/write of unselected bytes (or device reads).
        bus.write_bytes(
            start,
            &value.to_le_bytes()[register_offset..register_offset + count],
        )
        .map_err(FaultKind::Memory)
    }

    // Called on the staged CPU, whose default pc/next_pc already advanced.
    fn branch(
        &mut self,
        target: u32,
        taken: bool,
        likely: bool,
        in_delay_slot: bool,
    ) -> Result<(), FaultKind> {
        if in_delay_slot {
            return Err(FaultKind::BranchInDelaySlot);
        }
        if !taken && likely {
            // Annul without fetching or retiring the skipped instruction.
            self.pc = self.next_pc;
            self.next_pc = self.next_pc.wrapping_add(4);
        } else {
            self.in_delay_slot = true;
            if taken {
                self.next_pc = target;
            }
        }
        Ok(())
    }

    fn execute(
        &mut self,
        bus: &mut Bus,
        instruction: u32,
        pc: u32,
        in_delay_slot: bool,
    ) -> Result<(), FaultKind> {
        let opcode = instruction >> 26;
        let rs = ((instruction >> 21) & 31) as usize;
        let rt = ((instruction >> 16) & 31) as usize;
        let rd = ((instruction >> 11) & 31) as usize;
        let sa = (instruction >> 6) & 31;
        let function = instruction & 63;
        // Capture operands before any write, including JALR with rs == rd and
        // REGIMM link branches with rs == 31.
        let a = self.registers[rs] as u64;
        let b = self.registers[rt] as u64;
        let immediate = instruction as i16 as i64;
        let unsigned_immediate = u64::from(instruction as u16);
        let address = (a as u32).wrapping_add(immediate as u32);
        let branch_target = pc
            .wrapping_add(4)
            .wrapping_add((immediate as u32).wrapping_shl(2));

        match opcode {
            0x00 => match function {
                0x00 if rs == 0 => self.write_word(rd, (b as u32) << sa), // SLL, NOP
                0x02 if rs == 0 => self.write_word(rd, (b as u32) >> sa), // SRL
                0x03 if rs == 0 => self.write_word(rd, ((b as i32) >> sa) as u32),
                0x04 if sa == 0 => self.write_word(rd, (b as u32) << (a & 31)),
                0x06 if sa == 0 => self.write_word(rd, (b as u32) >> (a & 31)),
                0x07 if sa == 0 => self.write_word(rd, ((b as i32) >> (a & 31)) as u32),
                0x08 if rt == 0 && rd == 0 && sa == 0 => {
                    // Do not mask a misaligned target: its eventual fetch faults
                    // after the delay slot has retired.
                    self.branch(a as u32, true, false, in_delay_slot)?;
                }
                0x09 if rt == 0 && sa == 0 => {
                    self.branch(a as u32, true, false, in_delay_slot)?;
                    // JALR explicitly zero-extends the return address (p.67).
                    self.write_scalar(rd, u64::from(pc.wrapping_add(8)));
                }
                0x0a if sa == 0 => {
                    if b == 0 {
                        self.write_scalar(rd, a);
                    }
                }
                0x0b if sa == 0 => {
                    if b != 0 {
                        self.write_scalar(rd, a);
                    }
                }
                0x0c => {
                    return Err(FaultKind::Syscall {
                        code: (instruction >> 6) & 0x000f_ffff,
                    });
                }
                0x0d => {
                    return Err(FaultKind::Breakpoint {
                        code: (instruction >> 6) & 0x000f_ffff,
                    });
                }
                0x0f if rs == 0 && rt == 0 && rd == 0 => {
                    // SYNC.L (stype 0xxxx) and SYNC.P (1xxxx) prohibit delay
                    // slot execution (p.121), even after an untaken branch.
                    if in_delay_slot {
                        return Err(FaultKind::UnsupportedInstruction);
                    }
                    // Otherwise an explicit no-op on this synchronous, ordered
                    // RAM-only bus (no outstanding loads or device writes).
                }
                0x10 if rs == 0 && rt == 0 && sa == 0 => self.write_scalar(rd, self.hi),
                0x11 if rt == 0 && rd == 0 && sa == 0 => self.hi = a,
                0x12 if rs == 0 && rt == 0 && sa == 0 => self.write_scalar(rd, self.lo),
                0x13 if rt == 0 && rd == 0 && sa == 0 => self.lo = a,
                0x14 if sa == 0 => self.write_scalar(rd, b << (a & 63)),
                0x16 if sa == 0 => self.write_scalar(rd, b >> (a & 63)),
                0x17 if sa == 0 => self.write_scalar(rd, ((b as i64) >> (a & 63)) as u64),
                0x18 | 0x19 if sa == 0 => {
                    let product = multiply_word(a as u32, b as u32, function == 0x19);
                    self.lo = sign_extend_word(product as u32);
                    self.hi = sign_extend_word((product >> 32) as u32);
                    // Unlike baseline MIPS, EE MULT/U also writes rd.
                    self.write_scalar(rd, self.lo);
                }
                0x1a | 0x1b if rd == 0 && sa == 0 => {
                    (self.lo, self.hi) = divide_word(a as u32, b as u32, function == 0x1b);
                }
                0x20 if sa == 0 => {
                    let result = (a as i32)
                        .checked_add(b as i32)
                        .ok_or(FaultKind::Overflow)?;
                    self.write_word(rd, result as u32);
                }
                0x21 if sa == 0 => self.write_word(rd, (a as u32).wrapping_add(b as u32)),
                0x22 if sa == 0 => {
                    let result = (a as i32)
                        .checked_sub(b as i32)
                        .ok_or(FaultKind::Overflow)?;
                    self.write_word(rd, result as u32);
                }
                0x23 if sa == 0 => self.write_word(rd, (a as u32).wrapping_sub(b as u32)),
                0x24 if sa == 0 => self.write_scalar(rd, a & b),
                0x25 if sa == 0 => self.write_scalar(rd, a | b),
                0x26 if sa == 0 => self.write_scalar(rd, a ^ b),
                0x27 if sa == 0 => self.write_scalar(rd, !(a | b)),
                0x2a if sa == 0 => self.write_scalar(rd, u64::from((a as i64) < (b as i64))),
                0x2b if sa == 0 => self.write_scalar(rd, u64::from(a < b)),
                0x2c if sa == 0 => {
                    let result = (a as i64)
                        .checked_add(b as i64)
                        .ok_or(FaultKind::Overflow)?;
                    self.write_scalar(rd, result as u64);
                }
                0x2d if sa == 0 => self.write_scalar(rd, a.wrapping_add(b)),
                0x2e if sa == 0 => {
                    let result = (a as i64)
                        .checked_sub(b as i64)
                        .ok_or(FaultKind::Overflow)?;
                    self.write_scalar(rd, result as u64);
                }
                0x2f if sa == 0 => self.write_scalar(rd, a.wrapping_sub(b)),
                0x38 if rs == 0 => self.write_scalar(rd, b << sa),
                0x3a if rs == 0 => self.write_scalar(rd, b >> sa),
                0x3b if rs == 0 => self.write_scalar(rd, ((b as i64) >> sa) as u64),
                0x3c if rs == 0 => self.write_scalar(rd, b << (sa + 32)),
                0x3e if rs == 0 => self.write_scalar(rd, b >> (sa + 32)),
                0x3f if rs == 0 => self.write_scalar(rd, ((b as i64) >> (sa + 32)) as u64),
                _ => return Err(FaultKind::UnsupportedInstruction),
            },
            0x01 if matches!(rt, 0x00..=0x03 | 0x10..=0x13) => {
                let negative = (a as i64) < 0;
                let taken = if rt & 1 == 0 { negative } else { !negative };
                self.branch(branch_target, taken, rt & 2 != 0, in_delay_slot)?;
                if rt & 0x10 != 0 {
                    // pp.33–34,41–42 assign PC+8 directly to ra[63:0], even
                    // when not taken. PC is 32-bit (EE User's Manual p.16);
                    // this is an address assignment, not a signed word result.
                    self.write_scalar(31, u64::from(pc.wrapping_add(8)));
                }
            }
            0x01 if rt == 0x18 => self.sa = ((a ^ unsigned_immediate) as u32 & 15) * 8,
            0x01 if rt == 0x19 => self.sa = ((a ^ unsigned_immediate) as u32 & 7) * 16,
            0x02 | 0x03 => {
                let target =
                    (pc.wrapping_add(4) & 0xf000_0000) | ((instruction & 0x03ff_ffff) << 2);
                self.branch(target, true, false, in_delay_slot)?;
                if opcode == 0x03 {
                    // JAL explicitly zero-extends the return address (p.66).
                    self.write_scalar(31, u64::from(pc.wrapping_add(8)));
                }
            }
            0x04 | 0x05 | 0x14 | 0x15 => {
                let taken = if opcode & 1 == 0 { a == b } else { a != b };
                self.branch(branch_target, taken, opcode & 0x10 != 0, in_delay_slot)?;
            }
            0x06 | 0x07 | 0x16 | 0x17 if rt == 0 => {
                let taken = if opcode & 1 == 0 {
                    (a as i64) <= 0
                } else {
                    (a as i64) > 0
                };
                self.branch(branch_target, taken, opcode & 0x10 != 0, in_delay_slot)?;
            }
            0x08 => {
                let result = (a as i32)
                    .checked_add(immediate as i32)
                    .ok_or(FaultKind::Overflow)?;
                self.write_word(rt, result as u32);
            }
            0x09 => self.write_word(rt, (a as u32).wrapping_add(immediate as u32)),
            0x0a => self.write_scalar(rt, u64::from((a as i64) < immediate)),
            0x0b => self.write_scalar(rt, u64::from(a < immediate as u64)),
            0x0c => self.write_scalar(rt, a & unsigned_immediate),
            0x0d => self.write_scalar(rt, a | unsigned_immediate),
            0x0e => self.write_scalar(rt, a ^ unsigned_immediate),
            0x0f if rs == 0 => self.write_word(rt, (unsigned_immediate as u32) << 16),
            0x11 => self.execute_cop1(instruction)?,
            0x18 => {
                let result = (a as i64)
                    .checked_add(immediate)
                    .ok_or(FaultKind::Overflow)?;
                self.write_scalar(rt, result as u64);
            }
            0x19 => self.write_scalar(rt, a.wrapping_add(immediate as u64)),
            0x1a | 0x1b => self.load_merge(bus, address, rt, 8, opcode == 0x1a)?,
            0x1c => self.execute_mmi(instruction)?,
            0x1e => {
                // LQ/SQ mask the effective address *after* adding the signed
                // offset, before translation (pp.141,287). LQ still reads for r0.
                let value = bus.read_u128(address & !0xf).map_err(FaultKind::Memory)?;
                if rt != 0 {
                    self.registers[rt] = value;
                }
            }
            0x1f => bus
                .write_u128(address & !0xf, self.registers[rt])
                .map_err(FaultKind::Memory)?,
            0x20 => {
                let value = bus.read_u8(address).map_err(FaultKind::Memory)?;
                self.write_scalar(rt, value as i8 as i64 as u64);
            }
            0x21 => {
                let value = bus.read_u16(address).map_err(FaultKind::Memory)?;
                self.write_scalar(rt, value as i16 as i64 as u64);
            }
            0x22 | 0x26 => self.load_merge(bus, address, rt, 4, opcode == 0x22)?,
            0x23 => {
                let value = bus.read_u32(address).map_err(FaultKind::Memory)?;
                self.write_word(rt, value);
            }
            0x24 => {
                let value = bus.read_u8(address).map_err(FaultKind::Memory)?;
                self.write_scalar(rt, u64::from(value));
            }
            0x25 => {
                let value = bus.read_u16(address).map_err(FaultKind::Memory)?;
                self.write_scalar(rt, u64::from(value));
            }
            0x27 => {
                let value = bus.read_u32(address).map_err(FaultKind::Memory)?;
                self.write_scalar(rt, u64::from(value));
            }
            0x28 => bus.write_u8(address, b as u8).map_err(FaultKind::Memory)?,
            0x29 => bus
                .write_u16(address, b as u16)
                .map_err(FaultKind::Memory)?,
            0x2a | 0x2e => self.store_merge(bus, address, b, 4, opcode == 0x2a)?,
            0x2b => bus
                .write_u32(address, b as u32)
                .map_err(FaultKind::Memory)?,
            0x2c | 0x2d => self.store_merge(bus, address, b, 8, opcode == 0x2c)?,
            0x31 => {
                // LWC1 uses the same checked word access as LW. FPR zero is a
                // real destination; neither zero register number skips memory.
                let value = bus.read_u32(address).map_err(FaultKind::Memory)?;
                self.fprs[rt] = value;
            }
            0x37 => {
                let value = bus.read_u64(address).map_err(FaultKind::Memory)?;
                self.write_scalar(rt, value);
            }
            0x39 => bus
                .write_u32(address, self.fprs[rt])
                .map_err(FaultKind::Memory)?,
            0x3f => bus.write_u64(address, b).map_err(FaultKind::Memory)?,
            // Includes COP0/COP2, CACHE, PREF, traps, MFSA/MTSA, and reserved
            // encodings. None are silently treated as NOP.
            _ => return Err(FaultKind::UnsupportedInstruction),
        }
        Ok(())
    }
}

fn sign_extend_word(value: u32) -> u64 {
    value as i32 as i64 as u64
}

// Little-endian selected memory span and its position in the low GPR doubleword.
fn merge_span(address: u32, width: usize, left: bool) -> (u32, usize, usize) {
    let offset = address as usize & (width - 1);
    if left {
        (
            address & !(width as u32 - 1),
            width - offset - 1,
            offset + 1,
        )
    } else {
        (address, 0, width - offset)
    }
}

fn multiply_word(a: u32, b: u32, unsigned: bool) -> u64 {
    if unsigned {
        u64::from(a) * u64::from(b)
    } else {
        ((a as i32 as i64) * (b as i32 as i64)) as u64
    }
}

// Both pipelines use the existing deterministic low-word/divide-by-zero policy.
// The manual leaves non-word operands and division by zero undefined; this is
// not an additional architectural exception or a host division/panic.
fn divide_word(a: u32, b: u32, unsigned: bool) -> (u64, u64) {
    let (quotient, remainder) = if unsigned {
        match a.checked_div(b) {
            Some(quotient) => (quotient, a % b),
            None => (u32::MAX, a),
        }
    } else {
        let dividend = a as i32;
        let divisor = b as i32;
        let (quotient, remainder) = if divisor == 0 {
            (if dividend < 0 { 1 } else { -1 }, dividend)
        } else if dividend == i32::MIN && divisor == -1 {
            (i32::MIN, 0)
        } else {
            (dividend / divisor, dividend % divisor)
        };
        (quotient as u32, remainder as u32)
    };
    // Even unsigned division sign-extends each word result on the EE.
    (sign_extend_word(quotient), sign_extend_word(remainder))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: u32 = 0x1000;
    const DATA: u32 = 0x2000;
    const UPPER: u128 = 0xfeed_face_0123_4567_0000_0000_0000_0000;

    fn r(rs: u32, rt: u32, rd: u32, sa: u32, function: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | function
    }

    fn mmi(rs: u32, rt: u32, rd: u32, subfunction: u32, function: u32) -> u32 {
        (0x1c << 26) | r(rs, rt, rd, subfunction, function)
    }

    fn i(opcode: u32, rs: u32, rt: u32, immediate: i16) -> u32 {
        (opcode << 26) | (rs << 21) | (rt << 16) | u32::from(immediate as u16)
    }

    fn j(opcode: u32, target: u32) -> u32 {
        (opcode << 26) | ((target >> 2) & 0x03ff_ffff)
    }

    fn machine(instructions: &[u32]) -> (Cpu, Bus) {
        let mut bus = Bus::default();
        for (offset, instruction) in instructions.iter().enumerate() {
            bus.write_u32(ENTRY + offset as u32 * 4, *instruction)
                .unwrap();
        }
        (Cpu::new(ENTRY), bus)
    }

    fn seed(cpu: &mut Cpu, index: usize, low: u64) {
        assert_ne!(index, 0);
        cpu.registers[index] = UPPER | u128::from(low);
    }

    fn assert_scalar(cpu: &Cpu, index: usize, low: u64) {
        assert_eq!(cpu.register(index), Some(UPPER | u128::from(low)));
        assert_eq!(cpu.register(0), Some(0));
    }

    fn assert_fault(cpu: &mut Cpu, bus: &mut Bus, kind: FaultKind) -> CpuFault {
        let before = cpu.clone();
        let instruction = bus.read_u32(cpu.pc()).ok();
        let fault = cpu.step(bus).unwrap_err();
        assert_eq!(*cpu, before, "a fault must preserve every CPU field");
        assert_eq!(
            fault,
            CpuFault {
                pc: before.pc(),
                instruction,
                in_delay_slot: before.in_delay_slot(),
                kind,
            }
        );
        assert_eq!(cpu.step(bus), Err(fault), "retry must stop identically");
        assert_eq!(*cpu, before);
        fault
    }

    const COP1_PATTERNS: [u32; 14] = [
        0,
        0x8000_0000,
        1,
        0x8000_0001,
        0x007f_ffff,
        0x0080_0000,
        0x3f80_0000,
        0xbf80_0000,
        0x7f80_0000,
        0xff80_0000,
        0x7fc1_2345,
        0x7f81_2345,
        0xffc5_4321,
        u32::MAX,
    ];

    fn cop1_transfer(format: u32, rt: u32, fs: u32) -> u32 {
        (0x11 << 26) | r(format, rt, fs, 0, 0)
    }

    fn cop1_unary(function: u32, fs: u32, fd: u32) -> u32 {
        (0x11 << 26) | r(0x10, 0, fs, fd, function)
    }

    fn cop1_binary(function: u32, fs: u32, ft: u32, fd: u32) -> u32 {
        (0x11 << 26) | r(0x10, ft, fs, fd, function)
    }

    fn seed_cop1_state(cpu: &mut Cpu) {
        for index in 1..32 {
            seed(cpu, index, 0x1234_5678_0000_0000 | index as u64);
        }
        cpu.fprs = std::array::from_fn(|index| 0x8000_0000 | (index as u32 * 0x0101_0101));
        cpu.fcr31 = 0x0183_c079;
        cpu.fpu_acc = 0x3f40_0001;
        (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
    }

    // Only non-control-transfer instructions use this helper. Verify the whole
    // CPU, including unrelated FPRs, GPR upper halves, status, and branch state.
    fn assert_cop1_retirement(cpu: &mut Cpu, bus: &mut Bus, instruction: u32, mut expected: Cpu) {
        bus.write_u32(cpu.pc(), instruction).unwrap();
        expected.pc = cpu.next_pc;
        expected.next_pc = cpu.next_pc.wrapping_add(4);
        expected.in_delay_slot = false;
        expected.instructions_retired = cpu.instructions_retired.wrapping_add(1);
        cpu.step(bus).unwrap();
        assert_eq!(*cpu, expected, "instruction {instruction:08x}");
    }

    #[test]
    fn initial_state_accessors_and_nop_retirement() {
        let (mut cpu, mut bus) = machine(&[0, 0]);
        assert_eq!(cpu.pc(), ENTRY);
        assert_eq!(cpu.hi(), 0);
        assert_eq!(cpu.lo(), 0);
        assert!(!cpu.in_delay_slot());
        assert_eq!(cpu.instructions_retired(), 0);
        for index in 0..32 {
            assert_eq!(cpu.register(index), Some(0));
        }
        assert_eq!(cpu.register(32), None);
        assert_eq!(cpu.register(usize::MAX), None);
        let original = cpu.clone();
        cpu.step(&mut bus).unwrap();
        assert_ne!(cpu, original);
        assert_eq!(cpu.pc(), ENTRY + 4);
        assert_eq!(cpu.instructions_retired(), 1);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), ENTRY + 8);
        assert_eq!(cpu.instructions_retired(), 2);
        assert_eq!(Cpu::new(u32::MAX - 3).next_pc, 0);
    }

    #[test]
    fn word_shifts_sign_extend_and_variable_counts_are_masked() {
        let cases = [
            (0x00, 0, 0, 0x8000_0001, 0xffff_ffff_8000_0001),
            (0x00, 0, 31, 1, 0xffff_ffff_8000_0000),
            (0x02, 0, 0, 0x8000_0001, 0xffff_ffff_8000_0001),
            (0x02, 0, 1, 0x8000_0001, 0x4000_0000),
            (0x03, 0, 1, 0x8000_0001, 0xffff_ffff_c000_0000),
            (0x03, 0, 31, 0x8000_0001, u64::MAX),
            (0x04, 32, 0, 0x8000_0001, 0xffff_ffff_8000_0001),
            (0x04, 63, 0, 1, 0xffff_ffff_8000_0000),
            (0x06, 33, 0, 0x8000_0001, 0x4000_0000),
            (0x06, 32, 0, 0x8000_0001, 0xffff_ffff_8000_0001),
            (0x07, 63, 0, 0x8000_0001, u64::MAX),
            (0x07, 33, 0, 0x8000_0001, 0xffff_ffff_c000_0000),
        ];
        let (_, mut bus) = machine(&[]);
        for (function, count, sa, value, expected) in cases {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, count);
            seed(&mut cpu, 2, 0x1234_5678_0000_0000 | value);
            seed(&mut cpu, 3, 0xdead_beef);
            let rs = if function >= 4 { 1 } else { 0 };
            bus.write_u32(ENTRY, r(rs, 2, 3, sa, function)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 3, expected);
        }
    }

    #[test]
    fn doubleword_shifts_cover_zero_31_32_63_and_masked_counts() {
        let value = 0x8000_0001_8000_0001;
        let cases = [
            (0x38, 0, 0, value),
            (0x38, 0, 31, 0xc000_0000_8000_0000),
            (0x3a, 0, 31, 0x0000_0001_0000_0003),
            (0x3b, 0, 31, 0xffff_ffff_0000_0003),
            (0x3c, 0, 0, 0x8000_0001_0000_0000),
            (0x3c, 0, 31, 0x8000_0000_0000_0000),
            (0x3e, 0, 0, 0x8000_0001),
            (0x3e, 0, 31, 1),
            (0x3f, 0, 0, 0xffff_ffff_8000_0001),
            (0x3f, 0, 31, u64::MAX),
            (0x14, 64, 0, value),
            (0x14, 127, 0, 0x8000_0000_0000_0000),
            (0x16, 127, 0, 1),
            (0x17, 127, 0, u64::MAX),
            (0x17, 64, 0, value),
        ];
        let (_, mut bus) = machine(&[]);
        for (function, count, sa, expected) in cases {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, count);
            seed(&mut cpu, 2, value);
            seed(&mut cpu, 3, 0);
            let rs = if function < 0x20 { 1 } else { 0 };
            bus.write_u32(ENTRY, r(rs, 2, 3, sa, function)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 3, expected);
        }
    }

    #[test]
    fn register_arithmetic_word_and_doubleword_results() {
        let cases = [
            (0x20, 0x1234_5678_ffff_fffe, 1, u64::MAX),
            (0x21, 0x7fff_ffff, 1, 0xffff_ffff_8000_0000),
            (0x21, 0xffff_ffff, 1, 0),
            (0x22, 0, 1, u64::MAX),
            (0x23, 0x8000_0000, 1, 0x7fff_ffff),
            (0x2c, 0x1_0000_0000, 1, 0x1_0000_0001),
            (0x2d, u64::MAX, 1, 0),
            (0x2e, 0x1_0000_0000, 1, 0xffff_ffff),
            (0x2f, 0, 1, u64::MAX),
        ];
        let (_, mut bus) = machine(&[]);
        for (function, a, b, expected) in cases {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, a);
            seed(&mut cpu, 2, b);
            seed(&mut cpu, 3, 0);
            bus.write_u32(ENTRY, r(1, 2, 3, 0, function)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 3, expected);
        }
    }

    #[test]
    fn immediate_arithmetic_sign_extends_immediate_and_word_results() {
        let cases = [
            (0x08, 0x1234_5678_0000_0000, -1, u64::MAX),
            (0x08, 32768, i16::MIN, 0),
            (0x09, 0x7fff_ffff, 1, 0xffff_ffff_8000_0000),
            (0x09, 0xffff_ffff, 1, 0),
            (0x09, 0, -1, u64::MAX),
            (0x18, 0x1_0000_0000, -1, 0xffff_ffff),
            (0x18, 0, i16::MIN, 0xffff_ffff_ffff_8000),
            (0x19, u64::MAX, 1, 0),
            (0x19, 0, -1, u64::MAX),
        ];
        let (_, mut bus) = machine(&[]);
        for (opcode, source, immediate, expected) in cases {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, source);
            seed(&mut cpu, 2, 0);
            bus.write_u32(ENTRY, i(opcode, 1, 2, immediate)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 2, expected);
        }
    }

    #[test]
    fn overflow_is_precise_even_when_destination_is_zero() {
        let register_cases = [
            (0x20, i32::MAX as u64, 1),
            (0x20, i32::MIN as u64, u64::MAX),
            (0x22, i32::MIN as u64, 1),
            (0x22, i32::MAX as u64, u64::MAX),
            (0x2c, i64::MAX as u64, 1),
            (0x2c, i64::MIN as u64, u64::MAX),
            (0x2e, i64::MIN as u64, 1),
            (0x2e, i64::MAX as u64, u64::MAX),
        ];
        let (_, mut bus) = machine(&[]);
        for (function, a, b) in register_cases {
            for rd in [0, 1, 3] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, a);
                seed(&mut cpu, 2, b);
                seed(&mut cpu, 3, 99);
                bus.write_u32(ENTRY, r(1, 2, rd, 0, function)).unwrap();
                assert_fault(&mut cpu, &mut bus, FaultKind::Overflow);
            }
        }
        for (opcode, a, immediate) in [
            (0x08, i32::MAX as u64, 1),
            (0x08, i32::MIN as u64, -1),
            (0x18, i64::MAX as u64, 1),
            (0x18, i64::MIN as u64, -1),
        ] {
            for rt in [0, 1, 2] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, a);
                bus.write_u32(ENTRY, i(opcode, 1, rt, immediate)).unwrap();
                assert_fault(&mut cpu, &mut bus, FaultKind::Overflow);
            }
        }
    }

    #[test]
    fn logical_register_operations_use_64_bits_and_preserve_upper_half() {
        let a = 0xff00_ff00_0123_4567;
        let b = 0xf0f0_0f0f_ffff_0000;
        let (_, mut bus) = machine(&[]);
        for (function, expected) in [
            (0x24, a & b),
            (0x25, a | b),
            (0x26, a ^ b),
            (0x27, !(a | b)),
        ] {
            for rd in [1, 2, 3] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, a);
                seed(&mut cpu, 2, b);
                seed(&mut cpu, 3, 0);
                bus.write_u32(ENTRY, r(1, 2, rd, 0, function)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, rd as usize, expected);
            }
        }
    }

    #[test]
    fn logical_immediates_zero_extend_but_lui_sign_extends() {
        let (_, mut bus) = machine(&[]);
        for (opcode, expected) in [
            (0x0c, 0x0000_0000_0000_8000),
            (0x0d, 0x1234_5678_ffff_ffff),
            (0x0e, 0x1234_5678_ffff_7fff),
        ] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, 0x1234_5678_ffff_ffff);
            seed(&mut cpu, 2, 0);
            bus.write_u32(ENTRY, i(opcode, 1, 2, i16::MIN)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 2, expected);
        }
        for (immediate, expected) in [
            (0x7fff, 0x7fff_0000),
            (i16::MIN, 0xffff_ffff_8000_0000),
            (-1, 0xffff_ffff_ffff_0000),
        ] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 2, 0);
            bus.write_u32(ENTRY, i(0x0f, 0, 2, immediate)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 2, expected);
        }
    }

    #[test]
    fn comparisons_are_64_bit_not_word_or_quadword() {
        let (_, mut bus) = machine(&[]);
        for (a, b, signed, unsigned) in [
            (u64::MAX, 0, 1, 0),
            (0x1_0000_0000, 1, 0, 0),
            (0x8000_0000, 0, 0, 0),
            (i64::MIN as u64, i64::MAX as u64, 1, 0),
            (4, 5, 1, 1),
            (5, 5, 0, 0),
        ] {
            for (function, expected) in [(0x2a, signed), (0x2b, unsigned)] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, a);
                cpu.registers[2] = u128::from(b);
                seed(&mut cpu, 3, 88);
                bus.write_u32(ENTRY, r(1, 2, 3, 0, function)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, 3, expected);
            }
        }
        for (opcode, a, immediate, expected) in [
            (0x0a, u64::MAX, 0, 1),
            (0x0a, 0x1_0000_0000, 1, 0),
            (0x0a, 0x8000_0000, 0, 0),
            (0x0a, 0, -1, 0),
            (0x0b, 0x1_0000_0000, -1, 1),
            (0x0b, u64::MAX, -1, 0),
            (0x0b, 0, i16::MIN, 1),
            (0x0b, u64::MAX, 1, 0),
        ] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, a);
            seed(&mut cpu, 2, 55);
            bus.write_u32(ENTRY, i(opcode, 1, 2, immediate)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_scalar(&cpu, 2, expected);
        }
    }

    #[test]
    fn conditional_moves_test_only_low_64_and_handle_aliases() {
        let (_, mut bus) = machine(&[]);
        for function in [0x0a, 0x0b] {
            for condition in [0, 1, 0x1_0000_0000] {
                for rd in [1, 2, 3] {
                    let mut cpu = Cpu::new(ENTRY);
                    seed(&mut cpu, 1, 0x8765_4321_1234_5678);
                    seed(&mut cpu, 2, condition);
                    seed(&mut cpu, 3, 123);
                    let old = cpu.register(rd as usize).unwrap() as u64;
                    bus.write_u32(ENTRY, r(1, 2, rd, 0, function)).unwrap();
                    cpu.step(&mut bus).unwrap();
                    let moved = (condition == 0) == (function == 0x0a);
                    assert_scalar(
                        &cpu,
                        rd as usize,
                        if moved { 0x8765_4321_1234_5678 } else { old },
                    );
                }
            }
        }
    }

    #[test]
    fn zero_register_ignores_scalar_results_but_instructions_retire() {
        let instructions = [
            i(0x0f, 0, 0, -1),
            i(0x09, 0, 0, -1),
            i(0x19, 0, 0, -1),
            r(0, 0, 0, 0, 0x27),
            r(1, 0, 0, 0, 0x0a),
            r(0, 0, 0, 0, 0x10),
            r(0, 0, 0, 0, 0x12),
            r(1, 1, 0, 0, 0x18),
        ];
        let (mut cpu, mut bus) = machine(&instructions);
        seed(&mut cpu, 1, 5);
        cpu.hi = u64::MAX;
        cpu.lo = u64::MAX;
        for _ in instructions {
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.register(0), Some(0));
        }
        assert_eq!(cpu.lo(), 25);
        assert_eq!(cpu.instructions_retired(), instructions.len() as u64);
    }

    #[test]
    fn hilo_moves_transfer_all_64_bits_and_preserve_destination_upper() {
        let (mut cpu, mut bus) = machine(&[
            r(1, 0, 0, 0, 0x11),
            r(2, 0, 0, 0, 0x13),
            r(0, 0, 3, 0, 0x10),
            r(0, 0, 4, 0, 0x12),
        ]);
        seed(&mut cpu, 1, 0x0123_4567_89ab_cdef);
        seed(&mut cpu, 2, 0xfedc_ba98_7654_3210);
        seed(&mut cpu, 3, 0);
        seed(&mut cpu, 4, 0);
        for _ in 0..4 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.hi(), 0x0123_4567_89ab_cdef);
        assert_eq!(cpu.lo(), 0xfedc_ba98_7654_3210);
        assert_scalar(&cpu, 3, cpu.hi());
        assert_scalar(&cpu, 4, cpu.lo());
    }

    #[test]
    fn multiply_uses_words_sign_extends_hilo_and_writes_ee_rd() {
        let cases = [
            (0x18, 0xffff_fffe, 3, u64::MAX, 0xffff_ffff_ffff_fffa),
            (0x18, 0x8000_0000, 2, u64::MAX, 0),
            (0x18, 0x8000_0000, 0x8000_0000, 0x4000_0000, 0),
            (0x19, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff_ffff_fffe, 1),
            (0x19, 0x8000_0000, 1, 0, 0xffff_ffff_8000_0000),
            (0x19, 0, 0xffff_ffff, 0, 0),
        ];
        let (_, mut bus) = machine(&[]);
        for (function, a, b, hi, lo) in cases {
            for rd in [0, 1, 2, 3] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, 0x1234_5678_0000_0000 | a);
                seed(&mut cpu, 2, 0xfedc_ba98_0000_0000 | b);
                seed(&mut cpu, 3, 0);
                bus.write_u32(ENTRY, r(1, 2, rd, 0, function)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.hi(), hi);
                assert_eq!(cpu.lo(), lo);
                if rd != 0 {
                    assert_scalar(&cpu, rd as usize, lo);
                }
                assert_eq!(cpu.register(0), Some(0));
            }
        }
    }

    #[test]
    fn signed_division_edges_do_not_trap_or_panic() {
        let cases = [
            (7i32, 3i32, 2i32, 1i32),
            (-7, 3, -2, -1),
            (7, -3, -2, 1),
            (-7, -3, 2, -1),
            (i32::MIN, -1, i32::MIN, 0),
            (i32::MIN, 1, i32::MIN, 0),
            (0, 0, -1, 0),
            (7, 0, -1, 7),
            (-7, 0, 1, -7),
            (i32::MIN, 0, 1, i32::MIN),
        ];
        let (_, mut bus) = machine(&[r(1, 2, 0, 0, 0x1a)]);
        for (a, b, quotient, remainder) in cases {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, 0x1234_5678_0000_0000 | u64::from(a as u32));
            seed(&mut cpu, 2, 0x8765_4321_0000_0000 | u64::from(b as u32));
            let registers = cpu.registers;
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.lo(), quotient as i64 as u64);
            assert_eq!(cpu.hi(), remainder as i64 as u64);
            assert_eq!(cpu.registers, registers);
        }
    }

    #[test]
    fn unsigned_division_including_zero_sign_extends_both_results() {
        let cases = [
            (7, 3, 2, 1),
            (0xffff_ffff, 1, u64::MAX, 0),
            (0x8000_0000, 0xffff_ffff, 0, 0xffff_ffff_8000_0000),
            (0, 0, u64::MAX, 0),
            (0x8000_0000, 0, u64::MAX, 0xffff_ffff_8000_0000),
            (0xffff_ffff, 0, u64::MAX, u64::MAX),
        ];
        let (_, mut bus) = machine(&[r(1, 2, 0, 0, 0x1b)]);
        for (a, b, quotient, remainder) in cases {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, 0x1234_5678_0000_0000 | a);
            seed(&mut cpu, 2, 0x8765_4321_0000_0000 | b);
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.lo(), quotient);
            assert_eq!(cpu.hi(), remainder);
        }
    }

    #[test]
    fn equality_branches_normal_and_likely_use_64_bits() {
        let (_, mut bus) = machine(&[0, i(0x09, 0, 3, 7), 0, 0]);
        for opcode in [0x04, 0x05, 0x14, 0x15] {
            for (a, b, equal) in [(5, 5u64, true), (0, 0x1_0000_0000, false)] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, a);
                cpu.registers[2] = u128::from(b);
                let taken = equal == (opcode & 1 == 0);
                let annulled = !taken && opcode & 0x10 != 0;
                bus.write_u32(ENTRY, i(opcode, 1, 2, 2)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.instructions_retired(), 1);
                assert_eq!(cpu.pc(), ENTRY + if annulled { 8 } else { 4 });
                assert_eq!(cpu.in_delay_slot(), !annulled);
                assert_eq!(cpu.register(3), Some(0));
                if !annulled {
                    cpu.step(&mut bus).unwrap();
                    assert_eq!(cpu.register(3), Some(7));
                    assert_eq!(cpu.pc(), ENTRY + if taken { 12 } else { 8 });
                    assert!(!cpu.in_delay_slot());
                    assert_eq!(cpu.instructions_retired(), 2);
                }
            }
        }
    }

    #[test]
    fn signed_zero_branches_cover_negative_zero_positive_and_likely() {
        let (_, mut bus) = machine(&[0, 0, 0, 0]);
        for opcode in [0x06, 0x07, 0x16, 0x17] {
            for value in [i64::MIN, -1, 0, 1, 0x8000_0000, 0x1_0000_0000] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, value as u64);
                let taken = if opcode & 1 == 0 {
                    value <= 0
                } else {
                    value > 0
                };
                let annulled = !taken && opcode & 0x10 != 0;
                bus.write_u32(ENTRY, i(opcode, 1, 0, 2)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.in_delay_slot(), !annulled);
                if !annulled {
                    assert_eq!(cpu.pc(), ENTRY + 4);
                    cpu.step(&mut bus).unwrap();
                }
                assert_eq!(cpu.pc(), ENTRY + if taken { 12 } else { 8 });
                assert!(!cpu.in_delay_slot());
            }
        }
    }

    #[test]
    fn all_regimm_branches_and_zero_extended_links_including_untaken_likely() {
        let (_, mut bus) = machine(&[0, i(0x19, 31, 2, 0), 0, 0]);
        for entry in [ENTRY, 0x8000_1000, 0xa000_1000] {
            for rt in [0x00, 0x01, 0x02, 0x03, 0x10, 0x11, 0x12, 0x13] {
                for value in [i64::MIN, -1, 0, 0x8000_0000, 0x1_0000_0000] {
                    let mut cpu = Cpu::new(entry);
                    seed(&mut cpu, 1, value as u64);
                    seed(&mut cpu, 2, u64::MAX);
                    seed(&mut cpu, 31, 77);
                    let taken = (value < 0) == (rt & 1 == 0);
                    let annulled = !taken && rt & 2 != 0;
                    let linked = rt & 0x10 != 0;
                    let link = if linked { u64::from(entry + 8) } else { 77 };
                    bus.write_u32(entry, i(0x01, 1, rt, 2)).unwrap();
                    cpu.step(&mut bus).unwrap();
                    assert_scalar(&cpu, 31, link);
                    assert_scalar(&cpu, 2, u64::MAX);
                    assert_eq!(cpu.pc(), entry + if annulled { 8 } else { 4 });
                    assert_eq!(cpu.in_delay_slot(), !annulled);
                    assert_eq!(cpu.instructions_retired(), 1);
                    if !annulled {
                        cpu.step(&mut bus).unwrap();
                        assert_scalar(&cpu, 2, link);
                        assert_eq!(cpu.instructions_retired(), 2);
                    }
                    assert_scalar(&cpu, 31, link);
                    assert_eq!(cpu.pc(), entry + if taken { 12 } else { 8 });
                    assert!(!cpu.in_delay_slot());
                }
            }
        }
    }

    #[test]
    fn regimm_link_reads_original_ra_before_writing_it() {
        let (mut cpu, mut bus) = machine(&[i(0x01, 31, 0x10, 2), 0, 0, 0]);
        seed(&mut cpu, 31, u64::MAX);
        cpu.step(&mut bus).unwrap();
        assert_scalar(&cpu, 31, u64::from(ENTRY + 8));
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), ENTRY + 12);
    }

    #[test]
    fn negative_branch_offset_loops_and_slot_changes_do_not_change_decision() {
        let (mut cpu, mut bus) = machine(&[i(0x04, 1, 0, -1), i(0x09, 0, 1, 1)]);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), ENTRY);
        assert_eq!(cpu.register(1), Some(1));
        cpu.step(&mut bus).unwrap();
        assert!(
            cpu.in_delay_slot(),
            "untaken ordinary branches still have a slot"
        );
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), ENTRY + 8);
        assert_eq!(cpu.instructions_retired(), 4);
    }

    #[test]
    fn annulled_likely_slot_is_neither_executed_nor_fetched() {
        for slot in [
            0x4400_0000,
            (0xabcde << 6) | 0x0c,
            i(0x2b, 0, 0, 1),
            j(0x03, DATA),
            r(0, 0, 0, 0, 0x0f),
            r(0, 0, 0, 16, 0x0f),
        ] {
            let (mut cpu, mut bus) = machine(&[i(0x15, 0, 0, 2), slot, 0]);
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.pc(), ENTRY + 8);
            assert!(!cpu.in_delay_slot());
            assert_eq!(cpu.register(31), Some(0));
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.instructions_retired(), 2);
        }
        let (_, mut bus) = machine(&[]);
        let end = 0x01ff_fffc;
        bus.write_u32(end, i(0x15, 0, 0, 0)).unwrap();
        let mut cpu = Cpu::new(end);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), end + 8);
        assert_fault(
            &mut cpu,
            &mut bus,
            FaultKind::Memory(BusError::Unmapped {
                address: end + 8,
                size: 4,
            }),
        );
    }

    #[test]
    fn absolute_jumps_use_pc_region_and_jal_links_before_slot() {
        let (_, mut bus) = machine(&[0, i(0x19, 31, 2, 0)]);
        for opcode in [0x02, 0x03] {
            for entry in [ENTRY, 0x8000_1000, 0xa000_1000] {
                let mut cpu = Cpu::new(entry);
                seed(&mut cpu, 31, 123);
                seed(&mut cpu, 2, u64::MAX);
                bus.write_u32(entry, j(opcode, 0x3000)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.pc(), entry + 4);
                assert!(cpu.in_delay_slot());
                let link = if opcode == 0x03 {
                    u64::from(entry + 8)
                } else {
                    123
                };
                assert_scalar(&cpu, 31, link);
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, 2, link);
                assert_eq!(cpu.pc(), (entry & 0xf000_0000) | 0x3000);
                assert!(!cpu.in_delay_slot());
            }
        }
    }

    #[test]
    fn jr_and_jalr_preserve_target_with_aliasing_and_allow_zero_link() {
        let (_, mut bus) = machine(&[0, i(0x09, 0, 1, 99)]);
        for (function, rd) in [(0x08, 0), (0x09, 0), (0x09, 1), (0x09, 31)] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, 0x1234_5678_0000_3000);
            seed(&mut cpu, 31, 77);
            bus.write_u32(ENTRY, r(1, 0, rd, 0, function)).unwrap();
            cpu.step(&mut bus).unwrap();
            if rd != 0 {
                assert_scalar(&cpu, rd as usize, u64::from(ENTRY + 8));
            }
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.pc(), 0x3000);
            assert_scalar(&cpu, 1, 99);
            assert_eq!(cpu.register(0), Some(0));
        }
    }

    #[test]
    fn jalr_alias_link_is_visible_in_slot_and_can_be_overwritten_there() {
        let (mut cpu, mut bus) = machine(&[r(1, 0, 1, 0, 0x09), i(0x19, 1, 1, 5)]);
        seed(&mut cpu, 1, DATA as u64);
        cpu.step(&mut bus).unwrap();
        assert_scalar(&cpu, 1, (ENTRY + 8) as u64);
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), DATA);
        assert_scalar(&cpu, 1, (ENTRY + 13) as u64);
    }

    #[test]
    fn jalr_zero_extended_links_preserve_upper_bits_and_are_visible_in_slot() {
        let (_, mut bus) = machine(&[]);
        let target = 0xa000_3000u32;
        for entry in [ENTRY, 0x8000_1000, 0xa000_1000] {
            for rd in [1, 2, 31] {
                let mut cpu = Cpu::new(entry);
                seed(&mut cpu, 1, 0x1234_5678_0000_0000 | u64::from(target));
                if rd != 1 {
                    seed(&mut cpu, rd as usize, u64::MAX);
                }
                seed(&mut cpu, 3, u64::MAX);
                bus.write_u32(entry, r(1, 0, rd, 0, 0x09)).unwrap();
                bus.write_u32(entry + 4, i(0x19, rd, 3, 0)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, rd as usize, u64::from(entry + 8));
                assert_scalar(&cpu, 3, u64::MAX);
                assert_eq!(cpu.pc(), entry + 4);
                assert!(cpu.in_delay_slot());
                assert_eq!(cpu.instructions_retired(), 1);
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, rd as usize, u64::from(entry + 8));
                assert_scalar(&cpu, 3, u64::from(entry + 8));
                assert_eq!(cpu.pc(), target);
                assert!(!cpu.in_delay_slot());
                assert_eq!(cpu.instructions_retired(), 2);
            }
        }
    }

    #[test]
    fn unaligned_jump_target_faults_on_fetch_not_by_masking_or_early_trap() {
        let (mut cpu, mut bus) = machine(&[r(1, 0, 0, 0, 0x08), i(0x09, 0, 2, 9)]);
        seed(&mut cpu, 1, (DATA + 1) as u64);
        cpu.step(&mut bus).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.register(2), Some(9));
        assert_eq!(cpu.pc(), DATA + 1);
        assert!(!cpu.in_delay_slot());
        assert_eq!(cpu.instructions_retired(), 2);
        let fault = assert_fault(
            &mut cpu,
            &mut bus,
            FaultKind::Memory(BusError::Unaligned {
                address: DATA + 1,
                alignment: 4,
            }),
        );
        assert_eq!(fault.instruction, None);
    }

    #[test]
    fn every_supported_control_transfer_in_a_slot_faults_before_link_or_annul() {
        let mut branches = vec![
            j(0x02, DATA),
            j(0x03, DATA),
            r(1, 0, 0, 0, 0x08),
            r(1, 0, 1, 0, 0x09),
        ];
        for opcode in [0x04, 0x05, 0x06, 0x07, 0x14, 0x15, 0x16, 0x17] {
            branches.push(i(opcode, 0, 0, 2));
        }
        for rt in [0x00, 0x01, 0x02, 0x03, 0x10, 0x11, 0x12, 0x13] {
            branches.push(i(0x01, 0, rt, 2));
        }
        let (_, mut bus) = machine(&[]);
        for first in [i(0x04, 0, 0, 4), i(0x05, 0, 0, 4)] {
            for slot in &branches {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, DATA as u64);
                seed(&mut cpu, 31, 77);
                bus.write_u32(ENTRY, first).unwrap();
                bus.write_u32(ENTRY + 4, *slot).unwrap();
                cpu.step(&mut bus).unwrap();
                let fault = assert_fault(&mut cpu, &mut bus, FaultKind::BranchInDelaySlot);
                assert!(fault.in_delay_slot);
                assert_eq!(cpu.instructions_retired(), 1);
                assert_scalar(&cpu, 31, 77);
            }
        }
    }

    #[test]
    fn faulting_delay_slot_can_be_retried_without_losing_pending_target() {
        let (mut cpu, mut bus) = machine(&[j(0x03, DATA), i(0x08, 1, 1, 1)]);
        seed(&mut cpu, 1, i32::MAX as u64);
        cpu.step(&mut bus).unwrap();
        let fault = assert_fault(&mut cpu, &mut bus, FaultKind::Overflow);
        assert_eq!(fault.pc, ENTRY + 4);
        assert!(fault.in_delay_slot);
        assert_eq!(cpu.register(31), Some((ENTRY + 8) as u128));
        bus.write_u32(ENTRY + 4, i(0x09, 0, 2, 42)).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.pc(), DATA);
        assert_eq!(cpu.register(2), Some(42));
        assert_eq!(cpu.instructions_retired(), 2);
        assert!(!cpu.in_delay_slot());
    }

    #[test]
    fn instruction_fetch_fault_in_delay_slot_preserves_branch_state() {
        let (_, mut bus) = machine(&[]);
        let entry = 0x01ff_fffc;
        bus.write_u32(entry, j(0x03, DATA)).unwrap();
        let mut cpu = Cpu::new(entry);
        cpu.step(&mut bus).unwrap();
        assert!(cpu.in_delay_slot());
        assert_eq!(cpu.register(31), Some((entry + 8) as u128));
        let fault = assert_fault(
            &mut cpu,
            &mut bus,
            FaultKind::Memory(BusError::Unmapped {
                address: entry + 4,
                size: 4,
            }),
        );
        assert_eq!(fault.instruction, None);
        assert!(fault.in_delay_slot);
    }

    #[test]
    fn loads_sign_or_zero_extend_and_preserve_upper_half() {
        let (_, mut bus) = machine(&[]);
        bus.write_u64(DATA, 0xfedc_ba98_8000_8080).unwrap();
        for (opcode, expected) in [
            (0x20, 0xffff_ffff_ffff_ff80),
            (0x24, 0x80),
            (0x21, 0xffff_ffff_ffff_8080),
            (0x25, 0x8080),
            (0x23, 0xffff_ffff_8000_8080),
            (0x27, 0x8000_8080),
            (0x37, 0xfedc_ba98_8000_8080),
        ] {
            for rt in [1, 2] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, 0x1234_5678_0000_0000 | (DATA + 16) as u64);
                seed(&mut cpu, 2, 0);
                bus.write_u32(ENTRY, i(opcode, 1, rt, -16)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, rt as usize, expected);
            }
        }
    }

    #[test]
    fn stores_write_only_selected_width_in_little_endian_order() {
        let (_, mut bus) = machine(&[]);
        for (opcode, size) in [(0x28, 1), (0x29, 2), (0x2b, 4), (0x3f, 8)] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, (DATA + 16) as u64);
            seed(&mut cpu, 2, 0x8877_6655_4433_2211);
            bus.write_u128(DATA, u128::MAX).unwrap();
            bus.write_u32(ENTRY, i(opcode, 1, 2, -16)).unwrap();
            let registers = cpu.registers;
            cpu.step(&mut bus).unwrap();
            for offset in 0..16 {
                let expected = if offset < size {
                    0x11 * (offset + 1) as u8
                } else {
                    0xff
                };
                assert_eq!(bus.read_u8(DATA + offset).unwrap(), expected);
            }
            assert_eq!(cpu.registers, registers);
        }
    }

    #[test]
    fn quadword_loads_replace_all_bits_and_mask_after_signed_offset_addition() {
        let (_, mut bus) = machine(&[]);
        let value = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        for aligned in [DATA, 0x8000_2000, 0xa000_2000, 0x7000_0020] {
            bus.write_u128(aligned - 16, !value).unwrap();
            bus.write_u128(aligned, value).unwrap();
            bus.write_u128(aligned + 16, value.rotate_left(64)).unwrap();
            for offset in [i16::MIN, -17, -1, 0, 1, 17, i16::MAX] {
                for low_bits in 0..16 {
                    let base = aligned
                        .wrapping_add(low_bits)
                        .wrapping_sub(offset as i32 as u32);
                    for rt in [0, 1, 2] {
                        let mut cpu = Cpu::new(ENTRY);
                        seed(&mut cpu, 1, 0xa5a5_5a5a_0000_0000 | u64::from(base));
                        seed(&mut cpu, 2, u64::MAX);
                        let mut expected = cpu.registers;
                        if rt != 0 {
                            expected[rt as usize] = value;
                        }
                        bus.write_u32(ENTRY, i(0x1e, 1, rt, offset)).unwrap();
                        cpu.step(&mut bus).unwrap();
                        assert_eq!(cpu.registers, expected);
                        assert_eq!(cpu.pc(), ENTRY + 4);
                        assert_eq!(cpu.instructions_retired(), 1);
                    }
                }
            }
            assert_eq!(bus.read_u128(aligned - 16).unwrap(), !value);
            assert_eq!(bus.read_u128(aligned).unwrap(), value);
            assert_eq!(bus.read_u128(aligned + 16).unwrap(), value.rotate_left(64));
        }
    }

    #[test]
    fn quadword_stores_mask_addresses_and_write_exactly_16_bytes() {
        let (_, mut bus) = machine(&[]);
        for aligned in [DATA, 0x8000_2000, 0xa000_2000, 0x7000_0020] {
            for offset in [i16::MIN, -17, -1, 0, 1, 17, i16::MAX] {
                for low_bits in 0..16 {
                    let base = aligned
                        .wrapping_add(low_bits)
                        .wrapping_sub(offset as i32 as u32);
                    for rt in [0, 1, 2] {
                        let mut cpu = Cpu::new(ENTRY);
                        seed(&mut cpu, 1, 0xa5a5_5a5a_0000_0000 | u64::from(base));
                        cpu.registers[2] = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
                        let registers = cpu.registers;
                        let value = registers[rt as usize];
                        bus.write_u128(aligned - 16, UPPER).unwrap();
                        bus.write_u128(aligned, !value).unwrap();
                        bus.write_u128(aligned + 16, u128::MAX).unwrap();
                        bus.write_u32(ENTRY, i(0x1f, 1, rt, offset)).unwrap();
                        cpu.step(&mut bus).unwrap();
                        assert_eq!(bus.read_bytes(aligned, 16).unwrap(), &value.to_le_bytes());
                        assert_eq!(bus.read_u128(aligned - 16).unwrap(), UPPER);
                        assert_eq!(bus.read_u128(aligned + 16).unwrap(), u128::MAX);
                        assert_eq!(cpu.registers, registers);
                        assert_eq!(cpu.pc(), ENTRY + 4);
                        assert_eq!(cpu.instructions_retired(), 1);
                    }
                }
            }
        }
    }

    #[test]
    fn quadword_addresses_wrap_before_masking_and_ram_aliases_share_data() {
        let (mut cpu, mut bus) = machine(&[i(0x1f, 1, 2, 15), i(0x1e, 3, 4, 7), i(0x1e, 5, 6, -1)]);
        let value = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        seed(&mut cpu, 1, 0x1234_5678_ffff_fff8);
        cpu.registers[2] = value;
        seed(&mut cpu, 3, 0x8000_0000);
        seed(&mut cpu, 4, u64::MAX);
        seed(&mut cpu, 5, 0xa000_0010);
        seed(&mut cpu, 6, u64::MAX);
        for _ in 0..3 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(bus.read_u128(0).unwrap(), value);
        assert_eq!(cpu.register(4), Some(value));
        assert_eq!(cpu.register(6), Some(value));
        assert_eq!(cpu.register(0), Some(0));
        assert_eq!(cpu.instructions_retired(), 3);
    }

    #[test]
    fn quadword_accesses_at_region_ends_align_down_before_translation() {
        let (_, mut bus) = machine(&[]);
        let value = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
        for end in [0x0200_0000, 0x8200_0000, 0xa200_0000, 0x7000_4000] {
            bus.write_u128(end - 32, UPPER).unwrap();
            for offset in -16..0 {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, u64::from(end));
                cpu.registers[2] = value;
                seed(&mut cpu, 3, u64::MAX);
                bus.write_u128(end - 16, !value).unwrap();
                bus.write_u32(ENTRY, i(0x1f, 1, 2, offset)).unwrap();
                bus.write_u32(ENTRY + 4, i(0x1e, 1, 3, offset)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(bus.read_u128(end - 16).unwrap(), value);
                assert_eq!(bus.read_u128(end - 32).unwrap(), UPPER);
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.register(3), Some(value));
                assert_eq!(cpu.pc(), ENTRY + 8);
                assert_eq!(cpu.instructions_retired(), 2);
            }
        }
    }

    #[test]
    fn quadword_faults_report_masked_addresses_and_preserve_cpu_and_entire_bus() {
        use crate::bus::{RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};

        let (_, mut bus) = machine(&[]);
        for address in [
            DATA,
            RAM_SIZE as u32 - 16,
            SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32 - 16,
        ] {
            bus.write_u128(address, UPPER | 123).unwrap();
        }
        for opcode in [0x1e, 0x1f] {
            for rt in [0, 1, 2] {
                for branch in [None, Some(0x04), Some(0x05)] {
                    let instruction = i(opcode, 1, rt, -1);
                    bus.write_u32(ENTRY, branch.map_or(instruction, |op| i(op, 0, 0, 3)))
                        .unwrap();
                    bus.write_u32(ENTRY + 4, instruction).unwrap();
                    let ram_before = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
                    let scratchpad_before = bus
                        .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                        .unwrap()
                        .to_vec();
                    for (base, address) in [
                        (0x0200_0010u32, 0x0200_0000),
                        (0x8200_0002, 0x8200_0000),
                        (0xa200_0010, 0xa200_0000),
                        (0x7000_4008, 0x7000_4000),
                        (0x1000_0008, 0x1000_0000),
                        (0, 0xffff_fff0),
                    ] {
                        let mut cpu = Cpu::new(ENTRY);
                        seed(&mut cpu, 1, 0x1234_5678_0000_0000 | u64::from(base));
                        seed(&mut cpu, 2, u64::MAX);
                        if branch.is_some() {
                            cpu.step(&mut bus).unwrap();
                        }
                        let fault = assert_fault(
                            &mut cpu,
                            &mut bus,
                            FaultKind::Memory(BusError::Unmapped { address, size: 16 }),
                        );
                        assert_eq!(fault.instruction, Some(instruction));
                        assert_eq!(fault.in_delay_slot, branch.is_some());
                        assert_eq!(cpu.instructions_retired(), u64::from(branch.is_some()));
                    }
                    assert!(
                        bus.read_bytes(0, RAM_SIZE).unwrap() == ram_before.as_slice(),
                        "faulting quadword accesses must not change RAM"
                    );
                    assert!(
                        bus.read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE).unwrap()
                            == scratchpad_before.as_slice(),
                        "faulting quadword accesses must not change scratchpad"
                    );
                }
            }
        }
    }

    #[test]
    fn memory_uses_wrapping_32_bit_addresses_and_bus_aliases() {
        let (mut cpu, mut bus) = machine(&[i(0x2b, 1, 2, 8), i(0x23, 3, 4, 0), i(0x23, 5, 6, 0)]);
        seed(&mut cpu, 1, 0x1234_5678_ffff_fffc);
        seed(&mut cpu, 2, 0x8000_0001);
        seed(&mut cpu, 3, 0x8000_0004);
        seed(&mut cpu, 4, 0);
        seed(&mut cpu, 5, 0xa000_0004);
        seed(&mut cpu, 6, 0);
        for _ in 0..3 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(bus.read_u32(4).unwrap(), 0x8000_0001);
        assert_scalar(&cpu, 4, 0xffff_ffff_8000_0001);
        assert_scalar(&cpu, 6, 0xffff_ffff_8000_0001);
    }

    #[test]
    fn scratchpad_load_store_and_zero_store() {
        let (mut cpu, mut bus) =
            machine(&[i(0x3f, 1, 2, -8), i(0x37, 1, 3, -8), i(0x3f, 1, 0, -8)]);
        seed(&mut cpu, 1, 0x7000_0010);
        seed(&mut cpu, 2, 0x0123_4567_89ab_cdef);
        seed(&mut cpu, 3, 0);
        cpu.step(&mut bus).unwrap();
        assert_eq!(bus.read_u64(0x7000_0008).unwrap(), 0x0123_4567_89ab_cdef);
        cpu.step(&mut bus).unwrap();
        assert_scalar(&cpu, 3, 0x0123_4567_89ab_cdef);
        cpu.step(&mut bus).unwrap();
        assert_eq!(bus.read_u64(0x7000_0008).unwrap(), 0);
    }

    #[test]
    fn successful_loads_to_zero_discard_only_result() {
        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, u128::MAX).unwrap();
        for opcode in [0x1e, 0x20, 0x21, 0x23, 0x24, 0x25, 0x27, 0x37] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, DATA as u64);
            bus.write_u32(ENTRY, i(opcode, 1, 0, 0)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.register(0), Some(0));
            assert_eq!(cpu.instructions_retired(), 1);
        }
    }

    #[test]
    fn unmapped_loads_to_zero_still_fault_for_every_width() {
        let (_, mut bus) = machine(&[]);
        for (opcode, size) in [
            (0x1e, 16),
            (0x20, 1),
            (0x24, 1),
            (0x21, 2),
            (0x25, 2),
            (0x23, 4),
            (0x27, 4),
            (0x37, 8),
        ] {
            for address in [0x0200_0000, 0x1000_0000, 0x7000_4000] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, address as u64);
                bus.write_u32(ENTRY, i(opcode, 1, 0, 0)).unwrap();
                assert_fault(
                    &mut cpu,
                    &mut bus,
                    FaultKind::Memory(BusError::Unmapped { address, size }),
                );
            }
        }
    }

    #[test]
    fn unaligned_loads_fault_without_changing_destination_even_zero() {
        let (_, mut bus) = machine(&[]);
        for (opcode, alignment) in [(0x21, 2), (0x25, 2), (0x23, 4), (0x27, 4), (0x37, 8)] {
            for rt in [0, 2] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, DATA as u64);
                seed(&mut cpu, 2, 42);
                bus.write_u32(ENTRY, i(opcode, 1, rt, 1)).unwrap();
                assert_fault(
                    &mut cpu,
                    &mut bus,
                    FaultKind::Memory(BusError::Unaligned {
                        address: DATA + 1,
                        alignment,
                    }),
                );
            }
        }
    }

    #[test]
    fn faulting_stores_are_atomic_including_across_ram_and_scratchpad_ends() {
        let (_, mut bus) = machine(&[]);
        for (opcode, size) in [(0x28, 1), (0x29, 2), (0x2b, 4), (0x3f, 8)] {
            for end in [0x0200_0000, 0x7000_4000] {
                let sentinel = 0x1234_5678_9abc_def0_fedc_ba98_7654_3210;
                bus.write_u128(end - 16, sentinel).unwrap();
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, end as u64);
                seed(&mut cpu, 2, u64::MAX);
                bus.write_u32(ENTRY, i(opcode, 1, 2, 0)).unwrap();
                assert_fault(
                    &mut cpu,
                    &mut bus,
                    FaultKind::Memory(BusError::Unmapped { address: end, size }),
                );
                assert_eq!(bus.read_u128(end - 16).unwrap(), sentinel);
                if size > 1 {
                    bus.write_u32(ENTRY, i(opcode, 1, 2, -1)).unwrap();
                    assert_fault(
                        &mut cpu,
                        &mut bus,
                        FaultKind::Memory(BusError::Unaligned {
                            address: end - 1,
                            alignment: size,
                        }),
                    );
                    assert_eq!(bus.read_u128(end - 16).unwrap(), sentinel);
                }
            }
        }
    }

    #[test]
    fn memory_fault_in_slot_preserves_cpu_and_memory_then_retry_stores_once() {
        let (mut cpu, mut bus) = machine(&[i(0x04, 0, 0, 3), i(0x2b, 1, 2, 1)]);
        seed(&mut cpu, 1, DATA as u64);
        seed(&mut cpu, 2, 0x1234_5678);
        bus.write_u128(DATA, u128::MAX).unwrap();
        cpu.step(&mut bus).unwrap();
        let fault = assert_fault(
            &mut cpu,
            &mut bus,
            FaultKind::Memory(BusError::Unaligned {
                address: DATA + 1,
                alignment: 4,
            }),
        );
        assert!(fault.in_delay_slot);
        assert_eq!(bus.read_u128(DATA).unwrap(), u128::MAX);
        bus.write_u32(ENTRY + 4, i(0x2b, 1, 2, 0)).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(bus.read_u32(DATA).unwrap(), 0x1234_5678);
        assert_eq!(cpu.pc(), ENTRY + 16);
        assert_eq!(cpu.instructions_retired(), 2);
    }

    #[test]
    fn syscall_and_break_report_full_code_and_precise_slot_context() {
        let (_, mut bus) = machine(&[]);
        for code in [0, 1, 0xabcde, 0xfffff] {
            for (function, kind) in [
                (0x0c, FaultKind::Syscall { code }),
                (0x0d, FaultKind::Breakpoint { code }),
            ] {
                for in_slot in [false, true] {
                    let mut cpu = Cpu::new(ENTRY);
                    let instruction = (code << 6) | function;
                    if in_slot {
                        bus.write_u32(ENTRY, j(0x03, DATA)).unwrap();
                        bus.write_u32(ENTRY + 4, instruction).unwrap();
                        cpu.step(&mut bus).unwrap();
                    } else {
                        bus.write_u32(ENTRY, instruction).unwrap();
                    }
                    let fault = assert_fault(&mut cpu, &mut bus, kind);
                    assert_eq!(fault.in_delay_slot, in_slot);
                    assert_eq!(fault.instruction, Some(instruction));
                    assert_eq!(cpu.instructions_retired(), u64::from(in_slot));
                }
            }
        }
    }

    // Assert the entire staged CPU result, not just rd: packed data operations
    // must not accidentally alter either accumulator bank or SA.
    fn assert_packed_step(
        bus: &mut Bus,
        instruction: u32,
        inputs: [u128; 2],
        sa: u32,
        value: u128,
    ) {
        let mut cpu = Cpu::new(ENTRY);
        cpu.registers[1] = inputs[0];
        cpu.registers[2] = inputs[1];
        cpu.registers[3] = UPPER | 42;
        (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, sa);
        let mut expected = cpu.clone();
        let rd = ((instruction >> 11) & 31) as usize;
        if rd != 0 {
            expected.registers[rd] = value;
        }
        expected.pc = ENTRY + 4;
        expected.next_pc = ENTRY + 8;
        expected.instructions_retired = 1;
        bus.write_u32(ENTRY, instruction).unwrap();
        cpu.step(bus).unwrap();
        assert_eq!(cpu, expected, "instruction {instruction:08x}");
    }

    // Byte-based test packing keeps the oracle independent of the production
    // lane extraction/masking and exercises all 128 bits.
    fn test_lane_values(value: u128, bits: u32) -> Vec<u32> {
        value
            .to_le_bytes()
            .chunks_exact((bits / 8) as usize)
            .map(|lane| {
                let mut bytes = [0; 4];
                bytes[..lane.len()].copy_from_slice(lane);
                u32::from_le_bytes(bytes)
            })
            .collect()
    }

    fn test_pack_lanes(values: &[u32], bits: u32) -> u128 {
        assert_eq!(values.len(), (128 / bits) as usize);
        let mut bytes = [0; 16];
        for (lane, value) in bytes.chunks_exact_mut((bits / 8) as usize).zip(values) {
            lane.copy_from_slice(&value.to_le_bytes()[..lane.len()]);
        }
        u128::from_le_bytes(bytes)
    }

    fn test_signed_lane(value: u32, bits: u32) -> i64 {
        let sign = 1u32 << (bits - 1);
        i64::from(value) - if value & sign != 0 { 1i64 << bits } else { 0 }
    }

    fn check_packed_binary_boundaries(
        function: u32,
        subfunction: u32,
        bits: u32,
        reference: impl Fn(u32, u32) -> u32,
    ) {
        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, UPPER).unwrap();
        let mask = ((1u64 << bits) - 1) as u32;
        let sign = 1 << (bits - 1);
        let boundaries = [
            0,
            1,
            2,
            mask,
            mask - 1,
            sign,
            sign + 1,
            sign - 1,
            sign - 2,
            0x5555_5555 & mask,
            0xaaaa_aaaa & mask,
        ];
        for first in 0..boundaries.len() {
            for second in 0..boundaries.len() {
                let x: Vec<_> = (0..128 / bits)
                    .map(|lane| boundaries[(first + lane as usize) % boundaries.len()])
                    .collect();
                let y: Vec<_> = (0..128 / bits)
                    .map(|lane| boundaries[(second + 3 * lane as usize) % boundaries.len()])
                    .collect();
                let inputs = [test_pack_lanes(&x, bits), test_pack_lanes(&y, bits)];
                let sources = [vec![0; (128 / bits) as usize], x, y];
                for (rs, rt) in [(1, 2), (2, 1), (0, 2), (1, 0), (0, 0), (1, 1), (2, 2)] {
                    let expected: Vec<_> = sources[rs as usize]
                        .iter()
                        .zip(&sources[rt as usize])
                        .map(|(&x, &y)| reference(x, y))
                        .collect();
                    let value = test_pack_lanes(&expected, bits);
                    for rd in [0, 1, 2, 3] {
                        assert_packed_step(
                            &mut bus,
                            mmi(rs, rt, rd, subfunction, function),
                            inputs,
                            120,
                            value,
                        );
                    }
                }
            }
        }
        assert_eq!(bus.read_u128(DATA).unwrap(), UPPER);
    }

    #[test]
    fn padduw_zero_sources_clears_entire_destination_for_entry_encoding() {
        // Synthetic instruction supplied in the report, not bytes read from a
        // game. Seed a nonzero destination so treating it as NOP cannot pass.
        assert_eq!(mmi(0, 0, 1, 0x10, 0x28), 0x7000_0c28);
        let entry = 0x0024_8790;
        let mut bus = Bus::default();
        bus.write_u32(entry, 0x7000_0c28).unwrap();
        let mut cpu = Cpu::new(entry);
        cpu.registers[1] = u128::MAX;
        (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
        let mut expected = cpu.clone();
        expected.registers[1] = 0;
        expected.pc = entry + 4;
        expected.next_pc = entry + 8;
        expected.instructions_retired = 1;
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu, expected);
    }

    #[test]
    fn packed_modular_add_sub_wrap_per_lane_without_carry_or_borrow_between_lanes() {
        for (bits, base) in [(32, 0x00), (16, 0x04), (8, 0x08)] {
            check_packed_binary_boundaries(0x08, base, bits, |x, y| {
                (u64::from(x) + u64::from(y)) as u32
            });
            check_packed_binary_boundaries(0x08, base + 1, bits, |x, y| {
                (i64::from(x) - i64::from(y)) as u32
            });
        }
    }

    #[test]
    fn packed_signed_add_saturates_both_limits_in_each_lane() {
        for (bits, subfunction) in [(32, 0x10), (16, 0x14), (8, 0x18)] {
            let limit = 1i64 << (bits - 1);
            check_packed_binary_boundaries(0x08, subfunction, bits, |x, y| {
                (test_signed_lane(x, bits) + test_signed_lane(y, bits)).clamp(-limit, limit - 1)
                    as u32
            });
        }
    }

    #[test]
    fn packed_signed_subtract_saturates_both_limits_in_each_lane() {
        for (bits, subfunction) in [(32, 0x11), (16, 0x15), (8, 0x19)] {
            let limit = 1i64 << (bits - 1);
            check_packed_binary_boundaries(0x08, subfunction, bits, |x, y| {
                (test_signed_lane(x, bits) - test_signed_lane(y, bits)).clamp(-limit, limit - 1)
                    as u32
            });
        }
    }

    #[test]
    fn packed_unsigned_add_saturates_at_full_unsigned_lane_maximum() {
        for (bits, subfunction) in [(32, 0x10), (16, 0x14), (8, 0x18)] {
            let maximum = (1u64 << bits) - 1;
            check_packed_binary_boundaries(0x28, subfunction, bits, |x, y| {
                (u64::from(x) + u64::from(y)).min(maximum) as u32
            });
        }
    }

    #[test]
    fn packed_unsigned_subtract_floors_at_zero_not_wrapped_negative() {
        for (bits, subfunction) in [(32, 0x11), (16, 0x15), (8, 0x19)] {
            check_packed_binary_boundaries(0x28, subfunction, bits, |x, y| {
                (i64::from(x) - i64::from(y)).max(0) as u32
            });
        }
    }

    #[test]
    fn packed_greater_than_is_signed_and_comparisons_return_all_one_lane_masks() {
        for (bits, subfunction) in [(32, 0x02), (16, 0x06), (8, 0x0a)] {
            let mask = ((1u64 << bits) - 1) as u32;
            check_packed_binary_boundaries(0x08, subfunction, bits, |x, y| {
                if test_signed_lane(x, bits) > test_signed_lane(y, bits) {
                    mask
                } else {
                    0
                }
            });
            check_packed_binary_boundaries(
                0x28,
                subfunction,
                bits,
                |x, y| {
                    if x == y {
                        mask
                    } else {
                        0
                    }
                },
            );
        }
    }

    #[test]
    fn packed_min_max_compare_signed_lanes_without_extending_into_neighbors() {
        for (bits, subfunction) in [(32, 0x03), (16, 0x07)] {
            check_packed_binary_boundaries(0x08, subfunction, bits, |x, y| {
                if test_signed_lane(x, bits) > test_signed_lane(y, bits) {
                    x
                } else {
                    y
                }
            });
            check_packed_binary_boundaries(0x28, subfunction, bits, |x, y| {
                if test_signed_lane(x, bits) < test_signed_lane(y, bits) {
                    x
                } else {
                    y
                }
            });
        }
    }

    #[test]
    fn packed_byte_arithmetic_and_comparison_exhaust_every_operand_pair() {
        let (_, mut bus) = machine(&[]);
        for (operation, function, subfunction) in [
            (0, 0x08, 0x08),
            (1, 0x08, 0x09),
            (2, 0x08, 0x18),
            (3, 0x08, 0x19),
            (4, 0x28, 0x18),
            (5, 0x28, 0x19),
            (6, 0x08, 0x0a),
            (7, 0x28, 0x0a),
        ] {
            for x in 0..=255u8 {
                for start in (0..256).step_by(16) {
                    let y: [u8; 16] = std::array::from_fn(|lane| (start + lane) as u8);
                    let expected = y.map(|y| {
                        let sx = i16::from(x as i8);
                        let sy = i16::from(y as i8);
                        match operation {
                            0 => (u16::from(x) + u16::from(y)) as u8,
                            1 => (i16::from(x) - i16::from(y)) as u8,
                            2 => (sx + sy).clamp(-128, 127) as u8,
                            3 => (sx - sy).clamp(-128, 127) as u8,
                            4 => (u16::from(x) + u16::from(y)).min(255) as u8,
                            5 => (i16::from(x) - i16::from(y)).max(0) as u8,
                            6 => {
                                if sx > sy {
                                    255
                                } else {
                                    0
                                }
                            }
                            _ => {
                                if x == y {
                                    255
                                } else {
                                    0
                                }
                            }
                        }
                    });
                    assert_packed_step(
                        &mut bus,
                        mmi(1, 2, 3, subfunction, function),
                        [u128::from_le_bytes([x; 16]), u128::from_le_bytes(y)],
                        120,
                        u128::from_le_bytes(expected),
                    );
                }
            }
        }
    }

    #[test]
    fn packed_absolute_values_saturate_minimum_negative_in_every_lane() {
        let (_, mut bus) = machine(&[]);
        for (bits, subfunction) in [(32, 0x01), (16, 0x05)] {
            let sign = 1u32 << (bits - 1);
            let mask = ((1u64 << bits) - 1) as u32;
            let values = [0, 1, sign - 1, sign, sign + 1, mask, mask - 1, 2];
            // EE manual pp.158–159: MIN becomes MAX, not MIN, with no trap.
            let magnitudes = [0, 1, sign - 1, sign - 1, sign - 1, 1, 2, 2];
            for rotation in 0..values.len() {
                let first: Vec<_> = (0..128 / bits)
                    .map(|lane| values[(rotation + lane as usize) % 8])
                    .collect();
                let second: Vec<_> = (0..128 / bits)
                    .map(|lane| values[(rotation + 3 * lane as usize) % 8])
                    .collect();
                let first_result: Vec<_> = (0..128 / bits)
                    .map(|lane| magnitudes[(rotation + lane as usize) % 8])
                    .collect();
                let second_result: Vec<_> = (0..128 / bits)
                    .map(|lane| magnitudes[(rotation + 3 * lane as usize) % 8])
                    .collect();
                let inputs = [
                    test_pack_lanes(&first, bits),
                    test_pack_lanes(&second, bits),
                ];
                let results = [
                    0,
                    test_pack_lanes(&first_result, bits),
                    test_pack_lanes(&second_result, bits),
                ];
                for rt in [0, 1, 2] {
                    for rd in [0, 1, 2, 3] {
                        assert_packed_step(
                            &mut bus,
                            mmi(0, rt, rd, subfunction, 0x28),
                            inputs,
                            120,
                            results[rt as usize],
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn plzcw_counts_redundant_sign_bits_in_two_words_and_preserves_destination_upper() {
        let (_, mut bus) = machine(&[]);
        let mut words = vec![0, u32::MAX, 0x000f_ff0f, 0xff0f_f00f];
        for bit in 0..32 {
            words.push(1 << bit);
            words.push(!(1 << bit));
        }
        for (index, &low) in words.iter().enumerate() {
            let high = words[(index + 17) % words.len()];
            let inputs = [UPPER | (u128::from(high) << 32) | u128::from(low), !UPPER];
            let sources = [0, inputs[0], inputs[1]];
            for rs in [0, 1, 2] {
                let source = sources[rs as usize];
                let mut result = 0u64;
                for offset in [0, 32] {
                    let word = (source >> offset) as u32;
                    let sign = word >> 31;
                    let count = (0..31)
                        .rev()
                        .take_while(|bit| (word >> bit) & 1 == sign)
                        .count();
                    result |= (count as u64) << offset;
                }
                for rd in [0, 1, 2, 3] {
                    let old = [0, inputs[0], inputs[1], UPPER | 42][rd as usize];
                    let value = (old & !(u64::MAX as u128)) | u128::from(result);
                    assert_packed_step(&mut bus, mmi(rs, 0, rd, 0, 0x04), inputs, 120, value);
                }
            }
        }
        // Manual example and all-zero source both distinguish this from CLZ.
        assert_packed_step(
            &mut bus,
            mmi(1, 0, 1, 0, 0x04),
            [UPPER | 0x000f_ff0f_ff0f_f00f, 0],
            0,
            UPPER | 0x0000_000b_0000_0007,
        );
        assert_packed_step(
            &mut bus,
            mmi(0, 0, 3, 0, 0x04),
            [0, 0],
            0,
            UPPER | 0x0000_001f_0000_001f,
        );
    }

    fn check_packed_immediate_shift(
        function: u32,
        bits: u32,
        counts: u32,
        reference: impl Fn(u32, u32) -> u32,
    ) {
        let (_, mut bus) = machine(&[]);
        let pattern = 0x8000_0001_7fff_ffff_ffff_0000_5555_aaaau128;
        for inputs in [[pattern, !pattern], [0, u128::MAX]] {
            let sources = [0, inputs[0], inputs[1]];
            for amount in 0..counts {
                for rt in [0, 1, 2] {
                    let expected: Vec<_> = test_lane_values(sources[rt as usize], bits)
                        .into_iter()
                        .map(|word| reference(word, amount))
                        .collect();
                    for rd in [0, 1, 2, 3] {
                        assert_packed_step(
                            &mut bus,
                            mmi(0, rt, rd, amount, function),
                            inputs,
                            120,
                            test_pack_lanes(&expected, bits),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn packed_immediate_left_shifts_truncate_each_lane_and_mask_halfword_counts() {
        for (function, bits) in [(0x34, 16), (0x3c, 32)] {
            check_packed_immediate_shift(function, bits, 32, |word, amount| {
                (u64::from(word) << (amount & (bits - 1))) as u32
            });
        }
    }

    #[test]
    fn packed_immediate_logical_right_shifts_zero_fill_every_lane() {
        for (function, bits) in [(0x36, 16), (0x3e, 32)] {
            check_packed_immediate_shift(function, bits, bits, |word, amount| {
                (u64::from(word) >> amount) as u32
            });
        }
    }

    #[test]
    fn packed_immediate_arithmetic_right_shifts_replicate_each_lanes_sign() {
        for (function, bits) in [(0x37, 16), (0x3f, 32)] {
            check_packed_immediate_shift(function, bits, bits, |word, amount| {
                (test_signed_lane(word, bits) >> amount) as u32
            });
        }
    }

    #[test]
    fn packed_variable_shifts_select_even_words_mask_independent_counts_and_sign_extend() {
        let (_, mut bus) = machine(&[]);
        for (function, subfunction, operation) in
            [(0x09, 0x02, 0), (0x09, 0x03, 1), (0x29, 0x03, 2)]
        {
            for low_count in 0..32u128 {
                for high_count in 0..32u128 {
                    // Bits above each five-bit count and the odd data words
                    // deliberately disagree with both the result and its sign.
                    let counts =
                        0x0123_4567_ffff_ffe0_89ab_cdef_ffff_ffe0 | low_count | (high_count << 64);
                    let data = 0x1234_5678_fedc_ba98_8765_4321_8000_0001;
                    let inputs = [counts, data];
                    let sources = [0, counts, data];
                    for (rs, rt) in [(1, 2), (2, 1), (0, 2), (1, 0), (0, 0), (1, 1), (2, 2)] {
                        let a = test_lane_values(sources[rs as usize], 32);
                        let b = test_lane_values(sources[rt as usize], 32);
                        let mut bytes = [0; 16];
                        for (doubleword, word) in [0, 2].into_iter().enumerate() {
                            let amount = a[word] % 32;
                            let shifted = match operation {
                                0 => (u64::from(b[word]) << amount) as u32,
                                1 => (u64::from(b[word]) >> amount) as u32,
                                _ => (test_signed_lane(b[word], 32) >> amount) as u32,
                            };
                            let signed = i64::from(shifted as i32);
                            bytes[doubleword * 8..doubleword * 8 + 8]
                                .copy_from_slice(&signed.to_le_bytes());
                        }
                        let expected = u128::from_le_bytes(bytes);
                        for rd in [0, 1, 2, 3] {
                            assert_packed_step(
                                &mut bus,
                                mmi(rs, rt, rd, subfunction, function),
                                inputs,
                                120,
                                expected,
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn undefined_halfword_right_shift_counts_stop_precisely_even_for_zero_destination() {
        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, UPPER).unwrap();
        for function in [0x36, 0x37] {
            for amount in 16..32 {
                for rt in [0, 2] {
                    for rd in [0, 3] {
                        for branch in [None, Some(0x04), Some(0x05)] {
                            let mut cpu = Cpu::new(ENTRY);
                            cpu.registers[2] = u128::MAX;
                            seed(&mut cpu, 3, 42);
                            (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
                            let instruction = mmi(0, rt, rd, amount, function);
                            bus.write_u32(ENTRY, branch.map_or(instruction, |op| i(op, 0, 0, 3)))
                                .unwrap();
                            bus.write_u32(ENTRY + 4, instruction).unwrap();
                            if branch.is_some() {
                                cpu.step(&mut bus).unwrap();
                            }
                            assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                        }
                    }
                }
            }
        }
        assert_eq!(bus.read_u128(DATA).unwrap(), UPPER);
    }

    #[test]
    fn secondary_hilo_and_logical_sa_start_at_zero() {
        let cpu = Cpu::new(ENTRY);
        assert_eq!((cpu.hi1(), cpu.lo1(), cpu.sa()), (0, 0, 0));
        assert_eq!(cpu, cpu.clone());
    }

    #[test]
    fn packed_boolean_operations_use_every_bit_and_handle_all_register_aliases() {
        let (_, mut bus) = machine(&[]);
        let a = 0xfedc_ba98_7654_3210_0123_4567_89ab_cdef;
        let b = 0x1234_5678_9abc_def0_ffff_0000_ffff_0000;
        for (function, subfunction) in [(0x09, 0x12), (0x09, 0x13), (0x29, 0x12), (0x29, 0x13)] {
            for inputs in [[a, b], [0, u128::MAX], [u128::MAX, 0], [1 << 127, 1 << 64]] {
                let sources = [0, inputs[0], inputs[1]];
                for (rs, rt) in [(1, 2), (0, 2), (1, 0), (0, 0), (1, 1), (2, 2)] {
                    let x = sources[rs as usize];
                    let y = sources[rt as usize];
                    let expected = match (function, subfunction) {
                        (0x09, 0x12) => x & y,
                        (0x09, 0x13) => x ^ y,
                        (0x29, 0x12) => x | y,
                        _ => !(x | y),
                    };
                    for rd in [0, 1, 2, 3] {
                        assert_packed_step(
                            &mut bus,
                            mmi(rs, rt, rd, subfunction, function),
                            inputs,
                            120,
                            expected,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn packed_doubleword_copies_use_correct_halves_and_opposite_source_orders() {
        let (_, mut bus) = machine(&[]);
        let inputs = [
            0xaaaa_bbbb_cccc_dddd_1111_2222_3333_4444u128,
            0x5555_6666_7777_8888_eeee_ffff_0000_9999,
        ];
        let sources = [0, inputs[0], inputs[1]];
        for function in [0x09, 0x29] {
            for (rs, rt) in [(1, 2), (0, 2), (1, 0), (0, 0), (1, 1), (2, 2)] {
                let x = sources[rs as usize].to_le_bytes();
                let y = sources[rt as usize].to_le_bytes();
                let mut bytes = [0; 16];
                if function == 0x09 {
                    bytes[..8].copy_from_slice(&y[..8]);
                    bytes[8..].copy_from_slice(&x[..8]);
                } else {
                    bytes[..8].copy_from_slice(&x[8..]);
                    bytes[8..].copy_from_slice(&y[8..]);
                }
                for rd in [0, 1, 2, 3] {
                    assert_packed_step(
                        &mut bus,
                        mmi(rs, rt, rd, 0x0e, function),
                        inputs,
                        64,
                        u128::from_le_bytes(bytes),
                    );
                }
            }
        }
    }

    #[test]
    fn pcpyh_repeats_each_doublewords_low_halfword_not_the_whole_register() {
        let (_, mut bus) = machine(&[]);
        let inputs = [
            0xaaaa_bbbb_cccc_8001_eeee_ffff_9999_7ffeu128,
            0x0000_0000_0000_1234_ffff_ffff_ffff_abcd,
        ];
        for rt in [0, 1, 2] {
            let bytes = [0, inputs[0], inputs[1]][rt as usize].to_le_bytes();
            let expected = std::array::from_fn(|n| bytes[(n / 8) * 8 + n % 2]);
            for rd in [0, 1, 2, 3] {
                assert_packed_step(
                    &mut bus,
                    mmi(0, rt, rd, 0x1b, 0x29),
                    inputs,
                    16,
                    u128::from_le_bytes(expected),
                );
            }
        }
    }

    fn check_packed_permutations(cases: &[(u32, u32, [usize; 16])]) {
        let (_, mut bus) = machine(&[]);
        let inputs = [
            u128::from_le_bytes(std::array::from_fn(|n| n as u8)),
            u128::from_le_bytes(std::array::from_fn(|n| 0x80 + n as u8)),
        ];
        let sources = [0, inputs[0], inputs[1]];
        for &(function, subfunction, indices) in cases {
            for (rs, rt) in [(1, 2), (0, 2), (1, 0), (0, 0), (1, 1), (2, 2)] {
                let mut bytes = [0; 32];
                bytes[..16].copy_from_slice(&sources[rt as usize].to_le_bytes());
                bytes[16..].copy_from_slice(&sources[rs as usize].to_le_bytes());
                let expected = u128::from_le_bytes(indices.map(|n| bytes[n]));
                for rd in [0, 1, 2, 3] {
                    assert_packed_step(
                        &mut bus,
                        mmi(rs, rt, rd, subfunction, function),
                        inputs,
                        32,
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn packed_extend_tables_verify_all_six_lane_widths_and_halves() {
        check_packed_permutations(&[
            (
                0x08,
                0x12,
                [0, 1, 2, 3, 16, 17, 18, 19, 4, 5, 6, 7, 20, 21, 22, 23],
            ),
            (
                0x08,
                0x16,
                [0, 1, 16, 17, 2, 3, 18, 19, 4, 5, 20, 21, 6, 7, 22, 23],
            ),
            (
                0x08,
                0x1a,
                [0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23],
            ),
            (
                0x28,
                0x12,
                [8, 9, 10, 11, 24, 25, 26, 27, 12, 13, 14, 15, 28, 29, 30, 31],
            ),
            (
                0x28,
                0x16,
                [8, 9, 24, 25, 10, 11, 26, 27, 12, 13, 28, 29, 14, 15, 30, 31],
            ),
            (
                0x28,
                0x1a,
                [8, 24, 9, 25, 10, 26, 11, 27, 12, 28, 13, 29, 14, 30, 15, 31],
            ),
        ]);
    }

    #[test]
    fn packed_pack_tables_select_even_lanes_without_saturation_or_sign_extension() {
        check_packed_permutations(&[
            (
                0x08,
                0x13,
                [0, 1, 2, 3, 8, 9, 10, 11, 16, 17, 18, 19, 24, 25, 26, 27],
            ),
            (
                0x08,
                0x17,
                [0, 1, 4, 5, 8, 9, 12, 13, 16, 17, 20, 21, 24, 25, 28, 29],
            ),
            (
                0x08,
                0x1b,
                [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30],
            ),
        ]);
    }

    #[test]
    fn sa_setters_mask_both_operands_xor_and_scale_without_touching_gprs_or_hilo() {
        let (_, mut bus) = machine(&[]);
        for (rt, mask, scale) in [(0x18, 15, 8), (0x19, 7, 16)] {
            for source in 0..32 {
                for immediate_low in 0..32 {
                    for rs in [0, 1] {
                        let mut cpu = Cpu::new(ENTRY);
                        seed(&mut cpu, 1, 0x1234_5678_9abc_dee0 | source);
                        (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
                        let immediate = (0xabc0 | immediate_low) as i16;
                        let mut expected = cpu.clone();
                        expected.sa = (((if rs == 0 { 0 } else { source as u32 }) ^ immediate_low)
                            & mask)
                            * scale;
                        expected.pc = ENTRY + 4;
                        expected.next_pc = ENTRY + 8;
                        expected.instructions_retired = 1;
                        bus.write_u32(ENTRY, i(0x01, rs, rt, immediate)).unwrap();
                        cpu.step(&mut bus).unwrap();
                        assert_eq!(cpu, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn qfsrv_every_byte_and_halfword_count_handles_zero_boundaries_rotates_and_aliases() {
        let (_, mut bus) = machine(&[]);
        let inputs = [
            u128::from_le_bytes(std::array::from_fn(|n| n as u8)),
            u128::from_le_bytes(std::array::from_fn(|n| 0xf0 + n as u8)),
        ];
        let sources = [0, inputs[0], inputs[1]];
        for (rt_setter, count_limit, scale) in [(0x18, 16, 1), (0x19, 8, 2)] {
            for count in 0..count_limit {
                // Obtain SA by executing the actual setter, not by assuming its
                // internal representation in the funnel-shift oracle.
                let mut setter = Cpu::new(ENTRY);
                bus.write_u32(ENTRY, i(0x01, 0, rt_setter, count as i16))
                    .unwrap();
                setter.step(&mut bus).unwrap();
                let byte_offset = count * scale;
                assert_eq!(setter.sa(), (byte_offset * 8) as u32);
                for (rs, rt) in [(1, 2), (0, 2), (1, 0), (0, 0), (1, 1), (2, 2)] {
                    let mut concatenation = [0; 32];
                    concatenation[..16].copy_from_slice(&sources[rt as usize].to_le_bytes());
                    concatenation[16..].copy_from_slice(&sources[rs as usize].to_le_bytes());
                    let expected = u128::from_le_bytes(
                        concatenation[byte_offset..byte_offset + 16]
                            .try_into()
                            .unwrap(),
                    );
                    for rd in [0, 1, 2, 3] {
                        assert_packed_step(
                            &mut bus,
                            mmi(rs, rt, rd, 0x1b, 0x28),
                            inputs,
                            setter.sa(),
                            expected,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn secondary_hilo_moves_transfer_all_64_bits_and_preserve_other_bank_and_gpr_upper() {
        let (mut cpu, mut bus) = machine(&[
            mmi(1, 0, 0, 0, 0x11),
            mmi(2, 0, 0, 0, 0x13),
            mmi(0, 0, 3, 0, 0x10),
            mmi(0, 0, 4, 0, 0x12),
            mmi(0, 0, 0, 0, 0x10),
            mmi(0, 0, 0, 0, 0x12),
            mmi(0, 0, 0, 0, 0x11),
            mmi(0, 0, 0, 0, 0x13),
        ]);
        seed(&mut cpu, 1, 0x0123_4567_89ab_cdef);
        seed(&mut cpu, 2, 0xfedc_ba98_7654_3210);
        seed(&mut cpu, 3, 0);
        seed(&mut cpu, 4, 0);
        (cpu.hi, cpu.lo, cpu.sa) = (123, 456, 112);
        for _ in 0..4 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.hi1(), 0x0123_4567_89ab_cdef);
        assert_eq!(cpu.lo1(), 0xfedc_ba98_7654_3210);
        assert_scalar(&cpu, 3, cpu.hi1());
        assert_scalar(&cpu, 4, cpu.lo1());
        let registers = cpu.registers;
        for _ in 0..4 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.registers, registers);
        assert_eq!((cpu.hi1(), cpu.lo1()), (0, 0));
        assert_eq!((cpu.hi(), cpu.lo(), cpu.sa()), (123, 456, 112));
    }

    #[test]
    fn primary_hilo_operations_do_not_clobber_secondary_bank_or_sa() {
        let (_, mut bus) = machine(&[]);
        for instruction in [
            r(1, 0, 0, 0, 0x11),
            r(1, 0, 0, 0, 0x13),
            r(1, 2, 3, 0, 0x18),
            r(1, 2, 3, 0, 0x19),
            r(1, 2, 0, 0, 0x1a),
            r(1, 2, 0, 0, 0x1b),
        ] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, u64::MAX);
            seed(&mut cpu, 2, 2);
            (cpu.hi1, cpu.lo1, cpu.sa) = (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210, 120);
            bus.write_u32(ENTRY, instruction).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_eq!(
                (cpu.hi1(), cpu.lo1(), cpu.sa()),
                (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210, 120)
            );
        }
    }

    #[test]
    fn secondary_multiply_uses_low_words_sign_extends_and_preserves_rd_upper_with_aliases() {
        let (_, mut bus) = machine(&[]);
        for (function, a, b, hi, lo) in [
            (0x18, 0xffff_fffe, 3, u64::MAX, 0xffff_ffff_ffff_fffa),
            (0x18, 0x8000_0000, 2, u64::MAX, 0),
            (0x18, 0x8000_0000, 0x8000_0000, 0x4000_0000, 0),
            (0x19, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff_ffff_fffe, 1),
            (0x19, 0x8000_0000, 1, 0, 0xffff_ffff_8000_0000),
            (0x19, 0, 0xffff_ffff, 0, 0),
        ] {
            for rd in [0, 1, 2, 3] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, 0x1234_5678_0000_0000 | a);
                seed(&mut cpu, 2, 0x8765_4321_0000_0000 | b);
                seed(&mut cpu, 3, 42);
                (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
                let mut expected = cpu.registers;
                if rd != 0 {
                    expected[rd as usize] = UPPER | u128::from(lo);
                }
                bus.write_u32(ENTRY, mmi(1, 2, rd, 0, function)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.registers, expected);
                assert_eq!((cpu.hi1(), cpu.lo1()), (hi, lo));
                assert_eq!((cpu.hi(), cpu.lo(), cpu.sa()), (11, 22, 120));
            }
        }
    }

    #[test]
    fn secondary_division_signed_unsigned_and_zero_edges_match_primary_policy() {
        let (_, mut bus) = machine(&[]);
        for (function, a, b, quotient, remainder) in [
            (0x1a, 7, 3, 2u32, 1u32),
            (0x1a, 0xffff_fff9, 3, 0xffff_fffe, 0xffff_ffff),
            (0x1a, 7, 0xffff_fffd, 0xffff_fffe, 1),
            (0x1a, 0xffff_fff9, 0xffff_fffd, 2, 0xffff_ffff),
            (0x1a, 0x8000_0000, 0xffff_ffff, 0x8000_0000, 0),
            (0x1a, 0x8000_0000, 1, 0x8000_0000, 0),
            (0x1a, 0, 0, 0xffff_ffff, 0),
            (0x1a, 7, 0, 0xffff_ffff, 7),
            (0x1a, 0xffff_fff9, 0, 1, 0xffff_fff9),
            (0x1a, 0x8000_0000, 0, 1, 0x8000_0000),
            (0x1b, 7, 3, 2, 1),
            (0x1b, 0xffff_ffff, 1, 0xffff_ffff, 0),
            (0x1b, 0x8000_0000, 0xffff_ffff, 0, 0x8000_0000),
            (0x1b, 0, 0, 0xffff_ffff, 0),
            (0x1b, 0x8000_0000, 0, 0xffff_ffff, 0x8000_0000),
            (0x1b, 0xffff_ffff, 0, 0xffff_ffff, 0xffff_ffff),
        ] {
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, 0x1234_5678_0000_0000 | a);
            seed(&mut cpu, 2, 0x8765_4321_0000_0000 | b);
            (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
            let registers = cpu.registers;
            bus.write_u32(ENTRY, mmi(1, 2, 0, 0, function)).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.lo1(), quotient as i32 as i64 as u64);
            assert_eq!(cpu.hi1(), remainder as i32 as i64 as u64);
            assert_eq!((cpu.hi(), cpu.lo(), cpu.sa()), (11, 22, 120));
            assert_eq!(cpu.registers, registers);
        }
    }

    #[test]
    fn multiply_add_both_banks_wrap_carry_and_sign_extend_each_word_and_rd() {
        let (_, mut bus) = machine(&[]);
        let cases = [
            (
                0xffff_ffff,
                2,
                0,
                0xffff_ffff_ffff_fffe,
                0x0000_0001_ffff_fffe,
            ),
            (
                0x8000_0000,
                2,
                0,
                0xffff_ffff_0000_0000,
                0x0000_0001_0000_0000,
            ),
            (0xffff_ffff, 0xffff_ffff, 0, 1, 0xffff_fffe_0000_0001),
            (
                1,
                1,
                0x0000_0000_ffff_ffff,
                0x0000_0001_0000_0000,
                0x0000_0001_0000_0000,
            ),
            (1, 1, u64::MAX, 0, 0),
            (0xffff_ffff, 2, 1, u64::MAX, 0x0000_0001_ffff_ffff),
            (
                0,
                0xffff_ffff,
                0x8000_0000_8000_0000,
                0x8000_0000_8000_0000,
                0x8000_0000_8000_0000,
            ),
            (0x8000_0000, 0x8000_0000, 0xc000_0000_0000_0000, 0, 0),
            (0xffff_ffff, 0xffff_ffff, u64::MAX, 0, 0xffff_fffe_0000_0000),
        ];
        for function in [0x00, 0x01, 0x20, 0x21] {
            for (a, b, accumulator, signed, unsigned) in cases {
                for rd in [0, 1, 2, 3] {
                    let mut cpu = Cpu::new(ENTRY);
                    seed(&mut cpu, 1, 0x1234_5678_0000_0000 | a);
                    seed(&mut cpu, 2, 0x8765_4321_0000_0000 | b);
                    seed(&mut cpu, 3, 42);
                    let hi = 0x1234_5678_0000_0000 | (accumulator >> 32);
                    let lo = 0x8765_4321_0000_0000 | u64::from(accumulator as u32);
                    (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1) = if function < 0x20 {
                        (hi, lo, 33, 44)
                    } else {
                        (11, 22, hi, lo)
                    };
                    cpu.sa = 112;
                    let result = if function & 1 == 0 { signed } else { unsigned };
                    let result_hi = (result >> 32) as i32 as i64 as u64;
                    let result_lo = result as i32 as i64 as u64;
                    let mut expected = cpu.registers;
                    if rd != 0 {
                        expected[rd as usize] = UPPER | u128::from(result_lo);
                    }
                    // Also exercise the architectural zero register as a source.
                    let rs = if a == 0 { 0 } else { 1 };
                    bus.write_u32(ENTRY, mmi(rs, 2, rd, 0, function)).unwrap();
                    cpu.step(&mut bus).unwrap();
                    assert_eq!(cpu.registers, expected);
                    let banks = (cpu.hi(), cpu.lo(), cpu.hi1(), cpu.lo1());
                    assert_eq!(
                        banks,
                        if function < 0x20 {
                            (result_hi, result_lo, 33, 44)
                        } else {
                            (11, 22, result_hi, result_lo)
                        }
                    );
                    assert_eq!(cpu.sa(), 112);
                }
            }
        }
    }

    #[test]
    fn mmi_decode_matrix_never_accepts_unimplemented_subfunctions_as_nops() {
        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, UPPER).unwrap();
        for function in 0..64 {
            for subfunction in 0..32 {
                let instruction = mmi(1, 2, 3, subfunction, function);
                let supported = matches!(
                    (function, subfunction),
                    (0x00 | 0x01 | 0x18 | 0x19 | 0x20 | 0x21, 0)
                        | (0x08, 0x00..=0x0a | 0x10..=0x1b)
                        | (0x28, 0x02 | 0x03 | 0x06 | 0x07 | 0x0a | 0x10..=0x12 | 0x14..=0x16 | 0x18..=0x1b)
                        | (0x09, 0x02 | 0x03 | 0x0e | 0x12 | 0x13)
                        | (0x29, 0x03 | 0x0e | 0x12 | 0x13)
                );
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, 7);
                seed(&mut cpu, 2, 3);
                seed(&mut cpu, 3, 42);
                (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
                bus.write_u32(ENTRY, instruction).unwrap();
                if supported {
                    cpu.step(&mut bus).unwrap();
                    assert_eq!(cpu.instructions_retired(), 1);
                } else {
                    assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                }
            }
        }
        assert_eq!(bus.read_u128(DATA).unwrap(), UPPER);
    }

    #[test]
    fn mmi_reserved_fields_fault_for_every_reserved_bit_even_in_delay_slots() {
        let (_, mut bus) = machine(&[]);
        let rs_mask = 31 << 21;
        let rt_mask = 31 << 16;
        let rd_mask = 31 << 11;
        let sa_mask = 31 << 6;
        for (instruction, reserved) in [
            (mmi(0, 0, 3, 0, 0x10), rs_mask | rt_mask | sa_mask),
            (mmi(0, 0, 3, 0, 0x12), rs_mask | rt_mask | sa_mask),
            (mmi(1, 0, 0, 0, 0x11), rt_mask | rd_mask | sa_mask),
            (mmi(1, 0, 0, 0, 0x13), rt_mask | rd_mask | sa_mask),
            (mmi(1, 2, 3, 0, 0x00), sa_mask),
            (mmi(1, 2, 3, 0, 0x01), sa_mask),
            (mmi(1, 2, 3, 0, 0x18), sa_mask),
            (mmi(1, 2, 3, 0, 0x19), sa_mask),
            (mmi(1, 2, 3, 0, 0x20), sa_mask),
            (mmi(1, 2, 3, 0, 0x21), sa_mask),
            (mmi(1, 2, 0, 0, 0x1a), rd_mask | sa_mask),
            (mmi(1, 2, 0, 0, 0x1b), rd_mask | sa_mask),
            (mmi(0, 2, 3, 0x1b, 0x29), rs_mask),
            (mmi(0, 2, 3, 0x01, 0x28), rs_mask),        // PABSW
            (mmi(0, 2, 3, 0x05, 0x28), rs_mask),        // PABSH
            (mmi(1, 0, 3, 0, 0x04), rt_mask | sa_mask), // PLZCW
            (mmi(0, 2, 3, 15, 0x34), rs_mask),          // PSLLH
            (mmi(0, 2, 3, 15, 0x36), rs_mask),          // PSRLH
            (mmi(0, 2, 3, 15, 0x37), rs_mask),          // PSRAH
            (mmi(0, 2, 3, 31, 0x3c), rs_mask),          // PSLLW
            (mmi(0, 2, 3, 31, 0x3e), rs_mask),          // PSRLW
            (mmi(0, 2, 3, 31, 0x3f), rs_mask),          // PSRAW
        ] {
            for bit in 0..32 {
                if reserved & (1 << bit) == 0 {
                    continue;
                }
                for in_slot in [false, true] {
                    let mut cpu = Cpu::new(ENTRY);
                    seed(&mut cpu, 1, 7);
                    seed(&mut cpu, 2, 3);
                    seed(&mut cpu, 3, 42);
                    (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 120);
                    let malformed = instruction | (1 << bit);
                    bus.write_u32(ENTRY, if in_slot { i(0x04, 0, 0, 3) } else { malformed })
                        .unwrap();
                    bus.write_u32(ENTRY + 4, malformed).unwrap();
                    if in_slot {
                        cpu.step(&mut bus).unwrap();
                    }
                    assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                }
            }
        }
    }

    #[test]
    fn new_mmi_and_sa_operations_retire_normally_in_taken_and_untaken_delay_slots() {
        let (_, mut bus) = machine(&[]);
        let mut instructions = vec![
            mmi(1, 2, 3, 0, 0x00),
            mmi(1, 2, 3, 0, 0x01),
            mmi(1, 2, 3, 0, 0x20),
            mmi(1, 2, 3, 0, 0x21),
            mmi(1, 2, 3, 0, 0x18),
            mmi(1, 2, 3, 0, 0x19),
            mmi(1, 2, 0, 0, 0x1a),
            mmi(1, 2, 0, 0, 0x1b),
            mmi(0, 0, 3, 0, 0x10),
            mmi(0, 0, 3, 0, 0x12),
            mmi(1, 0, 0, 0, 0x11),
            mmi(1, 0, 0, 0, 0x13),
            mmi(1, 2, 3, 0x12, 0x09),
            mmi(1, 2, 3, 0x13, 0x09),
            mmi(1, 2, 3, 0x12, 0x29),
            mmi(1, 2, 3, 0x13, 0x29),
            mmi(1, 2, 3, 0x0e, 0x09),
            mmi(1, 2, 3, 0x0e, 0x29),
            mmi(0, 2, 3, 0x1b, 0x29),
            mmi(1, 2, 3, 0x12, 0x08),
            mmi(1, 2, 3, 0x16, 0x08),
            mmi(1, 2, 3, 0x1a, 0x08),
            mmi(1, 2, 3, 0x12, 0x28),
            mmi(1, 2, 3, 0x16, 0x28),
            mmi(1, 2, 3, 0x1a, 0x28),
            mmi(1, 2, 3, 0x13, 0x08),
            mmi(1, 2, 3, 0x17, 0x08),
            mmi(1, 2, 3, 0x1b, 0x08),
            mmi(1, 2, 3, 0x1b, 0x28),
            i(0x01, 1, 0x18, -1),
            i(0x01, 1, 0x19, -1),
            mmi(0, 2, 3, 0x01, 0x28), // PABSW
            mmi(0, 2, 3, 0x05, 0x28), // PABSH
            mmi(1, 0, 3, 0, 0x04),    // PLZCW
            mmi(0, 2, 3, 15, 0x34),   // PSLLH
            mmi(0, 2, 3, 15, 0x36),   // PSRLH
            mmi(0, 2, 3, 15, 0x37),   // PSRAH
            mmi(0, 2, 3, 31, 0x3c),   // PSLLW
            mmi(0, 2, 3, 31, 0x3e),   // PSRLW
            mmi(0, 2, 3, 31, 0x3f),   // PSRAW
            mmi(1, 2, 3, 0x02, 0x09), // PSLLVW
            mmi(1, 2, 3, 0x03, 0x09), // PSRLVW
            mmi(1, 2, 3, 0x03, 0x29), // PSRAVW
        ];
        for subfunction in [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x10, 0x11, 0x14,
            0x15, 0x18, 0x19,
        ] {
            instructions.push(mmi(1, 2, 3, subfunction, 0x08));
        }
        for subfunction in [
            0x02, 0x03, 0x06, 0x07, 0x0a, 0x10, 0x11, 0x14, 0x15, 0x18, 0x19,
        ] {
            instructions.push(mmi(1, 2, 3, subfunction, 0x28));
        }
        for instruction in instructions {
            for branch in [0x04, 0x05] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, 0x0123_4567_89ab_cdef);
                seed(&mut cpu, 2, 0xfedc_ba98_7654_3210);
                seed(&mut cpu, 3, 42);
                (cpu.hi, cpu.lo, cpu.hi1, cpu.lo1, cpu.sa) = (11, 22, 33, 44, 64);
                let mut expected = cpu.clone();
                bus.write_u32(ENTRY, instruction).unwrap();
                expected.step(&mut bus).unwrap();
                expected.pc = ENTRY + if branch == 0x04 { 16 } else { 8 };
                expected.next_pc = expected.pc + 4;
                expected.instructions_retired = 2;
                bus.write_u32(ENTRY, i(branch, 0, 0, 3)).unwrap();
                bus.write_u32(ENTRY + 4, instruction).unwrap();
                cpu.step(&mut bus).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu, expected);
            }
        }
    }

    #[test]
    fn merge_load_tables_cover_every_offset_zero_destination_aliases_and_wrapping() {
        use crate::bus::SCRATCHPAD_BASE;

        // Explicit little-endian results, independent of the implementation's
        // span calculation. LWR must preserve a deliberately non-sign-extended
        // old high word on partial loads, unlike LWL.
        let cases: &[(u32, &[u64])] = &[
            (
                0x22,
                &[
                    0xffff_ffff_81bb_ccdd,
                    0x0000_0000_0281_ccdd,
                    0xffff_ffff_8302_81dd,
                    0x0000_0000_0483_0281,
                ],
            ),
            (
                0x26,
                &[
                    0x0000_0000_0483_0281,
                    0x1122_3344_aa04_8302,
                    0x1122_3344_aabb_0483,
                    0x1122_3344_aabb_cc04,
                ],
            ),
            (
                0x1a,
                &[
                    0x8122_3344_aabb_ccdd,
                    0x0281_3344_aabb_ccdd,
                    0x8302_8144_aabb_ccdd,
                    0x0483_0281_aabb_ccdd,
                    0x8504_8302_81bb_ccdd,
                    0x0685_0483_0281_ccdd,
                    0x8706_8504_8302_81dd,
                    0x8887_0685_0483_0281,
                ],
            ),
            (
                0x1b,
                &[
                    0x8887_0685_0483_0281,
                    0x1188_8706_8504_8302,
                    0x1122_8887_0685_0483,
                    0x1122_3388_8706_8504,
                    0x1122_3344_8887_0685,
                    0x1122_3344_aa88_8706,
                    0x1122_3344_aabb_8887,
                    0x1122_3344_aabb_cc88,
                ],
            ),
        ];
        let (_, mut bus) = machine(&[]);
        for block in [0, DATA, DATA + 8, 0x8000_2000, 0xa000_2008, SCRATCHPAD_BASE] {
            bus.write_bytes(block, &[0x81, 2, 0x83, 4, 0x85, 6, 0x87, 0x88])
                .unwrap();
            for &(opcode, results) in cases {
                for (offset, &expected) in results.iter().enumerate() {
                    for rt in [0, 2] {
                        let mut cpu = Cpu::new(ENTRY);
                        seed(
                            &mut cpu,
                            1,
                            0x8765_4321_0000_0000 | u64::from(block.wrapping_sub(16)),
                        );
                        seed(&mut cpu, 2, 0x1122_3344_aabb_ccdd);
                        bus.write_u32(ENTRY, i(opcode, 1, rt, 16 + offset as i16))
                            .unwrap();
                        cpu.step(&mut bus).unwrap();
                        assert_scalar(
                            &cpu,
                            2,
                            if rt == 0 {
                                0x1122_3344_aabb_ccdd
                            } else {
                                expected
                            },
                        );
                        assert_eq!(cpu.instructions_retired(), 1);
                        assert_eq!(cpu.pc(), ENTRY + 4);
                    }
                }
            }
        }
    }

    #[test]
    fn word_merges_sign_extend_only_when_loading_the_sign_bit() {
        let (_, mut bus) = machine(&[]);
        for word in [0x0123_4567u32, 0x89ab_cdef] {
            bus.write_u32(DATA, word).unwrap();
            for (opcode, offset) in [(0x22, 3), (0x26, 0)] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, DATA as u64);
                seed(&mut cpu, 2, 0x1234_5678_0000_0000);
                bus.write_u32(ENTRY, i(opcode, 1, 2, offset)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_scalar(&cpu, 2, word as i32 as i64 as u64);
            }
            for offset in 1..4 {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, DATA as u64);
                seed(&mut cpu, 2, 0x0123_4567_ffff_ffff);
                bus.write_u32(ENTRY, i(0x26, 1, 2, offset)).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.registers[2] >> 32, (UPPER >> 32) | 0x0123_4567);
            }
        }
    }

    #[test]
    fn merge_loads_capture_address_before_overwriting_the_base_register() {
        let (_, mut bus) = machine(&[]);
        bus.write_u64(DATA, 0xfedc_ba98_7654_3210).unwrap();
        for (opcode, width, left) in [
            (0x22, 4, true),
            (0x26, 4, false),
            (0x1a, 8, true),
            (0x1b, 8, false),
        ] {
            for offset in 0..width {
                // Compare rs==rt to an identical old destination in another GPR.
                let mut aliased = Cpu::new(ENTRY);
                seed(&mut aliased, 1, DATA as u64);
                let mut separate = aliased.clone();
                separate.registers[2] = separate.registers[1];
                bus.write_u32(ENTRY, i(opcode, 1, 2, offset)).unwrap();
                separate.step(&mut bus).unwrap();
                bus.write_u32(ENTRY, i(opcode, 1, 1, offset)).unwrap();
                aliased.step(&mut bus).unwrap();
                assert_eq!(
                    aliased.registers[1], separate.registers[2],
                    "{opcode:x} {offset} {left}"
                );
                assert_eq!(aliased.registers[1] & UPPER, UPPER);
            }
        }
    }

    #[test]
    fn merge_stores_every_offset_preserve_neighbors_and_capture_zero_or_aliased_source() {
        use crate::bus::SCRATCHPAD_BASE;

        let (_, mut bus) = machine(&[]);
        let sentinel: [u8; 16] = std::array::from_fn(|n| 0xa0 + n as u8);
        for block in [0, DATA, DATA + 8, 0x8000_2000, 0xa000_2008, SCRATCHPAD_BASE] {
            for (opcode, width, left) in [
                (0x2a, 4, true),
                (0x2e, 4, false),
                (0x2c, 8, true),
                (0x2d, 8, false),
            ] {
                for subblock in [0, width] {
                    for offset in 0..width {
                        for rt in [0, 1, 2] {
                            let mut cpu = Cpu::new(ENTRY);
                            seed(
                                &mut cpu,
                                1,
                                0x8765_4321_0000_0000
                                    | u64::from((block + subblock as u32).wrapping_sub(16)),
                            );
                            seed(&mut cpu, 2, 0x8877_6655_4433_2211);
                            let source = (cpu.registers[rt as usize] as u64).to_le_bytes();
                            let registers = cpu.registers;
                            let mut expected = sentinel;
                            // Byte-index oracle: each lane is independently
                            // selected, rather than reusing merge_span.
                            for lane in 0..width {
                                if left && lane <= offset {
                                    expected[subblock + lane] = source[width - 1 - offset + lane];
                                } else if !left && lane >= offset {
                                    expected[subblock + lane] = source[lane - offset];
                                }
                            }
                            bus.write_bytes(block, &sentinel).unwrap();
                            bus.write_u32(ENTRY, i(opcode, 1, rt, 16 + offset as i16))
                                .unwrap();
                            cpu.step(&mut bus).unwrap();
                            assert_eq!(
                                bus.read_bytes(block, 16).unwrap(),
                                expected,
                                "{opcode:x} offset {offset}"
                            );
                            assert_eq!(cpu.registers, registers);
                            assert_eq!(cpu.instructions_retired(), 1);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn merge_load_pairs_straddle_blocks_in_either_order_at_every_quadword_offset() {
        let (_, mut bus) = machine(&[]);
        let data: [u8; 32] = std::array::from_fn(|n| 0x80 + n as u8);
        bus.write_bytes(DATA, &data).unwrap();
        for (left, right, width) in [(0x22, 0x26, 4), (0x1a, 0x1b, 8)] {
            for offset in 0..16 {
                for reverse in [false, true] {
                    let mut instructions = [i(left, 1, 2, width as i16 - 1), i(right, 1, 2, 0)];
                    if reverse {
                        instructions.reverse();
                    }
                    bus.write_u32(ENTRY, instructions[0]).unwrap();
                    bus.write_u32(ENTRY + 4, instructions[1]).unwrap();
                    let mut cpu = Cpu::new(ENTRY);
                    seed(&mut cpu, 1, u64::from(DATA) + offset as u64);
                    seed(&mut cpu, 2, 0x1234_5678_9abc_def0);
                    cpu.step(&mut bus).unwrap();
                    cpu.step(&mut bus).unwrap();
                    let expected = if width == 4 {
                        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap()) as i32
                            as i64 as u64
                    } else {
                        u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
                    };
                    assert_scalar(&cpu, 2, expected);
                    assert_eq!(cpu.instructions_retired(), 2);
                }
            }
        }
    }

    #[test]
    fn merge_store_pairs_straddle_blocks_in_either_order_without_touching_neighbors() {
        let (_, mut bus) = machine(&[]);
        let source = 0x8877_6655_4433_2211u64;
        for (left, right, width) in [(0x2a, 0x2e, 4), (0x2c, 0x2d, 8)] {
            for offset in 0..16 {
                for reverse in [false, true] {
                    let mut instructions = [i(left, 1, 2, width as i16 - 1), i(right, 1, 2, 0)];
                    if reverse {
                        instructions.reverse();
                    }
                    bus.write_u32(ENTRY, instructions[0]).unwrap();
                    bus.write_u32(ENTRY + 4, instructions[1]).unwrap();
                    bus.write_bytes(DATA - 8, &[0x5a; 40]).unwrap();
                    let mut cpu = Cpu::new(ENTRY);
                    seed(&mut cpu, 1, u64::from(DATA) + offset as u64);
                    seed(&mut cpu, 2, source);
                    let registers = cpu.registers;
                    cpu.step(&mut bus).unwrap();
                    cpu.step(&mut bus).unwrap();
                    let mut expected = [0x5a; 40];
                    expected[8 + offset..8 + offset + width]
                        .copy_from_slice(&source.to_le_bytes()[..width]);
                    assert_eq!(bus.read_bytes(DATA - 8, 40).unwrap(), expected);
                    assert_eq!(cpu.registers, registers);
                    assert_eq!(cpu.instructions_retired(), 2);
                }
            }
        }
    }

    #[test]
    fn merge_accesses_at_region_ends_do_not_access_the_next_aligned_block() {
        let (_, mut bus) = machine(&[]);
        for end in [0x0200_0000u32, 0x8200_0000, 0xa200_0000, 0x7000_4000] {
            for (opcode, width) in [
                (0x22, 4),
                (0x26, 4),
                (0x1a, 8),
                (0x1b, 8),
                (0x2a, 4),
                (0x2e, 4),
                (0x2c, 8),
                (0x2d, 8),
            ] {
                for offset in 0..width {
                    let mut cpu = Cpu::new(ENTRY);
                    seed(&mut cpu, 1, u64::from(end));
                    seed(&mut cpu, 2, 0x8877_6655_4433_2211);
                    bus.write_u64(end - 8, u64::MAX).unwrap();
                    bus.write_u32(ENTRY, i(opcode, 1, 2, -width + offset))
                        .unwrap();
                    cpu.step(&mut bus).unwrap();
                    assert_eq!(cpu.instructions_retired(), 1);
                }
            }
        }
    }

    #[test]
    fn merge_faults_are_precise_for_every_offset_zero_register_and_delay_slot() {
        use crate::bus::{RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};

        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, UPPER | 123).unwrap();
        bus.write_u128(RAM_SIZE as u32 - 16, u128::MAX).unwrap();
        bus.write_u128(SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32 - 16, u128::MAX)
            .unwrap();
        for (opcode, width, left) in [
            (0x22, 4, true),
            (0x26, 4, false),
            (0x1a, 8, true),
            (0x1b, 8, false),
            (0x2a, 4, true),
            (0x2e, 4, false),
            (0x2c, 8, true),
            (0x2d, 8, false),
        ] {
            for rt in [0, 1, 2] {
                for branch in [None, Some(0x04), Some(0x05)] {
                    let instruction = i(opcode, 1, rt, -1);
                    bus.write_u32(ENTRY, branch.map_or(instruction, |op| i(op, 0, 0, 3)))
                        .unwrap();
                    bus.write_u32(ENTRY + 4, instruction).unwrap();
                    let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
                    let scratchpad = bus
                        .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                        .unwrap()
                        .to_vec();
                    for block in [
                        0x0200_0000u32,
                        0x8200_0000,
                        0xa200_0000,
                        0x7000_4000,
                        0x1000_0000,
                        0xffff_fff8,
                    ] {
                        for offset in 0..width {
                            let address = block + offset as u32;
                            let mut cpu = Cpu::new(ENTRY);
                            seed(&mut cpu, 1, u64::from(address.wrapping_add(1)));
                            seed(&mut cpu, 2, u64::MAX);
                            cpu.hi1 = 0x1234_5678_9abc_def0;
                            cpu.lo1 = 0xfedc_ba98_7654_3210;
                            cpu.sa = 120;
                            if branch.is_some() {
                                cpu.step(&mut bus).unwrap();
                            }
                            let start = if left { block } else { address };
                            let count = if left { offset + 1 } else { width - offset };
                            assert_fault(
                                &mut cpu,
                                &mut bus,
                                FaultKind::Memory(BusError::Unmapped {
                                    address: start,
                                    size: count,
                                }),
                            );
                        }
                    }
                    assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram.as_slice());
                    assert!(
                        bus.read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE).unwrap()
                            == scratchpad.as_slice()
                    );
                }
            }
        }
    }

    #[test]
    fn merge_pair_second_fault_preserves_the_first_instructions_commit() {
        let (_, mut bus) = machine(&[]);
        for end in [0x0200_0000u32, 0x7000_4000] {
            for (left, right, width) in [
                (0x22, 0x26, 4),
                (0x1a, 0x1b, 8),
                (0x2a, 0x2e, 4),
                (0x2c, 0x2d, 8),
            ] {
                bus.write_u32(ENTRY, i(right, 1, 2, 0)).unwrap();
                bus.write_u32(ENTRY + 4, i(left, 1, 2, width - 1)).unwrap();
                bus.write_u128(end - 16, u128::MAX).unwrap();
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, u64::from(end - width as u32 + 1));
                seed(&mut cpu, 2, 0x0123_4567_89ab_cdef);
                cpu.step(&mut bus).unwrap();
                let memory = bus.read_u128(end - 16).unwrap();
                assert_fault(
                    &mut cpu,
                    &mut bus,
                    FaultKind::Memory(BusError::Unmapped {
                        address: end,
                        size: 1,
                    }),
                );
                assert_eq!(cpu.pc(), ENTRY + 4);
                assert_eq!(cpu.instructions_retired(), 1);
                assert_eq!(bus.read_u128(end - 16).unwrap(), memory);
                if right >= 0x28 {
                    assert_ne!(memory, u128::MAX);
                }
            }
        }
    }

    #[test]
    fn faulting_merge_delay_slot_can_be_retried_without_losing_branch_or_new_state() {
        let (_, mut bus) = machine(&[]);
        for (opcode, width, left) in [
            (0x22, 4, true),
            (0x26, 4, false),
            (0x1a, 8, true),
            (0x1b, 8, false),
            (0x2a, 4, true),
            (0x2e, 4, false),
            (0x2c, 8, true),
            (0x2d, 8, false),
        ] {
            bus.write_u32(ENTRY, i(0x04, 0, 0, 3)).unwrap();
            bus.write_u32(ENTRY + 4, i(opcode, 1, 2, 1)).unwrap();
            let mut cpu = Cpu::new(ENTRY);
            seed(&mut cpu, 1, 0x1000_0000);
            seed(&mut cpu, 2, 0x8877_6655_4433_2211);
            cpu.hi1 = 123;
            cpu.lo1 = 456;
            cpu.sa = 64;
            cpu.step(&mut bus).unwrap();
            assert_fault(
                &mut cpu,
                &mut bus,
                FaultKind::Memory(BusError::Unmapped {
                    address: if left { 0x1000_0000 } else { 0x1000_0001 },
                    size: if left { 2 } else { width - 1 },
                }),
            );
            seed(&mut cpu, 1, DATA as u64);
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.pc(), ENTRY + 16);
            assert_eq!(cpu.instructions_retired(), 2);
            assert_eq!((cpu.hi1(), cpu.lo1(), cpu.sa()), (123, 456, 64));
            assert!(!cpu.in_delay_slot());
        }
    }

    #[test]
    fn cop1_new_cpu_zeroes_fprs_and_acc_and_initializes_documented_fcr31() {
        let mut cpu = Cpu::new(ENTRY);
        for index in 0..32 {
            assert_eq!(cpu.fpr_bits(index), Some(0));
        }
        assert_eq!(cpu.fpr_bits(32), None);
        assert_eq!(cpu.fpr_bits(usize::MAX), None);
        assert_eq!(cpu.fpu_acc_bits(), 0);
        assert_eq!(cpu.fcr31(), 0x0100_0001);
        let reset = cpu.clone();
        seed_cop1_state(&mut cpu);
        assert_ne!(cpu, reset);
        assert_eq!(Cpu::new(ENTRY), reset);
        let snapshot = cpu.clone();
        cpu.fprs[0] = 123;
        cpu.fcr31 = 0x0100_0001;
        cpu.fpu_acc = 0x7fff_ffff;
        assert_eq!(cpu.fpr_bits(0), Some(123));
        assert_eq!(cpu.fcr31(), 0x0100_0001);
        assert_eq!(cpu.fpu_acc_bits(), 0x7fff_ffff);
        assert_eq!(snapshot.fpr_bits(0), Some(0x8000_0000));
        assert_eq!(snapshot.fcr31(), 0x0183_c079);
        assert_eq!(snapshot.fpu_acc_bits(), 0x3f40_0001);
    }

    #[test]
    fn cop1_reported_mtc1_zero_f0_retires_and_writes_a_real_fpr_zero() {
        // Synthetic opcode from the report, not a read of any game image.
        assert_eq!(cop1_transfer(0x04, 0, 0), 0x4480_0000);
        let entry = 0x0024_8818;
        let mut bus = Bus::default();
        let mut cpu = Cpu::new(entry);
        seed_cop1_state(&mut cpu);
        cpu.instructions_retired = 34;
        let mut expected = cpu.clone();
        expected.fprs[0] = 0;
        assert_cop1_retirement(&mut cpu, &mut bus, 0x4480_0000, expected);
        assert_eq!(cpu.pc(), 0x0024_881c);
        assert_eq!(cpu.instructions_retired(), 35);
        assert_eq!(cpu.fpr_bits(0), Some(0));
        assert_eq!(cpu.register(0), Some(0));
    }

    #[test]
    fn cop1_reported_adda_initializes_real_acc_without_writing_fpr_zero() {
        // Manual-encoded synthetic regression; no bytes read from a game image.
        assert_eq!(cop1_binary(0x18, 0, 1, 0), 0x4601_0018);
        let mut bus = Bus::default();
        let mut cpu = Cpu::new(0x0024_8898);
        seed_cop1_state(&mut cpu);
        cpu.fprs[0] = 0;
        cpu.fprs[1] = 0;
        cpu.instructions_retired = 66;
        let mut expected = cpu.clone();
        expected.fpu_acc = 0;
        expected.fcr31 &= !0x0000_c000;
        assert_cop1_retirement(&mut cpu, &mut bus, 0x4601_0018, expected);
        assert_eq!(cpu.pc(), 0x0024_889c);
        assert_eq!(cpu.instructions_retired(), 67);
        assert_eq!(cpu.fpu_acc_bits(), 0);
    }

    #[test]
    fn cop1_add_sub_all_register_triples_read_original_operands_and_preserve_acc() {
        let (_, mut bus) = machine(&[]);
        for function in [0x00, 0x01] {
            for fs in 0..32 {
                for ft in 0..32 {
                    for fd in 0..32 {
                        let mut cpu = Cpu::new(ENTRY);
                        seed_cop1_state(&mut cpu);
                        cpu.fprs[fs as usize] = 0x3f80_0000; // 1
                        cpu.fprs[ft as usize] = 0x4040_0000; // 3 (also fs if aliased)
                        let mut expected = cpu.clone();
                        expected.fprs[fd as usize] = match (function, fs == ft) {
                            (0x00, false) => 0x4080_0000, // 1 + 3 = 4
                            (0x00, true) => 0x40c0_0000,  // 3 + 3 = 6
                            (0x01, false) => 0xc000_0000, // 1 - 3 = -2
                            _ => 0,                       // 3 - 3 = +0
                        };
                        expected.fcr31 &= !0x0000_c000;
                        assert_cop1_retirement(
                            &mut cpu,
                            &mut bus,
                            cop1_binary(function, fs, ft, fd),
                            expected,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cop1_adda_suba_all_register_pairs_overwrite_acc_and_never_write_any_fpr() {
        let (_, mut bus) = machine(&[]);
        for function in [0x18, 0x19] {
            for old_acc in [0, 0x0080_0000, 0x7fff_ffff, 0xffff_ffff] {
                for fs in 0..32 {
                    for ft in 0..32 {
                        let mut cpu = Cpu::new(ENTRY);
                        seed_cop1_state(&mut cpu);
                        cpu.fpu_acc = old_acc;
                        cpu.fprs[fs as usize] = 0x3f80_0000;
                        cpu.fprs[ft as usize] = 0x4040_0000;
                        let mut expected = cpu.clone();
                        expected.fpu_acc = match (function, fs == ft) {
                            (0x18, false) => 0x4080_0000,
                            (0x18, true) => 0x40c0_0000,
                            (0x19, false) => 0xc000_0000,
                            _ => 0,
                        };
                        expected.fcr31 &= !0x0000_c000;
                        assert_cop1_retirement(
                            &mut cpu,
                            &mut bus,
                            cop1_binary(function, fs, ft, 0),
                            expected,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cop1_arithmetic_replaces_ou_causes_and_accumulates_sticky_flags_for_every_status() {
        let (_, mut bus) = machine(&[]);
        // Effective addition operands; negate the second input for SUB/SUBA so
        // all four opcodes exercise the same independently tabulated outcomes.
        let cases = [
            (0x3f80_0000, 0x4000_0000, 0x4040_0000, 0),
            (0x3f80_0000, 0x8080_0000, 0x3f7f_ffff, 0),
            (0x7f7f_ffff, 0x7f7f_ffff, 0x7fff_ffff, 0),
            (0x7fff_ffff, 0x7380_0000, 0x7fff_ffff, 0),
            (0x7fff_ffff, 0x7400_0000, 0x7fff_ffff, 0x8010),
            (0x7f80_0000, 0x7f80_0000, 0x7fff_ffff, 0x8010),
            (0xff80_0000, 0xff80_0000, 0xffff_ffff, 0x8010),
            (0x0080_0001, 0x8080_0000, 0, 0x4008),
            (0x0080_0000, 0x8080_0001, 0x8000_0000, 0x4008),
            (0x0080_0000, 0x8080_0000, 0, 0),
            (0x007f_ffff, 0x807f_ffff, 0, 0),
            (0x807f_ffff, 0x8000_0001, 0x8000_0000, 0),
            (0x7fc1_2345, 0, 0x7fc1_2345, 0),
        ];
        for function in [0x00, 0x01, 0x18, 0x19] {
            for combination in 0..512 {
                let mut status = 0x0100_0001;
                for (index, bit) in [3, 4, 5, 6, 14, 15, 16, 17, 23].iter().enumerate() {
                    status |= ((combination >> index) & 1) << bit;
                }
                for (a, effective_b, result, flags) in cases {
                    let mut cpu = Cpu::new(ENTRY);
                    seed_cop1_state(&mut cpu);
                    cpu.fcr31 = status;
                    cpu.fprs[0] = a;
                    cpu.fprs[1] = effective_b ^ if function & 1 != 0 { 0x8000_0000 } else { 0 };
                    let mut expected = cpu.clone();
                    expected.fcr31 = (status & !0xc000) | flags;
                    let fd = if function < 0x18 { 2 } else { 0 };
                    if function < 0x18 {
                        expected.fprs[fd as usize] = result;
                    } else {
                        expected.fpu_acc = result;
                    }
                    assert_cop1_retirement(
                        &mut cpu,
                        &mut bus,
                        cop1_binary(function, 0, 1, fd),
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn cop1_arithmetic_status_sequence_preserves_acc_through_bit_moves_and_ctc1() {
        let (mut cpu, mut bus) = machine(&[]);
        seed_cop1_state(&mut cpu);
        cpu.fcr31 = 0x0183_0061; // C, I/D, SI/SD; no O/U or SO/SU yet.
        cpu.fprs[0] = 0x7f80_0000;
        cpu.fprs[1] = 0x7f80_0000;
        cpu.fprs[2] = 0x0080_0001;
        cpu.fprs[3] = 0x0080_0000;
        cpu.fprs[4] = 0x3f80_0000;
        cpu.fprs[5] = 0x4040_0000;

        let mut expected = cpu.clone();
        expected.fpu_acc = 0x7fff_ffff;
        expected.fcr31 = 0x0183_8071;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_binary(0x18, 0, 1, 0), expected);

        let mut expected = cpu.clone();
        expected.fprs[0] = 0xc000_0000;
        expected.fcr31 = 0x0183_0071;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_binary(0x01, 4, 5, 0), expected);

        let mut expected = cpu.clone();
        expected.fpu_acc = 0x8000_0000;
        expected.fcr31 = 0x0183_4079;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_binary(0x19, 3, 2, 0), expected);

        let mut expected = cpu.clone();
        expected.fprs[1] = 0xc000_0000;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_unary(0x06, 0, 1), expected);
        for function in [0x05, 0x07] {
            let mut expected = cpu.clone();
            expected.fprs[0] ^= 0x8000_0000;
            expected.fcr31 = 0x0183_0079;
            assert_cop1_retirement(&mut cpu, &mut bus, cop1_unary(function, 0, 0), expected);
        }
        let mut expected = cpu.clone();
        expected.fcr31 = 0x0100_0001;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_transfer(0x06, 0, 31), expected);
        assert_eq!(cpu.fpu_acc_bits(), 0x8000_0000);
    }

    #[test]
    fn cop1_committed_acc_and_flags_survive_later_delay_fault_and_repaired_retry() {
        let (_, mut bus) = machine(&[]);
        for branch in [0x04, 0x05] {
            let mut cpu = Cpu::new(ENTRY);
            seed_cop1_state(&mut cpu);
            cpu.fcr31 = 0x0183_0061;
            cpu.fprs[0] = 0x7f80_0000;
            cpu.fprs[1] = 0x7f80_0000;
            cpu.fprs[2] = 0x0080_0000;
            cpu.fprs[3] = 0x0080_0001;
            let mut expected = cpu.clone();
            expected.fpu_acc = 0x7fff_ffff;
            expected.fcr31 = 0x0183_8071;
            assert_cop1_retirement(&mut cpu, &mut bus, cop1_binary(0x18, 0, 1, 0), expected);

            bus.write_u32(ENTRY + 4, i(branch, 0, 0, 3)).unwrap();
            bus.write_u32(ENTRY + 8, cop1_binary(0x19, 2, 3, 1))
                .unwrap();
            bus.write_u128(DATA, UPPER | 123).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
            assert_eq!(cpu.fpu_acc_bits(), 0x7fff_ffff);
            assert_eq!(cpu.fcr31(), 0x0183_8071);
            assert_eq!(cpu.instructions_retired(), 2);
            assert_eq!(bus.read_u128(DATA).unwrap(), UPPER | 123);

            let mut expected = cpu.clone();
            expected.fpu_acc = 0x8000_0000;
            expected.fcr31 = 0x0183_4079;
            assert_cop1_retirement(&mut cpu, &mut bus, cop1_binary(0x19, 2, 3, 0), expected);
            assert_eq!(cpu.pc(), ENTRY + if branch == 0x04 { 20 } else { 12 });
            assert_eq!(cpu.instructions_retired(), 3);
            assert!(!cpu.in_delay_slot());
        }
    }

    #[test]
    fn cop1_arithmetic_result_transfers_and_stores_keep_finite_exponent_255_bits() {
        let (mut cpu, mut bus) = machine(&[]);
        seed_cop1_state(&mut cpu);
        cpu.fprs[0] = 0xffc1_2345;
        cpu.fprs[1] = 0x0080_0000;
        seed(&mut cpu, 1, DATA as u64);
        bus.write_u64(DATA, 0x0123_4567_89ab_cdef).unwrap();
        let mut expected = cpu.clone();
        expected.fprs[0] = 0xffc1_2344;
        expected.fcr31 &= !0xc000;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_binary(0x00, 0, 1, 0), expected);
        let mut expected = cpu.clone();
        expected.registers[2] = UPPER | 0xffff_ffff_ffc1_2344;
        assert_cop1_retirement(&mut cpu, &mut bus, cop1_transfer(0x00, 2, 0), expected);
        let expected = cpu.clone();
        assert_cop1_retirement(&mut cpu, &mut bus, i(0x39, 1, 0, 0), expected);
        assert_eq!(
            bus.read_bytes(DATA, 8).unwrap(),
            [0x44, 0x23, 0xc1, 0xff, 0x67, 0x45, 0x23, 0x01]
        );
        let mut expected = cpu.clone();
        expected.fprs[31] = 0xffc1_2344;
        assert_cop1_retirement(&mut cpu, &mut bus, i(0x31, 1, 31, 0), expected);
    }

    #[test]
    fn cop1_mtc1_all_register_pairs_copy_only_the_low_word_without_conversion() {
        let (_, mut bus) = machine(&[]);
        for bits in COP1_PATTERNS {
            for rt in 0..32 {
                for fs in 0..32 {
                    let mut cpu = Cpu::new(ENTRY);
                    seed_cop1_state(&mut cpu);
                    if rt != 0 {
                        seed(
                            &mut cpu,
                            rt as usize,
                            0x89ab_cdef_0000_0000 | u64::from(bits),
                        );
                    }
                    let mut expected = cpu.clone();
                    expected.fprs[fs as usize] = if rt == 0 { 0 } else { bits };
                    assert_cop1_retirement(
                        &mut cpu,
                        &mut bus,
                        cop1_transfer(0x04, rt, fs),
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn cop1_mfc1_all_register_pairs_sign_extend_to_64_and_preserve_upper_64() {
        let (_, mut bus) = machine(&[]);
        for bits in COP1_PATTERNS {
            for rt in 0..32 {
                for fs in 0..32 {
                    let mut cpu = Cpu::new(ENTRY);
                    seed_cop1_state(&mut cpu);
                    cpu.fprs[fs as usize] = bits;
                    let mut expected = cpu.clone();
                    if rt != 0 {
                        expected.registers[rt as usize] =
                            UPPER | u128::from(bits as i32 as i64 as u64);
                    }
                    assert_cop1_retirement(
                        &mut cpu,
                        &mut bus,
                        cop1_transfer(0x00, rt, fs),
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn cop1_unary_bit_operations_preserve_payloads_and_aliases_including_fpr_zero() {
        let (_, mut bus) = machine(&[]);
        for function in [0x05, 0x06, 0x07] {
            for bits in COP1_PATTERNS {
                for fs in 0..32 {
                    for fd in 0..32 {
                        let mut cpu = Cpu::new(ENTRY);
                        seed_cop1_state(&mut cpu);
                        cpu.fprs[fs as usize] = bits;
                        let mut expected = cpu.clone();
                        expected.fprs[fd as usize] = match function {
                            0x05 => bits & 0x7fff_ffff,
                            0x06 => bits,
                            _ => bits ^ 0x8000_0000,
                        };
                        if function != 0x06 {
                            expected.fcr31 &= !0x0000_c000;
                        }
                        assert_cop1_retirement(
                            &mut cpu,
                            &mut bus,
                            cop1_unary(function, fs, fd),
                            expected,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cop1_abs_neg_clear_only_ou_cause_flags_while_mov_preserves_all_status() {
        let (_, mut bus) = machine(&[]);
        for bit in [3, 4, 5, 6, 14, 15, 16, 17, 23] {
            for function in [0x05, 0x06, 0x07] {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                cpu.fcr31 = 0x0100_0001 | (1 << bit);
                cpu.fprs[1] = 0xffc1_2345;
                let mut expected = cpu.clone();
                expected.fprs[2] = if function == 0x06 {
                    0xffc1_2345
                } else {
                    0x7fc1_2345
                };
                if function != 0x06 && matches!(bit, 14 | 15) {
                    expected.fcr31 = 0x0100_0001;
                }
                assert_cop1_retirement(&mut cpu, &mut bus, cop1_unary(function, 1, 2), expected);
            }
        }
    }

    #[test]
    fn cop1_control_transfers_mask_every_bit_and_preserve_fixed_and_reserved_fields() {
        let (_, mut bus) = machine(&[]);
        // Independent bit-position oracle from EE User's Manual table 8-2.
        let writable_bits = [3, 4, 5, 6, 14, 15, 16, 17, 23];
        let mut values = vec![0, u32::MAX];
        for bit in 0..32 {
            values.push(1 << bit);
            values.push(!(1 << bit));
        }
        for combination in 0..512 {
            let mut value = 0;
            for (index, bit) in writable_bits.iter().enumerate() {
                if combination & (1 << index) != 0 {
                    value |= 1 << bit;
                }
            }
            values.push(value);
        }
        for value in values {
            for rt in [0, 1, 31] {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                if rt != 0 {
                    seed(
                        &mut cpu,
                        rt as usize,
                        0xdead_beef_0000_0000 | u64::from(value),
                    );
                }
                let written = if rt == 0 { 0 } else { value };
                let mut flags = 0x0100_0001;
                for bit in writable_bits {
                    flags |= written & (1 << bit);
                }
                let mut expected = cpu.clone();
                expected.fcr31 = flags;
                assert_cop1_retirement(&mut cpu, &mut bus, cop1_transfer(0x06, rt, 31), expected);
                assert_eq!(cpu.fcr31(), flags);
                for destination in [0, 1, 31] {
                    let mut expected = cpu.clone();
                    if destination != 0 {
                        expected.registers[destination as usize] = UPPER | u128::from(flags);
                    }
                    assert_cop1_retirement(
                        &mut cpu,
                        &mut bus,
                        cop1_transfer(0x02, destination, 31),
                        expected,
                    );
                }
            }
        }
    }

    #[test]
    fn cop1_unmodeled_fcr0_and_reserved_controls_fault_even_when_rt_is_zero() {
        let (_, mut bus) = machine(&[]);
        for format in [0x02, 0x06] {
            for fs in 0..31 {
                for rt in [0, 1, 31] {
                    for branch in [None, Some(0x04), Some(0x05)] {
                        let mut cpu = Cpu::new(ENTRY);
                        seed_cop1_state(&mut cpu);
                        let instruction = cop1_transfer(format, rt, fs);
                        bus.write_u32(ENTRY, branch.map_or(instruction, |op| i(op, 0, 0, 3)))
                            .unwrap();
                        bus.write_u32(ENTRY + 4, instruction).unwrap();
                        if branch.is_some() {
                            cpu.step(&mut bus).unwrap();
                        }
                        assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                    }
                }
            }
        }
    }

    #[test]
    fn cop1_lwc1_all_fprs_load_raw_words_including_fpr_zero() {
        let (_, mut bus) = machine(&[]);
        for bits in COP1_PATTERNS {
            bus.write_u32(DATA, bits).unwrap();
            for ft in 0..32 {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                seed(&mut cpu, 1, DATA as u64);
                let mut expected = cpu.clone();
                expected.fprs[ft as usize] = bits;
                assert_cop1_retirement(&mut cpu, &mut bus, i(0x31, 1, ft, 0), expected);
                assert_eq!(bus.read_u32(DATA).unwrap(), bits);
            }
        }
    }

    #[test]
    fn cop1_swc1_all_fprs_store_exactly_four_little_endian_bytes() {
        let (_, mut bus) = machine(&[]);
        for bits in COP1_PATTERNS {
            for ft in 0..32 {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                seed(&mut cpu, 1, u64::from(DATA + 4));
                cpu.fprs[ft as usize] = bits;
                bus.write_bytes(DATA - 4, &[0x5a; 12]).unwrap();
                let expected = cpu.clone();
                assert_cop1_retirement(&mut cpu, &mut bus, i(0x39, 1, ft, -4), expected);
                let mut bytes = [0x5a; 12];
                bytes[4..8].copy_from_slice(&bits.to_le_bytes());
                assert_eq!(bus.read_bytes(DATA - 4, 12).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn cop1_memory_uses_signed_offsets_wrapping_32_bit_bases_aliases_and_region_ends() {
        use crate::bus::{RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};

        let (_, mut bus) = machine(&[]);
        for (base, base_value, offset, address) in [
            (1, DATA + 4, -4, DATA),
            (31, 0xffff_fffc, 8, 4),
            (1, 0x8000_2008, -8, 0x8000_2000),
            (31, 0xa000_2000, 12, 0xa000_200c),
            (1, SCRATCHPAD_BASE + 4, -4, SCRATCHPAD_BASE),
            (0, 0, DATA as i16, DATA),
            (1, DATA + 0x8000, i16::MIN, DATA),
            (31, RAM_SIZE as u32, -4, RAM_SIZE as u32 - 4),
            (
                1,
                SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32,
                -4,
                SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32 - 4,
            ),
        ] {
            for opcode in [0x31, 0x39] {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                if base != 0 {
                    seed(
                        &mut cpu,
                        base as usize,
                        0x1234_5678_0000_0000 | u64::from(base_value),
                    );
                }
                // Matching numeric indices must still use distinct GPR/FPR banks.
                let ft = base;
                cpu.fprs[ft as usize] = 0xffc1_2345;
                bus.write_u32(address, 0x7f81_4321).unwrap();
                let mut expected = cpu.clone();
                if opcode == 0x31 {
                    expected.fprs[ft as usize] = 0x7f81_4321;
                }
                assert_cop1_retirement(&mut cpu, &mut bus, i(opcode, base, ft, offset), expected);
                let stored = if opcode == 0x31 {
                    0x7f81_4321
                } else {
                    0xffc1_2345
                };
                assert_eq!(bus.read_u32(address).unwrap(), stored);
                if (0x8000_0000..0xc000_0000).contains(&address) {
                    assert_eq!(bus.read_u32(address & 0x1fff_ffff).unwrap(), stored);
                }
            }
        }
    }

    #[test]
    fn cop1_register_and_memory_permutations_preserve_every_bit_and_raw_nan_payloads() {
        let (_, mut bus) = machine(&[]);
        let mut patterns = COP1_PATTERNS.to_vec();
        for bit in 0..32 {
            patterns.push(1 << bit);
            patterns.push(!(1 << bit));
        }
        for (index, bits) in patterns.into_iter().enumerate() {
            let source = index as u32 % 32;
            let destination = (source * 13 + 7) % 32;
            let loaded = (source * 7 + 19) % 32;
            let instructions = [
                cop1_transfer(0x04, 1, source),
                cop1_unary(0x06, source, destination),
                i(0x39, 3, destination, 0),
                i(0x31, 3, loaded, 0),
                cop1_transfer(0x00, 2, loaded),
            ];
            let mut cpu = Cpu::new(ENTRY);
            seed_cop1_state(&mut cpu);
            seed(&mut cpu, 1, 0xabcd_9876_0000_0000 | u64::from(bits));
            seed(&mut cpu, 3, DATA as u64);
            for (offset, instruction) in instructions.into_iter().enumerate() {
                bus.write_u32(ENTRY + offset as u32 * 4, instruction)
                    .unwrap();
            }
            let mut expected = cpu.clone();
            for register in [source, destination, loaded] {
                expected.fprs[register as usize] = bits;
            }
            expected.registers[2] = UPPER | u128::from(bits as i32 as i64 as u64);
            expected.pc = ENTRY + 20;
            expected.next_pc = ENTRY + 24;
            expected.instructions_retired = 5;
            for _ in instructions {
                cpu.step(&mut bus).unwrap();
            }
            assert_eq!(cpu, expected);
            assert_eq!(bus.read_bytes(DATA, 4).unwrap(), bits.to_le_bytes());
        }
    }

    #[test]
    fn cop1_memory_faults_preserve_entire_cpu_and_memory_even_for_zero_registers_and_slots() {
        use crate::bus::{RAM_SIZE, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};

        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, UPPER | 123).unwrap();
        bus.write_u128(RAM_SIZE as u32 - 16, u128::MAX).unwrap();
        bus.write_u128(SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32 - 16, u128::MAX)
            .unwrap();
        for opcode in [0x31, 0x39] {
            for ft in [0, 1, 31] {
                for base in [0, 1] {
                    for branch in [None, Some(0x04), Some(0x05)] {
                        let instruction = i(opcode, base, ft, -4);
                        bus.write_u32(ENTRY, branch.map_or(instruction, |op| i(op, 0, 0, 3)))
                            .unwrap();
                        bus.write_u32(ENTRY + 4, instruction).unwrap();
                        let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
                        let scratchpad = bus
                            .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
                            .unwrap()
                            .to_vec();
                        for candidate in [
                            DATA + 1,
                            DATA + 2,
                            DATA + 3,
                            RAM_SIZE as u32 - 1,
                            RAM_SIZE as u32,
                            0x8200_0000,
                            0xa200_0000,
                            SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32 - 1,
                            SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32,
                            0xffff_fffc,
                            u32::MAX,
                            0x1000_0000,
                            0x1000_0001,
                        ] {
                            let address = if base == 0 { 0xffff_fffc } else { candidate };
                            let mut cpu = Cpu::new(ENTRY);
                            seed_cop1_state(&mut cpu);
                            if base != 0 {
                                seed(&mut cpu, base as usize, u64::from(address.wrapping_add(4)));
                            }
                            if branch.is_some() {
                                cpu.step(&mut bus).unwrap();
                            }
                            let error = if address & 3 != 0 {
                                BusError::Unaligned {
                                    address,
                                    alignment: 4,
                                }
                            } else {
                                BusError::Unmapped { address, size: 4 }
                            };
                            assert_fault(&mut cpu, &mut bus, FaultKind::Memory(error));
                        }
                        assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram.as_slice());
                        assert!(
                            bus.read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE).unwrap()
                                == scratchpad.as_slice()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cop1_faulting_memory_delay_slot_retries_once_without_losing_fprs_flags_or_target() {
        let (_, mut bus) = machine(&[]);
        for opcode in [0x31, 0x39] {
            for branch in [0x04, 0x05] {
                bus.write_u32(ENTRY, i(branch, 0, 0, 3)).unwrap();
                bus.write_u32(ENTRY + 4, i(opcode, 1, 0, 0)).unwrap();
                bus.write_u32(DATA, 0x7fc1_2345).unwrap();
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                seed(&mut cpu, 1, 0x1000_0000);
                cpu.step(&mut bus).unwrap();
                assert_fault(
                    &mut cpu,
                    &mut bus,
                    FaultKind::Memory(BusError::Unmapped {
                        address: 0x1000_0000,
                        size: 4,
                    }),
                );
                assert_eq!(bus.read_u32(DATA).unwrap(), 0x7fc1_2345);
                seed(&mut cpu, 1, DATA as u64);
                let mut expected = cpu.clone();
                let source = cpu.fprs[0];
                if opcode == 0x31 {
                    expected.fprs[0] = 0x7fc1_2345;
                }
                assert_cop1_retirement(&mut cpu, &mut bus, i(opcode, 1, 0, 0), expected);
                assert_eq!(cpu.pc(), ENTRY + if branch == 0x04 { 16 } else { 8 });
                assert_eq!(cpu.instructions_retired(), 2);
                assert_eq!(
                    bus.read_u32(DATA).unwrap(),
                    if opcode == 0x31 { 0x7fc1_2345 } else { source }
                );
            }
        }
    }

    #[test]
    fn cop1_successful_operations_in_taken_and_untaken_delay_slots_match_normal_execution() {
        let (_, mut bus) = machine(&[]);
        for instruction in [
            cop1_transfer(0x00, 1, 1),
            cop1_transfer(0x04, 1, 1),
            cop1_transfer(0x02, 1, 31),
            cop1_transfer(0x06, 1, 31),
            cop1_unary(0x05, 0, 0),
            cop1_unary(0x06, 1, 1),
            cop1_unary(0x07, 31, 31),
            cop1_binary(0x00, 0, 31, 0),
            cop1_binary(0x01, 31, 0, 31),
            cop1_binary(0x18, 0, 31, 0),
            cop1_binary(0x19, 31, 0, 0),
            i(0x31, 1, 0, 0),
            i(0x39, 1, 0, 0),
        ] {
            for branch in [0x04, 0x05] {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                seed(&mut cpu, 1, DATA as u64);
                let mut expected = cpu.clone();
                bus.write_u32(DATA, 0x7f81_2345).unwrap();
                bus.write_u32(ENTRY, instruction).unwrap();
                expected.step(&mut bus).unwrap();
                let memory = bus.read_u32(DATA).unwrap();
                expected.pc = ENTRY + if branch == 0x04 { 16 } else { 8 };
                expected.next_pc = expected.pc + 4;
                expected.instructions_retired = 2;
                bus.write_u32(DATA, 0x7f81_2345).unwrap();
                bus.write_u32(ENTRY, i(branch, 0, 0, 3)).unwrap();
                bus.write_u32(ENTRY + 4, instruction).unwrap();
                cpu.step(&mut bus).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu, expected);
                assert_eq!(bus.read_u32(DATA).unwrap(), memory);
            }
        }
    }

    #[test]
    fn cop1_annulled_slots_do_not_write_fprs_acc_clear_flags_or_access_memory() {
        let (_, mut bus) = machine(&[]);
        for instruction in [
            cop1_transfer(0x04, 0, 0),
            cop1_unary(0x05, 0, 0),
            cop1_transfer(0x06, 0, 31),
            cop1_binary(0x00, 0, 31, 0),
            cop1_binary(0x01, 31, 0, 31),
            cop1_binary(0x18, 0, 31, 0),
            cop1_binary(0x19, 31, 0, 0),
            i(0x31, 1, 0, 0),
            i(0x39, 1, 0, 0),
        ] {
            let mut cpu = Cpu::new(ENTRY);
            seed_cop1_state(&mut cpu);
            seed(&mut cpu, 1, 0x1000_0000);
            let mut expected = cpu.clone();
            expected.pc = ENTRY + 8;
            expected.next_pc = ENTRY + 12;
            expected.instructions_retired = 1;
            bus.write_u32(ENTRY, i(0x14, 0, 1, 3)).unwrap();
            bus.write_u32(ENTRY + 4, instruction).unwrap();
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu, expected);
        }
    }

    #[test]
    fn cop1_reserved_transfer_unary_and_accumulator_fields_fault_before_any_state_change() {
        let (_, mut bus) = machine(&[]);
        let mut malformed = Vec::new();
        for (format, fs) in [(0x00, 0), (0x04, 31), (0x02, 31), (0x06, 31)] {
            for bit in 0..11 {
                malformed.push(cop1_transfer(format, 0, fs) | (1 << bit));
            }
        }
        for function in [0x05, 0x06, 0x07] {
            for bit in 16..21 {
                malformed.push(cop1_unary(function, 0, 0) | (1 << bit));
            }
        }
        for function in [0x18, 0x19] {
            for fd in 1..32 {
                for (fs, ft) in [(0, 0), (0, 31), (31, 0), (31, 31)] {
                    malformed.push(cop1_binary(function, fs, ft, fd));
                }
            }
        }
        for instruction in malformed {
            for branch in [None, Some(0x04), Some(0x05)] {
                let mut cpu = Cpu::new(ENTRY);
                seed_cop1_state(&mut cpu);
                bus.write_u32(ENTRY, branch.map_or(instruction, |op| i(op, 0, 0, 3)))
                    .unwrap();
                bus.write_u32(ENTRY + 4, instruction).unwrap();
                if branch.is_some() {
                    cpu.step(&mut bus).unwrap();
                }
                assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
            }
        }
    }

    #[test]
    fn cop1_format_function_matrix_keeps_other_arithmetic_comparisons_and_branches_unsupported() {
        let (_, mut bus) = machine(&[]);
        for format in 0..32 {
            for function in 0..64 {
                for fd in [0, 2, 31] {
                    let instruction = (0x11 << 26) | r(format, 0, 1, fd, function);
                    let mut cpu = Cpu::new(ENTRY);
                    seed_cop1_state(&mut cpu);
                    bus.write_u32(ENTRY, instruction).unwrap();
                    let transfer = matches!(format, 0x00 | 0x04) && fd == 0 && function == 0;
                    let single = format == 0x10
                        && (matches!(function, 0x00 | 0x01 | 0x05..=0x07)
                            || (fd == 0 && matches!(function, 0x18 | 0x19)));
                    if transfer || single {
                        cpu.step(&mut bus).unwrap();
                        assert_eq!(cpu.instructions_retired(), 1);
                    } else {
                        assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                    }
                }
            }
        }
    }

    #[test]
    fn cop1_state_survives_instruction_fetch_faults_including_pending_delay_slots() {
        let (_, mut bus) = machine(&[]);
        for in_slot in [false, true] {
            let mut cpu = Cpu::new(0x0200_0000);
            seed_cop1_state(&mut cpu);
            cpu.in_delay_slot = in_slot;
            cpu.next_pc = ENTRY;
            assert_fault(
                &mut cpu,
                &mut bus,
                FaultKind::Memory(BusError::Unmapped {
                    address: 0x0200_0000,
                    size: 4,
                }),
            );
        }
    }

    #[test]
    fn unsupported_and_malformed_encodings_never_silently_retire() {
        let instructions = [
            i(0x2f, 1, 2, 0),     // CACHE
            i(0x33, 1, 2, 0),     // PREF
            0x4000_0000,          // COP0
            0x4600_0002,          // MUL.S (not implemented by the add/subtract subset)
            0x4800_0000,          // COP2
            0x7000_0009,          // PMADDW (not yet implemented)
            r(0, 0, 2, 0, 0x28),  // MFSA: opaque save encoding not implemented
            r(1, 0, 0, 0, 0x29),  // MTSA: opaque restore encoding not implemented
            0x4c00_0000,          // reserved primary opcode
            r(0, 0, 0, 0, 1),     // reserved SPECIAL
            r(1, 2, 0, 0, 0x30),  // TGE
            i(0x01, 1, 0x08, 0),  // TGEI
            i(0x01, 1, 0x04, 0),  // reserved REGIMM
            r(1, 0, 0, 0, 0x00),  // malformed SLL, not a NOP
            r(1, 2, 3, 1, 0x21),  // malformed ADDU
            r(1, 1, 0, 0, 0x08),  // malformed JR
            r(1, 1, 31, 0, 0x09), // malformed JALR
            r(1, 0, 2, 0, 0x10),  // malformed MFHI
            r(1, 0, 2, 0, 0x11),  // malformed MTHI
            r(1, 2, 1, 0, 0x1a),  // malformed DIV
            r(1, 0, 0, 0, 0x0f),  // malformed SYNC: nonzero reserved rs
            r(0, 1, 0, 0, 0x0f),  // malformed SYNC: nonzero reserved rt
            r(0, 0, 1, 16, 0x0f), // malformed SYNC: nonzero reserved rd
            i(0x0f, 1, 2, 0),     // malformed LUI
            i(0x06, 1, 2, 0),     // malformed BLEZ
            i(0x17, 1, 2, 0),     // malformed BGTZL
        ];
        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, u128::MAX).unwrap();
        for instruction in instructions {
            for in_slot in [false, true] {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, DATA as u64);
                seed(&mut cpu, 2, 44);
                if in_slot {
                    bus.write_u32(ENTRY, j(0x02, DATA)).unwrap();
                    bus.write_u32(ENTRY + 4, instruction).unwrap();
                    cpu.step(&mut bus).unwrap();
                } else {
                    bus.write_u32(ENTRY, instruction).unwrap();
                }
                assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                assert_eq!(bus.read_u128(DATA).unwrap(), u128::MAX);
            }
        }
    }

    #[test]
    fn sync_types_are_explicit_ordered_bus_nops() {
        let instructions: Vec<_> = (0..32).map(|stype| r(0, 0, 0, stype, 0x0f)).collect();
        let (mut cpu, mut bus) = machine(&instructions);
        seed(&mut cpu, 1, 123);
        cpu.hi = 456;
        cpu.lo = 789;
        bus.write_u128(DATA, UPPER).unwrap();
        let registers = cpu.registers;
        for retired in 1..=32 {
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.registers, registers);
            assert_eq!((cpu.hi(), cpu.lo()), (456, 789));
            assert_eq!(cpu.instructions_retired(), retired);
            assert_eq!(cpu.pc(), ENTRY + retired as u32 * 4);
            assert!(!cpu.in_delay_slot());
            assert_eq!(bus.read_u128(DATA).unwrap(), UPPER);
        }
    }

    #[test]
    fn sync_in_taken_and_untaken_branch_slots_faults_precisely() {
        let (_, mut bus) = machine(&[]);
        bus.write_u128(DATA, UPPER).unwrap();
        for (branch, taken) in [(0x04, true), (0x05, false)] {
            for stype in 0..32 {
                let mut cpu = Cpu::new(ENTRY);
                seed(&mut cpu, 1, 123);
                let instruction = r(0, 0, 0, stype, 0x0f);
                bus.write_u32(ENTRY, i(branch, 0, 0, 3)).unwrap();
                bus.write_u32(ENTRY + 4, instruction).unwrap();
                let code = bus.read_u64(ENTRY).unwrap();
                cpu.step(&mut bus).unwrap();
                let fault = assert_fault(&mut cpu, &mut bus, FaultKind::UnsupportedInstruction);
                assert_eq!(fault.pc, ENTRY + 4);
                assert_eq!(fault.instruction, Some(instruction));
                assert!(fault.in_delay_slot);
                assert_eq!(cpu.instructions_retired(), 1);
                assert_eq!(bus.read_u128(DATA).unwrap(), UPPER);
                assert_eq!(bus.read_u64(ENTRY).unwrap(), code);
                // Repair only the slot; its pending target/fallthrough survives.
                bus.write_u32(ENTRY + 4, 0).unwrap();
                cpu.step(&mut bus).unwrap();
                assert_eq!(cpu.pc(), ENTRY + if taken { 16 } else { 8 });
                assert!(!cpu.in_delay_slot());
                assert_eq!(cpu.instructions_retired(), 2);
            }
        }
    }

    #[test]
    fn fault_display_and_error_source_include_actionable_context() {
        let (mut cpu, mut bus) = machine(&[j(0x02, DATA), i(0x23, 0, 0, 1)]);
        cpu.step(&mut bus).unwrap();
        let fault = cpu.step(&mut bus).unwrap_err();
        let display = fault.to_string();
        assert!(display.contains("0x00001004"));
        assert!(display.contains("0x8c000001"));
        assert!(display.contains("delay slot"));
        assert!(std::error::Error::source(&fault).is_some());
        let fetch = CpuFault {
            instruction: None,
            ..fault
        };
        assert!(fetch.to_string().contains("instruction fetch"));
        let syscall = CpuFault {
            kind: FaultKind::Syscall { code: 0xabcde },
            ..fault
        };
        assert!(syscall.to_string().contains("0xabcde"));
        assert!(std::error::Error::source(&syscall).is_none());
        assert!(FaultKind::BranchInDelaySlot
            .to_string()
            .contains("branch/jump"));
        assert!(FaultKind::UnsupportedInstruction
            .to_string()
            .contains("unsupported"));
        assert!(FaultKind::Overflow.to_string().contains("overflow"));
        assert!(FaultKind::Breakpoint { code: 7 }
            .to_string()
            .contains("0x00007"));
    }

    #[test]
    fn small_integer_program_sums_counts_and_stores_before_breakpoint() {
        let (mut cpu, mut bus) = machine(&[
            i(0x09, 0, 1, 5),
            i(0x09, 0, 2, 0),
            r(2, 1, 2, 0, 0x21),
            i(0x09, 1, 1, -1),
            i(0x05, 1, 0, -3),
            i(0x09, 3, 3, 1),
            i(0x2b, 0, 2, DATA as i16),
            (123 << 6) | 0x0d,
        ]);
        for _ in 0..23 {
            cpu.step(&mut bus).unwrap();
        }
        assert_eq!(cpu.register(1), Some(0));
        assert_eq!(cpu.register(2), Some(15));
        assert_eq!(cpu.register(3), Some(5));
        assert_eq!(bus.read_u32(DATA).unwrap(), 15);
        assert_eq!(cpu.instructions_retired(), 23);
        assert_eq!(cpu.pc(), ENTRY + 28);
        assert_fault(&mut cpu, &mut bus, FaultKind::Breakpoint { code: 123 });
    }
}
