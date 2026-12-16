//! Sequential reruns of red test files, on the lot and then on the base. The engine counts,
//! bounds and keeps what each process wrote; what a result means is for the classifier.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::GateStep;
use crate::runner::Cancel;

pub const MAX_ATTEMPTS: u32 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Runs of each target on each side, from 1 to [`MAX_ATTEMPTS`].
    pub attempts: u32,
    /// Ceiling of one process; the time left to the engine can lower it.
    pub attempt_timeout: Duration,
    /// Probe invocations allowed in all, both sides together, including those that fail before a
    /// process starts.
    pub max_attempts: u32,
}

impl Limits {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_ATTEMPTS).contains(&self.attempts) {
            return Err(format!(
                "attempts must be from 1 to {MAX_ATTEMPTS}, not {}",
                self.attempts
            ));
        }
        if self.attempt_timeout.is_zero() {
            return Err("attempt_timeout must be above zero".to_string());
        }
        if self.max_attempts == 0 {
            return Err("max_attempts must be at least 1".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Lot,
    Base,
}

impl Phase {
    fn word(self) -> &'static str {
        match self {
            Phase::Lot => "lot",
            Phase::Base => "base",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The whole file, project-relative with `/`.
    File(String),
    /// One test of a file. Not run until the name filter of the reporter is qualified.
    Test { file: String, name: String },
}

/// What is rerun. Two targets on one file under two steps stay two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub step: GateStep,
    pub scope: Scope,
}

/// One process to start. The two paths are new files in the capture folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptSpec<'a> {
    pub phase: Phase,
    pub target: &'a Target,
    /// From 1.
    pub attempt: u32,
    pub stdout: PathBuf,
    pub stderr: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRun {
    /// The engine reached the attempt cap.
    Cap,
    Deadline,
    Interrupted,
    /// The base was not prepared, or not in a state worth comparing with.
    BaseUnavailable(String),
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    Pass,
    Fail,
    Timeout,
    SpawnFailed(String),
    Interrupted,
    NotRun(NotRun),
}

/// What a probe saw of one process; `outcome` is never `NotRun`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub outcome: AttemptOutcome,
    pub exit: Option<i32>,
    pub duration: Duration,
    /// The red tests the reporter of this process named.
    pub red: Vec<String>,
    /// The reporter said everything it ran.
    pub complete: bool,
}

pub trait Probe {
    /// Runs one process of at most `timeout`, writing its streams to the paths of `attempt`.
    fn run(&mut self, attempt: &AttemptSpec, timeout: Duration, cancel: &Cancel) -> Probed;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseReady {
    /// What runs the base attempts is clean, or a reuse of the lot clone that was qualified.
    pub qualified: bool,
    pub note: String,
}

pub trait BaseSource {
    /// Puts the base where the probe will run it. Called at most once, after every lot attempt.
    fn prepare(&mut self, left: Duration, cancel: &Cancel) -> Result<BaseReady, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    pub phase: Phase,
    /// Index in the targets the engine was given.
    pub target: usize,
    pub attempt: u32,
    pub outcome: AttemptOutcome,
    pub exit: Option<i32>,
    pub duration_ms: u64,
    /// The files exist unless the attempt is `SpawnFailed`.
    pub stdout_log: Option<PathBuf>,
    pub stderr_log: Option<PathBuf>,
    pub red: Vec<String>,
    pub complete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    /// Every planned attempt, in order: lot then base, run or not.
    pub records: Vec<AttemptRecord>,
    pub interrupted: bool,
    /// `None` when the base was never asked for.
    pub base: Option<Result<BaseReady, String>>,
    /// Probe invocations, including those that failed before a process started.
    pub probe_calls: u32,
}

/// Runs each target `limits.attempts` times on the lot, prepares the base once, then runs the
/// same plan on it. One process at a time; no process, and no base preparation, once the
/// deadline is past, the cap reached or `cancel` set.
pub fn run(
    limits: &Limits,
    targets: &[Target],
    captures: &Path,
    deadline: Instant,
    probe: &mut dyn Probe,
    base: &mut dyn BaseSource,
    cancel: &Cancel,
) -> Result<Evidence, String> {
    limits.validate()?;
    let mut engine = Engine {
        limits,
        targets,
        captures,
        deadline,
        cancel,
        stop: None,
        evidence: Evidence::default(),
    };
    engine.phase(Phase::Lot, probe);
    if targets.iter().any(|t| matches!(t.scope, Scope::File(_))) {
        engine.prepare_base(base);
    }
    engine.phase(Phase::Base, probe);
    Ok(engine.evidence)
}

struct Engine<'a> {
    limits: &'a Limits,
    targets: &'a [Target],
    captures: &'a Path,
    deadline: Instant,
    cancel: &'a Cancel,
    /// Why nothing more runs, once that is so.
    stop: Option<NotRun>,
    evidence: Evidence,
}

