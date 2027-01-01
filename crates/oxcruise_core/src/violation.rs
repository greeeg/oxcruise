use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::{EdgeId, Graph, Loc, ModuleId, ModuleKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViolationLevel {
    Error,
    Warn,
}

impl ViolationLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
        }
    }
}

/// One hop of a cycle or reachability path. `edge` is the edge that leaves
/// `module` towards the next step (`None` on the last step).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleStep {
    pub module: ModuleId,
    pub edge: Option<EdgeId>,
}

/// Whether an automatic fix is safe for `--fix` or requires `--fix-dangerously`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FixKind {
    /// Safe text edit applied by `--fix`.
    #[default]
    Safe,
    /// Destructive repair (such as deleting an unused file); only applied with `--fix-dangerously`.
    Dangerous,
}

/// An automatic repair: replace byte ranges of `file` (relative to the cruise root),
/// or delete `file` when `delete_file` is true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fix {
    pub file: String,
    /// `(start, end, replacement)`
    #[serde(default)]
    pub edits: Vec<(u32, u32, String)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_file: bool,
    #[serde(default)]
    pub kind: FixKind,
}

impl Fix {
    pub fn safe(file: String, edits: Vec<(u32, u32, String)>) -> Self {
        Self {
            file,
            edits,
            delete_file: false,
            kind: FixKind::Safe,
        }
    }

    pub fn delete_file(file: String) -> Self {
        Self {
            file,
            edits: vec![],
            delete_file: true,
            kind: FixKind::Dangerous,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Violation {
    pub rule: String,
    pub level: ViolationLevel,
    pub from: ModuleId,
    pub to: Option<ModuleId>,
    /// Edge the violation is attached to, if any (used for line/col and
    /// suppression comments).
    pub edge: Option<EdgeId>,
    pub message: String,
    pub loc: Option<Loc>,
    /// Cycle or path that explains the violation.
    pub path: Vec<CycleStep>,
    /// What the violation is about, besides `from`.
    #[serde(default)]
    pub subject: Subject,
    /// Structured discriminator for rules that can emit several distinct violations on the same
    /// target (for example enum/namespace member name, package name, folder-structure check kind,
    /// or canonical folder cycle). Used by [`Violation::baseline_key`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Cow<'static, str>>,
    #[serde(default)]
    pub fix: Option<Fix>,
}

/// What a violation is attached to, which decides how comments can suppress it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Subject {
    /// A module, one of its dependencies, or a path through the graph.
    #[default]
    Module,
    /// Export number `n` of `from`'s exports.
    Export(u32),
    /// A file that is not a module (a `package.json`), relative to the root. No comment can
    /// suppress a violation in it.
    File(String),
    /// A file or folder of the file tree that a rule checks, relative to the root. It can be one
    /// that does not exist (a required file). If the path matches a module carrying
    /// `oxcruise-ignore-file`, that comment suppresses it; otherwise no comment can suppress it.
    /// `from` only orders it, and overrides scope it by this path, not by `from`.
    Path(String),
}

impl Violation {
    pub fn module(
        rule: impl Into<String>,
        level: ViolationLevel,
        from: ModuleId,
        message: String,
    ) -> Self {
        Self {
            rule: rule.into(),
            level,
            from,
            to: None,
            edge: None,
            message,
            loc: None,
            path: vec![],
            subject: Subject::Module,
            detail: None,
            fix: None,
        }
    }

    /// A stable, location-independent identifier for baseline matching.
    ///
    /// Deterministic across thread counts and platforms, and independent of line/column
    /// numbers and `node_modules` package versions.
    pub fn baseline_key(&self, graph: &Graph) -> String {
        let mut buf = String::new();
        self.write_baseline_key(graph, &mut buf);
        buf
    }

    /// Write [`Violation::baseline_key`] into `buf` (clearing it first), avoiding per-violation
    /// heap allocations when matching against a baseline map.
    pub fn write_baseline_key(&self, graph: &Graph, buf: &mut String) {
        let _ = self.write_baseline_key_with_legacy(graph, buf);
    }

    /// Like [`Violation::write_baseline_key`], also returning the byte length of the legacy
    /// (pre-discriminator) version 1 key prefix when a `Subject::Module` violation carries a
    /// `:detail` suffix, so existing v1 baselines remain compatible across upgrades.
    pub fn write_baseline_key_with_legacy(&self, graph: &Graph, buf: &mut String) -> Option<usize> {
        buf.clear();
        buf.push_str(&self.rule);
        buf.push(':');
        match &self.subject {
            Subject::Export(i) => {
                let module = graph.module(self.from);
                let sym = self
                    .detail
                    .as_deref()
                    .unwrap_or_else(|| module.exports[*i as usize].name.as_str());
                buf.push_str(&module.path);
                buf.push(':');
                buf.push_str(sym);
                None
            }
            Subject::File(path) | Subject::Path(path) => {
                buf.push_str(path);
                if let Some(d) = &self.detail {
                    buf.push(':');
                    buf.push_str(d);
                }
                None
            }
            Subject::Module => {
                // Canonical folder cycles carry their full identity in `detail` (`folders:a->b->a`)
                // with no single owning module (`to: None`, `edge: Some`).
                if self.to.is_none()
                    && self.edge.is_some()
                    && let Some(d) = &self.detail
                    && d.starts_with("folders:")
                {
                    buf.push_str(d);
                    return None;
                }
                // Module cycle: canonicalize by rotating to the lexicographically smallest module
                // and closing the loop back to the first module (distinguishes self-cycles `a->a`
                // from module-level violations `a`). `ModuleId` is assigned in sorted path order
                // by `Graph::build`, so comparing `ModuleId` compares paths with zero allocations.
                if self.edge.is_some() && !self.path.is_empty() {
                    let start = self
                        .path
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, s)| s.module)
                        .map_or(0, |(i, _)| i);
                    let len = self.path.len();
                    for offset in 0..=len {
                        if offset > 0 {
                            buf.push_str("->");
                        }
                        let step = &self.path[(start + offset) % len];
                        buf.push_str(&graph.module(step.module).path);
                    }
                    if let Some(d) = &self.detail {
                        let legacy_len = buf.len();
                        buf.push(':');
                        buf.push_str(d);
                        return Some(legacy_len);
                    }
                    return None;
                }
                let from = &graph.module(self.from).path;
                buf.push_str(from);
                if let Some(to_id) = self.to {
                    let to = graph.module(to_id);
                    let target = match (to.kind, self.edge) {
                        (ModuleKind::Package, Some(e)) => graph.edge(e).specifier.as_str(),
                        (ModuleKind::Package, None) => strip_node_modules(&to.path),
                        _ => to.path.as_str(),
                    };
                    buf.push_str("->");
                    buf.push_str(target);
                }
                if let Some(d) = &self.detail {
                    let legacy_len = buf.len();
                    buf.push(':');
                    buf.push_str(d);
                    return Some(legacy_len);
                }
                None
            }
        }
    }
}

