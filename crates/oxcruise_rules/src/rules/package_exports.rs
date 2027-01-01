use std::sync::{Arc, OnceLock};

use oxcruise_core::{DeclaredManifest, EdgeId, Graph, ModuleKind};
use oxcruise_graph::analyses::BitSet;
use oxcruise_macros::declare_rule;
use rustc_hash::FxHashMap;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PackageExportsConfig {
    /// Ignore `import type` and `export type` dependencies (default: `false`).
    pub ignore_type_only: bool,
    /// Globs of importing modules exempt from this rule.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Enforces that cross-package imports within a workspace only target modules exposed by the
    /// target package's `package.json` (`exports`, `main`, `module`, `types`, or `bin`).
    ///
    /// ### Why is this bad?
    ///
    /// Importing internal files of another workspace package via tsconfig path aliases or root
    /// aliases bypasses the package's public API and couples packages to private implementation
    /// details.
    ///
    /// ### Options
    ///
    /// * `ignoreTypeOnly`: ignore `import type` and `export type` dependencies (default: `false`).
    /// * `ignore`: globs of importing modules exempt from this rule.
    PackageExports, category = restriction, version = "0.1.0", config = PackageExportsConfig
}

#[derive(Debug, Default)]
pub struct PackageExports {
    ignore_type_only: bool,
    ignore: Option<Arc<PathPatterns>>,
    /// Per-module bitset of workspace modules that are publicly exposed by their owning package.
    /// `None` if the module's package declares no `entry_files` (unrestricted).
    cache: OnceLock<(BitSet, BitSet)>,
}

impl PackageExports {
    pub(crate) fn fresh(&self) -> Self {
        Self {
            ignore_type_only: self.ignore_type_only,
            ignore: self.ignore.clone(),
            cache: OnceLock::new(),
        }
    }

    fn build_cache(
        &self,
        g: &Graph,
        workspace: &[oxcruise_resolve::WorkspacePackage],
        manifests: &[DeclaredManifest],
    ) -> &(BitSet, BitSet) {
        self.cache.get_or_init(|| {
            let n = g.module_count();
            // `constrained` = package has explicit entry_files; `exposed` = module is exposed.
            let mut constrained = BitSet::new(n);
            let mut exposed = BitSet::new(n);

            // Map package name -> compiled entry patterns for manifests with entry_files.
            let mut by_pkg: FxHashMap<&str, (&DeclaredManifest, Vec<PathPatterns>)> =
                FxHashMap::default();
            for m in manifests {
                if m.entry_files.is_empty() {
                    continue;
                }
                let Some(name) = m.name.as_deref() else {
                    continue;
                };
                let mut globs: Vec<String> = Vec::new();
                for entry in &m.entry_files {
                    let clean = entry.trim_start_matches("./");
                    add_source_candidates(&mut globs, m, clean);
                }
                if let Ok(pat) = PathPatterns::new(&globs, Role::Referencing) {
                    by_pkg.entry(name).or_insert((m, vec![])).1.push(pat);
                }
            }

            let none = Captures::default();
            for (i, module) in g.modules().iter().enumerate() {
                if module.kind != ModuleKind::Local {
                    continue;
                }
                let Some(pkg) = module
                    .package
                    .and_then(|idx| workspace.get(idx as usize))
                    .map(|p| p.name.as_str())
                else {
                    continue;
                };
                let Some((manifest, pats)) = by_pkg.get(pkg) else {
                    continue;
                };
                constrained.insert(i);
                let rel = if manifest.rel_dir.is_empty() {
                    module.path.as_str()
                } else if let Some(rest) = module
                    .path
                    .strip_prefix(&manifest.rel_dir)
                    .and_then(|s| s.strip_prefix('/'))
                {
                    rest
                } else {
                    module.path.as_str()
                };
                if pats.iter().any(|p| p.is_match(rel, &none)) {
                    exposed.insert(i);
                }
            }
            (constrained, exposed)
        })
    }
}

fn add_source_candidates(out: &mut Vec<String>, m: &DeclaredManifest, entry: &str) {
    out.push(entry.to_string());
    // Map compiled output path (e.g. `dist/index.js`) back to source (`src/index.{ts,tsx,js,jsx}`).
    let mapped = if let Some(out_dir) = m.out_dir.as_deref() {
        let out_prefix = format!("{}/", out_dir.trim_matches('/'));
        if let Some(rest) = entry.strip_prefix(&out_prefix) {
            let root = m.root_dir.as_deref().unwrap_or("src").trim_matches('/');
            if root.is_empty() {
                Some(rest.to_string())
            } else {
                Some(format!("{root}/{rest}"))
            }
        } else {
            None
        }
    } else {
        None
    };

    let mut bases = vec![entry.to_string()];
    if let Some(m_path) = mapped {
        out.push(m_path.clone());
        bases.push(m_path);
    }
    for base in bases {
        for ext in [".d.ts", ".d.mts", ".d.cts", ".js", ".mjs", ".cjs"] {
            if let Some(stem) = base.strip_suffix(ext) {
                for src_ext in [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"] {
                    out.push(format!("{stem}{src_ext}"));
                }
                break;
            }
        }
    }
}

impl Rule for PackageExports {
    const HOOKS: Hooks = Hooks::EDGE;

    fn requirements(&self) -> Analyses {
        Analyses::MANIFESTS
    }

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: PackageExportsConfig = parse_options(Self::NAME, value)?;
        Ok(Self {
            ignore_type_only: c.ignore_type_only,
            ignore: (!c.ignore.is_empty())
                .then(|| {
                    PathPatterns::new(&c.ignore, Role::Referencing)
                        .map(Arc::new)
                        .map_err(|e| format!("invalid options for `{}`: {e}", Self::NAME))
                })
                .transpose()?,
            cache: OnceLock::new(),
        })
    }

    fn prepare(&self, cx: &RuleCtx<'_>) {
        let _ = self.build_cache(cx.graph(), cx.shared.workspace, cx.manifests());
    }

    fn check_edge(&self, e: EdgeId, cx: &RuleCtx<'_>) {
        let edge = cx.edge(e);
        if self.ignore_type_only && edge.is_type_only() {
            return;
        }
        let from = cx.module(edge.from);
        let to = cx.module(edge.to);
        if from.kind != ModuleKind::Local || to.kind != ModuleKind::Local {
            return;
        }
        let Some(to_pkg) = cx.package_name(to) else {
            return;
        };
        if from.package == to.package {
            return;
        }
        if self
            .ignore
            .as_ref()
            .is_some_and(|ig| ig.is_match(&from.path, &Captures::default()))
        {
            return;
        }
        let (constrained, exposed) =
            self.build_cache(cx.graph(), cx.shared.workspace, cx.manifests());
        if constrained.contains(edge.to.idx()) && !exposed.contains(edge.to.idx()) {
            cx.report_edge(
                e,
                format!(
                    "deep import into `{to_pkg}`: `{}` is not exposed by package `{to_pkg}`",
                    to.path
                ),
            );
        }
    }
}
