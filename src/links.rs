//! Links and redirections that would carry a write out of the folder it is meant for.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::temp;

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

/// Whether writing `path` in place stays under `root`: no link above it, and the file is neither
/// a link nor known by more than the `names` it had.
pub(crate) fn writes_in_place(root: &Path, path: &Path, names: u64) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    if linked_folder(root, [rel.to_string_lossy().as_ref()]).is_some() {
        return false;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => !temp::is_link(&meta) && temp::link_count(path).is_ok_and(|now| now <= names),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    #[test]
    fn a_file_is_written_in_place_while_it_gains_no_name() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("dokimasia-names-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("first");
        fs::write(&file, "bytes").unwrap();
        fs::hard_link(&file, root.join("second")).unwrap();

        assert!(writes_in_place(&root, &file, 2));
        assert!(!writes_in_place(&root, &file, 1));
        assert!(writes_in_place(&root, &root.join("removed"), 1));
    }
}
