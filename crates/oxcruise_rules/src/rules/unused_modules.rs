use std::sync::{Arc, OnceLock};

use oxcruise_core::{ModuleId, ModuleKind};
use oxcruise_graph::analyses::{BitSet, Reach};
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::conventions::ConventionFilter;
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// Files that are legitimately not imported: dotfiles, declarations, and tool configuration.
const DEFAULT_IGNORE: &[&str] = &[
    "**/.*",
    "**/*.d.ts",
    "**/*.d.mts",
    "**/*.d.cts",
    "**/*.config.*",
];

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct UnusedModulesConfig {
    /// Globs of entry points, on top of the ones oxcruise finds (`package.json` entry files, the
    /// conventions of the tools you use, `index`, `main` and `cli` files, plugins).
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub entries: Vec<String>,
    /// Globs of dev entry points, such as scripts, Storybook and tool configs. They count as entry
    /// points in a normal run, and `production` mode skips them.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub dev_entries: Vec<String>,
    /// Globs of modules that are never reported, on top of the defaults
    /// (`**/.*`, `**/*.d.ts`, `**/*.d.mts`, `**/*.d.cts`, `**/*.config.*`).
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
    /// Which tool conventions and tool configuration files count as entry points: `true` (all, the
    /// default), `false`, or names.
    pub conventions: ConventionFilter,
    /// Production mode: tests and dev entries are not entry points and are not reported, so a
    /// module that only they use is reported.
    pub production: bool,
    /// Globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub test: Vec<String>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports source modules that no path from an entry point reaches.
    ///
    /// ### Why is this bad?
    ///
    /// A module that nothing leads to is dead code.
    /// Unlike `orphan-modules`, this rule also finds groups of modules that import each other and that nothing else uses.
    ///
    /// ### Entry points
    ///
    /// The rule finds the entry points by itself:
    ///
    /// * the files that `package.json` publishes (`main`, `module`, `browser`, `types`, `bin` and `exports`)
    /// * `index`, `main` and `cli` files
    /// * the files that the tools in `package.json` load by [convention](/reference/rules#conventions) or through [tool configuration files](/reference/rules#tool-configuration-files)
    /// * the entry points of plugins
    /// * the modules that the `entries` and `devEntries` options list
    ///
    /// The rule maps build output back to source files.
    /// It reports nothing when it finds no entry point.
    /// To keep a module and the modules that it imports, mark it with `// oxcruise-ignore-file`.
    ///
    /// ### Options
    ///
    /// * `production`: tests and dev entries are not entry points, and the rule does not report them.
    ///   A module that only tests or dev entries use is then a violation. `oxcruise --production` enables it.
    /// * `test`: globs of test modules. These globs add to `*.test.*`, `*.spec.*` and test directories.
    /// * `entries`: globs of more production entry points.
    /// * `devEntries`: globs of dev entry points, for example scripts, Storybook and tool configuration files.
    ///   They are entry points in a normal run, and `production` mode skips them.
    /// * `ignore`: globs of modules to skip. These globs add to dotfiles, declaration files and `*.config.*`.
    /// * `conventions`: `false`, or a list of names, to use only some tool [conventions](/reference/rules#conventions) and [tool configuration files](/reference/rules#tool-configuration-files).
    ///
    /// ### Example
    ///
    /// ```json
    /// {
    ///   "entries": ["src/index.ts"],
    ///   "devEntries": ["scripts/*.ts"],
    ///   "ignore": ["src/generated/**"]
    /// }
    /// ```
    ///
    /// ### Fix
    ///
    /// This rule has a destructive automatic fix that deletes each unreachable module from disk.
    /// Plain `oxcruise --fix` skips it. Run `oxcruise --fix-dry-run --fix-dangerously` to preview
    /// deletions and `oxcruise --fix-dangerously` to apply them.
    UnusedModules, category = suspicious, version = "0.1.0", config = UnusedModulesConfig
}

#[derive(Debug)]
pub struct UnusedModules {
    entries: Option<Arc<PathPatterns>>,
    dev_entries: Option<Arc<PathPatterns>>,
    ignore: Option<Arc<PathPatterns>>,
    conventions: ConventionFilter,
    production: bool,
    /// Test modules, in production mode.
    test: Option<Arc<PathPatterns>>,
    /// The modules that can be reached, from the first module checked.
    reached: OnceLock<Option<BitSet>>,
    /// Modules excluded in production mode (tests, convention/plugin dev entries, `devEntries`).
    non_prod: OnceLock<BitSet>,
}

