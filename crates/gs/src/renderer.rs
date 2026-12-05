//! The boundary between the GS front end and what works on local memory.
//!
//! The front end ([`crate::Gs`], [`crate::draw::DrawState`]) keeps the
//! registers, parses GIF packets and assembles primitives. Everything that
//! reads or writes the 4 MiB of local memory goes through a [`Renderer`]:
//! drawing a primitive, loading the CLUT, host↔local and local↔local
//! transfers, and reading memory for the display. [`CpuRenderer`] does it
//! all on the CPU and is the reference a GPU renderer is checked against
//! (see `docs/gpu-renderer.md`).

use crate::{
    display::{self, Frame, FrameSlot, Output},
    draw::Draw,
    memory::{Buffer, LocalMemory},
    texture::{Clut, Tap, Tex0},
    transfer::Transfers,
};

/// Works on local memory for the front end, in the order the GS would.
pub trait Renderer: std::fmt::Debug + Send {
    /// Draws a primitive. Returns `false` if it was skipped because it
    /// needs something not emulated yet.
    fn draw(&mut self, draw: &Draw) -> bool;

    /// The CLUT side of a `TEX0`/`TEX2` write: loads the CLUT from local
    /// memory if `CLD` asks for it.
    fn write_tex0(&mut self, tex0: Tex0, texclut: u64);

    /// Writes `BITBLTBUF`, `TRXPOS` or `TRXREG`.
    fn set_transfer_register(&mut self, register: u8, value: u64);

    /// Starts (or cancels) a transfer: a `TRXDIR` write.
    fn start_transfer(&mut self, direction: u64);

    /// Host data for the active host→local transfer (`HWREG` or a GIF
    /// IMAGE quadword).
    fn write_transfer(&mut self, bytes: &[u8]);

    /// Quadwords left in the active local→host transfer.
    fn download_qwords(&self) -> u32;

    /// The next quadword of the active local→host transfer, if one is
    /// active.
    fn read_download(&mut self) -> Option<u128>;

    /// No transfer in progress. Takes `&mut self` because a renderer
    /// working elsewhere (a thread) finishes what it was asked first.
    fn transfers_quiet(&mut self) -> bool;

    /// Local memory as it is after everything submitted so far. Takes
    /// `&mut self` because a renderer that keeps memory elsewhere (the
    /// GPU) brings its CPU copy up to date first.
    fn memory(&mut self) -> &LocalMemory;

    /// Mutable local memory, for the host (loading test images, restoring
    /// traces).
    fn memory_mut(&mut self) -> &mut LocalMemory;

    /// The displayed frame for the read circuit registers `output`, as
    /// [`display::output`] computes it from local memory after everything
    /// submitted so far. A renderer that keeps memory elsewhere need only
    /// bring up to date the [`Output::areas`].
    fn frame(&mut self, output: &Output) -> Option<Frame> {
        display::output(self.memory(), *output)
    }

    /// As [`Renderer::frame`], but the frame goes to `slot`, and a
    /// renderer working on another thread puts it there once it gets to
    /// this request instead of stopping the caller until then.
    fn present(&mut self, output: &Output, slot: &FrameSlot) {
        slot.put(self.frame(output));
    }

    /// A `CSR` reset: the CLUT and transfers start over, local memory keeps
    /// its contents.
    fn reset(&mut self);

    /// Everything the renderer holds, on the CPU (snapshots and copies).
    fn to_cpu(&mut self) -> CpuRenderer;

    /// Replaces everything the renderer holds with `state`: local memory,
    /// the CLUT and transfers (loading a save state). Work submitted
    /// before is finished or dropped first.
    fn restore(&mut self, state: CpuRenderer);
}

/// The software renderer: local memory, the CLUT and transfers on the
/// CPU, primitives drawn by the rasterizer in [`crate::draw`].
#[derive(Debug, Clone, Default)]
pub struct CpuRenderer {
    pub(crate) memory: LocalMemory,
    pub(crate) clut: Clut,
    pub(crate) transfers: Transfers,
    /// Scratch space for the per-column texture taps of a sprite.
    pub(crate) taps: Vec<Tap>,
}

// The taps are scratch space.
ps2_state::fields!(CpuRenderer { memory, clut, transfers });

impl CpuRenderer {
    /// `BITBLTBUF`, `TRXPOS` and `TRXREG` as last written (a renderer
    /// that keeps its own copy takes them over from a restored state).
    pub fn transfer_registers(&self) -> (u64, u64, u64) {
        self.transfers.registers()
    }

    /// No transfer in progress (without the `&mut` of
    /// [`Renderer::transfers_quiet`]).
    pub fn quiet(&self) -> bool {
        self.transfers.quiet()
    }

    /// The pixels a `TEX0`/`TEX2` write with this `TEXCLUT` would load the
    /// CLUT from: the buffer and the rectangle (x, y, columns, rows), or
    /// `None` if it loads nothing.
    pub fn clut_load_region(
        &self,
        tex0: Tex0,
        texclut: u64,
    ) -> Option<(Buffer, u32, u32, u32, u32)> {
        self.clut.load_region(tex0, texclut)
    }

    /// The expanded palette of indexed texture `tex0` with `texa`, and a
    /// number that changes whenever the palette does.
    pub fn palette(&mut self, tex0: Tex0, texa: u64) -> (u64, &[u32; 256]) {
        self.clut.palette(tex0, texa)
    }

    /// Takes data of the active host→local transfer as
    /// [`Renderer::write_transfer`] does, without writing the pixels: for a
    /// renderer that writes them elsewhere (and treats this copy of those
    /// pages as stale) but needs the transfer's position.
    pub fn skip_transfer(&mut self, bytes: &[u8]) {
        self.transfers.skip(bytes);
    }
}

impl Renderer for CpuRenderer {
    fn draw(&mut self, draw: &Draw) -> bool {
        crate::draw::rasterize(self, draw)
    }

    fn write_tex0(&mut self, tex0: Tex0, texclut: u64) {
        self.clut.write_tex0(tex0, texclut, &self.memory);
    }

    fn set_transfer_register(&mut self, register: u8, value: u64) {
        use crate::draw::reg;
        match register {
            reg::BITBLTBUF => self.transfers.set_bitbltbuf(value),
            reg::TRXPOS => self.transfers.set_trxpos(value),
            reg::TRXREG => self.transfers.set_trxreg(value),
            _ => unreachable!("not a transfer register: {register:#x}"),
        }
    }

    fn start_transfer(&mut self, direction: u64) {
        self.transfers.start(direction, &mut self.memory);
    }

    fn write_transfer(&mut self, bytes: &[u8]) {
        self.transfers.write(bytes, &mut self.memory);
    }

    fn download_qwords(&self) -> u32 {
        self.transfers.download_qwords()
    }

    fn read_download(&mut self) -> Option<u128> {
        self.transfers.read_qword(&self.memory)
    }

    fn transfers_quiet(&mut self) -> bool {
        self.transfers.quiet()
    }

    fn memory(&mut self) -> &LocalMemory {
        &self.memory
    }

    fn memory_mut(&mut self) -> &mut LocalMemory {
        &mut self.memory
    }

    fn reset(&mut self) {
        let memory = std::mem::take(&mut self.memory);
        *self = Self { memory, ..Self::default() };
    }

    fn to_cpu(&mut self) -> CpuRenderer {
        self.clone()
    }

    fn restore(&mut self, mut state: CpuRenderer) {
        state.clut.follow(&self.clut);
        state.taps = std::mem::take(&mut self.taps);
        *self = state;
    }
}
