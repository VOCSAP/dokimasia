//! The persistent mirror of a project: a clone with its installed dependencies, reused only
//! while a content manifest proves that they did not change. Nothing in it is ever deleted:
//! what a command left behind is moved into the run's work directory, and a mirror that cannot
//! be trusted is handed whole to the scratch provider.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::attest::{self, Links, Manifest};
use crate::clone::{self, ToolchainCheck};
use crate::config::{self, Config, md5_hex};
use crate::contract::{self, Cleanup, CleanupStatus, ExitCode, Failure};
use crate::git_source::Source;
use crate::links;
use crate::lot::{self, FileState, LotManifest};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};
use crate::state::{self, LogKind, RunFiles};
use crate::temp::{self, ScratchProvider};

const SCHEMA: &str = "dokimasia.mirror/1";
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const LISTING_LIMIT: usize = 256 * 1024 * 1024;
/// Attempts to move an entry that another program, a virus scanner say, still holds open.
const MOVE_ATTEMPTS: u32 = 20;
const MOVE_PAUSE: Duration = Duration::from_millis(100);
/// Parts of the clone's git dir that could change what a later git command runs.
const GIT_PARTS: [&str; 3] = [".git/config", ".git/hooks", ".git/info"];

pub fn dir(home: &Path) -> PathBuf {
    home.join("mirrors")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Restored and attested at the end of its last run: the only reusable state.
    Clean,
    /// Written before anything runs in the mirror.
    Dirty,
    /// An attestation failed.
    Poisoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub schema: String,
    pub path: String,
    pub status: Status,
    pub stamp: String,
    /// Root of the checkout the mirror serves; a record may not hold it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

fn record_path(home: &Path, project_id: &str) -> PathBuf {
    dir(home).join(format!("{project_id}.json"))
}

fn manifest_path(home: &Path, project_id: &str) -> PathBuf {
    dir(home).join(format!("{project_id}.manifest.json"))
}

pub fn record(home: &Path, project_id: &str) -> Option<Record> {
    let bytes = fs::read(record_path(home, project_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DropResult {
    /// The mirror recorded when the command started.
    pub mirror: Option<RecordedMirror>,
    pub record_erased: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RecordedMirror {
    pub path: String,
    pub status: Status,
    pub stamp: String,
}

pub struct Dropped {
    pub result: DropResult,
    /// What became of the folder.
    pub cleanup: Cleanup,
    /// The id to drop again once the folder is removed by hand: the mirror of a gone project.
    pub by_hand: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ListResult {
    pub mirrors: Vec<Listed>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Listed {
    /// What `mirror drop --id` takes.
    pub id: String,
    /// Null when the record does not tell it.
    pub project: Option<String>,
    /// Null when the project is unknown or cannot be examined.
    pub project_exists: Option<bool>,
    /// Null when the record cannot be read.
    pub mirror: Option<RecordedMirror>,
}

pub fn list(home: &Path) -> Result<ListResult, Failure> {
    let folder = dir(home);
    let mut mirrors = Vec::new();
    let entries = match fs::read_dir(&folder) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ListResult { mirrors }),
        read => read.map_err(|e| environment(&folder, e))?,
    };
    for entry in entries {
        let entry = entry.map_err(|e| environment(&folder, e))?;
        // Manifests, locks and lock owners are named `<id>.<kind>...`, which is no id.
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| config::is_project_id(id))
            .map(str::to_string)
        else {
            continue;
        };
        let record = record(home, &id);
        let project = record.as_ref().and_then(|r| r.project.clone());
        mirrors.push(Listed {
            project_exists: project.as_deref().and_then(is_folder),
            project,
            mirror: record.map(RecordedMirror::from),
            id,
        });
    }
    mirrors.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(ListResult { mirrors })
}

fn is_folder(path: &str) -> Option<bool> {
    match fs::metadata(path) {
        Ok(meta) => Some(meta.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

pub fn list_summary(result: &ListResult) -> Vec<String> {
    if result.mirrors.is_empty() {
        return vec!["mirror list: no mirror recorded".to_string()];
    }
    result
        .mirrors
        .iter()
        .map(|listed| {
            let id = &listed.id;
            let Some(mirror) = &listed.mirror else {
                return format!("{id}  unreadable record");
            };
            let status = mirror.status.word();
            match (&listed.project, listed.project_exists) {
                (None, _) => format!("{id}  {status}  project unknown"),
                (Some(root), Some(true)) => format!("{id}  {status}  {root}"),
                (Some(root), Some(false)) => format!("{id}  {status}  {root}  (project gone)"),
                (Some(root), None) => format!("{id}  {status}  {root}  (cannot be examined)"),
            }
        })
        .collect()
}

/// Refuses a records folder that is a link: what is written or removed through it lies
/// elsewhere.
pub fn check_folder(home: &Path) -> Result<(), Failure> {
    let folder = dir(home);
    match fs::symlink_metadata(&folder) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => real_folder(&folder).map_err(refused),
    }
}

/// What a reader of the records says when their folder is a link: it reads through it.
pub fn folder_warning(home: &Path) -> Option<String> {
    let folder = dir(home);
    fs::symlink_metadata(&folder)
        .is_ok_and(|meta| temp::is_link(&meta))
        .then(|| format!("records folder is a link: {}", folder.display()))
}

/// `mirror drop --id`: refuses an id under which nothing is recorded, before anything is
/// written.
pub fn check_recorded(home: &Path, id: &str) -> Result<(), Failure> {
    let usage = |why: &str| Failure::new(ExitCode::Usage, format!("--id {id:?}: {why}"));
    if !config::is_project_id(id) {
        return Err(usage("not a mirror id, see `mirror list`"));
    }
    if !record_path(home, id).is_file() {
        return Err(usage("no mirror recorded under it, see `mirror list`"));
    }
    Ok(())
}

/// Hands the recorded mirror to the provider and forgets it; the caller holds the mirror
/// lock. The record stays as long as the folder does, so that its path is not lost. A mirror
/// under one of `sources` or in its repository is left alone.
pub fn drop_recorded(
    home: &Path,
    project_id: &str,
    sources: &[PathBuf],
    provider: Option<&ScratchProvider>,
    cancel: &Cancel,
) -> Result<Dropped, Failure> {
    let path = record_path(home, project_id);
    let bytes = match fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Dropped {
                result: DropResult {
                    mirror: None,
                    record_erased: false,
                },
                cleanup: Cleanup::none(),
                by_hand: None,
            });
        }
        read => read.map_err(|e| environment(&path, e))?,
    };
    let record: Record = serde_json::from_slice(&bytes)
        .map_err(|e| refused(format!("{}: unreadable mirror record: {e}", path.display())))?;
    let top = PathBuf::from(&record.path);
    let mut cleanup = match fs::symlink_metadata(&top) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Cleanup::none(),
        Err(e) => return Err(environment(&top, e)),
        Ok(_) => {
            mirror_folders(&top).map_err(refused)?;
            if sources.iter().any(|s| state::inside_source(&top, s)) {
                return Err(refused(format!(
                    "mirror {} is inside the source: left alone",
                    top.display()
                )));
            }
            if provider.is_some() {
                // A removal that stops halfway must not leave a mirror a battery would reuse.
                let dirty = Record {
                    status: Status::Dirty,
                    ..record.clone()
                };
                contract::write_json_atomic(&path, &dirty).map_err(|e| environment(&path, e))?;
            }
            temp::remove(provider, &top, PROVIDER_TIMEOUT, cancel)
        }
    };
    let record_erased = cleanup.status != CleanupStatus::Left;
    if record_erased {
        for file in [path, manifest_path(home, project_id)] {
            match fs::remove_file(&file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(environment(&file, e));
                }
                _ => {}
            }
        }
    }
    let gone = record
        .project
        .as_deref()
        .is_some_and(|root| !Path::new(root).is_dir());
    let by_hand = (gone && !record_erased).then(|| project_id.to_string());
    if by_hand.is_some() {
        // A provider that scopes folders by repository refuses this command too.
        cleanup.operator_command = None;
    }
    Ok(Dropped {
        result: DropResult {
            mirror: Some(record.into()),
            record_erased,
        },
        cleanup,
        by_hand,
    })
}

impl From<Record> for RecordedMirror {
    fn from(record: Record) -> Self {
        RecordedMirror {
            path: record.path,
            status: record.status,
            stamp: record.stamp,
        }
    }
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Status::Clean => "clean",
            Status::Dirty => "dirty",
            Status::Poisoned => "poisoned",
        }
    }
}

