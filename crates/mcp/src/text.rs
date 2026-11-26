//! Parsing what assistants type (numbers, spaces, register names) and
//! formatting what they read (hex dumps, register files).

use std::fmt::Write;

use ps2_debug_server::proto::{AddressSpace, EeRegisters, IopRegisters, U128};

/// MIPS register names, by number.
pub(crate) const GPR_NAMES: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp",
    "ra",
];

/// A number written as decimal or `0x` hex, `_` separators allowed.
pub(crate) fn number(text: &str) -> Result<u64, String> {
    let clean = text.trim().replace('_', "");
    let parsed = match clean.strip_prefix("0x").or_else(|| clean.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => clean.parse(),
    };
    parsed.map_err(|_| format!("`{text}` is not a number (decimal or 0x hex)"))
}

/// A 32-bit address written as [`number`].
pub(crate) fn address(text: &str) -> Result<u32, String> {
    let value = number(text)?;
    u32::try_from(value).map_err(|_| format!("`{text}` is not a 32-bit address"))
}

/// An address space by its tool name; `ee` (EE virtual addresses) when
/// not given.
pub(crate) fn space(name: Option<&str>) -> Result<AddressSpace, String> {
    Ok(match name.unwrap_or("ee").to_ascii_lowercase().as_str() {
        "ee" | "ee_virtual" => AddressSpace::EeVirtual,
        "ee_ram" | "ram" => AddressSpace::EeRam,
        "scratchpad" | "spr" => AddressSpace::Scratchpad,
        "bios" | "rom" => AddressSpace::Bios,
        "iop_ram" | "iop" => AddressSpace::IopRam,
        "vu0_code" => AddressSpace::Vu0Code,
        "vu0_data" => AddressSpace::Vu0Data,
        "vu1_code" => AddressSpace::Vu1Code,
        "vu1_data" => AddressSpace::Vu1Data,
        "gs" | "gs_local" => AddressSpace::GsLocal,
        other => return Err(format!("unknown address space `{other}`; {SPACES}")),
    })
}

/// The spaces [`space`] accepts, for tool descriptions and errors.
pub(crate) const SPACES: &str = "spaces: ee (EE virtual, the default), ee_ram, scratchpad, \
    bios, iop_ram, vu0_code, vu0_data, vu1_code, vu1_data, gs";

/// A GPR number by name (`a0`, `$a0`, `r4`, `4`).
pub(crate) fn gpr(name: &str) -> Option<u32> {
    let name = name.trim().trim_start_matches('$').to_ascii_lowercase();
    if let Some(index) = GPR_NAMES.iter().position(|&n| n == name) {
        return Some(index as u32);
    }
    let digits = name.strip_prefix('r').unwrap_or(&name);
    digits.parse().ok().filter(|&n: &u32| n < 32).or_else(|| (name == "s8").then_some(30))
}

/// `data` (read at `base`) as lines of 16 bytes: address, hex, ASCII.
pub(crate) fn hex_dump(base: u64, data: &[u8]) -> String {
    let mut out = String::new();
    for (k, line) in data.chunks(16).enumerate() {
        let _ = write!(out, "{:08x}:", base + 16 * k as u64);
        for byte in line {
            let _ = write!(out, " {byte:02x}");
        }
        out.push_str(&"   ".repeat(16 - line.len()));
        out.push_str("  |");
        out.extend(
            line.iter().map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' }),
        );
        out.push_str("|\n");
    }
    out
}

/// A 128-bit value: the low 64 bits, and the high ones only when set.
fn wide(value: Option<&U128>) -> String {
    match value {
        Some(U128 { lo, hi: 0 }) => format!("{lo:016x}"),
        Some(U128 { lo, hi }) => format!("{hi:016x}_{lo:016x}"),
        None => "?".into(),
    }
}

/// The EE register file, compactly: GPRs (upper 64 bits only when set),
/// HI/LO, SA, key COP0 registers and the FPU.
pub(crate) fn ee_registers(r: &EeRegisters) -> String {
    let mut out =
        format!("pc {:08x}{}\n", r.pc, if r.in_delay_slot { " (delay slot)" } else { "" });
    for (k, chunk) in GPR_NAMES.chunks(4).enumerate() {
        let row: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(j, name)| format!("{name:>4} {}", wide(r.gpr.get(4 * k + j))))
            .collect();
        let _ = writeln!(out, "{}", row.join("  "));
    }
    let _ =
        writeln!(out, "  hi {}  lo {}  sa {:x}", wide(r.hi.as_ref()), wide(r.lo.as_ref()), r.sa);
    let cop0 = |i: usize| r.cop0.get(i).copied().unwrap_or(0);
    let _ = writeln!(
        out,
        "status {:08x}  cause {:08x}  epc {:08x}  badvaddr {:08x}",
        cop0(12),
        cop0(13),
        cop0(14),
        cop0(8)
    );
    for (k, chunk) in r.fpr.chunks(4).enumerate() {
        let row: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(j, &bits)| format!("f{:<2} {bits:08x} ({})", 4 * k + j, f32::from_bits(bits)))
            .collect();
        let _ = writeln!(out, "{}", row.join("  "));
    }
    let _ = writeln!(out, "fcr31 {:08x}  acc {:08x}  cycles {}", r.fcr31, r.fpu_acc, r.cycles);
    out
}

/// The IOP register file.
pub(crate) fn iop_registers(r: &IopRegisters) -> String {
    let mut out = format!("pc {:08x}\n", r.pc);
    for (k, chunk) in GPR_NAMES.chunks(4).enumerate() {
        let row: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(j, name)| {
                format!("{name:>4} {:08x}", r.gpr.get(4 * k + j).copied().unwrap_or(0))
            })
            .collect();
        let _ = writeln!(out, "{}", row.join("  "));
    }
    let cop0 = |i: usize| r.cop0.get(i).copied().unwrap_or(0);
    let _ = writeln!(
        out,
        "  hi {:08x}  lo {:08x}  status {:08x}  cause {:08x}  epc {:08x}  cycles {}",
        r.hi,
        r.lo,
        cop0(12),
        cop0(13),
        cop0(14),
        r.cycles
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_addresses() {
        assert_eq!(number("0x8001_0000"), Ok(0x8001_0000));
        assert_eq!(number("1234"), Ok(1234));
        assert!(number("0xzz").is_err());
        assert!(address("0x1_0000_0000").is_err());
    }

    #[test]
    fn register_names() {
        assert_eq!(gpr("a0"), Some(4));
        assert_eq!(gpr("$ra"), Some(31));
        assert_eq!(gpr("r29"), Some(29));
        assert_eq!(gpr("s8"), Some(30));
        assert_eq!(gpr("x9"), None);
        assert_eq!(gpr("32"), None);
    }

    #[test]
    fn spaces_by_name() {
        assert_eq!(space(None), Ok(AddressSpace::EeVirtual));
        assert_eq!(space(Some("IOP_RAM")), Ok(AddressSpace::IopRam));
        assert!(space(Some("vram")).is_err());
    }

    #[test]
    fn dumps_show_hex_and_ascii() {
        let dump = hex_dump(0x100, b"PS2\0hello, world!");
        assert_eq!(
            dump,
            "00000100: 50 53 32 00 68 65 6c 6c 6f 2c 20 77 6f 72 6c 64  |PS2.hello, world|\n\
             00000110: 21                                               |!|\n"
        );
    }
}
