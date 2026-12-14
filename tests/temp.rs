mod common;

use std::ffi::OsString;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use std::time::{Duration, Instant, SystemTime};

use common::{probe_exe, scratch, survivors, wait_for_pids};
use dokimasia::contract::{Cleanup, CleanupStatus, ExitCode, Failure, Project};
use dokimasia::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};
use dokimasia::state::{self, RunFiles, RunState};
use dokimasia::temp::{ScratchProvider, WorkDir};

const LIMIT: Duration = Duration::from_secs(30);

fn run_state(name: &str) -> (RunFiles, RunState) {
    let files = RunFiles::new(&scratch(name).join("runs"), "run");
    let project = Project {
        root: String::new(),
        id: String::new(),
        config_md5: String::new(),
    };
    let state = RunState::for_current_process("run", "gate", project, SystemTime::now());
    (files, state)
}

fn create(
    provider: Option<&ScratchProvider>,
    root: &Path,
    timeout: Duration,
) -> Result<WorkDir, Failure> {
    let (files, mut state) = run_state("run");
    WorkDir::create(
        provider,
        root,
        timeout,
        None,
        &files,
        &mut state,
        &Cancel::new(),
    )
}

fn recorded(files: &RunFiles) -> Cleanup {
    state::read_state(files)
        .unwrap()
        .cleanup
        .expect("cleanup recorded in the run state")
}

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
    let failure = create(Some(&provider), &dir, Duration::from_secs(2)).unwrap_err();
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
fn provider_commands_inherit_the_environment_without_reserved_keys() {
    const RESERVED: &str = "DOKIMASIA_PROVIDER_PROBE";
    // SAFETY: no other test of this binary reads or writes this variable.
    unsafe { std::env::set_var(RESERVED, "leaked") };
    let dir = scratch("provider-env");
    let probe = probe_exe();
    let provider = ScratchProvider {
        create: argv(&[
            probe.as_os_str(),
            "scratch-create-unless-env".as_ref(),
            RESERVED.as_ref(),
            dir.as_os_str(),
        ]),
        remove: argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };
    let work = create(Some(&provider), &dir, LIMIT);
    assert!(work.is_ok(), "provider saw {RESERVED}: {:?}", work.err());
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
    let work = create(Some(&provider), &root, LIMIT).unwrap();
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
    let work = create(Some(&provider), &root, LIMIT).unwrap();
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
    let work = create(Some(&provider), &dir, LIMIT).unwrap();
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
    let work = create(Some(&provider), &root, LIMIT).unwrap();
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
        let work = create(Some(&provider), &root, LIMIT).unwrap();
        seen = Some(work.path().to_path_buf());
        panic!("step crashed");
    }));
    assert!(outcome.is_err());
    let path = seen.expect("work dir created before the panic");
    assert!(!path.exists());
}

#[test]
fn work_dir_is_in_the_run_state_as_soon_as_it_exists() {
    let (provider, root) = provider("refuse");
    let (files, mut state) = run_state("created");
    let work = WorkDir::create(
        Some(&provider),
        &root,
        LIMIT,
        None,
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap();
    let path = work.path().to_str().unwrap().to_string();
    assert_eq!(state.work_dir.as_deref(), Some(path.as_str()));
    let written = state::read_state(&files).unwrap();
    assert_eq!(written.work_dir.as_deref(), Some(path.as_str()));
}

#[test]
fn a_work_dir_dropped_by_a_panic_records_its_cleanup() {
    for (mode, status) in [
        ("remove", CleanupStatus::Removed),
        ("refuse", CleanupStatus::Left),
    ] {
        let (provider, root) = provider(mode);
        let (files, mut state) = run_state("dropped");
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let _work = WorkDir::create(
                Some(&provider),
                &root,
                LIMIT,
                None,
                &files,
                &mut state,
                &Cancel::new(),
            )
            .unwrap();
            panic!("step crashed");
        }));
        assert!(outcome.is_err());
        let cleanup = recorded(&files);
        assert_eq!(cleanup.status, status, "{mode}: {:?}", cleanup.reason);
        assert_eq!(cleanup.work_dir, state.work_dir, "{mode}");
    }
}

