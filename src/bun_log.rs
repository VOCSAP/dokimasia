//! The reader of the lines of a `bun test` reporter.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

static FILE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\S.*\.[cm]?[jt]sx?):$").unwrap());
static RESULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\((pass|fail)\) (.*?)(?: \[([0-9.]+)(m?s)\])?$").unwrap());
static RECAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+ tests? failed:$").unwrap());
static TIMED_OUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\^ this test timed out after \d+ms\.$").unwrap());

/// Lines of an error kept in an [`Entry`].
pub(crate) const ERROR_LINES: usize = 5;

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

/// The lines of a reporter, without colours or trailing blanks, up to the closing list that
/// repeats the failures.
pub(crate) fn lines(reporter: &str) -> Vec<String> {
    reporter
        .lines()
        .map(|line| uncoloured(line).trim_end().to_string())
        .take_while(|line| !RECAP.is_match(line))
        .collect()
}

/// A `(pass)` or `(fail)` line.
pub(crate) struct TestLine<'a> {
    pub passed: bool,
    pub name: &'a str,
    pub duration_ms: Option<u64>,
}

pub(crate) fn test_line(line: &str) -> Option<TestLine<'_>> {
    let found = RESULT.captures(line)?;
    let duration_ms = found.get(3).and_then(|value| {
        let value: f64 = value.as_str().parse().ok()?;
        let unit = if &found[4] == "s" { 1000.0 } else { 1.0 };
        Some((value * unit).round() as u64)
    });
    Some(TestLine {
        passed: &found[1] == "pass",
        name: found.get(2)?.as_str(),
        duration_ms,
    })
}

/// A test line with what the reporter printed for it.
pub(crate) struct Entry {
    /// The file of the block it was printed in, with `/` and no leading `./`.
    pub file: Option<String>,
    pub name: String,
    pub passed: bool,
    pub duration_ms: Option<u64>,
    /// Of a failure: at most [`ERROR_LINES`] lines from the first `error:` line above it.
    pub error: Vec<String>,
    /// The error had more lines than kept.
    pub error_cut: bool,
    /// The note below the line of a test that timed out.
    pub timed_out: Option<String>,
    /// The lines printed for it, as indexes into [`lines`]: the last one is its own line, or
    /// the note below it.
    pub block: Range<usize>,
}

/// Every test line of `lines`, in order.
pub(crate) fn entries(lines: &[String]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut file = None;
    let mut error = Vec::new();
    let mut error_cut = false;
    let mut start = 0;
    for (at, line) in lines.iter().enumerate() {
        let below_failure = entries
            .last_mut()
            .filter(|e| !e.passed && e.block.end == at && TIMED_OUT.is_match(line));
        if let Some(failed) = below_failure {
            failed.timed_out = Some(line.clone());
            failed.block.end = at + 1;
            start = at + 1;
            continue;
        }
        if let Some(header) = FILE_HEADER.captures(line) {
            let path = header[1].replace('\\', "/");
            file = Some(path.trim_start_matches("./").to_string());
        } else if let Some(test) = test_line(line) {
            entries.push(Entry {
                file: file.clone(),
                name: test.name.to_string(),
                passed: test.passed,
                duration_ms: test.duration_ms,
                error: if test.passed {
                    Vec::new()
                } else {
                    std::mem::take(&mut error)
                },
                error_cut: !test.passed && error_cut,
                timed_out: None,
                block: start..at + 1,
            });
        } else if !(line.starts_with("(pass)") || line.starts_with("(skip)")) {
            if (line.starts_with("error:") || !error.is_empty()) && !line.trim().is_empty() {
                if error.len() < ERROR_LINES {
                    error.push(line.clone());
                } else {
                    error_cut = true;
                }
            }
            continue;
        }
        error.clear();
        error_cut = false;
        start = at + 1;
    }
    entries
}
