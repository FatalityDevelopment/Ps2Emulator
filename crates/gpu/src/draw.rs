//! Drawing: primitives from [`ps2_gs::draw::Draw::setup`] encoded for
//! `shaders/draw.wgsl` (which documents the record layout) and run in
//! batches.

use ps2_gs::{
    draw::{EdgeSetup, PixelOps, PlaneSetup, Primitive},
    memory::{Buffer, Layout, psm},
    texture::{FilterSetup, TextureSource},
};

use crate::{Error, Gpu, WORDS, vk::Step};

/// Words of a primitive record.
pub(crate) const STRIDE: usize = 136;

/// The integer part of a fixed-point value, clamped to `0..=limit`.
fn whole(fixed: i64, limit: u32) -> u32 {
    (fixed >> 16).clamp(0, i64::from(limit)) as u32
}
/// Whether `start + step_x·x + step_y·y`, and every partial sum the shader
/// forms on the way, stays in the i32 range for `x` in `0..=width` and `y`
/// in `0..=height`: then i32 arithmetic gives exactly the i64 value.
fn narrow(start: i64, step_x: i64, step_y: i64, width: i32, height: i32) -> bool {
    let reach = i128::from(start).abs()
        + i128::from(step_x).abs() * i128::from(width.max(0))
        + i128::from(step_y).abs() * i128::from(height.max(0));
    reach <= i128::from(i32::MAX)
}

/// The words of `plane` in split form, if the shader can read it that way
/// over pixels `0..=width` × `0..=height` from the bounds' corner: each of
/// origin, dx and dy as `high · 2^16 + low` with `low` in `0..2^16`, then
/// `value >> 16` at (x, y) is `(oh + dxh·x + dyh·y) + ((ol + dxl·x +
/// dyl·y) >> 16)` exactly (the low sum is non-negative and below 2^29 for
/// x, y < 2048, so it is a u32). The high sum must stay in i32 with room
/// for the carry, and for `fraction` 12 (`value >> 12`, the high sum times
/// 16 plus the low sum's top 17 bits) with room for that too.
fn split(plane: PlaneSetup, fraction: u32, width: i32, height: i32) -> Option<[u32; 6]> {
    let parts = |value: i64| (value >> 16, (value & 0xffff) as u32);
    let ((oh, ol), (xh, xl), (yh, yl)) = (parts(plane.origin), parts(plane.dx), parts(plane.dy));
    let reach = i128::from(oh).abs()
        + i128::from(xh).abs() * i128::from(width.max(0))
        + i128::from(yh).abs() * i128::from(height.max(0));
    let limit = if fraction == 12 {
        (i128::from(i32::MAX) - (1 << 17)) / 16
    } else {
        i128::from(i32::MAX) - (1 << 13)
    };
    (width < 2048 && height < 2048 && reach <= limit)
        .then_some([oh as u32, ol, xh as u32, xl, yh as u32, yl])
}

/// Palettes (256 colours) the shader can address per batch.
pub(crate) const PALETTES: usize = 1024;
/// Where a batch's tile lists and palettes start in its staging slot (the
/// records come first, at most as big as local memory).
pub(crate) const BINS_AT: usize = WORDS * 4;
pub(crate) const PALETTES_AT: usize = BINS_AT + WORDS * 4;
/// Bytes of a staging slot.
pub(crate) const SLOT_BYTES: usize = PALETTES_AT + PALETTES * 1024;
/// Pixels along a tile's side (the shader's workgroup).
const TILE: i32 = 8;
/// Words of the tile lists of a batch: offsets, then primitive numbers.
pub(crate) const BIN_ENTRIES: usize = (1 << 20) - 65_537;

