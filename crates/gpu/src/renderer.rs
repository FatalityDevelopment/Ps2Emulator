//! [`GpuRenderer`]: the GS's [`Renderer`] with local memory on the GPU.
//!
//! This is the structure the drawing milestones build on. Two copies of
//! local memory exist, the CPU renderer's and the GPU's, and at any time at
//! most one is ahead of the other:
//!
//! - `gpu_ahead`: the GPU wrote and the CPU copy is stale. Anything the CPU
//!   renderer does first *pulls* (reads the GPU's memory back).
//! - `cpu_ahead`: the CPU wrote and the GPU copy is stale. Anything the GPU
//!   does first *pushes* (writes the CPU copy to the GPU).
//!
//! What runs on the GPU so far is host→local transfers whose rectangle the
//! parallel shaders reproduce exactly (see [`GpuRenderer::gpu_upload`]);
//! the data is collected and written when the transfer completes. Anything
//! else — drawing, the CLUT, downloads, local copies, transfers the
//! shaders refuse — runs on the CPU renderer after a pull. When an upload
//! is cut short (something needs memory before all its data arrived) it is
//! replayed on the CPU so memory is exactly what the CPU renderer would
//! hold.
//!
//! Syncs move all 4 MiB; per-page tracking comes with GPU drawing, which
//! is when the copies stop being shuttled needlessly.
//!
//! A lost device or failed submission panics: the [`Renderer`] interface
//! has no way to report it and there is nothing to continue with.

use ps2_gs::{
    draw::{Draw, Primitive, Setup},
    memory::{Buffer, Layout, psm},
    renderer::{CpuRenderer, Renderer},
    texture::Tex0,
};

use crate::{Error, Gpu, Rect, WORDS, pages};

/// `BITBLTBUF`, `TRXPOS` and `TRXREG` as the front end wrote them.
#[derive(Debug, Clone, Copy, Default)]
struct TransferRegisters {
    bitbltbuf: u64,
    trxpos: u64,
    trxreg: u64,
}

/// A host→local transfer being collected for the GPU.
#[derive(Debug)]
struct Upload {
    /// The registers when it started (the CPU replay needs them).
    registers: TransferRegisters,
    buffer: Buffer,
    rect: Rect,
    bits: u32,
    /// Bytes still wanted.
    wanted: usize,
    data: Vec<u8>,
}

/// The GS renderer with local memory on a GPU.
#[derive(Debug)]
pub struct GpuRenderer {
    cpu: CpuRenderer,
    gpu: Gpu,
    /// The GPU's memory is newer than the CPU's.
    gpu_ahead: bool,
    /// The CPU's memory is newer than the GPU's.
    cpu_ahead: bool,
    registers: TransferRegisters,
    upload: Option<Upload>,
    /// Primitives queued for the GPU, drawn in order before anything else
    /// touches local memory.
    pending: Vec<(Primitive, u32)>,
    /// The palettes the pending primitives index, and the CLUT generation
    /// of the last one (so a palette is only copied when it changed).
    palettes: Vec<[u32; 256]>,
    palette_generation: Option<u64>,
    /// 8 KiB pages of local memory the pending primitives write.
    written: [u64; WORDS / 2048 / 64],
    /// And the pages their textures read.
    sampled: [u64; WORDS / 2048 / 64],
    /// Primitives drawn on the GPU.
    gpu_draws: u64,
    /// Uploads that ran on the GPU (for tests and statistics).
    gpu_uploads: u64,
}

impl GpuRenderer {
    /// A renderer on the best Vulkan device, starting from `cpu`'s memory,
    /// CLUT and transfer state.
    pub fn new(mut cpu: CpuRenderer) -> Result<Self, Error> {
        let mut gpu = Gpu::new()?;
        gpu.write_memory(Renderer::memory(&mut cpu).words())?;
        Ok(Self {
            cpu,
            gpu,
            gpu_ahead: false,
            cpu_ahead: false,
            registers: TransferRegisters::default(),
            upload: None,
            pending: Vec::new(),
            palettes: Vec::new(),
            palette_generation: None,
            written: [0; WORDS / 2048 / 64],
            sampled: [0; WORDS / 2048 / 64],
            gpu_draws: 0,
            gpu_uploads: 0,
        })
    }

