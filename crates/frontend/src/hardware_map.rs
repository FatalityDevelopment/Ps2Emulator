//! `ps2 hardware-map`: the PS2's device registers as JSON, for console
//! packs to carry to emulators whose Describe lists none.
//!
//! The file holds each address space's hardware blocks as Console Debug
//! Protocol regions, spelled as JSON clients receive Describe (proto field
//! names, enums by name), so a client can splice them in unchanged:
//!
//! ```json
//! { "format": 1, "system": "ps2", "source": "Ps2Emulator 0.1.0",
//!   "spaces": { "ee": [ { "id": "dmac", "io_registers": [ … ] } ], "iop": [ … ] } }
//! ```

use std::fmt::Write;

use ps2_analysis::hardware::{Access, Block, EE_BLOCKS, Field, IOP_BLOCKS, Register};

/// The version of the file's layout.
const FORMAT: u32 = 1;

/// The whole map, as JSON text (one block per line, so diffs stay small).
pub(crate) fn json() -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"format\":{FORMAT},\"system\":\"ps2\",\"source\":\"Ps2Emulator {}\",\"spaces\":{{",
        env!("CARGO_PKG_VERSION")
    );
    for (i, (space, blocks)) in [("ee", EE_BLOCKS), ("iop", IOP_BLOCKS)].into_iter().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        let _ = write!(out, "{}:[", string(space));
        for (j, block) in blocks.iter().enumerate() {
            out.push_str(if j == 0 { "\n" } else { ",\n" });
            write_block(&mut out, block);
        }
        out.push_str("\n]");
    }
    out.push_str("\n}}\n");
    out
}

fn write_block(out: &mut String, b: &Block) {
    let _ = write!(
        out,
        "{{\"id\":{},\"name\":{},\"start\":{},\"length\":{},\"kind\":\"REGION_KIND_IO\",\
         \"description\":{},\"view\":\"physical\",\"children\":[],\"io_registers\":[",
        string(b.id),
        string(b.name),
        b.start,
        b.length,
        string(b.description)
    );
    for (i, r) in b.registers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_register(out, r);
    }
    out.push_str("]}");
}

fn write_register(out: &mut String, r: &Register) {
    let access = match r.access {
        Access::ReadWrite => "IO_ACCESS_READ_WRITE",
        Access::ReadOnly => "IO_ACCESS_READ_ONLY",
        Access::WriteOnly => "IO_ACCESS_WRITE_ONLY",
    };
    let _ = write!(
        out,
        "{{\"name\":{},\"address\":{},\"bits\":{},\"access\":\"{access}\",\"description\":{},\"fields\":[",
        string(r.name),
        r.address,
        r.bits,
        string(r.description)
    );
    for (i, f) in r.fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_field(out, f);
    }
    out.push_str("]}");
}

fn write_field(out: &mut String, f: &Field) {
    let _ = write!(
        out,
        "{{\"name\":{},\"lsb\":{},\"width\":{},\"description\":{},\"values\":{{",
        string(f.name),
        f.lsb,
        f.width,
        string(f.description)
    );
    for (i, (value, name)) in f.values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        // Map keys are decimal strings, as clients receive Describe's.
        let _ = write!(out, "\"{value}\":{}", string(name));
    }
    out.push_str("}}");
}

/// `text` as a JSON string.
fn string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_escaped() {
        assert_eq!(string("a\"b\\c\n"), "\"a\\\"b\\\\c\\u000a\"");
    }

    #[test]
    fn every_block_and_register_is_written() {
        let text = json();
        let count = |needle: &str| text.matches(needle).count();
        assert_eq!(count("\"kind\":\"REGION_KIND_IO\""), EE_BLOCKS.len() + IOP_BLOCKS.len());
        let registers: usize = EE_BLOCKS.iter().chain(IOP_BLOCKS).map(|b| b.registers.len()).sum();
        assert_eq!(count("\"access\":\"IO_ACCESS_"), registers);
        assert!(text.contains("\"name\":\"I_STAT\""));
    }
}
