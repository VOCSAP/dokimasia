mod common;

use std::fs;
use std::time::SystemTime;

use common::scratch;
use dokimasia::contract::Project;
use dokimasia::state::{
    PROCESS_DISAPPEARED, Reconciled, RunFiles, RunState, mark_done, read_state, reconcile,
    runs_dir, write_state,
};

fn project() -> Project {
    Project {
        root: "/path/to/project".into(),
        id: "project".into(),
        config_md5: "0".repeat(32),
    }
}

fn started(files: &RunFiles) -> RunState {
    let state = RunState::for_current_process(files.run_id(), "gate", project(), SystemTime::now());
    write_state(files, &state).unwrap();
    state
}

#[test]
fn state_round_trips_through_its_flat_file() {
    let files = RunFiles::new(
        &runs_dir(&scratch("roundtrip")),
        "20261210T120000-gate-0a1b",
    );
    let state = started(&files);
    assert_eq!(read_state(&files).unwrap(), state);
}

#[test]
fn live_process_is_reported_running() {
    let files = RunFiles::new(&runs_dir(&scratch("running")), "20261210T120000-gate-0a1c");
    started(&files);
    assert_eq!(reconcile(&files).unwrap(), Reconciled::Running);
    assert!(!files.verdict().exists());
}

#[test]
fn done_marker_means_finished() {
    let files = RunFiles::new(&runs_dir(&scratch("done")), "20261210T120000-gate-0a1d");
    started(&files);
    mark_done(&files).unwrap();
    assert_eq!(reconcile(&files).unwrap(), Reconciled::Finished);
}

#[test]
fn vanished_process_becomes_an_error_verdict_with_cleanup_unattested() {
    let files = RunFiles::new(&runs_dir(&scratch("vanished")), "20261210T120000-gate-0a1e");
    let mut state = started(&files);
    state.pid = u32::MAX;
    state.work_dir = Some("/path/to/work".into());
    write_state(&files, &state).unwrap();

    assert_eq!(reconcile(&files).unwrap(), Reconciled::Disappeared);
    let verdict: serde_json::Value =
        serde_json::from_slice(&fs::read(files.verdict()).unwrap()).unwrap();
    assert_eq!(verdict["verdict"], "error");
    assert_eq!(verdict["reason"], PROCESS_DISAPPEARED);
    assert_eq!(verdict["exit_code"], 130);
    assert_eq!(verdict["schema"], "dokimasia.gate/1");
    assert_eq!(verdict["cleanup"]["status"], "left");
    assert_eq!(verdict["cleanup"]["work_dir"], "/path/to/work");
    assert!(!files.done().exists());
}

#[test]
fn unknown_run_is_a_usage_failure() {
    let files = RunFiles::new(&runs_dir(&scratch("unknown")), "20261210T120000-gate-ffff");
    assert_eq!(reconcile(&files).unwrap_err().code.code(), 2);
}
