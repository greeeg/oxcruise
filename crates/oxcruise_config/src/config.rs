use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The level of a rule. `off` disables the rule, `warn` reports violations as warnings, and `error` reports them as errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Off,
    Warn,
    #[default]
    Error,
}

impl Level {
    pub fn to_violation_level(self) -> Option<oxcruise_core::ViolationLevel> {
        use oxcruise_core::ViolationLevel;
        match self {
            Self::Off => None,
            Self::Warn => Some(ViolationLevel::Warn),
            Self::Error => Some(ViolationLevel::Error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: JsonSchema> JsonSchema for OneOrMany<T> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("OneOrMany_{}", T::schema_name()).into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let single = generator.subschema_for::<T>();
        schemars::json_schema!({
            "anyOf": [
                single.clone(),
                { "type": "array", "items": single }
            ]
        })
    }
}

impl<T: Clone> OneOrMany<T> {
    pub fn to_vec(&self) -> Vec<T> {
        match self {
            Self::One(t) => vec![t.clone()],
            Self::Many(v) => v.clone(),
        }
    }
}

/// Globs: one string or a list. A leading `!` negates a glob.
pub type Paths = OneOrMany<String>;

/// Reads [`Paths`] into a list, for fields that are lists in Rust.
pub fn deserialize_paths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(Paths::deserialize(d)?.to_vec())
}

fn categories_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let level = generator.subschema_for::<Level>();
    schemars::json_schema!({
        "type": "object",
        "properties": {
            "correctness": level,
            "suspicious": level,
            "style": level,
            "restriction": level
        },
        "additionalProperties": false
    })
}

/// The setting of a rule: a level, or an object with a `level` and the options of the rule.
/// For example `"error"` or `{ "level": "error", "includeTypeOnly": true }`.
/// In `rules`, an object without `level` means `error`.
/// In `overrides`, an object without `level` keeps the level that the rule has and replaces the options.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleEntry {
    Level(Level),
    Object {
        level: Option<Level>,
        options: serde_json::Map<String, serde_json::Value>,
    },
}

// Not derived: an untagged enum reports "did not match any variant" and loses what was wrong.
impl<'de> Deserialize<'de> for RuleEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match serde_json::Value::deserialize(d)? {
            serde_json::Value::Array(_) => Err(D::Error::custom(
                "a rule entry is a level, or an object with a `level` and the options of the rule",
            )),
            serde_json::Value::Object(mut options) => {
                let level = match options.remove("level") {
                    Some(l) => Some(
                        Level::deserialize(&l)
                            .map_err(|e| D::Error::custom(format!("invalid level: {e}")))?,
                    ),
                    None => None,
                };
                Ok(Self::Object { level, options })
            }
            other => Level::deserialize(&other)
                .map(RuleEntry::Level)
                .map_err(D::Error::custom),
        }
    }
}

impl Serialize for RuleEntry {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Self::Level(l) => l.serialize(s),
            Self::Object { level, options } => {
                let mut map =
                    s.serialize_map(Some(options.len() + usize::from(level.is_some())))?;
                if let Some(level) = level {
                    map.serialize_entry("level", level)?;
                }
                for (k, v) in options {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl JsonSchema for RuleEntry {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "RuleEntry".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let level = generator.subschema_for::<Level>();
        schemars::json_schema!({
            "description": "The setting of a rule: a level, or an object with a `level` and the options of the rule.",
            "anyOf": [
                level,
                {
                    "type": "object",
                    "properties": { "level": level },
                    "additionalProperties": true
                }
            ]
        })
    }
}

impl RuleEntry {
    /// Split into the level (`None` when the object has no `level`) and the options (`null` when
    /// there are none).
    pub fn parts(&self) -> (Option<Level>, serde_json::Value) {
        match self {
            Self::Level(l) => (Some(*l), serde_json::Value::Null),
            Self::Object { level, options } if options.is_empty() => {
                (*level, serde_json::Value::Null)
            }
            Self::Object { level, options } => (*level, serde_json::Value::Object(options.clone())),
        }
    }
}

/// Rule groups, switched on or off together. Same names as oxlint.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    /// Code that is almost certainly wrong.
    Correctness,
    /// Probably wrong or useless.
    Suspicious,
    /// Checks the shape of the project, such as its file tree; opt-in.
    Style,
    /// Forbids a feature or pattern; opt-in.
    Restriction,
}

impl Category {
    pub const ALL: [Self; 4] = [
        Self::Correctness,
        Self::Suspicious,
        Self::Style,
        Self::Restriction,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Correctness => "correctness",
            Self::Suspicious => "suspicious",
            Self::Style => "style",
            Self::Restriction => "restriction",
        }
    }

