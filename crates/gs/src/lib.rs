//! Graphics Synthesizer (GS).
//!
//! - Privileged registers at `0x1200_0000` (display configuration, `CSR`,
//!   `IMR`) and the vsync behaviour software synchronises on.
//! - GIF packets ([`Gs::write_gif`]) and general-purpose register writes
//!   ([`Gs::write_register`]) driving a reference software rasterizer into
//!   4 MiB of swizzled local memory (see [`draw`] for what is covered).
//! - Host→local image transfers and display capture ([`Gs::frame`],
//!   [`Gs::present`]).

pub mod display;
pub mod draw;
mod gif;
pub mod memory;
mod pixel;
pub mod renderer;
use renderer::{CpuRenderer, Renderer};
pub mod texture;
pub mod threaded;
pub mod trace;
mod transfer;

pub use display::{Frame, FrameSlot};
pub use memory::LocalMemory;
pub use trace::{Input, Trace};
pub use transfer::Transfers;

use draw::DrawState;
use gif::{Gif, GifOutput};

/// Base physical address of the privileged registers.
pub const GS_BASE: u32 = 0x1200_0000;
/// End of the privileged register window.
pub const GS_END: u32 = 0x1200_2000;

/// Display timing in EE cycles (EE clock: 294.912 MHz).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoTiming {
    /// One field (half an interlaced frame).
    pub field_cycles: u64,
    /// Portion of the field spent in vertical blank.
    pub vblank_cycles: u64,
}

impl VideoTiming {
    /// NTSC: 59.94 fields/s, ~22.5 blanked lines of 262.5.
    pub const NTSC: Self = Self { field_cycles: 4_920_115, vblank_cycles: 421_718 };
    /// PAL: 50 fields/s, ~25 blanked lines of 312.5.
    pub const PAL: Self = Self { field_cycles: 5_898_240, vblank_cycles: 471_859 };
}

/// Register offsets from [`GS_BASE`].
pub mod reg {
    /// Display mode (`PMODE`); display registers continue every 0x10 up to `BGCOLOR`.
    pub const PMODE: u32 = 0x0000;
    /// Last display register (`BGCOLOR`).
    pub const BGCOLOR: u32 = 0x00e0;
    /// Control/status.
    pub const CSR: u32 = 0x1000;
    /// Interrupt mask.
    pub const IMR: u32 = 0x1010;
    /// Host-local transfer direction.
    pub const BUSDIR: u32 = 0x1040;
    /// Signal/label ids.
    pub const SIGLBLID: u32 = 0x1080;
}

/// `CSR` bits.
mod csr {
    pub(super) const SIGNAL: u64 = 1 << 0;
    pub(super) const FINISH: u64 = 1 << 1;
    pub(super) const VSINT: u64 = 1 << 3;
    /// SIGNAL, FINISH, HSINT, VSINT, EDWINT: write 1 to clear.
    pub(super) const EVENTS: u64 = 0x1f;
    pub(super) const RESET: u64 = 1 << 9;
    pub(super) const FIELD: u64 = 1 << 13;
    /// FIFO empty, revision 0x1b, id 0x55.
    pub(super) const CONSTANT: u64 = (1 << 14) | (0x1b << 16) | (0x55 << 24);
}

/// `IMR` bits masking interrupts.
const IMR_SIGMSK: u64 = 1 << 8;
const IMR_FINISHMSK: u64 = 1 << 9;
const IMR_VSMSK: u64 = 1 << 11;
/// Display register indices (offset / 0x10).
const PMODE_INDEX: usize = 0;
const SMODE2_INDEX: usize = 2;
const DISPFB1_INDEX: usize = 7;
const DISPLAY1_INDEX: usize = 8;
const DISPFB2_INDEX: usize = 9;
const DISPLAY2_INDEX: usize = 10;
const BGCOLOR_INDEX: usize = 14;
const IMR_RESET: u64 = 0x7f00;
/// The `IMR` bits that exist.
const IMR_WRITABLE: u64 = 0x7f00;
/// `SMODE2` bits: interlaced (`INT`) and field mode (`FFMD`).
const SMODE2_FIELD_MODE: u64 = 0b11;
const DISPLAY_REGISTERS: usize = (reg::BGCOLOR / 0x10) as usize + 1;

