use std::path::{Path, PathBuf};

use oxcruise_core::{
    DepKinds, Export, ExportKind, Graph, ModuleId, ModuleKind, ModuleSystem, Subject, UsedNames,
    Violation, ViolationLevel,
};
use oxcruise_graph::analyses::{Metrics, Scc, strongly_connected_all};
use oxcruise_resolve::WorkspacePackage;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// 2: field names are camelCase; violations on exports and files have their own `kind`;
/// `summary.totalModules` counts the entries of `modules`.
/// 4: `summary.baselined` counts violations hidden by `--baseline`; `staleBaseline` lists stale
/// baseline keys when `--baseline` is used.
/// 5: `ViolationOut.path` replaces `cycle`; `moduleSystem` uses `"esm"`; `DepKinds` removes dead
/// legacy names and renames `"aliased-webpack"` to `"aliased-config"`.
/// 6: removes `ViolationOut.specifierLen` (replaced with optional `endLine`/`endCol`), omits
/// invalid `DepOut.cycle` on folder cycles, unifies `staleBaseline` omission, and adds opt-in
/// `ModuleOut.metrics`.
pub const RESULT_VERSION: u32 = 6;

/// Whether export `export_idx` of a module is used.
pub type ExportUsed<'a> = dyn Fn(ModuleId, usize) -> bool + Sync + 'a;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CruiseResult {
    pub version: u32,
    /// Where source snippets are read from; not part of the JSON.
    #[serde(skip)]
    pub root: PathBuf,
    pub modules: Vec<ModuleOut>,
    pub violations: Vec<ViolationOut>,
    pub summary: Summary,
    pub warnings: Vec<String>,
    /// Sorted `--baseline` entries that matched no violation in this run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_baseline: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricsOut {
    pub ca: u32,
    pub ce: u32,
    pub instability: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleOut {
    pub path: String,
    pub kind: ModuleKind,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub package: Option<String>,
    /// Present in the graph but not explored (`doNotFollow`, depth limit, npm).
    pub not_followed: bool,
    pub orphan: bool,
    pub dependencies: Vec<DepOut>,
    pub dependents: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub parse_error: Option<String>,
    /// What the module exports and whether anything uses it (only when symbols were extracted).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub exports: Vec<ExportOut>,
    /// Opt-in coupling metrics when `Analyses::METRICS` ran.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub metrics: Option<MetricsOut>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOut {
    pub name: String,
    pub kind: ExportKind,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub is_type: bool,
    /// Where it is declared; absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub col: Option<u32>,
    /// Path of the module a re-export reads from.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub from: Option<String>,
    /// Name read from `from`: `a` in `export { a as b } from "x"`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub imported: Option<String>,
    /// Some module imports it, or it is part of an entry point's interface.
    pub used: bool,
}

/// The names a dependency uses from its target. In JSON, `"*"` or the list of names.
#[derive(Debug, Clone, PartialEq)]
pub enum NamesOut {
    /// Anything.
    Any,
    /// Exports used; `E.A` is a member of an export.
    Some(Vec<String>),
}

impl Serialize for NamesOut {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Any => s.serialize_str("*"),
            Self::Some(names) => names.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for NamesOut {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        /// Only the string `"*"`.
        #[derive(Deserialize)]
        enum Star {
            #[serde(rename = "*")]
            Any,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Star(Star),
            List(Vec<String>),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Star(Star::Any) => Self::Any,
            Raw::List(names) => Self::Some(names),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepOut {
    pub to: String,
    pub to_kind: ModuleKind,
    pub specifier: String,
    pub kinds: DepKinds,
    pub module_system: ModuleSystem,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub col: Option<u32>,
    /// On an import cycle of the whole graph, type-only imports included, whether or not a rule
    /// reports it. `circular-dependencies` ignores type-only imports by default (`includeTypeOnly`).
    pub circular: bool,
    /// The cycle a `circular-dependencies` violation reports through this dependency, starting here.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub cycle: Vec<CycleHop>,
    /// The rules that reported this dependency.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub rules: Vec<RuleRef>,
    /// Only when symbols were extracted.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub names: Option<NamesOut>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleHop {
    pub module: String,
    /// Kinds of the edge leaving this module towards the next hop.
    pub kinds: DepKinds,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleRef {
    pub name: String,
    pub level: ViolationLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViolationKind {
    Dependency,
    Module,
    Cycle,
    Reachability,
    /// An export of a module (`from` is the module).
    Export,
    /// A file that is not a module, such as a `package.json` (`from` is its path).
    File,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViolationOut {
    pub rule: String,
    pub level: ViolationLevel,
    pub kind: ViolationKind,
    pub from: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub col: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub end_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub end_col: Option<u32>,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub path: Vec<CycleHop>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub error: usize,
    pub warn: usize,
    pub suppressed: usize,
    #[serde(default)]
    pub baselined: usize,
    pub total_modules: usize,
    pub total_dependencies: usize,
}

/// How many violations a run found, before `--quiet` or `--fix` took any out of sight.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub error: usize,
    pub warn: usize,
    pub suppressed: usize,
    pub baselined: usize,
}

impl Totals {
    pub fn of(violations: &[Violation], suppressed: usize) -> Self {
        let count = |s| violations.iter().filter(|v| v.level == s).count();
        Self {
            error: count(ViolationLevel::Error),
            warn: count(ViolationLevel::Warn),
            suppressed,
            baselined: 0,
        }
    }
}

/// Borrowed inputs for rendering a report directly from a [`Graph`] without materialising
/// an owned [`CruiseResult`].
pub struct GraphReport<'a> {
    pub graph: &'a Graph,
    pub workspace: &'a [WorkspacePackage],
    pub root: &'a Path,
    pub violations: &'a [Violation],
    pub totals: Totals,
    pub warnings: &'a [String],
    pub stale_baseline: &'a [String],
    pub scc_all: Option<&'a Scc>,
    pub metrics: Option<&'a [Metrics]>,
    pub symbols: Option<&'a ExportUsed<'a>>,
}

pub(crate) struct EdgeAnnotations {
    pub(crate) rules: FxHashMap<u32, Vec<RuleRef>>,
    pub(crate) cycles: FxHashMap<u32, Vec<CycleHop>>,
}

pub(crate) fn edge_annotations(graph: &Graph, violations: &[Violation]) -> EdgeAnnotations {
    let mut rules: FxHashMap<u32, Vec<RuleRef>> = FxHashMap::default();
    let mut cycles: FxHashMap<u32, Vec<CycleHop>> = FxHashMap::default();
    for v in violations {
        let Some(e) = v.edge else { continue };
        let r = RuleRef {
            name: v.rule.clone(),
            level: v.level,
        };
        if !v.path.is_empty() && v.to.is_some() {
            // A cycle is reported once, but every edge on it is part of it.
            let all = hops(graph, &v.path);
            for (i, step) in v.path.iter().enumerate() {
                let Some(e) = step.edge else { continue };
                rules.entry(e.0).or_default().push(r.clone());
                cycles.entry(e.0).or_insert_with(|| {
                    let mut rotated = all.clone();
                    rotated.rotate_left(i);
                    rotated
                });
            }
        } else {
            rules.entry(e.0).or_default().push(r);
        }
    }
    EdgeAnnotations { rules, cycles }
}

impl CruiseResult {
    /// Attach sorted stale baseline keys to this result.
    #[must_use]
    pub fn with_stale_baseline(mut self, stale_baseline: Vec<String>) -> Self {
        self.stale_baseline = stale_baseline;
        self
    }

    /// Assemble the result of a run. `violations` must already be sorted and suppression-filtered;
    /// they may be fewer than `totals` counts (see [`Totals`]).
    pub fn build(
        graph: &Graph,
        workspace: &[WorkspacePackage],
        root: PathBuf,
        violations: &[Violation],
        totals: Totals,
        warnings: Vec<String>,
        // `Some` when symbols were extracted: whether `(module, export name)` is used
        symbols: Option<&ExportUsed<'_>>,
    ) -> Self {
        Self::build_with_scc(
            graph, workspace, root, violations, totals, warnings, None, symbols,
        )
    }

    /// Like [`CruiseResult::build`], reusing an already-computed all-edges [`Scc`] when available.
    #[expect(clippy::too_many_arguments)]
    pub fn build_with_scc(
        graph: &Graph,
        workspace: &[WorkspacePackage],
        root: PathBuf,
        violations: &[Violation],
        totals: Totals,
        warnings: Vec<String>,
        scc_all: Option<&Scc>,
        symbols: Option<&ExportUsed<'_>>,
    ) -> Self {
        Self::build_with_analyses(
            graph, workspace, root, violations, totals, warnings, scc_all, None, symbols,
        )
    }

    /// Like [`CruiseResult::build_with_scc`], also attaching opt-in coupling [`Metrics`] when computed.
    #[expect(clippy::too_many_arguments)]
    pub fn build_with_analyses(
        graph: &Graph,
        workspace: &[WorkspacePackage],
        root: PathBuf,
        violations: &[Violation],
        totals: Totals,
        warnings: Vec<String>,
        scc_all: Option<&Scc>,
        metrics: Option<&[Metrics]>,
        symbols: Option<&ExportUsed<'_>>,
    ) -> Self {
        let name = |m| graph.module(m).path.clone();

        let mut ann = edge_annotations(graph, violations);
        let own_scc;
        let scc = match scc_all {
            Some(s) => s,
            None => {
                own_scc = strongly_connected_all(graph);
                &own_scc
            }
        };

        let mut modules = Vec::with_capacity(graph.module_count());
        for m in graph.module_ids() {
            let module = graph.module(m);
            if module.kind == ModuleKind::Unresolved {
                continue;
            }
            let mut dependents: Vec<String> = Vec::new();
            let mut last_from: Option<ModuleId> = None;
            for &from in graph.in_sources(m) {
                if from != m && last_from != Some(from) {
                    last_from = Some(from);
                    dependents.push(name(from));
                }
            }
            let out_ids = graph.out_edge_ids(m);
            let mut dependencies = Vec::with_capacity(out_ids.len());
            for id in out_ids {
                let e = graph.edge(id);
                let cycle = ann.cycles.remove(&id.0).unwrap_or_default();
                let rules = ann.rules.remove(&id.0).unwrap_or_default();
                dependencies.push(DepOut {
                    to: name(e.to),
                    to_kind: graph.module(e.to).kind,
                    specifier: e.specifier.clone(),
                    kinds: e.kinds,
                    module_system: e.module_system,
                    line: e.loc.map(|l| l.line),
                    col: e.loc.map(|l| l.col),
                    circular: scc.is_cyclic_edge(graph, id),
                    cycle,
                    rules,
                    names: symbols.map(|_| match &e.used {
                        UsedNames::All => NamesOut::Any,
                        UsedNames::Names(n) => {
                            NamesOut::Some(n.iter().map(std::string::ToString::to_string).collect())
                        }
                    }),
                });
            }
            modules.push(ModuleOut {
                path: module.path.clone(),
                kind: module.kind,
                package: module
                    .package
                    .and_then(|i| workspace.get(i as usize))
                    .map(|p| p.name.clone()),
                not_followed: module.not_followed,
                orphan: module.kind == ModuleKind::Local
                    && graph.in_degree(m) == 0
                    && graph.out_degree(m) == 0,
                dependencies,
                dependents,
                parse_error: module.parse_error.clone(),
                exports: symbols.map_or(vec![], |used| {
                    module
                        .exports
                        .iter()
                        .enumerate()
                        .map(|(idx, x)| ExportOut {
                            name: x.name.clone(),
                            kind: x.kind,
                            is_type: x.is_type,
                            // line 0 is "unknown"
                            line: (x.loc.line != 0).then_some(x.loc.line),
                            col: (x.loc.line != 0).then_some(x.loc.col),
                            from: x.from.map(name),
                            imported: x.imported.clone(),
                            used: used(m, idx),
                        })
                        .collect()
                }),
                metrics: metrics.and_then(|slice| {
                    (module.kind == ModuleKind::Local).then(|| {
                        let mt = slice[m.idx()];
                        MetricsOut {
                            ca: mt.ca,
                            ce: mt.ce,
                            instability: mt.instability,
                        }
                    })
                }),
            });
        }

        let out = violation_outs(graph, violations);

        Self {
            version: RESULT_VERSION,
            root,
            summary: Summary::new(graph, totals),
            modules,
            violations: out,
            warnings,
            stale_baseline: vec![],
        }
    }
}

/// Zero-copy JSON serializer matching [`CruiseResult`]'s exact wire format.
pub(crate) struct StreamedResult<'a> {
    report: &'a GraphReport<'a>,
    scc: &'a Scc,
    ann: EdgeAnnotations,
    violations: Vec<ViolationOut>,
    summary: Summary,
}

impl<'a> StreamedResult<'a> {
    pub(crate) fn new(report: &'a GraphReport<'a>, scc: &'a Scc) -> Self {
        Self {
            ann: edge_annotations(report.graph, report.violations),
            violations: violation_outs(report.graph, report.violations),
            summary: Summary::new(report.graph, report.totals),
            report,
            scc,
        }
    }
}

impl Serialize for StreamedResult<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let fields = if self.report.stale_baseline.is_empty() {
            5
        } else {
            6
        };
        let mut st = s.serialize_struct("CruiseResult", fields)?;
        st.serialize_field("version", &RESULT_VERSION)?;
        st.serialize_field(
            "modules",
            &ModulesSeq {
                report: self.report,
                scc: self.scc,
                ann: &self.ann,
            },
        )?;
        st.serialize_field("violations", &self.violations)?;
        st.serialize_field("summary", &self.summary)?;
        st.serialize_field("warnings", self.report.warnings)?;
        if !self.report.stale_baseline.is_empty() {
            st.serialize_field("staleBaseline", self.report.stale_baseline)?;
        }
        st.end()
    }
}

struct ModulesSeq<'a> {
    report: &'a GraphReport<'a>,
    scc: &'a Scc,
    ann: &'a EdgeAnnotations,
}

impl Serialize for ModulesSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let g = self.report.graph;
        let mut seq = s.serialize_seq(None)?;
        for m in g.module_ids() {
            if g.module(m).kind == ModuleKind::Unresolved {
                continue;
            }
            seq.serialize_element(&ModuleRef {
                m,
                report: self.report,
                scc: self.scc,
                ann: self.ann,
            })?;
        }
        seq.end()
    }
}