    /// The device's name.
    pub fn device(&self) -> &str {
        self.gpu.device()
    }

    /// Host→local transfers done on the GPU so far.
    pub fn gpu_uploads(&self) -> u64 {
        self.gpu_uploads
    }

    /// Primitives drawn on the GPU so far.
    pub fn gpu_draws(&self) -> u64 {
        self.gpu_draws
    }

    /// Queues a primitive for the GPU, or returns `false` if it has to go
    /// to the CPU: the GPU runs the pixels of a primitive concurrently, so
    /// one sampling pages it writes itself (feedback) depends on an order
    /// only the CPU follows. The batch is drawn first if the primitive
    /// samples pages an earlier one in it writes: primitives of a batch
    /// run concurrently and only keep their order per pixel.
    fn queue(&mut self, primitive: Primitive) -> bool {
        let [left, top, right, bottom] = primitive.bounds;
        let rect = Rect {
            x: left as u32,
            y: top as u32,
            columns: (right - left + 1) as u32,
            rows: (bottom - top + 1) as u32,
        };
        let mut written = pages(primitive.ops.frame, rect);
        if primitive.ops.depth.is_some() {
            let depth = pages(primitive.ops.depth_buffer, rect);
            for (w, d) in written.iter_mut().zip(depth) {
                *w |= d;
            }
        }
        if let Some(texture) = &primitive.texture {
            let axis = |size: u32, wrap: ps2_gs::texture::WrapSetup| {
                if wrap.mode >= 2 { size.max(1024) } else { size }
            };
            let rect = Rect {
                x: 0,
                y: 0,
                columns: axis(texture.size.0, texture.wrap[0]),
                rows: axis(texture.size.1, texture.wrap[1]),
            };
            let read = pages(texture.buffer, rect);
            if read.iter().zip(&written).any(|(a, b)| a & b != 0) {
                return false;
            }
            if read.iter().zip(&self.written).any(|(a, b)| a & b != 0) {
                self.flush_draws();
            }
            for (all, new) in self.sampled.iter_mut().zip(read) {
                *all |= new;
            }
        }
        for (all, new) in self.written.iter_mut().zip(written) {
            *all |= new;
        }
        let palette = match primitive.palette {
            Some((tex0, texa)) => {
                let (generation, palette) = self.cpu.palette(tex0, texa);
                if self.palette_generation != Some(generation) {
                    self.palettes.push(*palette);
                    self.palette_generation = Some(generation);
                }
                self.palettes.len() as u32 - 1
            }
            None => 0,
        };
        self.pending.push((primitive, palette));
        if self.palettes.len() >= crate::draw::PALETTES {
            self.flush_draws();
        }
        true
    }

    /// Draws the queued primitives.
    fn flush_draws(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.push();
        self.gpu.draw(&self.pending, &self.palettes).expect("GPU draw");
        self.gpu_draws += self.pending.len() as u64;
        self.pending.clear();
        self.palettes.clear();
        self.palette_generation = None;
        self.written = [0; WORDS / 2048 / 64];
        self.sampled = [0; WORDS / 2048 / 64];
        self.gpu_ahead = true;
    }

    /// Brings the CPU copy up to date.
    fn pull(&mut self) {
        if self.gpu_ahead {
            let words = self.gpu.read_memory().expect("GPU memory read back");
            self.cpu.memory_mut().load_words(&words);
            self.gpu_ahead = false;
        }
    }

    /// Brings the GPU copy up to date.
    fn push(&mut self) {
        if self.cpu_ahead {
            self.gpu.write_memory(self.cpu.memory().words()).expect("GPU memory upload");
            self.cpu_ahead = false;
        }
    }

    /// Prepares for the CPU renderer to read local memory.
    fn cpu_read(&mut self) {
        self.flush_draws();
        self.cut_upload();
        self.pull();
    }

