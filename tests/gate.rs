mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
use serde_json::Value;

fn git(repo: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// TOML literal string of the probe child, used as `argv[0]`.
fn probe() -> String {
    format!("'{}'", probe_exe().display())
}

fn step(name: &str, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|a| format!("'{a}'")).collect();
    format!(
        "{{ name = \"{name}\", argv = [{}, {}] }}",
        probe(),
        args.join(", ")
    )
}

struct Bench {
    repo: PathBuf,
    home: PathBuf,
}

struct Ran {
    code: i32,
    envelope: Value,
    stdout: Vec<String>,
}

impl Bench {
    /// A git repository with `dokimasia.toml` (`schema = 1` then `config`), `a.txt` and
    /// `b.txt` committed, and a state home beside it.
    fn new(name: &str, config: &str) -> Bench {
        let top = scratch(name);
        let repo = top.join("repo");
        let home = top.join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("dokimasia.toml"), format!("schema = 1\n{config}")).unwrap();
        fs::write(repo.join("a.txt"), "alpha\n").unwrap();
        fs::write(repo.join("b.txt"), "beta\n").unwrap();
        fs::write(repo.join(".tool-version"), "2.0\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        Bench { repo, home }
    }

    fn run(&self, args: &[&str]) -> Ran {
        let json = self.home.join("envelope.json");
        fs::write(&json, "{\"stale\": true}").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(&json)
            .args(args)
            .current_dir(&self.repo)
            .env("DOKIMASIA_HOME", &self.home)
            .output()
            .unwrap();
        Ran {
            code: output.status.code().unwrap(),
            envelope: serde_json::from_slice(&fs::read(&json).unwrap()).unwrap(),
            stdout: String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect(),
        }
    }

    /// `git status` of the source and the bytes of its index.
    fn snapshot(&self) -> (String, Vec<u8>) {
        let status = git(
            &self.repo,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        );
        (
            status,
            fs::read(self.repo.join(".git").join("index")).unwrap(),
        )
    }

    fn runs(&self, run_id: &str, suffix: &str) -> PathBuf {
        self.home.join("runs").join(format!("{run_id}.{suffix}"))
    }
}

fn run_id(ran: &Ran) -> String {
    ran.envelope["run_id"].as_str().unwrap().to_string()
}

fn work_dir(ran: &Ran) -> PathBuf {
    PathBuf::from(
        ran.envelope["result"]["isolation"]["work_dir"]
            .as_str()
            .unwrap(),
    )
}

