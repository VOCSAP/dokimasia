//! What a red replay step is attributed to: each failing test rerun alone on the lot, then on
//! the base when both sides run over the same dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{
    BaselineMode, Context, FailureClass, GateResult, Isolated, Observation, OnBase, Step,
    StepStatus, StepsRun, TestFailure, substitute,
};
use crate::contract::{ExitCode, Failure};
use crate::lot::{self, LotManifest};
use crate::replay::{self, Seen, Verdict};
use crate::runner::{self, Outcome, Output, Spec};
use crate::selected_run::FILES;
use crate::state::LogKind;
use crate::{clone, links, temp};

const RERUN_LIMIT: usize = 16 * 1024 * 1024;
const DOCUMENT_LIMIT: u64 = 8 * 1024 * 1024;
const LOG_FILE_LIMIT: u64 = 32 * 1024 * 1024;
pub(super) const LOG_TOTAL_LIMIT: u64 = 128 * 1024 * 1024;

/// Under any of these `bun test` prints no line for a test that passes.
const AGENT_MARKERS: [&str; 4] = ["AGENT", "REPL_ID", "CLAUDECODE", "FORCE_COLOR"];

/// What one replay step leaves to attribute once every step has run.
pub(super) struct Replayed {
    /// Index of the step in `result.steps`: names may repeat across sections.
    at: usize,
    step: String,
    docker: bool,
    /// The producer ended red by itself and collected everything it ran.
    attributable: bool,
    failures: Vec<replay::Failure>,
}

/// The document a replay step published, or why it says nothing.
pub(super) type Report = Result<replay::Document, String>;

/// Reads the document a replay step published and decides the step. `existed` is a document
/// that was there before the step.
pub(super) fn read_report(
    work: &Path,
    step: &mut Step,
    document: &Path,
    existed: bool,
) -> Option<Report> {
    // Other codes publish nothing the gate may rely on.
    let code = step.exit.filter(|c| matches!(c, 0 | 1 | 130))?;
    let read = if existed {
        Err("already existed before the step".to_string())
    } else {
        document_bytes(document, work)
            .and_then(|bytes| replay::parse(&bytes).map_err(|e| format!("is refused: {e}")))
    };
    if let Ok(document) = &read {
        let leaves = document.leaves();
        let red = leaves.iter().filter(|l| l.status.is_red()).count();
        let mut notes: Vec<String> = step.note.take().into_iter().collect();
        if leaves.is_empty() {
            notes.push("no substeps".to_string());
            step.status = StepStatus::Fail;
        } else {
            notes.push(format!("{} substeps, {red} red", leaves.len()));
        }
        let contradicted = match code {
            0 => document.verdict != Verdict::Pass,
            1 => document.verdict == Verdict::Pass,
            _ => false,
        };
        if contradicted {
            notes.push(format!("producer exit {code} contradicts document verdict"));
            step.status = StepStatus::Fail;
        }
        step.note = Some(notes.join("; "));
    }
    Some(read)
}

/// Keeps the logs of the red leaves of `report`, within what is left of the copy budget.
pub(super) fn keep_report(
    ctx: &Context,
    step: &Step,
    report: Report,
    result: &mut GateResult,
    warnings: &mut Vec<String>,
    logs_only_in_work: &mut bool,
) -> Option<Replayed> {
    let document = match report {
        Ok(document) => document,
        Err(why) => {
            warnings.push(format!(
                "step {:?}: the result document {why}: no failure is attributed",
                step.name
            ));
            return None;
        }
    };

    for leaf in document.leaves().iter().filter(|l| l.status.is_red()) {
        for log in &leaf.logs {
            let log = Path::new(log);
            keep_log(ctx, &step.name, &leaf.id, log, &mut result.logs, warnings)
                .unwrap_or_else(|| *logs_only_in_work = true);
        }
    }

    Some(Replayed {
        at: result.steps.len(),
        step: step.name.clone(),
        docker: step.argv.iter().any(|a| a == "--docker"),
        attributable: step.exit == Some(1)
            && document.verdict == Verdict::Fail
            && document.complete,
        failures: document.failures,
    })
}

