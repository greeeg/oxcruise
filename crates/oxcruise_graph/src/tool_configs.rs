//! Discover and statically inspect known tool configuration files beside each `package.json`.
//!
//! Runs once per manifest directory inside `attach_manifests` (only when
//! `opts.manifest_tool_configs` is set).

use std::path::Path;

use oxc_allocator::Allocator;
use oxcruise_core::{DeclaredManifest, ToolConfigFact, strip_jsonc};
use oxcruise_extract::tool_config::{
    JsConfigEval, eval_js_config, extract_babel_config, extract_cypress_config,
    extract_eslint_config, extract_generic_config, extract_html_script_entries,
    extract_jest_config, extract_next_config, extract_playwright_config, extract_storybook_config,
    extract_tsconfig, extract_vite_config, extract_vitest_config, extract_webpack_config,
    vite_root,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

/// Statically discover tool config facts in `dir` (and embedded keys in `pkg_json`).
/// When `discover_entries` is false, entry-only sources such as Vite HTML `<script src>` files
/// are skipped.
pub(crate) fn discover(
    dir: &Path,
    manifest: &DeclaredManifest,
    pkg_json: Option<&Value>,
    discover_entries: bool,
    alloc: &mut Allocator,
) -> Vec<ToolConfigFact> {
    let mut by_conv: FxHashMap<String, (Vec<String>, Vec<String>)> = FxHashMap::default();
    let mut push_fact = |fact: ToolConfigFact| {
        if fact.entries.is_empty() && fact.packages.is_empty() {
            return;
        }
        let slot = by_conv.entry(fact.convention).or_default();
        slot.0.extend(fact.entries);
        slot.1.extend(fact.packages);
    };

    let mut has_vite_config = false;
    let mut detected_vite_root: Option<String> = None;
    let mut has_storybook_dir = false;

    // Single read_dir, sorted by filename for determinism.
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();

    for name in &names {
        if name == ".storybook" {
            has_storybook_dir = true;
            continue;
        }
        let Some(kind) = classify_config_file(name) else {
            continue;
        };
        let path = dir.join(name);
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let eval = if is_json_config(name) {
            let value = serde_json::from_str::<Value>(&strip_jsonc(&source)).unwrap_or(Value::Null);
            JsConfigEval {
                value,
                imports: vec![],
            }
        } else {
            alloc.reset();
            eval_js_config(&path, &source, alloc)
        };
        match kind {
            ConfigKind::Vite => {
                has_vite_config = true;
                if detected_vite_root.is_none() {
                    detected_vite_root = vite_root(&eval.value);
                }
                push_fact(extract_vite_config(&eval.value, &eval.imports));
                if eval.value.get("test").is_some() {
                    push_fact(extract_vitest_config(&eval.value, &[]));
                }
            }
            ConfigKind::Vitest => {
                push_fact(extract_vitest_config(&eval.value, &eval.imports));
            }
            ConfigKind::Jest => {
                push_fact(extract_jest_config(&eval.value, &eval.imports));
            }
            ConfigKind::Playwright => {
                push_fact(extract_playwright_config(&eval.value, &eval.imports));
            }
            ConfigKind::Babel => {
                push_fact(extract_babel_config(&eval.value, &eval.imports));
            }
            ConfigKind::Tsconfig => {
                push_fact(extract_tsconfig(&eval.value));
            }
            ConfigKind::Webpack { convention } => {
                push_fact(extract_webpack_config(
                    convention,
                    &eval.value,
                    &eval.imports,
                ));
            }
            ConfigKind::Eslint => {
                push_fact(extract_eslint_config(&eval.value, &eval.imports));
            }
            ConfigKind::Cypress => {
                push_fact(extract_cypress_config(&eval.value, &eval.imports));
            }
            ConfigKind::Next => {
                push_fact(extract_next_config(&eval.value, &eval.imports));
            }
            ConfigKind::Generic {
                convention,
                entry_keys,
                pkg_keys,
            } => {
                push_fact(extract_generic_config(
                    convention,
                    &eval.value,
                    &eval.imports,
                    entry_keys,
                    pkg_keys,
                ));
            }
        }
    }

    // `.storybook/main.*`
    if has_storybook_dir {
        let sb_dir = dir.join(".storybook");
        let mut sb_names: Vec<String> = std::fs::read_dir(&sb_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        sb_names.sort();
        for name in &sb_names {
            if is_js_config_stem(name, "main") {
                let path = sb_dir.join(name);
                if let Ok(source) = std::fs::read_to_string(&path) {
                    alloc.reset();
                    let eval = eval_js_config(&path, &source, alloc);
                    push_fact(extract_storybook_config(&eval.value, &eval.imports));
                }
            }
        }
    }

    // Embedded `package.json` keys (`jest`, `babel`).
    if let Some(pkg) = pkg_json {
        if let Some(jest) = pkg.get("jest").filter(|v| v.is_object()) {
            push_fact(extract_jest_config(jest, &[]));
        }
        if let Some(babel) = pkg.get("babel").filter(|v| v.is_object()) {
            push_fact(extract_babel_config(babel, &[]));
        }
    }

    // Vite HTML `<script src>` entries (only needed when entry points are requested).
    let uses_vite =
        discover_entries && (has_vite_config || manifest.declared.iter().any(|d| d == "vite"));
    if uses_vite {
        let mut html_files: FxHashSet<String> = FxHashSet::default();
        if let Some((vite_entries, _)) = by_conv.get_mut("vite") {
            vite_entries.retain(|e| {
                if e.ends_with(".html") {
                    html_files.insert(e.clone());
                    false
                } else {
                    true
                }
            });
        }
        let default_html = match &detected_vite_root {
            Some(r) => format!("{r}/index.html"),
            None => "index.html".to_string(),
        };
        html_files.insert(default_html);

        let mut html_sorted: Vec<String> = html_files.into_iter().collect();
        html_sorted.sort();
        let mut html_entries = vec![];
        for rel_html in html_sorted {
            let full = dir.join(&rel_html);
            if let Ok(html) = std::fs::read_to_string(&full) {
                let html_rel_dir = rel_html.rsplit_once('/').map_or("", |(parent, _)| parent);
                html_entries.extend(extract_html_script_entries(
                    &html,
                    html_rel_dir,
                    detected_vite_root.as_deref(),
                ));
            }
        }
        if !html_entries.is_empty() {
            let slot = by_conv.entry("vite".to_string()).or_default();
            slot.0.extend(html_entries);
        }
    }

    let mut out: Vec<ToolConfigFact> = by_conv
        .into_iter()
        .filter_map(|(convention, (mut entries, mut packages))| {
            entries.sort();
            entries.dedup();
            packages.sort();
            packages.dedup();
            if entries.is_empty() && packages.is_empty() {
                return None;
            }
            Some(ToolConfigFact {
                convention,
                entries,
                packages,
            })
        })
        .collect();
    out.sort_by(|a, b| a.convention.cmp(&b.convention));
    out
}

#[derive(Clone, Copy)]
enum ConfigKind {
    Vite,
    Vitest,
    Jest,
    Playwright,
    Babel,
    Tsconfig,
    Webpack {
        convention: &'static str,
    },
    Eslint,
    Cypress,
    Next,
    Generic {
        convention: &'static str,
        entry_keys: &'static [&'static str],
        pkg_keys: &'static [&'static str],
    },
}

