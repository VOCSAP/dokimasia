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
use dokimasia::temp::WorkDir;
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
    // The checkout creates the file before it writes it.
    let limit = Instant::now() + Duration::from_secs(60);
    let written = loop {
        let bytes = fs::read(&sentinel).unwrap_or_default();
        if !bytes.is_empty() {
            break bytes;
        }
        assert!(
            Instant::now() < limit,
            "{} stayed empty",
            sentinel.display()
        );
        sleep(Duration::from_millis(10));
    };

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

#[derive(Clone, Copy)]
enum Hold {
    Gate,
    Transaction,
}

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
        ..Claims::default()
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

/// A gate of `bench` admitted and announced for the work folder `work`, or for one it will
/// make under `work_root`; `id` is its run id.
fn admit_work(
    home: &Path,
    bench: &Bench,
    id: &str,
    work: Option<&Path>,
    work_root: Option<&Path>,
) -> Result<Box<Admission>, dokimasia::contract::Failure> {
    let claims = Claims {
        work,
        work_root,
        ..Claims::default()
    };
    let mut admitted = admission::admit(
        home,
        &common_dir(bench),
        &claims,
        NonZeroU32::new(4).unwrap(),
        None,
        &Cancel::new(),
        &mut || id.to_string(),
    )?;
    admitted.announce()?;
    Ok(admitted)
}

fn assert_work_busy(refused: Result<Box<Admission>, dokimasia::contract::Failure>, what: &str) {
    let refused = refused.err().unwrap_or_else(|| panic!("{what}: admitted"));
    assert!(
        refused.reason.contains("gate busy [work]"),
        "{what}: {}",
        refused.reason
    );
}

/// A gate that will make its work folder under a root, and has not made it yet, already holds
/// it: another gate cannot adopt the root or that folder in the meantime, and two gates under
/// one root do not meet.
#[test]
fn a_gate_holds_the_work_folder_it_has_not_made_yet() {
    let home = scratch("unmade-home");
    let root = scratch("unmade-root");
    let benches: Vec<Bench> = ["unmade-a", "unmade-b", "unmade-c"]
        .into_iter()
        .map(Bench::new)
        .collect();
    let _first = admit_work(&home, &benches[0], "first", None, Some(&root)).unwrap();

    for (what, adopted) in [
        ("the root", root.clone()),
        ("the folder the gate will make", root.join("work-first")),
    ] {
        assert_work_busy(
            admit_work(&home, &benches[1], "adopter", Some(&adopted), None),
            what,
        );
    }
    let _sibling = admit_work(
        &home,
        &benches[1],
        "sibling",
        Some(&root.join("work-other")),
        None,
    )
    .unwrap();
    let _second = admit_work(&home, &benches[2], "second", None, Some(&root)).unwrap();
    assert!(entries(&root).is_empty());
}

/// The same pair of gates, the adoption first: the root is the other gate's, nothing is made
/// under it.
#[test]
fn a_folder_adopted_first_keeps_another_gate_from_making_its_work_folder_under_it() {
    let home = scratch("adopted-first-home");
    let root = scratch("adopted-first-root");
    let (adopter, maker) = (Bench::new("adopted-first-a"), Bench::new("adopted-first-b"));
    let _adopted = admit_work(&home, &adopter, "adopter", Some(&root), None).unwrap();

    assert_work_busy(
        admit_work(&home, &maker, "maker", None, Some(&root)),
        "a root inside an adopted folder",
    );
    assert!(entries(&root).is_empty());
}

