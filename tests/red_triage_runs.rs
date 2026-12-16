//! The rerun engine of red triage: counts, bounds, order and what it keeps. The engine tests
//! script the probe and the base; the process tests run the probe example as the test runner.

mod common;

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
use dokimasia::red_triage::GateStep;
use dokimasia::red_triage::process::ProcessProbe;
use dokimasia::red_triage::runs::{
    self, AttemptOutcome, AttemptRecord, AttemptSpec, BaseReady, BaseSource, Evidence, Limits,
    NotRun, Phase, Probe, Probed, Scope, Target,
};
use dokimasia::runner::{Cancel, EnvPolicy, LOG_LIMIT};

const FILES: &str = "{files}";

type Events = Rc<RefCell<Vec<String>>>;

fn limits(attempts: u32, max_attempts: u32) -> Limits {
    Limits {
        attempts,
        attempt_timeout: Duration::from_secs(30),
        max_attempts,
    }
}

fn file(step: usize, path: &str) -> Target {
    Target {
        step: GateStep {
            index: step,
            name: format!("step {step}"),
        },
        scope: Scope::File(path.to_string()),
    }
}

fn far() -> Instant {
    Instant::now() + Duration::from_secs(3600)
}

fn pass() -> Probed {
    Probed {
        outcome: AttemptOutcome::Pass,
        exit: Some(0),
        duration: Duration::from_millis(5),
        red: Vec::new(),
        complete: true,
    }
}

fn with_outcome(outcome: AttemptOutcome) -> Probed {
    Probed {
        outcome,
        exit: None,
        ..pass()
    }
}

struct Scripted {
    events: Events,
    /// Stdout path, stderr path and timeout of each call.
    seen: Vec<(PathBuf, PathBuf, Duration)>,
    reply: Box<dyn FnMut(usize) -> Probed>,
}

impl Probe for Scripted {
    fn run(&mut self, attempt: &AttemptSpec, timeout: Duration, _cancel: &Cancel) -> Probed {
        let Scope::File(path) = &attempt.target.scope else {
            panic!("the engine started a scope it does not run");
        };
        let word = match attempt.phase {
            Phase::Lot => "lot",
            Phase::Base => "base",
        };
        self.events.borrow_mut().push(format!(
            "{word}:{}:{path}:{}",
            attempt.target.step.index, attempt.attempt
        ));
        self.seen
            .push((attempt.stdout.clone(), attempt.stderr.clone(), timeout));
        (self.reply)(self.seen.len())
    }
}

struct Base {
    events: Events,
    answer: Result<BaseReady, String>,
    on_prepare: Box<dyn FnMut()>,
}

impl BaseSource for Base {
    fn prepare(&mut self, _left: Duration, _cancel: &Cancel) -> Result<BaseReady, String> {
        self.events.borrow_mut().push("prepare".to_string());
        (self.on_prepare)();
        self.answer.clone()
    }
}

fn qualified() -> Result<BaseReady, String> {
    Ok(BaseReady {
        qualified: true,
        note: String::new(),
    })
}

struct Rig {
    events: Events,
    captures: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        Rig {
            events: Rc::default(),
            captures: scratch("captures"),
        }
    }

    fn probe(&self, reply: impl FnMut(usize) -> Probed + 'static) -> Scripted {
        Scripted {
            events: self.events.clone(),
            seen: Vec::new(),
            reply: Box::new(reply),
        }
    }

    fn base(&self, answer: Result<BaseReady, String>) -> Base {
        self.base_then(answer, || {})
    }

    fn base_then(
        &self,
        answer: Result<BaseReady, String>,
        on_prepare: impl FnMut() + 'static,
    ) -> Base {
        Base {
            events: self.events.clone(),
            answer,
            on_prepare: Box::new(on_prepare),
        }
    }

    fn run(
        &self,
        limits: &Limits,
        targets: &[Target],
        deadline: Instant,
        probe: &mut Scripted,
        base: &mut Base,
        cancel: &Cancel,
    ) -> Evidence {
        runs::run(
            limits,
            targets,
            &self.captures,
            deadline,
            probe,
            base,
            cancel,
        )
        .unwrap()
    }

    fn prepares(&self) -> usize {
        self.events
            .borrow()
            .iter()
            .filter(|e| *e == "prepare")
            .count()
    }
}

fn outcomes(evidence: &Evidence) -> Vec<&AttemptOutcome> {
    evidence.records.iter().map(|r| &r.outcome).collect()
}

