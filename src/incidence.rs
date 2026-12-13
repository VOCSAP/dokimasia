//! Who imported what at the previous run, so that a file which is gone keeps its importers.
//! Nothing else is carried from one run to the next: every file is parsed and resolved again.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::contract::{self, TOOL_VERSION};
use crate::graph::Graph;

const SCHEMA: &str = "dokimasia.graph/1";

pub type Imports = BTreeMap<String, BTreeSet<String>>;

#[derive(Serialize, Deserialize)]
pub struct Incidence {
    schema: String,
    tool_version: String,
    /// Fingerprint of what decides resolution and the files read; see `affected`.
    configuration: String,
    pub imports: Imports,
    /// The edges of `imports` that only the `tsconfig` of another folder gave.
    #[serde(default)]
    pub borrowed: Imports,
}

pub fn path(home: &Path, project_id: &str) -> PathBuf {
    home.join("graph").join(format!("{project_id}.json"))
}

/// `None` unless the file at `path` was written by this version under the same configuration.
pub fn load(path: &Path, configuration: &str) -> Option<Incidence> {
    let stored: Incidence = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let same = stored.schema == SCHEMA
        && stored.tool_version == TOOL_VERSION
        && stored.configuration == configuration;
    same.then_some(stored)
}

pub fn save(path: &Path, incidence: &Incidence) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    contract::write_json_atomic(path, incidence)
}

impl Incidence {
    /// Whether `file` was read, or imported, at some earlier run.
    pub fn knows(&self, file: &str) -> bool {
        self.imports.contains_key(file) || self.imports.values().any(|to| to.contains(file))
    }

    /// What to keep after reading `graph`. An edge to a file that is gone stays, so that asking
    /// twice gives the same answer, and so do the edges of a file that could not be read whole.
    pub fn next(
        previous: Option<&Incidence>,
        graph: &Graph,
        configuration: &str,
        exists: impl Fn(&str) -> bool,
    ) -> Incidence {
        let of_gone_files = |edges: Option<&Imports>| -> Imports {
            let edges = edges.cloned().unwrap_or_default().into_iter();
            edges.filter(|(file, _)| !exists(file)).collect()
        };
        let mut imports = of_gone_files(previous.map(|p| &p.imports));
        let mut borrowed = of_gone_files(previous.map(|p| &p.borrowed));
        for (file, node) in &graph.nodes {
            let mut targets = node.imports.clone();
            let partial = node.parse_error.is_some() || !node.unresolved.is_empty();
            if let Some(before) = previous.and_then(|p| p.imports.get(file)) {
                targets.extend(before.iter().filter(|t| partial || !exists(t)).cloned());
            }
            // An edge kept from before stays as doubtful as it was.
            let mut doubtful = node.fallback.clone();
            if let Some(before) = previous.and_then(|p| p.borrowed.get(file)) {
                let kept = |t: &&String| targets.contains(*t) && !node.imports.contains(*t);
                doubtful.extend(before.iter().filter(kept).cloned());
            }
            if !doubtful.is_empty() {
                borrowed.insert(file.clone(), doubtful);
            }
            imports.insert(file.clone(), targets);
        }
        Incidence {
            schema: SCHEMA.to_string(),
            tool_version: TOOL_VERSION.to_string(),
            configuration: configuration.to_string(),
            imports,
            borrowed,
        }
    }
}
