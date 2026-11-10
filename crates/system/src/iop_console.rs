//! IOP console capture.
//!
//! IOP modules print through two library calls, both reached through IRX
//! import stubs (see [`ps2_iop::Bus::import_call`]):
//! - `sysmem` export 14, `Kprintf(fmt, ...)`, the kernel's printf;
//! - `ioman`/`iomanx` export 7, `write(fd, buf, count)`, which `stdio`'s
//!   `printf` ends in; only `fd` 1 (stdout) is captured.
//!
//! As in PCSX2 (`IopBios.cpp`) and iris (`iop/hle`), the text is taken from
//! the call's arguments. Unlike them, the guest still runs the real
//! function: this module only observes, so it cannot change behaviour.
//!
//! Output is diagnostic and bounded: formatted strings are truncated and
//! the buffer stops growing at [`CAPACITY`].

use crate::{bus::IOP_RAM_SIZE, memory::Memory};

/// Marker word at the start of an IRX import table.
const IMPORT_TABLE_MAGIC: u32 = 0x41e0_0000;
/// How far before a stub the search for its table goes (as PCSX2).
const IMPORT_TABLE_SEARCH: u32 = 0x2000;
/// Maximum bytes kept in the console buffer.
pub const CAPACITY: usize = 1 << 20;
/// Maximum bytes produced by one call.
const MAX_CALL_OUTPUT: usize = 4096;
/// Maximum bytes read for one `%s` argument.
const MAX_STRING: usize = 1024;

const KPRINTF: u16 = 14;
const WRITE: u16 = 7;
const STDOUT: u32 = 1;
const A0: usize = 4;
const SP: usize = 29;

/// Text printed by IOP modules.
#[derive(Debug, Clone, Default)]
pub struct IopConsole {
    output: Vec<u8>,
    dropped: usize,
}

impl IopConsole {
    /// Handles an import call reported by the IOP core.
    pub(crate) fn import_call(
        &mut self,
        ram: &Memory<IOP_RAM_SIZE>,
        stub: u32,
        index: u16,
        gpr: &[u32; 32],
    ) {
        if index != KPRINTF && index != WRITE {
            return;
        }
        let Some(table) = find_import_table(ram, stub) else { return };
        let library = library_name(ram, table);
        let text = match (library.as_slice(), index) {
            (b"sysmem", KPRINTF) => format(ram, gpr),
            (b"ioman" | b"iomanx", WRITE) if gpr[A0] == STDOUT => {
                let count = (gpr[A0 + 2] as usize).min(MAX_CALL_OUTPUT);
                (0..count).map(|k| byte(ram, gpr[A0 + 1].wrapping_add(k as u32))).collect()
            }
            _ => return,
        };
        self.push(&text);
    }

    fn push(&mut self, text: &[u8]) {
        let room = CAPACITY - self.output.len();
        let kept = text.len().min(room);
        self.output.extend_from_slice(&text[..kept]);
        self.dropped += text.len() - kept;
    }

    /// Takes the text printed since the last call.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    /// Bytes discarded because the buffer was full.
    pub fn dropped(&self) -> usize {
        self.dropped
    }
}

/// The import table a stub belongs to: the nearest magic word before it.
fn find_import_table(ram: &Memory<IOP_RAM_SIZE>, stub: u32) -> Option<u32> {
    (0x18..IMPORT_TABLE_SEARCH)
        .step_by(4)
        .map(|back| stub.checked_sub(back))
        .take_while(Option::is_some)
        .flatten()
        .find(|&addr| word(ram, addr) == IMPORT_TABLE_MAGIC)
}

/// The 8-byte library name at offset 12 of an import table, without NULs.
fn library_name(ram: &Memory<IOP_RAM_SIZE>, table: u32) -> Vec<u8> {
    (0..8).map(|k| byte(ram, table + 12 + k)).take_while(|&b| b != 0).collect()
}

