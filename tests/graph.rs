mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use dokimasia::glob::Globs;
use dokimasia::graph::{self, Graph, Inputs, Node};

struct Project {
    root: PathBuf,
    files: Vec<String>,
}

impl Project {
    fn new(name: &str, files: &[(&str, &str)]) -> Project {
        let root = common::scratch(name);
        for (path, content) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            fs::write(path, content).expect("write");
        }
        let files = files.iter().map(|(path, _)| path.to_string()).collect();
        Project { root, files }
    }

    /// Entries are the files under `tests/`, so everything else is reached through an import.
    fn graph(&self, exclude: &[&str], tsconfigs: &[&str]) -> Graph {
        let owned = |items: &[&str]| items.iter().map(|i| i.to_string()).collect::<Vec<_>>();
        let entries: Vec<String> = self
            .files
            .iter()
            .filter(|f| f.contains("tests/"))
            .cloned()
            .collect();
        graph::build(&Inputs {
            root: &self.root,
            files: &self.files,
            entries: &entries,
            exclude: &Globs::new("exclude", &owned(exclude)).expect("globs"),
            tsconfigs: &owned(tsconfigs),
            read_calls: &[],
            trusted: &self.root,
            symbols: &[],
        })
        .expect("graph")
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|i| i.to_string()).collect()
}

fn node<'a>(graph: &'a Graph, file: &str) -> &'a Node {
    graph
        .nodes
        .get(file)
        .unwrap_or_else(|| panic!("no node {file} in {:?}", graph.nodes.keys()))
}

#[test]
fn a_file_gone_since_it_was_listed_breaks_the_graph() {
    let mut project = Project::new("graph-gone", &[("tests/a.test.ts", "")]);
    project.files.push("tests/gone.test.ts".to_string());
    let graph = project.graph(&[], &[]);
    assert_eq!(graph.broken.len(), 1, "{:?}", graph.broken);
    assert!(
        graph.broken[0].starts_with("tests/gone.test.ts: "),
        "{:?}",
        graph.broken
    );
}

#[test]
fn every_literal_way_of_pulling_a_file_in_makes_an_edge() {
    let project = Project::new(
        "graph-forms",
        &[
            (
                "tests/all.test.ts",
                "import a from '../src/a'\n\
                 export { b } from '../src/b'\n\
                 export * from '../src/c'\n\
                 const d = require('../src/d')\n\
                 const e = await import(`../src/e`)\n\
                 mock.module('../src/f', () => ({}))\n\
                 require.resolve('../src/g')\n\
                 type H = import('../src/h').H\n\
                 import i = require('../src/i')\n\
                 import data from '../src/data.json'\n",
            ),
            ("src/a.ts", "import { z } from './z'\nexport default z\n"),
            ("src/b.ts", "export const b = 1\n"),
            ("src/c.ts", "export const c = 1\n"),
            ("src/d.js", "module.exports = 1\n"),
            ("src/e.tsx", "export const e = <p />\n"),
            ("src/f.ts", "export const f = 1\n"),
            ("src/g.ts", "export const g = 1\n"),
            ("src/h.ts", "export type H = 1\n"),
            ("src/i.ts", "export = 1\n"),
            ("src/z.ts", "export const z = 1\n"),
            ("src/data.json", "{}\n"),
        ],
    );
    let graph = project.graph(&[], &[]);
    let test = node(&graph, "tests/all.test.ts");
    assert_eq!(
        test.imports,
        set(&[
            "src/a.ts",
            "src/b.ts",
            "src/c.ts",
            "src/d.js",
            "src/data.json",
            "src/e.tsx",
            "src/f.ts",
            "src/g.ts",
            "src/h.ts",
            "src/i.ts",
        ])
    );
    assert!(test.unresolved.is_empty(), "{:?}", test.unresolved);
    assert_eq!(test.parse_error, None);
    assert_eq!(node(&graph, "src/a.ts").imports, set(&["src/z.ts"]));
}

