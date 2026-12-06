//! ps2-gpu — the GS on the GPU, through Vulkan compute (see
//! `docs/gpu-renderer.md`).
//!
//! Besides `crates/jit`, this is the only crate allowed `unsafe`, and
//! inside it only `vk.rs` uses it: every Vulkan call goes through that
//! module's small safe interface (buffers, compute pipelines, submissions
//! that are waited for), whose module docs give the argument for why it
//! is sound. Shaders are WGSL in `shaders/`, compiled to SPIR-V and
//! validated by naga at build time.
//!
//! GS local memory lives in a GPU buffer. Pixels are written, read and
//! copied by compute shaders in every storage format, addressed from
//! [`ps2_gs::memory::Layout`] — the same description the CPU renderer's
//! addressing is built from — so both agree word for word. Drawing comes
//! in later milestones.

mod draw;
mod renderer;
mod vk;

pub use renderer::GpuRenderer;

use ps2_gs::memory::{Buffer, Layout, Table};
pub use vk::{Device, DeviceKind, Error};
use vk::{Memory, Pipeline, Step, Vulkan};

/// Words of GS local memory (4 MiB).
const WORDS: usize = ps2_gs::memory::WORDS;
/// Words of an 8 KiB page of local memory.
const PAGE_WORDS: usize = 2048;
/// Invocations per workgroup of the shaders.
const WORKGROUP: u32 = 64;
/// Bytes of the shaders' push constants (`Pixels` in `_pixels.wgsl`).
const PIXELS_BYTES: u32 = 17 * 4;
/// Uploads queued before they are submitted together (each is a dispatch;
/// a submission takes at most 64).
const QUEUED_UPLOADS: usize = 64;
/// Upload buffers used in turn (each as big as local memory).
const UPLOAD_BUFFERS: usize = 4;
/// Host slots for batch inputs ([`Gpu::draw`]) and for pushed pages
/// ([`Gpu::write_pages`]), used in turn: the CPU fills one while the GPU
/// still copies from the ones before.
const BATCH_SLOTS: usize = 4;
const PUSH_BUFFERS: usize = 2;

/// A set of 8 KiB pages of local memory, one bit each.
pub type Pages = [u64; WORDS / PAGE_WORDS / 64];

/// The runs of consecutive pages in `set`, as (first page, page count).
fn runs(set: &Pages) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for page in 0..WORDS / PAGE_WORDS {
        if set[page / 64] & (1 << (page % 64)) == 0 {
            continue;
        }
        match runs.last_mut() {
            Some((first, count)) if *first + *count == page => *count += 1,
            _ => runs.push((page, 1)),
        }
    }
    runs
}

/// A rectangle of pixels in a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left column.
    pub x: u32,
    /// Top line.
    pub y: u32,
    /// Width in pixels.
    pub columns: u32,
    /// Height in pixels.
    pub rows: u32,
}

impl Rect {
    /// Pixels in the rectangle.
    pub fn pixels(self) -> usize {
        self.columns as usize * self.rows as usize
    }
}

/// The GS's local memory on a GPU, and the shaders that work on it.
pub struct Gpu {
    vulkan: Vulkan,
    /// GS local memory.
    memory: vk::Buffer,
    /// Host-visible staging for data in and out (as big as memory).
    staging: vk::Buffer,
    /// GPU scratch as big as memory (copies).
    scratch: vk::Buffer,
    /// Host-visible copy of the pages a presented frame shows, read back
    /// without waiting ([`Gpu::start_page_read`]).
    shown: vk::Buffer,
    /// Host-visible data of uploads (each as big as memory), used in turn
    /// and kept apart from `staging`, so an upload waits neither for the
    /// ones before it nor for a push.
    uploads: [vk::Buffer; UPLOAD_BUFFERS],
    /// Host-visible copies of the pages [`Gpu::write_pages`] sends, used
    /// in turn (each as big as memory), so a push waits for neither a
    /// read back nor the push before it.
    pushes: [vk::Buffer; PUSH_BUFFERS],
    push_slot: usize,
    /// The upload buffer queued uploads use, and its bytes in use.
    upload_slot: usize,
    upload_used: usize,
    /// Uploads written to `uploads[upload_slot]` but not submitted yet:
    /// their push constants and workgroups ([`Gpu::submit_uploads`]).
    queued: Vec<(Vec<u8>, u32)>,
    /// Every page table ([`Table::ALL`]), one after the other.
    tables: vk::Buffer,
    /// Where each table starts in `tables`, by `Table as usize`.
    table_starts: [u32; Table::ALL.len()],
    write_pixels: Pipeline,
    read_pixels: Pipeline,
    draw: Pipeline,
    /// Primitive records for the draw shader (as big as memory).
    primitives: vk::Buffer,
    /// Expanded CLUT palettes for the draw shader.
    palettes: vk::Buffer,
    /// Per-tile primitive lists for the draw shader.
    bins: vk::Buffer,
    /// Host slots for batch inputs, used in turn so one can be filled
    /// while the GPU copies from the others.
    batch_staging: [vk::Buffer; BATCH_SLOTS],
    /// The slot the next batch uses.
    slot: usize,
    /// Scratch vectors of `draw`, kept to avoid allocating per batch.
    bytes: Vec<u8>,
    offsets: Vec<u32>,
    lists: Vec<u32>,
    fill: Vec<u32>,
    /// (tile, primitive) pairs of a batch.
    hits: Vec<(u32, u32)>,
}