/// GS state.
#[derive(Debug)]
pub struct Gs {
    display: [u64; DISPLAY_REGISTERS],
    csr: u64,
    imr: u64,
    busdir: u64,
    siglblid: u64,
    /// Drawing registers and primitive assembly.
    pub draw: DrawState,
    /// Local memory and everything that works on it: drawing, the CLUT,
    /// transfers (see `renderer`).
    renderer: Box<dyn Renderer>,
    /// Registers stored but not interpreted yet (textures, tests, ...).
    general: Box<[u64; 0x80]>,
    /// One packet parser per path: packets of different paths interleave
    /// (PATH3 image data can pause while PATH1 draws).
    gif: [Gif; 3],
    /// A SIGNAL/FINISH event wants the GS interrupt.
    interrupt: bool,
    /// Inputs received since [`Gs::start_recording`], if recording.
    recording: Option<Vec<Input>>,
    /// Frames asked for with [`Gs::present`].
    presented: FrameSlot,
}

/// A copy of the GS's `IMR` and `CSR.FIELD` kept beside the GS by a caller
/// that queues work for it elsewhere (a thread): it follows the privileged
/// writes and vertical blanks the caller sends, so it says without asking
/// the GS whether an event can interrupt, and which field is shown. (The
/// other bits of `CSR` change with the GIF data drawn.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptMask {
    imr: u64,
    /// `CSR.FIELD`, in place.
    field: u64,
}

impl Default for InterruptMask {
    fn default() -> Self {
        Self { imr: IMR_RESET, field: 0 }
    }
}

impl InterruptMask {
    /// Follows [`Gs::write64`].
    pub fn write64(&mut self, offset: u32, value: u64) {
        match offset & !7 {
            reg::CSR if value & csr::RESET != 0 => *self = Self::default(),
            reg::IMR => self.imr = value & IMR_WRITABLE,
            _ => {}
        }
    }

    /// Follows [`Gs::write32`].
    pub fn write32(&mut self, offset: u32, value: u32) {
        let shifted = u64::from(value) << ((offset & 4) * 8);
        match offset & !7 {
            reg::CSR => self.write64(offset, shifted),
            // The upper half holds no mask bits.
            reg::IMR if offset & 4 == 0 => self.imr = shifted & IMR_WRITABLE,
            _ => {}
        }
    }

    /// Follows [`Gs::vblank_end`].
    pub fn vblank_end(&mut self) {
        self.field ^= csr::FIELD;
    }

    /// `CSR` as [`Gs::read64`] returns it, but for the event bits, which
    /// read as zero.
    pub fn csr_without_events(&self) -> u64 {
        self.field | csr::CONSTANT
    }

    /// GIF data can raise the GS interrupt: `SIGNAL` or `FINISH` is
    /// unmasked.
    pub fn gif_events(&self) -> bool {
        self.imr & (IMR_SIGMSK | IMR_FINISHMSK) != IMR_SIGMSK | IMR_FINISHMSK
    }

    /// Vertical sync raises the GS interrupt ([`Gs::vblank_start`]).
    pub fn vsync(&self) -> bool {
        self.imr & IMR_VSMSK == 0
    }
}

/// The three ways GIF data reaches the GS, each with its own packet state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GifPath {
    /// VU1 `XGKICK`.
    Path1 = 0,
    /// VIF1 `DIRECT`/`DIRECTHL`.
    Path2 = 1,
    /// The GIF channel: DMA and FIFO stores.
    Path3 = 2,
}

impl Default for Gs {
    fn default() -> Self {
        Self {
            display: [0; DISPLAY_REGISTERS],
            csr: 0,
            imr: IMR_RESET,
            busdir: 0,
            siglblid: 0,
            draw: DrawState::default(),
            renderer: Box::new(CpuRenderer::default()),
            general: Box::new([0; 0x80]),
            gif: Default::default(),
            interrupt: false,
            recording: None,
            presented: FrameSlot::default(),
        }
    }
}

impl Gs {
    /// Reads a 64-bit privileged register at `offset` from [`GS_BASE`].
    pub fn read64(&self, offset: u32) -> u64 {
        match offset & !7 {
            reg::CSR => self.csr | csr::CONSTANT,
            reg::IMR => self.imr,
            reg::BUSDIR => self.busdir,
            reg::SIGLBLID => self.siglblid,
            o if o <= reg::BGCOLOR => self.display[(o / 0x10) as usize],
            _ => 0,
        }
    }

    /// Writes a 64-bit privileged register.
    pub fn write64(&mut self, offset: u32, value: u64) {
        self.record(Input::Write64(offset, value));
        self.apply_write64(offset, value);
    }

    fn apply_write64(&mut self, offset: u32, value: u64) {
        match offset & !7 {
            reg::CSR => self.write_csr(value),
            reg::IMR => self.imr = value & IMR_WRITABLE,
            reg::BUSDIR => self.busdir = value & 1,
            reg::SIGLBLID => self.siglblid = value,
            o if o <= reg::BGCOLOR => self.display[(o / 0x10) as usize] = value,
            _ => {}
        }
    }

