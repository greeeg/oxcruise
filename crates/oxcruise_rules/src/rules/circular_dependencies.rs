use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use oxcruise_config::Paths;
use oxcruise_core::{
    CycleStep, EDGE_FLAG_TYPE_ONLY, EdgeId, Graph, ModuleId, ModuleKind, Violation, parent_path,
};
use oxcruise_graph::analyses::{
    BitSet, Scc, components_csr, shortest_cycle_compact, strongly_connected_compact,
};
use oxcruise_macros::declare_rule;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::folders::FolderPath;
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// One entry of `folders`: the folders whose dependencies on each other the rule checks.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CircularFolder {
    /// Globs of the folders. `{name}` captures a path segment. A module below a matching folder
    /// belongs to it. A glob matches only the folder it names.
    pub path: Paths,
    /// Oxcruise shows this text instead of the generic message.
    pub message: Option<String>,
}

const DEFAULT_MAX_CYCLES_PER_COMPONENT: u32 = 100;

fn default_max_cycles_per_component() -> u32 {
    DEFAULT_MAX_CYCLES_PER_COMPONENT
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct CircularDependenciesConfig {
    /// Also report cycles that exist only through type-only imports (`import type`).
    /// By default only cycles that exist at runtime are reported.
    pub include_type_only: bool,
    /// Globs of modules to leave out before looking for cycles, so no cycle goes through them.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
    /// How many dependencies of one strongly connected component are searched for their shortest
    /// cycle (default 100); `0` removes the limit. Several of them can share one cycle.
    #[serde(default = "default_max_cycles_per_component")]
    pub max_cycles_per_component: u32,
    /// Entries for cycles between folders. Each entry has a `path`. A dependency from a module in
    /// one folder to a module in another folder of the same entry is a dependency between the
    /// folders. A cycle between two or more of them is a violation. The limit
    /// `maxCyclesPerComponent` applies to the dependencies between folders as well.
    pub folders: Vec<CircularFolder>,
}

impl Default for CircularDependenciesConfig {
    fn default() -> Self {
        Self {
            include_type_only: false,
            ignore: vec![],
            max_cycles_per_component: DEFAULT_MAX_CYCLES_PER_COMPONENT,
            folders: vec![],
        }
    }
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports dependencies that are part of a circular chain of imports.
    /// The message shows the shortest cycle through each dependency.
    ///
    /// ### Why is this bad?
    ///
    /// A cycle makes modules hard to load, to test and to understand alone.
    /// A cycle can also cause `undefined` values at runtime.
    ///
    /// ### Options
    ///
    /// * `includeTypeOnly`: also count type-only imports. The default is `false`.
    ///   A type-only import does not exist at runtime, so a cycle through `import type` is not a runtime cycle.
    /// * `ignore`: globs of modules to remove from the graph before the search for cycles.
    ///   Use it for a barrel file that many paths include.
    ///   To limit the rule to some modules instead, use `overrides`.
    /// * `maxCyclesPerComponent`: the number of dependencies to search in each strongly connected component.
    ///   The default is `100`. Use `0` to search all dependencies.
    ///
    /// A strongly connected component is a group of modules that import each other.
    /// It has one cycle for each dependency, and each search reads the whole group.
    /// The rule searches only the first dependencies of a group, in graph order.
    /// It then reports one extra violation on the first module of the group.
    /// That violation gives the number of dependencies that the rule did not search.
    ///
    /// ### Cycles between folders
    ///
    /// * `folders`: a list of entries, each with a `path` and an optional `message`. `{name}` in the `path` captures a path segment.
    ///   A glob that starts with `!` removes folders from the match.
    ///   The rule groups the modules below each matching folder.
    ///   A dependency between modules in two folders of one entry is a dependency between the folders.
    ///   A cycle between two or more folders of one entry is a violation.
    ///   When `message` is set, Oxcruise shows it instead of the generic message.
    ///   The rule honors `includeTypeOnly`, `ignore` and `maxCyclesPerComponent`. It also reports the cycles between modules, as before.
    ///   To silence a folder cycle, put an `oxcruise-ignore-next-line circular-dependencies` comment above one dependency of the cycle.
    ///
    /// ### Example
    ///
    /// ```json
    /// { "includeTypeOnly": true, "folders": [{ "path": "src/features/{f}" }] }
    /// ```
    CircularDependencies, category = correctness, version = "0.1.0", config = CircularDependenciesConfig
}

/// What the rule works out once per run: the components, which dependencies get a search, and
/// which components are cut short. Done up front so the result does not depend on how the
/// parallel per-edge checks are scheduled.
#[derive(Debug)]
struct Plan {
    /// Own components, only when `ignore` removes modules before the search.
    pruned: Option<(Scc, BitSet)>,
    /// Edges whose shortest cycle is searched (self-edges are always in).
    searched: Vec<EdgeId>,
    /// First module of each cut-short component -> (component size, dependencies left out).
    omitted: Vec<(ModuleId, u32, u32)>,
}

#[derive(Debug)]
struct FolderEntry {
    path: FolderPath,
    message: Option<String>,
}

#[derive(Debug)]
pub struct CircularDependencies {
    folders: Arc<[FolderEntry]>,
    include_type_only: bool,
    ignore: Option<Arc<PathPatterns>>,
    max_per_component: u32,
    plan: OnceLock<Plan>,
}

impl Default for CircularDependencies {
    fn default() -> Self {
        Self {
            folders: Arc::from([]),
            include_type_only: false,
            ignore: None,
            max_per_component: DEFAULT_MAX_CYCLES_PER_COMPONENT,
            plan: OnceLock::new(),
        }
    }
}

impl CircularDependencies {
    pub(crate) fn fresh(&self) -> Self {
        Self {
            folders: Arc::clone(&self.folders),
            include_type_only: self.include_type_only,
            ignore: self.ignore.as_ref().map(Arc::clone),
            max_per_component: self.max_per_component,
            plan: OnceLock::new(),
        }
    }

    fn prune(&self, g: &Graph, ignore: &PathPatterns) -> (Scc, BitSet) {
        let mut removed = BitSet::new(g.module_count());
        let none = Captures::default();
        for m in g.module_ids() {
            if ignore.is_match(&g.module(m).path, &none) {
                removed.insert(m.idx());
            }
        }
        let scc = strongly_connected_compact(g, !self.include_type_only, Some(&removed));
        (scc, removed)
    }

    fn plan<'a>(&'a self, cx: &RuleCtx<'a>) -> &'a Plan {
        self.plan.get_or_init(|| {
            let g = cx.graph();
            let pruned = self.ignore.as_ref().map(|ignore| self.prune(g, ignore));
            let (scc, removed) = match &pruned {
                Some((scc, removed)) => (scc, Some(removed)),
                None => (cx.analyses().scc(!self.include_type_only), None),
            };
            let mut searched = Vec::new();
            let comp_count = scc.component_count();
            let mut taken = vec![0u32; comp_count];
            let mut left_out = vec![0u32; comp_count];
            let mut any_left_out = false;
            let runtime_only = !self.include_type_only;
            for m in g.module_ids() {
                if scc.component_size(m) == 1 && !scc.has_self_loop(m) {
                    continue;
                }
                if removed.is_some_and(|r| r.contains(m.idx())) {
                    continue;
                }
                let c = scc.component(m) as usize;
                let range = g.out_edge_range(m);
                let targets = g.out_targets(m);
                let flags = g.out_flags(m);
                for (offset, &to) in targets.iter().enumerate() {
                    if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                        continue;
                    }
                    if removed.is_some_and(|r| r.contains(to.idx())) {
                        continue;
                    }
                    if !scc.is_cyclic_pair(m, to) {
                        continue;
                    }
                    let id = EdgeId((range.start + offset) as u32);
                    if m == to || self.max_per_component == 0 || taken[c] < self.max_per_component {
                        searched.push(id);
                        taken[c] += 1;
                    } else {
                        left_out[c] += 1;
                        any_left_out = true;
                    }
                }
            }
            let mut omitted = Vec::new();
            if any_left_out {
                // module ids follow path order, so the first one met is the first by path
                for m in g.module_ids() {
                    let c = scc.component(m) as usize;
                    if left_out[c] > 0 {
                        omitted.push((m, scc.component_size(m), left_out[c]));
                        left_out[c] = 0;
                    }
                }
            }
            Plan {
                pruned,
                searched,
                omitted,
            }
        })
    }
}

