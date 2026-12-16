mod common;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{probe_exe, scratch, survivors, wait_for_pids};
use dokimasia::runner::{Cancel, EnvPolicy, LOG_LIMIT, Outcome, Output, Spec, run, run_until};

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

#[cfg(windows)]
fn echoed(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("ARG "))
        .map(|hex| hex.trim().to_string())
        .collect()
}

#[cfg(windows)]
fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

/// Tree processes sleep 60 s: a run that only ends when they do was not confined.
const BOUNDED: Duration = Duration::from_secs(20);

#[cfg(windows)]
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
fn past_its_deadline_nothing_is_launched() {
    let dir = scratch("deadline-past");
    let (marker, log) = (dir.join("ran"), dir.join("late.log"));
    let spec = probe_spec(
        &["write", marker.to_str().unwrap(), "ran"],
        &dir,
        Some(log.clone()),
    );
    let result = run_until(&spec, &Cancel::new(), Some(Instant::now()));
    assert_eq!(result.outcome, Outcome::TimedOut);
    assert_eq!(result.pid, None);
    assert!(!marker.exists() && !log.exists(), "something was launched");
}

#[test]
fn a_deadline_kills_the_whole_tree_of_a_run_without_timeout() {
    let dir = scratch("deadline");
    let pidfile = dir.join("tree.pids");
    let spec = probe_spec(
        &["tree", pidfile.to_str().unwrap(), "stay"],
        &dir,
        Some(dir.join("tree.log")),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let result = run_until(&spec, &Cancel::new(), Some(deadline));
    assert_eq!(result.outcome, Outcome::TimedOut);
    assert!(
        result.duration < BOUNDED,
        "the deadline did not stop the tree: {:?}",
        result.duration
    );
    let pids = wait_for_pids(&pidfile, 2);
    assert_eq!(pids.len(), 2);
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

/// The program is found, unlike a missing one, so the logs exist when the launch fails.
#[test]
fn a_program_that_cannot_be_launched_leaves_no_log() {
    let dir = scratch("unlaunchable");
    let program = dir.join(format!("broken{}", std::env::consts::EXE_SUFFIX));
    fs::write(&program, "not a program").unwrap();
    let (log, out, err) = (
        dir.join("one.log"),
        dir.join("out.log"),
        dir.join("err.log"),
    );
    let split = Output::Split {
        stdout: out.clone(),
        stderr: err.clone(),
    };
    for output in [Output::Log(log.clone()), split] {
        let mut spec = spec(&[program.as_os_str()], &dir, None);
        spec.output = output;
        let result = run(&spec, &Cancel::new());
        assert!(
            matches!(&result.outcome, Outcome::SpawnFailed { reason } if reason.contains("spawn failed")),
            "{:?}",
            result.outcome
        );
    }
    let left: Vec<&PathBuf> = [&log, &out, &err]
        .into_iter()
        .filter(|path| path.exists())
        .collect();
    assert!(left.is_empty(), "{left:?}");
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

fn split_spec(args: &[&str], dir: &Path) -> Spec {
    let mut spec = probe_spec(args, dir, None);
    spec.output = Output::Split {
        stdout: dir.join("out.log"),
        stderr: dir.join("err.log"),
    };
    spec
}

#[test]
fn a_split_log_keeps_stdout_and_stderr_in_two_files() {
    let dir = scratch("split");
    let result = run(&split_spec(&["both-streams"], &dir), &Cancel::new());
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert!(!result.log_truncated);
    assert_eq!(
        fs::read_to_string(dir.join("out.log")).unwrap().trim(),
        "from stdout"
    );
    assert_eq!(
        fs::read_to_string(dir.join("err.log")).unwrap().trim(),
        "from stderr"
    );
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
}

#[test]
fn a_split_log_refuses_a_path_that_already_exists_on_either_side() {
    for (taken, other) in [("out.log", "err.log"), ("err.log", "out.log")] {
        let dir = scratch("split-taken");
        let target = dir.join("outside.txt");
        fs::write(&target, b"original bytes").unwrap();
        fs::hard_link(&target, dir.join(taken)).unwrap();
        let result = run(&split_spec(&["both-streams"], &dir), &Cancel::new());
        assert!(
            matches!(&result.outcome, Outcome::SpawnFailed { reason } if reason.contains("already exists")),
            "{taken}: {:?}",
            result.outcome
        );
        assert_eq!(fs::read(&target).unwrap(), b"original bytes", "{taken}");
        assert!(dir.join(taken).exists(), "{taken} removed");
        assert!(!dir.join(other).exists(), "{taken}: {other} left behind");
    }
}

#[cfg(windows)]
#[test]
fn a_split_log_that_cannot_be_removed_after_a_refusal_is_named_in_the_reason() {
    let dir = scratch("split-kept");
    fs::write(dir.join("err.log"), b"taken").unwrap();
    let icacls = |args: &[&str]| {
        let done = std::process::Command::new("icacls")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "icacls {args:?}: {done:?}");
    };
    // Everyone is denied deleting what is in the folder, files created later included.
    icacls(&["/deny", "*S-1-1-0:(OI)(CI)(DE,DC)"]);
    let result = run(&split_spec(&["both-streams"], &dir), &Cancel::new());
    icacls(&["/remove:d", "*S-1-1-0"]);

    let out = dir.join("out.log");
    assert!(out.exists(), "the removal was not refused");
    let Outcome::SpawnFailed { reason } = &result.outcome else {
        panic!("{:?}", result.outcome);
    };
    assert!(reason.contains("err.log already exists"), "{reason}");
    let left = format!("{} is left behind", out.display());
    assert!(reason.contains(&left), "{reason}");
}

#[test]
fn a_split_log_cut_on_one_stream_is_flagged_and_the_other_stream_is_whole() {
    let dir = scratch("split-truncate");
    let size = (LOG_LIMIT + 1024 * 1024).to_string();
    let result = run(&split_spec(&["print", &size], &dir), &Cancel::new());
    assert_eq!(result.outcome, Outcome::Exited { code: 0 });
    assert!(result.log_truncated);
    assert_eq!(fs::metadata(dir.join("out.log")).unwrap().len(), LOG_LIMIT);
    assert_eq!(fs::metadata(dir.join("err.log")).unwrap().len(), 0);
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

#[cfg(windows)]
const MIB: u64 = 1 << 20;

#[cfg(windows)]
#[test]
fn a_command_past_its_job_memory_limit_is_stopped() {
    let dir = scratch("memory-limit");
    let spec = probe_spec(&["hold", "128", "1000"], &dir, None);
    let result = dokimasia::runner::run_with_memory_limit(&spec, &Cancel::new(), 96 * MIB);
    assert_ne!(result.outcome, Outcome::Exited { code: 0 });
    assert!(result.memory_limit_hit);
    let resources = result.resources.expect("job resources");
    assert!(resources.peak_memory_bytes >= 96 * MIB, "{resources:?}");
    assert!(result.duration < BOUNDED, "{:?}", result.duration);
}

/// What the few processes of a tree cost on top of what they commit on purpose.
#[cfg(windows)]
const OVERHEAD: u64 = 64 * MIB;

#[cfg(windows)]
#[derive(Debug)]
struct Measured {
    peak: u64,
    cpu: Duration,
}

/// Runs `probe_child measure <args>` as a process of its own, since the harness also runs the
/// commands of other tests. Returns its snapshots and those of the measuring probes below it,
/// innermost first.
#[cfg(windows)]
fn measured(dir: &Path, args: &[&str]) -> Vec<Measured> {
    let mut spec = probe_spec(&[&["measure"], args].concat(), dir, None);
    spec.output = Output::Capture { limit: 4096 };
    spec.timeout = Some(Duration::from_secs(60));
    let result = run(&spec, &Cancel::new());
    let out = String::from_utf8_lossy(&result.stdout);
    assert_eq!(
        result.outcome,
        Outcome::Exited { code: 0 },
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(out.starts_with("UNMEASURED "), "before any command: {out}");
    out.lines()
        .filter_map(|line| line.strip_prefix("SNAPSHOT "))
        .map(|line| {
            let mut fields = line.split(' ').map(|field| field.parse::<u64>().unwrap());
            let peak = fields.next().unwrap();
            let cpu = Duration::from_micros(fields.sum());
            println!("{args:?}: peak {peak} B ({} MiB), cpu {cpu:?}", peak / MIB);
            Measured { peak, cpu }
        })
        .collect()
}

#[cfg(windows)]
fn assert_peak(cost: &Measured, committed: u64) {
    assert!(
        (committed..committed + OVERHEAD).contains(&cost.peak),
        "peak {} for {committed} bytes committed",
        cost.peak
    );
}

#[cfg(windows)]
#[test]
fn a_child_and_a_grandchild_are_counted_together_and_once() {
    let dir = scratch("measure-tree");
    let cost = measured(&dir, &["hold", "128", "1000", "hold", "128", "1000"]);
    assert_eq!(cost.len(), 1);
    assert_peak(&cost[0], 256 * MIB);
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(3)).contains(&cost[0].cpu),
        "{:?}",
        cost[0].cpu
    );
}

#[cfg(windows)]
#[test]
fn exited_commands_stay_counted_and_their_peaks_are_not_summed() {
    let dir = scratch("measure-exited");
    let cost = measured(&dir, &["hold", "192", "500", "then", "hold", "128", "500"]);
    assert_eq!(cost.len(), 1);
    assert_peak(&cost[0], 192 * MIB);
    assert!(cost[0].cpu >= Duration::from_secs(1), "{:?}", cost[0].cpu);
}

#[cfg(windows)]
#[test]
fn an_outer_job_counts_an_inner_launcher_which_counts_only_its_own_tree() {
    let dir = scratch("measure-nested");
    let cost = measured(&dir, &["hold", "256", "0", "measure", "hold", "64", "0"]);
    let [inner, outer] = &cost[..] else {
        panic!("two snapshots expected: {cost:?}");
    };
    assert_peak(inner, 64 * MIB);
    assert_peak(outer, 320 * MIB);
}

#[cfg(windows)]
#[test]
fn two_processes_alive_together_do_not_count_each_other() {
    let dir = scratch("measure-independent");
    let (big, small) = std::thread::scope(|scope| {
        let big = scope.spawn(|| measured(&dir, &["hold", "192", "1000", "meet", "big", "small"]));
        let small = measured(&dir, &["hold", "64", "0", "meet", "small", "big"]);
        (big.join().unwrap(), small)
    });
    assert_peak(&big[0], 192 * MIB);
    assert!(big[0].cpu >= Duration::from_secs(1), "{:?}", big[0].cpu);
    assert_peak(&small[0], 64 * MIB);
    assert!(
        small[0].cpu < Duration::from_millis(500),
        "{:?}",
        small[0].cpu
    );
}

#[cfg(windows)]
#[test]
fn the_measuring_process_counts_itself_from_before_its_first_command() {
    let dir = scratch("measure-self");
    let before = measured(&dir, &["keep", "96", "1000", "then", "hold", "64", "0"]);
    assert_peak(&before[0], 160 * MIB);
    let after = measured(
        &dir,
        &[
            "hold", "0", "0", "then", "keep", "96", "1000", "then", "hold", "64", "0",
        ],
    );
    assert_peak(&after[0], 160 * MIB);
    for cost in [&before[0], &after[0]] {
        assert!(cost.cpu >= Duration::from_secs(1), "{:?}", cost.cpu);
    }
}
