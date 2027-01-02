use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use oxcruise_config::{Category, Level, OxcruiseConfig, RuleEntry, Settings};
use oxcruise_core::{
    DeclaredManifest, FileTree, Graph, Loc, ModuleId, ModuleKind, Subject, Violation,
    ViolationLevel,
};
use oxcruise_graph::PathMatcher;
use oxcruise_graph::analyses::{BitSet, ExportUsage, Scc};
use oxcruise_resolve::WorkspacePackage;
use rayon::prelude::*;

use crate::conventions::ConventionFilter;
use crate::declarative::{CompiledRule, ForbidSpec};
use crate::entries::{EntryInputs, EntrySet};
use crate::external::{ExternalRuleId, ExternalRuleSpec, ExternalRules, ExternalTarget};
use crate::meta::{Analyses, AnalysisCache, Hooks, RuleCtx, Shared};
use crate::pattern::{Captures, PathPatterns, Role};
use crate::registry::{RuleEnum, builtin_rules};
use crate::rules::LayersInfo;

/// The setting of a rule in `rules`, in its category or in `forbid`.
#[derive(Clone)]
struct Entry {
    level: Level,
    options: serde_json::Value,
    /// Pre-compiled built-in rule for `options`, reused across `wanted()` and `run()`.
    compiled: Option<Arc<RuleEnum>>,
}

/// The setting of a rule in `overrides[].rules`. Without a level, the override keeps the level
/// that the rule has for the module.
#[derive(Clone)]
struct Override {
    level: Option<Level>,
    options: serde_json::Value,
    /// Whether this override explicitly provided options (as opposed to a bare level).
    has_options: bool,
    /// Pre-compiled built-in rule for `options`, reused across `wanted()` and `run()`.
    compiled: Option<Arc<RuleEnum>>,
}

enum Source {
    Builtin,
    Declarative(Arc<ForbidSpec>),
    External(ExternalRuleId),
}

struct Plan {
    name: String,
    source: Source,
    base: Option<Entry>,
    /// `(override index, entry)`; the override's `files` decide which modules it affects.
    overrides: Vec<(usize, Override)>,
}

/// A rule level or option override, typically from `--rule` on the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleOverride {
    Level {
        rule: String,
        level: Level,
    },
    Option {
        rule: String,
        key: String,
        value: serde_json::Value,
    },
}

pub struct Engine {
    plans: Vec<Plan>,
    override_files: Vec<PathMatcher>,
    settings: Settings,
    external: Option<Arc<dyn ExternalRules>>,
    next_external: u32,
    report_unused_disable_directives: Level,
    /// `wanted()`, which parses every rule's options; cleared when they change.
    wanted: OnceLock<Analyses>,
    /// Compiled `settings.devEntries` pattern, built lazily once when visualize requests entries.
    dev_entries_pat: OnceLock<Option<PathPatterns>>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RunTimings {
    pub analyses: std::time::Duration,
    pub rules: std::time::Duration,
    pub plugins: std::time::Duration,
}

#[derive(Debug, Default)]
pub struct RunResult {
    /// Sorted: level, then location.
    pub violations: Vec<Violation>,
    /// Violations silenced by `oxcruise-ignore-*` comments.
    pub suppressed: usize,
    pub warnings: Vec<String>,
    /// Problems that make the result untrustworthy (a plugin crashed). The run must fail.
    pub fatal: Vec<String>,
    /// Which exports are used (entries, conventions and plugins decide what is public), when the
    /// graph carries symbols. Independent of any rule's options.
    pub usage: Option<ExportUsage>,
    /// All-edges strongly connected components, when already computed during the run.
    pub scc_all: Option<Scc>,
    /// Per-module coupling metrics, when `Analyses::METRICS` ran (e.g. `coupling` enabled).
    pub metrics: Option<Vec<oxcruise_graph::analyses::Metrics>>,
    /// Default entry points, populated only when requested (e.g. `--visualize`).
    pub entries: Option<EntrySet>,
    /// Active `layers` rule summary, populated only when requested (e.g. `--visualize`).
    pub layers: Option<LayersInfo>,
    pub timings: RunTimings,
}

/// Optional extra metadata a caller can ask [`Engine`] to return in [`RunResult`].
#[derive(Debug, Clone, Copy)]
pub struct ReportNeeds {
    pub usage: bool,
    pub entries: bool,
    pub layers: bool,
    pub scc_all: bool,
    pub collect_fixes: bool,
}

impl Default for ReportNeeds {
    fn default() -> Self {
        Self {
            usage: false,
            entries: false,
            layers: false,
            scc_all: false,
            collect_fixes: true,
        }
    }
}

impl RunResult {
    pub fn count(&self, s: ViolationLevel) -> usize {
        self.violations.iter().filter(|v| v.level == s).count()
    }
}

fn rank(s: ViolationLevel) -> u8 {
    match s {
        ViolationLevel::Error => 0,
        ViolationLevel::Warn => 1,
    }
}

/// An entry of `rules`: an object without a level means `error`.
fn entry_of(e: &RuleEntry) -> Entry {
    let (level, options) = e.parts();
    Entry {
        level: level.unwrap_or(Level::Error),
        options,
        compiled: None,
    }
}

fn override_of(e: &RuleEntry) -> Override {
    let (level, options) = e.parts();
    let has_options = !options.is_null();
    Override {
        level,
        options,
        has_options,
        compiled: None,
    }
}

fn apply_settings(
    rule: &str,
    options: serde_json::Value,
    settings: &Settings,
) -> serde_json::Value {
    let needs_test = matches!(
        rule,
        "dependencies-on-tests"
            | "dev-dependencies-in-production"
            | "type-only-dependencies"
            | "unused-exports"
            | "unused-modules"
            | "unused-packages"
    );
    let needs_unused = matches!(
        rule,
        "type-only-dependencies" | "unused-exports" | "unused-modules" | "unused-packages"
    );
    let inject_test = needs_test && settings.test.is_some();
    let inject_dev = needs_unused && settings.dev_entries.is_some();
    let inject_conv = needs_unused && settings.conventions.is_some();
    if !inject_test && !inject_dev && !inject_conv {
        return options;
    }
    let mut map = match options {
        serde_json::Value::Object(m) => m,
        serde_json::Value::Null => serde_json::Map::new(),
        other => return other,
    };
    if inject_test
        && !map.contains_key("test")
        && let Some(test) = &settings.test
    {
        map.insert(
            "test".into(),
            serde_json::to_value(test).expect("Paths serialises"),
        );
    }
    if inject_dev
        && !map.contains_key("devEntries")
        && let Some(dev) = &settings.dev_entries
    {
        map.insert(
            "devEntries".into(),
            serde_json::to_value(dev).expect("Paths serialises"),
        );
    }
    if inject_conv
        && !map.contains_key("conventions")
        && let Some(conv) = &settings.conventions
    {
        map.insert(
            "conventions".into(),
            serde_json::to_value(conv).expect("ConventionFilter serialises"),
        );
    }
    if map.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::Object(map)
    }
}

fn compile_builtin(
    rule: &str,
    options: &serde_json::Value,
    settings: &Settings,
) -> Option<Result<RuleEnum, String>> {
    RuleEnum::builtin(rule, apply_settings(rule, options.clone(), settings))
}

