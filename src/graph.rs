//! The import graph of a project: what each file pulls in, and what could not be known.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::num::NonZero;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    CallExpression, ExportAllDeclaration, ExportFromDeclaration, Expression, ImportDeclaration,
    ImportExpression, StringLiteral, TSExternalModuleReference, TSImportType, TemplateLiteral,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_resolver::{
    ResolveError, ResolveOptions, ResolverGeneric, TsconfigDiscovery, TsconfigOptions,
    TsconfigReferences,
};
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};

use crate::affected::is_word;
use crate::config;
use crate::contract::{ExitCode, Failure};
use crate::glob::Globs;
use crate::tsconfig::{self, Reads, Watched};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    /// Project files this one imports, requires or mocks.
    pub imports: BTreeSet<String>,
    /// Lines of the specifiers built at run time, which make no edge.
    pub computed: Vec<u32>,
    /// Specifiers whose resolution failed on something else than a missing file, with the error.
    pub failures: Vec<(String, String)>,
    /// Specifiers that only the `tsconfig` of another folder resolves.
    pub borrowed: usize,
    /// Imports that only such a specifier gives.
    pub fallback: BTreeSet<String>,
    pub parse_error: Option<String>,
    /// Specifiers naming project code that no configuration resolves, and those leading out of
    /// the checkout.
    pub unresolved: Vec<String>,
    /// For a file that reads files as text: the strings that may name one, with their line.
    pub literals: Vec<(u32, String)>,
    /// Lines of the reads whose path is built at run time.
    pub computed_reads: Vec<u32>,
    /// The first requested symbol the file holds as a whole identifier.
    pub mention: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Graph {
    pub nodes: BTreeMap<String, Node>,
    /// Why no part of the graph can be trusted.
    pub broken: Vec<String>,
    /// Project files that decide how specifiers resolve.
    pub shaping: BTreeSet<String>,
    /// md5 of every `tsconfig` and manifest read, by path from the trusted root.
    pub fingerprint: BTreeMap<String, String>,
}

/// Every path is relative to `root`, with forward slashes.
pub struct Inputs<'a> {
    /// Absolute.
    pub root: &'a Path,
    /// Absolute; no file really lying outside of it is read.
    pub trusted: &'a Path,
    /// Every file of the project, tracked or not ignored.
    pub files: &'a [String],
    /// Files the graph starts from; what they import is followed.
    pub entries: &'a [String],
    /// Imports reaching these are kept but not followed.
    pub exclude: &'a Globs,
    /// The `tsconfig` files the project declares.
    pub tsconfigs: &'a [String],
    /// Calls that read a file as text, as `name` or `object.name`.
    pub read_calls: &'a [String],
    /// Identifiers to look for in every file.
    pub symbols: &'a [String],
}

