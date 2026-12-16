use std::collections::hash_map::RandomState;
use std::env;
use std::fs;
use std::hash::BuildHasher;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

use crate::contract::{
    Cleanup, CleanupStatus, Envelope, ExitCode, Failure, Project, TOOL_VERSION, Verdict, schema_id,
    write_atomic, write_json_atomic,
};
use crate::gate::Progress;
use crate::temp;

pub const HOME_ENV: &str = "DOKIMASIA_HOME";

pub const PROCESS_DISAPPEARED: &str = "process-disappeared";

/// `DOKIMASIA_HOME`, else the platform local data directory joined with `dokimasia`. A
/// relative `DOKIMASIA_HOME` is a usage error: it would resolve against the cwd, the source.
pub fn home() -> Result<PathBuf, Failure> {
    if let Some(home) = env::var_os(HOME_ENV).filter(|value| !value.is_empty()) {
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            return Err(Failure::new(
                ExitCode::Usage,
                format!("{HOME_ENV}={}: must be an absolute path", home.display()),
            ));
        }
        return Ok(home);
    }
    #[cfg(windows)]
    let base = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        });
    base.map(|base| base.join("dokimasia")).ok_or_else(|| {
        Failure::new(
            ExitCode::Environment,
            format!("cannot locate the state directory: set {HOME_ENV}"),
        )
    })
}

/// What dokimasia never writes into for the repository holding `dir`: its working tree, its
/// git dir and, from a linked worktree, the git dir it shares. Links are followed. The
/// repository is found by its `.git` marker: the answer does not depend on git being able to
/// run.
pub(crate) fn protected_dirs(dir: &Path) -> Vec<PathBuf> {
    let start = temp::resolved(dir);
    let Some(root) = start.ancestors().find(|above| above.join(".git").exists()) else {
        return Vec::new();
    };
    let marker = root.join(".git");
    let named = fs::read_to_string(&marker)
        .ok()
        .and_then(|text| Some(root.join(text.strip_prefix("gitdir:")?.trim())));
    let git_dir = temp::resolved(&named.unwrap_or(marker));
    let common = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|text| temp::resolved(&git_dir.join(text.trim())));
    [Some(root.to_path_buf()), Some(git_dir), common]
        .into_iter()
        .flatten()
        .collect()
}

/// Whether `path` lies in the repository holding one of `dirs`, links followed.
pub(crate) fn inside_repository_of(path: &Path, dirs: &[&Path]) -> bool {
    let target = temp::resolved(path);
    dirs.iter()
        .flat_map(|dir| protected_dirs(dir))
        .any(|protected| target.starts_with(protected))
}

/// Whether `path` lies under the `source` tree, or in a protected directory of its
/// repository.
pub(crate) fn inside_source(path: &Path, source: &Path) -> bool {
    temp::resolved(path).starts_with(temp::resolved(source))
        || inside_repository_of(path, &[source])
}

/// Refuses a state home that would write into the repository holding one of `clients`, by
/// itself or through one of its folders. `hooks` is not listed: where it lands in a checkout
/// the hook state is skipped and the command still answers.
pub(crate) fn refuse_home_in_source(home: &Path, clients: &[&Path]) -> Result<(), Failure> {
    for folder in [
        "",
        "runs",
        "lots",
        "work",
        "mirrors",
        "graph",
        "admission",
        "admission/gates",
        "admission/resources",
        "resources",
        "resources/gate",
    ] {
        let path = home.join(folder);
        if inside_repository_of(&path, clients) {
            let what = match folder {
                "" => format!("{HOME_ENV} {}", home.display()),
                _ => path.display().to_string(),
            };
            return Err(Failure::new(
                ExitCode::Usage,
                format!("{what} is inside the source checkout"),
            ));
        }
    }
    Ok(())
}

pub fn runs_dir(home: &Path) -> PathBuf {
    home.join("runs")
}

/// Parent of the work directories created when no scratch provider is configured.
pub fn work_root(home: &Path) -> PathBuf {
    home.join("work")
}

/// Civil UTC date and time from a Unix timestamp (days-from-civil inverse, proleptic Gregorian).
fn civil(time: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
    )
}

/// `yyyymmddThhmmss` in UTC.
pub fn compact_utc(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}")
}

/// `yyyy-mm-ddThh:mm:ssZ`.
pub fn rfc3339_utc(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Milliseconds since the Unix epoch.
pub fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// `<UTC yyyymmddThhmmss>-<kind>-<4 hex>`.
pub fn new_run_id(kind: &str, now: SystemTime) -> String {
    let nanos = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let salt = RandomState::new().hash_one((std::process::id(), nanos)) as u16;
    format!("{}-{kind}-{salt:04x}", compact_utc(now))
}

/// Flat files of one run under `runs/`; no per-run directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFiles {
    dir: PathBuf,
    run_id: String,
}