impl Engine {
    /// Validate the config and compile every rule. All problems are reported at once.
    pub fn new(
        config: &OxcruiseConfig,
        external: Option<Arc<dyn ExternalRules>>,
    ) -> Result<Self, Vec<String>> {
        let mut errors = vec![];
        let mut plans: Vec<Plan> = vec![];
        let mut next_external = 0u32;
        let settings = config.settings.clone();

        if let Some(conv) = &settings.conventions
            && let Err(e) = crate::conventions::validate_filter(conv)
        {
            errors.push(format!("settings.conventions: {e}"));
        }

        // Built-in rules switched on by their category (default options)...
        let mut levels: BTreeMap<Category, Level> = Category::ALL
            .into_iter()
            .map(|c| (c, c.default_level()))
            .collect();
        levels.extend(config.categories.clone());
        for info in builtin_rules() {
            let level = levels[&info.category];
            if level != Level::Off {
                // Defer compiling if `config.rules` overrides this rule.
                let compiled = if config.rules.contains_key(info.name) {
                    None
                } else {
                    match compile_builtin(info.name, &serde_json::Value::Null, &settings) {
                        Some(Ok(r)) => Some(Arc::new(r)),
                        Some(Err(e)) => {
                            errors.push(e);
                            None
                        }
                        None => None,
                    }
                };
                plans.push(Plan {
                    name: info.name.to_string(),
                    source: Source::Builtin,
                    base: Some(Entry {
                        level,
                        options: serde_json::Value::Null,
                        compiled,
                    }),
                    overrides: vec![],
                });
            }
        }

        // Forbidden dependencies. Register before `rules` so `rules` can adjust a forbid rule's level.
        let builtin_names: Vec<&str> = builtin_rules().into_iter().map(|r| r.name).collect();
        for r in &config.forbid {
            let taken = builtin_names.contains(&r.name.as_str())
                || external.as_ref().is_some_and(|x| x.rule_exists(&r.name))
                || plans
                    .iter()
                    .any(|p| p.name == r.name && !matches!(p.source, Source::Builtin));
            if taken {
                errors.push(format!(
                    "forbid rule `{}`: the name is already used by another rule",
                    r.name
                ));
                continue;
            }
            match ForbidSpec::forbid(r) {
                Ok(c) => plans.push(Plan {
                    name: r.name.clone(),
                    source: Source::Declarative(Arc::new(c)),
                    base: Some(Entry {
                        level: r.level,
                        options: serde_json::Value::Null,
                        compiled: None,
                    }),
                    overrides: vec![],
                }),
                Err(e) => errors.push(e),
            }
        }

        // ... then `rules`, which win over the category (and can adjust a `forbid` rule's level).
        for (name, entry) in &config.rules {
            let mut entry = entry_of(entry);
            if let Some(plan) = plans
                .iter_mut()
                .find(|p| &p.name == name && matches!(p.source, Source::Declarative(_)))
            {
                if !entry.options.is_null() {
                    errors.push(format!("forbid rule `{name}` does not take options"));
                    continue;
                }
                if let Some(base) = &mut plan.base {
                    base.level = entry.level;
                }
                continue;
            }
            let source = match compile_builtin(name, &entry.options, &settings) {
                Some(Ok(rule)) => {
                    entry.compiled = Some(Arc::new(rule));
                    Source::Builtin
                }
                Some(Err(e)) => {
                    errors.push(e);
                    continue;
                }
                None => match &external {
                    Some(x) if x.rule_exists(name) => {
                        next_external += 1;
                        Source::External(ExternalRuleId(next_external - 1))
                    }
                    _ => {
                        errors.push(unknown_rule_message(name));
                        continue;
                    }
                },
            };
            match plans.iter_mut().find(|p| &p.name == name) {
                Some(plan) => plan.base = Some(entry),
                None => plans.push(Plan {
                    name: name.clone(),
                    source,
                    base: Some(entry),
                    overrides: vec![],
                }),
            }
        }

        // Overrides.
        let mut override_files = vec![];
        for (i, o) in config.overrides.iter().enumerate() {
            match PathMatcher::new(&o.files) {
                Ok(m) => override_files.push(m),
                Err(e) => {
                    errors.push(format!("overrides[{i}]: {e}"));
                    override_files.push(PathMatcher::default());
                }
            }
            // Category-level overrides apply to every built-in rule in that category unless
            // overridden by `o.rules` in the same override block.
            for (cat, &level) in &o.categories {
                for info in builtin_rules()
                    .into_iter()
                    .filter(|r| r.category == *cat && !o.rules.contains_key(r.name))
                {
                    let mut entry = Override {
                        level: Some(level),
                        options: serde_json::Value::Null,
                        has_options: false,
                        compiled: None,
                    };
                    match plans.iter_mut().find(|p| p.name == info.name) {
                        Some(plan) => {
                            if plan.base.is_none() && level != Level::Off {
                                match compile_builtin(info.name, &entry.options, &settings) {
                                    Some(Ok(rule)) => entry.compiled = Some(Arc::new(rule)),
                                    Some(Err(e)) => {
                                        errors.push(format!("overrides[{i}]: {e}"));
                                        continue;
                                    }
                                    None => {}
                                }
                            }
                            plan.overrides.push((i, entry));
                        }
                        None if level != Level::Off => {
                            match compile_builtin(info.name, &entry.options, &settings) {
                                Some(Ok(rule)) => {
                                    entry.compiled = Some(Arc::new(rule));
                                    plans.push(Plan {
                                        name: info.name.to_string(),
                                        source: Source::Builtin,
                                        base: None,
                                        overrides: vec![(i, entry)],
                                    });
                                }
                                Some(Err(e)) => errors.push(format!("overrides[{i}]: {e}")),
                                None => {}
                            }
                        }
                        None => {}
                    }
                }
            }
            for (name, entry) in &o.rules {
                let mut entry = override_of(entry);
                match plans.iter_mut().find(|p| &p.name == name) {
                    Some(plan) => {
                        match &plan.source {
                            Source::Builtin => {
                                if entry.has_options || plan.base.is_none() {
                                    match compile_builtin(name, &entry.options, &settings) {
                                        Some(Ok(rule)) => entry.compiled = Some(Arc::new(rule)),
                                        Some(Err(e)) => {
                                            errors.push(format!("overrides[{i}]: {e}"));
                                            continue;
                                        }
                                        None => {}
                                    }
                                }
                            }
                            Source::External(_) => {
                                // Per-file overrides for plugin rules are applied in Rust after
                                // the single batched plugin call.
                            }
                            Source::Declarative(_) => {
                                if !entry.options.is_null() {
                                    errors.push(format!(
                                        "overrides[{i}]: forbid rule `{name}` does not take options"
                                    ));
                                    continue;
                                }
                            }
                        }
                        plan.overrides.push((i, entry));
                    }
                    None => {
                        // Rule only enabled inside this override.
                        match compile_builtin(name, &entry.options, &settings) {
                            Some(Ok(rule)) => {
                                entry.compiled = Some(Arc::new(rule));
                                plans.push(Plan {
                                    name: name.clone(),
                                    source: Source::Builtin,
                                    base: None,
                                    overrides: vec![(i, entry)],
                                });
                            }
                            Some(Err(e)) => errors.push(format!("overrides[{i}]: {e}")),
                            None if external.as_ref().is_some_and(|x| x.rule_exists(name)) => {
                                next_external += 1;
                                plans.push(Plan {
                                    name: name.clone(),
                                    source: Source::External(ExternalRuleId(next_external - 1)),
                                    base: None,
                                    overrides: vec![(i, entry)],
                                });
                            }
                            None => errors
                                .push(format!("overrides[{i}]: {}", unknown_rule_message(name))),
                        }
                    }
                }
            }
        }

        if errors.is_empty() {
            Ok(Self {
                plans,
                override_files,
                settings,
                external,
                next_external,
                report_unused_disable_directives: Level::Off,
                wanted: OnceLock::new(),
                dev_entries_pat: OnceLock::new(),
            })
        } else {
            Err(errors)
        }
    }

    /// Report unused or unknown `oxcruise-ignore-*` directives at `level`.
    pub fn set_report_unused_disable_directives(&mut self, level: Level) {
        self.report_unused_disable_directives = level;
    }

    /// Set option `key` of built-in rule `rule` to `value`, in the rule's configuration and in
    /// every override of it, so a command-line flag wins over the config file. Rules that are
    /// off stay off.
    pub fn set_option(&mut self, rule: &str, key: &str, value: &serde_json::Value) {
        self.wanted = OnceLock::new();
        let patch = |options: &mut serde_json::Value| {
            if options.is_null() {
                *options = serde_json::json!({});
            }
            if let Some(o) = options.as_object_mut() {
                o.insert(key.to_string(), value.clone());
            }
        };
        for plan in self
            .plans
            .iter_mut()
            .filter(|p| p.name == rule && matches!(p.source, Source::Builtin))
        {
            if let Some(e) = &mut plan.base {
                patch(&mut e.options);
                e.compiled = compile_builtin(&plan.name, &e.options, &self.settings)
                    .and_then(Result::ok)
                    .map(Arc::new);
            }
            for (_, e) in &mut plan.overrides {
                if e.has_options || plan.base.is_none() {
                    patch(&mut e.options);
                    e.compiled = compile_builtin(&plan.name, &e.options, &self.settings)
                        .and_then(Result::ok)
                        .map(Arc::new);
                }
            }
        }
    }

    /// Turn on the `production` option of every built-in rule that has one (`--production`).
    pub fn set_production(&mut self) {
        let names: Vec<String> = self
            .plans
            .iter()
            .filter(|p| {
                matches!(p.source, Source::Builtin) && RuleEnum::has_production_option(&p.name)
            })
            .map(|p| p.name.clone())
            .collect();
        for name in names {
            self.set_option(&name, "production", &serde_json::json!(true));
        }
    }