struct ModuleRef<'a> {
    m: ModuleId,
    report: &'a GraphReport<'a>,
    scc: &'a Scc,
    ann: &'a EdgeAnnotations,
}

impl Serialize for ModuleRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let g = self.report.graph;
        let module = g.module(self.m);
        let package = module
            .package
            .and_then(|i| self.report.workspace.get(i as usize))
            .map(|p| p.name.as_str());
        let orphan = module.kind == ModuleKind::Local
            && g.in_degree(self.m) == 0
            && g.out_degree(self.m) == 0;
        let has_exports = self.report.symbols.is_some() && !module.exports.is_empty();
        let metrics = self
            .report
            .metrics
            .and_then(|ms| ms.get(self.m.idx()))
            .map(|m| MetricsOut {
                ca: m.ca,
                ce: m.ce,
                instability: m.instability,
            });
        let len = 6
            + usize::from(package.is_some())
            + usize::from(module.parse_error.is_some())
            + usize::from(has_exports)
            + usize::from(metrics.is_some());
        let mut st = s.serialize_struct("ModuleOut", len)?;
        st.serialize_field("path", &module.path)?;
        st.serialize_field("kind", &module.kind)?;
        if let Some(pkg) = package {
            st.serialize_field("package", pkg)?;
        }
        st.serialize_field("notFollowed", &module.not_followed)?;
        st.serialize_field("orphan", &orphan)?;
        st.serialize_field(
            "dependencies",
            &DepsSeq {
                m: self.m,
                report: self.report,
                scc: self.scc,
                ann: self.ann,
            },
        )?;
        st.serialize_field("dependents", &DependentsSeq { g, m: self.m })?;
        if let Some(err) = &module.parse_error {
            st.serialize_field("parseError", err)?;
        }
        if let Some(used) = self.report.symbols
            && !module.exports.is_empty()
        {
            st.serialize_field(
                "exports",
                &ExportsSeq {
                    g,
                    m: self.m,
                    exports: &module.exports,
                    used,
                },
            )?;
        }
        if let Some(metrics) = metrics {
            st.serialize_field("metrics", &metrics)?;
        }
        st.end()
    }
}

