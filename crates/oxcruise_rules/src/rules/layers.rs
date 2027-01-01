use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use oxcruise_config::{OneOrMany, Paths};
use oxcruise_core::{EdgeId, Graph, ModuleKind};
use oxcruise_graph::analyses::BitSet;
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};

use crate::meta::{Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// An ordered map of layer names to globs, preserving declaration order for precedence.
#[derive(Debug, Default, Clone)]
pub struct OrderedLayers(pub Vec<(String, Paths)>);

impl OrderedLayers {
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| k == key)
    }
}

impl<'de> Deserialize<'de> for OrderedLayers {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> serde::de::Visitor<'de> for MapVisitor {
            type Value = OrderedLayers;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of layer names to path globs")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, Paths)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, Paths>()? {
                    if let Some(existing) = entries.iter_mut().find(|(ek, _)| ek == &k) {
                        existing.1 = v;
                    } else {
                        entries.push((k, v));
                    }
                }
                Ok(OrderedLayers(entries))
            }
        }
        d.deserialize_map(MapVisitor)
    }
}

impl JsonSchema for OrderedLayers {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "OrderedLayers".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let paths = generator.subschema_for::<Paths>();
        schemars::json_schema!({
            "description": "An ordered map of layer names to path globs. When layers overlap, the first declared layer wins.",
            "type": "object",
            "additionalProperties": paths
        })
    }
}

/// How the rule handles unlisted layers and unmatched local targets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LayerDefault {
    /// Unlisted layers and unmatched local targets are unrestricted (default).
    #[default]
    Allow,
    /// Unlisted layers cannot import other layers, and layers cannot import unmatched local modules.
    Disallow,
    /// Same dependency restrictions as `"disallow"`, and also reports every local module that does not
    /// belong to any declared layer.
    Strict,
}

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LayersConfig {
    /// Layer name to the paths it contains. When layers overlap, the first declared layer wins.
    /// Globs may include `{name}` captures for same-layer isolation (`isolate`).
    pub layers: OrderedLayers,
    /// Layer name to the layers it may import. A layer missing here follows `default`.
    /// Importing within the same layer is always allowed unless listed in `isolate`.
    pub allow: BTreeMap<String, OneOrMany<String>>,
    /// `"allow"` (default) leaves unlisted layers and unmatched local targets unrestricted;
    /// `"disallow"` denies unlisted layers and imports into unmatched local modules;
    /// `"strict"` enforces `"disallow"` and also reports unlayered local modules.
    pub default: LayerDefault,
    /// Globs of unlayered local modules excluded from `default: "disallow"` and `"strict"` checks
    /// (neither flagged as unlayered nor rejected as import targets).
    #[serde(default, deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "Paths")]
    pub ignore: Vec<String>,
    /// Optional per-layer package/builtin allowlists (for example `{ "domain": ["!react", "!node:*"] }`).
    pub allow_external: BTreeMap<String, Paths>,
    /// Ignore `import type` and `export type` dependencies (default: `false`).
    pub ignore_type_only: bool,
    /// Layer names whose `{capture}` slices are isolated from each other (imports within the
    /// layer must share the same captured values).
    #[serde(default, deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "Paths")]
    pub isolate: Vec<String>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Enforces a layered architecture: a layer can import only the layers that `allow` lists for it.
    /// By default, the rule checks dependencies on local modules; `allowExternal` adds per-layer
    /// constraints on packages and built-in modules.
    ///
    /// ### Options
    ///
    /// * `layers`: maps the name of a layer to the globs of its modules. When layers overlap, the first declared layer wins.
    /// * `allow`: maps the name of a layer to the layers that it can import.
    ///   A module can import a module in its own layer unless `isolate` lists that layer.
    ///   If `allow` names a layer that `layers` does not define, the config is not valid.
    /// * `default`: `"allow"` (default) leaves unlisted layers and unmatched local targets unrestricted.
    ///   `"disallow"` denies unlisted layers and imports into unmatched local modules.
    ///   `"strict"` enforces `"disallow"` and also reports local modules that do not match any layer.
    /// * `ignore`: globs of unlayered local modules skipped by `default: "disallow"` and `"strict"` checks.
    /// * `allowExternal`: maps a layer name to package/builtin globs it may import (supports `!` negations).
    /// * `ignoreTypeOnly`: ignore `import type` and `export type` dependencies (default: `false`).
    /// * `isolate`: layer names whose `{capture}` slices cannot import across different captured values.
    ///
    /// ### Example
    ///
    /// The options of the rule:
    ///
    /// ```json
    /// { "layers": { "ui": "src/ui/**", "domain": "src/domain/**" },
    ///   "allow":  { "ui": ["domain"], "domain": [] } }
    /// ```
    Layers, category = restriction, version = "0.1.0", config = LayersConfig
}

#[derive(Debug)]
enum ModuleLayer {
    InLayer(u16, Option<Captures>),
    Ignored,
    Unlayered,
}