#[test]
fn a_computed_specifier_is_a_located_blind_spot_and_no_edge() {
    let project = Project::new(
        "graph-computed",
        &[
            (
                "tests/a.test.ts",
                "const n = 'x'\nawait import(`../src/${n}`)\n\nrequire(n)\n",
            ),
            ("src/x.ts", "export const x = 1\n"),
        ],
    );
    let graph = project.graph(&[], &[]);
    let test = node(&graph, "tests/a.test.ts");
    assert_eq!(test.computed, vec![2, 4]);
    assert!(test.imports.is_empty());
}

#[test]
fn a_specifier_written_for_the_output_reaches_the_source() {
    let project = Project::new(
        "graph-ts-ext",
        &[
            (
                "tests/a.test.ts",
                "import '../src/a.js'\nimport type { T } from '../src/types'\n",
            ),
            ("src/a.ts", "export const a = 1\n"),
            ("src/types.d.ts", "export type T = 1\n"),
        ],
    );
    let test = project.graph(&[], &[]);
    let test = node(&test, "tests/a.test.ts");
    assert_eq!(test.imports, set(&["src/a.ts", "src/types.d.ts"]));
    assert!(test.unresolved.is_empty(), "{:?}", test.unresolved);
}

#[test]
fn aliases_resolve_through_the_nearest_and_the_declared_tsconfig() {
    let project = Project::new(
        "graph-alias",
        &[
            (
                "tsconfig.json",
                "{ // comment\n \"compilerOptions\": { \"paths\": { \"@lib/*\": [\"./lib/*\"] } }, }\n",
            ),
            (
                "app/tsconfig.web.json",
                "{ \"compilerOptions\": { \"paths\": { \"@web/*\": [\"./src/*\"] } } }\n",
            ),
            ("tests/a.test.ts", "import '@lib/one'\n"),
            ("app/tests/b.test.ts", "import '@web/two'\n"),
            ("lib/one.ts", "export const one = 1\n"),
            ("app/src/two.ts", "export const two = 2\n"),
        ],
    );
    let graph = project.graph(&[], &["app/tsconfig.web.json"]);
    assert_eq!(graph.broken, Vec::<String>::new());
    assert_eq!(
        node(&graph, "tests/a.test.ts").imports,
        set(&["lib/one.ts"])
    );
    assert_eq!(
        node(&graph, "app/tests/b.test.ts").imports,
        set(&["app/src/two.ts"])
    );
}

#[test]
fn only_a_specifier_naming_project_code_is_reported_unresolved() {
    let project = Project::new(
        "graph-unresolved",
        &[
            (
                "tsconfig.json",
                "{ \"compilerOptions\": { \"paths\": { \"@lib/*\": [\"./lib/*\"], \"*\": [\"./types/*\"] } } }\n",
            ),
            (
                "packages/util/package.json",
                "{ \"name\": \"@acme/util\" }\n",
            ),
            (
                "tests/a.test.ts",
                "import './gone'\n\
                 import '@lib/gone'\n\
                 import '@acme/util/sub'\n\
                 import '#internal/gone'\n\
                 import 'left-pad'\n\
                 import { test } from 'bun:test'\n\
                 import fs from 'node:fs'\n",
            ),
        ],
    );
    let graph = project.graph(&[], &[]);
    let test = node(&graph, "tests/a.test.ts");
    let lines: Vec<&str> = test
        .unresolved
        .iter()
        .map(|u| u.split(':').next().expect("line"))
        .collect();
    assert_eq!(
        lines,
        ["line 1", "line 2", "line 3", "line 4"],
        "{:?}",
        test.unresolved
    );
    assert!(test.imports.is_empty());
}

#[test]
fn a_file_that_does_not_parse_says_so() {
    let project = Project::new(
        "graph-parse",
        &[
            ("tests/a.test.ts", "import '../src/bad'\n"),
            ("src/bad.ts", "const = = 1\n"),
        ],
    );
    let graph = project.graph(&[], &[]);
    assert!(node(&graph, "src/bad.ts").parse_error.is_some());
}

