//! Which gates may run at once: one per repository whatever the state directory, and a
//! number of places per state directory. The gates of one state directory never write the
//! same work directory or `--json` file, and every other writer of a `--json` file goes
//! through `publish`, which writes nowhere a gate holds.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::num::NonZeroU32;
use std::path::{self, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config;
use crate::contract::{self, ExitCode, Failure};
use crate::gate_memory::{
    self, Active, Check, Decision, Estimate, MemoryCheck, Quality, Reason, ResourceReport,
    Telemetry, mib,
};
use crate::gate_monitor::{self, Sidecar};
use crate::lock::{self, Lock};
use crate::resources::PhysicalMemory;
use crate::runner::Cancel;
use crate::state::{self, Liveness, RunFiles};
use crate::temp;

const POLL: Duration = Duration::from_millis(200);

/// How long a writer outside the gates waits for the admission transaction.
const PUBLISH_WAIT: Duration = Duration::from_secs(3);

const PUBLISH_POLL: Duration = Duration::from_millis(20);

const GATE: &str = "gate";

/// Raised when a change to the entry would make another build count it wrong.
const PROTOCOL_VERSION: u32 = 2;

/// Places are tied to their process by PID and creation time, which is only read on
/// Windows. Elsewhere one gate runs per state directory, excluded by `gate.lock` itself.
const COUNTED: bool = cfg!(windows);

const RESERVE_ATTEMPTS: usize = 64;

const BEING_ADMITTED: &str = "another gate is being admitted";

/// Why a gate was not admitted. Its refusal starts with `gate busy [<code>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RefusalCode {
    /// A gate of the same repository runs.
    Repository,
    /// Every place of the state directory is taken.
    Capacity,
    /// Another gate was being admitted at that instant.
    Admission,
    /// A running gate works in the folder this one would work in.
    Work,
    /// A running gate holds the `--json` destination.
    Output,
    /// A build that runs one gate at a time holds the state directory.
    OlderBuild,
    /// The committed memory reserved by the running gates and expected of this one exceeds
    /// the budget.
    Budget,
    /// The committed memory expected of this gate exceeds the physical memory available.
    Oom,
}

impl RefusalCode {
    const ALL: [RefusalCode; 8] = [
        RefusalCode::Repository,
        RefusalCode::Capacity,
        RefusalCode::Admission,
        RefusalCode::Work,
        RefusalCode::Output,
        RefusalCode::OlderBuild,
        RefusalCode::Budget,
        RefusalCode::Oom,
    ];

    fn prefix(self) -> String {
        let tag = match self {
            RefusalCode::Repository => "repository",
            RefusalCode::Capacity => "capacity",
            RefusalCode::Admission => "admission",
            RefusalCode::Work => "work",
            RefusalCode::Output => "output",
            RefusalCode::OlderBuild => "older-build",
            RefusalCode::Budget => "budget",
            RefusalCode::Oom => "oom",
        };
        format!("gate busy [{tag}]")
    }

    /// The code `reason` starts with, if it is an admission refusal.
    fn of(reason: &str) -> Option<RefusalCode> {
        RefusalCode::ALL
            .into_iter()
            .find(|code| reason.starts_with(&code.prefix()))
    }

    fn refusal(self, why: &str) -> Failure {
        Failure::new(ExitCode::Busy, format!("{}: {why}", self.prefix()))
    }
}

/// What admission has to say about a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdmissionReport {
    /// Why the gate was refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<RefusalCode>,
    /// The git directory that the worktrees of the gated repository share.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<PathBuf>,
    /// What the memory budget was compared with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryCheck>,
}

/// The report of a run that ended on `reason`, if admission refused it.
pub fn refusal_report(reason: &str) -> Option<AdmissionReport> {
    RefusalCode::of(reason).map(|code| AdmissionReport {
        reason_code: Some(code),
        repository: None,
        memory: None,
    })
}

/// What the running gate `run_id` was admitted with and what it has published, once its place
/// is recorded.
pub fn running_report(
    home: &Path,
    run_id: &str,
    now_unix_ms: u64,
) -> (Option<AdmissionReport>, Option<ResourceReport>) {
    let Some(holder) = read_place(&entry(&gates(home), run_id)).ok().flatten() else {
        return (None, None);
    };
    let resources = sample_of(home, &holder).map(|sample| {
        sample
            .report(now_unix_ms)
            .against(holder.estimate_bytes, holder.estimate_quality)
    });
    let admission = AdmissionReport {
        reason_code: None,
        repository: Some(holder.common_dir),
        memory: holder.memory,
    };
    (Some(admission), resources)
}

/// The sample of the gate holding `holder`: of its process, and of the profile it was admitted
/// on.
fn sample_of(home: &Path, holder: &Holder) -> Option<Sidecar> {
    gate_monitor::published(home, &holder.run_id, holder.pid, holder.process_created).filter(
        |sample| {
            let of = |recorded: &Option<String>, sampled: &str| {
                recorded.as_deref().is_none_or(|value| value == sampled)
            };
            of(&holder.project_id, &sample.subject.project_id)
                && of(&holder.plan, &sample.subject.plan)
        },
    )
}

/// What a place and its sample count for against the budget.
fn active(holder: &Holder, sample: Option<&Sidecar>, now_unix_ms: u64) -> Active {
    Active {
        estimate_bytes: holder.estimate_bytes,
        observed_peak_bytes: sample.and_then(|sample| sample.peak_bytes),
        snapshot_missing: !sample.is_some_and(|sample| sample.usable(now_unix_ms)),
    }
}

/// The gates of one state directory, as one reading of its places and samples found them.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct HomeState {
    /// Always `home`: the gates of other state directories are not seen.
    pub scope: String,
    pub max_parallel: u32,
    pub active_count: u32,
    /// Places whose owner cannot be told alive or gone.
    pub unknown_owner_count: u32,
    /// Sum of the known reservations.
    pub reserved_bytes: u64,
    /// Gates admitted without an estimate.
    pub unmeasured_active: u32,
    /// Gates whose sample is missing, stale or failed.
    pub missing_snapshot_active: u32,
    pub budget_percent: Option<u8>,
    pub budget_bytes: Option<u64>,
    pub physical_total_bytes: Option<u64>,
    pub physical_available_bytes: Option<u64>,
    pub backend: String,
    pub memory_metric: String,
    pub telemetry_status: Telemetry,
    pub gates: Vec<ActiveGate>,
}

/// Whether the process that holds a place can be told alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OwnerState {
    Alive,
    Unknown,
}

/// A gate that holds a place.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ActiveGate {
    pub run_id: String,
    pub pid: u32,
    pub owner_state: OwnerState,
    pub repository: PathBuf,
    pub project_id: Option<String>,
    pub profile_fingerprint: Option<String>,
    pub estimate_bytes: Option<u64>,
    pub estimate_quality: Option<Quality>,
    pub observed_peak_bytes: Option<u64>,
    /// The larger of the estimate and the peak; `None` while neither is known.
    pub reserved_bytes: Option<u64>,
    /// `None` when the gate has published no sample of its own, where memory is counted.
    pub resources: Option<ResourceReport>,
    /// What the run state names as under way, comma separated; absent between and outside
    /// those.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

fn phase(home: &Path, run_id: &str) -> Option<String> {
    let progress = state::read_state(&run_files(home, run_id)).ok()?.progress?;
    let under_way = progress
        .current_steps
        .unwrap_or_else(|| progress.current.into_iter().collect());
    let names: Vec<String> = under_way.into_iter().map(|step| step.name).collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// Reads the places of `home` and their samples under the admission transaction, removing
/// nothing. A place that cannot be read is an error.
pub fn inspect(
    home: &Path,
    places: NonZeroU32,
    budget_percent: Option<u8>,
    physical: &dyn Fn() -> Result<PhysicalMemory, String>,
    now_unix_ms: u64,
) -> Result<HomeState, Failure> {
    let mut found = Vec::new();
    // A home with no admission folder holds no place, and none is made to look.
    let _transaction = if home.join("admission").exists() {
        refuse_lock_in_source(home)?;
        let transaction = publication_transaction(home)?;
        if COUNTED || lock::held_exclusively(home, GATE) {
            for path in entries(&gates(home))? {
                let Some(holder) = read_place(&path)? else {
                    continue;
                };
                let owner =
                    match COUNTED.then(|| state::liveness(holder.pid, holder.process_created)) {
                        Some(Liveness::Dead) => continue,
                        Some(Liveness::Unknown) => OwnerState::Unknown,
                        Some(Liveness::Alive) | None => OwnerState::Alive,
                    };
                let sample = sample_of(home, &holder);
                found.push((holder, owner, sample));
            }
        }
        Some(transaction)
    } else {
        None
    };
    found.sort_by(|a, b| a.0.run_id.cmp(&b.0.run_id));

    let memory = physical().ok();
    let counted: Vec<Active> = found
        .iter()
        .map(|(holder, _, sample)| active(holder, sample.as_ref(), now_unix_ms))
        .collect();
    let held = gate_memory::totals(&counted);
    let count = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
    let gates = found
        .into_iter()
        .zip(&counted)
        .map(|((holder, owner_state, sample), counted)| ActiveGate {
            pid: holder.pid,
            owner_state,
            repository: holder.common_dir,
            project_id: holder.project_id,
            profile_fingerprint: holder.plan,
            estimate_bytes: holder.estimate_bytes,
            estimate_quality: holder.estimate_quality,
            observed_peak_bytes: counted.observed_peak_bytes,
            reserved_bytes: counted.reserved(),
            resources: sample
                .map(|sample| sample.report(now_unix_ms))
                .or_else(ResourceReport::uncounted)
                .map(|report| report.against(holder.estimate_bytes, holder.estimate_quality)),
            phase: phase(home, &holder.run_id),
            run_id: holder.run_id,
        })
        .collect::<Vec<_>>();
    let unknown = gates
        .iter()
        .filter(|gate| gate.owner_state == OwnerState::Unknown)
        .count();
    Ok(HomeState {
        scope: "home".to_string(),
        max_parallel: places.get(),
        active_count: count(gates.len()),
        unknown_owner_count: count(unknown),
        reserved_bytes: held.reserved_bytes,
        unmeasured_active: held.unmeasured_active,
        missing_snapshot_active: held.missing_snapshot_active,
        budget_percent,
        budget_bytes: memory
            .zip(budget_percent)
            .map(|(memory, percent)| gate_memory::budget_bytes(memory.total_bytes, percent)),
        physical_total_bytes: memory.map(|memory| memory.total_bytes),
        physical_available_bytes: memory.map(|memory| memory.available_bytes),
        backend: if COUNTED {
            gate_memory::BACKEND.to_string()
        } else {
            "unsupported".to_string()
        },
        memory_metric: gate_memory::MEMORY_METRIC.to_string(),
        telemetry_status: if memory.is_some() && held.missing_snapshot_active == 0 {
            Telemetry::Ok
        } else {
            Telemetry::Unavailable
        },
        gates,
    })
}

/// A place as `admission/gates/<run_id>.json` records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Holder {
    protocol_version: u32,
    run_id: String,
    pid: u32,
    /// Pins the PID against reuse.
    process_created: Option<u64>,
    /// The identity of the shared git directory.
    repository: String,
    /// Its canonical path, for whoever reads the refusal or the status.
    common_dir: PathBuf,
    /// The work directory, once known.
    work: Option<PathBuf>,
    /// The `--json` destination.
    output: Option<PathBuf>,
    /// Committed memory reserved for the gate; `None` when its plan has no estimate.
    estimate_bytes: Option<u64>,
    estimate_quality: Option<Quality>,
    /// The profile the estimate was read from: project and plan fingerprint.
    project_id: Option<String>,
    plan: Option<String>,
    /// What was compared to admit the gate, under a budget.
    memory: Option<MemoryCheck>,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "run {} (pid {})", self.run_id, self.pid)
    }
}

