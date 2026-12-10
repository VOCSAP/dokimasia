mod common;

use std::ffi::OsString;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use std::time::{Duration, Instant};

use common::{probe_exe, scratch, survivors, wait_for_pids};
use dokimasia::contract::{CleanupStatus, ExitCode};
use dokimasia::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};
use dokimasia::temp::{ScratchProvider, WorkDir};

const LIMIT: Duration = Duration::from_secs(30);

fn inherit() -> EnvPolicy {
    EnvPolicy {
        inherit: true,
        ..EnvPolicy::default()
    }
}

fn argv(parts: &[&std::ffi::OsStr]) -> Vec<OsString> {
    parts.iter().map(OsString::from).collect()
}

#[test]
fn a_hanging_provider_is_cut_by_its_timeout_with_its_tree() {
    let dir = scratch("hang");
    let pidfile = dir.join("hang.pids");
    let probe = probe_exe();
    let provider = ScratchProvider {
        create: argv(&[probe.as_os_str(), "leaf".as_ref(), pidfile.as_os_str()]),
        remove: argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };
    let started = Instant::now();
    let failure =
        WorkDir::create(Some(&provider), &dir, &inherit(), Duration::from_secs(2)).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "provider ran {:?}",
        started.elapsed()
    );
    assert_eq!(failure.code, ExitCode::Environment);
    assert!(failure.reason.contains("timed out"), "{}", failure.reason);
    assert_eq!(survivors(&wait_for_pids(&pidfile, 1)), Vec::<u32>::new());
}

#[test]
fn provider_commands_get_the_purged_environment() {
    let dir = scratch("purge");
    let probe = probe_exe();
    let provider = ScratchProvider {
        create: argv(&[
            probe.as_os_str(),
            "scratch-create-unless-path".as_ref(),
            dir.as_os_str(),
        ]),
        remove: argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };
    let mut env = inherit();
    env.purge_prefixes = vec!["PAT".into()];
    let work = WorkDir::create(Some(&provider), &dir, &env, LIMIT);
    assert!(work.is_ok(), "provider saw PATH: {:?}", work.err());
}

fn run_in(work: &WorkDir, args: &[&str], timeout: Option<Duration>) -> Outcome {
    let probe = probe_exe();
    let mut argv = vec![probe.into_os_string()];
    argv.extend(args.iter().map(OsString::from));
    let mut env = inherit();
    env.set = work.child_env();
    let spec = Spec {
        argv,
        cwd: work.path().to_path_buf(),
        env,
        timeout,
        output: Output::Discard,
    };
    runner::run(&spec, &Cancel::new()).outcome
}

#[test]
fn work_dir_is_removed_after_a_step_timed_out_inside_it() {
    let (provider, root) = provider("remove");
    let work = WorkDir::create(Some(&provider), &root, &inherit(), LIMIT).unwrap();
    let path = work.path().to_path_buf();
    let pidfile = work.tmp_dir().join("tree.pids");
    let outcome = run_in(
        &work,
        &["tree", pidfile.to_str().unwrap(), "stay"],
        Some(Duration::from_secs(2)),
    );
    assert_eq!(outcome, Outcome::TimedOut);
    let cleanup = work.finish();
    assert_eq!(
        cleanup.status,
        CleanupStatus::Removed,
        "{:?}",
        cleanup.reason
    );
    assert!(!path.exists());
}

#[test]
fn work_dir_is_removed_after_a_failed_step() {
    let (provider, root) = provider("remove");
    let work = WorkDir::create(Some(&provider), &root, &inherit(), LIMIT).unwrap();
    let path = work.path().to_path_buf();
    assert_eq!(
        run_in(&work, &["exit", "1"], None),
        Outcome::Exited { code: 1 }
    );
    assert_eq!(work.finish().status, CleanupStatus::Removed);
    assert!(!path.exists());
}

