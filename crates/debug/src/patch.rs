//! Patches: raw PS2 cheat codes applied by the emulator itself, once per
//! field, instead of by a code engine injected into the game.
//!
//! [`translate`] turns cheat text (names, blank lines and `AAAAAAAA
//! VVVVVVVV` code lines) into rows and [`Patches::apply`] runs them, both
//! as Code Designer's cheat engine does (its `RawCodeTranslator` and the
//! MIPS engine it injects): constant writes (types 0, 1, 2), increments
//! and decrements (3), serial writes (4), copies (5), writes through
//! pointers (6), bitwise operations (7), the timer (B), compares that guard
//! the rest of their cheat (C, D) or the lines after them (E), and writes to
//! IOP RAM (F0, F1, F2). Hook codes (9 and the other F codes) need no hook
//! here and are ignored.

/// Code addresses are 25 bits: main RAM.
const ADDRESS_MASK: u32 = 0x01ff_ffff;
/// IOP RAM's (F codes).
const IOP_MASK: u32 = 0x001f_ffff;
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
    /// Copies bytes, one after the other upwards.
    Copy {
        /// The first byte read.
        from: u32,
        /// The first byte written.
        to: u32,
        /// Bytes copied.
        count: u32,
    },
    /// Reads the pointer the `Follow` and `Through` rows after it use.
    Pointer {
        /// Where it is.
        address: u32,
    },
    /// Reads the next pointer, `offset` bytes from where the last one points.
    Follow {
        /// Added to the last pointer.
        offset: u32,
    },
    /// Writes a value `offset` bytes from where the pointer points (nothing
    /// while a pointer is null).
    Through {
        /// Bytes written.
        size: u8,
        /// Added to the pointer.
        offset: u32,
        /// What (its low `size` bytes).
        value: u32,
    },
    /// Combines what memory holds with a value.
    Bits {
        /// Bytes changed (1 or 2).
        size: u8,
        /// Where.
        address: u32,
        /// How.
        op: BitOp,
        /// With what.
        value: u32,
    },
    /// Writes a value to IOP RAM.
    WriteIop {
        /// Bytes written.
        size: u8,
        /// Where in IOP RAM.
        address: u32,
        /// What (its low `size` bytes).
        value: u32,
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

/// How a bitwise row combines memory with its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitOp {
    /// Sets the value's bits.
    Or,
    /// Keeps only the value's bits.
    And,
    /// Flips the value's bits.
    Xor,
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
    /// None of the value's bits are set in memory.
    NoBits,
    /// All of them are.
    AllBits,
    /// Not all of them are.
    NotAllBits,
    /// Any of them is.
    AnyBits,
}