fn statuses(ran: &Ran) -> Vec<(String, String)> {
    ran.envelope["result"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_string(),
                s["status"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Content of the work log whose file name starts with the slug of `step`.
fn work_log(ran: &Ran, slug: &str) -> String {
    let logs = work_dir(ran).join("logs");
    let entry = fs::read_dir(&logs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{slug}-"))
        })
        .unwrap_or_else(|| panic!("no log {slug} in {}", logs.display()));
    fs::read_to_string(entry).unwrap()
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap()
}

#[test]
fn green_gate_runs_in_the_clone_and_leaves_the_source_untouched() {
    let bench = Bench::new(
        "green",
        &format!(
            "toolchain = [{{ name = \"tool\", probe = [{}, 'env', 'TOOL_V'], matches = '^1\\.' }}]\n\
             [env]\nset = {{ TOOL_V = \"1.4\" }}\n\
             [gate]\nsteps = [{}, {}]\n",
            probe(),
            step("where", &["cwd"]),
            step("ok", &["exit", "0"])
        ),
    );
    let before = bench.snapshot();
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(before, bench.snapshot(), "the source checkout changed");

    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let e = &ran.envelope;
    assert_eq!(e["schema"], "dokimasia.gate/1");
    assert_eq!(e["verdict"], "green");
    assert_eq!(e["result"]["toolchain"][0]["ok"], true);
    assert_eq!(e["result"]["isolation"]["children_cwd_in_source"], 0);
    assert_eq!(e["result"]["failures"], Value::Array(vec![]));
    assert_eq!(e["cleanup"]["status"], "left");

    let id = run_id(&ran);
    assert!(ran.stdout.len() <= 20, "{:?}", ran.stdout);
    assert!(
        ran.stdout[0].starts_with(&format!("dokimasia gate: run {id} started, verdict ")),
        "{:?}",
        ran.stdout
    );
    for suffix in ["verdict.json", "summary.txt", "done", "state.json"] {
        assert!(bench.runs(&id, suffix).is_file(), "{suffix}");
    }

    let source = canonical(&bench.repo);
    let clone = canonical(&work_dir(&ran).join("repo"));
    let cwd = PathBuf::from(work_log(&ran, "step-where").trim());
    assert!(canonical(&cwd).starts_with(&clone), "{}", cwd.display());
    for s in e["result"]["steps"].as_array().unwrap() {
        let cwd = PathBuf::from(s["cwd"].as_str().unwrap());
        assert!(!canonical(&cwd).starts_with(&source), "{s}");
    }
}

#[test]
fn failing_step_is_red_keeps_its_log_and_the_next_steps_still_run() {
    let bench = Bench::new(
        "red",
        &format!(
            "[gate]\nsteps = [{}, {}, {}]\n",
            step("first", &["exit", "0"]),
            step("broken", &["exit", "3"]),
            step("last", &["exit", "0"])
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "red");
    assert_eq!(
        statuses(&ran),
        [
            ("clone+overlay", "pass"),
            ("first", "pass"),
            ("broken", "fail"),
            ("last", "pass")
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    let logs = ran.envelope["result"]["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 1, "{logs:?}");
    let kept = PathBuf::from(logs[0].as_str().unwrap());
    assert!(kept.starts_with(bench.home.join("runs")) && kept.is_file());
}

#[test]
fn failing_install_stops_the_gate_before_its_steps() {
    let bench = Bench::new(
        "install",
        &format!(
            "[workspace]\ninstall = [{}]\n[gate]\nsteps = [{}]\n",
            step("deps", &["exit", "1"]),
            step("never", &["exit", "0"])
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(
        statuses(&ran)[1..],
        [("deps", "fail"), ("never", "skipped")].map(|(a, b)| (a.to_string(), b.to_string()))
    );
}

#[test]
fn lot_is_overlaid_and_staged_in_the_clone_only() {
    let bench = Bench::new(
        "lot",
        "[gate]\nsteps = [{ name = \"ls files\", argv = [\"git\", \"ls-files\"] }]\n",
    );
    fs::write(bench.repo.join("a.txt"), "alpha changed\r\n").unwrap();
    fs::remove_file(bench.repo.join("b.txt")).unwrap();
    fs::write(bench.repo.join("c.txt"), "gamma\n").unwrap();
    let frozen = bench.run(&["lot", "freeze", "l1", "a.txt", "b.txt", "c.txt"]);
    assert_eq!(frozen.code, 0, "{}", frozen.envelope);

    let before = bench.snapshot();
    let ran = bench.run(&["gate", "--manifest", "l1"]);
    assert_eq!(before, bench.snapshot(), "the source checkout changed");
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let lot = &ran.envelope["result"]["lot"];
    assert_eq!(lot["source"], "manifest");
    assert_eq!(lot["added"], serde_json::json!(["c.txt"]));
    assert_eq!(lot["removed"], serde_json::json!(["b.txt"]));

    let listed = work_log(&ran, "step-ls-files");
    assert!(listed.lines().any(|l| l == "c.txt"), "{listed}");
    assert!(!listed.lines().any(|l| l == "b.txt"), "{listed}");
    let clone = work_dir(&ran).join("repo");
    assert_eq!(fs::read(clone.join("a.txt")).unwrap(), b"alpha changed\r\n");
}

#[test]
fn files_changed_after_the_freeze_are_integrity_and_no_step_runs() {
    let bench = Bench::new(
        "drift",
        &format!(
            "[gate]\nsteps = [{}]\n",
            step("marker", &["write", "{work}/ran", "x"])
        ),
    );
    fs::write(bench.repo.join("a.txt"), "frozen\n").unwrap();
    assert_eq!(bench.run(&["lot", "freeze", "l1", "a.txt"]).code, 0);
    fs::write(bench.repo.join("a.txt"), "edited after the freeze\n").unwrap();

    let ran = bench.run(&["gate", "--manifest", "l1"]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "error");
    assert!(
        ran.envelope["reason"].as_str().unwrap().contains("a.txt"),
        "{}",
        ran.envelope
    );
    assert_eq!(
        statuses(&ran),
        [("clone+overlay".to_string(), "fail".to_string())]
    );
    assert!(!work_dir(&ran).join("ran").exists());
    assert!(bench.runs(&run_id(&ran), "done").is_file());
}

#[test]
fn toolchain_mismatch_is_an_environment_error_before_any_install() {
    let bench = Bench::new(
        "toolchain",
        &format!(
            "toolchain = [{{ name = \"tool\", probe = [{}, 'env', 'TOOL_V'], equals_file = '.tool-version' }}]\n\
             [env]\nset = {{ TOOL_V = \"1.0\" }}\n\
             [workspace]\ninstall = [{}]\n",
            probe(),
            step("deps", &["write", "{work}/installed", "x"])
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    let tool = &ran.envelope["result"]["toolchain"][0];
    assert_eq!(
        (&tool["expected"], &tool["actual"], &tool["ok"]),
        (
            &Value::from("2.0"),
            &Value::from("1.0"),
            &Value::from(false)
        )
    );
    assert!(!work_dir(&ran).join("installed").exists());
}

#[test]
fn missing_program_fails_its_step_as_an_environment_error() {
    let bench = Bench::new(
        "spawn",
        "[gate]\nsteps = [{ name = \"ghost\", argv = [\"dokimasia-no-such-program\"] }]\n",
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    let ghost = &ran.envelope["result"]["steps"][1];
    assert_eq!(ghost["status"], "fail");
    assert!(
        ghost["note"].as_str().unwrap().contains("not found"),
        "{ghost}"
    );
}

#[test]
fn held_lock_is_busy_even_after_waiting() {
    let bench = Bench::new("busy", "");
    let lock = fs::File::create(bench.home.join("gate.lock")).unwrap();
    lock.lock().unwrap();
    let started = Instant::now();
    let ran = bench.run(&["gate", "--no-lot", "--wait", "1"]);
    assert_eq!(ran.code, 5, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "pending");
    assert!(started.elapsed() >= Duration::from_secs(1));
    drop(lock);
    assert_eq!(bench.run(&["gate", "--no-lot"]).code, 0);
}

#[test]
fn carry_is_seeded_from_the_store_first_and_the_source_git_dir_is_never_written() {
    let bench = Bench::new("carry", "[gate]\ncarry_git_paths = [\"weights.json\"]\n");
    let source_weights = bench.repo.join(".git").join("weights.json");
    fs::write(&source_weights, "w1").unwrap();
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let project_id = ran.envelope["project"]["id"].as_str().unwrap().to_string();
    let stored = bench
        .home
        .join("carry")
        .join(format!("{project_id}.weights.json"));
    assert_eq!(fs::read_to_string(&stored).unwrap(), "w1");

    fs::write(&source_weights, "w0").unwrap();
    fs::write(&stored, "w2").unwrap();
    let again = bench.run(&["gate", "--no-lot"]);
    assert_eq!(again.code, 0, "{}", again.envelope);
    assert_eq!(
        fs::read_to_string(work_dir(&again).join("repo/.git/weights.json")).unwrap(),
        "w2"
    );
    assert_eq!(fs::read_to_string(&source_weights).unwrap(), "w0");
}

#[test]
fn status_reads_back_the_summary_and_the_exit_code() {
    let bench = Bench::new(
        "status",
        &format!("[gate]\nsteps = [{}]\n", step("broken", &["exit", "1"])),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1);
    let id = run_id(&ran);
    let status = bench.run(&["gate", "status", &id]);
    assert_eq!(status.code, 1);
    assert_eq!(status.envelope["run_id"], id.as_str());
    assert!(status.stdout[0].contains("RED"), "{:?}", status.stdout);
    assert!(status.stdout.len() <= 20);
}

#[test]
fn status_of_a_vanished_run_is_an_error_never_a_green() {
    let bench = Bench::new("vanished", "");
    let mut child = Command::new(probe_exe())
        .args(["exit", "0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let id = "20261210T000000-gate-dead";
    let state = serde_json::json!({
        "run_id": id, "kind": "gate", "pid": pid, "process_created": 1,
        "started_at": "2026-12-10T00:00:00Z", "started_unix_s": 0,
        "project": { "root": "", "id": "", "config_md5": "" },
        "work_dir": "/path/to/work",
    });
    fs::create_dir_all(bench.home.join("runs")).unwrap();
    fs::write(bench.runs(id, "state.json"), state.to_string()).unwrap();

    let status = bench.run(&["gate", "status", id]);
    assert_eq!(status.code, 130, "{}", status.envelope);
    assert_eq!(status.envelope["verdict"], "error");
    assert_eq!(status.envelope["reason"], "process-disappeared");
    assert_eq!(status.envelope["cleanup"]["status"], "left");
}

fn recorded_cleanup(bench: &Bench, ran: &Ran) -> Value {
    let state: Value =
        serde_json::from_slice(&fs::read(bench.runs(&run_id(ran), "state.json")).unwrap()).unwrap();
    state["cleanup"].clone()
}

#[test]
fn finished_run_keeps_its_cleanup_in_the_run_state() {
    let bench = Bench::new(
        "cleanup",
        &format!("[gate]\nsteps = [{}]\n", step("ok", &["exit", "0"])),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(ran.envelope["cleanup"]["status"], "left");
    assert_eq!(recorded_cleanup(&bench, &ran), ran.envelope["cleanup"]);
}

#[test]
fn work_given_by_the_caller_is_kept_and_recorded() {
    let bench = Bench::new(
        "adopt",
        &format!("[gate]\nsteps = [{}]\n", step("ok", &["exit", "0"])),
    );
    let given = scratch("adopt-work");
    let ran = bench.run(&["gate", "--no-lot", "--work", given.to_str().unwrap()]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(work_dir(&ran), given);
    assert_eq!(ran.envelope["cleanup"]["status"], "kept");
    assert_eq!(recorded_cleanup(&bench, &ran), ran.envelope["cleanup"]);
    assert!(given.join("repo").join("a.txt").is_file());
}

#[cfg(windows)]
#[test]
fn ctrl_c_stops_the_gate_kills_its_step_tree_and_records_the_cleanup() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let bench = Bench::new("ctrl-c", "");
    let pidfile = bench.home.join("tree.pids");
    fs::write(
        bench.repo.join("dokimasia.toml"),
        format!(
            "schema = 1\n[gate]\nsteps = [{}, {}]\n",
            step("slow", &["tree", pidfile.to_str().unwrap(), "stay"]),
            step("after", &["exit", "0"])
        ),
    )
    .unwrap();
    let json = bench.home.join("envelope.json");
    let started = Instant::now();
    // Its own hidden console: the Ctrl-C reaches the helper and dokimasia, not this test.
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&pidfile)
        .args(["2", "c"])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .args(["gate", "--no-lot"])
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &bench.home)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(code, "130", "{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the interrupt did not stop the step: {:?}",
        started.elapsed()
    );
    let pids = common::read_pids(&pidfile);
    assert_eq!(pids.len(), 2, "step root and grandchild recorded");
    assert_eq!(common::survivors(&pids), Vec::<u32>::new());

    let ran = Ran {
        code: 130,
        envelope: serde_json::from_slice(&fs::read(&json).unwrap()).unwrap(),
        stdout: Vec::new(),
    };
    assert_eq!(ran.envelope["exit_code"], 130, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "error");
    assert_eq!(
        statuses(&ran)[1..],
        [("slow", "fail"), ("after", "skipped")].map(|(a, b)| (a.to_string(), b.to_string()))
    );
    let cleanup = recorded_cleanup(&bench, &ran);
    assert_eq!(cleanup["status"], "left");
    assert_eq!(cleanup, ran.envelope["cleanup"]);
    assert!(bench.runs(&run_id(&ran), "done").is_file());
}

#[test]
fn bad_requests_are_usage_errors_with_an_envelope() {
    let bench = Bench::new("usage", "");
    let inside = bench.repo.join("inner");
    fs::create_dir_all(&inside).unwrap();
    let inside = inside.to_string_lossy().into_owned();
    for args in [
        vec!["gate"],
        vec!["gate", "--no-lot", "--manifest", "l1"],
        vec!["gate", "--manifest", "unknown"],
        vec!["gate", "--no-lot", "--work", inside.as_str()],
        vec!["gate", "status", "../escape"],
        vec!["gate", "status", "20261210T000000-gate-none"],
    ] {
        let ran = bench.run(&args);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.envelope);
        assert_eq!(ran.envelope["verdict"], "error", "{args:?}");
    }
}
