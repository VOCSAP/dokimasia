//! What the `tsconfig` chains of a project declare. Read here because the resolver skips a
//! missing `extends` without a word.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::{config, graph};

#[derive(Debug, Default)]
pub struct Chains {
    /// The real path of every file read, the starting ones included, with the md5 of its bytes.
    pub files: BTreeMap<PathBuf, String>,
    /// Keys of `compilerOptions.paths`.
    pub aliases: BTreeSet<String>,
    /// Why a chain cannot be trusted.
    pub broken: Vec<String>,
    /// A chain names a file outside the checkout.
    pub escaped: bool,
}

/// `configs` are relative to `root`, with forward slashes; nothing outside `trusted`, which is
/// canonical, is read.
pub fn read<'a>(
    root: &Path,
    trusted: &Path,
    configs: impl IntoIterator<Item = &'a String>,
) -> Chains {
    let mut chains = Chains::default();
    let mut queue: Vec<PathBuf> = configs.into_iter().map(|c| root.join(c)).collect();
    while let Some(path) = queue.pop() {
        let shown = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let (real, bytes) = match graph::read_confined(trusted, &path) {
            Ok(read) => read,
            Err(why) => {
                chains.escaped |= graph::left_the_checkout(&why);
                chains.broken.push(format!("{shown}: {why}"));
                continue;
            }
        };
        // By real path: a cycle written with `..` never repeats a lexical one.
        if chains.files.insert(real, config::md5_hex(&bytes)).is_some() {
            continue;
        }
        let value = match parse(bytes) {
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

fn parse(mut bytes: Vec<u8>) -> Result<Value, String> {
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
