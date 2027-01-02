use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use oxcruise_core::{DeclaredDep, DeclaredManifest, DepKinds, DepSection, LineIndex, strip_jsonc};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;

/// Maximum manifest or tsconfig size read from disk (16 MiB), guarding against oversized files.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Open `path`, verify it refers to a regular file within [`MAX_MANIFEST_BYTES`], and read its
/// bytes. Checks `metadata` before opening so FIFOs/devices do not block on `open()`, then
/// re-checks `file.metadata()` on the open handle to guard against TOCTOU swaps.
pub(crate) fn read_regular_bytes_capped_io(path: &Path) -> std::io::Result<Vec<u8>> {
    let pre = std::fs::metadata(path)?;
    if !pre.is_file() || pre.len() > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file is not a regular file or exceeds size limit",
        ));
    }
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file is not a regular file or exceeds size limit",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(buf)
}

fn read_regular_bytes_capped(path: &Path) -> Option<Vec<u8>> {
    read_regular_bytes_capped_io(path).ok()
}

pub fn read_regular_to_string_capped_io(path: &Path) -> std::io::Result<String> {
    let bytes = read_regular_bytes_capped_io(path)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn read_regular_to_string_capped(path: &Path) -> Option<String> {
    read_regular_to_string_capped_io(path).ok()
}

/// Dependency names from a `package.json` map section, ignoring version values during parsing.
#[derive(Debug, Default, Clone)]
pub struct DepNameSet(FxHashSet<String>);

impl DepNameSet {
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    pub fn into_sorted_vec(self) -> Vec<String> {
        let mut out: Vec<String> = self.0.into_iter().collect();
        out.sort();
        out
    }
}

impl<'de> Deserialize<'de> for DepNameSet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = DepNameSet;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a dependency map")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut set = FxHashSet::default();
                while let Some((k, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                    set.insert(k);
                }
                Ok(DepNameSet(set))
            }
        }
        d.deserialize_map(Visitor)
    }
}

/// The slice of `package.json` that classification needs.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    #[serde(skip)]
    pub dir: PathBuf,
    pub name: Option<String>,
    #[serde(default)]
    pub dependencies: DepNameSet,
    #[serde(default)]
    pub dev_dependencies: DepNameSet,
    #[serde(default)]
    pub peer_dependencies: DepNameSet,
    #[serde(default)]
    pub optional_dependencies: DepNameSet,
    #[serde(default, alias = "bundleDependencies")]
    pub bundled_dependencies: Option<serde_json::Value>,
    #[serde(default)]
    pub deprecated: Option<serde_json::Value>,
    pub workspaces: Option<serde_json::Value>,
}

impl Manifest {
    pub fn read(dir: &Path) -> Option<Self> {
        Self::read_with_overlay(dir, None)
    }

    pub fn read_with_overlay(dir: &Path, overlay: Option<&crate::OverlayFs>) -> Option<Self> {
        let path = dir.join("package.json");
        let text = match overlay {
            Some(ov) => ov.read_to_string(&path).ok()?,
            None => read_regular_to_string_capped(&path)?,
        };
        let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let mut m: Self = serde_json::from_str(clean).ok()?;
        m.dir = dir.to_path_buf();
        Some(m)
    }

    fn bundled(&self, name: &str) -> bool {
        match &self.bundled_dependencies {
            Some(serde_json::Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(name)),
            _ => false,
        }
    }

    /// What this manifest declares, with the position of each entry in the file.
    /// With `peers`, installed package metadata (`peerDependencies`, `bin`, `installed`) and
    /// `package.json` `scripts` are also populated (reading `node_modules` without a workspace or
    /// cross-manifest cache; prefer [`crate::Resolver::declared_manifest`] when a resolver is
    /// available).
    pub fn declared(&self, root: &Path, peers: bool) -> DeclaredManifest {
        self.declared_inner(root, peers, false, None, None, None).0
    }

