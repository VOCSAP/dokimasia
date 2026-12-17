use std::ffi::{OsStr, OsString};
use std::fs;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;

use crate::admission::HomeState;
use crate::config::{self, Config};
use crate::contract::{ExitCode, Failure, TOOL_VERSION};
use crate::gate_memory::{self, Active, Decision, Estimate, Reason, mib};
use crate::mirror::ListResult;
use crate::resources::PhysicalMemory;
use crate::runner;
use crate::state::{LogKind, RunFiles};
use crate::user_config::{self, Scratch};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    /// Fails nothing, yet is not a clean result.
    pub warn: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Report {
    pub checks: Vec<Check>,
    /// The gates of the state directory, when it could be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_admission: Option<HomeState>,
    /// A config file that does not parse is a usage error, whatever the other checks say.
    #[serde(skip)]
    pub invalid_config: bool,
}

impl Report {
    pub fn exit_code(&self) -> ExitCode {
        if self.invalid_config {
            ExitCode::Usage
        } else if self.checks.iter().all(|c| c.ok) {
            ExitCode::Green
        } else {
            ExitCode::Environment
        }
    }

    pub fn summary(&self) -> Vec<String> {
        self.checks
            .iter()
            .map(|c| {
                let state = match (c.ok, c.warn) {
                    (false, _) => "FAIL",
                    (true, true) => "WARN",
                    (true, false) => "ok  ",
                };
                format!("{state} {:<22} {}", c.name, c.detail)
            })
            .collect()
    }
}

/// What doctor needs from the machine, injectable for tests.
pub trait Probe {
    /// Trimmed standard output of the probe `argv` of toolchain `name`, run in `cwd`.
    fn output(&self, name: &str, argv: &[String], cwd: &Path) -> Result<String, String>;
    fn locate(&self, program: &str) -> Result<PathBuf, String>;
}

pub struct Project<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
}

pub enum UserSource {
    Loaded(user_config::Loaded),
    /// No user config file at this path.
    Absent(PathBuf),
    /// The file exists but does not parse; the reason names it.
    Invalid(String),
    /// The state directory itself could not be resolved.
    Unavailable(String),
}

/// `project` is `Ok(None)` when no config was found, `Err` with a reason naming the file
/// when it does not parse; both are failed checks.
pub fn run(
    project: Result<Option<&Project>, &str>,
    user: &UserSource,
    probe: &dyn Probe,
) -> Report {
    let mut checks = Vec::new();
    let mut invalid_config = false;
    match project {
        Err(reason) => {
            invalid_config = true;
            checks.push(check("config", false, reason));
        }
        Ok(None) => checks.push(check(
            "config",
            false,
            format!("no {} found", config::FILE_NAME),
        )),
        Ok(Some(p)) => {
            checks.push(check(
                "config",
                true,
                p.root.join(config::FILE_NAME).display().to_string(),
            ));
            checks.push(match config::check_version(p.config, TOOL_VERSION) {
                Ok(()) => check("version", true, format!("CLI {TOOL_VERSION}")),
                Err(f) => check("version", false, f.reason),
            });
            if !p.config.has_gate_step() {
                checks.push(warning("gate", config::NO_GATE_STEP));
            }
            for t in &p.config.toolchain {
                checks.push(toolchain(p.root, t, probe));
            }
        }
    }
    checks.push(located("gh", "gh", probe));
    if let UserSource::Invalid(reason) = user {
        invalid_config = true;
        checks.push(check("user config", false, reason.as_str()));
    }
    scratch_provider(
        user,
        project.ok().flatten().map(|p| p.root),
        probe,
        &mut checks,
    );
    if let UserSource::Loaded(l) = user {
        checks.extend(places_check(l.config.places(), cfg!(windows)));
    }
    Report {
        checks,
        gate_admission: None,
        invalid_config,
    }
}

