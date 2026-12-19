use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use rustc_hash::FxHashMap;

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
        Self::discover_inner(root, None, None)
    }

    pub(crate) fn discover_seeded(
        root: &Path,
        cache: &crate::manifest::ManifestCache,
        threads: Option<usize>,
    ) -> Workspace {
        Self::discover_inner(root, Some(cache), threads)
    }

    fn discover_inner(
        root: &Path,
        cache: Option<&crate::manifest::ManifestCache>,
        threads: Option<usize>,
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

        let walk_threads = match threads {
            Some(t) => t,
            None => {
                #[cfg(target_os = "macos")]
                {
                    std::thread::available_parallelism().map_or(4, |n| n.get().min(4))
                }
                #[cfg(not(target_os = "macos"))]
                {
                    0
                }
            }
        };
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
        let mut packages = packages.into_inner().expect("poisoned");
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
    }
    (out, catalogs)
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
    use super::pnpm_packages;

    #[test]
    fn parses_pnpm_yaml() {
        let y = "packages:\n  - 'apps/*'\n  - \"packages/**\" # all\n  - '!**/test/**'\ncatalog:\n  x: 1\n";
        assert_eq!(
            pnpm_packages(y),
            vec!["apps/*", "packages/**", "!**/test/**"]
        );
    }
}
