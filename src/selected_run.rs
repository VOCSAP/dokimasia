//! `affected --run`: the selected tests, in the checkout, under a disposable TEMP.

use std::ffi::OsString;
use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde::Serialize;

use crate::affected::{AffectedResult, KIND, Scope, Target};
use crate::battery::{self, FailedTest};
use crate::config::Affected;
use crate::contract::{Cleanup, CleanupStatus, ExitCode, Failure};
use crate::git_source::Source;
use crate::runner::{self, Cancel, Outcome, Output, Run, Spec};
use crate::state::{self, RunFiles, RunState};
use crate::temp::{self, WorkDir};
use crate::{clone, doctor, user_config};

const DEFAULT_TIMEOUT_S: u32 = 600;
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
/// The argument of `run_argv` standing for the selected files.
pub(crate) const FILES: &str = "{files}";

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RunReport {
    pub argv: Vec<String>,
    /// Absent when the run did not end by itself.
    pub exit: Option<i32>,
    pub pass: u32,
    pub fail: u32,
    pub failures: Vec<FailedTest>,
    /// Why nothing can be read from the run, `timeout` among them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub struct Ran {
    pub code: ExitCode,
    /// Absent when nothing was launched.
    pub report: Option<RunReport>,
    /// Why the command is not green, when the report does not say it.
    pub reason: Option<String>,
    pub cleanup: Cleanup,
    pub lines: Vec<String>,
}

impl Ran {
    fn nothing(code: ExitCode, line: &str, reason: Option<&str>) -> Ran {
        Ran {
            code,
            report: None,
            reason: reason.map(str::to_string),
            cleanup: Cleanup::none(),
            lines: vec![format!(" run: {line}")],
        }
    }
}

/// Refuses a `run_argv` that could not name the selected files.
pub fn check(affected: &Affected) -> Result<(), Failure> {
    if affected.run_argv.iter().skip(1).any(|a| a == FILES) {
        return Ok(());
    }
    Err(Failure::new(
        ExitCode::Usage,
        format!("affected.run_argv: needs a program and a {FILES} argument"),
    ))
}

pub fn run(
    target: &Target,
    result: &AffectedResult,
    files: &RunFiles,
    run_id: &str,
    started: SystemTime,
    cancel: &Cancel,
) -> Result<Ran, Failure> {
    if result.verdict == Scope::Gate {
        let reason = "run refused: the full gate is needed";
        let line = "refused, the selection asks for the gate";
        return Ok(Ran::nothing(ExitCode::Busy, line, Some(reason)));
    }
    // A runner given no file runs every test it finds.
    if result.tests.is_empty() {
        let line = "no test selected, nothing run";
        return Ok(Ran::nothing(ExitCode::Green, line, None));
    }
    let Some(affected) = &target.config.affected else {
        return Err(Failure::new(ExitCode::Usage, "no [affected] section"));
    };
    let mut argv = Vec::new();
    for argument in &affected.run_argv {
        if argument == FILES {
            // A bare path is a name filter to some runners.
            argv.extend(result.tests.iter().map(|t| format!("./{}", t.file)));
        } else {
            argv.push(argument.clone());
        }
    }
    let timeout_s = affected.timeout_s.unwrap_or(DEFAULT_TIMEOUT_S);

    let home = state::home()?;
    let provider = user_config::load(&home)?
        .and_then(|loaded| loaded.config.scratch)
        .and_then(|scratch| scratch.provider(Some(target.root)));
    let source = temp::resolved(Source::open(target.root)?.root());
    let mut run_state =
        RunState::for_current_process(run_id, KIND, target.project.clone(), started);
    state::write_state(files, &run_state).map_err(|e| {
        Failure::new(
            ExitCode::Environment,
            format!("cannot write run state: {e}"),
        )
    })?;
    let work = WorkDir::create(
        provider.as_ref(),
        &state::work_root(&home),
        PROVIDER_TIMEOUT,
        Some(&source),
        files,
        &mut run_state,
        cancel,
    )?;
    let mut env = doctor::env_policy(&target.config.env);
    env.set.extend(clone::tmp_vars(&work.tmp_dir()));
    let spec = Spec {
        argv: argv.iter().map(OsString::from).collect(),
        cwd: target.root.to_path_buf(),
        env,
        timeout: Some(Duration::from_secs(timeout_s.into())),
        output: Output::Capture {
            limit: OUTPUT_LIMIT,
        },
    };
    let ran = runner::run(&spec, cancel);
    let cleanup = work.finish();

    let interrupted = ran.outcome == Outcome::Interrupted || cancel.is_cancelled();
    let (code, report) = judge(argv, ran, timeout_s);
    let code = if interrupted {
        ExitCode::Interrupted
    } else {
        code
    };
    let lines = lines(result.tests.len(), &report, &cleanup);
    Ok(Ran {
        code,
        reason: interrupted.then(|| "interrupted".to_string()),
        report: Some(report),
        cleanup,
        lines,
    })
}

fn judge(argv: Vec<String>, run: Run, timeout_s: u32) -> (ExitCode, RunReport) {
    let mut output = String::from_utf8_lossy(&run.stdout).into_owned();
    output.push('\n');
    output.push_str(&String::from_utf8_lossy(&run.stderr));
    let summary = battery::parse_summary(&output).filter(|_| !run.capture_truncated);
    let mut report = RunReport {
        argv,
        exit: None,
        pass: summary.map_or(0, |s| s.pass),
        fail: summary.map_or(0, |s| s.fail),
        failures: battery::parse_failures(&output),
        reason: None,
    };
    let code = match run.outcome {
        Outcome::Exited { code } => {
            report.exit = Some(code);
            if code != 0 || report.fail > 0 {
                ExitCode::Red
            } else if summary.is_some_and(|s| s.pass == 0 && s.fail == 0) {
                report.reason = Some("0 tests ran".to_string());
                ExitCode::Environment
            } else if summary.is_some() {
                ExitCode::Green
            } else {
                report.reason = Some(format!("cannot read {}", battery::SUMMARY_FORMAT));
                ExitCode::Environment
            }
        }
        Outcome::TimedOut => {
            report.reason = Some(format!("timeout after {timeout_s} s"));
            ExitCode::Red
        }
        Outcome::Interrupted => {
            report.reason = Some("interrupted".to_string());
            ExitCode::Interrupted
        }
        Outcome::SpawnFailed { reason } => {
            report.reason = Some(reason);
            ExitCode::Environment
        }
    };
    (code, report)
}

fn lines(files: usize, report: &RunReport, cleanup: &Cleanup) -> Vec<String> {
    let mut lines = vec![match &report.reason {
        Some(reason) => format!(" run: {files} files, {reason}"),
        None => format!(
            " run: {files} files, {} pass {} fail, exit {}",
            report.pass,
            report.fail,
            report.exit.unwrap_or_default()
        ),
    }];
    for failure in report.failures.iter().take(5) {
        let file = failure.file.as_deref().unwrap_or("?");
        lines.push(format!(" fail: {file} > {}", failure.name));
    }
    if report.failures.len() > 5 {
        lines.push(format!(
            " fail: {} more in the JSON",
            report.failures.len() - 5
        ));
    }
    if let (CleanupStatus::Left | CleanupStatus::Kept, Some(dir)) =
        (&cleanup.status, &cleanup.work_dir)
    {
        lines.push(format!(" work dir left {dir}"));
    }
    lines
        .into_iter()
        .map(|line| line.replace(char::is_control, " "))
        .collect()
}
