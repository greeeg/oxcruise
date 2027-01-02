//! Discover and statically inspect known tool configuration files beside each `package.json`.
//!
//! Runs once per manifest directory inside `attach_manifests` (only when
//! `opts.manifest_tool_configs` is set).

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use oxc_allocator::Allocator;
use oxcruise_core::{DeclaredManifest, ToolConfigFact, strip_jsonc};
use oxcruise_extract::tool_config::{
    JsConfigEval, eval_js_config, extract_angular_json, extract_astro_config, extract_babel_config,
    extract_cypress_config, extract_esbuild_config, extract_eslint_config, extract_generic_config,
    extract_html_script_entries, extract_jest_config, extract_next_config, extract_ng_package_json,
    extract_nx_project_json, extract_oclif_config, extract_playwright_config,
    extract_rollup_config, extract_semantic_release_config, extract_storybook_config,
    extract_tsconfig, extract_tsdown_config, extract_vercel_scripts, extract_vite_config,
    extract_vitest_config, extract_webpack_config, extract_wrangler_json, extract_wrangler_toml,
    vite_root,
};
use oxcruise_resolve::OverlayFs;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

fn read_dir_names(dir: &Path, overlay: Option<&OverlayFs>) -> Vec<String> {
    if let Some(ov) = overlay {
        return ov.read_dir_names(dir);
    }
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Maximum tool config file size read from disk or an overlay (2 MiB).
const MAX_TOOL_CONFIG_BYTES: u64 = 2 * 1024 * 1024;

fn check_tool_config_size(res: std::io::Result<&str>) -> std::io::Result<String> {
    let s = res?;
    if s.len() as u64 > MAX_TOOL_CONFIG_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tool config file exceeds maximum supported size",
        ));
    }
    Ok(s.to_string())
}

fn read_file_to_string(
    path: &Path,
    canon_root: Option<&Path>,
    canon_dir: Option<&Path>,
    overlay: Option<&OverlayFs>,
) -> std::io::Result<String> {
    if let Some(ov) = overlay
        && let Some(res) = ov.read_str(path)
    {
        return check_tool_config_size(res);
    }
    let canon = std::fs::canonicalize(path)?;
    let contained = canon_root.is_some_and(|r| canon.starts_with(r))
        || canon_dir.is_some_and(|d| canon.starts_with(d));
    if !contained {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "tool config target escapes workspace root",
        ));
    }
    if let Some(ov) = overlay
        && let Some(res) = ov.read_str(&canon)
    {
        return check_tool_config_size(res);
    }
    let meta = std::fs::metadata(&canon)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "tool config path is not a regular file",
        ));
    }
    if meta.len() > MAX_TOOL_CONFIG_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tool config file exceeds maximum supported size",
        ));
    }
    let file = std::fs::File::open(&canon)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "tool config path is not a regular file",
        ));
    }
    let mut out = String::new();
    let n = file
        .take(MAX_TOOL_CONFIG_BYTES + 1)
        .read_to_string(&mut out)?;
    if n as u64 > MAX_TOOL_CONFIG_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "tool config file exceeds maximum supported size",
        ));
    }
    Ok(out)
}

fn join_normalized(dir: &Path, rel: &str) -> PathBuf {
    let mut out = dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::RootDir | Component::Prefix(_) => {
                out = PathBuf::from(rel);
                break;
            }
        }
    }
    out
}

/// Candidate filesystem paths for a relative tsconfig `extends` target (`./...` or `../...`),
/// following TypeScript resolution order: literal path, `<path>.json`, then `<path>/tsconfig.json`.
fn tsconfig_extends_candidates(cur_dir: &Path, raw: &str) -> Vec<PathBuf> {
    let base = join_normalized(cur_dir, raw);
    if base.extension().is_some_and(|ext| ext == "json") {
        vec![base]
    } else {
        vec![
            base.clone(),
            PathBuf::from(format!("{}.json", base.display())),
            base.join("tsconfig.json"),
        ]
    }
}

