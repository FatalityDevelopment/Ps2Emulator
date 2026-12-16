//! `ps2-online`: see the library's documentation and `--help`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args = match ps2_online_server::Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("ps2-online: {error}\n\n{}", ps2_online_server::USAGE);
            return ExitCode::from(2);
        }
    };
    if args.help {
        print!("{}", ps2_online_server::USAGE);
        return ExitCode::SUCCESS;
    }
    match ps2_online_server::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ps2-online: {error}");
            ExitCode::FAILURE
        }
    }
}