    /// Like [`Manifest::declared`], also using `workspace`, `cache`, and optional pre-resolved
    /// installed-package metadata, and optionally returning the parsed `package.json` JSON value
    /// when `need_doc` is true.
    pub(crate) fn declared_inner(
        &self,
        root: &Path,
        peers: bool,
        need_doc: bool,
        workspace: Option<&crate::Workspace>,
        cache: Option<&ManifestCache>,
        preloaded: Option<&PreloadedInstalled>,
    ) -> (DeclaredManifest, Option<serde_json::Value>) {
        let path = self.dir.join("package.json");
        let text = match cache.and_then(|c| c.overlay()) {
            Some(ov) => ov.read_to_string(&path).unwrap_or_default(),
            None => read_regular_to_string_capped(&path).unwrap_or_default(),
        };
        self.declared_from_text(&text, root, peers, need_doc, workspace, cache, preloaded)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn declared_from_text(
        &self,
        text: &str,
        root: &Path,
        peers: bool,
        need_doc: bool,
        workspace: Option<&crate::Workspace>,
        cache: Option<&ManifestCache>,
        preloaded: Option<&PreloadedInstalled>,
    ) -> (DeclaredManifest, Option<serde_json::Value>) {
        let path = self.dir.join("package.json");
        let scanned = scan_dependency_members(text);
        let mut deps: Vec<DeclaredDep> = if scanned.is_empty() {
            vec![]
        } else {
            let lines = LineIndex::new(text);
            scanned
                .into_iter()
                .map(|(section, name, start, end)| {
                    let mut info = if peers {
                        if let Some(pre) = preloaded {
                            pre.get(&self.dir, &name, root, workspace)
                        } else {
                            installed_package_info(&self.dir, &name, root, workspace, cache)
                        }
                    } else {
                        InstalledMeta::default()
                    };
                    // For uninstalled `npm:` aliases (direct or via `catalog:`), credit the
                    // target package's unscoped name as a fallback binary so `unused-packages`
                    // and `--fix` do not delete aliased script tools.
                    if peers
                        && !info.found
                        && let Some(spec) = dep_member_string_value(&text[start..end])
                        && let Some(target_pkg) = resolve_npm_alias_target(&name, &spec, workspace)
                    {
                        let unscoped = target_pkg.rsplit('/').next().unwrap_or(target_pkg);
                        if !unscoped.is_empty() && !info.bins.iter().any(|b| b == unscoped) {
                            info.bins.push(unscoped.to_string());
                        }
                    }
                    DeclaredDep {
                        peers: info.peers,
                        bins: info.bins,
                        installed: info.found,
                        loc: lines.loc(start as u32),
                        range: (start as u32, end as u32),
                        section,
                        name,
                    }
                })
                .collect()
        };
        deps.sort_by_key(|d| d.range.0);
        let mut declared: Vec<String> = deps.iter().map(|d| d.name.clone()).collect();
        declared.sort();
        declared.dedup();

        let json_text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let (entry_files, browser_entries, has_ts_runtime_entry, mut script_uses, extra_pkgs, doc) =
            if need_doc {
                let doc = serde_json::from_str::<serde_json::Value>(json_text).ok();
                let (entry_files, browser_entries, has_ts_runtime_entry) = doc
                    .as_ref()
                    .map(manifest_entries_from_doc)
                    .unwrap_or_default();
                let extra_pkgs = if peers {
                    doc.as_ref()
                        .map(install_override_packages_from_doc)
                        .unwrap_or_default()
                } else {
                    vec![]
                };
                let script_uses = if peers {
                    doc.as_ref()
                        .map(scripts_from_doc)
                        .map(|s| crate::scripts::extract_script_uses(&s))
                        .unwrap_or_default()
                } else {
                    Default::default()
                };
                (
                    entry_files,
                    browser_entries,
                    has_ts_runtime_entry,
                    script_uses,
                    extra_pkgs,
                    doc,
                )
            } else if peers {
                let extras = serde_json::from_str::<PkgExtras>(json_text).unwrap_or_default();
                let (entry_files, browser_entries, has_ts_runtime_entry, extra_pkgs) =
                    extras.into_entries_and_packages();
                let script_uses = {
                    let pkg_scripts =
                        serde_json::from_str::<PkgScripts>(json_text).unwrap_or_default();
                    let mut scripts = pkg_scripts.scripts.0;
                    append_wireit_commands(&mut scripts, pkg_scripts.wireit.as_ref());
                    if scripts.is_empty() {
                        Default::default()
                    } else {
                        crate::scripts::extract_script_uses(&scripts)
                    }
                };
                (
                    entry_files,
                    browser_entries,
                    has_ts_runtime_entry,
                    script_uses,
                    extra_pkgs,
                    None,
                )
            } else {
                let entries = serde_json::from_str::<PkgEntries>(json_text).unwrap_or_default();
                let (entry_files, browser_entries, has_ts_runtime_entry) = entries.into_entries();
                (
                    entry_files,
                    browser_entries,
                    has_ts_runtime_entry,
                    Default::default(),
                    vec![],
                    None,
                )
            };
        if peers {
            if !extra_pkgs.is_empty() {
                script_uses.packages.extend(extra_pkgs);
            }
            // Credit `bundledDependencies` / `bundleDependencies` so `unused-packages` and `--fix`
            // never remove bundled runtime packages.
            match &self.bundled_dependencies {
                Some(serde_json::Value::Array(arr)) => {
                    for v in arr {
                        if let Some(s) = v.as_str()
                            && let Some(pkg) = oxcruise_core::bare_package_name(s)
                        {
                            script_uses.packages.push(pkg);
                        }
                    }
                }
                Some(serde_json::Value::Bool(true)) => {
                    script_uses
                        .packages
                        .extend(self.dependencies.iter().map(str::to_string));
                }
                _ => {}
            }
            // Root manifest also credits packages named in `pnpm-workspace.yaml`
            // `overrides:` and `patchedDependencies:`.
            if let Some(ws) = workspace
                && !ws.install_packages.is_empty()
                && crate::plain(&self.dir).as_ref() == crate::plain(root).as_ref()
            {
                script_uses
                    .packages
                    .extend(ws.install_packages.iter().cloned());
            }
            if script_uses.packages.len() > 1 {
                script_uses.packages.sort();
                script_uses.packages.dedup();
            }
        }

        let (out_dir, root_dir) = if entry_files.is_empty() && browser_entries.is_empty() {
            (None, None)
        } else {
            let boundary = if self.dir.starts_with(root) {
                root
            } else if root.starts_with(&self.dir) {
                &self.dir
            } else {
                root
            };
            tsconfig_dirs(&self.dir, boundary, cache)
        };

        let manifest = DeclaredManifest {
            rel_path: crate::relative_to(root, &path),
            rel_dir: crate::relative_to(root, &self.dir),
            name: self.name.clone(),
            deps,
            declared,
            entry_files,
            browser_entries,
            has_ts_runtime_entry,
            out_dir,
            root_dir,
            script_bins: script_uses.bins,
            script_packages: script_uses.packages,
            tool_configs: vec![],
        };
        (manifest, doc)
    }

    /// Every dependency name declared in any dependency section of this manifest.
    pub fn dep_names(&self) -> impl Iterator<Item = &str> {
        self.dependencies
            .iter()
            .chain(self.dev_dependencies.iter())
            .chain(self.peer_dependencies.iter())
            .chain(self.optional_dependencies.iter())
    }

    /// The `npm*` kinds that `name` is declared under. Empty if undeclared.
    /// Declared under several sections yields several kinds.
    pub fn sections_for(&self, name: &str) -> DepKinds {
        let mut k = DepKinds::empty();
        if self.dependencies.contains(name) {
            k |= DepKinds::NPM;
        }
        if self.dev_dependencies.contains(name) {
            k |= DepKinds::NPM_DEV;
        }
        if self.peer_dependencies.contains(name) {
            k |= DepKinds::NPM_PEER;
        }
        if self.optional_dependencies.contains(name) {
            k |= DepKinds::NPM_OPTIONAL;
        }
        if self.bundled(name) {
            k |= DepKinds::NPM_BUNDLED;
        }
        k
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InstalledMeta {
    pub(crate) peers: Vec<String>,
    pub(crate) bins: Vec<String>,
    pub(crate) found: bool,
}

/// Pre-resolved installed package metadata keyed by `package.json` path, built in parallel
/// without hot-path lock contention for batch manifest attachment.
#[derive(Default)]
pub struct PreloadedInstalled {
    by_pkg_json: FxHashMap<PathBuf, Option<InstalledMeta>>,
}

impl PreloadedInstalled {
    /// Collect all unique candidate `package.json` paths for `(manifest_dir, dep_name)` pairs
    /// (workspace packages + existing ancestor `node_modules` directories up to `root`).
    pub fn candidate_paths(
        requests: &[(&Path, &str)],
        root: &Path,
        workspace: &crate::Workspace,
    ) -> Vec<(PathBuf, String)> {
        let plain_root = crate::plain(root);
        let mut existing_nm: FxHashMap<&Path, bool> = FxHashMap::default();
        let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
        let mut out = vec![];

        for &(dir, name) in requests {
            if let Some(idx) = workspace.by_name(name) {
                let pkg_json = workspace.packages[idx].dir.join("package.json");
                if seen.insert(pkg_json.clone()) {
                    out.push((pkg_json, name.to_string()));
                }
                continue;
            }
            if !is_safe_package_name(name) {
                continue;
            }
            let under_root = dir.starts_with(plain_root.as_ref());
            for ancestor in dir.ancestors() {
                let has_nm = *existing_nm
                    .entry(ancestor)
                    .or_insert_with(|| ancestor.join("node_modules").is_dir());
                if has_nm {
                    let pkg_json = ancestor
                        .join("node_modules")
                        .join(name)
                        .join("package.json");
                    if seen.insert(pkg_json.clone()) {
                        out.push((pkg_json, name.to_string()));
                    }
                }
                if !under_root || ancestor == plain_root.as_ref() {
                    break;
                }
            }
        }
        out
    }

    /// Read and parse a single candidate `package.json` (lock-free, suitable for rayon).
    pub fn read_candidate(
        pkg_json: PathBuf,
        name: &str,
        overlay: Option<&crate::OverlayFs>,
    ) -> (PathBuf, Option<InstalledMeta>) {
        let text = match overlay {
            Some(ov) => ov.read_to_string(&pkg_json).ok(),
            None => read_regular_to_string_capped(&pkg_json),
        };
        let meta = text.map(|t| parse_installed_meta(&t, name));
        (pkg_json, meta)
    }

    pub fn from_entries(entries: Vec<(PathBuf, Option<InstalledMeta>)>) -> Self {
        Self {
            by_pkg_json: entries.into_iter().collect(),
        }
    }

    fn get(
        &self,
        dir: &Path,
        name: &str,
        root: &Path,
        workspace: Option<&crate::Workspace>,
    ) -> InstalledMeta {
        if let Some(ws) = workspace
            && let Some(idx) = ws.by_name(name)
        {
            let pkg_json = ws.packages[idx].dir.join("package.json");
            if let Some(Some(meta)) = self.by_pkg_json.get(&pkg_json) {
                return meta.clone();
            }
        }
        if !is_safe_package_name(name) {
            return InstalledMeta::default();
        }
        let plain_root = crate::plain(root);
        let under_root = dir.starts_with(plain_root.as_ref());
        for ancestor in dir.ancestors() {
            let pkg_json = ancestor
                .join("node_modules")
                .join(name)
                .join("package.json");
            if let Some(Some(meta)) = self.by_pkg_json.get(&pkg_json) {
                return meta.clone();
            }
            if !under_root || ancestor == plain_root.as_ref() {
                break;
            }
        }
        InstalledMeta::default()
    }
}

type TsconfigDirs = (Option<PathBuf>, Option<PathBuf>);

/// `package.json` files by directory, shared by all worker threads.
///
/// Hot lookups (`at` and `nearest`) check a per-thread cache first to avoid `RwLock` atomic
/// contention across rayon workers.
pub(crate) struct ManifestCache {
    id: u64,
    overlay: Option<Arc<crate::OverlayFs>>,
    by_dir: RwLock<FxHashMap<PathBuf, Option<Arc<Manifest>>>>,
    /// `nearest` answers, so a repeated lookup is one read lock instead of one per ancestor.
    nearest: RwLock<FxHashMap<PathBuf, Option<Arc<Manifest>>>>,
    /// Installed package metadata (`peerDependencies` + `bin`) keyed by resolved `package.json`.
    /// `None` negative-caches missing files so repeated ancestor walks do not re-stat them.
    installed: RwLock<FxHashMap<PathBuf, Option<Arc<InstalledMeta>>>>,
    /// Memoized `(outDir, rootDir)` for normalized `tsconfig*.json` paths.
    tsconfigs: RwLock<FxHashMap<PathBuf, TsconfigDirs>>,
    /// Lightweight `deprecated` flag per `node_modules` package directory.
    deprecated: RwLock<FxHashMap<PathBuf, bool>>,
}

static NEXT_MANIFEST_CACHE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Default)]
struct LocalManifestCache {
    cache_id: u64,
    by_dir: FxHashMap<PathBuf, Option<Arc<Manifest>>>,
    nearest: FxHashMap<PathBuf, Option<Arc<Manifest>>>,
    deprecated: FxHashMap<PathBuf, bool>,
}

impl LocalManifestCache {
    fn sync(&mut self, id: u64) {
        if self.cache_id != id {
            self.cache_id = id;
            self.by_dir.clear();
            self.nearest.clear();
            self.deprecated.clear();
        }
    }
}

thread_local! {
    static LOCAL_MANIFESTS: std::cell::RefCell<LocalManifestCache> =
        std::cell::RefCell::new(LocalManifestCache::default());
}

impl Default for ManifestCache {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ManifestCache {
    pub(crate) fn new(overlay: Option<Arc<crate::OverlayFs>>) -> Self {
        Self {
            id: NEXT_MANIFEST_CACHE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            overlay,
            by_dir: RwLock::default(),
            nearest: RwLock::default(),
            installed: RwLock::default(),
            tsconfigs: RwLock::default(),
            deprecated: RwLock::default(),
        }
    }

    pub(crate) fn overlay(&self) -> Option<&crate::OverlayFs> {
        self.overlay.as_deref()
    }
    /// Whether `dir/package.json` carries a truthy `"deprecated"` field, pre-filtered via byte scan.
    pub(crate) fn is_deprecated(&self, dir: &Path) -> bool {
        let hit = LOCAL_MANIFESTS.with(|cell| {
            let mut local = cell.borrow_mut();
            local.sync(self.id);
            local.deprecated.get(dir).copied()
        });
        if let Some(v) = hit {
            return v;
        }
        let shared = self.deprecated.read().expect("poisoned").get(dir).copied();
        let val = match shared {
            Some(v) => v,
            None => {
                #[derive(Deserialize)]
                struct DepOnly {
                    #[serde(default)]
                    deprecated: Option<serde_json::Value>,
                }
                let found =
                    read_regular_bytes_capped(&dir.join("package.json")).is_some_and(|bytes| {
                        memchr::memmem::find(&bytes, b"\"deprecated\"").is_some()
                            && serde_json::from_slice::<DepOnly>(&bytes)
                                .ok()
                                .is_some_and(|d| {
                                    d.deprecated
                                        .as_ref()
                                        .is_some_and(|v| !v.is_null() && *v != false)
                                })
                    });
                self.deprecated
                    .write()
                    .expect("poisoned")
                    .insert(dir.to_path_buf(), found);
                found
            }
        };
        LOCAL_MANIFESTS.with(|cell| {
            let mut local = cell.borrow_mut();
            local.sync(self.id);
            local.deprecated.insert(dir.to_path_buf(), val);
        });
        val
    }
    /// Seed a manifest already read (e.g. during workspace discovery) so it is not re-read.
    pub(crate) fn seed(&self, manifest: Manifest) {
        let dir = manifest.dir.clone();
        self.by_dir
            .write()
            .expect("poisoned")
            .insert(dir, Some(Arc::new(manifest)));
    }

