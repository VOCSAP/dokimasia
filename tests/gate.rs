mod common;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};
use serde_json::{Value, json};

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

/// A gate section for the benches whose subject is not the steps.
fn one_step() -> String {
    format!("[gate]\nsteps = [{}]\n", step("ok", &["exit", "0"]))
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
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Ran {
        let json = self.home.with_file_name("envelope.json");
        fs::write(&json, "{\"stale\": true}").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(&json)
            .args(args)
            .current_dir(&self.repo)
            .env("DOKIMASIA_HOME", &self.home)
            .envs(env.iter().copied())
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

fn joined(step: String, group: &str) -> String {
    step.replace(" }", &format!(", parallel_group = \"{group}\" }}"))
}

fn member(name: &str, group: &str) -> String {
    joined(step(name, &["exit", "0"]), group)
}

#[cfg(windows)]
fn gate_of(steps: &[String]) -> String {
    format!("[gate]\nsteps = [{}]\n", steps.join(", "))
}

#[cfg(windows)]
#[test]
fn the_steps_of_a_group_run_at_once_and_the_next_waits_for_them_all() {
    let bench = Bench::new("together", "");
    let flag = |name: &str| bench.home.join(name).to_str().unwrap().to_string();
    let (left, right) = (flag("left"), flag("right"));
    let (left_done, right_done) = (flag("left.done"), flag("right.done"));
    bench.configure(&gate_of(&[
        joined(
            step(
                "left",
                &["meet", &left, &right, "write", &left_done, "done"],
            ),
            "g",
        ),
        joined(
            step(
                "right",
                &["meet", &right, &left, "linger", "500", &right_done],
            ),
            "g",
        ),
        step("next", &["require", &left_done, &right_done]),
    ]));

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(statuses(&ran)[3], ("next".into(), "pass".into()));
}

#[cfg(windows)]
#[test]
fn a_group_reports_in_plan_order_and_a_red_member_stops_nobody() {
    let bench = Bench::new("plan-order", "");
    let signed = bench.home.join("quick.pids");
    let signed = signed.to_str().unwrap();
    bench.configure(&gate_of(&[
        joined(step("slow", &["outlast", signed, "3"]), "g"),
        "{ name = \"ghost\", argv = [\"dokimasia-no-such-program\"], parallel_group = \"g\" }"
            .to_string(),
        joined(step("quick", &["sign", signed, "4"]), "g"),
        step("next", &["exit", "0"]),
    ]));

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 3, "{}", ran.envelope);
    let expected = [
        ("clone+overlay", "pass"),
        ("slow", "fail"),
        ("ghost", "fail"),
        ("quick", "fail"),
        ("next", "pass"),
    ]
    .map(|(name, status)| (name.to_string(), status.to_string()));
    assert_eq!(statuses(&ran), expected);
    let steps = &ran.envelope["result"]["steps"];
    assert_eq!(
        (&steps[1]["exit"], &steps[3]["exit"]),
        (&json!(3), &json!(4))
    );
    assert!(
        steps[2]["note"].as_str().unwrap().contains("not found"),
        "{steps}"
    );
    let logs = ran.envelope["result"]["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 2, "{logs:?}");
    for (log, slug) in logs.iter().zip(["step-slow-", "step-quick-"]) {
        assert!(log.as_str().unwrap().contains(slug), "{logs:?}");
    }
}

#[cfg(windows)]
#[test]
fn a_progress_that_cannot_be_recorded_stops_the_members_still_running() {
    let bench = Bench::new("group-state", "");
    let pidfile = bench.home.join("hang.pids");
    let pidfile = pidfile.to_str().unwrap();
    let (runs, marker) = (bench.home.join("runs"), bench.home.join("next-ran"));
    bench.configure(&gate_of(&[
        joined(step("hang", &["tree", pidfile, "stay"]), "g"),
        joined(
            step(
                "spoil",
                &[
                    "after",
                    pidfile,
                    "2",
                    "spoil-state",
                    runs.to_str().unwrap(),
                    "folder",
                ],
            ),
            "g",
        ),
        step("next", &["write", marker.to_str().unwrap(), "ran"]),
    ]));

    let started = Instant::now();
    let ran = bench.run(&["gate", "--no-lot"]);

    assert!(started.elapsed() < Duration::from_secs(30), "not stopped");
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "error");
    let reason = ran.envelope["reason"].as_str().unwrap();
    assert!(reason.contains("run state"), "{reason}");
    let steps = &ran.envelope["result"]["steps"];
    let note = steps[1]["note"].as_str().unwrap();
    assert!(note.contains("run state"), "{steps}");
    assert_eq!(statuses(&ran)[3], ("next".into(), "skipped".into()));
    assert!(!marker.exists(), "the next step ran");
}

#[cfg(windows)]
#[test]
fn each_member_of_a_group_gets_its_own_temp_dir() {
    let bench = Bench::new("group-temp", "");
    let printing = |name: &str, key: &str| joined(step(name, &["env", key]), "g");
    bench.configure(&gate_of(&[
        step("solo", &["env", "TEMP"]),
        printing("left", "TEMP"),
        printing("right", "TMPDIR"),
        printing("third", "TMP"),
        printing("kept", "TEMP").replace(" }", ", env = { TEMP = \"{work}/shared\" } }"),
    ]));

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let work = work_dir(&ran);
    let printed = |name: &str| PathBuf::from(work_log(&ran, &format!("step-{name}")).trim());
    assert_eq!(printed("solo"), work.join("tmp"));
    for name in ["left", "right", "third"] {
        let own = printed(name);
        assert_eq!(own.parent(), Some(work.join("tmp").as_path()), "{name}");
        let folder = own.file_name().unwrap().to_string_lossy();
        assert!(folder.starts_with(&format!("step-{name}-")), "{folder}");
        assert!(own.is_dir(), "{name}");
    }
    assert_eq!(
        canonical_text(&printed("kept")),
        canonical_text(&work.join("shared"))
    );
}

#[cfg(windows)]
fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect()
}

#[cfg(windows)]
#[test]
fn a_finished_member_is_shown_while_its_sisters_run() {
    let bench = Bench::new("group-progress", "");
    let flag = |name: &str| bench.home.join(name);
    let (probed, release) = (flag("probed"), flag("release"));
    let waiting = |name: &str| {
        joined(
            step(name, &["wait-file", release.to_str().unwrap(), "60"]),
            "g",
        )
    };
    let quick = joined(
        step(
            "quick",
            &["linger", "2100", flag("ended").to_str().unwrap()],
        ),
        "g",
    );
    bench.configure(&format!(
        "toolchain = [{{ name = \"tool\", probe = [{}, 'wait-file', '{}', '60'], matches = '^$' }}]\n{}",
        probe(),
        probed.display(),
        gate_of(&[waiting("slow"), quick, waiting("held"), step("next", &["exit", "0"])])
    ));
    let holder = Holder::over(&bench, &["gate", "--no-lot"], release.clone());

    let probing = status_while(&bench, &holder.run_id, "toolchain");
    assert_eq!(
        names(&probing.envelope["progress"]["current_steps"]),
        ["toolchain"]
    );
    fs::write(&probed, "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        let status = status_while(&bench, &holder.run_id, "slow");
        if has_line(&status, "PASS quick ") {
            break status;
        }
        assert!(Instant::now() < deadline, "{:?}", status.stdout);
        sleep(Duration::from_millis(50));
    };
    assert!(has_line(&status, "RUN held "), "{:?}", status.stdout);
    let progress = &status.envelope["progress"];
    assert_eq!(names(&progress["steps"]), ["clone+overlay", "quick"]);
    assert_eq!(names(&progress["current_steps"]), ["slow", "held"]);
    assert_eq!(progress["current"]["name"], "slow");
    // Taken at its own start, not when its sister ended.
    let elapsed = progress["current_steps"][0]["elapsed_s"].as_u64().unwrap();
    assert!(elapsed >= 2, "{progress}");

    assert_eq!(holder.release(), 0);
}

#[cfg(windows)]
#[test]
fn only_a_run_with_a_group_of_several_steps_records_a_list_of_running_steps() {
    let bench = Bench::new("group-list", "");
    let recorded = |config: &str| {
        bench.configure(config);
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 0, "{}", ran.envelope);
        let state = fs::read(bench.runs(&run_id(&ran), "state.json")).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["progress"].clone()
    };

    let grouped = recorded(&gate_of(&[member("left", "g"), member("right", "g")]));
    assert_eq!(grouped["current_steps"], json!([]), "{grouped}");
    assert_eq!(grouped["current"], Value::Null);
    assert_eq!(names(&grouped["steps"]), ["clone+overlay", "left", "right"]);

    let alone = recorded(&gate_of(&[member("left", "g"), member("right", "h")]));
    assert_eq!(alone.get("current_steps"), None, "{alone}");
}

#[cfg(windows)]
fn writes_in_temp(name: &str) -> String {
    joined(
        format!("{{ name = \"{name}\", argv = ['cmd', '/c', 'echo x>%TEMP%\\{name}.txt'] }}"),
        "g",
    )
}

#[cfg(windows)]
fn junction(link: &Path, target: &Path) {
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(made.status.success(), "mklink {}", link.display());
}

#[cfg(windows)]
#[test]
fn a_link_waiting_where_a_member_temp_goes_starts_no_member() {
    let bench = Bench::new("group-temp-planted", "");
    let target = scratch("group-temp-planted-target");
    let work = bench.home.parent().unwrap().join("adopted");
    let tmp = work.join("tmp");
    fs::create_dir_all(&tmp).unwrap();
    junction(
        &tmp.join(dokimasia::state::file_id(
            dokimasia::state::LogKind::Step,
            "right",
        )),
        &target,
    );
    bench.configure(&gate_of(&[writes_in_temp("left"), writes_in_temp("right")]));

    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);

    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert_eq!(
        statuses(&ran)[1..],
        [("left", "skipped"), ("right", "skipped")].map(|(a, b)| (a.to_string(), b.to_string()))
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "written outside");
}

#[cfg(windows)]
#[test]
fn a_temp_folder_an_install_turned_into_a_link_starts_no_member() {
    let bench = Bench::new("group-temp-moved", "");
    let target = scratch("group-temp-moved-target");
    bench.configure(&format!(
        "[workspace]\ninstall = [{{ name = \"move\", argv = ['cmd', '/c', 'rmdir {{work}}\\tmp && mklink /J {{work}}\\tmp {}'] }}]\n{}",
        target.display(),
        gate_of(&[writes_in_temp("left"), writes_in_temp("right")]),
    ));

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert_eq!(statuses(&ran)[1], ("move".into(), "pass".into()));
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "written outside");
}

/// `path` with one separator, for a path a config wrote with `/`.
#[cfg(windows)]
fn canonical_text(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\")
}

#[cfg(windows)]
#[test]
fn ctrl_c_stops_every_member_of_a_group_and_its_tree() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let bench = Bench::new("group-ctrl-c", "");
    let pidfile = bench.home.join("tree.pids");
    let tree = |name: &str| {
        joined(
            step(name, &["tree", pidfile.to_str().unwrap(), "stay"]),
            "g",
        )
    };
    bench.configure(&gate_of(&[
        tree("one"),
        tree("two"),
        step("after", &["exit", "0"]),
    ]));
    let json = bench.home.with_file_name("envelope.json");
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&pidfile)
        .args(["4", "c"])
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
    let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    let steps = envelope["result"]["steps"].as_array().unwrap();
    let ended: Vec<(&str, &str)> = steps[1..]
        .iter()
        .map(|s| (s["status"].as_str().unwrap(), s["note"].as_str().unwrap()))
        .collect();
    assert_eq!(
        ended,
        [
            ("fail", "interrupted"),
            ("fail", "interrupted"),
            ("skipped", "interrupted"),
        ]
    );

    let id = envelope["run_id"].as_str().unwrap();
    let recorded =
        |suffix| serde_json::from_slice::<Value>(&fs::read(bench.runs(id, suffix)).unwrap());
    let verdict = recorded("verdict.json").unwrap();
    assert_eq!(verdict, envelope);
    assert_eq!(verdict["exit_code"], 130);
    let schema = dokimasia::schema::schema_for("gate").unwrap();
    admission::check(&schema, &schema, &verdict).unwrap_or_else(|why| panic!("{why}"));
    assert!(bench.runs(id, "done").is_file());
    let state = recorded("state.json").unwrap();
    assert_eq!(state["run_id"], id);
    assert_eq!(state["cleanup"], verdict["cleanup"]);
    assert_eq!(state["progress"]["current_steps"], json!([]), "{state}");
    assert_eq!(state["progress"]["current"], Value::Null, "{state}");
    assert_eq!(state["progress"]["steps"], verdict["result"]["steps"]);

    let profile = memory::profile(&bench.home, &envelope);
    let plans: Vec<&Value> = profile["plans"].as_object().unwrap().values().collect();
    assert_eq!(plans.len(), 1, "{profile}");
    assert_eq!(plans[0]["complete"], Value::Null, "{profile}");
    assert_eq!(
        plans[0]["partial"]["incomplete"], "interrupted",
        "{profile}"
    );

    let pids = common::read_pids(&pidfile);
    assert_eq!(pids.len(), 4, "two roots and two grandchildren");
    assert_eq!(common::survivors(&pids), Vec::<u32>::new());
}

