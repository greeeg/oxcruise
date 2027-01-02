//! Parallel discovery of the module graph.
//!
//! One thread (the "graph thread") owns all bookkeeping. Rayon workers do the
//! expensive part per file: read, parse, extract, resolve. Results flow back
//! over a channel; the graph thread decides what to explore next.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use oxc_allocator::Allocator;

use oxcruise_core::{
    DeclaredManifest, DepKinds, Edge, Export, FileTree, Graph, Module, ModuleId, ModuleKind,
    ModuleSystem, UsedNames,
};
use oxcruise_extract::{
    ExportFact, ImportFact, RawDependency, StylesheetContext, UsedRefs, extract,
};
use oxcruise_resolve::{
    Manifest, OverlayFs, PreloadedInstalled, ResolveMode, Resolved, Resolver,
    StylesheetResolveMode, Target, TsConfig, Workspace, WorkspacePackage, bare_package_name,
    classify_core, is_skipped_specifier, tsconfig_paths_match,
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
    // Preload workspace discovery concurrently with `expand_entries` whenever `prewalked_pkgs`
    // cannot be used (either `ignore` is non-empty, or no entry walks the cruise root itself).
    let may_use_prewalked = opts.ignore.is_empty()
        && opts.resolve.root == opts.root
        && opts.entries.iter().any(|e| {
            !e.starts_with('!')
                && !e.contains(['*', '?', '[', '{'])
                && (e == "." || e == "./" || opts.root.join(e) == opts.root)
        });
    let (expanded_res, preloaded_ws) = if !may_use_prewalked {
        std::thread::scope(|s| {
            let ws_handle = s.spawn(|| {
                Resolver::preload_workspace(
                    &opts.resolve.root,
                    opts.resolve.overlay.clone(),
                    opts.threads,
                )
            });
            let exp = pool.install(|| expand_entries(opts));
            (
                exp,
                Some(ws_handle.join().expect("workspace preload panicked")),
            )
        })
    } else {
        (pool.install(|| expand_entries(opts)), None)
    };
    let expanded = expanded_res?;
    let saved_expanded = capture_cache.then(|| expanded.clone());
    let Expanded {
        sources: entries,
        files: expanded_files,
        unlisted: expanded_unlisted,
        has_tsconfig,
        has_symlinks,
        has_gitignore,
        has_complete_walk,
        walked_dirs,
        walked_dirs_exact,
        pruned_dirs,
        nm_dirs,
        ignored_source_files,
        non_source_files,
        pkg_json_dirs,
    } = expanded;
    let walk_meta = WalkMeta {
        has_symlinks,
        has_gitignore,
        has_complete_walk,
        walked_dirs,
        walked_dirs_exact,
        pruned_dirs,
        nm_dirs,
        ignored_source_files,
        non_source_files,
        pkg_json_dirs,
    };
    let mut resolve_cfg = opts.resolve.clone();
    resolve_cfg.threads = opts.threads;
    if !has_tsconfig && matches!(resolve_cfg.tsconfig, oxcruise_resolve::TsconfigMode::Auto) {
        resolve_cfg.tsconfig = oxcruise_resolve::TsconfigMode::None;
    }
    let resolver = if let Some(preloaded) = preloaded_ws {
        Resolver::new_with_preloaded_workspace(resolve_cfg, preloaded)
    } else {
        let prewalked_pkgs = (opts.ignore.is_empty()
            && opts.resolve.root == opts.root
            && !walk_meta.has_symlinks
            && !walk_meta.has_gitignore
            && walk_meta.walked_dirs.iter().any(|d| d == &opts.root))
        .then_some(walk_meta.pkg_json_dirs.as_slice());
        Resolver::new_with_pkg_json_dirs(resolve_cfg, prewalked_pkgs)
    };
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
                FileTree::with_unlisted(rel(&expanded_files), &rel(&expanded_unlisted))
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

    let cache =
        if capture_cache && let (Some(expanded), Some(files)) = (saved_expanded, cached_files) {
            Some(build_reuse_cache(
                opts,
                expanded,
                resolver.workspace().clone(),
                &output.manifests,
                files,
            ))
        } else {
            None
        };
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
                    DepResolution::KnownLocal(t, _) => *t,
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
                    DepResolution::KnownLocal(t, kinds) => {
                        let NodeKey::Path(ref target_path) = discovered.nodes[t as usize].key
                        else {
                            unreachable!("KnownLocal always points to a Path node");
                        };
                        Resolved {
                            target: Target::Local(target_path.clone()),
                            kinds,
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
#[expect(clippy::too_many_arguments)]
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
                FileTree::with_unlisted(rel(files_ref), &rel(unlisted_ref))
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
    overlay: &Arc<OverlayFs>,
    cache: &CruiseReuseCache,
) -> Result<CruiseOutput, String> {
    let t_walk = Instant::now();
    let expanded = patch_expanded_for_overlay(&cache.expanded, opts, overlay);
    let mut resolve_cfg = opts.resolve.clone();
    resolve_cfg.threads = opts.threads;
    resolve_cfg.overlay = Some(Arc::clone(overlay));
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
                FileTree::with_unlisted(rel(&expanded.files), &rel(&expanded.unlisted))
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
    has_complete_walk: bool,
    walked_dirs: Vec<PathBuf>,
    walked_dirs_exact: Vec<PathBuf>,
    pruned_dirs: Vec<PathBuf>,
    nm_dirs: Vec<PathBuf>,
    ignored_source_files: Vec<PathBuf>,
    non_source_files: Vec<PathBuf>,
    pkg_json_dirs: Vec<PathBuf>,
}

/// Read-only index of local project files built from the initial walk, enabling lock-free
/// relative and tsconfig-aliased import resolution without hitting `oxc_resolver` or filesystem
/// syscalls.
struct LocalIndex<'a> {
    root_trimmed: String,
    paths: &'a FxHashMap<PathKey, Option<usize>>,
    complete_walk: bool,
    has_aliases: bool,
    has_relative_alias_target: bool,
    has_extensionless_path: bool,
    has_extensionless_other: bool,
    walked_dir_strs: Vec<String>,
    pruned_dir_strs: Vec<String>,
    walked_dirs_exact: FxHashSet<PathKey>,
    nm_dirs: FxHashSet<PathKey>,
    ignored_source_files: FxHashSet<PathKey>,
    other_files: FxHashSet<PathKey>,
    pkg_json_dirs: FxHashSet<PathKey>,
}

enum ProbeResult {
    /// Definitely resolves to this known local node index.
    Hit(usize),
    /// Definitely does not exist on disk (complete walk proved it absent).
    Miss,
    /// Ambiguous (outside walked dirs, non-source file, or `package.json` dir); fall back to `oxc_resolver`.
    Bail,
}

/// Prebuilt directory/file sets for [`LocalIndex`], independent of `Discoverer::paths` so it can
/// be constructed concurrently with initial node registration.
struct LocalIndexSets {
    root_trimmed: String,
    complete_walk: bool,
    has_aliases: bool,
    has_relative_alias_target: bool,
    has_extensionless_other: bool,
    walked_dir_strs: Vec<String>,
    pruned_dir_strs: Vec<String>,
    walked_dirs_exact: FxHashSet<PathKey>,
    nm_dirs: FxHashSet<PathKey>,
    ignored_source_files: FxHashSet<PathKey>,
    other_files: FxHashSet<PathKey>,
    pkg_json_dirs: FxHashSet<PathKey>,
}

impl LocalIndexSets {
    fn try_new(
        opts: &CruiseOptions,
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
        let sep = std::path::MAIN_SEPARATOR;
        let root_trimmed = opts.root.to_str()?.trim_end_matches(sep).to_string();
        if root_trimmed.is_empty() {
            return None;
        }
        let mut walked_dir_strs = Vec::with_capacity(walk_meta.walked_dirs.len());
        let mut all_dirs_utf8 = true;
        for d in &walk_meta.walked_dirs {
            if let Some(s) = d.to_str() {
                walked_dir_strs.push(s.trim_end_matches(sep).to_string());
            } else {
                all_dirs_utf8 = false;
                break;
            }
        }
        let mut pruned_dir_strs = Vec::with_capacity(walk_meta.pruned_dirs.len());
        for d in &walk_meta.pruned_dirs {
            if let Some(s) = d.to_str() {
                pruned_dir_strs.push(s.trim_end_matches(sep).to_string());
            } else {
                all_dirs_utf8 = false;
                break;
            }
        }
        let complete_walk =
            all_dirs_utf8 && walk_meta.has_complete_walk && !walked_dir_strs.is_empty();
        let (
            walked_dirs_exact,
            nm_dirs,
            ignored_source_files,
            other_files,
            pkg_json_dirs,
            has_extensionless_other,
        ) = if complete_walk {
            let mut has_extless_other = false;
            let mut other_files = FxHashSet::with_capacity_and_hasher(
                walk_meta.non_source_files.len(),
                Default::default(),
            );
            for p in walk_meta.non_source_files {
                if !has_extless_other && path_basename_has_no_dot(&p) {
                    has_extless_other = true;
                }
                other_files.insert(PathKey(p));
            }
            let mut walked_dirs_exact = FxHashSet::with_capacity_and_hasher(
                walk_meta.walked_dirs_exact.len(),
                Default::default(),
            );
            walked_dirs_exact.extend(walk_meta.walked_dirs_exact.into_iter().map(PathKey));
            let mut nm_dirs =
                FxHashSet::with_capacity_and_hasher(walk_meta.nm_dirs.len(), Default::default());
            nm_dirs.extend(walk_meta.nm_dirs.into_iter().map(PathKey));
            let mut ignored_source_files = FxHashSet::with_capacity_and_hasher(
                walk_meta.ignored_source_files.len(),
                Default::default(),
            );
            ignored_source_files.extend(walk_meta.ignored_source_files.into_iter().map(PathKey));
            let mut pkg_json_dirs = FxHashSet::with_capacity_and_hasher(
                walk_meta.pkg_json_dirs.len(),
                Default::default(),
            );
            pkg_json_dirs.extend(walk_meta.pkg_json_dirs.into_iter().map(PathKey));
            (
                walked_dirs_exact,
                nm_dirs,
                ignored_source_files,
                other_files,
                pkg_json_dirs,
                has_extless_other,
            )
        } else {
            (
                FxHashSet::default(),
                FxHashSet::default(),
                FxHashSet::default(),
                FxHashSet::default(),
                FxHashSet::default(),
                false,
            )
        };
        let has_relative_alias_target = opts
            .resolve
            .alias
            .iter()
            .any(|(_, vs)| vs.iter().any(|v| v.starts_with('.')));
        Some(Self {
            root_trimmed,
            complete_walk,
            has_aliases: !opts.resolve.alias.is_empty(),
            has_relative_alias_target,
            has_extensionless_other,
            walked_dir_strs,
            pruned_dir_strs,
            walked_dirs_exact,
            nm_dirs,
            ignored_source_files,
            other_files,
            pkg_json_dirs,
        })
    }

    fn into_local_index<'a>(
        self,
        paths: &'a FxHashMap<PathKey, Option<usize>>,
        has_extensionless_path: bool,
    ) -> LocalIndex<'a> {
        LocalIndex {
            root_trimmed: self.root_trimmed,
            paths,
            complete_walk: self.complete_walk,
            has_aliases: self.has_aliases,
            has_relative_alias_target: self.has_relative_alias_target,
            has_extensionless_path,
            has_extensionless_other: self.has_extensionless_other,
            walked_dir_strs: self.walked_dir_strs,
            pruned_dir_strs: self.pruned_dir_strs,
            walked_dirs_exact: self.walked_dirs_exact,
            nm_dirs: self.nm_dirs,
            ignored_source_files: self.ignored_source_files,
            other_files: self.other_files,
            pkg_json_dirs: self.pkg_json_dirs,
        }
    }
}

impl<'a> LocalIndex<'a> {
    #[cfg(test)]
    fn try_new(
        opts: &'a CruiseOptions,
        paths: &'a FxHashMap<PathKey, Option<usize>>,
        walk_meta: WalkMeta,
        overlay: Option<&OverlayFs>,
    ) -> Option<Self> {
        let has_extensionless_path = paths.keys().any(|k| path_basename_has_no_dot(&k.0));
        LocalIndexSets::try_new(opts, walk_meta, overlay)
            .map(|sets| sets.into_local_index(paths, has_extensionless_path))
    }

    #[inline]
    fn is_under_walked_root(&self, dir: &str) -> bool {
        let sep = std::path::MAIN_SEPARATOR as u8;
        self.walked_dir_strs.iter().any(|d| {
            dir.len() >= d.len()
                && dir.starts_with(d.as_str())
                && (dir.len() == d.len() || dir.as_bytes()[d.len()] == sep)
        })
    }

    #[inline]
    fn is_under_pruned(&self, dir: &str) -> bool {
        if self.pruned_dir_strs.is_empty() {
            return false;
        }
        let sep = std::path::MAIN_SEPARATOR as u8;
        self.pruned_dir_strs.iter().any(|p| {
            dir.len() >= p.len()
                && dir.starts_with(p.as_str())
                && (dir.len() == p.len() || dir.as_bytes()[p.len()] == sep)
        })
    }

    #[inline]
    fn is_dir_walked_exact(&self, dir: &str) -> bool {
        self.complete_walk && self.walked_dirs_exact.contains(str_path_lookup(dir))
    }

    #[inline]
    fn is_dir_walked_str(&self, dir: &str) -> bool {
        self.is_dir_walked_exact(dir)
    }

    /// Resolve `nearest_manifest(from_dir)` by skipping walked directories known to contain no
    /// `package.json`, avoiding filesystem `stat` syscalls and `ManifestCache` lookups for all
    /// intermediate directories.
    fn nearest_manifest(&self, resolver: &Resolver, from_dir: &Path) -> Option<Arc<Manifest>> {
        if !self.complete_walk {
            return resolver.nearest_manifest(from_dir);
        }
        let mut cur = from_dir;
        while self.walked_dirs_exact.contains(path_lookup(cur))
            && !self.pkg_json_dirs.contains(path_lookup(cur))
        {
            match cur.parent() {
                Some(p) if p != cur => cur = p,
                _ => break,
            }
        }
        resolver.nearest_manifest(cur)
    }

