//! `ps2`: command-line frontend for the PS2 emulator.

mod args;
mod bench;
mod bench_gs;
mod bench_vu;
mod console;
mod controller;
mod debugging;
mod hardware_map;
mod input;
mod online;
mod repl;
mod save_state;
mod window;

use std::{
    collections::VecDeque, io::Write, path::Path, process::ExitCode, sync::atomic::AtomicBool,
    time::Instant,
};

use args::{Args, Command};
use debugging::Session;
use ps2_cdvd::Disc;
use ps2_ee::{Bus, Instruction, disassemble};
use ps2_gs::renderer::Renderer;
use ps2_sio2::MemoryCard;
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

/// `ps2 asm`: assembles lines (standard input when none are given) and
/// prints each word's address, the word and its disassembly; errors go to
/// standard error with their line and column.
fn assemble(lines: &[String], at: u32, iop: bool) -> Result<(), String> {
    use std::io::Read;
    let source = if lines.is_empty() {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("reading standard input: {e}"))?;
        text
    } else {
        lines.join("\n")
    };
    let cpu = if iop { ps2_ee::asm::Cpu::R3000 } else { ps2_ee::asm::Cpu::R5900 };
    let mut failed = 0;
    for line in ps2_ee::asm::assemble_source(&source, at, cpu, &std::collections::HashMap::new()) {
        match line.word {
            Ok(word) => {
                let text = ps2_ee::disassemble(ps2_ee::Instruction(word), line.address);
                println!("{:08x}  {word:08x}  {text}", line.address);
            }
            Err(e) => {
                eprintln!("line {}, column {}: {}", line.line, e.column, e.message);
                failed += 1;
            }
        }
    }
    match failed {
        0 => Ok(()),
        n => Err(format!("{n} line{} did not assemble", if n == 1 { "" } else { "s" })),
    }
}

/// Bytes `ps2 disasm` reads at most: EE RAM twice over.
const DISASM_MAX: u64 = 64 << 20;

/// `ps2 disasm`: a memory dump's words as the debugger disassembles them,
/// one `address word text` line each, or as JSON for Code Designer Studio's
/// Disassembly of a dump.
fn disassemble_file(
    path: &Path,
    at: Option<u32>,
    offset: u64,
    length: Option<u64>,
    json: bool,
) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = std::fs::File::open(path).map_err(failed)?;
    let size = file.metadata().map_err(failed)?.len();
    let length = length.unwrap_or_else(|| size.saturating_sub(offset)).min(DISASM_MAX);
    file.seek(SeekFrom::Start(offset)).map_err(failed)?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes).map_err(failed)?;
    let at = at.unwrap_or(offset as u32);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut write = |text: String| out.write_all(text.as_bytes()).map_err(|e| e.to_string());
    if json {
        write("[".into())?;
    }
    for (i, chunk) in bytes.chunks_exact(4).enumerate() {
        let address = at.wrapping_add(4 * i as u32);
        let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let text = ps2_ee::disassemble(ps2_ee::Instruction(word), address);
        if json {
            let text = text.replace('\\', "\\\\").replace('"', "\\\"");
            let comma = if i == 0 { "" } else { "," };
            write(format!("{comma}{{\"address\":{address},\"word\":{word},\"text\":\"{text}\"}}"))?;
        } else {
            write(format!("{address:08x}  {word:08x}  {text}\n"))?;
        }
    }
    if json {
        write("]\n".into())?;
    }
    out.flush().map_err(|e| e.to_string())
}

/// `ps2 cds check|compile`: diagnostics as `file:line:column: severity`
/// lines (and the codes when compiling), or everything as JSON. Fails
/// when the script has errors.
fn cds(compile: bool, path: &Path, json: bool, labels: Option<&Path>) -> Result<(), String> {
    let labels = labels.map(ps2_cds::load_labels).unwrap_or_default();
    let compiled = if path.as_os_str() == "-" {
        // An editor's unsaved text: includes are relative to the working folder.
        use std::io::Read;
        let mut source = String::new();
        std::io::stdin()
            .read_to_string(&mut source)
            .map_err(|e| format!("reading standard input: {e}"))?;
        let options = ps2_cds::Options { base_dir: std::env::current_dir().ok(), labels };
        ps2_cds::compile(&source, &options)
    } else {
        ps2_cds::compile_file(path, labels).map_err(|e| format!("{}: {e}", path.display()))?
    };
    if json {
        let mut value = compiled.to_json();
        if !compile {
            for key in ["codes", "words", "sidecars"] {
                value.as_object_mut().expect("an object").remove(key);
            }
        }
        println!("{value}");
    } else {
        for d in &compiled.diagnostics {
            let severity = match d.severity {
                ps2_cds::Severity::Error => "error",
                ps2_cds::Severity::Warning => "warning",
            };
            let code = d.code.as_deref().map(|c| format!(" {c}")).unwrap_or_default();
            eprintln!(
                "{}:{}:{}: {severity}{code}: {}",
                path.display(),
                d.line,
                d.column,
                d.message
            );
        }
        if compile {
            print!("{}", compiled.code_text());
        }
    }
    if compiled.has_errors() {
        return Err(format!("{} has errors", path.display()));
    }
    Ok(())
}

