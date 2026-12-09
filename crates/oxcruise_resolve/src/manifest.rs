use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use oxcruise_core::{DeclaredDep, DeclaredManifest, DepKinds, DepSection, LineIndex, strip_jsonc};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;

/// Dependency names from a `package.json` map section, ignoring version values during parsing.
#[derive(Debug, Default, Clone)]
pub struct DepNameSet(FxHashSet<String>);

impl DepNameSet {
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }
}

impl<'de> Deserialize<'de> for DepNameSet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = DepNameSet;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a dependency map")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut set = FxHashSet::default();
                while let Some((k, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                    set.insert(k);
                }
                Ok(DepNameSet(set))
            }
        }
        d.deserialize_map(Visitor)
    }
}

/// The slice of `package.json` that classification needs.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    #[serde(skip)]
    pub dir: PathBuf,
    pub name: Option<String>,
    #[serde(default)]
    pub dependencies: DepNameSet,
    #[serde(default)]
    pub dev_dependencies: DepNameSet,
    #[serde(default)]
    pub peer_dependencies: DepNameSet,
    #[serde(default)]
    pub optional_dependencies: DepNameSet,
    #[serde(default, alias = "bundleDependencies")]
    pub bundled_dependencies: Option<serde_json::Value>,
    #[serde(default)]
    pub deprecated: Option<serde_json::Value>,
    pub workspaces: Option<serde_json::Value>,
}

impl Manifest {
    pub fn read(dir: &Path) -> Option<Manifest> {
        let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
        let mut m: Manifest = serde_json::from_str(&text).ok()?;
        m.dir = dir.to_path_buf();
        Some(m)
    }

    fn bundled(&self, name: &str) -> bool {
        match &self.bundled_dependencies {
            Some(serde_json::Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(name)),
            _ => false,
        }
    }

    /// What this manifest declares, with the position of each entry in the file.
    /// With `peers`, installed package metadata (`peerDependencies`, `bin`, `installed`) and
    /// `package.json` `scripts` are also populated (reading `node_modules` without a workspace or
    /// cross-manifest cache; prefer [`crate::Resolver::declared_manifest`] when a resolver is
    /// available).
    pub fn declared(&self, root: &Path, peers: bool) -> DeclaredManifest {
        self.declared_inner(root, peers, None, None).0
    }

