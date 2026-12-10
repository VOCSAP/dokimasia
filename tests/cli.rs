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
    top: PathBuf,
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
        Bench { top, project, home }
    }

    fn write(&self, rel: &str, text: &str) {
        fs::write(self.project.join(rel), text).unwrap();
    }

    fn remove(&self, rel: &str) {
        fs::remove_file(self.project.join(rel)).unwrap();
    }

    /// Exit code and the `--json` envelope. A stale file sits at that path beforehand, so
    /// a command that writes nothing is caught.
    fn run(&self, args: &[&str]) -> (i32, Value) {
        let json = self.home.join("envelope.json");
        fs::write(&json, "{\"stale\": true}").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(&json)
            .args(args)
            .current_dir(&self.project)
            .env("DOKIMASIA_HOME", &self.home)
            .output()
            .unwrap();
        let envelope = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        (output.status.code().unwrap(), envelope)
    }
}

fn assert_error_envelope(code: i32, envelope: &Value, reason: &str) {
    assert_eq!(envelope["verdict"], "error", "{envelope}");
    assert_eq!(envelope["exit_code"].as_i64(), Some(i64::from(code)));
    assert!(
        envelope["reason"].as_str().unwrap_or("").contains(reason),
        "{envelope}"
    );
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

fn check_named(envelope: &Value, name: &str) -> Value {
    envelope["result"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no check {name:?} in {envelope}"))
}

const CONFIG: &str = "schema = 1\n";

#[test]
fn lot_check_is_green_until_a_frozen_file_changes() {
    let bench = Bench::new("lot-changed", ".", CONFIG);
    bench.write("a.txt", "alpha 2\n");
    let (code, freeze) = bench.run(&["lot", "freeze", "one", "a.txt"]);
    assert_eq!(code, 0);
    assert_eq!(freeze["schema"], "dokimasia.lot-freeze/1");
    assert_eq!(frozen(&freeze), [("a.txt".into(), "modified".into())]);

    let (code, check) = bench.run(&["lot", "check", "one"]);
    assert_eq!((code, check["exit_code"].as_u64()), (0, Some(0)));
    assert_eq!(check["verdict"], "green");
    assert_eq!(check["result"]["identical"], true);

    bench.write("a.txt", "alpha 3\n");
    let (code, check) = bench.run(&["lot", "check", "one"]);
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
        frozen(&freeze),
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
        drift_kinds(&check),
        [
            ("a.txt".into(), "missing".into()),
            ("b.txt".into(), "reappeared".into())
        ]
    );
}

#[test]
fn unknown_lot_writes_an_error_envelope_over_a_stale_one() {
    let bench = Bench::new("lot-unknown", ".", CONFIG);
    let (code, envelope) = bench.run(&["lot", "check", "never-frozen"]);
    assert_eq!(code, 2);
    assert_error_envelope(code, &envelope, "unknown lot");
    assert_eq!(envelope["schema"], "dokimasia.lot-check/1");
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
        frozen(&freeze),
        [
            ("a.txt".into(), "modified".into()),
            ("b.txt".into(), "deleted".into()),
            ("c.txt".into(), "new".into())
        ]
    );
    assert_eq!(bench.run(&["lot", "check", "diff"]).0, 0);
}

fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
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
fn file_reached_through_a_link_out_of_the_project_is_refused() {
    let bench = Bench::new("lot-junction", ".", CONFIG);
    let outside = bench.top.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "secret\n").unwrap();
    let link = bench.project.join("ext");
    link_dir(&link, &outside);
    let (code, envelope) = bench.run(&["lot", "freeze", "j", "ext/secret.txt"]);
    let (gone_code, gone) = bench.run(&["lot", "freeze", "k", "ext/gone.txt"]);
    // Removes the link only, never what it points to.
    fs::remove_dir(&link).unwrap();
    assert_eq!(code, 2, "{envelope}");
    assert_error_envelope(code, &envelope, "outside the project root");
    assert_eq!(gone_code, 2, "{gone}");
}

