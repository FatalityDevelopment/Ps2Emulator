//! Drawing: primitives from [`ps2_gs::draw::Draw::setup`] encoded for
//! `shaders/draw.wgsl` (which documents the record layout) and run in
//! batches.

use ps2_gs::{
    draw::{EdgeSetup, PixelOps, PlaneSetup, Primitive},
    memory::{Buffer, Layout, psm},
    texture::{FilterSetup, TextureSource},
};

use crate::{Error, Gpu, vk::Step};

/// Words of a primitive record.
pub(crate) const STRIDE: usize = 136;

/// The integer part of a fixed-point value, clamped to `0..=limit`.
fn whole(fixed: i64, limit: u32) -> u32 {
    (fixed >> 16).clamp(0, i64::from(limit)) as u32
}
/// Palettes (256 colours) the shader can address per batch.
pub(crate) const PALETTES: usize = 1024;
/// Pixels along a tile's side (the shader's workgroup).
const TILE: i32 = 8;
/// Words of the tile lists of a batch: offsets, then primitive numbers.
pub(crate) const BIN_ENTRIES: usize = (1 << 20) - 65_537;

/// Tiles `primitive`'s bounds touch.
fn tile_count(primitive: &Primitive) -> usize {
    let [left, top, right, bottom] = primitive.bounds;
    ((right / TILE - left / TILE + 1) * (bottom / TILE - top / TILE + 1)) as usize
}

fn push_i64(record: &mut [u32], at: usize, value: i64) {
    record[at] = value as u32;
    record[at + 1] = (value >> 32) as u32;
}

fn push_plane(record: &mut [u32], at: usize, plane: PlaneSetup) {
    push_i64(record, at, plane.origin);
    push_i64(record, at + 2, plane.dx);
    push_i64(record, at + 4, plane.dy);
}

fn push_edge(record: &mut [u32], at: usize, edge: EdgeSetup) {
    push_i64(record, at, edge.start);
    push_i64(record, at + 2, edge.step_x);
    push_i64(record, at + 4, edge.step_y);
    record[at + 6] = u32::from(edge.top_left);
}

impl Gpu {
    /// The words describing `buffer` to the shader: base, width, page
    /// table position, then the fields of its [`Layout`].
    fn buffer_words(&self, buffer: Buffer) -> [u32; 10] {
        let layout = Layout::of(buffer.psm);
        [
            buffer.base,
            buffer.width,
            self.table_starts[layout.table as usize],
            layout.page_width_shift,
            layout.page_height_shift,
            layout.width_shift,
            layout.unit_shift,
            layout.xor,
            layout.shift,
            layout.mask,
        ]
    }

