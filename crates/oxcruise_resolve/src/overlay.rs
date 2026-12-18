use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oxc_resolver::{FileMetadata, FileSystem, FileSystemOs, ResolveError};
use rustc_hash::{FxHashMap, FxHashSet};

/// In-memory filesystem overlay representing a base git commit on top of the current working tree.
///
/// Immutable once constructed so rayon workers can read it lock-free.
#[derive(Debug, Default)]
pub struct OverlayFs {
    /// Plain absolute paths that did not exist in the base commit (added/untracked in current).
    pub absent: FxHashSet<PathBuf>,
    /// Plain absolute paths whose base bytes differ from disk (modified or deleted in current).
    pub files: FxHashMap<PathBuf, Arc<[u8]>>,
    /// Plain absolute paths that existed in base and were deleted in current (subset of `files`).
    pub deleted: FxHashSet<PathBuf>,
    /// Ancestor directories of deleted files that may no longer exist on disk.
    pub dirs: FxHashSet<PathBuf>,
    /// Precomputed stems (and parent dir name for `index.*`) of `deleted` files for O(1)
    /// resolution-reuse checks.
    pub deleted_stems: FxHashSet<String>,
    /// True if any `package.json`, `tsconfig*.json`, `jsconfig*.json`, `pnpm-workspace.yaml`,
    /// `.gitignore`, or tool config changed between base and current.
    pub config_changed: bool,
}

impl OverlayFs {
    /// Populate `dirs` and `deleted_stems` from `deleted` up to `root`.
    pub fn finalize_deleted(&mut self, root: &Path) {
        let root = crate::plain(root);
        self.dirs.clear();
        self.deleted_stems.clear();
        for path in &self.deleted {
            for stem in path_stems(path) {
                self.deleted_stems.insert(stem);
            }
            let mut cur = path.parent();
            while let Some(dir) = cur {
                if !dir.starts_with(root.as_ref()) || dir == root.as_ref() {
                    break;
                }
                if !self.dirs.insert(dir.to_path_buf()) {
                    break;
                }
                cur = dir.parent();
            }
        }
    }

    /// Whether `path` could be shadowed by a deleted file during extension or `index.*` resolution.
    pub fn may_collide_with_deleted(&self, path: &Path) -> bool {
        if self.deleted_stems.is_empty() {
            return false;
        }
        if let Some(stem) = bare_stem(path) {
            if self.deleted_stems.contains(stem) {
                return true;
            }
            if stem == "index"
                && let Some(dir_name) = path
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                && self.deleted_stems.contains(dir_name)
            {
                return true;
            }
        }
        false
    }

    pub fn read_bytes(&self, path: &Path) -> io::Result<Vec<u8>> {
        let p = crate::plain(path);
        if self.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if let Some(bytes) = self.files.get(p.as_ref()) {
            return Ok(bytes.to_vec());
        }
        std::fs::read(path)
    }

    pub fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let p = crate::plain(path);
        if self.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if let Some(bytes) = self.files.get(p.as_ref()) {
            return String::from_utf8(bytes.to_vec())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        std::fs::read_to_string(path)
    }

    pub fn is_file(&self, path: &Path) -> bool {
        let p = crate::plain(path);
        if self.absent.contains(p.as_ref()) {
            return false;
        }
        if self.files.contains_key(p.as_ref()) {
            return true;
        }
        if self.dirs.contains(p.as_ref()) {
            return false;
        }
        path.is_file()
    }
}

fn bare_stem(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    for suffix in [".d.ts", ".d.mts", ".d.cts"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return Some(stem);
        }
    }
    path.file_stem()?.to_str()
}

fn path_stems(path: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(2);
    if let Some(stem) = bare_stem(path) {
        out.push(stem.to_string());
        if stem == "index"
            && let Some(dir_name) = path
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str())
        {
            out.push(dir_name.to_string());
        }
    }
    out
}

/// [`oxc_resolver::FileSystem`] backed by an [`OverlayFs`] falling back to [`FileSystemOs`].
pub(crate) struct OverlayFsHandle {
    overlay: Arc<OverlayFs>,
    os: FileSystemOs,
}

