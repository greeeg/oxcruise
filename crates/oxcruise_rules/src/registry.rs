use std::sync::Arc;

use oxcruise_core::{EdgeId, ModuleId};

use crate::conventions::ConventionFilter;
use crate::declarative::CompiledRule;
use crate::meta::{Analyses, Category, Hooks, Rule, RuleCtx, RuleMeta};
use crate::rules::*;

/// Static description of a rule, for `--rules` and docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleInfo {
    pub name: &'static str,
    pub category: Category,
    pub version: &'static str,
    pub docs: &'static str,
}

macro_rules! register_rules {
    ($($ty:ident),* $(,)?) => {
        /// Every rule the engine can run: built-ins plus compiled declarative rules.
        #[derive(Debug)]
        pub enum RuleEnum {
            $($ty($ty),)*
            Declarative(Arc<CompiledRule>),
        }

        impl RuleEnum {
            /// Instantiate a built-in rule by name. `None` if there is no such rule.
            pub fn builtin(name: &str, options: serde_json::Value) -> Option<Result<RuleEnum, String>> {
                $(if name == <$ty as RuleMeta>::NAME {
                    return Some(<$ty as Rule>::from_configuration(options).map(RuleEnum::$ty));
                })*
                None
            }

            /// Whether the built-in rule `name` has a `production` option (`--production`).
            pub fn has_production_option(name: &str) -> bool {
                $(if name == <$ty as RuleMeta>::NAME {
                    return <$ty as Rule>::has_production_option();
                })*
                false
            }

            /// Whether the built-in rule `name` provides automatic fixes and their safety kind.
            pub fn fix_kind(name: &str) -> Option<oxcruise_core::FixKind> {
                $(if name == <$ty as RuleMeta>::NAME {
                    return <$ty as Rule>::fix_kind();
                })*
                None
            }

            pub fn requirements(&self) -> Analyses {
                match self {
                    $(RuleEnum::$ty(r) => r.requirements(),)*
                    RuleEnum::Declarative(r) => r.requirements(),
                }
            }

            pub fn conventions(&self) -> ConventionFilter {
                match self {
                    $(RuleEnum::$ty(r) => r.conventions(),)*
                    RuleEnum::Declarative(_) => ConventionFilter::default(),
                }
            }

            /// The hooks this rule implements.
            pub fn hooks(&self) -> Hooks {
                match self {
                    $(RuleEnum::$ty(r) => r.active_hooks(),)*
                    RuleEnum::Declarative(r) => r.hooks(),
                }
            }

            pub fn prepare(&self, cx: &RuleCtx<'_>) {
                match self {
                    $(RuleEnum::$ty(r) => r.prepare(cx),)*
                    RuleEnum::Declarative(r) => r.prepare(cx),
                }
            }

            pub fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
                match self {
                    $(RuleEnum::$ty(r) => r.check_module(m, cx),)*
                    RuleEnum::Declarative(r) => r.check_module(m, cx),
                }
            }

            pub fn check_edge(&self, e: EdgeId, cx: &RuleCtx<'_>) {
                match self {
                    $(RuleEnum::$ty(r) => r.check_edge(e, cx),)*
                    RuleEnum::Declarative(_) => {}
                }
            }

            pub fn check_graph(&self, cx: &RuleCtx<'_>) {
                match self {
                    $(RuleEnum::$ty(r) => r.check_graph(cx),)*
                    RuleEnum::Declarative(_) => {}
                }
            }

            /// Return an `Arc<RuleEnum>` ready for one `Engine::run`. Stateless rules are shared
            /// directly; rules with per-run `OnceLock` caches get a cheap fresh copy sharing their
            /// compiled globs.
            pub(crate) fn for_run(self: &Arc<Self>) -> Arc<Self> {
                match self.as_ref() {
                    RuleEnum::CircularDependencies(r) => {
                        Arc::new(RuleEnum::CircularDependencies(r.fresh()))
                    }
                    RuleEnum::Layers(r) => Arc::new(RuleEnum::Layers(r.fresh())),
                    RuleEnum::PackageExports(r) => Arc::new(RuleEnum::PackageExports(r.fresh())),
                    RuleEnum::UnusedExports(r) => Arc::new(RuleEnum::UnusedExports(r.fresh())),
                    RuleEnum::UnusedModules(r) => Arc::new(RuleEnum::UnusedModules(r.fresh())),
                    RuleEnum::Visibility(r) => Arc::new(RuleEnum::Visibility(r.fresh())),
                    _ => Arc::clone(self),
                }
            }

            /// Whether this is an `unused-exports` rule with default usage options that will reuse
            /// the run's shared `AnalysisCache::usage`.
            pub(crate) fn is_plain_unused_exports(&self) -> bool {
                matches!(self, RuleEnum::UnusedExports(r) if r.is_plain())
            }

            /// Whether this is an `unused-exports` rule with default `--production` usage options
            /// that will reuse the run's shared `AnalysisCache::prod_usage`.
            pub(crate) fn is_plain_prod_unused_exports(&self) -> bool {
                matches!(self, RuleEnum::UnusedExports(r) if r.is_plain_prod())
            }

            pub(crate) fn custom_jsdoc_tags(&self) -> &[String] {
                match self {
                    RuleEnum::UnusedExports(r) => r.custom_jsdoc_tags(),
                    _ => &[],
                }
            }
        }

        /// The JSON schema of the options of every built-in rule, sorted by name. `None` for a rule
        /// without options.
        #[cfg(feature = "ruledocs")]
        pub fn builtin_option_schemas() -> Vec<(&'static str, Option<serde_json::Value>)> {
            let mut v = vec![$((<$ty as RuleMeta>::NAME, <$ty as RuleMeta>::config_schema()),)*];
            v.sort_by_key(|(name, _)| *name);
            v
        }

        /// All built-in rules, sorted by name.
        pub fn builtin_rules() -> Vec<RuleInfo> {
            let mut v = vec![$(RuleInfo {
                name: <$ty as RuleMeta>::NAME,
                category: <$ty as RuleMeta>::CATEGORY,
                version: <$ty as RuleMeta>::VERSION,
                docs: <$ty as RuleMeta>::DOCS,
            },)*];
            v.sort_by_key(|r| r.name);
            v
        }
    };
}

register_rules! {
    CircularDependencies,
    OrphanModules,
    DeprecatedDependencies,
    UndeclaredPackages,
    UnresolvedDependencies,
    DuplicatePackages,
    DependenciesOnTests,
    DevDependenciesInProduction,
    OptionalDependencies,
    PeerDependencies,
    Layers,
    BarrelFiles,
    Coupling,
    PackageExports,
    FolderStructure,
    Visibility,
    CrossPackageRelativeDependencies,
    TypeOnlyDependencies,
    UnusedExports,
    UnusedPackages,
    UnusedModules,
}
