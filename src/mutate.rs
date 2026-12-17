//! `dokimasia mutate`: an unmutated baseline, then each mutant alone on an attested mirror.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use regex::Regex;
use schemars::JsonSchema;
use serde::Serialize;

use crate::admission::{self, Publisher};
use crate::battery::{self, Execution, Judged, MutantError, Spec as MutantSpec, Status};
use crate::clone::{self, LotRequest};
use crate::config::{Config, Mutate};
use crate::contract::{
    self, Cleanup, CleanupStatus, Envelope, ExitCode, Failure, Project, TOOL_VERSION,
};
use crate::git_source::Source;
use crate::mirror::{self, Mirror, Overlay};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};
use crate::state::{self, RunFiles, RunState};
use crate::temp::{self, WorkDir};
use crate::{cli, doctor, gate, links, lock, lot, resources, user_config};

pub const KIND: &str = "mutate";

const DEFAULT_TIMEOUT_S: u32 = 300;
/// Per stream. A run that prints more is an error: its summary, at the end, would be lost.
const TEST_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const MIB: u64 = 1 << 20;
#[cfg(any(windows, test))]
const GIB: u64 = 1 << 30;

#[cfg(any(windows, test))]
fn memory_cap_bytes(baseline_peak: u64, physical_memory: u64, configured_mib: Option<u64>) -> u64 {
    if let Some(mib) = configured_mib {
        return baseline_peak.max(mib.saturating_mul(MIB));
    }
    let headroom = baseline_peak
        .saturating_mul(4)
        .max(baseline_peak.saturating_add(2 * GIB));
    headroom
        .min(physical_memory / 2)
        .max(GIB)
        .max(baseline_peak)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub base: Option<String>,
    pub lot: LotRequest,
    /// Battery files, relative to the cwd.
    pub batteries: Vec<PathBuf>,
    pub inline: Vec<String>,
    pub separator: String,
    pub tests: Vec<String>,
    pub wait: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct MirrorInfo {
    pub path: String,
    pub stamp: String,
    pub reused: bool,
    pub install_s: f64,
    /// Time spent putting the tracked files back and moving leftovers aside.
    pub clean_s: f64,
    /// Time spent reading content manifests.
    pub attest_s: f64,
    /// The mirror was proven back to base plus lot after the last run in it.
    pub state_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Baseline {
    pub exit: i32,
    pub pass: u32,
    pub fail: u32,
    pub files: u32,
    pub duration_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutant_memory_cap_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Mutant {
    pub id: String,
    pub file: String,
    pub occurrences: usize,
    pub applied: bool,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<MutantError>,
    pub exit: Option<i32>,
    pub pass: u32,
    pub fail: u32,
    pub decisive_line: String,
    pub duration_s: f64,
    pub restored_md5_ok: bool,
    pub reusable_state_ok: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Totals {
    pub killed: u32,
    pub killed_weak: u32,
    pub survived: u32,
    pub error: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct MutateResult {
    pub base: String,
    /// Absent when the run stopped before the mirror was ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<MirrorInfo>,
    pub tests: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
    pub mutants: Vec<Mutant>,
    pub totals: Totals,
}

/// The project a battery runs for.
pub struct Target<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
    pub project: &'a Project,
}

fn usage(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Usage, reason)
}

fn environment(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Environment, reason)
}

fn interrupted() -> Failure {
    Failure::new(ExitCode::Interrupted, "interrupted")
}

/// Every `--test` is a test file: a command or a name filter could run nothing and pass.
fn check_tests(settings: &Mutate, tests: &[String]) -> Result<(), Failure> {
    if tests.is_empty() {
        return Err(usage("mutate: give at least one --test"));
    }
    if let Some(test) = tests.iter().find(|t| t.chars().any(char::is_control)) {
        return Err(usage(format!("--test {test:?}: a control character")));
    }
    let pattern = Regex::new(&settings.test_arg_pattern)
        .map_err(|e| usage(format!("mutate.test_arg_pattern: {e}")))?;
    match tests.iter().find(|test| !pattern.is_match(test)) {
        Some(test) => Err(usage(format!(
            "--test {test:?} does not match mutate.test_arg_pattern {:?}",
            settings.test_arg_pattern
        ))),
        None => Ok(()),
    }
}

fn load_battery(
    cwd: &Path,
    request: &Request,
    reuse_dirs: &[String],
) -> Result<Vec<MutantSpec>, Failure> {
    let mut specs = Vec::new();
    for path in &request.batteries {
        let bytes = fs::read(cwd.join(path))
            .map_err(|e| usage(format!("--mutants {}: {e}", path.display())))?;
        specs.extend(
            battery::parse_file(&bytes)
                .map_err(|f| usage(format!("--mutants {}: {}", path.display(), f.reason)))?,
        );
    }
    for (n, text) in request.inline.iter().enumerate() {
        specs.push(battery::parse_inline(
            text,
            &request.separator,
            format!("m{:02}", n + 1),
        )?);
    }
    battery::validate(&specs, reuse_dirs)?;
    Ok(specs)
}

/// What the battery runs, checked before the lock is taken.
struct Plan<'a> {
    settings: &'a Mutate,
    #[cfg_attr(not(windows), allow(dead_code))]
    memory_cap_mib: Option<u64>,
    weak: Vec<Regex>,
    specs: Vec<MutantSpec>,
    tests: Vec<String>,
}

pub fn run(
    target: Target,
    cwd: &Path,
    request: Request,
    json: Option<&Path>,
    started: (SystemTime, Instant),
    cancel: &Cancel,
) -> Result<ExitCode, Failure> {
    let settings = target
        .config
        .mutate
        .as_ref()
        .ok_or_else(|| usage("mutate: no [mutate] section in dokimasia.toml"))?;
    mirror::validate(target.config.mirror.as_ref())?;
    check_tests(settings, &request.tests)?;
    let reuse_dirs: Vec<String> = target
        .config
        .mirror
        .iter()
        .flat_map(|m| m.reuse_dirs.iter().cloned())
        .collect();
    let home = state::home()?;
    state::refuse_home_in_source(&home, &[cwd, target.root])?;
    let user = user_config::load(&home)?;
    let memory_cap_mib = user
        .as_ref()
        .and_then(|loaded| loaded.config.mutate.as_ref())
        .and_then(|mutate| mutate.memory_cap_mib);
    let plan = Plan {
        settings,
        memory_cap_mib,
        weak: settings
            .weak_kill_patterns
            .iter()
            .map(|p| Regex::new(p))
            .collect::<Result<_, _>>()
            .map_err(|e| usage(format!("mutate.weak_kill_patterns: {e}")))?,
        specs: load_battery(cwd, &request, &reuse_dirs)?,
        tests: request.tests.clone(),
    };
    let provider = user
        .as_ref()
        .and_then(|loaded| loaded.config.scratch.as_ref())
        .and_then(|scratch| scratch.provider(Some(target.root)));
    let source = Source::open(target.root)?;
    let source_top = temp::resolved(source.root());
    let prefix = lot::project_prefix(&source, target.root)?;
    let base = source.rev_parse(request.base.as_deref().unwrap_or("HEAD"))?;
    let (_, manifest) = clone::resolve_lot(
        target.root,
        &target.project.id,
        &source,
        &home,
        cwd,
        &request.lot,
    )?;
    let files_in_lot = manifest.as_ref().map_or(0, |m| m.files.len());
    let lot_label = match &request.lot {
        LotRequest::None => "no lot".to_string(),
        LotRequest::Manifest(name) => format!("{name} ({files_in_lot} files)"),
        LotRequest::Files(_) => format!("--files ({files_in_lot} files)"),
    };
    let overlay = Overlay::freeze(target.root, manifest.as_ref())?;

    let run_id = state::new_run_id(KIND, started.0);
    // Before the lock, which creates and removes files in that folder.
    mirror::check_folder(&home)?;
    let lock = lock::acquire(
        &mirror::dir(&home),
        &target.project.id,
        "mirror",
        request.wait,
        cancel,
    )?;
    let files = RunFiles::new(&state::runs_dir(&home), &run_id);
    let mut run_state =
        RunState::for_current_process(&run_id, KIND, target.project.clone(), started.0);
    state::write_state(&files, &run_state)
        .map_err(|e| environment(format!("cannot write run state: {e}")))?;
    lock.announce(&run_id)?;
    let marker = format!(
        "dokimasia mutate: run {run_id} started, verdict {}",
        files.verdict().display()
    );
    println!("{marker}");

    let mut result = MutateResult {
        base: base.clone(),
        mirror: None,
        tests: plan.tests.clone(),
        baseline: None,
        mutants: Vec::new(),
        totals: Totals::default(),
    };
    let mut warnings = Vec::new();
    let env = doctor::env_policy(&target.config.env);
    let work = WorkDir::create(
        provider.as_ref(),
        &state::work_root(&home),
        PROVIDER_TIMEOUT,
        Some(&source_top),
        &files,
        &mut run_state,
        cancel,
    );
    let (failure, cleanup) = match work {
        Err(failure) => (
            Some(failure),
            state::read_state(&files)
                .ok()
                .and_then(|s| s.cleanup)
                .unwrap_or_else(Cleanup::none),
        ),
        Ok(work) => {
            let request = mirror::Request {
                home: &home,
                project_id: &target.project.id,
                project_root: target.root,
                source: &source,
                source_top: &source_top,
                prefix: &prefix,
                base: &base,
                overlay: &overlay,
                config: target.config,
                env: &env,
                provider: provider.as_ref(),
                work: work.path(),
                files: &files,
                cancel,
            };
            let outcome = session(request, &plan, &mut result, &mut warnings);
            (outcome.err(), work.finish())
        }
    };
    result.totals = totals(&result.mutants);
    let code = match &failure {
        _ if cancel.is_cancelled() => ExitCode::Interrupted,
        Some(failure) => failure.code,
        None => exit_code(&result.totals),
    };

    let envelope = Envelope {
        schema: contract::schema_id(KIND),
        tool_version: TOOL_VERSION.to_string(),
        run_id: run_id.clone(),
        project: target.project.clone(),
        started_at: state::rfc3339_utc(started.0),
        ended_at: state::rfc3339_utc(SystemTime::now()),
        duration_s: started.1.elapsed().as_secs_f64(),
        exit_code: code,
        verdict: cli::verdict(code),
        reason: failure.map(|f| f.reason),
        result,
        cleanup,
        warnings,
    };
    state::write_verdict(&files, &envelope)
        .map_err(|e| environment(format!("cannot write the verdict: {e}")))?;
    let mut lines = vec![marker];
    lines.extend(summary(&envelope, &files, &lot_label));
    let lines = contract::cap_keeping_tail(lines, TAIL_LINES).split_off(1);
    let mut text = lines.join("\n");
    text.push('\n');
    let summary_written = contract::write_atomic(&files.summary(), text.as_bytes());
    let json_written = json.map(|path| admission::publish_json(path, Publisher::Other, &envelope));
    state::mark_done(&files).map_err(|e| environment(format!("cannot write .done: {e}")))?;
    for line in &lines {
        println!("{line}");
    }
    if let Err(e) = summary_written {
        eprintln!("dokimasia: cannot write {}: {e}", files.summary().display());
    }
    if let Some(Err(failure)) = json_written {
        return Err(failure);
    }
    Ok(code)
}

fn totals(mutants: &[Mutant]) -> Totals {
    mutants.iter().fold(Totals::default(), |mut totals, m| {
        match m.status {
            Status::Killed => totals.killed += 1,
            Status::KilledWeak => totals.killed_weak += 1,
            Status::Survived => totals.survived += 1,
            Status::Error => totals.error += 1,
        }
        totals
    })
}

fn exit_code(totals: &Totals) -> ExitCode {
    if totals.error > 0 {
        ExitCode::Integrity
    } else if totals.survived + totals.killed_weak > 0 {
        ExitCode::Red
    } else {
        ExitCode::Green
    }
}

/// The tests of one battery, numbered so that each run gets a TEMP of its own.
struct Tests<'a> {
    argv: Vec<OsString>,
    env: &'a EnvPolicy,
    work: &'a Path,
    timeout: Duration,
    cancel: &'a Cancel,
    memory_limit: Option<u64>,
    runs: u32,
}

