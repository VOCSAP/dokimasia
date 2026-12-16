mod common;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::scratch;

const CONFIG: &str = "schema = 1\n\
    [gate]\nsteps = [{ name = \"ok\", argv = ['git', '--version'] }]\n\
    [mutate]\ntest_argv = ['git', '--version']\ntest_arg_pattern = '^t'\n\
    [affected]\ntests = ['t/**']\n\
    [ci]\nprovider = \"github\"\nworkflows = ['build']\n";

/// Every command that writes under the state home.
const COMMANDS: [&[&str]; 10] = [
    &["doctor"],
    &["lot", "freeze", "one", "a.txt"],
    &["lot", "check", "one"],
    &["gate", "--no-lot"],
    &["mutate", "--mutant", "a.txt:alpha=>beta", "--test", "t"],
    &["affected", "a.txt"],
    &["ci", "status"],
    &["mirror", "drop"],
    &["mirror", "list"],
    &["mirror", "drop", "--id", "absent-00000000"],
];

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

fn link_file(link: &Path, target: &Path) {
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, link).unwrap();
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).unwrap();
}

struct Bench {
    top: PathBuf,
    repo: PathBuf,
    /// An empty directory: the `PATH` of a run without git.
    empty: PathBuf,
}

impl Bench {
    fn new(name: &str) -> Bench {
        let top = scratch(name);
        let bench = Bench {
            repo: top.join("repo"),
            empty: top.join("empty"),
            top,
        };
        fs::create_dir_all(&bench.repo).unwrap();
        fs::create_dir_all(&bench.empty).unwrap();
        git(&bench.repo, &["init", "-q"]);
        fs::write(bench.repo.join("dokimasia.toml"), CONFIG).unwrap();
        fs::write(bench.repo.join("a.txt"), "alpha\n").unwrap();
        git(&bench.repo, &["add", "-A"]);
        git(&bench.repo, &["commit", "-q", "-m", "base"]);
        bench
    }

    fn path(&self, with_git: bool) -> OsString {
        match with_git {
            true => env::var_os("PATH").unwrap(),
            false => self.empty.clone().into_os_string(),
        }
    }

    /// Exit code and stderr.
    fn run(&self, cwd: &Path, home: &Path, with_git: bool, args: &[&str]) -> (i32, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .args(args)
            .current_dir(cwd)
            .env("DOKIMASIA_HOME", home)
            .env("PATH", self.path(with_git))
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// Every entry of the checkout outside `.git`, and what git reports about it.
    fn snapshot(&self) -> (Vec<PathBuf>, String) {
        let mut entries = Vec::new();
        let mut pending = vec![self.repo.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == ".git" {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                }
                entries.push(entry.path());
            }
        }
        entries.sort();
        let status = git(
            &self.repo,
            &[
                "status",
                "--porcelain",
                "--ignored",
                "--untracked-files=all",
            ],
        );
        (entries, status)
    }
}

#[test]
fn a_state_home_inside_the_checkout_is_refused_by_every_command_that_writes() {
    let bench = Bench::new("guard-home");
    let linked = bench.top.join("linked");
    link_dir(&linked, &bench.repo);
    let before = bench.snapshot();
    let mut failures = Vec::new();
    for home in [bench.repo.join(".state"), linked.join(".state")] {
        let reason = format!(
            "DOKIMASIA_HOME {} is inside the source checkout",
            home.display()
        );
        for args in COMMANDS {
            for with_git in [true, false] {
                let (code, stderr) = bench.run(&bench.repo, &home, with_git, args);
                if code != 2 || !stderr.contains(&reason) {
                    failures.push(format!("{args:?} git={with_git}: {code} {stderr}"));
                }
                if bench.snapshot() != before {
                    failures.push(format!("{args:?} git={with_git}: the checkout changed"));
                }
                assert!(failures.is_empty(), "{failures:#?}");
            }
        }
    }
}

#[test]
fn a_folder_of_the_state_home_that_links_into_the_checkout_is_refused() {
    let bench = Bench::new("guard-linked");
    for folder in [
        "runs",
        "lots",
        "work",
        "mirrors",
        "graph",
        "resources",
        "resources/gate",
        "admission/resources",
    ] {
        let name = folder.replace('/', "-");
        let held = bench.repo.join(&name);
        fs::create_dir_all(&held).unwrap();
        let home = bench.top.join(format!("home-{name}"));
        // `mklink` reads a `/` as the start of a switch.
        let link = folder
            .split('/')
            .fold(home.clone(), |path, part| path.join(part));
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        link_dir(&link, &held);
        let reason = format!(
            "{} is inside the source checkout",
            home.join(folder).display()
        );
        for args in COMMANDS {
            let (code, stderr) = bench.run(&bench.repo, &home, true, args);
            assert_eq!(code, 2, "{folder} {args:?}: {stderr}");
            assert!(stderr.contains(&reason), "{folder} {args:?}: {stderr}");
            assert_eq!(fs::read_dir(&held).unwrap().count(), 0, "{folder} {args:?}");
        }
    }
}

