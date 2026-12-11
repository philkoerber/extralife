// SPDX-License-Identifier: MIT
//! Explicit, limited startup HLE profile; NOT a hardware-exact PS2 BIOS/kernel.
//!
//! Public API documentation establishes syscall numbers/signatures and intent:
//! <https://ps2dev.github.io/ps2sdk/syscallnr_8h.html>,
//! <https://ps2dev.github.io/ps2sdk/kernel_8h.html>, and the published `sargs`
//! layout at <https://ps2dev.github.io/ps2sdk/startup_8h.html>. Argument copying
//! is described at <https://github.com/ps2dev/ps2sdk/pull/549#issuecomment-1988278950>;
//! the default heap-size sentinel at <https://github.com/ps2dev/ps2link/pull/56>.
//! These are API facts, not permission to port the SDK's AFL implementation.
//! No SDK, GPL, or Play!/BSD implementation is copied or translated here.
//!
//! <https://psi-rockin.github.io/ps2tek/#bioseesyscalls> documents `v1` dispatch,
//! `GetMemorySize`, and FlushCache's writeback/invalidation effects. Its startup
//! stack formula and heap terminology are not treated as an exact specification.
//! Exact BIOS stack reservations, alignment rounding, register clobbers, root
//! trampolines, scheduler effects, and historical argument protocols remain
//! unverified. The pinned ISC tests are not startup conformance evidence:
//! <https://github.com/unknownbrackets/ps2autotests/tree/97469ffbed8631277b94e28d01dabd702aa97ef3>.
//! Their `common/crt0-ee.s` has an AFL notice and is not an ISC startup reference.
//!
//! Profile policy: 32 MiB RAM, the first 1 MiB reserved, one main-thread record
//! with ID 1, and positive built-ins 0x2f/0x3c/0x3d/0x3e/0x40/0x64/0x74/0x7f.
//! ABI arguments and selectors use GPR low 32 bits (arguments in r4..r8 here).
//! SetupThread is allowed once. Stacks have an aligned, positive size >= 32;
//! automatic stacks end at RAM_SIZE, and explicit stacks retain their RAM alias.
//! The returned SP is align_down(allocation_end - 16, 16), a PROFILE-CHOSEN
//! reserved call frame, not a verified BIOS frame. No stack bytes are cleared or
//! synthesized, no live gp/sp is changed, and root_func is recorded, not called.
//!
//! The argument buffer is always initialized as a 324-byte `sargs`: argc, sixteen
//! guest u32 pointers, and a 256-byte UTF-8/NUL payload. At most fifteen arguments
//! leave one null pointer slot. Empty launches have argc zero and all bytes zero.
//! This is an explicit launch protocol, not a promise that every game accepts it.
//! Argument buffers and root pointers may be within the loaded image/BSS, but
//! not reserved low RAM; argument buffers must not alias any of the stack span.
//!
//! SetupHeap is void and allowed once after SetupThread. A positive size uses
//! the supplied start plus size; -1 ends at the stack allocation's physical base,
//! translated to the heap start's alias. Zero/other negative sizes are rejected.
//! The heap is an exclusive bound, not an allocator or a moving program break.
//! FlushCache is a v0-preserving no-op ONLY because this coherent flat-memory
//! profile has no dirty cache, separate instruction view, or pending DMA. All
//! documented cache modes, including other modes flushing both caches, have no
//! additional observable effect here; this is not actual cache/timing emulation.
//!
//! CreateSema's 24-byte layout and ID/-1 return are documented by the SDK API
//! and PS2tek above. This profile requires an initialized main thread, attr == 0,
//! max_count > 0, and 0 <= init_count <= max_count; these validation restrictions
//! are NOT verified BIOS rules. Input count/wait_threads are ignored, option is
//! opaque, and stack-resident parameters are allowed. Records are copied by value
//! with deterministic IDs 1..=256, no deletion/reuse, and -1 at capacity. Input
//! validation precedes capacity failure. No other semaphore operations, including
//! negative interrupt variants, are implemented; this is not a semaphore scheduler.
//!
//! The public SDK declares void SetSyscall(s32 syscall_num, void *handler);
//! PS2tek identifies it as 0x74 and documents replacing a syscall-table entry
//! without bounds checks. This profile deliberately limits indices to 0..=255
//! and handlers to aligned, nonnull pointers into unreserved main RAM. It records
//! replacements, preserves v0, and does not reproduce out-of-bounds kernel or
//! interrupt-table patches. Once registered, a nonnegative selector stops with
//! GuestSyscallHook BEFORE built-in dispatch, including a hook on SetSyscall
//! itself. Negative selectors are not normalized. No guest-handler execution,
//! callback trampoline, or fallback to the replaced built-in is implemented.
//!
//! Validate everything before the argument-buffer write or semaphore append;
//! reserve metadata storage before appending. No fallible operation follows a
//! commit. Errors preserve CPU, bus, kernel records, and
//! the handled counter; earlier successfully retired instructions remain intact.

use crate::bus::{ram_offset, Bus, BusError, RAM_SIZE};
use crate::cpu::Cpu;
use std::fmt;

const RESERVED_RAM: u32 = 0x0010_0000;
const MAX_ARGS: usize = 15;
const ARGV_SLOTS: usize = 16;
const PAYLOAD_OFFSET: usize = 4 + ARGV_SLOTS * 4;
const PAYLOAD_SIZE: usize = 256;
const SARGS_SIZE: usize = PAYLOAD_OFFSET + PAYLOAD_SIZE;
const CALL_FRAME_SIZE: u32 = 16;
const MAX_SEMAPHORES: usize = 256;
const SEMA_PARAM_SIZE: usize = 24;
const SYSCALL_TABLE_SIZE: usize = 256;

/// Main-thread metadata for this single-thread startup profile, not a scheduler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MainThread {
    pub id: u32,
    /// The supplied GP value; SetupThread does not change the live CPU GP.
    pub gp: u32,
    /// Virtual allocation base, retaining the explicit stack's RAM alias.
    pub stack_base: u32,
    /// Physical allocation base, used for alias-independent heap/overlap checks.
    pub stack_physical_base: u32,
    pub stack_size: u32,
    /// Profile-selected initial SP, returned in v0 for the caller to install.
    pub initial_sp: u32,
    /// Virtual address of the initialized `sargs` buffer.
    pub args: u32,
    pub argc: u32,
    /// Recorded guest pointer only; no root-return trampoline is emulated.
    pub root_func: u32,
}

/// Configured virtual heap interval `[base, end)`, in the start pointer's alias.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Heap {
    pub base: u32,
    pub end: u32,
}

/// Owned CreateSema metadata, not a guest pointer or a scheduler wait queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Semaphore {
    pub id: u32,
    pub count: i32,
    pub max_count: i32,
    pub init_count: i32,
    pub attr: u32,
    pub option: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelError {
    InvalidArgument { selector: i32, reason: &'static str },
    UnsupportedSyscall { selector: i32 },
    GuestSyscallHook { selector: i32, address: u32 },
    InvalidContext { reason: &'static str },
    Memory(BusError),
    InvalidLaunch { reason: &'static str },
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument { selector, reason } => write!(
                f,
                "invalid argument to EE HLE syscall {selector} ({:#010x}): {reason}",
                *selector as u32
            ),
            Self::UnsupportedSyscall { selector } => write!(
                f,
                "unsupported EE HLE syscall {selector} ({:#010x})",
                *selector as u32
            ),
            Self::GuestSyscallHook { selector, address } => write!(
                f,
                "EE HLE syscall {selector} ({:#010x}) is patched to guest handler {address:#010x}; guest syscall handler execution is unsupported",
                *selector as u32
            ),
            Self::InvalidContext { reason } => write!(f, "invalid EE HLE context: {reason}"),
            Self::Memory(error) => write!(f, "EE HLE memory access failed: {error}"),
            Self::InvalidLaunch { reason } => write!(f, "invalid EE HLE launch: {reason}"),
        }
    }
}

impl std::error::Error for KernelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Memory(error) => Some(error),
            _ => None,
        }
    }
}

impl From<BusError> for KernelError {
    fn from(error: BusError) -> Self {
        Self::Memory(error)
    }
}

