use std::borrow::Cow;

use oxcruise_core::{DepKinds, DepSection, ModuleId, ModuleKind};
use oxcruise_macros::declare_rule;
use rustc_hash::{FxHashMap, FxHashSet};
use schemars::JsonSchema;
use serde::Deserialize;

use super::is_test_module;
use super::unused_packages::{all_ancestor_manifests, mark_package_in_ancestors, package_name};
use crate::conventions::{self, ConventionFilter};
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct TypeOnlyDependenciesConfig {
    /// Globs of package names to skip.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
    /// Which tool conventions and tool configuration files count as runtime usage: `true` (all,
    /// the default), `false`, or names.
    pub conventions: ConventionFilter,
    /// Production mode: tests, dev entries, and tool configuration files do not count as runtime
    /// usage. `package.json` scripts still count as runtime usage.
    pub production: bool,
    /// Globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub test: Vec<String>,
    /// Globs of dev entry points, such as scripts, Storybook and tool configs. In `production`
    /// mode, the rule ignores their direct dependencies (not helpers they import).
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub dev_entries: Vec<String>,
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports packages in `package.json` `dependencies` that code imports only for types
    /// (`import type`, `export type`, or `/// <reference types>`) and never at runtime.
    ///
    /// ### Why is this bad?
    ///
    /// TypeScript erases type-only imports at compile time.
    /// Keeping those packages in `dependencies` installs them in production even though runtime code does not load them.
    /// Move them to `devDependencies`, or ignore packages whose types your library re-exports in its public API.
    ///
    /// ### Options
    ///
    /// * `ignore`: globs of package names to skip.
    /// * `conventions`: `false`, or a list of names, to control which tool [conventions](/reference/rules#conventions) and [tool configuration files](/reference/rules#tool-configuration-files) count as runtime usage.
    /// * `production`: ignore tests, dev entries, and tool configuration files so only production runtime imports count. `oxcruise --production` enables it. `package.json` scripts still count as runtime usage.
    /// * `test`: globs of test modules. These globs add to `*.test.*`, `*.spec.*` and test directories.
    /// * `devEntries`: globs of dev entry points, for example scripts, Storybook and tool configuration files. In `production` mode, the rule ignores their direct dependencies, not helpers they import.
    ///
    /// ### Example
    ///
    /// ```json
    /// {
    ///   "ignore": ["@types/*", "zod"]
    /// }
    /// ```
    TypeOnlyDependencies, category = restriction, version = "0.9.0", config = TypeOnlyDependenciesConfig
}

#[derive(Debug, Default)]
pub struct TypeOnlyDependencies {
    ignore: Option<PathPatterns>,
    conventions: ConventionFilter,
    production: bool,
    test: Option<PathPatterns>,
    dev_entries: Option<PathPatterns>,
}

