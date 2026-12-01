//! CDP's `Code.Search`: the instructions in a range whose disassembly
//! matches a pattern, or that branch to one of the client's addresses.
//!
//! A client could disassemble the range and search it itself, but at a few
//! thousand instructions a request that takes a quarter of a minute for EE
//! RAM; here the range is read once on the emulator thread and searched on
//! worker threads, so emulation is held up only for the read.

use ps2_debug::space;
use ps2_ee::Instruction;
use std::sync::atomic::{AtomicUsize, Ordering};

use regex::{Regex, RegexBuilder};
use tonic::{Request, Response, Status};

use super::{
    Cdp, Reply,
    debug::{instruction, space_of},
    describe::{EE, IOP},
};
use crate::cdp_proto::{self as cdp, InstructionFlow};

/// Bytes searched at most: EE RAM twice over.
const MAX_BYTES: u64 = 64 << 20;
/// Matches returned when the request does not say.
const DEFAULT_LIMIT: u32 = 10_000;
/// The largest compiled expression accepted (the crate's default is 10 MiB).
const REGEX_SIZE: usize = 1 << 20;
/// Threads a search uses at most.
const MAX_THREADS: usize = 8;
/// Bytes of code a thread takes at a time (a multiple of 4).
const PIECE: usize = 64 << 10;

/// What a line must hold.
#[derive(Debug)]
enum Pattern {
    /// Nothing: only branch targets match.
    Nothing,
    /// Text anywhere, ignoring case (held lowercased).
    Text(String),
    Regex(Regex),
}

impl Pattern {
    fn new(pattern: &str, regex: bool) -> Result<Self, Status> {
        Ok(match (pattern.is_empty(), regex) {
            (true, _) => Self::Nothing,
            (false, false) => Self::Text(pattern.to_lowercase()),
            (false, true) => {
                Self::Regex(RegexBuilder::new(pattern).size_limit(REGEX_SIZE).build().map_err(
                    |e| Status::invalid_argument(format!("bad regular expression: {e}")),
                )?)
            }
        })
    }

    /// Whether `line` matches; text is lowercased in place to compare
    /// (disassembly is ASCII, so nothing else changes).
    fn matches(&self, line: &mut str) -> bool {
        match self {
            Self::Nothing => false,
            Self::Text(text) => {
                line.make_ascii_lowercase();
                line.contains(text.as_str())
            }
            Self::Regex(re) => re.is_match(line),
        }
    }
}

/// Address ranges, sorted and merged, to look branch targets up in.
#[derive(Debug, Default)]
struct Targets(Vec<(u64, u64)>);