/// Bounded launch arguments plus the explicitly supported startup records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kernel {
    image_end: u32,
    // Before relocation, occupied argv slots hold offsets within this template.
    args: [u8; SARGS_SIZE],
    argc: u32,
    main_thread: Option<MainThread>,
    heap: Option<Heap>,
    semaphores: Vec<Semaphore>,
    syscall_handlers: [Option<u32>; SYSCALL_TABLE_SIZE],
    handled_syscalls: u64,
}

impl Kernel {
    /// Validate launch policy before the parent loader mutates an existing machine.
    /// `image_end` is the physical maximum end of all PT_LOAD memory spans.
    pub(crate) fn new(image_end: u32, args: &[&str]) -> Result<Self, KernelError> {
        if image_end > RAM_SIZE as u32 {
            return Err(KernelError::InvalidLaunch {
                reason: "image end must be a physical offset no greater than 32 MiB",
            });
        }
        if args.len() > MAX_ARGS {
            return Err(KernelError::InvalidLaunch {
                reason: "the startup profile supports at most 15 launch arguments",
            });
        }

        let mut buffer = [0; SARGS_SIZE];
        let argc = args.len() as u32;
        buffer[..4].copy_from_slice(&argc.to_le_bytes());
        let mut used = 0usize;
        for (index, arg) in args.iter().enumerate() {
            let end = used
                .checked_add(arg.len())
                .and_then(|end| end.checked_add(1))
                .filter(|end| *end <= PAYLOAD_SIZE)
                .ok_or(KernelError::InvalidLaunch {
                    reason: "launch arguments exceed 256 UTF-8 bytes including NUL terminators",
                })?;
            if arg.as_bytes().contains(&0) {
                return Err(KernelError::InvalidLaunch {
                    reason: "launch arguments must not contain embedded NUL bytes",
                });
            }
            let relative = (PAYLOAD_OFFSET + used) as u32;
            let slot = 4 + index * 4;
            buffer[slot..slot + 4].copy_from_slice(&relative.to_le_bytes());
            buffer[PAYLOAD_OFFSET + used..PAYLOAD_OFFSET + end - 1].copy_from_slice(arg.as_bytes());
            used = end;
        }

        let mut semaphores = Vec::new();
        semaphores
            .try_reserve_exact(MAX_SEMAPHORES)
            .map_err(|_| KernelError::InvalidLaunch {
                reason: "could not reserve storage for the profile's 256 semaphore records",
            })?;
        Ok(Self {
            image_end,
            args: buffer,
            argc,
            main_thread: None,
            heap: None,
            semaphores,
            syscall_handlers: [None; SYSCALL_TABLE_SIZE],
            handled_syscalls: 0,
        })
    }

    pub fn main_thread(&self) -> Option<&MainThread> {
        self.main_thread.as_ref()
    }

    pub fn heap(&self) -> Option<&Heap> {
        self.heap.as_ref()
    }

    /// Creation-order snapshots; no semaphore deletion or count-changing calls exist yet.
    pub fn semaphores(&self) -> &[Semaphore] {
        &self.semaphores
    }

    /// Registered guest address, not an executable host callback; out-of-range indices return None.
    pub fn syscall_handler(&self, index: usize) -> Option<u32> {
        self.syscall_handlers.get(index).copied().flatten()
    }

    /// Successfully handled syscalls, wrapping on u64 overflow like CPU retirement.
    pub fn handled_syscalls(&self) -> u64 {
        self.handled_syscalls
    }

    pub(crate) fn handle_syscall(
        &mut self,
        cpu: &mut Cpu,
        bus: &mut Bus,
    ) -> Result<(), KernelError> {
        if cpu.in_delay_slot() {
            return Err(KernelError::InvalidContext {
                reason: "startup HLE does not handle syscalls in branch delay slots",
            });
        }
        let instruction = bus.read_u32(cpu.pc())?;
        if instruction & 0xfc00_003f != 0x0000_000c {
            return Err(KernelError::InvalidContext {
                reason: "the current instruction is not SYSCALL",
            });
        }
        let selector = register_u32(cpu, 3) as i32;
        let handler = usize::try_from(selector)
            .ok()
            .and_then(|index| self.syscall_handler(index));
        if let Some(address) = handler {
            return Err(KernelError::GuestSyscallHook { selector, address });
        }

        let result = match selector {
            0x2f => Some(u64::from(
                self.main_thread
                    .ok_or(KernelError::InvalidContext {
                        reason: "GetThreadId requires a configured main thread",
                    })?
                    .id,
            )),
            0x3c => {
                let (thread, args) = self.prepare_thread(cpu, selector)?;
                bus.write_bytes(thread.args, &args)?;
                // This RAM write is the commit point: only infallible work follows.
                self.main_thread = Some(thread);
                Some(u64::from(thread.initial_sp))
            }
            0x3d => {
                let heap = self.prepare_heap(cpu, selector)?;
                self.heap = Some(heap);
                None
            }
            0x3e => Some(u64::from(
                self.heap
                    .ok_or(KernelError::InvalidContext {
                        reason: "EndOfHeap requires a configured heap",
                    })?
                    .end,
            )),
            0x40 => match self.prepare_semaphore(cpu, bus, selector)? {
                Some(semaphore) => {
                    // Derived Clone need not retain the launch vector's spare capacity.
                    self.semaphores
                        .try_reserve_exact(MAX_SEMAPHORES - self.semaphores.len())
                        .map_err(|_| KernelError::InvalidContext {
                            reason:
                                "could not reserve CreateSema metadata; no semaphore was created",
                        })?;
                    self.semaphores.push(semaphore);
                    Some(u64::from(semaphore.id))
                }
                None => Some(u64::MAX), // Documented -1, sign-extended to low 64 bits.
            },
            0x64 => None,
            0x74 => {
                let index = register_u32(cpu, 4);
                if index >= SYSCALL_TABLE_SIZE as u32 {
                    return Err(KernelError::InvalidArgument {
                        selector,
                        reason: "SetSyscall profile supports indices 0..=255 only; out-of-table kernel and interrupt patches are unsupported",
                    });
                }
                let address = register_u32(cpu, 5);
                main_ram_span(
                    address,
                    4,
                    4,
                    selector,
                    "SetSyscall handler must be nonnull, 4-byte aligned, and point to 4 bytes of unreserved main RAM",
                )?;
                self.syscall_handlers[index as usize] = Some(address);
                None
            }
            0x7f => Some(RAM_SIZE as u64),
            _ => return Err(KernelError::UnsupportedSyscall { selector }),
        };
        self.handled_syscalls = self.handled_syscalls.wrapping_add(1);
        cpu.complete_hle_syscall(result);
        Ok(())
    }

    fn prepare_thread(
        &self,
        cpu: &Cpu,
        selector: i32,
    ) -> Result<(MainThread, [u8; SARGS_SIZE]), KernelError> {
        if self.main_thread.is_some() {
            return Err(KernelError::InvalidContext {
                reason: "SetupThread is supported only once per HLE launch",
            });
        }
        let size = register_u32(cpu, 6) as i32;
        if size < 32 || size & 15 != 0 {
            return Err(KernelError::InvalidArgument {
                selector,
                reason: "stack size must be positive, at least 32 bytes, and 16-byte aligned",
            });
        }
        let size = size as u32;
        let stack_arg = register_u32(cpu, 5);
        let stack_base = if stack_arg == u32::MAX {
            (RAM_SIZE as u32)
                .checked_sub(size)
                .ok_or(KernelError::InvalidArgument {
                    selector,
                    reason: "automatic stack size exceeds main RAM",
                })?
        } else {
            stack_arg
        };
        let stack = main_ram_span(
            stack_base,
            size,
            16,
            selector,
            "stack must be 16-byte aligned and wholly within unreserved main RAM",
        )?;
        if stack.physical_base < self.image_end {
            return Err(KernelError::InvalidArgument {
                selector,
                reason: "stack allocation must start at or beyond the loaded image end",
            });
        }
        let initial_sp =
            stack
                .virtual_end
                .checked_sub(CALL_FRAME_SIZE)
                .ok_or(KernelError::InvalidArgument {
                    selector,
                    reason: "stack cannot accommodate the profile's 16-byte call frame",
                })?
                & !15;

        let args_address = register_u32(cpu, 7);
        let args_span = main_ram_span(
            args_address,
            SARGS_SIZE as u32,
            4,
            selector,
            "argument buffer must be nonnull, 4-byte aligned, and cover 324 bytes of unreserved main RAM",
        )?;
        if args_span.physical_base < stack.physical_end
            && stack.physical_base < args_span.physical_end
        {
            return Err(KernelError::InvalidArgument {
                selector,
                reason: "argument buffer must not overlap any of the reserved stack allocation",
            });
        }
        let root_func = register_u32(cpu, 8);
        main_ram_span(
            root_func,
            4,
            4,
            selector,
            "root function must be a 4-byte-aligned pointer to unreserved main RAM",
        )?;

        let mut args = self.args;
        for index in 0..self.argc as usize {
            let slot = 4 + index * 4;
            let mut bytes = [0; 4];
            bytes.copy_from_slice(&args[slot..slot + 4]);
            let pointer = args_address.checked_add(u32::from_le_bytes(bytes)).ok_or(
                KernelError::InvalidArgument {
                    selector,
                    reason: "relocated launch argument pointer overflows its virtual address",
                },
            )?;
            args[slot..slot + 4].copy_from_slice(&pointer.to_le_bytes());
        }

        Ok((
            MainThread {
                id: 1,
                gp: register_u32(cpu, 4),
                stack_base,
                stack_physical_base: stack.physical_base,
                stack_size: size,
                initial_sp,
                args: args_address,
                argc: self.argc,
                root_func,
            },
            args,
        ))
    }

