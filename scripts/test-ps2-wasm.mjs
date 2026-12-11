#!/usr/bin/env node
// Opt-in experimental-core smoke test; no PS2 assets enter the npm package.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createRequire } from "node:module";
import { readFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const output = join(root, "target/ps2-wasm-smoke");
const build = spawnSync("wasm-pack", [
  "build", join(root, "crates/extralife-ps2"),
  "--target", "nodejs", "--release", "--out-dir", output,
  "--out-name", "extralife_ps2", "--no-pack", "--", "--locked",
], { cwd: root, stdio: "inherit", timeout: 120_000 });
if (build.error) throw build.error;
if (build.status !== 0) throw new Error(`PS2 WASM build failed (${build.signal ?? build.status})`);

const require = createRequire(import.meta.url);
const { Ps2DebugCore } = require(join(output, "extralife_ps2.js"));
const entry = 0x00100000;

// Generate only our original scene fixture, never a user game or BIOS.
const pngPath = join(output, "scene.png");
const elfPath = join(output, "scene.elf");
rmSync(pngPath, { force: true });
rmSync(elfPath, { force: true });
const sceneBuild = spawnSync("cargo", [
  "run", "--locked", "-p", "extralife-ps2", "--example", "gs_smoke", "--", pngPath, elfPath,
], { cwd: root, stdio: "inherit", timeout: 300_000 });
if (sceneBuild.error) throw sceneBuild.error;
if (sceneBuild.status !== 0) throw new Error(`PS2 scene generation failed (${sceneBuild.signal ?? sceneBuild.status})`);
const sceneImage = new Uint8Array(readFileSync(elfPath));

// Same original instruction stream as tests/support/mod.rs, independently
// assembled here to exercise typed arrays, wasm-bindgen errors, and u64 BigInt.
function elf(words) {
  const bytes = new Uint8Array(0x100 + words.length * 4);
  bytes.set([0x7f, 0x45, 0x4c, 0x46, 1, 1, 1]);
  const view = new DataView(bytes.buffer);
  const u16 = (offset, value) => view.setUint16(offset, value, true);
  const u32 = (offset, value) => view.setUint32(offset, value, true);
  u16(16, 2); u16(18, 8); u32(20, 1); u32(24, entry); u32(28, 52);
  u16(40, 52); u16(42, 32); u16(44, 1);
  u32(52, 1); u32(56, 0x100); u32(60, entry); u32(64, entry);
  u32(68, words.length * 4); u32(72, words.length * 4 + 16);
  u32(76, 5); u32(80, 4);
  words.forEach((word, index) => u32(0x100 + index * 4, word));
  return bytes;
}

const image = elf([
  0x24080005, 0x24090000, 0x01284821, 0x2508ffff, 0x1500fffd, 0x254a0001,
  0x3c0b7000, 0xad690000, 0x3c0c8000, 0x358c2000, 0xad8a0000, 0x0000000d,
]);
const core = new Ps2DebugCore();
try {
  assert.equal(core.loaded, false);
  assert.equal(core.hleEnabled, false);
  assert.equal(core.handledSyscalls, 0n);
  assert.throws(() => core.step(), /load an ELF/);
  core.loadElf(image);
  assert.equal(core.loaded, true);
  assert.equal(core.pc, entry);
  assert.equal(core.runInstructions(5), 5);
  assert.equal(core.inDelaySlot, true);
  assert.throws(() => core.loadElf(new Uint8Array([0])), /ELF header/);
  assert.equal(core.inDelaySlot, true); // A rejected reload preserves the branch.
  assert.equal(core.runInstructions(22), 22);
  assert.equal(core.instructionsRetired, 27n);
  assert.equal(core.pc, entry + 44);
  assert.deepEqual(core.readMemory(0x70000000, 4), new Uint8Array([15, 0, 0, 0]));
  assert.deepEqual(core.readMemory(0xa0002000, 4), new Uint8Array([5, 0, 0, 0]));
  const register = core.register(9);
  assert.equal(register.length, 16);
  assert.equal(new DataView(register.buffer, register.byteOffset, register.byteLength).getBigUint64(0, true), 15n);
  assert.deepEqual(core.register(0), new Uint8Array(16));
  assert.throws(() => core.step(), /0x0010002c.*breakpoint/);
  assert.equal(core.instructionsRetired, 27n);
  assert.throws(() => core.register(32), /register index/);
  assert.throws(() => core.readMemory(0x12000000, 4), /unmapped/);
  assert.throws(() => core.readMemory(0xffffffff, 0xffffffff), /unmapped/);
  assert.throws(() => core.runInstructions(100001), /budget/);
  core.loadElf(image);
  assert.equal(core.instructionsRetired, 0n);
  assert.deepEqual(core.readMemory(0x70000000, 4), new Uint8Array(4));
  assert.deepEqual(core.readMemory(0x2000, 4), new Uint8Array(4));
  assert.deepEqual(core.readMemory(entry + 48, 16), new Uint8Array(16));
  core.loadElf(elf([0x08000000 | (entry >>> 2), 0]));
  assert.equal(core.runInstructions(1000), 1000); // A guest loop cannot run forever.
  assert.equal(core.instructionsRetired, 1000n);
  const quadImage = elf([
    0x3c080010, 0x3508002f, // t0 = entry + 0x2f, deliberately unaligned
    0x79090000, 0x7c09200f, // LQ t1, 0(t0); SQ t1, 0x200f(zero)
    0x0000000d, 0, 0, 0,
    0x89abcdef, 0x01234567, 0x76543210, 0xfedcba98,
  ]);
  core.loadElf(quadImage);
  assert.equal(core.runInstructions(4), 4);
  const quad = quadImage.subarray(0x120, 0x130);
  assert.deepEqual(core.register(9), quad);
  assert.deepEqual(core.readMemory(0x2000, 16), quad);
  // Original guest instructions render sprites, triangle and points into real
  // GS VRAM, then the WASM debugger deswizzles an explicit (not scanout) view.
  core.loadElf(sceneImage);
  assert.equal(core.runInstructions(209), 209);
  const rgba = core.readVram(3, 2, 128, 96);
  assert.equal(rgba.length, 128 * 96 * 4);
  const colors = { background: 0x80302018, sprite: 0x80a0b820, triangle: 0x803098f0 };
  const view = new DataView(rgba.buffer, rgba.byteOffset, rgba.byteLength);
  for (let y = 0; y < 96; y++) {
    for (let x = 0; x < 128; x++) {
      let color = colors.background;
      if (x >= 12 && x < 84 && y >= 12 && y < 68) color = colors.sprite;
      if (x >= 40 && y >= 24 && 8 * (x - 40) + 9 * (y - 24) < 576) color = colors.triangle;
      if (x === 63 && y === 31) color = 0x80f0f0f0;
      if (x === 64 && y === 32) color = 0x40d050e0;
      if (x === 96 && y === 80) color = 0x2040e0a0;
      // Preview alpha is explicitly opaque; GS stored alpha is not changed.
      assert.equal(view.getUint32((y * 128 + x) * 4, true), (color | 0xff000000) >>> 0,
        `WASM GS pixel (${x},${y})`);
    }
  }
  assert.throws(() => core.step(), /breakpoint/);
  assert.throws(() => core.readVram(512, 2, 128, 96), /FBP/);
  assert.throws(() => core.readVram(3, 0, 128, 96), /FBW/);
  assert.throws(() => core.readVram(65536, 2, 128, 96), /base pointer/);
  assert.throws(() => core.readVram(3, 256, 128, 96), /buffer width/);
  assert.throws(() => core.readVram(3, 2, 0xffffffff, 96), /view width/);
  core.loadElf(image);
  assert.deepEqual(core.readVram(3, 2, 128, 96), new Uint8Array(128 * 96 * 4).map(
    (_, index) => index % 4 === 3 ? 255 : 0,
  ));
  // Opt-in startup HLE: every service is reached through original EE code.
  const hleWords = [];
  const li = (rt, value) => hleWords.push(
    (0x3c000000 | (rt << 16) | (value >>> 16)) >>> 0,
    (0x34000000 | (rt << 21) | (rt << 16) | (value & 0xffff)) >>> 0,
  );
  const call = (selector) => { li(3, selector); hleWords.push(0x0000000c); };
  const argsAddress = 0x00200000;
  li(4, 0x00123450); // GP metadata, not a live GP overwrite.
  li(5, 0xffffffff); // Automatic stack.
  li(6, 0x80000);
  li(7, argsAddress);
  li(8, entry); // Recorded root pointer.
  call(0x3c);
  hleWords.push(0x0040e821); // addu sp, v0, zero
  li(4, 0x00600000);
  li(5, 0xffffffff);
  call(0x3d);
  call(0x3e);
  hleWords.push(0x00408021); // addu s0, v0, zero
  call(0x2f);
  hleWords.push(0x00408821); // addu s1, v0, zero
  call(0x64); // Coherent-memory FlushCache, no blanket syscall handling.
  call(0x7f);
  hleWords.push(0x0000000d);
  const hleImage = elf(hleWords);
  core.loadElf(hleImage);
  assert.equal(core.hleEnabled, false);
  core.runInstructions(12);
  assert.throws(() => core.step(), /syscall/); // Bare-metal semantics unchanged.
  core.loadElfHle(hleImage, "boot.elf");
  assert.equal(core.hleEnabled, true);
  assert.equal(core.handledSyscalls, 0n);
  assert.equal(core.runInstructions(hleWords.length - 1), hleWords.length - 1);
  assert.equal(core.handledSyscalls, 6n);
  assert.equal(core.instructionsRetired, BigInt(hleWords.length - 1));
  const register64 = (index) => {
    const bytes = core.register(index);
    return new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength).getBigUint64(0, true);
  };
  assert.equal(register64(29), 0x01fffff0n);
  assert.equal(register64(16), 0x01f80000n); // Heap ends at allocation base, not SP.
  assert.equal(register64(17), 1n);
  assert.equal(register64(2), 0x02000000n);
  assert.equal(register64(28), 0n);
  const sargs = core.readMemory(argsAddress, 324);
  const argsView = new DataView(sargs.buffer, sargs.byteOffset, sargs.byteLength);
  assert.equal(argsView.getUint32(0, true), 1);
  assert.equal(argsView.getUint32(4, true), argsAddress + 68);
  assert.equal(argsView.getUint32(8, true), 0);
  assert.equal(new TextDecoder().decode(sargs.subarray(68, 77)), "boot.elf\0");
  assert.throws(() => core.loadElfHle(hleImage, "x".repeat(256)), /256/);
  assert.throws(() => core.loadElfHle(hleImage, "invalid\0argument"), /NUL/);
  assert.throws(() => core.loadElfHle(new Uint8Array(), "boot.elf"), /ELF/);
  assert.equal(core.hleEnabled, true);
  assert.equal(core.handledSyscalls, 6n);
  assert.equal(core.instructionsRetired, BigInt(hleWords.length - 1));
  assert.deepEqual(core.readMemory(argsAddress, 324), sargs);
  assert.throws(() => core.step(), /breakpoint/);
  // Two stack-backed CreateSema calls must allocate distinct tracked objects.
  hleWords.length = 0;
  li(4, 0x00123450);
  li(5, 0xffffffff);
  li(6, 0x80000);
  li(7, argsAddress);
  li(8, entry);
  call(0x3c);
  hleWords.push(0x0040e821, 0x27bdffe0); // sp = returned SP; reserve 32 bytes
  li(8, 1);
  hleWords.push(0xafa80004, 0xafa80008); // max_count=1, init_count=1
  hleWords.push(0xafa00010); // attr=0
  li(8, 0x12345678);
  hleWords.push(0xafa80014); // opaque option
  hleWords.push(0x03a02021); // a0=sp
  call(0x40);
  hleWords.push(0x00408021); // s0=first ID
  call(0x40);
  hleWords.push(0x00408821, 0x0000000d); // s1=second ID; BREAK
  const semaphoreImage = elf(hleWords);
  core.loadElfHle(semaphoreImage, "");
  assert.equal(core.runInstructions(hleWords.length - 1), hleWords.length - 1);
  assert.equal(core.handledSyscalls, 3n);
  assert.equal(register64(16), 1n);
  assert.equal(register64(17), 2n);
  assert.equal(register64(29), 0x01ffffd0n);
  assert.equal(new DataView(core.readMemory(0x01ffffd4, 4).buffer).getUint32(0, true), 1);
  assert.throws(() => core.step(), /breakpoint/);
  const hookImage = elf([
    0x2404007f, // a0=GetMemorySize slot
    0x3c050010, 0x34a50000, // a1=valid guest handler at entry
    0x24030074, 0x0000000c, // SetSyscall
    0x2403007f, 0x0000000c, // Invoke replaced GetMemorySize: MUST NOT use built-in
  ]);
  core.loadElfHle(hookImage, "");
  assert.equal(core.runInstructions(6), 6);
  assert.equal(core.handledSyscalls, 1n);
  assert.equal(register64(2), 0n);
  const hookedPc = core.pc;
  assert.throws(() => core.step(), /patched to guest handler.*execution is unsupported/);
  assert.throws(() => core.step(), /patched to guest handler/);
  assert.equal(core.pc, hookedPc);
  assert.equal(core.handledSyscalls, 1n);
  assert.equal(core.instructionsRetired, 6n);
  assert.equal(register64(2), 0n);
  assert.throws(() => core.loadElfHle(hookImage, "bad\0arg"), /NUL/);
  assert.throws(() => core.step(), /patched to guest handler/);
  core.loadElfHle(elf([0x2403007f, 0x0000000c]), "");
  assert.equal(core.runInstructions(2), 2);
  assert.equal(register64(2), 0x02000000n); // Fresh launch cleared the hook.
  const unsupported = elf([0x24030041, 0x0000000c]); // Unsupported DeleteSema.
  core.loadElfHle(unsupported, "");
  core.step();
  assert.throws(() => core.step(), /startup HLE.*unsupported/);
  assert.equal(core.handledSyscalls, 0n);
  assert.equal(core.instructionsRetired, 1n);
  assert.throws(() => core.step(), /startup HLE.*unsupported/);
  const negative = elf([0x2403ff81, 0x0000000c]); // -0x7f is not +0x7f.
  core.loadElfHle(negative, "");
  core.step();
  assert.throws(() => core.step(), /unsupported EE HLE syscall -127/);
  assert.equal(core.handledSyscalls, 0n);
  core.loadElf(elf([0x40086000])); // Unimplemented MFC0 must throw, not act as NOP.
  assert.equal(core.hleEnabled, false);
  assert.equal(core.handledSyscalls, 0n);
  assert.throws(() => core.step(), /unsupported/);
} finally {
  core.free();
}
console.log("PS2 WASM smoke passed: EE, GIF/GS pixels, explicit startup HLE/argv/heap, errors, reloads, and bounded stepping.");
