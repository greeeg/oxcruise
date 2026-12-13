//! What the tools a project uses load by convention, as data (`conventions.json`).
//!
//! A convention is active for a `package.json` when it declares one of the convention's `when`
//! packages (none: always). Its `entries` are files the tool loads without anyone importing them
//! (tests, routes, configs), and its `uses` are packages the tool loads by name. It is Knip's
//! plugin idea without the plugin code.

use std::sync::LazyLock;

use oxcruise_core::DeclaredManifest;
use schemars::JsonSchema;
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
}

#[derive(Debug)]
pub struct Convention {
    pub name: String,
    /// Package names; active when the manifest declares any of them. Empty: always active.
    pub when: Vec<String>,
    /// Production entry globs relative to the manifest's directory.
    pub entries: Vec<String>,
    /// Dev/support entry globs relative to the manifest's directory (skipped in `--production`).
    pub dev_entries: Vec<String>,
    /// Package-name globs counted as used while the convention is active.
    pub uses: Vec<String>,
    /// Pre-compiled production entry globs (matched against manifest-relative paths).
    entry_patterns: PathPatterns,
    /// Pre-compiled dev entry globs (matched against manifest-relative paths).
    dev_entry_patterns: PathPatterns,
    /// Pre-compiled package-name globs.
    uses_patterns: PathPatterns,
}

impl Convention {
    pub fn matches_entry(&self, rel_path: &str) -> bool {
        !self.entry_patterns.is_empty()
            && self.entry_patterns.is_match(rel_path, &Captures::default())
    }

    pub fn matches_dev_entry(&self, rel_path: &str) -> bool {
        !self.dev_entry_patterns.is_empty()
            && self
                .dev_entry_patterns
                .is_match(rel_path, &Captures::default())
    }

    pub fn matches_use(&self, pkg: &str) -> bool {
        !self.uses_patterns.is_empty() && self.uses_patterns.is_match(pkg, &Captures::default())
    }
}

static TABLE: LazyLock<Vec<Convention>> = LazyLock::new(|| {
    let raw: Vec<RawConvention> =
        serde_json::from_str(include_str!("conventions.json")).expect("conventions.json is valid");
    raw.into_iter()
        .map(|r| {
            let entry_patterns = PathPatterns::new(&r.entries, Role::Referencing)
                .unwrap_or_else(|e| panic!("convention {}: invalid entries: {e}", r.name));
            let dev_entry_patterns = PathPatterns::new(&r.dev_entries, Role::Referencing)
                .unwrap_or_else(|e| panic!("convention {}: invalid devEntries: {e}", r.name));
            let uses_patterns = PathPatterns::new(&r.uses, Role::Referencing)
                .unwrap_or_else(|e| panic!("convention {}: invalid uses: {e}", r.name));
            Convention {
                name: r.name,
                when: r.when,
                entries: r.entries,
                dev_entries: r.dev_entries,
                uses: r.uses,
                entry_patterns,
                dev_entry_patterns,
                uses_patterns,
            }
        })
        .collect()
});

/// Every convention.
pub fn all() -> &'static [Convention] {
    &TABLE
}

/// Which conventions a rule takes into account: `true` (all, the default), `false` (none), a
/// single name, or the names of the ones to use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConventionFilter {
    Switch(bool),
    Only(Vec<String>),
}

impl JsonSchema for ConventionFilter {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ConventionFilter".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "Which conventions a rule takes into account: `true` (all, the default), `false` (none), a single name, or the names of the ones to use.",
            "anyOf": [
                { "type": "boolean" },
                { "type": "string" },
                { "type": "array", "items": { "type": "string" } }
            ]
        })
    }
}

impl<'de> Deserialize<'de> for ConventionFilter {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(d)?;
        match value {
            serde_json::Value::Bool(b) => Ok(ConventionFilter::Switch(b)),
            serde_json::Value::String(s) => Ok(ConventionFilter::Only(vec![s])),
            serde_json::Value::Array(arr) => {
                let mut names = Vec::with_capacity(arr.len());
                for item in arr {
                    match item {
                        serde_json::Value::String(s) => names.push(s),
                        _ => {
                            return Err(serde::de::Error::custom(
                                "expected a boolean, convention name, or list of convention names",
                            ));
                        }
                    }
                }
                Ok(ConventionFilter::Only(names))
            }
            _ => Err(serde::de::Error::custom(
                "expected a boolean, convention name, or list of convention names",
            )),
        }
    }
}

impl Default for ConventionFilter {
    fn default() -> Self {
        ConventionFilter::Switch(true)
    }
}

impl ConventionFilter {
    pub fn allows(&self, name: &str) -> bool {
        match self {
            ConventionFilter::Switch(on) => *on,
            ConventionFilter::Only(names) => names.iter().any(|n| n == name),
        }
    }

    pub fn is_enabled(&self) -> bool {
        match self {
            ConventionFilter::Switch(on) => *on,
            ConventionFilter::Only(names) => !names.is_empty(),
        }
    }

    /// Unknown names are mistakes worth reporting (all of them at once).
    pub fn validate(&self) -> Result<(), String> {
        if let ConventionFilter::Only(names) = self {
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
}

/// The conventions that apply to `manifest` and that some filter allows.
pub fn active<'a>(
    manifest: &'a DeclaredManifest,
    filters: &'a [ConventionFilter],
) -> impl Iterator<Item = &'static Convention> + 'a {
    all().iter().filter(move |c| {
        filters.iter().any(|f| f.allows(&c.name))
            && (c.when.is_empty()
                || c.when
                    .iter()
                    .any(|w| manifest.declared.binary_search(w).is_ok()))
    })
}

/// The production entry globs of `conventions` below `manifest`'s directory.
pub fn entry_patterns(
    manifest: &DeclaredManifest,
    conventions: &[&Convention],
) -> Result<PathPatterns, String> {
    patterns(manifest, conventions, |c| &c.entries)
}

/// The dev/support entry globs of `conventions` below `manifest`'s directory.
pub fn dev_entry_patterns(
    manifest: &DeclaredManifest,
    conventions: &[&Convention],
) -> Result<PathPatterns, String> {
    patterns(manifest, conventions, |c| &c.dev_entries)
}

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

/// `(name, entries, uses)` for the docs table.
pub fn table() -> impl Iterator<Item = &'static Convention> {
    all().iter()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::pattern::Captures;

    #[test]
    fn the_table_is_well_formed() {
        let mut names = HashSet::new();
        for c in all() {
            assert!(names.insert(&c.name), "duplicate convention {}", c.name);
            let mut seen = HashSet::new();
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
        let mut declared: Vec<String> = declared.iter().map(|s| s.to_string()).collect();
        declared.sort();
        declared.dedup();
        DeclaredManifest {
            rel_path: format!("{dir}/package.json"),
            rel_dir: dir.to_string(),
            name: None,
            deps: vec![],
            declared,
            entry_files: vec![],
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
        assert_eq!(names, ["vitest", "node-test", "next"]);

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
        assert!(!dp.is_match("web/app/page.tsx", &none));
        assert!(!dp.is_match("web/app/components/button.tsx", &none));

        let only = [ConventionFilter::Only(vec!["next".into()])];
        let names: Vec<_> = active(&m, &only).map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["next"]);
        assert_eq!(active(&m, &[ConventionFilter::Switch(false)]).count(), 0);
        assert!(
            ConventionFilter::Only(vec!["nope".into()])
                .validate()
                .is_err()
        );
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
