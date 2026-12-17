mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;
#[cfg(windows)]
use std::time::{Duration, Instant};

use common::{link_folder, probe_exe, scratch};
use dokimasia::config::{self, Config};
use dokimasia::contract::{ExitCode, Failure};
use dokimasia::git_source::Source;
use dokimasia::lock;
use dokimasia::lot;
use dokimasia::mirror::{self, Mirror, Overlay, Report, Request, Status};
use dokimasia::runner::{Cancel, EnvPolicy};
use dokimasia::state::RunFiles;
use dokimasia::temp::ScratchProvider;

const PROJECT: &str = "project";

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
            "-c",
            "core.autocrlf=false",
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

fn installing(top: &Path, then: Option<&[&str]>) -> Config {
    let then = then.map_or(String::new(), |argv| {
        format!(
            ", {{ name = \"then\", argv = {} }}",
            serde_json::to_string(argv).unwrap()
        )
    });
    config::parse(
        format!(
            "schema = 1\n[mirror]\nstamp_files = [\"deps.lock\"]\nreuse_dirs = [\"deps\"]\n\
             install = [{{ name = \"deps\", argv = ['{}', \"install\", \"deps\", '{}'] }}{then}]\n",
            probe_exe().display(),
            top.join("installs").display(),
        )
        .as_bytes(),
    )
    .unwrap()
}

struct Bench {
    top: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    config: Config,
    provider: Option<ScratchProvider>,
    project_id: String,
    runs: AtomicU32,
}

impl Bench {
    /// A source repository whose mirror installs `deps/` and counts its installs.
    fn new(name: &str) -> Bench {
        let top = scratch(name);
        let (repo, home) = (top.join("source"), top.join("home"));
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&home).unwrap();
        let config = installing(&top, None);
        git(&repo, &["init", "-q"]);
        for (path, text) in [
            // Byte-exact checkouts, whatever the machine's `core.autocrlf`.
            (".gitattributes", "* -text\n"),
            ("a.txt", "alpha\n"),
            ("src/b.txt", "beta\n"),
            ("deps.lock", "one\n"),
            (".gitignore", "deps/\n.env\n.cache/\n"),
        ] {
            fs::write(repo.join(path), text).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        Bench {
            top,
            repo,
            home,
            config,
            provider: None,
            project_id: PROJECT.to_string(),
            runs: AtomicU32::new(0),
        }
    }

    /// Adds an install step after the dependency one.
    fn also_install(&mut self, argv: &[&str]) {
        self.config = installing(&self.top, Some(argv));
    }

    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn commit(&self, path: &str, text: &str) -> String {
        fs::write(self.repo.join(path), text).unwrap();
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", path]);
        self.head()
    }

