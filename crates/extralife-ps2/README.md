# extralife-ps2 — native Rust PS2 development

**Current milestone: seekable ISO boot-file loading, expanded EE execution,
real guest-driven GIF/GS rendering, and explicit startup kernel HLE.
This is not yet a playable PS2 emulator.**

The library builds for native Rust and WASM. No C++ emulator runtime is used.
PS2 is **not** registered as `device="ps2"` or included in the public npm package:
there is not yet a complete machine, timed display output, or controller path.

## Reference and licensing

[RustEE](https://github.com/cakehonolulu/RustEE), MIT, is the implementation
reference, pinned to `4e97a47af00fcd7c5589e21498407065c6f76773`. It is early-stage,
not a complete core or an accuracy oracle. The retained copyright notice and
consulted source paths are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Missing hardware is independently implemented from documentation. No PCSX2/GPL
or Play!/BSD code has been translated, and ExtraLife's MIT/ISC-only porting
policy is unchanged. No commercial game, BIOS, or SDK binaries are distributed.

## What works

### Emotion Engine

- 32 MiB heap-backed RAM, 16 KiB scratchpad, checked little-endian accesses up to
  128 bits, and KSEG0/KSEG1 aliases. No large stack temporary or host fastmem.
- 32 × 128-bit GPRs, immutable zero, scalar upper-half preservation, scalar
  integer ALU/shifts/comparisons, normal/likely branches and separate delay slots.
- Scalar loads/stores, LQ/SQ, and little-endian LWL/LWR/LDL/LDR/SWL/SWR/SDL/SDR.
- Both HI/LO pipelines, multiply/divide and multiply-add variants, packed logical,
  copy/interleave/pack, modular and saturating arithmetic, packed comparisons,
  shifts, PLZCW, MTSAB/MTSAH and QFSRV. Other MMI operations remain unsupported.
- COP1 raw register transfers, LWC1/SWC1, FCR31 controls, MOV.S/ABS.S/NEG.S, and
  ADD.S/SUB.S/ADDA.S/SUBA.S with ACC and O/U cause/sticky flags.
- Floating-point add/subtract uses integer significands, finite exponent 255,
  denormal flushing, signed zero, truncation, and saturation—not host `f32`.
  **It is not hardware-exact rounding:** documented EE least-significant-bit
  differences are not fully specified. Rational-model tests are not physical
  hardware conformance. Other FPU arithmetic, comparisons and branches are absent.
- Bounded instruction stepping; unsupported operations produce precise faults
  with PC, opcode and delay-slot context. The faulting instruction leaves state
  unchanged; earlier successful instructions remain committed.

### ELF and disc input

`Ps2::load_elf` validates static ELF32 / little-endian / EM_MIPS / ET_EXEC,
PT_LOAD spans, alignment, overlap and a complete executable entry instruction.
Invalid reloads preserve the machine; successful reloads clear CPU, RAM,
scratchpad, GS local memory and GIF parsing, including BSS.

`disc::Iso9660<R: Read + Seek>` reads only bounded volume descriptors,
directories, SYSTEM.CNF and requested files. It supports case-insensitive,
versioned names and nested `cdrom0:\\DIR\\GAME.ELF;1` BOOT2 paths. File positions
are checked `u64`, including beyond 2 GiB. Directory lengths need not fill their
last sector; records may not cross sector or declared-directory boundaries.

Limits include 1 MiB per directory, 16 KiB config, 16 path components and 32 MiB
per requested file. Malformed/endian-conflicting records, traversal, ambiguous
names, truncation, interleaving and multi-extent files are rejected. Only cooked,
2048-byte, single-volume primary ISO9660 is supported—not raw-sector images or
Joliet/Rock Ridge names. This is **boot-file discovery, not CDVD emulation**.

### Opt-in startup kernel HLE

`load_elf` remains bare-metal and stops at SYSCALL. Use
`Ps2::load_elf_hle(elf_bytes, arguments)` explicitly to enable the limited,
single-main-thread startup profile. No proprietary BIOS or SDK implementation
is included. ELF and launch-argument validation finish before any reset/write;
failed bare or HLE reloads preserve the full machine and its current profile.
Successful bare reloads disable HLE; successful HLE reloads create fresh records.

Supported positive selectors:

| Selector | Service | Implemented effect |
| --- | --- | --- |
| `0x3c` | SetupThread | Track main-thread/GP/root/stack metadata; initialize guest Sargs; return initial SP |
| `0x3d` | SetupHeap | Record a validated heap interval; void return preserves v0 |
| `0x3e` | EndOfHeap | Return the configured exclusive heap limit |
| `0x2f` | GetThreadId | Return the tracked main-thread ID |
| `0x7f` | GetMemorySize | Return the profile's 32 MiB RAM size |
| `0x64` | FlushCache | No additional effect in coherent flat memory; no dirty cache or DMA is modeled |
| `0x40` | CreateSema | Copy stack/RAM parameters into bounded, ID-bearing records; no wait/signal scheduling |
| `0x74` | SetSyscall | Validate and register/replace a guest handler in a bounded table |

The selector comes from signed low-32-bit `v1`, **not** the instruction immediate;
negative interrupt variants are not made positive. Each handled syscall retires
once and consumes one instruction-budget slot. Unsupported/invalid calls and
delay-slot calls preserve CPU, memory, kernel records, and counters.

Important **profile policies, not hardware-conformance claims**:

- Stack/heap allocations stay above the first 1 MiB and all loaded PT_LOAD
  memory, including BSS. Automatic stack allocation ends at 32 MiB; the initial
  SP is its upper bound minus a profile-chosen 16-byte frame. Positive, aligned
  explicit stacks retain their RAM alias. SetupThread does not directly alter
  live SP/GP or execute the recorded root function.
- SetupHeap size `-1` ends at the stack allocation's **base**, not live SP;
  positive sizes are checked byte lengths. Zero/other negative sizes are rejected.
- Launch data uses a 324-byte Sargs-style buffer: argc, 16 guest-pointer slots,
  256 payload bytes. Up to 15 UTF-8 arguments leave one null pointer slot; total
  payload including NULs is bounded to 256 bytes. Empty launches initialize all
  bytes. Exact historical BIOS frames/clobbers/protocols remain unverified.
- Main-thread ID is 1; semaphore IDs are deterministic `1..=256`, with no
  deletion/reuse. Creation snapshots the documented 24-byte structure, ignores
  input count/wait_threads, preserves option, and requires attr zero with valid
  initial/maximum counts. Capacity returns sign-extended `-1`. No other semaphore
  operations or blocking scheduler behavior are implemented.
- SetSyscall supports indices `0..=255` and aligned handlers in unreserved RAM;
  unchecked BIOS/interrupt-table patching is not reproduced. A subsequent call
  to a registered selector stops with its target address **before built-in
  dispatch**. Guest-handler execution/trampolines are not implemented, so patches
  can never be silently ignored in favor of the replaced HLE service.

The kernel module cites public API documentation for interface facts. The SDK
and some autotest startup files are AFL-licensed and were **not** ported as MIT/ISC.
Read-only runtime inspection is available through `Ps2::kernel()`.

### First actual graphics

The supported pipeline is:

```text
original ELF → EE LQ/SQ → GIF PATH3 FIFO → GS register writes → PSMCT32 VRAM
```

- Synchronous, unmasked PATH3 with PACKED A+D/NOP, PRE, NREG/NLOOP and EOP parsing.
- Flat points, independent triangles and sprites; two contexts; PRMODECONT,
  XYOFFSET, inclusive scissor, integer-center/top-left coverage, provoking color,
  XYZ3 suppression, framebuffer bit masks, FBA, alpha tests and DATE.
- A real, heap-backed 4 MiB GS local-memory store and documented PSMCT32 swizzle.
- FRAME requires PSMCT32/FBW 1..32. The no-depth subset requires TEST ZTE=1 /
  ZTST=ALWAYS and ZBUF PSMZ32 / ZMSK=1. Textures, blending, depth-buffer access,
  strips/fans, triangle Gouraud/AA and local-memory wrapping are unsupported.
- Exact-width FIFO writes at `0x10006000`, including KSEG aliases; limited 32-bit
  GIF reset/mode writes. Other MMIO and widths fail explicitly. GIF reset does
  not erase GS VRAM; successful ELF reload does.
- Rejected packets/draws preserve parser, registers, assembly and all VRAM bytes.
  A draw/view is capped at 1,048,576 candidate pixels; the instruction budget is
  not a total graphics-work or browser-responsiveness guarantee.

`Gs::read_psmct32_rect(VramView)` deswizzles an explicitly selected debugger
view. It is **not PCRTC scanout or a video frame**. Presentation alpha may be
forced opaque without altering stored GS alpha. No host-side scene is drawn in
place of guest execution.

The original 1,056-byte graphics ELF draws a 128×96 scene in 209 EE instructions
and 34 GIF quadwords. Acceptance tests check every pixel, independent swizzled
byte offsets, aliases, partial packets, failure/retry, chunking and reloads.
A synthetic 128 KiB ISO exercises the entire disc → ELF → EE → GIF → GS path.

## Run and validate

From the repository root:

```sh
cargo test -p extralife-ps2 --locked
cargo clippy -p extralife-ps2 --all-targets --locked -- -D warnings
cargo build -p extralife-ps2 --release --target wasm32-unknown-unknown --locked
cargo run -p extralife-ps2 --example ee_smoke
cargo run -p extralife-ps2 --example gs_smoke

# Optional exports of the ORIGINAL test scene; paths must not already exist.
cargo run -p extralife-ps2 --example gs_smoke -- target/gs-smoke.png target/gs-smoke.elf

# Requires wasm-pack 0.15.0 and Node >=22. Includes every-pixel WASM GS checks.
node scripts/test-ps2-wasm.mjs
```

The image dependency is dev-only, for the original-scene PNG exporter. It is
not linked into the core/WASM library. These tests need no game files, BIOS,
PS2SDK, or test-ROM submodules. Existing CI runs the Rust tests, WASM build and
opt-in Node/WASM smoke; it never reads a user ISO.

### Local commercial-disc diagnostic

```sh
# Bare-metal mode preserves the earlier SetupThread diagnostic.
cargo run -p extralife-ps2 --release --example run_iso -- "Baroque (Europe).iso" 1000000

# Explicit startup HLE; the boot path becomes argv[0].
cargo run -p extralife-ps2 --release --example run_iso -- --hle "Baroque (Europe).iso" 1000000
```

This optional diagnostic takes a user-supplied file path, reads the boot ELF
without extracting it to disk, and reports a bounded recent-PC trace on failure.
No ISO is bundled, uploaded, copied into tests, or added to the npm package.
Faults and exhausted budgets return nonzero; neither is called a successful boot.

The locally supplied European Baroque disc (`SLES_552.16`, PAL) reaches:

- **Bare-metal:** 250,399 retired instructions, PC `0x00248950`, SetupThread `0x3c`.
- **Startup HLE:** 250,479 retired instructions, PC `0x0022cf44`, invoking the
  registered syscall `0x83` handler at `0x0022cf00`. Six HLE calls completed:
  SetupThread, SetupHeap, two semaphore creations, and two hook registrations.
  The profile records stack `[0x01f80000, 0x02000000)`, initial SP `0x01fffff0`,
  heap `[0x00560f80, 0x01f80000)`, and argc 1. Guest-handler execution is the next
  explicit blocker; no patch is bypassed.

This is startup progress under the stated profile, **not gameplay or successful
system boot**. There is no game-specific instruction bypass or success stub.

## Debugger API

Rust exposes `Ps2`, `cpu`, `bus`, `disc`, `gif`, `gs` and `kernel`. The ELF
memory environment is flat RAM, not reset-vector boot: it uses `p_vaddr`, ignores
`p_paddr`, and starts GPRs including `sp/gp` at zero. Programs initialize what
they use. Bare loading installs no syscall services; explicit HLE loading enables
only the documented startup profile above, not a BIOS or general SDK runtime.

The standalone WASM export is `Ps2DebugCore`:

- `loadElf` (bare), `loadElfHle(bytes, argument)` (explicit HLE). A nonempty
  argument becomes argv[0]; empty selects an empty launch. Both validate before
  changing the machine. Rust supports multiple bounded launch arguments.
- `step`, `runInstructions` (up to 100,000 instructions per call).
- `readMemory`, `register` (16 little-endian bytes, no lossy JS Number).
- `readVram(basePointer, bufferWidth, width, height)` selects a PSMCT32 debugger
  view at origin zero, with explicitly opaque preview alpha. Base is in 8192-byte
  pages, pitch in 64-pixel units; dimensions and spans are checked.
- `loaded`, `hleEnabled`, `pc`, `inDelaySlot`, `instructionsRetired` and
  `handledSyscalls` (the counters are `bigint`) getters.
- Faults throw JS errors. Call `free()` when finished.

This is unstable debug tooling, not the public `Device` contract. Build a
standalone browser module without adding it to the public package using:

```sh
wasm-pack build crates/extralife-ps2 --target web --release --out-dir ../../target/ps2-web --no-pack -- --locked
```

Keep `THIRD_PARTY_NOTICES.md` with redistributions.

## Remaining gates toward playability

1. **Kernel/boot services:** guest syscall-handler execution and the kernel-patch
   path now observed after the limited startup HLE. Expand scheduler, semaphore,
   exception/return and boot semantics with evidence and tests—not a blanket
   "return success" handler. Verify the profile's currently unmeasured layouts
   without distributing proprietary BIOS, SDK implementations, or circumvention code.
2. **EE correctness:** COP0/exceptions, TLB, remaining FPU/MMI and timing;
   hardware-backed differential tests. ISC
   [ps2autotests](https://github.com/unknownbrackets/ps2autotests), candidate pin
   `97469ffbed8631277b94e28d01dabd702aa97ef3`, is not yet executable here and has
   **not passed**. Synthetic/rational regressions are not a conformance claim.
3. **Machine integration:** IOP, SIF, DMA, VIF, VU0/VU1, timers/interrupts, actual
   CDVD access, SPU2, controllers and memory cards; broader GS rendering and
   timed PCRTC output. ISO discovery and a VRAM preview do not replace these.
4. **Product integration:** `Device` frame stepping/save states, seekable browser
   File/Blob input (not whole multi-GiB ISO buffers), worker scheduling, input,
   lazy-loaded package assets/notices and real browser/game compatibility tests.
   Only then advertise a working PS2 device.

References: [PS2tek](https://psi-rockin.github.io/ps2tek/),
[EE instruction manual](https://docs.alexrp.com/mips/ee_insns.pdf),
[EE user manual](https://docs.alexrp.com/mips/ee.pdf),
[ELF gABI](https://gabi.xinuos.com/elf/02-eheader.html), and
[ECMA-119](https://ecma-international.org/publications-and-standards/standards/ecma-119/).
