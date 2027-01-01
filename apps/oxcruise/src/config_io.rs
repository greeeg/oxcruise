//! Locating, loading and writing the config for a run.

use std::path::Path;

use oxcruise_config::{
    ConfigLoader, ForbidRule, FromSpec, JsConfigLoader, JsPlugin, Override, OxcruiseConfig, Paths,
    discover,
};

pub(crate) struct Loaded {
    pub config: OxcruiseConfig,
    pub warnings: Vec<String>,
}

/// Prefix a glob pattern with a package's relative directory, preserving a leading `!`.
fn scope_glob(rel_dir: &str, pattern: &str) -> String {
    if let Some(rest) = pattern.strip_prefix('!') {
        format!("!{rel_dir}/{rest}")
    } else {
        format!("{rel_dir}/{pattern}")
    }
}

/// "No file found" gives the defaults.
pub(crate) fn load(
    cwd: &Path,
    explicit: Option<&Path>,
    disable_nested_config: bool,
    js: &dyn JsConfigLoader,
) -> Result<Loaded, String> {
    let mut warnings = vec![];
    let mut config = match explicit {
        Some(p) => {
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            if !p.is_file() {
                return Err(format!("config file {} does not exist", p.display()));
            }
            let loaded = ConfigLoader::new(js).load(&p).map_err(|e| e.to_string())?;
            warnings.extend(loaded.warnings);
            loaded.config
        }
        None => match discover(cwd).map_err(|e| e.to_string())? {
            Some(p) => {
                let loaded = ConfigLoader::new(js).load(&p).map_err(|e| e.to_string())?;
                warnings.extend(loaded.warnings);
                loaded.config
            }
            None => OxcruiseConfig::default(),
        },
    };

    if explicit.is_none() && !disable_nested_config {
        apply_nested_configs(cwd, js, &mut config, &mut warnings)?;
    }

    Ok(Loaded { config, warnings })
}

fn apply_nested_configs(
    cwd: &Path,
    js: &dyn JsConfigLoader,
    root: &mut OxcruiseConfig,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let ws = oxcruise_resolve::Workspace::discover(cwd);
    if ws.packages.is_empty() {
        return Ok(());
    }
    let mut pkgs: Vec<_> = ws
        .packages
        .iter()
        .filter(|p| !p.rel_dir.is_empty())
        .collect();
    pkgs.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir));

    for pkg in pkgs {
        let pkg_dir = cwd.join(&pkg.rel_dir);
        let Some(cfg_path) = discover(&pkg_dir).map_err(|e| e.to_string())? else {
            continue;
        };
        let loaded = ConfigLoader::new(js)
            .load(&cfg_path)
            .map_err(|e| e.to_string())?;
        warnings.extend(loaded.warnings);
        let nested = loaded.config;
        let scope = format!("{}/**", pkg.rel_dir);

        // Scope ignorePatterns to the package directory.
        for pat in nested.ignore_patterns {
            let scoped = scope_glob(&pkg.rel_dir, &pat);
            if !root.ignore_patterns.contains(&scoped) {
                root.ignore_patterns.push(scoped);
            }
        }

        // Scope forbid rules to the package directory.
        for mut rule in nested.forbid {
            if root.forbid.iter().any(|r| r.name == rule.name) {
                rule.name = format!("{}:{}", pkg.rel_dir, rule.name);
            }
            let scope_paths = |p: Paths| match p {
                Paths::One(s) => Paths::One(scope_glob(&pkg.rel_dir, &s)),
                Paths::Many(ps) => Paths::Many(
                    ps.into_iter()
                        .map(|s| scope_glob(&pkg.rel_dir, &s))
                        .collect(),
                ),
            };
            rule.from = Some(match rule.from {
                None => FromSpec::Paths(Paths::One(scope.clone())),
                Some(FromSpec::Paths(p)) => FromSpec::Paths(scope_paths(p)),
                Some(FromSpec::Cond(mut c)) => {
                    c.path = Some(match c.path {
                        None => Paths::One(scope.clone()),
                        Some(p) => scope_paths(p),
                    });
                    FromSpec::Cond(c)
                }
            });
            root.forbid.push(ForbidRule { ..rule });
        }

        // Translate package-level categories & rules into a directory-scoped override.
        if !nested.categories.is_empty() || !nested.rules.is_empty() {
            root.overrides.push(Override {
                files: vec![scope.clone()],
                categories: nested.categories,
                rules: nested.rules,
            });
        }

        // Scope package-level overrides to the package directory.
        for o in nested.overrides {
            root.overrides.push(Override {
                files: o
                    .files
                    .into_iter()
                    .map(|f| scope_glob(&pkg.rel_dir, &f))
                    .collect(),
                categories: o.categories,
                rules: o.rules,
            });
        }

        // Rebase relative JS plugin paths against the package directory.
        for plugin in nested.js_plugins {
            let rebased = match plugin {
                JsPlugin::Path(s) if s.starts_with('.') => {
                    let p = pkg_dir.join(&s);
                    JsPlugin::Path(p.canonicalize().unwrap_or(p).to_string_lossy().into_owned())
                }
                JsPlugin::Aliased(mut a) if a.specifier.starts_with('.') => {
                    let p = pkg_dir.join(&a.specifier);
                    a.specifier = p.canonicalize().unwrap_or(p).to_string_lossy().into_owned();
                    JsPlugin::Aliased(a)
                }
                other => other,
            };
            if !root.js_plugins.contains(&rebased) {
                root.js_plugins.push(rebased);
            }
        }

        for call in nested.calls {
            if !root.calls.contains(&call) {
                root.calls.push(call);
            }
        }
    }
    Ok(())
}

/// Write `json` as a new config file, never over an existing one. A `.json` target gets a
/// `$schema`; anything else gets `defineConfig(...)` preceded by one `//` line per header line.
pub(crate) fn write_new(
    target: &Path,
    json: serde_json::Value,
    header: &[String],
) -> Result<(), String> {
    if target.exists() {
        return Err(format!("{} already exists", target.display()));
    }
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let is_json = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "json" | "jsonc"));
    let body = if is_json {
        let mut json = json;
        if let Some(o) = json.as_object_mut() {
            let mut with_schema = serde_json::Map::new();
            with_schema.insert(
                "$schema".into(),
                "./node_modules/oxcruise/configuration_schema.json".into(),
            );
            with_schema.extend(std::mem::take(o));
            json = with_schema.into();
        }
        use std::fmt::Write as _;
        let mut s = String::new();
        for line in header {
            let _ = writeln!(s, "// {line}");
        }
        s.push_str(&serde_json::to_string_pretty(&json).expect("json"));
        s.push('\n');
        s
    } else {
        use std::fmt::Write as _;
        let mut s = String::new();
        for line in header {
            let _ = writeln!(s, "// {line}");
        }
        s.push_str("import { defineConfig } from \"oxcruise\";\n\nexport default defineConfig(");
        s.push_str(&serde_json::to_string_pretty(&json).expect("json"));
        s.push_str(");\n");
        s
    };
    std::fs::write(target, body).map_err(|e| format!("cannot write {}: {e}", target.display()))
}

/// `-c FILE` (relative to `cwd`), or `oxcruise.config.ts`: where `--init` writes.
pub(crate) fn write_target(cwd: &Path, config: Option<&Path>) -> std::path::PathBuf {
    match config {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => cwd.join(p),
        None => cwd.join("oxcruise.config.ts"),
    }
}