impl std::fmt::Debug for Gpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gpu").field("device", &self.vulkan.name()).finish_non_exhaustive()
    }
}

impl Gpu {
    /// Opens the automatic choice of Vulkan device and sets up GS local
    /// memory (zeroed) on it.
    pub fn new() -> Result<Self, Error> {
        Self::on(None)
    }

    /// As [`Gpu::new`], on the device with `device` in its name (any case)
    /// if given: an error names the devices there are when none has.
    pub fn on(device: Option<&str>) -> Result<Self, Error> {
        let mut vulkan = Vulkan::new(device)?;
        let bytes = (WORDS * 4) as u64;
        let memory = vulkan.buffer(bytes, Memory::Device)?;
        let mut staging = vulkan.buffer(bytes, Memory::Readback)?;
        let scratch = vulkan.buffer(bytes, Memory::Device)?;
        let shown = vulkan.buffer(bytes, Memory::Readback)?;
        let uploads = buffers(&mut vulkan, bytes, Memory::Host)?;
        let mut table_starts = [0; Table::ALL.len()];
        let mut offsets = Vec::new();
        for table in Table::ALL {
            table_starts[table as usize] = offsets.len() as u32;
            offsets.extend(table.offsets().iter().map(|&offset| u32::from(offset)));
        }
        let tables = vulkan.buffer(offsets.len() as u64 * 4, Memory::Device)?;
        let write_pixels = vulkan.pipeline(
            include_bytes!(concat!(env!("OUT_DIR"), "/write_pixels.spv")),
            3,
            PIXELS_BYTES,
        )?;
        let read_pixels = vulkan.pipeline(
            include_bytes!(concat!(env!("OUT_DIR"), "/read_pixels.spv")),
            3,
            PIXELS_BYTES,
        )?;
        let draw = vulkan.pipeline(include_bytes!(concat!(env!("OUT_DIR"), "/draw.spv")), 6, 20)?;
        let primitives = vulkan.buffer(bytes, Memory::Device)?;
        let bins = vulkan.buffer(bytes, Memory::Device)?;
        let slot_bytes = draw::SLOT_BYTES as u64;
        let batch_staging = buffers(&mut vulkan, slot_bytes, Memory::Host)?;
        let pushes = buffers(&mut vulkan, bytes, Memory::Host)?;
        let palettes = vulkan.buffer((draw::PALETTES * 1024) as u64, Memory::Device)?;
        let table_bytes: Vec<u8> = offsets.iter().flat_map(|o| o.to_le_bytes()).collect();
        staging.write(0, &table_bytes);
        let size = tables.size();
        vulkan.submit(&[Step::Copy {
            from: &staging,
            from_offset: 0,
            to: &tables,
            to_offset: 0,
            size,
        }])?;
        staging.write(0, &vec![0; WORDS * 4]);
        vulkan.submit(&[Step::Copy {
            from: &staging,
            from_offset: 0,
            to: &memory,
            to_offset: 0,
            size: bytes,
        }])?;
        Ok(Self {
            vulkan,
            memory,
            staging,
            scratch,
            shown,
            uploads,
            pushes,
            push_slot: 0,
            upload_slot: 0,
            upload_used: 0,
            queued: Vec::new(),
            tables,
            table_starts,
            write_pixels,
            read_pixels,
            draw,
            primitives,
            palettes,
            bins,
            batch_staging,
            slot: 0,
            bytes: Vec::new(),
            offsets: Vec::new(),
            lists: Vec::new(),
            fill: Vec::new(),
            hits: Vec::new(),
        })
    }

