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
    /// All non-ignored plain absolute paths deleted between base and current (including non-source
    /// files whose bytes were not loaded into `files`), used to patch `FileTree` on Base.
    pub deleted_paths: FxHashSet<PathBuf>,
    /// Ancestor directories of deleted files that may no longer exist on disk.
    pub dirs: FxHashSet<PathBuf>,
    /// Direct child names of deleted files and `dirs`, indexed by parent directory for O(1)
    /// lookups in [`Self::read_dir_names`].
    deleted_dir_entries: FxHashMap<PathBuf, Vec<String>>,
    /// Precomputed directory-scoped stems (and `(grandparent, dir_name)` for `index.*`) of
    /// `deleted` files for O(1), zero-allocation resolution-reuse checks.
    pub deleted_stems: FxHashMap<PathBuf, FxHashSet<String>>,
    /// True if any file affecting module resolution, workspaces, or `package.json` manifests
    /// changed (`package.json`, `pnpm-workspace.yaml`, `tsconfig*.json`, `jsconfig*.json`,
    /// `.gitignore`).
    pub resolve_config_changed: bool,
    /// True if any static tool config affecting entry discovery changed (`vite.config.*`,
    /// `eslint.config.*`, `index.html`, etc.) without affecting module resolution.
    pub tool_config_changed: bool,
}

impl OverlayFs {
    /// Populate `dirs` and directory-scoped `deleted_stems` from `deleted` up to `root`.
    pub fn finalize_deleted(&mut self, root: &Path) {
        let root = crate::plain(root);
        self.dirs.clear();
        self.deleted_dir_entries.clear();
        self.deleted_stems.clear();
        for path in &self.deleted {
            if let (Some(parent), Some(name)) =
                (path.parent(), path.file_name().and_then(|s| s.to_str()))
            {
                self.deleted_dir_entries
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push(name.to_string());
            }
            if let (Some(parent), Some(stem)) = (path.parent(), bare_stem(path)) {
                self.deleted_stems
                    .entry(parent.to_path_buf())
                    .or_default()
                    .insert(stem.to_string());
                if stem == "index"
                    && let (Some(grandparent), Some(dir_name)) =
                        (parent.parent(), parent.file_name().and_then(|s| s.to_str()))
                {
                    self.deleted_stems
                        .entry(grandparent.to_path_buf())
                        .or_default()
                        .insert(dir_name.to_string());
                }
            }
            let mut cur = path.parent();
            while let Some(dir) = cur {
                if !dir.starts_with(root.as_ref()) || dir == root.as_ref() {
                    break;
                }
                if !self.dirs.insert(dir.to_path_buf()) {
                    break;
                }
                if let (Some(parent), Some(name)) =
                    (dir.parent(), dir.file_name().and_then(|s| s.to_str()))
                {
                    self.deleted_dir_entries
                        .entry(parent.to_path_buf())
                        .or_default()
                        .push(name.to_string());
                }
                cur = dir.parent();
            }
        }
        for names in self.deleted_dir_entries.values_mut() {
            names.sort();
            names.dedup();
        }
    }