impl RunFiles {
    pub fn new(runs_dir: &Path, run_id: &str) -> Self {
        RunFiles {
            dir: runs_dir.to_path_buf(),
            run_id: run_id.to_string(),
        }
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}.{suffix}", self.run_id))
    }

    pub fn state(&self) -> PathBuf {
        self.file("state.json")
    }

    pub fn verdict(&self) -> PathBuf {
        self.file("verdict.json")
    }

    pub fn summary(&self) -> PathBuf {
        self.file("summary.txt")
    }

    pub fn done(&self) -> PathBuf {
        self.file("done")
    }

    /// `name` is a free display name; the file uses its `file_id`.
    pub fn log(&self, kind: LogKind, name: &str) -> PathBuf {
        self.file(&format!("{}.log", file_id(kind, name)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Toolchain,
    Install,
    Step,
}

impl LogKind {
    fn prefix(self) -> &'static str {
        match self {
            LogKind::Toolchain => "toolchain",
            LogKind::Install => "install",
            LogKind::Step => "step",
        }
    }
}

/// File-name-safe id of a display name: the kind, a `[a-z0-9-]` slug, then 6 hex of the md5
/// of the whole name, so names that share a slug still get distinct files. Distinct names of
/// one kind can still share an id; `config` refuses that within a run.
pub fn file_id(kind: LogKind, name: &str) -> String {
    let mut slug = format!("{}-", kind.prefix());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let digest = Md5::digest(name.as_bytes());
    let hex: String = digest[..3].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{hex}", slug.trim_end_matches('-'))
}

/// Durable record of a running instance; `process_created` pins the PID against reuse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunState {
    pub run_id: String,
    pub kind: String,
    pub pid: u32,
    /// `None` when the creation time could not be read: liveness then rests on the PID alone.
    pub process_created: Option<u64>,
    pub started_at: String,
    pub started_unix_s: u64,
    pub project: Project,
    pub work_dir: Option<String>,
    /// How the work directory was finalized, recorded even when the run ends without a verdict.
    #[serde(default)]
    pub cleanup: Option<Cleanup>,
    /// Kept by a gate only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
}

impl RunState {
    pub fn for_current_process(
        run_id: &str,
        kind: &str,
        project: Project,
        started: SystemTime,
    ) -> RunState {
        let pid = std::process::id();
        RunState {
            run_id: run_id.to_string(),
            kind: kind.to_string(),
            pid,
            process_created: process_created(pid),
            started_at: rfc3339_utc(started),
            started_unix_s: started
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            project,
            work_dir: None,
            cleanup: None,
            progress: None,
        }
    }
}

/// A recorded cleanup is never erased: writing a state without one keeps the one on disk.
pub fn write_state(files: &RunFiles, state: &RunState) -> io::Result<()> {
    fs::create_dir_all(&files.dir)?;
    if state.cleanup.is_none()
        && let Ok(RunState {
            cleanup: Some(recorded),
            ..
        }) = read_state(files)
    {
        let merged = RunState {
            cleanup: Some(recorded),
            ..state.clone()
        };
        return write_json_atomic(&files.state(), &merged);
    }
    write_json_atomic(&files.state(), state)
}