fn run(args: &Args) -> Result<(), String> {
    if let Command::BenchGs { trace } = &args.command {
        match trace {
            Some(path) => replay_gs(path, args.steps, args.wants_gpu(), args.gpu.as_deref())?,
            None => bench_gs(args.steps),
        }
        return Ok(());
    }
    if args.command == Command::BenchVu {
        bench_vu(args.steps);
        return Ok(());
    }
    if let Command::Gpus { json } = args.command {
        return list_gpus(json);
    }
    if let Command::HardwareMap { out } = &args.command {
        let json = hardware_map::json();
        return match out {
            Some(path) => {
                std::fs::write(path, json).map_err(|e| format!("{}: {e}", path.display()))
            }
            None => {
                print!("{json}");
                Ok(())
            }
        };
    }
    if let Command::Asm { lines, at, iop } = &args.command {
        return assemble(lines, *at, *iop);
    }
    if let Command::Disasm { path, at, offset, length, json } = &args.command {
        return disassemble_file(path, *at, *offset, *length, *json);
    }
    if let Command::Cds { compile, path, json, labels } = &args.command {
        return cds(*compile, path, *json, labels.as_deref());
    }
    // Standard output belongs to the MCP protocol: print nothing else.
    if let Command::Mcp { attach, readonly } = &args.command {
        return debugging::run_mcp(attach, *readonly);
    }
    if let Command::Online { settings } = &args.command {
        return online::run_standalone(settings.as_deref());
    }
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
        Command::BenchGs { .. }
        | Command::BenchVu
        | Command::HardwareMap { .. }
        | Command::Gpus { .. }
        | Command::Mcp { .. }
        | Command::Asm { .. }
        | Command::Disasm { .. }
        | Command::Cds { .. }
        | Command::Online { .. } => {
            unreachable!("handled above")
        }
    };
    if args.interpreter {
        system.set_recompiler(false);
    }
    // VU1 and the GS front end work beside the EE unless asked not to.
    system.bus.graphics.set_threaded(!args.vu_inline);
    // The renderer works on a thread of its own unless asked not to.
    let threaded = |renderer: Box<dyn Renderer>| -> Box<dyn Renderer> {
        if args.gs_inline {
            renderer
        } else {
            Box::new(ps2_gs::threaded::ThreadedRenderer::new(renderer))
        }
    };
    let mut on_gpu = false;
    // How the GS draws, for the debug server's clients.
    let mut renderer_label = String::from("CPU");
    if args.wants_gpu() {
        // Without a usable Vulkan device the software renderer stays.
        let (mut device, mut others) = (String::new(), Vec::new());
        let mut gpu_renderer = |system: &mut System, wanted: Option<&str>| {
            system.bus.gs().set_renderer(|cpu| {
                ps2_gpu::GpuRenderer::on(cpu, wanted).map(|r| {
                    device = r.device().to_owned();
                    others = r.other_devices().to_vec();
                    threaded(Box::new(r))
                })
            })
        };
        let mut made = gpu_renderer(&mut system, args.gpu.as_deref());
        if let (Err(error), Some(_)) = (&made, &args.gpu) {
            // A device that is not there (another PC's setting): the
            // automatic choice instead.
            println!("--gpu: {error}; choosing automatically");
            made = gpu_renderer(&mut system, None);
        }
        on_gpu = made.is_ok();
        match made {
            Ok(()) => {
                println!("GS renderer: GPU ({device})");
                renderer_label = format!("GPU · {device}");
                if !others.is_empty() {
                    println!(
                        "  other Vulkan devices: {} (--gpu <part of a name> picks one)",
                        others.join(", ")
                    );
                }
            }
            Err(error) => {
                println!("GS renderer: CPU (no usable Vulkan device: {error})");
            }
        }
    } else if matches!(args.command, Command::Bios { .. } | Command::Elf { .. }) {
        println!("GS renderer: CPU (--renderer cpu)");
    }
    if !on_gpu && !args.gs_inline {
        let made = system
            .bus
            .gs()
            .set_renderer(|cpu| Ok::<_, std::convert::Infallible>(threaded(Box::new(cpu))));
        let Ok(()) = made;
    }
    for (port, card) in [&args.memcard, &args.memcard2].into_iter().enumerate() {
        if let Some(path) = card {
            system.bus.sio2.insert_memcard(port, load_memcard(path)?);
        }
    }
    if let Some(path) = &args.nvram {
        load_nvram(&mut system, path)?;
    }
    let mut online = None;
    if args.network {
        let config = ps2_net::Config::default();
        let services = if args.online {
            let (servers, services) =
                online::start_in_emulator(args.online_settings.as_deref(), config.gateway)?;
            online = Some(servers);
            services
        } else {
            ps2_net::Services::default()
        };
        let backend = ps2_net::Sockets::start_with(config, services)
            .map_err(|e| format!("cannot start the network: {e}"))?;
        system.bus.dev9.attach(Box::new(backend));
        let mac = system.bus.dev9.mac().map(|b| format!("{b:02x}")).join(":");
        println!("network: adapter {mac}, NAT gateway {} (PS2 {})", config.gateway, config.ps2);
    }
    if let Some(path) = &args.hdd {
        let ata = ps2_dev9::Ata::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("hard disk {}: {} MiB", path.display(), ata.size() >> 20);
        system.bus.dev9.insert_hdd(ata);
    }
    if let Some(path) = &args.disc {
        let disc = Disc::open_iso(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let layers = disc.layer1_start().map_or(String::new(), |n| format!(", layer 1 at {n}"));
        println!(
            "disc {}: {:?}, {} sectors{layers}, boots {}",
            path.display(),
            disc.kind(),
            disc.sector_count(),
            disc.boot_path().unwrap_or("(no SYSTEM.CNF)")
        );
        system.bus.cdvd.insert_disc(disc);
        if args.fast_boot {
            if system.enable_fast_boot() {
                println!("fast boot: the game starts where the BIOS would start OSDSYS");
            } else {
                println!("fast boot: not a PS2 disc; the BIOS boots as usual");
            }
        }
    }
    // Last: the state needs the disc it was saved with in the drive.
    if let Some(path) = &args.load_state {
        println!("{}", save_state::load(&mut system, path)?);
    }
    let session = match args.debug_server {
        Some(addr) => Some(debugging::start(addr, args.mcp_http, args.port_file.as_deref())?),
        None => None,
    };
    if let Some(session) = &session {
        debugging::set_renderer(session, renderer_label);
    }
    if let (Some(session), Some(servers)) = (&session, &online) {
        debugging::set_online(session, std::sync::Arc::clone(servers));
    }
    // With a debug server, clients may swap memory cards: each card is saved
    // to its own file on exit, not the slot-1 card to --memcard's.
    let memcards = session.as_ref().map(debugging::memcard_paths);
    if let Some(paths) = &memcards {
        for (port, card) in [&args.memcard, &args.memcard2].into_iter().enumerate() {
            if let Some(path) = card {
                debugging::set_memcard_path(paths, port, path);
            }
        }
    }
    if args.window {
        let name = match &args.command {
            Command::Bios { path } | Command::Elf { path, .. } => path.file_name(),
            Command::Bench
            | Command::BenchGs { .. }
            | Command::BenchVu
            | Command::HardwareMap { .. }
            | Command::Gpus { .. }
            | Command::Mcp { .. }
            | Command::Asm { .. }
            | Command::Disasm { .. }
            | Command::Cds { .. }
            | Command::Online { .. } => None,
        };
        let name = name.map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let state = save_state::window_path(args.state.as_deref(), args.load_state.as_deref());
        let outcome = window::run(system, args.steps, &name, session, state)?;
        system = outcome.system;
        report(&mut system, outcome.executed, outcome.seconds, &VecDeque::new());
        if let Err(error) = outcome.result {
            println!("stopped: {error}");
        }
    } else if let Some(mut session) = session {
        let started = Instant::now();
        let (executed, result) = run_debugged(&mut system, args.steps, &mut session);
        report(&mut system, executed, started.elapsed().as_secs_f64(), &VecDeque::new());
        if let Err(error) = result {
            println!("stopped: {error}");
        }
    } else {
        execute(&mut system, args);
    }
    match &memcards {
        Some(paths) => debugging::save_memcards(&mut system, paths)?,
        None => {
            for (port, card) in [&args.memcard, &args.memcard2].into_iter().enumerate() {
                if let Some(path) = card {
                    save_memcard(&mut system, port, path)?;
                }
            }
        }
    }
    if let Some(path) = &args.nvram {
        save_if_changed(path, system.bus.cdvd.nvram.data(), "NVRAM")?;
    }
    if let Some(path) = &args.screenshot {
        save_screenshot(&mut system, path)?;
    }
    Ok(())
}

