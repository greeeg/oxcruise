use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Manifest;

#[derive(Debug, Clone)]
pub struct WorkspacePackage {
    pub name: String,
    /// Absolute directory.
    pub dir: PathBuf,
    /// Directory relative to the workspace root, `/`-separated.
    pub rel_dir: String,
}

/// Parsed `catalog:` and `catalogs:` maps from `pnpm-workspace.yaml`.
#[derive(Debug, Default, Clone)]
pub struct PnpmCatalogs {
    /// Default `catalog:` entries (`package_name -> version`).
    pub default: FxHashMap<String, String>,
    /// Named `catalogs:` entries (`catalog_name -> (package_name -> version)`).
    pub named: FxHashMap<String, FxHashMap<String, String>>,
}

impl PnpmCatalogs {
    /// Resolve a `catalog:` or `catalog:<name>` specifier for `pkg` to its catalog version.
    pub fn resolve<'a>(&'a self, pkg: &str, spec: &str) -> Option<&'a str> {
        let rest = spec.strip_prefix("catalog:")?;
        if rest.is_empty() || rest == "default" {
            self.default.get(pkg).map(String::as_str)
        } else {
            self.named.get(rest)?.get(pkg).map(String::as_str)
        }
    }
}

/// npm/yarn/bun `workspaces` and `pnpm-workspace.yaml` packages.
#[derive(Debug, Clone, Default)]
pub struct Workspace {
    pub packages: Vec<WorkspacePackage>,
    by_name: FxHashMap<String, usize>,
    by_dir: FxHashMap<PathBuf, usize>,
    pub catalogs: PnpmCatalogs,
}

impl Workspace {
    pub fn discover(root: &Path) -> Workspace {
        Self::discover_inner(root, None, None, None)
    }

    pub(crate) fn discover_seeded(
        root: &Path,
        cache: &crate::manifest::ManifestCache,
        threads: Option<usize>,
        pkg_json_dirs: Option<&[PathBuf]>,
    ) -> Workspace {
        Self::discover_inner(root, Some(cache), threads, pkg_json_dirs)
    }

    fn discover_inner(
        root: &Path,
        cache: Option<&crate::manifest::ManifestCache>,
        threads: Option<usize>,
        pkg_json_dirs: Option<&[PathBuf]>,
    ) -> Workspace {
        let overlay = cache.and_then(|c| c.overlay());
        let (patterns, catalogs) = workspace_patterns_and_catalogs(root, cache, overlay);
        if patterns.is_empty() {
            return Workspace {
                catalogs,
                ..Workspace::default()
            };
        }
        let (include, exclude) = build_sets(&patterns);
        let max_depth = patterns
            .iter()
            .map(|p| {
                if p.contains("**") {
                    8
                } else {
                    p.trim_matches('/').split('/').count()
                }
            })
            .max()
            .unwrap_or(1);

        let mut packages = if let (Some(dirs), None) = (pkg_json_dirs, overlay) {
            discover_from_pkg_json_dirs(root, dirs, max_depth, &include, &exclude, cache)
        } else if let Some(candidate_dirs) = try_expand_simple_patterns(root, &patterns, max_depth)
        {
            discover_from_candidate_dirs(root, &candidate_dirs, &include, &exclude, overlay, cache)
        } else {
            discover_with_walk_builder(root, max_depth, threads, &include, &exclude, overlay, cache)
        };
        // Also check deleted `package.json` files in overlay whose directories no longer exist on disk.
        if let Some(ov) = overlay {
            let mut seen: rustc_hash::FxHashSet<PathBuf> =
                packages.iter().map(|p| p.dir.clone()).collect();
            for del_path in &ov.deleted {
                if del_path.file_name().and_then(|s| s.to_str()) != Some("package.json") {
                    continue;
                }
                let Some(dir) = del_path.parent() else {
                    continue;
                };
                if dir == root || !dir.starts_with(root) || seen.contains(dir) {
                    continue;
                }
                let rel = crate::relative_to(root, dir);
                if !include.is_match(&rel) || exclude.is_match(&rel) {
                    continue;
                }
                if let Some(m) = Manifest::read_with_overlay(dir, Some(ov)) {
                    let name = m.name.clone().unwrap_or_else(|| rel.clone());
                    if let Some(c) = cache {
                        c.seed(m);
                    }
                    seen.insert(dir.to_path_buf());
                    packages.push(WorkspacePackage {
                        name,
                        dir: dir.to_path_buf(),
                        rel_dir: rel,
                    });
                }
            }
        }
        packages.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir));
        let mut by_name = FxHashMap::default();
        let mut by_dir = FxHashMap::default();
        for (i, p) in packages.iter().enumerate() {
            by_name.entry(p.name.clone()).or_insert(i);
            by_dir.insert(p.dir.clone(), i);
        }
        Workspace {
            packages,
            by_name,
            by_dir,
            catalogs,
        }
    }

    pub fn by_name(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// Index of the package that owns `path` (deepest directory wins).
    pub fn package_of(&self, path: &Path) -> Option<usize> {
        if self.by_dir.is_empty() {
            return None;
        }
        let path = crate::plain(path);
        for ancestor in path.ancestors() {
            if let Some(&idx) = self.by_dir.get(ancestor) {
                return Some(idx);
            }
        }
        None
    }
}

