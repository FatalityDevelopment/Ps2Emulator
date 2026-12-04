# GS rendering on the GPU: plan

Two rendering modes for the Graphics Synthesizer, chosen with
`--renderer cpu|gpu`:

- **CPU** — the software rasterizer in `crates/gs`: the reference every
  other mode is checked against, the fallback when no Vulkan device is
  usable, and the default for `bench-gs`.
- **GPU** — the default for `bios` and `elf`: a Vulkan compute renderer (through `ash`) that does the same
  work on the GPU, in the style of paraLLEl-GS: the GS is *emulated* in
  compute shaders (its own rasterization, texturing and pixel pipeline on
  its own 4 MiB of swizzled memory), not translated into GPU triangles.

## Why this design

- **Speed.** In SOCOM II's first mission the GS is ~45% of host time and
  even after the software tuning a field of GS work takes ~90 ms (a
  console does it in 16.7). The GPU does per-pixel work in parallel and
  runs concurrently with the EE/VU on the CPU.
- **Correctness first.** A compute renderer runs the GS's rules, so the
  hardware-renderer problems (approximate blending, texture cache and
  render-target guessing, per-game fixes) do not arise. paraLLEl-GS shows
  it reaches software-renderer accuracy at GPU speed.
- **Checkable.** GS traces (`gsdump`, `ps2 bench-gs`) replay real frames.
  The goal is that a trace replayed through both modes leaves **the same
  local memory, bit for bit** — a stronger bar than paraLLEl-GS sets
  itself, and what makes the GPU mode safe to change.
- **Raw Vulkan** is the fastest option and the only one exposing what a
  compute rasterizer needs (subgroup operations, 8/16-bit storage,
  fragment-shader interlock for later). `wgpu` is safe but slower per
  draw and lacks feedback loops and framebuffer fetch.

## Exactness: one arithmetic for both modes

The CPU rasterizer interpolates in `f64`. GPUs are slow at `f64` (the
GTX 1050 Ti runs it at 1/32 rate, Intel UHD 630 has little), so a GPU
copy of today's arithmetic would either be slow or differ in the last
bit. Instead:

1. **Define the GS pixel arithmetic in integers/fixed point** — edge
   functions, attribute interpolation (colour, STQ, Z, fog), the Q
   divide, texel coordinate rounding — following the hardware's DDA as
   closely as references allow (PCSX2's `GSDrawScanline`/`GSRasterizer`,
   iris). This is a correctness improvement in itself.
2. **Move the CPU renderer onto it first** (its own PR: hashes change on
   purpose; checked against PCSX2 where frames differ visibly).
3. **Implement the identical arithmetic in the shaders.** Equality on
   every trace is then a test, not a hope.

**The shared arithmetic (milestone 2, done)** — in `crates/gs/src/draw.rs`:

- Coverage: integer edge functions on 12.4 positions, pixel centres,
  top-left rule (unchanged).
- Every attribute (R, G, B, A, Z, fog, S, T, Q or U, V) is a `Plane` in
  16-bit-fraction fixed point: `origin + dx·(x − x0) + dy·(y − y0)` with
  wrapping `i64` arithmetic. Planes are set up once per primitive on the
  CPU with exact `i128` division rounded down — the GPU renderer receives
  them ready-made and only adds integers per pixel. Sprites use
  one-dimensional ramps, lines exact integer interpolation per step.
- Colour, fog and depth: the integer part, clamped (`whole`).
- `S`, `T`, `Q` are scaled per primitive by one power of two so the
  largest is below 2^30 (`Coordinates`); texel coordinates with 8
  fraction bits are `floor(S·width·256 / Q)`, an exact integer floor
  division (`floor_quotient`: one `f64` division plus an integer fix-up on
  the CPU; a GPU may use `i64` division). The LOD threshold on `|Q|` is
  scaled the same way at setup. `UV` texels are 12.4 values shifted.

Against the earlier `f64` renderer, a 60-field SOCOM II trace differs in
0.11% of the displayed frame's pixels (at most 7 per channel) at the
same speed; the boot to the menus is pixel-identical.

## Architecture

