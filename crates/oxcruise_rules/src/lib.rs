//! The oxcruise rule engine.

mod conventions;
mod declarative;
mod engine;
pub mod entries;
mod external;
mod folders;
mod meta;
mod pattern;
pub mod registry;
mod rules;
#[cfg(feature = "ruledocs")]
pub mod schema;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use conventions::ConventionFilter;
pub use engine::{Engine, ReportNeeds, RuleOverride, RunResult, RunTimings};
pub use entries::EntrySet;
pub use external::{
    ExternalRuleId, ExternalRuleSpec, ExternalRules, ExternalTarget, ExternalViolation, PluginRef,
};
pub use meta::{Analyses, AnalysisCache, Category, Hooks, Rule, RuleCtx, RuleMeta};
pub use registry::{RuleEnum, RuleInfo, builtin_rules};
pub use rules::LayersInfo;

/// Validate glob patterns used for plugin `entries` / `devEntries`.
pub fn validate_entry_globs(globs: &[String]) -> Result<(), String> {
    pattern::PathPatterns::new(globs, pattern::Role::Referencing).map(|_| ())
}
