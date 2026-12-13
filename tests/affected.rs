mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const CONFIG: &str = r#"
schema = 1

[affected]
tests = ["tests/**/*.test.ts"]
helpers = ["tests/_*.ts"]
sources = ["**/*.ts", "**/*.js", "**/*.json"]
exclude = ["**/node_modules/**"]
text_read_calls = ["readFileSync", "readFile", "Bun.file"]
wide_readers = ["tests/tree-*.test.ts"]
rules = [
  { when = ["bun.lock"], verdict = "gate" },
  { when = ["ci/release.yml"], add = ["tests/tree-*.test.ts"] },
]
"#;

/// A project whose tests reach its files by import, by text, by rule and by name.
const FILES: &[(&str, &str)] = &[
    ("dokimasia.toml", CONFIG),
    ("tsconfig.json", "{ \"compilerOptions\": {} }\n"),
    ("package.json", "{ \"name\": \"shop\" }\n"),
    ("bun.lock", "{}\n"),
    ("src/util.ts", "export const limit = 10\n"),
    (
        "src/server.ts",
        "import { limit } from './util'\nexport function serve() { return limit }\n",
    ),
    ("src/orphan.ts", "export const orphan = 1\n"),
    ("config/settings.json", "{ \"port\": 1 }\n"),
    ("ci/build.yml", "name: build\n"),
    ("ci/release.yml", "name: release\n"),
    (
        "tests/unit.test.ts",
        "import { serve } from '../src/server'\nserve()\n",
    ),
    (
        "tests/guard.test.ts",
        "import { readFileSync } from 'node:fs'\n\
         import { join } from 'node:path'\n\
         const text = readFileSync(join(import.meta.dir, '..', 'src', 'server.ts'), 'utf8')\n",
    ),
    (
        "tests/_load.ts",
        "import { readFileSync } from 'node:fs'\n\
         import { join } from 'node:path'\n\
         const ROOT = import.meta.dir\n\
         export const load = () => readFileSync(join(ROOT, '..', 'config', 'settings.json'))\n",
    ),
    (
        "tests/settings.test.ts",
        "import { load } from './_load'\nload()\n",
    ),
    (
        "tests/coverage.test.ts",
        "const root = process.cwd()\n\
         await Bun.file(`${root}/ci/build.yml`).text()\n",
    ),
    (
        "tests/tree-shape.test.ts",
        "import { readdirSync } from 'node:fs'\nreaddirSync('src')\n",
    ),
];

struct Shop {
    repo: PathBuf,
    home: PathBuf,
}

struct Ran {
    code: i32,
    envelope: Value,
    stdout: Vec<String>,
}