pub fn drop_summary(dropped: &Dropped) -> Vec<String> {
    let Some(mirror) = &dropped.result.mirror else {
        return vec!["mirror drop: no mirror recorded for this project".to_string()];
    };
    let was = mirror.status.word();
    let path = &mirror.path;
    let cleanup = &dropped.cleanup;
    let mut lines = vec![match cleanup.status {
        CleanupStatus::Removed => format!("mirror drop: removed {path} (was {was})"),
        CleanupStatus::Left => format!(
            "mirror drop: left {path} (was {was}), record kept: {}",
            cleanup.reason.as_deref().unwrap_or_default()
        ),
        _ => format!("mirror drop: {path} is already gone, record erased (was {was})"),
    }];
    if let Some(command) = &cleanup.operator_command {
        lines.push(format!("remove by hand: {command}"));
    }
    if let Some(id) = &dropped.by_hand {
        lines.push(format!(
            "remove by hand: delete the folder {path}, then run `mirror drop --id {id}` again"
        ));
    }
    lines
}

/// Refuses a `[mirror]` section whose paths could leave the project or reach the git dir.
pub fn validate(section: Option<&config::Mirror>) -> Result<(), Failure> {
    let Some(section) = section else {
        return Ok(());
    };
    let usage = |reason: String| Failure::new(ExitCode::Usage, reason);
    for dir in &section.reuse_dirs {
        let normal = slashed(Path::new(dir));
        let in_git = Path::new(&normal)
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"));
        if !clone::plain_relative(dir) || normal.is_empty() || in_git {
            return Err(usage(format!(
                "mirror.reuse_dirs {dir:?}: a folder inside the project, outside .git"
            )));
        }
    }
    for file in &section.stamp_files {
        if !clone::plain_relative(file) {
            return Err(usage(format!(
                "mirror.stamp_files {file:?}: a file inside the project"
            )));
        }
    }
    for install in &section.install {
        if !clone::plain_relative(&install.cwd) {
            return Err(usage(format!(
                "mirror.install {:?}: cwd {:?} must be a relative path inside the project",
                install.name, install.cwd
            )));
        }
    }
    Ok(())
}

