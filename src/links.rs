//! Links and redirections that would carry a write out of the folder it is meant for.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::temp::{self, FileId};

/// The file of `git_dir` naming another repository, where git would then write its objects,
/// `--git-dir` or not. A clone has none.
pub(crate) fn common_dir_file(git_dir: &Path) -> Option<PathBuf> {
    let file = git_dir.join("commondir");
    fs::symlink_metadata(&file).is_ok().then_some(file)
}

/// The first link under `folder`, a second name of a file included. Git appends to a reflog in
/// place, so through either. Under `objects`, hard links are how a local clone shares the objects
/// of its source, and git never rewrites one.
pub(crate) fn link_inside(folder: &Path, objects: &Path) -> Result<Option<PathBuf>, String> {
    let unread = |e: io::Error| format!("cannot list {}: {e}", folder.display());
    for entry in fs::read_dir(folder).map_err(unread)? {
        let path = entry.map_err(unread)?.path();
        let meta = fs::symlink_metadata(&path).map_err(unread)?;
        if temp::is_link(&meta)
            || (meta.is_file()
                && !path.starts_with(objects)
                && temp::link_count(&path).map_err(unread)? > 1)
        {
            return Ok(Some(path));
        }
        if meta.is_dir()
            && let Some(link) = link_inside(&path, objects)?
        {
            return Ok(Some(link));
        }
    }
    Ok(None)
}

/// A link standing at `root` or at a folder above one of `paths`, relative to it. What is written
/// or removed below lands elsewhere, through a Windows junction included.
pub(crate) fn linked_folder<'a>(
    root: &Path,
    paths: impl IntoIterator<Item = &'a str>,
) -> Option<PathBuf> {
    let mut folders = BTreeSet::new();
    for path in paths {
        folders.extend(Path::new(path).ancestors().skip(1).map(Path::to_path_buf));
    }
    folders
        .into_iter()
        .map(|folder| root.join(folder))
        .find(|folder| fs::symlink_metadata(folder).is_ok_and(|m| temp::is_link(&m)))
}

/// The file at `path` when writing it in place changes it and nothing else: under `root` with no
/// link above it, no link itself, and known by this name only.
pub(crate) fn sole_file(root: &Path, path: &Path) -> Option<FileId> {
    let rel = path.strip_prefix(root).ok()?;
    if linked_folder(root, [rel.to_string_lossy().as_ref()]).is_some() {
        return None;
    }
    if temp::is_link(&fs::symlink_metadata(path).ok()?) {
        return None;
    }
    temp::file_id(path).ok().filter(|file| file.names == 1)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    #[test]
    fn a_sole_file_is_the_same_until_another_stands_there_or_it_gains_a_name() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("dokimasia-sole-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("first");
        fs::write(&file, "bytes").unwrap();
        let written = sole_file(&root, &file);
        assert!(written.is_some());

        fs::write(&file, "other bytes").unwrap();
        assert_eq!(sole_file(&root, &file), written);
        fs::rename(&file, root.join("aside")).unwrap();
        assert_eq!(sole_file(&root, &file), None);
        fs::write(&file, "bytes").unwrap();
        assert_ne!(sole_file(&root, &file), written);
        fs::hard_link(&file, root.join("second")).unwrap();
        assert_eq!(sole_file(&root, &file), None);
    }
}
