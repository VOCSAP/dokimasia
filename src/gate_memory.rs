//! What a gate costs in memory, learned per project and per plan, and the rule that compares
//! it with what the user allows. Memory is the committed memory of the whole process tree,
//! not resident memory.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{self, Report};
use crate::contract::{self, ExitCode, Failure};
use crate::gate::{BaselineMode, StepKind};
use crate::resources::PhysicalMemory;

/// Format of a profile file, and the meaning of the bytes it holds.
pub const PROFILE_VERSION: u32 = 1;
/// Increased when one plan comes to mean different work.
pub const PLAN_VERSION: u32 = 1;
pub const BACKEND: &str = "windows_job";
pub const MEMORY_METRIC: &str = "windows_job_commit";

/// What of a validated plan changes the work of its process tree. Step and group names are
/// not part of it, and no value holds a generated path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanIdentity {
    /// `PLAN_VERSION`.
    pub version: u32,
    pub platform: &'static str,
    /// The steps of one wave run at the same time, the waves one after the other.
    pub waves: Vec<Vec<PlanStep>>,
    pub env_set: BTreeMap<String, String>,
    pub purge_prefixes: Vec<String>,
    pub purge_exact: Vec<String>,
    pub toolchain: Vec<ToolProbe>,
    pub carry_git_paths: Vec<String>,
    pub rerun_argv: Vec<String>,
    pub timeout_min: Option<u32>,
    pub baseline: BaselineMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanStep {
    pub kind: StepKind,
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub document: Option<String>,
    pub report: Option<Report>,
    pub rerun_on_base: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolProbe {
    pub probe: Vec<String>,
    pub equals_file: Option<String>,
    pub matches: Option<String>,
}

impl PlanIdentity {
    /// SHA-256 of the canonical JSON form, the same in every process.
    pub fn fingerprint(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("a plan identity holds only plain values");
        format!("{:x}", Sha256::digest(&bytes))
    }
}

/// One measured run of a plan.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub run_id: String,
    pub observed_at: String,
    pub duration_s: f64,
    pub peak_bytes: u64,
    pub cpu_user_s: f64,
    pub cpu_kernel_s: f64,
    /// Why the work or its measure is not whole; absent for a complete run.
    pub incomplete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanProfile {
    pub complete: Option<Observation>,
    /// The highest incomplete observation since `complete`.
    pub partial: Option<Observation>,
    pub last: Observation,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectProfile {
    pub version: u32,
    pub backend: String,
    pub memory_metric: String,
    /// Canonical project root, to catch two projects that share an id.
    pub root: String,
    /// `PLAN_VERSION` of the last run learned.
    pub plan_version: u32,
    /// How many runs have been learned.
    pub sequence: u64,
    /// The highest peak ever observed for this project, on any plan.
    pub maximum: Option<ProjectMaximum>,
    /// Keyed by plan fingerprint.
    pub plans: BTreeMap<String, PlanProfile>,
}

/// A project's highest peak and the run it comes from.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMaximum {
    pub peak_bytes: u64,
    /// Fingerprint of the plan that reached it.
    pub plan: String,
    pub run_id: String,
    pub observed_at: String,
    /// `ProjectProfile::sequence` once it was learned.
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    /// The last complete run of this plan.
    Complete,
    /// An incomplete run of this plan: the whole run costs at least this.
    LowerBound,
    /// The project's highest peak, on other plans.
    InheritedUnqualified,
    Unmeasured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    /// `None` exactly when `quality` is `Unmeasured`.
    pub bytes: Option<u64>,
    pub quality: Quality,
}

impl ProjectProfile {
    pub fn new(root: &Path) -> ProjectProfile {
        ProjectProfile {
            version: PROFILE_VERSION,
            backend: BACKEND.to_string(),
            memory_metric: MEMORY_METRIC.to_string(),
            root: root_key(root),
            plan_version: PLAN_VERSION,
            sequence: 0,
            maximum: None,
            plans: BTreeMap::new(),
        }
    }

    /// An incomplete observation never lowers the last complete one. A run already learned
    /// for its plan is not learned twice, and one older than the last complete run of that
    /// plan only counts for the project's maximum.
    pub fn learn(&mut self, plan: &str, observation: Observation) {
        let known = self.plans.get(plan);
        let of_maximum = self
            .maximum
            .as_ref()
            .is_some_and(|maximum| maximum.run_id == observation.run_id);
        let of_plan = known.is_some_and(|known| {
            [&known.complete, &known.partial]
                .into_iter()
                .flatten()
                .chain([&known.last])
                .any(|seen| seen.run_id == observation.run_id)
        });
        if of_maximum || of_plan {
            return;
        }
        let stale = known
            .and_then(|known| known.complete.as_ref())
            .is_some_and(|complete| observation.observed_at < complete.observed_at);
        let highest = self.maximum.as_ref().map(|maximum| maximum.peak_bytes);
        let raises = highest.is_none_or(|highest| highest < observation.peak_bytes);
        // Nothing would remember this run: counting it would count its replay again.
        if stale && !raises {
            return;
        }
        self.sequence += 1;
        self.plan_version = PLAN_VERSION;
        if raises {
            self.maximum = Some(ProjectMaximum {
                peak_bytes: observation.peak_bytes,
                plan: plan.to_string(),
                run_id: observation.run_id.clone(),
                observed_at: observation.observed_at.clone(),
                sequence: self.sequence,
            });
        }
        if stale {
            return;
        }
        let known = self
            .plans
            .entry(plan.to_string())
            .or_insert_with(|| PlanProfile {
                complete: None,
                partial: None,
                last: observation.clone(),
            });
        if observation.incomplete.is_none() {
            known
                .partial
                .take_if(|partial| partial.observed_at <= observation.observed_at);
            known.complete = Some(observation.clone());
        } else if known
            .partial
            .as_ref()
            .is_none_or(|partial| partial.peak_bytes < observation.peak_bytes)
        {
            known.partial = Some(observation.clone());
        }
        known.last = observation;
    }

    /// What `learn` keeps true. `estimate` relies on it: a file that breaks it could reopen
    /// the first run exemption or be inherited from too low.
    fn consistent(&self) -> bool {
        let highest = self.maximum.as_ref().map(|maximum| maximum.peak_bytes);
        self.plans.is_empty() == highest.is_none()
            && self.plans.values().all(|known| {
                let complete = known.complete.as_ref();
                let partial = known.partial.as_ref();
                complete.is_none_or(|seen| seen.incomplete.is_none())
                    && partial.is_none_or(|seen| seen.incomplete.is_some())
                    && (complete.is_some() || partial.is_some())
                    && [complete, partial, Some(&known.last)]
                        .into_iter()
                        .flatten()
                        .all(|seen| highest >= Some(seen.peak_bytes))
            })
    }

    /// The plan version this profile was learned with, when it is not this build's: no
    /// fingerprint of this build names one of its plans.
    pub fn outdated_plan_version(&self) -> Option<u32> {
        (!self.plans.is_empty() && self.plan_version != PLAN_VERSION).then_some(self.plan_version)
    }

    pub fn save(&self, home: &Path, project_id: &str) -> Result<(), Failure> {
        let path = profile_path(home, project_id)?;
        let folder = path.parent().expect("a profile is in a folder");
        fs::create_dir_all(folder)
            .and_then(|()| contract::write_json_atomic(&path, self))
            .map_err(|e| {
                Failure::new(
                    ExitCode::Environment,
                    format!("memory profile {}: {e}", path.display()),
                )
            })
    }
}

/// What a run of `plan` is expected to need.
pub fn estimate(profile: Option<&ProjectProfile>, plan: &str) -> Estimate {
    let own = profile
        .and_then(|profile| profile.plans.get(plan))
        .and_then(|known| {
            let complete = known.complete.as_ref().map(|o| o.peak_bytes);
            match known.partial.as_ref().map(|o| o.peak_bytes) {
                Some(partial) if complete.is_none_or(|complete| partial > complete) => {
                    Some((partial, Quality::LowerBound))
                }
                _ => complete.map(|complete| (complete, Quality::Complete)),
            }
        });
    let inherited = || {
        profile
            .and_then(|profile| profile.maximum.as_ref())
            .map(|maximum| (maximum.peak_bytes, Quality::InheritedUnqualified))
    };
    match own.or_else(inherited) {
        Some((bytes, quality)) => Estimate {
            bytes: Some(bytes),
            quality,
        },
        None => Estimate {
            bytes: None,
            quality: Quality::Unmeasured,
        },
    }
}

pub fn profile_path(home: &Path, project_id: &str) -> Result<PathBuf, Failure> {
    if !config::is_project_id(project_id) {
        return Err(Failure::new(
            ExitCode::Environment,
            format!("memory profile: {project_id:?} is not a project id"),
        ));
    }
    Ok(home
        .join("resources")
        .join("gate")
        .join(format!("{project_id}.json")))
}

pub(crate) fn root_key(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// `None` when the project has no profile. A file that cannot be read, is not one of this
/// version or belongs to another root is an error, never an absence.
pub fn load(home: &Path, project_id: &str, root: &Path) -> Result<Option<ProjectProfile>, Failure> {
    /// Read first: another version may not have the fields of this one.
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }

    let path = profile_path(home, project_id)?;
    let broken = |why: String| {
        Failure::new(
            ExitCode::Environment,
            format!("memory profile {}: {why}", path.display()),
        )
    };
    let bytes = match fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        read => read.map_err(|e| broken(e.to_string()))?,
    };
    let header: Header = serde_json::from_slice(&bytes).map_err(|e| broken(e.to_string()))?;
    if header.version != PROFILE_VERSION {
        return Err(broken(format!(
            "version {}, this build reads version {PROFILE_VERSION}",
            header.version
        )));
    }
    let profile: ProjectProfile =
        serde_json::from_slice(&bytes).map_err(|e| broken(e.to_string()))?;
    if profile.backend != BACKEND || profile.memory_metric != MEMORY_METRIC {
        return Err(broken(format!(
            "counts {} on {}, not {MEMORY_METRIC} on {BACKEND}",
            profile.memory_metric, profile.backend
        )));
    }
    if profile.root != root_key(root) {
        return Err(broken(format!("belongs to the root {}", profile.root)));
    }
    if !profile.consistent() {
        return Err(broken("its figures contradict each other".to_string()));
    }
    Ok(Some(profile))
}

