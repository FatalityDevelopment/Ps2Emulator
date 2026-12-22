//! [`Graphics`]: VU1, its memory and the GS front end, the part of the
//! console that VIF1, the GIF and VU0's `CMSAR1` feed; and
//! [`GraphicsPort`], through which the EE side works on it, inline or on
//! a thread of its own.
//!
//! In 3D gameplay VU1 microprograms and the GS front end take about half
//! of the emulation thread's time (SOCOM II, Dec 2026), and the EE needs
//! almost none of their results at once. Like PCSX2's MTVU and PX86's VU1
//! thread, they can therefore run beside the EE. Unlike those, the results
//! are exactly the ones of running them inline:
//!
//! - Everything that changes graphics state is an [`Op`], applied in the
//!   order the EE side asked for it: VIF1's writes to VU1 memory,
//!   microprogram starts, GIF data of every path, GS register writes,
//!   vertical blank, frame requests.
//! - Anything that reads graphics state (GS registers, local→host
//!   transfers, VU1 memory from the EE, save states, debuggers) first has
//!   the ops before it applied: [`GraphicsPort::get`] waits for the
//!   worker and brings the state home.
//! - The GS interrupt is the one result the EE needs at once. Whether GIF
//!   data can raise it depends only on `IMR`, which the port follows
//!   ([`InterruptMask`]): while `SIGNAL` and `FINISH` are masked (SOCOM
//!   II's gameplay) nothing waits; otherwise the EE waits after each GIF
//!   write, as inline.
//! - VIF1 stays on the EE side: its stalls, interrupts and registers are
//!   seen by the EE at once, and it only ever writes VU1 memory (fields an
//!   unpack masks are left out of the write, see [`VuWrites`]).
//!
//! The worker owns the [`Graphics`] while it has ops to apply; the EE
//! side gets it back when it needs to look (the scheme of
//! [`ps2_gs::threaded`]). With no worker, ops are applied as they come.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc::{Receiver, SyncSender, sync_channel},
};
use std::{thread::JoinHandle, time::Duration};

use ps2_gs::{FrameSlot, GifPath, Gs, InterruptMask};
use ps2_vu::{MICRO_BUDGET, Vu, VuMemory, VuOutput, VuWrites};

/// Ops collected before they are sent to the worker.
const BATCH: usize = 1024;
/// Batches the worker may have waiting before the EE side waits for it:
/// a worker slower than the EE must slow it down, not fill memory.
const QUEUED_BATCHES: usize = 512;
/// Batches queued below which a microprogram is sent at once
/// ([`GraphicsPort::start_microprogram`]).
const SHORT_QUEUE: usize = 4;
/// Frames emulation may run ahead of the frames presented, with a worker
/// ([`GraphicsPort::present`]).
pub const FIELDS_IN_FLIGHT: u64 = 2;
/// VU1 memory sizes ([`VuMemory::vu1`]).
const VU1_DATA_QWORDS: usize = 1024;
const VU1_MICRO_BYTES: usize = 16 * 1024;

/// VU1, its memory and the GS front end (see the module documentation).
#[derive(Debug)]
pub struct Graphics {
    /// Graphics Synthesizer.
    pub gs: Gs,
    /// VU1 (micro mode).
    pub vu1: Vu,
    /// VU1 micro and data memory.
    pub vu1_memory: VuMemory,
    /// Scratch buffer for VU1 outputs.
    output: Vec<VuOutput>,
}

impl Default for Graphics {
    fn default() -> Self {
        Self {
            gs: Gs::default(),
            vu1: Vu::default(),
            vu1_memory: VuMemory::vu1(),
            output: Vec::new(),
        }
    }
}

