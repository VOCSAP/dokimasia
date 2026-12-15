//! The probe of the rerun engine that starts the project's test runner on one file.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use super::from_bun_run;
use super::runs::{AttemptOutcome, AttemptSpec, Probe, Probed, Scope};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Run, Spec};
use crate::selected_run::FILES;
use crate::{clone, lot};

/// Under any of these `bun test` prints no line for a test that passes.
const AGENT_MARKERS: [&str; 4] = ["AGENT", "REPL_ID", "CLAUDECODE", "FORCE_COLOR"];

pub struct ProcessProbe {
    /// The clone: the project folder must still be inside it when a process starts.
    pub repo: PathBuf,
    /// Where the file is rerun, and the folder its path is relative to.
    pub project: PathBuf,
    pub env: EnvPolicy,
    /// A program and a `{files}` argument; `{work}` is replaced by `work`.
    pub rerun_argv: Vec<String>,
    pub work: PathBuf,
}

impl Probe for ProcessProbe {
    fn run(&mut self, attempt: &AttemptSpec, timeout: Duration, cancel: &Cancel) -> Probed {
        let Scope::File(file) = &attempt.target.scope else {
            unreachable!("the engine starts file scopes only");
        };
        let failed = |reason: String| Probed {
            outcome: AttemptOutcome::SpawnFailed(reason),
            exit: None,
            duration: Duration::ZERO,
            red: Vec::new(),
            complete: false,
        };
        if let Err(why) = clone::confine(&self.repo, &self.project) {
            return failed(why);
        }
        // The path comes from a reporter: data, never a way out of the project.
        let is_file = lot::confined_path(&self.project, file)
            .is_ok_and(|path| path.is_some_and(|p| p.is_file()));
        if !is_file {
            return failed(format!("{file:?} is not a file of the clone"));
        }
        let work = self.work.to_string_lossy();
        let argv = self.rerun_argv.iter().map(|a| {
            // A bare path is a name filter to some runners.
            if a == FILES {
                OsString::from(format!("./{file}"))
            } else {
                OsString::from(a.replace("{work}", &work))
            }
        });
        let mut env = self.env.clone();
        env.unset(&AGENT_MARKERS);
        let spec = Spec {
            argv: argv.collect(),
            cwd: self.project.clone(),
            env,
            timeout: Some(timeout),
            output: Output::Split {
                stdout: attempt.stdout.clone(),
                stderr: attempt.stderr.clone(),
            },
        };
        let run = runner::run(&spec, cancel);
        let (outcome, exit) = match &run.outcome {
            Outcome::Exited { code: 0 } => (AttemptOutcome::Pass, Some(0)),
            Outcome::Exited { code } => (AttemptOutcome::Fail, Some(*code)),
            Outcome::TimedOut => (AttemptOutcome::Timeout, None),
            Outcome::Interrupted => (AttemptOutcome::Interrupted, None),
            Outcome::SpawnFailed { reason } => return failed(reason.clone()),
        };
        // The reporter writes on stderr: what a test prints on stdout is never a result.
        let reporter = Run {
            stderr: fs::read(&attempt.stderr).unwrap_or_default(),
            capture_truncated: run.log_truncated,
            ..run.clone()
        };
        let collection = from_bun_run(&attempt.target.step, "", &reporter, None);
        Probed {
            outcome,
            exit,
            duration: run.duration,
            red: collection.tests.iter().map(|t| t.name.clone()).collect(),
            complete: collection.is_complete(),
        }
    }
}