/// A gate that holds a place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Active {
    /// What was reserved when it was admitted.
    pub estimate_bytes: Option<u64>,
    /// The highest peak it has published.
    pub observed_peak_bytes: Option<u64>,
    /// Its published measure is missing or unusable.
    pub snapshot_missing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Reservations and candidate together exceed the budget.
    Budget,
    /// The candidate exceeds the memory available now.
    Oom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Admit,
    Refuse {
        reason: Reason,
        /// False when the candidate alone exceeds the budget: no gate ending can help.
        waitable: bool,
    },
    /// What the comparison needs cannot be read.
    Unavailable {
        why: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    Passed,
    Failed,
    SkippedDisabled,
    SkippedFirstProject,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Telemetry {
    Ok,
    Unavailable,
}

/// The figures one admission decision was taken on.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct MemoryCheck {
    pub enabled: bool,
    pub profile_fingerprint: Option<String>,
    pub estimate_bytes: Option<u64>,
    pub estimate_quality: Quality,
    /// Sum, over the active gates, of the larger of their reservation and published peak.
    pub reserved_bytes: u64,
    /// Active gates admitted without an estimate, counted until they end.
    pub unmeasured_active: u32,
    pub missing_snapshot_active: u32,
    pub physical_total_bytes: Option<u64>,
    pub physical_available_bytes: Option<u64>,
    pub budget_bytes: Option<u64>,
    pub budget_check: Check,
    pub physical_check: Check,
    pub wait_ms: u64,
    pub telemetry_status: Telemetry,
}

