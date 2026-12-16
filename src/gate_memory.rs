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
use crate::contract::{ExitCode, Failure};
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
    /// The highest peak ever observed for this project, on any plan.
    pub max_peak_bytes: u64,
    /// Keyed by plan fingerprint.
    pub plans: BTreeMap<String, PlanProfile>,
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
            max_peak_bytes: 0,
            plans: BTreeMap::new(),
        }
    }

    /// An incomplete observation never lowers the last complete one.
    pub fn learn(&mut self, plan: &str, observation: Observation) {
        self.max_peak_bytes = self.max_peak_bytes.max(observation.peak_bytes);
        let known = self
            .plans
            .entry(plan.to_string())
            .or_insert_with(|| PlanProfile {
                complete: None,
                partial: None,
                last: observation.clone(),
            });
        if observation.incomplete.is_none() {
            known.complete = Some(observation.clone());
            known.partial = None;
        } else if known
            .partial
            .as_ref()
            .is_none_or(|partial| partial.peak_bytes < observation.peak_bytes)
        {
            known.partial = Some(observation.clone());
        }
        known.last = observation;
    }
}

/// What a run of `plan` is expected to need.
pub fn estimate(profile: Option<&ProjectProfile>, plan: &str) -> Estimate {
    let measured = profile.filter(|profile| !profile.plans.is_empty());
    let own = measured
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
    let inherited =
        || measured.map(|profile| (profile.max_peak_bytes, Quality::InheritedUnqualified));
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

fn root_key(root: &Path) -> String {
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

/// Admits when the reservations plus the candidate fit the budget, and the candidate alone
/// fits the available memory. Nothing is compared without a budget, or for a project that
/// was never measured. `profile_fingerprint` and `wait_ms` are left to the caller.
pub fn decide(
    percent: Option<u8>,
    estimate: Estimate,
    active: &[Active],
    memory: Result<PhysicalMemory, String>,
) -> (Decision, MemoryCheck) {
    let share = |total: u64, percent: u8| (u128::from(total) * u128::from(percent) / 100) as u64;
    let seen = memory.as_ref().ok().copied();
    let count = |is: fn(&Active) -> bool| active.iter().filter(|gate| is(gate)).count() as u32;
    let missing = count(|gate| gate.snapshot_missing);
    let mut check = MemoryCheck {
        enabled: percent.is_some(),
        profile_fingerprint: None,
        estimate_bytes: estimate.bytes,
        estimate_quality: estimate.quality,
        reserved_bytes: active.iter().fold(0, |sum: u64, gate| {
            let held = gate.estimate_bytes.max(gate.observed_peak_bytes);
            sum.saturating_add(held.unwrap_or(0))
        }),
        unmeasured_active: count(|gate| gate.estimate_bytes.is_none()),
        missing_snapshot_active: missing,
        physical_total_bytes: seen.map(|memory| memory.total_bytes),
        physical_available_bytes: seen.map(|memory| memory.available_bytes),
        budget_bytes: seen
            .zip(percent)
            .map(|(memory, percent)| share(memory.total_bytes, percent)),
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
            let budget = share(memory.total_bytes, percent);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn seen(peak_bytes: u64, incomplete: Option<&str>) -> Observation {
        Observation {
            run_id: "r".to_string(),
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
