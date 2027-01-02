use oxcruise_core::{DeclaredDep, DepKinds, DepSection, Fix, ModuleId, ModuleKind};
use oxcruise_macros::declare_rule;
use rustc_hash::{FxHashMap, FxHashSet};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::conventions::{self, ConventionFilter};
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

fn deserialize_sections<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<DepSection>, D::Error> {
    Ok(oxcruise_config::OneOrMany::<DepSection>::deserialize(d)?.to_vec())
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct UnusedPackagesConfig {
    /// The `package.json` sections to check (default `dependencies`, `peerDependencies` and
    /// `optionalDependencies`; `devDependencies` are mostly tools that are never imported).
    #[serde(deserialize_with = "deserialize_sections")]
    #[schemars(with = "oxcruise_config::OneOrMany<DepSection>")]
    pub sections: Vec<DepSection>,
    /// Globs of package names that are never reported.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub ignore: Vec<String>,
    /// Whether packages loaded by tool conventions or tool configuration files count as used:
    /// `true` (all, the default), `false`, or the names of the conventions to use.
    pub conventions: ConventionFilter,
    /// Production mode: `devDependencies` are not checked and tests and dev entries do not use
    /// anything.
    pub production: bool,
    /// Globs of test modules, on top of `*.test.*`, `*.spec.*` and test directories.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub test: Vec<String>,
    /// Globs of dev entry points, such as scripts, Storybook and tool configs. In `production`
    /// mode, the rule ignores their dependencies.
    #[serde(deserialize_with = "oxcruise_config::deserialize_paths")]
    #[schemars(with = "oxcruise_config::Paths")]
    pub dev_entries: Vec<String>,
}

impl Default for UnusedPackagesConfig {
    fn default() -> Self {
        Self {
            sections: vec![
                DepSection::Dependencies,
                DepSection::PeerDependencies,
                DepSection::OptionalDependencies,
            ],
            ignore: vec![],
            conventions: ConventionFilter::default(),
            production: false,
            test: vec![],
            dev_entries: vec![],
        }
    }
}

declare_rule! {
    /// ### What it does
    ///
    /// Reports a package that a `package.json` declares and that nothing uses.
    ///
    /// ### Why is this bad?
    ///
    /// An unused dependency costs install time and audit work, and it ships for no reason.
    ///
    /// ### How it works
    ///
    /// A package counts as used when a module that the `package.json` governs imports it.
    /// The `package.json` that governs a module is the nearest one above the module.
    /// The subpath of the import does not matter. These packages also count as used:
    ///
    /// * Packages whose binaries run in `package.json` `scripts` (including `wireit.<name>.command` for scripts that run `wireit`), or that runtime flags preload (`node -r`, `--require`, `--import`, `--loader`).
    ///   The parser handles `&&`, `||`, `;`, `|`, subshells, env prefixes, and wrappers such as `npx`, `pnpm exec`, `cross-env`, and `dotenv`.
    /// * Packages that [tool configuration files](/reference/rules#tool-configuration-files) reference, when `conventions` allows that tool.
    /// * Packages that `bundledDependencies` or `bundleDependencies` list (or all `dependencies` when the key is `true`).
    /// * Replacement packages in `package.json` `browser` maps, and packages in `overrides`, `resolutions`, `pnpm.overrides`, `pnpm.patchedDependencies`, or root `pnpm-workspace.yaml` `overrides` and `patchedDependencies`.
    /// * `less` when the project has `.less` modules, and `stylus` when it has `.styl` or `.stylus` modules.
    /// * Packages that a workspace package uses from a hoisted ancestor `package.json` through `scripts`, tool configuration files, or `.less` and `.styl` stylesheets.
    /// * `@types/x` follows `x`.
    /// * `@types/node` follows any built-in module.
    /// * The peer dependencies of a used package.
    ///
    /// In `production` mode, the rule skips `devDependencies`, ignores test and dev-entry imports, and ignores tool configuration file packages.
    /// Packages loaded through dynamic scripts or unsupported tools are not visible.
    /// Add those packages to `ignore`.
    /// The rule skips a `package.json` that governs no module of the graph.
    ///
    /// ### Options
    ///
    /// * `production`: do not check `devDependencies`, and ignore the dependencies of tests and dev entries.
    ///   `oxcruise --production` enables it.
    /// * `test`: globs of test modules. These globs add to `*.test.*`, `*.spec.*` and test directories.
    /// * `devEntries`: globs of dev entry points, for example scripts, Storybook and tool configuration files.
    ///   In `production` mode, the rule ignores their dependencies.
    /// * `sections`: the `package.json` sections to check.
    ///   The default is `dependencies`, `peerDependencies` and `optionalDependencies`.
    ///   Add `"devDependencies"` to check dev dependencies too.
    /// * `ignore`: globs of package names to skip.
    /// * `conventions`: packages that a tool loads by [convention](/reference/rules#conventions) or through its [tool configuration file](/reference/rules#tool-configuration-files) count as used.
    ///   For example `@vitest/*` next to `vitest`, or `jest-environment-jsdom` in `jest.config.ts`.
    ///   The default is `true` (all conventions). Use `false` to disable them, or a list of names to keep only those conventions.
    ///
    /// A violation of this rule is in a `package.json`, and a comment cannot suppress it there.
    /// Use `ignore` instead.
    ///
    /// ### Example
    ///
    /// ```json
    /// {
    ///   "sections": ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"],
    ///   "ignore": ["tailwindcss"]
    /// }
    /// ```
    ///
    /// ### Fix
    ///
    /// This rule is fixable. `oxcruise --fix` removes the entry from the `package.json`.
    /// Under `--production --fix`, the rule reports dependencies used only by tests or dev entries,
    /// but it does not fix them.
    UnusedPackages, category = suspicious, version = "0.1.0", config = UnusedPackagesConfig
}

#[derive(Debug)]
pub struct UnusedPackages {
    sections: Vec<DepSection>,
    ignore: Option<PathPatterns>,
    conventions: ConventionFilter,
    production: bool,
    /// Test modules, in production mode.
    test: Option<PathPatterns>,
    /// Dev entry points, ignored in production mode.
    dev_entries: Option<PathPatterns>,
}

impl Default for UnusedPackages {
    fn default() -> Self {
        Self::from_configuration(serde_json::Value::Null).expect("default config is valid")
    }
}

/// The byte range to delete for each unused dependency so that its section stays valid JSON, and
/// so that the ranges of neighbours touch without overlapping (all of them are fixed at once).
/// A dependency that a kept one follows takes its own member and the comma after it; the unused
/// ones at the end of a section take the comma before them instead.
fn fix_ranges(deps: &[DeclaredDep], unused: &[bool]) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = deps.iter().map(|d| d.range).collect();
    for section in [
        DepSection::Dependencies,
        DepSection::DevDependencies,
        DepSection::PeerDependencies,
        DepSection::OptionalDependencies,
    ] {
        let members: Vec<usize> = (0..deps.len())
            .filter(|&i| deps[i].section == section)
            .collect();
        // the last member that stays; what follows it is the trailing run
        let last_kept = members.iter().rposition(|&i| !unused[i]);
        for (pos, &i) in members.iter().enumerate() {
            if !unused[i] {
                continue;
            }
            ranges[i] = match (last_kept, pos.checked_sub(1)) {
                (Some(kept), _) if pos < kept => (deps[i].range.0, deps[members[pos + 1]].range.0),
                (_, Some(prev)) => (deps[members[prev]].range.1, deps[i].range.1),
                (_, None) => deps[i].range,
            };
        }
    }
    ranges
}

