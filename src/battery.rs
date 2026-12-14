//! A mutant battery: reading it, splicing a mutant into a file, and judging a test run.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::clone;
use crate::contract::{ExitCode, Failure};
use crate::runner::Outcome;

pub const DEFAULT_SEPARATOR: &str = "=>";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub id: String,
    /// Relative to the project root.
    pub file: String,
    pub anchor: String,
    pub replacement: String,
}

fn usage(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Usage, reason)
}

/// A battery file: a JSON array of `{ id, file, anchor, replacement }`.
pub fn parse_file(bytes: &[u8]) -> Result<Vec<Spec>, Failure> {
    serde_json::from_slice(bytes).map_err(|e| usage(format!("not a mutant battery: {e}")))
}

/// `<file>:<anchor><sep><replacement>`, cut at the first `:` then at the separator.
pub fn parse_inline(text: &str, sep: &str, id: String) -> Result<Spec, Failure> {
    let refused = |why: String| usage(format!("--mutant {text:?}: {why}"));
    if sep.is_empty() {
        return Err(usage("--sep: empty"));
    }
    let (file, change) = text
        .split_once(':')
        .ok_or_else(|| refused("expected <file>:<anchor>".to_string()))?;
    let (anchor, replacement) = match change.matches(sep).count() {
        1 => change.split_once(sep).unwrap_or_default(),
        found => {
            return Err(refused(format!(
                "the separator {sep:?} must appear exactly once, found {found} times; see --sep"
            )));
        }
    };
    Ok(Spec {
        id,
        file: file.to_string(),
        anchor: anchor.to_string(),
        replacement: replacement.to_string(),
    })
}

/// `reuse_dirs` are relative to the project, `/`-separated: a mutant there would outlive it.
pub fn validate(specs: &[Spec], reuse_dirs: &[String]) -> Result<(), Failure> {
    if specs.is_empty() {
        return Err(usage("no mutant: give --mutants or --mutant"));
    }
    let mut ids = HashSet::new();
    for spec in specs {
        let refused = |why: &str| usage(format!("mutant {:?}: {why}", spec.id));
        if spec.id.trim().is_empty() || spec.id.chars().any(char::is_control) {
            return Err(refused("an id is a non-empty line of text"));
        }
        if !ids.insert(&spec.id) {
            return Err(refused("id used twice"));
        }
        if spec.file.chars().any(char::is_control) {
            return Err(refused("a file is one line of text"));
        }
        if spec.anchor.is_empty() {
            return Err(refused("empty anchor"));
        }
        if lf(&spec.anchor) == lf(&spec.replacement) {
            return Err(refused("the replacement is the anchor"));
        }
        let parts: Vec<String> = Path::new(&spec.file)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .filter(|c| c != ".")
            .collect();
        let path = parts.join("/");
        let reused = reuse_dirs
            .iter()
            .any(|dir| path.starts_with(&format!("{}/", dir.to_lowercase())));
        if !clone::plain_relative(&spec.file)
            || parts.is_empty()
            || parts.iter().any(|part| part == ".git")
            || reused
        {
            return Err(refused(
                "file must be inside the project, outside .git and reuse_dirs",
            ));
        }
    }
    Ok(())
}

fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The anchor and replacement with the line endings of `content`.
pub fn align(content: &[u8], anchor: &str, replacement: &str) -> (Vec<u8>, Vec<u8>) {
    let crlf = content.windows(2).any(|pair| pair == b"\r\n");
    let aligned = |text: &str| {
        let text = lf(text);
        if crlf {
            text.replace('\n', "\r\n").into_bytes()
        } else {
            text.into_bytes()
        }
    };
    (aligned(anchor), aligned(replacement))
}

/// Start of every match of a non-empty `needle`, overlapping ones included.
pub fn occurrences(content: &[u8], needle: &[u8]) -> Vec<usize> {
    content
        .windows(needle.len())
        .enumerate()
        .filter(|(_, window)| *window == needle)
        .map(|(at, _)| at)
        .collect()
}

pub fn splice(content: &[u8], at: usize, length: usize, replacement: &[u8]) -> Vec<u8> {
    [&content[..at], replacement, &content[at + length..]].concat()
}