    /// The level a category has when the config does not mention it.
    pub fn default_level(self) -> Level {
        match self {
            Self::Correctness => Level::Error,
            Self::Suspicious => Level::Warn,
            Self::Style | Self::Restriction => Level::Off,
        }
    }
}

/// How oxcruise resolves imports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ResolveSection {
    /// The tsconfig for every file. By default, each file uses the nearest tsconfig.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tsconfig: Option<String>,
    /// Export and import condition names. Oxcruise tries them before `import`, `require`, `node` and `default`.
    /// For example, use `["source"]` to resolve workspace packages to their source.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub conditions: Vec<String>,
    /// Path aliases. For example `{ "~": "./src" }`.
    pub alias: BTreeMap<String, OneOrMany<String>>,
}

/// How two modules relate, for the `relation` condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Relation {
    /// `to` is in the same folder as `from`.
    SameFolder,
    /// `to` is below the folder of `from`.
    DescendantOfFrom,
    /// `to` is below the parent folder of `from`.
    DescendantOfFromParent,
    /// `to` is in a sibling folder of `from`'s folder.
    Sibling,
    /// `to` is in the same workspace package as `from`.
    SamePackage,
    /// `to` is in another workspace package than `from`.
    CrossPackage,
}

/// What a dependency points to.
pub use oxcruise_core::ModuleKind as Kind;
/// Module syntax (`esm`, `cjs`, `amd`, `tsd`).
pub use oxcruise_core::ModuleSystem;

fn dep_kinds_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let names: Vec<serde_json::Value> = oxcruise_core::KIND_NAMES
        .iter()
        .map(|(_, n)| serde_json::Value::String((*n).to_string()))
        .collect();
    let single = serde_json::json!({ "type": "string", "enum": names });
    schemars::json_schema!({
        "anyOf": [
            single.clone(),
            { "type": "array", "items": single }
        ]
    })
}

/// Conditions on the importing module in a `forbid` rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct FromCondition {
    /// Globs of the importing module. `{name}` captures a path segment, and `to` can use the capture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Paths>,
    /// Workspace package name globs of the importing module.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<Paths>,
    /// What kind of module the importer is (`local`, `package`, `builtin`, `unresolved`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<OneOrMany<Kind>>,
    /// Matches modules with no incoming and no outgoing dependencies (`true`) or non-orphans (`false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphan: Option<bool>,
    /// Matches modules excluded by `doNotFollow` (`true`) or followed modules (`false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_followed: Option<bool>,
}

/// The importing module condition of a `forbid` rule: globs, or an object with conditions.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum FromSpec {
    /// Globs of the importing module.
    Paths(Paths),
    /// An object with conditions on the importing module.
    Cond(FromCondition),
}

impl<'de> Deserialize<'de> for FromSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match serde_json::Value::deserialize(d)? {
            v @ serde_json::Value::Object(_) => FromCondition::deserialize(&v)
                .map(FromSpec::Cond)
                .map_err(D::Error::custom),
            other => Paths::deserialize(&other)
                .map(FromSpec::Paths)
                .map_err(D::Error::custom),
        }
    }
}

