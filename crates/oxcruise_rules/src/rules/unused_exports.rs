use std::sync::{Arc, OnceLock};

use oxcruise_core::{ExportFlags, ExportKind, MemberKind, ModuleId, ModuleKind};
use oxcruise_graph::analyses::{BitSet, ExportUsage, Use};
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::conventions::ConventionFilter;
use crate::entries;
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// Which member kinds `unused-exports` checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct MemberKinds {
    /// Report unused members of exported enums (default `true`).
    #[serde(rename = "enum")]
    pub r#enum: bool,
    /// Report unused members of exported TypeScript namespaces (default `true`).
    pub namespace: bool,
}

impl Default for MemberKinds {
    fn default() -> Self {
        Self {
            r#enum: true,
            namespace: true,
        }
    }
}

/// Report unused members of exported enums and namespaces: `true` (all, the default), `false`
/// (none), or `{ enum, namespace }` to configure each kind on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(untagged)]
pub enum MemberFilter {
    /// Enable or disable member checks for both enums and namespaces.
    Switch(bool),
    /// Configure enum and namespace member checks on their own.
    Kinds(MemberKinds),
}

impl Default for MemberFilter {
    fn default() -> Self {
        Self::Switch(true)
    }
}

// Not derived: an untagged enum reports "did not match any variant" and loses unknown-field errors.
impl<'de> Deserialize<'de> for MemberFilter {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::Bool(b) => Ok(Self::Switch(b)),
            obj @ serde_json::Value::Object(_) => MemberKinds::deserialize(&obj)
                .map(MemberFilter::Kinds)
                .map_err(D::Error::custom),
            _ => Err(D::Error::custom(
                "expected a boolean or an object with `enum` and `namespace`",
            )),
        }
    }
}

impl MemberFilter {
    pub fn is_any_enabled(&self) -> bool {
        match self {
            Self::Switch(on) => *on,
            Self::Kinds(k) => k.r#enum || k.namespace,
        }
    }

    pub fn checks(&self, kind: MemberKind) -> bool {
        match self {
            Self::Switch(on) => *on,
            Self::Kinds(k) => match kind {
                MemberKind::Enum => k.r#enum,
                MemberKind::Namespace => k.namespace,
            },
        }
    }
}

/// Which duplicate exports of the same binding `unused-exports` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DuplicateExports {
    /// Report every binding that a module exports under more than one name, including `default`
    /// and a named export.
    #[default]
    All,
    /// Report bindings that a module exports under more than one named export. Skip `default`
    /// with one named export.
    Aliases,
    /// Do not report duplicate exports.
    Off,
}