struct DependentsSeq<'a> {
    g: &'a Graph,
    m: ModuleId,
}

impl Serialize for DependentsSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(None)?;
        let mut last: Option<ModuleId> = None;
        for &from in self.g.in_sources(self.m) {
            if from != self.m && last != Some(from) {
                last = Some(from);
                seq.serialize_element(&self.g.module(from).path)?;
            }
        }
        seq.end()
    }
}

struct DepsSeq<'a> {
    m: ModuleId,
    report: &'a GraphReport<'a>,
    scc: &'a Scc,
    ann: &'a EdgeAnnotations,
}

impl Serialize for DepsSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let ids = self.report.graph.out_edge_ids(self.m);
        let mut seq = s.serialize_seq(Some(ids.len()))?;
        for id in ids {
            seq.serialize_element(&DepRef {
                id,
                report: self.report,
                scc: self.scc,
                ann: self.ann,
            })?;
        }
        seq.end()
    }
}

struct DepRef<'a> {
    id: oxcruise_core::EdgeId,
    report: &'a GraphReport<'a>,
    scc: &'a Scc,
    ann: &'a EdgeAnnotations,
}

struct NamesRef<'a>(&'a UsedNames);

impl Serialize for NamesRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            UsedNames::All => s.serialize_str("*"),
            UsedNames::Names(n) => n.serialize(s),
        }
    }
}

