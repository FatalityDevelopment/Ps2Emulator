---
name: performance
description: Performance rules and measurement workflow for this PS2 emulator — hot-path coding rules, the built-in benchmark, profiling and how to report results. Use whenever changing the CPU step loop, instruction handlers, bus dispatch, memory access, or anything that runs per instruction or per memory access.
---

# Performance

The PS2 EE runs at ~294.9 MHz. Full speed means roughly 300 million EE
instructions per second *plus* IOP, VUs and GS, so every nanosecond in a hot
path matters. Correctness comes first, but performance is a first-class
requirement, not a later phase.

## Hot paths

| Path | File |
|---|---|
| Fetch/decode/execute | `crates/ee/src/cpu.rs` (`step`), `crates/ee/src/interpreter/` |
| Virtual memory access | `crates/ee/src/memory.rs` |
| Physical bus dispatch | `crates/system/src/bus.rs` |
| RAM/ROM storage | `crates/system/src/memory.rs` |
| GS pixel pipeline | `crates/gs/src/draw.rs` (`Target::plot`), `texture.rs`, `memory.rs` |

## Rules for hot paths

- No heap allocation, `String` formatting, `Rc`/`RefCell`, locks or
  `dyn Trait` per instruction or per access. Use generics (`B: Bus`).
- Check the most common case first: main RAM before MMIO in bus dispatch,
  fixed-mapping translation before anything else.
- Keep data contiguous and power-of-two sized so masks replace bounds logic.
- Logging of unknown MMIO goes through a `#[cold]` function.
- Bus dispatch is split: an `#[inline(always)]` main-RAM fast path and an
  `#[inline(never)]` slow path for everything else. Adding devices must only
  touch the slow path, or the fast path stops inlining (this cost 20% once).
- Per-step device work is forbidden; use the scheduler (`Scheduler`) and
  lazy evaluation (see `timers.rs`). The step loop checks one deadline and
  one dirty flag.
- Prefer `match` on integers over chains of `if` for decode — the compiler
  emits jump tables.
- Don't trade away readability for unmeasured gains. Every "optimization"
  needs numbers.

## Measuring

The frontend has a built-in benchmark that runs a fixed integer/MMI/memory
loop on the full system bus:

```sh
cargo run --release -p ps2 -- bench            # prints MIPS (million instr/s)
cargo run --release -p ps2 -- bench --steps 500000000
cargo run --release -p ps2 -- bench-math       # COP2 macro, FPU, MMI and divides
```

Workflow for a hot-path change — always A/B, and gate on the
**deterministic** metric:

```sh
scripts/bench-ab.sh --icount       # host instructions per EE instruction (valgrind)
scripts/bench-ab.sh                # wall clock, best of 7 interleaved runs
scripts/bench-ab.sh main 9         # wall clock vs another ref
```

1. Run `scripts/bench-ab.sh --icount` before committing a hot-path change.
   It counts host instructions with cachegrind, so it is immune to machine
   noise and to code-layout luck. An increase > 1% needs a justification.
2. Also run the wall-clock mode. It catches cache/memory effects that
   instruction counts miss, but **code placement alone moves it ±15%**:
   identical machine code at a different address measured 10–19% apart.
   Never act on a wall-clock change that `--icount` does not confirm.
3. Put both lines in the commit message.
4. If `--icount` regresses, check inlining first:
   `nm -C --size-sort target/release/ps2 | grep SystemBus` — a hot function
   that suddenly appears as a symbol is no longer being inlined.

## Baseline history

| Change | icount (host instr / EE instr) | wall clock |
|---|---|---|
| Initial interpreter | — | 131 MIPS |
| Const-size `Memory<SIZE>`, single-cycle COUNT tick | — | 148 MIPS |
| Scheduler, timers, vblank, DMAC/SIF/GS + bus fast/slow split | — | A/B 141.7 → 149.6 |
| IOP alongside (1 IOP instr per 8 EE) | — | A/B 142.8 → 133.9 (more work) |
| IOP DMA + SIF DMA | 100.81 → 100.56 | layout noise only |
| Infallible dispatch groups return `()` (inlines `special`) | 100.49 → 94.13 | |
| COP0 deadline: derived COUNT, one compare per step; lean step | 94.13 → 83.55 | |
| EE input-line sync folded into the scheduler deadline | 83.55 → 81.54 | |
| SPU2 DMA (idle gate per IOP sync, 2 scheduler slots) | 81.60 → 81.71 | |

`bench` counts EE instructions only; the IOP runs an idle loop beside them,
so IOP costs show up per EE instruction.

**Current state:** ~81.5 host instructions per EE instruction (IOP share
included). Remaining per-instruction cost (callgrind, Nov 2026):
step bookkeeping (cycle/pc/next_pc/delay slot) ~15, two-level decode
dispatch ~17, virtual address translation for fetch+data ~10, bus ~3.5,
IOP ~6.5. These are structural: the next real win is a decoded-block
cache that skips per-instruction fetch, translation and decode (see
roadmap), not further micro-tuning.

