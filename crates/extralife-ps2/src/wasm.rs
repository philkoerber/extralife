//! Opt-in debugger bindings, deliberately NOT the published JS Device API.

use crate::gs::VramView;
use crate::Ps2;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct Ps2DebugCore {
    inner: Ps2,
}

#[wasm_bindgen]
impl Ps2DebugCore {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            inner: Ps2::default(),
        }
    }

    #[wasm_bindgen(js_name = loadElf)]
    pub fn load_elf(&mut self, bytes: &[u8]) -> Result<(), JsError> {
        self.inner
            .load_elf(bytes)
            .map_err(|error| JsError::new(&error.to_string()))
    }

    /// Explicit startup-HLE load. A nonempty argument becomes argv[0]; an empty
    /// argument selects the documented empty-launch profile, not a BIOS launch.
    #[wasm_bindgen(js_name = loadElfHle)]
    pub fn load_elf_hle(&mut self, bytes: &[u8], argument: &str) -> Result<(), JsError> {
        let arguments = if argument.is_empty() {
            Vec::new()
        } else {
            vec![argument]
        };
        self.inner
            .load_elf_hle(bytes, &arguments)
            .map_err(|error| JsError::new(&error.to_string()))
    }

    #[wasm_bindgen(getter, js_name = hleEnabled)]
    pub fn hle_enabled(&self) -> bool {
        self.inner.kernel().is_some()
    }

    #[wasm_bindgen(getter, js_name = handledSyscalls)]
    pub fn handled_syscalls(&self) -> u64 {
        self.inner
            .kernel()
            .map_or(0, |kernel| kernel.handled_syscalls())
    }

    pub fn step(&mut self) -> Result<(), JsError> {
        self.inner
            .step()
            .map_err(|error| JsError::new(&error.to_string()))
    }

    #[wasm_bindgen(js_name = runInstructions)]
    pub fn run_instructions(&mut self, budget: u32) -> Result<u32, JsError> {
        self.inner
            .run_instructions(budget)
            .map_err(|error| JsError::new(&error.to_string()))
    }

    #[wasm_bindgen(getter)]
    pub fn loaded(&self) -> bool {
        self.inner.is_loaded()
    }

    #[wasm_bindgen(getter)]
    pub fn pc(&self) -> u32 {
        self.inner.cpu().pc()
    }

    #[wasm_bindgen(getter, js_name = inDelaySlot)]
    pub fn in_delay_slot(&self) -> bool {
        self.inner.cpu().in_delay_slot()
    }

    #[wasm_bindgen(getter, js_name = instructionsRetired)]
    pub fn instructions_retired(&self) -> u64 {
        self.inner.cpu().instructions_retired()
    }

    /// The full 128-bit GPR as 16 little-endian bytes, never a lossy JS Number.
    pub fn register(&self, index: u32) -> Result<Vec<u8>, JsError> {
        self.inner
            .cpu()
            .register(index as usize)
            .map(|value| value.to_le_bytes().to_vec())
            .ok_or_else(|| JsError::new("EE register index must be in 0..32"))
    }

    /// A PSMCT32 VRAM debugger image at origin (0,0), not a timed video frame.
    /// The view forces alpha to 255 without changing stored GS alpha bytes.
    #[wasm_bindgen(js_name = readVram)]
    pub fn read_vram(
        &self,
        base_pointer: u32,
        buffer_width: u32,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, JsError> {
        let view = VramView {
            base_pointer: u16::try_from(base_pointer)
                .map_err(|_| JsError::new("VRAM base pointer out of range"))?,
            buffer_width: u8::try_from(buffer_width)
                .map_err(|_| JsError::new("VRAM buffer width out of range"))?,
            x: 0,
            y: 0,
            width: u16::try_from(width)
                .map_err(|_| JsError::new("VRAM view width out of range"))?,
            height: u16::try_from(height)
                .map_err(|_| JsError::new("VRAM view height out of range"))?,
            opaque_alpha: true,
        };
        self.inner
            .bus()
            .gs()
            .read_psmct32_rect(view)
            .map_err(|error| JsError::new(&error.to_string()))
    }

    #[wasm_bindgen(js_name = readMemory)]
    pub fn read_memory(&self, address: u32, size: u32) -> Result<Vec<u8>, JsError> {
        self.inner
            .bus()
            .read_bytes(address, size as usize)
            .map(<[u8]>::to_vec)
            .map_err(|error| JsError::new(&error.to_string()))
    }
}

impl Default for Ps2DebugCore {
    fn default() -> Self {
        Self::new()
    }
}
