//! Synchronous, unmasked GIF PATH3: PACKED A+D and NOP only.
//!
//! This parser does not model the hardware 16-qword FIFO, masks, path arbitration,
//! DMA, or timing. `is_idle` means only that the next qword will be a GIFtag.
//! EOP is a packet boundary, never a frame event, FINISH, or a reset.
//!
//! Original decoding from PS2tek, GIFtags / GIF Data Formats:
//! <https://psi-rockin.github.io/ps2tek/>.
//! MIT RustEE reference consulted: cakehonolulu/RustEE commit
//! 4e97a47af00fcd7c5589e21498407065c6f76773, librustee/src/gif/mod.rs.
//! Copyright (c) 2025 Joel Bueno. The full MIT permission/warranty notice is
//! retained in ../THIRD_PARTY_NOTICES.md. No GPL/Play! implementation is used.

use crate::gs::{GraphicsError, Gs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Packed {
    remaining: u32,
    descriptors: u64,
    nreg: u8,
    index: u8,
    eop: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GifPath3 {
    packed: Option<Packed>,
    packet_open: bool,
}

impl GifPath3 {
    /// Reset only GIF parsing. In particular, this does not clear GS local memory.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// True between tags, even when the previous tag did not end its packet.
    pub fn is_idle(&self) -> bool {
        self.packed.is_none()
    }

    /// Accept one complete 128-bit FIFO write. Errors leave both GS and GIF
    /// unchanged; earlier successfully submitted qwords remain committed.
    pub fn push_qword(&mut self, q: u128, gs: &mut Gs) -> Result<(), GraphicsError> {
        let mut next = *self;
        next.consume(q, gs)?;
        *self = next;
        Ok(())
    }

    fn consume(&mut self, q: u128, gs: &mut Gs) -> Result<(), GraphicsError> {
        if let Some(mut packed) = self.packed {
            let descriptor = ((packed.descriptors >> (packed.index * 4)) & 0xf) as u8;
            match descriptor {
                // Only bits 64..71 are the address. The low doubleword has the
                // GS layout, not the special PACKED RGBA/XYZ descriptor layout.
                0xe => gs.write_ad((q >> 64) as u8, q as u64)?,
                0xf => {}
                _ => return Err(GraphicsError::UnsupportedGifDescriptor { descriptor }),
            }
            // No fallible work may follow a successful GS write.
            packed.remaining -= 1;
            packed.index += 1;
            if packed.index == packed.nreg {
                packed.index = 0;
            }
            if packed.remaining == 0 {
                self.packed = None;
                if packed.eop {
                    self.packet_open = false;
                }
            } else {
                self.packed = Some(packed);
            }
            return Ok(());
        }

        let low = q as u64;
        let nloop = (low & 0x7fff) as u32;
        let eop = low & (1 << 15) != 0;
        if nloop == 0 {
            // PRE, FLG, NREG and descriptors are all ignored for an empty tag.
            if eop {
                self.packet_open = false;
            }
            return Ok(());
        }
        let format = ((low >> 58) & 3) as u8;
        if format != 0 {
            return Err(GraphicsError::UnsupportedGifFormat { format });
        }
        let raw_nreg = ((low >> 60) & 15) as u8;
        let nreg = if raw_nreg == 0 { 16 } else { raw_nreg };
        let descriptors = (q >> 64) as u64;
        for i in 0..nreg {
            let descriptor = ((descriptors >> (i * 4)) & 15) as u8;
            if !matches!(descriptor, 0xe | 0xf) {
                return Err(GraphicsError::UnsupportedGifDescriptor { descriptor });
            }
        }
        // Validate the whole tag before PRE can reset GS primitive assembly.
        // A+D supplies Q itself; no special PACKED RGBA/STQ Q shadow is needed.
        if low & (1 << 46) != 0 {
            gs.write_ad(0, (low >> 47) & 0x7ff)?;
        }
        self.packet_open = true;
        self.packed = Some(Packed {
            remaining: nloop * u32::from(nreg),
            descriptors,
            nreg,
            index: 0,
            eop,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gs::{VramView, VRAM_SIZE};

    const COLOR: u64 = 0x3f80_0000_8040_2010;

    fn tag(loops: u16, nreg: u8, descriptors: u64, eop: bool, prim: Option<u16>) -> u128 {
        u128::from(loops)
            | (u128::from(eop) << 15)
            | (u128::from(nreg & 15) << 60)
            | (u128::from(descriptors) << 64)
            | prim.map_or(0, |p| (1 << 46) | (u128::from(p) << 47))
    }
    fn ad(register: u8, data: u64) -> u128 {
        u128::from(data) | (u128::from(register) << 64)
    }
    fn xyz(x: u16, y: u16) -> u64 {
        u64::from(x) | (u64::from(y) << 16)
    }
    fn configured(primitive: u64) -> Gs {
        let mut gs = Gs::default();
        for (register, value) in [
            (0x1a, 1),
            (0x4c, 1 << 16),
            (0x18, 0),
            (0x40, (63 << 16) | (63 << 48)),
            (0x47, 0x30000),
            (0x4e, 1 << 32),
            (0x00, primitive),
            (0x01, COLOR),
        ] {
            gs.write_ad(register, value).unwrap();
        }
        gs
    }
    fn image(gs: &Gs, width: u16, height: u16) -> Vec<u8> {
        gs.read_psmct32_rect(VramView {
            base_pointer: 0,
            buffer_width: 1,
            x: 0,
            y: 0,
            width,
            height,
            opaque_alpha: false,
        })
        .unwrap()
    }
    fn rejected(gif: &mut GifPath3, gs: &mut Gs, q: u128) -> GraphicsError {
        let before_gif = *gif;
        let before_gs = gs.clone();
        let error = gif.push_qword(q, gs).unwrap_err();
        assert_eq!(*gif, before_gif);
        assert!(
            gs == &before_gs,
            "qword failure changed GS registers, assembly or VRAM"
        );
        assert_eq!(gif.push_qword(q, gs), Err(error));
        assert_eq!(*gif, before_gif);
        assert!(gs == &before_gs, "retry changed GS");
        error
    }

    #[test]
    fn ad_packet_configures_and_draws_a_real_swizzled_sprite() {
        let mut gif = GifPath3::default();
        let mut gs = Gs::default();
        let writes = [
            (0x1a, 1),
            (0x4c, 1 << 16),
            (0x18, 0),
            (0x40, (63 << 16) | (63 << 48)),
            (0x47, 0x30000),
            (0x4e, 1 << 32),
            (0x4a, 0),
            (0x00, 6),
            (0x01, COLOR),
            (0x05, xyz(0, 16)),
            (0x05, xyz(32, 48)),
        ];
        gif.push_qword(tag(writes.len() as u16, 1, 0xe, true, None), &mut gs)
            .unwrap();
        for (i, (register, value)) in writes.into_iter().enumerate() {
            assert!(!gif.is_idle());
            gif.push_qword(ad(register, value), &mut gs).unwrap();
            assert_eq!(gif.is_idle(), i == writes.len() - 1);
        }
        assert!(!gif.packet_open);
        assert_eq!(
            &gs.vram()[8..16],
            &[0x10, 0x20, 0x40, 0x80, 0x10, 0x20, 0x40, 0x80]
        );
        assert_eq!(
            &gs.vram()[64..72],
            &[0x10, 0x20, 0x40, 0x80, 0x10, 0x20, 0x40, 0x80]
        );
        let result = image(&gs, 3, 4);
        for (i, rgba) in result.chunks_exact(4).enumerate() {
            assert_eq!(
                rgba,
                if i % 3 < 2 && (1..3).contains(&(i / 3)) {
                    &[0x10, 0x20, 0x40, 0x80]
                } else {
                    &[0; 4]
                }
            );
        }
    }

    #[test]
    fn nreg_descriptors_are_little_endian_repeated_per_loop_and_nop_consumes() {
        let mut gif = GifPath3::default();
        let mut gs = configured(0);
        gif.push_qword(tag(2, 2, 0xef, true, None), &mut gs)
            .unwrap();
        // Descriptor order is F,E,F,E; tag-shaped NOP payload is not another tag.
        gif.push_qword(u128::MAX, &mut gs).unwrap();
        gif.push_qword(ad(1, 0x8877_6655), &mut gs).unwrap();
        gif.push_qword(ad(1, 0xffff_ffff), &mut gs).unwrap();
        gif.push_qword(ad(5, 0), &mut gs).unwrap();
        assert!(gif.is_idle());
        assert_eq!(image(&gs, 1, 1), [0x55, 0x66, 0x77, 0x88]);
    }

    #[test]
    fn zero_nreg_is_sixteen_and_counts_do_not_overflow() {
        let mut gif = GifPath3::default();
        let mut gs = Gs::default();
        gif.push_qword(tag(2, 0, u64::MAX, true, None), &mut gs)
            .unwrap();
        for i in 0..32 {
            assert!(!gif.is_idle());
            gif.push_qword(u128::MAX, &mut gs).unwrap();
            assert_eq!(gif.is_idle(), i == 31);
        }
        gif.push_qword(tag(0x7fff, 0, u64::MAX, false, None), &mut gs)
            .unwrap();
        assert_eq!(gif.packed.unwrap().remaining, 0x7fff * 16);
        assert_eq!(gif.packed.unwrap().nreg, 16);
    }

    #[test]
    fn unused_descriptors_are_ignored_but_used_unknown_descriptors_fail_before_pre() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        gs.write_ad(5, xyz(0, 0)).unwrap();
        assert_eq!(
            rejected(&mut gif, &mut gs, tag(1, 2, 0x1e, true, Some(0))),
            GraphicsError::UnsupportedGifDescriptor { descriptor: 1 }
        );
        gif.push_qword(tag(1, 1, 0x0123_4567_89ab_cdef, true, None), &mut gs)
            .unwrap();
        gif.push_qword(0, &mut gs).unwrap(); // Only low F descriptor used.
        gs.write_ad(5, xyz(16, 16)).unwrap(); // Failed PRE did not discard first vertex.
        assert_ne!(image(&gs, 1, 1), [0; 4]);
    }

    #[test]
    fn all_other_formats_rejected_atomically_even_with_pre() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        gs.write_ad(5, 0).unwrap();
        for format in 1..=3 {
            assert_eq!(
                rejected(
                    &mut gif,
                    &mut gs,
                    tag(1, 1, 0xe, true, Some(0)) | (u128::from(format) << 58)
                ),
                GraphicsError::UnsupportedGifFormat { format }
            );
        }
    }

    #[test]
    fn zero_nloop_ignores_format_pre_nreg_and_descriptors_except_eop() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        gs.write_ad(5, 0).unwrap();
        let before = gs.clone();
        let empty_bad = tag(0, 0, 0, false, Some(7)) | (3 << 58);
        gif.push_qword(empty_bad, &mut gs).unwrap();
        assert!(gif.is_idle());
        assert!(gs == before);
        gif.push_qword(tag(1, 1, 0xf, false, None), &mut gs)
            .unwrap();
        gif.push_qword(0, &mut gs).unwrap();
        assert!(gif.packet_open);
        gif.push_qword(empty_bad | (1 << 15), &mut gs).unwrap();
        assert!(!gif.packet_open);
        assert!(gs == before);
    }

    #[test]
    fn pre_sets_prim_and_resets_assembly_before_payload() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        gs.write_ad(5, 0).unwrap();
        gif.push_qword(tag(1, 1, 0xe, true, Some(0)), &mut gs)
            .unwrap();
        gif.push_qword(ad(5, xyz(16, 16)), &mut gs).unwrap();
        assert_eq!(
            image(&gs, 2, 2),
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x20, 0x40, 0x80]
        );
        rejected(&mut gif, &mut gs, tag(1, 1, 0xe, true, Some(4)));
    }

    #[test]
    fn eop_never_resets_gs_assembly_and_idle_does_not_mean_packet_end() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        gif.push_qword(tag(1, 1, 0xe, true, None), &mut gs).unwrap();
        gif.push_qword(ad(5, 0), &mut gs).unwrap();
        assert!(gif.is_idle());
        assert!(!gif.packet_open);
        assert!(gs.vram().iter().all(|&b| b == 0));
        gif.push_qword(tag(1, 1, 0xe, false, None), &mut gs)
            .unwrap();
        gif.push_qword(ad(5, xyz(16, 16)), &mut gs).unwrap();
        assert!(gif.is_idle());
        assert!(gif.packet_open);
        assert_eq!(image(&gs, 1, 1), [0x10, 0x20, 0x40, 0x80]);
    }

    #[test]
    fn ad_address_uses_only_one_byte_and_data_uses_gs_doubleword_layout() {
        let mut gif = GifPath3::default();
        let mut gs = configured(0);
        gif.push_qword(tag(2, 1, 0xe, true, None), &mut gs).unwrap();
        gif.push_qword(ad(1, 0x7fc0_0001_7856_3412) | (u128::MAX << 72), &mut gs)
            .unwrap();
        gif.push_qword(
            ad(5, xyz(16, 0) | (0x1234_5678 << 32)) | (u128::MAX << 72),
            &mut gs,
        )
        .unwrap();
        assert_eq!(image(&gs, 2, 1), [0, 0, 0, 0, 0x12, 0x34, 0x56, 0x78]);
    }

    #[test]
    fn unknown_ad_register_failure_preserves_parser_gs_and_prior_success() {
        let mut gif = GifPath3::default();
        let mut gs = configured(0);
        gs.write_ad(5, 0).unwrap();
        gif.push_qword(tag(2, 1, 0xe, true, None), &mut gs).unwrap();
        gif.push_qword(ad(1, 0x1122_3344), &mut gs).unwrap();
        assert_eq!(
            rejected(&mut gif, &mut gs, ad(0xff, 123)),
            GraphicsError::UnsupportedRegister { register: 0xff }
        );
        gif.push_qword(ad(5, xyz(16, 0)), &mut gs).unwrap();
        assert!(gif.is_idle());
        assert_eq!(
            image(&gs, 2, 1),
            [0x10, 0x20, 0x40, 0x80, 0x44, 0x33, 0x22, 0x11]
        );
    }

    #[test]
    fn draw_failure_is_atomic_over_entire_vram_and_pending_parser() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        // Populate actual distant VRAM before exercising a failing draw.
        gs.write_ad(0x4c, 400 | (1 << 16)).unwrap();
        gs.write_ad(5, 0).unwrap();
        gs.write_ad(5, xyz(32, 32)).unwrap();
        gs.write_ad(0x4c, 511 | (1 << 16)).unwrap();
        gif.push_qword(tag(2, 1, 0xe, true, None), &mut gs).unwrap();
        gif.push_qword(ad(5, 0), &mut gs).unwrap();
        assert_eq!(gs.vram().len(), VRAM_SIZE);
        assert_eq!(
            rejected(&mut gif, &mut gs, ad(5, xyz(32, 33 * 16))),
            GraphicsError::VramOutOfBounds
        );
        // Same payload slot can be retried with an in-bounds second vertex.
        gif.push_qword(ad(5, xyz(32, 32)), &mut gs).unwrap();
        assert!(gif.is_idle());
        assert_eq!(
            &gs.vram()[511 * 8192..511 * 8192 + 4],
            &[0x10, 0x20, 0x40, 0x80]
        );
        assert_eq!(
            &gs.vram()[400 * 8192..400 * 8192 + 4],
            &[0x10, 0x20, 0x40, 0x80]
        );
    }

    #[test]
    fn pre_triangle_and_xyz3_suppression_work_through_ad() {
        let mut gif = GifPath3::default();
        let mut gs = configured(6);
        gs.write_ad(5, xyz(16, 16)).unwrap(); // PRE must discard this sprite vertex.
        gif.push_qword(tag(6, 1, 0xe, true, Some(3)), &mut gs)
            .unwrap();
        for (register, position) in [(5, xyz(0, 0)), (5, xyz(48, 0)), (0x0d, xyz(0, 48))] {
            gif.push_qword(ad(register, position), &mut gs).unwrap();
        }
        assert!(!gif.is_idle());
        assert!(gs.vram().iter().all(|&b| b == 0));
        for position in [xyz(0, 0), xyz(48, 0), xyz(0, 48)] {
            gif.push_qword(ad(5, position), &mut gs).unwrap();
        }
        assert!(gif.is_idle());
        for (i, rgba) in image(&gs, 4, 4).chunks_exact(4).enumerate() {
            assert_eq!(
                rgba,
                if i % 4 + i / 4 < 3 {
                    &[0x10, 0x20, 0x40, 0x80]
                } else {
                    &[0; 4]
                }
            );
        }
    }

    #[test]
    fn reset_discards_partial_packet_without_touching_gs() {
        let mut gif = GifPath3::default();
        let mut gs = configured(0);
        gs.write_ad(5, 0).unwrap();
        gif.push_qword(tag(2, 2, 0xee, false, None), &mut gs)
            .unwrap();
        gif.push_qword(ad(1, 123), &mut gs).unwrap();
        let before = gs.clone();
        gif.reset();
        assert_eq!(gif, GifPath3::default());
        assert!(gif.is_idle());
        assert!(gs == before);
        gif.push_qword(tag(1, 1, 0xf, true, None), &mut gs).unwrap();
        gif.push_qword(0, &mut gs).unwrap();
        assert!(gif.is_idle());
    }
}