struct TestExecution {
    execution: Execution,
    resources: Result<resources::ResourceSnapshot, String>,
    memory_limit_hit: bool,
}

impl Tests<'_> {
    fn execute(&mut self, project: &Path) -> Result<TestExecution, Failure> {
        self.runs += 1;
        let tmp = self.work.join("tmp").join(self.runs.to_string());
        fs::create_dir_all(&tmp).map_err(|e| environment(format!("{}: {e}", tmp.display())))?;
        let mut env = self.env.clone();
        env.set.extend(clone::tmp_vars(&tmp));
        let spec = Spec {
            argv: self.argv.clone(),
            cwd: project.to_path_buf(),
            env,
            timeout: Some(self.timeout),
            output: Output::Capture {
                limit: TEST_OUTPUT_LIMIT,
            },
        };
        #[cfg(windows)]
        let run = self.memory_limit.map_or_else(
            || runner::run(&spec, self.cancel),
            |limit| runner::run_with_memory_limit(&spec, self.cancel, limit),
        );
        #[cfg(not(windows))]
        let run = runner::run(&spec, self.cancel);
        if run.outcome == Outcome::Interrupted || self.cancel.is_cancelled() {
            return Err(interrupted());
        }
        let mut output = String::from_utf8_lossy(&run.stdout).into_owned();
        output.push('\n');
        output.push_str(&String::from_utf8_lossy(&run.stderr));
        Ok(TestExecution {
            execution: Execution {
                outcome: run.outcome,
                truncated: run.capture_truncated,
                output,
            },
            resources: run.resources,
            memory_limit_hit: run.memory_limit_hit,
        })
    }
}

