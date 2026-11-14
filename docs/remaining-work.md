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
| GS (GPU) | `crates/gpu`: Vulkan through `ash`, WGSL shaders compiled by `naga`. Local memory on the GPU; pixel writes/reads in all 13 formats and local copies, matching the CPU word for word. No drawing yet. |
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
1. Make `ps2_gs::renderer::Renderer` public (today `pub(crate)`) and give
   `Draw` read access (or a GPU-ready encoding: vertices as the fixed-point
   planes of `draw::planes`, the context registers).
2. `GpuRenderer` in `crates/gpu` implementing it: memory authoritative on
   the GPU; transfers through `write_pixels`/`read_pixels`/`copy`
   (streaming uploads: buffer partial pixels, 24-bit ones straddle
   quadwords); CLUT loads; display reads via `read_pixels`/`read_memory`.
   Anything not yet on the GPU falls back to `CpuRenderer` with a
   page-level sync (download the pages it reads, upload the pages it
   writes; `pages()` in `crates/gpu/src/lib.rs` computes page sets).
3. `--renderer cpu|gpu` in the frontend (`bios`, `elf`, `bench-gs`);
   `bench-gs <trace> --renderer gpu` must print the same memory hash as
   the CPU (currently `41bc3bc08cb3f294` for `play.gstrace`).
4. Rasterization in compute: untextured triangles/sprites first (tile
   binning, 32×32 tiles, one workgroup per tile, primitives in order),
   using exactly the CPU's `Plane` arithmetic (`i64`, wrapping) and
   `Edge` coverage. Then textures (`T8`+CLUT, `CT32`, `CT16` first —
   79/10/11% of SOCOM's textured pixels), then the pixel pipeline
   (alpha test, blending, fog, FBA, all formats), render to texture.
5. Run the GS on the GPU while the CPU emulates the next field.

### 3. VU1 native code — large, second biggest cost
VU1 microprograms are ~33% of gameplay. Next is recompiler stage 3
(native code); `crates/jit` needs float/SSE operations first. See the
VU sections of the performance skill.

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
