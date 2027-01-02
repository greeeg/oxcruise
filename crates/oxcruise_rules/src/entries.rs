//! Entry points: the modules whose exports are public and from which "used" is decided.
//!
//! One [`EntrySet`] is computed per run, only when a rule asks for it, so the symbol rules
//! agree on it. A rule's own `entries` option adds to it for that rule alone.
//!
//! Declared entries come from the files each `package.json` publishes (`main`, `exports`, `bin`,
//! ..., mapped from the build output back to source), from the conventions of the tools the
//! package uses, from plugins, and from modules marked `oxcruise-ignore-file`.

use oxcruise_core::{DeclaredManifest, Graph, ModuleId, ModuleKind};
use oxcruise_graph::analyses::{BitSet, ExportUsage, Reach, export_usage};

use crate::conventions::{self, ConventionFilter};
use crate::meta::RuleMeta;
use crate::pattern::{Captures, PathPatterns, Role};
use crate::rules::UnusedModules;

#[derive(Debug, Clone)]
pub struct EntrySet {
    /// Source modules that no other module imports: nothing inside the project uses their
    /// exports, so they are the project's outermost layer.
    pub roots: BitSet,
    /// Production entries declared by a manifest, a convention, a plugin, or `oxcruise-ignore-file`.
    pub declared: BitSet,
    /// Entry points explicitly published by `package.json` (`main`, `module`, `types`, `bin`, `exports`).
    pub package_entries: BitSet,
    /// Dev/support entries declared by a convention or a plugin. Entry points in a normal run;
    /// excluded in `--production` mode.
    pub dev_declared: BitSet,
}

impl EntrySet {
    /// Production and dev declared entries.
    pub fn all_declared(&self) -> BitSet {
        let mut all = self.declared.clone();
        all.union_with(&self.dev_declared);
        all
    }

    /// Roots, production declared entries, and dev declared entries.
    pub fn all(&self) -> BitSet {
        let mut all = self.roots.clone();
        all.union_with(&self.declared);
        all.union_with(&self.dev_declared);
        all
    }
}

pub struct EntryInputs<'a> {
    pub manifests: &'a [DeclaredManifest],
    /// One filter per rule that asked for entries; a convention applies when any allows it.
    pub conventions: &'a [ConventionFilter],
    /// Globs from JS plugins, relative to the cruise root.
    pub plugin_entries: &'a [String],
    /// Dev entry globs from JS plugins, relative to the cruise root.
    pub plugin_dev_entries: &'a [String],
}