    #[inline]
    fn is_inside_root(&self, path: &str) -> bool {
        let sep = std::path::MAIN_SEPARATOR as u8;
        path.len() > self.root_trimmed.len()
            && path.starts_with(self.root_trimmed.as_str())
            && path.as_bytes()[self.root_trimmed.len()] == sep
    }

    /// Returns `true` if any `tsconfig.json` or `jsconfig.json` might exist between `from_dir`
    /// and `ancestor`, or if any intermediate directory was not completely walked.
    /// When `check_sibling_jsconfig` is true, also checks for a sibling `jsconfig.json` in
    /// `ancestor` (needed for non-TS extensions beside a `tsconfig.json`).
    fn has_tsconfig_between(
        &self,
        from_dir: &Path,
        ancestor: &Path,
        check_sibling_jsconfig: bool,
    ) -> bool {
        if !self.complete_walk {
            return true;
        }
        let mut cur = from_dir;
        loop {
            if cur == ancestor {
                if !check_sibling_jsconfig {
                    return false;
                }
                let Some(cur_str) = cur.to_str() else {
                    return true;
                };
                let cur_trimmed = cur_str.trim_end_matches(std::path::MAIN_SEPARATOR);
                if !self.is_dir_walked_str(cur_trimmed) {
                    return true;
                }
                return self
                    .other_files
                    .contains(path_lookup(&cur.join("jsconfig.json")));
            }
            let Some(cur_str) = cur.to_str() else {
                return true;
            };
            let cur_trimmed = cur_str.trim_end_matches(std::path::MAIN_SEPARATOR);
            if !self.is_dir_walked_str(cur_trimmed) {
                return true;
            }
            if self
                .other_files
                .contains(path_lookup(&cur.join("tsconfig.json")))
                || self
                    .other_files
                    .contains(path_lookup(&cur.join("jsconfig.json")))
            {
                return true;
            }
            let Some(parent) = cur.parent() else {
                return true;
            };
            cur = parent;
        }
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
        let root_trimmed = self.root_trimmed.as_str();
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
        let mut last_seg = "";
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
                    last_seg = "";
                }
                "node_modules" => return None,
                _ => {
                    seen_normal = true;
                    last_seg = seg;
                    buf.push(sep);
                    buf.push_str(seg);
                }
            }
        }
        if buf.len() <= root_trimmed.len() {
            return None;
        }

        let has_dot = last_seg.contains('.');
        match self.probe_abs_path(buf, has_dot) {
            ProbeResult::Hit(idx) => Some(idx),
            ProbeResult::Miss | ProbeResult::Bail => None,
        }
    }

    /// Resolve a bare specifier via `tsconfig.compilerOptions.paths` / `baseUrl` against the
    /// known local file index. Returns `Some((node_idx, kinds))` on an unambiguous local hit,
    /// or `None` to fall back to `oxc_resolver`.
    fn resolve_tsconfig(
        &self,
        resolver: &Resolver,
        ts: &TsConfig,
        spec: &str,
        buf: &mut String,
    ) -> Option<(usize, DepKinds)> {
        if !self.complete_walk || self.has_aliases {
            return None;
        }
        if spec.starts_with(['.', '/'])
            || spec.starts_with("node:")
            || spec.ends_with('/')
            || spec.contains(['?', '#', '\0', '\\'])
            || is_skipped_specifier(spec)
        {
            return None;
        }
        if !ts.references.is_empty() {
            return None;
        }
        if ts
            .compiler_options
            .module_suffixes
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        {
            return None;
        }
        let matched_paths = tsconfig_paths_match(ts, spec);
        let has_base_url = ts.compiler_options.base_url.is_some();
        if !matched_paths && !has_base_url {
            return None;
        }

        let sep = std::path::MAIN_SEPARATOR;
        let candidates = ts.resolve_path_alias_or_base_url(spec);
        for cand in candidates {
            let cand_str = cand.to_str()?.trim_end_matches(sep);
            if !self.is_inside_root(cand_str) {
                return None;
            }
            if contains_node_modules_segment(cand_str, sep) {
                return None;
            }
            buf.clear();
            buf.push_str(cand_str);
            let has_dot = cand_str
                .rfind(sep)
                .is_some_and(|pos| cand_str[pos + 1..].contains('.'));
            match self.probe_abs_path(buf, has_dot) {
                ProbeResult::Hit(idx) => {
                    let kinds = if let Some(name) = bare_package_name(spec)
                        && resolver.workspace().by_name(name).is_some()
                    {
                        DepKinds::LOCAL | DepKinds::ALIASED | DepKinds::ALIASED_WORKSPACE
                    } else if matched_paths {
                        DepKinds::LOCAL
                            | DepKinds::ALIASED
                            | DepKinds::ALIASED_TSCONFIG
                            | DepKinds::ALIASED_TSCONFIG_PATHS
                    } else {
                        DepKinds::LOCAL
                            | DepKinds::ALIASED
                            | DepKinds::ALIASED_TSCONFIG
                            | DepKinds::ALIASED_TSCONFIG_BASE_URL
                    };
                    return Some((idx, kinds));
                }
                ProbeResult::Miss => continue,
                ProbeResult::Bail => return None,
            }
        }
        None
    }

    /// Probe a normalized absolute path in `buf` (already verified inside `root_trimmed` and not
    /// under `node_modules`) using exact match, `extension_alias`, `DEFAULT_EXTENSIONS`, and
    /// directory `index.<ext>` order.
    fn probe_abs_path(&self, buf: &mut String, has_dot_in_basename: bool) -> ProbeResult {
        let sep = std::path::MAIN_SEPARATOR;

        // Case 1: Exact match in `paths` (always sound: exact file wins before extension probing
        // and is tried first in `extension_alias`).
        if (has_dot_in_basename || self.has_extensionless_path)
            && let Some(&Some(idx)) = self.paths.get(str_path_lookup(buf.as_str()))
        {
            return ProbeResult::Hit(idx);
        }

        if !self.complete_walk {
            return ProbeResult::Bail;
        }

        let Some(parent_str) = buf.rfind(sep).map(|i| &buf[..i]) else {
            return ProbeResult::Bail;
        };
        if !self.is_dir_walked_exact(parent_str) {
            if self.is_under_walked_root(parent_str) && !self.is_under_pruned(parent_str) {
                // `parent_str` is inside our walked subtree and not under any pruned dir,
                // yet was not seen by `read_dir` — so the parent directory does not exist.
                return ProbeResult::Miss;
            }
            return ProbeResult::Bail;
        }

        // Exact collision with an ignored source file or non-source file (e.g. `logo.png` shadowing `logo.png.d.ts`).
        if (has_dot_in_basename || self.has_extensionless_other)
            && (self.other_files.contains(str_path_lookup(buf.as_str()))
                || (!self.ignored_source_files.is_empty()
                    && self
                        .ignored_source_files
                        .contains(str_path_lookup(buf.as_str()))))
        {
            return ProbeResult::Bail;
        }

        // Case 2: `extension_alias` (`.js` -> `.ts`/`.tsx`, `.jsx` -> `.tsx`, `.mjs` -> `.mts`, `.cjs` -> `.cts`).
        if has_dot_in_basename {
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
                        return ProbeResult::Hit(idx);
                    }
                    if !self.ignored_source_files.is_empty()
                        && self
                            .ignored_source_files
                            .contains(str_path_lookup(buf.as_str()))
                    {
                        return ProbeResult::Bail;
                    }
                }
                // Fall back to `oxc_resolver` in case e.g. `foo.js.ts` or `foo.js/index.ts` exists.
                return ProbeResult::Bail;
            }
        }

        // Case 3: Extensionless import (`./foo` -> `./foo.<ext>`).
        if let Some(hit) = self.probe_extensions(buf) {
            return match hit {
                Some(idx) => ProbeResult::Hit(idx),
                None => ProbeResult::Bail,
            };
        }

        // Case 4: Directory index (`./foo/index.<ext>`), only if `buf` is a walked dir
        // and has no `package.json`.
        if !self.is_dir_walked_exact(buf.as_str()) {
            if self.is_under_walked_root(buf.as_str()) && !self.is_under_pruned(buf.as_str()) {
                return ProbeResult::Miss;
            }
            return ProbeResult::Bail;
        }
        if self.pkg_json_dirs.contains(str_path_lookup(buf.as_str())) {
            return ProbeResult::Bail;
        }
        buf.push(sep);
        buf.push_str("index");
        if self.has_extensionless_other && self.other_files.contains(str_path_lookup(buf.as_str()))
        {
            return ProbeResult::Bail;
        }
        match self.probe_extensions(buf) {
            Some(Some(idx)) => ProbeResult::Hit(idx),
            Some(None) => ProbeResult::Bail,
            None => ProbeResult::Miss,
        }
    }

    /// Probe `DEFAULT_EXTENSIONS` in exact order by appending to `buf` and truncating back.
    /// Returns `Some(Some(idx))` on a source hit, `Some(None)` if a higher-priority non-source
    /// or ignored file exists (caller must bail to `oxc_resolver`), or `None` if no extension
    /// matched.
    fn probe_extensions(&self, buf: &mut String) -> Option<Option<usize>> {
        const BEFORE_NON_SOURCE: &[&str] =
            &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
        const NON_SOURCE: &[&str] = &[".json", ".node"];
        const AFTER_NON_SOURCE: &[&str] = &[
            ".vue", ".svelte", ".astro", ".mdx", ".d.ts", ".d.mts", ".d.cts",
        ];

        let has_ignored_src = !self.ignored_source_files.is_empty();
        let base_len = buf.len();
        for &ext in BEFORE_NON_SOURCE {
            buf.push_str(ext);
            let key = str_path_lookup(buf.as_str());
            let hit = self.paths.get(key).copied().flatten();
            let ignored =
                hit.is_none() && has_ignored_src && self.ignored_source_files.contains(key);
            buf.truncate(base_len);
            if let Some(idx) = hit {
                return Some(Some(idx));
            }
            if ignored {
                return Some(None);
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
            let key = str_path_lookup(buf.as_str());
            let hit = self.paths.get(key).copied().flatten();
            let ignored =
                hit.is_none() && has_ignored_src && self.ignored_source_files.contains(key);
            buf.truncate(base_len);
            if let Some(idx) = hit {
                return Some(Some(idx));
            }
            if ignored {
                return Some(None);
            }
        }
        None
    }
}

#[inline]
fn path_basename_has_no_dot(p: &Path) -> bool {
    #[cfg(unix)]
    {
        let bytes = p.as_os_str().as_encoded_bytes();
        let trimmed = bytes.strip_suffix(b"/").unwrap_or(bytes);
        let base = match trimmed.iter().rposition(|&b| b == b'/') {
            Some(i) => &trimmed[i + 1..],
            None => trimmed,
        };
        !base.contains(&b'.')
    }
    #[cfg(not(unix))]
    {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_none_or(|n| !n.contains('.'))
    }
}

#[inline]
fn path_has_node_modules_component(p: &Path) -> bool {
    #[cfg(unix)]
    {
        let bytes = p.as_os_str().as_encoded_bytes();
        const NM: &[u8] = b"node_modules";
        if bytes.len() < NM.len() {
            return false;
        }
        let mut i = 0;
        while i + NM.len() <= bytes.len() {
            if &bytes[i..i + NM.len()] == NM
                && (i == 0 || bytes[i - 1] == b'/')
                && (i + NM.len() == bytes.len() || bytes[i + NM.len()] == b'/')
            {
                return true;
            }
            match bytes[i..].iter().position(|&b| b == b'/') {
                Some(rel) => i += rel + 1,
                None => break,
            }
        }
        false
    }
    #[cfg(not(unix))]
    {
        p.components().any(|c| c.as_os_str() == "node_modules")
    }
}

#[inline]
fn path_starts_with_fast(path: &Path, prefix: &Path) -> bool {
    #[cfg(unix)]
    {
        let pb = path.as_os_str().as_encoded_bytes();
        let pre = prefix.as_os_str().as_encoded_bytes();
        let pre = if pre.len() > 1 {
            pre.strip_suffix(b"/").unwrap_or(pre)
        } else {
            pre
        };
        if let Some(rest) = pb.strip_prefix(pre) {
            return rest.is_empty() || pre == b"/" || rest[0] == b'/';
        }
        false
    }
    #[cfg(not(unix))]
    {
        path.starts_with(prefix)
    }
}

#[inline]
fn contains_node_modules_segment(path: &str, sep: char) -> bool {
    path.contains("node_modules") && path.split(sep).any(|seg| seg == "node_modules")
}

#[inline]
fn has_glob_meta(p: &Path) -> bool {
    p.as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|&b| matches!(b, b'*' | b'?' | b'['))
}

fn tsconfig_allows_relative_fast_path(ts: &TsConfig) -> bool {
    if ts
        .compiler_options
        .module_suffixes
        .as_deref()
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    if ts
        .compiler_options
        .root_dirs
        .as_deref()
        .is_some_and(|d| !d.is_empty())
    {
        return false;
    }
    if ts
        .compiler_options
        .paths
        .as_ref()
        .is_some_and(|p| p.keys().any(|k| k.starts_with('.')))
    {
        return false;
    }
    true
}

/// Whether a `tsconfig.json` `include` entry uniformly covers every non-hidden file with extension
/// `ext` in `from_dir`: either a plain directory prefix (`src`), `<prefix>/**`, or
/// `<prefix>/**/*.<ext>` (e.g. `src/**/*.ts`, `src/**/*.tsx`).
fn include_matches_uniform(inc: &Path, from_dir: &Path, ext: Option<&str>, is_dts: bool) -> bool {
    if !has_glob_meta(inc) {
        return from_dir.starts_with(inc);
    }
    let Some(s) = inc.to_str() else {
        return false;
    };
    let Some((prefix, rest)) = s.split_once("**") else {
        return false;
    };
    if !prefix.ends_with(['/', '\\']) {
        return false;
    }
    let prefix_trimmed = prefix.trim_end_matches(['/', '\\']);
    if prefix_trimmed.is_empty() || prefix_trimmed.contains(['*', '?', '[']) {
        return false;
    }
    if !from_dir.starts_with(Path::new(prefix_trimmed)) {
        return false;
    }
    if rest.is_empty() || rest == "/*" || rest == "\\*" {
        return true;
    }
    let pat = rest
        .strip_prefix('/')
        .or_else(|| rest.strip_prefix('\\'))
        .unwrap_or(rest);
    if let Some(wanted_ext) = pat.strip_prefix("*.")
        && !wanted_ext.contains(['*', '?', '[', '/', '\\', '.'])
        && !is_dts
    {
        return ext == Some(wanted_ext);
    }
    false
}

