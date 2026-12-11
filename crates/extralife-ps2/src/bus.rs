//! Checked, little-endian memory for the experimental EE runner.
//!
//! Memory sizes/addresses: <https://psi-rockin.github.io/ps2tek/#memorymap>.
//! RustEE's MIT ranged bus was consulted; see ../THIRD_PARTY_NOTICES.md.
//! Unlike that implementation, failed translations never fall through to RAM.
//! This flat boot environment maps low RAM directly and supports KSEG0/KSEG1
//! aliases and scratchpad. It does NOT implement the TLB, privilege checks,
//! caches, or BIOS. The only MMIO implemented is synchronous GIF PATH3 FIFO
//! writes and the limited GIF control writes below. Other addresses/widths fail.

use crate::gif::GifPath3;
use crate::gs::{GraphicsError, Gs};
use std::fmt;

pub const RAM_SIZE: usize = 32 * 1024 * 1024;
pub const SCRATCHPAD_SIZE: usize = 16 * 1024;
pub const SCRATCHPAD_BASE: u32 = 0x7000_0000;
pub const GIF_CTRL: u32 = 0x1000_3000;
pub const GIF_MODE: u32 = 0x1000_3010;
pub const GIF_FIFO: u32 = 0x1000_6000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusError {
    Unmapped { address: u32, size: usize },
    Unaligned { address: u32, alignment: usize },
    Graphics(GraphicsError),
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Graphics(error) => write!(f, "{error}"),
            Self::Unmapped { address, size } => {
                write!(f, "unmapped EE memory at {address:#010x} ({size} bytes)")
            }
            Self::Unaligned { address, alignment } => {
                write!(
                    f,
                    "unaligned EE memory at {address:#010x} (requires {alignment}-byte alignment)"
                )
            }
        }
    }
}

impl std::error::Error for BusError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Graphics(error) => Some(error),
            _ => None,
        }
    }
}

fn mmio_address(address: u32) -> u32 {
    match address {
        0x8000_0000..=0xbfff_ffff => address & 0x1fff_ffff,
        _ => address,
    }
}

/// Translate only the RAM ranges supported by the flat ELF boot environment.
/// Validate the entire span, not just its first byte. Even empty spans must
/// start at a mapped address; huge sizes must not wrap on wasm32.
pub(crate) fn ram_offset(address: u32, size: usize) -> Option<usize> {
    let offset = match address {
        0x0000_0000..=0x01ff_ffff => address,
        0x8000_0000..=0x81ff_ffff => address - 0x8000_0000,
        0xa000_0000..=0xa1ff_ffff => address - 0xa000_0000,
        _ => return None,
    } as usize;
    (size <= RAM_SIZE - offset).then_some(offset)
}

fn scratchpad_offset(address: u32, size: usize) -> Option<usize> {
    let offset = address.checked_sub(SCRATCHPAD_BASE)? as usize;
    if offset < SCRATCHPAD_SIZE && size <= SCRATCHPAD_SIZE - offset {
        Some(offset)
    } else {
        None
    }
}

pub struct Bus {
    ram: Box<[u8]>,
    scratchpad: Box<[u8]>,
    gs: Gs,
    gif: GifPath3,
}

impl Default for Bus {
    fn default() -> Self {
        // Allocate directly on the heap: a 32 MiB stack temporary breaks WASM.
        Self {
            ram: vec![0; RAM_SIZE].into_boxed_slice(),
            scratchpad: vec![0; SCRATCHPAD_SIZE].into_boxed_slice(),
            gs: Gs::default(),
            gif: GifPath3::default(),
        }
    }
}

impl Bus {
    /// A debugger byte view; unlike typed accesses, this permits any alignment.
    pub fn read_bytes(&self, address: u32, size: usize) -> Result<&[u8], BusError> {
        if let Some(offset) = ram_offset(address, size) {
            Ok(&self.ram[offset..offset + size])
        } else if let Some(offset) = scratchpad_offset(address, size) {
            Ok(&self.scratchpad[offset..offset + size])
        } else {
            Err(BusError::Unmapped { address, size })
        }
    }

    /// Write a byte span atomically: an invalid range changes no memory.
    pub fn write_bytes(&mut self, address: u32, bytes: &[u8]) -> Result<(), BusError> {
        let size = bytes.len();
        let target = if let Some(offset) = ram_offset(address, size) {
            &mut self.ram[offset..offset + size]
        } else if let Some(offset) = scratchpad_offset(address, size) {
            &mut self.scratchpad[offset..offset + size]
        } else {
            return Err(BusError::Unmapped { address, size });
        };
        target.copy_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        self.ram.fill(0);
        self.scratchpad.fill(0);
        self.gs.reset();
        self.gif.reset();
    }

