use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::admission::{HomeState, Publisher};
use crate::clone::{self, git_path, plain_relative};
use crate::config::{self, Config, Report, md5_hex};
use crate::contract::{
    self, Cleanup, CleanupStatus, Envelope, ExitCode, Failure, Project, SUMMARY_LINES, TOOL_VERSION,
};
use crate::gate_memory::{
    self, Availability, Check, MemoryCheck, PLAN_VERSION, PlanIdentity, PlanStep, Quality,
    ResourceReport, ToolProbe, mib,
};
use crate::gate_monitor::{Monitor, Subject, Workload};
use crate::git_source::Source;
use crate::lot::{self, FileState, LotManifest};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Run, Spec};
use crate::selected_run::FILES;
use crate::state::{self, LogKind, RunFiles, RunState};
use crate::temp::{self, WorkDir};
use crate::{admission, cli, doctor, resources, user_config};

pub use crate::admission::{AdmissionReport, RefusalCode};
pub use crate::clone::{LotRequest, LotSource, ToolchainCheck};

mod attribution;
mod wave;

pub const KIND: &str = "gate";

const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const CAPTURE_LIMIT: usize = 64 * 1024;
const FAILURES_SHOWN: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum BaselineMode {
    RerunFailing,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LotInfo {
    pub source: LotSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub files: usize,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Prepare,
    Install,
    Gate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Pass,
    Fail,
    Timeout,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    /// Set for a step that shares its group with at least one other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_group: Option<String>,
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

/// What a running gate keeps in its state file, rewritten at each change of step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub steps: Vec<Step>,
    pub current: Option<Started>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_steps: Option<Vec<Started>>,
    /// `timeout_min`, in seconds.
    pub timeout_s: Option<u64>,
    /// Unix second at which it runs out; unset until the installs and steps start.
    pub deadline_unix_s: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    pub name: String,
    pub unix_s: u64,
}

/// Where a run still alive stands.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct GateRunning {
    pub steps: Vec<Step>,
    pub current: Option<CurrentStep>,
    /// Every step running at once, in plan order; there only for a run with a group of
    /// several steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_steps: Option<Vec<CurrentStep>>,
    /// Seconds left of `timeout_min`, which the installs, steps and reruns share.
    pub budget_left_s: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CurrentStep {
    pub name: String,
    pub elapsed_s: u64,
}

/// The `gate` envelope. `progress` is there for a run still alive, whose `result` is null.
#[derive(Serialize, JsonSchema)]
pub struct GateEnvelope<R> {
    #[serde(flatten)]
    pub envelope: Envelope<R>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<GateRunning>,
    /// What the tree of the gate has cost: its final figures, or those of the last sample of
    /// a run still alive. Absent where nothing was sampled; where memory is not counted, a
    /// run that was admitted carries it with `availability` `unsupported`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceReport>,
    /// There for a run that admission refused or compared under a budget, and for one still
    /// alive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<AdmissionReport>,
}

impl Progress {
    fn at(&self, now_unix_s: u64) -> GateRunning {
        let running = |c: &Started| CurrentStep {
            name: c.name.clone(),
            elapsed_s: now_unix_s.saturating_sub(c.unix_s),
        };
        GateRunning {
            steps: self.steps.clone(),
            current: self.current.as_ref().map(running),
            current_steps: self
                .current_steps
                .as_ref()
                .map(|all| all.iter().map(running).collect()),
            budget_left_s: self
                .deadline_unix_s
                .map(|d| d.saturating_sub(now_unix_s))
                .or(self.timeout_s),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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
    /// Where a replay step publishes its result document, before `{work}` is substituted.
    document: Option<String>,
    rerun_on_base: bool,
    /// Once planned, set only when the step shares its wave with another one.
    parallel_group: Option<String>,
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

/// `groups_run` says whether steps of one wave can run at the same time here.
fn plan(config: &Config, groups_run: bool) -> Result<Vec<Planned>, Failure> {
    if !config.has_gate_step() {
        return Err(usage(config::NO_GATE_STEP));
    }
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
            document: None,
            rerun_on_base: false,
            parallel_group: None,
        });
    let mut planned: Vec<Planned> = installs.collect();
    if let Some(gate) = &config.gate {
        for s in &gate.steps {
            let document = match s.report {
                Report::CiReplayJson => Some(document_path(s)?),
                Report::ExitCode | Report::BunLog => None,
            };
            planned.push(Planned {
                name: s.name.clone(),
                kind: StepKind::Gate,
                argv: s.argv.clone(),
                cwd: s.cwd.clone(),
                env: s.env.clone(),
                // Rerunning a replay step would find its document already published.
                rerun_on_base: s.rerun_on_base && document.is_none(),
                document,
                parallel_group: s.parallel_group.clone(),
            });
        }
        let rerun = &gate.rerun_argv;
        if planned.iter().any(|p| p.document.is_some())
            && !rerun.is_empty()
            && !rerun.iter().skip(1).any(|a| a == FILES)
        {
            return Err(usage(format!(
                "gate.rerun_argv: needs a program and a {FILES} argument"
            )));
        }
    }
    for p in &planned {
        if !plain_relative(&p.cwd) {
            return Err(usage(format!(
                "step {:?}: cwd {:?} must be a relative path inside the project",
                p.name, p.cwd
            )));
        }
    }
    for wave in waves(&planned) {
        let members = &mut planned[wave];
        if let [alone] = members {
            alone.parallel_group = None;
            continue;
        }
        let mut reports = HashMap::new();
        for member in members.iter() {
            if let Some(document) = &member.document
                && let Some(other) = reports.insert(report_key(document), &member.name)
            {
                return Err(usage(format!(
                    "steps {other:?} and {:?} run together and write the same report {document:?}",
                    member.name
                )));
            }
        }
        if !groups_run {
            return Err(usage(format!(
                "parallel_group {:?}: the steps of a group run at the same time on Windows only",
                members[0].parallel_group.as_deref().unwrap_or_default()
            )));
        }
    }
    Ok(planned)
}

/// The contiguous ranges of the plan that run together, in plan order.
fn waves(planned: &[Planned]) -> Vec<Range<usize>> {
    let mut end = 0;
    planned
        .chunk_by(|a, b| a.parallel_group.is_some() && a.parallel_group == b.parallel_group)
        .map(|wave| {
            let start = end;
            end += wave.len();
            start..end
        })
        .collect()
}

/// The identity of the plan `config` describes, under which its memory cost is learned.
pub fn plan_identity(config: &Config, baseline: BaselineMode) -> Result<PlanIdentity, Failure> {
    Ok(identity_of(config, &plan(config, cfg!(windows))?, baseline))
}

fn identity_of(config: &Config, planned: &[Planned], baseline: BaselineMode) -> PlanIdentity {
    let gate = config.gate.as_ref();
    // The gate steps of a plan are those of the config, in the same order.
    let mut reports = gate.iter().flat_map(|g| &g.steps).map(|s| s.report);
    let mut step = |p: &Planned| PlanStep {
        kind: p.kind,
        argv: p.argv.clone(),
        cwd: p.cwd.clone(),
        env: p.env.clone(),
        document: p.document.clone(),
        report: match p.kind {
            StepKind::Gate => reports.next(),
            StepKind::Prepare | StepKind::Install => None,
        },
        rerun_on_base: p.rerun_on_base,
    };
    let names = |names: &[String]| {
        let mut names = names.to_vec();
        names.sort();
        names.dedup();
        names
    };
    PlanIdentity {
        version: PLAN_VERSION,
        platform: std::env::consts::OS,
        waves: waves(planned)
            .into_iter()
            .map(|wave| planned[wave].iter().map(&mut step).collect())
            .collect(),
        env_set: config
            .env
            .set
            .iter()
            .filter(|(key, _)| !runner::reserved(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        purge_prefixes: names(&config.env.purge_prefixes),
        purge_exact: names(&config.env.purge_exact),
        toolchain: config
            .toolchain
            .iter()
            .map(|t| ToolProbe {
                probe: t.probe.clone(),
                equals_file: t.equals_file.clone(),
                matches: t.matches.clone(),
            })
            .collect(),
        carry_git_paths: gate.map(|g| g.carry_git_paths.clone()).unwrap_or_default(),
        rerun_argv: gate.map(|g| g.rerun_argv.clone()).unwrap_or_default(),
        timeout_min: gate.and_then(|g| g.timeout_min),
        baseline,
    }
}

/// Equal for two report paths that name one file; `document_path` let no `..` through.
/// Windows ignores case, and the dots and spaces a name ends in.
fn report_key(document: &str) -> String {
    let components: Vec<String> = Path::new(document)
        .components()
        .map(|component| {
            let name = component.as_os_str().to_string_lossy();
            if cfg!(windows) {
                name.trim_end_matches(['.', ' ']).to_lowercase()
            } else {
                name.into_owned()
            }
        })
        .collect();
    components.join("/")
}

/// The path after `--json`, which must be a new one of this run: under `{work}`.
fn document_path(step: &config::Step) -> Result<String, Failure> {
    let path = step
        .argv
        .iter()
        .position(|a| a == "--json")
        .and_then(|at| step.argv.get(at + 1))
        .ok_or_else(|| {
            usage(format!(
                "step {:?}: report = \"ci-replay-json\" needs --json <path> in its argv",
                step.name
            ))
        })?;
    let under_work = path
        .strip_prefix("{work}")
        .and_then(|rest| rest.strip_prefix(['/', '\\']))
        .is_some_and(plain_relative);
    if under_work {
        Ok(path.clone())
    } else {
        Err(usage(format!(
            "step {:?}: the --json path {path:?} must be under {{work}}",
            step.name
        )))
    }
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

/// `--json` under a checkout, or under its git dir, is refused: nothing is written there,
/// not even the result. The caller must then not write a failure envelope either. The
/// checkouts are the repositories holding `cwd` and the config above it; outside any
/// repository there is no source to protect.
pub fn refuse_json_in_source(cwd: &Path, json: &Path) -> Result<(), Failure> {
    let target = temp::resolved_write_target(&cwd.join(json));
    let config = config::discover(cwd).ok();
    let clients = [Some(cwd), config.as_deref().and_then(Path::parent)];
    for dir in clients
        .into_iter()
        .flatten()
        .flat_map(state::protected_dirs)
    {
        if target.starts_with(&dir) {
            return Err(usage(format!(
                "--json {}: inside the source {}, where dokimasia writes nothing",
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

/// Whether `--work` can be adopted.
fn check_work(dir: &Path, source_top: &Path) -> Result<(), Failure> {
    temp::check_adoptable(dir, Some(source_top))?;
    if fs::symlink_metadata(dir.join("repo")).is_ok() {
        return Err(usage(format!(
            "--work {}: repo already exists in it",
            dir.display()
        )));
    }
    Ok(())
}

/// Whether every planned phase ran to its end: only then is the measured peak that of the
/// whole plan. A red step that ended by itself counts as run.
fn workload(outcome: &Result<ExitCode, Failure>, result: &GateResult) -> Workload {
    let partial = |why: &str| Workload::Partial(why.to_string());
    match outcome {
        Err(failure) => return partial(&failure.reason),
        Ok(ExitCode::Green | ExitCode::Red) => {}
        Ok(code) => return partial(&format!("the steps ended with exit {}", code.code())),
    }
    let cut = |status| matches!(status, StepStatus::Timeout | StepStatus::Skipped);
    if result.steps.iter().any(|step| cut(step.status)) {
        return partial("a step timed out or did not run");
    }
    let unfinished = [attribution::SPENT, attribution::INTERRUPTED];
    let reasons = &result.baseline.reasons;
    match reasons
        .iter()
        .find(|why| unfinished.contains(&why.as_str()))
    {
        Some(why) => partial(why),
        None => Workload::Complete,
    }
}

/// `None` where admission has nothing to say of the run.
fn admission_report(
    reason_code: Option<RefusalCode>,
    memory: Option<MemoryCheck>,
) -> Option<AdmissionReport> {
    (reason_code.is_some() || memory.is_some()).then_some(AdmissionReport {
        reason_code,
        repository: None,
        memory,
    })
}

/// The report a person is shown: one without a counter has no figure to show.
fn shown(resources: Option<&ResourceReport>) -> Option<&ResourceReport> {
    resources.filter(|report| report.availability != Availability::Unsupported)
}

/// One line of the committed memory of a gate's tree.
fn memory_line(resources: &ResourceReport) -> String {
    let mut line = format!(
        "committed memory  peak {}",
        mib(resources.peak_memory_bytes)
    );
    if let Some(estimate) = resources.estimate_bytes {
        line.push_str(&format!("  reserved {}", mib(Some(estimate))));
        if let Some(over) = resources.over_estimate_bytes.filter(|over| *over > 0) {
            line.push_str(&format!("  over by {}", mib(Some(over))));
        }
    }
    if let (Some(user), Some(kernel)) = (resources.cpu_user_s, resources.cpu_kernel_s) {
        line.push_str(&format!(
            "  cpu {} user {} kernel",
            human(user),
            human(kernel)
        ));
    }
    if let Some(age) = resources.sample_age_ms {
        line.push_str(&format!("  sample {} old", human(age as f64 / 1000.0)));
    }
    if resources.stale {
        line.push_str("  STALE");
    }
    line
}

/// What the user should be told about a gate admitted under a memory budget.
fn memory_notice(check: &MemoryCheck) -> Option<String> {
    let notice = if check.budget_check == Check::SkippedFirstProject {
        "first measurement of this project, nothing was compared"
    } else if check.estimate_quality == Quality::InheritedUnqualified {
        "this plan was never measured, the project's highest peak was reserved"
    } else {
        return None;
    };
    Some(format!("memory budget: {notice}"))
}

/// Samples before it announces: whoever reads the place then finds its sample.
/// `before_publishing` runs between the first sample and its publication.
fn announce_sampled(
    admission: &mut admission::Admission,
    home: &Path,
    subject: Subject,
    before_publishing: impl FnOnce(),
) -> Result<Option<Monitor>, Failure> {
    let run_id = admission.run_id().to_string();
    let monitor =
        cfg!(windows).then(|| Monitor::start_probed(home, &run_id, subject, before_publishing));
    admission.announce()?;
    Ok(monitor)
}

pub fn run(
    gated: Gated,
    cwd: &Path,
    request: Request,
    json: Option<&Path>,
    started: (SystemTime, Instant),
    cancel: &Cancel,
    // What the memory budget was compared with, for the envelope of a gate never admitted.
    refused: &mut Option<AdmissionReport>,
) -> Result<ExitCode, Failure> {
    let planned = plan(gated.config, cfg!(windows))?;
    let carry = carry_names(gated.config)?;
    let home = state::home()?;
    state::refuse_home_in_source(&home, &[cwd, gated.root])?;
    let user = user_config::load(&home)?
        .map(|loaded| loaded.config)
        .unwrap_or_default();
    let places = user.places();
    let budget_percent = user.memory_budget_percent();
    let provider = user
        .scratch
        .and_then(|scratch| scratch.provider(Some(gated.root)));
    let source = Source::open(gated.root)?;
    let source_top = canonical(source.root());
    let prefix = lot::project_prefix(&source, gated.root)?;
    let checkout_head = source.rev_parse("HEAD")?;
    let base = source.rev_parse(request.base.as_deref().unwrap_or("HEAD"))?;
    let (lot_source, manifest) = clone::resolve_lot(
        gated.root,
        &gated.project.id,
        &source,
        &home,
        cwd,
        &request.lot,
    )?;
    let planned_root = match &request.work {
        Some(dir) => {
            // A folder another gate holds is refused as busy by the admission, not as used.
            // The check after the admission is the one that decides.
            if admission::held_by(&home, dir).is_none() {
                check_work(dir, &source_top)?;
            }
            dir.clone()
        }
        None => state::work_root(&home),
    };
    if state::inside_source(&planned_root, &source_top) {
        return Err(usage(format!(
            "work directory {} is inside the source checkout",
            planned_root.display()
        )));
    }
    refuse_metacharacters(&planned_root)?;

    let common_dir = source.git_common_dir()?;
    let output = json.map(|path| cwd.join(path));
    let fingerprint = identity_of(gated.config, &planned, request.baseline).fingerprint();
    let memory = admission::MemoryDemand {
        budget_percent,
        project_id: &gated.project.id,
        project_root: gated.root,
        plan: &fingerprint,
        physical: &resources::physical_memory,
        checked: RefCell::new(None),
    };
    let claims = admission::Claims {
        work: request.work.as_deref(),
        work_root: (request.work.is_none() && provider.is_none()).then_some(&planned_root),
        output: output.as_deref(),
        memory: Some(&memory),
        refused: Cell::new(None),
    };
    let mut admission = admission::admit(
        &home,
        &common_dir,
        &claims,
        places,
        request.wait,
        cancel,
        &mut || state::new_run_id(KIND, started.0),
    )
    .inspect_err(|_| *refused = admission_report(claims.refused.get(), memory.checked.take()))?;
    // The folder was looked at before it was reserved.
    if let Some(dir) = &request.work {
        check_work(dir, &source_top)?;
    }
    let run_id = admission.run_id().to_string();
    let files = RunFiles::new(&state::runs_dir(&home), &run_id);
    let mut run_state =
        RunState::for_current_process(&run_id, KIND, gated.project.clone(), started.0);
    state::write_state(&files, &run_state)
        .map_err(|e| environment(format!("cannot write run state: {e}")))?;
    let subject = Subject {
        project_id: gated.project.id.clone(),
        root: gate_memory::root_key(gated.root),
        plan: fingerprint.clone(),
    };
    let monitor = announce_sampled(&mut admission, &home, subject, || {})?;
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
    let checked = memory.checked.take();
    warnings.extend(checked.as_ref().and_then(memory_notice));

    let env = doctor::env_policy(&gated.config.env);
    let work = match &request.work {
        Some(dir) => WorkDir::adopt(dir, Some(&source_top), &files, &mut run_state),
        None if provider.is_none() => {
            WorkDir::obtain_reserved(&planned_root, &run_id, Some(&source_top))
                .and_then(|found| found.start(&files, &mut run_state))
        }
        None => WorkDir::obtain(
            provider.as_ref(),
            &planned_root,
            PROVIDER_TIMEOUT,
            Some(&source_top),
            &files,
            &mut run_state,
            cancel,
        )
        .and_then(|mut found| {
            if let Err(failure) = admission.claim_work(&mut found, cancel) {
                found.leave(&files, &mut run_state);
                return Err(failure);
            }
            found.start(&files, &mut run_state)
        }),
    };
    let mut measured = Workload::NotStarted;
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
                grouped: planned.iter().any(|p| p.parallel_group.is_some()),
                budget: gated
                    .config
                    .gate
                    .as_ref()
                    .and_then(|g| g.timeout_min)
                    .map(|m| Duration::from_secs(u64::from(m) * 60)),
                deadline_unix_s: Cell::new(None),
                log_room: Cell::new(attribution::LOG_TOTAL_LIMIT),
            };
            let mut logs_only_in_work = false;
            let outcome = refuse_metacharacters(work.path()).and_then(|()| {
                execute(
                    &context,
                    manifest.as_ref(),
                    &planned,
                    &mut result,
                    &mut warnings,
                    &mut logs_only_in_work,
                )
            });
            measured = workload(&outcome, &result);
            let cleanup = if request.keep || logs_only_in_work {
                work.keep()
            } else {
                work.finish()
            };
            match outcome {
                Ok(code) => (code, None, cleanup),
                Err(failure) => (failure.code, Some(failure.reason), cleanup),
            }
        }
    };
    let code = if cancel.is_cancelled() {
        ExitCode::Interrupted
    } else {
        code
    };
    // Read after the cleanup: an interrupt met there cuts the run short too.
    if code == ExitCode::Interrupted && measured != Workload::NotStarted {
        measured = Workload::Partial("interrupted".to_string());
    }
    // After the cleanup, whose processes are part of the tree, and while the place is held.
    let (notice, resources) = monitor
        .map(|monitor| monitor.finish(measured))
        .unwrap_or_default();
    warnings.extend(notice);
    admission.finished();
    let (estimate_bytes, quality) = admission.estimate();
    let resources = resources
        .or_else(ResourceReport::uncounted)
        .map(|report| report.against(estimate_bytes, quality));

    let report = admission_report(admission.refused(), checked);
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
    let envelope = GateEnvelope {
        envelope,
        progress: None,
        resources,
        admission: report,
    };
    state::write_verdict(&files, &envelope)
        .map_err(|e| environment(format!("cannot write the verdict: {e}")))?;
    let lines = capped_after_marker(
        marker,
        summary(&envelope.envelope, envelope.resources.as_ref(), &files),
    );
    let mut text = lines.join("\n");
    text.push('\n');
    let summary_written = contract::write_atomic(&files.summary(), text.as_bytes());
    let json_written =
        json.map(|path| admission::publish_json(path, Publisher::Gate(&admission), &envelope));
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
    /// The plan has a group of several steps.
    grouped: bool,
    /// Time left to the installs and steps together, from `gate.timeout_min`.
    budget: Option<Duration>,
    /// End of that budget, once the installs and steps have started.
    deadline_unix_s: Cell<Option<u64>>,
    /// Bytes of red leaf logs that may still be copied under `runs/`.
    log_room: Cell<u64>,
}

impl Context<'_> {
    fn repo(&self) -> PathBuf {
        self.work.join("repo")
    }

    fn clone_project(&self) -> PathBuf {
        self.repo().join(self.prefix)
    }

    fn confine(&self, cwd: &Path) -> Result<(), String> {
        clone::confine(&self.clone_project(), cwd)
    }

    fn logs(&self) -> PathBuf {
        self.work.join("logs")
    }

    fn tmp(&self) -> PathBuf {
        self.work.join("tmp")
    }

    /// The project environment, then TEMP, TMP and TMPDIR inside the work directory; a later
    /// `set` entry overrides an earlier one.
    fn child_env(&self) -> EnvPolicy {
        let mut env = self.env.clone();
        env.set.extend(clone::tmp_vars(&self.tmp()));
        env
    }

    /// Git in the work directory, never in the source checkout.
    fn git(&self, args: &[OsString]) -> Result<(), Failure> {
        clone::git(self.work, &self.tmp(), args, CAPTURE_LIMIT, self.cancel).map(|_| ())
    }

    fn git_in_repo(&self, args: &[&str], paths: &[String]) -> Result<(), Failure> {
        let mut argv: Vec<OsString> = vec!["-C".into(), self.repo().into_os_string()];
        argv.extend(args.iter().map(OsString::from));
        argv.push("--".into());
        argv.extend(paths.iter().map(OsString::from));
        self.git(&argv)
    }

    fn record_progress(&self, steps: &[Step], current: Option<&str>) -> Result<(), Failure> {
        let current = current.map(|name| Started {
            name: name.to_string(),
            unix_s: unix_now(),
        });
        self.record_running(steps, current.into_iter().collect())
    }

    /// `record_progress` for steps that started earlier, in plan order.
    fn record_running(&self, steps: &[Step], running: Vec<Started>) -> Result<(), Failure> {
        let failed = |e: std::io::Error| environment(format!("cannot write run state: {e}"));
        let mut recorded = state::read_state(self.files).map_err(failed)?;
        recorded.progress = Some(Progress {
            steps: steps.to_vec(),
            current: running.first().cloned(),
            current_steps: self.grouped.then_some(running),
            timeout_s: self.budget.map(|b| b.as_secs()),
            deadline_unix_s: self.deadline_unix_s.get(),
        });
        state::write_state(self.files, &recorded).map_err(failed)
    }
}

/// Everything between the work directory and the verdict. `Ok` is a run whose steps decide it;
/// `Err` is one that could not go on (integrity, environment, interruption).
/// `logs_only_in_work` is set, in both cases, when a log exists only in the work directory.
fn execute(
    ctx: &Context,
    manifest: Option<&LotManifest>,
    planned: &[Planned],
    result: &mut GateResult,
    warnings: &mut Vec<String>,
    logs_only_in_work: &mut bool,
) -> Result<ExitCode, Failure> {
    let started = Instant::now();
    ctx.record_progress(&result.steps, Some("clone+overlay"))?;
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
        parallel_group: None,
    });
    prepared?;
    ctx.record_progress(&result.steps, Some("toolchain"))?;
    check_toolchain(ctx, result)?;
    let mut ran = run_steps(ctx, planned, result, warnings);
    *logs_only_in_work = ran.logs_only_in_work;
    if let Some(failure) = ran.broken.take() {
        return Err(failure);
    }
    if ran.complete {
        harvest(ctx, warnings);
    }
    let code = ran.code;
    attribution::attribute(ctx, manifest, ran, result)?;
    Ok(code)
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

fn check_toolchain(ctx: &Context, result: &mut GateResult) -> Result<(), Failure> {
    clone::check_toolchain(
        &ctx.gated.config.toolchain,
        &ctx.clone_project(),
        &ctx.child_env(),
        ctx.cancel,
        &mut result.toolchain,
    )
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
    replays: Vec<attribution::Replayed>,
    /// Red steps that ask to be rerun on the base: their index in `result.steps` and command.
    red_on_lot: Vec<(usize, Spec)>,
    /// End of the `timeout_min` budget, which the reruns share.
    deadline: Option<Instant>,
    /// The gate could not go on: no step started after it.
    broken: Option<Failure>,
    /// Steps ran at the same time: what the clone holds cannot be told apart step by step.
    concurrent: bool,
}

/// What the steps ended so far mean for the run.
#[derive(Default)]
struct Ended {
    /// Why no further step starts.
    stopped: Option<&'static str>,
    interrupted: bool,
    spawn_failed: bool,
    escaped: bool,
    logs_only_in_work: bool,
    replays: Vec<attribution::Replayed>,
    red_on_lot: Vec<(usize, Spec)>,
    concurrent: bool,
}

/// The command of a step, and what the gate reads once it has ended.
struct Launch<'a> {
    planned: &'a Planned,
    step: Step,
    spec: Spec,
    log_kind: LogKind,
    log: PathBuf,
    document: Option<PathBuf>,
    /// The document was there before the step.
    existed: bool,
    /// The step as published when its command ended. Its report is read once, so what was
    /// published does not change afterwards.
    published: Option<Finished>,
}

fn unrun_step(ctx: &Context, p: &Planned, work: &str) -> Step {
    Step {
        name: p.name.clone(),
        kind: p.kind,
        argv: p.argv.iter().map(|a| substitute(a, work)).collect(),
        cwd: ctx
            .clone_project()
            .join(&p.cwd)
            .to_string_lossy()
            .into_owned(),
        exit: None,
        status: StepStatus::Skipped,
        duration_s: 0.0,
        note: None,
        parallel_group: p.parallel_group.clone(),
    }
}

fn launch_of<'a>(
    ctx: &Context,
    p: &'a Planned,
    work: &str,
    step: Step,
    mut env: EnvPolicy,
    timeout: Option<Duration>,
    result: &mut GateResult,
) -> Launch<'a> {
    let cwd = ctx.clone_project().join(&p.cwd);
    if state::inside_source(&cwd, ctx.source_top) {
        result.isolation.children_cwd_in_source += 1;
    }
    for (key, value) in &p.env {
        env.set.push((key.into(), substitute(value, work).into()));
    }
    let log_kind = match p.kind {
        StepKind::Install => LogKind::Install,
        _ => LogKind::Step,
    };
    let log = ctx
        .logs()
        .join(format!("{}.log", state::file_id(log_kind, &p.name)));
    let spec = Spec {
        argv: step.argv.iter().map(OsString::from).collect(),
        cwd,
        env,
        timeout,
        output: Output::Log(log.clone()),
    };
    let document = p
        .document
        .as_ref()
        .map(|d| PathBuf::from(substitute(d, work)));
    // Left there by an earlier run of an adopted work directory, it says nothing of this one.
    let existed = document
        .as_ref()
        .is_some_and(|d| fs::symlink_metadata(d).is_ok());
    Launch {
        planned: p,
        step,
        spec,
        log_kind,
        log,
        document,
        existed,
        published: None,
    }
}

/// What the end of its command says of a step, before its report is read. `stopped_by_gate`
/// says why the gate itself ended commands, which is not an interruption of the user.
fn ended_step(mut step: Step, run: &Run, stopped_by_gate: Option<&str>) -> Step {
    step.duration_s = run.duration.as_secs_f64();
    match &run.outcome {
        Outcome::Exited { code } => {
            step.exit = Some(*code);
            step.status = if *code == 0 {
                StepStatus::Pass
            } else {
                StepStatus::Fail
            };
        }
        Outcome::TimedOut => {
            step.status = StepStatus::Timeout;
            step.note = Some("gate timeout_min reached".to_string());
        }
        Outcome::Interrupted => {
            step.status = StepStatus::Fail;
            step.note = Some(match stopped_by_gate {
                Some(why) => format!("stopped: {why}"),
                None => "interrupted".to_string(),
            });
        }
        Outcome::SpawnFailed { reason } => {
            step.status = StepStatus::Fail;
            step.note = Some(reason.clone());
        }
    }
    if let (Some(note), Some(left)) = (&mut step.note, &run.cleanup_error) {
        note.push_str("; ");
        note.push_str(left);
    }
    if run.log_truncated {
        step.note
            .get_or_insert_with(|| format!("log truncated at {} bytes", runner::LOG_LIMIT));
    }
    step
}

struct Finished {
    step: Step,
    report: Option<attribution::Report>,
}

fn finish(ctx: &Context, launch: &Launch, run: &Run, stopped_by_gate: Option<&str>) -> Finished {
    let mut step = ended_step(launch.step.clone(), run, stopped_by_gate);
    let report = launch.document.as_ref().and_then(|document| {
        attribution::read_report(ctx.work, &mut step, document, launch.existed)
    });
    Finished { step, report }
}

fn settle(
    ctx: &Context,
    mut launch: Launch,
    run: Run,
    stopped_by_gate: Option<&str>,
    result: &mut GateResult,
    warnings: &mut Vec<String>,
    ended: &mut Ended,
) {
    let p = launch.planned;
    let stopped_by_gate = stopped_by_gate.filter(|_| !ctx.cancel.is_cancelled());
    match run.outcome {
        Outcome::TimedOut => ended.stopped = Some("gate timeout_min reached"),
        Outcome::Interrupted if stopped_by_gate.is_none() => {
            ended.interrupted = true;
            ended.stopped = Some("interrupted");
        }
        Outcome::SpawnFailed { .. } => ended.spawn_failed = true,
        _ => {}
    }
    let published = launch.published.take();
    let Finished { step, report } =
        published.unwrap_or_else(|| finish(ctx, &launch, &run, stopped_by_gate));
    if let Some(report) = report {
        ended.replays.extend(attribution::keep_report(
            ctx,
            &step,
            report,
            result,
            warnings,
            &mut ended.logs_only_in_work,
        ));
    }
    if step.status != StepStatus::Pass {
        if p.kind == StepKind::Install && ended.stopped.is_none() {
            ended.stopped = Some("an install failed");
        }
        // A command that never started wrote no log: a file the system kept is not one.
        if run.pid.is_some() {
            keep_step_log(
                ctx,
                &p.name,
                launch.log_kind,
                &launch.log,
                result,
                warnings,
                ended,
            );
        }
    }
    // Only a step that ended red by itself can be red on the base for the same reason.
    if p.rerun_on_base && step.exit.is_some_and(|code| code != 0) {
        ended.red_on_lot.push((result.steps.len(), launch.spec));
    }
    result.steps.push(step);
}

fn keep_step_log(
    ctx: &Context,
    name: &str,
    kind: LogKind,
    log: &Path,
    result: &mut GateResult,
    warnings: &mut Vec<String>,
    ended: &mut Ended,
) {
    let kept = ctx.files.log(kind, name);
    if !log.is_file() {
        return;
    }
    match fs::copy(log, &kept) {
        Ok(_) => result.logs.push(kept.to_string_lossy().into_owned()),
        Err(e) => {
            ended.logs_only_in_work = true;
            warnings.push(format!(
                "log of {name:?} not copied to {} ({e}); it stays at {} in the kept work directory",
                kept.display(),
                log.display()
            ));
        }
    }
}

fn settle_panicked(
    ctx: &Context,
    launch: Launch,
    result: &mut GateResult,
    warnings: &mut Vec<String>,
    ended: &mut Ended,
) {
    let mut step = launch.step;
    step.status = StepStatus::Fail;
    step.note = Some("its worker panicked".to_string());
    let (name, kind) = (&launch.planned.name, launch.log_kind);
    keep_step_log(ctx, name, kind, &launch.log, result, warnings, ended);
    result.steps.push(step);
}

fn run_steps(
    ctx: &Context,
    planned: &[Planned],
    result: &mut GateResult,
    warnings: &mut Vec<String>,
) -> StepsRun {
    let work = ctx.work.to_string_lossy().into_owned();
    let deadline = ctx.budget.map(|budget| Instant::now() + budget);
    ctx.deadline_unix_s
        .set(ctx.budget.map(|budget| unix_now() + budget.as_secs()));
    let mut ended = Ended::default();
    let mut broken = None;
    for wave in waves(planned) {
        let members = &planned[wave];
        if ended.stopped.is_none() && ctx.cancel.is_cancelled() {
            ended.interrupted = true;
            ended.stopped = Some("interrupted");
        }
        let [p] = members else {
            let execute = |spec: &Spec, stop: &Cancel| runner::run_until(spec, stop, deadline);
            let failure = run_group(
                ctx, members, deadline, result, warnings, &mut ended, execute,
            );
            broken = broken.or(failure);
            continue;
        };
        let mut step = unrun_step(ctx, p, &work);
        if let Some(why) = ended.stopped {
            step.note = Some(why.to_string());
            result.steps.push(step);
            continue;
        }
        if let Err(why) = ctx.confine(&ctx.clone_project().join(&p.cwd)) {
            step.status = StepStatus::Fail;
            step.note = Some(why);
            ended.escaped = true;
            ended.stopped = Some("a step cwd left the project");
            result.steps.push(step);
            continue;
        }
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let env = ctx.child_env();
        let launch = launch_of(ctx, p, &work, step, env, remaining, result);
        if let Err(failure) = ctx.record_progress(&result.steps, Some(&p.name)) {
            let mut step = launch.step;
            step.note = Some(failure.reason.clone());
            broken = Some(failure);
            ended.stopped = Some("progress not recorded");
            result.steps.push(step);
            continue;
        }
        let run = runner::run(&launch.spec, ctx.cancel);
        settle(ctx, launch, run, None, result, warnings, &mut ended);
    }
    let broken = broken.or(ctx.record_progress(&result.steps, None).err());
    let failed = result
        .steps
        .iter()
        .any(|s| matches!(s.status, StepStatus::Fail | StepStatus::Timeout));
    let code = if ended.interrupted {
        ExitCode::Interrupted
    } else if ended.escaped {
        ExitCode::Integrity
    } else if ended.spawn_failed {
        ExitCode::Environment
    } else if failed {
        ExitCode::Red
    } else {
        ExitCode::Green
    };
    StepsRun {
        code,
        complete: ended.stopped.is_none(),
        logs_only_in_work: ended.logs_only_in_work,
        replays: ended.replays,
        red_on_lot: ended.red_on_lot,
        deadline,
        broken,
        concurrent: ended.concurrent,
    }
}

/// Creates the temporary folder of one step of a group. An entry already there, or a `tmp`
/// that is a link, is refused: either would let the step write out of the work directory.
fn new_temp(tmp: &Path, step: &str) -> Result<PathBuf, Failure> {
    let dir = tmp.join(state::file_id(LogKind::Step, step));
    let refused = |why: String| environment(format!("{}: {why}", dir.display()));
    let parent = fs::symlink_metadata(tmp).map_err(|e| refused(e.to_string()))?;
    if temp::is_link(&parent) {
        return Err(refused(format!("{} is a link or junction", tmp.display())));
    }
    fs::create_dir(&dir).map_err(|e| refused(e.to_string()))?;
    Ok(dir)
}

/// Runs the steps of one group at the same time and records them in the order of the plan.
/// Returns the failure that made the gate stop them, if one did.
fn run_group(
    ctx: &Context,
    members: &[Planned],
    deadline: Option<Instant>,
    result: &mut GateResult,
    warnings: &mut Vec<String>,
    ended: &mut Ended,
    execute: impl Fn(&Spec, &Cancel) -> Run + Sync,
) -> Option<Failure> {
    let work = ctx.work.to_string_lossy().into_owned();
    let mut steps: Vec<Step> = members.iter().map(|p| unrun_step(ctx, p, &work)).collect();
    let mut skip = |mut steps: Vec<Step>, why: &str| {
        for step in &mut steps {
            if step.status == StepStatus::Skipped {
                step.note = Some(why.to_string());
            }
        }
        result.steps.append(&mut steps);
    };
    if let Some(why) = ended.stopped {
        skip(steps, why);
        return None;
    }
    // The group is checked whole: none of it starts unless all of it can.
    let mut escapes = false;
    for (step, p) in steps.iter_mut().zip(members) {
        if let Err(why) = ctx.confine(&ctx.clone_project().join(&p.cwd)) {
            step.status = StepStatus::Fail;
            step.note = Some(why);
            escapes = true;
        }
    }
    if escapes {
        ended.escaped = true;
        ended.stopped = Some("a step cwd left the project");
        skip(steps, "a step cwd left the project");
        return None;
    }
    if deadline.is_some_and(|at| Instant::now() >= at) {
        // One of them carries the red.
        steps[0].status = StepStatus::Timeout;
        steps[0].note = Some("gate timeout_min reached".to_string());
        ended.stopped = Some("gate timeout_min reached");
        skip(steps, "gate timeout_min reached");
        return None;
    }
    let mut temps = Vec::with_capacity(members.len());
    for p in members {
        match new_temp(&ctx.tmp(), &p.name) {
            Ok(dir) => temps.push(dir),
            Err(failure) => {
                ended.stopped = Some("no temporary directory for a step");
                skip(steps, &failure.reason);
                return Some(failure);
            }
        }
    }
    let mut launches = Vec::with_capacity(members.len());
    for ((p, step), temp) in members.iter().zip(steps).zip(&temps) {
        let mut env = ctx.child_env();
        env.set.extend(clone::tmp_vars(temp));
        launches.push(launch_of(ctx, p, &work, step, env, None, result));
    }
    let specs: Vec<Spec> = launches.iter().map(|l| l.spec.clone()).collect();
    let mut since = vec![None; members.len()];
    let wave = wave::run_wave(&specs, ctx.cancel, execute, |active, known| {
        let running = active
            .iter()
            .map(|&at| Started {
                name: members[at].name.clone(),
                unix_s: *since[at].get_or_insert_with(unix_now),
            })
            .collect();
        let mut steps = result.steps.clone();
        for (launch, member) in launches.iter_mut().zip(known) {
            if let wave::Member::Ran(run) = member {
                let published = match launch.published.take() {
                    Some(published) => published,
                    None => finish(ctx, launch, run, None),
                };
                steps.push(launch.published.insert(published).step.clone());
            }
        }
        ctx.record_running(&steps, running)
    });
    let launched = wave.members.iter();
    let launched = launched.filter(|m| !matches!(m, wave::Member::NotLaunched));
    ended.concurrent |= launched.count() > 1;
    let (label, failure) = wave.broken.unzip();
    let reason = failure.as_ref().map(|f| f.reason.as_str());
    for (launch, member) in launches.into_iter().zip(wave.members) {
        match member {
            wave::Member::Ran(run) => settle(ctx, launch, run, reason, result, warnings, ended),
            wave::Member::Panicked => settle_panicked(ctx, launch, result, warnings, ended),
            wave::Member::NotLaunched => {
                // Only the user and a broken wave keep a member from its launch.
                if label.is_none() {
                    ended.interrupted = true;
                    ended.stopped = Some("interrupted");
                }
                let mut step = launch.step;
                step.note = Some(label.unwrap_or("interrupted").to_string());
                result.steps.push(step);
            }
        }
    }
    if label.is_some() {
        ended.stopped = label;
    }
    failure
}

pub(crate) fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

pub(crate) fn human(seconds: f64) -> String {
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

fn summary(
    e: &Envelope<GateResult>,
    resources: Option<&ResourceReport>,
    files: &RunFiles,
) -> Vec<String> {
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
    lines.extend(failure_lines(r));
    lines.extend(shown(resources).map(memory_line));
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
    contract::single_lines(lines)
}

/// The counts, then the failures themselves, regressions first.
fn failure_lines(r: &GateResult) -> Vec<String> {
    if r.failures.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "failures {} = {} regression, {} pre-existing, {} unknown",
        r.failures.len(),
        r.baseline.regressions,
        r.baseline.pre_existing,
        r.baseline.unknown
    )];
    let mut ordered: Vec<&TestFailure> = r.failures.iter().collect();
    ordered.sort_by_key(|f| match f.class {
        FailureClass::Regression => 0,
        FailureClass::Unknown => 1,
        FailureClass::PreExisting => 2,
    });
    for f in ordered.iter().take(FAILURES_SHOWN) {
        let (class, said) = match (f.class, f.observation) {
            (FailureClass::Regression, _) => (
                "REGRESSION",
                f.error_lines.first().cloned().unwrap_or_default(),
            ),
            (FailureClass::PreExisting, _) => ("PRE-EXISTING", "(red on base too)".to_string()),
            (FailureClass::Unknown, Some(Observation::PassesAlone)) => {
                ("UNKNOWN", "(passes alone; cause unproven)".to_string())
            }
            (FailureClass::Unknown, None) => ("UNKNOWN", String::new()),
        };
        let file = f.file.as_deref().unwrap_or("?");
        lines.push(
            format!(" {class} {file} > {}  {said}", f.name)
                .trim_end()
                .to_string(),
        );
    }
    if ordered.len() > FAILURES_SHOWN {
        lines.push(format!(
            " ... {} more in the verdict",
            ordered.len() - FAILURES_SHOWN
        ));
    }
    lines
}

/// The marker line is already printed; the summary takes the remaining lines of the 20.
/// A truncation keeps the footer: the error line when there is one, the total and the verdict.
fn capped_after_marker(marker: String, lines: Vec<String>) -> Vec<String> {
    let error = lines
        .iter()
        .rev()
        .nth(2)
        .is_some_and(|line| line.starts_with("error  "));
    let mut all = vec![marker];
    all.extend(lines);
    contract::cap_keeping_tail(all, 2 + usize::from(error)).split_off(1)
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

/// A truncation hides finished steps first, and counts the running ones it cannot show.
fn running_lines(
    head: String,
    running: Option<&GateRunning>,
    resources: Option<&ResourceReport>,
    verdict: String,
) -> Vec<String> {
    let resources = shown(resources);
    let mut lines = vec![head];
    let mut tail = Vec::new();
    if let Some(running) = running {
        lines.extend(running.steps.iter().map(step_text));
        let active = match &running.current_steps {
            Some(all) => all.as_slice(),
            None => running.current.as_slice(),
        };
        tail.extend(
            active
                .iter()
                .map(|step| format!("RUN {} {}", step.name, human(step.elapsed_s as f64))),
        );
        // The head, the verdict, the memory, the budget and the line standing for the
        // finished steps.
        let others = 2
            + usize::from(resources.is_some())
            + usize::from(running.budget_left_s.is_some())
            + usize::from(!running.steps.is_empty());
        let room = SUMMARY_LINES - others;
        if tail.len() > room {
            let hidden = tail.len() - (room - 1);
            tail.truncate(room - 1);
            tail.push(format!("... {hidden} more running (see --json)"));
        }
        if let Some(left) = running.budget_left_s {
            tail.push(format!("budget {} left of timeout_min", human(left as f64)));
        }
    }
    // Ahead of the running steps, which stay next to the budget and the verdict.
    if let Some(resources) = resources {
        tail.insert(0, memory_line(resources));
    }
    tail.push(verdict);
    let kept = tail.len();
    lines.extend(tail);
    contract::cap_keeping_tail(contract::single_lines(lines), kept)
}

/// The gates of a state directory, within the summary cap.
pub(crate) fn home_lines(state: &HomeState) -> Vec<String> {
    let budget = match state.budget_percent {
        Some(percent) => format!("budget {} ({percent}%)", mib(state.budget_bytes)),
        None => "no budget".to_string(),
    };
    let mut lines = vec![
        format!(
            "dokimasia gate status  {} of {} places taken in this state directory",
            state.active_count, state.max_parallel
        ),
        format!(
            "committed memory  reserved {}, {budget}; physical available {}",
            mib(Some(state.reserved_bytes)),
            mib(state.physical_available_bytes)
        ),
        format!(
            "without estimate {}, without usable sample {}, unknown owner {}",
            state.unmeasured_active, state.missing_snapshot_active, state.unknown_owner_count
        ),
    ];
    let room = SUMMARY_LINES - lines.len();
    let shown = if state.gates.len() > room {
        room - 1
    } else {
        state.gates.len()
    };
    lines.extend(state.gates.iter().take(shown).map(|gate| {
        let owner = match gate.owner_state {
            admission::OwnerState::Alive => "alive",
            admission::OwnerState::Unknown => "owner unknown",
        };
        let sample = match &gate.resources {
            None => "no sample".to_string(),
            Some(report) => {
                let age = report.sample_age_ms.map(|age| human(age as f64 / 1000.0));
                let stale = if report.stale { " STALE" } else { "" };
                format!(
                    "sample {} old{stale}",
                    age.unwrap_or_else(|| "unknown".to_string())
                )
            }
        };
        format!(
            "{}  pid {}  {owner}  estimate {}  peak {}  {sample}",
            gate.run_id,
            gate.pid,
            mib(gate.estimate_bytes),
            mib(gate.observed_peak_bytes)
        )
    }));
    let hidden = state.gates.len() - shown;
    if hidden > 0 {
        lines.push(format!("... {hidden} more gates (see --json)"));
    }
    contract::single_lines(lines)
}

/// `gate status` without a run: the gates of the state directory and what they hold.
pub fn home_status() -> Result<(HomeState, Vec<String>, ExitCode), Failure> {
    let home = state::home()?;
    let user = user_config::load(&home)?
        .map(|loaded| loaded.config)
        .unwrap_or_default();
    let state = admission::inspect(
        &home,
        user.places(),
        user.memory_budget_percent(),
        &resources::physical_memory,
        state::unix_ms(SystemTime::now()),
    )?;
    let code = if state.gates.is_empty() {
        ExitCode::Green
    } else {
        ExitCode::Busy
    };
    let lines = home_lines(&state);
    Ok((state, lines, code))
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
        let running = st.progress.as_ref().map(|p| p.at(unix_now()));
        let head = format!(
            "dokimasia gate {run_id}  RUNNING  pid {} since {}",
            st.pid, st.started_at
        );
        let verdict = format!("verdict  {}", files.verdict().display());
        let (admitted, resources) =
            admission::running_report(&home, run_id, state::unix_ms(SystemTime::now()));
        for line in running_lines(head, running.as_ref(), resources.as_ref(), verdict) {
            println!("{line}");
        }
        if let Some(path) = json {
            let now = SystemTime::now();
            let envelope = Envelope {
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
                result: (),
                cleanup: st.cleanup.clone().unwrap_or(Cleanup {
                    work_dir: st.work_dir.clone(),
                    status: CleanupStatus::None,
                    reason: None,
                    operator_command: None,
                }),
                warnings: Vec::new(),
            };
            let pending = GateEnvelope {
                envelope,
                progress: running,
                resources: resources.or_else(ResourceReport::uncounted),
                admission: admitted,
            };
            admission::publish_json(path, Publisher::Other, &pending)?;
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
        Err(_) => contract::single_lines(vec![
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
        ]),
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
        admission::publish(path, Publisher::Other, &bytes)?;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::gate_memory::{Estimate, Observation, ProjectProfile, Quality, estimate};

    #[test]
    fn step_cwd_must_stay_inside_the_project() {
        assert!(plain_relative("."));
        assert!(plain_relative("desktop/app"));
        assert!(!plain_relative("../elsewhere"));
        assert!(!plain_relative("a/../../b"));
        let absolute = if cfg!(windows) { "C:/x" } else { "/x" };
        assert!(!plain_relative(absolute));
    }

    fn plan_of(text: &str) -> Result<Vec<Planned>, Failure> {
        plan(
            &crate::config::parse(format!("schema = 1\n{text}").as_bytes()).unwrap(),
            true,
        )
    }

    fn gate_step(name: &str, extra: &str) -> String {
        format!("[[gate.steps]]\nname = {name:?}\nargv = [\"t\"]\n{extra}\n")
    }

    /// A result whose gate steps ended `statuses`, its reruns leaving `reasons`.
    fn ended_with(statuses: &[StepStatus], reasons: &[&str]) -> GateResult {
        let step = |&status| Step {
            name: "t".to_string(),
            kind: StepKind::Gate,
            argv: Vec::new(),
            cwd: String::new(),
            exit: None,
            status,
            duration_s: 0.0,
            note: None,
            parallel_group: None,
        };
        GateResult {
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
            steps: statuses.iter().map(step).collect(),
            failures: Vec::new(),
            baseline: Baseline {
                mode: BaselineMode::RerunFailing,
                regressions: 0,
                pre_existing: 0,
                unknown: 0,
                not_checked: 0,
                deps_from_lot: false,
                comparison_valid: false,
                reasons: reasons.iter().map(|why| why.to_string()).collect(),
            },
            isolation: Isolation {
                work_dir: String::new(),
                source_git_optional_locks: false,
                children_cwd_in_source: 0,
            },
            logs: Vec::new(),
        }
    }

    #[test]
    fn only_a_plan_run_to_its_end_is_a_complete_workload() {
        use StepStatus::{Fail, Pass, Skipped, Timeout};
        let complete = |outcome, statuses: &[StepStatus], reasons: &[&str]| {
            workload(&outcome, &ended_with(statuses, reasons)) == Workload::Complete
        };
        assert!(complete(Ok(ExitCode::Green), &[Pass], &[]));
        assert!(complete(Ok(ExitCode::Red), &[Fail, Pass], &[]));
        assert!(!complete(Ok(ExitCode::Red), &[Timeout], &[]));
        assert!(!complete(Ok(ExitCode::Red), &[Fail, Skipped], &[]));
        for unfinished in [attribution::SPENT, attribution::INTERRUPTED] {
            assert!(!complete(Ok(ExitCode::Red), &[Fail], &[unfinished]));
        }
        assert!(!complete(Ok(ExitCode::Environment), &[Pass], &[]));
        assert!(!complete(Err(environment("gone")), &[Pass], &[]));
    }

    fn report_step(name: &str, json: &str, group: Option<&str>) -> String {
        let group = group.map_or(String::new(), |g| format!("parallel_group = {g:?}\n"));
        format!(
            "[[gate.steps]]\nname = {name:?}\nargv = [\"t\", \"--json\", '{json}']\n\
             report = \"ci-replay-json\"\n{group}"
        )
    }

    #[test]
    fn a_plan_runs_installs_and_ungrouped_steps_alone_and_each_group_as_one_wave() {
        let mut text = "[[workspace.install]]\nname = \"i\"\nargv = [\"t\"]\n".to_string();
        for (name, group) in [
            ("solo", ""),
            ("a", "g"),
            ("b", "g"),
            ("lone", "h"),
            ("c", "k"),
            ("d", "k"),
            ("e", "m"),
            ("f", "m"),
        ] {
            let extra = if group.is_empty() {
                String::new()
            } else {
                format!("parallel_group = {group:?}")
            };
            text.push_str(&gate_step(name, &extra));
        }
        let planned = plan_of(&text).unwrap();
        let groups: Vec<Option<&str>> = planned
            .iter()
            .map(|p| p.parallel_group.as_deref())
            .collect();
        assert_eq!(
            groups,
            [
                None,
                None,
                Some("g"),
                Some("g"),
                None,
                Some("k"),
                Some("k"),
                Some("m"),
                Some("m"),
            ]
        );
        assert_eq!(waves(&planned), [0..1, 1..2, 2..4, 4..5, 5..7, 7..9]);
    }

    #[test]
    fn two_reports_of_one_wave_cannot_name_the_same_document() {
        let mut same = vec![
            ("{work}/out/r.json", "{work}/out/r.json"),
            ("{work}/out/r.json", "{work}/out/./r.json"),
            ("{work}/out/r.json", "{work}/out//r.json"),
        ];
        if cfg!(windows) {
            same.push(("{work}/out/r.json", "{work}\\out\\r.json"));
            same.push(("{work}/out/r.json", "{work}/Out/R.json"));
            same.push(("{work}/out/r.json", "{work}/out/r.json."));
            same.push(("{work}/out/r.json", "{work}/out/r.json "));
        }
        for (first, second) in same {
            let text = report_step("a", first, Some("g")) + &report_step("b", second, Some("g"));
            let failure = plan_of(&text).err().unwrap_or_else(|| panic!("{second}"));
            assert_eq!(failure.code, ExitCode::Usage, "{}", failure.reason);
            assert!(failure.reason.contains("\"a\""), "{}", failure.reason);
            assert!(failure.reason.contains("\"b\""), "{}", failure.reason);
        }
    }

    #[test]
    fn reports_that_never_run_together_may_name_the_same_document() {
        let path = "{work}/r.json";
        let sequential = report_step("a", path, None) + &report_step("b", path, None);
        assert!(plan_of(&sequential).is_ok());
        let two_waves = report_step("a", path, Some("g"))
            + &report_step("b", "{work}/b.json", Some("g"))
            + &report_step("c", path, Some("h"))
            + &report_step("d", "{work}/d.json", Some("h"));
        assert!(plan_of(&two_waves).is_ok());
    }

    const NOW_UNIX_S: u64 = 1004;

    #[test]
    fn a_grouped_progress_keeps_its_active_steps_in_the_running_report() {
        let fixture = include_str!("../tests/fixtures/gate/progress-grouped.json");
        let persisted: Progress = serde_json::from_str(fixture).unwrap();
        let written: serde_json::Value = serde_json::from_str(fixture).unwrap();
        assert_eq!(serde_json::to_value(&persisted).unwrap(), written);
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/gate/running-grouped.json"))
                .unwrap();
        assert_eq!(
            serde_json::to_value(persisted.at(NOW_UNIX_S)).unwrap(),
            expected
        );
    }

    #[test]
    fn a_progress_without_an_active_list_reports_none() {
        let old = r#"{"steps":[],"current":{"name":"a","unix_s":1000},
                      "timeout_s":null,"deadline_unix_s":null}"#;
        let persisted: Progress = serde_json::from_str(old).unwrap();
        let written = serde_json::to_value(&persisted).unwrap();
        let running = serde_json::to_value(persisted.at(NOW_UNIX_S)).unwrap();
        assert_eq!(written.get("current_steps"), None);
        assert_eq!(running.get("current_steps"), None);
        assert_eq!(running["current"]["elapsed_s"], 4);
    }

    #[test]
    fn an_empty_active_list_is_written_as_one() {
        let between = r#"{"steps":[],"current":null,"current_steps":[],
                          "timeout_s":null,"deadline_unix_s":null}"#;
        let persisted: Progress = serde_json::from_str(between).unwrap();
        let running = serde_json::to_value(persisted.at(NOW_UNIX_S)).unwrap();
        assert_eq!(running["current_steps"], serde_json::json!([]));
    }

    fn status_of(finished: usize, active: usize) -> Vec<String> {
        let running = GateRunning {
            steps: (0..finished)
                .map(|n| Step {
                    name: format!("done{n}"),
                    kind: StepKind::Gate,
                    argv: Vec::new(),
                    cwd: String::new(),
                    exit: Some(0),
                    status: StepStatus::Pass,
                    duration_s: 0.0,
                    note: None,
                    parallel_group: None,
                })
                .collect(),
            current: None,
            current_steps: Some(
                (0..active)
                    .map(|n| CurrentStep {
                        name: format!("m{n}"),
                        elapsed_s: 1,
                    })
                    .collect(),
            ),
            budget_left_s: Some(60),
        };
        running_lines(
            "head".to_string(),
            Some(&running),
            None,
            "verdict".to_string(),
        )
    }

    fn running(lines: &[String]) -> usize {
        lines.iter().filter(|l| l.starts_with("RUN ")).count()
    }

    #[test]
    fn a_status_counts_the_running_steps_its_lines_cannot_show() {
        for (finished, shown, hidden) in [(3, 15, 10), (0, 16, 9)] {
            let lines = status_of(finished, 25);
            assert_eq!(lines.len(), 20, "{lines:?}");
            assert_eq!(lines[0], "head");
            assert_eq!(lines[19], "verdict");
            assert!(lines[18].starts_with("budget "), "{lines:?}");
            assert_eq!(
                lines[17],
                format!("... {hidden} more running (see --json)"),
                "{lines:?}"
            );
            assert_eq!(running(&lines), shown, "{lines:?}");
        }

        // As many as there is room for: none is counted as hidden.
        let lines = status_of(3, 16);
        assert_eq!((lines.len(), running(&lines)), (20, 16), "{lines:?}");
        assert!(lines[1].starts_with("... 3 more "), "{lines:?}");
        assert!(!lines[17].starts_with("... "), "{lines:?}");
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

    pub(super) fn probe_exe() -> PathBuf {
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
            document: None,
            rerun_on_base: false,
            parallel_group: None,
        }
    }

    fn run_bare(name: &str, budget: Duration, steps: &[Planned]) -> (ExitCode, Vec<Step>) {
        with_bare(name, budget, |ctx, mut result| {
            let ran = run_steps(ctx, steps, &mut result, &mut Vec::new());
            (ran.code, result.steps)
        })
    }

    fn with_bare<T>(
        name: &str,
        budget: Duration,
        test: impl FnOnce(&Context, GateResult) -> T,
    ) -> T {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let top = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-{nanos:x}-{name}",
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
        let config = crate::config::parse(b"schema = 1").unwrap();
        let project = Project {
            root: root.to_string_lossy().into_owned(),
            id: name.to_string(),
            config_md5: String::new(),
        };
        let gated = Gated {
            root: &root,
            config: &config,
            project: &project,
        };
        let source = Source::open(&root).unwrap();
        let files = RunFiles::new(&runs, "20261210T000000-gate-0000");
        let recorded =
            RunState::for_current_process(files.run_id(), KIND, project.clone(), SystemTime::now());
        state::write_state(&files, &recorded).unwrap();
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
            grouped: false,
            budget: Some(budget),
            deadline_unix_s: Cell::new(None),
            log_room: Cell::new(0),
        };
        let result = GateResult {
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
        test(&ctx, result)
    }

    #[test]
    fn the_log_of_a_panicked_member_is_kept_with_the_run() {
        with_bare(
            "panicked-log",
            Duration::from_secs(60),
            |ctx, mut result| {
                let members = [
                    member_of_g("spoke", &["echo", "said before the panic"]),
                    member_of_g("silent", &["exit", "0"]),
                ];
                let (mut warnings, mut ended) = (Vec::new(), Ended::default());
                let spoke = AtomicBool::new(false);
                let execute = |spec: &Spec, stop: &Cancel| -> Run {
                    if spec.argv[1] == "echo" {
                        runner::run(spec, stop);
                        spoke.store(true, Ordering::SeqCst);
                    } else {
                        let deadline = Instant::now() + Duration::from_secs(20);
                        while !spoke.load(Ordering::SeqCst) {
                            assert!(Instant::now() < deadline, "the other never ran");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    panic!("injected worker panic")
                };

                run_group(
                    ctx,
                    &members,
                    None,
                    &mut result,
                    &mut warnings,
                    &mut ended,
                    execute,
                );

                let kept = ctx.files.log(LogKind::Step, "spoke");
                assert_eq!(result.logs, [kept.to_string_lossy().into_owned()]);
                assert_eq!(fs::read_to_string(kept).unwrap(), "said before the panic\n");
                assert!(warnings.is_empty(), "{warnings:?}");
                let statuses: Vec<StepStatus> = result.steps.iter().map(|s| s.status).collect();
                assert_eq!(statuses, [StepStatus::Fail, StepStatus::Fail]);
            },
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_log_the_system_keeps_after_a_refused_resume_is_named_and_never_listed() {
        with_bare(
            "kept-unstarted",
            Duration::from_secs(60),
            |ctx, mut result| {
                let _refused = crate::runner::tests::Undeletable::new(&ctx.logs());
                let cancel = ctx.cancel.clone();
                crate::runner::tests::while_suspended(move || cancel.cancel());
                let probe = probe_exe().to_string_lossy().into_owned();
                let steps = [planned("late", vec![probe, "exit".into(), "0".into()])];

                run_steps(ctx, &steps, &mut result, &mut Vec::new());

                assert!(result.logs.is_empty(), "{:?}", result.logs);
                let log = ctx
                    .logs()
                    .join(format!("{}.log", state::file_id(LogKind::Step, "late")));
                let note = result.steps[0].note.as_deref().unwrap();
                let left = format!("{} is left behind: ", log.display());
                assert!(note.contains(&left), "{note}");
            },
        );
    }

    fn member_of_g(name: &str, args: &[&str]) -> Planned {
        let mut argv = vec![probe_exe().to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|a| a.to_string()));
        let mut step = planned(name, argv);
        step.parallel_group = Some("g".to_string());
        step
    }

    #[test]
    fn the_shared_deadline_stops_every_member_of_a_group_and_launches_no_more() {
        let pids = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-group-deadline.pids",
            std::process::id()
        ));
        let pidfile = pids.to_str().unwrap();
        let mut last = member_of_g("after", &["exit", "0"]);
        last.parallel_group = None;
        let steps = [
            member_of_g("one", &["tree", pidfile, "stay"]),
            member_of_g("two", &["tree", pidfile, "stay"]),
            last,
        ];
        let started = Instant::now();

        let (code, steps) = run_bare("group-deadline", Duration::from_secs(5), &steps);

        assert!(started.elapsed() < Duration::from_secs(30), "not stopped");
        assert_eq!(code, ExitCode::Red);
        let statuses: Vec<StepStatus> = steps.iter().map(|s| s.status).collect();
        assert_eq!(
            statuses,
            [
                StepStatus::Timeout,
                StepStatus::Timeout,
                StepStatus::Skipped
            ]
        );
        let recorded = fs::read_to_string(&pids).unwrap();
        fs::remove_file(&pids).unwrap();
        assert_eq!(recorded.lines().count(), 4, "{recorded}");
        for line in recorded.lines() {
            let (pid, created) = line.split_once(' ').unwrap();
            let (pid, created) = (pid.parse().unwrap(), created.parse().unwrap());
            assert!(!state::process_alive(pid, Some(created)), "{line}");
        }
    }

    #[test]
    fn a_progress_that_cannot_be_recorded_kills_every_member_tree_and_keeps_their_logs() {
        let pids = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-group-unrecorded.pids",
            std::process::id()
        ));
        let pidfile = pids.to_str().unwrap();

        with_bare(
            "group-unrecorded",
            Duration::from_secs(60),
            |ctx, mut result| {
                let kept = ["one", "two"].map(|name| ctx.files.log(LogKind::Step, name));
                let runs = kept[0].parent().unwrap().to_str().unwrap();
                let spoil = ["after", pidfile, "4", "spoil-state", runs, "folder"];
                let steps = [
                    member_of_g("one", &["tree", pidfile, "stay"]),
                    member_of_g("two", &["tree", pidfile, "stay"]),
                    member_of_g("spoil", &spoil),
                ];

                let started = Instant::now();
                let ran = run_steps(ctx, &steps, &mut result, &mut Vec::new());

                assert!(started.elapsed() < Duration::from_secs(30), "not stopped");
                let failure = ran.broken.expect("a broken run");
                assert!(failure.reason.contains("run state"), "{}", failure.reason);
                let recorded = fs::read_to_string(&pids).unwrap();
                fs::remove_file(&pids).unwrap();
                assert_eq!(recorded.lines().count(), 4, "{recorded}");
                for line in recorded.lines() {
                    let (pid, created) = line.split_once(' ').unwrap();
                    let (pid, created) = (pid.parse().unwrap(), created.parse().unwrap());
                    assert!(!state::process_alive(pid, Some(created)), "{line}");
                }
                assert_eq!(
                    result.logs,
                    kept.each_ref().map(|k| k.to_string_lossy().into_owned())
                );
                assert!(kept.iter().all(|k| k.is_file()), "{kept:?}");
            },
        );
    }

    #[test]
    fn a_group_reached_past_the_deadline_launches_nothing() {
        let marker =
            std::env::temp_dir().join(format!("dokimasia-unit-{}-group-late", std::process::id()));
        let write = ["write", marker.to_str().unwrap(), "ran"];
        let steps = [member_of_g("one", &write), member_of_g("two", &write)];

        let (code, steps) = run_bare("group-late", Duration::ZERO, &steps);

        assert_eq!(code, ExitCode::Red);
        let ended: Vec<(StepStatus, f64)> =
            steps.iter().map(|s| (s.status, s.duration_s)).collect();
        assert_eq!(
            ended,
            [(StepStatus::Timeout, 0.0), (StepStatus::Skipped, 0.0)]
        );
        assert!(!marker.exists(), "a member was launched");
    }

    #[test]
    fn a_group_of_several_steps_is_refused_where_it_cannot_run() {
        let text =
            gate_step("a", "parallel_group = \"g\"") + &gate_step("b", "parallel_group = \"g\"");
        let config = crate::config::parse(format!("schema = 1\n{text}").as_bytes()).unwrap();
        let failure = plan(&config, false).err().expect("refused");
        assert_eq!(failure.code, ExitCode::Usage);
        assert!(failure.reason.contains("Windows"), "{}", failure.reason);
        assert!(plan(&config, true).is_ok());
        let alone = gate_step("a", "parallel_group = \"g\"");
        let config = crate::config::parse(format!("schema = 1\n{alone}").as_bytes()).unwrap();
        assert!(plan(&config, false).is_ok());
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
        let recorded =
            RunState::for_current_process(files.run_id(), KIND, project.clone(), SystemTime::now());
        state::write_state(&files, &recorded).unwrap();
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
            grouped: false,
            budget: Some(Duration::from_secs(1)),
            deadline_unix_s: Cell::new(None),
            log_room: Cell::new(0),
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
    fn reruns_past_the_budget_are_not_run_and_leave_the_verdict_alone() {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let top = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-{nanos:x}-rerun",
            std::process::id()
        ));
        let (root, work, runs) = (top.join("source"), top.join("work"), top.join("runs"));
        let repo = work.join("repo");
        for dir in [&root, &repo, &work.join("logs"), &work.join("tmp"), &runs] {
            fs::create_dir_all(dir).unwrap();
        }
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap();
        assert!(init.success());
        let failure = |file: &str| {
            format!(r#"{{"step":"leaf","file":"{file}","name":"t","error_lines":[]}}"#)
        };
        let document = format!(
            r#"{{"schema_version":1,"verdict":"fail","complete":true,"steps":[{{"id":"leaf","name":"leaf","status":"fail","logs":[],"substeps":[]}}],"failures":[{},{}]}}"#,
            failure("a.test.ts"),
            failure("b.test.ts")
        );
        fs::write(repo.join("doc.json"), document).unwrap();
        fs::write(repo.join("a.test.ts"), "// hang\n").unwrap();
        fs::write(repo.join("b.test.ts"), "// hang\n").unwrap();
        fs::write(repo.join("note.txt"), "base\n").unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "base"]);
        // A switch to the base would write `base` back.
        fs::write(repo.join("note.txt"), "lot\n").unwrap();
        let probe = probe_exe().to_string_lossy().into_owned();
        let config = crate::config::parse(
            format!(
                "schema = 1\n[mirror]\nstamp_files = ['deps.lock']\n\
                 [gate]\nrerun_argv = ['{probe}', 'bun-like', '{{files}}']\n"
            )
            .as_bytes(),
        )
        .unwrap();
        let project = Project {
            root: root.to_string_lossy().into_owned(),
            id: "rerun".to_string(),
            config_md5: String::new(),
        };
        let gated = Gated {
            root: &root,
            config: &config,
            project: &project,
        };
        let source = Source::open(&root).unwrap();
        let files = RunFiles::new(&runs, "20261210T000000-gate-0000");
        let recorded =
            RunState::for_current_process(files.run_id(), KIND, project.clone(), SystemTime::now());
        state::write_state(&files, &recorded).unwrap();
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
            grouped: false,
            budget: Some(Duration::from_secs(5)),
            deadline_unix_s: Cell::new(None),
            log_room: Cell::new(0),
        };
        let argv = [&probe, "replay", "1", "doc.json", "--json", "{work}/r.json"];
        let mut step = planned("replay", argv.map(String::from).to_vec());
        step.document = Some("{work}/r.json".to_string());
        let mut checked = planned("check", vec![probe.clone(), "exit".into(), "1".into()]);
        checked.rerun_on_base = true;
        let mut result = GateResult {
            base: git(&["rev-parse", "HEAD"]),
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
                mode: BaselineMode::RerunFailing,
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
        let ran = run_steps(&ctx, &[step, checked], &mut result, &mut Vec::new());
        let code = ran.code;
        attribution::attribute(&ctx, None, ran, &mut result).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "a rerun outlived the budget"
        );
        assert_eq!(code, ExitCode::Red);
        assert_eq!(result.steps[0].status, StepStatus::Fail);
        let attributed: Vec<_> = result
            .failures
            .iter()
            .map(|f| (f.isolated, f.class))
            .collect();
        assert_eq!(
            attributed,
            [(Isolated::NotRun, FailureClass::Unknown); 2],
            "{:?}",
            result.baseline.reasons
        );
        assert_eq!(result.baseline.not_checked, 2);
        assert_eq!(result.baseline.reasons.len(), 1);
        assert!(
            result.baseline.reasons[0].contains("timeout_min"),
            "{:?}",
            result.baseline.reasons
        );
        assert_eq!(fs::read_to_string(repo.join("note.txt")).unwrap(), "lot\n");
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
        assert_eq!(capped[SUMMARY_LINES - 4], "... 22 more (see --json)");
        assert_eq!(capped[SUMMARY_LINES - 3..], ["line 38", "line 39"]);
    }

    #[test]
    fn a_truncated_summary_keeps_the_error_line_on_one_line_with_its_footer() {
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
            duration_s: 1.0,
            exit_code: ExitCode::Environment,
            verdict: cli::verdict(ExitCode::Environment),
            reason: Some("boom\nsecond\r\nthird".to_string()),
            result: GateResult {
                base: "0".repeat(40),
                checkout_head: String::new(),
                lot: LotInfo {
                    source: LotSource::None,
                    name: None,
                    files: 0,
                    added: Vec::new(),
                    removed: Vec::new(),
                },
                toolchain: Vec::new(),
                steps: (0..30)
                    .map(|i| Step {
                        name: format!("s{i}"),
                        kind: StepKind::Gate,
                        argv: Vec::new(),
                        cwd: String::new(),
                        exit: Some(0),
                        status: StepStatus::Pass,
                        duration_s: 0.0,
                        note: (i == 0).then(|| "two\nlines".to_string()),
                        parallel_group: None,
                    })
                    .collect(),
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
            },
            cleanup: Cleanup::none(),
            warnings: Vec::new(),
        };
        let files = RunFiles::new(Path::new("runs"), "run");

        let capped = capped_after_marker("marker".into(), summary(&envelope, None, &files));

        assert_eq!(capped.len(), SUMMARY_LINES - 1);
        assert!(
            capped[SUMMARY_LINES - 5].ends_with("more (see --json)"),
            "{capped:?}"
        );
        assert_eq!(
            capped[SUMMARY_LINES - 4],
            "error  boom second  third",
            "{capped:?}"
        );
        assert!(
            capped.iter().all(|line| !line.contains(char::is_control)),
            "{capped:?}"
        );
        assert!(
            capped[SUMMARY_LINES - 3].starts_with("total "),
            "{capped:?}"
        );
        assert!(
            capped[SUMMARY_LINES - 2].starts_with("verdict  "),
            "{capped:?}"
        );
    }

    #[test]
    fn git_paths_join_the_project_prefix_with_slashes() {
        assert_eq!(git_path(Path::new(""), "a.txt"), "a.txt");
        assert_eq!(
            git_path(Path::new("sub").join("dir").as_path(), "x/y.txt"),
            "sub/dir/x/y.txt"
        );
    }

    fn fingerprint_as(text: &str, baseline: BaselineMode) -> String {
        let config = crate::config::parse(format!("schema = 1\n{text}").as_bytes()).unwrap();
        identity_of(&config, &plan(&config, true).unwrap(), baseline).fingerprint()
    }

    fn fingerprint(text: &str) -> String {
        fingerprint_as(text, BaselineMode::RerunFailing)
    }

    #[test]
    fn table_order_and_step_or_group_names_do_not_change_the_fingerprint() {
        let written = |names: [&str; 2], group: &str, set: &str, env: &str, purge: &str| {
            let step = |name: &str, argv: &str| {
                format!(
                    "[[gate.steps]]\nname = {name:?}\nargv = [{argv:?}]\nenv = {{ {env} }}\n\
                     parallel_group = {group:?}\n"
                )
            };
            format!(
                "[env]\nset = {{ {set} }}\npurge_exact = [{purge}]\n{}{}",
                step(names[0], "t"),
                step(names[1], "u")
            )
        };
        let one = written(
            ["a", "b"],
            "checks",
            "A = \"1\", B = \"2\"",
            "C = \"3\", D = \"4\"",
            "\"X\", \"Y\"",
        );
        let other = written(
            ["first", "second"],
            "renamed",
            "B = \"2\", A = \"1\"",
            "D = \"4\", C = \"3\"",
            "\"Y\", \"X\", \"Y\"",
        );
        assert_eq!(fingerprint(&one), fingerprint(&other));
        assert_eq!(fingerprint(&one).len(), 64);
    }

    #[test]
    fn grouping_sequential_steps_is_another_plan_that_inherits_the_project_maximum() {
        let sequential = format!("{}{}", gate_step("a", ""), gate_step("b", ""));
        let group = "parallel_group = \"g\"";
        let grouped = format!("{}{}", gate_step("a", group), gate_step("b", group));
        let (before, after) = (fingerprint(&sequential), fingerprint(&grouped));
        assert_ne!(before, after);

        let mut profile = ProjectProfile::new(Path::new("/path/to/project"));
        profile.learn(&before, measured(2048));
        assert_eq!(
            estimate(Some(&profile), &after),
            Estimate {
                bytes: Some(2048),
                quality: Quality::InheritedUnqualified
            }
        );
    }

    fn measured(peak_bytes: u64) -> Observation {
        Observation {
            run_id: "r".to_string(),
            observed_at: "2030-01-01T00:00:00Z".to_string(),
            duration_s: 1.0,
            peak_bytes,
            cpu_user_s: 0.0,
            cpu_kernel_s: 0.0,
            incomplete: None,
        }
    }

    #[test]
    fn a_declared_change_of_work_changes_the_fingerprint() {
        let step = "[[gate.steps]]\nname = \"a\"\nargv = [\"t\"]\n";
        let with_step = |extra: &str| format!("{step}{extra}\n");
        let with_head = |head: &str| format!("{head}\n{step}");
        let base = fingerprint(step);
        let others = [
            (
                "argv",
                fingerprint(&step.replace("[\"t\"]", "[\"t\", \"-j8\"]")),
            ),
            ("cwd", fingerprint(&with_step("cwd = \"sub\""))),
            (
                "step env",
                fingerprint(&with_step("env = { JOBS = \"8\" }")),
            ),
            (
                "rerun on base",
                fingerprint(&with_step("rerun_on_base = true")),
            ),
            ("report", fingerprint(&with_step("report = \"bun-log\""))),
            (
                "env set",
                fingerprint(&with_head("[env]\nset = { JOBS = \"8\" }")),
            ),
            (
                "purge",
                fingerprint(&with_head("[env]\npurge_exact = [\"X\"]")),
            ),
            (
                "purge prefix",
                fingerprint(&with_head("[env]\npurge_prefixes = [\"X\"]")),
            ),
            (
                "install",
                fingerprint(&with_head(
                    "[[workspace.install]]\nname = \"i\"\nargv = [\"t\"]",
                )),
            ),
            (
                "toolchain",
                fingerprint(&with_head(
                    "[[toolchain]]\nname = \"n\"\nprobe = [\"t\"]\nmatches = \"1\"",
                )),
            ),
            (
                "timeout",
                fingerprint(&with_head("[gate]\ntimeout_min = 5")),
            ),
            (
                "carry",
                fingerprint(&with_head("[gate]\ncarry_git_paths = [\"c\"]")),
            ),
            (
                "rerun argv",
                fingerprint(&with_head("[gate]\nrerun_argv = [\"t\", \"{files}\"]")),
            ),
            ("baseline", fingerprint_as(step, BaselineMode::None)),
        ];
        for (index, (what, other)) in others.iter().enumerate() {
            assert_ne!(&base, other, "{what}");
            for (also, later) in &others[index + 1..] {
                assert_ne!(other, later, "{what} and {also}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_refusal_reports_the_memory_its_decision_read_not_a_later_one() {
        const GIB: u64 = 1 << 30;
        let home = std::env::temp_dir().join(format!("dokimasia-frozen-{}", std::process::id()));
        let common_dir = home.join("git");
        fs::create_dir_all(&common_dir).unwrap();
        let project_id = config::project_id(&home);
        let mut profile = ProjectProfile::new(&home);
        profile.learn(
            "plan",
            Observation {
                run_id: "earlier".to_string(),
                observed_at: "2030-01-01T00:00:00Z".to_string(),
                duration_s: 1.0,
                peak_bytes: 6 * GIB,
                cpu_user_s: 1.0,
                cpu_kernel_s: 1.0,
                incomplete: None,
            },
        );
        profile.save(&home, &project_id).unwrap();
        // Memory is freed right after the first read.
        let reads = Cell::new(0);
        let physical = || {
            reads.set(reads.get() + 1);
            Ok(crate::resources::PhysicalMemory {
                total_bytes: 100 * GIB,
                available_bytes: if reads.get() == 1 { GIB } else { 90 * GIB },
            })
        };
        let memory = admission::MemoryDemand {
            budget_percent: Some(10),
            project_id: &project_id,
            project_root: &home,
            plan: "plan",
            physical: &physical,
            checked: RefCell::new(None),
        };
        let claims = admission::Claims {
            memory: Some(&memory),
            ..admission::Claims::default()
        };

        let refused = admission::admit(
            &home,
            &common_dir,
            &claims,
            std::num::NonZeroU32::new(4).unwrap(),
            None,
            &Cancel::new(),
            &mut || "refused".to_string(),
        );
        assert!(refused.is_err());
        assert_eq!(physical().unwrap().available_bytes, 90 * GIB);
        let report = admission_report(claims.refused.get(), memory.checked.take());

        let report = serde_json::to_value(report).unwrap();
        assert_eq!(report["reason_code"], "oom", "{report}");
        assert_eq!(
            report["memory"]["physical_available_bytes"], GIB,
            "{report}"
        );
        assert_eq!(report["memory"]["physical_check"], "failed", "{report}");
    }

    #[cfg(windows)]
    #[test]
    fn a_place_is_not_read_before_the_first_sample_of_its_gate() {
        let home = std::env::temp_dir().join(format!("dokimasia-announce-{}", std::process::id()));
        let admit = |name: &str| {
            let common_dir = home.join(name);
            fs::create_dir_all(&common_dir).unwrap();
            admission::admit(
                &home,
                &common_dir,
                &admission::Claims::default(),
                std::num::NonZeroU32::new(4).unwrap(),
                None,
                &Cancel::new(),
                &mut || name.to_string(),
            )
        };
        let mut held = admit("announce-first").unwrap();
        let subject = Subject {
            project_id: "p".to_string(),
            root: "r".to_string(),
            plan: "a".to_string(),
        };

        let mut probed = false;
        let monitor = announce_sampled(&mut held, &home, subject, || {
            // What another gate meets while no sample is published yet.
            let refused = admit("announce-second")
                .err()
                .expect("admitted beside a place without its sample");
            assert!(refused.reason.contains("[admission]"), "{}", refused.reason);
            probed = true;
        })
        .unwrap();
        assert!(probed);
        drop(monitor);
    }

    #[test]
    fn the_public_identity_is_the_one_of_the_validated_plan() {
        let config =
            crate::config::parse(format!("schema = 1\n{}", gate_step("a", "")).as_bytes()).unwrap();
        assert_eq!(
            plan_identity(&config, BaselineMode::None)
                .unwrap()
                .fingerprint(),
            fingerprint_as(&gate_step("a", ""), BaselineMode::None)
        );
    }

    #[test]
    fn a_home_view_too_long_counts_the_gates_it_hides_and_never_reads_unknown_as_zero() {
        let gate = |index: usize| admission::ActiveGate {
            run_id: format!("run-{index}"),
            pid: 1,
            owner_state: admission::OwnerState::Alive,
            repository: PathBuf::from("/path/to/project"),
            project_id: None,
            profile_fingerprint: None,
            estimate_bytes: None,
            estimate_quality: None,
            observed_peak_bytes: None,
            reserved_bytes: None,
            resources: None,
            phase: None,
        };
        let state = HomeState {
            scope: "home".to_string(),
            max_parallel: 40,
            active_count: 40,
            unknown_owner_count: 0,
            reserved_bytes: 0,
            unmeasured_active: 40,
            missing_snapshot_active: 40,
            budget_percent: None,
            budget_bytes: None,
            physical_total_bytes: None,
            physical_available_bytes: None,
            backend: "windows_job".to_string(),
            memory_metric: "windows_job_commit".to_string(),
            telemetry_status: gate_memory::Telemetry::Unavailable,
            gates: (0..40).map(gate).collect(),
        };

        let lines = home_lines(&state);
        assert_eq!(lines.len(), SUMMARY_LINES, "{lines:?}");
        let shown = lines.iter().filter(|line| line.starts_with("run-")).count();
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&format!("{} more", 40 - shown))),
            "{lines:?}"
        );
        assert!(lines[0].contains("40 of 40"), "{lines:?}");
        let first = lines
            .iter()
            .find(|line| line.starts_with("run-0 "))
            .unwrap();
        assert!(first.contains("estimate unknown"), "{first}");
        assert!(first.contains("peak unknown"), "{first}");
        assert!(
            lines.iter().any(|line| line.contains("available unknown")),
            "{lines:?}"
        );
    }
}