    /// Apply `--production` and `--rule` overrides on top of the loaded config, validating every
    /// modified rule and reporting all errors at once.
    pub fn apply_cli_overrides(
        &mut self,
        production: bool,
        overrides: &[RuleOverride],
    ) -> Result<(), Vec<String>> {
        let mut errors = vec![];

        // 1. Apply level overrides first so order between level and option flags does not matter.
        for ov in overrides {
            let RuleOverride::Level { rule, level } = ov else {
                continue;
            };
            if let Some(plan) = self.plans.iter_mut().find(|p| p.name == *rule) {
                match &mut plan.base {
                    Some(base) => base.level = *level,
                    None => {
                        let compiled = matches!(plan.source, Source::Builtin)
                            .then(|| {
                                compile_builtin(
                                    &plan.name,
                                    &serde_json::Value::Null,
                                    &self.settings,
                                )
                                .and_then(Result::ok)
                                .map(Arc::new)
                            })
                            .flatten();
                        plan.base = Some(Entry {
                            level: *level,
                            options: serde_json::Value::Null,
                            compiled,
                        });
                    }
                }
                for (_, o) in &mut plan.overrides {
                    o.level = Some(*level);
                }
            } else if let Some(Ok(compiled)) =
                compile_builtin(rule, &serde_json::Value::Null, &self.settings)
            {
                self.plans.push(Plan {
                    name: rule.clone(),
                    source: Source::Builtin,
                    base: Some(Entry {
                        level: *level,
                        options: serde_json::Value::Null,
                        compiled: Some(Arc::new(compiled)),
                    }),
                    overrides: vec![],
                });
            } else if self.external.as_ref().is_some_and(|x| x.rule_exists(rule)) {
                let id = ExternalRuleId(self.next_external);
                self.next_external += 1;
                self.plans.push(Plan {
                    name: rule.clone(),
                    source: Source::External(id),
                    base: Some(Entry {
                        level: *level,
                        options: serde_json::Value::Null,
                        compiled: None,
                    }),
                    overrides: vec![],
                });
            } else {
                errors.push(unknown_rule_message(rule));
            }
        }

        // 2. Apply `--production` after level overrides (so newly enabled `unused-*` rules get it)
        //    and before option overrides (so `--rule <rule>:production=false` can override it).
        if production {
            self.set_production();
        }

        // 3. Apply option overrides.
        let patch = |options: &mut serde_json::Value, key: &str, value: &serde_json::Value| {
            if options.is_null() {
                *options = serde_json::json!({});
            }
            if let Some(o) = options.as_object_mut() {
                o.insert(key.to_string(), value.clone());
            }
        };
        let mut dirty_plans: Vec<usize> = vec![];
        let mut inactive_options: BTreeMap<&str, serde_json::Map<String, serde_json::Value>> =
            BTreeMap::new();
        for ov in overrides {
            let RuleOverride::Option { rule, key, value } = ov else {
                continue;
            };
            if let Some(idx) = self.plans.iter().position(|p| p.name == *rule) {
                match &self.plans[idx].source {
                    Source::Builtin => {
                        let plan = &mut self.plans[idx];
                        plan.base
                            .iter_mut()
                            .for_each(|e| patch(&mut e.options, key, value));
                        plan.overrides
                            .iter_mut()
                            .filter(|(_, e)| e.has_options || plan.base.is_none())
                            .for_each(|(_, e)| patch(&mut e.options, key, value));
                        if !dirty_plans.contains(&idx) {
                            dirty_plans.push(idx);
                        }
                    }
                    Source::External(_) => {
                        if let Some(base) = &mut self.plans[idx].base {
                            patch(&mut base.options, key, value);
                        }
                    }
                    Source::Declarative(_) => {
                        errors.push(format!("forbid rule `{rule}` does not take options"));
                    }
                }
            } else {
                inactive_options
                    .entry(rule.as_str())
                    .or_default()
                    .insert(key.clone(), value.clone());
            }
        }
        for (rule, map) in inactive_options {
            match RuleEnum::builtin(rule, serde_json::Value::Object(map)) {
                Some(Ok(_)) => {}
                Some(Err(e)) => errors.push(e),
                None if self.external.as_ref().is_some_and(|x| x.rule_exists(rule)) => {}
                None => errors.push(unknown_rule_message(rule)),
            }
        }

        // 4. Validate and recompile every modified built-in plan (base and all overrides),
        //    deduplicating identical errors so one bad CLI option is not reported once per override.
        for idx in dirty_plans {
            let plan = &mut self.plans[idx];
            let mut seen_errs: Vec<String> = vec![];
            if let Some(base) = &mut plan.base {
                match compile_builtin(&plan.name, &base.options, &self.settings) {
                    Some(Ok(rule)) => base.compiled = Some(Arc::new(rule)),
                    Some(Err(e)) => {
                        seen_errs.push(e.clone());
                        errors.push(e);
                    }
                    None => {}
                }
            }
            for (oi, o) in &mut plan.overrides {
                if !o.has_options && plan.base.is_some() {
                    continue;
                }
                match compile_builtin(&plan.name, &o.options, &self.settings) {
                    Some(Ok(rule)) => o.compiled = Some(Arc::new(rule)),
                    Some(Err(e)) if !seen_errs.contains(&e) => {
                        seen_errs.push(e.clone());
                        errors.push(format!("overrides[{oi}]: {e}"));
                    }
                    Some(Err(_)) | None => {}
                }
            }
        }

        self.wanted = OnceLock::new();

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Whether any rule (or `report_unused_disable_directives`) is enabled at `warn` or `error`.
    pub fn has_active_rules(&self) -> bool {
        if self.report_unused_disable_directives != Level::Off {
            return true;
        }
        let on = |l: Option<Level>| l.is_some_and(|l| l != Level::Off);
        self.plans.iter().any(|plan| {
            on(plan.base.as_ref().map(|b| b.level))
                || plan.overrides.iter().any(|(_, o)| on(o.level))
        })
    }

    /// Whole-graph analyses the enabled rules need, with the options they are configured with.
    fn wanted(&self) -> Analyses {
        *self.wanted.get_or_init(|| self.compute_wanted())
    }

    fn compute_wanted(&self) -> Analyses {
        let mut wanted = Analyses::empty();
        for plan in &self.plans {
            if !matches!(plan.source, Source::Builtin) {
                continue;
            }
            for rule in active_compiled_builtins(plan) {
                wanted |= rule.requirements();
            }
        }
        wanted
    }

    /// Whether `cruise` must extract exports and the names each import uses.
    pub fn wants_symbols(&self) -> bool {
        self.wanted().contains(Analyses::SYMBOLS)
    }

    /// Custom `JSDoc` tag names (without leading `@`) configured in any active `unused-exports` rule.
    pub fn custom_jsdoc_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = vec![];
        for plan in &self.plans {
            if !matches!(plan.source, Source::Builtin) {
                continue;
            }
            for rule in active_compiled_builtins(plan) {
                for t in rule.custom_jsdoc_tags() {
                    if !tags.contains(t) {
                        tags.push(t.clone());
                    }
                }
            }
        }
        tags.sort();
        tags
    }

    /// Whether `cruise` must read the `package.json` of every module.
    pub fn wants_manifests(&self) -> bool {
        self.wanted().intersects(
            Analyses::MANIFESTS
                | Analyses::ENTRIES
                | Analyses::DEP_PEERS
                | Analyses::TOOL_CONFIGS
                | Analyses::TOOL_CONFIG_ENTRIES,
        )
    }

    /// Whether `cruise` must record every file of the project, not only the source files.
    pub fn wants_file_tree(&self) -> bool {
        self.wanted().contains(Analyses::FILE_TREE)
    }

    /// Whether `cruise` must also read installed package metadata (`peers`, `bins`) and
    /// `package.json` `scripts`.
    pub fn wants_peers(&self) -> bool {
        self.wanted().contains(Analyses::DEP_PEERS)
    }

    /// Whether `cruise` must inspect tool configuration files beside each `package.json`.
    pub fn wants_tool_configs(&self) -> bool {
        self.wanted()
            .intersects(Analyses::TOOL_CONFIGS | Analyses::TOOL_CONFIG_ENTRIES)
    }

    /// Whether `cruise` must also inspect entry-only tool sources (such as Vite `index.html`).
    pub fn wants_tool_config_entries(&self) -> bool {
        self.wanted().contains(Analyses::TOOL_CONFIG_ENTRIES)
    }

