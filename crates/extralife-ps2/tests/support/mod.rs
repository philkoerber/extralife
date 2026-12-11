//! Original, MIT-licensed hand-encoded EE program. No SDK, BIOS, or ROM download.

pub const ENTRY: u32 = 0x0010_0000;
pub const BREAK_PC: u32 = ENTRY + 44;
pub const RETIRED: u32 = 27;

pub fn smoke_elf() -> Vec<u8> {
    elf(&[
        0x2408_0005, // addiu t0, zero, 5
        0x2409_0000, // addiu t1, zero, 0
        0x0128_4821, // loop: addu t1, t1, t0
        0x2508_ffff, // addiu t0, t0, -1
        0x1500_fffd, // bne t0, zero, loop
        0x254a_0001, // delay slot: addiu t2, t2, 1 (also runs on final untaken branch)
        0x3c0b_7000, // lui t3, 0x7000
        0xad69_0000, // sw t1, 0(t3) -> scratchpad = 15
        0x3c0c_8000, // lui t4, 0x8000
        0x358c_2000, // ori t4, t4, 0x2000
        0xad8a_0000, // sw t2, 0(t4) -> KSEG0 RAM alias at 0x2000 = 5
        0x0000_000d, // break (debugger stop, not a console shutdown)
    ])
}

pub fn elf(words: &[u32]) -> Vec<u8> {
    let file_size = words.len() * 4;
    let mut bytes = vec![0; 0x100 + file_size];
    bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&8u16.to_le_bytes()); // EM_MIPS
    put_u32(&mut bytes, 20, 1);
    put_u32(&mut bytes, 24, ENTRY);
    put_u32(&mut bytes, 28, 52);
    bytes[40..42].copy_from_slice(&52u16.to_le_bytes());
    bytes[42..44].copy_from_slice(&32u16.to_le_bytes());
    bytes[44..46].copy_from_slice(&1u16.to_le_bytes());
    put_u32(&mut bytes, 52, 1); // PT_LOAD
    put_u32(&mut bytes, 56, 0x100);
    put_u32(&mut bytes, 60, ENTRY);
    put_u32(&mut bytes, 64, ENTRY);
    put_u32(&mut bytes, 68, file_size as u32);
    put_u32(&mut bytes, 72, file_size as u32 + 16); // BSS
    put_u32(&mut bytes, 76, 5); // PF_R | PF_X
    put_u32(&mut bytes, 80, 4);
    for (index, word) in words.iter().enumerate() {
        put_u32(&mut bytes, 0x100 + index * 4, *word);
    }
    bytes
}

pub fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
