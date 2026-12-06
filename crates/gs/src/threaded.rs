//! [`ThreadedRenderer`]: any [`Renderer`] working on a thread of its own.
//!
//! Everything the front end asks of a renderer without needing an answer
//! (drawing, CLUT loads, transfer registers, host→local data and frames
//! for [`Renderer::present`]) is queued
//! and done by a worker thread, in the order it was asked for, while the
//! caller's thread goes on emulating. What needs an answer (local memory,
//! local→host data, a copy of the renderer) first waits for the queue to
//! be worked off, so every result is exactly what the wrapped renderer
//! gives when called directly.
//!
//! The wrapped renderer is owned by one thread at a time and moves between
//! them through channels:
//!
//! - *Away*: the worker has it and runs the batches of commands it is
//!   sent.
//! - *Home*: the caller has it. Commands are still collected into a batch;
//!   when the batch is full the renderer is sent away with it. A request
//!   that needs an answer runs the batch here and then calls the renderer
//!   directly.
//!
//! While a local→host transfer is active the renderer stays home and
//! everything runs directly: its data is read a quadword at a time
//! through `&self` methods, between which nothing may be pending.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;

use crate::{
    display::{Frame, FrameSlot, Output},
    draw::Draw,
    memory::LocalMemory,
    renderer::{CpuRenderer, Renderer},
    texture::Tex0,
};

/// Commands collected before they are sent to the worker.
const BATCH: usize = 256;
/// Batches the worker may have waiting before the caller waits for it: a
/// renderer slower than the emulation must slow it down, not fill memory.
const QUEUED_BATCHES: usize = 512;

/// One request that needs no answer.
#[derive(Debug, Clone, Copy)]
enum Command {
    /// The next of the batch's primitives.
    Draw,
    Tex0(Tex0, u64),
    TransferRegister(u8, u64),
    StartTransfer(u64),
    /// Host→local data: the next bytes of the batch's data.
    Transfer(usize),
    /// The displayed frame, for the batch's next slot.
    Present(Output),
}

/// Commands in order, with the primitives they draw, the data of their
/// transfers and where presented frames go (kept apart so a command stays
/// small).
#[derive(Debug, Default)]
struct Batch {
    commands: Vec<Command>,
    draws: Vec<Draw>,
    data: Vec<u8>,
    slots: Vec<FrameSlot>,
}

impl Batch {
    /// Empties the batch, keeping its memory.
    fn clear(&mut self) {
        self.commands.clear();
        self.draws.clear();
        self.data.clear();
        self.slots.clear();
    }

    fn run(&self, renderer: &mut dyn Renderer) {
        let mut data = &self.data[..];
        let mut draws = self.draws.iter();
        let mut slots = self.slots.iter();
        for command in &self.commands {
            match *command {
                Command::Draw => {
                    renderer.draw(draws.next().expect("a primitive per draw command"));
                }
                Command::Tex0(tex0, texclut) => renderer.write_tex0(tex0, texclut),
                Command::TransferRegister(register, value) => {
                    renderer.set_transfer_register(register, value);
                }
                Command::StartTransfer(direction) => renderer.start_transfer(direction),
                Command::Transfer(len) => {
                    let (bytes, rest) = data.split_at(len);
                    renderer.write_transfer(bytes);
                    data = rest;
                }
                Command::Present(output) => {
                    let slot = slots.next().expect("a slot per present command");
                    renderer.present(&output, slot);
                }
            }
        }
    }
}

/// What the caller sends the worker.
enum Message {
    /// The renderer, to work with until it is asked back.
    Take(Box<dyn Renderer>),
    Run(Batch),
    /// Send the renderer home.
    Return,
}

/// A [`Renderer`] that does its work on another thread (see the module
/// documentation).
///
/// One difference from the wrapped renderer: [`Renderer::draw`] always
/// answers `true`, since the primitive is drawn later, so primitives the
/// renderer skips are not counted as skipped by the front end.
pub struct ThreadedRenderer {
    /// The renderer while it is home.
    home: Option<Box<dyn Renderer>>,
    /// Commands not yet sent or run.
    batch: Batch,
    /// To the worker; `None` only while dropping.
    work: Option<SyncSender<Message>>,
    /// The renderer coming home.
    back: Receiver<Box<dyn Renderer>>,
    /// Batches the worker ran, emptied, to be filled again (allocating and
    /// freeing them on two threads cost a few percent of each).
    spare: Receiver<Batch>,
    worker: Option<JoinHandle<()>>,
    /// A local→host transfer is active (see the module documentation).
    downloading: bool,
}

impl std::fmt::Debug for ThreadedRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadedRenderer")
            .field("home", &self.home)
            .field("pending", &self.batch.commands.len())
            .field("downloading", &self.downloading)
            .finish_non_exhaustive()
    }
}

impl ThreadedRenderer {
    /// `renderer` with a worker thread to do its work.
    ///
    /// # Panics
    ///
    /// If the system cannot start a thread.
    pub fn new(renderer: Box<dyn Renderer>) -> Self {
        let (work, messages) = sync_channel::<Message>(QUEUED_BATCHES);
        let (send_back, back) = sync_channel(1);
        let (send_spare, spare) = sync_channel(QUEUED_BATCHES);
        let worker = std::thread::Builder::new()
            .name("gs".into())
            .spawn(move || {
                let mut renderer: Option<Box<dyn Renderer>> = None;
                for message in messages {
                    match message {
                        Message::Take(taken) => renderer = Some(taken),
                        Message::Run(mut batch) => {
                            batch.run(
                                &mut **renderer.as_mut().expect("the worker has the renderer"),
                            );
                            batch.clear();
                            // Dropped instead if the caller has enough.
                            let _ = send_spare.try_send(batch);
                        }
                        Message::Return => {
                            let renderer = renderer.take().expect("the worker has the renderer");
                            if send_back.send(renderer).is_err() {
                                return;
                            }
                        }
                    }
                }
            })
            .expect("a thread for the GS renderer");
        let downloading = renderer.download_qwords() > 0;
        Self {
            home: Some(renderer),
            batch: Batch::default(),
            work: Some(work),
            back,
            spare,
            worker: Some(worker),
            downloading,
        }
    }

