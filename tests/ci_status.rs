mod common;

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
use dokimasia::runner::Cancel;
use serde_json::{Value, json};

const CONFIG: &str = "schema = 1\n\n[ci]\nprovider = \"github\"\nworkflows = [\"build\"]\n";

/// The `--json` field list gh is asked for, written out here so that a field dropped from
/// the command is caught.
const FIELDS: &str = "databaseId,url,status,conclusion,headSha,headBranch,createdAt,startedAt,updatedAt,workflowName";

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

    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn commit(&self, message: &str) -> String {
        fs::write(self.repo.join("change.txt"), message).unwrap();
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", message]);
        self.head()
    }

    fn script(&self, entries: Vec<Value>) {
        fs::write(
            self.gh.join("script.json"),
            Value::Array(entries).to_string(),
        )
        .unwrap();
    }

    fn calls(&self) -> Vec<String> {
        lines_of(&self.gh.join("calls.log"))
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

    fn command(&self, with_gh: bool, extra: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dokimasia"));
        command
            .current_dir(&self.repo)
            .env("DOKIMASIA_HOME", &self.home)
            .env("FAKE_GH_DIR", &self.gh)
            .env("PATH", self.path(with_gh))
            .envs(extra.iter().copied());
        command
    }

    fn run(&self, args: &[&str], with_gh: bool, extra: &[(&str, &str)]) -> Ran {
        let json = self.home.with_file_name("envelope.json");
        fs::write(&json, "{\"stale\": true}").unwrap();
        let output = self
            .command(with_gh, extra)
            .arg("--json")
            .arg(&json)
            .args(args)
            .output()
            .unwrap();
        Ran {
            code: output.status.code().unwrap(),
            envelope: serde_json::from_slice(&fs::read(&json).unwrap()).unwrap(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        }
    }

    /// The only verdict file under `runs/`.
    fn runs_verdict(&self) -> Value {
        let verdicts: Vec<PathBuf> = fs::read_dir(self.home.join("runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().ends_with(".verdict.json"))
            .collect();
        assert_eq!(verdicts.len(), 1, "{verdicts:?}");
        serde_json::from_slice(&fs::read(&verdicts[0]).unwrap()).unwrap()
    }
}

fn lines_of(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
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

    fn warned(&self, text: &str) -> bool {
        strings(&self.envelope["warnings"])
            .iter()
            .any(|w| w.contains(text))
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
            "20",
            "--json",
            FIELDS,
        ],
        responses,
    )
}

fn commit_runs(sha: &str, runs: Value) -> Value {
    entry(
        &[
            "run", "list", "--commit", sha, "--limit", "100", "--json", FIELDS,
        ],
        vec![ok(runs.to_string())],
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
            "20",
            "--json",
            FIELDS,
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
        "updatedAt": "2030-01-01T15:10:54Z",
        "workflowName": "build",
    })
}

fn fail_log(job: &str, step: &str, tests: &[&str]) -> String {
    tests
        .iter()
        .map(|t| format!("{job}\t{step}\t2030-01-01T15:05:00.0000000Z (fail) {t} [3.00ms]\n"))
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

fn failing(w: &Value) -> Vec<(String, String, Vec<String>)> {
    w["failing"]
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
        .collect()
}

fn empty_delta(w: &Value) {
    for side in ["new", "fixed", "still"] {
        assert_eq!(
            strings(&w["delta"][side]),
            Vec::<String>::new(),
            "{side}: {w}"
        );
    }
}

#[test]
fn short_sha_reaches_gh_as_the_full_commit_name() {
    let bench = Bench::new("ci-short-sha", CONFIG);
    let head = bench.head();
    let green = json!([run(
        7,
        &head,
        "completed",
        "success",
        "2030-01-01T15:00:00Z"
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
        bench.calls().contains(&format!(
            "run list --workflow build --commit {head} --limit 20 --json {FIELDS}"
        )),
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
fn a_project_that_cannot_be_opened_still_gets_an_error_verdict() {
    let cases = [
        ("ci-config-broken", Some("not toml ["), 2),
        (
            "ci-config-too-new",
            Some("schema = 1\nrequires = \">=999\"\n"),
            3,
        ),
        ("ci-config-absent", None, 2),
    ];
    for (name, config, code) in cases {
        let bench = Bench::new(name, config.unwrap_or(CONFIG));
        if config.is_none() {
            fs::remove_file(bench.repo.join("dokimasia.toml")).unwrap();
        }
        let ran = bench.run(&["ci", "status"], true, &[]);
        assert_eq!(ran.code, code, "{name}: {}", ran.envelope);
        let verdict = ran.verdict();
        assert_eq!(verdict["verdict"], "error", "{name}: {verdict}");
        assert_eq!(verdict["run_id"], ran.envelope["run_id"], "{name}");
        assert_eq!(verdict["reason"], ran.envelope["reason"], "{name}");
        assert_eq!(verdict["project"], ran.envelope["project"], "{name}");
        assert!(bench.calls().is_empty(), "{name}: {:?}", bench.calls());
    }
}

#[test]
fn green_branch_run_is_context_only_and_exits_6_without_a_run_for_head() {
    let bench = Bench::new("ci-behind", CONFIG);
    let base = bench.head();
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
            "2030-01-01T14:00:00Z"
        )])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    assert_eq!(ran.envelope["reason"], Value::Null);
    let w = workflow(&ran.envelope);
    assert_eq!(w["note"], "no-run-for-head");
    assert_eq!(w["run"]["for_head"], false);
    assert_eq!(w["run"]["head_sha"], base.as_str());
    assert_eq!(w["run"]["commits_behind"], 2);
    assert!(ran.stdout.contains("2 commits behind"), "{}", ran.stdout);
}

#[test]
fn branch_run_on_an_unknown_commit_says_so() {
    let bench = Bench::new("ci-unknown-commit", CONFIG);
    let head = bench.head();
    let stranger = "f".repeat(40);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([run(
            5,
            &stranger,
            "completed",
            "success",
            "2030-01-01T14:00:00Z"
        )])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    assert_eq!(
        workflow(&ran.envelope)["run"]["commits_behind"],
        Value::Null
    );
    assert!(
        ran.warned("run commit fffffff is not in the local history"),
        "{}",
        ran.envelope
    );
}

#[test]
fn commits_behind_keeps_the_git_reason_when_history_is_unreadable() {
    let bench = Bench::new("ci-broken-history", CONFIG);
    let base = bench.head();
    let middle = bench.commit("second");
    let head = bench.commit("third");
    let object = bench
        .repo
        .join(".git/objects")
        .join(&middle[..2])
        .join(&middle[2..]);
    fs::remove_file(object).unwrap();
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([run(
            5,
            &base,
            "completed",
            "success",
            "2030-01-01T14:00:00Z"
        )])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    assert_eq!(
        workflow(&ran.envelope)["run"]["commits_behind"],
        Value::Null
    );
    assert!(
        ran.warned("commits behind unknown: git rev-list --count"),
        "{}",
        ran.envelope
    );
    assert!(!ran.warned("not in the local history"), "{}", ran.envelope);
}

#[test]
fn green_branch_run_still_exits_6_once_the_wait_grace_is_over() {
    let bench = Bench::new("ci-grace-none", CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([run(
            5,
            &base,
            "completed",
            "success",
            "2030-01-01T14:00:00Z"
        )])),
    ]);
    let started = Instant::now();
    let ran = bench.run(
        &["ci", "status", "--wait"],
        true,
        &[
            ("DOKIMASIA_CI_POLL_MS", "50"),
            ("DOKIMASIA_CI_GRACE_MS", "1500"),
        ],
    );
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "the grace was not waited: {:?}",
        started.elapsed()
    );
}