    /// Check `graph`. `file_tree` is every file of the project, for the rules that ask for it
    /// (`wants_file_tree`). `symbols` says whether the graph was built with exports and the names
    /// each import uses (`cruise` extracted them).
    pub fn run(
        &self,
        graph: &Graph,
        root: &Path,
        workspace: &[WorkspacePackage],
        manifests: &[DeclaredManifest],
        file_tree: Option<&FileTree>,
        symbols: bool,
    ) -> RunResult {
        self.run_for_report(
            graph, root, workspace, manifests, file_tree, symbols, symbols,
        )
    }

    /// Like [`Engine::run`], letting callers omit the shared `ExportUsage` pass when the report
    /// does not need it and no plain `unused-exports` rule will reuse it.
    #[expect(clippy::too_many_arguments)]
    pub fn run_for_report(
        &self,
        graph: &Graph,
        root: &Path,
        workspace: &[WorkspacePackage],
        manifests: &[DeclaredManifest],
        file_tree: Option<&FileTree>,
        symbols: bool,
        need_report_usage: bool,
    ) -> RunResult {
        self.run_with_needs(
            graph,
            root,
            workspace,
            manifests,
            file_tree,
            symbols,
            ReportNeeds {
                usage: need_report_usage,
                entries: false,
                layers: false,
                scc_all: false,
                collect_fixes: true,
            },
        )
    }

    /// Like [`Engine::run_for_report`], additionally returning opt-in visualization metadata
    /// (`entries` and active `layers` summary).
    pub fn run_for_visualize(
        &self,
        graph: &Graph,
        root: &Path,
        workspace: &[WorkspacePackage],
        manifests: &[DeclaredManifest],
        file_tree: Option<&FileTree>,
        symbols: bool,
    ) -> RunResult {
        self.run_with_needs(
            graph,
            root,
            workspace,
            manifests,
            file_tree,
            symbols,
            ReportNeeds {
                usage: symbols,
                entries: true,
                layers: true,
                scc_all: true,
                collect_fixes: true,
            },
        )
    }

