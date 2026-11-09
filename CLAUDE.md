# Ps2Emulator

A PlayStation 2 emulator written in Rust. Currently contains the Emotion
Engine (R5900) reference interpreter in `crates/ee`.

## Commands

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Skills

Project skills live in `.claude/skills/`:

- `ps2-architecture` — hardware overview, memory map, crate layout, references.
- `ee-interpreter` — conventions and checklist for EE instruction work.
- `rust-coding-standards` — formatting, lints, naming, docs, errors, commits.
- `emulator-testing` — test helpers and required edge cases.

## Reference implementations

Sibling checkouts used for reference only (do not copy code verbatim; this
project is GPL-3.0 but keep implementations idiomatic Rust):
`../iris` (C), `../pcsx2` (C++), `../PX86` (C#).