impl Serialize for DepRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let g = self.report.graph;
        let e = g.edge(self.id);
        let to = g.module(e.to);
        let cycle = if self.ann.cycles.is_empty() {
            None
        } else {
            self.ann.cycles.get(&self.id.0).map(Vec::as_slice)
        };
        let rules = if self.ann.rules.is_empty() {
            None
        } else {
            self.ann.rules.get(&self.id.0).map(Vec::as_slice)
        };
        let circular = self.scc.is_cyclic_pair(e.from, e.to);
        let len = 6
            + usize::from(e.loc.is_some()) * 2
            + usize::from(cycle.is_some_and(|c| !c.is_empty()))
            + usize::from(rules.is_some_and(|r| !r.is_empty()))
            + usize::from(self.report.symbols.is_some());
        let mut st = s.serialize_struct("DepOut", len)?;
        st.serialize_field("to", &to.path)?;
        st.serialize_field("toKind", &to.kind)?;
        st.serialize_field("specifier", &e.specifier)?;
        st.serialize_field("kinds", &e.kinds)?;
        st.serialize_field("moduleSystem", &e.module_system)?;
        if let Some(l) = e.loc {
            st.serialize_field("line", &l.line)?;
            st.serialize_field("col", &l.col)?;
        }
        st.serialize_field("circular", &circular)?;
        if let Some(c) = cycle
            && !c.is_empty()
        {
            st.serialize_field("cycle", c)?;
        }
        if let Some(r) = rules
            && !r.is_empty()
        {
            st.serialize_field("rules", r)?;
        }
        if self.report.symbols.is_some() {
            st.serialize_field("names", &NamesRef(&e.used))?;
        }
        st.end()
    }
}