/// `path` without `.` components, `/`-separated.
fn slashed(path: &Path) -> String {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OverlayFile {
    path: String,
    /// `None` for a file the lot deletes.
    bytes: Option<Vec<u8>>,
    new: bool,
}

/// The lot's content, read once: the checkout may change while the mirror is in use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overlay {
    files: Vec<OverlayFile>,
}

impl Overlay {
    /// Reads the files of `manifest` under `root` and refuses any that drifted from it.
    pub fn freeze(root: &Path, manifest: Option<&LotManifest>) -> Result<Overlay, Failure> {
        let integrity = |reason: String| Failure::new(ExitCode::Integrity, reason);
        let mut files = Vec::new();
        for f in manifest.iter().flat_map(|m| &m.files) {
            let source = lot::confined_path(root, &f.path)?
                .ok_or_else(|| integrity(format!("{}: resolves outside the project", f.path)))?;
            let bytes = if f.state == FileState::Deleted {
                None
            } else {
                let bytes = fs::read(&source)
                    .map_err(|e| integrity(format!("{}: cannot read the lot file: {e}", f.path)))?;
                if bytes.len() as u64 != f.bytes || md5_hex(&bytes) != f.md5 {
                    return Err(integrity(format!(
                        "{}: differs from the frozen lot",
                        f.path
                    )));
                }
                Some(bytes)
            };
            files.push(OverlayFile {
                path: f.path.clone(),
                bytes,
                new: f.state == FileState::New,
            });
        }
        Ok(Overlay { files })
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// What a mirror is prepared from.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub home: &'a Path,
    pub project_id: &'a str,
    pub project_root: &'a Path,
    pub source: &'a Source,
    pub source_top: &'a Path,
    /// The project root below the git top level.
    pub prefix: &'a Path,
    pub base: &'a str,
    pub overlay: &'a Overlay,
    pub config: &'a Config,
    /// Environment of the project's commands, without TEMP redirection.
    pub env: &'a EnvPolicy,
    pub provider: Option<&'a ScratchProvider>,
    /// Disposable folder of the run; the mirror uses its `tmp`, `logs` and `discard`.
    pub work: &'a Path,
    pub files: &'a RunFiles,
    pub cancel: &'a Cancel,
}

/// A mirror at base plus lot, installed and attested.
pub struct Mirror<'a> {
    request: Request<'a>,
    top: PathBuf,
    stamp: String,
    reused: bool,
    install: Duration,
    clean: Duration,
    attest: Duration,
    /// Git dir parts and `reuse_dirs`, unchanged for as long as the mirror lives.
    kept: Manifest,
    /// Tracked files at base plus lot.
    tracked: Manifest,
    moved: u64,
    verified: bool,
}

/// What `prepare` found besides the mirror itself.
#[derive(Debug, Default)]
pub struct Report {
    pub toolchain: Vec<ToolchainCheck>,
    pub warnings: Vec<String>,
    /// Logs of failed installs, copied under `runs/`.
    pub logs: Vec<String>,
}

/// Why the recorded mirror cannot serve this run.
enum Built {
    Ready,
    Stale(String),
}

