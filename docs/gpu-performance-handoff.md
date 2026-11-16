# GPU renderer: performance handoff (Nov 2026)

The Vulkan compute renderer (`--renderer gpu`) is **functionally complete
and bit-exact**. Since the fixes below it **is faster in real emulation**
(BIOS boot to 1 G EE cycles: **13.5–13.7 s vs 21.4–22.1 s** with the CPU
renderer, identical screenshot), because its GPU work now overlaps the
EE/VU emulation. On a GS-only trace replay, where nothing overlaps, it is
still about level with the CPU renderer on the Intel UHD 630. This document
says where the time goes, what was done and what is left, in order. Design
background: [`gpu-renderer.md`](gpu-renderer.md); overall state:
[`remaining-work.md`](remaining-work.md).

The drawing work up to here was merged in PR 36 (`gpu-draw`).

## Where it stands

What draws on the GPU (`crates/gpu/shaders/draw.wgsl`, fed by
`ps2_gs::draw::Draw::setup`): points, lines, triangles, sprites, textured
or not, every texture format with CLUT, nearest/bilinear, wrap modes,
`TFX`, and the whole pixel pipeline (alpha test, DATE, depth, blending,
fog, FBA, frame mask, 16-bit frames). Transfers and CLUT loads run as the
CPU renderer's own code on its copy of memory; the two copies of local
memory are kept in step per 8 KiB page (`gpu_dirty` / `cpu_dirty` in
`crates/gpu/src/renderer.rs`). What still goes to the CPU renderer:
"feedback" primitives (sampling pages they write) and any draw while a
transfer is in progress.

Correctness checks that must keep passing after every change:

- `cargo test --workspace` (the GPU tests skip without Vulkan; on this
  machine they run on the Intel UHD 630). Key ones in
  `crates/gpu/src/renderer.rs`: `untextured_primitives_match_the_cpu`
  (despite the name: random scenes with every primitive kind, textures,
  render to texture, every format) and
  `mixed_draws_and_transfers_match_the_cpu`.
- `ps2 bench-gs F:/ps2-scratch/gst/play.gstrace --steps 1 --renderer gpu`
  must print `memory 41bc3bc08cb3f294` (same as without `--renderer gpu`).
- BIOS boot screenshot identical with and without the GPU:
  `ps2 bios <SCPH-70012 bin> --nvram <copy of its .NVM> --steps 1g
  --screenshot x.ppm [--renderer gpu]`, then `cmp`.

## Measurements (Intel UHD 630, quiet machine)

`play.gstrace` (60 fields of SOCOM II gameplay, GS only):

| Run | Time |
|---|---|
| Front end only (a renderer whose `draw` does nothing) | ~0.8 s |
| Front end + `Draw::setup` for every primitive | ~0.9–1.0 s |
| CPU renderer | ~5.3 s |
| GPU renderer | ~6.0–6.7 s |

Sampling profile of the GPU run (`scripts/sample-profile.py`):

- **46%** `NtGdiDdDDIWaitForSynchronizationObjectFromCpu`: the CPU waiting
  on GPU fences.
- **~10%** `ps2_gs::draw::sprite_span`: the *CPU renderer* drawing
  primitives the GPU path refused (see task 1).
- ~5% CPU upload path (`write_transfer`), ~4% `ps2_gpu::pages`,
  ~2% `Gpu::draw_batch` binning, plus `i128` division in plane setup.

Counters for the same run: 211 batches, 246 493 primitives on the GPU,
**120 feedback primitives on the CPU**, 300 page pulls costing **2.36 s**
of waiting (each pull waits for the in-flight batch, then reads back), and
0.57 s submitting batches.

BIOS boot to 1 G EE cycles: GPU ~22 s, CPU ~21 s. The boot is EE-bound,
so no renderer can beat ~20 s there.

## Done since the first version of this document

- **Task 1 (feedback):** texture read regions are exact for `UV`
  (`uv_texels`, `TexelRanges`, two ranges per axis when `REPEAT` wraps),
  depth pages count only when written, and a primitive that still samples
  pages it writes is split into bands of rows that do not
  (`Primitive::rows`, `GpuRenderer::queue_rows`). Feedback on the trace:
  120 → 0, no primitive is drawn by the CPU renderer any more.
- **Correctness fix found on the way:** a batch also has to be drawn when a
  primitive *writes* pages an earlier one in the batch *samples* (write
  after read); only read after write was checked.