/// Formats a `Kprintf` call: `a0` is the format, the arguments follow in
/// `a1..a3` and then on the stack (`sp + 16` onwards, the o32 convention).
fn format(ram: &Memory<IOP_RAM_SIZE>, gpr: &[u32; 32]) -> Vec<u8> {
    let mut next_arg = 1;
    let mut arg = || {
        let n = next_arg;
        next_arg += 1;
        if n < 4 { gpr[A0 + n] } else { word(ram, gpr[SP].wrapping_add(4 * n as u32)) }
    };
    let mut out = Vec::new();
    let mut fmt = gpr[A0];
    while out.len() < MAX_CALL_OUTPUT {
        let c = byte(ram, fmt);
        fmt = fmt.wrapping_add(1);
        match c {
            0 => break,
            b'%' => fmt = conversion(ram, fmt, &mut arg, &mut out),
            _ => out.push(c),
        }
    }
    out.truncate(MAX_CALL_OUTPUT);
    out
}

/// Reads a format string byte by byte.
struct Cursor<'a> {
    ram: &'a Memory<IOP_RAM_SIZE>,
    addr: u32,
}

impl Cursor<'_> {
    fn next(&mut self) -> u8 {
        let c = byte(self.ram, self.addr);
        self.addr = self.addr.wrapping_add(1);
        c
    }

    /// A width or precision starting at `c`: digits, `*` (an argument) or
    /// nothing. Leaves the following byte in `c`.
    fn number(&mut self, c: &mut u8, arg: &mut impl FnMut() -> u32) -> Option<usize> {
        if *c == b'*' {
            *c = self.next();
            return Some(arg() as usize);
        }
        let mut value: Option<usize> = None;
        while c.is_ascii_digit() {
            value = Some(value.unwrap_or(0).saturating_mul(10) + usize::from(*c - b'0'));
            *c = self.next();
        }
        value
    }
}

/// Expands one `%` conversion starting after the `%`; returns the address
/// after it. Supports flags `-0`, width and precision (digits or `*`),
/// ignores length modifiers (`h`, `l`: every argument is 32 bits), and
/// handles `d i u x X o p c s %`.
fn conversion(
    ram: &Memory<IOP_RAM_SIZE>,
    fmt: u32,
    arg: &mut impl FnMut() -> u32,
    out: &mut Vec<u8>,
) -> u32 {
    let mut cursor = Cursor { ram, addr: fmt };
    let (mut left, mut zero) = (false, false);
    let mut c = cursor.next();
    loop {
        match c {
            b'-' => left = true,
            b'0' => zero = true,
            b'+' | b' ' | b'#' => {}
            _ => break,
        }
        c = cursor.next();
    }
    let width = cursor.number(&mut c, arg).unwrap_or(0).min(MAX_CALL_OUTPUT);
    let precision = if c == b'.' {
        c = cursor.next();
        Some(cursor.number(&mut c, arg).unwrap_or(0))
    } else {
        None
    };
    while matches!(c, b'h' | b'l') {
        c = cursor.next();
    }

    let body: Vec<u8> = match c {
        b'd' | b'i' => (arg() as i32).to_string().into_bytes(),
        b'u' => arg().to_string().into_bytes(),
        b'x' | b'p' => format!("{:x}", arg()).into_bytes(),
        b'X' => format!("{:X}", arg()).into_bytes(),
        b'o' => format!("{:o}", arg()).into_bytes(),
        b'c' => vec![arg() as u8],
        b's' => {
            let start = arg();
            let limit = precision.unwrap_or(MAX_STRING).min(MAX_STRING);
            (0..limit as u32)
                .map(|k| byte(ram, start.wrapping_add(k)))
                .take_while(|&b| b != 0)
                .collect()
        }
        b'%' => vec![b'%'],
        // The string ended inside the conversion: stop at the NUL.
        0 => return cursor.addr.wrapping_sub(1),
        // Unknown conversion: print it as written.
        other => vec![b'%', other],
    };

    let pad = width.saturating_sub(body.len());
    let numeric = !matches!(c, b's' | b'c' | b'%');
    if left {
        out.extend_from_slice(&body);
        out.resize(out.len() + pad, b' ');
    } else if zero && numeric {
        // Zero padding goes after a minus sign.
        let (sign, digits) = body.split_at(usize::from(body.first() == Some(&b'-')));
        out.extend_from_slice(sign);
        out.resize(out.len() + pad, b'0');
        out.extend_from_slice(digits);
    } else {
        out.resize(out.len() + pad, b' ');
        out.extend_from_slice(&body);
    }
    cursor.addr
}

