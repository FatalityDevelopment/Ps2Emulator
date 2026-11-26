//! Patches: raw PS2 cheat codes applied by the emulator itself, once per
//! field, instead of by a code engine injected into the game.
//!
//! [`translate`] turns cheat text (names, blank lines and `AAAAAAAA
//! VVVVVVVV` code lines) into rows and [`Patches::apply`] runs them, both
//! as Code Designer's cheat engine does (its `RawCodeTranslator` and the
//! MIPS engine it injects): constant writes (types 0, 1, 2), increments
//! and decrements (3), serial writes (4), the timer (B), and compares that
//! guard the rows after them (C, D, E). Hook and master codes (9, F) need
//! no hook here and are ignored.

/// Code addresses are 25 bits: main RAM.
const ADDRESS_MASK: u32 = 0x01ff_ffff;
/// Rows a guard may skip, at most (as the engine's 16-bit field).
const MAX_SKIP: usize = 0xffff;

/// One row of the engine's table. Sizes are in bytes (1, 2 or 4),
/// addresses physical main RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// Writes a value.
    Write {
        /// Bytes written.
        size: u8,
        /// Where.
        address: u32,
        /// What (its low `size` bytes).
        value: u32,
    },
    /// Adds to what memory holds.
    Add {
        /// Bytes added to.
        size: u8,
        /// Where.
        address: u32,
        /// What to add (two's complement to subtract).
        delta: u32,
    },
    /// Writes words a stride apart, the value growing each time.
    Serial {
        /// The first word.
        address: u32,
        /// Words written.
        count: u32,
        /// Words between them.
        stride: u32,
        /// The first value.
        value: u32,
        /// Added to the value after each write.
        increment: u32,
    },
    /// Compares memory (unsigned) with a value; when false skips rows.
    Compare {
        /// Bytes compared.
        size: u8,
        /// Where.
        address: u32,
        /// How.
        compare: Comparison,
        /// With what.
        value: u32,
        /// Rows skipped when false.
        skip: usize,
    },
    /// Runs the rows after it only every `interval` fields.
    Timer {
        /// Fields between runs (0: never).
        interval: u32,
        /// Rows it covers.
        skip: usize,
    },
}

/// How a compare row compares memory with its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    /// Memory equals the value.
    Equal,
    /// Memory differs from it.
    NotEqual,
    /// Memory below the value.
    Less,
    /// Memory above the value.
    Greater,
}

impl Comparison {
    fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Equal),
            1 => Some(Self::NotEqual),
            2 => Some(Self::Less),
            3 => Some(Self::Greater),
            _ => None,
        }
    }

    fn holds(self, memory: u32, value: u32) -> bool {
        match self {
            Self::Equal => memory == value,
            Self::NotEqual => memory != value,
            Self::Less => memory < value,
            Self::Greater => memory > value,
        }
    }
}

/// Cheat text as rows, with what could not be translated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Translation {
    /// The rows, cheat after cheat.
    pub rows: Vec<Row>,
    /// Lines that were not translated, and why.
    pub errors: Vec<String>,
    /// Lines ignored on purpose.
    pub warnings: Vec<String>,
}

/// A code line: its two words and its line number (from 1).
#[derive(Clone, Copy)]
struct Line {
    a: u32,
    b: u32,
    number: usize,
}

fn code_line(text: &str) -> Option<(u32, u32)> {
    let text = text.split("//").next()?.trim();
    let (a, b) = text.split_once(char::is_whitespace)?;
    let word = |w: &str| (w.len() == 8).then(|| u32::from_str_radix(w, 16).ok()).flatten();
    Some((word(a)?, word(b.trim())?))
}

/// One code's rows; a guard covers the rows of some code lines after it.
struct Code {
    first: usize,
    lines: usize,
    rows: Vec<Row>,
    /// Lines guarded after this one (`None`: the rest of the cheat).
    guards: Option<Option<usize>>,
}

/// `text` as engine rows: each run of code lines is a cheat, separated by
/// names or blank lines.
pub fn translate(text: &str) -> Translation {
    let mut result = Translation::default();
    let mut cheat = Vec::new();
    for (k, raw) in text.lines().enumerate() {
        match code_line(raw) {
            Some((a, b)) => cheat.push(Line { a, b, number: k + 1 }),
            None if !cheat.is_empty() => translate_cheat(&std::mem::take(&mut cheat), &mut result),
            None => {}
        }
    }
    if !cheat.is_empty() {
        translate_cheat(&cheat, &mut result);
    }
    result
}

