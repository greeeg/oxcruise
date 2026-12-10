use oxcruise_config::Paths;
use oxcruise_core::{ModuleId, ModuleKind};
use oxcruise_macros::declare_rule;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{file_has_marker, in_test_dir};
use crate::meta::{Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DependenciesOnTestsConfig {
    /// Extra globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "Paths")]
    pub test: Vec<String>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports a non-test module that imports a test file or a test directory.
    /// Test files match `*.test.*` or `*.spec.*`.
    /// Test directories are `test`, `tests`, `__tests__` and `__mocks__`.
    ///
    /// ### Why is this bad?
    ///
    /// Test code and its dependencies go into the production bundle, or crash there.
    ///
    /// ### Options
    ///
    /// * `test`: extra globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
    DependenciesOnTests, category = correctness, version = "0.1.0", config = DependenciesOnTestsConfig
}

#[derive(Debug, Default)]
pub struct DependenciesOnTests {
    test: Option<PathPatterns>,
}

impl DependenciesOnTests {
    fn is_test(&self, path: &str) -> bool {
        file_has_marker(path, "test")
            || file_has_marker(path, "spec")
            || in_test_dir(path)
            || self
                .test
                .as_ref()
                .is_some_and(|t| t.is_match(path, &Captures::default()))
    }
}

impl Rule for DependenciesOnTests {
    const HOOKS: Hooks = Hooks::MODULE;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: DependenciesOnTestsConfig = parse_options(Self::NAME, value)?;
        let test = (!c.test.is_empty())
            .then(|| {
                PathPatterns::new(&c.test, Role::Referencing)
                    .map_err(|e| format!("invalid options for `{}`: {e}", Self::NAME))
            })
            .transpose()?;
        Ok(Self { test })
    }

    fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let from = cx.module(m);
        if from.kind != ModuleKind::Local || self.is_test(&from.path) {
            return;
        }
        let g = cx.graph();
        for e in g.out_edge_ids(m) {
            let to = cx.module(g.edge(e).to);
            if to.kind == ModuleKind::Local && self.is_test(&to.path) {
                cx.report_edge(
                    e,
                    format!("production code imports test code `{}`", to.path),
                );
            }
        }
    }
}