#[test]
fn check_reports_a_frozen_path_now_reached_out_of_the_project() {
    let bench = Bench::new("lot-check-junction", ".", CONFIG);
    fs::create_dir_all(bench.project.join("sub")).unwrap();
    bench.write("sub/f.txt", "same\n");
    assert_eq!(bench.run(&["lot", "freeze", "link", "sub/f.txt"]).0, 0);
    let outside = bench.top.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("f.txt"), "same\n").unwrap();
    bench.remove("sub/f.txt");
    fs::remove_dir(bench.project.join("sub")).unwrap();
    link_dir(&bench.project.join("sub"), &outside);
    let (code, envelope) = bench.run(&["lot", "check", "link"]);
    // Removes the link only, never what it points to.
    fs::remove_dir(bench.project.join("sub")).unwrap();
    assert_eq!(code, 4, "{envelope}");
    let drift = &envelope["result"]["drift"][0];
    assert_eq!(drift["kind"], "outside", "{envelope}");
    assert_eq!(drift["md5_now"], Value::Null);
}

#[test]
fn error_envelope_carries_the_project_once_the_config_is_open() {
    let bench = Bench::new("lot-unknown-project", ".", CONFIG);
    let (code, envelope) = bench.run(&["lot", "check", "never-frozen"]);
    assert_eq!(code, 2);
    let project = &envelope["project"];
    for field in ["root", "id", "config_md5"] {
        assert!(
            !project[field].as_str().unwrap_or("").is_empty(),
            "{field}: {envelope}"
        );
    }
}

#[test]
fn long_drift_summary_is_capped_at_twenty_lines() {
    let bench = Bench::new("lot-long", ".", CONFIG);
    let names: Vec<String> = (0..30).map(|i| format!("f{i:02}.txt")).collect();
    for n in &names {
        bench.write(n, "x\n");
    }
    let mut args = vec!["lot", "freeze", "many"];
    args.extend(names.iter().map(String::as_str));
    assert_eq!(bench.run(&args).0, 0);
    for n in &names {
        bench.write(n, "y\n");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .args(["lot", "check", "many"])
        .current_dir(&bench.project)
        .env("DOKIMASIA_HOME", &bench.home)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 20, "{stdout}");
    assert_eq!(lines[19], "... 12 more (see --json)");
}

#[test]
fn doctor_reports_no_scratch_provider_without_a_user_config() {
    let bench = Bench::new("doctor-none", ".", CONFIG);
    let (_, envelope) = bench.run(&["doctor"]);
    let check = check_named(&envelope, "scratch provider");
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
    let check = check_named(&envelope, "scratch provider");
    assert_eq!(check["ok"], true);
    assert_eq!(
        check["detail"].as_str().unwrap(),
        format!("user config {}", user.display())
    );
    assert_eq!(check_named(&envelope, "scratch create")["ok"], true);
    assert_eq!(check_named(&envelope, "scratch remove")["ok"], true);
}

#[test]
fn doctor_runs_a_toolchain_probe_through_the_runner() {
    let bench = Bench::new(
        "doctor-toolchain",
        ".",
        "schema = 1\n[[toolchain]]\nname = \"git\"\nprobe = [\"git\", \"--version\"]\nmatches = \"^git version \"\n",
    );
    let (_, envelope) = bench.run(&["doctor"]);
    let check = check_named(&envelope, "toolchain git");
    assert_eq!(check["ok"], true, "{check}");
}

#[test]
fn doctor_keeps_one_log_per_failed_toolchain() {
    let bench = Bench::new(
        "doctor-logs",
        ".",
        "schema = 1\n\
         [[toolchain]]\nname = \"alpha\"\nprobe = [\"git\", \"--no-such-option-alpha\"]\nmatches = \"x\"\n\
         [[toolchain]]\nname = \"beta\"\nprobe = [\"git\", \"--no-such-option-beta\"]\nmatches = \"x\"\n",
    );
    let (_, envelope) = bench.run(&["doctor"]);
    for name in ["alpha", "beta"] {
        let check = check_named(&envelope, &format!("toolchain {name}"));
        assert_eq!(check["ok"], false, "{check}");
        let detail = check["detail"].as_str().unwrap();
        let log = detail
            .rsplit_once("(log ")
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("no log in {detail}"));
        let text = fs::read_to_string(log).unwrap();
        assert!(
            text.contains(&format!("--no-such-option-{name}")),
            "{name} log holds {text}"
        );
    }
}

