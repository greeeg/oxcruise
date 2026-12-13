use oxcruise_core::{EdgeId, ModuleId, ModuleKind};
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// Configuration for Robert Martin's Stable Dependencies Principle check.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StableDependenciesOption {
    Switch(bool),
    Detail {
        /// Minimum instability delta (`to.instability - from.instability > minDelta`) required to report.
        #[serde(rename = "minDelta", default)]
        min_delta: f64,
    },
}

impl Default for StableDependenciesOption {
    fn default() -> Self {
        Self::Switch(false)
    }
}

impl StableDependenciesOption {
    fn min_delta(&self) -> Option<f64> {
        match self {
            Self::Switch(false) => None,
            Self::Switch(true) => Some(0.0),
            Self::Detail { min_delta } => Some(*min_delta),
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct CouplingConfig {
    /// Maximum distinct outgoing dependencies (`ce`) allowed for a local module.
    pub max_fan_out: Option<u32>,
    /// Maximum distinct incoming dependents (`ca`) allowed for a local module.
    pub max_fan_in: Option<u32>,
    /// Flag local dependencies where a more stable module depends on a less stable one
    /// (`from.instability + minDelta < to.instability`).
    pub stable_dependencies: StableDependenciesOption,
    /// Ignore `import type` and `export type` edges for `stableDependencies` (default: `false`).
    pub ignore_type_only: bool,
    /// Globs of modules exempt from this rule.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Enforces Robert Martin's module coupling thresholds: maximum fan-out (`ce`), maximum fan-in
    /// (`ca`), and the Stable Dependencies Principle (`from.instability >= to.instability`).
    ///
    /// ### Why is this bad?
    ///
    /// High fan-out creates fragile modules that break whenever any dependency changes.
    /// When a stable, widely depended-upon module imports a volatile module, changes ripple
    /// across the codebase.
    ///
    /// ### Options
    ///
    /// * `maxFanOut`: maximum distinct outgoing dependencies (`ce`) for a local module.
    /// * `maxFanIn`: maximum distinct incoming dependents (`ca`) for a local module.
    /// * `stableDependencies`: `true` or `{ "minDelta": 0.2 }` to flag local dependencies where
    ///   `from.instability + minDelta < to.instability`.
    /// * `ignoreTypeOnly`: ignore `import type` / `export type` edges when checking `stableDependencies`.
    /// * `ignore`: globs of modules exempt from this rule.
    Coupling, category = restriction, version = "0.1.0", config = CouplingConfig
}

#[derive(Debug, Default)]
pub struct Coupling {
    max_fan_out: Option<u32>,
    max_fan_in: Option<u32>,
    stable_min_delta: Option<f64>,
    ignore_type_only: bool,
    ignore: Option<PathPatterns>,
}

impl Rule for Coupling {
    const HOOKS: Hooks = Hooks::MODULE.union(Hooks::EDGE);

    fn requirements(&self) -> Analyses {
        Analyses::METRICS
    }

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: CouplingConfig = parse_options(Self::NAME, value)?;
        if let Some(d) = c.stable_dependencies.min_delta()
            && (!d.is_finite() || d < 0.0 || d > 1.0)
        {
            return Err(format!(
                "invalid options for `{}`: `stableDependencies.minDelta` must be between 0 and 1",
                Self::NAME
            ));
        }
        Ok(Self {
            max_fan_out: c.max_fan_out,
            max_fan_in: c.max_fan_in,
            stable_min_delta: c.stable_dependencies.min_delta(),
            ignore_type_only: c.ignore_type_only,
            ignore: (!c.ignore.is_empty())
                .then(|| PathPatterns::new(&c.ignore, Role::Referencing))
                .transpose()?,
        })
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        if self.max_fan_out.is_none() && self.max_fan_in.is_none() {
            return;
        }
        let module = cx.module(m);
        if module.kind != ModuleKind::Local {
            return;
        }
        if self
            .ignore
            .as_ref()
            .is_some_and(|ig| ig.is_match(&module.path, &Captures::default()))
        {
            return;
        }
        let metrics = cx.metrics(m);
        if let Some(max) = self.max_fan_out
            && metrics.ce > max
        {
            cx.report_module(
                m,
                format!(
                    "module has {} outgoing dependencies (max fan-out is {max})",
                    metrics.ce
                ),
            );
        }
        if let Some(max) = self.max_fan_in
            && metrics.ca > max
        {
            cx.report_module(
                m,
                format!(
                    "module has {} incoming dependents (max fan-in is {max})",
                    metrics.ca
                ),
            );
        }
    }

    fn check_edge(&self, e: EdgeId, cx: &RuleCtx<'_>) {
        let Some(min_delta) = self.stable_min_delta else {
            return;
        };
        let edge = cx.edge(e);
        if self.ignore_type_only && edge.is_type_only() {
            return;
        }
        let from = cx.module(edge.from);
        let to = cx.module(edge.to);
        if from.kind != ModuleKind::Local || to.kind != ModuleKind::Local || edge.from == edge.to {
            return;
        }
        let none = Captures::default();
        if self
            .ignore
            .as_ref()
            .is_some_and(|ig| ig.is_match(&from.path, &none) || ig.is_match(&to.path, &none))
        {
            return;
        }
        let fm = cx.metrics(edge.from);
        let tm = cx.metrics(edge.to);
        // Only meaningful when `from` actually has dependents (is depended upon).
        if fm.ca == 0 {
            return;
        }
        if fm.instability + min_delta + 1e-9 < tm.instability {
            cx.report_edge(
                e,
                format!(
                    "stable module (I={:.2}) depends on less stable `{}` (I={:.2})",
                    fm.instability, to.path, tm.instability
                ),
            );
        }
    }
}