fn translate_cheat(lines: &[Line], result: &mut Translation) {
    let mut codes: Vec<Code> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let mut code = Code { first: i, lines: 1, rows: Vec::new(), guards: None };
        let address = line.a & ADDRESS_MASK;
        let mut fail =
            |message: String| result.errors.push(format!("line {}: {message}", line.number));
        match line.a >> 28 {
            0x0 => code.rows.push(Row::Write { size: 1, address, value: line.b & 0xff }),
            0x1 => code.rows.push(Row::Write { size: 2, address, value: line.b & 0xffff }),
            0x2 => code.rows.push(Row::Write { size: 4, address, value: line.b }),
            0x3 => {
                // 30S0VVVV 0AAAAAAA (S: 0/1 +/- 8-bit, 2/3 16-bit, 4/5 32-bit
                // with the value on the next line).
                let sub = (line.a >> 20) & 0xf;
                let target = line.b & ADDRESS_MASK;
                let (size, delta) = match sub {
                    0 | 1 => (1, line.a & 0xff),
                    2 | 3 => (2, line.a & 0xffff),
                    4 | 5 => match lines.get(i + 1) {
                        Some(next) => {
                            code.lines = 2;
                            (4, next.a)
                        }
                        None => {
                            fail("a 32-bit increment needs a value line after it".into());
                            i += 1;
                            continue;
                        }
                    },
                    _ => {
                        fail(format!("unknown type-3 increment form {:08X}", line.a));
                        i += 1;
                        continue;
                    }
                };
                let delta = if sub & 1 == 1 { delta.wrapping_neg() } else { delta };
                code.rows.push(Row::Add { size, address: target, delta });
            }
            0x4 => {
                // 4AAAAAAA NNNNSSSS / VVVVVVVV IIIIIIII
                let Some(next) = lines.get(i + 1) else {
                    fail("a serial write needs a second line".into());
                    i += 1;
                    continue;
                };
                code.lines = 2;
                code.rows.push(Row::Serial {
                    address,
                    count: line.b >> 16,
                    stride: line.b & 0xffff,
                    value: next.a,
                    increment: next.b,
                });
            }
            0xb => {
                // Bnnnnnnn IIIIIIII: the next n lines every I fields.
                code.guards = Some(Some((line.a & 0x0fff_ffff) as usize));
                code.rows.push(Row::Timer { interval: line.b, skip: 0 });
            }
            0xc => {
                // CAAAAAAA VVVVVVVV: 32-bit equal, false skips the rest.
                code.guards = Some(None);
                code.rows.push(Row::Compare {
                    size: 4,
                    address,
                    compare: Comparison::Equal,
                    value: line.b,
                    skip: 0,
                });
            }
            0xd => {
                // DAAAAAAA 00T0VVVV: 16-bit compare guarding the next line.
                let Some(compare) = Comparison::from_code((line.b >> 20) & 0xf) else {
                    fail(format!(
                        "compare type {} (bitwise) is not supported",
                        (line.b >> 20) & 0xf
                    ));
                    i += 1;
                    continue;
                };
                code.guards = Some(Some(1));
                code.rows.push(Row::Compare {
                    size: 2,
                    address,
                    compare,
                    value: line.b & 0xffff,
                    skip: 0,
                });
            }
            0xe => {
                // E0NNVVVV TAAAAAAA (16-bit) / E1NN00VV TAAAAAAA (8-bit),
                // guarding the next NN lines.
                let size = if (line.a >> 24) & 0xf == 1 { 1 } else { 2 };
                let Some(compare) = Comparison::from_code(line.b >> 28) else {
                    fail(format!("compare type {} (bitwise) is not supported", line.b >> 28));
                    i += 1;
                    continue;
                };
                let value = if size == 1 { line.a & 0xff } else { line.a & 0xffff };
                code.guards = Some(Some(((line.a >> 16) & 0xff) as usize));
                code.rows.push(Row::Compare {
                    size,
                    address: line.b & ADDRESS_MASK,
                    compare,
                    value,
                    skip: 0,
                });
            }
            0x9 | 0xf => result.warnings.push(format!(
                "line {}: hook/master code {:08X} ignored: the emulator needs no hook",
                line.number, line.a
            )),
            kind => fail(format!("code type {kind:X} ({:08X}) is not supported", line.a)),
        }
        i += code.lines;
        codes.push(code);
    }
    // A guard skips the rows of the code lines it covers.
    for c in 0..codes.len() {
        let Some(guarded) = codes[c].guards else { continue };
        let last = guarded.map_or(usize::MAX, |n| codes[c].first + codes[c].lines - 1 + n);
        let skip: usize =
            codes[c + 1..].iter().take_while(|n| n.first <= last).map(|n| n.rows.len()).sum();
        if skip > MAX_SKIP {
            let number = lines[codes[c].first].number;
            result
                .errors
                .push(format!("line {number}: guards {skip} rows; the limit is {MAX_SKIP}"));
            continue;
        }
        match &mut codes[c].rows[0] {
            Row::Compare { skip: s, .. } | Row::Timer { skip: s, .. } => *s = skip,
            _ => {}
        }
    }
    result.rows.extend(codes.into_iter().flat_map(|c| c.rows));
}