/// The path a provider handed out names another folder by the time the gate claims it: the
/// claim is refused, the folder at the path is left as it is, and no other gate is kept out.
#[test]
fn a_folder_replaced_before_it_is_claimed_is_not_claimed() {
    let home = scratch("replaced-home");
    let root = scratch("replaced-root");
    let (bench, other) = (Bench::new("replaced"), Bench::new("replaced-other"));
    let mut gate = admit_work(&home, &bench, "gate", None, None).unwrap();
    let mut found = WorkDir::obtain_reserved(&root, "handed", None).unwrap();
    let handed = found.path().to_path_buf();
    fs::rename(&handed, root.join("moved")).unwrap();
    fs::create_dir(&handed).unwrap();
    fs::write(handed.join("sentinel"), "another gate's").unwrap();

    let refused = gate.claim_work(&mut found, &Cancel::new()).unwrap_err();

    assert!(
        refused.reason.contains("gate busy [work]"),
        "{}",
        refused.reason
    );
    assert_eq!(entries(&handed), ["sentinel"]);
    assert_eq!(
        fs::read_to_string(handed.join("sentinel")).unwrap(),
        "another gate's"
    );
    admit_work(&home, &other, "other", Some(&handed), None).unwrap();
    assert_folder_not_held(&root.join("moved"));
}

/// Nothing keeps a folder open once the claim answered: it can be removed and made again.
fn assert_folder_not_held(folder: &Path) {
    fs::remove_dir(folder).unwrap();
    fs::create_dir(folder).unwrap();
}

/// The caller keeps the folder it obtained after the claim, which holds no handle on it.
#[test]
fn a_folder_is_open_only_while_it_is_claimed() {
    let home = scratch("closed-home");
    let root = scratch("closed-root");
    let bench = Bench::new("closed");
    let mut gate = admit_work(&home, &bench, "gate", None, None).unwrap();
    let mut found = WorkDir::obtain_reserved(&root, "handed", None).unwrap();

    gate.claim_work(&mut found, &Cancel::new()).unwrap();

    assert_folder_not_held(found.path());
}

/// A claim whose entry cannot be rewritten leaves the gate holding what it held before.
#[test]
fn a_claim_that_cannot_be_written_holds_nothing() {
    let home = scratch("unwritten-home");
    let root = scratch("unwritten-root");
    let (bench, other) = (Bench::new("unwritten"), Bench::new("unwritten-other"));
    let mut gate = admit_work(&home, &bench, "gate", None, None).unwrap();
    let entry = home.join("admission").join("gates").join("gate.json");
    let mut readonly = fs::metadata(&entry).unwrap().permissions();
    readonly.set_readonly(true);
    fs::set_permissions(&entry, readonly).unwrap();
    let mut found = WorkDir::obtain_reserved(&root, "handed", None).unwrap();

    assert!(gate.claim_work(&mut found, &Cancel::new()).is_err());

    admit_work(&home, &other, "other", Some(found.path()), None).unwrap();
    assert_folder_not_held(found.path());
}

/// A candidate that meets an admission in progress gets no place and no run id from it, and
/// finds both once the admission is given up.
#[test]
fn a_candidate_meeting_an_admission_in_progress_gets_neither_its_id_nor_a_place() {
    let home = scratch("in-progress-home");
    let (first, second) = (Bench::new("in-progress-a"), Bench::new("in-progress-b"));
    let admit = |bench: &Bench| {
        admission::admit(
            &home,
            &common_dir(bench),
            &Claims::default(),
            NonZeroU32::new(1).unwrap(),
            None,
            &Cancel::new(),
            &mut || "same".to_string(),
        )
    };
    let in_progress = admit(&first).unwrap();

    let refused = admit(&second).err().expect("admitted during an admission");
    assert!(
        refused.reason.contains("gate busy [admission]"),
        "{}",
        refused.reason
    );

    drop(in_progress);
    assert_eq!(admit(&second).unwrap().run_id(), "same");
}

fn admit_one(
    home: &Path,
    bench: &Bench,
    next_run_id: &mut dyn FnMut() -> String,
) -> Result<Box<Admission>, dokimasia::contract::Failure> {
    admission::admit(
        home,
        &common_dir(bench),
        &Claims::default(),
        NonZeroU32::new(2).unwrap(),
        None,
        &Cancel::new(),
        next_run_id,
    )
}