### Real workloads: the GS dominates

`bench` is a synthetic EE loop. On a real workload the EE is not the
bottleneck: booting the SCPH-70012 BIOS to the browser (1.5 G EE
instructions, `ps2 bios <bios> --steps 1500000000`) ran at ~15 MIPS, with
~80% of the time in the GS rasterizer (`gs.write_gif` → `draw.rs`), ~13%
EE + bus, ~4% GIF DMA, ~2% IOP and ~0% VU1 (Nov 2026, timers around each
component). The boot plots ~1.4 M pixels per field, 84% textured, 53%
blended, all depth tested, at ~225 ns per pixel; full speed needs a few ns.
So GS throughput comes before the EE block cache / recompiler.

`ps2 bench-gs [--steps FRAMES]` measures the rasterizer alone on a frame
shaped like that load and prints ns/pixel. Wall clock on a laptop swings
±50% between runs, so A/B by interleaving builds and comparing the best
and the median of ~9 short runs each.

| GS change | `bench-gs` best / median (ns/pixel) |
|---|---|
| Scissor-clipped sprites, per-primitive state decoding, incremental edge functions, fixed texture filter, CT32/Z32 memory fast path (output bit-identical) | 123.3 → 81.3 / 209.9 → 159.3 |
| Span rasterizer (attributes stepped along a line), packed `u32` colours, page offset tables, pixel loops compiled per mode (`draw.rs` `mode`, `dispatch!`) over `WordRow` scanlines, `Texels` texture layouts | 92.2 → 24.0 / 106.3 → 30.5 |

The same change took the 1.5 G-instruction BIOS boot from 13.0 to 26.7
MIPS with a byte-identical final frame. Span stepping rounds differently
from per-pixel barycentrics: the pinned test scene changed in 46 of its
words, each by 1 in a colour or alpha byte of an interpolated triangle.

Next GS steps: profile `bench-gs` by kind of pixel (untextured fills are
at 1–3 ns; the textured paths are where the remaining time should be),
fixed-point attribute stepping instead of `f64`, then threads.

### Idle time

Games wait a lot: for vertical blank, for the GS, for another thread.
SOCOM II's menus spent ~97% of their EE instructions in one 7-instruction
loop polling `INTC_STAT` (`lw`/`andi 4`/`beq`), and waiting threads leave
the EE in the kernel's idle thread (`0x81fc0`, NOPs and a branch back).
A real console spends nothing on this; the interpreter spent most of its
time there. Two skips, both after PCSX2 and both free per instruction:

- **`INTC_STAT` spin** (`SystemBus::note_intc_poll`): a read more than
  8 cycles after the last event batch wakes the scheduler and the batch
  moves the EE clock to the next event.
- **NOP loops** (`System::in_idle_loop`): each event batch checks whether
  the EE sits in a NOP-only loop closed by an unconditional branch.
  The batch cadence (below) made that skip almost never fire in
  gameplay, so the recompiler also handles it: a block that is such a
  loop is never run, `Recompiler::run` moves the clock to the deadline
  and leaves `pc` where stepping would (`is_idle_loop`). SOCOM II
  gameplay, sampling profile of the same scene: native EE code 39.4% →
  34.2% of samples, event batches +1.7 points; wall clock inside the
  noise (q0→q1 −4% to +1% per interleaved round).

Skipping only moves `cop0.cycle` (`Ee::skip_to`, stopping at the next
COP0 event); everything derived from it (Count, timers, the scheduler)
stays consistent. So "EE cycles" and "instructions executed" differ:
`System::run`, `--steps` and the REPL's `run` count cycles. The REPL's
`hot <count>` prints the most executed addresses — look there first when
a game is slow. The batch cadence (an IOP sync every 256 cycles) limits a
skip to 256 cycles, so the IOP's own work bounds idle speed.

The IOP idles too: in SOCOM II's boot 91% of its instructions were the
kernel's `j .; nop` idle loop. `Iop::skip_idle` (tried at the start of
each `System::run_iop` batch) skips whole trips round a jump or branch to
itself with a `nop` slot while no interrupt can be taken: two steps there
change nothing but the cycle count, and the line only changes between
batches. IOP share of SOCOM samples 16.7% → 2.5%; boot at 3 G cycles
39.5 s → 36.9 s (median of 5, interleaved); frames identical.

Boot to SOCOM II's first menu (14 G cycles): 268 s → 201 s.

