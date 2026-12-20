use std::time::{SystemTime, UNIX_EPOCH};

use oxcruise_core::{
    DepKinds, ExportFlags, ExportKind, Graph, ModuleKind, UsedNames, ViolationLevel,
};
use oxcruise_graph::analyses::{BitSet, strongly_connected_all};
use oxcruise_report::{
    CruiseResult, ExportOut, GraphReport, NamesOut, Summary, ViolationKind, ViolationOut,
    violation_outs,
};
use rustc_hash::FxHashMap;
use serde::Serialize;

/// Bumped when the viewer cannot read older data.
pub const VIZ_VERSION: u32 = 4;

/// Folder that holds npm packages and Node built-ins, so they do not mix with project folders.
pub const EXTERNAL_DIR: &str = "(external)";

/// `modules.kind`
const KIND_LOCAL: u8 = 0;
const KIND_PACKAGE: u8 = 1;
const KIND_BUILTIN: u8 = 2;

/// `modules.flags`
const MODULE_NOT_FOLLOWED: u8 = 1;
const MODULE_ORPHAN: u8 = 2;
const MODULE_PARSE_ERROR: u8 = 4;
const MODULE_ENTRY: u8 = 8;
const MODULE_DEV_ENTRY: u8 = 16;

/// `edges.kinds`: how the dependency is written.
const KIND_TYPE_ONLY: u16 = 1;
const KIND_DYNAMIC: u16 = 2;
const KIND_REQUIRE: u16 = 4;
const KIND_EXPORT: u16 = 8;
const KIND_IMPORT: u16 = 16;
const KIND_ALIASED: u16 = 32;
const KIND_URL: u16 = 64;
const KIND_WORKER: u16 = 128;
const KIND_JSDOC: u16 = 256;
const KIND_CALL: u16 = 512;

/// `edges.flags`
const EDGE_CIRCULAR: u8 = 1;
const EDGE_TYPE_ONLY: u8 = 2;
const EDGE_ERROR: u8 = 4;
const EDGE_WARN: u8 = 8;

/// `exports` flags (`[name, flags, line]`)
const EXP_USED: u8 = 1;
const EXP_TYPE: u8 = 2;
const EXP_REEXPORT: u8 = 4;
const EXP_STAR: u8 = 8;
const EXP_NAMESPACE: u8 = 16;
const EXP_JSDOC_PUBLIC: u8 = 32;
const EXP_JSDOC_INTERNAL: u8 = 64;
const EXP_JSDOC_IGNORE: u8 = 128;

/// Optional layer architecture metadata in `Graph` module-index space (or `CruiseResult::modules`
/// index space when `VizContext::graph` is `None`).
#[derive(Debug, Clone, Default)]
pub struct VizLayersInput {
    pub names: Vec<String>,
    pub allow: Vec<Option<Vec<u32>>>,
    pub default_allow: bool,
    pub module_layer: Vec<i32>,
}

/// A removed module from the base commit, appended at the tail of `VizData::modules`.
#[derive(Debug, Clone)]
pub struct VizRemovedModule {
    pub path: String,
    pub kind: ModuleKind,
    pub package: Option<String>,
    pub not_followed: bool,
}

/// A removed edge from the base commit, appended at the tail of `VizData::edges`.
///
/// `from` and `to` use unified indices: `0..head_graph_module_count` are Head `Graph` `ModuleId`s,
/// and `head_graph_module_count + i` refers to `removed_modules[i]`.
#[derive(Debug, Clone)]
pub struct VizRemovedEdge {
    pub from: u32,
    pub to: u32,
    pub kinds: DepKinds,
    pub line: u32,
}

/// A violation that existed in the base commit and was resolved in Head.
#[derive(Debug, Clone)]
pub struct VizResolvedViolation {
    pub out: ViolationOut,
    pub fixable: bool,
    pub folder_chain: Option<String>,
}

/// Precomputed structural diff & blast-radius input for `--visualize --diff`.
#[derive(Debug, Clone)]
pub struct VizDiffInput {
    pub base_ref: String,
    pub base_sha: String,
    pub head_label: String,
    /// Number of modules in `head_graph` (boundary between head `ModuleId`s and `removed_modules`).
    pub head_graph_module_count: u32,
    /// Head `Graph` `ModuleId` indices of added modules (sorted).
    pub added_head_graph_ids: Vec<u32>,
    /// Head `Graph` `ModuleId` indices of directly modified modules (sorted).
    pub modified_head_graph_ids: Vec<u32>,
    /// `(head_graph_module_id, hop_depth)` of blast-radius impacted modules (sorted by id).
    pub impacted_head_graph_ids: Vec<(u32, u16)>,
    /// Head `Graph` `EdgeId` indices of added edges (sorted).
    pub added_head_edge_ids: Vec<u32>,
    /// Indices into Head's `violations` slice for newly introduced violations (sorted).
    pub added_violation_indices: Vec<u32>,
    /// Removed modules from Base (sorted by path).
    pub removed_modules: Vec<VizRemovedModule>,
    /// Removed edges from Base.
    pub removed_edges: Vec<VizRemovedEdge>,
    /// Resolved violations from Base.
    pub resolved_violations: Vec<VizResolvedViolation>,
    /// Package & workspace version changes from changed `package.json` files.
    pub package_changes: Vec<VizPackageChange>,
}

/// Optional extra facts from a live analysis run that enrich the viewer payload without changing
/// `CruiseResult` JSON. All fields are optional; `VizContext::default()` works with any
/// standalone `CruiseResult`.
#[derive(Default)]
pub struct VizContext<'a> {
    pub graph: Option<&'a Graph>,
    /// `(name, dir)` pairs for workspace packages.
    pub workspace: Vec<(String, String)>,
    /// Raw violations parallel to `result.violations` (for `fixable` and folder-cycle `dirs`).
    pub raw_violations: &'a [oxcruise_core::Violation],
    /// Per-module flags indexed by `Graph` `ModuleId` (or `result.modules` index when `graph` is `None`).
    pub is_entry: Option<&'a BitSet>,
    pub is_dev_entry: Option<&'a BitSet>,
    pub layers: Option<VizLayersInput>,
    pub diff: Option<&'a VizDiffInput>,
    pub production: bool,
}

