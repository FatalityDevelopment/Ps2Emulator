//! Command-line parsing.

use std::{net::SocketAddr, path::PathBuf};

use crate::input::Press;

pub(crate) const USAGE: &str = "\
usage:
  ps2 bios  <bios.bin> [--disc <image.iso>] [--memcard <card.ps2>] [--nvram <file.nvm>]
            [--memcard2 <card.ps2>] [--network] [--online [--online-settings <file.json>]]
            [--hdd <image.raw>] [--fast-boot] [--load-state <file>] [--state <file>]
            [--steps N] [--trace N] [--window | --interactive] [--renderer cpu|gpu|auto]
            [--gpu <name>]
            [--debug-server <port | address:port> [--port-file <path>] [--mcp [--readonly]]]
  ps2 elf   <program.elf> [--bios <bios.bin>] [--disc <image.iso>] [--memcard <card.ps2>]
            [--nvram <file.nvm>] [--load-state <file>] [--state <file>] [--steps N]
            [--trace N] [--window] [--debug-server <port | address:port> [--mcp [--readonly]]]
  ps2 mcp   [--attach <address:port>] [--readonly]
  ps2 online [<settings.json>]   run the private online servers (DNS, DNAS, patch, MUIS, MAS,
            MLS, NAT, DME) for real consoles on the network, until stopped
  ps2 bench [--steps N]
  ps2 bench-gs [<trace>] [--steps N] [--renderer cpu|gpu|auto] [--gpu <name>]
  ps2 gpus  [--json]   the Vulkan devices the GPU renderer can use, its automatic choice
            first
  ps2 bench-vu [--steps N]
  ps2 hardware-map [<out.json>]   the device register map, for console packs
  ps2 asm   [<line>...] [--at <address>] [--iop]   assemble lines (or standard input), with
            Code Designer's syntax and labels; prints address, word and disassembly
  ps2 disasm <file> [--at <address>] [--offset <hex>] [--length <hex>] [--json]   disassemble a
            memory dump's words (EE and IOP code) as if they were at <address> (default:
            the offset); --json prints [{\"address\", \"word\", \"text\"}] for Code Designer Studio
  ps2 cds   check|compile <script.cds> [--json] [--labels <dir>]   compile a Code Designer
            Script: diagnostics, and with compile its codes; --labels names a folder of
            label sets (Studio's labels/<serial>) whose names :refs may use; <script.cds>
            `-` reads standard input, its includes relative to the working folder

options:
  --steps N          instructions to execute (default: bios/elf 100000000, bench 200000000);
                     frames to draw for bench-gs (default: 100; with a GS trace from
                     the REPL's `gsdump`, replays of it, default 3), programs to run for
                     bench-vu (default: 2000)
  --trace N          print the last N executed instructions when execution stops
  --memcard <path>   memory card image (or a folder of saves, as PCSX2's folder cards) for
                     slot 1; created blank if missing, saved on exit
  --memcard2 <path>  the same for slot 2
  --nvram <path>     MechaCon NVRAM (BIOS settings: language, time zone...); created with
                     defaults if missing, saved on exit
  --disc <path>      ISO disc image to insert into the drive
  --screenshot <path> write the displayed frame as a PPM image when execution stops
  --screenshot-every N  also write <path>-<k>.ppm every N instructions (without --window)
  --press <list>     tap controller port 1 buttons without a window: button@step,...
                     (cross@21g,start@25g; numbers take k, m and g suffixes)
  --interactive      read commands from standard input instead of running --steps:
                     run <count>, tap <button>[,<button>...], shot <path>,
                     regs, dma, dis <addr> [n], mem <addr> [n], io <addr> [n],
                     trace <count>, hot <count>, save <path>, load <path>, quit
  --load-state <path>  start from a save state: the whole machine as it was saved. It
                     needs the BIOS it was saved with, and the same disc in --disc;
                     memory cards, the hard disk and NVRAM files are not in it (NVRAM's
                     contents are, as on the console's chip)
  --state <path>     with --window, the save state file F1 saves to and F3 loads
                     (default: the --load-state file, else ps2.state)
  --window           show the display live; runs until the window is closed (or N steps)
  --renderer cpu|gpu|auto  GS renderer: Vulkan compute (falls back to the software
                     rasterizer if no Vulkan device is usable), the software rasterizer,
                     or auto: gpu for bios and elf, cpu for bench-gs (the default); an
                     integrated GPU is preferred (see --gpu)
  --gpu <name>       run the GPU renderer on the Vulkan device with <name> in its name
                     (any case; `ps2 gpus` lists them), e.g. --gpu radeon; without it,
                     PS2_GPU_DEVICE does the same, else the automatic choice; a name
                     no device has falls back to the automatic choice
  --interpreter      interpret every EE instruction (no native code)
  --gs-inline        run the GS renderer on the emulation's thread instead of its own
  --vu-inline        run VU1 microprograms and the GS front end on the emulation's thread
                     instead of their own (same results, slower)
  --attach <address:port>  for `mcp`: the debug server to drive (default 127.0.0.1:28100)
  --readonly         for `mcp` and --mcp: leave out the tools that write memory or registers
  --debug-server <port | address:port>
                     serve the ps2debug protocol (proto/ps2debug.proto) to remote
                     debuggers; a bare port listens on 127.0.0.1. Runs until stopped
                     (or N steps). Off by default: without it nothing is served
  --port-file <path> with --debug-server: once listening, write the port, process id and
                     protocols served to <path> as JSON, so a launcher can pass port 0 and
                     learn the port (the server speaks ps2debug and the Console Debug Protocol)
  --mcp              with --debug-server: also serve the MCP tools over streamable HTTP
                     at http://<address:port>/mcp, for MCP hosts that connect to a URL
  --fast-boot        with --disc: skip the BIOS logo and browser and start the game (the
                     BIOS still boots the kernels; its start of OSDSYS starts the game)
  --network          connect the network adapter (DEV9) through a user-mode NAT: DHCP
                     gives the PS2 192.0.2.100, DNS and the internet are reached through
                     host sockets, and the gateway 192.0.2.1 is the host's loopback
  --online           run the private online servers (DNAS and the Medius servers SOCOM II
                     and other games use) inside the emulator and lead the console to them
                     through the network adapter's gateway; implies --network
  --online-settings <path>  the online servers' settings (JSON, camelCase fields; anything
                     missing keeps its default). debugApiPort 10090 starts the debug
                     API on 127.0.0.1 that Code Designer's bot and lobby scripts call
  --hdd <path>       put a hard disk on the network adapter: a raw image (as PCSX2's
                     DEV9hdd.raw), read and written in place";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Bios {
        path: PathBuf,
    },
    Elf {
        path: PathBuf,
        bios: Option<PathBuf>,
    },
    Bench,
    /// GS rasterizer throughput; `steps` counts frames, or replays of a
    /// GS trace.
    BenchGs {
        trace: Option<PathBuf>,
    },
    /// VU interpreter throughput; `steps` counts program runs.
    BenchVu,
    /// The Vulkan devices, as text or JSON.
    Gpus {
        json: bool,
    },
    /// The device register map as JSON, to `out` or standard output.
    HardwareMap {
        out: Option<PathBuf>,
    },
    /// An MCP server on stdio, driving the debug server at `attach`.
    Mcp {
        attach: String,
        readonly: bool,
    },
    /// Assembles `lines` (standard input when empty) from `at`, for the IOP
    /// with `iop`.
    Asm {
        lines: Vec<String>,
        at: u32,
        iop: bool,
    },
    /// Compiles a CDS script: `check` reports its diagnostics, `compile`
    /// its codes too; as JSON with `json`. `labels` is a folder of label
    /// sets its `:refs` may name.
    Cds {
        compile: bool,
        path: PathBuf,
        json: bool,
        labels: Option<PathBuf>,
    },
    /// Disassembles the words of a file from `offset` (`length` bytes, or to
    /// its end) as if they were at `at` (default: the offset).
    Disasm {
        path: PathBuf,
        at: Option<u32>,
        offset: u64,
        length: Option<u64>,
        json: bool,
    },
    /// The online servers for real consoles, with these settings.
    Online {
        settings: Option<PathBuf>,
    },
}

/// Which GS renderer `--renderer` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RendererChoice {
    /// Not given: the GPU for `bios` and `elf` (falling back to the CPU),
    /// the CPU for benchmarks.
    Default,
    Cpu,
    Gpu,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Args {
    pub(crate) command: Command,
    pub(crate) steps: u64,
    pub(crate) trace: usize,
    pub(crate) memcard: Option<PathBuf>,
    /// `--memcard2`: the card in slot 2.
    pub(crate) memcard2: Option<PathBuf>,
    pub(crate) nvram: Option<PathBuf>,
    pub(crate) disc: Option<PathBuf>,
    pub(crate) screenshot: Option<PathBuf>,
    /// Instructions between periodic screenshots.
    pub(crate) screenshot_every: Option<u64>,
    /// Scripted button presses.
    pub(crate) presses: Vec<Press>,
    pub(crate) window: bool,
    /// Take commands from standard input.
    pub(crate) interactive: bool,
    /// Keep the EE recompiler off.
    pub(crate) interpreter: bool,
    /// Keep the GS renderer on the emulation's thread.
    pub(crate) gs_inline: bool,
    /// Keep VU1 and the GS front end on the emulation's thread.
    pub(crate) vu_inline: bool,
    /// `--renderer`.
    pub(crate) renderer: RendererChoice,
    /// `--gpu`: part of the name of the Vulkan device to draw on.
    pub(crate) gpu: Option<String>,
    /// `--debug-server`: where to serve the debug protocol.
    pub(crate) debug_server: Option<SocketAddr>,
    /// `--port-file`: where to write the debug server's port once listening.
    pub(crate) port_file: Option<PathBuf>,
    /// `--mcp`: serve the MCP tools over HTTP too; `Some(readonly)`.
    pub(crate) mcp_http: Option<bool>,
    /// `--network`: attach the network adapter.
    pub(crate) network: bool,
    /// `--online`: run the online servers behind the network's gateway.
    pub(crate) online: bool,
    /// `--online-settings`: their settings file.
    pub(crate) online_settings: Option<PathBuf>,
    /// `--fast-boot`: start the disc's game without the BIOS screens.
    pub(crate) fast_boot: bool,
    /// `--hdd`: the hard disk image on the network adapter.
    pub(crate) hdd: Option<PathBuf>,
    /// `--load-state`: the save state to start from.
    pub(crate) load_state: Option<PathBuf>,
    /// `--state`: the save state file of the window's F1/F3.
    pub(crate) state: Option<PathBuf>,
}

impl Args {
    /// Whether to try the GPU renderer: asked for, or by default when
    /// running a system (it falls back to the CPU renderer if it can't).
    pub(crate) fn wants_gpu(&self) -> bool {
        match self.renderer {
            RendererChoice::Gpu => true,
            RendererChoice::Cpu => false,
            RendererChoice::Default => {
                matches!(self.command, Command::Bios { .. } | Command::Elf { .. })
            }
        }
    }
}

pub(crate) fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let name = args.next().ok_or("missing command")?;
    let mut positional = Vec::new();
    let (mut steps, mut trace, mut bios, mut memcard, mut disc) = (None, 0, None, None, None);
    let mut screenshot = None;
    let mut window = false;
    let mut interactive = false;
    let mut interpreter = false;
    let mut gs_inline = false;
    let mut vu_inline = false;
    let mut renderer = RendererChoice::Default;
    let mut gpu = None;
    let mut nvram = None;
    let (mut screenshot_every, mut presses) = (None, Vec::new());
    let mut debug_server = None;
    let mut port_file = None;
    let (mut attach, mut readonly, mut mcp) = (None, false, false);
    let mut network = false;
    let (mut online, mut online_settings) = (false, None);
    let mut fast_boot = false;
    let mut hdd = None;
    let (mut load_state, mut state) = (None, None);
    let mut memcard2 = None;
    let (mut at, mut iop) = (None, false);
    let (mut json, mut labels) = (false, None);
    let (mut offset, mut length) = (None, None);

    while let Some(arg) = args.next() {
        let mut value = |flag: &str| args.next().ok_or(format!("{flag} needs a value"));
        match arg.as_str() {
            "--steps" => steps = Some(number(&value("--steps")?)?),
            "--trace" => trace = number(&value("--trace")?)? as usize,
            "--bios" => bios = Some(PathBuf::from(value("--bios")?)),
            "--memcard" => memcard = Some(PathBuf::from(value("--memcard")?)),
            "--memcard2" => memcard2 = Some(PathBuf::from(value("--memcard2")?)),
            "--nvram" => nvram = Some(PathBuf::from(value("--nvram")?)),
            "--disc" => disc = Some(PathBuf::from(value("--disc")?)),
            "--screenshot" => screenshot = Some(PathBuf::from(value("--screenshot")?)),
            "--screenshot-every" => {
                screenshot_every = Some(number(&value("--screenshot-every")?)?.max(1));
            }
            "--press" => {
                for press in value("--press")?.split(',') {
                    presses.push(Press::parse(press, number)?);
                }
            }
            "--window" => window = true,
            "--interactive" => interactive = true,
            "--interpreter" => interpreter = true,
            "--gs-inline" => gs_inline = true,
            "--vu-inline" => vu_inline = true,
            "--network" => network = true,
            "--online" => online = true,
            "--online-settings" => {
                online_settings = Some(PathBuf::from(value("--online-settings")?));
            }
            "--fast-boot" => fast_boot = true,
            "--hdd" => hdd = Some(PathBuf::from(value("--hdd")?)),
            "--load-state" => load_state = Some(PathBuf::from(value("--load-state")?)),
            "--state" => state = Some(PathBuf::from(value("--state")?)),
            "--at" => at = Some(hex_address(&value("--at")?)?),
            "--iop" => iop = true,
            "--json" => json = true,
            "--offset" => offset = Some(u64::from(hex_address(&value("--offset")?)?)),
            "--length" => length = Some(u64::from(hex_address(&value("--length")?)?)),
            "--labels" => labels = Some(PathBuf::from(value("--labels")?)),
            "--renderer" => {
                renderer = match value("--renderer")?.as_str() {
                    "cpu" => RendererChoice::Cpu,
                    "gpu" => RendererChoice::Gpu,
                    "auto" => RendererChoice::Default,
                    other => return Err(format!("--renderer is cpu, gpu or auto, not `{other}`")),
                }
            }
            "--gpu" => gpu = Some(value("--gpu")?).filter(|name| !name.is_empty()),
            "--attach" => attach = Some(value("--attach")?),
            "--readonly" => readonly = true,
            "--mcp" => mcp = true,
            "--debug-server" => debug_server = Some(server_address(&value("--debug-server")?)?),
            "--port-file" => port_file = Some(PathBuf::from(value("--port-file")?)),
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            _ => positional.push(PathBuf::from(arg)),
        }
    }

    let mut path = || positional.pop().ok_or(format!("`{name}` needs a file argument"));
    let (command, default_steps) = match name.as_str() {
        "bios" => (Command::Bios { path: path()? }, 100_000_000),
        "elf" => (Command::Elf { path: path()?, bios }, 100_000_000),
        "bench" => (Command::Bench, 200_000_000),
        "bench-gs" => {
            let trace = positional.pop();
            let steps = if trace.is_some() { 3 } else { 100 };
            (Command::BenchGs { trace }, steps)
        }
        "bench-vu" => (Command::BenchVu, 2000),
        "hardware-map" => (Command::HardwareMap { out: positional.pop() }, 0),
        "gpus" => (Command::Gpus { json }, 0),
        "mcp" => {
            let attach = attach.take().unwrap_or_else(|| crate::debugging::DEFAULT_ATTACH.into());
            (Command::Mcp { attach, readonly }, 0)
        }
        "asm" => {
            let lines = positional.drain(..).map(|p| p.to_string_lossy().into_owned()).collect();
            (Command::Asm { lines, at: at.take().unwrap_or(0), iop }, 0)
        }
        "cds" => {
            if positional.len() != 2 {
                return Err("usage: ps2 cds check|compile <file> [--json] [--labels <dir>]".into());
            }
            let path = positional.pop().expect("two arguments");
            let compile = match positional.pop().expect("two arguments").to_str() {
                Some("check") => false,
                Some("compile") => true,
                _ => return Err("`cds` is `cds check <file>` or `cds compile <file>`".into()),
            };
            (Command::Cds { compile, path, json, labels: labels.take() }, 0)
        }
        "disasm" => {
            let path = path()?;
            let disasm = Command::Disasm {
                path,
                at: at.take(),
                offset: offset.take().unwrap_or(0),
                length: length.take(),
                json,
            };
            (disasm, 0)
        }
        "online" => (Command::Online { settings: positional.pop() }, 0),
        other => return Err(format!("unknown command `{other}`")),
    };
    let is_disasm = matches!(command, Command::Disasm { .. });
    if json && !is_disasm && !matches!(command, Command::Cds { .. } | Command::Gpus { .. }) {
        return Err("--json works with `cds`, `disasm` and `gpus`".into());
    }
    if labels.is_some() && !matches!(command, Command::Cds { .. }) {
        return Err("--labels works with `cds`".into());
    }
    if (at.is_some() || iop) && !matches!(command, Command::Asm { .. }) {
        return Err("--at works with `asm` and `disasm`, --iop with `asm`".into());
    }
    if (offset.is_some() || length.is_some()) && !is_disasm {
        return Err("--offset and --length work with `disasm`".into());
    }
    let is_mcp = matches!(command, Command::Mcp { .. });
    if attach.is_some() && !is_mcp {
        return Err("--attach works with `mcp`".into());
    }
    if port_file.is_some() && debug_server.is_none() {
        return Err("--port-file works with --debug-server".into());
    }
    if mcp && debug_server.is_none() {
        return Err("--mcp works with --debug-server".into());
    }
    if readonly && !is_mcp && !mcp {
        return Err("--readonly works with `mcp` and --mcp".into());
    }
    if window
        && (trace > 0
            || matches!(
                command,
                Command::Bench | Command::BenchGs { .. } | Command::BenchVu | Command::Mcp { .. }
            ))
    {
        return Err("--window works with `bios` and `elf`, without --trace".into());
    }
    if renderer == RendererChoice::Gpu
        && !matches!(
            command,
            Command::Bios { .. } | Command::Elf { .. } | Command::BenchGs { trace: Some(_) }
        )
    {
        return Err("--renderer gpu works with `bios`, `elf` and `bench-gs <trace>`".into());
    }
    // With --renderer cpu, --gpu is left unused (a launcher may pass both).
    if gpu.is_some()
        && !matches!(
            command,
            Command::Bios { .. } | Command::Elf { .. } | Command::BenchGs { trace: Some(_) }
        )
    {
        return Err("--gpu works with the GPU renderer: `bios`, `elf`, `bench-gs <trace>`".into());
    }
    if window && (screenshot_every.is_some() || !presses.is_empty()) {
        return Err("--press and --screenshot-every work without --window".into());
    }
    let scripted = screenshot_every.is_some() || !presses.is_empty() || trace > 0 || window;
    if interactive && (scripted || !matches!(command, Command::Bios { .. } | Command::Elf { .. })) {
        return Err("--interactive works with `bios` and `elf`, on its own".into());
    }
    if debug_server.is_some()
        && (scripted && !window
            || interactive
            || !matches!(command, Command::Bios { .. } | Command::Elf { .. }))
    {
        return Err("--debug-server works with `bios` and `elf`, alone or with --window".into());
    }
    if network && !matches!(command, Command::Bios { .. } | Command::Elf { .. }) {
        return Err("--network works with `bios` and `elf`".into());
    }
    if online && !matches!(command, Command::Bios { .. } | Command::Elf { .. }) {
        return Err("--online works with `bios` and `elf`".into());
    }
    if online_settings.is_some() && !online {
        return Err("--online-settings works with --online".into());
    }
    if fast_boot && !matches!(command, Command::Bios { .. }) {
        return Err("--fast-boot works with `bios` (and --disc)".into());
    }
    if hdd.is_some() && !matches!(command, Command::Bios { .. } | Command::Elf { .. }) {
        return Err("--hdd works with `bios` and `elf`".into());
    }
    if load_state.is_some() && !matches!(command, Command::Bios { .. } | Command::Elf { .. }) {
        return Err("--load-state works with `bios` and `elf`".into());
    }
    if state.is_some() && !window {
        return Err("--state works with --window (F1 saves, F3 loads)".into());
    }
    if screenshot_every.is_some() && screenshot.is_none() {
        return Err("--screenshot-every needs --screenshot <path>".into());
    }
    // A window or a debug server runs until stopped unless a step count is given.
    let until_stopped = window || debug_server.is_some();
    let steps = steps.unwrap_or(if until_stopped { u64::MAX } else { default_steps });
    Ok(Args {
        command,
        steps,
        trace,
        memcard,
        memcard2,
        nvram,
        disc,
        screenshot,
        screenshot_every,
        presses,
        window,
        interactive,
        interpreter,
        gs_inline,
        vu_inline,
        renderer,
        gpu,
        debug_server,
        port_file,
        mcp_http: mcp.then_some(readonly),
        network: network || online,
        online,
        online_settings,
        fast_boot,
        hdd,
        load_state,
        state,
    })
}

/// `--debug-server`'s value: a port on the loopback interface, or a full
/// address.
fn server_address(text: &str) -> Result<SocketAddr, String> {
    if let Ok(port) = text.parse::<u16>() {
        return Ok(SocketAddr::from(([127, 0, 0, 1], port)));
    }
    text.parse().map_err(|_| format!("--debug-server takes a port or address:port, not `{text}`"))
}

/// A count; `_` separators and the suffixes `k`, `m` and `g` (thousands,
/// millions, billions) are accepted.
/// An address in hex, with or without 0x (`--at 0x00100000`).
fn hex_address(text: &str) -> Result<u32, String> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    u32::from_str_radix(digits, 16).map_err(|_| format!("`{text}` is not a hex address"))
}

pub(crate) fn number(text: &str) -> Result<u64, String> {
    let digits = text.replace('_', "").to_ascii_lowercase();
    let (digits, scale) = match digits.chars().last() {
        Some('k') => (&digits[..digits.len() - 1], 1_000),
        Some('m') => (&digits[..digits.len() - 1], 1_000_000),
        Some('g') => (&digits[..digits.len() - 1], 1_000_000_000),
        _ => (digits.as_str(), 1),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .ok_or(format!("invalid number `{text}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(line: &str) -> Result<Args, String> {
        parse(line.split_whitespace().map(String::from))
    }

    #[test]
    fn parses_commands_and_options() {
        let args = parse_str("elf game.elf --steps 1_000 --trace 5 --bios b.bin").unwrap();
        assert_eq!(
            args,
            Args {
                command: Command::Elf { path: "game.elf".into(), bios: Some("b.bin".into()) },
                steps: 1000,
                trace: 5,
                memcard: None,
                memcard2: None,
                nvram: None,
                disc: None,
                screenshot: None,
                screenshot_every: None,
                presses: Vec::new(),
                window: false,
                interactive: false,
                interpreter: false,
                gs_inline: false,
                vu_inline: false,
                renderer: RendererChoice::Default,
                gpu: None,
                debug_server: None,
                port_file: None,
                mcp_http: None,
                network: false,
                online: false,
                online_settings: None,
                fast_boot: false,
                hdd: None,
                load_state: None,
                state: None,
            }
        );
        assert_eq!(parse_str("bench").unwrap().steps, 200_000_000);
        assert_eq!(parse_str("bench-gs").unwrap().command, Command::BenchGs { trace: None });
        let replay = parse_str("bench-gs play.gstrace").unwrap();
        let trace = Some(PathBuf::from("play.gstrace"));
        assert_eq!((replay.command, replay.steps), (Command::BenchGs { trace }, 3));
        assert_eq!(parse_str("bench-gs").unwrap().steps, 100);
        let args = parse_str("bios b.bin --memcard card.ps2").unwrap();
        assert_eq!(args.memcard, Some("card.ps2".into()));
        let args = parse_str("bios b.bin --memcard2 Mcd002.ps2").unwrap();
        assert_eq!(args.memcard2, Some("Mcd002.ps2".into()));
        assert_eq!(parse_str("bios b.bin --nvram b.nvm").unwrap().nvram, Some("b.nvm".into()));
        assert_eq!(parse_str("bios b.bin --disc game.iso").unwrap().disc, Some("game.iso".into()));
        assert_eq!(
            parse_str("disasm ram.bin --at 0x100000 --offset 100000 --length 4000 --json")
                .unwrap()
                .command,
            Command::Disasm {
                path: "ram.bin".into(),
                at: Some(0x10_0000),
                offset: 0x10_0000,
                length: Some(0x4000),
                json: true,
            }
        );
        assert!(parse_str("disasm").is_err());
        assert!(parse_str("disasm ram.bin --iop").is_err());
        assert!(parse_str("bios b.bin --offset 4").is_err());
        assert!(parse_str("bios b.bin --json").is_err());
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_str("bios").is_err());
        assert!(parse_str("bench --steps x").is_err());
        assert!(parse_str("bench --fast").is_err());
        assert!(parse_str("fly").is_err());
        assert!(parse_str("bench --window").is_err());
        assert!(parse_str("bios b.bin --window --trace 5").is_err());
        assert!(parse_str("bios b.bin --window --press cross@5").is_err());
        assert!(parse_str("bios b.bin --screenshot-every 5").is_err());
        assert!(parse_str("bios b.bin --interactive --window").is_err());
        assert!(parse_str("bench --interactive").is_err());
        assert!(parse_str("bench-gs t.gstrace --renderer vulkan").is_err());
        assert!(parse_str("bench-gs --renderer gpu").is_err());
        assert!(parse_str("bench --renderer gpu").is_err());
        assert_eq!(parse_str("bios b.bin --gpu Radeon").unwrap().gpu.as_deref(), Some("Radeon"));
        // An empty name (an unset setting) is the automatic choice.
        let empty = parse(["bios", "b.bin", "--gpu", ""].map(String::from)).unwrap();
        assert_eq!(empty.gpu, None);
        assert!(!parse_str("bios b.bin --renderer cpu --gpu nvidia").unwrap().wants_gpu());
        assert!(parse_str("bench --gpu nvidia").is_err());
        assert!(parse_str("bios b.bin --renderer auto").unwrap().wants_gpu());
        assert!(!parse_str("bench-gs t.gstrace --renderer auto").unwrap().wants_gpu());
        assert_eq!(parse_str("gpus --json").unwrap().command, Command::Gpus { json: true });
        assert!(parse_str("bios b.bin --renderer gpu").unwrap().wants_gpu());
        assert!(parse_str("bench-gs t.gstrace --renderer gpu").unwrap().wants_gpu());
        assert!(parse_str("bios b.bin --interactive").unwrap().interactive);
    }

    #[test]
    fn parses_the_cds_command() {
        let args = parse_str("cds compile mod.cds --json --labels labels/SCUS-97275").unwrap();
        assert_eq!(
            args.command,
            Command::Cds {
                compile: true,
                path: "mod.cds".into(),
                json: true,
                labels: Some("labels/SCUS-97275".into()),
            }
        );
        let check = parse_str("cds check mod.cds").unwrap();
        assert!(matches!(check.command, Command::Cds { compile: false, json: false, .. }));
        assert!(parse_str("cds build mod.cds").is_err());
        assert!(parse_str("cds mod.cds").is_err());
        assert!(parse_str("bench --json").is_err());
    }

    #[test]
    fn parses_the_network_option() {
        assert!(!parse_str("bios b.bin").unwrap().network);
        assert!(parse_str("bios b.bin --network").unwrap().network);
        assert!(parse_str("bench --network").is_err());
        let online = parse_str("bios b.bin --online --online-settings s.json").unwrap();
        assert!(online.online && online.network, "--online implies --network");
        assert_eq!(online.online_settings, Some(PathBuf::from("s.json")));
        assert!(parse_str("bios b.bin --online-settings s.json").is_err());
        assert_eq!(
            parse_str("online s.json").unwrap().command,
            Command::Online { settings: Some(PathBuf::from("s.json")) }
        );
        assert_eq!(parse_str("bios b.bin --hdd d.raw").unwrap().hdd, Some("d.raw".into()));
        assert!(parse_str("bench --hdd d.raw").is_err());
        assert!(parse_str("bios b.bin --disc g.iso --fast-boot").unwrap().fast_boot);
        assert!(!parse_str("bios b.bin").unwrap().fast_boot);
        assert!(parse_str("elf g.elf --fast-boot").is_err());
    }

    #[test]
    fn parses_the_save_state_options() {
        let args = parse_str("bios b.bin --load-state s.state").unwrap();
        assert_eq!(args.load_state, Some("s.state".into()));
        assert!(parse_str("bench --load-state s.state").is_err());
        let args = parse_str("elf g.elf --window --state w.state").unwrap();
        assert_eq!(args.state, Some("w.state".into()));
        assert!(parse_str("bios b.bin --state w.state").is_err(), "F1/F3 need the window");
    }

    #[test]
    fn parses_scripted_input_and_number_suffixes() {
        let args = parse_str("bios b.bin --steps 2g --press cross@1500m,start@3k").unwrap();
        assert_eq!(args.steps, 2_000_000_000);
        assert_eq!(args.presses.len(), 2);
        assert_eq!((args.presses[0].at, args.presses[1].at), (1_500_000_000, 3_000));
        let args = parse_str("bios b.bin --screenshot s.ppm --screenshot-every 1g").unwrap();
        assert_eq!(args.screenshot_every, Some(1_000_000_000));
        assert!(parse_str("bios b.bin --steps 99999999999g").is_err());
    }

    #[test]
    fn systems_try_the_gpu_unless_told_not_to() {
        assert!(parse_str("bios b.bin").unwrap().wants_gpu());
        assert!(parse_str("elf game.elf --window").unwrap().wants_gpu());
        assert!(!parse_str("bios b.bin --renderer cpu").unwrap().wants_gpu());
        // Benchmarks measure the software rasterizer unless asked.
        assert!(!parse_str("bench-gs t.gstrace").unwrap().wants_gpu());
        assert!(!parse_str("bench").unwrap().wants_gpu());
        assert!(!parse_str("bench-vu").unwrap().wants_gpu());
        assert_eq!(
            parse_str("hardware-map map.json").unwrap().command,
            Command::HardwareMap { out: Some("map.json".into()) }
        );
        assert_eq!(parse_str("hardware-map").unwrap().command, Command::HardwareMap { out: None });
    }

    #[test]
    fn debug_servers_listen_where_asked_until_stopped() {
        let args = parse_str("bios b.bin --debug-server 28100").unwrap();
        assert_eq!(args.debug_server, Some("127.0.0.1:28100".parse().unwrap()));
        assert_eq!(args.steps, u64::MAX);
        let args = parse_str("elf g.elf --window --debug-server 0.0.0.0:9000").unwrap();
        assert_eq!(args.debug_server, Some("0.0.0.0:9000".parse().unwrap()));
        assert!(parse_str("bios b.bin --debug-server nowhere").is_err());
        assert!(parse_str("bios b.bin --debug-server 1 --interactive").is_err());
        assert!(parse_str("bios b.bin --debug-server 1 --trace 5").is_err());
        assert!(parse_str("bench --debug-server 1").is_err());
        assert_eq!(args.mcp_http, None);
        assert_eq!(args.port_file, None);
        let args = parse_str("bios b.bin --debug-server 0 --port-file p.json").unwrap();
        assert_eq!(args.debug_server, Some("127.0.0.1:0".parse().unwrap()));
        assert_eq!(args.port_file, Some(PathBuf::from("p.json")));
        assert!(parse_str("bios b.bin --port-file p.json").is_err());
    }

    #[test]
    fn debug_servers_serve_mcp_over_http_when_asked() {
        assert_eq!(parse_str("bios b.bin --debug-server 1 --mcp").unwrap().mcp_http, Some(false));
        let args = parse_str("bios b.bin --debug-server 1 --mcp --readonly").unwrap();
        assert_eq!(args.mcp_http, Some(true));
        assert!(parse_str("bios b.bin --mcp").is_err());
        assert!(parse_str("bios b.bin --debug-server 1 --readonly").is_err());
        assert!(parse_str("bios b.bin --debug-server 1 --attach 1.2.3.4:5").is_err());
    }

    #[test]
    fn mcp_attaches_to_a_debug_server() {
        let args = parse_str("mcp").unwrap();
        let attach = crate::debugging::DEFAULT_ATTACH.to_string();
        assert_eq!(args.command, Command::Mcp { attach, readonly: false });
        let args = parse_str("mcp --attach 10.0.0.2:9000 --readonly").unwrap();
        assert_eq!(args.command, Command::Mcp { attach: "10.0.0.2:9000".into(), readonly: true });
        assert!(parse_str("bios b.bin --readonly").is_err());
        assert!(parse_str("mcp --window").is_err());
    }

    #[test]
    fn window_runs_until_closed_unless_steps_are_given() {
        let args = parse_str("bios b.bin --window").unwrap();
        assert!(args.window);
        assert_eq!(args.steps, u64::MAX);
        assert_eq!(parse_str("bios b.bin --window --steps 10").unwrap().steps, 10);
    }
}
