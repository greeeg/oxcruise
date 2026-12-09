use std::sync::OnceLock;

use oxcruise_core::{ModuleId, ModuleKind};
use oxcruise_graph::analyses::{BitSet, Reach};
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::Deserialize;

use super::is_test_module;
use crate::conventions::ConventionFilter;
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// Files that are legitimately not imported: dotfiles, declarations, and tool configuration.
const DEFAULT_IGNORE: &[&str] = &["**/.*", "**/*.d.ts", "**/*.config.*"];

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct UnusedModulesConfig {
    /// Globs of entry points, on top of the ones oxcruise finds (`package.json` entry files, the
    /// conventions of the tools you use, `index`, `main` and `cli` files, plugins).
    pub entries: Vec<String>,
    /// Globs of dev entry points, such as scripts, Storybook and tool configs. They count as entry
    /// points in a normal run, and `production` mode skips them.
    pub dev_entries: Vec<String>,
    /// Globs of modules that are never reported, on top of the defaults
    /// (`**/.*`, `**/*.d.ts`, `**/*.config.*`).
    pub ignore: Vec<String>,
    /// Which tool conventions count as entry points: `true` (all, the default), `false`, or names.
    pub conventions: ConventionFilter,
    /// Production mode: tests and dev entries are not entry points and are not reported, so a
    /// module that only they use is reported.
    pub production: bool,
    /// Globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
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
    /// * the files that `package.json` publishes (`main`, `module`, `types`, `bin` and `exports`)
    /// * `index`, `main` and `cli` files
    /// * the files that the tools in `package.json` load, such as tests, routes and configuration files of tools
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
    /// * `conventions`: `false`, or a list of names, to use only some tool conventions.
    UnusedModules, category = suspicious, version = "0.1.0", config = UnusedModulesConfig
}

#[derive(Debug, Default)]
pub struct UnusedModules {
    entries: Option<PathPatterns>,
    dev_entries: Option<PathPatterns>,
    ignore: Option<PathPatterns>,
    conventions: ConventionFilter,
    production: bool,
    /// Test modules, in production mode.
    test: Option<PathPatterns>,
    /// The modules that can be reached, from the first module checked.
    reached: OnceLock<Option<BitSet>>,
}

impl UnusedModules {
    fn is_test(&self, path: &str) -> bool {
        self.test.as_ref().is_some_and(|t| is_test_module(path, t))
    }

    fn is_non_prod(&self, m: ModuleId, path: &str, cx: &RuleCtx<'_>) -> bool {
        self.production
            && (self.is_test(path)
                || cx.entries().dev_declared.contains(m.idx())
                || self
                    .dev_entries
                    .as_ref()
                    .is_some_and(|p| p.is_match(path, &Captures::default())))
    }

    fn reached(&self, cx: &RuleCtx<'_>) -> Option<&BitSet> {
        self.reached
            .get_or_init(|| {
                let g = cx.graph();
                let none = Captures::default();
                let mut starts: Vec<ModuleId> = if self.production {
                    cx.entries()
                        .declared
                        .iter()
                        .map(|m| ModuleId(m as u32))
                        .collect()
                } else {
                    cx.entries()
                        .all_declared()
                        .iter()
                        .map(|m| ModuleId(m as u32))
                        .collect()
                };
                if let Some(extra) = &self.entries {
                    starts.extend(g.module_ids().filter(|&m| {
                        let module = g.module(m);
                        module.kind == ModuleKind::Local && extra.is_match(&module.path, &none)
                    }));
                }
                if !self.production
                    && let Some(extra_dev) = &self.dev_entries
                {
                    starts.extend(g.module_ids().filter(|&m| {
                        let module = g.module(m);
                        module.kind == ModuleKind::Local && extra_dev.is_match(&module.path, &none)
                    }));
                }
                if self.production {
                    starts.retain(|&m| !self.is_non_prod(m, &g.module(m).path, cx));
                }
                if starts.is_empty() {
                    cx.warn(
                        "unused-modules: no entry point found (package.json entries, conventions, \
                         `entries` option); nothing is reported",
                    );
                    return None;
                }
                let mut reach = Reach::new(g.module_count());
                if self.production {
                    reach.run(g, &starts, &|e| {
                        !self.is_non_prod(e.from, &g.module(e.from).path, cx)
                    });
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
        c.conventions.validate()?;
        let ignore: Vec<String> = DEFAULT_IGNORE
            .iter()
            .map(|g| g.to_string())
            .chain(c.ignore)
            .collect();
        Ok(Self {
            entries: Some(PathPatterns::new(&c.entries, Role::Referencing)?),
            dev_entries: Some(PathPatterns::new(&c.dev_entries, Role::Referencing)?),
            ignore: Some(PathPatterns::new(&ignore, Role::Referencing)?),
            conventions: c.conventions,
            production: c.production,
            test: c
                .production
                .then(|| PathPatterns::new(&c.test, Role::Referencing))
                .transpose()?,
            reached: OnceLock::new(),
        })
    }

    fn has_production_option() -> bool {
        true
    }

    fn requirements(&self) -> Analyses {
        Analyses::ENTRIES | Analyses::MANIFESTS
    }

    fn conventions(&self) -> ConventionFilter {
        self.conventions.clone()
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let module = cx.module(m);
        if module.kind != ModuleKind::Local || module.not_followed {
            return;
        }
        let Some(reached) = self.reached(cx) else {
            return;
        };
        if reached.contains(m.idx()) || self.is_non_prod(m, &module.path, cx) {
            return;
        }
        if let Some(ignore) = &self.ignore
            && ignore.is_match(&module.path, &Captures::default())
        {
            return;
        }
        cx.report_module(m, "this module cannot be reached from any entry point");
    }
}