/// `@scope/name/sub/path` -> `@scope/name`, `name/sub` -> `name`.
pub(crate) fn package_name(specifier: &str) -> &str {
    let mut parts = specifier.splitn(if specifier.starts_with('@') { 3 } else { 2 }, '/');
    let first = parts.next().unwrap_or(specifier);
    match (specifier.starts_with('@'), parts.next()) {
        (true, Some(second)) => &specifier[..first.len() + 1 + second.len()],
        _ => first,
    }
}

/// `@types/scope__name` -> `@scope/name`, `@types/name` -> `name`.
fn types_target(name: &str) -> Option<String> {
    let rest = name.strip_prefix("@types/")?;
    Some(match rest.split_once("__") {
        Some((scope, pkg)) => format!("@{scope}/{pkg}"),
        None => rest.to_string(),
    })
}

fn types_package_name(pkg: &str) -> Option<String> {
    if pkg.starts_with("@types/") {
        return None;
    }
    if let Some(rest) = pkg.strip_prefix('@') {
        let (scope, name) = rest.split_once('/')?;
        Some(format!("@types/{scope}__{name}"))
    } else {
        Some(format!("@types/{pkg}"))
    }
}

/// Precompute ancestor manifest indices (self first, then nearest ancestor upward) for every
/// manifest in O(M * directory depth) using a directory-prefix map instead of O(M^2).
pub(crate) fn all_ancestor_manifests(
    manifests: &[oxcruise_core::DeclaredManifest],
) -> Vec<Vec<usize>> {
    let mut by_dir: FxHashMap<&str, usize> =
        FxHashMap::with_capacity_and_hasher(manifests.len(), Default::default());
    let mut root_idx = None;
    for (idx, m) in manifests.iter().enumerate() {
        if m.rel_dir.is_empty() {
            root_idx = Some(idx);
        } else {
            by_dir.insert(m.rel_dir.as_str(), idx);
        }
    }
    manifests
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut anc = vec![i];
            if !m.rel_dir.is_empty() {
                let mut cur = m.rel_dir.as_str();
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    if let Some(&idx) = by_dir.get(parent) {
                        anc.push(idx);
                    }
                    cur = parent;
                }
                if let Some(root) = root_idx
                    && root != i
                {
                    anc.push(root);
                }
            }
            anc
        })
        .collect()
}

