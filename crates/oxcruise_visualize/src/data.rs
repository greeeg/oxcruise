use std::time::{SystemTime, UNIX_EPOCH};

use oxcruise_core::{DepKinds, ExportFlags, ExportKind, Graph, ModuleKind, ViolationLevel};
use oxcruise_graph::analyses::BitSet;
use oxcruise_report::{CruiseResult, ExportOut, NamesOut, Summary, ViolationKind, ViolationOut};
use rustc_hash::FxHashMap;
use serde::Serialize;

/// Bumped when the viewer cannot read older data.
pub const VIZ_VERSION: u32 = 3;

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
const MODULE_CHANGED: u8 = 32;
const MODULE_AFFECTED: u8 = 64;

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
    pub is_changed: Option<&'a BitSet>,
    pub is_affected: Option<&'a BitSet>,
    pub affected_ref: Option<&'a str>,
    pub layers: Option<VizLayersInput>,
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
    /// Present when `--affected` or `--affected-files` was used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affected: Option<VizAffected>,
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
pub struct VizAffected {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    pub changed: u32,
    pub affected: u32,
}

impl VizData {
    /// Build the payload from a standalone `CruiseResult` using wall-clock time.
    pub fn from_result(result: &CruiseResult) -> VizData {
        Self::from_result_with(result, &VizContext::default())
    }

    /// Build the payload from a `CruiseResult` and extra analysis context using wall-clock time.
    pub fn from_result_with(result: &CruiseResult, ctx: &VizContext<'_>) -> VizData {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Self::build(result, ctx, now)
    }

    /// Build the payload with a chosen timestamp (tests pass `0` for stable snapshots).
    pub fn build(result: &CruiseResult, ctx: &VizContext<'_>, generated_at: u64) -> VizData {
        let mut dirs = Dirs {
            parent: vec![0],
            name: vec![String::new()],
        };
        let mut dir_index: FxHashMap<(u32, &str), u32> = FxHashMap::default();

        let n_mod = result.modules.len();
        let mut modules = Modules {
            dir: Vec::with_capacity(n_mod),
            name: Vec::with_capacity(n_mod),
            kind: Vec::with_capacity(n_mod),
            flags: Vec::with_capacity(n_mod),
            package: Vec::with_capacity(n_mod),
        };
        let mut packages: Vec<String> = vec![];
        let mut package_index: FxHashMap<&str, i32> = FxHashMap::default();
        let mut index_of: FxHashMap<&str, u32> =
            FxHashMap::with_capacity_and_hasher(n_mod, Default::default());

        // Map each `result.modules[i]` to its `Graph` module index (when `ctx.graph` is present)
        // so optional arrays stay aligned even when `CruiseResult` skips unresolved modules.
        // `result.modules` follows `Graph` order, so a linear cursor avoids O(N log N) lookups.
        let mut graph_idx_of: Vec<usize> = Vec::with_capacity(n_mod);
        let mut graph_cursor = 0usize;
        let mut changed_count = 0u32;
        let mut affected_count = 0u32;
        let has_affected = ctx.is_changed.is_some() || ctx.is_affected.is_some();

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

            let external = m.kind != ModuleKind::Local;
            let mut parent = 0u32;
            // `node_modules/react/index.js` is `(external)/react/index.js`
            let shown = match m.path.rfind("node_modules/") {
                Some(pos) if external => &m.path[pos + "node_modules/".len()..],
                _ => m.path.as_str(),
            };
            let mut parts: Vec<&str> = shown.split('/').filter(|p| !p.is_empty()).collect();
            let name = parts.pop().unwrap_or(&m.path).to_string();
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
            // `m.package` is the workspace package owning a file; an installed package has none, so
            // its name comes from the path (`react`, `@scope/name`)
            let installed = (m.kind == ModuleKind::Package)
                .then(|| npm_package_name(shown))
                .flatten();
            let package = match m.package.as_deref().or(installed) {
                Some(p) => *package_index.entry(p).or_insert_with(|| {
                    packages.push(p.to_string());
                    packages.len() as i32 - 1
                }),
                None => -1,
            };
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
            if ctx.is_changed.is_some_and(|bs| bs.contains(g_idx)) {
                flags |= MODULE_CHANGED;
                changed_count += 1;
            }
            if ctx.is_affected.is_some_and(|bs| bs.contains(g_idx)) {
                flags |= MODULE_AFFECTED;
                affected_count += 1;
            }
            index_of.insert(&m.path, modules.dir.len() as u32);
            modules.dir.push(parent);
            modules.name.push(name);
            modules.kind.push(match m.kind {
                ModuleKind::Package => KIND_PACKAGE,
                ModuleKind::Builtin => KIND_BUILTIN,
                _ => KIND_LOCAL,
            });
            modules.flags.push(flags);
            modules.package.push(package);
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

        let n_edges_est: usize = result.modules.iter().map(|m| m.dependencies.len()).sum();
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
        for (from, m) in result.modules.iter().enumerate() {
            for d in &m.dependencies {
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

        // Only build `dir_by_path` if a folder-cycle violation actually needs it.
        let need_dir_paths = ctx.raw_violations.iter().any(|rv| {
            rv.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("folders:"))
        });
        let dir_by_path: FxHashMap<String, u32> = if need_dir_paths {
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
        } else {
            FxHashMap::default()
        };

        let mut rules: Vec<String> = vec![];
        let mut rule_index: FxHashMap<&str, u32> = FxHashMap::default();
        let violations = result
            .violations
            .iter()
            .enumerate()
            .map(|(vi, v)| {
                let rule = *rule_index.entry(v.rule.as_str()).or_insert_with(|| {
                    rules.push(v.rule.clone());
                    rules.len() as u32 - 1
                });
                let raw = ctx.raw_violations.get(vi);
                violation(v, raw, rule, &index_of, &dir_by_path)
            })
            .collect();

        let exports = if has_symbols {
            result
                .modules
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let raw_exports = ctx
                        .graph
                        .and_then(|g| g.modules().get(graph_idx_of[i]))
                        .map(|gm| gm.exports.as_slice());
                    m.exports
                        .iter()
                        .enumerate()
                        .map(|(ei, x)| {
                            let extra_flags = raw_exports
                                .and_then(|es| es.get(ei))
                                .map_or(ExportFlags::empty(), |re| re.flags);
                            export(x, extra_flags)
                        })
                        .collect()
                })
                .collect()
        } else {
            vec![]
        };