    /// Reads one 32-bit half of a register.
    pub fn read32(&self, offset: u32) -> u32 {
        (self.read64(offset) >> ((offset & 4) * 8)) as u32
    }

    /// Writes one 32-bit half of a register, keeping the other half.
    ///
    /// `CSR` is special: its event bits are write-1-to-clear, so only the
    /// written half is applied.
    pub fn write32(&mut self, offset: u32, value: u32) {
        self.record(Input::Write32(offset, value));
        let shift = (offset & 4) * 8;
        let value = u64::from(value) << shift;
        if offset & !7 == reg::CSR {
            self.write_csr(value);
        } else {
            let keep = self.read64(offset) & !(u64::from(u32::MAX) << shift);
            self.apply_write64(offset, keep | value);
        }
    }

    /// Enters vertical blank. Returns `true` if the GS interrupt fires.
    pub fn vblank_start(&mut self) -> bool {
        self.record(Input::VblankStart);
        self.csr |= csr::VSINT;
        self.interrupt_mask().vsync()
    }

    /// `IMR` and the field, to start an [`InterruptMask`] from.
    pub fn interrupt_mask(&self) -> InterruptMask {
        InterruptMask { imr: self.imr, field: self.csr & csr::FIELD }
    }

    /// Where [`Gs::present`] puts frames, for a caller to read them from
    /// while the GS works elsewhere.
    pub fn frame_slot(&self) -> FrameSlot {
        self.presented.clone()
    }

    /// Leaves vertical blank: the next field begins.
    pub fn vblank_end(&mut self) {
        self.record(Input::VblankEnd);
        self.csr ^= csr::FIELD;
    }

    /// Feeds one quadword of GIF data arriving on `path`.
    pub fn write_gif(&mut self, path: GifPath, qword: u128) {
        self.record(Input::Gif(path, qword));
        // The parser's state is copied out so its writes can go straight
        // to the rest of the GS (they never touch the parser).
        let mut gif = self.gif[path as usize];
        gif.write(qword, &mut |item| match item {
            GifOutput::Register(register, value) => self.apply_register(register, value),
            GifOutput::Image(data) => self.renderer.write_transfer(&data.to_le_bytes()),
        });
        self.gif[path as usize] = gif;
    }

    /// [`Gs::write_gif`] for each of `qwords` in turn, up to the end of a
    /// packet if `one_packet` ([`Gs::gif_end_of_packet`]).
    pub fn write_gif_run(
        &mut self,
        path: GifPath,
        qwords: impl Iterator<Item = u128>,
        one_packet: bool,
    ) {
        let mut gif = self.gif[path as usize];
        // Image data goes on a few lines at a time.
        let mut image = [0; 512];
        let mut held = 0;
        for qword in qwords {
            self.record(Input::Gif(path, qword));
            gif.write(qword, &mut |item| match item {
                GifOutput::Register(register, value) => {
                    if held > 0 {
                        self.renderer.write_transfer(&image[..held]);
                        held = 0;
                    }
                    self.apply_register(register, value);
                }
                GifOutput::Image(data) => {
                    image[held..held + 16].copy_from_slice(&data.to_le_bytes());
                    held += 16;
                    if held == image.len() {
                        self.renderer.write_transfer(&image);
                        held = 0;
                    }
                }
            });
            if one_packet && gif.end_of_packet() {
                break;
            }
        }
        if held > 0 {
            self.renderer.write_transfer(&image[..held]);
        }
        self.gif[path as usize] = gif;
    }

    /// Quadwords left to read from a local→host transfer (`TRXDIR` = 1).
    pub fn download_qwords(&self) -> u32 {
        self.renderer.download_qwords()
    }

    /// The next quadword of a local→host transfer, or 0 if none is left.
    pub fn read_download(&mut self) -> u128 {
        self.record(Input::ReadDownload);
        self.renderer.read_download().unwrap_or(0)
    }

    /// Drops any partly received GIF packets (`GIF_CTRL.RST`).
    pub fn reset_gif(&mut self) {
        self.record(Input::ResetGif);
        self.gif = Default::default();
    }

    /// Whether `path` has just finished a packet (an `EOP` tag and all its
    /// data). PATH1 transfers (`XGKICK`) end here.
    pub fn gif_end_of_packet(&self, path: GifPath) -> bool {
        self.gif[path as usize].end_of_packet()
    }

    /// Writes a general-purpose register (as A+D or REGLIST data would).
    pub fn write_register(&mut self, register: u8, value: u64) {
        self.record(Input::Register(register, value));
        self.apply_register(register, value);
    }