fn has_git_ancestor(dir: &Path) -> bool {
    dir.ancestors().any(|a| a.join(".git").exists())
}

fn discover_from_pkg_json_dirs(
    root: &Path,
    pkg_json_dirs: &[PathBuf],
    max_depth: usize,
    include: &GlobSet,
    exclude: &GlobSet,
    cache: Option<&crate::manifest::ManifestCache>,
) -> Vec<WorkspacePackage> {
    let mut seen: FxHashSet<&Path> = FxHashSet::default();
    let mut packages = Vec::new();
    for dir in pkg_json_dirs {
        if dir == root || !seen.insert(dir.as_path()) {
            continue;
        }
        let rel = crate::relative_to(root, dir);
        if rel.split('/').count() > max_depth {
            continue;
        }
        if !include.is_match(&rel) || exclude.is_match(&rel) {
            continue;
        }
        if let Some(m) = Manifest::read_with_overlay(dir, None) {
            let name = m.name.clone().unwrap_or_else(|| rel.clone());
            if let Some(c) = cache {
                c.seed(m);
            }
            packages.push(WorkspacePackage {
                name,
                dir: dir.clone(),
                rel_dir: rel,
            });
        }
    }
    packages
}

/// Fast segment-by-segment `std::fs::read_dir` expansion for simple workspace patterns (no `**`,
/// no brace expansion, no `.git` ancestor, and no wildcard pattern shallower than `max_depth`).
/// Returns `None` to fall back to `WalkBuilder`.
fn try_expand_simple_patterns(
    root: &Path,
    patterns: &[String],
    max_depth: usize,
) -> Option<Vec<PathBuf>> {
    if has_git_ancestor(root) {
        return None;
    }
    let mut positive: Vec<&str> = Vec::new();
    for p in patterns {
        if p.starts_with('!') {
            continue;
        }
        let p = p.trim_start_matches("./").trim_end_matches('/');
        if p.is_empty() || p.contains("**") || p.contains('\\') || p.contains('{') {
            return None;
        }
        if p.contains(['*', '?', '[']) && p.split('/').count() < max_depth {
            return None;
        }
        for seg in p.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return None;
            }
        }
        positive.push(p);
    }

    let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
    let mut out = Vec::new();
    for p in positive {
        let mut current = vec![root.to_path_buf()];
        for seg in p.split('/') {
            if seg == "node_modules" || seg == ".git" {
                current.clear();
                break;
            }
            if !seg.contains(['*', '?', '[']) {
                let mut next = Vec::with_capacity(current.len());
                for dir in current {
                    let child = dir.join(seg);
                    if std::fs::symlink_metadata(&child).is_ok_and(|m| m.file_type().is_dir()) {
                        next.push(child);
                    }
                }
                current = next;
            } else if seg == "*" {
                let mut next = Vec::new();
                for dir in current {
                    let Ok(rd) = std::fs::read_dir(&dir) else {
                        continue;
                    };
                    for entry in rd.flatten() {
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        if !ft.is_dir() {
                            continue;
                        }
                        let path = entry.path();
                        let Some(name) = path.file_name() else {
                            continue;
                        };
                        if name == "node_modules" || name == ".git" {
                            continue;
                        }
                        next.push(path);
                    }
                }
                current = next;
            } else {
                let Ok(matcher) = Glob::new(seg).map(|g| g.compile_matcher()) else {
                    current.clear();
                    break;
                };
                let mut next = Vec::new();
                for dir in current {
                    let Ok(rd) = std::fs::read_dir(&dir) else {
                        continue;
                    };
                    for entry in rd.flatten() {
                        let Ok(ft) = entry.file_type() else {
                            continue;
                        };
                        if !ft.is_dir() {
                            continue;
                        }
                        let path = entry.path();
                        let Some(name) = path.file_name() else {
                            continue;
                        };
                        if name == "node_modules" || name == ".git" {
                            continue;
                        }
                        if name.to_str().is_some_and(|s| matcher.is_match(s)) {
                            next.push(path);
                        }
                    }
                }
                current = next;
            }
            if current.is_empty() {
                break;
            }
        }
        for dir in current {
            if seen.insert(dir.clone()) {
                out.push(dir);
            }
        }
    }
    Some(out)
}

