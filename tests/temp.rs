mod common;

use std::ffi::OsString;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use common::{probe_exe, scratch};
use dokimasia::contract::{CleanupStatus, ExitCode};
use dokimasia::temp::{ScratchProvider, WorkDir};

fn argv(parts: &[&std::ffi::OsStr]) -> Vec<OsString> {
    parts.iter().map(OsString::from).collect()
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
    let work = WorkDir::create(Some(&provider), &root).unwrap();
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
        let work = WorkDir::create(Some(&provider), &root).unwrap();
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
    let work = WorkDir::create(Some(&provider), &root).unwrap();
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
    let work = WorkDir::create(None, &root).unwrap();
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
    let work = WorkDir::create(None, &scratch("env").join("work")).unwrap();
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
    let failure = WorkDir::create(Some(&provider), &scratch("unused")).unwrap_err();
    assert_eq!(failure.code, ExitCode::Environment);
}