#[test]
fn an_excluded_target_keeps_its_edge_and_is_not_followed() {
    let project = Project::new(
        "graph-exclude",
        &[
            ("tests/a.test.ts", "import '../out/built'\n"),
            ("out/built.js", "import './gone'\n"),
        ],
    );
    let graph = project.graph(&["out/**"], &[]);
    assert_eq!(
        node(&graph, "tests/a.test.ts").imports,
        set(&["out/built.js"])
    );
    assert!(!graph.nodes.contains_key("out/built.js"));
}

#[cfg(windows)]
#[test]
fn an_import_in_another_case_reaches_the_file_under_its_own_name() {
    let project = Project::new(
        "graph-case",
        &[
            ("tests/a.test.ts", "import '../SRC/Lib'\n"),
            ("src/lib.ts", "export const l = 1\n"),
        ],
    );
    let graph = project.graph(&[], &[]);
    assert_eq!(
        node(&graph, "tests/a.test.ts").imports,
        set(&["src/lib.ts"])
    );
}

#[test]
fn a_broken_tsconfig_chain_is_reported_for_the_whole_project() {
    for (name, config) in [
        ("file", "{ \"extends\": \"./gone.json\" }"),
        (
            "package",
            "{ \"extends\": \"@tsconfig/absent/tsconfig.json\" }",
        ),
        ("array", "{ \"extends\": [\"./base\", \"./gone\"] }"),
        ("syntax", "{ \"compilerOptions\": "),
    ] {
        let project = Project::new(
            &format!("graph-broken-{name}"),
            &[
                ("tsconfig.json", config),
                ("base.json", "{}"),
                ("tests/a.test.ts", "export {}\n"),
            ],
        );
        let graph = project.graph(&[], &[]);
        assert_eq!(graph.broken.len(), 1, "{name}: {:?}", graph.broken);
        assert!(
            graph.broken[0].starts_with("tsconfig.json"),
            "{:?}",
            graph.broken
        );
    }
}

#[test]
fn a_complete_chain_through_an_installed_package_is_not_broken() {
    let project = Project::new(
        "graph-chain",
        &[
            ("tsconfig.json", "{ \"extends\": \"@acme/tsconfig\" }"),
            (
                "node_modules/@acme/tsconfig/tsconfig.json",
                "{ \"extends\": \"./base\" }",
            ),
            ("node_modules/@acme/tsconfig/base.json", "{}"),
            ("tests/a.test.ts", "export {}\n"),
        ],
    );
    assert_eq!(project.graph(&[], &[]).broken, Vec::<String>::new());
}

#[test]
fn a_declared_tsconfig_that_is_not_there_is_broken() {
    let project = Project::new("graph-declared", &[("tests/a.test.ts", "export {}\n")]);
    let graph = project.graph(&[], &["tsconfig.web.json"]);
    assert_eq!(graph.broken.len(), 1, "{:?}", graph.broken);
}

#[test]
fn an_alias_of_another_folder_reaches_every_file_it_may_name() {
    let paths = |dir: &str| {
        format!("{{ \"compilerOptions\": {{ \"paths\": {{ \"@x/*\": [\"./{dir}/*\"] }} }} }}\n")
    };
    let (app, tools) = (paths("src"), paths("lib"));
    let project = Project::new(
        "graph-borrowed",
        &[
            ("app/tsconfig.web.json", &app),
            ("tools/tsconfig.web.json", &tools),
            ("tests/a.test.ts", "mock.module('@x/one', () => ({}))\n"),
            ("app/src/one.ts", "export const a = 1\n"),
            ("tools/lib/one.ts", "export const t = 1\n"),
        ],
    );
    let graph = project.graph(&[], &["app/tsconfig.web.json", "tools/tsconfig.web.json"]);
    let test = node(&graph, "tests/a.test.ts");
    assert_eq!(test.imports, set(&["app/src/one.ts", "tools/lib/one.ts"]));
    assert!(test.unresolved.is_empty(), "{:?}", test.unresolved);
}