#[cfg(windows)]
#[test]
fn only_the_members_of_a_group_of_several_steps_are_marked() {
    let bench = Bench::new(
        "groups",
        &format!(
            "[gate]\nsteps = [{}, {}, {}, {}]\n",
            step("solo", &["exit", "0"]),
            member("left", "checks"),
            member("right", "checks"),
            member("lone", "alone")
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let groups: Vec<(&str, Option<&Value>)> = ran.envelope["result"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s.get("parallel_group")))
        .collect();
    let checks = json!("checks");
    assert_eq!(
        groups,
        [
            ("clone+overlay", None),
            ("solo", None),
            ("left", Some(&checks)),
            ("right", Some(&checks)),
            ("lone", None),
        ]
    );
}

#[test]
fn a_run_without_a_group_has_no_group_field_pending_or_ended() {
    let bench = Bench::new("plain-fields", "");
    let holder = Holder::start(&bench);
    let pending = status_while(&bench, &holder.run_id, "hold").envelope;
    let verdict = bench.runs(&holder.run_id, "verdict.json");
    assert_eq!(holder.release(), 0);
    let ended: Value = serde_json::from_slice(&fs::read(verdict).unwrap()).unwrap();

    assert!(pending["progress"]["current"].is_object(), "{pending}");
    assert_eq!(ended["result"]["steps"][1]["name"], "hold", "{ended}");
    for envelope in [pending, ended] {
        let text = envelope.to_string();
        for field in ["parallel_group", "current_steps"] {
            assert!(!text.contains(field), "{field}: {text}");
        }
    }
}

#[test]
fn a_bad_group_is_refused_before_admission() {
    let bench = Bench::new("bad-group", &one_step());
    let report = |name: &str| {
        member(name, "g").replace(
            "'exit', '0']",
            "'--json', '{work}/r.json'], report = \"ci-replay-json\"",
        )
    };
    for (steps, why) in [
        (
            [
                member("a", "g"),
                step("b", &["exit", "0"]),
                member("c", "g"),
            ]
            .join(", "),
            "resumes",
        ),
        ([report("a"), report("b")].join(", "), "same report"),
        (member("a", ""), "is empty"),
        (member("a", "a\\tb"), "control character"),
    ] {
        bench.configure(&format!("[gate]\nsteps = [{steps}]\n"));
        let ran = bench.run(&["gate", "--no-lot"]);

        assert_eq!(ran.code, 2, "{why}: {}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        assert!(!bench.home.join("gate.lock").exists(), "{why}");
        assert!(!bench.home.join("runs").exists(), "{why}");
    }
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
             [workspace]\ninstall = [{}]\n{}",
            probe(),
            step("deps", &["write", "{work}/installed", "x"]),
            one_step()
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

/// A gate that stays running until `release` exists.
struct Holder {
    child: Child,
    release: PathBuf,
    run_id: String,
    pid: u64,
}

impl Holder {
    /// Rewrites the source config so its only step waits for the release file, starts the
    /// gate and returns once it announced its run.
    fn start(bench: &Bench) -> Holder {
        let release = bench.repo.with_extension("release");
        bench.configure(&format!(
            "[gate]\nsteps = [{}]\n",
            step("hold", &["wait-file", release.to_str().unwrap(), "60"])
        ));
        Holder::over(bench, &["gate", "--no-lot"], release)
    }

    fn over(bench: &Bench, args: &[&str], release: PathBuf) -> Holder {
        #[allow(
            clippy::zombie_processes,
            reason = "Holder waits for it on release and on drop"
        )]
        let mut child = bench.spawn(args);
        // Byte by byte: a buffered read would swallow what follows the first line.
        let out = child.stdout.as_mut().unwrap();
        let mut marker = Vec::new();
        let mut byte = [0];
        while out.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            marker.push(byte[0]);
        }
        let marker = String::from_utf8_lossy(&marker).into_owned();
        let Some(run_id) = marker
            .strip_prefix("dokimasia gate: run ")
            .and_then(|rest| rest.split_once(" started"))
            .map(|(run_id, _)| run_id.to_string())
        else {
            let output = child.wait_with_output().unwrap();
            panic!(
                "the gate never started: {marker} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        let pid = u64::from(child.id());
        Holder {
            child,
            release,
            run_id,
            pid,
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
    let bench = Bench::new("wait-range", &one_step());
    let ran = bench.run(&["gate", "--no-lot", "--wait", "18446744073709551615"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
}

// Only Windows can refuse the rename of a file another process holds open.
#[cfg(windows)]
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

fn status_while(bench: &Bench, run_id: &str, name: &str) -> Ran {
    let wanted = format!("RUN {name} ");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = bench.run(&["gate", "status", run_id]);
        assert_eq!(status.code, 5, "{}", status.envelope);
        assert!(status.stdout.len() <= 20, "{:?}", status.stdout);
        if status.stdout.iter().any(|line| line.starts_with(&wanted)) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "{name:?} never shown as running: {:?}",
            status.stdout
        );
        sleep(Duration::from_millis(50));
    }
}

#[cfg(not(windows))]
#[test]
fn where_memory_is_not_counted_an_admitted_run_says_its_resources_are_unsupported() {
    fn unsupported(resources: &Value) {
        assert_eq!(resources["availability"], "unsupported", "{resources}");
        assert_eq!(resources["peak_memory_bytes"], Value::Null, "{resources}");
    }
    let bench = Bench::new("uncounted", "");
    let holder = Holder::start(&bench);
    let live = status_while(&bench, &holder.run_id, "hold");
    unsupported(&live.envelope["resources"]);
    let view = bench.run(&["gate", "status"]);
    let gate = &view.envelope["result"]["gates"][0];
    unsupported(&gate["resources"]);
    assert_eq!(gate["phase"], "hold", "{gate}");

    let run_id = holder.run_id.clone();
    assert_eq!(holder.release(), 0);
    let done = bench.run(&["gate", "status", &run_id]);
    assert_eq!(done.code, 0, "{}", done.envelope);
    unsupported(&done.envelope["resources"]);
    for ran in [&live, &done] {
        assert!(!has_line(ran, "committed memory"), "{:?}", ran.stdout);
    }
}

fn has_line(ran: &Ran, start: &str) -> bool {
    ran.stdout.iter().any(|line| line.starts_with(start))
}

#[test]
fn status_of_a_live_run_shows_finished_steps_the_running_one_and_the_budget() {
    let bench = Bench::new("status-progress", "");
    let probed = bench.home.join("probed");
    let release = bench.home.join("release");
    bench.configure(&format!(
        "toolchain = [{{ name = \"tool\", probe = [{}, 'wait-file', '{}', '60'], matches = '^$' }}]\n\
         [gate]\ntimeout_min = 10\nsteps = [{}, {}, {}]\n",
        probe(),
        probed.display(),
        step("quick", &["exit", "0"]),
        step("slow", &["wait-file", release.to_str().unwrap(), "60"]),
        step("after", &["exit", "0"]),
    ));
    let holder = Holder::over(&bench, &["gate", "--no-lot"], release);

    let probing = status_while(&bench, &holder.run_id, "toolchain");
    assert_eq!(probing.envelope["progress"]["budget_left_s"], 600);
    assert!(
        has_line(&probing, "PASS clone+overlay "),
        "{:?}",
        probing.stdout
    );

    // A reader holding the state open, as `gate status` does, must not stop the next write.
    let reader = fs::File::open(bench.runs(&holder.run_id, "state.json")).unwrap();
    fs::write(&probed, "").unwrap();
    status_while(&bench, &holder.run_id, "slow");
    drop(reader);
    sleep(Duration::from_millis(2100));
    let status = status_while(&bench, &holder.run_id, "slow");

    assert!(has_line(&status, "PASS quick "), "{:?}", status.stdout);
    assert!(has_line(&status, "budget 9m"), "{:?}", status.stdout);
    assert!(
        !status.stdout.iter().any(|line| line.contains("after")),
        "{:?}",
        status.stdout
    );
    assert_eq!(status.envelope["result"], Value::Null);
    let progress = &status.envelope["progress"];
    let finished: Vec<(&str, &str)> = progress["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s["status"].as_str().unwrap()))
        .collect();
    assert_eq!(finished, [("clone+overlay", "pass"), ("quick", "pass")]);
    assert!(progress["steps"][1]["duration_s"].is_f64(), "{progress}");
    assert_eq!(progress["current"]["name"], "slow");
    let elapsed = progress["current"]["elapsed_s"].as_u64().unwrap();
    assert!((2..60).contains(&elapsed), "{progress}");
    let left = progress["budget_left_s"].as_u64().unwrap();
    assert!((500..600).contains(&left), "{progress}");
    assert_eq!(holder.release(), 0);
}

#[test]
fn a_long_status_keeps_the_running_step_and_the_verdict_path() {
    let bench = Bench::new("status-long", "");
    let release = bench.home.join("release");
    let mut steps: Vec<String> = (0..24)
        .map(|n| step(&format!("s{n}"), &["exit", "0"]))
        .collect();
    steps.push(step(
        "slow",
        &["wait-file", release.to_str().unwrap(), "60"],
    ));
    bench.configure(&format!("[gate]\nsteps = [{}]\n", steps.join(", ")));
    let holder = Holder::over(&bench, &["gate", "--no-lot"], release);

    let status = status_while(&bench, &holder.run_id, "slow");

    assert_eq!(status.stdout.len(), 20, "{:?}", status.stdout);
    assert!(
        status.stdout[19].starts_with("verdict  "),
        "{:?}",
        status.stdout
    );
    assert!(
        status.stdout[18].starts_with("RUN slow "),
        "{:?}",
        status.stdout
    );
    assert!(has_line(&status, "... "), "{:?}", status.stdout);
    assert!(!has_line(&status, "budget "), "{:?}", status.stdout);
    let progress = &status.envelope["progress"];
    assert_eq!(progress["budget_left_s"], Value::Null);
    assert_eq!(progress["steps"].as_array().unwrap().len(), 25);
    assert_eq!(holder.release(), 0);
}

#[test]
fn a_progress_that_cannot_be_recorded_stops_the_gate_before_the_next_step() {
    let cases: &[(&str, bool)] = if cfg!(windows) {
        &[("readonly", true), ("folder", true), ("readonly", false)]
    } else {
        &[("folder", true)]
    };
    for &(how, followed) in cases {
        let bench = Bench::new(&format!("state-{how}-{followed}"), "");
        let marker = bench.home.join("next-ran");
        let runs = bench.home.join("runs");
        let mut steps = vec![step("spoil", &["spoil-state", runs.to_str().unwrap(), how])];
        if followed {
            steps.push(step("next", &["write", marker.to_str().unwrap(), "ran"]));
        }
        bench.configure(&format!("[gate]\nsteps = [{}]\n", steps.join(", ")));

        let ran = bench.run(&["gate", "--no-lot"]);

        assert_eq!(ran.code, 3, "{how}: {}", ran.envelope);
        assert_eq!(ran.envelope["verdict"], "error", "{how}");
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains("run state"), "{how}: {reason}");
        assert!(!marker.exists(), "{how}: the next step ran");
        if followed {
            assert_eq!(statuses(&ran)[2], ("next".into(), "skipped".into()));
        }
    }
}

#[test]
fn a_log_left_in_the_work_directory_is_kept_when_the_progress_then_fails() {
    let bench = Bench::new("state-kept-log", "");
    let runs = bench.home.join("runs");
    let runs = runs.to_str().unwrap();
    bench.configure(&format!(
        "[gate]\nsteps = [{}, {}]\n",
        step("occupy", &["occupy-log", runs, "occupy"]),
        step("spoil", &["spoil-state", runs, "folder"]),
    ));

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 3, "{}", ran.envelope);
    let warnings = ran.envelope["warnings"].to_string();
    assert!(warnings.contains("not copied"), "{warnings}");
    assert_eq!(
        ran.envelope["cleanup"]["status"], "kept",
        "{}",
        ran.envelope
    );
    // Panics when the work directory holds no log of the step.
    work_log(&ran, "step-occupy");
}

#[test]
fn status_names_the_reruns_on_the_base_as_the_running_step() {
    let bench = Bench::new("status-reruns", "");
    let flag = bench.home.join("hanging");
    bench.write(
        "t.txt",
        &format!(
            "contains a.txt omega\nwhen a.txt alpha hang {}\n",
            flag.display()
        ),
    );
    bench.commit();
    bench.write("a.txt", "gamma\n");
    let red = step("red", &["fake-test", "t.txt"]).replace(" }", ", rerun_on_base = true }");
    bench.configure(&format!(
        "[mirror]\nstamp_files = ['.tool-version']\n[gate]\nsteps = [{red}]\n"
    ));
    let mut holder = Holder::over(&bench, &["gate", "--files", "a.txt"], flag.clone());

    let status = status_while(&bench, &holder.run_id, "reruns");

    assert!(has_line(&status, "FAIL red "), "{:?}", status.stdout);
    // Killed while it starts a git, the gate would leave that child suspended for good.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !flag.is_file() {
        assert!(
            Instant::now() < deadline,
            "the rerun on the base never hung"
        );
        sleep(Duration::from_millis(20));
    }
    holder.child.kill().unwrap();
}

#[test]
fn status_of_a_live_run_without_recorded_progress_keeps_the_short_form() {
    let bench = Bench::new("status-old-state", "");
    let run_id = "20300101T000000-gate-abcd";
    fs::create_dir_all(bench.home.join("runs")).unwrap();
    let state = json!({
        "run_id": run_id,
        "kind": "gate",
        "pid": std::process::id(),
        "process_created": null,
        "started_at": "2030-01-01T00:00:00Z",
        "started_unix_s": 1_893_456_000u64,
        "project": { "root": "r", "id": "i", "config_md5": "m" },
        "work_dir": null,
    });
    fs::write(
        bench.runs(run_id, "state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();

    let status = bench.run(&["gate", "status", run_id]);

    assert_eq!(status.code, 5, "{}", status.envelope);
    assert_eq!(status.stdout.len(), 2, "{:?}", status.stdout);
    assert_eq!(
        status.stdout[0],
        format!(
            "dokimasia gate {run_id}  RUNNING  pid {} since 2030-01-01T00:00:00Z",
            std::process::id()
        )
    );
    assert!(status.stdout[1].starts_with("verdict  "));
    assert_eq!(status.envelope["result"], Value::Null);
    assert_eq!(status.envelope.get("progress"), None);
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
    let bench = Bench::new(
        "carry",
        &format!("{}carry_git_paths = [\"weights.json\"]\n", one_step()),
    );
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
    let json = bench.home.with_file_name("envelope.json");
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
    assert!(target.is_dir());
}

#[cfg(windows)]
#[test]
fn a_group_with_a_member_outside_the_clone_starts_none_of_its_members() {
    let bench = Bench::new("junction-group", "");
    let target = scratch("junction-group-target");
    let marker = bench.home.join("inside-ran");
    let inside = joined(
        step("inside", &["write", marker.to_str().unwrap(), "x"]),
        "g",
    );
    bench.configure(&format!(
        "[workspace]\ninstall = [{{ name = \"link\", argv = ['cmd', '/c', 'mklink', '/J', 'escape', '{}'] }}]\n\
         [gate]\nsteps = [{inside}, {{ name = \"outside\", argv = [{}, 'write', 'marker', 'x'], cwd = \"escape\", parallel_group = \"g\" }}]\n",
        target.display(),
        probe(),
    ));

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 4, "{}", ran.envelope);
    assert_eq!(
        statuses(&ran)[1..],
        [("link", "pass"), ("inside", "skipped"), ("outside", "fail")]
            .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    assert!(!marker.exists() && !target.join("marker").exists());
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
        let bench = Bench::new(&format!("adopt-link-{name}"), &one_step());
        let work = scratch(&format!("adopt-link-{name}-work"));
        let mut target = scratch(&format!("adopt-link-{name}-target"));
        if dangling {
            target.push("absent");
        }
        junction(&work.join(name), &target);
        let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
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
    let bench = Bench::new("metachar", &one_step());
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
    let bench = Bench::new("json-source", &one_step());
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
    let bench = Bench::new("home-source", &one_step());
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
    let json = bench.home.with_file_name("envelope.json");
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
             {{ name = \"long\", probe = [{p}, 'print', '500'], matches = '^x+$' }}]\n{gate}",
            p = probe(),
            gate = one_step()
        ),
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    let tools = &ran.envelope["result"]["toolchain"];
    assert_eq!(tools[0]["actual"], "ARG 61", "{tools}");
    assert_eq!(tools[1]["actual"].as_str().unwrap().len(), 200, "{tools}");
}

#[test]
fn clone_has_no_remote_back_to_the_source() {
    let bench = Bench::new("remote", &one_step());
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
    let bench = Bench::new("adopt-fail", &one_step());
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

#[test]
fn the_provider_starts_in_the_project_and_allocates_under_the_configured_root() {
    let bench = Bench::new(
        "provider-cwd",
        &format!("[gate]\nsteps = [{}]\n", step("ok", &["exit", "0"])),
    );
    let trash = scratch("provider-cwd-trash");
    let root = scratch("provider-cwd-parent").join("made-by-dokimasia");
    let (created, removed) = (trash.join("create.cwd"), trash.join("remove.cwd"));
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\nroot = '{root}'\ncreate = [{p}, 'scratch-create-cwd', '{{root}}', '{}']\n\
             remove = [{p}, 'scratch-remove-cwd', '{}', '{}']\n",
            created.display(),
            trash.display(),
            removed.display(),
            root = root.display(),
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
    let project = fs::canonicalize(&bench.repo).unwrap();
    for file in [&created, &removed] {
        let seen = fs::canonicalize(fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(seen, project, "{}", file.display());
    }
    assert!(root.is_dir());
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
    let mut bench = Bench::new("work-shared-git", &one_step());
    let work = in_linked_worktree(&mut bench).join("work");
    fs::create_dir_all(&work).unwrap();
    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
}

#[test]
fn provider_folder_inside_the_shared_git_dir_is_refused_and_left_empty() {
    let mut bench = Bench::new("provider-shared-git", &one_step());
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
    let bench = Bench::new("provider-inside", &one_step());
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
fn a_config_without_a_gate_step_is_refused_before_any_run_and_doctor_says_so() {
    let bench = Bench::new("no-step", "");
    let install = format!(
        "[workspace]\ninstall = [{}]\n",
        step("deps", &["exit", "0"])
    );
    for config in [
        "",
        "[gate]\nsteps = []\n",
        "[gate]\ncarry_git_paths = [\"weights.json\"]\n",
        install.as_str(),
    ] {
        bench.configure(config);
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 2, "{config:?}: {}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains("[gate].steps"), "{config:?}: {reason}");
        // The writer of the failure takes the admission transaction, so `admission` exists.
        for made in ["runs", "work", "gate.lock", "gate.lock.json"] {
            assert!(!bench.home.join(made).exists(), "{config:?}: {made}");
        }

        let doctor = bench.run(&["doctor"]);
        assert!(
            doctor
                .stdout
                .iter()
                .any(|l| l.starts_with("WARN gate ") && l.contains("[gate].steps")),
            "{config:?}: {:?}",
            doctor.stdout
        );
        assert_eq!(gate_check(&doctor).unwrap()["warn"], true, "{config:?}");
    }
    bench.configure(&one_step());
    let doctor = bench.run(&["doctor"]);
    assert_eq!(gate_check(&doctor), None);

    let bare = Bench::new("no-step-bare", "");
    let (code, _) = bare.bare(&["gate", "--no-lot"]);
    assert_eq!(code, 2);
    for made in ["runs", "work", "gate.lock", "gate.lock.json", "admission"] {
        assert!(!bare.home.join(made).exists(), "{made}");
    }
}

fn gate_check(doctor: &Ran) -> Option<&Value> {
    let checks = doctor.envelope["result"]["checks"].as_array().unwrap();
    checks.iter().find(|c| c["name"] == "gate")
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
    let bench = Bench::new("usage", &one_step());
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

const GROUPED: &str = include_str!("fixtures/ci-replay/order-grouped.expected.json");
const P2: &str = "tests/p2.test.ts";

/// A result document with one red leaf holding `failures`, as `(file, name)`. A `pass` one
/// has a green leaf and no failure.
fn document(verdict: &str, complete: bool, failures: &[(Option<&str>, &str)]) -> String {
    let status = if verdict == "pass" { "pass" } else { "fail" };
    let failures: Vec<Value> = failures
        .iter()
        .map(|(file, name)| {
            json!({ "step": "job/bin/0", "file": file, "name": name, "error_lines": ["error: x"] })
        })
        .collect();
    let leaf = json!({ "id": "job/bin/0", "name": "bin 0", "status": status,
        "logs": [], "substeps": [] });
    json!({ "schema_version": 1, "verdict": verdict, "complete": complete,
        "steps": [{ "id": "job", "name": "job", "status": status, "logs": [], "substeps": [leaf] }],
        "failures": failures })
    .to_string()
}

fn replay_step(exit: &str, doc: &str, more: &[&str]) -> String {
    let mut args = vec!["replay", exit, doc, "--json", "{work}/result.json"];
    args.extend(more);
    step("replay", &args).replace(" }", ", report = \"ci-replay-json\" }")
}

fn replay_config(steps: &[String]) -> String {
    format!(
        "[mirror]\nstamp_files = ['deps.lock']\n\
         [gate]\nrerun_argv = [{}, 'bun-like', '{{files}}']\nsteps = [{}]\n",
        probe(),
        steps.join(", ")
    )
}

impl Bench {
    /// A bench whose base also holds the result document `doc.json`, `deps.lock` and `files`.
    fn replay(name: &str, config: &str, doc: &str, files: &[(&str, &str)]) -> Bench {
        let bench = Bench::new(name, config);
        bench.write("doc.json", doc);
        bench.write("deps.lock", "one\n");
        for (path, content) in files {
            bench.write(path, content);
        }
        bench.commit();
        bench
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn commit(&self) {
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", "more"]);
    }

    /// Everything git sees in the source, ignored files included.
    fn everything(&self) -> (String, Vec<u8>) {
        let args = [
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignored",
        ];
        let status = git(&self.repo, &args);
        let index = fs::read(self.repo.join(".git").join("index")).unwrap();
        (status, index)
    }
}

/// One replay step exiting 1 over one failure of `name`; `body` is the failing test file at
/// the base.
fn failing_p2(bench_name: &str, name: &str, body: &str) -> Bench {
    Bench::replay(
        bench_name,
        &replay_config(&[replay_step("1", "doc.json", &[])]),
        &document("fail", true, &[(Some(P2), name)]),
        &[(P2, body)],
    )
}

fn failure(ran: &Ran, at: usize) -> (String, String, String) {
    let f = &ran.envelope["result"]["failures"][at];
    let word = |key: &str| f[key].as_str().unwrap_or("-").to_string();
    (word("isolated"), word("on_base"), word("class"))
}

fn expected(isolated: &str, on_base: &str, class: &str) -> (String, String, String) {
    (isolated.into(), on_base.into(), class.into())
}

fn baseline(ran: &Ran) -> &Value {
    &ran.envelope["result"]["baseline"]
}

fn reasons(ran: &Ran) -> String {
    baseline(ran)["reasons"].to_string()
}

#[test]
fn a_run_without_failures_blames_exit_codes_only_when_no_step_published_a_document() {
    let bench = Bench::replay(
        "green-document",
        &replay_config(&[replay_step("0", "doc.json", &[])]),
        &document("pass", true, &[]),
        &[],
    );
    let read = bench.run(&["gate", "--no-lot"]);
    assert_eq!(read.code, 0, "{}", read.envelope);
    assert_eq!(
        read.envelope["result"]["steps"][1]["note"],
        "1 substeps, 0 red"
    );
    assert_eq!(baseline(&read)["comparison_valid"], false);
    assert_eq!(baseline(&read)["reasons"], json!(["no failure to compare"]));

    bench.configure(&format!(
        "[gate]\nsteps = [{}]\n",
        step("plain", &["exit", "0"])
    ));
    let unread = bench.run(&["gate", "--no-lot"]);
    assert_eq!(unread.code, 0, "{}", unread.envelope);
    assert_eq!(
        baseline(&unread)["reasons"],
        json!(["step verdicts come from exit codes: no failure to compare"])
    );
}

#[test]
fn a_replay_document_that_passes_without_any_step_fails_the_step() {
    let empty = json!({ "schema_version": 1, "verdict": "pass", "complete": true,
        "steps": [], "failures": [] })
    .to_string();
    let bench = Bench::replay(
        "empty-document",
        &replay_config(&[replay_step("0", "doc.json", &[])]),
        &empty,
        &[],
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "red");
    assert_eq!(statuses(&ran)[1], ("replay".into(), "fail".into()));
    assert_eq!(ran.envelope["result"]["steps"][1]["note"], "no substeps");
    assert!(
        ran.stdout
            .iter()
            .any(|l| l.starts_with("FAIL replay") && l.ends_with("  no substeps")),
        "{:?}",
        ran.stdout
    );
}

#[test]
fn a_red_step_without_a_document_is_not_hidden_by_a_green_one() {
    let steps = [
        replay_step("0", "doc.json", &[]),
        step("plain", &["exit", "1"]),
    ];
    let bench = Bench::replay(
        "mixed-document",
        &replay_config(&steps),
        &document("pass", true, &[]),
        &[],
    );
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(baseline(&ran)["comparison_valid"], false);
    assert_eq!(
        baseline(&ran)["reasons"],
        json!([
            "no reported test failure to compare; another step verdict comes from its exit code"
        ])
    );
}

#[test]
fn a_test_red_in_a_group_and_green_alone_is_unknown_and_never_compared() {
    let steps = [
        replay_step("1", "doc.json", &[]),
        step("mark", &["write", "marker.txt", "kept"]),
    ];
    let bench = Bench::replay(
        "alone",
        &replay_config(&steps),
        GROUPED,
        &[(P2, "// pass expects a clean global\n")],
    );
    let ran = bench.run_env(&["gate", "--no-lot"], &[("CLAUDECODE", "1")]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let f = &ran.envelope["result"]["failures"][0];
    assert_eq!(f["step"], "replay", "{}", ran.envelope);
    assert_eq!(f["file"], P2);
    assert_eq!(f["name"], "expects a clean global");
    assert_eq!(f["error_lines"][1], "Received: 1");
    assert_eq!(f["observation"], "passes-alone");
    assert_eq!(
        failure(&ran, 0),
        expected("passes", "not-checked", "unknown")
    );
    assert_eq!(baseline(&ran)["unknown"], 1);
    assert_eq!(baseline(&ran)["not_checked"], 0);
    assert_eq!(baseline(&ran)["comparison_valid"], false);
    let note = &ran.envelope["result"]["steps"][1]["note"];
    assert_eq!(note, "3 substeps, 1 red");
    // A switch to the base would have removed the untracked file.
    assert!(work_dir(&ran).join("repo").join("marker.txt").is_file());
}

#[cfg(windows)]
#[test]
fn no_red_of_a_run_with_a_concurrent_wave_is_attributed() {
    const RED_EVERYWHERE: &str = "tests/red.test.ts";
    let replay = |name: &str, document: &str| {
        replay_step("1", "doc.json", &[])
            .replace("name = \"replay\"", &format!("name = \"{name}\""))
            .replace("result.json", document)
    };
    let steps = |other_group: &str| {
        [
            joined(replay("together", "one.json"), "g"),
            joined(
                step("writer", &["write", "marker.txt", "kept"]),
                other_group,
            ),
            replay("after", "two.json"),
            step("check", &["bun-like", RED_EVERYWHERE]).replace(" }", ", rerun_on_base = true }"),
        ]
    };
    let bench = Bench::replay(
        "group-unattributed",
        &replay_config(&steps("g")),
        &document("fail", true, &[(Some(P2), "t")]),
        &[(P2, "// pass t\n"), (RED_EVERYWHERE, "// fail t\n")],
    );
    bench.write(P2, "// fail t\n");

    let ran = bench.run(&["gate", "--files", P2]);

    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let unattributed = expected("not-run", "not-checked", "unknown");
    assert_eq!(failure(&ran, 0), unattributed, "{}", ran.envelope);
    assert_eq!(failure(&ran, 1), unattributed, "{}", ran.envelope);
    let baseline = baseline(&ran);
    assert_eq!(baseline["unknown"], 2);
    assert_eq!(baseline["not_checked"], 2);
    assert_eq!(baseline["regressions"], 0);
    assert_eq!(baseline["comparison_valid"], false);
    assert!(reasons(&ran).contains("at the same time"), "{baseline}");
    assert!(!note(&ran, 4).contains("base"), "{}", ran.envelope);
    let failed = ["clone+overlay", "together", "writer", "after", "check"]
        .into_iter()
        .zip(["pass", "fail", "pass", "fail", "fail"])
        .map(|(name, status)| (name.to_string(), status.to_string()))
        .collect::<Vec<_>>();
    assert_eq!(statuses(&ran), failed);
    // A switch to the base would have removed the untracked file.
    assert!(work_dir(&ran).join("repo").join("marker.txt").is_file());

    // The same steps one at a time are compared with the base.
    bench.configure(&replay_config(&steps("h")));
    let ran = bench.run(&["gate", "--files", P2]);
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "green", "regression"),
        "{}",
        ran.envelope
    );
    assert!(
        note(&ran, 4).contains("red on base too"),
        "{}",
        ran.envelope
    );
}

#[cfg(windows)]
#[test]
fn a_red_left_by_a_sister_in_a_shared_file_is_not_called_a_regression() {
    let replay = |name: &str, document: &str| {
        replay_step("1", "doc.json", &[])
            .replace("name = \"replay\"", &format!("name = \"{name}\""))
            .replace("result.json", document)
    };
    // The sister breaks the test file in the clone: rerun there it fails, and on the base,
    // which restores the file, it passes.
    let bench = Bench::replay(
        "shared-file",
        &replay_config(&[
            joined(replay("together", "one.json"), "g"),
            joined(step("clobber", &["write", P2, "// fail t"]), "g"),
            replay("after", "two.json"),
        ]),
        &document("fail", true, &[(Some(P2), "t")]),
        &[(P2, "// pass t\n")],
    );

    let ran = bench.run(&["gate", "--no-lot"]);

    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let unattributed = expected("not-run", "not-checked", "unknown");
    assert_eq!(failure(&ran, 0), unattributed, "{}", ran.envelope);
    assert_eq!(failure(&ran, 1), unattributed, "{}", ran.envelope);
    assert_eq!(baseline(&ran)["regressions"], 0);
    assert!(
        reasons(&ran).contains("at the same time"),
        "{}",
        reasons(&ran)
    );
}

#[cfg(windows)]
#[test]
fn a_replay_member_is_never_shown_passed_before_its_document_decides_it() {
    let bench = Bench::replay("group-early-report", "", &document("fail", true, &[]), &[]);
    let release = bench.home.join("release");
    bench.configure(&replay_config(&[
        joined(replay_step("0", "doc.json", &[]), "g"),
        joined(
            step("slow", &["wait-file", release.to_str().unwrap(), "60"]),
            "g",
        ),
    ]));
    let holder = Holder::over(&bench, &["gate", "--no-lot"], release.clone());

    let deadline = Instant::now() + Duration::from_secs(30);
    let ended = loop {
        let status = status_while(&bench, &holder.run_id, "slow");
        assert!(!has_line(&status, "PASS replay "), "{:?}", status.stdout);
        let progress = &status.envelope["progress"];
        let listed = progress["steps"].as_array().unwrap();
        let replay = listed.iter().find(|s| s["name"] == "replay");
        if let Some(replay) = replay {
            assert_eq!(replay["status"], "fail", "{progress}");
            break status;
        }
        assert!(Instant::now() < deadline, "{progress}");
        sleep(Duration::from_millis(20));
    };
    assert!(has_line(&ended, "FAIL replay "), "{:?}", ended.stdout);
    assert_eq!(
        names(&ended.envelope["progress"]["current_steps"]),
        ["slow"]
    );
    assert_eq!(holder.release(), 1);
}

#[cfg(windows)]
#[test]
fn a_status_of_a_wide_group_counts_the_steps_it_cannot_show() {
    let bench = Bench::new("group-wide", "");
    let release = bench.home.join("release");
    let steps: Vec<String> = (0..22)
        .map(|n| {
            let args = ["wait-file", release.to_str().unwrap(), "60"];
            joined(step(&format!("m{n}"), &args), "g")
        })
        .collect();
    bench.configure(&gate_of(&steps));
    let holder = Holder::over(&bench, &["gate", "--no-lot"], release.clone());

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        let status = status_while(&bench, &holder.run_id, "m0");
        let running = status.envelope["progress"]["current_steps"].as_array();
        if running.unwrap().len() == steps.len() {
            break status;
        }
        assert!(Instant::now() < deadline, "{}", status.envelope);
        sleep(Duration::from_millis(50));
    };

    assert_eq!(status.stdout.len(), 20, "{:?}", status.stdout);
    let shown = status.stdout.iter().filter(|l| l.starts_with("RUN "));
    assert_eq!(shown.count(), 15, "{:?}", status.stdout);
    assert!(
        has_line(&status, "... 7 more running"),
        "{:?}",
        status.stdout
    );
    assert!(status.stdout[19].starts_with("verdict  "));
    let schema = dokimasia::schema::schema_for("gate").unwrap();
    admission::check(&schema, &schema, &status.envelope).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(holder.release(), 0);
}

#[test]
fn a_failure_that_the_base_does_not_have_is_a_regression() {
    let bench = failing_p2("regression", "t", "// pass t\n");
    bench.write(P2, "// fail t\n");
    let before = bench.everything();
    let ran = bench.run(&["gate", "--files", P2]);
    assert_eq!(before, bench.everything(), "the source checkout changed");
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(failure(&ran, 0), expected("fails", "green", "regression"));
    assert_eq!(baseline(&ran)["regressions"], 1);
    assert_eq!(baseline(&ran)["comparison_valid"], true, "{}", ran.envelope);
    let text = ran.stdout.join("\n");
    assert!(
        text.contains("failures 1 = 1 regression, 0 pre-existing, 0 unknown"),
        "{text}"
    );
    assert!(text.contains(&format!("REGRESSION {P2} > t")), "{text}");
    assert!(ran.stdout.len() <= 20, "{text}");
}

#[test]
fn a_failure_red_on_the_base_too_is_pre_existing() {
    let bench = failing_p2("preexisting", "t", "// fail t\n");
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(failure(&ran, 0), expected("fails", "red", "pre-existing"));
    assert_eq!(baseline(&ran)["pre_existing"], 1);
    assert_eq!(baseline(&ran)["comparison_valid"], true, "{}", ran.envelope);
}

#[test]
fn a_test_the_base_does_not_have_is_unknown() {
    let bench = failing_p2("absent-on-base", "t", "// pass other\n");
    bench.write(P2, "// pass other\n// fail t\n");
    let ran = bench.run(&["gate", "--files", P2]);
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "not-checked", "unknown")
    );
    assert_eq!(
        baseline(&ran)["comparison_valid"],
        false,
        "{}",
        ran.envelope
    );
}

#[test]
fn a_lot_that_changes_dependencies_is_not_compared() {
    let bench = failing_p2("deps", "t", "// pass t\n");
    bench.write(P2, "// fail t\n");
    bench.write("deps.lock", "two\n");
    let ran = bench.run(&["gate", "--files", P2, "deps.lock"]);
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "not-checked", "unknown")
    );
    assert_eq!(baseline(&ran)["deps_from_lot"], true, "{}", ran.envelope);
    assert_eq!(baseline(&ran)["comparison_valid"], false);
    assert!(reasons(&ran).contains("deps.lock"), "{}", reasons(&ran));
}

#[test]
fn a_changed_toolchain_pin_or_no_declared_stamp_file_blocks_the_comparison() {
    let bench = failing_p2("pin", "t", "// fail t\n");
    let config = replay_config(&[replay_step("1", "doc.json", &[])]);
    bench.configure(&format!(
        "toolchain = [{{ name = \"tool\", probe = [{}, 'env', 'TOOL_V'], equals_file = '.tool-version' }}]\n\
         [env]\nset = {{ TOOL_V = \"3.0\" }}\n{config}",
        probe()
    ));
    bench.write(".tool-version", "3.0\n");
    let ran = bench.run(&["gate", "--files", ".tool-version"]);
    assert_eq!(baseline(&ran)["deps_from_lot"], true, "{}", ran.envelope);
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "not-checked", "unknown")
    );

    bench.write(".tool-version", "2.0\n");
    bench.configure(&config.replace("[mirror]\nstamp_files = ['deps.lock']\n", ""));
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(
        baseline(&ran)["comparison_valid"],
        false,
        "{}",
        ran.envelope
    );
    assert!(reasons(&ran).contains("stamp_files"), "{}", reasons(&ran));
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "not-checked", "unknown")
    );
}

