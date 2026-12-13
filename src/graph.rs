//! The import graph of a project: what each file pulls in, and what could not be known.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    CallExpression, ExportAllDeclaration, ExportFromDeclaration, Expression, ImportDeclaration,
    ImportExpression, TSExternalModuleReference, TSImportType,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_resolver::{
    ResolveError, ResolveOptions, Resolver, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};

use crate::contract::{ExitCode, Failure};
use crate::glob::Globs;
use crate::tsconfig;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// Project files this one imports, requires or mocks.
    pub imports: BTreeSet<String>,
    /// Lines of the specifiers built at run time, which make no edge.
    pub computed: Vec<u32>,
    pub parse_error: Option<String>,
    /// Specifiers naming project code that no configuration resolves.
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Graph {
    pub nodes: BTreeMap<String, Node>,
    /// Why no part of the graph can be trusted.
    pub broken: Vec<String>,
}

/// Every path is relative to `root`, with forward slashes.
pub struct Inputs<'a> {
    /// Absolute.
    pub root: &'a Path,
    /// Every file of the project, tracked or not ignored.
    pub files: &'a [String],
    /// Files the graph starts from; what they import is followed.
    pub entries: &'a [String],
    /// Imports reaching these are kept but not followed.
    pub exclude: &'a Globs,
    /// The `tsconfig` files the project declares.
    pub tsconfigs: &'a [String],
}

pub fn build(inputs: &Inputs) -> Result<Graph, Failure> {
    let canonical = fs::canonicalize(inputs.root).map_err(|e| {
        Failure::new(
            ExitCode::Environment,
            format!("{}: {e}", inputs.root.display()),
        )
    })?;
    let kept = || inputs.files.iter().filter(|f| !inputs.exclude.matches(f));
    let is_tsconfig = |file: &str| {
        let name = file.rsplit('/').next().unwrap_or(file);
        (name.starts_with("tsconfig") && name.ends_with(".json")) || name == "jsconfig.json"
    };
    let configs = inputs
        .tsconfigs
        .iter()
        .chain(kept().filter(|f| is_tsconfig(f)));
    let chains = tsconfig::read(inputs.root, configs);
    let packages: BTreeSet<String> = kept()
        .filter(|f| f.rsplit('/').next() == Some("package.json"))
        .filter_map(|f| package_name(&inputs.root.join(f)))
        .collect();
    let resolvers = Resolvers::new(inputs.root, inputs.tsconfigs);

    let mut graph = Graph {
        nodes: BTreeMap::new(),
        broken: chains.broken,
    };
    let mut queue: VecDeque<String> = inputs.entries.iter().cloned().collect();
    while let Some(file) = queue.pop_front() {
        if graph.nodes.contains_key(&file) {
            continue;
        }
        let path = file
            .split('/')
            .fold(inputs.root.to_path_buf(), |path, part| path.join(part));
        if !path.is_file() {
            continue;
        }
        let mut node = Node::default();
        let Ok(source_type) = SourceType::from_path(&path) else {
            graph.nodes.insert(file, node);
            continue;
        };
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(e) => {
                node.parse_error = Some(e.to_string());
                graph.nodes.insert(file, node);
                continue;
            }
        };
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &source, source_type).parse();
        node.parse_error = parsed.diagnostics.errors().next().map(|e| e.to_string());
        if parsed.fatal_error && node.parse_error.is_none() {
            node.parse_error = Some("the parser gave up".to_string());
        }
        let mut found = Specifiers::default();
        found.visit_program(&parsed.program);
        let line = |offset: u32| {
            let before = &source.as_bytes()[..offset as usize];
            before.iter().filter(|b| **b == b'\n').count() as u32 + 1
        };
        node.computed = found.computed.iter().map(|at| line(*at)).collect();
        for (spec, at) in found.literal {
            let Some(targets) = resolvers.targets(&file, &path, &spec) else {
                if is_internal(&spec, &chains.aliases, &packages) {
                    node.unresolved
                        .push(format!("line {}: cannot resolve {spec:?}", line(at)));
                }
                continue;
            };
            for target in targets {
                let Some(target) = project_relative(&canonical, &target) else {
                    continue;
                };
                if !inputs.exclude.matches(&target) {
                    queue.push_back(target.clone());
                }
                node.imports.insert(target);
            }
        }
        graph.nodes.insert(file, node);
    }
    Ok(graph)
}

fn package_name(manifest: &Path) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(&fs::read(manifest).ok()?).ok()?;
    Some(value.get("name")?.as_str()?.to_string())
}