/// Summary of an active `layers` rule for visualization and reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayersInfo {
    /// Layer names in declaration order.
    pub names: Vec<String>,
    /// Per-layer allowed target layer indices, or `None` if unlisted (follows `default_allow`).
    pub allow: Vec<Option<Vec<u32>>>,
    /// Whether unlisted layers and unlayered targets are allowed by default.
    pub default_allow: bool,
    /// Layer index per `Graph` module (`-1` if unlayered or non-local).
    pub module_layer: Vec<i32>,
}

#[derive(Debug, Default)]
pub struct Layers {
    layers: Arc<[(String, PathPatterns)]>,
    /// Per layer index: `Some(allowed)` bitset of target layer indices, or `None` if unlisted.
    allow: Arc<[Option<BitSet>]>,
    /// Per layer index: optional external package/builtin allowlist.
    allow_external: Arc<[Option<PathPatterns>]>,
    /// Per layer index: whether `{capture}` slice isolation is enabled.
    isolate: Arc<[bool]>,
    /// Globs excluded from `default: "disallow"` and `"strict"` checks.
    ignore: Option<Arc<PathPatterns>>,
    default: LayerDefault,
    ignore_type_only: bool,
    /// Precomputed layer classification per module, built once per run.
    module_layers: OnceLock<Vec<ModuleLayer>>,
}

impl Layers {
    pub(crate) fn fresh(&self) -> Self {
        Self {
            layers: Arc::clone(&self.layers),
            allow: Arc::clone(&self.allow),
            allow_external: Arc::clone(&self.allow_external),
            isolate: Arc::clone(&self.isolate),
            ignore: self.ignore.clone(),
            default: self.default,
            ignore_type_only: self.ignore_type_only,
            module_layers: OnceLock::new(),
        }
    }

    fn classify_path(&self, path: &str) -> ModuleLayer {
        let none = Captures::default();
        for (i, (_, p)) in self.layers.iter().enumerate() {
            if self.isolate[i] {
                if let Some(caps) = p.capture(path) {
                    return ModuleLayer::InLayer(i as u16, Some(caps));
                }
            } else if p.is_match(path, &none) {
                return ModuleLayer::InLayer(i as u16, None);
            }
        }
        if let Some(ignore) = &self.ignore
            && ignore.is_match(path, &none)
        {
            return ModuleLayer::Ignored;
        }
        ModuleLayer::Unlayered
    }

    fn module_layers(&self, g: &Graph) -> &[ModuleLayer] {
        self.module_layers.get_or_init(|| {
            g.modules()
                .iter()
                .map(|m| {
                    if m.kind == ModuleKind::Local {
                        self.classify_path(&m.path)
                    } else {
                        ModuleLayer::Unlayered
                    }
                })
                .collect()
        })
    }

    pub(crate) fn summary(&self, g: &Graph) -> Option<LayersInfo> {
        if self.layers.is_empty() {
            return None;
        }
        let ml = self.module_layers(g);
        let names = self.layers.iter().map(|(n, _)| n.clone()).collect();
        let allow = self
            .allow
            .iter()
            .map(|opt| {
                opt.as_ref().map(|bs| {
                    (0..self.layers.len())
                        .filter(|&i| bs.contains(i))
                        .map(|i| i as u32)
                        .collect()
                })
            })
            .collect();
        let module_layer = ml
            .iter()
            .map(|entry| match entry {
                ModuleLayer::InLayer(idx, _) => i32::from(*idx),
                ModuleLayer::Ignored | ModuleLayer::Unlayered => -1,
            })
            .collect();
        Some(LayersInfo {
            names,
            allow,
            default_allow: self.default == LayerDefault::Allow,
            module_layer,
        })
    }
}

impl Rule for Layers {
    const HOOKS: Hooks = Hooks::EDGE.union(Hooks::MODULE);