    /// Manifest in `dir` itself (cached).
    pub(crate) fn at(&self, dir: &Path) -> Option<Arc<Manifest>> {
        let hit = LOCAL_MANIFESTS.with(|cell| {
            let mut local = cell.borrow_mut();
            local.sync(self.id);
            local.by_dir.get(dir).cloned()
        });
        if let Some(cached) = hit {
            return cached;
        }
        let loaded = if let Some(hit) = self.by_dir.read().expect("poisoned").get(dir) {
            hit.clone()
        } else {
            let loaded = Manifest::read_with_overlay(dir, self.overlay.as_deref()).map(Arc::new);
            self.by_dir
                .write()
                .expect("poisoned")
                .insert(dir.to_path_buf(), loaded.clone());
            loaded
        };
        LOCAL_MANIFESTS.with(|cell| {
            let mut local = cell.borrow_mut();
            local.sync(self.id);
            local.by_dir.insert(dir.to_path_buf(), loaded.clone());
        });
        loaded
    }

    /// Nearest manifest in `dir` or an ancestor.
    pub(crate) fn nearest(&self, dir: &Path) -> Option<Arc<Manifest>> {
        let hit = LOCAL_MANIFESTS.with(|cell| {
            let mut local = cell.borrow_mut();
            local.sync(self.id);
            local.nearest.get(dir).cloned()
        });
        if let Some(cached) = hit {
            return cached;
        }
        let found = if let Some(hit) = self.nearest.read().expect("poisoned").get(dir) {
            hit.clone()
        } else {
            let mut visited = vec![];
            let mut found = None;
            for d in dir.ancestors() {
                visited.push(d);
                found = self.at(d);
                if found.is_some() {
                    break;
                }
            }
            let mut memo = self.nearest.write().expect("poisoned");
            for d in visited {
                memo.insert(d.to_path_buf(), found.clone());
            }
            found
        };
        LOCAL_MANIFESTS.with(|cell| {
            let mut local = cell.borrow_mut();
            local.sync(self.id);
            local.nearest.insert(dir.to_path_buf(), found.clone());
        });
        found
    }
}

/// Collects all string leaves from a JSON value without building a `serde_json::Value` tree.
#[derive(Default)]
struct EntryStrings(Vec<String>);

impl<'de> Deserialize<'de> for EntryStrings {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = EntryStrings;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string, array, or object of entry paths")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(EntryStrings(vec![v.to_string()]))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(EntryStrings(vec![v]))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = vec![];
                while let Some(part) = seq.next_element::<EntryStrings>()? {
                    out.extend(part.0);
                }
                Ok(EntryStrings(out))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = vec![];
                while let Some((_, part)) =
                    map.next_entry::<serde::de::IgnoredAny, EntryStrings>()?
                {
                    out.extend(part.0);
                }
                Ok(EntryStrings(out))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(EntryStrings::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(EntryStrings::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(EntryStrings::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(EntryStrings::default())
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(EntryStrings::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(EntryStrings::default())
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// Deserializes `package.json`'s `"browser"` field, preserving the distinction between a scalar
/// public entry path (`"browser": "dist/browser.js"`) and a replacement map
/// (`"browser": { "./a.js": "./b.js", "fs": "stream-browserify" }`).
#[derive(Default)]
struct BrowserField {
    scalar_entry: Option<String>,
    map_entries: Vec<String>,
    packages: Vec<String>,
}

impl<'de> Deserialize<'de> for BrowserField {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = BrowserField;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string or browser replacement map")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BrowserField {
                    scalar_entry: Some(v.to_string()),
                    map_entries: vec![],
                    packages: vec![],
                })
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(BrowserField {
                    scalar_entry: Some(v),
                    map_entries: vec![],
                    packages: vec![],
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut map_entries = vec![];
                let mut packages = vec![];
                while let Some((_, val)) =
                    map.next_entry::<serde::de::IgnoredAny, StringOrIgnore>()?
                {
                    if let Some(s) = val.0 {
                        if s.starts_with(['.', '/']) {
                            map_entries.push(s);
                        } else if let Some(pkg) = oxcruise_core::bare_package_name(&s) {
                            packages.push(pkg);
                        }
                    }
                }
                Ok(BrowserField {
                    scalar_entry: None,
                    map_entries,
                    packages,
                })
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(BrowserField::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(BrowserField::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(BrowserField::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(BrowserField::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(BrowserField::default())
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(BrowserField::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(BrowserField::default())
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// Deserializes `package.json`'s `"exports"` field without building a `serde_json::Value` tree,
/// collecting all entry string leaves while ignoring `"types"` condition branches when computing
/// `has_ts_runtime` (matching [`manifest_entries_from_doc`]).
#[derive(Default)]
struct ExportsField {
    entries: Vec<String>,
    has_ts_runtime: bool,
}

impl<'de> Deserialize<'de> for ExportsField {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ExportsField;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string, array, or object of export paths")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(ExportsField {
                    has_ts_runtime: is_ts_runtime_path(v),
                    entries: vec![v.to_string()],
                })
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(ExportsField {
                    has_ts_runtime: is_ts_runtime_path(&v),
                    entries: vec![v],
                })
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = ExportsField::default();
                while let Some(part) = seq.next_element::<ExportsField>()? {
                    out.has_ts_runtime |= part.has_ts_runtime;
                    out.entries.extend(part.entries);
                }
                Ok(out)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = ExportsField::default();
                while let Some((key, part)) = map.next_entry::<String, ExportsField>()? {
                    if key != "types" {
                        out.has_ts_runtime |= part.has_ts_runtime;
                    }
                    out.entries.extend(part.entries);
                }
                Ok(out)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ExportsField::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ExportsField::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ExportsField::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ExportsField::default())
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ExportsField::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ExportsField::default())
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[derive(Default, Deserialize)]
struct PkgEntries {
    #[serde(default)]
    main: EntryStrings,
    #[serde(default)]
    module: EntryStrings,
    #[serde(default)]
    browser: BrowserField,
    #[serde(default)]
    types: EntryStrings,
    #[serde(default)]
    typings: EntryStrings,
    #[serde(default)]
    source: EntryStrings,
    #[serde(default)]
    bin: EntryStrings,
    #[serde(default)]
    exports: ExportsField,
}

fn normalize_manifest_entries(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = raw
        .into_iter()
        .filter(|s| !s.is_empty() && !s.contains("://") && !s.starts_with("../"))
        .map(|s| s.trim_start_matches("./").to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn is_ts_runtime_path(p: &str) -> bool {
    !p.ends_with(".d.ts")
        && !p.ends_with(".d.mts")
        && !p.ends_with(".d.cts")
        && (p.ends_with(".ts") || p.ends_with(".tsx") || p.ends_with(".mts") || p.ends_with(".cts"))
}

impl PkgEntries {
    fn into_entries(self) -> (Vec<String>, Vec<String>, bool) {
        let has_ts_runtime_entry = self.exports.has_ts_runtime
            || self
                .main
                .0
                .iter()
                .chain(self.module.0.iter())
                .chain(self.browser.scalar_entry.iter())
                .any(|p| is_ts_runtime_path(p));
        let entry_files = normalize_manifest_entries(
            self.main
                .0
                .into_iter()
                .chain(self.module.0)
                .chain(self.browser.scalar_entry)
                .chain(self.types.0)
                .chain(self.typings.0)
                .chain(self.source.0)
                .chain(self.bin.0)
                .chain(self.exports.entries),
        );
        let browser_entries = normalize_manifest_entries(self.browser.map_entries);
        (entry_files, browser_entries, has_ts_runtime_entry)
    }
}

#[derive(Default, Deserialize)]
struct PkgExtras {
    #[serde(flatten)]
    entries: PkgEntries,
    #[serde(default)]
    overrides: Option<serde_json::Value>,
    #[serde(default)]
    resolutions: Option<serde_json::Value>,
    #[serde(default)]
    pnpm: Option<serde_json::Value>,
}

impl PkgExtras {
    fn into_entries_and_packages(mut self) -> (Vec<String>, Vec<String>, bool, Vec<String>) {
        let mut pkgs = std::mem::take(&mut self.entries.browser.packages);
        if let Some(ref ov) = self.overrides {
            collect_override_packages(ov, &mut pkgs);
        }
        if let Some(ref res) = self.resolutions {
            collect_override_packages(res, &mut pkgs);
        }
        if let Some(ref pnpm) = self.pnpm {
            if let Some(ov) = pnpm.get("overrides") {
                collect_override_packages(ov, &mut pkgs);
            }
            if let Some(patched) = pnpm.get("patchedDependencies") {
                collect_override_packages(patched, &mut pkgs);
            }
        }
        let (entry_files, browser_entries, has_ts_runtime_entry) = self.entries.into_entries();
        pkgs.sort();
        pkgs.dedup();
        (entry_files, browser_entries, has_ts_runtime_entry, pkgs)
    }
}

/// Return the final `>`-separated segment of a pnpm/npm/yarn override selector without
/// splitting on `>` / `>=` semver comparators inside a `@version` suffix (e.g. `foo@>=1`,
/// `**/foo@>=1`, `parent@>=1>child@>=2`).
fn last_override_chain_segment(key: &str) -> &str {
    let bytes = key.as_bytes();
    let mut last_sep: Option<usize> = None;
    let mut at_comp_start = true;
    let mut in_scope = false;
    let mut in_version = false;
    let mut ver_start = 0usize;
    let mut ver_has_colon = false;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'>' => {
                let is_comparator = in_version && {
                    let next = bytes.get(i + 1).copied();
                    let prev_non_ws = bytes[ver_start.saturating_sub(1)..i]
                        .iter()
                        .rev()
                        .find(|c| !c.is_ascii_whitespace())
                        .copied();
                    let prev_is_ws = i > 0 && bytes[i - 1].is_ascii_whitespace();
                    let next_non_ws = bytes[i + 1..]
                        .iter()
                        .find(|c| !c.is_ascii_whitespace())
                        .copied();
                    next == Some(b'=')
                        || matches!(prev_non_ws, Some(b'@' | b'|'))
                        || (prev_is_ws && next_non_ws.is_some_and(|c| c.is_ascii_digit()))
                };
                if !is_comparator {
                    last_sep = Some(i);
                    at_comp_start = true;
                    in_scope = false;
                    in_version = false;
                    ver_has_colon = false;
                }
            }
            b'@' => {
                if at_comp_start {
                    in_scope = true;
                    at_comp_start = false;
                } else if !in_scope && !in_version {
                    in_version = true;
                    ver_start = i + 1;
                    ver_has_colon = false;
                }
            }
            b':' => {
                if in_version {
                    ver_has_colon = true;
                }
                at_comp_start = false;
            }
            b'/' => {
                if in_scope {
                    in_scope = false;
                } else if !in_version
                    || (!ver_has_colon && !bytes.get(ver_start).is_some_and(|&c| c == b'.'))
                {
                    at_comp_start = true;
                    in_version = false;
                    ver_has_colon = false;
                }
            }
            b if b.is_ascii_whitespace() => {}
            _ => {
                at_comp_start = false;
            }
        }
    }
    match last_sep {
        Some(idx) => key[idx + 1..].trim(),
        None => key,
    }
}

/// Extract package names referenced by `overrides`, `resolutions`, `pnpm.overrides`, or
/// `pnpm.patchedDependencies` (keys like `pkg@1.0.0`, `pkg@>=1`, `a>b@^2`, `**/c`, `**/a/b@1`,
/// `@scope/a/b@1`, `@scope/pkg@1.2.3`, and `$dep` self-reference values).
pub(crate) fn extract_override_key_package(key: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() || key == "." || key.starts_with('$') {
        return None;
    }
    // pnpm uses `>` chains (`parent>child@1`); yarn uses `/` chains (`**/child@1`, `a/b@1`,
    // `@scope/parent/child@1`). Split `>` outside `@version` ranges, then parse each `/`-separated
    // selector component while preserving `@scope/name` pairs and return the final package.
    let segment = last_override_chain_segment(key);
    let mut last_pkg: Option<String> = None;
    let mut parts = segment.split('/');
    while let Some(raw_part) = parts.next() {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        if part == "*" || part == "**" {
            last_pkg = None;
            continue;
        }
        if let Some(scope) = part.strip_prefix('@') {
            let after_scope = parts.next()?.trim();
            let (pkg, ver) = match after_scope.split_once('@') {
                Some((p, v)) => (p, Some(v)),
                None => (after_scope, None),
            };
            if scope.is_empty() || pkg.is_empty() {
                return None;
            }
            last_pkg = Some(format!("@{scope}/{pkg}"));
            if ver.is_some_and(|v| v.contains(':') || v.starts_with('.')) {
                break;
            }
        } else {
            let (pkg, ver) = match part.split_once('@') {
                Some((p, v)) => (p, Some(v)),
                None => (part, None),
            };
            if pkg.is_empty() || pkg == "*" || pkg == "**" {
                last_pkg = None;
            } else {
                last_pkg = Some(pkg.to_string());
            }
            if ver.is_some_and(|v| v.contains(':') || v.starts_with('.')) {
                break;
            }
        }
    }
    last_pkg.and_then(|name| oxcruise_core::bare_package_name(&name))
}

fn collect_override_packages(val: &serde_json::Value, out: &mut Vec<String>) {
    let Some(map) = val.as_object() else {
        return;
    };
    for (k, v) in map {
        if let Some(pkg) = extract_override_key_package(k) {
            out.push(pkg);
        }
        match v {
            serde_json::Value::String(s) => {
                if let Some(dep_ref) = s.strip_prefix('$')
                    && let Some(pkg) = oxcruise_core::bare_package_name(dep_ref)
                {
                    out.push(pkg);
                }
            }
            serde_json::Value::Object(_) => collect_override_packages(v, out),
            _ => {}
        }
    }
}

fn install_override_packages_from_doc(doc: &serde_json::Value) -> Vec<String> {
    let mut pkgs = Vec::new();
    if let Some(serde_json::Value::Object(map)) = doc.get("browser") {
        for v in map.values() {
            if let Some(s) = v.as_str()
                && !s.starts_with(['.', '/'])
                && let Some(pkg) = oxcruise_core::bare_package_name(s)
            {
                pkgs.push(pkg);
            }
        }
    }
    for key in ["overrides", "resolutions"] {
        if let Some(v) = doc.get(key) {
            collect_override_packages(v, &mut pkgs);
        }
    }
    if let Some(pnpm) = doc.get("pnpm") {
        if let Some(ov) = pnpm.get("overrides") {
            collect_override_packages(ov, &mut pkgs);
        }
        if let Some(patched) = pnpm.get("patchedDependencies") {
            collect_override_packages(patched, &mut pkgs);
        }
    }
    pkgs.sort();
    pkgs.dedup();
    pkgs
}

#[derive(Default)]
struct ScriptsMap(Vec<(String, String)>);

impl<'de> Deserialize<'de> for ScriptsMap {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ScriptsMap;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a scripts object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = vec![];
                while let Some((k, v)) = map.next_entry::<String, Option<StringOrIgnore>>()? {
                    if let Some(StringOrIgnore(Some(s))) = v {
                        out.push((k, s));
                    }
                }
                Ok(ScriptsMap(out))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ScriptsMap::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ScriptsMap::default())
            }
        }
        d.deserialize_any(Visitor)
    }
}

struct StringOrIgnore(Option<String>);

impl<'de> Deserialize<'de> for StringOrIgnore {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StringOrIgnore;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string or ignored JSON value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(Some(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(Some(v)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StringOrIgnore(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(StringOrIgnore(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(StringOrIgnore(None))
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[derive(Default, Deserialize)]
struct PkgScripts {
    #[serde(default)]
    scripts: ScriptsMap,
    #[serde(default)]
    wireit: Option<serde_json::Value>,
}

/// The files a package.json publishes (`main`, `module`, scalar `browser`, `types`, `bin`,
/// `exports`) separated from local replacement targets in an object `"browser"` map.
fn manifest_entries_from_doc(doc: &serde_json::Value) -> (Vec<String>, Vec<String>, bool) {
    fn collect(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(a) => a.iter().for_each(|v| collect(v, out)),
            serde_json::Value::Object(o) => o.values().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    fn has_ts_runtime_export(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::String(s) => is_ts_runtime_path(s),
            serde_json::Value::Array(a) => a.iter().any(has_ts_runtime_export),
            serde_json::Value::Object(o) => o
                .iter()
                .any(|(k, val)| k != "types" && has_ts_runtime_export(val)),
            _ => false,
        }
    }
    let mut raw = vec![];
    let mut raw_browser = vec![];
    let mut has_ts_runtime_entry = false;
    for key in [
        "main", "module", "types", "typings", "source", "bin", "exports",
    ] {
        if let Some(v) = doc.get(key) {
            if matches!(key, "main" | "module" | "exports") && has_ts_runtime_export(v) {
                has_ts_runtime_entry = true;
            }
            collect(v, &mut raw);
        }
    }
    if let Some(browser) = doc.get("browser") {
        match browser {
            serde_json::Value::String(s) => {
                if is_ts_runtime_path(s) {
                    has_ts_runtime_entry = true;
                }
                raw.push(s.clone());
            }
            serde_json::Value::Object(o) => {
                for v in o.values() {
                    if let Some(s) = v.as_str()
                        && s.starts_with(['.', '/'])
                    {
                        raw_browser.push(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    (
        normalize_manifest_entries(raw),
        normalize_manifest_entries(raw_browser),
        has_ts_runtime_entry,
    )
}

fn scripts_from_doc(doc: &serde_json::Value) -> Vec<(String, String)> {
    let Some(obj) = doc.get("scripts").and_then(|v| v.as_object()) else {
        return vec![];
    };
    let mut scripts: Vec<(String, String)> = obj
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    append_wireit_commands(&mut scripts, doc.get("wireit"));
    scripts
}

/// For every `scripts.<name>` that invokes `wireit`, append the shell command declared in
/// `wireit.<name>.command` so binaries and preloaded packages run by Wireit are credited.
fn append_wireit_commands(scripts: &mut Vec<(String, String)>, wireit: Option<&serde_json::Value>) {
    let Some(wireit_map) = wireit.and_then(|v| v.as_object()) else {
        return;
    };
    let mut extra: Vec<(String, String)> = Vec::new();
    for (name, body) in scripts.iter() {
        if !script_invokes_wireit(body, scripts) {
            continue;
        }
        if let Some(cmd) = wireit_map
            .get(name)
            .and_then(|entry| entry.get("command"))
            .and_then(|c| c.as_str())
            && !cmd.trim().is_empty()
        {
            extra.push((format!("wireit:{name}"), cmd.to_string()));
        }
    }
    scripts.extend(extra);
}

fn script_invokes_wireit(body: &str, scripts: &[(String, String)]) -> bool {
    if !body.contains("wireit") {
        return false;
    }
    let single = [(String::new(), body.to_string())];
    let own = scripts.iter().map(|(k, _)| k.as_str());
    let uses = crate::scripts::extract_script_uses_with_own_scripts(&single, own);
    uses.bins.iter().any(|b| b == "wireit") || uses.packages.iter().any(|p| p == "wireit")
}

/// Validate that a dependency key from `package.json` is a safe unscoped (`pkg`) or scoped
/// (`@scope/pkg`) package name that cannot escape `node_modules` via absolute paths or `..`.
fn is_safe_package_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['\\', '\0']) {
        return false;
    }
    if let Some(rest) = name.strip_prefix('@') {
        let Some((scope, pkg)) = rest.split_once('/') else {
            return false;
        };
        !scope.is_empty()
            && !pkg.is_empty()
            && !pkg.contains('/')
            && !matches!(scope, "." | "..")
            && !matches!(pkg, "." | "..")
    } else {
        !name.contains('/') && !matches!(name, "." | "..")
    }
}

/// `compilerOptions.outDir` and `rootDir` of the tsconfig.json in `dir`, as plain paths relative
/// to `dir`. A relative `extends` (a path or a list of them) is followed within `boundary_root`;
/// `extends` that name a package or escape `boundary_root` are not.
fn tsconfig_dirs(
    dir: &Path,
    boundary_root: &Path,
    cache: Option<&ManifestCache>,
) -> (Option<String>, Option<String>) {
    let plain_boundary = normalize(boundary_root);
    let canon_boundary = std::fs::canonicalize(boundary_root).ok();
    let mut active = FxHashSet::default();
    let mut memo = FxHashMap::default();
    let ((out, root), _) = tsconfig_options(
        &dir.join("tsconfig.json"),
        0,
        &plain_boundary,
        canon_boundary.as_deref(),
        cache,
        &mut active,
        &mut memo,
    );
    let relative = |p: Option<PathBuf>| {
        let p = p?.strip_prefix(normalize(dir)).ok()?.to_path_buf();
        let parts: Vec<_> = p
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect();
        (!parts.is_empty()).then(|| parts.join("/"))
    };
    (relative(out), relative(root))
}

/// How many `extends` links are followed.
const MAX_EXTENDS_DEPTH: u8 = 8;

/// `(outDir, rootDir)` declared by `file` or the configs it extends, as normalized paths,
/// constrained to stay inside `plain_boundary` / `canon_boundary`.
fn tsconfig_options(
    file: &Path,
    depth: u8,
    plain_boundary: &Path,
    canon_boundary: Option<&Path>,
    cache: Option<&ManifestCache>,
    active: &mut FxHashSet<PathBuf>,
    memo: &mut FxHashMap<PathBuf, (Option<PathBuf>, Option<PathBuf>)>,
) -> ((Option<PathBuf>, Option<PathBuf>), bool) {
    let key = normalize(file);
    if !key.starts_with(plain_boundary) {
        return ((None, None), false);
    }
    if active.contains(&key) {
        return ((None, None), true);
    }
    if let Some(hit) = memo.get(&key) {
        return (hit.clone(), false);
    }
    if let Some(cache) = cache
        && let Some(hit) = cache.tsconfigs.read().expect("poisoned").get(&key)
    {
        return (hit.clone(), false);
    }
    let overlay = cache.and_then(|c| c.overlay());
    let text_res = if let Some(ov) = overlay
        && let Some(res) = ov.read_str(&key)
    {
        res.ok().map(str::to_string)
    } else {
        match std::fs::canonicalize(&key) {
            Ok(canon) if canon_boundary.is_some_and(|b| canon.starts_with(b)) => {
                if let Some(ov) = overlay
                    && let Some(res) = ov.read_str(&canon)
                {
                    res.ok().map(str::to_string)
                } else {
                    read_regular_to_string_capped(&canon)
                }
            }
            _ => None,
        }
    };
    let Some(text) = text_res else {
        if let Some(cache) = cache {
            cache
                .tsconfigs
                .write()
                .expect("poisoned")
                .insert(key.clone(), (None, None));
        }
        memo.insert(key, (None, None));
        return ((None, None), false);
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&text)) else {
        if let Some(cache) = cache {
            cache
                .tsconfigs
                .write()
                .expect("poisoned")
                .insert(key.clone(), (None, None));
        }
        memo.insert(key, (None, None));
        return ((None, None), false);
    };
    active.insert(key.clone());
    let base = key.parent().unwrap_or(Path::new(""));
    let (mut out_dir, mut root_dir) = (None, None);
    let mut hit_cycle = false;
    // the child wins over what it extends, and a later entry over an earlier one
    if depth < MAX_EXTENDS_DEPTH {
        let extends: Vec<&str> = match doc.get("extends") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => vec![],
        };
        for spec in extends {
            let Some(path) = extended_config(base, spec, plain_boundary, overlay) else {
                continue;
            };
            let ((o, r), cyc) = tsconfig_options(
                &path,
                depth + 1,
                plain_boundary,
                canon_boundary,
                cache,
                active,
                memo,
            );
            hit_cycle |= cyc;
            out_dir = o.or(out_dir);
            root_dir = r.or(root_dir);
        }
    }
    active.remove(&key);
    let own = |key: &str| {
        let v = doc.get("compilerOptions")?.get(key)?.as_str()?;
        Some(normalize(&base.join(v)))
    };
    let result = (own("outDir").or(out_dir), own("rootDir").or(root_dir));
    if !hit_cycle {
        if let Some(cache) = cache {
            cache
                .tsconfigs
                .write()
                .expect("poisoned")
                .insert(key.clone(), result.clone());
        }
        memo.insert(key, result.clone());
    }
    (result, hit_cycle)
}

/// The file a relative `extends` of a config in `base` names within `plain_boundary`; `None` for
/// package names, absolute paths, or paths escaping `plain_boundary`.
fn extended_config(
    base: &Path,
    spec: &str,
    plain_boundary: &Path,
    overlay: Option<&crate::OverlayFs>,
) -> Option<PathBuf> {
    if !spec.starts_with('.') || Path::new(spec).is_absolute() {
        return None;
    }
    let path = normalize(&base.join(spec));
    if !path.starts_with(plain_boundary) {
        return None;
    }
    let mut candidates = vec![path.clone()];
    if !spec.ends_with(".json") {
        candidates.push(PathBuf::from(format!("{}.json", path.display())));
        candidates.push(path.join("tsconfig.json"));
    }
    candidates.into_iter().find(|c| {
        c.starts_with(plain_boundary)
            && match overlay {
                Some(ov) => ov.is_file(c),
                None => c.is_file(),
            }
    })
}

/// `path` without `.` and `..` components, without looking at the file system.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Peer dependencies and `bin` commands of the installed package `name`, checking a matching
/// workspace package first and then walking `node_modules` from `dir` up to `root`.
fn installed_package_info(
    dir: &Path,
    name: &str,
    root: &Path,
    workspace: Option<&crate::Workspace>,
    cache: Option<&ManifestCache>,
) -> InstalledMeta {
    if let Some(ws) = workspace
        && let Some(idx) = ws.by_name(name)
    {
        let pkg_json = ws.packages[idx].dir.join("package.json");
        if let Some(meta) = read_installed_meta(&pkg_json, name, cache) {
            return (*meta).clone();
        }
    }
    if !is_safe_package_name(name) {
        return InstalledMeta::default();
    }
    let plain_root = crate::plain(root);
    let under_root = dir.starts_with(plain_root.as_ref());
    for ancestor in dir.ancestors() {
        let pkg_json = ancestor
            .join("node_modules")
            .join(name)
            .join("package.json");
        if let Some(meta) = read_installed_meta(&pkg_json, name, cache) {
            return (*meta).clone();
        }
        if !under_root || ancestor == plain_root.as_ref() {
            break;
        }
    }
    InstalledMeta::default()
}

fn read_installed_meta(
    pkg_json: &Path,
    name: &str,
    cache: Option<&ManifestCache>,
) -> Option<Arc<InstalledMeta>> {
    if let Some(cache) = cache
        && let Some(hit) = cache.installed.read().expect("poisoned").get(pkg_json)
    {
        return hit.clone();
    }
    let text = match cache.and_then(|c| c.overlay()) {
        Some(ov) => ov.read_to_string(pkg_json).ok(),
        None => read_regular_to_string_capped(pkg_json),
    };
    let meta = text.map(|t| Arc::new(parse_installed_meta(&t, name)));
    if let Some(cache) = cache {
        cache
            .installed
            .write()
            .expect("poisoned")
            .insert(pkg_json.to_path_buf(), meta.clone());
    }
    meta
}

fn parse_installed_meta(text: &str, name: &str) -> InstalledMeta {
    #[derive(Deserialize, Default)]
    struct PeerDepMeta {
        #[serde(default)]
        optional: bool,
    }
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct InstalledPkg {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        peer_dependencies: DepNameSet,
        #[serde(default)]
        peer_dependencies_meta: rustc_hash::FxHashMap<String, PeerDepMeta>,
        #[serde(default)]
        bin: Option<serde_json::Value>,
    }
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let parsed = serde_json::from_str::<InstalledPkg>(clean).unwrap_or_default();
    let mut peers = parsed.peer_dependencies.into_sorted_vec();
    if !parsed.peer_dependencies_meta.is_empty() {
        let mut added = false;
        for (peer, meta) in parsed.peer_dependencies_meta {
            if meta.optional && !peer.is_empty() {
                peers.push(peer);
                added = true;
            }
        }
        if added {
            peers.sort();
            peers.dedup();
        }
    }
    let mut bins = vec![];
    match parsed.bin {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            if let Some(pkg_name) = parsed.name.as_deref() {
                let unscoped = pkg_name.rsplit('/').next().unwrap_or(pkg_name);
                if !unscoped.is_empty() {
                    bins.push(unscoped.to_string());
                }
            }
            let unscoped = name.rsplit('/').next().unwrap_or(name);
            if !unscoped.is_empty() && !bins.iter().any(|b| b == unscoped) {
                bins.push(unscoped.to_string());
            }
            bins.sort();
        }
        Some(serde_json::Value::Object(map)) => {
            for (k, v) in map {
                if !k.is_empty() && v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                    bins.push(k);
                }
            }
            bins.sort();
            bins.dedup();
        }
        _ => {}
    }
    InstalledMeta {
        peers,
        bins,
        found: true,
    }
}

/// Extract the string version value from a scanned `"name": "version"` JSON member slice.
fn dep_member_string_value(member: &str) -> Option<String> {
    let b = member.as_bytes();
    let (_, after_key) = read_string(member, 0)?;
    let mut i = skip_ws(b, after_key);
    if b.get(i) != Some(&b':') {
        return None;
    }
    i = skip_ws(b, i + 1);
    if b.get(i) != Some(&b'"') {
        return None;
    }
    read_string(member, i).map(|(v, _)| v)
}

/// Resolve an `npm:<target>[@version]` alias (directly or through `pnpm-workspace.yaml`
/// `catalog:`) to the target npm package name. Ignores Yarn's `npm:^1.0.0` version ranges.
fn resolve_npm_alias_target<'a>(
    dep_name: &str,
    spec: &'a str,
    workspace: Option<&'a crate::Workspace>,
) -> Option<&'a str> {
    let resolved = if spec.starts_with("catalog:") {
        workspace?.catalogs.resolve(dep_name, spec)?
    } else {
        spec
    };
    let rest = resolved.strip_prefix("npm:")?;
    if rest.is_empty() {
        return None;
    }
    // Yarn uses `npm:^1.0.0`, `npm:~2.0.0`, `npm:1.2.3`, `npm:*`, etc. — not an alias.
    let first = rest.as_bytes()[0];
    if first.is_ascii_digit() || matches!(first, b'^' | b'~' | b'>' | b'<' | b'=' | b'*') {
        return None;
    }
    let pkg = if let Some(after_at) = rest.strip_prefix('@') {
        let slash = after_at.find('/')?;
        let after_slash = &after_at[slash + 1..];
        let pkg_len = after_slash.find('@').unwrap_or(after_slash.len());
        if pkg_len == 0 {
            return None;
        }
        &rest[..1 + slash + 1 + pkg_len]
    } else {
        let pkg_len = rest.find('@').unwrap_or(rest.len());
        if pkg_len == 0 {
            return None;
        }
        &rest[..pkg_len]
    };
    Some(pkg)
}

/// `(section, package name, start, end)` of every `"name": "range"` member of the dependency
/// sections of a package.json, as byte offsets into `text`. Found by scanning the JSON text,
/// because a parsed document has no positions.
pub fn scan_dependency_members(text: &str) -> Vec<(DepSection, String, usize, usize)> {
    let b = text.as_bytes();
    let mut out = vec![];
    let start_pos = if text.starts_with('\u{FEFF}') { 3 } else { 0 };
    let mut i = skip_ws(b, start_pos);
    if b.get(i) != Some(&b'{') {
        return out;
    }
    i += 1;
    loop {
        i = skip_ws(b, i);
        if b.get(i) != Some(&b'"') {
            return out;
        }
        let Some((key, after_key)) = read_string(text, i) else {
            return out;
        };
        i = skip_ws(b, after_key);
        if b.get(i) != Some(&b':') {
            return out;
        }
        i = skip_ws(b, i + 1);
        let section = DepSection::ALL.into_iter().find(|s| s.as_str() == key);
        if let (Some(section), Some(b'{')) = (section, b.get(i)) {
            i += 1;
            loop {
                i = skip_ws(b, i);
                if b.get(i) != Some(&b'"') {
                    break;
                }
                let start = i;
                let Some((name, after)) = read_string(text, i) else {
                    return out;
                };
                i = skip_ws(b, after);
                if b.get(i) != Some(&b':') {
                    return out;
                }
                i = skip_value(b, skip_ws(b, i + 1));
                out.push((section, name, start, i));
                i = skip_ws(b, i);
                if b.get(i) == Some(&b',') {
                    i += 1;
                }
            }
            if b.get(i) == Some(&b'}') {
                i += 1;
            }
        } else {
            i = skip_value(b, i);
        }
        i = skip_ws(b, i);
        match b.get(i) {
            Some(b',') => i += 1,
            _ => return out,
        }
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// The string starting at the quote `i`: its unescaped value and the offset after the closing quote.
fn read_string(text: &str, i: usize) -> Option<(String, usize)> {
    let b = text.as_bytes();
    let mut j = i + 1;
    let mut has_escape = false;
    while j < b.len() {
        match b[j] {
            b'\\' => {
                has_escape = true;
                j += 2;
            }
            b'"' => {
                let value = if has_escape {
                    serde_json::from_str::<String>(&text[i..=j]).ok()?
                } else {
                    text[i + 1..j].to_string()
                };
                return Some((value, j + 1));
            }
            _ => j += 1,
        }
    }
    None
}

/// Offset after the JSON value starting at `i`.
fn skip_value(b: &[u8], mut i: usize) -> usize {
    match b.get(i) {
        Some(b'"') => {
            i += 1;
            while i < b.len() {
                match b[i] {
                    b'\\' => i += 2,
                    b'"' => return i + 1,
                    _ => i += 1,
                }
            }
            b.len()
        }
        Some(b'{' | b'[') => {
            let mut depth = 0usize;
            while i < b.len() {
                match b[i] {
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    b'"' => {
                        i = skip_value(b, i);
                        continue;
                    }
                    _ => {}
                }
                i += 1;
            }
            b.len()
        }
        _ => {
            while i < b.len() && !matches!(b[i], b',' | b'}' | b']') {
                i += 1;
            }
            i
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write `files` below a temporary directory and return it.
    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let full = d.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        d
    }

    fn dirs(d: &tempfile::TempDir, package: &str) -> (Option<String>, Option<String>) {
        tsconfig_dirs(&d.path().join(package), d.path(), None)
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    #[test]
    fn nearest_is_memoized_for_every_directory_it_walked() {
        let d = tree(&[
            ("pkg/package.json", r#"{ "name": "pkg" }"#),
            ("pkg/src/a/x.ts", ""),
            ("pkg/src/b/y.ts", ""),
        ]);
        let cache = ManifestCache::default();
        let a = cache.nearest(&d.path().join("pkg/src/a")).unwrap();
        let b = cache.nearest(&d.path().join("pkg/src/b")).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        // the walk from `a` filled the shared ancestors, whatever happens on disk afterwards
        std::fs::remove_file(d.path().join("pkg/package.json")).unwrap();
        let src = cache.nearest(&d.path().join("pkg/src")).unwrap();
        assert!(Arc::ptr_eq(&a, &src));
    }

    #[test]
    fn tsconfig_without_extends_reads_its_own_directories() {
        let d = tree(&[(
            "app/tsconfig.json",
            r#"{ // jsonc
              "compilerOptions": { "outDir": "./dist/", "rootDir": "src" } }"#,
        )]);
        assert_eq!(dirs(&d, "app"), (some("dist"), some("src")));
    }

    #[test]
    fn tsconfig_extends_a_base_in_a_parent_directory() {
        // paths of the base are relative to the base, so this one names the package from above
        let d = tree(&[
            (
                "tsconfig.base.json",
                r#"{ "compilerOptions": { "outDir": "app/dist", "rootDir": "app/src" } }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "extends": "../tsconfig.base.json" }"#,
            ),
        ]);
        assert_eq!(dirs(&d, "app"), (some("dist"), some("src")));
    }

    #[test]
    fn the_child_wins_over_the_base_and_later_bases_over_earlier_ones() {
        let d = tree(&[
            (
                "app/a.json",
                r#"{ "compilerOptions": { "outDir": "a-out", "rootDir": "a-root" } }"#,
            ),
            (
                "app/b.json",
                r#"{ "compilerOptions": { "outDir": "b-out" } }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "extends": ["./a", "./b.json"], "compilerOptions": { "rootDir": "mine" } }"#,
            ),
        ]);
        // `./a` is found without the extension; outDir from the later `b`, rootDir from the child
        assert_eq!(dirs(&d, "app"), (some("b-out"), some("mine")));
    }

    #[test]
    fn extends_of_a_package_or_a_cycle_are_harmless() {
        let d = tree(&[
            (
                "app/tsconfig.json",
                r#"{ "extends": ["@tsconfig/node20/tsconfig.json", "./loop.json"] }"#,
            ),
            ("app/loop.json", r#"{ "extends": "./tsconfig.json" }"#),
        ]);
        assert_eq!(dirs(&d, "app"), (None, None));
        // a directory that leads out of the package is no use
        let out = tree(&[(
            "app/tsconfig.json",
            r#"{ "compilerOptions": { "outDir": "../dist", "rootDir": "." } }"#,
        )]);
        assert_eq!(dirs(&out, "app"), (None, None));
    }

    #[test]
    fn finds_dependency_members_with_positions() {
        let text = r#"{
  "name": "x",
  "scripts": { "dependencies": "not a section" },
  "dependencies": {
    "a": "^1",
    "@s/b": "workspace:*"
  },
  "devDependencies": { "c": "1", "d": {"odd": [1, "}"]} },
  "keywords": ["dependencies"]
}"#;
        let found = scan_dependency_members(text);
        let names: Vec<_> = found
            .iter()
            .map(|(s, n, _, _)| (s.as_str(), n.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("dependencies", "a"),
                ("dependencies", "@s/b"),
                ("devDependencies", "c"),
                ("devDependencies", "d")
            ]
        );
        let (_, _, start, end) = &found[1];
        assert_eq!(&text[*start..*end], r#""@s/b": "workspace:*""#);
        let (_, _, start, end) = &found[3];
        assert_eq!(&text[*start..*end], r#""d": {"odd": [1, "}"]}"#);
    }

    #[test]
    fn tolerates_broken_json() {
        assert!(scan_dependency_members("").is_empty());
        assert!(scan_dependency_members("[]").is_empty());
        let _ = scan_dependency_members(r#"{"dependencies": {"a": "#);
    }

    #[test]
    fn installed_package_info_reads_string_and_object_bins_and_memoizes() {
        let d = tree(&[
            (
                "package.json",
                r#"{
                  "workspaces": ["packages/*"],
                  "devDependencies": {
                    "typescript": "5",
                    "@scope/cli": "1",
                    "no-bin-pkg": "1",
                    "ws-tool": "workspace:*",
                    "uninstalled-pkg": "1"
                  },
                  "scripts": { "check": "tsc --noEmit && cli && ws-cli" }
                }"#,
            ),
            (
                "node_modules/typescript/package.json",
                r#"{ "name": "typescript", "bin": { "tsc": "./bin/tsc", "tsserver": "./bin/tsserver" } }"#,
            ),
            (
                "node_modules/@scope/cli/package.json",
                r#"{ "name": "@scope/cli", "bin": "./cli.js", "peerDependencies": { "react": "*" } }"#,
            ),
            (
                "node_modules/no-bin-pkg/package.json",
                r#"{ "name": "no-bin-pkg" }"#,
            ),
            (
                "packages/ws-tool/package.json",
                r#"{ "name": "ws-tool", "bin": { "ws-cli": "./bin.js" } }"#,
            ),
        ]);
        let ws = crate::Workspace::discover(d.path());
        let cache = ManifestCache::default();
        let m = Manifest::read(d.path()).unwrap();
        let (decl, _) = m.declared_inner(d.path(), true, false, Some(&ws), Some(&cache), None);
        assert_eq!(decl.script_bins, ["cli", "tsc", "ws-cli"]);

        let by_name = |name: &str| decl.deps.iter().find(|dep| dep.name == name).unwrap();
        assert_eq!(by_name("typescript").bins, ["tsc", "tsserver"]);
        assert!(by_name("typescript").installed);

        assert_eq!(by_name("@scope/cli").bins, ["cli"]);
        assert_eq!(by_name("@scope/cli").peers, ["react"]);
        assert!(by_name("@scope/cli").installed);

        assert!(by_name("no-bin-pkg").bins.is_empty());
        assert!(by_name("no-bin-pkg").installed);

        assert_eq!(by_name("ws-tool").bins, ["ws-cli"]);
        assert!(by_name("ws-tool").installed);

        assert!(by_name("uninstalled-pkg").bins.is_empty());
        assert!(!by_name("uninstalled-pkg").installed);

        // Memoization: removing the file on disk still returns the cached metadata.
        std::fs::remove_file(d.path().join("node_modules/typescript/package.json")).unwrap();
        let cached =
            installed_package_info(d.path(), "typescript", d.path(), Some(&ws), Some(&cache));
        assert_eq!(cached.bins, ["tsc", "tsserver"]);
        assert!(cached.found);

        // Negative-caching: creating a previously missing package.json still returns the cached miss.
        let missing_dir = d.path().join("node_modules/uninstalled-pkg");
        std::fs::create_dir_all(&missing_dir).unwrap();
        std::fs::write(
            missing_dir.join("package.json"),
            r#"{ "name": "uninstalled-pkg", "bin": "./cli.js" }"#,
        )
        .unwrap();
        let cached_miss = installed_package_info(
            d.path(),
            "uninstalled-pkg",
            d.path(),
            Some(&ws),
            Some(&cache),
        );
        assert!(!cached_miss.found);

        // With `peers = false`, script parsing is skipped.
        let (no_peers, _) = m.declared_inner(d.path(), false, false, Some(&ws), Some(&cache), None);
        assert!(no_peers.script_bins.is_empty());
        assert!(no_peers.script_packages.is_empty());
    }

    #[test]
    fn installed_package_info_prefers_workspace_and_stops_at_root() {
        let d = tree(&[
            (
                "node_modules/above-root/package.json",
                r#"{ "name": "above-root", "bin": "./a.js" }"#,
            ),
            ("repo/package.json", r#"{ "workspaces": ["packages/*"] }"#),
            (
                "repo/node_modules/ws-pkg/package.json",
                r#"{ "name": "ws-pkg", "bin": { "from-nm": "./nm.js" } }"#,
            ),
            (
                "repo/packages/ws-pkg/package.json",
                r#"{ "name": "ws-pkg", "bin": { "from-ws": "./ws.js" } }"#,
            ),
            ("repo/packages/app/package.json", r#"{ "name": "app" }"#),
        ]);
        let repo = d.path().join("repo");
        let app = repo.join("packages/app");
        let ws = crate::Workspace::discover(&repo);
        let cache = ManifestCache::default();

        // Workspace package is checked before node_modules.
        let ws_meta = installed_package_info(&app, "ws-pkg", &repo, Some(&ws), Some(&cache));
        assert_eq!(ws_meta.bins, ["from-ws"]);
        assert!(ws_meta.found);

        // Ancestor walk stops at `repo` and does not inspect `d.path()/node_modules`.
        let above = installed_package_info(&app, "above-root", &repo, Some(&ws), Some(&cache));
        assert!(!above.found);
    }

    #[test]
    fn tsconfig_cache_reuses_shared_base() {
        let d = tree(&[
            (
                "tsconfig.base.json",
                r#"{ "compilerOptions": { "outDir": "app/dist" } }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "extends": "../tsconfig.base.json" }"#,
            ),
            (
                "other/tsconfig.json",
                r#"{ "extends": "../tsconfig.base.json" }"#,
            ),
        ]);
        let cache = ManifestCache::default();
        assert_eq!(
            tsconfig_dirs(&d.path().join("app"), d.path(), Some(&cache)),
            (some("dist"), None)
        );
        // Overwriting the shared base still resolves via the cache for another package.
        std::fs::write(d.path().join("tsconfig.base.json"), "{}").unwrap();
        let canon = std::fs::canonicalize(d.path()).ok();
        let mut active = FxHashSet::default();
        let mut memo = FxHashMap::default();
        let ((out, _), _) = tsconfig_options(
            &d.path().join("other/tsconfig.json"),
            0,
            &normalize(d.path()),
            canon.as_deref(),
            Some(&cache),
            &mut active,
            &mut memo,
        );
        assert_eq!(out, Some(normalize(&d.path().join("app/dist"))));
    }

    #[test]
    fn npm_aliases_catalog_aliases_and_utf8_bom_in_package_json() {
        let d = tree(&[
            (
                "pnpm-workspace.yaml",
                "packages:\n  - packages/*\ncatalog:\n  cat-tool: npm:real-cat-cli@^1.0.0\n",
            ),
            (
                "package.json",
                "\u{FEFF}{\n  \"devDependencies\": {\n    \"my-tool\": \"npm:real-tool@^1.0.0\",\n    \"my-scoped\": \"npm:@scope/real-cli@^2.0.0\",\n    \"yarn-dep\": \"npm:^1.0.0\",\n    \"cat-tool\": \"catalog:\",\n    \"installed-alias\": \"npm:installed-real@^1.0.0\"\n  }\n}\n",
            ),
            (
                "node_modules/installed-alias/package.json",
                "\u{FEFF}{ \"name\": \"installed-real\", \"bin\": \"./cli.js\" }",
            ),
        ]);
        let ws = crate::Workspace::discover(d.path());
        let cache = ManifestCache::default();
        let m = Manifest::read(d.path()).expect("BOM package.json must parse");
        let (decl, _) = m.declared_inner(d.path(), true, false, Some(&ws), Some(&cache), None);
        let by_name = |name: &str| decl.deps.iter().find(|dep| dep.name == name).unwrap();

        assert_eq!(by_name("my-tool").bins, ["real-tool"]);
        assert_eq!(by_name("my-scoped").bins, ["real-cli"]);
        assert!(by_name("yarn-dep").bins.is_empty());
        assert_eq!(by_name("cat-tool").bins, ["real-cat-cli"]);
        assert_eq!(
            by_name("installed-alias").bins,
            ["installed-alias", "installed-real"]
        );
    }

    #[test]
    fn browser_field_and_install_overrides_are_extracted() {
        let d = tree(&[
            (
                "pnpm-workspace.yaml",
                concat!(
                    "packages:\n",
                    "  - packages/*\n",
                    "overrides:\n",
                    "  unused: warn\n",
                    "  rules:\n",
                    "    react-dom>scheduler: '^0.23.0'\n",
                    "    csstype: '$csstype'\n",
                    "patchedDependencies:\n",
                    "  'left-pad@1.3.0': patches/left-pad@1.3.0.patch\n",
                ),
            ),
            (
                "package.json",
                r#"{
                  "browser": {
                    "./lib/node.js": "./lib/browser.js",
                    "fs": false,
                    "node-fetch": "whatwg-fetch",
                    "big.js": "decimal.js"
                  },
                  "overrides": {
                    "foo@1.0.0": "^1.2.0",
                    "parent": { "child": "$pinned-dep" }
                  },
                  "resolutions": {
                    "**/bar": "2.0.0",
                    "a/@scope/baz@1": "1.0.0"
                  },
                  "pnpm": {
                    "patchedDependencies": {
                      "@acme/patched@2.0.0": "patches/acme.patch"
                    }
                  }
                }"#,
            ),
        ]);
        let ws = crate::Workspace::discover(d.path());
        let cache = ManifestCache::default();
        let m = Manifest::read(d.path()).unwrap();
        for need_doc in [false, true] {
            let (decl, _) =
                m.declared_inner(d.path(), true, need_doc, Some(&ws), Some(&cache), None);
            assert!(
                decl.browser_entries.contains(&"lib/browser.js".to_string()),
                "need_doc={need_doc}: {:?}",
                decl.browser_entries
            );
            assert!(
                !decl.entry_files.contains(&"lib/browser.js".to_string()),
                "browser-map target must stay out of public entry_files (need_doc={need_doc}): {:?}",
                decl.entry_files
            );
            for pkg_name in ["whatwg-fetch", "decimal.js"] {
                assert!(
                    !decl.entry_files.contains(&pkg_name.to_string())
                        && !decl.browser_entries.contains(&pkg_name.to_string()),
                    "browser package replacement {pkg_name} must not become a local entry file (need_doc={need_doc}): entries={:?}, browser={:?}",
                    decl.entry_files,
                    decl.browser_entries
                );
            }
            for expected in [
                "@acme/patched",
                "@scope/baz",
                "bar",
                "child",
                "csstype",
                "decimal.js",
                "foo",
                "left-pad",
                "parent",
                "pinned-dep",
                "scheduler",
                "whatwg-fetch",
            ] {
                assert!(
                    decl.script_packages.iter().any(|p| p == expected),
                    "need_doc={need_doc}: expected {expected} in {:?}",
                    decl.script_packages
                );
            }
        }

        // Scalar `"browser": "dist/browser.js"` is a local entry file, never a package reference.
        let scalar = tree(&[(
            "package.json",
            r#"{ "browser": "dist/browser.js", "dependencies": { "dist": "^1.0.0" } }"#,
        )]);
        let sm = Manifest::read(scalar.path()).unwrap();
        for need_doc in [false, true] {
            let (decl, _) =
                sm.declared_inner(scalar.path(), true, need_doc, None, Some(&cache), None);
            assert_eq!(decl.entry_files, vec!["dist/browser.js"]);
            assert!(decl.browser_entries.is_empty());
            assert!(
                !decl.script_packages.iter().any(|p| p == "dist"),
                "scalar browser entry must not credit package `dist` (need_doc={need_doc}): {:?}",
                decl.script_packages
            );
        }

        // Override selector edge cases (`**/parent/child@1`, `@scope/parent/child@1`, etc.).
        assert_eq!(
            extract_override_key_package("**/parent/child@1").as_deref(),
            Some("child")
        );
        assert_eq!(
            extract_override_key_package("parent/child@1").as_deref(),
            Some("child")
        );
        assert_eq!(
            extract_override_key_package("@scope/parent/child@1").as_deref(),
            Some("child")
        );
        assert_eq!(
            extract_override_key_package("@scope/parent/@other/child@^2").as_deref(),
            Some("@other/child")
        );
        assert_eq!(extract_override_key_package("parent/*"), None);
        // Version ranges containing `>` / `>=` must not be split as pnpm `>` parent chains.
        assert_eq!(
            extract_override_key_package("foo@>=1").as_deref(),
            Some("foo")
        );
        assert_eq!(
            extract_override_key_package("foo@>1.0.0 <2.0.0").as_deref(),
            Some("foo")
        );
        assert_eq!(
            extract_override_key_package("**/foo@>=1").as_deref(),
            Some("foo")
        );
        assert_eq!(
            extract_override_key_package("parent/foo@>=1").as_deref(),
            Some("foo")
        );
        assert_eq!(
            extract_override_key_package("@scope/foo@>=1").as_deref(),
            Some("@scope/foo")
        );
        assert_eq!(
            extract_override_key_package("parent>child@>=1").as_deref(),
            Some("child")
        );
        assert_eq!(
            extract_override_key_package("parent@>=1>child@>=2").as_deref(),
            Some("child")
        );
        assert_eq!(
            extract_override_key_package("parent@>=1 <2 > @scope/child@>=3").as_deref(),
            Some("@scope/child")
        );
        assert_eq!(
            extract_override_key_package("foo@<2 >1").as_deref(),
            Some("foo")
        );
        // Path/protocol version suffixes with many slashes stay linear-time.
        assert_eq!(
            extract_override_key_package("foo@file:./vendor/pkg").as_deref(),
            Some("foo")
        );
        let many_slashes = format!("foo@.{}", "/".repeat(50_000));
        assert_eq!(
            extract_override_key_package(&many_slashes).as_deref(),
            Some("foo")
        );
    }

    #[test]
    fn credits_bundled_dependencies_and_wireit_commands() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pkg_text = r#"{
            "name": "app",
            "dependencies": { "bundled-a": "1.0.0", "unbundled": "1.0.0" },
            "devDependencies": { "wireit": "0.14.0", "esbuild": "0.24.0", "dotenv": "16.0.0", "unused-tool": "1.0.0" },
            "bundledDependencies": ["bundled-a"],
            "scripts": {
                "build": "wireit",
                "yarn-tb": "yarn run -TB wireit",
                "yarn-split": "yarn run -T -B wireit",
                "fake": "echo wireit",
                "yarn-fake": "yarn run echo wireit",
                "dev": "vite"
            },
            "wireit": {
                "build": { "command": "node -r dotenv/config scripts/build.js && esbuild src/index.ts" },
                "yarn-tb": { "command": "tsc --noEmit" },
                "yarn-split": { "command": "oxlint ." },
                "fake": { "command": "fake-tool run" },
                "yarn-fake": { "command": "fake-yarn-tool run" },
                "orphan": { "command": "unused-tool run" }
            }
        }"#;
        std::fs::write(root.join("package.json"), pkg_text).unwrap();
        let manifest = Manifest::read(root).unwrap();
        for need_doc in [false, true] {
            let (declared, _) =
                manifest.declared_from_text(pkg_text, root, true, need_doc, None, None, None);
            assert!(
                declared.script_packages.contains(&"bundled-a".to_string()),
                "need_doc={need_doc}: {:?}",
                declared.script_packages
            );
            assert!(
                !declared.script_packages.contains(&"unbundled".to_string()),
                "need_doc={need_doc}: {:?}",
                declared.script_packages
            );
            assert!(
                declared.script_packages.contains(&"dotenv".to_string()),
                "need_doc={need_doc}: {:?}",
                declared.script_packages
            );
            assert!(
                declared.script_bins.contains(&"esbuild".to_string()),
                "need_doc={need_doc}: {:?}",
                declared.script_bins
            );
            assert!(
                declared.script_bins.contains(&"tsc".to_string()),
                "yarn run -TB wireit must credit wireit command: need_doc={need_doc}: {:?}",
                declared.script_bins
            );
            assert!(
                declared.script_bins.contains(&"oxlint".to_string()),
                "yarn run -T -B wireit must credit wireit command: need_doc={need_doc}: {:?}",
                declared.script_bins
            );
            assert!(
                declared.script_bins.contains(&"wireit".to_string()),
                "need_doc={need_doc}: {:?}",
                declared.script_bins
            );
            assert!(
                !declared.script_bins.contains(&"fake-tool".to_string()),
                "non-executable mention like `echo wireit` must not credit wireit command: {:?}",
                declared.script_bins
            );
            assert!(
                !declared.script_bins.contains(&"fake-yarn-tool".to_string()),
                "non-executable mention like `yarn run echo wireit` must not credit wireit command: {:?}",
                declared.script_bins
            );
            assert!(
                !declared.script_bins.contains(&"unused-tool".to_string()),
                "orphan wireit entry without a script calling wireit must not be credited: {:?}",
                declared.script_bins
            );
        }

        // `bundleDependencies: true` credits all entries in `dependencies`.
        let pkg_bool = r#"{
            "name": "all-bundled",
            "dependencies": { "alpha": "1.0.0", "beta": "1.0.0" },
            "bundleDependencies": true
        }"#;
        std::fs::write(root.join("package.json"), pkg_bool).unwrap();
        let manifest_bool = Manifest::read(root).unwrap();
        let (declared_bool, _) =
            manifest_bool.declared_from_text(pkg_bool, root, true, false, None, None, None);
        assert!(declared_bool.script_packages.contains(&"alpha".to_string()));
        assert!(declared_bool.script_packages.contains(&"beta".to_string()));
    }

    #[test]
    fn rejects_workspace_escape_in_dep_names_and_tsconfig_extends_and_bounds_cycles() {
        let outer = tempfile::tempdir().unwrap();
        let outside = outer.path().join("outside");
        let repo = outer.path().join("repo");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(repo.join("node_modules")).unwrap();
        std::fs::write(
            outside.join("package.json"),
            r#"{ "name": "secret", "peerDependencies": { "leaked-peer": "1.0.0" }, "bin": { "leaked-bin": "cli.js" } }"#,
        )
        .unwrap();
        std::fs::write(
            outside.join("tsconfig.json"),
            r#"{ "compilerOptions": { "outDir": "../repo/dist" } }"#,
        )
        .unwrap();

        // Malicious absolute and traversal dep keys must not read external package.json.
        let abs_dep = outside.to_string_lossy().to_string();
        let reqs = [
            (repo.as_path(), abs_dep.as_str()),
            (repo.as_path(), "../../outside"),
            (repo.as_path(), "@scope/../outside"),
        ];
        let ws = crate::Workspace::default();
        assert!(PreloadedInstalled::candidate_paths(&reqs, &repo, &ws).is_empty());
        assert!(!installed_package_info(&repo, &abs_dep, &repo, None, None).found);
        assert!(!installed_package_info(&repo, "../../outside", &repo, None, None).found);

        // Absolute or escaping `tsconfig.json` `extends` must not escape `repo`.
        std::fs::write(
            repo.join("tsconfig.json"),
            format!(
                r#"{{ "extends": ["{}", "../outside/tsconfig.json"] }}"#,
                outside
                    .join("tsconfig.json")
                    .to_string_lossy()
                    .replace('\\', "\\\\")
            ),
        )
        .unwrap();
        assert_eq!(tsconfig_dirs(&repo, &repo, None), (None, None));

        // Self-extending array must terminate quickly without exponential blowup.
        std::fs::write(
            repo.join("tsconfig.json"),
            r#"{ "extends": ["./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json", "./tsconfig.json"] }"#,
        )
        .unwrap();
        assert_eq!(tsconfig_dirs(&repo, &repo, None), (None, None));

        // Overlay-backed workspace `package.json` must be read by `PreloadedInstalled::read_candidate`.
        let ws_pkg = repo.join("packages/tool/package.json");
        let mut ov = crate::OverlayFs::default();
        ov.files.insert(
            crate::simplify_path(&ws_pkg),
            std::sync::Arc::from(
                br#"{ "name": "tool", "bin": { "base-bin": "cli.js" } }"#.as_slice(),
            ),
        );
        let (_, meta) = PreloadedInstalled::read_candidate(ws_pkg, "tool", Some(&ov));
        assert_eq!(meta.unwrap().bins, vec!["base-bin"]);
    }

    #[test]
    fn installed_meta_credits_optional_peer_dependencies_meta_and_global_store_symlinks() {
        let meta = parse_installed_meta(
            r#"{
                "name": "knex",
                "peerDependencies": { "react": "^18.0.0" },
                "peerDependenciesMeta": {
                    "pg": { "optional": true },
                    "mysql2": { "optional": true },
                    "ignored": { "optional": false }
                }
            }"#,
            "knex",
        );
        assert_eq!(meta.peers, vec!["mysql2", "pg", "react"]);

        #[cfg(unix)]
        {
            let store = tempfile::tempdir().unwrap();
            let repo = tempfile::tempdir().unwrap();
            let store_pkg = store.path().join("knex@3.0.0/node_modules/knex");
            std::fs::create_dir_all(&store_pkg).unwrap();
            std::fs::write(
                store_pkg.join("package.json"),
                r#"{ "name": "knex", "peerDependenciesMeta": { "pg": { "optional": true } } }"#,
            )
            .unwrap();
            let nm = repo.path().join("node_modules");
            std::fs::create_dir_all(&nm).unwrap();
            std::os::unix::fs::symlink(&store_pkg, nm.join("knex")).unwrap();

            let info = installed_package_info(repo.path(), "knex", repo.path(), None, None);
            assert!(info.found);
            assert_eq!(info.peers, vec!["pg"]);
        }
    }

    #[test]
    fn lightweight_and_doc_entry_parsers_exclude_types_export_branch_for_ts_runtime() {
        for (raw, expected_ts_runtime) in [
            (
                r#"{ "exports": { "types": "./src/api.ts", "default": "./dist/api.js" } }"#,
                false,
            ),
            (
                r#"{ "exports": { ".": { "types": { "import": "./src/api.ts" }, "default": "./dist/api.js" } } }"#,
                false,
            ),
            (
                r#"{ "exports": { "types": "./dist/api.d.ts", "import": "./src/api.ts" } }"#,
                true,
            ),
            (r#"{ "exports": "./src/api.ts" }"#, true),
        ] {
            let light = serde_json::from_str::<PkgEntries>(raw)
                .unwrap()
                .into_entries();
            let doc_val: serde_json::Value = serde_json::from_str(raw).unwrap();
            let doc = manifest_entries_from_doc(&doc_val);
            assert_eq!(light, doc, "lightweight and doc parsers disagreed on {raw}");
            assert_eq!(light.2, expected_ts_runtime, "for {raw}");
        }
    }
}
