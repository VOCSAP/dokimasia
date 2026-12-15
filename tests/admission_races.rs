//! Orders of events between gates that the admission has to survive. Each test forces its
//! order with files or channels the probes wait on, never with a delay.

#![cfg(windows)]

mod common;

use std::fs;
use std::io::Read;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
use dokimasia::admission::{self, Admission, Claims, Publisher};
use dokimasia::runner::Cancel;
use serde_json::Value;

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=probe",
            "-c",
            "user.email=probe@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// TOML literal string of the probe child, used as `argv[0]`.
fn probe() -> String {
    format!("'{}'", probe_exe().display())
}

/// A git repository whose gate has one passing step, and a state home beside it.
struct Bench {
    repo: PathBuf,
    home: PathBuf,
}

impl Bench {
    fn new(name: &str) -> Bench {
        Bench::with_step(name, &["exit", "0"])
    }

    /// A bench whose only step runs the probe with `step`.
    fn with_step(name: &str, step: &[&str]) -> Bench {
        let top = scratch(name);
        let (repo, home) = (top.join("repo"), top.join("home"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        git(&repo, &["init", "-q"]);
        let step: Vec<String> = step.iter().map(|arg| format!("'{arg}'")).collect();
        fs::write(
            repo.join("dokimasia.toml"),
            format!(
                "schema = 1\n[gate]\nsteps = [{{ name = \"ok\", argv = [{}, {}] }}]\n",
                probe(),
                step.join(", ")
            ),
        )
        .unwrap();
        fs::write(repo.join("a.txt"), "alpha\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        Bench { repo, home }
    }

    /// `[scratch]` commands and two places, written in the state home.
    fn provide(&self, create: &[&str], remove: &[&str]) {
        let argv = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| format!("'{arg}'")).collect();
            format!("[{}, {}]", probe(), args.join(", "))
        };
        fs::write(
            self.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = {}\nremove = {}\n[gate]\nmax_parallel = 2\n",
                argv(create),
                argv(remove)
            ),
        )
        .unwrap();
    }

