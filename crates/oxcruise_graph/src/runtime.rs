//! Parallel discovery of the module graph.
//!
//! One thread (the "graph thread") owns all bookkeeping. Rayon workers do the
//! expensive part per file: read, parse, extract, resolve. Results flow back
//! over a channel; the graph thread decides what to explore next.

use std::cell::RefCell;
use std::io::Read as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use oxc_allocator::Allocator;

use oxcruise_core::{
    DeclaredManifest, DepKinds, Edge, Export, FileTree, Graph, Module, ModuleId, ModuleKind,
    ModuleSystem, UsedNames,
};
use oxcruise_extract::{ExportFact, ImportFact, RawDependency, UsedRefs, extract};
use oxcruise_resolve::{
    Manifest, OverlayFs, PreloadedInstalled, ResolveMode, Resolved, Resolver, Target, Workspace,
    WorkspacePackage,
};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::options::CruiseOptions;
use crate::walk::{Expanded, expand_entries, patch_expanded_for_overlay};

#[derive(Debug, Default, Clone, Copy)]
pub struct CruiseTimings {
    pub walk: Duration,
    pub discover: Duration,
    pub freeze: Duration,
}

#[derive(Debug)]
pub struct CruiseOutput {
    pub graph: Graph,
    pub root: PathBuf,
    pub workspace: Vec<WorkspacePackage>,
    /// The `package.json` files that own modules of the graph, sorted by path. Empty unless
    /// `CruiseOptions::manifests` is set; `Module::manifest` indexes into it.
    pub manifests: Vec<DeclaredManifest>,
    /// Every file below the entry folders, and the folders above them one level deep. `None`
    /// unless `CruiseOptions::file_tree` is set.
    pub file_tree: Option<FileTree>,
    pub timings: CruiseTimings,
}

/// Discover the graph described by `opts`.
pub fn cruise(opts: &CruiseOptions) -> Result<CruiseOutput, String> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.threads.unwrap_or(0))
        .build()
        .map_err(|e| e.to_string())?;
    cruise_in_pool(opts, &pool)
}

/// Immutable read-only cache captured during a Head cruise so a subsequent Base-commit cruise
/// (`--diff`) can skip disk reads, AST parsing, and unaffected resolutions lock-free across rayon
/// workers.
pub struct CruiseReuseCache {
    pub expanded: Expanded,
    pub workspace: Workspace,
    pub manifests: Vec<DeclaredManifest>,
    manifest_dirs: Vec<PathBuf>,
    manifest_peers: bool,
    manifest_tool_configs: bool,
    files: FxHashMap<PathBuf, Arc<CachedFile>>,
}

/// Fast path map key: on Unix, hashes and compares raw `OsStr` bytes instead of
/// parsing path components on every lookup.
#[derive(Clone, Debug)]
struct PathKey(PathBuf);

#[cfg(unix)]
impl PartialEq for PathKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.as_os_str() == other.0.as_os_str()
    }
}

#[cfg(not(unix))]
impl PartialEq for PathKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for PathKey {}

#[cfg(unix)]
impl std::hash::Hash for PathKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.as_os_str().hash(state);
    }
}

#[cfg(not(unix))]
impl std::hash::Hash for PathKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

#[cfg(unix)]
impl std::borrow::Borrow<std::ffi::OsStr> for PathKey {
    #[inline]
    fn borrow(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

#[cfg(not(unix))]
impl std::borrow::Borrow<Path> for PathKey {
    #[inline]
    fn borrow(&self) -> &Path {
        self.0.as_path()
    }
}

#[cfg(unix)]
#[inline]
fn path_lookup(p: &Path) -> &std::ffi::OsStr {
    p.as_os_str()
}

#[cfg(not(unix))]
#[inline]
fn path_lookup(p: &Path) -> &Path {
    p
}

#[cfg(unix)]
#[inline]
fn str_path_lookup(s: &str) -> &std::ffi::OsStr {
    std::ffi::OsStr::new(s)
}

#[cfg(not(unix))]
#[inline]
fn str_path_lookup(s: &str) -> &Path {
    Path::new(s)
}

struct CachedFile {
    deps: Vec<(RawDependency, Resolved, UsedNames)>,
    file_suppressions: Vec<String>,
    parse_error: Option<String>,
    exports: Vec<ExportFact>,
    extracted_symbols: bool,
}

/// Discover the graph described by `opts` using a caller-owned rayon thread pool.
pub fn cruise_in_pool(
    opts: &CruiseOptions,
    pool: &rayon::ThreadPool,
) -> Result<CruiseOutput, String> {
    let (output, _) = cruise_inner(opts, pool, false, false)?;
    Ok(output)
}

/// Like [`cruise_in_pool`], also returning an immutable [`CruiseReuseCache`] for incremental base
/// graph discovery (`--diff`). `cache_symbols` controls whether extracted exports/used-names are
/// retained in the cache (pass `false` when Base does not need symbols).
pub fn cruise_in_pool_with_cache(
    opts: &CruiseOptions,
    pool: &rayon::ThreadPool,
    cache_symbols: bool,
) -> Result<(CruiseOutput, CruiseReuseCache), String> {
    let (output, cache) = cruise_inner(opts, pool, true, cache_symbols)?;
    Ok((output, cache.expect("cache requested")))
}

fn cruise_inner(
    opts: &CruiseOptions,
    pool: &rayon::ThreadPool,
    capture_cache: bool,
    cache_symbols: bool,
) -> Result<(CruiseOutput, Option<CruiseReuseCache>), String> {
    let t_walk = Instant::now();
    let expanded = pool.install(|| expand_entries(opts))?;
    let saved_expanded = capture_cache.then(|| expanded.clone());
    let Expanded {
        sources: entries,
        files: expanded_files,
        unlisted: expanded_unlisted,
        has_tsconfig,
        has_symlinks,
        has_gitignore,
        walked_dirs,
        non_source_files,
        pkg_json_dirs,
    } = expanded;
    let walk_meta = WalkMeta {
        has_symlinks,
        has_gitignore,
        walked_dirs,
        non_source_files,
        pkg_json_dirs,
    };
    let mut resolve_cfg = opts.resolve.clone();
    resolve_cfg.threads = opts.threads;
    if !has_tsconfig && matches!(resolve_cfg.tsconfig, oxcruise_resolve::TsconfigMode::Auto) {
        resolve_cfg.tsconfig = oxcruise_resolve::TsconfigMode::None;
    }
    let resolver = Resolver::new(resolve_cfg);
    let walk = t_walk.elapsed();

    let t_discover = Instant::now();
    // the tree is built beside the discovery: they need none of each other
    let (mut discovered, file_tree) = std::thread::scope(|scope| {
        let tree = opts.file_tree.then(|| {
            scope.spawn(|| {
                let rel = |paths: &[std::path::PathBuf]| -> Vec<String> {
                    paths
                        .iter()
                        .map(|p| oxcruise_resolve::relative_to(&opts.root, p))
                        .collect()
                };
                FileTree::with_unlisted(rel(&expanded_files), rel(&expanded_unlisted))
            })
        });
        let discovered = discover(
            opts,
            &resolver,
            pool,
            entries,
            Some(walk_meta),
            None,
            None,
            None,
        );
        (
            discovered,
            tree.map(|t| t.join().expect("the file tree thread panicked")),
        )
    });
    let discover_elapsed = t_discover.elapsed();

    // Move each discovered file's facts into an `Arc<CachedFile>` (zero cloning) so Head's
    // `freeze` and subsequent incremental/base passes share immutable facts lock-free.
    let retain_symbols = cache_symbols && opts.extract.symbols;
    let cached_files =
        capture_cache.then(|| capture_cached_files(&mut discovered, opts, retain_symbols));

    let t_freeze = Instant::now();
    let mut output = freeze(opts, &resolver, pool, discovered, None, None);
    let freeze_elapsed = t_freeze.elapsed();
    output.file_tree = file_tree;
    output.timings = CruiseTimings {
        walk,
        discover: discover_elapsed,
        freeze: freeze_elapsed,
    };

    let cache = capture_cache.then(|| {
        build_reuse_cache(
            opts,
            saved_expanded.unwrap(),
            resolver.workspace().clone(),
            &output.manifests,
            cached_files.unwrap(),
        )
    });
    Ok((output, cache))
}

fn capture_cached_files(
    discovered: &mut Discovered,
    opts: &CruiseOptions,
    retain_symbols: bool,
) -> FxHashMap<PathBuf, Arc<CachedFile>> {
    let mut files = FxHashMap::with_capacity_and_hasher(discovered.nodes.len(), Default::default());
    for i in 0..discovered.nodes.len() {
        if !matches!(discovered.nodes[i].key, NodeKey::Path(_)) {
            continue;
        }
        if let Some(Processed::Reused { cached, .. }) = &discovered.nodes[i].processed {
            let NodeKey::Path(ref path) = discovered.nodes[i].key else {
                unreachable!();
            };
            files.insert(path.clone(), Arc::clone(cached));
            continue;
        }
        let Some(Processed::Owned(p)) = discovered.nodes[i].processed.take() else {
            continue;
        };
        if matches!(discovered.nodes[i].out, OutTargets::InlineKnownLocal) {
            let targets = p
                .deps
                .iter()
                .map(|(_, res, _)| match res {
                    DepResolution::KnownLocal(t) => *t,
                    DepResolution::Resolved(_) => {
                        unreachable!("InlineKnownLocal only contains KnownLocal deps")
                    }
                })
                .collect();
            discovered.nodes[i].out = OutTargets::Explicit(targets);
        }
        let mut own_used = if !retain_symbols && opts.extract.symbols {
            Vec::with_capacity(p.deps.len())
        } else {
            Vec::new()
        };
        let deps = p
            .deps
            .into_iter()
            .map(|(dep, res, used)| {
                let resolved = match res {
                    DepResolution::Resolved(r) => r,
                    DepResolution::KnownLocal(t) => {
                        let NodeKey::Path(ref target_path) = discovered.nodes[t as usize].key
                        else {
                            unreachable!("KnownLocal always points to a Path node");
                        };
                        Resolved {
                            target: Target::Local(target_path.clone()),
                            kinds: DepKinds::LOCAL,
                        }
                    }
                };
                let cached_used = if retain_symbols {
                    used
                } else {
                    if opts.extract.symbols {
                        own_used.push(used);
                    }
                    UsedNames::All
                };
                (dep, resolved, cached_used)
            })
            .collect();
        let (cached_exports, own_exports) = if retain_symbols {
            (p.exports, vec![])
        } else {
            (vec![], p.exports)
        };
        let arc = Arc::new(CachedFile {
            deps,
            file_suppressions: p.file_suppressions,
            parse_error: p.parse_error,
            exports: cached_exports,
            extracted_symbols: retain_symbols,
        });
        let NodeKey::Path(ref path) = discovered.nodes[i].key else {
            unreachable!();
        };
        files.insert(path.clone(), Arc::clone(&arc));
        discovered.nodes[i].processed = Some(Processed::Reused {
            cached: arc,
            own_exports,
            own_used,
        });
    }
    files
}

fn build_reuse_cache(
    opts: &CruiseOptions,
    expanded: Expanded,
    workspace: Workspace,
    manifests: &[DeclaredManifest],
    files: FxHashMap<PathBuf, Arc<CachedFile>>,
) -> CruiseReuseCache {
    let manifest_dirs = manifests
        .iter()
        .map(|m| {
            if m.rel_dir.is_empty() {
                opts.root.clone()
            } else {
                opts.root.join(&m.rel_dir)
            }
        })
        .collect();
    CruiseReuseCache {
        expanded,
        workspace,
        manifests: manifests.to_vec(),
        manifest_dirs,
        manifest_peers: opts.manifest_peers,
        manifest_tool_configs: opts.manifest_tool_configs,
        files,
    }
}

/// Incrementally re-discover the on-disk graph after modifying or deleting a small set of files
/// (such as between `--fix` convergence passes), reusing cached AST/resolution facts and manifests
/// for all unaffected files.
#[allow(clippy::too_many_arguments)]
pub fn cruise_incremental_in_pool(
    opts: &CruiseOptions,
    pool: &rayon::ThreadPool,
    mut cache: CruiseReuseCache,
    modified: &FxHashSet<PathBuf>,
    deleted: &FxHashSet<PathBuf>,
    resolve_config_changed: bool,
    tool_config_changed: bool,
    cache_symbols: bool,
) -> Result<(CruiseOutput, CruiseReuseCache), String> {
    let t_walk = Instant::now();
    for p in modified.iter().chain(deleted.iter()) {
        cache.files.remove(p);
    }
    let gitignore_changed = modified
        .iter()
        .chain(deleted.iter())
        .any(|p| p.file_name().and_then(|n| n.to_str()) == Some(".gitignore"));
    if gitignore_changed {
        cache.expanded = crate::walk::expand_entries(opts)?;
    } else if !deleted.is_empty() {
        cache.expanded.sources.retain(|p| !deleted.contains(p));
        cache.expanded.files.retain(|p| !deleted.contains(p));
        cache.expanded.unlisted.retain(|p| !deleted.contains(p));
    }
    let mut resolve_cfg = opts.resolve.clone();
    resolve_cfg.threads = opts.threads;
    if !cache.expanded.has_tsconfig
        && !resolve_config_changed
        && matches!(resolve_cfg.tsconfig, oxcruise_resolve::TsconfigMode::Auto)
    {
        resolve_cfg.tsconfig = oxcruise_resolve::TsconfigMode::None;
    }
    let resolver = if !resolve_config_changed {
        Resolver::new_with_workspace(resolve_cfg, cache.workspace.clone())
    } else {
        Resolver::new(resolve_cfg)
    };
    let walk = t_walk.elapsed();

    let t_discover = Instant::now();
    let entries = cache.expanded.sources.clone();
    let invalidation = ReuseInvalidation {
        deleted,
        resolve_config_changed,
    };
    let (mut discovered, file_tree) = std::thread::scope(|scope| {
        let tree = opts.file_tree.then(|| {
            let files_ref = &cache.expanded.files;
            let unlisted_ref = &cache.expanded.unlisted;
            scope.spawn(move || {
                let rel = |paths: &[std::path::PathBuf]| -> Vec<String> {
                    paths
                        .iter()
                        .map(|p| oxcruise_resolve::relative_to(&opts.root, p))
                        .collect()
                };
                FileTree::with_unlisted(rel(files_ref), rel(unlisted_ref))
            })
        });
        let discovered = discover(
            opts,
            &resolver,
            pool,
            entries,
            None,
            None,
            Some(&cache),
            Some(&invalidation),
        );
        (
            discovered,
            tree.map(|t| t.join().expect("the file tree thread panicked")),
        )
    });
    let discover_elapsed = t_discover.elapsed();

    let retain_symbols = cache_symbols && opts.extract.symbols;
    let cached_files = capture_cached_files(&mut discovered, opts, retain_symbols);

    let t_freeze = Instant::now();
    let reusable_manifests = (!resolve_config_changed
        && (!opts.manifest_tool_configs || !tool_config_changed)
        && opts.manifests
        && !cache.manifests.is_empty()
        && (!opts.manifest_peers || cache.manifest_peers)
        && (!opts.manifest_tool_configs || cache.manifest_tool_configs))
        .then_some(&cache);
    let mut output = freeze(opts, &resolver, pool, discovered, reusable_manifests, None);
    let freeze_elapsed = t_freeze.elapsed();
    output.file_tree = file_tree;
    output.timings = CruiseTimings {
        walk,
        discover: discover_elapsed,
        freeze: freeze_elapsed,
    };

    let next_cache = build_reuse_cache(
        opts,
        cache.expanded,
        resolver.workspace().clone(),
        &output.manifests,
        cached_files,
    );
    Ok((output, next_cache))
}

struct ReuseInvalidation<'a> {
    deleted: &'a FxHashSet<PathBuf>,
    resolve_config_changed: bool,
}

/// Discover the base-commit graph using an in-memory [`OverlayFs`] and an immutable
/// [`CruiseReuseCache`] captured from Head.
pub fn cruise_base_in_pool(
    opts: &CruiseOptions,
    pool: &rayon::ThreadPool,
    overlay: Arc<OverlayFs>,
    cache: &CruiseReuseCache,
) -> Result<CruiseOutput, String> {
    let t_walk = Instant::now();
    let expanded = patch_expanded_for_overlay(&cache.expanded, opts, &overlay);
    let mut resolve_cfg = opts.resolve.clone();
    resolve_cfg.threads = opts.threads;
    resolve_cfg.overlay = Some(Arc::clone(&overlay));
    if !expanded.has_tsconfig
        && matches!(resolve_cfg.tsconfig, oxcruise_resolve::TsconfigMode::Auto)
    {
        resolve_cfg.tsconfig = oxcruise_resolve::TsconfigMode::None;
    }
    let resolver = if !overlay.resolve_config_changed {
        Resolver::new_with_workspace(resolve_cfg, cache.workspace.clone())
    } else {
        Resolver::new(resolve_cfg)
    };
    let walk = t_walk.elapsed();

    let t_discover = Instant::now();
    let entries = expanded.sources;
    let (discovered, file_tree) = std::thread::scope(|scope| {
        let tree = opts.file_tree.then(|| {
            scope.spawn(|| {
                let rel = |paths: &[std::path::PathBuf]| -> Vec<String> {
                    paths
                        .iter()
                        .map(|p| oxcruise_resolve::relative_to(&opts.root, p))
                        .collect()
                };
                FileTree::with_unlisted(rel(&expanded.files), rel(&expanded.unlisted))
            })
        });
        let discovered = discover(
            opts,
            &resolver,
            pool,
            entries,
            None,
            Some(overlay.as_ref()),
            Some(cache),
            None,
        );
        (
            discovered,
            tree.map(|t| t.join().expect("the file tree thread panicked")),
        )
    });
    let discover_elapsed = t_discover.elapsed();

    let t_freeze = Instant::now();
    let reusable_manifests = (!overlay.resolve_config_changed
        && (!opts.manifest_tool_configs || !overlay.tool_config_changed)
        && opts.manifests
        && !cache.manifests.is_empty()
        && (!opts.manifest_peers || cache.manifest_peers)
        && (!opts.manifest_tool_configs || cache.manifest_tool_configs))
        .then_some(cache);
    let mut output = freeze(
        opts,
        &resolver,
        pool,
        discovered,
        reusable_manifests,
        Some(overlay.as_ref()),
    );
    let freeze_elapsed = t_freeze.elapsed();
    output.file_tree = file_tree;
    output.timings = CruiseTimings {
        walk,
        discover: discover_elapsed,
        freeze: freeze_elapsed,
    };
    Ok(output)
}

struct WalkMeta {
    has_symlinks: bool,
    has_gitignore: bool,
    walked_dirs: Vec<PathBuf>,
    non_source_files: Vec<PathBuf>,
    pkg_json_dirs: Vec<PathBuf>,
}

/// Read-only index of local project files built from the initial walk, enabling lock-free
/// relative import resolution without hitting `oxc_resolver` or filesystem syscalls.
struct LocalIndex<'a> {
    root: &'a Path,
    paths: &'a FxHashMap<PathKey, Option<usize>>,
    complete_walk: bool,
    walked_dirs: Vec<PathBuf>,
    other_files: FxHashSet<PathKey>,
    pkg_json_dirs: FxHashSet<PathKey>,
}

