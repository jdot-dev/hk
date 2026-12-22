//! Canonical path validation backed by directory capabilities for actual I/O.
use cap_std::fs::{Dir, OpenOptions};
use std::{
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

#[derive(Debug, thiserror::Error)]
/// A rejected path or capability-backed filesystem operation.
pub enum JailError {
    #[error("path must stay inside the workdir; '..' is not allowed")]
    /// The path escapes the workdir.
    Escape,
    #[error("expected a regular file")]
    /// A regular file was required.
    NotFile,
    #[error("write failed after modifying {path}: {source}")]
    /// A write partially modified a file.
    Write {
        /// Modified file.
        path: PathBuf,
        /// Write failure.
        source: io::Error,
    },
    #[error("filesystem operation failed: {0}")]
    /// Filesystem failure.
    Io(#[from] io::Error),
}

impl JailError {
    /// Return the path modified by a failed write.
    pub fn written_path(&self) -> Option<PathBuf> {
        match self {
            Self::Write { path, .. } => Some(path.clone()),
            _ => None,
        }
    }
}

/// A canonical root with capability-backed file access.
pub struct Jail {
    root: PathBuf,
    dir: Dir,
}
impl Jail {
    /// Open a capability for an existing workdir.
    pub fn new(root: &Path) -> Result<Self, JailError> {
        let root = root.canonicalize()?;
        let dir = Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
        Ok(Self { root, dir })
    }

    // Resolve existing targets, or the nearest existing ancestor of a new target.
    // A dangling symlink is an error, not a missing ancestor. All actual operations
    // use the root capability too, preventing symlink swaps from escaping the jail.
    fn resolve(&self, path: &Path) -> Result<PathBuf, JailError> {
        if path.components().any(|c| c == Component::ParentDir) {
            return Err(JailError::Escape);
        }
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        if !target.starts_with(&self.root) {
            return Err(JailError::Escape);
        }
        let mut ancestor = target.as_path();
        let mut remainder = Vec::new();
        loop {
            match std::fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    remainder.push(ancestor.file_name().ok_or(JailError::Escape)?.to_owned());
                    ancestor = ancestor.parent().ok_or(JailError::Escape)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let resolved = ancestor.canonicalize()?;
        let mut relative = resolved
            .strip_prefix(&self.root)
            .map_err(|_| JailError::Escape)?
            .to_path_buf();
        for component in remainder.into_iter().rev() {
            relative.push(component);
        }
        if relative.as_os_str().is_empty() {
            relative.push(".");
        }
        Ok(relative)
    }

    /// Open a regular file for bounded reads at arbitrary offsets through one jailed handle.
    pub fn open_reader(&self, path: &Path) -> Result<std::fs::File, JailError> {
        let relative = self.resolve(path)?;
        if !self.dir.metadata(&relative)?.is_file() {
            return Err(JailError::NotFile);
        }
        let file = self.dir.open(&relative)?;
        if !file.metadata()?.is_file() {
            return Err(JailError::NotFile);
        }
        Ok(file.into_std())
    }

    /// Read a regular file up to the byte limit, reporting truncation.
    pub fn read(&self, path: &Path, max: usize) -> Result<(String, bool), JailError> {
        let file = self.open_reader(path)?;
        let mut bytes = Vec::new();
        file.take(max.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        let truncated = bytes.len() > max;
        bytes.truncate(max);
        Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
    }

    /// Resolve a safe destination without changing it.
    pub fn write_target(&self, path: &Path) -> Result<PathBuf, JailError> {
        let relative = self.resolve(path)?;
        match self.dir.metadata(&relative) {
            Ok(m) if !m.is_file() => Err(JailError::NotFile),
            Ok(_) => Ok(relative),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(relative),
            Err(e) => Err(e.into()),
        }
    }

    /// Write text beneath the workdir, returning its relative path.
    pub fn write(&self, path: &Path, content: &str) -> Result<PathBuf, JailError> {
        let relative = self.resolve(path)?;
        if let Some(parent) = relative.parent() {
            self.dir.create_dir_all(parent)?;
        }
        // cap-std resolves every component beneath its directory handle, including
        // the final component, before opening with create-or-truncate semantics.
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        match self.dir.metadata(&relative) {
            Ok(m) if !m.is_file() => return Err(JailError::NotFile),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut file = self.dir.open_with(&relative, &options)?;
        file.write_all(content.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|source| JailError::Write {
                path: relative.clone(),
                source,
            })?;
        Ok(relative)
    }

    /// List up to 10,001 sorted directory entries.
    pub fn entries(&self, path: &Path) -> Result<Vec<PathBuf>, JailError> {
        let relative = self.resolve(path)?;
        let mut entries = Vec::new();
        for entry in self.dir.read_dir(&relative)?.take(10_001) {
            entries.push(relative.join(entry?.file_name()));
        }
        entries.sort();
        Ok(entries)
    }

    /// Read the directory flag and file length through the jail.
    pub fn kind_and_size(&self, path: &Path) -> Result<(bool, u64), JailError> {
        let relative = self.resolve(path)?;
        let meta = self.dir.metadata(relative)?;
        if !meta.is_dir() && !meta.is_file() {
            return Err(JailError::NotFile);
        }
        Ok((meta.is_dir(), meta.len()))
    }

    /// Resolve a path to a canonical relative path.
    pub fn canonical_relative(&self, path: &Path) -> Result<PathBuf, JailError> {
        self.resolve(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn traversal_absolute_and_nested_paths() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let jail = Jail::new(root.path()).unwrap();
        assert!(jail.write(Path::new("../escape"), "no").is_err());
        assert!(jail.write(&outside.path().join("escape"), "no").is_err());
        assert!(jail.read(Path::new("nested/../file"), 10).is_err());
        assert_eq!(
            jail.write(Path::new("nested/deep/file"), "yes").unwrap(),
            Path::new("nested/deep/file")
        );
        assert_eq!(
            jail.read(Path::new("nested/deep/file"), 10).unwrap().0,
            "yes"
        );
        assert_eq!(
            jail.read(&root.path().join("nested/deep/file"), 10)
                .unwrap()
                .0,
            "yes"
        );
    }
    #[cfg(unix)]
    #[test]
    fn symlink_escapes_and_dangling_links() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "unchanged").unwrap();
        symlink(outside.path().join("secret"), root.path().join("file")).unwrap();
        symlink(outside.path(), root.path().join("dir")).unwrap();
        symlink(outside.path().join("missing"), root.path().join("dangling")).unwrap();
        let jail = Jail::new(root.path()).unwrap();
        for name in ["file", "dir/secret", "dir/new/deep/file", "dangling"] {
            assert!(jail.read(Path::new(name), 10).is_err(), "{name}");
            assert!(jail.write(Path::new(name), "bad").is_err(), "{name}");
        }
        assert!(jail.entries(Path::new("dir")).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.path().join("secret")).unwrap(),
            "unchanged"
        );
        assert!(!outside.path().join("new").exists());
        jail.write(Path::new("nested/file"), "inside").unwrap();
        symlink(root.path().join("nested/file"), root.path().join("inside")).unwrap();
        assert_eq!(jail.read(Path::new("inside"), 10).unwrap().0, "inside");
        assert_eq!(
            jail.write(Path::new("inside"), "changed").unwrap(),
            Path::new("nested/file")
        );
    }
}