impl Default for UnusedModules {
    fn default() -> Self {
        Self::from_configuration(serde_json::Value::Null).expect("default config is valid")
    }
}

impl UnusedModules {
    /// Fresh per-run copy sharing the compiled globs with empty `OnceLock` caches.
    pub(crate) fn fresh(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            dev_entries: self.dev_entries.clone(),
            ignore: self.ignore.clone(),
            conventions: self.conventions.clone(),
            production: self.production,
            test: self.test.clone(),
            reached: OnceLock::new(),
            non_prod: OnceLock::new(),
        }
    }

    fn has_default_non_prod(&self) -> bool {
        self.dev_entries
            .as_deref()
            .is_none_or(PathPatterns::is_empty)
            && self.test.as_deref().is_none_or(PathPatterns::is_empty)
            && self.conventions == ConventionFilter::default()
    }

    fn non_prod<'a>(&'a self, cx: &RuleCtx<'a>) -> &'a BitSet {
        if self.has_default_non_prod() {
            return cx
                .analyses()
                .default_prod_non_prod(cx.graph(), cx.entries());
        }
        self.non_prod.get_or_init(|| {
            let g = cx.graph();
            let none = Captures::default();
            let dev_entries = self.dev_entries.as_deref().filter(|p| !p.is_empty());
            let extra_test = self.test.as_deref().filter(|p| !p.is_empty());
            let mut set = cx.entries_for(&self.conventions).dev_declared.clone();
            if self.test.is_some() {
                set.union_with(cx.analyses().default_test_modules(g));
            }
            if dev_entries.is_some() || extra_test.is_some() {
                for m in g.module_ids() {
                    if set.contains(m.idx()) {
                        continue;
                    }
                    let path = &g.module(m).path;
                    if extra_test.is_some_and(|p| p.is_match(path, &none))
                        || dev_entries.is_some_and(|p| p.is_match(path, &none))
                    {
                        set.insert(m.idx());
                    }
                }
            }
            set
        })
    }

    fn is_plain(&self) -> bool {
        !self.production
            && self.entries.as_deref().is_none_or(PathPatterns::is_empty)
            && self
                .dev_entries
                .as_deref()
                .is_none_or(PathPatterns::is_empty)
            && self.conventions == ConventionFilter::default()
    }

    fn is_plain_prod(&self) -> bool {
        self.production
            && self.entries.as_deref().is_none_or(PathPatterns::is_empty)
            && self.has_default_non_prod()
    }

    fn reached<'a>(&'a self, cx: &RuleCtx<'a>) -> Option<&'a BitSet> {
        if self.is_plain()
            && let Some(shared) = &cx.analyses().usage_reached
        {
            return Some(shared);
        }
        if self.is_plain_prod() {
            if let Some(shared) = cx.analyses().default_prod_reached(cx.graph(), cx.entries()) {
                return Some(shared);
            }
            return self
                .reached
                .get_or_init(|| {
                    cx.warn(
                        "unused-modules: no entry point found (package.json entries, conventions, \
                         `entries`/`devEntries` options); nothing is reported",
                    );
                    None
                })
                .as_ref();
        }
        self.reached
            .get_or_init(|| {
                let g = cx.graph();
                let none = Captures::default();
                let mut starts: Vec<ModuleId> = if self.production {
                    cx.entries_for(&self.conventions)
                        .declared
                        .iter()
                        .map(|m| ModuleId(m as u32))
                        .collect()
                } else {
                    cx.entries_for(&self.conventions)
                        .all_declared()
                        .iter()
                        .map(|m| ModuleId(m as u32))
                        .collect()
                };
                if let Some(extra) = &self.entries
                    && !extra.is_empty()
                {
                    starts.extend(g.module_ids().filter(|&m| {
                        let module = g.module(m);
                        module.kind == ModuleKind::Local && extra.is_match(&module.path, &none)
                    }));
                }
                if !self.production
                    && let Some(extra_dev) = &self.dev_entries
                    && !extra_dev.is_empty()
                {
                    starts.extend(g.module_ids().filter(|&m| {
                        let module = g.module(m);
                        module.kind == ModuleKind::Local && extra_dev.is_match(&module.path, &none)
                    }));
                }
                let non_prod = self.production.then(|| self.non_prod(cx));
                if let Some(non_prod) = non_prod {
                    starts.retain(|&m| !non_prod.contains(m.idx()));
                }
                if starts.is_empty() {
                    cx.warn(
                        "unused-modules: no entry point found (package.json entries, conventions, \
                         `entries`/`devEntries` options); nothing is reported",
                    );
                    return None;
                }
                let mut reach = Reach::new(g.module_count());
                if let Some(non_prod) = non_prod {
                    reach.run_excluding_sources(g, &starts, non_prod);
                } else {
                    reach.run_all(g, &starts);
                }
                Some(reach.reached)
            })
            .as_ref()
    }
}

