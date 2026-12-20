use std::borrow::Cow;

use oxcruise_core::{DepKinds, DepSection, ModuleId, ModuleKind};
use oxcruise_macros::declare_rule;
use rustc_hash::{FxHashMap, FxHashSet};
use schemars::JsonSchema;
use serde::Deserialize;

use super::unused_packages::{ancestor_manifests, mark_package_in_ancestors, package_name};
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
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports packages in `package.json` `dependencies` that code imports only for types
    /// (`import type` or `export type`) and never at runtime.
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
}

impl Rule for TypeOnlyDependencies {
    const HOOKS: Hooks = Hooks::GRAPH;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: TypeOnlyDependenciesConfig = parse_options(Self::NAME, value)?;
        crate::conventions::validate_filter(&c.conventions)?;
        let ignore = if c.ignore.is_empty() {
            None
        } else {
            Some(PathPatterns::new(&c.ignore, Role::Referencing)?)
        };
        Ok(Self {
            ignore,
            conventions: c.conventions,
        })
    }

    fn requirements(&self) -> Analyses {
        let mut req = Analyses::MANIFESTS | Analyses::DEP_PEERS;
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
        let ancestors_by_manifest: Vec<Vec<usize>> = (0..manifests.len())
            .map(|i| ancestor_manifests(manifests, i))
            .collect();

        for m in g.module_ids() {
            let module = g.module(m);
            if module.kind != ModuleKind::Local {
                continue;
            }
            let Some(i) = module.manifest else {
                continue;
            };
            let ancestors = &ancestors_by_manifest[i as usize];
            for &anc in ancestors {
                owner[anc].get_or_insert(m);
            }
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
                    if e.kinds
                        .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT)
                    {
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

        // Packages referenced by `package.json` scripts or tool configs count as runtime usage.
        let any_script_bins = manifests.iter().any(|m| !m.script_bins.is_empty());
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
                && manifest.tool_configs.is_empty()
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
            for tc in &manifest.tool_configs {
                if !self.conventions.allows(&tc.convention) {
                    continue;
                }
                for pkg in &tc.packages {
                    mark_package_in_ancestors(&declared_sets, ancestors, pkg, &mut runtime_used);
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

        let none = Captures::default();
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