/// Conditions on the dependency and the module it points to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ToCondition {
    /// Globs that the target of the dependency must match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Paths>,
    /// Workspace or npm package name globs of the target module.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<Paths>,
    /// Globs matched against the raw import specifier as written in source (for example `"lodash/*"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub specifier: Option<Paths>,
    /// What the dependency points to. A dependency matches when it has any of these kinds.
    /// By default, every kind matches, except for `reachable` rules, which check only `local` and `package` modules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<OneOrMany<Kind>>,
    /// Dependency kind flags (for example `require`, `aliased-config`, `url`, `worker`, `jsdoc`, `call`).
    /// A dependency matches when it has any of these flags.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "dep_kinds_schema")]
    pub dep_kinds: Option<OneOrMany<String>>,
    /// Module syntax of the dependency (`esm`, `cjs`, `amd`, `tsd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_system: Option<OneOrMany<ModuleSystem>>,
    /// Matches targets excluded by `doNotFollow` (`true`) or followed targets (`false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_followed: Option<bool>,
    /// The dependency is only `import type` or `export type`. With `reachable: true`,
    /// `typeOnly: false` follows only non-type-only dependencies and `typeOnly: true` follows only type-only dependencies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_only: Option<bool>,
    /// The dependency is a dynamic `import()`. With `reachable: true`, `dynamic: false` excludes lazy `import()` dependencies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic: Option<bool>,
    /// How `to` relates to `from`. A dependency matches when it has any of these relations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<OneOrMany<Relation>>,
    /// `to` is reachable from `from` through other modules (`false`, the default, checks direct dependencies only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reachable: bool,
    /// For `reachable: true`: paths from `from` to `to` must pass through at least one intermediate module matching these globs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<Paths>,
    /// For `reachable: true`: forbid paths from `from` to `to` that avoid all modules matching these globs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_not: Option<Paths>,
}

#[expect(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ToSpec {
    /// Globs the dependency's target must match.
    Paths(Paths),
    /// An object with conditions on the dependency and its target.
    Cond(ToCondition),
}

// Not derived, for the same reason as `RuleEntry`: name the unknown field in `to`.
impl<'de> Deserialize<'de> for ToSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match serde_json::Value::deserialize(d)? {
            v @ serde_json::Value::Object(_) => ToCondition::deserialize(&v)
                .map(ToSpec::Cond)
                .map_err(D::Error::custom),
            other => Paths::deserialize(&other)
                .map(ToSpec::Paths)
                .map_err(D::Error::custom),
        }
    }
}

/// A dependency that the project does not allow.
/// An import from a module that matches `from` to a target that matches `to` is a violation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForbidRule {
    /// The name of the rule. Reports and `overrides` use it.
    pub name: String,
    /// Why the dependency is forbidden. Oxcruise shows it instead of the generic message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The level of the rule.
    #[serde(default)]
    pub level: Level,
    /// The importing module: globs, or an object with conditions. `{name}` captures a path segment, and `to` and `message` can use the capture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<FromSpec>,
    /// The target of the dependency: globs, or an object with conditions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<ToSpec>,
}

/// Which conventions a rule takes into account: `true` (all, the default), `false` (none), a
/// single name, or the names of the ones to use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConventionFilter {
    Switch(bool),
    Only(Vec<String>),
}

impl JsonSchema for ConventionFilter {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ConventionFilter".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "Which conventions a rule takes into account: `true` (all, the default), `false` (none), a single name, or the names of the ones to use.",
            "anyOf": [
                { "type": "boolean" },
                { "type": "string" },
                { "type": "array", "items": { "type": "string" } }
            ]
        })
    }
}

impl Serialize for ConventionFilter {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Switch(b) => s.serialize_bool(*b),
            Self::Only(names) => names.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for ConventionFilter {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        match value {
            serde_json::Value::Bool(b) => Ok(Self::Switch(b)),
            serde_json::Value::String(s) => Ok(Self::Only(vec![s])),
            serde_json::Value::Array(arr) => {
                let mut names = Vec::with_capacity(arr.len());
                for item in arr {
                    match item {
                        serde_json::Value::String(s) => names.push(s),
                        _ => {
                            return Err(serde::de::Error::custom(
                                "expected a boolean, convention name, or list of convention names",
                            ));
                        }
                    }
                }
                Ok(Self::Only(names))
            }
            _ => Err(serde::de::Error::custom(
                "expected a boolean, convention name, or list of convention names",
            )),
        }
    }
}

