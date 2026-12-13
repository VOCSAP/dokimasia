use std::process::ExitCode;

use clap::Parser;
use dokimasia::cli::{self, Cli};
use dokimasia::hook;

fn main() -> ExitCode {
    // Kept away from clap: its usage errors exit 2, which blocks the tool call a hook runs on.
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|first| first == "hook") {
        hook::serve(&args[2..]);
        return ExitCode::SUCCESS;
    }
    match cli::run(Cli::parse()) {
        Ok(code) => ExitCode::from(code.code()),
        Err(failure) => {
            eprintln!("dokimasia: {}", failure.reason);
            ExitCode::from(failure.code.code())
        }
    }
}
