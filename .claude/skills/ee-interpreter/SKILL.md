---
name: ee-interpreter
description: How to add, fix or review Emotion Engine (R5900) instructions in crates/ee — decode tables, register-write rules, exceptions, FPU/MMI conventions and where to find reference semantics. Use for any change under crates/ee/src/interpreter, cpu.rs, cop0.rs or fpu.rs.
---

# Working on the EE interpreter

## Where things live

| File | Contents |
|---|---|
| `crates/ee/src/cpu.rs` | `Ee` state, `step`, delay-slot model, `raise` (exception entry), register helpers |
| `crates/ee/src/memory.rs` | address translation, scratchpad, alignment checks (`load`/`store`) |
| `crates/ee/src/interpreter/mod.rs` | primary/SPECIAL/REGIMM decode tables; trivial ops inline |
| `interpreter/alu.rs` | overflow-trapping arithmetic |
| `interpreter/branch.rs` | jumps and linking branches |
| `interpreter/load_store.rs` | loads/stores incl. LWL/LWR/LDL/LDR/SWL/SWR/SDL/SDR, LQ/SQ, LWC1/SWC1 |
| `interpreter/muldiv.rs` | MULT/DIV/MADD for pipelines 0 and 1 |
| `interpreter/mmi.rs` | MMI0-3, PMFHL/PMTHL, packed shifts |
| `interpreter/cop0.rs` / `cop1.rs` | COP0 and FPU instructions |
| `interpreter/cop2.rs` | COP2 decode, QMFC2/QMTC2/CFC2/CTC2, LQC2/SQC2, BC2; macro ops run in `ps2-vu` (`Vu::execute_macro`) through `Bus::vu0` |
| `crates/ee/src/fpu.rs` | PS2 float rules (no NaN/Inf, denormals → 0, round toward zero, clamping) |
| `crates/ee/src/disasm.rs` | disassembler — add the mnemonic here too when adding an instruction |

## Execution model

- `pc` = next instruction, `next_pc` = the one after. `step` sets
  `current_pc`, advances both, then executes.
- Branches call `self.branch(cond, i)` / `self.jump(target)`, which only
  rewrite `next_pc` → one delay slot. Likely branches use `branch_likely`,
  which skips the delay slot when not taken.
- Branch targets are relative to the delay slot (`self.pc` at execute time).
  The link value is `self.next_pc`.

## Register-write rules (most common source of bugs)

- Non-MMI instructions write only the **low 64 bits** of a GPR:
  `set_gpr64` / `set_gpr32` (sign-extends a word). Upper 64 bits are preserved.
- MMI and LQ write all 128 bits: `set_gpr128`.
- All setters ignore `$zero`. Never write `self.gpr[..]` directly.
- 32-bit results (`ADDU`, `SLL`, `LW`, `MFC0`...) are sign-extended to 64.
- HI/LO are 128-bit; pipeline 0 uses the low doubleword, pipeline 1
  (`MULT1`, `DIV1`, ...) the high one. Use `set_hilo(pipe, lo, hi)`.

## Exceptions vs. errors

- Guest-visible faults: `self.raise(Exception::X)` then return. Raising sets
  EPC/BD/ExcCode and jumps to the vector. Do not write the destination
  register when an instruction faults.
- Memory access: `let Some(v) = self.load::<u32, B>(bus, addr) else { return };`
  — alignment errors are raised for you.
- Coprocessor checks: `if !self.require_coprocessor(n) { return }`.
- Valid-but-not-emulated instructions: `return Err(self.unimplemented(i, "NAME"))`.
  `step` restores the PC so the host can report it. Never `panic!` or
  silently ignore an instruction.
- Undefined encodings: `Exception::ReservedInstruction`.

## Adding an instruction — checklist

1. Find the encoding in the decode table (`mod.rs`, or the group function
   in `mmi.rs`/`cop0.rs`/`cop1.rs`). Keep tables sorted by opcode value.
2. Look up semantics in this order: Sony EE Core Instruction Set Manual →
   PCSX2 (`../pcsx2/pcsx2/R5900OpcodeImpl.cpp`, `MMI.cpp`, `FPU.cpp`) →
   iris (`../iris/src/ee/ee_uncached.c`). PCSX2 wins on edge cases; note any
   deliberate divergence in a doc comment.
3. One-liners go inline in the table; anything else gets a `op_*` method in
   the matching module with a `///` comment naming the instruction(s).
4. MMI: use the lane helpers in `crates/ee/src/lanes.rs` (`words`,
   `halves`, `map_words`, ...) instead of manual shifting.
5. FPU: read operands with `self.fpu.value(r)` (already sanitized), compute
   in `f64`, store with `write_fd`/`write_acc` (sets O/U flags) or
   `round_toward_zero` (no flags).
6. Add tests (see the `emulator-testing` skill): normal case + every edge
   case (overflow, division by zero, saturation, sign extension, `$zero`).
7. Add the mnemonic/operand layout to `disasm.rs` with a test.
8. `cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test`.
9. Hot path? Run `ps2 bench` before/after (see the `performance` skill).

## Debugging boot

```sh
cargo run --release -p ps2 -- bios path/to/bios.bin --steps 5000000 --trace 40
```

Prints console output (KPUTCHAR), the IOP console (module `Kprintf` and
stdout output), the last 40 instructions disassembled,
the most-hit unhandled MMIO addresses and where execution stopped.

## Known gaps (good next tasks)

- COP2 timing: VU0 microprograms finish inside `VCALLMS`, so interlocks
  never wait and `BC2T` never branches. Buses without `Bus::vu0` (test
  buses) report COP2 as `EeError::Unimplemented`.
- TLB-based translation and TLB refill/invalid/modified exceptions.
- Level 2 exceptions (NMI, performance counter, debug) and the
  `MFPS`/`MTPS`/`MFBPC`... sub-encodings of COP0 regs 24/25.
- Cycle-accurate timing (currently 1 cycle per instruction) and caches.