fn not_run(reason: NotRun) -> AttemptOutcome {
    AttemptOutcome::NotRun(reason)
}

#[test]
fn the_attempts_per_target_stay_from_1_to_10() {
    for bad in [0, 11] {
        let why = limits(bad, 100).validate().unwrap_err();
        assert!(why.contains("1 to 10"), "{why}");
    }
    assert!(limits(1, 1).validate().is_ok());
    assert!(limits(10, 100).validate().is_ok());
    let mut idle = limits(2, 100);
    idle.attempt_timeout = Duration::ZERO;
    assert!(idle.validate().is_err());
    assert!(limits(2, 0).validate().is_err());
}

#[test]
fn an_invalid_limit_starts_nothing() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let outcome = runs::run(
        &limits(0, 10),
        &[file(0, "a.ts")],
        &rig.captures,
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );
    assert!(outcome.is_err());
    assert!(rig.events.borrow().is_empty());
}

#[test]
fn each_target_runs_n_times_on_the_lot_then_the_base_is_prepared_once_and_runs_the_same_plan() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let targets = [file(0, "a.ts"), file(0, "b.ts")];
    let evidence = rig.run(
        &limits(3, 100),
        &targets,
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    let mut expected = Vec::new();
    for side in ["lot", "base"] {
        for path in ["a.ts", "b.ts"] {
            for attempt in 1..=3 {
                expected.push(format!("{side}:0:{path}:{attempt}"));
            }
        }
        if side == "lot" {
            expected.push("prepare".to_string());
        }
    }
    assert_eq!(*rig.events.borrow(), expected);
    assert_eq!(evidence.probe_calls, 12);
    assert_eq!(evidence.records.len(), 12);
    assert!(
        outcomes(&evidence)
            .iter()
            .all(|o| **o == AttemptOutcome::Pass)
    );
    assert_eq!(evidence.base, Some(qualified()));
    assert!(!evidence.interrupted);
}

#[test]
fn one_file_under_two_steps_is_two_targets() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let targets = [file(0, "a.ts"), file(1, "a.ts")];
    let evidence = rig.run(
        &limits(2, 100),
        &targets,
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 8);
    let ran: Vec<usize> = evidence.records.iter().map(|r| r.target).collect();
    assert_eq!(ran, [0, 0, 1, 1, 0, 0, 1, 1]);
}

#[test]
fn the_cap_stops_the_processes_and_what_is_left_is_not_run() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let targets = [file(0, "a.ts"), file(0, "b.ts")];
    let evidence = rig.run(
        &limits(2, 3),
        &targets,
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 3);
    assert_eq!(evidence.records.len(), 8);
    let cap = not_run(NotRun::Cap);
    assert_eq!(
        outcomes(&evidence),
        [
            &AttemptOutcome::Pass,
            &AttemptOutcome::Pass,
            &AttemptOutcome::Pass,
            &cap,
            &cap,
            &cap,
            &cap,
            &cap
        ]
    );
    assert_eq!(rig.prepares(), 0);
}

#[test]
fn a_cap_the_lot_plan_uses_up_leaves_the_base_unprepared() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let targets = [file(0, "a.ts"), file(0, "b.ts")];
    let evidence = rig.run(
        &limits(2, 4),
        &targets,
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 4);
    assert_eq!(rig.prepares(), 0);
    assert!(evidence.base.is_none());
    assert!(
        evidence.records[4..]
            .iter()
            .all(|r| r.phase == Phase::Base && r.outcome == not_run(NotRun::Cap))
    );
}