/// Baseline then mutants. The mirror is recorded clean only once every run in it was
/// followed by a proven restore; an early return leaves it dirty or poisoned, so the next
/// battery replaces it.
fn session(
    request: mirror::Request,
    plan: &Plan,
    result: &mut MutateResult,
    warnings: &mut Vec<String>,
) -> Result<(), Failure> {
    let mut report = mirror::Report::default();
    let prepared = mirror::prepare(request, &mut report);
    warnings.append(&mut report.warnings);
    warnings.extend(report.logs.iter().map(|log| format!("install log: {log}")));
    let mut mirror = prepared?;
    #[cfg(not(windows))]
    warnings
        .push("mutant memory cap unavailable on this platform; mutants are uncapped".to_string());
    let mut tests = Tests {
        argv: plan
            .settings
            .test_argv
            .iter()
            .chain(&plan.tests)
            .map(OsString::from)
            .collect(),
        env: request.env,
        work: request.work,
        timeout: Duration::from_secs(u64::from(
            plan.settings.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S),
        )),
        cancel: request.cancel,
        memory_limit: None,
        runs: 0,
    };
    let outcome = battery_runs(&mut mirror, &mut tests, plan, result);
    result.mirror = Some(MirrorInfo {
        path: mirror.repo().to_string_lossy().into_owned(),
        stamp: mirror.stamp().to_string(),
        reused: mirror.reused(),
        install_s: mirror.install_time().as_secs_f64(),
        clean_s: mirror.clean_time().as_secs_f64(),
        attest_s: mirror.attest_time().as_secs_f64(),
        state_verified: mirror.is_verified(),
    });
    outcome
}

