mod common;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{probe_exe, scratch, survivors, wait_for_pids};
use dokimasia::runner::{Cancel, EnvPolicy, LOG_LIMIT, Outcome, Output, Spec, run};

fn spec(argv: &[&std::ffi::OsStr], cwd: &Path, log: Option<PathBuf>) -> Spec {
    Spec {
        argv: argv.iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: EnvPolicy {
            inherit: true,
            ..EnvPolicy::default()
        },
        timeout: None,
        output: log.map_or(Output::Discard, Output::Log),
    }
}

fn probe_spec(args: &[&str], cwd: &Path, log: Option<PathBuf>) -> Spec {
    let probe = probe_exe();
    let mut argv = vec![probe.as_os_str()];
    argv.extend(args.iter().map(std::ffi::OsStr::new));
    spec(&argv, cwd, log)
}

fn echoed(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("ARG "))
        .map(|hex| hex.trim().to_string())
        .collect()
}

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Tree processes sleep 60 s: a run that only ends when they do was not confined.
const BOUNDED: Duration = Duration::from_secs(20);

const TRICKY: &[&str] = &[
    "plain",
    "with space",
    "say \"hi\"",
    "a\\\"b",
    "trail\\",
    "",
    "100%",
    "%PATH%",
    "&|<>^",
    "!bang!",
    "é ü 日本",
    "\"\"",
    "x y\\\\",
    "--flag=a b",
];

#[test]
fn orphaned_grandchild_dies_when_the_root_exits() {
    let dir = scratch("orphan");
    let pidfile = dir.join("tree.pids");
    let log = dir.join("tree.log");
    let result = run(
        &probe_spec(
            &["tree", pidfile.to_str().unwrap(), "exit"],
            &dir,
            Some(log),
        ),
        &Cancel::new(),
    );
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert!(
        result.duration < BOUNDED,
        "the grandchild kept the run open for {:?}",
        result.duration
    );
    let pids = wait_for_pids(&pidfile, 2);
    assert_eq!(pids.len(), 2, "root and grandchild recorded");
    assert_eq!(survivors(&pids), Vec::<u32>::new());
}

#[test]
fn timeout_kills_the_whole_tree_and_maps_to_130() {
    let dir = scratch("timeout");
    let pidfile = dir.join("tree.pids");
    let mut spec = probe_spec(
        &["tree", pidfile.to_str().unwrap(), "stay"],
        &dir,
        Some(dir.join("tree.log")),
    );
    spec.timeout = Some(Duration::from_secs(3));
    let result = run(&spec, &Cancel::new());
    assert_eq!(result.outcome, Outcome::TimedOut);
    assert_eq!(result.outcome.exit_code().code(), 130);
    assert!(
        result.duration < BOUNDED,
        "timeout did not stop the tree: {:?}",
        result.duration
    );
    let pids = wait_for_pids(&pidfile, 2);
    assert_eq!(pids.len(), 2);
    assert_eq!(survivors(&pids), Vec::<u32>::new());
}

#[test]
fn cancellation_kills_the_whole_tree() {
    let dir = scratch("cancel");
    let pidfile = dir.join("tree.pids");
    let spec = probe_spec(&["tree", pidfile.to_str().unwrap(), "stay"], &dir, None);
    let cancel = Cancel::new();
    let trigger = cancel.clone();
    let watched = pidfile.clone();
    let canceller = std::thread::spawn(move || {
        wait_for_pids(&watched, 2);
        trigger.cancel();
    });
    let result = run(&spec, &cancel);
    canceller.join().unwrap();
    assert_eq!(result.outcome, Outcome::Interrupted);
    assert!(
        result.duration < BOUNDED,
        "cancellation did not stop the tree: {:?}",
        result.duration
    );
    assert_eq!(survivors(&read_all(&pidfile)), Vec::<u32>::new());
}

fn read_all(pidfile: &Path) -> Vec<(u32, u64)> {
    common::read_pids(pidfile)
}

#[test]
fn missing_program_is_a_spawn_failure() {
    let dir = scratch("missing");
    let result = run(
        &spec(
            &[std::ffi::OsStr::new("dokimasia-no-such-program-xyz")],
            &dir,
            None,
        ),
        &Cancel::new(),
    );
    assert!(
        matches!(result.outcome, Outcome::SpawnFailed { reason } if reason.contains("not found"))
    );
}

#[test]
fn log_is_truncated_at_the_limit_and_the_child_still_exits() {
    let dir = scratch("truncate");
    let log = dir.join("big.log");
    let size = (LOG_LIMIT + 1024 * 1024).to_string();
    let result = run(
        &probe_spec(&["print", &size], &dir, Some(log.clone())),
        &Cancel::new(),
    );
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert!(result.log_truncated);
    assert_eq!(fs::metadata(&log).unwrap().len(), LOG_LIMIT);
}

#[test]
fn cwd_is_set_at_process_creation() {
    let dir = scratch("cwd");
    let log = dir.join("cwd.log");
    run(
        &probe_spec(&["cwd"], &dir, Some(log.clone())),
        &Cancel::new(),
    );
    let printed = PathBuf::from(fs::read_to_string(&log).unwrap().trim());
    assert_eq!(
        fs::canonicalize(printed).unwrap(),
        fs::canonicalize(&dir).unwrap()
    );
}

#[test]
fn env_purge_and_set_reach_the_child() {
    let dir = scratch("env");
    let purged = dir.join("purged.log");
    let mut purge = probe_spec(&["env", "PATH"], &dir, Some(purged.clone()));
    purge.env.purge_prefixes = vec!["PAT".into()];
    run(&purge, &Cancel::new());
    assert_eq!(fs::read_to_string(&purged).unwrap().trim(), "<unset>");

    let set = dir.join("set.log");
    let mut with_set = probe_spec(&["env", "DOKIMASIA_PROBE"], &dir, Some(set.clone()));
    with_set.env.set = vec![("DOKIMASIA_PROBE".into(), "value with space".into())];
    run(&with_set, &Cancel::new());
    assert_eq!(fs::read_to_string(&set).unwrap().trim(), "value with space");
}