impl Holder {
    fn claims(&self) -> impl Iterator<Item = &Path> {
        [self.work.as_deref(), self.output.as_deref()]
            .into_iter()
            .flatten()
    }
}

/// What a gate is about to write outside its own run files, and the memory it is about to take.
#[derive(Default)]
pub struct Claims<'a> {
    /// `--work`.
    pub work: Option<&'a Path>,
    /// Where the work directory will be created, when no provider gives it.
    pub work_root: Option<&'a Path>,
    /// `--json`.
    pub output: Option<&'a Path>,
    /// `None` reserves and compares no memory.
    pub memory: Option<&'a MemoryDemand<'a>>,
    /// The code `admit` refused these claims with.
    pub refused: Cell<Option<RefusalCode>>,
}

/// What the plan of a candidate gate is expected to take, and what it may.
pub struct MemoryDemand<'a> {
    /// `[gate] memory_budget_percent`; `None` compares nothing.
    pub budget_percent: Option<u8>,
    pub project_id: &'a str,
    pub project_root: &'a Path,
    /// Fingerprint of the plan.
    pub plan: &'a str,
    /// Read at each attempt, under the transaction.
    pub physical: &'a dyn Fn() -> Result<PhysicalMemory, String>,
    /// What the last attempt compared, for the report of the run or of its refusal.
    pub checked: RefCell<Option<MemoryCheck>>,
}

/// One place, and its repository, until dropped.
pub struct Admission {
    home: PathBuf,
    holder: Holder,
    /// When `--wait` ends, for whatever the gate still has to wait for.
    deadline: Instant,
    finished: bool,
    /// The code `claim_work` refused with.
    refused: Option<RefusalCode>,
    /// Held until the place is recorded, so no other gate counts the places without it.
    transaction: Option<Lock>,
    /// Shared between gates where places are counted; a build that takes it exclusively
    /// runs alone.
    _barrier: Lock,
    _repository: exclusive::RepositoryLock,
}

impl Admission {
    pub fn run_id(&self) -> &str {
        &self.holder.run_id
    }

    /// Marks that the gate ran to its end and learned what it cost.
    pub fn finished(&mut self) {
        self.finished = true;
    }

    /// What was reserved for the gate, and how good that estimate is.
    pub fn estimate(&self) -> (Option<u64>, Option<Quality>) {
        (self.holder.estimate_bytes, self.holder.estimate_quality)
    }

    /// The code the gate was refused with after its admission.
    pub fn refused(&self) -> Option<RefusalCode> {
        self.refused
    }

    fn refuse(&mut self, code: RefusalCode, why: &str) -> Failure {
        self.refused = Some(code);
        code.refusal(why)
    }

    /// Records the place. Called once the run state exists, so that whoever is refused can
    /// ask for the status of the run it is told about.
    pub fn announce(&mut self) -> Result<(), Failure> {
        self.record(&self.holder)?;
        self.transaction = None;
        Ok(())
    }

    /// Takes the work directory `found`, unless another gate writes there or the path no
    /// longer names the folder that was obtained. Refused, nothing is to be written in it.
    /// The folder is held open until this returns, whatever the answer.
    pub fn claim_work(
        &mut self,
        found: &mut temp::Obtained,
        cancel: &Cancel,
    ) -> Result<(), Failure> {
        let held = found.hand_over();
        let _transaction = loop {
            match transaction(&self.home, cancel)? {
                Some(transaction) => break transaction,
                None if Instant::now() >= self.deadline => {
                    return Err(self.refuse(RefusalCode::Admission, BEING_ADMITTED));
                }
                None => thread::sleep(POLL),
            }
        };
        let mut others = places(&gates(&self.home), COUNTED)?;
        others.retain(|other| other.run_id != self.holder.run_id);
        let path = temp::resolved(found.path());
        if let Some((code, why)) = conflict(&others, Some(&path), None, None) {
            return Err(self.refuse(code, &why));
        }
        if !held.is_unchanged() {
            let why = format!("{} is not the folder that was handed out", path.display());
            return Err(self.refuse(RefusalCode::Work, &why));
        }
        let claimed = Holder {
            work: Some(path),
            ..self.holder.clone()
        };
        self.record(&claimed)?;
        self.holder = claimed;
        Ok(())
    }

    fn entry(&self) -> PathBuf {
        entry(&gates(&self.home), &self.holder.run_id)
    }

    fn record(&self, holder: &Holder) -> Result<(), Failure> {
        let entry = self.entry();
        contract::write_json_atomic(&entry, holder).map_err(|e| environment(&entry, e))
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let unannounced = self.transaction.is_some();
        // Left behind for want of the transaction, a place goes with the next gate, this
        // process being gone.
        let Some(_transaction) = self
            .transaction
            .take()
            .or_else(|| publication_transaction(&self.home).ok())
        else {
            return;
        };
        if unannounced {
            // Never announced: the id is given back unless the run wrote its state.
            let state = run_files(&self.home, &self.holder.run_id).state();
            if fs::metadata(&state).is_ok_and(|meta| meta.len() == 0) {
                let _ = fs::remove_file(&state);
            }
        }
        // Removed with the place: a place without its sample makes the next gate refuse. The
        // sample of a gate cut short stays, for a later admission to learn.
        if self.finished && !thread::panicking() {
            let _ = fs::remove_file(gate_monitor::sidecar_path(&self.home, &self.holder.run_id));
        }
        let entry = self.entry();
        if read_place(&entry).is_ok_and(|held| held.as_ref() == Some(&self.holder)) {
            let _ = fs::remove_file(entry);
        }
    }
}

struct Candidate<'a> {
    home: &'a Path,
    common_dir: PathBuf,
    repository: String,
    work: Option<PathBuf>,
    work_root: Option<PathBuf>,
    output: Option<PathBuf>,
    places: NonZeroU32,
    memory: Option<&'a MemoryDemand<'a>>,
    started: Instant,
    deadline: Instant,
}

enum Turn {
    Admitted(Box<Admission>),
    Refused(RefusalCode, String),
    /// Refused for what no gate ending can change.
    Hopeless(RefusalCode, String),
    /// Nothing to compare until a running gate publishes a newer sample.
    Late(Failure),
}

impl Turn {
    /// What a gate waits for, when that is memory.
    fn memory_wait(&self) -> Option<String> {
        match self {
            Turn::Refused(RefusalCode::Budget, why) => Some(format!("budget: {why}")),
            Turn::Refused(RefusalCode::Oom, why) => Some(format!("oom: {why}")),
            Turn::Late(failure) => Some(format!("telemetry: {}", failure.reason)),
            _ => None,
        }
    }
}

/// Takes a place for a gate of the repository whose shared git directory is `common_dir`,
/// retrying for up to `wait` seconds, and reserves for it one of the ids `next_run_id` gives.
pub fn admit(
    home: &Path,
    common_dir: &Path,
    claims: &Claims,
    places: NonZeroU32,
    wait: Option<u64>,
    cancel: &Cancel,
    next_run_id: &mut dyn FnMut() -> String,
) -> Result<Box<Admission>, Failure> {
    check_places(places, COUNTED)?;
    check_budget(
        claims.memory.and_then(|memory| memory.budget_percent),
        COUNTED,
    )?;
    let started = Instant::now();
    if let Some(output) = claims.output {
        refuse_in_home(home, &target(output))?;
    }
    let deadline = lock::deadline(wait)?;
    let candidate = Candidate {
        home,
        common_dir: temp::resolved(common_dir),
        repository: repository_key(common_dir)?,
        work: claims.work.map(temp::resolved),
        work_root: claims.work_root.map(temp::resolved),
        output: claims.output.map(target),
        places,
        memory: claims.memory,
        started,
        deadline,
    };
    let mut announced = false;
    loop {
        if cancel.is_cancelled() {
            return Err(Failure::new(
                ExitCode::Interrupted,
                "interrupted while waiting to start a gate",
            ));
        }
        let refused = |code: RefusalCode, why: String| {
            claims.refused.set(Some(code));
            Err(code.refusal(&why))
        };
        match candidate.turn(cancel, next_run_id)? {
            Turn::Admitted(admission) => return Ok(admission),
            Turn::Hopeless(code, why) => return refused(code, why),
            Turn::Refused(code, why) if Instant::now() >= candidate.deadline => {
                return refused(code, why);
            }
            Turn::Late(failure) if Instant::now() >= candidate.deadline => return Err(failure),
            waited => {
                if !announced && let Some(what) = waited.memory_wait() {
                    eprintln!("dokimasia: waiting: {what}");
                    announced = true;
                }
                thread::sleep(POLL);
            }
        }
    }
}