    // Kept out of line: inlined into the GIF parser's many output sites it
    // bloats the intake loop (measured slower in gameplay).
    #[inline(never)]
    fn apply_register(&mut self, register: u8, value: u64) {
        use draw::reg;
        if self.draw.write(register, value, &mut *self.renderer) {
            return;
        }
        match register {
            reg::BITBLTBUF | reg::TRXPOS | reg::TRXREG => {
                self.renderer.set_transfer_register(register, value);
            }
            reg::TRXDIR => self.renderer.start_transfer(value),
            reg::HWREG => self.renderer.write_transfer(&value.to_le_bytes()),
            reg::SIGNAL => {
                let mask = (value >> 32) as u32;
                let id = (self.siglblid as u32 & !mask) | (value as u32 & mask);
                self.siglblid = (self.siglblid & !0xffff_ffff) | u64::from(id);
                self.raise(csr::SIGNAL, IMR_SIGMSK);
            }
            reg::FINISH => self.raise(csr::FINISH, IMR_FINISHMSK),
            reg::LABEL => {
                let mask = value >> 32;
                let label = (self.siglblid >> 32 & !mask) | ((value & 0xffff_ffff) & mask);
                self.siglblid = (self.siglblid & 0xffff_ffff) | (label << 32);
            }
            _ => self.general[usize::from(register & 0x7f)] = value,
        }
    }

    /// Local memory (frame and texture buffers) as drawn so far.
    pub fn memory(&mut self) -> &LocalMemory {
        self.renderer.memory()
    }

    /// Mutable local memory, for the host (test images, debuggers).
    pub fn memory_mut(&mut self) -> &mut LocalMemory {
        self.renderer.memory_mut()
    }

    /// Takes a pending SIGNAL/FINISH interrupt request.
    pub fn take_interrupt(&mut self) -> bool {
        self.record(Input::TakeInterrupt);
        std::mem::take(&mut self.interrupt)
    }

    /// Starts recording every input (see [`Trace`]), dropping any earlier
    /// recording.
    pub fn start_recording(&mut self) {
        self.recording = Some(Vec::new());
    }

    /// Stops recording and returns the inputs since
    /// [`Gs::start_recording`].
    pub fn stop_recording(&mut self) -> Vec<Input> {
        self.recording.take().unwrap_or_default()
    }

    #[inline]
    fn record(&mut self, input: Input) {
        if let Some(recording) = &mut self.recording {
            recording.push(input);
        }
    }

    /// A copy of the GS to start a [`Trace`] from, if it is quiet: no GIF
    /// packet half received, no transfer in progress and no vertices
    /// queued. `None` otherwise (try again a little later).
    pub fn snapshot(&mut self) -> Option<Gs> {
        let quiet = self.gif.iter().all(gif::Gif::idle)
            && self.renderer.transfers_quiet()
            && self.draw.quiet();
        quiet.then(|| self.copy())
    }

    /// A copy on the CPU renderer, without the recording.
    pub(crate) fn copy(&mut self) -> Gs {
        Gs {
            display: self.display,
            csr: self.csr,
            imr: self.imr,
            busdir: self.busdir,
            siglblid: self.siglblid,
            draw: self.draw.clone(),
            renderer: Box::new(self.renderer.to_cpu()),
            general: self.general.clone(),
            gif: self.gif,
            interrupt: self.interrupt,
            recording: None,
            presented: FrameSlot::default(),
        }
    }

    /// Encodes a quiet GS (see [`Gs::snapshot`]).
    pub(crate) fn save(&mut self, w: &mut trace::Writer) {
        for &value in
            self.display.iter().chain([&self.csr, &self.imr, &self.busdir, &self.siglblid])
        {
            w.u64(value);
        }
        for &value in self.general.iter() {
            w.u64(value);
        }
        w.bool(self.interrupt);
        for gif in &self.gif {
            w.bool(gif.eop());
        }
        let cpu = self.renderer.to_cpu();
        for &word in cpu.memory.words() {
            w.u32(word);
        }
        self.draw.save(w, &cpu.clut);
        cpu.transfers.save(w);
    }

