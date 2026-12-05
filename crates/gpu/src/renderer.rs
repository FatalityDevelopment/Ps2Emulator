//! [`GpuRenderer`]: the GS's [`Renderer`] with local memory on the GPU.
//!
//! Two copies of local memory exist, the CPU renderer's and the GPU's,
//! kept apart per 8 KiB page:
//!
//! - `gpu_dirty`: pages the GPU drew into since they were last read back;
//!   the CPU copy is stale there. Anything the CPU renderer is about to
//!   read first *pulls* those pages (one submission copying only them).
//! - `cpu_dirty`: pages the CPU renderer wrote (transfers, the few
//!   primitives it still draws) since they were last sent; the GPU copy is
//!   stale there. A batch of draws first *pushes* those pages.
//!
//! The two sets never overlap: a CPU write pulls the pages it touches
//! first, and the GPU only draws after a push.
//!
//! Inside a `gpu_dirty` page, `fresh` marks the 256-byte blocks both copies
//! still agree on. Small uploads onto GPU pages (SOCOM II sends its
//! palettes that way every frame) are written to both copies, so loading
//! a CLUT from them needs no read back, and a page whose blocks are all
//! fresh again is in step as a whole.
//!
//! Drawing is queued as primitives and run as one batch on the GPU when
//! something needs the result or would disturb it: every other operation
//! that touches memory checks the pages involved against the ones pending
//! draws write or sample ([`GpuRenderer::flush_if_busy`]). Uploads and
//! local copies are the CPU renderer's own code on its copy, which is the
//! cheapest way to get the exact semantics (partial pixels, wrapping,
//! every format); the pages go to the GPU with the next batch. An upload
//! onto pages the GPU drew is the exception: reading those back would wait
//! for the GPU, so its data goes to the GPU's own upload shader instead
//! ([`GpuRenderer::gpu_upload`]). Primitives the GPU cannot draw (a
//! primitive still sampling what it writes) and every draw while a
//! transfer is in progress go to the CPU renderer, in order.
//!
//! A lost device or failed submission panics: the [`Renderer`] interface
//! has no way to report it and there is nothing to continue with.

use ps2_gs::{
    Frame, FrameSlot, LocalMemory,
    display::{self, Output},
    draw::{Draw, Primitive, Setup},
    memory::{Buffer, psm},
    renderer::{CpuRenderer, Renderer},
    texture::Tex0,
};

use crate::{Error, Gpu, Pages, Rect, WORDS, pages};

/// Every page.
const ALL: Pages = [!0; WORDS / 2048 / 64];
/// No page.
const NONE: Pages = [0; WORDS / 2048 / 64];
/// Pages of local memory.
const PAGES: usize = WORDS / 2048;
/// Every block of a page is fresh.
const ALL_BLOCKS: u32 = u32::MAX;
/// Side of the pixel cells every format's blocks are made of.
const CELL: u32 = 8;
/// The largest upload onto GPU pages also written to the CPU copy, in
/// bytes: palettes and small textures, which a CLUT load may read soon.
const MIRRORED_UPLOAD: usize = 4096;
/// Lines of a buffer a local→host transfer reads back ahead (the tallest
/// usual frame).
const FRAME_ROWS: u32 = 512;

fn any(set: &Pages) -> bool {
    set.iter().any(|&word| word != 0)
}

/// Whether `page` is in `set`.
fn has(set: &Pages, page: usize) -> bool {
    set[page / 64] & (1 << (page % 64)) != 0
}

/// The pages in `set`.
fn members(set: &Pages) -> impl Iterator<Item = usize> + '_ {
    (0..PAGES).filter(|&page| has(set, page))
}

fn overlap(a: &Pages, b: &Pages) -> bool {
    a.iter().zip(b).any(|(a, b)| a & b != 0)
}

fn add(set: &mut Pages, more: &Pages) {
    for (a, b) in set.iter_mut().zip(more) {
        *a |= b;
    }
}

/// The pages a rectangle of `buffer` touches (none if it is empty).
fn rect_pages(buffer: Buffer, rect: Rect) -> Pages {
    if rect.columns == 0 || rect.rows == 0 { NONE } else { pages(buffer, rect) }
}

/// `BITBLTBUF`, `TRXPOS` and `TRXREG` as the front end wrote them.
#[derive(Debug, Clone, Copy, Default)]
struct TransferRegisters {
    bitbltbuf: u64,
    trxpos: u64,
    trxreg: u64,
}

impl TransferRegisters {
    fn field(value: u64, shift: u32, mask: u64) -> u32 {
        ((value >> shift) & mask) as u32
    }

    /// The destination buffer and rectangle of a host→local or
    /// local→local transfer.
    fn destination(self) -> (Buffer, Rect) {
        let f = Self::field;
        let buffer = Buffer {
            base: f(self.bitbltbuf, 32, 0x3fff),
            width: f(self.bitbltbuf, 48, 0x3f),
            psm: f(self.bitbltbuf, 56, 0x3f) as u8,
        };
        let rect = Rect {
            x: f(self.trxpos, 32, 0x7ff),
            y: f(self.trxpos, 48, 0x7ff),
            columns: f(self.trxreg, 0, 0xfff),
            rows: f(self.trxreg, 32, 0xfff),
        };
        (buffer, rect)
    }

    /// The source buffer and rectangle of a local→local or local→host
    /// transfer.
    fn source(self) -> (Buffer, Rect) {
        let f = Self::field;
        let buffer = Buffer {
            base: f(self.bitbltbuf, 0, 0x3fff),
            width: f(self.bitbltbuf, 16, 0x3f),
            psm: f(self.bitbltbuf, 24, 0x3f) as u8,
        };
        let rect = Rect {
            x: f(self.trxpos, 0, 0x7ff),
            y: f(self.trxpos, 16, 0x7ff),
            columns: f(self.trxreg, 0, 0xfff),
            rows: f(self.trxreg, 32, 0xfff),
        };
        (buffer, rect)
    }
}

/// The pages a primitive touches: [`GpuRenderer::footprint`].
struct Footprint {
    /// Through the frame buffer (always written, perhaps under a mask).
    frame: Pages,
    /// Through the depth buffer, when the depth test reads it or writes it.
    depth: Pages,
    /// Whether depth is written.
    depth_written: bool,
    /// Through the texture.
    read: Pages,
}

impl Footprint {
    /// The pages written.
    fn written(&self) -> Pages {
        let mut written = self.frame;
        if self.depth_written {
            add(&mut written, &self.depth);
        }
        written
    }
}

/// `ZTST` that passes every pixel without reading depth.
const ZTST_ALWAYS: u8 = 1;

/// A host→local transfer whose data goes to the GPU's upload shader.
#[derive(Debug)]
struct Upload {
    buffer: Buffer,
    rect: Rect,
    bits: u32,
    /// Bytes the whole rectangle takes.
    wanted: usize,
    data: Vec<u8>,
    /// The pages it writes.
    pages: Pages,
    /// Whether the CPU copy gets the data too.
    mirrored: bool,
    /// Lines of pixels that may share addresses with other lines (a
    /// buffer narrower than a page, or a width that is not whole pages):
    /// the upload is then written a line of pages at a time, in order, as
    /// the GS writes it, each line of pages free of shared addresses.
    banded: bool,
}

/// The GS renderer with local memory on a GPU.
#[derive(Debug)]
pub struct GpuRenderer {
    cpu: CpuRenderer,
    gpu: Gpu,
    /// Pages the GPU wrote that the CPU copy lacks.
    gpu_dirty: Pages,
    /// Per `gpu_dirty` page, the blocks (bit per 64 words) whose CPU copy
    /// is current all the same; meaningless for other pages.
    fresh: Box<[u32; PAGES]>,
    /// Pages the CPU wrote that the GPU copy lacks.
    cpu_dirty: Pages,
    registers: TransferRegisters,
    /// Pages the active host→local transfer writes, when the CPU renderer
    /// does it.
    transfer_pages: Pages,
    /// The active host→local transfer, when the GPU does it.
    upload: Option<Upload>,
    /// Primitives queued for the GPU, drawn in order before anything else
    /// touches the pages they use.
    pending: Vec<(Primitive, u32)>,
    /// The palettes the pending primitives index, and the CLUT generation
    /// of the last one (so a palette is only copied when it changed).
    palettes: Vec<[u32; 256]>,
    palette_generation: Option<u64>,
    /// Pages the pending primitives write.
    written: Pages,
    /// And the pages their textures read.
    sampled: Pages,
    /// The frame and depth buffers the pending primitives use, with the
    /// pages each touches through that buffer's layout.
    layouts: Vec<(Buffer, Pages)>,
    /// Primitives drawn on the GPU.
    gpu_draws: u64,
    /// Read backs of GPU pages to the CPU copy (each waits for the GPU).
    read_backs: u64,
    /// A presented frame whose pages are on their way from the GPU, the
    /// pages, and the memory its frame is made from once they are here.
    presenting: Option<(Output, FrameSlot, Pages)>,
    shown: Box<LocalMemory>,
}

