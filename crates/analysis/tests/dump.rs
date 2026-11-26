//! Indexes a real main-RAM dump and writes what it found, to compare with
//! Code Designer's Bridge. Ignored without a dump:
//!
//! ```sh
//! PS2_RAM_DUMP=ram.bin PS2_INDEX_OUT=out cargo test --release -p ps2-analysis \
//!     --test dump -- --ignored --nocapture
//! ```
//!
//! writes `out/refs.txt` (`target from kind`), `out/functions.txt`
//! (`start end`) and `out/tables.txt` (`start count kind`), hex, sorted;
//! and `out/hints.txt` (`address<TAB>hint`), every function's hints from
//! a blank state (`hint_a_ram_dump`).

use std::{fmt::Write as _, path::PathBuf, time::Instant};

use ps2_analysis::hints::{self, Context, HintLevel, Memory};
use ps2_analysis::{CodeIndex, Cpu};
use ps2_ee::Ee;

#[test]
#[ignore = "needs PS2_RAM_DUMP"]
fn index_a_ram_dump() {
    let Some(dump) = std::env::var_os("PS2_RAM_DUMP") else {
        eprintln!("set PS2_RAM_DUMP to a 32 MiB main RAM dump");
        return;
    };
    let image = std::fs::read(dump).expect("the dump is readable");
    let started = Instant::now();
    let index = CodeIndex::build(0, image, Cpu::Ee);
    println!(
        "indexed in {:?}: {} references, {} functions, {} tables",
        started.elapsed(),
        index.refs().len(),
        index.functions().len(),
        index.tables().len()
    );
    let Some(out) = std::env::var_os("PS2_INDEX_OUT").map(PathBuf::from) else { return };
    std::fs::create_dir_all(&out).unwrap();
    let mut text = String::new();
    for r in index.refs() {
        writeln!(text, "{:08x} {:08x} {:?}", r.target, r.from, r.kind).unwrap();
    }
    std::fs::write(out.join("refs.txt"), &text).unwrap();
    text.clear();
    for f in index.functions() {
        writeln!(text, "{:08x} {:08x}", f.start, f.end).unwrap();
    }
    std::fs::write(out.join("functions.txt"), &text).unwrap();
    text.clear();
    for t in index.tables() {
        writeln!(text, "{:08x} {} {:?}", t.start, t.count, t.kind).unwrap();
    }
    std::fs::write(out.join("tables.txt"), &text).unwrap();
}

/// A main RAM image, through every window the EE reaches it by.
struct Image<'a>(&'a [u8]);

impl Image<'_> {
    /// The rows from `from` up to (not including) `to`.
    fn rows(&self, from: u32, to: u32) -> Vec<(u32, u32)> {
        (from..to)
            .step_by(4)
            .map(|a| (a, u32::from_le_bytes(self.0[a as usize..][..4].try_into().unwrap())))
            .collect()
    }
}

impl Memory for Image<'_> {
    fn read(&mut self, address: u32, buf: &mut [u8]) -> bool {
        if address & 0xf000_0000 == 0x7000_0000 {
            return false;
        }
        let at = (address & 0x1fff_ffff) as usize;
        match self.0.get(at..at + buf.len()) {
            Some(bytes) => {
                buf.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

/// Every function's hints, from a blank state as Code Designer's Bridge
/// hints a page without a paused CPU. `PS2_SHOW=addr,addr,...` also
/// prints the code around each address with its hints.
#[test]
#[ignore = "needs PS2_RAM_DUMP"]
fn hint_a_ram_dump() {
    let (Some(dump), Some(out)) =
        (std::env::var_os("PS2_RAM_DUMP"), std::env::var_os("PS2_INDEX_OUT"))
    else {
        eprintln!("set PS2_RAM_DUMP to a 32 MiB main RAM dump and PS2_INDEX_OUT to a folder");
        return;
    };
    let image = std::fs::read(dump).expect("the dump is readable");
    let index = CodeIndex::build(0, image.clone(), Cpu::Ee);
    let cpu = Ee::new();
    let function_start = |a: u32| index.function_at(a).is_some_and(|f| f.start == a);
    let context = Context {
        level: HintLevel::Full,
        cpu: &cpu,
        pc: None,
        pc_function: &|_| false,
        function_start: &function_start,
        label: &|_| None,
    };
    let mut memory = Image(&image);
    let mut text = String::new();
    let (mut count, started) = (0, Instant::now());
    for f in index.functions() {
        let rows = memory.rows(f.start, f.end + 4);
        count += rows.len();
        for ((address, _), hint) in rows.iter().zip(hints::hints(&rows, &mut memory, &context)) {
            if !hint.is_empty() {
                writeln!(text, "{address:08x}	{hint}").unwrap();
            }
        }
    }
    println!("hinted {count} rows in {:?}", started.elapsed());
    for at in std::env::var("PS2_SHOW").unwrap_or_default().split(',').filter(|a| !a.is_empty()) {
        let at = u32::from_str_radix(at.trim_start_matches("0x"), 16).expect("hex addresses");
        // From the function's entry, so the state is what the dump saw.
        let entry = index.function_at(at).map_or(at, |f| f.start);
        let shown = entry.max(at.saturating_sub(48));
        let rows = memory.rows(entry, at + 16);
        println!("--- {at:08x}");
        for ((a, w), hint) in rows.iter().zip(hints::hints(&rows, &mut memory, &context)) {
            if *a >= shown {
                let text = ps2_ee::disassemble(ps2_ee::Instruction(*w), *a);
                println!("{a:08x} {w:08x} {text:28} {hint}");
            }
        }
    }
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("hints.txt"), text).unwrap();
}