#[test]
fn a_deadline_already_past_starts_no_process_and_prepares_no_base() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let targets = [file(0, "a.ts"), file(0, "b.ts")];
    let evidence = rig.run(
        &limits(2, 100),
        &targets,
        Instant::now(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert!(rig.events.borrow().is_empty());
    assert_eq!(evidence.probe_calls, 0);
    assert_eq!(evidence.records.len(), 8);
    assert!(
        evidence
            .records
            .iter()
            .all(|r| r.outcome == not_run(NotRun::Deadline))
    );
}

#[test]
fn a_deadline_reached_during_a_process_stops_the_rest_and_the_base() {
    let rig = Rig::new();
    let mut probe = rig.probe(|call| {
        if call == 2 {
            thread::sleep(Duration::from_millis(1000));
            return with_outcome(AttemptOutcome::Timeout);
        }
        pass()
    });
    let mut base = rig.base(qualified());
    let deadline = Instant::now() + Duration::from_millis(700);
    let evidence = rig.run(
        &limits(3, 100),
        &[file(0, "a.ts")],
        deadline,
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 2);
    let late = not_run(NotRun::Deadline);
    assert_eq!(
        outcomes(&evidence),
        [
            &AttemptOutcome::Pass,
            &AttemptOutcome::Timeout,
            &late,
            &late,
            &late,
            &late
        ]
    );
    assert_eq!(rig.prepares(), 0);
}

#[test]
fn a_process_gets_the_shorter_of_its_ceiling_and_the_time_left() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let mut short = limits(1, 100);
    short.attempt_timeout = Duration::from_secs(5);
    rig.run(
        &short,
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );
    assert!(
        probe
            .seen
            .iter()
            .all(|(_, _, timeout)| *timeout == Duration::from_secs(5))
    );

    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let mut long = limits(1, 100);
    long.attempt_timeout = Duration::from_secs(3600);
    let deadline = Instant::now() + Duration::from_secs(10);
    rig.run(
        &long,
        &[file(0, "a.ts")],
        deadline,
        &mut probe,
        &mut base,
        &Cancel::new(),
    );
    assert!(
        probe
            .seen
            .iter()
            .all(|(_, _, timeout)| *timeout <= Duration::from_secs(10) && !timeout.is_zero())
    );
}

#[test]
fn a_timed_out_attempt_is_a_timeout_and_the_plan_goes_on() {
    let rig = Rig::new();
    let mut probe = rig.probe(|call| {
        if call == 1 {
            with_outcome(AttemptOutcome::Timeout)
        } else {
            pass()
        }
    });
    let mut base = rig.base(qualified());
    let evidence = rig.run(
        &limits(2, 100),
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.records[0].outcome, AttemptOutcome::Timeout);
    assert_eq!(evidence.records[1].outcome, AttemptOutcome::Pass);
    assert_eq!(evidence.probe_calls, 4);
}

#[test]
fn a_base_not_qualified_runs_nothing_and_keeps_the_lot() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let answer = Ok(BaseReady {
        qualified: false,
        note: "generated outputs of the lot".to_string(),
    });
    let mut base = rig.base(answer.clone());
    let evidence = rig.run(
        &limits(2, 100),
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 2);
    assert_eq!(evidence.base, Some(answer));
    for record in &evidence.records[..2] {
        assert_eq!(record.outcome, AttemptOutcome::Pass);
    }
    for record in &evidence.records[2..] {
        assert_eq!(record.phase, Phase::Base);
        let AttemptOutcome::NotRun(NotRun::BaseUnavailable(why)) = &record.outcome else {
            panic!("{:?}", record.outcome);
        };
        assert!(
            why.contains("not qualified") && why.contains("generated outputs"),
            "{why}"
        );
    }
}

#[test]
fn a_base_that_cannot_be_prepared_says_why_on_each_attempt() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(Err("the lot changes the lockfile".to_string()));
    let evidence = rig.run(
        &limits(2, 100),
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 2);
    assert_eq!(rig.prepares(), 1);
    let unavailable = not_run(NotRun::BaseUnavailable(
        "the lot changes the lockfile".to_string(),
    ));
    assert_eq!(evidence.records[2].outcome, unavailable);
    assert_eq!(evidence.records[3].outcome, unavailable);
}

#[test]
fn ctrl_c_during_a_process_ends_the_plan_without_the_base() {
    let rig = Rig::new();
    let cancel = Cancel::new();
    let trip = cancel.clone();
    let mut probe = rig.probe(move |call| {
        if call == 2 {
            trip.cancel();
            return with_outcome(AttemptOutcome::Interrupted);
        }
        pass()
    });
    let mut base = rig.base(qualified());
    let evidence = rig.run(
        &limits(3, 100),
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &cancel,
    );

    assert!(evidence.interrupted);
    assert_eq!(evidence.probe_calls, 2);
    assert_eq!(rig.prepares(), 0);
    let stopped = not_run(NotRun::Interrupted);
    assert_eq!(
        outcomes(&evidence),
        [
            &AttemptOutcome::Pass,
            &AttemptOutcome::Interrupted,
            &stopped,
            &stopped,
            &stopped,
            &stopped
        ]
    );
}