    /// The record of `primitive`, whose palette (if indexed) is number
    /// `palette` of the batch's.
    fn encode(&self, primitive: &Primitive, palette: u32) -> [u32; STRIDE] {
        let mut record = [0; STRIDE];
        let [left, top, right, bottom] = primitive.bounds;
        record[..4].copy_from_slice(&[left as u32, top as u32, right as u32, bottom as u32]);
        record[4] = if primitive.line.is_some() { 2 } else { u32::from(primitive.edges.is_some()) };
        let PixelOps {
            frame,
            depth_buffer,
            frame_mask,
            alpha_test,
            destination_alpha,
            depth,
            alpha,
            fba,
            fogcol,
            blend,
            pabe,
            colclamp,
        } = primitive.ops;
        record[5..15].copy_from_slice(&self.buffer_words(frame));
        record[15..25].copy_from_slice(&self.buffer_words(depth_buffer));
        record[25] = match frame.psm {
            psm::CT32 => 0,
            psm::CT24 => 1,
            _ => 2,
        };
        record[26] = frame_mask;
        let flags = [
            alpha_test.is_some(),
            destination_alpha.is_some(),
            destination_alpha == Some(true),
            depth.is_some(),
            depth.is_some_and(|(_, _, write)| write),
            fba,
            fogcol.is_some(),
            blend,
            pabe,
            colclamp,
        ];
        let mut bits =
            flags.iter().enumerate().fold(0, |bits, (n, &set)| bits | (u32::from(set) << n));
        if let Some((method, reference, fail)) = alpha_test {
            record[28] = u32::from(method) | (u32::from(reference) << 8) | (u32::from(fail) << 16);
        }
        if let Some((max, method, _)) = depth {
            record[29] = u32::from(method);
            record[30] = max;
        }
        record[31] = alpha as u32;
        record[32] = (alpha >> 32) as u32;
        record[33] = fogcol.unwrap_or(0) as u32;
        if let Some(edges) = primitive.edges {
            for (n, edge) in edges.into_iter().enumerate() {
                push_edge(&mut record, 34 + n * 7, edge);
            }
        }
        if let Some(line) = primitive.line {
            let words = [line.start.0, line.start.1, line.delta.0, line.delta.1, line.steps];
            for (n, word) in words.into_iter().enumerate() {
                record[34 + n] = word as u32;
            }
        }
        for (n, plane) in primitive.planes.into_iter().enumerate() {
            push_plane(&mut record, 55 + n * 6, plane);
        }
        if let Some(texture) = primitive.texture {
            bits |= 1 << 10;
            bits |= u32::from(texture.fst) << 11;
            bits |= u32::from(texture.tcc) << 12;
            match texture.filter {
                FilterSetup::Fixed(linear) => bits |= u32::from(linear) << 14,
                FilterSetup::ByQ { threshold, magnify, minify } => {
                    bits |= (1 << 13) | (u32::from(magnify) << 14) | (u32::from(minify) << 15);
                    push_i64(&mut record, 130, threshold);
                }
            }
            record[109..119].copy_from_slice(&self.buffer_words(texture.buffer));
            let source = match texture.source {
                TextureSource::Raw => 0,
                TextureSource::Indexed => 1,
                TextureSource::Expand16 => 2,
                TextureSource::Expand24 => 3,
            };
            record[119] = source | (u32::from(texture.tfx) << 8);
            record[120] = texture.texa as u32;
            record[121] = (texture.texa >> 32) as u32;
            record[122] = texture.size.0;
            record[123] = texture.size.1;
            for (axis, wrap) in texture.wrap.iter().enumerate() {
                record[124 + axis * 3] = u32::from(wrap.mode);
                record[125 + axis * 3] = wrap.min as u32;
                record[126 + axis * 3] = wrap.max as u32;
            }
            record[132] = palette;
        }
        // Attributes that do not change over the primitive need no plane
        // arithmetic per pixel: say so and give the finished value.
        let still = |plane: &PlaneSetup| plane.dx == 0 && plane.dy == 0 && primitive.line.is_none();
        let planes = &primitive.planes;
        if planes[..4].iter().all(still) {
            bits |= 1 << 16;
            record[133] = (0..4).fold(0, |rgba, k| rgba | whole(planes[k].origin, 255) << (8 * k));
        }
        if still(&planes[4]) {
            bits |= 1 << 17;
            record[134] = whole(planes[4].origin, depth.map_or(0, |(max, _, _)| max));
        }
        if still(&planes[5]) {
            bits |= 1 << 18;
            record[135] = whole(planes[5].origin, 255);
        }
        record[27] = bits;
        record
    }

    /// Draws `primitives` in order into local memory. Each comes with the
    /// number of its palette in `palettes` (used by indexed textures).
    ///
    /// Primitives run concurrently across pixels and in order within each,
    /// so a primitive must not read what an earlier one of the same call
    /// writes anywhere but at its own pixel: textures sampled from pages
    /// drawn into earlier need a separate call.
    ///
    /// # Panics
    ///
    /// If there are more than [`PALETTES`] palettes or a palette number is
    /// out of range.
    pub fn draw(
        &mut self,
        primitives: &[(Primitive, u32)],
        palettes: &[[u32; 256]],
    ) -> Result<(), Error> {
        assert!(palettes.len() <= PALETTES, "{} palettes", palettes.len());
        assert!(
            primitives.iter().all(|&(_, palette)| (palette as usize) < palettes.len().max(1)),
            "palette numbers in range"
        );
        if !palettes.is_empty() {
            let bytes: Vec<u8> =
                palettes.iter().flatten().flat_map(|colour| colour.to_le_bytes()).collect();
            self.staging.write(0, &bytes);
            self.vulkan.submit(&[Step::Copy {
                from: &self.staging,
                from_offset: 0,
                to: &self.palettes,
                to_offset: 0,
                size: bytes.len() as u64,
            }])?;
        }
        // Batches as large as the primitive records and the tile lists
        // (one entry per tile a primitive's bounds touch) allow.
        let capacity = self.primitives.size() as usize / (STRIDE * 4);
        let mut start = 0;
        let mut entries = 0;
        for (n, (primitive, _)) in primitives.iter().enumerate() {
            let tiles = tile_count(primitive);
            if n - start == capacity || entries + tiles > BIN_ENTRIES {
                self.draw_batch(&primitives[start..n])?;
                (start, entries) = (n, 0);
            }
            entries += tiles;
        }
        self.draw_batch(&primitives[start..])
    }