enum DepResolution {
    /// Fast-path hit on a known local node in `Discoverer::nodes` with its exact `DepKinds`.
    KnownLocal(u32, DepKinds),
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
    Unresolved,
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

struct KnownPkgJsonDirs {
    walked_dirs_exact: FxHashSet<PathKey>,
    pkg_json_dirs: FxHashSet<PathKey>,
}

impl KnownPkgJsonDirs {
    #[inline]
    fn is_dir_walked(&self, dir: &Path) -> bool {
        self.walked_dirs_exact.contains(path_lookup(dir))
    }
}

struct Discovered {
    nodes: Vec<Node>,
    known_pkgs: Option<KnownPkgJsonDirs>,
}

const INITIAL_SOURCE_BUF_CAP: usize = 64 * 1024;
const BATCH_BUF_CAP: usize = 128 * 1024;
const MAX_REUSABLE_BUF_CAP: usize = 2 * 1024 * 1024;
const MACOS_IO_THREADS: usize = 4;
const IO_BATCH_SIZE: usize = 32;
const MAX_IN_FLIGHT_BATCHES: usize = 16;

static NEXT_DISCOVER_RUN_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static ALLOC: RefCell<Allocator> = RefCell::new(Allocator::default());
    static SOURCE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static RESOLVE_PATH_BUF: RefCell<String> = const { RefCell::new(String::new()) };
    static DIR_RESOLVE_CACHE: RefCell<DirResolveCache> = RefCell::new(DirResolveCache::default());
}

/// Bounded pool of reusable byte buffers for batched I/O, providing backpressure and lazy
/// allocation so I/O threads start reading immediately without upfront zeroing on the main thread.
struct BufferPoolState {
    buffers: Vec<Vec<u8>>,
    allocated: usize,
}

struct BufferPool {
    state: Mutex<BufferPoolState>,
    available: Condvar,
    max_count: usize,
    buf_cap: usize,
}

struct PooledBuf<'a> {
    pool: &'a BufferPool,
    buf: Option<Vec<u8>>,
}

impl BufferPool {
    fn new(max_count: usize, buf_cap: usize) -> Self {
        Self {
            state: Mutex::new(BufferPoolState {
                buffers: Vec::with_capacity(max_count),
                allocated: 0,
            }),
            available: Condvar::new(),
            max_count,
            buf_cap,
        }
    }

    fn acquire(&self) -> PooledBuf<'_> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(buf) = state.buffers.pop() {
                return PooledBuf {
                    pool: self,
                    buf: Some(buf),
                };
            }
            if state.allocated < self.max_count {
                state.allocated += 1;
                drop(state);
                return PooledBuf {
                    pool: self,
                    buf: Some(vec![0u8; self.buf_cap]),
                };
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

impl PooledBuf<'_> {
    #[inline]
    fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        self.buf.as_mut().expect("buffer present until drop")
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        self.buf.as_deref().expect("buffer present until drop")
    }
}

impl Drop for PooledBuf<'_> {
    fn drop(&mut self) {
        let Some(mut buf) = self.buf.take() else {
            return;
        };
        if buf.capacity() > MAX_REUSABLE_BUF_CAP {
            buf = vec![0u8; self.pool.buf_cap];
        }
        let mut state = self
            .pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.buffers.push(buf);
        self.pool.available.notify_one();
    }
}

#[derive(Clone)]
enum CachedBareRes {
    KnownLocal(u32, DepKinds),
    Resolved(Resolved),
}

impl CachedBareRes {
    #[inline]
    fn to_dep_resolution(&self) -> DepResolution {
        match self {
            Self::KnownLocal(idx, kinds) => DepResolution::KnownLocal(*idx, *kinds),
            Self::Resolved(r) => DepResolution::Resolved(r.clone()),
        }
    }
}

type BareModePair = (Option<CachedBareRes>, Option<CachedBareRes>);
/// `(ts_ptr, manifest_ptr, nm_anchor_id)` — uniquely identifies the bare-specifier resolution
/// environment across directories when there are no symlinks, overlay, or tsconfig references.
type PkgBareKey = (usize, usize, u32);

/// Per-directory and per-package resolution cache reused across files on a worker thread.
/// Keyed by `run_id` so stale `Arc<Manifest>` / `Arc<TsConfig>` from previous `cruise` runs are
/// never reused across invocations.
#[derive(Default)]
struct DirResolveCache {
    run_id: u64,
    dir: PathBuf,
    manifest: Option<Option<Arc<Manifest>>>,
    nm_anchor: Option<u32>,
    /// Cached tsconfig for `dir` when provably identical for all non-hidden files in `dir`
    /// matching `uniform_ext` (or all files when `uniform_ext` is `None`).
    uniform_tsconfig: Option<Option<Arc<TsConfig>>>,
    uniform_ext: Option<OsString>,
    /// Most recent uniform `TsConfig` seen on this worker thread during the current `run_id`,
    /// reused across sibling/child directories when provably still governing `from_dir`.
    last_uniform_ts: Option<Arc<TsConfig>>,
    /// The `TsConfig` under which dir-local `bare_cache` entries were resolved.
    bare_cache_tsconfig: Option<Arc<TsConfig>>,
    /// Per-directory fallback cache of `(esm, cjs)` resolved results when cross-dir caching is
    /// not eligible (symlinks, overlay, tsconfig references, relative alias targets, `#` imports).
    bare_cache: FxHashMap<String, BareModePair>,
    /// Memoized deepest ancestor containing a `node_modules` directory (0 = none), per run.
    nm_anchors: FxHashMap<PathKey, u32>,
    next_nm_anchor_id: u32,
    /// Cross-directory bare-specifier cache keyed by `(ts_ptr, manifest_ptr, nm_anchor_id)`,
    /// cleared only when `run_id` changes.
    pkg_bare_cache: FxHashMap<PkgBareKey, FxHashMap<String, BareModePair>>,
}

impl DirResolveCache {
    #[inline]
    fn prepare_dir(&mut self, run_id: u64, from_dir: &Path) {
        if self.run_id != run_id {
            self.run_id = run_id;
            self.nm_anchors.clear();
            self.next_nm_anchor_id = 1;
            self.pkg_bare_cache.clear();
            self.last_uniform_ts = None;
            self.dir.clear();
            self.dir.push(from_dir);
            self.manifest = None;
            self.nm_anchor = None;
            self.uniform_tsconfig = None;
            self.uniform_ext = None;
            self.bare_cache_tsconfig = None;
            self.bare_cache.clear();
        } else if self.dir.as_path() != from_dir {
            self.dir.clear();
            self.dir.push(from_dir);
            self.manifest = None;
            self.nm_anchor = None;
            self.uniform_tsconfig = None;
            self.uniform_ext = None;
            self.bare_cache_tsconfig = None;
            self.bare_cache.clear();
        }
    }

    fn nm_anchor_id(&mut self, local_index: Option<&LocalIndex<'_>>, dir: &Path) -> u32 {
        if let Some(id) = self.nm_anchor {
            return id;
        }
        let id = if let Some(&cached) = self.nm_anchors.get(path_lookup(dir)) {
            cached
        } else {
            let mut trail: Vec<PathBuf> = Vec::new();
            let mut cur = dir;
            let found = loop {
                if let Some(&cached) = self.nm_anchors.get(path_lookup(cur)) {
                    break cached;
                }
                let has_nm = if let Some(idx) = local_index
                    && idx.complete_walk
                    && idx.walked_dirs_exact.contains(path_lookup(cur))
                {
                    idx.nm_dirs.contains(path_lookup(cur))
                } else {
                    cur.join("node_modules").is_dir()
                };
                if has_nm {
                    let next_id = self.next_nm_anchor_id;
                    self.next_nm_anchor_id += 1;
                    self.nm_anchors.insert(PathKey(cur.to_path_buf()), next_id);
                    break next_id;
                }
                trail.push(cur.to_path_buf());
                match cur.parent() {
                    Some(p) if p != cur => cur = p,
                    _ => break 0,
                }
            };
            for d in trail {
                self.nm_anchors.insert(PathKey(d), found);
            }
            found
        };
        self.nm_anchor = Some(id);
        id
    }

    fn tsconfig_for_file(
        &mut self,
        resolver: &Resolver,
        local_index: Option<&LocalIndex<'_>>,
        path: &Path,
        from_dir: &Path,
    ) -> Option<Arc<TsConfig>> {
        if !resolver.uses_tsconfig() {
            return None;
        }
        let file_name = path.file_name().and_then(|n| n.to_str());
        let file_hidden = file_name.is_none_or(|n| n.starts_with('.'));
        let is_dts = file_name.is_some_and(|n| {
            n.ends_with(".d.ts") || n.ends_with(".d.mts") || n.ends_with(".d.cts")
        });
        if let Some(ref cached) = self.uniform_tsconfig
            && (self.uniform_ext.is_none()
                || (!file_hidden && !is_dts && path.extension() == self.uniform_ext.as_deref()))
        {
            return cached.clone();
        }
        if !file_hidden
            && !is_dts
            && let Some(ref prev) = self.last_uniform_ts
            && path_starts_with_fast(from_dir, prev.directory())
            && Self::is_uniform_for_dir(prev, local_index, path, from_dir, is_dts)
        {
            let arc = Arc::clone(prev);
            self.uniform_tsconfig = Some(Some(Arc::clone(&arc)));
            self.uniform_ext = path.extension().map(OsStr::to_os_string);
            return Some(arc);
        }
        let ts = resolver.find_tsconfig(path);
        match &ts {
            None => {}
            Some(arc)
                if !file_hidden
                    && !is_dts
                    && Self::is_uniform_for_dir(arc, local_index, path, from_dir, is_dts) =>
            {
                self.uniform_tsconfig = Some(Some(Arc::clone(arc)));
                self.uniform_ext = path.extension().map(OsStr::to_os_string);
                self.last_uniform_ts = Some(Arc::clone(arc));
            }
            Some(_) => {}
        }
        ts
    }