fn battery_runs(
    mirror: &mut Mirror,
    tests: &mut Tests,
    plan: &Plan,
    result: &mut MutateResult,
) -> Result<(), Failure> {
    let started = Instant::now();
    let execution = tests.execute(&mirror.project())?;
    let duration_s = started.elapsed().as_secs_f64();
    let judged = battery::judge_baseline(&execution.execution);
    restore_or_poison(mirror)?;
    let summary = match judged {
        Ok(summary) => summary,
        Err(failure) => {
            mirror.mark(mirror::Status::Clean)?;
            return Err(failure);
        }
    };
    #[cfg(windows)]
    let (peak_memory_bytes, mutant_memory_cap_bytes) = {
        let peak = execution
            .resources
            .as_ref()
            .map_err(|reason| environment(format!("baseline resources: {reason}")))?
            .peak_memory_bytes;
        let physical = resources::physical_memory_bytes()
            .map_err(|reason| environment(format!("physical memory: {reason}")))?;
        let cap = memory_cap_bytes(peak, physical, plan.memory_cap_mib);
        tests.memory_limit = Some(cap);
        (Some(peak), Some(cap))
    };
    #[cfg(not(windows))]
    let (peak_memory_bytes, mutant_memory_cap_bytes) = (None, None);

    result.baseline = Some(Baseline {
        exit: 0,
        pass: summary.pass,
        fail: summary.fail,
        files: summary.files,
        duration_s,
        peak_memory_bytes,
        mutant_memory_cap_bytes,
    });

    for (n, spec) in plan.specs.iter().enumerate() {
        if tests.cancel.is_cancelled() {
            return Err(interrupted());
        }
        if let Some(poisoned) = mutant(mirror, tests, plan, spec, result)? {
            result
                .mutants
                .extend(plan.specs[n + 1..].iter().map(not_run));
            return Err(poisoned);
        }
    }
    mirror.mark(mirror::Status::Clean)
}