    fn draw_batch(&mut self, batch: &[(Primitive, u32)]) -> Result<(), Error> {
        // The pixels any primitive touches, in whole tiles.
        let bounds = batch.iter().map(|(p, _)| p.bounds);
        let left = bounds.clone().map(|b| b[0]).min().unwrap_or(0).max(0) / TILE * TILE;
        let top = bounds.clone().map(|b| b[1]).min().unwrap_or(0).max(0) / TILE * TILE;
        let right = bounds.clone().map(|b| b[2]).max().unwrap_or(-1);
        let bottom = bounds.map(|b| b[3]).max().unwrap_or(-1);
        if right < left || bottom < top {
            return Ok(());
        }
        let tiles_x = ((right - left) / TILE + 1) as u32;
        let tiles_y = ((bottom - top) / TILE + 1) as u32;

        let words: Vec<u8> = batch
            .iter()
            .flat_map(|(primitive, palette)| self.encode(primitive, *palette))
            .flat_map(u32::to_le_bytes)
            .collect();
        self.staging.write(0, &words);
        self.vulkan.submit(&[Step::Copy {
            from: &self.staging,
            from_offset: 0,
            to: &self.primitives,
            to_offset: 0,
            size: words.len() as u64,
        }])?;

        // Each tile's primitives in order: offsets for `tiles` tiles plus
        // one, then the lists.
        let tiles = (tiles_x * tiles_y) as usize;
        let mut offsets = vec![0u32; tiles + 1];
        let tile_range = |p: &Primitive| {
            let [l, t, r, b] = p.bounds;
            let columns = (l.max(left) - left) / TILE..=(r - left) / TILE;
            let rows = (t.max(top) - top) / TILE..=(b - top) / TILE;
            (columns, rows)
        };
        for (primitive, _) in batch {
            let (columns, rows) = tile_range(primitive);
            for row in rows {
                for column in columns.clone() {
                    offsets[row as usize * tiles_x as usize + column as usize + 1] += 1;
                }
            }
        }
        for n in 0..tiles {
            offsets[n + 1] += offsets[n];
        }
        let mut lists = vec![0u32; offsets[tiles] as usize];
        let mut fill = offsets.clone();
        for (n, (primitive, _)) in batch.iter().enumerate() {
            let (columns, rows) = tile_range(primitive);
            for row in rows {
                for column in columns.clone() {
                    let tile = row as usize * tiles_x as usize + column as usize;
                    lists[fill[tile] as usize] = n as u32;
                    fill[tile] += 1;
                }
            }
        }
        let bins: Vec<u8> =
            offsets.iter().chain(&lists).flat_map(|word| word.to_le_bytes()).collect();
        self.staging.write(0, &bins);
        self.vulkan.submit(&[Step::Copy {
            from: &self.staging,
            from_offset: 0,
            to: &self.bins,
            to_offset: 0,
            size: bins.len() as u64,
        }])?;

        // Bands of tile rows, as many as a dispatch can hold.
        let rows_per_dispatch = (self.vulkan.max_groups() / tiles_x).max(1);
        let buffers = [&self.memory, &self.tables, &self.primitives, &self.palettes, &self.bins];
        let mut steps = Vec::new();
        let immediates: Vec<Vec<u8>> = (0..tiles_y)
            .step_by(rows_per_dispatch as usize)
            .map(|row| {
                [left as u32, top as u32, tiles_x, tiles_y, row]
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect()
            })
            .collect();
        for (n, row) in (0..tiles_y).step_by(rows_per_dispatch as usize).enumerate() {
            steps.push(Step::Dispatch {
                pipeline: &self.draw,
                buffers: &buffers,
                immediates: &immediates[n],
                groups: (tiles_y - row).min(rows_per_dispatch) * tiles_x,
            });
        }
        // At most the submission's dispatch limit at a time.
        // The shaders run while the CPU goes on; the next use of the GPU
        // waits for them.
        for chunk in steps.chunks(32) {
            self.vulkan.submit_async(chunk)?;
        }
        Ok(())
    }
}