impl<'a> LocalIndex<'a> {
    fn try_new(
        opts: &'a CruiseOptions,
        paths: &'a FxHashMap<PathKey, Option<usize>>,
        walk_meta: WalkMeta,
        overlay: Option<&OverlayFs>,
    ) -> Option<Self> {
        if overlay.is_some() || walk_meta.has_symlinks {
            return None;
        }
        if opts.resolve.alias.iter().any(|(k, _)| k.starts_with('.')) {
            return None;
        }
        if opts
            .root
            .components()
            .any(|c| c.as_os_str() == "node_modules")
        {
            return None;
        }
        let canonical_root = std::fs::canonicalize(&opts.root)
            .ok()
            .map(|p| oxcruise_resolve::simplify_path(&p));
        if canonical_root.as_deref() != Some(opts.root.as_path()) {
            return None;
        }
        let complete_walk =
            opts.ignore.is_empty() && !walk_meta.has_gitignore && !walk_meta.walked_dirs.is_empty();
        let (other_files, pkg_json_dirs) = if complete_walk {
            (
                walk_meta
                    .non_source_files
                    .into_iter()
                    .map(PathKey)
                    .collect(),
                walk_meta.pkg_json_dirs.into_iter().map(PathKey).collect(),
            )
        } else {
            (FxHashSet::default(), FxHashSet::default())
        };
        Some(Self {
            root: &opts.root,
            paths,
            complete_walk,
            walked_dirs: walk_meta.walked_dirs,
            other_files,
            pkg_json_dirs,
        })
    }

    #[inline]
    fn is_dir_walked(&self, dir: &Path) -> bool {
        self.complete_walk && self.walked_dirs.iter().any(|d| dir.starts_with(d))
    }

    /// Resolve a relative specifier (`./...` or `../...`) against the known local file index.
    /// Returns `Some(node_idx)` on an unambiguous local hit, or `None` to fall back to `oxc_resolver`.
    fn resolve_relative(&self, from_dir: &Path, spec: &str, buf: &mut String) -> Option<usize> {
        if !(spec.starts_with("./") || spec.starts_with("../"))
            || spec.ends_with('/')
            || spec.contains(['?', '#', '\0', '\\'])
        {
            return None;
        }
        let sep = std::path::MAIN_SEPARATOR;
        let root_trimmed = self.root.to_str()?.trim_end_matches(sep);
        let from_trimmed = from_dir.to_str()?.trim_end_matches(sep);
        if from_trimmed.len() < root_trimmed.len()
            || !from_trimmed.starts_with(root_trimmed)
            || (from_trimmed.len() > root_trimmed.len()
                && from_trimmed.as_bytes()[root_trimmed.len()] != sep as u8)
        {
            return None;
        }

        buf.clear();
        buf.push_str(from_trimmed);
        let mut seen_normal = false;
        for seg in spec.split('/') {
            match seg {
                "" => return None,
                "." => {}
                ".." => {
                    if seen_normal || buf.len() <= root_trimmed.len() {
                        return None;
                    }
                    let pos = buf.rfind(sep)?;
                    buf.truncate(pos);
                    if buf.len() < root_trimmed.len() {
                        return None;
                    }
                }
                "node_modules" => return None,
                _ => {
                    seen_normal = true;
                    buf.push(sep);
                    buf.push_str(seg);
                }
            }
        }
        if buf.len() <= root_trimmed.len() {
            return None;
        }

        // Case 1: Exact match in `paths` (always sound: exact file wins before extension probing
        // and is tried first in `extension_alias`).
        if let Some(&Some(idx)) = self.paths.get(str_path_lookup(buf.as_str())) {
            return Some(idx);
        }

        if !self.complete_walk {
            return None;
        }

        let parent_walked = Path::new(buf.as_str())
            .parent()
            .is_some_and(|p| self.is_dir_walked(p));

        // Case 2: `extension_alias` (`.js` -> `.ts`/`.tsx`, `.jsx` -> `.tsx`, `.mjs` -> `.mts`, `.cjs` -> `.cts`).
        if parent_walked && !self.other_files.contains(str_path_lookup(buf.as_str())) {
            let alias_targets: Option<(usize, &[&str])> = if buf.ends_with(".js") {
                Some((3, &[".ts", ".tsx"]))
            } else if buf.ends_with(".jsx") {
                Some((4, &[".tsx"]))
            } else if buf.ends_with(".mjs") {
                Some((4, &[".mts"]))
            } else if buf.ends_with(".cjs") {
                Some((4, &[".cts"]))
            } else {
                None
            };
            if let Some((ext_len, targets)) = alias_targets {
                let stem_len = buf.len() - ext_len;
                for &ext in targets {
                    buf.truncate(stem_len);
                    buf.push_str(ext);
                    if let Some(&Some(idx)) = self.paths.get(str_path_lookup(buf.as_str())) {
                        return Some(idx);
                    }
                }
                // Fall back to `oxc_resolver` in case e.g. `foo.js.ts` or `foo.js/index.ts` exists.
                return None;
            }
        }

        // Case 3: Extensionless import (`./foo` -> `./foo.<ext>`) and directory index (`./foo/index.<ext>`).
        if self.other_files.contains(str_path_lookup(buf.as_str())) {
            return None;
        }
        if parent_walked && let Some(hit) = self.probe_extensions(buf) {
            return hit;
        }
        // Directory index: only if `buf` is inside a walked dir and has no `package.json`.
        if self.is_dir_walked(Path::new(buf.as_str()))
            && !self.pkg_json_dirs.contains(str_path_lookup(buf.as_str()))
        {
            buf.push(sep);
            buf.push_str("index");
            if self.other_files.contains(str_path_lookup(buf.as_str())) {
                return None;
            }
            if let Some(hit) = self.probe_extensions(buf) {
                return hit;
            }
        }

        None
    }