    /// The device's name.
    pub fn device(&self) -> &str {
        self.vulkan.name()
    }

    /// The other Vulkan devices found, best first (`PS2_GPU_DEVICE` picks
    /// one by name); an unusable one says why.
    pub fn other_devices(&self) -> &[String] {
        self.vulkan.others()
    }

    /// Replaces all of local memory with `words`.
    ///
    /// # Panics
    ///
    /// If `words` is not exactly the size of local memory.
    pub fn write_memory(&mut self, words: &[u32]) -> Result<(), Error> {
        assert_eq!(words.len(), WORDS, "all of local memory");
        self.submit_uploads()?;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.vulkan.wait_free(&self.staging)?;
        self.staging.write(0, &bytes);
        let size = self.memory.size();
        self.vulkan.submit(&[Step::Copy {
            from: &self.staging,
            from_offset: 0,
            to: &self.memory,
            to_offset: 0,
            size,
        }])
    }

    /// All of local memory, read back from the GPU.
    pub fn read_memory(&mut self) -> Result<Vec<u32>, Error> {
        self.submit_uploads()?;
        let size = self.memory.size();
        self.vulkan.submit(&[Step::Copy {
            from: &self.memory,
            from_offset: 0,
            to: &self.staging,
            to_offset: 0,
            size,
        }])?;
        Ok(self.staging_words(WORDS))
    }

    /// Writes the pages in `set` from `words` (all of local memory, as the
    /// CPU has it) to the GPU, in one submission that runs after the work
    /// already submitted, without waiting for it.
    ///
    /// # Panics
    ///
    /// If `words` is not exactly the size of local memory.
    pub fn write_pages(&mut self, words: &[u32], set: &Pages) -> Result<(), Error> {
        assert_eq!(words.len(), WORDS, "all of local memory");
        self.submit_uploads()?;
        if set.iter().all(|&word| word == 0) {
            return Ok(());
        }
        let slot = self.push_slot;
        self.push_slot = (slot + 1) % PUSH_BUFFERS;
        self.vulkan.wait_free(&self.pushes[slot])?;
        let mut steps = Vec::new();
        for (first, count) in runs(set) {
            let (start, end) = (first * PAGE_WORDS, (first + count) * PAGE_WORDS);
            let bytes: Vec<u8> = words[start..end].iter().flat_map(|w| w.to_le_bytes()).collect();
            self.pushes[slot].write(start * 4, &bytes);
            steps.push((start as u64 * 4, bytes.len() as u64));
        }
        let steps: Vec<Step> = steps
            .iter()
            .map(|&(offset, size)| Step::Copy {
                from: &self.pushes[slot],
                from_offset: offset,
                to: &self.memory,
                to_offset: offset,
                size,
            })
            .collect();
        if steps.is_empty() { Ok(()) } else { self.vulkan.submit_async(&steps) }
    }

    /// Starts copying the pages in `set` out of GPU memory, after the work
    /// already submitted, without waiting for it (but for the copy before,
    /// if it is still running); [`Gpu::finish_page_read`] takes them.
    pub fn start_page_read(&mut self, set: &Pages) -> Result<(), Error> {
        self.submit_uploads()?;
        self.vulkan.wait_free(&self.shown)?;
        let steps: Vec<Step> = runs(set)
            .into_iter()
            .map(|(first, count)| Step::Copy {
                from: &self.memory,
                from_offset: (first * PAGE_WORDS * 4) as u64,
                to: &self.shown,
                to_offset: (first * PAGE_WORDS * 4) as u64,
                size: (count * PAGE_WORDS * 4) as u64,
            })
            .collect();
        if steps.is_empty() { Ok(()) } else { self.vulkan.submit_async(&steps) }
    }