pub fn compute(graph: &Graph, inputs: &EntryInputs<'_>) -> EntrySet {
    let n = graph.module_count();
    let mut roots = BitSet::new(n);
    let mut declared = BitSet::new(n);
    let mut package_entries = BitSet::new(n);
    let mut dev_declared = BitSet::new(n);
    let none = Captures::default();
    let plugins = PathPatterns::new(inputs.plugin_entries, Role::Referencing).ok();
    let plugin_dev = PathPatterns::new(inputs.plugin_dev_entries, Role::Referencing).ok();

    for m in graph.module_ids() {
        let module = graph.module(m);
        if module.kind != ModuleKind::Local {
            continue;
        }
        if graph.in_sources(m).iter().all(|&from| from == m) {
            roots.insert(m.idx());
        }
        // `oxcruise-ignore-file` (unqualified or for `unused-modules`) keeps the module as an entry
        let kept = module
            .suppressed
            .iter()
            .any(|r| matches!(r.as_str(), "*" | UnusedModules::NAME));
        if kept
            || plugins
                .as_ref()
                .is_some_and(|p| p.is_match(&module.path, &none))
        {
            declared.insert(m.idx());
        }
        if plugin_dev
            .as_ref()
            .is_some_and(|p| p.is_match(&module.path, &none))
        {
            dev_declared.insert(m.idx());
        }
    }

    // source modules by the manifest that governs them
    let mut owned_by: Vec<Vec<ModuleId>> = vec![vec![]; inputs.manifests.len()];
    for m in graph.module_ids() {
        let module = graph.module(m);
        if module.kind == ModuleKind::Local
            && let Some(i) = module.manifest
        {
            owned_by[i as usize].push(m);
        }
    }

    // Whether manifest `i` has any descendant manifest nested under its `rel_dir`.
    // When it does, a glob rooted at `manifest.rel_dir` can match modules owned by a child
    // `package.json`, so it must be matched globally rather than restricted to `owned_by[i]`.
    let has_child_manifest: Vec<bool> = inputs
        .manifests
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let dir = m.rel_dir.as_str();
            inputs.manifests.iter().enumerate().any(|(j, other)| {
                j != i
                    && (dir.is_empty()
                        || other
                            .rel_dir
                            .strip_prefix(dir)
                            .is_some_and(|r| r.starts_with('/')))
            })
        })
        .collect();

    let mut global_prod_tool_globs: Vec<String> = vec![];
    let mut global_dev_tool_globs: Vec<String> = vec![];

    for (i, manifest) in inputs.manifests.iter().enumerate() {
        let owned = &owned_by[i];
        insert_manifest_package_entries(
            graph,
            manifest,
            owned,
            &mut package_entries,
            Some(&mut declared),
        );
        // Local replacement targets from a `"browser"` map stay reachable for dead-code rules
        // without becoming public package interface entries (`package_entries` / `package-exports`).
        for entry in &manifest.browser_entries {
            for path in source_candidates(manifest, entry) {
                if let Some(m) = graph.find(&path)
                    && graph.module(m).kind == ModuleKind::Local
                {
                    declared.insert(m.idx());
                    break;
                }
            }
        }
        // what the tools of the package load (pre-compiled patterns), and files named like programs
        let active: Vec<_> = conventions::active(manifest, inputs.conventions).collect();
        let prod_convs: Vec<_> = active
            .iter()
            .copied()
            .filter(|c| !c.entries.is_empty())
            .collect();
        let dev_convs: Vec<_> = active
            .iter()
            .copied()
            .filter(|c| !c.dev_entries.is_empty())
            .collect();
        let rel_dir = manifest.rel_dir.as_str();
        // entries discovered statically from tool configuration files
        let mut local_prod_globs: Vec<String> = vec![];
        let mut local_dev_globs: Vec<String> = vec![];
        for tc in &manifest.tool_configs {
            if !inputs.conventions.iter().any(|f| f.allows(&tc.convention)) {
                continue;
            }
            let is_prod = is_prod_tool_config(&tc.convention);
            for entry in &tc.entries {
                let full = join_rel_dir(&manifest.rel_dir, entry);
                if full.is_empty() {
                    continue;
                }
                if is_glob_pattern(&full) {
                    let stays_local = !has_child_manifest[i]
                        && !entry.starts_with("..")
                        && (rel_dir.is_empty()
                            || full
                                .strip_prefix(rel_dir)
                                .is_some_and(|r| r.starts_with('/')));
                    if stays_local {
                        if is_prod {
                            local_prod_globs.push(full);
                        } else {
                            local_dev_globs.push(full);
                        }
                    } else if is_prod {
                        global_prod_tool_globs.push(full);
                    } else {
                        global_dev_tool_globs.push(full);
                    }
                } else {
                    for candidate in tool_entry_candidates(&full) {
                        if let Some(m) = graph.find(&candidate)
                            && graph.module(m).kind == ModuleKind::Local
                        {
                            if is_prod {
                                declared.insert(m.idx());
                            } else {
                                dev_declared.insert(m.idx());
                            }
                            break;
                        }
                    }
                }
            }
        }
        let local_prod_pat = (!local_prod_globs.is_empty())
            .then(|| PathPatterns::new(&local_prod_globs, Role::Referencing).ok())
            .flatten();
        let local_dev_pat = (!local_dev_globs.is_empty())
            .then(|| PathPatterns::new(&local_dev_globs, Role::Referencing).ok())
            .flatten();
        if owned.len() > 256 {
            use rayon::prelude::*;
            // Combine globs across active conventions into a single deduplicated `PathPatterns`
            // (one `RegexSet` pass per file instead of N convention passes + N compilations).
            let merge_globs = |lists: &[&[String]]| -> Option<PathPatterns> {
                if lists.len() < 2 {
                    return None;
                }
                let mut globs: Vec<String> = Vec::new();
                for list in lists {
                    for g in *list {
                        if !g.starts_with('!') && !globs.contains(g) {
                            globs.push(g.clone());
                        }
                    }
                }
                // Only merge when no convention uses negated globs (negation is scoped per convention).
                if lists.iter().any(|l| l.iter().any(|g| g.starts_with('!'))) {
                    return None;
                }
                PathPatterns::new(&globs, Role::Referencing).ok()
            };
            let prod_lists: Vec<&[String]> =
                prod_convs.iter().map(|c| c.entries.as_slice()).collect();
            let dev_lists: Vec<&[String]> =
                dev_convs.iter().map(|c| c.dev_entries.as_slice()).collect();
            let merged_prod = merge_globs(&prod_lists);
            let merged_dev = merge_globs(&dev_lists);
            let flags: Vec<(usize, bool, bool)> = owned
                .par_iter()
                .filter_map(|&m| {
                    let module = graph.module(m);
                    let rel = strip_rel_dir(&module.path, rel_dir);
                    let is_prod = rel.is_some_and(|r| {
                        is_program_entry(r)
                            || match &merged_prod {
                                Some(pat) => pat.is_match(r, &none),
                                None => prod_convs.iter().any(|c| c.matches_entry(r)),
                            }
                    }) || local_prod_pat
                        .as_ref()
                        .is_some_and(|p| p.is_match(&module.path, &none));
                    let is_dev = rel.is_some_and(|r| match &merged_dev {
                        Some(pat) => pat.is_match(r, &none),
                        None => dev_convs.iter().any(|c| c.matches_dev_entry(r)),
                    }) || local_dev_pat
                        .as_ref()
                        .is_some_and(|p| p.is_match(&module.path, &none));
                    (is_prod || is_dev).then_some((m.idx(), is_prod, is_dev))
                })
                .collect();
            for (idx, is_prod, is_dev) in flags {
                if is_prod {
                    declared.insert(idx);
                }
                if is_dev {
                    dev_declared.insert(idx);
                }
            }
        } else {
            for &m in owned {
                let module = graph.module(m);
                if let Some(rel) = strip_rel_dir(&module.path, rel_dir) {
                    if is_program_entry(rel) || prod_convs.iter().any(|c| c.matches_entry(rel)) {
                        declared.insert(m.idx());
                    }
                    if dev_convs.iter().any(|c| c.matches_dev_entry(rel)) {
                        dev_declared.insert(m.idx());
                    }
                }
                if local_prod_pat
                    .as_ref()
                    .is_some_and(|p| p.is_match(&module.path, &none))
                {
                    declared.insert(m.idx());
                }
                if local_dev_pat
                    .as_ref()
                    .is_some_and(|p| p.is_match(&module.path, &none))
                {
                    dev_declared.insert(m.idx());
                }
            }
        }
    }
    if !global_prod_tool_globs.is_empty()
        && let Ok(p) = PathPatterns::new(&global_prod_tool_globs, Role::Referencing)
    {
        if graph.module_count() > 256 {
            use rayon::prelude::*;
            let hits: Vec<usize> = (0..graph.module_count())
                .into_par_iter()
                .filter(|&i| {
                    let module = graph.module(ModuleId(i as u32));
                    module.kind == ModuleKind::Local && p.is_match(&module.path, &none)
                })
                .collect();
            for idx in hits {
                declared.insert(idx);
            }
        } else {
            for m in graph.module_ids() {
                let module = graph.module(m);
                if module.kind == ModuleKind::Local && p.is_match(&module.path, &none) {
                    declared.insert(m.idx());
                }
            }
        }
    }
    if !global_dev_tool_globs.is_empty()
        && let Ok(p) = PathPatterns::new(&global_dev_tool_globs, Role::Referencing)
    {
        if graph.module_count() > 256 {
            use rayon::prelude::*;
            let hits: Vec<usize> = (0..graph.module_count())
                .into_par_iter()
                .filter(|&i| {
                    let module = graph.module(ModuleId(i as u32));
                    module.kind == ModuleKind::Local && p.is_match(&module.path, &none)
                })
                .collect();
            for idx in hits {
                dev_declared.insert(idx);
            }
        } else {
            for m in graph.module_ids() {
                let module = graph.module(m);
                if module.kind == ModuleKind::Local && p.is_match(&module.path, &none) {
                    dev_declared.insert(m.idx());
                }
            }
        }
    }
    EntrySet {
        roots,
        declared,
        package_entries,
        dev_declared,
    }
}

