//! A minimal static ELF carrying only the audited, position-independent
//! freestanding code in entry.S. No runtime assembler, system toolchain,
//! external binary artifact, guest-controlled text or ELF interpreter.
std::arch::global_asm!(include_str!("entry.S"), options(att_syntax, raw));
unsafe extern "C" {
    static __oms_native_gate_begin: u8;
    static __oms_native_gate_end: u8;
}

pub(super) fn gate() -> Vec<u8> {
    let start = &raw const __oms_native_gate_begin;
    let end = &raw const __oms_native_gate_end;
    let n = end
        .addr()
        .checked_sub(start.addr())
        .expect("linked entry order");
    assert!(
        (1..4096).contains(&n),
        "fixed gate is one small text segment"
    );
    // SAFETY: the two linker symbols bracket precisely this contiguous
    // immutable, relocation-free instruction range in our own static image.
    let code = unsafe { std::slice::from_raw_parts(start, n) };
    const HEADER: usize = 64 + 56;
    const BASE: u64 = 0x0040_0000;
    let mut elf = vec![0; HEADER];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[24..32].copy_from_slice(&(BASE + HEADER as u64).to_le_bytes());
    elf[32..40].copy_from_slice(&64u64.to_le_bytes());
    elf[52..54].copy_from_slice(&64u16.to_le_bytes());
    elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    elf[56..58].copy_from_slice(&1u16.to_le_bytes());
    elf[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf[68..72].copy_from_slice(&5u32.to_le_bytes()); // read + execute
    elf[80..88].copy_from_slice(&BASE.to_le_bytes());
    elf[88..96].copy_from_slice(&BASE.to_le_bytes());
    let len = ((HEADER + n) as u64).to_le_bytes();
    elf[96..104].copy_from_slice(&len);
    elf[104..112].copy_from_slice(&len);
    elf[112..120].copy_from_slice(&4096u64.to_le_bytes());
    elf.extend_from_slice(code);
    elf
}
