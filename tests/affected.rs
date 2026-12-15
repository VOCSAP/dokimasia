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
        Shop::with(name, FILES)
    }

    fn with(name: &str, files: &[(&str, &str)]) -> Shop {
        let top = common::scratch(name);
        let shop = Shop {
            repo: top.join("repo"),
            home: top.join("home"),
        };
        for (path, content) in files {
            shop.write(path, content);
        }
        git(&shop.repo, &["init", "-q"]);
        git(&shop.repo, &["add", "-A"]);
        git(&shop.repo, &["commit", "-q", "-m", "base"]);
        shop
    }

    /// The same checkout asked by someone who has no previous graph.
    fn cold(&self, args: &[&str]) -> Ran {
        let top = common::scratch("affected-cold");
        self.run_in(
            &self.repo,
            &top.join("home"),
            &top.join("result.json"),
            args,
        )
    }

    /// A rename or a deletion by the file system, as an edit in progress leaves it.
    fn rename(&self, from: &str, to: &str) {
        fs::rename(self.repo.join(from), self.repo.join(to)).unwrap();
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

#[test]
fn a_renamed_file_keeps_the_tests_that_reached_it() {
    let shop = Shop::new("affected-rename");
    assert_eq!(shop.run(&["src/util.ts"]).scope(), "targeted");
    shop.rename("src/util.ts", "src/limits.ts");
    shop.write(
        "src/server.ts",
        "import { limit } from './limits'\nexport function serve() { return limit }\n",
    );
    let expected = pairs(&[("tests/unit.test.ts", "import")]);
    for round in 0..2 {
        let ran = shop.run(&["src/util.ts"]);
        assert_eq!(ran.scope(), "targeted", "{round}: {}", ran.reasons());
        assert_eq!(ran.tests(), expected, "{round}");
        assert_eq!(
            ran.chain("tests/unit.test.ts"),
            ["tests/unit.test.ts", "src/server.ts", "src/util.ts"]
        );
    }
    let cold = shop.cold(&["src/util.ts"]);
    assert_eq!(cold.scope(), "gate");
    assert!(cold.reasons().contains("src/util.ts"), "{}", cold.reasons());
}

#[test]
fn a_graph_from_another_configuration_is_not_trusted() {
    let shop = Shop::new("affected-epoch");
    let first = shop.run(&["src/util.ts"]);
    shop.write(
        "package.json",
        "{ \"name\": \"shop\", \"type\": \"module\" }\n",
    );
    shop.rename("src/util.ts", "src/limits.ts");
    shop.write(
        "src/server.ts",
        "import { limit } from './limits'\nexport function serve() { return limit }\n",
    );
    let after = shop.run(&["src/util.ts"]);
    assert_eq!(after.scope(), "gate", "{}", after.envelope);
    let epoch = |ran: &Ran| ran.envelope["result"]["completeness"]["cache_epoch"].clone();
    assert_ne!(epoch(&first), epoch(&after));
}

/// Changes of configuration and of the set of files, each asked twice: with the graph of the
/// previous step and with none. A targeted answer must not depend on it.
#[test]
fn a_change_of_configuration_or_topology_answers_as_a_cold_read() {
    let base = r#"{ "compilerOptions": { "paths": { "@lib/*": ["./lib/*"] } } }"#;
    let shop = Shop::with(
        "affected-transitions",
        &[
            ("dokimasia.toml", CONFIG),
            ("tsconfig.json", r#"{ "extends": "./tsconfig.base.json" }"#),
            ("tsconfig.base.json", base),
            ("lib/a.ts", "export const a = 1\n"),
            ("lib/b.ts", "export const b = 1\n"),
            ("lib/c.ts", "export const c = 1\n"),
            ("tests/t1.test.ts", "import '@lib/c'\n"),
        ],
    );
    let imports = |spec: &str| shop.write("tests/t1.test.ts", &format!("import '{spec}'\n"));
    let check = |step: &str, changed: &str, scope: &str| {
        let cold = shop.cold(&[changed]);
        let warm = shop.run(&[changed]);
        assert_eq!(cold.scope(), scope, "{step}: {}", cold.reasons());
        assert_eq!(warm.scope(), scope, "{step}: {}", warm.reasons());
        if scope == "targeted" {
            let expected = pairs(&[("tests/t1.test.ts", "import")]);
            assert_eq!(cold.tests(), expected, "{step}");
            assert_eq!(warm.tests(), expected, "{step}");
        }
    };
    check("start", "lib/c.ts", "targeted");

    shop.write("lib2/c.ts", "export const c = 2\n");
    shop.write(
        "tsconfig.base.json",
        r#"{ "compilerOptions": { "paths": { "@lib/*": ["./lib2/*"] } } }"#,
    );
    check("paths changed in the base", "lib2/c.ts", "targeted");

    shop.write("lib3/c.ts", "export const c = 3\n");
    shop.write(
        "tsconfig.alt.json",
        r#"{ "compilerOptions": { "paths": { "@lib/*": ["./lib3/*"] } } }"#,
    );
    shop.write("tsconfig.json", r#"{ "extends": "./tsconfig.alt.json" }"#);
    check("extends retargeted", "lib3/c.ts", "targeted");

    imports("../lib/missing");
    check("target absent", "lib/a.ts", "gate");
    shop.write("lib/missing.ts", "export const m = 1\n");
    check("target added", "lib/missing.ts", "targeted");

    imports("../lib/b");
    check("before the deletion", "lib/b.ts", "targeted");
    fs::rename(shop.repo.join("lib/b.ts"), shop.repo.join("lib/b.old")).unwrap();
    check("target deleted", "lib/b.ts", "gate");

    imports("../lib/zz");
    shop.write("lib/zz/index.ts", "export const z = 1\n");
    check("directory index added", "lib/zz/index.ts", "targeted");

    shop.write(
        "package.json",
        r##"{ "imports": { "#lib/*": "./lib/*.ts" } }"##,
    );
    imports("#lib/c");
    check("package imports added", "lib/c.ts", "targeted");

    shop.write(
        "tsconfig.json",
        r#"{ "extends": "@tsconfig/not-installed/tsconfig.json" }"#,
    );
    check("extends an unknown package", "lib/c.ts", "gate");

    shop.write("tsconfig.json", r#"{ "compilerOptions": { "paths": "#);
    check("tsconfig truncated", "lib/c.ts", "gate");

    shop.write(
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": "./lib" } }"#,
    );
    imports("c");
    check("base url only", "lib/c.ts", "targeted");
}

#[test]
fn on_a_thousand_files_a_deletion_still_reaches_its_tests() {
    const CHAINS: usize = 60;
    const DEPTH: usize = 10;
    const TESTS: usize = 600;
    let mut files = vec![("dokimasia.toml".to_string(), CONFIG.to_string())];
    for chain in 0..CHAINS {
        for at in 0..DEPTH {
            let next = if at + 1 < DEPTH {
                format!("import './m{}'\n", at + 1)
            } else {
                String::new()
            };
            files.push((
                format!("src/c{chain}/m{at}.ts"),
                format!("{next}export const v{at} = {at}\n"),
            ));
        }
    }
    for test in 0..TESTS {
        files.push((
            format!("tests/t{test}.test.ts"),
            format!("import '../src/c{}/m0'\n", test % CHAINS),
        ));
    }
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let shop = Shop::with("affected-scale", &borrowed);
    let last = "src/c0/m9.ts";
    let first = shop.run(&[last]);
    assert_eq!(first.scope(), "targeted", "{}", first.reasons());
    assert_eq!(first.tests().len(), TESTS / CHAINS);

    fs::rename(shop.repo.join(last), shop.repo.join("src/c0/m9.old")).unwrap();
    shop.write("src/c0/m8.ts", "export const v8 = 8\n");
    let started = std::time::Instant::now();
    let warm = shop.run(&[last]);
    println!(
        "affected with a previous graph on {} files: {} ms",
        files.len(),
        started.elapsed().as_millis()
    );
    assert_eq!(warm.scope(), "targeted", "{}", warm.reasons());
    assert_eq!(warm.tests(), first.tests());
    assert_eq!(shop.cold(&[last]).scope(), "gate");
}

/// The fixture with `run_argv` set to the scripted runner and `lines` added to one test.
fn runnable(name: &str, extra: &str, lines: &str) -> Shop {
    let shop = Shop::new(name);
    let probe = common::probe_exe();
    shop.write(
        "dokimasia.toml",
        &format!(
            "{CONFIG}run_argv = ['{}', 'bun-like', '{{files}}']\n{extra}",
            probe.display()
        ),
    );
    shop.write(
        "tests/unit.test.ts",
        &format!("{lines}import {{ serve }} from '../src/server'\nserve()\n"),
    );
    shop
}

#[test]
fn run_launches_the_selected_files_from_the_root_under_a_disposable_temp() {
    let shop = runnable("affected-run-green", "", "// pass\n// temp\n");
    let json = shop.repo.parent().unwrap().join("run.json");
    let cwd = shop.repo.join("src");
    let ran = shop.run_in(&cwd, &shop.home, &json, &["util.ts", "--run"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let run = &ran.envelope["result"]["run"];
    assert_eq!(run["pass"], 1, "{run}");
    assert_eq!(run["fail"], 0, "{run}");
    let argv = run["argv"].as_array().unwrap();
    assert_eq!(argv.last().unwrap(), "./tests/unit.test.ts");
    assert_eq!(argv.len(), 3);
    let work = ran.envelope["cleanup"]["work_dir"].as_str().unwrap();
    assert_eq!(ran.envelope["cleanup"]["status"], "left");
    assert!(Path::new(work).join("tmp").join("seen").is_file(), "{work}");
    assert!(
        ran.stdout[1].contains("run: 1 files, 1 pass 0 fail, exit 0"),
        "{:?}",
        ran.stdout
    );
    let run_id = ran.envelope["run_id"].as_str().unwrap();
    assert!(
        shop.home
            .join("runs")
            .join(format!("{run_id}.done"))
            .is_file()
    );
}

#[test]
fn the_provider_of_a_run_starts_in_the_project() {
    let shop = runnable("affected-run-provider", "", "// pass\n");
    let top = shop.repo.parent().unwrap();
    let (root, trash) = (top.join("folders"), top.join("trash"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&trash).unwrap();
    let (created, removed) = (top.join("create.cwd"), top.join("remove.cwd"));
    fs::create_dir_all(&shop.home).unwrap();
    fs::write(
        shop.home.join("config.toml"),
        format!(
            "[scratch]\ncreate = ['{probe}', 'scratch-create-cwd', '{}', '{}']\n\
             remove = ['{probe}', 'scratch-remove-cwd', '{}', '{}']\n",
            root.display(),
            created.display(),
            trash.display(),
            removed.display(),
            probe = common::probe_exe().display(),
        ),
    )
    .unwrap();

    let ran = shop.run(&["src/util.ts", "--run"]);

    assert_eq!(ran.code, 0, "{}", ran.envelope);
    let project = fs::canonicalize(&shop.repo).unwrap();
    for file in [&created, &removed] {
        let seen = fs::canonicalize(fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(seen, project, "{}", file.display());
    }
}

#[test]
fn a_red_run_names_its_failures() {
    let shop = runnable(
        "affected-run-red",
        "",
        "// pass\n// fail serves the limit\n",
    );
    let ran = shop.run(&["src/util.ts", "--run"]);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    assert_eq!(ran.envelope["verdict"], "red");
    assert_eq!(
        ran.envelope["result"]["run"]["failures"],
        serde_json::json!([{
            "file": "tests/unit.test.ts",
            "name": "serves the limit",
            "error_lines": ["error: serves the limit broke"],
        }])
    );
    assert!(
        ran.stdout
            .iter()
            .any(|l| l == " fail: tests/unit.test.ts > serves the limit"),
        "{:?}",
        ran.stdout
    );
}

#[test]
fn a_run_past_its_time_is_red_and_says_so() {
    let shop = runnable("affected-run-timeout", "timeout_s = 1\n", "// hang\n");
    let started = std::time::Instant::now();
    let ran = shop.run(&["src/util.ts", "--run"]);
    assert!(started.elapsed().as_secs() < 30);
    assert_eq!(ran.code, 1, "{}", ran.envelope);
    let run = &ran.envelope["result"]["run"];
    assert_eq!(run["reason"], "timeout after 1 s", "{run}");
    assert!(run["exit"].is_null());
}

#[test]
fn run_launches_nothing_on_a_gate_or_on_an_empty_selection() {
    let shop = runnable("affected-run-nothing", "", "// fail never\n");
    let gated = shop.run(&["bun.lock", "--run"]);
    assert_eq!(gated.code, 5, "{}", gated.envelope);
    assert_eq!(gated.envelope["verdict"], "pending");
    assert!(gated.envelope["result"]["run"].is_null());
    assert_eq!(gated.envelope["cleanup"]["status"], "none");
    let empty = shop.run(&["src/orphan.ts", "--run"]);
    assert_eq!(empty.code, 0, "{}", empty.envelope);
    assert!(empty.envelope["result"]["run"].is_null());
    assert!(
        empty.stdout.iter().any(|l| l.contains("nothing run")),
        "{:?}",
        empty.stdout
    );
    assert!(!shop.home.join("work").exists());
}

#[test]
fn run_needs_an_argv_that_takes_the_files() {
    let shop = Shop::new("affected-run-usage");
    assert_eq!(shop.run(&["src/util.ts", "--run"]).code, 2);
    shop.write(
        "dokimasia.toml",
        &format!("{CONFIG}run_argv = ['bun', 'test']\n"),
    );
    assert_eq!(shop.run(&["src/util.ts", "--run"]).code, 2);
    shop.write(
        "dokimasia.toml",
        &format!("{CONFIG}run_argv = ['no-such-runner-here', '{{files}}']\n"),
    );
    let ran = shop.run(&["src/util.ts", "--run"]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    assert!(ran.envelope["result"]["run"]["reason"].is_string());
}

#[test]
fn the_configuration_shown_in_the_readme_is_accepted() {
    let readme = include_str!("../README.md").replace('\r', "");
    let at = readme.find("[affected]\n").unwrap();
    let block = &readme[at..at + readme[at..].find("```").unwrap()];
    let config = dokimasia::config::parse(format!("schema = 1\n{block}").as_bytes()).unwrap();
    let rules = config.affected.unwrap().rules;
    assert!(rules.iter().any(|r| r.when.iter().any(|w| w == "bun.lock")));
}

fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn a_file_monitor_set_in_the_repository_is_never_run() {
    let shop = Shop::new("affected-monitor");
    git(
        &shop.repo,
        &["config", "core.fsmonitor", "echo ran>monitored #"],
    );
    let before = shop.snapshot();
    let ran = shop.run(&["src/util.ts"]);
    assert_eq!(ran.code, 0, "{}", ran.envelope);
    assert_eq!(before, shop.snapshot());
}

#[test]
fn a_file_reached_through_a_link_out_of_the_checkout_asks_for_the_gate() {
    let shop = Shop::new("affected-link");
    let outside = shop.repo.parent().unwrap().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("far.test.ts"), "import '../../src/util'\n").unwrap();
    // cmd reads a forward slash as a switch.
    link_dir(&shop.repo.join("tests").join("far"), &outside);
    let ran = shop.run(&["src/util.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons()
            .contains("tests/far/far.test.ts: leads outside the checkout"),
        "{}",
        ran.reasons()
    );
}

#[test]
fn test_globs_that_match_no_file_are_a_configuration_error() {
    let shop = Shop::new("affected-no-test");
    shop.write(
        "dokimasia.toml",
        &CONFIG.replace("tests/**/*.test.ts", "spec/**/*.test.ts"),
    );
    let ran = shop.run(&["src/util.ts"]);
    assert_eq!(ran.code, 2, "{}", ran.envelope);
    assert!(
        ran.envelope
            .to_string()
            .contains("affected.tests matches no file"),
        "{}",
        ran.envelope
    );
}

#[test]
fn a_deletion_no_earlier_run_saw_asks_for_the_gate_whatever_the_globs() {
    let shop = Shop::new("affected-gone");
    shop.rename("ci/build.yml", "ci/build.old");
    let ran = shop.run(&["ci/build.yml"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(ran.reasons().contains("ci/build.yml"), "{}", ran.reasons());
}

#[test]
fn an_excluded_file_a_test_reaches_asks_for_the_gate() {
    let config = CONFIG.replace("**/node_modules/**", "out/**");
    let shop = Shop::with(
        "affected-excluded",
        &[
            ("dokimasia.toml", config.as_str()),
            ("src/core.ts", "export const core = 1\n"),
            ("out/bridge.js", "export * from '../src/core'\n"),
            ("tests/a.test.ts", "import '../out/bridge.js'\n"),
        ],
    );
    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(ran.reasons().contains("out/bridge.js"), "{}", ran.reasons());
}

#[test]
fn a_manifest_that_cannot_be_read_asks_for_the_gate() {
    let shop = Shop::with(
        "affected-manifest",
        &[
            ("dokimasia.toml", CONFIG),
            ("src/core.ts", "export const core = 1\n"),
            ("packages/lib/package.json", "{ \"name\": \"@acme/lib\", "),
            ("tests/a.test.ts", "import '@acme/lib'\n"),
        ],
    );
    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons().contains("packages/lib/package.json"),
        "{}",
        ran.reasons()
    );

    // A byte order mark is no error, and the name behind it still marks project code.
    shop.write(
        "packages/lib/package.json",
        "\u{feff}{ \"name\": \"@acme/lib\" }",
    );
    let ran = shop.run(&["src/core.ts"]);
    assert!(
        ran.reasons().contains("cannot resolve"),
        "{}",
        ran.reasons()
    );
}

#[test]
fn a_tsconfig_chain_leaving_the_checkout_asks_for_the_gate() {
    let shop = Shop::new("affected-escape");
    let top = shop.repo.parent().unwrap().to_path_buf();
    fs::write(top.join("outside.json"), "{}\n").unwrap();
    shop.write("tsconfig.json", r#"{ "extends": "../outside.json" }"#);
    let ran = shop.run(&["src/util.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons().contains("leads outside the checkout"),
        "{}",
        ran.reasons()
    );

    // A declared one too, and it is not even parsed.
    fs::write(top.join("outside.json"), "{ nonsense").unwrap();
    shop.write("tsconfig.json", "{}");
    shop.write(
        "dokimasia.toml",
        &format!("{CONFIG}tsconfig = [\"../outside.json\"]\n"),
    );
    let ran = shop.run(&["src/util.ts"]);
    assert!(
        ran.reasons()
            .contains("outside.json: leads outside the checkout"),
        "{}",
        ran.reasons()
    );
}

#[test]
fn an_installed_file_of_a_tsconfig_chain_is_part_of_the_epoch() {
    let shop = Shop::with(
        "affected-installed",
        &[
            ("dokimasia.toml", CONFIG),
            (".gitignore", "node_modules/\n"),
            ("tsconfig.json", r#"{ "extends": "base/tsconfig.json" }"#),
            ("node_modules/base/tsconfig.json", "{}"),
            ("src/core.ts", "export const core = 1\n"),
            ("tests/a.test.ts", "import '../src/core'\n"),
        ],
    );
    let epoch = |ran: &Ran| ran.envelope["result"]["completeness"]["cache_epoch"].clone();
    let first = shop.run(&["src/core.ts"]);
    assert_eq!(first.scope(), "targeted", "{}", first.reasons());
    shop.write(
        "node_modules/base/tsconfig.json",
        r#"{ "compilerOptions": { "strict": true } }"#,
    );
    assert_ne!(epoch(&first), epoch(&shop.run(&["src/core.ts"])));
}

#[test]
fn a_run_that_executes_no_test_is_not_green() {
    let shop = runnable("affected-run-empty", "", "");
    let ran = shop.run(&["src/util.ts", "--run"]);
    assert_eq!(ran.code, 3, "{}", ran.envelope);
    let run = &ran.envelope["result"]["run"];
    assert_eq!(run["reason"], "0 tests ran", "{run}");
}

#[test]
fn a_deletion_an_earlier_graph_does_not_know_is_a_change_nobody_imports() {
    let shop = Shop::new("affected-gone-seen");
    assert_eq!(shop.run(&["src/util.ts"]).scope(), "targeted");
    shop.rename("ci/build.yml", "ci/build.old");
    let ran = shop.run(&["ci/build.yml"]);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
    assert_eq!(ran.tests(), pairs(&[("tests/coverage.test.ts", "text")]));
}

#[test]
fn an_import_that_lands_outside_the_checkout_asks_for_the_gate() {
    let config = CONFIG.replace(r#""**/*.ts", "**/*.js", "**/*.json""#, r#""src/*.ts""#);
    let shop = Shop::with(
        "affected-outward",
        &[
            ("dokimasia.toml", config.as_str()),
            ("src/core.ts", "export const core = 1\n"),
            ("tests/linked.test.ts", "import '../src/shared/far'\n"),
            ("tests/climbing.test.ts", "import '../../outside/far'\n"),
            ("tests/installed.test.ts", "import 'pkg'\n"),
        ],
    );
    let top = shop.repo.parent().unwrap().to_path_buf();
    fs::create_dir_all(top.join("outside")).unwrap();
    fs::write(top.join("outside").join("far.ts"), "export const far = 1\n").unwrap();
    link_dir(&shop.repo.join("src").join("shared"), &top.join("outside"));
    // An installed package is not project code, wherever it is installed.
    let package = top.join("node_modules").join("pkg");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("index.js"), "module.exports = 1\n").unwrap();
    fs::write(package.join("package.json"), "{ \"main\": \"index.js\" }").unwrap();

    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    for file in ["tests/linked.test.ts", "tests/climbing.test.ts"] {
        let reason = format!("{file}: line 1:");
        assert!(ran.reasons().contains(&reason), "{}", ran.reasons());
    }
    assert!(!ran.reasons().contains("installed"), "{}", ran.reasons());
}

#[test]
fn an_ignored_tsconfig_that_discovery_reads_is_part_of_the_epoch() {
    let config = CONFIG.replace("tests/**/*.test.ts", "app/*.test.ts");
    let alias = r#"{ "compilerOptions": { "paths": { "@x/*": ["./lib/*"] } } }"#;
    let shop = Shop::with(
        "affected-ignored",
        &[
            ("dokimasia.toml", config.as_str()),
            (".gitignore", "app/tsconfig.json\n"),
            ("app/tsconfig.json", alias),
            ("app/lib/a.ts", "export const a = 1\n"),
            ("app/use.test.ts", "import '@x/a'\n"),
        ],
    );
    let epoch = |ran: &Ran| ran.envelope["result"]["completeness"]["cache_epoch"].clone();
    let first = shop.run(&["app/lib/a.ts"]);
    assert_eq!(first.tests(), pairs(&[("app/use.test.ts", "import")]));
    shop.write(
        "app/tsconfig.json",
        &alias.replace(r#""paths""#, r#""strict": true, "paths""#),
    );
    assert_ne!(epoch(&first), epoch(&shop.run(&["app/lib/a.ts"])));
}

#[test]
fn a_tsconfig_above_a_checkout_that_has_none_asks_for_the_gate() {
    let shop = Shop::with(
        "affected-above",
        &[
            ("dokimasia.toml", CONFIG),
            ("lib/a.ts", "export const a = 1\n"),
            ("tests/a.test.ts", "import '@up/a'\n"),
        ],
    );
    fs::write(
        shop.repo.parent().unwrap().join("tsconfig.json"),
        r#"{ "compilerOptions": { "paths": { "@up/*": ["./repo/lib/*"] } } }"#,
    )
    .unwrap();
    let ran = shop.run(&["lib/a.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons()
            .contains("tsconfig.json: leads outside the checkout"),
        "{}",
        ran.reasons()
    );
}

/// A checkout nested in another project: discovery climbs past the root for a file its own
/// `tsconfig` does not compile.
#[test]
fn a_tsconfig_above_a_checkout_that_has_its_own_is_neither_read_nor_a_reason() {
    let shop = Shop::with(
        "affected-nested",
        &[
            ("dokimasia.toml", CONFIG),
            ("tsconfig.json", "{}\n"),
            ("lib/a.ts", "export const a = 1\n"),
            ("tests/_old.js", "import '../lib/a'\n"),
            ("tests/a.test.ts", "import './_old.js'\n"),
        ],
    );
    let above = shop.repo.parent().unwrap().join("tsconfig.json");
    fs::write(&above, "{ nonsense").unwrap();
    let first = shop.run(&["lib/a.ts"]);
    assert_eq!(first.scope(), "targeted", "{}", first.reasons());
    assert_eq!(first.tests(), pairs(&[("tests/a.test.ts", "import")]));
}

#[test]
fn a_referenced_tsconfig_outside_the_checkout_asks_for_the_gate() {
    let shop = Shop::new("affected-reference");
    let outside = shop.repo.parent().unwrap().join("other");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("tsconfig.json"), "{}\n").unwrap();
    shop.write(
        "tsconfig.json",
        r#"{ "references": [{ "path": "../other" }] }"#,
    );
    let ran = shop.run(&["src/util.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons()
            .contains("tsconfig.json: leads outside the checkout"),
        "{}",
        ran.reasons()
    );
}

/// A project whose root `tsconfig.json` only references `reference`, with `lib/build.json`
/// holding `build` and one test importing `spec`.
fn referencing(name: &str, reference: &str, build: &str, spec: &str) -> Shop {
    let root = format!(r#"{{ "files": [], "references": [{{ "path": "{reference}" }}] }}"#);
    let test = format!("import '{spec}'\n");
    Shop::with(
        name,
        &[
            ("dokimasia.toml", CONFIG),
            ("tsconfig.json", root.as_str()),
            ("lib/build.json", build),
            ("lib/src/x.ts", "export const x = 1\n"),
            ("lib/src/use.ts", "import '@lib/x'\n"),
            ("tests/a.test.ts", test.as_str()),
        ],
    )
}

const ALIASED: &str = r#"{ "compilerOptions": { "paths": { "@lib/*": ["./src/*"] } } }"#;

#[test]
fn an_alias_of_a_referenced_tsconfig_of_any_name_is_project_code() {
    // The test sits outside the referenced project, where its alias does not apply.
    let shop = referencing("affected-ref-alias", "./lib/build.json", ALIASED, "@lib/x");
    let ran = shop.run(&["lib/src/x.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons().contains(r#"cannot resolve \"@lib/x\""#),
        "{}",
        ran.reasons()
    );
}

#[test]
fn a_reference_that_is_not_there_asks_for_the_gate() {
    let shop = referencing(
        "affected-ref-missing",
        "./lib/biuld.json",
        ALIASED,
        "../lib/src/use",
    );
    let ran = shop.run(&["lib/src/x.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons()
            .contains(r#"references \"./lib/biuld.json\" is not there"#),
        "{}",
        ran.reasons()
    );
}

#[test]
fn a_referenced_tsconfig_that_does_not_parse_asks_for_the_gate() {
    let shop = referencing(
        "affected-ref-unparsable",
        "./lib/build.json",
        "{ \"compilerOptions\": ",
        "../lib/src/use",
    );
    let ran = shop.run(&["lib/src/x.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(ran.reasons().contains("build.json: "), "{}", ran.reasons());
}

#[test]
fn a_reference_is_read_as_a_folder_or_without_extension_and_may_close_a_cycle() {
    let back = r#"{ "compilerOptions": { "paths": { "@lib/*": ["./src/*"] } }, "references": [{ "path": ".." }] }"#;
    for (name, reference) in [
        ("affected-ref-bare", "./lib/build"),
        ("affected-ref-folder", "./lib"),
    ] {
        let shop = referencing(name, reference, back, "../lib/src/use");
        if reference == "./lib" {
            shop.write("lib/tsconfig.json", back);
        }
        let ran = shop.run(&["lib/src/x.ts"]);
        assert_eq!(ran.scope(), "targeted", "{name}: {}", ran.reasons());
        assert_eq!(
            ran.tests(),
            pairs(&[("tests/a.test.ts", "import")]),
            "{name}"
        );
    }
}

#[test]
fn a_workflow_glob_rule_adds_its_tests_for_a_changed_workflow() {
    let config = CONFIG.replace(
        r#"{ when = ["ci/release.yml"], add = ["tests/tree-*.test.ts"] },"#,
        r#"{ when = [".github/workflows/**"], add = ["tests/ci-*.test.ts"] },"#,
    );
    let shop = Shop::with(
        "affected-workflow-rule",
        &[
            ("dokimasia.toml", config.as_str()),
            (".github/workflows/build.yml", "name: build\n"),
            ("tests/ci-glob.test.ts", "export const checked = 1\n"),
        ],
    );
    shop.write(".github/workflows/build.yml", "name: built\n");
    let ran = shop.run(&[".github/workflows/build.yml"]);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
    assert_eq!(ran.tests(), pairs(&[("tests/ci-glob.test.ts", "rule")]));
}

#[test]
fn a_manifest_the_resolver_reads_is_part_of_the_epoch_unless_installed() {
    let shop = Shop::with(
        "affected-manifest-read",
        &[
            ("dokimasia.toml", CONFIG),
            (".gitignore", "generated/\nnode_modules/\n"),
            ("generated/package.json", r#"{ "main": "./a.ts" }"#),
            ("generated/a.ts", "export const a = 1\n"),
            ("node_modules/pkg/package.json", r#"{ "main": "index.js" }"#),
            ("node_modules/pkg/index.js", "module.exports = 1\n"),
            ("src/core.ts", "export const core = 1\n"),
            ("tests/a.test.ts", "import '../generated'\nimport 'pkg'\n"),
        ],
    );
    let epoch = |ran: &Ran| ran.envelope["result"]["completeness"]["cache_epoch"].clone();
    let first = shop.run(&["src/core.ts"]);
    assert_eq!(first.scope(), "targeted", "{}", first.reasons());
    shop.write(
        "node_modules/pkg/package.json",
        r#"{ "main": "index.js", "version": "2.0.0" }"#,
    );
    assert_eq!(epoch(&first), epoch(&shop.run(&["src/core.ts"])));
    shop.write(
        "generated/package.json",
        r#"{ "main": "./a.ts", "private": true }"#,
    );
    assert_ne!(epoch(&first), epoch(&shop.run(&["src/core.ts"])));
}

#[test]
fn a_manifest_above_the_checkout_that_the_resolver_would_read_asks_for_the_gate() {
    let shop = Shop::with(
        "affected-manifest-above",
        &[
            ("dokimasia.toml", CONFIG),
            ("src/core.ts", "export const core = 1\n"),
            ("tests/a.test.ts", "import '../src/core'\n"),
        ],
    );
    fs::write(
        shop.repo.parent().unwrap().join("package.json"),
        r#"{ "name": "above" }"#,
    )
    .unwrap();
    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons()
            .contains("package.json: leads outside the checkout"),
        "{}",
        ran.reasons()
    );
}

#[test]
fn a_tsconfig_the_resolver_cannot_decode_asks_for_the_gate() {
    let config = CONFIG.replace("tests/**/*.test.ts", "app/*.test.ts");
    let shop = Shop::with(
        "affected-undecodable",
        &[
            ("dokimasia.toml", config.as_str()),
            (".gitignore", "app/tsconfig.json\n"),
            ("app/lib/a.ts", "export const a = 1\n"),
            ("app/use.test.ts", "import './lib/a'\n"),
        ],
    );
    fs::write(shop.repo.join("app").join("tsconfig.json"), b"\xff\xfe{}").unwrap();
    let ran = shop.run(&["app/lib/a.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons().contains("tsconfig.json: "),
        "{}",
        ran.reasons()
    );
}

#[test]
fn a_resolution_that_fails_on_something_else_than_a_missing_file_asks_for_the_gate() {
    let shop = Shop::with(
        "affected-failure",
        &[
            ("dokimasia.toml", CONFIG),
            (".gitignore", "node_modules/\n"),
            ("node_modules/pkg/package.json", "{ nonsense"),
            ("src/core.ts", "export const core = 1\n"),
            (
                "tests/a.test.ts",
                "import 'pkg'\nimport 'not-installed'\nimport 'node:fs'\nimport '../src/core'\n",
            ),
        ],
    );
    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    let reasons = ran.reasons();
    assert!(
        reasons.contains("tests/a.test.ts: cannot resolve \\\"pkg\\\""),
        "{reasons}"
    );
    assert!(!reasons.contains("not-installed"), "{reasons}");
    assert!(!reasons.contains("node:fs"), "{reasons}");
}

/// Its own `tsconfig` cannot be read, so nothing of the project stands in for the one above.
#[test]
fn a_tsconfig_above_a_checkout_whose_own_cannot_be_read_is_a_reason() {
    let shop = Shop::with(
        "affected-own-broken",
        &[
            ("dokimasia.toml", CONFIG),
            (".gitignore", "tsconfig.json\n"),
            ("lib/a.ts", "export const a = 1\n"),
            ("tests/a.test.ts", "import '../lib/a'\n"),
        ],
    );
    fs::write(shop.repo.join("tsconfig.json"), b"\xff\xfe{}").unwrap();
    fs::write(shop.repo.parent().unwrap().join("tsconfig.json"), "{}\n").unwrap();
    let ran = shop.run(&["lib/a.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons()
            .contains("tsconfig.json: leads outside the checkout"),
        "{}",
        ran.reasons()
    );
}

/// Exports a type only, so that nothing resolves under the conditions of a run.
const TYPES_ONLY: &str =
    r#"{ "name": "@acme/lib", "exports": { ".": { "types": "./index.d.ts" } } }"#;

fn typed(name: &str, package: &str) -> Shop {
    Shop::with(
        name,
        &[
            ("dokimasia.toml", CONFIG),
            (".gitignore", "node_modules/\n"),
            (&format!("{package}/package.json"), TYPES_ONLY),
            (&format!("{package}/index.d.ts"), "export type A = 1\n"),
            ("src/core.ts", "export const core = 1\n"),
            (
                "tests/a.test.ts",
                "import type { A } from '@acme/lib'\nimport '../src/core'\n",
            ),
        ],
    )
}

#[test]
fn an_installed_package_with_nothing_to_run_is_no_reason_for_the_gate() {
    let shop = typed("affected-types-installed", "node_modules/@acme/lib");
    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
    assert_eq!(ran.tests(), pairs(&[("tests/a.test.ts", "import")]));
}

#[test]
fn a_linked_workspace_package_with_nothing_to_run_asks_for_the_gate() {
    let shop = typed("affected-types-linked", "packages/lib");
    let installed = shop.repo.join("node_modules").join("@acme");
    fs::create_dir_all(&installed).unwrap();
    link_dir(
        &installed.join("lib"),
        &shop.repo.join("packages").join("lib"),
    );
    let ran = shop.run(&["src/core.ts"]);
    assert_eq!(ran.scope(), "gate", "{}", ran.envelope);
    assert!(
        ran.reasons().contains("is not exported"),
        "{}",
        ran.reasons()
    );
}

#[test]
fn a_root_test_using_the_alias_of_a_sub_folder_is_targeted() {
    let config = format!("{CONFIG}tsconfig = [\"app/tsconfig.web.json\"]\n");
    let shop = Shop::with(
        "affected-borrowed",
        &[
            ("dokimasia.toml", config.as_str()),
            (
                "app/tsconfig.web.json",
                r#"{ "compilerOptions": { "paths": { "@app/*": ["./src/*"] } } }"#,
            ),
            (
                "app/src/list.ts",
                "import './item'\nexport const list = []\n",
            ),
            ("app/src/item.ts", "export const item = 1\n"),
            (
                "tests/list.test.ts",
                "mock.module('@app/list', () => ({}))\n",
            ),
            ("tests/direct.test.ts", "import '../app/src/item'\n"),
        ],
    );
    let certainty = |ran: &Ran, file: &str| {
        let tests = ran.envelope["result"]["tests"].as_array().unwrap();
        let test = tests.iter().find(|t| t["file"] == file).unwrap();
        test["certainty"].as_str().unwrap().to_string()
    };
    // One borrowed edge anywhere in the chain is enough to doubt it.
    let through = shop.run(&["app/src/item.ts"]);
    assert_eq!(certainty(&through, "tests/list.test.ts"), "probable");
    assert_eq!(certainty(&through, "tests/direct.test.ts"), "certain");
    let ran = shop.run(&["app/src/list.ts"]);
    assert_eq!(ran.scope(), "targeted", "{}", ran.reasons());
    assert_eq!(ran.tests(), pairs(&[("tests/list.test.ts", "import")]));
    assert_eq!(certainty(&ran, "tests/list.test.ts"), "probable");
    // An edge only the previous run knows stays as doubtful as it was.
    shop.rename("app/src/list.ts", "app/src/list.old");
    let gone = shop.run(&["app/src/list.ts"]);
    assert_eq!(certainty(&gone, "tests/list.test.ts"), "probable");
    let done = &ran.envelope["result"]["completeness"];
    assert_eq!(done["alias_fallbacks"], 1, "{done}");
    assert!(
        done["non_guarantees"]
            .to_string()
            .contains("another folder"),
        "{done}"
    );
}
