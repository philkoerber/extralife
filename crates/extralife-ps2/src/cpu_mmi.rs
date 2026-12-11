// SPDX-License-Identifier: MIT
// RustEE MIT reference: Copyright (c) 2025 Joel Bueno, commit
// 4e97a47af00fcd7c5589e21498407065c6f76773, librustee/src/ee/interpreter.rs.
// See cpu.rs and ../THIRD_PARTY_NOTICES.md. No other emulator source consulted.
// Independently implemented against EE Core Instruction Set Manual v6.0:
// https://docs.alexrp.com/mips/ee_insns.pdf, pp.138,140,142–153,155,157,
// 176,189–191,203–208,252–253,256–258,285–286.
// Packed arithmetic: pp.158–174,177–188,222–225,235–238,270–284.
// PLZCW and packed shifts: pp.215,261–269. PABS saturates MIN to MAX
// (pp.158–159); it is not a wrapping absolute value.
// Opcode groups cross-checked with https://psi-rockin.github.io/ps2tek/.

use super::{divide_word, multiply_word, sign_extend_word, Cpu, FaultKind};

impl Cpu {
    pub(super) fn execute_mmi(&mut self, instruction: u32) -> Result<(), FaultKind> {
        let rs = ((instruction >> 21) & 31) as usize;
        let rt = ((instruction >> 16) & 31) as usize;
        let rd = ((instruction >> 11) & 31) as usize;
        let subfunction = (instruction >> 6) & 31;
        let function = instruction & 63;
        // All 128 bits must be captured before rd is written (rd may alias rs/rt).
        let a = self.registers[rs];
        let b = self.registers[rt];
        let value = match (function, subfunction) {
            (0x00 | 0x01 | 0x18 | 0x19 | 0x20 | 0x21, 0) => {
                // MADD/U, MULT/U1, MADD/U1: the accumulator is two low WORDS,
                // not two concatenated 64-bit registers. Discard carry bit 64.
                let secondary = !matches!(function, 0x00 | 0x01);
                let (hi, lo) = if secondary {
                    (self.hi1, self.lo1)
                } else {
                    (self.hi, self.lo)
                };
                let product = multiply_word(a as u32, b as u32, function & 1 != 0);
                let result = if matches!(function, 0x18 | 0x19) {
                    product
                } else {
                    let accumulator = (u64::from(hi as u32) << 32) | u64::from(lo as u32);
                    accumulator.wrapping_add(product)
                };
                let hi = sign_extend_word((result >> 32) as u32);
                let lo = sign_extend_word(result as u32);
                if secondary {
                    (self.hi1, self.lo1) = (hi, lo);
                } else {
                    (self.hi, self.lo) = (hi, lo);
                }
                self.write_scalar(rd, lo);
                return Ok(());
            }
            (0x04, 0) if rt == 0 => {
                let low = leading_sign_count(a as u32);
                let high = leading_sign_count((a >> 32) as u32);
                // PLZCW only replaces the low doubleword, unlike most MMI.
                self.write_scalar(rd, (u64::from(high) << 32) | u64::from(low));
                return Ok(());
            }
            (0x10 | 0x12, 0) if rs == 0 && rt == 0 => {
                self.write_scalar(rd, if function == 0x10 { self.hi1 } else { self.lo1 });
                return Ok(());
            }
            (0x11 | 0x13, 0) if rt == 0 && rd == 0 => {
                if function == 0x11 {
                    self.hi1 = a as u64;
                } else {
                    self.lo1 = a as u64;
                }
                return Ok(());
            }
            (0x1a | 0x1b, 0) if rd == 0 => {
                (self.lo1, self.hi1) = divide_word(a as u32, b as u32, function == 0x1b);
                return Ok(());
            }
            (0x08, 0x00) => lanes::<32>(a, b, u32::wrapping_add), // PADDW
            (0x08, 0x04) => lanes::<16>(a, b, u32::wrapping_add), // PADDH
            (0x08, 0x08) => lanes::<8>(a, b, u32::wrapping_add),  // PADDB
            (0x08, 0x01) => lanes::<32>(a, b, u32::wrapping_sub), // PSUBW
            (0x08, 0x05) => lanes::<16>(a, b, u32::wrapping_sub), // PSUBH
            (0x08, 0x09) => lanes::<8>(a, b, u32::wrapping_sub),  // PSUBB
            (0x08, 0x10) => lanes::<32>(a, b, |x, y| (x as i32).saturating_add(y as i32) as u32),
            (0x08, 0x14) => lanes::<16>(a, b, |x, y| (x as i16).saturating_add(y as i16) as u32),
            (0x08, 0x18) => lanes::<8>(a, b, |x, y| (x as i8).saturating_add(y as i8) as u32),
            (0x08, 0x11) => lanes::<32>(a, b, |x, y| (x as i32).saturating_sub(y as i32) as u32),
            (0x08, 0x15) => lanes::<16>(a, b, |x, y| (x as i16).saturating_sub(y as i16) as u32),
            (0x08, 0x19) => lanes::<8>(a, b, |x, y| (x as i8).saturating_sub(y as i8) as u32),
            (0x28, 0x10) => lanes::<32>(a, b, u32::saturating_add), // PADDUW
            (0x28, 0x14) => lanes::<16>(a, b, |x, y| (x as u16).saturating_add(y as u16) as u32),
            (0x28, 0x18) => lanes::<8>(a, b, |x, y| (x as u8).saturating_add(y as u8) as u32),
            (0x28, 0x11) => lanes::<32>(a, b, u32::saturating_sub), // PSUBUW
            (0x28, 0x15) => lanes::<16>(a, b, |x, y| (x as u16).saturating_sub(y as u16) as u32),
            (0x28, 0x19) => lanes::<8>(a, b, |x, y| (x as u8).saturating_sub(y as u8) as u32),
            (0x08, 0x02) => lanes::<32>(
                a,
                b,
                |x, y| if (x as i32) > (y as i32) { u32::MAX } else { 0 },
            ),
            (0x08, 0x06) => lanes::<16>(
                a,
                b,
                |x, y| if (x as i16) > (y as i16) { u32::MAX } else { 0 },
            ),
            (0x08, 0x0a) => lanes::<8>(
                a,
                b,
                |x, y| if (x as i8) > (y as i8) { u32::MAX } else { 0 },
            ),
            (0x28, 0x02) => lanes::<32>(a, b, |x, y| if x == y { u32::MAX } else { 0 }),
            (0x28, 0x06) => lanes::<16>(a, b, |x, y| if x == y { u32::MAX } else { 0 }),
            (0x28, 0x0a) => lanes::<8>(a, b, |x, y| if x == y { u32::MAX } else { 0 }),
            (0x08, 0x03) => lanes::<32>(a, b, |x, y| (x as i32).max(y as i32) as u32),
            (0x08, 0x07) => lanes::<16>(a, b, |x, y| (x as i16).max(y as i16) as u32),
            (0x28, 0x03) => lanes::<32>(a, b, |x, y| (x as i32).min(y as i32) as u32),
            (0x28, 0x07) => lanes::<16>(a, b, |x, y| (x as i16).min(y as i16) as u32),
            (0x28, 0x01) if rs == 0 => lanes::<32>(0, b, |_, y| (y as i32).saturating_abs() as u32),
            (0x28, 0x05) if rs == 0 => lanes::<16>(0, b, |_, y| (y as i16).saturating_abs() as u32),
            (0x34, _) if rs == 0 => lanes::<16>(0, b, |_, y| y << (subfunction & 15)),
            // pp.264,267 explicitly leave counts 16..31 undefined. Keep those
            // cases unsupported rather than guessing their hardware behavior.
            (0x36, 0..=15) if rs == 0 => lanes::<16>(0, b, |_, y| y >> subfunction),
            (0x37, 0..=15) if rs == 0 => {
                lanes::<16>(0, b, |_, y| ((y as i16) >> subfunction) as u32)
            }
            (0x3c, _) if rs == 0 => lanes::<32>(0, b, |_, y| y << subfunction),
            (0x3e, _) if rs == 0 => lanes::<32>(0, b, |_, y| y >> subfunction),
            (0x3f, _) if rs == 0 => lanes::<32>(0, b, |_, y| ((y as i32) >> subfunction) as u32),
            (0x09, 0x02) => shift_words(a, b, |word, amount| word << amount), // PSLLVW
            (0x09, 0x03) => shift_words(a, b, |word, amount| word >> amount), // PSRLVW
            (0x29, 0x03) => shift_words(a, b, |word, amount| ((word as i32) >> amount) as u32),
            (0x08, 0x12) => interleave::<32>(a, b, false), // PEXTLW
            (0x08, 0x16) => interleave::<16>(a, b, false), // PEXTLH
            (0x08, 0x1a) => interleave::<8>(a, b, false),  // PEXTLB
            (0x28, 0x12) => interleave::<32>(a, b, true),  // PEXTUW
            (0x28, 0x16) => interleave::<16>(a, b, true),  // PEXTUH
            (0x28, 0x1a) => interleave::<8>(a, b, true),   // PEXTUB
            (0x08, 0x13) => pack::<32>(a, b),              // PPACW
            (0x08, 0x17) => pack::<16>(a, b),              // PPACH
            (0x08, 0x1b) => pack::<8>(a, b),               // PPACB
            (0x09, 0x0e) => (a << 64) | u128::from(b as u64), // PCPYLD
            // PCPYUD reverses the source order compared to PCPYLD (p.191).
            (0x29, 0x0e) => (b & !(u64::MAX as u128)) | (a >> 64),
            (0x29, 0x1b) if rs == 0 => {
                let repeat = 0x0001_0001_0001_0001u128;
                ((b & 0xffff) * repeat) | ((((b >> 64) & 0xffff) * repeat) << 64)
            }
            (0x09, 0x12) => a & b,    // PAND
            (0x09, 0x13) => a ^ b,    // PXOR
            (0x29, 0x12) => a | b,    // POR
            (0x29, 0x13) => !(a | b), // PNOR
            (0x28, 0x1b) => {
                // MTSAB/H establish a logical bit count in 0..=120. Pipeline
                // scheduling hazards are not modeled by this untimed CPU.
                // MFSA/MTSA remain unsupported: their opaque physical encoding
                // is not specified by the permitted references (pp.148,151).
                if self.sa == 0 {
                    b
                } else {
                    (b >> self.sa) | (a << (128 - self.sa))
                }
            }
            _ => return Err(FaultKind::UnsupportedInstruction),
        };
        if rd != 0 {
            self.registers[rd] = value;
        }
        Ok(())
    }
}