impl GpuRenderer {
    /// A renderer on the best Vulkan device, starting from `cpu`'s memory,
    /// CLUT and transfer state.
    pub fn new(cpu: CpuRenderer) -> Result<Self, Error> {
        Self::on(cpu, None)
    }

    /// As [`GpuRenderer::new`], on the device with `device` in its name if
    /// given (see [`Gpu::on`]).
    pub fn on(mut cpu: CpuRenderer, device: Option<&str>) -> Result<Self, Error> {
        let mut gpu = Gpu::on(device)?;
        gpu.write_memory(Renderer::memory(&mut cpu).words())?;
        Ok(Self {
            cpu,
            gpu,
            gpu_dirty: NONE,
            fresh: Box::new([0; PAGES]),
            cpu_dirty: NONE,
            registers: TransferRegisters::default(),
            transfer_pages: NONE,
            upload: None,
            pending: Vec::new(),
            palettes: Vec::new(),
            palette_generation: None,
            written: NONE,
            sampled: NONE,
            layouts: Vec::new(),
            gpu_draws: 0,
            read_backs: 0,
            presenting: None,
            shown: Box::default(),
        })
    }

    /// The device's name.
    pub fn device(&self) -> &str {
        self.gpu.device()
    }

    /// The other Vulkan devices found (see [`Gpu::other_devices`]).
    pub fn other_devices(&self) -> &[String] {
        self.gpu.other_devices()
    }

    /// Primitives drawn on the GPU so far.
    pub fn gpu_draws(&self) -> u64 {
        self.gpu_draws
    }

    /// Read backs of pages the GPU drew so far: each waits for the GPU.
    pub fn read_backs(&self) -> u64 {
        self.read_backs
    }