#[test]
fn ctrl_c_between_two_processes_starts_no_other() {
    let rig = Rig::new();
    let cancel = Cancel::new();
    let trip = cancel.clone();
    let mut probe = rig.probe(move |_| {
        trip.cancel();
        pass()
    });
    let mut base = rig.base(qualified());
    let evidence = rig.run(
        &limits(2, 100),
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &cancel,
    );

    assert!(evidence.interrupted);
    assert_eq!(evidence.probe_calls, 1);
    assert_eq!(evidence.records[1].outcome, not_run(NotRun::Interrupted));
    assert_eq!(rig.prepares(), 0);
}

#[test]
fn ctrl_c_while_the_base_is_prepared_runs_no_base_attempt() {
    let rig = Rig::new();
    let cancel = Cancel::new();
    let trip = cancel.clone();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base_then(qualified(), move || trip.cancel());
    let evidence = rig.run(
        &limits(2, 100),
        &[file(0, "a.ts")],
        far(),
        &mut probe,
        &mut base,
        &cancel,
    );

    assert!(evidence.interrupted);
    assert_eq!(evidence.probe_calls, 2);
    assert!(
        evidence.records[2..]
            .iter()
            .all(|r| r.outcome == not_run(NotRun::Interrupted))
    );
}

#[test]
fn a_test_scope_is_not_run_on_either_side_and_does_not_count() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let alone = Target {
        step: GateStep {
            index: 0,
            name: "step 0".to_string(),
        },
        scope: Scope::Test {
            file: "a.ts".to_string(),
            name: "adds".to_string(),
        },
    };
    let evidence = rig.run(
        &limits(2, 100),
        &[alone.clone(), file(0, "b.ts")],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    assert_eq!(evidence.probe_calls, 4);
    let records: Vec<&AttemptRecord> = evidence.records.iter().filter(|r| r.target == 0).collect();
    assert_eq!(records.len(), 4);
    assert!(
        records
            .iter()
            .all(|r| r.outcome == not_run(NotRun::Unsupported))
    );

    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    rig.run(
        &limits(2, 100),
        &[alone],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );
    assert!(rig.events.borrow().is_empty());
}

#[test]
fn no_target_starts_nothing() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let evidence = rig.run(
        &limits(2, 100),
        &[],
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );
    assert!(evidence.records.is_empty());
    assert!(rig.events.borrow().is_empty());
}

#[test]
fn the_capture_files_are_distinct_opaque_and_in_the_capture_folder() {
    let rig = Rig::new();
    let mut probe = rig.probe(|_| pass());
    let mut base = rig.base(qualified());
    let targets = [file(0, "we ird & name.test.ts")];
    let evidence = rig.run(
        &limits(2, 100),
        &targets,
        far(),
        &mut probe,
        &mut base,
        &Cancel::new(),
    );

    let mut paths: Vec<&PathBuf> = probe
        .seen
        .iter()
        .flat_map(|(out, err, _)| [out, err])
        .collect();
    assert_eq!(paths.len(), 8);
    for path in &paths {
        assert_eq!(path.parent(), Some(rig.captures.as_path()));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(!name.contains("ird") && !name.contains(' '), "{name}");
    }
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 8);
    for (record, (out, err, _)) in evidence.records.iter().zip(&probe.seen) {
        assert_eq!(record.stdout_log.as_ref(), Some(out));
        assert_eq!(record.stderr_log.as_ref(), Some(err));
    }
}

const FAILING: &str = "// pass fine\n// fail broken\n";
const GREEN: &str = "// pass fine\n";

struct Project {
    dir: PathBuf,
    captures: PathBuf,
}

impl Project {
    fn new(name: &str, files: &[(&str, &str)]) -> Project {
        let dir = scratch(name);
        for (file, content) in files {
            fs::write(dir.join(file), content).unwrap();
        }
        let captures = dir.join("captures");
        fs::create_dir(&captures).unwrap();
        Project { dir, captures }
    }

    fn probe(&self, args: &[&str]) -> ProcessProbe {
        let mut rerun_argv = vec![probe_exe().to_string_lossy().into_owned()];
        rerun_argv.extend(args.iter().map(|a| a.to_string()));
        ProcessProbe {
            repo: self.dir.clone(),
            project: self.dir.clone(),
            env: EnvPolicy {
                inherit: true,
                ..EnvPolicy::default()
            },
            rerun_argv,
            work: self.dir.clone(),
        }
    }

    fn rerun(
        &self,
        probe: &mut ProcessProbe,
        path: &str,
        attempts: u32,
        timeout: Duration,
    ) -> Evidence {
        self.rerun_in(
            probe,
            &self.captures,
            path,
            attempts,
            timeout,
            &Cancel::new(),
        )
    }