#[test]
fn a_failure_that_cannot_be_rerun_alone_is_listed_as_not_run() {
    let not_run = expected("not-run", "not-checked", "unknown");
    let none = failing_p2("none", "t", "// fail t\n");
    let ran = none.run(&["gate", "--no-lot", "--baseline", "none"]);
    assert_eq!(failure(&ran, 0), not_run, "{}", ran.envelope);
    assert_eq!(baseline(&ran)["not_checked"], 1);

    let docker = Bench::replay(
        "docker",
        &replay_config(&[replay_step("1", "doc.json", &["--docker"])]),
        &document("fail", true, &[(Some(P2), "t")]),
        &[(P2, "// pass t\n")],
    );
    let ran = docker.run(&["gate", "--no-lot"]);
    assert_eq!(failure(&ran, 0), not_run, "{}", ran.envelope);

    let failures = [
        (None, "no file"),
        (Some("tests/gone.test.ts"), "gone"),
        (Some(P2), "twin"),
        (Some(P2), "twin"),
    ];
    let odd = Bench::replay(
        "odd",
        &replay_config(&[replay_step("1", "doc.json", &[])]),
        &document("fail", true, &failures),
        &[(P2, "// pass twin\n")],
    );
    let ran = odd.run(&["gate", "--no-lot"]);
    for at in 0..failures.len() {
        assert_eq!(failure(&ran, at), not_run, "{}", ran.envelope);
    }
    assert_eq!(baseline(&ran)["unknown"], 4);
    assert_eq!(baseline(&ran)["not_checked"], 4);

    let bare = failing_p2("no-rerun-argv", "t", "// fail t\n");
    let argv = format!("rerun_argv = [{}, 'bun-like', '{{files}}']\n", probe());
    bare.configure(&replay_config(&[replay_step("1", "doc.json", &[])]).replace(&argv, ""));
    let ran = bare.run(&["gate", "--no-lot"]);
    assert_eq!(failure(&ran, 0), not_run, "{}", ran.envelope);
    assert!(reasons(&ran).contains("rerun_argv"), "{}", reasons(&ran));
}