/// Compute only the `package.json` published entry points (`main`, `module`, `types`, `bin`,
/// `exports`) without running convention or tool-config entry matching.
pub fn package_entries(graph: &Graph, manifests: &[DeclaredManifest]) -> BitSet {
    let mut out = BitSet::new(graph.module_count());
    if manifests.is_empty() {
        return out;
    }
    let any_wildcard = manifests
        .iter()
        .any(|m| m.entry_files.iter().any(|e| e.contains('*')));
    let mut owned_by: Vec<Vec<ModuleId>> = if any_wildcard {
        vec![vec![]; manifests.len()]
    } else {
        vec![]
    };
    if any_wildcard {
        for m in graph.module_ids() {
            let module = graph.module(m);
            if module.kind == ModuleKind::Local
                && let Some(i) = module.manifest
            {
                owned_by[i as usize].push(m);
            }
        }
    }
    for (i, manifest) in manifests.iter().enumerate() {
        let owned = if any_wildcard {
            owned_by[i].as_slice()
        } else {
            &[]
        };
        insert_manifest_package_entries(graph, manifest, owned, &mut out, None);
    }
    out
}

fn compile_export_wildcards(patterns: &[String]) -> Option<regex::RegexSet> {
    let regexes: Vec<String> = patterns
        .iter()
        .map(|pat| {
            let mut out = String::with_capacity(pat.len() + 4);
            out.push('^');
            for (i, part) in pat.split('*').enumerate() {
                if i > 0 {
                    out.push_str(".*");
                }
                out.push_str(&regex::escape(part));
            }
            out.push('$');
            out
        })
        .collect();
    regex::RegexSet::new(regexes).ok()
}