    /// Decodes what [`Gs::save`] wrote.
    pub(crate) fn load(r: &mut trace::Reader) -> Result<Gs, String> {
        let mut gs = Gs::default();
        for value in gs.display.iter_mut() {
            *value = r.u64()?;
        }
        gs.csr = r.u64()?;
        gs.imr = r.u64()?;
        gs.busdir = r.u64()?;
        gs.siglblid = r.u64()?;
        for value in gs.general.iter_mut() {
            *value = r.u64()?;
        }
        gs.interrupt = r.bool()?;
        for gif in &mut gs.gif {
            gif.set_eop(r.bool()?);
        }
        let mut memory = LocalMemory::default();
        for word in memory.words_mut() {
            *word = r.u32()?;
        }
        let (draw, clut) = draw::DrawState::load(r)?;
        gs.draw = draw;
        let transfers = Transfers::load(r)?;
        gs.renderer = Box::new(CpuRenderer { memory, clut, transfers, taps: Vec::new() });
        Ok(gs)
    }

    /// Appends the whole GS to a save state: registers, packet parsers,
    /// queued vertices and everything the renderer holds (fetched from
    /// where it works, hence `&mut`). A recording is not part of it.
    pub fn save_state(&mut self, w: &mut ps2_state::Writer) {
        use ps2_state::State;
        self.display.save(w);
        for value in [self.csr, self.imr, self.busdir, self.siglblid] {
            value.save(w);
        }
        State::save(&self.draw, w);
        self.general.save(w);
        self.gif.save(w);
        self.interrupt.save(w);
        self.renderer.to_cpu().save(w);
    }

    /// Replaces the GS with what [`Gs::save_state`] wrote, on the renderer
    /// it has now.
    pub fn load_state(&mut self, r: &mut ps2_state::Reader<'_>) -> Result<(), ps2_state::Error> {
        use ps2_state::State;
        self.display.load(r)?;
        for value in [&mut self.csr, &mut self.imr, &mut self.busdir, &mut self.siglblid] {
            value.load(r)?;
        }
        State::load(&mut self.draw, r)?;
        self.general.load(r)?;
        self.gif.load(r)?;
        self.interrupt.load(r)?;
        let mut renderer = CpuRenderer::default();
        renderer.load(r)?;
        self.renderer.restore(renderer);
        Ok(())
    }

    /// Replaces the renderer with the one `make` builds from the current
    /// one's local memory, CLUT and transfer state (as a CPU renderer).
    /// On error the GS keeps its renderer.
    pub fn set_renderer<E>(
        &mut self,
        make: impl FnOnce(renderer::CpuRenderer) -> Result<Box<dyn Renderer>, E>,
    ) -> Result<(), E> {
        let cpu = self.renderer.to_cpu();
        self.renderer = make(cpu)?;
        Ok(())
    }

    /// The frame the CRTC shows: the enabled read circuits combined by
    /// the merge circuit (see `display`). Waits for everything submitted
    /// to the renderer to be done.
    pub fn frame(&mut self) -> Option<Frame> {
        let output = self.output();
        self.renderer.frame(&output)
    }

    /// Asks for the frame the CRTC shows now without waiting for the
    /// renderer: [`Gs::presented_after`] returns it once the renderer has
    /// done everything submitted before. A renderer working on another
    /// thread draws on meanwhile, which [`Gs::frame`] would stop for.
    pub fn present(&mut self) {
        let output = self.output();
        self.renderer.present(&output, &self.presented);
    }

    /// The latest frame [`Gs::present`] asked for that is ready, with its
    /// number, if that number is above `seen` (frames are numbered from 1;
    /// a `None` frame: no circuit showed anything).
    pub fn presented_after(&self, seen: u64) -> Option<(u64, Option<Frame>)> {
        self.presented.after(seen)
    }

    /// The registers the display output depends on.
    fn output(&self) -> display::Output {
        display::Output {
            pmode: self.display[PMODE_INDEX],
            circuit1: (self.display[DISPFB1_INDEX], self.display[DISPLAY1_INDEX]),
            circuit2: (self.display[DISPFB2_INDEX], self.display[DISPLAY2_INDEX]),
            bgcolor: self.display[BGCOLOR_INDEX],
            field_mode: self.display[SMODE2_INDEX] & SMODE2_FIELD_MODE == SMODE2_FIELD_MODE,
        }
    }

    fn raise(&mut self, event: u64, mask: u64) {
        self.csr |= event;
        if self.imr & mask == 0 {
            self.interrupt = true;
        }
    }

