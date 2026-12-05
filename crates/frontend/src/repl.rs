//! `--interactive`: drives a headless run with commands on standard input.
//!
//! Booting a game to the point of interest takes minutes, so a fixed
//! script of presses (`--press`) has to be replayed from power-on for every
//! correction. Here the emulator stays alive between commands, one per
//! line:
//!
//! - `run <count>` runs that many EE cycles (idle loops are skipped, so
//!   this can be fewer instructions);
//! - `tap <button>[,<button>...]` holds controller port 1 buttons for a few
//!   fields, then runs as many fields with them released;
//! - `shot <path>` writes the displayed frame as a PPM image;
//! - `gsdump <path> <fields>` records a GS trace of the next `fields`
//!   fields (replay it with `ps2 bench-gs <path>`);
//! - `regs` prints the EE registers and the IOP program counter;
//! - `dis <address> [count]` disassembles EE code and `mem <address>
//!   [count]` prints words (main RAM, IOP RAM at `1c000000` and the boot
//!   ROM only, so nothing with read side effects is touched);
//! - `dma` prints the EE and IOP DMA channel registers and the SPU2 transfer
//!   registers of both cores;
//! - `io <address> [count]` reads words straight from the EE bus, registers
//!   included (a few, such as FIFOs, change when read);
//! - `save <path>` saves the whole machine to a save state file and
//!   `load <path>` loads one (see [`crate::save_state`]);
//! - `trace <count>` executes instructions one at a time, printing each;
//! - `hot <count>` executes that many instructions and prints the most
//!   executed addresses (where the EE spends its time);
//! - `quit`, or the end of the input, stops; the usual report follows.
//!
//! New EE and IOP console text is printed after each command, then
//! `ok <EE cycles run> pc=<EE pc>` or `error: <message>`. Feed it
//! from a pipe, e.g. `tail -f commands.txt | ps2 bios ... --interactive`.

use std::io::{BufRead, Write};

use ps2_ee::{EeError, Instruction, disasm::GPR_NAMES, disassemble};
use ps2_system::System;

use crate::{args, input};

/// Runs commands from standard input until `quit`, the end of the input or
/// an emulation error.
pub(crate) fn run(system: &mut System) -> Result<(), EeError> {
    let start = system.ee.cycles();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "quit" {
            break;
        }
        let outcome = command(system, line)?;
        let mut out = std::io::stdout().lock();
        // Output is best effort: a closed stdout must not stop emulation.
        let _ = out.write_all(&system.bus.take_console_output());
        let _ = out.write_all(&system.bus.iop_console.take());
        let _ = match outcome {
            Ok(()) => {
                let executed = system.ee.cycles() - start;
                writeln!(out, "ok {executed} pc={:#010x}", system.ee.pc())
            }
            Err(message) => writeln!(out, "error: {message}"),
        };
        let _ = out.flush();
    }
    Ok(())
}

