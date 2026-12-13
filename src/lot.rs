use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::md5_hex;
use crate::contract::{self, ExitCode, Failure};
use crate::git_source::Source;

pub const KIND: &str = "lot";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FileState {
    Modified,
    New,
    /// Removed by the lot: `md5` is empty and `bytes` is 0.
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct LotFile {
    /// Relative to the project root, `/`-separated.
    pub path: String,
    pub md5: String,
    pub bytes: u64,
    pub state: FileState,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct LotManifest {
    pub schema: String,
    pub name: String,
    pub created_at: String,
    /// Full object name of HEAD at freeze time.
    pub base: String,
    pub files: Vec<LotFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DriftKind {
    Changed,
    Missing,
    Reappeared,
    /// The path now resolves out of the project root (link or junction); it is not read.
    Outside,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Drift {
    pub path: String,
    pub kind: DriftKind,
    pub md5_was: String,
    pub md5_now: Option<String>,
    pub bytes_was: u64,
    pub bytes_now: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LotCheckResult {
    pub name: String,
    pub identical: bool,
    pub head_moved: bool,
    pub base: String,
    pub files: usize,
    pub drift: Vec<Drift>,
}

impl LotCheckResult {
    pub fn exit_code(&self) -> ExitCode {
        if self.identical {
            ExitCode::Green
        } else {
            ExitCode::Integrity
        }
    }
}

/// Where the manifests of one project live: flat files `<project-id>.<name>.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    pub dir: PathBuf,
    pub project_id: String,
}

impl Store {
    pub fn manifest_path(&self, name: &str) -> Result<PathBuf, Failure> {
        let valid = !name.is_empty()
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !valid {
            return Err(Failure::new(
                ExitCode::Usage,
                format!("lot name {name:?}: use letters, digits, '-', '_' or '.'"),
            ));
        }
        Ok(self.dir.join(format!("{}.{name}.json", self.project_id)))
    }
}

/// Git reports paths from the repository top level, which is an ancestor of the project
/// root when `dokimasia.toml` sits in a subdirectory; this is the project root below it.
pub fn project_prefix(source: &Source, root: &Path) -> Result<PathBuf, Failure> {
    let canonical = |p: &Path| p.canonicalize().map_err(|e| io_failure(p, e));
    let top = canonical(source.root())?;
    let project = canonical(root)?;
    project
        .strip_prefix(&top)
        .map(Path::to_path_buf)
        .map_err(|_| {
            Failure::new(
                ExitCode::Usage,
                format!(
                    "{}: outside the git repository {}",
                    root.display(),
                    top.display()
                ),
            )
        })
}

/// Git paths under `prefix`, made relative to it; the others are outside the project.
pub fn under_prefix(paths: Vec<PathBuf>, prefix: &Path) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter_map(|p| p.strip_prefix(prefix).ok().map(Path::to_path_buf))
        .collect()
}

/// Files the working tree changed against HEAD, plus untracked ones, from status and
/// ls-files: diffing the worktree would rewrite the index.
pub fn from_diff(source: &Source, prefix: &Path) -> Result<Vec<PathBuf>, Failure> {
    let mut files: BTreeSet<PathBuf> = under_prefix(source.changed_files()?, prefix)
        .into_iter()
        .collect();
    files.extend(under_prefix(source.untracked_files()?, prefix));
    Ok(files.into_iter().collect())
}

/// `files` are absolute or relative to `root`; so are the paths in `tracked`.
pub fn freeze(
    store: &Store,
    root: &Path,
    base: &str,
    name: &str,
    files: &[PathBuf],
    tracked: &HashSet<PathBuf>,
    created_at: String,
) -> Result<LotManifest, Failure> {
    let target = store.manifest_path(name)?;
    let manifest = build(root, base, name, files, tracked, created_at)?;
    fs::create_dir_all(&store.dir).map_err(|e| io_failure(&store.dir, e))?;
    contract::write_json_atomic(&target, &manifest).map_err(|e| io_failure(&target, e))?;
    Ok(manifest)
}

/// The manifest `freeze` would write, kept in memory.
pub fn build(
    root: &Path,
    base: &str,
    name: &str,
    files: &[PathBuf],
    tracked: &HashSet<PathBuf>,
    created_at: String,
) -> Result<LotManifest, Failure> {
    if files.is_empty() {
        return Err(Failure::new(
            ExitCode::Usage,
            "lot freeze: no file to freeze",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for file in files {
        let rel = relative_to_root(root, file)?;
        let key = slash_path(&rel);
        if !seen.insert(key.clone()) {
            continue;
        }
        let abs = root.join(&rel);
        let is_tracked = tracked.contains(&rel);
        let entry = match read_file(&abs)? {
            Some(bytes) => LotFile {
                path: key,
                md5: md5_hex(&bytes),
                bytes: bytes.len() as u64,
                state: if is_tracked {
                    FileState::Modified
                } else {
                    FileState::New
                },
            },
            None if is_tracked => LotFile {
                path: key,
                md5: String::new(),
                bytes: 0,
                state: FileState::Deleted,
            },
            None => {
                return Err(Failure::new(
                    ExitCode::Usage,
                    format!("{key}: neither a file nor a tracked path"),
                ));
            }
        };
        entries.push(entry);
    }
    Ok(LotManifest {
        schema: contract::schema_id(KIND),
        name: name.to_string(),
        created_at,
        base: base.to_string(),
        files: entries,
    })
}

pub fn load(store: &Store, name: &str) -> Result<LotManifest, Failure> {
    let path = store.manifest_path(name)?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(Failure::new(
                ExitCode::Usage,
                format!("unknown lot {name:?}"),
            ));
        }
        Err(e) => return Err(io_failure(&path, e)),
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        Failure::new(
            ExitCode::Integrity,
            format!("{}: unreadable manifest: {e}", path.display()),
        )
    })
}

/// `root` joined with the manifest path `rel`, or `None` when it leaves `root` lexically or
/// through a link.
pub fn confined_path(root: &Path, rel: &str) -> Result<Option<PathBuf>, Failure> {
    let path = normalize(&root.join(rel));
    Ok(confined(root, &path)?.then_some(path))
}

pub fn check(
    store: &Store,
    root: &Path,
    head: &str,
    name: &str,
) -> Result<LotCheckResult, Failure> {
    let manifest = load(store, name)?;
    let mut drift = Vec::new();
    for f in &manifest.files {
        let Some(path) = confined_path(root, &f.path)? else {
            drift.push(Drift {
                path: f.path.clone(),
                kind: DriftKind::Outside,
                md5_was: f.md5.clone(),
                md5_now: None,
                bytes_was: f.bytes,
                bytes_now: None,
            });
            continue;
        };
        let now = read_file(&path)?;
        let kind = match (&now, f.state) {
            (Some(_), FileState::Deleted) => Some(DriftKind::Reappeared),
            (None, FileState::Deleted) => None,
            (None, _) => Some(DriftKind::Missing),
            (Some(b), _) if b.len() as u64 != f.bytes || md5_hex(b) != f.md5 => {
                Some(DriftKind::Changed)
            }
            (Some(_), _) => None,
        };
        if let Some(kind) = kind {
            drift.push(Drift {
                path: f.path.clone(),
                kind,
                md5_was: f.md5.clone(),
                md5_now: now.as_deref().map(md5_hex),
                bytes_was: f.bytes,
                bytes_now: now.as_ref().map(|b| b.len() as u64),
            });
        }
    }
    Ok(LotCheckResult {
        name: manifest.name,
        identical: drift.is_empty(),
        head_moved: head != manifest.base,
        base: manifest.base,
        files: manifest.files.len(),
        drift,
    })
}

pub fn freeze_summary(m: &LotManifest) -> String {
    let count = |s: FileState| m.files.iter().filter(|f| f.state == s).count();
    format!(
        "lot {}: {} files frozen ({} modified, {} new, {} deleted), base {}",
        m.name,
        m.files.len(),
        count(FileState::Modified),
        count(FileState::New),
        count(FileState::Deleted),
        short(&m.base)
    )
}

pub fn check_summary(r: &LotCheckResult) -> Vec<String> {
    let moved = if r.head_moved { ", HEAD moved" } else { "" };
    if r.identical {
        return vec![format!(
            "lot {}: {} files, identical (base {}{moved})",
            r.name,
            r.files,
            short(&r.base)
        )];
    }
    let mut lines = vec![format!(
        "lot {}: {} of {} files drifted (base {}{moved})",
        r.name,
        r.drift.len(),
        r.files,
        short(&r.base)
    )];
    for d in &r.drift {
        let now = match (&d.md5_now, d.bytes_now) {
            (Some(md5), Some(bytes)) => format!("{} {bytes}B", short(md5)),
            _ => "absent".into(),
        };
        let was = if d.md5_was.is_empty() {
            "absent".into()
        } else {
            format!("{} {}B", short(&d.md5_was), d.bytes_was)
        };
        let kind = match d.kind {
            DriftKind::Changed => "changed",
            DriftKind::Missing => "missing",
            DriftKind::Reappeared => "reappeared",
            DriftKind::Outside => "outside",
        };
        lines.push(format!("  {kind:<10} {}  {was} -> {now}", d.path));
    }
    lines
}

fn short(s: &str) -> &str {
    &s[..s.len().min(7)]
}

fn read_file(path: &Path) -> Result<Option<Vec<u8>>, Failure> {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => Err(Failure::new(
            ExitCode::Usage,
            format!("{}: is a directory", path.display()),
        )),
        Ok(_) => fs::read(path).map(Some).map_err(|e| io_failure(path, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_failure(path, e)),
    }
}

/// The relative path is lexical; containment is also checked on canonical paths, so a
/// junction or link out of the root is refused.
pub(crate) fn relative_to_root(root: &Path, file: &Path) -> Result<PathBuf, Failure> {
    let outside = || {
        Failure::new(
            ExitCode::Usage,
            format!(
                "{}: outside the project root {}",
                file.display(),
                root.display()
            ),
        )
    };
    let normal = normalize(&root.join(file));
    let rel = normal
        .strip_prefix(normalize(root))
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .ok_or_else(outside)?;
    if confined(root, &normal)? {
        Ok(rel)
    } else {
        Err(outside())
    }
}

/// `normal` is lexically normalized; it must stay under `root` both lexically and once
/// canonicalized.
fn confined(root: &Path, normal: &Path) -> Result<bool, Failure> {
    if !normal.starts_with(normalize(root)) {
        return Ok(false);
    }
    let canonical_root = root.canonicalize().map_err(|e| io_failure(root, e))?;
    Ok(canonical_existing(normal)?.starts_with(&canonical_root))
}

/// Canonical form of `path`, resolved through its nearest existing ancestor when the
/// file itself is gone (a deleted file in a lot).
fn canonical_existing(path: &Path) -> Result<PathBuf, Failure> {
    let mut existing = path;
    let mut missing = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        missing.push(existing.file_name().unwrap_or_default());
        existing = existing.parent().unwrap_or(Path::new(""));
        if existing.as_os_str().is_empty() {
            return Ok(path.to_path_buf());
        }
    }
    let mut canonical = existing
        .canonicalize()
        .map_err(|e| io_failure(existing, e))?;
    canonical.extend(missing.into_iter().rev());
    Ok(canonical)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn slash_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn io_failure(path: &Path, e: io::Error) -> Failure {
    Failure::new(ExitCode::Environment, format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "6934ec6299fad10b0e1ff9c2491af1b32e0986b3";

    /// Project root and state dir under the test temp dir; files removed one by one.
    struct Fixture {
        top: PathBuf,
        root: PathBuf,
        store: Store,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let top =
                std::env::temp_dir().join(format!("dokimasia-lot-{}-{name}", std::process::id()));
            let root = top.join("project");
            fs::create_dir_all(root.join("src")).unwrap();
            let store = Store {
                dir: top.join("lots"),
                project_id: "project-0a1b2c3d".into(),
            };
            Fixture { top, root, store }
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            fs::write(self.root.join(rel), bytes).unwrap();
        }

        fn freeze(&self, files: &[&str], tracked: &[&str]) -> Result<LotManifest, Failure> {
            let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            let tracked = tracked.iter().map(PathBuf::from).collect();
            freeze(
                &self.store,
                &self.root,
                BASE,
                "lot-a",
                &files,
                &tracked,
                "2026-12-10T12:00:00Z".into(),
            )
        }

        fn check(&self) -> Result<LotCheckResult, Failure> {
            check(&self.store, &self.root, BASE, "lot-a")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for dir in [
                self.root.join("src"),
                self.root.clone(),
                self.store.dir.clone(),
            ] {
                for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let _ = fs::remove_file(entry.path());
                }
                let _ = fs::remove_dir(&dir);
            }
            let _ = fs::remove_dir(&self.top);
        }
    }

    #[test]
    fn unchanged_lot_is_identical() {
        let fx = Fixture::new("same");
        fx.write("src/a.ts", b"export const a = 1\n");
        fx.write("src/new.ts", b"new\n");
        let m = fx
            .freeze(&["src/a.ts", "src/new.ts"], &["src/a.ts"])
            .unwrap();
        assert_eq!(m.schema, "dokimasia.lot/1");
        assert_eq!(m.files[0].state, FileState::Modified);
        assert_eq!(m.files[1].state, FileState::New);
        let r = fx.check().unwrap();
        assert!(r.identical && !r.head_moved);
        assert_eq!(r.exit_code(), ExitCode::Green);
        assert_eq!(
            check_summary(&r),
            ["lot lot-a: 2 files, identical (base 6934ec6)"]
        );
    }

    #[test]
    fn one_changed_byte_is_integrity_drift() {
        let fx = Fixture::new("byte");
        fx.write("src/a.ts", b"export const a = 1\n");
        fx.freeze(&["src/a.ts"], &["src/a.ts"]).unwrap();
        fx.write("src/a.ts", b"export const a = 2\n");
        let r = fx.check().unwrap();
        assert_eq!(r.exit_code(), ExitCode::Integrity);
        assert_eq!(r.drift[0].kind, DriftKind::Changed);
        assert_eq!(r.drift[0].bytes_now, Some(r.drift[0].bytes_was));
    }

    #[test]
    fn a_removed_cr_changes_size_and_is_drift() {
        let fx = Fixture::new("crlf");
        fx.write("src/a.ts", b"line\r\n");
        fx.freeze(&["src/a.ts"], &["src/a.ts"]).unwrap();
        fx.write("src/a.ts", b"line\n");
        let r = fx.check().unwrap();
        assert_eq!(r.exit_code(), ExitCode::Integrity);
        assert_eq!((r.drift[0].bytes_was, r.drift[0].bytes_now), (6, Some(5)));
    }

    #[test]
    fn deleted_file_is_frozen_and_reported_when_it_reappears() {
        let fx = Fixture::new("deleted");
        let m = fx.freeze(&["src/gone.ts"], &["src/gone.ts"]).unwrap();
        assert_eq!(m.files[0].state, FileState::Deleted);
        assert!(fx.check().unwrap().identical);
        fx.write("src/gone.ts", b"back\n");
        let r = fx.check().unwrap();
        assert_eq!(r.drift[0].kind, DriftKind::Reappeared);
        assert_eq!(
            check_summary(&r)[1],
            "  reappeared src/gone.ts  absent -> 8f877cc 5B"
        );
    }

    #[test]
    fn missing_frozen_file_is_drift() {
        let fx = Fixture::new("missing");
        fx.write("src/a.ts", b"a\n");
        fx.freeze(&["src/a.ts"], &[]).unwrap();
        fs::remove_file(fx.root.join("src/a.ts")).unwrap();
        let r = fx.check().unwrap();
        assert_eq!(r.drift[0].kind, DriftKind::Missing);
        assert_eq!(r.drift[0].md5_now, None);
    }

    #[test]
    fn moved_head_is_reported_without_drift() {
        let fx = Fixture::new("head");
        fx.write("src/a.ts", b"a\n");
        fx.freeze(&["src/a.ts"], &["src/a.ts"]).unwrap();
        let r = check(
            &fx.store,
            &fx.root,
            "0000000000000000000000000000000000000000",
            "lot-a",
        )
        .unwrap();
        assert!(r.identical && r.head_moved);
        assert_eq!(r.exit_code(), ExitCode::Green);
    }

    #[test]
    fn unknown_lot_is_a_usage_error() {
        let fx = Fixture::new("unknown");
        assert_eq!(fx.check().unwrap_err().code, ExitCode::Usage);
    }

    #[test]
    fn untracked_absent_path_is_refused() {
        let fx = Fixture::new("absent");
        assert_eq!(
            fx.freeze(&["src/nope.ts"], &[]).unwrap_err().code,
            ExitCode::Usage
        );
    }

    #[test]
    fn path_outside_the_root_is_refused() {
        let fx = Fixture::new("outside");
        let err = fx.freeze(&["../escape.ts"], &[]).unwrap_err();
        assert!(err.reason.contains("outside the project root"));
    }

    #[test]
    fn git_paths_are_rebased_on_the_project_subdirectory() {
        let git = vec![
            PathBuf::from("app/src/a.ts"),
            PathBuf::from("other/b.ts"),
            PathBuf::from("app/c.ts"),
        ];
        assert_eq!(
            under_prefix(git.clone(), Path::new("app")),
            [PathBuf::from("src/a.ts"), PathBuf::from("c.ts")]
        );
        assert_eq!(under_prefix(git.clone(), Path::new("")), git);
    }

    #[test]
    fn directory_is_refused() {
        let fx = Fixture::new("dir");
        assert!(
            fx.freeze(&["src"], &[])
                .unwrap_err()
                .reason
                .contains("directory")
        );
    }

    #[test]
    fn lot_name_cannot_escape_the_store() {
        let store = Store {
            dir: PathBuf::from("/state/lots"),
            project_id: "p".into(),
        };
        for bad in ["../x", "a/b", "a\\b", "", ".hidden"] {
            assert_eq!(
                store.manifest_path(bad).unwrap_err().code,
                ExitCode::Usage,
                "{bad:?}"
            );
        }
        assert!(store.manifest_path("lot-a.v2").is_ok());
    }

    #[test]
    fn duplicate_paths_are_frozen_once() {
        let fx = Fixture::new("dup");
        fx.write("src/a.ts", b"a\n");
        let m = fx.freeze(&["src/a.ts", "./src/a.ts"], &[]).unwrap();
        assert_eq!(m.files.len(), 1);
    }
}
