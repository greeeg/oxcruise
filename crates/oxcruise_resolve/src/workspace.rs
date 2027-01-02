use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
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
            self.default
                .get(pkg)
                .or_else(|| self.named.get("default").and_then(|m| m.get(pkg)))
                .map(String::as_str)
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
    /// Minimum encoded byte length among `by_dir` keys (`usize::MAX` when empty).
    min_dir_len: usize,
    /// Bitmask of encoded byte lengths `< 128` present in `by_dir`.
    dir_len_mask: u128,
    /// Whether any `by_dir` key has encoded byte length `>= 128`.
    has_long_dir: bool,
    /// True when every `by_dir` key is already path-normalized (no redundant separators or `.`),
    /// allowing raw byte-length filtering on normalized query paths.
    use_len_filter: bool,
    pub catalogs: PnpmCatalogs,
    /// Package names referenced in `pnpm-workspace.yaml` `overrides:` or `patchedDependencies:`.
    pub install_packages: Vec<String>,
}

impl Workspace {
    pub fn discover(root: &Path) -> Self {
        Self::discover_inner(root, None, None, None)
    }

    pub(crate) fn discover_seeded(
        root: &Path,
        cache: &crate::manifest::ManifestCache,
        threads: Option<usize>,
        pkg_json_dirs: Option<&[PathBuf]>,
    ) -> Self {
        Self::discover_inner(root, Some(cache), threads, pkg_json_dirs)
    }