/// Reuses the project's mirror when it is clean, unchanged and installed from the same
/// inputs; otherwise hands it to the provider and builds a new one.
pub fn prepare<'a>(request: Request<'a>, report: &mut Report) -> Result<Mirror<'a>, Failure> {
    check_folder(request.home)?;
    real_folder(request.work).map_err(refused)?;
    for name in RUN_FOLDERS {
        let path = request.work.join(name);
        fs::create_dir_all(&path).map_err(|e| environment(&path, e))?;
    }
    run_folders(request.work).map_err(refused)?;
    let checked = Instant::now();
    let mut candidate = reusable(&request, report)?;
    let mut attest = checked.elapsed();
    loop {
        let (top, known) = match candidate.take() {
            Some((top, record, kept)) => (top, Some((record, kept))),
            None => {
                attest = Duration::ZERO;
                let top = temp::create_persistent(
                    request.provider,
                    &state::work_root(request.home),
                    PROVIDER_TIMEOUT,
                    Some(request.source_top),
                    request.cancel,
                )?;
                mirror_folders(&top).map_err(refused)?;
                (top, None)
            }
        };
        let mut mirror = Mirror {
            request,
            top,
            verified: false,
            stamp: String::new(),
            reused: known.is_some(),
            install: Duration::ZERO,
            clean: Duration::ZERO,
            attest,
            kept: Manifest::new(),
            tracked: Manifest::new(),
            moved: 0,
        };
        if let Some((record, kept)) = known {
            mirror.stamp = record.stamp;
            mirror.kept = kept;
        }
        mirror.mark(Status::Dirty)?;
        match mirror.build(report)? {
            Built::Ready => return Ok(mirror),
            Built::Stale(why) => {
                report.warnings.push(format!("mirror not reused: {why}"));
                discard(&request, &mirror.top, report);
                report.toolchain.clear();
            }
        }
    }
}

/// Folders of a run the mirror writes into; `nohooks` stays empty and stands for git's hooks.
const RUN_FOLDERS: [&str; 4] = ["tmp", "logs", "discard", NO_HOOKS];
const NO_HOOKS: &str = "nohooks";

/// What is written through a link lands elsewhere.
fn real_folder(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !temp::is_link(&meta) => Ok(()),
        _ => Err(format!("{}: not a folder, or a link", path.display())),
    }
}

fn run_folders(work: &Path) -> Result<(), String> {
    real_folder(work)?;
    for name in RUN_FOLDERS {
        real_folder(&work.join(name))?;
    }
    let hooks = work.join(NO_HOOKS);
    match fs::read_dir(&hooks).map(|mut entries| entries.next().is_none()) {
        Ok(true) => Ok(()),
        _ => Err(format!("{}: not empty", hooks.display())),
    }
}

/// The mirror folder and its clone, which a new mirror does not have yet.
fn mirror_folders(top: &Path) -> Result<(), String> {
    real_folder(top)?;
    let repo = top.join("repo");
    match fs::symlink_metadata(&repo) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => real_folder(&repo),
    }
}

fn refused(why: String) -> Failure {
    Failure::new(ExitCode::Environment, why)
}

/// The recorded mirror with its attested manifest, checked before any command runs in it.
fn reusable(
    request: &Request,
    report: &mut Report,
) -> Result<Option<(PathBuf, Record, Manifest)>, Failure> {
    let Some(record) = record(request.home, request.project_id) else {
        return Ok(None);
    };
    let top = PathBuf::from(&record.path);
    if fs::symlink_metadata(&top).is_err() {
        return Ok(None);
    }
    mirror_folders(&top).map_err(refused)?;
    if state::inside_source(&top, request.source_top) {
        report.warnings.push(format!(
            "mirror {} is inside the source: left alone",
            top.display()
        ));
        return Ok(None);
    }
    let why = match attested(request, &top, &record) {
        Ok(kept) => return Ok(Some((top, record, kept))),
        Err(why) => why,
    };
    report.warnings.push(format!("mirror not reused: {why}"));
    // A removal that stops halfway must not leave a mirror a later battery would reuse.
    let dirty = Record {
        status: Status::Dirty,
        ..record
    };
    let path = record_path(request.home, request.project_id);
    contract::write_json_atomic(&path, &dirty).map_err(|e| environment(&path, e))?;
    discard(request, &top, report);
    Ok(None)
}

fn attested(request: &Request, top: &Path, record: &Record) -> Result<Manifest, String> {
    if record.schema != SCHEMA || record.status != Status::Clean {
        return Err("its last run did not end clean".to_string());
    }
    let repo = top.join("repo");
    for path in [repo.clone(), repo.join(".git")] {
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && !temp::is_link(&m)) {
            return Err(format!("{} is not a folder", path.display()));
        }
    }
    if let Some(file) = links::common_dir_file(&repo.join(".git")) {
        return Err(format!(
            "{} sends git to another repository",
            file.display()
        ));
    }
    let stored: Manifest = fs::read(manifest_path(request.home, request.project_id))
        .map_err(|e| format!("manifest: {e}"))
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("manifest: {e}")))?;
    match attest::difference(&stored, &kept_manifest(request, &repo)?) {
        None => Ok(stored),
        Some(change) => Err(change),
    }
}

fn kept_manifest(request: &Request, repo: &Path) -> Result<Manifest, String> {
    let mut manifest = Manifest::new();
    attest::add(&mut manifest, repo, GIT_PARTS, Links::InsideRoot)?;
    let reuse = reuse_dirs(request);
    attest::add(
        &mut manifest,
        repo,
        reuse.iter().map(String::as_str),
        Links::InsideRoot,
    )?;
    Ok(manifest)
}

