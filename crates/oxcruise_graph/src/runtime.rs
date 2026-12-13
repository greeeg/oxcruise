//! Parallel discovery of the module graph.
//!
//! One thread (the "graph thread") owns all bookkeeping. Rayon workers do the
//! expensive part per file: read, parse, extract, resolve. Results flow back
//! over a channel; the graph thread decides what to explore next.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use oxc_allocator::Allocator;
use std::io::Read as _;
use std::sync::Arc;

use oxcruise_core::{
    DeclaredManifest, DepKinds, Edge, Export, FileTree, Graph, Module, ModuleId, ModuleKind,
    ModuleSystem, UsedNames,
};
use oxcruise_extract::{ExportFact, ImportFact, RawDependency, UsedRefs, extract};
use oxcruise_resolve::{
    Manifest, PreloadedInstalled, ResolveMode, Resolved, Resolver, Target, WorkspacePackage,
};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::options::CruiseOptions;
use crate::walk::expand_entries;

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

/// Discover the graph described by `opts` using a caller-owned rayon thread pool.
pub fn cruise_in_pool(
    opts: &CruiseOptions,
    pool: &rayon::ThreadPool,
) -> Result<CruiseOutput, String> {
    let t_walk = Instant::now();
    let expanded = expand_entries(opts)?;
    let entries = expanded.sources;
    let mut resolve_cfg = opts.resolve.clone();
    resolve_cfg.threads = opts.threads;
    if !expanded.has_tsconfig
        && matches!(resolve_cfg.tsconfig, oxcruise_resolve::TsconfigMode::Auto)
    {
        resolve_cfg.tsconfig = oxcruise_resolve::TsconfigMode::None;
    }
    let resolver = Resolver::new(resolve_cfg);
    let walk = t_walk.elapsed();

    let t_discover = Instant::now();
    // the tree is built beside the discovery: they need none of each other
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
        let discovered = discover(opts, &resolver, pool, entries);
        (
            discovered,
            tree.map(|t| t.join().expect("the file tree thread panicked")),
        )
    });
    let discover_elapsed = t_discover.elapsed();

    let t_freeze = Instant::now();
    let mut output = freeze(opts, &resolver, pool, discovered);
    let freeze_elapsed = t_freeze.elapsed();
    output.file_tree = file_tree;
    output.timings = CruiseTimings {
        walk,
        discover: discover_elapsed,
        freeze: freeze_elapsed,
    };
    Ok(output)
}

