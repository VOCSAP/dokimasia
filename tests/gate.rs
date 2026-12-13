mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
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

    /// Replaces the config in the source worktree; the gate reads it from there.
    fn configure(&self, config: &str) {
        fs::write(
            self.repo.join("dokimasia.toml"),
            format!("schema = 1\n{config}"),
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

    /// Exit code and stderr of a run without `--json`.
    fn bare(&self, args: &[&str]) -> (i32, String) {
        let output = self.spawn(args).wait_with_output().unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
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

/// A first gate that holds the lock until `release` exists.
struct Holder {
    child: Child,
    release: PathBuf,
    run_id: String,
    pid: u64,
}

impl Holder {
    /// Rewrites the source config so its only step waits for the release file, starts the
    /// gate and returns once its lock owner file names it.
    fn start(bench: &Bench) -> Holder {
        let release = bench.home.join("release");
        bench.configure(&format!(
            "[gate]\nsteps = [{}]\n",
            step("hold", &["wait-file", release.to_str().unwrap(), "60"])
        ));
        #[allow(
            clippy::zombie_processes,
            reason = "Holder waits for it on release and on drop"
        )]
        let mut child = bench.spawn(&["gate", "--no-lot"]);
        let sidecar = bench.home.join("gate.lock.json");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let owner = fs::read(&sidecar)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            if let Some(owner) = owner {
                let run_id = owner["run_id"].as_str().unwrap();
                assert!(bench.runs(run_id, "state.json").is_file(), "{owner}");
                return Holder {
                    child,
                    release,
                    run_id: owner["run_id"].as_str().unwrap().to_string(),
                    pid: owner["pid"].as_u64().unwrap(),
                };
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the first gate never took the lock");
            }
            sleep(Duration::from_millis(20));
        }
    }

    fn release(mut self) -> i32 {
        fs::write(&self.release, "").unwrap();
        self.child.wait().unwrap().code().unwrap()
    }
}

/// A failed assertion must not leave the gate alive for its 60 s, holding the probe binary.
impl Drop for Holder {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, "");
        let _ = self.child.wait();
    }
}

#[test]
fn second_gate_names_the_holder_waits_and_then_acquires() {
    let bench = Bench::new("busy", "");
    let holder = Holder::start(&bench);
    assert_eq!(holder.pid, u64::from(holder.child.id()));

    let busy = bench.run(&["gate", "--no-lot"]);
    assert_eq!(busy.code, 5, "{}", busy.envelope);
    assert_eq!(busy.envelope["verdict"], "pending");
    let reason = busy.envelope["reason"].as_str().unwrap();
    assert!(
        reason.contains(&holder.run_id) && reason.contains(&format!("pid {}", holder.pid)),
        "{reason}"
    );

    let started = Instant::now();
    let expired = bench.run(&["gate", "--no-lot", "--wait", "1"]);
    assert_eq!(expired.code, 5, "{}", expired.envelope);
    assert!(started.elapsed() >= Duration::from_secs(1));

    let waiter = bench.spawn(&["gate", "--no-lot", "--wait", "60"]);
    sleep(Duration::from_millis(500));
    assert_eq!(holder.release(), 0);
    let waited = waiter.wait_with_output().unwrap();
    assert_eq!(waited.status.code(), Some(0));
}