| EE change | `bench` (MIPS, median of 7) | SOCOM II boot, 3 G cycles |
|---|---|---|
| Recompiler stage 1: integer, branch and RAM load/store blocks as native code (72% of EE cycles in SOCOM's boot; the rest is FPU, COP2, MMI and scratchpad code) | 122 → 148 | 60 s → 52 s (the boot is GS-bound: EE ~25% of samples) |
| Blocks back to back in one `Recompiler::run`, through a lookup by virtual address (dispatch 25% → 18% of SOCOM samples) | 146 → 166 | 43.7 s → 42.5 s (median of 3, interleaved) |
| Block linking: exits jump into the next block through the arena's link table; cycle budget in a state slot; writes to code reported per 128-byte line | 180 → 210 | 40.4 s → 37.8 s (median of 3, interleaved); 8 G cycles 63 s → 56 s |

| EE change | `bench` (MIPS, median of 7) | `bench-math` (MIPS, median of 7) | icount `bench` / `bench-math` |
|---|---|---|---|
| Self-contained instructions interpreted inside `Recompiler::run`; most MMI, `DIV`/`DIVU`, `DIV.S`, `SQRT.S` as native code; VU0 macro operations skip the pipeline ring when nothing is in flight | 265 → 471 | 66 → 93 | 55.48 → 30.37 / 204.81 → 130.31 |

`bench-math` runs the loop of a game's own transform code (COP2 macro
operations, `LQC2`/`SQC2`, FPU divide and square root, MMI packing,
integer divide). An instruction blocks do not compile used to end the run
and go through `System::run_compiled`: ~250 host instructions a time, more
than the instruction itself. Now only instructions the rest of the machine
can notice (COP0, device registers, exceptions) do. What is left of
`bench-math` is mostly the VU0 arithmetic in the interpreter's handlers:
compiling macro operations is the next step there.

**Measure in gameplay, not just the boot.** Live play of SOCOM II's
first mission (Nov 2026, GPU renderer) spent ~30% of host time compiling:
after a deadline cut a block short, every instruction the interpreter
stepped became the start of a new block, so hot code gained a block at
nearly every instruction, the 32 MB arena filled every few G cycles and
everything was compiled again (`NtProtectVirtualMemory` 19% of samples,
`Arena::add` 5%, heap 7%). Nothing is compiled in such a tail now
(`Recompiler::tail`): 10 G cycles of gameplay 499 s → 325 s. The boot
never showed it. Compiled prefixes up to the deadline (branch
`jit-tails`) bring `bench` from 89% back to 90% native code but measured
no faster, so they are not in. Route and profiling recipe: see
`docs/remaining-work.md` (the REPL route as a command file piped into
`--interactive`; shot paths must be Windows paths).

### Gameplay: VU1 and GS

In SOCOM II's first mission (Nov 2026, timers around each component)
host time splits roughly VU1 microprograms 30–50%, GS rasterizer
30–50%, EE + everything else ~15%, IOP ~2%. The EE is not the
bottleneck in 3D scenes; the VU interpreter and the GS are. A sampling
profile of live play (Nov 2026, after EE block linking) agrees: GS ~45%
(textured `shaded_span` with a 16-bit depth buffer ~29%, uploads 5%,
sprites 4%, vertex setup 3%), VU1 ~33%, EE ~10%; gameplay runs at about
10% of console speed.

**GS traces.** `gsdump <path> <fields>` in the `--interactive` REPL
records a snapshot of the GS and every input after it
(`ps2_gs::Trace`); `ps2 bench-gs <path> [--steps N]` replays it N times
and prints ms per field and a hash of local memory. Rasterizer changes
are measured on a real trace and must leave the hash unchanged
(`F:/ps2-scratch/gst/play.gstrace`: 60 fields of SOCOM II's first
mission, 160 MB, hash `f9a356d50b8b0cb7`). Getting there takes ~15
minutes of `run`/`tap`/`shot` in the REPL (answer "No" to saving on an
unformatted card, `start`/`cross` through the intro).

In that trace 79% of textured pixels are bilinear `T8` through the
CLUT with REPEAT wrapping and MODULATE, 11% bilinear `CT16` clamped and
10% bilinear `CT32`.

| GS change | trace replay (ms/field, interleaved) |
|---|---|
| Texture format as a type parameter of the shaded-span loops (`texture::Fetch`: `Indexed8`, `Rgba32`, `Rgba16`, `AnyFormat`), chosen once per span | 115.3 → 104.4 (median of 5) |
| Depth test before shading in loops compiled with it (a pixel failing it is dropped whatever its colour) | 116.7 → 99.5 (median of 5) |
| Both, against the trace tool's build | best 112.3 → 89.3 (7 runs; medians 156 → 120 on a busy machine) |
| `T8` uploads written a line at a time through `memory::ByteRow` (80% of the 1.2 MB uploaded per field is `T8`) | 101.3 → 95.6 (median of 6) |

Tried without a measurable gain: writing uploads through the general
`Row` per line instead of per pixel; reading a bilinear sample's two
texel lines once each for `T8`; per-format sprite loops (95.7 → 93.7,
inside the noise, for 140 more loop instances).