    /// Like [`Engine::run`], allowing callers to specify exactly which report metadata and
    /// violation fixes to compute.
    #[expect(clippy::too_many_arguments)]
    pub fn run_with_needs(
        &self,
        graph: &Graph,
        root: &Path,
        workspace: &[WorkspacePackage],
        manifests: &[DeclaredManifest],
        file_tree: Option<&FileTree>,
        symbols: bool,
        needs: ReportNeeds,
    ) -> RunResult {
        let mut warnings = vec![];
        let mut fatal = vec![];
        let mut resolved: Vec<Resolved<'_>> = vec![];
        let mut externals: Vec<ExternalRuleSpec> = vec![];

        // which modules each `overrides[].files` matches, once for all plans
        let override_sets: Vec<BitSet> = if self.plans.iter().any(|p| !p.overrides.is_empty()) {
            self.override_files
                .iter()
                .map(|matcher| {
                    let hits: Vec<u32> = (0..graph.module_count() as u32)
                        .into_par_iter()
                        .filter(|&i| matcher.is_match(&graph.module(ModuleId(i)).path))
                        .collect();
                    let mut set = BitSet::new(graph.module_count());
                    for i in hits {
                        set.insert(i as usize);
                    }
                    set
                })
                .collect()
        } else {
            vec![]
        };

        // what each `forbid` rule saw in this run only, not in earlier runs of the engine
        let runs: Vec<Option<Arc<CompiledRule>>> = self
            .plans
            .iter()
            .map(|p| match &p.source {
                Source::Declarative(spec) => Some(Arc::new(CompiledRule::new(spec))),
                _ => None,
            })
            .collect();

        let mut resolved_runs: Vec<Arc<CompiledRule>> = vec![];
        for (plan, run) in self.plans.iter().zip(&runs) {
            if let Source::External(id) = &plan.source {
                // Collect active plugin rule invocation(s). When overrides only change levels,
                // the plugin rule still runs once and overrides are applied per violation in Rust.
                let base_level = plan.base.as_ref().map_or(Level::Off, |b| b.level);
                let any_active = base_level != Level::Off
                    || plan
                        .overrides
                        .iter()
                        .any(|(_, o)| o.level.is_some_and(|l| l != Level::Off));
                if any_active {
                    let level = base_level
                        .to_violation_level()
                        .or_else(|| {
                            plan.overrides
                                .iter()
                                .find_map(|(_, o)| o.level.and_then(Level::to_violation_level))
                        })
                        .unwrap_or(ViolationLevel::Error);
                    let options = plan
                        .base
                        .as_ref()
                        .map(|b| b.options.clone())
                        .or_else(|| {
                            plan.overrides
                                .iter()
                                .find(|(_, o)| o.has_options)
                                .map(|(_, o)| o.options.clone())
                        })
                        .unwrap_or(serde_json::Value::Null);
                    externals.push(ExternalRuleSpec {
                        id: *id,
                        name: plan.name.clone(),
                        level,
                        options,
                    });
                }
                continue;
            }
            let before = resolved.len();
            self.resolve_plan(plan, run.as_ref(), graph, &override_sets, &mut resolved);
            if resolved.len() > before
                && let Some(c) = run
            {
                resolved_runs.push(c.clone());
            }
        }

        let mut wanted = resolved
            .iter()
            .fold(Analyses::empty(), |a, r| a | r.rule.requirements());
        if !externals.is_empty() {
            // the graph handed to plugins carries both
            wanted |= Analyses::CYCLES | Analyses::DEPENDENTS;
        }
        if needs.scc_all {
            wanted |= Analyses::CYCLES;
        }
        // what each rule that needs entry points takes as one, and what plugins add
        let conventions: Vec<ConventionFilter> = resolved
            .iter()
            .filter(|r| r.rule.requirements().contains(Analyses::ENTRIES))
            .map(|r| r.rule.conventions())
            .collect();
        let plugin_entries = self.external.as_ref().map_or(vec![], |x| x.entries());
        let plugin_dev_entries = self.external.as_ref().map_or(vec![], |x| x.dev_entries());
        let need_usage =
            symbols && (needs.usage || resolved.iter().any(|r| r.rule.is_plain_unused_exports()));
        let need_prod_usage = symbols
            && resolved
                .iter()
                .any(|r| r.rule.is_plain_prod_unused_exports());
        let t_analyses = std::time::Instant::now();
        let mut analyses = AnalysisCache::compute(
            graph,
            wanted,
            &EntryInputs {
                manifests,
                conventions: &conventions,
                plugin_entries: &plugin_entries,
                plugin_dev_entries: &plugin_dev_entries,
            },
            need_usage,
            need_prod_usage,
            needs.entries,
        );
        let analyses_elapsed = t_analyses.elapsed();
        let shared = Shared {
            graph,
            root,
            workspace,
            manifests,
            file_tree,
            analyses: &analyses,
            collect_fixes: needs.collect_fixes,
            warnings: Mutex::default(),
        };

        let t_rules = std::time::Instant::now();
        resolved.par_iter().for_each(|r| {
            let cx = RuleCtx::new(&shared, &r.name, r.level);
            r.rule.prepare(&cx);
        });
        let rule_outputs: Vec<(Vec<Violation>, bool)> =
            resolved.par_iter().map(|r| run_rule(r, &shared)).collect();
        let all_cycles_pre_deduped =
            rule_outputs.len() == 1 && externals.is_empty() && rule_outputs[0].1;
        let mut iter = rule_outputs.into_iter();
        let mut violations: Vec<Violation> = match (iter.next(), iter.next()) {
            (Some((v, _)), None) => v,
            (Some((mut v, _)), Some((v2, _))) => {
                v.extend(v2);
                for (more, _) in iter {
                    v.extend(more);
                }
                v
            }
            _ => vec![],
        };
        let rules_elapsed = t_rules.elapsed();

        let mut notes = shared.warnings.into_inner().expect("poisoned");
        notes.sort();
        notes.dedup();
        warnings.extend(notes);
        let usage = analyses.usage.take();

        // Merge `settings.devEntries` into `default_entries` after built-in rules finish (so rules
        // with per-rule `devEntries` overrides keep their own set) and before JS plugins run (so
        // both plugins and `cruise()` see `isDevEntry` consistently).
        if let Some(entry_set) = analyses.default_entries.as_mut() {
            let dev_pat = self.dev_entries_pat.get_or_init(|| {
                self.settings
                    .dev_entries
                    .as_ref()
                    .and_then(|p| PathPatterns::new(&p.to_vec(), Role::Referencing).ok())
            });
            if let Some(pat) = dev_pat.as_ref() {
                let none = Captures::default();
                for m in graph.module_ids() {
                    let module = graph.module(m);
                    if module.kind == ModuleKind::Local && pat.is_match(&module.path, &none) {
                        entry_set.dev_declared.insert(m.idx());
                    }
                }
            }
        }

        let t_plugins = std::time::Instant::now();
        if !externals.is_empty() {
            match &self.external {
                Some(x) => match x.run(graph, workspace, &externals, usage.as_ref(), &analyses) {
                    Ok(found) => {
                        warnings.extend(x.take_warnings());
                        let specs: BTreeMap<ExternalRuleId, &ExternalRuleSpec> =
                            externals.iter().map(|s| (s.id, s)).collect();
                        let plans_by_ext: BTreeMap<ExternalRuleId, &Plan> = self
                            .plans
                            .iter()
                            .filter_map(|p| match p.source {
                                Source::External(id) => Some((id, p)),
                                _ => None,
                            })
                            .collect();
                        for f in found {
                            let spec = specs[&f.rule];
                            let plan = plans_by_ext.get(&f.rule).copied();
                            // Resolve effective level per-module/per-path if overrides exist.
                            let eff_level = match plan.filter(|p| !p.overrides.is_empty()) {
                                Some(p) => {
                                    let base_level =
                                        p.base.as_ref().map_or(Level::Off, |b| b.level);
                                    let (_, lvl) = match &f.target {
                                        ExternalTarget::Module(m)
                                        | ExternalTarget::Export(m, _) => {
                                            self.effective(p, base_level, |oi| {
                                                override_sets[oi].contains(m.idx())
                                            })
                                        }
                                        ExternalTarget::Edge(e) => {
                                            let m = graph.edge(*e).from;
                                            self.effective(p, base_level, |oi| {
                                                override_sets[oi].contains(m.idx())
                                            })
                                        }
                                        ExternalTarget::File(path) | ExternalTarget::Path(path) => {
                                            self.effective(p, base_level, |oi| {
                                                self.override_files[oi].is_match(path)
                                            })
                                        }
                                    };
                                    let Some(sev) = lvl.to_violation_level() else {
                                        continue;
                                    };
                                    sev
                                }
                                None => spec.level,
                            };
                            let mut v = match f.target {
                                ExternalTarget::Module(m) => {
                                    Violation::module(&spec.name, eff_level, m, f.message)
                                }
                                ExternalTarget::Export(m, i) => {
                                    let mut v =
                                        Violation::module(&spec.name, eff_level, m, f.message);
                                    let l = graph.module(m).exports[i as usize].loc;
                                    v.loc = f.loc.or((l.line != 0).then_some(l));
                                    v.subject = Subject::Export(i);
                                    v
                                }
                                ExternalTarget::Edge(e) => {
                                    let edge = graph.edge(e);
                                    Violation {
                                        rule: spec.name.clone(),
                                        level: eff_level,
                                        from: edge.from,
                                        to: Some(edge.to),
                                        edge: Some(e),
                                        message: f.message,
                                        loc: f.loc.or(edge.loc),
                                        path: vec![],
                                        subject: Subject::Module,
                                        detail: None,
                                        fix: None,
                                    }
                                }
                                ExternalTarget::File(path) => Violation {
                                    rule: spec.name.clone(),
                                    level: eff_level,
                                    from: ModuleId(0),
                                    to: None,
                                    edge: None,
                                    message: f.message,
                                    loc: f.loc,
                                    path: vec![],
                                    subject: Subject::File(path),
                                    detail: None,
                                    fix: None,
                                },
                                ExternalTarget::Path(path) => Violation {
                                    rule: spec.name.clone(),
                                    level: eff_level,
                                    from: ModuleId(0),
                                    to: None,
                                    edge: None,
                                    message: f.message,
                                    loc: f.loc,
                                    path: vec![],
                                    subject: Subject::Path(path),
                                    detail: None,
                                    fix: None,
                                },
                            };
                            if v.loc.is_none() {
                                v.loc = f.loc;
                            }
                            if !f.path.is_empty() {
                                v.path = f.path;
                            }
                            v.detail = f.detail.map(std::borrow::Cow::Owned);
                            v.fix = f.fix;
                            v.rule = spec.name.clone();
                            violations.push(v);
                        }
                    }
                    Err(e) => fatal.push(format!("plugin rules failed: {e}")),
                },
                None => warnings
                    .push("plugin rules are configured but no plugin host is available".into()),
            }
        }

        let plugins_elapsed = t_plugins.elapsed();
        let scc_all = analyses.scc_all.take();
        let metrics = analyses.metrics.take();
        let entries = if needs.entries || analyses.default_entries.is_some() {
            analyses.default_entries.take()
        } else {
            None
        };
        let layers = if needs.layers {
            resolved
                .iter()
                .filter_map(|r| match r.rule.as_ref() {
                    RuleEnum::Layers(l) => Some((r.modules.is_none(), l)),
                    _ => None,
                })
                .max_by_key(|(is_base, _)| *is_base)
                .and_then(|(_, l)| l.summary(graph))
        } else {
            None
        };
        // Suppressions, then one violation per cycle, then ordering.
        let mut suppressed = 0;
        let mut used_directives = self
            .report_unused_disable_directives
            .to_violation_level()
            .map(|_| UsedDirectives::default());
        if all_cycles_pre_deduped && used_directives.is_none() {
            // Single rule already deduplicated and verified zero suppressions on every emitted cycle.
        } else if violations.iter().any(is_cycle_violation) {
            if violations.iter().all(is_cycle_violation) {
                let (cycles, suppressed_cycles) =
                    dedupe_cycles(graph, violations, used_directives.as_mut());
                suppressed += suppressed_cycles;
                violations = cycles;
            } else {
                let (cycle_violations, mut non_cycles): (Vec<_>, Vec<_>) =
                    violations.into_iter().partition(is_cycle_violation);
                non_cycles.retain(|v| {
                    let hidden = is_suppressed(graph, v, used_directives.as_mut());
                    suppressed += usize::from(hidden);
                    !hidden
                });
                let (cycles, suppressed_cycles) =
                    dedupe_cycles(graph, cycle_violations, used_directives.as_mut());
                suppressed += suppressed_cycles;
                non_cycles.extend(cycles);
                violations = non_cycles;
            }
        } else {
            violations.retain(|v| {
                let hidden = is_suppressed(graph, v, used_directives.as_mut());
                suppressed += usize::from(hidden);
                !hidden
            });
        }
        if let (Some(level), Some(used)) = (
            self.report_unused_disable_directives.to_violation_level(),
            used_directives.as_ref(),
        ) {
            self.collect_unused_directives(graph, level, used, &mut violations);
        }
        // module ids follow path order (see `Graph::build`), so comparing ids compares paths
        if violations.len() >= 1024 {
            violations.par_sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        } else {
            violations.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        }

        for run in &resolved_runs {
            warnings.extend(run.dead_reasons(graph));
        }
        RunResult {
            violations,
            suppressed,
            warnings,
            fatal,
            usage,
            scc_all,
            metrics,
            entries,
            layers,
            timings: RunTimings {
                analyses: analyses_elapsed,
                rules: rules_elapsed,
                plugins: plugins_elapsed,
            },
        }
    }