    /// Probe `DEFAULT_EXTENSIONS` in exact order by appending to `buf` and truncating back.
    /// Returns `Some(Some(idx))` on a source hit, `Some(None)` if a higher-priority non-source
    /// file (`.json`/`.node`) exists (caller must bail to `oxc_resolver`), or `None` if no
    /// extension matched.
    fn probe_extensions(&self, buf: &mut String) -> Option<Option<usize>> {
        const BEFORE_NON_SOURCE: &[&str] =
            &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
        const NON_SOURCE: &[&str] = &[".json", ".node"];
        const AFTER_NON_SOURCE: &[&str] = &[
            ".vue", ".svelte", ".astro", ".mdx", ".d.ts", ".d.mts", ".d.cts",
        ];

        let base_len = buf.len();
        for &ext in BEFORE_NON_SOURCE {
            buf.push_str(ext);
            let hit = self
                .paths
                .get(str_path_lookup(buf.as_str()))
                .copied()
                .flatten();
            buf.truncate(base_len);
            if let Some(idx) = hit {
                return Some(Some(idx));
            }
        }
        for &ext in NON_SOURCE {
            buf.push_str(ext);
            let exists = self.other_files.contains(str_path_lookup(buf.as_str()));
            buf.truncate(base_len);
            if exists {
                return Some(None);
            }
        }
        for &ext in AFTER_NON_SOURCE {
            buf.push_str(ext);
            let hit = self
                .paths
                .get(str_path_lookup(buf.as_str()))
                .copied()
                .flatten();
            buf.truncate(base_len);
            if let Some(idx) = hit {
                return Some(Some(idx));
            }
        }
        None
    }
}

enum DepResolution {
    /// Fast-path hit on a known local node in `Discoverer::nodes` (always `DepKinds::LOCAL`).
    KnownLocal(u32),
    /// Full resolution from `oxc_resolver`.
    Resolved(Resolved),
}

struct OwnedProcessed {
    deps: Vec<(RawDependency, DepResolution, UsedNames)>,
    file_suppressions: Vec<String>,
    parse_error: Option<String>,
    /// Only with `ExtractOptions::symbols`, pre-sorted by name (stable).
    exports: Vec<ExportFact>,
}

enum Processed {
    Owned(OwnedProcessed),
    Reused {
        cached: Arc<CachedFile>,
        /// Symbols kept only for Head's freeze when Base does not need symbols.
        own_exports: Vec<ExportFact>,
        own_used: Vec<UsedNames>,
    },
}

enum OutTargets {
    /// Node has not been expanded yet (e.g. not followed, cut off by `max_depth`, or never reached).
    Unexpanded,
    /// Expanded with every dependency in `OwnedProcessed::deps` being `DepResolution::KnownLocal`.
    InlineKnownLocal,
    /// Expanded with explicit target node indices (`NO_TARGET` means skipped/unresolved).
    Explicit(Vec<u32>),
}

#[derive(PartialEq, Eq, Hash, Clone)]
enum NodeKey {
    Path(PathBuf),
    Core(String),
}

struct Node {
    key: NodeKey,
    kind: ModuleKind,
    rel: String,
    /// Smallest number of hops from an entry seen so far.
    depth: u32,
    not_followed: bool,
    spawned: bool,
    /// Resolved targets, filled when the file has been expanded.
    out: OutTargets,
    processed: Option<Processed>,
}

const NO_TARGET: u32 = u32::MAX;

enum Work {
    Spawn(usize),
    Expand(usize),
}

struct Discovered {
    nodes: Vec<Node>,
}

const INITIAL_SOURCE_BUF_CAP: usize = 64 * 1024;
const MACOS_IO_THREADS: usize = 4;
const IO_BATCH_SIZE: usize = 32;
const MAX_IN_FLIGHT_BATCHES: usize = 16;

thread_local! {
    static ALLOC: RefCell<Allocator> = RefCell::new(Allocator::default());
    static SOURCE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static RESOLVE_PATH_BUF: RefCell<String> = const { RefCell::new(String::new()) };
}

struct BatchSemaphore {
    permits: Mutex<usize>,
    available: Condvar,
}

struct BatchPermit<'a> {
    sem: &'a BatchSemaphore,
}

impl BatchSemaphore {
    fn new(max_permits: usize) -> Self {
        Self {
            permits: Mutex::new(max_permits),
            available: Condvar::new(),
        }
    }

    fn acquire(&self) -> BatchPermit<'_> {
        let mut count = self.permits.lock().unwrap_or_else(|e| e.into_inner());
        while *count == 0 {
            count = self
                .available
                .wait(count)
                .unwrap_or_else(|e| e.into_inner());
        }
        *count -= 1;
        BatchPermit { sem: self }
    }
}

impl Drop for BatchPermit<'_> {
    fn drop(&mut self) {
        let mut count = self.sem.permits.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        self.sem.available.notify_one();
    }
}