pub fn build(inputs: &Inputs) -> Result<Graph, Failure> {
    let real = |path: &Path| {
        fs::canonicalize(path)
            .map_err(|e| Failure::new(ExitCode::Environment, format!("{}: {e}", path.display())))
    };
    let (canonical, trusted) = (real(inputs.root)?, real(inputs.trusted)?);
    let kept = || inputs.files.iter().filter(|f| !inputs.exclude.matches(f));
    let configs = inputs
        .tsconfigs
        .iter()
        .chain(kept().filter(|f| is_tsconfig(f)));
    let chains = tsconfig::read(inputs.root, &trusted, configs);

    let is_manifest = |file: &&String| name_of(file) == "package.json";
    let mut broken = chains.broken;
    let mut packages = BTreeSet::new();
    let mut fingerprint: BTreeMap<String, String> = chains
        .files
        .iter()
        .map(|(path, digest)| (under(&trusted, path), digest.clone()))
        .collect();
    for file in kept().filter(is_manifest) {
        let manifest = read_confined(&trusted, &inputs.root.join(file))
            .and_then(|(path, bytes)| Ok((package_name(&bytes)?, path, bytes)));
        match manifest {
            Ok((name, path, bytes)) => {
                packages.extend(name);
                fingerprint.insert(under(&trusted, &path), config::md5_hex(&bytes));
            }
            Err(why) => broken.push(format!("{file}: {why}")),
        }
    }
    // When a chain leaves, no tsconfig applies rather than a part of them.
    let resolvers = if chains.escaped {
        Resolvers::without_tsconfig(&trusted)
    } else {
        Resolvers::new(inputs.root, &trusted, inputs.tsconfigs)
    };

    let shaping = chains
        .files
        .keys()
        .filter_map(|path| project_relative(&canonical, path))
        .chain(kept().filter(is_manifest).cloned())
        .collect();
    let mut graph = Graph {
        nodes: BTreeMap::new(),
        broken,
        shaping,
        fingerprint,
    };
    let reader = Reader {
        inputs,
        canonical,
        trusted,
        aliases: chains.aliases,
        packages,
        resolvers,
    };
    // By waves: the files of one are read together, what they import makes the next.
    let mut seen: BTreeSet<String> = inputs.entries.iter().cloned().collect();
    let mut wave: Vec<String> = seen.iter().cloned().collect();
    let mut unread = Vec::new();
    while !wave.is_empty() {
        let mut found = Vec::new();
        for (file, node) in in_parallel(&wave, |file| reader.read(file)) {
            let node = match node {
                Ok(node) => node,
                Err(why) => {
                    unread.push(format!("{file}: {why}"));
                    continue;
                }
            };
            for target in &node.imports {
                if !inputs.exclude.matches(target) && seen.insert(target.clone()) {
                    found.push(target.clone());
                }
            }
            graph.nodes.insert(file, node);
        }
        wave = found;
    }
    // Above the checkout, discovery meets the files of whatever it is nested in; refusing them
    // changes nothing for a project that brings a tsconfig of its own.
    let own = reader
        .canonical
        .ancestors()
        .take_while(|dir| dir.starts_with(&reader.trusted))
        .any(|dir| {
            let sound = |name: &&str| tsconfig::is_sound(&reader.trusted, &dir.join(name));
            DISCOVERED.iter().any(sound)
        });
    for (path, read) in reader.resolvers.reads() {
        match read {
            Ok(digest) => {
                graph
                    .shaping
                    .extend(project_relative(&reader.canonical, &path));
                graph
                    .fingerprint
                    .insert(under(&reader.trusted, &path), digest);
            }
            Err(why) if own && why == OUTSIDE && is_discovered_above(&reader.trusted, &path) => {}
            Err(why) => {
                let shown = path.display().to_string();
                unread.push(format!("{}: {why}", shown.trim_start_matches(r"\\?\")));
            }
        }
    }
    // One line per error, at the first place that met it.
    let mut failed = BTreeMap::new();
    for (file, node) in &graph.nodes {
        for (spec, error) in &node.failures {
            failed
                .entry(error)
                .or_insert_with(|| format!("{file}: cannot resolve {spec:?}: {error}"));
        }
    }
    unread.extend(failed.into_values());
    // The workers finish in no fixed order.
    unread.sort();
    graph.broken.append(&mut unread);
    Ok(graph)
}

/// `work` over every item on all the cores, each worker taking the next one left: files are too
/// uneven for equal shares.
fn in_parallel<T: Send>(items: &[String], work: impl Fn(&str) -> T + Sync) -> Vec<(String, T)> {
    let next = AtomicUsize::new(0);
    let take = || {
        let mut done = Vec::new();
        while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
            done.push((item.clone(), work(item)));
        }
        done
    };
    let workers = thread::available_parallelism().map_or(1, NonZero::get);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.min(items.len()))
            .map(|_| scope.spawn(take))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|e| panic::resume_unwind(e)))
            .collect()
    })
}

/// What reading one file of the project needs.
struct Reader<'a> {
    inputs: &'a Inputs<'a>,
    canonical: PathBuf,
    trusted: PathBuf,
    aliases: BTreeSet<String>,
    packages: BTreeSet<String>,
    resolvers: Resolvers,
}