#[test]
fn wait_grace_ends_at_the_timeout() {
    let bench = Bench::new("ci-grace-timeout", CONFIG);
    let head = bench.head();
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([])),
    ]);
    let started = Instant::now();
    let ran = bench.run(
        &["ci", "status", "--wait", "--timeout", "0"],
        true,
        &[
            ("DOKIMASIA_CI_POLL_MS", "50"),
            ("DOKIMASIA_CI_GRACE_MS", "60000"),
        ],
    );
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "waited {:?} past --timeout 0",
        started.elapsed()
    );
}

#[test]
fn run_for_head_appearing_during_the_grace_is_waited_for() {
    let bench = Bench::new("ci-grace-appears", CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    let pending = json!([run(8, &head, "in_progress", "", "2030-01-01T15:00:00Z")]);
    let done = json!([run(
        8,
        &head,
        "completed",
        "success",
        "2030-01-01T15:00:00Z"
    )]);
    let red_before = json!([run(
        5,
        &base,
        "completed",
        "failure",
        "2030-01-01T14:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(
            &head,
            vec![
                ok("[]"),
                ok("[]"),
                ok(pending.to_string()),
                ok(done.to_string()),
            ],
        ),
        branch_runs(red_before),
        jobs("5", json!([])),
        log("5", String::new()),
    ]);
    // The red branch run is not this commit's: it must not end the wait.
    // The long grace avoids scheduler races; --timeout bounds the test.
    let ran = bench.run(
        &["ci", "status", "--wait", "--timeout", "1"],
        true,
        &[
            ("DOKIMASIA_CI_POLL_MS", "50"),
            ("DOKIMASIA_CI_GRACE_MS", "600000"),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(workflow(&ran.envelope)["run"]["for_head"], true);
}

#[test]
fn a_commit_whose_only_run_executed_nothing_reads_as_without_a_run() {
    for conclusion in ["skipped", "neutral"] {
        let bench = Bench::new(&format!("ci-only-{conclusion}"), CONFIG);
        let head = bench.head();
        let only = json!([run(
            7,
            &head,
            "completed",
            conclusion,
            "2030-01-01T15:00:00Z"
        )]);
        bench.script(vec![
            auth_ok(),
            head_runs(&head, vec![ok(only.to_string())]),
            branch_runs(only),
        ]);
        let ran = bench.run(&["ci", "status"], true, &[]);
        assert_eq!(ran.code, 6, "{conclusion}: {}", ran.envelope);
        assert_eq!(ran.envelope["reason"], "only skipped runs", "{conclusion}");
        assert_eq!(ran.verdict()["reason"], "only skipped runs", "{conclusion}");
        assert_eq!(workflow(&ran.envelope)["run"]["conclusion"], conclusion);
        assert_eq!(workflow(&ran.envelope)["note"], "no-run-for-head");
        assert!(
            ran.stdout
                .lines()
                .any(|l| l.starts_with(" build  run 7  ")
                    && l.ends_with("  for HEAD, no-run-for-head")),
            "{conclusion}: {}",
            ran.stdout
        );
        assert!(
            ran.stdout
                .lines()
                .next()
                .unwrap()
                .ends_with("NO RUN  only skipped runs"),
            "{conclusion}: {}",
            ran.stdout
        );
    }
}

#[test]
fn a_skipped_run_beside_a_successful_one_of_the_commit_stays_green() {
    let cases = [
        (
            "ci-skipped-beside-workflow",
            "docs",
            "[\"build\", \"docs\"]",
        ),
        ("ci-skipped-beside-run", "build", "[\"build\"]"),
    ];
    for (name, skipped_in, listed) in cases {
        let config = CONFIG.replace("[\"build\"]", listed);
        let bench = Bench::new(name, &config);
        let head = bench.head();
        let skipped = run(8, &head, "completed", "skipped", "2030-01-01T15:00:00Z");
        let success = run(7, &head, "completed", "success", "2030-01-01T14:00:00Z");
        let runs = if skipped_in == "build" {
            vec![("build", json!([skipped, success]))]
        } else {
            vec![("build", json!([success])), ("docs", json!([skipped]))]
        };
        let mut script = vec![auth_ok()];
        for (workflow, runs) in runs {
            for (filter, value) in [("--commit", head.as_str()), ("--branch", "main")] {
                script.push(entry(
                    &[
                        "run",
                        "list",
                        "--workflow",
                        workflow,
                        filter,
                        value,
                        "--limit",
                        "20",
                        "--json",
                        FIELDS,
                    ],
                    vec![ok(runs.to_string())],
                ));
            }
        }
        bench.script(script);
        let ran = bench.run(&["ci", "status"], true, &[]);
        assert_eq!(ran.code, 0, "{name}: {}", ran.envelope);
        assert_eq!(ran.envelope["reason"], Value::Null, "{name}");
        assert_eq!(workflow(&ran.envelope)["run"]["id"], 7, "{name}");
        assert_eq!(workflow(&ran.envelope)["note"], Value::Null, "{name}");
        assert!(
            ran.stdout
                .lines()
                .any(|l| l.starts_with(" build  run 7  ") && l.ends_with("  for HEAD")),
            "{name}: {}",
            ran.stdout
        );
        if skipped_in == "docs" {
            assert_eq!(
                ran.envelope["result"]["workflows"][1]["note"], "no-run-for-head",
                "{name}"
            );
        }
    }
}

#[test]
fn a_skipped_run_does_not_hide_a_failed_run_of_the_same_commit() {
    for conclusion in ["skipped", "neutral"] {
        let bench = Bench::new(&format!("ci-hidden-failure-{conclusion}"), CONFIG);
        let head = bench.head();
        let runs = json!([
            run(8, &head, "completed", conclusion, "2030-01-01T15:00:00Z"),
            run(7, &head, "completed", "failure", "2030-01-01T14:00:00Z"),
        ]);
        bench.script(vec![
            auth_ok(),
            head_runs(&head, vec![ok(runs.to_string())]),
            branch_runs(runs),
            jobs("7", failing_jobs()),
            log(
                "7",
                fail_log("build (windows-latest)", "Bun tests", &["b > two"]),
            ),
        ]);
        let ran = bench.run(&["ci", "status"], true, &[]);
        assert_eq!(ran.code, 1, "{conclusion}: {}", ran.envelope);
        assert_eq!(ran.envelope["reason"], Value::Null, "{conclusion}");
        assert_eq!(workflow(&ran.envelope)["run"]["id"], 7, "{conclusion}");
    }
}

#[test]
fn wait_polls_past_skipped_runs_for_one_that_executes() {
    let bench = Bench::new("ci-wait-skipped", CONFIG);
    let head = bench.head();
    let skipped = json!([run(
        7,
        &head,
        "completed",
        "skipped",
        "2030-01-01T15:00:00Z"
    )]);
    let success = json!([run(
        8,
        &head,
        "completed",
        "success",
        "2030-01-01T15:01:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(
            &head,
            vec![ok(skipped.to_string()), ok(success.to_string())],
        ),
        branch_runs(skipped),
    ]);
    let ran = bench.run(
        &["ci", "status", "--wait", "--timeout", "1"],
        true,
        &[
            ("DOKIMASIA_CI_POLL_MS", "50"),
            ("DOKIMASIA_CI_GRACE_MS", "600000"),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(workflow(&ran.envelope)["run"]["id"], 8);
}

#[test]
fn sha_other_than_head_gets_no_branch_fallback() {
    let bench = Bench::new("ci-sha-not-head", CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    bench.script(vec![
        auth_ok(),
        head_runs(&base, vec![ok("[]")]),
        branch_runs(json!([run(
            5,
            &head,
            "completed",
            "success",
            "2030-01-01T14:00:00Z"
        )])),
    ]);
    let ran = bench.run(&["ci", "status", "--sha", &base], true, &[]);
    assert_eq!(ran.code, 6, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert!(w.get("run").is_none(), "{w}");
    assert!(ran.warned("--sha"), "{}", ran.envelope);
}

#[test]
fn red_run_lists_failing_steps_and_at_most_twenty_tests() {
    let bench = Bench::new("ci-red", CONFIG);
    let head = bench.head();
    let red = json!([run(
        9,
        &head,
        "completed",
        "failure",
        "2030-01-01T15:00:00Z"
    )]);
    let names: Vec<String> = (1..=25).map(|i| format!("suite > case {i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut text =
        String::from("build (windows-latest)\tBun tests\t2030-01-01T15:05:00Z (pass) ok\n");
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
    assert!(ran.warned("5 more (fail) lines"), "{}", ran.envelope);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines.len(), 20, "{}", ran.stdout);
    assert!(lines[18].starts_with("... "), "{}", ran.stdout);
    assert!(lines[19].starts_with("exit 1   verdict "), "{}", ran.stdout);
    assert_eq!(ran.verdict()["result"], ran.envelope["result"]);
}

#[test]
fn delta_against_the_previous_branch_run_splits_new_fixed_and_still() {
    let bench = Bench::new("ci-delta", CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    let current = run(20, &head, "completed", "failure", "2030-01-01T15:00:00Z");
    let earlier = run(10, &base, "completed", "failure", "2030-01-01T14:00:00Z");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(json!([current]).to_string())]),
        branch_runs(json!([current, earlier])),
        jobs("20", failing_jobs()),
        jobs("10", failing_jobs()),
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

/// A red current run against a red previous run with tests; `current_log` is the gh answer
/// for the current run's failed-step log.
fn delta_with_current_log(name: &str, current_log: Value) -> Ran {
    let bench = Bench::new(name, CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    let current = run(20, &head, "completed", "failure", "2030-01-01T15:00:00Z");
    let earlier = run(10, &base, "completed", "failure", "2030-01-01T14:00:00Z");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(json!([current]).to_string())]),
        branch_runs(json!([current, earlier])),
        jobs("20", failing_jobs()),
        jobs("10", failing_jobs()),
        entry(&["run", "view", "20", "--log-failed"], vec![current_log]),
        log(
            "10",
            fail_log(
                "build (windows-latest)",
                "Bun tests",
                &["b > two", "c > three"],
            ),
        ),
    ]);
    bench.run(&["ci", "status"], true, &[])
}

#[test]
fn unreadable_current_log_invents_no_fixed_test() {
    let ran = delta_with_current_log(
        "ci-delta-unreadable",
        json!({ "exit": 1, "stdout": "", "stderr": "log not found\n" }),
    );
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert_eq!(w["previous"]["id"], 10);
    empty_delta(w);
    assert!(
        ran.warned("failed-step log of run 20 unavailable"),
        "{}",
        ran.envelope
    );
    assert!(ran.warned("delta"), "{}", ran.envelope);
}

#[test]
fn only_a_successful_current_run_fixes_the_previous_failures() {
    for conclusion in ["success", "skipped", "neutral"] {
        let bench = Bench::new(&format!("ci-delta-{conclusion}"), CONFIG);
        let base = bench.head();
        let head = bench.commit("second");
        let current = run(20, &head, "completed", conclusion, "2030-01-01T15:00:00Z");
        let earlier = run(10, &base, "completed", "failure", "2030-01-01T14:00:00Z");
        bench.script(vec![
            auth_ok(),
            head_runs(&head, vec![ok(json!([current]).to_string())]),
            branch_runs(json!([current, earlier])),
            jobs("10", failing_jobs()),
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
        let code = if conclusion == "success" { 0 } else { 6 };
        assert_eq!(ran.code, code, "{conclusion}: {}", ran.envelope);
        let w = workflow(&ran.envelope);
        assert_eq!(w["previous"]["id"], 10, "{conclusion}: {w}");
        if conclusion == "success" {
            assert_eq!(
                strings(&w["delta"]["fixed"]),
                ["b > two", "c > three"],
                "{w}"
            );
            assert!(!ran.warned("no delta"), "{}", ran.envelope);
        } else {
            empty_delta(w);
            assert!(
                ran.warned("no delta against run 10"),
                "{conclusion}: {}",
                ran.envelope
            );
        }
    }
}

#[test]
fn red_run_without_a_listed_red_step_invents_no_fixed_test() {
    let cases = [
        ("ci-delta-startup", "startup_failure", json!([])),
        (
            "ci-delta-skipped",
            "cancelled",
            json!([{ "name": "build (windows-latest)", "conclusion": "skipped", "steps": [] }]),
        ),
    ];
    for (name, conclusion, current_jobs) in cases {
        let bench = Bench::new(name, CONFIG);
        let base = bench.head();
        let head = bench.commit("second");
        let current = run(20, &head, "completed", conclusion, "2030-01-01T15:00:00Z");
        let earlier = run(10, &base, "completed", "failure", "2030-01-01T14:00:00Z");
        bench.script(vec![
            auth_ok(),
            head_runs(&head, vec![ok(json!([current]).to_string())]),
            branch_runs(json!([current, earlier])),
            jobs("20", current_jobs),
            jobs("10", failing_jobs()),
            log("20", String::new()),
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
        assert_eq!(ran.code, 1, "{conclusion}: {}", ran.envelope);
        let w = workflow(&ran.envelope);
        assert_eq!(w["previous"]["id"], 10, "{conclusion}: {w}");
        empty_delta(w);
        assert!(
            ran.warned("no delta against run 10"),
            "{conclusion}: {}",
            ran.envelope
        );
    }
}

#[test]
fn red_step_without_fail_lines_invents_no_fixed_test() {
    let text = "build (windows-latest)\tBun tests\t2030-01-01T15:05:00.0000000Z ##[error]The action 'Bun tests' has timed out after 5 minutes.\n";
    let ran = delta_with_current_log("ci-delta-timeout", ok(text));
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    empty_delta(w);
    assert!(ran.warned("delta"), "{}", ran.envelope);
}

#[test]
fn cancelled_previous_run_is_skipped_and_invents_no_new_test() {
    let bench = Bench::new("ci-delta-cancelled", CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    let current = run(20, &head, "completed", "failure", "2030-01-01T15:00:00Z");
    let cancelled = run(15, &base, "completed", "cancelled", "2030-01-01T14:00:00Z");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(json!([current]).to_string())]),
        branch_runs(json!([current, cancelled])),
        jobs("20", failing_jobs()),
        jobs("15", json!([])),
        log(
            "20",
            fail_log("build (windows-latest)", "Bun tests", &["a > one"]),
        ),
        log("15", String::new()),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert!(w.get("previous").is_none(), "{w}");
    empty_delta(w);
}

#[test]
fn run_in_progress_without_wait_exits_5() {
    let bench = Bench::new("ci-pending", CONFIG);
    let head = bench.head();
    let pending = json!([run(3, &head, "in_progress", "", "2030-01-01T15:00:00Z")]);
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
    let head = bench.head();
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
    assert!(
        ran.stdout
            .lines()
            .last()
            .unwrap_or("")
            .starts_with("exit 3   verdict "),
        "{}",
        ran.stdout
    );
    let verdict = ran.verdict();
    assert_eq!(verdict["exit_code"], 3, "{verdict}");
    assert_eq!(verdict["reason"], ran.envelope["reason"]);
    assert_eq!(verdict["run_id"], ran.envelope["run_id"]);
}

#[test]
fn verdict_file_under_runs_matches_the_json_envelope() {
    let bench = Bench::new("ci-verdict", CONFIG);
    let head = bench.head();
    let green = json!([run(
        7,
        &head,
        "completed",
        "success",
        "2030-01-01T15:00:00Z"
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
fn unwritable_json_destination_leaves_an_error_verdict() {
    let bench = Bench::new("ci-json-unwritable", CONFIG);
    let head = bench.head();
    let green = json!([run(
        7,
        &head,
        "completed",
        "success",
        "2030-01-01T15:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(green.to_string())]),
        branch_runs(green),
    ]);
    let output = bench
        .command(true, &[])
        .arg("--json")
        .arg(bench.home.with_file_name("no-such-dir").join("out.json"))
        .args(["ci", "status"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let verdict = bench.runs_verdict();
    assert_eq!(verdict["exit_code"], 3, "{verdict}");
    assert_eq!(verdict["verdict"], "error");
    assert!(
        verdict["reason"].as_str().unwrap().contains("no-such-dir"),
        "{verdict}"
    );
}

#[test]
fn wait_polls_until_the_run_completes() {
    let bench = Bench::new("ci-wait", CONFIG);
    let head = bench.head();
    let pending = json!([run(4, &head, "in_progress", "", "2030-01-01T15:00:00Z")]);
    let done = json!([run(
        4,
        &head,
        "completed",
        "success",
        "2030-01-01T15:00:00Z"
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
    let head = bench.head();
    let pending = json!([run(4, &head, "queued", "", "2030-01-01T15:00:00Z")]);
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
        ran.warned("still running after --timeout"),
        "{}",
        ran.envelope
    );
}

#[test]
fn wait_intervals_that_are_not_a_positive_number_are_usage_errors() {
    let bench = Bench::new("ci-bad-poll", CONFIG);
    bench.script(vec![auth_ok()]);
    for key in ["DOKIMASIA_CI_POLL_MS", "DOKIMASIA_CI_GRACE_MS"] {
        for value in ["abc", "0", "-5"] {
            let ran = bench.run(&["ci", "status", "--wait"], true, &[(key, value)]);
            assert_eq!(ran.code, 2, "{key}={value}: {}", ran.envelope);
            assert_eq!(ran.envelope["verdict"], "error");
            assert!(
                ran.envelope["reason"].as_str().unwrap().contains(key),
                "{}",
                ran.envelope
            );
        }
    }
    assert!(bench.calls().is_empty(), "{:?}", bench.calls());
}

#[test]
fn gh_gets_neither_gh_repo_nor_the_project_env() {
    let config = "schema = 1\n\n[env]\nset = { FOO = \"1\" }\n\n[ci]\nprovider = \"github\"\nworkflows = [\"build\"]\n";
    let bench = Bench::new("ci-gh-env", config);
    let head = bench.head();
    let green = json!([run(
        7,
        &head,
        "completed",
        "success",
        "2030-01-01T15:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(green.to_string())]),
        branch_runs(green),
    ]);
    let ran = bench.run(
        &["ci", "status"],
        true,
        &[
            ("GH_REPO", "someone/elsewhere"),
            (
                "FAKE_GH_ENV_KEYS",
                "GH_REPO,FOO,GH_PROMPT_DISABLED,NO_COLOR",
            ),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let seen: BTreeSet<String> = lines_of(&bench.gh.join("env.log")).into_iter().collect();
    let expected: BTreeSet<String> = [
        "GH_REPO=<unset>",
        "FOO=<unset>",
        "GH_PROMPT_DISABLED=1",
        "NO_COLOR=1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(seen, expected);
}

#[test]
fn discovered_workflows_skip_ignored_ones_and_say_how_they_were_found() {
    let config = "schema = 1\n\n[ci]\nprovider = \"github\"\nignore = [\"release\"]\n";
    let bench = Bench::new("ci-discovered", config);
    let head = bench.head();
    let build = run(7, &head, "completed", "success", "2030-01-01T15:00:00Z");
    let mut release = run(8, &head, "completed", "failure", "2030-01-01T15:00:00Z");
    release["workflowName"] = json!("release");
    bench.script(vec![
        auth_ok(),
        commit_runs(&head, json!([build, release])),
        branch_runs(json!([build])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let names: Vec<&str> = ran.envelope["result"]["workflows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["build"]);
    assert!(ran.warned("only workflows with a run"), "{}", ran.envelope);
}

#[test]
fn truncated_gh_json_exits_3() {
    let bench = Bench::new("ci-truncated", CONFIG);
    let head = bench.head();
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[{\"databaseId\": 1,")]),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert!(
        ran.envelope["reason"]
            .as_str()
            .unwrap()
            .contains("unexpected JSON"),
        "{}",
        ran.envelope
    );
}

#[test]
fn completed_run_without_a_conclusion_is_red() {
    for (name, conclusion) in [
        ("ci-null-conclusion", Value::Null),
        ("ci-empty-conclusion", json!("")),
    ] {
        let bench = Bench::new(name, CONFIG);
        let head = bench.head();
        let mut done = run(6, &head, "completed", "", "2030-01-01T15:00:00Z");
        done["conclusion"] = conclusion;
        bench.script(vec![
            auth_ok(),
            head_runs(&head, vec![ok(json!([done]).to_string())]),
            branch_runs(json!([done])),
            jobs("6", json!([])),
            log("6", String::new()),
        ]);
        let ran = bench.run(&["ci", "status"], true, &[]);
        assert_eq!(ran.code, 1, "{name}: {}", ran.envelope);
    }
}

#[test]
fn unknown_step_lines_of_a_job_with_two_red_steps_stay_apart() {
    let bench = Bench::new("ci-two-red-steps", CONFIG);
    let head = bench.head();
    let red = json!([run(
        9,
        &head,
        "completed",
        "failure",
        "2030-01-01T15:00:00Z"
    )]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(red.to_string())]),
        branch_runs(red),
        jobs(
            "9",
            json!([{ "name": "build", "conclusion": "failure", "steps": [
                { "name": "unit", "conclusion": "failure" },
                { "name": "e2e", "conclusion": "failure" },
            ]}]),
        ),
        log("9", fail_log("build", "UNKNOWN STEP", &["x > breaks"])),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(
        failing(workflow(&ran.envelope)),
        [
            ("build".to_string(), "unit".to_string(), vec![]),
            ("build".to_string(), "e2e".to_string(), vec![]),
            (
                "build".to_string(),
                "UNKNOWN STEP".to_string(),
                vec!["x > breaks".to_string()]
            ),
        ]
    );
}

/// A synthetic capture shaped like real gh output: the log-failed steps of one job carry
/// gh's `UNKNOWN STEP` label, each job log opens with a BOM, a line can hold a fourth tab,
/// bun repeats its failures, and the other job's step timed out with no `(fail)` line.
#[test]
fn gh_capture_attributes_fail_lines_to_the_single_failed_step() {
    let bench = Bench::new("ci-capture", CONFIG);
    let base = bench.head();
    let head = bench.commit("second");
    let runs: Vec<Value> = serde_json::from_str(
        &include_str!("fixtures/gh/runs.json")
            .replace("{HEAD}", &head)
            .replace("{BASE}", &base),
    )
    .unwrap();
    let log_text = include_str!("fixtures/gh/log-failed.txt").to_string();
    let jobs_text = include_str!("fixtures/gh/jobs.json");
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(json!([runs[0]]).to_string())]),
        branch_runs(json!(runs)),
        entry(
            &["run", "view", "9000000002", "--json", "jobs"],
            vec![ok(jobs_text)],
        ),
        entry(
            &["run", "view", "9000000001", "--json", "jobs"],
            vec![ok(jobs_text)],
        ),
        log("9000000002", log_text.clone()),
        log("9000000001", log_text),
    ]);
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let w = workflow(&ran.envelope);
    assert_eq!(w["run"]["id"], 9000000002u64);
    assert_eq!(w["run"]["duration_s"], 1200);
    assert_eq!(
        failing(w),
        [
            (
                "build (ubuntu-latest)".to_string(),
                "Bun tests (integration)".to_string(),
                vec![
                    "suite beta > (unnamed)".to_string(),
                    "suite beta > cuts an oversized answer".to_string(),
                ],
            ),
            (
                "build (windows-latest)".to_string(),
                "Bun tests (integration)".to_string(),
                vec![],
            ),
        ]
    );
    assert_eq!(w["previous"]["id"], 9000000001u64);
    empty_delta(w);
    assert!(ran.warned("delta"), "{}", ran.envelope);
    assert!(
        ran.stdout.contains("lint pass | build (macos-latest) pass"),
        "{}",
        ran.stdout
    );
}

/// Runs `ci status --wait` under the `console-events` helper on its own hidden console: a
/// Ctrl-C is sent once the fake gh has been started `count` times. Returns the helper's
/// report lines and the `--json` envelope.
#[cfg(windows)]
fn interrupt(bench: &Bench, count: &str) -> (Vec<String>, Value) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let pidfile = bench.gh.join("gh.pids");
    let json = bench.home.with_file_name("envelope.json");
    let started = Instant::now();
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&pidfile)
        .args([count, "c"])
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
    assert!(started.elapsed() < Duration::from_secs(25));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout.lines().map(|l| l.trim().to_string()).collect();
    let envelope = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    (lines, envelope)
}

#[cfg(windows)]
#[test]
fn ctrl_c_during_wait_exits_130_with_its_envelope() {
    let bench = Bench::new("ci-ctrl-c", CONFIG);
    let head = bench.head();
    let pending = json!([run(4, &head, "in_progress", "", "2030-01-01T15:00:00Z")]);
    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok(pending.to_string())]),
        branch_runs(pending),
    ]);
    // Sent once gh has answered the three calls of the first poll; the next poll is a
    // minute away, so only the interrupt can end the wait in time.
    let (lines, envelope) = interrupt(&bench, "3");
    assert_eq!(lines, ["130"]);
    assert_eq!(envelope["exit_code"], 130, "{envelope}");
    assert_eq!(envelope["verdict"], "error");
}

#[cfg(windows)]
#[test]
fn ctrl_c_during_a_gh_call_records_130_in_the_verdict() {
    let bench = Bench::new("ci-ctrl-c-gh", CONFIG);
    let head = bench.head();
    bench.script(vec![
        auth_ok(),
        head_runs(
            &head,
            vec![json!({ "exit": 0, "stdout": "[]", "stderr": "", "sleep_ms": 15000 })],
        ),
        branch_runs(json!([])),
    ]);
    // The second gh call, the run list, sleeps: the Ctrl-C lands while it runs.
    let (lines, envelope) = interrupt(&bench, "2");
    assert_eq!(lines, ["130"]);
    assert_eq!(envelope["exit_code"], 130, "{envelope}");
    assert_eq!(bench.runs_verdict()["exit_code"], 130);
}

/// The push count the hook reports for the bench repository after one more `git push`.
fn pushes_after_a_push(bench: &Bench, id: &str) -> String {
    let payload = json!({
        "cwd": bench.repo,
        "tool_name": "Bash",
        "tool_use_id": id,
        "tool_input": { "command": "git push" },
        "tool_response": { "stdout": "", "stderr": "", "interrupted": false },
    });
    let mut child = bench
        .command(true, &[])
        .args(["hook", "PostToolUse"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let stdout = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let answer: Value = serde_json::from_str(&stdout).unwrap();
    let context = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let (_, count) = context.split_once("since the last CI read: ").unwrap();
    count.trim_end_matches('.').to_string()
}

fn reminding_bench(name: &str) -> Bench {
    let config = format!("{CONFIG}\n[hooks]\npush_reminder = true\n");
    Bench::new(name, &config)
}

fn green_runs(sha: &str) -> Vec<Value> {
    let runs = json!([run(8, sha, "completed", "success", "2030-01-01T15:00:00Z")]);
    vec![
        auth_ok(),
        head_runs(sha, vec![ok(runs.to_string())]),
        branch_runs(runs),
    ]
}

#[test]
fn a_ci_status_that_fails_keeps_the_push_count() {
    let bench = reminding_bench("ci-pushes-failed");
    assert_eq!(pushes_after_a_push(&bench, "a"), "1");
    bench.script(green_runs(&bench.head()));
    let output = bench
        .command(true, &[])
        .arg("--json")
        .arg(bench.home.with_file_name("no-such-dir").join("out.json"))
        .args(["ci", "status"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(pushes_after_a_push(&bench, "b"), "2");
}

#[test]
fn a_verdict_waits_for_the_reminder_that_holds_the_hook_state() {
    let bench = reminding_bench("ci-pushes-race");
    bench.script(green_runs(&bench.head()));
    let state = bench.home.join("hooks");
    // The test stands for the first reminder of a project: lock held, counter not yet written.
    let held =
        dokimasia::lock::acquire(&state, "hooks", "hook state", None, &Cancel::new()).unwrap();
    let mut child = bench
        .command(true, &[])
        .args(["ci", "status"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let verdict_written = || {
        fs::read_dir(bench.home.join("runs")).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| e.path().to_string_lossy().ends_with(".verdict.json"))
        })
    };
    let started = Instant::now();
    while !verdict_written() {
        assert!(started.elapsed() < Duration::from_secs(30), "no verdict");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Long enough for a reset that does not wait for the lock to be over.
    std::thread::sleep(Duration::from_millis(500));
    let project = dokimasia::config::project_id(&bench.repo);
    fs::write(state.join(format!("{project}.pushes.json")), "1").unwrap();
    drop(held);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert_eq!(pushes_after_a_push(&bench, "a"), "1");
}

fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn a_state_home_inside_the_checkout_is_refused_before_any_write() {
    let mut bench = reminding_bench("ci-home-inside");
    bench.script(green_runs(&bench.head()));
    let linked = bench.repo.with_file_name("linked");
    link_dir(&linked, &bench.repo);
    for home in [bench.repo.join(".state"), linked.join(".state")] {
        bench.home = home;
        let output = bench
            .command(true, &[])
            .args(["ci", "status"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        let reason = format!(
            "DOKIMASIA_HOME {} is inside the source checkout",
            bench.home.display()
        );
        assert!(stderr.contains(&reason), "{stderr}");
        assert!(!bench.repo.join(".state").exists(), "{stderr}");
        assert_eq!(git(&bench.repo, &["status", "--porcelain"]), "");
    }
    assert!(bench.calls().is_empty(), "{:?}", bench.calls());
}

#[test]
fn a_state_home_inside_the_checkout_is_refused_when_git_cannot_run() {
    let bench = reminding_bench("ci-home-inside-no-git");
    // The config above a repository that is not itself in one: only the cwd names it.
    let loose = bench.repo.with_file_name("loose");
    let inner = loose.join("inner");
    fs::create_dir_all(&inner).unwrap();
    git(&inner, &["init", "-q"]);
    fs::copy(
        bench.repo.join("dokimasia.toml"),
        loose.join("dokimasia.toml"),
    )
    .unwrap();
    // A repository below the config: only the project root reaches the one around it.
    let vendored = bench.repo.join("vendored");
    fs::create_dir_all(&vendored).unwrap();
    git(&vendored, &["init", "-q"]);

    for (cwd, home) in [
        (&bench.repo, bench.repo.join(".state")),
        (&inner, inner.join(".state")),
        (&vendored, bench.repo.join(".state")),
    ] {
        let output = bench
            .command(false, &[])
            // No directory here holds a git.
            .env("PATH", &bench.bin)
            .env("DOKIMASIA_HOME", &home)
            .current_dir(cwd)
            .args(["ci", "status"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains("is inside the source checkout"), "{stderr}");
        assert!(!home.exists(), "{}: {stderr}", home.display());
    }
}

#[test]
fn the_reset_writes_nothing_through_a_hooks_link_into_the_checkout() {
    let bench = reminding_bench("ci-hooks-linked");
    let held = bench.repo.join("held");
    fs::create_dir_all(&held).unwrap();
    link_dir(&bench.home.join("hooks"), &held);
    bench.script(green_runs(&bench.head()));
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(fs::read_dir(&held).unwrap().count(), 0);
}

#[test]
fn a_verdict_of_head_restarts_the_push_count() {
    let bench = reminding_bench("ci-pushes");
    let base = bench.head();
    let head = bench.commit("second");
    assert_eq!(pushes_after_a_push(&bench, "a"), "1");
    assert_eq!(pushes_after_a_push(&bench, "b"), "2");

    bench.script(vec![
        auth_ok(),
        head_runs(&head, vec![ok("[]")]),
        branch_runs(json!([])),
    ]);
    assert_eq!(bench.run(&["ci", "status"], true, &[]).code, 6);
    assert_eq!(pushes_after_a_push(&bench, "c"), "3");

    bench.script(green_runs(&base));
    let other = bench.run(&["ci", "status", "--sha", &base], true, &[]);
    assert_eq!(other.code, 0, "{}", other.envelope);
    assert_eq!(pushes_after_a_push(&bench, "d"), "4");

    bench.script(green_runs(&head));
    let ran = bench.run(&["ci", "status"], true, &[]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(pushes_after_a_push(&bench, "e"), "1");
}