/// Adds what an admission would meet now: the places of the state directory as `inspected`,
/// and, for a measured project, the estimate of its plan under the memory budget.
pub fn gate_admission(
    report: &mut Report,
    inspected: Result<HomeState, Failure>,
    estimate: Option<Result<Estimate, Failure>>,
) {
    let state = match inspected {
        Ok(state) => state,
        // Another gate being admitted at that instant says nothing of the installation.
        Err(failure) if failure.code == ExitCode::Busy => {
            report
                .checks
                .push(warning("gate admission", failure.reason));
            return;
        }
        Err(failure) => {
            report
                .checks
                .push(check("gate admission", false, failure.reason));
            return;
        }
    };
    let mut places = format!(
        "{} of {} places taken, {} committed memory reserved",
        state.active_count,
        state.max_parallel,
        mib(Some(state.reserved_bytes))
    );
    let unsure = state.missing_snapshot_active > 0 || state.unknown_owner_count > 0;
    if unsure {
        places.push_str(&format!(
            "; {} without a usable memory sample, {} of an unknown owner",
            state.missing_snapshot_active, state.unknown_owner_count
        ));
    }
    report.checks.push(Check {
        warn: unsure,
        ..check("gate admission", true, places)
    });
    report.checks.push(memory_budget(&state));
    if let Some(estimate) = estimate {
        report.checks.push(memory_profile(&state, estimate));
    }
    report.gate_admission = Some(state);
}

fn memory_budget(state: &HomeState) -> Check {
    const NAME: &str = "memory budget";
    let Some(percent) = state.budget_percent else {
        return check(
            NAME,
            true,
            "off: set gate.memory_budget_percent to refuse what would not fit",
        );
    };
    if state.backend != gate_memory::BACKEND {
        return check(
            NAME,
            false,
            "gate.memory_budget_percent needs Windows, where the memory of a gate is counted",
        );
    }
    let full = state
        .budget_bytes
        .is_none_or(|budget| state.reserved_bytes >= budget);
    let detail = format!(
        "{percent}% = {}, {} reserved, {} of physical memory available",
        mib(state.budget_bytes),
        mib(Some(state.reserved_bytes)),
        mib(state.physical_available_bytes)
    );
    Check {
        warn: full,
        ..check(NAME, true, detail)
    }
}

/// What an admission of this project would be told now, by the same policy.
fn memory_profile(state: &HomeState, estimate: Result<Estimate, Failure>) -> Check {
    const NAME: &str = "memory profile";
    let estimate = match estimate {
        Ok(estimate) => estimate,
        // Without a budget the profile refuses nothing.
        Err(failure) if state.budget_percent.is_none() => return warning(NAME, failure.reason),
        Err(failure) => return check(NAME, false, failure.reason),
    };
    let Some(bytes) = estimate.bytes else {
        return match state.budget_percent {
            Some(_) => warning(NAME, "first measurement: nothing will be compared"),
            None => check(NAME, true, "no run of this project measured yet"),
        };
    };
    let quality = serde_json::to_value(estimate.quality).unwrap_or_default();
    let expected = format!(
        "{} expected ({})",
        mib(Some(bytes)),
        quality.as_str().unwrap_or_default()
    );
    let Some(percent) = state.budget_percent else {
        return check(NAME, true, expected);
    };
    if state.missing_snapshot_active > 0 {
        return warning(
            NAME,
            format!("{expected}; a gate would be refused now: telemetry"),
        );
    }
    let active: Vec<Active> = state
        .gates
        .iter()
        .map(|gate| Active {
            estimate_bytes: gate.estimate_bytes,
            observed_peak_bytes: gate.observed_peak_bytes,
            snapshot_missing: false,
        })
        .collect();
    let memory = state
        .physical_total_bytes
        .zip(state.physical_available_bytes)
        .map(|(total_bytes, available_bytes)| PhysicalMemory {
            total_bytes,
            available_bytes,
        })
        .ok_or_else(|| "physical memory is not measured".to_string());
    match gate_memory::decide(Some(percent), estimate, &active, memory).0 {
        Decision::Admit => check(NAME, true, expected),
        Decision::Refuse { reason, .. } => {
            let code = match reason {
                Reason::Budget => "budget",
                Reason::Oom => "oom",
            };
            warning(
                NAME,
                format!("{expected}; a gate would be refused now: {code}"),
            )
        }
        Decision::Unavailable { why } => warning(
            NAME,
            format!("{expected}; a gate would be refused now: {why}"),
        ),
    }
}