struct ExportsSeq<'a> {
    g: &'a Graph,
    m: ModuleId,
    exports: &'a [Export],
    used: &'a ExportUsed<'a>,
}

impl Serialize for ExportsSeq<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(self.exports.len()))?;
        for (idx, x) in self.exports.iter().enumerate() {
            seq.serialize_element(&ExportRef {
                g: self.g,
                m: self.m,
                idx,
                x,
                used: self.used,
            })?;
        }
        seq.end()
    }
}

struct ExportRef<'a> {
    g: &'a Graph,
    m: ModuleId,
    idx: usize,
    x: &'a Export,
    used: &'a ExportUsed<'a>,
}

impl Serialize for ExportRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let x = self.x;
        let has_loc = x.loc.line != 0;
        let len = 3
            + usize::from(x.is_type)
            + usize::from(has_loc) * 2
            + usize::from(x.from.is_some())
            + usize::from(x.imported.is_some());
        let mut st = s.serialize_struct("ExportOut", len)?;
        st.serialize_field("name", &x.name)?;
        st.serialize_field("kind", &x.kind)?;
        if x.is_type {
            st.serialize_field("isType", &true)?;
        }
        if has_loc {
            st.serialize_field("line", &x.loc.line)?;
            st.serialize_field("col", &x.loc.col)?;
        }
        if let Some(from) = x.from {
            st.serialize_field("from", &self.g.module(from).path)?;
        }
        if let Some(imp) = &x.imported {
            st.serialize_field("imported", imp)?;
        }
        let used = (self.used)(self.m, self.idx);
        st.serialize_field("used", &used)?;
        st.end()
    }
}