fn insert_manifest_package_entries(
    graph: &Graph,
    manifest: &DeclaredManifest,
    owned: &[ModuleId],
    package_entries: &mut BitSet,
    mut declared: Option<&mut BitSet>,
) {
    // the files the package publishes
    for entry in &manifest.entry_files {
        for path in source_candidates(manifest, entry) {
            if let Some(m) = graph.find(&path)
                && graph.module(m).kind == ModuleKind::Local
            {
                if let Some(d) = declared.as_deref_mut() {
                    d.insert(m.idx());
                }
                package_entries.insert(m.idx());
                break;
            }
        }
    }
    // wildcard `exports`: Node subpath `*` spans nested directories including `/`
    let wildcards: Vec<String> = manifest
        .entry_files
        .iter()
        .filter(|e| e.contains('*'))
        .flat_map(|e| source_candidates(manifest, e))
        .collect();
    if !wildcards.is_empty()
        && let Some(p) = compile_export_wildcards(&wildcards)
    {
        for &m in owned {
            if p.is_match(&graph.module(m).path) {
                if let Some(d) = declared.as_deref_mut() {
                    d.insert(m.idx());
                }
                package_entries.insert(m.idx());
            }
        }
    }
}

/// Compute export usage and, when declared entry points exist, the set of modules reachable from
/// them. Imports from unreachable modules are ignored; when no declared entries exist, falls back
/// to `entries.roots`.
pub fn compute_usage(
    graph: &Graph,
    entries: &EntrySet,
    extra_declared: Option<&BitSet>,
    non_prod: Option<&BitSet>,
    include_entry_exports: bool,
) -> (ExportUsage, Option<BitSet>) {
    compute_usage_with_reached(
        graph,
        entries,
        extra_declared,
        non_prod,
        include_entry_exports,
        None,
    )
}

