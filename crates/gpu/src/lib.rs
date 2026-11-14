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
//! This is the first step (milestone 3): GS local memory lives in a GPU
//! buffer, and host→local uploads of 32-bit pixels are swizzled into it by
//! a compute shader that must agree word for word with
//! [`ps2_gs::LocalMemory::write`]. Drawing comes in later milestones.

mod vk;

pub use vk::Error;
use vk::{Buffer, Memory, Pipeline, Step, Vulkan};

/// Words of GS local memory (4 MiB).
const WORDS: usize = ps2_gs::memory::WORDS;
/// Invocations per workgroup of the shaders.
const WORKGROUP: u32 = 64;

/// A host→local upload of 32-bit pixels (`PSMCT32`) into a rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Upload32 {
    /// Buffer base in 256-byte blocks (`DBP`).
    pub base: u32,
    /// Buffer width in 64-pixel units (`DBW`).
    pub width: u32,
    /// Left column of the rectangle.
    pub x: u32,
    /// Top line of the rectangle.
    pub y: u32,
    /// Width of the rectangle in pixels.
    pub columns: u32,
    /// Height of the rectangle in pixels.
    pub rows: u32,
}

impl Upload32 {
    /// The push constants of `upload_32.wgsl`.
    fn immediates(self) -> Vec<u8> {
        [self.base, self.width, self.x, self.y, self.columns, self.rows]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }
}

/// The GS's local memory on a GPU, and the shaders that work on it.
pub struct Gpu {
    vulkan: Vulkan,
    /// GS local memory.
    memory: Buffer,
    /// Host-visible staging for uploads and readbacks (as big as memory).
    staging: Buffer,
    /// Word offsets inside a `PSMCT32` page, `[y * 64 + x]`.
    page_32: Buffer,
    upload_32: Pipeline,
}

impl std::fmt::Debug for Gpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gpu").field("device", &self.vulkan.name()).finish_non_exhaustive()
    }
}

impl Gpu {
    /// Opens the most capable Vulkan device and sets up GS local memory
    /// (zeroed) on it.
    pub fn new() -> Result<Self, Error> {
        let mut vulkan = Vulkan::new()?;
        let bytes = (WORDS * 4) as u64;
        let memory = vulkan.buffer(bytes, Memory::Device)?;
        let mut staging = vulkan.buffer(bytes, Memory::Host)?;
        let page_32 = vulkan.buffer(32 * 64 * 4, Memory::Device)?;
        // The page table, from the CPU renderer's own addressing.
        let table: Vec<u8> = (0..32)
            .flat_map(|y| (0..64).map(move |x| ps2_gs::memory::address_32(0, 1, x, y) as u32))
            .flat_map(u32::to_le_bytes)
            .collect();
        staging.write(0, &table);
        let zeros = vec![0; WORDS * 4];
        let upload_32 =
            vulkan.pipeline(include_bytes!(concat!(env!("OUT_DIR"), "/upload_32.spv")), 3, 24)?;
        vulkan.submit(&[Step::Copy {
            from: &staging,
            from_offset: 0,
            to: &page_32,
            to_offset: 0,
            size: page_32.size(),
        }])?;
        staging.write(0, &zeros);
        vulkan.submit(&[Step::Copy {
            from: &staging,
            from_offset: 0,
            to: &memory,
            to_offset: 0,
            size: bytes,
        }])?;
        Ok(Self { vulkan, memory, staging, page_32, upload_32 })
    }

    /// The device's name.
    pub fn device(&self) -> &str {
        self.vulkan.name()
    }

    /// Replaces all of local memory with `words`.
    ///
    /// # Panics
    ///
    /// If `words` is not exactly the size of local memory.
    pub fn write_memory(&mut self, words: &[u32]) -> Result<(), Error> {
        assert_eq!(words.len(), WORDS, "all of local memory");
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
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
        let size = self.memory.size();
        self.vulkan.submit(&[Step::Copy {
            from: &self.memory,
            from_offset: 0,
            to: &self.staging,
            to_offset: 0,
            size,
        }])?;
        let mut bytes = vec![0; WORDS * 4];
        self.staging.read(0, &mut bytes);
        Ok(bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect())
    }

    /// Uploads `pixels` (row-major, `columns × rows` of them) into the
    /// rectangle `upload` describes, swizzled as the GS stores `PSMCT32`.
    ///
    /// # Panics
    ///
    /// If `pixels` is not exactly the rectangle's size, or larger than local
    /// memory.
    pub fn upload_32(&mut self, upload: Upload32, pixels: &[u32]) -> Result<(), Error> {
        let count = upload.columns as usize * upload.rows as usize;
        assert_eq!(pixels.len(), count, "one value per pixel");
        assert!(count <= WORDS, "an upload fits local memory");
        if count == 0 {
            return Ok(());
        }
        let bytes: Vec<u8> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        self.staging.write(0, &bytes);
        let immediates = upload.immediates();
        let groups = (count as u32).div_ceil(WORKGROUP);
        self.vulkan.submit(&[Step::Dispatch {
            pipeline: &self.upload_32,
            buffers: &[&self.memory, &self.staging, &self.page_32],
            immediates: &immediates,
            groups,
        }])
    }
}

#[cfg(test)]
mod tests {
    use ps2_gs::{
        LocalMemory,
        memory::{Buffer, psm},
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

    #[test]
    fn local_memory_round_trips() {
        let Some(mut gpu) = gpu() else { return };
        assert!(gpu.read_memory().unwrap().iter().all(|&w| w == 0), "starts zeroed");
        let words: Vec<u32> = (0..WORDS as u32).map(|n| n.wrapping_mul(0x9e37_79b9)).collect();
        gpu.write_memory(&words).unwrap();
        assert!(gpu.read_memory().unwrap() == words);
    }

    #[test]
    fn uploads_swizzle_like_the_cpu() {
        let Some(mut gpu) = gpu() else { return };
        let mut cpu = LocalMemory::default();
        // Rectangles crossing pages and blocks, in narrow and wide buffers,
        // one wrapping past the end of memory.
        let uploads = [
            Upload32 { base: 0, width: 10, x: 0, y: 0, columns: 640, rows: 4 },
            Upload32 { base: 0x1234, width: 2, x: 37, y: 13, columns: 70, rows: 51 },
            Upload32 { base: 0x3fe0, width: 4, x: 100, y: 60, columns: 129, rows: 33 },
            Upload32 { base: 77, width: 1, x: 5, y: 300, columns: 1, rows: 1 },
        ];
        for (k, upload) in uploads.into_iter().enumerate() {
            let count = (upload.columns * upload.rows) as usize;
            let pixels: Vec<u32> = (0..count as u32)
                .map(|n| (n ^ (k as u32) << 28).wrapping_mul(2_654_435_761))
                .collect();
            gpu.upload_32(upload, &pixels).unwrap();
            let buffer = Buffer { base: upload.base, width: upload.width, psm: psm::CT32 };
            for (n, &pixel) in pixels.iter().enumerate() {
                let (x, y) =
                    (upload.x + n as u32 % upload.columns, upload.y + n as u32 / upload.columns);
                cpu.write(buffer, x, y, pixel, 0);
            }
        }
        let gpu_words = gpu.read_memory().unwrap();
        let differing = gpu_words.iter().zip(cpu.words()).filter(|(a, b)| a != b).count();
        assert_eq!(differing, 0, "words differing on {}", gpu.device());
    }
}
