mod common;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use common::scratch;
use dokimasia::git_source::Source;
use md5::{Digest, Md5};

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

/// md5 of every file under `root`, `.git` included.
fn manifest(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                out.insert(
                    path.clone(),
                    format!("{:x}", Md5::digest(fs::read(&path).unwrap())),
                );
            }
        }
    }
    out
}

fn index_md5(repo: &Path) -> String {
    format!(
        "{:x}",
        Md5::digest(fs::read(repo.join(".git").join("index")).unwrap())
    )
}

/// Two commits, then a worktree whose stat info differs from the index: any command that
/// refreshes the index would rewrite `.git/index`.
fn stale_repo() -> PathBuf {
    let repo = scratch("repo");
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    fs::create_dir(repo.join("dir")).unwrap();
    fs::write(repo.join("a.txt"), "alpha\n").unwrap();
    fs::write(repo.join("dir").join("b.txt"), "beta\n").unwrap();
    fs::write(repo.join("c.txt"), "gamma\n").unwrap();
    git(&repo, &["add", "a.txt", "dir/b.txt", "c.txt"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    fs::write(repo.join("a.txt"), "alpha 2\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "second"]);

    fs::write(repo.join("c.txt"), "gamma changed\n").unwrap();
    fs::write(repo.join("u.txt"), "untracked\n").unwrap();
    let later = SystemTime::now() + Duration::from_secs(5);
    for touched in [repo.join("a.txt"), repo.join("dir").join("b.txt")] {
        File::options()
            .write(true)
            .open(touched)
            .unwrap()
            .set_modified(later)
            .unwrap();
    }
    repo
}

#[test]
fn callers_asking_for_one_scratch_name_at_once_each_get_their_own_folder() {
    let start = std::sync::Arc::new(std::sync::Barrier::new(32));
    let workers: Vec<_> = (0..32)
        .map(|_| {
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                (0..100).map(|_| scratch("shared")).collect::<Vec<_>>()
            })
        })
        .collect();
    let folders: Vec<PathBuf> = workers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();
    let distinct: std::collections::BTreeSet<_> = folders.iter().collect();
    assert_eq!(distinct.len(), folders.len());
}

#[test]
fn every_read_leaves_the_source_and_its_index_untouched() {
    let repo = stale_repo();
    let source = Source::open(&repo).unwrap();
    let before = manifest(&repo);
    let unchanged = |step: &str| assert_eq!(manifest(&repo), before, "{step} modified the source");

    let head = source.rev_parse("HEAD").unwrap();
    unchanged("rev-parse");
    assert_eq!(head.len(), 40);
    assert_eq!(source.rev_parse(&head[..7]).unwrap(), head);
    assert_eq!(head, git(&repo, &["rev-parse", "HEAD"]));

    let mut tracked = source.tracked_files().unwrap();
    tracked.sort();
    unchanged("ls-files");
    assert_eq!(
        tracked,
        [
            PathBuf::from("a.txt"),
            PathBuf::from("c.txt"),
            PathBuf::from("dir/b.txt")
        ]
    );

    assert_eq!(source.cat_file("HEAD", "a.txt").unwrap(), b"alpha 2\n");
    unchanged("cat-file");

    assert_eq!(source.changed_files().unwrap(), [PathBuf::from("c.txt")]);
    unchanged("status");

    assert_eq!(source.untracked_files().unwrap(), [PathBuf::from("u.txt")]);
    unchanged("ls-files --others");

    assert_eq!(
        source.diff_trees("HEAD~1", "HEAD").unwrap(),
        [PathBuf::from("a.txt")]
    );
    unchanged("diff-tree");
}

#[test]
fn a_file_monitor_set_in_the_repository_is_never_run() {
    let repo = scratch("monitored");
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("a.txt"), "alpha\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    git(&repo, &["config", "core.fsmonitor", "echo ran>monitored #"]);
    let source = Source::open(&repo).unwrap();
    let before = manifest(&repo);
    source.changed_files().unwrap();
    source.untracked_files().unwrap();
    source.listed_files().unwrap();
    assert_eq!(manifest(&repo), before);
}

#[test]
fn worktree_diff_would_rewrite_the_index_of_the_same_fixture() {
    let repo = stale_repo();
    let before = index_md5(&repo);
    let output = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["diff", "--name-only"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_ne!(
        index_md5(&repo),
        before,
        "fixture is not stale enough to detect an index rewrite"
    );
}

#[test]
fn unknown_revision_is_a_usage_failure() {
    let source = Source::open(&stale_repo()).unwrap();
    assert_eq!(
        source.rev_parse("no-such-branch").unwrap_err().code.code(),
        2
    );
}

#[test]
fn a_staged_rename_reports_its_source_as_changed() {
    let repo = stale_repo();
    git(&repo, &["mv", "c.txt", "renamed.txt"]);
    let source = Source::open(&repo).unwrap();
    let mut changed = source.changed_files().unwrap();
    changed.sort();
    assert_eq!(
        changed,
        [PathBuf::from("c.txt"), PathBuf::from("renamed.txt")]
    );
}

#[test]
fn a_revision_shaped_like_an_option_never_reaches_git() {
    let repo = stale_repo();
    let source = Source::open(&repo).unwrap();
    let planted = repo.join("planted.txt");
    let option = format!("--output={}", planted.display());
    assert!(source.cat_file(&option, "a.txt").is_err());
    assert!(source.diff_trees(&option, "HEAD").is_err());
    assert!(!planted.exists());
}
