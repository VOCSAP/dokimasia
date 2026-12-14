//! What the gate reads from a replay step (`report = "ci-replay-json"`) and from the reruns
//! of its failing tests.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::battery;

pub const SCHEMA_VERSION: u64 = 1;

static RESULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\((pass|fail)\) (.*?)(?: \[[0-9.]+m?s\])?$").unwrap());
static RECAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+ tests? failed:$").unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    Fail,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    Timeout,
    Skipped,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub status: Status,
    pub logs: Vec<String>,
    pub substeps: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Failure {
    pub step: String,
    /// Project-relative with `/`, null when the producer could not prove it.
    // Without `deserialize_with`, serde reads a missing `Option` field as null.
    #[serde(deserialize_with = "Option::deserialize")]
    pub file: Option<String>,
    pub name: String,
    pub error_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Document {
    pub schema_version: u64,
    pub verdict: Verdict,
    pub complete: bool,
    pub steps: Vec<Node>,
    pub failures: Vec<Failure>,
}

impl Status {
    pub fn is_red(self) -> bool {
        matches!(self, Status::Fail | Status::Timeout | Status::Interrupted)
    }
}

impl Document {
    /// Every node, parents before their substeps.
    fn nodes(&self) -> Vec<&Node> {
        let mut pending: Vec<&Node> = self.steps.iter().rev().collect();
        let mut nodes = Vec::new();
        while let Some(node) = pending.pop() {
            nodes.push(node);
            pending.extend(node.substeps.iter().rev());
        }
        nodes
    }

    /// The nodes without substeps, in document order.
    pub fn leaves(&self) -> Vec<&Node> {
        let mut nodes = self.nodes();
        nodes.retain(|n| n.substeps.is_empty());
        nodes
    }
}

/// The document, or why nothing in it can be trusted. It is written by project code.
pub fn parse(bytes: &[u8]) -> Result<Document, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("not JSON: {e}"))?;
    let version = &value["schema_version"];
    if version.as_u64() != Some(SCHEMA_VERSION) {
        return Err(format!("schema_version {version} is not {SCHEMA_VERSION}"));
    }
    let document: Document = serde_json::from_value(value).map_err(|e| e.to_string())?;
    coherent(&document)?;
    Ok(document)
}

fn coherent(document: &Document) -> Result<(), String> {
    let mut ids = HashSet::new();
    let mut red_leaves = HashSet::new();
    let mut red = false;
    for node in document.nodes() {
        if !ids.insert(node.id.as_str()) {
            return Err(format!("step id {:?} is repeated", node.id));
        }
        red |= node.status.is_red();
        if node.substeps.is_empty() && node.status.is_red() {
            red_leaves.insert(node.id.as_str());
        }
    }
    for failure in &document.failures {
        if !red_leaves.contains(failure.step.as_str()) {
            return Err(format!(
                "a failure is on {:?}, not a red leaf",
                failure.step
            ));
        }
        if failure.error_lines.len() > 5 {
            return Err("a failure has more than 5 error_lines".to_string());
        }
        if let Some(file) = failure.file.as_deref().filter(|f| !is_project_path(f)) {
            return Err(format!("file {file:?} is not a plain path of the project"));
        }
    }
    let clean = document.complete && document.failures.is_empty() && !red;
    match document.verdict {
        Verdict::Pass if !clean => Err("a pass that is incomplete or has a red step".to_string()),
        Verdict::Interrupted if document.complete => {
            Err("an interrupted run that is complete".to_string())
        }
        _ => Ok(()),
    }
}

fn is_project_path(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

/// What the reporter of a `bun test` run says about one test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Passed,
    Failed,
    /// No line for the name, or more than one test that bears it.
    Unread,
}