    fn is_uniform_for_dir(
        ts: &TsConfig,
        local_index: Option<&LocalIndex<'_>>,
        path: &Path,
        from_dir: &Path,
        is_dts: bool,
    ) -> bool {
        if !ts.references.is_empty() || ts.files.is_some() {
            return false;
        }
        if path_has_node_modules_component(from_dir) {
            return false;
        }
        let ext = path.extension().and_then(OsStr::to_str);
        if let Some(ref includes) = ts.include
            && !includes
                .iter()
                .any(|inc| include_matches_uniform(inc, from_dir, ext, is_dts))
        {
            return false;
        }
        if let Some(ref excludes) = ts.exclude
            && excludes.iter().any(|exc| {
                has_glob_meta(exc)
                    || path_starts_with_fast(from_dir, exc)
                    || path_starts_with_fast(exc, from_dir)
            })
        {
            return false;
        }
        if ts.compiler_options.out_dir.as_deref().is_some_and(|o| {
            path_starts_with_fast(from_dir, o) || path_starts_with_fast(o, from_dir)
        }) || ts
            .compiler_options
            .declaration_dir
            .as_deref()
            .is_some_and(|d| {
                path_starts_with_fast(from_dir, d) || path_starts_with_fast(d, from_dir)
            })
        {
            return false;
        }
        let is_ts_ext = matches!(ext, Some("ts" | "tsx" | "mts" | "cts"));
        let ts_name = ts.path().file_name();
        if ts_name != Some(OsStr::new("tsconfig.json"))
            && ts_name != Some(OsStr::new("jsconfig.json"))
        {
            return false;
        }
        let check_sibling_jsconfig = !(is_ts_ext && ts_name == Some(OsStr::new("tsconfig.json")));
        // Ensure no nearer `tsconfig.json` or `jsconfig.json` exists between `from_dir` and
        // `ts.directory()` that could claim a different file in `from_dir`.
        local_index.is_some_and(|idx| {
            !idx.has_tsconfig_between(from_dir, ts.directory(), check_sibling_jsconfig)
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn resolve_bare(
        &mut self,
        resolver: &Resolver,
        local_index: Option<&LocalIndex<'_>>,
        path: &Path,
        from_dir: &Path,
        spec: &str,
        mode: ResolveMode,
        file_ts: &mut Option<Option<Arc<TsConfig>>>,
        path_buf: &mut String,
    ) -> DepResolution {
        let ts = file_ts
            .get_or_insert_with(|| self.tsconfig_for_file(resolver, local_index, path, from_dir));

        let can_cross_dir = local_index.is_some_and(|idx| !idx.has_relative_alias_target)
            && !spec.starts_with('#')
            && ts.as_ref().is_none_or(|t| t.references.is_empty());

        if can_cross_dir {
            let ts_ptr = ts.as_ref().map_or(0usize, |a| Arc::as_ptr(a) as usize);
            let manifest_ptr = self
                .manifest
                .get_or_insert_with(|| match local_index {
                    Some(idx) => idx.nearest_manifest(resolver, from_dir),
                    None => resolver.nearest_manifest(from_dir),
                })
                .as_ref()
                .map_or(0usize, |m| Arc::as_ptr(m) as usize);
            let nm_id = self.nm_anchor_id(local_index, from_dir);
            let key: PkgBareKey = (ts_ptr, manifest_ptr, nm_id);
            if let Some(table) = self.pkg_bare_cache.get(&key)
                && let Some((esm, cjs)) = table.get(spec)
            {
                let hit = match mode {
                    ResolveMode::Esm => esm.as_ref(),
                    ResolveMode::Cjs => cjs.as_ref(),
                };
                if let Some(cached) = hit {
                    return cached.to_dep_resolution();
                }
            }

            if let Some(idx_lookup) = local_index
                && let Some(ts_ref) = ts.as_deref()
                && let Some((node_idx, kinds)) =
                    idx_lookup.resolve_tsconfig(resolver, ts_ref, spec, path_buf)
            {
                let cached = CachedBareRes::KnownLocal(node_idx as u32, kinds);
                let entry = self
                    .pkg_bare_cache
                    .entry(key)
                    .or_default()
                    .entry(spec.to_string())
                    .or_default();
                // `resolve_tsconfig` is mode-independent: populate both ESM and CJS slots.
                entry.0 = Some(cached.clone());
                entry.1 = Some(cached);
                return DepResolution::KnownLocal(node_idx as u32, kinds);
            }

            let r = resolver.resolve_with_cached_context(
                path,
                spec,
                mode,
                &mut self.manifest,
                Some(ts.as_deref()),
            );
            let cached = match (&r.target, local_index) {
                (Target::Local(p), Some(idx_lookup))
                    if let Some(&Some(node_idx)) =
                        idx_lookup.paths.get(path_lookup(p.as_path())) =>
                {
                    CachedBareRes::KnownLocal(node_idx as u32, r.kinds)
                }
                _ => CachedBareRes::Resolved(r),
            };
            let ret = cached.to_dep_resolution();
            let entry = self
                .pkg_bare_cache
                .entry(key)
                .or_default()
                .entry(spec.to_string())
                .or_default();
            match mode {
                ResolveMode::Esm => entry.0 = Some(cached),
                ResolveMode::Cjs => entry.1 = Some(cached),
            }
            return ret;
        }

        if let Some(idx_lookup) = local_index
            && let Some(ts_ref) = ts.as_deref()
            && let Some((node_idx, kinds)) =
                idx_lookup.resolve_tsconfig(resolver, ts_ref, spec, path_buf)
        {
            return DepResolution::KnownLocal(node_idx as u32, kinds);
        }

        let same_ts = match (ts.as_ref(), self.bare_cache_tsconfig.as_ref()) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !same_ts {
            self.bare_cache.clear();
            self.bare_cache_tsconfig = ts.clone();
        }

        if let Some((esm, cjs)) = self.bare_cache.get(spec) {
            let hit = match mode {
                ResolveMode::Esm => esm.as_ref(),
                ResolveMode::Cjs => cjs.as_ref(),
            };
            if let Some(cached) = hit {
                return cached.to_dep_resolution();
            }
        }

        let r = resolver.resolve_with_cached_context(
            path,
            spec,
            mode,
            &mut self.manifest,
            Some(ts.as_deref()),
        );
        let cached = CachedBareRes::Resolved(r);
        let ret = cached.to_dep_resolution();
        let entry = self.bare_cache.entry(spec.to_string()).or_default();
        match mode {
            ResolveMode::Esm => entry.0 = Some(cached),
            ResolveMode::Cjs => entry.1 = Some(cached),
        }
        ret
    }
}

/// Read `path` as UTF-8 into a reusable byte buffer without `unsafe`.
///
/// When `verify_regular` is true (for paths not already confirmed regular by the directory walk),
/// checks `metadata().is_file()` before `File::open` so FIFOs / device nodes return
/// `InvalidInput` instead of blocking indefinitely in `open()`.
fn read_file_into_inner<'a>(
    path: &Path,
    buf: &'a mut Vec<u8>,
    verify_regular: bool,
) -> std::io::Result<&'a str> {
    if verify_regular && !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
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

/// Read `path` as UTF-8 into a reusable byte buffer, rejecting non-regular files (such as FIFOs).
#[cfg(test)]
fn read_file_into<'a>(path: &Path, buf: &'a mut Vec<u8>) -> std::io::Result<&'a str> {
    read_file_into_inner(path, buf, true)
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
    run_id: u64,
    dir_cache: &mut DirResolveCache,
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
        used_names_for_deps(&facts.deps, facts.imports).into_iter()
    } else {
        Vec::new().into_iter()
    };
    let is_stylesheet = oxcruise_extract::is_stylesheet_path(path);
    let from_dir = path.parent().unwrap_or(path);
    dir_cache.prepare_dir(run_id, from_dir);
    let mut file_ts: Option<Option<Arc<TsConfig>>> = None;
    let mut allow_rel_fast_path: Option<bool> = None;
    let deps = RESOLVE_PATH_BUF.with(|path_buf_cell| {
        let mut path_buf = path_buf_cell.borrow_mut();
        facts
            .deps
            .into_iter()
            .map(|d| {
                let used = dep_used.next().unwrap_or(UsedNames::All);
                let sfc_style = sfc_stylesheet_resolve(d.stylesheet_ctx);
                if !is_stylesheet
                    && sfc_style.is_none()
                    && (d.specifier.starts_with("./") || d.specifier.starts_with("../"))
                    && let Some(idx_lookup) = local_index
                {
                    let can_fast_rel = *allow_rel_fast_path.get_or_insert_with(|| {
                        if !resolver.uses_tsconfig() {
                            return true;
                        }
                        let ts = file_ts.get_or_insert_with(|| {
                            dir_cache.tsconfig_for_file(resolver, local_index, path, from_dir)
                        });
                        ts.as_deref().is_none_or(tsconfig_allows_relative_fast_path)
                    });
                    if can_fast_rel
                        && let Some(node_idx) =
                            idx_lookup.resolve_relative(from_dir, &d.specifier, &mut path_buf)
                    {
                        return (
                            d,
                            DepResolution::KnownLocal(node_idx as u32, DepKinds::LOCAL),
                            used,
                        );
                    }
                }
                if is_skipped_specifier(&d.specifier) {
                    return (
                        d,
                        DepResolution::Resolved(Resolved {
                            target: Target::Skip,
                            kinds: DepKinds::empty(),
                        }),
                        used,
                    );
                }
                if d.specifier.starts_with("node:") {
                    let r = classify_core(&d.specifier);
                    return (d, DepResolution::Resolved(r), used);
                }
                // Node picks `require` vs `import` conditions by how the dependency is written.
                let mode = if d.module_system == ModuleSystem::Cjs {
                    ResolveMode::Cjs
                } else {
                    ResolveMode::Esm
                };
                let res = if is_stylesheet {
                    DepResolution::Resolved(resolver.resolve_stylesheet_with_cached_context(
                        path,
                        &d.specifier,
                        mode,
                        &mut dir_cache.manifest,
                        None,
                        stylesheet_resolve_mode(d.stylesheet_ctx),
                    ))
                } else if let Some((ext, sm)) = sfc_style {
                    DepResolution::Resolved(resolver.resolve_stylesheet_as(
                        path,
                        &d.specifier,
                        mode,
                        &mut dir_cache.manifest,
                        None,
                        sm,
                        ext,
                    ))
                } else if !d.specifier.starts_with(['.', '/']) {
                    dir_cache.resolve_bare(
                        resolver,
                        local_index,
                        path,
                        from_dir,
                        &d.specifier,
                        mode,
                        &mut file_ts,
                        &mut path_buf,
                    )
                } else {
                    DepResolution::Resolved(resolver.resolve_with_cached_context(
                        path,
                        &d.specifier,
                        mode,
                        &mut dir_cache.manifest,
                        None,
                    ))
                };
                (d, res, used)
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

#[expect(clippy::too_many_arguments)]
fn process(
    resolver: &Resolver,
    extract_opts: &oxcruise_extract::ExtractOptions,
    local_index: Option<&LocalIndex<'_>>,
    run_id: u64,
    dir_cache: &mut DirResolveCache,
    overlay: Option<&OverlayFs>,
    reuse: Option<&CruiseReuseCache>,
    invalidation: Option<&ReuseInvalidation<'_>>,
    path: &Path,
    verified_regular: bool,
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
        let from_dir = path.parent().unwrap_or(path);
        dir_cache.prepare_dir(run_id, from_dir);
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
                    if oxcruise_extract::is_stylesheet_path(path) {
                        resolver.resolve_stylesheet_with_cached_context(
                            path,
                            &dep.specifier,
                            mode,
                            &mut dir_cache.manifest,
                            None,
                            stylesheet_resolve_mode(dep.stylesheet_ctx),
                        )
                    } else if let Some((ext, sm)) = sfc_stylesheet_resolve(dep.stylesheet_ctx) {
                        resolver.resolve_stylesheet_as(
                            path,
                            &dep.specifier,
                            mode,
                            &mut dir_cache.manifest,
                            None,
                            sm,
                            ext,
                        )
                    } else {
                        resolver.resolve_with_cached_context(
                            path,
                            &dep.specifier,
                            mode,
                            &mut dir_cache.manifest,
                            None,
                        )
                    }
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
        process_source(
            resolver,
            extract_opts,
            local_index,
            run_id,
            dir_cache,
            path,
            ov_res,
        )
    } else {
        SOURCE_BUF.with(|buf_cell| {
            let mut buf = buf_cell.borrow_mut();
            let source_res = read_file_into_inner(path, &mut buf, !verified_regular);
            process_source(
                resolver,
                extract_opts,
                local_index,
                run_id,
                dir_cache,
                path,
                source_res,
            )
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
    run_id: u64,
    pool: &rayon::ThreadPool,
) -> Vec<(usize, Processed)> {
    let buf_pool = BufferPool::new(MAX_IN_FLIGHT_BATCHES, BATCH_BUF_CAP);
    let (done_tx, done_rx) = mpsc::channel::<std::thread::Result<Vec<(usize, Processed)>>>();
    let mut results: Vec<(usize, Processed)> = Vec::with_capacity(initial.len());
    let mut panic_payload: Option<Box<dyn std::any::Any + Send>> = None;

    // Disjoint 4-way static chunks keep each macOS I/O thread in separate directory subtrees,
    // avoiding XNU APFS parent-vnode lock contention across concurrent `open()` calls.
    let chunk_len = initial.len().div_ceil(MACOS_IO_THREADS);

    pool.scope(|pool_scope| {
        std::thread::scope(|io_scope| {
            for slice in initial.chunks(chunk_len) {
                let done_tx = done_tx.clone();
                let pool_ref = &buf_pool;
                io_scope.spawn(move || {
                    for batch_indices in slice.chunks(IO_BATCH_SIZE) {
                        let mut pooled = pool_ref.acquire();
                        let mut used = 0usize;
                        let mut entries = Vec::with_capacity(batch_indices.len());
                        for &idx in batch_indices {
                            let NodeKey::Path(path) = &nodes[idx].key else {
                                unreachable!("initial entries are paths");
                            };
                            let range_res =
                                read_file_into_batch(path, pooled.as_mut_vec(), &mut used);
                            entries.push((idx, range_res));
                        }
                        let tx = done_tx.clone();
                        pool_scope.spawn(move |_| {
                            let batch_res = catch_unwind(AssertUnwindSafe(|| {
                                DIR_RESOLVE_CACHE.with(|cache_cell| {
                                    let mut dir_cache = cache_cell.borrow_mut();
                                    let mut out = Vec::with_capacity(entries.len());
                                    for (idx, range_res) in entries {
                                        let NodeKey::Path(path) = &nodes[idx].key else {
                                            unreachable!("initial entries are paths");
                                        };
                                        let source_res = range_res.and_then(|(start, end)| {
                                            std::str::from_utf8(&pooled.as_slice()[start..end])
                                                .map_err(|e| {
                                                    std::io::Error::new(
                                                        std::io::ErrorKind::InvalidData,
                                                        e,
                                                    )
                                                })
                                        });
                                        out.push((
                                            idx,
                                            process_source(
                                                resolver,
                                                extract_opts,
                                                local_index,
                                                run_id,
                                                &mut dir_cache,
                                                path,
                                                source_res,
                                            ),
                                        ));
                                    }
                                    out
                                })
                            }));
                            drop(pooled);
                            let _ = tx.send(batch_res);
                        });
                    }
                });
            }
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
    });

    if let Some(payload) = panic_payload {
        resume_unwind(payload);
    }
    results
}

/// Attach [`UsedNames`] directly to each dependency in `deps` from `imports`, avoiding a
/// per-file `FxHashMap` when `imports.len() <= 16` and moving without cloning when a specifier
/// appears once in `deps`.
fn used_names_for_deps(deps: &[RawDependency], imports: Vec<ImportFact>) -> Vec<UsedNames> {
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

    #[derive(Default)]
    enum AccSlot {
        #[default]
        Empty,
        Names(Vec<Box<str>>),
        All,
    }

    let accumulate = |slot: &mut AccSlot, imported: String, refs: UsedRefs| {
        if matches!(slot, AccSlot::All) {
            return;
        }
        let list = match slot {
            AccSlot::Empty => {
                *slot = AccSlot::Names(Vec::new());
                match slot {
                    AccSlot::Names(v) => v,
                    _ => unreachable!(),
                }
            }
            AccSlot::Names(v) => v,
            AccSlot::All => unreachable!(),
        };
        let members = match refs {
            UsedRefs::Members(m) if !m.is_empty() => Some(m),
            _ => None,
        };
        match (imported.as_str(), members) {
            // a namespace nobody narrowed, or never mentioned: any export may be read
            ("*", None) => *slot = AccSlot::All,
            ("*", Some(m)) => list.extend(m.into_iter().map(String::into_boxed_str)),
            (_, None) => {
                list.push(imported.into_boxed_str());
            }
            (name, Some(m)) => list.extend(
                m.into_iter()
                    .map(|m| format!("{name}.{m}").into_boxed_str()),
            ),
        }
    };

    let finish = |slot: AccSlot| -> Option<UsedNames> {
        match slot {
            AccSlot::Empty => None,
            AccSlot::All => Some(UsedNames::All),
            AccSlot::Names(mut list) => {
                if list.len() > 1 {
                    list.sort_unstable();
                    list.dedup();
                }
                Some(UsedNames::Names(list.into_boxed_slice()))
            }
        }
    };

    if imports.len() <= 16 {
        let mut acc: Vec<(String, ModuleSystem, AccSlot)> = Vec::with_capacity(imports.len());
        for i in imports {
            let slot = if let Some((_, _, s)) = acc
                .iter_mut()
                .find(|(k, ms, _)| *ms == i.module_system && *k == i.specifier)
            {
                s
            } else {
                let idx = acc.len();
                acc.push((i.specifier, i.module_system, AccSlot::Empty));
                &mut acc[idx].2
            };
            accumulate(slot, i.imported, i.refs);
        }
        let mut finalized: Vec<(String, ModuleSystem, Option<UsedNames>, u32)> = acc
            .into_iter()
            .map(|(spec, ms, slot)| (spec, ms, finish(slot), 0))
            .collect();
        for d in deps {
            if (is_static_es(d) || is_tracked_require(d))
                && let Some((_, _, _, count)) = finalized.iter_mut().find(|(k, ms, _, _)| {
                    *ms == d.module_system && k.as_str() == d.specifier.as_str()
                })
            {
                *count += 1;
            }
        }
        deps.iter()
            .map(|d| {
                let static_es = is_static_es(d);
                if !static_es && !is_tracked_require(d) {
                    return UsedNames::All;
                }
                let fallback = || {
                    if static_es {
                        UsedNames::none()
                    } else {
                        UsedNames::All
                    }
                };
                if let Some((_, _, used, rem)) = finalized.iter_mut().find(|(k, ms, _, _)| {
                    *ms == d.module_system && k.as_str() == d.specifier.as_str()
                }) {
                    *rem -= 1;
                    if *rem == 0 {
                        used.take().unwrap_or_else(fallback)
                    } else {
                        used.as_ref().cloned().unwrap_or_else(fallback)
                    }
                } else {
                    fallback()
                }
            })
            .collect()
    } else {
        let ms_idx = |ms: ModuleSystem| usize::from(ms == ModuleSystem::Cjs);
        let mut acc: FxHashMap<String, [AccSlot; 2]> = FxHashMap::default();
        for i in imports {
            let idx = ms_idx(i.module_system);
            let slots = if let Some(s) = acc.get_mut(i.specifier.as_str()) {
                s
            } else {
                acc.entry(i.specifier)
                    .or_insert_with(|| [AccSlot::Empty, AccSlot::Empty])
            };
            accumulate(&mut slots[idx], i.imported, i.refs);
        }
        let mut finalized: FxHashMap<String, [(Option<UsedNames>, u32); 2]> = acc
            .into_iter()
            .map(|(spec, [esm, cjs])| (spec, [(finish(esm), 0), (finish(cjs), 0)]))
            .collect();
        for d in deps {
            if (is_static_es(d) || is_tracked_require(d))
                && let Some(slots) = finalized.get_mut(d.specifier.as_str())
            {
                slots[ms_idx(d.module_system)].1 += 1;
            }
        }
        deps.iter()
            .map(|d| {
                let static_es = is_static_es(d);
                if !static_es && !is_tracked_require(d) {
                    return UsedNames::All;
                }
                let fallback = || {
                    if static_es {
                        UsedNames::none()
                    } else {
                        UsedNames::All
                    }
                };
                if let Some(slots) = finalized.get_mut(d.specifier.as_str()) {
                    let (used, rem) = &mut slots[ms_idx(d.module_system)];
                    *rem -= 1;
                    if *rem == 0 {
                        used.take().unwrap_or_else(fallback)
                    } else {
                        used.as_ref().cloned().unwrap_or_else(fallback)
                    }
                } else {
                    fallback()
                }
            })
            .collect()
    }
}

/// Whether a dependency can only be a static ES `import`/`export` or TypeScript `import()`
/// type expression, the forms whose used names are tracked individually.
fn is_static_es(dep: &RawDependency) -> bool {
    let tracked = DepKinds::IMPORT | DepKinds::EXPORT | DepKinds::TYPE_IMPORT;
    let other = DepKinds::SYNTAX_ANY
        .difference(tracked)
        .union(DepKinds::JSDOC)
        .union(DepKinds::JSDOC_BRACKET_IMPORT)
        .union(DepKinds::JSDOC_IMPORT_TAG);
    dep.module_system == ModuleSystem::Esm
        && dep.kinds.intersects(tracked)
        && !dep.kinds.intersects(other)
}

/// Whether a dependency is a plain CJS `require(...)` whose binding/member usage can be narrowed
/// when `ImportFact`s were collected for its specifier.
fn is_tracked_require(dep: &RawDependency) -> bool {
    let other = DepKinds::SYNTAX_ANY
        .difference(DepKinds::REQUIRE)
        .union(DepKinds::JSDOC)
        .union(DepKinds::JSDOC_BRACKET_IMPORT)
        .union(DepKinds::JSDOC_IMPORT_TAG);
    dep.module_system == ModuleSystem::Cjs
        && dep.kinds.contains(DepKinds::REQUIRE)
        && !dep.kinds.intersects(other)
}

/// The graph is built on the calling thread, which sleeps while the pool parses; only the
/// parse-and-resolve jobs run on the pool.
#[expect(clippy::too_many_arguments)]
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
        nodes: Vec::with_capacity(entries.len() + 64),
        cores: FxHashMap::default(),
        unresolved: FxHashMap::default(),
        paths: FxHashMap::with_capacity_and_hasher(entries.len() + 64, Default::default()),
        pending: 0,
    };

    let entries_len = entries.len();
    let mut queue: Vec<Work> = Vec::with_capacity(entries_len);
    let mut initial: Vec<usize> = Vec::with_capacity(entries_len);
    let mut has_extensionless_path = false;

    // Build `LocalIndexSets` concurrently on a rayon worker while registering initial entry nodes.
    let register_entries =
        |g: &mut Discoverer<'_>, initial: &mut Vec<usize>, has_extless: &mut bool| {
            let check_dnf = !opts.do_not_follow.is_empty();
            for e in entries {
                let idx = match g.paths.entry(PathKey(e)) {
                    std::collections::hash_map::Entry::Occupied(occ) => {
                        occ.get().expect("entry paths are always Some")
                    }
                    std::collections::hash_map::Entry::Vacant(vac) => {
                        let path = &vac.key().0;
                        if !*has_extless && path_basename_has_no_dot(path) {
                            *has_extless = true;
                        }
                        let rel = resolver.relative(path);
                        let not_followed = !oxcruise_extract::is_source_path(path)
                            || (check_dnf && opts.do_not_follow.is_match(&rel));
                        let idx = g.nodes.len();
                        g.nodes.push(Node {
                            key: NodeKey::Path(path.clone()),
                            kind: ModuleKind::Local,
                            rel,
                            depth: u32::MAX,
                            not_followed,
                            spawned: false,
                            out: OutTargets::Unexpanded,
                            processed: None,
                        });
                        vac.insert(Some(idx));
                        idx
                    }
                };
                if g.nodes[idx].depth > 0 {
                    g.nodes[idx].depth = 0;
                    if g.wants_exploring(idx, 0) && !g.nodes[idx].spawned {
                        g.nodes[idx].spawned = true;
                        initial.push(idx);
                    }
                }
            }
        };

    let local_sets: Option<LocalIndexSets> = if let Some(meta) = walk_meta {
        if pool.current_num_threads() > 1 && entries_len >= 256 {
            let mut sets_out: Option<LocalIndexSets> = None;
            let sets_slot = &mut sets_out;
            pool.in_place_scope(|s| {
                s.spawn(move |_| {
                    *sets_slot = LocalIndexSets::try_new(opts, meta, overlay);
                });
                register_entries(&mut g, &mut initial, &mut has_extensionless_path);
            });
            sets_out
        } else {
            register_entries(&mut g, &mut initial, &mut has_extensionless_path);
            LocalIndexSets::try_new(opts, meta, overlay)
        }
    } else {
        register_entries(&mut g, &mut initial, &mut has_extensionless_path);
        None
    };

    let run_id = NEXT_DISCOVER_RUN_ID.fetch_add(1, Ordering::Relaxed);
    let mut known_pkgs: Option<KnownPkgJsonDirs> = None;

    // Process the entire initial entry batch with rayon work-stealing (no per-file channel traffic).
    if !initial.is_empty() {
        let local_index =
            local_sets.map(|sets| sets.into_local_index(&g.paths, has_extensionless_path));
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
                run_id,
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
                        DIR_RESOLVE_CACHE.with(|cache_cell| {
                            let mut dir_cache = cache_cell.borrow_mut();
                            (
                                idx,
                                process(
                                    resolver,
                                    extract_opts,
                                    local_index_ref,
                                    run_id,
                                    &mut dir_cache,
                                    overlay,
                                    reuse,
                                    invalidation,
                                    path,
                                    true,
                                ),
                            )
                        })
                    })
                    .collect()
            })
        };
        if let Some(idx) = local_index
            && idx.complete_walk
        {
            known_pkgs = Some(KnownPkgJsonDirs {
                walked_dirs_exact: idx.walked_dirs_exact,
                pkg_json_dirs: idx.pkg_json_dirs,
            });
        }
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
                                DIR_RESOLVE_CACHE.with(|cache_cell| {
                                    let mut dir_cache = cache_cell.borrow_mut();
                                    process(
                                        resolver,
                                        extract_opts,
                                        None,
                                        run_id,
                                        &mut dir_cache,
                                        overlay,
                                        reuse,
                                        invalidation,
                                        &path,
                                        false,
                                    )
                                })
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
    Discovered {
        nodes: g.nodes,
        known_pkgs,
    }
}

struct Discoverer<'a> {
    opts: &'a CruiseOptions,
    resolver: &'a Resolver,
    nodes: Vec<Node>,
    cores: FxHashMap<String, usize>,
    unresolved: FxHashMap<String, usize>,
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

    fn unresolved_node(&mut self, specifier: &str) -> usize {
        if let Some(&i) = self.unresolved.get(specifier) {
            return i;
        }
        let i = self.nodes.len();
        self.unresolved.insert(specifier.to_string(), i);
        self.nodes.push(Node {
            key: NodeKey::Unresolved,
            kind: ModuleKind::Unresolved,
            rel: specifier.to_string(),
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
                        .all(|(_, r, _)| matches!(r, DepResolution::KnownLocal(_, _)))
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
                    .map(|(dep, r, _)| match r {
                        DepResolution::KnownLocal(t, _) => *t,
                        DepResolution::Resolved(r) => self
                            .target_node(r, &dep.specifier)
                            .map_or(NO_TARGET, |t| t as u32),
                    })
                    .collect(),
                Processed::Reused { cached, .. } => cached
                    .deps
                    .iter()
                    .map(|(dep, r, _)| {
                        self.target_node(r, &dep.specifier)
                            .map_or(NO_TARGET, |t| t as u32)
                    })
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

    fn reach_inline_known_local(&mut self, idx: usize, next_depth: u32, _queue: &mut Vec<Work>) {
        // Every `KnownLocal` target comes from `LocalIndex`, which is built solely from initial
        // entries whose `depth` is already `0`. Since `next_depth >= 1`, no target can ever have
        // `depth > next_depth`.
        #[cfg(debug_assertions)]
        if let Some(Processed::Owned(ref p)) = self.nodes[idx].processed {
            for (_, r, _) in &p.deps {
                if let DepResolution::KnownLocal(t, _) = *r {
                    debug_assert!(
                        self.nodes[t as usize].depth <= next_depth,
                        "KnownLocal target {t} had depth {} > {next_depth}",
                        self.nodes[t as usize].depth
                    );
                }
            }
        }
        #[cfg(not(debug_assertions))]
        let _ = (idx, next_depth);
    }

    /// Node for a resolved dependency, or `None` if the filters drop it.
    fn target_node(&mut self, r: &Resolved, specifier: &str) -> Option<usize> {
        let opts = self.opts;
        let keep = |rel: &str| !opts.ignore.is_match(rel);
        match &r.target {
            Target::Skip => None,
            Target::Core(name) => keep(name).then(|| self.core_node(name)),
            Target::Unresolved(_) => keep(specifier).then(|| self.unresolved_node(specifier)),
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

/// Reorder `data` in place so that the new `data[i]` is the old `data[perm[i]]`.
fn permute_in_place<T>(data: &mut [T], perm: &mut [u32]) {
    for i in 0..data.len() {
        let mut current = i;
        while perm[current] as usize != i {
            let next = perm[current] as usize;
            data.swap(current, next);
            perm[current] = current as u32;
            current = next;
        }
        perm[current] = current as u32;
    }
}

struct FreezeChunk {
    modules: Vec<Module>,
    edges: Vec<Edge>,
    out_counts: Vec<u32>,
    out_to: Vec<ModuleId>,
    out_flags: Vec<u8>,
}

fn materialize_chunk(
    chunk_start: usize,
    nodes: &mut [Node],
    remap: Option<&[u32]>,
    manifest_of_node: &[Option<u32>],
    ws: &Workspace,
    extract_symbols: bool,
) -> FreezeChunk {
    let chunk_len = nodes.len();
    let has_ws_packages = !ws.packages.is_empty();
    let mut edge_cap = 0usize;
    for n in nodes.iter() {
        if let Some(p) = &n.processed {
            match p {
                Processed::Owned(p) => edge_cap += p.deps.len(),
                Processed::Reused { cached, .. } => edge_cap += cached.deps.len(),
            }
        }
    }

    let mut modules: Vec<Module> = Vec::with_capacity(chunk_len);
    let mut edges: Vec<Edge> = Vec::with_capacity(edge_cap);
    let mut out_counts: Vec<u32> = Vec::with_capacity(chunk_len);
    let mut out_to: Vec<ModuleId> = Vec::with_capacity(edge_cap);
    let mut out_flags: Vec<u8> = Vec::with_capacity(edge_cap);
    // `package_of` scans every workspace package, and a folder's files share the answer.
    let mut package_of_dir: FxHashMap<&Path, Option<u32>> = FxHashMap::default();
    let map_id = |old: u32| -> ModuleId {
        ModuleId(match remap {
            Some(r) => r[old as usize],
            None => old,
        })
    };

    for (offset, n) in nodes.iter_mut().enumerate() {
        let from_idx = chunk_start + offset;
        let from_id = ModuleId(from_idx as u32);
        let mut m = Module::new(std::mem::take(&mut n.rel), n.kind);
        if has_ws_packages && let NodeKey::Path(p) = &n.key {
            m.package = match p.parent() {
                Some(dir) => *package_of_dir
                    .entry(dir)
                    .or_insert_with(|| ws.package_of(dir).map(|i| i as u32)),
                None => ws.package_of(p).map(|i| i as u32),
            };
        }
        m.manifest = if manifest_of_node.is_empty() {
            None
        } else {
            manifest_of_node[from_idx]
        };
        m.not_followed = n.not_followed || (n.kind == ModuleKind::Local && n.processed.is_none());

        let out = std::mem::replace(&mut n.out, OutTargets::Unexpanded);
        let processed = n.processed.take();
        let edge_start = edges.len();

        if let Some(mut p) = processed {
            match &mut p {
                Processed::Owned(p) => {
                    m.parse_error = p.parse_error.take();
                    m.suppressed = std::mem::take(&mut p.file_suppressions);
                }
                Processed::Reused { cached, .. } => {
                    m.parse_error = cached.parse_error.clone();
                    m.suppressed = cached.file_suppressions.clone();
                }
            }
            if !matches!(out, OutTargets::Unexpanded) {
                match (p, out) {
                    (Processed::Owned(p), OutTargets::InlineKnownLocal) => {
                        let has_exports = !p.exports.is_empty();
                        let has_reexports = p.exports.iter().any(|e| e.from.is_some());
                        let mut leads_to: FxHashMap<String, ModuleId> = FxHashMap::default();
                        for (dep, res, used) in p.deps {
                            let DepResolution::KnownLocal(to_old, res_kinds) = res else {
                                unreachable!("InlineKnownLocal only contains KnownLocal deps");
                            };
                            let to = map_id(to_old);
                            let kinds = dep.kinds | res_kinds;
                            if has_reexports {
                                note_target(&mut leads_to, &dep, to);
                            }
                            edges.push(Edge {
                                from: from_id,
                                to,
                                specifier: dep.specifier,
                                kinds,
                                module_system: dep.module_system,
                                loc: Some(dep.loc),
                                suppressed: dep.suppressed,
                                used,
                            });
                        }
                        if has_exports {
                            m.exports = p
                                .exports
                                .into_iter()
                                .map(|e| {
                                    let from =
                                        e.from.as_deref().and_then(|s| leads_to.get(s)).copied();
                                    export_of(e, from)
                                })
                                .collect();
                        }
                    }
                    (Processed::Owned(p), OutTargets::Explicit(out)) => {
                        let has_exports = !p.exports.is_empty();
                        let has_reexports = p.exports.iter().any(|e| e.from.is_some());
                        // where each specifier of this file leads, only built when the module has re-exports
                        let mut leads_to: FxHashMap<String, ModuleId> = FxHashMap::default();
                        for ((dep, res, used), target) in p.deps.into_iter().zip(out) {
                            let (to_old, res_kinds, is_unresolved) = match (&res, target) {
                                (DepResolution::KnownLocal(_, res_kinds), t) if t != NO_TARGET => {
                                    (t, *res_kinds, false)
                                }
                                (DepResolution::Resolved(r), t) if t != NO_TARGET => {
                                    (t, r.kinds, matches!(r.target, Target::Unresolved(_)))
                                }
                                _ => continue,
                            };
                            let to = map_id(to_old);
                            let mut kinds = dep.kinds | res_kinds;
                            if is_unresolved {
                                kinds |= DepKinds::UNKNOWN;
                            }
                            if has_reexports {
                                note_target(&mut leads_to, &dep, to);
                            }
                            edges.push(Edge {
                                from: from_id,
                                to,
                                specifier: dep.specifier,
                                kinds,
                                module_system: dep.module_system,
                                loc: Some(dep.loc),
                                suppressed: dep.suppressed,
                                used,
                            });
                        }
                        if has_exports {
                            m.exports = p
                                .exports
                                .into_iter()
                                .map(|e| {
                                    let from =
                                        e.from.as_deref().and_then(|s| leads_to.get(s)).copied();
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
                        let mut leads_to: FxHashMap<String, ModuleId> = FxHashMap::default();
                        let mut own_used_iter = own_used.into_iter();
                        for ((dep, res, cached_used), target) in cached.deps.iter().zip(out) {
                            let own_u = own_used_iter.next();
                            if target == NO_TARGET {
                                continue;
                            }
                            let to = map_id(target);
                            let mut kinds = dep.kinds | res.kinds;
                            if matches!(res.target, Target::Unresolved(_)) {
                                kinds |= DepKinds::UNKNOWN;
                            }
                            if has_reexports {
                                note_target(&mut leads_to, dep, to);
                            }
                            let used = if !extract_symbols {
                                UsedNames::All
                            } else if use_own_symbols {
                                own_u.unwrap_or(UsedNames::All)
                            } else {
                                cached_used.clone()
                            };
                            edges.push(Edge {
                                from: from_id,
                                to,
                                specifier: dep.specifier.clone(),
                                kinds,
                                module_system: dep.module_system,
                                loc: Some(dep.loc),
                                suppressed: dep.suppressed.clone(),
                                used,
                            });
                        }
                        if has_exports {
                            m.exports = if use_own_symbols {
                                own_exports
                                    .into_iter()
                                    .map(|e| {
                                        let from = e
                                            .from
                                            .as_deref()
                                            .and_then(|s| leads_to.get(s))
                                            .copied();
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
                                            .copied();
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
        }

        // Stable sort so exports of one name keep their source order.
        if m.exports.len() > 1 && !m.exports.windows(2).all(|w| w[0].name <= w[1].name) {
            m.exports.sort_by(|a, b| a.name.cmp(&b.name));
        }

        let edge_slice = &mut edges[edge_start..];
        Graph::sort_out_edges(edge_slice);
        // Merge duplicate edges only when distinct stylesheet contexts (`@use` vs `@import url`)
        // for the same specifier resolved to the same target module.
        merge_same_target_edges(&mut edges, edge_start);
        for e in &edges[edge_start..] {
            out_to.push(e.to);
            out_flags.push(u8::from(e.is_type_only()));
        }
        out_counts.push((edges.len() - edge_start) as u32);
        modules.push(m);
    }

    // Drop `package_of_dir` before releasing `NodeKey::Path` buffers in parallel on workers.
    drop(package_of_dir);
    for n in nodes.iter_mut() {
        n.key = NodeKey::Unresolved;
    }

    FreezeChunk {
        modules,
        edges,
        out_counts,
        out_to,
        out_flags,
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
    let n = d.nodes.len();

    // Put `d.nodes` into final `(path, kind)`-sorted order up front so workers materialize
    // directly into deterministic `ModuleId`s across any thread count.
    fn node_key(node: &Node) -> (&str, u8) {
        (node.rel.as_str(), node.kind as u8)
    }
    let already_sorted = d
        .nodes
        .windows(2)
        .all(|w| node_key(&w[0]) <= node_key(&w[1]));
    let remap: Option<Vec<u32>> = if already_sorted {
        None
    } else {
        let mut order: Vec<u32> = (0..n as u32).collect();
        // Adaptive driftsort is O(N + K log K) when local entries are sorted and K non-locals follow.
        order.sort_by(|&a, &b| node_key(&d.nodes[a as usize]).cmp(&node_key(&d.nodes[b as usize])));
        let mut remap = vec![0u32; n];
        for (new, &old) in order.iter().enumerate() {
            remap[old as usize] = new as u32;
        }
        permute_in_place(&mut d.nodes, &mut order);
        Some(remap)
    };

    let (reuse_manifests, pending_manifests, manifest_of_node) = if opts.manifests {
        if let Some(cache) = reusable_manifests
            && let Some((decls, of_node)) = try_reuse_manifests(resolver, cache, &d)
        {
            (Some(decls), None, of_node)
        } else {
            let (sorted_manifests, of_node) = resolve_manifest_owners(resolver, &d);
            (None, Some(sorted_manifests), of_node)
        }
    } else {
        (Some(vec![]), None, vec![])
    };

    let build_graph = |nodes: &mut [Node]| -> Graph {
        if n >= 512 && pool.current_num_threads() > 1 {
            let chunk_size = (n / (pool.current_num_threads() * 4)).clamp(128, 2048);
            let remap_ref = remap.as_deref();
            let manifest_ref = manifest_of_node.as_slice();
            let chunks: Vec<FreezeChunk> = nodes
                .par_chunks_mut(chunk_size)
                .enumerate()
                .map(|(chunk_idx, slice)| {
                    materialize_chunk(
                        chunk_idx * chunk_size,
                        slice,
                        remap_ref,
                        manifest_ref,
                        ws,
                        opts.extract.symbols,
                    )
                })
                .collect();
            let total_edges: usize = chunks.iter().map(|c| c.edges.len()).sum();
            let mut modules = Vec::with_capacity(n);
            let mut edges = Vec::with_capacity(total_edges);
            let mut out_off = Vec::with_capacity(n + 1);
            out_off.push(0u32);
            let mut out_to = Vec::with_capacity(total_edges);
            let mut out_flags = Vec::with_capacity(total_edges);
            let mut acc = 0u32;
            for chunk in chunks {
                modules.extend(chunk.modules);
                edges.extend(chunk.edges);
                out_to.extend(chunk.out_to);
                out_flags.extend(chunk.out_flags);
                for count in chunk.out_counts {
                    acc += count;
                    out_off.push(acc);
                }
            }
            Graph::from_ordered_parts(modules, edges, out_off, out_to, out_flags)
        } else {
            let chunk = materialize_chunk(
                0,
                nodes,
                remap.as_deref(),
                &manifest_of_node,
                ws,
                opts.extract.symbols,
            );
            let mut out_off = Vec::with_capacity(n + 1);
            out_off.push(0u32);
            let mut acc = 0u32;
            for count in chunk.out_counts {
                acc += count;
                out_off.push(acc);
            }
            Graph::from_ordered_parts(
                chunk.modules,
                chunk.edges,
                out_off,
                chunk.out_to,
                chunk.out_flags,
            )
        }
    };

    // Graph materialization only needs `manifest_of_node`, while declared manifest parsing
    // (`PreloadedInstalled` + `tool_configs::discover`) only needs `sorted_manifests`. Overlap
    // both on the pool so manifest I/O and graph CSR construction run concurrently.
    let (graph, manifests) = if let Some(sorted_manifests) = pending_manifests {
        pool.install(|| {
            rayon::join(
                || build_graph(&mut d.nodes),
                || build_declared_manifests(opts, resolver, &sorted_manifests, overlay),
            )
        })
    } else {
        let graph = pool.install(|| build_graph(&mut d.nodes));
        (graph, reuse_manifests.unwrap_or_default())
    };

    CruiseOutput {
        graph,
        root: opts.root.clone(),
        workspace: ws.packages.clone(),
        manifests,
        file_tree: None,
        timings: CruiseTimings::default(),
    }
}

fn stylesheet_resolve_mode(ctx: StylesheetContext) -> StylesheetResolveMode {
    match ctx {
        StylesheetContext::Default | StylesheetContext::Sfc(_) => StylesheetResolveMode::Default,
        StylesheetContext::Url | StylesheetContext::SfcUrl(_) => StylesheetResolveMode::PreferCss,
        StylesheetContext::JsModule | StylesheetContext::SfcJsModule(_) => {
            StylesheetResolveMode::JsFirst
        }
    }
}

fn sfc_stylesheet_resolve(ctx: StylesheetContext) -> Option<(&'static str, StylesheetResolveMode)> {
    match ctx {
        StylesheetContext::Sfc(lang) => Some((lang.as_ext(), StylesheetResolveMode::Default)),
        StylesheetContext::SfcUrl(lang) => Some((lang.as_ext(), StylesheetResolveMode::PreferCss)),
        StylesheetContext::SfcJsModule(lang) => {
            Some((lang.as_ext(), StylesheetResolveMode::JsFirst))
        }
        StylesheetContext::Default | StylesheetContext::Url | StylesheetContext::JsModule => None,
    }
}

/// Merge adjacent sorted edges in `edges[start..]` that share `(to, specifier, module_system,
/// is_type_only)`. Only triggered when a stylesheet references the same specifier under two
/// different contexts (e.g. `@use './theme'` and `@import url('./theme')`) that resolve to the
/// same target.
fn merge_same_target_edges(edges: &mut Vec<Edge>, start: usize) {
    let slice = &edges[start..];
    if slice.len() <= 1 {
        return;
    }
    let has_dup = slice.windows(2).any(|w| {
        w[0].to == w[1].to
            && w[0].module_system == w[1].module_system
            && w[0].is_type_only() == w[1].is_type_only()
            && w[0].specifier == w[1].specifier
    });
    if !has_dup {
        return;
    }
    let mut write = start;
    for read in (start + 1)..edges.len() {
        let same = edges[write].to == edges[read].to
            && edges[write].module_system == edges[read].module_system
            && edges[write].is_type_only() == edges[read].is_type_only()
            && edges[write].specifier == edges[read].specifier;
        if same {
            let src_kinds = edges[read].kinds;
            let src_loc = edges[read].loc;
            let src_supp = std::mem::take(&mut edges[read].suppressed);
            let src_used = std::mem::replace(&mut edges[read].used, UsedNames::none());
            let dst = &mut edges[write];
            dst.kinds |= src_kinds;
            match (dst.loc, src_loc) {
                (Some(a), Some(b)) if (b.line, b.col) < (a.line, a.col) => dst.loc = Some(b),
                (None, Some(b)) => dst.loc = Some(b),
                _ => {}
            }
            dst.suppressed = intersect_edge_suppressions(&dst.suppressed, &src_supp);
            merge_used_names(&mut dst.used, src_used);
        } else {
            write += 1;
            if write != read {
                edges.swap(write, read);
            }
        }
    }
    edges.truncate(write + 1);
}

fn merge_used_names(dst: &mut UsedNames, src: UsedNames) {
    match (&mut *dst, src) {
        (UsedNames::All, _) => {}
        (_, UsedNames::All) => *dst = UsedNames::All,
        (UsedNames::Names(a), UsedNames::Names(b)) => {
            if b.is_empty() {
                return;
            }
            if a.is_empty() {
                *a = b;
                return;
            }
            let mut merged = Vec::with_capacity(a.len() + b.len());
            merged.extend(std::mem::take(a).into_vec());
            merged.extend(b.into_vec());
            merged.sort_unstable();
            merged.dedup();
            *a = merged.into_boxed_slice();
        }
    }
}

fn intersect_edge_suppressions(a: &[String], b: &[String]) -> Vec<String> {
    if a.is_empty() || b.is_empty() {
        return vec![];
    }
    let a_all = a.iter().any(|r| r == "*");
    let b_all = b.iter().any(|r| r == "*");
    if a_all && b_all {
        return vec!["*".to_string()];
    }
    if a_all {
        return b.to_vec();
    }
    if b_all {
        return a.to_vec();
    }
    a.iter().filter(|r| b.contains(r)).cloned().collect()
}

/// Remember where `dep` leads, for the re-exports that read from its specifier. An ES
/// `export … from` decides: another dependency on the same specifier (a `require`) may resolve to
/// another file when the package's `exports` differ by condition.
fn note_target(leads_to: &mut FxHashMap<String, ModuleId>, dep: &RawDependency, to: ModuleId) {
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

/// Find the `package.json` of every source module and return the unique manifests sorted by
/// directory alongside the per-node manifest index map.
fn resolve_manifest_owners(
    resolver: &Resolver,
    d: &Discovered,
) -> (Vec<Arc<Manifest>>, Vec<Option<u32>>) {
    let mut manifests_found: Vec<Arc<Manifest>> = vec![];
    let mut dir_to_slot: FxHashMap<PathKey, usize> = FxHashMap::default();
    #[cfg(unix)]
    let mut manifest_of_dir: FxHashMap<&OsStr, Option<usize>> = FxHashMap::default();
    #[cfg(not(unix))]
    let mut manifest_of_dir: FxHashMap<&Path, Option<usize>> = FxHashMap::default();
    let mut owner: Vec<(usize, usize)> = vec![];
    let mut visited: Vec<&Path> = Vec::new();
    let known_pkgs = d.known_pkgs.as_ref();
    let mut last_parent: Option<&Path> = None;
    let mut last_slot: Option<usize> = None;

    for (i, n) in d.nodes.iter().enumerate() {
        let NodeKey::Path(p) = &n.key else { continue };
        if n.kind != ModuleKind::Local {
            continue;
        }
        let Some(parent) = p.parent() else { continue };
        let slot = if last_parent.is_some_and(|lp| lp.as_os_str() == parent.as_os_str()) {
            last_slot
        } else {
            let s = if let Some(&cached) = manifest_of_dir.get(path_lookup(parent)) {
                cached
            } else if let Some(known) = known_pkgs {
                visited.clear();
                let mut cur = parent;
                let resolved = loop {
                    if let Some(&cached) = manifest_of_dir.get(path_lookup(cur)) {
                        break cached;
                    }
                    if known.is_dir_walked(cur) && !known.pkg_json_dirs.contains(path_lookup(cur)) {
                        visited.push(cur);
                        if let Some(up) = cur.parent() {
                            cur = up;
                            continue;
                        }
                    }
                    let s = resolver.nearest_manifest(cur).map(|m| {
                        if let Some(&existing) = dir_to_slot.get(path_lookup(&m.dir)) {
                            existing
                        } else {
                            let idx = manifests_found.len();
                            dir_to_slot.insert(PathKey(m.dir.clone()), idx);
                            manifests_found.push(m);
                            idx
                        }
                    });
                    manifest_of_dir.insert(path_lookup(cur), s);
                    break s;
                };
                for dir in visited.drain(..) {
                    manifest_of_dir.insert(path_lookup(dir), resolved);
                }
                resolved
            } else {
                let s = resolver.nearest_manifest(parent).map(|m| {
                    if let Some(&existing) = dir_to_slot.get(path_lookup(&m.dir)) {
                        existing
                    } else {
                        let idx = manifests_found.len();
                        dir_to_slot.insert(PathKey(m.dir.clone()), idx);
                        manifests_found.push(m);
                        idx
                    }
                });
                manifest_of_dir.insert(path_lookup(parent), s);
                s
            };
            last_parent = Some(parent);
            last_slot = s;
            s
        };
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
    let mut manifest_of_node = vec![None; d.nodes.len()];
    for (node, slot) in owner {
        manifest_of_node[node] = Some(remap[slot]);
    }

    let sorted_manifests: Vec<Arc<Manifest>> = order
        .into_iter()
        .map(|slot| Arc::clone(&manifests_found[slot]))
        .collect();
    (sorted_manifests, manifest_of_node)
}

/// Build [`DeclaredManifest`]s for `sorted_manifests` (including installed peer metadata and
/// tool-config facts when requested). Called inside the active rayon pool so work steals freely.
fn build_declared_manifests(
    opts: &CruiseOptions,
    resolver: &Resolver,
    sorted_manifests: &[Arc<Manifest>],
    overlay: Option<&OverlayFs>,
) -> Vec<DeclaredManifest> {
    if sorted_manifests.is_empty() {
        return vec![];
    }
    let preloaded = opts.manifest_peers.then(|| {
        let requests: Vec<(&Path, &str)> = sorted_manifests
            .iter()
            .flat_map(|m| m.dep_names().map(move |name| (m.dir.as_path(), name)))
            .collect();
        let candidates =
            PreloadedInstalled::candidate_paths(&requests, &opts.root, resolver.workspace());
        let entries = candidates
            .into_par_iter()
            .map(|(pkg_json, name)| PreloadedInstalled::read_candidate(pkg_json, &name, overlay))
            .collect();
        PreloadedInstalled::from_entries(entries)
    });

    let canon_root = opts
        .manifest_tool_configs
        .then(|| std::fs::canonicalize(&opts.root).ok())
        .flatten();
    // reading and scanning each file is independent; `collect` keeps the order of `sorted_manifests`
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
                    crate::tool_configs::discover_with_canon_root(
                        canon_root.as_deref(),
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
}

/// Attempt to reuse Head's `DeclaredManifest`s when `!overlay.resolve_config_changed`, remapping each
/// local module's `manifest` index by directory lookup. Returns `None` if a base module belongs to
/// a manifest directory that Head did not visit (falling back to `attach_manifests`).
fn try_reuse_manifests(
    resolver: &Resolver,
    cache: &CruiseReuseCache,
    d: &Discovered,
) -> Option<(Vec<DeclaredManifest>, Vec<Option<u32>>)> {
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
    let mut manifest_of_node = vec![None; d.nodes.len()];
    for (node, head_idx) in owner {
        manifest_of_node[node] = Some(remap[head_idx]);
    }
    Some((out, manifest_of_node))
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
        let cached_base = cruise_base_in_pool(&opts, &pool, &overlay, &cache).unwrap();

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
        let uncached_base = cruise_base_in_pool(&opts, &pool, &overlay, &empty_cache).unwrap();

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
        let base = cruise_base_in_pool(&opts, &pool, &overlay, &cache).unwrap();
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
            has_complete_walk: expanded.has_complete_walk,
            walked_dirs: expanded.walked_dirs.clone(),
            walked_dirs_exact: expanded.walked_dirs_exact.clone(),
            pruned_dirs: expanded.pruned_dirs.clone(),
            nm_dirs: expanded.nm_dirs.clone(),
            ignored_source_files: expanded.ignored_source_files.clone(),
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
            has_complete_walk: expanded.has_complete_walk,
            walked_dirs: expanded.walked_dirs,
            walked_dirs_exact: expanded.walked_dirs_exact,
            pruned_dirs: expanded.pruned_dirs,
            nm_dirs: expanded.nm_dirs,
            ignored_source_files: expanded.ignored_source_files,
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
            has_complete_walk: expanded_nc.has_complete_walk,
            walked_dirs: expanded_nc.walked_dirs,
            walked_dirs_exact: expanded_nc.walked_dirs_exact,
            pruned_dirs: expanded_nc.pruned_dirs,
            nm_dirs: expanded_nc.nm_dirs,
            ignored_source_files: expanded_nc.ignored_source_files,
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

    #[cfg(unix)]
    #[test]
    fn read_file_into_rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.ts");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should run on unix");
        assert!(status.success());

        let mut buf = Vec::new();
        let err = read_file_into(&fifo, &mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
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

    #[test]
    fn parallel_freeze_is_deterministic_and_matches_graph_build() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        // > 512 modules to exercise the parallel freeze path, with builtins, unresolved
        // specifiers (which sort before `src/`), type-only imports, and re-exports.
        let count = 600usize;
        for i in 0..count {
            let next = (i + 1) % count;
            let mut src = format!(
                "import {{ v as n }} from './m{next:04}';\n\
                 import type {{ T }} from './m{next:04}';\n\
                 export {{ v as re{i} }} from './m{next:04}';\n\
                 export type T = number;\n\
                 export const v = n + {i};\n"
            );
            if i % 50 == 0 {
                src.push_str("import fs from 'node:fs';\nimport 'missing-dep';\n");
            }
            std::fs::write(root.join(format!("src/m{i:04}.ts")), src).unwrap();
        }

        let run = |threads: usize| {
            let mut opts = CruiseOptions::new(&root, vec!["src".to_string()]);
            opts.threads = Some(threads);
            opts.extract.symbols = true;
            cruise(&opts).unwrap().graph
        };

        let g1 = run(1);
        let g2 = run(2);
        let g8 = run(8);
        let rebuilt = Graph::build(g1.modules().to_vec(), g1.edges().to_vec());

        let assert_graph_eq = |a: &Graph, b: &Graph| {
            assert_eq!(a.modules(), b.modules());
            assert_eq!(a.edges(), b.edges());
            assert_eq!(a.out_offsets(), b.out_offsets());
            assert_eq!(a.in_offsets(), b.in_offsets());
            assert_eq!(a.in_edge_table(), b.in_edge_table());
            for id in a.module_ids() {
                assert_eq!(a.out_targets(id), b.out_targets(id));
                assert_eq!(a.out_flags(id), b.out_flags(id));
                assert_eq!(a.in_sources(id), b.in_sources(id));
                assert_eq!(a.in_flags(id), b.in_flags(id));
            }
        };

        assert_graph_eq(&g1, &g2);
        assert_graph_eq(&g1, &g8);
        assert_graph_eq(&g1, &rebuilt);
        let missing = g1.find("missing-dep").expect("unresolved module present");
        assert_eq!(g1.module(missing).kind, ModuleKind::Unresolved);
        assert!(!g1.module(missing).not_followed);
        assert!(g1.in_degree(missing) > 0);
        for &eid in g1.in_edge_ids(missing) {
            assert!(g1.edge(eid).kinds.contains(DepKinds::UNKNOWN));
        }
    }

    #[test]
    fn tsconfig_paths_and_base_url_fast_path_matches_oxc_resolver() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src/utils")).unwrap();
        std::fs::create_dir_all(root.join("src/fallback")).unwrap();
        std::fs::create_dir_all(root.join("src/dirmod")).unwrap();
        std::fs::create_dir_all(root.join("src/base")).unwrap();
        std::fs::create_dir_all(root.join("packages/shared/src")).unwrap();

        // Workspace root + workspace package that ALSO has a tsconfig.paths entry.
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("packages/shared/package.json"),
            r#"{"name":"@repo/shared","main":"./src/index.ts"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("packages/shared/src/index.ts"),
            "export const shared = 1;\n",
        )
        .unwrap();

        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "baseUrl": ".",
                    "paths": {
                        "@/*": ["./src/*"],
                        "@multi/*": ["./src/utils/*", "./src/fallback/*"],
                        "@exact": ["./src/utils/exact.ts"],
                        "@repo/shared": ["./packages/shared/src/index.ts"]
                    }
                },
                "include": ["src", "packages"]
            }"#,
        )
        .unwrap();

        std::fs::write(root.join("src/utils/helper.ts"), "export const h = 1;\n").unwrap();
        std::fs::write(root.join("src/utils/exact.ts"), "export const e = 1;\n").unwrap();
        std::fs::write(root.join("src/utils/data.json"), "{\"ok\":true}\n").unwrap();
        std::fs::write(root.join("src/fallback/fb.ts"), "export const fb = 1;\n").unwrap();
        std::fs::write(root.join("src/dirmod/index.ts"), "export const dm = 1;\n").unwrap();
        std::fs::write(root.join("src/base/via_base.ts"), "export const b = 1;\n").unwrap();

        std::fs::write(
            root.join("src/index.ts"),
            concat!(
                "import '@/utils/helper';\n",
                "import '@/utils/helper.js';\n",
                "import '@/dirmod';\n",
                "import '@/utils/data';\n",
                "import '@multi/fb';\n",
                "import '@exact';\n",
                "import '@repo/shared';\n",
                "import 'src/base/via_base';\n",
                "import '@/missing_file';\n",
            ),
        )
        .unwrap();

        let opts = CruiseOptions::new(&root, vec!["src".to_string(), "packages".to_string()]);

        // Confirm LocalIndex::resolve_tsconfig actually hits for all fast-path cases.
        let expanded = expand_entries(&opts).unwrap();
        let paths: FxHashMap<PathKey, Option<usize>> = expanded
            .sources
            .iter()
            .enumerate()
            .map(|(i, p)| (PathKey(p.clone()), Some(i)))
            .collect();
        let meta = WalkMeta {
            has_symlinks: expanded.has_symlinks,
            has_gitignore: expanded.has_gitignore,
            has_complete_walk: expanded.has_complete_walk,
            walked_dirs: expanded.walked_dirs.clone(),
            walked_dirs_exact: expanded.walked_dirs_exact.clone(),
            pruned_dirs: expanded.pruned_dirs.clone(),
            nm_dirs: expanded.nm_dirs.clone(),
            ignored_source_files: expanded.ignored_source_files.clone(),
            non_source_files: expanded.non_source_files.clone(),
            pkg_json_dirs: expanded.pkg_json_dirs.clone(),
        };
        let idx =
            LocalIndex::try_new(&opts, &paths, meta, None).expect("LocalIndex should activate");
        let resolver = Resolver::new(opts.resolve.clone());
        let ts = resolver
            .find_tsconfig(&root.join("src/index.ts"))
            .expect("tsconfig found");
        let mut buf = String::new();

        let expected_paths_kinds = DepKinds::LOCAL
            | DepKinds::ALIASED
            | DepKinds::ALIASED_TSCONFIG
            | DepKinds::ALIASED_TSCONFIG_PATHS;
        let expected_base_kinds = DepKinds::LOCAL
            | DepKinds::ALIASED
            | DepKinds::ALIASED_TSCONFIG
            | DepKinds::ALIASED_TSCONFIG_BASE_URL;
        let expected_ws_kinds = DepKinds::LOCAL | DepKinds::ALIASED | DepKinds::ALIASED_WORKSPACE;

        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "@/utils/helper", &mut buf)
                .map(|(_, k)| k),
            Some(expected_paths_kinds)
        );
        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "@/utils/helper.js", &mut buf)
                .map(|(_, k)| k),
            Some(expected_paths_kinds)
        );
        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "@/dirmod", &mut buf)
                .map(|(_, k)| k),
            Some(expected_paths_kinds)
        );
        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "@multi/fb", &mut buf)
                .map(|(_, k)| k),
            Some(expected_paths_kinds)
        );
        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "@exact", &mut buf)
                .map(|(_, k)| k),
            Some(expected_paths_kinds)
        );
        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "@repo/shared", &mut buf)
                .map(|(_, k)| k),
            Some(expected_ws_kinds)
        );
        assert_eq!(
            idx.resolve_tsconfig(&resolver, &ts, "src/base/via_base", &mut buf)
                .map(|(_, k)| k),
            Some(expected_base_kinds)
        );
        // Non-source `.json` and missing files must bail/miss to oxc_resolver.
        assert!(
            idx.resolve_tsconfig(&resolver, &ts, "@/utils/data", &mut buf)
                .is_none()
        );
        assert!(
            idx.resolve_tsconfig(&resolver, &ts, "@/missing_file", &mut buf)
                .is_none()
        );

        let fast = cruise(&opts).unwrap().graph;
        let baseline = cruise_without_fast_path(&opts);
        assert_eq!(snapshot(&fast), snapshot(&baseline));
    }

    #[test]
    fn tsconfig_references_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("app_target")).unwrap();
        std::fs::create_dir_all(root.join("test_target")).unwrap();

        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "files": [],
                "references": [
                    { "path": "./tsconfig.app.json" },
                    { "path": "./tsconfig.test.json" }
                ]
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.app.json"),
            r#"{
                "compilerOptions": {
                    "composite": true,
                    "paths": { "@/*": ["./app_target/*"] }
                },
                "include": ["src/app.ts", "app_target/**/*"]
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.test.json"),
            r#"{
                "compilerOptions": {
                    "composite": true,
                    "paths": { "@/*": ["./test_target/*"] }
                },
                "include": ["src/app.test.ts", "test_target/**/*"]
            }"#,
        )
        .unwrap();

        std::fs::write(root.join("app_target/util.ts"), "export const u = 'app';\n").unwrap();
        std::fs::write(
            root.join("test_target/util.ts"),
            "export const u = 'test';\n",
        )
        .unwrap();
        // Both files sit in the same `src/` directory, import the exact same specifier `@/util`,
        // and must resolve to different targets via project references!
        std::fs::write(root.join("src/app.ts"), "import '@/util';\n").unwrap();
        std::fs::write(root.join("src/app.test.ts"), "import '@/util';\n").unwrap();

        let opts = CruiseOptions::new(
            &root,
            vec![
                "src".to_string(),
                "app_target".to_string(),
                "test_target".to_string(),
            ],
        );
        let fast = cruise(&opts).unwrap().graph;
        let baseline = cruise_without_fast_path(&opts);
        assert_eq!(snapshot(&fast), snapshot(&baseline));

        let (_, edges) = snapshot(&fast);
        assert!(
            edges.iter().any(|(f, t, s, _)| f == "src/app.ts"
                && t == "app_target/util.ts"
                && s == "@/util")
        );
        assert!(edges.iter().any(|(f, t, s, _)| {
            f == "src/app.test.ts" && t == "test_target/util.ts" && s == "@/util"
        }));
    }

    #[test]
    fn per_dir_bare_cache_and_batched_pool_are_deterministic_across_threads() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("node_modules/dualpkg")).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"bench-test","dependencies":{"dualpkg":"1.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/dualpkg/package.json"),
            r#"{
                "name": "dualpkg",
                "exports": {
                    ".": {
                        "import": "./esm.js",
                        "require": "./cjs.js"
                    }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/dualpkg/esm.js"),
            "export const x = 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/dualpkg/cjs.js"),
            "module.exports = { x: 1 };\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{
                "compilerOptions": {
                    "paths": { "@/*": ["./src/*"] }
                },
                "include": ["src"]
            }"#,
        )
        .unwrap();

        // 10 folders x 32 files = 320 files (>= 256 to trigger `discover_initial_batched` on macOS)
        let folders = 10usize;
        let per_folder = 32usize;
        for f in 0..folders {
            let folder_path = root.join(format!("src/f{f:02}"));
            std::fs::create_dir_all(&folder_path).unwrap();
            for i in 0..per_folder {
                let next_i = (i + 1) % per_folder;
                let next_f = (f + 1) % folders;
                let content = format!(
                    "import './m{next_i:02}';\n\
                     import '@/f{next_f:02}/m{i:02}';\n\
                     import 'dualpkg';\n\
                     const cjs = require('dualpkg');\n\
                     import fs from 'node:fs';\n\
                     export const v = {i};\n"
                );
                std::fs::write(folder_path.join(format!("m{i:02}.ts")), content).unwrap();
            }
        }

        let run = |threads: usize| {
            let mut opts = CruiseOptions::new(&root, vec!["src".to_string()]);
            opts.threads = Some(threads);
            snapshot(&cruise(&opts).unwrap().graph)
        };

        let t1 = run(1);
        let t2 = run(2);
        let t8 = run(8);
        let baseline = snapshot(&cruise_without_fast_path(&CruiseOptions::new(
            &root,
            vec!["src".to_string()],
        )));

        assert_eq!(t1, t2);
        assert_eq!(t1, t8);
        assert_eq!(t1, baseline);
        // Verify ESM and CJS resolved `dualpkg` to different entry points despite sharing bare_cache.
        assert!(t1.1.iter().any(|(f, t, s, _)| {
            f == "src/f00/m00.ts" && t == "node_modules/dualpkg/esm.js" && s == "dualpkg"
        }));
        assert!(t1.1.iter().any(|(f, t, s, _)| {
            f == "src/f00/m00.ts" && t == "node_modules/dualpkg/cjs.js" && s == "dualpkg"
        }));
    }

    #[test]
    fn workspace_discovery_survives_gitignored_package_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "packages/*/package.json\n").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name": "root", "workspaces": ["packages/*"]}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("packages/a")).unwrap();
        std::fs::write(
            root.join("packages/a/package.json"),
            r#"{"name": "@acme/a"}"#,
        )
        .unwrap();
        std::fs::write(root.join("packages/a/index.js"), "export const a = 1;\n").unwrap();

        let opts = CruiseOptions::new(&root, vec![".".to_string()]);
        let out = cruise(&opts).unwrap();
        assert!(
            out.workspace.iter().any(|p| p.name == "@acme/a"),
            "expected @acme/a in workspace even when packages/*/package.json is gitignored: {:?}",
            out.workspace
        );
        let mod_a = out
            .graph
            .modules()
            .iter()
            .find(|m| m.path == "packages/a/index.js")
            .expect("packages/a/index.js in graph");
        let owner = mod_a
            .package
            .map(|i| out.workspace[i as usize].name.as_str());
        assert_eq!(owner, Some("@acme/a"));
    }

    #[test]
    fn stylesheet_keeps_distinct_contexts_separate_and_merges_same_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/index.ts"), "import './app.scss';\n").unwrap();
        std::fs::write(
            root.join("src/app.scss"),
            "@use './theme';\n@import url('./theme');\n@use './only';\n@import url('./only');\n",
        )
        .unwrap();
        std::fs::write(root.join("src/theme.scss"), "$c: red;\n").unwrap();
        std::fs::write(root.join("src/theme.css"), "body {}\n").unwrap();
        std::fs::write(root.join("src/only.css"), "p {}\n").unwrap();

        let opts = CruiseOptions::new(&root, vec!["src/index.ts".to_string()]);
        let out = cruise(&opts).unwrap();
        let g = &out.graph;
        let app = g
            .module_ids()
            .find(|&m| g.module(m).path == "src/app.scss")
            .unwrap();
        let mut targets: Vec<(&str, DepKinds)> = g
            .out_edges(app)
            .iter()
            .map(|e| (g.module(e.to).path.as_str(), e.kinds))
            .collect();
        targets.sort_by_key(|&(p, _)| p);
        assert_eq!(targets.len(), 3, "{targets:?}");
        assert_eq!(targets[0].0, "src/only.css");
        assert!(targets[0].1.contains(DepKinds::IMPORT | DepKinds::URL));
        assert_eq!(targets[1].0, "src/theme.css");
        assert!(targets[1].1.contains(DepKinds::URL));
        assert_eq!(targets[2].0, "src/theme.scss");
        assert!(targets[2].1.contains(DepKinds::IMPORT));
        assert!(!targets[2].1.contains(DepKinds::URL));
    }

    #[test]
    fn merge_same_target_edges_unions_used_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/index.ts"), "import './app.css';\n").unwrap();
        std::fs::write(
            root.join("src/app.css"),
            "@plugin './plugin.js';\n.hero { background: url('./plugin.js'); }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/plugin.js"), "export const run = () => 1;\n").unwrap();

        let mut opts = CruiseOptions::new(&root, vec!["src/index.ts".to_string()]);
        opts.extract.symbols = true;
        let out = cruise(&opts).unwrap();
        let g = &out.graph;
        let app = g
            .module_ids()
            .find(|&m| g.module(m).path == "src/app.css")
            .unwrap();
        let edges = g.out_edges(app);
        assert_eq!(edges.len(), 1, "{edges:?}");
        assert_eq!(g.module(edges[0].to).path, "src/plugin.js");
        assert!(edges[0].kinds.contains(DepKinds::IMPORT | DepKinds::URL));
        assert_eq!(edges[0].used, UsedNames::All);

        // Also check direct union of named sets.
        let mut a = UsedNames::Names(["b".into(), "a".into()].into());
        merge_used_names(&mut a, UsedNames::Names(["b".into(), "c".into()].into()));
        assert_eq!(
            a,
            UsedNames::Names(["a".into(), "b".into(), "c".into()].into())
        );
        merge_used_names(&mut a, UsedNames::All);
        assert_eq!(a, UsedNames::All);
    }

    #[test]
    fn tsconfig_exclude_inside_dir_and_module_suffixes_match_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        std::fs::create_dir_all(root.join("pkg/src")).unwrap();
        std::fs::create_dir_all(root.join("pkg/local")).unwrap();
        std::fs::create_dir_all(root.join("parent")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@app/*": ["./parent/*"] } } }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("pkg/tsconfig.json"),
            r#"{
                "include": ["src/**/*.ts"],
                "exclude": ["src/special.ts"],
                "compilerOptions": {
                    "moduleSuffixes": [".ios", ""],
                    "paths": { "@app/*": ["./local/*"] }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(root.join("parent/x.ts"), "export const x = 'parent';\n").unwrap();
        std::fs::write(root.join("pkg/local/x.ts"), "export const x = 'local';\n").unwrap();
        std::fs::write(root.join("pkg/src/btn.ts"), "export const b = 'base';\n").unwrap();
        std::fs::write(root.join("pkg/src/btn.ios.ts"), "export const b = 'ios';\n").unwrap();
        std::fs::write(
            root.join("pkg/src/normal.ts"),
            "import '@app/x';\nimport './btn';\n",
        )
        .unwrap();
        std::fs::write(root.join("pkg/src/special.ts"), "import '@app/x';\n").unwrap();

        let opts = CruiseOptions::new(&root, vec!["pkg/src".to_string()]);
        let baseline = cruise_without_fast_path(&opts);
        let base_snap = snapshot(&baseline);
        for threads in [1usize, 2, 4] {
            let mut o = opts.clone();
            o.threads = Some(threads);
            let fast = cruise(&o).unwrap().graph;
            assert_eq!(
                snapshot(&fast),
                base_snap,
                "mismatch with threads={threads}"
            );
        }
        // Confirm `normal.ts` used `.ios` suffix and `local/x.ts`, while `special.ts` used `parent/x.ts`.
        let normal = baseline.find("pkg/src/normal.ts").unwrap();
        let normal_targets: Vec<&str> = baseline
            .out_edges(normal)
            .iter()
            .map(|e| baseline.module(e.to).path.as_str())
            .collect();
        assert!(
            normal_targets.contains(&"pkg/src/btn.ios.ts"),
            "{normal_targets:?}"
        );
        assert!(
            normal_targets.contains(&"pkg/local/x.ts"),
            "{normal_targets:?}"
        );
        let special = baseline.find("pkg/src/special.ts").unwrap();
        let special_targets: Vec<&str> = baseline
            .out_edges(special)
            .iter()
            .map(|e| baseline.module(e.to).path.as_str())
            .collect();
        assert!(
            special_targets.contains(&"parent/x.ts"),
            "{special_targets:?}"
        );
    }

    #[test]
    fn used_names_for_deps_keeps_esm_and_cjs_separate_for_same_specifier() {
        use oxcruise_core::{DepKinds, Loc, ModuleSystem, Span};

        let make_dep = |spec: &str, kinds: DepKinds, ms: ModuleSystem| RawDependency {
            specifier: spec.to_string(),
            kinds,
            module_system: ms,
            span: Span::new(0, 0),
            loc: Loc::default(),
            suppressed: vec![],
            stylesheet_ctx: StylesheetContext::Default,
        };
        let make_imp = |spec: &str, imported: &str, ms: ModuleSystem| ImportFact {
            specifier: spec.to_string(),
            imported: imported.to_string(),
            local: None,
            is_type: false,
            module_system: ms,
            refs: UsedRefs::Opaque,
        };

        // Test both the small-Vec path (<= 16 imports) and the FxHashMap path (> 16 imports).
        for extra in [0usize, 18] {
            let mut deps = vec![
                make_dep("dual", DepKinds::IMPORT, ModuleSystem::Esm),
                make_dep("dual", DepKinds::REQUIRE, ModuleSystem::Cjs),
            ];
            let mut imports = vec![
                make_imp("dual", "esmUsed", ModuleSystem::Esm),
                make_imp("dual", "cjsUsed", ModuleSystem::Cjs),
            ];
            for idx in 0..extra {
                let s = format!("extra-{idx}");
                deps.push(make_dep(&s, DepKinds::IMPORT, ModuleSystem::Esm));
                imports.push(make_imp(&s, "x", ModuleSystem::Esm));
            }
            let used = used_names_for_deps(&deps, imports);
            assert_eq!(
                used[0],
                UsedNames::Names(vec!["esmUsed".into()].into_boxed_slice()),
                "extra={extra}"
            );
            assert_eq!(
                used[1],
                UsedNames::Names(vec!["cjsUsed".into()].into_boxed_slice()),
                "extra={extra}"
            );
        }
    }
}
