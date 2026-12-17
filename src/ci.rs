use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::contract::{ExitCode, Failure};
use crate::runner::{self, Cancel, EnvPolicy, Outcome, Output, Spec};

pub const GH_TIMEOUT: Duration = Duration::from_secs(120);
const GH_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// Most `(fail)` test names kept per run, across its failing steps.
pub const MAX_TESTS: usize = 20;

const RUN_FIELDS: &str = "databaseId,url,status,conclusion,headSha,headBranch,createdAt,startedAt,updatedAt,workflowName";
const BRANCH_RUNS: &str = "20";
const HEAD_RUNS: &str = "100";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct CiResult {
    pub head: String,
    /// Empty on a detached HEAD.
    pub branch: String,
    pub workflows: Vec<Workflow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Workflow {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<Note>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunInfo>,
    pub failing: Vec<Failing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
    pub delta: Delta,
    /// Jobs of a red run that passed; for the summary only.
    #[serde(skip)]
    pub passing_jobs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Note {
    /// No run for the commit executed anything: none exists, typically a push outside the
    /// workflow `paths:`, or all were skipped or neutral.
    NoRunForHead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RunInfo {
    pub id: u64,
    pub url: String,
    pub status: RunStatus,
    pub conclusion: Option<String>,
    pub head_sha: String,
    pub for_head: bool,
    /// `null` when the run commit is not in the local history.
    pub commits_behind: Option<u64>,
    pub created_at: String,
    pub duration_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Failing {
    pub job: String,
    /// Empty when the job failed without a failed step (cancelled, timed out).
    pub step: String,
    pub tests: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Previous {
    pub id: u64,
    pub head_sha: String,
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Delta {
    pub new: Vec<String>,
    pub fixed: Vec<String>,
    pub still: Vec<String>,
}

/// One `gh` invocation; the output is stdout.
pub trait Gh {
    fn call(&self, args: &[&str]) -> Result<Vec<u8>, Failure>;
}

/// The `gh` on PATH, run from the project root because gh resolves the repository from the
/// checkout remotes, which it only reads. Authentication stays with gh: no token passes here.
pub struct SystemGh {
    pub cwd: PathBuf,
    pub cancel: Cancel,
}

/// gh's own environment, not the project's `[env]`: `GH_REPO` would point gh at another
/// repository than the checkout's, and gh must never prompt nor colour its output.
fn gh_env() -> EnvPolicy {
    EnvPolicy {
        inherit: true,
        purge_prefixes: Vec::new(),
        purge_exact: vec!["GH_REPO".to_string()],
        set: vec![
            ("GH_PROMPT_DISABLED".into(), "1".into()),
            ("NO_COLOR".into(), "1".into()),
        ],
    }
}

impl Gh for SystemGh {
    fn call(&self, args: &[&str]) -> Result<Vec<u8>, Failure> {
        let argv = std::iter::once("gh")
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        let spec = Spec {
            argv,
            cwd: self.cwd.clone(),
            env: gh_env(),
            timeout: Some(GH_TIMEOUT),
            output: Output::Capture {
                limit: GH_OUTPUT_LIMIT,
            },
        };
        let run = runner::run(&spec, &self.cancel);
        let failed = |detail: String| {
            Failure::new(
                ExitCode::Environment,
                format!("gh {}: {detail}", args.join(" ")),
            )
        };
        match run.outcome {
            Outcome::Exited { code: 0 } if run.capture_truncated => {
                Err(failed(format!("output exceeds {GH_OUTPUT_LIMIT} bytes")))
            }
            Outcome::Exited { code: 0 } => Ok(run.stdout),
            Outcome::Exited { code } => {
                let stderr = String::from_utf8_lossy(&run.stderr);
                let first = stderr
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("");
                Err(failed(format!("exit {code}: {first}")))
            }
            Outcome::TimedOut => Err(failed(format!("timed out after {GH_TIMEOUT:?}"))),
            Outcome::Interrupted => Err(Failure::new(ExitCode::Interrupted, "interrupted")),
            Outcome::SpawnFailed { reason } => Err(failed(reason)),
        }
    }
}

pub struct Query {
    /// 40-hex commit name.
    pub head: String,
    /// Whether `head` is the checked-out commit: only then does the branch's last run stand
    /// in, as context, for a workflow that has no run for it.
    pub is_checkout_head: bool,
    pub branch: Option<String>,
    /// Empty: every workflow with a run for `head`.
    pub workflows: Vec<String>,
    pub ignore: Vec<String>,
}

pub struct Wait {
    pub timeout: Duration,
    pub interval: Duration,
    /// How long a workflow without a run for `head` is polled for one, within `timeout`.
    pub grace: Duration,
}

pub struct Report {
    pub result: CiResult,
    pub code: ExitCode,
    /// Why there is nothing to read although runs exist.
    pub reason: Option<&'static str>,
    pub warnings: Vec<String>,
    pending: bool,
    missing: bool,
}

/// `behind` counts the commits from a run commit to `head`, or says why it cannot. The exit
/// code follows the runs of `head` only; a branch run shown in their place never sets it.
pub fn status(
    query: &Query,
    gh: &dyn Gh,
    behind: &dyn Fn(&str) -> Result<u64, String>,
    wait: Option<&Wait>,
    cancel: &Cancel,
) -> Result<Report, Failure> {
    gh.call(&["auth", "status"])?;
    let started = Instant::now();
    loop {
        let mut report = collect(query, gh, behind)?;
        let Some(wait) = wait else {
            return Ok(report);
        };
        let elapsed = started.elapsed();
        let awaiting_a_run = report.missing && elapsed < wait.grace;
        if !report.pending && !awaiting_a_run {
            return Ok(report);
        }
        if elapsed >= wait.timeout {
            if report.pending {
                report.warnings.push(format!(
                    "still running after --timeout {} min",
                    wait.timeout.as_secs() / 60
                ));
            }
            return Ok(report);
        }
        pause(wait.interval, cancel)?;
    }
}

fn pause(interval: Duration, cancel: &Cancel) -> Result<(), Failure> {
    let until = Instant::now() + interval;
    loop {
        if cancel.is_cancelled() {
            return Err(Failure::new(
                ExitCode::Interrupted,
                "interrupted while waiting for CI",
            ));
        }
        let now = Instant::now();
        if now >= until {
            return Ok(());
        }
        thread::sleep((until - now).min(Duration::from_millis(100)));
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRun {
    database_id: u64,
    #[serde(default)]
    url: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    head_sha: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    started_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    workflow_name: String,
}

impl GhRun {
    fn completed(&self) -> bool {
        self.status == "completed"
    }

    fn conclusion(&self) -> Option<String> {
        self.conclusion.clone().filter(|c| !c.is_empty())
    }

    fn red(&self) -> bool {
        self.completed() && !is_green(self.conclusion.as_deref())
    }
}

fn is_green(conclusion: Option<&str>) -> bool {
    matches!(conclusion, Some("success" | "skipped" | "neutral"))
}

/// Green for a job, but no proof that a run executed anything.
fn is_inert(conclusion: Option<&str>) -> bool {
    matches!(conclusion, Some("skipped" | "neutral"))
}

#[derive(Debug, Deserialize)]
struct GhJobs {
    jobs: Vec<GhJob>,
}

#[derive(Debug, Deserialize)]
struct GhJob {
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    steps: Vec<GhStep>,
}

#[derive(Debug, Deserialize)]
struct GhStep {
    name: String,
    #[serde(default)]
    conclusion: Option<String>,
}

fn red_conclusion(conclusion: Option<&str>) -> bool {
    matches!(
        conclusion,
        Some("failure" | "timed_out" | "cancelled" | "startup_failure" | "action_required")
    )
}

fn json<T: for<'de> Deserialize<'de>>(gh: &dyn Gh, args: &[&str]) -> Result<T, Failure> {
    let out = gh.call(args)?;
    serde_json::from_slice(&out).map_err(|e| {
        Failure::new(
            ExitCode::Environment,
            format!("gh {}: unexpected JSON: {e}", args.join(" ")),
        )
    })
}

fn collect(
    query: &Query,
    gh: &dyn Gh,
    behind: &dyn Fn(&str) -> Result<u64, String>,
) -> Result<Report, Failure> {
    let ignored = |name: &str| query.ignore.iter().any(|i| i == name);
    let mut warnings = Vec::new();
    let mut targets: Vec<(String, Vec<GhRun>)> = Vec::new();
    if query.workflows.is_empty() {
        warnings.push(format!(
            "no workflows listed in [ci]: only workflows with a run for {} are shown",
            short(&query.head)
        ));
        let runs: Vec<GhRun> = json(
            gh,
            &[
                "run",
                "list",
                "--commit",
                &query.head,
                "--limit",
                HEAD_RUNS,
                "--json",
                RUN_FIELDS,
            ],
        )?;
        for run in runs {
            if ignored(&run.workflow_name) {
                continue;
            }
            match targets.iter_mut().find(|(n, _)| *n == run.workflow_name) {
                Some((_, list)) => list.push(run),
                None => targets.push((run.workflow_name.clone(), vec![run])),
            }
        }
    } else {
        for name in query.workflows.iter().filter(|n| !ignored(n)) {
            let runs = json(
                gh,
                &[
                    "run",
                    "list",
                    "--workflow",
                    name,
                    "--commit",
                    &query.head,
                    "--limit",
                    BRANCH_RUNS,
                    "--json",
                    RUN_FIELDS,
                ],
            )?;
            targets.push((name.clone(), runs));
        }
    }

    let mut runs = targets.iter().flat_map(|(_, runs)| runs).peekable();
    let only_skipped = runs.peek().is_some() && runs.all(|r| is_inert(r.conclusion.as_deref()));
    let mut workflows = Vec::new();
    for (name, for_head) in targets {
        workflows.push(workflow(query, gh, behind, name, for_head, &mut warnings)?);
    }
    let head_runs: Vec<&RunInfo> = workflows
        .iter()
        .filter_map(|w| w.run.as_ref())
        .filter(|r| r.for_head && !is_inert(r.conclusion.as_deref()))
        .collect();
    let missing = workflows.is_empty() || head_runs.len() < workflows.len();
    let pending = head_runs.iter().any(|r| r.status != RunStatus::Completed);
    let code = if head_runs.is_empty() {
        ExitCode::NothingToRead
    } else if head_runs
        .iter()
        .any(|r| r.status == RunStatus::Completed && !is_green(r.conclusion.as_deref()))
    {
        ExitCode::Red
    } else if pending {
        ExitCode::Busy
    } else {
        ExitCode::Green
    };
    Ok(Report {
        result: CiResult {
            head: query.head.clone(),
            branch: query.branch.clone().unwrap_or_default(),
            workflows,
        },
        code,
        reason: only_skipped.then_some("only skipped runs"),
        warnings,
        pending,
        missing,
    })
}

fn workflow(
    query: &Query,
    gh: &dyn Gh,
    behind: &dyn Fn(&str) -> Result<u64, String>,
    name: String,
    for_head: Vec<GhRun>,
    warnings: &mut Vec<String>,
) -> Result<Workflow, Failure> {
    let branch_runs: Vec<GhRun> = match &query.branch {
        Some(branch) => json(
            gh,
            &[
                "run",
                "list",
                "--workflow",
                &name,
                "--branch",
                branch,
                "--limit",
                BRANCH_RUNS,
                "--json",
                RUN_FIELDS,
            ],
        )?,
        None => Vec::new(),
    };
    let retained = for_head
        .iter()
        .position(|r| !is_inert(r.conclusion.as_deref()))
        .unwrap_or(0);
    let (run, note) = match for_head.into_iter().nth(retained) {
        Some(run) => {
            let note = is_inert(run.conclusion.as_deref()).then_some(Note::NoRunForHead);
            (Some(run), note)
        }
        None if query.is_checkout_head => (branch_runs.first().cloned(), Some(Note::NoRunForHead)),
        None => {
            warnings.push(format!(
                "{name}: no run for {}; --sha is not HEAD, so no branch run stands in",
                short(&query.head)
            ));
            (None, Some(Note::NoRunForHead))
        }
    };
    let mut out = Workflow {
        name,
        note,
        run: None,
        failing: Vec::new(),
        previous: None,
        delta: Delta::default(),
        passing_jobs: Vec::new(),
    };
    let Some(run) = run else {
        return Ok(out);
    };

    let for_head = run.head_sha.eq_ignore_ascii_case(&query.head);
    let commits_behind = if for_head {
        Some(0)
    } else {
        match behind(&run.head_sha) {
            Ok(count) => Some(count),
            Err(reason) => {
                warnings.push(format!("{}: commits behind unknown: {reason}", out.name));
                None
            }
        }
    };
    out.run = Some(RunInfo {
        id: run.database_id,
        url: run.url.clone(),
        status: match run.status.as_str() {
            "completed" => RunStatus::Completed,
            "in_progress" => RunStatus::InProgress,
            _ => RunStatus::Queued,
        },
        conclusion: run.conclusion(),
        head_sha: run.head_sha.clone(),
        for_head,
        commits_behind,
        created_at: run.created_at.clone(),
        duration_s: duration(&run),
    });

    let current = if run.red() {
        let details = details(gh, run.database_id, &out.name, warnings)?;
        if details.unlisted > 0 {
            warnings.push(format!(
                "{}: {} more (fail) lines in run {} not listed",
                out.name, details.unlisted, run.database_id
            ));
        }
        out.failing = details.failing;
        out.passing_jobs = details.passing_jobs;
        details.tests
    } else if run.completed() && run.conclusion.as_deref() == Some("success") {
        Some(BTreeSet::new())
    } else {
        None
    };

    // A cancelled or skipped run says nothing about which tests failed before.
    let previous = branch_runs.iter().find(|p| {
        p.database_id != run.database_id
            && p.completed()
            && matches!(p.conclusion.as_deref(), Some("success" | "failure"))
            && p.created_at < run.created_at
    });
    if let Some(previous) = previous {
        out.previous = Some(Previous {
            id: previous.database_id,
            head_sha: previous.head_sha.clone(),
            conclusion: previous.conclusion(),
        });
        if run.completed() {
            let before = if previous.red() {
                details(gh, previous.database_id, &out.name, warnings)?.tests
            } else {
                Some(BTreeSet::new())
            };
            match (before, current) {
                (Some(before), Some(now)) => out.delta = delta(&before, &now),
                _ => warnings.push(format!(
                    "{}: no delta against run {}: a failed step on one side has no (fail) line, or its log is unavailable",
                    out.name, previous.database_id
                )),
            }
        }
    }
    Ok(out)
}

struct Details {
    failing: Vec<Failing>,
    passing_jobs: Vec<String>,
    /// Every failed test of the run; `None` when its log is unreadable, no failed step is
    /// listed, or a failed step shows no `(fail)` line, so that the run's failures are not
    /// known in full.
    tests: Option<BTreeSet<String>>,
    /// `(fail)` lines beyond the `MAX_TESTS` listed in `failing`.
    unlisted: usize,
}

/// Failing jobs and steps of run `id`, with the `(fail)` lines of its failed-step log.
fn details(
    gh: &dyn Gh,
    id: u64,
    workflow: &str,
    warnings: &mut Vec<String>,
) -> Result<Details, Failure> {
    let jobs: GhJobs = json(gh, &["run", "view", &id.to_string(), "--json", "jobs"])?;
    let mut out = Details {
        failing: Vec::new(),
        passing_jobs: Vec::new(),
        tests: None,
        unlisted: 0,
    };
    for job in &jobs.jobs {
        if !red_conclusion(job.conclusion.as_deref()) {
            if is_green(job.conclusion.as_deref()) {
                out.passing_jobs.push(job.name.clone());
            }
            continue;
        }
        let red_steps: Vec<&GhStep> = job
            .steps
            .iter()
            .filter(|s| red_conclusion(s.conclusion.as_deref()))
            .collect();
        if red_steps.is_empty() {
            out.failing.push(Failing {
                job: job.name.clone(),
                step: String::new(),
                tests: Vec::new(),
            });
        }
        for step in red_steps {
            out.failing.push(Failing {
                job: job.name.clone(),
                step: step.name.clone(),
                tests: Vec::new(),
            });
        }
    }
    let Some(lines) = failed_log(gh, id, workflow, warnings)? else {
        return Ok(out);
    };
    let listed = out.failing.len();
    let mut covered = vec![false; listed];
    let mut tests = BTreeSet::new();
    let mut kept = 0;
    for (job, step, test) in &lines {
        // gh labels a step `UNKNOWN STEP` when it cannot match the log to a step; the line
        // then belongs to the job's failed step only if the job has a single one.
        let of_job: Vec<usize> = (0..listed)
            .filter(|&i| out.failing[i].job == *job)
            .collect();
        let index = match out
            .failing
            .iter()
            .position(|f| f.job == *job && f.step == *step)
        {
            Some(i) => i,
            None if of_job.len() == 1 => of_job[0],
            None => {
                out.failing.push(Failing {
                    job: job.clone(),
                    step: step.clone(),
                    tests: Vec::new(),
                });
                out.failing.len() - 1
            }
        };
        if let Some(seen) = covered.get_mut(index) {
            *seen = true;
        }
        tests.insert(test.clone());
        if kept < MAX_TESTS {
            out.failing[index].tests.push(test.clone());
            kept += 1;
        } else {
            out.unlisted += 1;
        }
    }
    out.tests = (listed > 0 && covered.iter().all(|&c| c)).then_some(tests);
    Ok(out)
}

/// `(fail)` lines of the failed steps of run `id`; `None`, with a warning, when the log
/// cannot be read (expired or too large), so the run still reports its failing steps.
fn failed_log(
    gh: &dyn Gh,
    id: u64,
    workflow: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<Vec<FailLine>>, Failure> {
    match gh.call(&["run", "view", &id.to_string(), "--log-failed"]) {
        Ok(log) => Ok(Some(fail_lines(&String::from_utf8_lossy(&log)))),
        Err(f) if f.code == ExitCode::Interrupted => Err(f),
        Err(f) => {
            warnings.push(format!(
                "{workflow}: failed-step log of run {id} unavailable: {}",
                f.reason
            ));
            Ok(None)
        }
    }
}

fn delta(before: &BTreeSet<String>, now: &BTreeSet<String>) -> Delta {
    Delta {
        new: now.difference(before).cloned().collect(),
        fixed: before.difference(now).cloned().collect(),
        still: now.intersection(before).cloned().collect(),
    }
}

/// `(job, step, test)`.
pub type FailLine = (String, String, String);

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("ANSI pattern"));
/// The marker counts only where bun prints it, right after the step timestamp (and the BOM
/// that opens each job log): a test's own output may echo `(fail)` anywhere else.
static FAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\x{FEFF}?\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z \(fail\) (.+?)(?: \[[0-9.]+m?s\])?\s*$",
    )
    .expect("bun fail pattern")
});

/// `(job, step, test)` of every bun `(fail)` line of a `gh run view --log-failed` output,
/// whose lines are `job<TAB>step<TAB>timestamp text`. bun repeats failures in its final
/// recap, so a test is kept once per step. A `(fail)` line names a test, never its file.
pub fn fail_lines(log: &str) -> Vec<FailLine> {
    let mut seen = BTreeSet::new();
    log.lines()
        .filter_map(|line| {
            let mut cols = line.splitn(3, '\t');
            let (job, step, text) = (cols.next()?, cols.next()?, cols.next()?);
            let text = ANSI.replace_all(text, "");
            let test = FAIL.captures(&text)?[1].trim().to_string();
            Some((job.to_string(), step.to_string(), test))
        })
        .filter(|entry| seen.insert(entry.clone()))
        .collect()
}

fn duration(run: &GhRun) -> Option<u64> {
    if !run.completed() {
        return None;
    }
    let start = if run.started_at.is_empty() {
        &run.created_at
    } else {
        &run.started_at
    };
    let seconds = epoch_seconds(&run.updated_at)? - epoch_seconds(start)?;
    u64::try_from(seconds).ok()
}

/// Seconds since the Unix epoch of a `YYYY-MM-DDTHH:MM:SSZ` timestamp.
fn epoch_seconds(text: &str) -> Option<i64> {
    let field = |from: usize, to: usize| -> Option<i64> { text.get(from..to)?.parse().ok() };
    let (year, month, day) = (field(0, 4)?, field(5, 7)?, field(8, 10)?);
    let (hour, minute, second) = (field(11, 13)?, field(14, 16)?, field(17, 19)?);
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn clock(seconds: u64) -> String {
    format!("{}m{:02}s", seconds / 60, seconds % 60)
}

pub fn summary(report: &Report) -> Vec<String> {
    let result = &report.result;
    let verdict = match report.code {
        ExitCode::Green => "GREEN",
        ExitCode::Red => "RED",
        ExitCode::Busy => "PENDING",
        _ => "NO RUN",
    };
    let branch = if result.branch.is_empty() {
        "detached"
    } else {
        &result.branch
    };
    let reason = report
        .reason
        .map_or(String::new(), |why| format!("  {why}"));
    let mut lines = vec![format!(
        "dokimasia ci status  HEAD {} ({branch})  {verdict}{reason}",
        short(&result.head)
    )];
    for w in &result.workflows {
        let Some(run) = &w.run else {
            lines.push(format!(" {}  no run for {}", w.name, short(&result.head)));
            continue;
        };
        let state = match run.status {
            RunStatus::Completed => format!(
                "completed {}",
                run.conclusion.as_deref().unwrap_or("unknown")
            ),
            RunStatus::InProgress => "in_progress".to_string(),
            RunStatus::Queued => "queued".to_string(),
        };
        let place = if run.for_head && w.note.is_some() {
            "for HEAD, no-run-for-head".to_string()
        } else if run.for_head {
            "for HEAD".to_string()
        } else {
            let behind = run
                .commits_behind
                .map_or("? commits".to_string(), |n| format!("{n} commits"));
            format!("{} {behind} behind, no-run-for-head", short(&run.head_sha))
        };
        lines.push(format!(
            " {}  run {}  {state}  {}  {place}",
            w.name,
            run.id,
            run.duration_s.map_or("-".to_string(), clock)
        ));
        for failing in &w.failing {
            let head = if failing.step.is_empty() {
                failing.job.clone()
            } else {
                format!("{} > {}", failing.job, failing.step)
            };
            lines.push(format!("   {head}   {} tests", failing.tests.len()));
            for test in &failing.tests {
                let tag = if w.delta.still.contains(test) {
                    "STILL "
                } else if w.delta.new.contains(test) {
                    "NEW   "
                } else {
                    ""
                };
                lines.push(format!("     {tag}(fail) {test}"));
            }
        }
        if !w.passing_jobs.is_empty() {
            let passing: Vec<String> = w.passing_jobs.iter().map(|j| format!("{j} pass")).collect();
            lines.push(format!("   {}", passing.join(" | ")));
        }
        if let Some(previous) = &w.previous {
            lines.push(format!(
                "   previous run {} ({}) {} : {} still, {} new, {} fixed",
                previous.id,
                short(&previous.head_sha),
                previous.conclusion.as_deref().unwrap_or("unknown"),
                w.delta.still.len(),
                w.delta.new.len(),
                w.delta.fixed.len()
            ));
        }
    }
    for warning in &report.warnings {
        lines.push(format!(" warning: {warning}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_lines_keep_job_step_and_test_without_timing_colour_or_repeat() {
        let log = "build\tBun tests\t2026-12-10T15:00:00.1Z (pass) a > ok [1.00ms]\n\
                   build\tBun tests\t2026-12-10T15:00:01.1Z \u{1b}[31m(fail)\u{1b}[0m a > breaks [12.50ms]\n\
                   build\tBun tests\t2026-12-10T15:00:02.1Z (fail) b > times out [5.00s]\n\
                   build\tBun tests\t2026-12-10T15:00:03.1Z (fail) a > breaks [12.50ms]\n\
                   no tabs here (fail) ignored\n";
        assert_eq!(
            fail_lines(log),
            [
                ("build".into(), "Bun tests".into(), "a > breaks".into()),
                ("build".into(), "Bun tests".into(), "b > times out".into()),
            ]
        );
    }

    /// Answers each exact argv from a fixed list.
    struct Canned(Vec<(String, String)>);

    impl Gh for Canned {
        fn call(&self, args: &[&str]) -> Result<Vec<u8>, Failure> {
            let key = args.join(" ");
            self.0
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, out)| out.clone().into_bytes())
                .ok_or_else(|| Failure::new(ExitCode::Environment, key))
        }
    }

    #[test]
    fn commits_behind_failure_keeps_the_git_reason() {
        let head = "a".repeat(40);
        let old = "b".repeat(40);
        let branch_run = format!(
            r#"[{{"databaseId":1,"status":"completed","conclusion":"success","headSha":"{old}","createdAt":"2030-01-01T00:00:00Z"}}]"#
        );
        let gh = Canned(vec![
            ("auth status".into(), String::new()),
            (
                format!("run list --workflow build --commit {head} --limit 20 --json {RUN_FIELDS}"),
                "[]".into(),
            ),
            (
                format!("run list --workflow build --branch main --limit 20 --json {RUN_FIELDS}"),
                branch_run,
            ),
        ]);
        let query = Query {
            head,
            is_checkout_head: true,
            branch: Some("main".into()),
            workflows: vec!["build".into()],
            ignore: vec![],
        };
        let behind = |_: &str| Err("git rev-list --count: boom".to_string());
        let report = status(&query, &gh, &behind, None, &Cancel::new()).unwrap();
        assert!(
            report.warnings.iter().any(|w| w.contains("boom")),
            "{:?}",
            report.warnings
        );
        let run = report.result.workflows[0].run.as_ref().unwrap();
        assert_eq!(run.commits_behind, None);
    }

    #[test]
    fn fail_marker_counts_only_right_after_the_timestamp() {
        let log = "build\tunit\t2030-01-01T15:00:00.1Z echo 'got (fail) here'\n\
                   build\tunit\t2030-01-01T15:00:00.2Z echo 2030-01-01T15:00:00.3Z (fail) b > echoed\n\
                   build\tunit\t\u{feff}2030-01-01T15:00:01.1Z (fail) a > counts [1.00ms]\n";
        assert_eq!(
            fail_lines(log),
            [("build".into(), "unit".into(), "a > counts".into())]
        );
    }

    #[test]
    fn delta_splits_new_fixed_and_still() {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        let d = delta(&set(&["b", "c"]), &set(&["a", "b"]));
        assert_eq!(d.new, ["a"]);
        assert_eq!(d.fixed, ["c"]);
        assert_eq!(d.still, ["b"]);
    }

    #[test]
    fn epoch_seconds_reads_utc_timestamps() {
        assert_eq!(epoch_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_seconds("2026-12-10T15:00:00Z"), Some(1_796_914_800));
        assert_eq!(epoch_seconds("2024-03-01T00:00:00Z"), Some(1_709_251_200));
        assert_eq!(epoch_seconds("not a date"), None);
    }

    #[test]
    fn red_and_green_conclusions() {
        assert!(is_green(Some("success")));
        assert!(!is_green(Some("failure")));
        assert!(!is_green(None));
        assert!(red_conclusion(Some("timed_out")));
        assert!(!red_conclusion(Some("skipped")));
    }
}