/// The columnar payload of the viewer. Every column has one entry per row, so large graphs
/// stay small and decode without building an object per module.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizData {
    pub version: u32,
    pub root: String,
    /// Milliseconds since the Unix epoch.
    pub generated_at: u64,
    pub summary: Summary,
    /// Whether `exports` and `edges.names` were extracted.
    pub symbols: bool,
    pub dirs: Dirs,
    pub modules: Modules,
    pub packages: Vec<String>,
    pub rules: Vec<String>,
    pub edges: Edges,
    pub violations: Vec<Violation>,
    /// Per module, `[name, flags, line]`; empty unless `symbols`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<Vec<(String, u8, u32)>>,
    /// Deduplicated sorted symbol names referenced by `edges.names`; empty unless `symbols`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub symbol_names: Vec<String>,
    /// Workspace packages sorted by `dir`; omitted in non-monorepo runs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workspace_packages: Vec<VizWorkspacePackage>,
    /// Active `layers` architecture config mapped to `VizData` module indices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layers: Option<VizLayers>,
    /// Present when `--diff` was used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<VizDiff>,
    /// True when `--production` was passed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub production: bool,
    /// Non-fatal warnings from the run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Stale baseline keys from `--baseline`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stale_baseline: Vec<String>,
}

/// The folder tree. Index 0 is the root, whose name is empty.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Dirs {
    pub parent: Vec<u32>,
    pub name: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Modules {
    pub dir: Vec<u32>,
    pub name: Vec<String>,
    pub kind: Vec<u8>,
    pub flags: Vec<u8>,
    /// Index into `packages`, or -1.
    pub package: Vec<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Edges {
    pub from: Vec<u32>,
    pub to: Vec<u32>,
    pub kinds: Vec<u16>,
    pub flags: Vec<u8>,
    /// Source line of the import, or `0` when unknown.
    pub line: Vec<u32>,
    /// Imported symbol indices into `symbolNames` (`[-1]` = `*`, `[]` = side-effect); empty unless `symbols`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<Vec<i32>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Violation {
    /// Index into `rules`.
    pub rule: u32,
    pub level: ViolationLevel,
    pub kind: ViolationKind,
    /// The module, absent for a file that is not a module (`file` has its path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<u32>,
    /// Target path when `to` is unresolved (not in `modules`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    pub message: String,
    /// Modules of the cycle or reachability path, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<u32>,
    /// Directory ids of a folder cycle, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<u32>,
    /// True when `oxcruise --fix` can automatically fix this violation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fixable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizWorkspacePackage {
    pub name: String,
    pub dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizLayers {
    pub names: Vec<String>,
    pub allow: Vec<Option<Vec<u32>>>,
    pub default_allow: bool,
    pub module_layer: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizPackageRequirement {
    pub workspace: String,
    pub section: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizPackageChange {
    pub name: String,
    /// `"workspace"` or `"external"`
    pub kind: String,
    /// `"added"`, `"removed"`, `"major"`, `"minor"`, `"patch"`, or `"changed"`
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required_by: Vec<VizPackageRequirement>,
}

/// Sparse structural diff & blast-radius overlay appended to [`VizData`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VizDiff {
    pub base_ref: String,
    pub base_sha: String,
    pub head_label: String,
    pub added_modules: u32,
    pub removed_modules: u32,
    pub modified_modules: u32,
    pub impacted_modules: u32,
    pub unchanged_modules: u32,
    pub added_edges: u32,
    pub removed_edges: u32,
    pub added_violations: u32,
    pub resolved_violations: u32,
    pub max_blast_depth: u16,
    /// Modules at index `>= removed_mod_start` are removed ghost modules from base.
    pub removed_mod_start: u32,
    /// Edges at index `>= removed_edge_start` are removed ghost edges from base.
    pub removed_edge_start: u32,
    /// Violations at index `>= resolved_violation_start` are resolved ghost violations from base.
    pub resolved_violation_start: u32,
    /// Sparse sorted indices of added head modules.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added_mod_ids: Vec<u32>,
    /// Sparse sorted indices of modified head modules.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub modified_mod_ids: Vec<u32>,
    /// Sparse sorted indices of blast-radius impacted head modules.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub impacted_mod_ids: Vec<u32>,
    /// Hop depths parallel to `impacted_mod_ids`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub impacted_mod_depths: Vec<u16>,
    /// Sparse sorted indices of added head edges.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added_edge_ids: Vec<u32>,
    /// Sparse sorted indices of newly introduced head violations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added_violation_ids: Vec<u32>,
    /// Package & workspace version changes from changed `package.json` files.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub package_changes: Vec<VizPackageChange>,
}

impl VizData {
    /// Build the payload from a standalone `CruiseResult` using wall-clock time.
    pub fn from_result(result: &CruiseResult) -> VizData {
        Self::from_result_with(result, &VizContext::default())
    }

    /// Build the payload from a `CruiseResult` and extra analysis context using wall-clock time.
    pub fn from_result_with(result: &CruiseResult, ctx: &VizContext<'_>) -> VizData {
        Self::build(result, ctx, now_ms())
    }

    /// Build the payload directly from a borrowed [`GraphReport`] without materialising an owned
    /// [`CruiseResult`], using wall-clock time.
    pub fn from_graph(report: &GraphReport<'_>, ctx: &VizContext<'_>) -> VizData {
        Self::build_from_graph(report, ctx, now_ms())
    }

    /// Build the payload directly from a borrowed [`GraphReport`] with a chosen timestamp.
    pub fn build_from_graph(
        report: &GraphReport<'_>,
        ctx: &VizContext<'_>,
        generated_at: u64,
    ) -> VizData {
        let graph = report.graph;
        let n_graph = graph.module_count();

        let mut dirs = Dirs {
            parent: vec![0],
            name: vec![String::new()],
        };
        let mut dir_index: FxHashMap<(u32, &str), u32> = FxHashMap::default();
        let mut packages: Vec<String> = vec![];
        let mut package_index: FxHashMap<&str, i32> = FxHashMap::default();

        let extra_mods = ctx.diff.map_or(0, |d| d.removed_modules.len());
        let mut modules = Modules {
            dir: Vec::with_capacity(n_graph + extra_mods),
            name: Vec::with_capacity(n_graph + extra_mods),
            kind: Vec::with_capacity(n_graph + extra_mods),
            flags: Vec::with_capacity(n_graph + extra_mods),
            package: Vec::with_capacity(n_graph + extra_mods),
        };

        let mut graph_to_viz = vec![u32::MAX; n_graph];
        let mut viz_to_graph: Vec<usize> = Vec::with_capacity(n_graph);
        let mut index_of: FxHashMap<&str, u32> =
            FxHashMap::with_capacity_and_hasher(n_graph + extra_mods, Default::default());

        for m in graph.module_ids() {
            let module = graph.module(m);
            if module.kind == ModuleKind::Unresolved {
                continue;
            }
            let g_idx = m.idx();
            let viz_idx = modules.dir.len() as u32;
            graph_to_viz[g_idx] = viz_idx;
            viz_to_graph.push(g_idx);

            let ws_pkg = module
                .package
                .and_then(|i| report.workspace.get(i as usize))
                .map(|p| p.name.as_str());
            let mut flags = 0u8;
            if module.not_followed {
                flags |= MODULE_NOT_FOLLOWED;
            }
            if module.kind == ModuleKind::Local
                && graph.in_degree(m) == 0
                && graph.out_degree(m) == 0
            {
                flags |= MODULE_ORPHAN;
            }
            if module.parse_error.is_some() {
                flags |= MODULE_PARSE_ERROR;
            }
            if ctx.is_entry.is_some_and(|bs| bs.contains(g_idx)) {
                flags |= MODULE_ENTRY;
            }
            if ctx.is_dev_entry.is_some_and(|bs| bs.contains(g_idx)) {
                flags |= MODULE_DEV_ENTRY;
            }

            push_module(
                &module.path,
                module.kind,
                ws_pkg,
                flags,
                &mut dirs,
                &mut dir_index,
                &mut packages,
                &mut package_index,
                &mut modules,
                &mut index_of,
            );
        }

        let has_symbols = report.symbols.is_some()
            && viz_to_graph.iter().any(|&gi| {
                let m = oxcruise_core::ModuleId(gi as u32);
                !graph.module(m).exports.is_empty() || graph.out_degree(m) > 0
            });

        let mut sym_refs: Vec<&str> = vec![];
        let mut sym_index: FxHashMap<&str, i32> = FxHashMap::default();
        if has_symbols {
            for &gi in &viz_to_graph {
                let m = oxcruise_core::ModuleId(gi as u32);
                for e in graph.out_edges(m) {
                    if graph_to_viz[e.to.idx()] == u32::MAX {
                        continue;
                    }
                    if let UsedNames::Names(names) = &e.used {
                        for n in names.iter() {
                            let s = n.as_ref();
                            if sym_index.insert(s, 0).is_none() {
                                sym_refs.push(s);
                            }
                        }
                    }
                }
            }
            sym_refs.sort_unstable();
            for (i, &s) in sym_refs.iter().enumerate() {
                sym_index.insert(s, i as i32);
            }
        }
        let symbol_names: Vec<String> = sym_refs.into_iter().map(ToOwned::to_owned).collect();

        // Compute per-edge severity flags directly from violations without HashMaps.
        let mut edge_sev = vec![0u8; graph.edge_count()];
        for v in report.violations {
            let bit = match v.level {
                ViolationLevel::Error => EDGE_ERROR,
                ViolationLevel::Warn => EDGE_WARN,
            };
            match v.edge {
                Some(_) if !v.path.is_empty() && v.to.is_some() => {
                    for step in &v.path {
                        if let Some(e) = step.edge {
                            edge_sev[e.idx()] |= bit;
                        }
                    }
                }
                Some(e) => edge_sev[e.idx()] |= bit,
                None => {}
            }
        }

        let own_scc;
        let scc = match report.scc_all {
            Some(s) => s,
            None => {
                own_scc = strongly_connected_all(graph);
                &own_scc
            }
        };

        let extra_edges = ctx.diff.map_or(0, |d| d.removed_edges.len());
        let n_edges_est = graph.edge_count() + extra_edges;
        let mut edges = Edges {
            from: Vec::with_capacity(n_edges_est),
            to: Vec::with_capacity(n_edges_est),
            kinds: Vec::with_capacity(n_edges_est),
            flags: Vec::with_capacity(n_edges_est),
            line: Vec::with_capacity(n_edges_est),
            names: if has_symbols {
                Vec::with_capacity(n_edges_est)
            } else {
                vec![]
            },
        };
        let mut edge_to_viz = vec![u32::MAX; graph.edge_count()];

        for (viz_from, &gi) in viz_to_graph.iter().enumerate() {
            let m = oxcruise_core::ModuleId(gi as u32);
            for eid in graph.out_edge_ids(m) {
                let e = graph.edge(eid);
                let to = graph_to_viz[e.to.idx()];
                if to == u32::MAX {
                    continue;
                }
                let mut flags = 0u8;
                if scc.is_cyclic_edge(graph, eid) {
                    flags |= EDGE_CIRCULAR;
                }
                if e.kinds
                    .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT)
                {
                    flags |= EDGE_TYPE_ONLY;
                }
                let sev = edge_sev[eid.idx()];
                if sev & EDGE_ERROR != 0 {
                    flags |= EDGE_ERROR;
                } else if sev & EDGE_WARN != 0 {
                    flags |= EDGE_WARN;
                }
                edge_to_viz[eid.idx()] = edges.from.len() as u32;
                edges.from.push(viz_from as u32);
                edges.to.push(to);
                edges.kinds.push(edge_kinds(e.kinds));
                edges.flags.push(flags);
                edges.line.push(e.loc.map_or(0, |l| l.line));
                if has_symbols {
                    let encoded = match &e.used {
                        UsedNames::All => vec![-1],
                        UsedNames::Names(names) => names
                            .iter()
                            .filter_map(|n| sym_index.get(n.as_ref()).copied())
                            .collect(),
                    };
                    edges.names.push(encoded);
                }
            }
        }

        let mut exports = if has_symbols {
            let used = report.symbols.unwrap();
            let mut out = Vec::with_capacity(viz_to_graph.len() + extra_mods);
            for &gi in &viz_to_graph {
                let m = oxcruise_core::ModuleId(gi as u32);
                let exps = graph
                    .module(m)
                    .exports
                    .iter()
                    .enumerate()
                    .map(|(ei, x)| export_raw(x, used(m, ei)))
                    .collect();
                out.push(exps);
            }
            out
        } else {
            vec![]
        };

        let mut layers = ctx.layers.as_ref().map(|l| {
            let mut module_layer: Vec<i32> = Vec::with_capacity(viz_to_graph.len() + extra_mods);
            for &gi in &viz_to_graph {
                module_layer.push(l.module_layer.get(gi).copied().unwrap_or(-1));
            }
            VizLayers {
                names: l.names.clone(),
                allow: l.allow.clone(),
                default_allow: l.default_allow,
                module_layer,
            }
        });

        // Append ghost modules & ghost edges from Base BEFORE building violations so resolved
        // violations can reference removed modules by index.
        let removed_mod_start = modules.dir.len() as u32;
        let mut removed_to_viz: Vec<u32> = Vec::new();
        if let Some(diff_in) = ctx.diff {
            removed_to_viz.reserve(diff_in.removed_modules.len());
            for rm in &diff_in.removed_modules {
                let viz_idx = modules.dir.len() as u32;
                removed_to_viz.push(viz_idx);
                let mut flags = 0u8;
                if rm.not_followed {
                    flags |= MODULE_NOT_FOLLOWED;
                }
                push_module(
                    &rm.path,
                    rm.kind,
                    rm.package.as_deref(),
                    flags,
                    &mut dirs,
                    &mut dir_index,
                    &mut packages,
                    &mut package_index,
                    &mut modules,
                    &mut index_of,
                );
                if has_symbols {
                    exports.push(vec![]);
                }
                if let Some(l) = &mut layers {
                    l.module_layer.push(-1);
                }
            }
        }

        let removed_edge_start = edges.from.len() as u32;
        if let Some(diff_in) = ctx.diff {
            let map_unified = |u: u32| -> Option<u32> {
                if u < diff_in.head_graph_module_count {
                    let v = *graph_to_viz.get(u as usize)?;
                    (v != u32::MAX).then_some(v)
                } else {
                    removed_to_viz
                        .get((u - diff_in.head_graph_module_count) as usize)
                        .copied()
                }
            };
            for re in &diff_in.removed_edges {
                let (Some(from), Some(to)) = (map_unified(re.from), map_unified(re.to)) else {
                    continue;
                };
                let mut flags = 0u8;
                if re
                    .kinds
                    .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT)
                {
                    flags |= EDGE_TYPE_ONLY;
                }
                edges.from.push(from);
                edges.to.push(to);
                edges.kinds.push(edge_kinds(re.kinds));
                edges.flags.push(flags);
                edges.line.push(re.line);
                if has_symbols {
                    edges.names.push(vec![]);
                }
            }
        }

        let v_outs = violation_outs(graph, report.violations);
        let need_dir_paths = report.violations.iter().any(|rv| {
            rv.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("folders:"))
        }) || ctx.diff.is_some_and(|d| {
            d.resolved_violations
                .iter()
                .any(|rv| rv.folder_chain.is_some())
        });
        let dir_by_path = build_dir_by_path(&dirs, need_dir_paths);

        let mut rules: Vec<String> = vec![];
        let mut rule_index: FxHashMap<&str, u32> = FxHashMap::default();
        let mut violations: Vec<Violation> =
            Vec::with_capacity(v_outs.len() + ctx.diff.map_or(0, |d| d.resolved_violations.len()));
        for (vi, v) in v_outs.iter().enumerate() {
            let rule = intern_rule(&v.rule, &mut rules, &mut rule_index);
            let raw = report.violations.get(vi);
            violations.push(violation(
                v,
                raw.and_then(|r| r.detail.as_deref()),
                raw.is_some_and(|r| r.fix.is_some()),
                rule,
                &index_of,
                &dir_by_path,
            ));
        }

        let resolved_violation_start = violations.len() as u32;
        if let Some(diff_in) = ctx.diff {
            for rv in &diff_in.resolved_violations {
                let rule = intern_rule(&rv.out.rule, &mut rules, &mut rule_index);
                violations.push(violation(
                    &rv.out,
                    rv.folder_chain.as_deref(),
                    rv.fixable,
                    rule,
                    &index_of,
                    &dir_by_path,
                ));
            }
        }

        let diff = ctx.diff.map(|diff_in| {
            build_viz_diff(
                diff_in,
                removed_mod_start,
                removed_edge_start,
                resolved_violation_start,
                (modules.dir.len() as u32).saturating_sub(removed_mod_start),
                (edges.from.len() as u32).saturating_sub(removed_edge_start),
                (violations.len() as u32).saturating_sub(resolved_violation_start),
                &graph_to_viz,
                &edge_to_viz,
            )
        });

        let mut workspace_packages: Vec<VizWorkspacePackage> = ctx
            .workspace
            .iter()
            .map(|(name, dir)| VizWorkspacePackage {
                name: name.clone(),
                dir: dir.clone(),
            })
            .collect();
        workspace_packages.sort_by(|a, b| a.dir.cmp(&b.dir).then_with(|| a.name.cmp(&b.name)));

        VizData {
            version: VIZ_VERSION,
            root: report.root.to_string_lossy().into_owned(),
            generated_at,
            summary: Summary::new(graph, report.totals),
            symbols: has_symbols,
            dirs,
            modules,
            packages,
            rules,
            edges,
            violations,
            exports,
            symbol_names,
            workspace_packages,
            layers,
            diff,
            production: ctx.production,
            warnings: report.warnings.to_vec(),
            stale_baseline: report.stale_baseline.to_vec(),
        }
    }

    /// Build the payload from an owned `CruiseResult` with a chosen timestamp (tests pass `0` for
    /// stable snapshots).
    pub fn build(result: &CruiseResult, ctx: &VizContext<'_>, generated_at: u64) -> VizData {
        let mut dirs = Dirs {
            parent: vec![0],
            name: vec![String::new()],
        };
        let mut dir_index: FxHashMap<(u32, &str), u32> = FxHashMap::default();

        let n_mod = result.modules.len();
        let extra_mods = ctx.diff.map_or(0, |d| d.removed_modules.len());
        let mut modules = Modules {
            dir: Vec::with_capacity(n_mod + extra_mods),
            name: Vec::with_capacity(n_mod + extra_mods),
            kind: Vec::with_capacity(n_mod + extra_mods),
            flags: Vec::with_capacity(n_mod + extra_mods),
            package: Vec::with_capacity(n_mod + extra_mods),
        };
        let mut packages: Vec<String> = vec![];
        let mut package_index: FxHashMap<&str, i32> = FxHashMap::default();
        let mut index_of: FxHashMap<&str, u32> =
            FxHashMap::with_capacity_and_hasher(n_mod + extra_mods, Default::default());

        let mut graph_idx_of: Vec<usize> = Vec::with_capacity(n_mod);
        let mut graph_cursor = 0usize;

        for (i, m) in result.modules.iter().enumerate() {
            let g_idx = match ctx.graph {
                Some(g) => {
                    let g_mods = g.modules();
                    while graph_cursor < g_mods.len()
                        && g_mods[graph_cursor].path.as_str() < m.path.as_str()
                    {
                        graph_cursor += 1;
                    }
                    if graph_cursor < g_mods.len() && g_mods[graph_cursor].path == m.path {
                        let idx = graph_cursor;
                        graph_cursor += 1;
                        idx
                    } else {
                        g.find(&m.path).map_or(i, |id| id.idx())
                    }
                }
                None => i,
            };
            graph_idx_of.push(g_idx);

            let mut flags = 0u8;
            if m.not_followed {
                flags |= MODULE_NOT_FOLLOWED;
            }
            if m.orphan {
                flags |= MODULE_ORPHAN;
            }
            if m.parse_error.is_some() {
                flags |= MODULE_PARSE_ERROR;
            }
            if ctx.is_entry.is_some_and(|bs| bs.contains(g_idx)) {
                flags |= MODULE_ENTRY;
            }
            if ctx.is_dev_entry.is_some_and(|bs| bs.contains(g_idx)) {
                flags |= MODULE_DEV_ENTRY;
            }

            push_module(
                &m.path,
                m.kind,
                m.package.as_deref(),
                flags,
                &mut dirs,
                &mut dir_index,
                &mut packages,
                &mut package_index,
                &mut modules,
                &mut index_of,
            );
        }

        let has_symbols = result
            .modules
            .iter()
            .any(|m| !m.exports.is_empty() || m.dependencies.iter().any(|d| d.names.is_some()));

        let mut sym_refs: Vec<&str> = vec![];
        let mut sym_index: FxHashMap<&str, i32> = FxHashMap::default();
        if has_symbols {
            for m in &result.modules {
                for d in &m.dependencies {
                    if !index_of.contains_key(d.to.as_str()) {
                        continue;
                    }
                    if let Some(NamesOut::Some(names)) = &d.names {
                        for n in names {
                            let s = n.as_str();
                            if sym_index.insert(s, 0).is_none() {
                                sym_refs.push(s);
                            }
                        }
                    }
                }
            }
            sym_refs.sort_unstable();
            for (i, &s) in sym_refs.iter().enumerate() {
                sym_index.insert(s, i as i32);
            }
        }
        let symbol_names: Vec<String> = sym_refs.into_iter().map(ToOwned::to_owned).collect();

        let extra_edges = ctx.diff.map_or(0, |d| d.removed_edges.len());
        let n_edges_est: usize = result
            .modules
            .iter()
            .map(|m| m.dependencies.len())
            .sum::<usize>()
            + extra_edges;
        let mut edges = Edges {
            from: Vec::with_capacity(n_edges_est),
            to: Vec::with_capacity(n_edges_est),
            kinds: Vec::with_capacity(n_edges_est),
            flags: Vec::with_capacity(n_edges_est),
            line: Vec::with_capacity(n_edges_est),
            names: if has_symbols {
                Vec::with_capacity(n_edges_est)
            } else {
                vec![]
            },
        };
        let mut edge_to_viz = if ctx.diff.is_some() {
            vec![u32::MAX; ctx.graph.map_or(n_edges_est, Graph::edge_count)]
        } else {
            vec![]
        };
        for (from, m) in result.modules.iter().enumerate() {
            let mut g_edges = ctx
                .graph
                .map(|g| g.out_edge_ids(oxcruise_core::ModuleId(graph_idx_of[from] as u32)));
            for d in &m.dependencies {
                let g_eid = g_edges.as_mut().and_then(Iterator::next);
                let Some(&to) = index_of.get(d.to.as_str()) else {
                    continue; // unresolved
                };
                let mut flags = 0u8;
                if d.circular {
                    flags |= EDGE_CIRCULAR;
                }
                if d.kinds
                    .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT)
                {
                    flags |= EDGE_TYPE_ONLY;
                }
                if d.rules.iter().any(|r| r.level == ViolationLevel::Error) {
                    flags |= EDGE_ERROR;
                } else if !d.rules.is_empty() {
                    flags |= EDGE_WARN;
                }
                let viz_eid = edges.from.len() as u32;
                if !edge_to_viz.is_empty() {
                    if let Some(eid) = g_eid {
                        edge_to_viz[eid.idx()] = viz_eid;
                    } else if (viz_eid as usize) < edge_to_viz.len() {
                        edge_to_viz[viz_eid as usize] = viz_eid;
                    }
                }
                edges.from.push(from as u32);
                edges.to.push(to);
                edges.kinds.push(edge_kinds(d.kinds));
                edges.flags.push(flags);
                edges.line.push(d.line.unwrap_or(0));
                if has_symbols {
                    let encoded = match &d.names {
                        Some(NamesOut::Any) => vec![-1],
                        Some(NamesOut::Some(names)) => names
                            .iter()
                            .filter_map(|n| sym_index.get(n.as_str()).copied())
                            .collect(),
                        None => vec![],
                    };
                    edges.names.push(encoded);
                }
            }
        }

        let mut exports = if has_symbols {
            let mut out = Vec::with_capacity(n_mod + extra_mods);
            for (i, m) in result.modules.iter().enumerate() {
                let raw_exports = ctx
                    .graph
                    .and_then(|g| g.modules().get(graph_idx_of[i]))
                    .map(|gm| gm.exports.as_slice());
                out.push(
                    m.exports
                        .iter()
                        .enumerate()
                        .map(|(ei, x)| {
                            let extra_flags = raw_exports
                                .and_then(|es| es.get(ei))
                                .map_or(ExportFlags::empty(), |re| re.flags);
                            export(x, extra_flags)
                        })
                        .collect(),
                );
            }
            out
        } else {
            vec![]
        };

        let mut layers = ctx.layers.as_ref().map(|l| {
            let mut module_layer = Vec::with_capacity(n_mod + extra_mods);
            for &gi in &graph_idx_of {
                module_layer.push(l.module_layer.get(gi).copied().unwrap_or(-1));
            }
            VizLayers {
                names: l.names.clone(),
                allow: l.allow.clone(),
                default_allow: l.default_allow,
                module_layer,
            }
        });

        let graph_to_viz = if let Some(diff_in) = ctx.diff {
            let len = ctx
                .graph
                .map_or(
                    diff_in.head_graph_module_count as usize,
                    Graph::module_count,
                )
                .max(n_mod);
            let mut map = vec![u32::MAX; len];
            for (viz_idx, &gi) in graph_idx_of.iter().enumerate() {
                if gi < map.len() {
                    map[gi] = viz_idx as u32;
                }
            }
            map
        } else {
            vec![]
        };

        // Append ghost modules & ghost edges from Base BEFORE building violations so resolved
        // violations can reference removed modules by index.
        let removed_mod_start = modules.dir.len() as u32;
        let mut removed_to_viz: Vec<u32> = Vec::new();
        if let Some(diff_in) = ctx.diff {
            removed_to_viz.reserve(diff_in.removed_modules.len());
            for rm in &diff_in.removed_modules {
                let viz_idx = modules.dir.len() as u32;
                removed_to_viz.push(viz_idx);
                let mut flags = 0u8;
                if rm.not_followed {
                    flags |= MODULE_NOT_FOLLOWED;
                }
                push_module(
                    &rm.path,
                    rm.kind,
                    rm.package.as_deref(),
                    flags,
                    &mut dirs,
                    &mut dir_index,
                    &mut packages,
                    &mut package_index,
                    &mut modules,
                    &mut index_of,
                );
                if has_symbols {
                    exports.push(vec![]);
                }
                if let Some(l) = &mut layers {
                    l.module_layer.push(-1);
                }
            }
        }

        let removed_edge_start = edges.from.len() as u32;
        if let Some(diff_in) = ctx.diff {
            let map_unified = |u: u32| -> Option<u32> {
                if u < diff_in.head_graph_module_count {
                    let v = *graph_to_viz.get(u as usize)?;
                    (v != u32::MAX).then_some(v)
                } else {
                    removed_to_viz
                        .get((u - diff_in.head_graph_module_count) as usize)
                        .copied()
                }
            };
            for re in &diff_in.removed_edges {
                let (Some(from), Some(to)) = (map_unified(re.from), map_unified(re.to)) else {
                    continue;
                };
                let mut flags = 0u8;
                if re
                    .kinds
                    .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT)
                {
                    flags |= EDGE_TYPE_ONLY;
                }
                edges.from.push(from);
                edges.to.push(to);
                edges.kinds.push(edge_kinds(re.kinds));
                edges.flags.push(flags);
                edges.line.push(re.line);
                if has_symbols {
                    edges.names.push(vec![]);
                }
            }
        }

        let need_dir_paths = ctx.raw_violations.iter().any(|rv| {
            rv.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("folders:"))
        }) || ctx.diff.is_some_and(|d| {
            d.resolved_violations
                .iter()
                .any(|rv| rv.folder_chain.is_some())
        });
        let dir_by_path = build_dir_by_path(&dirs, need_dir_paths);

        let mut rules: Vec<String> = vec![];
        let mut rule_index: FxHashMap<&str, u32> = FxHashMap::default();
        let mut violations: Vec<Violation> = Vec::with_capacity(
            result.violations.len() + ctx.diff.map_or(0, |d| d.resolved_violations.len()),
        );
        for (vi, v) in result.violations.iter().enumerate() {
            let rule = intern_rule(&v.rule, &mut rules, &mut rule_index);
            let raw = ctx.raw_violations.get(vi);
            violations.push(violation(
                v,
                raw.and_then(|r| r.detail.as_deref()),
                raw.is_some_and(|r| r.fix.is_some()),
                rule,
                &index_of,
                &dir_by_path,
            ));
        }

        let resolved_violation_start = violations.len() as u32;
        if let Some(diff_in) = ctx.diff {
            for rv in &diff_in.resolved_violations {
                let rule = intern_rule(&rv.out.rule, &mut rules, &mut rule_index);
                violations.push(violation(
                    &rv.out,
                    rv.folder_chain.as_deref(),
                    rv.fixable,
                    rule,
                    &index_of,
                    &dir_by_path,
                ));
            }
        }

        let diff = ctx.diff.map(|diff_in| {
            build_viz_diff(
                diff_in,
                removed_mod_start,
                removed_edge_start,
                resolved_violation_start,
                (modules.dir.len() as u32).saturating_sub(removed_mod_start),
                (edges.from.len() as u32).saturating_sub(removed_edge_start),
                (violations.len() as u32).saturating_sub(resolved_violation_start),
                &graph_to_viz,
                &edge_to_viz,
            )
        });

        let mut workspace_packages: Vec<VizWorkspacePackage> = ctx
            .workspace
            .iter()
            .map(|(name, dir)| VizWorkspacePackage {
                name: name.clone(),
                dir: dir.clone(),
            })
            .collect();
        workspace_packages.sort_by(|a, b| a.dir.cmp(&b.dir).then_with(|| a.name.cmp(&b.name)));

        VizData {
            version: VIZ_VERSION,
            root: result.root.to_string_lossy().into_owned(),
            generated_at,
            summary: result.summary.clone(),
            symbols: has_symbols,
            dirs,
            modules,
            packages,
            rules,
            edges,
            violations,
            exports,
            symbol_names,
            workspace_packages,
            layers,
            diff,
            production: ctx.production,
            warnings: result.warnings.clone(),
            stale_baseline: result.stale_baseline.clone(),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[allow(clippy::too_many_arguments)]
fn push_module<'a>(
    path: &'a str,
    kind: ModuleKind,
    ws_package: Option<&'a str>,
    flags: u8,
    dirs: &mut Dirs,
    dir_index: &mut FxHashMap<(u32, &'a str), u32>,
    packages: &mut Vec<String>,
    package_index: &mut FxHashMap<&'a str, i32>,
    modules: &mut Modules,
    index_of: &mut FxHashMap<&'a str, u32>,
) {
    let external = kind != ModuleKind::Local;
    let mut parent = 0u32;
    let shown = match path.rfind("node_modules/") {
        Some(pos) if external => &path[pos + "node_modules/".len()..],
        _ => path,
    };
    let mut parts: Vec<&'a str> = shown.split('/').filter(|p| !p.is_empty()).collect();
    let name = parts.pop().unwrap_or(path).to_string();
    let folders = external
        .then_some(EXTERNAL_DIR)
        .into_iter()
        .chain(parts.iter().copied());
    for part in folders {
        parent = *dir_index.entry((parent, part)).or_insert_with(|| {
            let id = dirs.parent.len() as u32;
            dirs.parent.push(parent);
            dirs.name.push(part.to_string());
            id
        });
    }
    let installed = (kind == ModuleKind::Package)
        .then(|| npm_package_name(shown))
        .flatten();
    let package = match ws_package.or(installed) {
        Some(p) => *package_index.entry(p).or_insert_with(|| {
            let idx = packages.len() as i32;
            packages.push(p.to_string());
            idx
        }),
        None => -1,
    };
    index_of.insert(path, modules.dir.len() as u32);
    modules.dir.push(parent);
    modules.name.push(name);
    modules.kind.push(match kind {
        ModuleKind::Package => KIND_PACKAGE,
        ModuleKind::Builtin => KIND_BUILTIN,
        _ => KIND_LOCAL,
    });
    modules.flags.push(flags);
    modules.package.push(package);
}

#[allow(clippy::too_many_arguments)]
fn build_viz_diff(
    diff_in: &VizDiffInput,
    removed_mod_start: u32,
    removed_edge_start: u32,
    resolved_violation_start: u32,
    removed_modules: u32,
    removed_edges: u32,
    resolved_violations: u32,
    graph_to_viz: &[u32],
    edge_to_viz: &[u32],
) -> VizDiff {
    let map_mod = |ids: &[u32]| -> Vec<u32> {
        let mut out: Vec<u32> = ids
            .iter()
            .filter_map(|&gi| {
                let v = *graph_to_viz.get(gi as usize)?;
                (v != u32::MAX).then_some(v)
            })
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    };
    let added_mod_ids = map_mod(&diff_in.added_head_graph_ids);
    let modified_mod_ids = map_mod(&diff_in.modified_head_graph_ids);

    let mut impacted: Vec<(u32, u16)> = diff_in
        .impacted_head_graph_ids
        .iter()
        .filter_map(|&(gi, depth)| {
            let v = *graph_to_viz.get(gi as usize)?;
            (v != u32::MAX).then_some((v, depth))
        })
        .collect();
    impacted.sort_unstable_by_key(|&(id, _)| id);
    let mut impacted_mod_ids = Vec::with_capacity(impacted.len());
    let mut impacted_mod_depths = Vec::with_capacity(impacted.len());
    let mut max_blast_depth = 0u16;
    for (id, depth) in impacted {
        max_blast_depth = max_blast_depth.max(depth);
        impacted_mod_ids.push(id);
        impacted_mod_depths.push(depth);
    }

    let mut added_edge_ids: Vec<u32> = diff_in
        .added_head_edge_ids
        .iter()
        .filter_map(|&ei| {
            let v = *edge_to_viz.get(ei as usize)?;
            (v != u32::MAX).then_some(v)
        })
        .collect();
    added_edge_ids.sort_unstable();
    added_edge_ids.dedup();

    let mut added_violation_ids = diff_in.added_violation_indices.clone();
    added_violation_ids.sort_unstable();
    added_violation_ids.dedup();

    let added_modules = added_mod_ids.len() as u32;
    let modified_modules = modified_mod_ids.len() as u32;
    let impacted_modules = impacted_mod_ids.len() as u32;
    let unchanged_modules =
        removed_mod_start.saturating_sub(added_modules + modified_modules + impacted_modules);

    VizDiff {
        base_ref: diff_in.base_ref.clone(),
        base_sha: diff_in.base_sha.clone(),
        head_label: diff_in.head_label.clone(),
        added_modules,
        removed_modules,
        modified_modules,
        impacted_modules,
        unchanged_modules,
        added_edges: added_edge_ids.len() as u32,
        removed_edges,
        added_violations: added_violation_ids.len() as u32,
        resolved_violations,
        max_blast_depth,
        removed_mod_start,
        removed_edge_start,
        resolved_violation_start,
        added_mod_ids,
        modified_mod_ids,
        impacted_mod_ids,
        impacted_mod_depths,
        added_edge_ids,
        added_violation_ids,
        package_changes: diff_in.package_changes.clone(),
    }
}

fn intern_rule<'a>(
    rule: &'a str,
    rules: &mut Vec<String>,
    rule_index: &mut FxHashMap<&'a str, u32>,
) -> u32 {
    *rule_index.entry(rule).or_insert_with(|| {
        let id = rules.len() as u32;
        rules.push(rule.to_string());
        id
    })
}