/// `reuse_dirs` relative to the clone, `/`-separated.
fn reuse_dirs(request: &Request) -> Vec<String> {
    request
        .config
        .mirror
        .iter()
        .flat_map(|m| &m.reuse_dirs)
        .map(|dir| slashed(&request.prefix.join(dir)))
        .collect()
}

fn discard(request: &Request, top: &Path, report: &mut Report) {
    let cleanup = temp::remove(request.provider, top, PROVIDER_TIMEOUT, request.cancel);
    if cleanup.status != CleanupStatus::Removed {
        report.warnings.push(format!(
            "previous mirror left at {}: {}",
            top.display(),
            cleanup
                .operator_command
                .or(cleanup.reason)
                .unwrap_or_default()
        ));
    }
}

fn environment(path: &Path, e: io::Error) -> Failure {
    Failure::new(ExitCode::Environment, format!("{}: {e}", path.display()))
}

fn attest_fail(what: impl std::fmt::Display) -> Failure {
    Failure::new(ExitCode::Integrity, format!("ATTEST-FAIL: {what}"))
}

impl Mirror<'_> {
    pub fn top(&self) -> &Path {
        &self.top
    }

    pub fn repo(&self) -> PathBuf {
        self.top.join("repo")
    }

    /// The project root in the mirror.
    pub fn project(&self) -> PathBuf {
        self.repo().join(self.request.prefix)
    }

    pub fn stamp(&self) -> &str {
        &self.stamp
    }

    pub fn reused(&self) -> bool {
        self.reused
    }

    pub fn install_time(&self) -> Duration {
        self.install
    }

    /// Time spent putting the tracked files back and moving leftovers aside.
    pub fn clean_time(&self) -> Duration {
        self.clean
    }

    /// Time spent reading content manifests.
    pub fn attest_time(&self) -> Duration {
        self.attest
    }

    /// Puts base plus lot back after a command ran, and proves it: the git dir parts and the
    /// reused folders are compared before any git command and again after the last one, since
    /// a command named in the git config can still run then; tracked files with them.
    pub fn restore(&mut self) -> Result<(), Failure> {
        run_folders(self.request.work)
            .and_then(|()| mirror_folders(&self.top))
            .map_err(attest_fail)?;
        self.unchanged_kept()?;
        let started = Instant::now();
        self.checkout()?;
        self.purge()?;
        self.clean += started.elapsed();
        let started = Instant::now();
        let tracked = self.tracked_manifest()?;
        self.attest += started.elapsed();
        self.unchanged_kept()?;
        match attest::difference(&self.tracked, &tracked) {
            None => Ok(()),
            Some(change) => Err(attest_fail(change)),
        }
    }

    fn unchanged_kept(&mut self) -> Result<(), Failure> {
        let started = Instant::now();
        let kept = kept_manifest(&self.request, &self.repo()).map_err(attest_fail)?;
        self.attest += started.elapsed();
        match attest::difference(&self.kept, &kept) {
            None => Ok(()),
            Some(change) => Err(attest_fail(change)),
        }
    }

    /// Whether the record says the mirror ended attested, whatever the run's verdict.
    pub fn is_verified(&self) -> bool {
        self.verified
    }

    pub fn mark(&mut self, status: Status) -> Result<(), Failure> {
        let path = record_path(self.request.home, self.request.project_id);
        let record = Record {
            schema: SCHEMA.to_string(),
            path: self.top.to_string_lossy().into_owned(),
            status,
            stamp: self.stamp.clone(),
            project: Some(self.request.project_root.to_string_lossy().into_owned()),
        };
        fs::create_dir_all(dir(self.request.home))
            .and_then(|()| contract::write_json_atomic(&path, &record))
            .map_err(|e| environment(&path, e))?;
        self.verified = status == Status::Clean;
        Ok(())
    }

    fn build(&mut self, report: &mut Report) -> Result<Built, Failure> {
        self.probe_volume()?;
        if self.reused {
            self.fetch()?;
        } else {
            self.clone()?;
        }
        self.checkout()?;
        clone::check_toolchain(
            &self.request.config.toolchain,
            &self.project(),
            &self.command_env(),
            self.request.cancel,
            &mut report.toolchain,
        )?;
        let stamp = self.compute_stamp(&report.toolchain)?;
        if self.reused {
            if stamp != self.stamp {
                return Ok(Built::Stale("its install inputs changed".to_string()));
            }
            self.purge()?;
        } else {
            self.stamp = stamp;
            let started = Instant::now();
            self.install(report)?;
            self.install = started.elapsed();
            // An install may rewrite tracked files and drop its own leftovers.
            self.checkout()?;
            self.purge()?;
            let started = Instant::now();
            self.kept = kept_manifest(&self.request, &self.repo()).map_err(attest_fail)?;
            self.attest += started.elapsed();
            let path = manifest_path(self.request.home, self.request.project_id);
            contract::write_json_atomic(&path, &self.kept).map_err(|e| environment(&path, e))?;
        }
        let started = Instant::now();
        self.tracked = self.tracked_manifest()?;
        self.attest += started.elapsed();
        Ok(Built::Ready)
    }

    /// Leftovers are moved by rename, which cannot cross volumes: checked before any run.
    fn probe_volume(&self) -> Result<(), Failure> {
        let here = self.request.work.join("discard").join(".volume-probe");
        let there = self.top.join(".volume-probe");
        fs::write(&here, b"")
            .and_then(|()| fs::rename(&here, &there))
            .and_then(|()| fs::rename(&there, &here))
            .map_err(|e| {
                Failure::new(
                    ExitCode::Environment,
                    format!(
                        "cannot move files between the mirror {} and the run folder {}, \
                         which must share a volume: {e}",
                        self.top.display(),
                        self.request.work.display()
                    ),
                )
            })
    }

    /// Every git command of the mirror runs with its hooks and fsmonitor command off.
    fn git(&self, args: &[OsString]) -> Result<Vec<u8>, Failure> {
        let mut hooks = OsString::from("core.hooksPath=");
        hooks.push(self.request.work.join(NO_HOOKS));
        let mut argv: Vec<OsString> = vec![
            "-c".into(),
            hooks,
            "-c".into(),
            "core.fsmonitor=false".into(),
        ];
        argv.extend_from_slice(args);
        clone::git(
            &self.top,
            &self.request.work.join("tmp"),
            &argv,
            LISTING_LIMIT,
            self.request.cancel,
        )
    }

    /// Names the git dir and the work tree, which the clone's config could point elsewhere.
    fn in_repo(&self) -> Vec<OsString> {
        let repo = self.repo();
        let pinned = |flag: &str, path: &Path| {
            let mut argument = OsString::from(flag);
            argument.push(path);
            argument
        };
        vec![
            "-C".into(),
            repo.clone().into_os_string(),
            pinned("--git-dir=", &repo.join(".git")),
            pinned("--work-tree=", &repo),
        ]
    }

    fn git_in_repo(&self, args: &[&str]) -> Result<Vec<u8>, Failure> {
        let mut argv = self.in_repo();
        argv.extend(args.iter().map(OsString::from));
        self.git(&argv)
    }

    fn clone(&self) -> Result<(), Failure> {
        self.git(&[
            "clone".into(),
            "-q".into(),
            "--no-checkout".into(),
            "--".into(),
            self.request.source.root().as_os_str().to_os_string(),
            self.repo().into_os_string(),
        ])?;
        self.git_in_repo(&["remote", "remove", "origin"])?;
        self.git_in_repo(&["reflog", "expire", "--expire=now", "--all"])?;
        Ok(())
    }

    /// Brings the base commit into a reused mirror, which has no remote.
    fn fetch(&self) -> Result<(), Failure> {
        let commit = format!("{}^{{commit}}", self.request.base);
        match self.git_in_repo(&["cat-file", "-e", &commit]) {
            Ok(_) => return Ok(()),
            Err(f) if f.code == ExitCode::Interrupted => return Err(f),
            Err(_) => {}
        }
        let mut argv = self.in_repo();
        // Auto maintenance would rewrite files of the git dir that are attested.
        for arg in ["-c", "gc.auto=0", "-c", "maintenance.auto=false"] {
            argv.push(arg.into());
        }
        for arg in ["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--"] {
            argv.push(arg.into());
        }
        argv.push(self.request.source.root().as_os_str().to_os_string());
        argv.push(self.request.base.into());
        self.git(&argv).map(|_| ())
    }

    /// Refuses a git dir or a tracked folder that would carry the writes of a checkout elsewhere:
    /// project code, an install step or a test, may have run in the mirror.
    fn unlinked(&self) -> Result<(), Failure> {
        let repo = self.repo();
        let git_dir = repo.join(".git");
        real_folder(&git_dir).map_err(attest_fail)?;
        if let Some(file) = links::common_dir_file(&git_dir) {
            return Err(attest_fail(format!(
                "{} sends git to another repository",
                file.display()
            )));
        }
        let inside = links::link_inside(&git_dir, &git_dir.join("objects")).map_err(attest_fail)?;
        if let Some(link) = inside {
            return Err(attest_fail(format!(
                "{} is a link in the git dir",
                link.display()
            )));
        }
        let mut paths = String::new();
        for listing in [
            &["ls-files", "-z"][..],
            &["ls-tree", "-r", "-z", "--name-only", self.request.base][..],
        ] {
            paths.push_str(&String::from_utf8_lossy(&self.git_in_repo(listing)?));
        }
        match links::linked_folder(&repo, paths.split_terminator('\0')) {
            None => Ok(()),
            Some(link) => Err(attest_fail(format!(
                "{} is a link over a tracked folder",
                link.display()
            ))),
        }
    }

    /// Base plus lot: a forced checkout, then the frozen lot files.
    fn checkout(&self) -> Result<(), Failure> {
        self.unlinked()?;
        self.git_in_repo(&["checkout", "-q", "-f", "--detach", self.request.base])?;
        let project = self.project();
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        for f in &self.request.overlay.files {
            let target = lot::confined_path(&project, &f.path)?
                .ok_or_else(|| attest_fail(format!("{}: resolves outside the mirror", f.path)))?;
            let in_repo = clone::git_path(self.request.prefix, &f.path);
            let Some(bytes) = &f.bytes else {
                if !target.exists() {
                    return Err(Failure::new(
                        ExitCode::Integrity,
                        format!("{}: deleted by the lot but absent at the base", f.path),
                    ));
                }
                removed.push(in_repo);
                continue;
            };
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| environment(parent, e))?;
            }
            fs::write(&target, bytes).map_err(|e| environment(&target, e))?;
            if f.new {
                added.push(in_repo);
            }
        }
        for (command, paths) in [(&["rm", "-q"][..], removed), (&["add"][..], added)] {
            if paths.is_empty() {
                continue;
            }
            let mut args = command.to_vec();
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
            self.git_in_repo(&args)?;
        }
        Ok(())
    }

    fn tracked_files(&self) -> Result<Vec<String>, Failure> {
        let listing = self.git_in_repo(&["ls-files", "-z"])?;
        Ok(listing
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    fn tracked_manifest(&self) -> Result<Manifest, Failure> {
        let files = self.tracked_files()?;
        let mut manifest = Manifest::new();
        attest::add(
            &mut manifest,
            &self.repo(),
            files.iter().map(String::as_str),
            Links::Anywhere,
        )
        .map_err(attest_fail)?;
        Ok(manifest)
    }

    /// Moves aside everything that is neither tracked, nor reused, nor the git dir. Walks the
    /// disk, since git lists no empty folder.
    fn purge(&mut self) -> Result<(), Failure> {
        let tracked: HashSet<String> = self.tracked_files()?.into_iter().collect();
        let mut reused: HashSet<String> = reuse_dirs(&self.request).into_iter().collect();
        let mut parents = HashSet::new();
        for path in tracked.iter().chain(&reused) {
            let mut rest = path.as_str();
            while let Some((parent, _)) = rest.rsplit_once('/') {
                parents.insert(parent.to_string());
                rest = parent;
            }
        }
        reused.insert(".git".to_string());
        let repo = self.repo();
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let path = repo.join(&folder);
            let entries: Vec<_> = fs::read_dir(&path)
                .and_then(Iterator::collect)
                .map_err(|e| attest_fail(format!("{}: {e}", path.display())))?;
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = if folder.is_empty() {
                    name
                } else {
                    format!("{folder}/{name}")
                };
                if reused.contains(&rel) {
                    continue;
                }
                let meta = fs::symlink_metadata(entry.path())
                    .map_err(|e| attest_fail(format!("{rel}: {e}")))?;
                if meta.is_dir() && !temp::is_link(&meta) {
                    if parents.contains(&rel) || tracked.contains(&rel) {
                        folders.push(rel);
                        continue;
                    }
                } else if tracked.contains(&rel) {
                    continue;
                }
                self.move_aside(&entry.path())?;
            }
        }
        Ok(())
    }

    /// Renames `path` into the run's `discard`; a link moves as a link.
    fn move_aside(&mut self, path: &Path) -> Result<(), Failure> {
        self.moved += 1;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let target = self
            .request
            .work
            .join("discard")
            .join(format!("{}-{name}", self.moved));
        let mut attempts = MOVE_ATTEMPTS;
        loop {
            match fs::rename(path, &target) {
                Ok(()) => return Ok(()),
                Err(_) if attempts > 1 => {
                    attempts -= 1;
                    thread::sleep(MOVE_PAUSE);
                }
                Err(e) => {
                    return Err(attest_fail(format!(
                        "cannot move {} out of the mirror: {e}",
                        path.display()
                    )));
                }
            }
        }
    }

    /// The project environment with TEMP in the run folder.
    fn command_env(&self) -> EnvPolicy {
        let mut env = self.request.env.clone();
        env.set
            .extend(clone::tmp_vars(&self.request.work.join("tmp")));
        env
    }

    /// Everything an install reads or runs under; a change means installing again.
    fn compute_stamp(&self, toolchain: &[ToolchainCheck]) -> Result<String, Failure> {
        let config = self.request.config;
        let section = config.mirror.as_ref();
        let project = self.project();
        let mut inputs = Vec::new();
        for file in section.iter().flat_map(|m| &m.stamp_files) {
            let path = lot::confined_path(&project, file)?.ok_or_else(|| {
                Failure::new(
                    ExitCode::Usage,
                    format!("mirror.stamp_files {file:?}: resolves outside the project"),
                )
            })?;
            let digest = match fs::read(&path) {
                Ok(bytes) => Some(attest::sha256_hex(&bytes)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(environment(&path, e)),
            };
            inputs.push((file, digest));
        }
        let versions: Vec<(&str, &str)> = toolchain
            .iter()
            .map(|t| (t.name.as_str(), t.actual.as_str()))
            .collect();
        let stamped = serde_json::json!({
            "schema": SCHEMA,
            "platform": [std::env::consts::OS, std::env::consts::ARCH],
            "toolchain": versions,
            "env": config.env,
            "install": section.map(|m| &m.install),
            "reuse_dirs": section.map(|m| &m.reuse_dirs),
            "files": inputs,
        });
        Ok(attest::sha256_hex(stamped.to_string().as_bytes()))
    }

    fn install(&self, report: &mut Report) -> Result<(), Failure> {
        let project = self.project();
        let installs = self.request.config.mirror.iter().flat_map(|m| &m.install);
        for install in installs {
            let cwd = project.join(&install.cwd);
            clone::confine(&project, &cwd).map_err(attest_fail)?;
            let log = self.request.work.join("logs").join(format!(
                "{}.log",
                state::file_id(LogKind::Install, &install.name)
            ));
            let spec = Spec {
                argv: install.argv.iter().map(OsString::from).collect(),
                cwd,
                env: self.command_env(),
                timeout: None,
                output: Output::Log(log.clone()),
            };
            let run = runner::run(&spec, self.request.cancel);
            let left = run
                .cleanup_error
                .map_or_else(String::new, |left| format!("; {left}"));
            let why = match run.outcome {
                Outcome::Exited { code: 0 } => continue,
                Outcome::Interrupted => {
                    return Err(Failure::new(
                        ExitCode::Interrupted,
                        format!("interrupted{left}"),
                    ));
                }
                Outcome::Exited { code } => format!("exit {code}"),
                Outcome::TimedOut => "timed out".to_string(),
                Outcome::SpawnFailed { reason } => reason,
            };
            // A command that never started wrote no log: a file the system kept is not one.
            let kept = self.request.files.log(LogKind::Install, &install.name);
            if run.pid.is_some() && fs::copy(&log, &kept).is_ok() {
                report.logs.push(kept.to_string_lossy().into_owned());
            }
            return Err(Failure::new(
                ExitCode::Environment,
                format!("mirror install {:?}: {why}{left}", install.name),
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::runner::tests::{Undeletable, while_suspended};

    /// Cancels while the first child born after `log` exists is suspended: a log is created
    /// before its command is spawned.
    fn cancel_at(log: PathBuf, cancel: Cancel) {
        while_suspended(move || {
            if log.exists() {
                cancel.cancel();
            } else {
                cancel_at(log, cancel);
            }
        });
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let done = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=probe",
                "-c",
                "user.email=probe@example.com",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8_lossy(&done.stdout).trim().to_string()
    }

    #[test]
    fn an_install_interrupted_before_it_could_run_names_the_log_the_system_keeps() {
        let top = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-install-interrupted",
            std::process::id()
        ));
        let [repo, home, work] = ["source", "home", "work"].map(|name| top.join(name));
        for dir in [&repo, &home.join("runs"), &work.join("logs")] {
            fs::create_dir_all(dir).unwrap();
        }
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "alpha\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        let config = config::parse(
            b"schema = 1\n[mirror]\ninstall = [{ name = \"deps\", argv = ['cmd', '/c', 'exit 0'] }]\n",
        )
        .unwrap();
        let source = Source::open(&repo).unwrap();
        let source_top = source.root().canonicalize().unwrap();
        let env = EnvPolicy {
            inherit: true,
            ..EnvPolicy::default()
        };
        let files = RunFiles::new(&home.join("runs"), "run-0");
        let cancel = Cancel::new();
        let request = Request {
            home: &home,
            project_id: "interrupted",
            project_root: &repo,
            source: &source,
            source_top: &source_top,
            prefix: Path::new(""),
            base: &base,
            overlay: &Overlay::default(),
            config: &config,
            env: &env,
            provider: None,
            work: &work,
            files: &files,
            cancel: &cancel,
        };
        let log = work
            .join("logs")
            .join(format!("{}.log", state::file_id(LogKind::Install, "deps")));
        let _refused = Undeletable::new(&work.join("logs"));
        cancel_at(log.clone(), cancel.clone());
        let mut report = Report::default();

        let failure = prepare(request, &mut report).err().expect("interrupted");

        assert_eq!(failure.code, ExitCode::Interrupted, "{}", failure.reason);
        let left = format!("{} is left behind: ", log.display());
        assert!(failure.reason.contains(&left), "{}", failure.reason);
        assert!(report.logs.is_empty(), "{:?}", report.logs);
    }
}