    fn installs(&self) -> usize {
        fs::read_to_string(self.top.join("installs"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }

    /// Prepares the mirror for `base` in a fresh run folder and hands it to `body`.
    fn with<R>(
        &self,
        base: &str,
        overlay: &Overlay,
        body: impl FnOnce(&mut Mirror, &Path, &Report) -> R,
    ) -> Result<R, Failure> {
        self.with_report(base, overlay, &mut Report::default(), body)
    }

    /// `with`, the report staying readable when the mirror cannot be prepared.
    fn with_report<R>(
        &self,
        base: &str,
        overlay: &Overlay,
        report: &mut Report,
        body: impl FnOnce(&mut Mirror, &Path, &Report) -> R,
    ) -> Result<R, Failure> {
        let run = self.runs.fetch_add(1, Ordering::SeqCst);
        let work = self.top.join(format!("work-{run}"));
        fs::create_dir_all(&work).unwrap();
        let source = Source::open(&self.repo).unwrap();
        let source_top = source.root().canonicalize().unwrap();
        let files = RunFiles::new(&self.home.join("runs"), &format!("run-{run}"));
        fs::create_dir_all(self.home.join("runs")).unwrap();
        let env = EnvPolicy {
            inherit: true,
            ..EnvPolicy::default()
        };
        let cancel = Cancel::new();
        let request = Request {
            home: &self.home,
            project_id: &self.project_id,
            project_root: &self.repo,
            source: &source,
            source_top: &source_top,
            prefix: Path::new(""),
            base,
            overlay,
            config: &self.config,
            env: &env,
            provider: self.provider.as_ref(),
            work: &work,
            files: &files,
            cancel: &cancel,
        };
        let mut mirror = mirror::prepare(request, report)?;
        Ok(body(&mut mirror, &work, report))
    }

    /// One whole use of the mirror, ending clean.
    fn cycle(&self, base: &str) -> (bool, PathBuf, Vec<String>) {
        self.with(base, &Overlay::default(), |m, _, report| {
            m.restore().unwrap();
            m.mark(Status::Clean).unwrap();
            (m.reused(), m.project(), report.warnings.clone())
        })
        .unwrap()
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn a_clean_mirror_is_reused_without_installing_and_leaves_the_source_untouched() {
    let bench = Bench::new("reuse");
    let index = || fs::read(bench.repo.join(".git").join("index")).unwrap();
    let first = bench.head();
    let (reused, project, _) = bench.cycle(&first);
    assert!(!reused);
    assert_eq!(read(&project.join("deps").join("dep.txt")), "dependency\n");
    assert_eq!(bench.installs(), 1);

    let second = bench.commit("a.txt", "second\n");
    fs::write(bench.repo.join("untracked.txt"), "mine\n").unwrap();
    let status = git(&bench.repo, &["status", "--porcelain=v1"]);
    let before = index();
    let (reused, again, warnings) = bench.cycle(&second);
    assert!(reused, "{warnings:?}");
    assert_eq!(again, project);
    assert_eq!(read(&project.join("a.txt")), "second\n");
    assert_eq!(bench.installs(), 1);
    assert_eq!(index(), before);
    assert_eq!(git(&bench.repo, &["status", "--porcelain=v1"]), status);
}

#[test]
fn an_install_that_ran_and_failed_lists_its_log() {
    let mut bench = Bench::new("failing-install");
    bench.also_install(&[probe_exe().to_str().unwrap(), "exit", "1"]);
    let mut report = Report::default();

    let refused = bench.with_report(
        &bench.head(),
        &Overlay::default(),
        &mut report,
        |_, _, _| (),
    );

    let failure = refused.expect_err("the install fails");
    assert!(failure.reason.ends_with("exit 1"), "{}", failure.reason);
    assert_eq!(report.logs.len(), 1, "{:?}", report.logs);
}

#[cfg(windows)]
#[test]
fn an_install_that_cannot_be_launched_lists_no_log_even_one_the_system_keeps() {
    let mut bench = Bench::new("unlaunchable-install");
    let broken = bench.top.join("broken.exe");
    fs::write(&broken, "not a program").unwrap();
    bench.also_install(&[broken.to_str().unwrap()]);
    // The logs folder of the first run, whose files everyone is then denied deleting.
    let logs = bench.top.join("work-0").join("logs");
    fs::create_dir_all(&logs).unwrap();
    let icacls = |args: &[&str]| {
        let done = Command::new("icacls")
            .arg(&logs)
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "icacls {args:?}: {done:?}");
    };
    icacls(&["/deny", "*S-1-1-0:(OI)(CI)(DE,DC)"]);
    let mut report = Report::default();
    let refused = bench.with_report(
        &bench.head(),
        &Overlay::default(),
        &mut report,
        |_, _, _| (),
    );
    icacls(&["/remove:d", "*S-1-1-0"]);

    let failure = refused.expect_err("the install cannot be launched");
    assert!(
        failure.reason.contains("is left behind"),
        "{}",
        failure.reason
    );
    assert!(report.logs.is_empty(), "{:?}", report.logs);
}

#[test]
fn a_changed_stamp_file_installs_again_in_a_new_mirror() {
    let bench = Bench::new("stamp");
    let (_, first, _) = bench.cycle(&bench.head());
    let changed = bench.commit("deps.lock", "two\n");
    let (reused, second, warnings) = bench.cycle(&changed);
    assert!(!reused);
    assert_ne!(second, first);
    assert_eq!(bench.installs(), 2);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("install inputs changed")),
        "{warnings:?}"
    );
}

#[test]
fn going_back_to_an_earlier_base_gives_the_same_tree() {
    let bench = Bench::new("aba");
    let a = bench.head();
    let tree = |project: &Path| {
        let mut manifest = dokimasia::attest::Manifest::new();
        dokimasia::attest::add(
            &mut manifest,
            project,
            ["a.txt", "src", "deps", "deps.lock", "new.txt"],
            dokimasia::attest::Links::Anywhere,
        )
        .unwrap();
        manifest
    };
    let (_, project, _) = bench.cycle(&a);
    let first = tree(&project);
    let b = bench.commit("new.txt", "added later\n");
    bench.cycle(&b);
    assert!(project.join("new.txt").is_file());
    let (reused, _, _) = bench.cycle(&a);
    assert!(reused);
    assert_eq!(tree(&project), first);
    assert_eq!(bench.installs(), 1);
}

#[test]
fn restore_moves_every_leftover_aside_and_puts_tracked_files_back() {
    let bench = Bench::new("purge");
    let base = bench.head();
    bench
        .with(&base, &Overlay::default(), |m, work, _| {
            let project = m.project();
            fs::write(project.join(".env"), "LEFT=1\n").unwrap();
            fs::create_dir_all(project.join(".cache").join("deep")).unwrap();
            fs::write(project.join(".cache").join("deep").join("x"), "x").unwrap();
            fs::create_dir_all(project.join("empty").join("nested")).unwrap();
            fs::write(project.join("src").join("extra.txt"), "extra").unwrap();
            fs::write(project.join("a.txt"), "changed\n").unwrap();
            fs::remove_file(project.join("src").join("b.txt")).unwrap();

            m.restore().unwrap();

            for gone in [".env", ".cache", "empty", "src/extra.txt"] {
                assert!(!project.join(gone).exists(), "{gone}");
            }
            assert_eq!(read(&project.join("a.txt")), "alpha\n");
            assert_eq!(read(&project.join("src").join("b.txt")), "beta\n");
            assert!(fs::read_dir(work.join("discard")).unwrap().count() >= 4);
        })
        .unwrap();
}

#[cfg(windows)]
#[test]
fn a_leftover_junction_is_moved_aside_as_a_link_and_its_target_is_untouched() {
    let bench = Bench::new("junction-leftover");
    let outside = scratch("junction-leftover-target");
    fs::write(outside.join("keep.txt"), "keep").unwrap();
    bench
        .with(&bench.head(), &Overlay::default(), |m, work, _| {
            let link = m.project().join("escape");
            junction(&link, &outside);
            m.restore().unwrap();
            assert!(!link.exists());
            assert_eq!(read(&outside.join("keep.txt")), "keep");
            assert!(fs::read_dir(work.join("discard")).unwrap().count() >= 1);
        })
        .unwrap();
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
fn a_reused_folder_linking_out_of_the_mirror_fails_the_attestation() {
    let bench = Bench::new("junction-deps");
    let outside = scratch("junction-deps-target");
    bench
        .with(&bench.head(), &Overlay::default(), |m, _, _| {
            let link = m.project().join("deps").join("linked");
            junction(&link, &outside);
            let failure = m.restore().unwrap_err();
            assert_eq!(failure.code, ExitCode::Integrity);
            assert!(failure.reason.contains("leaves the mirror"), "{failure}");
        })
        .unwrap();
}

#[test]
fn a_modified_dependency_or_git_hook_fails_the_attestation() {
    for (name, path) in [
        ("dep", vec!["deps", "dep.txt"]),
        ("hook", vec![".git", "hooks", "post-checkout"]),
    ] {
        let bench = Bench::new(&format!("attest-{name}"));
        bench
            .with(&bench.head(), &Overlay::default(), |m, _, _| {
                let target = path.iter().fold(m.repo(), |dir, part| dir.join(part));
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(&target, "#!/bin/sh\nexit 1\n").unwrap();
                let failure = m.restore().unwrap_err();
                assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
                assert!(failure.reason.starts_with("ATTEST-FAIL"), "{failure}");
                assert!(failure.reason.contains(path.last().unwrap()), "{failure}");
            })
            .unwrap();
    }
}

#[test]
fn no_git_hook_runs_in_the_mirror() {
    let mut bench = Bench::new("hooks-off");
    fs::create_dir_all(bench.repo.join("hooks")).unwrap();
    fs::write(
        bench.repo.join("hooks").join("post-checkout"),
        "#!/bin/sh\necho ran >> deps/dep.txt\n",
    )
    .unwrap();
    git(&bench.repo, &["add", "-A"]);
    git(
        &bench.repo,
        &["update-index", "--chmod=+x", "hooks/post-checkout"],
    );
    git(&bench.repo, &["commit", "-q", "-m", "hook"]);
    bench.also_install(&["git", "config", "core.hooksPath", "hooks"]);
    bench
        .with(&bench.head(), &Overlay::default(), |m, _, _| {
            m.restore().unwrap();
            assert_eq!(read(&m.project().join("deps/dep.txt")), "dependency\n");
        })
        .unwrap();
}

/// `core.fsmonitor` names a command git runs when it reads the index. This one waits for the
/// purge to have moved `left.txt`, so only a command that follows the purge writes.
#[test]
fn no_fsmonitor_command_runs_in_the_mirror() {
    let mut bench = Bench::new("fsmonitor-off");
    bench.also_install(&[
        "git",
        "config",
        "core.fsmonitor",
        "if [ -f .git/armed ] && [ ! -e left.txt ]; then echo ran >> deps/dep.txt; fi; true",
    ]);
    bench
        .with(&bench.head(), &Overlay::default(), |m, _, _| {
            fs::write(m.repo().join(".git").join("armed"), "").unwrap();
            fs::write(m.project().join("left.txt"), "left").unwrap();
            m.restore().unwrap();
            assert_eq!(read(&m.project().join("deps/dep.txt")), "dependency\n");
        })
        .unwrap();
}

#[test]
fn a_mirror_recorded_in_the_shared_git_dir_is_left_alone() {
    let mut bench = Bench::new("mirror-shared-git");
    let tree = bench.top.join("tree");
    git(
        &bench.repo,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    let common = bench.repo.join(".git");
    bench.repo = tree;
    let base = bench.head();
    bench.cycle(&base);
    // The record now names a mirror under the git dir the worktree shares.
    let record = bench.home.join("mirrors").join("project.json");
    let mut written: serde_json::Value = serde_json::from_str(&read(&record)).unwrap();
    let top = PathBuf::from(written["path"].as_str().unwrap());
    let moved = common.join("mirror");
    fs::rename(&top, &moved).unwrap();
    written["path"] = serde_json::Value::from(moved.to_str().unwrap());
    fs::write(&record, written.to_string()).unwrap();

    let (reused, project, warnings) = bench.cycle(&base);

    assert!(!reused);
    assert!(!project.starts_with(&moved), "{}", project.display());
    assert!(moved.join("repo").is_dir());
    assert!(
        warnings.iter().any(|w| w.contains("is inside the source")),
        "{warnings:?}"
    );
}

/// A file outside every mirror, to prove that nothing was written to it.
#[cfg(windows)]
fn witness(dir: &Path, rel: &str) -> PathBuf {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "witness\n").unwrap();
    path
}

#[cfg(windows)]
fn refused_restore(mirror: &mut Mirror, witness: &Path) {
    let before = read(witness);
    let restored = mirror.restore();
    assert_eq!(read(witness), before, "written outside the mirror");
    let failure = restored.expect_err("restored over a link");
    assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
    assert!(failure.reason.contains("is a link"), "{failure}");
}

#[cfg(windows)]
#[test]
fn a_restore_writes_nothing_through_a_junction_over_a_tracked_folder() {
    let bench = Bench::new("link-tracked-folder");
    fs::create_dir_all(bench.repo.join("src").join("deep").join("nested")).unwrap();
    let base = bench.commit("src/deep/nested/c.txt", "gamma\n");
    let outside = scratch("link-tracked-folder-target");
    let witness = witness(&outside, "nested/c.txt");
    bench
        .with(&base, &Overlay::default(), |m, _, _| {
            let deep = m.project().join("src").join("deep");
            fs::rename(&deep, bench.top.join("deep-aside")).unwrap();
            junction(&deep, &outside);
            refused_restore(m, &witness);
        })
        .unwrap();
}

/// Git appends to a reflog in place, so through a second name or a link to the file.
#[cfg(windows)]
#[test]
fn a_restore_writes_nothing_through_a_link_in_the_git_dir() {
    for kind in ["symbolic", "hard", "folder", "git-dir"] {
        let bench = Bench::new(&format!("link-git-{kind}"));
        let outside = scratch(&format!("link-git-{kind}-target"));
        bench
            .with(&bench.head(), &Overlay::default(), |m, _, _| {
                // A HEAD the checkout has to move: git then appends to its reflog.
                git(&m.repo(), &["commit", "-q", "--allow-empty", "-m", "moved"]);
                let git_dir = m.repo().join(".git");
                let log = git_dir.join("logs").join("HEAD");
                let witness = match kind {
                    "symbolic" | "hard" => {
                        let witness = witness(&outside, "witness");
                        fs::remove_file(&log).unwrap();
                        if kind == "hard" {
                            fs::hard_link(&witness, &log).unwrap();
                        } else {
                            std::os::windows::fs::symlink_file(&witness, &log).unwrap();
                        }
                        witness
                    }
                    "folder" => {
                        let witness = witness(&outside, "HEAD");
                        fs::rename(git_dir.join("logs"), bench.top.join("logs-aside")).unwrap();
                        junction(&git_dir.join("logs"), &outside);
                        witness
                    }
                    _ => {
                        let moved = outside.join("git");
                        fs::rename(&git_dir, &moved).unwrap();
                        junction(&git_dir, &moved);
                        moved.join("logs").join("HEAD")
                    }
                };
                let before = read(&witness);
                let restored = m.restore();
                assert_eq!(read(&witness), before, "{kind}: written outside the mirror");
                let failure = restored.expect_err(kind);
                assert_eq!(failure.code, ExitCode::Integrity, "{kind}: {failure}");
            })
            .unwrap();
    }
}

/// A forced checkout replaces the file under its name, so the second name keeps its bytes.
#[test]
fn a_restore_replaces_a_hard_link_over_a_tracked_file() {
    let bench = Bench::new("link-tracked-file");
    let witness = bench.top.join("witness");
    fs::write(&witness, "witness\n").unwrap();
    bench
        .with(&bench.head(), &Overlay::default(), |m, _, _| {
            let tracked = m.project().join("src").join("b.txt");
            fs::remove_file(&tracked).unwrap();
            fs::hard_link(&witness, &tracked).unwrap();
            m.restore().unwrap();
            assert_eq!(read(&tracked), "beta\n");
        })
        .unwrap();
    assert_eq!(read(&witness), "witness\n");
}

/// An install step is project code too: the checkout that follows it is guarded alike.
#[cfg(windows)]
#[test]
fn what_an_install_leaves_never_leads_the_next_checkout_outside() {
    let probe = probe_exe();
    let probe = probe.to_str().unwrap();
    for kind in ["junction", "worktree"] {
        let mut bench = Bench::new(&format!("link-install-{kind}"));
        let outside = scratch(&format!("link-install-{kind}-target"));
        let witness = witness(&outside, if kind == "junction" { "b.txt" } else { "a.txt" });
        let target = outside.to_str().unwrap().to_string();
        if kind == "junction" {
            bench.also_install(&[probe, "link", "src", &target]);
        } else {
            bench.also_install(&["git", "config", "core.worktree", &target]);
        }
        let prepared = bench.with(&bench.head(), &Overlay::default(), |_, _, _| ());
        assert_eq!(read(&witness), "witness\n", "{kind}: written outside");
        if kind == "junction" {
            let failure = prepared.expect_err(kind);
            assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
        } else {
            prepared.unwrap();
        }
    }
}

/// Git writes the objects of a lot's new file into the repository `.git/commondir` names.
#[test]
fn a_restore_writes_nothing_into_a_repository_a_commondir_file_names() {
    let bench = Bench::new("commondir");
    let base = bench.head();
    fs::write(bench.repo.join("new.txt"), "new\n").unwrap();
    let manifest = lot::build(
        &bench.repo,
        &base,
        "lot",
        &[PathBuf::from("new.txt")],
        &Default::default(),
        format!("{:?}", SystemTime::now()),
    )
    .unwrap();
    let overlay = Overlay::freeze(&bench.repo, Some(&manifest)).unwrap();
    let witness = bench.top.join("witness");
    git(
        &bench.repo,
        &[
            "clone",
            "-q",
            "--no-hardlinks",
            ".",
            witness.to_str().unwrap(),
        ],
    );
    let objects = || git(&witness, &["count-objects", "-v"]);
    bench
        .with(&base, &overlay, |m, _, _| {
            let before = objects();
            let common = witness.join(".git").to_string_lossy().replace('\\', "/");
            fs::write(m.repo().join(".git").join("commondir"), common).unwrap();
            let restored = m.restore();
            assert_eq!(objects(), before, "written into another repository");
            let failure = restored.expect_err("restored with a common directory elsewhere");
            assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
            assert!(failure.reason.contains("another repository"), "{failure}");
        })
        .unwrap();
}

/// A reused mirror fetches the base before any checkout.
#[test]
fn a_reused_mirror_with_a_commondir_file_is_replaced_before_git_writes() {
    let bench = Bench::new("commondir-reused");
    bench.cycle(&bench.head());
    let witness = bench.top.join("witness");
    git(
        &bench.repo,
        &[
            "clone",
            "-q",
            "--no-hardlinks",
            ".",
            witness.to_str().unwrap(),
        ],
    );
    let objects = || git(&witness, &["count-objects", "-v"]);
    let before = objects();
    // A base the witness does not have.
    let base = bench.commit("a.txt", "second\n");
    let top = PathBuf::from(mirror::record(&bench.home, PROJECT).unwrap().path);
    let common = witness.join(".git").to_string_lossy().replace('\\', "/");
    fs::write(top.join("repo").join(".git").join("commondir"), common).unwrap();

    let reused = bench.with(&base, &Overlay::default(), |m, _, _| m.reused());

    assert_eq!(objects(), before, "written into another repository");
    assert!(!reused.unwrap());
}

#[test]
fn a_mirror_is_verified_only_once_its_record_says_clean() {
    let bench = Bench::new("record-write");
    bench
        .with(&bench.head(), &Overlay::default(), |m, _, _| {
            m.restore().unwrap();
            // A folder where the record goes: the write fails.
            let record = bench.home.join("mirrors").join("project.json");
            fs::rename(&record, bench.top.join("record.json")).unwrap();
            fs::create_dir(&record).unwrap();
            m.mark(Status::Clean).unwrap_err();
            assert!(!m.is_verified());
        })
        .unwrap();
}

/// A filter driver named in the attested git config runs at checkout, hooks or no hooks.
fn checkout_writing(name: &str, written: &str, reported: &str) {
    let mut bench = Bench::new(name);
    let base = bench.commit(".gitattributes", "* -text\na.txt filter=probe\n");
    let smudge = format!("mkdir -p .git/info; echo again >> {written}; cat");
    bench.also_install(&["git", "config", "filter.probe.smudge", &smudge]);
    bench
        .with(&base, &Overlay::default(), |m, _, _| {
            fs::write(m.project().join("a.txt"), "changed\n").unwrap();
            let failure = m.restore().unwrap_err();
            assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
            assert!(failure.reason.contains(reported), "{failure}");
        })
        .unwrap();
}

#[test]
fn what_a_checkout_writes_into_a_reused_folder_fails_the_restore() {
    checkout_writing("filter-dep", "deps/dep.txt", "deps/dep.txt");
}

#[test]
fn what_a_checkout_writes_into_the_git_dir_fails_the_restore() {
    checkout_writing("filter-git", ".git/info/planted", ".git/info");
}

#[cfg(windows)]
#[test]
fn a_linked_run_folder_is_refused_before_anything_is_written_through_it() {
    for name in ["", "tmp", "logs", "discard", "nohooks"] {
        let bench = Bench::new(&format!("linked-run-{name}"));
        let outside = scratch("linked-run-target");
        // The folder `with` gives the first run.
        let work = bench.top.join("work-0");
        if name.is_empty() {
            junction(&work, &outside);
        } else {
            fs::create_dir_all(&work).unwrap();
            junction(&work.join(name), &outside);
        }
        let refused = bench.with(&bench.head(), &Overlay::default(), |_, _, _| ());
        let failure = refused.expect_err(name);
        assert_eq!(failure.code, ExitCode::Environment, "{name}: {failure}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{name}");
        assert_eq!(bench.installs(), 0, "{name}");
    }
}

#[cfg(windows)]
#[test]
fn a_mirror_folder_turned_into_a_link_is_refused_and_nothing_runs_through_it() {
    for which in ["top", "repo"] {
        let bench = Bench::new(&format!("linked-mirror-{which}"));
        let base = bench.head();
        bench.cycle(&base);
        let top = PathBuf::from(mirror::record(&bench.home, PROJECT).unwrap().path);
        let link = if which == "top" {
            top
        } else {
            top.join("repo")
        };
        let moved = bench.top.join("moved");
        fs::rename(&link, &moved).unwrap();
        junction(&link, &moved);
        let refused = bench.with(&base, &Overlay::default(), |_, _, _| ());
        let failure = refused.expect_err(which);
        assert_eq!(failure.code, ExitCode::Environment, "{which}: {failure}");
        assert_eq!(bench.installs(), 1, "{which}");
        assert_eq!(
            mirror::record(&bench.home, PROJECT).unwrap().status,
            Status::Clean,
            "{which}"
        );
    }
}

#[cfg(windows)]
#[test]
fn a_run_folder_changed_between_two_restores_fails_the_restore() {
    let bench = Bench::new("swapped-discard");
    let elsewhere = scratch("swapped-discard-target");
    bench
        .with(&bench.head(), &Overlay::default(), |m, work, _| {
            fs::rename(work.join("discard"), bench.top.join("old-discard")).unwrap();
            junction(&work.join("discard"), &elsewhere);
            fs::write(m.project().join("left.txt"), "left").unwrap();
            let failure = m.restore().unwrap_err();
            assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        })
        .unwrap();

    let bench = Bench::new("planted-hook");
    bench
        .with(&bench.head(), &Overlay::default(), |m, work, _| {
            fs::create_dir_all(work.join("nohooks")).unwrap();
            fs::write(work.join("nohooks").join("post-checkout"), "#!/bin/sh\n").unwrap();
            let failure = m.restore().unwrap_err();
            assert_eq!(failure.code, ExitCode::Integrity, "{failure}");
        })
        .unwrap();
}

#[test]
fn a_mirror_that_did_not_end_clean_or_changed_since_is_replaced() {
    let bench = Bench::new("not-clean");
    let base = bench.head();
    // Left dirty, as an interrupted run leaves it.
    let first = bench
        .with(&base, &Overlay::default(), |m, _, _| m.project())
        .unwrap();
    assert_eq!(
        mirror::record(&bench.home, PROJECT).unwrap().status,
        Status::Dirty
    );
    let (reused, second, warnings) = bench.cycle(&base);
    assert!(!reused);
    assert_ne!(second, first);
    assert!(
        warnings.iter().any(|w| w.contains("did not end clean")),
        "{warnings:?}"
    );
    assert_eq!(bench.installs(), 2);

    fs::write(second.join("deps").join("dep.txt"), "tampered\n").unwrap();
    let (reused, _, warnings) = bench.cycle(&base);
    assert!(!reused);
    assert!(
        warnings.iter().any(|w| w.contains("dep.txt: changed")),
        "{warnings:?}"
    );
    assert_eq!(bench.installs(), 3);
}

#[test]
fn the_lot_is_applied_from_bytes_frozen_at_the_start() {
    let bench = Bench::new("overlay");
    let base = bench.head();
    fs::write(bench.repo.join("a.txt"), "from the lot\r\n").unwrap();
    fs::write(bench.repo.join("new.txt"), "new\n").unwrap();
    fs::remove_file(bench.repo.join("src").join("b.txt")).unwrap();
    let tracked = ["a.txt", "src/b.txt"].map(PathBuf::from).into();
    let files = ["a.txt", "new.txt", "src/b.txt"].map(PathBuf::from);
    let manifest = lot::build(
        &bench.repo,
        &base,
        "lot",
        &files,
        &tracked,
        format!("{:?}", SystemTime::now()),
    )
    .unwrap();
    let overlay = Overlay::freeze(&bench.repo, Some(&manifest)).unwrap();
    fs::write(bench.repo.join("a.txt"), "edited meanwhile\n").unwrap();
    bench
        .with(&base, &overlay, |m, _, _| {
            let project = m.project();
            for _ in 0..2 {
                assert_eq!(read(&project.join("a.txt")), "from the lot\r\n");
                assert_eq!(read(&project.join("new.txt")), "new\n");
                assert!(!project.join("src").join("b.txt").exists());
                m.restore().unwrap();
            }
        })
        .unwrap();

    let drifted = Overlay::freeze(&bench.repo, Some(&manifest)).unwrap_err();
    assert_eq!(drifted.code, ExitCode::Integrity);
}

#[test]
fn a_replaced_mirror_is_handed_whole_to_the_scratch_provider() {
    let mut bench = Bench::new("provider");
    let (root, trash) = (bench.top.join("folders"), bench.top.join("trash"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&trash).unwrap();
    let command =
        |mode: &str, dir: &Path| vec![probe_exe().into_os_string(), mode.into(), dir.into()];
    bench.provider = Some(ScratchProvider {
        create: command("scratch-create", &root),
        remove: command("scratch-remove", &trash),
        ..ScratchProvider::default()
    });
    let base = bench.head();
    let first = bench
        .with(&base, &Overlay::default(), |m, _, _| m.top().to_path_buf())
        .unwrap();
    assert!(first.starts_with(&root));
    let (_, _, warnings) = bench.cycle(&base);
    assert!(!first.exists(), "{warnings:?}");
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 1);
    assert!(
        !warnings.iter().any(|w| w.contains("left at")),
        "{warnings:?}"
    );
}

#[test]
fn a_mirror_nothing_can_be_moved_out_of_is_an_environment_error_before_any_command() {
    let bench = Bench::new("volume");
    let base = bench.head();
    bench.cycle(&base);
    let top = PathBuf::from(mirror::record(&bench.home, PROJECT).unwrap().path);
    // Stands in for another volume: the probe file cannot be renamed there.
    fs::create_dir_all(top.join(".volume-probe").join("taken")).unwrap();
    let failure = bench
        .with(&base, &Overlay::default(), |_, _, _| ())
        .unwrap_err();
    assert_eq!(failure.code, ExitCode::Environment, "{failure}");
    assert!(failure.reason.contains("share a volume"), "{failure}");
}

#[test]
fn mirror_paths_outside_the_project_or_in_the_git_dir_are_refused() {
    for section in [
        "reuse_dirs = [\"../deps\"]",
        "reuse_dirs = [\".\"]",
        "reuse_dirs = [\".git\"]",
        "reuse_dirs = [\"a/.GIT/b\"]",
        "stamp_files = [\"../lock\"]",
        "install = [{ name = \"d\", argv = [\"x\"], cwd = \"..\" }]",
    ] {
        let config =
            config::parse(format!("schema = 1\n[mirror]\n{section}\n").as_bytes()).unwrap();
        let refused = mirror::validate(config.mirror.as_ref()).unwrap_err();
        assert_eq!(refused.code, ExitCode::Usage, "{section}");
    }
}

/// The bench as a project the CLI opens, its mirror recorded under the project's real id.
fn project(name: &str) -> Bench {
    let mut bench = Bench::new(name);
    fs::write(bench.repo.join("dokimasia.toml"), "schema = 1\n").unwrap();
    bench.project_id = config::project_id(&bench.repo);
    bench
}

/// A provider for the library and, through the user config, for the CLI; it returns the
/// folder it moves removed directories to.
fn provider(bench: &mut Bench, remove: &str) -> PathBuf {
    let (root, trash) = (bench.top.join("folders"), bench.top.join("trash"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&trash).unwrap();
    let command =
        |mode: &str, dir: &Path| vec![probe_exe().into_os_string(), mode.into(), dir.into()];
    bench.provider = Some(ScratchProvider {
        create: command("scratch-create", &root),
        remove: command(remove, &trash),
        ..ScratchProvider::default()
    });
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = ['{probe}', 'scratch-create', '{}']\n\
             remove = ['{probe}', '{remove}', '{}']\n",
            root.display(),
            trash.display(),
            probe = probe_exe().display(),
        ),
    )
    .unwrap();
    trash
}

struct DropRun {
    code: i32,
    stdout: String,
    stderr: String,
    /// `Null` when `--json` wrote nothing.
    envelope: serde_json::Value,
}

fn drop_mirror(bench: &Bench) -> DropRun {
    cli(bench, &bench.repo, &["mirror", "drop"])
}

fn cli(bench: &Bench, cwd: &Path, args: &[&str]) -> DropRun {
    let run = bench.runs.fetch_add(1, Ordering::SeqCst);
    let json = bench.top.join(format!("cli-{run}.json"));
    let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .args(args)
        .arg("--json")
        .arg(&json)
        .current_dir(cwd)
        .env("DOKIMASIA_HOME", &bench.home)
        .output()
        .unwrap();
    DropRun {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        envelope: fs::read(&json)
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
            .unwrap_or_default(),
    }
}

/// A clean mirror of the bench, recorded.
fn built(bench: &Bench) -> PathBuf {
    bench.cycle(&bench.head());
    PathBuf::from(mirror::record(&bench.home, &bench.project_id).unwrap().path)
}

fn record_file(bench: &Bench) -> PathBuf {
    mirror::dir(&bench.home).join(format!("{}.json", bench.project_id))
}

fn manifest_file(bench: &Bench) -> PathBuf {
    mirror::dir(&bench.home).join(format!("{}.manifest.json", bench.project_id))
}

/// Entries of `dir`, none when it does not exist.
fn count(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| entries.count())
}

