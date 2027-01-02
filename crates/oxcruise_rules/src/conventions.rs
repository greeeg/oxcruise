//! What the tools a project uses load by convention, as data (`conventions.json`).
//!
//! A convention is active for a `package.json` when it declares one of the convention's `when`
//! packages (none: always). Its `entries` are files the tool loads without anyone importing them
//! (tests, routes, configs), and its `uses` are packages the tool loads by name. It is Knip's
//! plugin idea without the plugin code.

use std::sync::{LazyLock, OnceLock};

use oxcruise_core::DeclaredManifest;
use rustc_hash::FxHashSet;
use serde::Deserialize;

use crate::pattern::{Captures, PathPatterns, Role};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawConvention {
    name: String,
    when: Vec<String>,
    #[serde(default)]
    entries: Vec<String>,
    #[serde(default)]
    dev_entries: Vec<String>,
    uses: Vec<String>,
    #[serde(default)]
    exports: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct Convention {
    pub name: String,
    /// Package names or prefix globs (e.g. `"@storybook/*"`). Active when the manifest declares
    /// any matching package. Empty: always active.
    pub when: Vec<String>,
    /// Production entry globs relative to the manifest's directory.
    pub entries: Vec<String>,
    /// Dev/support entry globs relative to the manifest's directory (skipped in `--production`).
    pub dev_entries: Vec<String>,
    /// Package-name globs counted as used while the convention is active.
    pub uses: Vec<String>,
    /// Export names consumed by the framework on files matching `entries` or `dev_entries`.
    pub exports: Vec<String>,
    /// O(1) lookup set for `exports` (populated once when `TABLE` initializes).
    export_set: FxHashSet<String>,
    /// Lazily compiled production entry globs (matched against manifest-relative paths).
    entry_patterns: OnceLock<PathPatterns>,
    /// Lazily compiled dev entry globs (matched against manifest-relative paths).
    dev_entry_patterns: OnceLock<PathPatterns>,
    /// Lazily compiled package-name globs.
    uses_patterns: OnceLock<PathPatterns>,
}

impl Convention {
    fn entry_patterns(&self) -> &PathPatterns {
        self.entry_patterns.get_or_init(|| {
            PathPatterns::new(&self.entries, Role::Referencing)
                .unwrap_or_else(|e| panic!("convention {}: invalid entries: {e}", self.name))
        })
    }

    fn dev_entry_patterns(&self) -> &PathPatterns {
        self.dev_entry_patterns.get_or_init(|| {
            PathPatterns::new(&self.dev_entries, Role::Referencing)
                .unwrap_or_else(|e| panic!("convention {}: invalid devEntries: {e}", self.name))
        })
    }

    fn uses_patterns(&self) -> &PathPatterns {
        self.uses_patterns.get_or_init(|| {
            PathPatterns::new(&self.uses, Role::Referencing)
                .unwrap_or_else(|e| panic!("convention {}: invalid uses: {e}", self.name))
        })
    }

    pub(crate) fn matches_entry(&self, rel_path: &str) -> bool {
        !self.entries.is_empty()
            && self
                .entry_patterns()
                .is_match(rel_path, &Captures::default())
    }

    pub(crate) fn matches_dev_entry(&self, rel_path: &str) -> bool {
        !self.dev_entries.is_empty()
            && self
                .dev_entry_patterns()
                .is_match(rel_path, &Captures::default())
    }

    pub(crate) fn matches_use(&self, pkg: &str) -> bool {
        !self.uses.is_empty() && self.uses_patterns().is_match(pkg, &Captures::default())
    }

    pub(crate) fn has_export(&self, name: &str) -> bool {
        self.export_set.contains(name)
    }
}

static TABLE: LazyLock<Vec<Convention>> = LazyLock::new(|| {
    let raw: Vec<RawConvention> =
        serde_json::from_str(include_str!("conventions.json")).expect("conventions.json is valid");
    raw.into_iter()
        .map(|r| {
            let export_set: FxHashSet<String> = r.exports.iter().cloned().collect();
            Convention {
                name: r.name,
                when: r.when,
                entries: r.entries,
                dev_entries: r.dev_entries,
                uses: r.uses,
                exports: r.exports,
                export_set,
                entry_patterns: OnceLock::new(),
                dev_entry_patterns: OnceLock::new(),
                uses_patterns: OnceLock::new(),
            }
        })
        .collect()
});

/// Every convention.
pub(crate) fn all() -> &'static [Convention] {
    &TABLE
}

pub use oxcruise_config::ConventionFilter;