#[test]
fn provider_path_is_the_first_line_of_its_output() {
    let dir = scratch("lines");
    let probe = probe_exe();
    let provider = ScratchProvider {
        create: argv(&[
            probe.as_os_str(),
            "scratch-create-chatty".as_ref(),
            dir.as_os_str(),
        ]),
        remove: argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };
    let work = WorkDir::create(Some(&provider), &dir, &inherit(), LIMIT).unwrap();
    assert!(work.path().starts_with(&dir));
}

fn provider(remove_mode: &str) -> (ScratchProvider, PathBuf) {
    let root = scratch("provider");
    let trash = root.join("trash");
    fs::create_dir(&trash).unwrap();
    let probe = probe_exe();
    let remove = match remove_mode {
        "remove" => argv(&[
            probe.as_os_str(),
            "scratch-remove".as_ref(),
            trash.as_os_str(),
        ]),
        _ => argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };
    let create = argv(&[
        probe.as_os_str(),
        "scratch-create".as_ref(),
        root.as_os_str(),
    ]);
    (ScratchProvider { create, remove }, root)
}

#[test]
fn provider_removes_the_work_dir_on_finish() {
    let (provider, root) = provider("remove");
    let work = WorkDir::create(Some(&provider), &root, &inherit(), LIMIT).unwrap();
    let path = work.path().to_path_buf();
    fs::write(work.tmp_dir().join("left-by-a-step.txt"), b"x").unwrap();
    let cleanup = work.finish();
    assert_eq!(cleanup.status, CleanupStatus::Removed);
    assert_eq!(cleanup.work_dir.as_deref(), path.to_str());
    assert!(!path.exists());
}

#[test]
fn finalizer_removes_the_work_dir_after_a_panic() {
    let (provider, root) = provider("remove");
    let mut seen = None;
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let work = WorkDir::create(Some(&provider), &root, &inherit(), LIMIT).unwrap();
        seen = Some(work.path().to_path_buf());
        panic!("step crashed");
    }));
    assert!(outcome.is_err());
    let path = seen.expect("work dir created before the panic");
    assert!(!path.exists());
}

#[test]
fn refused_removal_is_left_with_the_operator_command() {
    let (provider, root) = provider("refuse");
    let work = WorkDir::create(Some(&provider), &root, &inherit(), LIMIT).unwrap();
    let path = work.path().to_path_buf();
    let cleanup = work.finish();
    assert_eq!(cleanup.status, CleanupStatus::Left);
    assert!(cleanup.reason.unwrap().contains("refused: folder busy"));
    assert!(
        cleanup
            .operator_command
            .unwrap()
            .contains(path.to_str().unwrap())
    );
    assert!(path.is_dir());
}

#[test]
fn without_provider_the_work_dir_is_left_and_kept() {
    let root = scratch("fallback").join("work");
    let work = WorkDir::create(None, &root, &inherit(), LIMIT).unwrap();
    let path = work.path().to_path_buf();
    assert!(path.starts_with(&root));
    let cleanup = work.finish();
    assert_eq!(cleanup.status, CleanupStatus::Left);
    assert_eq!(cleanup.work_dir.as_deref(), path.to_str());
    assert!(cleanup.operator_command.is_none());
    assert!(path.is_dir());
}

#[test]
fn children_temp_variables_point_inside_the_work_dir() {
    let work = WorkDir::create(None, &scratch("env").join("work"), &inherit(), LIMIT).unwrap();
    let env = work.child_env();
    let keys: Vec<_> = env
        .iter()
        .map(|(key, _)| key.to_string_lossy().into_owned())
        .collect();
    assert_eq!(keys, ["TEMP", "TMP", "TMPDIR"]);
    for (_, value) in &env {
        assert_eq!(PathBuf::from(value), work.tmp_dir());
    }
    assert!(work.tmp_dir().is_dir());
}

#[test]
fn failing_provider_create_is_an_environment_failure() {
    let probe = probe_exe();
    let provider = ScratchProvider {
        create: argv(&[probe.as_os_str(), "exit".as_ref(), "3".as_ref()]),
        remove: argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };
    let failure =
        WorkDir::create(Some(&provider), &scratch("unused"), &inherit(), LIMIT).unwrap_err();
    assert_eq!(failure.code, ExitCode::Environment);
}