impl Active {
    /// What the gate counts for: the larger of its reservation and published peak.
    pub fn reserved(&self) -> Option<u64> {
        self.estimate_bytes.max(self.observed_peak_bytes)
    }
}

/// What the gates holding a place add up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub reserved_bytes: u64,
    pub unmeasured_active: u32,
    pub missing_snapshot_active: u32,
}

pub fn totals(active: &[Active]) -> Totals {
    let count = |is: fn(&Active) -> bool| active.iter().filter(|gate| is(gate)).count() as u32;
    Totals {
        reserved_bytes: active.iter().fold(0, |sum: u64, gate| {
            sum.saturating_add(gate.reserved().unwrap_or(0))
        }),
        unmeasured_active: count(|gate| gate.estimate_bytes.is_none()),
        missing_snapshot_active: count(|gate| gate.snapshot_missing),
    }
}

/// `percent` of `total_bytes`.
pub fn budget_bytes(total_bytes: u64, percent: u8) -> u64 {
    (u128::from(total_bytes) * u128::from(percent) / 100) as u64
}

/// A memory figure for people; an unknown one never reads as zero.
pub(crate) fn mib(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => format!("{} MiB", bytes >> 20),
        None => "unknown".to_string(),
    }
}

/// Admits when the reservations plus the candidate fit the budget, and the candidate alone
/// fits the available memory. Nothing is compared without a budget, or for a project that
/// was never measured. `profile_fingerprint` and `wait_ms` are left to the caller.
pub fn decide(
    percent: Option<u8>,
    estimate: Estimate,
    active: &[Active],
    memory: Result<PhysicalMemory, String>,
) -> (Decision, MemoryCheck) {
    let seen = memory.as_ref().ok().copied();
    let held = totals(active);
    let missing = held.missing_snapshot_active;
    let mut check = MemoryCheck {
        enabled: percent.is_some(),
        profile_fingerprint: None,
        estimate_bytes: estimate.bytes,
        estimate_quality: estimate.quality,
        reserved_bytes: held.reserved_bytes,
        unmeasured_active: held.unmeasured_active,
        missing_snapshot_active: missing,
        physical_total_bytes: seen.map(|memory| memory.total_bytes),
        physical_available_bytes: seen.map(|memory| memory.available_bytes),
        budget_bytes: seen
            .zip(percent)
            .map(|(memory, percent)| budget_bytes(memory.total_bytes, percent)),
        budget_check: Check::SkippedDisabled,
        physical_check: Check::SkippedDisabled,
        wait_ms: 0,
        telemetry_status: if seen.is_some() && missing == 0 {
            Telemetry::Ok
        } else {
            Telemetry::Unavailable
        },
    };
    let Some(percent) = percent else {
        return (Decision::Admit, check);
    };
    let Some(needed) = estimate.bytes else {
        check.budget_check = Check::SkippedFirstProject;
        check.physical_check = Check::SkippedFirstProject;
        return (Decision::Admit, check);
    };
    let why = match memory {
        Ok(memory) if missing == 0 => {
            let budget = budget_bytes(memory.total_bytes, percent);
            let fits = check
                .reserved_bytes
                .checked_add(needed)
                .is_some_and(|sum| sum <= budget);
            let available = needed <= memory.available_bytes;
            let verdict = |passed| if passed { Check::Passed } else { Check::Failed };
            check.budget_check = verdict(fits);
            check.physical_check = verdict(available);
            let refused = |reason| Decision::Refuse {
                reason,
                waitable: needed <= budget,
            };
            let decision = match (fits, available) {
                (_, false) => refused(Reason::Oom),
                (false, true) => refused(Reason::Budget),
                (true, true) => Decision::Admit,
            };
            return (decision, check);
        }
        Ok(_) => format!("{missing} running gate(s) without a usable memory measure"),
        Err(why) => why,
    };
    check.budget_check = Check::Unavailable;
    check.physical_check = Check::Unavailable;
    (Decision::Unavailable { why }, check)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Measured,
    /// No counter on this platform.
    Unsupported,
    Unavailable,
}