impl Comparison {
    fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Equal),
            1 => Some(Self::NotEqual),
            2 => Some(Self::Less),
            3 => Some(Self::Greater),
            4 => Some(Self::NoBits),
            5 => Some(Self::AllBits),
            6 => Some(Self::NotAllBits),
            7 => Some(Self::AnyBits),
            _ => None,
        }
    }

    fn holds(self, memory: u32, value: u32) -> bool {
        match self {
            Self::Equal => memory == value,
            Self::NotEqual => memory != value,
            Self::Less => memory < value,
            Self::Greater => memory > value,
            Self::NoBits => memory & value == 0,
            Self::AllBits => memory & value == value,
            Self::NotAllBits => memory & value != value,
            Self::AnyBits => memory & value != 0,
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

/// A type 6 code: the pointer at `address`, the pointers after it and the
/// write at the end, then the code lines it takes. The line after the first
/// tells its two forms apart by its top byte:
///
/// - 0, CodeBreaker's: `6AAAAAAA VVVVVVVV`, `000SNNNN OOOOOOOO`: N pointers
///   deep, S the size (0 8-bit, 1 16-bit, 2 32-bit), O the byte offsets, two to
///   a line after the first.
/// - else steps: `6AAAAAAA NNNNNNNN`, then N + 1 words, each a command:
///   `0600OOOO` reads the next pointer O words on; `0100OOOO`, `0200OOOO` and
///   `0300OOOO` write the word after them, 8, 16 or 32 bits, O bytes, halves or
///   words on. The last one's value ends the code, padded to a full line.
fn pointer_rows(lines: &[Line], address: u32) -> Option<(Vec<Row>, usize)> {
    let word = |k: usize| lines.get(k / 2).map(|l| if k % 2 == 0 { l.a } else { l.b });
    let mut rows = vec![Row::Pointer { address }];
    let form = word(2)?;
    if form >> 24 == 0 {
        let size = *[1, 2, 4].get((form >> 16) as usize)?;
        let depth = (form & 0xffff).max(1) as usize;
        for k in 3..2 + depth {
            rows.push(Row::Follow { offset: word(k)? });
        }
        rows.push(Row::Through { size, offset: word(2 + depth)?, value: lines[0].b });
        return Some((rows, 2 + depth / 2));
    }
    let mut at = 2;
    for _ in 0..=lines[0].b {
        let command = word(at)?;
        let value = word(at + 1)?;
        let offset = i32::from(command as u16 as i16) as u32;
        rows.push(match command >> 24 {
            0x06 => Row::Follow { offset: offset.wrapping_mul(4) },
            0x01 => Row::Through { size: 1, offset, value },
            0x02 => Row::Through { size: 2, offset: offset.wrapping_mul(2), value },
            0x03 => Row::Through { size: 4, offset: offset.wrapping_mul(4), value },
            _ => return None,
        });
        at += 1;
    }
    Some((rows, at / 2 + 1))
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
            0x5 => {
                // 5SSSSSSS NNNNNNNN / 0DDDDDDD 00000000
                let Some(next) = lines.get(i + 1) else {
                    fail("a copy needs a second line".into());
                    i += 1;
                    continue;
                };
                code.lines = 2;
                let to = next.a & ADDRESS_MASK;
                if line.b > ADDRESS_MASK + 1 - address.max(to) {
                    fail(format!("a copy of {:X} bytes leaves main RAM", line.b));
                    i += 2;
                    continue;
                }
                code.rows.push(Row::Copy { from: address, to, count: line.b });
            }
            0x6 => {
                let Some((rows, used)) = pointer_rows(&lines[i..], address) else {
                    fail("a pointer write without its steps".into());
                    i += 1;
                    continue;
                };
                code.rows = rows;
                code.lines = used;
            }
            0x7 => {
                // 7AAAAAAA 00T0VVVV: T 0/1 OR, 2/3 AND, 4/5 XOR (8/16-bit).
                let kind = (line.b >> 20) & 0xf;
                let op = match kind / 2 {
                    0 => BitOp::Or,
                    1 => BitOp::And,
                    2 => BitOp::Xor,
                    _ => {
                        fail(format!("unknown bitwise operation {kind:X}"));
                        i += 1;
                        continue;
                    }
                };
                let (size, value) =
                    if kind % 2 == 0 { (1, line.b & 0xff) } else { (2, line.b & 0xffff) };
                code.rows.push(Row::Bits { size, address, op, value });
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
                // DAAAAAAA 00T0VVVV: 16-bit compare, false skips the rest.
                let Some(compare) = Comparison::from_code((line.b >> 20) & 0xf) else {
                    fail(format!("unknown compare type {:X}", (line.b >> 20) & 0xf));
                    i += 1;
                    continue;
                };
                code.guards = Some(None);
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
                    fail(format!("unknown compare type {:X}", line.b >> 28));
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
            // F0AAAAAA, F1AAAAAA, F2AAAAAA: 8, 16 and 32-bit writes to IOP RAM.
            0xf if (0xf0..=0xf2).contains(&(line.a >> 24)) => {
                let size = 1 << ((line.a >> 24) & 3);
                let address = line.a & IOP_MASK;
                code.rows.push(Row::WriteIop { size, address, value: line.b });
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
    /// Writes `value`'s low `size` bytes to IOP RAM.
    fn write_iop(&mut self, address: u32, size: u8, value: u32);
}

/// Runs `rows` once, on the `frame`th run (for timers).
pub fn apply(rows: &[Row], frame: u32, memory: &mut dyn PatchMemory) {
    let mut i = 0;
    let mut pointer = 0;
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
            Row::Copy { from, to, count } => {
                for k in 0..count {
                    let byte = memory.read(from + k, 1);
                    memory.write(to + k, 1, byte);
                }
            }
            Row::Pointer { address } => pointer = memory.read(address & !3, 4),
            Row::Follow { offset } => {
                if pointer != 0 {
                    pointer = memory.read(pointer.wrapping_add(offset) & ADDRESS_MASK & !3, 4);
                }
            }
            Row::Through { size, offset, value } => {
                if pointer != 0 {
                    pointer = pointer.wrapping_add(offset);
                    let aligned = pointer & ADDRESS_MASK & !(u32::from(size) - 1);
                    memory.write(aligned, size, value);
                }
            }
            Row::Bits { size, address, op, value } => {
                let now = memory.read(address, size);
                let new = match op {
                    BitOp::Or => now | value,
                    BitOp::And => now & value,
                    BitOp::Xor => now ^ value,
                };
                memory.write(address, size, new);
            }
            Row::WriteIop { size, address, value } => memory.write_iop(address, size, value),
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

    /// 64 KiB of RAM, and what was last written to the IOP's.
    struct Ram(Vec<u8>, Vec<(u32, u8, u32)>);

    fn ram() -> Ram {
        Ram(vec![0; 0x1_0000], Vec::new())
    }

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

        fn write_iop(&mut self, address: u32, size: u8, value: u32) {
            self.1.push((address, size, value));
        }
    }

    fn run(text: &str, ram: &mut Ram, frame: u32) -> Translation {
        let t = translate(text);
        apply(&t.rows, frame, ram);
        t
    }

    #[test]
    fn writes_and_increments() {
        let mut ram = ram();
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
        let mut ram = ram();
        ram.write(0x2000, 2, 5);
        // D: if [2000] == 5, go on; E: if [2000] > 9 (false), skip two lines.
        let text = "D0002000 00000005\n20003000 00000001\nE0020009 30002000\n20003004 00000002\n\
                    20003008 00000003\n2000300C 00000004";
        let t = run(text, &mut ram, 0);
        assert!(t.errors.is_empty(), "{t:?}");
        let words: Vec<u32> = (0..4).map(|k| ram.read(0x3000 + 4 * k, 4)).collect();
        assert_eq!(words, [1, 0, 0, 4]);
        // D: when false, the rest of the cheat is skipped, not the next one.
        run(
            "D0002000 00000006\n20003800 00000001\n20003804 00000001\n\n20003808 00000001",
            &mut ram,
            0,
        );
        let words: Vec<u32> = (0..3).map(|k| ram.read(0x3800 + 4 * k, 4)).collect();
        assert_eq!(words, [0, 0, 1]);
        // C: the same, with 32 bits.
        run("C0002000 00000006\n20004000 00000001\n20004004 00000001", &mut ram, 0);
        assert_eq!(ram.read(0x4000, 4) | ram.read(0x4004, 4), 0);
    }

    #[test]
    fn serial_writes_and_timers() {
        let mut ram = ram();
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
    fn compares_know_every_type() {
        let mut ram = ram();
        ram.write(0x2000, 2, 0xbeef);
        let types = [
            (0, "BEEF", "BEEE"),
            (1, "BEEE", "BEEF"),
            (2, "BEF0", "BEEF"),
            (3, "BEEE", "BEEF"),
            (4, "4110", "0001"),
            (5, "000F", "4001"),
            (6, "4001", "000F"),
            (7, "4001", "4110"),
        ];
        for (t, yes, no) in types {
            for (value, expected) in [(yes, 1), (no, 0)] {
                ram.write(0x3000, 4, 0);
                let d = format!("D0002000 00{t}0{value}\n20003000 00000001");
                assert!(run(&d, &mut ram, 0).errors.is_empty());
                assert_eq!(ram.read(0x3000, 4), expected, "D type {t}, {value}");
                ram.write(0x3000, 4, 0);
                let e = format!("E001{value} {t}0002000\n20003000 00000001");
                assert!(run(&e, &mut ram, 0).errors.is_empty());
                assert_eq!(ram.read(0x3000, 4), expected, "E type {t}, {value}");
            }
        }
    }

    #[test]
    fn copies_and_bitwise_operations() {
        let mut ram = ram();
        ram.write(0x1000, 4, 0x1234_5678);
        run("50001000 00000004\n00001100 00000000", &mut ram, 0);
        assert_eq!(ram.read(0x1100, 4), 0x1234_5678);
        for (code, before, after) in [
            ("70001200 000000F0", 0x0f0f, 0x0fff),
            ("70001200 0010F000", 0x0f0f, 0xff0f),
            ("70001200 0020000F", 0x3c3c, 0x3c0c),
            ("70001200 00300FF0", 0x3c3c, 0x0c30),
            ("70001200 004000FF", 0x3c3c, 0x3cc3),
            ("70001200 0050FFFF", 0x3c3c, 0xc3c3),
        ] {
            ram.write(0x1200, 2, before);
            assert!(run(code, &mut ram, 0).errors.is_empty());
            assert_eq!(ram.read(0x1200, 2), after, "{code}");
        }
    }

    #[test]
    fn pointer_writes_take_both_forms() {
        let mut ram = ram();
        ram.write(0x10, 4, 0x2000_0100);
        ram.write(0x108, 4, 0x200);
        // CodeBreaker's: one deep, then two (the line after it still runs).
        run("60000010 00000063\n00010001 00000004", &mut ram, 0);
        assert_eq!(ram.read(0x104, 4), 0x63);
        run(
            "60000010 00000064\n00020002 00000008\n00000004 00000000\n00000300 00000001",
            &mut ram,
            0,
        );
        assert_eq!((ram.read(0x204, 4), ram.read(0x300, 1)), (0x64, 1));
        // Steps: the write alone, then a pointer and a write.
        run("60000010 00000000\n03000004 00000065\n00000301 00000001", &mut ram, 0);
        assert_eq!((ram.read(0x110, 4), ram.read(0x301, 1)), (0x65, 1));
        run(
            "60000010 00000001\n06000002 02000004\n00000066 00000000\n00000302 00000001",
            &mut ram,
            0,
        );
        assert_eq!((ram.read(0x208, 2), ram.read(0x302, 1)), (0x66, 1));
        // A null pointer writes nothing.
        run("60000020 00000063\n00020001 00000400", &mut ram, 0);
        run("60000020 00000000\n03000100 00000063", &mut ram, 0);
        assert_eq!(ram.read(0x400, 4), 0);
        assert_eq!(translate("60000010 00000001\n06000002 07000000").errors.len(), 1);
    }

    #[test]
    fn f_codes_write_iop_ram() {
        let mut ram = ram();
        let t = run("F0001001 000000AB\nF1001004 0000BEEF\nF2001008 DEADBEEF", &mut ram, 0);
        assert!(t.errors.is_empty() && t.warnings.is_empty(), "{t:?}");
        assert_eq!(ram.1, [(0x1001, 1, 0xab), (0x1004, 2, 0xbeef), (0x1008, 4, 0xdead_beef)]);
    }

    #[test]
    fn unsupported_and_ignored_codes_are_reported() {
        let t = translate("90000000 00000000\n80001000 00000001\nD0001000 00800001\n20000000 1");
        assert_eq!(t.warnings.len(), 1);
        assert_eq!(t.errors.len(), 2, "{t:?}");
    }
}