    /// Like [`Manifest::declared`], also using `workspace` and `cache` for installed-package
    /// metadata and returning the parsed `package.json` JSON value so callers do not re-read it.
    pub(crate) fn declared_inner(
        &self,
        root: &Path,
        peers: bool,
        workspace: Option<&crate::Workspace>,
        cache: Option<&ManifestCache>,
    ) -> (DeclaredManifest, Option<serde_json::Value>) {
        let path = self.dir.join("package.json");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let doc = serde_json::from_str::<serde_json::Value>(&text).ok();
        let lines = LineIndex::new(&text);
        let mut deps: Vec<DeclaredDep> = scan_dependency_members(&text)
            .into_iter()
            .map(|(section, name, start, end)| {
                let info = if peers {
                    installed_package_info(&self.dir, &name, workspace, cache)
                } else {
                    InstalledMeta::default()
                };
                DeclaredDep {
                    peers: info.peers,
                    bins: info.bins,
                    installed: info.found,
                    loc: lines.loc(start as u32),
                    range: (start as u32, end as u32),
                    section,
                    name,
                }
            })
            .collect();
        deps.sort_by_key(|d| d.range.0);
        let mut declared: Vec<String> = deps.iter().map(|d| d.name.clone()).collect();
        declared.sort();
        declared.dedup();
        let (out_dir, root_dir) = tsconfig_dirs(&self.dir);
        let script_uses = if peers {
            doc.as_ref()
                .map(scripts_from_doc)
                .map(|s| crate::scripts::extract_script_uses(&s))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        let entry_files = doc.as_ref().map(entry_files_from_doc).unwrap_or_default();
        let manifest = DeclaredManifest {
            rel_path: crate::relative_to(root, &path),
            rel_dir: crate::relative_to(root, &self.dir),
            name: self.name.clone(),
            deps,
            declared,
            entry_files,
            out_dir,
            root_dir,
            script_bins: script_uses.bins,
            script_packages: script_uses.packages,
            tool_configs: vec![],
        };
        (manifest, doc)
    }

    /// The `npm*` kinds that `name` is declared under. Empty if undeclared.
    /// Declared under several sections yields several kinds.
    pub fn sections_for(&self, name: &str) -> DepKinds {
        let mut k = DepKinds::empty();
        if self.dependencies.contains(name) {
            k |= DepKinds::NPM;
        }
        if self.dev_dependencies.contains(name) {
            k |= DepKinds::NPM_DEV;
        }
        if self.peer_dependencies.contains(name) {
            k |= DepKinds::NPM_PEER;
        }
        if self.optional_dependencies.contains(name) {
            k |= DepKinds::NPM_OPTIONAL;
        }
        if self.bundled(name) {
            k |= DepKinds::NPM_BUNDLED;
        }
        k
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct InstalledMeta {
    peers: Vec<String>,
    bins: Vec<String>,
    found: bool,
}

/// `package.json` files by directory, shared by all worker threads.
#[derive(Default)]
pub(crate) struct ManifestCache {
    by_dir: RwLock<FxHashMap<PathBuf, Option<Arc<Manifest>>>>,
    /// `nearest` answers, so a repeated lookup is one read lock instead of one per ancestor.
    nearest: RwLock<FxHashMap<PathBuf, Option<Arc<Manifest>>>>,
    /// Installed package metadata (`peerDependencies` + `bin`) keyed by resolved `package.json`.
    /// `None` negative-caches missing files so repeated ancestor walks do not re-stat them.
    installed: RwLock<FxHashMap<PathBuf, Option<Arc<InstalledMeta>>>>,
}

impl ManifestCache {
    /// Manifest in `dir` itself (cached).
    pub fn at(&self, dir: &Path) -> Option<Arc<Manifest>> {
        if let Some(hit) = self.by_dir.read().expect("poisoned").get(dir) {
            return hit.clone();
        }
        let loaded = Manifest::read(dir).map(Arc::new);
        self.by_dir
            .write()
            .expect("poisoned")
            .insert(dir.to_path_buf(), loaded.clone());
        loaded
    }

    /// Nearest manifest in `dir` or an ancestor.
    pub fn nearest(&self, dir: &Path) -> Option<Arc<Manifest>> {
        if let Some(hit) = self.nearest.read().expect("poisoned").get(dir) {
            return hit.clone();
        }
        let mut visited = vec![];
        let mut found = None;
        for d in dir.ancestors() {
            visited.push(d);
            found = self.at(d);
            if found.is_some() {
                break;
            }
        }
        let mut memo = self.nearest.write().expect("poisoned");
        for d in visited {
            memo.insert(d.to_path_buf(), found.clone());
        }
        found
    }
}

/// The files a package.json publishes: `main`, `module`, `types`, `bin`, `exports`, ...
fn entry_files_from_doc(doc: &serde_json::Value) -> Vec<String> {
    fn collect(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(a) => a.iter().for_each(|v| collect(v, out)),
            serde_json::Value::Object(o) => o.values().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    let mut raw = vec![];
    for key in [
        "main", "module", "types", "typings", "source", "bin", "exports",
    ] {
        if let Some(v) = doc.get(key) {
            collect(v, &mut raw);
        }
    }
    let mut out: Vec<String> = raw
        .into_iter()
        .filter(|s| !s.is_empty() && !s.contains("://") && !s.starts_with("../"))
        .map(|s| s.trim_start_matches("./").to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn scripts_from_doc(doc: &serde_json::Value) -> Vec<(String, String)> {
    let Some(obj) = doc.get("scripts").and_then(|v| v.as_object()) else {
        return vec![];
    };
    obj.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

/// `compilerOptions.outDir` and `rootDir` of the tsconfig.json in `dir`, as plain paths relative
/// to `dir`. A relative `extends` (a path or a list of them) is followed; `extends` that name a
/// package are not. Each path is taken relative to the file that declares it, as TypeScript does,
/// so one that leads out of `dir` is of no use here and is dropped.
fn tsconfig_dirs(dir: &Path) -> (Option<String>, Option<String>) {
    let (out, root) = tsconfig_options(&dir.join("tsconfig.json"), 0);
    let relative = |p: Option<PathBuf>| {
        let p = p?.strip_prefix(normalize(dir)).ok()?.to_path_buf();
        let parts: Vec<_> = p
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect();
        (!parts.is_empty()).then(|| parts.join("/"))
    };
    (relative(out), relative(root))
}

/// How many `extends` links are followed, which also ends a cycle.
const MAX_EXTENDS_DEPTH: u8 = 8;

/// `(outDir, rootDir)` declared by `file` or the configs it extends, as normalized paths.
fn tsconfig_options(file: &Path, depth: u8) -> (Option<PathBuf>, Option<PathBuf>) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return (None, None);
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&text)) else {
        return (None, None);
    };
    let base = file.parent().unwrap_or(Path::new(""));
    let (mut out_dir, mut root_dir) = (None, None);
    // the child wins over what it extends, and a later entry over an earlier one
    if depth < MAX_EXTENDS_DEPTH {
        let extends: Vec<&str> = match doc.get("extends") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => vec![],
        };
        for spec in extends {
            let Some(path) = extended_config(base, spec) else {
                continue;
            };
            let (o, r) = tsconfig_options(&path, depth + 1);
            out_dir = o.or(out_dir);
            root_dir = r.or(root_dir);
        }
    }
    let own = |key: &str| {
        let v = doc.get("compilerOptions")?.get(key)?.as_str()?;
        Some(normalize(&base.join(v)))
    };
    (own("outDir").or(out_dir), own("rootDir").or(root_dir))
}

/// The file a relative `extends` of a config in `base` names; `None` for a package name.
fn extended_config(base: &Path, spec: &str) -> Option<PathBuf> {
    if !(spec.starts_with('.') || Path::new(spec).is_absolute()) {
        return None;
    }
    let path = base.join(spec);
    let mut candidates = vec![path.clone()];
    if !spec.ends_with(".json") {
        candidates.push(PathBuf::from(format!("{}.json", path.display())));
        candidates.push(path.join("tsconfig.json"));
    }
    candidates.into_iter().find(|c| c.is_file())
}

/// `path` without `.` and `..` components, without looking at the file system.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Peer dependencies and `bin` commands of the installed package `name`, found from `dir`
/// upwards in `node_modules` (falling back to a matching workspace package).
fn installed_package_info(
    dir: &Path,
    name: &str,
    workspace: Option<&crate::Workspace>,
    cache: Option<&ManifestCache>,
) -> InstalledMeta {
    for ancestor in dir.ancestors() {
        let pkg_json = ancestor
            .join("node_modules")
            .join(name)
            .join("package.json");
        if let Some(meta) = read_installed_meta(&pkg_json, name, cache) {
            return (*meta).clone();
        }
    }
    if let Some(ws) = workspace
        && let Some(idx) = ws.by_name(name)
    {
        let pkg_json = ws.packages[idx].dir.join("package.json");
        if let Some(meta) = read_installed_meta(&pkg_json, name, cache) {
            return (*meta).clone();
        }
    }
    InstalledMeta::default()
}

fn read_installed_meta(
    pkg_json: &Path,
    name: &str,
    cache: Option<&ManifestCache>,
) -> Option<Arc<InstalledMeta>> {
    if let Some(cache) = cache
        && let Some(hit) = cache.installed.read().expect("poisoned").get(pkg_json)
    {
        return hit.clone();
    }
    let meta = std::fs::read_to_string(pkg_json)
        .ok()
        .map(|text| Arc::new(parse_installed_meta(&text, name)));
    if let Some(cache) = cache {
        cache
            .installed
            .write()
            .expect("poisoned")
            .insert(pkg_json.to_path_buf(), meta.clone());
    }
    meta
}

fn parse_installed_meta(text: &str, name: &str) -> InstalledMeta {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct InstalledPkg {
        #[serde(default)]
        peer_dependencies: FxHashMap<String, serde_json::Value>,
        #[serde(default)]
        bin: Option<serde_json::Value>,
    }
    let parsed = serde_json::from_str::<InstalledPkg>(text).unwrap_or_default();
    let mut peers: Vec<String> = parsed.peer_dependencies.into_keys().collect();
    peers.sort();
    let mut bins = vec![];
    match parsed.bin {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            let unscoped = name.rsplit('/').next().unwrap_or(name);
            if !unscoped.is_empty() {
                bins.push(unscoped.to_string());
            }
        }
        Some(serde_json::Value::Object(map)) => {
            for (k, v) in map {
                if !k.is_empty() && v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                    bins.push(k);
                }
            }
            bins.sort();
            bins.dedup();
        }
        _ => {}
    }
    InstalledMeta {
        peers,
        bins,
        found: true,
    }
}

/// `(section, package name, start, end)` of every `"name": "range"` member of the dependency
/// sections of a package.json, as byte offsets into `text`. Found by scanning the JSON text,
/// because a parsed document has no positions.
pub fn scan_dependency_members(text: &str) -> Vec<(DepSection, String, usize, usize)> {
    let b = text.as_bytes();
    let mut out = vec![];
    let mut i = skip_ws(b, 0);
    if b.get(i) != Some(&b'{') {
        return out;
    }
    i += 1;
    loop {
        i = skip_ws(b, i);
        if b.get(i) != Some(&b'"') {
            return out;
        }
        let Some((key, after_key)) = read_string(text, i) else {
            return out;
        };
        i = skip_ws(b, after_key);
        if b.get(i) != Some(&b':') {
            return out;
        }
        i = skip_ws(b, i + 1);
        let section = DepSection::ALL.into_iter().find(|s| s.as_str() == key);
        if let (Some(section), Some(b'{')) = (section, b.get(i)) {
            i += 1;
            loop {
                i = skip_ws(b, i);
                if b.get(i) != Some(&b'"') {
                    break;
                }
                let start = i;
                let Some((name, after)) = read_string(text, i) else {
                    return out;
                };
                i = skip_ws(b, after);
                if b.get(i) != Some(&b':') {
                    return out;
                }
                i = skip_value(b, skip_ws(b, i + 1));
                out.push((section, name, start, i));
                i = skip_ws(b, i);
                if b.get(i) == Some(&b',') {
                    i += 1;
                }
            }
            if b.get(i) == Some(&b'}') {
                i += 1;
            }
        } else {
            i = skip_value(b, i);
        }
        i = skip_ws(b, i);
        match b.get(i) {
            Some(b',') => i += 1,
            _ => return out,
        }
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// The string starting at the quote `i`: its unescaped value and the offset after the closing quote.
fn read_string(text: &str, i: usize) -> Option<(String, usize)> {
    let b = text.as_bytes();
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => {
                let raw = &text[i..=j];
                let value = serde_json::from_str::<String>(raw).ok()?;
                return Some((value, j + 1));
            }
            _ => j += 1,
        }
    }
    None
}

/// Offset after the JSON value starting at `i`.
fn skip_value(b: &[u8], mut i: usize) -> usize {
    match b.get(i) {
        Some(b'"') => {
            i += 1;
            while i < b.len() {
                match b[i] {
                    b'\\' => i += 2,
                    b'"' => return i + 1,
                    _ => i += 1,
                }
            }
            b.len()
        }
        Some(b'{' | b'[') => {
            let mut depth = 0usize;
            while i < b.len() {
                match b[i] {
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    b'"' => {
                        i = skip_value(b, i);
                        continue;
                    }
                    _ => {}
                }
                i += 1;
            }
            b.len()
        }
        _ => {
            while i < b.len() && !matches!(b[i], b',' | b'}' | b']') {
                i += 1;
            }
            i
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write `files` below a temporary directory and return it.
    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let full = d.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        d
    }

    fn dirs(d: &tempfile::TempDir, package: &str) -> (Option<String>, Option<String>) {
        tsconfig_dirs(&d.path().join(package))
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    #[test]
    fn nearest_is_memoized_for_every_directory_it_walked() {
        let d = tree(&[
            ("pkg/package.json", r#"{ "name": "pkg" }"#),
            ("pkg/src/a/x.ts", ""),
            ("pkg/src/b/y.ts", ""),
        ]);
        let cache = ManifestCache::default();
        let a = cache.nearest(&d.path().join("pkg/src/a")).unwrap();
        let b = cache.nearest(&d.path().join("pkg/src/b")).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        // the walk from `a` filled the shared ancestors, whatever happens on disk afterwards
        std::fs::remove_file(d.path().join("pkg/package.json")).unwrap();
        let src = cache.nearest(&d.path().join("pkg/src")).unwrap();
        assert!(Arc::ptr_eq(&a, &src));
    }

    #[test]
    fn tsconfig_without_extends_reads_its_own_directories() {
        let d = tree(&[(
            "app/tsconfig.json",
            r#"{ // jsonc
              "compilerOptions": { "outDir": "./dist/", "rootDir": "src" } }"#,
        )]);
        assert_eq!(dirs(&d, "app"), (some("dist"), some("src")));
    }

    #[test]
    fn tsconfig_extends_a_base_in_a_parent_directory() {
        // paths of the base are relative to the base, so this one names the package from above
        let d = tree(&[
            (
                "tsconfig.base.json",
                r#"{ "compilerOptions": { "outDir": "app/dist", "rootDir": "app/src" } }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "extends": "../tsconfig.base.json" }"#,
            ),
        ]);
        assert_eq!(dirs(&d, "app"), (some("dist"), some("src")));
    }

    #[test]
    fn the_child_wins_over_the_base_and_later_bases_over_earlier_ones() {
        let d = tree(&[
            (
                "app/a.json",
                r#"{ "compilerOptions": { "outDir": "a-out", "rootDir": "a-root" } }"#,
            ),
            (
                "app/b.json",
                r#"{ "compilerOptions": { "outDir": "b-out" } }"#,
            ),
            (
                "app/tsconfig.json",
                r#"{ "extends": ["./a", "./b.json"], "compilerOptions": { "rootDir": "mine" } }"#,
            ),
        ]);
        // `./a` is found without the extension; outDir from the later `b`, rootDir from the child
        assert_eq!(dirs(&d, "app"), (some("b-out"), some("mine")));
    }

    #[test]
    fn extends_of_a_package_or_a_cycle_are_harmless() {
        let d = tree(&[
            (
                "app/tsconfig.json",
                r#"{ "extends": ["@tsconfig/node20/tsconfig.json", "./loop.json"] }"#,
            ),
            ("app/loop.json", r#"{ "extends": "./tsconfig.json" }"#),
        ]);
        assert_eq!(dirs(&d, "app"), (None, None));
        // a directory that leads out of the package is no use
        let out = tree(&[(
            "app/tsconfig.json",
            r#"{ "compilerOptions": { "outDir": "../dist", "rootDir": "." } }"#,
        )]);
        assert_eq!(dirs(&out, "app"), (None, None));
    }

    #[test]
    fn finds_dependency_members_with_positions() {
        let text = r#"{
  "name": "x",
  "scripts": { "dependencies": "not a section" },
  "dependencies": {
    "a": "^1",
    "@s/b": "workspace:*"
  },
  "devDependencies": { "c": "1", "d": {"odd": [1, "}"]} },
  "keywords": ["dependencies"]
}"#;
        let found = scan_dependency_members(text);
        let names: Vec<_> = found
            .iter()
            .map(|(s, n, _, _)| (s.as_str(), n.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("dependencies", "a"),
                ("dependencies", "@s/b"),
                ("devDependencies", "c"),
                ("devDependencies", "d")
            ]
        );
        let (_, _, start, end) = &found[1];
        assert_eq!(&text[*start..*end], r#""@s/b": "workspace:*""#);
        let (_, _, start, end) = &found[3];
        assert_eq!(&text[*start..*end], r#""d": {"odd": [1, "}"]}"#);
    }

    #[test]
    fn tolerates_broken_json() {
        assert!(scan_dependency_members("").is_empty());
        assert!(scan_dependency_members("[]").is_empty());
        let _ = scan_dependency_members(r#"{"dependencies": {"a": "#);
    }

    #[test]
    fn installed_package_info_reads_string_and_object_bins_and_memoizes() {
        let d = tree(&[
            (
                "package.json",
                r#"{
                  "workspaces": ["packages/*"],
                  "devDependencies": {
                    "typescript": "5",
                    "@scope/cli": "1",
                    "no-bin-pkg": "1",
                    "ws-tool": "workspace:*",
                    "uninstalled-pkg": "1"
                  },
                  "scripts": { "check": "tsc --noEmit && cli && ws-cli" }
                }"#,
            ),
            (
                "node_modules/typescript/package.json",
                r#"{ "name": "typescript", "bin": { "tsc": "./bin/tsc", "tsserver": "./bin/tsserver" } }"#,
            ),
            (
                "node_modules/@scope/cli/package.json",
                r#"{ "name": "@scope/cli", "bin": "./cli.js", "peerDependencies": { "react": "*" } }"#,
            ),
            (
                "node_modules/no-bin-pkg/package.json",
                r#"{ "name": "no-bin-pkg" }"#,
            ),
            (
                "packages/ws-tool/package.json",
                r#"{ "name": "ws-tool", "bin": { "ws-cli": "./bin.js" } }"#,
            ),
        ]);
        let ws = crate::Workspace::discover(d.path());
        let cache = ManifestCache::default();
        let m = Manifest::read(d.path()).unwrap();
        let (decl, _) = m.declared_inner(d.path(), true, Some(&ws), Some(&cache));
        assert_eq!(decl.script_bins, ["cli", "tsc", "ws-cli"]);

        let by_name = |name: &str| decl.deps.iter().find(|dep| dep.name == name).unwrap();
        assert_eq!(by_name("typescript").bins, ["tsc", "tsserver"]);
        assert!(by_name("typescript").installed);

        assert_eq!(by_name("@scope/cli").bins, ["cli"]);
        assert_eq!(by_name("@scope/cli").peers, ["react"]);
        assert!(by_name("@scope/cli").installed);

        assert!(by_name("no-bin-pkg").bins.is_empty());
        assert!(by_name("no-bin-pkg").installed);

        assert_eq!(by_name("ws-tool").bins, ["ws-cli"]);
        assert!(by_name("ws-tool").installed);

        assert!(by_name("uninstalled-pkg").bins.is_empty());
        assert!(!by_name("uninstalled-pkg").installed);

        // Memoization: removing the file on disk still returns the cached metadata.
        std::fs::remove_file(d.path().join("node_modules/typescript/package.json")).unwrap();
        let cached = installed_package_info(d.path(), "typescript", Some(&ws), Some(&cache));
        assert_eq!(cached.bins, ["tsc", "tsserver"]);
        assert!(cached.found);

        // Negative-caching: creating a previously missing package.json still returns the cached miss.
        let missing_dir = d.path().join("node_modules/uninstalled-pkg");
        std::fs::create_dir_all(&missing_dir).unwrap();
        std::fs::write(
            missing_dir.join("package.json"),
            r#"{ "name": "uninstalled-pkg", "bin": "./cli.js" }"#,
        )
        .unwrap();
        let cached_miss =
            installed_package_info(d.path(), "uninstalled-pkg", Some(&ws), Some(&cache));
        assert!(!cached_miss.found);

        // With `peers = false`, script parsing is skipped.
        let (no_peers, _) = m.declared_inner(d.path(), false, Some(&ws), Some(&cache));
        assert!(no_peers.script_bins.is_empty());
        assert!(no_peers.script_packages.is_empty());
    }
}