/// Warns about a records folder that is a link, about the mirrors no checkout can reach any
/// more, or about records that cannot be listed; it fails nothing.
pub fn mirror_records(
    report: &mut Report,
    listed: Result<ListResult, Failure>,
    linked: Option<String>,
) {
    report
        .checks
        .extend(linked.map(|detail| warning("mirrors", detail)));
    let detail = match listed {
        Ok(listed) => {
            let gone = listed
                .mirrors
                .iter()
                .filter(|m| m.project_exists == Some(false))
                .count();
            if gone == 0 {
                return;
            }
            format!("{gone} of a project that is gone: see mirror list, then mirror drop --id")
        }
        Err(failure) => format!("cannot inspect records: {}", failure.reason),
    };
    report.checks.push(warning("mirrors", detail));
}

fn scratch_provider(
    user: &UserSource,
    project_root: Option<&Path>,
    probe: &dyn Probe,
    checks: &mut Vec<Check>,
) {
    const NONE: &str = "none: work directories will be left and reported";
    let (path, scratch) = match user {
        UserSource::Unavailable(reason) => {
            checks.push(check(
                "scratch provider",
                false,
                format!("state directory: {reason}"),
            ));
            return;
        }
        UserSource::Invalid(_) => return,
        UserSource::Absent(path) => (path, None),
        UserSource::Loaded(l) => (&l.path, l.config.scratch.as_ref()),
    };
    let Some((create, remove)) = scratch.and_then(Scratch::commands) else {
        checks.push(check(
            "scratch provider",
            true,
            format!("{NONE} (set [scratch] in {})", path.display()),
        ));
        return;
    };
    checks.push(check(
        "scratch provider",
        true,
        format!("user config {}", path.display()),
    ));
    checks.push(located("scratch create", &create[0], probe));
    checks.push(located("scratch remove", &remove[0], probe));
    if let Some(root) = scratch.and_then(|s| s.root.as_deref()) {
        checks.push(check(
            "scratch root",
            true,
            format!("{root} (created when missing)"),
        ));
    }
    let cwd = match project_root.filter(|dir| dir.is_dir()) {
        Some(dir) => format!("{} (the project)", dir.display()),
        None => format!("{} (the temp dir)", std::env::temp_dir().display()),
    };
    checks.push(check("scratch cwd", true, cwd));
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_string(),
        ok,
        warn: false,
        detail: detail.into(),
    }
}

/// Several places are only taken where a place is tied to its process, which is Windows.
fn places_check(places: NonZeroU32, counted: bool) -> Option<Check> {
    (places.get() > 1 && !counted).then(|| {
        check(
            "gate places",
            false,
            format!(
                "max_parallel = {places}: more than one place needs Windows, the gate refuses it"
            ),
        )
    })
}

fn warning(name: &str, detail: impl Into<String>) -> Check {
    Check {
        warn: true,
        ..check(name, true, detail)
    }
}

fn located(name: &str, program: &str, probe: &dyn Probe) -> Check {
    match probe.locate(program) {
        Ok(path) => check(name, true, path.display().to_string()),
        Err(e) => check(name, false, format!("{program}: {e}")),
    }
}

fn toolchain(root: &Path, t: &config::Toolchain, probe: &dyn Probe) -> Check {
    let name = format!("toolchain {}", t.name);
    let got = match probe.output(&t.name, &t.probe, root) {
        Ok(out) => out,
        Err(e) => return check(&name, false, format!("{}: {e}", t.probe.join(" "))),
    };
    if let Some(file) = &t.equals_file {
        let path = match confined(root, file) {
            Ok(path) => path,
            Err(e) => return check(&name, false, e),
        };
        return match fs::read_to_string(path) {
            Ok(want) if want.trim() == got => check(&name, true, got),
            Ok(want) => check(
                &name,
                false,
                format!("expected {} ({file}), got {got}", want.trim()),
            ),
            Err(e) => check(&name, false, format!("{file}: {e}")),
        };
    }
    let pattern = t.matches.as_deref().unwrap_or_default();
    match regex::Regex::new(pattern) {
        Ok(re) if re.is_match(&got) => check(&name, true, got),
        Ok(_) => check(&name, false, format!("{got} does not match {pattern:?}")),
        Err(e) => check(&name, false, e.to_string()),
    }
}