    fn spawn(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .args(args)
            .current_dir(&self.repo)
            .env("DOKIMASIA_HOME", &self.home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn state(&self, run_id: &str) -> Value {
        let path = self.home.join("runs").join(format!("{run_id}.state.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
}

/// Waits for a file that a probe writes to say it reached its place. The limit only stops a
/// test whose probe never came; it decides no order.
fn wait_for(path: &Path) {
    let limit = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < limit, "{} never appeared", path.display());
        sleep(Duration::from_millis(10));
    }
}

/// The run id a gate prints once it is admitted. Read byte by byte: a buffered read would
/// swallow what follows the first line.
fn announced(gate: &mut Child) -> String {
    let out = gate.stdout.as_mut().unwrap();
    let mut marker = Vec::new();
    let mut byte = [0];
    while out.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
        marker.push(byte[0]);
    }
    let marker = String::from_utf8_lossy(&marker).into_owned();
    marker
        .strip_prefix("dokimasia gate: run ")
        .and_then(|rest| rest.split_once(" started"))
        .map(|(run_id, _)| run_id.to_string())
        .unwrap_or_else(|| panic!("the gate never started: {marker}"))
}

/// A probe holding the admission transaction of a home until released or dropped.
struct TransactionHeld {
    probe: Child,
    release: PathBuf,
}

impl TransactionHeld {
    fn take(home: &Path) -> TransactionHeld {
        let flags = scratch("transaction");
        let (ready, release) = (flags.join("ready"), flags.join("release"));
        let probe = Command::new(probe_exe().with_file_name("probe_repo_lock.exe"))
            .arg("lock-hold")
            .arg(home.join("admission"))
            .arg("exclusive")
            .args([&ready, &release])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let held = TransactionHeld { probe, release };
        wait_for(&ready);
        held
    }

    fn release(mut self) {
        fs::write(&self.release, "").unwrap();
        assert!(self.probe.wait().unwrap().success());
    }
}

impl Drop for TransactionHeld {
    fn drop(&mut self) {
        let _ = self.probe.kill();
        let _ = self.probe.wait();
    }
}

fn entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// A gate is handed a folder, and another gate takes the admission transaction before the
/// first one can claim it: the folder may be about to be written by that other gate, so the
/// first one calls no remove, empty folder or not, and says it left the folder.
#[test]
fn a_gate_that_cannot_claim_the_folder_it_was_handed_removes_nothing() {
    let bench = Bench::new("claim-refused");
    let flags = scratch("claim-refused-flags");
    let given = flags.join("given");
    let (arrived, release, removed) = (
        flags.join("arrived"),
        flags.join("release"),
        flags.join("removed.log"),
    );
    let text = |path: &Path| path.to_str().unwrap().to_string();
    bench.provide(
        &[
            "scratch-create-held",
            &text(&given),
            &text(&arrived),
            &text(&release),
        ],
        &["scratch-remove-count", &text(&removed)],
    );

    let mut first = bench.spawn(&["gate", "--no-lot"]);
    let run_id = announced(&mut first);
    wait_for(&arrived);
    let other = TransactionHeld::take(&bench.home);
    fs::write(&release, "").unwrap();
    let output = first.wait_with_output().unwrap();
    other.release();

    let report = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(5), "{report}");
    assert!(report.contains("[admission]"), "{report}");
    assert!(!removed.exists(), "the provider removed {given:?}");
    assert!(entries(&given).is_empty());
    let cleanup = &bench.state(&run_id)["cleanup"];
    assert_eq!(cleanup["status"], "left", "{cleanup}");
    assert_eq!(cleanup["reason"], "ownership not established", "{cleanup}");
    let command = cleanup["operator_command"].as_str().unwrap();
    assert!(command.contains("scratch-remove-count"), "{command}");
    assert!(command.ends_with(given.to_str().unwrap()), "{command}");
}

/// A provider that hands one folder out twice, which no conforming provider does: the gate
/// that fails to claim it removes nothing of the files the other gate works on in it.
#[test]
fn a_gate_handed_a_folder_another_gate_works_in_leaves_what_that_gate_wrote() {
    let flags = scratch("same-folder-flags");
    let (given, arrived, release, removed, release_b) = (
        flags.join("given"),
        flags.join("arrived"),
        flags.join("release"),
        flags.join("removed.log"),
        flags.join("release-b"),
    );
    let text = |path: &Path| path.to_str().unwrap().to_string();
    let first_bench = Bench::new("same-folder-a");
    let second_bench = Bench::with_step("same-folder-b", &["wait-file", &text(&release_b), "60"]);
    let second_bench = Bench {
        repo: second_bench.repo,
        home: first_bench.home.clone(),
    };
    first_bench.provide(
        &[
            "scratch-create-held",
            &text(&given),
            &text(&arrived),
            &text(&release),
        ],
        &["scratch-remove-count", &text(&removed)],
    );

    let mut first = first_bench.spawn(&["gate", "--no-lot"]);
    let first_id = announced(&mut first);
    wait_for(&arrived);
    let mut second = second_bench.spawn(&["gate", "--no-lot"]);
    announced(&mut second);
    let sentinel = given.join("repo").join("a.txt");
    wait_for(&sentinel);
    let written = fs::read(&sentinel).unwrap();

    fs::write(&release, "").unwrap();
    let ended = first.wait_with_output().unwrap();
    let report = String::from_utf8_lossy(&ended.stdout);
    assert_eq!(ended.status.code(), Some(5), "{report}");
    assert!(report.contains("[work]"), "{report}");
    assert!(!removed.exists(), "the provider removed the folder");
    assert_eq!(fs::read(&sentinel).unwrap(), written);
    let cleanup = &first_bench.state(&first_id)["cleanup"];
    assert_eq!(cleanup["status"], "left", "{cleanup}");

    fs::write(&release_b, "").unwrap();
    assert_eq!(second.wait().unwrap().code(), Some(0));
    let removals = fs::read_to_string(&removed).unwrap();
    assert_eq!(removals.lines().count(), 1, "{removals}");
    assert_eq!(
        fs::canonicalize(removals.trim()).unwrap(),
        fs::canonicalize(&given).unwrap()
    );
}

/// Several places are said to be experimental when a gate is admitted, one place says nothing.
#[test]
fn a_gate_admitted_among_several_places_says_they_are_experimental() {
    let bench = Bench::new("experimental");
    let stderr_of = |bench: &Bench| {
        let output = bench
            .spawn(&["gate", "--no-lot"])
            .wait_with_output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    assert!(!stderr_of(&bench).contains("experimental"));

    fs::write(bench.home.join("config.toml"), "[gate]\nmax_parallel = 2\n").unwrap();
    let said = stderr_of(&bench);
    assert_eq!(said.matches("experimental").count(), 1, "{said}");
    assert_eq!(said.lines().count(), 1, "{said}");
    assert!(said.trim_end().ends_with("run dokimasia doctor"), "{said}");
}

/// What keeps a writer from the file it is aimed at.
#[derive(Clone, Copy)]
enum Hold {
    /// A running gate reserved the file.
    Gate,
    /// Another process holds the admission transaction.
    Transaction,
}

/// The run id that the gate announces on its first line.
fn run_id_of(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|line| {
            line.strip_prefix("dokimasia gate: run ")?
                .split_once(" started")
                .map(|(run_id, _)| run_id.to_string())
        })
        .unwrap_or_else(|| panic!("no run announced: {stdout}"))
}

/// Runs the command `args` of `bench` with `--json out`, and returns its exit code and stderr.
fn json_run(bench: &Bench, out: &Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(out)
        .args(args)
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &bench.home)
        .output()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Every writer of a `--json` file, run as the real binary, writes nothing where `how` holds
/// the file, and says why.
fn writers_leave_a_held_output_alone(name: &str, how: Hold) {
    let finished = Bench::new(&format!("{name}-finished"));
    let release = scratch(&format!("{name}-release")).join("release");
    let held_by = Bench::with_step(
        &format!("{name}-holder"),
        &["wait-file", release.to_str().unwrap(), "60"],
    );
    let other = Bench::new(&format!("{name}-other"));
    let holder = Bench {
        repo: held_by.repo.clone(),
        home: finished.home.clone(),
    };
    fs::write(
        finished.home.join("config.toml"),
        "[gate]\nmax_parallel = 2\n",
    )
    .unwrap();

    let ended = finished
        .spawn(&["gate", "--no-lot"])
        .wait_with_output()
        .unwrap();
    assert_eq!(ended.status.code(), Some(0));
    let finished_id = run_id_of(&String::from_utf8_lossy(&ended.stdout));
    let mut running = holder.spawn(&["gate", "--no-lot"]);
    let running_id = announced(&mut running);
    // Announced, a gate still takes the transaction once more to claim its work folder.
    let limit = Instant::now() + Duration::from_secs(60);
    while holder.state(&running_id)["work_dir"].is_null() {
        assert!(Instant::now() < limit, "the gate never claimed its folder");
        sleep(Duration::from_millis(10));
    }

    let out = scratch(&format!("{name}-out")).join("out.json");
    fs::write(&out, "sentinel").unwrap();
    let (_gate, _transaction, why) = match how {
        Hold::Gate => {
            let mut gate = reserve(&finished.home, &common_dir(&other), &out, None).unwrap();
            gate.announce().unwrap();
            (Some(gate), None, "[output]")
        }
        Hold::Transaction => (
            None,
            Some(TransactionHeld::take(&finished.home)),
            "[admission]",
        ),
    };

    let sites: [(&str, &[&str], Option<i32>); 4] = [
        ("cli::finish", &["mirror", "list"], Some(5)),
        (
            "the writer of a failure",
            &["gate", "status", "no-such-run"],
            Some(2),
        ),
        (
            "status of a running gate",
            &["gate", "status", &running_id],
            Some(5),
        ),
        (
            "status of a finished gate",
            &["gate", "status", &finished_id],
            Some(5),
        ),
    ];
    for (site, args, code) in sites {
        let (got, stderr) = json_run(&finished, &out, args);
        assert_eq!(Some(got), code, "{site}: {stderr}");
        assert!(
            stderr.contains("cannot write") || stderr.contains(why),
            "{site}: {stderr}"
        );
        assert!(stderr.contains(why), "{site}: {stderr}");
        assert_eq!(fs::read_to_string(&out).unwrap(), "sentinel", "{site}");
    }

    fs::write(&release, "").unwrap();
    assert!(running.wait().unwrap().success());
}

#[test]
fn every_writer_leaves_the_output_of_a_running_gate_alone() {
    writers_leave_a_held_output_alone("held-by-gate", Hold::Gate);
}

#[test]
fn every_writer_leaves_the_output_alone_while_the_transaction_is_held() {
    writers_leave_a_held_output_alone("held-by-transaction", Hold::Transaction);
}

/// The shared git directory of `bench`.
fn common_dir(bench: &Bench) -> PathBuf {
    bench.repo.join(".git")
}

/// A gate of `common_dir` that reserves `output`, admitted but not announced: it holds the
/// admission transaction until it is announced or dropped.
fn reserve(
    home: &Path,
    common_dir: &Path,
    output: &Path,
    work: Option<&Path>,
) -> Result<Box<Admission>, dokimasia::contract::Failure> {
    let claims = Claims {
        work,
        work_root: None,
        output: Some(output),
    };
    admission::admit(
        home,
        common_dir,
        &claims,
        NonZeroU32::new(2).unwrap(),
        None,
        &Cancel::new(),
        &mut || "gate-reserved".to_string(),
    )
}

/// A gate refused while another one has reserved its `--json` and not yet announced it must
/// not write the failure over that file: the transaction the other holds keeps it out.
#[test]
fn a_refused_gate_writes_nothing_where_an_unannounced_gate_reserved_its_output() {
    let bench = Bench::new("unannounced");
    let other = Bench::new("unannounced-other");
    let out = scratch("unannounced-out").join("out.json");
    fs::write(&out, "sentinel").unwrap();
    fs::write(bench.home.join("config.toml"), "[gate]\nmax_parallel = 2\n").unwrap();
    let other = Bench {
        repo: other.repo,
        home: bench.home.clone(),
    };
    let held = reserve(&bench.home, &common_dir(&bench), &out, None).unwrap();

    for (name, gate, why) in [
        ("same repository", &bench, "[repository]"),
        ("another repository", &other, "[admission]"),
    ] {
        let ran = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .args(["--json", out.to_str().unwrap(), "gate", "--no-lot"])
            .current_dir(&gate.repo)
            .env("DOKIMASIA_HOME", &gate.home)
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr),
        );
        assert_eq!(
            ran.status.code(),
            Some(5),
            "{name}: {:?} {stdout} {stderr}",
            ran.status
        );
        assert!(stderr.contains(why), "{name}: {stderr}");
        assert!(stderr.contains("cannot write"), "{name}: {stderr}");
        assert_eq!(fs::read_to_string(&out).unwrap(), "sentinel", "{name}");
    }
    drop(held);
}

