mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::scratch;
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
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A git repository whose `dokimasia.toml` sits in `project` (relative to the repo top),
/// with one committed `a.txt` and `b.txt` in the project, and a state home beside it.
struct Bench {
    project: PathBuf,
    home: PathBuf,
}

impl Bench {
    fn new(name: &str, project: &str, config: &str) -> Bench {
        let top = scratch(name);
        let repo = top.join("repo");
        let project = repo.join(project);
        let home = top.join("home");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&home).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(project.join("dokimasia.toml"), config).unwrap();
        fs::write(project.join("a.txt"), "alpha\n").unwrap();
        fs::write(project.join("b.txt"), "beta\n").unwrap();
        fs::write(repo.join("outside.txt"), "out\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        Bench { project, home }
    }

    fn write(&self, rel: &str, text: &str) {
        fs::write(self.project.join(rel), text).unwrap();
    }

    fn remove(&self, rel: &str) {
        fs::remove_file(self.project.join(rel)).unwrap();
    }

    /// Exit code and the `--json` envelope, which only a completed command writes.
    fn run(&self, args: &[&str]) -> (i32, Option<Value>) {
        let json = self.home.join("envelope.json");
        let _ = fs::remove_file(&json);
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(&json)
            .args(args)
            .current_dir(&self.project)
            .env("DOKIMASIA_HOME", &self.home)
            .output()
            .unwrap();
        let envelope = fs::read(&json)
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap());
        (output.status.code().unwrap(), envelope)
    }
}

fn drift_kinds(envelope: &Value) -> Vec<(String, String)> {
    envelope["result"]["drift"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["path"].as_str().unwrap().to_string(),
                d["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn frozen(envelope: &Value) -> Vec<(String, String)> {
    envelope["result"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["state"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

const CONFIG: &str = "schema = 1\n";

#[test]
fn lot_check_is_green_until_a_frozen_file_changes() {
    let bench = Bench::new("lot-changed", ".", CONFIG);
    bench.write("a.txt", "alpha 2\n");
    let (code, freeze) = bench.run(&["lot", "freeze", "one", "a.txt"]);
    assert_eq!(code, 0);
    let freeze = freeze.unwrap();
    assert_eq!(freeze["schema"], "dokimasia.lot-freeze/1");
    assert_eq!(frozen(&freeze), [("a.txt".into(), "modified".into())]);

    let (code, check) = bench.run(&["lot", "check", "one"]);
    let check = check.unwrap();
    assert_eq!((code, check["exit_code"].as_u64()), (0, Some(0)));
    assert_eq!(check["verdict"], "green");
    assert_eq!(check["result"]["identical"], true);

    bench.write("a.txt", "alpha 3\n");
    let (code, check) = bench.run(&["lot", "check", "one"]);
    let check = check.unwrap();
    assert_eq!(code, 4);
    assert_eq!(drift_kinds(&check), [("a.txt".into(), "changed".into())]);
}

#[test]
fn lot_check_reports_a_missing_then_a_reappeared_file() {
    let bench = Bench::new("lot-missing", ".", CONFIG);
    bench.write("a.txt", "alpha 2\n");
    bench.remove("b.txt");
    let (code, freeze) = bench.run(&["lot", "freeze", "two", "a.txt", "b.txt"]);
    assert_eq!(code, 0);
    assert_eq!(
        frozen(&freeze.unwrap()),
        [
            ("a.txt".into(), "modified".into()),
            ("b.txt".into(), "deleted".into())
        ]
    );

    bench.remove("a.txt");
    bench.write("b.txt", "beta\n");
    let (code, check) = bench.run(&["lot", "check", "two"]);
    assert_eq!(code, 4);
    assert_eq!(
        drift_kinds(&check.unwrap()),
        [
            ("a.txt".into(), "missing".into()),
            ("b.txt".into(), "reappeared".into())
        ]
    );
}

#[test]
fn unknown_lot_is_a_usage_error() {
    let bench = Bench::new("lot-unknown", ".", CONFIG);
    let (code, envelope) = bench.run(&["lot", "check", "never-frozen"]);
    assert_eq!(code, 2);
    assert!(envelope.is_none());
}

#[test]
fn from_diff_takes_changed_and_untracked_files_of_the_project_only() {
    let bench = Bench::new("lot-diff", "app", CONFIG);
    bench.write("a.txt", "alpha 2\n");
    bench.write("c.txt", "gamma\n");
    bench.remove("b.txt");
    fs::write(bench.project.join("../outside.txt"), "out 2\n").unwrap();
    let (code, freeze) = bench.run(&["lot", "freeze", "diff", "--from-diff"]);
    assert_eq!(code, 0);
    assert_eq!(
        frozen(&freeze.unwrap()),
        [
            ("a.txt".into(), "modified".into()),
            ("b.txt".into(), "deleted".into()),
            ("c.txt".into(), "new".into())
        ]
    );
    assert_eq!(bench.run(&["lot", "check", "diff"]).0, 0);
}

fn scratch_check(envelope: &Value) -> Value {
    envelope["result"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "scratch provider")
        .cloned()
        .unwrap()
}

#[test]
fn doctor_reports_no_scratch_provider_without_a_user_config() {
    let bench = Bench::new("doctor-none", ".", CONFIG);
    let (_, envelope) = bench.run(&["doctor"]);
    let check = scratch_check(&envelope.unwrap());
    assert_eq!(check["ok"], true);
    assert!(check["detail"].as_str().unwrap().starts_with("none"));
}

#[test]
fn doctor_names_the_user_config_that_sets_the_scratch_provider() {
    let bench = Bench::new("doctor-provider", ".", CONFIG);
    let user = bench.home.join("config.toml");
    fs::write(
        &user,
        "[scratch]\ncreate = [\"git\", \"--version\"]\nremove = [\"git\", \"--version\"]\n",
    )
    .unwrap();
    let (_, envelope) = bench.run(&["doctor"]);
    let envelope = envelope.unwrap();
    let check = scratch_check(&envelope);
    assert_eq!(check["ok"], true);
    assert_eq!(
        check["detail"].as_str().unwrap(),
        format!("user config {}", user.display())
    );
    let located = envelope["result"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"] == "scratch create" || c["name"] == "scratch remove")
        .filter(|c| c["ok"] == true)
        .count();
    assert_eq!(located, 2);
}

#[test]
fn doctor_runs_a_toolchain_probe_through_the_runner() {
    let bench = Bench::new(
        "doctor-toolchain",
        ".",
        "schema = 1\n[[toolchain]]\nname = \"git\"\nprobe = [\"git\", \"--version\"]\nmatches = \"^git version \"\n",
    );
    let (_, envelope) = bench.run(&["doctor"]);
    let envelope = envelope.unwrap();
    let check = envelope["result"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "toolchain git")
        .cloned()
        .unwrap();
    assert_eq!(check["ok"], true, "{check}");
}

#[test]
fn scratch_section_in_the_project_config_is_refused() {
    let bench = Bench::new(
        "project-scratch",
        ".",
        "schema = 1\n[scratch]\ncreate = [\"t\", \"new\"]\nremove = [\"t\", \"drop\"]\n",
    );
    let (code, envelope) = bench.run(&["lot", "check", "any"]);
    assert_eq!(code, 2);
    assert!(envelope.is_none());
}