impl DuplicateExports {
    pub fn reports(self, first: &str, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Aliases => first != "default" && name != "default",
            Self::Off => false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct UnusedExportsConfig {
    /// Globs of modules whose exports are public API, on top of the entry points oxcruise finds
    /// (`package.json` entries, conventions, `index`/`main`/`cli` files, plugins).
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub entries: Vec<String>,
    /// Globs of dev entry points, such as scripts, Storybook and tool configs. They count as public
    /// modules in a normal run, and `production` mode skips them.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub dev_entries: Vec<String>,
    /// Also report unused exports of entry points, checking them against their importers only.
    pub include_entry_exports: bool,
    /// Do not report an export that the file itself uses.
    pub ignore_exports_used_in_file: bool,
    /// Report unused types and interfaces too (default `true`).
    pub types: bool,
    /// Report unused members of exported enums and namespaces: `true` (all, the default), `false`
    /// (none), or `{ enum, namespace }` to configure each kind on its own.
    pub members: MemberFilter,
    /// Which duplicate exports of the same binding to report: `"all"` (default), `"aliases"`
    /// (skip `default` with one named export), or `"off"`.
    pub duplicates: DuplicateExports,
    /// Globs of modules that are never reported.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
    /// Which tool conventions and tool configuration files count as entry points: `true` (all, the
    /// default), `false`, or names.
    pub conventions: ConventionFilter,
    /// Production mode: tests and dev entries neither are entry points nor use anything, so an
    /// export used only by them is reported.
    pub production: bool,
    /// Globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub test: Vec<String>,
    /// `JSDoc` tags that mark an export as intentionally retained (built-in `@public`, `@internal`,
    /// `@ignore`, `@alpha`, `@beta`, `@deprecated`, or any custom `@tag-name`).
    /// Defaults to `["@public", "@ignore"]`.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore_tagged: Vec<String>,
}

impl Default for UnusedExportsConfig {
    fn default() -> Self {
        Self {
            entries: vec![],
            dev_entries: vec![],
            include_entry_exports: false,
            ignore_exports_used_in_file: false,
            types: true,
            members: MemberFilter::default(),
            duplicates: DuplicateExports::default(),
            ignore: vec![],
            conventions: ConventionFilter::default(),
            production: false,
            test: vec![],
            ignore_tagged: vec!["@public".into(), "@ignore".into()],
        }
    }
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports exports that no other module imports. The rule also reports:
    ///
    /// * members of enums and namespaces that no code reads
    /// * bindings that a module exports under two names
    ///
    /// ### Why is this bad?
    ///
    /// An unused export is dead code, and it keeps the code that it uses alive.
    /// It also hides the real interface of a module.
    ///
    /// ### How it works
    ///
    /// Each static import and TypeScript `import()` type expression marks the names that it uses.
    /// For example `import { a }`, `ns.a` of a namespace import, `E.X` of an enum, and `import("./a").T`.
    /// A mark travels through `export { a } from` and `export *` to the module that defines the name.
    /// Any other use counts as use of everything.
    /// Examples are a `require`, a dynamic `import()`, and a namespace that code passes around as a value.
    ///
    /// The rule does not report the exports of entry points, because they are public API. The entry points are:
    ///
    /// * the files that `package.json` lists as entry points
    /// * `index`, `main` and `cli` files
    /// * the files that the tools you use load by [convention](/reference/rules#conventions) or through [tool configuration files](/reference/rules#tool-configuration-files)
    /// * the entry points of plugins (`entries` and `devEntries`)
    /// * modules marked with `// oxcruise-ignore-file`
    /// * the modules that the `entries` and `devEntries` options list
    ///
    /// When entry points exist, the rule skips modules that no entry point reaches, and ignores their dependencies.
    /// `unused-modules` reports those unreachable modules.
    /// When no entry point exists, modules that no other module imports count as entry points instead.
    ///
    /// ### Options
    ///
    /// * `production`: leave tests and dev entries out. An export that only tests or dev entries use is then a violation.
    ///   `oxcruise --production` enables it.
    /// * `test`: globs of test modules. These globs add to `*.test.*`, `*.spec.*` and test directories.
    /// * `entries`: globs of more public modules.
    /// * `devEntries`: globs of dev entry points, for example scripts, Storybook and tool configuration files.
    ///   They are public in a normal run, and `production` mode skips them.
    /// * `conventions`: `false`, or a list of names, to use only some tool [conventions](/reference/rules#conventions) and [tool configuration files](/reference/rules#tool-configuration-files).
    /// * `includeEntryExports`: also check the exports of entry points. Known framework exports (for example Next.js `metadata` or Remix `loader`) stay allowed unless `conventions` is `false`.
    /// * `ignoreExportsUsedInFile`: skip an export that its own file uses.
    /// * `ignoreTagged`: JSDoc tags that keep an export alive. Supports built-in `@public`, `@internal`, `@ignore`, `@alpha`, `@beta`, `@deprecated`, and custom `@tag-name` tags. Defaults to `["@public", "@ignore"]`.
    /// * `types`: set to `false` to skip unused types and interfaces.
    /// * `members`: set to `false` to skip unused enum and namespace members, or `{ enum, namespace }` to configure each kind.
    /// * `duplicates`: `"all"` (default) reports all duplicate exports, `"aliases"` skips `default` with one named export, and `"off"` disables duplicate checks.
    ///   Duplicate pairs where both names belong to an active framework convention (for example Next.js `GET` and `HEAD`) stay allowed unless `conventions` is `false`.
    /// * `ignore`: globs of modules to skip.
    ///
    /// To suppress one export, put `// oxcruise-ignore-next-line unused-exports` above it.
    ///
    /// ### Example
    ///
    /// ```json
    /// {
    ///   "entries": ["src/index.ts"],
    ///   "devEntries": ["scripts/*.ts"],
    ///   "members": { "enum": true, "namespace": false },
    ///   "duplicates": "aliases"
    /// }
    /// ```
    ///
    /// ### Fix
    ///
    /// This rule is fixable for top-level exports. `oxcruise --fix` removes the `export` keyword, or removes the name from an export list.
    /// It does not fix unused enum or namespace members, or duplicate exports.
    /// Under `--production --fix`, the rule reports exports used only by tests or dev entries, but it does not fix them.
    /// In `.mdx` files, it fixes re-exports and skips local exports.
    UnusedExports, category = suspicious, version = "0.1.0", config = UnusedExportsConfig
}

#[derive(Debug)]
pub struct UnusedExports {
    config: UnusedExportsConfig,
    ignore_flags: ExportFlags,
    ignore_custom_tags: Arc<[String]>,
    entries: Option<Arc<PathPatterns>>,
    dev_entries: Option<Arc<PathPatterns>>,
    ignore: Option<Arc<PathPatterns>>,
    test: Option<Arc<PathPatterns>>,
    /// Computed by the first module checked when the options change what is used.
    usage: OnceLock<(ExportUsage, Option<BitSet>)>,
    /// Full (non-production) export usage, computed lazily only when `--production --fix` is active
    /// so exports imported by tests/dev entries are reported but never stripped by `--fix`.
    full_usage: OnceLock<Box<ExportUsage>>,
    /// Modules excluded in production mode (tests, convention/plugin dev entries, `devEntries`).
    non_prod: OnceLock<BitSet>,
    /// Active framework conventions that declare `exports`, indexed by manifest id.
    framework_convs: OnceLock<Vec<Vec<&'static crate::conventions::Convention>>>,
}

impl Default for UnusedExports {
    fn default() -> Self {
        Self::from_configuration(serde_json::Value::Null).expect("default config is valid")
    }
}

impl UnusedExports {
    /// Fresh per-run copy sharing the compiled globs with empty `OnceLock` caches.
    pub(crate) fn fresh(&self) -> Self {
        Self {
            config: self.config.clone(),
            ignore_flags: self.ignore_flags,
            ignore_custom_tags: Arc::clone(&self.ignore_custom_tags),
            entries: self.entries.clone(),
            dev_entries: self.dev_entries.clone(),
            ignore: self.ignore.clone(),
            test: self.test.clone(),
            usage: OnceLock::new(),
            full_usage: OnceLock::new(),
            non_prod: OnceLock::new(),
            framework_convs: OnceLock::new(),
        }
    }

    fn framework_convs_by_manifest<'a>(
        &'a self,
        cx: &RuleCtx<'a>,
    ) -> &'a [Vec<&'static crate::conventions::Convention>] {
        self.framework_convs.get_or_init(|| {
            if !self.config.conventions.is_enabled() {
                return vec![];
            }
            let filters = [self.config.conventions.clone()];
            cx.manifests()
                .iter()
                .map(|manifest| {
                    crate::conventions::active(manifest, &filters)
                        .filter(|c| !c.exports.is_empty())
                        .collect()
                })
                .collect()
        })
    }

