//! Filesystem durability helpers for staged installs.
//!
//! Rename gives atomic visibility, not durability: after a crash or
//! filesystem journal abort, a freshly renamed tree can reappear with
//! zero-byte files when only its metadata reached disk. Staged payloads are
//! therefore synced file-by-file and directory-by-directory before
//! activation, and the destination parent is synced after the rename before
//! any backup of the previous install is discarded.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Syncs one regular file's data and metadata to storage.
pub fn sync_file(path: &Path) -> io::Result<()> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| io::Error::new(error.kind(), format!("sync {}: {error}", path.display())))
}

/// Syncs one directory's entries to storage.
///
/// Directory sync is a Unix concept; on other platforms this is a no-op so
/// callers can share one activation sequence.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        match fs::File::open(path).and_then(|file| file.sync_all()) {
            Ok(()) => Ok(()),
            // Some filesystems (FUSE, Android shared storage, older NFS)
            // cannot sync directories at all. File data is already synced
            // by sync_tree; failing the whole install for an unsupported
            // directory operation would trade a weaker guarantee for no
            // install, so degrade explicitly here.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("sync {}: {error}", path.display()),
            )),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Syncs every regular file under `root`, then every directory bottom-up.
///
/// Symlinks are not followed: their directory entries are covered by syncing
/// the containing directory, and following a link could sync (or fail on) a
/// target outside the staged tree. Empty regular files are synced like any
/// other file; rejecting zero-byte payloads is a validation concern for the
/// caller, which knows which files must be non-empty.
pub fn sync_tree(root: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_file() {
        return sync_file(root);
    }
    if !metadata.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot sync non-directory tree root {}", root.display()),
        ));
    }

    let mut dirs = vec![root.to_path_buf()];
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                dirs.push(path.clone());
                stack.push(path);
            } else if file_type.is_file() {
                files.push(path);
            }
        }
    }

    for file in &files {
        sync_file(file)?;
    }
    // Deepest directories first so each parent sync covers entries whose
    // own contents are already durable.
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in &dirs {
        sync_dir(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::sync_tree;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "shdeps-durability-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sync_tree_accepts_nested_nonempty_payload() {
        let root = temp_dir("nested");
        fs::create_dir_all(root.join("man/man1")).unwrap();
        fs::write(root.join("shdeps"), b"binary").unwrap();
        fs::write(root.join("man/man1/shdeps.1"), b"page").unwrap();

        sync_tree(&root).unwrap();
    }

    #[test]
    fn sync_tree_accepts_legitimately_empty_payload_file() {
        let root = temp_dir("zero");
        fs::write(root.join("shdeps"), b"binary").unwrap();
        fs::write(root.join("placeholder"), b"").unwrap();

        sync_tree(&root).unwrap();
    }

    #[test]
    fn sync_tree_rejects_missing_root() {
        let root = temp_dir("missing").join("absent");
        assert!(sync_tree(&root).is_err());
    }
}
