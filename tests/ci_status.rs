mod common;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
use serde_json::{Value, json};

const CONFIG: &str = "schema = 1\n\n[ci]\nprovider = \"github\"\nworkflows = [\"build\"]\n";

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
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A repository on branch `main` with one commit, a state home, and a fake `gh` (the
/// `probe_child` example copied as `gh`) answering from `gh/script.json`.
struct Bench {
    repo: PathBuf,
    home: PathBuf,
    gh: PathBuf,
    bin: PathBuf,
}

struct Ran {
    code: i32,
    envelope: Value,
    stdout: String,
}

impl Bench {
    fn new(name: &str, config: &str) -> Bench {
        let top = scratch(name);
        let bench = Bench {
            repo: top.join("repo"),
            home: top.join("home"),
            gh: top.join("gh"),
            bin: top.join("bin"),
        };
        for dir in [&bench.repo, &bench.home, &bench.gh, &bench.bin] {
            fs::create_dir_all(dir).unwrap();
        }
        git(&bench.repo, &["init", "-q", "-b", "main"]);
        fs::write(bench.repo.join("dokimasia.toml"), config).unwrap();
        bench.commit("base");
        fs::copy(
            probe_exe(),
            bench.bin.join(format!("gh{}", env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        bench
    }

    fn commit(&self, message: &str) -> String {
        fs::write(self.repo.join("change.txt"), message).unwrap();
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", message]);
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn script(&self, entries: Vec<Value>) {
        fs::write(
            self.gh.join("script.json"),
            Value::Array(entries).to_string(),
        )
        .unwrap();
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.gh.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The fake gh first; with `with_gh` false, only the directories that hold no `gh` at all.
    fn path(&self, with_gh: bool) -> OsString {
        let inherited: Vec<PathBuf> = env::split_paths(&env::var_os("PATH").unwrap()).collect();
        if with_gh {
            env::join_paths(std::iter::once(self.bin.clone()).chain(inherited)).unwrap()
        } else {
            env::join_paths(inherited.into_iter().filter(|dir| {
                ["gh", "gh.exe", "gh.cmd", "gh.bat"]
                    .iter()
                    .all(|name| !dir.join(name).is_file())
            }))
            .unwrap()
        }
    }

    fn run(&self, args: &[&str], with_gh: bool, extra: &[(&str, &str)]) -> Ran {
        let json = self.home.join("envelope.json");
        fs::write(&json, "{\"stale\": true}").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(&json)
            .args(args)
            .current_dir(&self.repo)
            .env("DOKIMASIA_HOME", &self.home)
            .env("FAKE_GH_DIR", &self.gh)
            .env("PATH", self.path(with_gh))
            .envs(extra.iter().copied())
            .output()
            .unwrap();
        Ran {
            code: output.status.code().unwrap(),
            envelope: serde_json::from_slice(&fs::read(&json).unwrap()).unwrap(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        }
    }
}

impl Ran {
    /// The verdict file named by the `verdict <path>` that ends the output, read back.
    fn verdict(&self) -> Value {
        let last = self.stdout.lines().last().unwrap_or("");
        let (_, path) = last
            .split_once("verdict ")
            .unwrap_or_else(|| panic!("no verdict line: {}", self.stdout));
        serde_json::from_slice(&fs::read(path.trim()).unwrap()).unwrap()
    }
}

fn ok(stdout: impl Into<String>) -> Value {
    json!({ "exit": 0, "stdout": stdout.into(), "stderr": "" })
}

fn entry(args: &[&str], responses: Vec<Value>) -> Value {
    json!({ "args": args, "responses": responses })
}

fn auth_ok() -> Value {
    entry(&["auth", "status"], vec![ok("")])
}

fn head_runs(sha: &str, responses: Vec<Value>) -> Value {
    entry(
        &[
            "run",
            "list",
            "--workflow",
            "build",
            "--commit",
            sha,
            "--limit",
            "*",
            "--json",
            "*",
        ],
        responses,
    )
}

fn branch_runs(runs: Value) -> Value {
    entry(
        &[
            "run",
            "list",
            "--workflow",
            "build",
            "--branch",
            "main",
            "--limit",
            "*",
            "--json",
            "*",
        ],
        vec![ok(runs.to_string())],
    )
}

fn jobs(id: &str, jobs: Value) -> Value {
    entry(
        &["run", "view", id, "--json", "jobs"],
        vec![ok(json!({ "jobs": jobs }).to_string())],
    )
}

fn log(id: &str, text: String) -> Value {
    entry(&["run", "view", id, "--log-failed"], vec![ok(text)])
}

fn run(id: u64, sha: &str, status: &str, conclusion: &str, created: &str) -> Value {
    json!({
        "databaseId": id,
        "url": format!("https://example.com/runs/{id}"),
        "status": status,
        "conclusion": conclusion,
        "headSha": sha,
        "headBranch": "main",
        "createdAt": created,
        "startedAt": created,
        "updatedAt": "2026-12-10T15:10:54Z",
        "workflowName": "build",
    })
}

fn fail_log(job: &str, step: &str, tests: &[&str]) -> String {
    tests
        .iter()
        .map(|t| format!("{job}\t{step}\t2026-12-10T15:05:00.0000000Z (fail) {t} [3.00ms]\n"))
        .collect()
}

fn failing_jobs() -> Value {
    json!([
        { "name": "build (windows-latest)", "conclusion": "failure", "steps": [
            { "name": "Checkout", "conclusion": "success" },
            { "name": "Bun tests", "conclusion": "failure" },
        ]},
        { "name": "build (ubuntu-latest)", "conclusion": "success", "steps": [] },
    ])
}

fn workflow(envelope: &Value) -> &Value {
    &envelope["result"]["workflows"][0]
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {value}"))
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn short_sha_reaches_gh_as_the_full_commit_name() {
    let bench = Bench::new("ci-short-sha", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let green = json!([run(
        7,
        &head,
        "completed",
        "success",
        "2026-12-10T15:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(green.to_string())]),
        branch_runs(green),
    ]);
    let ran = bench.run(&["ci", "status", "--sha", &head[..7]], true, &[]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(ran.envelope["schema"], "dokimasia.ci/1");
    assert_eq!(ran.envelope["verdict"], "green");
    assert_eq!(ran.envelope["result"]["head"], head.as_str());
    let run = &workflow(&ran.envelope)["run"];
    assert_eq!(run["for_head"], true);
    assert_eq!(run["commits_behind"], 0);
    assert_eq!(run["duration_s"], 654);
    assert!(
        bench
            .calls()
            .iter()
            .any(|c| c.contains(&format!("--commit {head} "))),
        "{:?}",
        bench.calls()
    );
}

#[test]
fn invalid_revision_is_refused_before_any_gh_call() {
    let bench = Bench::new("ci-bad-rev", CONFIG);
    bench.script(vec![auth_ok()]);
    let ran = bench.run(&["ci", "status", "--sha", "no-such-rev"], true, &[]);
    assert_eq!(ran.code, 2);
    assert_eq!(ran.envelope["verdict"], "error");
    assert_eq!(ran.envelope["exit_code"], 2);
    assert!(bench.calls().is_empty(), "{:?}", bench.calls());
}

#[test]
fn missing_ci_section_is_a_usage_error() {
    let bench = Bench::new("ci-no-section", "schema = 1\n");
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 2);
    assert!(
        ran.envelope["reason"]
            .as_str()
            .unwrap()
            .contains("no [ci] section"),
        "{}",
        ran.envelope
    );
}

#[test]
fn no_run_for_head_falls_back_to_the_branch_run_with_commits_behind() {
    let bench = Bench::new("ci-behind", CONFIG);
    let base = git(&bench.repo, &["rev-parse", "HEAD"]);
    bench.commit("second");
    let head = bench.commit("third");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([run(
            5,
            &base,
            "completed",
            "success",
            "2026-12-10T14:00:00Z"
        )])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert_eq!(w["note"], "no-run-for-head");
    assert_eq!(w["run"]["for_head"], false);
    assert_eq!(w["run"]["head_sha"], base.as_str());
    assert_eq!(w["run"]["commits_behind"], 2);
    assert!(ran.stdout.contains("2 commits behind"), "{}", ran.stdout);
}

#[test]
fn red_run_lists_failing_steps_and_at_most_twenty_tests() {
    let bench = Bench::new("ci-red", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let red = json!([run(
        9,
        &head,
        "completed",
        "failure",
        "2026-12-10T15:00:00Z"
    )]);
    let names: Vec<String> = (1..=25).map(|i| format!("suite > case {i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut text =
        String::from("build (windows-latest)\tBun tests\t2026-12-10T15:05:00Z (pass) ok\n");
    text.push_str(&fail_log("build (windows-latest)", "Bun tests", &names));
    text.push_str(&fail_log(
        "build (windows-latest)",
        "Bun tests",
        &names[..3],
    ));
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(red.to_string())]),
        branch_runs(red),
        jobs("9", failing_jobs()),
        log("9", text),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "red");
    let failing = workflow(&ran.envelope)["failing"].as_array().unwrap();
    assert_eq!(failing.len(), 1, "{failing:?}");
    assert_eq!(failing[0]["job"], "build (windows-latest)");
    assert_eq!(failing[0]["step"], "Bun tests");
    let tests = strings(&failing[0]["tests"]);
    assert_eq!(tests.len(), 20);
    assert_eq!(tests[0], "suite > case 01");
    let keys: Vec<&String> = failing[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["job", "step", "tests"]);
    assert!(
        strings(&ran.envelope["warnings"])
            .iter()
            .any(|w| w.contains("5 more (fail) lines")),
        "{}",
        ran.envelope
    );
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines.len(), 20, "{}", ran.stdout);
    assert!(lines[18].starts_with("... "), "{}", ran.stdout);
    assert!(lines[19].starts_with("exit 1   verdict "), "{}", ran.stdout);
    assert_eq!(ran.verdict()["result"], ran.envelope["result"]);
}

#[test]
fn delta_against_the_previous_branch_run_splits_new_fixed_and_still() {
    let bench = Bench::new("ci-delta", CONFIG);
    let base = git(&bench.repo, &["rev-parse", "HEAD"]);
    let head = bench.commit("second");
    let current = run(20, &head, "completed", "failure", "2026-12-10T15:00:00Z");
    let earlier = run(10, &base, "completed", "failure", "2026-12-10T14:00:00Z");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(json!([current]).to_string())]),
        branch_runs(json!([current, earlier])),
        jobs("20", failing_jobs()),
        log(
            "20",
            fail_log(
                "build (windows-latest)",
                "Bun tests",
                &["a > one", "b > two"],
            ),
        ),
        log(
            "10",
            fail_log(
                "build (windows-latest)",
                "Bun tests",
                &["b > two", "c > three"],
            ),
        ),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert_eq!(w["previous"]["id"], 10);
    assert_eq!(w["previous"]["head_sha"], base.as_str());
    assert_eq!(strings(&w["delta"]["new"]), ["a > one"]);
    assert_eq!(strings(&w["delta"]["fixed"]), ["c > three"]);
    assert_eq!(strings(&w["delta"]["still"]), ["b > two"]);
    assert!(
        ran.stdout.contains("NEW   (fail) a > one"),
        "{}",
        ran.stdout
    );
    assert!(
        ran.stdout.contains("STILL (fail) b > two"),
        "{}",
        ran.stdout
    );
    assert!(
        ran.stdout.contains("1 still, 1 new, 1 fixed"),
        "{}",
        ran.stdout
    );
    assert!(
        ran.stdout.contains("build (ubuntu-latest) pass"),
        "{}",
        ran.stdout
    );
}

#[test]
fn run_in_progress_without_wait_exits_5() {
    let bench = Bench::new("ci-pending", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let pending = json!([run(3, &head, "in_progress", "", "2026-12-10T15:00:00Z")]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(pending.to_string())]),
        branch_runs(pending),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 5, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "pending");
    let run = &workflow(&ran.envelope)["run"];
    assert_eq!(run["status"], "in_progress");
    assert_eq!(run["conclusion"], Value::Null);
    assert_eq!(run["duration_s"], Value::Null);
}

#[test]
fn no_run_for_head_nor_branch_exits_6() {
    let bench = Bench::new("ci-none", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert_eq!(w["note"], "no-run-for-head");
    assert!(w.get("run").is_none(), "{w}");
}

#[test]
fn missing_gh_exits_3_with_an_error_envelope() {
    let bench = Bench::new("ci-no-gh", CONFIG);
    let ran = bench.run(&["ci", "status"], false, &[]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "error");
    assert_eq!(ran.envelope["exit_code"], 3);
    assert!(
        ran.envelope["reason"]
            .as_str()
            .unwrap()
            .contains("program not found: gh"),
        "{}",
        ran.envelope
    );
}

#[test]
fn unauthenticated_gh_exits_3() {
    let bench = Bench::new("ci-no-auth", CONFIG);
    bench.script(vec![entry(
        &["auth", "status"],
        vec![json!({
            "exit": 1,
            "stdout": "",
            "stderr": "You are not logged into any GitHub hosts.\n",
        })],
    )]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "error");
    assert!(
        ran.envelope["reason"]
            .as_str()
            .unwrap()
            .contains("not logged into"),
        "{}",
        ran.envelope
    );
    let verdict = ran.verdict();
    assert_eq!(verdict["exit_code"], 3, "{verdict}");
    assert_eq!(verdict["reason"], ran.envelope["reason"]);
    assert_eq!(verdict["run_id"], ran.envelope["run_id"]);
}

#[test]
fn verdict_file_under_runs_matches_the_json_envelope() {
    let bench = Bench::new("ci-verdict", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let green = json!([run(
        7,
        &head,
        "completed",
        "success",
        "2026-12-10T15:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(green.to_string())]),
        branch_runs(green),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let run_id = ran.envelope["run_id"].as_str().unwrap();
    let path = bench
        .home
        .join("runs")
        .join(format!("{run_id}.verdict.json"));
    assert_eq!(
        ran.stdout.lines().last().unwrap(),
        format!("exit 0   verdict {}", path.display())
    );
    let verdict: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(verdict["schema"], "dokimasia.ci/1");
    assert_eq!(verdict["run_id"], run_id);
    assert_eq!(verdict["result"], ran.envelope["result"]);
}

#[test]
fn wait_polls_until_the_run_completes() {
    let bench = Bench::new("ci-wait", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let pending = json!([run(4, &head, "in_progress", "", "2026-12-10T15:00:00Z")]);
    let done = json!([run(
        4,
        &head,
        "completed",
        "success",
        "2026-12-10T15:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(
            &head,
            vec![
                ok(pending.to_string()),
                ok(pending.to_string()),
                ok(done.to_string()),
            ],
        ),
        branch_runs(done),
    ]);
    let started = Instant::now();
    let ran = bench.run(
        &["ci", "status", "--wait", "--timeout", "1"],
        true,
        &[("DOKIMASIA_CI_POLL_MS", "50")],
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let polls = bench
        .calls()
        .iter()
        .filter(|c| c.contains("--commit"))
        .count();
    assert_eq!(polls, 3, "{:?}", bench.calls());
}

#[test]
fn wait_past_its_timeout_exits_5_with_a_warning() {
    let bench = Bench::new("ci-wait-timeout", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let pending = json!([run(4, &head, "queued", "", "2026-12-10T15:00:00Z")]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(pending.to_string())]),
        branch_runs(pending),
    ]);
    let ran = bench.run(
        &["ci", "status", "--wait", "--timeout", "0"],
        true,
        &[("DOKIMASIA_CI_POLL_MS", "50")],
    );
    assert_eq!(ran.code, 5, "{}", ran.envelope);
    assert_eq!(workflow(&ran.envelope)["run"]["status"], "queued");
    assert!(
        strings(&ran.envelope["warnings"])
            .iter()
            .any(|w| w.contains("still running after --timeout")),
        "{}",
        ran.envelope
    );
}

#[test]
fn poll_interval_that_is_not_a_positive_number_is_a_usage_error() {
    let bench = Bench::new("ci-bad-poll", CONFIG);
    bench.script(vec![auth_ok()]);
    for value in ["abc", "0", "-5"] {
        let ran = bench.run(
            &["ci", "status", "--wait"],
            true,
            &[("DOKIMASIA_CI_POLL_MS", value)],
        );
        assert_eq!(ran.code, 2, "{value}: {}", ran.envelope);
        assert_eq!(ran.envelope["verdict"], "error");
        assert!(
            ran.envelope["reason"]
                .as_str()
                .unwrap()
                .contains("DOKIMASIA_CI_POLL_MS"),
            "{}",
            ran.envelope
        );
    }
    assert!(bench.calls().is_empty(), "{:?}", bench.calls());
}

/// A reduced capture of real gh output: the log-failed steps of one job carry gh's
/// `UNKNOWN STEP` label, each job log opens with a BOM, a line can hold a fourth tab, bun
/// repeats its failures, and the other job's step timed out with no `(fail)` line.
#[test]
fn real_gh_capture_attributes_fail_lines_to_the_single_failed_step() {
    let bench = Bench::new("ci-real-capture", CONFIG);
    let base = git(&bench.repo, &["rev-parse", "HEAD"]);
    let head = bench.commit("second");
    let runs: Vec<Value> = serde_json::from_str(
        &include_str!("fixtures/gh/runs.json")
            .replace("{HEAD}", &head)
            .replace("{BASE}", &base),
    )
    .unwrap();
    let log_text = include_str!("fixtures/gh/log-failed.txt").to_string();
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(json!([runs[0]]).to_string())]),
        branch_runs(json!(runs)),
        entry(
            &["run", "view", "48630410721", "--json", "jobs"],
            vec![ok(include_str!("fixtures/gh/jobs.json"))],
        ),
        log("48630410721", log_text.clone()),
        log("48604967300", log_text),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert_eq!(w["run"]["id"], 48630410721u64);
    assert_eq!(w["run"]["duration_s"], 2018);
    let failing: Vec<(String, String, Vec<String>)> = w["failing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["job"].as_str().unwrap().to_string(),
                f["step"].as_str().unwrap().to_string(),
                strings(&f["tests"]),
            )
        })
        .collect();
    assert_eq!(
        failing,
        [
            (
                "build (ubuntu-latest)".to_string(),
                "Bun tests (integration)".to_string(),
                vec![
                    "suite beta > (unnamed)".to_string(),
                    "an oversized answer is cut and read as empty".to_string(),
                ],
            ),
            (
                "build (windows-latest)".to_string(),
                "Bun tests (integration)".to_string(),
                vec![],
            ),
        ]
    );
    assert_eq!(w["previous"]["id"], 48604967300u64);
    assert_eq!(strings(&w["delta"]["still"]).len(), 2);
    assert!(
        ran.stdout
            .contains("tile launcher (windows) pass | build (macos-latest) pass"),
        "{}",
        ran.stdout
    );
}

#[cfg(windows)]
#[test]
fn ctrl_c_during_wait_exits_130_with_its_envelope() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let bench = Bench::new("ci-ctrl-c", CONFIG);
    let head = git(&bench.repo, &["rev-parse", "HEAD"]);
    let pending = json!([run(4, &head, "in_progress", "", "2026-12-10T15:00:00Z")]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(pending.to_string())]),
        branch_runs(pending),
    ]);
    let pidfile = bench.gh.join("gh.pids");
    let json = bench.home.join("envelope.json");
    let started = Instant::now();
    // Its own hidden console: the event reaches the helper and dokimasia, not this test. It
    // is sent once gh has answered the three calls of the first poll; the next poll is a
    // minute away, so only the interrupt can end the wait in time.
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&pidfile)
        .args(["3", "c"])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .args(["ci", "status", "--wait"])
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &bench.home)
        .env("FAKE_GH_DIR", &bench.gh)
        .env("FAKE_GH_PIDFILE", &pidfile)
        .env("PATH", bench.path(true))
        .env("DOKIMASIA_CI_POLL_MS", "60000")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        ["130"],
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(envelope["exit_code"], 130, "{envelope}");
    assert_eq!(envelope["verdict"], "error");
}
