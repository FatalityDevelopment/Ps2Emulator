//! Indexes a real main-RAM dump and writes what it found, to compare with
//! other indexers (Code Designer's Bridge). Ignored without a dump:
//!
//! ```sh
//! PS2_RAM_DUMP=ram.bin PS2_INDEX_OUT=out cargo test --release -p ps2-analysis \
//!     --test dump -- --ignored --nocapture
//! ```
//!
//! writes `out/refs.txt` (`target from kind`), `out/functions.txt`
//! (`start end`) and `out/tables.txt` (`start count kind`), hex, sorted.

use std::{fmt::Write as _, path::PathBuf, time::Instant};

use ps2_analysis::{CodeIndex, Cpu};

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
