//! Command-line parsing.

use std::path::PathBuf;

pub(crate) const USAGE: &str = "\
usage:
  ps2 bios  <bios.bin> [--disc <image.iso>] [--memcard <card.ps2>] [--nvram <file.nvm>]
            [--steps N] [--trace N] [--window]
  ps2 elf   <program.elf> [--bios <bios.bin>] [--disc <image.iso>] [--memcard <card.ps2>]
            [--nvram <file.nvm>] [--steps N] [--trace N] [--window]
  ps2 bench [--steps N]
  ps2 bench-gs [--steps N]

options:
  --steps N          instructions to execute (default: bios/elf 100000000, bench 200000000);
                     frames to draw for bench-gs (default: 100)
  --trace N          print the last N executed instructions when execution stops
  --memcard <path>   memory card image for slot 1; created blank if missing, saved on exit
  --nvram <path>     MechaCon NVRAM (BIOS settings: language, time zone...); created with
                     defaults if missing, saved on exit
  --disc <path>      ISO disc image to insert into the drive
  --screenshot <path> write the displayed frame as a PPM image when execution stops
  --window           show the display live; runs until the window is closed (or N steps)";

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
    /// GS rasterizer throughput; `steps` counts frames.
    BenchGs,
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
    pub(crate) window: bool,
}

pub(crate) fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let name = args.next().ok_or("missing command")?;
    let mut positional = Vec::new();
    let (mut steps, mut trace, mut bios, mut memcard, mut disc) = (None, 0, None, None, None);
    let mut screenshot = None;
    let mut window = false;
    let mut nvram = None;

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
            "--window" => window = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            _ => positional.push(PathBuf::from(arg)),
        }
    }

    let mut path = || positional.pop().ok_or(format!("`{name}` needs a file argument"));
    let (command, default_steps) = match name.as_str() {
        "bios" => (Command::Bios { path: path()? }, 100_000_000),
        "elf" => (Command::Elf { path: path()?, bios }, 100_000_000),
        "bench" => (Command::Bench, 200_000_000),
        "bench-gs" => (Command::BenchGs, 100),
        other => return Err(format!("unknown command `{other}`")),
    };
    if window && (trace > 0 || matches!(command, Command::Bench | Command::BenchGs)) {
        return Err("--window works with `bios` and `elf`, without --trace".into());
    }
    // A window runs until it is closed unless a step count is given.
    let steps = steps.unwrap_or(if window { u64::MAX } else { default_steps });
    Ok(Args { command, steps, trace, memcard, nvram, disc, screenshot, window })
}

fn number(text: &str) -> Result<u64, String> {
    text.replace('_', "").parse().map_err(|_| format!("invalid number `{text}`"))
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
                window: false,
            }
        );
        assert_eq!(parse_str("bench").unwrap().steps, 200_000_000);
        assert_eq!(parse_str("bench-gs").unwrap().command, Command::BenchGs);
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
    }

    #[test]
    fn window_runs_until_closed_unless_steps_are_given() {
        let args = parse_str("bios b.bin --window").unwrap();
        assert!(args.window);
        assert_eq!(args.steps, u64::MAX);
        assert_eq!(parse_str("bios b.bin --window --steps 10").unwrap().steps, 10);
    }
}