/// The reason names the directory the target lies in: that refusal, not a later failure.
/// The state home inside the checkout is tried too: its own refusal must not leave an envelope.
fn refused_json(bench: &Bench, cwd: &Path, target: &Path, args: &[&str]) {
    for home in [bench.top.join("home"), bench.repo.join(".state")] {
        for with_git in [true, false] {
            let mut all = vec!["--json", target.to_str().unwrap()];
            all.extend(args);
            let before = bench.snapshot();
            let (code, stderr) = bench.run(cwd, &home, with_git, &all);
            assert_eq!(code, 2, "{args:?} git={with_git}: {stderr}");
            assert!(
                stderr.contains("where dokimasia writes nothing"),
                "{args:?} git={with_git}: {stderr}"
            );
            assert!(!target.exists(), "{args:?} git={with_git}");
            assert!(!home.exists(), "{args:?} git={with_git}");
            assert_eq!(bench.snapshot(), before, "{args:?} git={with_git}");
        }
    }
}

#[test]
fn json_inside_the_checkout_is_refused_and_never_written() {
    let bench = Bench::new("guard-json");
    for args in COMMANDS {
        refused_json(&bench, &bench.repo, &bench.repo.join("out.json"), args);
    }
    // Outside `COMMANDS`: nothing under the state home, but the global `--json` still applies.
    for args in [&["schema", "bogus"][..], &["schema", "config"], &["help"]] {
        refused_json(&bench, &bench.repo, &bench.repo.join("out.json"), args);
    }
    refused_json(
        &bench,
        &bench.repo,
        &bench.repo.join(".git").join("out.json"),
        &["ci", "status"],
    );
    // A repository below the config: only the project root reaches the one around it.
    let vendored = bench.repo.join("vendored");
    fs::create_dir_all(&vendored).unwrap();
    git(&vendored, &["init", "-q"]);
    refused_json(
        &bench,
        &vendored,
        &bench.repo.join("out.json"),
        &["ci", "status"],
    );
}

/// The write lands on the name given, whatever that name links to: a link in the checkout is
/// refused as a place to write, and neither it nor what it points at is touched.
fn assert_link_refused(bench: &Bench, link: &Path, home: &Path, args: &[&str]) {
    let mut all = vec!["--json", link.to_str().unwrap()];
    all.extend(args);
    let linked = fs::read_link(link).unwrap();
    let before = bench.snapshot();
    let (code, stderr) = bench.run(&bench.repo, home, true, &all);
    assert_eq!(code, 2, "{args:?}: {stderr}");
    assert!(
        stderr.contains("where dokimasia writes nothing"),
        "{args:?}: {stderr}"
    );
    assert!(!home.exists(), "{args:?}");
    assert_eq!(fs::read_link(link).unwrap(), linked, "{args:?}");
    assert_eq!(bench.snapshot(), before, "{args:?}");
}

#[test]
fn json_naming_a_file_link_out_of_the_checkout_is_refused_and_the_link_kept() {
    let bench = Bench::new("guard-json-file-link");
    let outside = bench.top.join("outside.json");
    fs::write(&outside, "outside\n").unwrap();
    let link = bench.repo.join("out.json");
    link_file(&link, &outside);
    let home = bench.top.join("home");
    for args in COMMANDS {
        assert_link_refused(&bench, &link, &home, args);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{args:?}: the link was replaced"
        );
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            fs::canonicalize(&outside).unwrap(),
            "{args:?}"
        );
        assert_eq!(
            fs::read_to_string(&outside).unwrap(),
            "outside\n",
            "{args:?}"
        );
    }
}

#[test]
fn json_naming_a_directory_link_out_of_the_checkout_is_refused_and_the_target_left_empty() {
    let bench = Bench::new("guard-json-dir-link");
    let outside = bench.top.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let link = bench.repo.join("out");
    link_dir(&link, &outside);
    let home = bench.top.join("home");
    for args in COMMANDS {
        assert_link_refused(&bench, &link, &home, args);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{args:?}");
    }
}

