//! What triage collects from the red tests of a run. The reporter samples follow the output of
//! `bun test`; the absolute paths are replaced.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use dokimasia::red_triage::{
    self, Collection, ERROR_BYTES, Gap, GateStep, Log, NAME_BYTES, Producer, RedTest, TEST_LIMIT,
};
use dokimasia::replay;
use dokimasia::runner::{Outcome, Run};
use serde_json::{Value, json};

const GROUPED: &[u8] = include_bytes!("fixtures/ci-replay/order-grouped.expected.json");

const REPORT: &str = "\
\ntests\\sample.test.ts:
(pass) group > passes [0.02ms]
10 |     expect(1).toBe(2);
                   ^
error: expect(received).toBe(expected)

Expected: 2
Received: 1

(fail) group > adds [0.27ms]
(fail) slow [20.77ms]
  ^ this test timed out after 20ms.
22 | test(\"last\", () => {
error: boom line one
boom line two
      at <anonymous> (/path/to/project/tests/sample.test.ts:15:49)
(fail) last [1.50s]

 1 pass
 3 fail
Ran 4 tests across 1 file. [30.00ms]
";

fn step() -> GateStep {
    GateStep {
        index: 3,
        name: "bun tests".to_string(),
    }
}

fn run(code: i32, stdout: &str, stderr: &str) -> Run {
    Run {
        outcome: Outcome::Exited { code },
        duration: Duration::from_secs(1),
        log_truncated: false,
        pid: None,
        resources: Err("not measured".to_string()),
        memory_limit_hit: false,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
        capture_truncated: false,
        cleanup_error: None,
    }
}

fn collect(report: &str) -> Collection {
    red_triage::from_bun_run(&step(), "", &run(1, "", report), None)
}

/// A reporter with one block for `name`, and the summary that agrees with it.
fn one_red(name: &str, error: &str) -> String {
    format!(
        "\na.test.ts:\n{error}\n(fail) {name} [1.00ms]\n\n 0 pass\n 1 fail\nRan 1 test across 1 file.\n"
    )
}

fn names(collection: &Collection) -> Vec<&str> {
    collection.tests.iter().map(|t| t.name.as_str()).collect()
}

fn folder(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let folder = std::env::temp_dir().join(format!(
        "dokimasia-triage-{}-{nanos:x}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&folder).unwrap();
    folder
}

#[test]
fn a_red_bun_test_carries_its_step_file_name_duration_and_error() {
    let collection = red_triage::from_bun_run(&step(), "./app", &run(1, "", REPORT), None);

    assert_eq!(collection.gaps, []);
    assert!(collection.is_complete());
    assert_eq!(names(&collection), ["group > adds", "slow", "last"]);
    assert_eq!(
        collection.tests[0],
        RedTest {
            step: step(),
            leaf: None,
            file: Some("app/tests/sample.test.ts".to_string()),
            name: "group > adds".to_string(),
            occurrence: 1,
            unique: true,
            timed_out: false,
            duration_ms: Some(0),
            error_lines: vec![
                "error: expect(received).toBe(expected)".to_string(),
                "Expected: 2".to_string(),
                "Received: 1".to_string(),
            ],
            error_truncated: false,
            logs: Vec::new(),
            producer: Producer::BunLog,
        }
    );
    assert_eq!(collection.tests[2].duration_ms, Some(1500));
    assert_eq!(
        collection.tests[2].error_lines[..2],
        ["error: boom line one", "boom line two"]
    );
}

#[test]
fn a_timed_out_test_keeps_the_note_printed_below_its_line() {
    let collection = collect(REPORT);

    let slow = &collection.tests[1];
    assert!(slow.timed_out);
    assert_eq!(slow.duration_ms, Some(21));
    assert_eq!(slow.error_lines, ["  ^ this test timed out after 20ms."]);
    assert!(!collection.tests[0].timed_out);
}

#[test]
fn a_reporter_path_outside_the_project_leaves_the_file_unknown() {
    let report = one_red("t", "").replace("a.test.ts:", "..\\other\\a.test.ts:");

    assert_eq!(collect(&report).tests[0].file, None);
}

#[test]
fn tests_under_one_name_are_never_merged_nor_called_unique() {
    let report = "\na.test.ts:\n(pass) twice [1.00ms]\n(fail) twice [1.00ms]\n(fail) both [1.00ms]\n\
                  (fail) both [1.00ms]\n\nb.test.ts:\n(fail) twice [1.00ms]\n\n 1 pass\n 4 fail\n\
                  Ran 5 tests across 2 files.\n";

    let collection = collect(report);

    let seen: Vec<_> = collection
        .tests
        .iter()
        .map(|t| (t.file.as_deref(), t.name.as_str(), t.occurrence, t.unique))
        .collect();
    assert_eq!(
        seen,
        [
            (Some("a.test.ts"), "twice", 1, false),
            (Some("a.test.ts"), "both", 1, false),
            (Some("a.test.ts"), "both", 2, false),
            (Some("b.test.ts"), "twice", 1, true),
        ]
    );
}

#[test]
fn a_name_written_on_two_lines_is_not_called_unique() {
    let report =
        "\na.test.ts:\n(fail) two\nlines [1.00ms]\n\n 0 pass\n 1 fail\nRan 1 test across 1 file.\n";

    let collection = collect(report);

    assert_eq!(names(&collection), ["two"]);
    assert!(!collection.tests[0].unique);
}

#[test]
fn a_result_printed_on_stdout_is_not_a_test() {
    let stdout = "bun test v1.4.5\n(fail) ghost [1.00ms]\n 0 pass\n 9 fail\n";

    let collection = red_triage::from_bun_run(&step(), "", &run(1, stdout, REPORT), None);

    assert_eq!(collection.gaps, []);
    assert_eq!(names(&collection), ["group > adds", "slow", "last"]);
}

#[test]
fn a_look_alike_on_the_reporter_stream_leaves_the_collection_incomplete() {
    let report = REPORT.replace("(pass) group", "(fail) ghost [1.00ms]\n(pass) group");

    let collection = collect(&report);

    assert_eq!(
        collection.gaps,
        [Gap::CountMismatch {
            counted: 3,
            named: 4
        }]
    );
    assert!(!collection.is_complete());
}

#[test]
fn a_run_of_no_test_is_a_gap() {
    let report = "\nempty.test.ts:\n\n 0 pass\n 0 fail\nRan 0 tests across 1 file.\n";

    let collection = red_triage::from_bun_run(&step(), "", &run(0, "", report), None);

    assert_eq!(collection.tests, []);
    assert_eq!(collection.gaps, [Gap::NoTests]);
}

#[test]
fn an_error_outside_any_test_is_a_gap() {
    let report = "\nbroken.test.ts:\n\n# Unhandled error between tests\n-------------------------------\n\
                  error: broken at load\n-------------------------------\n\n\n 0 pass\n 1 fail\n 1 error\n\
                  Ran 1 test across 1 file.\n";

    let collection = collect(report);

    assert_eq!(collection.tests, []);
    assert_eq!(
        collection.gaps,
        [
            Gap::ErrorOutsideTest,
            Gap::CountMismatch {
                counted: 1,
                named: 0
            }
        ]
    );
}

#[test]
fn a_run_cut_short_keeps_what_it_named_and_says_it_is_partial() {
    let mut cut = run(1, "", "\na.test.ts:\n(fail) early [1.00ms]\n");
    cut.outcome = Outcome::TimedOut;
    cut.capture_truncated = true;

    let collection = red_triage::from_bun_run(&step(), "", &cut, None);

    assert_eq!(names(&collection), ["early"]);
    assert_eq!(
        collection.gaps,
        [Gap::NotExited, Gap::Truncated, Gap::NoSummary]
    );
}

#[test]
fn an_exit_code_the_summary_does_not_explain_is_a_gap() {
    let report = "\na.test.ts:\n(pass) t [1.00ms]\n\n 1 pass\n 0 fail\nRan 1 test across 1 file.\n";

    let red = red_triage::from_bun_run(&step(), "", &run(3, "", report), None);
    let green = red_triage::from_bun_run(&step(), "", &run(0, "", REPORT), None);

    assert_eq!(red.gaps, [Gap::ExitContradiction { code: 3 }]);
    assert_eq!(green.gaps, [Gap::ExitContradiction { code: 0 }]);
}

#[test]
fn a_giant_error_is_cut_on_a_character_boundary_and_says_so() {
    let error = format!("error: {}", "é".repeat(1024 * 1024));

    let test = collect(&one_red("t", &error)).tests.remove(0);

    let bytes: usize = test.error_lines.iter().map(String::len).sum();
    assert!(test.error_truncated);
    assert!((ERROR_BYTES - 1..=ERROR_BYTES).contains(&bytes), "{bytes}");
    assert!(test.error_lines[0].starts_with("error: é"));
}

#[test]
fn an_error_of_many_lines_keeps_the_first_ones_without_control_characters() {
    let escape = char::from(0x1b);
    let bell = char::from(7);
    let error = format!("error: {escape}[31mred{escape}[0m{bell}\n2\n3\n4\n5\n6");

    let test = collect(&one_red("t", &error)).tests.remove(0);

    assert_eq!(test.error_lines, ["error: red", "2", "3", "4", "5"]);
    assert!(test.error_truncated);
}

#[test]
fn a_name_past_its_cap_is_cut_and_cannot_be_matched() {
    let collection = collect(&one_red(&"n".repeat(NAME_BYTES + 1), ""));

    assert_eq!(collection.gaps, [Gap::NameTooLong]);
    assert_eq!(collection.tests[0].name.len(), NAME_BYTES);
    assert!(!collection.tests[0].unique);
}

#[test]
fn past_the_test_limit_the_rest_is_reported_as_missing() {
    let total = TEST_LIMIT + 1;
    let lines: String = (0..total)
        .map(|n| format!("(fail) t{n} [1.00ms]\n"))
        .collect();
    let report = format!(
        "\na.test.ts:\n{lines}\n 0 pass\n {total} fail\nRan {total} tests across 1 file.\n"
    );

    let collection = collect(&report);

    assert_eq!(collection.tests.len(), TEST_LIMIT);
    assert_eq!(collection.gaps, [Gap::TooManyTests { total }]);
}

#[test]
fn each_red_test_gets_the_part_of_the_reporter_printed_for_it() {
    let excerpts = folder("excerpts");

    let collection = red_triage::from_bun_run(&step(), "", &run(1, "", REPORT), Some(&excerpts));

    let texts: Vec<String> = collection
        .tests
        .iter()
        .map(|t| {
            let [
                Log {
                    path,
                    shared: false,
                },
            ] = t.logs.as_slice()
            else {
                panic!("{:?}", t.logs);
            };
            assert_eq!(path.parent(), Some(excerpts.as_path()));
            fs::read_to_string(path).unwrap()
        })
        .collect();
    assert!(texts[0].contains("Expected: 2") && texts[0].contains("(fail) group > adds"));
    assert!(!texts[0].contains("slow") && !texts[0].contains("boom"));
    assert!(texts[1].contains("timed out after 20ms"));
    assert!(texts[2].contains("boom line two") && !texts[2].contains("timed out"));
    for test in &collection.tests {
        fs::remove_file(&test.logs[0].path).unwrap();
    }
    fs::remove_dir(&excerpts).unwrap();
}

#[test]
fn an_excerpt_that_cannot_be_written_is_a_gap_and_the_tests_stay() {
    let missing = folder("gone").join("no-such-folder");

    let collection = red_triage::from_bun_run(&step(), "", &run(1, "", REPORT), Some(&missing));

    assert_eq!(collection.tests.len(), 3);
    assert!(collection.tests.iter().all(|t| t.logs.is_empty()));
    assert_eq!(collection.gaps, [Gap::UnwrittenLog]);
    fs::remove_dir(missing.parent().unwrap()).unwrap();
}

fn document(change: impl FnOnce(&mut Value)) -> replay::Document {
    let mut value: Value = serde_json::from_slice(GROUPED).unwrap();
    change(&mut value);
    replay::parse(&serde_json::to_vec(&value).unwrap()).unwrap()
}

fn from_document(document: &replay::Document) -> Collection {
    red_triage::from_document(&step(), document, &BTreeMap::new())
}

const LEAF: &str = "native/build/step/0/bin/0";

#[test]
fn a_replay_failure_keeps_its_leaf_and_the_logs_of_that_leaf() {
    let kept = PathBuf::from("runs/bin0.log");
    let logs = BTreeMap::from([(LEAF.to_string(), vec![kept.clone()])]);

    let collection = red_triage::from_document(&step(), &document(|_| {}), &logs);

    assert_eq!(collection.gaps, []);
    assert_eq!(
        collection.tests,
        [RedTest {
            step: step(),
            leaf: Some(LEAF.to_string()),
            file: Some("tests/p2.test.ts".to_string()),
            name: "expects a clean global".to_string(),
            occurrence: 1,
            unique: true,
            timed_out: false,
            duration_ms: None,
            error_lines: vec![
                "error: expect(received).toBeUndefined()".to_string(),
                "Received: 1".to_string(),
            ],
            error_truncated: false,
            logs: vec![Log {
                path: kept,
                shared: true
            }],
            producer: Producer::CiReplay,
        }]
    );
}

#[test]
fn replay_homonyms_of_one_leaf_are_both_kept() {
    let collection = from_document(&document(|d| {
        let twin = d["failures"][0].clone();
        d["failures"].as_array_mut().unwrap().push(twin);
    }));

    let seen: Vec<_> = collection
        .tests
        .iter()
        .map(|t| (t.occurrence, t.unique))
        .collect();
    assert_eq!(seen, [(1, false), (2, false)]);
}

#[test]
fn a_replay_error_is_bounded_in_bytes() {
    let test = from_document(&document(|d| {
        d["failures"][0]["error_lines"] = json!(["x".repeat(4 * ERROR_BYTES), "second"]);
    }))
    .tests
    .remove(0);

    assert_eq!(test.error_lines, ["x".repeat(ERROR_BYTES)]);
    assert!(test.error_truncated);
}

#[test]
fn an_incomplete_document_is_a_gap() {
    let collection = from_document(&document(|d| d["complete"] = json!(false)));

    assert_eq!(collection.tests.len(), 1);
    assert_eq!(collection.gaps, [Gap::Incomplete]);
}

#[test]
fn a_red_leaf_that_names_no_test_is_a_gap() {
    let collection = from_document(&document(|d| d["failures"] = json!([])));

    assert_eq!(collection.tests, []);
    assert_eq!(
        collection.gaps,
        [Gap::UnnamedRed {
            leaf: LEAF.to_string()
        }]
    );
}

/// Every node green and no failure, under the verdict and the nodes the document had.
fn all_green(document: &mut Value) {
    fn pass(nodes: &mut Value) {
        for node in nodes.as_array_mut().unwrap() {
            node["status"] = json!("pass");
            pass(&mut node["substeps"]);
        }
    }
    pass(&mut document["steps"]);
    document["failures"] = json!([]);
}

#[test]
fn a_red_verdict_without_a_red_leaf_is_never_a_complete_collection() {
    let green = document(all_green);
    let empty = document(|d| {
        all_green(d);
        d["steps"] = json!([]);
    });

    for document in [green, empty] {
        let collection = from_document(&document);
        assert_eq!(collection.tests, []);
        assert_eq!(collection.gaps, [Gap::UnexplainedRed { node: None }]);
        assert!(!collection.is_complete());
    }
}

#[test]
fn a_red_node_over_green_leaves_is_a_gap() {
    let collection = from_document(&document(|d| {
        all_green(d);
        d["steps"][0]["status"] = json!("fail");
        d["steps"][0]["substeps"][1]["status"] = json!("fail");
    }));

    let node = |id: &str| Gap::UnexplainedRed {
        node: Some(id.to_string()),
    };
    assert_eq!(
        collection.gaps,
        [node("native/build/step/0"), node("native/build")]
    );
}

#[test]
fn a_named_failure_elsewhere_does_not_account_for_a_red_node() {
    let collection = from_document(&document(|d| {
        d["steps"][0]["substeps"][2]["status"] = json!("fail");
        d["steps"][0]["substeps"][2]["substeps"] = json!([
            { "id": "extra", "name": "extra", "status": "pass", "logs": [], "substeps": [] }
        ]);
    }));

    assert_eq!(collection.tests.len(), 1);
    assert_eq!(
        collection.gaps,
        [Gap::UnexplainedRed {
            node: Some("native/build/tracked-files".to_string())
        }]
    );
}

#[test]
fn a_replay_name_holding_a_line_break_is_kept_exact_and_not_called_unique() {
    for name in ["two\nlines", "two\rlines"] {
        let test = from_document(&document(|d| d["failures"][0]["name"] = json!(name)))
            .tests
            .remove(0);

        assert_eq!(test.name, name);
        assert!(!test.unique, "{name:?}");
    }
}

#[test]
fn a_leaf_cut_before_its_end_is_a_gap() {
    let collection = from_document(&document(|d| {
        d["steps"][0]["substeps"][1]["substeps"][0]["status"] = json!("timeout");
    }));

    assert_eq!(collection.tests.len(), 1);
    assert_eq!(
        collection.gaps,
        [Gap::CutLeaf {
            leaf: LEAF.to_string()
        }]
    );
}