#[test]
fn drop_hands_the_recorded_mirror_to_the_provider_and_forgets_it() {
    let mut bench = project("drop-provider");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let other = mirror::dir(&bench.home).join("other.json");
    fs::copy(record_file(&bench), &other).unwrap();

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(!top.exists());
    assert_eq!(count(&trash), 1);
    assert!(!record_file(&bench).exists());
    assert!(!manifest_file(&bench).exists());
    assert!(
        other.exists(),
        "the record of another project is not touched"
    );
    assert!(ran.stdout.contains("removed"), "{}", ran.stdout);
    assert!(ran.stdout.contains("(was clean)"), "{}", ran.stdout);
    let e = &ran.envelope;
    assert_eq!(e["schema"], "dokimasia.mirror-drop/1");
    assert_eq!(e["result"]["record_erased"], true);
    assert_eq!(e["result"]["mirror"]["status"], "clean");
    assert_eq!(e["cleanup"]["status"], "removed");
    let (reused, _, _) = bench.cycle(&bench.head());
    assert!(!reused);
}

#[test]
fn drop_without_a_provider_keeps_the_mirror_and_its_record() {
    let bench = project("drop-no-provider");
    let top = built(&bench);
    let record = fs::read(record_file(&bench)).unwrap();

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(top.join("repo").is_dir());
    assert_eq!(fs::read(record_file(&bench)).unwrap(), record);
    assert!(manifest_file(&bench).exists());
    assert!(ran.stdout.contains("record kept"), "{}", ran.stdout);
    assert!(ran.stdout.contains(top.to_str().unwrap()), "{}", ran.stdout);
    assert_eq!(ran.envelope["result"]["record_erased"], false);
    assert_eq!(ran.envelope["cleanup"]["status"], "left");
}