```
crates/gs        GS front end: registers, GIF parsing, primitive assembly,
                 transfers, CLUT loads — unchanged in behaviour — calling a
                 `Renderer` for everything that touches local memory:
                 draw(batch of primitives + state), upload, download,
                 local-to-local copy, read for display, flush.
                 `CpuRenderer`: today's rasterizer behind that trait.
crates/gpu       `GpuRenderer`. The only crate besides `crates/jit` allowed
                 `unsafe`, confined to one module wrapping `ash` behind a
                 safe API (device, buffers, pipelines, submissions, fences).
                 Shaders compiled to SPIR-V at build time.
crates/frontend  `--renderer cpu|gpu` (GPU by default for `bios`/`elf`);
                 GPU falls back to CPU, printing why, when no Vulkan
                 device fits.
```

**GPU renderer outline**

- **Local memory** lives on the GPU as a 4 MiB storage buffer in the
  PS2's own swizzled layout. The CPU copy is brought up to date only
  when something reads it (downloads, the display, a CPU fallback),
  tracked per 8 KiB page.
- **Batches.** The front end queues primitives with their state; a batch
  is submitted at a hazard: a draw sampling pages a pending draw writes
  (render to texture), an upload into pages being sampled or drawn, a
  download or display read, a vertical blank. Within a batch: uploads
  and copies, CLUT updates, then rasterization.
- **Rasterization** (as in paraLLEl-GS): primitives are binned into
  32×32-pixel tiles (u16 primitive lists per tile); one workgroup per
  tile walks its primitives in order, a subgroup covering a block of
  pixels, keeping the tile's colour and depth in shared memory and
  writing them back at the end. Order within a pixel is preserved, so
  blending and depth stay exact.
- **Texturing** reads texels straight from the swizzled memory buffer
  (no texture cache to invalidate), CLUT from a buffer of CLUT snapshots
  taken as `TEX0` loads happen. An unswizzled-texture cache is a later
  optimisation, measured.
- **Display**: read the displayed buffer back and present it as today;
  presenting from the GPU directly (swapchain) comes later.

## Milestones (each a PR, each checked on traces)

0. **Prerequisites.** Done: the `unsafe` exemption for `crates/gpu` is
   in CLAUDE.md, and shaders are WGSL compiled by `naga` at build time
   (pure Rust, so CI compiles and validates them; it supports the `i64`
   the planes need and subgroups). CI has no GPU: GPU tests skip without
   a Vulkan device.
1. **`Renderer` trait** in `crates/gs` with the current rasterizer as
   `CpuRenderer`. No behaviour change: every trace hash stays the same.
2. **Fixed-point GS arithmetic** in the CPU renderer (see above). Done;
   frames compared with the previous renderer (PCSX2 comparisons need a
   trace converter, left for when a game looks wrong).
3. **`crates/gpu` skeleton:** instance/device selection, the memory
   buffer, uploads/downloads/local copies and display reads on the GPU,
   draws still on the CPU. Trace replays must match the CPU mode.
   *First half done:* the crate (`ash`, loaded at run time; WGSL shaders
   compiled and validated by `naga` at build time, no SDK), GS memory on
   the GPU, and `PSMCT32` uploads swizzled by a shader that matches
   `LocalMemory::write` word for word. *Second half done:* every storage
   format (`memory::Layout` describes the addressing as data), pixel
   reads, and local copies (refused when source and destination share a
   page), all matching the CPU. The `GpuRenderer` itself moves to
   milestone 4: with drawing still on the CPU it would only shuttle
   memory between the two.
4. **Untextured triangles and sprites** (flat and Gouraud), depth test
   and write, scissor, frame masks, in compute with tile binning.
5. **Texturing:** the formats SOCOM uses first (`T8` + CLUT, `CT32`,
   `CT16`), nearest and bilinear, wrap modes, `TFX`.
6. **The pixel pipeline:** alpha test, destination alpha, blending,
   `COLCLAMP`, `PABE`, `FBA`, fog, every frame/depth format; render to
   texture across batches.