    pub(crate) fn custom_jsdoc_tags(&self) -> &[String] {
        &self.ignore_custom_tags
    }

    fn has_default_non_prod(&self) -> bool {
        self.dev_entries
            .as_deref()
            .is_none_or(PathPatterns::is_empty)
            && self.test.as_deref().is_none_or(PathPatterns::is_empty)
            && self.config.conventions == ConventionFilter::default()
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
            let mut set = cx
                .entries_for(&self.config.conventions)
                .dev_declared
                .clone();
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

    /// The options that decide who is public and who counts as a user are the defaults: what
    /// is used is then the run's shared answer.
    pub(crate) fn is_plain(&self) -> bool {
        let c = &self.config;
        c.entries.is_empty()
            && c.dev_entries.is_empty()
            && !c.production
            && !c.include_entry_exports
            && c.conventions == ConventionFilter::default()
    }

    fn is_plain_prod_reach(&self) -> bool {
        self.config.production && self.config.entries.is_empty() && self.has_default_non_prod()
    }

    pub(crate) fn is_plain_prod(&self) -> bool {
        self.is_plain_prod_reach() && !self.config.include_entry_exports
    }

    fn usage<'a>(&'a self, cx: &RuleCtx<'a>) -> (&'a ExportUsage, Option<&'a BitSet>) {
        if self.is_plain()
            && let Some(shared) = &cx.analyses().usage
        {
            return (shared, cx.analyses().usage_reached.as_ref());
        }
        if self.is_plain_prod_reach() {
            let g = cx.graph();
            let shared_reached = cx.analyses().default_prod_reached(g, cx.entries());
            if !self.config.include_entry_exports
                && let Some(shared) = cx.analyses().prod_usage()
            {
                return (shared, shared_reached);
            }
            let (usage, _) = self.usage.get_or_init(|| {
                let non_prod = self.non_prod(cx);
                entries::compute_usage_with_reached(
                    g,
                    cx.entries(),
                    None,
                    Some(non_prod),
                    self.config.include_entry_exports,
                    shared_reached,
                )
            });
            return (usage, shared_reached);
        }
        let (usage, reached) = self.usage.get_or_init(|| {
            let g = cx.graph();
            let none = Captures::default();
            let mut extra = BitSet::new(g.module_count());
            let mut has_extra = false;
            if let Some(p) = &self.entries
                && !p.is_empty()
            {
                for m in g.module_ids() {
                    let module = g.module(m);
                    if module.kind == ModuleKind::Local && p.is_match(&module.path, &none) {
                        extra.insert(m.idx());
                        has_extra = true;
                    }
                }
            }
            if !self.config.production
                && let Some(p) = &self.dev_entries
                && !p.is_empty()
            {
                for m in g.module_ids() {
                    let module = g.module(m);
                    if module.kind == ModuleKind::Local && p.is_match(&module.path, &none) {
                        extra.insert(m.idx());
                        has_extra = true;
                    }
                }
            }
            let non_prod = self.config.production.then(|| self.non_prod(cx));
            entries::compute_usage(
                g,
                cx.entries_for(&self.config.conventions),
                has_extra.then_some(&extra),
                non_prod,
                self.config.include_entry_exports,
            )
        });
        (usage, reached.as_ref())
    }