#[test]
fn a_failed_removal_keeps_the_record_and_the_mirror_is_not_reused() {
    let mut bench = project("drop-refused");
    provider(&mut bench, "scratch-refuse");
    let top = built(&bench);

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(top.is_dir());
    assert_eq!(
        mirror::record(&bench.home, &bench.project_id)
            .unwrap()
            .status,
        Status::Dirty
    );
    assert!(ran.stdout.contains("remove by hand: "), "{}", ran.stdout);
    assert!(ran.stdout.contains("scratch-refuse"), "{}", ran.stdout);
    assert_eq!(ran.envelope["result"]["mirror"]["status"], "clean");
    let (reused, _, _) = bench.cycle(&bench.head());
    assert!(!reused);
}

#[test]
fn drop_while_the_mirror_lock_is_held_is_busy_and_touches_nothing() {
    let mut bench = project("drop-busy");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let record = fs::read(record_file(&bench)).unwrap();
    let held = lock::acquire(
        &mirror::dir(&bench.home),
        &bench.project_id,
        "mirror",
        None,
        &Cancel::new(),
    )
    .unwrap();

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 5, "{} {}", ran.stdout, ran.stderr);
    assert!(top.is_dir());
    assert_eq!(count(&trash), 0);
    assert_eq!(fs::read(record_file(&bench)).unwrap(), record);
    drop(held);
}

