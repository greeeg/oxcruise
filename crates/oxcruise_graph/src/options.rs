use std::path::PathBuf;

use oxcruise_extract::ExtractOptions;
use oxcruise_resolve::ResolveConfig;

use crate::matcher::PathMatcher;

#[derive(Debug, Clone)]
pub struct CruiseOptions {
    /// Absolute cruise root. Module paths are reported relative to it.
    pub root: PathBuf,
    /// Files, directories or globs (relative to `root`) to start from.
    pub entries: Vec<String>,
    /// Modules matching this are not part of the graph at all. `.gitignore` is always honoured
    /// and `node_modules` are always leaves.
    pub ignore: PathMatcher,
    /// When non-empty, only modules matching this are kept in the graph.
    pub include_only: PathMatcher,
    /// Matching modules are kept as leaves: present, but their dependencies are not explored.
    pub do_not_follow: PathMatcher,
    /// Explore at most this many hops from the entries.
    pub max_depth: Option<u32>,
    pub extract: ExtractOptions,
    /// Read the `package.json` of every module (`CruiseOutput::manifests`).
    pub manifests: bool,
    /// Also read installed package metadata (`DeclaredDep::peers`, `DeclaredDep::bins`,
    /// `DeclaredDep::installed`) and parse `package.json` `scripts`; only `unused-packages` uses
    /// them. Needs `manifests`.
    pub manifest_peers: bool,
    /// Also discover entry points and packages from supported tool configuration files beside
    /// each `package.json` (`DeclaredManifest::tool_configs`). Needs `manifests`.
    pub manifest_tool_configs: bool,
    /// Also scan entry-only tool sources (such as Vite `index.html` `<script src>`) when
    /// `manifest_tool_configs` is set. Can be false when only tool packages are needed.
    pub manifest_tool_config_entries: bool,
    /// Also record every file below the entry folders, source or not, and the folders above them
    /// one level deep (`CruiseOutput::file_tree`).
    pub file_tree: bool,
    pub resolve: ResolveConfig,
    /// Worker threads; `None` uses all cores.
    pub threads: Option<usize>,
}

impl CruiseOptions {
    pub fn new(root: impl Into<PathBuf>, entries: Vec<String>) -> Self {
        let root = oxcruise_resolve::simplify_path(&root.into());
        Self {
            resolve: ResolveConfig::new(root.clone()),
            root,
            entries,
            ignore: PathMatcher::default(),
            include_only: PathMatcher::default(),
            do_not_follow: PathMatcher::default(),
            max_depth: None,
            extract: ExtractOptions::default(),
            manifests: false,
            manifest_peers: false,
            manifest_tool_configs: false,
            manifest_tool_config_entries: false,
            file_tree: false,
            threads: None,
        }
    }

    /// Whether a module at `rel` is kept by `ignore` and `include_only`.
    pub fn keeps(&self, rel: &str) -> bool {
        !self.ignore.is_match(rel)
            && (self.include_only.is_empty() || self.include_only.is_match(rel))
    }
}
