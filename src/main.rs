use std::process::ExitCode;

use clap::Parser;
use dokimasia::cli::{self, Cli};

fn main() -> ExitCode {
    match cli::run(Cli::parse()) {
        Ok(code) => ExitCode::from(code.code()),
        Err(failure) => {
            eprintln!("dokimasia: {}", failure.reason);
            ExitCode::from(failure.code.code())
        }
    }
}