/// Read `path` as UTF-8 into a reusable byte buffer without `fstat` syscalls or `unsafe`.
fn read_file_into<'a>(path: &Path, buf: &'a mut Vec<u8>) -> std::io::Result<&'a str> {
    if buf.len() < INITIAL_SOURCE_BUF_CAP {
        buf.resize(INITIAL_SOURCE_BUF_CAP, 0);
    }
    let mut f = std::fs::File::open(path)?;
    let mut len = 0usize;
    loop {
        if len == buf.len() {
            let new_len = buf.len().saturating_mul(2);
            buf.resize(new_len, 0);
        }
        match f.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    std::str::from_utf8(&buf[..len])
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Append `path`'s raw bytes into `data[*used..]` without `fstat` syscalls or `unsafe`,
/// advancing `*used` and returning the `(start, end)` byte range.
fn read_file_into_batch(
    path: &Path,
    data: &mut Vec<u8>,
    used: &mut usize,
) -> std::io::Result<(usize, usize)> {
    let start = *used;
    let mut f = std::fs::File::open(path)?;
    let mut len = start;
    loop {
        if len == data.len() {
            let new_len = data.len().saturating_mul(2).max(INITIAL_SOURCE_BUF_CAP);
            data.resize(new_len, 0);
        }
        match f.read(&mut data[len..]) {
            Ok(0) => {
                *used = len;
                return Ok((start, len));
            }
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn process_source(
    resolver: &Resolver,
    extract_opts: &oxcruise_extract::ExtractOptions,
    local_index: Option<&LocalIndex<'_>>,
    path: &Path,
    source_res: std::io::Result<&str>,
) -> Processed {
    let text = match source_res {
        Ok(text) => text,
        Err(e) => {
            return Processed::Owned(OwnedProcessed {
                deps: vec![],
                file_suppressions: vec![],
                parse_error: Some(e.to_string()),
                exports: vec![],
            });
        }
    };
    let facts = ALLOC.with(|a| {
        let mut a = a.borrow_mut();
        a.reset();
        extract(path, text, extract_opts, &a)
    });
    let mut dep_used = if extract_opts.symbols {
        used_names_for_deps(&facts.deps, &facts.imports).into_iter()
    } else {
        Vec::new().into_iter()
    };
    let mut file_manifest: Option<Option<Arc<Manifest>>> = None;
    let from_dir = path.parent().unwrap_or(path);
    let deps = RESOLVE_PATH_BUF.with(|path_buf_cell| {
        let mut path_buf = path_buf_cell.borrow_mut();
        facts
            .deps
            .into_iter()
            .map(|d| {
                let used = dep_used.next().unwrap_or(UsedNames::All);
                if let Some(idx_lookup) = local_index
                    && let Some(node_idx) =
                        idx_lookup.resolve_relative(from_dir, &d.specifier, &mut path_buf)
                {
                    return (d, DepResolution::KnownLocal(node_idx as u32), used);
                }
                // Node picks `require` vs `import` conditions by how the dependency is written.
                let mode = if d.module_system == ModuleSystem::Cjs {
                    ResolveMode::Cjs
                } else {
                    ResolveMode::Esm
                };
                let manifest = if !d.specifier.starts_with(['.', '/']) {
                    Some(
                        file_manifest
                            .get_or_insert_with(|| resolver.nearest_manifest(from_dir))
                            .as_deref(),
                    )
                } else {
                    None
                };
                let r = resolver.resolve_with_manifest(path, &d.specifier, mode, manifest);
                (d, DepResolution::Resolved(r), used)
            })
            .collect()
    });
    let mut file_suppressions = vec![];
    for s in &facts.file_suppressions {
        if s.rules.is_empty() {
            file_suppressions.push("*".to_string());
        } else {
            file_suppressions.extend(s.rules.iter().cloned());
        }
    }
    let mut exports = if extract_opts.symbols {
        facts.exports
    } else {
        vec![]
    };
    // Pre-sort on worker thread (stable) so `Graph::build` can skip sorting single-threaded.
    if exports.len() > 1 {
        exports.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Processed::Owned(OwnedProcessed {
        deps,
        file_suppressions,
        parse_error: facts.parse_error,
        exports,
    })
}

fn process(
    resolver: &Resolver,
    extract_opts: &oxcruise_extract::ExtractOptions,
    local_index: Option<&LocalIndex<'_>>,
    overlay: Option<&OverlayFs>,
    reuse: Option<&CruiseReuseCache>,
    invalidation: Option<&ReuseInvalidation<'_>>,
    path: &Path,
) -> Processed {
    if let Some(cache) = reuse
        && overlay.is_none_or(|ov| !ov.files.contains_key(path))
        && let Some(cached) = cache.files.get(path)
        && (!extract_opts.symbols || cached.extracted_symbols)
    {
        let dep_reusable = |head_res: &Resolved| -> bool {
            if let Some(ov) = overlay {
                !ov.resolve_config_changed
                    && match &head_res.target {
                        Target::Core(_) | Target::Skip | Target::Npm { .. } => true,
                        Target::Local(p) => {
                            !ov.absent.contains(p.as_path()) && !ov.may_collide_with_deleted(p)
                        }
                        Target::Unresolved(_) => false,
                    }
            } else if let Some(inv) = invalidation {
                !inv.resolve_config_changed
                    && match &head_res.target {
                        Target::Core(_) | Target::Skip | Target::Npm { .. } => true,
                        Target::Local(p) => !inv.deleted.contains(p.as_path()),
                        Target::Unresolved(_) => false,
                    }
            } else {
                false
            }
        };
        if cached.deps.iter().all(|(_, r, _)| dep_reusable(r)) {
            return Processed::Reused {
                cached: Arc::clone(cached),
                own_exports: vec![],
                own_used: vec![],
            };
        }
        let mut file_manifest: Option<Option<Arc<Manifest>>> = None;
        let from_dir = path.parent().unwrap_or(path);
        let deps = cached
            .deps
            .iter()
            .map(|(dep, head_res, head_used)| {
                let resolved = if dep_reusable(head_res) {
                    head_res.clone()
                } else {
                    let mode = if dep.module_system == ModuleSystem::Cjs {
                        ResolveMode::Cjs
                    } else {
                        ResolveMode::Esm
                    };
                    let manifest = if !dep.specifier.starts_with(['.', '/']) {
                        Some(
                            file_manifest
                                .get_or_insert_with(|| resolver.nearest_manifest(from_dir))
                                .as_deref(),
                        )
                    } else {
                        None
                    };
                    resolver.resolve_with_manifest(path, &dep.specifier, mode, manifest)
                };
                let used = if extract_opts.symbols {
                    head_used.clone()
                } else {
                    UsedNames::All
                };
                (dep.clone(), DepResolution::Resolved(resolved), used)
            })
            .collect();
        let exports = if extract_opts.symbols {
            cached.exports.clone()
        } else {
            vec![]
        };
        return Processed::Owned(OwnedProcessed {
            deps,
            file_suppressions: cached.file_suppressions.clone(),
            parse_error: cached.parse_error.clone(),
            exports,
        });
    }

    if let Some(ov_res) = overlay.and_then(|ov| ov.read_str(path)) {
        process_source(resolver, extract_opts, local_index, path, ov_res)
    } else {
        SOURCE_BUF.with(|buf_cell| {
            let mut buf = buf_cell.borrow_mut();
            let source_res = read_file_into(path, &mut buf);
            process_source(resolver, extract_opts, local_index, path, source_res)
        })
    }
}

/// Decouple bounded file I/O from parallel CPU parsing/extraction/resolution on macOS,
/// avoiding XNU VFS kernel spinlock contention when the rayon pool has more than 4 threads.
fn discover_initial_batched(
    initial: &[usize],
    nodes: &[Node],
    resolver: &Resolver,
    extract_opts: &oxcruise_extract::ExtractOptions,
    local_index: Option<&LocalIndex<'_>>,
    pool: &rayon::ThreadPool,
) -> Vec<(usize, Processed)> {
    let sem = BatchSemaphore::new(MAX_IN_FLIGHT_BATCHES);
    let (done_tx, done_rx) = mpsc::channel::<std::thread::Result<Vec<(usize, Processed)>>>();
    let mut results: Vec<(usize, Processed)> = Vec::with_capacity(initial.len());
    let mut panic_payload: Option<Box<dyn std::any::Any + Send>> = None;

    let chunk_len = initial.len().div_ceil(MACOS_IO_THREADS);

    pool.scope(|pool_scope| {
        std::thread::scope(|io_scope| {
            for slice in initial.chunks(chunk_len) {
                let done_tx = done_tx.clone();
                let sem_ref = &sem;
                io_scope.spawn(move || {
                    for batch_indices in slice.chunks(IO_BATCH_SIZE) {
                        let permit = sem_ref.acquire();
                        let mut data = vec![0u8; INITIAL_SOURCE_BUF_CAP];
                        let mut used = 0usize;
                        let mut entries = Vec::with_capacity(batch_indices.len());
                        for &idx in batch_indices {
                            let NodeKey::Path(path) = &nodes[idx].key else {
                                unreachable!("initial entries are paths");
                            };
                            let range_res = read_file_into_batch(path, &mut data, &mut used);
                            entries.push((idx, range_res));
                        }
                        let tx = done_tx.clone();
                        pool_scope.spawn(move |_| {
                            let batch_res = catch_unwind(AssertUnwindSafe(|| {
                                let mut out = Vec::with_capacity(entries.len());
                                for (idx, range_res) in entries {
                                    let NodeKey::Path(path) = &nodes[idx].key else {
                                        unreachable!("initial entries are paths");
                                    };
                                    let source_res = range_res.and_then(|(start, end)| {
                                        std::str::from_utf8(&data[start..end]).map_err(|e| {
                                            std::io::Error::new(std::io::ErrorKind::InvalidData, e)
                                        })
                                    });
                                    out.push((
                                        idx,
                                        process_source(
                                            resolver,
                                            extract_opts,
                                            local_index,
                                            path,
                                            source_res,
                                        ),
                                    ));
                                }
                                out
                            }));
                            drop(data);
                            drop(permit);
                            let _ = tx.send(batch_res);
                        });
                    }
                });
            }
        });
        drop(done_tx);
        for batch_res in done_rx {
            match batch_res {
                Ok(batch) => results.extend(batch),
                Err(payload) => {
                    if panic_payload.is_none() {
                        panic_payload = Some(payload);
                    }
                }
            }
        }
    });

    if let Some(payload) = panic_payload {
        resume_unwind(payload);
    }
    results
}

/// Attach [`UsedNames`] directly to each dependency in `deps` from `imports`, avoiding a
/// per-file `FxHashMap` when `imports.len() <= 16` and moving without cloning when a specifier
/// appears once in `deps`.
fn used_names_for_deps(deps: &[RawDependency], imports: &[ImportFact]) -> Vec<UsedNames> {
    if imports.is_empty() {
        return deps
            .iter()
            .map(|d| {
                if is_static_es(d) {
                    UsedNames::none()
                } else {
                    UsedNames::All
                }
            })
            .collect();
    }

    let accumulate = |slot: &mut Option<Vec<Box<str>>>, i: &ImportFact| {
        let Some(list) = slot else { return };
        let members = match &i.refs {
            UsedRefs::Members(m) if !m.is_empty() => Some(m),
            _ => None,
        };
        match (i.imported.as_str(), members) {
            // a namespace nobody narrowed, or never mentioned: any export may be read
            ("*", None) => *slot = None,
            ("*", Some(m)) => list.extend(m.iter().map(|s| s.as_str().into())),
            (name, None) => {
                list.push(name.into());
            }
            (name, Some(m)) => {
                list.extend(m.iter().map(|m| format!("{name}.{m}").into_boxed_str()))
            }
        }
    };

    let finish = |list: Option<Vec<Box<str>>>| -> UsedNames {
        match list {
            None => UsedNames::All,
            Some(mut list) => {
                if list.len() > 1 {
                    list.sort_unstable();
                    list.dedup();
                }
                UsedNames::Names(list.into_boxed_slice())
            }
        }
    };

    if imports.len() <= 16 {
        let mut acc: Vec<(&str, Option<Vec<Box<str>>>)> = Vec::with_capacity(imports.len());
        for i in imports {
            let spec = i.specifier.as_str();
            let slot = if let Some((_, s)) = acc.iter_mut().find(|(k, _)| *k == spec) {
                s
            } else {
                acc.push((spec, Some(Vec::new())));
                &mut acc.last_mut().unwrap().1
            };
            accumulate(slot, i);
        }
        let mut finalized: Vec<(&str, Option<UsedNames>, u32)> = acc
            .into_iter()
            .map(|(spec, list)| (spec, Some(finish(list)), 0))
            .collect();
        for d in deps {
            if is_static_es(d)
                && let Some((_, _, count)) = finalized
                    .iter_mut()
                    .find(|(k, _, _)| *k == d.specifier.as_str())
            {
                *count += 1;
            }
        }
        deps.iter()
            .map(|d| {
                if !is_static_es(d) {
                    return UsedNames::All;
                }
                if let Some((_, used, rem)) = finalized
                    .iter_mut()
                    .find(|(k, _, _)| *k == d.specifier.as_str())
                {
                    *rem -= 1;
                    if *rem == 0 {
                        used.take().unwrap_or_else(UsedNames::none)
                    } else {
                        used.as_ref().cloned().unwrap_or_else(UsedNames::none)
                    }
                } else {
                    UsedNames::none()
                }
            })
            .collect()
    } else {
        let mut acc: FxHashMap<&str, Option<Vec<Box<str>>>> = FxHashMap::default();
        for i in imports {
            let slot = acc
                .entry(i.specifier.as_str())
                .or_insert_with(|| Some(Vec::new()));
            accumulate(slot, i);
        }
        let mut finalized: FxHashMap<&str, (Option<UsedNames>, u32)> = acc
            .into_iter()
            .map(|(spec, list)| (spec, (Some(finish(list)), 0)))
            .collect();
        for d in deps {
            if is_static_es(d)
                && let Some((_, count)) = finalized.get_mut(d.specifier.as_str())
            {
                *count += 1;
            }
        }
        deps.iter()
            .map(|d| {
                if !is_static_es(d) {
                    return UsedNames::All;
                }
                if let Some((used, rem)) = finalized.get_mut(d.specifier.as_str()) {
                    *rem -= 1;
                    if *rem == 0 {
                        used.take().unwrap_or_else(UsedNames::none)
                    } else {
                        used.as_ref().cloned().unwrap_or_else(UsedNames::none)
                    }
                } else {
                    UsedNames::none()
                }
            })
            .collect()
    }
}

/// Whether a dependency can only be a static ES `import`/`export` statement, the one form whose
/// used names are known.
fn is_static_es(dep: &RawDependency) -> bool {
    let other = DepKinds::SYNTAX_ANY
        .difference(DepKinds::IMPORT | DepKinds::EXPORT)
        .union(DepKinds::JSDOC)
        .union(DepKinds::JSDOC_BRACKET_IMPORT)
        .union(DepKinds::JSDOC_IMPORT_TAG);
    dep.module_system == ModuleSystem::Esm
        && dep.kinds.intersects(DepKinds::IMPORT | DepKinds::EXPORT)
        && !dep.kinds.intersects(other)
}

/// The graph is built on the calling thread, which sleeps while the pool parses; only the
/// parse-and-resolve jobs run on the pool.
#[allow(clippy::too_many_arguments)]
fn discover(
    opts: &CruiseOptions,
    resolver: &Resolver,
    pool: &rayon::ThreadPool,
    entries: Vec<PathBuf>,
    walk_meta: Option<WalkMeta>,
    overlay: Option<&OverlayFs>,
    reuse: Option<&CruiseReuseCache>,
    invalidation: Option<&ReuseInvalidation<'_>>,
) -> Discovered {
    let mut extract_opts = opts.extract.clone();
    if !extract_opts.symbols {
        extract_opts.skip_bindings = true;
    }
    let extract_opts = &extract_opts;

    let mut g = Discoverer {
        opts,
        resolver,
        nodes: Vec::with_capacity(entries.len().saturating_mul(2)),
        cores: FxHashMap::default(),
        paths: FxHashMap::with_capacity_and_hasher(
            entries.len().saturating_mul(2),
            Default::default(),
        ),
        pending: 0,
    };

    let mut queue: Vec<Work> = Vec::with_capacity(entries.len());
    let mut initial: Vec<usize> = Vec::with_capacity(entries.len());
    for e in entries {
        let idx = if let Some(&Some(existing)) = g.paths.get(path_lookup(e.as_path())) {
            existing
        } else {
            let rel = resolver.relative(&e);
            let not_followed =
                !oxcruise_extract::is_source_path(&e) || opts.do_not_follow.is_match(&rel);
            let idx = g.push_path_node(e.clone(), ModuleKind::Local, rel);
            g.paths.insert(PathKey(e), Some(idx));
            // doNotFollow also holds for entries: they are kept, but not explored.
            g.nodes[idx].not_followed = not_followed;
            idx
        };
        if g.nodes[idx].depth > 0 {
            g.nodes[idx].depth = 0;
            if g.wants_exploring(idx, 0) && !g.nodes[idx].spawned {
                g.nodes[idx].spawned = true;
                initial.push(idx);
            }
        }
    }

    // Process the entire initial entry batch with rayon work-stealing (no per-file channel traffic).
    if !initial.is_empty() {
        let local_index =
            walk_meta.and_then(|meta| LocalIndex::try_new(opts, &g.paths, meta, overlay));
        let local_index_ref = local_index.as_ref();
        let nodes_ref = &g.nodes;
        let use_batched_io = cfg!(target_os = "macos")
            && overlay.is_none()
            && reuse.is_none()
            && pool.current_num_threads() > 4
            && initial.len() >= 256;
        let results: Vec<(usize, Processed)> = if use_batched_io {
            discover_initial_batched(
                &initial,
                nodes_ref,
                resolver,
                extract_opts,
                local_index_ref,
                pool,
            )
        } else {
            pool.install(|| {
                initial
                    .par_iter()
                    .map(|&idx| {
                        let NodeKey::Path(path) = &nodes_ref[idx].key else {
                            unreachable!("initial entries are paths");
                        };
                        (
                            idx,
                            process(
                                resolver,
                                extract_opts,
                                local_index_ref,
                                overlay,
                                reuse,
                                invalidation,
                                path,
                            ),
                        )
                    })
                    .collect()
            })
        };
        for (idx, processed) in results {
            g.nodes[idx].processed = Some(processed);
        }
        for &idx in &initial {
            queue.push(Work::Expand(idx));
        }
    }

    let (tx, rx) = mpsc::channel::<(usize, std::thread::Result<Processed>)>();

    let g = pool.in_place_scope(move |scope| {
        let drain = |g: &mut Discoverer, q: &mut Vec<Work>| {
            while let Some(w) = q.pop() {
                match w {
                    Work::Expand(idx) => g.expand(idx, q),
                    Work::Spawn(idx) => {
                        let NodeKey::Path(path) = g.nodes[idx].key.clone() else {
                            continue;
                        };
                        g.pending += 1;
                        let tx = tx.clone();
                        scope.spawn(move |_| {
                            let done = catch_unwind(AssertUnwindSafe(|| {
                                process(
                                    resolver,
                                    extract_opts,
                                    None,
                                    overlay,
                                    reuse,
                                    invalidation,
                                    &path,
                                )
                            }));
                            let _ = tx.send((idx, done));
                        });
                    }
                }
            }
        };
        drain(&mut g, &mut queue);

        while g.pending > 0 {
            let Ok((idx, done)) = rx.recv() else {
                break;
            };
            g.pending -= 1;
            // a panic in a worker is re-raised here rather than leaving us waiting for it
            let processed = done.unwrap_or_else(|payload| resume_unwind(payload));
            g.nodes[idx].processed = Some(processed);
            queue.push(Work::Expand(idx));
            // Drain any additional completed workers before expanding/spawning.
            while let Ok((idx, done)) = rx.try_recv() {
                g.pending -= 1;
                let processed = done.unwrap_or_else(|payload| resume_unwind(payload));
                g.nodes[idx].processed = Some(processed);
                queue.push(Work::Expand(idx));
            }
            drain(&mut g, &mut queue);
        }
        g
    });
    Discovered { nodes: g.nodes }
}

struct Discoverer<'a> {
    opts: &'a CruiseOptions,
    resolver: &'a Resolver,
    nodes: Vec<Node>,
    cores: FxHashMap<String, usize>,
    /// Files seen as dependency targets, so a repeated one costs a lookup and nothing else;
    /// `None` is a file the `ignore` patterns drop.
    paths: FxHashMap<PathKey, Option<usize>>,
    pending: usize,
}

impl Discoverer<'_> {
    fn push_path_node(&mut self, path: PathBuf, kind: ModuleKind, rel: String) -> usize {
        let i = self.nodes.len();
        self.nodes.push(Node {
            key: NodeKey::Path(path),
            kind,
            rel,
            depth: u32::MAX,
            not_followed: false,
            spawned: false,
            out: OutTargets::Unexpanded,
            processed: None,
        });
        i
    }

    fn core_node(&mut self, name: &str) -> usize {
        if let Some(&i) = self.cores.get(name) {
            return i;
        }
        let i = self.nodes.len();
        self.cores.insert(name.to_string(), i);
        self.nodes.push(Node {
            key: NodeKey::Core(name.to_string()),
            kind: ModuleKind::Builtin,
            rel: name.to_string(),
            depth: u32::MAX,
            not_followed: false,
            spawned: false,
            out: OutTargets::Unexpanded,
            processed: None,
        });
        i
    }

    fn wants_exploring(&self, idx: usize, depth: u32) -> bool {
        let n = &self.nodes[idx];
        n.kind == ModuleKind::Local
            && !n.not_followed
            && self.opts.max_depth.is_none_or(|m| depth < m)
    }

    /// Record that `idx` is reachable in `depth` hops. Queues parsing or
    /// expansion when this is news (first visit, or a shorter path to a node
    /// that was previously cut off by `max_depth`).
    fn reach(&mut self, idx: usize, depth: u32, queue: &mut Vec<Work>) {
        if self.nodes[idx].depth <= depth {
            return;
        }
        self.nodes[idx].depth = depth;
        if !self.wants_exploring(idx, depth) {
            return;
        }
        if self.nodes[idx].processed.is_some() {
            queue.push(Work::Expand(idx));
        } else if !self.nodes[idx].spawned {
            self.nodes[idx].spawned = true;
            queue.push(Work::Spawn(idx));
        }
    }

    /// Turn a processed file's resolved dependencies into nodes, and follow them.
    fn expand(&mut self, idx: usize, queue: &mut Vec<Work>) {
        let depth = self.nodes[idx].depth;
        if matches!(self.nodes[idx].out, OutTargets::Unexpanded) {
            let all_known_local = matches!(
                self.nodes[idx].processed,
                Some(Processed::Owned(ref p))
                    if p.deps
                        .iter()
                        .all(|(_, r, _)| matches!(r, DepResolution::KnownLocal(_)))
            );
            if all_known_local {
                self.nodes[idx].out = OutTargets::InlineKnownLocal;
                if !self.wants_exploring(idx, depth) {
                    return;
                }
                self.reach_inline_known_local(idx, depth + 1, queue);
                return;
            }
            // taken out so `target_node` can borrow `self`
            let processed = self.nodes[idx]
                .processed
                .take()
                .expect("expand needs a processed file");
            let out: Vec<u32> = match &processed {
                Processed::Owned(p) => p
                    .deps
                    .iter()
                    .map(|(_, r, _)| match r {
                        DepResolution::KnownLocal(t) => *t,
                        DepResolution::Resolved(r) => {
                            self.target_node(r).map_or(NO_TARGET, |t| t as u32)
                        }
                    })
                    .collect(),
                Processed::Reused { cached, .. } => cached
                    .deps
                    .iter()
                    .map(|(_, r, _)| self.target_node(r).map_or(NO_TARGET, |t| t as u32))
                    .collect(),
            };
            self.nodes[idx].processed = Some(processed);
            self.nodes[idx].out = OutTargets::Explicit(out);
        }
        if !self.wants_exploring(idx, depth) {
            return;
        }
        match &self.nodes[idx].out {
            OutTargets::Unexpanded => unreachable!("out was initialized above"),
            OutTargets::InlineKnownLocal => {
                self.reach_inline_known_local(idx, depth + 1, queue);
            }
            OutTargets::Explicit(out) => {
                let out_len = out.len();
                for k in 0..out_len {
                    let OutTargets::Explicit(ref out) = self.nodes[idx].out else {
                        unreachable!();
                    };
                    let t = out[k];
                    if t != NO_TARGET {
                        self.reach(t as usize, depth + 1, queue);
                    }
                }
            }
        }
    }

    fn reach_inline_known_local(&mut self, idx: usize, next_depth: u32, queue: &mut Vec<Work>) {
        let needs_reach = match self.nodes[idx].processed {
            Some(Processed::Owned(ref p)) => p.deps.iter().any(|(_, r, _)| {
                matches!(*r, DepResolution::KnownLocal(t) if self.nodes[t as usize].depth > next_depth)
            }),
            _ => false,
        };
        if !needs_reach {
            return;
        }
        let processed = self.nodes[idx]
            .processed
            .take()
            .expect("InlineKnownLocal requires processed file");
        if let Processed::Owned(ref p) = processed {
            for (_, r, _) in &p.deps {
                if let DepResolution::KnownLocal(t) = *r {
                    self.reach(t as usize, next_depth, queue);
                }
            }
        }
        self.nodes[idx].processed = Some(processed);
    }

    /// Node for a resolved dependency, or `None` if the filters drop it.
    fn target_node(&mut self, r: &Resolved) -> Option<usize> {
        let opts = self.opts;
        let keep = |rel: &str| !opts.ignore.is_match(rel);
        match &r.target {
            Target::Skip => None,
            Target::Core(name) => keep(name).then(|| self.core_node(name)),
            // Unresolved specifiers become leaf modules in `freeze`.
            Target::Unresolved(_) => None,
            Target::Local(p) => {
                if let Some(&known) = self.paths.get(path_lookup(p.as_path())) {
                    return known;
                }
                let rel = self.resolver.relative(p);
                if !keep(&rel) {
                    self.paths.insert(PathKey(p.clone()), None);
                    return None;
                }
                let not_followed =
                    !oxcruise_extract::is_parseable_path(p) || opts.do_not_follow.is_match(&rel);
                let i = self.push_path_node(p.clone(), ModuleKind::Local, rel);
                if not_followed {
                    self.nodes[i].not_followed = true;
                }
                self.paths.insert(PathKey(p.clone()), Some(i));
                Some(i)
            }
            Target::Npm { path, .. } => {
                if let Some(&known) = self.paths.get(path_lookup(path.as_path())) {
                    return known;
                }
                let rel = self.resolver.relative(path);
                if !keep(&rel) {
                    self.paths.insert(PathKey(path.clone()), None);
                    return None;
                }
                // node_modules are always leaves
                let i = self.push_path_node(path.clone(), ModuleKind::Package, rel);
                self.paths.insert(PathKey(path.clone()), Some(i));
                Some(i)
            }
        }
    }
}

fn freeze(
    opts: &CruiseOptions,
    resolver: &Resolver,
    pool: &rayon::ThreadPool,
    mut d: Discovered,
    reusable_manifests: Option<&CruiseReuseCache>,
    overlay: Option<&OverlayFs>,
) -> CruiseOutput {
    let ws = resolver.workspace();
    let mut modules: Vec<Module> = Vec::with_capacity(d.nodes.len());
    let mut spec_nodes: FxHashMap<String, u32> = FxHashMap::default();
    // `package_of` scans every workspace package, and a folder's files share the answer
    let mut package_of_dir: FxHashMap<&Path, Option<u32>> = FxHashMap::default();
    let mut edge_cap = 0usize;
    for n in &mut d.nodes {
        let mut m = Module::new(std::mem::take(&mut n.rel), n.kind);
        if let NodeKey::Path(p) = &n.key {
            m.package = match p.parent() {
                Some(dir) => *package_of_dir
                    .entry(dir)
                    .or_insert_with(|| ws.package_of(dir).map(|i| i as u32)),
                None => ws.package_of(p).map(|i| i as u32),
            };
        }
        m.not_followed = n.not_followed || (n.kind == ModuleKind::Local && n.processed.is_none());
        if let Some(p) = &mut n.processed {
            match p {
                Processed::Owned(p) => {
                    edge_cap += p.deps.len();
                    m.parse_error = p.parse_error.take();
                    m.suppressed = std::mem::take(&mut p.file_suppressions);
                }
                Processed::Reused { cached, .. } => {
                    edge_cap += cached.deps.len();
                    m.parse_error = cached.parse_error.clone();
                    m.suppressed = cached.file_suppressions.clone();
                }
            }
        }
        modules.push(m);
    }

    let manifests = if opts.manifests {
        if let Some(cache) = reusable_manifests
            && let Some(reused) = try_reuse_manifests(resolver, cache, &d, &mut modules)
        {
            reused
        } else {
            attach_manifests(opts, resolver, pool, &d, &mut modules, overlay)
        }
    } else {
        vec![]
    };

    let mut edges: Vec<Edge> = Vec::with_capacity(edge_cap);
    for (from, n) in d.nodes.iter_mut().enumerate() {
        let out = std::mem::replace(&mut n.out, OutTargets::Unexpanded);
        let Some(p) = n.processed.take() else {
            continue;
        };
        if matches!(out, OutTargets::Unexpanded) {
            continue;
        }
        match (p, out) {
            (Processed::Owned(p), OutTargets::InlineKnownLocal) => {
                let has_exports = !p.exports.is_empty();
                let has_reexports = p.exports.iter().any(|e| e.from.is_some());
                let mut leads_to: FxHashMap<String, u32> = FxHashMap::default();
                for (dep, res, used) in p.deps {
                    let DepResolution::KnownLocal(to) = res else {
                        unreachable!("InlineKnownLocal only contains KnownLocal deps");
                    };
                    let kinds = dep.kinds | DepKinds::LOCAL;
                    if has_reexports {
                        note_target(&mut leads_to, &dep, to);
                    }
                    edges.push(Edge {
                        from: ModuleId(from as u32),
                        to: ModuleId(to),
                        specifier: dep.specifier,
                        kinds,
                        module_system: dep.module_system,
                        loc: Some(dep.loc),
                        suppressed: dep.suppressed,
                        used,
                    });
                }
                if has_exports {
                    modules[from].exports = p
                        .exports
                        .into_iter()
                        .map(|e| {
                            let from = e
                                .from
                                .as_deref()
                                .and_then(|s| leads_to.get(s))
                                .map(|&t| ModuleId(t));
                            export_of(e, from)
                        })
                        .collect();
                }
            }
            (Processed::Owned(p), OutTargets::Explicit(out)) => {
                let has_exports = !p.exports.is_empty();
                let has_reexports = p.exports.iter().any(|e| e.from.is_some());
                // where each specifier of this file leads, only built when the module has re-exports
                let mut leads_to: FxHashMap<String, u32> = FxHashMap::default();
                for ((dep, res, used), target) in p.deps.into_iter().zip(out) {
                    let (to, res_kinds, is_unresolved) = match (&res, target) {
                        (DepResolution::KnownLocal(_), t) if t != NO_TARGET => {
                            (t, DepKinds::LOCAL, false)
                        }
                        (DepResolution::Resolved(r), _)
                            if matches!(r.target, Target::Unresolved(_)) =>
                        {
                            if opts.ignore.is_match(&dep.specifier) {
                                continue;
                            }
                            let to =
                                *spec_nodes.entry(dep.specifier.clone()).or_insert_with(|| {
                                    modules.push(Module::new(
                                        dep.specifier.clone(),
                                        ModuleKind::Unresolved,
                                    ));
                                    (modules.len() - 1) as u32
                                });
                            (to, r.kinds, true)
                        }
                        (DepResolution::Resolved(r), t) if t != NO_TARGET => (t, r.kinds, false),
                        _ => continue,
                    };
                    let mut kinds = dep.kinds | res_kinds;
                    if is_unresolved {
                        kinds |= DepKinds::UNKNOWN;
                    }
                    if has_reexports {
                        note_target(&mut leads_to, &dep, to);
                    }
                    edges.push(Edge {
                        from: ModuleId(from as u32),
                        to: ModuleId(to),
                        specifier: dep.specifier,
                        kinds,
                        module_system: dep.module_system,
                        loc: Some(dep.loc),
                        suppressed: dep.suppressed,
                        used,
                    });
                }
                if has_exports {
                    modules[from].exports = p
                        .exports
                        .into_iter()
                        .map(|e| {
                            let from = e
                                .from
                                .as_deref()
                                .and_then(|s| leads_to.get(s))
                                .map(|&t| ModuleId(t));
                            export_of(e, from)
                        })
                        .collect();
                }
            }
            (
                Processed::Reused {
                    cached,
                    own_exports,
                    own_used,
                },
                OutTargets::Explicit(out),
            ) => {
                let use_own_symbols = !cached.extracted_symbols;
                let has_exports = if use_own_symbols {
                    !own_exports.is_empty()
                } else {
                    !cached.exports.is_empty()
                };
                let has_reexports = if use_own_symbols {
                    own_exports.iter().any(|e| e.from.is_some())
                } else {
                    cached.exports.iter().any(|e| e.from.is_some())
                };
                let mut leads_to: FxHashMap<String, u32> = FxHashMap::default();
                let mut own_used_iter = own_used.into_iter();
                for ((dep, res, cached_used), target) in cached.deps.iter().zip(out) {
                    let own_u = own_used_iter.next();
                    let to = match (&res.target, target) {
                        (Target::Unresolved(_), _) => {
                            if opts.ignore.is_match(&dep.specifier) {
                                continue;
                            }
                            *spec_nodes.entry(dep.specifier.clone()).or_insert_with(|| {
                                modules.push(Module::new(
                                    dep.specifier.clone(),
                                    ModuleKind::Unresolved,
                                ));
                                (modules.len() - 1) as u32
                            })
                        }
                        (_, t) if t != NO_TARGET => t,
                        (_, _) => continue,
                    };
                    let mut kinds = dep.kinds | res.kinds;
                    if matches!(res.target, Target::Unresolved(_)) {
                        kinds |= DepKinds::UNKNOWN;
                    }
                    if has_reexports {
                        note_target(&mut leads_to, dep, to);
                    }
                    let used = if !opts.extract.symbols {
                        UsedNames::All
                    } else if use_own_symbols {
                        own_u.unwrap_or(UsedNames::All)
                    } else {
                        cached_used.clone()
                    };
                    edges.push(Edge {
                        from: ModuleId(from as u32),
                        to: ModuleId(to),
                        specifier: dep.specifier.clone(),
                        kinds,
                        module_system: dep.module_system,
                        loc: Some(dep.loc),
                        suppressed: dep.suppressed.clone(),
                        used,
                    });
                }
                if has_exports {
                    modules[from].exports = if use_own_symbols {
                        own_exports
                            .into_iter()
                            .map(|e| {
                                let from = e
                                    .from
                                    .as_deref()
                                    .and_then(|s| leads_to.get(s))
                                    .map(|&t| ModuleId(t));
                                export_of(e, from)
                            })
                            .collect()
                    } else {
                        cached
                            .exports
                            .iter()
                            .map(|e| {
                                let from = e
                                    .from
                                    .as_deref()
                                    .and_then(|s| leads_to.get(s))
                                    .map(|&t| ModuleId(t));
                                export_of(e.clone(), from)
                            })
                            .collect()
                    };
                }
            }
            (Processed::Reused { .. }, OutTargets::InlineKnownLocal) => {
                unreachable!("capture_cache materializes InlineKnownLocal before freeze");
            }
            (_, OutTargets::Unexpanded) => unreachable!(),
        }
    }

    CruiseOutput {
        graph: Graph::build(modules, edges),
        root: opts.root.clone(),
        workspace: ws.packages.clone(),
        manifests,
        file_tree: None,
        timings: CruiseTimings::default(),
    }
}

/// Remember where `dep` leads, for the re-exports that read from its specifier. An ES
/// `export … from` decides: another dependency on the same specifier (a `require`) may resolve to
/// another file when the package's `exports` differ by condition.
fn note_target(leads_to: &mut FxHashMap<String, u32>, dep: &RawDependency, to: u32) {
    if dep.kinds.contains(DepKinds::EXPORT) && dep.module_system == ModuleSystem::Esm {
        leads_to.insert(dep.specifier.clone(), to);
    } else {
        leads_to.entry(dep.specifier.clone()).or_insert(to);
    }
}

/// The graph's export for a fact, with the module a re-export reads from.
fn export_of(e: ExportFact, from: Option<ModuleId>) -> Export {
    Export {
        name: e.name,
        kind: e.kind,
        is_type: e.is_type,
        from,
        imported: e.imported,
        loc: e.loc.unwrap_or_default(),
        suppressed: e.suppressed,
        members: e.members,
        used_in_file: e.used_in_file,
        duplicate_of: e.duplicate_of,
        fix: e.fix,
        flags: e.flags,
        tags: e.tags,
    }
}

/// Find the `package.json` of every source module, record the index on the module and return the
/// declarations, sorted by path so the result does not depend on discovery order.
fn attach_manifests(
    opts: &CruiseOptions,
    resolver: &Resolver,
    pool: &rayon::ThreadPool,
    d: &Discovered,
    modules: &mut [Module],
    overlay: Option<&OverlayFs>,
) -> Vec<DeclaredManifest> {
    let mut manifests_found: Vec<Arc<Manifest>> = vec![];
    let mut dir_to_slot: FxHashMap<PathBuf, usize> = FxHashMap::default();
    let mut manifest_of_dir: FxHashMap<&Path, Option<usize>> = FxHashMap::default();
    let mut owner: Vec<(usize, usize)> = vec![];

    for (i, n) in d.nodes.iter().enumerate() {
        let NodeKey::Path(p) = &n.key else { continue };
        if n.kind != ModuleKind::Local {
            continue;
        }
        let Some(parent) = p.parent() else { continue };
        let slot = *manifest_of_dir.entry(parent).or_insert_with(|| {
            let m = resolver.nearest_manifest(parent)?;
            if let Some(&existing) = dir_to_slot.get(&m.dir) {
                return Some(existing);
            }
            let idx = manifests_found.len();
            dir_to_slot.insert(m.dir.clone(), idx);
            manifests_found.push(m);
            Some(idx)
        });
        if let Some(slot) = slot {
            owner.push((i, slot));
        }
    }

    let mut order: Vec<usize> = (0..manifests_found.len()).collect();
    order.sort_by(|&a, &b| manifests_found[a].dir.cmp(&manifests_found[b].dir));
    let mut remap = vec![0u32; manifests_found.len()];
    for (sorted_idx, &slot) in order.iter().enumerate() {
        remap[slot] = sorted_idx as u32;
    }
    for (node, slot) in owner {
        modules[node].manifest = Some(remap[slot]);
    }

    let sorted_manifests: Vec<&Arc<Manifest>> =
        order.iter().map(|&slot| &manifests_found[slot]).collect();

    let preloaded = opts.manifest_peers.then(|| {
        let requests: Vec<(&Path, &str)> = sorted_manifests
            .iter()
            .flat_map(|m| m.dep_names().map(move |name| (m.dir.as_path(), name)))
            .collect();
        let candidates =
            PreloadedInstalled::candidate_paths(&requests, &opts.root, resolver.workspace());
        let entries = pool.install(|| {
            candidates
                .into_par_iter()
                .map(|(pkg_json, name)| PreloadedInstalled::read_candidate(pkg_json, &name))
                .collect()
        });
        PreloadedInstalled::from_entries(entries)
    });

    // reading and scanning each file is independent; `collect` keeps the order of `sorted_manifests`
    pool.install(|| {
        sorted_manifests
            .par_iter()
            .map(|m| {
                let (mut decl, pkg_json) = resolver.declared_manifest_with_preloaded(
                    m,
                    &opts.root,
                    opts.manifest_peers,
                    opts.manifest_tool_configs,
                    preloaded.as_ref(),
                );
                if opts.manifest_tool_configs {
                    decl.tool_configs = ALLOC.with(|a| {
                        let mut alloc = a.borrow_mut();
                        crate::tool_configs::discover(
                            &m.dir,
                            &decl,
                            pkg_json.as_ref(),
                            opts.manifest_tool_config_entries,
                            overlay,
                            &mut alloc,
                        )
                    });
                }
                decl
            })
            .collect()
    })
}

/// Attempt to reuse Head's `DeclaredManifest`s when `!overlay.resolve_config_changed`, remapping each
/// local module's `manifest` index by directory lookup. Returns `None` if a base module belongs to
/// a manifest directory that Head did not visit (falling back to `attach_manifests`).
fn try_reuse_manifests(
    resolver: &Resolver,
    cache: &CruiseReuseCache,
    d: &Discovered,
    modules: &mut [Module],
) -> Option<Vec<DeclaredManifest>> {
    let mut dir_to_head: FxHashMap<&Path, usize> =
        FxHashMap::with_capacity_and_hasher(cache.manifest_dirs.len(), Default::default());
    for (idx, dir) in cache.manifest_dirs.iter().enumerate() {
        dir_to_head.insert(dir.as_path(), idx);
    }
    let mut manifest_of_dir: FxHashMap<&Path, Option<usize>> = FxHashMap::default();
    let mut used = vec![false; cache.manifests.len()];
    let mut owner: Vec<(usize, usize)> = Vec::new();

    for (i, n) in d.nodes.iter().enumerate() {
        let NodeKey::Path(p) = &n.key else { continue };
        if n.kind != ModuleKind::Local {
            continue;
        }
        let Some(parent) = p.parent() else { continue };
        let head_idx = match manifest_of_dir.get(parent) {
            Some(&cached) => cached,
            None => {
                let found = match resolver.nearest_manifest(parent) {
                    None => None,
                    Some(m) => {
                        let idx = *dir_to_head.get(m.dir.as_path())?;
                        Some(idx)
                    }
                };
                manifest_of_dir.insert(parent, found);
                found
            }
        };
        if let Some(idx) = head_idx {
            used[idx] = true;
            owner.push((i, idx));
        }
    }

    let mut out = Vec::with_capacity(cache.manifests.len());
    let mut remap = vec![0u32; cache.manifests.len()];
    for (head_idx, m) in cache.manifests.iter().enumerate() {
        if used[head_idx] {
            remap[head_idx] = out.len() as u32;
            out.push(m.clone());
        }
    }
    for (node, head_idx) in owner {
        modules[node].manifest = Some(remap[head_idx]);
    }
    Some(out)
}

#[cfg(test)]
mod overlay_cache_tests {
    use super::*;
    use crate::CruiseOptions;

    type GraphSnapshot = (Vec<(String, ModuleKind)>, Vec<(String, String, String)>);

    fn snapshot_graph(g: &Graph) -> GraphSnapshot {
        let mods = g
            .modules()
            .iter()
            .map(|m| (m.path.clone(), m.kind))
            .collect();
        let mut edges: Vec<(String, String, String)> = g
            .edges()
            .iter()
            .map(|e| {
                (
                    g.module(e.from).path.clone(),
                    g.module(e.to).path.clone(),
                    e.specifier.clone(),
                )
            })
            .collect();
        edges.sort();
        (mods, edges)
    }

    #[test]
    fn cached_base_cruise_matches_uncached_overlay_cruise() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src/foo")).unwrap();
        // Head state:
        // - src/index.ts imports ./foo (resolves to src/foo.ts, which was added in Head and shadows src/foo/index.ts)
        //   and ./unchanged (unchanged)
        // - src/unchanged.ts imports ./bar (resolves to src/bar.ts, which was modified) and ./helper (unchanged)
        // - src/helper.ts has no imports
        // - src/foo.ts (added in Head -> absent in Base)
        // - src/foo/index.ts (exists in both)
        // - src/bar.ts (modified in Head; in Base it imported ./deleted_mod)
        std::fs::write(
            root.join("src/index.ts"),
            "import './foo';\nimport './unchanged';\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/unchanged.ts"),
            "import './bar';\nimport './helper';\n",
        )
        .unwrap();
        std::fs::write(root.join("src/helper.ts"), "export const h = 1;\n").unwrap();
        std::fs::write(root.join("src/foo.ts"), "export const foo = 'head';\n").unwrap();
        std::fs::write(
            root.join("src/foo/index.ts"),
            "export const foo = 'base-dir';\n",
        )
        .unwrap();
        std::fs::write(root.join("src/bar.ts"), "export const bar = 'head';\n").unwrap();

        let mut overlay = OverlayFs::default();
        overlay.absent.insert(root.join("src/foo.ts"));
        overlay.files.insert(
            root.join("src/bar.ts"),
            Arc::from(b"import './deleted_mod';\nexport const bar = 'base';\n".as_slice()),
        );
        overlay.files.insert(
            root.join("src/deleted_mod.ts"),
            Arc::from(b"export const d = 1;\n".as_slice()),
        );
        overlay.deleted.insert(root.join("src/deleted_mod.ts"));
        overlay.finalize_deleted(&root);
        let overlay = Arc::new(overlay);

        let opts = CruiseOptions::new(&root, vec!["src".to_string()]);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        let (_head, cache) = cruise_in_pool_with_cache(&opts, &pool, false).unwrap();
        let cached_base = cruise_base_in_pool(&opts, &pool, Arc::clone(&overlay), &cache).unwrap();

        // Full uncached base cruise using the same overlay and an empty file cache.
        let empty_cache = CruiseReuseCache {
            expanded: cache.expanded.clone(),
            workspace: cache.workspace.clone(),
            manifests: vec![],
            manifest_dirs: vec![],
            manifest_peers: false,
            manifest_tool_configs: false,
            files: FxHashMap::default(),
        };
        let uncached_base =
            cruise_base_in_pool(&opts, &pool, Arc::clone(&overlay), &empty_cache).unwrap();

        assert_eq!(
            snapshot_graph(&cached_base.graph),
            snapshot_graph(&uncached_base.graph)
        );
        // Verify Base resolved `./foo` to `src/foo/index.ts` and followed `./deleted_mod`
        let (mods, edges) = snapshot_graph(&cached_base.graph);
        assert!(mods.iter().any(|(p, _)| p == "src/foo/index.ts"));
        assert!(!mods.iter().any(|(p, _)| p == "src/foo.ts"));
        assert!(mods.iter().any(|(p, _)| p == "src/deleted_mod.ts"));
        assert!(
            edges
                .iter()
                .any(|(f, t, _)| f == "src/index.ts" && t == "src/foo/index.ts")
        );
        assert!(
            edges
                .iter()
                .any(|(f, t, _)| f == "src/bar.ts" && t == "src/deleted_mod.ts")
        );
    }

    #[test]
    fn base_cruise_populates_patched_file_tree_when_requested() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/keep.ts"), "export const k = 1;\n").unwrap();
        std::fs::write(root.join("src/added.ts"), "export const a = 1;\n").unwrap();

        let mut overlay = OverlayFs::default();
        overlay.absent.insert(root.join("src/added.ts"));
        overlay.deleted_paths.insert(root.join("src/old.css"));
        overlay.finalize_deleted(&root);
        let overlay = Arc::new(overlay);

        let mut opts = CruiseOptions::new(&root, vec!["src".to_string()]);
        opts.file_tree = true;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        let (_head, cache) = cruise_in_pool_with_cache(&opts, &pool, false).unwrap();
        let base = cruise_base_in_pool(&opts, &pool, overlay, &cache).unwrap();
        let tree = base
            .file_tree
            .expect("cruise_base_in_pool must build file_tree when opts.file_tree is true");
        let files = tree.files();
        assert!(files.iter().any(|p| p == "src/keep.ts"), "{files:?}");
        assert!(files.iter().any(|p| p == "src/old.css"), "{files:?}");
        assert!(!files.iter().any(|p| p == "src/added.ts"), "{files:?}");
    }

    #[test]
    fn incremental_cruise_matches_fresh_cruise_after_edits_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/index.ts"),
            "import { a } from './a';\nconsole.log(a);\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/a.ts"),
            "export const a = 1;\nexport const dead = 2;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/unused.ts"), "export const u = 1;\n").unwrap();

        let mut opts = CruiseOptions::new(&root, vec!["src".to_string()]);
        opts.extract.symbols = true;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        let (_first, cache) = cruise_in_pool_with_cache(&opts, &pool, true).unwrap();

        // Simulate a fix pass: edit `src/a.ts` (remove `export`) and delete `src/unused.ts`.
        std::fs::write(
            root.join("src/a.ts"),
            "export const a = 1;\nconst dead = 2;\n",
        )
        .unwrap();
        std::fs::remove_file(root.join("src/unused.ts")).unwrap();

        let modified = FxHashSet::from_iter([root.join("src/a.ts")]);
        let deleted = FxHashSet::from_iter([root.join("src/unused.ts")]);
        let (inc, _next_cache) = cruise_incremental_in_pool(
            &opts, &pool, cache, &modified, &deleted, false, false, true,
        )
        .unwrap();
        let fresh = cruise_in_pool(&opts, &pool).unwrap();

        assert_eq!(snapshot_graph(&inc.graph), snapshot_graph(&fresh.graph));
        let inc_exports: Vec<&str> = inc
            .graph
            .module(inc.graph.find("src/a.ts").unwrap())
            .exports
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(inc_exports, vec!["a"]);
    }

    #[test]
    fn incremental_cruise_refreshes_entries_when_gitignore_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/index.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(root.join("src/dead.ts"), "export const d = 1;\n").unwrap();

        let opts = CruiseOptions::new(&root, vec!["src".to_string()]);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        let (first, cache) = cruise_in_pool_with_cache(&opts, &pool, false).unwrap();
        assert!(first.graph.find("src/dead.ts").is_some());

        // Adding `src/dead.ts` to `.gitignore` excludes it on the next incremental pass.
        std::fs::write(root.join(".gitignore"), "src/dead.ts\n").unwrap();
        let modified = FxHashSet::from_iter([root.join(".gitignore")]);
        let (ignored, cache) = cruise_incremental_in_pool(
            &opts,
            &pool,
            cache,
            &modified,
            &FxHashSet::default(),
            true,
            false,
            false,
        )
        .unwrap();
        assert!(ignored.graph.find("src/dead.ts").is_none());

        // Removing the `.gitignore` entry brings `src/dead.ts` back.
        std::fs::write(root.join(".gitignore"), "").unwrap();
        let (restored, _cache) = cruise_incremental_in_pool(
            &opts,
            &pool,
            cache,
            &modified,
            &FxHashSet::default(),
            true,
            false,
            false,
        )
        .unwrap();
        assert!(restored.graph.find("src/dead.ts").is_some());
    }
}

