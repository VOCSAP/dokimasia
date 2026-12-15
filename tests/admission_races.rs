//! Orders of events between gates that the admission has to survive. Each test forces its
//! order with files the probes wait for, never with a delay.

#![cfg(windows)]

mod common;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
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
        let top = scratch(name);
        let (repo, home) = (top.join("repo"), top.join("home"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(
            repo.join("dokimasia.toml"),
            format!(
                "schema = 1\n[gate]\nsteps = [{{ name = \"ok\", argv = [{}, 'exit', '0'] }}]\n",
                probe()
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