impl Rule for CircularDependencies {
    const HOOKS: Hooks = Hooks::GRAPH;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: CircularDependenciesConfig = parse_options(Self::NAME, value)?;
        let mut folders = vec![];
        let mut errors = vec![];
        for (i, f) in c.folders.iter().enumerate() {
            match FolderPath::new(&f.path, &format!("folders[{i}]")) {
                Ok(path) => folders.push(FolderEntry {
                    path,
                    message: f.message.clone(),
                }),
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            return Err(format!(
                "invalid options for `{}`: {}",
                Self::NAME,
                errors.join("; ")
            ));
        }
        Ok(Self {
            folders: folders.into(),
            include_type_only: c.include_type_only,
            ignore: (!c.ignore.is_empty())
                .then(|| {
                    PathPatterns::new(&c.ignore, Role::Referencing)
                        .map(Arc::new)
                        .map_err(|e| format!("invalid options for `{}`: {e}", Self::NAME))
                })
                .transpose()?,
            max_per_component: c.max_cycles_per_component,
            plan: OnceLock::new(),
        })
    }

    fn requirements(&self) -> Analyses {
        // with `ignore`, the rule computes its own components
        match (&self.ignore, self.include_type_only) {
            (Some(_), _) => Analyses::empty(),
            (None, true) => Analyses::CYCLES,
            (None, false) => Analyses::CYCLES_RUNTIME,
        }
    }

