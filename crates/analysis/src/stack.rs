//! Stack walks: the calls a thread is in, from its PC, `ra` and `sp`.
//!
//! MIPS code keeps no frame chain, so each frame is found from the code:
//! back from the PC to the instruction that made the frame (`addiu sp,
//! sp, -N`), noting where `ra` was saved on the way; the caller is then at
//! the saved `ra`, its stack `N` bytes up. A function with no frame (a
//! leaf) is told by reaching the `jr ra` that ends the function before
//! it. This is PCSX2's walk (`MipsStackWalk`), with function starts from
//! a code index or symbols to say where a function begins.

/// Instructions a scan for a function's start goes back, at most.
const LONGEST_FUNCTION: u32 = 1 << 20;
/// Frames a walk returns, at most.
const MAX_FRAMES: usize = 256;

/// One call on the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Where it is: the PC, or the return address into it.
    pub pc: u32,
    /// Its stack pointer.
    pub sp: u32,
    /// Where its function starts, when found.
    pub entry: Option<u32>,
    /// Bytes its frame takes on the stack.
    pub stack_size: u32,
}

fn rs(word: u32) -> u32 {
    (word >> 21) & 0x1f
}

fn rt(word: u32) -> u32 {
    (word >> 16) & 0x1f
}

fn imm(word: u32) -> i32 {
    i32::from(word as u16 as i16)
}

const SP: u32 = 29;
const FP: u32 = 30;
const RA: u32 = 31;

/// `sw`/`sd`/`sq ra, offset(sp)`.
fn saves_ra(word: u32) -> bool {
    matches!(word >> 26, 0x2b | 0x3f | 0x1f) && rt(word) == RA && rs(word) == SP
}

/// `jr ra`.
fn returns(word: u32) -> bool {
    word >> 26 == 0 && word & 0x3f == 0x08 && rs(word) == RA
}

/// `addiu`/`daddiu sp, sp, imm` (and the trapping forms).
fn adjusts_sp(word: u32) -> bool {
    matches!(word >> 26, 0x08 | 0x09 | 0x18 | 0x19) && rs(word) == SP && rt(word) == SP
}

/// `move fp, sp` (`addu`/`daddu`/`or fp, sp, zero`): a frame of a size
/// only known at run time (`alloca`).
fn moves_sp_to_fp(word: u32) -> bool {
    let rd = (word >> 11) & 0x1f;
    word >> 26 == 0
        && matches!(word & 0x3f, 0x21 | 0x2d | 0x25)
        && rd == FP
        && ((rs(word) == SP && rt(word) == 0) || (rs(word) == 0 && rt(word) == SP))
}

/// Back from `frame.pc` to `stop`, for the instruction that made the
/// frame; fills in its entry and size and, from the saved `ra`, `ra`.
fn scan_for_entry(
    frame: &mut Frame,
    stop: Option<u32>,
    ra: &mut Option<u32>,
    read: &mut dyn FnMut(u32) -> Option<u32>,
) -> bool {
    let start = frame.pc.wrapping_sub(4);
    let stop = stop.unwrap_or_else(|| start.saturating_sub(LONGEST_FUNCTION));
    let mut ra_offset = None;
    let mut pc = start;
    while pc >= stop {
        let Some(word) = read(pc) else { return false };
        if saves_ra(word) {
            ra_offset = Some(imm(word));
        }
        if returns(word) {
            // The end of the function before: this one has no frame.
            frame.entry = Some(pc.wrapping_add(8));
            frame.stack_size = 0;
            return true;
        }
        if adjusts_sp(word) && imm(word) < 0 && !allocates(pc, read) {
            frame.entry = Some(pc);
            frame.stack_size = imm(word).unsigned_abs();
            if let Some(offset) = ra_offset {
                *ra = read(frame.sp.wrapping_add(offset as u32));
            }
            return true;
        }
        if pc < 4 {
            break;
        }
        pc -= 4;
    }
    false
}

/// Whether the frame made at `pc` has a run-time size (a `move fp, sp`
/// shortly before).
fn allocates(pc: u32, read: &mut dyn FnMut(u32) -> Option<u32>) -> bool {
    (1..=32).any(|k| read(pc.wrapping_sub(4 * k)).is_some_and(moves_sp_to_fp))
}

