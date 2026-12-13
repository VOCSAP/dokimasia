//! Which tests a set of changed files reaches, and what stands in the way of trusting that list.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::affected::{Certainty, Location, Selected, Via};
use crate::config::Rule;
use crate::contract::Failure;
use crate::glob::Globs;
use crate::graph::{self, Graph};
use crate::incidence::Incidence;

/// Every path is project relative, with forward slashes.
pub struct Inputs<'a> {
    pub graph: &'a Graph,
    /// The previous run, whose imports are joined to those of `graph`.
    pub previous: Option<&'a Incidence>,
    pub changed: &'a [String],
    pub tests: &'a BTreeSet<String>,
    /// Every existing file of the project.
    pub files: &'a [String],
    pub helpers: &'a Globs,
    /// Files the graph reaches but does not read.
    pub exclude: &'a Globs,
    pub rules: &'a [Rule],
    pub wide: &'a Globs,
    pub include_wide: bool,
    /// `(test, symbol)` for each test naming a requested symbol.
    pub mentions: &'a [(String, String)],
}

#[derive(Debug, Default)]
pub struct Selection {
    /// Strongest way first, then by file.
    pub tests: Vec<Selected>,
    /// Why the full gate has to run instead.
    pub gate: Vec<String>,
    pub parse_errors: Vec<String>,
    pub computed_imports: Vec<Location>,
    pub computed_reads: Vec<Location>,
    /// Specifiers resolved by the `tsconfig` of another folder, among the files tests reach.
    pub alias_fallbacks: usize,
    pub wide_readers: Vec<String>,
    /// `(changed file, added globs, tests added)`.
    pub rule_hits: Vec<(String, String, usize)>,
}

#[derive(Default)]
struct Chosen(BTreeMap<String, Selected>);

impl Chosen {
    /// The first way found stays, so callers add the strongest first.
    fn add(&mut self, test: &str, via: Via, chain: Vec<String>) {
        let certainty = match via {
            Via::Import => Certainty::Certain,
            Via::Text | Via::Symbol => Certainty::Probable,
            Via::Rule | Via::Wide => Certainty::Declared,
        };
        self.add_as(test, via, certainty, chain);
    }

    fn add_as(&mut self, test: &str, via: Via, certainty: Certainty, chain: Vec<String>) {
        self.0.entry(test.to_string()).or_insert_with(|| Selected {
            file: test.to_string(),
            via,
            certainty,
            chain,
        });
    }
}

pub fn select(inputs: &Inputs) -> Result<Selection, Failure> {
    let mut selection = Selection::default();
    let mut chosen = Chosen::default();
    let graph = inputs.graph;

    selection.gate.extend(graph.broken.iter().cloned());
    for file in inputs.changed {
        if file == "dokimasia.toml" {
            selection
                .gate
                .push(format!("{file}: it decides what is selected"));
        } else if graph.shaping.contains(file) || graph::shapes_resolution(file) {
            selection
                .gate
                .push(format!("{file}: it decides how imports resolve"));
        }
    }

    // A file no test reaches carries no test, so what it hides cannot matter.
    for file in reachable(graph, inputs.tests.iter()) {
        if inputs.exclude.matches(&file) {
            selection.gate.push(format!(
                "{file}: a test reaches it and affected.exclude leaves it unread"
            ));
        }
        let Some(node) = graph.nodes.get(&file) else {
            continue;
        };
        if let Some(error) = &node.parse_error {
            selection.parse_errors.push(format!("{file}: {error}"));
            selection.gate.push(format!("{file}: {error}"));
        }
        for unresolved in &node.unresolved {
            selection.gate.push(format!("{file}: {unresolved}"));
        }
        selection.alias_fallbacks += node.borrowed;
        selection
            .computed_imports
            .extend(node.computed.iter().map(|line| Location {
                file: file.clone(),
                line: *line,
            }));
    }

    by_import(inputs, &mut chosen);
    by_text(inputs, &mut chosen, &mut selection);
    for (test, symbol) in inputs.mentions {
        chosen.add(
            test,
            Via::Symbol,
            vec![test.clone(), format!("mentions {symbol}")],
        );
    }
    by_rule(inputs, &mut chosen, &mut selection)?;
    selection.wide_readers = inputs
        .tests
        .iter()
        .filter(|test| inputs.wide.matches(test))
        .cloned()
        .collect();
    if inputs.include_wide {
        for test in &selection.wide_readers {
            chosen.add(
                test,
                Via::Wide,
                vec![test.clone(), "wide reader".to_string()],
            );
        }
    }

    selection.tests = chosen.0.into_values().collect();
    selection.tests.sort_by_key(|test| test.via);
    Ok(selection)
}