impl Rule for UnusedModules {
    const HOOKS: Hooks = Hooks::MODULE;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: UnusedModulesConfig = parse_options(Self::NAME, value)?;
        let wrap = |e: String| format!("invalid options for `{}`: {e}", Self::NAME);
        crate::conventions::validate_filter(&c.conventions).map_err(wrap)?;
        let ignore: Vec<String> = DEFAULT_IGNORE
            .iter()
            .map(std::string::ToString::to_string)
            .chain(c.ignore)
            .collect();
        Ok(Self {
            entries: Some(Arc::new(
                PathPatterns::new(&c.entries, Role::Referencing).map_err(wrap)?,
            )),
            dev_entries: Some(Arc::new(
                PathPatterns::new(&c.dev_entries, Role::Referencing).map_err(wrap)?,
            )),
            ignore: Some(Arc::new(
                PathPatterns::new(&ignore, Role::Referencing).map_err(wrap)?,
            )),
            conventions: c.conventions,
            production: c.production,
            test: {
                let compiled = PathPatterns::new(&c.test, Role::Referencing).map_err(wrap)?;
                c.production.then(|| Arc::new(compiled))
            },
            reached: OnceLock::new(),
            non_prod: OnceLock::new(),
        })
    }

    fn has_production_option() -> bool {
        true
    }

    fn fix_kind() -> Option<oxcruise_core::FixKind> {
        Some(oxcruise_core::FixKind::Dangerous)
    }

    fn requirements(&self) -> Analyses {
        let mut req = Analyses::ENTRIES | Analyses::MANIFESTS;
        if self.conventions.is_enabled() {
            req |= Analyses::TOOL_CONFIGS | Analyses::TOOL_CONFIG_ENTRIES;
        }
        req
    }

    fn conventions(&self) -> ConventionFilter {
        self.conventions.clone()
    }

    fn prepare(&self, cx: &RuleCtx<'_>) {
        if self.production {
            let _ = self.non_prod(cx);
        }
        let _ = self.reached(cx);
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let module = cx.module(m);
        if module.kind != ModuleKind::Local || module.not_followed {
            return;
        }
        let Some(reached) = self.reached(cx) else {
            return;
        };
        if reached.contains(m.idx())
            || (self.production && self.non_prod(cx).contains(m.idx()))
            || is_declaration_of_reached(cx.graph(), &module.path, reached)
        {
            return;
        }
        if let Some(ignore) = &self.ignore
            && ignore.is_match(&module.path, &Captures::default())
        {
            return;
        }
        if cx.collect_fixes() {
            cx.report_module_fix(
                m,
                "this module cannot be reached from any entry point",
                oxcruise_core::Fix::delete_file(module.path.clone()),
            );
        } else {
            cx.report_module(m, "this module cannot be reached from any entry point");
        }
    }
}

/// Whether `path` is a TypeScript declaration file (`.d.ts`, `.d.mts`, `.d.cts`) sitting beside
/// a reached JavaScript sibling (`.js`/`.jsx`, `.mjs`, `.cjs`).
fn is_declaration_of_reached(g: &oxcruise_core::Graph, path: &str, reached: &BitSet) -> bool {
    let candidates: (&str, &[&str]) = if let Some(stem) = path.strip_suffix(".d.ts") {
        (stem, &[".js", ".jsx"])
    } else if let Some(stem) = path.strip_suffix(".d.mts") {
        (stem, &[".mjs"])
    } else if let Some(stem) = path.strip_suffix(".d.cts") {
        (stem, &[".cjs"])
    } else {
        return false;
    };
    let (stem, exts) = candidates;
    let mut buf = String::with_capacity(stem.len() + 4);
    for ext in exts {
        buf.clear();
        buf.push_str(stem);
        buf.push_str(ext);
        if let Some(id) = g.find(&buf)
            && reached.contains(id.idx())
        {
            return true;
        }
    }
    false
}