#[test]
fn finish_records_the_cleanup_it_returns() {
    let (provider, root) = provider("remove");
    let (files, mut state) = run_state("finished");
    let work = WorkDir::create(
        Some(&provider),
        &root,
        LIMIT,
        None,
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap();
    let cleanup = work.finish();
    assert_eq!(cleanup.status, CleanupStatus::Removed);
    assert_eq!(recorded(&files), cleanup);
}

#[test]
fn a_stale_state_write_keeps_the_recorded_cleanup() {
    let (provider, root) = provider("remove");
    let (files, mut state) = run_state("stale");
    let work = WorkDir::create(
        Some(&provider),
        &root,
        LIMIT,
        None,
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap();
    let cleanup = work.finish();
    assert!(state.cleanup.is_none());
    state::write_state(&files, &state).unwrap();
    assert_eq!(recorded(&files), cleanup);
}

#[test]
fn keep_leaves_the_work_dir_and_reports_it_kept() {
    let (provider, root) = provider("remove");
    let (files, mut state) = run_state("kept");
    let work = WorkDir::create(
        Some(&provider),
        &root,
        LIMIT,
        None,
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap();
    let path = work.path().to_path_buf();
    let cleanup = work.keep();
    assert_eq!(cleanup.status, CleanupStatus::Kept);
    assert_eq!(cleanup.work_dir.as_deref(), path.to_str());
    assert!(path.is_dir(), "keep removed the work dir");
    assert_eq!(recorded(&files), cleanup);
}

#[test]
fn an_adopted_work_dir_is_recorded_and_always_kept() {
    let given = scratch("given");
    let (files, mut state) = run_state("adopted");
    let work = WorkDir::adopt(&given, None, &files, &mut state).unwrap();
    assert_eq!(state.work_dir.as_deref(), given.to_str());
    assert_eq!(
        state::read_state(&files).unwrap().work_dir.as_deref(),
        given.to_str()
    );
    assert!(work.tmp_dir().is_dir());
    let cleanup = work.finish();
    assert_eq!(cleanup.status, CleanupStatus::Kept);
    assert_eq!(recorded(&files), cleanup);

    let (files, mut state) = run_state("adopted-dropped");
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let _work = WorkDir::adopt(&given, None, &files, &mut state).unwrap();
        panic!("step crashed");
    }));
    assert!(outcome.is_err());
    assert_eq!(recorded(&files).status, CleanupStatus::Kept);
    assert!(given.is_dir(), "an adopted work dir was removed");
}

#[cfg(windows)]
#[test]
fn adopt_refuses_a_linked_repo_tmp_or_logs() {
    for name in ["repo", "tmp", "logs"] {
        let given = scratch("adopt-link");
        let target = scratch("adopt-link-target");
        let link = given.join(name);
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{name}: mklink failed");
        let (files, mut state) = run_state("adopt-link");
        let refused = WorkDir::adopt(&given, None, &files, &mut state);
        let failure = refused.expect_err(name);
        assert_eq!(failure.code, ExitCode::Usage, "{name}: {}", failure.reason);
    }
}