    /// Queues a primitive for the GPU, or returns `false` if it has to go
    /// to the CPU. The GPU runs the pixels of a primitive concurrently, so
    /// one sampling pages it writes itself (feedback) is split into bands
    /// of rows that do not ([`GpuRenderer::queue_rows`]). Primitives of a
    /// batch run concurrently too and only keep their order per pixel, so
    /// the batch is drawn first if this one samples pages an earlier one
    /// writes, or writes pages an earlier one samples, or touches frame or
    /// depth pages an earlier one touches through another buffer layout.
    ///
    /// Order per pixel only holds while every frame and depth word is
    /// reached from a single pixel position: through one buffer (base,
    /// width and format). Two layouts on the same pages put a word under
    /// two pixels, two invocations in different workgroups, and which one
    /// reaches it first is up to how the GPU schedules workgroups (it
    /// differs between GPUs). A primitive whose own frame and depth
    /// buffers share pages goes to the CPU for that reason.
    fn queue(&mut self, primitive: Primitive) -> bool {
        let footprint = Self::footprint(&primitive);
        let (frame, depth) = (primitive.ops.frame, primitive.ops.depth_buffer);
        if frame != depth && overlap(&footprint.frame, &footprint.depth) {
            return false;
        }
        let (written, read) = (footprint.written(), footprint.read);
        if overlap(&read, &written) {
            return self.queue_rows(primitive);
        }
        // Read after write, and write after read: pixels of one batch run
        // concurrently, so either order needs the batch drawn first; and
        // the same pages through two layouts (see above).
        if overlap(&read, &self.written)
            || overlap(&written, &self.sampled)
            || self.other_layout(frame, &footprint.frame)
            || self.other_layout(depth, &footprint.depth)
        {
            self.flush_draws();
        }
        add(&mut self.sampled, &read);
        add(&mut self.written, &written);
        self.add_layout(frame, &footprint.frame);
        self.add_layout(depth, &footprint.depth);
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

    /// Queues a primitive that samples pages it writes as bands of rows
    /// that do not, top to bottom (the CPU's order), halving bands until
    /// they are free of feedback; `false` if a single row still is (the
    /// CPU renderer then draws the whole primitive).
    fn queue_rows(&mut self, primitive: Primitive) -> bool {
        let mut bands = Vec::new();
        let [_, top, _, bottom] = primitive.bounds;
        if !Self::bands(&primitive, top, bottom, &mut bands) {
            return false;
        }
        for band in bands {
            let queued = self.queue(band);
            debug_assert!(queued, "bands are free of feedback");
        }
        true
    }

    /// Whether a pending primitive touches any of `set` through a buffer
    /// other than `buffer`.
    fn other_layout(&self, buffer: Buffer, set: &Pages) -> bool {
        self.layouts.iter().any(|(other, pages)| *other != buffer && overlap(pages, set))
    }

    /// Notes that the pending primitives touch `set` through `buffer`.
    fn add_layout(&mut self, buffer: Buffer, set: &Pages) {
        if !any(set) {
            return;
        }
        match self.layouts.iter_mut().find(|(other, _)| *other == buffer) {
            Some((_, pages)) => add(pages, set),
            None => self.layouts.push((buffer, *set)),
        }
    }

    /// Appends to `bands` rows `top..=bottom` of `primitive` as bands that
    /// sample none of the pages they write; `false` if impossible.
    fn bands(primitive: &Primitive, top: i32, bottom: i32, bands: &mut Vec<Primitive>) -> bool {
        let Some(band) = primitive.rows(top, bottom) else { return false };
        let (written, read) = Self::primitive_pages(&band);
        if !overlap(&read, &written) {
            bands.push(band);
            return true;
        }
        if top == bottom {
            return false;
        }
        let middle = top + (bottom - top) / 2;
        Self::bands(primitive, top, middle, bands)
            && Self::bands(primitive, middle + 1, bottom, bands)
    }

    /// Does a local→local copy on the GPU when that saves reading pages
    /// back (the source or destination was drawn on the GPU) and the
    /// parallel copy is exact (same pixel size, no shared page); returns
    /// whether it did.
    fn gpu_copy(&mut self) -> bool {
        let (source, from) = self.registers.source();
        let (destination, to) = self.registers.destination();
        let bits = psm::bits_per_pixel;
        if from.pixels() == 0 || bits(source.psm) != bits(destination.psm) {
            return false;
        }
        let (read, written) = (rect_pages(source, from), rect_pages(destination, to));
        let mut both = read;
        add(&mut both, &written);
        if !overlap(&both, &self.gpu_dirty) && !overlap(&both, &self.written) {
            return false;
        }
        // Pending draws touching either side come first, and the GPU needs
        // what the CPU wrote there.
        self.flush_if_busy(&both);
        self.push();
        let copied = self
            .gpu
            .copy(source, (from.x, from.y), destination, (to.x, to.y), (from.columns, from.rows))
            .expect("GPU copy");
        if !copied {
            return false;
        }
        self.gpu_drew(&written);
        // The CPU renderer's transfer state is idle, as after a copy.
        self.cpu.start_transfer(3);
        true
    }

    /// The upload of the host→local transfer just started, if the GPU
    /// should do it: it lands on pages the GPU drew (the CPU would have to
    /// read them back first, waiting for the GPU) and the upload shader
    /// writes it exactly (a format it takes, inside the buffer's width).
    /// Where two pixels share an address the GS keeps the later one and
    /// the shader would not decide, so such an upload is written in bands
    /// that share none, in order ([`GpuRenderer::upload_bands`]).
    fn gpu_upload(&self) -> Option<Upload> {
        let (buffer, rect) = self.registers.destination();
        let touched = rect_pages(buffer, rect);
        let drawn = overlap(&touched, &self.gpu_dirty) || overlap(&touched, &self.written);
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
        if !drawn || !known.contains(&buffer.psm) {
            return None;
        }
        let bits = psm::bits_per_pixel(buffer.psm);
        let wanted = (rect.pixels() * bits as usize).div_ceil(8);
        let inside = u64::from(rect.x) + u64::from(rect.columns) <= u64::from(buffer.width) * 64;
        if rect.pixels() == 0 || !inside || wanted > WORDS * 4 || rect.y + rect.rows > 2048 {
            return None;
        }
        // Page (row, column) of the buffer is page row·per_row + column
        // in memory, so two page positions of the rectangle meet when it
        // spans more than one page row and more columns of pages than a
        // row holds (a width that is not whole pages, or narrower than
        // one); and it must not reach round local memory onto itself.
        let layout = ps2_gs::memory::Layout::of(buffer.psm);
        let per_row = buffer.width >> layout.width_shift;
        let (ph, pw) = (layout.page_height_shift, layout.page_width_shift);
        let (top, bottom) = (rect.y >> ph, (rect.y + rect.rows - 1) >> ph);
        let (left, right) = (rect.x >> pw, (rect.x + rect.columns - 1) >> pw);
        let apart = top == bottom || right - left < per_row;
        // Bands after the first start on a line of pages: at a whole byte.
        let whole_bytes =
            bits.is_multiple_of(8) || rect.columns.is_multiple_of(2) || rect.y.is_multiple_of(2);
        if !apart && !whole_bytes {
            return None;
        }
        let extent =
            if apart { (bottom - top) * per_row + right - left + 2 } else { right - left + 2 };
        (extent as usize <= WORDS / 2048).then(|| Upload {
            buffer,
            rect,
            bits,
            wanted,
            data: Vec::with_capacity(wanted),
            pages: touched,
            mirrored: wanted <= MIRRORED_UPLOAD,
            banded: !apart,
        })
    }

    /// Sends the upload's data so far to the GPU. The CPU renderer took
    /// the same data only to keep its transfer state
    /// ([`CpuRenderer::skip_transfer`]); its copy of those pages is stale
    /// now. If the transfer is not complete (something
    /// needs memory first), the CPU renderer does the rest on pages read
    /// back, as for any other upload.
    fn finish_upload(&mut self) {
        let Some(upload) = self.upload.take() else { return };
        // Draws using the pages were flushed when it started; the GPU needs
        // what the CPU wrote anywhere.
        self.push();
        let count = (upload.data.len() * 8 / upload.bits as usize).min(upload.rect.pixels());
        for (first, end) in Self::upload_bands(&upload, count) {
            let skip = first * upload.bits as usize / 8;
            self.gpu
                .write_pixels(
                    upload.buffer,
                    upload.rect,
                    first as u32,
                    upload.bits,
                    &upload.data[skip..],
                    (end - first) as u32,
                )
                .expect("GPU upload");
        }
        if upload.mirrored {
            // Both copies took the same pixels: pages in step stay so, and
            // blocks written whole are in step now.
            let whole = if count == upload.rect.pixels() && !upload.banded {
                Self::whole_blocks(&upload)
            } else {
                Vec::new()
            };
            for block in whole {
                self.fresh[block / 32] |= 1 << (block % 32);
            }
            self.settle(&upload.pages);
        } else {
            for page in members(&upload.pages) {
                if !has(&self.gpu_dirty, page) {
                    self.fresh[page] = 0;
                }
            }
            add(&mut self.gpu_dirty, &upload.pages);
        }
        if upload.data.len() < upload.wanted {
            self.transfer_pages = upload.pages;
            self.cpu_write(&upload.pages);
        }
    }

    /// The pixel ranges (row-major indices) of the first `count` pixels of
    /// `upload` to write one after the other: all at once, or a line of
    /// pages at a time for a banded upload. Each line of pages is a whole
    /// number of bytes (pages are at least 32 lines high).
    fn upload_bands(upload: &Upload, count: usize) -> Vec<(usize, usize)> {
        if !upload.banded {
            return vec![(0, count)];
        }
        let Rect { y, columns, rows, .. } = upload.rect;
        let height = 1 << ps2_gs::memory::Layout::of(upload.buffer.psm).page_height_shift;
        let mut bands = Vec::new();
        let mut line = y;
        while line < y + rows {
            let next = ((line / height + 1) * height).min(y + rows);
            let (first, end) = ((line - y) * columns, (next - y) * columns);
            let (first, end) = (first as usize, (end as usize).min(count));
            if first >= end {
                break;
            }
            bands.push((first, end));
            line = next;
        }
        bands
    }

    /// Marks the pages in `set` as drawn on the GPU: the CPU copy is stale
    /// in every block of them.
    fn gpu_drew(&mut self, set: &Pages) {
        for page in members(set) {
            self.fresh[page] = 0;
        }
        add(&mut self.gpu_dirty, set);
    }

    /// Takes the pages of `set` whose blocks are all fresh out of
    /// `gpu_dirty`: both copies agree on them.
    fn settle(&mut self, set: &Pages) {
        for page in members(set) {
            if self.fresh[page] == ALL_BLOCKS {
                self.gpu_dirty[page / 64] &= !(1 << (page % 64));
            }
        }
    }

    /// The blocks a complete upload writes every bit of: a format whose
    /// pixels fill their words, and every pixel of the block inside the
    /// rectangle (no two pixels share an address, [`Self::gpu_upload`]).
    fn whole_blocks(upload: &Upload) -> Vec<usize> {
        let full =
            [psm::CT32, psm::CT16, psm::CT16S, psm::T8, psm::T4, psm::Z32, psm::Z16, psm::Z16S];
        if !full.contains(&upload.buffer.psm) {
            return Vec::new();
        }
        // Blocks are 8×8-pixel cells or whole multiples of them, aligned, so
        // a block is written whole when all its cells are: 2048 bits make
        // 32 / bits_per_pixel cells.
        let Rect { x, y, columns, rows } = upload.rect;
        let (left, top) = (x.next_multiple_of(CELL), y.next_multiple_of(CELL));
        let (right, bottom) = ((x + columns) / CELL * CELL, (y + rows) / CELL * CELL);
        let mut blocks: Vec<usize> = Vec::new();
        for row in (top..bottom).step_by(CELL as usize) {
            for column in (left..right).step_by(CELL as usize) {
                blocks.push(ps2_gs::memory::word_address(upload.buffer, column, row) / 64);
            }
        }
        blocks.sort_unstable();
        let cells = 32 / upload.bits as usize;
        blocks.chunk_by(|a, b| a == b).filter(|run| run.len() == cells).map(|run| run[0]).collect()
    }

    /// Whether every block of `rect` of `buffer` (a CLUT load) is current
    /// in the CPU copy.
    fn clut_current(&self, buffer: Buffer, rect: Rect, set: &Pages) -> bool {
        if !overlap(set, &self.gpu_dirty) {
            return true;
        }
        // One pixel of each aligned 8×8 cell the rectangle touches: a cell
        // lies inside one block.
        let Rect { x, y, columns, rows } = rect;
        let (left, top) = (x / CELL * CELL, y / CELL * CELL);
        (top..y + rows).step_by(CELL as usize).all(|row| {
            (left..x + columns).step_by(CELL as usize).all(|column| {
                let at = (column.max(x), row.max(y));
                let block = ps2_gs::memory::word_address(buffer, at.0, at.1) / 64;
                let page = block / 32;
                !has(&self.gpu_dirty, page) || self.fresh[page] & (1 << (block % 32)) != 0
            })
        })
    }

    /// The pages a primitive writes, and the pages its texture reads.
    fn primitive_pages(primitive: &Primitive) -> (Pages, Pages) {
        let footprint = Self::footprint(primitive);
        (footprint.written(), footprint.read)
    }

    /// The pages a primitive touches, by buffer.
    fn footprint(primitive: &Primitive) -> Footprint {
        let [left, top, right, bottom] = primitive.bounds;
        let rect = Rect {
            x: left as u32,
            y: top as u32,
            columns: (right - left + 1) as u32,
            rows: (bottom - top + 1) as u32,
        };
        let frame = pages(primitive.ops.frame, rect);
        // The depth buffer is read unless the test always passes.
        let (depth, depth_written) = match primitive.ops.depth {
            Some((_, method, write)) if write || method != ZTST_ALWAYS => {
                (pages(primitive.ops.depth_buffer, rect), write)
            }
            _ => (NONE, false),
        };
        let mut read = NONE;
        if let Some(texture) = &primitive.texture {
            let [columns, rows] = texture.region;
            for (x0, x1) in columns.into_iter().flatten() {
                for (y0, y1) in rows.into_iter().flatten() {
                    let rect = Rect { x: x0, y: y0, columns: x1 - x0 + 1, rows: y1 - y0 + 1 };
                    add(&mut read, &pages(texture.buffer, rect));
                }
            }
        }
        Footprint { frame, depth, depth_written, read }
    }

    /// Draws the queued primitives, after sending the pages the CPU wrote.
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
        let written = self.written;
        self.gpu_drew(&written);
        self.written = NONE;
        self.sampled = NONE;
        self.layouts.clear();
        self.finish_present(false);
    }