/// The bytes of the document a step left. The step may have made the path, or a folder of it,
/// a link to have the gate read elsewhere.
fn document_bytes(document: &Path, work: &Path) -> Result<Vec<u8>, String> {
    let unread = |e: io::Error| format!("cannot be read: {e}");
    let meta = fs::symlink_metadata(document).map_err(unread)?;
    let found = document.canonicalize().map_err(unread)?;
    let work = work.canonicalize().map_err(unread)?;
    if !meta.is_file() || temp::is_link(&meta) || !found.starts_with(work) {
        return Err("is refused: not a regular file of the work directory".to_string());
    }
    let mut bytes = Vec::new();
    fs::File::open(found)
        .and_then(|file| file.take(DOCUMENT_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(unread)?;
    if bytes.len() as u64 > DOCUMENT_LIMIT {
        return Err(format!("is refused: larger than {DOCUMENT_LIMIT} bytes"));
    }
    Ok(bytes)
}

/// Copies a log of a red leaf under `runs/`. Only a file of the work directory is taken: the
/// path comes from the document. `None` when the log stays only there.
fn keep_log(
    ctx: &Context,
    step: &str,
    leaf: &str,
    log: &Path,
    logs: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> Option<()> {
    let (Ok(found), Ok(work)) = (log.canonicalize(), ctx.work.canonicalize()) else {
        return Some(());
    };
    let Ok(meta) = found.metadata() else {
        return Some(());
    };
    if !found.starts_with(&work) || !meta.is_file() {
        return Some(());
    }
    if meta.len() > LOG_FILE_LIMIT.min(ctx.log_room.get()) {
        warnings.push(format!(
            "log of {leaf:?} not copied: {} is {} bytes, over the copy limit; it stays in the kept work directory",
            found.display(),
            meta.len()
        ));
        return None;
    }
    let name = found.file_name()?.to_string_lossy().into_owned();
    let kept = ctx
        .files
        .log(LogKind::Step, &format!("{step}/{leaf}/{name}"));
    match fs::copy(&found, &kept) {
        Ok(_) => {
            ctx.log_room.set(ctx.log_room.get() - meta.len());
            logs.push(kept.to_string_lossy().into_owned());
            Some(())
        }
        Err(e) => {
            warnings.push(format!(
                "log of {leaf:?} not copied to {} ({e}); it stays in the kept work directory",
                kept.display()
            ));
            None
        }
    }
}

/// Fills `result.failures` and `result.baseline`, and notes the steps red on the base too.
/// Never changes the verdict of the gate.
pub(super) fn attribute(
    ctx: &Context,
    manifest: Option<&LotManifest>,
    ran: StepsRun,
    result: &mut GateResult,
) -> Result<(), Failure> {
    let StepsRun {
        code,
        replays,
        mut red_on_lot,
        deadline,
        concurrent,
        ..
    } = ran;
    // A step that left the clone leaves nothing safe to run in it.
    let escaped = code == ExitCode::Integrity;
    if result.baseline.mode == BaselineMode::None || escaped {
        red_on_lot.clear();
    }
    let mut reasons = BTreeSet::new();
    // A rerun in this clone, or in a base switched from it, could blame a step for what another
    // one left there at the same time.
    const SHARED_CLONE: &str = "steps ran at the same time in the clone: no comparison with the \
        base is valid, nothing is rerun";
    if concurrent && !red_on_lot.is_empty() {
        reasons.insert(SHARED_CLONE.to_string());
        red_on_lot.clear();
    }
    let rerun_argv = ctx
        .gated
        .config
        .gate
        .as_ref()
        .map_or(&[][..], |g| &g.rerun_argv);
    let mut alone: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let documented: BTreeSet<usize> = replays.iter().map(|r| r.at).collect();

    for replayed in replays {
        if replayed.failures.is_empty() {
            continue;
        }
        let blocked = if result.baseline.mode == BaselineMode::None {
            Some("baseline none: no rerun".to_string())
        } else if escaped {
            Some("a step cwd left the project: nothing is rerun".to_string())
        } else if concurrent {
            Some(SHARED_CLONE.to_string())
        } else if !replayed.attributable {
            Some(format!(
                "step {:?}: red or incomplete beyond its own failures, none is rerun",
                replayed.step
            ))
        } else if replayed.docker {
            Some(format!(
                "step {:?}: run with --docker, a host rerun is another environment",
                replayed.step
            ))
        } else if rerun_argv.is_empty() {
            Some("no gate.rerun_argv: failures are not rerun".to_string())
        } else {
            None
        };
        for failure in &replayed.failures {
            // Two tests of one file under one name cannot be told apart in a rerun.
            let homonyms = replayed
                .failures
                .iter()
                .filter(|f| f.file == failure.file && f.name == failure.name)
                .count();
            if let Some(file) = &failure.file
                && blocked.is_none()
                && homonyms == 1
                && in_clone(ctx, file)
            {
                alone
                    .entry(file.clone())
                    .or_default()
                    .push(result.failures.len());
            }
            result.failures.push(TestFailure {
                step: replayed.step.clone(),
                file: failure.file.clone(),
                name: failure.name.clone(),
                error_lines: failure.error_lines.clone(),
                isolated: Isolated::NotRun,
                on_base: OnBase::NotChecked,
                observation: None,
                class: FailureClass::Unknown,
            });
        }
        reasons.extend(blocked);
    }

    if !alone.is_empty() || !red_on_lot.is_empty() {
        ctx.record_progress(&result.steps, Some("reruns"))?;
    }

    let mut reproduced: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (file, failures) in alone {
        let reporter = match rerun(ctx, rerun_argv, &file, deadline) {
            Ok(reporter) => reporter,
            Err(why) => {
                reasons.insert(why);
                continue;
            }
        };
        for at in failures {
            let failure = &mut result.failures[at];
            match replay::seen(&reporter, &failure.name) {
                Seen::Passed => {
                    failure.isolated = Isolated::Passes;
                    failure.observation = Some(Observation::PassesAlone);
                }
                Seen::Failed => {
                    failure.isolated = Isolated::Fails;
                    reproduced.entry(file.clone()).or_default().push(at);
                }
                Seen::Unread => {}
            }
        }
    }

    let unequal = unequal_dependencies(ctx, manifest, result);
    let mut compared = false;
    if !reproduced.is_empty() || !red_on_lot.is_empty() {
        match unequal.map_or_else(|| switch_to_base(ctx, &result.base, deadline), Err) {
            Err(why) => {
                reasons.insert(why);
            }
            Ok(()) => {
                for (file, failures) in reproduced {
                    // A test file the base does not have has nothing to compare with.
                    if !in_clone(ctx, &file) {
                        continue;
                    }
                    let reporter = match rerun(ctx, rerun_argv, &file, deadline) {
                        Ok(reporter) => reporter,
                        Err(why) => {
                            reasons.insert(why);
                            continue;
                        }
                    };
                    for at in failures {
                        let failure = &mut result.failures[at];
                        (failure.on_base, failure.class) =
                            match replay::seen(&reporter, &failure.name) {
                                Seen::Failed => (OnBase::Red, FailureClass::PreExisting),
                                Seen::Passed => (OnBase::Green, FailureClass::Regression),
                                Seen::Unread => continue,
                            };
                        compared = true;
                    }
                }
                for (at, spec) in red_on_lot {
                    match rerun_step(ctx, spec, deadline) {
                        Ok(red) => {
                            if red {
                                note_red_on_base(&mut result.steps[at]);
                            }
                        }
                        Err(why) => {
                            reasons.insert(why);
                        }
                    }
                }
            }
        }
    }

    if result.failures.is_empty() && reasons.is_empty() && !compared {
        if !documented.is_empty() {
            let unreported = result.steps.iter().enumerate().any(|(at, step)| {
                matches!(step.status, StepStatus::Fail | StepStatus::Timeout)
                    && !documented.contains(&at)
            });
            let reason = if unreported {
                "no reported test failure to compare; another step verdict comes from its exit code"
            } else {
                "no failure to compare"
            };
            result.baseline.reasons = vec![reason.to_string()];
        }
        return Ok(());
    }
    if !compared && reasons.is_empty() {
        reasons.insert("no failure could be compared with the base".to_string());
    }
    let count = |class| {
        let of_class = result.failures.iter().filter(|f| f.class == class);
        of_class.count() as u32
    };
    result.baseline.regressions = count(FailureClass::Regression);
    result.baseline.pre_existing = count(FailureClass::PreExisting);
    result.baseline.unknown = count(FailureClass::Unknown);
    let not_run = result
        .failures
        .iter()
        .filter(|f| f.isolated == Isolated::NotRun);
    result.baseline.not_checked = not_run.count() as u32;
    result.baseline.comparison_valid = compared;
    result.baseline.reasons = reasons.into_iter().collect();
    Ok(())
}

fn in_clone(ctx: &Context, file: &str) -> bool {
    lot::confined_path(&ctx.clone_project(), file)
        .is_ok_and(|path| path.is_some_and(|p| p.is_file()))
}

/// Why the base would not run over the dependencies of the lot. The installs are not redone
/// there, so a lot that changes what defines them cannot be compared.
fn unequal_dependencies(
    ctx: &Context,
    manifest: Option<&LotManifest>,
    result: &mut GateResult,
) -> Option<String> {
    let config = ctx.gated.config;
    let stamps = config.mirror.as_ref().map_or(&[][..], |m| &m.stamp_files);
    let pins = config
        .toolchain
        .iter()
        .filter_map(|t| t.equals_file.as_ref());
    let defining: Vec<&String> = stamps.iter().chain(pins).collect();
    let changed = manifest
        .iter()
        .flat_map(|m| &m.files)
        .find(|f| defining.iter().any(|d| **d == f.path));
    result.baseline.deps_from_lot = changed.is_some();
    match changed {
        Some(file) => Some(format!(
            "the lot changes {}: the base dependencies differ",
            file.path
        )),
        None if stamps.is_empty() => {
            Some("no mirror.stamp_files: dependency equivalence unknown".to_string())
        }
        None => None,
    }
}

/// Puts the clone back on the base. Both folders are named to git, and checked to be plain
/// folders: a step may have pointed the worktree or the git dir at the source.
fn switch_to_base(ctx: &Context, base: &str, deadline: Option<Instant>) -> Result<(), String> {
    let repo = ctx.repo();
    let git_dir = repo.join(".git");
    for dir in [&repo, &git_dir] {
        let plain = fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && !temp::is_link(&m));
        if !plain {
            return Err(format!(
                "{} is no longer a plain folder: not compared",
                dir.display()
            ));
        }
    }
    if let Some(file) = links::common_dir_file(&git_dir) {
        return Err(format!(
            "{} sends git to another repository: not compared",
            file.display()
        ));
    }
    if let Some(link) = links::link_inside(&git_dir, &git_dir.join("objects"))? {
        return Err(format!(
            "{} is a link a step put in the git dir: not compared",
            link.display()
        ));
    }
    if let Some(link) = linked_folder(ctx, &repo, base, deadline)? {
        return Err(format!(
            "{} is a link a step put over a tracked folder: not compared",
            link.display()
        ));
    }
    let joined = |flag: &str, path: &Path| {
        let mut argument = OsString::from(flag);
        argument.push(path);
        argument
    };
    let fixed: Vec<OsString> = vec![
        "-c".into(),
        joined("core.hooksPath=", &ctx.work.join("no-hooks")),
        "-c".into(),
        "core.fsmonitor=false".into(),
        "-C".into(),
        repo.clone().into_os_string(),
        joined("--git-dir=", &git_dir),
        joined("--work-tree=", &repo),
    ];
    for command in [
        &["checkout", "-q", "-f", "--detach", base][..],
        &["clean", "-q", "-ffd"][..],
    ] {
        let mut argv = fixed.clone();
        argv.extend(command.iter().map(OsString::from));
        let doing = "put the clone on the base";
        git_before(ctx, deadline, &argv, super::CAPTURE_LIMIT, doing)?;
    }
    Ok(())
}

fn git_before(
    ctx: &Context,
    deadline: Option<Instant>,
    argv: &[OsString],
    limit: usize,
    doing: &str,
) -> Result<Vec<u8>, String> {
    let left = budget(ctx, deadline)?;
    clone::git_within(ctx.work, &ctx.tmp(), argv, limit, left, ctx.cancel)
        .map_err(|f| format!("cannot {doing}: {}", f.reason))
}

/// A link standing where the index or the base has a folder.
fn linked_folder(
    ctx: &Context,
    repo: &Path,
    base: &str,
    deadline: Option<Instant>,
) -> Result<Option<PathBuf>, String> {
    let mut paths = String::new();
    for listing in [
        &["ls-files", "-z"][..],
        &["ls-tree", "-r", "-z", "--name-only", base][..],
    ] {
        let mut argv: Vec<OsString> = vec!["-C".into(), repo.into()];
        argv.extend(listing.iter().map(OsString::from));
        let listed = git_before(ctx, deadline, &argv, RERUN_LIMIT, "list the clone")?;
        paths.push_str(&String::from_utf8_lossy(&listed));
    }
    Ok(links::linked_folder(repo, paths.split_terminator('\0')))
}

pub(super) const SPENT: &str = "gate timeout_min reached: reruns stopped";
pub(super) const INTERRUPTED: &str = "interrupted: reruns stopped";

fn budget(ctx: &Context, deadline: Option<Instant>) -> Result<Option<Duration>, String> {
    let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
    if remaining.is_some_and(|r| r.is_zero()) {
        return Err(SPENT.to_string());
    }
    if ctx.cancel.is_cancelled() {
        return Err(INTERRUPTED.to_string());
    }
    Ok(remaining)
}

fn note_red_on_base(step: &mut Step) {
    let note = match step.note.take() {
        Some(note) => format!("{note}; red on base too"),
        None => "red on base too".to_string(),
    };
    step.note = Some(note);
}

fn rerun_step(ctx: &Context, mut spec: Spec, deadline: Option<Instant>) -> Result<bool, String> {
    spec.timeout = budget(ctx, deadline)?;
    // The log of the run on the lot is at the path the spec names.
    spec.output = Output::Discard;
    spec.env.unset(&AGENT_MARKERS);
    ctx.confine(&spec.cwd)?;
    match runner::run(&spec, ctx.cancel).outcome {
        Outcome::Exited { code } => Ok(code != 0),
        Outcome::TimedOut => Err(SPENT.to_string()),
        Outcome::Interrupted => Err(INTERRUPTED.to_string()),
        Outcome::SpawnFailed { reason } => Err(format!("rerun on the base: {reason}")),
    }
}

fn rerun(
    ctx: &Context,
    rerun_argv: &[String],
    file: &str,
    deadline: Option<Instant>,
) -> Result<String, String> {
    let remaining = budget(ctx, deadline)?;
    let work = ctx.work.to_string_lossy();
    let argv = rerun_argv.iter().map(|a| {
        // A bare path is a name filter to some runners.
        if a == FILES {
            OsString::from(format!("./{file}"))
        } else {
            OsString::from(substitute(a, &work))
        }
    });
    let cwd = ctx.clone_project();
    ctx.confine(&cwd)?;
    let mut env = ctx.child_env();
    env.unset(&AGENT_MARKERS);
    let spec = Spec {
        argv: argv.collect(),
        cwd,
        env,
        timeout: remaining,
        output: Output::Capture { limit: RERUN_LIMIT },
    };
    let run = runner::run(&spec, ctx.cancel);
    match run.outcome {
        Outcome::Exited { .. } if run.capture_truncated => {
            Err(format!("rerun of {file}: output truncated"))
        }
        Outcome::Exited { .. } => Ok(String::from_utf8_lossy(&run.stderr).into_owned()),
        Outcome::TimedOut => Err(SPENT.to_string()),
        Outcome::Interrupted => Err(INTERRUPTED.to_string()),
        Outcome::SpawnFailed { reason } => Err(format!("rerun of {file}: {reason}")),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::super::{Gated, Project, RunFiles, Source};
    use super::*;
    use crate::runner::{Cancel, EnvPolicy};

    fn folder(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-{nanos:x}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// A context whose work directory is `top/work`, over a source repository `top/source`.
    fn with_context(top: &Path, test: impl FnOnce(&Context)) {
        let (root, work, runs) = (top.join("source"), top.join("work"), top.join("runs"));
        for dir in [&root, &work, &runs] {
            fs::create_dir_all(dir).unwrap();
        }
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap();
        assert!(init.success());
        let config = crate::config::parse(b"schema = 1\n").unwrap();
        let project = Project {
            root: root.to_string_lossy().into_owned(),
            id: "unit".to_string(),
            config_md5: String::new(),
        };
        let gated = Gated {
            root: &root,
            config: &config,
            project: &project,
        };
        let source = Source::open(&root).unwrap();
        let files = RunFiles::new(&runs, "20261210T000000-gate-0000");
        let env = EnvPolicy {
            inherit: true,
            ..Default::default()
        };
        let cancel = Cancel::new();
        test(&Context {
            gated: &gated,
            source: &source,
            source_top: &root,
            prefix: Path::new(""),
            home: top,
            files: &files,
            work: &work,
            env: &env,
            cancel: &cancel,
            carry: &[],
            grouped: false,
            budget: None,
            deadline_unix_s: Cell::new(None),
            log_room: Cell::new(LOG_TOTAL_LIMIT),
        });
    }

    #[test]
    fn no_git_starts_once_the_budget_is_spent() {
        let top = folder("spent-budget");
        with_context(&top, |ctx| {
            // Without its work directory, a git that starts fails for that and not for the budget.
            fs::rename(ctx.work, top.join("moved")).unwrap();
            let spent = Some(Instant::now());
            let listed = git_before(ctx, spent, &["--version".into()], 64, "list the clone");
            assert_eq!(listed, Err(SPENT.to_string()));
        });
    }

    #[test]
    fn a_leaf_log_is_copied_up_to_32_mib_and_left_past_it() {
        let top = folder("log-limit");
        with_context(&top, |ctx| {
            let sized = |name: &str, length: u64| {
                let path = ctx.work.join(name);
                fs::File::create(&path).unwrap().set_len(length).unwrap();
                path
            };
            let (mut logs, mut warnings) = (Vec::new(), Vec::new());
            let mut keep = |log: &Path, warnings: &mut Vec<String>| {
                keep_log(ctx, "replay", "leaf", log, &mut logs, warnings)
            };
            let full = sized("full.log", 32 * 1024 * 1024);
            assert_eq!(keep(&full, &mut warnings), Some(()), "{warnings:?}");
            let over = sized("over.log", 32 * 1024 * 1024 + 1);
            assert_eq!(keep(&over, &mut warnings), None);
            assert!(warnings[0].contains("over.log"), "{warnings:?}");
            assert_eq!(logs.len(), 1, "{logs:?}");
        });
    }

    #[test]
    fn a_document_is_read_up_to_8_mib_and_refused_past_it() {
        let work = folder("document-limit");
        let document = work.join("result.json");
        let file = fs::File::create(&document).unwrap();
        file.set_len(8 * 1024 * 1024).unwrap();
        let read = document_bytes(&document, &work).map(|b| b.len());
        assert_eq!(read, Ok(8 * 1024 * 1024));
        file.set_len(8 * 1024 * 1024 + 1).unwrap();
        let read = document_bytes(&document, &work).map(|b| b.len());
        assert!(
            read.as_ref().is_err_and(|e| e.contains("larger than")),
            "{read:?}"
        );
    }
}