fn build_dir_by_path(dirs: &Dirs, needed: bool) -> FxHashMap<String, u32> {
    if !needed {
        return FxHashMap::default();
    }
    let mut full_paths: Vec<String> = Vec::with_capacity(dirs.name.len());
    let mut map = FxHashMap::with_capacity_and_hasher(dirs.name.len(), Default::default());
    full_paths.push(String::new());
    map.insert(String::new(), 0);
    for id in 1..dirs.name.len() {
        let p = dirs.parent[id] as usize;
        let path = if p == 0 {
            dirs.name[id].clone()
        } else {
            format!("{}/{}", full_paths[p], dirs.name[id])
        };
        map.insert(path.clone(), id as u32);
        full_paths.push(path);
    }
    map
}

/// `react/index.js` -> `react`, `@scope/name/lib/a.js` -> `@scope/name`; the path is after `node_modules/`.
fn npm_package_name(shown: &str) -> Option<&str> {
    let mut end = shown.find('/')?;
    if shown.starts_with('@') {
        end += 1 + shown[end + 1..].find('/')?;
    }
    Some(&shown[..end])
}

fn edge_kinds(k: DepKinds) -> u16 {
    let mut out = 0;
    for (flag, bit) in [
        (DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT, KIND_TYPE_ONLY),
        (DepKinds::DYNAMIC_IMPORT, KIND_DYNAMIC),
        (DepKinds::REQUIRE, KIND_REQUIRE),
        (DepKinds::EXPORT, KIND_EXPORT),
        (DepKinds::IMPORT, KIND_IMPORT),
        (
            DepKinds::ALIASED
                | DepKinds::ALIASED_SUBPATH_IMPORT
                | DepKinds::ALIASED_TSCONFIG
                | DepKinds::ALIASED_TSCONFIG_BASE_URL
                | DepKinds::ALIASED_TSCONFIG_PATHS
                | DepKinds::ALIASED_CONFIG
                | DepKinds::ALIASED_WORKSPACE,
            KIND_ALIASED,
        ),
        (DepKinds::URL, KIND_URL),
        (DepKinds::WORKER, KIND_WORKER),
        (
            DepKinds::JSDOC | DepKinds::JSDOC_IMPORT_TAG | DepKinds::JSDOC_BRACKET_IMPORT,
            KIND_JSDOC,
        ),
        (DepKinds::CALL, KIND_CALL),
    ] {
        if k.intersects(flag) {
            out |= bit;
        }
    }
    out
}