    /// Full (non-production) export usage, used under `--production --fix` to avoid stripping
    /// `export` from symbols still imported by tests or dev entries.
    ///
    /// Includes all `non_prod` modules (dev conventions, default test heuristics, configured
    /// `test` globs, and `dev_entries`) as reachability roots so test-only imports are always
    /// credited even when no test-runner convention claims the test files.
    fn full_usage<'a>(&'a self, cx: &RuleCtx<'a>) -> &'a ExportUsage {
        self.full_usage
            .get_or_init(|| {
                let g = cx.graph();
                let none = Captures::default();
                let mut extra = self.non_prod(cx).clone();
                if let Some(p) = &self.entries
                    && !p.is_empty()
                {
                    for m in g.module_ids() {
                        let module = g.module(m);
                        if module.kind == ModuleKind::Local && p.is_match(&module.path, &none) {
                            extra.insert(m.idx());
                        }
                    }
                }
                let has_extra = extra.any();
                Box::new(
                    entries::compute_usage(
                        g,
                        cx.entries_for(&self.config.conventions),
                        has_extra.then_some(&extra),
                        None,
                        self.config.include_entry_exports,
                    )
                    .0,
                )
            })
            .as_ref()
    }
}

impl Rule for UnusedExports {
    const HOOKS: Hooks = Hooks::MODULE;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let config: UnusedExportsConfig = parse_options(Self::NAME, value)?;
        let wrap = |e: String| format!("invalid options for `{}`: {e}", Self::NAME);
        crate::conventions::validate_filter(&config.conventions).map_err(wrap)?;
        let mut ignore_flags = ExportFlags::empty();
        let mut ignore_custom_tags: Vec<String> = vec![];
        for tag in &config.ignore_tagged {
            let bare = tag.trim_start_matches('@');
            match bare {
                "public" => ignore_flags |= ExportFlags::PUBLIC,
                "internal" => ignore_flags |= ExportFlags::INTERNAL,
                "ignore" => ignore_flags |= ExportFlags::IGNORE,
                "alpha" => ignore_flags |= ExportFlags::ALPHA,
                "beta" => ignore_flags |= ExportFlags::BETA,
                "deprecated" => ignore_flags |= ExportFlags::DEPRECATED,
                other => {
                    let valid = !other.is_empty()
                        && other.as_bytes()[0].is_ascii_alphabetic()
                        && other
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                    if !valid {
                        return Err(format!(
                            "invalid options for `{}`: invalid JSDoc tag `{tag}` in `ignoreTagged` (expected `@tag-name`)",
                            Self::NAME
                        ));
                    }
                    if !ignore_custom_tags.iter().any(|t| t == other) {
                        ignore_custom_tags.push(other.to_string());
                    }
                }
            }
        }
        Ok(Self {
            ignore_flags,
            ignore_custom_tags: ignore_custom_tags.into(),
            entries: Some(Arc::new(
                PathPatterns::new(&config.entries, Role::Referencing).map_err(wrap)?,
            )),
            dev_entries: Some(Arc::new(
                PathPatterns::new(&config.dev_entries, Role::Referencing).map_err(wrap)?,
            )),
            ignore: Some(Arc::new(
                PathPatterns::new(&config.ignore, Role::Referencing).map_err(wrap)?,
            )),
            test: Some(Arc::new(
                PathPatterns::new(&config.test, Role::Referencing).map_err(wrap)?,
            )),
            config,
            usage: OnceLock::new(),
            full_usage: OnceLock::new(),
            non_prod: OnceLock::new(),
            framework_convs: OnceLock::new(),
        })
    }

    fn has_production_option() -> bool {
        true
    }

    fn fix_kind() -> Option<oxcruise_core::FixKind> {
        Some(oxcruise_core::FixKind::Safe)
    }

    fn requirements(&self) -> Analyses {
        let mut req = Analyses::ENTRIES | Analyses::SYMBOLS | Analyses::MANIFESTS;
        if self.config.conventions.is_enabled() {
            req |= Analyses::TOOL_CONFIGS | Analyses::TOOL_CONFIG_ENTRIES;
        }
        req
    }

    fn conventions(&self) -> ConventionFilter {
        self.config.conventions.clone()
    }

    fn prepare(&self, cx: &RuleCtx<'_>) {
        if self.config.production {
            let _ = self.non_prod(cx);
            if cx.collect_fixes() {
                let _ = self.full_usage(cx);
            }
        }
        let _ = self.usage(cx);
        if self.config.conventions.is_enabled()
            && (self.config.include_entry_exports
                || self.config.duplicates != DuplicateExports::Off)
        {
            let _ = self.framework_convs_by_manifest(cx);
        }
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let module = cx.module(m);
        if module.kind != ModuleKind::Local || module.exports.is_empty() {
            return;
        }
        if let Some(ignore) = &self.ignore
            && ignore.is_match(&module.path, &Captures::default())
        {
            return;
        }
        if self.config.production && self.non_prod(cx).contains(m.idx()) {
            return;
        }
        let (usage, reached) = self.usage(cx);
        if let Some(reached) = reached
            && !reached.contains(m.idx())
        {
            return;
        }
        // Only match framework convention globs when needed: `includeEntryExports` checks every
        // module, while duplicate-export framework-name suppression only runs on modules that
        // actually export one binding under multiple names.
        let has_duplicate = self.config.duplicates != DuplicateExports::Off
            && module.exports.iter().any(|e| e.duplicate_of.is_some());
        let convs_by_manifest = if self.config.include_entry_exports || has_duplicate {
            Some(self.framework_convs_by_manifest(cx))
        } else {
            None
        };
        let candidate_convs: &[&crate::conventions::Convention] = convs_by_manifest
            .and_then(|by_m| module.manifest.and_then(|idx| by_m.get(idx as usize)))
            .map_or(&[], Vec::as_slice);
        let matching_conv_mask = module_conv_mask(cx, module, candidate_convs);
        let is_framework_export =
            |name: &str| -> bool {
                matching_conv_mask != 0
                    && candidate_convs.iter().enumerate().take(64).any(|(ci, c)| {
                        (matching_conv_mask & (1u64 << ci)) != 0 && c.has_export(name)
                    })
            };
        let is_framework_duplicate_pair = |a: &str, b: &str| -> bool {
            if matching_conv_mask != 0
                && candidate_convs.iter().enumerate().take(64).any(|(ci, c)| {
                    (matching_conv_mask & (1u64 << ci)) != 0 && c.has_export(a) && c.has_export(b)
                })
            {
                return true;
            }
            let Some(by_m) = convs_by_manifest else {
                return false;
            };
            is_reexported_framework_duplicate_pair(cx, m, a, b, by_m)
        };
        for (i, x) in module.exports.iter().enumerate() {
            if x.kind == ExportKind::Star {
                continue;
            }
            if let Some(first) = &x.duplicate_of
                && self.config.duplicates.reports(first, &x.name)
                && !is_framework_duplicate_pair(first, &x.name)
            {
                cx.report_export(
                    m,
                    i,
                    None,
                    format!("`{first}` and `{}` export the same binding", x.name),
                    Some(std::borrow::Cow::Owned(format!("{}={first}", x.name))),
                    false,
                );
            }
            match usage.export_use(m, i) {
                None => {
                    if (x.is_type && !self.config.types)
                        || (x.used_in_file && self.config.ignore_exports_used_in_file)
                        || x.flags.intersects(self.ignore_flags)
                        || (!self.ignore_custom_tags.is_empty()
                            && x.tags.as_deref().is_some_and(|tags| {
                                tags.iter()
                                    .any(|t| self.ignore_custom_tags.iter().any(|w| w == t))
                            }))
                        || (self.config.include_entry_exports && is_framework_export(&x.name))
                    {
                        continue;
                    }
                    let what = match (x.kind, x.is_type) {
                        (ExportKind::Namespace, _) => "namespace export",
                        (_, true) if x.name == "default" => "default type export",
                        (_, true) => "type export",
                        _ if x.name == "default" => "default export",
                        _ => "export",
                    };
                    let message = if x.name == "default" {
                        let mut s = String::with_capacity(7 + what.len());
                        s.push_str("unused ");
                        s.push_str(what);
                        s
                    } else {
                        let mut s = String::with_capacity(10 + what.len() + x.name.len());
                        s.push_str("unused ");
                        s.push_str(what);
                        s.push_str(" `");
                        s.push_str(&x.name);
                        s.push('`');
                        s
                    };
                    // Under `--production --fix`, still report exports used only by tests/dev
                    // entries, but omit the automatic fix so `--fix` never breaks the test suite.
                    let fixable = !(self.config.production
                        && cx.collect_fixes()
                        && self.full_usage(cx).export_use(m, i).is_some());
                    cx.report_export(m, i, None, message, None, fixable);
                }
                Some(Use::Whole) => {}
                Some(Use::Members(used_members)) if self.config.members.is_any_enabled() => {
                    for member in &x.members {
                        if self.config.members.checks(member.kind)
                            && !usage.contains_member(used_members, member.name.as_str())
                        {
                            cx.report_export(
                                m,
                                i,
                                Some(member.loc),
                                format!("unused member `{}.{}`", x.name, member.name),
                                Some(std::borrow::Cow::Owned(format!(
                                    "{}.{}",
                                    x.name, member.name
                                ))),
                                false,
                            );
                        }
                    }
                }
                Some(Use::Members(_)) => {}
            }
        }
    }
}