impl Default for ConventionFilter {
    fn default() -> Self {
        Self::Switch(true)
    }
}

impl ConventionFilter {
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Self::Switch(on) => *on,
            Self::Only(names) => names.iter().any(|n| n == name),
        }
    }

    pub fn is_enabled(&self) -> bool {
        match self {
            Self::Switch(on) => *on,
            Self::Only(names) => !names.is_empty(),
        }
    }
}

/// Shared defaults inherited by built-in rules unless overridden per rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Settings {
    /// Globs of test modules (inherited by `dependencies-on-tests`,
    /// `dev-dependencies-in-production`, `type-only-dependencies`, `unused-exports`,
    /// `unused-modules`, `unused-packages`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<Paths>,
    /// Dev/support entry globs skipped in `--production` (inherited by `unused-*` rules and `type-only-dependencies`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev_entries: Option<Paths>,
    /// Active tool conventions filter (inherited by `unused-*` rules and `type-only-dependencies`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conventions: Option<ConventionFilter>,
}

/// Changes the settings of rules for some modules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Override {
    /// Globs of the importing modules that this override applies to.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub files: Vec<String>,
    /// Rule categories to change for matched modules.
    #[serde(default)]
    #[schemars(schema_with = "categories_schema")]
    pub categories: BTreeMap<Category, Level>,
    /// The rules to change, by name.
    #[serde(default)]
    pub rules: BTreeMap<String, RuleEntry>,
}

/// A JS or TS plugin: a path or package name, or an object that also gives the prefix of its rules.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum JsPlugin {
    /// A path, such as `"./tools/acme.ts"`, or a package name, such as `"acme"`.
    /// For a package name, oxcruise tries `oxcruise-plugin-acme` first and then `acme`.
    Path(String),
    /// An object with the specifier of the plugin and the prefix of its rules.
    Aliased(AliasedPlugin),
}