    fn discover_inner(
        root: &Path,
        cache: Option<&crate::manifest::ManifestCache>,
        threads: Option<usize>,
        pkg_json_dirs: Option<&[PathBuf]>,
    ) -> Self {
        let overlay = cache.and_then(|c| c.overlay());
        let (patterns, catalogs, install_packages) =
            workspace_patterns_and_catalogs(root, cache, overlay);
        if patterns.is_empty() {
            return Self {
                catalogs,
                install_packages,
                ..Self::default()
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
        let mut min_dir_len = usize::MAX;
        let mut dir_len_mask = 0u128;
        let mut has_long_dir = false;
        let mut use_len_filter = true;
        for (i, p) in packages.iter().enumerate() {
            by_name.entry(p.name.clone()).or_insert(i);
            let dir_bytes = p.dir.as_os_str().as_encoded_bytes();
            if !is_plain_normalized_bytes(dir_bytes) {
                use_len_filter = false;
            }
            let len = dir_bytes.len();
            if len < min_dir_len {
                min_dir_len = len;
            }
            if len < 128 {
                dir_len_mask |= 1u128 << len;
            } else {
                has_long_dir = true;
            }
            by_dir.insert(p.dir.clone(), i);
        }
        Self {
            packages,
            by_name,
            by_dir,
            min_dir_len,
            dir_len_mask,
            has_long_dir,
            use_len_filter,
            catalogs,
            install_packages,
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
        let filter =
            self.use_len_filter && is_plain_normalized_bytes(path.as_os_str().as_encoded_bytes());
        for ancestor in path.ancestors() {
            if filter {
                let len = ancestor.as_os_str().as_encoded_bytes().len();
                if len < self.min_dir_len {
                    break;
                }
                if len < 128 {
                    if (self.dir_len_mask & (1u128 << len)) == 0 {
                        continue;
                    }
                } else if !self.has_long_dir {
                    continue;
                }
            }
            if let Some(&idx) = self.by_dir.get(ancestor) {
                return Some(idx);
            }
        }
        None
    }
}

/// Whether raw encoded path bytes contain no redundant separators or `.` components so
/// `Path::ancestors` byte lengths agree with Rust `Path` equality.
#[inline]
fn is_plain_normalized_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    #[cfg(unix)]
    {
        if bytes.len() > 1 && bytes.ends_with(b"/") {
            return false;
        }
        if bytes == b"." || bytes.starts_with(b"./") {
            return false;
        }
        for i in 0..bytes.len() {
            if bytes[i] == b'/' {
                match bytes.get(i + 1) {
                    Some(b'/') => return false,
                    Some(b'.') if matches!(bytes.get(i + 2), None | Some(b'/')) => {
                        return false;
                    }
                    _ => {}
                }
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        if bytes.contains(&b'/') {
            return false;
        }
        if bytes == b"." || bytes.starts_with(b".\\") {
            return false;
        }
        for i in 0..bytes.len() {
            if bytes[i] == b'\\' {
                match bytes.get(i + 1) {
                    Some(b'\\') => return false,
                    Some(b'.') if matches!(bytes.get(i + 2), None | Some(b'\\')) => {
                        return false;
                    }
                    _ => {}
                }
            }
        }
        true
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
/// no brace expansion, and no wildcard pattern shallower than `max_depth`), respecting `.gitignore`
/// files under `root` when inside a git repository. Returns `None` to fall back to `WalkBuilder`.
fn try_expand_simple_patterns(
    root: &Path,
    patterns: &[String],
    max_depth: usize,
) -> Option<Vec<PathBuf>> {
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

    let in_git = has_git_ancestor(root);
    // Lazily loaded `.gitignore` per traversed directory (`None` = no `.gitignore` or empty).
    let mut gi_cache: FxHashMap<PathBuf, Option<Gitignore>> = FxHashMap::default();
    let load_gi = |dir: &Path, cache: &mut FxHashMap<PathBuf, Option<Gitignore>>| -> Option<()> {
        if !in_git || cache.contains_key(dir) {
            return Some(());
        }
        if dir != root && std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            return None;
        }
        let gi_path = dir.join(".gitignore");
        let gi = match std::fs::symlink_metadata(&gi_path) {
            Ok(meta) if meta.file_type().is_symlink() => return None,
            Ok(meta) if meta.file_type().is_file() => {
                let mut b = GitignoreBuilder::new(dir);
                let _ = b.add(&gi_path);
                b.build().ok().filter(|g| !g.is_empty())
            }
            _ => None,
        };
        cache.insert(dir.to_path_buf(), gi);
        Some(())
    };
    let is_gitignored =
        |path: &Path, parent: &Path, cache: &FxHashMap<PathBuf, Option<Gitignore>>| -> bool {
            if !in_git {
                return false;
            }
            let mut cur = Some(parent);
            while let Some(dir) = cur {
                if let Some(Some(gi)) = cache.get(dir) {
                    match gi.matched(path, true) {
                        ignore::Match::Ignore(_) => return true,
                        ignore::Match::Whitelist(_) => return false,
                        ignore::Match::None => {}
                    }
                }
                if dir == root {
                    break;
                }
                cur = dir.parent();
            }
            false
        };

    load_gi(root, &mut gi_cache)?;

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
                    load_gi(&dir, &mut gi_cache)?;
                    let child = dir.join(seg);
                    if std::fs::symlink_metadata(&child).is_ok_and(|m| m.file_type().is_dir())
                        && !is_gitignored(&child, &dir, &gi_cache)
                    {
                        next.push(child);
                    }
                }
                current = next;
            } else if seg == "*" {
                let mut next = Vec::new();
                for dir in current {
                    load_gi(&dir, &mut gi_cache)?;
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
                        if !is_gitignored(&path, &dir, &gi_cache) {
                            next.push(path);
                        }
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
                    load_gi(&dir, &mut gi_cache)?;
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
                        if name.to_str().is_some_and(|s| matcher.is_match(s))
                            && !is_gitignored(&path, &dir, &gi_cache)
                        {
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
) -> (Vec<String>, PnpmCatalogs, Vec<String>) {
    let mut out = vec![];
    let mut catalogs = PnpmCatalogs::default();
    let mut install_packages = vec![];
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
        None => crate::manifest::read_regular_to_string_capped_io(&pnpm_path),
    };
    if let Ok(yaml) = yaml_res {
        out.extend(pnpm_packages(&yaml));
        catalogs = pnpm_catalogs(&yaml);
        install_packages = pnpm_install_override_packages(&yaml);
        // pnpm 12 `include:` catalog files (relative YAML files inside the workspace root).
        let canon_root = std::fs::canonicalize(root).ok();
        merge_included_catalogs(root, canon_root.as_deref(), &yaml, overlay, &mut catalogs);
    }
    (out, catalogs, install_packages)
}

/// Resolve lexical relative `include:` catalog paths from a `pnpm-workspace.yaml` against `root`,
/// rejecting absolute paths and `..` escapes outside `root`. Also includes any workspace-contained
/// symlink target so diff tracking sees target-only edits.
pub fn pnpm_include_paths_from_yaml(root: &Path, yaml: &str) -> Vec<PathBuf> {
    let plain_root = crate::simplify_path(root);
    let canon_root = std::fs::canonicalize(&plain_root).ok();
    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    for inc in pnpm_includes(yaml) {
        let Some(resolved) = resolve_contained_lexical(&plain_root, &inc.path) else {
            continue;
        };
        if seen.insert(resolved.clone()) {
            out.push(resolved.clone());
        }
        if let Some(target) = resolve_contained_symlink_target(canon_root.as_deref(), &resolved)
            && seen.insert(target.clone())
        {
            out.push(target);
        }
    }
    out
}

/// Collect all catalog YAML files referenced by `include:` in `root/pnpm-workspace.yaml`
/// (including workspace-contained symlink targets, respecting workspace-root containment and
/// `overlay`).
pub fn collect_pnpm_included_catalogs(
    root: &Path,
    overlay: Option<&crate::OverlayFs>,
) -> Vec<PathBuf> {
    let plain_root = crate::simplify_path(root);
    let pnpm_path = plain_root.join("pnpm-workspace.yaml");
    let yaml_res = match overlay {
        Some(ov) => ov.read_to_string(&pnpm_path),
        None => crate::manifest::read_regular_to_string_capped_io(&pnpm_path),
    };
    let Ok(yaml) = yaml_res else {
        return vec![];
    };
    pnpm_include_paths_from_yaml(&plain_root, &yaml)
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

/// Resolve a symlinked catalog path to its canonical workspace-contained target (including when
/// the target was deleted in the working tree and only exists in a git Base overlay).
fn resolve_contained_symlink_target(canon_root: Option<&Path>, resolved: &Path) -> Option<PathBuf> {
    let canon_root = canon_root?;
    if let Ok(canon) = std::fs::canonicalize(resolved) {
        if canon.starts_with(canon_root) {
            return Some(crate::simplify_path(&canon));
        }
        return None;
    }
    resolve_dangling_symlink_contained(canon_root, resolved)
}

fn resolve_dangling_symlink_contained(canon_root: &Path, resolved: &Path) -> Option<PathBuf> {
    let link_target = std::fs::read_link(resolved).ok()?;
    let parent_canon = std::fs::canonicalize(resolved.parent()?).ok()?;
    if !parent_canon.starts_with(canon_root) {
        return None;
    }
    let joined = if link_target.is_absolute() {
        crate::simplify_path(&link_target)
    } else {
        let mut out = parent_canon;
        for comp in link_target.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(p) => out.push(p),
                std::path::Component::ParentDir => {
                    if !out.pop() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        out
    };
    let canon_root_plain = crate::simplify_path(canon_root);
    let joined_plain = crate::simplify_path(&joined);
    if joined_plain.starts_with(&canon_root_plain) {
        Some(joined_plain)
    } else {
        None
    }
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
    if let Ok(canon) = std::fs::canonicalize(resolved) {
        if !canon.starts_with(canon_root) {
            return None;
        }
        if let Some(ov) = overlay
            && let Some(res) = ov.read_str(&canon)
        {
            return res.ok().map(str::to_string);
        }
        return crate::manifest::read_regular_to_string_capped_io(&canon).ok();
    }
    // Dangling symlink on disk (e.g. target deleted in working tree but present in Base overlay).
    if let Some(ov) = overlay
        && let Some(target) = resolve_dangling_symlink_contained(canon_root, resolved)
        && let Some(res) = ov.read_str(&target)
    {
        return res.ok().map(str::to_string);
    }
    None
}

fn merge_included_catalogs(
    root: &Path,
    canon_root: Option<&Path>,
    yaml: &str,
    overlay: Option<&crate::OverlayFs>,
    catalogs: &mut PnpmCatalogs,
) {
    let plain_root = crate::simplify_path(root);
    let pnpm_path = plain_root.join("pnpm-workspace.yaml");
    for entry in pnpm_includes(yaml) {
        let Some(resolved) = resolve_contained_lexical(&plain_root, &entry.path) else {
            continue;
        };
        if resolved == pnpm_path {
            continue;
        }
        if let Some(inc_yaml) = read_contained_catalog_file(canon_root, &resolved, overlay) {
            let inc = pnpm_catalogs(&inc_yaml);
            if entry.catalog {
                for (k, v) in inc.default {
                    catalogs.default.entry(k).or_insert(v);
                }
            }
            if entry.catalogs {
                for (cat, entries) in inc.named {
                    let dst = catalogs.named.entry(cat).or_default();
                    for (k, v) in entries {
                        dst.entry(k).or_insert(v);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PnpmInclude {
    path: String,
    catalog: bool,
    catalogs: bool,
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    let trimmed = s.trim_start();
    let bytes = trimmed.as_bytes();
    let mut quote: u8 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if quote == b'"' && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if quote == b'\'' && b == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = b,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                return trimmed[..i].trim_end();
            }
            _ => {}
        }
        i += 1;
    }
    trimmed.trim_end()
}

fn split_yaml_mapping_key_val(line: &str) -> Option<(String, &str)> {
    let line = line.trim();
    if let Some(q @ ('"' | '\'')) = line.chars().next() {
        let bytes = line.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            if q == '"' && bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if q == '\'' && bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            if bytes[i] == q as u8 {
                let key = &line[1..i];
                let after = line[i + 1..].trim_start();
                let val = after.strip_prefix(':')?;
                return Some((key.to_string(), val));
            }
            i += 1;
        }
        return None;
    }
    let bytes = line.as_bytes();
    let colon = bytes.iter().enumerate().find_map(|(i, &b)| {
        (b == b':' && bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace)).then_some(i)
    })?;
    Some((line[..colon].trim().to_string(), &line[colon + 1..]))
}

fn record_include_section(inc: &mut PnpmInclude, section: &str) {
    match section.trim().trim_matches(['"', '\'']) {
        "catalog" => inc.catalog = true,
        "catalogs" => inc.catalogs = true,
        _ => {}
    }
}

/// The `include:` mapping of `pnpm-workspace.yaml` (pnpm 12.15+ catalog includes):
/// ```yaml
/// include:
///   ./catalogs/tools.yaml: [catalog, catalogs]
///   ./catalogs/block.yaml:
///     - catalog
/// ```
/// Only entries selecting `catalog` and/or `catalogs` are returned.
fn pnpm_includes(yaml: &str) -> Vec<PnpmInclude> {
    let mut out = vec![];
    let mut in_include = false;
    let mut current: Option<PnpmInclude> = None;

    let flush = |cur: &mut Option<PnpmInclude>, out: &mut Vec<PnpmInclude>| {
        if let Some(inc) = cur.take()
            && !inc.path.is_empty()
            && (inc.catalog || inc.catalogs)
        {
            out.push(inc);
        }
    };

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        if indent == 0 {
            flush(&mut current, &mut out);
            in_include = strip_yaml_inline_comment(trimmed) == "include:";
            continue;
        }
        if !in_include {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix('-') {
            if let Some(cur) = current.as_mut() {
                let sec = strip_yaml_inline_comment(item);
                record_include_section(cur, sec);
            }
            continue;
        }
        flush(&mut current, &mut out);
        if let Some((path, raw_val)) = split_yaml_mapping_key_val(trimmed) {
            let val = strip_yaml_inline_comment(raw_val);
            if val.is_empty() {
                current = Some(PnpmInclude {
                    path,
                    catalog: false,
                    catalogs: false,
                });
            } else if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let mut inc = PnpmInclude {
                    path,
                    catalog: false,
                    catalogs: false,
                };
                for part in inner.split(',') {
                    record_include_section(&mut inc, part);
                }
                if !inc.path.is_empty() && (inc.catalog || inc.catalogs) {
                    out.push(inc);
                }
            }
        }
    }
    flush(&mut current, &mut out);
    out
}

/// Parse `catalog:` (flat or grouped `entries:`) and `catalogs:` blocks from `pnpm-workspace.yaml`.
fn pnpm_catalogs(yaml: &str) -> PnpmCatalogs {
    enum Section {
        None,
        DefaultCatalog,
        NamedCatalogs,
    }
    let mut out = PnpmCatalogs::default();
    let mut section = Section::None;
    let mut current_catalog: Option<String> = None;
    let mut grouped_default_entries: Option<FxHashMap<String, String>> = None;
    let mut in_default_entries = false;
    let mut in_default_entries_flow = false;
    let mut default_entries_indent: usize = 0;

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        if indent == 0 {
            current_catalog = None;
            in_default_entries = false;
            in_default_entries_flow = false;
            section = if strip_yaml_inline_comment(trimmed) == "catalog:" {
                Section::DefaultCatalog
            } else if strip_yaml_inline_comment(trimmed) == "catalogs:" {
                Section::NamedCatalogs
            } else {
                Section::None
            };
            continue;
        }
        match section {
            Section::None => {}
            Section::DefaultCatalog => {
                let line = strip_yaml_inline_comment(trimmed);
                if in_default_entries_flow {
                    let entries = grouped_default_entries.get_or_insert_with(FxHashMap::default);
                    let (chunk, closed) = split_before_flow_close(line);
                    for entry in split_yaml_flow_entries(chunk) {
                        if let Some((k, v)) = parse_yaml_kv(entry) {
                            entries.insert(k, v);
                        }
                    }
                    if closed {
                        in_default_entries_flow = false;
                    }
                    continue;
                }
                if in_default_entries && indent <= default_entries_indent {
                    in_default_entries = false;
                }
                if !in_default_entries
                    && let Some(rest) = line.strip_prefix("entries:")
                    && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    let val = rest.trim();
                    if val.is_empty() {
                        in_default_entries = true;
                        default_entries_indent = indent;
                        grouped_default_entries.get_or_insert_with(FxHashMap::default);
                        continue;
                    } else if let Some(after_brace) = val.strip_prefix('{') {
                        let entries =
                            grouped_default_entries.get_or_insert_with(FxHashMap::default);
                        let (chunk, closed) = split_before_flow_close(after_brace);
                        for entry in split_yaml_flow_entries(chunk) {
                            if let Some((k, v)) = parse_yaml_kv(entry) {
                                entries.insert(k, v);
                            }
                        }
                        if !closed {
                            in_default_entries_flow = true;
                        }
                        continue;
                    }
                }
                if in_default_entries {
                    if let Some((k, v)) = parse_yaml_kv(trimmed)
                        && let Some(entries) = grouped_default_entries.as_mut()
                    {
                        entries.insert(k, v);
                    }
                } else if let Some((k, v)) = parse_yaml_kv(trimmed) {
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
    if let Some(entries) = grouped_default_entries {
        out.default = entries;
    }
    out
}

fn push_override_kv(k: &str, v: &str, dst: &mut Vec<String>) {
    if let Some(pkg) = crate::manifest::extract_override_key_package(k) {
        dst.push(pkg);
    }
    if let Some(dep_ref) = v.strip_prefix('$')
        && let Some(pkg) = oxcruise_core::bare_package_name(dep_ref)
    {
        dst.push(pkg);
    }
}

/// Scan a YAML flow mapping slice for the closing `}` that brings `depth` to 0, respecting quotes
/// and nested `{ ... }` mappings. Returns the slice before that `}` and whether it closed.
fn scan_yaml_flow_close<'a>(s: &'a str, depth: &mut usize) -> (&'a str, bool) {
    let bytes = s.as_bytes();
    let mut quote: u8 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if quote == b'"' && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if quote == b'\'' && b == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = b,
            b'{' => *depth += 1,
            b'}' => {
                *depth = depth.saturating_sub(1);
                if *depth == 0 {
                    return (&s[..i], true);
                }
            }
            _ => {}
        }
        i += 1;
    }
    (s, false)
}

/// Split a YAML flow mapping line at the matching unquoted `}`, returning the slice before it and
/// whether a closing `}` was found.
fn split_before_flow_close(s: &str) -> (&str, bool) {
    let mut depth = 1usize;
    scan_yaml_flow_close(s, &mut depth)
}

/// Split comma-separated entries inside a YAML flow mapping (`{ a: "1", b: "2" }`), ignoring
/// commas inside quotes or nested `{ ... }` mappings.
fn split_yaml_flow_entries(inner: &str) -> Vec<&str> {
    let bytes = inner.as_bytes();
    let mut out = Vec::new();
    let mut quote: u8 = 0;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if quote == b'"' && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if quote == b'\'' && b == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => quote = b,
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                let part = inner[start..i].trim();
                if !part.is_empty() {
                    out.push(part);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

#[derive(Clone, Copy)]
enum OverrideSection {
    None,
    Overrides,
    PatchedDependencies,
}

fn parse_top_flow_mapping(
    section: OverrideSection,
    inner: &str,
    flat_overrides: &mut Vec<String>,
    grouped_overrides: &mut Option<Vec<String>>,
    patched: &mut Vec<String>,
) {
    for entry in split_yaml_flow_entries(inner) {
        match section {
            OverrideSection::None => {}
            OverrideSection::Overrides => {
                if let Some((k, raw_v)) = split_yaml_mapping_key_val(entry) {
                    let v = raw_v.trim();
                    if k == "rules"
                        && let Some(after_brace) = v.strip_prefix('{')
                    {
                        let dst = grouped_overrides.get_or_insert_with(Vec::new);
                        let (chunk, _) = split_before_flow_close(after_brace);
                        for rule_entry in split_yaml_flow_entries(chunk) {
                            if let Some((rk, rv)) = parse_yaml_kv(rule_entry) {
                                push_override_kv(&rk, &rv, dst);
                            }
                        }
                        continue;
                    }
                    let v = v.trim_matches(['"', '\'']);
                    if !k.is_empty() && !v.is_empty() {
                        push_override_kv(&k, v, flat_overrides);
                    }
                }
            }
            OverrideSection::PatchedDependencies => {
                if let Some((k, _)) = parse_yaml_kv(entry)
                    && let Some(pkg) = crate::manifest::extract_override_key_package(&k)
                {
                    patched.push(pkg);
                }
            }
        }
    }
}

/// Extract package names referenced by `overrides:` (flat or grouped `rules:`) and
/// `patchedDependencies:` in `pnpm-workspace.yaml`.
fn pnpm_install_override_packages(yaml: &str) -> Vec<String> {
    let mut section = OverrideSection::None;
    let mut top_flow: Option<(OverrideSection, String, usize)> = None;
    let mut in_override_rules = false;
    let mut in_override_rules_flow = false;
    let mut override_rules_indent = 0usize;
    let mut flat_overrides = Vec::new();
    let mut grouped_overrides: Option<Vec<String>> = None;
    let mut patched = Vec::new();

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((flow_sec, mut buf, mut depth)) = top_flow.take() {
            let line = strip_yaml_inline_comment(trimmed);
            let (chunk, closed) = scan_yaml_flow_close(line, &mut depth);
            if !chunk.is_empty() {
                if !buf.is_empty() {
                    buf.push(' ');
                }
                buf.push_str(chunk);
            }
            if closed {
                parse_top_flow_mapping(
                    flow_sec,
                    &buf,
                    &mut flat_overrides,
                    &mut grouped_overrides,
                    &mut patched,
                );
            } else {
                top_flow = Some((flow_sec, buf, depth));
            }
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        if indent == 0 {
            in_override_rules = false;
            in_override_rules_flow = false;
            section = OverrideSection::None;
            let line = strip_yaml_inline_comment(trimmed);
            if let Some((key, raw_val)) = split_yaml_mapping_key_val(line) {
                let target = match key.as_str() {
                    "overrides" => OverrideSection::Overrides,
                    "patchedDependencies" => OverrideSection::PatchedDependencies,
                    _ => OverrideSection::None,
                };
                if !matches!(target, OverrideSection::None) {
                    let val = raw_val.trim();
                    if val.is_empty() {
                        section = target;
                    } else if let Some(after_brace) = val.strip_prefix('{') {
                        let mut depth = 1usize;
                        let (chunk, closed) = scan_yaml_flow_close(after_brace, &mut depth);
                        if closed {
                            parse_top_flow_mapping(
                                target,
                                chunk,
                                &mut flat_overrides,
                                &mut grouped_overrides,
                                &mut patched,
                            );
                        } else {
                            top_flow = Some((target, chunk.to_string(), depth));
                        }
                    }
                }
            }
            continue;
        }
        match section {
            OverrideSection::None => {}
            OverrideSection::Overrides => {
                let line = strip_yaml_inline_comment(trimmed);
                if in_override_rules_flow {
                    let dst = grouped_overrides.get_or_insert_with(Vec::new);
                    let (chunk, closed) = split_before_flow_close(line);
                    for entry in split_yaml_flow_entries(chunk) {
                        if let Some((k, v)) = parse_yaml_kv(entry) {
                            push_override_kv(&k, &v, dst);
                        }
                    }
                    if closed {
                        in_override_rules_flow = false;
                    }
                    continue;
                }
                if in_override_rules && indent <= override_rules_indent {
                    in_override_rules = false;
                }
                if !in_override_rules
                    && let Some((key, raw_val)) = split_yaml_mapping_key_val(line)
                    && key == "rules"
                {
                    let val = raw_val.trim();
                    if val.is_empty() {
                        in_override_rules = true;
                        override_rules_indent = indent;
                        grouped_overrides.get_or_insert_with(Vec::new);
                        continue;
                    } else if let Some(after_brace) = val.strip_prefix('{') {
                        let dst = grouped_overrides.get_or_insert_with(Vec::new);
                        let (chunk, closed) = split_before_flow_close(after_brace);
                        for entry in split_yaml_flow_entries(chunk) {
                            if let Some((k, v)) = parse_yaml_kv(entry) {
                                push_override_kv(&k, &v, dst);
                            }
                        }
                        if !closed {
                            in_override_rules_flow = true;
                        }
                        continue;
                    }
                }
                if let Some((k, v)) = parse_yaml_kv(trimmed) {
                    let dst = if in_override_rules && let Some(g) = grouped_overrides.as_mut() {
                        g
                    } else {
                        &mut flat_overrides
                    };
                    push_override_kv(&k, &v, dst);
                }
            }
            OverrideSection::PatchedDependencies => {
                if let Some((k, _)) = parse_yaml_kv(trimmed)
                    && let Some(pkg) = crate::manifest::extract_override_key_package(&k)
                {
                    patched.push(pkg);
                }
            }
        }
    }
    let mut out = grouped_overrides.unwrap_or(flat_overrides);
    out.extend(patched);
    out.sort();
    out.dedup();
    out
}

fn parse_yaml_kv(line: &str) -> Option<(String, String)> {
    let line = strip_yaml_inline_comment(line);
    let (k, raw_v) = split_yaml_mapping_key_val(line)?;
    let v = raw_v.trim().trim_matches(['"', '\'']);
    if k.is_empty() || v.is_empty() {
        return None;
    }
    Some((k, v.to_string()))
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
            concat!(
                "packages:\n",
                "  - packages/*\n",
                "include:\n",
                "  ./catalogs/tools.yaml: [catalog]\n",
                "  './catalogs/named.yaml':\n",
                "    - catalogs # named catalogs only\n",
                "  ./catalogs/ignored.yaml: [patchedDependencies]\n",
                "  ../outside.yaml: [catalog]\n",
                "catalog:\n",
                "  root-pkg: ^1.0.0\n",
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("catalogs/tools.yaml"),
            "catalog:\n  root-pkg: ^0.1.0\n  my-tool: npm:real-tool@^2.0.0\ncatalogs:\n  unselected:\n    vue: ^3.0.0\n",
        )
        .unwrap();
        std::fs::write(
            root.join("catalogs/named.yaml"),
            "catalog:\n  unselected-default: ^1.0.0\ncatalogs:\n  react19:\n    react: ^19.0.0\n",
        )
        .unwrap();
        std::fs::write(
            root.join("catalogs/ignored.yaml"),
            "catalog:\n  should-not-load: ^1.0.0\n",
        )
        .unwrap();

        let ws = Workspace::discover(root);
        // Root catalog wins on conflicts; only selected sections from included files are merged.
        assert_eq!(ws.catalogs.resolve("root-pkg", "catalog:"), Some("^1.0.0"));
        assert_eq!(
            ws.catalogs.resolve("my-tool", "catalog:"),
            Some("npm:real-tool@^2.0.0")
        );
        assert_eq!(ws.catalogs.resolve("vue", "catalog:unselected"), None);
        assert_eq!(ws.catalogs.resolve("unselected-default", "catalog:"), None);
        assert_eq!(
            ws.catalogs.resolve("react", "catalog:react19"),
            Some("^19.0.0")
        );
        assert_eq!(ws.catalogs.resolve("should-not-load", "catalog:"), None);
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
            ws_root.join("catalogs/real.yaml"),
            "catalog:\n  target-pkg: ^3.0.0\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            ws_root.join("catalogs/real.yaml"),
            ws_root.join("catalogs/internal-link.yaml"),
        )
        .unwrap();
        std::fs::write(
            ws_root.join("pnpm-workspace.yaml"),
            concat!(
                "packages:\n",
                "  - packages/*\n",
                "include:\n",
                "  ./catalogs/link.yaml: [catalog]\n",
                "  ./catalogs/internal-link.yaml: [catalog]\n",
                "  ./catalogs/overlay-only.yaml: [catalog]\n",
            ),
        )
        .unwrap();

        let ws = Workspace::discover(&ws_root);
        assert_eq!(ws.catalogs.resolve("leaked", "catalog:"), None);
        assert_eq!(
            ws.catalogs.resolve("target-pkg", "catalog:"),
            Some("^3.0.0")
        );

        // Overlay-only included catalog still resolves even when not on disk, and overlay bytes
        // keyed by the canonical target of an internal symlink override disk bytes.
        let mut overlay = crate::OverlayFs::default();
        let plain_root = crate::simplify_path(&ws_root);
        let canon_real = crate::simplify_path(
            &std::fs::canonicalize(ws_root.join("catalogs/real.yaml")).unwrap(),
        );
        overlay.files.insert(
            plain_root.join("catalogs/overlay-only.yaml"),
            std::sync::Arc::from(b"catalog:\n  base-only: ^2.0.0\n".as_slice()),
        );
        overlay.files.insert(
            canon_real.clone(),
            std::sync::Arc::from(b"catalog:\n  target-pkg: ^1.0.0\n".as_slice()),
        );
        let (_, catalogs_ov, _) = workspace_patterns_and_catalogs(&ws_root, None, Some(&overlay));
        assert_eq!(catalogs_ov.resolve("leaked", "catalog:"), None);
        assert_eq!(catalogs_ov.resolve("base-only", "catalog:"), Some("^2.0.0"));
        assert_eq!(
            catalogs_ov.resolve("target-pkg", "catalog:"),
            Some("^1.0.0")
        );

        let collected = collect_pnpm_included_catalogs(&ws_root, None);
        assert!(collected.contains(&canon_real), "{collected:?}");
    }

    #[test]
    fn parses_grouped_pnpm_catalog_and_overrides() {
        let yaml = concat!(
            "packages:\n",
            "  - packages/*\n",
            "catalog:\n",
            "  unused: prune\n",
            "  mode: strict\n",
            "  defaultSaveTarget: default\n",
            "  entries:\n",
            "    react: ^18.0.0\n",
            "    lodash: ^4.17.21\n",
            "catalogs:\n",
            "  frontend:\n",
            "    vue: ^3.0.0\n",
            "overrides:\n",
            "  unused: warn\n",
            "  rules:\n",
            "    react-dom>scheduler: 'catalog:'\n",
            "    csstype: 'catalog:'\n",
            "patchedDependencies:\n",
            "  '@scope/pkg@1.0.0': patches/pkg.patch\n",
        );
        let catalogs = pnpm_catalogs(yaml);
        assert_eq!(catalogs.resolve("react", "catalog:"), Some("^18.0.0"));
        assert_eq!(catalogs.resolve("lodash", "catalog:"), Some("^4.17.21"));
        assert_eq!(catalogs.resolve("unused", "catalog:"), None);
        assert_eq!(catalogs.resolve("mode", "catalog:"), None);
        assert_eq!(catalogs.resolve("vue", "catalog:frontend"), Some("^3.0.0"));

        let install_pkgs = pnpm_install_override_packages(yaml);
        assert_eq!(install_pkgs, vec!["@scope/pkg", "csstype", "scheduler"]);

        // Empty flow grouped `rules: {}` / `entries: {}` must still be recognized as grouped
        // so sibling metadata keys like `unused` never receive package credit.
        let empty_flow = concat!(
            "catalog:\n",
            "  unused: prune\n",
            "  entries: {}\n",
            "overrides:\n",
            "  unused: warn\n",
            "  rules: {}\n",
        );
        let empty_catalogs = pnpm_catalogs(empty_flow);
        assert_eq!(empty_catalogs.resolve("unused", "catalog:"), None);
        assert_eq!(empty_catalogs.resolve("entries", "catalog:"), None);
        assert!(pnpm_install_override_packages(empty_flow).is_empty());

        // Non-empty flow grouped `rules: { ... }` and `entries: { ... }` credit only their items.
        let flow = concat!(
            "catalog:\n",
            "  unused: prune\n",
            "  entries: { react: '^19.0.0' }\n",
            "overrides:\n",
            "  unused: warn\n",
            "  rules: { 'foo@>=1': '^1.2.0', bar: '$baz' }\n",
        );
        let flow_catalogs = pnpm_catalogs(flow);
        assert_eq!(flow_catalogs.resolve("react", "catalog:"), Some("^19.0.0"));
        assert_eq!(flow_catalogs.resolve("unused", "catalog:"), None);
        assert_eq!(
            pnpm_install_override_packages(flow),
            vec!["bar", "baz", "foo"]
        );

        // Flat override for a package literally named `rules` is still credited.
        let flat_rules_pkg = "overrides:\n  rules: '^1.0.0'\n";
        assert_eq!(
            pnpm_install_override_packages(flat_rules_pkg),
            vec!["rules"]
        );

        // Quoted section keys and flow mappings for `overrides` and `patchedDependencies`.
        assert_eq!(
            pnpm_install_override_packages("overrides: {foo: '^1.0.0'}\n"),
            vec!["foo"]
        );
        assert_eq!(
            pnpm_install_override_packages("\"overrides\":\n  foo: '^1.0.0'\n"),
            vec!["foo"]
        );
        assert_eq!(
            pnpm_install_override_packages(
                "'overrides': { foo: '^1.0.0', bar: '$baz' } # comment\n"
            ),
            vec!["bar", "baz", "foo"]
        );
        assert_eq!(
            pnpm_install_override_packages(concat!(
                "overrides: {\n",
                "  foo: '^1.0.0',\n",
                "  bar: '$baz'\n",
                "}\n",
                "patchedDependencies: { 'qux@1.0.0': 'patches/qux.patch' }\n",
            )),
            vec!["bar", "baz", "foo", "qux"]
        );
        assert_eq!(
            pnpm_install_override_packages(concat!(
                "\"overrides\": { unused: warn, rules: { 'foo@>=1': '^1.0.0' } }\n",
                "\"patchedDependencies\":\n",
                "  '@scope/pkg@1.0.0': patches/pkg.patch\n",
            )),
            vec!["@scope/pkg", "foo"]
        );
        assert_eq!(
            pnpm_install_override_packages(concat!(
                "\"overrides\":\n",
                "  unused: warn\n",
                "  \"rules\":\n",
                "    foo: '^1.0.0'\n",
            )),
            vec!["foo"]
        );
    }

    #[test]
    fn package_of_length_filter_matches_short_nested_and_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let long_rel = format!("packages/{}", "a".repeat(120));
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces": ["packages/*"]}"#,
        )
        .unwrap();
        for (rel, name) in [("packages/short", "@acme/short"), (&long_rel, "@acme/long")] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.join("src/deep")).unwrap();
            std::fs::write(p.join("package.json"), format!(r#"{{"name": "{name}"}}"#)).unwrap();
        }
        let ws = Workspace::discover(root);
        let short_idx = ws.by_name("@acme/short").unwrap();
        let long_idx = ws.by_name("@acme/long").unwrap();

        assert_eq!(
            ws.package_of(&root.join("packages/short/src/deep/file.ts")),
            Some(short_idx)
        );
        assert_eq!(
            ws.package_of(&root.join(&long_rel).join("src/deep/file.ts")),
            Some(long_idx)
        );
        assert_eq!(ws.package_of(&root.join("packages/short")), Some(short_idx));
        #[cfg(unix)]
        {
            let root_str = root.to_string_lossy();
            assert_eq!(
                ws.package_of(Path::new(&format!("{root_str}/packages//short/x.ts"))),
                Some(short_idx)
            );
            assert_eq!(
                ws.package_of(Path::new(&format!("{root_str}/packages/./short/x.ts"))),
                Some(short_idx)
            );
        }
        assert_eq!(ws.package_of(root), None);
        assert_eq!(ws.package_of(Path::new("/")), None);
    }

    #[test]
    fn pnpm_catalogs_default_entry_resolves_for_default_and_empty_specifiers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\ncatalogs:\n  default:\n    lodash: ^4.17.21\n  react19:\n    react: ^19.0.0\n",
        )
        .unwrap();
        let ws = Workspace::discover(root);
        assert_eq!(ws.catalogs.resolve("lodash", "catalog:"), Some("^4.17.21"));
        assert_eq!(
            ws.catalogs.resolve("lodash", "catalog:default"),
            Some("^4.17.21")
        );
        assert_eq!(
            ws.catalogs.resolve("react", "catalog:react19"),
            Some("^19.0.0")
        );
    }
}