#[cfg(test)]
mod local_index_tests {
    use super::*;
    use crate::CruiseOptions;

    type EdgeSnap = (String, String, String, DepKinds);
    type GraphSnap = (Vec<(String, ModuleKind)>, Vec<EdgeSnap>);

    fn snapshot(g: &Graph) -> GraphSnap {
        let mods = g
            .modules()
            .iter()
            .map(|m| (m.path.clone(), m.kind))
            .collect();
        let mut edges: Vec<EdgeSnap> = g
            .edges()
            .iter()
            .map(|e| {
                (
                    g.module(e.from).path.clone(),
                    g.module(e.to).path.clone(),
                    e.specifier.clone(),
                    e.kinds,
                )
            })
            .collect();
        edges.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
        (mods, edges)
    }

    /// Run `discover` with `walk_meta = None` (forcing `oxc_resolver` for every dependency)
    /// so we can assert 100% identical graph output against the `LocalIndex` fast-path.
    fn cruise_without_fast_path(opts: &CruiseOptions) -> Graph {
        let expanded = expand_entries(opts).unwrap();
        let mut resolve_cfg = opts.resolve.clone();
        resolve_cfg.threads = opts.threads;
        if !expanded.has_tsconfig
            && matches!(resolve_cfg.tsconfig, oxcruise_resolve::TsconfigMode::Auto)
        {
            resolve_cfg.tsconfig = oxcruise_resolve::TsconfigMode::None;
        }
        let resolver = Resolver::new(resolve_cfg);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(opts.threads.unwrap_or(2))
            .build()
            .unwrap();
        let discovered = discover(
            opts,
            &resolver,
            &pool,
            expanded.sources,
            None,
            None,
            None,
            None,
        );
        freeze(opts, &resolver, &pool, discovered, None, None).graph
    }