/// The violations of a run in their output form.
pub fn violation_outs(graph: &Graph, violations: &[Violation]) -> Vec<ViolationOut> {
    let name = |m| graph.module(m).path.clone();
    violations
        .iter()
        .map(|v| {
            let kind = match (&v.subject, v.edge, v.path.len()) {
                (Subject::Export(_), ..) => ViolationKind::Export,
                (Subject::File(_) | Subject::Path(_), ..) => ViolationKind::File,
                (_, Some(_), n) if n > 0 => ViolationKind::Cycle,
                (_, Some(_), _) => ViolationKind::Dependency,
                (_, None, n) if n > 0 => ViolationKind::Reachability,
                (_, None, _) => ViolationKind::Module,
            };
            ViolationOut {
                rule: v.rule.clone(),
                level: v.level,
                kind,
                from: match &v.subject {
                    Subject::File(f) | Subject::Path(f) => f.clone(),
                    _ => name(v.from),
                },
                to: v.to.map(name),
                line: v.loc.map(|l| l.line),
                col: v.loc.map(|l| l.col),
                end_line: v.loc.map(|l| l.line),
                end_col: v.edge.and_then(|e| {
                    v.loc
                        .map(|l| l.col + graph.edge(e).specifier.len() as u32 + 2)
                }),
                message: v.message.clone(),
                path: if kind == ViolationKind::Cycle || kind == ViolationKind::Reachability {
                    hops(graph, &v.path)
                } else {
                    vec![]
                },
            }
        })
        .collect()
}

impl Summary {
    pub fn new(graph: &Graph, totals: Totals) -> Self {
        Self {
            error: totals.error,
            warn: totals.warn,
            suppressed: totals.suppressed,
            baselined: totals.baselined,
            // what `modules` lists: unresolved specifiers are leaves, not modules
            total_modules: graph
                .module_ids()
                .filter(|&m| graph.module(m).kind != ModuleKind::Unresolved)
                .count(),
            total_dependencies: graph.edge_count(),
        }
    }
}

