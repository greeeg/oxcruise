use oxcruise_core::{ExportKind, ModuleId, ModuleKind};
use oxcruise_macros::declare_rule;
use rustc_hash::FxHashSet;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

fn default_min_reexports() -> usize {
    1
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct NoBarrelFilesConfig {
    /// Minimum number of distinct re-exported source modules before a pure re-export module is
    /// flagged as a barrel file (default: `1`).
    #[serde(default = "default_min_reexports")]
    pub min_reexports: usize,
    /// Flag any pure re-export module containing `export * from "..."` even if it re-exports from
    /// a single source (default: `true`).
    #[serde(default = "default_true")]
    pub forbid_star: bool,
    /// Skip package entry points declared in `package.json` (`main`, `module`, `exports`, `bin`)
    /// (default: `true`).
    #[serde(default = "default_true")]
    pub ignore_entries: bool,
    /// Globs of modules to skip.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
}

impl Default for NoBarrelFilesConfig {
    fn default() -> Self {
        Self {
            min_reexports: default_min_reexports(),
            forbid_star: true,
            ignore_entries: true,
            ignore: vec![],
        }
    }
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports pure barrel files: modules that define no local exports of their own and only
    /// re-export symbols from other modules (`export { ... } from "..."` or `export * from "..."`).
    ///
    /// ### Why is this bad?
    ///
    /// Barrel files pull entire subtrees into the module graph whenever a consumer imports one
    /// symbol, slowing bundlers, test runners, and tree-shaking, and often introducing accidental
    /// circular dependencies.
    ///
    /// ### Options
    ///
    /// * `minReexports`: minimum number of distinct source modules re-exported before flagging a
    ///   pure re-export module (default: `1`).
    /// * `forbidStar`: flag pure re-export modules containing `export *` regardless of
    ///   `minReexports` (default: `true`).
    /// * `ignoreEntries`: skip entry points declared in `package.json` (`main`, `module`,
    ///   `exports`, `bin`) so published package entry points stay allowed (default: `true`).
    /// * `ignore`: globs of modules to skip.
    ///
    /// ### Example
    ///
    /// ```json
    /// {
    ///   "minReexports": 2,
    ///   "ignoreEntries": true,
    ///   "ignore": ["src/index.ts"]
    /// }
    /// ```
    NoBarrelFiles, category = restriction, version = "0.9.0", config = NoBarrelFilesConfig
}

#[derive(Debug, Default)]
pub struct NoBarrelFiles {
    min_reexports: usize,
    forbid_star: bool,
    ignore_entries: bool,
    ignore: Option<PathPatterns>,
}

impl Rule for NoBarrelFiles {
    const HOOKS: Hooks = Hooks::MODULE;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: NoBarrelFilesConfig = parse_options(Self::NAME, value)?;
        Ok(Self {
            min_reexports: c.min_reexports.max(1),
            forbid_star: c.forbid_star,
            ignore_entries: c.ignore_entries,
            ignore: Some(PathPatterns::new(&c.ignore, Role::Referencing)?),
        })
    }

    fn requirements(&self) -> Analyses {
        let mut req = Analyses::SYMBOLS;
        if self.ignore_entries {
            req |= Analyses::ENTRIES | Analyses::MANIFESTS;
        }
        req
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let module = cx.module(m);
        if module.kind != ModuleKind::Local || module.not_followed || module.exports.is_empty() {
            return;
        }
        if self.ignore_entries && cx.entries().declared.contains(m.idx()) {
            return;
        }
        if let Some(ignore) = &self.ignore
            && ignore.is_match(&module.path, &Captures::default())
        {
            return;
        }

        let mut has_star = false;
        let mut sources: FxHashSet<Option<ModuleId>> = FxHashSet::default();
        for exp in &module.exports {
            match exp.kind {
                ExportKind::Local => return,
                ExportKind::Star => {
                    has_star = true;
                    sources.insert(exp.from);
                }
                ExportKind::Reexport | ExportKind::Namespace => {
                    sources.insert(exp.from);
                }
            }
        }

        if has_star && self.forbid_star {
            cx.report_module(
                m,
                "barrel file uses `export *` re-exports; import directly from source modules",
            );
        } else if sources.len() >= self.min_reexports {
            cx.report_module(
                m,
                format!(
                    "barrel file only re-exports from {} module(s); import directly from source modules",
                    sources.len()
                ),
            );
        }
    }
}
