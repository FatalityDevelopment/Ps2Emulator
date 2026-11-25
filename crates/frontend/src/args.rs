//! Command-line parsing.

use std::path::PathBuf;

use crate::input::Press;

pub(crate) const USAGE: &str = "\
usage:
  ps2 bios  <bios.bin> [--disc <image.iso>] [--memcard <card.ps2>] [--nvram <file.nvm>]
            [--steps N] [--trace N] [--window | --interactive] [--renderer cpu|gpu]
  ps2 elf   <program.elf> [--bios <bios.bin>] [--disc <image.iso>] [--memcard <card.ps2>]
            [--nvram <file.nvm>] [--steps N] [--trace N] [--window]
  ps2 bench [--steps N]
  ps2 bench-gs [<trace>] [--steps N] [--renderer cpu|gpu]
  ps2 bench-vu [--steps N]

options:
  --steps N          instructions to execute (default: bios/elf 100000000, bench 200000000);
                     frames to draw for bench-gs (default: 100; with a GS trace from
                     the REPL's `gsdump`, replays of it, default 3), programs to run for
                     bench-vu (default: 2000)
  --trace N          print the last N executed instructions when execution stops
  --memcard <path>   memory card image for slot 1; created blank if missing, saved on exit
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
                     trace <count>, hot <count>, quit
  --window           show the display live; runs until the window is closed (or N steps)
  --renderer cpu|gpu GS renderer: Vulkan compute (the default for bios and elf; falls
                     back to the software rasterizer if no Vulkan device is usable) or
                     the software rasterizer (the default for bench-gs); an integrated
                     GPU is preferred, or set PS2_GPU_DEVICE to part of a device's
                     name to pick it
  --interpreter      interpret every EE instruction (no native code)
  --gs-inline        run the GS renderer on the emulation's thread instead of its own
  --pine             serve PINE, PCSX2's IPC protocol, so tools such as Code Designer
                     can read and write memory, pause, step and set breakpoints: TCP
                     127.0.0.1:28011 on Windows, $XDG_RUNTIME_DIR/pcsx2.sock elsewhere
  --pine-slot N      serve PINE on slot N instead of 28011 (implies --pine)
  --network          connect the network adapter (DEV9) through a user-mode NAT: DHCP
                     gives the PS2 192.0.2.100, DNS and the internet are reached through
                     host sockets, and the gateway 192.0.2.1 is the host's loopback";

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
    /// `--renderer`.
    pub(crate) renderer: RendererChoice,
    /// `--pine`/`--pine-slot`: the PINE slot to serve.
    pub(crate) pine: Option<u16>,
    /// `--network`: attach the network adapter.
    pub(crate) network: bool,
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
    let mut renderer = RendererChoice::Default;
    let mut nvram = None;
    let (mut screenshot_every, mut presses) = (None, Vec::new());
    let mut pine = None;
    let mut network = false;

    while let Some(arg) = args.next() {
        let mut value = |flag: &str| args.next().ok_or(format!("{flag} needs a value"));
        match arg.as_str() {
            "--steps" => steps = Some(number(&value("--steps")?)?),
            "--trace" => trace = number(&value("--trace")?)? as usize,
            "--bios" => bios = Some(PathBuf::from(value("--bios")?)),
            "--memcard" => memcard = Some(PathBuf::from(value("--memcard")?)),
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
            "--pine" => pine = pine.or(Some(ps2_pine::DEFAULT_SLOT)),
            "--network" => network = true,
            "--pine-slot" => {
                let slot = value("--pine-slot")?;
                pine = Some(slot.parse().map_err(|_| format!("invalid PINE slot `{slot}`"))?);
            }
            "--renderer" => {
                renderer = match value("--renderer")?.as_str() {
                    "cpu" => RendererChoice::Cpu,
                    "gpu" => RendererChoice::Gpu,
                    other => return Err(format!("--renderer is cpu or gpu, not `{other}`")),
                }
            }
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
        other => return Err(format!("unknown command `{other}`")),
    };
    if window
        && (trace > 0
            || matches!(command, Command::Bench | Command::BenchGs { .. } | Command::BenchVu))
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
    if window && (screenshot_every.is_some() || !presses.is_empty()) {
        return Err("--press and --screenshot-every work without --window".into());
    }
    let scripted = screenshot_every.is_some() || !presses.is_empty() || trace > 0 || window;
    if interactive && (scripted || !matches!(command, Command::Bios { .. } | Command::Elf { .. })) {
        return Err("--interactive works with `bios` and `elf`, on its own".into());
    }
    let scripted_run = screenshot_every.is_some() || !presses.is_empty() || trace > 0;
    if pine.is_some()
        && (interactive
            || scripted_run
            || !matches!(command, Command::Bios { .. } | Command::Elf { .. }))
    {
        return Err("--pine works with `bios` and `elf`, without --interactive, --trace, \
                    --press or --screenshot-every"
            .into());
    }
    if network && !matches!(command, Command::Bios { .. } | Command::Elf { .. }) {
        return Err("--network works with `bios` and `elf`".into());
    }
    if screenshot_every.is_some() && screenshot.is_none() {
        return Err("--screenshot-every needs --screenshot <path>".into());
    }
    // A window runs until it is closed unless a step count is given.
    let steps = steps.unwrap_or(if window { u64::MAX } else { default_steps });
    Ok(Args {
        command,
        steps,
        trace,
        memcard,
        nvram,
        disc,
        screenshot,
        screenshot_every,
        presses,
        window,
        interactive,
        interpreter,
        gs_inline,
        renderer,
        pine,
        network,
    })
}

/// A count; `_` separators and the suffixes `k`, `m` and `g` (thousands,
/// millions, billions) are accepted.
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
                nvram: None,
                disc: None,
                screenshot: None,
                screenshot_every: None,
                presses: Vec::new(),
                window: false,
                interactive: false,
                interpreter: false,
                gs_inline: false,
                renderer: RendererChoice::Default,
                pine: None,
                network: false,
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
        assert_eq!(parse_str("bios b.bin --nvram b.nvm").unwrap().nvram, Some("b.nvm".into()));
        assert_eq!(parse_str("bios b.bin --disc game.iso").unwrap().disc, Some("game.iso".into()));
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
        assert!(parse_str("bios b.bin --renderer gpu").unwrap().wants_gpu());
        assert!(parse_str("bench-gs t.gstrace --renderer gpu").unwrap().wants_gpu());
        assert!(parse_str("bios b.bin --interactive").unwrap().interactive);
    }

    #[test]
    fn parses_pine_options() {
        assert_eq!(parse_str("bios b.bin").unwrap().pine, None);
        assert_eq!(parse_str("bios b.bin --pine --window").unwrap().pine, Some(28011));
        assert_eq!(parse_str("elf p.elf --pine-slot 28012").unwrap().pine, Some(28012));
        assert!(parse_str("bios b.bin --pine-slot x").is_err());
        assert!(parse_str("bios b.bin --pine --interactive").is_err());
        assert!(parse_str("bench --pine").is_err());
        assert!(parse_str("bios b.bin --network").unwrap().network);
        assert!(parse_str("bench --network").is_err());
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
    }

    #[test]
    fn window_runs_until_closed_unless_steps_are_given() {
        let args = parse_str("bios b.bin --window").unwrap();
        assert!(args.window);
        assert_eq!(args.steps, u64::MAX);
        assert_eq!(parse_str("bios b.bin --window --steps 10").unwrap().steps, 10);
    }
}