    /// Prepares for the CPU renderer to write local memory.
    fn cpu_write(&mut self) {
        self.cpu_read();
        self.cpu_ahead = true;
    }

    /// The decoded registers of a host→local transfer the GPU can do, if
    /// this is one: a rectangle inside its buffer's width and not
    /// wrapping onto itself in local memory (which the sequential CPU
    /// transfer resolves in order and the parallel shaders cannot), in a
    /// storage format and of a size the shaders take.
    fn gpu_upload(registers: TransferRegisters) -> Option<Upload> {
        let field = |value: u64, shift: u32, mask: u64| ((value >> shift) & mask) as u32;
        let psm = field(registers.bitbltbuf, 56, 0x3f) as u8;
        let known = [
            psm::CT32,
            psm::CT24,
            psm::CT16,
            psm::CT16S,
            psm::T8,
            psm::T4,
            psm::T8H,
            psm::T4HL,
            psm::T4HH,
            psm::Z32,
            psm::Z24,
            psm::Z16,
            psm::Z16S,
        ];
        if !known.contains(&psm) {
            return None;
        }
        let buffer = Buffer {
            base: field(registers.bitbltbuf, 32, 0x3fff),
            width: field(registers.bitbltbuf, 48, 0x3f),
            psm,
        };
        let rect = Rect {
            x: field(registers.trxpos, 32, 0x7ff),
            y: field(registers.trxpos, 48, 0x7ff),
            columns: field(registers.trxreg, 0, 0xfff),
            rows: field(registers.trxreg, 32, 0xfff),
        };
        let bits = psm::bits_per_pixel(psm);
        let wanted = (rect.pixels() * bits as usize).div_ceil(8);
        let inside = u64::from(rect.x) + u64::from(rect.columns) <= u64::from(buffer.width) * 64;
        if rect.pixels() == 0 || !inside || wanted > WORDS * 4 || rect.y + rect.rows > 2048 {
            return None;
        }
        // Distinct pages the rectangle spans, against what it maps to.
        let layout = Layout::of(psm);
        let spanned =
            |from: u32, count: u32, shift: u32| ((from + count - 1) >> shift) - (from >> shift) + 1;
        let expected = spanned(rect.x, rect.columns, layout.page_width_shift)
            * spanned(rect.y, rect.rows, layout.page_height_shift);
        let touched: u32 = pages(buffer, rect).iter().map(|word| word.count_ones()).sum();
        (touched == expected).then(|| Upload {
            registers,
            buffer,
            rect,
            bits,
            wanted,
            data: Vec::with_capacity(wanted),
        })
    }

    /// Writes a complete upload to the GPU.
    fn finish_upload(&mut self, upload: Upload) {
        // Pending draws only have to come first if they touch the pages
        // the upload writes (or read what it overwrites).
        let touched = pages(upload.buffer, upload.rect);
        let busy =
            |set: &[u64; WORDS / 2048 / 64]| touched.iter().zip(set).any(|(a, b)| a & b != 0);
        if busy(&self.written) || busy(&self.sampled) {
            self.flush_draws();
        }
        self.push();
        let count = upload.rect.pixels() as u32;
        self.gpu
            .write_pixels(upload.buffer, upload.rect, 0, upload.bits, &upload.data, count)
            .expect("GPU upload");
        self.gpu_ahead = true;
        self.gpu_uploads += 1;
    }

    /// Something needs memory before an upload's data has all arrived:
    /// replay what arrived on the CPU, which then carries on with the
    /// rest, exactly as if it had done the transfer all along.
    fn cut_upload(&mut self) {
        let Some(upload) = self.upload.take() else { return };
        self.flush_draws();
        self.pull();
        self.cpu_ahead = true;
        let latest = self.registers;
        self.set_cpu_registers(upload.registers);
        self.cpu.start_transfer(0);
        self.cpu.write_transfer(&upload.data);
        self.set_cpu_registers(latest);
    }

