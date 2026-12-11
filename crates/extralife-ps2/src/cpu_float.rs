// SPDX-License-Identifier: MIT
// Independently implemented integer-only EE-format add/subtract model.
// Semantics: EE Core User's Manual v6.0, https://docs.alexrp.com/mips/ee.pdf,
// pp.156 (finite format), 158–159 (flags), 162–165 (exception results, signed
// zeros, rounding). Instruction definitions: https://docs.alexrp.com/mips/ee_insns.pdf,
// pp.343–344,377–378. No emulator arithmetic implementation was used: the pinned
// MIT RustEE reference has only a COP1 dispatch stub (see cpu_cop1.rs).
//
// IMPORTANT: this models exact addition followed by truncation toward zero,
// with the documented EE finite exponent range and input/output flushing.
// It is NOT hardware-exact: the manual pp.164–165 explicitly allows differences
// from mathematical round-toward-zero, usually in the LSB, but does not specify
// enough internal precision details to reproduce those differences. The tail
// information below belongs to this software model, not a claim about EE guard,
// round, or sticky hardware bits. No host floating-point arithmetic is used.

const SIGN: u32 = 0x8000_0000;
const FRACTION: u32 = 0x007f_ffff;
const HIDDEN: u32 = 0x0080_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AddSubResult {
    pub(super) bits: u32,
    pub(super) overflow: bool,
    pub(super) underflow: bool,
}

impl AddSubResult {
    fn exact(bits: u32) -> Self {
        Self {
            bits,
            overflow: false,
            underflow: false,
        }
    }
}

fn flush_input(bits: u32) -> u32 {
    if bits & 0x7f80_0000 == 0 {
        bits & SIGN
    } else {
        bits
    }
}

fn shift_right_jam(value: u64, shift: u32) -> u64 {
    match shift {
        0 => value,
        1..=63 => (value >> shift) | u64::from(value & ((1_u64 << shift) - 1) != 0),
        _ => u64::from(value != 0),
    }
}

