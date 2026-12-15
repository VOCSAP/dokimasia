//! One observation per red test of a run: what triage starts from. Everything kept from a run
//! was written by project code, so it is data: never a command, never a path to follow.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::replay::{self, Status, Verdict};
use crate::runner::{Outcome, Run};
use crate::{battery, bun_log};

pub mod process;
pub mod runs;

static ERRORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\d+ errors?$").unwrap());

/// The cap of the replay producer.
pub const ERROR_LINES: usize = bun_log::ERROR_LINES;
pub const ERROR_BYTES: usize = 1024;
pub const NAME_BYTES: usize = 8 * 1024;
pub const TEST_LIMIT: usize = 1000;

/// A step of the gate; its position tells apart two steps under one name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateStep {
    pub index: usize,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Producer {
    BunLog,
    CiReplay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Log {
    pub path: PathBuf,
    /// The log of a whole leaf, not of this test alone.
    pub shared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedTest {
    pub step: GateStep,
    /// The replay leaf that ran it.
    pub leaf: Option<String>,
    /// Project-relative with `/`, `None` when the run does not prove it.
    pub file: Option<String>,
    /// Exact, unless longer than [`NAME_BYTES`], or read from a reporter that wrote it on
    /// several lines.
    pub name: String,
    /// From 1, among the red tests of this step under the same leaf, file and name.
    pub occurrence: u32,
    /// The name is whole, on one line, and no other test the run shows bears this leaf, file
    /// and name: it can be rerun by name.
    pub unique: bool,
    pub timed_out: bool,
    pub duration_ms: Option<u64>,
    /// At most [`ERROR_LINES`] lines and [`ERROR_BYTES`] bytes, without control characters.
    pub error_lines: Vec<String>,
    pub error_truncated: bool,
    pub logs: Vec<Log>,
    pub producer: Producer,
}

/// Why the red tests of a collection may not be all there was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gap {
    /// Part of the output was dropped.
    Truncated,
    /// The run timed out, was interrupted or did not start.
    NotExited,
    NoSummary,
    NoTests,
    ErrorOutsideTest,
    /// The summary counts another number of failures than the run names.
    CountMismatch {
        counted: u32,
        named: usize,
    },
    /// The exit code and the summary disagree.
    ExitContradiction {
        code: i32,
    },
    /// The replay document does not cover its whole run.
    Incomplete,
    /// A leaf that was cut before its end.
    CutLeaf {
        leaf: String,
    },
    /// A red that no red leaf accounts for: of the node `node`, or of the verdict.
    UnexplainedRed {
        node: Option<String>,
    },
    /// A red leaf that names no test.
    UnnamedRed {
        leaf: String,
    },
    /// Only the first [`TEST_LIMIT`] are kept.
    TooManyTests {
        total: usize,
    },
    /// A name cut to [`NAME_BYTES`]: it cannot be matched.
    NameTooLong,
    /// An excerpt could not be written.
    UnwrittenLog,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Collection {
    pub tests: Vec<RedTest>,
    pub gaps: Vec<Gap>,
}

impl Collection {
    pub fn is_complete(&self) -> bool {
        self.gaps.is_empty()
    }
}

/// The red tests of a `bun test` run, read from its stderr, where the reporter writes: what a
/// test prints on stdout is never a result. `step_cwd` is the project-relative folder the step
/// ran in. With `excerpts`, each test gets there the part of the reporter printed for it.
pub fn from_bun_run(
    step: &GateStep,
    step_cwd: &str,
    run: &Run,
    excerpts: Option<&Path>,
) -> Collection {
    let report = String::from_utf8_lossy(&run.stderr);
    let lines = bun_log::lines(&report);
    let entries = bun_log::entries(&lines);
    let mut red: Vec<&bun_log::Entry> = entries.iter().filter(|e| !e.passed).collect();
    let mut gaps = run_gaps(run, &report, red.len());
    cap(&mut red, &mut gaps);

    let mut borne: HashMap<(&Option<String>, &str), u32> = HashMap::new();
    for entry in &entries {
        *borne.entry((&entry.file, &entry.name)).or_default() += 1;
    }
    let mut occurrences: HashMap<(&Option<String>, &str), u32> = HashMap::new();
    let mut tests = Vec::new();
    for (at, entry) in red.into_iter().enumerate() {
        let identity = (&entry.file, entry.name.as_str());
        let occurrence = occurrences.entry(identity).or_default();
        *occurrence += 1;
        let (name, matchable) = capped(&entry.name, &mut gaps);
        // A name that goes on to the next line leaves no duration on its first one.
        let unique = matchable && entry.duration_ms.is_some() && borne[&identity] == 1;
        // The note first: it is the error of a test that timed out, and the bounds keep it.
        let error = entry.timed_out.iter().chain(&entry.error);
        let (error_lines, error_truncated) = bounded(error, entry.error_cut);
        let mut logs = Vec::new();
        if let Some(folder) = excerpts {
            let path = folder.join(format!("red-{}-{at}.log", step.index));
            match write_new(&path, &lines[entry.block.clone()]) {
                Ok(()) => logs.push(Log {
                    path,
                    shared: false,
                }),
                Err(_) => add(&mut gaps, Gap::UnwrittenLog),
            }
        }
        tests.push(RedTest {
            step: step.clone(),
            leaf: None,
            file: entry
                .file
                .as_deref()
                .and_then(|path| project_file(step_cwd, path)),
            name,
            occurrence: *occurrence,
            unique,
            timed_out: entry.timed_out.is_some(),
            duration_ms: entry.duration_ms,
            error_lines,
            error_truncated,
            logs,
            producer: Producer::BunLog,
        });
    }
    Collection { tests, gaps }
}

/// The red tests of a replay document. `leaf_logs` are the logs the gate kept for each leaf.
pub fn from_document(
    step: &GateStep,
    document: &replay::Document,
    leaf_logs: &BTreeMap<String, Vec<PathBuf>>,
) -> Collection {
    let mut gaps = Vec::new();
    if !document.complete || document.verdict == Verdict::Interrupted {
        gaps.push(Gap::Incomplete);
    }
    for leaf in document.leaves() {
        if matches!(leaf.status, Status::Timeout | Status::Interrupted) {
            gaps.push(Gap::CutLeaf {
                leaf: leaf.id.clone(),
            });
        }
        if leaf.status.is_red() && !document.failures.iter().any(|f| f.step == leaf.id) {
            gaps.push(Gap::UnnamedRed {
                leaf: leaf.id.clone(),
            });
        }
    }
    let before = gaps.len();
    if !red_below(&document.steps, &mut gaps)
        && document.verdict == Verdict::Fail
        && gaps.len() == before
    {
        gaps.push(Gap::UnexplainedRed { node: None });
    }
    let mut red: Vec<&replay::Failure> = document.failures.iter().collect();
    cap(&mut red, &mut gaps);

    let identity = |f: &replay::Failure| (f.step.clone(), f.file.clone(), f.name.clone());
    let mut borne = HashMap::new();
    for failure in &document.failures {
        *borne.entry(identity(failure)).or_insert(0u32) += 1;
    }
    let mut occurrences = HashMap::new();
    let mut tests = Vec::new();
    for failure in red {
        let identity = identity(failure);
        let unique = borne[&identity] == 1;
        let occurrence = occurrences.entry(identity).or_insert(0u32);
        *occurrence += 1;
        let (name, matchable) = capped(&failure.name, &mut gaps);
        let (error_lines, error_truncated) = bounded(&failure.error_lines, false);
        let logs = leaf_logs.get(&failure.step).into_iter().flatten();
        tests.push(RedTest {
            step: step.clone(),
            leaf: Some(failure.step.clone()),
            file: failure.file.clone(),
            name,
            occurrence: *occurrence,
            unique: unique && matchable,
            timed_out: false,
            duration_ms: None,
            error_lines,
            error_truncated,
            logs: logs
                .map(|path| Log {
                    path: path.clone(),
                    shared: true,
                })
                .collect(),
            producer: Producer::CiReplay,
        });
    }
    Collection { tests, gaps }
}

/// Whether a leaf among `nodes` or below them is red; a red node with none below is a gap.
fn red_below(nodes: &[replay::Node], gaps: &mut Vec<Gap>) -> bool {
    let mut any = false;
    for node in nodes {
        any |= if node.substeps.is_empty() {
            node.status.is_red()
        } else {
            let below = red_below(&node.substeps, gaps);
            if node.status.is_red() && !below {
                gaps.push(Gap::UnexplainedRed {
                    node: Some(node.id.clone()),
                });
            }
            below
        };
    }
    any
}

/// What a `bun test` run leaves unsaid about its failures.
fn run_gaps(run: &Run, report: &str, named: usize) -> Vec<Gap> {
    let mut gaps = Vec::new();
    let code = match run.outcome {
        Outcome::Exited { code } => Some(code),
        _ => None,
    };
    if code.is_none() {
        gaps.push(Gap::NotExited);
    }
    if run.capture_truncated {
        gaps.push(Gap::Truncated);
    }
    let Some(summary) = battery::parse_summary(report) else {
        gaps.push(Gap::NoSummary);
        return gaps;
    };
    if summary.pass == 0 && summary.fail == 0 {
        gaps.push(Gap::NoTests);
    }
    if report
        .lines()
        .any(|line| ERRORS.is_match(bun_log::uncoloured(line).trim_end()))
    {
        gaps.push(Gap::ErrorOutsideTest);
    }
    if summary.fail as usize != named {
        gaps.push(Gap::CountMismatch {
            counted: summary.fail,
            named,
        });
    }
    if let Some(code) = code.filter(|&code| (code == 0) != (summary.fail == 0)) {
        gaps.push(Gap::ExitContradiction { code });
    }
    gaps
}

fn add(gaps: &mut Vec<Gap>, gap: Gap) {
    if !gaps.contains(&gap) {
        gaps.push(gap);
    }
}

fn cap<T>(red: &mut Vec<T>, gaps: &mut Vec<Gap>) {
    if red.len() > TEST_LIMIT {
        gaps.push(Gap::TooManyTests { total: red.len() });
        red.truncate(TEST_LIMIT);
    }
}

/// The name, and whether a rerun can match it: whole and on one line.
fn capped(name: &str, gaps: &mut Vec<Gap>) -> (String, bool) {
    let end = name.floor_char_boundary(NAME_BYTES);
    let whole = end == name.len();
    if !whole {
        add(gaps, Gap::NameTooLong);
    }
    let matchable = whole && !name.contains(['\n', '\r']);
    (name[..end].to_string(), matchable)
}

/// The first lines of an error within both bounds, and whether anything was left out.
fn bounded<'a>(lines: impl IntoIterator<Item = &'a String>, cut: bool) -> (Vec<String>, bool) {
    let mut kept = Vec::new();
    let mut room = ERROR_BYTES;
    for line in lines {
        let mut line: String = bun_log::uncoloured(line)
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if line.trim().is_empty() {
            continue;
        }
        if kept.len() == ERROR_LINES || room == 0 {
            return (kept, true);
        }
        let end = line.floor_char_boundary(room);
        let whole = end == line.len();
        line.truncate(end);
        room = if whole { room - end } else { 0 };
        if !line.is_empty() {
            kept.push(line);
        }
        if !whole {
            return (kept, true);
        }
    }
    (kept, cut)
}

/// A reporter path, relative to the folder the step ran in, as a path of the project.
fn project_file(step_cwd: &str, path: &str) -> Option<String> {
    if !replay::is_project_path(path) {
        return None;
    }
    let mut parts: Vec<String> = Path::new(step_cwd)
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts.push(path.to_string());
    Some(parts.join("/"))
}

/// Refuses whatever already is at `path`, a link included.
fn write_new(path: &Path, lines: &[String]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    for line in lines {
        writeln!(file, "{line}")?;
    }
    Ok(())
}