/// Like [`compute_usage`], optionally reusing a precomputed production reachability set
/// (`precomputed_reached`). When `precomputed_reached` is `Some`, skips the `Reach` BFS and
/// returns `(usage, None)` because the caller already owns/borrows the shared `BitSet`.
pub fn compute_usage_with_reached(
    graph: &Graph,
    entries: &EntrySet,
    extra_declared: Option<&BitSet>,
    non_prod: Option<&BitSet>,
    include_entry_exports: bool,
    precomputed_reached: Option<&BitSet>,
) -> (ExportUsage, Option<BitSet>) {
    let mut declared = if non_prod.is_some() {
        entries.declared.clone()
    } else {
        entries.all_declared()
    };
    if let Some(extra) = extra_declared {
        declared.union_with(extra);
    }
    if let Some(np) = non_prod {
        for m in np.iter() {
            declared.remove(m);
        }
    }
    if let Some(reached) = precomputed_reached {
        let seeds = if include_entry_exports {
            BitSet::new(graph.module_count())
        } else {
            declared
        };
        let usage = export_usage(graph, &seeds, &|m| !reached.contains(m.idx()));
        return (usage, None);
    }
    let starts: Vec<ModuleId> = declared.iter().map(|i| ModuleId(i as u32)).collect();
    if !starts.is_empty() {
        let mut reach = Reach::new(graph.module_count());
        if let Some(np) = non_prod {
            reach.run_excluding_targets(graph, &starts, np);
        } else {
            reach.run_all(graph, &starts);
        }
        let reached = reach.reached;
        let seeds = if include_entry_exports {
            BitSet::new(graph.module_count())
        } else {
            declared
        };
        let usage = export_usage(graph, &seeds, &|m| !reached.contains(m.idx()));
        (usage, Some(reached))
    } else {
        let mut roots = entries.roots.clone();
        if let Some(np) = non_prod {
            for m in np.iter() {
                roots.remove(m);
            }
        }
        let seeds = if include_entry_exports {
            BitSet::new(graph.module_count())
        } else {
            roots
        };
        let usage = if let Some(np) = non_prod {
            export_usage(graph, &seeds, &|m| np.contains(m.idx()))
        } else {
            export_usage(graph, &seeds, &|_| false)
        };
        (usage, None)
    }
}

/// Strip `rel_dir/` from `path` to get the manifest-relative path.
fn strip_rel_dir<'a>(path: &'a str, rel_dir: &str) -> Option<&'a str> {
    if rel_dir.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(rel_dir)?.strip_prefix('/')
    }
}

/// Matches `{src/,}{index,main,cli}.*` relative to a manifest directory without compiling a regex.
fn is_program_entry(rel: &str) -> bool {
    let file = rel.strip_prefix("src/").unwrap_or(rel);
    if file.contains('/') {
        return false;
    }
    let Some((stem, _)) = file.split_once('.') else {
        return false;
    };
    matches!(stem, "index" | "main" | "cli")
}

/// Build output directories, tried when the tsconfig does not say where the build goes.
const OUT_DIRS: &[&str] = &["dist", "build", "lib", "out", "esm", "cjs", "types"];

/// Where the source of the published file `entry` may be, as paths relative to the cruise root,
/// most likely first. `dist/index.js` maps to `src/index.ts`, `index.tsx`, ...
fn source_candidates(manifest: &DeclaredManifest, entry: &str) -> Vec<String> {
    let mut bases: Vec<String> = vec![entry.to_string()];
    let mut under = |dir: &str, rest: &str| {
        bases.push(if dir.is_empty() {
            rest.to_string()
        } else {
            format!("{dir}/{rest}")
        });
    };
    if let Some(out) = &manifest.out_dir
        && let Some(rest) = entry.strip_prefix(&format!("{out}/"))
    {
        under(manifest.root_dir.as_deref().unwrap_or(""), rest);
    }
    if let Some((first, rest)) = entry.split_once('/')
        && OUT_DIRS.contains(&first)
    {
        under("src", rest);
        under("", rest);
    }
    let prefix = if manifest.rel_dir.is_empty() {
        String::new()
    } else {
        format!("{}/", manifest.rel_dir)
    };
    let mut out: Vec<String> = vec![];
    for base in bases {
        for candidate in with_source_extensions(&base) {
            let full = format!("{prefix}{candidate}");
            if !out.contains(&full) {
                out.push(full);
            }
        }
    }
    out
}

/// `a/b.js` -> `a/b.js`, `a/b.ts`, `a/b.tsx`, `a/b.jsx`; `a/b.d.ts` -> `a/b.ts`, `a/b.tsx`.
fn with_source_extensions(path: &str) -> Vec<String> {
    const MAP: &[(&str, &[&str])] = &[
        (".d.mts", &[".mts"]),
        (".d.cts", &[".cts"]),
        (".d.ts", &[".ts", ".tsx"]),
        (".mjs", &[".mts"]),
        (".cjs", &[".cts"]),
        (".js", &[".ts", ".tsx", ".jsx"]),
    ];
    let mut out = vec![path.to_string()];
    if let Some((suffix, to)) = MAP.iter().find(|(s, _)| path.ends_with(s)) {
        let stem = &path[..path.len() - suffix.len()];
        out.extend(to.iter().map(|ext| format!("{stem}{ext}")));
    }
    out
}

