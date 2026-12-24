use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{OxcruiseConfig, strip_jsonc};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config {}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
    #[error("loading {} needs Node.js, which was not found on PATH. Use a .oxcruiserc.json config or install node", path.display())]
    NodeMissing { path: PathBuf },
    #[error("evaluating {} failed:\n{message}", path.display())]
    Js { path: PathBuf, message: String },
    #[error("`extends` cycle through {}", .0.display())]
    ExtendsCycle(PathBuf),
    #[error("multiple config files in {}: {}", dir.display(), files.join(", "))]
    MultipleConfigs { dir: PathBuf, files: Vec<String> },
}

/// Evaluates a JS/TS config module and returns its default export as JSON.
///
/// The standalone binary uses [`NodeSubprocessLoader`]; the napi build plugs in
/// a callback into the host Node process instead.
pub trait JsConfigLoader: Sync {
    fn load(&self, path: &Path) -> Result<serde_json::Value, ConfigError>;
}

/// Runs `node` with a tiny embedded loader script.
pub struct NodeSubprocessLoader;

const LOADER_JS: &str = r#"
import { pathToFileURL } from "node:url";
const mod = await import(pathToFileURL(process.argv[1]).href);
let cfg = mod.default ?? mod;
if (typeof cfg === "function") cfg = cfg();
cfg = await cfg;
if (cfg && typeof cfg === "object" && "default" in cfg && Object.keys(cfg).length === 1) cfg = cfg.default;
function pickArr(base, child) {
  return child && child.length ? child : (base ?? []);
}
function concatUniq(base, child) {
  const out = [...(base ?? [])];
  for (const x of child ?? []) {
    const s = JSON.stringify(x);
    if (!out.some((y) => JSON.stringify(y) === s)) out.push(x);
  }
  return out;
}
function toArr(v) {
  if (v == null) return [];
  return Array.isArray(v) ? v : [v];
}
function layer(base, child) {
  const out = { ...base, ...child };
  if (base.entries || child.entries) out.entries = pickArr(toArr(base.entries), toArr(child.entries));
  if (base.ignorePatterns || child.ignorePatterns) out.ignorePatterns = pickArr(toArr(base.ignorePatterns), toArr(child.ignorePatterns));
  if (base.doNotFollow || child.doNotFollow) out.doNotFollow = pickArr(toArr(base.doNotFollow), toArr(child.doNotFollow));
  if (base.categories || child.categories) out.categories = { ...base.categories, ...child.categories };
  if (base.settings || child.settings) out.settings = { ...base.settings, ...child.settings };
  if (base.rules || child.rules) out.rules = { ...base.rules, ...child.rules };
  if (base.forbid || child.forbid) {
    const forbid = [...(base.forbid ?? [])];
    for (const c of child.forbid ?? []) {
      const i = forbid.findIndex((r) => r.name === c.name);
      if (i >= 0) forbid[i] = c;
      else forbid.push(c);
    }
    out.forbid = forbid;
  }
  if (base.overrides || child.overrides) out.overrides = concatUniq(base.overrides, child.overrides);
  if (base.resolve || child.resolve) {
    out.resolve = {
      ...(base.resolve ?? {}),
      ...(child.resolve ?? {}),
      conditions: pickArr(toArr(base.resolve?.conditions), toArr(child.resolve?.conditions)),
      alias: { ...(base.resolve?.alias ?? {}), ...(child.resolve?.alias ?? {}) },
    };
  }
  if (base.calls || child.calls) out.calls = concatUniq(toArr(base.calls), toArr(child.calls));
  if (base.jsPlugins || child.jsPlugins) out.jsPlugins = concatUniq(base.jsPlugins, child.jsPlugins);
  if (child.symbols !== undefined) out.symbols = child.symbols;
  else if (base.symbols !== undefined) out.symbols = base.symbols;
  return out;
}
function flatten(c) {
  if (!c || typeof c !== "object") return {};
  const rawExt = c.extends;
  if (!rawExt) return c;
  const list = Array.isArray(rawExt) ? rawExt : [rawExt];
  const hasObjects = list.some((e) => e && typeof e === "object");
  if (!hasObjects) return c;
  const strExtends = [];
  let acc = {};
  for (const item of list) {
    if (typeof item === "string") {
      strExtends.push(item);
    } else if (item && typeof item === "object") {
      const flat = flatten(item);
      for (const s of toArr(flat.extends)) if (typeof s === "string") strExtends.push(s);
      const { extends: _, ...rest } = flat;
      acc = layer(acc, rest);
    }
  }
  const { extends: _, ...own } = c;
  const merged = layer(acc, own);
  if (strExtends.length) merged.extends = strExtends;
  else delete merged.extends;
  return merged;
}
process.stdout.write(JSON.stringify(flatten(cfg ?? {})));
"#;