impl Reader<'_> {
    /// `Err` says why `file`, which was listed or imported, cannot be read.
    fn read(&self, file: &str) -> Result<Node, String> {
        let path = file
            .split('/')
            .fold(self.inputs.root.to_path_buf(), |path, part| path.join(part));
        let real = confined(&self.trusted, &path)?;
        let mut node = Node::default();
        let source_type = SourceType::from_path(&path).ok();
        if source_type.is_none() && self.inputs.symbols.is_empty() {
            return Ok(node);
        }
        let source = match String::from_utf8(fs::read(real).map_err(|e| e.to_string())?) {
            Ok(source) => source,
            Err(e) => {
                node.parse_error = source_type.map(|_| e.to_string());
                return Ok(node);
            }
        };
        let mut symbols = self.inputs.symbols.iter();
        node.mention = symbols.find(|symbol| holds_word(&source, symbol)).cloned();
        let Some(source_type) = source_type else {
            return Ok(node);
        };
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &source, source_type).parse();
        node.parse_error = parsed.diagnostics.errors().next().map(|e| e.to_string());
        if parsed.fatal_error && node.parse_error.is_none() {
            node.parse_error = Some("the parser gave up".to_string());
        }
        let mut found = Facts::new(self.inputs.read_calls);
        found.visit_program(&parsed.program);
        // Indexed once: a test file holds thousands of strings.
        let breaks: Vec<u32> = source
            .match_indices('\n')
            .map(|(at, _)| at as u32)
            .collect();
        let line = |offset: u32| breaks.partition_point(|at| *at < offset) as u32 + 1;
        node.computed = found.computed.iter().map(|at| line(*at)).collect();
        node.computed_reads = found.computed_reads.iter().map(|at| line(*at)).collect();
        if found.reads {
            node.literals = found
                .strings
                .into_iter()
                .map(|(at, value)| (line(at), value))
                .collect();
        }
        let mut covered = BTreeSet::new();
        for (spec, at) in found.specifiers {
            let mut failed = BTreeSet::new();
            let found = self.resolvers.targets(file, &path, &spec, &mut failed);
            node.failures
                .extend(failed.into_iter().map(|error| (spec.clone(), error)));
            let Some((targets, borrowed)) = found else {
                if is_internal(&spec, &self.aliases, &self.packages) {
                    node.unresolved
                        .push(format!("line {}: cannot resolve {spec:?}", line(at)));
                }
                continue;
            };
            let mut inside = Vec::new();
            let mut outside = false;
            for target in &targets {
                match project_relative(&self.canonical, target) {
                    Some(found) => inside.push(found),
                    None => outside |= is_foreign(&self.trusted, target),
                }
            }
            if outside {
                node.unresolved
                    .push(format!("line {}: {spec:?} {OUTSIDE}", line(at)));
            }
            node.borrowed += usize::from(borrowed && !inside.is_empty());
            if borrowed {
                node.fallback.extend(inside.iter().cloned());
            } else {
                covered.extend(inside.iter().cloned());
            }
            node.imports.extend(inside);
        }
        node.fallback.retain(|target| !covered.contains(target));
        Ok(node)
    }
}

pub(crate) const OUTSIDE: &str = "leads outside the checkout";

/// The real path of `path`, refused when a link or `..` takes it out of `trusted`, which is
/// canonical.
fn confined(trusted: &Path, path: &Path) -> Result<PathBuf, String> {
    let real = fs::canonicalize(path).map_err(|e| e.to_string())?;
    if real.starts_with(trusted) {
        Ok(real)
    } else {
        Err(OUTSIDE.to_string())
    }
}

/// The real path and the bytes of a file that `confined` accepts.
pub(crate) fn read_confined(trusted: &Path, path: &Path) -> Result<(PathBuf, Vec<u8>), String> {
    let real = confined(trusted, path)?;
    let bytes = fs::read(&real).map_err(|e| e.to_string())?;
    Ok((real, bytes))
}

/// The names discovery looks for, walking up from an importer.
const DISCOVERED: [&str; 2] = ["tsconfig.json", "jsconfig.json"];

fn is_discovered_above(trusted: &Path, path: &Path) -> bool {
    path.parent().is_some_and(|dir| trusted.starts_with(dir))
        && DISCOVERED
            .iter()
            .any(|name| path.file_name().is_some_and(|found| found == *name))
}

fn under(base: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(base).unwrap_or(path);
    relative.to_string_lossy().replace('\\', "/")
}

/// Code that no run can follow: really outside `trusted`, and no installed package.
fn is_foreign(trusted: &Path, target: &Path) -> bool {
    fs::canonicalize(target).is_ok_and(|real| !real.starts_with(trusted) && !installed(&real))
}

/// Whether `path` lies in an installed package.
pub(crate) fn installed(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "node_modules")
}

pub(crate) fn left_the_checkout(why: &str) -> bool {
    why == OUTSIDE
}

fn holds_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(is_word)
            && !text[at + word.len()..].chars().next().is_some_and(is_word)
    })
}