    fn check_graph(&self, cx: &RuleCtx<'_>) {
        let g = cx.graph();
        let plan = self.plan(cx);
        for &(m, size, n) in &plan.omitted {
            cx.report_module_detail(
                m,
                format!(
                    "circular dependencies: {n} more dependencies in this group of {size} \
                     modules were not searched for their cycle \
                     (maxCyclesPerComponent: {}); fix the cycles reported first, or raise the limit",
                    self.max_per_component
                ),
                "truncated:modules",
            );
        }
        if !plan.searched.is_empty() {
            let (scc, removed) = match &plan.pruned {
                Some((scc, removed)) => (scc, Some(removed)),
                None => (cx.analyses().scc(!self.include_type_only), None),
            };
            let runtime_only = !self.include_type_only;
            let rule_name = cx.rule;
            let level = cx.level;
            let make_violation = |e: EdgeId, cycle: Vec<CycleStep>| -> Violation {
                let first = g.module(cycle[0].module).path.as_str();
                let mut cap = "circular dependency: ".len() + first.len() + cycle.len() * 5;
                for step in &cycle {
                    cap += g.module(step.module).path.len();
                }
                let mut msg = String::with_capacity(cap);
                msg.push_str("circular dependency: ");
                for step in &cycle {
                    msg.push_str(g.module(step.module).path.as_str());
                    msg.push_str(" → ");
                }
                msg.push_str(first);
                let edge = g.edge(e);
                Violation {
                    rule: rule_name.to_string(),
                    level,
                    from: edge.from,
                    to: Some(edge.to),
                    edge: Some(e),
                    message: msg,
                    loc: edge.loc,
                    path: cycle,
                    subject: oxcruise_core::Subject::Module,
                    detail: None,
                    fix: None,
                }
            };

            if plan.searched.len() >= 1024 && !cx.has_module_scope {
                use std::hash::{Hash as _, Hasher as _};

                #[derive(PartialEq, Eq, Hash)]
                enum CycleKey {
                    Inline { len: u8, buf: [u32; 8] },
                    Heap(Vec<u32>),
                }

                fn canonical_key(path: &[CycleStep]) -> CycleKey {
                    let len = path.len();
                    let mut min_pos = 0usize;
                    let mut min_id = u32::MAX;
                    for (i, step) in path.iter().enumerate() {
                        if step.module.0 < min_id {
                            min_id = step.module.0;
                            min_pos = i;
                        }
                    }
                    if len <= 8 {
                        let mut buf = [0u32; 8];
                        for (dst_i, dst) in buf[..len].iter_mut().enumerate() {
                            let src_i = if min_pos + dst_i < len {
                                min_pos + dst_i
                            } else {
                                min_pos + dst_i - len
                            };
                            *dst = path[src_i].module.0;
                        }
                        CycleKey::Inline {
                            len: len as u8,
                            buf,
                        }
                    } else {
                        let mut ids = Vec::with_capacity(len);
                        for step in &path[min_pos..] {
                            ids.push(step.module.0);
                        }
                        for step in &path[..min_pos] {
                            ids.push(step.module.0);
                        }
                        CycleKey::Heap(ids)
                    }
                }

                const SHARDS: usize = 32;
                const SHARD_MASK: usize = SHARDS - 1;
                type ShardItem = (CycleKey, ModuleId, EdgeId, Vec<CycleStep>);
                type ShardBatch = (Vec<Vec<ShardItem>>, Vec<(EdgeId, Vec<CycleStep>)>);

                // Deduplicate unsuppressed cycles in parallel before formatting messages or
                // constructing `Violation` structs; any cycle touching a suppression directive is
                // passed through directly so `Engine` records exact directive usage and counts.
                let batches: Vec<ShardBatch> = plan
                    .searched
                    .par_iter()
                    .fold(
                        || {
                            (
                                (0..SHARDS)
                                    .map(|_| Vec::<ShardItem>::new())
                                    .collect::<Vec<_>>(),
                                Vec::<(EdgeId, Vec<CycleStep>)>::new(),
                            )
                        },
                        |(mut shards, mut passthrough), &e| {
                            if let Some(cycle) =
                                shortest_cycle_compact(g, scc, e, runtime_only, removed)
                            {
                                let edge = g.edge(e);
                                let has_any_supp = !g.module(edge.from).suppressed.is_empty()
                                    || !edge.suppressed.is_empty()
                                    || cycle.iter().any(|s| {
                                        s.edge.is_some_and(|eid| !g.edge(eid).suppressed.is_empty())
                                    });
                                if has_any_supp {
                                    passthrough.push((e, cycle));
                                } else {
                                    let key = canonical_key(&cycle);
                                    let mut h = rustc_hash::FxHasher::default();
                                    key.hash(&mut h);
                                    let shard = ((h.finish() >> 32) as usize) & SHARD_MASK;
                                    shards[shard].push((key, edge.from, e, cycle));
                                }
                            }
                            (shards, passthrough)
                        },
                    )
                    .collect();

                let mut by_shard: Vec<Vec<Vec<ShardItem>>> = (0..SHARDS)
                    .map(|_| Vec::with_capacity(batches.len()))
                    .collect();
                let mut passthrough_all: Vec<(EdgeId, Vec<CycleStep>)> = Vec::new();
                for (mut shards, mut pt) in batches {
                    for (s, items) in shards.drain(..).enumerate() {
                        if !items.is_empty() {
                            by_shard[s].push(items);
                        }
                    }
                    passthrough_all.append(&mut pt);
                }

                let shard_winners: Vec<Vec<Violation>> = by_shard
                    .into_par_iter()
                    .map(|shard_batches| {
                        let cap: usize = shard_batches.iter().map(Vec::len).sum();
                        let mut map: FxHashMap<CycleKey, (ModuleId, EdgeId, Vec<CycleStep>)> =
                            FxHashMap::with_capacity_and_hasher(cap / 2, Default::default());
                        for batch in shard_batches {
                            for (key, from, e, cycle) in batch {
                                match map.entry(key) {
                                    std::collections::hash_map::Entry::Vacant(slot) => {
                                        slot.insert((from, e, cycle));
                                    }
                                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                                        let cur = slot.get_mut();
                                        if (from, e) < (cur.0, cur.1) {
                                            *cur = (from, e, cycle);
                                        }
                                    }
                                }
                            }
                        }
                        map.into_values()
                            .map(|(_, e, cycle)| make_violation(e, cycle))
                            .collect()
                    })
                    .collect();

                for winners in shard_winners {
                    cx.extend(winners);
                }
                if !passthrough_all.is_empty() {
                    let pt_viols: Vec<Violation> = passthrough_all
                        .into_par_iter()
                        .map(|(e, cycle)| make_violation(e, cycle))
                        .collect();
                    cx.extend(pt_viols);
                } else if self.folders.is_empty() && plan.omitted.is_empty() {
                    cx.mark_cycles_pre_deduped();
                }
            } else {
                let found: Vec<Violation> = plan
                    .searched
                    .par_iter()
                    .filter_map(|&e| {
                        let cycle = shortest_cycle_compact(g, scc, e, runtime_only, removed)?;
                        Some(make_violation(e, cycle))
                    })
                    .collect();
                cx.extend(found);
            }
        }
        if self.folders.is_empty() {
            return;
        }
        let removed = plan.pruned.as_ref().map(|(_, removed)| removed);
        for folder in self.folders.iter() {
            self.folder_cycles(cx, folder, removed);
        }
    }
}

