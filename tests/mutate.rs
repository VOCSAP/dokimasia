mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{link_folder, probe_exe, scratch};
use serde_json::{Value, json};

const SOURCE: &str = "const limit = 10;\r\nconst name = 'x';\r\n";
const TEST: &str = "./tests/a.test.ts";
const ASSERTS: &str = "contains src/a.ts limit = 10\n";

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
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Bench {
    top: PathBuf,
    repo: PathBuf,
    home: PathBuf,
}

struct Ran {
    code: i32,
    envelope: Value,
    stdout: Vec<String>,
}

impl Ran {
    fn mutants(&self) -> &[Value] {
        self.envelope["result"]["mutants"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", self.envelope))
    }

    /// `status` of each mutant, with its error kind after a `:`.
    fn verdicts(&self) -> Vec<String> {
        self.mutants()
            .iter()
            .map(|m| match m["error"].as_str() {
                Some(error) => format!("{}:{error}", m["status"].as_str().unwrap()),
                None => m["status"].as_str().unwrap().to_string(),
            })
            .collect()
    }

    fn mirror(&self) -> &Value {
        &self.envelope["result"]["mirror"]
    }
}

fn config(test_argv: &str, extra: &str, installs: &Path) -> String {
    format!(
        "schema = 1\n\
         [mirror]\n\
         stamp_files = [\"deps.lock\"]\n\
         reuse_dirs = [\"deps\"]\n\
         install = [{{ name = \"deps\", argv = ['{probe}', \"install\", \"deps\", '{installs}'] }}]\n\
         [mutate]\n\
         test_argv = [{test_argv}]\n\
         test_arg_pattern = '^\\./tests/[^/]+\\.test\\.ts$'\n\
         weak_kill_patterns = ['Cannot find module', 'Export named .* not found', 'SyntaxError']\n\
         {extra}",
        probe = probe_exe().display(),
        installs = installs.display(),
    )
}

/// A battery entry mutating `src/a.ts`.
fn mutant(id: &str, anchor: &str, replacement: &str) -> Value {
    json!({ "id": id, "file": "src/a.ts", "anchor": anchor, "replacement": replacement })
}

impl Bench {
    /// A project whose one test file holds `asserts`, run by the fake runner.
    fn new(name: &str, asserts: &str) -> Bench {
        let top = scratch(name);
        let (repo, home) = (top.join("source"), top.join("home"));
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("tests")).unwrap();
        fs::create_dir_all(&home).unwrap();
        let bench = Bench { top, repo, home };
        git(&bench.repo, &["init", "-q"]);
        bench.configure("");
        bench.write(".gitattributes", "* -text\n");
        bench.write(".gitignore", "deps/\n.env\n.cache/\n");
        bench.write("deps.lock", "one\n");
        bench.write("src/a.ts", SOURCE);
        bench.write("tests/a.test.ts", asserts);
        bench.commit("base");
        bench
    }

    /// Replaces the config in the source worktree, where `mutate` reads it.
    fn configure(&self, extra: &str) {
        self.runner(
            &format!("'{}', \"fake-test\"", probe_exe().display()),
            extra,
        );
    }

    #[cfg(windows)]
    fn user_config(&self, text: &str) {
        fs::write(self.home.join("config.toml"), text).unwrap();
    }

    fn runner(&self, test_argv: &str, extra: &str) {
        let text = config(test_argv, extra, &self.top.join("installs"));
        self.write("dokimasia.toml", &text);
    }

    fn write(&self, rel: &str, text: &str) {
        fs::write(self.repo.join(rel), text).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", message]);
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn battery(&self, name: &str, mutants: &[Value]) -> String {
        let path = self.top.join(format!("{name}.json"));
        fs::write(&path, serde_json::to_vec(mutants).unwrap()).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn command(&self, json: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dokimasia"));
        command
            .arg("--json")
            .arg(json)
            .arg("mutate")
            .args(args)
            .current_dir(&self.repo)
            .env("DOKIMASIA_HOME", &self.home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, name: &str, args: &[&str]) -> (Child, PathBuf) {
        let json = self.top.join(format!("{name}.envelope.json"));
        (self.command(&json, args).spawn().unwrap(), json)
    }

    fn finish((child, json): (Child, PathBuf)) -> Ran {
        let output = child.wait_with_output().unwrap();
        Ran {
            code: output.status.code().unwrap(),
            envelope: serde_json::from_slice(
                &fs::read(&json)
                    .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr))),
            )
            .unwrap(),
            stdout: String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect(),
        }
    }