    fn set_cpu_registers(&mut self, registers: TransferRegisters) {
        use ps2_gs::draw::reg;
        self.cpu.set_transfer_register(reg::BITBLTBUF, registers.bitbltbuf);
        self.cpu.set_transfer_register(reg::TRXPOS, registers.trxpos);
        self.cpu.set_transfer_register(reg::TRXREG, registers.trxreg);
    }
}

impl Renderer for GpuRenderer {
    fn draw(&mut self, draw: &Draw) -> bool {
        match draw.setup() {
            Setup::Nothing => return true,
            Setup::Primitive(primitive) => {
                // The draw follows the upload in time: whatever has
                // arrived of it has to be in memory first.
                self.cut_upload();
                if self.queue(*primitive) {
                    return true;
                }
            }
            Setup::Unsupported => {}
        }
        self.cpu_read();
        let drawn = self.cpu.draw(draw);
        self.cpu_ahead |= drawn;
        drawn
    }

    fn write_tex0(&mut self, tex0: Tex0, texclut: u64) {
        // A CLUT load reads a few pixels: fetch just those from the GPU.
        if let Some((buffer, x, y, columns, rows)) = self.cpu.clut_load_region(tex0, texclut) {
            let rect = Rect { x, y, columns, rows };
            // Only draws writing these pixels' pages have to come first.
            let touched = pages(buffer, rect);
            if touched.iter().zip(&self.written).any(|(a, b)| a & b != 0) {
                self.flush_draws();
            }
            self.cut_upload();
            if self.gpu_ahead {
                let pixels = self.gpu.read_pixels(buffer, rect).expect("GPU read");
                let memory = self.cpu.memory_mut();
                for (n, &pixel) in pixels.iter().enumerate() {
                    let n = n as u32;
                    memory.write(buffer, x + n % columns, y + n / columns, pixel, 0);
                }
            }
        }
        self.cpu.write_tex0(tex0, texclut);
    }

    fn set_transfer_register(&mut self, register: u8, value: u64) {
        use ps2_gs::draw::reg;
        match register {
            reg::BITBLTBUF => self.registers.bitbltbuf = value,
            reg::TRXPOS => self.registers.trxpos = value,
            reg::TRXREG => self.registers.trxreg = value,
            _ => {}
        }
        self.cpu.set_transfer_register(register, value);
    }

    fn start_transfer(&mut self, direction: u64) {
        self.flush_draws();
        self.cut_upload();
        if direction & 3 == 0
            && let Some(upload) = Self::gpu_upload(self.registers)
        {
            // The CPU transfer state is idle; this one is ours.
            self.cpu.start_transfer(3);
            self.upload = Some(upload);
            return;
        }
        if matches!(direction & 3, 0 | 2) {
            self.cpu_write();
        } else {
            self.cpu_read();
        }
        self.cpu.start_transfer(direction);
    }

    fn write_transfer(&mut self, bytes: &[u8]) {
        let Some(upload) = self.upload.as_mut() else {
            self.cpu_write();
            self.cpu.write_transfer(bytes);
            return;
        };
        let room = upload.wanted - upload.data.len();
        upload.data.extend_from_slice(&bytes[..bytes.len().min(room)]);
        if upload.data.len() == upload.wanted {
            let upload = self.upload.take().expect("checked above");
            self.finish_upload(upload);
        }
    }

    fn download_qwords(&self) -> u32 {
        self.cpu.download_qwords()
    }

    fn read_download(&mut self) -> Option<u128> {
        self.cpu_read();
        self.cpu.read_download()
    }

    fn transfers_quiet(&self) -> bool {
        self.upload.is_none() && self.cpu.transfers_quiet()
    }

    fn memory(&mut self) -> &ps2_gs::LocalMemory {
        self.cpu_read();
        self.cpu.memory()
    }

    fn memory_mut(&mut self) -> &mut ps2_gs::LocalMemory {
        self.cpu_write();
        self.cpu.memory_mut()
    }

    fn reset(&mut self) {
        self.flush_draws();
        self.cut_upload();
        self.cpu.reset();
        self.registers = TransferRegisters::default();
    }

    fn to_cpu(&mut self) -> CpuRenderer {
        self.cpu_read();
        self.cpu.to_cpu()
    }
}