- **Task 2 (waits), partly:** local→local copies run on the GPU
  (`GpuRenderer::gpu_copy`, when the source or destination was drawn
  there; `Gpu::copy` refuses shared pages and the CPU path stays the
  fallback), downloads pull only their source pages.
- **Task 3 (double buffering):** batch inputs go through two host staging
  slots (`Gpu::batch_staging`), and copies plus dispatch are one
  asynchronous submission. `vk.rs` now marks host buffers used by an
  asynchronous submission busy; host access to a busy buffer panics instead
  of racing (module docs updated).
- **Task 4 (rules):** `Setup::Primitive` is no longer boxed (one heap
  allocation per primitive gone); `draw_batch` reuses its vectors.
- Binning skips tiles a triangle's bounds touch but the triangle misses
  (`touches` in `crates/gpu/src/draw.rs`).

- **32-bit fast path (task 5, first part):** `encode` flags the edges and
  each plane whose values provably stay in the i32 range over the bounds
  (`narrow` in `crates/gpu/src/draw.rs`), and the shader then uses i32
  arithmetic, exact by construction. Pixels that fill their whole word are
  written with one `atomicStore` instead of an AND and an OR. Trace: GPU
  best of 3 5.10 → 5.02 s, median 5.45 → 5.20 s, CPU renderer 5.2–5.3 s.
  A small gain: the arithmetic is not the main cost; the waits are.

- **Task 2 (waits), uploads and pushes:** `vk.rs` runs up to four
  submissions at once (`IN_FLIGHT`; each starts with a barrier on earlier
  work, busy counts instead of flags, `Vulkan::wait_free`). Pushes are
  asynchronous, and an upload onto pages the GPU drew goes to the upload
  shader asynchronously (`GpuRenderer::gpu_upload`, a ring of upload
  buffers) instead of reading the pages back. Trace waits: uploads 1.2 s →
  0.02 s, pushes 0.5 s → 0.15 s. The trace itself stays level (GPU-bound:
  ~46% of it is still waiting on fences, now mostly the game's downloads);
  BIOS boot to 1 G cycles 14.0–14.4 s → 12.1–13.2 s.

- **Task 5, where the shader's time goes** (GPU time per trace, measured
  by waiting after each batch, quiet machine): 2.6–2.8 s in all; fixed
  overhead (copies, dispatches, empty workgroups) 0.34 s; list walking and
  coverage 0.19 s; the rest is per-pixel work, of which texturing is
  ~1.6 s (texel fetches only ~0.45 s of it, bilinear vs nearest ~0,
  i64 planes ~0.2 s). Reading texels without atomics made no difference.
  The STQ divisions were the largest piece: `floor_div` now takes one f32
  division and one remainder check when the quotient is below 2^20
  (exact, see the comment), keeping the general path otherwise. GPU time
  2.58–2.66 s → 2.15–2.31 s.
- **Task 5, what is left after that** (same method, each experiment a
  deliberately wrong shader to size a part): generating texture
  coordinates (S/T/Q planes and divisions) ~0.45 s, the divisions alone
  ~0.1 s, clamping and `whole()` under 0.2 s each. None dominates: the
  shader is bound by instruction count, ~158 M thread-by-primitive steps
  per trace, each covered pixel running many emulated i64 operations.
  Tried and slower or no better: plain (non-atomic) texel reads; loading
  each primitive record into workgroup memory (3.1 s vs 2.3 s: the
  barriers cost more than the reads); sending batches early every
  128–2048 primitives so the GPU overlaps the CPU (level within noise).
  Load imbalance is not it either: the longest tile list averages 31
  entries per batch. Bigger wins need a structural change: attributes
  carried in 32 bits with a per-attribute exactness argument (Z and STQ
  are the ones that do not fit today), or packing covered pixels of small
  primitives so SIMD lanes are not idle (45% of primitives have bounds of
  64 pixels or fewer).
- **Task 5, attributes in 32 bits:** every attribute is used only as
  `value >> 16` (or `>> 12` for UV), so planes are encoded in split form
  when they fit (`split` in `crates/gpu/src/draw.rs`): origin, dx and dy
  each as `high · 2^16 + low`, and the shader sums the high parts in i32
  and adds the carry of the low parts' u32 sum, exactly. Texture planes
  are split all together or not at all. STQ division then runs in 32 bits
  too (`texel_quotient`: power-of-two scale, f32 estimate, remainder in
  wrapping 32-bit arithmetic for q < 2^30). On the trace colour, depth and
  fog planes are split for ~100% of primitives and STQ for ~93%. GPU time
  2.08–2.37 s → 1.85–1.98 s; replay 4.38–4.63 s → 4.21–4.46 s; BIOS boot
  median ~11.1 s → ~10.7 s. A unit test checks the split arithmetic against
  i64 on 20 000 random planes.