/// What a gate that failed leaves behind: no place that a later admission would count, and
/// a place that is free for it.
fn assert_place_given_back(bench: &Bench) {
    admit_one(&bench.home, bench, &mut || "next".to_string()).unwrap();
    let gates = bench.home.join("admission").join("gates");
    assert!(entries(&gates).is_empty(), "{:?}", entries(&gates));
}

/// Fault at the reservation of the run id: the state file of an id appears between the
/// listing of the run files and its creation, and the id is not given twice. The file of
/// the other writer is left as it is, while the gate runs and once it gave its place back.
#[test]
fn an_id_reserved_by_another_while_the_generator_runs_is_not_given_twice() {
    let home = scratch("reserve-race-home");
    let bench = Bench::new("reserve-race");
    let taken = home.join("runs").join("taken.state.json");
    let mut offered = ["taken", "free"].into_iter();

    let admitted = admit_one(&home, &bench, &mut || {
        let id = offered.next().unwrap();
        if id == "taken" {
            fs::write(&taken, "reserved by another writer").unwrap();
        }
        id.to_string()
    })
    .unwrap();

    assert_eq!(admitted.run_id(), "free");
    assert_eq!(
        fs::read_to_string(&taken).unwrap(),
        "reserved by another writer"
    );
    drop(admitted);
    assert_eq!(
        fs::read_to_string(&taken).unwrap(),
        "reserved by another writer"
    );
}

/// Fault at the publication of the place, with another candidate meanwhile: the failed gate
/// still holds the transaction, so the other gets no place, and the id is given back.
#[test]
fn a_place_that_cannot_be_published_counts_for_nobody_and_gives_its_id_back() {
    let home = scratch("holder-fault-home");
    let (first, second) = (Bench::new("holder-fault-a"), Bench::new("holder-fault-b"));
    let mut same = || "same".to_string();
    let mut in_progress = admit_one(&home, &first, &mut same).unwrap();
    let entry = home.join("admission").join("gates").join("same.json");
    fs::create_dir(&entry).unwrap();

    assert!(in_progress.announce().is_err());

    let refused = admit_one(&home, &second, &mut same)
        .err()
        .expect("admitted");
    assert!(
        refused.reason.contains("gate busy [admission]"),
        "{}",
        refused.reason
    );
    drop(in_progress);
    fs::remove_dir(&entry).unwrap();
    assert_eq!(
        admit_one(&home, &second, &mut same).unwrap().run_id(),
        "same"
    );
}

/// A gate whose provider has not answered yet, with its run id, the folder the provider
/// gives and the log of its removals.
struct Waiting {
    gate: Child,
    run_id: String,
    release: PathBuf,
    given: PathBuf,
    removed: PathBuf,
}