/// Whether a triangle can cover a pixel of the tile whose first pixel is
/// (`x`, `y`) (always for other primitives): an edge with all four corner
/// pixels outside has the whole tile outside, the tile being convex and
/// the edge value linear. Keeps the shader from visiting tiles a triangle's
/// bounds touch but the triangle misses (half of a diagonal one's).
fn touches(primitive: &Primitive, x: i32, y: i32) -> bool {
    let Some(edges) = &primitive.edges else { return true };
    let [left, top, right, bottom] = primitive.bounds;
    // The tile's corner pixels, clipped to the bounds, relative to the
    // reference pixel (left, top).
    let (x0, x1) = (i64::from(x.max(left) - left), i64::from((x + TILE - 1).min(right) - left));
    let (y0, y1) = (i64::from(y.max(top) - top), i64::from((y + TILE - 1).min(bottom) - top));
    edges.iter().all(|edge| {
        let at = |x: i64, y: i64| {
            edge.start
                .wrapping_add(edge.step_x.wrapping_mul(x))
                .wrapping_add(edge.step_y.wrapping_mul(y))
        };
        let inside = |w: i64| w > 0 || (w == 0 && edge.top_left);
        inside(at(x0, y0)) || inside(at(x1, y0)) || inside(at(x0, y1)) || inside(at(x1, y1))
    })
}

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
        // Values that stay in the i32 range over the bounds get the
        // shader's 32-bit arithmetic.
        let fits = |start: i64, step_x: i64, step_y: i64| {
            narrow(start, step_x, step_y, right - left, bottom - top)
        };
        if let Some(edges) = &primitive.edges
            && edges.iter().all(|e| fits(e.start, e.step_x, e.step_y))
        {
            bits |= 1 << 19;
        }
        if primitive.line.is_none() {
            let (width, height) = (right - left, bottom - top);
            let fst = primitive.texture.is_some_and(|texture| texture.fst);
            let mut put = |n: usize, words: [u32; 6]| {
                record[55 + n * 6..61 + n * 6].copy_from_slice(&words);
                bits |= 1 << (20 + n);
            };
            // Colour, depth and fog one by one: the shader reads each on
            // its own.
            for (n, &plane) in planes[..6].iter().enumerate() {
                if let Some(words) = split(plane, 16, width, height) {
                    put(n, words);
                }
            }
            // The texture coordinates all or none: the shader reads them
            // together. UV is read with 12 fraction bits, STQ as integers.
            let texture = if fst { 6..8 } else { 6..9 };
            let fraction = if fst { 12 } else { 16 };
            let words: Option<Vec<[u32; 6]>> = planes[texture.clone()]
                .iter()
                .map(|&p| split(p, fraction, width, height))
                .collect();
            if let Some(words) = words {
                for (n, words) in texture.zip(words) {
                    put(n, words);
                }
            }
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
        // Uploads asked for before the draws run first.
        self.submit_uploads()?;
        assert!(
            primitives.iter().all(|&(_, palette)| (palette as usize) < palettes.len().max(1)),
            "palette numbers in range"
        );
        // Batches as large as the primitive records and the tile lists
        // (one entry per tile a primitive's bounds touch) allow.
        let capacity = self.primitives.size() as usize / (STRIDE * 4);
        let mut start = 0;
        let mut entries = 0;
        for (n, (primitive, _)) in primitives.iter().enumerate() {
            let tiles = tile_count(primitive);
            if n - start == capacity || entries + tiles > BIN_ENTRIES {
                self.draw_batch(&primitives[start..n], palettes)?;
                (start, entries) = (n, 0);
            }
            entries += tiles;
        }
        self.draw_batch(&primitives[start..], palettes)
    }

    /// Draws one batch. Its records, tile lists and palettes go into the
    /// host staging slot the previous batch is not using, and the copies
    /// and dispatches are submitted without waiting: the CPU prepares the
    /// next batch while the GPU draws this one.
    fn draw_batch(
        &mut self,
        batch: &[(Primitive, u32)],
        palettes: &[[u32; 256]],
    ) -> Result<(), Error> {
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
        let slot = self.slot;
        self.slot ^= 1;
        if self.batch_staging[slot].is_busy() {
            self.vulkan.wait_free(&self.batch_staging[slot])?;
        }

        // Records.
        let mut bytes = std::mem::take(&mut self.bytes);
        bytes.clear();
        for (primitive, palette) in batch {
            bytes.extend(self.encode(primitive, *palette).iter().flat_map(|w| w.to_le_bytes()));
        }
        let records = bytes.len();
        self.batch_staging[slot].write(0, &bytes);

        // Each tile's primitives in order: offsets for `tiles` tiles plus
        // one, then the lists.
        let tiles = (tiles_x * tiles_y) as usize;
        let mut offsets = std::mem::take(&mut self.offsets);
        offsets.clear();
        offsets.resize(tiles + 1, 0);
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
                    if touches(primitive, left + column * TILE, top + row * TILE) {
                        offsets[row as usize * tiles_x as usize + column as usize + 1] += 1;
                    }
                }
            }
        }
        for n in 0..tiles {
            offsets[n + 1] += offsets[n];
        }
        let mut lists = std::mem::take(&mut self.lists);
        lists.clear();
        lists.resize(offsets[tiles] as usize, 0);
        let mut fill = std::mem::take(&mut self.fill);
        fill.clear();
        fill.extend_from_slice(&offsets);
        for (n, (primitive, _)) in batch.iter().enumerate() {
            let (columns, rows) = tile_range(primitive);
            for row in rows {
                for column in columns.clone() {
                    if touches(primitive, left + column * TILE, top + row * TILE) {
                        let tile = row as usize * tiles_x as usize + column as usize;
                        lists[fill[tile] as usize] = n as u32;
                        fill[tile] += 1;
                    }
                }
            }
        }
        bytes.clear();
        bytes.extend(offsets.iter().chain(&lists).flat_map(|word| word.to_le_bytes()));
        let bins = bytes.len();
        self.batch_staging[slot].write(BINS_AT, &bytes);
        bytes.clear();
        bytes.extend(palettes.iter().flatten().flat_map(|colour| colour.to_le_bytes()));
        let palette_bytes = bytes.len();
        self.batch_staging[slot].write(PALETTES_AT, &bytes);
        (self.bytes, self.offsets, self.lists, self.fill) = (bytes, offsets, lists, fill);

        let staging = &self.batch_staging[slot];
        let mut steps = vec![
            Step::Copy {
                from: staging,
                from_offset: 0,
                to: &self.primitives,
                to_offset: 0,
                size: records as u64,
            },
            Step::Copy {
                from: staging,
                from_offset: BINS_AT as u64,
                to: &self.bins,
                to_offset: 0,
                size: bins as u64,
            },
        ];
        if palette_bytes > 0 {
            steps.push(Step::Copy {
                from: staging,
                from_offset: PALETTES_AT as u64,
                to: &self.palettes,
                to_offset: 0,
                size: palette_bytes as u64,
            });
        }
        // Bands of tile rows, as many as a dispatch can hold.
        let rows_per_dispatch = (self.vulkan.max_groups() / tiles_x).max(1);
        // Memory twice: atomically for the frame and depth buffers, plainly
        // for textures (see `texels` in the shader).
        let buffers = [
            &self.memory,
            &self.tables,
            &self.primitives,
            &self.palettes,
            &self.bins,
            &self.memory,
        ];
        let bands: Vec<u32> = (0..tiles_y).step_by(rows_per_dispatch as usize).collect();
        let immediates: Vec<[u8; 20]> = bands
            .iter()
            .map(|&row| {
                let mut out = [0; 20];
                for (chunk, word) in
                    out.chunks_mut(4).zip([left as u32, top as u32, tiles_x, tiles_y, row])
                {
                    chunk.copy_from_slice(&word.to_le_bytes());
                }
                out
            })
            .collect();
        for (n, &row) in bands.iter().enumerate() {
            steps.push(Step::Dispatch {
                pipeline: &self.draw,
                buffers: &buffers,
                immediates: &immediates[n],
                groups: (tiles_y - row).min(rows_per_dispatch) * tiles_x,
            });
        }
        // The shaders run while the CPU goes on; the next use of the GPU
        // waits for them.
        self.vulkan.submit_async(&steps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the shader computes from split words (`split_value` in
    /// draw.wgsl), in the same 32-bit arithmetic.
    fn split_value(words: [u32; 6], x: i32, y: i32, shift: u32) -> i32 {
        let high = (words[0] as i32)
            .wrapping_add((words[2] as i32).wrapping_mul(x))
            .wrapping_add((words[4] as i32).wrapping_mul(y));
        let low = words[1]
            .wrapping_add(words[3].wrapping_mul(x as u32))
            .wrapping_add(words[5].wrapping_mul(y as u32));
        (high << (16 - shift)).wrapping_add((low >> shift) as i32)
    }

    #[test]
    fn split_planes_give_the_i64_value_at_every_corner() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut split_count, mut refused) = (0, 0);
        for _ in 0..20_000 {
            // Values of every size: colours, depths, texture coordinates
            // and ones too large to split.
            let bits = 8 + next() % 40;
            let value = |r: u64| (r % (1 << bits)) as i64 - (1 << (bits - 1));
            let plane = PlaneSetup {
                origin: value(next()),
                dx: value(next()) >> (next() % 12),
                dy: value(next()) >> (next() % 12),
            };
            let (width, height) = ((next() % 2048) as i32, (next() % 2048) as i32);
            for fraction in [16, 12] {
                let Some(words) = split(plane, fraction, width, height) else {
                    refused += 1;
                    continue;
                };
                split_count += 1;
                for (x, y) in
                    [(0, 0), (width, 0), (0, height), (width, height), (width / 3, height / 2)]
                {
                    let exact = plane.origin + plane.dx * i64::from(x) + plane.dy * i64::from(y);
                    assert_eq!(
                        i64::from(split_value(words, x, y, fraction)),
                        exact >> fraction,
                        "{plane:?} at ({x}, {y}) >> {fraction}"
                    );
                }
            }
        }
        assert!(split_count > 1000 && refused > 1000, "{split_count} split, {refused} refused");
    }

    #[test]
    fn planes_too_wide_for_32_bits_are_not_split() {
        let plane = PlaneSetup { origin: 1 << 47, dx: 0, dy: 0 };
        assert!(split(plane, 16, 0, 0).is_none());
        let plane = PlaneSetup { origin: 0, dx: 1 << 40, dy: 0 };
        assert!(split(plane, 16, 1000, 0).is_none());
        // 2^27 in the high part fits for integers but not for 12 fraction
        // bits (times 16).
        let plane = PlaneSetup { origin: 1 << 43, dx: 0, dy: 0 };
        assert!(split(plane, 16, 0, 0).is_some());
        assert!(split(plane, 12, 0, 0).is_none());
    }
}
