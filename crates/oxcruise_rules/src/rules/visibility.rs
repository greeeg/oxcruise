use std::sync::{Arc, OnceLock};

use oxcruise_config::Paths;
use oxcruise_core::{EdgeId, ExportFlags, Graph, ModuleKind, UsedNames, parent_path};
use oxcruise_macros::declare_rule;
use rustc_hash::{FxHashMap, FxHashSet};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::folders::FolderPath;
use crate::meta::{Analyses, Hooks, Rule, RuleCtx, RuleMeta, parse_options};
use crate::pattern::{Captures, PathPatterns, Role};

/// One entry of `folders`: a folder and what it shows to the code outside it.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VisibilityFolder {
    /// Globs of the folders. `{name}` captures a path segment, and `public` and `private` can use
    /// the capture. A glob matches only the folder it names. `**` matches every folder.
    pub path: Paths,
    /// Globs of the modules in the folder that code outside it can import. A glob is relative to
    /// the folder. Without `public`, every module is public.
    pub public: Option<Paths>,
    /// Globs of the modules in the folder that code outside it cannot import. A glob is relative
    /// to the folder. `private` wins over `public`.
    pub private: Option<Paths>,
    /// Oxcruise shows this text instead of the generic message.
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct VisibilityConfig {
    /// The folders to check. The rule does nothing without them unless `respectInternal` is enabled.
    pub folders: Vec<VisibilityFolder>,
    /// Flag cross-folder or cross-package imports of exports tagged with `JSDoc` `@internal` (default: `false`).
    pub respect_internal: bool,
}

declare_rule! {
    /// ### What it does
    ///
    /// Restricts what a folder shows to the code outside it.
    /// A module inside a folder can import every module in that folder.
    /// A module outside it can import only the modules that the folder makes visible.
    /// When `respectInternal` is `true`, the rule also reports cross-folder or cross-package imports of exports tagged with JSDoc `@internal`.
    /// The rule checks dependencies on local modules.
    ///
    /// ### Options
    ///
    /// * `folders`: a list of entries. Each entry has a `path` and at least one of `public` and `private`.
    ///   The rule does nothing when the list is empty, unless `respectInternal` is `true`.
    ///   * `path`: globs of the folders. `{name}` captures a path segment. `**` matches every folder.
    ///   * `public`: globs of the modules that code outside the folder can import. The globs are relative to the folder.
    ///     Without `public`, every module is public.
    ///   * `private`: globs of the modules that code outside the folder cannot import. The globs are relative to the folder.
    ///     `private` wins over `public`.
    ///   * `message`: Oxcruise shows this text instead of the generic message.
    /// * `respectInternal`: report cross-folder or cross-package imports of exports tagged with JSDoc `@internal` (default: `false`).
    ///   The rule checks named imports and direct property reads on a namespace import (`ns.foo`).
    ///   It does not report a namespace import that a module destructures or passes as a value.
    ///
    /// `public` and `private` can use the captures of `path`, and `path` must capture each one that they use.
    /// A folder is relevant to a dependency only when it contains the target and not the importing module.
    /// If several folders hide the target, the rule reports the outermost one.
    ///
    /// ### Example
    ///
    /// A feature shows only its `index.ts`, and a folder named `internal` is private to its parent folder, as in the Go language:
    ///
    /// ```json
    /// { "folders": [
    ///   { "path": "src/features/{f}", "public": "index.ts", "message": "Import a feature through its index.ts." },
    ///   { "path": "**", "private": "internal" }
    /// ] }
    /// ```
    ///
    /// ### Ignoring a violation
    ///
    /// Put `// oxcruise-ignore-next-line visibility -- reason` above the dependency.
    Visibility, category = restriction, version = "0.1.0", config = VisibilityConfig
}

/// The patterns of `public` or `private`, with their text for the messages.
type Compiled = Option<(PathPatterns, Vec<String>)>;

#[derive(Debug)]
struct Entry {
    path: FolderPath,
    public: Compiled,
    private: Compiled,
    message: Option<String>,
}