- **Task 5, small vs large primitives:** idle SIMD lanes on small
  primitives are not the cost. Skipping every primitive with bounds of 64
  pixels or fewer changes nothing; skipping the 3.7% over 4096 pixels
  (full-screen post-processing sprites, big triangles) halves GPU time.
  So the work is per covered pixel of large textured primitives, and of
  that: texel fetches ~0.4 s (address and page-table lookup per texel; 1
  or 4 per pixel), the rest of texturing ~0.5 s, blending little.
  Z-order invocations (compact SIMD blocks) made no difference; a 32-bit
  `tap` and LOD test made no difference either (reverted). Computing the
  frame and depth addresses once per pixel instead of once per read and
  write: GPU time 2.04–2.25 s → 1.88–2.02 s. Next: cheaper texel
  addressing (per-primitive precomputed layout values, sharing work
  between the four bilinear texels).
- **Task 5, texel fetches:** the address computation, the page-table
  lookup and the palette lookup each cost nothing measurable; the read of
  the texel's word is the cost (~0.4 s). Reading it through a plain
  (non-atomic) binding of the same memory: GPU time 1.97–2.09 s →
  1.67–1.84 s (an earlier "no difference" for this was measured on a busy
  machine). Frame and depth reads stay atomic.

Tried and reverted: moving the edge test to per-tile 32-bit values computed
cooperatively in workgroup memory made the shader slower on the UHD 630
(barriers per chunk of 64 entries outweighed the saved i64 multiplies).

## What is left, in order

Remaining measurements (GS-only trace, UHD 630): GPU 5.3–5.9 s, CPU
4.8–5.3 s, front end alone ~0.8 s. Of the GPU run, ~2.5 s is the CPU
waiting for GPU results it needs (mostly downloads the game makes, ~27 per
field) and ~0.7 s preparing batches. Experiments: without texturing the
GPU time drops ~25%; with the pixel pipeline skipped entirely it halves, so
list walking and coverage are the other half.

## Original task list (for reference; 1, 3 and 4 are done, 2 partly)

### 1. Stop sending feedback primitives to the CPU (biggest single win)

All 120 per trace are four post-processing sprites per field (SOCOM's
downsample and copy-back of the frame):

```
frame 8960 (320×224) <- texture 4480 / 0 (640×448)   region [0,0,1023,1023]
frame 4480 / 0 (640×448) <- texture 8960 (320×224)    region [0,0,322,226]
```

None of them really samples what it writes. They are refused because
`GpuRenderer::primitive_pages` overestimates:

1. **The texture read region is too loose.** For `UV` coordinates it must
   come from the primitive's S/T planes, not from padded vertex values.
   Planes are affine over the bounds, so the extremes are at the bounds'
   corners (a line's at its two ends); shift by 12 to get 8-fraction-bit
   coordinates and apply the tap rule (linear: `(c - 128) >> 8` and `+1`,
   nearest: `c >> 8`). With `REPEAT` a read that dips below 0 wraps to the
   far edge, so a region can be **two ranges per axis**. With
   `REGION_REPEAT` the texels are in `[MAX, MIN | MAX]`, not 0..1023.
   `STQ` keeps the vertex bound (`S/Q` stays in the vertices' range when
   `Q` keeps its sign) with two texels of margin.
2. **Depth pages count as written even with `ZMSK` set.** Only add the
   depth buffer's pages when depth writes are enabled. These sprites put
   the depth buffer on the frame's pages.
3. Still treat as feedback (CPU) a primitive whose depth *test* reads
   pages its frame writes. Another pixel's thread would race it.

A work-in-progress patch for 1 and 2 is in
`J:/ps2-scratch/gpu-perf-wip.patch`. It was **never compiled**: the C:
drive filled up mid-build. It also contains temporary counters and a
`Null` renderer in `crates/frontend/src/main.rs` that must not be
committed. It adds `TexelRanges`, `Sampler::region` (texture.rs),
`uv_extent` / `texel_range` (draw.rs) and the per-range page loop
(gpu/renderer.rs). Rebuild it, run the exactness checks above, and
confirm the feedback count drops to 0 on the trace.

Expected effect: no CPU-drawn sprites, and most of the 300 pulls go away.
Pulls are the waits.

### 2. Remove the remaining waits

Each wait is "the CPU needs memory the GPU is still writing". After task 1
count what still pulls (`cpu_read` with a non-empty `need` in
renderer.rs):

- `Gs::frame()` / `memory()` once per field for display: unavoidable
  today, but the read can be limited to the displayed buffer's pages
  instead of `ALL` (`display::Output` knows DISPFB1/2).
- Downloads (`start_transfer(1)` pulls `ALL`): limit to the source
  rectangle's pages.
- CLUT loads already pull only their region. Check how often that region
  is GPU-dirty.

### 3. Double-buffer the batch inputs

`Gpu::draw` copies primitives, tile lists and palettes into **single**
device buffers (`primitives`, `bins`, `palettes` in
`crates/gpu/src/lib.rs`) through the single `staging` buffer, with
synchronous submissions. Each such copy waits for the previous batch's
dispatch. Use two sets (and two staging areas) and alternate, so the next
batch is written while the previous one draws. `Vulkan::submit_async` in
`crates/gpu/src/vk.rs` only accepts device-local buffers (that is its
soundness argument). Keep it that way: use one fence per set or an
explicit wait before reusing a set's host staging. Update the module docs
with the argument.

### 4. Fix rule violations in the per-primitive path (CLAUDE.md, performance skill)

These run once per primitive (~330k per trace, millions in gameplay):

- `Setup::Primitive(Box<Primitive>)` heap-allocates every primitive
  (`crates/gs/src/draw.rs`). Return it by value. If clippy's
  `large_enum_variant` fires, restructure (e.g. `setup(&self, out: &mut
  Primitive) -> Setup`) rather than boxing.
- `ps2_gpu::pages` (~4%) runs three times per primitive (frame, depth,
  texture) and loops over page rows. Compute bounds-to-pages once per
  buffer configuration and cache it while `FRAME`/`ZBUF`/`TEX0` are
  unchanged, or compute page spans arithmetically.
- `Gpu::draw_batch` allocates fresh `Vec`s for records, offsets, lists and
  byte copies every batch. Keep them in `Gpu` and reuse them.
- `Gpu::write_pages` / `read_pages` build byte `Vec`s per run. Write
  straight from the word slice.
- Report numbers for each change, as the performance skill asks. There is
  no deterministic GS benchmark yet: use best-of-3 `bench-gs` on the trace
  and the counters above.

### 5. Shader cost — the main remaining item

GPU time is roughly 40 ms per field of this trace on the UHD 630. Known
costs and ideas:

- i64 is emulated on this GPU. Divisions already use an f32-refined
  `floor_div`. Edge functions and planes still use i64 multiplies. When a
  primitive's ranges fit, a 32-bit path (flagged per primitive at setup)
  would help most.
- About 1.5 ms per small batch is fixed overhead. Fewer, larger batches
  (from tasks 1–2) help directly.
- Tile size is 8×8 with one invocation per pixel. Try 16×16 tiles with
  each invocation owning 2×2 pixels, measured.
- The NVIDIA GTX 1050 Ti is not visible to Vulkan (2019 driver). Updating
  the driver gives a much faster device to measure on, but keep the UHD
  630 as the floor.

### 6. Measure where it matters

The trace replay is GS-only, so the GPU cannot overlap anything there. In
real gameplay the EE/VU take ~55% of host time and the GS ~45%, so with
waits gone the GS work hides behind emulation. Measure SOCOM II gameplay
with `--interactive` (route in `remaining-work.md`, ~45 min to the first
mission) using `--renderer gpu` vs CPU, and profile with
`scripts/sample-profile.py --pid`. That is the number the user cares
about.

## Gotchas found along the way

- `i64(u32)` **sign-extends** on the Intel UHD 630 in naga-generated
  SPIR-V. 64-bit values are assembled from 16-bit halves (`read_i64`,
  `whole` in `draw.wgsl`). Watch for this in any new conversion.
- `pages()` must count both physical pages of a buffer not aligned to a
  page (textures and transfers are placed in 256-byte blocks). This was a
  real bug that diverged the trace on its first field.
- Any batch reordering must keep these invariants: pending draws are
  flushed before anything touches pages they write *or sample*,
  `cpu_dirty` and `gpu_dirty` never overlap, and a CPU write pulls the
  pages it touches first (pixels share words).
- **Disk:** C: is full. Build with `CARGO_TARGET_DIR=J:/ps2-target` and
  keep scratch on `J:/ps2-scratch`. The first build there is slow.
- Commits: author and committer `TylerDev888 <212452325+TylerDev888@users.noreply.github.com>`, no AI
  trailers (CLAUDE.md). Run fmt, clippy `-D warnings` and tests before
  each commit.