/// One change to graphics state, in the order the EE side made it.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// VIF1 writes fields of a VU1 data quadword ([`VuWrites::write_fields`]).
    Fields {
        index: u16,
        fields: u8,
        words: [u32; 4],
    },
    /// VIF1 `MPG` writes a word of VU1 micro memory.
    MicroWord {
        addr: u16,
        word: u32,
    },
    /// GIF data (PATH2 from VIF1 `DIRECT`, PATH3 from the GIF channel or
    /// FIFO).
    Gif(GifPath, u128),
    /// A VU1 microprogram starts (VIF1 `MSCAL`/`MSCNT`, VU0 `CMSAR1`)
    /// with VIF1's `TOP`/`ITOP` as they were then.
    Microprogram {
        pc: Option<u32>,
        top: u32,
        itop: u32,
    },
    /// VU0 `FBRST` resets VU1.
    ResetVu1,
    GsWrite64(u32, u64),
    GsWrite32(u32, u32),
    /// `GIF_CTRL.RST` drops partly received packets.
    ResetGif,
    VblankStart,
    VblankEnd,
    /// The displayed frame, for [`GraphicsPort::presented_after`].
    Present,
}

impl Graphics {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Fields { index, fields, words } => {
                self.vu1_memory.write_fields(usize::from(index), words, fields);
            }
            Op::MicroWord { addr, word } => {
                VuWrites::write_micro_word(&mut self.vu1_memory, usize::from(addr), word);
            }
            Op::Gif(path, qword) => self.gs.write_gif(path, qword),
            Op::Microprogram { pc, top, itop } => self.run_microprogram(pc, top, itop),
            Op::ResetVu1 => self.vu1 = Vu::default(),
            Op::GsWrite64(offset, value) => self.gs.write64(offset, value),
            Op::GsWrite32(offset, value) => self.gs.write32(offset, value),
            Op::ResetGif => self.gs.reset_gif(),
            Op::VblankStart => {
                self.gs.vblank_start();
            }
            Op::VblankEnd => self.gs.vblank_end(),
            Op::Present => self.gs.present(),
        }
    }

    /// Applies `ops` in order.
    fn apply_all(&mut self, ops: &[Op]) {
        let mut rest = ops;
        while let Some((&op, after)) = rest.split_first() {
            let Op::Gif(path, _) = op else {
                self.apply(op);
                rest = after;
                continue;
            };
            // GIF data comes in runs.
            let gif = |op: &Op| match op {
                Op::Gif(other, qword) if *other == path => Some(*qword),
                _ => None,
            };
            let run = rest.iter().position(|op| gif(op).is_none()).unwrap_or(rest.len());
            self.gs.write_gif_run(path, rest[..run].iter().filter_map(gif), false);
            rest = &rest[run..];
        }
    }

    /// Runs a VU1 microprogram to its end (VUs run ahead of the EE, as
    /// PCSX2's instant VU1 does). `XGKICK` sends packets from VU1 memory
    /// to the GIF as PATH1.
    fn run_microprogram(&mut self, pc: Option<u32>, top: u32, itop: u32) {
        let Self { gs, vu1, vu1_memory, output } = self;
        vu1.top = top;
        vu1.itop = itop;
        vu1.start(pc);
        let mut budget = MICRO_BUDGET;
        // Each XGKICK's packet is read when it is due, before the program
        // builds the next one over it.
        while vu1.running() && budget > 0 {
            budget -= vu1.run_kicking(vu1_memory, budget, output, |memory, addr| {
                xgkick(gs, memory, addr);
            });
        }
    }
}

/// `XGKICK`: streams one GIF packet from VU1 data memory at quadword
/// `addr` (wrapping) until its `EOP` tag's data ends.
fn xgkick(gs: &mut Gs, memory: &VuMemory, addr: u32) {
    let qwords = (0..memory.data_qwords()).map(|n| {
        let [x, y, z, w] = memory.read_qword(addr as usize + n).map(u128::from);
        x | y << 32 | z << 64 | w << 96
    });
    gs.write_gif_run(GifPath::Path1, qwords, true);
}

/// What the EE side sends the worker.
enum Message {
    /// The graphics state, to work on until it is asked back.
    Take(Box<Graphics>),
    Run(Vec<Op>),
    /// Send the graphics state home.
    Return,
}