fn export(x: &ExportOut, extra: ExportFlags) -> (String, u8, u32) {
    let mut flags = 0u8;
    if x.used {
        flags |= EXP_USED;
    }
    if x.is_type {
        flags |= EXP_TYPE;
    }
    match x.kind {
        ExportKind::Reexport => flags |= EXP_REEXPORT,
        ExportKind::Star => flags |= EXP_STAR,
        ExportKind::Namespace => flags |= EXP_NAMESPACE,
        ExportKind::Local => {}
    }
    if extra.contains(ExportFlags::PUBLIC) {
        flags |= EXP_JSDOC_PUBLIC;
    }
    if extra.contains(ExportFlags::INTERNAL) {
        flags |= EXP_JSDOC_INTERNAL;
    }
    if extra.contains(ExportFlags::IGNORE) {
        flags |= EXP_JSDOC_IGNORE;
    }
    (x.name.clone(), flags, x.line.unwrap_or(0))
}

fn export_raw(x: &oxcruise_core::Export, used: bool) -> (String, u8, u32) {
    let mut flags = 0u8;
    if used {
        flags |= EXP_USED;
    }
    if x.is_type {
        flags |= EXP_TYPE;
    }
    match x.kind {
        ExportKind::Reexport => flags |= EXP_REEXPORT,
        ExportKind::Star => flags |= EXP_STAR,
        ExportKind::Namespace => flags |= EXP_NAMESPACE,
        ExportKind::Local => {}
    }
    if x.flags.contains(ExportFlags::PUBLIC) {
        flags |= EXP_JSDOC_PUBLIC;
    }
    if x.flags.contains(ExportFlags::INTERNAL) {
        flags |= EXP_JSDOC_INTERNAL;
    }
    if x.flags.contains(ExportFlags::IGNORE) {
        flags |= EXP_JSDOC_IGNORE;
    }
    (x.name.clone(), flags, x.loc.line)
}