impl Targets {
    fn new(ranges: &[cdp::AddressRange]) -> Self {
        let mut spans: Vec<(u64, u64)> = ranges
            .iter()
            .filter(|r| r.length > 0)
            .map(|r| (r.address, r.address.saturating_add(r.length)))
            .collect();
        spans.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
        for (start, end) in spans {
            match merged.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        Self(merged)
    }

    fn contains(&self, address: u64) -> bool {
        let after = self.0.partition_point(|&(start, _)| start <= address);
        after > 0 && address < self.0[after - 1].1
    }
}

/// Whether a word's opcode is one that may branch, jump or call to an
/// address held in it (j, jal, the branches, bc0/bc1/bc2): its text depends
/// on where it is, and a target may be one asked for.
fn may_branch(word: u32) -> bool {
    match word >> 26 {
        0x01..=0x07 | 0x14..=0x17 => true,
        0x10..=0x12 => (word >> 21) & 0x1f == 8,
        _ => false,
    }
}

/// Disassembly kept per word, for the words whose text does not depend on
/// where they are (game code repeats instructions a great deal).
type Cache = std::collections::HashMap<u32, Box<str>>;
/// Words a cache keeps at most.
const CACHE_WORDS: usize = 1 << 18;

/// Appends `text` with its mnemonic and operands one space apart, whatever
/// padding the disassembler put between them, so "addiu t0" matches.
fn push_instruction(line: &mut String, text: &str) {
    match text.split_once(char::is_whitespace) {
        Some((mnemonic, operands)) => {
            line.push_str(mnemonic);
            let operands = operands.trim();
            if !operands.is_empty() {
                line.push(' ');
                line.push_str(operands);
            }
        }
        None => line.push_str(text),
    }
}

/// The addresses of the words in `code` (little-endian, the first at
/// `start`) whose line matches `pattern` or that branch, jump or call into
/// `targets`; at most `limit`, and whether more matched.
fn search(
    start: u32,
    code: &[u8],
    pattern: &Pattern,
    targets: &Targets,
    limit: usize,
    cache: &mut Cache,
) -> (Vec<u64>, bool) {
    use std::fmt::Write;
    let mut found = Vec::new();
    let mut line = String::new();
    for (k, bytes) in code.chunks_exact(4).enumerate() {
        let address = start.wrapping_add(4 * k as u32);
        let word = u32::from_le_bytes(bytes.try_into().expect("a 4-byte chunk"));
        line.clear();
        let _ = write!(line, "{address:08x} ");
        let mut to_target = false;
        if word == 0 {
            // Most of RAM: no need to disassemble.
            line.push_str("nop");
        } else if may_branch(word) {
            let decoded = instruction(address, word, false);
            let flows = matches!(
                InstructionFlow::try_from(decoded.flow),
                Ok(InstructionFlow::Branch | InstructionFlow::Call | InstructionFlow::Jump)
            );
            to_target = flows && decoded.target.is_some_and(|t| targets.contains(t));
            push_instruction(&mut line, &decoded.text);
        } else if let Some(text) = cache.get(&word) {
            push_instruction(&mut line, text);
        } else {
            let text = ps2_ee::disassemble(Instruction(word), address);
            push_instruction(&mut line, &text);
            if cache.len() < CACHE_WORDS {
                cache.insert(word, text.into_boxed_str());
            }
        }
        if to_target || pattern.matches(&mut line) {
            if found.len() == limit {
                return (found, true);
            }
            found.push(u64::from(address));
        }
    }
    (found, false)
}

/// [`search`] across the machine's cores: decoding every word is most of
/// the work and words decode independently. Code bunches up (a game's sits
/// low in RAM, the rest is mostly zeros), so the range is cut into small
/// pieces handed out in turn rather than one long stretch per thread.
fn search_parallel(
    start: u32,
    code: &[u8],
    pattern: &Pattern,
    targets: &Targets,
    limit: usize,
) -> (Vec<u64>, bool) {
    let pieces: Vec<&[u8]> = code.chunks(PIECE).collect();
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_THREADS);
    let mut parts: Vec<(usize, (Vec<u64>, bool))> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.min(pieces.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    let mut cache = Cache::new();
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        let Some(piece) = pieces.get(k) else { break done };
                        let at = start.wrapping_add((k * PIECE) as u32);
                        done.push((k, search(at, piece, pattern, targets, limit, &mut cache)));
                    }
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().expect("a search thread panicked")).collect()
    });
    parts.sort_unstable_by_key(|&(k, _)| k);
    // In address order, up to the limit; a part that stopped at it means more.
    let mut found = Vec::new();
    for (_, (part, more)) in parts {
        for address in part {
            if found.len() == limit {
                return (found, true);
            }
            found.push(address);
        }
        if more {
            return (found, true);
        }
    }
    (found, false)
}