    /// The pages the display areas of `output` show.
    fn shown_pages(output: &Output) -> Pages {
        let mut shown = NONE;
        for area in output.areas() {
            let rect = Rect { x: area.x, y: area.y, columns: area.width, rows: area.lines };
            add(&mut shown, &rect_pages(area.buffer, rect));
        }
        shown
    }

    /// Puts the frame being presented in its slot once its pages are here
    /// (`wait`: waiting for them).
    fn finish_present(&mut self, wait: bool) {
        if self.presenting.is_none() {
            return;
        }
        if !wait && !self.gpu.page_read_done().expect("GPU fence") {
            return;
        }
        let Some((output, slot, pages)) = self.presenting.take() else { return };
        self.gpu
            .finish_page_read(self.shown.raw_words_mut(), &pages)
            .expect("GPU memory read back");
        slot.put(display::output(&self.shown, output));
    }

    /// Draws the queued primitives if they write or read any of `set`
    /// (sampled, or the depth a depth test reads).
    fn flush_if_busy(&mut self, set: &Pages) {
        if overlap(set, &self.written)
            || overlap(set, &self.sampled)
            || self.layouts.iter().any(|(_, pages)| overlap(set, pages))
        {
            self.flush_draws();
        }
    }

    /// Sends the pages the CPU wrote to the GPU.
    fn push(&mut self) {
        if any(&self.cpu_dirty) {
            let words = Renderer::memory(&mut self.cpu).words();
            self.gpu.write_pages(words, &self.cpu_dirty).expect("GPU memory upload");
            self.cpu_dirty = NONE;
        }
    }

    /// Brings the CPU copy of the pages in `set` up to date.
    fn cpu_read(&mut self, set: &Pages) {
        self.cpu_read_more(set, &NONE);
    }

    /// As [`GpuRenderer::cpu_read`], also bringing up to date, in the same
    /// read back, the pages of `more` that no pending draw writes: pages
    /// likely to be read next, fetched while the GPU is waited for anyway.
    fn cpu_read_more(&mut self, set: &Pages, more: &Pages) {
        if overlap(set, &self.written) {
            self.flush_draws();
        }
        let need: Pages =
            std::array::from_fn(|n| (set[n] | (more[n] & !self.written[n])) & self.gpu_dirty[n]);
        if any(&need) {
            let words = Renderer::memory_mut(&mut self.cpu).raw_words_mut();
            self.gpu.read_pages(words, &need).expect("GPU memory read back");
            self.read_backs += 1;
            for (dirty, done) in self.gpu_dirty.iter_mut().zip(&need) {
                *dirty &= !done;
            }
        }
    }

    /// Prepares the CPU renderer to write the pages in `set` (reading
    /// them too: pixels share words): pending draws using them are drawn,
    /// the pages are current, and they will be sent to the GPU.
    fn cpu_write(&mut self, set: &Pages) {
        self.flush_if_busy(set);
        self.cpu_read(set);
        add(&mut self.cpu_dirty, set);
    }

    /// The pages a primitive the CPU draws may write: the frame and depth
    /// buffers inside the scissor.
    fn draw_pages(draw: &Draw) -> Pages {
        let r = draw.registers();
        let f = TransferRegisters::field;
        let width = f(r.frame, 16, 0x3f);
        let rect = Rect {
            x: f(r.scissor, 0, 0x7ff),
            y: f(r.scissor, 32, 0x7ff),
            columns: (f(r.scissor, 16, 0x7ff) + 1).saturating_sub(f(r.scissor, 0, 0x7ff)),
            rows: (f(r.scissor, 48, 0x7ff) + 1).saturating_sub(f(r.scissor, 32, 0x7ff)),
        };
        let frame =
            Buffer { base: f(r.frame, 0, 0x1ff) * 32, width, psm: f(r.frame, 24, 0x3f) as u8 };
        let depth = Buffer {
            base: f(r.zbuf, 0, 0x1ff) * 32,
            width,
            psm: psm::Z32 | f(r.zbuf, 24, 0xf) as u8,
        };
        let mut set = rect_pages(frame, rect);
        add(&mut set, &rect_pages(depth, rect));
        set
    }
}

impl Renderer for GpuRenderer {
    fn draw(&mut self, draw: &Draw) -> bool {
        self.finish_upload();
        // While a transfer is in progress, draws and the transfer's data
        // interleave exactly as on the CPU.
        // What the CPU renderer will touch if it has to draw this.
        let (reads, writes) = match draw.setup() {
            Setup::Nothing => return true,
            Setup::Primitive(primitive) => {
                if self.cpu.transfers_quiet() && self.queue(primitive) {
                    return true;
                }
                // Depth the test only reads must be current too.
                let footprint = Self::footprint(&primitive);
                let writes = footprint.written();
                let mut reads = writes;
                add(&mut reads, &footprint.depth);
                add(&mut reads, &footprint.read);
                (reads, writes)
            }
            Setup::Unsupported => (ALL, Self::draw_pages(draw)),
        };
        // Pending draws that sample or depth-test the pages the CPU writes
        // must run first: they would see its pixels otherwise.
        self.flush_if_busy(&writes);
        self.cpu_read(&reads);
        let drawn = self.cpu.draw(draw);
        if drawn {
            add(&mut self.cpu_dirty, &writes);
        }
        drawn
    }

