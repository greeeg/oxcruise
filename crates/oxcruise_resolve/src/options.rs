use std::path::PathBuf;
use std::sync::Arc;

use oxc_resolver::{
    AliasValue, ResolveOptions, TsconfigDiscovery, TsconfigOptions, TsconfigReferences,
};

use crate::OverlayFs;

#[derive(Debug, Clone, Default)]
pub enum TsconfigMode {
    /// Nearest tsconfig per file, following project references.
    #[default]
    Auto,
    /// One explicit tsconfig for every file.
    File(PathBuf),
    /// Disabled (e.g. when project walk confirmed no `tsconfig*.json`/`jsconfig*.json` exists).
    None,
}

#[derive(Debug, Clone)]
pub struct ResolveConfig {
    /// Absolute cruise root; relative module paths are computed against it.
    pub root: PathBuf,
    /// `(prefix, targets)` aliases from config.
    pub alias: Vec<(String, Vec<String>)>,
    /// Export/import condition names tried before `import`/`require`, `node` and `default`.
    pub conditions: Vec<String>,
    pub tsconfig: TsconfigMode,
    /// Worker threads for workspace discovery; `None` uses all cores.
    pub threads: Option<usize>,
    /// Optional in-memory filesystem overlay (used by `--diff` to resolve against a base commit).
    pub overlay: Option<Arc<OverlayFs>>,
}

impl ResolveConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: crate::simplify_path(&root.into()),
            alias: vec![],
            conditions: vec![],
            tsconfig: TsconfigMode::Auto,
            threads: None,
            overlay: None,
        }
    }
}

/// Source extensions first, declaration files last: a runtime dependency graph wants
/// `index.js` over `index.d.ts` when a package has no `main`.
pub(crate) const DEFAULT_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json", ".node", ".vue",
    ".svelte", ".astro", ".mdx", ".d.ts", ".d.mts", ".d.cts",
];

/// Which export condition decides between dual ESM/CJS packages, as in Node:
/// `import`/`export`/`import()` use `import`, `require()` uses `require`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveMode {
    Esm,
    Cjs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StylesheetKind {
    Css,
    Sass,
    Less,
}

pub(crate) fn to_oxc_stylesheet(c: &ResolveConfig, kind: StylesheetKind) -> ResolveOptions {
    let (extra_conds, exts, main_fields): (&[&str], &[&str], &[&str]) = match kind {
        StylesheetKind::Css => (
            &["style", "import", "default"],
            &[".css", ".scss", ".sass", ".less"],
            &["style", "module", "main"],
        ),
        StylesheetKind::Sass => (
            &["sass", "style", "import", "default"],
            &[".scss", ".sass", ".css"],
            &["sass", "style", "module", "main"],
        ),
        StylesheetKind::Less => (
            &["style", "import", "default"],
            &[".less", ".css"],
            &["style", "module", "main"],
        ),
    };
    let mut conditions: Vec<String> = vec![];
    for n in c
        .conditions
        .iter()
        .map(String::as_str)
        .chain(extra_conds.iter().copied())
    {
        if !conditions.iter().any(|existing| existing == n) {
            conditions.push(n.to_string());
        }
    }
    ResolveOptions {
        cwd: Some(c.root.clone()),
        tsconfig: match &c.tsconfig {
            TsconfigMode::Auto => Some(TsconfigDiscovery::Auto),
            TsconfigMode::File(p) => Some(TsconfigDiscovery::Manual(TsconfigOptions {
                config_file: crate::simplify_path(p),
                references: TsconfigReferences::Auto,
            })),
            TsconfigMode::None => None,
        },
        alias: c
            .alias
            .iter()
            .map(|(k, vs)| {
                (
                    k.clone(),
                    vs.iter()
                        .map(|v| AliasValue::Path(simplify_str(v)))
                        .collect(),
                )
            })
            .collect(),
        condition_names: conditions,
        extensions: exts.iter().map(|s| (*s).to_string()).collect(),
        main_fields: main_fields.iter().map(|s| (*s).to_string()).collect(),
        ..ResolveOptions::default()
    }
}

pub(crate) fn to_oxc(c: &ResolveConfig, mode: ResolveMode) -> ResolveOptions {
    let runtime = match mode {
        ResolveMode::Esm => "import",
        ResolveMode::Cjs => "require",
    };
    // user conditions first, so `["source"]` beats `import` for workspace packages
    let mut conditions: Vec<String> = vec![];
    for n in c
        .conditions
        .iter()
        .map(String::as_str)
        .chain([runtime, "node", "default"])
    {
        if !conditions.iter().any(|c| c == n) {
            conditions.push(n.to_string());
        }
    }

    let ext_alias = |from: &str, to: &[&str]| {
        (
            from.to_string(),
            to.iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>(),
        )
    };

    ResolveOptions {
        cwd: Some(c.root.clone()),
        tsconfig: match &c.tsconfig {
            TsconfigMode::Auto => Some(TsconfigDiscovery::Auto),
            TsconfigMode::File(p) => Some(TsconfigDiscovery::Manual(TsconfigOptions {
                config_file: crate::simplify_path(p),
                references: TsconfigReferences::Auto,
            })),
            TsconfigMode::None => None,
        },
        alias: c
            .alias
            .iter()
            .map(|(k, vs)| {
                (
                    k.clone(),
                    vs.iter()
                        .map(|v| AliasValue::Path(simplify_str(v)))
                        .collect(),
                )
            })
            .collect(),
        condition_names: conditions,
        extension_alias: vec![
            ext_alias(".js", &[".js", ".ts", ".tsx"]),
            ext_alias(".jsx", &[".jsx", ".tsx"]),
            ext_alias(".mjs", &[".mjs", ".mts"]),
            ext_alias(".cjs", &[".cjs", ".cts"]),
        ],
        extensions: DEFAULT_EXTENSIONS
            .iter()
            .map(std::string::ToString::to_string)
            .collect(),
        main_fields: match mode {
            ResolveMode::Esm => vec!["module".into(), "main".into()],
            ResolveMode::Cjs => vec!["main".into()],
        },
        builtin_modules: true,
        ..ResolveOptions::default()
    }
}

/// `simplify_path` for alias targets, which are strings (and may be bare package names).
fn simplify_str(v: &str) -> String {
    crate::simplify_path(std::path::Path::new(v))
        .to_string_lossy()
        .into_owned()
}