fn discover_from_candidate_dirs(
    root: &Path,
    candidate_dirs: &[PathBuf],
    include: &GlobSet,
    exclude: &GlobSet,
    overlay: Option<&crate::OverlayFs>,
    cache: Option<&crate::manifest::ManifestCache>,
) -> Vec<WorkspacePackage> {
    let mut packages = Vec::new();
    for dir in candidate_dirs {
        if dir == root {
            continue;
        }
        let rel = crate::relative_to(root, dir);
        if !include.is_match(&rel) || exclude.is_match(&rel) {
            continue;
        }
        if let Some(m) = Manifest::read_with_overlay(dir, overlay) {
            let name = m.name.clone().unwrap_or_else(|| rel.clone());
            if let Some(c) = cache {
                c.seed(m);
            }
            packages.push(WorkspacePackage {
                name,
                dir: dir.clone(),
                rel_dir: rel,
            });
        }
    }
    packages
}

fn discover_with_walk_builder(
    root: &Path,
    max_depth: usize,
    threads: Option<usize>,
    include: &GlobSet,
    exclude: &GlobSet,
    overlay: Option<&crate::OverlayFs>,
    cache: Option<&crate::manifest::ManifestCache>,
) -> Vec<WorkspacePackage> {
    let walk_threads = threads.unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            std::thread::available_parallelism().map_or(4, |n| n.get().min(4))
        } else {
            0
        }
    });
    let packages = std::sync::Mutex::new(vec![]);
    WalkBuilder::new(root)
        .standard_filters(false)
        .git_ignore(true)
        .threads(walk_threads)
        .max_depth(Some(max_depth))
        .filter_entry(|e| {
            let n = e.file_name();
            n != "node_modules" && n != ".git"
        })
        .build_parallel()
        .run(|| {
            Box::new(|entry| {
                let Ok(entry) = entry else {
                    return ignore::WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|t| t.is_dir()) || entry.path() == root {
                    return ignore::WalkState::Continue;
                }
                let rel = crate::relative_to(root, entry.path());
                if !include.is_match(&rel) || exclude.is_match(&rel) {
                    return ignore::WalkState::Continue;
                }
                if let Some(m) = Manifest::read_with_overlay(entry.path(), overlay) {
                    let name = m.name.clone().unwrap_or_else(|| rel.clone());
                    if let Some(c) = cache {
                        c.seed(m);
                    }
                    packages.lock().expect("poisoned").push(WorkspacePackage {
                        name,
                        dir: entry.path().to_path_buf(),
                        rel_dir: rel,
                    });
                }
                ignore::WalkState::Continue
            })
        });
    packages.into_inner().expect("poisoned")
}