/// The writer holds the transaction from the moment it finds the destination free to the
/// moment it has written it; the other gate reserves it before or after, never between.
#[test]
fn a_writer_that_found_the_output_free_keeps_it_until_it_has_written() {
    writer_keeps_the_output("writer-first", true);
}

/// The same in a state directory that never admitted a gate, so has no transaction file yet.
#[test]
fn a_writer_in_a_new_state_directory_keeps_the_output_just_the_same() {
    writer_keeps_the_output("writer-fresh", false);
}

fn writer_keeps_the_output(name: &str, admitted_before: bool) {
    let bench = Bench::new(name);
    let home = scratch(&format!("{name}-home"));
    let out = scratch(&format!("{name}-out")).join("out.json");
    let (arrived, arrived_rx) = mpsc::channel();
    if admitted_before {
        let earlier = scratch(&format!("{name}-earlier")).join("out.json");
        drop(reserve(&home, &common_dir(&bench), &earlier, None).unwrap());
    } else {
        assert!(!home.join("admission").exists());
    }

    thread::scope(|scope| {
        // Dropped with the closure, so a failed assertion frees the writer instead of
        // leaving the scope waiting for it.
        let (release, release_rx) = mpsc::channel::<()>();
        let (home, out) = (&home, &out);
        let writer = scope.spawn(move || {
            admission::publish_in(home, out, Publisher::Other, b"writer", &mut || {
                arrived.send(()).unwrap();
                let _ = release_rx.recv();
            })
        });
        arrived_rx.recv().unwrap();
        let reason = reserve(home, &common_dir(&bench), out, None)
            .err()
            .expect("the transaction is held by the writer")
            .reason;
        assert!(reason.contains("[admission]"), "{reason}");
        assert!(!out.exists(), "nothing is written before the release");
        release.send(()).unwrap();
        writer.join().unwrap().unwrap();
    });

    assert_eq!(fs::read_to_string(&out).unwrap(), "writer");
    let held = reserve(&home, &common_dir(&bench), &out, None);
    assert!(held.is_ok(), "the output is free once written");
}