/// `equals_file` resolved inside the project: no absolute path, no `..`, and the canonical
/// path (symlinks followed) must stay under the canonical root.
fn confined(root: &Path, file: &str) -> Result<PathBuf, String> {
    let relative = Path::new(file);
    let plain = relative
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if relative.is_absolute() || !plain {
        return Err(format!(
            "{file}: must be a relative path inside the project"
        ));
    }
    let root = fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let path = fs::canonicalize(root.join(relative)).map_err(|e| format!("{file}: {e}"))?;
    if path.starts_with(&root) {
        Ok(path)
    } else {
        Err(format!("{file}: resolves outside the project"))
    }
}

/// The child environment the project's `[env]` section asks for, without any reserved key.
pub fn env_policy(section: &config::EnvSection) -> runner::EnvPolicy {
    runner::EnvPolicy {
        inherit: true,
        purge_prefixes: section.purge_prefixes.clone(),
        purge_exact: section.purge_exact.clone(),
        set: section
            .set
            .iter()
            .filter(|(key, _)| !runner::reserved(key))
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect(),
    }
}

/// Probe output is a version line; anything longer is truncated.
const PROBE_OUTPUT_LIMIT: usize = 64 * 1024;

/// Runs probes through the shared runner under the project's environment policy and reads
/// stdout only. A failed probe keeps its stdout and stderr in its toolchain log of `logs`; a
/// green probe or one that never started writes none, and without `logs` nothing is written.
pub struct SystemProbe {
    pub logs: Option<RunFiles>,
    pub env: runner::EnvPolicy,
    pub cancel: runner::Cancel,
}

impl SystemProbe {
    fn keep_log(&self, name: &str, run: &runner::Run) -> String {
        if run.pid.is_none() {
            return "log not written: command was not started".to_string();
        }
        let Some(logs) = &self.logs else {
            return "log not written: no state directory".to_string();
        };
        let log = logs.log(LogKind::Toolchain, name);
        let written = log
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&log, [run.stdout.as_slice(), &run.stderr].concat()));
        match written {
            Ok(()) => format!("log {}", log.display()),
            Err(e) => format!("log not written: {e}"),
        }
    }
}

impl Probe for SystemProbe {
    fn output(&self, name: &str, argv: &[String], cwd: &Path) -> Result<String, String> {
        let spec = runner::Spec {
            argv: argv.iter().map(OsString::from).collect(),
            cwd: cwd.to_path_buf(),
            env: self.env.clone(),
            timeout: Some(Duration::from_secs(30)),
            output: runner::Output::Capture {
                limit: PROBE_OUTPUT_LIMIT,
            },
        };
        let run = runner::run(&spec, &self.cancel);
        if run.outcome == (runner::Outcome::Exited { code: 0 }) {
            return Ok(String::from_utf8_lossy(&run.stdout).trim().to_string());
        }
        Err(format!("{:?} ({})", run.outcome, self.keep_log(name, &run)))
    }

    /// Resolved from the temp dir so the provider cwd cannot shadow argv[0].
    fn locate(&self, program: &str) -> Result<PathBuf, String> {
        runner::resolve_program(
            OsStr::new(program),
            &std::env::temp_dir(),
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("PATHEXT").as_deref(),
        )
        .ok_or_else(|| "not found on PATH".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{ActiveGate, OwnerState};
    use crate::gate_memory::{Quality, Telemetry};
    use std::collections::HashMap;

    struct FakeProbe {
        outputs: HashMap<String, Result<String, String>>,
        missing: Vec<&'static str>,
    }

    impl Probe for FakeProbe {
        fn output(&self, _name: &str, argv: &[String], _cwd: &Path) -> Result<String, String> {
            self.outputs
                .get(&argv.join(" "))
                .cloned()
                .unwrap_or(Err("not found".into()))
        }

        fn locate(&self, program: &str) -> Result<PathBuf, String> {
            if self.missing.contains(&program) {
                Err("not on PATH".into())
            } else {
                Ok(PathBuf::from(format!("/bin/{program}")))
            }
        }
    }

    fn fake(outputs: &[(&str, &str)], missing: Vec<&'static str>) -> FakeProbe {
        FakeProbe {
            outputs: outputs
                .iter()
                .map(|(k, v)| (k.to_string(), Ok(v.to_string())))
                .collect(),
            missing,
        }
    }

    fn config(extra: &str) -> Config {
        config::parse(format!("schema = 1\n{extra}").as_bytes()).unwrap()
    }

    fn by_name<'a>(r: &'a Report, name: &str) -> &'a Check {
        r.checks.iter().find(|c| c.name == name).unwrap()
    }