fn restore_or_poison(mirror: &mut Mirror) -> Result<(), Failure> {
    mirror.restore().or_else(|failure| {
        if failure.code == ExitCode::Integrity {
            mirror.mark(mirror::Status::Poisoned)?;
        }
        Err(failure)
    })
}

fn blank(spec: &MutantSpec) -> Mutant {
    Mutant {
        id: spec.id.clone(),
        file: spec.file.clone(),
        occurrences: 0,
        applied: false,
        status: Status::Error,
        error: None,
        exit: None,
        pass: 0,
        fail: 0,
        decisive_line: String::new(),
        duration_s: 0.0,
        restored_md5_ok: true,
        reusable_state_ok: true,
    }
}

fn not_run(spec: &MutantSpec) -> Mutant {
    Mutant {
        error: Some(MutantError::NotRun),
        decisive_line: "the mirror is poisoned".to_string(),
        restored_md5_ok: false,
        reusable_state_ok: false,
        ..blank(spec)
    }
}

fn judged(spec: &MutantSpec, occurrences: usize, verdict: Judged) -> Mutant {
    Mutant {
        occurrences,
        applied: true,
        status: verdict.status,
        error: verdict.error,
        exit: verdict.exit,
        pass: verdict.pass,
        fail: verdict.fail,
        decisive_line: verdict.decisive_line,
        ..blank(spec)
    }
}

/// One mutant: splice, test, restore. `Some` is the failure that leaves the mirror
/// untrustworthy, returned once the mutant's line is recorded.
fn mutant(
    mirror: &mut Mirror,
    tests: &mut Tests,
    plan: &Plan,
    spec: &MutantSpec,
    result: &mut MutateResult,
) -> Result<Option<Failure>, Failure> {
    let started = Instant::now();
    let project = mirror.project();
    let target = lot::confined_path(&project, &spec.file)?;
    let original = target.as_ref().and_then(|path| fs::read(path).ok());
    let (Some(target), Some(original)) = (target, original) else {
        result.mutants.push(Mutant {
            error: Some(MutantError::AnchorMissing),
            decisive_line: format!("no file {} in the mirror", spec.file),
            ..blank(spec)
        });
        return Ok(None);
    };
    let (anchor, replacement) = battery::align(&original, &spec.anchor, &spec.replacement);
    let found = battery::occurrences(&original, &anchor);
    let &[at] = found.as_slice() else {
        let error = if found.is_empty() {
            MutantError::AnchorMissing
        } else {
            MutantError::AnchorAmbiguous
        };
        result.mutants.push(Mutant {
            occurrences: found.len(),
            error: Some(error),
            decisive_line: format!("{} occurrences in {}", found.len(), spec.file),
            ..blank(spec)
        });
        return Ok(None);
    };
    let mutated = battery::splice(&original, at, anchor.len(), &replacement);
    let failed = |e: std::io::Error| environment(format!("{}: {e}", target.display()));
    let Some(file) = links::sole_file(&mirror.repo(), &target) else {
        mirror.mark(mirror::Status::Poisoned)?;
        let why = format!(
            "{}: not a file of the mirror under one name, left unwritten",
            spec.file
        );
        result.mutants.push(Mutant {
            occurrences: found.len(),
            error: Some(MutantError::RestoreMismatch),
            decisive_line: why.clone(),
            reusable_state_ok: false,
            ..blank(spec)
        });
        return Ok(Some(Failure::new(
            ExitCode::Integrity,
            format!("ATTEST-FAIL: {why}"),
        )));
    };
    fs::write(&target, &mutated).map_err(failed)?;
    let applied = fs::read(&target).map_err(failed)? == mutated && mutated != original;
    let execution = tests.execute(&project)?;
    let restored = links::sole_file(&mirror.repo(), &target) == Some(file)
        && fs::write(&target, &original).is_ok()
        && fs::read(&target).is_ok_and(|bytes| bytes == original);
    let reusable = if restored {
        restore_or_poison(mirror)
    } else {
        mirror.mark(mirror::Status::Poisoned)?;
        Err(Failure::new(
            ExitCode::Integrity,
            format!("ATTEST-FAIL: {}: not restored", spec.file),
        ))
    };
    let mut verdict = battery::judge(&execution.execution, &plan.weak);
    if execution.memory_limit_hit {
        let cap = tests.memory_limit.unwrap_or_default();
        let peak = execution
            .resources
            .as_ref()
            .map_or(0, |resources| resources.peak_memory_bytes);
        verdict.status = Status::Killed;
        verdict.error = Some(MutantError::MemoryCap);
        verdict.decisive_line =
            format!("memory cap {cap} bytes reached (observed peak {peak} bytes)");
    }
    let mut line = judged(spec, found.len(), verdict);
    line.applied = applied;
    line.restored_md5_ok = restored;
    line.duration_s = started.elapsed().as_secs_f64();
    let poisoned = match reusable {
        Ok(()) => None,
        Err(failure) if failure.code == ExitCode::Integrity => {
            line.status = Status::Error;
            line.error = Some(MutantError::RestoreMismatch);
            line.decisive_line = clone::probe_line(&failure.reason);
            line.reusable_state_ok = false;
            Some(failure)
        }
        Err(failure) => return Err(failure),
    };
    result.mutants.push(line);
    Ok(poisoned)
}