    fn write_tex0(&mut self, tex0: Tex0, texclut: u64) {
        self.finish_upload();
        // A CLUT load reads a few pixels.
        if let Some((buffer, x, y, columns, rows)) = self.cpu.clut_load_region(tex0, texclut) {
            let rect = Rect { x, y, columns, rows };
            let set = rect_pages(buffer, rect);
            if overlap(&set, &self.written) {
                self.flush_draws();
            }
            if !self.clut_current(buffer, rect, &set) {
                self.cpu_read(&set);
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
        self.finish_upload();
        let mut touched = NONE;
        self.transfer_pages = NONE;
        match direction & 3 {
            0 => {
                if let Some(upload) = self.gpu_upload() {
                    // Draws using the pages go first.
                    self.flush_if_busy(&upload.pages);
                    self.upload = Some(upload);
                    self.cpu.start_transfer(direction);
                    return;
                }
                let (buffer, rect) = self.registers.destination();
                touched = rect_pages(buffer, rect);
                self.transfer_pages = touched;
            }
            2 => {
                if self.gpu_copy() {
                    return;
                }
                let (buffer, rect) = self.registers.destination();
                touched = rect_pages(buffer, rect);
                let (buffer, rect) = self.registers.source();
                add(&mut touched, &rect_pages(buffer, rect));
            }
            1 => {
                // Games read back a few pixels at a time, often dozens of
                // reads in a row over the frame with nothing drawn between
                // them (SOCOM II: strips of 1×4 pixels, ~26 per frame).
                // Each read back waits for the GPU, so the first one fetches
                // the lines of the buffer a frame covers.
                let (buffer, rect) = self.registers.source();
                let frame = Rect { x: 0, y: 0, columns: buffer.width * 64, rows: FRAME_ROWS };
                self.cpu_read_more(&rect_pages(buffer, rect), &rect_pages(buffer, frame));
            }
            _ => {}
        }
        // A copy writes only its destination, but reading the source
        // needs it current; marking both for the GPU is harmless.
        if any(&touched) {
            self.cpu_write(&touched);
        }
        self.cpu.start_transfer(direction);
    }

    fn write_transfer(&mut self, bytes: &[u8]) {
        if let Some(upload) = &mut self.upload {
            let room = upload.wanted - upload.data.len();
            upload.data.extend_from_slice(&bytes[..bytes.len().min(room)]);
            let complete = upload.data.len() == upload.wanted;
            // The pixels go to the GPU. A mirrored upload writes the CPU
            // copy too; otherwise it is stale on these pages from
            // `finish_upload` on, so only the transfer's state moves.
            if upload.mirrored {
                self.cpu.write_transfer(bytes);
            } else {
                self.cpu.skip_transfer(bytes);
            }
            if complete {
                self.finish_upload();
            }
            return;
        }
        // Data lands on pages a batch may have sent already.
        if any(&self.transfer_pages) {
            add(&mut self.cpu_dirty, &self.transfer_pages);
        }
        self.cpu.write_transfer(bytes);
    }

    fn download_qwords(&self) -> u32 {
        self.cpu.download_qwords()
    }

    fn read_download(&mut self) -> Option<u128> {
        self.cpu.read_download()
    }

    fn transfers_quiet(&mut self) -> bool {
        self.cpu.transfers_quiet()
    }

    fn memory(&mut self) -> &ps2_gs::LocalMemory {
        self.finish_upload();
        self.cpu_read(&ALL);
        self.cpu.memory()
    }

    fn memory_mut(&mut self) -> &mut ps2_gs::LocalMemory {
        self.finish_upload();
        self.cpu_write(&ALL);
        self.cpu.memory_mut()
    }

    /// Reads back only the pages the read circuits show, not all of
    /// memory: games display one buffer while they draw the next, so this
    /// rarely waits for the draws queued.
    fn frame(&mut self, output: &Output) -> Option<Frame> {
        self.finish_upload();
        self.cpu_read(&Self::shown_pages(output));
        display::output(Renderer::memory(&mut self.cpu), *output)
    }

    /// Reads the shown pages back without waiting for the GPU: the frame
    /// goes into `slot` once they arrive (at the latest when the next one
    /// is asked for), so frames keep their order.
    fn present(&mut self, output: &Output, slot: &FrameSlot) {
        self.finish_present(true);
        self.finish_upload();
        let shown = Self::shown_pages(output);
        if !overlap(&shown, &self.gpu_dirty) && !overlap(&shown, &self.written) {
            // The CPU copy is current there.
            slot.put(display::output(Renderer::memory(&mut self.cpu), *output));
            return;
        }
        if overlap(&shown, &self.written) {
            self.flush_draws();
        }
        // The GPU copy is current once what the CPU wrote is sent.
        self.push();
        self.gpu.start_page_read(&shown).expect("GPU memory read back");
        self.presenting = Some((*output, slot.clone(), shown));
    }

    fn reset(&mut self) {
        self.finish_present(true);
        self.finish_upload();
        self.flush_draws();
        self.cpu.reset();
        self.registers = TransferRegisters::default();
        self.transfer_pages = NONE;
    }

    fn to_cpu(&mut self) -> CpuRenderer {
        self.finish_present(true);
        self.finish_upload();
        self.cpu_read(&ALL);
        self.cpu.to_cpu()
    }
    fn restore(&mut self, state: CpuRenderer) {
        self.finish_present(true);
        self.finish_upload();
        self.flush_draws();
        self.cpu.restore(state);
        // All of memory is the CPU's now; the GPU gets it before it draws.
        self.gpu_dirty = NONE;
        self.cpu_dirty = ALL;
        let (bitbltbuf, trxpos, trxreg) = self.cpu.transfer_registers();
        self.registers = TransferRegisters { bitbltbuf, trxpos, trxreg };
        // A host→local transfer under way goes on on the CPU.
        self.transfer_pages = if self.cpu.quiet() {
            NONE
        } else {
            let (buffer, rect) = self.registers.destination();
            rect_pages(buffer, rect)
        };
        self.palette_generation = None;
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
    fn a_restored_state_goes_on_as_on_the_cpu() {
        // A state from a GPU that drew and is half way through an upload,
        // loaded into a GPU that drew something else: both go on as the
        // CPU does from the same state.
        let Some(mut saved) = gpu_gs() else { return };
        let Some(mut loaded) = gpu_gs() else { return };
        let sprite = |gs: &mut Gs, colour: u64, right: u64| {
            gs.write_register(reg::FRAME_1, 4 << 16);
            gs.write_register(reg::SCISSOR_1, 255 << 16 | 127 << 48);
            gs.write_register(reg::PRIM, 6);
            gs.write_register(reg::RGBAQ, colour);
            gs.write_register(reg::XYZF2, 0);
            gs.write_register(reg::XYZF2, (right * 16) | (100 * 16) << 16);
        };
        sprite(&mut saved, 0x8012_3456, 200);
        sprite(&mut loaded, 0x8065_4321, 150);
        begin(&mut saved, 0, 4, psm::CT32, (10, 10), (64, 4));
        send(&mut saved, &pattern(64 * 4 * 2, 1));
        let mut w = ps2_state::Writer::new();
        saved.save_state(&mut w);
        let state = w.into_bytes();
        let mut cpu = Gs::default();
        for gs in [&mut loaded, &mut cpu] {
            gs.load_state(&mut ps2_state::Reader::new(&state)).unwrap();
        }
        for gs in [&mut saved, &mut loaded, &mut cpu] {
            send(gs, &pattern(64 * 4 * 2, 2));
            sprite(gs, 0x8000_ff00, 100);
        }
        let words = cpu.memory().words().to_vec();
        assert!(saved.memory().words() == words.as_slice(), "the saved GPU differs");
        assert!(loaded.memory().words() == words.as_slice(), "the loaded GPU differs");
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
    fn uploads_onto_drawn_pages_match_the_cpu() {
        // The GPU draws a sprite, then uploads land on its pages (so they
        // go to the GPU's upload shader): whole ones, and ones cut by a
        // draw part way, mid-pixel for 24 and 4 bits.
        same_memory(|gs| {
            gs.write_register(reg::FRAME_1, 4 << 16);
            gs.write_register(reg::SCISSOR_1, 255 << 16 | 127 << 48);
            let sprite = |gs: &mut Gs, colour: u64| {
                gs.write_register(reg::PRIM, 6);
                gs.write_register(reg::RGBAQ, colour);
                gs.write_register(reg::XYZF2, 0);
                gs.write_register(reg::XYZF2, (200 * 16) | (100 * 16) << 16);
            };
            sprite(gs, 0x8012_3456);
            for (n, (format, (w, h), cut)) in [
                (psm::CT32, (64, 8), 2048),
                (psm::CT24, (50, 20), 1001),
                (psm::T4, (64, 32), 333),
                (psm::CT16, (33, 7), 99),
            ]
            .into_iter()
            .enumerate()
            {
                let bytes = (w * h * u64::from(psm::bits_per_pixel(format))).div_ceil(8) as usize;
                let data = pattern(bytes, n as u8 + 7);
                begin(gs, 0, 4, format, (3 + n as u64, 5), (w, h));
                send(gs, &data[..cut.min(bytes)]);
                sprite(gs, 0x4000_ff00 + n as u64);
                send(gs, &data[cut.min(bytes)..]);
            }
        });
    }

    #[test]
    fn uploads_whose_lines_share_addresses_match_the_cpu() {
        // Onto drawn pages (so the GPU does them): T8 and T4 one unit wide
        // (half a page, so the second line of pages lands on the first),
        // T8 three units wide (a page and a half), whole and cut by a draw.
        same_memory(|gs| {
            gs.write_register(reg::FRAME_1, 4 << 16);
            gs.write_register(reg::SCISSOR_1, 255 << 16 | 255 << 48);
            let sprite = |gs: &mut Gs, colour: u64| {
                gs.write_register(reg::PRIM, 6);
                gs.write_register(reg::RGBAQ, colour);
                gs.write_register(reg::XYZF2, 0);
                gs.write_register(reg::XYZF2, (256 * 16) | (256 * 16) << 16);
            };
            sprite(gs, 0x8012_3456);
            for (n, (format, units, (x, y), (w, h), cut)) in [
                (psm::T8, 1, (0, 0), (64, 128), usize::MAX),
                (psm::T8, 1, (0, 5), (64, 150), 3000),
                (psm::T4, 1, (0, 3), (64, 300), usize::MAX),
                (psm::T4, 1, (0, 0), (63, 300), 5000),
                (psm::T8, 3, (10, 7), (180, 100), usize::MAX),
            ]
            .into_iter()
            .enumerate()
            {
                let bytes = (w * h * u64::from(psm::bits_per_pixel(format))).div_ceil(8) as usize;
                let data = pattern(bytes, n as u8 + 3);
                begin(gs, 0x40, units, format, (x, y), (w, h));
                send(gs, &data[..cut.min(bytes)]);
                sprite(gs, 0x4000_ff00 + n as u64);
                send(gs, &data[cut.min(bytes)..]);
            }
        });
    }

    /// Whether no two of pixels `first..end` (row-major) of `rect` in
    /// `buffer` share an address: each keeps the value written to it.
    fn apart(buffer: Buffer, rect: Rect, (first, end): (usize, usize)) -> bool {
        let mut memory = ps2_gs::LocalMemory::default();
        let mask = (1u64 << psm::bits_per_pixel(buffer.psm)) - 1;
        let at = |n: usize| (rect.x + n as u32 % rect.columns, rect.y + n as u32 / rect.columns);
        let value = |n: usize| {
            let mut z = (n as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) & mask) as u32
        };
        for n in first..end {
            let (x, y) = at(n);
            memory.write(buffer, x, y, value(n), 0);
        }
        (first..end).all(|n| {
            let (x, y) = at(n);
            memory.read(buffer, x, y) == value(n)
        })
    }

    #[test]
    fn bands_of_uploads_whose_lines_share_addresses_share_none() {
        // T8 and T4 one unit wide (half a page: the second line of pages
        // lands on the first) and T8 three units wide (a page and a half).
        for (format, units, (x, y), (columns, rows)) in [
            (psm::T8, 1, (0, 0), (64, 128)),
            (psm::T8, 1, (0, 5), (64, 150)),
            (psm::T4, 1, (0, 3), (64, 300)),
            (psm::T4, 1, (0, 0), (63, 300)),
            (psm::T8, 3, (10, 7), (180, 100)),
        ] {
            let buffer = Buffer { base: 0x40, width: units, psm: format };
            let rect = Rect { x, y, columns, rows };
            let bits = psm::bits_per_pixel(format);
            let wanted = (rect.pixels() * bits as usize).div_ceil(8);
            let upload = Upload {
                buffer,
                rect,
                bits,
                wanted,
                data: Vec::new(),
                pages: NONE,
                mirrored: false,
                banded: true,
            };
            assert!(!apart(buffer, rect, (0, rect.pixels())), "{format:#x}: lines share addresses");
            let bands = GpuRenderer::upload_bands(&upload, rect.pixels());
            assert_eq!(bands.first().map(|b| b.0), Some(0));
            assert_eq!(bands.last().map(|b| b.1), Some(rect.pixels()));
            for (band, next) in bands.iter().zip(bands.iter().skip(1)) {
                assert_eq!(band.1, next.0, "bands follow each other");
            }
            for band in bands {
                assert!(apart(buffer, rect, band), "{format:#x}: band {band:?}");
                assert_eq!(band.0 * bits as usize % 8, 0, "a band starts on a byte");
            }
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
            let kind = [0, 1, 2, 3, 3, 3, 4, 5, 6][rng.below(9) as usize];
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
            line: None,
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

    /// Draws, uploads, local copies and downloads mixed on the same pages,
    /// an upload even cut by a draw half way: returns what was downloaded.
    fn mixed(gs: &mut Gs, seed: u64) -> Vec<u128> {
        let mut rng = Rng(seed);
        let words: Vec<u32> = (0..ps2_gs::memory::WORDS).map(|_| rng.next() as u32).collect();
        gs.memory_mut().load_words(&words);
        let frame_psm = if rng.below(2) == 0 { psm::CT32 } else { psm::CT16 };
        gs.write_register(reg::FRAME_1, (u64::from(frame_psm) << 24) | (4 << 16));
        gs.write_register(reg::SCISSOR_1, 255 << 16 | 127 << 48);
        gs.write_register(reg::PRMODECONT, 1);
        let mut downloaded = Vec::new();
        for _ in 0..60 {
            match rng.below(5) {
                0 | 1 => {
                    gs.write_register(reg::PRIM, 3 | rng.below(2) << 6);
                    gs.write_register(reg::ALPHA_1, 0x44);
                    for _ in 0..3 {
                        gs.write_register(reg::RGBAQ, rng.next() & 0xffff_ffff);
                        let (x, y) = (rng.below(280 * 16), rng.below(140 * 16));
                        gs.write_register(reg::XYZF2, x | y << 16);
                    }
                }
                2 => {
                    let psm = [psm::CT32, psm::CT16, psm::T8][rng.below(3) as usize];
                    let (w, h) = (1 + rng.below(100), 1 + rng.below(40));
                    let bytes = (w * h * u64::from(psm::bits_per_pixel(psm))).div_ceil(8) as usize;
                    begin(gs, 0, 4, psm, (rng.below(150), rng.below(80)), (w, h));
                    let data = pattern(bytes, rng.next() as u8);
                    let cut = if rng.below(3) == 0 { bytes / 2 } else { bytes };
                    send(gs, &data[..cut]);
                    if cut < bytes {
                        gs.write_register(reg::PRIM, 6);
                        gs.write_register(reg::RGBAQ, 0x8000_ff00);
                        gs.write_register(reg::XYZF2, (60 * 16) | (30 * 16) << 16);
                        gs.write_register(reg::XYZF2, (90 * 16) | (50 * 16) << 16);
                        send(gs, &data[cut..]);
                    }
                }
                3 => {
                    // Local to local, between formats of the same size.
                    let at = |rng: &mut Rng| (rng.below(150), rng.below(70));
                    let (sx, sy) = at(&mut rng);
                    let (dx, dy) = at(&mut rng);
                    gs.write_register(
                        reg::BITBLTBUF,
                        (4 << 16)
                            | (u64::from(frame_psm) << 24)
                            | (4 << 48)
                            | u64::from(frame_psm) << 56,
                    );
                    gs.write_register(reg::TRXPOS, sx | sy << 16 | dx << 32 | dy << 48);
                    gs.write_register(reg::TRXREG, 40 | 30 << 32);
                    gs.write_register(reg::TRXDIR, 2);
                }
                _ => {
                    gs.write_register(reg::BITBLTBUF, (4 << 16) | (u64::from(frame_psm) << 24));
                    gs.write_register(reg::TRXPOS, rng.below(100) | rng.below(60) << 16);
                    gs.write_register(reg::TRXREG, 33 | 20 << 32);
                    gs.write_register(reg::TRXDIR, 1);
                    while gs.download_qwords() > 0 {
                        downloaded.push(gs.read_download());
                    }
                }
            }
        }
        downloaded
    }

    /// `gs` with its renderer on a thread of its own.
    fn threaded(mut gs: Gs) -> Gs {
        use ps2_gs::threaded::ThreadedRenderer;
        let made = gs.set_renderer(|cpu| {
            let renderer = ThreadedRenderer::new(Box::new(cpu));
            Ok::<_, Error>(Box::new(renderer) as Box<dyn Renderer>)
        });
        made.expect("no error to make");
        gs
    }

    #[test]
    fn renderers_on_a_thread_match_direct_calls() {
        // The CPU renderer on a thread, and the GPU renderer on one (the
        // GPU renderer is rebuilt from a CPU copy inside the wrapper).
        let mut direct = Gs::default();
        let mut cpu = threaded(Gs::default());
        let mut gpu = gpu_gs().map(|mut gs| {
            use ps2_gs::threaded::ThreadedRenderer;
            let made = gs.set_renderer(|cpu| {
                GpuRenderer::new(cpu)
                    .map(|r| Box::new(ThreadedRenderer::new(Box::new(r))) as Box<dyn Renderer>)
            });
            made.expect("the device opened once already");
            gs
        });
        for seed in 1..=12u64 {
            let expected = mixed(&mut direct, seed * 77);
            assert!(mixed(&mut cpu, seed * 77) == expected, "CPU downloads, scene {seed}");
            if let Some(gpu) = &mut gpu {
                assert!(mixed(gpu, seed * 77) == expected, "GPU downloads, scene {seed}");
            }
            // Memory is compared every other scene, so commands also stay
            // queued across scenes.
            if seed % 2 == 0 {
                assert!(direct.memory().words() == cpu.memory().words(), "CPU, scene {seed}");
                if let Some(gpu) = &mut gpu {
                    assert!(direct.memory().words() == gpu.memory().words(), "GPU, scene {seed}");
                }
            }
        }
    }

    /// Starts a local→host transfer of a 1×4-pixel strip at (`x`, `y`) of
    /// a 640-pixel-wide `CT32` frame at block `base`, and reads it.
    fn download_strip(renderer: &mut GpuRenderer, base: u64, (x, y): (u64, u64)) {
        renderer.set_transfer_register(reg::BITBLTBUF, (10 << 16) | base);
        renderer.set_transfer_register(reg::TRXPOS, x | y << 16);
        renderer.set_transfer_register(reg::TRXREG, 1 | 4 << 32);
        renderer.start_transfer(1);
        while renderer.download_qwords() > 0 {
            renderer.read_download();
        }
    }

    #[test]
    fn frames_presented_without_waiting_are_the_ones_asked_for() {
        // Sprites drawn on the GPU, presented, then drawn over: each frame
        // shows memory as it was when it was asked for, as on the CPU.
        let Some(mut gpu) = gpu_gs() else { return };
        let mut cpu = Gs::default();
        let mut expected = Vec::new();
        for gs in [&mut cpu, &mut gpu] {
            // Circuit 1, opaque, shows a 64×2 CT32 buffer at block 0.
            gs.write64(0x0000, 0xff21);
            gs.write64(0x0070, 1 << 9);
            gs.write64(0x0080, (63u64 << 32) | (1u64 << 44));
            gs.write_register(reg::FRAME_1, 1 << 16);
            gs.write_register(reg::SCISSOR_1, 63 << 16 | 1 << 48);
        }
        let sprite = |gs: &mut Gs, colour: u64| {
            gs.write_register(reg::PRIM, 6);
            gs.write_register(reg::RGBAQ, colour);
            gs.write_register(reg::XYZF2, 0);
            gs.write_register(reg::XYZF2, (64 * 16) | (2 * 16) << 16);
        };
        for (asked, colour) in [0x80ff_0000, 0x8000_ff00, 0x8000_00ff].into_iter().enumerate() {
            sprite(&mut cpu, colour);
            expected.push(cpu.frame());
            sprite(&mut gpu, colour);
            gpu.present();
            // Out by now: the frame asked for before, if not this one
            // already; never one asked for later or out of order.
            let (number, frame) = gpu.presented_after(0).unwrap_or((0, None));
            let number = number as usize;
            assert!(number == asked || number == asked + 1, "frame {number} after {asked}");
            if number > 0 {
                assert_eq!(frame, expected[number - 1], "frame {number}");
            }
        }
        assert_ne!(expected[1], expected[2]);
    }

    #[test]
    fn palettes_uploaded_onto_gpu_pages_load_without_a_read_back() {
        use ps2_gs::draw::reg;
        let Ok(mut renderer) = GpuRenderer::new(CpuRenderer::default()) else { return };
        let mut cpu = CpuRenderer::default();
        // As if the GPU had drawn all of memory.
        renderer.gpu_dirty = ALL;
        // A 16×16 CT32 palette at block 0x100, one unit wide.
        let palette = pattern(16 * 16 * 4, 9);
        let tex0 = Tex0::new((u64::from(psm::T8) << 20) | (0x100 << 37) | (1 << 61));
        for r in [&mut renderer as &mut dyn Renderer, &mut cpu] {
            r.set_transfer_register(reg::BITBLTBUF, (1 << 48) | (0x100 << 32));
            r.set_transfer_register(reg::TRXPOS, 0);
            r.set_transfer_register(reg::TRXREG, (16 << 32) | 16);
            r.start_transfer(0);
            r.write_transfer(&palette);
            r.write_tex0(tex0, 0);
        }
        assert_eq!(renderer.read_backs(), 0);
        assert_eq!(renderer.cpu.palette(tex0, 0).1, cpu.palette(tex0, 0).1);
        // The rest of the page is still the GPU's.
        let page = rect_pages(
            Buffer { base: 0x100, width: 1, psm: psm::CT32 },
            Rect { x: 0, y: 0, columns: 1, rows: 1 },
        );
        assert!(overlap(&renderer.gpu_dirty, &page));
        // Once the GPU draws there, the palette is read back.
        renderer.gpu_drew(&page);
        renderer.write_tex0(tex0, 0);
        assert_eq!(renderer.read_backs(), 1);
    }

    #[test]
    fn a_page_uploaded_whole_is_in_step_again() {
        use ps2_gs::draw::reg;
        let Ok(mut renderer) = GpuRenderer::new(CpuRenderer::default()) else { return };
        renderer.gpu_dirty = ALL;
        // Two CT32 uploads of 32×32 at blocks 0x100 and 0x110 write all of
        // a page's 32 blocks (a page is 64×32).
        for base in [0x100, 0x110] {
            renderer.set_transfer_register(reg::BITBLTBUF, (1 << 48) | (base << 32));
            renderer.set_transfer_register(reg::TRXPOS, 0);
            renderer.set_transfer_register(reg::TRXREG, (32 << 32) | 32);
            renderer.start_transfer(0);
            renderer.write_transfer(&pattern(32 * 32 * 4, base as u8));
        }
        renderer.finish_upload();
        assert!(!has(&renderer.gpu_dirty, 0x100 / 32), "page 8 is in step");
        assert!(has(&renderer.gpu_dirty, 0x100 / 32 + 1), "page 9 was not written");
    }

    #[test]
    fn reads_of_a_few_pixels_fetch_the_frame_at_once() {
        let Ok(mut renderer) = GpuRenderer::new(CpuRenderer::default()) else { return };
        // As if the GPU had drawn the whole of a 640×448 frame at block
        // 4480 and a texture far after it.
        let frame = Buffer { base: 4480, width: 10, psm: psm::CT32 };
        let whole = Rect { x: 0, y: 0, columns: 640, rows: 448 };
        let texture = Buffer { base: 12000, width: 4, psm: psm::CT32 };
        let texture = rect_pages(texture, Rect { x: 0, y: 0, columns: 64, rows: 32 });
        renderer.gpu_dirty = rect_pages(frame, whole);
        add(&mut renderer.gpu_dirty, &texture);
        // A pending draw writes the frame's bottom right page.
        let corner = rect_pages(frame, Rect { x: 600, y: 440, columns: 1, rows: 1 });
        renderer.written = corner;
        // Strips all over the frame, away from that page: one read back.
        for at in [(317, 17), (320, 17), (295, 58), (146, 164), (25, 224), (600, 400)] {
            download_strip(&mut renderer, 4480, at);
        }
        assert_eq!(renderer.read_backs(), 1);
        // The written page and the texture's were left alone, the rest of
        // the frame was read.
        assert!(overlap(&renderer.gpu_dirty, &corner));
        assert!(overlap(&renderer.gpu_dirty, &texture));
        let mut rest = rect_pages(frame, whole);
        for ((page, corner), texture) in rest.iter_mut().zip(&corner).zip(&texture) {
            *page &= !(corner | texture);
        }
        assert!(!overlap(&renderer.gpu_dirty, &rest), "the rest of the frame was read");
    }

    /// An untextured 8×8 sprite at the origin of `frame`, with `depth`
    /// as its depth test (largest depth, `ZTST`, writes) on `depth_buffer`.
    fn sprite(frame: Buffer, depth_buffer: Buffer, depth: Option<(u32, u8, bool)>) -> Primitive {
        use ps2_gs::draw::{PixelOps, PlaneSetup};
        let plane = |origin: i64| PlaneSetup { origin, dx: 0, dy: 0 };
        Primitive {
            bounds: [0, 0, 7, 7],
            edges: None,
            line: None,
            planes: [
                plane(10 << 16),
                plane(20 << 16),
                plane(30 << 16),
                plane(40 << 16),
                plane(5 << 16),
                plane(0),
                plane(0),
                plane(0),
                plane(0),
            ],
            texture: None,
            palette: None,
            ops: PixelOps {
                frame,
                depth_buffer,
                frame_mask: 0,
                alpha_test: None,
                destination_alpha: None,
                depth,
                alpha: 0,
                fba: false,
                fogcol: None,
                blend: false,
                pabe: false,
                colclamp: false,
            },
        }
    }

    #[test]
    fn one_batch_reaches_a_page_through_one_layout_only() {
        let Ok(mut renderer) = GpuRenderer::new(CpuRenderer::default()) else { return };
        let ct32 = Buffer { base: 0, width: 1, psm: psm::CT32 };
        let ct16 = Buffer { base: 0, width: 1, psm: psm::CT16 };
        let elsewhere = Buffer { base: 64, width: 1, psm: psm::Z32 };
        let on_frame = Buffer { base: 0, width: 1, psm: psm::Z32 };
        let pending = |renderer: &GpuRenderer| renderer.pending.len();
        // The same layout twice, and a depth buffer on other pages: one
        // batch.
        assert!(renderer.queue(sprite(ct32, elsewhere, None)));
        assert!(renderer.queue(sprite(ct32, elsewhere, Some((u32::MAX, 2, true)))));
        assert_eq!(pending(&renderer), 2);
        // The same pages as a 16-bit frame: its pixels are other words, so
        // the batch is drawn first.
        assert!(renderer.queue(sprite(ct16, elsewhere, None)));
        assert_eq!((pending(&renderer), renderer.gpu_draws()), (1, 2));
        // Depth that always passes and is not written touches nothing.
        assert!(renderer.queue(sprite(ct16, on_frame, Some((u32::MAX, 1, false)))));
        assert_eq!(pending(&renderer), 2);
        // A depth test reading the frame's own pages through another
        // layout: the primitive's pixels would race each other.
        assert!(!renderer.queue(sprite(ct16, on_frame, Some((u32::MAX, 2, false)))));
        assert!(!renderer.queue(sprite(ct32, on_frame, Some((u32::MAX, 1, true)))));
        assert_eq!(pending(&renderer), 2);
    }

    /// Sprites in a 256-pixel-wide frame at block 0 that switch between
    /// 32-, 24- and 16-bit formats, with depth buffers on the frame's own
    /// pages or apart: the same words under different pixels. Uploads land
    /// on the depth buffers now and then.
    fn layout_scene(gs: &mut Gs, seed: u64) {
        let mut rng = Rng(seed);
        let words: Vec<u32> = (0..ps2_gs::memory::WORDS).map(|_| rng.next() as u32).collect();
        gs.memory_mut().load_words(&words);
        gs.write_register(reg::SCISSOR_1, 255 << 16 | 255 << 48);
        for _ in 0..48 {
            if rng.below(4) == 0 {
                let base = [0, 64 * 32][rng.below(2) as usize];
                let (w, h) = (1 + rng.below(64), 1 + rng.below(64));
                begin(gs, base, 4, psm::Z32, (rng.below(150), rng.below(150)), (w, h));
                send(gs, &pattern((w * h * 4) as usize, rng.next() as u8));
            }
            let frame_psm = [psm::CT32, psm::CT24, psm::CT16, psm::CT16S][rng.below(4) as usize];
            gs.write_register(reg::FRAME_1, (u64::from(frame_psm) << 24) | (4 << 16));
            let depth_base = [0, 64][rng.below(2) as usize];
            let depth_psm = [0, 1, 2, 0xa][rng.below(4) as usize];
            let zmsk = rng.below(2);
            gs.write_register(reg::ZBUF_1, depth_base | depth_psm << 24 | zmsk << 32);
            // ZTE with any ZTST, or no depth test.
            gs.write_register(reg::TEST_1, rng.below(2) << 16 | rng.below(4) << 17);
            gs.write_register(reg::PRIM, 6);
            let channel = |rng: &mut Rng| rng.below(256);
            let rgba = channel(&mut rng)
                | channel(&mut rng) << 8
                | channel(&mut rng) << 16
                | channel(&mut rng) << 24;
            gs.write_register(reg::RGBAQ, rgba);
            let (x, y) = (rng.below(200), rng.below(200));
            let (w, h) = (1 + rng.below(96), 1 + rng.below(96));
            let z = rng.below(1 << 16);
            gs.write_register(reg::XYZ2, x << 4 | y << 20 | z << 32);
            gs.write_register(reg::XYZ2, (x + w) << 4 | (y + h) << 20 | z << 32);
        }
    }

    #[test]
    fn uploads_wait_for_draws_reading_their_depth() {
        same_memory(|gs| {
            let sprite = |gs: &mut Gs, rgba: u64, z: u64| {
                gs.write_register(reg::PRIM, 6);
                gs.write_register(reg::RGBAQ, rgba);
                gs.write_register(reg::XYZ2, z << 32);
                gs.write_register(reg::XYZ2, (32 << 4) | (32 << 20) | z << 32);
            };
            gs.write_register(reg::SCISSOR_1, 255 << 16 | 255 << 48);
            gs.write_register(reg::FRAME_1, 4 << 16);
            // Depth 100 drawn on the GPU (ZTST always), then drawn: an
            // upload onto its frame comes next.
            gs.write_register(reg::ZBUF_1, 64);
            gs.write_register(reg::TEST_1, 1 << 16 | 1 << 17);
            sprite(gs, 0xff, 100);
            begin(gs, 0, 4, psm::CT32, (0, 0), (4, 4));
            send(gs, &pattern(64, 1));
            // A sprite whose depth test (GEQUAL, no writes) fails against
            // that depth, still pending when an upload replaces the depth
            // with zeros: it must test against 100.
            gs.write_register(reg::ZBUF_1, 64 | 1 << 32);
            gs.write_register(reg::TEST_1, 1 << 16 | 2 << 17);
            sprite(gs, 0xff00, 50);
            begin(gs, 64 * 32, 4, psm::Z32, (0, 0), (32, 32));
            send(gs, &[0; 32 * 32 * 4]);
        });
    }

    #[test]
    fn primitives_the_cpu_draws_wait_for_draws_sampling_their_pages() {
        same_memory(|gs| {
            gs.write_register(reg::SCISSOR_1, 255 << 16 | 255 << 48);
            gs.write_register(reg::PRMODECONT, 1);
            // A 16×16 texture at page 64.
            begin(gs, 64 * 32, 1, psm::CT32, (0, 0), (16, 16));
            send(gs, &pattern(16 * 16 * 4, 7));
            // A pending GPU sprite on the frame at page 0 samples it
            // (decal, UV given).
            gs.write_register(reg::FRAME_1, 4 << 16);
            gs.write_register(reg::ZBUF_1, 128 | 1 << 32);
            gs.write_register(reg::TEST_1, 1 << 16 | 1 << 17);
            let tex0 = (64 * 32) | 1 << 14 | 4 << 26 | 4 << 30 | 1 << 34 | 1 << 35;
            gs.write_register(reg::TEX0_1, tex0);
            gs.write_register(reg::PRIM, 6 | 1 << 4 | 1 << 8);
            gs.write_register(reg::UV, 0);
            gs.write_register(reg::XYZ2, 0);
            gs.write_register(reg::UV, (16 << 4) | (16 << 4) << 16);
            gs.write_register(reg::XYZ2, (16 << 4) | (16 << 4) << 16);
            // Then a sprite onto the texture's page whose depth buffer is
            // on that page too: the CPU draws it, and the pending sprite
            // must still sample the texture as it was.
            gs.write_register(reg::FRAME_1, 64 | 1 << 16);
            gs.write_register(reg::ZBUF_1, 64);
            gs.write_register(reg::TEST_1, 1 << 16 | 2 << 17);
            gs.write_register(reg::PRIM, 6);
            gs.write_register(reg::RGBAQ, 0x8000_ff00);
            gs.write_register(reg::XYZ2, 0xffff_ffff << 32);
            gs.write_register(reg::XYZ2, (16 << 4) | (16 << 4) << 16 | 0xffff_ffff << 32);
        });
    }

    #[test]
    fn layouts_sharing_pages_match_the_cpu() {
        let Some(mut gpu) = gpu_gs() else { return };
        let mut cpu = Gs::default();
        for seed in 1..=24u64 {
            layout_scene(&mut cpu, seed * 0x2545_f491);
            layout_scene(&mut gpu, seed * 0x2545_f491);
            let (a, b) = (cpu.memory().words(), gpu.memory().words());
            let differing = a.iter().zip(b).filter(|(a, b)| a != b).count();
            assert_eq!(differing, 0, "scene {seed}");
        }
    }

    #[test]
    fn mixed_draws_and_transfers_match_the_cpu() {
        let Some(mut gpu) = gpu_gs() else { return };
        let mut cpu = Gs::default();
        for seed in 1..=12u64 {
            let (a, b) = (mixed(&mut cpu, seed * 77), mixed(&mut gpu, seed * 77));
            assert!(a == b, "downloads, scene {seed}");
            assert!(cpu.memory().words() == gpu.memory().words(), "memory, scene {seed}");
        }
    }
}
