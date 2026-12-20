//! Resolution and classification of dependencies.
//!
//! Wraps one shared [`oxc_resolver::Resolver`] and turns its answer into what
//! oxcruise needs: a graph target plus depcruise-compatible dependency types.

mod classify;
mod manifest;
mod options;
mod overlay;
mod scripts;
mod workspace;

pub use classify::{
    Resolved, Target, bare_package_name, core as classify_core, is_skipped_specifier,
    tsconfig_paths_match,
};
pub use manifest::{InstalledMeta, Manifest, PreloadedInstalled, scan_dependency_members};
pub use options::{ResolveConfig, ResolveMode, TsconfigMode};
pub use overlay::OverlayFs;
pub use oxc_resolver::TsConfig;
pub use scripts::{ScriptUses, extract_script_uses};
pub use workspace::{Workspace, WorkspacePackage};

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use oxc_resolver::{ResolveError, Resolver as OxcResolver, ResolverGeneric, ResolverImpl};
use oxcruise_core::DepKinds;

enum OxcBackend {
    Os(OxcResolver),
    Overlay(ResolverGeneric<overlay::OverlayFsHandle>),
}

impl OxcBackend {
    #[inline]
    fn as_impl(&self) -> &ResolverImpl {
        match self {
            Self::Os(r) => r,
            Self::Overlay(r) => r,
        }
    }
}

pub struct Resolver {
    esm: OxcBackend,
    cjs: OxcBackend,
    config: ResolveConfig,
    /// `config.root` without a Windows verbatim prefix, for `relative`.
    plain_root: PathBuf,
    manifests: manifest::ManifestCache,
    workspace: Workspace,
}

impl Resolver {
    pub fn new(config: ResolveConfig) -> Self {
        Self::new_with_pkg_json_dirs(config, None)
    }

    /// Build a resolver, optionally reusing pre-walked directories containing `package.json`
    /// from an earlier root walk to avoid a second filesystem traversal for workspace discovery.
    pub fn new_with_pkg_json_dirs(
        config: ResolveConfig,
        pkg_json_dirs: Option<&[PathBuf]>,
    ) -> Self {
        let manifests = manifest::ManifestCache::new(config.overlay.clone());
        let workspace =
            Workspace::discover_seeded(&config.root, &manifests, config.threads, pkg_json_dirs);
        Self::with_parts(config, manifests, workspace)
    }

    /// Build a resolver reusing an already-discovered [`Workspace`] (used when `!overlay.resolve_config_changed`).
    pub fn new_with_workspace(config: ResolveConfig, workspace: Workspace) -> Self {
        let manifests = manifest::ManifestCache::new(config.overlay.clone());
        Self::with_parts(config, manifests, workspace)
    }

    fn with_parts(
        config: ResolveConfig,
        manifests: manifest::ManifestCache,
        workspace: Workspace,
    ) -> Self {
        let esm_opts = options::to_oxc(&config, ResolveMode::Esm);
        let cjs_opts = options::to_oxc(&config, ResolveMode::Cjs);
        // Share the underlying filesystem, package.json, and tsconfig cache between ESM and CJS.
        let (esm, cjs) = match &config.overlay {
            None => {
                let esm = OxcResolver::new(esm_opts);
                let cjs = esm.clone_with_options(cjs_opts);
                (OxcBackend::Os(esm), OxcBackend::Os(cjs))
            }
            Some(ov) => {
                let esm = ResolverGeneric::new_with_file_system(
                    overlay::OverlayFsHandle::new(std::sync::Arc::clone(ov)),
                    esm_opts,
                );
                let cjs = esm.clone_with_options(cjs_opts);
                (OxcBackend::Overlay(esm), OxcBackend::Overlay(cjs))
            }
        };
        Self {
            esm,
            cjs,
            plain_root: simplify_path(&config.root),
            config,
            manifests,
            workspace,
        }
    }