#[test]
fn doctor_without_a_usable_state_home_writes_no_log_anywhere_in_the_checkout() {
    let bench = Bench::new("guard-no-home");
    fs::write(
        bench.repo.join("dokimasia.toml"),
        "schema = 1\ntoolchain = [{ name = \"missing\", probe = ['dokimasia-absent'], matches = 'x' }]\n",
    )
    .unwrap();
    fs::write(bench.repo.join(".gitignore"), "*.log\n").unwrap();
    let temp = bench.repo.join("tmp");
    fs::create_dir_all(&temp).unwrap();
    let state = || {
        let status = git(
            &bench.repo,
            &[
                "status",
                "--porcelain",
                "--ignored",
                "--untracked-files=all",
            ],
        );
        (bench.snapshot().0, status)
    };
    let before = state();

    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("doctor")
        .current_dir(&bench.repo)
        .env("DOKIMASIA_HOME", "relative-home")
        .envs(["TEMP", "TMP", "TMPDIR"].map(|key| (key, &temp)))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert_eq!(state(), before, "{stdout}");
    assert!(stdout.contains("log not written"), "{stdout}");
    assert!(stdout.contains("must be an absolute path"), "{stdout}");
}

#[test]
fn a_project_that_does_not_open_leaves_no_verdict_in_the_checkout() {
    let bench = Bench::new("guard-broken-config");
    fs::write(bench.repo.join("dokimasia.toml"), "not toml [").unwrap();
    let before = bench.snapshot();
    let home = bench.repo.join(".state");
    let (code, stderr) = bench.run(&bench.repo, &home, true, &["ci", "status"]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("is inside the source checkout"), "{stderr}");
    assert_eq!(bench.snapshot(), before);
}

/// A linked worktree of the bench, with its git dir and the one it shares.
fn linked_worktree(bench: &Bench) -> (PathBuf, PathBuf, PathBuf) {
    let tree = bench.top.join("tree");
    git(
        &bench.repo,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    let git_dir = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"]));
    assert!(!git_dir.starts_with(&tree));
    (tree, git_dir, bench.repo.join(".git"))
}

#[test]
fn json_inside_the_git_dirs_of_a_linked_worktree_is_refused() {
    let bench = Bench::new("guard-json-worktree");
    let (tree, git_dir, common) = linked_worktree(&bench);
    for dir in [git_dir, common] {
        refused_json(&bench, &tree, &dir.join("out.json"), &["ci", "status"]);
    }
}

fn assert_home_refused(bench: &Bench, cwd: &Path, home: &Path, args: &[&str], with_git: bool) {
    let (code, stderr) = bench.run(cwd, home, with_git, args);
    let reason = format!(
        "DOKIMASIA_HOME {} is inside the source checkout",
        home.display()
    );
    assert_eq!(code, 2, "{args:?} git={with_git}: {stderr}");
    assert!(
        stderr.contains(&reason),
        "{args:?} git={with_git}: {stderr}"
    );
    assert!(!home.exists(), "{args:?} git={with_git}");
}

#[test]
fn a_state_home_inside_the_git_dirs_of_a_linked_worktree_is_refused() {
    let bench = Bench::new("guard-home-worktree");
    let (tree, git_dir, common) = linked_worktree(&bench);
    for home in [git_dir.join("state"), common.join("state")] {
        for args in COMMANDS {
            for with_git in [true, false] {
                assert_home_refused(&bench, &tree, &home, args, with_git);
            }
        }
    }
}

#[test]
fn a_state_home_inside_a_git_dir_that_sits_elsewhere_is_refused() {
    let bench = Bench::new("guard-home-elsewhere");
    // `.git` as a junction to a directory outside the checkout.
    let store = bench.top.join("store");
    fs::rename(bench.repo.join(".git"), &store).unwrap();
    link_dir(&bench.repo.join(".git"), &store);
    assert_home_refused(
        &bench,
        &bench.repo,
        &store.join("state"),
        &["ci", "status"],
        true,
    );

    // `.git` as a file naming its git dir by a relative path, as a submodule does. The run
    // starts below the root, where that path does not resolve from the cwd.
    let pointed = bench.top.join("pointed");
    let below = pointed.join("below").join("deeper");
    let named = bench.top.join("named");
    fs::create_dir_all(&below).unwrap();
    fs::create_dir_all(&named).unwrap();
    fs::write(pointed.join(".git"), "gitdir: ../named\n").unwrap();
    fs::write(pointed.join("dokimasia.toml"), CONFIG).unwrap();
    assert_home_refused(
        &bench,
        &below,
        &named.join("state"),
        &["ci", "status"],
        true,
    );
}