#[test]
fn a_provider_folder_that_is_a_link_is_refused_before_anything_is_written() {
    let (root, target) = (scratch("linked-root"), scratch("linked-target"));
    let probe = probe_exe();
    let provider = ScratchProvider {
        create: argv(&[
            probe.as_os_str(),
            "scratch-create-link".as_ref(),
            root.as_os_str(),
            target.as_os_str(),
        ]),
        remove: argv(&[probe.as_os_str(), "scratch-refuse".as_ref()]),
    };

    let (files, mut state) = run_state("linked-provider-run");
    let failure = WorkDir::create(
        Some(&provider),
        &root,
        LIMIT,
        None,
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap_err();
    assert_eq!(failure.code, ExitCode::Environment, "{}", failure.reason);
    let cleanup = recorded(&files);
    assert_eq!(cleanup.status, CleanupStatus::Left);
    assert_eq!(cleanup.operator_command, None);
    let link = cleanup.work_dir.unwrap();
    let reason = cleanup.reason.unwrap();
    let target_name = target.file_name().unwrap().to_string_lossy().into_owned();
    for part in [link.as_str(), "link", &target_name] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
    let failure =
        dokimasia::temp::create_persistent(Some(&provider), &root, LIMIT, None, &Cancel::new())
            .unwrap_err();
    assert_eq!(failure.code, ExitCode::Environment, "{}", failure.reason);
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn a_work_dir_inside_the_source_is_refused_before_anything_is_written() {
    let (provider, source) = provider("remove");
    let (files, mut state) = run_state("inside-provider");
    let failure = WorkDir::create(
        Some(&provider),
        &source,
        LIMIT,
        Some(&source),
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap_err();
    assert_eq!(failure.code, ExitCode::Usage, "{}", failure.reason);
    let created: Vec<PathBuf> = fs::read_dir(&source)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().is_some_and(|n| n != "trash"))
        .collect();
    assert_eq!(created.len(), 1, "{created:?}");
    assert!(
        !created[0].join("tmp").exists(),
        "tmp created inside the source"
    );
    let folder = created[0].to_string_lossy().into_owned();
    assert_eq!(state.work_dir.as_deref(), Some(folder.as_str()));
    let cleanup = recorded(&files);
    assert_eq!(cleanup.status, CleanupStatus::Left);
    assert_eq!(cleanup.work_dir.as_deref(), Some(folder.as_str()));
    assert!(
        cleanup
            .operator_command
            .is_some_and(|command| command.ends_with(&folder)),
        "no remove command for {folder}"
    );
    // Nothing records a persistent folder, so its refusal has to carry the command.
    let failure = dokimasia::temp::create_persistent(
        Some(&provider),
        &source,
        LIMIT,
        Some(&source),
        &Cancel::new(),
    )
    .unwrap_err();
    assert!(
        failure.reason.contains("; remove by hand: "),
        "{}",
        failure.reason
    );

    let fallback = source.join("work");
    let (files, mut state) = run_state("inside-fallback");
    let failure = WorkDir::create(
        None,
        &fallback,
        LIMIT,
        Some(&source),
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap_err();
    assert_eq!(failure.code, ExitCode::Usage);
    assert!(!fallback.exists());

    let given = source.join("given");
    fs::create_dir(&given).unwrap();
    let (files, mut state) = run_state("inside-adopted");
    let failure = WorkDir::adopt(&given, Some(&source), &files, &mut state).unwrap_err();
    assert_eq!(failure.code, ExitCode::Usage);
    assert!(!given.join("tmp").exists());
    assert!(!files.state().exists());
}

#[test]
fn a_work_dir_outside_the_source_is_accepted() {
    let (provider, root) = provider("remove");
    let source = scratch("source");
    let (files, mut state) = run_state("outside");
    let work = WorkDir::create(
        Some(&provider),
        &root,
        LIMIT,
        Some(&source),
        &files,
        &mut state,
        &Cancel::new(),
    )
    .unwrap();
    assert!(work.tmp_dir().is_dir());
}

#[test]
fn adopt_refuses_a_logs_directory_that_is_not_empty() {
    let given = scratch("adopt-logs");
    fs::create_dir(given.join("logs")).unwrap();
    fs::write(given.join("logs").join("step-old-000000.log"), b"old").unwrap();
    let (files, mut state) = run_state("adopt-logs");
    let failure = WorkDir::adopt(&given, None, &files, &mut state).unwrap_err();
    assert_eq!(failure.code, ExitCode::Usage, "{}", failure.reason);
    assert!(!files.state().exists());
}

#[test]
fn adopting_a_missing_directory_is_a_usage_error() {
    let (files, mut state) = run_state("adopt-missing");
    let missing = scratch("adopt-missing").join("absent");
    let failure = WorkDir::adopt(&missing, None, &files, &mut state).unwrap_err();
    assert_eq!(failure.code, ExitCode::Usage);
    assert!(!missing.exists());
}

#[test]
fn refused_removal_is_left_with_the_operator_command() {
    let (provider, root) = provider("refuse");
    let work = create(Some(&provider), &root, LIMIT).unwrap();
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
    let work = create(None, &root, LIMIT).unwrap();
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
    let work = create(None, &scratch("env").join("work"), LIMIT).unwrap();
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
    let failure = create(Some(&provider), &scratch("unused"), LIMIT).unwrap_err();
    assert_eq!(failure.code, ExitCode::Environment);
}

#[test]
fn a_removal_asked_after_an_interrupt_starts_no_command() {
    let root = scratch("cancelled-remove");
    // A program that does not exist: starting it would be reported instead.
    let provider = ScratchProvider {
        create: vec!["dokimasia-absent".into()],
        remove: vec!["dokimasia-absent".into()],
    };
    let cancel = Cancel::new();
    cancel.cancel();

    let cleanup = dokimasia::temp::remove(Some(&provider), &root, LIMIT, &cancel);

    assert_eq!(cleanup.status, CleanupStatus::Left);
    assert_eq!(
        cleanup.reason.as_deref(),
        Some("scratch provider remove: interrupted")
    );
}