    pub fn root(&self) -> &Path {
        &self.config.root
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Whether tsconfig discovery/resolution is enabled for this resolver.
    #[inline]
    pub fn uses_tsconfig(&self) -> bool {
        !matches!(self.config.tsconfig, TsconfigMode::None)
    }

    /// Find the `tsconfig.json` governing `from_file`, or `None` when tsconfig resolution is
    /// disabled or no tsconfig applies.
    pub fn find_tsconfig(&self, from_file: &Path) -> Option<std::sync::Arc<TsConfig>> {
        if !self.uses_tsconfig() {
            return None;
        }
        let from_file = &*plain(from_file);
        self.oxc(ResolveMode::Esm)
            .find_tsconfig(from_file)
            .ok()
            .flatten()
    }

    /// Resolve `specifier` as written in `from_file` (an absolute path).
    pub fn resolve(&self, from_file: &Path, specifier: &str, mode: ResolveMode) -> Resolved {
        self.resolve_with_manifest(from_file, specifier, mode, None)
    }

    /// Like [`Resolver::resolve`], reusing an already-fetched `from_manifest` for `from_file`'s
    /// directory (`Some(None)` means no manifest exists above `from_file`).
    pub fn resolve_with_manifest(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: Option<Option<&Manifest>>,
    ) -> Resolved {
        let lookup = match from_manifest {
            Some(m) => classify::ManifestLookup::Known(m),
            None => classify::ManifestLookup::Uncached,
        };
        self.resolve_inner(from_file, specifier, mode, lookup, None)
    }

    /// Like [`Resolver::resolve_with_manifest`], lazily populating `from_manifest` only when the
    /// dependency actually resolves to an npm package, and reusing `from_tsconfig` during alias
    /// classification.
    pub fn resolve_with_cached_context(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: &mut Option<Option<std::sync::Arc<Manifest>>>,
        from_tsconfig: Option<Option<&TsConfig>>,
    ) -> Resolved {
        self.resolve_inner(
            from_file,
            specifier,
            mode,
            classify::ManifestLookup::Lazy(from_manifest),
            from_tsconfig,
        )
    }

    fn resolve_inner(
        &self,
        from_file: &Path,
        specifier: &str,
        mode: ResolveMode,
        from_manifest: classify::ManifestLookup<'_>,
        from_tsconfig: Option<Option<&TsConfig>>,
    ) -> Resolved {
        if classify::is_skipped_specifier(specifier) {
            return Resolved {
                target: Target::Skip,
                kinds: DepKinds::empty(),
            };
        }
        if specifier.starts_with("node:") {
            return classify::core(specifier);
        }
        // oxc_resolver's tsconfig discovery does not recognise `\\?\` paths.
        let from_file = &*plain(from_file);
        match self.oxc(mode).resolve_file(from_file, specifier) {
            Ok(res) => classify::resolved(
                self,
                from_file,
                from_manifest,
                from_tsconfig,
                specifier,
                res.into_path_buf(),
            ),
            Err(ResolveError::Builtin { resolved, .. }) => classify::core(&resolved),
            Err(e) => classify::unresolved(&e),
        }
    }

    pub(crate) fn oxc(&self, mode: ResolveMode) -> &ResolverImpl {
        match mode {
            ResolveMode::Esm => self.esm.as_impl(),
            ResolveMode::Cjs => self.cjs.as_impl(),
        }
    }
    pub(crate) fn config(&self) -> &ResolveConfig {
        &self.config
    }
    pub(crate) fn manifest_for(&self, dir: &Path) -> Option<std::sync::Arc<Manifest>> {
        self.manifests.nearest(dir)
    }

    /// The `package.json` that governs files in `dir`: the nearest one in `dir` or above.
    /// The same lookup that classifies `npm-*` dependencies, so the two always agree.
    pub fn nearest_manifest(&self, dir: &Path) -> Option<std::sync::Arc<Manifest>> {
        self.manifests.nearest(dir)
    }

    /// Build a [`oxcruise_core::DeclaredManifest`] using this resolver's workspace and
    /// installed-package cache, optionally returning the parsed `package.json` JSON value when
    /// `need_doc` is true.
    pub fn declared_manifest(
        &self,
        manifest: &Manifest,
        root: &Path,
        peers: bool,
        need_doc: bool,
    ) -> (oxcruise_core::DeclaredManifest, Option<serde_json::Value>) {
        manifest.declared_inner(
            root,
            peers,
            need_doc,
            Some(&self.workspace),
            Some(&self.manifests),
            None,
        )
    }

    /// Like [`Resolver::declared_manifest`], using lock-free pre-resolved installed-package
    /// metadata.
    pub fn declared_manifest_with_preloaded(
        &self,
        manifest: &Manifest,
        root: &Path,
        peers: bool,
        need_doc: bool,
        preloaded: Option<&PreloadedInstalled>,
    ) -> (oxcruise_core::DeclaredManifest, Option<serde_json::Value>) {
        manifest.declared_inner(
            root,
            peers,
            need_doc,
            Some(&self.workspace),
            Some(&self.manifests),
            preloaded,
        )
    }

    /// Path relative to the cruise root, with `/` separators. Paths outside the
    /// root keep their `..` segments.
    pub fn relative(&self, path: &Path) -> String {
        relative_plain(&self.plain_root, path)
    }
}

/// Drops the Windows verbatim prefix (`\\?\C:\x` -> `C:\x`, `\\?\UNC\h\s` -> `\\h\s`).
///
/// `Path::canonicalize` returns verbatim paths on Windows while the resolver and most
/// tools return plain ones, and `strip_prefix` treats the two spellings as unrelated.
/// Other verbatim forms (`\\?\Volume{..}`) and non-Windows paths are returned as is.
pub fn simplify_path(path: &Path) -> PathBuf {
    strip_verbatim(path).into_owned()
}

fn strip_verbatim(path: &Path) -> Cow<'_, Path> {
    let Some(s) = path.to_str() else {
        return Cow::Borrowed(path);
    };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return Cow::Owned(PathBuf::from(format!(r"\\{rest}")));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => Cow::Owned(PathBuf::from(rest)),
        _ => Cow::Borrowed(path),
    }
}

