//! The oxcruise configuration model and everything needed to get one from disk.

mod config;
mod loader;
mod merge;

pub use config::{
    AliasedPlugin, Category, ConventionFilter, ForbidRule, FromCondition, FromSpec, JsPlugin, Kind,
    Level, ModuleSystem, OneOrMany, Override, OxcruiseConfig, Paths, Relation, ResolveSection,
    RuleEntry, Settings, ToCondition, ToSpec, deserialize_paths, json_schema,
};
pub use loader::{
    ConfigError, ConfigLoader, JsConfigLoader, LoadedConfig, NodeSubprocessLoader, discover,
};
pub use oxcruise_core::strip_jsonc;
