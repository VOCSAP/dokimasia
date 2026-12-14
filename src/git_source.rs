use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::contract::{ExitCode, Failure};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};

/// Read-only view of the source checkout. Only commands measured to leave `.git/index`
/// untouched: `git diff` against the index or worktree rewrites it even with
/// `GIT_OPTIONAL_LOCKS=0`, so changes come from `status` and diffs are tree-to-tree only.
/// Git runs with `-C`, from a cwd outside the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    root: PathBuf,
}

impl Source {
    pub fn open(path: &Path) -> Result<Source, Failure> {
        let top = git(path, &["rev-parse", "--show-toplevel"])?;
        Ok(Source {
            root: PathBuf::from(String::from_utf8_lossy(&top).trim()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Full 40-hex object name of the commit `rev` points to.
    pub fn rev_parse(&self, rev: &str) -> Result<String, Failure> {
        let spec = format!("{rev}^{{commit}}");
        let out = git(
            &self.root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &spec,
            ],
        )
        .map_err(|_| {
            Failure::new(
                ExitCode::Usage,
                format!("cannot resolve {rev:?} to a commit"),
            )
        })?;
        let sha = String::from_utf8_lossy(&out).trim().to_string();
        if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(sha)
        } else {
            Err(Failure::new(
                ExitCode::Usage,
                format!("{rev:?} did not resolve to a 40-hex commit: {sha:?}"),
            ))
        }
    }

    pub fn git_dir(&self) -> Result<PathBuf, Failure> {
        let out = git(&self.root, &["rev-parse", "--absolute-git-dir"])?;
        Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
    }

    /// The git directory every worktree of the repository shares.
    pub fn git_common_dir(&self) -> Result<PathBuf, Failure> {
        let out = git(
            &self.root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Ok(PathBuf::from(String::from_utf8_lossy(&out).trim()))
    }

    /// Short name of the checked-out branch; `None` on a detached HEAD.
    pub fn branch(&self) -> Result<Option<String>, Failure> {
        let out = git(&self.root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        let name = String::from_utf8_lossy(&out).trim().to_string();
        Ok((name != "HEAD" && !name.is_empty()).then_some(name))
    }

    /// Commits reachable from `to` and not from `from`; both are resolved to commits first.
    pub fn count_commits(&self, from: &str, to: &str) -> Result<u64, Failure> {
        let range = format!("{}..{}", self.rev_parse(from)?, self.rev_parse(to)?);
        let out = git(&self.root, &["rev-list", "--count", &range])?;
        String::from_utf8_lossy(&out).trim().parse().map_err(|_| {
            Failure::new(
                ExitCode::Environment,
                format!("git rev-list --count {range}: not a number"),
            )
        })
    }

    pub fn tracked_files(&self) -> Result<Vec<PathBuf>, Failure> {
        git(&self.root, &["ls-files", "-z"]).map(|out| split_nul(&out))
    }

    /// Tracked and untracked paths, ignored ones left out, in one git process: starting one
    /// costs far more than the listing.
    pub fn listed_files(&self) -> Result<Vec<PathBuf>, Failure> {
        let args = [
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ];
        git(&self.root, &args).map(|out| split_nul(&out))
    }

    /// `rev` is resolved first, so a value starting with `-` can never reach git as an option.
    pub fn cat_file(&self, rev: &str, path: &str) -> Result<Vec<u8>, Failure> {
        let sha = self.rev_parse(rev)?;
        git(&self.root, &["cat-file", "blob", &format!("{sha}:{path}")])
    }

    /// Tracked paths that differ from HEAD in the index or the worktree.
    pub fn changed_files(&self) -> Result<Vec<PathBuf>, Failure> {
        git(
            &self.root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=no"],
        )
        .map(|out| parse_porcelain(&out))
    }

    pub fn untracked_files(&self) -> Result<Vec<PathBuf>, Failure> {
        git(
            &self.root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )
        .map(|out| split_nul(&out))
    }

    pub fn diff_trees(&self, from: &str, to: &str) -> Result<Vec<PathBuf>, Failure> {
        let (from, to) = (self.rev_parse(from)?, self.rev_parse(to)?);
        git(
            &self.root,
            &[
                "diff-tree",
                "-r",
                "--name-only",
                "-z",
                "--no-commit-id",
                &from,
                &to,
            ],
        )
        .map(|out| split_nul(&out))
    }
}

pub const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// A listing past this size is refused rather than silently cut.
const GIT_OUTPUT_LIMIT: usize = 256 * 1024 * 1024;

/// Every inherited `GIT_*` variable is dropped: `GIT_DIR`, `GIT_INDEX_FILE` or
/// `GIT_WORK_TREE` from a calling hook would point the read at another repository or index.
/// The file monitor is turned off: it is a command of the repository config, run by a mere read.
fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
    let mut argv: Vec<OsString> = vec!["git".into(), "-c".into(), "core.fsmonitor=false".into()];
    argv.extend(["-C".into(), repo.as_os_str().into()]);
    argv.extend(args.iter().map(OsString::from));
    let spec = Spec {
        argv,
        cwd: std::env::temp_dir(),
        env: EnvPolicy {
            inherit: true,
            purge_prefixes: vec!["GIT_".to_string()],
            purge_exact: Vec::new(),
            set: vec![("GIT_OPTIONAL_LOCKS".into(), "0".into())],
        },
        timeout: Some(GIT_TIMEOUT),
        output: Output::Capture {
            limit: GIT_OUTPUT_LIMIT,
        },
    };
    let run = runner::run(&spec, &Cancel::new());
    let failed = |detail: String| {
        Failure::new(
            ExitCode::Environment,
            format!("git {}: {detail}", args.join(" ")),
        )
    };
    match run.outcome {
        Outcome::Exited { code: 0 } if run.capture_truncated => {
            Err(failed(format!("output exceeds {GIT_OUTPUT_LIMIT} bytes")))
        }
        Outcome::Exited { code: 0 } => Ok(run.stdout),
        Outcome::Exited { .. } => {
            let stderr = String::from_utf8_lossy(&run.stderr);
            let first = stderr
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("")
                .trim();
            Err(failed(first.to_string()))
        }
        Outcome::TimedOut => Err(failed(format!("timed out after {GIT_TIMEOUT:?}"))),
        Outcome::Interrupted => Err(failed("interrupted".to_string())),
        Outcome::SpawnFailed { reason } => Err(failed(reason)),
    }
}

fn split_nul(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(String::from_utf8_lossy(entry).into_owned()))
        .collect()
}

/// Entries are `XY path\0`; a rename or copy (`R`/`C` in X or Y) is followed by its source
/// path. The source of a rename differs from HEAD (it is gone), so it is reported; the
/// source of a copy is unchanged and skipped.
fn parse_porcelain(bytes: &[u8]) -> Vec<PathBuf> {
    let mut entries = bytes.split(|&b| b == 0).filter(|entry| !entry.is_empty());
    let mut paths = Vec::new();
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        paths.push(PathBuf::from(
            String::from_utf8_lossy(&entry[3..]).into_owned(),
        ));
        let status = &entry[..2];
        if status.contains(&b'R') {
            if let Some(source) = entries.next() {
                paths.push(PathBuf::from(String::from_utf8_lossy(source).into_owned()));
            }
        } else if status.contains(&b'C') {
            entries.next();
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn porcelain_reports_both_sides_of_a_staged_rename() {
        let raw = b" M c.txt\0R  new name.txt\0old name.txt\0A  added.txt\0";
        assert_eq!(
            parse_porcelain(raw),
            paths(&["c.txt", "new name.txt", "old name.txt", "added.txt"])
        );
    }

    #[test]
    fn porcelain_reports_both_sides_of_a_worktree_rename() {
        assert_eq!(
            parse_porcelain(b" R new.txt\0old.txt\0"),
            paths(&["new.txt", "old.txt"])
        );
    }

    #[test]
    fn porcelain_keeps_only_the_target_of_a_copy() {
        assert_eq!(
            parse_porcelain(b"C  copy.txt\0source.txt\0 C copy2.txt\0source2.txt\0"),
            paths(&["copy.txt", "copy2.txt"])
        );
    }

    #[test]
    fn nul_split_ignores_the_trailing_terminator() {
        assert_eq!(
            split_nul(b"a\0dir/b\0"),
            [PathBuf::from("a"), PathBuf::from("dir/b")]
        );
    }
}