    #[test]
    fn missing_config_fails_but_still_checks_gh() {
        let r = run(Ok(None), &absent(), &fake(&[], vec![]));
        assert!(!by_name(&r, "config").ok);
        assert!(by_name(&r, "gh").ok);
        assert_eq!(r.exit_code(), ExitCode::Environment);
    }

    #[test]
    fn toolchain_probe_is_compared_to_the_pinned_file() {
        let root = std::env::temp_dir().join(format!("dokimasia-doctor-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".tool-version"), "1.3.13\n").unwrap();
        let c = config(
            "toolchain = [{ name = \"tool\", probe = [\"tool\", \"--version\"], equals_file = \".tool-version\" }]",
        );
        let project = Project {
            root: &root,
            config: &c,
        };
        let good = run(
            Ok(Some(&project)),
            &absent(),
            &fake(&[("tool --version", "1.3.13")], vec![]),
        );
        let bad = run(
            Ok(Some(&project)),
            &absent(),
            &fake(&[("tool --version", "1.4.5")], vec![]),
        );
        fs::remove_file(root.join(".tool-version")).unwrap();
        fs::remove_dir(&root).unwrap();
        assert!(by_name(&good, "toolchain tool").ok);
        assert_eq!(good.exit_code(), ExitCode::Green);
        let failed = by_name(&bad, "toolchain tool");
        assert!(!failed.ok);
        assert_eq!(failed.detail, "expected 1.3.13 (.tool-version), got 1.4.5");
    }

    #[test]
    fn toolchain_probe_is_matched_against_its_pattern() {
        let c = config(
            "toolchain = [{ name = \"node\", probe = [\"node\", \"-v\"], matches = \"^v24\\\\.\" }]",
        );
        let project = Project {
            root: Path::new("/path/to/project"),
            config: &c,
        };
        assert!(
            by_name(
                &run(
                    Ok(Some(&project)),
                    &absent(),
                    &fake(&[("node -v", "v24.1.0")], vec![])
                ),
                "toolchain node"
            )
            .ok
        );
        assert!(
            !by_name(
                &run(
                    Ok(Some(&project)),
                    &absent(),
                    &fake(&[("node -v", "v22.0.0")], vec![])
                ),
                "toolchain node"
            )
            .ok
        );
    }

    fn absent() -> UserSource {
        UserSource::Absent(PathBuf::from("/state/config.toml"))
    }

    fn user_provider() -> UserSource {
        let text = "[scratch]\ncreate = [\"scratch-tool\", \"new\"]\nremove = [\"scratch-tool\", \"drop\"]";
        UserSource::Loaded(user_config::Loaded {
            path: PathBuf::from("/state/config.toml"),
            config: user_config::parse(text.as_bytes()).unwrap(),
        })
    }

    #[test]
    fn scratch_provider_from_the_user_config_is_named_and_its_programs_resolved() {
        let found = run(Ok(None), &user_provider(), &fake(&[], vec![]));
        assert_eq!(
            by_name(&found, "scratch provider").detail,
            "user config /state/config.toml"
        );
        assert!(by_name(&found, "scratch create").ok);
        let missing = run(Ok(None), &user_provider(), &fake(&[], vec!["scratch-tool"]));
        assert!(!by_name(&missing, "scratch create").ok);
        assert!(!by_name(&missing, "scratch remove").ok);
    }

    #[test]
    fn doctor_names_the_scratch_root_and_the_folder_the_provider_starts_in() {
        let root = std::env::temp_dir();
        let text = format!(
            "[scratch]\nroot = '{}'\ncreate = ['scratch-tool', '{{root}}']\nremove = ['scratch-tool']",
            root.display()
        );
        let user = UserSource::Loaded(user_config::Loaded {
            path: PathBuf::from("/state/config.toml"),
            config: user_config::parse(text.as_bytes()).unwrap(),
        });
        let c = config("");
        let project = Project {
            root: &root,
            config: &c,
        };
        let inside = run(Ok(Some(&project)), &user, &fake(&[], vec![]));
        assert!(
            by_name(&inside, "scratch root")
                .detail
                .starts_with(&root.display().to_string())
        );
        assert!(
            by_name(&inside, "scratch cwd")
                .detail
                .ends_with("(the project)")
        );
        let outside = run(Ok(None), &user, &fake(&[], vec![]));
        assert!(
            by_name(&outside, "scratch cwd")
                .detail
                .ends_with("(the temp dir)")
        );
        let plain = run(Ok(None), &user_provider(), &fake(&[], vec![]));
        assert!(plain.checks.iter().all(|c| c.name != "scratch root"));
    }

    #[test]
    fn no_scratch_provider_is_reported_as_left_work_directories() {
        let r = run(Ok(None), &absent(), &fake(&[], vec![]));
        let provider = by_name(&r, "scratch provider");
        assert!(provider.ok);
        assert!(
            provider
                .detail
                .starts_with("none: work directories will be left and reported")
        );
        assert!(provider.detail.contains("/state/config.toml"));
        assert!(r.checks.iter().all(|c| c.name != "scratch create"));
    }

    #[test]
    fn several_places_off_windows_fail_the_check_and_one_place_says_nothing() {
        let places = |count: u32| NonZeroU32::new(count).unwrap();
        let refused = places_check(places(2), false).expect("a check");
        assert!(!refused.ok && !refused.warn, "{refused:?}");
        assert!(
            refused.detail.contains("needs Windows"),
            "{}",
            refused.detail
        );
        assert!(refused.detail.contains("refuses it"), "{}", refused.detail);
        assert!(places_check(places(1), false).is_none());
        assert!(places_check(places(2), true).is_none());
    }

    /// The report of a user config that allows `count` gates at once.
    fn report_for_places(count: u32) -> Report {
        let text = format!("[gate]\nmax_parallel = {count}");
        let user = UserSource::Loaded(user_config::Loaded {
            path: PathBuf::from("/state/config.toml"),
            config: user_config::parse(text.as_bytes()).unwrap(),
        });
        run(Ok(None), &user, &fake(&[], vec![]))
    }

    #[cfg(windows)]
    #[test]
    fn several_places_on_windows_are_no_warning_at_all() {
        let report = report_for_places(3);
        assert!(report.checks.iter().all(|c| c.name != "gate places"));
    }

    #[cfg(not(windows))]
    #[test]
    fn several_places_off_windows_fail_the_report() {
        let report = report_for_places(2);
        let places = by_name(&report, "gate places");
        assert!(!places.ok && !places.warn, "{places:?}");
        assert_eq!(report.exit_code(), ExitCode::Environment);
    }

    #[test]
    fn unresolvable_state_directory_fails_the_provider_check() {
        let r = run(
            Ok(None),
            &UserSource::Unavailable("no home".into()),
            &fake(&[], vec![]),
        );
        assert!(!by_name(&r, "scratch provider").ok);
    }

    #[test]
    fn a_config_without_a_gate_step_warns_and_fails_nothing() {
        let gate_lines = |extra: &str| {
            let c = config(extra);
            let project = Project {
                root: Path::new("/path/to/project"),
                config: &c,
            };
            let r = run(Ok(Some(&project)), &absent(), &fake(&[], vec![]));
            assert_eq!(r.exit_code(), ExitCode::Green, "{extra:?}");
            let mut lines = r.summary();
            lines.retain(|l| l.contains("[gate].steps"));
            lines
        };
        let warned = gate_lines("");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].starts_with("WARN gate "), "{warned:?}");
        let step = "[gate]\nsteps = [{ name = \"s\", argv = [\"t\"] }]";
        assert_eq!(gate_lines(step), Vec::<String>::new());
    }

