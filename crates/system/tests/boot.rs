//! End-to-end: reset vector, KSEG1 MMIO, console output and ELF loading.

use ps2_system::{BIOS_SIZE, Bios, ElfError, System};

const fn i(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | imm as u32
}

const LUI: u32 = 0x0f;
const ADDIU: u32 = 0x09;
const SB: u32 = 0x28;
const BEQ: u32 = 0x04;
const T0: u32 = 8;
const T1: u32 = 9;

/// Prints `text` through KPUTCHAR (`0xb000_f180`), then spins.
///
/// The store offset `0xf180` sign-extends to `-0xe80`, so the upper half
/// is `0xb001` (the usual MIPS `%hi`/`%lo` carry).
fn print_program(text: &[u8]) -> Vec<u32> {
    let mut code = vec![i(LUI, 0, T0, 0xb001)];
    for &byte in text {
        code.push(i(ADDIU, 0, T1, u16::from(byte)));
        code.push(i(SB, T0, T1, 0xf180));
    }
    code.push(i(BEQ, 0, 0, 0xffff)); // spin
    code.push(0);
    code
}

fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn boots_from_reset_vector_and_prints() {
    let mut image = vec![0u8; BIOS_SIZE];
    let code = words_to_bytes(&print_program(b"OK"));
    image[..code.len()].copy_from_slice(&code);

    let mut system = System::new(Bios::new(image).unwrap());
    system.run(100).unwrap();
    assert_eq!(system.bus.take_console_output(), b"OK");
    assert!(system.bus.unhandled().is_empty());
}

/// Builds a minimal ELF32 LE MIPS executable with one PT_LOAD segment.
fn build_elf(vaddr: u32, code: &[u8], bss: u32) -> Vec<u8> {
    const EHDR: usize = 52;
    const PHDR: usize = 32;
    let mut elf = vec![0u8; EHDR + PHDR];
    elf[..4].copy_from_slice(b"\x7fELF");
    (elf[4], elf[5], elf[6]) = (1, 1, 1);
    let put16 =
        |elf: &mut Vec<u8>, at: usize, v: u16| elf[at..at + 2].copy_from_slice(&v.to_le_bytes());
    let put32 =
        |elf: &mut Vec<u8>, at: usize, v: u32| elf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put16(&mut elf, 16, 2); // ET_EXEC
    put16(&mut elf, 18, 8); // EM_MIPS
    put32(&mut elf, 24, vaddr); // entry
    put32(&mut elf, 28, EHDR as u32); // phoff
    put16(&mut elf, 42, PHDR as u16);
    put16(&mut elf, 44, 1);
    put32(&mut elf, EHDR, 1); // PT_LOAD
    put32(&mut elf, EHDR + 4, (EHDR + PHDR) as u32);
    put32(&mut elf, EHDR + 8, vaddr);
    put32(&mut elf, EHDR + 16, code.len() as u32);
    put32(&mut elf, EHDR + 20, code.len() as u32 + bss);
    elf.extend_from_slice(code);
    elf
}

#[test]
fn loads_and_runs_an_elf() {
    let blank = Bios::new(vec![0; BIOS_SIZE]).unwrap();
    let mut system = System::new(blank);
    let vaddr = 0x0010_0000;
    system.bus.ram.as_mut_slice()[0x10_0040] = 0xaa; // must be cleared as BSS
    let code = words_to_bytes(&print_program(b"elf"));
    let elf = build_elf(vaddr, &code, 0x100);

    assert_eq!(system.load_elf(&elf).unwrap(), vaddr);
    assert_eq!(system.bus.ram.as_slice()[0x10_0040], 0);
    system.run(100).unwrap();
    assert_eq!(system.bus.take_console_output(), b"elf");
}

#[test]
fn rejects_invalid_elves() {
    let mut system = System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap());
    assert_eq!(system.load_elf(b"nope").unwrap_err(), ElfError::NotElf);
    let mut elf = build_elf(0x0010_0000, &[0; 4], 0);
    elf[4] = 2;
    assert!(matches!(system.load_elf(&elf), Err(ElfError::Unsupported(_))));
    let huge = build_elf(0x01ff_fff0, &[0; 4], 0x100);
    assert!(matches!(system.load_elf(&huge), Err(ElfError::SegmentOutOfRange { .. })));
}
