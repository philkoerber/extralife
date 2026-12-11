# PS2 core references and notices

## RustEE (MIT)

The experimental EE interpreter, checked memory bus, and initial GIF/GS path
were implemented with reference to [RustEE](https://github.com/cakehonolulu/RustEE), pinned to
commit `4e97a47af00fcd7c5589e21498407065c6f76773` (verified 2026-10-25):

- `librustee/src/ee/interpreter.rs`
- `librustee/src/ee/mod.rs`
- `librustee/src/bus/ranged.rs`
- `librustee/src/gif/mod.rs`
- `librustee/src/gs/mod.rs`
- `librustee/src/gs/software_renderer.rs`

This is not a vendored RustEE dependency or a complete RustEE port. ExtraLife's
implementation uses checked heap-backed memory, explicit execution faults, and
an independently implemented validating ELF parser. No upstream fast-memory,
JIT, BIOS, frontend, or upstream third-party dependencies are incorporated. GS
rasterization/swizzle and COP1 add/subtract algorithms are independently derived
from documentation, not copied from an upstream renderer or host-float shim.
RustEE is an early-stage reference, not an instruction-accuracy oracle.

The upstream notice is retained here for these reference-derived portions.
Redistributions of those portions must retain it, including in any future npm
package that ships this core. The currently published package does not ship PS2.

Source license:
<https://github.com/cakehonolulu/RustEE/blob/4e97a47af00fcd7c5589e21498407065c6f76773/LICENSE>

```text
MIT License

Copyright (c) 2025 Joel Bueno

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Original kernel HLE and API documentation

`src/kernel.rs` is an original, explicitly bounded startup HLE profile. Public
PS2SDK documentation is consulted for syscall numbers/signatures and guest data
layouts, not as an implementation to translate:

- <https://ps2dev.github.io/ps2sdk/syscallnr_8h.html>
- <https://ps2dev.github.io/ps2sdk/kernel_8h.html>
- <https://ps2dev.github.io/ps2sdk/startup_8h.html>
- Maintainer explanations linked in the kernel module document argument delivery
  and default heap sizing; unmeasured stack-frame and handle details are labeled
  profile policies, not hardware facts.

PS2SDK and the autotests' `common/crt0-ee.s` carry AFL notices. Neither SDK code
nor that startup implementation has been copied, translated, or relabeled as
MIT/ISC. PS2tek is documentation for service intent, not source code ported here.
The syscall-hook path deliberately stops before unsupported guest-handler
execution instead of ignoring a registered replacement.

## Hardware and format documentation

- [PS2tek](https://psi-rockin.github.io/ps2tek/): EE architecture, instruction
  encoding, and memory map; used as hardware documentation, not copied code.
- [EE instruction manual](https://docs.alexrp.com/mips/ee_insns.pdf) and
  [EE user manual](https://docs.alexrp.com/mips/ee.pdf): scalar/MMI/COP1 semantics
  and floating-point control/format. Documentation only, not redistributed.
- GS User's Manual v6.0 (April 2002), including coordinate coverage, register
  semantics and PSMCT32 layout facts. Documentation only; neither the manual nor
  its prose/figures are vendored. The source modules identify the consulted mirror.
- [ECMA-119](https://ecma-international.org/publications-and-standards/standards/ecma-119/):
  independently implemented ISO9660 primary descriptors and directory records.
- [ELF gABI](https://gabi.xinuos.com/elf/02-eheader.html) and
  [program loading](https://gabi.xinuos.com/elf/07-pheader.html): ELF parser format.

The checked-in program/ISO fixtures are original hand-encoded instruction
streams and synthetic disc images, covered by ExtraLife's MIT license. Local
commercial ISO testing uses the user's ignored input without extracting or
bundling game bytes. No commercial ROMs, BIOS images, or PS2 SDK binaries are included. No PCSX2/GPL code was translated into this core.