fn classify_config_file(name: &str) -> Option<ConfigKind> {
    if is_js_config_stem(name, "vite.config") {
        Some(ConfigKind::Vite)
    } else if is_js_config_stem(name, "vitest.config")
        || is_js_or_json_config_stem(name, "vitest.workspace")
    {
        Some(ConfigKind::Vitest)
    } else if is_js_or_json_config_stem(name, "jest.config") {
        Some(ConfigKind::Jest)
    } else if is_js_config_stem(name, "playwright.config") {
        Some(ConfigKind::Playwright)
    } else if is_js_or_json_config_stem(name, "babel.config")
        || name == ".babelrc"
        || is_js_or_json_config_stem(name, ".babelrc")
    {
        Some(ConfigKind::Babel)
    } else if name == "tsconfig.json" || (name.starts_with("tsconfig.") && name.ends_with(".json"))
    {
        Some(ConfigKind::Tsconfig)
    } else if is_js_config_stem(name, "eslint.config")
        || name == ".eslintrc"
        || is_js_or_json_config_stem(name, ".eslintrc")
    {
        Some(ConfigKind::Eslint)
    } else if is_js_config_stem(name, "next.config") {
        Some(ConfigKind::Next)
    } else if is_js_config_stem(name, "cypress.config") {
        Some(ConfigKind::Cypress)
    } else if is_js_config_stem(name, "astro.config") {
        Some(ConfigKind::Generic {
            convention: "astro",
            entry_keys: &[],
            pkg_keys: &[],
        })
    } else if is_js_config_stem(name, "nuxt.config") {
        Some(ConfigKind::Generic {
            convention: "nuxt",
            entry_keys: &[],
            pkg_keys: &["modules", "extends"],
        })
    } else if is_js_config_stem(name, "svelte.config") {
        Some(ConfigKind::Generic {
            convention: "sveltekit",
            entry_keys: &[],
            pkg_keys: &[],
        })
    } else if is_js_config_stem(name, "webpack.config") || is_js_config_stem(name, "rspack.config")
    {
        Some(ConfigKind::Webpack {
            convention: if name.starts_with("rspack") {
                "rspack"
            } else {
                "webpack"
            },
        })
    } else if is_js_config_stem(name, "rsbuild.config") {
        Some(ConfigKind::Generic {
            convention: "rsbuild",
            entry_keys: &[],
            pkg_keys: &[],
        })
    } else if is_js_config_stem(name, "rollup.config") || is_js_config_stem(name, "rolldown.config")
    {
        Some(ConfigKind::Generic {
            convention: if name.starts_with("rolldown") {
                "rolldown"
            } else {
                "rollup"
            },
            entry_keys: &["input"],
            pkg_keys: &[],
        })
    } else if is_js_config_stem(name, "tsup.config") || is_js_config_stem(name, "tsdown.config") {
        Some(ConfigKind::Generic {
            convention: if name.starts_with("tsdown") {
                "tsdown"
            } else {
                "tsup"
            },
            entry_keys: &["entry"],
            pkg_keys: &[],
        })
    } else if is_js_or_json_config_stem(name, "postcss.config") {
        Some(ConfigKind::Generic {
            convention: "postcss",
            entry_keys: &[],
            pkg_keys: &["plugins"],
        })
    } else if is_js_config_stem(name, "tailwind.config") {
        Some(ConfigKind::Generic {
            convention: "tailwindcss",
            entry_keys: &[],
            pkg_keys: &["plugins", "presets"],
        })
    } else if is_js_or_json_config_stem(name, "prettier.config")
        || name == ".prettierrc"
        || is_js_or_json_config_stem(name, ".prettierrc")
    {
        Some(ConfigKind::Generic {
            convention: "prettier",
            entry_keys: &[],
            pkg_keys: &["plugins"],
        })
    } else if is_js_or_json_config_stem(name, "stylelint.config")
        || name == ".stylelintrc"
        || is_js_or_json_config_stem(name, ".stylelintrc")
    {
        Some(ConfigKind::Generic {
            convention: "stylelint",
            entry_keys: &[],
            pkg_keys: &["extends", "plugins"],
        })
    } else if is_js_or_json_config_stem(name, "commitlint.config")
        || is_js_or_json_config_stem(name, ".commitlintrc")
    {
        Some(ConfigKind::Generic {
            convention: "commitlint",
            entry_keys: &[],
            pkg_keys: &["extends", "plugins"],
        })
    } else if is_js_config_stem(name, "drizzle.config") {
        Some(ConfigKind::Generic {
            convention: "drizzle",
            entry_keys: &["schema"],
            pkg_keys: &[],
        })
    } else {
        None
    }
}

fn is_js_config_stem(name: &str, stem: &str) -> bool {
    let Some(ext) = name.strip_prefix(stem).and_then(|s| s.strip_prefix('.')) else {
        return false;
    };
    matches!(ext, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts")
}

fn is_js_or_json_config_stem(name: &str, stem: &str) -> bool {
    let Some(ext) = name.strip_prefix(stem).and_then(|s| s.strip_prefix('.')) else {
        return false;
    };
    matches!(ext, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "json")
}

fn is_json_config(name: &str) -> bool {
    matches!(
        name,
        ".babelrc" | ".eslintrc" | ".prettierrc" | ".stylelintrc"
    ) || name.ends_with(".json")
}
