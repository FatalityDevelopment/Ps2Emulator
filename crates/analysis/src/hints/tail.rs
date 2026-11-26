//! What follows a hint's own text: addresses in it replaced by their
//! labels, then one note on the first other address: the device register
//! it names, the string there, the pointer chain from it to a string or
//! label, or the word it holds.

use super::names;
use super::sim::Machine;

/// Longest string a hint shows, and shortest it counts as one.
const STRING_MAX: usize = 64;
const STRING_MIN: usize = 2;
/// Pointers followed before giving up on a chain.
const CHAIN_MAX: usize = 4;

/// Whether `address` looks like an address rather than a small constant.
pub(super) fn plausible(address: u32) -> bool {
    address >= 0x0001_0000
}

/// Whether `address` is memory worth reading as data: main RAM and its
/// KSEG0/KSEG1 windows, the scratchpad, IOP RAM through the EE's window,
/// and the boot ROM (not device registers).
fn data(address: u32) -> bool {
    matches!(address,
        0x0000_0000..=0x01ff_ffff
        | 0x8000_0000..=0x81ff_ffff
        | 0xa000_0000..=0xa1ff_ffff
        | 0x7000_0000..=0x7000_3fff
        | 0x1c00_0000..=0x1c1f_ffff
        | 0x1fc0_0000..=0x1fff_ffff
        | 0xbfc0_0000..=0xbfff_ffff)
}

/// An address written in a hint: `0x` and eight hex digits, maybe in
/// brackets. Longer numbers match on their first eight digits.
#[derive(Clone, Copy)]
struct Mention {
    /// Byte range of the whole mention, brackets included.
    start: usize,
    end: usize,
    address: u32,
    bracketed: bool,
}

fn mentions(text: &str) -> Vec<Mention> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i + 10 <= bytes.len() {
        let digits = &bytes[i + 2..i + 10];
        if bytes[i] == b'0' && bytes[i + 1] == b'x' && digits.iter().all(u8::is_ascii_hexdigit) {
            let open = i > 0 && bytes[i - 1] == b'[';
            let close = bytes.get(i + 10) == Some(&b']');
            let address = u32::from_str_radix(&text[i + 2..i + 10], 16).unwrap_or(0);
            let start = if open { i - 1 } else { i };
            let end = if close { i + 11 } else { i + 10 };
            found.push(Mention { start, end, address, bracketed: open });
            i = end;
        } else {
            i += 1;
        }
    }
    found
}

/// The string at `address`: printable ASCII up to a NUL.
fn string_at(machine: &mut Machine<'_>, address: u32) -> Option<String> {
    let mut text = String::new();
    for k in 0..STRING_MAX as u32 {
        let mut byte = [0];
        if !machine.peek(address.wrapping_add(k), &mut byte) {
            return None;
        }
        match byte[0] {
            0 => break,
            b @ 0x20..=0x7e => text.push(char::from(b)),
            _ => return None,
        }
    }
    (text.len() >= STRING_MIN).then_some(text)
}

fn word_at(machine: &mut Machine<'_>, address: u32) -> Option<u32> {
    let mut word = [0; 4];
    machine.peek(address, &mut word).then(|| u32::from_le_bytes(word))
}

/// Pointers from `address` to a string or a label: `0x… -> 0x… -> "text"`.
fn chain(
    machine: &mut Machine<'_>,
    address: u32,
    label: &dyn Fn(u32) -> Option<String>,
) -> Option<String> {
    let mut hops = Vec::new();
    let mut current = address;
    for depth in 0..CHAIN_MAX {
        if !data(current) {
            return None;
        }
        if depth > 0
            && let Some(name) = label(current)
        {
            hops.push(current);
            return Some(format_chain(&hops, &name));
        }
        if let Some(text) = string_at(machine, current) {
            hops.push(current);
            // A string right at the start is the plain string note.
            return (hops.len() > 1).then(|| format_chain(&hops, &text));
        }
        let pointer = word_at(machine, current)?;
        if pointer == 0 || pointer == current || !data(pointer) {
            return None;
        }
        hops.push(current);
        current = pointer;
    }
    None
}

fn format_chain(hops: &[u32], last: &str) -> String {
    let mut text: String = hops.iter().map(|hop| format!("0x{hop:08X} -> ")).collect();
    text += &format!("\"{last}\"");
    text
}

/// `text` with labels and one address note added. `code_target` is a
/// jump's or branch's destination: code, never read as data.
pub(super) fn annotate(
    mut text: String,
    machine: &mut Machine<'_>,
    label: &dyn Fn(u32) -> Option<String>,
    code_target: Option<u32>,
) -> String {
    // Labels replace the addresses they name.
    for mention in mentions(&text).into_iter().rev() {
        if !plausible(mention.address) {
            continue;
        }
        if let Some(name) = label(mention.address) {
            let open = if mention.bracketed { "[" } else { "" };
            let close = if text.as_bytes()[mention.end - 1] == b']' { "]" } else { "" };
            text.replace_range(mention.start..mention.end, &format!("{open}{name}{close}"));
        }
    }
    for mention in mentions(&text) {
        let annotated = text[mention.end..].starts_with(" \"");
        if annotated || !plausible(mention.address) {
            continue;
        }
        let address = mention.address;
        if let Some(name) = names::device_register(address) {
            return format!("{text} [{name}]");
        }
        if code_target == Some(address) || !data(address) {
            continue;
        }
        if let Some(string) = string_at(machine, address) {
            return format!("{text} \"{string}\"");
        }
        if let Some(chain) = chain(machine, address, label) {
            return format!("{text} {chain}");
        }
        // The word there, unless the row already says what is there (a
        // load's value, a store's) or the simulation changed it.
        let rest = &text[mention.end..];
        let described = rest.starts_with(" = ") || rest.starts_with(" ← ");
        if mention.bracketed
            && !described
            && !machine.stored(address, 4)
            && let Some(word) = word_at(machine, address)
        {
            return format!("{text} = 0x{word:08X}");
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_find_addresses_and_brackets() {
        let found = mentions("v0 ← [0x00301000] = 0x0000000000123456, 0x12");
        assert_eq!(found.len(), 2);
        assert!(found[0].bracketed && found[0].address == 0x0030_1000);
        assert_eq!(&"v0 ← [0x00301000]"[found[0].start..found[0].end], "[0x00301000]");
        assert_eq!(found[1].address, 0, "a 16-digit number matches on its first 8");
    }
}