pub(crate) fn mark_package_in_ancestors<'a>(
    declared_sets: &[FxHashSet<&str>],
    ancestors: &[usize],
    pkg: &'a str,
    used: &mut [FxHashSet<&'a str>],
) {
    for &anc in ancestors {
        if declared_sets[anc].contains(pkg) {
            used[anc].insert(pkg);
            break;
        }
    }
}

impl Rule for UnusedPackages {
    const HOOKS: Hooks = Hooks::GRAPH;

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        let c: UnusedPackagesConfig = parse_options(Self::NAME, value)?;
        let wrap = |e: String| format!("invalid options for `{}`: {e}", Self::NAME);
        crate::conventions::validate_filter(&c.conventions).map_err(wrap)?;
        Ok(Self {
            conventions: c.conventions,
            production: c.production,
            sections: c
                .sections
                .into_iter()
                .filter(|s| !(c.production && *s == DepSection::DevDependencies))
                .collect(),
            test: {
                let compiled = PathPatterns::new(&c.test, Role::Referencing).map_err(wrap)?;
                c.production.then_some(compiled)
            },
            dev_entries: Some(PathPatterns::new(&c.dev_entries, Role::Referencing).map_err(wrap)?),
            ignore: Some(PathPatterns::new(&c.ignore, Role::Referencing).map_err(wrap)?),
        })
    }

    fn has_production_option() -> bool {
        true
    }

    fn fix_kind() -> Option<oxcruise_core::FixKind> {
        Some(oxcruise_core::FixKind::Safe)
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
        let collect_fixes = cx.collect_fixes();
        let track_non_prod_for_fix = self.production && collect_fixes;
        let mut used: Vec<FxHashSet<&str>> = vec![FxHashSet::default(); manifests.len()];
        let mut non_prod_used: Vec<FxHashSet<&str>> = if track_non_prod_for_fix {
            vec![FxHashSet::default(); manifests.len()]
        } else {
            vec![]
        };
        // Cross-manifest import pairs `(importer_manifest, target_manifest)` for crediting
        // dependencies of source-only TypeScript workspace siblings.
        let mut cross_manifest_imports: FxHashSet<(usize, usize)> = FxHashSet::default();
        let manifest_by_name: FxHashMap<&str, usize> = manifests
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| m.name.as_deref().map(|n| (n, idx)))
            .collect();
        let mut stylesheet_preprocessors: Vec<u8> = vec![0; manifests.len()];
        let mut non_prod_preprocessors: Vec<u8> = if track_non_prod_for_fix {
            vec![0; manifests.len()]
        } else {
            vec![]
        };
        let mut owner: Vec<Option<ModuleId>> = vec![None; manifests.len()];
        for m in g.module_ids() {
            let module = g.module(m);
            if module.kind != ModuleKind::Local {
                continue;
            }
            if let Some(i) = module.manifest {
                owner[i as usize].get_or_insert(m);
            }
        }
        let none = Captures::default();
        let dev_entries = self.dev_entries.as_ref().filter(|p| !p.is_empty());
        let extra_test = self.test.as_ref().filter(|p| !p.is_empty());
        let use_default_non_prod = self.production
            && extra_test.is_none()
            && dev_entries.is_none()
            && self.conventions == ConventionFilter::default();
        let default_non_prod =
            use_default_non_prod.then(|| cx.analyses().default_prod_non_prod(g, cx.entries()));
        let default_tests = (self.production && !use_default_non_prod && self.test.is_some())
            .then(|| cx.analyses().default_test_modules(g));
        let dev_declared = (self.production && !use_default_non_prod)
            .then(|| &cx.entries_for(&self.conventions).dev_declared);
        for m in g.module_ids() {
            let module = g.module(m);
            let Some(i) = module.manifest else {
                continue;
            };
            let is_non_prod = self.production
                && if let Some(non_prod) = default_non_prod {
                    non_prod.contains(m.idx())
                } else {
                    dev_declared.is_some_and(|d| d.contains(m.idx()))
                        || default_tests.is_some_and(|t| t.contains(m.idx()))
                        || extra_test.is_some_and(|t| t.is_match(&module.path, &none))
                        || dev_entries.is_some_and(|p| p.is_match(&module.path, &none))
                };
            if is_non_prod && !track_non_prod_for_fix {
                continue;
            }
            let (target_used, target_pre) = if is_non_prod {
                (
                    &mut non_prod_used[i as usize],
                    &mut non_prod_preprocessors[i as usize],
                )
            } else {
                (
                    &mut used[i as usize],
                    &mut stylesheet_preprocessors[i as usize],
                )
            };
            if module.path.ends_with(".less") {
                *target_pre |= 1;
            } else if module.path.ends_with(".styl") || module.path.ends_with(".stylus") {
                *target_pre |= 2;
            }
            for id in g.out_edge_ids(m) {
                let e = g.edge(id);
                let bare = !e.specifier.starts_with(['.', '/']);
                if e.kinds.contains(DepKinds::CORE) {
                    target_used.insert("@types/node");
                } else if e
                    .kinds
                    .intersects(DepKinds::NPM_ANY | DepKinds::ALIASED_WORKSPACE)
                    || (e.kinds.contains(DepKinds::UNKNOWN) && bare)
                {
                    target_used.insert(package_name(&e.specifier));
                }
                if !is_non_prod {
                    if let Some(target_m) = g.module(e.to).manifest
                        && target_m != i
                    {
                        cross_manifest_imports.insert((i as usize, target_m as usize));
                    } else if bare
                        && let Some(&target_m) = manifest_by_name.get(package_name(&e.specifier))
                        && target_m != i as usize
                    {
                        cross_manifest_imports.insert((i as usize, target_m));
                    }
                }
            }
        }

        // Mark packages used by `package.json` scripts and supported tool configuration files
        // (walking up to the nearest ancestor manifest when a workspace package relies on a
        // hoisted dependency).
        let declared_sets: Vec<FxHashSet<&str>> = manifests
            .iter()
            .map(|m| m.declared.iter().map(String::as_str).collect())
            .collect();

        // Source-only TypeScript workspace packages (whose `main`/`module`/`exports` point
        // directly to `.ts`/`.tsx`/`.mts`/`.cts` source files) are compiled by the consuming app;
        // credit packages used by such siblings against the importing app's manifest when declared.
        if !cross_manifest_imports.is_empty() {
            let is_source_ts_pkg: Vec<bool> = manifests
                .iter()
                .map(|m| {
                    m.entry_files.iter().any(|p| {
                        !p.ends_with(".d.ts")
                            && !p.ends_with(".d.mts")
                            && !p.ends_with(".d.cts")
                            && (p.ends_with(".ts")
                                || p.ends_with(".tsx")
                                || p.ends_with(".mts")
                                || p.ends_with(".cts"))
                    })
                })
                .collect();
            let pairs: Vec<(usize, usize)> = cross_manifest_imports
                .into_iter()
                .filter(|&(_, ws)| is_source_ts_pkg[ws])
                .collect();
            if !pairs.is_empty() {
                let mut changed = true;
                while changed {
                    changed = false;
                    for &(app, ws) in &pairs {
                        let to_add: Vec<&str> = used[ws]
                            .iter()
                            .copied()
                            .filter(|pkg| {
                                declared_sets[app].contains(pkg) && !used[app].contains(pkg)
                            })
                            .collect();
                        if !to_add.is_empty() {
                            used[app].extend(to_add);
                            changed = true;
                        }
                    }
                }
            }
        }
        let any_script_bins = manifests.iter().any(|m| {
            !m.script_bins.is_empty()
                || ((!self.production || track_non_prod_for_fix)
                    && m.tool_configs.iter().any(|tc| !tc.bins.is_empty()))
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
        let ancestors_by_manifest = all_ancestor_manifests(manifests);
        for (i, manifest) in manifests.iter().enumerate() {
            let np_pre = if track_non_prod_for_fix {
                non_prod_preprocessors[i]
            } else {
                0
            };
            if manifest.script_bins.is_empty()
                && manifest.script_packages.is_empty()
                && stylesheet_preprocessors[i] == 0
                && np_pre == 0
                && ((self.production && !track_non_prod_for_fix)
                    || manifest.tool_configs.is_empty())
            {
                continue;
            }
            let ancestors = &ancestors_by_manifest[i];
            if (stylesheet_preprocessors[i] & 1) != 0 {
                mark_package_in_ancestors(&declared_sets, ancestors, "less", &mut used);
            }
            if (stylesheet_preprocessors[i] & 2) != 0 {
                mark_package_in_ancestors(&declared_sets, ancestors, "stylus", &mut used);
            }
            if track_non_prod_for_fix {
                if (np_pre & 1) != 0 {
                    mark_package_in_ancestors(
                        &declared_sets,
                        ancestors,
                        "less",
                        &mut non_prod_used,
                    );
                }
                if (np_pre & 2) != 0 {
                    mark_package_in_ancestors(
                        &declared_sets,
                        ancestors,
                        "stylus",
                        &mut non_prod_used,
                    );
                }
            }
            for bin in &manifest.script_bins {
                for &anc in ancestors {
                    if let Some(providers) = bin_maps[anc].get(bin.as_str()) {
                        for &name in providers {
                            used[anc].insert(name);
                        }
                        break;
                    }
                }
            }
            for pkg in &manifest.script_packages {
                mark_package_in_ancestors(&declared_sets, ancestors, pkg, &mut used);
            }
            if !self.production || track_non_prod_for_fix {
                let target = if self.production {
                    &mut non_prod_used
                } else {
                    &mut used
                };
                for tc in &manifest.tool_configs {
                    if !self.conventions.allows(&tc.convention) {
                        continue;
                    }
                    for bin in &tc.bins {
                        for &anc in ancestors {
                            if let Some(providers) = bin_maps[anc].get(bin.as_str()) {
                                for &name in providers {
                                    target[anc].insert(name);
                                }
                                break;
                            }
                        }
                    }
                    for pkg in &tc.packages {
                        mark_package_in_ancestors(&declared_sets, ancestors, pkg, target);
                    }
                }
            }
        }

        fn build_dep_index(
            manifest: &oxcruise_core::DeclaredManifest,
        ) -> FxHashMap<&str, Vec<usize>> {
            let mut dep_index: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
            for (idx, d) in manifest.deps.iter().enumerate() {
                if !d.peers.is_empty() {
                    dep_index.entry(d.name.as_str()).or_default().push(idx);
                }
            }
            dep_index
        }

        fn expand_peers<'a>(
            live: &mut FxHashSet<&'a str>,
            manifest: &'a oxcruise_core::DeclaredManifest,
            dep_index: &FxHashMap<&str, Vec<usize>>,
        ) {
            let mut queue: Vec<&'a str> = live.iter().copied().collect();
            while let Some(name) = queue.pop() {
                if let Some(indices) = dep_index.get(name) {
                    for &idx in indices {
                        for peer in &manifest.deps[idx].peers {
                            if live.insert(peer.as_str()) {
                                queue.push(peer.as_str());
                            }
                        }
                    }
                }
            }
        }

        let dep_indices: Vec<FxHashMap<&str, Vec<usize>>> =
            manifests.iter().map(build_dep_index).collect();

        // When collecting fixes, protect ancestor-declared packages (including hoisted `@types/*`
        // and hoisted peer dependencies) that a descendant workspace relies on, so neither `--fix`
        // nor `--production --fix` removes a root dependency that workspace code or tests still use.
        let mut fix_protected: Vec<FxHashSet<&str>> = if collect_fixes {
            vec![FxHashSet::default(); manifests.len()]
        } else {
            vec![]
        };
        if collect_fixes {
            for (i, ancestors) in ancestors_by_manifest.iter().enumerate() {
                let mut ws_live: FxHashSet<&str> = used[i].clone();
                if track_non_prod_for_fix {
                    ws_live.extend(non_prod_used[i].iter().copied());
                }
                expand_peers(&mut ws_live, &manifests[i], &dep_indices[i]);
                for &pkg in &ws_live {
                    if !declared_sets[i].contains(pkg)
                        || (track_non_prod_for_fix && non_prod_used[i].contains(pkg))
                    {
                        mark_package_in_ancestors(
                            &declared_sets,
                            ancestors,
                            pkg,
                            &mut fix_protected,
                        );
                    }
                    if ancestors.len() > 1
                        && let Some(types_pkg) = types_package_name(pkg)
                    {
                        for &anc in &ancestors[1..] {
                            if declared_sets[anc].contains(types_pkg.as_str()) {
                                fix_protected[anc].insert(pkg);
                                break;
                            }
                        }
                    }
                }
            }
        }

        for (i, manifest) in manifests.iter().enumerate() {
            let Some(first_module) = owner[i] else {
                continue;
            };
            // `@types/x` follows `x`, and a used package brings the peers it needs
            let dep_index = &dep_indices[i];
            let mut live = used[i].clone();
            expand_peers(&mut live, manifest, dep_index);
            let full_live = collect_fixes.then(|| {
                let mut merged = live.clone();
                if track_non_prod_for_fix {
                    merged.extend(non_prod_used[i].iter().copied());
                }
                merged.extend(fix_protected[i].iter().copied());
                expand_peers(&mut merged, manifest, dep_index);
                merged
            });
            let filters = [self.conventions.clone()];
            let active_convs: Vec<_> = conventions::active(manifest, &filters)
                .filter(|c| !c.uses.is_empty())
                .collect();
            let unused: Vec<bool> = manifest
                .deps
                .iter()
                .map(|d| {
                    !active_convs.iter().any(|c| c.matches_use(&d.name))
                        && self.sections.contains(&d.section)
                        && !live.contains(d.name.as_str())
                        && !types_target(&d.name).is_some_and(|t| live.contains(t.as_str()))
                        && !self
                            .ignore
                            .as_ref()
                            .is_some_and(|ignore| ignore.is_match(&d.name, &none))
                })
                .collect();
            // Under `--production --fix`, still report dependencies used only by tests/dev
            // entries, but withhold automatic removal so `--fix` never breaks tests or tooling.
            let fixable: Vec<bool> = if let Some(full) = &full_live {
                manifest
                    .deps
                    .iter()
                    .enumerate()
                    .map(|(k, d)| {
                        unused[k]
                            && !full.contains(d.name.as_str())
                            && !types_target(&d.name).is_some_and(|t| full.contains(t.as_str()))
                    })
                    .collect()
            } else {
                unused.clone()
            };
            let ranges = fix_ranges(&manifest.deps, &fixable);
            for (k, d) in manifest.deps.iter().enumerate() {
                if !unused[k] {
                    continue;
                }
                let fix = fixable[k]
                    .then_some(ranges[k])
                    .filter(|r| r.1 > r.0)
                    .map(|(s, e)| {
                        Fix::safe(manifest.rel_path.clone(), vec![(s, e, String::new())])
                    });
                cx.report_file(
                    first_module,
                    &manifest.rel_path,
                    d.loc,
                    format!(
                        "`{}` is in `{}` but nothing uses it",
                        d.name,
                        d.section.as_str()
                    ),
                    Some(std::borrow::Cow::Owned(format!(
                        "{}:{}",
                        d.section.as_str(),
                        d.name
                    ))),
                    fix,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use oxcruise_core::Loc;
    use oxcruise_resolve::scan_dependency_members;

    use super::*;

    /// Remove the unused dependencies (`unused[i]` for the i-th member) in one go.
    fn fixed(text: &str, unused: &[bool]) -> String {
        let deps: Vec<DeclaredDep> = scan_dependency_members(text)
            .into_iter()
            .map(|(section, name, start, end)| DeclaredDep {
                name,
                section,
                loc: Loc::default(),
                range: (start as u32, end as u32),
                peers: vec![],
                bins: vec![],
                installed: false,
            })
            .collect();
        assert_eq!(deps.len(), unused.len());
        let mut ranges: Vec<_> = fix_ranges(&deps, unused)
            .into_iter()
            .zip(unused)
            .filter(|(_, u)| **u)
            .map(|(r, _)| r)
            .collect();
        ranges.sort();
        for pair in ranges.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "overlap in {ranges:?}");
        }
        let mut out = text.to_string();
        for (s, e) in ranges.into_iter().rev() {
            out.replace_range(s as usize..e as usize, "");
        }
        out
    }

    fn names(json: &str) -> Vec<String> {
        let v: serde_json::Value =
            serde_json::from_str(json).unwrap_or_else(|e| panic!("not valid JSON ({e}): {json}"));
        v["dependencies"]
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_section_on_one_line_and_other_sections_stay_valid() {
        let text =
            r#"{"dependencies":{"a":"1","b":"1","c":"1"},"devDependencies":{"d":"1","e":"1"}}"#;
        let out = fixed(text, &[false, true, true, true, true]);
        assert_eq!(names(&out), ["a"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["devDependencies"].as_object().unwrap().is_empty());
    }
}