// Only instantiated for 8/16/32-bit lanes. Mask both inputs and every result:
// carries, borrows, and signed casts must never spill into an adjacent lane.
fn lanes<const BITS: u32>(a: u128, b: u128, operation: impl Fn(u32, u32) -> u32) -> u128 {
    let mask = (1u128 << BITS) - 1;
    let mut result = 0;
    for lane in 0..128 / BITS {
        let shift = lane * BITS;
        let x = ((a >> shift) & mask) as u32;
        let y = ((b >> shift) & mask) as u32;
        result |= (u128::from(operation(x, y)) & mask) << shift;
    }
    result
}

fn leading_sign_count(word: u32) -> u32 {
    if (word as i32) < 0 {
        word.leading_ones() - 1
    } else {
        word.leading_zeros() - 1
    }
}

fn shift_words(a: u128, b: u128, operation: impl Fn(u32, u32) -> u32) -> u128 {
    let mut result = 0;
    // Variable word shifts operate on words 0 and 2, not all four words, and
    // sign-extend even the logical-shift results into their doublewords.
    for shift in [0, 64] {
        let amount = (a >> shift) as u32 & 31;
        let word = operation((b >> shift) as u32, amount);
        result |= u128::from(sign_extend_word(word)) << shift;
    }
    result
}

fn interleave<const BITS: u32>(a: u128, b: u128, upper: bool) -> u128 {
    let source_offset = if upper { 64 } else { 0 };
    let mask = (1u128 << BITS) - 1;
    let mut result = 0;
    for lane in 0..64 / BITS {
        let source_shift = source_offset + lane * BITS;
        let target_shift = lane * BITS * 2;
        result |= ((b >> source_shift) & mask) << target_shift;
        result |= ((a >> source_shift) & mask) << (target_shift + BITS);
    }
    result
}

fn pack<const BITS: u32>(a: u128, b: u128) -> u128 {
    let mask = (1u128 << BITS) - 1;
    let mut result = 0;
    for lane in 0..64 / BITS {
        let source_shift = lane * BITS * 2;
        let target_shift = lane * BITS;
        result |= ((b >> source_shift) & mask) << target_shift;
        result |= ((a >> source_shift) & mask) << (target_shift + 64);
    }
    result
}