/// A byte of IOP RAM at a KSEG0/KSEG1/physical address; 0 outside RAM.
fn byte(ram: &Memory<IOP_RAM_SIZE>, addr: u32) -> u8 {
    let phys = addr & 0x1fff_ffff;
    if phys < 0x0080_0000 { ram.as_slice()[phys as usize & (IOP_RAM_SIZE - 1)] } else { 0 }
}

/// An aligned little-endian word of IOP RAM; 0 outside RAM.
fn word(ram: &Memory<IOP_RAM_SIZE>, addr: u32) -> u32 {
    u32::from_le_bytes(std::array::from_fn(|k| byte(ram, (addr & !3) + k as u32)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: u32 = 0x1000;
    const STUBS: u32 = TABLE + 20;
    const TEXT: u32 = 0x2000;
    const STACK: u32 = 0x3000;

    fn ram_with(library: &[u8]) -> Memory<IOP_RAM_SIZE> {
        let mut ram = Memory::new();
        ram.write(TABLE, IMPORT_TABLE_MAGIC.to_le_bytes());
        ram.as_mut_slice()[(TABLE + 12) as usize..][..library.len()].copy_from_slice(library);
        ram
    }

    fn put(ram: &mut Memory<IOP_RAM_SIZE>, addr: u32, bytes: &[u8]) {
        ram.as_mut_slice()[addr as usize..][..bytes.len()].copy_from_slice(bytes);
    }

    fn call(ram: &Memory<IOP_RAM_SIZE>, index: u16, args: [u32; 4]) -> Vec<u8> {
        let mut gpr = [0; 32];
        gpr[A0..A0 + 4].copy_from_slice(&args);
        gpr[SP] = STACK;
        let mut console = IopConsole::default();
        // Second stub of the table.
        console.import_call(ram, STUBS + 8 + 0x10, index, &gpr);
        console.take()
    }

    #[test]
    fn kprintf_formats_register_and_stack_arguments() {
        let mut ram = ram_with(b"sysmem");
        put(&mut ram, TEXT, b"%s v%d.%02d [%08X] %-3c| %x %u%%\n\0");
        put(&mut ram, TEXT + 0x100, b"cdvdman\0");
        ram.write(STACK + 16, 0x2bu32.to_le_bytes());
        ram.write(STACK + 20, 0xffu32.to_le_bytes());
        ram.write(STACK + 24, u32::MAX.to_le_bytes());
        let out = call(&ram, KPRINTF, [TEXT, TEXT + 0x100, 1, 5]);
        assert_eq!(out, b"cdvdman v1.05 [0000002B] \xff  | ffffffff 0%\n".to_vec());
    }

    #[test]
    fn kprintf_handles_negative_zero_padding_and_unknown_conversions() {
        let mut ram = ram_with(b"sysmem");
        put(&mut ram, TEXT, b"%05d %q %");
        let out = call(&ram, KPRINTF, [TEXT, -42i32 as u32, 0, 0]);
        assert_eq!(out, b"-0042 %q ".to_vec());
    }

    #[test]
    fn stdout_writes_are_captured_and_other_fds_ignored() {
        let mut ram = ram_with(b"ioman");
        put(&mut ram, TEXT, b"hello\n");
        assert_eq!(call(&ram, WRITE, [1, TEXT, 6, 0]), b"hello\n".to_vec());
        assert!(call(&ram, WRITE, [3, TEXT, 6, 0]).is_empty());
    }

    #[test]
    fn other_libraries_and_exports_are_ignored() {
        let mut ram = ram_with(b"stdio");
        put(&mut ram, TEXT, b"x\0");
        assert!(call(&ram, KPRINTF, [TEXT, 0, 0, 0]).is_empty());
        let ram = ram_with(b"sysmem");
        assert!(call(&ram, 4, [TEXT, 0, 0, 0]).is_empty());
    }

    #[test]
    fn buffer_is_bounded() {
        let mut console = IopConsole::default();
        console.push(&vec![b'a'; CAPACITY - 1]);
        console.push(b"bcd");
        assert_eq!(console.take().len(), CAPACITY);
        assert_eq!(console.dropped(), 2);
    }
}
