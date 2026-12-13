//! What the `tsconfig` chains of a project declare. Read here because the resolver skips a
//! missing `extends` or reference without a word.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use oxc_resolver::{FileMetadata, FileSystem, FileSystemOs, ResolveError};
use serde_json::Value;

use crate::{config, graph};

/// By real path, the md5 of each file the resolver read, or why it could not.
pub type Reads = Arc<Mutex<BTreeMap<PathBuf, Result<String, String>>>>;

/// The file system of the resolver, which finds manifests and `tsconfig` files by itself:
/// gitignored ones, those above the checkout, and whatever they extend or reference. Each read
/// is confined and recorded, except that of an installed manifest: they number in thousands, and
/// installs are for the lockfile rules.
pub struct Watched {
    /// Canonical; nothing really lying outside of it is read but an installed manifest.
    pub trusted: PathBuf,
    pub reads: Reads,
}

impl FileSystem for Watched {
    fn new() -> Self {
        unreachable!("built with new_with_file_system")
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let real = match fs::canonicalize(path) {
            Ok(real) => real,
            // A file looked for and not there is the usual case.
            Err(e) if absent(e.kind()) => return Err(e),
            Err(e) => return Err(self.failed(path.to_path_buf(), e)),
        };
        let inside = real.strip_prefix(&self.trusted).ok();
        let package = real.file_name().is_some_and(|name| name == "package.json")
            && graph::installed(inside.unwrap_or(&real));
        if inside.is_none() && !package {
            self.record(real, Err(graph::OUTSIDE.to_string()));
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let bytes = match fs::read(&real) {
            Ok(bytes) => bytes,
            Err(e) => return Err(self.failed(real, e)),
        };
        if !package {
            self.record(real, Ok(config::md5_hex(&bytes)));
        }
        Ok(bytes)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        String::from_utf8(self.read(path)?).map_err(|e| {
            let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            self.failed(real, io::Error::new(io::ErrorKind::InvalidData, e))
        })
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        FileSystem::metadata(&FileSystemOs, path)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        FileSystem::symlink_metadata(&FileSystemOs, path)
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        FileSystem::read_link(&FileSystemOs, path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        FileSystem::canonicalize(&FileSystemOs, path)
    }
}

impl Watched {
    /// A failure stays, whatever another read of the file gives.
    fn record(&self, path: PathBuf, read: Result<String, String>) {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(reads.get(&path), Some(Err(_))) {
            reads.insert(path, read);
        }
    }

    fn failed(&self, path: PathBuf, error: io::Error) -> io::Error {
        self.record(path, Err(error.to_string()));
        error
    }
}

/// Whether `path` is a `tsconfig` that can be read and parsed.
pub(crate) fn is_sound(trusted: &Path, path: &Path) -> bool {
    graph::read_confined(trusted, path).is_ok_and(|(_, bytes)| parse(bytes).is_ok())
}

fn absent(kind: io::ErrorKind) -> bool {
    matches!(kind, io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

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
        let references = value.get("references").and_then(Value::as_array);
        for spec in references
            .into_iter()
            .flatten()
            .filter_map(|reference| reference.get("path")?.as_str())
        {
            let found = referenced(&dir.join(spec));
            if found.is_file() {
                queue.push(found);
            } else {
                chains
                    .broken
                    .push(format!("{shown}: references {spec:?} is not there"));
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

fn with_json(path: &Path) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(".json");
    PathBuf::from(name)
}

/// The file a reference to `path` stands for, picked as the resolver does.
fn referenced(path: &Path) -> PathBuf {
    if path.is_file() {
        path.to_path_buf()
    } else if path.is_dir() {
        path.join("tsconfig.json")
    } else {
        with_json(path)
    }
}

/// The file `extends = spec` names from `dir`, if it is there.
fn extended(dir: &Path, spec: &str) -> Option<PathBuf> {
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