impl<'de> Deserialize<'de> for JsPlugin {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        match value {
            serde_json::Value::String(s) => Ok(Self::Path(s)),
            serde_json::Value::Object(_) => AliasedPlugin::deserialize(&value)
                .map(JsPlugin::Aliased)
                .map_err(serde::de::Error::custom),
            _ => Err(serde::de::Error::custom(
                "expected a plugin path/package string or `{ name, specifier }` object",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AliasedPlugin {
    /// The prefix of the rules: `<name>/<rule>`. It replaces the `meta.name` of the plugin.
    pub name: String,
    /// A path or a package name.
    pub specifier: String,
}

impl JsPlugin {
    pub fn specifier(&self) -> &str {
        match self {
            Self::Path(p) => p,
            Self::Aliased(a) => &a.specifier,
        }
    }
    pub fn alias(&self) -> Option<&str> {
        match self {
            Self::Path(_) => None,
            Self::Aliased(a) => Some(&a.name),
        }
    }
}

/// The oxcruise config file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct OxcruiseConfig {
    /// The URL or path of the JSON schema, for editors.
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    #[schemars(rename = "$schema")]
    pub schema: Option<String>,
    /// Paths to other config files. Their settings are the base, and this file changes them.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub extends: Vec<String>,
    /// Files, directories or globs where the graph starts. The default is `["."]`.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub entries: Vec<String>,
    /// Globs of modules to leave out of the graph. Oxcruise also uses the rules of `.gitignore` when it looks for modules.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub ignore_patterns: Vec<String>,
    /// Globs of modules that stay in the graph. Oxcruise does not parse their imports.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub do_not_follow: Vec<String>,
    /// The level of each category of built-in rules. The categories are `correctness`, `suspicious`,
    /// `style` and `restriction`. The default is `correctness: error, suspicious: warn`.
    #[schemars(schema_with = "categories_schema")]
    pub categories: BTreeMap<Category, Level>,
    /// Shared defaults inherited by built-in rules unless overridden per rule.
    pub settings: Settings,
    /// The built-in and plugin rules, by name. A rule listed here wins over its category.
    pub rules: BTreeMap<String, RuleEntry>,
    /// Forbidden dependencies, written as rules.
    pub forbid: Vec<ForbidRule>,
    /// Settings that change rules for some modules.
    pub overrides: Vec<Override>,
    /// How oxcruise resolves imports.
    pub resolve: ResolveSection,
    /// Names of functions whose first string argument is a dependency, for example `jest.mock`.
    #[serde(deserialize_with = "deserialize_paths")]
    #[schemars(with = "Paths")]
    pub calls: Vec<String>,
    /// Extract exports and the names that each import uses, for `json` output, `--visualize` and plugins.
    /// Rules that need them enable this option.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbols: Option<bool>,
    /// JS or TS plugins: paths or package names.
    pub js_plugins: Vec<JsPlugin>,
}

pub fn json_schema() -> schemars::Schema {
    schemars::schema_for!(OxcruiseConfig)
}

impl OxcruiseConfig {
    /// Whether symbol extraction was explicitly enabled in this config.
    pub fn symbols(&self) -> bool {
        self.symbols.unwrap_or(false)
    }
    /// JSON with everything that equals its default removed, for writing config files.
    pub fn to_minimal_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).expect("config serialises");
        let default = serde_json::to_value(Self::default()).expect("default serialises");
        prune(&mut v, Some(&default));
        v
    }
}

/// Returns `true` if `v` should be removed from its parent.
fn prune(v: &mut serde_json::Value, default: Option<&serde_json::Value>) -> bool {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            // Rebuild rather than `remove`: with `preserve_order`, removal reorders keys.
            let old = std::mem::take(map);
            for (k, mut v) in old {
                if !prune(&mut v, default.and_then(|d| d.get(&k))) {
                    map.insert(k, v);
                }
            }
            map.is_empty()
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                prune(item, None);
            }
            items.is_empty()
        }
        Value::Null => true,
        other => default == Some(&*other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_json_drops_defaults_but_keeps_explicit_false() {
        let cfg: OxcruiseConfig = serde_json::from_str(
            r#"{"entries":["src"],"forbid":[{"name":"x","to":{"typeOnly":false,"path":"a"}}]}"#,
        )
        .unwrap();
        let v = cfg.to_minimal_json();
        assert_eq!(
            v,
            serde_json::json!({
                "entries": ["src"],
                "forbid": [{"name": "x", "level": "error", "to": {"typeOnly": false, "path": "a"}}]
            })
        );
        // field order follows the struct, not removal order
        let keys: Vec<_> = v["forbid"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys, ["name", "level", "to"]);
    }

    fn entry(json: &str) -> Result<RuleEntry, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    #[test]
    fn a_rule_entry_is_a_level_or_an_object() {
        assert_eq!(
            entry(r#""warn""#).unwrap().parts(),
            (Some(Level::Warn), serde_json::Value::Null)
        );
        let (level, options) = entry(r#"{"level":"warn","max":3}"#).unwrap().parts();
        assert_eq!(
            (level, options),
            (Some(Level::Warn), serde_json::json!({"max": 3}))
        );
        // no level: the caller decides (`error` in `rules`, the level so far in an override)
        let (level, options) = entry(r#"{"max":3}"#).unwrap().parts();
        assert_eq!((level, options), (None, serde_json::json!({"max": 3})));
        assert_eq!(
            entry(r#"{"level":"off"}"#).unwrap().parts(),
            (Some(Level::Off), serde_json::Value::Null)
        );
        assert!(
            entry(r#"{"level":"loud"}"#)
                .unwrap_err()
                .contains("invalid level")
        );
        assert!(entry("3").is_err());
    }

    #[test]
    fn a_rule_entry_serialises_flat() {
        for json in [r#""error""#, r#"{"level":"warn","max":3}"#, r#"{"max":3}"#] {
            let e = entry(json).unwrap();
            assert_eq!(serde_json::to_string(&e).unwrap(), json);
        }
    }

    #[test]
    fn the_array_form_is_an_error() {
        assert!(
            entry(r#"["error", {"includeTypeOnly": true}]"#)
                .unwrap_err()
                .contains("a rule entry is a level")
        );
        assert!(entry("[]").unwrap_err().contains("a rule entry is a level"));
    }

    #[test]
    fn forbid_takes_level() {
        let ok: ForbidRule =
            serde_json::from_str(r#"{"name":"x","level":"warn","to":"a"}"#).unwrap();
        assert_eq!(ok.level, Level::Warn);
        let unknown = serde_json::from_str::<ForbidRule>(r#"{"name":"x","nope":1}"#)
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("unknown field `nope`"), "{unknown}");
    }

    #[test]
    fn every_glob_list_takes_one_glob() {
        let one: OxcruiseConfig = serde_json::from_str(
            r#"{"extends":"./base.json","entries":"src","ignorePatterns":"x/**","doNotFollow":"y/**",
                "calls":"jest.mock","resolve":{"conditions":"source"},
                "overrides":[{"files":"src/legacy/**","rules":{}}]}"#,
        )
        .unwrap();
        let many: OxcruiseConfig = serde_json::from_str(
            r#"{"extends":["./base.json"],"entries":["src"],"ignorePatterns":["x/**"],"doNotFollow":["y/**"],
                "calls":["jest.mock"],"resolve":{"conditions":["source"]},
                "overrides":[{"files":["src/legacy/**"],"rules":{}}]}"#,
        )
        .unwrap();
        assert_eq!(one, many);
        assert_eq!(one.ignore_patterns, ["x/**"]);
        assert_eq!(one.extends, ["./base.json"]);
        assert_eq!(one.calls, ["jest.mock"]);
        assert_eq!(one.resolve.conditions, ["source"]);
    }

    #[test]
    fn schema_has_the_main_sections() {
        let s = serde_json::to_value(json_schema()).unwrap();
        let props = s["properties"].as_object().unwrap();
        for k in [
            "$schema",
            "extends",
            "entries",
            "ignorePatterns",
            "doNotFollow",
            "categories",
            "settings",
            "rules",
            "forbid",
            "overrides",
            "resolve",
            "calls",
            "symbols",
            "jsPlugins",
        ] {
            assert!(props.contains_key(k), "schema lacks {k}");
        }
        assert_eq!(props.len(), 14, "unexpected extra keys: {props:?}");
    }

    #[test]
    fn removed_keys_are_rejected_by_name() {
        for (json, key) in [
            (r#"{"options":{}}"#, "options"),
            (r#"{"follow":{}}"#, "follow"),
            (r#"{"exclude":[]}"#, "exclude"),
            (r#"{"includeOnly":[]}"#, "includeOnly"),
            (r#"{"allow":[]}"#, "allow"),
            (r#"{"require":[]}"#, "require"),
            (r#"{"extract":{}}"#, "extract"),
            (r#"{"resolve":{"mainFields":[]}}"#, "mainFields"),
            (r#"{"resolve":{"preferSource":true}}"#, "preferSource"),
            (r#"{"forbid":[{"name":"x","comment":"c"}]}"#, "comment"),
            (
                r#"{"forbid":[{"name":"x","to":{"circular":true}}]}"#,
                "circular",
            ),
            (r#"{"rules":{"a":"info"}}"#, "info"),
        ] {
            let err = serde_json::from_str::<OxcruiseConfig>(json)
                .unwrap_err()
                .to_string();
            assert!(err.contains(key), "{json}: {err}");
        }
    }
}