/// The cost of one gate run, as its JSON reports it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
pub struct ResourceReport {
    pub backend: String,
    pub memory_metric: String,
    pub availability: Availability,
    pub peak_memory_bytes: Option<u64>,
    pub cpu_user_s: Option<f64>,
    pub cpu_kernel_s: Option<f64>,
    pub sampled_at: Option<String>,
    pub sample_age_ms: Option<u64>,
    /// The final snapshot of the gate's process tree was read.
    pub measurement_complete: bool,
    /// Every planned phase ran to its end.
    pub workload_complete: bool,
    /// The sample of a running gate is too old, or dated in the future: its figures may be
    /// out of date.
    pub stale: bool,
    /// What was reserved for the gate when it was admitted.
    pub estimate_bytes: Option<u64>,
    pub estimate_quality: Option<Quality>,
    /// How far the peak went past the reservation; `None` while either is unknown.
    pub over_estimate_bytes: Option<u64>,
}

impl ResourceReport {
    /// What stands for the figures of a run where nothing counts them; `None` where
    /// something does, and a missing report says nothing was sampled.
    pub fn uncounted() -> Option<Self> {
        (!cfg!(windows)).then(|| ResourceReport {
            backend: "unsupported".to_string(),
            memory_metric: MEMORY_METRIC.to_string(),
            availability: Availability::Unsupported,
            peak_memory_bytes: None,
            cpu_user_s: None,
            cpu_kernel_s: None,
            sampled_at: None,
            sample_age_ms: None,
            measurement_complete: false,
            workload_complete: false,
            stale: false,
            estimate_bytes: None,
            estimate_quality: None,
            over_estimate_bytes: None,
        })
    }