const TOOL_EXTS: &[&str] = &[".ts", ".tsx", ".js", ".jsx", ".mts", ".mjs", ".cts", ".cjs"];

/// Build, bundler, framework, and schema config entries are production entries; test runners,
/// Storybook, and Babel config entries are dev/support entries skipped in `--production` mode.
fn is_prod_tool_config(convention: &str) -> bool {
    matches!(
        convention,
        "vite"
            | "webpack"
            | "rspack"
            | "next"
            | "astro"
            | "rollup"
            | "rolldown"
            | "tsup"
            | "tsdown"
            | "esbuild"
            | "angular"
            | "oclif"
            | "drizzle"
            | "wrangler"
    )
}

fn is_glob_pattern(s: &str) -> bool {
    s.contains(['*', '?', '{', '['])
}

/// Join `rel_dir` and `entry` and normalize `.`/`..` segments.
fn join_rel_dir(rel_dir: &str, entry: &str) -> String {
    let raw = if rel_dir.is_empty() {
        entry.to_string()
    } else {
        format!("{rel_dir}/{entry}")
    };
    let mut parts: Vec<&str> = vec![];
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// Candidate module paths for a concrete entry from a tool config: exact path, TS/JS source
/// extension swap, extensionless file (`src/setup` -> `src/setup.ts`), and directory index
/// (`src/setup` -> `src/setup/index.ts`).
fn tool_entry_candidates(path: &str) -> Vec<String> {
    let mut out = with_source_extensions(path);
    let has_known_ext = TOOL_EXTS.iter().any(|ext| path.ends_with(ext));
    if !has_known_ext {
        for ext in TOOL_EXTS {
            let c = format!("{path}{ext}");
            if !out.contains(&c) {
                out.push(c);
            }
        }
        for ext in TOOL_EXTS {
            let c = format!("{path}/index{ext}");
            if !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(entries: &[&str], dirs: (Option<&str>, Option<&str>)) -> DeclaredManifest {
        DeclaredManifest {
            rel_path: "package.json".into(),
            rel_dir: String::new(),
            name: None,
            deps: vec![],
            declared: vec![],
            entry_files: entries
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            browser_entries: vec![],
            has_ts_runtime_entry: false,
            out_dir: dirs.0.map(Into::into),
            root_dir: dirs.1.map(Into::into),
            script_bins: vec![],
            script_packages: vec![],
            tool_configs: vec![],
        }
    }

    #[test]
    fn build_output_maps_back_to_source() {
        let m = manifest(&[], (Some("build"), Some("lib")));
        let c = source_candidates(&m, "build/cli/main.js");
        assert_eq!(c[0], "build/cli/main.js");
        assert!(c.contains(&"lib/cli/main.ts".to_string()), "{c:?}");

        let m = manifest(&[], (None, None));
        let c = source_candidates(&m, "dist/index.d.mts");
        assert!(c.contains(&"src/index.mts".to_string()), "{c:?}");
        assert!(c.contains(&"index.mts".to_string()), "{c:?}");
        let c = source_candidates(&m, "src/index.ts");
        assert_eq!(c, ["src/index.ts"]);
    }

    #[test]
    fn manifests_in_subdirectories_prefix_their_candidates() {
        let mut m = manifest(&[], (None, None));
        m.rel_dir = "packages/a".into();
        let c = source_candidates(&m, "dist/index.js");
        assert!(c.contains(&"packages/a/src/index.ts".to_string()), "{c:?}");
    }

    #[test]
    fn export_wildcards_span_nested_directories() {
        let p = compile_export_wildcards(&["src/*.ts".to_string()]).unwrap();
        assert!(p.is_match("src/index.ts"));
        assert!(p.is_match("src/nested/index.ts"));
        assert!(!p.is_match("src/nested/index.js"));

        let q = compile_export_wildcards(&["src/*/index.ts".to_string()]).unwrap();
        assert!(q.is_match("src/a/index.ts"));
        assert!(q.is_match("src/a/b/index.ts"));
        assert!(!q.is_match("src/index.ts"));
    }
}