fn hops(graph: &Graph, path: &[oxcruise_core::CycleStep]) -> Vec<CycleHop> {
    path.iter()
        .map(|s| CycleHop {
            module: graph.module(s.module).path.clone(),
            kinds: s.edge.map_or(DepKinds::empty(), |e| graph.edge(e).kinds),
        })
        .collect()
}

#[cfg(test)]
mod names_tests {
    use super::NamesOut;

    #[test]
    fn names_are_a_star_or_a_list_in_json() {
        assert_eq!(serde_json::to_string(&NamesOut::Any).unwrap(), r#""*""#);
        let some = NamesOut::Some(vec!["a".into(), "E.A".into()]);
        assert_eq!(serde_json::to_string(&some).unwrap(), r#"["a","E.A"]"#);
        for names in [NamesOut::Any, some, NamesOut::Some(vec![])] {
            let json = serde_json::to_string(&names).unwrap();
            assert_eq!(serde_json::from_str::<NamesOut>(&json).unwrap(), names);
        }
        // only the star means anything
        assert!(serde_json::from_str::<NamesOut>(r#""all""#).is_err());
    }
}

#[cfg(test)]
mod build_tests {
    use oxcruise_core::{Edge, Module, ModuleSystem, UsedNames};

    use super::*;

    fn edge(from: u32, to: u32) -> Edge {
        Edge {
            from: ModuleId(from),
            to: ModuleId(to),
            specifier: "./x".into(),
            kinds: DepKinds::IMPORT,
            module_system: ModuleSystem::Esm,
            loc: None,
            suppressed: vec![],
            used: UsedNames::All,
        }
    }

    fn built(violations: &[Violation]) -> CruiseResult {
        // modules are ordered by path: a.ts, b.ts, missing
        let modules = vec![
            Module::new("a.ts", ModuleKind::Local),
            Module::new("b.ts", ModuleKind::Local),
            Module::new("missing", ModuleKind::Unresolved),
        ];
        let graph = Graph::build(modules, vec![edge(0, 0), edge(0, 1), edge(0, 2)]);
        CruiseResult::build(
            &graph,
            &[],
            PathBuf::new(),
            violations,
            Totals::of(violations, 0),
            vec![],
            None,
        )
    }

    #[test]
    fn a_module_is_not_its_own_dependent() {
        let r = built(&[]);
        let a = r.modules.iter().find(|m| m.path == "a.ts").unwrap();
        let b = r.modules.iter().find(|m| m.path == "b.ts").unwrap();
        assert!(a.dependents.is_empty(), "{:?}", a.dependents);
        assert_eq!(b.dependents, ["a.ts"]);
    }

    #[test]
    fn total_modules_counts_what_modules_lists() {
        let r = built(&[]);
        assert_eq!(r.modules.len(), 2);
        assert_eq!(r.summary.total_modules, 2);
        assert_eq!(r.summary.total_dependencies, 3);
    }

    #[test]
    fn exports_and_files_have_their_own_kind() {
        let mut export = Violation::module("r", ViolationLevel::Warn, ModuleId(0), "x".into());
        export.subject = Subject::Export(0);
        let mut file = Violation::module("r", ViolationLevel::Warn, ModuleId(0), "y".into());
        file.subject = Subject::File("package.json".into());
        let module = Violation::module("r", ViolationLevel::Warn, ModuleId(1), "z".into());
        let r = built(&[export, file, module]);
        let kinds: Vec<_> = r
            .violations
            .iter()
            .map(|v| (v.kind, v.from.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                (ViolationKind::Export, "a.ts"),
                (ViolationKind::File, "package.json"),
                (ViolationKind::Module, "b.ts"),
            ]
        );
        let json = serde_json::to_value(&r.violations[1]).unwrap();
        assert_eq!(json["kind"], "file");
    }
}
