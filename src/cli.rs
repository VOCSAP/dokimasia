use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::contract::{ExitCode, Failure};
use crate::{doctor, lot, schema};

#[derive(Debug, Parser)]
#[command(name = "dokimasia", version, about)]
pub struct Cli {
    /// Also write the full JSON result to this file.
    #[arg(long, global = true, value_name = "FILE")]
    pub json: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Freeze or check a named set of files.
    #[command(subcommand)]
    Lot(LotCommand),
    /// Print the JSON Schema of a command result or of the config file.
    Schema { target: String },
    /// Check the toolchain and prerequisites.
    Doctor,
}

#[derive(Debug, Subcommand)]
pub enum LotCommand {
    Freeze {
        name: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    Check {
        name: String,
    },
}

pub fn run(cli: Cli) -> Result<ExitCode, Failure> {
    match cli.command {
        Command::Lot(LotCommand::Freeze { name, files }) => {
            lot::freeze(&name, &files).map(|_| ExitCode::Green)
        }
        Command::Lot(LotCommand::Check { name }) => lot::check(&name).map(|_| ExitCode::Green),
        Command::Schema { target } => schema::schema_for(&target).map(|_| ExitCode::Green),
        Command::Doctor => doctor::run().map(|_| ExitCode::Green),
    }
}