/// Main RAM as patches see it: physical addresses.
pub trait PatchMemory {
    /// `size` bytes (1, 2 or 4) at `address`, little-endian.
    fn read(&mut self, address: u32, size: u8) -> u32;
    /// Writes `value`'s low `size` bytes.
    fn write(&mut self, address: u32, size: u8, value: u32);
}

/// Runs `rows` once, on the `frame`th run (for timers).
pub fn apply(rows: &[Row], frame: u32, memory: &mut dyn PatchMemory) {
    let mut i = 0;
    while i < rows.len() {
        let mut skip = 0;
        match rows[i] {
            Row::Write { size, address, value } => memory.write(address, size, value),
            Row::Add { size, address, delta } => {
                let now = memory.read(address, size);
                memory.write(address, size, now.wrapping_add(delta));
            }
            Row::Serial { address, count, stride, value, increment } => {
                let (mut at, mut value) = (address, value);
                for _ in 0..count {
                    memory.write(at, 4, value);
                    at = at.wrapping_add(stride * 4);
                    value = value.wrapping_add(increment);
                }
            }
            Row::Compare { size, address, compare, value, skip: s } => {
                let mask = if size >= 4 { u32::MAX } else { (1 << (8 * size)) - 1 };
                if !compare.holds(memory.read(address, size), value & mask) {
                    skip = s;
                }
            }
            Row::Timer { interval, skip: s } => {
                if interval == 0 || frame % interval != 0 {
                    skip = s;
                }
            }
        }
        i += 1 + skip;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 64 KiB of RAM.
    struct Ram(Vec<u8>);

    impl PatchMemory for Ram {
        fn read(&mut self, address: u32, size: u8) -> u32 {
            let at = address as usize;
            (0..size as usize).fold(0, |v, k| v | u32::from(self.0[at + k]) << (8 * k))
        }

        fn write(&mut self, address: u32, size: u8, value: u32) {
            for k in 0..size as usize {
                self.0[address as usize + k] = (value >> (8 * k)) as u8;
            }
        }
    }

    fn run(text: &str, ram: &mut Ram, frame: u32) -> Translation {
        let t = translate(text);
        apply(&t.rows, frame, ram);
        t
    }

    #[test]
    fn writes_and_increments() {
        let mut ram = Ram(vec![0; 0x1_0000]);
        let t = run(
            "Infinite health\n2000100 0 junk\n20001000 000003E7\n10001004 00001234\n\n\
             Ammo\n00001006 000000FF\n30200002 00001008",
            &mut ram,
            0,
        );
        assert!(t.errors.is_empty(), "{t:?}");
        assert_eq!(
            (ram.read(0x1000, 4), ram.read(0x1004, 2), ram.read(0x1006, 1)),
            (999, 0x1234, 0xff)
        );
        assert_eq!(ram.read(0x1008, 2), 2);
        run("30300002 00001008", &mut ram, 0);
        assert_eq!(ram.read(0x1008, 2), 0, "a decrement");
    }

    #[test]
    fn compares_guard_the_lines_after_them() {
        let mut ram = Ram(vec![0; 0x1_0000]);
        ram.write(0x2000, 2, 5);
        // D: if [2000] == 5, write the next line; E: if [2000] > 9 (false), skip two lines.
        let text = "D0002000 00000005\n20003000 00000001\nE0020009 30002000\n20003004 00000002\n\
                    20003008 00000003\n2000300C 00000004";
        let t = run(text, &mut ram, 0);
        assert!(t.errors.is_empty(), "{t:?}");
        let words: Vec<u32> = (0..4).map(|k| ram.read(0x3000 + 4 * k, 4)).collect();
        assert_eq!(words, [1, 0, 0, 4]);
        // C: when false, the rest of the cheat is skipped.
        run("C0002000 00000006\n20004000 00000001\n20004004 00000001", &mut ram, 0);
        assert_eq!(ram.read(0x4000, 4) | ram.read(0x4004, 4), 0);
    }

    #[test]
    fn serial_writes_and_timers() {
        let mut ram = Ram(vec![0; 0x1_0000]);
        run("40005000 00030002\n00000010 00000001", &mut ram, 0);
        assert_eq!(
            (0..3).map(|k| ram.read(0x5000 + 8 * k, 4)).collect::<Vec<_>>(),
            [0x10, 0x11, 0x12]
        );
        let timer = "B0000001 00000003\n30000001 00006000";
        for frame in 0..6 {
            run(timer, &mut ram, frame);
        }
        assert_eq!(ram.read(0x6000, 1), 2, "every third field");
    }

    #[test]
    fn unsupported_and_ignored_codes_are_reported() {
        let t = translate("90000000 00000000\n70001000 00000001\nD0001000 00500001\n20000000 1");
        assert_eq!(t.warnings.len(), 1);
        assert_eq!(t.errors.len(), 2, "{t:?}");
    }
}