#[test]
fn the_exit_code_and_the_document_decide_the_step() {
    let one: &[(Option<&str>, &str)] = &[(Some(P2), "t")];
    let red = document("fail", true, one);
    let later = red.replace("\"schema_version\":1", "\"schema_version\":2");
    let interrupted = document("interrupted", false, one);
    let pass = document("pass", true, &[]);
    let contradicts_0 = "producer exit 0 contradicts document verdict";
    let contradicts_1 = "producer exit 1 contradicts document verdict";
    // exit, document, step status, listed failures, what is said
    let cases: [(&str, Option<String>, &str, usize, &str); 10] = [
        ("0", Some(pass.clone()), "pass", 0, "1 substeps, 0 red"),
        ("0", Some(red.clone()), "fail", 1, contradicts_0),
        ("0", Some(interrupted.clone()), "fail", 1, contradicts_0),
        ("0", None, "pass", 0, "result document"),
        ("1", Some(pass), "fail", 0, contradicts_1),
        ("1", None, "fail", 0, "result document"),
        ("1", Some(later), "fail", 0, "schema_version 2"),
        (
            "1",
            Some(document("fail", false, one)),
            "fail",
            1,
            "incomplete",
        ),
        ("2", Some(red), "fail", 0, ""),
        ("130", Some(interrupted), "fail", 1, "incomplete"),
    ];
    for (at, (exit, doc, status, listed, said)) in cases.into_iter().enumerate() {
        let file = if doc.is_some() { "doc.json" } else { "-" };
        let bench = Bench::replay(
            &format!("case{at}"),
            &replay_config(&[replay_step(exit, file, &[])]),
            doc.as_deref().unwrap_or_default(),
            &[(P2, "// fail t\n")],
        );
        let ran = bench.run(&["gate", "--no-lot"]);
        let e = &ran.envelope;
        assert_eq!(e["result"]["steps"][1]["status"], status, "case {at}: {e}");
        assert_eq!(ran.code, i32::from(status == "fail"), "case {at}: {e}");
        let failures = e["result"]["failures"].as_array().unwrap();
        assert_eq!(failures.len(), listed, "case {at}: {e}");
        for f in 0..listed {
            let not_run = expected("not-run", "not-checked", "unknown");
            assert_eq!(failure(&ran, f), not_run, "case {at}: {e}");
        }
        let heard = format!(
            "{} {} {}",
            e["result"]["steps"][1]["note"], e["warnings"], e["result"]["baseline"]["reasons"]
        );
        assert!(heard.contains(said), "case {at}: {heard}");
    }
}

#[test]
fn a_step_that_leaves_the_clone_keeps_the_failures_already_read() {
    let outside = scratch("escape-target").to_string_lossy().into_owned();
    let escape = step("escape", &["cwd"]).replace(" }", ", cwd = \"out\" }");
    let config = replay_config(&[
        replay_step("1", "doc.json", &[]),
        step("junction", &["link", "out", &outside]),
        escape,
    ]);
    let doc = document("fail", true, &[(Some(P2), "t")]);
    let bench = Bench::replay("escape", &config, &doc, &[(P2, "// fail t\n")]);
    let ran = bench.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 4, "{}", ran.envelope);
    let not_run = expected("not-run", "not-checked", "unknown");
    assert_eq!(failure(&ran, 0), not_run, "{}", ran.envelope);
    assert!(reasons(&ran).contains("left"), "{}", reasons(&ran));
}

#[test]
fn a_document_left_in_an_adopted_work_directory_is_never_read() {
    let bench = Bench::replay(
        "stale",
        &replay_config(&[replay_step("1", "-", &[])]),
        "",
        &[(P2, "// fail t\n")],
    );
    let work = bench.home.parent().unwrap().join("adopted");
    fs::create_dir_all(&work).unwrap();
    let stale = document("fail", true, &[(Some(P2), "t")]);
    fs::write(work.join("result.json"), stale).unwrap();
    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.envelope["result"]["failures"], json!([]));
    let warnings = ran.envelope["warnings"].to_string();
    assert!(warnings.contains("already existed"), "{warnings}");
}

#[test]
fn a_replay_step_the_gate_could_not_read_or_rerun_is_refused_before_the_run() {
    let no_path = step("replay", &["exit", "0"]).replace(" }", ", report = \"ci-replay-json\" }");
    let outside = replay_step("0", "-", &[]).replace("{work}/result.json", "result.json");
    let no_placeholder = replay_config(&[replay_step("0", "-", &[])]).replace("'{files}'", "'all'");
    let cases = [
        (replay_config(&[no_path]), "--json"),
        (replay_config(&[outside]), "{work}"),
        (no_placeholder, "{files}"),
    ];
    for (at, (config, said)) in cases.iter().enumerate() {
        let bench = Bench::new(&format!("refused{at}"), config);
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 2, "{}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains(said), "{reason}");
        assert!(!bench.home.join("runs").exists());
    }
}

#[test]
fn a_document_reached_through_a_link_attributes_nothing() {
    let outside = scratch("document-outside").to_string_lossy().into_owned();
    let cases = [
        (
            "link-out",
            replay_step("1", "doc.json", &["file", &outside]),
        ),
        (
            "link-within",
            replay_step("1", "doc.json", &["file", "{work}/held"]),
        ),
        (
            "folder-out",
            replay_step("1", "doc.json", &["folder", &outside])
                .replace("{work}/result.json", "{work}/out/result.json"),
        ),
    ];
    for (name, step) in cases {
        let bench = Bench::replay(
            name,
            &replay_config(&[step]),
            &document("fail", true, &[(Some(P2), "t")]),
            &[(P2, "// fail t\n")],
        );
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(
            ran.envelope["result"]["steps"][1]["exit"], 1,
            "{name}: {}",
            ran.envelope
        );
        assert_eq!(ran.envelope["result"]["failures"], json!([]), "{name}");
        let warnings = ran.envelope["warnings"].to_string();
        assert!(
            warnings.contains("not a regular file of the work directory"),
            "{name}: {warnings}"
        );
    }
}

#[test]
fn the_logs_of_red_leaves_are_kept_with_the_run() {
    let mut doc: Value = serde_json::from_str(&document("fail", true, &[])).unwrap();
    doc["steps"][0]["substeps"][0]["logs"] =
        json!(["{dir}/leaf.stderr.log", "{dir}/../outside.log"]);
    let doc = doc.to_string();
    let bench = Bench::replay(
        "leaf-logs",
        &replay_config(&[replay_step("1", "doc.json", &[])]),
        &doc,
        &[],
    );
    let work = bench.home.parent().unwrap().join("work");
    fs::create_dir_all(&work).unwrap();
    fs::write(
        bench.home.parent().unwrap().join("outside.log"),
        "private\n",
    )
    .unwrap();
    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
    let kept: Vec<String> = ran.envelope["result"]["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| fs::read_to_string(l.as_str().unwrap()).unwrap())
        .collect();
    assert!(
        kept.iter().any(|k| k == "reporter of the leaf\n"),
        "{kept:?}"
    );
    assert_eq!(kept.len(), 2, "the step log and the leaf log: {kept:?}");
}

#[test]
fn the_leaf_logs_of_a_run_are_copied_up_to_128_mib_across_its_steps() {
    let listing = |logs: &[&str]| {
        let mut doc: Value = serde_json::from_str(&document("fail", true, &[])).unwrap();
        doc["steps"][0]["substeps"][0]["logs"] = json!(logs);
        doc.to_string()
    };
    let full = "{dir}/full.log";
    let again = replay_step("1", "more.json", &[])
        .replace("name = \"replay\"", "name = \"again\"")
        .replace("{work}/result.json", "{work}/more-result.json");
    let config = replay_config(&[replay_step("1", "doc.json", &[]), again]);
    let bench = Bench::replay("log-total", &config, &listing(&[full, full]), &[]);
    bench.write("more.json", &listing(&[full, full, "{dir}/one.log"]));
    bench.commit();
    let work = bench.home.parent().unwrap().join("work");
    fs::create_dir_all(&work).unwrap();
    for (name, length) in [("full.log", 32 * 1024 * 1024), ("one.log", 1)] {
        let file = fs::File::create(work.join(name)).unwrap();
        file.set_len(length).unwrap();
    }
    let ran = bench.run(&["gate", "--no-lot", "--work", work.to_str().unwrap()]);
    // Four logs of 32 MiB fill the run to the byte; one byte more is left where it is.
    let copied: Vec<u64> = ran.envelope["result"]["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| fs::metadata(l.as_str().unwrap()).unwrap().len())
        .collect();
    let whole = copied.iter().filter(|&&l| l == 32 * 1024 * 1024).count();
    assert_eq!(whole, 4, "{copied:?} {}", ran.envelope);
    assert!(!copied.contains(&1), "{copied:?}");
    let warnings = ran.envelope["warnings"].to_string();
    assert!(warnings.contains("one.log"), "{warnings}");
}

/// An exit-code step running the test file, rerun on the base when red.
fn checked_step() -> String {
    step("check", &["bun-like", P2]).replace(" }", ", rerun_on_base = true }")
}

fn note(ran: &Ran, step: usize) -> String {
    ran.envelope["result"]["steps"][step]["note"].to_string()
}

#[test]
fn a_red_exit_code_step_says_when_the_base_is_red_too() {
    let config = replay_config(&[checked_step()]);
    let red = Bench::replay("base-red", &config, "", &[(P2, "// fail t\n")]);
    let ran = red.run(&["gate", "--no-lot"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert!(
        note(&ran, 1).contains("red on base too"),
        "{}",
        ran.envelope
    );
    // A step rerun says nothing about a test.
    assert_eq!(baseline(&ran)["comparison_valid"], false);
    assert_eq!(ran.envelope["result"]["failures"], json!([]));
    assert_eq!(baseline(&ran)["pre_existing"], 0);
    let text = ran.stdout.join("\n");
    assert!(text.contains("red on base too"), "{text}");

    let green = Bench::replay("base-green", &config, "", &[(P2, "// pass t\n")]);
    green.write(P2, "// fail t\n");
    let ran = green.run(&["gate", "--files", P2]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert!(!note(&ran, 1).contains("base"), "{}", ran.envelope);
    assert_eq!(
        baseline(&ran)["comparison_valid"],
        false,
        "{}",
        ran.envelope
    );
}

#[test]
fn a_red_step_is_not_rerun_on_a_base_it_cannot_be_compared_with() {
    let config = replay_config(&[checked_step()]);
    let bench = Bench::replay("base-deps", &config, "", &[(P2, "// fail t\n")]);
    let ran = bench.run(&["gate", "--no-lot", "--baseline", "none"]);
    assert!(!note(&ran, 1).contains("base"), "{}", ran.envelope);
    assert_eq!(baseline(&ran)["comparison_valid"], false);

    bench.write("deps.lock", "two\n");
    let ran = bench.run(&["gate", "--files", "deps.lock"]);
    assert!(!note(&ran, 1).contains("base"), "{}", ran.envelope);
    assert!(reasons(&ran).contains("deps.lock"), "{}", reasons(&ran));
}

#[test]
fn no_rerun_runs_under_agent() {
    no_rerun_runs_under("AGENT");
}

#[test]
fn no_rerun_runs_under_repl_id() {
    no_rerun_runs_under("REPL_ID");
}

#[test]
fn no_rerun_runs_under_claudecode() {
    no_rerun_runs_under("CLAUDECODE");
}

#[test]
fn no_rerun_runs_under_force_color() {
    no_rerun_runs_under("FORCE_COLOR");
}

/// Neither rerun sees `marker`, whether inherited, set by the project or set on the step.
fn no_rerun_runs_under(marker: &str) {
    // Exits 1 under the marker: a step rerun that still sees it is red on the base too.
    let check = step("check", &["env-or-fail", marker]).replace(" }", ", rerun_on_base = true }");
    let with_step_env = check.replace(" }", &format!(", env = {{ {marker} = '1' }} }}"));
    let config =
        |check: &str| replay_config(&[replay_step("1", "doc.json", &[]), check.to_string()]);
    let cases = [
        ("inherited", config(&check), Some((marker, "1"))),
        (
            "project",
            format!("[env]\nset = {{ {marker} = \"1\" }}\n{}", config(&check)),
            None,
        ),
        ("step", config(&with_step_env), None),
    ];
    for (name, config, inherited) in cases {
        let bench = Bench::replay(
            &format!("marker-{marker}-{name}"),
            &config,
            &document("fail", true, &[(Some(P2), "t")]),
            &[(P2, "// pass t\n")],
        );
        bench.write(P2, "// fail t\n");
        let ran = bench.run_env(&["gate", "--files", P2], inherited.as_slice());
        assert_eq!(statuses(&ran)[2].1, "fail", "{name}: {}", ran.envelope);
        assert_eq!(
            failure(&ran, 0),
            expected("fails", "green", "regression"),
            "{name}: {}",
            ran.envelope
        );
        assert!(!note(&ran, 2).contains("base"), "{name}: {}", ran.envelope);
    }
}

/// A regression whose steps, after the replay, leave the clone as `steps` made it, run over a
/// source holding an untracked file. The source must come out unchanged.
fn switch_after(name: &str, steps: impl FnOnce(&str) -> Vec<String>) -> Ran {
    let bench = failing_p2(name, "t", "// pass t\n");
    bench.write("held/tracked.txt", "committed\n");
    bench.commit();
    let source = canonical(&bench.repo).to_string_lossy().into_owned();
    let source = source.strip_prefix(r"\\?\").unwrap_or(&source).to_string();
    let mut all = vec![replay_step("1", "doc.json", &[])];
    all.extend(steps(&source));
    bench.configure(&replay_config(&all));
    bench.write(P2, "// fail t\n");
    bench.write("untracked.txt", "of the operator\n");
    let before = bench.everything();
    let ran = bench.run(&["gate", "--files", P2]);
    assert_eq!(before, bench.everything(), "the source checkout changed");
    let lot_file = fs::read_to_string(bench.repo.join(P2)).unwrap();
    assert_eq!(lot_file, "// fail t\n");
    ran
}

#[test]
fn a_tracked_folder_turned_into_a_link_blocks_the_comparison() {
    let outside = scratch("switch-outside");
    fs::write(outside.join("tracked.txt"), "outside\n").unwrap();
    let target = outside.to_string_lossy().into_owned();
    let ran = switch_after("linked-folder", |_| {
        vec![step("junction out", &["link", "held", &target])]
    });
    let kept = fs::read_to_string(outside.join("tracked.txt")).unwrap();
    assert_eq!(kept, "outside\n", "{}", ran.envelope);
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "not-checked", "unknown")
    );
    assert!(reasons(&ran).contains("link"), "{}", reasons(&ran));
}

/// Runs the switch with `link`, in the clone, made by `kind` to reach an untracked file of the
/// source.
fn switch_over_a_file_link(name: &str, kind: &str, link: &str) -> Ran {
    // With HEAD moved, the switch back writes its reflog.
    let commit = "{ name = \"commit\", argv = ['git', '-c', 'user.name=t', '-c', \
                  'user.email=t@example.com', 'commit', '-q', '--allow-empty', '-m', 'step'] }";
    let mut marker = PathBuf::new();
    let ran = switch_after(name, |source| {
        marker = Path::new(source).join("untracked.txt");
        let link = step("link a file", &[kind, link, marker.to_str().unwrap()]);
        vec![commit.to_string(), link]
    });
    let kept = fs::read_to_string(&marker).unwrap();
    assert_eq!(kept, "of the operator\n", "{}", ran.envelope);
    ran
}

#[test]
fn a_tracked_file_turned_into_a_link_is_not_written_through() {
    let ran = switch_over_a_file_link("linked-file", "link", "held/tracked.txt");
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "green", "regression"),
        "{}",
        ran.envelope
    );
    let replaced = work_dir(&ran).join("repo").join("held").join("tracked.txt");
    assert!(!fs::symlink_metadata(replaced).unwrap().is_symlink());
}

#[test]
fn a_link_inside_the_git_dir_of_the_clone_blocks_the_comparison() {
    // Git appends to a reflog in place.
    for kind in ["link", "hardlink"] {
        let name = format!("reflog-{kind}");
        let ran = switch_over_a_file_link(&name, kind, ".git/logs/HEAD");
        assert_eq!(
            failure(&ran, 0),
            expected("fails", "not-checked", "unknown"),
            "{kind}: {}",
            ran.envelope
        );
        assert!(reasons(&ran).contains("link"), "{}", reasons(&ran));
    }
}

#[test]
fn a_commondir_file_in_the_git_dir_of_the_clone_blocks_the_comparison() {
    let witness = scratch("switch-commondir").join("witness");
    let dir = witness.to_string_lossy().replace('\\', "/");
    let mut objects = String::new();
    let ran = switch_after("commondir", |source| {
        let clone = ["clone", "-q", "--no-hardlinks", ".", &dir];
        git(Path::new(source), &clone);
        objects = git(&witness, &["count-objects", "-v"]);
        let common = format!("{dir}/.git");
        vec![step("redirect", &["write", ".git/commondir", &common])]
    });
    assert_eq!(git(&witness, &["count-objects", "-v"]), objects);
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "not-checked", "unknown"),
        "{}",
        ran.envelope
    );
    assert!(
        reasons(&ran).contains("another repository"),
        "{}",
        reasons(&ran)
    );
}