#[cfg(windows)]
fn write_shim(dir: &Path) -> PathBuf {
    let shim = dir.join("argv-echo.cmd");
    let body = format!("@\"{}\" argv-echo %*\r\n", probe_exe().display());
    fs::write(&shim, body).unwrap();
    shim
}

#[cfg(windows)]
#[test]
fn cmd_in_a_path_with_spaces_receives_tricky_argv_unchanged() {
    let dir = scratch("dir with spaces");
    let shim = write_shim(&dir);
    let log = dir.join("argv.log");
    let mut argv = vec![shim.as_os_str()];
    argv.extend(TRICKY.iter().map(std::ffi::OsStr::new));
    let result = run(&spec(&argv, &dir, Some(log.clone())), &Cancel::new());
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert_eq!(
        echoed(&log),
        TRICKY.iter().map(|arg| hex(arg)).collect::<Vec<_>>()
    );
}

#[cfg(windows)]
#[test]
fn bare_name_resolves_through_path_and_pathext() {
    let dir = scratch("pathext");
    write_shim(&dir);
    let log = dir.join("bare.log");
    let mut bare = spec(
        &[std::ffi::OsStr::new("argv-echo"), std::ffi::OsStr::new("x")],
        &dir,
        Some(log.clone()),
    );
    bare.env.set = vec![("PATH".into(), dir.clone().into_os_string())];
    let result = run(&bare, &Cancel::new());
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert_eq!(echoed(&log), [hex("x")]);
}

#[cfg(windows)]
#[test]
fn line_break_argument_to_a_cmd_is_refused_before_spawn() {
    let dir = scratch("newline");
    let shim = write_shim(&dir);
    let log = dir.join("never.log");
    let argv = [shim.as_os_str(), std::ffi::OsStr::new("two\nlines")];
    let result = run(&spec(&argv, &dir, Some(log.clone())), &Cancel::new());
    assert!(
        matches!(result.outcome, Outcome::SpawnFailed { reason } if reason.contains("line break"))
    );
    assert!(!log.exists());
}

#[test]
fn relative_program_path_resolves_against_the_spec_cwd() {
    let dir = scratch("relative-program");
    fs::create_dir(dir.join("bin")).unwrap();
    let name = format!("probe_child{}", std::env::consts::EXE_SUFFIX);
    fs::copy(probe_exe(), dir.join("bin").join(&name)).unwrap();
    let relative = format!("bin/{name}");
    let mut spec = spec(
        &[std::ffi::OsStr::new(&relative), std::ffi::OsStr::new("cwd")],
        &dir,
        None,
    );
    spec.output = Output::Capture { limit: 4096 };
    let result = run(&spec, &Cancel::new());
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert_eq!(
        PathBuf::from(String::from_utf8_lossy(&result.stdout).trim()),
        dir
    );
}

#[test]
fn a_log_path_that_already_exists_is_refused_and_its_target_kept() {
    let dir = scratch("log-link");
    let target = dir.join("outside.txt");
    fs::write(&target, b"original bytes").unwrap();
    fs::create_dir(dir.join("logs")).unwrap();
    let log = dir.join("logs").join("step-ok-444bcb.log");
    fs::hard_link(&target, &log).unwrap();
    let result = run(
        &probe_spec(&["both-streams"], &dir, Some(log)),
        &Cancel::new(),
    );
    assert!(
        matches!(&result.outcome, Outcome::SpawnFailed { reason } if reason.contains("already exists")),
        "{:?}",
        result.outcome
    );
    assert_eq!(fs::read(&target).unwrap(), b"original bytes");
}

#[test]
fn capture_keeps_stdout_and_stderr_apart() {
    let dir = scratch("capture");
    let mut spec = probe_spec(&["both-streams"], &dir, None);
    spec.output = Output::Capture { limit: 1024 };
    let result = run(&spec, &Cancel::new());
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        "from stdout"
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stderr).trim(),
        "from stderr"
    );
    assert!(!result.capture_truncated);
}

#[test]
fn capture_past_its_limit_is_flagged() {
    let dir = scratch("capture-limit");
    let mut spec = probe_spec(&["print", "5000"], &dir, None);
    spec.output = Output::Capture { limit: 1000 };
    let result = run(&spec, &Cancel::new());
    assert_eq!(result.stdout.len(), 1000);
    assert!(result.capture_truncated);
}

/// The inner runner creates its Job Object while it already runs inside the outer one.
#[cfg(windows)]
#[test]
fn runner_inside_a_job_confines_its_own_tree() {
    let dir = scratch("nested");
    for (mode, expected) in [("exit", "Exited { code: 0 }"), ("stay", "TimedOut")] {
        let pidfile = dir.join(format!("{mode}.pids"));
        let mut spec = probe_spec(&["nested", pidfile.to_str().unwrap(), mode], &dir, None);
        spec.output = Output::Capture { limit: 1024 };
        spec.timeout = Some(Duration::from_secs(30));
        let result = run(&spec, &Cancel::new());
        assert_eq!(result.outcome, Outcome::Exited { code: 0 }, "{mode}");
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), expected);
        assert!(result.duration < BOUNDED, "{mode}: {:?}", result.duration);
        let pids = wait_for_pids(&pidfile, 2);
        assert_eq!(pids.len(), 2, "{mode}");
        assert_eq!(survivors(&pids), Vec::<u32>::new(), "{mode}");
    }
}
