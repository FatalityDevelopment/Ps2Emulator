# Remaining work (handoff, Nov 2026)

Where the emulator stands after the EE recompiler, IOP and GS work of
Nov 2026, and what is left, in order. The GPU renderer's design lives
in [`gpu-renderer.md`](gpu-renderer.md); performance history and rules
in `.claude/skills/performance/SKILL.md`.

## State

| Area | State |
|---|---|
| EE | Recompiler: integer/branch/load-store/FPU moves/multiplies as native code, blocks linked through the arena's link table, exact deadlines. ~10% of gameplay time. |
| IOP | Idle-loop skip; ~2% of samples. |
| VU1 | Decoded blocks (recompiler stages 1–2), not native code. ~33% of gameplay time. |
| GS (CPU) | Fixed-point arithmetic (bit-reproducible), per-format textured loops, early depth test. ~45% of gameplay time. Gameplay runs at ~10% of console speed. |
| GS (GPU) | `crates/gpu`: Vulkan through `ash`, WGSL shaders compiled by `naga`. `GpuRenderer` (branch `gpu-draw`) draws every primitive kind with the whole pixel pipeline on the GPU, bit-exact with the CPU renderer; memory is kept in step per 8 KiB page; batches run asynchronously. `--renderer gpu` for `bios`, `elf`, `bench-gs <trace>`. BIOS boot to 1 G cycles: ~13.6 s vs ~21.7 s on the CPU renderer (Intel UHD 630). GS-only trace replay: about level. Next steps in [`gpu-performance-handoff.md`](gpu-performance-handoff.md). |
| Tools | `gsdump` (REPL) + `ps2 bench-gs <trace>`: replay real GS frames, hash of local memory. |

Open PRs/branches at handoff: `gpu-transfers` (this work, see below)
on top of PR 35 (`gpu-skeleton`).

## Next steps, in order

### 1. Finish milestone 3 (GPU memory operations) — small
- Branch `gpu-transfers`: `memory::Layout`/`Table` (format addressing as
  data; `Row::new` is checked against it by `rows_follow_their_layouts`),
  generic `write_pixels`/`read_pixels` shaders, `Gpu::copy` (refuses
  overlapping pages). All tested against `LocalMemory` on the GPU.
  Open its PR after PR 35 merges.
- Note: making `Row::new` *derive* from `Layout` cost ~9% on the trace
  replay (`Row::new` runs per pixel in uploads), so it stays hand-written
  and the test ties the two together.

### 2. Milestone 4: GPU drawing — large, the main goal
Per `gpu-renderer.md`:
1. ~~Make `Renderer` public~~ — done (`Draw::vertices()`/`registers()`;
   a GPU-ready encoding with the fixed-point planes still has to come
   from the rasterizer's setup, which is private in `draw.rs`).
2. `GpuRenderer` (`crates/gpu/src/renderer.rs`) — skeleton done: pull/push
   between the two memories, GPU uploads, replay of cut-short uploads on
   the CPU. Still to do: CLUT loads, downloads and local→local copies on
   the GPU (`read_pixels`/`copy`; 24-bit pixels straddle quadwords),
   per-page tracking instead of whole-memory syncs.
3. `--renderer cpu|gpu` — done; the GPU is the default for `bios`/`elf`
   (falling back to the CPU renderer, with the reason, without a usable
   Vulkan device).
4. Rasterization in compute — triangles and sprites with the whole
   pixel pipeline and texturing (every texture format, CLUT palettes,
   nearest/bilinear by LOD, wrap modes, `TFX`) are done: `Draw::setup` ->
   `Primitive`, `crates/gpu/shaders/draw.wgsl`, `crates/gpu/src/draw.rs`.
   One invocation per pixel; the CPU bins primitives into 8×8 tiles and a
   workgroup walks its tile's list in order. Bit-identical to the CPU on
   random scenes (`untextured_primitives_match_the_cpu`, despite the name
   it covers textures, render to texture and every format). Still to do:
   mipmapping (not emulated on the CPU either), a primitive sampling what it writes
   itself or an earlier one of its batch (handled by splitting batches
   or falling back to the CPU — measure how often that happens in games).
   WGSL traps found: `i64(u32)` sign-extends on the Intel UHD 630, so
   64-bit values are assembled from 16-bit halves; i64 division is very
   slow there (it was ~60% of shader time), so `floor_div` estimates in
   f32 and refines. Lines: a pixel's thread finds the few DDA steps that
   can plot it by estimate rather than walking every step.
5. Run the GS on the GPU while the CPU emulates the next field.

### 3. VU1 native code — done (Nov 2026)
`micro::native` compiles blocks to native code (gameplay 325 s → 242 s
per 10 G cycles). Left: blocks with EFU transcendentals or random-number
operations (interpreted whole; native segments around them would cover
them), linking native blocks to each other, and the Rust work per block
(lookup, `Arc` of the exit's pipeline shape).

### 4. Smaller items
- Workspace `rust-version` says 1.85 but the code needs 1.88 (`if let`
  chains). Raising it enables version-gated clippy lints in every crate
  (`is_multiple_of`, `collapsible_if` …) — a mechanical sweep; measure EE
  hot paths (`scripts/bench-ab.sh --icount`) after it.
- EE: compiling only hot blocks (PX86 compiles after 32 runs) — the
  recompiler spends ~2% of gameplay making code pages executable.
- `std::hash` SipHash shows up at ~1% of gameplay (VU block lookups):
  use a cheaper hasher.
- GS CPU renderer: textured sprites, vertex setup (7%) and uploads (12%)
  are the remaining hot spots after sampling; a cache of decoded
  textures is the next big software win if the CPU path still matters.
- NVIDIA GTX 1050 Ti is invisible to Vulkan (2019 driver): update the
  driver to develop GPU rendering on it instead of the Intel UHD 630.

## Measurement workflow (keep using it)
- EE: `python F:/ps2-scratch/ee/ab.py 7 <exe…>` (bench, interleaved).
- SOCOM boot: `F:/ps2-scratch/jit/socom_ab.py 5 3g <exe…>`; frames vs
  the interpreter in `F:/ps2-scratch/jit/socom/` (`i2.*` = reference).
- GS: `python F:/ps2-scratch/gst/gsab.py 5 F:/ps2-scratch/gst/play.gstrace <exe…>`
  (checks every hash matches).
- Gameplay: `--interactive` REPL; route to the first mission: run ~34g,
  `tap cross` (unformatted card), `start`×4, New Game → defaults, answer
  **No** to saving (`tap right`, `tap cross`), `cross`+`start` through the
  cutscene, Deploy (5× down, cross), ~12g load, `start`, `cross` ×2–3.
  Profile a running session with `scripts/sample-profile.py --pid`.