/// [`simplify_path`] without copying the paths that need no change.
#[cfg(windows)]
pub(crate) fn plain(path: &Path) -> Cow<'_, Path> {
    strip_verbatim(path)
}

/// On Unix, OS paths never carry a Windows verbatim prefix.
#[cfg(not(windows))]
#[inline]
pub(crate) fn plain(path: &Path) -> Cow<'_, Path> {
    Cow::Borrowed(path)
}

pub fn relative_to(root: &Path, path: &Path) -> String {
    relative_plain(&plain(root), path)
}

/// [`relative_to`] for a `root` that is already plain.
fn relative_plain(root: &Path, path: &Path) -> String {
    #[cfg(unix)]
    {
        let root_bytes = root.as_os_str().as_encoded_bytes();
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let root_trimmed = if root_bytes.len() > 1 {
            root_bytes.strip_suffix(b"/").unwrap_or(root_bytes)
        } else {
            root_bytes
        };
        if let Some(rest) = path_bytes.strip_prefix(root_trimmed) {
            let rel_bytes = if root_trimmed == b"/" || rest.is_empty() {
                Some(rest)
            } else {
                rest.strip_prefix(b"/")
            };
            if let Some(rel_bytes) = rel_bytes
                && !rel_bytes.starts_with(b"/")
                && rel_bytes != b"."
                && !rel_bytes.starts_with(b"./")
                && let Ok(s) = std::str::from_utf8(rel_bytes)
            {
                return s.to_owned();
            }
        }
    }
    let path = plain(path);
    let rel = match path.strip_prefix(root) {
        Ok(r) => Cow::Borrowed(r),
        Err(_) => Cow::Owned(diff_paths(&path, root).unwrap_or_else(|| path.to_path_buf())),
    };
    let s = rel.to_string_lossy();
    #[cfg(windows)]
    if s.contains('\\') {
        return s.replace('\\', "/");
    }
    s.into_owned()
}

fn diff_paths(path: &Path, base: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let (mut a, mut b) = (path.components(), base.components());
    let mut out: Vec<Component> = vec![];
    loop {
        match (a.next(), b.next()) {
            (None, None) => break,
            (Some(x), None) => {
                out.push(x);
                out.extend(a);
                break;
            }
            (None, Some(_)) => out.push(Component::ParentDir),
            (Some(x), Some(y)) if out.is_empty() && x == y => {}
            (Some(x), Some(_)) => {
                out.push(Component::ParentDir);
                for _ in b {
                    out.push(Component::ParentDir);
                }
                out.push(x);
                out.extend(a);
                break;
            }
        }
    }
    Some(out.iter().map(|c| c.as_os_str()).collect())
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn simplify_path_drops_only_drive_and_unc_verbatim_prefixes() {
        let p = |s: &str| simplify_path(Path::new(s));
        assert_eq!(p(r"\\?\D:\a\b"), PathBuf::from(r"D:\a\b"));
        assert_eq!(p(r"\\?\UNC\host\share\x"), PathBuf::from(r"\\host\share\x"));
        assert_eq!(p(r"\\?\Volume{1}\x"), PathBuf::from(r"\\?\Volume{1}\x"));
        assert_eq!(p("/a/b"), PathBuf::from("/a/b"));
    }

    #[cfg(windows)]
    #[test]
    fn relative_to_treats_verbatim_and_plain_spellings_alike() {
        assert_eq!(
            relative_to(Path::new(r"\\?\D:\a"), Path::new(r"D:\a\src\x.ts")),
            "src/x.ts"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relative_plain_unix_fast_path_handles_edge_cases() {
        let rel = |r: &str, p: &str| relative_plain(Path::new(r), Path::new(p));
        // Inside root
        assert_eq!(rel("/repo", "/repo/src/a.ts"), "src/a.ts");
        assert_eq!(rel("/repo/", "/repo/src/a.ts"), "src/a.ts");
        assert_eq!(rel("/", "/src/a.ts"), "src/a.ts");
        // Equal to root
        assert_eq!(rel("/repo", "/repo"), "");
        assert_eq!(rel("/repo/", "/repo"), "");
        // Sibling prefix must NOT be falsely stripped
        assert_eq!(rel("/repo", "/repo2/src/a.ts"), "../repo2/src/a.ts");
        // Outside root
        assert_eq!(rel("/repo/sub", "/other/a.ts"), "../../other/a.ts");
        // Redundant slashes / curdir fall back cleanly
        assert_eq!(rel("/repo", "/repo/./src/a.ts"), "src/a.ts");
        assert_eq!(rel("/repo", "/repo//src/a.ts"), "src/a.ts");
    }
}