    fn prepare_semaphore(
        &self,
        cpu: &Cpu,
        bus: &Bus,
        selector: i32,
    ) -> Result<Option<Semaphore>, KernelError> {
        if self.main_thread.is_none() {
            return Err(KernelError::InvalidContext {
                reason: "CreateSema requires a configured main thread in this profile",
            });
        }
        let address = register_u32(cpu, 4);
        main_ram_span(
            address,
            SEMA_PARAM_SIZE as u32,
            4,
            selector,
            "CreateSema parameter must be 4-byte aligned and cover 24 bytes of unreserved main RAM",
        )?;
        let mut bytes = [0; SEMA_PARAM_SIZE];
        bytes.copy_from_slice(bus.read_bytes(address, SEMA_PARAM_SIZE)?);
        let word = |offset: usize| {
            let mut value = [0; 4];
            value.copy_from_slice(&bytes[offset..offset + 4]);
            u32::from_le_bytes(value)
        };
        let max_count = word(4) as i32;
        let init_count = word(8) as i32;
        let attr = word(16);
        let option = word(20);
        if max_count <= 0 {
            return Err(KernelError::InvalidArgument {
                selector,
                reason:
                    "CreateSema profile requires max_count > 0; exact BIOS limits are unverified",
            });
        }
        if init_count < 0 || init_count > max_count {
            return Err(KernelError::InvalidArgument {
                selector,
                reason: "CreateSema profile requires 0 <= init_count <= max_count",
            });
        }
        if attr != 0 {
            return Err(KernelError::InvalidArgument {
                selector,
                reason:
                    "CreateSema profile supports only attr == 0; other attributes are unverified",
            });
        }
        if self.semaphores.len() == MAX_SEMAPHORES {
            return Ok(None);
        }
        Ok(Some(Semaphore {
            id: self.semaphores.len() as u32 + 1,
            count: init_count,
            max_count,
            init_count,
            attr,
            option,
        }))
    }

    fn prepare_heap(&self, cpu: &Cpu, selector: i32) -> Result<Heap, KernelError> {
        let thread = self.main_thread.ok_or(KernelError::InvalidContext {
            reason: "SetupHeap requires a configured main thread",
        })?;
        if self.heap.is_some() {
            return Err(KernelError::InvalidContext {
                reason: "SetupHeap is supported only once per HLE launch",
            });
        }
        let base = register_u32(cpu, 4);
        let start = main_ram_span(
            base,
            1,
            16,
            selector,
            "heap start must be 16-byte aligned within unreserved main RAM",
        )?;
        if start.physical_base < self.image_end {
            return Err(KernelError::InvalidArgument {
                selector,
                reason: "heap start must be at or beyond the loaded image end",
            });
        }
        let size = match register_u32(cpu, 5) as i32 {
            -1 => thread
                .stack_physical_base
                .checked_sub(start.physical_base)
                .filter(|size| *size > 0)
                .ok_or(KernelError::InvalidArgument {
                    selector,
                    reason: "automatic heap must have positive space below the stack allocation",
                })?,
            size if size > 0 => size as u32,
            _ => {
                return Err(KernelError::InvalidArgument {
                    selector,
                    reason: "heap size must be positive or -1 for an automatic heap; zero is not a default",
                });
            }
        };
        let span = main_ram_span(
            base,
            size,
            16,
            selector,
            "heap span overflows its address or extends outside unreserved main RAM",
        )?;
        if span.physical_end > thread.stack_physical_base {
            return Err(KernelError::InvalidArgument {
                selector,
                reason: "heap end must not exceed the stack allocation's physical base",
            });
        }
        Ok(Heap {
            base,
            end: span.virtual_end,
        })
    }
}

fn register_u32(cpu: &Cpu, index: usize) -> u32 {
    cpu.register(index).expect("fixed EE ABI register index") as u32
}

struct RamSpan {
    physical_base: u32,
    physical_end: u32,
    virtual_end: u32,
}

