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
pub struct BarrelFilesConfig {
    /// Minimum number of distinct re-exported source modules before a pure re-export module is
    /// flagged as a barrel file (default: `1`, minimum: `1`).
    #[serde(default = "default_min_reexports")]
    #[schemars(range(min = 1))]
    pub min_reexports: usize,
    /// Flag any pure re-export module containing `export * from "..."` even if it re-exports from
    /// a single source (default: `true`).
    #[serde(default = "default_true")]
    pub forbid_star: bool,
    /// Skip package entry points declared in `package.json` (`main`, `module`, `types`, `exports`, `bin`)
    /// (default: `true`).
    #[serde(default = "default_true")]
    pub ignore_entries: bool,
    /// Ignore type-only re-exports (`export type { ... } from "..."`) so pure type barrels are not
    /// reported (default: `false`).
    pub ignore_type_only: bool,
    /// Globs of modules to skip.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
}

impl Default for BarrelFilesConfig {
    fn default() -> Self {
        Self {
            min_reexports: default_min_reexports(),
            forbid_star: true,
            ignore_entries: true,
            ignore_type_only: false,
            ignore: vec![],
        }
    }
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports pure barrel files: modules that define no local exports and only re-export symbols
    /// from other modules.
    ///
    /// ### Why is this bad?
    ///
    /// Barrel files pull entire subtrees into the module graph whenever a consumer imports one
    /// symbol, slowing bundlers, test runners, and tree-shaking, and often introducing accidental
    /// circular dependencies.
    ///
    /// ### Options
    ///
    /// * `minReexports`: minimum number of distinct source modules re-exported before reporting a
    ///   pure re-export module (default: `1`, must be at least `1`).
    /// * `forbidStar`: flag pure re-export modules containing `export *` regardless of
    ///   `minReexports` (default: `true`).
    /// * `ignoreEntries`: skip package entry points declared in `package.json` (`main`, `module`,
    ///   `types`, `exports`, `bin`) so published package entry points stay allowed (default: `true`).
    /// * `ignoreTypeOnly`: skip type-only re-exports (`export type`) so type-only barrels stay allowed (default: `false`).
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
    BarrelFiles, category = restriction, version = "0.9.0", config = BarrelFilesConfig
}

#[derive(Debug)]
pub struct BarrelFiles {
    min_reexports: usize,
    forbid_star: bool,
    ignore_entries: bool,
    ignore_type_only: bool,
    ignore: Option<PathPatterns>,
}

impl Default for BarrelFiles {
    fn default() -> Self {
        Self::from_configuration(serde_json::Value::Null).expect("default config is valid")
    }
}

impl Rule for BarrelFiles {
    const HOOKS: Hooks = Hooks::MODULE;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: BarrelFilesConfig = parse_options(Self::NAME, value)?;
        if c.min_reexports == 0 {
            return Err(format!(
                "invalid options for `{}`: `minReexports` must be at least 1",
                Self::NAME
            ));
        }
        let ignore = if c.ignore.is_empty() {
            None
        } else {
            Some(
                PathPatterns::new(&c.ignore, Role::Referencing)
                    .map_err(|e| format!("invalid options for `{}`: {e}", Self::NAME))?,
            )
        };
        Ok(Self {
            min_reexports: c.min_reexports,
            forbid_star: c.forbid_star,
            ignore_entries: c.ignore_entries,
            ignore_type_only: c.ignore_type_only,
            ignore,
        })
    }

    fn requirements(&self) -> Analyses {
        let mut req = Analyses::SYMBOLS;
        if self.ignore_entries {
            req |= Analyses::MANIFESTS;
        }
        req
    }

    fn prepare(&self, cx: &RuleCtx<'_>) {
        if self.ignore_entries {
            let _ = cx.analyses().package_entries(cx.graph(), cx.manifests());
        }
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let module = cx.module(m);
        if module.kind != ModuleKind::Local || module.not_followed || module.exports.is_empty() {
            return;
        }
        // Fast zero-alloc check: modules with any local export (or no runtime exports when
        // `ignoreTypeOnly` is set) are not pure barrels.
        let mut any_export = false;
        let mut has_star = false;
        let mut first_src: Option<Option<ModuleId>> = None;
        let mut all_same = true;
        for exp in &module.exports {
            if self.ignore_type_only && exp.is_type {
                continue;
            }
            if exp.kind == ExportKind::Local {
                return;
            }
            any_export = true;
            if exp.kind == ExportKind::Star {
                has_star = true;
            }
            match first_src {
                None => first_src = Some(exp.from),
                Some(first) if exp.from != first => all_same = false,
                _ => {}
            }
        }
        if !any_export {
            return;
        }
        if self.ignore_entries
            && cx
                .analyses()
                .package_entries(cx.graph(), cx.manifests())
                .contains(m.idx())
        {
            return;
        }
        if let Some(ignore) = &self.ignore
            && ignore.is_match(&module.path, &Captures::default())
        {
            return;
        }

        if self.forbid_star && has_star {
            cx.report_module(
                m,
                "barrel file uses `export *` re-exports; import directly from source modules",
            );
            return;
        }

        // Count distinct re-exported sources without allocating in the common single-source case.
        let distinct_sources = if all_same {
            1
        } else {
            let mut sources: FxHashSet<Option<ModuleId>> =
                FxHashSet::with_capacity_and_hasher(module.exports.len(), Default::default());
            for exp in &module.exports {
                if self.ignore_type_only && exp.is_type {
                    continue;
                }
                sources.insert(exp.from);
            }
            sources.len()
        };

        if distinct_sources >= self.min_reexports {
            cx.report_module(
                m,
                format!(
                    "barrel file only re-exports from {distinct_sources} module(s); import directly from source modules"
                ),
            );
        }
    }
}