/// A writer that arrives once another gate reserved the destination writes nothing, and does
/// not even look further.
#[test]
fn a_writer_finds_a_reserved_output_taken_and_writes_nothing() {
    let bench = Bench::new("writer-second");
    let home = scratch("writer-second-home");
    let out = scratch("writer-second-out").join("out.json");
    fs::write(&out, "sentinel").unwrap();
    let mut held = reserve(&home, &common_dir(&bench), &out, None).unwrap();
    held.announce().unwrap();

    let mut went_on = false;
    let refused = admission::publish_in(&home, &out, Publisher::Other, b"writer", &mut || {
        went_on = true;
    })
    .unwrap_err();

    assert!(refused.reason.contains("[output]"), "{}", refused.reason);
    assert!(!went_on, "the writer went on after the refusal");
    assert_eq!(fs::read_to_string(&out).unwrap(), "sentinel");
}

/// Every place a writer other than the gate may not write, and the one it may.
#[test]
fn a_writer_overwrites_nothing_that_belongs_to_another_run_or_to_the_state_directory() {
    let bench = Bench::new("writer-targets");
    let home = scratch("writer-targets-home");
    let out = scratch("writer-targets-out");
    let work = scratch("writer-targets-work");
    fs::create_dir(work.join("sub")).unwrap();
    let reserved = out.join("reserved.json");
    fs::write(&reserved, "reserved").unwrap();
    fs::create_dir_all(home.join("runs")).unwrap();
    let state = home.join("runs").join("run.state.json");
    fs::write(&state, "state").unwrap();
    let in_work = work.join("sub").join("out.json");
    let temporary = out.join(".free.json.1.0.tmp");
    fs::write(&temporary, "another writer's").unwrap();
    let mut held = reserve(&home, &common_dir(&bench), &reserved, None).unwrap();
    held.announce().unwrap();
    held.claim_work(&work, &Cancel::new()).unwrap();

    let alias = PathBuf::from(reserved.to_str().unwrap().to_uppercase());
    for (name, path, why) in [
        ("the output of a gate", &reserved, "[output]"),
        ("the same output in other letters", &alias, "[output]"),
        ("a file in a work directory of a gate", &in_work, "[output]"),
        ("a run record", &state, "inside the state directory"),
        (
            "a temporary file",
            &out.join(".other.json.1.2.tmp"),
            "temporary file's",
        ),
    ] {
        let refused = admission::publish_in(&home, path, Publisher::Other, b"intruder", &mut || {})
            .expect_err(name);
        assert!(refused.reason.contains(why), "{name}: {}", refused.reason);
    }
    assert_eq!(fs::read_to_string(&reserved).unwrap(), "reserved");
    assert!(!in_work.exists());
    assert_eq!(fs::read_to_string(&state).unwrap(), "state");
    assert!(!out.join(".other.json.1.2.tmp").exists());

    let free = out.join("free.json");
    admission::publish_in(&home, &free, Publisher::Other, b"free", &mut || {}).unwrap();
    assert_eq!(fs::read_to_string(&free).unwrap(), "free");
    assert_eq!(
        fs::read_to_string(&temporary).unwrap(),
        "another writer's",
        "the temporary file of another writer is left alone"
    );
}

