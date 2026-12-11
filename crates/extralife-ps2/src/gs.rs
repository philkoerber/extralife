//! Bounded, synchronous GS drawing into real PSMCT32 local memory.
//!
//! This is not a PCRTC, a frame scheduler, or a general GS implementation.
//! Only flat points, independent triangles and untextured sprites are supported.
//! Coordinates after XYOFFSET must fit signed 12.4; point half-pixel ties and
//! local-memory wraparound are deliberately unsupported. Limits bound a single
//! operation, not the total work of an EE instruction-budget run.
//!
//! Original algorithms derived from PS2tek <https://psi-rockin.github.io/ps2tek/>
//! and GS User's Manual v6.0 (April 2002), pp.23-24,38,43-46,66-72,106,110,
//! 116-124,136-141,162-164. Documentation, not redistributed implementation code:
//! <https://raw.githubusercontent.com/DarrenRainey/PS2-Programming-Docs/b13fb347ceebd3f71a0ce978adb15b60c64ed6ec/GS_Users_Manual.pdf>.
//!
//! MIT RustEE reference consulted: cakehonolulu/RustEE commit
//! 4e97a47af00fcd7c5589e21498407065c6f76773, librustee/src/gs/mod.rs and
//! librustee/src/gs/software_renderer.rs. Copyright (c) 2025 Joel Bueno.
//! The full MIT permission/warranty notice is retained in
//! ../THIRD_PARTY_NOTICES.md. No upstream renderer/swizzle code is translated.

use std::fmt;

pub const VRAM_SIZE: usize = 4 * 1024 * 1024;
pub const MAX_RASTER_PIXELS: usize = 1024 * 1024;
pub const MAX_VIEW_PIXELS: usize = 1024 * 1024;
const WINDOW_SIZE: u32 = 2048;
const PAGE_SIZE: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicsError {
    UnsupportedRegister { register: u8 },
    UnsupportedGifFormat { format: u8 },
    UnsupportedGifDescriptor { descriptor: u8 },
    UnsupportedState { reason: &'static str },
    InvalidState { reason: &'static str },
    VramOutOfBounds,
    PixelLimitExceeded { pixels: usize, limit: usize },
    AllocationFailed,
}

impl fmt::Display for GraphicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedRegister { register } => {
                write!(f, "unsupported GS register {register:#04x}")
            }
            Self::UnsupportedGifFormat { format } => {
                write!(
                    f,
                    "unsupported GIF format {format}; only PACKED is supported"
                )
            }
            Self::UnsupportedGifDescriptor { descriptor } => {
                write!(f, "unsupported PACKED GIF descriptor {descriptor:#x}")
            }
            Self::UnsupportedState { reason } => write!(f, "unsupported graphics state: {reason}"),
            Self::InvalidState { reason } => write!(f, "invalid graphics state: {reason}"),
            Self::VramOutOfBounds => f.write_str("GS local-memory wraparound is unsupported"),
            Self::PixelLimitExceeded { pixels, limit } => {
                write!(
                    f,
                    "graphics operation covers {pixels} candidate pixels; limit is {limit}"
                )
            }
            Self::AllocationFailed => f.write_str("could not allocate GS debugger image"),
        }
    }
}

impl std::error::Error for GraphicsError {}