impl Entry {
    /// Every error of the entry, not the first.
    fn from_config(c: VisibilityFolder, where_: &str) -> Result<Self, Vec<String>> {
        let mut errors = vec![];
        if c.public.is_none() && c.private.is_none() {
            errors.push(format!(
                "{where_}: needs at least one of `public` and `private`"
            ));
        }
        let path = match FolderPath::new(&c.path, where_) {
            Ok(p) => Some(p),
            Err(e) => {
                errors.push(e);
                None
            }
        };
        let mut compile = |key: &str, paths: Option<Paths>| -> Compiled {
            let globs = paths?.to_vec();
            if globs.is_empty() {
                errors.push(format!("{where_}: `{key}` needs a glob"));
                return None;
            }
            if let Some(path) = &path {
                errors.extend(path.check_references(&globs, key, where_));
            }
            match PathPatterns::new(&globs, Role::Referencing) {
                Ok(patterns) => Some((patterns, globs)),
                Err(e) => {
                    errors.push(format!("{where_}: `{key}`: {e}"));
                    None
                }
            }
        };
        let public = compile("public", c.public);
        let private = compile("private", c.private);
        match (path, errors.is_empty()) {
            (Some(path), true) => Ok(Self {
                path,
                public,
                private,
                message: c.message,
            }),
            _ => Err(errors),
        }
    }

    /// Why `to` (`rel` in `folder`) is hidden from outside, or `None` if it is visible.
    fn hides(&self, to: &str, rel: &str, caps: &Captures, folder: &str) -> Option<String> {
        let generic = if let Some((p, text)) = &self.private
            && p.is_match(rel, caps)
        {
            format!(
                "`{to}` is private to `{folder}` (`private: {}`)",
                text.join(", ")
            )
        } else if let Some((p, text)) = &self.public
            && !p.is_match(rel, caps)
        {
            format!(
                "`{to}` is not visible outside `{folder}`: only `{}` can be imported",
                text.join("`, `")
            )
        } else {
            return None;
        };
        Some(self.message.clone().unwrap_or(generic))
    }
}

/// Which entries match each folder that holds a local module, with the captures of the match.
type Matches = FxHashMap<String, Vec<(usize, Captures)>>;

#[derive(Debug, Default)]
pub struct Visibility {
    entries: Arc<[Entry]>,
    respect_internal: bool,
    matches: OnceLock<Matches>,
}

impl Visibility {
    pub(crate) fn fresh(&self) -> Self {
        Self {
            entries: Arc::clone(&self.entries),
            respect_internal: self.respect_internal,
            matches: OnceLock::new(),
        }
    }
    /// Test every folder of the graph against every entry once, so a dependency only looks up.
    fn matches(&self, g: &Graph) -> &Matches {
        self.matches.get_or_init(|| {
            let mut dirs: FxHashSet<&str> = FxHashSet::default();
            let mut last_dir = "";
            for m in g.modules().iter().filter(|m| m.kind == ModuleKind::Local) {
                let mut dir = parent_path(&m.path);
                if dir == last_dir {
                    continue;
                }
                last_dir = dir;
                while !dir.is_empty() && dirs.insert(dir) {
                    dir = parent_path(dir);
                }
            }
            // Sequential on purpose: this runs inside a `OnceLock` that the parallel dependency
            // checks wait on, and a nested parallel loop there can deadlock.
            let mut dirs: Vec<&str> = dirs.into_iter().collect();
            dirs.sort_unstable();
            dirs.into_iter()
                .filter_map(|dir| {
                    let slashes = dir.bytes().filter(|&b| b == b'/').count();
                    let hits: Vec<(usize, Captures)> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| {
                            e.path.exact_slashes().is_none_or(|want| slashes == want)
                                && dir.starts_with(e.path.prefix())
                        })
                        .filter_map(|(i, e)| Some((i, e.path.capture(dir)?)))
                        .collect();
                    (!hits.is_empty()).then(|| (dir.to_string(), hits))
                })
                .collect()
        })
    }
}