/// The worker thread and its channels.
struct Worker {
    work: SyncSender<Message>,
    back: Receiver<Box<Graphics>>,
    /// Emptied op vectors coming back to be filled again: a batch is
    /// 32 KiB, and allocating and freeing one per batch on two threads
    /// cost a few percent of each.
    spare: Receiver<Vec<Op>>,
    /// Batches sent and not yet applied.
    queued: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start() -> Self {
        let (work, messages) = sync_channel::<Message>(QUEUED_BATCHES);
        let (send_back, back) = sync_channel(1);
        let (send_spare, spare) = sync_channel(QUEUED_BATCHES);
        let queued = Arc::new(AtomicUsize::new(0));
        let applied = queued.clone();
        let thread = std::thread::Builder::new()
            .name("vu1-gs".into())
            .spawn(move || {
                let mut graphics: Option<Box<Graphics>> = None;
                for message in messages {
                    match message {
                        Message::Take(taken) => graphics = Some(taken),
                        Message::Run(mut ops) => {
                            let graphics = graphics.as_mut().expect("the worker has the state");
                            graphics.apply_all(&ops);
                            ops.clear();
                            applied.fetch_sub(1, Ordering::Release);
                            // Dropped instead if the EE side has enough.
                            let _ = send_spare.try_send(ops);
                        }
                        Message::Return => {
                            let graphics = graphics.take().expect("the worker has the state");
                            if send_back.send(graphics).is_err() {
                                return;
                            }
                        }
                    }
                }
            })
            .expect("a thread for VU1 and the GS");
        Self { work, back, spare, queued, thread: Some(thread) }
    }
}

/// The EE side's way to [`Graphics`] (see the module documentation).
pub struct GraphicsPort {
    /// The state while it is home: always, without a worker.
    home: Option<Box<Graphics>>,
    /// Ops not sent to the worker yet.
    ops: Vec<Op>,
    worker: Option<Worker>,
    /// The GS's `IMR` after the ops so far.
    mask: InterruptMask,
    /// GIF data went in while it could raise the GS interrupt, and the
    /// interrupt was not taken since: [`GraphicsPort::take_gs_interrupt`]
    /// must look.
    interrupt_due: bool,
    /// Where the GS puts presented frames.
    frames: FrameSlot,
    /// The number the last frame asked for will have there.
    asked: u64,
}