/// The running gate of `home` whose work directory or `--json` destination `path` touches.
/// Read without the transaction: it only says which refusal to show, nothing is allowed or
/// written on its word.
pub fn held_by(home: &Path, path: &Path) -> Option<String> {
    let path = target(path);
    running(home, COUNTED)
        .into_iter()
        .find(|holder| holder.claims().any(|claim| overlaps(claim, &path)))
        .map(|holder| holder.to_string())
}

/// The refusal of a command that would write `output` while a gate holds it.
pub fn output_busy(output: &Path, holder: &str) -> Failure {
    RefusalCode::Output.refusal(&format!("{} is in use by {holder}", output.display()))
}

/// What writes a file outside the run files.
pub enum Publisher<'a> {
    /// A gate writing the `--json` it reserved, which is its own until it is dropped.
    Gate(&'a Admission),
    /// Anything else: status, the writer of a failure, the other commands.
    Other,
}

/// Writes `value` as JSON at `output`; see `publish`.
pub fn publish_json<T: Serialize>(
    output: &Path,
    publisher: Publisher<'_>,
    value: &T,
) -> Result<(), Failure> {
    let bytes = contract::json_bytes(value).map_err(|e| environment(output, e))?;
    publish(output, publisher, &bytes)
}

/// Writes `bytes` at `output` unless that would write over something that is not the
/// writer's. Where nothing is written the reason is the failure; nothing is waited for
/// beyond `PUBLISH_WAIT`.
pub fn publish(output: &Path, publisher: Publisher<'_>, bytes: &[u8]) -> Result<(), Failure> {
    let home = state::home()?;
    publish_in(&home, output, publisher, bytes, &mut || {})
}

/// `publish` in the state directory `home`; `checked` runs once the destination is found
/// free and before the write, so a test can place another gate there.
pub fn publish_in(
    home: &Path,
    output: &Path,
    publisher: Publisher<'_>,
    bytes: &[u8],
    checked: &mut dyn FnMut(),
) -> Result<(), Failure> {
    let target = target(output);
    refuse_in_home(home, &target)?;
    refuse_lock_in_source(home)?;
    // The transaction is kept through the write: a gate that reserves `output` meanwhile
    // waits for it, and one that reserved it earlier is read here. A gate only meets the
    // destination it reserved itself.
    let _transaction = publication_transaction(home)?;
    let own = match &publisher {
        Publisher::Gate(admission) => {
            let reserved = admission.holder.output.as_deref();
            if !reserved.is_some_and(|reserved| folded(reserved) == folded(&target)) {
                return Err(Failure::new(
                    ExitCode::Environment,
                    format!("{}: this gate did not reserve it", output.display()),
                ));
            }
            Some(admission.holder.run_id.as_str())
        }
        Publisher::Other => None,
    };
    let reserved = registered(home)?.into_iter().find(|holder| {
        Some(holder.run_id.as_str()) != own && holder.claims().any(|claim| overlaps(claim, &target))
    });
    if let Some(holder) = reserved {
        return Err(output_busy(output, &holder.to_string()));
    }
    checked();
    contract::write_atomic(&target, bytes).map_err(|e| environment(output, e))
}

/// Where a file may not be written: the state directory, whatever it holds, and the
/// temporary file of another writer.
fn refuse_in_home(home: &Path, target: &Path) -> Result<(), Failure> {
    let name = target.file_name().and_then(|name| name.to_str());
    if name.is_some_and(contract::is_temporary_name) {
        return Err(Failure::new(
            ExitCode::Usage,
            format!("{}: the name is a temporary file's", target.display()),
        ));
    }
    if folded(target).starts_with(folded(&temp::resolved(home))) {
        return Err(Failure::new(
            ExitCode::Usage,
            format!(
                "{}: inside the state directory {}, which holds dokimasia's own files",
                target.display(),
                home.display()
            ),
        ));
    }
    Ok(())
}

/// Taking the transaction creates its folder and file: not where that lands in a checkout.
fn refuse_lock_in_source(home: &Path) -> Result<(), Failure> {
    let cwd = std::env::current_dir().map_err(|e| environment(home, e))?;
    let config = config::discover(&cwd).ok();
    let clients: Vec<&Path> = [
        Some(cwd.as_path()),
        config.as_deref().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    .collect();
    state::refuse_home_in_source(home, &clients)
}

/// The transaction, waited for at most `PUBLISH_WAIT`.
pub(crate) fn publication_transaction(home: &Path) -> Result<Lock, Failure> {
    let deadline = Instant::now() + PUBLISH_WAIT;
    let cancel = Cancel::new();
    loop {
        if let Some(transaction) = transaction(home, &cancel)? {
            return Ok(transaction);
        }
        if Instant::now() >= deadline {
            return Err(RefusalCode::Admission.refusal(BEING_ADMITTED));
        }
        thread::sleep(PUBLISH_POLL);
    }
}

/// The places of running gates, read without removing any. A place that cannot be read is
/// no place that can be passed over: the error is the caller's. Only under the transaction.
fn registered(home: &Path) -> Result<Vec<Holder>, Failure> {
    if !COUNTED && !lock::held_exclusively(home, GATE) {
        return Ok(Vec::new());
    }
    let mut live = Vec::new();
    for path in entries(&gates(home))? {
        let Some(holder) = read_place(&path)? else {
            continue;
        };
        if !COUNTED || state::process_alive(holder.pid, holder.process_created) {
            live.push(holder);
        }
    }
    Ok(live)
}

impl Candidate<'_> {
    /// One attempt, waiting for nothing: whatever it took is released when it is refused.
    fn turn(
        &self,
        cancel: &Cancel,
        next_run_id: &mut dyn FnMut() -> String,
    ) -> Result<Turn, Failure> {
        let gates = gates(self.home);
        if let Some(memory) = self.memory {
            // What an earlier attempt compared says nothing of this one.
            memory.checked.replace(None);
        }
        let repository = exclusive::RepositoryLock::try_take(&self.common_dir, &self.repository)
            .map_err(|e| environment(&self.common_dir, e))?;
        let Some(repository) = repository else {
            let holder = running(self.home, COUNTED)
                .into_iter()
                .find(|holder| holder.repository == self.repository);
            let common_dir = self.common_dir.display();
            let why = match holder {
                Some(holder) => format!("{holder} of this repository ({common_dir}) is running"),
                None => format!("another gate of this repository ({common_dir}) is running"),
            };
            return Ok(Turn::Refused(RefusalCode::Repository, why));
        };
        let barrier = if COUNTED {
            lock::try_shared(self.home, GATE)?
        } else {
            free(lock::acquire(self.home, GATE, GATE, None, cancel))?
        };
        let Some(barrier) = barrier else {
            let owner = lock::owner(self.home, GATE).unwrap_or_else(|| "another gate".to_string());
            let path = self.home.join("gate.lock");
            // Where places are counted, gates of this build only share that lock.
            return Ok(if COUNTED {
                Turn::Refused(
                    RefusalCode::OlderBuild,
                    format!(
                        "{owner} of a build that runs one gate at a time holds {}",
                        path.display()
                    ),
                )
            } else {
                Turn::Refused(
                    RefusalCode::Capacity,
                    format!("{owner} holds {}", path.display()),
                )
            });
        };
        let Some(transaction) = transaction(self.home, cancel)? else {
            return Ok(Turn::Refused(
                RefusalCode::Admission,
                BEING_ADMITTED.to_string(),
            ));
        };
        fs::create_dir_all(&gates).map_err(|e| environment(&gates, e))?;
        let live = places(&gates, COUNTED)?;
        if COUNTED {
            gate_monitor::reap(self.home);
        }
        if let Some((code, why)) = conflict(
            &live,
            self.work.as_deref(),
            self.work_root.as_deref(),
            self.output.as_deref(),
        ) {
            return Ok(Turn::Refused(code, why));
        }
        if live.len() >= self.places.get() as usize {
            let holders: Vec<String> = live.iter().map(Holder::to_string).collect();
            return Ok(Turn::Refused(
                RefusalCode::Capacity,
                format!(
                    "{}/{} places taken by {}",
                    live.len(),
                    self.places,
                    holders.join(", ")
                ),
            ));
        }
        let estimate = match self.memory {
            Some(memory) => match self.reservation(memory, &live)? {
                Ok(estimate) => Some(estimate),
                Err(refused) => return Ok(refused),
            },
            None => None,
        };
        let pid = std::process::id();
        let process_created = stamped(state::process_created(pid), COUNTED)?;
        let run_id = reserve(self.home, next_run_id)?;
        // The folder a gate without provider will make is its own from here on, before it exists.
        let work = self.work.clone().or_else(|| {
            let root = self.work_root.as_deref()?;
            Some(temp::reserved_child(root, &run_id))
        });
        Ok(Turn::Admitted(Box::new(Admission {
            home: self.home.to_path_buf(),
            holder: Holder {
                protocol_version: PROTOCOL_VERSION,
                run_id,
                pid,
                process_created,
                repository: self.repository.clone(),
                common_dir: self.common_dir.clone(),
                work,
                output: self.output.clone(),
                estimate_bytes: estimate.and_then(|estimate| estimate.bytes),
                estimate_quality: estimate.map(|estimate| estimate.quality),
                project_id: self.memory.map(|memory| memory.project_id.to_string()),
                plan: self.memory.map(|memory| memory.plan.to_string()),
                memory: self
                    .memory
                    .and_then(|memory| memory.checked.borrow().clone()),
            },
            deadline: self.deadline,
            finished: false,
            refused: None,
            transaction: Some(transaction),
            _barrier: barrier,
            _repository: repository,
        })))
    }

    /// What to reserve for the candidate beside the gates of `live`, or the turn that refuses
    /// it. Only under the transaction.
    fn reservation(
        &self,
        demand: &MemoryDemand,
        live: &[Holder],
    ) -> Result<Result<Estimate, Turn>, Failure> {
        let profile = gate_memory::load(self.home, demand.project_id, demand.project_root);
        let Some(percent) = demand.budget_percent else {
            // Nothing is compared, so an unreadable profile only reserves nothing.
            let profile = profile.ok().flatten();
            return Ok(Ok(gate_memory::estimate(profile.as_ref(), demand.plan)));
        };
        let estimate = gate_memory::estimate(profile?.as_ref(), demand.plan);
        let now = state::unix_ms(SystemTime::now());
        let samples: Vec<Option<Sidecar>> = live
            .iter()
            .map(|holder| sample_of(self.home, holder))
            .collect();
        let counted: Vec<Active> = live
            .iter()
            .zip(&samples)
            .map(|(holder, sample)| active(holder, sample.as_ref(), now))
            .collect();
        let physical = (demand.physical)();
        // Only their age can then be against the samples.
        let renewable = physical.is_ok()
            && samples
                .iter()
                .all(|sample| sample.as_ref().is_some_and(Sidecar::answered));
        let (decision, mut check) =
            gate_memory::decide(Some(percent), estimate, &counted, physical);
        check.profile_fingerprint = Some(demand.plan.to_string());
        check.wait_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let refused = match decision {
            Decision::Admit => Ok(estimate),
            Decision::Refuse { reason, waitable } => {
                let code = match reason {
                    Reason::Budget => RefusalCode::Budget,
                    Reason::Oom => RefusalCode::Oom,
                };
                let why = shortfall(reason, waitable, percent, &check);
                Err(if waitable {
                    Turn::Refused(code, why)
                } else {
                    Turn::Hopeless(code, why)
                })
            }
            Decision::Unavailable { why } => {
                let failure = Failure::new(
                    ExitCode::Environment,
                    format!("memory budget: committed memory cannot be compared: {why}"),
                );
                if renewable {
                    Err(Turn::Late(failure))
                } else {
                    demand.checked.replace(Some(check));
                    return Err(failure);
                }
            }
        };
        demand.checked.replace(Some(check));
        Ok(refused)
    }
}