impl Waiting {
    fn start(bench: &Bench, name: &str) -> Waiting {
        let flags = scratch(name);
        let (given, arrived, release, removed) = (
            flags.join("given"),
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
        let mut gate = bench.spawn(&["gate", "--no-lot"]);
        let run_id = announced(&mut gate);
        wait_for(&arrived);
        Waiting {
            gate,
            run_id,
            release,
            given,
            removed,
        }
    }

    fn file(&self, bench: &Bench, relative: &str) -> PathBuf {
        bench.home.join(relative.replace("<id>", &self.run_id))
    }

    fn finish(self) -> std::process::Output {
        fs::write(&self.release, "").unwrap();
        self.gate.wait_with_output().unwrap()
    }
}

/// Fault at the run state, written once the folder is claimed: the gate starts nothing,
/// removes the folder it holds, once, and gives its place back.
#[test]
fn a_gate_that_cannot_write_its_run_state_starts_nothing() {
    let bench = Bench::new("fault-state");
    let waiting = Waiting::start(&bench, "fault-state-flags");
    let state = waiting.file(&bench, "runs/<id>.state.json");
    fs::remove_file(&state).unwrap();
    fs::create_dir(&state).unwrap();
    let (given, removed) = (waiting.given.clone(), waiting.removed.clone());

    let output = waiting.finish();

    assert_ne!(output.status.code(), Some(0));
    let removals = fs::read_to_string(&removed).unwrap();
    assert_eq!(removals.lines().count(), 1, "{removals}");
    assert!(entries(&given).is_empty());
    assert!(state.is_dir());
    assert_place_given_back(&bench);
}

/// Fault at the claim of the folder: the entry of the place cannot be rewritten, so the
/// gate does not hold the folder, starts nothing and removes nothing.
#[test]
fn a_gate_whose_folder_claim_cannot_be_written_starts_nothing() {
    let bench = Bench::new("fault-claim");
    let waiting = Waiting::start(&bench, "fault-claim-flags");
    let entry = waiting.file(&bench, "admission/gates/<id>.json");
    let mut readonly = fs::metadata(&entry).unwrap().permissions();
    readonly.set_readonly(true);
    fs::set_permissions(&entry, readonly).unwrap();
    let (given, removed, run_id) = (
        waiting.given.clone(),
        waiting.removed.clone(),
        waiting.run_id.clone(),
    );

    let output = waiting.finish();

    assert_ne!(output.status.code(), Some(0));
    assert!(!removed.exists(), "the provider removed the folder");
    assert!(entries(&given).is_empty());
    assert_eq!(bench.state(&run_id)["cleanup"]["status"], "left");
    assert_place_given_back(&bench);
}

/// A gate held in its step while the harness plants a folder where a file of the run goes:
/// the gate fails, gives its place back, and the files of other runs are as they were.
fn a_planted_folder_fails_the_run(
    name: &str,
    planted: &str,
    written: &[&str],
    not_written: &[&str],
) {
    let release = scratch(&format!("{name}-flags")).join("release");
    let bench = Bench::with_step(name, &["wait-file", release.to_str().unwrap(), "60"]);
    let mut gate = bench.spawn(&["gate", "--no-lot"]);
    let run_id = announced(&mut gate);
    let runs = bench.home.join("runs");
    let old = runs.join("old.verdict.json");
    fs::write(&old, "historic").unwrap();
    let target = runs.join(planted.replace("<id>", &run_id));
    fs::create_dir(&target).unwrap();

    fs::write(&release, "").unwrap();
    let output = gate.wait_with_output().unwrap();

    assert_ne!(output.status.code(), Some(0));
    assert!(target.is_dir());
    assert_eq!(fs::read_to_string(&old).unwrap(), "historic");
    for file in written {
        assert!(runs.join(file.replace("<id>", &run_id)).is_file(), "{file}");
    }
    for file in not_written {
        assert!(!runs.join(file.replace("<id>", &run_id)).exists(), "{file}");
    }
    // Learned before the verdict: what was measured stays measured.
    let id = dokimasia::config::project_id(&bench.repo);
    let learned = dokimasia::gate_memory::load(&bench.home, &id, &bench.repo).unwrap();
    assert!(learned.is_some(), "the run was not learned");
    assert_place_given_back(&bench);
}

/// Fault at the verdict: nothing of the run is marked done.
#[test]
fn a_gate_that_cannot_write_its_verdict_fails_and_gives_its_place_back() {
    a_planted_folder_fails_the_run("fault-verdict", "<id>.verdict.json", &[], &["<id>.done"]);
}

/// Fault at the `.done` mark, written last: the verdict stands and the gate fails.
#[test]
fn a_gate_that_cannot_write_its_done_mark_fails_and_gives_its_place_back() {
    a_planted_folder_fails_the_run("fault-done", "<id>.done", &["<id>.verdict.json"], &[]);
}

/// A gate is removing its folder through the provider, which has not answered yet: another
/// gate handed the same folder is refused and removes nothing, and the first removes it once.
#[test]
fn a_folder_being_removed_is_not_claimed_by_another_gate() {
    let bench = Bench::new("closing");
    let flags = scratch("closing-flags");
    let given = flags.join("given");
    let (created, create_release, arrived, release, removed) = (
        flags.join("created"),
        flags.join("create-release"),
        flags.join("arrived"),
        flags.join("release"),
        flags.join("removed.log"),
    );
    let text = |path: &Path| path.to_str().unwrap().to_string();
    fs::write(&create_release, "").unwrap();
    bench.provide(
        &[
            "scratch-create-held",
            &text(&given),
            &text(&created),
            &text(&create_release),
        ],
        &[
            "scratch-remove-held",
            &text(&arrived),
            &text(&release),
            &text(&removed),
        ],
    );
    let other = Bench {
        repo: Bench::new("closing-other").repo,
        home: bench.home.clone(),
    };

    let mut first = bench.spawn(&["gate", "--no-lot"]);
    announced(&mut first);
    wait_for(&arrived);
    let second = other
        .spawn(&["gate", "--no-lot"])
        .wait_with_output()
        .unwrap();

    let report = String::from_utf8_lossy(&second.stdout);
    assert_eq!(second.status.code(), Some(5), "{report}");
    assert!(report.contains("[work]"), "{report}");
    let child = given.join("sub");
    let third = other
        .spawn(&["gate", "--no-lot", "--work", &text(&child)])
        .wait_with_output()
        .unwrap();
    let refusal = String::from_utf8_lossy(&third.stderr);
    assert_eq!(third.status.code(), Some(5), "{refusal}");
    assert!(refusal.contains("[work]"), "{refusal}");
    assert!(!removed.exists(), "the provider removed the folder");
    fs::write(&release, "").unwrap();
    assert_eq!(first.wait().unwrap().code(), Some(0));
    let removals = fs::read_to_string(&removed).unwrap();
    assert_eq!(removals.lines().count(), 1, "{removals}");
}

/// A folder given with `--work` is the caller's: the provider is never asked to remove it.
#[test]
fn a_folder_given_by_the_caller_is_never_removed_through_the_provider() {
    let bench = Bench::new("caller-folder");
    let flags = scratch("caller-folder-flags");
    let work = scratch("caller-folder-work");
    let (created, create_release, removed) = (
        flags.join("created"),
        flags.join("create-release"),
        flags.join("removed.log"),
    );
    let text = |path: &Path| path.to_str().unwrap().to_string();
    fs::write(&create_release, "").unwrap();
    bench.provide(
        &[
            "scratch-create-held",
            &text(&flags.join("given")),
            &text(&created),
            &text(&create_release),
        ],
        &["scratch-remove-count", &text(&removed)],
    );

    let mut gate = bench.spawn(&["gate", "--no-lot", "--work", &text(&work)]);
    let run_id = announced(&mut gate);

    assert_eq!(gate.wait().unwrap().code(), Some(0));
    assert!(
        !removed.exists(),
        "the provider removed the caller's folder"
    );
    assert!(work.join("repo").exists());
    assert_eq!(bench.state(&run_id)["cleanup"]["status"], "kept");
}

/// The `--work` folder is adoptable when the gate first looks at it and is not by the time
/// the gate is admitted: the check that follows the admission refuses it, and nothing is
/// written in it.
#[test]
fn a_work_folder_that_changed_while_the_gate_waited_is_checked_again_once_admitted() {
    let bench = Bench::new("work-changed");
    let work = scratch("work-changed-dir");
    let transaction = TransactionHeld::take(&bench.home);
    let gate = bench.spawn(&[
        "gate",
        "--no-lot",
        "--wait",
        "60",
        "--work",
        work.to_str().unwrap(),
    ]);
    // The shared lock is taken after the folder was looked at and before the transaction.
    wait_for(&bench.home.join("gate.lock"));
    fs::create_dir(work.join("repo")).unwrap();
    transaction.release();

    let output = gate.wait_with_output().unwrap();

    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains("repo already exists"), "{said}");
    assert!(entries(&work.join("repo")).is_empty());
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
    let mut obtained =
        WorkDir::obtain_reserved(&scratch("writer-targets-work"), "claimed", None).unwrap();
    let work = obtained.path().to_path_buf();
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
    held.claim_work(&mut obtained, &Cancel::new()).unwrap();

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
        "protocol_version": 2,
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