    #[test]
    fn fast_path_matches_oxc_resolver_across_relative_resolution_cases() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::create_dir_all(root.join("src/pkgdir")).unwrap();
        std::fs::create_dir_all(root.join("src/idxdir")).unwrap();
        std::fs::create_dir_all(root.join("src/data")).unwrap();

        // Exact matches (.js, .ts, dotted stem)
        std::fs::write(root.join("src/exact.js"), "export const e = 1;\n").unwrap();
        std::fs::write(root.join("src/exact.ts"), "export const e = 2;\n").unwrap();
        std::fs::write(root.join("src/user.service.ts"), "export const u = 1;\n").unwrap();

        // Extensionless priority: .ts wins over .js
        std::fs::write(root.join("src/both.ts"), "export const b = 'ts';\n").unwrap();
        std::fs::write(root.join("src/both.js"), "export const b = 'js';\n").unwrap();

        // .json takes priority over .vue and directory index
        std::fs::write(root.join("src/data.json"), "{\"a\":1}\n").unwrap();
        std::fs::write(
            root.join("src/data.vue"),
            "<script>export default {}</script>\n",
        )
        .unwrap();
        std::fs::write(root.join("src/data/index.ts"), "export const d = 1;\n").unwrap();

        // Subdirectory with package.json `main` must NOT be shadowed by `index.ts`
        std::fs::write(
            root.join("src/pkgdir/package.json"),
            "{\"main\":\"./custom.ts\"}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/pkgdir/custom.ts"), "export const c = 1;\n").unwrap();
        std::fs::write(root.join("src/pkgdir/index.ts"), "export const i = 1;\n").unwrap();

        // Subdirectory without package.json resolves to `index.ts`
        std::fs::write(root.join("src/idxdir/index.ts"), "export const idx = 1;\n").unwrap();

        // extension_alias: .js -> .ts, .jsx -> .tsx, .mjs -> .mts, .cjs -> .cts
        std::fs::write(root.join("src/alias_ts.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(root.join("src/alias_tsx.tsx"), "export const a = 2;\n").unwrap();
        std::fs::write(root.join("src/alias_mts.mts"), "export const a = 3;\n").unwrap();
        std::fs::write(root.join("src/alias_cts.cts"), "export const a = 4;\n").unwrap();

        // Non-source asset alongside `.d.ts` declaration must resolve to exact asset, not `.d.ts`
        std::fs::write(root.join("src/logo.png"), "PNG").unwrap();
        std::fs::write(
            root.join("src/logo.png.d.ts"),
            "declare const s: string; export default s;\n",
        )
        .unwrap();

        // Parent traversal `../`
        std::fs::write(
            root.join("src/sub/child.ts"),
            "import '../exact.ts';\nimport '../both';\nimport '../alias_ts.js';\n",
        )
        .unwrap();

        std::fs::write(
            root.join("src/index.ts"),
            concat!(
                "import './exact.js';\n",
                "import './exact.ts';\n",
                "import './user.service';\n",
                "import './both';\n",
                "import './data';\n",
                "import './pkgdir';\n",
                "import './idxdir';\n",
                "import './alias_ts.js';\n",
                "import './alias_tsx.jsx';\n",
                "import './alias_mts.mjs';\n",
                "import './alias_cts.cjs';\n",
                "import './logo.png';\n",
                "import './sub/child';\n",
            ),
        )
        .unwrap();

        let opts = CruiseOptions::new(&root, vec!["src".to_string()]);

        // Confirm LocalIndex is actually active and complete_walk is true on this fixture.
        let expanded = expand_entries(&opts).unwrap();
        assert!(!expanded.has_symlinks);
        assert!(!expanded.has_gitignore);
        let paths: FxHashMap<PathKey, Option<usize>> = expanded
            .sources
            .iter()
            .enumerate()
            .map(|(i, p)| (PathKey(p.clone()), Some(i)))
            .collect();
        let meta = WalkMeta {
            has_symlinks: expanded.has_symlinks,
            has_gitignore: expanded.has_gitignore,
            walked_dirs: expanded.walked_dirs.clone(),
            non_source_files: expanded.non_source_files.clone(),
            pkg_json_dirs: expanded.pkg_json_dirs.clone(),
        };
        let idx = LocalIndex::try_new(&opts, &paths, meta, None)
            .expect("LocalIndex should activate for clean canonical dir");
        assert!(idx.complete_walk);
        let mut buf = String::new();
        // Exact & extensionless & extension_alias hit in LocalIndex:
        assert!(
            idx.resolve_relative(&root.join("src"), "./exact.js", &mut buf)
                .is_some()
        );
        assert!(
            idx.resolve_relative(&root.join("src"), "./both", &mut buf)
                .is_some()
        );
        assert!(
            idx.resolve_relative(&root.join("src"), "./alias_ts.js", &mut buf)
                .is_some()
        );
        assert!(
            idx.resolve_relative(&root.join("src"), "./idxdir", &mut buf)
                .is_some()
        );
        // .json, package.json main dir, and exact non-source asset bail out to oxc_resolver:
        assert!(
            idx.resolve_relative(&root.join("src"), "./data", &mut buf)
                .is_none()
        );
        assert!(
            idx.resolve_relative(&root.join("src"), "./pkgdir", &mut buf)
                .is_none()
        );
        assert!(
            idx.resolve_relative(&root.join("src"), "./logo.png", &mut buf)
                .is_none()
        );

        let fast = cruise(&opts).unwrap().graph;
        let baseline = cruise_without_fast_path(&opts);
        assert_eq!(snapshot(&fast), snapshot(&baseline));

        // Verify key resolutions explicitly.
        let (_, edges) = snapshot(&fast);
        let target_of = |spec: &str| {
            edges
                .iter()
                .find(|(f, _, s, _)| f == "src/index.ts" && s == spec)
                .map(|(_, t, _, _)| t.as_str())
        };
        assert_eq!(target_of("./exact.js"), Some("src/exact.js"));
        assert_eq!(target_of("./exact.ts"), Some("src/exact.ts"));
        assert_eq!(target_of("./user.service"), Some("src/user.service.ts"));
        assert_eq!(target_of("./both"), Some("src/both.ts"));
        assert_eq!(target_of("./data"), Some("src/data.json"));
        assert_eq!(target_of("./pkgdir"), Some("src/pkgdir/custom.ts"));
        assert_eq!(target_of("./idxdir"), Some("src/idxdir/index.ts"));
        assert_eq!(target_of("./alias_ts.js"), Some("src/alias_ts.ts"));
        assert_eq!(target_of("./alias_tsx.jsx"), Some("src/alias_tsx.tsx"));
        assert_eq!(target_of("./alias_mts.mjs"), Some("src/alias_mts.mts"));
        assert_eq!(target_of("./alias_cts.cjs"), Some("src/alias_cts.cts"));
        assert_eq!(target_of("./logo.png"), Some("src/logo.png"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_non_canonical_root_fall_back_cleanly() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let canonical =
            oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let real_root = canonical.join("real");
        std::fs::create_dir_all(real_root.join("src")).unwrap();
        std::fs::write(real_root.join("src/target.ts"), "export const t = 1;\n").unwrap();
        symlink(
            real_root.join("src/target.ts"),
            real_root.join("src/link.ts"),
        )
        .unwrap();
        std::fs::write(
            real_root.join("src/index.ts"),
            "import './link';\nimport './target';\n",
        )
        .unwrap();

        // Symlinked file inside walked dir disables LocalIndex.
        let opts_sym = CruiseOptions::new(&real_root, vec!["src".to_string()]);
        let expanded = expand_entries(&opts_sym).unwrap();
        assert!(expanded.has_symlinks);
        let paths = FxHashMap::default();
        let meta = WalkMeta {
            has_symlinks: expanded.has_symlinks,
            has_gitignore: expanded.has_gitignore,
            walked_dirs: expanded.walked_dirs,
            non_source_files: expanded.non_source_files,
            pkg_json_dirs: expanded.pkg_json_dirs,
        };
        assert!(LocalIndex::try_new(&opts_sym, &paths, meta, None).is_none());
        assert_eq!(
            snapshot(&cruise(&opts_sym).unwrap().graph),
            snapshot(&cruise_without_fast_path(&opts_sym))
        );

        // Non-canonical root (symlinked root directory) disables LocalIndex.
        let clean_root = canonical.join("clean");
        std::fs::create_dir_all(clean_root.join("src")).unwrap();
        std::fs::write(clean_root.join("src/a.ts"), "import './b';\n").unwrap();
        std::fs::write(clean_root.join("src/b.ts"), "export const b = 1;\n").unwrap();
        let link_root = canonical.join("link_root");
        symlink(&clean_root, &link_root).unwrap();

        let opts_noncanon = CruiseOptions::new(&link_root, vec!["src".to_string()]);
        let expanded_nc = expand_entries(&opts_noncanon).unwrap();
        let meta_nc = WalkMeta {
            has_symlinks: expanded_nc.has_symlinks,
            has_gitignore: expanded_nc.has_gitignore,
            walked_dirs: expanded_nc.walked_dirs,
            non_source_files: expanded_nc.non_source_files,
            pkg_json_dirs: expanded_nc.pkg_json_dirs,
        };
        assert!(LocalIndex::try_new(&opts_noncanon, &paths, meta_nc, None).is_none());
        assert_eq!(
            snapshot(&cruise(&opts_noncanon).unwrap().graph),
            snapshot(&cruise_without_fast_path(&opts_noncanon))
        );
    }

    #[test]
    fn fast_path_is_deterministic_across_thread_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        for i in 0..40 {
            let next = (i + 1) % 40;
            let content =
                format!("import './m{next}';\nimport './m{next}.js';\nexport const v{i} = {i};\n");
            std::fs::write(root.join(format!("src/m{i}.ts")), content).unwrap();
        }

        let run = |threads: usize| {
            let mut opts = CruiseOptions::new(&root, vec!["src".to_string()]);
            opts.threads = Some(threads);
            snapshot(&cruise(&opts).unwrap().graph)
        };
        let t1 = run(1);
        let t2 = run(2);
        let t8 = run(8);
        assert_eq!(t1, t2);
        assert_eq!(t1, t8);
        assert_eq!(
            t1,
            snapshot(&cruise_without_fast_path(&CruiseOptions::new(
                &root,
                vec!["src".to_string()]
            )))
        );
    }

    #[test]
    fn read_file_into_handles_empty_large_and_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.ts");
        let large = dir.path().join("large.ts");
        let invalid = dir.path().join("invalid.ts");

        std::fs::write(&empty, "").unwrap();
        let big_text = "x".repeat(INITIAL_SOURCE_BUF_CAP + 4096);
        std::fs::write(&large, &big_text).unwrap();
        std::fs::write(&invalid, [0xff, 0xfe, 0xfd]).unwrap();

        let mut buf = Vec::new();
        assert_eq!(read_file_into(&empty, &mut buf).unwrap(), "");
        assert_eq!(read_file_into(&large, &mut buf).unwrap(), big_text);
        let err = read_file_into(&invalid, &mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_file_into_batch_handles_empty_large_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.ts");
        let small = dir.path().join("small.ts");
        let large = dir.path().join("large.ts");
        let missing = dir.path().join("missing.ts");

        std::fs::write(&empty, "").unwrap();
        std::fs::write(&small, "export const a = 1;\n").unwrap();
        let big_text = "y".repeat(INITIAL_SOURCE_BUF_CAP + 4096);
        std::fs::write(&large, &big_text).unwrap();

        let mut data = vec![0u8; INITIAL_SOURCE_BUF_CAP];
        let mut used = 0usize;

        let (s0, e0) = read_file_into_batch(&empty, &mut data, &mut used).unwrap();
        assert_eq!(&data[s0..e0], b"");

        let (s1, e1) = read_file_into_batch(&small, &mut data, &mut used).unwrap();
        assert_eq!(&data[s1..e1], b"export const a = 1;\n");

        let used_before_err = used;
        let err = read_file_into_batch(&missing, &mut data, &mut used).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(used, used_before_err);

        let (s2, e2) = read_file_into_batch(&large, &mut data, &mut used).unwrap();
        assert_eq!(&data[s2..e2], big_text.as_bytes());
    }

    #[test]
    fn batched_io_matches_single_threaded_across_300_plus_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let folders = 10usize;
        let per_folder = 32usize;
        for f in 0..folders {
            let folder_path = root.join(format!("src/f{f:02}"));
            std::fs::create_dir_all(&folder_path).unwrap();
            for i in 0..per_folder {
                let next_i = (i + 1) % per_folder;
                let next_f = (f + 1) % folders;
                let content = format!(
                    "import './m{next_i:02}';\nimport '../f{next_f:02}/m{i:02}';\nexport const v = {i};\n"
                );
                std::fs::write(folder_path.join(format!("m{i:02}.ts")), content).unwrap();
            }
        }
        // Include a large file (> 64KB) and an invalid UTF-8 file to exercise buffer growth and error handling.
        let large_padding = "a".repeat(INITIAL_SOURCE_BUF_CAP + 1024);
        std::fs::write(
            root.join("src/f00/large.ts"),
            format!("import './m00';\nexport const s = \"{large_padding}\";\n"),
        )
        .unwrap();
        std::fs::write(root.join("src/f00/bad_utf8.ts"), [0xff, 0xfe, 0xfd]).unwrap();

        type FullSnap = (
            Vec<(String, ModuleKind, Option<String>)>,
            Vec<(String, String, String, DepKinds)>,
        );
        let full_snapshot = |g: &Graph| -> FullSnap {
            let mods = g
                .modules()
                .iter()
                .map(|m| (m.path.clone(), m.kind, m.parse_error.clone()))
                .collect();
            let mut edges: Vec<(String, String, String, DepKinds)> = g
                .edges()
                .iter()
                .map(|e| {
                    (
                        g.module(e.from).path.clone(),
                        g.module(e.to).path.clone(),
                        e.specifier.clone(),
                        e.kinds,
                    )
                })
                .collect();
            edges.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
            (mods, edges)
        };

        let run = |threads: Option<usize>| {
            let mut opts = CruiseOptions::new(&root, vec!["src".to_string()]);
            opts.threads = threads;
            full_snapshot(&cruise(&opts).unwrap().graph)
        };

        let t1 = run(Some(1));
        let t2 = run(Some(2));
        let t8 = run(Some(8));
        let t_default = run(None);

        assert_eq!(t1, t2);
        assert_eq!(t1, t8);
        assert_eq!(t1, t_default);
        // Verify the invalid UTF-8 file recorded a parse_error identically across all thread counts.
        assert!(
            t1.0.iter()
                .any(|(p, _, err)| p == "src/f00/bad_utf8.ts" && err.is_some()),
            "expected parse_error on bad_utf8.ts"
        );
    }

    #[test]
    fn inline_known_local_matches_explicit_with_max_depth_and_do_not_follow() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        // Chain of purely local imports (eligible for InlineKnownLocal) plus a mixed file
        // with an unresolved import (Explicit), plus doNotFollow and max_depth cutoffs.
        std::fs::write(
            root.join("src/a.ts"),
            "import { b } from './b';\nexport const a = b;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/b.ts"),
            "import { c } from './c';\nexport const b = c;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/c.ts"),
            "import { d } from './d';\nexport const c = d;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/d.ts"), "export const d = 1;\n").unwrap();
        std::fs::write(
            root.join("src/mixed.ts"),
            "import { a } from './a';\nimport 'missing-pkg';\nexport const m = a;\n",
        )
        .unwrap();

        // 1. Default directory entry with symbols enabled: all pure-local nodes hit InlineKnownLocal.
        let mut opts_dir = CruiseOptions::new(&root, vec!["src".to_string()]);
        opts_dir.extract.symbols = true;
        assert_eq!(
            snapshot(&cruise(&opts_dir).unwrap().graph),
            snapshot(&cruise_without_fast_path(&opts_dir))
        );

        // 2. With `doNotFollow` matching `src/b.ts`: `b.ts` must remain not_followed and unexpanded.
        let mut opts_dnf = CruiseOptions::new(&root, vec!["src".to_string()]);
        opts_dnf.do_not_follow = crate::PathMatcher::new(&["src/b.ts".to_string()]).unwrap();
        let g_dnf_fast = cruise(&opts_dnf).unwrap().graph;
        let g_dnf_base = cruise_without_fast_path(&opts_dnf);
        assert_eq!(snapshot(&g_dnf_fast), snapshot(&g_dnf_base));
        let b_id = g_dnf_fast.find("src/b.ts").unwrap();
        assert!(g_dnf_fast.module(b_id).not_followed);
        assert_eq!(g_dnf_fast.out_degree(b_id), 0);

        // 3. With `max_depth = Some(1)` starting from `src/a.ts`: `a` -> `b`, `b` not expanded.
        let mut opts_depth = CruiseOptions::new(&root, vec!["src/a.ts".to_string()]);
        opts_depth.max_depth = Some(1);
        let g_depth_fast = cruise(&opts_depth).unwrap().graph;
        let g_depth_base = cruise_without_fast_path(&opts_depth);
        assert_eq!(snapshot(&g_depth_fast), snapshot(&g_depth_base));
        assert!(g_depth_fast.find("src/a.ts").is_some());
        assert!(g_depth_fast.find("src/b.ts").is_some());
        assert!(g_depth_fast.find("src/c.ts").is_none());
    }
}