#[test]
fn the_switch_to_the_base_follows_neither_a_new_link_nor_a_moved_worktree() {
    let ran = switch_after("linked-source", |source| {
        vec![
            step("junction source", &["link", "to-source", source]),
            format!(
                "{{ name = \"worktree\", argv = [\"git\", \"config\", \"core.worktree\", '{source}'] }}"
            ),
        ]
    });
    assert_eq!(
        failure(&ran, 0),
        expected("fails", "green", "regression"),
        "{}",
        ran.envelope
    );
}

/// Which gates may run at once.
#[cfg(windows)]
mod admission {
    use super::*;

    /// A gate of `bench` running until released, started with `args`.
    fn holding(bench: &Bench, args: &[&str]) -> Holder {
        let release = bench.repo.with_extension("release");
        bench.configure(&format!(
            "[gate]\nsteps = [{}]\n",
            step("hold", &["wait-file", release.to_str().unwrap(), "60"])
        ));
        Holder::over(bench, args, release)
    }

    /// Exit code and stderr of a refused run that asked for no `--json` of the bench.
    fn refused(bench: &Bench, args: &[&str]) -> String {
        let (code, stderr) = bench.bare(args);
        assert_eq!(code, 5, "{args:?}: {stderr}");
        stderr
    }

    fn text(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_work_folder_in_use_is_left_alone_by_a_second_gate() {
        let bench = Bench::new("same-work", &one_step());
        places(&bench.home, 2);
        let other = neighbour(&bench, "same-work-other");
        let work = scratch("same-work-dir");
        fs::create_dir(work.join("sub")).unwrap();
        let holder = holding(&bench, &["gate", "--no-lot", "--work", text(&work)]);
        status_while(&bench, &holder.run_id, "hold");
        let before = entries(&work);

        for dir in [&work, &work.join("sub")] {
            let stderr = refused(&other, &["gate", "--no-lot", "--work", text(dir)]);
            assert!(stderr.contains("[work]"), "{stderr}");
        }
        let inside = work.join("sub").join("out.json");
        let stderr = refused(&other, &["--json", text(&inside), "gate", "--no-lot"]);
        assert!(stderr.contains("[output]"), "{stderr}");

        assert_eq!(entries(&work), before);
        assert!(entries(&work.join("sub")).is_empty());
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn a_work_root_inside_a_folder_in_use_gets_nothing_from_a_second_gate() {
        let bench = Bench::new("work-root", &one_step());
        places(&bench.home, 2);
        let other = neighbour(&bench, "work-root-other");
        let work = bench.home.join("work");
        fs::create_dir(&work).unwrap();
        let holder = holding(&bench, &["gate", "--no-lot", "--work", text(&work)]);
        status_while(&bench, &holder.run_id, "hold");
        let before = entries(&work);
        let stderr = refused(&other, &["gate", "--no-lot"]);
        assert!(stderr.contains("[work]"), "{stderr}");
        assert_eq!(entries(&work), before);
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn a_provider_folder_in_use_is_neither_used_nor_removed() {
        let bench = Bench::new("same-provider", &one_step());
        let (given, trash) = (scratch("same-provider-dir"), scratch("same-provider-trash"));
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'echo', '{}']\nremove = [{p}, 'scratch-remove', '{}']\n[gate]\nmax_parallel = 2\n",
                given.display(),
                trash.display(),
                p = probe()
            ),
        )
        .unwrap();
        let other = neighbour(&bench, "same-provider-other");
        let holder = holding(&bench, &["gate", "--no-lot"]);
        status_while(&bench, &holder.run_id, "hold");
        let before = entries(&given);

        let ran = other.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 5, "{}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains("[work]"), "{reason}");
        assert_eq!(entries(&given), before);
        assert!(entries(&trash).is_empty());

        assert_eq!(holder.release(), 0);
        assert!(!given.exists());
    }

    #[test]
    fn a_json_destination_in_use_is_written_by_no_other_command() {
        let bench = Bench::new("same-json", &one_step());
        places(&bench.home, 2);
        let other = neighbour(&bench, "same-json-other");
        let out = scratch("same-json-out").join("out.json");
        let holder = holding(&bench, &["--json", text(&out), "gate", "--no-lot"]);
        fs::write(&out, "sentinel").unwrap();
        let alias = PathBuf::from(text(&out).to_uppercase());

        for dir in [&out, &alias] {
            let stderr = refused(&other, &["--json", text(dir), "gate", "--no-lot"]);
            assert!(stderr.contains("[output]"), "{stderr}");
        }
        // Refused for another reason, its failure still has nowhere to go.
        let stderr = refused(&bench, &["--json", text(&out), "gate", "--no-lot"]);
        assert!(stderr.contains("[repository]"), "{stderr}");
        let stderr = refused(
            &bench,
            &["--json", text(&out), "gate", "status", &holder.run_id],
        );
        assert!(stderr.contains("[output]"), "{stderr}");
        assert_eq!(fs::read_to_string(&out).unwrap(), "sentinel");

        let run_id = holder.run_id.clone();
        assert_eq!(holder.release(), 0);
        let written: Value = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
        assert_eq!(written["run_id"], run_id.as_str());
    }

    /// A probe holding `<dir>/gate.lock` alone until released, or until a test fails.
    struct LockHeld {
        probe: Child,
        release: PathBuf,
    }

    impl LockHeld {
        fn start(dir: &Path) -> LockHeld {
            let flags = scratch("lock-held");
            let (ready, release) = (flags.join("ready"), flags.join("release"));
            let probe = Command::new(probe_exe().with_file_name("probe_repo_lock.exe"))
                .arg("lock-hold")
                .arg(dir)
                .arg("exclusive")
                .args([&ready, &release])
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let held = LockHeld { probe, release };
            let deadline = Instant::now() + Duration::from_secs(20);
            while !ready.is_file() {
                assert!(Instant::now() < deadline, "the probe never held the lock");
                sleep(Duration::from_millis(10));
            }
            held
        }

        fn release(mut self) {
            fs::write(&self.release, "").unwrap();
            assert!(self.probe.wait().unwrap().success());
        }
    }

    impl Drop for LockHeld {
        fn drop(&mut self) {
            let _ = self.probe.kill();
            let _ = self.probe.wait();
        }
    }