impl Rule for Visibility {
    const HOOKS: Hooks = Hooks::EDGE;

    fn active_hooks(&self) -> Hooks {
        if self.entries.is_empty() && !self.respect_internal {
            Hooks::empty()
        } else {
            Hooks::EDGE
        }
    }

    fn prepare(&self, cx: &RuleCtx<'_>) {
        if !self.entries.is_empty() {
            let _ = self.matches(cx.graph());
        }
    }

    fn requirements(&self) -> Analyses {
        if self.respect_internal {
            Analyses::SYMBOLS
        } else {
            Analyses::empty()
        }
    }

    fn from_configuration(value: serde_json::Value) -> Result<Self, String> {
        if value.get("marker").is_some() {
            return Err(format!(
                "invalid options for `{}`: the option `marker` was removed; write \
                 {{ \"folders\": [{{ \"path\": \"**\", \"private\": \"<marker>\" }}] }}",
                Self::NAME
            ));
        }
        let c: VisibilityConfig = parse_options(Self::NAME, value)?;
        let respect_internal = c.respect_internal;
        let mut entries = vec![];
        let mut errors = vec![];
        for (i, folder) in c.folders.into_iter().enumerate() {
            match Entry::from_config(folder, &format!("folders[{i}]")) {
                Ok(e) => entries.push(e),
                Err(e) => errors.extend(e),
            }
        }
        if errors.is_empty() {
            Ok(Self {
                entries: entries.into(),
                respect_internal,
                matches: OnceLock::new(),
            })
        } else {
            Err(format!(
                "invalid options for `{}`: {}",
                Self::NAME,
                errors.join("; ")
            ))
        }
    }

    fn check_edge(&self, e: EdgeId, cx: &RuleCtx<'_>) {
        if self.entries.is_empty() && !self.respect_internal {
            return;
        }
        let edge = cx.edge(e);
        let (from_mod, to_mod) = (cx.module(edge.from), cx.module(edge.to));
        if to_mod.kind != ModuleKind::Local {
            return;
        }
        if self.respect_internal && !to_mod.exports.is_empty() {
            let same_dir = parent_path(&from_mod.path) == parent_path(&to_mod.path);
            let same_pkg = from_mod.package == to_mod.package;
            if !same_dir || !same_pkg {
                let used = &edge.used;
                for exp in &to_mod.exports {
                    if !exp.flags.contains(ExportFlags::INTERNAL) {
                        continue;
                    }
                    let imports_it = match used {
                        UsedNames::All => false,
                        UsedNames::Names(names) => names.iter().any(|n| {
                            let base = n.split('.').next().unwrap_or(n);
                            base == exp.name
                        }),
                    };
                    if imports_it {
                        cx.report_edge_detail(
                            e,
                            format!("`{}` is marked `@internal` in `{}`", exp.name, to_mod.path),
                            format!("internal:{}", exp.name),
                        );
                    }
                }
            }
        }
        if self.entries.is_empty() {
            return;
        }
        let (from, to) = (from_mod.path.as_str(), to_mod.path.as_str());
        if parent_path(from) == parent_path(to) {
            return;
        }
        let matches = self.matches(cx.graph());
        // The folders that hold `to` but not `from`, outermost first: those below the folder that
        // the two modules share. Each is the text of `to` up to a `/`, so no list is built.
        let mut shared = true;
        for (end, _) in to.match_indices('/') {
            // `to` ends with its file name, so every `/` closes a folder
            shared = shared && from.get(..=end) == to.get(..=end);
            if shared {
                continue;
            }
            let dir = &to[..end];
            let Some(hits) = matches.get(dir) else {
                continue;
            };
            let rel = &to[end + 1..];
            for (i, caps) in hits {
                if let Some(message) = self.entries[*i].hides(to, rel, caps, dir) {
                    cx.report_edge_detail(e, message, "folder");
                    return;
                }
            }
        }
    }
}