    fn rerun_in(
        &self,
        probe: &mut ProcessProbe,
        captures: &Path,
        path: &str,
        attempts: u32,
        timeout: Duration,
        cancel: &Cancel,
    ) -> Evidence {
        let events: Events = Rc::default();
        let mut base = Base {
            events,
            answer: Err("no base in this test".to_string()),
            on_prepare: Box::new(|| {}),
        };
        let limits = Limits {
            attempts,
            attempt_timeout: timeout,
            max_attempts: 100,
        };
        runs::run(
            &limits,
            &[file(0, path)],
            captures,
            far(),
            probe,
            &mut base,
            cancel,
        )
        .unwrap()
    }
}

#[test]
fn a_red_file_names_its_red_tests_from_the_reporter_stream() {
    let project = Project::new("proc-red", &[("a.test.ts", FAILING)]);
    let mut probe = project.probe(&["bun-like", FILES]);
    let evidence = project.rerun(&mut probe, "a.test.ts", 2, Duration::from_secs(30));

    let lot = &evidence.records[..2];
    for record in lot {
        assert_eq!(record.outcome, AttemptOutcome::Fail);
        assert_eq!(record.exit, Some(1));
        assert_eq!(record.red, ["broken"]);
        assert!(record.complete);
        let stderr = fs::read_to_string(record.stderr_log.as_ref().unwrap()).unwrap();
        assert!(stderr.contains("(fail) broken"), "{stderr}");
        let stdout = fs::read_to_string(record.stdout_log.as_ref().unwrap()).unwrap();
        assert!(stdout.is_empty(), "{stdout}");
    }
}

#[test]
fn a_green_file_is_a_pass_with_nothing_red() {
    let project = Project::new("proc-green", &[("a.test.ts", GREEN)]);
    let mut probe = project.probe(&["bun-like", FILES]);
    let evidence = project.rerun(&mut probe, "a.test.ts", 1, Duration::from_secs(30));

    let record = &evidence.records[0];
    assert_eq!(record.outcome, AttemptOutcome::Pass);
    assert!(record.red.is_empty() && record.complete);
}

#[test]
fn a_result_printed_on_stdout_is_not_a_test_and_leaves_the_attempt_incomplete() {
    let project = Project::new("proc-stdout", &[("a.test.ts", GREEN)]);
    let mut probe = project.probe(&["echo", "(fail) liar [1.00ms]"]);
    let evidence = project.rerun(&mut probe, "a.test.ts", 1, Duration::from_secs(30));

    let record = &evidence.records[0];
    assert!(record.red.is_empty());
    assert!(!record.complete);
    let stdout = fs::read_to_string(record.stdout_log.as_ref().unwrap()).unwrap();
    assert!(stdout.contains("(fail) liar"), "{stdout}");
}

#[test]
fn a_hanging_file_is_a_timeout_whose_reporter_is_incomplete() {
    let project = Project::new("proc-hang", &[("a.test.ts", "// hang\n")]);
    let mut probe = project.probe(&["bun-like", FILES]);
    let evidence = project.rerun(&mut probe, "a.test.ts", 1, Duration::from_millis(500));

    let record = &evidence.records[0];
    assert_eq!(record.outcome, AttemptOutcome::Timeout);
    assert!(!record.complete);
}

#[test]
fn the_markers_that_hide_passing_tests_never_reach_the_runner() {
    let cases: &[bool] = if cfg!(windows) {
        &[false, true]
    } else {
        &[true]
    };
    for marker in ["AGENT", "REPL_ID", "CLAUDECODE", "FORCE_COLOR"] {
        // SAFETY: Windows only, where `set_var` is safe in a multithreaded process.
        #[cfg(windows)]
        unsafe {
            std::env::set_var(marker, "1")
        };
        for &explicit in cases {
            let project = Project::new("proc-env", &[("a.test.ts", GREEN)]);
            let mut probe = project.probe(&["env", marker]);
            if explicit {
                probe.env.set.push((marker.into(), "1".into()));
            }
            let evidence = project.rerun(&mut probe, "a.test.ts", 1, Duration::from_secs(30));

            let log = evidence.records[0].stdout_log.as_ref().unwrap();
            let stdout = fs::read_to_string(log).unwrap();
            assert_eq!(stdout.trim(), "<unset>", "{marker}, set: {explicit}");
        }
    }
}

