//! Experimental PlayStation 2 bring-up: a deterministic, headless EE ELF runner.
//!
//! This is NOT yet a playable PS2 emulator. It deliberately does not implement
//! `extralife_core::Device`: without scanout/frame timing, `step_frame` would be
//! fictitious. A seekable ISO boot-file loader and a bounded GIF/GS raster subset
//! exist, plus an explicit opt-in startup kernel HLE profile. There is no BIOS
//! emulation, scheduler, CDVD hardware, IOP, audio, or controller.
//! See the crate README for the supported subset, references, and roadmap.

pub mod bus;
pub mod cpu;
pub mod disc;
mod elf;
pub mod gif;
pub mod gs;
pub mod kernel;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use cpu::{Cpu, CpuFault, FaultKind};
pub use elf::ElfError;
pub use kernel::{Kernel, KernelError};
use std::fmt;

/// Bound synchronous work, including when invoked from a browser main thread.
/// This is an instruction budget, not emulated cycles or a real-time guarantee.
pub const MAX_INSTRUCTION_BUDGET: u32 = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunError {
    NotLoaded,
    BudgetTooLarge { requested: u32, limit: u32 },
    Cpu(CpuFault),
    Kernel { fault: CpuFault, error: KernelError },
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLoaded => f.write_str("load an ELF before stepping the experimental PS2 core"),
            Self::BudgetTooLarge { requested, limit } => {
                write!(
                    f,
                    "instruction budget {requested} exceeds per-call limit {limit}"
                )
            }
            Self::Cpu(fault) => write!(f, "{fault}"),
            Self::Kernel { fault, error } => write!(f, "{fault}; startup HLE: {error}"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cpu(fault) => Some(fault),
            Self::Kernel { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// A failed HLE load leaves the entire existing machine/profile unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HleLoadError {
    Elf(ElfError),
    Kernel(KernelError),
}

impl fmt::Display for HleLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Elf(error) => write!(f, "{error}"),
            Self::Kernel(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for HleLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Elf(error) => Some(error),
            Self::Kernel(error) => Some(error),
        }
    }
}

pub struct Ps2 {
    cpu: Cpu,
    bus: bus::Bus,
    loaded: bool,
    kernel: Option<Kernel>,
}

impl Default for Ps2 {
    fn default() -> Self {
        Self {
            cpu: Cpu::new(0),
            bus: bus::Bus::default(),
            loaded: false,
            kernel: None,
        }
    }
}

impl Ps2 {
    /// Load a static, little-endian MIPS ELF32 into the flat RAM environment.
    /// All validation precedes mutation; a rejected ELF leaves the machine
    /// unchanged. A successful load clears ALL RAM, scratchpad, and CPU state.
    /// Registers (including sp/gp) start at zero; no SDK runtime is synthesized.
    /// A successful bare load also disables any previous startup HLE profile.
    pub fn load_elf(&mut self, bytes: &[u8]) -> Result<(), ElfError> {
        let image = elf::ElfImage::parse(bytes)?;
        self.install_image(image, None);
        Ok(())
    }

    /// Load with the explicit single-main-thread startup HLE profile. Arguments
    /// use the documented Sargs-style guest buffer. This is not BIOS emulation;
    /// see `kernel` for supported services, validation, and layout policies.
    /// A rejected ELF or launch configuration preserves the existing machine.
    pub fn load_elf_hle(&mut self, bytes: &[u8], arguments: &[&str]) -> Result<(), HleLoadError> {
        let image = elf::ElfImage::parse(bytes).map_err(HleLoadError::Elf)?;
        let kernel = Kernel::new(image.memory_end, arguments).map_err(HleLoadError::Kernel)?;
        self.install_image(image, Some(kernel));
        Ok(())
    }

    fn install_image(&mut self, image: elf::ElfImage<'_>, kernel: Option<Kernel>) {
        self.bus.reset();
        for segment in image.segments {
            self.bus.install_segment(segment.offset, segment.data);
        }
        self.cpu = Cpu::new(image.entry);
        self.loaded = true;
        self.kernel = kernel;
    }

    /// Read-only HLE state; `None` means ordinary bare-metal ELF execution.
    pub fn kernel(&self) -> Option<&Kernel> {
        self.kernel.as_ref()
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }

    pub fn bus(&self) -> &bus::Bus {
        &self.bus
    }

    /// A debug/test access point, not a device interface or a hardware DMA path.
    pub fn bus_mut(&mut self) -> &mut bus::Bus {
        &mut self.bus
    }

    /// Retire one instruction. Faults leave that instruction unexecuted and
    /// preserve state, so callers may inspect it or patch memory and retry.
    pub fn step(&mut self) -> Result<(), RunError> {
        if !self.loaded {
            return Err(RunError::NotLoaded);
        }
        match self.cpu.step(&mut self.bus) {
            Ok(()) => Ok(()),
            Err(fault) => {
                if matches!(fault.kind, FaultKind::Syscall { .. }) {
                    if let Some(kernel) = &mut self.kernel {
                        return kernel
                            .handle_syscall(&mut self.cpu, &mut self.bus)
                            .map_err(|error| RunError::Kernel { fault, error });
                    }
                }
                Err(RunError::Cpu(fault))
            }
        }
    }

    /// Retire exactly `budget` instructions, or stop on the first fault.
    /// Earlier successful instructions are retained on error; inspect
    /// `cpu().instructions_retired()` for progress. Zero is a no-op once loaded.
    pub fn run_instructions(&mut self, budget: u32) -> Result<u32, RunError> {
        if !self.loaded {
            return Err(RunError::NotLoaded);
        }
        if budget > MAX_INSTRUCTION_BUDGET {
            return Err(RunError::BudgetTooLarge {
                requested: budget,
                limit: MAX_INSTRUCTION_BUDGET,
            });
        }
        for _ in 0..budget {
            self.step()?;
        }
        Ok(budget)
    }
}