#[test]
fn wait_beyond_the_clock_range_is_a_usage_error() {
    let bench = Bench::new("wait-range", "");
    let ran = bench.run(&["gate", "--no-lot", "--wait", "18446744073709551615"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
}

#[test]
fn held_lock_file_cannot_be_renamed() {
    let bench = Bench::new("lock-rename", "");
    let trash = scratch("lock-trash");
    let lock = bench.home.join("gate.lock");
    bench.configure(&format!(
        "[gate]\nsteps = [{}]\n",
        step(
            "rename",
            &[
                "scratch-remove",
                trash.to_str().unwrap(),
                lock.to_str().unwrap()
            ]
        )
    ));
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(statuses(&ran)[1].1, "fail", "{}", ran.envelope);
    assert!(lock.is_file());
}

#[test]
fn status_of_a_live_run_is_pending_under_its_own_run_id() {
    let bench = Bench::new("status-live", "");
    let holder = Holder::start(&bench);
    let status = bench.run(&["gate", "status", &holder.run_id]);
    assert_eq!(status.code, 5, "{}", status.envelope);
    assert_eq!(status.envelope["run_id"], holder.run_id.as_str());
    assert_eq!(status.envelope["verdict"], "pending");
    assert_eq!(holder.release(), 0);
}

#[cfg(windows)]
#[test]
fn ctrl_c_interrupts_a_gate_waiting_for_the_lock() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let bench = Bench::new("wait-ctrl-c", "");
    let holder = Holder::start(&bench);
    let signal = bench.home.join("signal.pids");
    let started = Instant::now();
    // Its own hidden console: the Ctrl-C reaches the helper and the waiting gate only.
    let helper = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&signal)
        .args(["1", "c"])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .args(["gate", "--no-lot", "--wait", "60"])
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &bench.home)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    sleep(Duration::from_secs(3));
    fs::write(&signal, "0 0\n").unwrap();
    let output = helper.wait_with_output().unwrap();
    let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(code, "130", "{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(holder.release(), 0);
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
fn status_without_a_summary_prints_a_multi_line_reason_on_one_line() {
    let bench = Bench::new(
        "status-reason",
        &format!("[gate]\nsteps = [{}]\n", step("ok", &["exit", "0"])),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let id = run_id(&ran);
    fs::remove_file(bench.runs(&id, "summary.txt")).unwrap();
    let path = bench.runs(&id, "verdict.json");
    let mut verdict: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    verdict["reason"] = Value::from("boom\nsecond\r\nthird");
    fs::write(&path, verdict.to_string()).unwrap();

    let output = bench
        .spawn(&["gate", "status", &id])
        .wait_with_output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert_eq!(
        lines[0],
        format!("dokimasia gate {id}  ERROR  boom second  third")
    );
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

#[cfg(windows)]
#[test]
fn step_cwd_through_a_junction_out_of_the_clone_is_never_started() {
    let bench = Bench::new("junction", "");
    let target = scratch("junction-target");
    bench.configure(&format!(
        "[workspace]\ninstall = [{{ name = \"link\", argv = ['cmd', '/c', 'mklink', '/J', 'escape', '{}'] }}]\n\
         [gate]\nsteps = [{{ name = \"outside\", argv = [{}, 'write', 'marker', 'x'], cwd = \"escape\" }}, {}]\n",
        target.display(),
        probe(),
        step("after", &["exit", "0"])
    ));
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(
        statuses(&ran)[1..],
        [("link", "pass"), ("outside", "fail"), ("after", "skipped")]
            .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    assert!(!target.join("marker").exists());
    fs::remove_dir(work_dir(&ran).join("repo").join("escape")).unwrap();
    assert!(target.is_dir());
}

#[cfg(windows)]
#[test]
fn work_with_a_linked_entry_is_refused_before_the_lock_and_any_run_file() {
    let junction = |link: &Path, target: &Path| {
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink {}", link.display());
    };
    for (name, dangling) in [("repo", true), ("tmp", false)] {
        let bench = Bench::new(&format!("adopt-link-{name}"), "");
        let work = scratch(&format!("adopt-link-{name}-work"));
        let target = scratch(&format!("adopt-link-{name}-target"));
        let link = work.join(name);
        junction(&link, &target);
        if dangling {
            fs::remove_dir(&target).unwrap();
        }
        let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
        fs::remove_dir(&link).unwrap();
        assert_eq!(ran.code, 2, "{name}: {}", ran.envelope);
        assert!(!bench.home.join("gate.lock").exists(), "{name}");
        let runs: Vec<_> = fs::read_dir(bench.home.join("runs"))
            .map(|entries| entries.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        assert!(runs.is_empty(), "{name}: {runs:?}");
    }
}

#[test]
fn work_path_with_a_shell_metacharacter_is_refused() {
    let bench = Bench::new("metachar", "");
    let work = scratch("amp&work");
    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    assert!(!work.join("repo").exists());
}

#[test]
fn a_truncated_summary_still_ends_with_the_total_and_the_verdict() {
    let steps: Vec<String> = (0..25)
        .map(|i| step(&format!("s{i}"), &["exit", "0"]))
        .collect();
    let bench = Bench::new(
        "truncated",
        &format!("[gate]\nsteps = [{}]\n", steps.join(", ")),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);

    let verdict = bench.runs(&run_id(&ran), "verdict.json");
    let lines = &ran.stdout;
    assert_eq!(lines.len(), 20, "{lines:?}");
    assert!(lines[17].ends_with("more (see --json)"), "{lines:?}");
    assert!(lines[18].starts_with("total "), "{lines:?}");
    assert_eq!(lines[19], format!("verdict  {}", verdict.display()));

    let output = bench
        .spawn(&["gate", "status", &run_id(&ran)])
        .wait_with_output()
        .unwrap();
    let again: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(again, lines[1..]);
}

#[test]
fn json_inside_the_source_is_refused_and_never_written() {
    let bench = Bench::new("json-source", "");
    let target = bench.repo.join("out.json");
    let git_target = bench.repo.join(".git").join("out.json");
    let nested_target = bench.repo.join("new").join("deeper").join("out.json");
    let requests = [
        vec!["gate", "--no-lot"],
        vec!["gate", "--no-lot", "--files", "dokimasia.toml"],
        vec!["gate", "--manifest", "unknown"],
        vec!["gate", "status", "../escape"],
        vec!["gate", "status", "20261210T000000-gate-none"],
    ];
    for json in [&target, &git_target, &nested_target] {
        for args in &requests {
            let mut all = vec!["--json", json.to_str().unwrap()];
            all.extend(args);
            let (code, stderr) = bench.bare(&all);
            assert_eq!(code, 2, "{args:?}: {stderr}");
            assert!(!json.exists(), "{args:?}: {}", json.display());
        }
    }
    fs::write(bench.repo.join("dokimasia.toml"), "not toml [").unwrap();
    let (code, stderr) = bench.bare(&["--json", target.to_str().unwrap(), "gate", "--no-lot"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(!target.exists());
}

#[test]
fn home_inside_the_source_is_refused_before_anything_is_written() {
    let bench = Bench::new("home-source", "");
    let before = bench.snapshot();
    let home = bench.repo.join("h");
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .args(["gate", "--no-lot"])
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &home)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(!home.exists(), "{stderr}");
    assert_eq!(bench.snapshot(), before);
}

#[cfg(windows)]
#[test]
fn project_dir_cased_differently_on_disk_than_in_the_index_runs_its_steps() {
    let bench = Bench::new("case", "");
    let sub = bench.repo.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(
        sub.join("dokimasia.toml"),
        format!(
            "schema = 1\n[gate]\nsteps = [{}]\n",
            step("ok", &["exit", "0"])
        ),
    )
    .unwrap();
    git(&bench.repo, &["add", "-A"]);
    git(&bench.repo, &["commit", "-q", "-m", "sub project"]);
    fs::rename(&sub, bench.repo.join("moving")).unwrap();
    fs::rename(bench.repo.join("moving"), bench.repo.join("Sub")).unwrap();
    let json = bench.home.join("envelope.json");
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .args(["gate", "--no-lot"])
        .current_dir(bench.repo.join("Sub"))
        .env("DOKIMASIA_HOME", &bench.home)
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(output.status.code(), Some(0), "{envelope}");
}

#[test]
fn toolchain_actual_is_one_clean_bounded_line() {
    let bench = Bench::new(
        "probe-line",
        &format!(
            "toolchain = [\
             {{ name = \"lines\", probe = [{p}, 'argv-echo', 'a', 'b'], matches = '^ARG' }}, \
             {{ name = \"long\", probe = [{p}, 'print', '500'], matches = '^x+$' }}]\n",
            p = probe()
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    let tools = &ran.envelope["result"]["toolchain"];
    assert_eq!(tools[0]["actual"], "ARG 61", "{tools}");
    assert_eq!(tools[1]["actual"].as_str().unwrap().len(), 200, "{tools}");
}

#[test]
fn clone_has_no_remote_back_to_the_source() {
    let bench = Bench::new("remote", "");
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(git(&work_dir(&ran).join("repo"), &["remote"]).trim(), "");
    let source = bench
        .repo
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase();
    let mut pending = vec![work_dir(&ran).join("repo").join(".git").join("logs")];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let text = fs::read_to_string(&path).unwrap();
                let text = text.replace('\\', "/").to_lowercase();
                assert!(!text.contains(&source), "{}: {text}", path.display());
            }
        }
    }
}

#[test]
fn failed_work_adoption_reports_the_recorded_cleanup() {
    let bench = Bench::new("adopt-fail", "");
    let given = scratch("tmp-is-a-file");
    fs::write(given.join("tmp"), "not a directory").unwrap();
    let ran = bench.run(&["gate", "--no-lot", "--work", given.to_str().unwrap()]);
    assert_ne!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(
        ran.envelope["cleanup"]["status"], "kept",
        "{}",
        ran.envelope
    );
    assert_eq!(recorded_cleanup(&bench, &ran), ran.envelope["cleanup"]);
}

#[test]
fn red_log_that_cannot_be_kept_keeps_the_work_dir_and_says_where() {
    let bench = Bench::new("lost-log", "");
    let runs = bench.home.join("runs");
    bench.configure(&format!(
        "[gate]\nsteps = [{}]\n",
        step("broken", &["occupy-log", runs.to_str().unwrap(), "broken"])
    ));
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(
        ran.envelope["cleanup"]["status"], "kept",
        "{}",
        ran.envelope
    );
    let warnings = ran.envelope["warnings"].as_array().unwrap();
    let logs = work_dir(&ran).join("logs");
    let named = warnings
        .iter()
        .filter_map(Value::as_str)
        .find(|w| w.contains(logs.to_str().unwrap()))
        .unwrap_or_else(|| panic!("no warning names {}: {warnings:?}", logs.display()));
    let kept = named
        .split_whitespace()
        .find(|w| w.starts_with(logs.to_str().unwrap()))
        .unwrap();
    assert!(Path::new(kept).is_file(), "{named}");
}

fn modified(path: &Path) -> std::time::SystemTime {
    fs::metadata(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .modified()
        .unwrap()
}

#[test]
fn provider_removes_the_work_dir_and_done_comes_after_the_verdict() {
    let bench = Bench::new(
        "provider",
        &format!("[gate]\nsteps = [{}]\n", step("ok", &["exit", "0"])),
    );
    let (root, trash) = (scratch("provider-root"), scratch("provider-trash"));
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\nremove = [{p}, 'scratch-remove', '{}']\n",
            root.display(),
            trash.display(),
            p = probe()
        ),
    )
    .unwrap();
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(
        ran.envelope["cleanup"]["status"], "removed",
        "{}",
        ran.envelope
    );
    assert_eq!(recorded_cleanup(&bench, &ran), ran.envelope["cleanup"]);
    assert!(!work_dir(&ran).exists());

    let id = run_id(&ran);
    let (state, verdict, summary, done) = (
        modified(&bench.runs(&id, "state.json")),
        modified(&bench.runs(&id, "verdict.json")),
        modified(&bench.runs(&id, "summary.txt")),
        modified(&bench.runs(&id, "done")),
    );
    assert!(state <= verdict, "cleanup recorded after the verdict");
    assert!(
        verdict <= summary && summary <= done,
        ".done is not the last file"
    );
    assert!(verdict < done, ".done written with the verdict");
}

/// Moves the bench into a linked worktree and returns the git dir it shares.
fn in_linked_worktree(bench: &mut Bench) -> PathBuf {
    let tree = scratch("linked").join("tree");
    git(
        &bench.repo,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    let common = bench.repo.join(".git");
    bench.repo = tree;
    common
}

#[test]
fn work_inside_the_shared_git_dir_of_a_linked_worktree_is_refused() {
    let mut bench = Bench::new("work-shared-git", "");
    let work = in_linked_worktree(&mut bench).join("work");
    fs::create_dir_all(&work).unwrap();
    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
}

#[test]
fn provider_folder_inside_the_shared_git_dir_is_refused_and_left_empty() {
    let mut bench = Bench::new("provider-shared-git", "");
    let root = in_linked_worktree(&mut bench).join("scratch-root");
    let trash = scratch("shared-trash");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\nremove = [{p}, 'scratch-remove', '{}']\n",
            root.display(),
            trash.display(),
            p = probe()
        ),
    )
    .unwrap();
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    assert_eq!(
        ran.envelope["cleanup"]["reason"],
        "inside the source: refused, not used"
    );
    let created: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(created.len(), 1, "{created:?}");
    assert_eq!(fs::read_dir(&created[0]).unwrap().count(), 0);
}

#[test]
fn provider_folder_inside_the_source_is_refused_before_anything_is_written() {
    let bench = Bench::new("provider-inside", "");
    let (root, trash) = (bench.repo.join("scratch-root"), scratch("inside-trash"));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\nremove = [{p}, 'scratch-remove', '{}']\n",
            root.display(),
            trash.display(),
            p = probe()
        ),
    )
    .unwrap();
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    let created: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(created.len(), 1, "{created:?}");
    let folder = created[0].to_string_lossy().into_owned();
    let cleanup = &ran.envelope["cleanup"];
    assert_eq!(cleanup["status"], "left", "{cleanup}");
    assert_eq!(cleanup["work_dir"], folder.as_str(), "{cleanup}");
    assert_eq!(cleanup["reason"], "inside the source: refused, not used");
    let command = cleanup["operator_command"].as_str().unwrap();
    assert!(command.contains("scratch-remove"), "{command}");
    assert!(command.ends_with(&folder), "{command}");
    assert_eq!(recorded_cleanup(&bench, &ran), *cleanup);
    for parent in [&root, &trash] {
        for dir in fs::read_dir(parent).unwrap().map(|e| e.unwrap().path()) {
            let inside: Vec<_> = fs::read_dir(&dir).unwrap().collect();
            assert!(inside.is_empty(), "{} holds {inside:?}", dir.display());
        }
    }
}

#[test]
fn reserved_keys_in_a_step_env_are_refused() {
    let bench = Bench::new(
        "reserved-env",
        &format!(
            "[gate]\nsteps = [{{ name = \"x\", argv = [{}, 'exit', '0'], env = {{ GIT_DIR = \"elsewhere\" }} }}]\n",
            probe()
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
}

#[test]
fn gate_timeout_is_red_and_still_finishes_its_run_files() {
    let bench = Bench::new(
        "timeout",
        &format!(
            "[gate]\ntimeout_min = 0\nsteps = [{}, {}]\n",
            step("first", &["exit", "0"]),
            step("second", &["exit", "0"])
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(
        statuses(&ran)[1..],
        [("first", "timeout"), ("second", "skipped")].map(|(a, b)| (a.to_string(), b.to_string()))
    );
    assert_eq!(recorded_cleanup(&bench, &ran), ran.envelope["cleanup"]);
    for suffix in ["verdict.json", "summary.txt", "done"] {
        assert!(bench.runs(&run_id(&ran), suffix).is_file(), "{suffix}");
    }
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