fn workspace_patterns_and_catalogs(
    root: &Path,
    cache: Option<&crate::manifest::ManifestCache>,
    overlay: Option<&crate::OverlayFs>,
) -> (Vec<String>, PnpmCatalogs) {
    let mut out = vec![];
    let mut catalogs = PnpmCatalogs::default();
    if let Some(m) = Manifest::read_with_overlay(root, overlay) {
        match &m.workspaces {
            Some(serde_json::Value::Array(a)) => {
                out.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string)));
            }
            Some(serde_json::Value::Object(o)) => {
                if let Some(serde_json::Value::Array(a)) = o.get("packages") {
                    out.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string)));
                }
            }
            _ => {}
        }
        if let Some(c) = cache {
            c.seed(m);
        }
    }
    let pnpm_path = root.join("pnpm-workspace.yaml");
    let yaml_res = match overlay {
        Some(ov) => ov.read_to_string(&pnpm_path),
        None => std::fs::read_to_string(&pnpm_path),
    };
    if let Ok(yaml) = yaml_res {
        out.extend(pnpm_packages(&yaml));
        catalogs = pnpm_catalogs(&yaml);
        // pnpm 12 `include:` catalog files (relative YAML files inside the workspace root).
        let mut seen = FxHashSet::default();
        seen.insert(pnpm_path);
        let canon_root = std::fs::canonicalize(root).ok();
        merge_included_catalogs(
            root,
            canon_root.as_deref(),
            &yaml,
            overlay,
            &mut seen,
            &mut catalogs,
        );
    }
    (out, catalogs)
}

/// Resolve lexical relative `include:` paths from a `pnpm-workspace.yaml` (or included catalog
/// YAML) against `root`, rejecting absolute paths and `..` escapes outside `root`.
pub fn pnpm_include_paths_from_yaml(root: &Path, yaml: &str) -> Vec<PathBuf> {
    let plain_root = crate::simplify_path(root);
    let mut out = Vec::new();
    for rel in pnpm_includes(yaml) {
        if let Some(resolved) = resolve_contained_lexical(&plain_root, &rel) {
            out.push(resolved);
        }
    }
    out
}

/// Collect all transitive catalog YAML files referenced by `include:` starting from
/// `root/pnpm-workspace.yaml` (respecting workspace-root containment and `overlay`).
pub fn collect_pnpm_included_catalogs(
    root: &Path,
    overlay: Option<&crate::OverlayFs>,
) -> Vec<PathBuf> {
    let plain_root = crate::simplify_path(root);
    let pnpm_path = plain_root.join("pnpm-workspace.yaml");
    let yaml_res = match overlay {
        Some(ov) => ov.read_to_string(&pnpm_path),
        None => std::fs::read_to_string(&pnpm_path),
    };
    let Ok(yaml) = yaml_res else {
        return vec![];
    };
    let canon_root = std::fs::canonicalize(&plain_root).ok();
    let mut seen = FxHashSet::default();
    seen.insert(pnpm_path);
    let mut out = Vec::new();
    collect_included_rec(
        &plain_root,
        canon_root.as_deref(),
        &yaml,
        overlay,
        &mut seen,
        &mut out,
    );
    out
}