/// The folders of one `folders` entry that hold modules, numbered in the order of the modules.
struct FolderMap<'g> {
    path: &'g FolderPath,
    ids: FxHashMap<&'g str, u32>,
    names: Vec<&'g str>,
    /// The folder of a directory (the outermost matching directory above it, or itself).
    memo: FxHashMap<&'g str, Option<u32>>,
}

impl<'g> FolderMap<'g> {
    fn folder_of_dir(&mut self, dir: &'g str) -> Option<u32> {
        if dir.is_empty() {
            return None;
        }
        if let Some(&known) = self.memo.get(dir) {
            return known;
        }
        let found = self.folder_of_dir(parent_path(dir)).or_else(|| {
            (self
                .path
                .exact_slashes()
                .is_none_or(|want| dir.bytes().filter(|&b| b == b'/').count() == want)
                && dir.starts_with(self.path.prefix())
                && self.path.is_match(dir))
            .then(|| {
                let next = self.names.len() as u32;
                let id = *self.ids.entry(dir).or_insert(next);
                if id == next {
                    self.names.push(dir);
                }
                id
            })
        });
        self.memo.insert(dir, found);
        found
    }
}

/// The distinct dependencies between folders, in CSR form, with the first dependency between
/// modules that stands for each.
struct FolderGraph {
    offsets: Vec<u32>,
    targets: Vec<u32>,
    via: Vec<EdgeId>,
}