impl JsConfigLoader for NodeSubprocessLoader {
    fn load(&self, path: &Path) -> Result<serde_json::Value, ConfigError> {
        let mut cmd = Command::new("node");
        cmd.arg("--no-warnings");
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("ts" | "mts" | "cts")
        ) {
            cmd.arg("--experimental-strip-types");
        }
        cmd.args(["--input-type=module", "-e", LOADER_JS]).arg(path);
        let out = cmd.output().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ConfigError::NodeMissing {
                    path: path.to_path_buf(),
                }
            } else {
                ConfigError::Io {
                    path: path.to_path_buf(),
                    source: e,
                }
            }
        })?;
        if !out.status.success() {
            return Err(ConfigError::Js {
                path: path.to_path_buf(),
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        serde_json::from_slice(&out.stdout).map_err(|e| ConfigError::Js {
            path: path.to_path_buf(),
            message: format!("config did not serialise to JSON: {e}"),
        })
    }
}

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: OxcruiseConfig,
    /// The file the config came from, if any.
    pub path: Option<PathBuf>,
    pub warnings: Vec<String>,
}

const NATIVE_NAMES: &[&str] = &[
    "oxcruise.config.ts",
    "oxcruise.config.mts",
    ".oxcruiserc.json",
    ".oxcruiserc.jsonc",
];

/// Find a config file in `dir` (not its parents). Errors if more than one native config exists.
pub fn discover(dir: &Path) -> Result<Option<PathBuf>, ConfigError> {
    let found: Vec<(&str, PathBuf)> = NATIVE_NAMES
        .iter()
        .filter_map(|&n| {
            let p = dir.join(n);
            p.is_file().then_some((n, p))
        })
        .collect();
    match found.len() {
        0 => Ok(None),
        1 => Ok(Some(found.into_iter().next().unwrap().1)),
        _ => Err(ConfigError::MultipleConfigs {
            dir: dir.to_path_buf(),
            files: found.into_iter().map(|(n, _)| n.to_string()).collect(),
        }),
    }
}

pub struct ConfigLoader<'a> {
    js: &'a dyn JsConfigLoader,
}

impl<'a> ConfigLoader<'a> {
    pub fn new(js: &'a dyn JsConfigLoader) -> Self {
        Self { js }
    }

    pub fn load(&self, path: &Path) -> Result<LoadedConfig, ConfigError> {
        let mut stack = vec![];
        let config = self.load_rec(path, false, &mut stack)?;
        Ok(LoadedConfig {
            config,
            path: Some(path.to_path_buf()),
            warnings: vec![],
        })
    }

    /// Read a dependency-cruiser config (`.json`, or `.js`/`.cjs`/`.mjs` through Node) and
    /// convert it. Relative `extends` files are converted and layered underneath.
    pub fn import_depcruise(&self, path: &Path) -> Result<LoadedConfig, ConfigError> {
        let mut warnings = vec![];
        let mut stack = vec![];
        let config = self.import_depcruise_rec(path, &mut stack, &mut warnings)?;
        Ok(LoadedConfig {
            config,
            path: Some(path.to_path_buf()),
            warnings,
        })
    }

    fn import_depcruise_rec(
        &self,
        path: &Path,
        stack: &mut Vec<PathBuf>,
        warnings: &mut Vec<String>,
    ) -> Result<OxcruiseConfig, ConfigError> {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if stack.contains(&canonical) {
            return Err(ConfigError::ExtendsCycle(canonical));
        }
        stack.push(canonical);
        let (own, w) = crate::depcruise::import(&self.read_value(path)?);
        warnings.extend(w.into_iter().map(|w| format!("{}: {w}", path.display())));
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut merged = OxcruiseConfig::default();
        for ext in &own.extends {
            let base = self.import_depcruise_rec(&dir.join(ext), stack, warnings)?;
            merged = merged.layered(&base);
        }
        stack.pop();
        Ok(merged.layered(&own))
    }