fn module_conv_mask(
    cx: &RuleCtx<'_>,
    module: &oxcruise_core::Module,
    candidate_convs: &[&crate::conventions::Convention],
) -> u64 {
    if candidate_convs.is_empty() {
        return 0;
    }
    let rel = module
        .manifest
        .and_then(|idx| cx.manifests().get(idx as usize))
        .map_or(module.path.as_str(), |manifest| {
            if manifest.rel_dir.is_empty() {
                module.path.as_str()
            } else {
                module
                    .path
                    .strip_prefix(manifest.rel_dir.as_str())
                    .and_then(|s| s.strip_prefix('/'))
                    .unwrap_or(module.path.as_str())
            }
        });
    let mut mask = 0u64;
    for (ci, c) in candidate_convs.iter().enumerate().take(64) {
        if c.matches_entry(rel) || c.matches_dev_entry(rel) {
            // SvelteKit only consumes route exports (`load`, `actions`, ...) from
            // `+`-prefixed files under `src/routes/`, not colocated helper modules.
            if c.name == "sveltekit"
                && rel.starts_with("src/routes/")
                && !rel.rsplit('/').next().is_some_and(|f| f.starts_with('+'))
            {
                continue;
            }
            mask |= 1u64 << ci;
        }
    }
    mask
}