pub(super) fn add_sub(a: u32, b: u32, subtract: bool) -> AddSubResult {
    let a = flush_input(a);
    let b = flush_input(b ^ if subtract { SIGN } else { 0 });
    let (large, small) = if a & !SIGN >= b & !SIGN {
        (a, b)
    } else {
        (b, a)
    };
    if large & !SIGN == 0 {
        // Only two negative effective zero operands produce negative zero.
        return AddSubResult::exact(a & b & SIGN);
    }
    if small & !SIGN == 0 {
        return AddSubResult::exact(large);
    }

    let large_exp = (large >> 23) & 255;
    let small_exp = (small >> 23) & 255;
    let large_sig = u64::from((large & FRACTION) | HIDDEN) << 3;
    let small_sig = shift_right_jam(
        u64::from((small & FRACTION) | HIDDEN) << 3,
        large_exp - small_exp,
    );
    // Retain a nonzero tail even across huge exponent gaps. Otherwise e.g.
    // 1 - minimum_normal would incorrectly round to 1 instead of its predecessor.
    // Alignment is exact when cancellation can expose many low bits (gap <= 1).
    // For larger gaps, at most one left normalization is needed, so the jammed
    // low bit is discarded, but its carry/borrow affects truncation correctly.
    let significand = if (large ^ small) & SIGN == 0 {
        large_sig + small_sig
    } else {
        large_sig - small_sig
    };
    if significand == 0 {
        return AddSubResult::exact(0);
    }

    let sign = large & SIGN;
    let top = 63 - significand.leading_zeros();
    let exponent = large_exp as i32 + top as i32 - 26;
    if exponent > 255 {
        return AddSubResult {
            bits: sign | 0x7fff_ffff,
            overflow: true,
            underflow: false,
        };
    }
    if exponent < 1 {
        return AddSubResult {
            bits: sign,
            overflow: false,
            underflow: true,
        };
    }

    let truncated = if top >= 23 {
        significand >> (top - 23)
    } else {
        significand << (23 - top)
    };
    AddSubResult::exact(sign | ((exponent as u32) << 23) | (truncated as u32 & FRACTION))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Independent exact-rational oracle: every finite EE operand is an integer
    // numerator times 2^-149. Store that numerator as individual binary digits,
    // with enough space for the largest sum, and use ordinary carry/borrow. This
    // does not share alignment, jam, or normalization logic with the u64 model.
    fn reference(a: u32, b: u32, subtract: bool) -> AddSubResult {
        fn numerator(bits: u32) -> [u8; 280] {
            let mut digits = [0; 280];
            let exponent = ((bits >> 23) & 255) as usize;
            if exponent != 0 {
                let significand = (bits & 0x007f_ffff) | 0x0080_0000;
                for bit in 0..24 {
                    digits[exponent - 1 + bit] = ((significand >> bit) & 1) as u8;
                }
            }
            digits
        }

        let a_sign = a >> 31;
        let b_sign = (b >> 31) ^ u32::from(subtract);
        let left = numerator(a);
        let right = numerator(b);
        let mut digits = [0_u8; 280];
        let sign;
        if a_sign == b_sign {
            sign = a_sign;
            let mut carry = 0;
            for bit in 0..280 {
                let sum = left[bit] + right[bit] + carry;
                digits[bit] = sum & 1;
                carry = sum >> 1;
            }
            assert_eq!(carry, 0);
        } else {
            let (larger, smaller) = if left.iter().rev().cmp(right.iter().rev()).is_lt() {
                sign = b_sign;
                (right, left)
            } else {
                sign = a_sign;
                (left, right)
            };
            let mut borrow = 0_i8;
            for bit in 0..280 {
                let difference = larger[bit] as i8 - smaller[bit] as i8 - borrow;
                digits[bit] = (difference & 1) as u8;
                borrow = i8::from(difference < 0);
            }
            assert_eq!(borrow, 0);
        }
        let Some(top) = digits.iter().rposition(|digit| *digit != 0) else {
            return AddSubResult {
                bits: (a_sign & b_sign) << 31,
                overflow: false,
                underflow: false,
            };
        };
        let (magnitude, overflow, underflow) = if top > 277 {
            (0x7fff_ffff, true, false)
        } else if top < 23 {
            (0, false, true)
        } else {
            let mut significand = 0_u32;
            for offset in 0..24 {
                significand |= u32::from(digits[top - offset]) << (23 - offset);
            }
            (
                ((top as u32 - 22) << 23) | (significand & 0x007f_ffff),
                false,
                false,
            )
        };
        AddSubResult {
            bits: (sign << 31) | magnitude,
            overflow,
            underflow,
        }
    }

    fn check(a: u32, b: u32, subtract: bool, bits: u32, overflow: bool, underflow: bool) {
        let expected = AddSubResult {
            bits,
            overflow,
            underflow,
        };
        assert_eq!(
            add_sub(a, b, subtract),
            expected,
            "a={a:08x}, b={b:08x}, subtract={subtract}"
        );
        assert_eq!(
            reference(a, b, subtract),
            expected,
            "oracle/table disagreement"
        );
    }

    fn check_reference(a: u32, b: u32) {
        for subtract in [false, true] {
            assert_eq!(
                add_sub(a, b, subtract),
                reference(a, b, subtract),
                "a={a:08x}, b={b:08x}, subtract={subtract}"
            );
        }
    }

    #[test]
    fn finite_add_subtract_and_operand_order() {
        for (a, b, subtract, expected) in [
            (0x3f80_0000, 0x3f80_0000, false, 0x4000_0000), // 1 + 1 = 2
            (0x3f80_0000, 0x4000_0000, false, 0x4040_0000), // 1 + 2 = 3
            (0x4000_0000, 0x3f80_0000, false, 0x4040_0000),
            (0x3f80_0000, 0x4040_0000, true, 0xc000_0000), // 1 - 3 = -2
            (0x4040_0000, 0x3f80_0000, true, 0x4000_0000),
            (0xbf80_0000, 0xc000_0000, false, 0xc040_0000),
            (0xbf80_0000, 0xc000_0000, true, 0x3f80_0000),
            (0x3fc0_0000, 0xbf00_0000, false, 0x3f80_0000), // 1.5 - 0.5 = 1
            (0x3fc0_0000, 0xbf00_0000, true, 0x4000_0000),
        ] {
            check(a, b, subtract, expected, false, false);
        }
    }

    #[test]
    fn signed_zero_tables_include_flushed_input_denormals_without_underflow() {
        for (a_sign, b_sign, add_sign, sub_sign) in [
            (0, 0, 0, 0),
            (0, SIGN, 0, 0),
            (SIGN, 0, 0, SIGN),
            (SIGN, SIGN, SIGN, 0),
        ] {
            for a_payload in [0, 1, 0x0040_0000, 0x007f_ffff] {
                for b_payload in [0, 1, 0x0040_0000, 0x007f_ffff] {
                    let a = a_sign | a_payload;
                    let b = b_sign | b_payload;
                    check(a, b, false, add_sign, false, false);
                    check(a, b, true, sub_sign, false, false);
                }
            }
        }
        for zero in [0, 1, 0x007f_ffff, SIGN, SIGN | 1, SIGN | 0x007f_ffff] {
            for nonzero in [0x0080_0000, 0x3f80_0000, 0x7fff_ffff, 0xffc1_2345] {
                check(nonzero, zero, false, nonzero, false, false);
                check(nonzero, zero, true, nonzero, false, false);
                check(zero, nonzero, false, nonzero, false, false);
                check(zero, nonzero, true, nonzero ^ SIGN, false, false);
            }
        }
    }

    #[test]
    fn exact_cancellation_is_positive_zero_for_every_finite_exponent() {
        for exponent in 1..=255 {
            for fraction in [0, 1, 0x003f_ffff, 0x007f_ffff] {
                for sign in [0, SIGN] {
                    let bits = sign | (exponent << 23) | fraction;
                    check(bits, bits, true, 0, false, false);
                    check(bits, bits ^ SIGN, false, 0, false, false);
                }
            }
        }
    }

    #[test]
    fn truncation_retains_borrows_from_tiny_opposite_sign_operands() {
        // 2^-24, 2^-25 and minimum normal must all decrement 1's predecessor
        // when subtracted; they must not round up when added.
        for tiny in [0x3380_0000, 0x3300_0000, 0x0080_0000] {
            check(0x3f80_0000, tiny, false, 0x3f80_0000, false, false);
            check(0x3f80_0000, tiny, true, 0x3f7f_ffff, false, false);
            check(0xbf80_0000, tiny, false, 0xbf7f_ffff, false, false);
            check(0xbf80_0000, tiny, true, 0xbf80_0000, false, false);
            check(tiny, 0xbf80_0000, false, 0xbf7f_ffff, false, false);
        }
        check(0x3f80_0001, 0x3300_0000, true, 0x3f80_0000, false, false);
        check(0x3f80_0001, 0x3380_0000, false, 0x3f80_0001, false, false);
        check(0x3fff_ffff, 0x3380_0000, false, 0x3fff_ffff, false, false);
        check(0x3fff_ffff, 0x3400_0000, false, 0x4000_0000, false, false);
    }

    #[test]
    fn exponent_255_is_finite_and_only_exponent_overflow_sets_o() {
        for (a, b, subtract, expected, overflow) in [
            (0x7f80_0000, 0, false, 0x7f80_0000, false),
            (0x7fc1_2345, 0, false, 0x7fc1_2345, false),
            (0x7f80_0000, 0x7f80_0000, false, 0x7fff_ffff, true),
            (0x7f7f_ffff, 0x7f7f_ffff, false, 0x7fff_ffff, false),
            (0x7fff_ffff, 0x0080_0000, false, 0x7fff_ffff, false),
            (0x7fff_ffff, 0x7380_0000, false, 0x7fff_ffff, false), // half ULP
            (0x7fff_ffff, 0x7400_0000, false, 0x7fff_ffff, true),  // whole ULP
            (0x7f80_0000, 0x7f7f_ffff, true, 0x7380_0000, false),
            (0x7fff_ffff, 0x7f80_0000, true, 0x7f7f_fffe, false),
            (0x7f80_0000, 0x0080_0000, true, 0x7f7f_ffff, false),
        ] {
            check(a, b, subtract, expected, overflow, false);
            check(
                a ^ SIGN,
                b ^ SIGN,
                subtract,
                expected ^ SIGN,
                overflow,
                false,
            );
        }
        check(0x7fff_ffff, 0xffff_ffff, true, 0x7fff_ffff, true, false);
        check(0xffff_ffff, 0x7fff_ffff, true, 0xffff_ffff, true, false);
    }

    #[test]
    fn nonzero_result_underflow_flushes_with_sign_but_zero_and_input_flush_do_not() {
        for (a, b, expected, underflow) in [
            (0x0080_0001, 0x0080_0000, 0, true),
            (0x0080_0000, 0x0080_0001, SIGN, true),
            (0x00ff_ffff, 0x0080_0000, 0, true),
            (0x0100_0000, 0x00ff_ffff, 0, true),
            (0x0100_0000, 0x0080_0000, 0x0080_0000, false),
            (0x0080_0000, 0x0100_0000, 0x8080_0000, false),
            (0x0080_0000, 0x0080_0000, 0, false),
            (0x0080_0000, 0x007f_ffff, 0x0080_0000, false),
            (0x007f_ffff, 0x0080_0000, 0x8080_0000, false),
        ] {
            check(a, b, true, expected, false, underflow);
            check(a, b ^ SIGN, false, expected, false, underflow);
        }
        check(0x0080_0000, 0x0080_0000, false, 0x0100_0000, false, false);
    }

    #[test]
    fn every_exponent_gap_and_alignment_word_boundary_matches_exact_rationals() {
        for gap in 0..=254 {
            for (large_fraction, small_fraction) in [
                (0, 0),
                (0, 0x007f_ffff),
                (0x007f_ffff, 0),
                (1, 0x007f_fffe),
                (0x007f_ffff, 0x007f_ffff),
            ] {
                for signs in 0..4 {
                    let a = ((signs & 1) << 31) | (255 << 23) | large_fraction;
                    let b = ((signs >> 1) << 31) | ((255 - gap) << 23) | small_fraction;
                    check_reference(a, b);
                    check_reference(b, a);
                }
            }
        }
    }

    #[test]
    fn near_cancellation_and_exponent_boundaries_match_exact_rationals() {
        for exponent in 1..=255 {
            for fraction in [0, 1, 0x003f_ffff, 0x0040_0000, 0x007f_fffe, 0x007f_ffff] {
                let a = (exponent << 23) | fraction;
                for delta in -3..=3 {
                    let b = (i64::from(a) + delta).clamp(0, 0x7fff_ffff) as u32;
                    check_reference(a, b);
                    check_reference(a, b ^ SIGN);
                }
            }
        }
    }

    #[test]
    fn deterministic_raw_bit_pairs_match_independent_exact_rational_oracle() {
        fn next(state: &mut u32) -> u32 {
            *state ^= *state << 13;
            *state ^= *state >> 17;
            *state ^= *state << 5;
            *state
        }
        let mut state = 0x6a09_e667;
        for _ in 0..20_000 {
            let a = next(&mut state);
            let b = next(&mut state);
            check_reference(a, b);
        }
    }
}
