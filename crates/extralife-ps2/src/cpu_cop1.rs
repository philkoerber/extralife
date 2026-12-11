// SPDX-License-Identifier: MIT
// Only emulator reference consulted: RustEE (MIT), Copyright (c) 2025 Joel Bueno,
// commit 4e97a47af00fcd7c5589e21498407065c6f76773, librustee/src/ee/{mod.rs,
// interpreter.rs}. See ../THIRD_PARTY_NOTICES.md. Its COP1 dispatch stub is NOT
// adopted; unsupported operations must fault, not retire as NOPs.
// Independently implemented against EE Core Instruction Set Manual v6.0:
// https://docs.alexrp.com/mips/ee_insns.pdf, pp.342–344,353–354,358,364,366,371,
// 374,377–379.
// Register layout, access, and initialization: EE Core User's Manual v6.0,
// https://docs.alexrp.com/mips/ee.pdf, pp.157–159,164. PS2tek was also consulted:
// https://psi-rockin.github.io/ps2tek/ (EE COP1 register/format overview).
// Add/subtract use the integer-only model in cpu_float.rs; see its explicit
// hardware-rounding limitations. Other floating-point arithmetic still faults.

use super::{float, Cpu, FaultKind};

// EE User's Manual, fig.8-5 and table 8-2: bits 24 and 0 are hardwired one;
// C[23], I/D/O/U[17:14], SI/SD/SO/SU[6:3] are r/w and initially zero.
pub(super) const FCR31_RESET: u32 = 0x0100_0001;
const FCR31_WRITABLE: u32 = 0x0083_c078;
const FCR31_CAUSE_OU: u32 = (1 << 15) | (1 << 14);

impl Cpu {
    pub(super) fn execute_cop1(&mut self, instruction: u32) -> Result<(), FaultKind> {
        let format = (instruction >> 21) & 31;
        let rt = ((instruction >> 16) & 31) as usize;
        let fs = ((instruction >> 11) & 31) as usize;
        let fd = ((instruction >> 6) & 31) as usize;
        let function = instruction & 63;
        let transfer_encoding = instruction & 0x7ff == 0;
        match format {
            0x00 if transfer_encoding => self.write_word(rt, self.fprs[fs]), // MFC1
            0x04 if transfer_encoding => self.fprs[fs] = self.registers[rt] as u32, // MTC1
            0x02 if transfer_encoding && fs == 31 => self.write_word(rt, self.fcr31), // CFC1
            0x06 if transfer_encoding && fs == 31 => {
                // CTC1 can clear sticky flags, but cannot alter reserved/fixed bits.
                self.fcr31 = (self.registers[rt] as u32 & FCR31_WRITABLE) | FCR31_RESET;
            }
            0x10 if matches!(function, 0x00 | 0x01)
                || (matches!(function, 0x18 | 0x19) && fd == 0) =>
            {
                // ADDA/SUBA overwrite ACC with fs +/- ft; they do not add ACC.
                // Read both operands before a potentially aliased FPR write.
                let result = float::add_sub(self.fprs[fs], self.fprs[rt], function & 1 != 0);
                if function & 0x18 != 0 {
                    self.fpu_acc = result.bits;
                } else {
                    self.fprs[fd] = result.bits;
                }
                // Only O/U causes are assigned by these four instructions.
                // Sticky SO/SU accumulate; C, I/D, SI/SD, and fixed bits survive.
                self.fcr31 &= !FCR31_CAUSE_OU;
                if result.overflow {
                    self.fcr31 |= (1 << 15) | (1 << 4);
                }
                if result.underflow {
                    self.fcr31 |= (1 << 14) | (1 << 3);
                }
            }
            0x10 if rt == 0 => {
                // Capture before writing to allow fd == fs. No floating-point
                // conversion, denormal flushing, or NaN-payload normalization.
                let bits = self.fprs[fs];
                let value = match function {
                    0x05 => bits & 0x7fff_ffff, // ABS.S
                    0x06 => bits,               // MOV.S
                    0x07 => bits ^ 0x8000_0000, // NEG.S
                    _ => return Err(FaultKind::UnsupportedInstruction),
                };
                self.fprs[fd] = value;
                if function != 0x06 {
                    // Instruction manual pp.342,374: clear O/U cause flags,
                    // not the sticky flags, I/D cause flags, or condition bit.
                    self.fcr31 &= !FCR31_CAUSE_OU;
                }
            }
            // FCR1..30 are reserved; CTC1 is defined only for FCR31. FCR0's
            // implementation ID is 0x2e, but its revision is chip-dependent
            // (table 8-1) and not modeled by the pinned reference. Leave CFC1
            // FCR0 unsupported rather than inventing a processor identity.
            // Other formats/arithmetic, comparisons, branches, and nonzero
            // reserved fd fields in ADDA/SUBA all fault.
            _ => return Err(FaultKind::UnsupportedInstruction),
        }
        Ok(())
    }
}