    /// Whether `path` could be shadowed by a deleted file in the same directory during extension or
    /// `index.*` resolution.
    pub fn may_collide_with_deleted(&self, path: &Path) -> bool {
        if self.deleted_stems.is_empty() {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        let Some(stem) = bare_stem(path) else {
            return false;
        };
        if self
            .deleted_stems
            .get(parent)
            .is_some_and(|stems| stems.contains(stem))
        {
            return true;
        }
        if stem == "index"
            && let (Some(grandparent), Some(dir_name)) =
                (parent.parent(), parent.file_name().and_then(|s| s.to_str()))
            && self
                .deleted_stems
                .get(grandparent)
                .is_some_and(|stems| stems.contains(dir_name))
        {
            return true;
        }
        false
    }

    /// Borrow UTF-8 text directly from the in-memory overlay without allocating.
    ///
    /// Returns `Some(Err(NotFound))` if the path is absent in base, `Some(Ok(&str))` if the base
    /// bytes live in `self.files`, or `None` when the caller should read from disk.
    pub fn read_str(&self, path: &Path) -> Option<io::Result<&str>> {
        let p = crate::plain(path);
        if self.absent.contains(p.as_ref()) {
            return Some(Err(io::Error::new(
                io::ErrorKind::NotFound,
                "absent in overlay",
            )));
        }
        self.files.get(p.as_ref()).map(|bytes| {
            std::str::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        })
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
        crate::manifest::read_regular_to_string_capped_io(path)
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

    pub fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let p = crate::plain(path);
        if self.absent.contains(p.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "absent in overlay"));
        }
        let in_files = self.files.contains_key(p.as_ref());
        if in_files || self.dirs.contains(p.as_ref()) {
            // For `self.files`, preserve the overlay file's path identity rather than following a
            // Head-only symlink that may have replaced a Base regular file on disk.
            if !in_files
                && !self.deleted.contains(p.as_ref())
                && let Ok(canon) = std::fs::canonicalize(path)
            {
                return Ok(crate::simplify_path(&canon));
            }
            // Canonicalize the nearest existing ancestor on disk and re-append the suffix.
            let mut suffix = Vec::new();
            let mut cur = p.as_ref();
            while let Some(parent) = cur.parent() {
                if let Some(name) = cur.file_name() {
                    suffix.push(name.to_os_string());
                }
                if let Ok(mut base) = std::fs::canonicalize(parent) {
                    base = crate::simplify_path(&base);
                    for part in suffix.into_iter().rev() {
                        base.push(part);
                    }
                    return Ok(base);
                }
                cur = parent;
            }
            return Ok(p.into_owned());
        }
        std::fs::canonicalize(path).map(|c| crate::simplify_path(&c))
    }

    /// List file and subdirectory names directly inside `dir` as they existed in the base commit,
    /// sorted for determinism.
    pub fn read_dir_names(&self, dir: &Path) -> Vec<String> {
        let plain_dir = crate::plain(dir);
        let extra = self.deleted_dir_entries.get(plain_dir.as_ref());
        let check_absent = !self.absent.is_empty();
        if extra.is_none() {
            let mut out: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Ok(name) = entry.file_name().into_string()
                        && (!check_absent || !self.absent.contains(&plain_dir.join(&name)))
                    {
                        out.push(name);
                    }
                }
            }
            out.sort();
            return out;
        }
        let mut names: FxHashSet<String> = FxHashSet::default();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if let Ok(name) = entry.file_name().into_string()
                    && (!check_absent || !self.absent.contains(&plain_dir.join(&name)))
                {
                    names.insert(name);
                }
            }
        }
        if let Some(extra) = extra {
            for name in extra {
                if !check_absent || !self.absent.contains(&plain_dir.join(name)) {
                    names.insert(name.clone());
                }
            }
        }
        let mut out: Vec<String> = names.into_iter().collect();
        out.sort();
        out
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
        let in_files = self.overlay.files.contains_key(p.as_ref());
        if in_files || self.overlay.dirs.contains(p.as_ref()) {
            if !in_files
                && !self.overlay.deleted.contains(p.as_ref())
                && let Ok(canon) = self.os.canonicalize(path)
            {
                return Ok(canon);
            }
            // Canonicalize the nearest existing ancestor on disk and re-append the suffix.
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

    #[test]
    fn read_dir_names_indexes_deleted_files_and_dirs_and_excludes_absent() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/keep.ts"), "").unwrap();
        std::fs::write(root.join("src/added.ts"), "").unwrap();

        let mut overlay = OverlayFs::default();
        overlay.absent.insert(root.join("src/added.ts"));
        overlay.deleted.insert(root.join("src/removed.ts"));
        overlay.deleted.insert(root.join("src/old-dir/nested.ts"));
        overlay.finalize_deleted(&root);

        assert_eq!(
            overlay.read_dir_names(&root.join("src")),
            vec!["keep.ts", "old-dir", "removed.ts"]
        );
        assert_eq!(
            overlay.read_dir_names(&root.join("src/old-dir")),
            vec!["nested.ts"]
        );
    }

    #[test]
    fn deleted_stem_collisions_are_directory_scoped() {
        let root = PathBuf::from("/repo");
        let mut overlay = OverlayFs::default();
        overlay.deleted.insert(root.join("src/a/utils.ts"));
        overlay.deleted.insert(root.join("src/a/foo/index.ts"));
        overlay.finalize_deleted(&root);

        // Same directory stem or index shadowing collides
        assert!(overlay.may_collide_with_deleted(&root.join("src/a/utils.js")));
        assert!(overlay.may_collide_with_deleted(&root.join("src/a/utils/index.ts")));
        assert!(overlay.may_collide_with_deleted(&root.join("src/a/foo.ts")));

        // Different directory with the same stem does NOT collide
        assert!(!overlay.may_collide_with_deleted(&root.join("src/b/utils.ts")));
        assert!(!overlay.may_collide_with_deleted(&root.join("src/b/index.ts")));
        assert!(!overlay.may_collide_with_deleted(&root.join("src/b/foo.ts")));
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_preserves_overlay_file_identity_when_head_replaces_with_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/other.css"), ".other {}").unwrap();
        std::fs::write(root.join("src/real.css"), ".real {}").unwrap();
        // Head replaced Base's regular `theme.css` with a symlink to `other.css`.
        std::os::unix::fs::symlink(root.join("src/other.css"), root.join("src/theme.css")).unwrap();
        // Unchanged disk symlink (not in overlay).
        std::os::unix::fs::symlink(root.join("src/real.css"), root.join("src/link.css")).unwrap();

        let mut overlay = OverlayFs::default();
        overlay.files.insert(
            root.join("src/theme.css"),
            Arc::from(b".base-theme {}".as_slice()),
        );

        // Overlay file preserves its original path identity instead of following Head's symlink.
        assert_eq!(
            overlay.canonicalize(&root.join("src/theme.css")).unwrap(),
            root.join("src/theme.css")
        );
        // Unchanged disk symlink still canonicalizes to its target.
        assert_eq!(
            overlay.canonicalize(&root.join("src/link.css")).unwrap(),
            root.join("src/real.css")
        );
    }

    #[test]
    fn read_to_string_disk_fallback_enforces_manifest_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let big_pkg = root.join("package.json");
        let f = std::fs::File::create(&big_pkg).unwrap();
        f.set_len(16 * 1024 * 1024 + 1).unwrap();
        drop(f);

        let overlay = OverlayFs::default();
        assert!(
            overlay.read_to_string(&big_pkg).is_err(),
            "overlay disk fallback must reject files larger than 16 MiB"
        );
        assert!(
            crate::Manifest::read_with_overlay(&root, Some(&overlay)).is_none(),
            "Manifest::read_with_overlay must match Manifest::read on oversized disk files"
        );
        assert!(crate::Manifest::read(&root).is_none());

        // In-memory overlay entries still take precedence over disk.
        let mut with_mem = OverlayFs::default();
        with_mem
            .files
            .insert(big_pkg.clone(), Arc::from(br#"{"name":"mem"}"#.as_slice()));
        let m = crate::Manifest::read_with_overlay(&root, Some(&with_mem)).unwrap();
        assert_eq!(m.name.as_deref(), Some("mem"));
    }

    #[cfg(unix)]
    #[test]
    fn read_to_string_disk_fallback_rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let fifo = root.join("package.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should be available on unix");
        assert!(status.success(), "mkfifo failed");

        let overlay = OverlayFs::default();
        assert!(overlay.read_to_string(&fifo).is_err());
        assert!(crate::Manifest::read(&root).is_none());
        assert!(crate::Manifest::read_with_overlay(&root, Some(&overlay)).is_none());
    }
}