impl std::fmt::Debug for GraphicsPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphicsPort")
            .field("home", &self.home)
            .field("pending", &self.ops.len())
            .field("threaded", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for GraphicsPort {
    fn default() -> Self {
        Self::new(Graphics::default())
    }
}

impl GraphicsPort {
    /// `graphics`, worked on inline.
    pub fn new(graphics: Graphics) -> Self {
        let (mask, frames) = (graphics.gs.interrupt_mask(), graphics.gs.frame_slot());
        Self {
            home: Some(Box::new(graphics)),
            ops: Vec::new(),
            worker: None,
            mask,
            interrupt_due: false,
            asked: frames.number(),
            frames,
        }
    }

    /// Works on the graphics state on a thread of its own (`true`) or
    /// inline. Results are the same either way.
    ///
    /// # Panics
    ///
    /// If the system cannot start a thread.
    pub fn set_threaded(&mut self, threaded: bool) {
        if threaded == self.worker.is_some() {
            return;
        }
        self.get();
        if threaded {
            self.worker = Some(Worker::start());
        } else {
            // Dropping the channel ends the worker (it has nothing).
            if let Some(mut worker) = self.worker.take() {
                drop(worker.work);
                if let Some(thread) = worker.thread.take() {
                    let _ = thread.join();
                }
            }
        }
    }

    /// The graphics state with every op so far applied: waits for the
    /// worker if it has some.
    pub fn get(&mut self) -> &mut Graphics {
        if self.home.is_none() {
            if !self.ops.is_empty() {
                self.send();
            }
            self.tell(Message::Return);
            let worker = self.worker.as_ref().expect("away only with a worker");
            match worker.back.recv() {
                Ok(graphics) => self.home = Some(graphics),
                Err(_) => self.worker_failed(),
            }
        }
        let graphics = self.home.as_mut().expect("just brought home");
        for op in self.ops.drain(..) {
            graphics.apply(op);
        }
        // Every pending raise has happened: the flag is in the GS now.
        self.interrupt_due = false;
        graphics
    }

    /// Takes the GS interrupt raised by the GIF data so far, like
    /// [`Gs::take_interrupt`]. Waits for the worker only if `IMR` let GIF
    /// data raise it since it was last taken.
    pub fn take_gs_interrupt(&mut self) -> bool {
        if self.worker.is_some() && !self.interrupt_due {
            return false;
        }
        self.get().gs.take_interrupt()
    }

    /// GIF data for the GS.
    pub fn write_gif(&mut self, path: GifPath, qword: u128) {
        self.push(Op::Gif(path, qword));
        self.note_gif();
    }

    /// GIF data for the GS: the whole quadwords of `bytes`, as
    /// [`GraphicsPort::write_gif`] for each, but queued together.
    pub fn write_gif_block(&mut self, path: GifPath, bytes: &[u8]) {
        let quad = |bytes: &[u8]| u128::from_le_bytes(bytes.try_into().expect("16 bytes"));
        if self.worker.is_none() {
            for qword in bytes.chunks_exact(16) {
                self.write_gif(path, quad(qword));
            }
            return;
        }
        let mut rest = bytes;
        while !rest.is_empty() {
            let room = 16 * BATCH.saturating_sub(self.ops.len()).max(1);
            let (now, later) = rest.split_at(room.min(rest.len()));
            self.ops.extend(now.chunks_exact(16).map(|qword| Op::Gif(path, quad(qword))));
            if self.ops.len() >= BATCH {
                self.send();
            }
            rest = later;
        }
        self.note_gif();
    }

    /// Starts a VU1 microprogram at `pc` (`None`: where VU1 stopped) with
    /// VIF1's `TOP`/`ITOP`.
    pub fn start_microprogram(&mut self, pc: Option<u32>, top: u32, itop: u32) {
        self.push(Op::Microprogram { pc, top, itop });
        self.note_gif();
        // A program is a lot of work: a worker with little to do starts on
        // it at once. One with a queue gets it in a full batch: a batch per
        // program would fill the queue within a frame, holding the EE back
        // from the next.
        if self.worker.as_ref().is_some_and(|w| w.queued.load(Ordering::Acquire) < SHORT_QUEUE) {
            self.send_now();
        }
    }

    /// VU0's `FBRST` resets VU1.
    pub fn reset_vu1(&mut self) {
        self.push(Op::ResetVu1);
    }

    /// Writes a 64-bit GS privileged register.
    pub fn gs_write64(&mut self, offset: u32, value: u64) {
        self.mask.write64(offset, value);
        self.push(Op::GsWrite64(offset, value));
    }

    /// Writes one 32-bit half of a GS privileged register.
    pub fn gs_write32(&mut self, offset: u32, value: u32) {
        self.mask.write32(offset, value);
        self.push(Op::GsWrite32(offset, value));
    }

    /// `GIF_CTRL.RST`.
    pub fn reset_gif(&mut self) {
        self.push(Op::ResetGif);
    }

    /// Enters vertical blank. Returns `true` if the GS interrupt fires
    /// ([`Gs::vblank_start`]).
    pub fn vblank_start(&mut self) -> bool {
        if self.worker.is_none() {
            return self.get().gs.vblank_start();
        }
        self.push(Op::VblankStart);
        self.mask.vsync()
    }

    /// Leaves vertical blank.
    pub fn vblank_end(&mut self) {
        self.mask.vblank_end();
        self.push(Op::VblankEnd);
    }

    /// Asks for the displayed frame without waiting ([`Gs::present`]);
    /// [`GraphicsPort::presented_after`] has it once it is ready.
    ///
    /// With a worker, emulation runs at most [`FIELDS_IN_FLIGHT`] frames
    /// ahead of the frames presented: this waits until the one that many
    /// requests back is out. The queues between the threads can hold far
    /// more, which would show the player frames from long ago.
    pub fn present(&mut self) {
        self.push(Op::Present);
        self.send_now();
        self.asked += 1;
        let wanted = self.asked.saturating_sub(FIELDS_IN_FLIGHT);
        while self.worker.is_some() && !self.frames.wait_for(wanted, Duration::from_millis(100)) {
            if self
                .worker
                .as_ref()
                .and_then(|w| w.thread.as_ref())
                .is_none_or(JoinHandle::is_finished)
            {
                self.worker_failed();
            }
        }
    }

    /// The latest frame [`GraphicsPort::present`] asked for that is ready,
    /// if its number is above `seen` ([`Gs::presented_after`]).
    pub fn presented_after(&self, seen: u64) -> Option<(u64, Option<ps2_gs::Frame>)> {
        self.frames.after(seen)
    }

    /// Where VIF1's writes to VU1 memory go.
    pub(crate) fn vu1_writes(&mut self) -> Vu1Writes<'_> {
        Vu1Writes(self)
    }

    /// Nothing is with the worker or waiting to go to it.
    #[cfg(test)]
    pub(crate) fn is_home(&self) -> bool {
        self.home.is_some() && self.ops.is_empty()
    }

    /// `CSR` without its event bits, which GIF data still queued may set:
    /// known without waiting for the worker.
    pub fn csr_without_events(&self) -> u64 {
        self.mask.csr_without_events()
    }

    /// After the GS was replaced (a loaded state): follows its `IMR` and
    /// frames again.
    pub(crate) fn resync(&mut self) {
        let gs = &self.get().gs;
        let (mask, frames) = (gs.interrupt_mask(), gs.frame_slot());
        self.asked = frames.number();
        (self.mask, self.frames) = (mask, frames);
    }

    /// GIF data may follow (a write, or a microprogram's kicks): with the
    /// GS interrupt unmasked, the next take must look.
    fn note_gif(&mut self) {
        if self.mask.gif_events() {
            self.interrupt_due = true;
        }
    }

    #[inline]
    fn push(&mut self, op: Op) {
        match (&mut self.home, &self.worker) {
            (Some(graphics), None) => graphics.apply(op),
            _ => {
                self.ops.push(op);
                if self.ops.len() >= BATCH {
                    self.send();
                }
            }
        }
    }

    /// Sends what is queued, if anything, with a worker.
    fn send_now(&mut self) {
        if self.worker.is_some() && !self.ops.is_empty() {
            self.send();
        }
    }

    /// Sends the queued ops (and the state, if it is home) to the worker.
    fn send(&mut self) {
        if let Some(graphics) = self.home.take() {
            self.tell(Message::Take(graphics));
        }
        let spare = self.worker.as_ref().and_then(|worker| worker.spare.try_recv().ok());
        let ops =
            std::mem::replace(&mut self.ops, spare.unwrap_or_else(|| Vec::with_capacity(BATCH)));
        if let Some(worker) = &self.worker {
            worker.queued.fetch_add(1, Ordering::Release);
        }
        self.tell(Message::Run(ops));
    }

    fn tell(&mut self, message: Message) {
        let worker = self.worker.as_ref().expect("only sent with a worker");
        if worker.work.send(message).is_err() {
            self.worker_failed();
        }
    }

    /// The worker is gone, which only a panic does: pass it on.
    fn worker_failed(&mut self) -> ! {
        match self.worker.as_mut().and_then(|w| w.thread.take()).map(JoinHandle::join) {
            Some(Err(panic)) => std::panic::resume_unwind(panic),
            _ => panic!("the VU1/GS thread stopped"),
        }
    }
}

impl Drop for GraphicsPort {
    /// Stops the worker after it has applied what it was sent.
    fn drop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            drop(worker.work);
            if let Some(thread) = worker.thread.take() {
                // A panic there was or will be reported where its result
                // was needed.
                let _ = thread.join();
            }
        }
    }
}

/// VIF1's writes to VU1 memory, as ops.
pub(crate) struct Vu1Writes<'a>(&'a mut GraphicsPort);

impl VuWrites for Vu1Writes<'_> {
    fn data_qwords(&self) -> usize {
        VU1_DATA_QWORDS
    }

    fn micro_bytes(&self) -> usize {
        VU1_MICRO_BYTES
    }

    #[inline]
    fn write_fields(&mut self, index: usize, words: [u32; 4], fields: u8) {
        let index = (index & (VU1_DATA_QWORDS - 1)) as u16;
        self.0.push(Op::Fields { index, fields, words });
    }

    fn write_micro_word(&mut self, addr: usize, word: u32) {
        let addr = (addr & (VU1_MICRO_BYTES - 1)) as u16;
        self.0.push(Op::MicroWord { addr, word });
    }
}