    /// Whether the copy [`Gpu::start_page_read`] started is done (looks
    /// without waiting).
    pub fn page_read_done(&mut self) -> Result<bool, Error> {
        self.vulkan.retire()?;
        Ok(!self.shown.is_busy())
    }

    /// Puts the pages of `set` that [`Gpu::start_page_read`] copied into
    /// `words` (all of local memory), waiting for the copy if need be.
    ///
    /// # Panics
    ///
    /// If `words` is not exactly the size of local memory.
    pub fn finish_page_read(&mut self, words: &mut [u32], set: &Pages) -> Result<(), Error> {
        assert_eq!(words.len(), WORDS, "all of local memory");
        self.vulkan.wait_free(&self.shown)?;
        for (first, count) in runs(set) {
            let (start, end) = (first * PAGE_WORDS, (first + count) * PAGE_WORDS);
            let mut bytes = vec![0; (end - start) * 4];
            self.shown.read(start * 4, &mut bytes);
            for (word, chunk) in words[start..end].iter_mut().zip(bytes.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*chunk);
            }
        }
        Ok(())
    }

    /// Reads the pages in `set` from the GPU into `words` (all of local
    /// memory), in one submission.
    ///
    /// # Panics
    ///
    /// If `words` is not exactly the size of local memory.
    pub fn read_pages(&mut self, words: &mut [u32], set: &Pages) -> Result<(), Error> {
        assert_eq!(words.len(), WORDS, "all of local memory");
        self.submit_uploads()?;
        let runs = runs(set);
        let steps: Vec<Step> = runs
            .iter()
            .map(|&(first, count)| Step::Copy {
                from: &self.memory,
                from_offset: (first * PAGE_WORDS * 4) as u64,
                to: &self.staging,
                to_offset: (first * PAGE_WORDS * 4) as u64,
                size: (count * PAGE_WORDS * 4) as u64,
            })
            .collect();
        if steps.is_empty() {
            return Ok(());
        }
        self.vulkan.submit(&steps)?;
        for (first, count) in runs {
            let (start, end) = (first * PAGE_WORDS, (first + count) * PAGE_WORDS);
            let mut bytes = vec![0; (end - start) * 4];
            self.staging.read(start * 4, &mut bytes);
            for (word, chunk) in words[start..end].iter_mut().zip(bytes.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*chunk);
            }
        }
        Ok(())
    }

    /// Writes `count` pixels of `rect` in `buffer`, from pixel index
    /// `first` (row-major), out of `data`: pixel `first + n` is bits
    /// `[n·bits, n·bits + bits)`, little-endian, as host→local transfers
    /// deliver them. Pixels are written in parallel: where two pixels of
    /// the rectangle share an address (a rectangle wrapping onto itself),
    /// which one wins is not defined. The write runs after the work already
    /// submitted, without waiting for it.
    ///
    /// # Panics
    ///
    /// If the pixels are not all in the rectangle, `data` is too short or
    /// larger than local memory, or `bits` is not 4, 8, 16, 24 or 32.
    pub fn write_pixels(
        &mut self,
        buffer: Buffer,
        rect: Rect,
        first: u32,
        bits: u32,
        data: &[u8],
        count: u32,
    ) -> Result<(), Error> {
        assert!(matches!(bits, 4 | 8 | 16 | 24 | 32), "{bits} bits per pixel");
        assert!(first as usize + count as usize <= rect.pixels(), "pixels inside the rectangle");
        assert!(data.len() * 8 >= count as usize * bits as usize, "data for every pixel");
        assert!(data.len() <= WORDS * 4, "data that fits local memory");
        if count == 0 {
            return Ok(());
        }
        // Whole words, the last one padded.
        let mut words = data.to_vec();
        words.resize(data.len().next_multiple_of(4), 0);
        let full = self.upload_used + words.len() > self.uploads[self.upload_slot].size() as usize;
        if full || self.queued.len() == QUEUED_UPLOADS {
            self.submit_uploads()?;
        }
        if self.queued.is_empty() {
            // A buffer the GPU may still be reading from its last turn.
            self.vulkan.wait_free(&self.uploads[self.upload_slot])?;
        }
        let at = self.upload_used;
        self.uploads[self.upload_slot].write(at, &words);
        self.upload_used = at + words.len();
        let immediates = self.pixels(buffer, rect, first, count, bits, (at / 4) as u32);
        self.queued.push((immediates, count.div_ceil(WORKGROUP)));
        Ok(())
    }

    /// Submits the queued uploads, in order, in one submission. Uploads are
    /// queued rather than submitted one by one (games send many small
    /// ones, and each submission costs the GPU far more than a small
    /// upload); everything else that submits work calls this first, so the
    /// GPU sees all of it in the order it was asked for.
    fn submit_uploads(&mut self) -> Result<(), Error> {
        if self.queued.is_empty() {
            return Ok(());
        }
        let buffers = [&self.memory, &self.uploads[self.upload_slot], &self.tables];
        let steps: Vec<Step> = self
            .queued
            .iter()
            .map(|(immediates, groups)| Step::Dispatch {
                pipeline: &self.write_pixels,
                buffers: &buffers,
                immediates,
                groups: *groups,
            })
            .collect();
        self.vulkan.submit_async(&steps)?;
        self.queued.clear();
        self.upload_slot = (self.upload_slot + 1) % UPLOAD_BUFFERS;
        self.upload_used = 0;
        Ok(())
    }

    /// The pixels of `rect` in `buffer`, row-major, as `LocalMemory::read`
    /// gives them.
    ///
    /// # Panics
    ///
    /// If the rectangle has more pixels than local memory has words.
    pub fn read_pixels(&mut self, buffer: Buffer, rect: Rect) -> Result<Vec<u32>, Error> {
        let count = rect.pixels();
        assert!(count <= WORDS, "{count} pixels at once");
        if count == 0 {
            return Ok(Vec::new());
        }
        self.submit_uploads()?;
        let immediates = self.pixels(buffer, rect, 0, count as u32, 32, 0);
        self.vulkan.submit(&[Step::Dispatch {
            pipeline: &self.read_pixels,
            buffers: &[&self.memory, &self.staging, &self.tables],
            immediates: &immediates,
            groups: (count as u32).div_ceil(WORKGROUP),
        }])?;
        Ok(self.staging_words(count))
    }

    /// Copies a `columns × rows` rectangle from (`sx`, `sy`) of `source` to
    /// (`dx`, `dy`) of `destination`, as a local→local transfer does.
    /// Returns `false`, copying nothing, if the two touch a common 8 KiB
    /// page: the GS copies pixel by pixel in order, which a parallel copy
    /// only reproduces when no write can land on a pixel still to be read.
    ///
    /// # Panics
    ///
    /// If the rectangle has more pixels than local memory has words.
    pub fn copy(
        &mut self,
        source: Buffer,
        (sx, sy): (u32, u32),
        destination: Buffer,
        (dx, dy): (u32, u32),
        (columns, rows): (u32, u32),
    ) -> Result<bool, Error> {
        let from = Rect { x: sx, y: sy, columns, rows };
        let to = Rect { x: dx, y: dy, columns, rows };
        let count = from.pixels();
        assert!(count <= WORDS, "{count} pixels at once");
        if count == 0 {
            return Ok(true);
        }
        let (read, write) = (pages(source, from), pages(destination, to));
        if read.iter().zip(&write).any(|(a, b)| a & b != 0) {
            return Ok(false);
        }
        self.submit_uploads()?;
        let read_immediates = self.pixels(source, from, 0, count as u32, 32, 0);
        let write_immediates = self.pixels(destination, to, 0, count as u32, 32, 0);
        let groups = (count as u32).div_ceil(WORKGROUP);
        // Without waiting: the next use of `scratch` is a later submission,
        // which starts with a barrier on this one.
        self.vulkan.submit_async(&[
            Step::Dispatch {
                pipeline: &self.read_pixels,
                buffers: &[&self.memory, &self.scratch, &self.tables],
                immediates: &read_immediates,
                groups,
            },
            Step::Dispatch {
                pipeline: &self.write_pixels,
                buffers: &[&self.memory, &self.scratch, &self.tables],
                immediates: &write_immediates,
                groups,
            },
        ])?;
        Ok(true)
    }

    /// The push constants (`Pixels` in `_pixels.wgsl`) for `count` pixels
    /// of `rect` in `buffer` from index `first`, data at `bits` per pixel
    /// from word `data` of the data buffer.
    fn pixels(
        &self,
        buffer: Buffer,
        rect: Rect,
        first: u32,
        count: u32,
        bits: u32,
        data: u32,
    ) -> Vec<u8> {
        let layout = Layout::of(buffer.psm);
        [
            buffer.base,
            buffer.width,
            rect.x,
            rect.y,
            rect.columns,
            first,
            count,
            bits,
            self.table_starts[layout.table as usize],
            layout.page_width_shift,
            layout.page_height_shift,
            layout.width_shift,
            layout.unit_shift,
            layout.xor,
            layout.shift,
            layout.mask,
            data,
        ]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
    }

    /// The first `count` words of the staging buffer.
    fn staging_words(&self, count: usize) -> Vec<u32> {
        let mut bytes = vec![0; count * 4];
        self.staging.read(0, &mut bytes);
        bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect()
    }
}