fn resolve_contained_lexical(plain_root: &Path, rel: &str) -> Option<PathBuf> {
    if Path::new(rel).is_absolute() {
        return None;
    }
    let mut resolved = plain_root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(p) => resolved.push(p),
            std::path::Component::ParentDir => {
                if resolved == plain_root || !resolved.pop() || !resolved.starts_with(plain_root) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(resolved)
}

/// Read a catalog YAML file inside `root` from `overlay` (when present) or from disk after
/// verifying canonical workspace-root containment and regular-file metadata.
pub fn read_contained_catalog_yaml(
    root: &Path,
    path: &Path,
    overlay: Option<&crate::OverlayFs>,
) -> Option<String> {
    let canon_root = std::fs::canonicalize(root).ok();
    read_contained_catalog_file(canon_root.as_deref(), path, overlay)
}

/// Read an included catalog file from `overlay` (when present) or from disk after verifying that
/// the canonical path stays inside `canon_root` and refers to a regular file (blocking symlinks
/// outside the workspace and non-regular files such as FIFOs/devices).
fn read_contained_catalog_file(
    canon_root: Option<&Path>,
    resolved: &Path,
    overlay: Option<&crate::OverlayFs>,
) -> Option<String> {
    if let Some(ov) = overlay
        && let Some(res) = ov.read_str(resolved)
    {
        return res.ok().map(str::to_string);
    }
    let canon_root = canon_root?;
    let canon = std::fs::canonicalize(resolved).ok()?;
    if !canon.starts_with(canon_root) {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() {
        return None;
    }
    std::fs::read_to_string(&canon).ok()
}

fn collect_included_rec(
    plain_root: &Path,
    canon_root: Option<&Path>,
    yaml: &str,
    overlay: Option<&crate::OverlayFs>,
    seen: &mut FxHashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    for rel in pnpm_includes(yaml) {
        let Some(resolved) = resolve_contained_lexical(plain_root, &rel) else {
            continue;
        };
        if !seen.insert(resolved.clone()) {
            continue;
        }
        out.push(resolved.clone());
        if let Some(inc_yaml) = read_contained_catalog_file(canon_root, &resolved, overlay) {
            collect_included_rec(plain_root, canon_root, &inc_yaml, overlay, seen, out);
        }
    }
}

fn merge_included_catalogs(
    root: &Path,
    canon_root: Option<&Path>,
    yaml: &str,
    overlay: Option<&crate::OverlayFs>,
    seen: &mut FxHashSet<PathBuf>,
    catalogs: &mut PnpmCatalogs,
) {
    let plain_root = crate::simplify_path(root);
    for rel in pnpm_includes(yaml) {
        let Some(resolved) = resolve_contained_lexical(&plain_root, &rel) else {
            continue;
        };
        if !seen.insert(resolved.clone()) {
            continue;
        }
        if let Some(inc_yaml) = read_contained_catalog_file(canon_root, &resolved, overlay) {
            let inc = pnpm_catalogs(&inc_yaml);
            for (k, v) in inc.default {
                catalogs.default.entry(k).or_insert(v);
            }
            for (cat, entries) in inc.named {
                let dst = catalogs.named.entry(cat).or_default();
                for (k, v) in entries {
                    dst.entry(k).or_insert(v);
                }
            }
            merge_included_catalogs(root, canon_root, &inc_yaml, overlay, seen, catalogs);
        }
    }
}

/// The `include:` list of `pnpm-workspace.yaml` (pnpm 12 catalog includes).
fn pnpm_includes(yaml: &str) -> Vec<String> {
    let mut out = vec![];
    let mut in_include = false;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(char::is_whitespace) && !trimmed.starts_with('-') {
            in_include = trimmed.starts_with("include:");
            continue;
        }
        if in_include && let Some(item) = trimmed.strip_prefix('-') {
            let item = item
                .split(" #")
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['"', '\'']);
            if !item.is_empty() {
                out.push(item.to_string());
            }
        }
    }
    out
}

/// Parse `catalog:` and `catalogs:` blocks from `pnpm-workspace.yaml`.
fn pnpm_catalogs(yaml: &str) -> PnpmCatalogs {
    enum Section {
        None,
        DefaultCatalog,
        NamedCatalogs,
    }
    let mut out = PnpmCatalogs::default();
    let mut section = Section::None;
    let mut current_catalog: Option<String> = None;

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        if indent == 0 {
            current_catalog = None;
            section = if trimmed == "catalog:" {
                Section::DefaultCatalog
            } else if trimmed == "catalogs:" {
                Section::NamedCatalogs
            } else {
                Section::None
            };
            continue;
        }
        match section {
            Section::None => {}
            Section::DefaultCatalog => {
                if let Some((k, v)) = parse_yaml_kv(trimmed) {
                    out.default.insert(k, v);
                }
            }
            Section::NamedCatalogs => {
                if indent <= 2 && trimmed.ends_with(':') {
                    let name = trimmed
                        .trim_end_matches(':')
                        .trim()
                        .trim_matches(['"', '\''])
                        .to_string();
                    current_catalog = Some(name);
                } else if let Some(ref cat) = current_catalog
                    && let Some((k, v)) = parse_yaml_kv(trimmed)
                {
                    out.named.entry(cat.clone()).or_default().insert(k, v);
                }
            }
        }
    }
    out
}