impl OverlayFsHandle {
    pub(crate) fn new(overlay: Arc<OverlayFs>) -> Self {
        Self {
            overlay,
            os: FileSystemOs::new(),
        }
    }
}

impl FileSystem for OverlayFsHandle {
    fn new() -> Self {
        Self {
            overlay: Arc::new(OverlayFs::default()),
            os: FileSystemOs::new(),
        }
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let p = crate::plain(path);
        if self.overlay.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if let Some(bytes) = self.overlay.files.get(p.as_ref()) {
            return Ok(bytes.to_vec());
        }
        self.os.read(path)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let p = crate::plain(path);
        if self.overlay.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if let Some(bytes) = self.overlay.files.get(p.as_ref()) {
            return String::from_utf8(bytes.to_vec())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        self.os.read_to_string(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let p = crate::plain(path);
        if self.overlay.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if self.overlay.files.contains_key(p.as_ref()) {
            return Ok(FileMetadata::new(true, false, false));
        }
        if self.overlay.dirs.contains(p.as_ref()) {
            return Ok(FileMetadata::new(false, true, false));
        }
        self.os.metadata(path)
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        let p = crate::plain(path);
        if self.overlay.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if self.overlay.files.contains_key(p.as_ref()) {
            return Ok(FileMetadata::new(true, false, false));
        }
        if self.overlay.dirs.contains(p.as_ref()) {
            return Ok(FileMetadata::new(false, true, false));
        }
        self.os.symlink_metadata(path)
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        let p = crate::plain(path);
        if self.overlay.absent.contains(p.as_ref()) {
            return Err(ResolveError::from(io::Error::new(
                io::ErrorKind::NotFound,
                "absent in overlay",
            )));
        }
        if self.overlay.files.contains_key(p.as_ref()) || self.overlay.dirs.contains(p.as_ref()) {
            return Err(ResolveError::from(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a symlink",
            )));
        }
        self.os.read_link(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let p = crate::plain(path);
        if self.overlay.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        if self.overlay.files.contains_key(p.as_ref()) || self.overlay.dirs.contains(p.as_ref()) {
            if let Ok(canon) = self.os.canonicalize(path) {
                return Ok(canon);
            }
            // Virtual deleted file/dir: canonicalize the nearest existing ancestor on disk.
            let mut suffix = Vec::new();
            let mut cur = p.as_ref();
            while let Some(parent) = cur.parent() {
                if let Some(name) = cur.file_name() {
                    suffix.push(name.to_os_string());
                }
                if let Ok(mut base) = self.os.canonicalize(parent) {
                    for part in suffix.into_iter().rev() {
                        base.push(part);
                    }
                    return Ok(base);
                }
                cur = parent;
            }
            return Ok(p.into_owned());
        }
        self.os.canonicalize(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResolveConfig, ResolveMode, Resolver, Target};

    #[test]
    fn overlay_resolves_modified_deleted_and_absent_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.ts"), "export const a = 1;").unwrap();
        std::fs::write(root.join("src/added.ts"), "export const added = 1;").unwrap();

        let mut overlay = OverlayFs::default();
        overlay.absent.insert(root.join("src/added.ts"));
        overlay.files.insert(
            root.join("src/deleted/b.ts"),
            Arc::from(b"export const b = 2;".as_slice()),
        );
        overlay.deleted.insert(root.join("src/deleted/b.ts"));
        overlay.finalize_deleted(&root);

        let mut cfg = ResolveConfig::new(&root);
        cfg.overlay = Some(Arc::new(overlay));
        let resolver = Resolver::new(cfg);

        // Added file is absent in base -> Unresolved
        let r_added = resolver.resolve(&root.join("src/a.ts"), "./added", ResolveMode::Esm);
        assert!(
            matches!(r_added.target, Target::Unresolved(_)),
            "{r_added:?}"
        );

        // Deleted file exists in base -> Local
        let r_del = resolver.resolve(&root.join("src/a.ts"), "./deleted/b", ResolveMode::Esm);
        assert_eq!(r_del.target, Target::Local(root.join("src/deleted/b.ts")));
    }
}