/// The Vulkan devices on this machine, the one [`Gpu::new`] picks first
/// (unless `PS2_GPU_DEVICE` names another), then in the order it falls back
/// to them.
pub fn devices() -> Result<Vec<Device>, Error> {
    Vulkan::devices()
}

/// The 8 KiB pages of local memory a rectangle of `buffer` touches, as a
/// bit set (a buffer off a page boundary touches two for each of its own
/// pages). A page holds one page table's worth of pixels whatever the
/// format, so it is enough to visit each line of pages and each column of
/// pages of the rectangle.
fn pages(buffer: Buffer, rect: Rect) -> Pages {
    let layout = Layout::of(buffer.psm);
    let mut set = [0; WORDS / PAGE_WORDS / 64];
    let page_height = 1 << layout.page_height_shift;
    let columns =
        rect.x >> layout.page_width_shift..=(rect.x + rect.columns - 1) >> layout.page_width_shift;
    let wrap = ((WORDS as u32) << layout.unit_shift).wrapping_sub(1);
    let mut y = rect.y;
    while y < rect.y + rect.rows {
        let lines = (y >> layout.page_height_shift) * (buffer.width >> layout.width_shift);
        let units = (buffer.base + lines * 32) << (6 + layout.unit_shift);
        for column in columns.clone() {
            let unit = units.wrapping_add(column << (11 + layout.unit_shift)) & wrap;
            // A buffer need not start on a page boundary (textures and
            // transfers are placed in 256-byte blocks): its page then
            // covers the end of one memory page and the start of the next.
            let last = unit.wrapping_add((1 << (11 + layout.unit_shift)) - 1) & wrap;
            for page in [unit >> (11 + layout.unit_shift), last >> (11 + layout.unit_shift)] {
                set[page as usize / 64] |= 1 << (page % 64);
            }
        }
        y = (y / page_height + 1) * page_height;
    }
    set
}