fn parse_yaml_kv(line: &str) -> Option<(String, String)> {
    let line = line.split(" #").next().unwrap_or(line).trim();
    let (k, v) = line.split_once(':')?;
    let k = k.trim().trim_matches(['"', '\'']);
    let v = v.trim().trim_matches(['"', '\'']);
    if k.is_empty() || v.is_empty() {
        return None;
    }
    Some((k.to_string(), v.to_string()))
}

/// The `packages:` list of `pnpm-workspace.yaml`. Only the plain block-list
/// form is supported, which is what pnpm documents.
fn pnpm_packages(yaml: &str) -> Vec<String> {
    let mut out = vec![];
    let mut in_packages = false;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(char::is_whitespace) && !trimmed.starts_with('-') {
            in_packages = trimmed.starts_with("packages:");
            continue;
        }
        if in_packages && let Some(item) = trimmed.strip_prefix('-') {
            let item = item
                .split(" #")
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['"', '\'']);
            if !item.is_empty() {
                out.push(item.to_string());
            }
        }
    }
    out
}

fn build_sets(patterns: &[String]) -> (GlobSet, GlobSet) {
    let (mut inc, mut exc) = (GlobSetBuilder::new(), GlobSetBuilder::new());
    for p in patterns {
        let (neg, p) = match p.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, p.as_str()),
        };
        let p = p.trim_start_matches("./").trim_end_matches('/');
        if let Ok(g) = Glob::new(p) {
            if neg {
                exc.add(g)
            } else {
                inc.add(g)
            };
        }
    }
    (
        inc.build().unwrap_or_else(|_| GlobSet::empty()),
        exc.build().unwrap_or_else(|_| GlobSet::empty()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pnpm_yaml() {
        let y = "packages:\n  - 'apps/*'\n  - \"packages/**\" # all\n  - '!**/test/**'\ncatalog:\n  x: 1\n";
        assert_eq!(
            pnpm_packages(y),
            vec!["apps/*", "packages/**", "!**/test/**"]
        );
    }

    #[test]
    fn workspace_fast_paths_match_walk_builder() {
        let root = std::env::temp_dir().join(format!(
            "oxcruise_ws_fast_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces": ["packages/*", "apps/web", "!packages/ignored"]}"#,
        )
        .unwrap();
        for (rel, name) in [
            ("packages/a", "@acme/a"),
            ("packages/b", "@acme/b"),
            ("packages/ignored", "@acme/ignored"),
            ("apps/web", "@acme/web"),
            ("node_modules/fake", "fake"),
        ] {
            let dir = root.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), format!(r#"{{"name": "{name}"}}"#)).unwrap();
        }

        let patterns = vec![
            "packages/*".to_string(),
            "apps/web".to_string(),
            "!packages/ignored".to_string(),
        ];
        let (inc, exc) = build_sets(&patterns);
        let mut expected = discover_with_walk_builder(&root, 2, Some(2), &inc, &exc, None, None);
        expected.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir));
        let expected_names: Vec<(&str, &str)> = expected
            .iter()
            .map(|p| (p.name.as_str(), p.rel_dir.as_str()))
            .collect();
        assert_eq!(
            expected_names,
            vec![
                ("@acme/web", "apps/web"),
                ("@acme/a", "packages/a"),
                ("@acme/b", "packages/b"),
            ]
        );

        // Fast path A: direct segment expansion via Workspace::discover
        let ws_direct = Workspace::discover(&root);
        let direct_names: Vec<(&str, &str)> = ws_direct
            .packages
            .iter()
            .map(|p| (p.name.as_str(), p.rel_dir.as_str()))
            .collect();
        assert_eq!(direct_names, expected_names);

        // Fast path B: pre-walked pkg_json_dirs
        let pkg_dirs = vec![
            root.clone(),
            root.join("packages/a"),
            root.join("packages/b"),
            root.join("packages/b"), // duplicate should be deduplicated
            root.join("packages/ignored"),
            root.join("apps/web"),
        ];
        let ws_seeded = Workspace::discover_inner(&root, None, Some(2), Some(&pkg_dirs));
        let seeded_names: Vec<(&str, &str)> = ws_seeded
            .packages
            .iter()
            .map(|p| (p.name.as_str(), p.rel_dir.as_str()))
            .collect();
        assert_eq!(seeded_names, expected_names);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_depth_workspace_patterns_match_walk_builder() {
        let root = std::env::temp_dir().join(format!(
            "oxcruise_ws_mixed_depth_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces": ["packages/*", "apps/*/*"]}"#,
        )
        .unwrap();
        for (rel, name) in [
            ("packages/a", "@acme/a"),
            ("packages/a/nested", "@acme/a-nested"),
            ("apps/web/client", "@acme/web-client"),
        ] {
            let dir = root.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), format!(r#"{{"name": "{name}"}}"#)).unwrap();
        }

        let patterns = vec!["packages/*".to_string(), "apps/*/*".to_string()];
        let (inc, exc) = build_sets(&patterns);
        let mut expected = discover_with_walk_builder(&root, 3, Some(2), &inc, &exc, None, None);
        expected.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir));
        let expected_names: Vec<(&str, &str)> = expected
            .iter()
            .map(|p| (p.name.as_str(), p.rel_dir.as_str()))
            .collect();

        let ws = Workspace::discover(&root);
        let actual_names: Vec<(&str, &str)> = ws
            .packages
            .iter()
            .map(|p| (p.name.as_str(), p.rel_dir.as_str()))
            .collect();
        assert_eq!(actual_names, expected_names);
        assert!(actual_names.contains(&("@acme/a-nested", "packages/a/nested")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pnpm_workspace_merges_included_catalog_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("catalogs")).unwrap();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\ninclude:\n  - catalogs/tools.yaml\n  - ../outside.yaml\ncatalog:\n  root-pkg: ^1.0.0\n",
        )
        .unwrap();
        std::fs::write(
            root.join("catalogs/tools.yaml"),
            "catalog:\n  root-pkg: ^0.1.0\n  my-tool: npm:real-tool@^2.0.0\ncatalogs:\n  react19:\n    react: ^19.0.0\n",
        )
        .unwrap();

        let ws = Workspace::discover(root);
        // Root catalog wins on conflicts; included default & named catalogs are merged.
        assert_eq!(ws.catalogs.resolve("root-pkg", "catalog:"), Some("^1.0.0"));
        assert_eq!(
            ws.catalogs.resolve("my-tool", "catalog:"),
            Some("npm:real-tool@^2.0.0")
        );
        assert_eq!(
            ws.catalogs.resolve("react", "catalog:react19"),
            Some("^19.0.0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn pnpm_included_catalog_blocks_symlink_escape_and_supports_overlay() {
        let outer = tempfile::tempdir().unwrap();
        let ws_root = outer.path().join("repo");
        std::fs::create_dir_all(ws_root.join("catalogs")).unwrap();
        std::fs::write(
            outer.path().join("outside.yaml"),
            "catalog:\n  leaked: ^1.0.0\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outer.path().join("outside.yaml"),
            ws_root.join("catalogs/link.yaml"),
        )
        .unwrap();
        std::fs::write(
            ws_root.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\ninclude:\n  - catalogs/link.yaml\n  - catalogs/overlay-only.yaml\n",
        )
        .unwrap();

        let ws = Workspace::discover(&ws_root);
        assert_eq!(ws.catalogs.resolve("leaked", "catalog:"), None);

        // Overlay-only included catalog still resolves even when not on disk.
        let mut overlay = crate::OverlayFs::default();
        let plain_root = crate::simplify_path(&ws_root);
        overlay.files.insert(
            plain_root.join("catalogs/overlay-only.yaml"),
            std::sync::Arc::from(b"catalog:\n  base-only: ^2.0.0\n".as_slice()),
        );
        let (_, catalogs_ov) = workspace_patterns_and_catalogs(&ws_root, None, Some(&overlay));
        assert_eq!(catalogs_ov.resolve("leaked", "catalog:"), None);
        assert_eq!(catalogs_ov.resolve("base-only", "catalog:"), Some("^2.0.0"));
    }
}