    #[test]
    fn version_outside_requires_fails_the_report() {
        let c = config("requires = \">=9\"");
        let project = Project {
            root: Path::new("/path/to/project"),
            config: &c,
        };
        let r = run(Ok(Some(&project)), &absent(), &fake(&[], vec![]));
        assert!(!by_name(&r, "version").ok);
        assert_eq!(r.exit_code(), ExitCode::Environment);
    }

    const GIB: u64 = 1 << 30;

    /// A machine of 100 GiB, a tenth of it the budget, holding one gate of `reserved` bytes.
    fn holding(budget_percent: Option<u8>, reserved: u64) -> HomeState {
        HomeState {
            scope: "home".to_string(),
            max_parallel: 2,
            active_count: 1,
            unknown_owner_count: 0,
            reserved_bytes: reserved,
            unmeasured_active: 0,
            missing_snapshot_active: 0,
            budget_percent,
            budget_bytes: budget_percent.map(|_| 10 * GIB),
            physical_total_bytes: Some(100 * GIB),
            physical_available_bytes: Some(50 * GIB),
            backend: "windows_job".to_string(),
            memory_metric: "windows_job_commit".to_string(),
            telemetry_status: Telemetry::Ok,
            gates: vec![ActiveGate {
                run_id: "r".to_string(),
                pid: 1,
                owner_state: OwnerState::Alive,
                repository: PathBuf::from("/path/to/project"),
                project_id: None,
                profile_fingerprint: None,
                estimate_bytes: Some(reserved),
                estimate_quality: Some(Quality::Complete),
                observed_peak_bytes: None,
                reserved_bytes: Some(reserved),
                resources: None,
                phase: None,
            }],
        }
    }