impl Cdp {
    pub(super) async fn code_search(
        &self,
        request: Request<cdp::CodeSearchRequest>,
    ) -> Reply<cdp::CodeSearchReply> {
        let request = request.into_inner();
        let default_space = match request.cpu.as_str() {
            "" | EE => "ee",
            IOP => "iop-ram",
            other => return Err(Status::not_found(format!("no CPU {other:?}"))),
        };
        let range = request.range.unwrap_or_default();
        let space = space_of(if range.space.is_empty() { default_space } else { &range.space })?;
        if range.length > MAX_BYTES {
            return Err(Status::invalid_argument(format!(
                "searches cover at most {} MiB",
                MAX_BYTES >> 20
            )));
        }
        let start = u32::try_from(range.address & !3)
            .map_err(|_| Status::invalid_argument("PS2 addresses are 32-bit"))?;
        let end = range.address.saturating_add(range.length).min(1 << 32);
        let length = end.saturating_sub(u64::from(start)) & !3;
        let pattern = Pattern::new(&request.pattern, request.regex)?;
        let targets = Targets::new(&request.targets);
        let limit = match request.limit {
            0 => DEFAULT_LIMIT,
            n => n,
        } as usize;
        // Unreadable stretches read as zero, so they are `nop`s here as in a read.
        let code = self
            .0
            .host
            .call(move |system, _| {
                let mut code = vec![0; length as usize];
                let _unreadable = space::peek(system, space, u64::from(start), &mut code);
                code
            })
            .await?;
        let (addresses, truncated) = tokio::task::spawn_blocking(move || {
            search_parallel(start, &code, &pattern, &targets, limit)
        })
        .await
        .map_err(|e| Status::internal(format!("search worker: {e}")))?;
        Ok(Response::new(cdp::CodeSearchReply { addresses, truncated }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `jal target`, `nop`, `addiu v0, v0, 1`, `beq zero, zero, -1`.
    fn code(target: u32) -> Vec<u8> {
        [0x0c00_0000 | (target >> 2), 0, 0x2442_0001, 0x1000_ffff]
            .iter()
            .flat_map(|w: &u32| w.to_le_bytes())
            .collect()
    }

    fn find(pattern: &Pattern, targets: &[(u64, u64)]) -> Vec<u64> {
        let ranges: Vec<_> = targets
            .iter()
            .map(|&(address, length)| cdp::AddressRange { space: String::new(), address, length })
            .collect();
        search(0x10_0000, &code(0x12_0000), pattern, &Targets::new(&ranges), 100, &mut Cache::new())
            .0
    }

    #[test]
    fn text_matches_anywhere_in_the_line_ignoring_case() {
        let text = |t: &str| Pattern::new(t, false).unwrap();
        assert_eq!(find(&text("JAL"), &[]), [0x10_0000]);
        assert_eq!(find(&text("nop"), &[]), [0x10_0004]);
        assert_eq!(find(&text("00100008 addiu"), &[]), [0x10_0008], "the address leads the line");
        assert_eq!(find(&text("zzz"), &[]), [0u64; 0]);
    }

    #[test]
    fn regexes_and_targets_match_and_bad_expressions_are_refused() {
        let re = Pattern::new(r"^0010000[48] ", true).unwrap();
        assert_eq!(find(&re, &[]), [0x10_0004, 0x10_0008]);
        // A branch to itself (0x10000c) and the call (0x120000), by target alone,
        // the call by a range it falls inside.
        assert_eq!(
            find(&Pattern::Nothing, &[(0x12_0000, 1), (0x10_000c, 4)]),
            [0x10_0000, 0x10_000c]
        );
        assert_eq!(find(&Pattern::Nothing, &[(0x11_fff0, 0x20)]), [0x10_0000]);
        assert_eq!(
            find(&Pattern::Nothing, &[(0x11_fff0, 0x10)]),
            [0u64; 0],
            "ends before 0x120000"
        );
        let bad = Pattern::new("(", true).unwrap_err();
        assert_eq!(bad.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn split_searches_keep_order_and_the_limit() {
        // Many copies of the program: every part of the split finds its jal.
        let code: Vec<u8> = (0..64).flat_map(|_| code(0x12_0000)).collect();
        let jal = Pattern::new("jal", false).unwrap();
        let (all, more) = search_parallel(0x10_0000, &code, &jal, &Targets::default(), 1000);
        let expected: Vec<u64> = (0..64).map(|k| 0x10_0000 + 16 * k).collect();
        assert_eq!((all, more), (expected.clone(), false));
        let (some, more) = search_parallel(0x10_0000, &code, &jal, &Targets::default(), 10);
        assert_eq!((some.as_slice(), more), (&expected[..10], true));
    }

    #[test]
    fn the_limit_stops_the_search_and_says_so() {
        let all = Pattern::new("0", false).unwrap();
        let (found, truncated) =
            search(0x10_0000, &code(0x12_0000), &all, &Targets::default(), 2, &mut Cache::new());
        assert_eq!((found, truncated), (vec![0x10_0000, 0x10_0004], true));
    }
}
