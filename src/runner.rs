use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::contract::Failure;

/// A project command: argv without any shell, `cwd` set at process creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env_set: Vec<(OsString, OsString)>,
    pub env_remove: Vec<OsString>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Exited { code: i32 },
    TimedOut,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub outcome: Outcome,
    pub duration: Duration,
    pub log: Option<PathBuf>,
}

/// Resolves a bare program name over PATH x PATHEXT, as Windows `Command` does not.
pub fn resolve_program(_name: &str) -> Result<PathBuf, Failure> {
    Err(Failure::not_implemented("program resolution"))
}

/// Runs `spec` inside a kill-on-close Job Object; every descendant dies with the job.
pub fn run(_spec: &Spec, _log_dir: &Path) -> Result<Run, Failure> {
    Err(Failure::not_implemented("runner"))
}