impl FolderGraph {
    fn edges_of(&self, f: u32) -> std::ops::Range<usize> {
        self.offsets[f as usize] as usize..self.offsets[f as usize + 1] as usize
    }

    fn via(&self, from: u32, to: u32) -> EdgeId {
        let range = self.edges_of(from);
        let at = self.targets[range.clone()]
            .binary_search(&to)
            .expect("a hop of a cycle is a dependency");
        self.via[range.start + at]
    }
}

impl CircularDependencies {
    fn folder_cycles(&self, cx: &RuleCtx<'_>, entry: &FolderEntry, removed: Option<&BitSet>) {
        let g = cx.graph();
        let mut map = FolderMap {
            path: &entry.path,
            ids: FxHashMap::default(),
            names: vec![],
            memo: FxHashMap::default(),
        };
        let mut folder_of: Vec<u32> = Vec::with_capacity(g.module_count());
        let mut last_dir: Option<&str> = None;
        let mut last_folder: u32 = NONE;
        for m in g.modules() {
            if m.kind != ModuleKind::Local {
                folder_of.push(NONE);
                continue;
            }
            let dir = parent_path(&m.path);
            let f = if last_dir == Some(dir) {
                last_folder
            } else {
                let res = map.folder_of_dir(dir).unwrap_or(NONE);
                last_dir = Some(dir);
                last_folder = res;
                res
            };
            folder_of.push(f);
        }
        let n = map.names.len();

        let covers = |list: &[String]| list.iter().any(|r| r == "*" || r == cx.rule);
        let runtime_only = !self.include_type_only;
        let mut hops: Vec<(u32, u32, bool, EdgeId)> = vec![];
        for from in g.module_ids() {
            let a = folder_of[from.idx()];
            if a == NONE {
                continue;
            }
            if removed.is_some_and(|r| r.contains(from.idx())) {
                continue;
            }
            let range = g.out_edge_range(from);
            let targets = g.out_targets(from);
            let flags = g.out_flags(from);
            let mut from_suppressed: Option<bool> = None;
            for (offset, &to) in targets.iter().enumerate() {
                let b = folder_of[to.idx()];
                if b == NONE || a == b {
                    continue;
                }
                if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                    continue;
                }
                if removed.is_some_and(|r| r.contains(to.idx())) {
                    continue;
                }
                let id = EdgeId((range.start + offset) as u32);
                let fs = *from_suppressed.get_or_insert_with(|| covers(&g.module(from).suppressed));
                let suppressed = fs || covers(&g.edge(id).suppressed);
                hops.push((a, b, suppressed, id));
            }
        }
        // Prefer an unsuppressed dependency between two folders so a suppression on one edge
        // does not silence a folder cycle that still has unsuppressed edges.
        hops.sort_unstable();
        hops.dedup_by_key(|h| (h.0, h.1));
        let mut offsets = vec![0u32; n + 1];
        for h in &hops {
            offsets[h.0 as usize + 1] += 1;
        }
        for i in 0..n {
            offsets[i + 1] += offsets[i];
        }
        let graph = FolderGraph {
            offsets,
            targets: hops.iter().map(|h| h.1).collect(),
            via: hops.iter().map(|h| h.3).collect(),
        };
        let components = components_csr(&graph.offsets, &graph.targets);