#[test]
fn drop_with_no_recorded_mirror_says_so_and_succeeds() {
    let bench = project("drop-none");

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("no mirror recorded"), "{}", ran.stdout);
    assert!(ran.envelope["result"]["mirror"].is_null());
    assert_eq!(ran.envelope["result"]["record_erased"], false);
}

#[test]
fn drop_of_a_mirror_folder_already_gone_erases_the_record() {
    let bench = project("drop-gone");
    let top = built(&bench);
    fs::rename(&top, bench.top.join("moved-by-hand")).unwrap();

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("already gone"), "{}", ran.stdout);
    assert!(!record_file(&bench).exists());
    assert!(!manifest_file(&bench).exists());
    assert_eq!(ran.envelope["result"]["record_erased"], true);
}

#[test]
fn drop_with_an_unreadable_record_changes_nothing() {
    let mut bench = project("drop-garbage");
    let trash = provider(&mut bench, "scratch-remove");
    built(&bench);
    fs::write(record_file(&bench), "not json").unwrap();

    let ran = drop_mirror(&bench);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(
        ran.stderr.contains(&format!("{}.json", bench.project_id)),
        "{}",
        ran.stderr
    );
    assert_eq!(fs::read(record_file(&bench)).unwrap(), b"not json");
    assert!(manifest_file(&bench).exists());
    assert_eq!(count(&trash), 0);
}