/// What the runner printed at the end of a test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub pass: u32,
    pub fail: u32,
    pub files: u32,
}

/// Named in the refusal of a baseline whose output `parse_summary` cannot read.
pub const SUMMARY_FORMAT: &str =
    "the `bun test` summary: `N pass`, `N fail`, `Ran N tests across M files.`";

static PASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+) pass$").unwrap());
static FAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+) fail$").unwrap());
static RAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Ran \d+ tests? across (\d+) files?\.").unwrap());

/// The only reader of the counts of a runner. The last matching lines win, so a test that prints
/// look-alikes does not stand in for the runner.
pub fn parse_summary(output: &str) -> Option<Summary> {
    let lines: Vec<String> = output.lines().map(uncoloured).collect();
    let last = |pattern: &Regex| {
        lines
            .iter()
            .rev()
            .find_map(|line| pattern.captures(line.trim_end())?[1].parse().ok())
    };
    Some(Summary {
        pass: last(&PASS)?,
        fail: last(&FAIL)?,
        files: last(&RAN)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FailedTest {
    /// The test file of the block the failure was printed in.
    pub file: Option<String>,
    pub name: String,
    /// At most 5, from the first `error:` line.
    pub error_lines: Vec<String>,
}

static FILE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\S.*\.[cm]?[jt]sx?):$").unwrap());
static FAILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\(fail\) (.*?)(?: \[[0-9.]+m?s\])?$").unwrap());
static RECAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+ tests? failed:$").unwrap());

/// The failures a `bun test` run names, each with the error printed above it.
pub fn parse_failures(output: &str) -> Vec<FailedTest> {
    let mut failures = Vec::new();
    let mut file = None;
    let mut error_lines: Vec<String> = Vec::new();
    for line in output.lines().map(uncoloured) {
        let line = line.trim_end();
        // What follows repeats the failures already read.
        if RECAP.is_match(line) {
            break;
        }
        if let Some(header) = FILE_HEADER.captures(line) {
            let path = header[1].replace('\\', "/");
            file = Some(path.trim_start_matches("./").to_string());
            error_lines.clear();
        } else if let Some(failed) = FAILED.captures(line) {
            failures.push(FailedTest {
                file: file.clone(),
                name: clone::probe_line(&failed[1]),
                error_lines: std::mem::take(&mut error_lines),
            });
        } else if line.starts_with("(pass)") || line.starts_with("(skip)") {
            error_lines.clear();
        } else if (line.starts_with("error:") || !error_lines.is_empty())
            && !line.trim().is_empty()
            && error_lines.len() < 5
        {
            error_lines.push(clone::probe_line(line));
        }
    }
    failures
}

/// `line` without ANSI colour sequences.
pub(crate) fn uncoloured(line: &str) -> String {
    let escape = char::from(0x1b);
    let mut parts = line.split(escape);
    let mut text = parts.next().unwrap_or_default().to_string();
    for part in parts {
        text.push_str(part.split_once('m').map_or(part, |(_, rest)| rest));
    }
    text
}

/// One execution of the tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub outcome: Outcome,
    /// Part of the output was dropped, so nothing can be concluded from it.
    pub truncated: bool,
    /// stdout then stderr.
    pub output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Killed,
    /// Red only because the mutant does not load: it proves nothing.
    KilledWeak,
    Survived,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MutantError {
    AnchorMissing,
    AnchorAmbiguous,
    NoTestsRan,
    Timeout,
    MemoryCap,
    RestoreMismatch,
    OutputTruncated,
    /// Skipped: the mirror cannot be trusted.
    NotRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub status: Status,
    pub error: Option<MutantError>,
    pub exit: Option<i32>,
    pub pass: u32,
    pub fail: u32,
    pub decisive_line: String,
}

fn first_line_where(output: &str, matches: impl Fn(&str) -> bool) -> Option<String> {
    output
        .lines()
        .map(uncoloured)
        .find(|line| matches(line.trim()))
        .map(|line| clone::probe_line(&line))
}

fn last_line(output: &str) -> String {
    output
        .lines()
        .rev()
        .map(uncoloured)
        .find(|line| !line.trim().is_empty())
        .map(|line| clone::probe_line(&line))
        .unwrap_or_default()
}

/// The verdict of a mutant's test run; `weak` marks a failure to load.
pub fn judge(run: &Execution, weak: &[Regex]) -> Judged {
    let summary = parse_summary(&run.output);
    let mut judged = Judged {
        status: Status::Error,
        error: None,
        exit: None,
        pass: summary.map_or(0, |s| s.pass),
        fail: summary.map_or(0, |s| s.fail),
        decisive_line: String::new(),
    };
    let errored = |mut judged: Judged, error: MutantError, line: String| {
        judged.error = Some(error);
        judged.decisive_line = line;
        judged
    };
    let code = match &run.outcome {
        Outcome::Exited { code } => *code,
        Outcome::TimedOut => {
            return errored(judged, MutantError::Timeout, "test timeout".to_string());
        }
        Outcome::Interrupted => {
            return errored(judged, MutantError::NotRun, "interrupted".to_string());
        }
        Outcome::SpawnFailed { reason } => {
            return errored(judged, MutantError::NoTestsRan, reason.clone());
        }
    };
    judged.exit = Some(code);
    if run.truncated {
        return errored(
            judged,
            MutantError::OutputTruncated,
            "output past the capture limit".to_string(),
        );
    }
    // In the order of the patterns, so that a specific one names the line over a catch-all.
    let weak_line = (code != 0)
        .then(|| {
            weak.iter()
                .find_map(|w| first_line_where(&run.output, |line| w.is_match(line)))
        })
        .flatten();
    let ran = judged.pass != 0 || judged.fail != 0;
    if let Some(line) = weak_line {
        judged.status = Status::KilledWeak;
        judged.decisive_line = line;
    } else if !ran {
        let line = last_line(&run.output);
        return errored(judged, MutantError::NoTestsRan, line);
    } else if code == 0 {
        judged.status = Status::Survived;
        judged.decisive_line = format!("{} pass {} fail", judged.pass, judged.fail);
    } else {
        judged.status = Status::Killed;
        judged.decisive_line = first_line_where(&run.output, |line| line.starts_with("(fail)"))
            .or_else(|| first_line_where(&run.output, |line| line.starts_with("error:")))
            .unwrap_or_else(|| last_line(&run.output));
    }
    judged
}

/// The unmutated run must be green and have run something, else no mutant proves anything.
pub fn judge_baseline(run: &Execution) -> Result<Summary, Failure> {
    let red = |why: String| {
        Failure::new(
            ExitCode::Environment,
            format!("baseline on the unmutated tree: {why}"),
        )
    };
    match &run.outcome {
        Outcome::Exited { .. } => {}
        Outcome::TimedOut => return Err(red("test timeout".to_string())),
        Outcome::Interrupted => return Err(Failure::new(ExitCode::Interrupted, "interrupted")),
        Outcome::SpawnFailed { reason } => return Err(red(reason.clone())),
    }
    if run.truncated {
        return Err(red("output past the capture limit".to_string()));
    }
    let Some(summary) = parse_summary(&run.output) else {
        return Err(red(format!(
            "expected {SUMMARY_FORMAT}; last line: {}",
            last_line(&run.output)
        )));
    };
    if summary.pass == 0 && summary.fail == 0 {
        return Err(red("0 tests ran".to_string()));
    }
    if run.outcome != (Outcome::Exited { code: 0 }) || summary.fail > 0 {
        return Err(red(format!(
            "red, {} pass {} fail",
            summary.pass, summary.fail
        )));
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(code: i32, output: &str) -> Execution {
        Execution {
            outcome: Outcome::Exited { code },
            truncated: false,
            output: output.to_string(),
        }
    }

    fn weak() -> Vec<Regex> {
        [
            "Cannot find module",
            "Export named .* not found",
            "SyntaxError",
        ]
        .map(|p| Regex::new(p).unwrap())
        .into()
    }

    const GREEN: &str =
        "\n 3 pass\n 0 fail\n 4 expect() calls\nRan 3 tests across 1 file. [1.0s]\n";
    const RED: &str =
        "(fail) approvals > expires a ticket\n\n 2 pass\n 1 fail\nRan 3 tests across 1 file.\n";

    #[test]
    fn exit_and_summary_decide_killed_survived_or_error() {
        let killed = judge(&run(1, RED), &weak());
        assert_eq!(killed.status, Status::Killed);
        assert_eq!((killed.pass, killed.fail), (2, 1));
        assert_eq!(killed.decisive_line, "(fail) approvals > expires a ticket");

        let survived = judge(&run(0, GREEN), &weak());
        assert_eq!(survived.status, Status::Survived);
        assert_eq!(survived.decisive_line, "3 pass 0 fail");

        for output in [
            "nothing to say\n",
            " 0 pass\n 0 fail\nRan 0 tests across 1 file.\n",
        ] {
            for code in [0, 1] {
                let none = judge(&run(code, output), &weak());
                assert_eq!(none.error, Some(MutantError::NoTestsRan), "{output:?}");
            }
        }
    }

    #[test]
    fn a_mutant_that_does_not_load_is_killed_weak() {
        for line in [
            "error: Cannot find module './x' from 'y'",
            "SyntaxError: Unexpected token",
            "error: Export named 'sweep' not found in module 'z'",
        ] {
            let output = format!("{line}\n 0 pass\n 1 fail\n 1 error\nRan 1 test across 1 file.\n");
            let judged = judge(&run(1, &output), &weak());
            assert_eq!(judged.status, Status::KilledWeak, "{line}");
            assert_eq!(judged.decisive_line, line);
            let without_summary = judge(&run(1, line), &weak());
            assert_eq!(without_summary.status, Status::KilledWeak, "{line}");
        }
        let specific_first = [weak(), vec![Regex::new("Unhandled error").unwrap()]].concat();
        let both = "# Unhandled error between tests\nerror: Cannot find module './x'\n";
        assert_eq!(
            judge(&run(1, both), &specific_first).decisive_line,
            "error: Cannot find module './x'"
        );
        let green = judge(
            &run(0, &format!("SyntaxError is handled\n{GREEN}")),
            &weak(),
        );
        assert_eq!(green.status, Status::Survived);
    }

    #[test]
    fn truncated_output_or_a_timeout_never_kills_nor_survives() {
        for (code, output) in [(0, GREEN), (1, RED), (1, "SyntaxError")] {
            let mut cut = run(code, output);
            cut.truncated = true;
            let judged = judge(&cut, &weak());
            assert_eq!(judged.status, Status::Error);
            assert_eq!(judged.error, Some(MutantError::OutputTruncated));
            assert_eq!(
                judge_baseline(&cut).unwrap_err().code,
                ExitCode::Environment
            );
        }
        let mut late = run(0, GREEN);
        late.outcome = Outcome::TimedOut;
        assert_eq!(judge(&late, &weak()).error, Some(MutantError::Timeout));
    }

    #[test]
    fn a_baseline_is_green_and_has_run_something() {
        assert_eq!(judge_baseline(&run(0, GREEN)).unwrap().pass, 3);
        for (code, output, why) in [
            (1, RED, "red"),
            (1, GREEN, "red"),
            (
                0,
                " 0 pass\n 0 fail\nRan 0 tests across 1 file.\n",
                "0 tests",
            ),
            (0, "ok 3 tests\n", "`N pass`"),
        ] {
            let refused = judge_baseline(&run(code, output)).unwrap_err();
            assert_eq!(refused.code, ExitCode::Environment);
            assert!(refused.reason.contains(why), "{refused}");
        }
    }

    #[test]
    fn failures_carry_their_file_and_the_error_above_them() {
        let output = "tests/a.test.ts:\n\
                      (pass) adds [0.1ms]\n\
                      error: expect(received).toBe(expected)\n\
                      \n\
                      Expected: 2\n\
                      (fail) math > subtracts [1.20ms]\n\
                      \n\
                      .\\tests\\b.test.ts:\n\
                      (fail) loads\n\
                      \n\
                      2 tests failed:\n\
                      (fail) math > subtracts [1.20ms]\n\
                      (fail) loads\n";
        let failures = parse_failures(output);
        assert_eq!(
            failures,
            [
                FailedTest {
                    file: Some("tests/a.test.ts".to_string()),
                    name: "math > subtracts".to_string(),
                    error_lines: vec![
                        "error: expect(received).toBe(expected)".to_string(),
                        "Expected: 2".to_string(),
                    ],
                },
                FailedTest {
                    file: Some("tests/b.test.ts".to_string()),
                    name: "loads".to_string(),
                    error_lines: vec![],
                },
            ]
        );
    }

    #[test]
    fn counts_past_the_integer_range_are_still_judged() {
        let huge = format!(" {} pass\n 1 fail\nRan 1 test across 1 file.\n", u32::MAX);
        assert_eq!(judge(&run(1, &huge), &weak()).status, Status::Killed);
        let refused = judge_baseline(&run(1, &huge)).unwrap_err();
        assert_eq!(refused.code, ExitCode::Environment);
    }

    #[test]
    fn the_summary_is_read_from_its_last_lines_and_through_colours() {
        let escape = char::from(0x1b);
        let output = format!(
            " 9 pass\n 9 fail\nRan 18 tests across 9 files.\n{escape}[32m 1 pass{escape}[0m\n \
             0 fail\r\nRan 1 test across 1 file.\n"
        );
        let summary = parse_summary(&output).unwrap();
        assert_eq!((summary.pass, summary.fail, summary.files), (1, 0, 1));
    }

    #[test]
    fn an_anchor_takes_the_line_endings_of_its_file() {
        let content = b"a\r\nb\r\nc\r\n";
        let (anchor, replacement) = align(content, "a\nb", "a\nB\nB");
        assert_eq!(anchor, b"a\r\nb");
        assert_eq!(replacement, b"a\r\nB\r\nB");
        let at = occurrences(content, &anchor)[0];
        let spliced = splice(content, at, anchor.len(), &replacement);
        assert_eq!(spliced, b"a\r\nB\r\nB\r\nc\r\n");
        assert_eq!(align(b"a\nb\n", "a\r\nb", "x").0, b"a\nb");
    }

    #[test]
    fn overlapping_matches_are_counted() {
        assert_eq!(occurrences(b"aaa", b"aa"), [0, 1]);
        assert_eq!(occurrences(b"ab", b"abc"), Vec::<usize>::new());
    }

    #[test]
    fn an_inline_mutant_is_cut_at_the_first_colon_then_at_the_separator() {
        let spec = parse_inline("src/a.ts:x ? y : z=>w", "=>", "m01".into()).unwrap();
        assert_eq!(spec.file, "src/a.ts");
        assert_eq!(spec.anchor, "x ? y : z");
        assert_eq!(spec.replacement, "w");
        let spec = parse_inline("a.ts:() => 1@@() => 2", "@@", "m".into()).unwrap();
        assert_eq!(spec.anchor, "() => 1");
        for bad in ["a.ts", "a.ts:x", "a.ts:a => b=>c"] {
            let refused = parse_inline(bad, "=>", "m".into()).unwrap_err();
            assert_eq!(refused.code, ExitCode::Usage, "{bad}");
        }
    }

    #[test]
    fn a_battery_refuses_what_could_not_be_judged() {
        let good = |id: &str, file: &str| Spec {
            id: id.into(),
            file: file.into(),
            anchor: "a".into(),
            replacement: "b".into(),
        };
        let reuse = ["node_modules".to_string()];
        assert!(validate(&[good("1", "./src/a.ts")], &reuse).is_ok());
        let same = Spec {
            replacement: "a".into(),
            ..good("1", "a")
        };
        let empty = Spec {
            anchor: String::new(),
            ..good("1", "a")
        };
        for bad in [
            vec![],
            vec![good("1", "a"), good("1", "b")],
            vec![good(" ", "a")],
            vec![same],
            vec![empty],
            vec![good("1", "../a")],
            vec![good("1", ".git/config")],
            vec![good("1", "Node_Modules/x.js")],
            vec![good("1", ".")],
        ] {
            assert_eq!(
                validate(&bad, &reuse).unwrap_err().code,
                ExitCode::Usage,
                "{bad:?}"
            );
        }
    }
}