impl Ran {
    /// `(file, via)` of every selected test, sorted by file.
    fn tests(&self) -> Vec<(String, String)> {
        let mut tests: Vec<(String, String)> = self.envelope["result"]["tests"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", self.envelope))
            .iter()
            .map(|t| {
                (
                    t["file"].as_str().unwrap().to_string(),
                    t["via"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        tests.sort();
        tests
    }

    fn chain(&self, file: &str) -> Vec<String> {
        let tests = self.envelope["result"]["tests"].as_array().unwrap();
        let test = tests.iter().find(|t| t["file"] == file).unwrap();
        test["chain"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_string())
            .collect()
    }

    fn scope(&self) -> &str {
        self.envelope["result"]["verdict"].as_str().unwrap()
    }

    fn reasons(&self) -> String {
        self.envelope["result"]["completeness"]["fallback_reasons"].to_string()
    }
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=probe",
            "-c",
            "user.email=probe@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

impl Shop {
    fn new(name: &str) -> Shop {
        let top = common::scratch(name);
        let shop = Shop {
            repo: top.join("repo"),
            home: top.join("home"),
        };
        for (path, content) in FILES {
            shop.write(path, content);
        }
        git(&shop.repo, &["init", "-q"]);
        git(&shop.repo, &["add", "-A"]);
        git(&shop.repo, &["commit", "-q", "-m", "base"]);
        shop
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.repo.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn run_in(&self, cwd: &Path, home: &Path, json: &Path, args: &[&str]) -> Ran {
        let output = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
            .arg("--json")
            .arg(json)
            .arg("affected")
            .args(args)
            .current_dir(cwd)
            .env("DOKIMASIA_HOME", home)
            .output()
            .unwrap();
        let envelope = fs::read(json)
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap());
        Ran {
            code: output.status.code().unwrap(),
            envelope: envelope.unwrap_or(Value::Null),
            stdout: String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect(),
        }
    }

    fn run(&self, args: &[&str]) -> Ran {
        let json = self.repo.parent().unwrap().join("result.json");
        self.run_in(&self.repo, &self.home, &json, args)
    }

    /// Every file of the checkout with its content, the git dir included.
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found = Vec::new();
        let mut folders = vec![self.repo.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let content = fs::read(&path).unwrap();
                    found.push((path, content));
                }
            }
        }
        found.sort();
        found
    }
}

#[test]
fn a_source_read_as_text_selects_its_reader_beside_its_importers() {
    let shop = Shop::new("affected-text-source");
    let ran = shop.run(&["src/server.ts"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
    assert_eq!(
        ran.tests(),
        pairs(&[
            ("tests/guard.test.ts", "text"),
            ("tests/unit.test.ts", "import"),
        ])
    );
    let how = ran.chain("tests/guard.test.ts").pop().unwrap();
    assert!(how.contains("src/server.ts"), "{how}");
    assert!(how.contains("tests/guard.test.ts:3"), "{how}");
}

#[test]
fn an_import_is_cited_through_every_file_in_between() {
    let shop = Shop::new("affected-chain");
    let ran = shop.run(&["src/util.ts"]);
    assert_eq!(ran.tests(), pairs(&[("tests/unit.test.ts", "import")]));
    assert_eq!(
        ran.chain("tests/unit.test.ts"),
        ["tests/unit.test.ts", "src/server.ts", "src/util.ts"]
    );
}

#[test]
fn a_config_file_read_by_a_helper_selects_the_tests_of_the_helper() {
    let shop = Shop::new("affected-text-json");
    let ran = shop.run(&["config/settings.json"]);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
    assert_eq!(ran.tests(), pairs(&[("tests/settings.test.ts", "text")]));
    let chain = ran.chain("tests/settings.test.ts");
    assert_eq!(chain[..2], ["tests/settings.test.ts", "tests/_load.ts"]);
}

#[test]
fn a_workflow_file_selects_its_reader_and_what_a_rule_declares() {
    let shop = Shop::new("affected-workflow");
    let read = shop.run(&["ci/build.yml"]);
    assert_eq!(read.tests(), pairs(&[("tests/coverage.test.ts", "text")]));
    let ruled = shop.run(&["ci/release.yml"]);
    assert_eq!(ruled.scope(), "targeted", "{}", ruled.reasons());
    assert_eq!(
        ruled.tests(),
        pairs(&[("tests/tree-shape.test.ts", "rule")])
    );
    assert!(
        ruled
            .stdout
            .iter()
            .any(|l| l.contains("rule: ci/release.yml -> tests/tree-*.test.ts (1)")),
        "{:?}",
        ruled.stdout
    );
}

#[test]
fn a_file_that_decides_resolution_or_a_gate_rule_asks_for_the_gate() {
    let shop = Shop::new("affected-gate");
    for file in [
        "bun.lock",
        "tsconfig.json",
        "package.json",
        "dokimasia.toml",
    ] {
        let ran = shop.run(&[file]);
        assert_eq!(ran.code, 0, "{file}: {}", ran.envelope);
        assert_eq!(ran.scope(), "gate", "{file}");
        assert!(ran.reasons().contains(file), "{file}: {}", ran.reasons());
        assert!(ran.stdout.iter().any(|l| l.contains("(gate)")), "{file}");
    }
}

#[test]
fn symbols_and_wide_readers_are_opt_in() {
    let shop = Shop::new("affected-symbol-wide");
    let plain = shop.run(&["src/orphan.ts"]);
    assert_eq!(plain.tests(), pairs(&[]));
    assert_eq!(
        plain.envelope["result"]["completeness"]["wide_readers"],
        serde_json::json!(["tests/tree-shape.test.ts"])
    );
    assert!(
        plain
            .stdout
            .iter()
            .any(|l| l.contains("wide 1 not included")),
        "{:?}",
        plain.stdout
    );
    let asked = shop.run(&["src/orphan.ts", "--symbol", "serve", "--wide"]);
    assert_eq!(
        asked.tests(),
        pairs(&[
            ("tests/tree-shape.test.ts", "wide"),
            ("tests/unit.test.ts", "symbol"),
        ])
    );
    // `serv` is only a part of an identifier.
    assert_eq!(
        shop.run(&["src/orphan.ts", "--symbol", "serv"]).tests(),
        pairs(&[])
    );
}

#[test]
fn what_the_graph_cannot_see_is_listed_with_its_place() {
    let shop = Shop::new("affected-blind");
    shop.write(
        "tests/blind.test.ts",
        "import { readFileSync } from 'node:fs'\n\
         const name = process.argv[2]\n\
         await import(`../src/${name}`)\n\
         readFileSync(name)\n",
    );
    let ran = shop.run(&["src/util.ts"]);
    let done = &ran.envelope["result"]["completeness"];
    assert_eq!(
        done["unresolved_dynamic_imports"],
        serde_json::json!([{ "file": "tests/blind.test.ts", "line": 3 }])
    );
    assert_eq!(
        done["computed_read_paths"],
        serde_json::json!([{ "file": "tests/blind.test.ts", "line": 4 }])
    );
    assert!(
        done["resolver_contract"]
            .as_str()
            .unwrap()
            .contains("11.25.0")
    );
    assert_eq!(done["cache_epoch"].as_str().unwrap().len(), 32);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
}

#[test]
fn an_import_that_cannot_resolve_counts_only_where_a_test_reaches_it() {
    let shop = Shop::new("affected-reach");
    shop.write("src/lonely.ts", "import './nowhere'\n");
    assert_eq!(shop.run(&["src/util.ts"]).scope(), "targeted");
    shop.write(
        "src/util.ts",
        "import './nowhere'\nexport const limit = 10\n",
    );
    let ran = shop.run(&["src/orphan.ts"]);
    assert_eq!(ran.scope(), "gate");
    assert!(ran.reasons().contains("./nowhere"), "{}", ran.reasons());
}

#[test]
fn a_new_untracked_test_is_selected() {
    let shop = Shop::new("affected-untracked");
    shop.write("tests/new.test.ts", "import '../src/orphan'\n");
    let ran = shop.run(&["src/orphan.ts"]);
    assert_eq!(ran.tests(), pairs(&[("tests/new.test.ts", "import")]));
}

#[test]
fn the_files_of_a_lot_count_as_changed() {
    let shop = Shop::new("affected-lot");
    let frozen = Command::new(env!("CARGO_BIN_EXE_dokimasia"))
        .args(["lot", "freeze", "fix", "src/util.ts"])
        .current_dir(&shop.repo)
        .env("DOKIMASIA_HOME", &shop.home)
        .output()
        .unwrap();
    assert!(frozen.status.success(), "{frozen:?}");
    let ran = shop.run(&["--from-lot", "fix"]);
    assert_eq!(ran.tests(), pairs(&[("tests/unit.test.ts", "import")]));
}

#[test]
fn the_summary_is_bounded_and_nothing_is_written_in_the_checkout() {
    let shop = Shop::new("affected-output");
    let before = shop.snapshot();
    let ran = shop.run(&[
        "src/server.ts",
        "config/settings.json",
        "ci/build.yml",
        "ci/release.yml",
        "bun.lock",
    ]);
    assert_eq!(before, shop.snapshot());
    assert!(ran.stdout.len() <= 20, "{:?}", ran.stdout);
    assert!(
        ran.stdout[0]
            .starts_with("dokimasia affected  bun.lock ci/build.yml ci/release.yml +2 more"),
        "{:?}",
        ran.stdout
    );
    let last = ran.stdout.last().unwrap();
    let verdict = last.strip_prefix("exit 0   verdict ").unwrap();
    let written: Value = serde_json::from_slice(&fs::read(verdict).unwrap()).unwrap();
    assert_eq!(written["schema"], "dokimasia.affected/1");
    assert!(Path::new(verdict).starts_with(shop.home.join("runs")));
}

#[test]
fn what_cannot_be_answered_is_refused_as_usage() {
    let shop = Shop::new("affected-usage");
    for args in [
        &[][..],
        &["src/never.ts"],
        &["src"],
        &["../outside.ts"],
        &["src/util.ts", "--symbol", "a b"],
        &["--from-lot", "absent"],
    ] {
        let ran = shop.run(args);
        assert_eq!(ran.code, 2, "{args:?}: {}", ran.envelope);
    }
    let inside = shop.repo.join("state");
    let json = shop.repo.parent().unwrap().join("home-inside.json");
    let ran = shop.run_in(&shop.repo, &inside, &json, &["src/util.ts"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    let json = shop.repo.join("result.json");
    let ran = shop.run_in(&shop.repo, &shop.home, &json, &["src/util.ts"]);
    assert_eq!(ran.code, 2);
    assert!(!json.exists() && !inside.exists());
}

#[test]
fn a_path_is_read_from_the_cwd_and_in_the_case_of_the_file() {
    let shop = Shop::new("affected-cwd");
    let json = shop.repo.parent().unwrap().join("cwd.json");
    let name = if cfg!(windows) { "Util.ts" } else { "util.ts" };
    let ran = shop.run_in(&shop.repo.join("src"), &shop.home, &json, &[name]);
    assert_eq!(
        ran.envelope["result"]["changed"],
        serde_json::json!(["src/util.ts"])
    );
}