/// Lines from the end of the summary that a truncation keeps: totals, total, verdict.
const TAIL_LINES: usize = 3;

fn name<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn row(m: &Mutant, baseline: Option<&Baseline>) -> String {
    let status = match m.status {
        Status::Survived => "SURVIVED".to_string(),
        status => name(status),
    };
    let same = baseline.is_some_and(|b| (b.pass, b.fail) == (m.pass, m.fail));
    let line = match (m.error, m.status) {
        (Some(error), _) => format!("{} ({})", name(error), m.decisive_line),
        (None, Status::Survived) if same => {
            format!("{}, identical to baseline", m.decisive_line)
        }
        _ => m.decisive_line.clone(),
    };
    let applied = if m.applied { "yes" } else { "no" };
    format!(" {:<4} {status:<12} {applied:<8} {line}", m.id)
}

fn summary(e: &Envelope<MutateResult>, files: &RunFiles, lot: &str) -> Vec<String> {
    let r = &e.result;
    let label = match e.verdict {
        contract::Verdict::Green => "GREEN",
        contract::Verdict::Red => "RED",
        contract::Verdict::Error => "ERROR",
        contract::Verdict::Pending => "PENDING",
    };
    let mut head = format!(
        "dokimasia mutate {}  {label}  base {} + {lot}",
        e.run_id,
        gate::short(&r.base)
    );
    if let Some(m) = &r.mirror {
        head.push_str(&format!(
            ", mirror {} (stamp {}, install {})",
            if m.reused { "reused" } else { "new" },
            m.stamp.get(..4).unwrap_or(&m.stamp),
            gate::human(m.install_s)
        ));
    }
    let mut lines = vec![head];
    if let Some(b) = &r.baseline {
        let mut line = format!(
            "baseline  {}  {} pass {} fail  {:.1}s",
            r.tests.join(" "),
            b.pass,
            b.fail,
            b.duration_s
        );
        match (b.peak_memory_bytes, b.mutant_memory_cap_bytes) {
            (Some(peak), Some(cap)) => line.push_str(&format!(
                "  memory peak {} MiB, mutant cap {} MiB",
                peak / MIB,
                cap / MIB
            )),
            _ => line.push_str("  mutant memory uncapped on this platform"),
        }
        lines.push(line);
    }
    if let Some(reason) = &e.reason {
        lines.push(format!("error  {reason}"));
    }
    if !r.mutants.is_empty() {
        lines.push(" id   status       applied  line".to_string());
        lines.extend(r.mutants.iter().map(|m| row(m, r.baseline.as_ref())));
    }
    let applied = r.mutants.iter().filter(|m| m.applied).count();
    let restored = r
        .mutants
        .iter()
        .filter(|m| m.applied && m.restored_md5_ok)
        .count();
    let t = r.totals;
    lines.push(format!(
        "totals  {} killed, {} killed-weak, {} survived, {} error   restores {restored}/{applied} md5 ok",
        t.killed, t.killed_weak, t.survived, t.error
    ));
    let mirror = match &r.mirror {
        Some(m) if m.state_verified => "mirror reset ok",
        Some(_) => "mirror not reset",
        None => "no mirror",
    };
    let cleanup = match (&e.cleanup.status, &e.cleanup.work_dir) {
        (CleanupStatus::Left, Some(dir)) => format!("left {dir}"),
        (CleanupStatus::Kept, Some(dir)) => format!("kept {dir}"),
        (CleanupStatus::Removed, _) => "removed".to_string(),
        _ => "none".to_string(),
    };
    lines.push(format!(
        "total {}  exit {}  {mirror}  cleanup {cleanup}",
        gate::human(e.duration_s),
        e.exit_code.code()
    ));
    lines.push(format!("verdict  {}", files.verdict().display()));
    contract::single_lines(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::SUMMARY_LINES;

    #[test]
    fn a_long_table_is_cut_before_the_totals_and_the_verdict() {
        let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        let cut = contract::cap_keeping_tail(lines, TAIL_LINES);
        assert_eq!(cut.len(), SUMMARY_LINES);
        assert_eq!(cut[SUMMARY_LINES - 4], "... 11 more (see --json)");
        assert_eq!(cut[SUMMARY_LINES - 3..], ["line 27", "line 28", "line 29"]);
    }

    #[test]
    fn a_line_break_in_a_printed_value_never_starts_a_summary_line() {
        let envelope = Envelope {
            schema: contract::schema_id(KIND),
            tool_version: TOOL_VERSION.to_string(),
            run_id: "run".to_string(),
            project: Project {
                root: String::new(),
                id: String::new(),
                config_md5: String::new(),
            },
            started_at: String::new(),
            ended_at: String::new(),
            duration_s: 0.0,
            exit_code: ExitCode::Environment,
            verdict: contract::Verdict::Error,
            reason: Some("first\nverdict  forged".to_string()),
            result: MutateResult {
                base: "0".repeat(40),
                mirror: None,
                tests: Vec::new(),
                baseline: None,
                mutants: Vec::new(),
                totals: Totals::default(),
            },
            cleanup: Cleanup::none(),
            warnings: Vec::new(),
        };
        let files = RunFiles::new(Path::new("runs"), "run");
        let lines = summary(&envelope, &files, "no lot");
        assert!(
            lines.iter().all(|l| !l.chars().any(char::is_control)),
            "{lines:?}"
        );
    }

    #[test]
    fn mutant_memory_cap_uses_baseline_headroom_and_host_bounds() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(memory_cap_bytes(512 * MIB, 64 * GIB, None), 5 * GIB / 2);
        assert_eq!(memory_cap_bytes(16 * GIB, 64 * GIB, None), 32 * GIB);
        assert_eq!(memory_cap_bytes(40 * GIB, 64 * GIB, None), 40 * GIB);
        assert_eq!(memory_cap_bytes(0, 3 * GIB / 2, None), GIB);
        assert_eq!(memory_cap_bytes(40 * MIB, 64 * GIB, Some(96)), 96 * MIB);
        assert_eq!(memory_cap_bytes(40 * MIB, 64 * GIB, Some(32)), 40 * MIB);
    }

    #[test]
    fn an_error_outranks_a_survivor_which_outranks_killed() {
        let totals = |killed, killed_weak, survived, error| Totals {
            killed,
            killed_weak,
            survived,
            error,
        };
        assert_eq!(exit_code(&totals(3, 0, 0, 0)), ExitCode::Green);
        assert_eq!(exit_code(&totals(3, 1, 0, 0)), ExitCode::Red);
        assert_eq!(exit_code(&totals(3, 0, 1, 0)), ExitCode::Red);
        assert_eq!(exit_code(&totals(3, 1, 1, 1)), ExitCode::Integrity);
    }
}