        let mut workspace_packages: Vec<VizWorkspacePackage> = ctx
            .workspace
            .iter()
            .map(|(name, dir)| VizWorkspacePackage {
                name: name.clone(),
                dir: dir.clone(),
            })
            .collect();
        workspace_packages.sort_by(|a, b| a.dir.cmp(&b.dir).then_with(|| a.name.cmp(&b.name)));

        let layers = ctx.layers.as_ref().map(|l| {
            let module_layer = graph_idx_of
                .iter()
                .map(|&gi| l.module_layer.get(gi).copied().unwrap_or(-1))
                .collect();
            VizLayers {
                names: l.names.clone(),
                allow: l.allow.clone(),
                default_allow: l.default_allow,
                module_layer,
            }
        });

        let affected = has_affected.then(|| VizAffected {
            git_ref: ctx.affected_ref.map(ToOwned::to_owned),
            changed: changed_count,
            affected: affected_count,
        });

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
            affected,
            production: ctx.production,
            warnings: result.warnings.clone(),
            stale_baseline: result.stale_baseline.clone(),
        }
    }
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

fn violation(
    v: &ViolationOut,
    raw: Option<&oxcruise_core::Violation>,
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
    let dirs = raw
        .and_then(|rv| rv.detail.as_deref())
        .and_then(|d| d.strip_prefix("folders:"))
        .map(|chain| {
            let mut ids: Vec<u32> = chain
                .split("->")
                .filter_map(|folder| {
                    let norm = folder.trim().trim_matches('/');
                    dir_by_path.get(norm).copied()
                })
                .collect();
            // Drop trailing repeat of the start folder if present (`a->b->a` -> `[a, b]`)
            if ids.len() > 1 && ids.first() == ids.last() {
                ids.pop();
            }
            ids
        })
        .unwrap_or_default();
    let fixable = raw.is_some_and(|rv| rv.fix.is_some());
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
    use super::npm_package_name;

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
}
