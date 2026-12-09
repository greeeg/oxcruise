use std::collections::BTreeMap;
use std::sync::OnceLock;

use oxcruise_config::Paths;
use oxcruise_core::{EdgeId, Graph, ModuleKind};
use oxcruise_graph::analyses::BitSet;
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::meta::{Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LayersConfig {
    /// Layer name to the paths it contains. Layers should not overlap; if they do the first by name wins.
    pub layers: BTreeMap<String, Paths>,
    /// Layer name to the layers it may import. A layer missing here is unrestricted.
    /// Importing within the same layer is always allowed.
    pub allow: BTreeMap<String, Vec<String>>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Enforces a layered architecture: a layer can import only the layers that `allow` lists for it.
    /// The rule checks dependencies on local modules. Packages and built-in modules have no layer.
    ///
    /// ### Options
    ///
    /// * `layers`: maps the name of a layer to the globs of its modules. When layers overlap, the first layer by name wins.
    /// * `allow`: maps the name of a layer to the layers that it can import.
    ///   A layer that `allow` does not list has no limit.
    ///   A module can always import a module in its own layer.
    ///   A module in no layer has no limit.
    ///   If `allow` names a layer that `layers` does not define, the config is not valid.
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

#[derive(Debug, Default)]
pub struct Layers {
    layers: Vec<(String, PathPatterns)>,
    /// Per layer index: `Some(allowed)` bitset of target layer indices, or `None` if unrestricted.
    allow: Vec<Option<BitSet>>,
    /// Precomputed layer index per module (`None` if not in any layer), built once per run.
    module_layers: OnceLock<Vec<Option<u16>>>,
}

impl Layers {
    fn layer_of_path(&self, path: &str) -> Option<u16> {
        let none = Captures::default();
        self.layers
            .iter()
            .position(|(_, p)| p.is_match(path, &none))
            .map(|i| i as u16)
    }

    fn module_layers(&self, g: &Graph) -> &[Option<u16>] {
        self.module_layers.get_or_init(|| {
            g.modules()
                .iter()
                .map(|m| {
                    (m.kind == ModuleKind::Local)
                        .then(|| self.layer_of_path(&m.path))
                        .flatten()
                })
                .collect()
        })
    }
}

impl Rule for Layers {
    const HOOKS: Hooks = Hooks::EDGE;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: LayersConfig = parse_options(Self::NAME, value)?;
        for (from, tos) in &c.allow {
            for name in std::iter::once(from).chain(tos) {
                if !c.layers.contains_key(name) {
                    return Err(format!(
                        "invalid options for `layers`: `allow` refers to unknown layer `{name}`"
                    ));
                }
            }
        }
        let mut layers = Vec::with_capacity(c.layers.len());
        let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
        for (idx, (name, specs)) in c.layers.iter().enumerate() {
            ids.insert(name.as_str(), idx);
            layers.push((
                name.clone(),
                PathPatterns::new(&specs.to_vec(), Role::Referencing)?,
            ));
        }
        let n_layers = layers.len();
        let mut allow = vec![None; n_layers];
        for (from, tos) in &c.allow {
            let mut set = BitSet::new(n_layers);
            for to in tos {
                set.insert(ids[to.as_str()]);
            }
            allow[ids[from.as_str()]] = Some(set);
        }
        Ok(Self {
            layers,
            allow,
            module_layers: OnceLock::new(),
        })
    }

    fn check_edge(&self, e: EdgeId, cx: &RuleCtx<'_>) {
        if self.layers.is_empty() {
            return;
        }
        let edge = cx.edge(e);
        let layers = self.module_layers(cx.graph());
        let (Some(a), Some(b)) = (layers[edge.from.idx()], layers[edge.to.idx()]) else {
            return;
        };
        if a == b {
            return;
        }
        let Some(allowed) = &self.allow[a as usize] else {
            return;
        };
        if !allowed.contains(b as usize) {
            let to = cx.module(edge.to);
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