/// `N` buffers of `bytes` each.
fn buffers<const N: usize>(
    vulkan: &mut Vulkan,
    bytes: u64,
    memory: Memory,
) -> Result<[vk::Buffer; N], Error> {
    let buffers: Vec<vk::Buffer> =
        (0..N).map(|_| vulkan.buffer(bytes, memory)).collect::<Result<_, _>>()?;
    Ok(buffers.try_into().unwrap_or_else(|_| unreachable!("{N} buffers")))
}

#[cfg(test)]
mod tests {
    use ps2_gs::{
        LocalMemory,
        memory::psm::{self, bits_per_pixel},
    };

    use super::*;

    /// The GPU, or `None` (with a note) where there is no usable Vulkan
    /// device, as on CI.
    fn gpu() -> Option<Gpu> {
        match Gpu::new() {
            Ok(gpu) => Some(gpu),
            Err(error) => {
                eprintln!("skipped: {error}");
                None
            }
        }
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

        fn below(&mut self, n: u32) -> u32 {
            (self.next() % u64::from(n)) as u32
        }
    }

    /// Every storage format.
    const FORMATS: [u8; 13] = [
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

    /// The same random contents in both memories.
    fn random_memory(gpu: &mut Gpu, rng: &mut Rng) -> LocalMemory {
        let words: Vec<u32> = (0..WORDS).map(|_| rng.next() as u32).collect();
        gpu.write_memory(&words).unwrap();
        let mut cpu = LocalMemory::default();
        cpu.load_words(&words);
        cpu
    }

    /// A rectangle inside a buffer of `width` units of format `psm`, so it
    /// does not wrap onto itself.
    fn rect(rng: &mut Rng, psm: u8, width: u32) -> Rect {
        let page_width = 1 << Layout::of(psm).page_width_shift;
        let span = (width << 6).max(page_width);
        let x = rng.below(span / 2);
        let columns = 1 + rng.below(span - x);
        Rect { x, y: rng.below(300), columns, rows: 1 + rng.below(70) }
    }

    /// A buffer of format `psm` at a random base, 2, 4 or 10 units wide.
    fn buffer(rng: &mut Rng, psm: u8) -> Buffer {
        Buffer { base: rng.below(0x3000), width: [2, 4, 10][rng.below(3) as usize], psm }
    }

    #[test]
    fn local_memory_round_trips() {
        let Some(mut gpu) = gpu() else { return };
        assert!(gpu.read_memory().unwrap().iter().all(|&w| w == 0), "starts zeroed");
        let words: Vec<u32> = (0..WORDS as u32).map(|n| n.wrapping_mul(0x9e37_79b9)).collect();
        gpu.write_memory(&words).unwrap();
        assert!(gpu.read_memory().unwrap() == words);
    }

    #[test]
    fn writes_match_the_cpu_in_every_format() {
        let Some(mut gpu) = gpu() else { return };
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut cpu = random_memory(&mut gpu, &mut rng);
        for psm in FORMATS {
            for _ in 0..3 {
                let buffer = buffer(&mut rng, psm);
                let rect = rect(&mut rng, psm, buffer.width);
                let bits = bits_per_pixel(psm);
                let count = rect.pixels() as u32;
                let bytes = (count as usize * bits as usize).div_ceil(8);
                let data: Vec<u8> = (0..bytes).map(|_| rng.next() as u8).collect();
                // In two pieces, split where a byte starts.
                let split = (count / 2) & !7;
                let split_bytes = (split * bits / 8) as usize;
                gpu.write_pixels(buffer, rect, 0, bits, &data[..split_bytes], split).unwrap();
                let rest = &data[split_bytes..];
                gpu.write_pixels(buffer, rect, split, bits, rest, count - split).unwrap();
                for n in 0..count {
                    let bit = u64::from(n) * u64::from(bits);
                    let value = (0..u64::from(bits)).fold(0u64, |value, k| {
                        let at = bit + k;
                        value | (u64::from((data[(at / 8) as usize] >> (at % 8)) & 1) << k)
                    });
                    let (x, y) = (rect.x + n % rect.columns, rect.y + n / rect.columns);
                    cpu.write(buffer, x, y, value as u32, 0);
                }
                let gpu_words = gpu.read_memory().unwrap();
                let differing = gpu_words.iter().zip(cpu.words()).filter(|(a, b)| a != b).count();
                assert_eq!(differing, 0, "format {psm:#x}, {rect:?}, {buffer:?}");
            }
        }
    }

    #[test]
    fn queued_uploads_land_in_order() {
        let Some(mut gpu) = gpu() else { return };
        let mut rng = Rng(0x0bad_cafe_f00d_d00d);
        let mut cpu = random_memory(&mut gpu, &mut rng);
        // More small uploads than one submission takes, onto two buffers
        // that share memory, so later uploads overwrite earlier ones.
        let buffers = [
            Buffer { base: 0x100, width: 4, psm: psm::CT32 },
            Buffer { base: 0x100, width: 4, psm: psm::CT16 },
        ];
        for n in 0..3 * QUEUED_UPLOADS + 5 {
            let buffer = buffers[n % 2];
            let bits = bits_per_pixel(buffer.psm);
            let rect = Rect {
                x: rng.below(200),
                y: rng.below(40),
                columns: 1 + rng.below(40),
                rows: 1 + rng.below(4),
            };
            let count = rect.pixels() as u32;
            let values: Vec<u32> =
                (0..count).map(|_| rng.next() as u32 & ((1u64 << bits) - 1) as u32).collect();
            let data: Vec<u8> = values
                .iter()
                .flat_map(|&v| v.to_le_bytes()[..bits as usize / 8].to_vec())
                .collect();
            gpu.write_pixels(buffer, rect, 0, bits, &data, count).unwrap();
            for (k, &value) in values.iter().enumerate() {
                let k = k as u32;
                cpu.write(buffer, rect.x + k % rect.columns, rect.y + k / rect.columns, value, 0);
            }
        }
        let gpu_words = gpu.read_memory().unwrap();
        let differing = gpu_words.iter().zip(cpu.words()).filter(|(a, b)| a != b).count();
        assert_eq!(differing, 0);
    }

    #[test]
    fn reads_match_the_cpu_in_every_format() {
        let Some(mut gpu) = gpu() else { return };
        let mut rng = Rng(0x0fed_cba9_8765_4321);
        let cpu = random_memory(&mut gpu, &mut rng);
        for psm in FORMATS {
            let buffer = buffer(&mut rng, psm);
            let rect = rect(&mut rng, psm, buffer.width);
            let pixels = gpu.read_pixels(buffer, rect).unwrap();
            for (n, &pixel) in pixels.iter().enumerate() {
                let (x, y) = (rect.x + n as u32 % rect.columns, rect.y + n as u32 / rect.columns);
                assert_eq!(pixel, cpu.read(buffer, x, y), "format {psm:#x} at ({x}, {y})");
            }
        }
    }

    #[test]
    fn copies_match_the_cpu_and_refuse_overlaps() {
        let Some(mut gpu) = gpu() else { return };
        let mut rng = Rng(42);
        let mut cpu = random_memory(&mut gpu, &mut rng);
        let source = Buffer { base: 0, width: 10, psm: psm::CT32 };
        let destination = Buffer { base: 0x2000, width: 4, psm: psm::Z32 };
        let (from, to, size) = ((13, 7), (40, 90), (100, 50));
        assert!(gpu.copy(source, from, destination, to, size).unwrap());
        for y in 0..size.1 {
            for x in 0..size.0 {
                let value = cpu.read(source, from.0 + x, from.1 + y);
                cpu.write(destination, to.0 + x, to.1 + y, value, 0);
            }
        }
        assert!(gpu.read_memory().unwrap() == cpu.words(), "copied like the CPU");
        assert!(!gpu.copy(source, (0, 0), source, (8, 0), (64, 4)).unwrap(), "overlapping");
        assert!(gpu.read_memory().unwrap() == cpu.words(), "and left alone");
    }

    #[test]
    fn pages_cover_what_a_rectangle_touches() {
        // CT32, 10 units wide: one line of pages is 10 pages.
        let buffer = Buffer { base: 0, width: 10, psm: psm::CT32 };
        let set = pages(buffer, Rect { x: 60, y: 30, columns: 10, rows: 4 });
        // Columns 0 and 1 of page lines 0 and 1: pages 0, 1, 10, 11.
        assert_eq!(set[0], (1 << 0) | (1 << 1) | (1 << 10) | (1 << 11));
        assert!(set[1..].iter().all(|&word| word == 0));
    }

    #[test]
    fn pages_move_between_the_cpu_and_the_gpu() {
        let Some(mut gpu) = gpu() else { return };
        let mut rng = Rng(7);
        let cpu: Vec<u32> = (0..WORDS).map(|_| rng.next() as u32).collect();
        // Every third page, and a long run.
        let mut set: Pages = [0; WORDS / PAGE_WORDS / 64];
        for page in (0..WORDS / PAGE_WORDS).filter(|p| p % 3 == 0 || (100..140).contains(p)) {
            set[page / 64] |= 1 << (page % 64);
        }
        gpu.write_pages(&cpu, &set).unwrap();
        let on_gpu = gpu.read_memory().unwrap();
        let mut back = vec![0u32; WORDS];
        gpu.read_pages(&mut back, &set).unwrap();
        for page in 0..WORDS / PAGE_WORDS {
            let range = page * PAGE_WORDS..(page + 1) * PAGE_WORDS;
            let sent = set[page / 64] & (1 << (page % 64)) != 0;
            let expected: &[u32] = if sent { &cpu[range.clone()] } else { &[0; PAGE_WORDS] };
            assert!(on_gpu[range.clone()] == *expected, "page {page} on the GPU");
            assert!(!sent || back[range.clone()] == cpu[range], "page {page} read back");
        }
    }
}
