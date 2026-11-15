//! GS traces: a snapshot of the GS and every input it received after it,
//! for replaying real frames offline (benchmarks, rasterizer changes that
//! must leave every pixel as it was).
//!
//! A snapshot is only taken while the GS is *quiet*: no GIF packet half
//! received, no transfer in progress and no vertices queued. What remains
//! is plain registers, the CLUT and local memory, so the format needs no
//! knowledge of the parser or rasterizer internals.

use crate::{GifPath, Gs};

/// Identifies a trace file and its format version.
const MAGIC: &[u8; 8] = b"PS2GSTR1";

/// One call that feeds the GS, as made by the rest of the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// [`Gs::write64`].
    Write64(u32, u64),
    /// [`Gs::write32`].
    Write32(u32, u32),
    /// [`Gs::vblank_start`].
    VblankStart,
    /// [`Gs::vblank_end`].
    VblankEnd,
    /// [`Gs::write_gif`].
    Gif(GifPath, u128),
    /// [`Gs::read_download`].
    ReadDownload,
    /// [`Gs::reset_gif`].
    ResetGif,
    /// [`Gs::write_register`].
    Register(u8, u64),
    /// [`Gs::take_interrupt`].
    TakeInterrupt,
}

impl Input {
    /// Makes the call on `gs`.
    pub fn apply(self, gs: &mut Gs) {
        match self {
            Self::Write64(offset, value) => gs.write64(offset, value),
            Self::Write32(offset, value) => gs.write32(offset, value),
            Self::VblankStart => {
                gs.vblank_start();
            }
            Self::VblankEnd => gs.vblank_end(),
            Self::Gif(path, qword) => gs.write_gif(path, qword),
            Self::ReadDownload => {
                gs.read_download();
            }
            Self::ResetGif => gs.reset_gif(),
            Self::Register(register, value) => gs.write_register(register, value),
            Self::TakeInterrupt => {
                gs.take_interrupt();
            }
        }
    }

    fn save(self, w: &mut Writer) {
        match self {
            Self::Write64(offset, value) => {
                w.u8(0);
                w.u32(offset);
                w.u64(value);
            }
            Self::Write32(offset, value) => {
                w.u8(1);
                w.u32(offset);
                w.u32(value);
            }
            Self::VblankStart => w.u8(2),
            Self::VblankEnd => w.u8(3),
            Self::Gif(path, qword) => {
                w.u8(4);
                w.u8(path as u8);
                w.u64(qword as u64);
                w.u64((qword >> 64) as u64);
            }
            Self::ReadDownload => w.u8(5),
            Self::ResetGif => w.u8(6),
            Self::Register(register, value) => {
                w.u8(7);
                w.u8(register);
                w.u64(value);
            }
            Self::TakeInterrupt => w.u8(8),
        }
    }

    fn load(r: &mut Reader) -> Result<Self, String> {
        Ok(match r.u8()? {
            0 => Self::Write64(r.u32()?, r.u64()?),
            1 => Self::Write32(r.u32()?, r.u32()?),
            2 => Self::VblankStart,
            3 => Self::VblankEnd,
            4 => {
                let path = match r.u8()? {
                    0 => GifPath::Path1,
                    1 => GifPath::Path2,
                    2 => GifPath::Path3,
                    other => return Err(format!("bad GIF path {other}")),
                };
                let low = r.u64()?;
                Self::Gif(path, u128::from(low) | (u128::from(r.u64()?) << 64))
            }
            5 => Self::ReadDownload,
            6 => Self::ResetGif,
            7 => Self::Register(r.u8()?, r.u64()?),
            8 => Self::TakeInterrupt,
            other => return Err(format!("bad input tag {other}")),
        })
    }
}

/// A snapshot and the inputs that followed it.
#[derive(Debug)]
pub struct Trace {
    /// The GS when recording started.
    pub start: Gs,
    /// Every input since, in order.
    pub inputs: Vec<Input>,
}

impl Trace {
    /// Encodes the trace.
    pub fn to_bytes(&mut self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.0.extend_from_slice(MAGIC);
        self.start.save(&mut w);
        w.u64(self.inputs.len() as u64);
        for input in &self.inputs {
            input.save(&mut w);
        }
        w.0
    }

