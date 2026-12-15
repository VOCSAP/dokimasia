use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize, Serializer};

pub const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// Gate green, every mutant killed, lot unchanged, CI green.
    Green,
    /// Failing test or step, surviving mutant, CI red.
    Red,
    /// Invalid usage or configuration.
    Usage,
    /// Environment precondition: toolchain, `requires`, gh, red baseline.
    Environment,
    /// Integrity: lot md5 drift, non-conforming restore, poisoned mirror, mutant not applied.
    Integrity,
    /// Busy or pending: lock held, CI running without `--wait`.
    Busy,
    /// Nothing to read: no CI run.
    NothingToRead,
    /// Interrupted; children were killed by PID.
    Interrupted,
}

impl ExitCode {
    pub fn code(self) -> u8 {
        match self {
            ExitCode::Green => 0,
            ExitCode::Red => 1,
            ExitCode::Usage => 2,
            ExitCode::Environment => 3,
            ExitCode::Integrity => 4,
            ExitCode::Busy => 5,
            ExitCode::NothingToRead => 6,
            ExitCode::Interrupted => 130,
        }
    }
}

impl Serialize for ExitCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.code())
    }
}

impl JsonSchema for ExitCode {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ExitCode".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "integer", "enum": [0, 1, 2, 3, 4, 5, 6, 130] })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Green,
    Red,
    Error,
    Pending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CleanupStatus {
    Removed,
    Kept,
    Left,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Cleanup {
    pub work_dir: Option<String>,
    pub status: CleanupStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator_command: Option<String>,
}

impl Cleanup {
    /// For runs that never created a work directory.
    pub fn none() -> Self {
        Cleanup {
            work_dir: None,
            status: CleanupStatus::None,
            reason: None,
            operator_command: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    pub root: String,
    pub id: String,
    pub config_md5: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Envelope<R> {
    pub schema: String,
    pub tool_version: String,
    pub run_id: String,
    pub project: Project,
    pub started_at: String,
    pub ended_at: String,
    pub duration_s: f64,
    pub exit_code: ExitCode,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub result: R,
    pub cleanup: Cleanup,
    pub warnings: Vec<String>,
}

/// Bumped to `/2` only on a breaking change; an added field keeps `/1`.
pub fn schema_id(kind: &str) -> String {
    format!("dokimasia.{kind}/1")
}

/// A command that stops before producing its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: ExitCode,
    pub reason: String,
}

impl Failure {
    pub fn new(code: ExitCode, reason: impl Into<String>) -> Self {
        Failure {
            code,
            reason: reason.into(),
        }
    }

    pub fn not_implemented(what: &str) -> Self {
        Failure::new(ExitCode::Usage, format!("{what}: not implemented yet"))
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (exit {})", self.reason, self.code.code())
    }
}

impl std::error::Error for Failure {}

/// Most lines a command prints on stdout; the full result goes to `--json`.
pub const SUMMARY_LINES: usize = 20;

/// A break inside a value would start a line of its own, and could pass for the verdict.
pub(crate) fn single_lines(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| line.replace(char::is_control, " "))
        .collect()
}

pub fn cap_summary(lines: Vec<String>) -> Vec<String> {
    cap_keeping_tail(lines, 0)
}

/// At most `SUMMARY_LINES`, cutting before the last `tail` lines.
pub(crate) fn cap_keeping_tail(mut lines: Vec<String>, tail: usize) -> Vec<String> {
    if lines.len() <= SUMMARY_LINES {
        return lines;
    }
    let end = lines.split_off(lines.len() - tail);
    let kept = SUMMARY_LINES - tail - 1;
    let more = lines.len() - kept;
    lines.truncate(kept);
    lines.push(format!("... {more} more (see --json)"));
    lines.extend(end);
    lines
}

/// A temporary file `write_atomic` leaves while it writes: `.<name>.<pid>.<n>.tmp`.
pub(crate) fn is_temporary_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".tmp"))
    else {
        return false;
    };
    let mut parts = rest.rsplitn(3, '.');
    let number = |part: Option<&str>| {
        part.is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    let (counter, pid, base) = (parts.next(), parts.next(), parts.next());
    number(counter) && number(pid) && base.is_some_and(|base| !base.is_empty())
}

/// Writes `bytes` to a sibling temporary file, then renames it over `path`, so a reader
/// never sees a partial file. The temporary file is created under a name nothing else
/// holds and is the only one removed if any step fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write target has no file name",
        )
    })?;
    let (mut file, tmp) = loop {
        let tmp = path.with_file_name(format!(
            ".{}.{}.{}.tmp",
            name.to_string_lossy(),
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => break (file, tmp),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    };
    let written = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

pub(crate) fn json_bytes<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &json_bytes(value)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn summary_is_capped_with_a_count_of_the_hidden_lines() {
        let lines = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(cap_summary(lines(SUMMARY_LINES)), lines(SUMMARY_LINES));
        let capped = cap_summary(lines(26));
        assert_eq!(capped.len(), SUMMARY_LINES);
        assert_eq!(capped[SUMMARY_LINES - 2], "18");
        assert_eq!(capped[SUMMARY_LINES - 1], "... 7 more (see --json)");
    }

    use super::*;
    use std::path::PathBuf;

    #[test]
    fn only_the_temporary_file_of_an_atomic_write_has_a_temporary_name() {
        assert!(is_temporary_name(".out.json.4242.0.tmp"));
        assert!(is_temporary_name("..hidden.4242.17.tmp"));
        for name in [
            "out.json",
            ".gitignore",
            ".cache.tmp",
            ".out.json.4242.tmp",
            ".out.json.x.0.tmp",
            "..4242.0.tmp",
            ".out.json.4242.0.tmp.bak",
        ] {
            assert!(!is_temporary_name(name), "{name}");
        }
    }

    /// Removes its files one by one, then the empty directory: no recursive delete.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("dokimasia-test-{}-{name}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            ScratchDir(dir)
        }

        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            for entry in fs::read_dir(&self.0).into_iter().flatten().flatten() {
                let _ = fs::remove_file(entry.path());
            }
            let _ = fs::remove_dir(&self.0);
        }
    }

    fn sample(reason: Option<&str>) -> Envelope<serde_json::Value> {
        Envelope {
            schema: schema_id("gate"),
            tool_version: TOOL_VERSION.to_string(),
            run_id: "20261210T120000-gate-0a1b".to_string(),
            project: Project {
                root: "/path/to/project".into(),
                id: "project".into(),
                config_md5: "0".repeat(32),
            },
            started_at: "2026-12-10T12:00:00Z".into(),
            ended_at: "2026-12-10T12:00:01Z".into(),
            duration_s: 1.0,
            exit_code: ExitCode::Green,
            verdict: Verdict::Green,
            reason: reason.map(str::to_string),
            result: serde_json::json!({}),
            cleanup: Cleanup::none(),
            warnings: vec![],
        }
    }

    #[test]
    fn exit_codes_follow_the_shared_contract() {
        let codes = [
            ExitCode::Green,
            ExitCode::Red,
            ExitCode::Usage,
            ExitCode::Environment,
            ExitCode::Integrity,
            ExitCode::Busy,
            ExitCode::NothingToRead,
            ExitCode::Interrupted,
        ]
        .map(ExitCode::code);
        assert_eq!(codes, [0, 1, 2, 3, 4, 5, 6, 130]);
    }

    #[test]
    fn schema_id_names_kind_and_major_version() {
        assert_eq!(schema_id("gate"), "dokimasia.gate/1");
    }

    #[test]
    fn envelope_serializes_contract_field_shapes() {
        let json = serde_json::to_value(sample(None)).unwrap();
        assert_eq!(json["schema"], "dokimasia.gate/1");
        assert_eq!(json["exit_code"], 0);
        assert_eq!(json["verdict"], "green");
        assert!(json.get("reason").is_none());
        assert!(json["cleanup"]["work_dir"].is_null());
        assert_eq!(json["cleanup"]["status"], "none");
        assert!(json["cleanup"].get("operator_command").is_none());
        assert_eq!(json["warnings"], serde_json::json!([]));
    }

    #[test]
    fn envelope_keeps_reason_when_present() {
        let mut envelope = sample(Some("process-disappeared"));
        envelope.exit_code = ExitCode::Interrupted;
        envelope.verdict = Verdict::Error;
        let json = serde_json::to_value(envelope).unwrap();
        assert_eq!(json["reason"], "process-disappeared");
        assert_eq!(json["exit_code"], 130);
        assert_eq!(json["verdict"], "error");
    }

    #[test]
    fn cleanup_left_carries_operator_command() {
        let cleanup = Cleanup {
            work_dir: Some("/path/to/work".into()),
            status: CleanupStatus::Left,
            reason: Some("refused".into()),
            operator_command: Some("grant /path/to/work".into()),
        };
        let json = serde_json::to_value(cleanup).unwrap();
        assert_eq!(json["status"], "left");
        assert_eq!(json["work_dir"], "/path/to/work");
        assert_eq!(json["operator_command"], "grant /path/to/work");
    }

    #[test]
    fn atomic_write_creates_then_replaces_without_leftovers() {
        let dir = ScratchDir::new("replace");
        let target = dir.0.join("verdict.json");
        write_atomic(&target, b"first").unwrap();
        write_atomic(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        assert_eq!(dir.entries(), ["verdict.json"]);
    }

    #[test]
    fn atomic_write_into_missing_directory_fails_and_writes_nothing() {
        let dir = ScratchDir::new("missing");
        let target = dir.0.join("absent").join("verdict.json");
        assert!(write_atomic(&target, b"x").is_err());
        assert!(dir.entries().is_empty());
    }

    #[test]
    fn json_atomic_write_round_trips() {
        let dir = ScratchDir::new("json");
        let target = dir.0.join("run.verdict.json");
        write_json_atomic(&target, &sample(None)).unwrap();
        let back: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(back["run_id"], "20261210T120000-gate-0a1b");
        assert_eq!(dir.entries(), ["run.verdict.json"]);
    }
}
