use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{Config, md5_hex};
use crate::contract::{
    self, Cleanup, CleanupStatus, Envelope, ExitCode, Failure, Project, SUMMARY_LINES, TOOL_VERSION,
};
use crate::git_source::Source;
use crate::lot::{self, FileState, LotManifest};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};
use crate::state::{self, LogKind, RunFiles, RunState};
use crate::temp::{self, WorkDir};
use crate::{cli, doctor, user_config};

pub const KIND: &str = "gate";

const LOCK_FILE: &str = "gate.lock";
/// Owner of the lock, beside it: Windows refuses reads of a file locked by another process.
const LOCK_OWNER_FILE: &str = "gate.lock.json";
const LOCK_POLL: Duration = Duration::from_millis(200);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const CAPTURE_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum BaselineMode {
    RerunFailing,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LotRequest {
    Manifest(String),
    Files(Vec<PathBuf>),
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub base: Option<String>,
    pub lot: LotRequest,
    pub baseline: BaselineMode,
    pub keep: bool,
    pub wait: Option<u64>,
    pub work: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LotSource {
    Manifest,
    Files,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LotInfo {
    pub source: LotSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub files: usize,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ToolchainCheck {
    pub name: String,
    pub expected: String,
    pub actual: String,
    pub ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Prepare,
    Install,
    Gate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pass,
    Fail,
    Timeout,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Step {
    pub name: String,
    pub kind: StepKind,
    pub argv: Vec<String>,
    pub cwd: String,
    pub exit: Option<i32>,
    pub status: StepStatus,
    pub duration_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Isolated {
    Fails,
    Passes,
    NotRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum OnBase {
    Red,
    Green,
    NotChecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Observation {
    PassesAlone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum FailureClass {
    Regression,
    PreExisting,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TestFailure {
    pub step: String,
    pub file: Option<String>,
    pub name: String,
    /// At most 5.
    pub error_lines: Vec<String>,
    pub isolated: Isolated,
    pub on_base: OnBase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<Observation>,
    pub class: FailureClass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Baseline {
    pub mode: BaselineMode,
    pub regressions: u32,
    pub pre_existing: u32,
    pub unknown: u32,
    pub not_checked: u32,
    pub deps_from_lot: bool,
    pub comparison_valid: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Isolation {
    pub work_dir: String,
    pub source_git_optional_locks: bool,
    pub children_cwd_in_source: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct GateResult {
    pub base: String,
    pub checkout_head: String,
    pub lot: LotInfo,
    pub toolchain: Vec<ToolchainCheck>,
    pub steps: Vec<Step>,
    pub failures: Vec<TestFailure>,
    pub baseline: Baseline,
    pub isolation: Isolation,
    /// Flat files kept under `runs/` for the steps that did not pass.
    pub logs: Vec<String>,
}

pub struct Gated<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
    pub project: &'a Project,
}

/// An install or gate step, validated before the lock is taken.
struct Planned {
    name: String,
    kind: StepKind,
    argv: Vec<String>,
    cwd: String,
    env: BTreeMap<String, String>,
}

/// Held for the whole run; the OS releases the file lock when the process ends, even killed.
struct Lock {
    _file: File,
}

#[derive(Serialize, Deserialize)]
struct LockOwner {
    run_id: String,
    pid: u32,
}

/// Win32 share flags: without `FILE_SHARE_DELETE` the held lock file cannot be renamed or
/// deleted, so a second gate always meets the same file.
#[cfg(windows)]
const LOCK_SHARE_MODE: u32 = 0x1 | 0x2;

fn acquire(home: &Path, wait: Option<u64>, cancel: &Cancel) -> Result<Lock, Failure> {
    let env = |what: &Path, e: std::io::Error| {
        Failure::new(ExitCode::Environment, format!("{}: {e}", what.display()))
    };
    let interrupted = || {
        Failure::new(
            ExitCode::Interrupted,
            "interrupted while waiting for the gate lock",
        )
    };
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(wait.unwrap_or(0)))
        .ok_or_else(|| usage(format!("--wait {}: too large", wait.unwrap_or(0))))?;
    fs::create_dir_all(home).map_err(|e| env(home, e))?;
    let path = home.join(LOCK_FILE);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, LOCK_SHARE_MODE);
    let file = options.open(&path).map_err(|e| env(&path, e))?;
    let owner_path = home.join(LOCK_OWNER_FILE);
    loop {
        if cancel.is_cancelled() {
            return Err(interrupted());
        }
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(LOCK_POLL);
                if cancel.is_cancelled() {
                    return Err(interrupted());
                }
            }
            Err(TryLockError::WouldBlock) => {
                let owner = fs::read(&owner_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<LockOwner>(&bytes).ok())
                    .map(|o| format!("run {} (pid {})", o.run_id, o.pid))
                    .unwrap_or_else(|| "another gate".to_string());
                return Err(Failure::new(
                    ExitCode::Busy,
                    format!("gate busy: {owner} holds {}", path.display()),
                ));
            }
            Err(TryLockError::Error(e)) => return Err(env(&path, e)),
        }
    }
    // The previous holder's owner file would name it to a waiter until ours replaces it.
    match fs::remove_file(&owner_path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(env(&owner_path, e)),
        _ => {}
    }
    Ok(Lock { _file: file })
}

/// Names the holder beside the lock; called once the run state exists, so a reader of the
/// owner file can always ask for that run's status.
fn announce(home: &Path, run_id: &str) -> Result<(), Failure> {
    let owner_path = home.join(LOCK_OWNER_FILE);
    let owner = LockOwner {
        run_id: run_id.to_string(),
        pid: std::process::id(),
    };
    contract::write_json_atomic(&owner_path, &owner)
        .map_err(|e| environment(format!("{}: {e}", owner_path.display())))
}

fn usage(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Usage, reason)
}

fn integrity(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Integrity, reason)
}

fn environment(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Environment, reason)
}

/// A relative path made of plain components only.
fn plain_relative(path: &str) -> bool {
    let p = Path::new(path);
    !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

fn plan(config: &Config) -> Result<Vec<Planned>, Failure> {
    let installs = config
        .workspace
        .iter()
        .flat_map(|w| &w.install)
        .map(|i| Planned {
            name: i.name.clone(),
            kind: StepKind::Install,
            argv: i.argv.clone(),
            cwd: i.cwd.clone(),
            env: BTreeMap::new(),
        });
    let steps = config.gate.iter().flat_map(|g| &g.steps).map(|s| Planned {
        name: s.name.clone(),
        kind: StepKind::Gate,
        argv: s.argv.clone(),
        cwd: s.cwd.clone(),
        env: s.env.clone(),
    });
    let planned: Vec<Planned> = installs.chain(steps).collect();
    for p in &planned {
        if !plain_relative(&p.cwd) {
            return Err(usage(format!(
                "step {:?}: cwd {:?} must be a relative path inside the project",
                p.name, p.cwd
            )));
        }
    }
    Ok(planned)
}

fn carry_names(config: &Config) -> Result<Vec<String>, Failure> {
    let names: Vec<String> = config
        .gate
        .iter()
        .flat_map(|g| g.carry_git_paths.clone())
        .collect();
    for name in &names {
        let valid = !name.is_empty()
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !valid {
            return Err(usage(format!(
                "gate.carry_git_paths {name:?}: a file name of the git dir, without a directory"
            )));
        }
    }
    Ok(names)
}

/// `{work}` reaches argv that may be a shell command line (`["bash", "-c", "... {work}"]`),
/// so its path must not carry characters a shell or cmd.exe would interpret.
const SHELL_METACHARACTERS: &[char] =
    &['"', '\'', '$', '&', '|', ';', '<', '>', '^', '%', '!', '`'];

fn refuse_metacharacters(work: &Path) -> Result<(), Failure> {
    match work
        .to_string_lossy()
        .chars()
        .find(|c| SHELL_METACHARACTERS.contains(c))
    {
        Some(c) => Err(usage(format!(
            "work directory {}: the shell metacharacter {c:?} is refused",
            work.display()
        ))),
        None => Ok(()),
    }
}

/// `--json` under the checkout of the repository holding `cwd`, or under its git dir, is
/// refused: the gate writes nothing there, not even its result. The caller must then not
/// write a failure envelope either. Outside any repository there is no source to protect.
pub fn refuse_json_in_source(cwd: &Path, json: &Path) -> Result<(), Failure> {
    let Ok(source) = Source::open(cwd) else {
        return Ok(());
    };
    let target = temp::resolved(&cwd.join(json));
    for dir in [canonical(source.root()), canonical(&source.git_dir()?)] {
        if target.starts_with(&dir) {
            return Err(usage(format!(
                "--json {}: inside the source {}, where the gate writes nothing",
                json.display(),
                dir.display()
            )));
        }
    }
    Ok(())
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn inside(path: &Path, dir: &Path) -> bool {
    temp::resolved(path).starts_with(temp::resolved(dir))
}

/// The lot as a manifest: a stored one, one built now from `--files`, or none.
fn resolve_lot(
    gated: &Gated,
    source: &Source,
    home: &Path,
    cwd: &Path,
    request: &LotRequest,
) -> Result<(LotSource, Option<LotManifest>), Failure> {
    match request {
        LotRequest::None => Ok((LotSource::None, None)),
        LotRequest::Manifest(name) => {
            let store = lot::Store {
                dir: home.join("lots"),
                project_id: gated.project.id.clone(),
            };
            Ok((LotSource::Manifest, Some(lot::load(&store, name)?)))
        }
        LotRequest::Files(files) => {
            let prefix = lot::project_prefix(source, gated.root)?;
            let tracked: HashSet<PathBuf> = lot::under_prefix(source.tracked_files()?, &prefix)
                .into_iter()
                .collect();
            let files: Vec<PathBuf> = files.iter().map(|f| cwd.join(f)).collect();
            let manifest = lot::build(
                gated.root,
                &source.rev_parse("HEAD")?,
                "files",
                &files,
                &tracked,
                state::rfc3339_utc(SystemTime::now()),
            )?;
            Ok((LotSource::Files, Some(manifest)))
        }
    }
}

pub fn run(
    gated: Gated,
    cwd: &Path,
    request: Request,
    json: Option<&Path>,
    started: (SystemTime, Instant),
    cancel: &Cancel,
) -> Result<ExitCode, Failure> {
    let planned = plan(gated.config)?;
    let carry = carry_names(gated.config)?;
    let home = state::home()?;
    let provider = user_config::load(&home)?
        .and_then(|loaded| loaded.config.scratch)
        .and_then(|scratch| scratch.provider());
    let source = Source::open(gated.root)?;
    let source_top = canonical(source.root());
    if inside(&home, &source_top) {
        return Err(usage(format!(
            "DOKIMASIA_HOME {} is inside the source checkout",
            home.display()
        )));
    }
    let prefix = lot::project_prefix(&source, gated.root)?;
    let checkout_head = source.rev_parse("HEAD")?;
    let base = source.rev_parse(request.base.as_deref().unwrap_or("HEAD"))?;
    let (lot_source, manifest) = resolve_lot(&gated, &source, &home, cwd, &request.lot)?;
    let planned_root = match &request.work {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(usage(format!("--work {}: not a directory", dir.display())));
            }
            if dir.join("repo").exists() {
                return Err(usage(format!(
                    "--work {}: repo already exists in it",
                    dir.display()
                )));
            }
            dir.clone()
        }
        None => state::work_root(&home),
    };
    if inside(&planned_root, &source_top) {
        return Err(usage(format!(
            "work directory {} is inside the source checkout",
            planned_root.display()
        )));
    }
    refuse_metacharacters(&planned_root)?;

    let run_id = state::new_run_id(KIND, started.0);
    let _lock = acquire(&home, request.wait, cancel)?;
    let files = RunFiles::new(&state::runs_dir(&home), &run_id);
    let mut run_state =
        RunState::for_current_process(&run_id, KIND, gated.project.clone(), started.0);
    state::write_state(&files, &run_state)
        .map_err(|e| environment(format!("cannot write run state: {e}")))?;
    announce(&home, &run_id)?;
    let marker = format!(
        "dokimasia gate: run {run_id} started, verdict {}",
        files.verdict().display()
    );
    println!("{marker}");

    let mut result = GateResult {
        base: base.clone(),
        checkout_head,
        lot: LotInfo {
            source: lot_source,
            name: match &request.lot {
                LotRequest::Manifest(name) => Some(name.clone()),
                _ => None,
            },
            files: manifest.as_ref().map_or(0, |m| m.files.len()),
            added: Vec::new(),
            removed: Vec::new(),
        },
        toolchain: Vec::new(),
        steps: Vec::new(),
        failures: Vec::new(),
        baseline: Baseline {
            mode: request.baseline,
            regressions: 0,
            pre_existing: 0,
            unknown: 0,
            not_checked: 0,
            deps_from_lot: false,
            comparison_valid: false,
            reasons: vec!["step verdicts come from exit codes: no failure to compare".to_string()],
        },
        isolation: Isolation {
            work_dir: String::new(),
            source_git_optional_locks: false,
            children_cwd_in_source: 0,
        },
        logs: Vec::new(),
    };
    let mut warnings = Vec::new();

    let env = doctor::env_policy(&gated.config.env);
    let work = match &request.work {
        Some(dir) => WorkDir::adopt(dir, Some(&source_top), &files, &mut run_state),
        None => WorkDir::create(
            provider.as_ref(),
            &planned_root,
            PROVIDER_TIMEOUT,
            Some(&source_top),
            &files,
            &mut run_state,
        ),
    };
    let (code, reason, cleanup) = match work {
        // A directory adopted or created before the failure was finalized when it was
        // dropped, and a refused provider folder was recorded; either is in the run state.
        Err(failure) => (
            failure.code,
            Some(failure.reason),
            state::read_state(&files)
                .ok()
                .and_then(|s| s.cleanup)
                .unwrap_or_else(Cleanup::none),
        ),
        Ok(work) => {
            result.isolation.work_dir = work.path().to_string_lossy().into_owned();
            let context = Context {
                gated: &gated,
                source: &source,
                source_top: &source_top,
                prefix: &prefix,
                home: &home,
                files: &files,
                work: work.path(),
                env: &env,
                cancel,
                carry: &carry,
                budget: gated
                    .config
                    .gate
                    .as_ref()
                    .and_then(|g| g.timeout_min)
                    .map(|m| Duration::from_secs(u64::from(m) * 60)),
            };
            let outcome = refuse_metacharacters(work.path()).and_then(|()| {
                execute(
                    &context,
                    manifest.as_ref(),
                    &planned,
                    &mut result,
                    &mut warnings,
                )
            });
            let logs_only_in_work = matches!(outcome, Ok((_, true)));
            let cleanup = if request.keep || logs_only_in_work {
                work.keep()
            } else {
                work.finish()
            };
            match outcome {
                Ok((code, _)) => (code, None, cleanup),
                Err(failure) => (failure.code, Some(failure.reason), cleanup),
            }
        }
    };
    let code = if cancel.is_cancelled() {
        ExitCode::Interrupted
    } else {
        code
    };

    let envelope = Envelope {
        schema: contract::schema_id(KIND),
        tool_version: TOOL_VERSION.to_string(),
        run_id: run_id.clone(),
        project: gated.project.clone(),
        started_at: state::rfc3339_utc(started.0),
        ended_at: state::rfc3339_utc(SystemTime::now()),
        duration_s: started.1.elapsed().as_secs_f64(),
        exit_code: code,
        verdict: cli::verdict(code),
        reason,
        result,
        cleanup,
        warnings,
    };
    state::write_verdict(&files, &envelope)
        .map_err(|e| environment(format!("cannot write the verdict: {e}")))?;
    let lines = capped_after_marker(marker, summary(&envelope, &files));
    let mut text = lines.join("\n");
    text.push('\n');
    let summary_written = contract::write_atomic(&files.summary(), text.as_bytes());
    let json_written = json.map(|path| (path, contract::write_json_atomic(path, &envelope)));
    state::mark_done(&files).map_err(|e| environment(format!("cannot write .done: {e}")))?;
    for line in &lines {
        println!("{line}");
    }
    if let Err(e) = summary_written {
        eprintln!("dokimasia: cannot write {}: {e}", files.summary().display());
    }
    if let Some((path, Err(e))) = json_written {
        return Err(environment(format!("{}: {e}", path.display())));
    }
    Ok(code)
}

struct Context<'a> {
    gated: &'a Gated<'a>,
    source: &'a Source,
    source_top: &'a Path,
    prefix: &'a Path,
    home: &'a Path,
    files: &'a RunFiles,
    work: &'a Path,
    env: &'a EnvPolicy,
    cancel: &'a Cancel,
    carry: &'a [String],
    /// Time left to the installs and steps together, from `gate.timeout_min`.
    budget: Option<Duration>,
}

impl Context<'_> {
    fn repo(&self) -> PathBuf {
        self.work.join("repo")
    }

    fn clone_project(&self) -> PathBuf {
        self.repo().join(self.prefix)
    }

    /// Refuses a spawn cwd that resolves, through a link or junction, out of the project in
    /// the clone. A cwd that does not exist is left to the spawn, which reports it.
    fn confine(&self, cwd: &Path) -> Result<(), String> {
        let Ok(found) = cwd.canonicalize() else {
            return Ok(());
        };
        let root = canonical(&self.repo().join(self.prefix));
        if found.starts_with(&root) {
            Ok(())
        } else {
            Err(format!(
                "cwd {} resolves to {}, outside the project in the clone",
                cwd.display(),
                found.display()
            ))
        }
    }

    fn logs(&self) -> PathBuf {
        self.work.join("logs")
    }

    fn tmp_vars(&self) -> Vec<(OsString, OsString)> {
        let tmp = self.work.join("tmp").into_os_string();
        ["TEMP", "TMP", "TMPDIR"]
            .into_iter()
            .map(|key| (OsString::from(key), tmp.clone()))
            .collect()
    }

    /// The project environment, then TEMP, TMP and TMPDIR inside the work directory; a later
    /// `set` entry overrides an earlier one.
    fn child_env(&self) -> EnvPolicy {
        let mut env = self.env.clone();
        env.set.extend(self.tmp_vars());
        env
    }

    fn git_env(&self) -> EnvPolicy {
        let mut env = EnvPolicy {
            inherit: true,
            purge_prefixes: vec!["GIT_".to_string()],
            purge_exact: Vec::new(),
            set: vec![("GIT_OPTIONAL_LOCKS".into(), "0".into())],
        };
        env.set.extend(self.tmp_vars());
        env
    }

    /// Git in the work directory, never in the source checkout.
    fn git(&self, args: &[OsString]) -> Result<(), Failure> {
        let mut argv = vec![OsString::from("git")];
        argv.extend(args.iter().cloned());
        let spec = Spec {
            argv,
            cwd: self.work.to_path_buf(),
            env: self.git_env(),
            timeout: Some(crate::git_source::GIT_TIMEOUT),
            output: Output::Capture {
                limit: CAPTURE_LIMIT,
            },
        };
        let run = runner::run(&spec, self.cancel);
        let what = args
            .iter()
            .take(3)
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        match run.outcome {
            Outcome::Exited { code: 0 } => Ok(()),
            Outcome::Interrupted => Err(Failure::new(ExitCode::Interrupted, "interrupted")),
            Outcome::Exited { code } => Err(environment(format!(
                "git {what}: exit {code}: {}",
                String::from_utf8_lossy(&run.stderr)
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
            ))),
            Outcome::TimedOut => Err(environment(format!("git {what}: timed out"))),
            Outcome::SpawnFailed { reason } => Err(environment(format!("git {what}: {reason}"))),
        }
    }

    fn git_in_repo(&self, args: &[&str], paths: &[String]) -> Result<(), Failure> {
        let mut argv: Vec<OsString> = vec!["-C".into(), self.repo().into_os_string()];
        argv.extend(args.iter().map(OsString::from));
        argv.push("--".into());
        argv.extend(paths.iter().map(OsString::from));
        self.git(&argv)
    }
}

/// Everything between the work directory and the verdict. `Ok` is a run that reached its
/// steps, with whether a log exists only in the work directory; `Err` stopped before them
/// (integrity, environment, interruption).
fn execute(
    ctx: &Context,
    manifest: Option<&LotManifest>,
    planned: &[Planned],
    result: &mut GateResult,
    warnings: &mut Vec<String>,
) -> Result<(ExitCode, bool), Failure> {
    let started = Instant::now();
    let prepared = prepare(ctx, manifest, result);
    result.steps.push(Step {
        name: "clone+overlay".to_string(),
        kind: StepKind::Prepare,
        argv: Vec::new(),
        cwd: ctx.work.to_string_lossy().into_owned(),
        exit: None,
        status: if prepared.is_ok() {
            StepStatus::Pass
        } else {
            StepStatus::Fail
        },
        duration_s: started.elapsed().as_secs_f64(),
        note: prepared.as_ref().err().map(|f| f.reason.clone()),
    });
    prepared?;
    check_toolchain(ctx, result)?;
    let ran = run_steps(ctx, planned, result, warnings);
    if ran.complete {
        harvest(ctx, warnings);
    }
    Ok((ran.code, ran.logs_only_in_work))
}

/// Clone, overlay of the lot with every copy checked, `git add`/`git rm` in the clone, carry.
fn prepare(
    ctx: &Context,
    manifest: Option<&LotManifest>,
    result: &mut GateResult,
) -> Result<(), Failure> {
    fs::create_dir_all(ctx.logs())
        .map_err(|e| environment(format!("{}: {e}", ctx.logs().display())))?;
    ctx.git(&[
        "clone".into(),
        "-q".into(),
        "--no-checkout".into(),
        "--".into(),
        ctx.source.root().as_os_str().to_os_string(),
        ctx.repo().into_os_string(),
    ])?;
    ctx.git(&[
        "-C".into(),
        ctx.repo().into_os_string(),
        "remote".into(),
        "remove".into(),
        "origin".into(),
    ])?;
    ctx.git(&[
        "-C".into(),
        ctx.repo().into_os_string(),
        "reflog".into(),
        "expire".into(),
        "--expire=now".into(),
        "--all".into(),
    ])?;
    ctx.git(&[
        "-C".into(),
        ctx.repo().into_os_string(),
        "checkout".into(),
        "-q".into(),
        "--detach".into(),
        result.base.clone().into(),
    ])?;
    if let Some(manifest) = manifest {
        overlay(ctx, manifest, result)?;
    }
    seed(ctx)
}

fn git_path(prefix: &Path, rel: &str) -> String {
    prefix
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .chain(std::iter::once(rel.to_string()))
        .collect::<Vec<_>>()
        .join("/")
}

fn overlay(ctx: &Context, manifest: &LotManifest, result: &mut GateResult) -> Result<(), Failure> {
    let clone_project = ctx.clone_project();
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for f in &manifest.files {
        let outside = || integrity(format!("{}: resolves outside the project", f.path));
        let source = lot::confined_path(ctx.gated.root, &f.path)?.ok_or_else(outside)?;
        let target = lot::confined_path(&clone_project, &f.path)?.ok_or_else(outside)?;
        if f.state == FileState::Deleted {
            if !target.exists() {
                return Err(integrity(format!(
                    "{}: deleted by the lot but absent at base {}",
                    f.path,
                    &result.base[..7]
                )));
            }
            removed.push(f.path.clone());
            continue;
        }
        let bytes = fs::read(&source)
            .map_err(|e| integrity(format!("{}: cannot read the lot file: {e}", f.path)))?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| environment(format!("{}: {e}", parent.display())))?;
        }
        fs::write(&target, &bytes)
            .map_err(|e| environment(format!("{}: {e}", target.display())))?;
        let copy =
            fs::read(&target).map_err(|e| environment(format!("{}: {e}", target.display())))?;
        let md5 = md5_hex(&copy);
        if copy.len() as u64 != f.bytes || md5 != f.md5 {
            return Err(integrity(format!(
                "{}: copy is {} {}B, the lot froze {} {}B",
                f.path,
                &md5[..7],
                copy.len(),
                &f.md5[..f.md5.len().min(7)],
                f.bytes
            )));
        }
        if f.state == FileState::New {
            added.push(f.path.clone());
        }
    }
    let to_git = |paths: &[String]| -> Vec<String> {
        paths.iter().map(|p| git_path(ctx.prefix, p)).collect()
    };
    if !removed.is_empty() {
        ctx.git_in_repo(&["rm", "-q"], &to_git(&removed))?;
    }
    if !added.is_empty() {
        ctx.git_in_repo(&["add"], &to_git(&added))?;
    }
    result.lot.added = added;
    result.lot.removed = removed;
    Ok(())
}

fn carry_store(ctx: &Context, name: &str) -> PathBuf {
    ctx.home
        .join("carry")
        .join(format!("{}.{name}", ctx.gated.project.id))
}

/// Seeds the clone's git dir from `carry/`, else from the source git dir, read only.
fn seed(ctx: &Context) -> Result<(), Failure> {
    if ctx.carry.is_empty() {
        return Ok(());
    }
    let source_git = ctx.source.git_dir()?;
    for name in ctx.carry {
        let stored = carry_store(ctx, name);
        let from = if stored.is_file() {
            stored
        } else {
            source_git.join(name)
        };
        if from.is_file() {
            let to = ctx.repo().join(".git").join(name);
            fs::copy(&from, &to).map_err(|e| {
                environment(format!(
                    "carry {name}: {} -> {}: {e}",
                    from.display(),
                    to.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn harvest(ctx: &Context, warnings: &mut Vec<String>) {
    for name in ctx.carry {
        let produced = ctx.repo().join(".git").join(name);
        let Ok(bytes) = fs::read(&produced) else {
            continue;
        };
        let stored = carry_store(ctx, name);
        let written = stored
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| contract::write_atomic(&stored, &bytes));
        if let Err(e) = written {
            warnings.push(format!(
                "carry {name}: cannot store {}: {e}",
                stored.display()
            ));
        }
    }
}

/// Probes run in the clone, where version files and per-directory tool shims resolve as
/// they will for the steps.
fn check_toolchain(ctx: &Context, result: &mut GateResult) -> Result<(), Failure> {
    let root = ctx.clone_project();
    for t in &ctx.gated.config.toolchain {
        let spec = Spec {
            argv: t.probe.iter().map(OsString::from).collect(),
            cwd: root.clone(),
            env: ctx.child_env(),
            timeout: Some(PROBE_TIMEOUT),
            output: Output::Capture {
                limit: CAPTURE_LIMIT,
            },
        };
        ctx.confine(&root).map_err(integrity)?;
        let run = runner::run(&spec, ctx.cancel);
        if run.outcome == Outcome::Interrupted {
            return Err(Failure::new(ExitCode::Interrupted, "interrupted"));
        }
        let actual = match &run.outcome {
            Outcome::Exited { code: 0 } => probe_line(&String::from_utf8_lossy(&run.stdout)),
            other => probe_line(&format!("probe failed: {other:?}")),
        };
        let probed = run.outcome == Outcome::Exited { code: 0 };
        let (expected, ok) = match (&t.equals_file, &t.matches) {
            (Some(file), _) => {
                let want = lot::confined_path(&root, file)
                    .ok()
                    .flatten()
                    .filter(|_| plain_relative(file))
                    .and_then(|path| fs::read_to_string(path).ok())
                    .map(|text| text.trim().to_string());
                match want {
                    Some(want) => (want.clone(), probed && want == actual),
                    None => (format!("{file}: unreadable"), false),
                }
            }
            (None, Some(pattern)) => (
                pattern.clone(),
                probed && regex::Regex::new(pattern).is_ok_and(|re| re.is_match(&actual)),
            ),
            (None, None) => (String::new(), probed),
        };
        result.toolchain.push(ToolchainCheck {
            name: t.name.clone(),
            expected,
            actual,
            ok,
        });
    }
    match result.toolchain.iter().find(|t| !t.ok) {
        Some(t) => Err(environment(format!(
            "toolchain {}: expected {}, got {}",
            t.name, t.expected, t.actual
        ))),
        None => Ok(()),
    }
}

/// Longest probe output kept in the verdict.
const PROBE_LINE_LIMIT: usize = 200;

/// The first non-empty line of a probe's output, without control characters and capped, so
/// the verdict never carries what else a probe printed.
fn probe_line(output: &str) -> String {
    output
        .lines()
        .map(|line| line.chars().filter(|c| !c.is_control()).collect::<String>())
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().chars().take(PROBE_LINE_LIMIT).collect())
        .unwrap_or_default()
}

fn substitute(text: &str, work: &str) -> String {
    text.replace("{work}", work)
}

struct StepsRun {
    code: ExitCode,
    /// Every step got its turn.
    complete: bool,
    /// A log of a step that did not pass could not be copied under `runs/`.
    logs_only_in_work: bool,
}

fn run_steps(
    ctx: &Context,
    planned: &[Planned],
    result: &mut GateResult,
    warnings: &mut Vec<String>,
) -> StepsRun {
    let work = ctx.work.to_string_lossy().into_owned();
    let deadline = ctx.budget.map(|budget| Instant::now() + budget);
    let mut stopped: Option<&'static str> = None;
    let (mut interrupted, mut spawn_failed, mut escaped) = (false, false, false);
    let mut logs_only_in_work = false;
    for p in planned {
        let argv: Vec<String> = p.argv.iter().map(|a| substitute(a, &work)).collect();
        let cwd = ctx.clone_project().join(&p.cwd);
        let mut step = Step {
            name: p.name.clone(),
            kind: p.kind,
            argv: argv.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
            exit: None,
            status: StepStatus::Skipped,
            duration_s: 0.0,
            note: None,
        };
        if stopped.is_none() && ctx.cancel.is_cancelled() {
            interrupted = true;
            stopped = Some("interrupted");
        }
        if let Some(why) = stopped {
            step.note = Some(why.to_string());
            result.steps.push(step);
            continue;
        }
        if let Err(why) = ctx.confine(&cwd) {
            step.status = StepStatus::Fail;
            step.note = Some(why);
            escaped = true;
            stopped = Some("a step cwd left the project");
            result.steps.push(step);
            continue;
        }
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if inside(&cwd, ctx.source_top) {
            result.isolation.children_cwd_in_source += 1;
        }
        let mut env = ctx.child_env();
        for (key, value) in &p.env {
            env.set.push((key.into(), substitute(value, &work).into()));
        }
        let log_kind = match p.kind {
            StepKind::Install => LogKind::Install,
            _ => LogKind::Step,
        };
        let log = ctx
            .logs()
            .join(format!("{}.log", state::file_id(log_kind, &p.name)));
        let spec = Spec {
            argv: argv.iter().map(OsString::from).collect(),
            cwd,
            env,
            timeout: remaining,
            output: Output::Log(log.clone()),
        };
        let run = runner::run(&spec, ctx.cancel);
        step.duration_s = run.duration.as_secs_f64();
        match run.outcome {
            Outcome::Exited { code } => {
                step.exit = Some(code);
                step.status = if code == 0 {
                    StepStatus::Pass
                } else {
                    StepStatus::Fail
                };
            }
            Outcome::TimedOut => {
                step.status = StepStatus::Timeout;
                step.note = Some("gate timeout_min reached".to_string());
                stopped = Some("gate timeout_min reached");
            }
            Outcome::Interrupted => {
                step.status = StepStatus::Fail;
                step.note = Some("interrupted".to_string());
                interrupted = true;
                stopped = Some("interrupted");
            }
            Outcome::SpawnFailed { reason } => {
                step.status = StepStatus::Fail;
                step.note = Some(reason);
                spawn_failed = true;
            }
        }
        if run.log_truncated {
            step.note
                .get_or_insert_with(|| format!("log truncated at {} bytes", runner::LOG_LIMIT));
        }
        if step.status != StepStatus::Pass {
            if p.kind == StepKind::Install && stopped.is_none() {
                stopped = Some("an install failed");
            }
            let kept = ctx.files.log(log_kind, &p.name);
            if log.is_file() {
                match fs::copy(&log, &kept) {
                    Ok(_) => result.logs.push(kept.to_string_lossy().into_owned()),
                    Err(e) => {
                        logs_only_in_work = true;
                        warnings.push(format!(
                            "log of {:?} not copied to {} ({e}); it stays at {} in the kept work directory",
                            p.name,
                            kept.display(),
                            log.display()
                        ));
                    }
                }
            }
        }
        result.steps.push(step);
    }
    let failed = result
        .steps
        .iter()
        .any(|s| matches!(s.status, StepStatus::Fail | StepStatus::Timeout));
    let code = if interrupted {
        ExitCode::Interrupted
    } else if escaped {
        ExitCode::Integrity
    } else if spawn_failed {
        ExitCode::Environment
    } else if failed {
        ExitCode::Red
    } else {
        ExitCode::Green
    };
    StepsRun {
        code,
        complete: stopped.is_none(),
        logs_only_in_work,
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn human(seconds: f64) -> String {
    let s = seconds.round() as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

fn status_word(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Pass => "PASS",
        StepStatus::Fail => "FAIL",
        StepStatus::Timeout => "TIMEOUT",
        StepStatus::Skipped => "SKIP",
    }
}

fn step_text(s: &Step) -> String {
    let mut text = format!("{} {}", status_word(s.status), s.name);
    if s.status != StepStatus::Skipped {
        text.push_str(&format!(" {}", human(s.duration_s)));
    }
    if let Some(code) = s.exit.filter(|&c| c != 0) {
        text.push_str(&format!(" (exit {code})"));
    }
    text
}

fn summary(e: &Envelope<GateResult>, files: &RunFiles) -> Vec<String> {
    let r = &e.result;
    let label = match e.verdict {
        contract::Verdict::Green => "GREEN",
        contract::Verdict::Red => "RED",
        contract::Verdict::Error => "ERROR",
        contract::Verdict::Pending => "PENDING",
    };
    let lot = match r.lot.source {
        LotSource::None => "no lot".to_string(),
        source => format!(
            "{} ({} files, {} new, {} deleted)",
            match source {
                LotSource::Manifest => r.lot.name.clone().unwrap_or_default(),
                _ => "--files".to_string(),
            },
            r.lot.files,
            r.lot.added.len(),
            r.lot.removed.len()
        ),
    };
    let mut lines = vec![format!(
        "dokimasia gate {}  {label}  base {} + {lot}",
        e.run_id,
        short(&r.base)
    )];
    if !r.toolchain.is_empty() {
        let tools: Vec<String> = r
            .toolchain
            .iter()
            .map(|t| {
                if t.ok {
                    format!("{} {} ok", t.name, t.actual)
                } else {
                    format!("{} {} FAIL (expected {})", t.name, t.actual, t.expected)
                }
            })
            .collect();
        lines.push(format!("toolchain  {}", tools.join(", ")));
    }
    let prepare: Vec<String> = r
        .steps
        .iter()
        .filter(|s| s.kind != StepKind::Gate)
        .map(step_text)
        .collect();
    if !prepare.is_empty() {
        lines.push(prepare.join(" | "));
    }
    for s in r.steps.iter().filter(|s| s.kind == StepKind::Gate) {
        let mut text = step_text(s);
        if let Some(note) = &s.note {
            text.push_str(&format!("  {note}"));
        }
        lines.push(text);
    }
    if let Some(reason) = &e.reason {
        lines.push(format!("error  {reason}"));
    }
    let cleanup = match (&e.cleanup.status, &e.cleanup.work_dir) {
        (CleanupStatus::Left, Some(dir)) => format!("left {dir}"),
        (CleanupStatus::Kept, Some(dir)) => format!("kept {dir}"),
        (CleanupStatus::Removed, _) => "removed".to_string(),
        _ => "none".to_string(),
    };
    lines.push(format!(
        "total {}  exit {}  cleanup {cleanup}",
        human(e.duration_s),
        e.exit_code.code()
    ));
    lines.push(format!("verdict  {}", files.verdict().display()));
    lines
}

/// The marker line is already printed; the summary takes the remaining lines of the 20.
fn capped_after_marker(marker: String, lines: Vec<String>) -> Vec<String> {
    let mut all = vec![marker];
    all.extend(lines);
    contract::cap_summary(all).split_off(1)
}

fn exit_code(code: u64) -> ExitCode {
    match code {
        0 => ExitCode::Green,
        1 => ExitCode::Red,
        2 => ExitCode::Usage,
        3 => ExitCode::Environment,
        4 => ExitCode::Integrity,
        5 => ExitCode::Busy,
        6 => ExitCode::NothingToRead,
        _ => ExitCode::Interrupted,
    }
}

/// Current state or final summary of a run, read back from `runs/`; a run whose process
/// is gone without `.done` is reconciled to `error` / `process-disappeared`.
pub fn status(run_id: &str, json: Option<&Path>) -> Result<ExitCode, Failure> {
    let valid = !run_id.is_empty()
        && run_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        return Err(usage(format!(
            "run id {run_id:?}: letters, digits and '-' only"
        )));
    }
    let home = state::home()?;
    let files = RunFiles::new(&state::runs_dir(&home), run_id);
    let reconciled = state::reconcile(&files)?;
    if reconciled == state::Reconciled::Running {
        let st = state::read_state(&files)
            .map_err(|e| environment(format!("{}: {e}", files.state().display())))?;
        println!(
            "dokimasia gate {run_id}  RUNNING  pid {} since {}",
            st.pid, st.started_at
        );
        println!("verdict  {}", files.verdict().display());
        if let Some(path) = json {
            let now = SystemTime::now();
            let pending = Envelope {
                schema: contract::schema_id(KIND),
                tool_version: TOOL_VERSION.to_string(),
                run_id: run_id.to_string(),
                project: st.project.clone(),
                started_at: st.started_at.clone(),
                ended_at: state::rfc3339_utc(now),
                duration_s: now
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs().saturating_sub(st.started_unix_s))
                    .unwrap_or(0) as f64,
                exit_code: ExitCode::Busy,
                verdict: cli::verdict(ExitCode::Busy),
                reason: Some(format!("running (pid {})", st.pid)),
                result: serde_json::Value::Null,
                cleanup: st.cleanup.clone().unwrap_or(Cleanup {
                    work_dir: st.work_dir.clone(),
                    status: CleanupStatus::None,
                    reason: None,
                    operator_command: None,
                }),
                warnings: Vec::new(),
            };
            contract::write_json_atomic(path, &pending)
                .map_err(|e| environment(format!("{}: {e}", path.display())))?;
        }
        return Ok(ExitCode::Busy);
    }
    let bytes = fs::read(files.verdict())
        .map_err(|e| environment(format!("{}: {e}", files.verdict().display())))?;
    let verdict: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| environment(format!("{}: {e}", files.verdict().display())))?;
    let code = exit_code(verdict["exit_code"].as_u64().unwrap_or(130));
    let mut lines: Vec<String> = match fs::read_to_string(files.summary()) {
        Ok(text) => text.lines().map(str::to_string).collect(),
        Err(_) => vec![
            format!(
                "dokimasia gate {run_id}  ERROR  {}",
                verdict["reason"].as_str().unwrap_or("no summary")
            ),
            format!(
                "cleanup {} {}",
                verdict["cleanup"]["status"].as_str().unwrap_or("none"),
                verdict["cleanup"]["work_dir"].as_str().unwrap_or("")
            ),
            format!("verdict  {}", files.verdict().display()),
        ],
    };
    if reconciled == state::Reconciled::Disappeared {
        lines.insert(
            0,
            format!("run {run_id}: process gone before .done, verdict as last written"),
        );
    }
    lines.truncate(SUMMARY_LINES);
    for line in &lines {
        println!("{line}");
    }
    if let Some(path) = json {
        contract::write_atomic(path, &bytes)
            .map_err(|e| environment(format!("{}: {e}", path.display())))?;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_cwd_must_stay_inside_the_project() {
        assert!(plain_relative("."));
        assert!(plain_relative("desktop/app"));
        assert!(!plain_relative("../elsewhere"));
        assert!(!plain_relative("a/../../b"));
        let absolute = if cfg!(windows) { "C:/x" } else { "/x" };
        assert!(!plain_relative(absolute));
    }

    #[test]
    fn carry_names_are_single_file_names() {
        let with = |paths: &str| {
            crate::config::parse(
                format!("schema = 1\n[gate]\ncarry_git_paths = {paths}\n").as_bytes(),
            )
            .map(|c| carry_names(&c))
            .unwrap()
        };
        assert_eq!(with("[\"weights.json\"]").unwrap(), vec!["weights.json"]);
        for bad in [
            "[\"info/x\"]",
            "[\"info\\\\x\"]",
            "[\"..\"]",
            "[\".hidden\"]",
            "[\"\"]",
        ] {
            assert_eq!(with(bad).unwrap_err().code, ExitCode::Usage, "{bad}");
        }
    }

    fn probe_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let name = format!("probe_child{}", std::env::consts::EXE_SUFFIX);
        exe.ancestors()
            .map(|dir| dir.join("examples").join(&name))
            .find(|probe| probe.is_file())
            .expect("examples/probe_child: run through cargo test")
    }

    fn planned(name: &str, argv: Vec<String>) -> Planned {
        Planned {
            name: name.to_string(),
            kind: StepKind::Gate,
            argv,
            cwd: ".".to_string(),
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn step_past_the_budget_times_out_skips_the_rest_and_is_red() {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let top = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-{nanos:x}-budget",
            std::process::id()
        ));
        let (root, work, runs) = (top.join("source"), top.join("work"), top.join("runs"));
        for dir in [
            &root,
            &work.join("repo"),
            &work.join("logs"),
            &work.join("tmp"),
            &runs,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap();
        assert!(init.success());
        let config = crate::config::parse(b"schema = 1\n").unwrap();
        let project = Project {
            root: root.to_string_lossy().into_owned(),
            id: "budget".to_string(),
            config_md5: String::new(),
        };
        let gated = Gated {
            root: &root,
            config: &config,
            project: &project,
        };
        let source = Source::open(&root).unwrap();
        let files = RunFiles::new(&runs, "20261210T000000-gate-0000");
        let env = EnvPolicy {
            inherit: true,
            ..Default::default()
        };
        let cancel = Cancel::new();
        let ctx = Context {
            gated: &gated,
            source: &source,
            source_top: &root,
            prefix: Path::new(""),
            home: &top,
            files: &files,
            work: &work,
            env: &env,
            cancel: &cancel,
            carry: &[],
            budget: Some(Duration::from_secs(1)),
        };
        let probe = probe_exe().to_string_lossy().into_owned();
        let pidfile = top.join("pids").to_string_lossy().into_owned();
        let steps = [
            planned(
                "slow",
                vec![probe.clone(), "tree".into(), pidfile, "stay".into()],
            ),
            planned("after", vec![probe, "exit".into(), "0".into()]),
        ];
        let mut result = GateResult {
            base: String::new(),
            checkout_head: String::new(),
            lot: LotInfo {
                source: LotSource::None,
                name: None,
                files: 0,
                added: Vec::new(),
                removed: Vec::new(),
            },
            toolchain: Vec::new(),
            steps: Vec::new(),
            failures: Vec::new(),
            baseline: Baseline {
                mode: BaselineMode::None,
                regressions: 0,
                pre_existing: 0,
                unknown: 0,
                not_checked: 0,
                deps_from_lot: false,
                comparison_valid: false,
                reasons: Vec::new(),
            },
            isolation: Isolation {
                work_dir: String::new(),
                source_git_optional_locks: false,
                children_cwd_in_source: 0,
            },
            logs: Vec::new(),
        };

        let started = Instant::now();
        let ran = run_steps(&ctx, &steps, &mut result, &mut Vec::new());
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the slow step was not stopped"
        );
        assert_eq!(ran.code, ExitCode::Red);
        assert!(!ran.complete);
        let statuses: Vec<StepStatus> = result.steps.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [StepStatus::Timeout, StepStatus::Skipped]);
        assert_eq!(result.logs.len(), 1, "{:?}", result.logs);
    }

    #[test]
    fn durations_are_short_and_human() {
        assert_eq!(human(4.2), "4s");
        assert_eq!(human(401.0), "6m41s");
        assert_eq!(human(3720.0), "1h02m");
    }

    #[test]
    fn summary_leaves_room_for_the_marker() {
        let lines: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        let capped = capped_after_marker("marker".into(), lines);
        assert_eq!(capped.len(), SUMMARY_LINES - 1);
        assert!(capped.last().unwrap().contains("more (see --json)"));
    }

    #[test]
    fn git_paths_join_the_project_prefix_with_slashes() {
        assert_eq!(git_path(Path::new(""), "a.txt"), "a.txt");
        assert_eq!(
            git_path(Path::new("sub").join("dir").as_path(), "x/y.txt"),
            "sub/dir/x/y.txt"
        );
    }
}