    #[test]
    fn only_wait_governs_how_long_a_busy_admission_is_retried() {
        let bench = Bench::new("transaction-busy", &one_step());
        let transaction = LockHeld::start(&bench.home.join("admission"));

        let started = Instant::now();
        let (code, reason) = bench.bare(&["gate", "--no-lot"]);
        assert_eq!(code, 5, "{reason}");
        assert!(reason.contains("[admission]"), "{reason}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );

        let waiting = bench.spawn(&["gate", "--no-lot", "--wait", "60"]);
        sleep(Duration::from_secs(12));
        transaction.release();
        let output = waiting.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A gate started with `args` whose scratch provider has not answered yet: it has taken
    /// its place and will record its folder once `release` of the holder exists. Returns the
    /// folder and the trash of the provider too.
    fn before_the_folder(bench: &Bench, args: &[&str]) -> (Holder, PathBuf, PathBuf) {
        let (given, trash) = (scratch("late-folder"), scratch("late-folder-trash"));
        let answer = bench.repo.with_extension("answer");
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'echo', '{}', '{}']\nremove = [{p}, 'scratch-remove', '{}']\n",
                given.display(),
                answer.display(),
                trash.display(),
                p = probe()
            ),
        )
        .unwrap();
        (Holder::over(bench, args, answer), given, trash)
    }

    #[test]
    fn a_busy_transaction_at_the_folder_is_an_admission_refusal_at_once() {
        let bench = Bench::new("claim-busy", &one_step());
        let (holder, given, trash) = before_the_folder(&bench, &["gate", "--no-lot"]);
        let transaction = LockHeld::start(&bench.home.join("admission"));
        let (run_id, pid) = (holder.run_id.clone(), holder.pid);

        let started = Instant::now();
        assert_eq!(holder.release(), 5);
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        transaction.release();

        let status = bench.run(&["gate", "status", &run_id]);
        assert_eq!(status.envelope["admission"]["reason_code"], "admission");
        // The transaction was held while the gate left, so its place stays for the next
        // admission to reap: it names the process that is gone.
        let gates = bench.home.join("admission").join("gates");
        assert_eq!(entries(&gates), [format!("{run_id}.json")]);
        let place: Value =
            serde_json::from_slice(&fs::read(gates.join(format!("{run_id}.json"))).unwrap())
                .unwrap();
        assert_eq!(place["pid"].as_u64(), Some(pid));
        let created = place["process_created"].as_u64();
        assert!(!dokimasia::state::process_alive(pid as u32, created));
        let mut offered = ["next".to_string()].into_iter();
        dokimasia::admission::admit(
            &bench.home,
            &bench.repo.join(".git"),
            &dokimasia::admission::Claims::default(),
            std::num::NonZeroU32::new(2).unwrap(),
            None,
            &dokimasia::runner::Cancel::new(),
            &mut || offered.next().unwrap(),
        )
        .unwrap();
        assert!(entries(&gates).is_empty());
        // Being handed the folder is no proof that nobody else is about to write in it.
        assert!(given.exists());
        assert!(entries(&trash).is_empty());
        let state: Value =
            serde_json::from_slice(&fs::read(bench.runs(&run_id, "state.json")).unwrap()).unwrap();
        assert_eq!(state["cleanup"]["status"], "left");
        assert_eq!(state["cleanup"]["reason"], "ownership not established");
    }

    #[test]
    fn the_folder_is_waited_for_until_the_end_of_wait_and_no_longer() {
        let bench = Bench::new("claim-wait", &one_step());
        for (wait, held_s, code) in [("15", 12, 0), ("2", 12, 5)] {
            let (holder, _, _) = before_the_folder(&bench, &["gate", "--no-lot", "--wait", wait]);
            let transaction = LockHeld::start(&bench.home.join("admission"));
            fs::write(bench.repo.with_extension("answer"), "").unwrap();
            sleep(Duration::from_secs(held_s));
            transaction.release();
            assert_eq!(holder.release(), code, "--wait {wait}");
            fs::remove_file(bench.repo.with_extension("answer")).unwrap();
        }
    }

    /// Checks `value` against `schema` with the keywords the gate schema uses, and fails on
    /// any other, so that nothing passes unchecked.
    pub(super) fn check(root: &Value, schema: &Value, value: &Value) -> Result<(), String> {
        let refused = |why: &str| Err(format!("{why}: {value} against {schema}"));
        for (keyword, rule) in schema.as_object().expect("an object schema") {
            match keyword.as_str() {
                "$schema" | "$id" | "$defs" | "title" | "description" | "format" => {}
                "$ref" => {
                    let target = rule.as_str().unwrap().strip_prefix('#').unwrap();
                    check(root, root.pointer(target).expect("a definition"), value)?;
                }
                "type" => {
                    let is = |name: &str| match name {
                        "null" => value.is_null(),
                        "boolean" => value.is_boolean(),
                        "integer" => value.is_i64() || value.is_u64(),
                        "number" => value.is_number(),
                        "string" => value.is_string(),
                        "array" => value.is_array(),
                        "object" => value.is_object(),
                        other => panic!("unknown type {other}"),
                    };
                    let names = rule.as_array().cloned().unwrap_or(vec![rule.clone()]);
                    if !names.iter().any(|name| is(name.as_str().unwrap())) {
                        return refused("type");
                    }
                }
                "const" if value != rule => return refused("const"),
                "const" => {}
                "enum" if !rule.as_array().unwrap().contains(value) => return refused("enum"),
                "enum" => {}
                "minimum" => {
                    if value.as_f64().is_some_and(|n| n < rule.as_f64().unwrap()) {
                        return refused("minimum");
                    }
                }
                "maximum" => {
                    if value.as_f64().is_some_and(|n| n > rule.as_f64().unwrap()) {
                        return refused("maximum");
                    }
                }
                "required" => {
                    for name in rule.as_array().unwrap() {
                        if value.is_object() && value.get(name.as_str().unwrap()).is_none() {
                            return refused(&format!("missing {name}"));
                        }
                    }
                }
                "properties" => {
                    for (name, property) in rule.as_object().unwrap() {
                        if let Some(found) = value.get(name) {
                            check(root, property, found)?;
                        }
                    }
                }
                "items" => {
                    for item in value.as_array().into_iter().flatten() {
                        check(root, rule, item)?;
                    }
                }
                "anyOf" | "oneOf" => {
                    let matching = rule
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|branch| check(root, branch, value).is_ok())
                        .count();
                    if matching == 0 || (keyword == "oneOf" && matching > 1) {
                        return refused(keyword);
                    }
                }
                other => panic!("the schema uses a keyword this check ignores: {other}"),
            }
        }
        Ok(())
    }

    #[test]
    fn every_emitted_gate_envelope_matches_its_schema() {
        let schema = dokimasia::schema::schema_for("gate").unwrap();
        let bench = Bench::new("schema-match", &one_step());
        let holder = holding(&bench, &["gate", "--no-lot"]);
        status_while(&bench, &holder.run_id, "hold");
        let running = bench.run(&["gate", "status", &holder.run_id]).envelope;
        let refused = bench.run(&["gate", "--no-lot"]).envelope;
        assert_eq!(holder.release(), 0);
        fs::remove_file(bench.repo.with_extension("release")).unwrap();
        let mut killed = holding(&bench, &["gate", "--no-lot"]);
        // Killed while it starts a git, the gate would leave that child suspended for good.
        status_while(&bench, &killed.run_id, "hold");
        killed.child.kill().unwrap();
        killed.child.wait().unwrap();
        let gone = bench.run(&["gate", "status", &killed.run_id]).envelope;
        bench.configure(&one_step());
        let ended = bench.run(&["gate", "--no-lot"]).envelope;

        assert!(running["result"].is_null() && refused["result"].is_null());
        assert!(gone["result"].is_null() && ended["result"].is_object());
        for (name, envelope) in [
            ("running", &running),
            ("refused", &refused),
            ("gone", &gone),
            ("ended", &ended),
        ] {
            check(&schema, &schema, envelope).unwrap_or_else(|why| panic!("{name}: {why}"));
        }
        let mut wrong = ended.clone();
        wrong["result"] = json!({});
        assert!(check(&schema, &schema, &wrong).is_err(), "an empty result");
    }

    #[test]
    fn the_step_group_fields_match_the_gate_schema() {
        let schema = dokimasia::schema::schema_for("gate").unwrap();
        let running: Value =
            serde_json::from_str(include_str!("fixtures/gate/running-grouped.json")).unwrap();
        check(&schema, &schema["$defs"]["GateRunning"], &running).unwrap();
        for pointer in [
            "/current_steps",
            "/current_steps/0/elapsed_s",
            "/steps/0/parallel_group",
        ] {
            let mut wrong = running.clone();
            *wrong.pointer_mut(pointer).unwrap() = json!(true);
            let checked = check(&schema, &schema["$defs"]["GateRunning"], &wrong);
            assert!(checked.is_err(), "{pointer}");
        }
        let bench = Bench::new(
            "schema-group",
            &format!(
                "[gate]\nsteps = [{}, {}]\n",
                member("left", "checks"),
                member("right", "checks")
            ),
        );
        let ended = bench.run(&["gate", "--no-lot"]).envelope;
        assert_eq!(ended["result"]["steps"][1]["parallel_group"], "checks");
        check(&schema, &schema, &ended).unwrap();
    }

    fn appears(file: &Path) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !file.exists() {
            assert!(Instant::now() < deadline, "no {}", file.display());
            sleep(Duration::from_millis(20));
        }
    }

    fn holding_group(bench: &Bench) -> Holder {
        let release = bench.repo.with_extension("release");
        let (one, two) = (bench.home.join("one.up"), bench.home.join("two.up"));
        for left in [&release, &one, &two] {
            let _ = fs::remove_file(left);
        }
        let waiting = |name: &str, mine: &Path, theirs: &Path| {
            let args = [
                "meet",
                text(mine),
                text(theirs),
                "wait-file",
                text(&release),
                "60",
            ];
            joined(step(name, &args), "g")
        };
        bench.configure(&gate_of(&[
            waiting("one", &one, &two),
            waiting("two", &two, &one),
        ]));
        let holder = Holder::over(bench, &["gate", "--no-lot"], release.clone());
        appears(&one);
        appears(&two);
        holder
    }

    #[test]
    fn a_grouped_gate_keeps_its_place_until_its_cleanup_ends() {
        let bench = Bench::new("group-cleanup", "");
        let other = neighbour(&bench, "group-cleanup-other");
        let beside = |name: &str| bench.home.with_file_name(name);
        let (go, quick) = (beside("go"), beside("quick.done"));
        let (arrived, release) = (beside("remove.arrived"), beside("remove.release"));
        let allocated = beside("allocated");
        fs::create_dir(&allocated).unwrap();
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\n\
                 remove = [{p}, 'scratch-remove-held', '{}', '{}', '{}']\n",
                allocated.display(),
                arrived.display(),
                release.display(),
                beside("removed.log").display(),
                p = probe(),
            ),
        )
        .unwrap();
        bench.configure(&gate_of(&[
            joined(step("slow", &["wait-file", text(&go), "60"]), "g"),
            joined(step("quick", &["write", text(&quick), "done"]), "g"),
        ]));
        let holder = Holder::over(&bench, &["gate", "--no-lot"], release.clone());

        appears(&quick);
        assert!(!arrived.exists(), "cleanup while a step runs");
        fs::write(&go, "").unwrap();
        appears(&arrived);

        for (refused, code) in [(&other, "capacity"), (&bench, "repository")] {
            let ran = refused.run(&["gate", "--no-lot"]);
            assert_eq!(ran.code, 5, "{}", ran.envelope);
            assert_eq!(ran.envelope["admission"]["reason_code"], code);
        }
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn every_envelope_of_a_grouped_run_matches_its_schema() {
        let schema = dokimasia::schema::schema_for("gate").unwrap();
        let bench = Bench::new("schema-group-run", "");
        let holder = holding_group(&bench);
        let running = bench.run(&["gate", "status", &holder.run_id]).envelope;
        let refused = bench.run(&["gate", "--no-lot"]).envelope;
        assert_eq!(holder.release(), 0);
        let ended = bench.run(&["gate", "--no-lot"]).envelope;
        let mut killed = holding_group(&bench);
        killed.child.kill().unwrap();
        killed.child.wait().unwrap();
        let gone = bench.run(&["gate", "status", &killed.run_id]).envelope;

        let listed = running["progress"]["current_steps"].as_array();
        assert_eq!(listed.map(Vec::len), Some(2), "{running}");
        assert!(refused["result"].is_null() && gone["result"].is_null());
        assert_eq!(ended["result"]["steps"][2]["parallel_group"], "g");
        for (name, envelope) in [
            ("running", &running),
            ("refused", &refused),
            ("ended", &ended),
            ("gone", &gone),
        ] {
            check(&schema, &schema, envelope).unwrap_or_else(|why| panic!("{name}: {why}"));
        }
    }

    #[test]
    fn a_running_group_holds_one_place_and_its_repository() {
        let bench = Bench::new("group-place", &one_step());
        let other = neighbour(&bench, "group-place-other");
        let holder = holding_group(&bench);

        for (refused, code) in [(&other, "capacity"), (&bench, "repository")] {
            let ran = refused.run(&["gate", "--no-lot"]);
            assert_eq!(ran.code, 5, "{}", ran.envelope);
            assert_eq!(ran.envelope["admission"]["reason_code"], code);
        }
        // Its two steps take one place: a second one is left for the other repository.
        places(&bench.home, 2);
        let admitted = other.run(&["gate", "--no-lot"]);
        assert_eq!(admitted.code, 0, "{}", admitted.envelope);
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn a_build_that_runs_alone_is_named_as_the_reason() {
        let bench = Bench::new("older-holder", &one_step());
        let older = LockHeld::start(&bench.home);

        let ran = bench.run(&["gate", "--no-lot"]);
        older.release();

        assert_eq!(ran.code, 5, "{}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains("[older-build]"), "{reason}");
        assert_eq!(ran.envelope["admission"]["reason_code"], "older-build");
    }

    #[test]
    fn a_refusal_carries_its_reason_code() {
        let bench = Bench::new("reason-code", &one_step());
        let other = neighbour(&bench, "reason-code-other");
        let holder = holding(&bench, &["gate", "--no-lot"]);

        for (refused, code) in [(&other, "capacity"), (&bench, "repository")] {
            let ran = refused.run(&["gate", "--no-lot"]);
            assert_eq!(ran.code, 5, "{}", ran.envelope);
            assert_eq!(ran.envelope["admission"]["reason_code"], code);
        }
        assert_eq!(holder.release(), 0);

        // A failure that is not a refusal has nothing to say about admission.
        let unknown = bench.run(&["gate", "--manifest", "unknown"]);
        assert_eq!(unknown.code, 2, "{}", unknown.envelope);
        assert_eq!(unknown.envelope.get("admission"), None);
    }

    #[test]
    fn a_work_folder_refused_after_the_run_started_is_coded_in_its_verdict() {
        let bench = Bench::new("late-refusal", &one_step());
        let given = scratch("late-refusal-dir");
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'echo', '{}']\nremove = [{p}, 'exit', '0']\n[gate]\nmax_parallel = 2\n",
                given.display(),
                p = probe()
            ),
        )
        .unwrap();
        let other = neighbour(&bench, "late-refusal-other");
        let holder = holding(&bench, &["gate", "--no-lot"]);
        status_while(&bench, &holder.run_id, "hold");

        let ran = other.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 5, "{}", ran.envelope);
        assert_eq!(ran.envelope["admission"]["reason_code"], "work");
        let status = other.run(&["gate", "status", &run_id(&ran)]);
        assert_eq!(status.code, 5, "{}", status.envelope);
        assert_eq!(status.envelope["admission"]["reason_code"], "work");
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn the_shared_git_directory_is_named_by_a_refusal_and_by_the_status() {
        let bench = Bench::new("named-repository", &one_step());
        let tree = worktree(&bench, "named-repository-tree");
        let common = canonical(&bench.repo.join(".git"));
        let holder = holding(&bench, &["gate", "--no-lot"]);
        status_while(&bench, &holder.run_id, "hold");

        let reason = refusal(&tree);
        assert!(reason.contains(&common.display().to_string()), "{reason}");
        let status = bench.run(&["gate", "status", &holder.run_id]);
        assert_eq!(status.code, 5, "{}", status.envelope);
        let repository = status.envelope["admission"]["repository"].as_str().unwrap();
        assert_eq!(canonical(Path::new(repository)), common);
        assert_eq!(status.envelope["admission"].get("reason_code"), None);
        assert_eq!(holder.release(), 0);
    }

    #[test]
    #[ignore = "needs DOKIMASIA_OLD_BIN, an older build that takes gate.lock alone"]
    fn an_older_build_and_this_one_exclude_each_other() {
        let old = std::env::var_os("DOKIMASIA_OLD_BIN").expect("DOKIMASIA_OLD_BIN");
        let bench = Bench::new("interop", &one_step());
        let other = neighbour(&bench, "interop-other");
        let older = |bench: &Bench| {
            let mut command = Command::new(&old);
            command
                .args(["gate", "--no-lot"])
                .current_dir(&bench.repo)
                .env("DOKIMASIA_HOME", &bench.home)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
        };

        let holder = holding(&bench, &["gate", "--no-lot"]);
        let refused = older(&other).output().unwrap();
        assert_eq!(
            refused.status.code(),
            Some(5),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert_eq!(holder.release(), 0);

        let release = bench.repo.with_extension("older-release");
        bench.configure(&format!(
            "[gate]\nsteps = [{}]\n",
            step("hold", &["wait-file", release.to_str().unwrap(), "60"])
        ));
        let running = older(&bench).spawn().unwrap();
        let owner = bench.home.join("gate.lock.json");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !owner.is_file() {
            assert!(Instant::now() < deadline, "the older build never held");
            sleep(Duration::from_millis(20));
        }
        let reason = refusal(&other);
        fs::write(&release, "").unwrap();
        let ended = running.wait_with_output().unwrap();
        assert!(reason.contains("[older-build]"), "{reason}");
        assert!(reason.contains("run "), "{reason}");
        assert_eq!(ended.status.code(), Some(0));
    }

    #[test]
    fn a_place_of_an_unknown_protocol_stops_the_gate_before_counting() {
        for (name, entry) in [
            (
                "protocol-unknown",
                r#"{"protocol_version":99,"run_id":"r","pid":1,"process_created":1,"repository":"x"}"#,
            ),
            (
                "protocol-absent",
                r#"{"run_id":"r","pid":1,"process_created":1,"repository":"x"}"#,
            ),
        ] {
            let bench = Bench::new(name, &one_step());
            let gates = bench.home.join("admission").join("gates");
            fs::create_dir_all(&gates).unwrap();
            fs::write(gates.join("r.json"), entry).unwrap();
            let ran = bench.run(&["gate", "--no-lot"]);
            assert_eq!(ran.code, 3, "{name}: {}", ran.envelope);
            // The places cannot be read, so the failure is written nowhere they might lie.
            assert_eq!(ran.envelope, json!({"stale": true}), "{name}");
            let (code, stderr) = bench.bare(&["gate", "--no-lot"]);
            assert_eq!(code, 3, "{name}: {stderr}");
            assert!(stderr.contains("protocol"), "{name}: {stderr}");
            assert!(gates.join("r.json").is_file(), "{name}");
        }
    }

    /// Another repository with its own `dokimasia.toml`, sharing the state home of `bench`.
    fn neighbour(bench: &Bench, name: &str) -> Bench {
        Bench {
            repo: Bench::new(name, &one_step()).repo,
            home: bench.home.clone(),
        }
    }

    fn places(home: &Path, count: u32) {
        fs::write(
            home.join("config.toml"),
            format!("[gate]\nmax_parallel = {count}\n"),
        )
        .unwrap();
    }

    /// A linked worktree of the repository of `bench`, sharing its state home.
    fn worktree(bench: &Bench, name: &str) -> Bench {
        let tree = scratch(name).join("tree");
        git(
            &bench.repo,
            &["worktree", "add", "-q", tree.to_str().unwrap()],
        );
        Bench {
            repo: tree,
            home: bench.home.clone(),
        }
    }

    fn refusal(bench: &Bench) -> String {
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 5, "{}", ran.envelope);
        ran.envelope["reason"].as_str().unwrap().to_string()
    }

    fn assert_green(bench: &Bench) {
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 0, "{}", ran.envelope);
    }

    fn names(reason: &str, holder: &Holder) -> bool {
        reason.contains(&holder.run_id) && reason.contains(&format!("pid {}", holder.pid))
    }

    #[test]
    fn one_place_by_default_refuses_a_second_repository_naming_the_holder() {
        let bench = Bench::new("one-place", &one_step());
        let other = neighbour(&bench, "one-place-other");
        let holder = Holder::start(&bench);
        let reason = refusal(&other);
        assert!(reason.contains("[capacity]"), "{reason}");
        assert!(names(&reason, &holder), "{reason}");
        assert_eq!(holder.release(), 0);
        assert_green(&other);
    }

    #[test]
    fn as_many_repositories_as_places_run_together_and_no_more() {
        let bench = Bench::new("two-places", &one_step());
        places(&bench.home, 2);
        let second = neighbour(&bench, "two-places-second");
        let third = neighbour(&bench, "two-places-third");
        let first_holder = Holder::start(&bench);
        let second_holder = Holder::start(&second);
        let reason = refusal(&third);
        assert!(reason.contains("[capacity]"), "{reason}");
        assert!(names(&reason, &first_holder), "{reason}");
        assert!(names(&reason, &second_holder), "{reason}");
        assert_eq!(first_holder.release(), 0);
        assert_green(&third);
        assert_eq!(second_holder.release(), 0);
    }

    #[test]
    fn a_repository_runs_one_gate_whatever_the_worktree_or_state_home() {
        let bench = Bench::new("per-repository", &one_step());
        places(&bench.home, 2);
        let tree = worktree(&bench, "per-repository-tree");
        let elsewhere = |repo: &Path| Bench {
            repo: repo.to_path_buf(),
            home: scratch("per-repository-home"),
        };
        let holder = Holder::start(&bench);

        let reason = refusal(&tree);
        assert!(reason.contains("[repository]"), "{reason}");
        assert!(names(&reason, &holder), "{reason}");
        for repo in [&bench.repo, &tree.repo] {
            let reason = refusal(&elsewhere(repo));
            assert!(reason.contains("[repository]"), "{reason}");
        }

        assert_eq!(holder.release(), 0);
        assert_green(&elsewhere(&tree.repo));
    }

    #[test]
    fn two_projects_of_one_repository_do_not_run_together() {
        let bench = Bench::new("monorepo", &one_step());
        places(&bench.home, 2);
        let sub = bench.repo.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(
            sub.join("dokimasia.toml"),
            format!("schema = 1\n{}", one_step()),
        )
        .unwrap();
        git(&bench.repo, &["add", "-A"]);
        git(&bench.repo, &["commit", "-q", "-m", "second project"]);
        let project = Bench {
            repo: sub,
            home: bench.home.clone(),
        };
        let holder = Holder::start(&bench);
        let reason = refusal(&project);
        assert!(reason.contains("[repository]"), "{reason}");
        assert_eq!(holder.release(), 0);
        assert_green(&project);
    }

    #[test]
    fn two_clones_of_one_repository_run_together() {
        let bench = Bench::new("clones", &one_step());
        places(&bench.home, 2);
        let top = scratch("clones-copy");
        let clone = top.join("clone");
        git(
            &top,
            &[
                "clone",
                "-q",
                bench.repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let holder = Holder::start(&bench);
        assert_green(&Bench {
            repo: clone,
            home: bench.home.clone(),
        });
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn the_place_of_a_killed_gate_is_taken_back() {
        let bench = Bench::new("killed-place", &one_step());
        let other = neighbour(&bench, "killed-place-other");
        let mut holder = Holder::start(&bench);
        // Killed while it starts a git, the gate would leave that child suspended for good.
        status_while(&bench, &holder.run_id, "hold");
        holder.child.kill().unwrap();
        holder.child.wait().unwrap();
        assert_green(&other);
        bench.configure(&one_step());
        assert_green(&bench);
    }

    #[test]
    fn a_gate_leaves_the_work_directory_of_another_alone() {
        let bench = Bench::new("work-dirs", &one_step());
        let (root, trash) = (scratch("work-dirs-root"), scratch("work-dirs-trash"));
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\nremove = [{p}, 'scratch-remove', '{}']\n[gate]\nmax_parallel = 2\n",
                root.display(),
                trash.display(),
                p = probe()
            ),
        )
        .unwrap();
        let other = neighbour(&bench, "work-dirs-other");
        let same = worktree(&bench, "work-dirs-tree");
        let holder = Holder::start(&bench);
        status_while(&bench, &holder.run_id, "hold");
        let state: Value =
            serde_json::from_slice(&fs::read(bench.runs(&holder.run_id, "state.json")).unwrap())
                .unwrap();
        let held = PathBuf::from(state["work_dir"].as_str().unwrap()).join("repo");

        let ran = other.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 0, "{}", ran.envelope);
        assert_eq!(ran.envelope["cleanup"]["status"], "removed");
        refusal(&same);
        assert!(held.join("a.txt").is_file(), "{}", held.display());
        assert_eq!(holder.release(), 0);
        assert!(!held.exists());
    }

    #[test]
    fn an_admission_folder_linked_into_the_source_is_refused() {
        let bench = Bench::new("linked-admission", &one_step());
        let target = bench.repo.join("inside");
        fs::create_dir(&target).unwrap();
        let linked = Command::new(probe_exe())
            .arg("link")
            .arg(bench.home.join("admission"))
            .arg(&target)
            .status()
            .unwrap();
        assert!(linked.success());
        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 2, "{}", ran.envelope);
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    }
}

