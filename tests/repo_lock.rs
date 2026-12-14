//! What Windows does for the two exclusions between gates, measured through
//! `probe_repo_lock`. Needs `cargo build --examples`.
#![cfg(windows)]

mod common;

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::{probe_exe, scratch};

fn lock_probe() -> PathBuf {
    probe_exe().with_file_name("probe_repo_lock.exe")
}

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

/// A committed repository at `<top>/Repo`.
fn repository(top: &Path, config: &str) -> PathBuf {
    let repo = top.join("Repo");
    fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("dokimasia.toml"), config).unwrap();
    fs::write(repo.join("sub").join("a.txt"), "alpha\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    repo
}

/// The output of one probe run, without the line naming the mutex.
fn probe(home: &Path, args: &[&str]) -> Vec<String> {
    let output = Command::new(lock_probe())
        .args(args)
        .env("DOKIMASIA_HOME", home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "probe {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.starts_with("name "))
        .map(str::to_string)
        .collect()
}

fn one(home: &Path, args: &[&str]) -> String {
    let lines = probe(home, args);
    assert_eq!(lines.len(), 1, "{args:?}: {lines:?}");
    lines.into_iter().next().unwrap()
}

/// A probe that stays alive until released, killed if the test fails first.
struct Held {
    child: Child,
    out: BufReader<ChildStdout>,
    release: PathBuf,
    /// The first line it printed.
    first: String,
}

impl Held {
    /// `args` end with the mode's own arguments; the two flag files are appended.
    fn start(home: &Path, args: &[&str], flags: &Path) -> Held {
        let ready = flags.with_extension("ready");
        let release = flags.with_extension("release");
        let mut child = Command::new(lock_probe())
            .args(args)
            .arg(&ready)
            .arg(&release)
            .env("DOKIMASIA_HOME", home)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut held = Held {
            child,
            out,
            release,
            first: String::new(),
        };
        wait_for(&ready);
        loop {
            let mut line = String::new();
            assert_ne!(held.out.read_line(&mut line).unwrap(), 0, "no answer");
            if !line.starts_with("name ") {
                held.first = line.trim().to_string();
                return held;
            }
        }
    }

    /// Lets the probe finish and returns what it printed after its first line.
    fn finish(&mut self) -> String {
        fs::write(&self.release, "").unwrap();
        let mut rest = String::new();
        self.out.read_to_string(&mut rest).unwrap();
        assert!(self.child.wait().unwrap().success());
        rest.trim().to_string()
    }

    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "no {}", path.display());
        sleep(Duration::from_millis(10));
    }
}

/// A drive letter naming `dir`, removed on drop.
struct Subst(String);

impl Subst {
    fn new(dir: &Path) -> Subst {
        ('G'..='Z')
            .rev()
            .map(|letter| format!("{letter}:"))
            .filter(|drive| !Path::new(&format!("{drive}\\")).exists())
            .find(|drive| {
                Command::new("subst")
                    .arg(drive)
                    .arg(dir)
                    .status()
                    .unwrap()
                    .success()
            })
            .map(Subst)
            .expect("no free drive letter for subst")
    }
}

impl Drop for Subst {
    fn drop(&mut self) {
        let _ = Command::new("subst").args([&self.0, "/d"]).status();
    }
}

fn key(home: &Path, dir: &Path) -> String {
    let lines = probe(home, &["key", dir.to_str().unwrap()]);
    println!("{}: {lines:?}", dir.display());
    assert!(
        lines[2].contains("os error 5"),
        "std File::open on a directory: {}",
        lines[2]
    );
    lines[1].clone()
}

#[test]
fn every_alias_of_a_repository_has_its_key_and_every_clone_its_own() {
    let top = scratch("repo-key");
    let repo = repository(&top, "schema = 1\n");
    let worktree = top.join("worktree");
    git(
        &repo,
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
    );
    let junction = top.join("junction");
    let linked = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&repo)
        .output()
        .unwrap();
    assert!(linked.status.success(), "mklink /J");

    let own = key(&top, &repo);
    let aliases = [
        worktree,
        repo.join("sub"),
        PathBuf::from(repo.to_str().unwrap().to_uppercase()),
        junction,
    ];
    for alias in &aliases {
        assert_eq!(key(&top, alias), own, "{}", alias.display());
    }

    let clones = ["one", "two"].map(|name| {
        let clone = top.join(name);
        git(
            &top,
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        key(&top, &clone)
    });
    assert_ne!(clones[0], clones[1]);
    assert!(!clones.contains(&own));
}

#[test]
#[ignore = "maps a drive letter for the whole session, left behind if the test is killed: \
            run with `--test repo_lock -- --ignored subst`"]
fn a_subst_drive_gives_the_key_of_the_repository_behind_it() {
    let top = scratch("repo-key-subst");
    let repo = repository(&top, "schema = 1\n");
    let subst = Subst::new(&top);
    let alias = PathBuf::from(format!("{}\\Repo", subst.0));
    assert_eq!(key(&top, &alias), key(&top, &repo));
}