pub fn seen(reporter: &str, name: &str) -> Seen {
    if name.contains('\n') {
        return Seen::Unread;
    }
    let mut found = Seen::Unread;
    for line in reporter.lines().map(battery::uncoloured) {
        let line = line.trim_end();
        // The closing list repeats the failures.
        if RECAP.is_match(line) {
            break;
        }
        let Some(result) = RESULT.captures(line).filter(|r| &r[2] == name) else {
            continue;
        };
        if found != Seen::Unread {
            return Seen::Unread;
        }
        found = if &result[1] == "pass" {
            Seen::Passed
        } else {
            Seen::Failed
        };
    }
    found
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const GROUPED: &[u8] =
        include_bytes!("../tests/fixtures/ci-replay/order-grouped.expected.json");
    const ISOLATED: &[u8] =
        include_bytes!("../tests/fixtures/ci-replay/order-isolated.expected.json");

    fn grouped() -> Value {
        serde_json::from_slice(GROUPED).unwrap()
    }

    fn read(document: &Value) -> Result<Document, String> {
        parse(document.to_string().as_bytes())
    }

    /// The grouped document after `change`, which the reader is expected to refuse.
    fn refused(change: impl FnOnce(&mut Value)) -> String {
        let mut document = grouped();
        change(&mut document);
        read(&document).expect_err(&document.to_string())
    }

    #[test]
    fn a_test_red_in_a_group_and_green_alone_keeps_one_identity() {
        let grouped = parse(GROUPED).unwrap();
        assert_eq!((grouped.verdict, grouped.complete), (Verdict::Fail, true));
        let failure = &grouped.failures[0];
        assert_eq!(failure.file.as_deref(), Some("tests/p2.test.ts"));
        assert_eq!(failure.name, "expects a clean global");
        let ids: Vec<&str> = grouped.leaves().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "native/build/toolchain",
                "native/build/step/0/bin/0",
                "native/build/tracked-files"
            ]
        );

        let isolated = parse(ISOLATED).unwrap();
        assert_eq!((isolated.verdict, isolated.complete), (Verdict::Pass, true));
        assert!(isolated.failures.is_empty());
    }

    #[test]
    fn another_version_is_refused_by_name_whatever_its_shape() {
        let reason = read(&json!({ "schema_version": 2, "steps": {} })).unwrap_err();
        assert!(reason.contains("schema_version 2"), "{reason}");
    }

    #[test]
    fn every_field_is_required_and_unknown_ones_are_ignored() {
        for field in ["verdict", "complete", "steps", "failures"] {
            refused(|d| {
                d.as_object_mut().unwrap().remove(field);
            });
        }
        for field in ["step", "file", "name", "error_lines"] {
            let reason = refused(|d| {
                d["failures"][0].as_object_mut().unwrap().remove(field);
            });
            assert!(reason.contains(field), "{reason}");
        }
        refused(|d| d["steps"][0]["status"] = json!("flaky"));
        let mut extended = grouped();
        extended["later"] = json!(1);
        extended["steps"][0]["duration"] = json!(2);
        extended["failures"][0]["file"] = Value::Null;
        assert_eq!(read(&extended).unwrap().failures[0].file, None);
    }

    #[test]
    fn a_document_that_contradicts_itself_is_refused() {
        // A failure must sit on a red leaf.
        refused(|d| d["failures"][0]["step"] = json!("native/build/toolchain"));
        refused(|d| d["failures"][0]["step"] = json!("native/build/step/0"));
        refused(|d| d["failures"][0]["step"] = json!("elsewhere"));
        refused(|d| d["failures"][0]["error_lines"] = json!(["1", "2", "3", "4", "5", "6"]));
        refused(|d| {
            let twin = d["steps"][0]["substeps"][0].clone();
            d["steps"][0]["substeps"].as_array_mut().unwrap().push(twin);
        });
        // A pass is complete, without failure nor red step.
        refused(|d| d["verdict"] = json!("pass"));
        refused(|d| {
            d["verdict"] = json!("pass");
            d["failures"] = json!([]);
        });
        let mut pass: Value = serde_json::from_slice(ISOLATED).unwrap();
        pass["complete"] = json!(false);
        read(&pass).unwrap_err();
        refused(|d| d["verdict"] = json!("interrupted"));
    }

    #[test]
    fn a_file_is_a_plain_path_of_the_project() {
        for file in [
            "../p2.test.ts",
            "tests/../p2.test.ts",
            "/abs/p2.test.ts",
            "C:/p2.test.ts",
            "tests\\p2.test.ts",
            "./tests/p2.test.ts",
            "tests//p2.test.ts",
            "",
        ] {
            let reason = refused(|d| d["failures"][0]["file"] = json!(file));
            assert!(reason.contains("file"), "{file:?}: {reason}");
        }
    }

    #[test]
    fn only_the_line_of_the_name_says_how_a_test_ended() {
        let green = "\ntests/p2.test.ts:\n(pass) a > one [0.02ms]\n(pass) quick\n 2 pass\n";
        assert_eq!(seen(green, "a > one"), Seen::Passed);
        assert_eq!(seen(green, "quick"), Seen::Passed);
        assert_eq!(seen(green, "one"), Seen::Unread);
        let esc = char::from(0x1b);
        let red = format!("error: x\n{esc}[31m(fail){esc}[0m a > one [1.00ms]\r\n");
        assert_eq!(seen(&red, "a > one"), Seen::Failed);
    }

    #[test]
    fn homonyms_and_multi_line_names_are_not_read() {
        assert_eq!(seen("(pass) same\n(fail) same\n", "same"), Seen::Unread);
        assert_eq!(seen("(pass) same\n(pass) same\n", "same"), Seen::Unread);
        assert_eq!(seen("(fail) multi\nline\n", "multi\nline"), Seen::Unread);
        // The closing list of bun repeats the failures.
        let listed = "(fail) one [1ms]\n\n1 tests failed:\n(fail) one [1ms]\n";
        assert_eq!(seen(listed, "one"), Seen::Failed);
    }
}