Where textured shading goes (experiments that break the output, trace
replay): no texturing at all 102.5 → 59.6 ms/field, nearest instead of
bilinear → 91.8, so the per-pixel sampling work (Q divide, coordinate
wrap, address, texture function) costs far more than the three extra
texel reads; neither dropping the Q divide nor the palette lookup alone
is measurable. Big further gains need a different approach (a cache of
decoded textures, or the GPU renderer).

`ps2 bench-vu [--steps RUNS]` runs a vertex transform microprogram
(load, matrix multiply through ACC, CLIP, DIV/WAITQ, MULq, FTOI4, store,
counted branch) and prints ns per instruction pair. Interleave builds
and compare the best of ~7 runs (this laptop swings ±50%).

| VU change | `bench-vu` best (ns/pair) |
|---|---|
| Hazard checks from a per-register ready-cycle table instead of scanning the in-flight deque; timing info cached per micro address (keyed by the words, so `MPG` writes need no invalidation); second FMAC operand chosen once per op | 101.4 → 75.8 |

| Recompiler stage 1: upper ops decoded once into handlers compiled per arithmetic/operand/destination (`upper::fmac` const parameters); FMAC pipeline as a 4-slot ring with hazards as one 128-bit field-set test per pair in flight (sets computed at decode); decoded pair used in place | 74.3 → 51.1 |
| Lower ops decoded once into handlers (`lower::handler`, non-capturing closures per opcode, fields pre-split); the pair-conflict check and I/E bits decided at decode; decode cache validated by micro memory generation (`VuMemory::micro_generation`), so the run loop never reads micro memory | 62.1 → 49.5 (best of 15; median 70.2 → 56.8) |
| Recompiler stage 2: blocks (`micro::block`) run to a branch's delay slot, compiled per entry address and pipeline shape (`TimingKey`); each pair's timing decisions (`PairTiming`: stall, results retired) made at compile time by running `Pipeline::schedule` on a copy of the entry state and replayed at run time; blocks chained by successor links, validated once per micro memory generation | 38.8 → 31.3 (best of 15; median 43.4 → 36.1) |
| FMAC results and MAC flags of the four fields computed together without branches (`float::results`) | 33.6 → 31.6 (best of 11; median 38.2 → 36.0) |
| Recompiler stage 3: blocks as native code (`micro::native`, through `ps2_jit` vectors), registers and values in flight in state slots for a whole `Vu::run`, pipeline shape taken from the compile-time simulation | 35.6 → 15.4 (best of 5; median 41.8 → 17.2) |
| Native code clamps only operands the block did not compute (`Builder::clean`, per-lane); status bits from MAC flags by one multiply | 8.50 → 7.52 (best of 5; median 9.31 → 7.73) |
| Native code keeps a result's flags as one word that is never copied (the compiler tracks which slot each FMAC entry's, the pending and the visible flags are in), sticky status as an OR worked out when read, one exit per way out of a block, no run-time checks of the VI backup or kicks | 7.34 → 3.98 (30 fields of a SOCOM match's VU1 work, 56 M pairs, best of 7; same registers and memory) |

Native FMAC cost before the last row (`bench-vu`, Nov 2026, parts stubbed out
one at a time from 7.7 ns/pair): MAC flag computation ~1.3 ns, the
write-back of flags at retirement (`apply_flags`) ~1 ns, status bits
~0.6, copying flags into the FMAC ring ~0.6. Dropping every flag and
clamp would reach ~3.5–4.5 ns. Sticky status bits collect every
result, so flags can't simply be skipped as dead; deferring them needs
a lazy status representation inside blocks.

Gameplay split (SOCOM II, Nov 2026, main thread, after GS read-back
batching): VU1 ~41% (its native code ~28%, VIF unpack ~4.5%, the Rust
around blocks the rest), EE ~26% (native ~13.5%, interpreter and
recompiler loop ~12%), GS feeding ~5%, GPU waits ~1.3%. The GS thread
idles half the time. The EE's hottest interpreted code is the
`INTC_STAT` vblank wait (already skipped per batch: the game has EE
time to spare), a scratchpad DMA kick routine whose register accesses
side-exit, and COP2 macro code. Generalising the NOP-loop skip to
PCSX2's wait loop rule (loads and arithmetic only) made gameplay
slower (144/136 → 152/141 s): the INTC skip already covers the waits
that matter, and the extra batches cost more.

What gameplay runs (SOCOM II's first mission, Nov 2026, pairs executed):
59% of upper operations and ~33% of lower ones are NOPs (latency
padding), so per-pair overhead was most of VU1's cost; then `LQ` 14%,
`SQ` 9%, `IADDIU` 8%, FMAC arithmetic. Native VU code took 10 G cycles
of gameplay from 325 s to 242 s (`Vu::run` 23% → 8% of samples); blocks
with EFU transcendentals (`EEXP` ~1.7% of pairs) or random-number
operations stay interpreted. Native code must match the interpreter:
`crates/vu/tests/random_programs.rs` runs 200 random program sets both
ways and compares the whole unit after every `Vu::run`.

Where a pair's time went before stage 1 (sampling profiler, callees
un-inlined): timing model 38% (`begin` 16, `write_back` 12, `enter` 10),
step bookkeeping 20%, upper handlers + commit 22%, lower decode and
execution 17%. After it the step is ~42% (of which the stall check ~12%
and the cache lookup ~8%), lower ~20%, upper ~20%, `enter` ~7%.

After that the timing model (`Pipeline::begin`, `write_back`, `enter`,
`Vu::write_back`) is ~38% of a pair, the decode cache lookup ~6%, upper
handlers ~25% and lower handlers ~11%. A deadline that skips write-back
when nothing is due, plus a union of in-flight write sets to skip the
stall scan, did not help (best 58.2 against 49.5 without it): in FMAC
code something is due every cycle and the bookkeeping costs more than
it saves. The timing model has to move to compile time (stage 2).

After stage 2 (`bench-vu`, sampling profile): `Vu::run` with the pair
execution, replay, `enter` and commit inlined ~50%, upper handlers ~33%,
lower handlers ~12%; key hashing ~0.3% (successor links skip it). What
is left of the timing model is carrying out its decisions: applying
flags nobody reads, and `enter` copying the pending flags.

Flags, measured (Nov 2026): not computing FMAC flags at all would take
`bench-vu` from 38.2 to ~32 ns/pair (median). Computing them without
branches recovers about a third of that exactly. The rest cannot simply
be skipped: the sticky status bits collect every FMAC result and can be
read at any time (`FSAND`, the EE's `CFC2`), and a block can be left
after any pair, so every pair's flags must be right when it ends.
PCSX2's microVU skips them with its flag hack, which is inaccurate. With
the bookkeeping split out (`#[inline(never)]`), `replay` + `enter` +
`commit` + `apply_flags` were ~36% of samples, spread with no one hot
line; the struct a pair enters is 48 bytes either way (alignment of the
`u128` field set).

VU rules learned:
- Decide per micro address, not per pair executed: anything that only
  depends on the instruction words belongs in `Decoded`.
- The timing model is data-independent: which results are visible when
  depends only on the sequence of operations. That is what makes the
  next stage (static timing per block) possible.
- Keep an independent oracle for arithmetic
  (`specialised_fmac_handlers_match_the_reference_arithmetic`).
- `crates/vu/tests/random_programs.rs` pins a hash of what random
  programs leave (registers, flags, data memory, kicks), with programs
  stopped and resumed at random pairs and micro memory rewritten in
  between. A faster VU must keep it. To compare two builds over more
  seeds, raise the seed count in a worktree of each and compare totals.

GS rules learned:
- Check which pixel loop a game actually runs before tuning anything.
  SOCOM II draws its whole mission into a `CT32` frame with a `Z16S`
  depth buffer, which the compiled loops did not cover, so every 3D pixel
  went through `shaded_span<Row, GENERAL>` (34% of host time on its own).
  Its state mix by pixels: 79% depth test/write + blend, 21% the same
  with an alpha test that drops pixels (`AFAIL` = `KEEP`), nearly all
  textured, most fogged. Loops now exist per frame/depth layout
  (`Rows`: word/word, word/16-bit depth) and for that alpha test
  (`mode::ALPHA_TEST`). To get the mix for another game, count pixels
  per `Ops` state in the span functions for one run (a `Mutex<HashMap>`
  keyed by the `Ops` fields is enough; do not commit it).
- A pixel loop that decides its operations per pixel from runtime state
  costs ~8 ns a pixel; the same loop compiled for one combination costs
  under 1 ns. Specialise with const generics and pick the instance once
  per primitive (`dispatch!`); keep a general instance as the reference.
- Pixel loops are `#[inline(never)]`. Inlined into the primitive setup
  they share one stack frame, run out of registers and spill their state
  every pixel (15 ns for a plain fill instead of 2).
- Local memory is a fixed-size array (`Words`), so masked indices need no
  bounds checks.
- Check a GS change against `draw::tests::rasterizer_output_is_unchanged`.
  If the checksum moves, dump the scene from both builds and diff the
  words before re-pinning it, and say in the commit what changed.

Rules learned from this round:
- Hot paths must not return `Result` when they cannot fail: it blocked
  inlining of `special` (33 host instructions per call before).
- Never evaluate rarely-changing conditions per instruction; precompute a
  deadline and invalidate it on writes (`Cop0::next_event`).
- One deadline compare per step is the budget for "is anything due";
  new signals piggyback on it (`Scheduler::wake`).

Earlier lessons:
- Device outputs are synced through dirty flags, never per step (the IOP
  interrupt line per-step sync cost ~6%).
- `IOP_SLICE` 128 → 256 EE cycles halved scheduling overhead.
- Diagnostics must be bounded: an unbounded unhandled-access map made a
  runaway IOP 3× slower and grew memory without limit (`UnhandledLog` caps
  at 1024 addresses).
- Per-sync device work needs a cheap idle gate (see `System::run_sif_dma`).

Measuring: only compare icount numbers from the same `bench-ab.sh` run.
Absolute values shift by ~0.8% between checkout directories (the same
commit measured 81.55 in a worktree and 82.19 in the main checkout), so a
number from another session or path is not a baseline.

Experiments that did **not** help (don't retry without new evidence):
`panic = "abort"` (±0), `lto = "fat"` (−7%), removing the per-step INT0 sync
(±0), `-C llvm-args=-align-all-functions=6` (does not stabilise timings:
loop placement inside functions still varies).

### Threads: VU1 and the GS front end

In gameplay (Dec 2026) the emulation thread ran the EE, VU1's
microprograms and the GS front end (GIF parsing, vertex setup) one after
another. Following PCSX2's MTVU and PX86's VU1/GIF threads, VU1, its
memory and the `Gs` now live on a worker thread, `vu1-gs`
(`ps2_system::graphics`): the EE side queues ordered `Op`s (VIF writes to
VU1 memory as field-masked writes, GIF quadwords, microprogram starts,
privileged GS writes, vblank) and waits only to *read* (GS registers, VU1
memory, save states), through `GraphicsPort::get`. The GS interrupt is
predicted from a mirror of `IMR` (`ps2_gs::InterruptMask`): SOCOM II
masks every GS interrupt in gameplay, so its GIF data never makes the EE
wait. `--vu-inline` keeps everything on one thread; results are identical
either way (same final PC, GIF/VIF tests run in both modes). Frames reach
the window through `Gs::present` and a `FrameSlot`, without waiting.

Thread time after that (SOCOM II, q1 state, 2 G cycles): EE ~60%,
`vu1-gs` ~75% (native VU code ~36%), `gs` (renderer) ~85%, each
waiting on the next at times. The renderer thread was the critical path:

- **CLUT loads read back from the GPU.** SOCOM uploads its 16×16
  palettes every frame onto pages the GPU had drawn or uploaded to, so
  every `TEX0` CLUT load waited for the GPU (609 read backs per 2 G
  cycles). Small uploads onto GPU pages (≤ 4 KiB) are now written to both
  copies, and `GpuRenderer::fresh` records per 256-byte block which parts
  of a `gpu_dirty` page the CPU copy still matches; a CLUT load from fresh
  blocks needs no read back, and a page all fresh is in step again.
  Read backs 1014 → 406; the wait time hardly moved (the GPU was busy
  anyway), but the waits stop draining the GPU's queue.
- **`ps2_gpu::pages` was 14% of the renderer thread**: every draw
  computed the page set of its whole scissor (frame + depth) in case the
  CPU had to draw it, although nearly all go to the GPU. Computed only
  when needed now; the function vanished from the profile.

Headless, 2 G cycles from the q1 gameplay state, best of 3 interleaved
(this laptop swings ±20%): single thread 22.98 s, threads 20.64 s,
threads + renderer fixes 19.31 s. With the window (`--window`, 3
interleaved runs, median / best): 32.4 / 29.1 s → 27.0 / 26.6 s → 25.7 /
25.4 s, about 21% faster; same final PC in every run. Remaining on the renderer thread:
GPU waits ~30% (draw batch staging and the read backs left: one CLUT
on a drawn page, and a `T8` upload one unit wide whose page rows alias,
which the upload shader refuses), CPU uploads (`Transfers::feed`) ~12%,
CPU CLUT loads ~5%.

Second round (same state, `--window`, 4 interleaved runs, median):
26.6 s → 22.2 s, about 17% more. What each thread waited on was timed
directly (`Instant` around channel sends and receives, and around each
Vulkan fence wait with `#[track_caller]`); that showed far more than the
sampling profiler, where every wait is one `ZwWaitForAlertByThreadId`.

- **Queues sized for whole fields.** The EE was blocked 6.8 s of 22 on
  a full queue to `vu1-gs` while the worker sat idle during game logic:
  work comes in bursts. Queues of 512 batches (EE → worker, worker →
  renderer) let one field's drawing overlap the next field's logic. So
  the player does not see old frames, `GraphicsPort::present` lets
  emulation run at most `FIELDS_IN_FLIGHT` (2) presented frames ahead.
  The `CSR` reads that drain the worker (~1 per field, SOCOM's vblank
  handler) cost only 0.1–2 s: exactness needs them, since VU1 kicks can
  set `FINISH`/`SIGNAL`.
- **Frames read back without waiting.** `GpuRenderer::present` copies
  the shown pages to a host buffer asynchronously and puts the frame in
  its slot once the copy's fence has signalled (`Vulkan::retire`, at the
  latest at the next present), instead of a synchronous read back that
  drained the GPU every field. `display::capture` reads through
  `WordRow`/`HalfRow` scanlines, the format chosen once a frame: 11.8%
  → 4.3% of the renderer thread.
- **Uploads whose lines share addresses go to the GPU in bands.** A
  buffer narrower than a page (SOCOM: `T8` 64×128, one unit wide) or a
  width that is not whole pages makes lines of pages land on each other;
  the GS keeps the later write. Written a line of pages at a time, in
  order (`GpuRenderer::upload_bands`), each band is free of shared
  addresses. Synchronous read backs 3.9 s → 0.26 s per 2 G cycles.
- **Batch vectors recycled.** Each 1024-op batch was a fresh 32 KiB
  allocation freed on the other thread (`NtAllocateVirtualMemory`,
  `NtFreeVirtualMemory`, heap calls ~5% of both threads); emptied
  batches now go back on a spare channel.

After it the renderer thread idles ~25%; the EE thread (~86% busy:
recompiled code, the step loop, VIF unpack, GIF DMA) and `vu1-gs` (~82%:
native VU code 37%, `Gs::write_gif`, `Graphics::apply`) are the limits.

Third round (same state and method): ~20 s → ~15.6 s (median of 4
interleaved runs; this laptop swings 15–20 s on one build, so
compare medians of interleaved runs only). Timers showed the EE still
blocked ~2.2 s per 2 G cycles on a full queue to `vu1-gs`, though
every thread was idle 20–30% of the time.

- **Microprograms batched while the worker is busy.** Every `MSCAL`
  sent its batch at once, so a field's ~500 programs filled the
  512-batch queue with tiny batches and the EE could not go on to the
  next field's logic. Now a program is sent at once only while fewer
  than `SHORT_QUEUE` (4) batches wait; otherwise it rides in a full
  1024-op batch. The renderer's batches grew from 64 to 256 commands
  for the same reason. EE blocked on the queue 2.2 s → ~1 ms. This
  change gave nearly all of this round's gain.
- **Cheaper renderer-thread CPU work** (no gain alone, because the
  renderer was not then the bottleneck, but now it idles more):
  `T8` uploads a page-run at a time (`ByteRow::write_run`), CLUT loads
  through scanlines, frame output read a line at a time straight into
  the merged frame, tile binning testing each primitive/tile pair once,
  `floor_div` in 64 bits when the operands fit, 4 draw staging slots and
  2 page-push buffers (push waits 0.9 s → 0.01 s).
- **The per-field `CSR` read is not the limit.** It still drains the
  worker (~2 s of waiting per 2 G cycles), but answering it from an
  EE-side mirror (inexact for `FINISH`/`SIGNAL`) measured no faster: the
  wait just moves.
- **GPU:** the draw staging waits (~1.6 s) stayed with 4 slots as with
  2, and the GPU's 3D engine averaged ~55% busy (GTX 1050 Ti): it
  works in bursts.

Fourth round (Dec 2026; SOCOM 1, a two-player match, whose blocks average
10 pairs, `--window`, no network): 40% → 56–60% of full speed on an
i7-8750H that heat held at 2.0–2.5 GHz. `vu1-gs` was ~93% busy, two thirds
of it native VU1 code, with the EE waiting for it in `present`.

- **Measure a live match, not a dropped one.** A save state of an online
  game loses its peer soon after loading with `--network`, and the scene
  gets much lighter. Without `--network` it stays as heavy as in play.
- **VU1 native code** (the table above): speed after the first seconds
  44% → 61%; CPU time of `vu1-gs` 6.2 → 3.9 s per 800 M cycles.
- **GIF data in runs** (`Gs::write_gif_run`), image data 512 bytes at a
  time, each displayed line merged once: `vu1-gs` 3.16 → 2.56 s and `gs`
  2.77 → 2.47 s per 600 M cycles (best of 6).
- **EE and system**: register caching in EE blocks, a bigger dispatch
  table, `CSR` reads that only use `FIELD` answered without draining the
  worker: EE thread 4.8 → 3.6 s per 800 M cycles, but only 42% → 45% of
  full speed, as VU1 was the limit.
- **Window pacing**: a field shown late no longer moves the schedule, so
  short fields make up for long ones.
- **Watch the clock speed.** `\Processor Information(_Total)\% Processor
  Performance` showed 75–117% of the base clock during play where this
  CPU boosts to ~180%, at 96 °C. Compare builds interleaved only.

Did not help: dropping redundant loads, stores and dead operations from
VU1 blocks before translation (3.94 → 3.92 ns/pair); the GTX 1050 Ti
instead of the integrated GPU (56% against 60%, more CPU time in every
thread).

## Profiling

On Windows (no admin rights, nothing to install) there is a sampling
profiler that resolves to functions and source lines:

```sh
cargo build --release -p ps2
python scripts/sample-profile.py -- C:/full/path/target/release/ps2.exe bench-vu --steps 20000
# a running emulator (e.g. a replay that has reached gameplay), for 20 s:
python scripts/sample-profile.py --pid <PID> --seconds 20 --exe C:/full/path/ps2.exe
```

It samples the main thread's instruction pointer, so a copy of the exe
needs its `ps2.pdb` beside it. Inlined code is charged to the outermost
call that was not inlined: to split a hot function, mark its callees
`#[inline(never)]` for the measurement only. Use it before optimising
anything; guesses about this code have been wrong more often than right
(the VU's cost was its timing model, not its arithmetic).

With valgrind (Linux):

```sh
cargo build --release -p ps2          # release profile keeps debug info
valgrind --tool=callgrind target/release/ps2 bench --steps 2000000
callgrind_annotate callgrind.out.*    # where the host instructions go
# or, where available: perf record -g target/release/ps2 bench
```

## Roadmap

The interpreter is the reference; each stage is validated against it.
Where the time is decides the order (sampling profiles, Nov 2026):
loading and menus are EE-bound (~80% EE interpreter, ~15% IOP); 3D
gameplay is VU1- and GS-bound.

Recompiler stages, per processor (VU1 first, then EE, then IOP):

1. **Decode once** into handlers and operand data per address. Done for
   the VU (upper and lower operations, timing information, pair rules).
   Not for the EE: its `match` already compiles to a jump table with each
   instruction inlined, and a cached handler table measured 21% slower
   (136 → 107 MIPS median): an indirect call that cannot be inlined, and
   a cache lookup costing what the fetch it replaces did.
2. **Blocks**: straight-line runs ending at a branch's delay slot. A
   block is validated once (its words compared with memory) instead of
   per instruction, and for the VU the timing model runs at compile time:
   stalls and the pair whose flags/Q/P are visible at each read become
   constants, keyed by the pipeline state on entry (as PCSX2's microVU
   does). Done for the VU (`micro::block`): timing is decided at compile
   time and replayed, the interpreter's step stays the reference and debug
   builds check every replayed pair against it. Still to do: flags nobody
   reads are never computed. Not for the EE on their own: dropping the
   per-instruction interrupt and scheduler checks, or the fetch's address
   translation, gained nothing measurable on `bench` (Nov 2026), so EE
   blocks only pay as native code (stage 3).
3. **Native code** for blocks (x86-64 first), in `crates/jit`: the one
   crate allowed `unsafe` (only its `memory.rs`), with a safe API. Blocks
   are compiled from a small register-machine IR (`Op`) into an `Arena`;
   their only effect is on a `&mut [u64]` state and a `&mut [u8]` memory,
   slots checked at compile time and addresses masked to the memory, so a
   wrong block computes wrong values but cannot touch other memory.
   **EE stage 1 done** (`ps2_ee::Recompiler`): integer ALU, shifts,
   branches and jumps, and loads/stores to main RAM run as native code;
   the GPRs are `u64` slot pairs in `Ee::state` the blocks address
   directly. Other accesses (I/O, scratchpad, misaligned, stores to pages
   holding compiled code) leave the block before the instruction and the
   interpreter does them; blocks run only while each fits the cycle
   budget, so results are exactly the interpreter's (differential tests
   on random programs; SOCOM II frames byte-identical over 8 G cycles).

   **Block linking done:** an exit to a known address jumps straight into
   the block there (`ps2_jit::Op::Link`, through the arena's link table:
   no code patching, and the table only ever holds checked entries of the
   same layout). The cycle budget lives in a state slot; each block takes
   its length on entry and early exits give back the rest. Blocks reached
   through Rust come from a direct-mapped lookup by virtual address.
   `ps2_system::ram::Ram` reports the first write to each 128-byte line
   blocks came from; before anything runs, the blocks over written lines
   are compared with memory and the changed ones dropped and unlinked.
   Lines, not 4 KiB pages: the kernel keeps variables next to its code,
   and page granularity re-checked page 0x1000 five million times in
   SOCOM's boot (a third of all samples).

   Next, by measurement (SOCOM II boot, Nov 2026): only ~4% of EE
   instructions are still interpreted, no kind above ~1% (FPU, LQC2/COP2
   macro, MULT/HI/LO, MFC0/MTC0 each a fraction of that). Register jumps
   (`JR`/`JALR`, function returns) still go back to Rust; a lookup in
   native code would chain them too. Then register caching, and the
   remaining instruction kinds.
   Still to add for the VU: floats and SSE. The interpreters stay as the
   portable fallback and the oracle for differential tests.

   Keep `Ee::step` and `Ee::execute` `#[inline(always)]`: with two
   execution loops (interpreted and compiled) LLVM otherwise keeps them
   out of line and the interpreter loses ~30% on `bench`.

GS: threads (rasterize on a worker, bands across cores) come before any
recompilation there.