    /// Decodes a trace written by [`Trace::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let mut r = Reader(bytes);
        if r.take(MAGIC.len())? != MAGIC {
            return Err("not a GS trace (or another version)".into());
        }
        let start = Gs::load(&mut r)?;
        let count = r.u64()?;
        let inputs = (0..count).map(|_| Input::load(&mut r)).collect::<Result<_, _>>()?;
        if !r.0.is_empty() {
            return Err(format!("{} bytes after the last input", r.0.len()));
        }
        Ok(Self { start, inputs })
    }

    /// Fields (vertical blanks) the trace covers.
    pub fn fields(&self) -> usize {
        self.inputs.iter().filter(|input| **input == Input::VblankStart).count()
    }

    /// The GS after every input, replayed from the start.
    pub fn replay(&mut self) -> Gs {
        let mut gs = self.start.copy();
        for &input in &self.inputs {
            input.apply(&mut gs);
        }
        gs
    }

    /// [`Trace::replay`] on the renderer `make` builds from the start's
    /// CPU renderer.
    pub fn replay_with<E>(
        &mut self,
        make: impl FnOnce(crate::renderer::CpuRenderer) -> Result<Box<dyn crate::renderer::Renderer>, E>,
    ) -> Result<Gs, E> {
        let mut gs = self.start.copy();
        gs.set_renderer(make)?;
        for &input in &self.inputs {
            input.apply(&mut gs);
        }
        Ok(gs)
    }
}

/// Little-endian encoder for snapshots.
pub(crate) struct Writer(pub(crate) Vec<u8>);

impl Writer {
    pub(crate) fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    pub(crate) fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    pub(crate) fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
}

/// Decoder for [`Writer`]'s output.
pub(crate) struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        if self.0.len() < n {
            return Err("trace ends early".into());
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn bool(&mut self) -> Result<bool, String> {
        Ok(self.u8()? != 0)
    }

    pub(crate) fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2 bytes")))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        draw::reg,
        memory::{Buffer, psm},
    };

    /// An 8×8 texture at block 0x200.
    fn texture(gs: &mut Gs) {
        let texture = Buffer { base: 0x200, width: 1, psm: psm::CT32 };
        for y in 0..8 {
            for x in 0..8 {
                gs.memory_mut().write(texture, x, y, 0x8000_0000 | (x * 0x20 + y * 0x2000), 0);
            }
        }
    }

    /// A small scene: a textured triangle.
    fn draw(gs: &mut Gs) {
        let write = |gs: &mut Gs, register: u8, value: u64| {
            let a_d = (u128::from(register) << 64) | u128::from(value);
            gs.write_gif(GifPath::Path3, a_d);
        };
        // GIFTAG: PACKED, NLOOP 10, EOP, one register (A+D) per loop.
        gs.write_gif(GifPath::Path3, 10 | (1 << 15) | (1 << 60) | (0xe << 64));
        write(gs, reg::FRAME_1, 10 << 16);
        write(gs, reg::SCISSOR_1, (63 << 16) | (63 << 48));
        write(gs, reg::TEX0_1, 0x200 | (1 << 14) | (3 << 26) | (3 << 30) | (1 << 34));
        write(gs, reg::PRIM, 3 | (1 << 3) | (1 << 4) | (1 << 8));
        write(gs, reg::RGBAQ, 0x8080_8080);
        write(gs, reg::UV, 0);
        write(gs, reg::XYZ2, 0);
        write(gs, reg::UV, 8 << 4);
        write(gs, reg::XYZ2, 32 << 4);
        write(gs, reg::UV, (8 << 4) << 16);
        gs.write_register(reg::XYZ2, (32 << 4) << 16);
        gs.vblank_start();
    }

    #[test]
    fn replaying_a_trace_reproduces_the_gs() {
        let mut gs = Gs::default();
        gs.write64(0x70, 0x1234);
        texture(&mut gs);
        let start = gs.snapshot().expect("a fresh GS is quiet");
        gs.start_recording();
        draw(&mut gs);
        let inputs = gs.stop_recording();
        assert!(inputs.len() > 10, "{inputs:?}");
        assert_eq!(inputs.last(), Some(&Input::VblankStart));

        let mut trace = Trace { start, inputs };
        let mut trace = Trace::from_bytes(&trace.to_bytes()).unwrap();
        assert_eq!(trace.fields(), 1);
        let mut replayed = trace.replay();
        let differ = replayed.memory().words().iter().zip(gs.memory().words());
        assert_eq!(differ.filter(|(a, b)| a != b).count(), 0, "every pixel");
        assert_eq!(replayed.read64(0x70), 0x1234);
        assert!(gs.memory().words().iter().filter(|&&w| w != 0).count() > 64, "it drew");
    }

    #[test]
    fn a_gs_mid_packet_is_not_snapshotted() {
        let mut gs = Gs::default();
        gs.write_gif(GifPath::Path2, 2 | (1 << 15) | (1 << 60) | (0xe << 64));
        assert!(gs.snapshot().is_none());
        assert!(Trace::from_bytes(b"PS2GSTR0").is_err());
    }
}