/// Executes one command line. The outer error stops the run (emulation
/// failed); the inner one reports a bad command.
fn command(system: &mut System, line: &str) -> Result<Result<(), String>, EeError> {
    let (name, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let argument = argument.trim();
    Ok(match name {
        "run" => match args::number(argument) {
            Ok(count) => {
                system.run(count)?;
                Ok(())
            }
            Err(message) => Err(message),
        },
        "tap" => match input::buttons_named(argument) {
            Ok(buttons) => {
                let hold = input::PRESS_FIELDS * system.timing().field_cycles;
                for pressed in [buttons, 0] {
                    if let Some(port) = system.bus.sio2.pad_mut(0) {
                        port.input = input::pad_input(pressed, input::STICKS_CENTERED);
                    }
                    system.run(hold)?;
                }
                Ok(())
            }
            Err(message) => Err(message),
        },
        "regs" => {
            print_registers(system);
            Ok(())
        }
        "dma" => {
            print_dma(system);
            Ok(())
        }
        "dis" | "mem" | "io" => match address_and_count(argument) {
            Ok((address, count)) => {
                for address in (0..count).map(|n| address.wrapping_add(4 * n)) {
                    let word = if name == "io" {
                        ps2_ee::Bus::read32(&mut system.bus, address & 0x1fff_ffff)
                    } else {
                        crate::fetch(system, address)
                    };
                    if name == "dis" {
                        let text = disassemble(Instruction(word), address);
                        println!("{address:08x}: {word:08x}  {text}");
                    } else {
                        println!("{address:08x}: {word:08x}");
                    }
                }
                Ok(())
            }
            Err(message) => Err(message),
        },
        "trace" => match args::number(argument) {
            Ok(count) => {
                for _ in 0..count {
                    let pc = system.ee.pc();
                    let word = crate::fetch(system, pc);
                    println!("{pc:08x}: {word:08x}  {}", disassemble(Instruction(word), pc));
                    system.step()?;
                }
                Ok(())
            }
            Err(message) => Err(message),
        },
        "hot" => match args::number(argument) {
            Ok(count) => {
                print_hot(system, count)?;
                Ok(())
            }
            Err(message) => Err(message),
        },
        "gsdump" => gs_dump(system, argument),
        "save" if !argument.is_empty() => {
            crate::save_state::save(system, std::path::Path::new(argument)).map(|m| println!("{m}"))
        }
        "load" if !argument.is_empty() => {
            crate::save_state::load(system, std::path::Path::new(argument)).map(|m| println!("{m}"))
        }
        "shot" if !argument.is_empty() => {
            crate::save_screenshot(system, std::path::Path::new(argument))
        }
        _ => Err(format!(
            "unknown command `{line}` (run, tap, shot, gsdump, save, load, regs, dma, dis, mem, \
             io, trace, hot, quit)"
        )),
    })
}

/// Executes `count` instructions and prints the most executed addresses
/// with their share of the instructions.
fn print_hot(system: &mut System, count: u64) -> Result<(), EeError> {
    let mut hits = std::collections::HashMap::<u32, u64>::new();
    for _ in 0..count {
        *hits.entry(system.ee.pc()).or_default() += 1;
        system.step()?;
    }
    let mut hits: Vec<(u32, u64)> = hits.into_iter().collect();
    hits.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let total = count.max(1) as f64;
    for &(pc, n) in hits.iter().take(HOT_LINES) {
        let word = crate::fetch(system, pc);
        let share = 100.0 * n as f64 / total;
        println!("{share:6.2}% {pc:08x}: {word:08x}  {}", disassemble(Instruction(word), pc));
    }
    Ok(())
}

/// Addresses `hot` prints.
const HOT_LINES: usize = 40;

/// Parses `<hex address> [count]` (16 words by default).
fn address_and_count(argument: &str) -> Result<(u32, u32), String> {
    let mut words = argument.split_whitespace();
    let address = words.next().ok_or("missing address")?;
    let address = u32::from_str_radix(address.trim_start_matches("0x"), 16)
        .map_err(|_| format!("invalid address `{address}`"))?;
    let count = words.next().map_or(Ok(16), args::number)?;
    Ok((address & !3, count.min(4096) as u32))
}

/// Prints the EE program counter, the low 64 bits of each GPR and the IOP
/// program counter.
fn print_registers(system: &System) {
    println!("EE pc {:08x}  IOP pc {:08x}", system.ee.pc(), system.iop.pc());
    for (row, names) in GPR_NAMES.chunks(4).enumerate() {
        let line: Vec<String> = names
            .iter()
            .enumerate()
            .map(|(k, name)| format!("{name:>4} {:016x}", system.ee.gpr(4 * row + k) as u64))
            .collect();
        println!("{}", line.join("  "));
    }
}

/// Prints the DMA channel registers of both processors and each SPU2
/// core's `ATTR`, `STATX`, `ADMAS` and `TSA`.
fn print_dma(system: &mut System) {
    use ps2_system::{dmac, iop_dma};
    for (name, channel) in dmac::CHANNEL_NAMES.iter().zip(&system.bus.dmac.channels) {
        println!(
            "EE  {name:<8} chcr {:08x} madr {:08x} qwc {:04x} tadr {:08x}",
            channel.chcr, channel.madr, channel.qwc, channel.tadr
        );
    }
    for (name, channel) in iop_dma::CHANNEL_NAMES.iter().zip(&system.bus.iop_dma.channels) {
        println!(
            "IOP {name:<8} chcr {:08x} madr {:08x} bcr {:08x} tadr {:08x}",
            channel.chcr, channel.madr, channel.bcr, channel.tadr
        );
    }
    for core in 0..2u16 {
        let mut register = |offset: u16| system.bus.spu2.read(core * 0x400 + offset);
        println!(
            "SPU2 core {core}: attr {:04x} statx {:04x} admas {:04x} tsa {:04x}{:04x}",
            register(0x19a),
            register(0x344),
            register(0x1b0),
            register(0x1a8),
            register(0x1aa)
        );
    }
}

/// `gsdump <path> <fields>`: waits (at most a field) for the GS to be
/// between packets, then records the next `fields` fields of its input.
fn gs_dump(system: &mut System, argument: &str) -> Result<(), String> {
    let mut parts = argument.split_whitespace();
    let (Some(path), Some(fields)) = (parts.next(), parts.next()) else {
        return Err("usage: gsdump <path> <fields>".into());
    };
    let fields = args::number(fields)?;
    let field = system.timing().field_cycles;
    let mut waited = 0;
    let start = loop {
        if let Some(gs) = system.bus.gs().snapshot() {
            break gs;
        }
        if waited >= field {
            return Err("the GS stayed busy for a whole field".into());
        }
        system.run(1000).map_err(|e| e.to_string())?;
        waited += 1000;
    };
    system.bus.gs().start_recording();
    let result = system.run(fields * field);
    let inputs = system.bus.gs().stop_recording();
    result.map_err(|e| e.to_string())?;
    let mut trace = ps2_gs::Trace { start, inputs };
    let bytes = trace.to_bytes();
    std::fs::write(path, &bytes).map_err(|e| format!("{path}: {e}"))?;
    println!(
        "GS trace {path}: {} fields, {} inputs, {} bytes",
        trace.fields(),
        trace.inputs.len(),
        bytes.len()
    );
    Ok(())
}