/// Why `check` refuses its candidate, in figures.
fn shortfall(reason: Reason, waitable: bool, percent: u8, check: &MemoryCheck) -> String {
    let budget = format!(
        "the budget of {} ({percent}% of physical memory)",
        mib(check.budget_bytes)
    );
    let mut why = format!("committed memory: {} expected", mib(check.estimate_bytes));
    match reason {
        Reason::Budget => why.push_str(&format!(
            " and {} reserved by running gates exceed {budget}",
            mib(Some(check.reserved_bytes))
        )),
        Reason::Oom => {
            why.push_str(&format!(
                ", {} of physical memory available",
                mib(check.physical_available_bytes)
            ));
            if check.budget_check == Check::Failed {
                why.push_str(&format!("; {budget} is exceeded too"));
            }
        }
    }
    if !waitable {
        why.push_str("; no gate ending can make it fit the budget");
    }
    why
}

/// The lock under which places are read and taken, `None` while another gate has it.
fn transaction(home: &Path, cancel: &Cancel) -> Result<Option<Lock>, Failure> {
    free(lock::acquire(
        &home.join("admission"),
        GATE,
        "gate admission",
        None,
        cancel,
    ))
}

/// `None` where `taken` was refused because another holds the lock.
fn free(taken: Result<Lock, Failure>) -> Result<Option<Lock>, Failure> {
    match taken {
        Ok(lock) => Ok(Some(lock)),
        Err(failure) if failure.code == ExitCode::Busy => Ok(None),
        Err(failure) => Err(failure),
    }
}

fn check_places(places: NonZeroU32, counted: bool) -> Result<(), Failure> {
    if counted || places.get() == 1 {
        return Ok(());
    }
    Err(Failure::new(
        ExitCode::Usage,
        format!(
            "gate.max_parallel = {places}: more than one place needs Windows, where a place \
             is tied to its process"
        ),
    ))
}

/// A budget nothing can be compared with is refused rather than silently passed.
fn check_budget(percent: Option<u8>, counted: bool) -> Result<(), Failure> {
    if counted || percent.is_none() {
        return Ok(());
    }
    Err(Failure::new(
        ExitCode::Environment,
        "gate.memory_budget_percent needs Windows, where the memory of a gate is counted",
    ))
}

/// Where places are counted a place is written only with the creation time of its process:
/// without it a reused PID could not be told from the gate.
fn stamped(created: Option<u64>, counted: bool) -> Result<Option<u64>, Failure> {
    if counted && created.is_none() {
        return Err(Failure::new(
            ExitCode::Environment,
            "cannot read the creation time of this process: no place can be taken",
        ));
    }
    Ok(created)
}

/// Why `live` does not let a gate write `work`, create under `work_root` or write `output`.
fn conflict(
    live: &[Holder],
    work: Option<&Path>,
    work_root: Option<&Path>,
    output: Option<&Path>,
) -> Option<(RefusalCode, String)> {
    live.iter().find_map(|holder| {
        let touched = |path: &Path| holder.claims().any(|claim| overlaps(claim, path));
        if let Some(output) = output.filter(|path| touched(path)) {
            let why = format!("{} is in use by {holder}", output.display());
            return Some((RefusalCode::Output, why));
        }
        if let Some(work) = work.filter(|path| touched(path)) {
            let why = format!("{} is in use by {holder}", work.display());
            return Some((RefusalCode::Work, why));
        }
        let root = work_root?;
        let held = holder.work.as_deref()?;
        folded(root).starts_with(folded(held)).then(|| {
            let why = format!("{} lies in the work directory of {holder}", root.display());
            (RefusalCode::Work, why)
        })
    })
}