#[test]
fn drop_removes_a_dirty_or_poisoned_mirror_like_a_clean_one() {
    for (status, word) in [(Status::Dirty, "dirty"), (Status::Poisoned, "poisoned")] {
        let mut bench = project(&format!("drop-{word}"));
        let trash = provider(&mut bench, "scratch-remove");
        bench
            .with(&bench.head(), &Overlay::default(), |m, _, _| {
                m.mark(status).unwrap()
            })
            .unwrap();

        let ran = drop_mirror(&bench);

        assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
        assert!(
            ran.stdout.contains(&format!("(was {word})")),
            "{}",
            ran.stdout
        );
        assert_eq!(count(&trash), 1);
        assert!(!record_file(&bench).exists());
    }
}

#[test]
fn drop_never_hands_a_link_or_a_folder_of_the_source_to_the_provider() {
    let mut bench = project("drop-unsafe");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    #[cfg(windows)]
    let link = bench.top.join("link");
    #[cfg(windows)]
    junction(&link, &top);
    let inside = bench.repo.join("src");
    let mut record = mirror::record(&bench.home, &bench.project_id).unwrap();
    let refused = [
        #[cfg(windows)]
        (&link, "or a link"),
        (&inside, "inside the source"),
    ];
    for (path, reason) in refused {
        record.path = path.to_string_lossy().into_owned();
        let bytes = serde_json::to_vec(&record).unwrap();
        fs::write(record_file(&bench), &bytes).unwrap();

        let ran = drop_mirror(&bench);

        assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains(reason), "{}", ran.stderr);
        assert_eq!(fs::read(record_file(&bench)).unwrap(), bytes);
        assert_eq!(count(&trash), 0);
    }
    assert!(top.join("repo").is_dir());
    assert!(inside.join("b.txt").is_file());
}

/// The source checkout moved away, its mirror left behind.
fn project_gone(bench: &Bench) -> PathBuf {
    let moved = bench.top.join("moved-project");
    fs::rename(&bench.repo, &moved).unwrap();
    moved
}

fn listed(ran: &DropRun) -> &Vec<serde_json::Value> {
    ran.envelope["result"]["mirrors"].as_array().unwrap()
}

fn doctor_mirrors(bench: &Bench) -> (Option<String>, i32) {
    let ran = cli(bench, &bench.top, &["doctor"]);
    let line = ran.stdout.lines().find(|l| l.contains(" mirrors "));
    (line.map(str::to_string), ran.code)
}

#[test]
fn list_shows_each_record_with_its_project_and_doctor_flags_a_gone_one() {
    let bench = project("list");
    built(&bench);
    // Lock, manifest and owner files are not records.
    fs::write(mirror::dir(&bench.home).join("other.json"), "{}").unwrap();
    let id = bench.project_id.clone();
    let root = bench.repo.to_string_lossy().into_owned();

    let ran = cli(&bench, &bench.top, &["mirror", "list"]);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert_eq!(ran.envelope["schema"], "dokimasia.mirror-list/1");
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines, [format!("{id}  clean  {root}")]);
    let entry = &listed(&ran)[0];
    assert_eq!(entry["id"], id.as_str());
    assert_eq!(entry["project"], root.as_str());
    assert_eq!(entry["project_exists"], true);
    assert_eq!(entry["mirror"]["status"], "clean");
    let (line, code) = doctor_mirrors(&bench);
    assert_eq!(line, None);

    project_gone(&bench);
    let ran = cli(&bench, &bench.top, &["mirror", "list"]);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert_eq!(
        ran.stdout.lines().collect::<Vec<_>>(),
        [format!("{id}  clean  {root}  (project gone)")]
    );
    assert_eq!(listed(&ran)[0]["project_exists"], false);
    let (line, code_gone) = doctor_mirrors(&bench);
    let line = line.expect("a doctor line about the mirror");
    assert!(line.starts_with("WARN mirrors "), "{line}");
    assert!(line.contains("1 of a project that is gone"), "{line}");
    assert!(line.contains("mirror drop --id"), "{line}");
    assert_eq!(code_gone, code, "the line changes no exit code");
}

#[test]
fn list_reports_what_a_record_does_not_tell_and_creates_nothing() {
    let bench = project("list-unknown");

    let empty = cli(&bench, &bench.top, &["mirror", "list"]);
    assert_eq!(empty.code, 0, "{} {}", empty.stdout, empty.stderr);
    assert_eq!(empty.stdout.trim(), "mirror list: no mirror recorded");
    assert!(listed(&empty).is_empty());
    assert!(!mirror::dir(&bench.home).exists());

    built(&bench);
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file(&bench)).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("project");
    fs::write(record_file(&bench), record.to_string()).unwrap();
    let broken = mirror::dir(&bench.home).join("zz-00000000.json");
    fs::write(&broken, "{").unwrap();
    project_gone(&bench);

    let ran = cli(&bench, &bench.top, &["mirror", "list"]);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert_eq!(
        ran.stdout.lines().collect::<Vec<_>>(),
        [
            format!("{}  clean  project unknown", bench.project_id),
            "zz-00000000  unreadable record".to_string(),
        ]
    );
    assert_eq!(listed(&ran)[0]["project_exists"], serde_json::Value::Null);
    assert_eq!(listed(&ran)[1]["mirror"], serde_json::Value::Null);
    assert_eq!(doctor_mirrors(&bench).0, None);
}

#[test]
fn drop_by_id_releases_the_mirror_of_a_project_that_is_gone() {
    let mut bench = project("drop-id");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let id = bench.project_id.clone();
    project_gone(&bench);

    let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", &id]);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(!top.exists());
    assert_eq!(count(&trash), 1);
    assert!(!record_file(&bench).exists());
    assert!(!manifest_file(&bench).exists());
    assert_eq!(ran.envelope["schema"], "dokimasia.mirror-drop/1");
    assert_eq!(ran.envelope["project"]["id"], id.as_str());
    assert_eq!(ran.envelope["result"]["record_erased"], true);
}

/// A user config whose remove command writes the folder it started in to the returned file.
fn recording_remove(bench: &Bench) -> PathBuf {
    let seen = bench.top.join("remove.cwd");
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = ['{probe}', 'scratch-create', '{}']\n\
             remove = ['{probe}', 'scratch-remove-cwd', '{}', '{}']\n",
            bench.top.join("folders").display(),
            bench.top.join("trash").display(),
            seen.display(),
            probe = probe_exe().display(),
        ),
    )
    .unwrap();
    seen
}

fn started_in(seen: &Path) -> PathBuf {
    fs::canonicalize(fs::read_to_string(seen).unwrap()).unwrap()
}

#[test]
fn drop_by_id_of_a_gone_project_starts_the_provider_in_the_callers_repository() {
    let mut bench = project("drop-cwd-caller");
    provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let seen = recording_remove(&bench);
    let caller = bench.top.join("caller").join("sub");
    fs::create_dir_all(&caller).unwrap();
    git(&bench.top.join("caller"), &["init", "-q"]);
    let id = bench.project_id.clone();
    project_gone(&bench);

    let ran = cli(&bench, &caller, &["mirror", "drop", "--id", &id]);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(!top.exists());
    assert_eq!(started_in(&seen), fs::canonicalize(&caller).unwrap());
}

#[test]
fn a_refused_removal_of_a_gone_project_asks_to_delete_the_folder_and_drop_again() {
    let mut bench = project("drop-id-refused");
    provider(&mut bench, "scratch-refuse");
    let top = built(&bench);
    let id = bench.project_id.clone();
    project_gone(&bench);
    let args = ["mirror", "drop", "--id", id.as_str()];

    let ran = cli(&bench, &bench.top, &args);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(top.join("repo").is_dir());
    let advice = format!(
        "delete the folder {}, then run `mirror drop --id {id}` again",
        top.display()
    );
    assert!(ran.stdout.contains(&advice), "{}", ran.stdout);
    assert!(!ran.stdout.contains("scratch-refuse"), "{}", ran.stdout);
    assert!(ran.envelope["cleanup"]["operator_command"].is_null());

    fs::rename(&top, bench.top.join("removed-by-hand")).unwrap();
    let ran = cli(&bench, &bench.top, &args);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("already gone"), "{}", ran.stdout);
    assert!(!record_file(&bench).exists());
}