/// Strip everything up to and including the last `node_modules/` segment so pnpm versioned paths
/// (`node_modules/.pnpm/lodash@4.17.21/node_modules/lodash/lodash.js`) stabilize to `lodash/lodash.js`.
fn strip_node_modules(path: &str) -> &str {
    path.rsplit_once("node_modules/")
        .map_or(path, |(_, rest)| rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DepKinds, Edge, Export, ExportKind, Module, ModuleSystem, UsedNames};

    fn mk_edge(from: u32, to: u32, spec: &str) -> Edge {
        Edge {
            from: ModuleId(from),
            to: ModuleId(to),
            specifier: spec.into(),
            kinds: DepKinds::LOCAL | DepKinds::IMPORT,
            module_system: ModuleSystem::Esm,
            loc: None,
            suppressed: vec![],
            used: UsedNames::All,
        }
    }

    fn mk_export(name: &str) -> Export {
        Export {
            name: name.into(),
            kind: ExportKind::Local,
            is_type: false,
            loc: Loc { line: 1, col: 1 },
            from: None,
            imported: None,
            suppressed: vec![],
            members: vec![],
            used_in_file: false,
            duplicate_of: None,
            fix: None,
            flags: crate::ExportFlags::empty(),
            tags: None,
        }
    }

    #[test]
    fn baseline_key_covers_all_violation_kinds() {
        let mut a = Module::new("src/a.ts", ModuleKind::Local);
        a.exports.push(mk_export("formatDate"));
        a.exports.push(mk_export("Status"));
        a.exports.push(mk_export("bar"));
        let b = Module::new("src/b.ts", ModuleKind::Local);
        let c = Module::new("src/c.ts", ModuleKind::Local);
        let pkg = Module::new(
            "node_modules/.pnpm/lodash@4.17.21/node_modules/lodash/lodash.js",
            ModuleKind::Package,
        );
        let core = Module::new("fs", ModuleKind::Builtin);
        let unresolved = Module::new("./missing", ModuleKind::Unresolved);

        let g = Graph::build(
            vec![a, b, c, pkg, core, unresolved],
            vec![
                mk_edge(0, 1, "./b"),
                mk_edge(1, 2, "./c"),
                mk_edge(2, 0, "./a"),
                mk_edge(0, 3, "lodash"),
                mk_edge(0, 5, "./missing"),
                mk_edge(0, 0, "./a"),
            ],
        );

        let ma = g.find("src/a.ts").unwrap();
        let mb = g.find("src/b.ts").unwrap();
        let mc = g.find("src/c.ts").unwrap();
        let mpkg = g
            .find("node_modules/.pnpm/lodash@4.17.21/node_modules/lodash/lodash.js")
            .unwrap();
        let mcore = g.find("fs").unwrap();
        let munres = g.find("./missing").unwrap();

        let edge_to = |from: ModuleId, to: ModuleId| {
            g.out_edge_ids(from).find(|&e| g.edge(e).to == to).unwrap()
        };

        // 1. Whole-module violation
        let v = Violation::module("unused-modules", ViolationLevel::Error, ma, "unused".into());
        assert_eq!(v.baseline_key(&g), "unused-modules:src/a.ts");

        // 2. Direct local edge
        let e_ab = edge_to(ma, mb);
        let mut v = Violation::module("no-a-to-b", ViolationLevel::Error, ma, "forbidden".into());
        v.to = Some(mb);
        v.edge = Some(e_ab);
        assert_eq!(v.baseline_key(&g), "no-a-to-b:src/a.ts->src/b.ts");

        // 3. Direct package edge (uses specifier, ignores .pnpm versioned path)
        let e_pkg = edge_to(ma, mpkg);
        let mut v = Violation::module(
            "dev-dependencies-in-production",
            ViolationLevel::Error,
            ma,
            "dev dep".into(),
        );
        v.to = Some(mpkg);
        v.edge = Some(e_pkg);
        assert_eq!(
            v.baseline_key(&g),
            "dev-dependencies-in-production:src/a.ts->lodash"
        );

        // 4. Unresolved edge
        let e_unres = edge_to(ma, munres);
        let mut v = Violation::module(
            "unresolved-dependencies",
            ViolationLevel::Error,
            ma,
            "unresolved".into(),
        );
        v.to = Some(munres);
        v.edge = Some(e_unres);
        assert_eq!(
            v.baseline_key(&g),
            "unresolved-dependencies:src/a.ts->./missing"
        );

        // 5. Reachability (local, core, and package with .pnpm path)
        let mut v = Violation::module("no-reach-core", ViolationLevel::Error, ma, "reach".into());
        v.to = Some(mcore);
        v.path = vec![
            CycleStep {
                module: ma,
                edge: Some(e_ab),
            },
            CycleStep {
                module: mcore,
                edge: None,
            },
        ];
        assert_eq!(v.baseline_key(&g), "no-reach-core:src/a.ts->fs");

        let mut v = Violation::module("no-reach-pkg", ViolationLevel::Error, ma, "reach".into());
        v.to = Some(mpkg);
        v.path = vec![
            CycleStep {
                module: ma,
                edge: Some(e_ab),
            },
            CycleStep {
                module: mpkg,
                edge: None,
            },
        ];
        assert_eq!(
            v.baseline_key(&g),
            "no-reach-pkg:src/a.ts->lodash/lodash.js"
        );

        // 6. Module cycle: rotation-invariant
        let e_bc = edge_to(mb, mc);
        let e_ca = edge_to(mc, ma);
        let mk_cycle = |steps: Vec<CycleStep>, from: ModuleId, to: ModuleId, edge: EdgeId| {
            let mut v = Violation::module(
                "circular-dependencies",
                ViolationLevel::Error,
                from,
                "c".into(),
            );
            v.to = Some(to);
            v.edge = Some(edge);
            v.path = steps;
            v
        };
        let cyc1 = mk_cycle(
            vec![
                CycleStep {
                    module: ma,
                    edge: Some(e_ab),
                },
                CycleStep {
                    module: mb,
                    edge: Some(e_bc),
                },
                CycleStep {
                    module: mc,
                    edge: Some(e_ca),
                },
            ],
            ma,
            mb,
            e_ab,
        );
        let cyc2 = mk_cycle(
            vec![
                CycleStep {
                    module: mb,
                    edge: Some(e_bc),
                },
                CycleStep {
                    module: mc,
                    edge: Some(e_ca),
                },
                CycleStep {
                    module: ma,
                    edge: Some(e_ab),
                },
            ],
            mb,
            mc,
            e_bc,
        );
        let cyc3 = mk_cycle(
            vec![
                CycleStep {
                    module: mc,
                    edge: Some(e_ca),
                },
                CycleStep {
                    module: ma,
                    edge: Some(e_ab),
                },
                CycleStep {
                    module: mb,
                    edge: Some(e_bc),
                },
            ],
            mc,
            ma,
            e_ca,
        );
        let expected_cyc = "circular-dependencies:src/a.ts->src/b.ts->src/c.ts->src/a.ts";
        assert_eq!(cyc1.baseline_key(&g), expected_cyc);
        assert_eq!(cyc2.baseline_key(&g), expected_cyc);
        assert_eq!(cyc3.baseline_key(&g), expected_cyc);

        // 7. Self-cycle
        let e_aa = edge_to(ma, ma);
        let self_cyc = mk_cycle(
            vec![CycleStep {
                module: ma,
                edge: Some(e_aa),
            }],
            ma,
            ma,
            e_aa,
        );
        assert_eq!(
            self_cyc.baseline_key(&g),
            "circular-dependencies:src/a.ts->src/a.ts"
        );

        // 8. Folder cycle (via detail)
        let mut v = Violation::module(
            "circular-dependencies",
            ViolationLevel::Error,
            ma,
            "folder cycle".into(),
        );
        v.edge = Some(e_ab);
        v.detail = Some("folders:src/a->src/b->src/a".into());
        assert_eq!(
            v.baseline_key(&g),
            "circular-dependencies:folders:src/a->src/b->src/a"
        );

        // 9. Plain export, enum/namespace member, duplicate export
        let exports = &g.module(ma).exports;
        let idx_format = exports.iter().position(|x| x.name == "formatDate").unwrap() as u32;
        let idx_status = exports.iter().position(|x| x.name == "Status").unwrap() as u32;
        let idx_bar = exports.iter().position(|x| x.name == "bar").unwrap() as u32;

        let mut v = Violation::module("unused-exports", ViolationLevel::Error, ma, "u".into());
        v.subject = Subject::Export(idx_format);
        assert_eq!(v.baseline_key(&g), "unused-exports:src/a.ts:formatDate");

        let mut v = Violation::module("unused-exports", ViolationLevel::Error, ma, "u".into());
        v.subject = Subject::Export(idx_status);
        v.detail = Some("Status.Pending".into());
        assert_eq!(v.baseline_key(&g), "unused-exports:src/a.ts:Status.Pending");

        let mut v = Violation::module("unused-exports", ViolationLevel::Error, ma, "u".into());
        v.subject = Subject::Export(idx_bar);
        v.detail = Some("bar=foo".into());
        assert_eq!(v.baseline_key(&g), "unused-exports:src/a.ts:bar=foo");

        // 10. Subject::File (unused-packages)
        let mut v = Violation::module("unused-packages", ViolationLevel::Error, ma, "u".into());
        v.subject = Subject::File("package.json".into());
        v.detail = Some(Cow::Borrowed("dependencies:lodash"));
        assert_eq!(
            v.baseline_key(&g),
            "unused-packages:package.json:dependencies:lodash"
        );

        // 11. Subject::Path (folder-structure)
        let mut v = Violation::module("folder-structure", ViolationLevel::Error, ma, "u".into());
        v.subject = Subject::Path("src/components/myWidget.tsx".into());
        v.detail = Some(Cow::Borrowed("case"));
        assert_eq!(
            v.baseline_key(&g),
            "folder-structure:src/components/myWidget.tsx:case"
        );

        // 12. Subject::Module with detail discriminator retains module and dependency identity
        let mut v = Violation::module("coupling", ViolationLevel::Error, ma, "fan-out".into());
        v.detail = Some(Cow::Borrowed("max-fan-out"));
        assert_eq!(v.baseline_key(&g), "coupling:src/a.ts:max-fan-out");

        let mut v = Violation::module("visibility", ViolationLevel::Error, ma, "internal".into());
        v.to = Some(mb);
        v.edge = Some(e_ab);
        v.detail = Some(Cow::Borrowed("internal:secret"));
        assert_eq!(
            v.baseline_key(&g),
            "visibility:src/a.ts->src/b.ts:internal:secret"
        );
    }
}