fn main_ram_span(
    address: u32,
    size: u32,
    alignment: u32,
    selector: i32,
    reason: &'static str,
) -> Result<RamSpan, KernelError> {
    let invalid = KernelError::InvalidArgument { selector, reason };
    if address & (alignment - 1) != 0 {
        return Err(invalid);
    }
    let virtual_end = address.checked_add(size).ok_or(invalid)?;
    let physical_base = ram_offset(address, size as usize).ok_or(invalid)? as u32;
    if physical_base < RESERVED_RAM {
        return Err(invalid);
    }
    let physical_end = physical_base.checked_add(size).ok_or(invalid)?;
    Ok(RamSpan {
        physical_base,
        physical_end,
        virtual_end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{GIF_CTRL, GIF_FIFO, SCRATCHPAD_BASE, SCRATCHPAD_SIZE};
    use std::error::Error;

    const ENTRY: u32 = 0x0010_0000;
    const IMAGE_END: u32 = 0x0012_3457;
    const ARG_BUF: u32 = 0x0011_0004;
    const ROOT: u32 = ENTRY + 0x100;
    const GP: u32 = 0x0012_2222;
    const HEAP_BASE: u32 = 0x0012_3460;
    const STACK_BASE: u32 = 0x0100_0000;
    const STACK_SIZE: u32 = 0x0001_0000;
    const V0: u128 = 0xfeed_face_dead_beef_89ab_cdef_1234_5678;
    const SYSCALL: u32 = 0x0000_000c;
    const SEMA_BUF: u32 = 0x0011_0804;

    fn sema_parameters(bus: &mut Bus, address: u32, words: [u32; 6]) {
        let mut bytes = [0; 24];
        for (index, word) in words.into_iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        bus.write_bytes(address, &bytes).unwrap();
    }

    fn thread_args(stack: u32, size: u32, args: u32, root: u32) -> [u32; 5] {
        [GP, stack, size, args, root]
    }

    // Original instruction fixture: seed full GPRs via LQ, then stop at SYSCALL.
    // Dirty high bits ensure the ABI decodes only the low 32 bits of inputs.
    fn caller(bus: &mut Bus, selector: i32, args: [u32; 5]) -> Cpu {
        let dirty = 0xcafe_babe_9876_5432_1122_3344_0000_0000u128;
        let values = [
            (2u32, V0),
            (3, dirty | u128::from(selector as u32)),
            (4, dirty | u128::from(args[0])),
            (5, dirty | u128::from(args[1])),
            (6, dirty | u128::from(args[2])),
            (7, dirty | u128::from(args[3])),
            (8, dirty | u128::from(args[4])),
            (28, dirty | 0x7654_3210),
            (29, dirty | 0x1234_5670),
        ];
        for (index, (register, value)) in values.iter().enumerate() {
            let data = 0x1000 + index as u32 * 16;
            bus.write_u128(data, *value).unwrap();
            bus.write_u32(
                ENTRY + index as u32 * 4,
                (0x1e << 26) | (register << 16) | data,
            )
            .unwrap();
        }
        let syscall_pc = ENTRY + values.len() as u32 * 4;
        bus.write_u32(syscall_pc, SYSCALL).unwrap();
        bus.write_u32(syscall_pc + 4, 0).unwrap();
        let mut cpu = Cpu::new(ENTRY);
        for _ in values {
            cpu.step(bus).unwrap();
        }
        assert_eq!(cpu.pc(), syscall_pc);
        cpu
    }

    fn completed(kernel: &mut Kernel, cpu: &mut Cpu, bus: &mut Bus, result: Option<u64>) {
        let before = cpu.clone();
        let count = kernel.handled_syscalls();
        kernel.handle_syscall(cpu, bus).unwrap();
        assert_eq!(cpu.pc(), before.pc() + 4);
        assert_eq!(
            cpu.instructions_retired(),
            before.instructions_retired() + 1
        );
        assert!(!cpu.in_delay_slot());
        assert_eq!(kernel.handled_syscalls(), count.wrapping_add(1));
        for index in 0..32 {
            let old = before.register(index).unwrap();
            let expected = if index == 2 {
                result.map_or(old, |value| (old & !(u64::MAX as u128)) | u128::from(value))
            } else {
                old
            };
            assert_eq!(cpu.register(index), Some(expected), "register {index}");
        }
    }

    fn rejected(kernel: &mut Kernel, cpu: &mut Cpu, bus: &mut Bus) -> KernelError {
        let old_kernel = kernel.clone();
        let old_cpu = cpu.clone();
        let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
        let scratchpad = bus
            .read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE)
            .unwrap()
            .to_vec();
        let gs = bus.gs().clone();
        let gif = *bus.gif();
        let error = kernel.handle_syscall(cpu, bus).unwrap_err();
        assert_eq!(*kernel, old_kernel);
        assert_eq!(*cpu, old_cpu);
        assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
        assert!(bus.read_bytes(SCRATCHPAD_BASE, SCRATCHPAD_SIZE).unwrap() == scratchpad);
        assert!(bus.gs() == &gs);
        assert_eq!(*bus.gif(), gif);
        error
    }

    fn init_thread(kernel: &mut Kernel, bus: &mut Bus, stack_alias: u32) {
        let mut cpu = caller(
            bus,
            0x3c,
            thread_args(stack_alias + STACK_BASE, STACK_SIZE, ARG_BUF, ROOT),
        );
        completed(
            kernel,
            &mut cpu,
            bus,
            Some(u64::from(stack_alias + STACK_BASE + STACK_SIZE - 16)),
        );
    }

    #[test]
    fn launch_validation_is_bounded_and_does_not_round_the_image_end() {
        let kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        assert_eq!(kernel.image_end, IMAGE_END);
        assert_eq!(kernel.main_thread(), None);
        assert_eq!(kernel.heap(), None);
        assert!(kernel.semaphores().is_empty());
        assert!(kernel.semaphores.capacity() >= MAX_SEMAPHORES);
        assert_eq!(kernel.handled_syscalls(), 0);
        assert_eq!(kernel.clone(), kernel);
        assert!(Kernel::new(0, &[]).is_ok());
        assert!(Kernel::new(RAM_SIZE as u32, &[]).is_ok());
        for end in [RAM_SIZE as u32 + 1, 0x8000_0000, u32::MAX] {
            assert!(matches!(
                Kernel::new(end, &[]),
                Err(KernelError::InvalidLaunch { .. })
            ));
        }
        assert!(Kernel::new(IMAGE_END, &[""; MAX_ARGS]).is_ok());
        assert!(matches!(
            Kernel::new(IMAGE_END, &[""; MAX_ARGS + 1]),
            Err(KernelError::InvalidLaunch { .. })
        ));
        assert!(Kernel::new(IMAGE_END, &["embedded\0nul"]).is_err());
        assert!(Kernel::new(IMAGE_END, &[&"x".repeat(255)]).is_ok());
        assert!(Kernel::new(IMAGE_END, &[&"x".repeat(256)]).is_err());
        assert!(Kernel::new(IMAGE_END, &[&"é".repeat(127)]).is_ok());
        assert!(Kernel::new(IMAGE_END, &[&"é".repeat(128)]).is_err());
        let a = "a".repeat(127);
        let b = "b".repeat(127);
        assert!(Kernel::new(IMAGE_END, &[&a, &b]).is_ok());
        assert!(Kernel::new(IMAGE_END, &[&a, &b, ""]).is_err());
    }

    #[test]
    fn automatic_stack_returns_profile_top_and_initializes_utf8_sargs_only() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &["boot", "é", ""]).unwrap();
        let mut cpu = caller(
            &mut bus,
            0x3c,
            thread_args(u32::MAX, 0x80000, ARG_BUF, ROOT),
        );
        let low = RAM_SIZE as u32 - 0x80000;
        let top = RAM_SIZE as u32 - 16;
        bus.write_bytes(low, &[0x6a; 16]).unwrap();
        bus.write_bytes(top - 16, &[0x6b; 32]).unwrap();
        bus.write_bytes(ARG_BUF - 4, &[0xa5; SARGS_SIZE + 8])
            .unwrap();
        completed(&mut kernel, &mut cpu, &mut bus, Some(u64::from(top)));
        assert_eq!(
            kernel.main_thread(),
            Some(&MainThread {
                id: 1,
                gp: GP,
                stack_base: low,
                stack_physical_base: low,
                stack_size: 0x80000,
                initial_sp: top,
                args: ARG_BUF,
                argc: 3,
                root_func: ROOT,
            })
        );
        assert_eq!(bus.read_u32(ARG_BUF), Ok(3));
        for (index, offset) in [0x44, 0x49, 0x4c].into_iter().enumerate() {
            assert_eq!(
                bus.read_u32(ARG_BUF + 4 + index as u32 * 4),
                Ok(ARG_BUF + offset)
            );
        }
        assert!(bus
            .read_bytes(ARG_BUF + 16, 13 * 4)
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        assert_eq!(
            bus.read_bytes(ARG_BUF + 0x44, 9).unwrap(),
            b"boot\0\xc3\xa9\0\0"
        );
        assert!(bus
            .read_bytes(ARG_BUF + 0x4d, PAYLOAD_SIZE - 9)
            .unwrap()
            .iter()
            .all(|byte| *byte == 0));
        assert_eq!(bus.read_bytes(ARG_BUF - 4, 4).unwrap(), &[0xa5; 4]);
        assert_eq!(
            bus.read_bytes(ARG_BUF + SARGS_SIZE as u32, 4).unwrap(),
            &[0xa5; 4]
        );
        assert_eq!(bus.read_bytes(low, 16).unwrap(), &[0x6a; 16]);
        assert_eq!(bus.read_bytes(top - 16, 32).unwrap(), &[0x6b; 32]);
        let pc = cpu.pc();
        cpu.step(&mut bus).unwrap();
        assert_eq!(
            cpu.pc(),
            pc + 4,
            "HLE must also advance the pending next PC"
        );
    }

    #[test]
    fn explicit_stack_and_argument_pointers_retain_each_supported_alias() {
        let mut bus = Bus::default();
        for alias in [0, 0x8000_0000, 0xa000_0000] {
            let mut kernel = Kernel::new(IMAGE_END, &["x"]).unwrap();
            let stack = alias + RAM_SIZE as u32 - 32;
            let args = alias + ARG_BUF;
            let mut cpu = caller(&mut bus, 0x3c, thread_args(stack, 32, args, alias + ROOT));
            completed(
                &mut kernel,
                &mut cpu,
                &mut bus,
                Some(u64::from(alias + RAM_SIZE as u32 - 16)),
            );
            let thread = kernel.main_thread().unwrap();
            assert_eq!(thread.stack_base, stack);
            assert_eq!(thread.stack_physical_base, RAM_SIZE as u32 - 32);
            assert_eq!(thread.root_func, alias + ROOT);
            assert_eq!(bus.read_u32(ARG_BUF + 4), Ok(args + 0x44));
            assert_eq!(bus.read_bytes(ARG_BUF + 0x44, 2).unwrap(), b"x\0");
        }
    }

    #[test]
    fn empty_and_maximum_argument_buffers_initialize_the_whole_structure() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        bus.write_bytes(ARG_BUF, &[0xff; SARGS_SIZE]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        assert_eq!(
            bus.read_bytes(ARG_BUF, SARGS_SIZE).unwrap(),
            &[0; SARGS_SIZE]
        );

        let mut kernel = Kernel::new(IMAGE_END, &[""; MAX_ARGS]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        assert_eq!(bus.read_u32(ARG_BUF), Ok(15));
        for index in 0..15 {
            assert_eq!(
                bus.read_u32(ARG_BUF + 4 + index * 4),
                Ok(ARG_BUF + 0x44 + index)
            );
        }
        assert_eq!(bus.read_u32(ARG_BUF + 4 + 15 * 4), Ok(0));

        let a = "a".repeat(127);
        let b = "b".repeat(127);
        let mut kernel = Kernel::new(IMAGE_END, &[&a, &b]).unwrap();
        let args = 0xa000_0000 + RAM_SIZE as u32 - SARGS_SIZE as u32;
        let mut cpu = caller(
            &mut bus,
            0x3c,
            thread_args(STACK_BASE, STACK_SIZE, args, ROOT),
        );
        completed(
            &mut kernel,
            &mut cpu,
            &mut bus,
            Some(u64::from(STACK_BASE + STACK_SIZE - 16)),
        );
        assert_eq!(bus.read_u32(args + 4), Ok(args + 0x44));
        assert_eq!(bus.read_u32(args + 8), Ok(args + 0xc4));
        assert_eq!(bus.read_bytes(args + 0x44, 127).unwrap(), a.as_bytes());
        assert_eq!(bus.read_u8(args + 0xc3), Ok(0));
        assert_eq!(bus.read_bytes(args + 0xc4, 127).unwrap(), b.as_bytes());
        assert_eq!(bus.read_u8(0xa1ff_ffff), Ok(0));
    }

    #[test]
    fn invalid_thread_parameters_never_write_or_retire() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &["saved"]).unwrap();
        let valid = thread_args(u32::MAX, 0x80000, ARG_BUF, ROOT);
        let mut cases = Vec::new();
        for size in [
            0,
            16,
            31,
            33,
            0xffff_fff0,
            RAM_SIZE as u32,
            RAM_SIZE as u32 + 16,
        ] {
            let mut args = valid;
            args[2] = size;
            cases.push(args);
        }
        for stack in [
            STACK_BASE + 1,
            RESERVED_RAM - 16,
            IMAGE_END & !15,
            RAM_SIZE as u32 - 16,
            0x81ff_fff0,
            0xffff_fff0,
            GIF_FIFO,
            SCRATCHPAD_BASE,
            0x2000_0000,
        ] {
            let mut args = valid;
            args[1] = stack;
            args[2] = 32;
            cases.push(args);
        }
        for address in [
            0,
            ARG_BUF + 1,
            RESERVED_RAM - 4,
            0x8000_0000,
            RAM_SIZE as u32 - SARGS_SIZE as u32 + 4,
            GIF_CTRL,
            SCRATCHPAD_BASE,
            0x2010_0000,
            0xffff_fffc,
            0x81f8_0000,
            0xa1ff_ff00,
        ] {
            let mut args = valid;
            args[3] = address;
            cases.push(args);
        }
        for root in [
            0,
            ROOT + 1,
            RESERVED_RAM - 4,
            RAM_SIZE as u32,
            GIF_CTRL,
            SCRATCHPAD_BASE,
        ] {
            let mut args = valid;
            args[4] = root;
            cases.push(args);
        }
        for args in cases {
            let mut cpu = caller(&mut bus, 0x3c, args);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidArgument { selector: 0x3c, .. }
            ));
        }
    }

    #[test]
    fn argument_overlap_checks_the_whole_physical_allocation_and_allows_adjacency() {
        let mut bus = Bus::default();
        for args_address in [
            0x8000_0000 + STACK_BASE,
            0xa000_0000 + STACK_BASE - 4,
            STACK_BASE + STACK_SIZE - 4,
        ] {
            let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
            let mut cpu = caller(
                &mut bus,
                0x3c,
                thread_args(STACK_BASE, STACK_SIZE, args_address, ROOT),
            );
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidArgument { .. }
            ));
        }
        for args_address in [STACK_BASE - SARGS_SIZE as u32, STACK_BASE + STACK_SIZE] {
            let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
            let mut cpu = caller(
                &mut bus,
                0x3c,
                thread_args(STACK_BASE, STACK_SIZE, args_address, ROOT),
            );
            completed(
                &mut kernel,
                &mut cpu,
                &mut bus,
                Some(u64::from(STACK_BASE + STACK_SIZE - 16)),
            );
        }
    }

    #[test]
    fn thread_setup_cannot_repeat_or_replace_launch_arguments() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &["original"]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        let mut cpu = caller(
            &mut bus,
            0x3c,
            thread_args(u32::MAX, 0x80000, ARG_BUF, ROOT),
        );
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
    }

    #[test]
    fn automatic_heap_uses_stack_base_and_heap_alias_independently_of_stack_alias() {
        let mut bus = Bus::default();
        for stack_alias in [0, 0x8000_0000, 0xa000_0000] {
            for heap_alias in [0, 0x8000_0000, 0xa000_0000] {
                let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
                init_thread(&mut kernel, &mut bus, stack_alias);
                let base = heap_alias + HEAP_BASE;
                let end = heap_alias + STACK_BASE;
                let mut cpu = caller(&mut bus, 0x3d, [base, u32::MAX, 0, 0, 0]);
                let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
                completed(&mut kernel, &mut cpu, &mut bus, None);
                assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
                assert_eq!(kernel.heap(), Some(&Heap { base, end }));
                assert_eq!(
                    kernel.main_thread().unwrap().stack_physical_base,
                    STACK_BASE
                );
                assert_ne!(end, kernel.main_thread().unwrap().initial_sp);
                let mut cpu = caller(&mut bus, 0x3e, [0; 5]);
                let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
                completed(&mut kernel, &mut cpu, &mut bus, Some(u64::from(end)));
                assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
            }
        }
    }

    #[test]
    fn automatic_stack_and_heap_have_distinct_sp_stack_base_and_image_end() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let mut cpu = caller(
            &mut bus,
            0x3c,
            thread_args(u32::MAX, 0x80000, ARG_BUF, ROOT),
        );
        completed(&mut kernel, &mut cpu, &mut bus, Some(RAM_SIZE as u64 - 16));
        let base = 0x8000_0000 + HEAP_BASE;
        let end = 0x8000_0000 + RAM_SIZE as u32 - 0x80000;
        let mut cpu = caller(&mut bus, 0x3d, [base, u32::MAX, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, None);
        assert_eq!(kernel.heap(), Some(&Heap { base, end }));
        assert_eq!(
            kernel.main_thread().unwrap().stack_physical_base,
            0x01f8_0000
        );
        assert_eq!(kernel.main_thread().unwrap().initial_sp, 0x01ff_fff0);
        assert!(end - base > 0x100000);
        let mut cpu = caller(&mut bus, 0x3e, [0; 5]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(u64::from(end)));
    }

    #[test]
    fn explicit_positive_heap_sizes_are_byte_counts_not_alignment_or_defaults() {
        let mut bus = Bus::default();
        for size in [1, 17, STACK_BASE - HEAP_BASE] {
            let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
            init_thread(&mut kernel, &mut bus, 0);
            let base = 0xa000_0000 + HEAP_BASE;
            let mut cpu = caller(&mut bus, 0x3d, [base, size, 0, 0, 0]);
            completed(&mut kernel, &mut cpu, &mut bus, None);
            assert_eq!(
                kernel.heap(),
                Some(&Heap {
                    base,
                    end: base + size
                })
            );
            let mut cpu = caller(&mut bus, 0x3e, [0; 5]);
            completed(
                &mut kernel,
                &mut cpu,
                &mut bus,
                Some(u64::from(base + size)),
            );
            let mut cpu = caller(&mut bus, 0x3d, [base, size, 0, 0, 0]);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidContext { .. }
            ));
        }
    }

    #[test]
    fn invalid_heap_arguments_preserve_the_configured_thread_and_all_memory() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        init_thread(&mut kernel, &mut bus, 0x8000_0000);
        let cases = [
            [HEAP_BASE, 0],
            [HEAP_BASE, 0xffff_fffe],
            [HEAP_BASE, 0x8000_0000],
            [HEAP_BASE, STACK_BASE - HEAP_BASE + 1],
            [HEAP_BASE, RAM_SIZE as u32],
            [HEAP_BASE + 1, 16],
            [IMAGE_END & !15, 16],
            [RESERVED_RAM - 16, 32],
            [STACK_BASE, u32::MAX],
            [STACK_BASE + 16, u32::MAX],
            [0xa000_0000 + STACK_BASE - 16, 32],
            [0x81ff_fff0, 32],
            [0xffff_fff0, 32],
            [GIF_FIFO, 16],
            [SCRATCHPAD_BASE, 16],
            [0x2010_0000, 16],
        ];
        for [base, size] in cases {
            let mut cpu = caller(&mut bus, 0x3d, [base, size, 0, 0, 0]);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidArgument { selector: 0x3d, .. }
            ));
        }
        let mut cpu = caller(&mut bus, 0x3d, [HEAP_BASE, u32::MAX, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, None);
        assert_eq!(kernel.heap().unwrap().end, STACK_BASE);
    }

    #[test]
    fn memory_size_is_available_before_init_but_thread_and_heap_queries_require_state() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(RAM_SIZE as u64));
        for selector in [0x2f, 0x3d, 0x3e] {
            let mut cpu = caller(&mut bus, selector, [HEAP_BASE, u32::MAX, 0, 0, 0]);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidContext { .. }
            ));
        }
        init_thread(&mut kernel, &mut bus, 0);
        let mut cpu = caller(&mut bus, 0x2f, [0; 5]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(1));
        let mut cpu = caller(&mut bus, 0x3e, [0; 5]);
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
        let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(RAM_SIZE as u64));
    }

    #[test]
    fn flush_cache_is_only_a_coherent_flat_memory_no_op_and_preserves_v0() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        for mode in [0, 1, 2, 3, u32::MAX] {
            let mut cpu = caller(&mut bus, 0x64, [mode, 0, 0, 0, 0]);
            let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
            completed(&mut kernel, &mut cpu, &mut bus, None);
            assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
            assert_eq!(kernel.main_thread(), None);
            assert_eq!(kernel.heap(), None);
        }
    }

    #[test]
    fn dispatch_uses_signed_v1_not_the_instruction_immediate_or_an_absolute_value() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
        bus.write_u32(cpu.pc(), (0xabcde << 6) | SYSCALL).unwrap();
        completed(&mut kernel, &mut cpu, &mut bus, Some(RAM_SIZE as u64));
        for selector in [
            0,
            1,
            4,
            0x20,
            0x7e,
            0x80,
            0x0100_003c,
            -0x2f,
            -0x3c,
            -0x3d,
            -0x3e,
            -0x64,
            -0x7f,
            i32::MIN,
        ] {
            let mut cpu = caller(&mut bus, selector, [0; 5]);
            assert_eq!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::UnsupportedSyscall { selector }
            );
        }
    }

    #[test]
    fn invalid_instruction_fetch_and_delay_slot_contexts_are_transactional() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        for instruction in [0, 0x0000_000d, 0x2400_000c] {
            let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
            bus.write_u32(cpu.pc(), instruction).unwrap();
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidContext { .. }
            ));
        }
        let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
        bus.write_u32(cpu.pc(), 0x1000_0001).unwrap(); // BEQ zero, zero, +1
        bus.write_u32(cpu.pc() + 4, SYSCALL).unwrap();
        cpu.step(&mut bus).unwrap();
        assert!(cpu.in_delay_slot());
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
        for pc in [ENTRY + 1, 0xffff_fffc, GIF_CTRL] {
            let mut cpu = Cpu::new(pc);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::Memory(_)
            ));
        }
        assert_eq!(kernel.handled_syscalls(), 0);
    }

    #[test]
    fn create_sema_snapshots_stack_parameters_and_ignores_input_output_fields() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let mut cpu = caller(
            &mut bus,
            0x3c,
            thread_args(u32::MAX, 0x80000, ARG_BUF, ROOT),
        );
        completed(&mut kernel, &mut cpu, &mut bus, Some(RAM_SIZE as u64 - 16));

        let address = RAM_SIZE as u32 - 0x70;
        sema_parameters(
            &mut bus,
            address,
            [0x8000_0000, 7, 3, u32::MAX, 0, 0x89ab_cdef],
        );
        let mut cpu = caller(&mut bus, 0x40, [address, 0, 0, 0, 0]);
        // Install the synthetic caller's actual SP with another guest LQ.
        let sp = (cpu.register(29).unwrap() & !(u64::MAX as u128)) | u128::from(address);
        bus.write_u128(0x1100, sp).unwrap();
        let pc = cpu.pc();
        bus.write_u32(pc, (0x1e << 26) | (29 << 16) | 0x1100)
            .unwrap();
        bus.write_u32(pc + 4, SYSCALL).unwrap();
        bus.write_u32(pc + 8, 0).unwrap();
        cpu.step(&mut bus).unwrap();
        assert_eq!(cpu.register(29).unwrap() as u32, address);
        assert_eq!(cpu.register(4).unwrap() as u32, address);
        let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
        completed(&mut kernel, &mut cpu, &mut bus, Some(1));
        assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
        let first = Semaphore {
            id: 1,
            count: 3,
            max_count: 7,
            init_count: 3,
            attr: 0,
            option: 0x89ab_cdef,
        };
        assert_eq!(kernel.semaphores(), &[first]);

        sema_parameters(&mut bus, address, [u32::MAX, 1, 0, 123, 0, u32::MAX]);
        assert_eq!(
            kernel.semaphores(),
            &[first],
            "records must not borrow guest storage"
        );
        let mut cpu = caller(&mut bus, 0x40, [address, 0, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(2));
        assert_eq!(kernel.semaphores()[0], first);
        assert_eq!(
            kernel.semaphores()[1],
            Semaphore {
                id: 2,
                count: 0,
                max_count: 1,
                init_count: 0,
                attr: 0,
                option: u32::MAX
            }
        );
    }

    #[test]
    fn create_sema_accepts_ram_aliases_boundary_spans_and_signed_count_limits() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        let cases = [
            (SEMA_BUF, 1, 0, 0),
            (0x8000_0000 + SEMA_BUF, 0x7fff_ffff, 0x7fff_ffff, u32::MAX),
            (0xa000_0000 + SEMA_BUF, 1, 1, 0x8000_0000),
            (0xa000_0000 + RAM_SIZE as u32 - 24, 7, 5, 0x1234_5678),
        ];
        for (index, (address, max_count, init_count, option)) in cases.into_iter().enumerate() {
            sema_parameters(
                &mut bus,
                address,
                [u32::MAX, max_count, init_count, u32::MAX, 0, option],
            );
            let mut cpu = caller(&mut bus, 0x40, [address, 0, 0, 0, 0]);
            let id = index as u32 + 1;
            completed(&mut kernel, &mut cpu, &mut bus, Some(u64::from(id)));
            assert_eq!(
                kernel.semaphores()[index],
                Semaphore {
                    id,
                    count: init_count as i32,
                    max_count: max_count as i32,
                    init_count: init_count as i32,
                    attr: 0,
                    option,
                }
            );
        }
    }

    #[test]
    fn create_sema_rejects_invalid_spans_and_profile_parameters_without_mutation() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        sema_parameters(&mut bus, SEMA_BUF, [123, 1, 0, 456, 0, 0]);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(1));
        for address in [
            0,
            SEMA_BUF + 1,
            SEMA_BUF + 2,
            RESERVED_RAM - 4,
            0x8000_0000,
            0xa000_0000 + RESERVED_RAM - 4,
            RAM_SIZE as u32 - 20,
            0x81ff_ffec,
            0xffff_fffc,
            GIF_CTRL,
            GIF_FIFO,
            SCRATCHPAD_BASE,
            0x2000_0000 + SEMA_BUF,
            RAM_SIZE as u32,
        ] {
            let mut cpu = caller(&mut bus, 0x40, [address, 0, 0, 0, 0]);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidArgument { selector: 0x40, .. }
            ));
        }
        for (max_count, init_count, attr, reason) in [
            (0, 0, 0, "max_count"),
            (u32::MAX, 0, 0, "max_count"),
            (0x8000_0000, 0, 0, "max_count"),
            (1, u32::MAX, 0, "init_count"),
            (1, 0x8000_0000, 0, "init_count"),
            (1, 2, 0, "init_count"),
            (1, 0, 1, "attr"),
            (1, 0, u32::MAX, "attr"),
        ] {
            sema_parameters(
                &mut bus,
                SEMA_BUF,
                [u32::MAX, max_count, init_count, u32::MAX, attr, 0],
            );
            let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
            let error = rejected(&mut kernel, &mut cpu, &mut bus);
            assert!(matches!(
                error,
                KernelError::InvalidArgument { selector: 0x40, .. }
            ));
            assert!(error.to_string().contains("profile"));
            assert!(error.to_string().contains(reason));
        }
        assert_eq!(kernel.semaphores().len(), 1);
    }

    #[test]
    fn create_sema_requires_main_thread_and_precise_syscall_context() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        sema_parameters(&mut bus, SEMA_BUF, [0, 1, 0, 0, 0, 0]);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
        init_thread(&mut kernel, &mut bus, 0);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        bus.write_u32(cpu.pc(), 0).unwrap();
        assert_eq!(cpu.instructions_retired(), 9);
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
        assert_eq!(
            cpu.instructions_retired(),
            9,
            "earlier LQ steps remain committed"
        );
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        bus.write_u32(cpu.pc(), 0x1000_0001).unwrap();
        bus.write_u32(cpu.pc() + 4, SYSCALL).unwrap();
        cpu.step(&mut bus).unwrap();
        assert!(cpu.in_delay_slot());
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
        assert!(kernel.semaphores().is_empty());
        assert_eq!(kernel.handled_syscalls(), 1);
    }

    #[test]
    fn create_sema_capacity_returns_sign_extended_failure_and_retires_once() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        sema_parameters(
            &mut bus,
            SEMA_BUF,
            [u32::MAX, 3, 2, u32::MAX, 0, 0x1357_2468],
        );
        for id in 1..=MAX_SEMAPHORES as u32 {
            let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
            completed(&mut kernel, &mut cpu, &mut bus, Some(u64::from(id)));
            assert_eq!(kernel.semaphores().len(), id as usize);
            assert_eq!(kernel.semaphores()[id as usize - 1].id, id);
        }
        let records = kernel.semaphores().to_vec();
        let allocation = kernel.semaphores().as_ptr();
        for _ in 0..2 {
            let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
            let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
            completed(&mut kernel, &mut cpu, &mut bus, Some(u64::MAX));
            assert_eq!(cpu.register(2).unwrap() as u64, u64::MAX);
            assert_eq!(kernel.semaphores(), records);
            assert_eq!(kernel.semaphores().as_ptr(), allocation);
            assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
        }
        assert_eq!(kernel.handled_syscalls(), 1 + MAX_SEMAPHORES as u64 + 2);
        // Invalid inputs still fail validation rather than being masked by capacity.
        sema_parameters(&mut bus, SEMA_BUF, [0, 1, 0, 0, 1, 0]);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidArgument { selector: 0x40, .. }
        ));
    }

    #[test]
    fn create_sema_clones_remain_independent_and_new_resets_ids_and_state() {
        let mut bus = Bus::default();
        let mut original = Kernel::new(IMAGE_END, &[]).unwrap();
        init_thread(&mut original, &mut bus, 0);
        sema_parameters(&mut bus, SEMA_BUF, [0, 1, 1, 0, 0, 77]);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        completed(&mut original, &mut cpu, &mut bus, Some(1));
        let mut cloned = original.clone();
        cloned.semaphores.shrink_to_fit();
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        completed(&mut cloned, &mut cpu, &mut bus, Some(2));
        assert_eq!(original.semaphores().len(), 1);
        assert_eq!(cloned.semaphores().len(), 2);
        assert_eq!(cloned.semaphores()[0], original.semaphores()[0]);
        assert!(cloned.semaphores.capacity() >= MAX_SEMAPHORES);

        let mut reset = Kernel::new(IMAGE_END, &[]).unwrap();
        assert!(reset.semaphores().is_empty());
        assert!(reset.main_thread().is_none());
        assert!(reset.heap().is_none());
        assert_eq!(reset.handled_syscalls(), 0);
        init_thread(&mut reset, &mut bus, 0);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        completed(&mut reset, &mut cpu, &mut bus, Some(1));
        assert_eq!(reset.semaphores(), original.semaphores());
    }

    #[test]
    fn remaining_semaphore_calls_and_negative_variants_stay_unsupported() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        init_thread(&mut kernel, &mut bus, 0);
        sema_parameters(&mut bus, SEMA_BUF, [0, 1, 0, 0, 0, 0]);
        let mut cpu = caller(&mut bus, 0x40, [SEMA_BUF, 0, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(1));
        for selector in (0x41..=0x49)
            .chain((-0x49..=-0x40).rev())
            .chain([0x0100_0040])
        {
            let mut cpu = caller(&mut bus, selector, [1, SEMA_BUF, 0, 0, 0]);
            assert_eq!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::UnsupportedSyscall { selector }
            );
        }
    }

    #[test]
    fn set_syscall_registers_replaces_and_preserves_void_result() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        assert_eq!(kernel.syscall_handler(0x83), None);
        for address in [ROOT, 0x8000_0000 + ROOT + 4, 0xa000_0000 + ROOT + 8] {
            let mut cpu = caller(&mut bus, 0x74, [0x83, address, 0, 0, 0]);
            let ram = bus.read_bytes(0, RAM_SIZE).unwrap().to_vec();
            completed(&mut kernel, &mut cpu, &mut bus, None);
            assert!(bus.read_bytes(0, RAM_SIZE).unwrap() == ram);
            assert_eq!(cpu.register(2), Some(V0));
            assert_eq!(kernel.syscall_handler(0x83), Some(address));
            let pc = cpu.pc();
            cpu.step(&mut bus).unwrap();
            assert_eq!(cpu.pc(), pc + 4);
        }
        assert_eq!(kernel.handled_syscalls(), 3);
        assert!(kernel.main_thread().is_none());
        assert!(kernel.heap().is_none());
        assert!(kernel.semaphores().is_empty());
        for index in [0x100, u32::MAX as usize, usize::MAX] {
            assert_eq!(kernel.syscall_handler(index), None);
        }
        kernel.handled_syscalls = u64::MAX;
        let mut cpu = caller(&mut bus, 0x74, [0x84, ROOT + 12, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, None);
        assert_eq!(kernel.handled_syscalls(), 0);
        assert_eq!(kernel.syscall_handler(0x84), Some(ROOT + 12));
    }

    #[test]
    fn set_syscall_accepts_ram_aliases_and_exact_table_boundaries() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        for alias in [0, 0x8000_0000, 0xa000_0000] {
            for (index, physical) in [(0, RESERVED_RAM), (255, RAM_SIZE as u32 - 4)] {
                let address = alias + physical;
                let mut cpu = caller(&mut bus, 0x74, [index, address, 0, 0, 0]);
                completed(&mut kernel, &mut cpu, &mut bus, None);
                assert_eq!(kernel.syscall_handler(index as usize), Some(address));
            }
        }
        assert_eq!(kernel.syscall_handler(0), Some(0xa000_0000 + RESERVED_RAM));
        assert_eq!(kernel.syscall_handler(255), Some(0xa1ff_fffc));
        assert_eq!(kernel.syscall_handler(256), None);
        assert_eq!(kernel.handled_syscalls(), 6);
    }

    #[test]
    fn set_syscall_rejects_out_of_profile_indices_and_invalid_handlers_atomically() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let mut cpu = caller(&mut bus, 0x74, [0x83, ROOT, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, None);
        for index in [0x100, 0x12c, 0x8000_0000, u32::MAX, 0x0100_0083] {
            let mut cpu = caller(&mut bus, 0x74, [index, ROOT + 4, 0, 0, 0]);
            let error = rejected(&mut kernel, &mut cpu, &mut bus);
            assert!(matches!(
                error,
                KernelError::InvalidArgument { selector: 0x74, .. }
            ));
            assert!(error.to_string().contains("unsupported"));
        }
        for address in [
            0,
            ROOT + 1,
            ROOT + 2,
            RESERVED_RAM - 4,
            0x8000_0000,
            0xa000_0000 + RESERVED_RAM - 4,
            RAM_SIZE as u32 - 2,
            RAM_SIZE as u32,
            0x8200_0000,
            0xa200_0000,
            0xffff_fffc,
            GIF_CTRL,
            GIF_FIFO,
            SCRATCHPAD_BASE,
            0x2000_0000 + ROOT,
        ] {
            let mut cpu = caller(&mut bus, 0x74, [0x83, address, 0, 0, 0]);
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidArgument { selector: 0x74, .. }
            ));
        }
        assert_eq!(kernel.syscall_handler(0x83), Some(ROOT));
        assert_eq!(kernel.handled_syscalls(), 1);
    }

    #[test]
    fn set_syscall_hooks_preempt_builtins_unknown_services_and_further_registration() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let hooks = [
            (0x2f, ROOT),
            (0x3c, ROOT + 4),
            (0x3d, ROOT + 8),
            (0x3e, ROOT + 12),
            (0x40, ROOT + 16),
            (0x64, ROOT + 20),
            (0x7f, ROOT + 24),
            (0x83, ROOT + 28),
            (0, ROOT + 32),
            (255, ROOT + 36),
            // Hook SetSyscall last: subsequent registration must also stop.
            (0x74, ROOT + 40),
        ];
        for (selector, address) in hooks {
            let mut cpu = caller(&mut bus, 0x74, [selector as u32, address, 0, 0, 0]);
            completed(&mut kernel, &mut cpu, &mut bus, None);
        }
        for (selector, address) in hooks {
            let mut cpu = caller(&mut bus, selector, [u32::MAX; 5]);
            let error = rejected(&mut kernel, &mut cpu, &mut bus);
            assert_eq!(error, KernelError::GuestSyscallHook { selector, address });
            assert!(error
                .to_string()
                .contains("guest syscall handler execution is unsupported"));
            assert!(error.to_string().contains(&format!("{address:#010x}")));
            assert!(error.source().is_none());
        }
        let mut cpu = caller(&mut bus, 0x74, [0x84, ROOT, 0, 0, 0]);
        assert_eq!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::GuestSyscallHook {
                selector: 0x74,
                address: ROOT + 40
            }
        );
        assert_eq!(kernel.syscall_handler(0x84), None);
        for selector in [
            -0x2f,
            -0x3c,
            -0x3d,
            -0x3e,
            -0x40,
            -0x64,
            -0x74,
            -0x7f,
            -0x83,
            -255,
            i32::MIN,
            0x100,
            0x0100_0083,
        ] {
            let mut cpu = caller(&mut bus, selector, [0; 5]);
            assert_eq!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::UnsupportedSyscall { selector }
            );
        }
        assert_eq!(kernel.handled_syscalls(), hooks.len() as u64);
        assert!(kernel.main_thread().is_none());
        assert!(kernel.heap().is_none());
        assert!(kernel.semaphores().is_empty());
    }

    #[test]
    fn set_syscall_context_validation_precedes_even_a_registered_setter_hook() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        let mut cpu = caller(&mut bus, 0x74, [0x74, ROOT, 0, 0, 0]);
        completed(&mut kernel, &mut cpu, &mut bus, None);
        for instruction in [0, 0x0000_000d, 0x2400_000c] {
            let mut cpu = caller(&mut bus, 0x74, [0x83, ROOT + 4, 0, 0, 0]);
            bus.write_u32(cpu.pc(), instruction).unwrap();
            assert!(matches!(
                rejected(&mut kernel, &mut cpu, &mut bus),
                KernelError::InvalidContext { .. }
            ));
            assert_eq!(cpu.instructions_retired(), 9);
        }
        let mut cpu = caller(&mut bus, 0x74, [0x83, ROOT + 4, 0, 0, 0]);
        bus.write_u32(cpu.pc(), 0x1000_0001).unwrap();
        bus.write_u32(cpu.pc() + 4, SYSCALL).unwrap();
        cpu.step(&mut bus).unwrap();
        assert!(cpu.in_delay_slot());
        assert!(matches!(
            rejected(&mut kernel, &mut cpu, &mut bus),
            KernelError::InvalidContext { .. }
        ));
        assert_eq!(cpu.instructions_retired(), 10);
        assert_eq!(kernel.syscall_handler(0x83), None);
        assert_eq!(kernel.handled_syscalls(), 1);
    }

    #[test]
    fn set_syscall_clones_are_independent_and_new_clears_all_hooks() {
        let mut bus = Bus::default();
        let mut original = Kernel::new(IMAGE_END, &[]).unwrap();
        for (index, address) in [(0x7f, ROOT), (0x83, ROOT + 4)] {
            let mut cpu = caller(&mut bus, 0x74, [index, address, 0, 0, 0]);
            completed(&mut original, &mut cpu, &mut bus, None);
        }
        let mut cloned = original.clone();
        assert_eq!(cloned, original);
        let mut cpu = caller(&mut bus, 0x74, [0x7f, 0xa000_0000 + ROOT, 0, 0, 0]);
        completed(&mut cloned, &mut cpu, &mut bus, None);
        assert_eq!(original.syscall_handler(0x7f), Some(ROOT));
        assert_eq!(cloned.syscall_handler(0x7f), Some(0xa000_0000 + ROOT));
        assert_eq!(original.handled_syscalls(), 2);
        assert_eq!(cloned.handled_syscalls(), 3);
        let mut cpu = caller(&mut bus, 0x74, [0x74, ROOT + 8, 0, 0, 0]);
        completed(&mut original, &mut cpu, &mut bus, None);

        let mut reset = Kernel::new(IMAGE_END, &[]).unwrap();
        assert!((0..SYSCALL_TABLE_SIZE).all(|index| reset.syscall_handler(index).is_none()));
        assert_eq!(reset.syscall_handler(usize::MAX), None);
        assert_eq!(reset.handled_syscalls(), 0);
        let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
        completed(&mut reset, &mut cpu, &mut bus, Some(RAM_SIZE as u64));
        let mut cpu = caller(&mut bus, 0x74, [0x83, ROOT + 12, 0, 0, 0]);
        completed(&mut reset, &mut cpu, &mut bus, None);
        assert_eq!(reset.syscall_handler(0x83), Some(ROOT + 12));
        assert_eq!(original.syscall_handler(0x83), Some(ROOT + 4));
        assert_eq!(original.syscall_handler(0x74), Some(ROOT + 8));
    }

    #[test]
    fn successful_counter_wrap_is_infallible_and_errors_have_descriptive_sources() {
        let mut bus = Bus::default();
        let mut kernel = Kernel::new(IMAGE_END, &[]).unwrap();
        kernel.handled_syscalls = u64::MAX;
        let mut cpu = caller(&mut bus, 0x7f, [0; 5]);
        completed(&mut kernel, &mut cpu, &mut bus, Some(RAM_SIZE as u64));
        assert_eq!(kernel.handled_syscalls(), 0);

        let error = KernelError::InvalidArgument {
            selector: 0x3c,
            reason: "invalid stack",
        };
        assert!(error.to_string().contains("0x0000003c"));
        assert!(error.to_string().contains("invalid stack"));
        assert!(error.source().is_none());
        let memory = KernelError::from(BusError::Unmapped {
            address: 0,
            size: 4,
        });
        assert!(memory.to_string().contains("memory access failed"));
        assert!(memory.source().is_some());
        assert!(KernelError::InvalidContext {
            reason: "delay slot"
        }
        .to_string()
        .contains("delay slot"));
        assert!(KernelError::InvalidLaunch {
            reason: "too many arguments"
        }
        .to_string()
        .contains("too many arguments"));
        assert!(KernelError::UnsupportedSyscall { selector: -0x3c }
            .to_string()
            .contains("-60"));
    }
}