/// Whether an unresolved `spec` hides project code rather than an absent package.
fn is_internal(spec: &str, aliases: &BTreeSet<String>, packages: &BTreeSet<String>) -> bool {
    let aliased = |key: &String| match key.split_once('*') {
        // A catch-all would claim every package.
        Some(("", "")) => false,
        Some((head, tail)) => {
            spec.len() >= head.len() + tail.len() && spec.starts_with(head) && spec.ends_with(tail)
        }
        None => spec == key,
    };
    spec.starts_with(['.', '/', '#'])
        || aliases.iter().any(aliased)
        || packages.iter().any(|name| {
            spec.strip_prefix(name.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// `None` outside the project or inside an installed package. Both sides are canonical, so the
/// result carries the case and the link targets of the file system, not those of the specifier.
fn project_relative(canonical_root: &Path, target: &Path) -> Option<String> {
    let target = fs::canonicalize(target).ok()?;
    let parts: Vec<_> = target
        .strip_prefix(canonical_root)
        .ok()?
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.iter().any(|p| p == "node_modules")).then(|| parts.join("/"))
}

/// One resolver that finds the `tsconfig` of each importer, plus one per declared `tsconfig`
/// for the files under its folder, since discovery only knows the conventional names.
struct Resolvers {
    auto: Resolver,
    declared: Vec<(String, Resolver)>,
}

impl Resolvers {
    fn new(root: &Path, tsconfigs: &[String]) -> Resolvers {
        let auto = Resolver::new(options(TsconfigDiscovery::Auto));
        let declared = tsconfigs
            .iter()
            .map(|config| {
                let folder = config.rfind('/').map_or("", |at| &config[..=at]);
                let discovery = TsconfigDiscovery::Manual(TsconfigOptions {
                    config_file: root.join(config),
                    references: TsconfigReferences::Auto,
                });
                (
                    folder.to_string(),
                    auto.clone_with_options(options(discovery)),
                )
            })
            .collect();
        Resolvers { auto, declared }
    }

    /// Every file `spec` may stand for; `None` when no configuration resolves it. A builtin
    /// resolves to no file.
    fn targets(&self, file: &str, path: &Path, spec: &str) -> Option<Vec<PathBuf>> {
        let declared = self
            .declared
            .iter()
            .filter(|(folder, _)| file.starts_with(folder.as_str()))
            .map(|(_, resolver)| resolver);
        let mut found: Option<Vec<PathBuf>> = None;
        for resolver in std::iter::once(&self.auto).chain(declared) {
            match resolver.resolve_file(path, spec) {
                Ok(resolution) => found
                    .get_or_insert_default()
                    .push(resolution.path().to_path_buf()),
                Err(ResolveError::Builtin { .. }) => {
                    found.get_or_insert_default();
                }
                Err(_) => {}
            }
        }
        found
    }
}

fn options(tsconfig: TsconfigDiscovery) -> ResolveOptions {
    let list = |items: &[&str]| items.iter().map(|i| i.to_string()).collect::<Vec<_>>();
    let alias = |from: &str, to: &[&str]| (from.to_string(), list(to));
    ResolveOptions {
        extensions: list(&[
            ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".d.ts",
        ]),
        extension_alias: vec![
            alias(".js", &[".ts", ".tsx", ".js", ".d.ts"]),
            alias(".jsx", &[".tsx", ".jsx"]),
            alias(".mjs", &[".mts", ".mjs"]),
            alias(".cjs", &[".cts", ".cjs"]),
        ],
        condition_names: list(&["bun", "import", "require", "node", "default"]),
        main_fields: list(&["module", "main"]),
        builtin_modules: true,
        tsconfig: Some(tsconfig),
        ..ResolveOptions::default()
    }
}

#[derive(Default)]
struct Specifiers {
    /// With the offset of the construct naming each.
    literal: Vec<(String, u32)>,
    computed: Vec<u32>,
}

impl Specifiers {
    fn argument(&mut self, value: Option<&Expression>, at: u32) {
        match value.and_then(text) {
            Some(spec) => self.literal.push((spec, at)),
            None => self.computed.push(at),
        }
    }
}

/// The value of a string literal or of a template without substitution.
fn text(expression: &Expression) -> Option<String> {
    match expression {
        Expression::StringLiteral(s) => Some(s.value.display().to_string()),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => t
            .quasis
            .first()
            .and_then(|q| q.value.cooked.as_ref())
            .map(|c| c.display().to_string()),
        _ => None,
    }
}

impl<'a> Visit<'a> for Specifiers {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        let spec = it.source.value.display().to_string();
        self.literal.push((spec, it.span.start));
        walk::walk_import_declaration(self, it);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        let spec = it.source.value.display().to_string();
        self.literal.push((spec, it.span.start));
        walk::walk_export_from_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        let spec = it.source.value.display().to_string();
        self.literal.push((spec, it.span.start));
        walk::walk_export_all_declaration(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        let spec = it.source.value.display().to_string();
        self.literal.push((spec, it.span.start));
        walk::walk_ts_import_type(self, it);
    }

    fn visit_ts_external_module_reference(&mut self, it: &TSExternalModuleReference<'a>) {
        let spec = it.expression.value.display().to_string();
        self.literal.push((spec, it.span.start));
        walk::walk_ts_external_module_reference(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        self.argument(Some(&it.source), it.span.start);
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if it.callee.is_specific_id("require")
            || it.callee.is_specific_member_access("mock", "module")
            || it.callee.is_specific_member_access("require", "resolve")
        {
            let first = it.arguments.first().and_then(|a| a.as_expression());
            self.argument(first, it.span.start);
        }
        walk::walk_call_expression(self, it);
    }
}