    /// The report of a gate admitted with `estimate_bytes` of `quality` reserved.
    pub fn against(mut self, estimate_bytes: Option<u64>, quality: Option<Quality>) -> Self {
        self.estimate_bytes = estimate_bytes;
        self.estimate_quality = quality;
        self.over_estimate_bytes = self
            .peak_memory_bytes
            .zip(estimate_bytes)
            .map(|(peak, estimate)| peak.saturating_sub(estimate));
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const GIB: u64 = 1 << 30;

    /// Each call is a run of its own, all of one second.
    fn seen(peak_bytes: u64, incomplete: Option<&str>) -> Observation {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        Observation {
            run_id: format!("r{}", RUNS.fetch_add(1, Ordering::Relaxed)),
            observed_at: "2030-01-01T00:00:00Z".to_string(),
            duration_s: 1.0,
            peak_bytes,
            cpu_user_s: 0.5,
            cpu_kernel_s: 0.25,
            incomplete: incomplete.map(str::to_string),
        }
    }

    fn of(bytes: u64, quality: Quality) -> Estimate {
        Estimate {
            bytes: Some(bytes),
            quality,
        }
    }

    const UNMEASURED: Estimate = Estimate {
        bytes: None,
        quality: Quality::Unmeasured,
    };

    fn profile() -> ProjectProfile {
        ProjectProfile::new(Path::new("/path/to/project"))
    }

    #[test]
    fn each_plan_keeps_its_own_estimate_and_a_new_one_inherits_the_project_maximum() {
        let mut p = profile();
        assert_eq!(estimate(None, "a"), UNMEASURED);
        assert_eq!(estimate(Some(&p), "a"), UNMEASURED);

        p.learn("a", seen(2 * GIB, None));
        assert_eq!(estimate(Some(&p), "a"), of(2 * GIB, Quality::Complete));
        assert_eq!(
            estimate(Some(&p), "b"),
            of(2 * GIB, Quality::InheritedUnqualified)
        );

        p.learn("b", seen(6 * GIB, None));
        assert_eq!(estimate(Some(&p), "b"), of(6 * GIB, Quality::Complete));
        assert_eq!(estimate(Some(&p), "a"), of(2 * GIB, Quality::Complete));
    }

    #[test]
    fn a_partial_run_never_lowers_the_last_complete_peak() {
        let mut p = profile();
        p.learn("a", seen(6 * GIB, None));

        p.learn("a", seen(2 * GIB, Some("timeout")));
        assert_eq!(estimate(Some(&p), "a"), of(6 * GIB, Quality::Complete));

        p.learn("a", seen(8 * GIB, Some("interrupted")));
        p.learn("a", seen(7 * GIB, Some("interrupted")));
        assert_eq!(estimate(Some(&p), "a"), of(8 * GIB, Quality::LowerBound));
        assert_eq!(p.plans["a"].last.peak_bytes, 7 * GIB);

        p.learn("a", seen(3 * GIB, None));
        assert_eq!(estimate(Some(&p), "a"), of(3 * GIB, Quality::Complete));
    }

    #[test]
    fn a_partial_run_alone_is_a_lower_bound_that_other_plans_inherit() {
        let mut p = profile();
        p.learn("a", seen(2 * GIB, Some("spawn failed")));
        assert_eq!(estimate(Some(&p), "a"), of(2 * GIB, Quality::LowerBound));
        assert_eq!(
            estimate(Some(&p), "b"),
            of(2 * GIB, Quality::InheritedUnqualified)
        );
    }

    #[test]
    fn the_project_maximum_survives_a_lighter_run_of_the_heaviest_plan() {
        let mut p = profile();
        p.learn("a", seen(6 * GIB, None));
        p.learn("a", seen(3 * GIB, None));
        assert_eq!(
            estimate(Some(&p), "b"),
            of(6 * GIB, Quality::InheritedUnqualified)
        );
    }

    fn at(second: u8, mut observation: Observation) -> Observation {
        observation.observed_at = format!("2030-01-01T00:00:{second:02}Z");
        observation
    }

    #[test]
    fn an_observation_older_than_the_last_complete_run_does_not_stand_for_the_plan() {
        let mut p = profile();
        let whole = at(2, seen(4 * GIB, None));
        p.learn("a", whole.clone());
        let learned = p.clone();

        let mut again = at(3, seen(6 * GIB, Some("gate killed")));
        again.run_id = whole.run_id.clone();
        p.learn("a", again);
        assert_eq!(p, learned);

        p.learn("a", at(1, seen(5 * GIB, Some("gate killed"))));
        p.learn("a", at(1, seen(3 * GIB, None)));
        assert_eq!(p.plans["a"], learned.plans["a"]);
        assert_eq!(
            estimate(Some(&p), "b"),
            of(5 * GIB, Quality::InheritedUnqualified)
        );
    }

    #[test]
    fn a_replayed_old_observation_changes_nothing() {
        // Below the project's maximum, then above it.
        for peak in [5, 12] {
            let mut p = profile();
            p.learn("a", at(3, seen(10 * GIB, None)));
            let old = at(1, seen(peak * GIB, Some("gate killed")));
            p.learn("a", old.clone());
            let once = serde_json::to_vec(&p).unwrap();
            p.learn("a", old);
            assert_eq!(serde_json::to_vec(&p).unwrap(), once, "{peak} GiB");
        }
    }

    #[test]
    fn a_complete_run_keeps_the_partial_observations_made_after_it() {
        let mut p = profile();
        p.learn("a", at(3, seen(8 * GIB, Some("interrupted"))));
        p.learn("a", at(2, seen(4 * GIB, None)));
        assert_eq!(estimate(Some(&p), "a"), of(8 * GIB, Quality::LowerBound));
        p.learn("a", at(4, seen(4 * GIB, None)));
        assert_eq!(estimate(Some(&p), "a"), of(4 * GIB, Quality::Complete));
    }

    #[test]
    fn the_project_maximum_names_the_run_it_comes_from() {
        let mut p = profile();
        let heavy = seen(6 * GIB, None);
        p.learn("a", seen(2 * GIB, None));
        p.learn("b", heavy.clone());
        p.learn("a", seen(3 * GIB, None));
        assert_eq!(p.sequence, 3);
        assert_eq!(
            p.maximum,
            Some(ProjectMaximum {
                peak_bytes: 6 * GIB,
                plan: "b".to_string(),
                run_id: heavy.run_id,
                observed_at: heavy.observed_at,
                sequence: 2,
            })
        );
    }

    #[test]
    fn another_plan_version_is_reported_until_a_run_is_learned_and_its_maximum_kept() {
        let mut p = profile();
        assert_eq!(p.outdated_plan_version(), None);
        p.learn("a", seen(6 * GIB, None));
        assert_eq!(p.outdated_plan_version(), None);
        p.plan_version = PLAN_VERSION + 1;
        assert_eq!(p.outdated_plan_version(), Some(PLAN_VERSION + 1));
        assert_eq!(
            estimate(Some(&p), "under-this-version"),
            of(6 * GIB, Quality::InheritedUnqualified)
        );
        p.learn("under-this-version", seen(GIB, None));
        assert_eq!(p.outdated_plan_version(), None);
        assert_eq!(p.maximum.map(|m| m.peak_bytes), Some(6 * GIB));
    }

    #[test]
    fn a_saved_profile_is_read_back_from_a_home_that_had_none() {
        let home = std::env::temp_dir().join(format!("dokimasia-mem-{}-save", std::process::id()));
        let root = Path::new("/path/to/project");
        let id = config::project_id(root);
        let mut stored = ProjectProfile::new(root);
        stored.learn("a", seen(GIB, None));
        stored.save(&home, &id).unwrap();
        assert_eq!(load(&home, &id, root).unwrap(), Some(stored));
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dokimasia-mem-{}-{name}", std::process::id()));
        fs::create_dir_all(dir.join("resources").join("gate")).unwrap();
        dir
    }

    #[test]
    fn a_missing_profile_is_absent_and_a_broken_one_is_an_error() {
        let (home, root) = (folder("load"), Path::new("/path/to/project"));
        let id = config::project_id(root);
        let path = profile_path(&home, &id).unwrap();
        // A process id can come back with the folder of an earlier run.
        let _ = fs::remove_file(&path);
        assert_eq!(load(&home, &id, root).unwrap(), None);

        assert_eq!(
            path,
            home.join("resources")
                .join("gate")
                .join(format!("{id}.json"))
        );
        let mut stored = ProjectProfile::new(root);
        stored.learn("a", seen(GIB, None));
        fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
        assert_eq!(load(&home, &id, root).unwrap(), Some(stored.clone()));

        let failure = |bytes: Vec<u8>, at: &Path| {
            fs::write(&path, bytes).unwrap();
            let failure = load(&home, &id, at).unwrap_err();
            assert_eq!(failure.code, ExitCode::Environment, "{}", failure.reason);
            failure.reason
        };
        assert!(failure(b"{".to_vec(), root).contains("profile"));
        let mut newer = serde_json::to_value(&stored).unwrap();
        newer["version"] = serde_json::json!(PROFILE_VERSION + 1);
        newer["added_later"] = serde_json::json!(true);
        assert!(failure(newer.to_string().into_bytes(), root).contains("version"));
        let mut other = stored.clone();
        other.memory_metric = "resident".to_string();
        assert!(failure(serde_json::to_vec(&other).unwrap(), root).contains("resident"));
        let elsewhere = Path::new("/path/to/elsewhere");
        assert!(failure(serde_json::to_vec(&stored).unwrap(), elsewhere).contains("root"));
    }

    #[test]
    fn a_logically_inconsistent_profile_is_an_environment_error() {
        let (home, root) = (folder("inconsistent"), Path::new("/path/to/project"));
        let id = config::project_id(root);
        let path = profile_path(&home, &id).unwrap();
        let mut sound = ProjectProfile::new(root);
        sound.learn("a", seen(2 * GIB, None));
        sound.learn("b", seen(GIB, Some("interrupted")));
        fs::write(&path, serde_json::to_vec(&sound).unwrap()).unwrap();
        assert_eq!(load(&home, &id, root).unwrap(), Some(sound.clone()));

        type Spoil = fn(&mut ProjectProfile);
        let spoilt: [(&str, Spoil); 6] = [
            ("a maximum without a plan", |p| p.plans.clear()),
            ("plans without a maximum", |p| p.maximum = None),
            ("a maximum below a peak", |p| {
                p.maximum.as_mut().unwrap().peak_bytes = GIB
            }),
            ("a complete run marked incomplete", |p| {
                let complete = p.plans.get_mut("a").unwrap().complete.as_mut();
                complete.unwrap().incomplete = Some("timeout".to_string());
            }),
            ("a partial run not marked", |p| {
                let partial = p.plans.get_mut("b").unwrap().partial.as_mut();
                partial.unwrap().incomplete = None;
            }),
            ("a plan with no observation to estimate from", |p| {
                p.plans.get_mut("b").unwrap().partial = None
            }),
        ];
        for (what, spoil) in spoilt {
            let mut profile = sound.clone();
            spoil(&mut profile);
            fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
            let failure = load(&home, &id, root).expect_err(what);
            assert_eq!(failure.code, ExitCode::Environment, "{what}");
            assert!(failure.reason.contains("contradict"), "{}", failure.reason);
        }
    }

    #[test]
    fn an_id_that_is_not_a_project_id_builds_no_path() {
        for id in ["", "../x-00000000", "name"] {
            assert!(
                profile_path(Path::new("/path/to/home"), id).is_err(),
                "{id:?}"
            );
        }
    }

    fn machine(total: u64, available: u64) -> Result<PhysicalMemory, String> {
        Ok(PhysicalMemory {
            total_bytes: total,
            available_bytes: available,
        })
    }

    fn reserved(estimate: u64) -> Active {
        Active {
            estimate_bytes: Some(estimate),
            ..Active::default()
        }
    }

    /// 50 % of 32 GiB: a budget of 16 GiB.
    fn judge(estimate: Estimate, active: &[Active], available: u64) -> (Decision, MemoryCheck) {
        decide(Some(50), estimate, active, machine(32 * GIB, available))
    }

    fn refused(reason: Reason, waitable: bool) -> Decision {
        Decision::Refuse { reason, waitable }
    }

    #[test]
    fn without_a_budget_nothing_is_compared() {
        let (decision, check) = decide(
            None,
            of(100 * GIB, Quality::Complete),
            &[reserved(GIB)],
            Err("no counter".to_string()),
        );
        assert_eq!(decision, Decision::Admit);
        assert!(!check.enabled);
        assert_eq!(check.budget_check, Check::SkippedDisabled);
        assert_eq!(check.physical_check, Check::SkippedDisabled);
        assert_eq!(check.reserved_bytes, GIB);
    }

    #[test]
    fn a_project_never_measured_skips_both_checks_even_over_a_full_budget() {
        let (decision, check) = judge(UNMEASURED, &[reserved(100 * GIB)], 0);
        assert_eq!(decision, Decision::Admit);
        assert_eq!(check.budget_check, Check::SkippedFirstProject);
        assert_eq!(check.physical_check, Check::SkippedFirstProject);
    }

    #[test]
    fn reservations_and_candidate_may_fill_the_budget_and_not_exceed_it() {
        let full = [reserved(12 * GIB)];
        let (decision, check) = judge(of(4 * GIB, Quality::Complete), &full, 8 * GIB);
        assert_eq!(decision, Decision::Admit);
        assert_eq!(check.budget_bytes, Some(16 * GIB));
        assert_eq!(check.budget_check, Check::Passed);

        let (decision, check) = judge(of(4 * GIB + 1, Quality::Complete), &full, 8 * GIB);
        assert_eq!(decision, refused(Reason::Budget, true));
        assert_eq!(check.budget_check, Check::Failed);
        assert_eq!(check.physical_check, Check::Passed);
    }

    #[test]
    fn the_available_memory_is_compared_with_the_candidate_alone() {
        let active = [reserved(8 * GIB)];
        let (decision, _) = judge(of(4 * GIB, Quality::Complete), &active, 6 * GIB);
        assert_eq!(decision, Decision::Admit);
        let (decision, check) = judge(of(4 * GIB, Quality::Complete), &active, 4 * GIB);
        assert_eq!(decision, Decision::Admit);
        assert_eq!(check.physical_check, Check::Passed);

        let (decision, check) = judge(of(7 * GIB, Quality::Complete), &active, 6 * GIB);
        assert_eq!(decision, refused(Reason::Oom, true));
        assert_eq!(check.budget_check, Check::Passed);
        assert_eq!(check.physical_check, Check::Failed);
    }

    #[test]
    fn a_double_failure_is_reported_as_oom_and_keeps_the_budget_failure() {
        let (decision, check) = judge(
            of(10 * GIB, Quality::InheritedUnqualified),
            &[reserved(8 * GIB)],
            6 * GIB,
        );
        assert_eq!(decision, refused(Reason::Oom, true));
        assert_eq!(check.budget_check, Check::Failed);
        assert_eq!(check.estimate_quality, Quality::InheritedUnqualified);
    }

    #[test]
    fn a_candidate_larger_than_the_budget_cannot_be_waited_for() {
        let big = of(17 * GIB, Quality::Complete);
        assert_eq!(judge(big, &[], 20 * GIB).0, refused(Reason::Budget, false));
        assert_eq!(judge(big, &[], GIB).0, refused(Reason::Oom, false));
    }

    #[test]
    fn an_active_gate_counts_the_larger_of_its_reservation_and_peak() {
        let active = [
            Active {
                observed_peak_bytes: Some(3 * GIB),
                ..reserved(2 * GIB)
            },
            Active {
                observed_peak_bytes: Some(GIB),
                ..reserved(2 * GIB)
            },
            Active {
                observed_peak_bytes: Some(4 * GIB),
                ..Active::default()
            },
            Active::default(),
        ];
        let (_, check) = judge(of(GIB, Quality::Complete), &active, 8 * GIB);
        assert_eq!(check.reserved_bytes, 9 * GIB);
        assert_eq!(check.unmeasured_active, 2);
        assert_eq!(check.missing_snapshot_active, 0);
    }

    #[test]
    fn reservations_past_the_largest_number_are_over_the_budget() {
        let active = [reserved(u64::MAX), reserved(u64::MAX)];
        let (decision, check) = judge(of(GIB, Quality::Complete), &active, 8 * GIB);
        assert_eq!(decision, refused(Reason::Budget, true));
        assert_eq!(check.reserved_bytes, u64::MAX);
    }

    #[test]
    fn unusable_telemetry_stops_only_a_measured_candidate() {
        let lost = [Active {
            snapshot_missing: true,
            ..reserved(GIB)
        }];
        let measured = of(GIB, Quality::Complete);
        let (decision, check) = judge(measured, &lost, 8 * GIB);
        assert!(
            matches!(decision, Decision::Unavailable { .. }),
            "{decision:?}"
        );
        assert_eq!(check.missing_snapshot_active, 1);
        assert_eq!(check.budget_check, Check::Unavailable);
        assert_eq!(check.telemetry_status, Telemetry::Unavailable);
        assert_eq!(judge(UNMEASURED, &lost, 8 * GIB).0, Decision::Admit);

        let unread = || Err("no counter".to_string());
        let (decision, check) = decide(Some(50), measured, &[], unread());
        assert_eq!(
            decision,
            Decision::Unavailable {
                why: "no counter".to_string()
            }
        );
        assert_eq!(check.physical_check, Check::Unavailable);
        assert_eq!(
            decide(Some(50), UNMEASURED, &[], unread()).0,
            Decision::Admit
        );
    }
}