/// Whether one path is the other or lies under it, links already followed.
fn overlaps(a: &Path, b: &Path) -> bool {
    let (a, b) = (folded(a), folded(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// Windows names are compared without their case.
fn folded(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// Where writing `path` lands.
fn target(path: &Path) -> PathBuf {
    let absolute = path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    temp::resolved_write_target(&absolute)
}

fn gates(home: &Path) -> PathBuf {
    home.join("admission").join("gates")
}

fn entry(gates: &Path, run_id: &str) -> PathBuf {
    gates.join(format!("{run_id}.json"))
}

fn run_files(home: &Path, run_id: &str) -> RunFiles {
    RunFiles::new(&state::runs_dir(home), run_id)
}

/// A run id no run artefact and no place carries, reserved by creating its empty state file.
/// Only under the transaction.
fn reserve(home: &Path, next_run_id: &mut dyn FnMut() -> String) -> Result<String, Failure> {
    let runs = state::runs_dir(home);
    fs::create_dir_all(&runs).map_err(|e| environment(&runs, e))?;
    let mut artefacts = Vec::new();
    for found in fs::read_dir(&runs).map_err(|e| environment(&runs, e))? {
        let found = found.map_err(|e| environment(&runs, e))?;
        artefacts.push(found.file_name().to_string_lossy().into_owned());
    }
    for _ in 0..RESERVE_ATTEMPTS {
        let run_id = next_run_id();
        let prefix = format!("{run_id}.");
        if artefacts.iter().any(|name| name.starts_with(&prefix))
            || entry(&gates(home), &run_id).exists()
        {
            continue;
        }
        let state = run_files(home, &run_id).state();
        match OpenOptions::new().write(true).create_new(true).open(&state) {
            Ok(_) => return Ok(run_id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(environment(&state, e)),
        }
    }
    Err(environment(&runs, "no free run id"))
}

/// The entry at `path`, `None` once its gate removed it. One of another protocol is refused:
/// what it holds cannot be told.
fn read_place(path: &Path) -> Result<Option<Holder>, Failure> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(environment(path, e)),
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| environment(path, e))?;
    if value["protocol_version"] != PROTOCOL_VERSION && !left_by_first_protocol(&value) {
        return Err(environment(
            path,
            format!(
                "protocol_version {} is not {PROTOCOL_VERSION}: another dokimasia wrote this place",
                value["protocol_version"]
            ),
        ));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| environment(path, e))
}

/// A place of the first protocol whose gate is gone holds nothing, so upgrading only waits for
/// the gates still running.
fn left_by_first_protocol(value: &Value) -> bool {
    let pid = value["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok());
    value["protocol_version"] == 1
        && pid.is_some_and(|pid| {
            !(COUNTED && state::process_alive(pid, value["process_created"].as_u64()))
        })
}

fn entries(gates: &Path) -> Result<Vec<PathBuf>, Failure> {
    let listed = match fs::read_dir(gates) {
        Ok(listed) => listed,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(environment(gates, e)),
    };
    let mut paths = Vec::new();
    for found in listed {
        let path = found.map_err(|e| environment(gates, e))?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// The places held, the others removed. Only under the transaction. Where places are not
/// counted the caller holds `gate.lock` alone, so none is held.
fn places(gates: &Path, counted: bool) -> Result<Vec<Holder>, Failure> {
    let mut live = Vec::new();
    for path in entries(gates)? {
        let Some(holder) = read_place(&path)? else {
            continue;
        };
        if counted && state::process_alive(holder.pid, holder.process_created) {
            live.push(holder);
        } else if let Err(e) = fs::remove_file(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(environment(&path, e));
        }
    }
    Ok(live)
}

/// The places of running gates, read without the transaction and removing nothing. An
/// entry that cannot be read is passed over. Where places are not counted no PID is asked:
/// a place stands as long as `gate.lock` is held alone.
fn running(home: &Path, counted: bool) -> Vec<Holder> {
    if !counted && !lock::held_exclusively(home, GATE) {
        return Vec::new();
    }
    entries(&gates(home))
        .unwrap_or_default()
        .iter()
        .filter_map(|path| read_place(path).ok().flatten())
        .filter(|holder| !counted || state::process_alive(holder.pid, holder.process_created))
        .collect()
}

/// The same for every path naming one git directory, so for every worktree of a repository.
fn repository_key(common_dir: &Path) -> Result<String, Failure> {
    let id = temp::directory_id(common_dir).map_err(|e| environment(common_dir, e))?;
    let mut digest = Sha256::new();
    digest.update(id.volume.to_le_bytes());
    digest.update(id.index.to_le_bytes());
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn environment(path: &Path, error: impl fmt::Display) -> Failure {
    Failure::new(
        ExitCode::Environment,
        format!("{}: {error}", path.display()),
    )
}

#[cfg(windows)]
mod exclusive {
    use std::path::Path;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    /// A named mutex, met by every gate of the machine whatever its state directory. It
    /// belongs to the thread that took it, where the raw handle keeps this value.
    pub struct RepositoryLock(HANDLE);

    impl RepositoryLock {
        /// `None` while another gate holds it.
        pub fn try_take(_common_dir: &Path, key: &str) -> Result<Option<Self>, String> {
            let name: Vec<u16> = format!("Global\\dokimasia-gate-repository-v1-{key}")
                .encode_utf16()
                .chain([0])
                .collect();
            // SAFETY: null attributes and a NUL-terminated name.
            let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
            if handle.is_null() {
                return Err(os_error("CreateMutexW"));
            }
            // SAFETY: the handle is open.
            let failure = match unsafe { WaitForSingleObject(handle, 0) } {
                // Abandoned is taken too. It is no sign of a crashed gate to rely on: the
                // mutex dies with its last handle, and a later gate then finds a new one.
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Some(RepositoryLock(handle))),
                WAIT_TIMEOUT => Ok(None),
                _ => Err(os_error("WaitForSingleObject")),
            };
            // SAFETY: the handle is open, not owned, and closed once.
            unsafe { CloseHandle(handle) };
            failure
        }
    }

    impl Drop for RepositoryLock {
        fn drop(&mut self) {
            // SAFETY: owned by this thread since `try_take`, and closed once.
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }

    fn os_error(call: &str) -> String {
        // SAFETY: reads the calling thread's last-error value.
        format!("{call} failed: os error {}", unsafe { GetLastError() })
    }
}

#[cfg(not(windows))]
mod exclusive {
    use std::fs::{File, TryLockError};
    use std::path::Path;

    /// An advisory lock on the shared git directory itself, opened for reading only.
    pub struct RepositoryLock {
        _directory: File,
    }

    impl RepositoryLock {
        /// `None` while another gate holds it.
        pub fn try_take(common_dir: &Path, _key: &str) -> Result<Option<Self>, String> {
            let directory = File::open(common_dir).map_err(|e| e.to_string())?;
            match directory.try_lock() {
                Ok(()) => Ok(Some(RepositoryLock {
                    _directory: directory,
                })),
                Err(TryLockError::WouldBlock) => Ok(None),
                Err(TryLockError::Error(e)) => Err(e.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder under the temp dir for one test, which leaves it there.
    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dokimasia-admission-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Admits a gate of the repository `common_dir` to two places, offering `ids` in turn.
    #[cfg(windows)]
    fn admit_as(home: &Path, common_dir: &Path, ids: &[&str]) -> Box<Admission> {
        let mut offered = ids.iter();
        admit(
            home,
            common_dir,
            &Claims::default(),
            NonZeroU32::new(2).unwrap(),
            None,
            &Cancel::new(),
            &mut || offered.next().expect("an id left to offer").to_string(),
        )
        .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn two_gates_never_get_one_run_id() {
        let home = folder("collision-home");
        let mut first = admit_as(&home, &folder("collision-a"), &["same"]);
        first.announce().unwrap();
        fs::write(run_files(&home, "old").verdict(), "{}").unwrap();

        let second = admit_as(&home, &folder("collision-b"), &["same", "old", "free"]);

        assert_eq!(first.run_id(), "same");
        assert_eq!(second.run_id(), "free");
    }

    #[cfg(windows)]
    #[test]
    fn a_place_is_removed_only_by_the_gate_it_names() {
        let home = folder("lease-home");
        let mut admission = admit_as(&home, &folder("lease-a"), &["mine"]);
        admission.announce().unwrap();
        let path = entry(&gates(&home), "mine");
        let mut other = admission.holder.clone();
        other.pid += 1;
        contract::write_json_atomic(&path, &other).unwrap();

        drop(admission);

        assert!(path.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_work_claim_that_cannot_be_written_is_not_held() {
        let home = folder("claim-failed-home");
        let mut admission = admit_as(&home, &folder("claim-failed-a"), &["mine"]);
        admission.announce().unwrap();
        let path = entry(&gates(&home), "mine");
        let mut readonly = fs::metadata(&path).unwrap().permissions();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let mut found =
            temp::WorkDir::obtain_reserved(&folder("claim-failed-work"), "handed", None).unwrap();

        let claimed = admission.claim_work(&mut found, &Cancel::new());

        assert!(claimed.is_err());
        assert_eq!(admission.holder.work, None);
    }

    #[cfg(windows)]
    #[test]
    fn a_place_is_left_when_the_transaction_is_not_to_be_had() {
        let home = folder("left-home");
        let mut admission = admit_as(&home, &folder("left-a"), &["mine"]);
        admission.announce().unwrap();
        let path = entry(&gates(&home), "mine");
        let held = transaction(&home, &Cancel::new()).unwrap().unwrap();

        drop(admission);

        assert!(path.is_file());
        drop(held);
    }

    #[cfg(windows)]
    #[test]
    fn an_admission_never_announced_gives_its_run_id_back() {
        let home = folder("unannounced-home");

        drop(admit_as(&home, &folder("unannounced-a"), &["unused"]));

        assert!(!run_files(&home, "unused").state().exists());
    }

    /// Two places of this process, one of them taken for a reused PID.
    fn two_places(gates: &Path) {
        fs::create_dir_all(gates).unwrap();
        let pid = std::process::id();
        let created = state::process_created(pid);
        for (run_id, process_created) in [
            ("alive", created),
            ("reused-pid", created.map(|stamp| stamp.wrapping_add(1))),
        ] {
            let holder = Holder {
                protocol_version: PROTOCOL_VERSION,
                run_id: run_id.to_string(),
                pid,
                process_created,
                repository: String::new(),
                common_dir: PathBuf::new(),
                work: None,
                output: None,
                estimate_bytes: None,
                estimate_quality: None,
                project_id: None,
                plan: None,
                memory: None,
            };
            contract::write_json_atomic(&entry(gates, run_id), &holder).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_place_is_held_only_by_the_process_that_took_it() {
        let gates = folder("places");
        two_places(&gates);

        let held: Vec<String> = places(&gates, true)
            .unwrap()
            .into_iter()
            .map(|holder| holder.run_id)
            .collect();

        assert_eq!(held, ["alive"]);
        assert!(!entry(&gates, "reused-pid").exists());
    }

    /// A running process whose empty access list refuses a later `OpenProcess` made without
    /// `SeDebugPrivilege`. It ends when its piped stdin closes.
    #[cfg(windows)]
    fn unopenable_child() -> std::process::Child {
        use std::os::windows::io::AsRawHandle;
        use std::process::{Command, Stdio};
        use windows_sys::Win32::Security::{
            ACL, ACL_REVISION, DACL_SECURITY_INFORMATION, InitializeAcl,
            InitializeSecurityDescriptor, SECURITY_DESCRIPTOR, SetKernelObjectSecurity,
            SetSecurityDescriptorDacl,
        };

        let child = Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // SAFETY: the descriptor and its list outlive the calls, and the handle of the child
        // is open with full access.
        unsafe {
            let mut list: ACL = std::mem::zeroed();
            let mut descriptor: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let descriptor = (&raw mut descriptor).cast();
            let size = size_of::<ACL>() as u32;
            assert_ne!(InitializeAcl(&mut list, size, ACL_REVISION), 0);
            assert_ne!(InitializeSecurityDescriptor(descriptor, 1), 0);
            assert_ne!(SetSecurityDescriptorDacl(descriptor, 1, &list, 0), 0);
            let process = child.as_raw_handle();
            let applied = SetKernelObjectSecurity(process, DACL_SECURITY_INFORMATION, descriptor);
            assert_ne!(applied, 0);
        }
        child
    }

    /// Runs `probe` on a thread token without `SeDebugPrivilege`, which opens any process
    /// whatever its access list says.
    #[cfg(windows)]
    fn without_debug_privilege<T>(probe: impl FnOnce() -> T) -> T {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Security::{
            AdjustTokenPrivileges, ImpersonateSelf, LookupPrivilegeValueW, RevertToSelf,
            SE_DEBUG_NAME, SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

        // SAFETY: the token is that of this thread, closed once, and the out-pointers are live.
        unsafe {
            assert_ne!(ImpersonateSelf(SecurityImpersonation), 0);
            let mut token = std::ptr::null_mut();
            let thread = GetCurrentThread();
            assert_ne!(
                OpenThreadToken(thread, TOKEN_ADJUST_PRIVILEGES, 1, &mut token),
                0
            );
            // Zeroed attributes disable the privilege, and the call succeeds where the
            // token does not hold it.
            let mut debug: TOKEN_PRIVILEGES = std::mem::zeroed();
            debug.PrivilegeCount = 1;
            let id = &mut debug.Privileges[0].Luid;
            assert_ne!(
                LookupPrivilegeValueW(std::ptr::null(), SE_DEBUG_NAME, id),
                0
            );
            let none = std::ptr::null_mut();
            assert_ne!(
                AdjustTokenPrivileges(token, 0, &debug, 0, none, std::ptr::null_mut()),
                0
            );
            CloseHandle(token);
        }
        let found = probe();
        // SAFETY: takes no argument.
        assert_ne!(unsafe { RevertToSelf() }, 0);
        found
    }

    /// Nothing is known of a gate whose process cannot be opened: its place is neither
    /// counted free nor removed.
    #[cfg(windows)]
    #[test]
    fn a_place_of_a_process_that_cannot_be_opened_stays_a_place() {
        let mut child = unopenable_child();
        let gates = folder("unreadable-process");
        fs::create_dir_all(&gates).unwrap();
        let holder = Holder {
            protocol_version: PROTOCOL_VERSION,
            run_id: "unreadable".to_string(),
            pid: child.id(),
            process_created: Some(1),
            repository: String::new(),
            common_dir: PathBuf::new(),
            work: None,
            output: None,
            estimate_bytes: None,
            estimate_quality: None,
            project_id: None,
            plan: None,
            memory: None,
        };
        contract::write_json_atomic(&entry(&gates, "unreadable"), &holder).unwrap();

        let held = without_debug_privilege(|| places(&gates, true));
        child.kill().unwrap();
        child.wait().unwrap();

        assert_eq!(held.unwrap().len(), 1);
        assert!(entry(&gates, "unreadable").exists());
    }

    #[test]
    fn where_places_are_not_counted_a_place_runs_as_long_as_gate_lock_is_held() {
        let home = folder("uncounted-running");
        two_places(&gates(&home));
        let names = |counted| {
            let mut names: Vec<String> = running(&home, counted)
                .into_iter()
                .map(|holder| holder.run_id)
                .collect();
            names.sort();
            names
        };
        assert!(names(false).is_empty(), "nothing holds gate.lock");

        let held = lock::acquire(&home, GATE, GATE, None, &Cancel::new()).unwrap();
        let owner = home.join("gate.lock.json");
        fs::write(&owner, "{}").unwrap();

        assert_eq!(names(false), ["alive", "reused-pid"]);
        assert!(owner.is_file(), "looking must remove nothing");
        drop(held);
        assert!(names(false).is_empty());
        assert_eq!(entries(&gates(&home)).unwrap().len(), 2);
    }

    #[test]
    fn a_counted_place_needs_the_creation_time_of_its_process() {
        assert_eq!(stamped(Some(3), true).unwrap(), Some(3));
        let refused = stamped(None, true).unwrap_err();
        assert_eq!(refused.code, ExitCode::Environment);
        assert!(
            refused.reason.contains("creation time"),
            "{}",
            refused.reason
        );
        assert_eq!(stamped(None, false).unwrap(), None);
    }

    #[test]
    fn where_places_are_not_counted_one_is_admitted_and_no_pid_is_trusted() {
        assert!(check_places(NonZeroU32::MIN, false).is_ok());
        let refused = check_places(NonZeroU32::new(2).unwrap(), false).unwrap_err();
        assert_eq!(refused.code, ExitCode::Usage);
        assert!(refused.reason.contains("Windows"), "{}", refused.reason);

        let gates = folder("uncounted");
        two_places(&gates);
        assert!(places(&gates, false).unwrap().is_empty());
        assert!(entries(&gates).unwrap().is_empty());
    }

    #[test]
    fn a_memory_budget_is_refused_where_memory_is_not_counted() {
        assert!(check_budget(None, false).is_ok());
        assert!(check_budget(Some(50), true).is_ok());
        let refused = check_budget(Some(50), false).unwrap_err();
        assert_eq!(refused.code, ExitCode::Environment);
        assert!(refused.reason.contains("Windows"), "{}", refused.reason);
    }

    /// The admission of measured gates: a machine of 100 GiB of which a tenth is the budget.
    #[cfg(windows)]
    mod memory {
        use std::time::SystemTime;

        use super::*;
        use crate::gate_memory::{self, Check, Observation, ProjectProfile, Telemetry};
        use crate::gate_monitor::{Sidecar, Subject};

        const GIB: u64 = 1 << 30;

        fn roomy() -> Result<PhysicalMemory, String> {
            machine(100 * GIB)
        }

        fn machine(available_bytes: u64) -> Result<PhysicalMemory, String> {
            Ok(PhysicalMemory {
                total_bytes: 100 * GIB,
                available_bytes,
            })
        }

        /// A project known to take `peak`, if any.
        struct Project {
            id: String,
            root: PathBuf,
        }

        fn project(home: &Path, name: &str, peak: Option<u64>) -> Project {
            let root = folder(&format!("{name}-root"));
            let id = config::project_id(&root);
            // A process id can come back with the files of an earlier run.
            let _ = fs::remove_file(gate_memory::profile_path(home, &id).unwrap());
            if let Some(peak_bytes) = peak {
                let mut profile = ProjectProfile::new(&root);
                let seen = Observation {
                    run_id: "earlier".to_string(),
                    observed_at: "2030-01-01T00:00:00Z".to_string(),
                    duration_s: 1.0,
                    peak_bytes,
                    cpu_user_s: 1.0,
                    cpu_kernel_s: 1.0,
                    incomplete: None,
                };
                profile.learn("plan", seen);
                profile.save(home, &id).unwrap();
            }
            Project { id, root }
        }

        fn demand<'a>(
            project: &'a Project,
            physical: &'a dyn Fn() -> Result<PhysicalMemory, String>,
        ) -> MemoryDemand<'a> {
            MemoryDemand {
                budget_percent: Some(10),
                project_id: &project.id,
                project_root: &project.root,
                plan: "plan",
                physical,
                checked: RefCell::new(None),
            }
        }

        /// Asks a place for a gate of a repository of its own.
        fn ask(
            home: &Path,
            run_id: &str,
            demand: &MemoryDemand,
            wait: Option<u64>,
        ) -> Result<Box<Admission>, Failure> {
            let claims = Claims {
                memory: Some(demand),
                ..Claims::default()
            };
            // The repository lock is met by every test of the machine: one folder per home.
            let bench = home.file_name().unwrap().to_string_lossy();
            admit(
                home,
                &folder(&format!("{bench}-{run_id}-git")),
                &claims,
                NonZeroU32::new(8).unwrap(),
                wait,
                &Cancel::new(),
                &mut || run_id.to_string(),
            )
        }

        fn refusal(asked: Result<Box<Admission>, Failure>) -> Failure {
            asked.err().expect("admitted")
        }

        fn checked(demand: &MemoryDemand) -> MemoryCheck {
            demand.checked.borrow().clone().expect("a memory check")
        }

        fn now_ms() -> u64 {
            state::unix_ms(SystemTime::now())
        }

        /// The sample the monitor of `gate` would publish now.
        fn sample(gate: &Admission, peak_bytes: Option<u64>) -> Sidecar {
            Sidecar {
                run_id: gate.holder.run_id.clone(),
                pid: gate.holder.pid,
                process_created: gate.holder.process_created,
                subject: Subject {
                    project_id: gate.holder.project_id.clone().unwrap_or_default(),
                    root: String::new(),
                    plan: "plan".to_string(),
                },
                sequence: 1,
                sampled_at: "2030-01-01T00:00:00Z".to_string(),
                sampled_unix_ms: now_ms(),
                pending: peak_bytes.is_none(),
                duration_s: 1.0,
                peak_bytes,
                cpu_user_s: peak_bytes.map(|_| 0.0),
                cpu_kernel_s: peak_bytes.map(|_| 0.0),
                unavailable: peak_bytes.is_none().then(|| "not measured".to_string()),
            }
        }

        fn publish(home: &Path, run_id: &str, sample: &Sidecar) {
            let path = gate_monitor::sidecar_path(home, run_id);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            contract::write_json_atomic(&path, sample).unwrap();
        }

        /// Publishes the first sample of `gate` and announces it, as a gate does.
        fn start(home: &Path, gate: &mut Admission, peak_bytes: Option<u64>) {
            publish(home, gate.run_id(), &sample(gate, peak_bytes));
            gate.announce().unwrap();
        }

        /// A home of its own, emptied of what an earlier run of this process id left.
        fn home(name: &str) -> PathBuf {
            let home = folder(name);
            for left in [gates(&home), home.join("admission").join("resources")] {
                for path in entries(&left).unwrap() {
                    fs::remove_file(path).unwrap();
                }
            }
            home
        }

        #[test]
        fn two_candidates_over_the_budget_are_never_both_admitted_and_an_exact_fit_is() {
            let home = home("boundary");
            let first = project(&home, "boundary-a", Some(6 * GIB));
            let second = project(&home, "boundary-b", Some(6 * GIB));
            let third = project(&home, "boundary-c", Some(4 * GIB));

            let ahead = demand(&first, &roomy);
            let mut held = ask(&home, "first", &ahead, None).unwrap();
            let meanwhile = demand(&second, &roomy);
            let refused = refusal(ask(&home, "second", &meanwhile, None));
            assert!(
                refused.reason.contains("gate busy [admission]"),
                "{}",
                refused.reason
            );

            start(&home, &mut held, None);
            let refused = refusal(ask(&home, "second", &meanwhile, None));
            assert_eq!(refused.code, ExitCode::Busy);
            assert!(
                refused.reason.contains("gate busy [budget]"),
                "{}",
                refused.reason
            );
            let check = checked(&meanwhile);
            assert_eq!(check.reserved_bytes, 6 * GIB);
            assert_eq!(check.budget_bytes, Some(10 * GIB));
            assert_eq!(check.budget_check, Check::Failed);
            assert_eq!(check.physical_check, Check::Passed);
            assert!(!state::runs_dir(&home).join("second.state.json").exists());
            assert!(!entry(&gates(&home), "second").exists());

            ask(&home, "third", &demand(&third, &roomy), None).unwrap();
        }

        #[test]
        fn a_first_measurement_skips_both_checks_and_is_counted_as_unmeasured() {
            let home = home("first-measure");
            let new = project(&home, "first-new", None);
            let known = project(&home, "first-known", Some(GIB));
            let none_left = || machine(1);

            let newcomer = demand(&new, &none_left);
            let mut held = ask(&home, "new", &newcomer, None).unwrap();
            assert_eq!(checked(&newcomer).budget_check, Check::SkippedFirstProject);
            assert_eq!(
                checked(&newcomer).physical_check,
                Check::SkippedFirstProject
            );
            start(&home, &mut held, None);

            let measured = demand(&known, &roomy);
            ask(&home, "known", &measured, None).unwrap();
            assert_eq!(checked(&measured).unmeasured_active, 1);
            assert_eq!(checked(&measured).reserved_bytes, 0);
            // Never measured is not a measure that failed.
            assert_eq!(checked(&measured).missing_snapshot_active, 0);
        }

        #[test]
        fn a_gate_before_its_first_command_weighs_its_reservation_and_a_dead_counter_refuses() {
            let home = home("counter");
            let first = project(&home, "counter-a", Some(2 * GIB));
            let second = project(&home, "counter-b", Some(2 * GIB));
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            start(&home, &mut held, None);

            let early = demand(&second, &roomy);
            drop(ask(&home, "second", &early, None).unwrap());
            assert_eq!(checked(&early).reserved_bytes, 2 * GIB);
            assert_eq!(checked(&early).missing_snapshot_active, 0);

            let dead = Sidecar {
                pending: false,
                ..sample(&held, None)
            };
            publish(&home, "first", &dead);
            let late = demand(&second, &roomy);
            let refused = refusal(ask(&home, "second", &late, None));
            assert_eq!(refused.code, ExitCode::Environment, "{}", refused.reason);
            assert_eq!(checked(&late).missing_snapshot_active, 1);
        }

        #[test]
        fn a_gate_that_panicked_leaves_its_sample_to_be_learned_as_partial() {
            let home = home("panicked");
            let known = project(&home, "panicked-a", Some(GIB));
            let mut held = ask(&home, "first", &demand(&known, &roomy), None).unwrap();
            let left = Sidecar {
                subject: Subject {
                    project_id: known.id.clone(),
                    root: gate_memory::root_key(&known.root),
                    plan: "plan".to_string(),
                },
                ..sample(&held, Some(3 * GIB))
            };
            publish(&home, "first", &left);
            held.announce().unwrap();

            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut held = held;
                held.finished();
                panic!("a gate that panics");
            }));
            assert!(unwound.is_err());
            assert!(!entry(&gates(&home), "first").exists());
            assert!(gate_monitor::sidecar_path(&home, "first").is_file());

            // As read once the process is gone.
            let dead = Sidecar {
                process_created: left.process_created.map(|stamp| stamp + 1),
                ..left
            };
            publish(&home, "first", &dead);
            gate_monitor::reap(&home);
            assert!(!gate_monitor::sidecar_path(&home, "first").exists());
            let profile = gate_memory::load(&home, &known.id, &known.root)
                .unwrap()
                .unwrap();
            let partial = profile.plans["plan"].partial.as_ref().unwrap();
            assert_eq!(
                (partial.run_id.as_str(), partial.peak_bytes),
                ("first", 3 * GIB)
            );
        }

        #[test]
        fn a_gate_that_did_not_finish_keeps_its_sample() {
            let home = home("unfinished");
            let known = project(&home, "unfinished-a", Some(GIB));
            let mut held = ask(&home, "first", &demand(&known, &roomy), None).unwrap();
            start(&home, &mut held, Some(GIB));
            drop(held);
            assert!(!entry(&gates(&home), "first").exists());
            assert!(gate_monitor::sidecar_path(&home, "first").is_file());
        }

        #[test]
        fn a_peak_published_between_two_admissions_is_counted_by_the_second() {
            let home = home("growth");
            let first = project(&home, "growth-a", Some(2 * GIB));
            let second = project(&home, "growth-b", Some(4 * GIB));
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            start(&home, &mut held, Some(GIB));

            let before = demand(&second, &roomy);
            drop(ask(&home, "second", &before, None).unwrap());
            assert_eq!(checked(&before).reserved_bytes, 2 * GIB);

            publish(&home, "first", &sample(&held, Some(8 * GIB)));
            let after = demand(&second, &roomy);
            let refused = refusal(ask(&home, "second", &after, None));
            assert!(
                refused.reason.contains("gate busy [budget]"),
                "{}",
                refused.reason
            );
            assert_eq!(checked(&after).reserved_bytes, 8 * GIB);
        }

        #[test]
        fn a_refusal_no_waiting_can_lift_is_given_at_the_first_attempt() {
            let home = home("hopeless");
            let big = project(&home, "hopeless-big", Some(20 * GIB));
            let attempts = std::cell::Cell::new(0);
            let short = || {
                attempts.set(attempts.get() + 1);
                machine(GIB)
            };

            let both = demand(&big, &short);
            let refused = refusal(ask(&home, "both", &both, Some(60)));
            assert!(
                refused.reason.contains("gate busy [oom]"),
                "{}",
                refused.reason
            );
            assert!(refused.reason.contains("budget"), "{}", refused.reason);
            assert_eq!(checked(&both).budget_check, Check::Failed);
            assert_eq!(checked(&both).physical_check, Check::Failed);
            assert_eq!(attempts.get(), 1);

            let over = demand(&big, &roomy);
            let refused = refusal(ask(&home, "over", &over, Some(60)));
            assert!(
                refused.reason.contains("gate busy [budget]"),
                "{}",
                refused.reason
            );
        }

        #[test]
        fn a_refusal_the_end_of_a_gate_can_lift_is_retried() {
            let home = home("retried");
            let first = project(&home, "retried-a", Some(6 * GIB));
            let second = project(&home, "retried-b", Some(6 * GIB));
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            start(&home, &mut held, None);

            let (attempted, attempts) = std::sync::mpsc::channel();
            thread::scope(|scope| {
                let waiter = scope.spawn(|| {
                    let signalled = || {
                        let _ = attempted.send(());
                        roomy()
                    };
                    let waiting = demand(&second, &signalled);
                    let admitted = ask(&home, "second", &waiting, Some(60));
                    (admitted.is_ok(), checked(&waiting))
                });
                attempts.recv_timeout(Duration::from_secs(30)).unwrap();
                drop(held);
                let (admitted, check) = waiter.join().unwrap();
                assert!(admitted);
                assert_eq!(check.budget_check, Check::Passed);
                assert!(check.wait_ms > 0);
            });
        }

        #[test]
        fn unusable_telemetry_refuses_a_measured_candidate_only() {
            let home = home("telemetry");
            let first = project(&home, "telemetry-a", Some(2 * GIB));
            let second = project(&home, "telemetry-b", Some(2 * GIB));
            let new = project(&home, "telemetry-new", None);
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            held.announce().unwrap();

            let unusable = |what: &str| {
                let measured = demand(&second, &roomy);
                let refused = refusal(ask(&home, "second", &measured, None));
                assert_eq!(refused.code, ExitCode::Environment, "{what}");
                assert!(refused.reason.contains("memory"), "{}", refused.reason);
                assert_eq!(checked(&measured).telemetry_status, Telemetry::Unavailable);
            };
            unusable("no sample");
            let mut other = sample(&held, Some(GIB));
            other.process_created = other.process_created.map(|stamp| stamp + 1);
            publish(&home, "first", &other);
            unusable("the sample of another process");
            let mut stale = sample(&held, Some(GIB));
            stale.unavailable = Some("the counter failed".to_string());
            publish(&home, "first", &stale);
            unusable("a last sample that failed");

            drop(ask(&home, "newcomer", &demand(&new, &roomy), None).unwrap());

            publish(&home, "first", &sample(&held, Some(GIB)));
            let no_memory = || Err("no counter".to_string());
            let blind = demand(&second, &no_memory);
            let refused = refusal(ask(&home, "second", &blind, None));
            assert_eq!(refused.code, ExitCode::Environment);
            assert!(refused.reason.contains("no counter"), "{}", refused.reason);
        }

        #[test]
        fn a_profile_that_cannot_be_read_refuses_only_a_gate_under_a_budget() {
            let home = home("unreadable-profile");
            let known = project(&home, "unreadable-profile-a", Some(GIB));
            let path = gate_memory::profile_path(&home, &known.id).unwrap();
            fs::write(&path, "{").unwrap();

            let refused = refusal(ask(&home, "budgeted", &demand(&known, &roomy), None));
            assert_eq!(refused.code, ExitCode::Environment);
            assert!(
                refused.reason.contains("memory profile"),
                "{}",
                refused.reason
            );

            let free = MemoryDemand {
                budget_percent: None,
                ..demand(&known, &roomy)
            };
            ask(&home, "free", &free, None).unwrap();
            assert_eq!(*free.checked.borrow(), None);
        }

        #[test]
        fn a_place_holds_its_reservation_and_takes_its_sample_with_it() {
            let home = home("reservation");
            let known = project(&home, "reservation-a", Some(3 * GIB));
            let mut held = ask(&home, "first", &demand(&known, &roomy), None).unwrap();
            start(&home, &mut held, Some(GIB));

            let written = fs::read(entry(&gates(&home), "first")).unwrap();
            let written: Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(written["protocol_version"], 2);
            assert_eq!(written["estimate_bytes"], 3 * GIB);

            held.finished();
            drop(held);
            assert!(!entry(&gates(&home), "first").exists());
            assert!(!gate_monitor::sidecar_path(&home, "first").exists());
        }

        #[test]
        fn a_place_of_the_first_protocol_counts_only_while_its_gate_runs() {
            let home = home("protocol");
            let gates = gates(&home);
            fs::create_dir_all(&gates).unwrap();
            let pid = std::process::id();
            let created = state::process_created(pid);
            let write = |process_created: Option<u64>| {
                let place = serde_json::json!({
                    "protocol_version": 1,
                    "run_id": "old",
                    "pid": pid,
                    "process_created": process_created,
                    "repository": "",
                    "common_dir": "",
                    "work": null,
                    "output": null,
                });
                fs::write(entry(&gates, "old"), place.to_string()).unwrap();
            };

            write(created);
            let refused = places(&gates, true).unwrap_err();
            assert_eq!(refused.code, ExitCode::Environment);
            assert!(
                refused.reason.contains("protocol_version 1"),
                "{}",
                refused.reason
            );

            write(created.map(|stamp| stamp + 1));
            assert!(places(&gates, true).unwrap().is_empty());
        }

        /// What a measured candidate meets beside a gate that published `sample`.
        fn beside(
            name: &str,
            change: impl FnOnce(&mut Sidecar),
        ) -> (Result<(), Failure>, MemoryCheck) {
            let home = home(name);
            let first = project(&home, &format!("{name}-a"), Some(2 * GIB));
            let second = project(&home, &format!("{name}-b"), Some(2 * GIB));
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            start(&home, &mut held, Some(3 * GIB));
            let mut published = sample(&held, Some(3 * GIB));
            change(&mut published);
            publish(&home, "first", &published);

            let candidate = demand(&second, &roomy);
            let asked = ask(&home, "second", &candidate, None).map(drop);
            (asked, checked(&candidate))
        }

        fn assert_unusable((asked, check): (Result<(), Failure>, MemoryCheck)) {
            let refused = asked.unwrap_err();
            assert_eq!(refused.code, ExitCode::Environment, "{}", refused.reason);
            assert_eq!(check.missing_snapshot_active, 1, "{check:?}");
            assert_eq!(check.telemetry_status, Telemetry::Unavailable);
        }

        #[test]
        fn a_counter_that_never_answers_once_commands_run_is_missing_telemetry() {
            assert_unusable(beside("dead-counter", |sample| {
                *sample = Sidecar {
                    peak_bytes: None,
                    cpu_user_s: None,
                    cpu_kernel_s: None,
                    unavailable: Some("QueryInformationJobObject failed".to_string()),
                    ..sample.clone()
                };
            }));
        }

        #[test]
        fn a_sample_too_old_or_dated_ahead_is_not_taken_for_fresh() {
            for (name, sampled) in [("old", now_ms() - 60_000), ("ahead", now_ms() + 60_000)] {
                let (asked, check) = beside(name, |sample| sample.sampled_unix_ms = sampled);
                // Its peak still counts: only its freshness is in doubt.
                assert_eq!(check.reserved_bytes, 3 * GIB, "{check:?}");
                assert_unusable((asked, check));
            }
            let (asked, check) = beside("recent", |sample| sample.sampled_unix_ms -= 2_000);
            assert!(asked.is_ok(), "{:?}", asked.err().map(|f| f.reason));
            assert_eq!(check.missing_snapshot_active, 0);
        }

        /// A held gate whose last sample, taken a minute ago, is `change`d, and a candidate
        /// that asks beside it; `attempted` runs at each attempt, once the samples are read.
        fn beside_late(
            name: &str,
            change: impl FnOnce(&mut Sidecar),
            wait: Option<u64>,
            attempted: impl Fn(&Path, &Admission),
        ) -> (Result<(), Failure>, MemoryCheck) {
            let home = home(name);
            let first = project(&home, &format!("{name}-a"), Some(2 * GIB));
            let second = project(&home, &format!("{name}-b"), Some(2 * GIB));
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            start(&home, &mut held, Some(3 * GIB));
            let mut published = sample(&held, Some(3 * GIB));
            published.sampled_unix_ms -= 60_000;
            change(&mut published);
            publish(&home, "first", &published);

            let physical = || {
                attempted(&home, &held);
                roomy()
            };
            let candidate = demand(&second, &physical);
            let asked = ask(&home, "second", &candidate, wait).map(drop);
            (asked, checked(&candidate))
        }

        #[test]
        fn a_late_sample_renewed_while_waiting_admits_the_candidate() {
            let attempts = std::cell::Cell::new(0);
            let (asked, check) = beside_late(
                "renewed",
                |_| {},
                Some(60),
                |home, held| {
                    attempts.set(attempts.get() + 1);
                    if attempts.get() == 1 {
                        publish(home, held.run_id(), &sample(held, Some(3 * GIB)));
                    }
                },
            );
            assert!(asked.is_ok(), "{:?}", asked.err().map(|f| f.reason));
            assert_eq!(attempts.get(), 2);
            assert_eq!(check.budget_check, Check::Passed);
        }

        #[test]
        fn a_sample_still_late_at_the_end_of_the_wait_is_an_environment_error() {
            let started = Instant::now();
            let attempts = std::cell::Cell::new(0);
            let count = |_: &Path, _: &Admission| attempts.set(attempts.get() + 1);
            let asked = beside_late("never-renewed", |_| {}, Some(1), count);
            assert!(started.elapsed() >= Duration::from_secs(1));
            assert!(attempts.get() > 1, "{}", attempts.get());
            assert!(asked.1.wait_ms >= 1000, "{:?}", asked.1);
            assert_unusable(asked);
        }

        #[test]
        fn telemetry_that_no_newer_sample_repairs_is_not_waited_for() {
            let attempts = std::cell::Cell::new(0);
            let count = |_: &Path, _: &Admission| attempts.set(attempts.get() + 1);
            let failed = |sample: &mut Sidecar| {
                sample.unavailable = Some("the counter failed".to_string());
            };
            assert_unusable(beside_late("failed-late", failed, Some(60), count));
            assert_eq!(attempts.get(), 1);
        }

        #[test]
        fn a_sample_of_another_profile_than_the_place_holds_is_not_counted_as_its_own() {
            assert_unusable(beside("other-plan", |sample| {
                sample.subject.plan = "another".to_string();
            }));
        }

        #[test]
        fn the_place_records_the_profile_it_was_admitted_on() {
            let home = home("profile-key");
            let known = project(&home, "profile-key-a", Some(GIB));
            let mut held = ask(&home, "first", &demand(&known, &roomy), None).unwrap();
            start(&home, &mut held, None);

            let written = fs::read(entry(&gates(&home), "first")).unwrap();
            let written: Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(written["project_id"], known.id.as_str());
            assert_eq!(written["plan"], "plan");
            assert_eq!(written["estimate_quality"], "complete");
            assert_eq!(written["memory"]["budget_check"], "passed");
        }

        #[test]
        fn the_home_view_counts_what_admission_counts_and_removes_nothing() {
            let home = home("view");
            let known = project(&home, "view-a", Some(2 * GIB));
            let new = project(&home, "view-b", None);
            let mut first = ask(&home, "first", &demand(&known, &roomy), None).unwrap();
            start(&home, &mut first, Some(3 * GIB));
            let mut second = ask(&home, "second", &demand(&new, &roomy), None).unwrap();
            start(&home, &mut second, None);
            let gone = Holder {
                run_id: "gone".to_string(),
                process_created: first.holder.process_created.map(|stamp| stamp + 1),
                ..first.holder.clone()
            };
            contract::write_json_atomic(&entry(&gates(&home), "gone"), &gone).unwrap();

            let under_way = |name: &str| crate::gate::Started {
                name: name.to_string(),
                unix_s: 0,
            };
            let project = contract::Project {
                root: String::new(),
                id: String::new(),
                config_md5: String::new(),
            };
            let mut grouped =
                state::RunState::for_current_process("second", "gate", project, SystemTime::now());
            grouped.progress = Some(crate::gate::Progress {
                steps: Vec::new(),
                current: Some(under_way("lint")),
                current_steps: Some(vec![under_way("lint"), under_way("unit")]),
                timeout_s: None,
                deadline_unix_s: None,
            });
            state::write_state(&run_files(&home, "second"), &grouped).unwrap();

            let places = NonZeroU32::new(4).unwrap();
            let view = inspect(&home, places, Some(10), &roomy, now_ms()).unwrap();
            assert!(entry(&gates(&home), "gone").is_file());
            assert_eq!(view.scope, "home");
            assert_eq!((view.active_count, view.max_parallel), (2, 4));
            assert_eq!(view.reserved_bytes, 3 * GIB);
            assert_eq!(view.unmeasured_active, 1);
            assert_eq!(view.missing_snapshot_active, 0);
            assert_eq!(view.budget_bytes, Some(10 * GIB));
            assert_eq!(view.telemetry_status, Telemetry::Ok);
            let found = |run_id: &str| view.gates.iter().find(|g| g.run_id == run_id).unwrap();
            let measured = found("first");
            assert_eq!(measured.project_id.as_deref(), Some(known.id.as_str()));
            assert_eq!(measured.estimate_bytes, Some(2 * GIB));
            assert_eq!(measured.observed_peak_bytes, Some(3 * GIB));
            assert_eq!(measured.reserved_bytes, Some(3 * GIB));
            let report = measured.resources.as_ref().unwrap();
            assert!(!report.stale);
            assert_eq!(report.over_estimate_bytes, Some(GIB));
            assert_eq!(measured.phase, None);
            let unmeasured = found("second");
            assert_eq!(unmeasured.phase.as_deref(), Some("lint, unit"));
            assert_eq!(unmeasured.reserved_bytes, None);
            assert_eq!(unmeasured.estimate_bytes, None);

            let later = inspect(&home, places, None, &roomy, now_ms() + 60_000).unwrap();
            assert_eq!(later.budget_bytes, None);
            assert_eq!(later.missing_snapshot_active, 2);
            assert!(
                later
                    .gates
                    .iter()
                    .all(|g| g.resources.as_ref().unwrap().stale)
            );
        }

        #[test]
        fn a_place_of_an_unknown_owner_keeps_its_reservation_and_its_sample() {
            let home = home("unknown-owner");
            let first = project(&home, "unknown-owner-a", Some(6 * GIB));
            let second = project(&home, "unknown-owner-b", Some(6 * GIB));
            let mut held = ask(&home, "first", &demand(&first, &roomy), None).unwrap();
            start(&home, &mut held, Some(6 * GIB));
            // A running process with no creation time on record cannot be told from a
            // reused PID, at any privilege level.
            let place = Holder {
                process_created: None,
                ..held.holder.clone()
            };
            contract::write_json_atomic(&entry(&gates(&home), "first"), &place).unwrap();
            let mut published = Sidecar {
                process_created: None,
                ..sample(&held, Some(6 * GIB))
            };
            // A sample that could be learned, so only its owner keeps it.
            published.subject.root = gate_memory::root_key(&first.root);
            publish(&home, "first", &published);

            let candidate = demand(&second, &roomy);
            let refused = refusal(ask(&home, "second", &candidate, None));
            assert!(
                refused.reason.contains("gate busy [budget]"),
                "{}",
                refused.reason
            );
            assert_eq!(checked(&candidate).reserved_bytes, 6 * GIB);
            assert!(gate_monitor::sidecar_path(&home, "first").is_file());
            let places = NonZeroU32::new(4).unwrap();
            let view = inspect(&home, places, Some(10), &roomy, now_ms()).unwrap();
            assert_eq!(view.unknown_owner_count, 1);
            assert_eq!(view.gates[0].owner_state, OwnerState::Unknown);
        }

        #[test]
        fn a_view_of_places_that_cannot_be_read_is_an_error() {
            let home = home("view-unreadable");
            let gates = gates(&home);
            fs::create_dir_all(&gates).unwrap();
            let unknown = entry(&gates, "r");
            fs::write(&unknown, r#"{"protocol_version":99,"run_id":"r"}"#).unwrap();

            let places = NonZeroU32::new(1).unwrap();
            let refused = inspect(&home, places, None, &roomy, now_ms()).unwrap_err();
            assert_eq!(refused.code, ExitCode::Environment);
            assert!(
                refused.reason.contains("protocol_version 99"),
                "{}",
                refused.reason
            );
            assert!(unknown.is_file());
        }
    }
}