        // One search per dependency inside a component, for its shortest cycle. The cycles are
        // kept as the folders in order, starting at the smallest, so one cycle is found once.
        let mut cycles: BTreeSet<Vec<u32>> = BTreeSet::new();
        let comp_count = components.sizes.len();
        let mut searched = vec![0u32; comp_count];
        let mut left_out = vec![0u32; comp_count];
        let mut any_left_out = false;
        let mut prev = vec![NONE; n];
        let mut bfs_queue: Vec<u32> = Vec::new();
        for from in 0..n as u32 {
            let c = components.comp[from as usize] as usize;
            if components.sizes[c] < 2 {
                continue;
            }
            for i in graph.edges_of(from) {
                let to = graph.targets[i];
                if components.comp[to as usize] as usize != c {
                    continue;
                }
                if self.max_per_component != 0 && searched[c] >= self.max_per_component {
                    left_out[c] += 1;
                    any_left_out = true;
                    continue;
                }
                searched[c] += 1;
                if let Some(mut cycle) = shortest_folder_path(
                    &graph,
                    &components.comp,
                    to,
                    from,
                    &mut prev,
                    &mut bfs_queue,
                ) {
                    // `to .. from` closes with the dependency `from -> to`
                    let last = cycle.len() - 1;
                    cycle.rotate_left(last);
                    let start = (0..cycle.len()).min_by_key(|&k| cycle[k]).unwrap_or(0);
                    cycle.rotate_left(start);
                    cycles.insert(cycle);
                }
            }
        }
        // Reported as for modules: on the first module of each cut-short group, which module ids
        // (in path order) find first.
        if any_left_out {
            for m in g.module_ids() {
                let f = folder_of[m.idx()];
                if f == NONE {
                    continue;
                }
                let c = components.comp[f as usize] as usize;
                let count = left_out[c];
                if count > 0 {
                    left_out[c] = 0;
                    cx.report_module_detail(
                        m,
                        format!(
                            "circular dependencies: {count} more dependencies in this group of {} \
                             folders were not searched for their cycle \
                             (maxCyclesPerComponent: {}); fix the cycles reported first, or raise the limit",
                            components.sizes[c], self.max_per_component
                        ),
                        "truncated:folders",
                    );
                }
            }
        }