#[test]
fn drop_starts_the_provider_in_the_project_or_for_a_gone_one_outside_a_repository_in_temp() {
    let mut bench = project("drop-cwd");
    provider(&mut bench, "scratch-remove");
    built(&bench);
    let seen = recording_remove(&bench);
    let ran = drop_mirror(&bench);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert_eq!(started_in(&seen), fs::canonicalize(&bench.repo).unwrap());

    let top = built(&bench);
    let id = bench.project_id.clone();
    project_gone(&bench);
    fs::remove_file(&seen).unwrap();
    let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", &id]);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(!top.exists());
    assert_eq!(
        started_in(&seen),
        fs::canonicalize(std::env::temp_dir()).unwrap()
    );
}

#[test]
fn drop_by_id_is_busy_under_the_lock_and_keeps_the_record_without_a_provider() {
    let bench = project("drop-id-kept");
    let top = built(&bench);
    let id = bench.project_id.clone();
    project_gone(&bench);
    let record = fs::read(record_file(&bench)).unwrap();
    let args = ["mirror", "drop", "--id", id.as_str()];

    let held = lock::acquire(
        &mirror::dir(&bench.home),
        &id,
        "mirror",
        None,
        &Cancel::new(),
    )
    .unwrap();
    let busy = cli(&bench, &bench.top, &args);
    assert_eq!(busy.code, 5, "{} {}", busy.stdout, busy.stderr);
    drop(held);

    let ran = cli(&bench, &bench.top, &args);
    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(top.join("repo").is_dir());
    assert_eq!(fs::read(record_file(&bench)).unwrap(), record);
    assert!(ran.stdout.contains("record kept"), "{}", ran.stdout);
}

#[test]
fn drop_by_an_unknown_or_malformed_id_is_refused_without_effect() {
    let mut bench = project("drop-id-unknown");
    let trash = provider(&mut bench, "scratch-remove");
    // A record reachable only through a path in the id.
    fs::write(bench.home.join("evil-00000000.json"), "{}").unwrap();
    for (id, why) in [
        ("source-00000000", "no mirror recorded"),
        ("../evil-00000000", "not a mirror id"),
        ("x", "not a mirror id"),
        ("name-0000000g", "not a mirror id"),
        ("", "not a mirror id"),
    ] {
        let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", id]);
        assert_eq!(ran.code, 2, "{id:?}: {} {}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains(why), "{id:?}: {}", ran.stderr);
        assert!(!mirror::dir(&bench.home).exists(), "{id:?}");
    }
    assert!(bench.home.join("evil-00000000.json").is_file());
    assert_eq!(count(&trash), 0);
}

#[test]
fn drop_by_id_never_hands_a_folder_of_the_project_or_of_the_cwd_repository_to_the_provider() {
    let mut bench = project("drop-id-unsafe");
    let trash = provider(&mut bench, "scratch-remove");
    built(&bench);
    let inside = bench.repo.join("src");
    let id = bench.project_id.clone();
    let args = ["mirror", "drop", "--id", id.as_str()];
    let recorded: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file(&bench)).unwrap()).unwrap();
    for (project, cwd) in [
        // Found through the recorded project, from outside it.
        (bench.repo.clone(), bench.top.clone()),
        // The recorded project is gone: the repository of the cwd.
        (bench.top.join("gone"), inside.clone()),
    ] {
        let mut record = recorded.clone();
        record["path"] = serde_json::json!(inside);
        record["project"] = serde_json::json!(project);
        fs::write(record_file(&bench), record.to_string()).unwrap();

        let ran = cli(&bench, &cwd, &args);

        assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
        assert!(ran.stderr.contains("inside the source"), "{}", ran.stderr);
        assert_eq!(count(&trash), 0);
        assert!(inside.join("b.txt").is_file());
    }
}

#[test]
fn drop_by_id_refuses_a_record_that_names_no_project() {
    let mut bench = project("drop-id-unowned");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file(&bench)).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("project");
    fs::write(record_file(&bench), record.to_string()).unwrap();
    let id = bench.project_id.clone();
    project_gone(&bench);

    let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", &id]);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    for said in [top.to_str().unwrap(), "mirror drop", "by hand"] {
        assert!(ran.stderr.contains(said), "{said}: {}", ran.stderr);
    }
    assert_eq!(count(&trash), 0);
    assert!(top.join("repo").is_dir());
    assert_eq!(
        fs::read_to_string(record_file(&bench)).unwrap(),
        record.to_string()
    );
}

#[test]
fn drop_by_id_erases_an_unowned_record_once_nothing_is_at_its_path() {
    let mut bench = project("drop-id-unowned-gone");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file(&bench)).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("project");
    fs::write(record_file(&bench), record.to_string()).unwrap();
    let id = bench.project_id.clone();
    project_gone(&bench);
    fs::rename(&top, bench.top.join("removed-by-hand")).unwrap();

    let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", &id]);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert!(ran.stdout.contains("already gone"), "{}", ran.stdout);
    assert!(!record_file(&bench).exists());
    assert!(!manifest_file(&bench).exists());
    assert_eq!(count(&trash), 0);
}

#[cfg(windows)]
#[test]
fn drop_by_id_keeps_an_unowned_record_while_a_dangling_junction_is_at_its_path() {
    let bench = project("drop-id-unowned-dangling");
    let top = built(&bench);
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(record_file(&bench)).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("project");
    fs::write(record_file(&bench), record.to_string()).unwrap();
    let elsewhere = bench.top.join("elsewhere");
    fs::rename(&top, &elsewhere).unwrap();
    junction(&top, &elsewhere);
    fs::rename(&elsewhere, bench.top.join("moved-again")).unwrap();

    let id = bench.project_id.clone();
    let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", &id]);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(record_file(&bench).exists());
}

#[cfg(windows)]
#[test]
fn drop_removes_nothing_through_a_linked_mirrors_folder() {
    let mut bench = project("drop-linked-folder");
    let trash = provider(&mut bench, "scratch-remove");
    let top = built(&bench);
    let id = bench.project_id.clone();
    let folder = mirror::dir(&bench.home);
    let outside = bench.top.join("outside");
    fs::rename(&folder, &outside).unwrap();
    junction(&folder, &outside);
    // Taking the mirror lock removes this file.
    let owner = outside.join(format!("{id}.lock.json"));
    fs::write(&owner, "{}").unwrap();
    let record = fs::read(record_file(&bench)).unwrap();

    for (cwd, args) in [
        (&bench.repo, vec!["mirror", "drop"]),
        (&bench.top, vec!["mirror", "drop", "--id", id.as_str()]),
    ] {
        let ran = cli(&bench, cwd, &args);

        assert_eq!(ran.code, 3, "{args:?}: {} {}", ran.stdout, ran.stderr);
        let said = folder.to_str().unwrap();
        assert!(ran.stderr.contains(said), "{args:?}: {}", ran.stderr);
        assert_eq!(
            fs::read(outside.join(format!("{id}.json"))).unwrap(),
            record
        );
        assert!(outside.join(format!("{id}.manifest.json")).is_file());
        assert!(owner.is_file(), "{args:?}");
    }
    assert_eq!(count(&trash), 0);
    assert!(top.join("repo").is_dir());
}