#[test]
fn a_stderr_cut_at_the_log_limit_leaves_the_attempt_incomplete() {
    for (bytes, complete) in [(1, true), (LOG_LIMIT, false)] {
        let project = Project::new("proc-cut", &[("a.test.ts", GREEN)]);
        let mut probe = project.probe(&["flood-stderr", &bytes.to_string()]);
        let evidence = project.rerun(&mut probe, "a.test.ts", 1, Duration::from_secs(30));

        let record = &evidence.records[0];
        assert_eq!(record.outcome, AttemptOutcome::Pass, "{bytes}");
        assert_eq!(record.complete, complete, "{bytes}");
    }
}

#[test]
fn the_file_reaches_the_runner_only_as_a_dot_slash_argument_and_work_is_substituted() {
    let project = Project::new("proc-argv", &[("a b&c.test.ts", GREEN)]);
    let mut probe = project.probe(&["argv-echo", FILES, "{work}/x"]);
    let evidence = project.rerun(&mut probe, "a b&c.test.ts", 1, Duration::from_secs(30));

    let hex = |text: &str| -> String { text.bytes().map(|b| format!("{b:02x}")).collect() };
    let stdout = fs::read_to_string(evidence.records[0].stdout_log.as_ref().unwrap()).unwrap();
    let args: Vec<&str> = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("ARG "))
        .collect();
    let work = format!("{}/x", project.dir.to_string_lossy());
    assert_eq!(args, [hex("./a b&c.test.ts"), hex(&work)]);
}

#[test]
fn a_path_that_is_no_file_of_the_project_is_never_started() {
    let outside = scratch("proc-outside");
    fs::write(outside.join("o.test.ts"), GREEN).unwrap();
    let project = Project::new("proc-refused", &[("a.test.ts", GREEN)]);
    fs::create_dir(project.dir.join("folder")).unwrap();
    let linked = Command::new(probe_exe())
        .arg("link")
        .arg(project.dir.join("out-link"))
        .arg(&outside)
        .status()
        .unwrap();
    assert!(linked.success());
    let sibling = outside.file_name().unwrap().to_str().unwrap();
    let up = format!("../{sibling}/o.test.ts");
    let through = "out-link/o.test.ts";
    for path in [up.as_str(), through] {
        assert!(project.dir.join(path).is_file(), "{path} names no file");
    }
    for path in [up.as_str(), through, "missing.test.ts", "folder"] {
        let mut probe = project.probe(&["bun-like", FILES]);
        let evidence = project.rerun(&mut probe, path, 1, Duration::from_secs(30));
        let record = &evidence.records[0];
        assert!(
            matches!(&record.outcome, AttemptOutcome::SpawnFailed(why) if why.contains("not a file")),
            "{path}: {:?}",
            record.outcome
        );
    }
    let kept: Vec<_> = fs::read_dir(&project.captures).unwrap().collect();
    assert!(kept.is_empty(), "{kept:?}");
}

#[test]
fn a_capture_that_cannot_be_written_is_a_failed_start_never_a_pass() {
    let project = Project::new("proc-capture", &[("a.test.ts", GREEN)]);
    let mut probe = project.probe(&["bun-like", FILES]);
    let absent = project.dir.join("absent");
    let evidence = project.rerun_in(
        &mut probe,
        &absent,
        "a.test.ts",
        1,
        Duration::from_secs(30),
        &Cancel::new(),
    );

    assert!(matches!(
        &evidence.records[0].outcome,
        AttemptOutcome::SpawnFailed(why) if why.contains("cannot create log")
    ));
    assert_eq!(evidence.probe_calls, 1);
}

#[test]
fn ctrl_c_kills_the_process_in_flight_and_ends_the_plan() {
    let project = Project::new("proc-ctrl-c", &[("a.test.ts", "// hang\n")]);
    let mut probe = project.probe(&["bun-like", FILES]);
    let cancel = Cancel::new();
    let trip = cancel.clone();
    let helper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        trip.cancel();
    });
    let started = Instant::now();
    let evidence = project.rerun_in(
        &mut probe,
        &project.captures,
        "a.test.ts",
        3,
        Duration::from_secs(30),
        &cancel,
    );
    helper.join().unwrap();

    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(evidence.interrupted);
    assert_eq!(evidence.probe_calls, 1);
    assert_eq!(evidence.records[0].outcome, AttemptOutcome::Interrupted);
    assert_eq!(evidence.records[1].outcome, not_run(NotRun::Interrupted));
}
