mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::scratch;
use serde_json::{Value, json};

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

fn config(workflow: &str) -> String {
    format!(
        "schema = 1\n\n[ci]\nprovider = \"github\"\nworkflows = [\"{workflow}\"]\n\n\
         [hooks]\npush_reminder = true\nredirect = [\n\
         {{ match = \"\\\\breplay\\\\.sh\\\\b\", message = \"{workflow}: use the gate.\" }},\n\
         {{ match = \"--all\", message = \"{workflow}: run fewer steps.\" }},\n]\n"
    )
}

fn repository(path: &Path, config_text: Option<&str>) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    if let Some(text) = config_text {
        fs::write(path.join("dokimasia.toml"), text).unwrap();
    }
    fs::write(path.join("file.txt"), "content").unwrap();
    git(path, &["add", "-A"]);
    git(path, &["commit", "-q", "-m", "base"]);
}

fn slashed(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// Two client repositories and a state home: `client one` with a space in its name, and
/// `other`, both with a config naming their own workflow.
struct Bench {
    top: PathBuf,
    client: PathBuf,
    other: PathBuf,
    home: PathBuf,
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn silent(&self) -> bool {
        self.stdout.is_empty() && self.stderr.is_empty()
    }

    fn context(&self, event: &str) -> String {
        assert_eq!((self.code, self.stderr.as_str()), (0, ""));
        let value: Value =
            serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {:?}", self.stdout));
        assert_eq!(value.as_object().unwrap().len(), 1, "{value}");
        let output = value["hookSpecificOutput"].as_object().unwrap();
        assert_eq!(output.len(), 2, "{value}");
        assert_eq!(output["hookEventName"], event);
        output["additionalContext"].as_str().unwrap().to_string()
    }
}

fn next_id() -> String {
    static IDS: AtomicUsize = AtomicUsize::new(0);
    format!("toolu_{}", IDS.fetch_add(1, Ordering::Relaxed))
}

fn payload(event: &str, cwd: &Path, command: &str, id: &str) -> Value {
    let mut value = json!({
        "session_id": "s",
        "cwd": cwd,
        "hook_event_name": event,
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "tool_use_id": id,
    });
    if event == "PostToolUse" {
        value["tool_response"] = json!({ "stdout": "", "stderr": "", "interrupted": false });
    }
    value
}

impl Bench {
    fn new(name: &str) -> Bench {
        let top = scratch(name);
        let bench = Bench {
            client: top.join("client one"),
            other: top.join("other"),
            home: top.join("home"),
            top,
        };
        repository(&bench.client, Some(&config("client-build")));
        repository(&bench.other, Some(&config("other-build")));
        bench
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dokimasia"));
        command
            .arg("hook")
            .args(args)
            .current_dir(&self.top)
            .env("DOKIMASIA_HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args).spawn().unwrap()
    }

    fn raw(&self, args: &[&str], input: &[u8]) -> Ran {
        finish(self.spawn(args), input)
    }

    fn send(&self, event: &str, input: &Value) -> Ran {
        self.raw(&[event], input.to_string().as_bytes())
    }

    fn pre(&self, cwd: &Path, command: &str) -> Ran {
        self.send(
            "PreToolUse",
            &payload("PreToolUse", cwd, command, &next_id()),
        )
    }

    fn post(&self, cwd: &Path, command: &str) -> Ran {
        self.send(
            "PostToolUse",
            &payload("PostToolUse", cwd, command, &next_id()),
        )
    }

    fn reminded(&self, ran: &Ran, workflow: &str, count: usize) {
        let context = ran.context("PostToolUse");
        assert!(
            context.contains(&format!("workflows watched there: {workflow}.")),
            "{context}"
        );
        assert!(context.contains("dokimasia ci status --wait"), "{context}");
        assert!(
            context.ends_with(&format!("Pushes since the last CI read: {count}.")),
            "{context}"
        );
    }
}

fn finish(mut child: Child, input: &[u8]) -> Ran {
    // A refused argument exits before reading, which breaks the pipe.
    child.stdin.take().unwrap().write_all(input).ok();
    let output = child.wait_with_output().unwrap();
    Ran {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn internal_errors_exit_0_and_print_nothing() {
    let bench = Bench::new("hook-errors");
    let good = payload("PostToolUse", &bench.client, "git push", "toolu_x").to_string();
    let broken = bench.top.join("broken");
    repository(&broken, Some("schema = ["));
    let unconfigured = bench.top.join("unconfigured");
    repository(&unconfigured, None);
    let plain = bench.top.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let post = |cwd: &Path| payload("PostToolUse", cwd, "git push", &next_id()).to_string();

    let cases: Vec<(Vec<&str>, String)> = vec![
        (vec![], good.clone()),
        (vec!["Stop"], good.clone()),
        (vec!["PostToolUse", "extra"], good.clone()),
        (vec!["--help"], good.clone()),
        (vec!["--json", "x", "PostToolUse"], good.clone()),
        (vec!["PostToolUse"], String::new()),
        (vec!["PostToolUse"], "not json".into()),
        (vec!["PostToolUse"], "{}".into()),
        (vec!["PostToolUse"], post(&broken)),
        (vec!["PostToolUse"], post(&unconfigured)),
        (vec!["PostToolUse"], post(&plain)),
        (vec!["PostToolUse"], post(&bench.top.join("absent"))),
        (vec!["PostToolUse"], post(Path::new("client one"))),
    ];
    for (args, input) in &cases {
        let ran = bench.raw(args, input.as_bytes());
        assert!(
            ran.code == 0 && ran.silent(),
            "{args:?} {input}: {} {:?} {:?}",
            ran.code,
            ran.stdout,
            ran.stderr
        );
    }
    assert!(!bench.home.exists(), "a refused call wrote state");
}

#[test]
fn unusable_state_directory_is_silent() {
    let bench = Bench::new("hook-state-file");
    fs::write(&bench.home, "a file where the state directory goes").unwrap();
    let ran = bench.post(&bench.client, "git push");
    assert!(
        ran.code == 0 && ran.silent(),
        "{}{}",
        ran.stdout,
        ran.stderr
    );
}

#[test]
fn a_stdin_left_open_does_not_hang_the_call() {
    let bench = Bench::new("hook-open-stdin");
    let mut child = bench.spawn(&["PostToolUse"]);
    let held = child.stdin.take().unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < Duration::from_secs(9), "still running");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(held);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn dash_c_arguments_apply_in_order_and_name_the_client() {
    let bench = Bench::new("hook-dash-c");
    let command = format!(
        "git -C \"{}\" -C 'client one' push origin main",
        slashed(&bench.top)
    );
    bench.reminded(&bench.post(&bench.other, &command), "client-build", 1);
    bench.reminded(&bench.post(&bench.client, "git push"), "client-build", 2);
    bench.reminded(&bench.post(&bench.other, "git push"), "other-build", 1);
    let relative = bench.post(&bench.other, "git -C .. -C \"client one\" push");
    bench.reminded(&relative, "client-build", 3);
}

#[cfg(windows)]
#[test]
fn a_git_bash_drive_path_names_the_client() {
    let bench = Bench::new("hook-msys");
    let windows = slashed(&bench.client);
    let (drive, below) = windows.split_once(":/").unwrap();
    let command = format!("git -C \"/{}/{below}\" push", drive.to_lowercase());
    bench.reminded(&bench.post(&bench.other, &command), "client-build", 1);
}

#[test]
fn the_config_is_searched_up_to_the_client_root_only() {
    let bench = Bench::new("hook-subdir");
    let below = bench.client.join("src").join("deep");
    fs::create_dir_all(&below).unwrap();
    bench.reminded(&bench.post(&below, "git push"), "client-build", 1);

    let nested = bench.client.join("vendored");
    repository(&nested, None);
    let ran = bench.post(&nested, "git push");
    assert!(ran.silent(), "{}", ran.stdout);
}

#[test]
fn pushes_inside_a_plain_and_chain_are_counted() {
    let bench = Bench::new("hook-chain");
    let chain = "git add . && git commit -m \"first line\nsecond line\" && git push 2>&1";
    bench.reminded(&bench.post(&bench.client, chain), "client-build", 1);
    let split = "git add . &&\n  git push >push.log && git push --tags 2>/dev/null";
    bench.reminded(&bench.post(&bench.client, split), "client-build", 3);
    let targeted = "npm test && git -C ../other push";
    bench.reminded(&bench.post(&bench.client, targeted), "other-build", 1);
}

#[test]
fn a_commit_message_from_a_quoted_heredoc_keeps_the_push_readable() {
    let bench = Bench::new("hook-heredoc");
    let commit = "git add file.txt && git commit -m \"$(cat <<'EOF'\n\
                  Say what changed\n\n\
                  A body with \"quotes\", $(rm x), `y` and && cd .. in it.\n\n\
                  Co-Authored-By: Agent <noreply@example.com>\n\
                  EOF\n\
                  )\" && git push";
    bench.reminded(&bench.post(&bench.client, commit), "client-build", 1);

    for command in [
        commit.replace("<<'EOF'", "<<EOF"),
        commit.replace("$(cat ", "$(tac "),
        "git push \"$(cat <<'EOF'\norigin\nEOF\n)\"".to_string(),
        "git commit -m x && git push -o \"$(cat <<'EOF'\nci.skip\nEOF\n)\"".to_string(),
        "git -C \"$(cat <<'EOF'\n..\nEOF\n)\" push".to_string(),
    ] {
        let ran = bench.post(&bench.client, &command);
        assert!(ran.code == 0 && ran.silent(), "{command}: {}", ran.stdout);
    }
}

#[test]
fn commands_that_push_nothing_or_hide_their_target_stay_silent() {
    let bench = Bench::new("hook-silent");
    for command in [
        "git status",
        "echo git push",
        "git commit -m 'git push'",
        "git push --dry-run",
        "git push -n origin main",
        "cd ../other && git push",
        "git add . && pushd ../other && git push",
        "git push && cd ..",
        "git push | tail -3",
        "git push || true",
        "git push; echo done",
        "git push\necho done",
        "git push &",
        "(git push)",
        "git commit -m \"$(date)\" && git push",
        "GIT_DIR=../other/.git git push",
        "export GIT_WORK_TREE=.. && git push",
        "git --git-dir=../other/.git push",
        "git --work-tree .. push",
        "git -c core.worktree=.. push",
        "git -C \"$TARGET\" push",
        "git -C ../other push && git push",
    ] {
        let ran = bench.post(&bench.client, command);
        assert!(ran.code == 0 && ran.silent(), "{command}: {}", ran.stdout);
    }
    let mut background = payload("PostToolUse", &bench.client, "git push", "toolu_bg");
    background["tool_input"]["run_in_background"] = json!(true);
    let answers = [
        json!({ "stdout": "", "stderr": "Everything up-to-date\n", "interrupted": false }),
        json!({ "stdout": "Everything up-to-date\n", "stderr": "", "interrupted": false }),
        json!({ "stdout": "", "stderr": "", "interrupted": true }),
        json!({ "stdout": "", "stderr": "", "interrupted": false, "backgroundTaskId": "b1" }),
        json!("Exit code 1"),
    ];
    let mut calls = vec![background];
    for (index, response) in answers.into_iter().enumerate() {
        let id = format!("toolu_r{index}");
        let mut call = payload("PostToolUse", &bench.client, "git push", &id);
        call["tool_response"] = response;
        calls.push(call);
    }
    for call in &calls {
        let ran = bench.send("PostToolUse", call);
        assert!(ran.code == 0 && ran.silent(), "{call}: {}", ran.stdout);
    }
    assert!(!bench.home.exists(), "a silent call wrote state");
}

#[test]
fn the_reminder_needs_both_the_switch_and_a_ci_section() {
    let bench = Bench::new("hook-switch");
    let ci = "schema = 1\n[ci]\nprovider = \"github\"\n";
    for text in [
        ci.to_string(),
        format!("{ci}[hooks]\npush_reminder = false\n"),
        "schema = 1\n[hooks]\npush_reminder = true\n".to_string(),
        format!("requires = \">=99\"\n{}", config("client-build")),
    ] {
        fs::write(bench.client.join("dokimasia.toml"), &text).unwrap();
        let ran = bench.post(&bench.client, "git push");
        assert!(ran.silent(), "{text}: {}", ran.stdout);
    }
    fs::write(
        bench.client.join("dokimasia.toml"),
        format!("{ci}ignore = [\"release\"]\n[hooks]\npush_reminder = true\n"),
    )
    .unwrap();
    bench.reminded(
        &bench.post(&bench.client, "git push"),
        "all except release",
        1,
    );
}

#[test]
fn the_output_of_a_chain_does_not_cancel_its_push() {
    let bench = Bench::new("hook-chain-output");
    let command = "git push && printf 'Everything up-to-date'";
    let mut call = payload("PostToolUse", &bench.client, command, "toolu_chain");
    call["tool_response"]["stdout"] = json!("Everything up-to-date");
    bench.reminded(&bench.send("PostToolUse", &call), "client-build", 1);
}

#[test]
fn no_reminder_when_every_listed_workflow_is_ignored() {
    let bench = Bench::new("hook-all-ignored");
    let file = bench.client.join("dokimasia.toml");
    let watched = config("client-build");
    let ignored = watched.replace("[hooks]", "ignore = [\"client-build\"]\n\n[hooks]");
    bench.reminded(&bench.post(&bench.client, "git push"), "client-build", 1);
    fs::write(&file, ignored).unwrap();
    let ran = bench.post(&bench.client, "git push");
    assert!(ran.code == 0 && ran.silent(), "{}", ran.stdout);
    fs::write(&file, watched).unwrap();
    bench.reminded(&bench.post(&bench.client, "git push"), "client-build", 2);
}

#[test]
fn a_thread_the_os_refuses_is_silent() {
    let bench = Bench::new("hook-no-thread");
    let input = payload("PostToolUse", &bench.client, "git push", "toolu_x").to_string();
    let mut command = bench.command(&["PostToolUse"]);
    // A stack no system can reserve makes every thread spawn fail.
    command.env("RUST_MIN_STACK", (usize::MAX / 4).to_string());
    let ran = finish(command.spawn().unwrap(), input.as_bytes());
    assert!(
        ran.code == 0 && ran.silent(),
        "{} {:?} {:?}",
        ran.code,
        ran.stdout,
        ran.stderr
    );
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
fn a_state_home_inside_a_client_repository_is_not_written() {
    let mut bench = Bench::new("hook-home-inside");
    let inside = bench.client.join(".state");
    let linked = bench.top.join("linked");
    link_dir(&linked, &bench.client);
    let linked_hooks = bench.top.join("linked-hooks");
    fs::create_dir_all(bench.client.join("held")).unwrap();
    fs::create_dir_all(&linked_hooks).unwrap();
    link_dir(&linked_hooks.join("hooks"), &bench.client.join("held"));
    let before = snapshot(&bench.client);

    let (client, other) = (bench.client.clone(), bench.other.clone());
    let calls = [
        (&inside, &client, "git push && sh replay.sh"),
        (&inside, &client, "git -C ../other push"),
        (&inside, &client, "git -C ../other log --all"),
        (&inside, &other, "git -C \"../client one\" push"),
        (&inside, &other, "git -C \"../client one\" log --all"),
        (&linked.join(".state"), &client, "git push && sh replay.sh"),
        (&linked_hooks, &client, "git push && sh replay.sh"),
    ];
    for (home, cwd, command) in calls {
        bench.home = home.clone();
        for ran in [bench.pre(cwd, command), bench.post(cwd, command)] {
            assert!(
                ran.code == 0 && ran.silent(),
                "{} {command}: {}",
                home.display(),
                ran.stdout
            );
        }
        assert!(snapshot(&client) == before, "{} {command}", home.display());
    }
    assert!(!inside.exists());
    let status = Command::new("git")
        .arg("-C")
        .arg(&client)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(String::from_utf8_lossy(&status.stdout), "");
}

#[test]
fn a_state_home_inside_the_git_dirs_of_a_linked_worktree_is_not_written() {
    let mut bench = Bench::new("hook-home-worktree");
    let tree = bench.top.join("tree");
    git(
        &bench.client,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    let common = bench.client.join(".git");
    let git_dir = common.join("worktrees").join("tree");
    assert!(git_dir.is_dir());

    for home in [git_dir.join("state"), common.join("state")] {
        bench.home = home.clone();
        for ran in [
            bench.pre(&tree, "git push && sh replay.sh"),
            bench.post(&tree, "git push && sh replay.sh"),
        ] {
            assert!(
                ran.code == 0 && ran.silent(),
                "{}: {}",
                home.display(),
                ran.stdout
            );
        }
        assert!(!home.exists(), "{}", home.display());
    }
}

#[test]
fn one_call_is_answered_once_per_event() {
    let bench = Bench::new("hook-once");
    let command = "git push && sh replay.sh";
    let pre = payload("PreToolUse", &bench.client, command, "toolu_same");
    let post = payload("PostToolUse", &bench.client, command, "toolu_same");
    assert_eq!(
        bench.send("PreToolUse", &pre).context("PreToolUse"),
        "client-build: use the gate."
    );
    bench.reminded(&bench.send("PostToolUse", &post), "client-build", 1);
    assert!(bench.send("PreToolUse", &pre).silent());
    assert!(bench.send("PostToolUse", &post).silent());
    bench.reminded(&bench.post(&bench.client, "git push"), "client-build", 2);
}

#[test]
fn simultaneous_calls_for_one_id_answer_once() {
    let bench = Bench::new("hook-parallel");
    let input = payload("PostToolUse", &bench.client, "git push", "toolu_twice").to_string();
    for round in 0..5 {
        let input = input.replace("toolu_twice", &format!("toolu_round{round}"));
        let children: Vec<Child> = (0..6).map(|_| bench.spawn(&["PostToolUse"])).collect();
        let answers: Vec<Ran> = std::thread::scope(|scope| {
            let threads: Vec<_> = children
                .into_iter()
                .map(|child| scope.spawn(|| finish(child, input.as_bytes())))
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let answered: Vec<&Ran> = answers.iter().filter(|ran| !ran.silent()).collect();
        assert_eq!(answered.len(), 1, "round {round}");
        bench.reminded(answered[0], "client-build", round + 1);
    }
}

#[test]
fn only_the_last_50_calls_are_remembered() {
    let bench = Bench::new("hook-window");
    let pre = |id: &str| payload("PreToolUse", &bench.client, "sh replay.sh", id);
    assert!(!bench.send("PreToolUse", &pre("toolu_first")).silent());
    for index in 0..49 {
        assert!(
            !bench
                .send("PreToolUse", &pre(&format!("toolu_{index}")))
                .silent()
        );
    }
    assert!(bench.send("PreToolUse", &pre("toolu_first")).silent());
    assert!(!bench.send("PreToolUse", &pre("toolu_51st")).silent());
    assert!(!bench.send("PreToolUse", &pre("toolu_first")).silent());
}

#[test]
fn redirect_rules_answer_the_commands_they_match() {
    let bench = Bench::new("hook-redirect");
    let context = |cwd: &Path, command: &str| bench.pre(cwd, command).context("PreToolUse");
    assert_eq!(
        context(&bench.client, "sh replay.sh"),
        "client-build: use the gate."
    );
    assert_eq!(
        context(&bench.client, "sh replay.sh --all"),
        "client-build: use the gate.\nclient-build: run fewer steps."
    );
    assert_eq!(
        context(&bench.client, "cd ../other && sh replay.sh | tail"),
        "client-build: use the gate."
    );
    assert_eq!(
        context(&bench.other, "git -C \"../client one\" log --all"),
        "client-build: run fewer steps."
    );
    for command in [
        "source ./replay.sh",
        "command sh replay.sh",
        "$SHELL replay.sh",
    ] {
        assert_eq!(
            context(&bench.client, command),
            "client-build: use the gate.",
            "{command}"
        );
    }
    repository(&bench.client.join("vendored"), None);
    for command in [
        "sh other.sh",
        "git status",
        "git -C vendored log --all",
        "git --git-dir=../other/.git log --all",
    ] {
        let ran = bench.pre(&bench.client, command);
        assert!(ran.code == 0 && ran.silent(), "{command}: {}", ran.stdout);
    }
}

/// Content of every file under `dir`, the index and the rest of `.git` included.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    files
}

#[test]
fn the_client_repository_is_left_as_found() {
    let bench = Bench::new("hook-untouched");
    // A newer file than the index entry is what a status-like git command would refresh.
    fs::write(bench.client.join("file.txt"), "content").unwrap();
    let before = snapshot(&bench.client);
    bench.reminded(&bench.post(&bench.client, "git push"), "client-build", 1);
    bench
        .pre(&bench.client, "sh replay.sh")
        .context("PreToolUse");
    assert!(snapshot(&bench.client) == before);
}
