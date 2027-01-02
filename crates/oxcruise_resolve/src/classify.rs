use std::path::{Path, PathBuf};

use oxc_resolver::{ResolveError, TsConfig};
use oxcruise_core::DepKinds;

use crate::{Manifest, Resolver};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A project file (not under `node_modules`).
    Local(PathBuf),
    /// A file inside an installed package.
    Npm {
        path: PathBuf,
        package: String,
    },
    /// A Node.js builtin, without the `node:` prefix.
    Core(String),
    Unresolved(String),
    /// Not a dependency at all (`http:`, `data:` URLs): the edge is dropped.
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub target: Target,
    /// Resolution-derived kinds: `local`, `npm-*`, `aliased-*`, `core`, `unknown`, ...
    pub kinds: DepKinds,
}

/// Builtins that Node.js has deprecated.
const DEPRECATED_CORE: &[&str] = &[
    "_linklist",
    "_stream_wrap",
    "constants",
    "domain",
    "freelist",
    "punycode",
    "smalloc",
    "sys",
];

pub fn is_skipped_specifier(spec: &str) -> bool {
    ["http:", "https:", "data:", "//", "blob:"]
        .iter()
        .any(|p| spec.starts_with(p))
}

/// Whether `spec` has a custom URL-like scheme (`uno:icons.css`, `virtual:pwa-register`,
/// `cloudflare:workers`, `bun:sqlite`, `astro:content`, `directcss:./x`) that is not `node:`
/// or `file:` and not a Windows drive prefix (`C:\...`). Checked after configured aliases and
/// tsconfig paths so explicit aliases for virtual schemes still resolve.
pub fn is_custom_scheme_specifier(spec: &str) -> bool {
    let Some((scheme, _)) = spec.split_once(':') else {
        return false;
    };
    if scheme.len() <= 1 {
        return false;
    }
    let bytes = scheme.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return false;
    }
    !scheme.eq_ignore_ascii_case("node") && !scheme.eq_ignore_ascii_case("file")
}

pub fn core(resolved: &str) -> Resolved {
    let name = resolved.strip_prefix("node:").unwrap_or(resolved);
    let mut kinds = DepKinds::CORE;
    if DEPRECATED_CORE.contains(&name) {
        kinds |= DepKinds::DEPRECATED;
    }
    Resolved {
        target: Target::Core(name.to_string()),
        kinds,
    }
}

pub(crate) fn unresolved(err: &ResolveError) -> Resolved {
    Resolved {
        target: Target::Unresolved(err.to_string()),
        kinds: DepKinds::UNKNOWN,
    }
}