pub fn read_state(files: &RunFiles) -> io::Result<RunState> {
    let bytes = fs::read(files.state())?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

pub fn write_verdict<E: Serialize>(files: &RunFiles, envelope: &E) -> io::Result<()> {
    fs::create_dir_all(&files.dir)?;
    write_json_atomic(&files.verdict(), envelope)
}

/// Written last, and only by a controlled end of the run.
pub fn mark_done(files: &RunFiles) -> io::Result<()> {
    write_atomic(&files.done(), b"")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reconciled {
    Finished,
    Running,
    /// The instance is gone without `.done`. If it wrote no verdict, an `error` verdict was
    /// written in its place; a verdict it did write is kept as is.
    Disappeared,
}

/// Never waits for a `.done` that a dead process cannot write, never invents a green, and
/// never rewrites a verdict: a crash between the verdict and `.done` keeps the real result.
pub fn reconcile(files: &RunFiles) -> Result<Reconciled, Failure> {
    if files.done().exists() {
        return Ok(Reconciled::Finished);
    }
    let state = read_state(files).map_err(|e| {
        Failure::new(
            ExitCode::Usage,
            format!("unknown run {}: {e}", files.run_id()),
        )
    })?;
    if process_alive(state.pid, state.process_created) {
        return Ok(Reconciled::Running);
    }
    if files.verdict().exists() {
        return Ok(Reconciled::Disappeared);
    }
    let now = SystemTime::now();
    let now_s = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let envelope = Envelope {
        schema: schema_id(&state.kind),
        tool_version: TOOL_VERSION.to_string(),
        run_id: state.run_id.clone(),
        project: state.project.clone(),
        started_at: state.started_at.clone(),
        ended_at: rfc3339_utc(now),
        duration_s: now_s.saturating_sub(state.started_unix_s) as f64,
        exit_code: ExitCode::Interrupted,
        verdict: Verdict::Error,
        reason: Some(PROCESS_DISAPPEARED.to_string()),
        result: serde_json::Value::Null,
        cleanup: state.cleanup.unwrap_or_else(|| Cleanup {
            status: if state.work_dir.is_some() {
                CleanupStatus::Left
            } else {
                CleanupStatus::None
            },
            reason: state
                .work_dir
                .as_ref()
                .map(|_| "cleanup not attested: the process disappeared".to_string()),
            work_dir: state.work_dir,
            operator_command: None,
        }),
        warnings: vec![],
    };
    write_verdict(files, &envelope)
        .map_err(|e| Failure::new(ExitCode::Environment, format!("cannot write verdict: {e}")))?;
    Ok(Reconciled::Disappeared)
}

#[cfg(windows)]
mod process {
    use super::Probed;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HANDLE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    fn created(handle: HANDLE) -> Option<u64> {
        let mut times = [FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        }; 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: valid handle and four FILETIME out-pointers.
        if unsafe { GetProcessTimes(handle, created, exited, kernel, user) } == 0 {
            return None;
        }
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    /// No process of that PID is told apart from a process that cannot be opened, which
    /// stands for the access being denied.
    pub fn probe(pid: u32) -> Probed {
        // SAFETY: a failed OpenProcess returns null and is checked; the handle is closed once.
        unsafe {
            let handle = OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if handle.is_null() {
                return if GetLastError() == ERROR_INVALID_PARAMETER {
                    Probed::Gone
                } else {
                    Probed::Unreadable
                };
            }
            let created = created(handle);
            let waited = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            after_wait(waited, created)
        }
    }

    /// Only a signalled handle says the process ended: a failed wait says nothing.
    pub fn after_wait(waited: u32, created: Option<u64>) -> Probed {
        match waited {
            WAIT_TIMEOUT => Probed::Found {
                created,
                running: true,
            },
            WAIT_OBJECT_0 => Probed::Found {
                created,
                running: false,
            },
            _ => Probed::Unreadable,
        }
    }
}

#[cfg(not(windows))]
mod process {
    use super::Probed;

    /// No creation time without platform calls: identity falls back to the PID alone.
    pub fn probe(pid: u32) -> Probed {
        if std::path::Path::new("/proc").join(pid.to_string()).exists() {
            Probed::Found {
                created: None,
                running: true,
            }
        } else {
            Probed::Gone
        }
    }
}

/// What looking up a PID found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probed {
    /// No such process.
    Gone,
    /// A process that could not be opened, so nothing is known of it.
    #[cfg_attr(not(windows), allow(dead_code))]
    Unreadable,
    /// `created` is `None` where it could not be read.
    Found { created: Option<u64>, running: bool },
}

/// Whether the process an entry recorded still runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Alive,
    Dead,
    /// Nothing can be told, e.g. the process cannot be opened. Whatever the process holds
    /// stays held.
    Unknown,
}

/// Opaque creation-time stamp of a live process; compares only with values from this function.
pub fn process_created(pid: u32) -> Option<u64> {
    match process::probe(pid) {
        Probed::Found { created, .. } => created,
        Probed::Gone | Probed::Unreadable => None,
    }
}

/// Whether `pid` is the process that recorded `created`. Where both creation times are
/// known they must match, so a reused PID is not mistaken for it.
pub fn liveness(pid: u32, created: Option<u64>) -> Liveness {
    classify(process::probe(pid), created)
}

fn classify(probed: Probed, recorded: Option<u64>) -> Liveness {
    match probed {
        Probed::Gone => Liveness::Dead,
        Probed::Unreadable => Liveness::Unknown,
        Probed::Found { running: false, .. } => Liveness::Dead,
        Probed::Found {
            created: actual,
            running: true,
        } => match (recorded, actual) {
            (Some(expected), Some(actual)) if expected == actual => Liveness::Alive,
            (Some(_), Some(_)) => Liveness::Dead,
            // Without a recorded creation time a reused PID cannot be told from the process.
            (Some(_), None) | (None, _) => Liveness::Unknown,
        },
    }
}

/// False only for a process known to be gone: an unknown one still counts.
pub fn process_alive(pid: u32, created: Option<u64>) -> bool {
    liveness(pid, created) != Liveness::Dead
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_process_that_cannot_be_told_is_unknown_and_never_dead() {
        let found = |created, running| Probed::Found { created, running };
        let (recorded, other) = (Some(7), Some(8));
        assert_eq!(classify(Probed::Gone, recorded), Liveness::Dead);
        assert_eq!(classify(Probed::Unreadable, recorded), Liveness::Unknown);
        assert_eq!(classify(found(recorded, true), recorded), Liveness::Alive);
        assert_eq!(classify(found(other, true), recorded), Liveness::Dead);
        assert_eq!(classify(found(recorded, false), recorded), Liveness::Dead);
        assert_eq!(classify(found(None, true), recorded), Liveness::Unknown);
        assert_eq!(classify(found(other, true), None), Liveness::Unknown);
        assert_eq!(classify(Probed::Gone, None), Liveness::Dead);
    }

    #[cfg(windows)]
    #[test]
    fn only_a_signalled_wait_says_the_process_ended() {
        use windows_sys::Win32::Foundation::{
            WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
        };
        let created = Some(5);
        let wait = |result| classify(process::after_wait(result, created), created);
        assert_eq!(wait(WAIT_TIMEOUT), Liveness::Alive);
        assert_eq!(wait(WAIT_OBJECT_0), Liveness::Dead);
        assert_eq!(wait(WAIT_FAILED), Liveness::Unknown);
        assert_eq!(wait(WAIT_ABANDONED), Liveness::Unknown);
    }

    #[cfg(windows)]
    #[test]
    fn a_running_a_reused_and_an_ended_process_are_told_apart() {
        let pid = std::process::id();
        let created = process_created(pid);
        assert_eq!(liveness(pid, created), Liveness::Alive);
        assert_eq!(liveness(pid, created.map(|c| c + 1)), Liveness::Dead);

        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        let (child_pid, child_created) = (child.id(), process_created(child.id()));
        child.wait().unwrap();
        assert_eq!(liveness(child_pid, child_created), Liveness::Dead);
        assert!(!process_alive(child_pid, child_created));
    }

    #[test]
    fn utc_formats_a_known_instant() {
        let instant = UNIX_EPOCH + Duration::from_secs(1_796_926_229);
        assert_eq!(compact_utc(instant), "20261210T181029");
        assert_eq!(rfc3339_utc(instant), "2026-12-10T18:10:29Z");
        assert_eq!(
            compact_utc(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "20000229T000000"
        );
    }

    #[test]
    fn run_id_has_timestamp_kind_and_four_hex() {
        let id = new_run_id("gate", UNIX_EPOCH + Duration::from_secs(1_796_926_229));
        let (stamp, rest) = id.split_at(15);
        assert_eq!(stamp, "20261210T181029");
        let salt = rest.strip_prefix("-gate-").expect("kind segment");
        assert_eq!(salt.len(), 4);
        assert!(
            salt.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn run_files_are_flat_and_named_by_run_id() {
        let files = RunFiles::new(Path::new("/path/to/home/runs"), "id");
        assert_eq!(
            files.verdict(),
            Path::new("/path/to/home/runs/id.verdict.json")
        );
        assert_eq!(files.state(), Path::new("/path/to/home/runs/id.state.json"));
        assert_eq!(files.done(), Path::new("/path/to/home/runs/id.done"));
        let log = files.log(LogKind::Step, "tests");
        assert_eq!(log.parent(), Some(Path::new("/path/to/home/runs")));
        let name = log.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("id.step-tests-") && name.ends_with(".log"),
            "{name}"
        );
    }

    #[test]
    fn step_log_names_are_sanitized_and_distinct() {
        let files = RunFiles::new(Path::new("/path/to/home/runs"), "id");
        let spaced = files.log(LogKind::Step, "root deps");
        let dashed = files.log(LogKind::Step, "root-deps");
        assert_ne!(spaced, dashed);
        let name = spaced.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("id.step-root-deps-"), "{name}");
        let escape = files.log(LogKind::Step, "..\\..\\x");
        assert_eq!(escape.parent(), Some(Path::new("/path/to/home/runs")));
        let name = escape.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !name.contains(['\\', '/']) && !name.contains(".."),
            "{name}"
        );
    }

    #[test]
    fn one_name_in_two_sections_gets_two_log_files() {
        let files = RunFiles::new(Path::new("/path/to/home/runs"), "id");
        let logs = [
            files.log(LogKind::Toolchain, "build"),
            files.log(LogKind::Install, "build"),
            files.log(LogKind::Step, "build"),
        ];
        assert_ne!(logs[0], logs[1]);
        assert_ne!(logs[0], logs[2]);
        assert_ne!(logs[1], logs[2]);
    }

    #[test]
    fn current_process_is_alive_and_a_wrong_creation_time_is_not() {
        let pid = std::process::id();
        assert!(process_alive(pid, None));
        if cfg!(windows) {
            let created = process_created(pid).expect("own process");
            assert!(process_alive(pid, Some(created)));
            assert!(!process_alive(pid, Some(created.wrapping_add(1))));
        }
    }
}