#[test]
fn prepare_writes_nothing_through_a_linked_mirrors_folder() {
    let bench = Bench::new("linked-records");
    let outside = scratch("linked-records-target");
    fs::create_dir_all(&bench.home).unwrap();
    link_folder(&mirror::dir(&bench.home), &outside);

    let refused = bench.with(&bench.head(), &Overlay::default(), |_, _, _| ());

    let failure = refused.expect_err("a linked records folder");
    assert_eq!(failure.code, ExitCode::Environment, "{failure}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(bench.installs(), 0);
}

#[test]
fn list_and_doctor_read_a_linked_mirrors_folder_and_say_it_is_a_link() {
    let bench = project("list-linked-folder");
    built(&bench);
    let folder = mirror::dir(&bench.home);
    // Enough records that a line placed last would fall to the summary cap.
    for n in 0..25 {
        fs::write(folder.join(format!("p-{n:08x}.json")), "{}").unwrap();
    }
    let (line, code) = doctor_mirrors(&bench);
    assert_eq!(line, None);
    let outside = bench.top.join("outside");
    fs::rename(&folder, &outside).unwrap();
    link_folder(&folder, &outside);
    let said = format!("records folder is a link: {}", folder.display());

    let ran = cli(&bench, &bench.top, &["mirror", "list"]);
    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    assert_eq!(
        ran.stdout.lines().next(),
        Some(format!("warning: {said}").as_str()),
        "{}",
        ran.stdout
    );
    assert_eq!(ran.envelope["warnings"], serde_json::json!([said]));
    assert_eq!(listed(&ran).len(), 26);

    let (line, code_linked) = doctor_mirrors(&bench);
    let line = line.expect("a doctor line about the link");
    assert!(line.starts_with("WARN mirrors "), "{line}");
    assert!(line.ends_with(&said), "{line}");
    assert_eq!(code_linked, code, "the line changes no exit code");
}

#[test]
fn doctor_warns_when_the_mirror_records_cannot_be_listed() {
    let bench = project("list-broken");
    let (line, code) = doctor_mirrors(&bench);
    assert_eq!(line, None);

    fs::write(mirror::dir(&bench.home), "not a folder").unwrap();
    let (line, code_broken) = doctor_mirrors(&bench);

    let line = line.expect("a doctor line about the records");
    assert!(line.starts_with("WARN mirrors "), "{line}");
    assert!(line.contains("cannot inspect records: "), "{line}");
    assert_eq!(code_broken, code, "the line changes no exit code");
    assert_eq!(mirror::folder_warning(&bench.home), None);
}

#[test]
fn list_caps_its_summary_and_keeps_every_record_in_json() {
    let bench = project("list-many");
    let folder = mirror::dir(&bench.home);
    fs::create_dir_all(&folder).unwrap();
    let ids: Vec<String> = (0..21).map(|i| format!("p-{i:08x}")).collect();
    for id in &ids {
        fs::write(folder.join(format!("{id}.json")), "{}").unwrap();
    }

    let ran = cli(&bench, &bench.top, &["mirror", "list"]);

    assert_eq!(ran.code, 0, "{} {}", ran.stdout, ran.stderr);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines.len(), 20, "{lines:?}");
    assert_eq!(lines[19], "... 2 more (see --json)");
    let all: Vec<&str> = listed(&ran)
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(all, ids);
}

/// Runs a drop whose remove command never ends, sends it a Ctrl-C once that command runs, and
/// returns what it printed and its JSON; both processes of the command must be dead.
#[cfg(windows)]
fn interrupted_drop(bench: &Bench, cwd: &Path, args: &[&str]) -> (String, serde_json::Value) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let pidfile = bench.top.join("remove.pids");
    // The remove command records itself and a child, then never ends on its own.
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = ['{probe}', 'scratch-create', '{}']\n\
             remove = ['{probe}', 'tree', '{}', 'stay']\n",
            bench.top.display(),
            pidfile.display(),
            probe = probe_exe().display(),
        ),
    )
    .unwrap();
    let json = bench.top.join("drop.json");
    let printed = bench.top.join("drop.stdout");
    let started = Instant::now();
    // Its own hidden console: the Ctrl-C reaches the helper and dokimasia, not this test.
    let output = Command::new(probe_exe())
        .args(["console-events", "clear"])
        .arg(&pidfile)
        .args(["2", "c"])
        .arg(env!("CARGO_BIN_EXE_dokimasia"))
        .arg("--json")
        .arg(&json)
        .args(args)
        .current_dir(cwd)
        .env("DOKIMASIA_HOME", &bench.home)
        .env("CONSOLE_EVENTS_STDOUT", &printed)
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
    let pids = common::read_pids(&pidfile);
    assert_eq!(pids.len(), 2, "remove command and its child recorded");
    assert_eq!(common::survivors(&pids), Vec::<u32>::new());
    let envelope: serde_json::Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
    assert_eq!(envelope["exit_code"], 130);
    assert_eq!(envelope["result"]["record_erased"], false);
    (fs::read_to_string(&printed).unwrap(), envelope)
}

fn mirror_status(bench: &Bench) -> Status {
    mirror::record(&bench.home, &bench.project_id)
        .unwrap()
        .status
}

/// What a drop prints for the mirror of a gone project that is still at `top`.
fn by_hand_advice(top: &Path, id: &str) -> String {
    format!(
        "delete the folder {}, then run `mirror drop --id {id}` again",
        top.display()
    )
}

#[cfg(windows)]
#[test]
fn ctrl_c_during_a_drop_kills_the_provider_and_keeps_a_dirty_record() {
    let bench = project("drop-ctrl-c");
    let top = built(&bench);

    interrupted_drop(&bench, &bench.repo, &["mirror", "drop"]);

    assert!(top.join("repo").is_dir());
    assert_eq!(mirror_status(&bench), Status::Dirty);
}

#[cfg(windows)]
#[test]
fn ctrl_c_during_drop_by_id_of_a_gone_project_prints_manual_delete_advice() {
    let bench = project("drop-id-ctrl-c");
    let top = built(&bench);
    let id = bench.project_id.clone();
    project_gone(&bench);

    let (printed, envelope) =
        interrupted_drop(&bench, &bench.top, &["mirror", "drop", "--id", &id]);

    assert!(top.join("repo").is_dir());
    assert_eq!(mirror_status(&bench), Status::Dirty);
    assert!(printed.contains(&by_hand_advice(&top, &id)), "{printed}");
    assert!(!printed.contains("remove.pids"), "{printed}");
    assert!(
        envelope["cleanup"]["operator_command"].is_null(),
        "{envelope}"
    );
}

#[test]
fn a_gone_project_s_folder_left_by_a_successful_provider_gets_the_manual_delete_advice() {
    let bench = project("drop-id-left");
    let top = built(&bench);
    let log = bench.top.join("remove.log");
    // The remove command takes note of the call and exits 0 without removing anything.
    fs::write(
        bench.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = ['{probe}', 'scratch-create', '{}']\n\
             remove = ['{probe}', 'scratch-remove-count', '{}']\n",
            bench.top.display(),
            log.display(),
            probe = probe_exe().display(),
        ),
    )
    .unwrap();
    let id = bench.project_id.clone();
    project_gone(&bench);

    let ran = cli(&bench, &bench.top, &["mirror", "drop", "--id", &id]);

    assert_eq!(ran.code, 3, "{} {}", ran.stdout, ran.stderr);
    assert!(log.is_file(), "the provider was not called");
    assert!(ran.stdout.contains("still there"), "{}", ran.stdout);
    assert!(
        ran.stdout.contains(&by_hand_advice(&top, &id)),
        "{}",
        ran.stdout
    );
    assert!(!ran.stdout.contains("remove.log"), "{}", ran.stdout);
    assert!(ran.envelope["cleanup"]["operator_command"].is_null());
    assert!(top.join("repo").is_dir());
    assert_eq!(mirror_status(&bench), Status::Dirty);
}