/// `from` and everything it imports, directly or not.
fn reachable<'a>(graph: &Graph, from: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = from.cloned().collect();
    let mut queue: Vec<String> = seen.iter().cloned().collect();
    while let Some(file) = queue.pop() {
        for next in graph.nodes.get(&file).into_iter().flat_map(|n| &n.imports) {
            if seen.insert(next.clone()) {
                queue.push(next.clone());
            }
        }
    }
    seen
}

fn by_import(inputs: &Inputs, chosen: &mut Chosen) {
    // Each `(importer, target)`, with whether a resolver covering the importer gave it. This run
    // overrides the previous one.
    let mut edges: BTreeMap<(&str, &str), bool> = BTreeMap::new();
    if let Some(previous) = inputs.previous {
        for (file, targets) in &previous.imports {
            let borrowed = previous.borrowed.get(file);
            for target in targets {
                let covered = !borrowed.is_some_and(|b| b.contains(target));
                edges.insert((file, target), covered);
            }
        }
    }
    for (file, node) in &inputs.graph.nodes {
        for target in &node.imports {
            edges.insert((file, target), !node.fallback.contains(target));
        }
    }
    // Certain chains first, so that a test one of them reaches is not doubted for another.
    for (only_covered, certainty) in [(true, Certainty::Certain), (false, Certainty::Probable)] {
        let mut importers: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for ((file, target), covered) in &edges {
            if *covered || !only_covered {
                importers.entry(target).or_default().push(file);
            }
        }
        // Breadth first, so every cited chain is a shortest one. `toward` leads to a changed file.
        let mut toward: BTreeMap<&str, Option<&str>> =
            inputs.changed.iter().map(|c| (c.as_str(), None)).collect();
        let mut queue: VecDeque<&str> = toward.keys().copied().collect();
        while let Some(file) = queue.pop_front() {
            for importer in importers.get(file).into_iter().flatten().copied() {
                if !toward.contains_key(importer) {
                    toward.insert(importer, Some(file));
                    queue.push_back(importer);
                }
            }
        }
        for test in inputs.tests {
            if !toward.contains_key(test.as_str()) {
                continue;
            }
            let mut chain = vec![test.clone()];
            let mut at = test.as_str();
            while let Some(Some(next)) = toward.get(at) {
                chain.push(next.to_string());
                at = next;
            }
            chosen.add_as(test, Via::Import, certainty, chain);
        }
    }
}

/// A test reads for itself or through the helpers it imports.
fn by_text(inputs: &Inputs, chosen: &mut Chosen, selection: &mut Selection) {
    let name = |file: &str| file.rsplit('/').next().unwrap_or(file).to_string();
    let targets: Vec<(&String, bool)> = inputs
        .changed
        .iter()
        .map(|changed| {
            let base = name(changed);
            let shared = inputs
                .files
                .iter()
                .any(|other| other != changed && name(other) == base);
            (changed, !shared)
        })
        .collect();
    let mut computed = BTreeSet::new();
    for test in inputs.tests {
        let mut seen = BTreeSet::from([test.clone()]);
        let mut queue = VecDeque::from([vec![test.clone()]]);
        while let Some(path) = queue.pop_front() {
            let reader = &path[path.len() - 1];
            let Some(node) = inputs.graph.nodes.get(reader) else {
                continue;
            };
            computed.extend(
                node.computed_reads
                    .iter()
                    .map(|line| (reader.clone(), *line)),
            );
            let named = node.literals.iter().find(|(_, literal)| {
                targets
                    .iter()
                    .any(|(changed, unique)| names(literal, reader, changed, *unique))
            });
            if let Some((line, literal)) = named {
                let mut chain = path.clone();
                chain.push(format!("reads {literal:?} ({reader}:{line})"));
                chosen.add(test, Via::Text, chain);
            }
            for next in &node.imports {
                if inputs.helpers.matches(next) && seen.insert(next.clone()) {
                    let mut longer = path.clone();
                    longer.push(next.clone());
                    queue.push_back(longer);
                }
            }
        }
    }
    selection.computed_reads = computed
        .into_iter()
        .map(|(file, line)| Location { file, line })
        .collect();
}