/// A gate writes the output it reserved under the transaction like any other writer, and
/// nothing else.
#[test]
fn a_gate_writes_its_reserved_output_under_the_transaction_and_nothing_else() {
    let (bench, other) = (Bench::new("gate-writes"), Bench::new("gate-writes-other"));
    let home = scratch("gate-writes-home");
    let out = scratch("gate-writes-out").join("out.json");
    let mut held = reserve(&home, &common_dir(&bench), &out, None).unwrap();
    held.announce().unwrap();

    let elsewhere = scratch("gate-writes-elsewhere").join("out.json");
    let refused =
        admission::publish_in(&home, &elsewhere, Publisher::Gate(&held), b"x", &mut || {})
            .unwrap_err();
    assert!(
        refused.reason.contains("did not reserve"),
        "{}",
        refused.reason
    );
    assert!(!elsewhere.exists());

    let mut meanwhile = None;
    admission::publish_in(&home, &out, Publisher::Gate(&held), b"own", &mut || {
        let probe = scratch("gate-writes-probe").join("out.json");
        meanwhile = reserve(&home, &common_dir(&other), &probe, None)
            .err()
            .map(|failure| failure.reason);
    })
    .unwrap();
    let reason = meanwhile.expect("another gate was admitted while the gate wrote");
    assert!(reason.contains("[admission]"), "{reason}");
    assert_eq!(fs::read_to_string(&out).unwrap(), "own");
}