        for cycle in cycles {
            let vias: Vec<EdgeId> = (0..cycle.len())
                .map(|k| graph.via(cycle[k], cycle[(k + 1) % cycle.len()]))
                .collect();
            let path: Vec<CycleStep> = vias
                .iter()
                .map(|&e| CycleStep {
                    module: g.edge(e).from,
                    edge: Some(e),
                })
                .collect();
            let mut names: Vec<&str> = cycle.iter().map(|&f| map.names[f as usize]).collect();
            names.push(names[0]);
            let message = entry.message.clone().unwrap_or_else(|| {
                format!("circular dependency between folders: {}", names.join(" → "))
            });
            names.pop();
            let start = names
                .iter()
                .enumerate()
                .min_by_key(|(_, name)| **name)
                .map_or(0, |(i, _)| i);
            names.rotate_left(start);
            names.push(names[0]);
            let detail: std::borrow::Cow<'static, str> =
                std::borrow::Cow::Owned(format!("folders:{}", names.join("->")));
            // Every dependency of the cycle reports it, as for modules, so a comment on any one
            // of them silences the whole cycle. `to` is empty: a pair of folders has no one target.
            // Fast path: when no override scopes this rule to a subset of modules and no module or
            // edge in `vias` has any suppression directive, `dedupe_cycles` will keep only the
            // single edge with minimum `(from, edge)`. Emit that one directly to avoid O(|vias|)
            // clones of `message`, `detail`, and `path`.
            let any_suppressed = vias.iter().any(|&e| {
                let edge = g.edge(e);
                !edge.suppressed.is_empty() || !g.module(edge.from).suppressed.is_empty()
            });
            if !cx.has_module_scope && !any_suppressed {
                if let Some(&best) = vias.iter().min_by_key(|&&e| (g.edge(e).from, e)) {
                    let edge = g.edge(best);
                    cx.push(Violation {
                        rule: cx.rule.to_string(),
                        level: cx.level,
                        from: edge.from,
                        to: None,
                        edge: Some(best),
                        message,
                        loc: edge.loc,
                        path,
                        subject: oxcruise_core::Subject::Module,
                        detail: Some(detail),
                        fix: None,
                    });
                }
            } else {
                for &e in &vias {
                    let edge = g.edge(e);
                    cx.push(Violation {
                        rule: cx.rule.to_string(),
                        level: cx.level,
                        from: edge.from,
                        to: None,
                        edge: Some(e),
                        message: message.clone(),
                        loc: edge.loc,
                        path: path.clone(),
                        subject: oxcruise_core::Subject::Module,
                        detail: Some(detail.clone()),
                        fix: None,
                    });
                }
            }
        }
    }
}

const NONE: u32 = u32::MAX;

/// The shortest path of folders from `start` to `goal` inside one component, both included.
/// `prev` is scratch space, all `NONE` on entry and on return, so it is allocated once for all the
/// searches.
fn shortest_folder_path(
    graph: &FolderGraph,
    comp: &[u32],
    start: u32,
    goal: u32,
    prev: &mut [u32],
    queue: &mut Vec<u32>,
) -> Option<Vec<u32>> {
    // the queue keeps what it has visited, so `prev` can be cleared from it
    queue.clear();
    queue.push(start);
    prev[start as usize] = start;
    let mut head = 0;
    let mut found = false;
    while head < queue.len() {
        let v = queue[head];
        head += 1;
        if v == goal {
            found = true;
            break;
        }
        for i in graph.edges_of(v) {
            let w = graph.targets[i];
            if comp[w as usize] == comp[start as usize] && prev[w as usize] == NONE {
                prev[w as usize] = v;
                queue.push(w);
            }
        }
    }
    let path = found.then(|| {
        let mut path = vec![goal];
        let mut at = goal;
        while at != start {
            at = prev[at as usize];
            path.push(at);
        }
        path.reverse();
        path
    });
    for &v in queue.iter() {
        prev[v as usize] = NONE;
    }
    path
}