/// Draws `frames` benchmark frames and prints the rasterizer throughput.
fn bench_gs(frames: u64) {
    let mut gs = bench_gs::gs();
    let started = Instant::now();
    for n in 0..frames {
        bench_gs::draw_frame(&mut gs, n);
    }
    let seconds = started.elapsed().as_secs_f64().max(f64::EPSILON);
    let pixels = frames * bench_gs::PIXELS_PER_FRAME;
    println!(
        "drew {frames} frames in {seconds:.3}s ({:.1} frames/s, {:.1} ns/pixel)",
        frames as f64 / seconds,
        seconds * 1e9 / pixels as f64
    );
}

/// Prints the Vulkan devices, the GPU renderer's automatic choice first:
/// a line each, or as JSON (`[{"name", "kind", "usable", "automatic"}]`)
/// for Code Designer Studio's GPU setting.
fn list_gpus(json: bool) -> Result<(), String> {
    let devices = ps2_gpu::devices().map_err(|e| e.to_string())?;
    let automatic = devices.iter().position(|d| d.usable);
    if json {
        let list: Vec<_> = devices
            .iter()
            .enumerate()
            .map(|(n, d)| {
                serde_json::json!({
                    "name": d.name,
                    "kind": d.kind.as_str(),
                    "usable": d.usable,
                    "automatic": Some(n) == automatic,
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(list));
        return Ok(());
    }
    if devices.is_empty() {
        println!("no Vulkan devices");
    }
    for (n, d) in devices.iter().enumerate() {
        let note = match (d.usable, Some(n) == automatic) {
            (false, _) => " (unusable: needs compute, int64, robust buffer access)",
            (true, true) => " (the automatic choice)",
            (true, false) => "",
        };
        println!("{} ({}){note}", d.name, d.kind.as_str());
    }
    Ok(())
}

/// Replays the GS trace at `path` `runs` times and prints the time per
/// field and a hash of local memory at the end, which a change to the
/// rasterizer must leave as it was.
fn replay_gs(path: &Path, runs: u64, gpu: bool, device: Option<&str>) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut trace =
        ps2_gs::Trace::from_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let fields = trace.fields().max(1);
    println!("{}: {fields} fields, {} inputs", path.display(), trace.inputs.len());
    for run in 1..=runs {
        let started = Instant::now();
        let mut gs = if gpu {
            trace
                .replay_with(|cpu| {
                    ps2_gpu::GpuRenderer::on(cpu, device).map(|r| Box::new(r) as Box<dyn Renderer>)
                })
                .map_err(|e| format!("GPU renderer: {e}"))?
        } else {
            trace.replay()
        };
        let seconds = started.elapsed().as_secs_f64();
        // FNV-1a over local memory.
        let hash = gs.memory().words().iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, &word| {
            (hash ^ u64::from(word)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        println!(
            "replay {run}: {seconds:.3}s ({:.2} ms/field), memory {hash:016x}, {} primitives",
            seconds * 1e3 / fields as f64,
            gs.draw.drawn
        );
    }
    Ok(())
}

/// Runs the VU benchmark program `runs` times and prints the interpreter
/// throughput.
fn bench_vu(runs: u64) {
    let (mut vu, mut memory) = bench_vu::setup();
    let started = Instant::now();
    let pairs: u64 = (0..runs).map(|_| bench_vu::run(&mut vu, &mut memory)).sum();
    let seconds = started.elapsed().as_secs_f64().max(f64::EPSILON);
    println!(
        "ran {runs} programs ({pairs} instruction pairs) in {seconds:.3}s ({:.1} M pairs/s, {:.2} ns/pair)",
        pairs as f64 / seconds / 1e6,
        seconds * 1e9 / pairs as f64
    );
}

/// Writes the displayed frame as a binary PPM (P6) image.
fn save_screenshot(system: &mut System, path: &Path) -> Result<(), String> {
    let Some(frame) = system.bus.gs().frame() else {
        println!("no screenshot: the display is off or uses an unsupported format");
        return Ok(());
    };
    let mut ppm = format!("P6\n{} {}\n255\n", frame.width, frame.height).into_bytes();
    ppm.extend(frame.rgba.chunks_exact(4).flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]));
    std::fs::write(path, ppm).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("screenshot {}x{} saved to {}", frame.width, frame.height, path.display());
    Ok(())
}

/// Loads a memory card image, or builds the card a folder holds (as PCSX2's
/// folder cards), or starts a blank card if the file is absent.
fn load_memcard(path: &Path) -> Result<MemoryCard, String> {
    if path.is_dir() {
        let loaded =
            ps2_sio2::folder::load(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for save in &loaded.skipped {
            println!("memory card folder {}: {save} does not fit on the card", path.display());
        }
        return Ok(loaded.card);
    }
    match std::fs::read(path) {
        Ok(image) => MemoryCard::from_image(image).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("memory card {} not found, using a blank card", path.display());
            Ok(MemoryCard::blank())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes the card in `port` back if its contents changed (a folder card's
/// saves into its folder).
fn save_memcard(system: &mut System, port: usize, path: &Path) -> Result<(), String> {
    let Some(card) = system.bus.sio2.memcard_mut(port) else { return Ok(()) };
    if card.folder_saves().is_some() {
        if ps2_sio2::folder::save(path, card).map_err(|e| format!("{}: {e}", path.display()))? {
            println!("memory card saved to {}", path.display());
        }
        return Ok(());
    }
    save_if_changed(path, card.image(), "memory card")
}

/// Loads the MechaCon NVRAM, or keeps the defaults if the file is absent.
fn load_nvram(system: &mut System, path: &Path) -> Result<(), String> {
    match std::fs::read(path) {
        Ok(image) => {
            let nvram = system.bus.cdvd.nvram.data_mut();
            if image.len() != nvram.len() {
                return Err(format!(
                    "{}: NVRAM images are {} bytes, this is {}",
                    path.display(),
                    nvram.len(),
                    image.len()
                ));
            }
            nvram.copy_from_slice(&image);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("NVRAM {} not found, using defaults", path.display());
            Ok(())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes `data` to `path` unless the file already holds it.
fn save_if_changed(path: &Path, data: &[u8], what: &str) -> Result<(), String> {
    let unchanged = std::fs::read(path).is_ok_and(|on_disk| on_disk == data);
    if !unchanged {
        std::fs::write(path, data).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("{what} saved to {}", path.display());
    }
    Ok(())
}

fn load_bios(path: &Path) -> Result<Bios, String> {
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

    let result = if args.interactive {
        repl::run(system)
    } else if args.trace == 0 && args.presses.is_empty() && args.screenshot_every.is_none() {
        system.run(args.steps)
    } else if args.trace == 0 {
        run_scripted(system, args)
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
    if args.command == Command::Bench {
        // The benchmark loop never idles: every cycle is an instruction.
        let mips = executed as f64 / elapsed.as_secs_f64().max(f64::EPSILON) / 1e6;
        println!("{mips:.1} MIPS");
    }
    if let Err(error) = result {
        println!("stopped: {error}");
    }
}

/// Runs field by field under a debug session for up to `steps` EE cycles,
/// printing console text as it comes (and sending it to subscribers).
/// Returns the cycles run: counted by field, as a save state loaded by a
/// client moves the EE's clock.
fn run_debugged(
    system: &mut System,
    steps: u64,
    session: &mut Session,
) -> (u64, Result<(), ps2_ee::EeError>) {
    let field = system.timing().field_cycles;
    let never = AtomicBool::new(false);
    let mut executed = 0;
    while executed < steps {
        let chunk = field.min(steps - executed);
        if let Err(error) = session.run_field(system, chunk, &never) {
            return (executed, Err(error));
        }
        executed += chunk;
        let (ee, iop) = (system.bus.take_console_output(), system.bus.iop_console.take());
        if !ee.is_empty() || !iop.is_empty() {
            let mut out = std::io::stdout().lock();
            // Console output is best effort: a closed stdout must not stop emulation.
            let _ =
                out.write_all(&ee).and_then(|()| out.write_all(&iop)).and_then(|()| out.flush());
            session.console(&ee, &iop);
        }
    }
    (executed, Ok(()))
}

/// Runs field by field, applying the `--press` script to controller port 1
/// and writing the `--screenshot-every` frames.
fn run_scripted(system: &mut System, args: &Args) -> Result<(), ps2_ee::EeError> {
    let field = system.timing().field_cycles;
    let every = args.screenshot_every.unwrap_or(u64::MAX);
    let (mut executed, mut shots) = (0, 0);
    while executed < args.steps {
        let pressed = input::scripted_buttons(&args.presses, executed, field);
        if let Some(port) = system.bus.sio2.pad_mut(0) {
            port.input = input::pad_input(pressed, input::STICKS_CENTERED);
        }
        let chunk = field.min(args.steps - executed);
        system.run(chunk)?;
        executed += chunk;
        if executed / every > shots {
            shots = executed / every;
            if let Some(path) = &args.screenshot {
                let name = format!("{}-{shots}.ppm", path.with_extension("").display());
                if let Err(message) = save_screenshot(system, Path::new(&name)) {
                    println!("{message}");
                }
            }
        }
    }
    Ok(())
}

/// Reads an instruction word for tracing without side effects on MMIO.
fn fetch(system: &mut System, pc: u32) -> u32 {
    let phys = pc & 0x1fff_ffff;
    let iop_ram = (0x1c00_0000..0x1c20_0000).contains(&phys);
    if (phys as usize) < ps2_system::bus::RAM_SIZE || iop_ram || phys >= 0x1fc0_0000 {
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
    let iop_console = system.bus.iop_console.take();
    if !iop_console.is_empty() {
        println!("--- IOP console ---\n{}", String::from_utf8_lossy(&iop_console));
        let dropped = system.bus.iop_console.dropped();
        if dropped > 0 {
            println!("({dropped} bytes dropped: buffer full)");
        }
        println!("-------------------");
    }
    for &(pc, word) in trace {
        println!("{pc:08x}: {word:08x}  {}", disassemble(Instruction(word), pc));
    }

    print_unhandled("EE", system.bus.unhandled());
    print_unhandled("IOP", system.bus.iop_unhandled());

    let dmac = &system.bus.dmac;
    let started: Vec<_> = (0..dmac.starts.len())
        .filter(|&n| dmac.starts[n] > 0)
        .map(|n| {
            use ps2_system::dmac::{CHANNEL_EMULATED, CHANNEL_NAMES};
            dma_count(CHANNEL_NAMES[n], dmac.starts[n], CHANNEL_EMULATED[n])
        })
        .collect();
    if !started.is_empty() {
        println!("EE DMA started: {}", started.join(", "));
    }
    let iop_dma = &system.bus.iop_dma;
    let iop_started: Vec<_> = (0..iop_dma.starts.len())
        .filter(|&n| iop_dma.starts[n] > 0)
        .map(|n| {
            use ps2_system::iop_dma::{CHANNEL_EMULATED, CHANNEL_NAMES};
            dma_count(CHANNEL_NAMES[n], iop_dma.starts[n], CHANNEL_EMULATED[n])
        })
        .collect();
    if !iop_started.is_empty() {
        println!("IOP DMA started: {}", iop_started.join(", "));
    }
    if started.iter().chain(&iop_started).any(|s| s.ends_with('*')) {
        println!("(* transfers on this channel are not emulated)");
    }

    let mhz = executed as f64 / seconds.max(f64::EPSILON) / 1e6;
    println!(
        "ran {executed} EE cycles in {seconds:.3}s ({mhz:.1} MHz, {:.0}% of console speed), \
         EE pc = {:#010x}, IOP pc = {:#010x}",
        100.0 * mhz * 1e6 / ps2_cdvd::EE_CLOCK_HZ as f64,
        system.ee.pc(),
        system.iop.pc()
    );
    let recompiler = system.recompiler();
    if recompiler.is_enabled() && executed > 0 {
        println!(
            "native code: {:.0}% of EE cycles, {} blocks",
            100.0 * recompiler.executed() as f64 / executed as f64,
            recompiler.blocks()
        );
    }
}

/// `NAME xCOUNT`, marked with `*` when the channel is not emulated.
fn dma_count(name: &str, count: u64, emulated: bool) -> String {
    format!("{name} x{count}{}", if emulated { "" } else { "*" })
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