/// The calls from `pc` (with `ra` and `sp` as the CPU or a saved thread
/// context has them) back to `thread_entry`, innermost first.
/// `function_start` says where the function holding an address begins,
/// when known; `read` reads a word of memory.
pub fn walk(
    pc: u32,
    ra: u32,
    sp: u32,
    thread_entry: Option<u32>,
    function_start: &dyn Fn(u32) -> Option<u32>,
    read: &mut dyn FnMut(u32) -> Option<u32>,
) -> Vec<Frame> {
    let mut frames = Vec::new();
    let mut frame = Frame { pc, sp, entry: None, stack_size: 0 };
    let mut ra = Some(ra);
    let mut previous_entry = None;
    while Some(frame.pc) != thread_entry && frames.len() < MAX_FRAMES {
        let guess = function_start(frame.pc);
        let found = scan_for_entry(&mut frame, guess, &mut ra, read)
            || if let (Some(_), Some(entry)) = (ra, guess) {
                frame.entry = Some(entry);
                frame.stack_size = 0;
                true
            } else {
                false
            };
        if !found {
            frame.entry = guess;
            frames.push(frame);
            break;
        }
        frames.push(frame);
        // With no thread entry (the CPU as it is now) no frame is it, even
        // where no function start is known for the frame's entry either.
        let in_thread_entry = frame.entry.is_some()
            && thread_entry.is_some()
            && (frame.entry == thread_entry
                || frame.entry.and_then(function_start) == thread_entry);
        if in_thread_entry || frame.entry == previous_entry {
            break;
        }
        // No caller, or none worth the name (a thread's first function
        // returns nowhere).
        let Some(caller) = ra.take().filter(|&ra| ra != 0) else { break };
        previous_entry = frame.entry;
        frame = Frame {
            pc: caller,
            sp: frame.sp.wrapping_add(frame.stack_size),
            entry: None,
            stack_size: 0,
        };
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn addiu_sp(imm: i16) -> u32 {
        (0x09 << 26) | (SP << 21) | (SP << 16) | (imm as u16 as u32)
    }
    const fn sw_ra(offset: u16) -> u32 {
        (0x2b << 26) | (SP << 21) | (RA << 16) | offset as u32
    }
    const JR_RA: u32 = (RA << 21) | 0x08;

    #[test]
    fn walks_out_of_a_leaf_through_a_framed_caller() {
        // 0x1000 outer: makes a 32-byte frame, saves ra at 16, calls inner.
        // 0x2000 inner: a leaf, right after another function's jr ra.
        let mut memory = std::collections::HashMap::new();
        memory.insert(0x1000, addiu_sp(-32));
        memory.insert(0x1004, sw_ra(16));
        memory.insert(0x1ff8, JR_RA);
        memory.insert(0x1ffc, 0);
        // outer's caller's return address, saved in outer's frame.
        memory.insert(0x7f00 + 16, 0x0000_0500);
        let mut read = |a: u32| Some(memory.get(&a).copied().unwrap_or(0));
        // In inner (no frame) at 0x2008, called from outer at 0x1010 (ra
        // 0x1018), sp 0x7f00 is outer's frame.
        let frames = walk(0x2008, 0x1018, 0x7f00, Some(0x0500), &|_| None, &mut read);
        assert_eq!(frames[0], Frame { pc: 0x2008, sp: 0x7f00, entry: Some(0x2000), stack_size: 0 });
        assert_eq!(
            frames[1],
            Frame { pc: 0x1018, sp: 0x7f00, entry: Some(0x1000), stack_size: 32 }
        );
        assert_eq!(frames.len(), 2, "outer returns to the thread's entry: {frames:?}");
    }

    #[test]
    fn walks_past_the_first_frame_with_no_thread_entry_or_function_starts() {
        // The same calls as above, walked from the CPU as it is now.
        let mut memory = std::collections::HashMap::new();
        memory.insert(0x1000, addiu_sp(-32));
        memory.insert(0x1004, sw_ra(16));
        memory.insert(0x1ff8, JR_RA);
        memory.insert(0x7f00 + 16, 0);
        let mut read = |a: u32| Some(memory.get(&a).copied().unwrap_or(0));
        let frames = walk(0x2008, 0x1018, 0x7f00, None, &|_| None, &mut read);
        let pcs: Vec<_> = frames.iter().map(|f| f.pc).collect();
        assert_eq!(pcs, [0x2008, 0x1018], "the caller is walked too");
    }

    #[test]
    fn a_zero_return_address_ends_the_walk() {
        let mut read = |_| Some(0);
        let frames = walk(0x2008, 0, 0x7f00, None, &|_| Some(0x2000), &mut read);
        assert_eq!(frames.len(), 1, "{frames:?}");
    }
}