    fn active_hooks(&self) -> Hooks {
        if self.layers.is_empty() {
            Hooks::empty()
        } else if self.default == LayerDefault::Strict {
            Hooks::EDGE.union(Hooks::MODULE)
        } else {
            Hooks::EDGE
        }
    }

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: LayersConfig = parse_options(Self::NAME, value)?;
        let mut errors = vec![];
        if c.default == LayerDefault::Strict && c.layers.0.is_empty() {
            errors.push("`default: \"strict\"` requires at least one declared layer".to_string());
        }
        for (from, tos) in &c.allow {
            let tos = tos.to_vec();
            for name in std::iter::once(from.as_str()).chain(tos.iter().map(String::as_str)) {
                if !c.layers.contains_key(name) {
                    errors.push(format!("`allow` refers to unknown layer `{name}`"));
                }
            }
        }
        for name in c.allow_external.keys() {
            if !c.layers.contains_key(name) {
                errors.push(format!("`allowExternal` refers to unknown layer `{name}`"));
            }
        }
        for name in &c.isolate {
            if !c.layers.contains_key(name) {
                errors.push(format!("`isolate` refers to unknown layer `{name}`"));
            }
        }
        let mut layers = Vec::with_capacity(c.layers.0.len());
        let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
        for (idx, (name, specs)) in c.layers.0.iter().enumerate() {
            ids.insert(name.as_str(), idx);
            let role = if c.isolate.iter().any(|i| i == name) {
                Role::Capturing
            } else {
                Role::Referencing
            };
            match PathPatterns::new(&specs.to_vec(), role) {
                Ok(p) => layers.push((name.clone(), p)),
                Err(e) => errors.push(format!("layer `{name}`: {e}")),
            }
        }
        let n_layers = layers.len();
        let mut allow_external: Vec<Option<PathPatterns>> = (0..n_layers).map(|_| None).collect();
        for (name, specs) in &c.allow_external {
            if let Some(&idx) = ids.get(name.as_str()) {
                match PathPatterns::new(&specs.to_vec(), Role::Referencing) {
                    Ok(p) => allow_external[idx] = Some(p),
                    Err(e) => errors.push(format!("allowExternal `{name}`: {e}")),
                }
            }
        }
        let ignore = if c.ignore.is_empty() {
            None
        } else {
            match PathPatterns::new(&c.ignore, Role::Referencing) {
                Ok(p) => Some(Arc::new(p)),
                Err(e) => {
                    errors.push(format!("ignore: {e}"));
                    None
                }
            }
        };
        if !errors.is_empty() {
            return Err(format!(
                "invalid options for `{}`: {}",
                Self::NAME,
                errors.join("; ")
            ));
        }
        let mut allow = vec![None; n_layers];
        for (from, tos) in &c.allow {
            let mut set = BitSet::new(n_layers);
            for to in tos.to_vec() {
                set.insert(ids[to.as_str()]);
            }
            allow[ids[from.as_str()]] = Some(set);
        }
        let mut isolate = vec![false; n_layers];
        for name in &c.isolate {
            isolate[ids[name.as_str()]] = true;
        }
        Ok(Self {
            layers: layers.into(),
            allow: allow.into(),
            allow_external: allow_external.into(),
            isolate: isolate.into(),
            ignore,
            default: c.default,
            ignore_type_only: c.ignore_type_only,
            module_layers: OnceLock::new(),
        })
    }

    fn prepare(&self, cx: &RuleCtx<'_>) {
        if !self.layers.is_empty() {
            let _ = self.module_layers(cx.graph());
        }
    }

    fn check_module(&self, m: oxcruise_core::ModuleId, cx: &RuleCtx<'_>) {
        if self.default != LayerDefault::Strict || self.layers.is_empty() {
            return;
        }
        let module = cx.module(m);
        if module.kind != ModuleKind::Local || module.not_followed {
            return;
        }
        if matches!(
            self.module_layers(cx.graph())[m.idx()],
            ModuleLayer::InLayer(..) | ModuleLayer::Ignored
        ) {
            return;
        }
        cx.report_module(m, "module does not belong to any declared layer");
    }

    fn check_edge(&self, e: EdgeId, cx: &RuleCtx<'_>) {
        if self.layers.is_empty() {
            return;
        }
        let edge = cx.edge(e);
        if self.ignore_type_only && edge.is_type_only() {
            return;
        }
        let layers = self.module_layers(cx.graph());
        let ModuleLayer::InLayer(a, ref a_caps) = layers[edge.from.idx()] else {
            return;
        };
        let to = cx.module(edge.to);
        if to.kind != ModuleKind::Local {
            if let Some(ext_pat) = &self.allow_external[a as usize] {
                let target_name = cx.package_name(to).unwrap_or(&to.path);
                let none = Captures::default();
                if !ext_pat.is_match(target_name, &none) && !ext_pat.is_match(&to.path, &none) {
                    cx.report_edge(
                        e,
                        format!(
                            "layer `{}` must not import external dependency `{}`",
                            self.layers[a as usize].0, target_name
                        ),
                    );
                }
            }
            return;
        }
        let (b, b_caps) = match &layers[edge.to.idx()] {
            ModuleLayer::InLayer(b, b_caps) => (*b, b_caps),
            ModuleLayer::Ignored => return,
            ModuleLayer::Unlayered => {
                if self.default != LayerDefault::Allow {
                    cx.report_edge(
                        e,
                        format!(
                            "layer `{}` must not import unlayered module `{}`",
                            self.layers[a as usize].0, to.path
                        ),
                    );
                }
                return;
            }
        };
        if a == b {
            if self.isolate[a as usize]
                && let (Some(ca), Some(cb)) = (a_caps, b_caps)
                && ca != cb
            {
                cx.report_edge(
                    e,
                    format!(
                        "isolated layer `{}` must not import across slices (`{}`)",
                        self.layers[a as usize].0, to.path
                    ),
                );
            }
            return;
        }
        let allowed = match &self.allow[a as usize] {
            Some(set) => set.contains(b as usize),
            None => self.default == LayerDefault::Allow,
        };
        if !allowed {
            cx.report_edge(
                e,
                format!(
                    "layer `{}` must not import layer `{}` (`{}`)",
                    self.layers[a as usize].0, self.layers[b as usize].0, to.path
                ),
            );
        }
    }
}