    /// Local-memory debugger access, not a timed display/scanout interface.
    pub fn gs(&self) -> &Gs {
        &self.gs
    }

    /// Parser state only; this does not describe FIFO timing or GS completion.
    pub fn gif(&self) -> &GifPath3 {
        &self.gif
    }

    /// Called only with a fully validated ELF loading plan.
    pub(crate) fn install_segment(&mut self, offset: usize, bytes: &[u8]) {
        self.ram[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    fn read<const N: usize>(&self, address: u32) -> Result<[u8; N], BusError> {
        Self::check_alignment(address, N)?;
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.read_bytes(address, N)?);
        Ok(bytes)
    }

    fn write<const N: usize>(&mut self, address: u32, bytes: [u8; N]) -> Result<(), BusError> {
        Self::check_alignment(address, N)?;
        self.write_bytes(address, &bytes)
    }

    fn check_alignment(address: u32, alignment: usize) -> Result<(), BusError> {
        if address as usize & (alignment - 1) != 0 {
            Err(BusError::Unaligned { address, alignment })
        } else {
            Ok(())
        }
    }

    pub fn read_u8(&self, address: u32) -> Result<u8, BusError> {
        self.read(address).map(u8::from_le_bytes)
    }

    pub fn read_u16(&self, address: u32) -> Result<u16, BusError> {
        self.read(address).map(u16::from_le_bytes)
    }

    pub fn read_u32(&self, address: u32) -> Result<u32, BusError> {
        self.read(address).map(u32::from_le_bytes)
    }

    pub fn read_u64(&self, address: u32) -> Result<u64, BusError> {
        self.read(address).map(u64::from_le_bytes)
    }

    pub fn read_u128(&self, address: u32) -> Result<u128, BusError> {
        self.read(address).map(u128::from_le_bytes)
    }

    pub fn write_u8(&mut self, address: u32, value: u8) -> Result<(), BusError> {
        self.write(address, value.to_le_bytes())
    }

    pub fn write_u16(&mut self, address: u32, value: u16) -> Result<(), BusError> {
        self.write(address, value.to_le_bytes())
    }

    pub fn write_u32(&mut self, address: u32, value: u32) -> Result<(), BusError> {
        Self::check_alignment(address, 4)?;
        match mmio_address(address) {
            GIF_CTRL => {
                if value & !1 != 0 {
                    return Err(BusError::Graphics(GraphicsError::UnsupportedState {
                        reason: "only GIF_CTRL reset is implemented; no stop/FIFO timing",
                    }));
                }
                if value & 1 != 0 {
                    self.gif.reset();
                }
                Ok(())
            }
            GIF_MODE if value == 0 => Ok(()),
            GIF_MODE => Err(BusError::Graphics(GraphicsError::UnsupportedState {
                reason: "GIF masking/intermittent mode requires unimplemented FIFO arbitration",
            })),
            _ => self.write(address, value.to_le_bytes()),
        }
    }

    pub fn write_u64(&mut self, address: u32, value: u64) -> Result<(), BusError> {
        self.write(address, value.to_le_bytes())
    }

    pub fn write_u128(&mut self, address: u32, value: u128) -> Result<(), BusError> {
        Self::check_alignment(address, 16)?;
        if mmio_address(address) == GIF_FIFO {
            self.gif
                .push_qword(value, &mut self.gs)
                .map_err(BusError::Graphics)
        } else {
            self.write(address, value.to_le_bytes())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_aliases_share_storage_but_scratchpad_does_not() {
        let mut bus = Bus::default();
        bus.write_u32(0x8000_0100, 0xdead_beef).unwrap();
        assert_eq!(bus.read_u32(0x100), Ok(0xdead_beef));
        assert_eq!(bus.read_u32(0xa000_0100), Ok(0xdead_beef));
        bus.write_u32(0xa000_0100, 0x1234_5678).unwrap();
        assert_eq!(bus.read_u32(0x8000_0100), Ok(0x1234_5678));
        bus.write_u32(SCRATCHPAD_BASE + 0x100, 0x1122_3344).unwrap();
        assert_eq!(bus.read_u32(0x100), Ok(0x1234_5678));
        assert_eq!(bus.read_u32(SCRATCHPAD_BASE + 0x100), Ok(0x1122_3344));
    }

    #[test]
    fn every_width_is_little_endian() {
        let mut bus = Bus::default();
        bus.write_u8(0x100, 0x81).unwrap();
        assert_eq!(bus.read_u8(0x100), Ok(0x81));
        bus.write_u16(0x100, 0x1234).unwrap();
        assert_eq!(bus.read_u16(0x100), Ok(0x1234));
        assert_eq!(bus.read_bytes(0x100, 2).unwrap(), &[0x34, 0x12]);
        bus.write_u32(0x100, 0x1234_5678).unwrap();
        assert_eq!(bus.read_u32(0x100), Ok(0x1234_5678));
        assert_eq!(bus.read_bytes(0x100, 4).unwrap(), &[0x78, 0x56, 0x34, 0x12]);
        bus.write_u64(0x100, 0x1234_5678_90ab_cdef).unwrap();
        assert_eq!(bus.read_u64(0x100), Ok(0x1234_5678_90ab_cdef));
        assert_eq!(bus.read_u32(0x104), Ok(0x1234_5678));
        let quad = 0xfedc_ba98_7654_3210_1234_5678_90ab_cdef;
        bus.write_u128(0x100, quad).unwrap();
        assert_eq!(bus.read_u128(0x100), Ok(quad));
        assert_eq!(bus.read_u64(0x108), Ok(0xfedc_ba98_7654_3210));
        assert_eq!(bus.read_u8(0x100), Ok(0xef));
    }

    #[test]
    fn all_typed_accesses_check_alignment_before_writing() {
        let mut bus = Bus::default();
        bus.write_u128(0, u128::MAX).unwrap();
        assert!(matches!(
            bus.read_u16(1),
            Err(BusError::Unaligned { alignment: 2, .. })
        ));
        assert!(matches!(
            bus.read_u32(2),
            Err(BusError::Unaligned { alignment: 4, .. })
        ));
        assert!(matches!(
            bus.read_u64(4),
            Err(BusError::Unaligned { alignment: 8, .. })
        ));
        assert!(matches!(
            bus.read_u128(8),
            Err(BusError::Unaligned { alignment: 16, .. })
        ));
        assert!(bus.write_u16(1, 0).is_err());
        assert!(bus.write_u32(2, 0).is_err());
        assert!(bus.write_u64(4, 0).is_err());
        assert!(bus.write_u128(8, 0).is_err());
        assert_eq!(bus.read_u128(0), Ok(u128::MAX));
    }

    #[test]
    fn ranges_never_wrap_mirror_or_partially_write() {
        let mut bus = Bus::default();
        for (base, size) in [
            (0, RAM_SIZE),
            (0x8000_0000, RAM_SIZE),
            (0xa000_0000, RAM_SIZE),
            (SCRATCHPAD_BASE, SCRATCHPAD_SIZE),
        ] {
            let last = base + size as u32 - 1;
            bus.write_u8(last, 0x5a).unwrap();
            assert_eq!(bus.read_u8(last), Ok(0x5a));
            assert!(bus.read_bytes(last, 2).is_err());
            assert!(bus.write_bytes(last, &[0x11, 0x22]).is_err());
            assert_eq!(bus.read_u8(last), Ok(0x5a));
            assert!(bus.read_u8(last + 1).is_err());
            assert!(bus.read_bytes(base, usize::MAX).is_err());
        }
        for address in [
            0x0200_0000,
            0x1000_0000,
            0x1200_0000,
            0x1fc0_0000,
            0x2000_0000,
            0x3010_0000,
            0x9000_0000,
            0xbfc0_0000,
            0xc000_0000,
            0xffff_ffff,
        ] {
            assert!(bus.read_u8(address).is_err(), "{address:#x}");
            assert!(bus.write_u8(address, 1).is_err(), "{address:#x}");
        }
        assert!(bus.read_bytes(u32::MAX, 2).is_err());
        assert_eq!(bus.read_u8(0), Ok(0));
    }

    #[test]
    fn reset_clears_all_memory() {
        let mut bus = Bus::default();
        bus.write_u8(0, 1).unwrap();
        bus.write_u8(RAM_SIZE as u32 - 1, 2).unwrap();
        bus.write_u8(SCRATCHPAD_BASE, 3).unwrap();
        bus.write_u8(SCRATCHPAD_BASE + SCRATCHPAD_SIZE as u32 - 1, 4)
            .unwrap();
        bus.reset();
        assert!(bus.read_bytes(0, RAM_SIZE).unwrap().iter().all(|&v| v == 0));
        assert!(bus
            .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
            .unwrap()
            .iter()
            .all(|&v| v == 0));
    }
}
