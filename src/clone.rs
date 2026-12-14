//! What every run in a clone of the source shares: the lot to overlay, git in a work
//! directory, confinement of command cwds, TEMP redirection and the toolchain probes.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde::Serialize;

use crate::config::Toolchain;
use crate::contract::{ExitCode, Failure};
use crate::git_source::{GIT_TIMEOUT, Source};
use crate::lot::{self, LotManifest};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};
use crate::state;

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const CAPTURE_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LotRequest {
    Manifest(String),
    Files(Vec<PathBuf>),
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LotSource {
    Manifest,
    Files,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ToolchainCheck {
    pub name: String,
    pub expected: String,
    pub actual: String,
    pub ok: bool,
}

/// The lot as a manifest: a stored one, one built now from `--files`, or none.
pub fn resolve_lot(
    root: &Path,
    project_id: &str,
    source: &Source,
    home: &Path,
    cwd: &Path,
    request: &LotRequest,
) -> Result<(LotSource, Option<LotManifest>), Failure> {
    match request {
        LotRequest::None => Ok((LotSource::None, None)),
        LotRequest::Manifest(name) => {
            let store = lot::Store {
                dir: home.join("lots"),
                project_id: project_id.to_string(),
            };
            Ok((LotSource::Manifest, Some(lot::load(&store, name)?)))
        }
        LotRequest::Files(files) => {
            let prefix = lot::project_prefix(source, root)?;
            let tracked: HashSet<PathBuf> = lot::under_prefix(source.tracked_files()?, &prefix)
                .into_iter()
                .collect();
            let files: Vec<PathBuf> = files.iter().map(|f| cwd.join(f)).collect();
            let manifest = lot::build(
                root,
                &source.rev_parse("HEAD")?,
                "files",
                &files,
                &tracked,
                state::rfc3339_utc(SystemTime::now()),
            )?;
            Ok((LotSource::Files, Some(manifest)))
        }
    }
}

/// A relative path made of plain components only.
pub fn plain_relative(path: &str) -> bool {
    let p = Path::new(path);
    !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// `rel` below the git prefix of the project, `/`-separated as git takes it.
pub fn git_path(prefix: &Path, rel: &str) -> String {
    prefix
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .chain(std::iter::once(rel.to_string()))
        .collect::<Vec<_>>()
        .join("/")
}

pub fn tmp_vars(tmp: &Path) -> Vec<(OsString, OsString)> {
    ["TEMP", "TMP", "TMPDIR"]
        .into_iter()
        .map(|key| (OsString::from(key), tmp.as_os_str().to_os_string()))
        .collect()
}

fn git_env(tmp: &Path) -> EnvPolicy {
    let mut env = EnvPolicy {
        inherit: true,
        purge_prefixes: vec!["GIT_".to_string()],
        purge_exact: Vec::new(),
        set: vec![("GIT_OPTIONAL_LOCKS".into(), "0".into())],
    };
    env.set.extend(tmp_vars(tmp));
    env
}

/// Git run from `work`, never from the source checkout; its stdout, refused past `limit`.
pub fn git(
    work: &Path,
    tmp: &Path,
    args: &[OsString],
    limit: usize,
    cancel: &Cancel,
) -> Result<Vec<u8>, Failure> {
    git_within(work, tmp, args, limit, None, cancel)
}

/// `git`, stopped at `left` when that comes before the git timeout.
pub fn git_within(
    work: &Path,
    tmp: &Path,
    args: &[OsString],
    limit: usize,
    left: Option<Duration>,
    cancel: &Cancel,
) -> Result<Vec<u8>, Failure> {
    let mut argv = vec![OsString::from("git")];
    argv.extend(args.iter().cloned());
    let spec = Spec {
        argv,
        cwd: work.to_path_buf(),
        env: git_env(tmp),
        timeout: Some(left.map_or(GIT_TIMEOUT, |left| left.min(GIT_TIMEOUT))),
        output: Output::Capture { limit },
    };
    let run = runner::run(&spec, cancel);
    // `-c <setting>` pairs and the pinned folders would hide which command failed.
    let mut words = args.iter().map(|a| a.to_string_lossy());
    let mut named = Vec::new();
    while named.len() < 3
        && let Some(word) = words.next()
    {
        if word == "-c" {
            words.next();
        } else if !word.starts_with("--git-dir=") && !word.starts_with("--work-tree=") {
            named.push(word);
        }
    }
    let what = named.join(" ");
    let failed =
        |detail: String| Failure::new(ExitCode::Environment, format!("git {what}: {detail}"));
    match run.outcome {
        Outcome::Exited { code: 0 } => Ok(run.stdout),
        Outcome::Interrupted => Err(Failure::new(ExitCode::Interrupted, "interrupted")),
        Outcome::Exited { code } => Err(failed(format!(
            "exit {code}: {}",
            String::from_utf8_lossy(&run.stderr)
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim()
        ))),
        Outcome::TimedOut => Err(failed("timed out".to_string())),
        Outcome::SpawnFailed { reason } => Err(failed(reason)),
    }
}

/// Refuses a spawn cwd that resolves, through a link or junction, out of `root`, the project
/// in the clone. A cwd that does not exist is left to the spawn, which reports it.
pub fn confine(root: &Path, cwd: &Path) -> Result<(), String> {
    let Ok(found) = cwd.canonicalize() else {
        return Ok(());
    };
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if found.starts_with(&root) {
        Ok(())
    } else {
        Err(format!(
            "cwd {} resolves to {}, outside the project in the clone",
            cwd.display(),
            found.display()
        ))
    }
}

/// Probes run in the clone, where version files and per-directory tool shims resolve as
/// they will for the commands that follow.
pub fn check_toolchain(
    toolchain: &[Toolchain],
    root: &Path,
    env: &EnvPolicy,
    cancel: &Cancel,
    checks: &mut Vec<ToolchainCheck>,
) -> Result<(), Failure> {
    for t in toolchain {
        let spec = Spec {
            argv: t.probe.iter().map(OsString::from).collect(),
            cwd: root.to_path_buf(),
            env: env.clone(),
            timeout: Some(PROBE_TIMEOUT),
            output: Output::Capture {
                limit: CAPTURE_LIMIT,
            },
        };
        confine(root, root).map_err(|why| Failure::new(ExitCode::Integrity, why))?;
        let run = runner::run(&spec, cancel);
        if run.outcome == Outcome::Interrupted {
            return Err(Failure::new(ExitCode::Interrupted, "interrupted"));
        }
        let actual = match &run.outcome {
            Outcome::Exited { code: 0 } => probe_line(&String::from_utf8_lossy(&run.stdout)),
            other => probe_line(&format!("probe failed: {other:?}")),
        };
        let probed = run.outcome == Outcome::Exited { code: 0 };
        let (expected, ok) = match (&t.equals_file, &t.matches) {
            (Some(file), _) => {
                let want = lot::confined_path(root, file)
                    .ok()
                    .flatten()
                    .filter(|_| plain_relative(file))
                    .and_then(|path| fs::read_to_string(path).ok())
                    .map(|text| text.trim().to_string());
                match want {
                    Some(want) => (want.clone(), probed && want == actual),
                    None => (format!("{file}: unreadable"), false),
                }
            }
            (None, Some(pattern)) => (
                pattern.clone(),
                probed && regex::Regex::new(pattern).is_ok_and(|re| re.is_match(&actual)),
            ),
            (None, None) => (String::new(), probed),
        };
        checks.push(ToolchainCheck {
            name: t.name.clone(),
            expected,
            actual,
            ok,
        });
    }
    match checks.iter().find(|t| !t.ok) {
        Some(t) => Err(Failure::new(
            ExitCode::Environment,
            format!(
                "toolchain {}: expected {}, got {}",
                t.name, t.expected, t.actual
            ),
        )),
        None => Ok(()),
    }
}

/// Longest probe output kept in a verdict.
const PROBE_LINE_LIMIT: usize = 200;

/// The first non-empty line of an output, without control characters and capped, so a
/// verdict never carries what else a command printed.
pub fn probe_line(output: &str) -> String {
    output
        .lines()
        .map(|line| line.chars().filter(|c| !c.is_control()).collect::<String>())
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().chars().take(PROBE_LINE_LIMIT).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// The argv of the fetch into a reused mirror, over a folder that does not exist.
    #[test]
    fn a_failed_command_is_named_past_its_settings_and_pinned_folders() {
        let work = std::env::temp_dir();
        let repo = work.join("dokimasia-no-such-mirror").display().to_string();
        let git_dir = format!("--git-dir={repo}/.git");
        let work_tree = format!("--work-tree={repo}");
        let args = [
            "-c",
            "core.hooksPath=none",
            "-c",
            "core.fsmonitor=false",
            "-C",
            &repo,
            &git_dir,
            &work_tree,
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "fetch",
            "-q",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            "source",
            "base",
        ]
        .map(OsString::from);
        let failed = git(&work, &work, &args, 1024, &Cancel::new()).unwrap_err();
        let named = format!("git -C {repo} fetch: ");
        assert!(failed.reason.starts_with(&named), "{}", failed.reason);
    }

    #[test]
    fn a_git_past_the_time_left_is_stopped() {
        let work = std::env::temp_dir();
        let args = ["-c", "alias.wait=!sleep 20", "wait"].map(OsString::from);
        let left = Some(Duration::from_millis(500));
        let started = Instant::now();
        let failed = git_within(&work, &work, &args, 1024, left, &Cancel::new()).unwrap_err();
        assert!(failed.reason.contains("timed out"), "{}", failed.reason);
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