    /// Turn a plan into runnable rules: one per distinct effective (level, options),
    /// each limited to the modules it applies to.
    fn resolve_plan<'e>(
        &'e self,
        plan: &'e Plan,
        run: Option<&Arc<CompiledRule>>,
        graph: &Graph,
        override_sets: &[BitSet],
        out: &mut Vec<Resolved<'e>>,
    ) {
        let make = |compiled: Option<&Arc<RuleEnum>>| -> Option<Arc<RuleEnum>> {
            match &plan.source {
                Source::Builtin => compiled.map(RuleEnum::for_run),
                Source::Declarative(_) => run.map(|c| Arc::new(RuleEnum::Declarative(c.clone()))),
                Source::External(_) => None,
            }
        };
        if plan.overrides.is_empty() {
            let Some(base) = &plan.base else { return };
            if let (Some(sev), Some(rule)) = (
                base.level.to_violation_level(),
                make(base.compiled.as_ref()),
            ) {
                out.push(Resolved {
                    name: plan.name.clone(),
                    rule,
                    level: sev,
                    modules: None,
                    paths: None,
                });
            }
            return;
        }

        // Effective setting per module: base, then each matching override in order. The last
        // matching override decides the options, and the last one with a level decides the level.
        // Modules are grouped by (the setting that gave the options, level), not one by one.
        let n = graph.module_count();
        let base_level = plan.base.as_ref().map_or(Level::Off, |b| b.level);
        let mut by_slot: BTreeMap<(usize, ViolationLevel), BitSet> = BTreeMap::new();
        for i in 0..n {
            let (slot, level) =
                self.effective(plan, base_level, |oi| override_sets[oi].contains(i));
            if let Some(level) = level.to_violation_level() {
                by_slot
                    .entry((slot, level))
                    .or_insert_with(|| BitSet::new(n))
                    .insert(i);
            }
        }
        // A rule that checks paths needs a variant for every setting a path can have, also those
        // that no module has: a folder can match an override that no module matches. Check every
        // compiled setting because an empty base (e.g. `folder-structure` with no `folders`) may
        // report empty requirements while an override enables path checks.
        let path_rule = plan
            .base
            .iter()
            .filter_map(|b| b.compiled.as_deref())
            .chain(
                plan.overrides
                    .iter()
                    .filter_map(|(_, o)| o.compiled.as_deref()),
            )
            .any(|r| r.requirements().contains(Analyses::FILE_TREE));
        if path_rule {
            for slot in 0..=plan.overrides.len() {
                let levels: Vec<ViolationLevel> = match slot {
                    0 => base_level.to_violation_level().into_iter().collect(),
                    k => match plan.overrides[k - 1].1.level {
                        Some(l) => l.to_violation_level().into_iter().collect(),
                        // the level so far, which depends on the overrides before it
                        None => vec![ViolationLevel::Error, ViolationLevel::Warn],
                    },
                };
                for level in levels {
                    by_slot
                        .entry((slot, level))
                        .or_insert_with(|| BitSet::new(n));
                }
            }
        }
        // Slots with the same effective setting become one rule.
        type Group<'p> = (
            ViolationLevel,
            Option<&'p Arc<RuleEnum>>,
            BitSet,
            Vec<(usize, ViolationLevel)>,
        );
        let mut groups: BTreeMap<String, Group<'_>> = BTreeMap::new();
        for ((slot, level), set) in by_slot {
            let (options, compiled) = match slot {
                0 => match &plan.base {
                    Some(b) => (&b.options, b.compiled.as_ref()),
                    None => continue,
                },
                k => {
                    let o = &plan.overrides[k - 1].1;
                    (&o.options, o.compiled.as_ref())
                }
            };
            let key = format!("{}|{options}", level.as_str());
            match groups.entry(key) {
                std::collections::btree_map::Entry::Occupied(mut o) => {
                    o.get_mut().2.union_with(&set);
                    o.get_mut().3.push((slot, level));
                }
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert((level, compiled, set, vec![(slot, level)]));
                }
            }
        }
        for (_, (level, compiled, set, slots)) in groups {
            if let Some(rule) = make(compiled) {
                out.push(Resolved {
                    name: plan.name.clone(),
                    rule,
                    level,
                    modules: Some(set),
                    paths: path_rule.then_some(PathScope {
                        engine: self,
                        plan,
                        slots,
                    }),
                });
            }
        }
    }

    /// The setting a module (or path) has: the index of the setting that gives the options
    /// (0 is the base, `k + 1` is override `k`) and the level. `matches` says whether the
    /// `files` of an override match.
    fn effective(
        &self,
        plan: &Plan,
        base_level: Level,
        matches: impl Fn(usize) -> bool,
    ) -> (usize, Level) {
        let (mut slot, mut level) = (0, base_level);
        for (k, (oi, o)) in plan.overrides.iter().enumerate() {
            if matches(*oi) {
                if o.has_options || (slot == 0 && plan.base.is_none()) {
                    slot = k + 1;
                }
                level = o.level.unwrap_or(level);
            }
        }
        (slot, level)
    }
}

/// Which paths a rule that reports paths applies to: those whose effective setting is one of
/// `slots`. The `files` of the overrides match the path itself, not a module.
struct PathScope<'e> {
    engine: &'e Engine,
    plan: &'e Plan,
    slots: Vec<(usize, ViolationLevel)>,
}

impl PathScope<'_> {
    fn contains(&self, path: &str) -> bool {
        let base_level = self.plan.base.as_ref().map_or(Level::Off, |b| b.level);
        let (slot, level) = self.engine.effective(self.plan, base_level, |oi| {
            self.engine.override_files[oi].is_match(path)
        });
        level
            .to_violation_level()
            .is_some_and(|level| self.slots.contains(&(slot, level)))
    }
}

/// Compiled built-in rule instances on `plan` that can supply options for at least one
/// active effective setting, including an `off` base or override whose options can be
/// retained when a later level-only override turns the rule on.
fn active_compiled_builtins(plan: &Plan) -> impl Iterator<Item = &RuleEnum> {
    let on = |l: Option<Level>| l.is_some_and(|l| l != Level::Off);
    let some_on =
        on(plan.base.as_ref().map(|b| b.level)) || plan.overrides.iter().any(|(_, o)| on(o.level));
    let later_level_only_on = move |from: usize| {
        plan.overrides[from..]
            .iter()
            .any(|(_, o)| !o.has_options && on(o.level))
    };
    let base_active = some_on
        && plan
            .base
            .as_ref()
            .is_some_and(|b| b.level != Level::Off || later_level_only_on(0));
    let base = base_active
        .then(|| plan.base.as_ref().and_then(|b| b.compiled.as_deref()))
        .flatten();
    let overrides = plan
        .overrides
        .iter()
        .enumerate()
        .filter(move |(k, (_, o))| {
            some_on && (o.level.is_none_or(|l| l != Level::Off) || later_level_only_on(k + 1))
        })
        .filter_map(|(_, (_, o))| o.compiled.as_deref());
    base.into_iter().chain(overrides)
}

fn nearest_builtin_rule(name: &str) -> Option<&'static str> {
    crate::registry::builtin_rules()
        .into_iter()
        .map(|r| r.name)
        .min_by_key(|r| edit_distance(r, name))
        .filter(|r| edit_distance(r, name) <= 3)
}

fn unknown_rule_message(name: &str) -> String {
    if name.contains('/') {
        format!("unknown rule `{name}`: plugin rules need `jsPlugins` and the npm package")
    } else {
        match nearest_builtin_rule(name) {
            Some(r) => format!("unknown rule `{name}`; did you mean `{r}`?"),
            None => format!("unknown rule `{name}`"),
        }
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur.push((prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost));
        }
        prev = cur;
    }
    prev[b.len()]
}

struct Resolved<'e> {
    name: String,
    rule: Arc<RuleEnum>,
    level: ViolationLevel,
    modules: Option<BitSet>,
    /// Set for a rule that reports paths, when `overrides` change its setting.
    paths: Option<PathScope<'e>>,
}

fn run_rule(r: &Resolved<'_>, shared: &Shared<'_>) -> (Vec<Violation>, bool) {
    let g = shared.graph;
    let in_scope = |m: ModuleId| r.modules.as_ref().is_none_or(|s| s.contains(m.idx()));
    let new_cx = || RuleCtx::new(shared, &r.name, r.level);
    let join = |mut a: Vec<Violation>, mut b: Vec<Violation>| {
        a.append(&mut b);
        a
    };

    let hooks = r.rule.hooks();
    let mut out: Vec<Violation> = vec![];
    if hooks.contains(Hooks::MODULE) {
        out = (0..g.module_count() as u32)
            .into_par_iter()
            .with_min_len(256)
            .map(ModuleId)
            .filter(|&m| in_scope(m))
            .fold(new_cx, |cx, m| {
                r.rule.check_module(m, &cx);
                cx
            })
            .map(RuleCtx::into_violations)
            .reduce(Vec::new, join);
    }

    if hooks.contains(Hooks::EDGE) {
        let edges: Vec<Violation> = (0..g.edge_count() as u32)
            .into_par_iter()
            .with_min_len(256)
            .map(oxcruise_core::EdgeId)
            .filter(|&e| in_scope(g.edge(e).from))
            .fold(new_cx, |cx, e| {
                r.rule.check_edge(e, &cx);
                cx
            })
            .map(RuleCtx::into_violations)
            .reduce(Vec::new, join);
        out.extend(edges);
    }

    let mut cycles_pre_deduped = false;
    if hooks.contains(Hooks::GRAPH) {
        // Whole-graph findings belong to the module they are reported on.
        let cx = new_cx().with_module_scope(r.modules.is_some());
        r.rule.check_graph(&cx);
        let pre_deduped = cx.cycles_pre_deduped.get() && out.is_empty() && r.modules.is_none();
        let graph_viols = cx.into_violations();
        if pre_deduped {
            out = graph_viols;
            cycles_pre_deduped = true;
        } else {
            out.extend(graph_viols.into_iter().filter(|v| match &v.subject {
                // a path belongs to the setting its own path has
                Subject::Path(path) => r.paths.as_ref().is_none_or(|p| p.contains(path)),
                _ => in_scope(v.from),
            }));
        }
    }
    (out, cycles_pre_deduped)
}

