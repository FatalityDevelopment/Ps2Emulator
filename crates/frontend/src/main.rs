//! `ps2`: command-line frontend for the PS2 emulator.

mod args;
mod bench;

use std::{collections::VecDeque, process::ExitCode, time::Instant};

use args::{Args, Command};
use ps2_ee::{Bus, Instruction, disassemble};
use ps2_system::{BIOS_SIZE, Bios, System, unhandled::UnhandledLog};

fn main() -> ExitCode {
    let args = match args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("error: {message}\n\n{}", args::USAGE);
            return ExitCode::FAILURE;
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<(), String> {
    let mut system = match &args.command {
        Command::Bios { path } => System::new(load_bios(path)?),
        Command::Elf { path, bios } => {
            let bios = match bios {
                Some(path) => load_bios(path)?,
                None => Bios::new(vec![0; BIOS_SIZE]).expect("blank image has the right size"),
            };
            let mut system = System::new(bios);
            let file = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let entry = system.load_elf(&file).map_err(|e| e.to_string())?;
            println!("loaded {} (entry {entry:#010x})", path.display());
            system
        }
        Command::Bench => bench::system(),
    };
    execute(&mut system, args);
    Ok(())
}

fn load_bios(path: &std::path::Path) -> Result<Bios, String> {
    let image = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bios = Bios::new(image).map_err(|e| e.to_string())?;
    println!("BIOS {}", bios.version().unwrap_or("(unknown version)"));
    Ok(bios)
}

/// Runs the system and prints a report. Tracing uses a separate loop so the
/// untraced path stays as fast as possible.
fn execute(system: &mut System, args: &Args) {
    let mut trace = VecDeque::with_capacity(args.trace);
    let start_cycles = system.ee.cycles();
    let started = Instant::now();

    let result = if args.trace == 0 {
        system.run(args.steps)
    } else {
        (0..args.steps).try_for_each(|_| {
            if trace.len() == args.trace {
                trace.pop_front();
            }
            let pc = system.ee.pc();
            trace.push_back((pc, fetch(system, pc)));
            system.step()
        })
    };

    let elapsed = started.elapsed();
    let executed = system.ee.cycles() - start_cycles;
    report(system, executed, elapsed.as_secs_f64(), &trace);
    if let Err(error) = result {
        println!("stopped: {error}");
    }
}

/// Reads an instruction word for tracing without side effects on MMIO.
fn fetch(system: &mut System, pc: u32) -> u32 {
    let phys = pc & 0x1fff_ffff;
    if (phys as usize) < ps2_system::bus::RAM_SIZE || phys >= 0x1fc0_0000 {
        system.bus.read32(phys)
    } else {
        0
    }
}

fn report(system: &mut System, executed: u64, seconds: f64, trace: &VecDeque<(u32, u32)>) {
    let console = system.bus.take_console_output();
    if !console.is_empty() {
        println!("--- console ---\n{}\n---------------", String::from_utf8_lossy(&console));
    }
    for &(pc, word) in trace {
        println!("{pc:08x}: {word:08x}  {}", disassemble(Instruction(word), pc));
    }

    print_unhandled("EE", system.bus.unhandled());
    print_unhandled("IOP", system.bus.iop_unhandled());

    let dmac = &system.bus.dmac;
    let started: Vec<_> = (0..dmac.starts.len())
        .filter(|&n| dmac.starts[n] > 0)
        .map(|n| format!("{} x{}", ps2_system::dmac::CHANNEL_NAMES[n], dmac.starts[n]))
        .collect();
    if !started.is_empty() {
        println!("EE DMA started: {}", started.join(", "));
    }
    let iop_dma = &system.bus.iop_dma;
    let iop_started: Vec<_> = (0..iop_dma.starts.len())
        .filter(|&n| iop_dma.starts[n] > 0)
        .map(|n| format!("{} x{}", ps2_system::iop_dma::CHANNEL_NAMES[n], iop_dma.starts[n]))
        .collect();
    if !iop_started.is_empty() {
        println!("IOP DMA started: {}", iop_started.join(", "));
    }
    if !started.is_empty() || !iop_started.is_empty() {
        println!("(only SIF0/SIF1 transfers are emulated so far)");
    }

    let mips = executed as f64 / seconds.max(f64::EPSILON) / 1e6;
    println!(
        "executed {executed} EE instructions in {seconds:.3}s ({mips:.1} MIPS), \
         EE pc = {:#010x}, IOP pc = {:#010x}",
        system.ee.pc(),
        system.iop.pc()
    );
}

fn print_unhandled(side: &str, log: &UnhandledLog) {
    if log.is_empty() {
        return;
    }
    println!(
        "{side} unhandled accesses ({} addresses, {} more dropped, top 10):",
        log.entries().len(),
        log.overflow()
    );
    for (addr, access) in log.top(10) {
        println!(
            "  {addr:#010x}: {} reads, {} writes (last {:#x})",
            access.reads, access.writes, access.last_write
        );
    }
}
