//! The EE kernel's syscalls, found in place: the kernel's handler for each
//! syscall number (its syscall table) and the game's stubs that make them.
//!
//! The kernel's syscall exception dispatches through a table of 128
//! handlers: `sll v1, v1, 2; lui k0, hi; addu k0, k0, v1; lw k0, lo(k0)`,
//! so the table is found by searching the kernel for those instructions.
//! Games call syscalls through stubs, `addiu v1, zero, n; syscall; jr ra`;
//! SCE's library makes its interrupt-context calls with `-n` (`iSignalSema`,
//! 0x43, is `li v1, -0x43`), which the kernel dispatches to slot `n`.

use ps2_analysis::hints::syscall_name;
use ps2_system::{System, bus::RAM_SIZE};

use crate::{
    AddressSpace, space,
    symbols::{Symbol, SymbolKind},
};

/// Syscall numbers the table holds.
pub const EE_SYSCALLS: usize = 128;
/// Symbols' source for the kernel's handlers.
pub const KERNEL_SOURCE: &str = "os:kernel";
/// Symbols' source for the game's syscall stubs.
pub const STUBS_SOURCE: &str = "os:syscalls";
/// The kernel's part of EE RAM: user programs load above it.
const KERNEL_END: usize = 0x8_0000;
const SYSCALL: u32 = 0x0000_000c;
const JR_RA: u32 = 0x03e0_0008;
/// `sll v1, v1, 2` and `addu k0, k0, v1` around the table's `lui`.
const SLL_V1: u32 = 0x0003_1880;
const ADDU_K0_V1: u32 = 0x0343_d021;

fn words(ram: &[u8]) -> impl Iterator<Item = u32> + '_ {
    ram.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The syscall table's address (KSEG0), from the dispatcher's instructions.
pub fn table_address(ram: &[u8]) -> Option<u32> {
    let kernel: Vec<u32> = words(&ram[..KERNEL_END.min(ram.len())]).collect();
    kernel.windows(4).find_map(|w| {
        let lui = w[1] >> 16 == 0x3c1a; // lui k0, hi
        let lw = w[3] >> 16 == 0x8f5a; // lw k0, lo(k0)
        (w[0] == SLL_V1 && lui && w[2] == ADDU_K0_V1 && lw)
            .then(|| (w[1] << 16).wrapping_add(i32::from(w[3] as u16 as i16) as u32))
    })
}

/// Each syscall number's handler, from the table at `table`.
pub fn handlers(ram: &[u8], table: u32) -> Vec<u32> {
    let at = (table & 0x01ff_ffff) as usize;
    ram.get(at..at + 4 * EE_SYSCALLS).map_or_else(Vec::new, |t| words(t).collect())
}

/// The game's syscall stubs above the kernel: their addresses and numbers.
pub fn stubs(ram: &[u8]) -> Vec<(u32, i32)> {
    let user: Vec<u32> = words(&ram[KERNEL_END.min(ram.len())..]).collect();
    user.windows(3)
        .enumerate()
        .filter_map(|(k, w)| {
            let number = match w[0] >> 16 {
                0x2403 => i32::from(w[0] as u16 as i16), // addiu v1, zero, n
                0x3403 => i32::from(w[0] as u16),        // ori v1, zero, n
                _ => return None,
            };
            let known = number.unsigned_abs() < EE_SYSCALLS as u32;
            (w[1] == SYSCALL && w[2] == JR_RA && known)
                .then(|| ((KERNEL_END + 4 * k) as u32, number))
        })
        .collect()
}

/// A syscall's name (`-n` is slot `n`, as the kernel and PCSX2 take it).
pub fn name(number: i32) -> String {
    let n = number.unsigned_abs();
    syscall_name(n).map_or_else(|| format!("syscall_{n:#x}"), str::to_owned)
}

/// Symbols for the kernel's handlers (each named by the first syscall it
/// serves) and the game's syscall stubs, from EE RAM as it is now.
pub fn ee_os_symbols(system: &mut System) -> Vec<(u32, Symbol)> {
    let mut ram = vec![0; RAM_SIZE];
    if space::read(system, AddressSpace::EeRam, 0, &mut ram).is_err() {
        return Vec::new();
    }
    os_symbols(&ram)
}

fn os_symbols(ram: &[u8]) -> Vec<(u32, Symbol)> {
    let symbol = |name: String, size, source: &str| Symbol {
        name,
        size,
        kind: SymbolKind::Function,
        source: source.to_owned(),
    };
    let mut out: Vec<(u32, Symbol)> = Vec::new();
    if let Some(table) = table_address(ram) {
        for (number, handler) in handlers(ram, table).into_iter().enumerate() {
            let in_ram = (handler & 0x01ff_ffff) < RAM_SIZE as u32 && handler & 3 == 0;
            if handler != 0 && in_ram && !out.iter().any(|(a, _)| *a == handler) {
                out.push((handler, symbol(name(number as i32), 0, KERNEL_SOURCE)));
            }
        }
    }
    out.extend(stubs(ram).into_iter().map(|(at, n)| (at, symbol(name(n), 16, STUBS_SOURCE))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(ram: &mut [u8], at: usize, words: &[u32]) {
        for (k, w) in words.iter().enumerate() {
            ram[at + 4 * k..at + 4 * k + 4].copy_from_slice(&w.to_le_bytes());
        }
    }

    #[test]
    fn the_table_is_found_from_the_dispatcher_and_names_its_handlers() {
        let mut ram = vec![0; 0x10_0000];
        // As in the SCPH-70012 kernel at 0x800002e8: the table at 0x80014f40.
        put(&mut ram, 0x2e8, &[SLL_V1, 0x3c1a_8001, ADDU_K0_V1, 0x8f5a_4f40]);
        let mut table = vec![0x8000_1564; EE_SYSCALLS]; // RFU slots share one
        table[2] = 0x8000_bd58;
        table[0x40] = 0x8000_2000;
        put(&mut ram, 0x14f40, &table);
        assert_eq!(table_address(&ram), Some(0x8001_4f40));

        // A stub, an interrupt-context stub, and a syscall inside a function.
        put(&mut ram, 0x9_0000, &[0x2403_0040, SYSCALL, JR_RA, 0]);
        put(&mut ram, 0x9_0010, &[0x2403_ffbd, SYSCALL, JR_RA, 0]);
        put(&mut ram, 0x9_0020, &[0x2403_0040, SYSCALL, 0x0000_1021]);

        let named: Vec<_> =
            os_symbols(&ram).into_iter().map(|(a, s)| (a, s.name, s.source)).collect();
        let k = |a: u32, n: &str| (a, n.to_owned(), KERNEL_SOURCE.to_owned());
        let s = |a: u32, n: &str| (a, n.to_owned(), STUBS_SOURCE.to_owned());
        assert_eq!(
            named,
            [
                k(0x8000_1564, "RFU000_FullReset"),
                k(0x8000_bd58, "SetGsCrt"),
                k(0x8000_2000, "CreateSema"),
                s(0x9_0000, "CreateSema"),
                s(0x9_0010, "iSignalSema"),
            ]
        );
    }

    #[test]
    fn names_follow_pcsx2_and_negative_numbers_name_their_slot() {
        assert_eq!(name(2), "SetGsCrt");
        assert_eq!(name(-0x43), "iSignalSema");
        assert_eq!(name(0x90), "syscall_0x90");
    }
}