fn name_of(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

fn is_tsconfig(file: &str) -> bool {
    let name = name_of(file);
    (name.starts_with("tsconfig") && name.ends_with(".json")) || name == "jsconfig.json"
}

/// Whether a file of this name decides how specifiers resolve, even one that is gone.
pub(crate) fn shapes_resolution(file: &str) -> bool {
    is_tsconfig(file) || name_of(file) == "package.json"
}

/// `Ok(None)` only for a manifest that reads as JSON and declares no name.
fn package_name(manifest: &[u8]) -> Result<Option<String>, String> {
    let json = manifest.strip_prefix(b"\xef\xbb\xbf").unwrap_or(manifest);
    let value: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let name = value.get("name").and_then(serde_json::Value::as_str);
    Ok(name.map(str::to_string))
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
pub(crate) fn project_relative(canonical_root: &Path, target: &Path) -> Option<String> {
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
    /// What all of them read as a `tsconfig`.
    reads: Reads,
}

type Resolver = ResolverGeneric<Watched>;

fn watched(trusted: &Path, reads: &Reads, options: ResolveOptions) -> Resolver {
    let system = Watched {
        trusted: trusted.to_path_buf(),
        reads: reads.clone(),
    };
    Resolver::new_with_file_system(system, options)
}

impl Resolvers {
    fn new(root: &Path, trusted: &Path, tsconfigs: &[String]) -> Resolvers {
        let reads = Reads::default();
        let auto = watched(trusted, &reads, options(Some(TsconfigDiscovery::Auto)));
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
                    auto.clone_with_options(options(Some(discovery))),
                )
            })
            .collect();
        Resolvers {
            auto,
            declared,
            reads,
        }
    }

    fn without_tsconfig(trusted: &Path) -> Resolvers {
        let reads = Reads::default();
        Resolvers {
            auto: watched(trusted, &reads, options(None)),
            declared: Vec::new(),
            reads,
        }
    }

    fn reads(&self) -> BTreeMap<PathBuf, Result<String, String>> {
        let reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        reads.clone()
    }

    /// Every file `spec` may stand for, and whether only the `tsconfig` of another folder gave
    /// it; `None` when no configuration resolves it. A builtin resolves to no file.
    fn targets(
        &self,
        file: &str,
        path: &Path,
        spec: &str,
        failed: &mut BTreeSet<String>,
    ) -> Option<(Vec<PathBuf>, bool)> {
        let under = |(folder, _): &&(String, Resolver)| file.starts_with(folder.as_str());
        let own = self.declared.iter().filter(under).map(|(_, r)| r);
        if let Some(found) = union(std::iter::once(&self.auto).chain(own), path, spec, failed) {
            return Some((found, false));
        }
        // A test imports or mocks an alias that only the code it drives declares.
        let others = self.declared.iter().filter(|d| !under(d)).map(|(_, r)| r);
        union(others, path, spec, failed).map(|found| (found, true))
    }
}

/// What all of `resolvers` give, not the first success: one alias may name several files.
fn union<'a>(
    resolvers: impl Iterator<Item = &'a Resolver>,
    path: &Path,
    spec: &str,
    failed: &mut BTreeSet<String>,
) -> Option<Vec<PathBuf>> {
    let mut found: Option<Vec<PathBuf>> = None;
    for resolver in resolvers {
        match resolver.resolve_file(path, spec) {
            Ok(resolution) => found
                .get_or_insert_default()
                .push(resolution.path().to_path_buf()),
            Err(ResolveError::Builtin { .. }) => {
                found.get_or_insert_default();
            }
            Err(
                ResolveError::NotFound(_)
                | ResolveError::MatchedAliasNotFound(..)
                | ResolveError::ExtensionAlias(..),
            ) => {}
            // An installed package hides no project code. A linked one of the workspace does not
            // count: its real folder lies outside node_modules.
            Err(ResolveError::PackagePathNotExported { package_path, .. })
                if fs::canonicalize(&package_path).is_ok_and(|real| installed(&real)) => {}
            Err(error) => {
                failed.insert(error.to_string());
            }
        }
    }
    found
}

fn options(tsconfig: Option<TsconfigDiscovery>) -> ResolveOptions {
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
        tsconfig,
        ..ResolveOptions::default()
    }
}

/// What one file says about the other files it touches. Offsets locate each construct.
struct Facts<'c> {
    read_calls: &'c [String],
    specifiers: Vec<(String, u32)>,
    computed: Vec<u32>,
    reads: bool,
    strings: Vec<(u32, String)>,
    computed_reads: Vec<u32>,
}