/// Whether `literal`, written in `reader`, names `changed`: as a path from the folder of the
/// reader, its parent or the root, else as the tail a join from an unknown root leaves. A bare
/// file name is only a tail when no other file bears it.
fn names(literal: &str, reader: &str, changed: &str, unique: bool) -> bool {
    let literal = literal.replace('\\', "/");
    let parent = |path: &str| {
        path.rfind('/')
            .map_or(String::new(), |at| path[..at].into())
    };
    let folder = parent(reader);
    let bases = [folder.clone(), parent(&folder), String::new()];
    if bases
        .iter()
        .any(|base| joined(base, &literal).as_deref() == Some(changed))
    {
        return true;
    }
    let tail: Vec<&str> = literal
        .split('/')
        .skip_while(|part| matches!(*part, "" | "." | ".."))
        .collect();
    let tail = tail.join("/");
    changed
        .strip_suffix(&tail)
        .is_some_and(|head| head.ends_with('/'))
        && !tail.is_empty()
        && (tail.contains('/') || unique)
}

fn joined(base: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn by_rule(inputs: &Inputs, chosen: &mut Chosen, selection: &mut Selection) -> Result<(), Failure> {
    for rule in inputs.rules {
        let when = rule
            .when
            .iter()
            .map(|pattern| {
                let glob = Globs::new("affected.rules.when", std::slice::from_ref(pattern))?;
                Ok((pattern, glob))
            })
            .collect::<Result<Vec<_>, Failure>>()?;
        let add = rule
            .add
            .as_deref()
            .map(|patterns| Globs::new("affected.rules.add", patterns))
            .transpose()?;
        for changed in inputs.changed {
            let Some((pattern, _)) = when.iter().find(|(_, glob)| glob.matches(changed)) else {
                continue;
            };
            let Some(add) = &add else {
                selection
                    .gate
                    .push(format!("{changed}: rule {pattern:?} asks for the gate"));
                continue;
            };
            let added: Vec<&String> = inputs.tests.iter().filter(|t| add.matches(t)).collect();
            for test in &added {
                chosen.add(
                    test,
                    Via::Rule,
                    vec![test.to_string(), format!("rule {pattern:?} on {changed}")],
                );
            }
            selection.rule_hits.push((
                changed.clone(),
                rule.add.as_deref().unwrap_or_default().join(" "),
                added.len(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_names_a_file_from_the_reader_its_parent_or_the_root() {
        let reader = "tests/unit/a.test.ts";
        for literal in [
            "../../src/app.ts",
            "src/app.ts",
            "../src/app.ts",
            "..\\src\\app.ts",
        ] {
            assert!(names(literal, reader, "src/app.ts", false), "{literal}");
        }
        assert!(!names("src/app.tsx", reader, "src/app.ts", true));
        assert!(!names("app.ts", reader, "src/myapp.ts", true));
    }

    #[test]
    fn a_bare_name_counts_only_when_no_other_file_bears_it() {
        let reader = "tests/a.test.ts";
        assert!(names("hooks.json", reader, "config/hooks.json", true));
        assert!(!names("index.ts", reader, "src/a/index.ts", false));
        assert!(names("a/index.ts", reader, "src/a/index.ts", false));
        assert!(names("index.ts", reader, "tests/index.ts", false));
        assert!(!names("", reader, "config/hooks.json", true));
        assert!(!names(".", reader, "config/hooks.json", true));
    }
}
