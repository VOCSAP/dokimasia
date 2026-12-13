//! `affected`: the tests a set of changed files reaches, by level of certainty.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Serialize;

use crate::config::{self, Affected, Config};
use crate::contract::{ExitCode, Failure, Project, TOOL_VERSION};
use crate::git_source::Source;
use crate::glob::Globs;
use crate::graph::{self, Graph};
use crate::incidence::{self, Incidence};
use crate::select::{self, Selection};
use crate::selected_run::{self, RunReport};
use crate::{lot, state, temp};

pub const KIND: &str = "affected";

/// What the graph covers, so a reader knows what `certain` rests on.
const RESOLVER_CONTRACT: &str = "oxc_parser 0.162.0 and oxc_resolver 11.25.0: literal import, \
     export-from, require, import() and mock.module; tsconfig discovery plus the declared \
     tsconfig files";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Targeted,
    /// The list cannot be trusted: run the whole gate.
    Gate,
}

/// Strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    Import,
    Text,
    Symbol,
    Rule,
    Wide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Certainty {
    Certain,
    Probable,
    Declared,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Selected {
    pub file: String,
    pub via: Via,
    pub certainty: Certainty,
    /// From the test to what selects it.
    pub chain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Location {
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Completeness {
    pub files_scanned: usize,
    pub parse_errors: Vec<String>,
    pub resolver_contract: String,
    /// Changes with the configuration or the set of files.
    pub cache_epoch: String,
    pub fallback_reasons: Vec<String>,
    pub unresolved_dynamic_imports: Vec<Location>,
    pub computed_read_paths: Vec<Location>,
    /// Aliases that only the `tsconfig` of another folder resolves.
    pub alias_fallbacks: usize,
    pub wide_readers: Vec<String>,
    pub guarantees: Vec<String>,
    pub non_guarantees: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AffectedResult {
    pub changed: Vec<String>,
    pub verdict: Scope,
    pub tests: Vec<Selected>,
    pub completeness: Completeness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunReport>,
}

pub struct Target<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
    pub project: &'a Project,
}

#[derive(Debug, Default)]
pub struct Request {
    pub files: Vec<PathBuf>,
    pub from_lot: Option<String>,
    pub symbols: Vec<String>,
    pub wide: bool,
    /// The tests are to be run afterwards.
    pub run: bool,
}

pub struct Report {
    pub result: AffectedResult,
    pub lines: Vec<String>,
    pub warnings: Vec<String>,
}

fn usage(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Usage, reason)
}

/// Reads the project and writes nothing in it.
pub fn run(target: &Target, cwd: &Path, request: &Request) -> Result<Report, Failure> {
    let affected = target
        .config
        .affected
        .as_ref()
        .ok_or_else(|| usage("dokimasia.toml has no [affected] section"))?;
    if affected.tests.is_empty() {
        return Err(usage("affected.tests is empty"));
    }
    if request.run {
        selected_run::check(affected)?;
    }
    if let Some(symbol) = request
        .symbols
        .iter()
        .find(|s| s.is_empty() || !s.chars().all(is_word))
    {
        return Err(usage(format!("--symbol {symbol:?}: not an identifier")));
    }
    let home = state::home()?;
    let source = Source::open(target.root)?;
    if temp::resolved(&home).starts_with(temp::resolved(source.root())) {
        return Err(usage(format!(
            "DOKIMASIA_HOME {} is inside the source checkout",
            home.display()
        )));
    }

    let prefix = lot::project_prefix(&source, target.root)?;
    let listed: BTreeSet<String> = lot::under_prefix(source.listed_files()?, &prefix)
        .iter()
        .map(|path| lot::slash_path(path))
        .collect();
    let files: Vec<String> = listed
        .iter()
        .filter(|file| target.root.join(file).is_file())
        .cloned()
        .collect();

    let mut named: Vec<PathBuf> = request.files.iter().map(|f| cwd.join(f)).collect();
    if let Some(name) = &request.from_lot {
        let store = lot::Store {
            dir: home.join("lots"),
            project_id: target.project.id.clone(),
        };
        let manifest = lot::load(&store, name)?;
        named.extend(manifest.files.iter().map(|f| target.root.join(&f.path)));
    }
    if named.is_empty() {
        return Err(usage("name at least one changed file, or --from-lot"));
    }
    let canonical = fs::canonicalize(target.root).map_err(|e| {
        Failure::new(
            ExitCode::Environment,
            format!("{}: {e}", target.root.display()),
        )
    })?;
    let mut changed = BTreeSet::new();
    let mut gone = Vec::new();
    for path in &named {
        let relative = lot::slash_path(&lot::relative_to_root(target.root, path)?);
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => {
                return Err(usage(format!("{relative}: a directory, name its files")));
            }
            // The case of the file system, not the one typed.
            Ok(_) => {
                changed.insert(graph::project_relative(&canonical, path).unwrap_or(relative));
            }
            Err(_) => {
                gone.push(relative.clone());
                changed.insert(relative);
            }
        }
    }
    let changed: Vec<String> = changed.into_iter().collect();

    let exclude = Globs::new("affected.exclude", &affected.exclude)?;
    let test_globs = Globs::new("affected.tests", &affected.tests)?;
    let helpers = Globs::new("affected.helpers", &affected.helpers)?;
    let sources = Globs::new("affected.sources", &affected.sources)?;
    let wide = Globs::new("affected.wide_readers", &affected.wide_readers)?;
    let kept: Vec<&String> = files.iter().filter(|f| !exclude.matches(f)).collect();
    let entries: Vec<String> = kept
        .iter()
        .filter(|f| test_globs.matches(f) || helpers.matches(f) || sources.matches(f))
        .map(|f| f.to_string())
        .collect();
    let tests: BTreeSet<String> = kept
        .iter()
        .filter(|f| test_globs.matches(f))
        .map(|f| f.to_string())
        .collect();
    // An empty selection would then pass for "no test is concerned".
    if tests.is_empty() {
        return Err(usage(format!(
            "affected.tests matches no file: {}",
            affected.tests.join(", ")
        )));
    }
    let mut warnings = Vec::new();
    let graph = graph::build(&graph::Inputs {
        root: target.root,
        files: &files,
        entries: &entries,
        exclude: &exclude,
        tsconfigs: &affected.tsconfig,
        read_calls: &affected.text_read_calls,
    })?;

    let configuration = configuration(target.root, affected, &graph);
    let graph_path = incidence::path(&home, &target.project.id);
    let previous = incidence::load(&graph_path, &configuration);
    for file in &gone {
        let known = listed.contains(file)
            || previous.as_ref().is_some_and(|p| p.knows(file))
            || source
                .cat_file("HEAD", &lot::slash_path(&prefix.join(file)))
                .is_ok();
        if !known {
            return Err(usage(format!(
                "{file}: no such file, on disk, tracked, in HEAD or seen before"
            )));
        }
    }
    let Selection {
        tests: selected,
        gate: mut reasons,
        parse_errors,
        computed_imports,
        computed_reads,
        alias_fallbacks,
        wide_readers,
        rule_hits,
    } = select::select(&select::Inputs {
        graph: &graph,
        previous: previous.as_ref().map(|p| &p.imports),
        changed: &changed,
        tests: &tests,
        files: &files,
        helpers: &helpers,
        rules: &affected.rules,
        wide: &wide,
        include_wide: request.wide,
        mentions: &mentions(target.root, &tests, &request.symbols),
    })?;
    // A file that could be imported and that no earlier run saw: its importers are unknown.
    reasons.extend(
        gone.iter()
            .filter(|file| {
                !exclude.matches(file)
                    && !test_globs.matches(file)
                    && (sources.matches(file) || helpers.matches(file))
                    && !previous.as_ref().is_some_and(|p| p.knows(file))
            })
            .map(|file| format!("{file}: gone, and no previous graph tells what reached it")),
    );
    // A graph built on a broken configuration would be trusted later.
    if graph.broken.is_empty() {
        let next = Incidence::next(previous.as_ref(), &graph, &configuration, |file| {
            target.root.join(file).is_file()
        });
        if let Err(e) = incidence::save(&graph_path, &next) {
            warnings.push(format!(
                "cannot keep the graph at {}: {e}",
                graph_path.display()
            ));
        }
    }

    let result = AffectedResult {
        changed,
        verdict: if reasons.is_empty() {
            Scope::Targeted
        } else {
            Scope::Gate
        },
        tests: selected,
        completeness: Completeness {
            files_scanned: graph.nodes.len(),
            parse_errors,
            resolver_contract: RESOLVER_CONTRACT.to_string(),
            cache_epoch: config::md5_hex(
                format!("{configuration}\n{}", files.join("\n")).as_bytes(),
            ),
            fallback_reasons: reasons,
            unresolved_dynamic_imports: computed_imports,
            computed_read_paths: computed_reads,
            alias_fallbacks,
            wide_readers,
            guarantees: vec![
                "every test reaching a changed file through literal specifiers that resolve \
                 is listed"
                    .to_string(),
            ],
            non_guarantees: non_guarantees(affected, alias_fallbacks),
        },
        run: None,
    };
    let mut lines = summary(&result, &rule_hits, request.wide);
    if !request.run && result.verdict == Scope::Targeted && !result.tests.is_empty() {
        lines.push(" run it: add --run".to_string());
    }
    Ok(Report {
        result,
        lines,
        warnings,
    })
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// `(test, symbol)` where the test holds the symbol as a whole identifier.
fn mentions(root: &Path, tests: &BTreeSet<String>, symbols: &[String]) -> Vec<(String, String)> {
    if symbols.is_empty() {
        return Vec::new();
    }
    let whole = |text: &str, symbol: &str| {
        text.match_indices(symbol).any(|(at, _)| {
            !text[..at].chars().next_back().is_some_and(is_word)
                && !text[at + symbol.len()..]
                    .chars()
                    .next()
                    .is_some_and(is_word)
        })
    };
    tests
        .iter()
        .filter_map(|test| {
            let text = fs::read_to_string(root.join(test)).ok()?;
            let symbol = symbols.iter().find(|symbol| whole(&text, symbol))?;
            Some((test.clone(), symbol.clone()))
        })
        .collect()
}

/// What an earlier graph must share with this one for its edges to mean the same.
fn configuration(root: &Path, affected: &Affected, graph: &Graph) -> String {
    let mut seed = format!(
        "{TOOL_VERSION}\n{}\n",
        serde_json::to_string(affected).unwrap_or_default()
    );
    for file in &graph.shaping {
        let content = fs::read(root.join(file)).unwrap_or_default();
        seed.push_str(&format!("{file} {}\n", config::md5_hex(&content)));
    }
    config::md5_hex(seed.as_bytes())
}

fn non_guarantees(affected: &Affected, alias_fallbacks: usize) -> Vec<String> {
    let mut limits = vec![
        "a file reached only through a computed specifier or a computed path".to_string(),
        "child processes, global state and dynamic registries".to_string(),
        "a path read as text that is not written as literals".to_string(),
    ];
    if alias_fallbacks > 0 {
        limits.push(
            "an alias resolved by the tsconfig of another folder may name another file at run \
             time"
                .to_string(),
        );
    }
    if affected.text_read_calls.is_empty() {
        limits.push("no text read at all: affected.text_read_calls is empty".to_string());
    }
    limits
}

fn summary(
    result: &AffectedResult,
    rule_hits: &[(String, String, usize)],
    wide: bool,
) -> Vec<String> {
    let done = &result.completeness;
    let clean = |line: String| line.replace(char::is_control, " ");
    let mut named: Vec<&str> = result.changed.iter().take(3).map(String::as_str).collect();
    let more = format!("+{} more", result.changed.len().saturating_sub(3));
    if result.changed.len() > 3 {
        named.push(&more);
    }
    let scope = match result.verdict {
        Scope::Targeted => "targeted",
        Scope::Gate => "gate",
    };
    let mut lines = vec![format!(
        "dokimasia affected  {}  ->  {} tests ({scope})",
        named.join(" "),
        result.tests.len()
    )];
    let count = |via: Via| result.tests.iter().filter(|t| t.via == via).count();
    let mut counts: Vec<String> = [
        (Via::Import, "import", "certain"),
        (Via::Text, "text", "probable"),
        (Via::Symbol, "symbol", "probable"),
        (Via::Rule, "rule", "declared"),
        (Via::Wide, "wide", "declared"),
    ]
    .into_iter()
    .filter(|(via, ..)| count(*via) > 0)
    .map(|(via, name, certainty)| format!("{name} {} {certainty}", count(via)))
    .collect();
    if !wide && !done.wide_readers.is_empty() {
        counts.push(format!(
            "wide {} not included (--wide)",
            done.wide_readers.len()
        ));
    }
    if !counts.is_empty() {
        lines.push(format!(" {}", counts.join(" | ")));
    }
    for reason in done.fallback_reasons.iter().take(5) {
        lines.push(format!(" gate: {reason}"));
    }
    if done.fallback_reasons.len() > 5 {
        lines.push(format!(
            " gate: {} more reasons in the JSON",
            done.fallback_reasons.len() - 5
        ));
    }
    let mut texts = result.tests.iter().filter(|t| t.via == Via::Text);
    if let Some(first) = texts.next() {
        let how = first.chain.last().map(String::as_str).unwrap_or_default();
        let others = texts.count();
        let rest = match others {
            0 => String::new(),
            n => format!(", {n} more in the JSON"),
        };
        lines.push(format!(" text: {} {how}{rest}", first.file));
    }
    for (changed, added, count) in rule_hits.iter().take(3) {
        lines.push(format!(" rule: {changed} -> {added} ({count})"));
    }
    lines.push(format!(
        " blind spots: {} dynamic imports with a computed specifier, {} computed read paths, \
         {} parse errors",
        done.unresolved_dynamic_imports.len(),
        done.computed_read_paths.len(),
        done.parse_errors.len()
    ));
    lines.push(
        " not guaranteed: tests reached only through a computed path; the lot gate stays the \
         guarantee"
            .to_string(),
    );
    if result.verdict == Scope::Gate {
        lines.push(" run: dokimasia gate".to_string());
    }
    lines.into_iter().map(clean).collect()
}