#[test]
fn the_repository_mutex_is_shared_across_homes_and_freed_on_release() {
    let top = scratch("repo-mutex");
    let repo = repository(&top, "schema = 1\n");
    let worktree = top.join("worktree");
    git(
        &repo,
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
    );
    let other = repository(&top.join("other"), "schema = 1\n");
    let [first, second] = ["home-1", "home-2"].map(|name| top.join(name));
    let [repo, worktree, other] = [&repo, &worktree, &other].map(|p| p.to_str().unwrap());

    let mut holder = Held::start(&first, &["mutex-hold", repo], &top.join("holder"));
    assert_eq!(holder.first, "taken");
    assert_eq!(one(&second, &["mutex-try", worktree]), "busy");
    assert_eq!(one(&second, &["mutex-try", other]), "taken");
    holder.finish();
    assert_eq!(one(&second, &["mutex-try", worktree]), "taken");
}

#[test]
fn a_killed_holder_is_reported_only_to_who_already_had_the_mutex_open() {
    let top = scratch("repo-mutex-killed");
    let repo = repository(&top, "schema = 1\n");
    let repo = repo.to_str().unwrap();

    let mut alone = Held::start(&top, &["mutex-hold", repo], &top.join("alone"));
    assert_eq!(alone.first, "taken");
    alone.kill();
    // The mutex dies with its last handle, so nothing tells of the death.
    assert_eq!(one(&top, &["mutex-try", repo]), "taken");

    let mut holder = Held::start(&top, &["mutex-hold", repo], &top.join("holder"));
    let mut watcher = Held::start(&top, &["mutex-watch", repo], &top.join("watcher"));
    assert_eq!(watcher.first, "busy");
    holder.kill();
    assert_eq!(watcher.finish(), "abandoned");
}

#[test]
fn shared_and_exclusive_holders_of_a_gate_lock_exclude_each_other() {
    let top = scratch("gate-lock");
    let home = top.join("home");
    let path = home.to_str().unwrap();

    let mut shared = Held::start(&top, &["lock-hold", path, "shared"], &top.join("shared"));
    assert_eq!(shared.first, "taken");
    assert_eq!(one(&top, &["lock-try", path, "shared"]), "taken");
    assert_eq!(one(&top, &["lock-try", path, "exclusive"]), "busy");
    // A lock file that cannot be renamed stays the one a later comer opens.
    assert!(fs::rename(home.join("gate.lock"), home.join("moved")).is_err());
    shared.finish();

    let mut exclusive = Held::start(&top, &["lock-hold", path, "exclusive"], &top.join("excl"));
    assert_eq!(exclusive.first, "taken");
    assert_eq!(one(&top, &["lock-try", path, "shared"]), "busy");
    exclusive.finish();

    let mut loose = Held::start(
        &top,
        &["lock-hold-share-delete", path, "shared"],
        &top.join("loose"),
    );
    fs::rename(home.join("gate.lock"), home.join("moved")).expect("delete sharing allows it");
    assert_eq!(one(&top, &["lock-try", path, "exclusive"]), "taken");
    loose.finish();
}

#[test]
#[ignore = "needs DOKIMASIA_OLD_BIN, a build that takes gate.lock exclusively"]
fn an_exclusive_only_build_and_a_shared_holder_exclude_each_other() {
    let old = PathBuf::from(env::var_os("DOKIMASIA_OLD_BIN").expect("DOKIMASIA_OLD_BIN"));
    let top = scratch("gate-lock-old");
    let flag = top.join("step.release");
    let config = format!(
        "schema = 1\n[gate]\nsteps = [{{ name = \"wait\", argv = ['{}', 'wait-file', '{}', '60'] }}]\n",
        probe_exe().display(),
        flag.display()
    );
    let repo = repository(&top, &config);
    let home = top.join("home");
    let path = home.to_str().unwrap();
    let gate = |extra: &[&str]| {
        Command::new(&old)
            .args(["gate", "--no-lot"])
            .args(extra)
            .current_dir(&repo)
            .env("DOKIMASIA_HOME", &home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let ended = |child: Child| {
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.code().unwrap(), text)
    };

    // Old holds, new comes.
    let running = gate(&[]);
    wait_for(&home.join("gate.lock.json"));
    assert_eq!(one(&top, &["lock-try", path, "shared"]), "busy");
    assert_eq!(one(&top, &["lock-try", path, "exclusive"]), "busy");
    fs::write(&flag, "").unwrap();
    let (code, text) = ended(running);
    assert_eq!(code, 0, "{text}");
    println!(
        "owner file after the run: {}",
        fs::read_to_string(home.join("gate.lock.json")).unwrap_or_else(|e| e.to_string())
    );

    // New holds shared, old comes: refused at once, or served once released.
    let mut shared = Held::start(&top, &["lock-hold", path, "shared"], &top.join("shared"));
    assert_eq!(shared.first, "taken");
    let (code, text) = ended(gate(&[]));
    println!("old against a shared holder: exit {code}: {}", text.trim());
    assert_eq!(code, 5, "{text}");
    let mut waiting = gate(&["--wait", "30"]);
    sleep(Duration::from_secs(2));
    assert!(waiting.try_wait().unwrap().is_none(), "it should wait");
    shared.finish();
    let (code, text) = ended(waiting);
    assert_eq!(code, 0, "{text}");
}