/// Whether a downstream framework entry (e.g. a Next.js route file) re-exports both `a` and `b`
/// from `m` under names that the framework consumes.
fn is_reexported_framework_duplicate_pair(
    cx: &RuleCtx<'_>,
    m: ModuleId,
    a: &str,
    b: &str,
    convs_by_manifest: &[Vec<&crate::conventions::Convention>],
) -> bool {
    let g = cx.graph();
    for &importer in g.in_sources(m) {
        let imp_mod = g.module(importer);
        if imp_mod.kind != ModuleKind::Local || imp_mod.exports.is_empty() {
            continue;
        }
        let Some(cands) = imp_mod
            .manifest
            .and_then(|idx| convs_by_manifest.get(idx as usize))
        else {
            continue;
        };
        let mask = module_conv_mask(cx, imp_mod, cands);
        if mask == 0 {
            continue;
        }
        let mut has_star = false;
        let mut reexp_a: Option<&str> = None;
        let mut reexp_b: Option<&str> = None;
        let mut shadowed_a = false;
        let mut shadowed_b = false;
        for ex in &imp_mod.exports {
            if ex.is_type {
                continue;
            }
            if ex.kind != ExportKind::Star {
                if ex.name == a {
                    shadowed_a = true;
                }
                if ex.name == b {
                    shadowed_b = true;
                }
            }
            if ex.from != Some(m) {
                continue;
            }
            match ex.kind {
                ExportKind::Star => has_star = true,
                ExportKind::Reexport => {
                    let orig = ex.imported.as_deref().unwrap_or(ex.name.as_str());
                    if orig == a {
                        reexp_a = Some(ex.name.as_str());
                    }
                    if orig == b {
                        reexp_b = Some(ex.name.as_str());
                    }
                }
                ExportKind::Local | ExportKind::Namespace => {}
            }
        }
        let name_a = reexp_a.or_else(|| (has_star && !shadowed_a && a != "default").then_some(a));
        let name_b = reexp_b.or_else(|| (has_star && !shadowed_b && b != "default").then_some(b));
        if let (Some(na), Some(nb)) = (name_a, name_b)
            && cands
                .iter()
                .enumerate()
                .take(64)
                .any(|(ci, c)| (mask & (1u64 << ci)) != 0 && c.has_export(na) && c.has_export(nb))
        {
            return true;
        }
    }
    false
}