/// What a gate learns about its memory cost.
#[cfg(windows)]
mod memory {
    use std::collections::BTreeSet;

    use dokimasia::gate_memory::{Observation, ProjectProfile};

    use super::*;

    const MIB: u64 = 1 << 20;

    fn stored(home: &Path, envelope: &Value) -> PathBuf {
        let id = envelope["project"]["id"].as_str().unwrap();
        dokimasia::gate_memory::profile_path(home, id).unwrap()
    }

    pub(super) fn profile(home: &Path, envelope: &Value) -> Value {
        let path = stored(home, envelope);
        let bytes = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The plan `run` was learned under, and what is known of it.
    fn learned<'a>(profile: &'a Value, run: &str) -> (&'a str, &'a Value) {
        let plans = profile["plans"].as_object().unwrap();
        let (plan, known) = plans
            .iter()
            .find(|(_, known)| known["last"]["run_id"] == run)
            .unwrap_or_else(|| panic!("run {run} not learned: {profile}"));
        (plan, known)
    }

    /// The files of `dir`, without the temporary ones an atomic write under way has there.
    fn written(dir: &Path) -> impl Iterator<Item = PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .map(|entry| entry.path())
    }

    fn samples(home: &Path) -> Vec<PathBuf> {
        written(&home.join("admission").join("resources")).collect()
    }

    fn peak(observation: &Value) -> u64 {
        observation["peak_bytes"].as_u64().unwrap()
    }

    #[test]
    fn a_gate_learns_the_peak_of_its_whole_tree_not_the_sum_of_its_steps() {
        let bench = Bench::new("memory-tree", "");
        let hold = |name: &str| step(name, &["hold", "200", "0"]);
        bench.configure(&gate_of(&[hold("one"), hold("two")]));
        let in_turn = bench.run(&["gate", "--no-lot"]);
        assert_eq!(in_turn.code, 0, "{}", in_turn.envelope);

        let before = profile(&bench.home, &in_turn.envelope);
        let (_, known) = learned(&before, &run_id(&in_turn));
        assert_eq!(known["complete"]["incomplete"], Value::Null, "{before}");
        let sequential = peak(&known["complete"]);
        assert!((200 * MIB..400 * MIB).contains(&sequential), "{sequential}");
        assert_eq!(samples(&bench.home), Vec::<PathBuf>::new());

        // Each step raises its flag while it holds its memory and waits for its sister's.
        let flag = |name: &str| bench.home.join(name).to_string_lossy().into_owned();
        let together = |name: &str, mine: &str, theirs: &str| {
            let (mine, theirs) = (flag(mine), flag(theirs));
            let held = step(name, &["hold", "200", "0", "meet", &mine, &theirs]);
            joined(held, "g")
        };
        bench.configure(&gate_of(&[
            together("one", "a", "b"),
            together("two", "b", "a"),
        ]));
        let at_once = bench.run(&["gate", "--no-lot"]);
        assert_eq!(at_once.code, 0, "{}", at_once.envelope);

        let after = profile(&bench.home, &at_once.envelope);
        let second = run_id(&at_once);
        let (plan, known) = learned(&after, &second);
        let grouped = peak(&known["complete"]);
        assert!(grouped >= 400 * MIB, "{grouped}");
        assert_eq!(after["plans"].as_object().unwrap().len(), 2, "{after}");
        let maximum = &after["maximum"];
        assert_eq!(maximum["plan"], plan, "{after}");
        assert_eq!(maximum["run_id"], second.as_str(), "{after}");
        assert_eq!(
            maximum["observed_at"], known["complete"]["observed_at"],
            "{after}"
        );
        assert_eq!(maximum["peak_bytes"], grouped, "{after}");
        assert_eq!(maximum["sequence"], 2, "{after}");
        assert_eq!(after["sequence"], 2, "{after}");
    }

    #[test]
    fn only_work_cut_short_is_learned_as_partial() {
        let bench = Bench::new("memory-partial", "");
        let outcome = |config: &str| {
            bench.configure(config);
            let ran = bench.run(&["gate", "--no-lot"]);
            let profile = profile(&bench.home, &ran.envelope);
            let (_, known) = learned(&profile, &run_id(&ran));
            let why = known["last"]["incomplete"].clone();
            assert_eq!(samples(&bench.home), Vec::<PathBuf>::new());
            let warnings = ran.envelope["warnings"].to_string();
            assert!(!warnings.contains("memory"), "{warnings}");
            (ran.code, why)
        };

        let red = gate_of(&[step("red", &["exit", "1"])]);
        assert_eq!(outcome(&red), (1, Value::Null));

        let missing = "[gate]\nsteps = [{ name = \"gone\", argv = ['no-such-program'] }]\n";
        let (code, why) = outcome(missing);
        assert_eq!(code, 3);
        assert!(why.is_string(), "{why}");

        let after_a_failed_install = format!(
            "[workspace]\ninstall = [{}]\n[gate]\nsteps = [{}]\n",
            step("deps", &["exit", "1"]),
            step("skipped", &["exit", "0"])
        );
        let (code, why) = outcome(&after_a_failed_install);
        assert_eq!(code, 1);
        assert!(why.is_string(), "{why}");
    }

    #[test]
    fn a_gate_interrupted_during_its_cleanup_is_not_learned_as_complete() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let bench = Bench::new("memory-cleanup", &one_step());
        let (root, removing) = (scratch("cleanup-root"), bench.home.join("removing.pids"));
        // The removal records itself and then takes a while, for the interrupt to meet it.
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\n\
                 remove = [{p}, 'sign-linger', '{}', '2000']\n",
                root.display(),
                removing.display(),
                p = probe()
            ),
        )
        .unwrap();
        let json = bench.home.with_file_name("envelope.json");
        let output = Command::new(probe_exe())
            .args(["console-events", "clear"])
            .arg(&removing)
            .args(["1", "c"])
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
        let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        // Every step had ended: only the cleanup was interrupted.
        assert_eq!(
            envelope["result"]["steps"][1]["status"], "pass",
            "{envelope}"
        );

        let profile = profile(&bench.home, &envelope);
        let run = envelope["run_id"].as_str().unwrap();
        let (_, known) = learned(&profile, run);
        assert_eq!(known["complete"], Value::Null, "{profile}");
        assert_eq!(known["partial"]["incomplete"], "interrupted", "{profile}");
    }

    #[test]
    fn a_profile_that_cannot_be_updated_warns_and_changes_no_verdict() {
        let bench = Bench::new("memory-broken", &one_step());
        let first = bench.run(&["gate", "--no-lot"]);
        assert_eq!(first.code, 0, "{}", first.envelope);
        let path = stored(&bench.home, &first.envelope);
        fs::write(&path, "{").unwrap();

        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 0, "{}", ran.envelope);
        assert_eq!(ran.envelope["verdict"], "green");
        let warnings = ran.envelope["warnings"].to_string();
        assert!(warnings.contains("memory profile"), "{warnings}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
        assert_eq!(samples(&bench.home), Vec::<PathBuf>::new());
    }

    #[test]
    fn what_a_killed_gate_held_is_learned_once_by_the_next_admission() {
        let bench = Bench::new("memory-killed", "");
        let pidfile = bench.home.join("tree.pids");
        let tree = pidfile.to_str().unwrap();
        bench.configure(&gate_of(&[step(
            "held",
            &["hold", "200", "0", "tree", tree, "stay"],
        )]));
        let mut gate = bench.spawn(&["gate", "--no-lot"]);
        let pids = common::wait_for_pids(&pidfile, 2);
        let deadline = Instant::now() + Duration::from_secs(60);
        let sample = loop {
            let published = samples(&bench.home)
                .into_iter()
                .filter_map(|path| serde_json::from_slice::<Value>(&fs::read(path).ok()?).ok())
                .find(|sample| sample["peak_bytes"].as_u64() >= Some(200 * MIB));
            if let Some(sample) = published {
                break sample;
            }
            assert!(Instant::now() < deadline, "no sample of the held memory");
            sleep(Duration::from_millis(50));
        };
        gate.kill().unwrap();
        gate.wait().unwrap();
        assert_eq!(common::survivors(&pids), Vec::<u32>::new());
        let killed = sample["run_id"].as_str().unwrap();
        let state = fs::read(bench.runs(killed, "state.json")).unwrap();
        let state: Value = serde_json::from_slice(&state).unwrap();
        let left = PathBuf::from(state["work_dir"].as_str().unwrap());

        bench.configure(&one_step());
        let next = bench.run(&["gate", "--no-lot"]);
        assert_eq!(next.code, 0, "{}", next.envelope);
        assert_eq!(samples(&bench.home), Vec::<PathBuf>::new());
        let after_one = profile(&bench.home, &next.envelope);
        let (_, known) = learned(&after_one, killed);
        assert_eq!(known["complete"], Value::Null, "{after_one}");
        assert!(peak(&known["partial"]) >= 200 * MIB, "{after_one}");
        assert!(known["partial"]["incomplete"].is_string(), "{after_one}");
        assert_eq!(after_one["sequence"], 2, "{after_one}");
        // The place and the run are recovered; its folder is not removed.
        assert!(left.join("repo").is_dir(), "{}", left.display());

        let last = bench.run(&["gate", "--no-lot"]);
        assert_eq!(last.code, 0, "{}", last.envelope);
        let after_two = profile(&bench.home, &last.envelope);
        assert_eq!(learned(&after_two, killed).1, known);
        assert_eq!(after_two["sequence"], 3, "{after_two}");
    }

    fn budget(home: &Path, percent: u8) {
        fs::write(
            home.join("config.toml"),
            format!("[gate]\nmax_parallel = 2\nmemory_budget_percent = {percent}\n"),
        )
        .unwrap();
    }

    /// `percent` of the physical memory of this machine.
    fn share(percent: u64) -> u64 {
        dokimasia::resources::physical_memory().unwrap().total_bytes / 100 * percent
    }

    /// Makes the project of `bench` one measured at `peak_bytes`.
    fn measured(bench: &Bench, peak_bytes: u64) {
        let mut profile = ProjectProfile::new(&bench.repo);
        let seen = Observation {
            run_id: "earlier".to_string(),
            observed_at: "2030-01-01T00:00:00Z".to_string(),
            duration_s: 1.0,
            peak_bytes,
            cpu_user_s: 1.0,
            cpu_kernel_s: 1.0,
            incomplete: None,
        };
        profile.learn("plan", seen);
        let id = dokimasia::config::project_id(&bench.repo);
        profile.save(&bench.home, &id).unwrap();
    }

    fn run_files(home: &Path) -> BTreeSet<PathBuf> {
        written(&home.join("runs")).collect()
    }

    fn conforms(envelope: &Value) {
        let schema = dokimasia::schema::schema_for("gate").unwrap();
        admission::check(&schema, &schema, envelope).unwrap_or_else(|why| panic!("{why}"));
    }

    /// The memory figures of a refusal carrying `code`.
    fn refused_for<'a>(ran: &'a Ran, code: &str) -> &'a Value {
        assert_eq!(ran.code, 5, "{}", ran.envelope);
        assert_eq!(ran.envelope["result"], Value::Null, "{}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(
            reason.starts_with(&format!("gate busy [{code}]")),
            "{reason}"
        );
        assert!(reason.contains("committed memory"), "{reason}");
        assert_eq!(ran.envelope["admission"]["reason_code"], code);
        conforms(&ran.envelope);
        &ran.envelope["admission"]["memory"]
    }

    #[test]
    fn a_gate_under_a_budget_reports_what_its_admission_compared() {
        let bench = Bench::new("budget-report", &one_step());
        budget(&bench.home, 90);

        let first = bench.run(&["gate", "--no-lot"]);
        assert_eq!(first.code, 0, "{}", first.envelope);
        let memory = &first.envelope["admission"]["memory"];
        assert_eq!(memory["budget_check"], "skipped_first_project");
        assert_eq!(memory["physical_check"], "skipped_first_project");
        assert_eq!(first.envelope["admission"]["reason_code"], Value::Null);
        let warnings = first.envelope["warnings"].to_string();
        assert!(warnings.contains("first measurement"), "{warnings}");
        conforms(&first.envelope);

        let second = bench.run(&["gate", "--no-lot"]);
        assert_eq!(second.code, 0, "{}", second.envelope);
        let memory = &second.envelope["admission"]["memory"];
        assert_eq!(memory["budget_check"], "passed", "{memory}");
        assert_eq!(memory["physical_check"], "passed", "{memory}");
        assert_eq!(memory["estimate_quality"], "complete", "{memory}");
        let learned = profile(&bench.home, &second.envelope);
        let plan = memory["profile_fingerprint"].as_str().unwrap();
        assert!(learned["plans"][plan].is_object(), "{learned}");
        let warnings = second.envelope["warnings"].to_string();
        assert!(!warnings.contains("memory"), "{warnings}");
        assert_eq!(samples(&bench.home), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_gate_too_big_for_the_machine_is_refused_at_once_and_leaves_no_run() {
        let bench = Bench::new("budget-hopeless", &one_step());
        budget(&bench.home, 1);
        let refused = |peak_bytes: u64| {
            measured(&bench, peak_bytes);
            let started = Instant::now();
            let ran = bench.run(&["gate", "--no-lot", "--wait", "120"]);
            // Well under `--wait`: a gate ending would change nothing.
            assert!(started.elapsed() < Duration::from_secs(60), "{}", ran.code);
            assert_eq!(run_files(&bench.home), BTreeSet::new());
            assert_eq!(samples(&bench.home), Vec::<PathBuf>::new());
            ran
        };

        let both = refused(share(200));
        let memory = refused_for(&both, "oom");
        assert_eq!(memory["budget_check"], "failed", "{memory}");
        assert_eq!(memory["physical_check"], "failed", "{memory}");
        let reason = both.envelope["reason"].as_str().unwrap();
        assert!(reason.contains("budget"), "{reason}");

        let over = refused(share(2));
        let memory = refused_for(&over, "budget");
        assert_eq!(memory["budget_check"], "failed", "{memory}");
        assert_eq!(memory["physical_check"], "passed", "{memory}");
        assert_eq!(memory["estimate_bytes"], share(2));
    }

    #[test]
    fn a_running_gate_counts_against_the_budget_of_the_next_one() {
        let bench = Bench::new("budget-held", &one_step());
        let other = Bench {
            repo: Bench::new("budget-held-other", &one_step()).repo,
            home: bench.home.clone(),
        };
        budget(&bench.home, 10);
        measured(&bench, share(6));
        measured(&other, share(6));
        let holder = Holder::start(&bench);
        let held = run_files(&bench.home);

        let started = Instant::now();
        let ran = other.run(&["gate", "--no-lot", "--wait", "1"]);
        assert!(started.elapsed() >= Duration::from_secs(1));
        let memory = refused_for(&ran, "budget");
        assert_eq!(memory["reserved_bytes"], share(6), "{memory}");
        assert_eq!(memory["unmeasured_active"], 0, "{memory}");
        assert_eq!(memory["missing_snapshot_active"], 0, "{memory}");
        assert!(memory["wait_ms"].as_u64().unwrap() >= 1000, "{memory}");
        assert_eq!(run_files(&bench.home), held);
        // One line for the whole wait, and none for a refusal nothing waits for.
        for (args, lines) in [
            (&["gate", "--no-lot", "--wait", "1"][..], 1),
            (&["gate", "--no-lot"][..], 0),
        ] {
            let (code, stderr) = other.bare(args);
            assert_eq!(code, 5, "{stderr}");
            assert_eq!(
                stderr.matches("dokimasia: waiting:").count(),
                lines,
                "{stderr}"
            );
        }

        assert_eq!(holder.release(), 0);
        let ran = other.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 0, "{}", ran.envelope);
        let warnings = ran.envelope["warnings"].to_string();
        assert!(warnings.contains("highest peak"), "{warnings}");
    }

    #[test]
    fn ctrl_c_interrupts_a_gate_waiting_for_memory_and_leaves_no_place() {
        use std::io::{BufRead, BufReader};
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let bench = Bench::new("budget-ctrl-c", &one_step());
        let other = Bench {
            repo: Bench::new("budget-ctrl-c-other", &one_step()).repo,
            home: bench.home.clone(),
        };
        budget(&bench.home, 10);
        measured(&bench, share(6));
        measured(&other, share(6));
        let holder = Holder::start(&bench);
        let held = run_files(&bench.home);
        let signal = bench.home.join("signal.pids");
        let json = bench.home.with_file_name("waited.json");
        // Its own hidden console: the Ctrl-C reaches the helper and the waiting gate only.
        let mut helper = Command::new(probe_exe())
            .args(["console-events", "clear"])
            .arg(&signal)
            .args(["1", "c"])
            .arg(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(&json)
            .args(["gate", "--no-lot", "--wait", "60"])
            .current_dir(&other.repo)
            .env("DOKIMASIA_HOME", &other.home)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The gate says so once it has compared and before it sleeps.
        let mut heard = BufReader::new(helper.stderr.take().unwrap());
        let mut said = String::new();
        while !said.contains("dokimasia: waiting: budget: ") {
            assert_ne!(heard.read_line(&mut said).unwrap(), 0, "{said}");
        }
        fs::write(&signal, "0 0\n").unwrap();
        heard.read_to_string(&mut said).unwrap();
        let output = helper.wait_with_output().unwrap();
        let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
        assert_eq!(code, "130", "{said}");

        let envelope: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        // What it was waiting on when the interrupt came.
        assert_eq!(
            envelope["admission"]["memory"]["budget_check"], "failed",
            "{envelope}"
        );
        assert_eq!(run_files(&bench.home), held);
        let places: Vec<String> = fs::read_dir(bench.home.join("admission").join("gates"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(places, [format!("{}.json", holder.run_id)]);
        assert_eq!(samples(&bench.home).len(), 1);
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn a_memory_profile_that_cannot_be_read_stops_a_gate_under_a_budget() {
        let bench = Bench::new("budget-broken", &one_step());
        budget(&bench.home, 50);
        measured(&bench, share(1));
        let id = dokimasia::config::project_id(&bench.repo);
        let path = dokimasia::gate_memory::profile_path(&bench.home, &id).unwrap();
        fs::write(&path, "{").unwrap();

        let ran = bench.run(&["gate", "--no-lot"]);
        assert_eq!(ran.code, 3, "{}", ran.envelope);
        let reason = ran.envelope["reason"].as_str().unwrap();
        assert!(reason.contains("memory profile"), "{reason}");
        assert_eq!(run_files(&bench.home), BTreeSet::new());
    }

    fn conforms_as(target: &str, envelope: &Value) {
        let schema = dokimasia::schema::schema_for(target).unwrap();
        admission::check(&schema, &schema, envelope).unwrap_or_else(|why| panic!("{why}"));
    }

    fn view(bench: &Bench) -> Ran {
        let ran = bench.run(&["gate", "status"]);
        assert_eq!(ran.envelope["schema"], "dokimasia.gate-status/1");
        assert!(ran.stdout.len() <= 20, "{:?}", ran.stdout);
        conforms_as("gate-status", &ran.envelope);
        ran
    }

    #[test]
    fn a_running_gate_reads_the_same_from_the_home_view_its_status_and_doctor() {
        let bench = Bench::new("view", &one_step());
        budget(&bench.home, 90);
        // Looking creates nothing; an export takes the publication lock and so its folder.
        assert_eq!(bench.bare(&["gate", "status"]).0, 0);
        assert!(!bench.home.join("admission").exists());
        let empty = view(&bench);
        assert_eq!(empty.code, 0, "{}", empty.envelope);
        assert_eq!(empty.envelope["result"]["active_count"], 0);
        assert_eq!(empty.envelope["result"]["reserved_bytes"], 0);

        measured(&bench, share(6));
        let release = bench.repo.with_extension("release");
        bench.configure(&format!(
            "[gate]\nsteps = [{}]\n",
            step("hold", &["wait-file", release.to_str().unwrap(), "60"])
        ));
        let export = bench.home.with_file_name("held.json");
        let args = ["--json", export.to_str().unwrap(), "gate", "--no-lot"];
        let holder = Holder::over(&bench, &args, release);
        status_while(&bench, &holder.run_id, "hold");

        // The peak is there with the first sample taken once a command ran.
        let deadline = Instant::now() + Duration::from_secs(30);
        let running = loop {
            let ran = view(&bench);
            if ran.envelope["result"]["gates"][0]["observed_peak_bytes"].is_u64() {
                break ran;
            }
            assert!(Instant::now() < deadline, "{}", ran.envelope);
            sleep(Duration::from_millis(100));
        };
        assert_eq!(running.code, 5, "{}", running.envelope);
        let state = &running.envelope["result"];
        assert_eq!(state["active_count"], 1, "{state}");
        assert_eq!(state["reserved_bytes"], share(6), "{state}");
        assert_eq!(state["budget_percent"], 90, "{state}");
        let gate = &state["gates"][0];
        assert_eq!(gate["run_id"], holder.run_id.as_str(), "{state}");
        assert_eq!(gate["owner_state"], "alive", "{state}");
        assert_eq!(gate["estimate_bytes"], share(6), "{state}");
        assert_eq!(gate["resources"]["stale"], false, "{state}");
        assert_eq!(gate["phase"], "hold", "{state}");
        assert!(
            running.stdout.iter().any(|l| l.starts_with(&holder.run_id)),
            "{:?}",
            running.stdout
        );

        let status = bench.run(&["gate", "status", &holder.run_id]);
        assert_eq!(status.code, 5, "{}", status.envelope);
        let resources = &status.envelope["resources"];
        assert_eq!(resources["estimate_bytes"], share(6), "{resources}");
        assert_eq!(resources["measurement_complete"], false, "{resources}");
        assert_eq!(resources["workload_complete"], false, "{resources}");
        assert!(resources["sample_age_ms"].is_u64(), "{resources}");
        let admitted = &status.envelope["admission"]["memory"];
        assert_eq!(admitted["estimate_bytes"], share(6), "{admitted}");
        assert_eq!(admitted["budget_check"], "passed", "{admitted}");
        assert!(
            status
                .stdout
                .iter()
                .any(|l| l.starts_with("committed memory")),
            "{:?}",
            status.stdout
        );
        conforms(&status.envelope);

        let doctor = bench.run(&["doctor"]);
        let seen = &doctor.envelope["result"]["gate_admission"];
        for total in [
            "active_count",
            "reserved_bytes",
            "unmeasured_active",
            "missing_snapshot_active",
            "budget_bytes",
        ] {
            assert_eq!(seen[total], state[total], "{total}: {seen}");
        }
        assert_eq!(seen["gates"][0]["phase"], "hold", "{seen}");
        conforms_as("doctor", &doctor.envelope);

        let (code, stderr) = bench.bare(&["--json", export.to_str().unwrap(), "gate", "status"]);
        assert_eq!(code, 5, "{stderr}");
        assert!(stderr.contains("[output]"), "{stderr}");
        assert!(!export.exists());

        assert_eq!(holder.release(), 0);
        assert_eq!(view(&bench).code, 0);
    }

    #[test]
    fn a_gate_still_installing_is_already_listed() {
        let bench = Bench::new("view-preparing", "");
        let release = bench.repo.with_extension("release");
        bench.configure(&format!(
            "[workspace]\ninstall = [{}]\n{}",
            step("deps", &["wait-file", release.to_str().unwrap(), "60"]),
            one_step()
        ));
        let holder = Holder::over(&bench, &["gate", "--no-lot"], release);
        status_while(&bench, &holder.run_id, "deps");

        let seen = view(&bench);
        assert_eq!(seen.code, 5, "{}", seen.envelope);
        let listed = &seen.envelope["result"]["gates"][0];
        assert_eq!(listed["run_id"], holder.run_id.as_str(), "{listed}");
        assert_eq!(listed["phase"], "deps", "{listed}");
        assert_eq!(holder.release(), 0);
    }

    #[test]
    fn a_gate_removing_its_folder_is_still_listed_with_no_phase() {
        let bench = Bench::new("view-cleanup", &one_step());
        let root = scratch("view-cleanup-root");
        let [removing, release, removed] =
            ["removing", "release", "removed.log"].map(|name| bench.home.join(name));
        fs::write(
            bench.home.join("config.toml"),
            format!(
                "[scratch]\ncreate = [{p}, 'scratch-create', '{}']\n\
                 remove = [{p}, 'scratch-remove-held', '{}', '{}', '{}']\n",
                root.display(),
                removing.display(),
                release.display(),
                removed.display(),
                p = probe()
            ),
        )
        .unwrap();
        let mut gate = bench.spawn(&["gate", "--no-lot"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !removing.exists() {
            assert!(Instant::now() < deadline, "the removal never started");
            sleep(Duration::from_millis(20));
        }

        let seen = view(&bench);
        assert_eq!(seen.code, 5, "{}", seen.envelope);
        let listed = &seen.envelope["result"]["gates"][0];
        assert!(listed["observed_peak_bytes"].is_u64(), "{listed}");
        assert_eq!(listed.get("phase"), None, "{listed}");
        fs::write(&release, "").unwrap();
        assert_eq!(gate.wait().unwrap().code(), Some(0));
    }

    #[test]
    fn a_finished_gate_reports_what_it_took_and_an_older_verdict_still_reads() {
        let bench = Bench::new("final-resources", &one_step());
        let first = bench.run(&["gate", "--no-lot"]);
        assert_eq!(first.code, 0, "{}", first.envelope);
        let resources = &first.envelope["resources"];
        assert_eq!(resources["availability"], "measured", "{resources}");
        assert!(resources["peak_memory_bytes"].as_u64() > Some(0));
        assert_eq!(resources["measurement_complete"], true, "{resources}");
        assert_eq!(resources["workload_complete"], true, "{resources}");
        assert_eq!(resources["estimate_bytes"], Value::Null, "{resources}");
        assert_eq!(resources["over_estimate_bytes"], Value::Null);
        assert!(
            first
                .stdout
                .iter()
                .any(|l| l.starts_with("committed memory")),
            "{:?}",
            first.stdout
        );
        conforms(&first.envelope);

        let second = bench.run(&["gate", "--no-lot"]);
        let resources = &second.envelope["resources"];
        assert_eq!(
            resources["estimate_bytes"], first.envelope["resources"]["peak_memory_bytes"],
            "{resources}"
        );
        assert_eq!(resources["estimate_quality"], "complete", "{resources}");
        assert!(resources["over_estimate_bytes"].is_u64(), "{resources}");

        let id = run_id(&second);
        let mut older = second.envelope.clone();
        older.as_object_mut().unwrap().remove("resources");
        older.as_object_mut().unwrap().remove("admission");
        fs::write(bench.runs(&id, "verdict.json"), older.to_string()).unwrap();
        let read = bench.run(&["gate", "status", &id]);
        assert_eq!(read.code, 0, "{}", read.envelope);
        assert_eq!(read.envelope, older);
        conforms(&read.envelope);

        bench.configure(&format!(
            "[workspace]\ninstall = [{}]\n[gate]\nsteps = [{}]\n",
            step("deps", &["exit", "1"]),
            step("skipped", &["exit", "0"])
        ));
        let cut = bench.run(&["gate", "--no-lot"]);
        let resources = &cut.envelope["resources"];
        assert_eq!(resources["measurement_complete"], true, "{resources}");
        assert_eq!(resources["workload_complete"], false, "{resources}");
    }

    #[test]
    fn the_home_view_after_a_crash_lists_nothing_and_removes_nothing() {
        let bench = Bench::new("view-crash", &one_step());
        let mut holder = Holder::start(&bench);
        status_while(&bench, &holder.run_id, "hold");
        holder.child.kill().unwrap();
        holder.child.wait().unwrap();
        let place = bench
            .home
            .join("admission")
            .join("gates")
            .join(format!("{}.json", holder.run_id));

        let after = view(&bench);
        assert_eq!(after.code, 0, "{}", after.envelope);
        assert_eq!(after.envelope["result"]["active_count"], 0);
        assert!(place.is_file());
        let crashed = bench.run(&["gate", "status", &holder.run_id]);
        assert_eq!(crashed.code, 130, "{}", crashed.envelope);
        assert_eq!(crashed.envelope["reason"], "process-disappeared");
        conforms(&crashed.envelope);
    }

    #[test]
    fn a_home_view_of_places_that_cannot_be_read_is_an_environment_error() {
        let bench = Bench::new("view-broken", &one_step());
        let gates = bench.home.join("admission").join("gates");
        fs::create_dir_all(&gates).unwrap();
        fs::write(
            gates.join("r.json"),
            r#"{"protocol_version":99,"run_id":"r"}"#,
        )
        .unwrap();
        let (code, stderr) = bench.bare(&["gate", "status"]);
        assert_eq!(code, 3, "{stderr}");
        assert!(stderr.contains("protocol_version 99"), "{stderr}");
    }
}
