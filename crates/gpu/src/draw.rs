//! Drawing: primitives from [`ps2_gs::draw::Draw::setup`] encoded for
//! `shaders/draw.wgsl` (which documents the record layout) and run in
//! batches.

use ps2_gs::{
    draw::{EdgeSetup, PixelOps, PlaneSetup, Primitive},
    memory::{Buffer, Layout, psm},
};

use crate::{Error, Gpu, vk::Step};

/// Words of a primitive record.
pub(crate) const STRIDE: usize = 96;
/// Pixels along a tile's side (the shader's workgroup).
const TILE: i32 = 8;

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

    /// The record of `primitive`.
    fn encode(&self, primitive: &Primitive) -> [u32; STRIDE] {
        let mut record = [0; STRIDE];
        let [left, top, right, bottom] = primitive.bounds;
        record[..4].copy_from_slice(&[left as u32, top as u32, right as u32, bottom as u32]);
        record[4] = u32::from(primitive.edges.is_some());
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
        record[27] =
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
        for (n, plane) in primitive.planes.into_iter().enumerate() {
            push_plane(&mut record, 55 + n * 6, plane);
        }
        record
    }

    /// Draws `primitives` in order into local memory.
    pub fn draw(&mut self, primitives: &[Primitive]) -> Result<(), Error> {
        let capacity = self.primitives.size() as usize / (STRIDE * 4);
        for batch in primitives.chunks(capacity) {
            self.draw_batch(batch)?;
        }
        Ok(())
    }

    fn draw_batch(&mut self, batch: &[Primitive]) -> Result<(), Error> {
        // The pixels any primitive touches, in whole tiles.
        let bounds = batch.iter().map(|p| p.bounds);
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
            .flat_map(|primitive| self.encode(primitive))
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

        // Bands of tile rows, as many as a dispatch can hold.
        let rows_per_dispatch = (self.vulkan.max_groups() / tiles_x).max(1);
        let buffers = [&self.memory, &self.tables, &self.primitives];
        let mut steps = Vec::new();
        let immediates: Vec<Vec<u8>> = (0..tiles_y)
            .step_by(rows_per_dispatch as usize)
            .map(|row| {
                [left as u32, top as u32 + row * TILE as u32, tiles_x, batch.len() as u32]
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
        for chunk in steps.chunks(32) {
            self.vulkan.submit(chunk)?;
        }
        Ok(())
    }
}