/// Runs `dokimasia doctor` whose probe holds a two-process tree, under a helper that sets or
/// clears the inherited "ignore Ctrl-C" flag (`flag`) and sends the console `events`. Checks
/// the helper's report lines, a bounded run, no surviving probe process and the envelope code.
#[cfg(windows)]
fn interrupt_doctor(name: &str, flag: &str, events: &str, report: &[&str]) {
    use std::os::windows::process::CommandExt;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let probe = common::probe_exe();
    let pidfile = scratch(name).join("tree.pids");
    let config = format!(
        "schema = 1\n[[toolchain]]\nname = \"slow\"\nprobe = [{:?}, \"tree\", {:?}, \"stay\"]\nmatches = \"x\"\n",
        probe.display().to_string(),
        pidfile.display().to_string(),
    );
    let bench = Bench::new(name, ".", &config);
    let json = bench.home.join("envelope.json");
    let started = Instant::now();
    // Its own hidden console: the events reach the helper and dokimasia, not this test.
    let output = Command::new(&probe)
        .args(["console-events", flag])
        .arg(&pidfile)
        .args(["2", events])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .arg("doctor")
        .current_dir(&bench.project)
        .env("DOKIMASIA_HOME", &bench.home)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    assert_eq!(lines, report, "{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the interrupt did not stop the probe: {:?}",
        started.elapsed()
    );
    let pids = common::read_pids(&pidfile);
    assert_eq!(pids.len(), 2, "probe root and grandchild recorded");
    assert_eq!(common::survivors(&pids), Vec::<u32>::new());
    let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(envelope["exit_code"], 130, "{envelope}");
}

#[cfg(windows)]
#[test]
fn ctrl_c_stops_doctor_kills_its_probe_tree_and_exits_130() {
    interrupt_doctor("ctrl-c-doctor", "clear", "c", &["130"]);
}

#[cfg(windows)]
#[test]
fn an_inherited_ignored_ctrl_c_does_not_interrupt_doctor() {
    interrupt_doctor("ctrl-c-ignored", "ignore", "c,break", &["alive", "130"]);
}

#[cfg(windows)]
#[test]
fn ctrl_break_interrupts_doctor_even_when_ctrl_c_is_ignored() {
    interrupt_doctor("ctrl-break-ignored", "ignore", "break", &["130"]);
}

#[test]
fn git_and_dokimasia_variables_never_reach_a_probe() {
    let probe = common::probe_exe().display().to_string();
    let config = format!(
        "schema = 1\n\
         [[toolchain]]\nname = \"git-dir\"\nprobe = [{probe:?}, \"env\", \"GIT_DIR\"]\nmatches = \"^<unset>$\"\n\
         [[toolchain]]\nname = \"home\"\nprobe = [{probe:?}, \"env\", \"DOKIMASIA_HOME\"]\nmatches = \"^<unset>$\"\n"
    );
    let bench = Bench::new("reserved-env", ".", &config);
    let json = bench.home.join("envelope.json");
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .arg("doctor")
        .current_dir(&bench.project)
        .env("DOKIMASIA_HOME", &bench.home)
        .env("GIT_DIR", bench.top.join("elsewhere.git"))
        .output()
        .unwrap();
    assert!(output.status.code().is_some());
    let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    for name in ["toolchain git-dir", "toolchain home"] {
        let check = check_named(&envelope, name);
        assert_eq!(check["ok"], true, "{check}");
    }
}

#[test]
fn a_relative_state_home_is_refused_before_anything_is_written() {
    let bench = Bench::new("relative-home", ".", CONFIG);
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .args(["lot", "freeze", "a", "a.txt"])
        .current_dir(&bench.project)
        .env("DOKIMASIA_HOME", "relative-home")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!bench.project.join("relative-home").exists());
}

#[test]
fn doctor_reports_invalid_configs_and_keeps_checking() {
    let bench = Bench::new("doctor-invalid", ".", "schema = 1\nbogus = 1\n");
    fs::write(
        bench.home.join("config.toml"),
        "[scratch]\ncreate = [\"t\"]\n",
    )
    .unwrap();
    let (code, envelope) = bench.run(&["doctor"]);
    assert_eq!(code, 2, "{envelope}");
    let config = check_named(&envelope, "config");
    assert_eq!(config["ok"], false);
    assert!(
        config["detail"]
            .as_str()
            .unwrap()
            .contains("dokimasia.toml")
    );
    let user = check_named(&envelope, "user config");
    assert_eq!(user["ok"], false);
    assert!(user["detail"].as_str().unwrap().contains("config.toml"));
    check_named(&envelope, "gh");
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
    assert_error_envelope(code, &envelope, "user config");
}