fn sort_key(v: &Violation) -> (u8, ModuleId, Option<Loc>, Option<ModuleId>, &str, &str) {
    (
        rank(v.level),
        v.from,
        v.loc,
        v.to,
        v.rule.as_str(),
        v.message.as_str(),
    )
}

/// A violation on an edge that carries the cycle it belongs to.
fn is_cycle_violation(v: &Violation) -> bool {
    v.edge.is_some() && !v.path.is_empty()
}

#[derive(Default)]
struct UsedDirectives {
    file: rustc_hash::FxHashSet<(ModuleId, usize)>,
    edge: rustc_hash::FxHashSet<(oxcruise_core::EdgeId, usize)>,
    export: rustc_hash::FxHashSet<(ModuleId, u32, usize)>,
    member: rustc_hash::FxHashSet<(ModuleId, u32, usize, usize)>,
}

impl Engine {
    fn is_known_rule(&self, name: &str) -> bool {
        if name == "*" {
            return true;
        }
        builtin_rules().iter().any(|r| r.name == name)
            || self.plans.iter().any(|p| p.name == name)
            || self.external.as_ref().is_some_and(|x| x.rule_exists(name))
    }

    fn nearest_rule<'a>(&'a self, name: &str) -> Option<&'a str> {
        let mut best: Option<(&'a str, usize)> =
            nearest_builtin_rule(name).map(|r| (r, edit_distance(r, name)));
        for p in &self.plans {
            let d = edit_distance(&p.name, name);
            if d <= 3 && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((p.name.as_str(), d));
            }
        }
        best.map(|(r, _)| r)
    }

    fn unknown_directive_message(&self, rule: &str, directive: &str) -> String {
        match self.nearest_rule(rule) {
            Some(near) => {
                format!("unknown rule `{rule}` in `{directive}` directive; did you mean `{near}`?")
            }
            None => format!("unknown rule `{rule}` in `{directive}` directive"),
        }
    }

    fn collect_unused_directives(
        &self,
        g: &Graph,
        level: ViolationLevel,
        used: &UsedDirectives,
        out: &mut Vec<Violation>,
    ) {
        let make = |m: ModuleId, loc: Option<Loc>, msg: String, detail: String| Violation {
            rule: "unused-disable-directive".to_string(),
            level,
            from: m,
            to: None,
            edge: None,
            message: msg,
            loc,
            path: vec![],
            subject: Subject::Module,
            detail: Some(std::borrow::Cow::Owned(detail)),
            fix: None,
        };

        for (mi, module) in g.modules().iter().enumerate() {
            let m = ModuleId(mi as u32);
            for (idx, rule) in module.suppressed.iter().enumerate() {
                if !self.is_known_rule(rule) {
                    out.push(make(
                        m,
                        None,
                        self.unknown_directive_message(rule, "oxcruise-ignore-file"),
                        format!("file:{rule}"),
                    ));
                } else if !used.file.contains(&(m, idx)) {
                    let msg = if rule == "*" {
                        "unused `oxcruise-ignore-file` directive".to_string()
                    } else {
                        format!("unused `oxcruise-ignore-file` directive for `{rule}`")
                    };
                    out.push(make(m, None, msg, format!("file:{rule}")));
                }
            }
            for (ei, exp) in module.exports.iter().enumerate() {
                let exp_loc = (exp.loc.line != 0).then_some(exp.loc);
                for (idx, rule) in exp.suppressed.iter().enumerate() {
                    if !self.is_known_rule(rule) {
                        out.push(make(
                            m,
                            exp_loc,
                            self.unknown_directive_message(rule, "oxcruise-ignore"),
                            format!("export:{}:{rule}", exp.name),
                        ));
                    } else if !used.export.contains(&(m, ei as u32, idx)) {
                        let msg = if rule == "*" {
                            "unused `oxcruise-ignore` directive".to_string()
                        } else {
                            format!("unused `oxcruise-ignore` directive for `{rule}`")
                        };
                        out.push(make(m, exp_loc, msg, format!("export:{}:{rule}", exp.name)));
                    }
                }
                for (mem_i, mem) in exp.members.iter().enumerate() {
                    let mem_loc = (mem.loc.line != 0).then_some(mem.loc);
                    for (idx, rule) in mem.suppressed.iter().enumerate() {
                        if !self.is_known_rule(rule) {
                            out.push(make(
                                m,
                                mem_loc,
                                self.unknown_directive_message(rule, "oxcruise-ignore"),
                                format!("member:{}.{}:{rule}", exp.name, mem.name),
                            ));
                        } else if !used.member.contains(&(m, ei as u32, mem_i, idx)) {
                            let msg = if rule == "*" {
                                "unused `oxcruise-ignore` directive".to_string()
                            } else {
                                format!("unused `oxcruise-ignore` directive for `{rule}`")
                            };
                            out.push(make(
                                m,
                                mem_loc,
                                msg,
                                format!("member:{}.{}:{rule}", exp.name, mem.name),
                            ));
                        }
                    }
                }
            }
        }

        for (ei, edge) in g.edges().iter().enumerate() {
            let e = oxcruise_core::EdgeId(ei as u32);
            let to_mod = g.module(edge.to);
            let to_target = if to_mod.kind == ModuleKind::Package {
                edge.specifier.as_str()
            } else {
                to_mod.path.as_str()
            };
            for (idx, rule) in edge.suppressed.iter().enumerate() {
                if !self.is_known_rule(rule) {
                    out.push(make(
                        edge.from,
                        edge.loc,
                        self.unknown_directive_message(rule, "oxcruise-ignore"),
                        format!("edge:{to_target}:{rule}"),
                    ));
                } else if !used.edge.contains(&(e, idx)) {
                    let msg = if rule == "*" {
                        "unused `oxcruise-ignore` directive".to_string()
                    } else {
                        format!("unused `oxcruise-ignore` directive for `{rule}`")
                    };
                    out.push(make(
                        edge.from,
                        edge.loc,
                        msg,
                        format!("edge:{to_target}:{rule}"),
                    ));
                }
            }
        }
    }
}

/// Inline-first canonical rotated module-id sequence for cycle deduplication.
/// Avoids heap allocations for cycles of length <= 8 (the vast majority of shortest cycles).
#[derive(PartialEq, Eq, Hash)]
enum CycleIds {
    Inline { len: u8, buf: [u32; 8] },
    Heap(Vec<u32>),
}

