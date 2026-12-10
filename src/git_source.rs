use std::path::{Path, PathBuf};

use crate::contract::Failure;

/// Read-only view of the source checkout. Only commands that leave `.git/index` untouched:
/// `git diff` against the index or worktree rewrites it, so only tree-to-tree diffs exist here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub root: PathBuf,
}

impl Source {
    pub fn open(_root: &Path) -> Result<Source, Failure> {
        Err(Failure::not_implemented("git source"))
    }

    /// Full 40-hex object name.
    pub fn rev_parse(&self, _rev: &str) -> Result<String, Failure> {
        Err(Failure::not_implemented("git rev-parse"))
    }

    pub fn tracked_files(&self) -> Result<Vec<PathBuf>, Failure> {
        Err(Failure::not_implemented("git ls-files"))
    }

    /// Tracked paths that differ from HEAD, via `status --porcelain=v1 -z --untracked-files=no`.
    pub fn changed_files(&self) -> Result<Vec<PathBuf>, Failure> {
        Err(Failure::not_implemented("git status"))
    }

    pub fn untracked_files(&self) -> Result<Vec<PathBuf>, Failure> {
        Err(Failure::not_implemented("git ls-files --others"))
    }

    pub fn diff_trees(&self, _from: &str, _to: &str) -> Result<Vec<PathBuf>, Failure> {
        Err(Failure::not_implemented("git diff tree-to-tree"))
    }
}