    fn admission_report(
        inspected: Result<HomeState, Failure>,
        estimate: Option<Result<Estimate, Failure>>,
    ) -> Report {
        let mut report = run(Ok(None), &absent(), &fake(&[], vec![]));
        report.checks.clear();
        gate_admission(&mut report, inspected, estimate);
        report
    }

    fn measured(bytes: u64) -> Option<Result<Estimate, Failure>> {
        Some(Ok(Estimate {
            bytes: Some(bytes),
            quality: Quality::Complete,
        }))
    }

    #[test]
    fn a_full_budget_or_a_first_measurement_warns_and_fails_nothing() {
        let state = holding(Some(10), 6 * GIB);
        let fits = admission_report(Ok(state.clone()), measured(4 * GIB));
        assert_eq!(fits.gate_admission, Some(state.clone()));
        for name in ["gate admission", "memory budget", "memory profile"] {
            let found = by_name(&fits, name);
            assert!(found.ok && !found.warn, "{found:?}");
        }
        assert!(
            by_name(&fits, "memory budget").detail.contains("6144 MiB"),
            "{:?}",
            fits.checks
        );

        let over = admission_report(Ok(state.clone()), measured(5 * GIB));
        let profile = by_name(&over, "memory profile");
        assert!(profile.ok && profile.warn, "{profile:?}");
        assert!(profile.detail.contains("budget"), "{profile:?}");

        let full = admission_report(Ok(holding(Some(10), 10 * GIB)), None);
        let budget = by_name(&full, "memory budget");
        assert!(budget.ok && budget.warn, "{budget:?}");

        let unknown = Some(Ok(Estimate {
            bytes: None,
            quality: Quality::Unmeasured,
        }));
        let first = admission_report(Ok(state), unknown);
        let profile = by_name(&first, "memory profile");
        assert!(profile.ok && profile.warn, "{profile:?}");
        assert!(profile.detail.contains("first measurement"), "{profile:?}");
    }

    #[test]
    fn an_unreadable_registry_or_profile_fails_only_what_needs_it() {
        let broken = |why: &str| Failure::new(ExitCode::Environment, why);
        let registry = admission_report(Err(broken("protocol_version 9")), None);
        let found = by_name(&registry, "gate admission");
        assert!(
            !found.ok && found.detail.contains("protocol_version 9"),
            "{found:?}"
        );
        assert_eq!(registry.gate_admission, None);
        assert_eq!(registry.exit_code(), ExitCode::Environment);

        let unreadable = || Some(Err(broken("memory profile: broken")));
        let budgeted = admission_report(Ok(holding(Some(10), GIB)), unreadable());
        assert!(!by_name(&budgeted, "memory profile").ok);
        let free = admission_report(Ok(holding(None, GIB)), unreadable());
        let profile = by_name(&free, "memory profile");
        assert!(profile.ok && profile.warn, "{profile:?}");
        let budget = by_name(&free, "memory budget");
        assert!(budget.ok && !budget.warn, "{budget:?}");
        assert!(
            budget.detail.contains("memory_budget_percent"),
            "{budget:?}"
        );
    }
}