fn violation(
    v: &ViolationOut,
    detail: Option<&str>,
    fixable: bool,
    rule: u32,
    index_of: &FxHashMap<&str, u32>,
    dir_by_path: &FxHashMap<String, u32>,
) -> Violation {
    let module = |p: &String| index_of.get(p.as_str()).copied();
    let from = module(&v.from);
    let to = v.to.as_ref().and_then(module);
    let to_name = match (&v.to, to) {
        (Some(name), None) => Some(name.clone()),
        _ => None,
    };
    let dirs = detail
        .and_then(|d| d.strip_prefix("folders:"))
        .map(|chain| {
            let mut ids: Vec<u32> = chain
                .split("->")
                .filter_map(|folder| {
                    let norm = folder.trim().trim_matches('/');
                    dir_by_path.get(norm).copied()
                })
                .collect();
            if ids.len() > 1 && ids.first() == ids.last() {
                ids.pop();
            }
            ids
        })
        .unwrap_or_default();
    Violation {
        rule,
        level: v.level,
        kind: v.kind,
        from,
        file: from.is_none().then(|| v.from.clone()),
        to,
        to_name,
        line: v.line,
        col: v.col,
        message: v.message.clone(),
        path: v.path.iter().filter_map(|h| module(&h.module)).collect(),
        dirs,
        fixable,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oxcruise_core::{Edge, Graph, Module, ModuleId, ModuleKind, ModuleSystem};
    use oxcruise_report::{CruiseResult, GraphReport, Totals};

    use super::{VizContext, VizData, npm_package_name};

    #[test]
    fn package_name_from_installed_path() {
        assert_eq!(npm_package_name("react/index.js"), Some("react"));
        assert_eq!(npm_package_name("react/cjs/react.js"), Some("react"));
        assert_eq!(
            npm_package_name("@scope/name/lib/a.js"),
            Some("@scope/name")
        );
        assert_eq!(npm_package_name("index.js"), None);
        assert_eq!(npm_package_name("@scope/index.js"), None);
    }

    #[test]
    fn build_from_graph_matches_build_from_result() {
        let modules = vec![
            Module::new("src/a.ts", ModuleKind::Local),
            Module::new("src/b.ts", ModuleKind::Local),
            Module::new("node_modules/react/index.js", ModuleKind::Package),
            Module::new("missing", ModuleKind::Unresolved),
        ];
        let edges = vec![
            Edge {
                from: ModuleId(0),
                to: ModuleId(1),
                specifier: "./b".into(),
                kinds: oxcruise_core::DepKinds::IMPORT | oxcruise_core::DepKinds::LOCAL,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used: oxcruise_core::UsedNames::All,
            },
            Edge {
                from: ModuleId(0),
                to: ModuleId(2),
                specifier: "react".into(),
                kinds: oxcruise_core::DepKinds::IMPORT | oxcruise_core::DepKinds::NPM,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used: oxcruise_core::UsedNames::All,
            },
            Edge {
                from: ModuleId(1),
                to: ModuleId(3),
                specifier: "missing".into(),
                kinds: oxcruise_core::DepKinds::IMPORT | oxcruise_core::DepKinds::UNKNOWN,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used: oxcruise_core::UsedNames::All,
            },
        ];
        let graph = Graph::build(modules, edges);
        let totals = Totals::default();
        let report = GraphReport {
            graph: &graph,
            workspace: &[],
            root: Path::new("/proj"),
            violations: &[],
            totals,
            warnings: &[],
            stale_baseline: &[],
            scc_all: None,
            metrics: None,
            symbols: None,
        };
        let result = CruiseResult::build(&graph, &[], "/proj".into(), &[], totals, vec![], None);
        let ctx = VizContext {
            graph: Some(&graph),
            ..VizContext::default()
        };
        assert_eq!(
            VizData::build_from_graph(&report, &ctx, 0),
            VizData::build(&result, &ctx, 0)
        );

        let diff_in = super::VizDiffInput {
            base_ref: "HEAD~1".into(),
            base_sha: "abc1234".into(),
            head_label: "main".into(),
            head_graph_module_count: graph.module_count() as u32,
            added_head_graph_ids: vec![0],
            modified_head_graph_ids: vec![1],
            impacted_head_graph_ids: vec![],
            added_head_edge_ids: vec![0],
            added_violation_indices: vec![],
            removed_modules: vec![super::VizRemovedModule {
                path: "src/old.ts".into(),
                kind: ModuleKind::Local,
                package: None,
                not_followed: false,
            }],
            removed_edges: vec![super::VizRemovedEdge {
                from: graph.module_count() as u32,
                to: 1,
                kinds: oxcruise_core::DepKinds::IMPORT | oxcruise_core::DepKinds::LOCAL,
                line: 1,
            }],
            resolved_violations: vec![],
            package_changes: vec![],
        };
        let diff_ctx = VizContext {
            graph: Some(&graph),
            diff: Some(&diff_in),
            ..VizContext::default()
        };
        assert_eq!(
            VizData::build_from_graph(&report, &diff_ctx, 0),
            VizData::build(&result, &diff_ctx, 0)
        );
    }
}