/// The destination of a gate that another run holds is not written, whoever asks.
#[test]
fn a_gate_does_not_write_where_another_run_holds_the_output() {
    let bench = Bench::new("gate-clash");
    let home = scratch("gate-clash-home");
    let out = scratch("gate-clash-out").join("out.json");
    fs::write(&out, "sentinel").unwrap();
    let mut held = reserve(&home, &common_dir(&bench), &out, None).unwrap();
    held.announce().unwrap();
    let pid = std::process::id();
    let forged = serde_json::json!({
        "protocol_version": 1,
        "run_id": "forged",
        "pid": pid,
        "process_created": dokimasia::state::process_created(pid),
        "repository": "other",
        "common_dir": "other",
        "work": null,
        "output": dokimasia::temp::resolved_write_target(&out),
    });
    let gates = home.join("admission").join("gates");
    fs::write(gates.join("forged.json"), forged.to_string()).unwrap();

    let refused =
        admission::publish_in(&home, &out, Publisher::Gate(&held), b"own", &mut || {}).unwrap_err();

    assert!(refused.reason.contains("[output]"), "{}", refused.reason);
    assert!(refused.reason.contains("forged"), "{}", refused.reason);
    assert_eq!(fs::read_to_string(&out).unwrap(), "sentinel");
}

/// Places that cannot be read are no places to pass over, transaction file or not.
#[test]
fn a_writer_finding_the_places_unreadable_writes_nothing() {
    let home = scratch("unreadable-home");
    let out = scratch("unreadable-out").join("out.json");
    let gates = home.join("admission").join("gates");
    fs::create_dir_all(&gates).unwrap();
    fs::write(
        gates.join("r.json"),
        r#"{"protocol_version":99,"run_id":"r"}"#,
    )
    .unwrap();

    let refused =
        admission::publish_in(&home, &out, Publisher::Other, b"x", &mut || {}).unwrap_err();

    assert!(refused.reason.contains("protocol"), "{}", refused.reason);
    assert!(!out.exists());
}

fn link(link: &Path, target: &Path) {
    let made = Command::new(probe_exe())
        .arg("link")
        .arg(link)
        .arg(target)
        .status()
        .unwrap();
    assert!(made.success(), "{}", link.display());
}

/// What was allowed is what is written: a link on the way that is pointed elsewhere between
/// the check and the write changes nothing.
#[test]
fn the_write_lands_where_it_was_allowed_whatever_a_link_becomes_meanwhile() {
    let home = scratch("retarget-home");
    let top = scratch("retarget");
    let (allowed, elsewhere, alias) = (
        top.join("allowed"),
        top.join("elsewhere"),
        top.join("alias"),
    );
    fs::create_dir(&allowed).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    link(&alias, &allowed);

    admission::publish_in(
        &home,
        &alias.join("out.json"),
        Publisher::Other,
        b"bytes",
        &mut || {
            fs::remove_dir(&alias).unwrap();
            link(&alias, &elsewhere);
        },
    )
    .unwrap();

    assert_eq!(
        fs::read_to_string(allowed.join("out.json")).unwrap(),
        "bytes"
    );
    assert!(!elsewhere.join("out.json").exists());
}

/// The state directory holds dokimasia's own files: nothing is exported into it, whatever the
/// name, the folder or the link on the way.
#[test]
fn nothing_is_exported_into_the_state_directory() {
    let home = scratch("in-home");
    for folder in ["hooks", "work", "runs"] {
        fs::create_dir(home.join(folder)).unwrap();
    }
    let top = scratch("in-home-links");
    let alias = top.join("alias");
    link(&alias, &home.join("runs"));

    for (name, path) in [
        ("the state directory itself", home.clone()),
        ("hooks", home.join("hooks").join("state.json")),
        ("work", home.join("work").join("out.json")),
        ("a folder to come", home.join("fresh").join("out.json")),
        ("a link to runs", alias.join("out.json")),
    ] {
        let refused = admission::publish_in(&home, &path, Publisher::Other, b"x", &mut || {})
            .expect_err(name);
        assert_eq!(refused.code, dokimasia::contract::ExitCode::Usage, "{name}");
        assert!(
            refused.reason.contains("inside the state directory"),
            "{name}: {}",
            refused.reason
        );
    }

    for folder in ["hooks", "work", "runs"] {
        assert!(entries(&home.join(folder)).is_empty(), "{folder}");
    }
    assert!(!home.join("fresh").exists());
}