#[cfg(test)]
mod tests {
    use ps2_gs::{Gs, draw::reg};

    use super::*;

    /// A GS on the GPU renderer, or `None` (with a note) without Vulkan.
    fn gpu_gs() -> Option<Gs> {
        let mut gs = Gs::default();
        match gs.set_renderer(|cpu| GpuRenderer::new(cpu).map(|r| Box::new(r) as Box<dyn Renderer>))
        {
            Ok(()) => Some(gs),
            Err(error) => {
                eprintln!("skipped: {error}");
                None
            }
        }
    }

    /// Sets up a host→local transfer of `width × height` pixels of `psm`
    /// at (`x`, `y`) of a buffer at block `base`, `units` wide.
    fn begin(gs: &mut Gs, base: u64, units: u64, psm: u8, (x, y): (u64, u64), (w, h): (u64, u64)) {
        gs.write_register(reg::BITBLTBUF, (u64::from(psm) << 56) | (units << 48) | (base << 32));
        gs.write_register(reg::TRXPOS, (y << 48) | (x << 32));
        gs.write_register(reg::TRXREG, (h << 32) | w);
        gs.write_register(reg::TRXDIR, 0);
    }

    fn send(gs: &mut Gs, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            gs.write_register(reg::HWREG, u64::from_le_bytes(word));
        }
    }

    /// Runs `script` on a CPU GS and a GPU one and compares local memory.
    fn same_memory(script: impl Fn(&mut Gs)) {
        let Some(mut gpu) = gpu_gs() else { return };
        let mut cpu = Gs::default();
        script(&mut cpu);
        script(&mut gpu);
        assert!(cpu.memory().words() == gpu.memory().words(), "memory differs");
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len).map(|n| (n as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    #[test]
    fn uploads_in_every_format_match_the_cpu() {
        for psm in [
            psm::CT32,
            psm::CT24,
            psm::CT16,
            psm::CT16S,
            psm::T8,
            psm::T4,
            psm::T8H,
            psm::T4HL,
            psm::T4HH,
            psm::Z32,
            psm::Z24,
            psm::Z16,
            psm::Z16S,
        ] {
            same_memory(|gs| {
                let (w, h) = (100, 37);
                let bytes = (w * h * u64::from(psm::bits_per_pixel(psm))).div_ceil(8) as usize;
                begin(gs, 0x100, 4, psm, (13, 5), (w, h));
                send(gs, &pattern(bytes + 8, psm));
                assert!(gs.memory().words().iter().any(|&word| word != 0));
            });
        }
    }

    #[test]
    fn a_cut_upload_leaves_what_the_cpu_would() {
        // Memory is read half way through, then the transfer carries on
        // and another one replaces it.
        same_memory(|gs| {
            begin(gs, 0, 2, psm::CT32, (0, 0), (64, 8));
            send(gs, &pattern(700, 1));
            let _ = gs.memory().words()[0];
            send(gs, &pattern(2000, 2));
            begin(gs, 0, 2, psm::CT24, (3, 3), (50, 20));
            send(gs, &pattern(100, 3));
            begin(gs, 0x40, 2, psm::T8, (0, 0), (64, 8));
            send(gs, &pattern(512, 4));
        });
    }

    #[test]
    fn transfers_the_shaders_refuse_still_match() {
        // Wider than the buffer, and wrapping onto itself.
        same_memory(|gs| {
            begin(gs, 0, 1, psm::CT32, (10, 0), (100, 4));
            send(gs, &pattern(1600, 5));
            begin(gs, 0, 1, psm::CT32, (0, 0), (64, 300));
            send(gs, &pattern(64 * 300 * 4, 6));
        });
    }

    #[test]
    fn eligible_uploads_run_on_the_gpu() {
        let Ok(mut renderer) = GpuRenderer::new(CpuRenderer::default()) else { return };
        let registers = [
            (ps2_gs::draw::reg::BITBLTBUF, 2 << 48),
            (ps2_gs::draw::reg::TRXPOS, 0),
            (ps2_gs::draw::reg::TRXREG, (4 << 32) | 64),
        ];
        for (register, value) in registers {
            renderer.set_transfer_register(register, value);
        }
        renderer.start_transfer(0);
        assert!(!renderer.transfers_quiet(), "collecting");
        renderer.write_transfer(&pattern(64 * 4 * 4, 7));
        assert!(renderer.transfers_quiet(), "done");
        assert_eq!(renderer.gpu_uploads(), 1);
        assert!(renderer.memory().words().iter().any(|&word| word != 0));
    }

    /// A small deterministic generator (xorshift64*).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Random registers and primitives: untextured triangles, strips,
    /// fans and sprites through every pixel operation, into every frame
    /// and depth format.
    fn scene(gs: &mut Gs, seed: u64) {
        let mut rng = Rng(seed);
        let words: Vec<u32> = (0..ps2_gs::memory::WORDS).map(|_| rng.next() as u32).collect();
        gs.memory_mut().load_words(&words);
        let frame_psm = [psm::CT32, psm::CT24, psm::CT16, psm::CT16S][rng.below(4) as usize];
        let depth_psm = [0, 1, 2, 0xa][rng.below(4) as usize];
        let mask = if rng.below(3) == 0 { rng.next() & 0xffff_ffff } else { 0 };
        gs.write_register(reg::FRAME_1, (u64::from(frame_psm) << 24) | (4 << 16) | (mask << 32));
        gs.write_register(reg::ZBUF_1, 64 | (depth_psm << 24) | (rng.below(4) / 3) << 32);
        gs.write_register(reg::SCISSOR_1, 3 | (250 << 16) | (5 << 32) | (240 << 48));
        let ate = rng.below(2);
        let test = ate
            | (rng.below(8) << 1)
            | (rng.below(256) << 4)
            | (rng.below(4) << 12)
            | (rng.below(3) / 2) << 14
            | (rng.below(2) << 15)
            | (u64::from(rng.below(5) != 0) << 16)
            | (rng.below(4) << 17);
        gs.write_register(reg::TEST_1, test);
        gs.write_register(reg::ALPHA_1, rng.below(256) | (rng.below(256) << 32));
        gs.write_register(reg::COLCLAMP, rng.below(2));
        gs.write_register(reg::PABE, rng.below(2));
        gs.write_register(reg::FBA_1, rng.below(2));
        gs.write_register(reg::FOGCOL, rng.next() & 0xff_ffff);
        gs.write_register(reg::PRMODECONT, 1);
        // A texture in any format, sometimes right where the frame is
        // drawn (render to texture), with random filtering, wrapping and
        // palette loads.
        let formats = [
            psm::CT32,
            psm::CT24,
            psm::CT16,
            psm::CT16S,
            psm::T8,
            psm::T4,
            psm::T8H,
            psm::T4HL,
            psm::T4HH,
            psm::Z32,
            psm::Z24,
            psm::Z16,
            psm::Z16S,
        ];
        let texture_psm = u64::from(formats[rng.below(formats.len() as u64) as usize]);
        let base = if rng.below(4) == 0 { 0 } else { rng.below(0x3000) };
        let tex0 = base
            | (1 + rng.below(8)) << 14
            | texture_psm << 20
            | rng.below(9) << 26
            | rng.below(9) << 30
            | rng.below(2) << 34
            | rng.below(4) << 35
            | rng.below(0x3000) << 37
            | [0, 1, 2, 0xa][rng.below(4) as usize] << 51
            | (rng.below(4) / 3) << 55
            | rng.below(32) << 56
            | [1, 1, 2, 3, 4, 5][rng.below(6) as usize] << 61;
        gs.write_register(reg::TEX0_1, tex0);
        gs.write_register(reg::TEX1_1, rng.next() & 0xfff_0000_01ff);
        let clamp = if rng.below(2) == 0 { rng.below(16) } else { rng.next() & 0xf_ffff_ffff };
        gs.write_register(reg::CLAMP_1, clamp);
        gs.write_register(reg::TEXA, rng.below(256) | rng.below(2) << 15 | rng.below(256) << 32);
        gs.write_register(reg::TEXCLUT, rng.below(64) | rng.below(64) << 6 | rng.below(64) << 12);
        for _ in 0..40 {
            let kind = [3, 3, 3, 4, 5, 6][rng.below(6) as usize];
            let attributes = rng.below(2) << 3
                | rng.below(2) << 4
                | rng.below(2) << 5
                | rng.below(2) << 6
                | rng.below(2) << 8;
            let fst = attributes & (1 << 8) != 0;
            gs.write_register(reg::PRIM, kind | attributes);
            let vertices = if kind == 6 { 2 } else { 3 + rng.below(3) };
            for _ in 0..vertices {
                let channel = |rng: &mut Rng| if rng.below(4) == 0 { 0xff } else { rng.below(256) };
                let rgba = channel(&mut rng)
                    | channel(&mut rng) << 8
                    | channel(&mut rng) << 16
                    | rng.below(256) << 24;
                // Q goes in with the colour; texel coordinates are floats,
                // mostly inside the texture, sometimes far outside.
                let float = |rng: &mut Rng| {
                    let range = if rng.below(8) == 0 { 40.0 } else { 1.5 };
                    ((rng.below(2000) as f32 / 1000.0 - 0.25) * range).to_bits()
                };
                let q = if rng.below(8) == 0 {
                    0
                } else {
                    (0.5 + rng.below(1000) as f32 / 400.0).to_bits()
                };
                gs.write_register(reg::RGBAQ, rgba | u64::from(q) << 32);
                if fst {
                    gs.write_register(reg::UV, rng.below(1 << 14) | rng.below(1 << 14) << 16);
                } else {
                    gs.write_register(
                        reg::ST,
                        u64::from(float(&mut rng)) | u64::from(float(&mut rng)) << 32,
                    );
                }
                let x = rng.below(300 * 16);
                let y = rng.below(280 * 16);
                let z = rng.below(1 << 24);
                gs.write_register(reg::XYZF2, x | y << 16 | z << 32 | rng.below(256) << 56);
            }
        }
    }

    #[test]
    fn untextured_primitives_match_the_cpu() {
        let Some(mut gpu) = gpu_gs() else { return };
        let mut cpu = Gs::default();
        for seed in 1..=16u64 {
            scene(&mut cpu, seed * 0x9e37_79b9);
            scene(&mut gpu, seed * 0x9e37_79b9);
            let (a, b) = (cpu.memory().words(), gpu.memory().words());
            let differing = a.iter().zip(b).filter(|(a, b)| a != b).count();
            assert_eq!(differing, 0, "scene {seed}");
        }
    }

    #[test]
    fn colour_planes_clamp_whatever_their_low_word() {
        use ps2_gs::draw::{PixelOps, PlaneSetup};
        let Ok(mut gpu) = crate::Gpu::new() else { return };
        let plane = |origin: i64| PlaneSetup { origin, dx: 0, dy: 0 };
        let primitive = Primitive {
            bounds: [0, 0, 0, 0],
            edges: None,
            planes: [
                plane((1 << 31) + (100 << 16)),
                plane(-(1 << 40)),
                plane(7 << 16),
                plane(200 << 16),
                plane(0),
                plane(0),
                plane(0),
                plane(0),
                plane(0),
            ],
            texture: None,
            palette: None,
            ops: PixelOps {
                frame: Buffer { base: 0, width: 1, psm: psm::CT32 },
                depth_buffer: Buffer { base: 0, width: 1, psm: psm::Z32 },
                frame_mask: 0,
                alpha_test: None,
                destination_alpha: None,
                depth: None,
                alpha: 0,
                fba: false,
                fogcol: None,
                blend: false,
                pabe: false,
                colclamp: false,
            },
        };
        // Bit 31 of a plane's low word set (a sign-extension trap), a
        // huge negative value, an exact one and an alpha.
        gpu.draw(&[(primitive, 0)], &[]).unwrap();
        let words = gpu.read_memory().unwrap();
        assert_eq!(words[0], 0xc8_07_00_ff);
    }
}