struct Processed {
    deps: Vec<(RawDependency, Resolved)>,
    file_suppressions: Vec<String>,
    parse_error: Option<String>,
    /// Only with `ExtractOptions::symbols`.
    exports: Vec<ExportFact>,
    /// Names used per import specifier (only with `ExtractOptions::symbols`).
    used: FxHashMap<String, UsedNames>,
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
    /// Resolved targets (`u32::MAX` means skipped/unresolved), filled when the file has been processed.
    out: Option<Vec<u32>>,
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

thread_local! {
    static ALLOC: RefCell<Allocator> = RefCell::new(Allocator::default());
    static SOURCE_BUF: RefCell<String> = const { RefCell::new(String::new()) };
}

fn process(
    resolver: &Resolver,
    extract_opts: &oxcruise_extract::ExtractOptions,
    path: &Path,
) -> Processed {
    let facts = SOURCE_BUF.with(|buf_cell| {
        let mut buf = buf_cell.borrow_mut();
        buf.clear();
        let read_res = std::fs::File::open(path).and_then(|mut f| {
            if let Ok(meta) = f.metadata() {
                let len = meta.len() as usize;
                if buf.capacity() < len {
                    buf.reserve(len);
                }
            }
            f.read_to_string(&mut buf)
        });
        match read_res {
            Ok(_) => Ok(ALLOC.with(|a| {
                let mut a = a.borrow_mut();
                a.reset();
                extract(path, &buf, extract_opts, &a)
            })),
            Err(e) => Err(e),
        }
    });
    let facts = match facts {
        Ok(f) => f,
        Err(e) => {
            return Processed {
                deps: vec![],
                file_suppressions: vec![],
                parse_error: Some(e.to_string()),
                exports: vec![],
                used: FxHashMap::default(),
            };
        }
    };
    let mut file_manifest: Option<Option<Arc<Manifest>>> = None;
    let from_dir = path.parent().unwrap_or(path);
    let deps = facts
        .deps
        .into_iter()
        .map(|d| {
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
            (d, r)
        })
        .collect();
    let mut file_suppressions = vec![];
    for s in &facts.file_suppressions {
        if s.rules.is_empty() {
            file_suppressions.push("*".to_string());
        } else {
            file_suppressions.extend(s.rules.iter().cloned());
        }
    }
    let (exports, used) = if extract_opts.symbols {
        (facts.exports, used_names(&facts.imports))
    } else {
        (vec![], FxHashMap::default())
    };
    Processed {
        deps,
        file_suppressions,
        parse_error: facts.parse_error,
        exports,
        used,
    }
}

/// Names each import specifier of a file uses. Specifiers that are only imported for their
/// side effects, or re-exported, are absent: nothing is used through them directly.
fn used_names(imports: &[ImportFact]) -> FxHashMap<String, UsedNames> {
    let mut acc: FxHashMap<&str, Option<Vec<Box<str>>>> = FxHashMap::default();
    for i in imports {
        let slot = acc.entry(&i.specifier).or_insert_with(|| Some(Vec::new()));
        let Some(list) = slot else { continue };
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
    }
    acc.into_iter()
        .map(|(spec, list)| {
            let used = match list {
                None => UsedNames::All,
                Some(mut list) => {
                    if list.len() > 1 {
                        list.sort_unstable();
                        list.dedup();
                    }
                    UsedNames::Names(list.into_boxed_slice())
                }
            };
            (spec.to_string(), used)
        })
        .collect()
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
fn discover(
    opts: &CruiseOptions,
    resolver: &Resolver,
    pool: &rayon::ThreadPool,
    entries: Vec<PathBuf>,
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
        let idx = if let Some(&Some(existing)) = g.paths.get(e.as_path()) {
            existing
        } else {
            let rel = resolver.relative(&e);
            let not_followed =
                !oxcruise_extract::is_source_path(&e) || opts.do_not_follow.is_match(&rel);
            let idx = g.push_path_node(e.clone(), ModuleKind::Local, rel);
            g.paths.insert(e, Some(idx));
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
        let nodes_ref = &g.nodes;
        let results: Vec<(usize, Processed)> = pool.install(|| {
            initial
                .par_iter()
                .map(|&idx| {
                    let NodeKey::Path(path) = &nodes_ref[idx].key else {
                        unreachable!("initial entries are paths");
                    };
                    (idx, process(resolver, extract_opts, path))
                })
                .collect()
        });
        for (idx, processed) in results {
            g.nodes[idx].processed = Some(processed);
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
                                process(resolver, extract_opts, &path)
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
    paths: FxHashMap<PathBuf, Option<usize>>,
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
            out: None,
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
            out: None,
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
        if self.nodes[idx].out.is_none() {
            // taken out so `target_node` can borrow `self`
            let processed = self.nodes[idx]
                .processed
                .take()
                .expect("expand needs a processed file");
            let out: Vec<u32> = processed
                .deps
                .iter()
                .map(|(_, r)| self.target_node(r).map_or(NO_TARGET, |t| t as u32))
                .collect();
            self.nodes[idx].processed = Some(processed);
            self.nodes[idx].out = Some(out);
        }
        let depth = self.nodes[idx].depth;
        if !self.wants_exploring(idx, depth) {
            return;
        }
        let out_len = self.nodes[idx].out.as_ref().unwrap().len();
        for k in 0..out_len {
            let t = self.nodes[idx].out.as_ref().unwrap()[k];
            if t != NO_TARGET {
                self.reach(t as usize, depth + 1, queue);
            }
        }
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
                if let Some(&known) = self.paths.get(p.as_path()) {
                    return known;
                }
                let rel = self.resolver.relative(p);
                if !keep(&rel) {
                    self.paths.insert(p.clone(), None);
                    return None;
                }
                let not_followed =
                    !oxcruise_extract::is_parseable_path(p) || opts.do_not_follow.is_match(&rel);
                let i = self.push_path_node(p.clone(), ModuleKind::Local, rel);
                if not_followed {
                    self.nodes[i].not_followed = true;
                }
                self.paths.insert(p.clone(), Some(i));
                Some(i)
            }
            Target::Npm { path, .. } => {
                if let Some(&known) = self.paths.get(path.as_path()) {
                    return known;
                }
                let rel = self.resolver.relative(path);
                if !keep(&rel) {
                    self.paths.insert(path.clone(), None);
                    return None;
                }
                // node_modules are always leaves
                let i = self.push_path_node(path.clone(), ModuleKind::Package, rel);
                self.paths.insert(path.clone(), Some(i));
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
            edge_cap += p.deps.len();
            m.parse_error = p.parse_error.take();
            m.suppressed = std::mem::take(&mut p.file_suppressions);
        }
        modules.push(m);
    }

    let manifests = if opts.manifests {
        attach_manifests(opts, resolver, pool, &d, &mut modules)
    } else {
        vec![]
    };

    let mut edges: Vec<Edge> = Vec::with_capacity(edge_cap);
    for (from, n) in d.nodes.iter_mut().enumerate() {
        let (Some(mut p), Some(out)) = (n.processed.take(), n.out.take()) else {
            continue;
        };
        let has_exports = !p.exports.is_empty();
        let has_reexports = p.exports.iter().any(|e| e.from.is_some());
        // where each specifier of this file leads, only built when the module has re-exports
        let mut leads_to: FxHashMap<String, u32> = FxHashMap::default();
        // When every dependency has a distinct specifier, move `UsedNames` instead of cloning.
        let single_use_spec = opts.extract.symbols && p.used.len() == p.deps.len();
        for ((dep, res), target) in p.deps.into_iter().zip(out) {
            let to = match (&res.target, target) {
                (Target::Unresolved(_), _) => {
                    // Unresolved specifiers become leaf modules named after the specifier.
                    if opts.ignore.is_match(&dep.specifier) {
                        continue;
                    }
                    *spec_nodes.entry(dep.specifier.clone()).or_insert_with(|| {
                        modules.push(Module::new(dep.specifier.clone(), ModuleKind::Unresolved));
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
                note_target(&mut leads_to, &dep, to);
            }
            let used = if !opts.extract.symbols || !is_static_es(&dep) {
                UsedNames::All
            } else if single_use_spec {
                p.used
                    .remove(&dep.specifier)
                    .unwrap_or_else(UsedNames::none)
            } else {
                p.used
                    .get(&dep.specifier)
                    .cloned()
                    .unwrap_or_else(UsedNames::none)
            };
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
                            &mut alloc,
                        )
                    });
                }
                decl
            })
            .collect()
    })
}