impl<'c> Facts<'c> {
    fn new(read_calls: &'c [String]) -> Facts<'c> {
        Facts {
            read_calls,
            specifiers: Vec::new(),
            computed: Vec::new(),
            reads: false,
            strings: Vec::new(),
            computed_reads: Vec::new(),
        }
    }

    fn argument(&mut self, value: Option<&Expression>, at: u32) {
        match value.and_then(text) {
            Some(spec) => self.specifiers.push((spec, at)),
            None => self.computed.push(at),
        }
    }

    fn is_read(&self, object: Option<&str>, name: &str) -> bool {
        self.read_calls
            .iter()
            .any(|call| match call.split_once('.') {
                Some((o, n)) => object == Some(o) && name == n,
                None => name == call,
            })
    }
}

/// `name` or `object.name` of a callee.
fn callee<'a>(expression: &'a Expression) -> Option<(Option<&'a str>, &'a str)> {
    match expression {
        Expression::Identifier(id) => Some((None, id.name.as_str())),
        Expression::StaticMemberExpression(member) => {
            let object = match &member.object {
                Expression::Identifier(id) => Some(id.name.as_str()),
                _ => None,
            };
            Some((object, member.property.name.as_str()))
        }
        _ => None,
    }
}

/// The literal arguments that end a `join`, and whether only unknown roots precede them.
fn joined(call: &CallExpression) -> Option<(String, bool)> {
    let parts: Vec<Option<String>> = call
        .arguments
        .iter()
        .map(|a| a.as_expression().and_then(text))
        .collect();
    let start = parts
        .iter()
        .rposition(Option::is_none)
        .map_or(0, |at| at + 1);
    let tail: Vec<String> = parts[start..].iter().flatten().cloned().collect();
    if tail.is_empty() {
        return None;
    }
    let only_roots = parts[..start].iter().all(Option::is_none);
    Some((tail.join("/"), only_roots))
}

fn is_join(expression: &Expression) -> bool {
    matches!(callee(expression), Some((_, "join" | "resolve")))
}

/// Whether the path handed to a read is written out in the file.
fn written(argument: &Expression) -> bool {
    match argument {
        Expression::CallExpression(call) if is_join(&call.callee) => {
            joined(call).is_some_and(|(_, only_roots)| only_roots)
        }
        Expression::NewExpression(new) => new
            .arguments
            .first()
            .and_then(|a| a.as_expression())
            .and_then(text)
            .is_some(),
        // An unknown root followed by a written tail, as `join` allows.
        Expression::TemplateLiteral(t) if t.expressions.len() == 1 => {
            let part = |at: usize| {
                let cooked = t.quasis.get(at).and_then(|q| q.value.cooked.as_ref());
                cooked.map(|c| c.display().to_string()).unwrap_or_default()
            };
            part(0).is_empty() && part(1).starts_with('/')
        }
        other => text(other).is_some(),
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

impl<'a> Visit<'a> for Facts<'_> {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        let spec = it.source.value.display().to_string();
        self.specifiers.push((spec, it.span.start));
        walk::walk_import_declaration(self, it);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        let spec = it.source.value.display().to_string();
        self.specifiers.push((spec, it.span.start));
        walk::walk_export_from_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        let spec = it.source.value.display().to_string();
        self.specifiers.push((spec, it.span.start));
        walk::walk_export_all_declaration(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        let spec = it.source.value.display().to_string();
        self.specifiers.push((spec, it.span.start));
        walk::walk_ts_import_type(self, it);
    }

    fn visit_ts_external_module_reference(&mut self, it: &TSExternalModuleReference<'a>) {
        let spec = it.expression.value.display().to_string();
        self.specifiers.push((spec, it.span.start));
        walk::walk_ts_external_module_reference(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        self.argument(Some(&it.source), it.span.start);
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let first = it.arguments.first().and_then(|a| a.as_expression());
        if it.callee.is_specific_id("require")
            || it.callee.is_specific_member_access("mock", "module")
            || it.callee.is_specific_member_access("require", "resolve")
        {
            self.argument(first, it.span.start);
        }
        if let Some((object, name)) = callee(&it.callee)
            && self.is_read(object, name)
        {
            self.reads = true;
            if !first.is_some_and(written) {
                self.computed_reads.push(it.span.start);
            }
        }
        // One literal alone is already recorded as a string.
        if is_join(&it.callee)
            && let Some((path, _)) = joined(it)
            && path.contains('/')
        {
            self.strings.push((it.span.start, path));
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        self.strings
            .push((it.span.start, it.value.display().to_string()));
    }

    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        let last = it.quasis.last().and_then(|q| q.value.cooked.as_ref());
        if let Some(last) = last.map(|c| c.display().to_string()) {
            // After a substitution, what starts at a separator is the tail of a path.
            if it.expressions.is_empty() {
                self.strings.push((it.span.start, last));
            } else if let Some(tail) = last.strip_prefix('/') {
                self.strings.push((it.span.start, tail.to_string()));
            }
        }
        walk::walk_template_literal(self, it);
    }
}