    fn read_value(&self, path: &Path) -> Result<serde_json::Value, ConfigError> {
        match path.extension().and_then(|e| e.to_str()) {
            Some("json" | "jsonc") | None => {
                let text = std::fs::read_to_string(path).map_err(|e| ConfigError::Io {
                    path: path.to_path_buf(),
                    source: e,
                })?;
                serde_json::from_str(&strip_jsonc(&text)).map_err(|e| ConfigError::Invalid {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })
            }
            _ => self.js.load(path),
        }
    }

    fn load_rec(
        &self,
        path: &Path,
        rebase: bool,
        stack: &mut Vec<PathBuf>,
    ) -> Result<OxcruiseConfig, ConfigError> {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if stack.contains(&canonical) {
            return Err(ConfigError::ExtendsCycle(canonical));
        }
        stack.push(canonical);

        let raw = self.read_value(path)?;
        let mut own: OxcruiseConfig =
            serde::Deserialize::deserialize(&raw).map_err(|e| ConfigError::Invalid {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;

        let dir = path.parent().unwrap_or(Path::new("."));
        let mut merged = OxcruiseConfig::default();
        for ext in &own.extends {
            let target = resolve_extends(dir, ext)?;
            let base = self.load_rec(&target, true, stack)?;
            merged = merged.layered(&base);
        }
        if rebase {
            rebase_relative_paths(&mut own, dir);
        }
        let result = merged.layered(&own);
        stack.pop();
        Ok(result)
    }
}

fn resolve_extends(dir: &Path, spec: &str) -> Result<PathBuf, ConfigError> {
    if spec.starts_with('.') || Path::new(spec).is_absolute() {
        return Ok(dir.join(spec));
    }
    let direct = dir.join(spec);
    if direct.is_file() {
        return Ok(direct);
    }
    let resolver = oxc_resolver::Resolver::new(oxc_resolver::ResolveOptions {
        condition_names: vec!["import".into(), "node".into(), "default".into()],
        extensions: vec![
            ".json".into(),
            ".jsonc".into(),
            ".ts".into(),
            ".mts".into(),
            ".js".into(),
            ".mjs".into(),
            ".cjs".into(),
        ],
        main_fields: vec!["module".into(), "main".into()],
        ..Default::default()
    });
    match resolver.resolve(dir, spec) {
        Ok(res) => Ok(res.into_path_buf()),
        Err(_) => Err(ConfigError::Io {
            path: direct,
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("cannot resolve extended config `{spec}`"),
            ),
        }),
    }
}

fn rebase_path(base_dir: &Path, raw: &str) -> String {
    let joined = base_dir.join(raw);
    joined
        .canonicalize()
        .unwrap_or(joined)
        .to_string_lossy()
        .into_owned()
}

fn rebase_relative_paths(cfg: &mut OxcruiseConfig, base_dir: &Path) {
    for plugin in &mut cfg.js_plugins {
        match plugin {
            crate::JsPlugin::Path(s) if s.starts_with('.') => {
                *s = rebase_path(base_dir, s);
            }
            crate::JsPlugin::Aliased(a) if a.specifier.starts_with('.') => {
                a.specifier = rebase_path(base_dir, &a.specifier);
            }
            _ => {}
        }
    }
    if let Some(tsconfig) = &mut cfg.resolve.tsconfig
        && !Path::new(tsconfig.as_str()).is_absolute()
    {
        *tsconfig = rebase_path(base_dir, tsconfig);
    }
    for targets in cfg.resolve.alias.values_mut() {
        match targets {
            crate::OneOrMany::One(s) if s.starts_with('.') => {
                *s = rebase_path(base_dir, s);
            }
            crate::OneOrMany::Many(vs) => {
                for s in vs {
                    if s.starts_with('.') {
                        *s = rebase_path(base_dir, s);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoJs;
    impl JsConfigLoader for NoJs {
        fn load(&self, path: &Path) -> Result<serde_json::Value, ConfigError> {
            panic!("unexpected js load of {}", path.display())
        }
    }

    #[test]
    fn json_with_extends() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("base.json"),
            r#"{ "entries": ["src"], "rules": { "circular-dependencies": "warn" } }"#,
        )
        .unwrap();
        std::fs::write(
            d.path().join(".oxcruiserc.json"),
            r#"{
              // comment
              "extends": ["./base.json"],
              "rules": { "orphan-modules": "off", },
            }"#,
        )
        .unwrap();
        let found = discover(d.path()).unwrap().unwrap();
        assert!(found.ends_with(".oxcruiserc.json"));
        let c = ConfigLoader::new(&NoJs).load(&found).unwrap().config;
        assert_eq!(c.entries, ["src"]);
        assert_eq!(
            c.rules["circular-dependencies"].parts().0,
            Some(crate::Level::Warn)
        );
        assert_eq!(c.rules["orphan-modules"].parts().0, Some(crate::Level::Off));
    }

    #[test]
    fn native_config_discovery_and_conflict() {
        let d = tempfile::tempdir().unwrap();
        for name in [
            "oxcruise.config.js",
            "oxcruise.config.mjs",
            ".dependency-cruiser.json",
            ".dependency-cruiser.cjs",
        ] {
            std::fs::write(d.path().join(name), "{}").unwrap();
        }
        assert!(discover(d.path()).unwrap().is_none());
        std::fs::write(d.path().join(".oxcruiserc.jsonc"), "{}").unwrap();
        assert!(
            discover(d.path())
                .unwrap()
                .unwrap()
                .ends_with(".oxcruiserc.jsonc")
        );
        // Adding a second native config in the same directory is an error.
        std::fs::write(d.path().join("oxcruise.config.ts"), "").unwrap();
        assert!(matches!(
            discover(d.path()),
            Err(ConfigError::MultipleConfigs { .. })
        ));
    }

    #[test]
    fn extends_resolves_npm_package() {
        let d = tempfile::tempdir().unwrap();
        let pkg = d.path().join("node_modules/@acme/oxcruise-config");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"@acme/oxcruise-config","main":"index.json"}"#,
        )
        .unwrap();
        std::fs::write(
            pkg.join("index.json"),
            r#"{"entries":["src"],"rules":{"circular-dependencies":"warn"}}"#,
        )
        .unwrap();
        let cfg_path = d.path().join(".oxcruiserc.json");
        std::fs::write(&cfg_path, r#"{"extends":["@acme/oxcruise-config"]}"#).unwrap();
        let c = ConfigLoader::new(&NoJs).load(&cfg_path).unwrap().config;
        assert_eq!(c.entries, ["src"]);
        assert_eq!(
            c.rules["circular-dependencies"].parts().0,
            Some(crate::Level::Warn)
        );
    }

    #[test]
    fn errors_are_specific() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("c.json");
        std::fs::write(&p, r#"{ "entires": [] }"#).unwrap();
        let err = ConfigLoader::new(&NoJs).load(&p).unwrap_err().to_string();
        assert!(
            err.contains("entires") && err.contains("unknown field"),
            "{err}"
        );

        // presets are gone: `extends` takes file paths only
        std::fs::write(&p, r#"{ "extends": ["oxcruise:recommended"] }"#).unwrap();
        assert!(matches!(
            ConfigLoader::new(&NoJs).load(&p),
            Err(ConfigError::Io { .. })
        ));

        std::fs::write(&p, r#"{ "extends": ["./c.json"] }"#).unwrap();
        assert!(matches!(
            ConfigLoader::new(&NoJs).load(&p),
            Err(ConfigError::ExtendsCycle(_))
        ));
    }

    #[test]
    fn node_subprocess_loads_ts_and_cjs() {
        if Command::new("node").arg("--version").output().is_err() {
            eprintln!("node not installed; skipping");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let ts = d.path().join("oxcruise.config.ts");
        std::fs::write(
            &ts,
            "const entries: string[] = ['src'];\nexport default { entries, rules: { 'circular-dependencies': 'error' as const } };\n",
        )
        .unwrap();
        let l = ConfigLoader::new(&NodeSubprocessLoader);
        assert_eq!(l.load(&ts).unwrap().config.entries, ["src"]);

        let bad = d.path().join("bad.config.mjs");
        std::fs::write(&bad, "throw new Error('boom');\n").unwrap();
        let err = l.load(&bad).unwrap_err().to_string();
        assert!(err.contains("boom"), "{err}");
    }
}