/// Unknown names are mistakes worth reporting (all of them at once).
pub(crate) fn validate_filter(filter: &ConventionFilter) -> Result<(), String> {
    if let ConventionFilter::Only(names) = filter {
        let bad: Vec<&str> = names
            .iter()
            .filter(|n| !all().iter().any(|c| &c.name == *n))
            .map(String::as_str)
            .collect();
        if !bad.is_empty() {
            let list = bad
                .iter()
                .map(|b| format!("`{b}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let label = if bad.len() == 1 {
                "unknown convention"
            } else {
                "unknown conventions"
            };
            return Err(format!(
                "{label} {list}; known: {}",
                all()
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(())
}

/// Whether `manifest` declares a package matching `pattern` (exact name or trailing `*` prefix).
fn matches_when(manifest: &DeclaredManifest, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        let idx = manifest.declared.partition_point(|d| d.as_str() < prefix);
        manifest
            .declared
            .get(idx)
            .is_some_and(|d| d.starts_with(prefix))
    } else {
        manifest
            .declared
            .binary_search_by(|d| d.as_str().cmp(pattern))
            .is_ok()
    }
}

/// The conventions that apply to `manifest` and that some filter allows.
pub(crate) fn active<'a>(
    manifest: &'a DeclaredManifest,
    filters: &'a [ConventionFilter],
) -> impl Iterator<Item = &'static Convention> + 'a {
    all().iter().filter(move |c| {
        filters.iter().any(|f| f.allows(&c.name))
            && (c.when.is_empty() || c.when.iter().any(|w| matches_when(manifest, w)))
    })
}

/// The production entry globs of `conventions` below `manifest`'s directory.
#[cfg(test)]
pub(crate) fn entry_patterns(
    manifest: &DeclaredManifest,
    conventions: &[&Convention],
) -> Result<PathPatterns, String> {
    patterns(manifest, conventions, |c| &c.entries)
}

/// The dev/support entry globs of `conventions` below `manifest`'s directory.
#[cfg(test)]
pub(crate) fn dev_entry_patterns(
    manifest: &DeclaredManifest,
    conventions: &[&Convention],
) -> Result<PathPatterns, String> {
    patterns(manifest, conventions, |c| &c.dev_entries)
}

#[cfg(test)]
fn patterns(
    manifest: &DeclaredManifest,
    conventions: &[&Convention],
    pick: impl Fn(&Convention) -> &[String],
) -> Result<PathPatterns, String> {
    let prefix = if manifest.rel_dir.is_empty() {
        String::new()
    } else {
        format!("{}/", manifest.rel_dir)
    };
    let globs: Vec<String> = conventions
        .iter()
        .flat_map(|c| pick(c).iter().map(|g| format!("{prefix}{g}")))
        .collect();
    PathPatterns::new(&globs, Role::Referencing)
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::*;
    use crate::pattern::Captures;

    #[test]
    fn the_table_is_well_formed() {
        let mut names = FxHashSet::default();
        for c in all() {
            assert!(names.insert(&c.name), "duplicate convention {}", c.name);
            let mut seen = FxHashSet::default();
            assert!(
                c.when.iter().all(|w| seen.insert(w)),
                "{}: duplicate when",
                c.name
            );
            for g in c.entries.iter().chain(&c.dev_entries).chain(&c.uses) {
                PathPatterns::new(std::slice::from_ref(g), Role::Referencing)
                    .unwrap_or_else(|e| panic!("{}: {e}", c.name));
            }
        }
        assert!(all().len() >= 25);
    }

    fn manifest(dir: &str, declared: &[&str]) -> DeclaredManifest {
        let mut declared: Vec<String> = declared
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        declared.sort();
        declared.dedup();
        DeclaredManifest {
            rel_path: format!("{dir}/package.json"),
            rel_dir: dir.to_string(),
            name: None,
            deps: vec![],
            declared,
            entry_files: vec![],
            browser_entries: vec![],
            has_ts_runtime_entry: false,
            out_dir: None,
            root_dir: None,
            script_bins: vec![],
            script_packages: vec![],
            tool_configs: vec![],
        }
    }

    #[test]
    fn conventions_follow_the_dependencies() {
        let m = manifest("web", &["vitest", "next"]);
        let filters = [ConventionFilter::default()];
        let names: Vec<_> = active(&m, &filters).map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["vitest", "node-test", "next", "yarn"]);

        let chosen: Vec<_> = active(&m, &filters).collect();
        let p = entry_patterns(&m, &chosen).unwrap();
        let dp = dev_entry_patterns(&m, &chosen).unwrap();
        let none = Captures::default();
        assert!(p.is_match("web/app/page.tsx", &none));
        assert!(p.is_match("web/app/blog/[slug]/page.tsx", &none));
        assert!(p.is_match("web/src/middleware.ts", &none));
        assert!(!p.is_match("web/src/x.test.ts", &none));
        assert!(!p.is_match("web/next.config.ts", &none));
        assert!(!p.is_match("web/app/components/button.tsx", &none));
        assert!(!p.is_match("other/app/page.tsx", &none));

        assert!(dp.is_match("web/src/x.test.ts", &none));
        assert!(dp.is_match("web/next.config.ts", &none));
        assert!(dp.is_match("web/yarn.config.cjs", &none));
        assert!(!dp.is_match("web/app/page.tsx", &none));
        assert!(!dp.is_match("web/app/components/button.tsx", &none));

        let only = [ConventionFilter::Only(vec!["next".into()])];
        let names: Vec<_> = active(&m, &only).map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["next"]);
        assert_eq!(active(&m, &[ConventionFilter::Switch(false)]).count(), 0);
        assert!(validate_filter(&ConventionFilter::Only(vec!["nope".into()])).is_err());
    }

    #[test]
    fn mdx_documentation_conventions_match_mdx_entries() {
        let filters = [ConventionFilter::default()];
        let none = Captures::default();

        for (dep, expected_name, matching, non_matching) in [
            (
                "@docusaurus/core",
                "docusaurus",
                "site/docs/intro.mdx",
                "site/src/components/Card.tsx",
            ),
            (
                "nextra",
                "nextra",
                "site/content/guide.mdx",
                "site/components/Card.tsx",
            ),
            (
                "fumadocs-mdx",
                "fumadocs",
                "site/content/docs/index.mdx",
                "site/lib/helper.ts",
            ),
            (
                "vocs",
                "vocs",
                "site/docs/pages/getting-started.mdx",
                "site/src/components/Table.tsx",
            ),
        ] {
            let m = manifest("site", &[dep]);
            let chosen: Vec<_> = active(&m, &filters).collect();
            assert!(
                chosen.iter().any(|c| c.name == expected_name),
                "expected {expected_name} active for {dep}"
            );
            let p = entry_patterns(&m, &chosen).unwrap();
            assert!(p.is_match(matching, &none), "{expected_name}: {matching}");
            assert!(
                !p.is_match(non_matching, &none),
                "{expected_name}: {non_matching}"
            );
        }
    }
}