pub(crate) enum ManifestLookup<'a> {
    Uncached,
    Known(Option<&'a Manifest>),
    Lazy(&'a mut Option<Option<std::sync::Arc<Manifest>>>),
}

/// Like [`resolved`], but skips alias classification (used when a `tsconfig.paths` pattern
/// matched the specifier without resolving a target, so fallback probes do not mark the result
/// as aliased while still preserving `Target::Npm` classification for `node_modules` paths).
pub(crate) fn resolved_without_alias(
    r: &Resolver,
    from_file: &Path,
    from_manifest: ManifestLookup<'_>,
    spec: &str,
    path: PathBuf,
) -> Resolved {
    if let Some((package, pkg_dir)) = npm_package_and_dir(&path) {
        let from_dir = from_file.parent().unwrap_or(from_file);
        return npm(r, from_dir, from_manifest, spec, path, package, &pkg_dir);
    }
    Resolved {
        target: Target::Local(path),
        kinds: DepKinds::LOCAL,
    }
}

pub(crate) fn resolved(
    r: &Resolver,
    from_file: &Path,
    from_manifest: ManifestLookup<'_>,
    from_tsconfig: Option<Option<&TsConfig>>,
    spec: &str,
    path: PathBuf,
) -> Resolved {
    if let Some((package, pkg_dir)) = npm_package_and_dir(&path) {
        let from_dir = from_file.parent().unwrap_or(from_file);
        return npm(r, from_dir, from_manifest, spec, path, package, &pkg_dir);
    }

    let mut kinds = DepKinds::LOCAL;
    if !is_relative_or_absolute(spec) {
        kinds |= aliased_kind(r, from_file, from_tsconfig, spec);
    } else if spec.starts_with('/') {
        kinds |= explicit_aliased_kind(r, from_file, from_tsconfig, spec);
    }
    Resolved {
        target: Target::Local(path),
        kinds,
    }
}

fn npm(
    r: &Resolver,
    from_dir: &Path,
    from_manifest: ManifestLookup<'_>,
    spec: &str,
    path: PathBuf,
    package: String,
    pkg_dir: &Path,
) -> Resolved {
    // The name written in the import is what the project declared; fall back to the package
    // the file lives in, and only then to the `@types/*` counterpart (types-only installs).
    let written = bare_package_name(spec);
    let mut kinds = DepKinds::empty();
    let owned_manifest;
    let manifest = match from_manifest {
        ManifestLookup::Known(m) => m,
        ManifestLookup::Uncached => {
            owned_manifest = r.nearest_manifest(from_dir);
            owned_manifest.as_deref()
        }
        ManifestLookup::Lazy(slot) => slot
            .get_or_insert_with(|| r.nearest_manifest(from_dir))
            .as_deref(),
    };
    if let Some(m) = manifest {
        if let Some(w) = written {
            kinds |= m.sections_for(w);
        }
        if kinds.is_empty() {
            kinds |= m.sections_for(&package);
        }
        if kinds.is_empty() {
            if let Some(w) = written {
                kinds |= m.sections_for(&types_counterpart(w));
            }
            if written != Some(package.as_str()) {
                kinds |= m.sections_for(&types_counterpart(&package));
            }
        }
    }
    if kinds.is_empty() {
        kinds = DepKinds::NPM_NO_PKG;
    }
    if r.manifests.is_deprecated(pkg_dir) {
        kinds |= DepKinds::DEPRECATED;
    }
    Resolved {
        target: Target::Npm { path, package },
        kinds,
    }
}

/// `foo` <-> `@types/foo`, `@scope/foo` <-> `@types/scope__foo`.
fn types_counterpart(name: &str) -> String {
    match name.strip_prefix("@types/") {
        Some(rest) => match rest.split_once("__") {
            Some((scope, pkg)) => format!("@{scope}/{pkg}"),
            None => rest.to_string(),
        },
        None => match name.strip_prefix('@').and_then(|n| n.split_once('/')) {
            Some((scope, pkg)) => format!("@types/{scope}__{pkg}"),
            None => format!("@types/{name}"),
        },
    }
}

/// `a/b/node_modules/@scope/pkg/x.js` -> `("@scope/pkg", "a/b/node_modules/@scope/pkg")`
/// (last `node_modules` wins, which handles pnpm stores). Zero allocations for local paths.
pub(crate) fn npm_package_and_dir(path: &Path) -> Option<(String, PathBuf)> {
    let mut prev1: Option<&str> = None;
    let mut prev2: Option<&str> = None;
    let mut cur = path;
    loop {
        let name = cur.file_name().and_then(|s| s.to_str());
        if name == Some("node_modules") {
            let first = prev1?;
            return if first.starts_with('@') {
                let second = prev2?;
                Some((format!("{first}/{second}"), cur.join(first).join(second)))
            } else {
                Some((first.to_string(), cur.join(first)))
            };
        }
        prev2 = prev1;
        prev1 = name;
        cur = cur.parent()?;
    }
}

/// `a/b/node_modules/@scope/pkg/x.js` -> `@scope/pkg` (last `node_modules` wins, which handles pnpm stores).
#[cfg(test)]
pub(crate) fn package_from_path(path: &Path) -> Option<String> {
    npm_package_and_dir(path).map(|(pkg, _)| pkg)
}

/// `lodash/fp` -> `lodash`, `@a/b/c` -> `@a/b`; `None` for relative, `#`, or scheme specifiers.
pub use oxcruise_core::bare_package_name_str as bare_package_name;

fn is_relative_or_absolute(spec: &str) -> bool {
    spec == "."
        || spec == ".."
        || spec.starts_with("./")
        || spec.starts_with("../")
        || spec.starts_with('/')
}

/// Which mechanism turned a bare specifier into a project file.
fn aliased_kind(
    r: &Resolver,
    from_file: &Path,
    from_tsconfig: Option<Option<&TsConfig>>,
    spec: &str,
) -> DepKinds {
    let base = DepKinds::ALIASED;
    if spec.starts_with('#') {
        return base | DepKinds::ALIASED_SUBPATH_IMPORT;
    }
    if r.config().alias.iter().any(|(k, _)| alias_matches(k, spec)) {
        return base | DepKinds::ALIASED_CONFIG;
    }
    if let Some(name) = bare_package_name(spec)
        && r.workspace().by_name(name).is_some()
    {
        return base | DepKinds::ALIASED_WORKSPACE;
    }
    if !matches!(r.config().tsconfig, crate::TsconfigMode::None) {
        let owned_ts;
        let ts = match from_tsconfig {
            Some(ts) => ts,
            None => {
                owned_ts = r
                    .oxc(crate::ResolveMode::Esm)
                    .find_tsconfig(from_file)
                    .ok()
                    .flatten();
                owned_ts.as_deref()
            }
        };
        if let Some(ts) = ts {
            if tsconfig_paths_match(ts, spec) {
                return base | DepKinds::ALIASED_TSCONFIG | DepKinds::ALIASED_TSCONFIG_PATHS;
            }
            if ts.compiler_options.base_url.is_some() {
                return base | DepKinds::ALIASED_TSCONFIG | DepKinds::ALIASED_TSCONFIG_BASE_URL;
            }
        }
    }
    base
}

/// Which explicit alias mechanism (`config.alias` or `tsconfig.paths`) matched `spec`, or empty
/// when `spec` is a plain path (used for leading-slash aliases like `/@/utils`).
fn explicit_aliased_kind(
    r: &Resolver,
    from_file: &Path,
    from_tsconfig: Option<Option<&TsConfig>>,
    spec: &str,
) -> DepKinds {
    if r.config().alias.iter().any(|(k, _)| alias_matches(k, spec)) {
        return DepKinds::ALIASED | DepKinds::ALIASED_CONFIG;
    }
    if !matches!(r.config().tsconfig, crate::TsconfigMode::None) {
        let owned_ts;
        let ts = match from_tsconfig {
            Some(ts) => ts,
            None => {
                owned_ts = r
                    .oxc(crate::ResolveMode::Esm)
                    .find_tsconfig(from_file)
                    .ok()
                    .flatten();
                owned_ts.as_deref()
            }
        };
        if let Some(ts) = ts
            && tsconfig_paths_match(ts, spec)
        {
            return DepKinds::ALIASED
                | DepKinds::ALIASED_TSCONFIG
                | DepKinds::ALIASED_TSCONFIG_PATHS;
        }
    }
    DepKinds::empty()
}

pub(crate) fn alias_matches(key: &str, spec: &str) -> bool {
    match key.strip_suffix('$') {
        Some(exact) => spec == exact,
        None => {
            spec == key
                || spec
                    .strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
    }
}

/// Whether `spec` matches an explicitly configured `alias` or `tsconfig.paths` mapping.
/// Used to avoid silently skipping custom-scheme specifiers (`virtual:api`) that have a broken
/// configured alias or path mapping.
pub(crate) fn has_explicit_alias_or_tsconfig_path(
    r: &Resolver,
    from_file: &Path,
    from_tsconfig: Option<Option<&TsConfig>>,
    spec: &str,
) -> bool {
    if r.config().alias.iter().any(|(k, _)| alias_matches(k, spec)) {
        return true;
    }
    if !matches!(r.config().tsconfig, crate::TsconfigMode::None) {
        let owned_ts;
        let ts = match from_tsconfig {
            Some(ts) => ts,
            None => {
                owned_ts = r
                    .oxc(crate::ResolveMode::Esm)
                    .find_tsconfig(from_file)
                    .ok()
                    .flatten();
                owned_ts.as_deref()
            }
        };
        if let Some(ts) = ts
            && tsconfig_paths_match(ts, spec)
        {
            return true;
        }
    }
    false
}

pub fn tsconfig_paths_match(ts: &TsConfig, spec: &str) -> bool {
    let Some(paths) = &ts.compiler_options.paths else {
        return false;
    };
    paths.keys().any(|k| match k.split_once('*') {
        None => k == spec,
        Some((pre, post)) => {
            spec.len() >= pre.len() + post.len() && spec.starts_with(pre) && spec.ends_with(post)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_names() {
        assert_eq!(types_counterpart("react"), "@types/react");
        assert_eq!(types_counterpart("@types/react"), "react");
        assert_eq!(types_counterpart("@babel/core"), "@types/babel__core");
        assert_eq!(types_counterpart("@types/babel__core"), "@babel/core");
    }

    #[test]
    fn package_names() {
        let p = Path::new("/r/node_modules/.pnpm/a@1/node_modules/@s/pkg/x.js");
        assert_eq!(package_from_path(p).as_deref(), Some("@s/pkg"));
        assert_eq!(package_from_path(Path::new("/r/src/x.js")), None);
        assert_eq!(bare_package_name("lodash/fp"), Some("lodash"));
        assert_eq!(bare_package_name("@a/b/c"), Some("@a/b"));
        assert_eq!(bare_package_name("./x"), None);
        assert_eq!(bare_package_name("#int"), None);
    }

    #[test]
    fn alias_matches_exact_dollar_and_prefix_keys() {
        assert!(alias_matches("/src$", "/src"));
        assert!(!alias_matches("/src$", "/src/theme.scss"));
        assert!(!alias_matches("/src$", "/src2"));
        assert!(alias_matches("/src", "/src"));
        assert!(alias_matches("/src", "/src/theme.scss"));
        assert!(!alias_matches("/src", "/src2"));
    }
}