/// An explicit debugger interpretation of VRAM, independent of drawing state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VramView {
    /// Base in 8192-byte pages, not bytes or pixels.
    pub base_pointer: u16,
    /// Pitch in units of 64 pixels. This is not a clipping width.
    pub buffer_width: u8,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Force alpha to 255 in the returned image only; preserve VRAM alpha.
    pub opaque_alpha: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Vertex {
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Context {
    xyoffset: u64,
    scissor: u64,
    frame: u64,
    test: u64,
    zbuf: u64,
    fba: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Registers {
    prim: u16,
    prmode: u16,
    prmodecont: bool,
    rgbaq: u64,
    contexts: [Context; 2],
    vertices: [Vertex; 3],
    vertex_count: u8,
}

// Full-machine snapshots are available only to tests. The production GS is not
// Clone: transactional writes copy Registers, never the 4 MiB local memory.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub struct Gs {
    registers: Registers,
    vram: Box<[u8]>,
}

impl Default for Gs {
    fn default() -> Self {
        Self {
            registers: Registers::default(),
            vram: vec![0; VRAM_SIZE].into_boxed_slice(),
        }
    }
}

impl Gs {
    /// Deterministic runner reset, not an emulation of the privileged CSR reset.
    pub fn reset(&mut self) {
        self.registers = Registers::default();
        self.vram.fill(0);
    }

    /// One 64-bit internal GS write, as carried by a PACKED A+D payload.
    /// On error every register, pending vertex and VRAM byte is unchanged.
    pub fn write_ad(&mut self, register: u8, data: u64) -> Result<(), GraphicsError> {
        let mut next = self.registers;
        let draw = next.write_ad(register, data)?;
        if let Some(draw) = draw {
            draw.rasterize(&mut self.vram);
        }
        self.registers = next;
        Ok(())
    }

    pub fn vram(&self) -> &[u8] {
        &self.vram
    }

    /// Return row-major RGBA bytes deswizzled from the requested local memory.
    /// This is a debugger view, not a display-register-selected scanout/frame.
    pub fn read_psmct32_rect(&self, view: VramView) -> Result<Vec<u8>, GraphicsError> {
        let rect = Rect {
            x0: u32::from(view.x),
            y0: u32::from(view.y),
            x1: u32::from(view.x) + u32::from(view.width),
            y1: u32::from(view.y) + u32::from(view.height),
        };
        let pixels = preflight_rect(view.base_pointer, view.buffer_width, rect, MAX_VIEW_PIXELS)?;
        let size = pixels
            .checked_mul(4)
            .ok_or(GraphicsError::AllocationFailed)?;
        let mut image = Vec::new();
        image
            .try_reserve_exact(size)
            .map_err(|_| GraphicsError::AllocationFailed)?;
        image.resize(size, 0);
        let mut output = 0;
        for y in rect.y0..rect.y1 {
            for x in rect.x0..rect.x1 {
                let address = psmct32_address(view.base_pointer, view.buffer_width, x, y);
                image[output..output + 4].copy_from_slice(&self.vram[address..address + 4]);
                if view.opaque_alpha {
                    image[output + 3] = 255;
                }
                output += 4;
            }
        }
        Ok(image)
    }
}

fn unsupported(reason: &'static str) -> GraphicsError {
    GraphicsError::UnsupportedState { reason }
}

fn validate_frame(frame: u64) -> Result<(), GraphicsError> {
    if (frame >> 24) & 0x3f != 0 {
        return Err(unsupported("FRAME must use PSMCT32"));
    }
    if !(1..=32).contains(&((frame >> 16) & 0x3f)) {
        return Err(GraphicsError::InvalidState {
            reason: "FRAME.FBW must be 1..=32",
        });
    }
    Ok(())
}

fn validate_test(test: u64) -> Result<(), GraphicsError> {
    if test & (1 << 16) == 0 || (test >> 17) & 3 != 1 {
        return Err(unsupported("TEST requires ZTE=1 and ZTST=ALWAYS"));
    }
    Ok(())
}

fn validate_zbuf(zbuf: u64) -> Result<(), GraphicsError> {
    if zbuf & (1 << 32) == 0 || (zbuf >> 24) & 0xf != 0 {
        return Err(unsupported(
            "ZBUF requires PSMZ32 and ZMSK=1 (no depth access)",
        ));
    }
    Ok(())
}

impl Registers {
    fn attributes(&self) -> u16 {
        if self.prmodecont {
            self.prim
        } else {
            self.prmode
        }
    }

    fn context(&self) -> Context {
        self.contexts[((self.attributes() >> 9) & 1) as usize]
    }

    fn validate_primitive(&self) -> Result<(), GraphicsError> {
        let kind = self.prim & 7;
        if !matches!(kind, 0 | 3 | 6) {
            return Err(unsupported(
                "only points, independent triangles and sprites are supported",
            ));
        }
        // Point/sprite shading is always flat and their AA1 setting is ignored.
        let forbidden = 0x470 | if kind == 3 { 0x88 } else { 0 };
        if self.attributes() & forbidden != 0 {
            return Err(unsupported(
                "texture, fog, blending, FIX, triangle Gouraud/AA are unsupported",
            ));
        }
        Ok(())
    }

    fn write_ad(&mut self, register: u8, data: u64) -> Result<Option<DrawPlan>, GraphicsError> {
        match register {
            0x00 => {
                self.prim = (data & 0x7ff) as u16;
                self.validate_primitive()?;
                self.vertices = [Vertex::default(); 3];
                self.vertex_count = 0;
            }
            0x01 => self.rgbaq = data,
            0x05 | 0x0d => return self.kick(data, register == 0x05),
            0x18 | 0x19 => self.contexts[(register & 1) as usize].xyoffset = data,
            0x1a => {
                self.prmodecont = data & 1 != 0;
                self.validate_primitive()?;
            }
            0x1b => {
                self.prmode = (data & 0x7f8) as u16;
                self.validate_primitive()?;
            }
            0x40 | 0x41 => self.contexts[(register & 1) as usize].scissor = data,
            0x47 | 0x48 => {
                validate_test(data)?;
                self.contexts[(register - 0x47) as usize].test = data;
            }
            0x4a | 0x4b => self.contexts[(register & 1) as usize].fba = data & 1 != 0,
            0x4c | 0x4d => {
                validate_frame(data)?;
                self.contexts[(register & 1) as usize].frame = data;
            }
            0x4e | 0x4f => {
                validate_zbuf(data)?;
                self.contexts[(register & 1) as usize].zbuf = data;
            }
            // Only disabled scan masking, dithering and per-pixel blending are
            // accepted. COLCLAMP cannot change an unblended flat byte color.
            0x22 if data & 3 == 0 => {}
            0x45 | 0x49 if data & 1 == 0 => {}
            0x46 => {}
            0x22 | 0x45 | 0x49 => {
                return Err(unsupported("SCANMSK, DTHE and PABE must be disabled"))
            }
            _ => return Err(GraphicsError::UnsupportedRegister { register }),
        }
        Ok(None)
    }

    fn kick(&mut self, data: u64, draw: bool) -> Result<Option<DrawPlan>, GraphicsError> {
        self.validate_primitive()?;
        let context = self.context();
        let x = i32::from(data as u16) - i32::from(context.xyoffset as u16);
        let y = i32::from((data >> 16) as u16) - i32::from((context.xyoffset >> 32) as u16);
        if i16::try_from(x).is_err() || i16::try_from(y).is_err() {
            return Err(unsupported(
                "XYOFFSET subtraction must fit signed 12.4; overflow is unsupported",
            ));
        }
        self.vertices[self.vertex_count as usize] = Vertex { x, y };
        self.vertex_count += 1;
        let needed = match self.prim & 7 {
            0 => 1,
            3 => 3,
            _ => 2,
        };
        if self.vertex_count != needed {
            return Ok(None);
        }
        // XYZ3 consumes a complete independent primitive too, without drawing.
        self.vertex_count = 0;
        if draw {
            self.prepare_draw(context)
        } else {
            Ok(None)
        }
    }

    fn prepare_draw(&self, context: Context) -> Result<Option<DrawPlan>, GraphicsError> {
        validate_frame(context.frame)?;
        validate_test(context.test)?;
        validate_zbuf(context.zbuf)?;
        let [a, mut b, mut c] = self.vertices;
        let (coverage, bounds) = match self.prim & 7 {
            0 => {
                if a.x.rem_euclid(16) == 8 || a.y.rem_euclid(16) == 8 {
                    return Err(unsupported(
                        "point half-pixel tie rounding is not established",
                    ));
                }
                let x = (a.x + 8).div_euclid(16);
                let y = (a.y + 8).div_euclid(16);
                (Coverage::Solid, (x, y, x + 1, y + 1))
            }
            6 => (
                Coverage::Solid,
                (
                    ceil16(a.x.min(b.x)),
                    ceil16(a.y.min(b.y)),
                    ceil16(a.x.max(b.x)),
                    ceil16(a.y.max(b.y)),
                ),
            ),
            3 => {
                let area = Edge::new(a, b).value(c.x, c.y);
                if area == 0 {
                    return Ok(None);
                }
                if area < 0 {
                    std::mem::swap(&mut b, &mut c);
                }
                let edges = [Edge::new(a, b), Edge::new(b, c), Edge::new(c, a)];
                (
                    Coverage::Triangle(edges),
                    (
                        ceil16(a.x.min(b.x).min(c.x)),
                        ceil16(a.y.min(b.y).min(c.y)),
                        a.x.max(b.x).max(c.x).div_euclid(16) + 1,
                        a.y.max(b.y).max(c.y).div_euclid(16) + 1,
                    ),
                )
            }
            _ => return Err(unsupported("unsupported drawing primitive")),
        };
        let Some(rect) = clip(bounds, context.scissor) else {
            return Ok(None);
        };
        let base_pointer = (context.frame & 0x1ff) as u16;
        let buffer_width = ((context.frame >> 16) & 0x3f) as u8;
        preflight_rect(base_pointer, buffer_width, rect, MAX_RASTER_PIXELS)?;

        let mut mask = (context.frame >> 32) as u32;
        let color = self.rgbaq as u32;
        if context.test & 1 != 0 && !alpha_pass(color >> 24, context.test) {
            match (context.test >> 12) & 3 {
                0 | 2 => return Ok(None), // KEEP / ZB_ONLY with depth writes masked.
                1 => {}
                _ => mask |= 0xff00_0000, // RGB_ONLY (the remaining two-bit value).
            }
        }
        if mask == u32::MAX {
            return Ok(None);
        }
        Ok(Some(DrawPlan {
            rect,
            coverage,
            base_pointer,
            buffer_width,
            mask,
            color: color | (u32::from(context.fba) << 31),
            destination_alpha: if context.test & (1 << 14) != 0 {
                Some(context.test & (1 << 15) != 0)
            } else {
                None
            },
        }))
    }
}

fn alpha_pass(alpha: u32, test: u64) -> bool {
    let reference = ((test >> 4) & 255) as u32;
    match (test >> 1) & 7 {
        0 => false,
        1 => true,
        2 => alpha < reference,
        3 => alpha <= reference,
        4 => alpha == reference,
        5 => alpha >= reference,
        6 => alpha > reference,
        _ => alpha != reference,
    }
}

fn ceil16(value: i32) -> i32 {
    (value + 15).div_euclid(16)
}

#[derive(Clone, Copy)]
struct Rect {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

fn clip((x0, y0, x1, y1): (i32, i32, i32, i32), scissor: u64) -> Option<Rect> {
    let x0 = x0.max((scissor & 0x7ff) as i32);
    let y0 = y0.max(((scissor >> 32) & 0x7ff) as i32);
    let x1 = x1.min(((scissor >> 16) & 0x7ff) as i32 + 1);
    let y1 = y1.min(((scissor >> 48) & 0x7ff) as i32 + 1);
    (x0 < x1 && y0 < y1).then_some(Rect {
        x0: x0 as u32,
        y0: y0 as u32,
        x1: x1 as u32,
        y1: y1 as u32,
    })
}

fn preflight_rect(base: u16, pitch: u8, rect: Rect, limit: usize) -> Result<usize, GraphicsError> {
    if base >= 512 || !(1..=32).contains(&pitch) {
        return Err(GraphicsError::InvalidState {
            reason: "PSMCT32 requires FBP < 512 and FBW in 1..=32",
        });
    }
    if rect.x0 >= rect.x1 || rect.y0 >= rect.y1 || rect.x1 > WINDOW_SIZE || rect.y1 > WINDOW_SIZE {
        return Err(GraphicsError::InvalidState {
            reason: "rectangle must be nonempty and lie within 0..2048 on each axis",
        });
    }
    let pixels = ((rect.x1 - rect.x0) as usize)
        .checked_mul((rect.y1 - rect.y0) as usize)
        .ok_or(GraphicsError::InvalidState {
            reason: "rectangle size overflow",
        })?;
    if pixels > limit {
        return Err(GraphicsError::PixelLimitExceeded { pixels, limit });
    }
    // Page indices are monotonic in nonnegative X/Y. Every intra-page address
    // is <8192, so this bounds every raster access without walking or copying VRAM.
    let last_page = u32::from(base) + ((rect.y1 - 1) / 32) * u32::from(pitch) + (rect.x1 - 1) / 64;
    if last_page >= 512 {
        return Err(GraphicsError::VramOutOfBounds);
    }
    Ok(pixels)
}

// Numeric hardware layout facts, GS manual section 8.3.1, not an emulator table.
const BLOCK: [[usize; 8]; 4] = [
    [0, 1, 4, 5, 16, 17, 20, 21],
    [2, 3, 6, 7, 18, 19, 22, 23],
    [8, 9, 12, 13, 24, 25, 28, 29],
    [10, 11, 14, 15, 26, 27, 30, 31],
];
const WORD: [[usize; 8]; 2] = [[0, 1, 4, 5, 8, 9, 12, 13], [2, 3, 6, 7, 10, 11, 14, 15]];

fn psmct32_address(base: u16, pitch: u8, x: u32, y: u32) -> usize {
    let (x, y) = (x as usize, y as usize);
    let page = usize::from(base) + (y / 32) * usize::from(pitch) + x / 64;
    page * PAGE_SIZE
        + BLOCK[(y / 8) % 4][(x / 8) % 8] * 256
        + ((y / 2) % 4) * 64
        + WORD[y % 2][x % 8] * 4
}

#[derive(Clone, Copy)]
struct Edge {
    origin: Vertex,
    dx: i64,
    dy: i64,
    inclusive: bool,
}

impl Edge {
    fn new(a: Vertex, b: Vertex) -> Self {
        let dx = i64::from(b.x) - i64::from(a.x);
        let dy = i64::from(b.y) - i64::from(a.y);
        Self {
            origin: a,
            dx,
            dy,
            inclusive: dy < 0 || (dy == 0 && dx > 0),
        }
    }
    fn value(self, x: i32, y: i32) -> i64 {
        self.dx * (i64::from(y) - i64::from(self.origin.y))
            - self.dy * (i64::from(x) - i64::from(self.origin.x))
    }
}

#[derive(Clone, Copy)]
enum Coverage {
    Solid,
    Triangle([Edge; 3]),
}

struct DrawPlan {
    rect: Rect,
    coverage: Coverage,
    base_pointer: u16,
    buffer_width: u8,
    color: u32,
    mask: u32,
    destination_alpha: Option<bool>,
}

impl DrawPlan {
    // All fallible state, bounds and work checks precede this allocation-free pass.
    fn rasterize(self, vram: &mut [u8]) {
        for y in self.rect.y0..self.rect.y1 {
            for x in self.rect.x0..self.rect.x1 {
                if let Coverage::Triangle(edges) = self.coverage {
                    if !edges.iter().all(|edge| {
                        let value = edge.value((x * 16) as i32, (y * 16) as i32);
                        value > 0 || (value == 0 && edge.inclusive)
                    }) {
                        continue;
                    }
                }
                let address = psmct32_address(self.base_pointer, self.buffer_width, x, y);
                let old = u32::from_le_bytes([
                    vram[address],
                    vram[address + 1],
                    vram[address + 2],
                    vram[address + 3],
                ]);
                if let Some(expected) = self.destination_alpha {
                    if (old >> 31 != 0) != expected {
                        continue;
                    }
                }
                let color = (self.color & !self.mask) | (old & self.mask);
                vram[address..address + 4].copy_from_slice(&color.to_le_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_DEPTH: u64 = 0x30000;
    const COLOR: u32 = 0x8040_2010;

    fn scissor(x0: u16, y0: u16, x1: u16, y1: u16) -> u64 {
        u64::from(x0) | (u64::from(x1) << 16) | (u64::from(y0) << 32) | (u64::from(y1) << 48)
    }
    fn xyz(x: u16, y: u16) -> u64 {
        u64::from(x) | (u64::from(y) << 16)
    }
    fn setup_context(gs: &mut Gs, context: u8, base: u16, pitch: u8) {
        for (reg, value) in [
            (0x18, 0),
            (0x40, scissor(0, 0, 63, 63)),
            (0x4c, u64::from(base) | (u64::from(pitch) << 16)),
            (0x47, NO_DEPTH),
            (0x4e, 1 << 32),
            (0x4a, 0),
        ] {
            gs.write_ad(reg + context, value).unwrap();
        }
    }
    fn configured(primitive: u64) -> Gs {
        let mut gs = Gs::default();
        setup_context(&mut gs, 0, 0, 1);
        gs.write_ad(0x1a, 1).unwrap();
        gs.write_ad(0x00, primitive).unwrap();
        gs.write_ad(0x01, (0x3f80_0000 << 32) | u64::from(COLOR))
            .unwrap();
        gs
    }
    fn view(width: u16, height: u16) -> VramView {
        VramView {
            base_pointer: 0,
            buffer_width: 1,
            x: 0,
            y: 0,
            width,
            height,
            opaque_alpha: false,
        }
    }
    fn pixel(gs: &Gs, base: u16, pitch: u8, x: u32, y: u32) -> u32 {
        let address = psmct32_address(base, pitch, x, y);
        u32::from_le_bytes(gs.vram()[address..address + 4].try_into().unwrap())
    }
    fn rejected(gs: &mut Gs, register: u8, data: u64) -> GraphicsError {
        let before = gs.clone();
        let error = gs.write_ad(register, data).unwrap_err();
        assert!(
            gs == &before,
            "failed write changed registers, assembly or any VRAM byte"
        );
        assert_eq!(gs.write_ad(register, data), Err(error));
        assert!(gs == &before, "retry changed GS state");
        error
    }
    fn triangle(gs: &mut Gs, vertices: [(u16, u16); 3]) {
        gs.write_ad(0, 3).unwrap();
        for (x, y) in vertices {
            gs.write_ad(5, xyz(x, y)).unwrap();
        }
    }

    #[test]
    fn swizzle_golden_offsets_and_independent_bit_permutation() {
        for ((x, y), address) in [
            ((0, 0), 0),
            ((1, 0), 4),
            ((0, 1), 8),
            ((2, 0), 16),
            ((0, 2), 64),
            ((8, 0), 256),
            ((0, 8), 512),
            ((16, 0), 1024),
            ((0, 16), 2048),
            ((32, 0), 4096),
            ((63, 31), 8188),
            ((64, 0), 8192),
            ((0, 32), 16384),
        ] {
            assert_eq!(psmct32_address(0, 2, x, y), address);
        }
        for y in 0..32 {
            for x in 0..64 {
                let bits = [
                    (x, 0),
                    (y, 0),
                    (x, 1),
                    (x, 2),
                    (y, 1),
                    (y, 2),
                    (x, 3),
                    (y, 3),
                    (x, 4),
                    (y, 4),
                    (x, 5),
                ];
                let word: usize = bits
                    .iter()
                    .enumerate()
                    .map(|(i, (v, bit))| (((v >> bit) & 1) as usize) << i)
                    .sum();
                assert_eq!(psmct32_address(0, 1, x, y), word * 4);
            }
        }
    }

    #[test]
    fn swizzle_bijective_across_pages_and_nonzero_base() {
        let mut addresses = Vec::new();
        for y in 0..64 {
            for x in 0..128 {
                addresses.push(psmct32_address(7, 2, x, y));
            }
        }
        addresses.sort_unstable();
        assert_eq!(
            addresses,
            (7 * PAGE_SIZE..11 * PAGE_SIZE)
                .step_by(4)
                .collect::<Vec<_>>()
        );
        // Pitch is not a viewport: these two coordinates intentionally alias.
        assert_eq!(psmct32_address(0, 1, 64, 0), psmct32_address(0, 1, 0, 32));
    }

    #[test]
    fn rgba_bytes_q_ignored_zmsk_does_not_suppress_color_and_debug_alpha_is_explicit() {
        let mut gs = configured(0);
        gs.write_ad(1, (0x7fc0_0001 << 32) | u64::from(COLOR))
            .unwrap();
        gs.write_ad(5, xyz(0, 16) | (0xdead_beef << 32)).unwrap();
        assert_eq!(&gs.vram()[8..12], &[0x10, 0x20, 0x40, 0x80]);
        assert_eq!(&gs.vram()[256..260], &[0; 4]); // Not linear y*pitch+x.
        let raw = gs.read_psmct32_rect(view(1, 2)).unwrap();
        assert_eq!(&raw[4..], &[0x10, 0x20, 0x40, 0x80]);
        let opaque = gs
            .read_psmct32_rect(VramView {
                opaque_alpha: true,
                ..view(1, 2)
            })
            .unwrap();
        assert_eq!(&opaque[4..], &[0x10, 0x20, 0x40, 0xff]);
        assert_eq!(pixel(&gs, 0, 1, 0, 1), COLOR);
    }

    #[test]
    fn sprite_fractional_signed_bounds_and_second_vertex_color() {
        let mut gs = configured(6);
        gs.write_ad(0x18, 16 | (16 << 32)).unwrap();
        gs.write_ad(1, 0x1122_3344).unwrap();
        gs.write_ad(5, xyz(15, 15)).unwrap(); // Window -1/16, -1/16.
        gs.write_ad(1, u64::from(COLOR)).unwrap();
        gs.write_ad(5, xyz(33, 49)).unwrap(); // Window 17/16, 33/16.
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(
                    pixel(&gs, 0, 1, x, y),
                    if x < 2 && y < 3 { COLOR } else { 0 }
                );
            }
        }
        assert_eq!(gs.registers.vertex_count, 0);
    }

    #[test]
    fn sprite_integer_edges_reversed_diagonal_and_zero_area() {
        let mut gs = configured(6);
        gs.write_ad(5, xyz(32, 32)).unwrap();
        gs.write_ad(5, xyz(16, 16)).unwrap();
        assert_eq!(
            gs.read_psmct32_rect(view(3, 3))
                .unwrap()
                .chunks_exact(4)
                .filter(|p| *p != [0, 0, 0, 0])
                .count(),
            1
        );
        assert_eq!(pixel(&gs, 0, 1, 1, 1), COLOR);
        let before = gs.vram().to_vec();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        gs.write_ad(5, xyz(0, 48)).unwrap();
        assert_eq!(gs.vram(), before);
    }

    #[test]
    fn scissor_inclusive_empty_scissor_and_points_rejected_not_clamped() {
        let mut gs = configured(6);
        gs.write_ad(0x40, scissor(2, 1, 3, 2)).unwrap();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        gs.write_ad(5, xyz(80, 80)).unwrap();
        for y in 0..5 {
            for x in 0..5 {
                assert_eq!(
                    pixel(&gs, 0, 1, x, y),
                    if (2..=3).contains(&x) && (1..=2).contains(&y) {
                        COLOR
                    } else {
                        0
                    }
                );
            }
        }
        gs.write_ad(0, 0).unwrap();
        gs.write_ad(1, 0xffff_ffff).unwrap();
        let before = gs.vram().to_vec();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        assert_eq!(gs.vram(), before);
        gs.write_ad(0x40, scissor(4, 4, 3, 3)).unwrap();
        gs.write_ad(5, xyz(64, 64)).unwrap();
        assert_eq!(gs.vram(), before);
    }

    #[test]
    fn points_nearest_integer_centers_and_ambiguous_ties_atomic() {
        let mut gs = configured(0);
        gs.write_ad(5, xyz(7, 9)).unwrap();
        assert_eq!(pixel(&gs, 0, 1, 0, 1), COLOR);
        rejected(&mut gs, 5, xyz(8, 0));
        rejected(&mut gs, 5, xyz(0, 24));
        gs.write_ad(0x18, 16 | (16 << 32)).unwrap();
        gs.write_ad(5, xyz(15, 15)).unwrap();
        assert_eq!(pixel(&gs, 0, 1, 0, 0), COLOR);
    }

    #[test]
    fn triangles_use_integer_centers_and_shared_edges_exactly_once() {
        let mut gs = configured(3);
        triangle(&mut gs, [(0, 0), (64, 0), (0, 64)]);
        let first = gs.read_psmct32_rect(view(5, 5)).unwrap();
        gs.vram.fill(0);
        triangle(&mut gs, [(64, 0), (64, 64), (0, 64)]);
        let second = gs.read_psmct32_rect(view(5, 5)).unwrap();
        for (i, (a, b)) in first
            .chunks_exact(4)
            .zip(second.chunks_exact(4))
            .enumerate()
        {
            let hits = usize::from(a != [0; 4]) + usize::from(b != [0; 4]);
            assert_eq!(hits, usize::from(i % 5 < 4 && i / 5 < 4), "pixel {i}");
        }
        gs.vram.fill(0);
        triangle(&mut gs, [(0, 0), (0, 64), (64, 0)]);
        assert_eq!(gs.read_psmct32_rect(view(5, 5)).unwrap(), first);
    }

    #[test]
    fn triangles_fractional_flat_last_color_and_degenerate() {
        let mut gs = configured(3);
        for ((x, y), color) in [((1, 1), 1), ((1, 49), 2), ((49, 1), COLOR)] {
            gs.write_ad(1, u64::from(color)).unwrap();
            gs.write_ad(5, xyz(x, y)).unwrap();
        }
        for y in 0..4 {
            for x in 0..4 {
                let covered = matches!((x, y), (1, 1) | (2, 1) | (1, 2));
                assert_eq!(pixel(&gs, 0, 1, x, y), if covered { COLOR } else { 0 });
            }
        }
        let before = gs.vram().to_vec();
        triangle(&mut gs, [(0, 0), (16, 16), (32, 32)]);
        assert_eq!(gs.vram(), before);
    }

    #[test]
    fn xyz3_consumes_without_drawing_and_prim_always_resets_queue() {
        for (kind, count) in [(0, 1), (3, 3), (6, 2)] {
            let mut gs = configured(kind);
            for _ in 0..count - 1 {
                gs.write_ad(5, xyz(0, 0)).unwrap();
            }
            gs.write_ad(0x0d, xyz(32, 32)).unwrap();
            assert_eq!(gs.registers.vertex_count, 0);
            assert!(gs.vram().iter().all(|&b| b == 0));
        }
        let mut gs = configured(6);
        gs.write_ad(5, xyz(0, 0)).unwrap();
        gs.write_ad(0, 6).unwrap();
        gs.write_ad(5, xyz(16, 16)).unwrap();
        assert!(gs.vram().iter().all(|&b| b == 0));
        gs.write_ad(5, xyz(32, 32)).unwrap();
        assert_eq!(pixel(&gs, 0, 1, 1, 1), COLOR);
        assert_eq!(pixel(&gs, 0, 1, 0, 0), 0);
    }

    #[test]
    fn contexts_prmodecont_and_unsigned_offset_captured_at_each_kick() {
        let mut gs = configured(6);
        setup_context(&mut gs, 1, 1, 2);
        gs.write_ad(0x18, 0x7ff0 | (0x7ff0 << 32)).unwrap();
        gs.write_ad(5, xyz(0x8000, 0x8000)).unwrap(); // Window 1,1, not negative.
        gs.write_ad(0x19, 0x8000 | (0x8000 << 32)).unwrap();
        gs.write_ad(0x1b, (1 << 9) | 7).unwrap(); // PRMODE low bits do not select type.
        gs.write_ad(0x1a, 0).unwrap();
        gs.write_ad(5, xyz(0x8030, 0x8030)).unwrap(); // Window 3,3; draw in context 2.
        assert_eq!(pixel(&gs, 1, 2, 1, 1), COLOR);
        assert_eq!(pixel(&gs, 1, 2, 0, 0), 0);
        assert_eq!(pixel(&gs, 0, 1, 1, 1), 0);
        assert_eq!(gs.registers.vertex_count, 0);
    }

    #[test]
    fn effective_attributes_only_and_sprite_point_fixed_shading() {
        let mut gs = configured(3);
        gs.write_ad(0x1b, 1 << 4).unwrap(); // Inactive PRMODE may hold texture bit.
        rejected(&mut gs, 0x1a, 0);
        for bit in [3, 4, 5, 6, 7, 10] {
            rejected(&mut gs, 0, 3 | (1 << bit));
        }
        for kind in [0, 6] {
            gs.write_ad(0, kind | (1 << 3) | (1 << 7) | (1 << 8))
                .unwrap();
        }
        gs.write_ad(0x1b, 0).unwrap();
        gs.write_ad(0x1a, 0).unwrap();
        gs.write_ad(0, 3 | (1 << 4)).unwrap(); // Inactive PRIM attributes ignored.
        rejected(&mut gs, 0x1a, 1);
        for kind in [1, 2, 4, 5, 7] {
            rejected(&mut gs, 0, kind);
        }
    }

    #[test]
    fn frame_bit_masks_fba_and_masked_alpha() {
        let mut gs = configured(0);
        let old = 0x2596_7834u32;
        gs.vram[..4].copy_from_slice(&old.to_le_bytes());
        let mask = 0xf0f0_0f0fu32;
        gs.write_ad(0x4c, (u64::from(mask) << 32) | (1 << 16))
            .unwrap();
        gs.write_ad(1, 0x1234_5678).unwrap();
        gs.write_ad(0x4a, 1).unwrap();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        assert_eq!(pixel(&gs, 0, 1, 0, 0), (0x9234_5678 & !mask) | (old & mask));
        gs.write_ad(0x4c, (0xffff_ffff << 32) | (1 << 16)).unwrap();
        let before = gs.vram().to_vec();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        assert_eq!(gs.vram(), before);
    }

    #[test]
    fn all_alpha_comparisons_and_disabled_alpha() {
        let mut gs = configured(0);
        let expected = [
            [false; 5],
            [true; 5],
            [true, true, false, false, false],
            [true, true, true, false, false],
            [false, false, true, false, false],
            [false, false, true, true, true],
            [false, false, false, true, true],
            [true, true, false, true, true],
        ];
        for (method, outcomes) in expected.iter().enumerate() {
            for (alpha, pass) in [0, 127, 128, 129, 255].into_iter().zip(outcomes) {
                let color = (alpha << 24) | 0x010203u32;
                gs.vram[..4].fill(0);
                gs.write_ad(1, u64::from(color)).unwrap();
                gs.write_ad(0x47, NO_DEPTH | 1 | ((method as u64) << 1) | (128 << 4))
                    .unwrap();
                gs.write_ad(5, 0).unwrap();
                assert_eq!(pixel(&gs, 0, 1, 0, 0), if *pass { color } else { 0 });
            }
        }
        gs.write_ad(0x47, NO_DEPTH).unwrap(); // ATST=NEVER ignored with ATE=0.
        gs.write_ad(5, 0).unwrap();
        assert_ne!(pixel(&gs, 0, 1, 0, 0), 0);
    }

    #[test]
    fn alpha_failure_actions_date_uses_old_alpha_and_fba_is_after_tests() {
        let mut gs = configured(0);
        let old = 0x1122_3344u32;
        let source = 0x0055_6677u32;
        gs.write_ad(1, u64::from(source)).unwrap();
        gs.write_ad(0x4a, 1).unwrap();
        for (action, expected) in [old, source | 0x8000_0000, old, 0x1155_6677]
            .into_iter()
            .enumerate()
        {
            gs.vram[..4].copy_from_slice(&old.to_le_bytes());
            gs.write_ad(0x47, NO_DEPTH | 1 | ((action as u64) << 12))
                .unwrap();
            gs.write_ad(5, 0).unwrap();
            assert_eq!(pixel(&gs, 0, 1, 0, 0), expected);
        }
        for high_bit in [false, true] {
            for datm in [false, true] {
                let old = 0x0122_3344 | (u32::from(high_bit) << 31);
                gs.vram[..4].copy_from_slice(&old.to_le_bytes());
                gs.write_ad(0x47, NO_DEPTH | (1 << 14) | (u64::from(datm) << 15))
                    .unwrap();
                gs.write_ad(5, 0).unwrap();
                assert_eq!(
                    pixel(&gs, 0, 1, 0, 0),
                    if high_bit == datm {
                        source | 0x8000_0000
                    } else {
                        old
                    }
                );
            }
        }
        gs.vram[..4].copy_from_slice(&old.to_le_bytes());
        // Alpha before FBA is zero, so LESS 1 passes despite stored alpha 0x80.
        gs.write_ad(0x47, NO_DEPTH | 1 | (2 << 1) | (1 << 4))
            .unwrap();
        gs.write_ad(5, 0).unwrap();
        assert_eq!(pixel(&gs, 0, 1, 0, 0), source | 0x8000_0000);
    }

    #[test]
    fn invalid_registers_formats_and_depth_state_are_fully_atomic() {
        let mut gs = configured(6);
        for (i, byte) in gs.vram.iter_mut().enumerate() {
            *byte = (i.wrapping_mul(31) >> 9) as u8;
        }
        gs.write_ad(5, xyz(0, 0)).unwrap();
        for (reg, value) in [
            (0x02, 123),
            (0xff, 0),
            (0x4c, 0),
            (0x4c, 33 << 16),
            (0x4c, (1 << 24) | (1 << 16)),
            (0x47, 0),
            (0x47, 1 << 16),
            (0x47, (1 << 16) | (3 << 17)),
            (0x4e, 0),
            (0x4e, (1 << 32) | (1 << 24)),
            (0x22, 2),
            (0x45, 1),
            (0x49, 1),
            (0x05, xyz(0xffff, 0)),
        ] {
            rejected(&mut gs, reg, value);
        }
        for (reg, data) in [(0x22, 0), (0x45, 0), (0x49, 0), (0x46, 0), (0x46, 1)] {
            gs.write_ad(reg, data).unwrap();
        }
    }

    #[test]
    fn draw_preflight_wrap_failure_preserves_entire_vram_and_pending_vertex() {
        let mut gs = configured(6);
        gs.vram.fill(0xa5);
        gs.write_ad(0x4c, 511 | (1 << 16)).unwrap();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        assert_eq!(
            rejected(&mut gs, 5, xyz(32, 33 * 16)),
            GraphicsError::VramOutOfBounds
        );
        // Retry the same vertex after tightening scissor: only page 511 is touched.
        gs.write_ad(0x40, scissor(0, 0, 63, 31)).unwrap();
        gs.write_ad(5, xyz(32, 33 * 16)).unwrap();
        assert_eq!(pixel(&gs, 511, 1, 0, 31), COLOR);
        assert!(gs.vram()[..511 * PAGE_SIZE].iter().all(|&b| b == 0xa5));
    }

    #[test]
    fn raster_work_cap_is_atomic_even_when_pitch_aliases_keep_addresses_in_vram() {
        let mut gs = configured(6);
        gs.write_ad(0x40, scissor(0, 0, 2047, 2047)).unwrap();
        gs.write_ad(5, xyz(0, 0)).unwrap();
        assert_eq!(
            rejected(&mut gs, 5, xyz(1025 * 16, 1024 * 16)),
            GraphicsError::PixelLimitExceeded {
                pixels: 1025 * 1024,
                limit: MAX_RASTER_PIXELS
            }
        );
    }

    #[test]
    fn debugger_nonzero_origin_and_pitch_cross_four_pages() {
        let mut gs = configured(0);
        gs.write_ad(0x4c, 7 | (2 << 16)).unwrap();
        gs.write_ad(0x40, scissor(0, 0, 127, 63)).unwrap();
        let colors = [0x0123_4567u32, 0x8090_8070, 0xdead_beef, 0xffff_ffff];
        for ((x, y), color) in [(63, 31), (64, 31), (63, 32), (64, 32)]
            .into_iter()
            .zip(colors)
        {
            gs.write_ad(1, u64::from(color)).unwrap();
            gs.write_ad(5, xyz(x * 16, y * 16)).unwrap();
        }
        let expected: Vec<u8> = colors.into_iter().flat_map(u32::to_le_bytes).collect();
        assert_eq!(
            gs.read_psmct32_rect(VramView {
                base_pointer: 7,
                buffer_width: 2,
                x: 63,
                y: 31,
                width: 2,
                height: 2,
                opaque_alpha: false,
            })
            .unwrap(),
            expected
        );
        for (address, color) in [
            7 * PAGE_SIZE + 8188,
            8 * PAGE_SIZE + 2760,
            9 * PAGE_SIZE + 5428,
            10 * PAGE_SIZE,
        ]
        .into_iter()
        .zip(colors)
        {
            assert_eq!(&gs.vram()[address..address + 4], color.to_le_bytes());
        }
    }

    #[test]
    fn each_context_has_independent_pixel_controls_and_scissor() {
        let mut gs = configured(0);
        setup_context(&mut gs, 1, 3, 1);
        gs.write_ad(1, 0x0055_6677).unwrap();
        gs.write_ad(0x41, scissor(1, 1, 1, 1)).unwrap();
        gs.write_ad(0x4d, (0x0000_ff00 << 32) | (1 << 16) | 3)
            .unwrap();
        gs.write_ad(0x4b, 1).unwrap();
        gs.write_ad(0x48, NO_DEPTH | 1).unwrap(); // Context 2 alpha NEVER.
        gs.write_ad(0x1b, 1 << 9).unwrap();
        gs.write_ad(0x1a, 0).unwrap();
        gs.write_ad(5, xyz(16, 16)).unwrap();
        assert!(gs.vram().iter().all(|&b| b == 0));
        gs.write_ad(0x48, NO_DEPTH).unwrap();
        gs.write_ad(5, xyz(0, 0)).unwrap(); // Outside only context 2's scissor.
        assert!(gs.vram().iter().all(|&b| b == 0));
        gs.write_ad(5, xyz(16, 16)).unwrap();
        assert_eq!(pixel(&gs, 3, 1, 1, 1), 0x8055_0077);
        gs.write_ad(0x1b, 0).unwrap();
        gs.write_ad(5, xyz(16, 16)).unwrap();
        assert_eq!(pixel(&gs, 0, 1, 1, 1), 0x0055_6677);
        assert_eq!(pixel(&gs, 3, 1, 1, 1), 0x8055_0077);
    }

    #[test]
    fn debugger_rect_validates_all_spans_and_limits_without_mutation() {
        let gs = configured(0);
        for bad in [
            view(0, 1),
            view(1, 0),
            view(u16::MAX, 1),
            view(1, u16::MAX),
            VramView {
                x: 2047,
                ..view(2, 1)
            },
            VramView {
                y: u16::MAX,
                ..view(1, 1)
            },
            VramView {
                buffer_width: 0,
                ..view(1, 1)
            },
            VramView {
                buffer_width: 33,
                ..view(1, 1)
            },
            VramView {
                base_pointer: 512,
                ..view(1, 1)
            },
            VramView {
                base_pointer: 511,
                y: 32,
                ..view(1, 1)
            },
            VramView {
                base_pointer: 511,
                x: 64,
                ..view(1, 1)
            },
            view(1025, 1024),
        ] {
            assert!(gs.read_psmct32_rect(bad).is_err());
        }
        assert_eq!(
            gs.read_psmct32_rect(VramView {
                base_pointer: 511,
                ..view(64, 32)
            })
            .unwrap()
            .len(),
            PAGE_SIZE
        );
        assert!(gs.vram().iter().all(|&b| b == 0));
    }

    #[test]
    fn uninitialized_draw_fails_then_reset_clears_all_state_and_memory() {
        let mut gs = Gs::default();
        rejected(&mut gs, 5, 0);
        setup_context(&mut gs, 0, 0, 1);
        gs.write_ad(1, u64::from(COLOR)).unwrap();
        gs.write_ad(5, 0).unwrap();
        gs.write_ad(0, 6).unwrap();
        gs.write_ad(5, 0).unwrap();
        assert_ne!(gs.registers.vertex_count, 0);
        gs.reset();
        assert_eq!(gs.registers, Registers::default());
        assert_eq!(gs.vram().len(), VRAM_SIZE);
        assert!(gs.vram().iter().all(|&b| b == 0));
    }
}