impl Rule for TypeOnlyDependencies {
    const HOOKS: Hooks = Hooks::GRAPH;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: TypeOnlyDependenciesConfig = parse_options(Self::NAME, value)?;
        let wrap = |e: String| format!("invalid options for `{}`: {e}", Self::NAME);
        crate::conventions::validate_filter(&c.conventions).map_err(wrap)?;
        let ignore = if c.ignore.is_empty() {
            None
        } else {
            Some(PathPatterns::new(&c.ignore, Role::Referencing).map_err(wrap)?)
        };
        let test_compiled = PathPatterns::new(&c.test, Role::Referencing).map_err(wrap)?;
        let dev_compiled = PathPatterns::new(&c.dev_entries, Role::Referencing).map_err(wrap)?;
        Ok(Self {
            ignore,
            conventions: c.conventions,
            production: c.production,
            test: c.production.then_some(test_compiled),
            dev_entries: Some(dev_compiled),
        })
    }

    fn has_production_option() -> bool {
        true
    }

    fn requirements(&self) -> Analyses {
        let mut req = Analyses::MANIFESTS | Analyses::DEP_PEERS;
        if self.production {
            req |= Analyses::ENTRIES;
        }
        if self.conventions.is_enabled() {
            req |= Analyses::TOOL_CONFIGS;
        }
        req
    }

    fn conventions(&self) -> ConventionFilter {
        self.conventions.clone()
    }

    fn check_graph(&self, cx: &RuleCtx<'_>) {
        let g = cx.graph();
        let manifests = cx.manifests();
        let mut type_used: Vec<FxHashSet<&str>> = vec![FxHashSet::default(); manifests.len()];
        let mut runtime_used: Vec<FxHashSet<&str>> = vec![FxHashSet::default(); manifests.len()];
        let mut owner: Vec<Option<ModuleId>> = vec![None; manifests.len()];

        let declared_sets: Vec<FxHashSet<&str>> = manifests
            .iter()
            .map(|m| m.declared.iter().map(String::as_str).collect())
            .collect();
        let ancestors_by_manifest = all_ancestor_manifests(manifests);
        let none = Captures::default();
        let dev_entries = self.dev_entries.as_ref().filter(|p| !p.is_empty());
        let dev_declared = self
            .production
            .then(|| &cx.entries_for(&self.conventions).dev_declared);

        for m in g.module_ids() {
            let module = g.module(m);
            if module.kind != ModuleKind::Local {
                continue;
            }
            let Some(i) = module.manifest else {
                continue;
            };
            owner[i as usize].get_or_insert(m);
            if self.production
                && (dev_declared.is_some_and(|d| d.contains(m.idx()))
                    || self
                        .test
                        .as_ref()
                        .is_some_and(|t| is_test_module(&module.path, t))
                    || dev_entries.is_some_and(|p| p.is_match(&module.path, &none)))
            {
                continue;
            }
            let ancestors = &ancestors_by_manifest[i as usize];
            for id in g.out_edge_ids(m) {
                let e = g.edge(id);
                let bare = !e.specifier.starts_with(['.', '/']);
                if e.kinds.contains(DepKinds::CORE) {
                    continue;
                }
                if e.kinds
                    .intersects(DepKinds::NPM_ANY | DepKinds::ALIASED_WORKSPACE)
                    || (e.kinds.contains(DepKinds::UNKNOWN) && bare)
                {
                    let pkg = package_name(&e.specifier);
                    if e.kinds.intersects(
                        DepKinds::TYPE_ONLY
                            | DepKinds::TYPE_IMPORT
                            | DepKinds::TRIPLE_SLASH_TYPE_REFERENCE,
                    ) {
                        mark_package_in_ancestors(&declared_sets, ancestors, pkg, &mut type_used);
                    } else {
                        mark_package_in_ancestors(
                            &declared_sets,
                            ancestors,
                            pkg,
                            &mut runtime_used,
                        );
                    }
                }
            }
        }

        // Propagate owner once per manifest upward to ancestor manifests so root manifests with
        // only workspace child modules still get a reporting module without per-module loops.
        for i in 0..manifests.len() {
            if let Some(m) = owner[i] {
                for &anc in &ancestors_by_manifest[i][1..] {
                    owner[anc].get_or_insert(m);
                }
            }
        }

        // Packages referenced by `package.json` scripts or tool configs count as runtime usage.
        let any_script_bins = manifests.iter().any(|m| {
            !m.script_bins.is_empty()
                || (!self.production && m.tool_configs.iter().any(|tc| !tc.bins.is_empty()))
        });
        let bin_maps: Vec<FxHashMap<&str, Vec<&str>>> = if any_script_bins {
            manifests
                .iter()
                .map(|m| {
                    let mut map: FxHashMap<&str, Vec<&str>> = FxHashMap::default();
                    for d in &m.deps {
                        for b in &d.bins {
                            map.entry(b.as_str()).or_default().push(d.name.as_str());
                        }
                        if !d.installed && !d.name.starts_with('@') {
                            map.entry(d.name.as_str())
                                .or_default()
                                .push(d.name.as_str());
                        }
                    }
                    map
                })
                .collect()
        } else {
            vec![]
        };

        for (i, manifest) in manifests.iter().enumerate() {
            if manifest.script_bins.is_empty()
                && manifest.script_packages.is_empty()
                && (self.production || manifest.tool_configs.is_empty())
            {
                continue;
            }
            let ancestors = &ancestors_by_manifest[i];
            for bin in &manifest.script_bins {
                for &anc in ancestors {
                    if let Some(providers) = bin_maps[anc].get(bin.as_str()) {
                        for &name in providers {
                            runtime_used[anc].insert(name);
                        }
                        break;
                    }
                }
            }
            for pkg in &manifest.script_packages {
                mark_package_in_ancestors(&declared_sets, ancestors, pkg, &mut runtime_used);
            }
            if !self.production {
                for tc in &manifest.tool_configs {
                    if !self.conventions.allows(&tc.convention) {
                        continue;
                    }
                    for bin in &tc.bins {
                        for &anc in ancestors {
                            if let Some(providers) = bin_maps[anc].get(bin.as_str()) {
                                for &name in providers {
                                    runtime_used[anc].insert(name);
                                }
                                break;
                            }
                        }
                    }
                    for pkg in &tc.packages {
                        mark_package_in_ancestors(
                            &declared_sets,
                            ancestors,
                            pkg,
                            &mut runtime_used,
                        );
                    }
                }
            }
        }

        // Active conventions mark matching dependencies as runtime-used before peer closure.
        let filters = [self.conventions.clone()];
        for (i, manifest) in manifests.iter().enumerate() {
            if owner[i].is_none() {
                continue;
            }
            let active_convs: Vec<_> = conventions::active(manifest, &filters)
                .filter(|c| !c.uses.is_empty())
                .collect();
            if !active_convs.is_empty() {
                for d in &manifest.deps {
                    if active_convs.iter().any(|c| c.matches_use(&d.name)) {
                        runtime_used[i].insert(d.name.as_str());
                    }
                }
            }
        }

        // Runtime-used packages bring along their peer dependencies as runtime usage, attributed
        // to the nearest declaring ancestor manifest (preserving same-manifest closure).
        let any_peers = manifests
            .iter()
            .any(|m| m.deps.iter().any(|d| !d.peers.is_empty()));
        if any_peers {
            let dep_indices: Vec<FxHashMap<&str, Vec<usize>>> = manifests
                .iter()
                .map(|manifest| {
                    let mut map: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
                    for (idx, d) in manifest.deps.iter().enumerate() {
                        if !d.peers.is_empty() {
                            map.entry(d.name.as_str()).or_default().push(idx);
                        }
                    }
                    map
                })
                .collect();
            let mut queue: Vec<(usize, &str)> = Vec::new();
            for (i, used) in runtime_used.iter().enumerate() {
                for &pkg in used {
                    queue.push((i, pkg));
                }
            }
            while let Some((i, name)) = queue.pop() {
                let Some(indices) = dep_indices[i].get(name) else {
                    continue;
                };
                let ancestors = &ancestors_by_manifest[i];
                for &idx in indices {
                    for peer in &manifests[i].deps[idx].peers {
                        let peer_str = peer.as_str();
                        let target = ancestors
                            .iter()
                            .copied()
                            .find(|&anc| declared_sets[anc].contains(peer_str))
                            .unwrap_or(i);
                        if runtime_used[target].insert(peer_str) {
                            queue.push((target, peer_str));
                        }
                    }
                }
            }
        }

        for (i, manifest) in manifests.iter().enumerate() {
            let Some(first_module) = owner[i] else {
                continue;
            };
            if type_used[i].is_empty() {
                continue;
            }
            let runtime_live = &runtime_used[i];

            for d in &manifest.deps {
                if d.section != DepSection::Dependencies {
                    continue;
                }
                if !type_used[i].contains(d.name.as_str()) || runtime_live.contains(d.name.as_str())
                {
                    continue;
                }
                if self
                    .ignore
                    .as_ref()
                    .is_some_and(|ignore| ignore.is_match(&d.name, &none))
                {
                    continue;
                }
                cx.report_file(
                    first_module,
                    &manifest.rel_path,
                    d.loc,
                    format!(
                        "`{}` is in `dependencies` but is only imported for types; move it to `devDependencies`",
                        d.name
                    ),
                    Some(Cow::Owned(format!("dependencies:{}", d.name))),
                    None,
                );
            }
        }
    }
}