/// Extract candidate filesystem paths for direct local relative `extends` entries declared in a
/// JSONC tsconfig source file located in `cur_dir`.
pub fn tsconfig_extends_candidates_from_source(cur_dir: &Path, source: &str) -> Vec<PathBuf> {
    let Ok(val) = serde_json::from_str::<Value>(&strip_jsonc(source)) else {
        return Vec::new();
    };
    let Some(ext) = val.get("extends") else {
        return Vec::new();
    };
    let specs: Vec<&str> = match ext {
        Value::String(s) => vec![s.as_str()],
        Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for raw in specs {
        if raw.starts_with("./") || raw.starts_with("../") {
            out.extend(tsconfig_extends_candidates(cur_dir, raw));
        }
    }
    out
}

/// Follow local relative `tsconfig` `extends` targets (including shared configs whose filename
/// does not start with `tsconfig.`, such as `./base.json` or `../configs/ts.json`) up to 4 hops
/// so packages referenced in their `extends` or `compilerOptions` are credited.
fn collect_extended_tsconfig_facts(
    start_dir: &Path,
    initial: &Value,
    canon_root: Option<&Path>,
    canon_dir: Option<&Path>,
    overlay: Option<&OverlayFs>,
    push_fact: &mut impl FnMut(ToolConfigFact),
) {
    let mut resolved: FxHashSet<PathBuf> = FxHashSet::default();
    let mut missing: FxHashSet<PathBuf> = FxHashSet::default();
    let mut queue: VecDeque<(PathBuf, Value, u8)> =
        VecDeque::from([(start_dir.to_path_buf(), initial.clone(), 0)]);
    while let Some((cur_dir, val, depth)) = queue.pop_front() {
        if depth >= 4 {
            continue;
        }
        let Some(ext) = val.get("extends") else {
            continue;
        };
        let specs: Vec<&str> = match ext {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => continue,
        };
        for raw in specs {
            if !raw.starts_with("./") && !raw.starts_with("../") {
                continue;
            }
            let candidates = tsconfig_extends_candidates(&cur_dir, raw);
            for cand in candidates {
                if resolved.contains(&cand) {
                    // Already resolved and processed this winning candidate at an equal or
                    // shallower depth; do not fall through to a lower-priority candidate.
                    break;
                }
                if missing.contains(&cand) {
                    continue;
                }
                let Ok(source) = read_file_to_string(&cand, canon_root, canon_dir, overlay) else {
                    missing.insert(cand);
                    continue;
                };
                resolved.insert(cand.clone());
                let Ok(ext_val) = serde_json::from_str::<Value>(&strip_jsonc(&source)) else {
                    break;
                };
                let mut fact = extract_tsconfig(&ext_val);
                if let Some(parent) = cand.parent()
                    && parent != start_dir
                    && !fact.entries.is_empty()
                {
                    let base = oxcruise_resolve::simplify_path(start_dir);
                    fact.entries = fact
                        .entries
                        .into_iter()
                        .map(|entry| {
                            if Path::new(&entry).is_absolute() {
                                entry
                            } else {
                                let abs = oxcruise_resolve::simplify_path(&parent.join(&entry));
                                oxcruise_resolve::relative_to(&base, &abs)
                            }
                        })
                        .filter(|e| !e.is_empty() && e != ".")
                        .collect();
                    fact.entries.sort();
                    fact.entries.dedup();
                }
                push_fact(fact);
                if let Some(parent) = cand.parent() {
                    queue.push_back((parent.to_path_buf(), ext_val, depth + 1));
                }
                break;
            }
        }
    }
}

/// Statically discover tool config facts in `dir` (and embedded keys in `pkg_json`).
/// When `discover_entries` is false, entry-only sources such as Vite HTML `<script src>` files
/// are skipped.
#[cfg(test)]
pub(crate) fn discover(
    root: &Path,
    dir: &Path,
    manifest: &DeclaredManifest,
    pkg_json: Option<&Value>,
    discover_entries: bool,
    overlay: Option<&OverlayFs>,
    alloc: &mut Allocator,
) -> Vec<ToolConfigFact> {
    let canon_root = std::fs::canonicalize(root).ok();
    discover_with_canon_root(
        canon_root.as_deref(),
        dir,
        manifest,
        pkg_json,
        discover_entries,
        overlay,
        alloc,
    )
}

pub(crate) fn discover_with_canon_root(
    canon_root: Option<&Path>,
    dir: &Path,
    manifest: &DeclaredManifest,
    pkg_json: Option<&Value>,
    discover_entries: bool,
    overlay: Option<&OverlayFs>,
    alloc: &mut Allocator,
) -> Vec<ToolConfigFact> {
    let canon_dir = std::fs::canonicalize(dir).ok();
    #[derive(Default)]
    struct ConvAcc {
        entries: Vec<String>,
        packages: Vec<String>,
        bins: Vec<String>,
    }

    let mut by_conv: FxHashMap<String, ConvAcc> = FxHashMap::default();
    let mut push_fact = |fact: ToolConfigFact| {
        if fact.entries.is_empty() && fact.packages.is_empty() && fact.bins.is_empty() {
            return;
        }
        let slot = by_conv.entry(fact.convention).or_default();
        slot.entries.extend(fact.entries);
        slot.packages.extend(fact.packages);
        slot.bins.extend(fact.bins);
    };

    let mut has_vite_config = false;
    let mut detected_vite_root: Option<String> = None;
    let mut has_storybook_dir = false;

    // Single read_dir, sorted by filename for determinism.
    let names = read_dir_names(dir, overlay);

    for name in &names {
        if name == ".storybook" {
            has_storybook_dir = true;
            continue;
        }
        let Some(kind) = classify_config_file(name) else {
            // Shared TypeScript configs not named `tsconfig*.json` (e.g. `node.json`, `base.json`).
            if is_candidate_shared_tsconfig_name(name) {
                let path = dir.join(name);
                if let Ok(source) =
                    read_file_to_string(&path, canon_root, canon_dir.as_deref(), overlay)
                    && (source.contains("\"compilerOptions\"") || source.contains("\"extends\""))
                    && let Ok(val) = serde_json::from_str::<Value>(&strip_jsonc(&source))
                    && is_tsconfig_shape(&val)
                {
                    push_fact(extract_tsconfig(&val));
                    collect_extended_tsconfig_facts(
                        dir,
                        &val,
                        canon_root,
                        canon_dir.as_deref(),
                        overlay,
                        &mut push_fact,
                    );
                }
            }
            continue;
        };
        let path = dir.join(name);
        let Ok(source) = read_file_to_string(&path, canon_root, canon_dir.as_deref(), overlay)
        else {
            continue;
        };
        if matches!(kind, ConfigKind::WranglerToml) {
            push_fact(extract_wrangler_toml(&source));
            continue;
        }
        let eval = if is_json_config(name) {
            let value = serde_json::from_str::<Value>(&strip_jsonc(&source)).unwrap_or(Value::Null);
            JsConfigEval {
                value,
                imports: vec![],
                extra_entries: vec![],
            }
        } else {
            alloc.reset();
            eval_js_config(&path, &source, alloc)
        };
        match kind {
            ConfigKind::WranglerToml => unreachable!(),
            ConfigKind::WranglerJson => {
                push_fact(extract_wrangler_json(&eval.value));
            }
            ConfigKind::Vercel => {
                let scripts = extract_vercel_scripts(&eval.value);
                if !scripts.is_empty() {
                    let pkg_scripts = pkg_json
                        .and_then(|v| v.get("scripts"))
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(|m| m.keys().map(String::as_str));
                    let uses = oxcruise_resolve::extract_script_uses_with_own_scripts(
                        &scripts,
                        pkg_scripts,
                    );
                    push_fact(ToolConfigFact {
                        convention: "vercel".to_string(),
                        entries: vec![],
                        packages: uses.packages,
                        bins: uses.bins,
                    });
                }
            }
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
                collect_extended_tsconfig_facts(
                    dir,
                    &eval.value,
                    canon_root,
                    canon_dir.as_deref(),
                    overlay,
                    &mut push_fact,
                );
            }
            ConfigKind::Webpack { convention } => {
                push_fact(extract_webpack_config(
                    convention,
                    &eval.value,
                    &eval.imports,
                ));
            }
            ConfigKind::Rollup { convention } => {
                push_fact(extract_rollup_config(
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
                let mut fact = extract_next_config(&eval.value, &eval.imports);
                fact.entries.extend(eval.extra_entries);
                push_fact(fact);
            }
            ConfigKind::Astro => {
                push_fact(extract_astro_config(&eval.value, &eval.imports));
            }
            ConfigKind::Tsdown => {
                push_fact(extract_tsdown_config(&eval.value, &eval.imports));
            }
            ConfigKind::Esbuild => {
                push_fact(extract_esbuild_config(&eval.value, &eval.imports));
            }
            ConfigKind::SemanticRelease => {
                push_fact(extract_semantic_release_config(&eval.value, &eval.imports));
            }
            ConfigKind::AngularJson => {
                push_fact(extract_angular_json(&eval.value));
            }
            ConfigKind::NgPackageJson => {
                push_fact(extract_ng_package_json(&eval.value));
            }
            ConfigKind::NxProjectJson => {
                let (mut fact, cmds) = extract_nx_project_json(&eval.value);
                if !cmds.is_empty() {
                    let scripts: Vec<(String, String)> =
                        cmds.into_iter().map(|c| (String::new(), c)).collect();
                    let pkg_scripts = pkg_json
                        .and_then(|v| v.get("scripts"))
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(|m| m.keys().map(String::as_str));
                    let uses = oxcruise_resolve::extract_script_uses_with_own_scripts(
                        &scripts,
                        pkg_scripts,
                    );
                    fact.packages.extend(uses.packages);
                    fact.bins.extend(uses.bins);
                }
                push_fact(fact);
            }
            ConfigKind::Oclif => {
                push_fact(extract_oclif_config(&eval.value));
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
        let sb_names = read_dir_names(&sb_dir, overlay);
        for name in &sb_names {
            if is_js_config_stem(name, "main") {
                let path = sb_dir.join(name);
                if let Ok(source) =
                    read_file_to_string(&path, canon_root, canon_dir.as_deref(), overlay)
                {
                    alloc.reset();
                    let eval = eval_js_config(&path, &source, alloc);
                    push_fact(extract_storybook_config(&eval.value, &eval.imports));
                }
            }
        }
    }

    // Embedded `package.json` keys (`jest`, `babel`, `release`, `oclif`).
    if let Some(pkg) = pkg_json {
        if let Some(jest) = pkg.get("jest").filter(|v| v.is_object()) {
            push_fact(extract_jest_config(jest, &[]));
        }
        if let Some(babel) = pkg.get("babel").filter(|v| v.is_object()) {
            push_fact(extract_babel_config(babel, &[]));
        }
        if let Some(release) = pkg.get("release").filter(|v| v.is_object()) {
            push_fact(extract_semantic_release_config(release, &[]));
        }
        if let Some(oclif) = pkg.get("oclif").filter(|v| v.is_object()) {
            push_fact(extract_oclif_config(oclif));
        }
    }

    // Vite HTML `<script src>` entries (only needed when entry points are requested).
    let uses_vite =
        discover_entries && (has_vite_config || manifest.declared.iter().any(|d| d == "vite"));
    if uses_vite {
        let mut html_files: FxHashSet<String> = FxHashSet::default();
        if let Some(vite) = by_conv.get_mut("vite") {
            vite.entries.retain(|e| {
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
            let full = join_normalized(dir, &rel_html);
            if let Ok(html) = read_file_to_string(&full, canon_root, canon_dir.as_deref(), overlay)
            {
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
            slot.entries.extend(html_entries);
        }
    }

    let mut out: Vec<ToolConfigFact> = by_conv
        .into_iter()
        .filter_map(|(convention, mut acc)| {
            acc.entries.sort();
            acc.entries.dedup();
            acc.packages.sort();
            acc.packages.dedup();
            acc.bins.sort();
            acc.bins.dedup();
            if acc.entries.is_empty() && acc.packages.is_empty() && acc.bins.is_empty() {
                return None;
            }
            Some(ToolConfigFact {
                convention,
                entries: acc.entries,
                packages: acc.packages,
                bins: acc.bins,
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
    Rollup {
        convention: &'static str,
    },
    Eslint,
    Cypress,
    Next,
    Astro,
    Tsdown,
    Esbuild,
    SemanticRelease,
    AngularJson,
    NgPackageJson,
    NxProjectJson,
    Oclif,
    WranglerJson,
    WranglerToml,
    Vercel,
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
        Some(ConfigKind::Astro)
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
        Some(ConfigKind::Rollup {
            convention: if name.starts_with("rolldown") {
                "rolldown"
            } else {
                "rollup"
            },
        })
    } else if is_js_config_stem(name, "tsup.config") {
        Some(ConfigKind::Generic {
            convention: "tsup",
            entry_keys: &["entry", "inject"],
            pkg_keys: &[],
        })
    } else if is_js_config_stem(name, "tsdown.config") {
        Some(ConfigKind::Tsdown)
    } else if is_js_config_stem(name, "esbuild.config") {
        Some(ConfigKind::Esbuild)
    } else if is_js_or_json_config_stem(name, "release.config")
        || name == ".releaserc"
        || is_js_or_json_config_stem(name, ".releaserc")
    {
        Some(ConfigKind::SemanticRelease)
    } else if name == "angular.json" {
        Some(ConfigKind::AngularJson)
    } else if name == "ng-package.json" {
        Some(ConfigKind::NgPackageJson)
    } else if name == "project.json" {
        Some(ConfigKind::NxProjectJson)
    } else if name == ".oclifrc" || is_js_or_json_config_stem(name, "oclif.config") {
        Some(ConfigKind::Oclif)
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
        || name == ".commitlintrc"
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
    } else if name == "wrangler.json" || name == "wrangler.jsonc" {
        Some(ConfigKind::WranglerJson)
    } else if name == "wrangler.toml" {
        Some(ConfigKind::WranglerToml)
    } else if name == "vercel.json" {
        Some(ConfigKind::Vercel)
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
        ".babelrc"
            | ".eslintrc"
            | ".prettierrc"
            | ".stylelintrc"
            | ".commitlintrc"
            | ".releaserc"
            | ".oclifrc"
    ) || name.ends_with(".json")
        || name.ends_with(".jsonc")
}

/// Whether `path` is a known static tool config file inspected by [`discover`] (excluding
/// `tsconfig*.json` / `jsconfig*.json`, which are handled as resolve configs).
pub fn is_known_tool_config_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        == Some(".storybook")
        && is_js_config_stem(name, "main")
    {
        return true;
    }
    matches!(
        classify_config_file(name),
        Some(kind) if !matches!(kind, ConfigKind::Tsconfig)
    )
}

/// Whether `name` is a non-standard `.json` file next to `package.json` that could be a shared
/// TypeScript config (e.g. `node.json`, `base.json`, `react-library.json`).
pub fn is_candidate_shared_tsconfig_name(name: &str) -> bool {
    if !name.ends_with(".json") {
        return false;
    }
    !matches!(
        name,
        "package.json"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "composer.json"
            | "turbo.json"
            | "lerna.json"
            | "nx.json"
            | "biome.json"
            | "deno.json"
            | "components.json"
            | "manifest.json"
            | "renovate.json"
            | "jsconfig.json"
            | ".oxcruiserc.json"
            | ".oxlintrc.json"
            | ".oxfmtrc.json"
    )
}

/// Whether `source` is JSONC with a TypeScript config shape (`compilerOptions` object or
/// tsconfig-style `extends`).
pub fn is_tsconfig_source(source: &str) -> bool {
    (source.contains("\"compilerOptions\"") || source.contains("\"extends\""))
        && serde_json::from_str::<Value>(&strip_jsonc(source))
            .ok()
            .is_some_and(|val| is_tsconfig_shape(&val))
}

fn is_tsconfig_shape(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.get("compilerOptions").is_some_and(Value::is_object) {
        return true;
    }
    if obj.get("extends").is_some() {
        // Avoid matching unrelated configs (e.g. custom ESLint/Prettier JSON) that have `extends`.
        const NON_TSCONFIG_KEYS: &[&str] = &["rules", "plugins", "parser", "tasks", "pipeline"];
        return !NON_TSCONFIG_KEYS.iter().any(|k| obj.contains_key(*k));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_manifest() -> DeclaredManifest {
        DeclaredManifest {
            rel_path: "package.json".into(),
            rel_dir: String::new(),
            name: Some("app".into()),
            deps: vec![],
            declared: vec![],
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
    fn vercel_config_emits_vercel_convention_fact_with_bins_and_packages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("vercel.json"),
            r#"{ "devCommand": "node --import dotenv/config scripts/dev.js", "buildCommand": "vite build" }"#,
        )
        .unwrap();

        let mut alloc = Allocator::default();
        let facts = discover(root, root, &empty_manifest(), None, true, None, &mut alloc);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].convention, "vercel");
        assert_eq!(facts[0].packages, vec!["dotenv"]);
        assert_eq!(facts[0].bins, vec!["vite"]);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_regular_files_and_symlinks_escaping_workspace_while_allowing_overlay() {
        let outer = tempfile::tempdir().unwrap();
        let ws = outer.path().join("repo");
        std::fs::create_dir_all(&ws).unwrap();

        // External file targeted by a symlink inside the workspace.
        let secret = outer.path().join("outside-wrangler.json");
        std::fs::write(&secret, r#"{ "main": "src/escaped.ts" }"#).unwrap();
        std::os::unix::fs::symlink(&secret, ws.join("wrangler.json")).unwrap();

        // Named pipe (FIFO) named `wrangler.toml` — reading it without a regular-file guard
        // would block indefinitely.
        let fifo = ws.join("wrangler.toml");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo available on unix");
        assert!(status.success());

        let mut alloc = Allocator::default();
        let facts = discover(&ws, &ws, &empty_manifest(), None, true, None, &mut alloc);
        assert!(facts.is_empty(), "expected no facts, got {facts:?}");

        // Overlay-backed `wrangler.toml` remains readable without touching the on-disk FIFO.
        let mut overlay = OverlayFs::default();
        let plain_ws = oxcruise_resolve::simplify_path(&ws);
        overlay.files.insert(
            plain_ws.join("wrangler.toml"),
            std::sync::Arc::from(b"main = \"src/worker.ts\"\n".as_slice()),
        );
        let facts_ov = discover(
            &ws,
            &ws,
            &empty_manifest(),
            None,
            true,
            Some(&overlay),
            &mut alloc,
        );
        assert_eq!(facts_ov.len(), 1);
        assert_eq!(facts_ov[0].convention, "wrangler");
        assert_eq!(facts_ov[0].entries, vec!["src/worker.ts"]);
    }

    #[test]
    fn follows_local_relative_tsconfig_extends_with_non_standard_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "extends": "./config/base" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/base.json"),
            r#"{
                "extends": "@acme/tsconfig/base.json",
                "compilerOptions": {
                    "types": ["vitest/globals"],
                    "jsxImportSource": "@emotion/react",
                    "plugins": [{ "name": "typescript-plugin-css-modules" }]
                }
            }"#,
        )
        .unwrap();

        let mut alloc = Allocator::default();
        let facts = discover(root, root, &empty_manifest(), None, true, None, &mut alloc);
        let ts = facts.iter().find(|f| f.convention == "typescript").unwrap();
        assert!(
            ts.packages.contains(&"@acme/tsconfig".to_string()),
            "{ts:?}"
        );
        assert!(
            ts.packages.contains(&"@emotion/react".to_string()),
            "{ts:?}"
        );
        assert!(
            ts.packages
                .contains(&"typescript-plugin-css-modules".to_string()),
            "{ts:?}"
        );
        assert!(ts.packages.contains(&"vitest".to_string()), "{ts:?}");
        assert!(
            !ts.packages.contains(&"vitest/globals".to_string()),
            "{ts:?}"
        );
    }

    #[test]
    fn discovers_dotted_relative_tsconfig_extends_without_json_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "extends": "./config/tsconfig.base" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/tsconfig.base.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "preact" } }"#,
        )
        .unwrap();

        let mut alloc = Allocator::default();
        let facts = discover(root, root, &empty_manifest(), None, true, None, &mut alloc);
        let ts = facts.iter().find(|f| f.convention == "typescript").unwrap();
        assert!(ts.packages.contains(&"preact".to_string()), "{ts:?}");
    }

    #[test]
    fn duplicate_tsconfig_extends_preserves_candidate_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("base")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "extends": ["./base", "./base"] }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("base.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "preact" } }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("base/tsconfig.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "solid-js" } }"#,
        )
        .unwrap();

        let mut alloc = Allocator::default();
        let facts = discover(root, root, &empty_manifest(), None, true, None, &mut alloc);
        let ts = facts.iter().find(|f| f.convention == "typescript").unwrap();
        assert!(ts.packages.contains(&"preact".to_string()), "{ts:?}");
        assert!(
            !ts.packages.contains(&"solid-js".to_string()),
            "second reference to `./base` must not fall through to lower-priority `base/tsconfig.json`: {ts:?}"
        );
    }

    #[test]
    fn shared_tsconfig_extends_expands_at_shallowest_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // `long` reaches `shared` at depth 4, while `short` reaches `shared` at depth 2 so
        // `shared -> leaf` (depth 3) must still be expanded regardless of `extends` order.
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "extends": ["./short", "./long"] }"#,
        )
        .unwrap();
        std::fs::write(root.join("short.json"), r#"{ "extends": "./shared" }"#).unwrap();
        std::fs::write(root.join("long.json"), r#"{ "extends": "./a" }"#).unwrap();
        std::fs::write(root.join("a.json"), r#"{ "extends": "./b" }"#).unwrap();
        std::fs::write(root.join("b.json"), r#"{ "extends": "./shared" }"#).unwrap();
        std::fs::write(root.join("shared.json"), r#"{ "extends": "./leaf" }"#).unwrap();
        std::fs::write(
            root.join("leaf.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "solid-js" } }"#,
        )
        .unwrap();

        let mut alloc = Allocator::default();
        let facts = discover(root, root, &empty_manifest(), None, true, None, &mut alloc);
        let ts = facts.iter().find(|f| f.convention == "typescript").unwrap();
        assert!(ts.packages.contains(&"solid-js".to_string()), "{ts:?}");
    }

    #[test]
    fn enforces_max_tool_config_size_for_disk_and_overlay_reads() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let path = root.join("tsconfig.json");
        let ok_bytes = " ".repeat(MAX_TOOL_CONFIG_BYTES as usize);
        let too_big_bytes = " ".repeat(MAX_TOOL_CONFIG_BYTES as usize + 1);

        std::fs::write(&path, &ok_bytes).unwrap();
        assert!(read_file_to_string(&path, Some(&root), Some(&root), None).is_ok());
        std::fs::write(&path, &too_big_bytes).unwrap();
        let disk_err = read_file_to_string(&path, Some(&root), Some(&root), None).unwrap_err();
        assert_eq!(disk_err.kind(), std::io::ErrorKind::InvalidData);

        let mut ok_overlay = OverlayFs::default();
        ok_overlay
            .files
            .insert(path.clone(), std::sync::Arc::from(ok_bytes.as_bytes()));
        assert!(read_file_to_string(&path, Some(&root), Some(&root), Some(&ok_overlay)).is_ok());

        let mut big_overlay = OverlayFs::default();
        big_overlay
            .files
            .insert(path.clone(), std::sync::Arc::from(too_big_bytes.as_bytes()));
        let ov_err =
            read_file_to_string(&path, Some(&root), Some(&root), Some(&big_overlay)).unwrap_err();
        assert_eq!(ov_err.kind(), std::io::ErrorKind::InvalidData);

        #[cfg(unix)]
        {
            let link = root.join("tsconfig.link.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            let canon_err =
                read_file_to_string(&link, Some(&root), Some(&root), Some(&big_overlay))
                    .unwrap_err();
            assert_eq!(canon_err.kind(), std::io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn inherited_tsconfig_rebases_ts_node_entries_and_shared_tsconfig_follows_extends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("config/internal")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "extends": "./config/base.json" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/base.json"),
            r#"{
                "ts-node": {
                    "require": ["./register.ts"],
                    "compiler": "./custom-compiler.ts"
                }
            }"#,
        )
        .unwrap();
        // Shared non-standard tsconfig file (`node.json`) extending a nested local config.
        std::fs::write(
            root.join("node.json"),
            r#"{ "extends": "./config/internal/shared.json" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/internal/shared.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "preact" } }"#,
        )
        .unwrap();

        let mut alloc = Allocator::default();
        let facts = discover(root, root, &empty_manifest(), None, true, None, &mut alloc);
        let ts = facts.iter().find(|f| f.convention == "typescript").unwrap();
        assert!(
            ts.entries.contains(&"config/register.ts".to_string()),
            "ts-node.require must be rebased to config/: {ts:?}"
        );
        assert!(
            ts.entries
                .contains(&"config/custom-compiler.ts".to_string()),
            "ts-node.compiler must be rebased to config/: {ts:?}"
        );
        assert!(
            !ts.entries.contains(&"register.ts".to_string()),
            "unrebased entry must not be emitted: {ts:?}"
        );
        assert!(
            ts.packages.contains(&"preact".to_string()),
            "shared tsconfig must follow local extends: {ts:?}"
        );
    }
}