    fn run(&self, args: &[&str]) -> Ran {
        Bench::finish(self.spawn("run", args))
    }

    /// Runs `mutants` against the one test file.
    fn mutate(&self, mutants: &[Value]) -> Ran {
        let battery = self.battery("battery", mutants);
        self.run(&["--mutants", &battery, "--test", TEST])
    }

    fn installs(&self) -> usize {
        fs::read_to_string(self.top.join("installs"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }

    fn mirror_record(&self) -> Option<Value> {
        let entries = fs::read_dir(self.home.join("mirrors")).ok()?;
        entries
            .map(|e| e.unwrap().path())
            .find(|p| {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                name.ends_with(".json")
                    && !name.ends_with(".manifest.json")
                    && !name.ends_with(".lock.json")
            })
            .map(|p| serde_json::from_slice(&fs::read(p).unwrap()).unwrap())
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
}

fn killing(id: &str) -> Value {
    mutant(id, "limit = 10", "limit = 11")
}

fn neutral(id: &str) -> Value {
    mutant(id, "'x';", "'x'; // note")
}

fn wait_for(flag: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !flag.exists() {
        assert!(Instant::now() < deadline, "{} never came", flag.display());
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn killed_survived_and_unappliable_mutants_are_reported_and_exit_4() {
    let bench = Bench::new("verdicts", ASSERTS);
    let before = bench.snapshot();
    let ran = bench.mutate(&[
        killing("m01"),
        neutral("m02"),
        mutant("m03", "const", "let"),
        mutant("m04", "10;\nconst", "12;\nconst"),
        mutant("m05", "absent text", "x"),
    ]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(
        ran.verdicts(),
        [
            "killed",
            "survived",
            "error:anchor-ambiguous",
            "killed",
            "error:anchor-missing"
        ]
    );
    let mutants = ran.mutants();
    assert_eq!(mutants[2]["occurrences"], 2);
    assert_eq!(mutants[2]["applied"], false);
    assert_eq!(mutants[3]["applied"], true);
    assert!(mutants.iter().all(|m| m["restored_md5_ok"] == true));
    assert_eq!(
        ran.envelope["result"]["totals"],
        json!({ "killed": 2, "killed_weak": 0, "survived": 1, "error": 2 })
    );
    assert_eq!(ran.envelope["result"]["baseline"]["pass"], 1);
    assert_eq!(ran.envelope["verdict"], "error");
    assert_eq!(ran.mirror()["state_verified"], true);

    let project = PathBuf::from(ran.mirror()["path"].as_str().unwrap());
    assert_eq!(
        fs::read(project.join("src").join("a.ts")).unwrap(),
        SOURCE.as_bytes()
    );
    assert_eq!(bench.snapshot(), before);
    assert_eq!(bench.mirror_record().unwrap()["status"], "clean");

    assert!(ran.stdout.len() <= 20, "{:?}", ran.stdout);
    let text = ran.stdout.join("\n");
    for part in [
        "ERROR  base ",
        "1 pass 0 fail",
        "m02  SURVIVED",
        "identical to baseline",
        "anchor-ambiguous (2 occurrences in src/a.ts)",
        "totals  2 killed, 0 killed-weak, 1 survived, 2 error   restores 3/3 md5 ok",
        "exit 4  mirror reset ok",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(ran.stdout.last().unwrap().starts_with("verdict  "));
}

#[cfg(windows)]
#[test]
fn the_export_of_a_battery_leaves_the_output_of_a_running_gate_alone() {
    use dokimasia::admission::{self, Claims};
    use dokimasia::runner::Cancel;

    let bench = Bench::new("export-held", ASSERTS);
    let other = scratch("export-held-other");
    git(&other, &["init", "-q"]);
    let out = bench.top.join("held.json");
    fs::write(&out, "sentinel").unwrap();
    let mut gate = admission::admit(
        &bench.home,
        &other.join(".git"),
        &Claims {
            output: Some(&out),
            ..Claims::default()
        },
        std::num::NonZeroU32::new(2).unwrap(),
        None,
        &Cancel::new(),
        &mut || "gate-reserved".to_string(),
    )
    .unwrap();
    gate.announce().unwrap();

    let output = bench
        .command(
            &out,
            &[
                "--mutant",
                "src/a.ts:limit = 10=>limit = 11",
                "--test",
                TEST,
            ],
        )
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(5), "{stderr}");
    assert!(stderr.contains("[output]"), "{stderr}");
    assert_eq!(fs::read_to_string(&out).unwrap(), "sentinel");
}

#[test]
fn inline_mutants_exit_0_when_all_are_killed_and_1_when_one_survives() {
    let bench = Bench::new("inline", ASSERTS);
    let killed = "src/a.ts:limit = 10=>limit = 11";
    let ran = bench.run(&["--mutant", killed, "--test", TEST]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["killed"]);
    assert_eq!(ran.envelope["verdict"], "green");

    let ran = bench.run(&[
        "--mutant",
        killed,
        "--mutant",
        "src/a.ts:'x'@@'y'",
        "--sep",
        "@@",
        "--test",
        TEST,
    ]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    let ran = bench.run(&[
        "--mutant",
        "src/a.ts:'x'@@'y'",
        "--sep",
        "@@",
        "--test",
        TEST,
    ]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["survived"]);
}

#[test]
fn a_mutant_that_only_breaks_loading_is_killed_weak_and_exit_1() {
    let bench = Bench::new(
        "weak",
        "contains src/a.ts limit = 10\n\
         when src/a.ts BROKEN say SyntaxError: Unexpected token\n\
         when src/a.ts NOMOD say error: Cannot find module './x'\n\
         when src/a.ts NOEXPORT say error: Export named 'sweep' not found\n",
    );
    let ran = bench.mutate(&[
        mutant("syntax", "'x'", "'BROKEN'"),
        mutant("module", "'x'", "'NOMOD'"),
        mutant("export", "'x'", "'NOEXPORT'"),
    ]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["killed-weak"; 3]);
    assert_eq!(ran.envelope["result"]["totals"]["killed_weak"], 3);
}

#[test]
fn a_second_battery_reuses_the_mirror_and_a_stamp_change_installs_again() {
    let bench = Bench::new("reuse", ASSERTS);
    let first = bench.mutate(&[killing("m01")]);
    assert_eq!(first.code, 0, "{}", first.envelope);
    assert_eq!(first.mirror()["reused"], false);
    let second = bench.mutate(&[killing("m01")]);
    assert_eq!(second.code, 0, "{}", second.envelope);
    assert_eq!(second.mirror()["reused"], true);
    assert_eq!(second.mirror()["install_s"], 0.0);
    assert_eq!(second.mirror()["path"], first.mirror()["path"]);
    for duration in ["clean_s", "attest_s"] {
        assert!(second.mirror()[duration].as_f64().unwrap() > 0.0);
    }
    assert_eq!(bench.installs(), 1);

    bench.write("deps.lock", "two\n");
    bench.commit("new dependencies");
    let third = bench.mutate(&[killing("m01")]);
    assert_eq!(third.code, 0, "{}", third.envelope);
    assert_eq!(third.mirror()["reused"], false);
    assert_ne!(third.mirror()["stamp"], second.mirror()["stamp"]);
    assert_eq!(bench.installs(), 2);
}

#[test]
fn what_one_mutant_leaves_behind_never_reaches_the_next() {
    let bench = Bench::new(
        "leftovers",
        "contains src/a.ts limit = 10\n\
         absent .env\n\
         absent .cache/x\n\
         absent left\n\
         when src/a.ts LEAK write .env\n\
         when src/a.ts LEAK write .cache/x\n\
         when src/a.ts LEAK mkdir left/empty\n",
    );
    let ran = bench.mutate(&[
        mutant("leaks", "'x'", "'LEAK'"),
        neutral("after"),
        killing("kills"),
    ]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["survived", "survived", "killed"]);
}

#[test]
fn a_mutant_that_changes_a_dependency_poisons_the_mirror_and_stops_the_battery() {
    let bench = Bench::new(
        "poisoned",
        "contains src/a.ts limit = 10\nwhen src/a.ts POISON append deps/dep.txt\n",
    );
    let ran = bench.mutate(&[
        mutant("poison", "'x'", "'POISON'"),
        killing("m02"),
        killing("m03"),
    ]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(
        ran.verdicts(),
        ["error:restore-mismatch", "error:not-run", "error:not-run"]
    );
    assert_eq!(ran.mutants()[0]["reusable_state_ok"], false);
    assert_eq!(ran.envelope["verdict"], "error");
    let reason = ran.envelope["reason"].as_str().unwrap();
    assert!(reason.contains("ATTEST-FAIL: deps/dep.txt"), "{reason}");
    assert_eq!(ran.mirror()["state_verified"], false);
    assert_eq!(bench.mirror_record().unwrap()["status"], "poisoned");

    let next = bench.mutate(&[killing("m02")]);
    assert_eq!(next.code, 0, "{}", next.envelope);
    assert_eq!(next.mirror()["reused"], false);
    assert_eq!(bench.installs(), 2);
}

#[test]
fn a_mutated_file_that_cannot_be_restored_is_restore_mismatch() {
    let bench = Bench::new(
        "readonly",
        "contains src/a.ts limit = 10\nwhen src/a.ts LOCK readonly src/a.ts\n",
    );
    let ran = bench.mutate(&[mutant("lock", "'x'", "'LOCK'"), killing("m02")]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["error:restore-mismatch", "error:not-run"]);
    assert_eq!(ran.mutants()[0]["restored_md5_ok"], false);
    assert_eq!(bench.mirror_record().unwrap()["status"], "poisoned");
}

/// The mutated file is put back in place: nothing the test left may lead that write outside.
#[cfg(windows)]
#[test]
fn a_mutated_file_is_not_put_back_through_a_link_the_test_left() {
    for (action, at) in [
        ("hardlink", "src/a.ts"),
        ("link", "src/a.ts"),
        ("link", "src"),
    ] {
        let name = format!("put-back-{action}-{}", at.len());
        let bench = Bench::new(&name, ASSERTS);
        let outside = bench.top.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let witness = outside.join("a.ts");
        fs::write(&witness, "witness\n").unwrap();
        let target = if at == "src" { &outside } else { &witness };
        bench.write(
            "tests/a.test.ts",
            &format!(
                "{ASSERTS}when src/a.ts PLANT {action} {at} {}\n",
                target.display()
            ),
        );
        bench.commit("planting test");

        let ran = bench.mutate(&[mutant("plant", "'x'", "'PLANT'"), killing("m02")]);

        assert_eq!(
            fs::read_to_string(&witness).unwrap(),
            "witness\n",
            "{action} {at}: written outside the mirror"
        );
        assert_eq!(ran.code, 4, "{action} {at}: {}", ran.envelope);
        assert_eq!(
            ran.verdicts(),
            ["error:restore-mismatch", "error:not-run"],
            "{action} {at}"
        );
        assert_eq!(bench.mirror_record().unwrap()["status"], "poisoned");
    }
}

/// A second name of the mutated file, which the baseline run leaves and the restore keeps since
/// the content did not change, would receive the mutant.
#[test]
fn a_mutated_file_with_a_second_name_is_refused_before_any_write() {
    let bench = Bench::new("two-names", ASSERTS);
    let (second, written) = (bench.top.join("second"), bench.top.join("written"));
    bench.write(
        "tests/a.test.ts",
        &format!(
            "{ASSERTS}when {second} PLANT write {written}\n\
             when src/a.ts limit hardlink {second} src/a.ts\n",
            second = second.display(),
            written = written.display(),
        ),
    );
    bench.commit("second name");
    // A second name changes the ctime on Unix, so the restore's `git checkout -f` would rewrite
    // the file and split the two names before the guard under test. Git for Windows ignores that
    // change. HOME rather than XDG_CONFIG_HOME: no user setting is read after this file.
    let git_home = bench.top.join("git-home");
    fs::create_dir_all(&git_home).unwrap();
    fs::write(
        git_home.join(".gitconfig"),
        "[core]\n\ttrustctime = false\n",
    )
    .unwrap();

    let battery = bench.battery(
        "battery",
        &[mutant("plant", "'x'", "'PLANT'"), killing("m02")],
    );
    let json = bench.top.join("run.envelope.json");
    let child = bench
        .command(&json, &["--mutants", &battery, "--test", TEST])
        .env("HOME", &git_home)
        .spawn()
        .unwrap();
    let ran = Bench::finish((child, json));

    assert!(!written.exists(), "the second name received the mutant");
    assert_eq!(fs::read_to_string(&second).unwrap(), SOURCE);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["error:restore-mismatch", "error:not-run"]);
    assert_eq!(ran.mutants()[0]["applied"], false);
    assert_eq!(bench.mirror_record().unwrap()["status"], "poisoned");
}

/// The put-back writes only the file the mutant was written to.
#[test]
fn a_mutated_file_replaced_by_another_is_not_written_over() {
    let bench = Bench::new("replaced", ASSERTS);
    let witness = bench.top.join("witness");
    fs::write(&witness, "witness\n").unwrap();
    bench.write(
        "tests/a.test.ts",
        &format!(
            "{ASSERTS}when src/a.ts PLANT move src/a.ts {}\n",
            witness.display()
        ),
    );
    bench.commit("moving test");

    let ran = bench.mutate(&[mutant("move", "'x'", "'PLANT'"), killing("m02")]);

    let moved = PathBuf::from(ran.mirror()["path"].as_str().unwrap()).join("src/a.ts");
    assert_eq!(
        fs::read_to_string(moved).unwrap(),
        "witness\n",
        "written over another file"
    );
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["error:restore-mismatch", "error:not-run"]);
    assert_eq!(bench.mirror_record().unwrap()["status"], "poisoned");
}

#[test]
fn a_test_past_its_timeout_is_an_error_and_the_battery_goes_on() {
    let bench = Bench::new("timeout", ASSERTS);
    let flag = bench.top.join("hanging");
    bench.write(
        "tests/a.test.ts",
        &format!("{ASSERTS}when src/a.ts SLOW hang {}\n", flag.display()),
    );
    bench.commit("slow test");
    bench.configure("timeout_s = 3\n");
    let ran = bench.mutate(&[mutant("slow", "'x'", "'SLOW'"), killing("m02")]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["error:timeout", "killed"]);
}

#[cfg(windows)]
#[test]
fn a_mutant_that_reaches_its_memory_cap_is_killed() {
    let bench = Bench::new("memory-cap", ASSERTS);
    bench.write(
        "tests/a.test.ts",
        &format!("{ASSERTS}when src/a.ts MEMORY grow 256 4\n"),
    );
    bench.commit("memory probe");
    bench.user_config("[mutate]\nmemory_cap_mib = 96\n");
    let ran = bench.mutate(&[mutant("memory", "'x'", "'MEMORY'")]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["killed:memory-cap"]);
    assert!(
        ran.envelope["result"]["baseline"]["peak_memory_bytes"]
            .as_u64()
            .is_some_and(|peak| peak > 0),
        "{}",
        ran.envelope
    );
    assert_eq!(
        ran.envelope["result"]["baseline"]["mutant_memory_cap_bytes"],
        96 * 1024 * 1024
    );
}

#[test]
fn a_red_baseline_restored_leaves_an_attested_mirror() {
    let bench = Bench::new("red-baseline", "contains src/a.ts limit = 99\n");
    let ran = bench.mutate(&[killing("m01")]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert_eq!(ran.mirror()["state_verified"], true);
    assert_eq!(bench.mirror_record().unwrap()["status"], "clean");
    assert!(
        ran.stdout.iter().any(|l| l.contains("mirror reset ok")),
        "{:?}",
        ran.stdout
    );
}

#[test]
fn a_control_character_in_what_the_summary_prints_is_refused_before_any_mirror() {
    let bench = Bench::new("control", ASSERTS);
    let battery = bench.battery("battery", &[killing("m01")]);
    let mut forged = killing("m01");
    forged["file"] = json!("x\nverdict fake");
    let forged = bench.battery("forged", &[forged]);
    for args in [
        [
            "--mutants",
            &battery,
            "--test",
            "./tests/x\nverdict fake.test.ts",
        ],
        ["--mutants", &forged, "--test", TEST],
    ] {
        let ran = bench.run(&args);
        assert_eq!(ran.code, 2, "{}", ran.envelope);
        assert!(
            !ran.stdout.iter().any(|l| l.starts_with("verdict fake")),
            "{:?}",
            ran.stdout
        );
        assert!(!bench.home.join("mirrors").exists());
    }
}

#[test]
fn a_linked_mirrors_folder_is_refused_before_the_lock() {
    let bench = Bench::new("linked-records", ASSERTS);
    let outside = scratch("linked-records-target");
    fs::write(outside.join("keep.txt"), "keep").unwrap();
    fs::create_dir_all(&bench.home).unwrap();
    let folder = bench.home.join("mirrors");
    link_folder(&folder, &outside);

    let ran = bench.mutate(&[killing("m01")]);

    assert_eq!(ran.code, 3, "{}", ran.envelope);
    let reason = ran.envelope["reason"].as_str().unwrap();
    assert!(reason.contains(folder.to_str().unwrap()), "{reason}");
    let left: Vec<_> = fs::read_dir(&outside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["keep.txt"]);
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(bench.installs(), 0);
}

#[test]
fn a_test_argument_outside_the_pattern_is_refused_before_any_mirror() {
    let bench = Bench::new("usage", ASSERTS);
    let battery = bench.battery("battery", &[killing("m01")]);
    let broken = bench.top.join("broken.json");
    fs::write(&broken, "{}").unwrap();
    let broken = broken.to_string_lossy().into_owned();
    for args in [
        vec!["--mutants", &battery, "--test", "tests/a.test.ts"],
        vec!["--mutants", &battery, "--test", TEST, "bun test"],
        vec!["--mutants", &battery],
        vec!["--mutants", &broken, "--test", TEST],
        vec!["--test", TEST],
        vec![
            "--mutants",
            &battery,
            "--test",
            TEST,
            "--manifest",
            "l",
            "--files",
            "src/a.ts",
        ],
    ] {
        let ran = bench.run(&args);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.envelope);
        assert_eq!(ran.envelope["schema"], "dokimasia.mutate/1");
        assert_eq!(ran.envelope["verdict"], "error");
    }
    assert!(!bench.home.join("mirrors").exists());

    let schema = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .args(["schema", "mutate"])
        .output()
        .unwrap();
    let schema = String::from_utf8_lossy(&schema.stdout);
    for field in ["state_verified", "killed_weak", "restored_md5_ok"] {
        assert!(schema.contains(field), "{field}");
    }

    let inside = bench.repo.join("result.json");
    let status = bench
        .command(&inside, &["--mutants", &battery, "--test", TEST])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
    assert!(!inside.exists());
}

#[test]
fn a_red_empty_or_unreadable_baseline_runs_no_mutant() {
    let bench = Bench::new("baseline", "contains src/a.ts limit = 99\n");
    let refused = |bench: &Bench, why: &str| {
        let ran = bench.mutate(&[killing("m01")]);
        assert_eq!(ran.code, 3, "{}", ran.envelope);
        assert!(ran.mutants().is_empty());
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
    };
    refused(&bench, "red, 0 pass 1 fail");
    assert_eq!(bench.mirror_record().unwrap()["status"], "clean");

    bench.write("tests/a.test.ts", "");
    bench.commit("no test");
    refused(&bench, "0 tests ran");

    bench.runner(
        &format!("'{}', \"print\", \"3\"", probe_exe().display()),
        "",
    );
    refused(&bench, "`Ran N tests across M files.`");
    assert_eq!(bench.installs(), 1);
}

#[test]
fn the_lot_is_overlaid_on_the_base_and_an_earlier_base_gives_the_same_table() {
    let bench = Bench::new("lot", ASSERTS);
    let first = git(&bench.repo, &["rev-parse", "HEAD"]);
    bench.write("tests/a.test.ts", "contains src/a.ts name = 'x'\n");
    let second = bench.commit("another assertion");
    let battery = bench.battery("battery", &[killing("m01"), neutral("m02")]);
    let at = |base: &str| {
        let ran = bench.run(&["--base", base, "--mutants", &battery, "--test", TEST]);
        assert_eq!(ran.code, 1, "{}", ran.envelope);
        ran.verdicts()
    };
    assert_eq!(at(&first), ["killed", "survived"]);
    assert_eq!(at(&second), ["survived", "survived"]);
    assert_eq!(at(&first), ["killed", "survived"]);
    assert_eq!(bench.installs(), 1);

    bench.write("src/a.ts", &SOURCE.replace("10", "20"));
    bench.write("tests/a.test.ts", "contains src/a.ts limit = 20\n");
    let before = bench.snapshot();
    let ran = bench.run(&[
        "--mutant",
        "src/a.ts:limit = 20=>limit = 21",
        "--test",
        TEST,
        "--files",
        "src/a.ts",
        "tests/a.test.ts",
    ]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert!(ran.stdout.join("\n").contains("--files (2 files)"));
    assert_eq!(bench.snapshot(), before);
}

#[test]
fn a_long_battery_still_ends_with_its_totals_and_verdict_within_20_lines() {
    let bench = Bench::new("long", ASSERTS);
    let mutants: Vec<Value> = (0..25).map(|i| killing(&format!("m{i:02}"))).collect();
    let ran = bench.mutate(&mutants);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(ran.stdout.len(), 20, "{:?}", ran.stdout);
    assert!(
        ran.stdout[16].ends_with("more (see --json)"),
        "{:?}",
        ran.stdout
    );
    assert!(ran.stdout[17].starts_with("totals  25 killed"));
    assert!(ran.stdout[19].starts_with("verdict  "));
}

#[test]
fn a_held_mirror_is_busy_and_a_killed_battery_is_recovered_from() {
    let bench = Bench::new("busy", ASSERTS);
    let flag = bench.top.join("hanging");
    bench.write(
        "tests/a.test.ts",
        &format!("{ASSERTS}when src/a.ts SLOW hang {}\n", flag.display()),
    );
    bench.commit("slow test");
    let table = [mutant("slow", "'x'", "'SLOW'"), killing("m02")];
    let slow = bench.battery("slow", &table);
    let (mut holder, _) = bench.spawn("holder", &["--mutants", &slow, "--test", TEST]);
    wait_for(&flag);

    let fast = bench.battery("fast", &[killing("m01")]);
    for wait in [&[][..], &["--wait", "1"][..]] {
        let args = [&["--mutants", &fast, "--test", TEST][..], wait].concat();
        let ran = bench.run(&args);
        assert_eq!(ran.code, 5, "{}", ran.envelope);
    }

    let waiter = bench.spawn(
        "waiter",
        &["--mutants", &slow, "--test", TEST, "--wait", "60"],
    );
    sleep(Duration::from_millis(500));
    holder.kill().unwrap();
    holder.wait().unwrap();
    let ran = Bench::finish(waiter);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.verdicts(), ["survived", "killed"]);
    assert_eq!(ran.mirror()["reused"], false);
    assert!(
        ran.envelope["warnings"]
            .to_string()
            .contains("did not end clean"),
        "{}",
        ran.envelope
    );
}

#[cfg(windows)]
#[test]
fn ctrl_break_during_a_mutant_exits_130_and_the_next_run_is_unaffected() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let bench = Bench::new("interrupt", ASSERTS);
    let flag = bench.top.join("hanging");
    bench.write(
        "tests/a.test.ts",
        &format!("{ASSERTS}when src/a.ts SLOW hang {}\n", flag.display()),
    );
    bench.commit("slow test");
    let table = [mutant("slow", "'x'", "'SLOW'"), killing("m02")];
    let battery = bench.battery("slow", &table);
    let json = bench.top.join("interrupted.json");
    // Its own hidden console: the event reaches the helper and dokimasia only.
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&flag)
        .args(["1", "break"])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .args(["mutate", "--mutants", &battery, "--test", TEST])
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &bench.home)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(code, "130", "{}", String::from_utf8_lossy(&output.stderr));
    let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(envelope["exit_code"], 130, "{envelope}");
    assert_eq!(bench.mirror_record().unwrap()["status"], "dirty");

    let ran = bench.run(&["--mutants", &battery, "--test", TEST]);
    assert_eq!(ran.verdicts(), ["survived", "killed"], "{}", ran.envelope);
}

/// Makes the machine's provider run `create` and `remove` of the probe.
#[cfg(windows)]
fn provider(bench: &Bench, create: &[&str], remove: &[&str]) {
    let probe = probe_exe();
    let argv = |args: &[&str]| {
        std::iter::once(probe.to_str().unwrap())
            .chain(args.iter().copied())
            .map(|arg| format!("'{arg}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = [{}]\nremove = [{}]\n",
            argv(create),
            argv(remove)
        ),
    )
    .unwrap();
}

/// Runs one battery on its own hidden console and sends it a Ctrl-C once `pidfile` lists the
/// blocked provider command and its child; both must be dead when it has exited 130.
#[cfg(windows)]
fn interrupt_in_provider(bench: &Bench, pidfile: &Path) -> Value {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let battery = bench.battery("interrupted", &[killing("m")]);
    let json = bench.top.join("interrupted.envelope.json");
    let started = Instant::now();
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(pidfile)
        .args(["2", "c"])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .args(["mutate", "--mutants", &battery, "--test", TEST])
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", &bench.home)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();

    let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(code, "130", "{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    let pids = common::read_pids(pidfile);
    assert_eq!(pids.len(), 2, "provider command and its child recorded");
    assert_eq!(common::survivors(&pids), Vec::<u32>::new());
    let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(envelope["exit_code"], 130, "{envelope}");
    envelope
}

/// The one folder of `root`.
#[cfg(windows)]
fn only_folder(root: &Path) -> PathBuf {
    let mut held: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(held.len(), 1, "{held:?}");
    held.remove(0)
}

#[cfg(windows)]
#[test]
fn the_provider_of_a_battery_starts_in_the_project() {
    let bench = Bench::new("provider-cwd", ASSERTS);
    let (root, trash) = (bench.top.join("folders"), bench.top.join("trash"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&trash).unwrap();
    let created = bench.top.join("create.cwd");
    provider(
        &bench,
        &[
            "scratch-create-cwd",
            root.to_str().unwrap(),
            created.to_str().unwrap(),
        ],
        &["scratch-refuse"],
    );

    bench.mutate(&[killing("m")]);

    let seen = fs::canonicalize(fs::read_to_string(&created).unwrap()).unwrap();
    assert_eq!(seen, fs::canonicalize(&bench.repo).unwrap());
}

#[cfg(windows)]
#[test]
fn ctrl_c_while_the_work_dir_is_created_kills_the_provider_and_reports_the_folder() {
    let bench = Bench::new("create-ctrl-c", ASSERTS);
    let (root, pidfile) = (bench.top.join("folders"), bench.top.join("create.pids"));
    fs::create_dir_all(&root).unwrap();
    let (root_arg, pid_arg) = (root.to_str().unwrap(), pidfile.to_str().unwrap());
    provider(
        &bench,
        &["scratch-create-hang", root_arg, pid_arg, "0"],
        &["scratch-refuse"],
    );

    let envelope = interrupt_in_provider(&bench, &pidfile);

    let left = only_folder(&root);
    assert_eq!(envelope["cleanup"]["status"], "left", "{envelope}");
    assert_eq!(envelope["cleanup"]["work_dir"], left.to_str().unwrap());
    let command = envelope["cleanup"]["operator_command"].as_str().unwrap();
    assert!(command.contains("scratch-refuse"), "{command}");
    assert!(bench.mirror_record().is_none());
}

#[cfg(windows)]
#[test]
fn ctrl_c_while_the_mirror_is_created_kills_the_provider_and_names_the_folder() {
    let bench = Bench::new("mirror-create-ctrl-c", ASSERTS);
    let (root, trash) = (bench.top.join("folders"), bench.top.join("trash"));
    let pidfile = bench.top.join("create.pids");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&trash).unwrap();
    let (root_arg, pid_arg) = (root.to_str().unwrap(), pidfile.to_str().unwrap());
    // The work dir is created first, the mirror second.
    provider(
        &bench,
        &["scratch-create-hang", root_arg, pid_arg, "1"],
        &["scratch-remove", trash.to_str().unwrap()],
    );

    let envelope = interrupt_in_provider(&bench, &pidfile);

    let left = only_folder(&root);
    let reason = envelope["reason"].as_str().unwrap();
    assert!(
        reason.contains(&format!("folder left at {}", left.display())),
        "{reason}"
    );
    let (_, command) = reason.split_once("; remove by hand: ").expect(reason);
    assert!(command.contains("scratch-remove"), "{reason}");
    assert!(command.contains(left.to_str().unwrap()), "{reason}");
    assert_eq!(envelope["cleanup"]["status"], "removed", "{envelope}");
    assert!(bench.mirror_record().is_none());
}

#[cfg(windows)]
#[test]
fn ctrl_c_while_a_rejected_mirror_is_discarded_kills_the_provider_and_marks_it_dirty() {
    let bench = Bench::new("discard-ctrl-c", ASSERTS);
    let (root, trash) = (bench.top.join("folders"), bench.top.join("trash"));
    let pidfile = bench.top.join("remove.pids");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&trash).unwrap();
    provider(
        &bench,
        &["scratch-create", root.to_str().unwrap()],
        &[
            "scratch-remove-hang-mirror",
            trash.to_str().unwrap(),
            pidfile.to_str().unwrap(),
        ],
    );
    let first = bench.mutate(&[killing("m")]);
    assert_eq!(first.code, 0, "{}", first.envelope);
    let record = bench.mirror_record().unwrap();
    assert_eq!(record["status"], "clean");
    let top = PathBuf::from(record["path"].as_str().unwrap());
    // Rejected by its attestation while its record still says clean.
    fs::write(top.join("repo").join("deps").join("dep.txt"), "changed\n").unwrap();

    let envelope = interrupt_in_provider(&bench, &pidfile);

    assert!(top.join("repo").is_dir());
    assert_eq!(only_folder(&root), top);
    assert_eq!(bench.mirror_record().unwrap()["status"], "dirty");
    let warnings = envelope["warnings"].to_string();
    assert!(warnings.contains("previous mirror left at"), "{warnings}");
}