    /// Queues a command, sending the batch (and the renderer, if it is
    /// home) to the worker when it is full.
    fn queue(&mut self, command: Command) {
        self.batch.commands.push(command);
        if self.batch.commands.len() >= BATCH {
            self.send();
        }
    }

    /// Sends the batch to the worker.
    fn send(&mut self) {
        if let Some(renderer) = self.home.take() {
            self.tell(Message::Take(renderer));
        }
        let spare = self.spare.try_recv().unwrap_or_default();
        let batch = std::mem::replace(&mut self.batch, spare);
        self.tell(Message::Run(batch));
    }

    fn tell(&mut self, message: Message) {
        let work = self.work.as_ref().expect("the channel lives as long as the renderer");
        if work.send(message).is_err() {
            self.worker_failed();
        }
    }

    /// The worker is gone, which only a panic of the renderer does: pass
    /// it on.
    fn worker_failed(&mut self) -> ! {
        match self.worker.take().map(JoinHandle::join) {
            Some(Err(panic)) => std::panic::resume_unwind(panic),
            _ => panic!("the GS renderer's thread stopped"),
        }
    }

    /// The renderer, home and with every command carried out.
    fn settled(&mut self) -> &mut dyn Renderer {
        if self.home.is_none() {
            if !self.batch.commands.is_empty() {
                self.send();
            }
            self.tell(Message::Return);
            match self.back.recv() {
                Ok(renderer) => self.home = Some(renderer),
                Err(_) => self.worker_failed(),
            }
        }
        let renderer = &mut **self.home.as_mut().expect("just brought home");
        if !self.batch.commands.is_empty() {
            self.batch.run(renderer);
            self.batch.clear();
        }
        renderer
    }
}

impl Renderer for ThreadedRenderer {
    fn draw(&mut self, draw: &Draw) -> bool {
        if self.downloading {
            return self.settled().draw(draw);
        }
        self.batch.draws.push(*draw);
        self.queue(Command::Draw);
        true
    }

    fn write_tex0(&mut self, tex0: Tex0, texclut: u64) {
        if self.downloading {
            return self.settled().write_tex0(tex0, texclut);
        }
        self.queue(Command::Tex0(tex0, texclut));
    }

    fn set_transfer_register(&mut self, register: u8, value: u64) {
        if self.downloading {
            return self.settled().set_transfer_register(register, value);
        }
        self.queue(Command::TransferRegister(register, value));
    }

    fn start_transfer(&mut self, direction: u64) {
        if self.downloading || direction & 3 == 1 {
            // A local→host transfer starts or ends here.
            let renderer = self.settled();
            renderer.start_transfer(direction);
            self.downloading = renderer.download_qwords() > 0;
            return;
        }
        self.queue(Command::StartTransfer(direction));
    }

    fn write_transfer(&mut self, bytes: &[u8]) {
        if self.downloading {
            return self.settled().write_transfer(bytes);
        }
        self.batch.data.extend_from_slice(bytes);
        // Data arrives a quadword at a time: one command for a run of it.
        if let Some(Command::Transfer(len)) = self.batch.commands.last_mut() {
            *len += bytes.len();
        } else {
            self.queue(Command::Transfer(bytes.len()));
        }
    }

    fn download_qwords(&self) -> u32 {
        if !self.downloading {
            // Only a transfer started while home leaves any.
            return 0;
        }
        self.home.as_ref().expect("home while a local→host transfer is active").download_qwords()
    }

    fn read_download(&mut self) -> Option<u128> {
        let renderer = self.settled();
        let qword = renderer.read_download();
        self.downloading = renderer.download_qwords() > 0;
        qword
    }

    fn transfers_quiet(&mut self) -> bool {
        self.settled().transfers_quiet()
    }

    fn frame(&mut self, output: &Output) -> Option<Frame> {
        self.settled().frame(output)
    }

    fn present(&mut self, output: &Output, slot: &FrameSlot) {
        if self.downloading {
            return self.settled().present(output, slot);
        }
        self.batch.slots.push(slot.clone());
        self.queue(Command::Present(*output));
        // Sent now, so the frame does not wait for a full batch.
        if !self.batch.commands.is_empty() {
            self.send();
        }
    }

    fn memory(&mut self) -> &LocalMemory {
        self.settled().memory()
    }

    fn memory_mut(&mut self) -> &mut LocalMemory {
        self.settled().memory_mut()
    }

    fn reset(&mut self) {
        self.settled().reset();
        self.downloading = false;
    }

    fn to_cpu(&mut self) -> CpuRenderer {
        self.settled().to_cpu()
    }

    fn restore(&mut self, state: CpuRenderer) {
        let renderer = self.settled();
        renderer.restore(state);
        self.downloading = renderer.download_qwords() > 0;
    }
}

impl Drop for ThreadedRenderer {
    /// Stops the worker, after it has done what it was sent (commands not
    /// sent yet are dropped with the renderer).
    fn drop(&mut self) {
        self.work = None;
        if let Some(worker) = self.worker.take() {
            // A panic of the renderer was or will be reported where its
            // result was needed.
            let _ = worker.join();
        }
    }
}