7. **Frontend:** `--renderer gpu` for `bios`/`elf`/`bench-gs`, fallback,
   and the GS running on the GPU while the CPU emulates the next field.
8. **Performance:** batching heuristics, an unswizzled texture cache,
   presenting through a swapchain. Optional later: super-sampling.

## This machine

- **Intel UHD Graphics 630** is the only Vulkan device found (Vulkan
  1.3.215; subgroup size 32; 8/16-bit storage, int16/int64, fragment
  shader interlock; 32 KiB shared memory). Enough to develop and verify
  on, not fast.
- **NVIDIA GeForce GTX 1050 Ti** (driver 582.78, Vulkan 1.4) is visible
  too since its driver was updated; `PS2_GPU_DEVICE=NVIDIA` picks it. The
  GPU tests, the trace and the boot run on both and must match the CPU
  renderer on both.

## Choosing the GPU

`ps2 gpus` lists the Vulkan devices (`--json` for Code Designer Studio),
the automatic choice first: an integrated GPU before a discrete one, which
was faster on this laptop (the renderer waits on many small read backs).
`--gpu <part of a name>` picks another (`PS2_GPU_DEVICE` does the same when
`--gpu` is absent); a name no device has falls back to the automatic choice
with a note. `--renderer cpu|gpu|auto` chooses the renderer. Studio passes
both from its **Ps2Emulator: Renderer** and **Ps2Emulator: GPU** settings.
The startup line names the device used and the others found.

## Portability: what must hold on every GPU

The renderer is checked on two GPUs from different vendors; what one
driver tolerates another may not. The rules it follows:

- **Order between workgroups is undefined.** Pixels keep their order
  only because one invocation owns a pixel and walks the batch's
  primitives in order. That holds only while every frame and depth word
  is reached through one buffer layout (base, width, format) per batch:
  `GpuRenderer::queue` draws the batch first when a primitive touches
  frame or depth pages through another layout, and sends a primitive
  whose own frame and depth buffers share pages to the CPU. Without
  this the result depends on the GPU's scheduling (the test
  `layouts_sharing_pages_match_the_cpu` then differs from the CPU on
  3593 words on the UHD 630 and on 3231 on the GTX 1050 Ti). Depth a
  test only reads (`ZMSK`) counts too: uploads and copies onto it wait
  for the pending draws, and a primitive drawn by the CPU renderer reads
  it back first.
- **Memory types by property, not position.** Buffers the CPU reads back
  use host-cached memory where the device has it (`Memory::Readback`):
  a discrete GPU lists uncached, write-combined host memory first, and
  CPU reads of it are slow.
- **No reliance on unspecified behaviour:** shaders stay in bounds
  (`robustBufferAccess` only keeps a stray access inside its buffer), use
  no subgroup operations, and the f32 shortcuts in `floor_div` and
  `texel_quotient` stay exact with the 2.5 ULP division Vulkan allows.
- **Checking with validation:** install the Vulkan SDK (or the Khronos
  validation layer) and run with `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation`.

## Risks

- **Effort:** this is the largest component of the emulator after the
  CPUs; milestones 4–6 are each several weeks of careful work.
- **Fixed-point spec:** matching the hardware's DDA exactly needs
  references and hardware-verified tests; getting it wrong costs
  accuracy in both modes at once. Mitigated by comparing frames with
  PCSX2 on traces.
- **Drivers:** emulators carry Vulkan driver workarounds (PCSX2's and
  DuckStation's NVIDIA fixes); compute-only use avoids most of them.
- **`unsafe`:** all Vulkan calls are `unsafe`; they stay in one module of
  one crate behind a safe API, like `crates/jit`.

## References

- Themaister, *PlayStation 2 GS emulation – the final frontier of Vulkan
  compute emulation* (2024): paraLLEl-GS design (binning, deferred
  shading, page tracking, hazards).
- libretro, *LRPS2 – the new PlayStation 2 core with a brand new LLE
  renderer* (paraLLEl-GS in use).
- PCSX2 `pcsx2/GS/Renderers/SW` (software rasterizer arithmetic) and
  `Vulkan` (device handling, driver workarounds), in `../pcsx2`.