impl CycleIds {
    #[inline]
    fn from_path(path: &[oxcruise_core::CycleStep]) -> Self {
        let len = path.len();
        let mut min_pos = 0usize;
        let mut min_id = u32::MAX;
        for (i, step) in path.iter().enumerate() {
            let id = step.module.0;
            if id < min_id {
                min_id = id;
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
            Self::Inline {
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
            Self::Heap(ids)
        }
    }
}

#[inline]
fn is_cycle_violation_suppressed(
    g: &Graph,
    v: &Violation,
    mut used: Option<&mut UsedDirectives>,
) -> bool {
    let mut sup = is_suppressed(g, v, used.as_deref_mut());
    for step in &v.path {
        if let Some(e) = step.edge {
            let suppressed_list = &g.edge(e).suppressed;
            if !suppressed_list.is_empty() {
                for (idx, r) in suppressed_list.iter().enumerate() {
                    if r == "*" || *r == v.rule {
                        sup = true;
                        if let Some(u) = used.as_deref_mut() {
                            u.edge.insert((e, idx));
                        } else {
                            return true;
                        }
                    }
                }
            }
        }
    }
    sup
}

/// Every edge of a cycle is reported by its own violation, all describing the same cycle.
/// Keep one per distinct cycle (the one starting at the alphabetically first module). A cycle
/// is suppressed when *any* of its edges is: annotate one import to accept the whole cycle.
/// Returns the kept violations and how many cycles were suppressed.
fn dedupe_cycles(
    g: &Graph,
    violations: Vec<Violation>,
    mut used: Option<&mut UsedDirectives>,
) -> (Vec<Violation>, usize) {
    if violations.is_empty() {
        return (vec![], 0);
    }

    type CycleKey = (u32, bool, CycleIds, Option<std::borrow::Cow<'static, str>>);

    // Fast parallel sharded deduplication when there are many cycle violations and we don't need
    // to record per-directive usage in `UsedDirectives`.
    if violations.len() >= 2048 && used.is_none() {
        use std::hash::{Hash as _, Hasher as _};
        const SHARDS: usize = 32;
        const SHARD_MASK: usize = SHARDS - 1;

        // Intern distinct rule names (typically 1: `"circular-dependencies"`).
        let mut rule_names: Vec<String> = Vec::new();
        for v in &violations {
            if !rule_names.iter().any(|r| r == &v.rule) {
                rule_names.push(v.rule.clone());
            }
        }
        let rule_id_of =
            |name: &str| -> u32 { rule_names.iter().position(|r| r == name).unwrap_or(0) as u32 };

        type ShardItem = (CycleKey, bool, Violation);

        // Parallel pass 1: canonicalize each cycle and check suppression into per-thread sharded
        // buckets so the main thread never hashes/canonicalizes all violations sequentially.
        let shard_batches: Vec<Vec<Vec<ShardItem>>> = violations
            .into_par_iter()
            .fold(
                || {
                    (0..SHARDS)
                        .map(|_| Vec::<ShardItem>::new())
                        .collect::<Vec<_>>()
                },
                |mut buckets, v| {
                    let rule_id = rule_id_of(&v.rule);
                    let is_folder = v.to.is_none();
                    let detail = is_folder.then(|| v.detail.clone()).flatten();
                    let ids = CycleIds::from_path(&v.path);
                    let sup = is_cycle_violation_suppressed(g, &v, None);
                    let key: CycleKey = (rule_id, is_folder, ids, detail);
                    let mut h = rustc_hash::FxHasher::default();
                    key.hash(&mut h);
                    let shard = ((h.finish() >> 32) as usize) & SHARD_MASK;
                    buckets[shard].push((key, sup, v));
                    buckets
                },
            )
            .collect();

        // Transpose into `SHARDS` independent shards and deduplicate all shards in parallel.
        let mut by_shard: Vec<Vec<Vec<ShardItem>>> = (0..SHARDS)
            .map(|_| Vec::with_capacity(shard_batches.len()))
            .collect();
        for mut batch in shard_batches {
            for (s, items) in batch.drain(..).enumerate() {
                if !items.is_empty() {
                    by_shard[s].push(items);
                }
            }
        }

        let shard_results: Vec<(Vec<Violation>, usize)> = by_shard
            .into_par_iter()
            .map(|batches| {
                let cap: usize = batches.iter().map(Vec::len).sum();
                let mut map: rustc_hash::FxHashMap<CycleKey, (bool, Violation)> =
                    rustc_hash::FxHashMap::with_capacity_and_hasher(cap / 2, Default::default());
                for batch in batches {
                    for (key, sup, v) in batch {
                        match map.entry(key) {
                            std::collections::hash_map::Entry::Vacant(slot) => {
                                slot.insert((sup, v));
                            }
                            std::collections::hash_map::Entry::Occupied(mut slot) => {
                                let (existing_sup, existing_v) = slot.get_mut();
                                if sup {
                                    *existing_sup = true;
                                } else if !*existing_sup
                                    && (v.from, v.edge) < (existing_v.from, existing_v.edge)
                                {
                                    *existing_v = v;
                                }
                            }
                        }
                    }
                }
                let mut kept = Vec::with_capacity(map.len());
                let mut suppressed = 0usize;
                for (_, (sup, v)) in map {
                    if sup {
                        suppressed += 1;
                    } else {
                        kept.push(v);
                    }
                }
                (kept, suppressed)
            })
            .collect();

        let total_kept: usize = shard_results.iter().map(|(k, _)| k.len()).sum();
        let mut kept = Vec::with_capacity(total_kept);
        let mut suppressed = 0usize;
        for (mut k, s) in shard_results {
            kept.append(&mut k);
            suppressed += s;
        }
        return (kept, suppressed);
    }

    // Sequential path (small counts or when tracking `UsedDirectives`): zero `Vec<Violation>` per
    // group, inline `CycleIds`, interned `rule_id`.
    let mut rule_names: Vec<String> = Vec::new();
    let mut groups: rustc_hash::FxHashMap<CycleKey, (bool, Violation)> =
        rustc_hash::FxHashMap::with_capacity_and_hasher(violations.len(), Default::default());
    for v in violations {
        let rule_id = match rule_names.iter().position(|r| r == &v.rule) {
            Some(i) => i as u32,
            None => {
                let i = rule_names.len() as u32;
                rule_names.push(v.rule.clone());
                i
            }
        };
        let is_folder = v.to.is_none();
        let detail = is_folder.then(|| v.detail.clone()).flatten();
        let ids = CycleIds::from_path(&v.path);
        let sup = is_cycle_violation_suppressed(g, &v, used.as_deref_mut());
        let key = (rule_id, is_folder, ids, detail);
        match groups.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((sup, v));
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let (existing_sup, existing_v) = slot.get_mut();
                if sup {
                    *existing_sup = true;
                } else if !*existing_sup && (v.from, v.edge) < (existing_v.from, existing_v.edge) {
                    *existing_v = v;
                }
            }
        }
    }
    let mut kept = Vec::with_capacity(groups.len());
    let mut suppressed = 0usize;
    for (_, (sup, v)) in groups {
        if sup {
            suppressed += 1;
        } else {
            kept.push(v);
        }
    }
    (kept, suppressed)
}

fn is_suppressed(g: &Graph, v: &Violation, mut used: Option<&mut UsedDirectives>) -> bool {
    let find_match =
        |list: &[String]| -> Option<usize> { list.iter().position(|r| r == "*" || *r == v.rule) };
    match &v.subject {
        Subject::File(_) => return false,
        // only a module has a comment: `oxcruise-ignore-file` in the module that the path names
        Subject::Path(path) => {
            if let Some(m) = g.find(path)
                && let Some(idx) = find_match(&g.module(m).suppressed)
            {
                if let Some(u) = used.as_deref_mut() {
                    u.file.insert((m, idx));
                }
                return true;
            }
            return false;
        }
        _ => {}
    }
    let mut matched = false;
    let module = g.module(v.from);
    if let Some(e) = v.edge
        && let Some(idx) = find_match(&g.edge(e).suppressed)
    {
        if let Some(u) = used.as_deref_mut() {
            u.edge.insert((e, idx));
        }
        matched = true;
    }
    if let Subject::Export(i) = v.subject {
        let exp = &module.exports[i as usize];
        if let Some(idx) = find_match(&exp.suppressed) {
            if let Some(u) = used.as_deref_mut() {
                u.export.insert((v.from, i, idx));
            }
            matched = true;
        }
        if let Some(loc) = v.loc {
            for (mem_i, mem) in exp.members.iter().enumerate() {
                if mem.loc == loc
                    && let Some(idx) = find_match(&mem.suppressed)
                {
                    if let Some(u) = used.as_deref_mut() {
                        u.member.insert((v.from, i, mem_i, idx));
                    }
                    matched = true;
                }
            }
        }
    }
    if let Some(idx) = find_match(&module.suppressed) {
        if let Some(u) = used {
            u.file.insert((v.from, idx));
        }
        matched = true;
    }
    matched
}

#[cfg(test)]
mod directive_suggestion_tests {
    use super::*;
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_core::{Module, ModuleKind};

    #[test]
    fn unknown_rule_in_ignore_directives_suggests_nearest_rule() {
        let cfg = OxcruiseConfig::default();
        let mut engine = Engine::new(&cfg, None).unwrap();
        engine.set_report_unused_disable_directives(oxcruise_config::Level::Error);

        let mut m = Module::new("src/a.ts", ModuleKind::Local);
        m.suppressed.push("orphan-module".to_string());
        let g = Graph::build(vec![m], vec![]);
        let res = engine.run(&g, std::path::Path::new("/"), &[], &[], None, false);
        assert!(
            res.violations.iter().any(|v| v
                .message
                .contains("unknown rule `orphan-module` in `oxcruise-ignore-file` directive; did you mean `orphan-modules`?")),
            "{:?}",
            res.violations
        );
    }
}
