use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::contract::{ExitCode, Failure};
use crate::runner;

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

    pub fn tracked_files(&self) -> Result<Vec<PathBuf>, Failure> {
        git(&self.root, &["ls-files", "-z"]).map(|out| split_nul(&out))
    }

    pub fn cat_file(&self, rev: &str, path: &str) -> Result<Vec<u8>, Failure> {
        git(&self.root, &["cat-file", "blob", &format!("{rev}:{path}")])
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
        git(
            &self.root,
            &[
                "diff-tree",
                "-r",
                "--name-only",
                "-z",
                "--no-commit-id",
                from,
                to,
            ],
        )
        .map(|out| split_nul(&out))
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, Failure> {
    let program = runner::resolve_program(
        OsStr::new("git"),
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PATHEXT").as_deref(),
    )
    .ok_or_else(|| Failure::new(ExitCode::Environment, "git not found on PATH"))?;
    let output = Command::new(program)
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Failure::new(ExitCode::Environment, format!("git failed to start: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim();
        return Err(Failure::new(
            ExitCode::Environment,
            format!("git {}: {first}", args.join(" ")),
        ));
    }
    Ok(output.stdout)
}

fn split_nul(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(String::from_utf8_lossy(entry).into_owned()))
        .collect()
}

/// Entries are `XY path\0`; for a rename or copy (`R`/`C` in X) the next entry is the
/// source path and is skipped.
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
        if matches!(entry[0], b'R' | b'C') {
            entries.next();
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_skips_the_source_path_of_a_rename() {
        let raw = b" M c.txt\0R  new name.txt\0old name.txt\0A  added.txt\0";
        assert_eq!(
            parse_porcelain(raw),
            [
                PathBuf::from("c.txt"),
                PathBuf::from("new name.txt"),
                PathBuf::from("added.txt")
            ]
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