impl Engine<'_> {
    fn check(&mut self) -> Option<NotRun> {
        if self.stop.is_none() {
            self.stop = if self.cancel.is_cancelled() {
                self.evidence.interrupted = true;
                Some(NotRun::Interrupted)
            } else if Instant::now() >= self.deadline {
                Some(NotRun::Deadline)
            } else if self.evidence.probe_calls >= self.limits.max_attempts {
                Some(NotRun::Cap)
            } else {
                None
            };
        }
        self.stop.clone()
    }

    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn prepare_base(&mut self, base: &mut dyn BaseSource) {
        if self.check().is_some() {
            return;
        }
        let prepared = base.prepare(self.left(), self.cancel);
        self.stop = match &prepared {
            Ok(ready) if ready.qualified => None,
            Ok(ready) => Some(NotRun::BaseUnavailable(format!(
                "not qualified: {}",
                ready.note
            ))),
            Err(reason) => Some(NotRun::BaseUnavailable(reason.clone())),
        };
        if self.cancel.is_cancelled() {
            self.stop = Some(NotRun::Interrupted);
            self.evidence.interrupted = true;
        }
        self.evidence.base = Some(prepared);
    }

    fn phase(&mut self, phase: Phase, probe: &mut dyn Probe) {
        for at in 0..self.targets.len() {
            for attempt in 1..=self.limits.attempts {
                self.serve(phase, at, attempt, probe);
            }
        }
    }

    fn serve(&mut self, phase: Phase, at: usize, attempt: u32, probe: &mut dyn Probe) {
        let targets = self.targets;
        let target = &targets[at];
        let not_run = |reason| AttemptRecord {
            phase,
            target: at,
            attempt,
            outcome: AttemptOutcome::NotRun(reason),
            exit: None,
            duration_ms: 0,
            stdout_log: None,
            stderr_log: None,
            red: Vec::new(),
            complete: false,
        };
        if !matches!(target.scope, Scope::File(_)) {
            self.evidence.records.push(not_run(NotRun::Unsupported));
            return;
        }
        if let Some(reason) = self.check() {
            self.evidence.records.push(not_run(reason));
            return;
        }
        let calls = self.evidence.probe_calls + 1;
        self.evidence.probe_calls = calls;
        let word = phase.word();
        let spec = AttemptSpec {
            phase,
            target,
            attempt,
            stdout: self.captures.join(format!("{word}-{calls:04}.out.log")),
            stderr: self.captures.join(format!("{word}-{calls:04}.err.log")),
        };
        let timeout = self.left().min(self.limits.attempt_timeout);
        let probed = probe.run(&spec, timeout, self.cancel);
        if probed.outcome == AttemptOutcome::Interrupted {
            self.stop = Some(NotRun::Interrupted);
            self.evidence.interrupted = true;
        }
        self.evidence.records.push(AttemptRecord {
            phase,
            target: at,
            attempt,
            outcome: probed.outcome,
            exit: probed.exit,
            duration_ms: probed.duration.as_millis() as u64,
            stdout_log: Some(spec.stdout),
            stderr_log: Some(spec.stderr),
            red: probed.red,
            complete: probed.complete,
        });
    }
}
