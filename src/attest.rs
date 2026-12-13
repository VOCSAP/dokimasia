//! Content manifest of files and folders, to prove that nothing under them changed.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::temp;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Entry {
    /// Recorded so that an empty folder counts.
    Dir,
    File {
        sha256: String,
        bytes: u64,
    },
    /// A symbolic link or junction, never followed.
    Link {
        target: String,
    },
}

/// Entries by `/`-separated path relative to the root.
pub type Manifest = BTreeMap<String, Entry>;

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether the links met may point anywhere, or only inside the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Links {
    Anywhere,
    /// The content behind a link leaving the root would go unattested, so it is refused.
    InsideRoot,
}

/// Adds each of `paths` under `root`, folders with all they hold; an absent path adds
/// nothing, so it shows as a difference against a manifest that had it.
pub fn add<'a>(
    manifest: &mut Manifest,
    root: &Path,
    paths: impl IntoIterator<Item = &'a str>,
    links: Links,
) -> Result<(), String> {
    let resolved_root = temp::resolved(root);
    let mut todo: Vec<String> = paths.into_iter().map(str::to_string).collect();
    while let Some(rel) = todo.pop() {
        let path = root.join(&rel);
        let failed = |e: io::Error| format!("{rel}: {e}");
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(failed(e)),
        };
        let entry = if temp::is_link(&meta) {
            if links == Links::InsideRoot
                && !path
                    .canonicalize()
                    .is_ok_and(|to| to.starts_with(&resolved_root))
            {
                return Err(format!("{rel}: a link that leaves the mirror"));
            }
            Entry::Link {
                target: fs::read_link(&path)
                    .map_err(failed)?
                    .to_string_lossy()
                    .into_owned(),
            }
        } else if meta.is_dir() {
            for child in fs::read_dir(&path).map_err(failed)? {
                let name = child.map_err(failed)?.file_name();
                todo.push(format!("{rel}/{}", name.to_string_lossy()));
            }
            Entry::Dir
        } else {
            let mut hasher = Sha256::new();
            let mut file = fs::File::open(&path).map_err(failed)?;
            let bytes = io::copy(&mut file, &mut hasher).map_err(failed)?;
            Entry::File {
                sha256: hex(&hasher.finalize()),
                bytes,
            }
        };
        manifest.insert(rel, entry);
    }
    Ok(())
}

/// The first path that differs, with what happened to it.
pub fn difference(expected: &Manifest, found: &Manifest) -> Option<String> {
    let changed = expected
        .iter()
        .find_map(|(path, entry)| match found.get(path) {
            None => Some(format!("{path}: removed")),
            Some(now) if now != entry => Some(format!("{path}: changed")),
            Some(_) => None,
        });
    changed.or_else(|| {
        found
            .keys()
            .find(|path| !expected.contains_key(*path))
            .map(|path| format!("{path}: added"))
    })
}