    fn write_csr(&mut self, value: u64) {
        if value & csr::RESET != 0 {
            // Registers reset; local memory keeps its contents.
            let mut renderer =
                std::mem::replace(&mut self.renderer, Box::new(CpuRenderer::default()));
            renderer.reset();
            let (recording, presented) = (self.recording.take(), self.presented.clone());
            *self = Self { renderer, recording, presented, ..Self::default() };
            return;
        }
        self.csr &= !(value & csr::EVENTS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csr_reports_identity_and_clears_events() {
        let mut gs = Gs::default();
        assert_eq!(gs.read32(reg::CSR) >> 16, 0x551b);
        assert!(!gs.vblank_start(), "vsync masked at reset");
        assert_ne!(gs.read64(reg::CSR) & csr::VSINT, 0);
        gs.write32(reg::CSR, csr::VSINT as u32);
        assert_eq!(gs.read64(reg::CSR) & csr::VSINT, 0);
    }

    #[test]
    fn unmasked_vsync_interrupts_and_field_toggles() {
        let mut gs = Gs::default();
        gs.write64(reg::IMR, 0);
        assert!(gs.vblank_start());
        let field = gs.read64(reg::CSR) & csr::FIELD;
        gs.vblank_end();
        assert_ne!(gs.read64(reg::CSR) & csr::FIELD, field);
    }

    #[test]
    fn gif_packet_draws_a_sprite_that_the_display_shows() {
        use crate::{draw::reg as gp, gif::tests::tag};
        let mut gs = Gs::default();
        // PMODE: circuit 1, opaque (MMOD, ALP 0xff); DISPFB1 at 0, 640 px
        // wide, CT32; DISPLAY1 640×448.
        gs.write64(reg::PMODE, 0xff21);
        gs.write64(0x0070, 10 << 9);
        gs.write64(0x0080, (639u64 << 32) | (447u64 << 44));

        let ad = |register: u8, value: u64| u128::from(value) | (u128::from(register) << 64);
        let setup = [
            tag(4, false, None, 0, &[0xe]),
            ad(gp::FRAME_1, 10 << 16),
            ad(gp::SCISSOR_1, (639 << 16) | (447 << 48)),
            ad(gp::PRMODECONT, 1),
            ad(gp::FINISH, 0),
        ];
        let rgba = 0xffu128 | (0x80 << 32) | (0x40 << 64);
        let xyz = |x: u128, y: u128| (x * 16) | ((y * 16) << 32);
        let sprite = [tag(1, true, Some(6), 0, &[0x1, 0x5, 0x5]), rgba, xyz(2, 2), xyz(6, 4)];
        gs.write64(reg::IMR, 0);
        for qword in setup.into_iter().chain(sprite) {
            gs.write_gif(GifPath::Path3, qword);
        }
        assert!(gs.take_interrupt(), "FINISH raises the GS interrupt when unmasked");

        let frame = gs.frame().unwrap();
        assert_eq!((frame.width, frame.height), (640, 448));
        let pixel = |x: usize, y: usize| &frame.rgba[(y * 640 + x) * 4..][..4];
        assert_eq!(pixel(2, 2), [0xff, 0x80, 0x40, 0xff]);
        assert_eq!(pixel(5, 3), [0xff, 0x80, 0x40, 0xff]);
        assert_eq!(pixel(6, 3), [0, 0, 0, 0xff]);
    }

    #[test]
    fn host_to_local_upload_then_display() {
        use crate::draw::reg as gp;
        let mut gs = Gs::default();
        // Upload a 2×2 CT32 image at (10, 20) in a 64-wide buffer at block 0.
        gs.write_register(gp::BITBLTBUF, 1 << 48);
        gs.write_register(gp::TRXPOS, (10 << 32) | (20 << 48));
        gs.write_register(gp::TRXREG, 2 | (2 << 32));
        gs.write_register(gp::TRXDIR, 0);
        gs.write_register(gp::HWREG, 0x2222_2222_1111_1111);
        gs.write_register(gp::HWREG, 0x4444_4444_3333_3333);
        assert_eq!(gs.memory().read_32(0, 1, 10, 20), 0x1111_1111);
        assert_eq!(gs.memory().read_32(0, 1, 11, 20), 0x2222_2222);
        assert_eq!(gs.memory().read_32(0, 1, 10, 21), 0x3333_3333);
        assert_eq!(gs.memory().read_32(0, 1, 11, 21), 0x4444_4444);

        // Local→local copy of that rectangle to (0, 0).
        gs.write_register(gp::BITBLTBUF, 1 << 16 | 1 << 48);
        gs.write_register(gp::TRXPOS, 10 | (20 << 16));
        gs.write_register(gp::TRXDIR, 2);
        assert_eq!(gs.memory().read_32(0, 1, 1, 1), 0x4444_4444);
    }

    /// GIF data fed as a run does what it does a quadword at a time: image
    /// data of any length between registers, packets ending inside the run,
    /// and a packet going on in the next run.
    #[test]
    fn a_run_of_gif_data_does_the_same_as_its_quadwords() {
        use crate::{draw::reg as gp, gif::tests::tag};
        let ad = |register: u8, value: u64| u128::from(value) | (u128::from(register) << 64);
        let mut data = Vec::new();
        for (n, rows) in [1_u32, 7, 8, 9, 40].into_iter().enumerate() {
            data.extend([
                tag(4, false, None, 0, &[0xe]),
                ad(gp::BITBLTBUF, (n as u64 * 256) << 32 | 1 << 48),
                ad(gp::TRXPOS, 0),
                ad(gp::TRXREG, 16 | u64::from(rows) << 32),
                ad(gp::TRXDIR, 0),
                tag(4 * rows, true, None, 2, &[0]),
            ]);
            data.extend((0..4 * rows).map(|q| u128::from(q + 1) * (1 << 96 | 1 << 64 | 0x1_0001)));
        }
        let mut single = Gs::default();
        for &qword in &data {
            single.write_gif(GifPath::Path3, qword);
        }
        for split in [0, 3, 6, 11, 50, data.len()] {
            let mut run = Gs::default();
            for part in [&data[..split], &data[split..]] {
                run.write_gif_run(GifPath::Path3, part.iter().copied(), false);
            }
            assert!(run.memory().as_words() == single.memory().as_words(), "split at {split}");
        }
        // Up to the end of the first packet only.
        let mut first = Gs::default();
        first.write_gif_run(GifPath::Path1, data.iter().copied(), true);
        assert!(first.gif_end_of_packet(GifPath::Path1));
        assert_eq!(first.memory().read_32(0, 1, 0, 0), 0x1_0001);
        assert_eq!(first.memory().read_32(256, 1, 0, 0), 0);
    }

    #[test]
    fn csr_reset_keeps_local_memory() {
        let mut gs = Gs::default();
        gs.write_register(draw::reg::BITBLTBUF, 1 << 48);
        gs.write_register(draw::reg::TRXREG, 1 | (1 << 32));
        gs.write_register(draw::reg::TRXDIR, 0);
        gs.write_register(draw::reg::HWREG, 0xabcd);
        gs.write64(reg::CSR, csr::RESET);
        assert_eq!(gs.memory().read_32(0, 1, 0, 0), 0xabcd);
        assert_eq!(gs.read64(reg::IMR), IMR_RESET);
    }

    #[test]
    fn display_registers_merge_32_bit_halves() {
        let mut gs = Gs::default();
        gs.write32(0x0080, 0x1111_2222);
        gs.write32(0x0084, 0x3333_4444);
        assert_eq!(gs.read64(0x0080), 0x3333_4444_1111_2222);
    }

    #[test]
    fn a_state_saved_mid_packet_and_mid_transfer_goes_on_alike() {
        use crate::{draw::reg as gp, gif::tests::tag};
        let xyz = |x: u128, y: u128| (x * 16) | ((y * 16) << 32);
        let mut gs = Gs::default();
        // An upload of 4×2 CT32 pixels, half sent; a sprite with one of
        // its two vertices; PATH3 half way through a packet.
        gs.write_register(gp::BITBLTBUF, 1 << 48);
        gs.write_register(gp::TRXPOS, 8 << 32);
        gs.write_register(gp::TRXREG, 4 | (2 << 32));
        gs.write_register(gp::TRXDIR, 0);
        gs.write_register(gp::HWREG, 0x2222_2222_1111_1111);
        gs.write_register(gp::FRAME_1, 1 << 16);
        gs.write_register(gp::SCISSOR_1, 63 << 16 | 63 << 48);
        gs.write_gif(GifPath::Path3, tag(1, true, Some(6), 0, &[0x1, 0x5, 0x5]));
        gs.write_gif(GifPath::Path3, 0xff | (0x80 << 32));
        gs.write_gif(GifPath::Path3, xyz(0, 4));
        let mut w = ps2_state::Writer::new();
        gs.save_state(&mut w);
        let state = w.into_bytes();

        let mut loaded = Gs::default();
        loaded.write_register(gp::HWREG, 0x5555);
        loaded
            .set_renderer(|cpu| {
                Ok::<_, ()>(Box::new(crate::threaded::ThreadedRenderer::new(Box::new(cpu))) as _)
            })
            .unwrap();
        loaded.load_state(&mut ps2_state::Reader::new(&state)).unwrap();

        for gs in [&mut gs, &mut loaded] {
            gs.write_gif(GifPath::Path3, xyz(3, 6));
            for value in [0x4444_4444_3333_3333, 0x6666_6666_5555_5555, 0x8888_8888_7777_7777] {
                gs.write_register(gp::HWREG, value);
            }
        }
        assert!(gs.memory().words() == loaded.memory().words());
        assert_eq!(loaded.memory().read_32(0, 1, 11, 1), 0x8888_8888, "the upload ended");
        assert_eq!(loaded.memory().read_32(0, 1, 1, 5), 0x80ff, "the sprite was drawn");
        let mut again = ps2_state::Writer::new();
        loaded.save_state(&mut again);
        let mut original = ps2_state::Writer::new();
        gs.save_state(&mut original);
        assert!(again.into_bytes() == original.into_bytes());
    }

    #[test]
    fn an_interrupt_mask_follows_imr_through_privileged_writes() {
        let mut gs = Gs::default();
        let mut mask = InterruptMask::default();
        assert_eq!(mask, gs.interrupt_mask());
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let offset = [reg::CSR, reg::CSR + 4, reg::IMR, reg::IMR + 4][(seed % 4) as usize];
            // A reset now and then; mask bits most of the time.
            let value = match (seed >> 8) % 8 {
                0 => csr::RESET,
                1 => seed.rotate_left(20) | csr::RESET,
                _ => seed.rotate_right(12),
            };
            if seed >> 63 == 0 {
                gs.write64(offset & !7, value);
                mask.write64(offset & !7, value);
            } else {
                gs.write32(offset, value as u32);
                mask.write32(offset, value as u32);
            }
            assert_eq!(mask, gs.interrupt_mask(), "after {value:#x} to {offset:#x}");
            if seed >> 60 & 3 == 0 {
                gs.vblank_end();
                mask.vblank_end();
            }
            let csr = gs.read64(reg::CSR);
            assert_eq!(mask.csr_without_events(), csr & !csr::EVENTS);
        }
    }

    #[test]
    fn presented_frames_show_memory_as_it_was_when_asked_for() {
        use crate::draw::reg as gp;
        let mut gs = Gs::default();
        gs.set_renderer(|cpu| {
            Ok::<_, ()>(Box::new(crate::threaded::ThreadedRenderer::new(Box::new(cpu))) as _)
        })
        .unwrap();
        // Circuit 1, opaque, shows a 64×2 CT32 buffer at block 0.
        gs.write64(reg::PMODE, 0xff21);
        gs.write64(0x0070, 1 << 9);
        gs.write64(0x0080, (63u64 << 32) | (1u64 << 44));
        let upload = |gs: &mut Gs, value: u64| {
            gs.write_register(gp::BITBLTBUF, 1 << 48);
            gs.write_register(gp::TRXPOS, 0);
            gs.write_register(gp::TRXREG, 2 | (1 << 32));
            gs.write_register(gp::TRXDIR, 0);
            gs.write_register(gp::HWREG, value);
        };
        assert!(gs.presented_after(0).is_none(), "nothing asked for yet");
        upload(&mut gs, 0x00ff_0000_0000_00ff);
        gs.present();
        let first = gs.frame();
        upload(&mut gs, 0x0000_ff00_0000_ff00);
        gs.present();
        let second = gs.frame();
        assert_ne!(first, second);

        // `frame` waited for the worker, so both requests were done.
        let (number, frame) = gs.presented_after(0).expect("presented");
        assert_eq!((number, frame), (2, second));
        assert!(gs.presented_after(2).is_none(), "no newer frame");
        let red = first.unwrap();
        assert_eq!(&red.rgba[..8], [0xff, 0, 0, 0xff, 0, 0, 0xff, 0xff]);
    }

    #[test]
    fn each_path_keeps_its_own_packet_state() {
        use crate::{draw::reg as gp, gif::tests::tag};
        let label =
            |value: u64| u128::from(value | (0xffff_ffff << 32)) | (u128::from(gp::LABEL) << 64);
        let mut gs = Gs::default();
        // PATH3 is halfway through a packet when VU1 kicks one on PATH1.
        gs.write_gif(GifPath::Path3, tag(2, true, None, 0, &[0xe]));
        gs.write_gif(GifPath::Path3, label(1));
        gs.write_gif(GifPath::Path1, tag(1, true, None, 0, &[0xe]));
        assert!(!gs.gif_end_of_packet(GifPath::Path1));
        gs.write_gif(GifPath::Path1, label(2));
        assert!(gs.gif_end_of_packet(GifPath::Path1) && !gs.gif_end_of_packet(GifPath::Path3));
        assert_eq!(gs.read64(reg::SIGLBLID) >> 32, 2);
        gs.write_gif(GifPath::Path3, label(3));
        assert_eq!(gs.read64(reg::SIGLBLID) >> 32, 3);
        assert!(gs.gif_end_of_packet(GifPath::Path3));
    }
}
