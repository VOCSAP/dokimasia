//! What the `tsconfig` chains of a project declare. Read here because the resolver skips a
//! missing `extends` without a word.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[derive(Debug, Default)]
pub struct Chains {
    /// Every file read, the starting ones included.
    pub files: BTreeSet<PathBuf>,
    /// Keys of `compilerOptions.paths`.
    pub aliases: BTreeSet<String>,
    /// Why a chain cannot be trusted.
    pub broken: Vec<String>,
}

/// `configs` are project relative, with forward slashes.
pub fn read<'a>(root: &Path, configs: impl IntoIterator<Item = &'a String>) -> Chains {
    let mut chains = Chains::default();
    let mut queue: Vec<PathBuf> = configs.into_iter().map(|c| root.join(c)).collect();
    while let Some(path) = queue.pop() {
        if !chains.files.insert(path.clone()) {
            continue;
        }
        let shown = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let value = match parse(&path) {
            Ok(value) => value,
            Err(why) => {
                chains.broken.push(format!("{shown}: {why}"));
                continue;
            }
        };
        if let Some(paths) = value
            .pointer("/compilerOptions/paths")
            .and_then(Value::as_object)
        {
            chains.aliases.extend(paths.keys().cloned());
        }
        let parents = match value.get("extends") {
            Some(Value::String(one)) => vec![one.as_str()],
            Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let dir = path.parent().unwrap_or(root);
        for parent in parents {
            match extended(dir, parent) {
                Some(found) => queue.push(found),
                None => chains
                    .broken
                    .push(format!("{shown}: extends {parent:?} is not there")),
            }
        }
    }
    chains
}

fn parse(path: &Path) -> Result<Value, String> {
    let mut bytes = fs::read(path).map_err(|e| e.to_string())?;
    if bytes.starts_with(b"\xef\xbb\xbf") {
        bytes.drain(..3);
    }
    json_strip_comments::strip_slice(&mut bytes).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

/// The file `extends = spec` names from `dir`, if it is there.
fn extended(dir: &Path, spec: &str) -> Option<PathBuf> {
    let with_json = |path: &Path| {
        let mut name = OsString::from(path.as_os_str());
        name.push(".json");
        PathBuf::from(name)
    };
    let is_path = spec.starts_with('.') || Path::new(spec).is_absolute();
    let bases: Vec<PathBuf> = if is_path {
        vec![dir.join(spec)]
    } else {
        dir.ancestors()
            .map(|d| d.join("node_modules").join(spec))
            .collect()
    };
    bases
        .into_iter()
        .flat_map(|base| {
            let inside = (!is_path).then(|| base.join("tsconfig.json"));
            [Some(with_json(&base)), inside, Some(base)]
        })
        .flatten()
        .find(|candidate| candidate.is_file())
}
