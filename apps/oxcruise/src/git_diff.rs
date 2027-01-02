use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use oxcruise_core::{DepKinds, Graph, ModuleId, ModuleKind, Subject, Violation, ViolationLevel};
use oxcruise_graph::PathMatcher;
use oxcruise_report::{ViolationKind, violation_outs};
use oxcruise_resolve::{OverlayFs, WorkspacePackage};
use oxcruise_visualize::{
    VizDiffInput, VizPackageChange, VizPackageRequirement, VizRemovedEdge, VizRemovedModule,
    VizResolvedViolation,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;

/// Everything resolved from git before running Head and Base cruises.
pub(crate) struct GitDiffInput {
    pub base_ref: String,
    pub base_sha: String,
    pub head_label: String,
    pub overlay: Arc<OverlayFs>,
    /// `cwd`-relative `/`-separated paths of files modified (`M`/`T`) between base and current.
    pub git_modified_rel: FxHashSet<String>,
    /// Non-fatal warnings produced while resolving the diff ref (e.g. shallow-clone fallback).
    pub warnings: Vec<String>,
}

impl GitDiffInput {
    /// True when base and head are identical for all graph, manifest, and file-tree inputs,
    /// allowing the caller to skip capturing `CruiseReuseCache`, Base discovery, and Base rules.
    pub(crate) fn is_empty(&self) -> bool {
        self.overlay.files.is_empty()
            && self.overlay.absent.is_empty()
            && self.overlay.deleted.is_empty()
            && self.overlay.deleted_paths.is_empty()
            && self.git_modified_rel.is_empty()
            && !self.overlay.resolve_config_changed
            && !self.overlay.tool_config_changed
    }

    /// Build an empty [`VizDiffInput`] when [`Self::is_empty`] holds.
    pub(crate) fn empty_viz_diff(&self, head_graph: &Graph) -> VizDiffInput {
        VizDiffInput {
            base_ref: self.base_ref.clone(),
            base_sha: self.base_sha.clone(),
            head_label: self.head_label.clone(),
            head_graph_module_count: head_graph.module_count() as u32,
            added_head_graph_ids: vec![],
            modified_head_graph_ids: vec![],
            impacted_head_graph_ids: vec![],
            added_head_edge_ids: vec![],
            added_violation_indices: vec![],
            removed_modules: vec![],
            removed_edges: vec![],
            resolved_violations: vec![],
            package_changes: vec![],
        }
    }
}

/// Resolve `git_ref` (branch, tag, SHA, `HEAD`, or `A...B` merge-base range) and build an
/// in-memory [`OverlayFs`] containing only the base blobs needed for module-graph discovery.
///
/// For a branch, tag, or commit SHA (such as `origin/main`) that differs from `HEAD`, resolves the
/// merge base with `HEAD` so commits landing on the base branch after the fork do not cause false
/// positives, falling back to the ref itself if no common ancestor exists (for example in a
/// shallow clone).
pub(crate) fn resolve_git_diff(
    cwd: &Path,
    git_ref: &str,
    ignore: &PathMatcher,
    wants_file_tree: bool,
    wants_tool_config_entries: bool,
) -> Result<GitDiffInput, String> {
    let mut warnings = Vec::new();
    let explicit_range = git_ref.contains("...");
    let target_ref = if let Some((left, right)) = git_ref.split_once("...") {
        let left = if left.is_empty() { "HEAD" } else { left };
        let right = if right.is_empty() { "HEAD" } else { right };
        validate_git_ref_part(left, git_ref)?;
        validate_git_ref_part(right, git_ref)?;
        let out = run_git(cwd, &["merge-base", left, right])?;
        let sha = out.trim().to_string();
        if !is_valid_git_oid(&sha) {
            return Err(format!("could not resolve merge-base for `{git_ref}`"));
        }
        sha
    } else {
        validate_git_ref_part(git_ref, git_ref)?;
        git_ref.to_string()
    };

    // Resolve repo root, base commit SHA, HEAD SHA, and current branch label safely via
    // `--verify`, overlapped with collecting repo-local clean/process filter overrides.
    let commit_spec = format!("{target_ref}^{{commit}}");
    let (rev_out, filter_disable_env) = std::thread::scope(|s| {
        let rev_h = s.spawn(|| -> Result<(String, String, String, String), String> {
            let root = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
            let base = run_git(cwd, &["rev-parse", "--verify", "--quiet", &commit_spec])
                .map_err(|_| format!("invalid git ref `{git_ref}`"))?;
            let head =
                run_git(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).unwrap_or_default();
            let branch = run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
                .unwrap_or_else(|_| "HEAD".to_string());
            Ok((
                root.trim_end_matches(['\r', '\n']).to_string(),
                base.trim().to_string(),
                head.trim().to_string(),
                branch.trim().to_string(),
            ))
        });
        let filter_h = s.spawn(|| local_filter_disable_overrides(cwd));
        (
            rev_h.join().expect("git rev-parse thread panicked"),
            filter_h.join().expect("git filter config thread panicked"),
        )
    });
    let (repo_root_raw, mut base_sha_full, head_sha_full, head_branch) = rev_out?;
    let filter_disable_env = filter_disable_env?;
    if repo_root_raw.is_empty() {
        return Err("git rev-parse returned no repository root".to_string());
    }
    if !is_valid_git_oid(&base_sha_full) {
        return Err(format!("invalid git ref `{git_ref}`"));
    }
    let head_sha_full = if is_valid_git_oid(&head_sha_full) {
        head_sha_full
    } else {
        String::new()
    };

    if !explicit_range && !head_sha_full.is_empty() && base_sha_full != head_sha_full {
        match run_git(cwd, &["merge-base", &base_sha_full, &head_sha_full]) {
            Ok(out) => {
                let mb = out.trim();
                if is_valid_git_oid(mb) {
                    base_sha_full = mb.to_string();
                }
            }
            Err(_) => {
                let short = short_sha(&base_sha_full);
                warnings.push(format!(
                    "--diff={git_ref}: could not find a merge-base with HEAD (shallow clone or unrelated history); comparing directly against `{git_ref}` ({short})"
                ));
            }
        }
    }

    let repo_root = std::fs::canonicalize(&repo_root_raw)
        .map(|p| oxcruise_resolve::simplify_path(&p))
        .unwrap_or_else(|_| PathBuf::from(&repo_root_raw));
    let plain_cwd = oxcruise_resolve::simplify_path(cwd);
    let comparing_head = base_sha_full == head_sha_full;

    // Run `git diff`, `git ls-files --others`, and (when base != HEAD) `git diff --quiet HEAD`
    // in parallel so `head_label` accurately reflects whether the working tree is dirty.
    let (diff_bytes, untracked_bytes, tracked_dirty_vs_head) = std::thread::scope(|s| {
        let diff_h = s.spawn(|| {
            let mut cmd = git_command(&repo_root);
            apply_git_config_env(&mut cmd, &filter_disable_env);
            cmd.args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
                "--ignore-submodules=dirty",
                "--raw",
                "-z",
                "--no-renames",
                &base_sha_full,
                "--",
            ]);
            run_git_cmd_bytes(cmd, "diff")
        });
        let ls_h = s.spawn(|| {
            run_git_bytes(
                &repo_root,
                &["ls-files", "--others", "--exclude-standard", "-z"],
            )
        });
        let dirty_h = (!comparing_head).then(|| {
            s.spawn(|| {
                let mut cmd = git_command(&repo_root);
                apply_git_config_env(&mut cmd, &filter_disable_env);
                cmd.args([
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--submodule=short",
                    "--ignore-submodules=dirty",
                    "--quiet",
                    "HEAD",
                ])
                .status()
                .map(|st| !st.success())
                .unwrap_or(false)
            })
        });
        (
            diff_h.join().expect("git diff thread panicked"),
            ls_h.join().expect("git ls-files thread panicked"),
            dirty_h.map(|h| h.join().expect("git diff --quiet HEAD thread panicked")),
        )
    });
    let diff_bytes = diff_bytes?;
    let untracked_bytes = untracked_bytes?;

    let mut overlay = OverlayFs::default();
    let mut git_modified_rel = FxHashSet::default();
    let mut blobs_to_read: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut symlink_blobs_to_read: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut has_untracked = false;

    // Collect pnpm 12 `include:` catalog YAML paths from any `pnpm-workspace.yaml` at or above
    // `plain_cwd` (up to `repo_root`) so changes to included catalog files invalidate workspace
    // resolution and load their Base contents.
    let mut included_catalogs: FxHashSet<PathBuf> = FxHashSet::default();
    {
        let mut dir = Some(plain_cwd.as_path());
        while let Some(d) = dir {
            for p in oxcruise_resolve::collect_pnpm_included_catalogs(d, None) {
                included_catalogs.insert(p);
            }
            if d == repo_root {
                break;
            }
            dir = d.parent();
        }
    }
    // Track diffed/untracked entries that might turn out to be referenced by a Base-only
    // `pnpm-workspace.yaml` (or Base-only nested catalog include) or an inherited tsconfig once
    // Base blobs are loaded. Stores `(status_code, git_rel, old_is_symlink)`.
    let mut deferred_diff_entries: FxHashMap<PathBuf, (u8, String, bool)> = FxHashMap::default();
    let mut deferred_untracked: FxHashSet<PathBuf> = FxHashSet::default();

    for raw in untracked_bytes.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        has_untracked = true;
        let Ok(git_rel) = std::str::from_utf8(raw) else {
            continue;
        };
        let abs = repo_root.join(git_rel);
        let in_cwd = is_in_cwd_and_not_ignored(&abs, &plain_cwd, ignore);
        let is_res_cfg = (is_in_cwd_or_ancestor(&abs, &plain_cwd) && is_resolve_config_path(&abs))
            || included_catalogs.contains(&abs);
        let is_tool_cfg = !is_res_cfg
            && is_tool_config_for_cwd(&abs, &plain_cwd, in_cwd, wants_tool_config_entries);
        if is_res_cfg {
            overlay.resolve_config_changed = true;
        } else if is_tool_cfg {
            overlay.tool_config_changed = true;
        }
        if should_mark_absent(
            &abs,
            &plain_cwd,
            in_cwd,
            is_res_cfg || is_tool_cfg,
            wants_file_tree,
        ) {
            overlay.absent.insert(abs.clone());
        }
        if !is_res_cfg {
            deferred_untracked.insert(abs);
        }
    }

    let mut has_base_diff = false;
    let mut parts = diff_bytes.split(|&b| b == 0);
    while let Some(meta_bytes) = parts.next() {
        if meta_bytes.is_empty() {
            continue;
        }
        has_base_diff = true;
        let Some(path_bytes) = parts.next() else {
            break;
        };
        let Ok(meta) = std::str::from_utf8(meta_bytes) else {
            continue;
        };
        let Some((old_mode, new_mode, status)) = parse_raw_diff_meta(meta) else {
            continue;
        };
        let Ok(git_rel) = std::str::from_utf8(path_bytes) else {
            continue;
        };
        let old_is_gitlink = old_mode == "160000";
        let new_is_gitlink = new_mode == "160000";
        let old_is_symlink = old_mode == "120000";
        let mut code = status.as_bytes().first().copied().unwrap_or(0);
        // Submodule gitlinks (mode 160000) have no blob in the superproject object store.
        if old_is_gitlink && new_is_gitlink {
            continue;
        }
        match code {
            b'A' if new_is_gitlink => continue,
            b'D' if old_is_gitlink => continue,
            b'T' if old_is_gitlink => {
                // Base had a submodule, Head has a regular file/symlink: absent in Base.
                code = b'A';
            }
            b'T' if new_is_gitlink => {
                // Base had a regular file/symlink, Head has a submodule: deleted in Head.
                code = b'D';
            }
            _ if old_is_gitlink || new_is_gitlink => continue,
            _ => {}
        }

        let abs = repo_root.join(git_rel);
        let in_cwd = is_in_cwd_and_not_ignored(&abs, &plain_cwd, ignore);
        let is_res_cfg = (is_in_cwd_or_ancestor(&abs, &plain_cwd) && is_resolve_config_path(&abs))
            || included_catalogs.contains(&abs);
        let is_tool_cfg = !is_res_cfg
            && is_tool_config_for_cwd(&abs, &plain_cwd, in_cwd, wants_tool_config_entries);
        if is_res_cfg {
            overlay.resolve_config_changed = true;
        } else if is_tool_cfg {
            overlay.tool_config_changed = true;
        }
        let is_cfg = is_res_cfg || is_tool_cfg;

        match code {
            b'A' => {
                if should_mark_absent(&abs, &plain_cwd, in_cwd, is_cfg, wants_file_tree) {
                    overlay.absent.insert(abs.clone());
                }
                if !is_res_cfg {
                    deferred_diff_entries.insert(abs, (code, git_rel.to_string(), false));
                }
            }
            b'D' => {
                if wants_file_tree && in_cwd {
                    overlay.deleted_paths.insert(abs.clone());
                }
                if should_load_blob(&abs, &plain_cwd, ignore, is_cfg) {
                    overlay.deleted.insert(abs.clone());
                    if old_is_symlink {
                        symlink_blobs_to_read.push((git_rel.to_string(), abs, true));
                    } else {
                        blobs_to_read.push((git_rel.to_string(), abs, true));
                    }
                } else if !is_res_cfg {
                    deferred_diff_entries.insert(abs, (code, git_rel.to_string(), old_is_symlink));
                }
            }
            b'M' | b'T' | b'U' | b'C' if should_load_blob(&abs, &plain_cwd, ignore, is_cfg) => {
                git_modified_rel.insert(oxcruise_resolve::relative_to(&plain_cwd, &abs));
                let base_is_symlink = if code == b'U' {
                    match base_tree_entry_info(&repo_root, &base_sha_full, git_rel)? {
                        Some((mode, obj_type, _)) if obj_type == "blob" => mode == "120000",
                        Some(_) => {
                            overlay.absent.insert(abs);
                            continue;
                        }
                        None => {
                            overlay.absent.insert(abs);
                            continue;
                        }
                    }
                } else {
                    old_is_symlink
                };
                if base_is_symlink {
                    symlink_blobs_to_read.push((git_rel.to_string(), abs, code != b'U'));
                } else {
                    blobs_to_read.push((git_rel.to_string(), abs, code != b'U'));
                }
            }
            b'M' | b'T' | b'U' | b'C' if !is_res_cfg => {
                deferred_diff_entries.insert(abs, (code, git_rel.to_string(), old_is_symlink));
            }
            _ => {}
        }
    }

    if !blobs_to_read.is_empty() {
        load_blobs_batch(&repo_root, &base_sha_full, &blobs_to_read, &mut overlay)?;
    }
    if !symlink_blobs_to_read.is_empty() {
        load_base_symlink_blobs(
            &repo_root,
            &base_sha_full,
            &symlink_blobs_to_read,
            &mut overlay,
        )?;
    }

    // Also follow `include:` references inside Base blobs of `pnpm-workspace.yaml` so catalog
    // files modified/deleted only in Base are loaded too.
    if !deferred_diff_entries.is_empty() || !deferred_untracked.is_empty() {
        let mut ws_roots: Vec<PathBuf> = Vec::new();
        let mut dir = Some(plain_cwd.as_path());
        while let Some(d) = dir {
            if overlay.files.contains_key(&d.join("pnpm-workspace.yaml"))
                || d.join("pnpm-workspace.yaml").is_file()
            {
                ws_roots.push(d.to_path_buf());
            }
            if d == repo_root {
                break;
            }
            dir = d.parent();
        }
        let mut extra_blobs: Vec<(String, PathBuf, bool)> = Vec::new();
        let mut extra_symlinks: Vec<(String, PathBuf, bool)> = Vec::new();
        for ws_root in &ws_roots {
            let pnpm_path = ws_root.join("pnpm-workspace.yaml");
            let Some(yaml) =
                oxcruise_resolve::read_contained_catalog_yaml(ws_root, &pnpm_path, Some(&overlay))
            else {
                continue;
            };
            for inc in oxcruise_resolve::pnpm_include_paths_from_yaml(ws_root, &yaml) {
                if included_catalogs.insert(inc.clone()) {
                    if deferred_untracked.remove(&inc) {
                        overlay.resolve_config_changed = true;
                        overlay.absent.insert(inc);
                    } else if let Some((code, git_rel, old_is_symlink)) =
                        deferred_diff_entries.remove(&inc)
                    {
                        overlay.resolve_config_changed = true;
                        match code {
                            b'A' => {
                                overlay.absent.insert(inc);
                            }
                            b'D' => {
                                overlay.deleted.insert(inc.clone());
                                if old_is_symlink {
                                    extra_symlinks.push((git_rel, inc, true));
                                } else {
                                    extra_blobs.push((git_rel, inc, true));
                                }
                            }
                            _ => {
                                git_modified_rel
                                    .insert(oxcruise_resolve::relative_to(&plain_cwd, &inc));
                                if old_is_symlink {
                                    extra_symlinks.push((git_rel, inc, code != b'U'));
                                } else {
                                    extra_blobs.push((git_rel, inc, code != b'U'));
                                }
                            }
                        }
                    }
                }
            }
        }
        if !extra_blobs.is_empty() {
            load_blobs_batch(&repo_root, &base_sha_full, &extra_blobs, &mut overlay)?;
        }
        if !extra_symlinks.is_empty() {
            load_base_symlink_blobs(&repo_root, &base_sha_full, &extra_symlinks, &mut overlay)?;
        }

        // Also track local relative tsconfig `extends` targets (including literal targets with
        // non-`.json` extensions such as `./config/shared.base`) when any deferred file was
        // modified, added, deleted, or untracked.
        if !deferred_diff_entries.is_empty() || !deferred_untracked.is_empty() {
            track_extended_tsconfig_blobs(
                &repo_root,
                &plain_cwd,
                &base_sha_full,
                &mut overlay,
                &mut git_modified_rel,
                &mut deferred_diff_entries,
                &mut deferred_untracked,
            )?;
        }
    }
    overlay.finalize_deleted(&repo_root);

    let dirty_working_tree = if comparing_head {
        has_untracked || has_base_diff
    } else {
        has_untracked || tracked_dirty_vs_head.unwrap_or(false)
    };
    let base_sha = short_sha(&base_sha_full).to_string();
    let head_label = if dirty_working_tree {
        if head_branch == "HEAD" || head_branch.is_empty() {
            "working tree".to_string()
        } else {
            format!("{head_branch} (working tree)")
        }
    } else if head_branch == "HEAD" || head_branch.is_empty() {
        "HEAD".to_string()
    } else {
        head_branch.to_string()
    };

    Ok(GitDiffInput {
        base_ref: git_ref.to_string(),
        base_sha,
        head_label,
        overlay: Arc::new(overlay),
        git_modified_rel,
        warnings,
    })
}

fn validate_git_ref_part(part: &str, full_ref: &str) -> Result<(), String> {
    if part.is_empty()
        || part.starts_with('-')
        || part.contains("..")
        || part.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(format!("invalid git ref `{full_ref}`"));
    }
    Ok(())
}

fn is_valid_git_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn parse_raw_diff_meta(meta: &str) -> Option<(&str, &str, &str)> {
    let rest = meta.strip_prefix(':')?;
    let mut toks = rest.split_ascii_whitespace();
    let old_mode = toks.next()?;
    let new_mode = toks.next()?;
    let _old_oid = toks.next()?;
    let _new_oid = toks.next()?;
    let status = toks.next()?;
    Some((old_mode, new_mode, status))
}

fn is_ignored(abs: &Path, cwd: &Path, ignore: &PathMatcher) -> bool {
    if ignore.is_empty() {
        return false;
    }
    let rel = oxcruise_resolve::relative_to(cwd, abs);
    ignore.is_match(&rel)
}

fn is_in_cwd_and_not_ignored(abs: &Path, cwd: &Path, ignore: &PathMatcher) -> bool {
    abs.starts_with(cwd) && !is_ignored(abs, cwd, ignore)
}

fn should_mark_absent(
    abs: &Path,
    cwd: &Path,
    in_cwd: bool,
    is_cfg: bool,
    wants_file_tree: bool,
) -> bool {
    is_cfg
        || (in_cwd && wants_file_tree)
        || ((in_cwd || !abs.starts_with(cwd)) && oxcruise_graph::is_parseable_path(abs))
}

fn should_load_blob(abs: &Path, cwd: &Path, ignore: &PathMatcher, is_cfg: bool) -> bool {
    if is_cfg {
        return true;
    }
    if !oxcruise_graph::is_parseable_path(abs) {
        return false;
    }
    !is_ignored(abs, cwd, ignore)
}

fn is_in_cwd_or_ancestor(abs: &Path, cwd: &Path) -> bool {
    abs.starts_with(cwd) || abs.parent().is_some_and(|p| cwd.starts_with(p))
}

fn is_tool_config_for_cwd(
    abs: &Path,
    cwd: &Path,
    in_cwd: bool,
    wants_tool_config_entries: bool,
) -> bool {
    let Some(name) = abs.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name.ends_with(".html") {
        // HTML files are only read by Vite entry discovery inside the project (never as
        // `oxcruise-report.html` visualizer output, and never outside `cwd` or when ignored).
        return wants_tool_config_entries && in_cwd && name != "oxcruise-report.html";
    }
    // Tool discovery does not apply graph ignore patterns, so keep non-HTML tool configs tracked
    // even when excluded by `ignorePatterns`.
    if !abs.starts_with(cwd)
        && !abs.parent().is_some_and(|p| cwd.starts_with(p))
        && !abs
            .parent()
            .and_then(Path::parent)
            .is_some_and(|gp| cwd.starts_with(gp))
    {
        return false;
    }
    is_tool_config_path(abs)
}

fn is_tsconfig_or_jsconfig_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name.ends_with(".json") && (name.starts_with("tsconfig") || name.starts_with("jsconfig"))
}

/// Files that affect module resolution, workspace discovery, or declared `package.json` manifests.
pub(crate) fn is_resolve_config_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name == "package.json"
        || name == "pnpm-workspace.yaml"
        || name == ".gitignore"
        || is_tsconfig_or_jsconfig_path(path)
}

/// Static tool configs read by `oxcruise_graph::tool_configs::discover`.
pub(crate) fn is_tool_config_path(path: &Path) -> bool {
    oxcruise_graph::is_known_tool_config_path(path)
}

/// Maximum tsconfig/jsconfig size read when tracing `extends` targets during `--diff` (2 MiB).
const MAX_TSCONFIG_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum Base blob size loaded into `OverlayFs` during `--diff` (16 MiB).
const MAX_OVERLAY_BLOB_BYTES: u64 = 16 * 1024 * 1024;

/// Canonicalize `path` and simplify it only when its target stays inside `canon_repo_root`.
fn canonical_contained_path(path: &Path, canon_repo_root: Option<&Path>) -> Option<PathBuf> {
    let canon_root = canon_repo_root?;
    let canon = std::fs::canonicalize(path).ok()?;
    if !canon.starts_with(canon_root) {
        return None;
    }
    Some(oxcruise_resolve::simplify_path(&canon))
}

/// Resolve a dangling on-disk symlink chain lexically inside `repo_root` so a Base-deleted
/// symlink target can still be matched against `deferred_diff_entries` and `overlay.files`.
fn resolve_contained_head_target(
    path: &Path,
    repo_root: &Path,
    canon_repo_root: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(canon) = canonical_contained_path(path, canon_repo_root) {
        return Some(canon);
    }
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let mut cur = path.to_path_buf();
    let mut visited: FxHashSet<PathBuf> = FxHashSet::default();
    for _ in 0..MAX_BASE_SYMLINK_HOPS {
        if !visited.insert(cur.clone()) {
            return None;
        }
        let target = std::fs::read_link(&cur).ok()?;
        let next = if target.is_absolute() {
            let simplified = oxcruise_resolve::simplify_path(&target);
            if !simplified.starts_with(repo_root) || simplified == repo_root {
                return None;
            }
            simplified
        } else {
            let parent = cur.parent()?;
            resolve_contained_symlink_target(parent, target.to_str()?, repo_root)?
        };
        if let Some(canon) = canonical_contained_path(&next, canon_repo_root) {
            return Some(canon);
        }
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => cur = next,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(next),
            _ => return None,
        }
    }
    None
}

/// Read an already-validated canonical file only if it is a regular file (never a FIFO, device, or
/// directory) and fits within [`MAX_TSCONFIG_BYTES`].
fn read_contained_file(canon: &Path) -> Option<String> {
    let meta = std::fs::metadata(canon).ok()?;
    if !meta.is_file() || meta.len() > MAX_TSCONFIG_BYTES {
        return None;
    }
    let file = std::fs::File::open(canon).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = String::new();
    let n = file
        .take(MAX_TSCONFIG_BYTES + 1)
        .read_to_string(&mut out)
        .ok()?;
    if n as u64 > MAX_TSCONFIG_BYTES {
        return None;
    }
    Some(out)
}

/// Read a tsconfig/jsconfig file only if its canonical target stays inside `canon_repo_root`, is a
/// regular file (never a FIFO, device, or directory), and fits within [`MAX_TSCONFIG_BYTES`].
fn read_contained_tsconfig(path: &Path, canon_repo_root: Option<&Path>) -> Option<String> {
    let canon = canonical_contained_path(path, canon_repo_root)?;
    read_contained_file(&canon)
}

fn read_overlay_tsconfig(overlay: &OverlayFs, path: &Path) -> Option<Option<String>> {
    overlay.read_str(path).map(|res| {
        res.ok()
            .filter(|s| s.len() as u64 <= MAX_TSCONFIG_BYTES)
            .map(str::to_string)
    })
}

/// Read a Base tsconfig/jsconfig source, checking the overlay for both the lexical path and its
/// contained canonical (or dangling symlink) target before falling back to disk.
fn read_base_tsconfig(
    path: &Path,
    repo_root: &Path,
    canon_repo_root: Option<&Path>,
    overlay: &OverlayFs,
) -> Option<String> {
    if let Some(res) = read_overlay_tsconfig(overlay, path) {
        return res;
    }
    let target = resolve_contained_head_target(path, repo_root, canon_repo_root)?;
    if let Some(res) = read_overlay_tsconfig(overlay, &target) {
        return res;
    }
    read_contained_file(&target)
}

/// Maximum symlink hops followed when resolving a Base tsconfig symlink in Git trees.
const MAX_BASE_SYMLINK_HOPS: usize = 8;

/// Lexically resolve a relative symlink target `rel` against `base_dir` while ensuring the
/// resulting path stays strictly inside `repo_root`.
fn resolve_contained_symlink_target(
    base_dir: &Path,
    rel: &str,
    repo_root: &Path,
) -> Option<PathBuf> {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return None;
    }
    let mut out = base_dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() || !out.starts_with(repo_root) {
                    return None;
                }
            }
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    if out == repo_root || !out.starts_with(repo_root) {
        return None;
    }
    Some(out)
}

/// Resolve the `git cat-file --batch` object specifier for `(base_sha, git_rel)`.
/// When `git_rel` contains `\n` or `\r` (which would split the newline-delimited batch protocol),
/// resolves the entry's exact blob OID via `git ls-tree -z` instead.
fn cat_file_object_spec(
    repo_root: &Path,
    base_sha: &str,
    git_rel: &str,
) -> Result<Option<String>, String> {
    if !git_rel.contains(['\n', '\r']) {
        return Ok(Some(format!("{base_sha}:{git_rel}")));
    }
    match base_tree_entry_info(repo_root, base_sha, git_rel)? {
        Some((_, obj_type, oid)) if obj_type == "blob" => Ok(Some(oid)),
        _ => Ok(None),
    }
}

/// Read a single Base blob from Git up to `max_bytes`. Returns `Ok(None)` if the object is not a
/// blob or exceeds `max_bytes` (without allocating oversized buffers), and returns `Err` when a
/// required blob is missing in a partial/shallow clone.
fn read_base_blob_limited(
    repo_root: &Path,
    base_sha: &str,
    git_rel: &str,
    max_bytes: u64,
    required: bool,
) -> Result<Option<Vec<u8>>, String> {
    let Some(spec) = cat_file_object_spec(repo_root, base_sha, git_rel)? else {
        if required {
            let short = short_sha(base_sha);
            return Err(format!(
                "base blob `{git_rel}` is unavailable in commit `{short}` (partial or shallow clone); fetch the missing objects (e.g. `git fetch --refetch`) before running `--diff`"
            ));
        }
        return Ok(None);
    };

    let mut child = git_command(repo_root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to run `git cat-file --batch`: {e}"))?;

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut needs_kill = false;

    let res = (|| -> Result<Option<Vec<u8>>, String> {
        writeln!(stdin, "{spec}")
            .map_err(|e| format!("failed writing to git cat-file stdin: {e}"))?;
        drop(stdin);

        let mut reader = BufReader::new(stdout);
        let mut header = String::new();
        let n = reader
            .read_line(&mut header)
            .map_err(|e| format!("failed reading git cat-file header: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header.trim_end_matches(['\r', '\n']);
        if trimmed.ends_with(" missing") {
            if required {
                let short = short_sha(base_sha);
                return Err(format!(
                    "base blob `{git_rel}` is unavailable in commit `{short}` (partial or shallow clone); fetch the missing objects (e.g. `git fetch --refetch`) before running `--diff`"
                ));
            }
            return Ok(None);
        }
        let mut toks = trimmed.split_whitespace();
        let _oid = toks.next();
        let obj_type = toks.next().unwrap_or("");
        let size: u64 = toks
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("unexpected git cat-file header: `{trimmed}`"))?;
        if obj_type != "blob" || size > max_bytes {
            needs_kill = true;
            return Ok(None);
        }
        let mut buf = vec![0u8; size as usize];
        reader
            .read_exact(&mut buf)
            .map_err(|e| format!("failed reading git cat-file blob: {e}"))?;
        // Consume the trailing newline written by `git cat-file --batch` so closing stdout does
        // not race and kill the child with SIGPIPE on larger blobs.
        let mut nl = [0u8; 1];
        let _ = reader.read_exact(&mut nl);
        Ok(Some(buf))
    })();

    if needs_kill || res.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for git cat-file: {e}"))?;
    let out = res?;
    if !needs_kill && !status.success() {
        return Err(format!("`git cat-file --batch` exited with {status}"));
    }
    Ok(out)
}

/// Inspect the Base tree entry for `git_rel`, returning `(mode, obj_type, oid)` when present.
/// Propagates `git ls-tree` failures (e.g. treeless partial clones) instead of swallowing them.
fn base_tree_entry_info(
    repo_root: &Path,
    base_sha: &str,
    git_rel: &str,
) -> Result<Option<(String, String, String)>, String> {
    let out = run_git_bytes(
        repo_root,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            base_sha,
            "--",
            git_rel,
        ],
    )?;
    let Some(entry) = out.split(|&b| b == 0).find(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Ok(entry_str) = std::str::from_utf8(entry) else {
        return Ok(None);
    };
    let Some((meta, path)) = entry_str.split_once('\t') else {
        return Ok(None);
    };
    if path != git_rel {
        return Ok(None);
    }
    let mut toks = meta.split_ascii_whitespace();
    let Some(mode) = toks.next() else {
        return Ok(None);
    };
    let Some(obj_type) = toks.next() else {
        return Ok(None);
    };
    let Some(oid) = toks.next() else {
        return Ok(None);
    };
    Ok(Some((
        mode.to_string(),
        obj_type.to_string(),
        oid.to_string(),
    )))
}

/// Resolve Base symlink entries (`mode 120000`) relative to each link's directory inside the Base
/// tree, loading the final regular-file target's content under `link_abs` in `overlay.files`.
/// Retains containment, size, and hop (`MAX_BASE_SYMLINK_HOPS`) limits; broken, escaping, cyclic,
/// non-regular, or oversized targets are marked absent in Base rather than storing raw symlink
/// text or falling back to Head disk files.
fn load_base_symlink_blobs(
    repo_root: &Path,
    base_sha: &str,
    symlinks: &[(String, PathBuf, bool)],
    overlay: &mut OverlayFs,
) -> Result<(), String> {
    for (git_rel, link_abs, required) in symlinks {
        let max_bytes = if is_tsconfig_or_jsconfig_path(link_abs) {
            MAX_TSCONFIG_BYTES
        } else {
            MAX_OVERLAY_BLOB_BYTES
        };
        let mut cur_rel = git_rel.clone();
        let mut cur_abs = link_abs.clone();
        let mut visited: FxHashSet<String> = FxHashSet::default();
        let mut resolved: Option<Vec<u8>> = None;

        for _ in 0..MAX_BASE_SYMLINK_HOPS {
            if !visited.insert(cur_rel.clone()) {
                break;
            }
            let Some(link_bytes) = read_base_blob_limited(
                repo_root,
                base_sha,
                &cur_rel,
                MAX_TSCONFIG_BYTES,
                *required,
            )?
            else {
                break;
            };
            let Ok(target_str) = std::str::from_utf8(&link_bytes) else {
                break;
            };
            let Some(parent) = cur_abs.parent() else {
                break;
            };
            let Some(next_abs) = resolve_contained_symlink_target(parent, target_str, repo_root)
            else {
                break;
            };
            let next_rel = oxcruise_resolve::relative_to(repo_root, &next_abs);
            let Some((mode, obj_type, _oid)) =
                base_tree_entry_info(repo_root, base_sha, &next_rel)?
            else {
                break;
            };
            if obj_type != "blob" {
                break;
            }
            if mode == "120000" {
                cur_rel = next_rel;
                cur_abs = next_abs;
                continue;
            }
            if mode == "100644" || mode == "100755" {
                resolved =
                    read_base_blob_limited(repo_root, base_sha, &next_rel, max_bytes, *required)?;
            }
            break;
        }

        if let Some(buf) = resolved {
            overlay.files.insert(link_abs.clone(), Arc::from(buf));
        } else {
            overlay.deleted.remove(link_abs);
            overlay.absent.insert(link_abs.clone());
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn claim_deferred_tsconfig(
    target: &Path,
    plain_cwd: &Path,
    overlay: &mut OverlayFs,
    git_modified_rel: &mut FxHashSet<String>,
    deferred_diff_entries: &mut FxHashMap<PathBuf, (u8, String, bool)>,
    deferred_untracked: &mut FxHashSet<PathBuf>,
    extra_blobs: &mut Vec<(String, PathBuf, bool)>,
    extra_symlinks: &mut Vec<(String, PathBuf, bool)>,
) -> bool {
    if deferred_untracked.remove(target) {
        overlay.resolve_config_changed = true;
        overlay.tool_config_changed = true;
        overlay.absent.insert(target.to_path_buf());
        true
    } else if let Some((code, git_rel, old_is_symlink)) = deferred_diff_entries.remove(target) {
        overlay.resolve_config_changed = true;
        overlay.tool_config_changed = true;
        match code {
            b'A' => {
                overlay.absent.insert(target.to_path_buf());
            }
            b'D' => {
                overlay.deleted.insert(target.to_path_buf());
                if old_is_symlink {
                    extra_symlinks.push((git_rel, target.to_path_buf(), true));
                } else {
                    extra_blobs.push((git_rel, target.to_path_buf(), true));
                }
            }
            _ => {
                git_modified_rel.insert(oxcruise_resolve::relative_to(plain_cwd, target));
                if old_is_symlink {
                    extra_symlinks.push((git_rel, target.to_path_buf(), code != b'U'));
                } else {
                    extra_blobs.push((git_rel, target.to_path_buf(), code != b'U'));
                }
            }
        }
        true
    } else {
        false
    }
}

fn track_extended_tsconfig_blobs(
    repo_root: &Path,
    plain_cwd: &Path,
    base_sha_full: &str,
    overlay: &mut OverlayFs,
    git_modified_rel: &mut FxHashSet<String>,
    deferred_diff_entries: &mut FxHashMap<PathBuf, (u8, String, bool)>,
    deferred_untracked: &mut FxHashSet<PathBuf>,
) -> Result<(), String> {
    let canon_repo_root = std::fs::canonicalize(repo_root).ok();
    let mut seed_configs: FxHashSet<PathBuf> = FxHashSet::default();
    if let Ok(ts_bytes) = run_git_bytes(
        repo_root,
        &["ls-files", "-z", "--", "*tsconfig*.json", "*jsconfig*.json"],
    ) {
        for raw in ts_bytes.split(|&b| b == 0) {
            if raw.is_empty() {
                continue;
            }
            if let Ok(rel) = std::str::from_utf8(raw) {
                let abs = repo_root.join(rel);
                if is_tsconfig_or_jsconfig_path(&abs) {
                    seed_configs.insert(abs);
                }
            }
        }
    }
    for p in overlay.absent.iter().chain(overlay.files.keys()) {
        if is_tsconfig_or_jsconfig_path(p) {
            seed_configs.insert(p.clone());
        }
    }

    let dir_has_package_json = |dir: &Path, ov: &OverlayFs| -> bool {
        let pkg = dir.join("package.json");
        pkg.is_file() || ov.deleted.contains(&pkg) || ov.files.contains_key(&pkg)
    };

    // Detect newly added, modified, or deleted shared TypeScript JSON files next to
    // `package.json` (e.g. `node.json`, `base.json`) that do not have a `tsconfig*.json` name.
    let mut seed_blobs: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut seed_symlinks: Vec<(String, PathBuf, bool)> = Vec::new();

    let shared_untracked_candidates: Vec<PathBuf> = deferred_untracked
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(oxcruise_graph::is_candidate_shared_tsconfig_name)
                && p.parent()
                    .is_some_and(|dir| dir_has_package_json(dir, overlay))
        })
        .cloned()
        .collect();
    for cand in shared_untracked_candidates {
        if read_contained_tsconfig(&cand, canon_repo_root.as_deref())
            .as_deref()
            .is_some_and(oxcruise_graph::is_tsconfig_source)
            && claim_deferred_tsconfig(
                &cand,
                plain_cwd,
                overlay,
                git_modified_rel,
                deferred_diff_entries,
                deferred_untracked,
                &mut seed_blobs,
                &mut seed_symlinks,
            )
        {
            seed_configs.insert(cand);
        }
    }

    let shared_diff_candidates: Vec<(PathBuf, u8, String, bool)> = deferred_diff_entries
        .iter()
        .filter(|(p, _)| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(oxcruise_graph::is_candidate_shared_tsconfig_name)
                && p.parent()
                    .is_some_and(|dir| dir_has_package_json(dir, overlay))
        })
        .map(|(p, (code, git_rel, old_is_symlink))| {
            (p.clone(), *code, git_rel.clone(), *old_is_symlink)
        })
        .collect();
    for (cand, code, git_rel, old_is_symlink) in shared_diff_candidates {
        let head_matches = code != b'D'
            && read_contained_tsconfig(&cand, canon_repo_root.as_deref())
                .as_deref()
                .is_some_and(oxcruise_graph::is_tsconfig_source);
        let base_matches = if head_matches || code == b'A' || old_is_symlink {
            false
        } else {
            read_base_blob_limited(
                repo_root,
                base_sha_full,
                &git_rel,
                MAX_TSCONFIG_BYTES,
                false,
            )?
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .as_deref()
            .is_some_and(oxcruise_graph::is_tsconfig_source)
        };
        if (head_matches || base_matches)
            && claim_deferred_tsconfig(
                &cand,
                plain_cwd,
                overlay,
                git_modified_rel,
                deferred_diff_entries,
                deferred_untracked,
                &mut seed_blobs,
                &mut seed_symlinks,
            )
        {
            seed_configs.insert(cand);
        }
    }

    // Seed existing shared TypeScript JSON files next to `package.json` so changes to their
    // local `extends` targets are also tracked.
    if !deferred_diff_entries.is_empty() || !deferred_untracked.is_empty() {
        let mut pkg_dirs: FxHashSet<PathBuf> = FxHashSet::default();
        if let Ok(pkg_bytes) = run_git_bytes(repo_root, &["ls-files", "-z", "--", "*package.json"])
        {
            for raw in pkg_bytes.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                if let Ok(rel) = std::str::from_utf8(raw) {
                    let abs = repo_root.join(rel);
                    if abs.file_name().and_then(|s| s.to_str()) == Some("package.json")
                        && let Some(dir) = abs.parent()
                    {
                        pkg_dirs.insert(dir.to_path_buf());
                    }
                }
            }
        }
        for dir in pkg_dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(oxcruise_graph::is_candidate_shared_tsconfig_name)
                    && !seed_configs.contains(&path)
                    && read_contained_tsconfig(&path, canon_repo_root.as_deref())
                        .as_deref()
                        .is_some_and(oxcruise_graph::is_tsconfig_source)
                {
                    seed_configs.insert(path);
                }
            }
        }
    }

    // If a seed tsconfig itself is a symlink (including dangling in Head) to a changed deferred
    // target, load its Base blob before reading Base contents.
    for cfg in &seed_configs {
        if let Some(target) =
            resolve_contained_head_target(cfg, repo_root, canon_repo_root.as_deref())
            && target != *cfg
        {
            claim_deferred_tsconfig(
                &target,
                plain_cwd,
                overlay,
                git_modified_rel,
                deferred_diff_entries,
                deferred_untracked,
                &mut seed_blobs,
                &mut seed_symlinks,
            );
        }
    }
    if !seed_blobs.is_empty() {
        load_blobs_batch(repo_root, base_sha_full, &seed_blobs, overlay)?;
    }
    if !seed_symlinks.is_empty() {
        load_base_symlink_blobs(repo_root, base_sha_full, &seed_symlinks, overlay)?;
    }

    let mut visited_head: FxHashSet<PathBuf> = FxHashSet::default();
    let mut visited_base: FxHashSet<PathBuf> = FxHashSet::default();
    let mut frontier: Vec<PathBuf> = seed_configs.into_iter().collect();

    for _ in 0..4 {
        if frontier.is_empty()
            || (deferred_diff_entries.is_empty() && deferred_untracked.is_empty())
        {
            break;
        }
        let mut next_frontier: Vec<PathBuf> = Vec::new();
        let mut extra_blobs: Vec<(String, PathBuf, bool)> = Vec::new();
        let mut extra_symlinks: Vec<(String, PathBuf, bool)> = Vec::new();

        for cfg_path in frontier.drain(..) {
            let Some(cfg_dir) = cfg_path.parent() else {
                continue;
            };
            let head_src = if visited_head.insert(cfg_path.clone()) {
                read_contained_tsconfig(&cfg_path, canon_repo_root.as_deref())
            } else {
                None
            };
            let base_src = if visited_base.insert(cfg_path.clone()) {
                read_base_tsconfig(&cfg_path, repo_root, canon_repo_root.as_deref(), overlay)
            } else {
                None
            };

            let mut process_source = |src: &str, is_base: bool, visited: &FxHashSet<PathBuf>| {
                for cand in oxcruise_graph::tsconfig_extends_candidates_from_source(cfg_dir, src) {
                    if !cand.starts_with(repo_root) {
                        continue;
                    }
                    let mut claimed = claim_deferred_tsconfig(
                        &cand,
                        plain_cwd,
                        overlay,
                        git_modified_rel,
                        deferred_diff_entries,
                        deferred_untracked,
                        &mut extra_blobs,
                        &mut extra_symlinks,
                    );
                    let target = if claimed {
                        None
                    } else {
                        resolve_contained_head_target(&cand, repo_root, canon_repo_root.as_deref())
                    };
                    if !claimed
                        && let Some(ref resolved_target) = target
                        && resolved_target != &cand
                    {
                        claimed = claim_deferred_tsconfig(
                            resolved_target,
                            plain_cwd,
                            overlay,
                            git_modified_rel,
                            deferred_diff_entries,
                            deferred_untracked,
                            &mut extra_blobs,
                            &mut extra_symlinks,
                        );
                    }
                    if claimed {
                        next_frontier.push(cand);
                    } else if !visited.contains(&cand) {
                        let exists = if is_base {
                            overlay.files.contains_key(&cand)
                                || target
                                    .as_ref()
                                    .is_some_and(|c| overlay.files.contains_key(c))
                                || (!overlay.absent.contains(&cand) && cand.is_file())
                        } else {
                            cand.is_file()
                        };
                        if exists {
                            next_frontier.push(cand);
                        }
                    }
                }
            };

            if let Some(src) = head_src {
                process_source(&src, false, &visited_head);
            }
            if let Some(src) = base_src {
                process_source(&src, true, &visited_base);
            }
        }

        if !extra_blobs.is_empty() {
            load_blobs_batch(repo_root, base_sha_full, &extra_blobs, overlay)?;
        }
        if !extra_symlinks.is_empty() {
            load_base_symlink_blobs(repo_root, base_sha_full, &extra_symlinks, overlay)?;
        }
        frontier = next_frontier;
    }
    Ok(())
}

fn load_blobs_batch(
    repo_root: &Path,
    base_sha: &str,
    blobs: &[(String, PathBuf, bool)],
    overlay: &mut OverlayFs,
) -> Result<(), String> {
    // Resolve safe `cat-file --batch` object specs up front so filenames containing `\n`/`\r`
    // use their OID instead of desynchronizing the newline-delimited batch protocol.
    let mut queued: Vec<(String, &str, &PathBuf, bool, u64)> = Vec::with_capacity(blobs.len());
    for (git_rel, abs, required) in blobs {
        let Some(spec) = cat_file_object_spec(repo_root, base_sha, git_rel)? else {
            if *required {
                let short = short_sha(base_sha);
                return Err(format!(
                    "base blob `{git_rel}` is unavailable in commit `{short}` (partial or shallow clone); fetch the missing objects (e.g. `git fetch --refetch`) before running `--diff`"
                ));
            }
            overlay.absent.insert(abs.clone());
            continue;
        };
        let max_bytes = if is_tsconfig_or_jsconfig_path(abs) || is_tool_config_path(abs) {
            MAX_TSCONFIG_BYTES
        } else {
            MAX_OVERLAY_BLOB_BYTES
        };
        queued.push((spec, git_rel.as_str(), abs, *required, max_bytes));
    }
    if queued.is_empty() {
        return Ok(());
    }

    let mut child = git_command(repo_root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to run `git cat-file --batch`: {e}"))?;

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");

    overlay.files.reserve(queued.len());

    let read_res = std::thread::scope(|scope| {
        let specs: Vec<&str> = queued.iter().map(|(s, ..)| s.as_str()).collect();
        let writer = scope.spawn(move || -> Result<(), String> {
            let mut w = std::io::BufWriter::with_capacity(64 * 1024, &mut stdin);
            for spec in specs {
                writeln!(w, "{spec}")
                    .map_err(|e| format!("failed writing to git cat-file stdin: {e}"))?;
            }
            w.flush()
                .map_err(|e| format!("failed flushing git cat-file stdin: {e}"))
        });

        let loop_res = (|| -> Result<Option<String>, String> {
            let mut reader = BufReader::with_capacity(64 * 1024, stdout);
            let mut header = String::new();
            let mut missing_required: Option<String> = None;
            for (_, git_rel, abs, required, max_bytes) in &queued {
                header.clear();
                let n = reader
                    .read_line(&mut header)
                    .map_err(|e| format!("failed reading git cat-file header: {e}"))?;
                if n == 0 {
                    break;
                }
                let trimmed = header.trim_end_matches(['\r', '\n']);
                if trimmed.ends_with(" missing") {
                    if *required && missing_required.is_none() {
                        missing_required = Some((*git_rel).to_string());
                    } else if !*required {
                        overlay.absent.insert((*abs).clone());
                    }
                    continue;
                }
                let mut toks = trimmed.split_whitespace();
                let _oid = toks.next();
                let obj_type = toks.next().unwrap_or("");
                let size: u64 = toks
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| format!("unexpected git cat-file header: `{trimmed}`"))?;
                if size > *max_bytes {
                    // Drain oversized object + trailing newline without allocating a huge buffer.
                    std::io::copy(&mut reader.by_ref().take(size + 1), &mut std::io::sink())
                        .map_err(|e| format!("failed draining oversized git cat-file blob: {e}"))?;
                    overlay.deleted.remove(*abs);
                    overlay.absent.insert((*abs).clone());
                    continue;
                }
                let mut buf = vec![0u8; size as usize];
                reader
                    .read_exact(&mut buf)
                    .map_err(|e| format!("failed reading git cat-file blob: {e}"))?;
                let mut nl = [0u8; 1];
                let _ = reader.read_exact(&mut nl);
                if obj_type == "blob" {
                    overlay.files.insert((*abs).clone(), Arc::from(buf));
                }
            }
            Ok(missing_required)
        })();

        // On reader failure, kill child before joining `writer` so a full stdin pipe cannot deadlock.
        let missing_required = match loop_res {
            Ok(missing) => missing,
            Err(err) => {
                let _ = child.kill();
                let _ = writer.join();
                return Err(err);
            }
        };
        writer.join().expect("git cat-file writer panicked")?;
        if let Some(git_rel) = missing_required {
            let short = short_sha(base_sha);
            return Err(format!(
                "base blob `{git_rel}` is unavailable in commit `{short}` (partial or shallow clone); fetch the missing objects (e.g. `git fetch --refetch`) before running `--diff`"
            ));
        }
        Ok(())
    });

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for git cat-file: {e}"))?;
    read_res?;
    if !status.success() {
        return Err(format!("`git cat-file --batch` exited with {status}"));
    }
    Ok(())
}

fn bytes_to_git_config_key(bytes: Vec<u8>) -> Result<OsString, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).map(OsString::from).map_err(|_| {
            "repository defines a non-UTF-8 local git filter that cannot be safely disabled"
                .to_string()
        })
    }
}

/// Sentinel config key injected via `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` when enumerating
/// local filters so we can verify in the same `git config --list` call that the installed Git
/// supports the env-var config channel (Git 2.31+) before running `git diff`.
const ENV_CONFIG_PROBE_KEY: &str = "oxcruise.envconfigprobe";

fn extract_filter_driver(key: &[u8]) -> Option<&[u8]> {
    let rest = key.strip_prefix(b"filter.")?;
    rest.strip_suffix(b".clean")
        .or_else(|| rest.strip_suffix(b".process"))
}

fn parse_scoped_git_config_list(stdout: &[u8]) -> (Vec<Vec<u8>>, bool) {
    let mut drivers: Vec<Vec<u8>> = Vec::new();
    let mut seen: FxHashSet<Vec<u8>> = FxHashSet::default();
    let mut env_config_supported = false;
    let mut parts = stdout.split(|&b| b == 0);
    while let Some(scope_bytes) = parts.next() {
        if scope_bytes.is_empty() {
            continue;
        }
        let Some(key_bytes) = parts.next() else {
            break;
        };
        if scope_bytes == b"command" && key_bytes == ENV_CONFIG_PROBE_KEY.as_bytes() {
            env_config_supported = true;
        } else if matches!(scope_bytes, b"local" | b"worktree")
            && let Some(driver) = extract_filter_driver(key_bytes)
            && seen.insert(driver.to_vec())
        {
            drivers.push(driver.to_vec());
        }
    }
    (drivers, env_config_supported)
}

fn build_filter_disable_overrides(
    drivers: Vec<Vec<u8>>,
    env_config_supported: bool,
) -> Result<Vec<(OsString, OsString)>, String> {
    if drivers.is_empty() {
        return Ok(Vec::new());
    }
    if !env_config_supported {
        return Err(
            "repository defines local Git clean/process filters, which require Git 2.31+ (`GIT_CONFIG_COUNT` support) to safely disable during `--diff`"
                .to_string(),
        );
    }
    let mut overrides = Vec::with_capacity(drivers.len() * 3);
    for driver in drivers {
        let make_key = |suffix: &[u8]| -> Result<OsString, String> {
            let mut key = Vec::with_capacity(7 + driver.len() + suffix.len());
            key.extend_from_slice(b"filter.");
            key.extend_from_slice(&driver);
            key.extend_from_slice(suffix);
            bytes_to_git_config_key(key)
        };
        overrides.push((make_key(b".clean")?, OsString::new()));
        overrides.push((make_key(b".process")?, OsString::new()));
        overrides.push((make_key(b".required")?, OsString::from("false")));
    }
    Ok(overrides)
}

fn local_filter_disable_overrides_fallback(
    cwd: &Path,
) -> Result<Vec<(OsString, OsString)>, String> {
    let mut drivers: Vec<Vec<u8>> = Vec::new();
    let mut seen: FxHashSet<Vec<u8>> = FxHashSet::default();
    let mut saw_worktree_config_key = false;

    let fallback = git_command(cwd)
        .args([
            "config",
            "--local",
            "--includes",
            "--null",
            "--name-only",
            "--list",
        ])
        .output()
        .map_err(|e| format!("failed to run `git config --local --list`: {e}"))?;
    if !fallback.status.success() {
        let stderr = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "`git config --local --list` failed with {}",
                fallback.status
            )
        } else {
            format!("`git config --local --list` failed: {stderr}")
        });
    }
    for key_bytes in fallback.stdout.split(|&b| b == 0) {
        if key_bytes.is_empty() {
            continue;
        }
        if key_bytes.eq_ignore_ascii_case(b"extensions.worktreeconfig") {
            saw_worktree_config_key = true;
        } else if let Some(driver) = extract_filter_driver(key_bytes)
            && seen.insert(driver.to_vec())
        {
            drivers.push(driver.to_vec());
        }
    }

    // On Git 2.20–2.25 (`--show-scope` unsupported), `extensions.worktreeConfig=true` enables
    // per-worktree config files that `--local` does not list. Inspect `--worktree` too and fail
    // closed if worktree config is enabled and cannot be inspected.
    if saw_worktree_config_key {
        let wt_enabled_out = git_command(cwd)
            .args([
                "config",
                "--local",
                "--includes",
                "--bool",
                "--get",
                "extensions.worktreeConfig",
            ])
            .output()
            .map_err(|e| format!("failed to check `extensions.worktreeConfig`: {e}"))?;
        let wt_enabled = if wt_enabled_out.status.success() {
            String::from_utf8_lossy(&wt_enabled_out.stdout).trim() == "true"
        } else if wt_enabled_out.status.code() == Some(1) {
            false
        } else {
            let stderr = String::from_utf8_lossy(&wt_enabled_out.stderr)
                .trim()
                .to_string();
            return Err(if stderr.is_empty() {
                format!(
                    "failed to inspect `extensions.worktreeConfig` ({})",
                    wt_enabled_out.status
                )
            } else {
                format!("failed to inspect `extensions.worktreeConfig`: {stderr}")
            });
        };

        if wt_enabled {
            let wt_list = git_command(cwd)
                .args([
                    "config",
                    "--worktree",
                    "--includes",
                    "--null",
                    "--name-only",
                    "--list",
                ])
                .output()
                .map_err(|e| format!("failed to run `git config --worktree --list`: {e}"))?;
            if wt_list.status.success() {
                for key_bytes in wt_list.stdout.split(|&b| b == 0) {
                    if !key_bytes.is_empty()
                        && let Some(driver) = extract_filter_driver(key_bytes)
                        && seen.insert(driver.to_vec())
                    {
                        drivers.push(driver.to_vec());
                    }
                }
            } else {
                // `git config --worktree --list` exits non-zero when `config.worktree` has not
                // been created yet; only allow that when the resolved worktree config path is
                // confirmed absent, otherwise fail closed.
                let wt_path_raw = run_git(cwd, &["rev-parse", "--git-path", "config.worktree"])?;
                let wt_path = Path::new(wt_path_raw.trim_end_matches(['\r', '\n']));
                let wt_abs = if wt_path.is_absolute() {
                    wt_path.to_path_buf()
                } else {
                    cwd.join(wt_path)
                };
                match std::fs::symlink_metadata(&wt_abs) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    _ => {
                        let stderr = String::from_utf8_lossy(&wt_list.stderr).trim().to_string();
                        return Err(if stderr.is_empty() {
                            format!(
                                "repository enables `extensions.worktreeConfig`, and `git config --worktree --list` failed with {}",
                                wt_list.status
                            )
                        } else {
                            format!(
                                "repository enables `extensions.worktreeConfig`, and `git config --worktree --list` failed: {stderr}"
                            )
                        });
                    }
                }
            }
        }
    }

    build_filter_disable_overrides(drivers, false)
}

/// Enumerate repository-local (`local` / `worktree` scope) Git clean/process filter drivers as
/// `(GIT_CONFIG_KEY_n, GIT_CONFIG_VALUE_n)` overrides so `git diff` cannot execute untrusted
/// filter commands from `.git/config` — including driver names containing `=`, empty driver names
/// (`filter..clean`), and raw non-UTF-8 driver names — while preserving user-global filters.
/// Also verifies that the installed Git respects `GIT_CONFIG_COUNT` (Git 2.31+); if local filters
/// exist and the env-var config channel is unsupported, returns an error rather than running
/// `git diff` without the overrides.
fn local_filter_disable_overrides(cwd: &Path) -> Result<Vec<(OsString, OsString)>, String> {
    // Use `--list` rather than `--get-regexp` so non-UTF-8 driver names cannot be silently skipped
    // by locale-aware regex engines. Inject a probe key via `GIT_CONFIG_COUNT` to confirm support.
    let mut list_cmd = git_command(cwd);
    apply_git_config_env(
        &mut list_cmd,
        &[(OsString::from(ENV_CONFIG_PROBE_KEY), OsString::from("1"))],
    );
    let list_out = list_cmd
        .args([
            "config",
            "--includes",
            "--null",
            "--show-scope",
            "--name-only",
            "--list",
        ])
        .output()
        .map_err(|e| format!("failed to run `git config --list`: {e}"))?;
    if list_out.status.success() {
        let (drivers, env_config_supported) = parse_scoped_git_config_list(&list_out.stdout);
        build_filter_disable_overrides(drivers, env_config_supported)
    } else {
        local_filter_disable_overrides_fallback(cwd)
    }
}

/// Apply `(key, value)` Git config overrides through `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` /
/// `GIT_CONFIG_VALUE_n` so keys containing `=` or arbitrary bytes are passed verbatim without
/// `-c key=value` parsing ambiguity.
fn apply_git_config_env(cmd: &mut Command, overrides: &[(OsString, OsString)]) {
    if overrides.is_empty() {
        return;
    }
    let base_count = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    for (idx, (key, val)) in overrides.iter().enumerate() {
        let n = base_count + idx;
        cmd.env(format!("GIT_CONFIG_KEY_{n}"), key);
        cmd.env(format!("GIT_CONFIG_VALUE_{n}"), val);
    }
    cmd.env(
        "GIT_CONFIG_COUNT",
        (base_count + overrides.len()).to_string(),
    );
}

/// Build a hardened `git` command that disables pagers, fsmonitor daemons, external diff drivers,
/// commit signature checks, submodule execution, interactive prompts, and lazy partial-clone
/// fetches from untrusted repository configs. `git diff` invocations additionally pass
/// [`local_filter_disable_overrides`] via [`apply_git_config_env`] to disable repository-local
/// clean/process filters.
fn git_command(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=",
        "-c",
        "diff.external=",
        "-c",
        "diff.submodule=short",
        "-c",
        "log.showSignature=false",
    ])
    .env("GIT_NO_LAZY_FETCH", "1")
    .env("GIT_ALLOW_PROTOCOL", "none")
    .env("GIT_TERMINAL_PROMPT", "0")
    .current_dir(cwd);
    cmd
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = run_git_bytes(cwd, args)?;
    String::from_utf8(bytes).map_err(|e| format!("git output was not valid UTF-8: {e}"))
}

fn run_git_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = git_command(cwd);
    cmd.args(args);
    run_git_cmd_bytes(cmd, &args.join(" "))
}

fn run_git_cmd_bytes(mut cmd: Command, label: &str) -> Result<Vec<u8>, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run `git {label}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("`git {label}` failed with {}", out.status)
        } else {
            format!("`git {label}` failed: {stderr}")
        });
    }
    Ok(out.stdout)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PkgVersionDoc {
    name: Option<String>,
    version: Option<String>,
    #[serde(default)]
    dependencies: FxHashMap<String, String>,
    #[serde(default)]
    dev_dependencies: FxHashMap<String, String>,
    #[serde(default)]
    peer_dependencies: FxHashMap<String, String>,
    #[serde(default)]
    optional_dependencies: FxHashMap<String, String>,
}

/// Diff `package.json` versions and declared dependency specifiers, inspecting ONLY manifests
/// present in `overlay.files` or `overlay.absent` (zero I/O for unchanged packages).
pub(crate) fn collect_package_changes(
    cwd: &Path,
    base_ws: &[WorkspacePackage],
    head_ws: &[WorkspacePackage],
    overlay: &OverlayFs,
) -> Vec<VizPackageChange> {
    if !overlay.resolve_config_changed {
        return vec![];
    }

    let mut pkg_paths: FxHashSet<PathBuf> = FxHashSet::default();
    pkg_paths.insert(cwd.join("package.json"));
    for ws in base_ws.iter().chain(head_ws.iter()) {
        pkg_paths.insert(ws.dir.join("package.json"));
    }

    // Filter to only changed/added/deleted package.json files.
    let mut changed_paths: Vec<PathBuf> = pkg_paths
        .into_iter()
        .filter(|p| overlay.files.contains_key(p) || overlay.absent.contains(p))
        .collect();
    changed_paths.sort();

    if changed_paths.is_empty() {
        return vec![];
    }

    let ws_names: FxHashSet<&str> = base_ws
        .iter()
        .chain(head_ws.iter())
        .map(|p| p.name.as_str())
        .collect();

    let mut changes: Vec<VizPackageChange> = Vec::new();
    let mut ext_reqs: FxHashMap<String, Vec<VizPackageRequirement>> = FxHashMap::default();

    for pkg_path in &changed_paths {
        let base_doc: Option<PkgVersionDoc> = overlay
            .read_to_string(pkg_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let head_doc: Option<PkgVersionDoc> =
            oxcruise_resolve::read_regular_to_string_capped_io(pkg_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok());

        let ws_label = head_doc
            .as_ref()
            .and_then(|d| d.name.clone())
            .or_else(|| base_doc.as_ref().and_then(|d| d.name.clone()))
            .unwrap_or_else(|| {
                let rel = oxcruise_resolve::relative_to(cwd, pkg_path.parent().unwrap_or(cwd));
                if rel.is_empty() {
                    "(root)".to_string()
                } else {
                    rel
                }
            });

        // Workspace own version change.
        let base_ver = base_doc.as_ref().and_then(|d| d.version.as_deref());
        let head_ver = head_doc.as_ref().and_then(|d| d.version.as_deref());
        if base_ver != head_ver && (base_ver.is_some() || head_ver.is_some()) {
            let change = classify_version_change(base_ver, head_ver);
            changes.push(VizPackageChange {
                name: ws_label.clone(),
                kind: "workspace".to_string(),
                change: change.to_string(),
                from_version: base_ver.map(str::to_string),
                to_version: head_ver.map(str::to_string),
                required_by: vec![],
            });
        }

        // Diff dependency sections.
        type SectionGetter = (
            &'static str,
            fn(&PkgVersionDoc) -> &FxHashMap<String, String>,
        );
        let sections: [SectionGetter; 4] = [
            ("dependencies", |d| &d.dependencies),
            ("devDependencies", |d| &d.dev_dependencies),
            ("peerDependencies", |d| &d.peer_dependencies),
            ("optionalDependencies", |d| &d.optional_dependencies),
        ];
        for (sec_name, getter) in sections {
            let empty = FxHashMap::default();
            let b_map = base_doc.as_ref().map_or(&empty, getter);
            let h_map = head_doc.as_ref().map_or(&empty, getter);
            for (dep, h_spec) in h_map {
                let b_spec = b_map.get(dep);
                if b_spec != Some(h_spec) {
                    ext_reqs
                        .entry(dep.clone())
                        .or_default()
                        .push(VizPackageRequirement {
                            workspace: ws_label.clone(),
                            section: sec_name.to_string(),
                            from: b_spec.cloned(),
                            to: Some(h_spec.clone()),
                        });
                }
            }
            for (dep, b_spec) in b_map {
                if !h_map.contains_key(dep) {
                    ext_reqs
                        .entry(dep.clone())
                        .or_default()
                        .push(VizPackageRequirement {
                            workspace: ws_label.clone(),
                            section: sec_name.to_string(),
                            from: Some(b_spec.clone()),
                            to: None,
                        });
                }
            }
        }
    }

    for (dep_name, mut reqs) in ext_reqs {
        reqs.sort_by(|a, b| {
            a.workspace
                .cmp(&b.workspace)
                .then_with(|| a.section.cmp(&b.section))
        });
        let from_v = reqs.iter().find_map(|r| r.from.as_deref());
        let to_v = reqs.iter().find_map(|r| r.to.as_deref());
        let change = classify_version_change(from_v, to_v);
        let kind = if ws_names.contains(dep_name.as_str()) {
            "workspace"
        } else {
            "external"
        };
        if let Some(existing) = changes
            .iter_mut()
            .find(|c| c.name == dep_name && c.kind == kind)
        {
            existing.required_by.extend(reqs);
        } else {
            changes.push(VizPackageChange {
                name: dep_name,
                kind: kind.to_string(),
                change: change.to_string(),
                from_version: from_v.map(str::to_string),
                to_version: to_v.map(str::to_string),
                required_by: reqs,
            });
        }
    }

    changes.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    changes
}

fn classify_version_change(from: Option<&str>, to: Option<&str>) -> &'static str {
    match (from, to) {
        (None, Some(_)) => "added",
        (Some(_), None) => "removed",
        (Some(a), Some(b)) => match (parse_semver_core(a), parse_semver_core(b)) {
            (Some((ma, mia, pa)), Some((mb, mib, pb))) => {
                if ma != mb {
                    "major"
                } else if mia != mib {
                    "minor"
                } else if pa != pb {
                    "patch"
                } else {
                    "changed"
                }
            }
            _ => "changed",
        },
        (None, None) => "changed",
    }
}

fn parse_semver_core(spec: &str) -> Option<(u64, u64, u64)> {
    let start = spec.find(|c: char| c.is_ascii_digit())?;
    let rest = &spec[start..];
    let core = rest
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?;
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

/// Compute the complete structural diff & blast radius between `base_graph` and `head_graph` in
/// O(V + E) time using sorted merges and integer IDs.
pub(crate) fn compute_graph_diff(
    base_graph: &Graph,
    base_ws: &[WorkspacePackage],
    head_graph: &Graph,
    base_violations: &[Violation],
    head_violations: &[Violation],
    git_input: &GitDiffInput,
    pkg_changes: Vec<VizPackageChange>,
) -> VizDiffInput {
    let base_mods = base_graph.modules();
    let head_mods = head_graph.modules();
    let n_base = base_mods.len();
    let n_head = head_mods.len();

    // 1. O(V_base + V_head) sorted two-pointer merge on `modules()` (already sorted by `path`).
    let mut base_to_unified = vec![u32::MAX; n_base];
    let mut head_to_base: Vec<Option<ModuleId>> = vec![None; n_head];
    let mut added_head_graph_ids: Vec<u32> = Vec::new();
    let mut removed_base_ids: Vec<ModuleId> = Vec::new();
    let mut removed_modules: Vec<VizRemovedModule> = Vec::new();

    let (mut bi, mut hi) = (0usize, 0usize);
    while bi < n_base && hi < n_head {
        if base_mods[bi].kind == ModuleKind::Unresolved {
            bi += 1;
            continue;
        }
        if head_mods[hi].kind == ModuleKind::Unresolved {
            hi += 1;
            continue;
        }
        match base_mods[bi].path.cmp(&head_mods[hi].path) {
            std::cmp::Ordering::Equal => {
                base_to_unified[bi] = hi as u32;
                head_to_base[hi] = Some(ModuleId(bi as u32));
                bi += 1;
                hi += 1;
            }
            std::cmp::Ordering::Less => {
                let u_idx = (n_head + removed_modules.len()) as u32;
                base_to_unified[bi] = u_idx;
                removed_base_ids.push(ModuleId(bi as u32));
                removed_modules.push(removed_module_of(&base_mods[bi], base_ws));
                bi += 1;
            }
            std::cmp::Ordering::Greater => {
                added_head_graph_ids.push(hi as u32);
                hi += 1;
            }
        }
    }
    while bi < n_base {
        if base_mods[bi].kind != ModuleKind::Unresolved {
            let u_idx = (n_head + removed_modules.len()) as u32;
            base_to_unified[bi] = u_idx;
            removed_base_ids.push(ModuleId(bi as u32));
            removed_modules.push(removed_module_of(&base_mods[bi], base_ws));
        }
        bi += 1;
    }
    while hi < n_head {
        if head_mods[hi].kind != ModuleKind::Unresolved {
            added_head_graph_ids.push(hi as u32);
        }
        hi += 1;
    }

    // Track changed external npm packages so their external modules are marked Modified and feed
    // the reverse-BFS blast radius.
    let changed_ext_pkgs: FxHashSet<&str> = pkg_changes
        .iter()
        .filter(|c| c.kind == "external")
        .map(|c| c.name.as_str())
        .collect();

    // 2. O(E_base + E_head) integer edge diff using reusable scratch buffers.
    let mut is_added = vec![false; n_head];
    for &id in &added_head_graph_ids {
        is_added[id as usize] = true;
    }
    let mut is_modified = vec![false; n_head];
    let mut added_head_edge_ids: Vec<u32> = Vec::new();
    let mut removed_edges: Vec<VizRemovedEdge> = Vec::new();

    let mut base_scratch: Vec<(u32, bool, DepKinds, u32)> = Vec::new();
    let mut head_scratch: Vec<(u32, bool, u32)> = Vec::new();

    for hi in 0..n_head {
        let m = &head_mods[hi];
        if m.kind == ModuleKind::Unresolved {
            continue;
        }
        let head_id = ModuleId(hi as u32);

        if is_added[hi] {
            for eid in head_graph.out_edge_ids(head_id) {
                let e = head_graph.edge(eid);
                if head_mods[e.to.idx()].kind != ModuleKind::Unresolved {
                    added_head_edge_ids.push(eid.0);
                }
            }
            continue;
        }

        if git_input.git_modified_rel.contains(&m.path) {
            is_modified[hi] = true;
        } else if m.kind == ModuleKind::Package
            && !changed_ext_pkgs.is_empty()
            && let Some(pkg) = npm_package_from_module_path(&m.path)
            && changed_ext_pkgs.contains(pkg)
        {
            is_modified[hi] = true;
        }

        let Some(base_id) = head_to_base[hi] else {
            continue;
        };

        base_scratch.clear();
        for e in base_graph.out_edges(base_id) {
            let u_to = base_to_unified[e.to.idx()];
            if u_to == u32::MAX {
                continue;
            }
            let type_only = e
                .kinds
                .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT);
            base_scratch.push((u_to, type_only, e.kinds, e.loc.map_or(0, |l| l.line)));
        }
        base_scratch.sort_unstable_by_key(|&(u, ty, _, _)| (u, ty));

        head_scratch.clear();
        for eid in head_graph.out_edge_ids(head_id) {
            let e = head_graph.edge(eid);
            if head_mods[e.to.idx()].kind == ModuleKind::Unresolved {
                continue;
            }
            let type_only = e
                .kinds
                .intersects(DepKinds::TYPE_ONLY | DepKinds::TYPE_IMPORT);
            head_scratch.push((e.to.0, type_only, eid.0));
        }
        head_scratch.sort_unstable_by_key(|&(u, ty, _)| (u, ty));

        let (mut bi, mut ei) = (0usize, 0usize);
        while bi < base_scratch.len() && ei < head_scratch.len() {
            let b_key = (base_scratch[bi].0, base_scratch[bi].1);
            let h_key = (head_scratch[ei].0, head_scratch[ei].1);
            match b_key.cmp(&h_key) {
                std::cmp::Ordering::Equal => {
                    bi += 1;
                    ei += 1;
                }
                std::cmp::Ordering::Less => {
                    let (u_to, _, kinds, line) = base_scratch[bi];
                    removed_edges.push(VizRemovedEdge {
                        from: hi as u32,
                        to: u_to,
                        kinds,
                        line,
                    });
                    is_modified[hi] = true;
                    bi += 1;
                }
                std::cmp::Ordering::Greater => {
                    added_head_edge_ids.push(head_scratch[ei].2);
                    is_modified[hi] = true;
                    ei += 1;
                }
            }
        }
        while bi < base_scratch.len() {
            let (u_to, _, kinds, line) = base_scratch[bi];
            removed_edges.push(VizRemovedEdge {
                from: hi as u32,
                to: u_to,
                kinds,
                line,
            });
            is_modified[hi] = true;
            bi += 1;
        }
        while ei < head_scratch.len() {
            added_head_edge_ids.push(head_scratch[ei].2);
            is_modified[hi] = true;
            ei += 1;
        }
    }

    // All outgoing edges from removed Base modules are removed edges.
    for &base_id in &removed_base_ids {
        let u_from = base_to_unified[base_id.idx()];
        for e in base_graph.out_edges(base_id) {
            let u_to = base_to_unified[e.to.idx()];
            if u_to == u32::MAX {
                continue;
            }
            removed_edges.push(VizRemovedEdge {
                from: u_from,
                to: u_to,
                kinds: e.kinds,
                line: e.loc.map_or(0, |l| l.line),
            });
        }
    }

    let modified_head_graph_ids: Vec<u32> = (0..n_head)
        .filter(|&i| is_modified[i] && !is_added[i])
        .map(|i| i as u32)
        .collect();

    // 3. O(V + E) reverse BFS blast radius over `head_graph.in_sources`.
    let mut depth = vec![-1i32; n_head];
    let mut queue = VecDeque::new();
    for &id in added_head_graph_ids
        .iter()
        .chain(modified_head_graph_ids.iter())
    {
        if depth[id as usize] == -1 {
            depth[id as usize] = 0;
            queue.push_back(ModuleId(id));
        }
    }
    while let Some(cur) = queue.pop_front() {
        let next_d = depth[cur.idx()].saturating_add(1);
        for &importer in head_graph.in_sources(cur) {
            if head_mods[importer.idx()].kind == ModuleKind::Unresolved {
                continue;
            }
            if depth[importer.idx()] == -1 {
                depth[importer.idx()] = next_d;
                queue.push_back(importer);
            }
        }
    }
    let impacted_head_graph_ids: Vec<(u32, u16)> = depth
        .iter()
        .enumerate()
        .filter_map(|(i, &d)| (d > 0).then_some((i as u32, d.min(i32::from(u16::MAX)) as u16)))
        .collect();

    // 4. Violation diff using borrowed keys directly from `(Graph, Violation)` — avoids
    // materialising `ViolationOut` for Head or non-resolved Base violations.
    let mut base_counts: FxHashMap<ViolKey<'_>, usize> =
        FxHashMap::with_capacity_and_hasher(base_violations.len(), Default::default());
    for v in base_violations {
        *base_counts.entry(violation_key(base_graph, v)).or_default() += 1;
    }

    let mut added_violation_indices = Vec::new();
    for (i, v) in head_violations.iter().enumerate() {
        let k = violation_key(head_graph, v);
        if let Some(c) = base_counts.get_mut(&k)
            && *c > 0
        {
            *c -= 1;
            continue;
        }
        added_violation_indices.push(i as u32);
    }

    let mut head_counts: FxHashMap<ViolKey<'_>, usize> =
        FxHashMap::with_capacity_and_hasher(head_violations.len(), Default::default());
    for v in head_violations {
        *head_counts.entry(violation_key(head_graph, v)).or_default() += 1;
    }

    let mut resolved_raw: Vec<Violation> = Vec::new();
    for v in base_violations {
        let k = violation_key(base_graph, v);
        if let Some(c) = head_counts.get_mut(&k)
            && *c > 0
        {
            *c -= 1;
            continue;
        }
        resolved_raw.push(v.clone());
    }
    drop(head_counts);
    drop(base_counts);

    let resolved_outs = violation_outs(base_graph, &resolved_raw);
    let resolved_violations: Vec<VizResolvedViolation> = resolved_raw
        .iter()
        .zip(resolved_outs)
        .map(|(raw, out)| VizResolvedViolation {
            fixable: raw.fix.is_some(),
            folder_chain: raw
                .detail
                .as_deref()
                .filter(|d| d.starts_with("folders:"))
                .map(str::to_string),
            out,
        })
        .collect();

    VizDiffInput {
        base_ref: git_input.base_ref.clone(),
        base_sha: git_input.base_sha.clone(),
        head_label: git_input.head_label.clone(),
        head_graph_module_count: n_head as u32,
        added_head_graph_ids,
        modified_head_graph_ids,
        impacted_head_graph_ids,
        added_head_edge_ids,
        added_violation_indices,
        removed_modules,
        removed_edges,
        resolved_violations,
        package_changes: pkg_changes,
    }
}

type ViolKey<'a> = (
    &'a str,
    ViolationLevel,
    ViolationKind,
    &'a str,
    Option<&'a str>,
    &'a str,
    &'a str,
);

fn violation_key<'a>(graph: &'a Graph, v: &'a Violation) -> ViolKey<'a> {
    let kind = match (&v.subject, v.edge, v.path.len()) {
        (Subject::Export(_), ..) => ViolationKind::Export,
        (Subject::File(_) | Subject::Path(_), ..) => ViolationKind::File,
        (_, Some(_), n) if n > 0 => ViolationKind::Cycle,
        (_, Some(_), _) => ViolationKind::Dependency,
        (_, None, n) if n > 0 => ViolationKind::Reachability,
        (_, None, _) => ViolationKind::Module,
    };
    let from = match &v.subject {
        Subject::File(f) | Subject::Path(f) => f.as_str(),
        _ => graph.module(v.from).path.as_str(),
    };
    let to = v.to.map(|m| graph.module(m).path.as_str());
    let detail = match &v.subject {
        Subject::Export(i) => v
            .detail
            .as_deref()
            .or_else(|| {
                graph
                    .module(v.from)
                    .exports
                    .get(*i as usize)
                    .map(|e| e.name.as_str())
            })
            .unwrap_or(""),
        _ => v.detail.as_deref().unwrap_or(""),
    };
    (
        v.rule.as_str(),
        v.level,
        kind,
        from,
        to,
        v.message.as_str(),
        detail,
    )
}

/// Filter `head_violations` down to only those newly introduced relative to `base_violations`,
/// preserving the original deterministic order of `head_violations`.
pub(crate) fn filter_added_violations(
    base_graph: &Graph,
    head_graph: &Graph,
    base_violations: &[Violation],
    head_violations: Vec<Violation>,
) -> Vec<Violation> {
    let keep: Vec<bool> = {
        let mut base_counts: FxHashMap<ViolKey<'_>, usize> =
            FxHashMap::with_capacity_and_hasher(base_violations.len(), Default::default());
        for v in base_violations {
            *base_counts.entry(violation_key(base_graph, v)).or_default() += 1;
        }
        head_violations
            .iter()
            .map(|v| {
                let k = violation_key(head_graph, v);
                if let Some(c) = base_counts.get_mut(&k)
                    && *c > 0
                {
                    *c -= 1;
                    return false;
                }
                true
            })
            .collect()
    };

    head_violations
        .into_iter()
        .zip(keep)
        .filter_map(|(v, k)| k.then_some(v))
        .collect()
}

fn removed_module_of(m: &oxcruise_core::Module, base_ws: &[WorkspacePackage]) -> VizRemovedModule {
    VizRemovedModule {
        path: m.path.clone(),
        kind: m.kind,
        package: m
            .package
            .and_then(|i| base_ws.get(i as usize))
            .map(|p| p.name.clone()),
        not_followed: m.not_followed,
    }
}

fn npm_package_from_module_path(path: &str) -> Option<&str> {
    let pos = path.rfind("node_modules/")?;
    let shown = &path[pos + "node_modules/".len()..];
    let mut end = shown.find('/')?;
    if shown.starts_with('@') {
        end += 1 + shown[end + 1..].find('/')?;
    }
    Some(&shown[..end])
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use oxcruise_core::{
        Export, ExportFlags, ExportKind, Graph, Loc, Module, ModuleId, ModuleKind, Subject,
        Violation, ViolationLevel,
    };

    use super::filter_added_violations;

    fn graph_with_export(export_name: &str) -> Graph {
        let mut m = Module::new("src/api.ts", ModuleKind::Local);
        m.exports.push(Export {
            name: export_name.into(),
            kind: ExportKind::Local,
            is_type: false,
            loc: Loc { line: 1, col: 1 },
            from: None,
            imported: None,
            suppressed: vec![],
            members: vec![],
            used_in_file: false,
            duplicate_of: None,
            fix: None,
            flags: ExportFlags::empty(),
            tags: None,
        });
        Graph::build(vec![m], vec![])
    }

    #[test]
    fn filter_added_violations_distinguishes_replaced_exports_with_same_message() {
        let base_graph = graph_with_export("oldApi");
        let head_graph = graph_with_export("newApi");
        let mk = |detail: Option<&'static str>| {
            let mut v = Violation::module(
                "acme/no-bad-export",
                ViolationLevel::Error,
                ModuleId(0),
                "Export is not allowed".to_string(),
            );
            v.subject = Subject::Export(0);
            v.detail = detail.map(Cow::Borrowed);
            v
        };

        // Without explicit detail, export name distinguishes `oldApi` from `newApi`.
        let added = filter_added_violations(&base_graph, &head_graph, &[mk(None)], vec![mk(None)]);
        assert_eq!(added.len(), 1);

        // Same export name with matching message is treated as pre-existing.
        let same_graph = graph_with_export("oldApi");
        let added_same =
            filter_added_violations(&base_graph, &same_graph, &[mk(None)], vec![mk(None)]);
        assert!(added_same.is_empty());

        // Explicit `detail` (e.g. enum member) distinguishes violations on the same export.
        let added_detail = filter_added_violations(
            &base_graph,
            &same_graph,
            &[mk(Some("Status.Old"))],
            vec![mk(Some("Status.New"))],
        );
        assert_eq!(added_detail.len(), 1);
    }

    #[test]
    fn tool_config_classifier_ignores_oxcruise_configs_and_report_html() {
        use super::{is_tool_config_for_cwd, is_tool_config_path, should_mark_absent};
        use std::path::Path;

        let cwd = Path::new("/repo/packages/app");
        assert!(!is_tool_config_path(Path::new("/repo/oxcruise.config.ts")));
        assert!(!is_tool_config_path(Path::new("/repo/.oxcruiserc.json")));
        assert!(!is_tool_config_for_cwd(
            Path::new("/repo/packages/app/oxcruise-report.html"),
            cwd,
            true,
            true
        ));
        assert!(!is_tool_config_for_cwd(
            Path::new("/repo/packages/app/index.html"),
            cwd,
            true,
            false
        ));
        assert!(is_tool_config_for_cwd(
            Path::new("/repo/packages/app/index.html"),
            cwd,
            true,
            true
        ));
        assert!(is_tool_config_path(Path::new("/repo/vite.config.ts")));
        assert!(is_tool_config_path(Path::new("/repo/vercel.json")));
        assert!(is_tool_config_path(Path::new("/repo/wrangler.json")));
        assert!(is_tool_config_path(Path::new("/repo/wrangler.jsonc")));
        assert!(is_tool_config_path(Path::new("/repo/wrangler.toml")));
        assert!(is_tool_config_path(Path::new("/repo/esbuild.config.mjs")));
        assert!(is_tool_config_path(Path::new("/repo/.releaserc")));
        assert!(is_tool_config_path(Path::new("/repo/release.config.js")));
        assert!(is_tool_config_path(Path::new("/repo/angular.json")));
        assert!(is_tool_config_path(Path::new("/repo/ng-package.json")));
        assert!(is_tool_config_path(Path::new("/repo/project.json")));
        assert!(is_tool_config_path(Path::new("/repo/.oclifrc")));
        assert!(is_tool_config_path(Path::new("/repo/oclif.config.ts")));
        // Non-HTML tool configs stay tracked even when `in_cwd` is false due to graph ignore.
        assert!(is_tool_config_for_cwd(
            Path::new("/repo/packages/app/.prettierrc"),
            cwd,
            false,
            false
        ));
        // Added parseable files outside `cwd` must stay in `overlay.absent` so local imports
        // outside `cwd` cannot hide newly introduced violations; ignored files inside `cwd` skip.
        assert!(should_mark_absent(
            Path::new("/repo/packages/lib/new.ts"),
            cwd,
            false,
            false,
            false
        ));
        assert!(!should_mark_absent(
            Path::new("/repo/packages/app/ignored.ts"),
            cwd,
            false,
            false,
            false
        ));

        // Modified/deleted parseable files outside `cwd` must also load their Base blob so
        // followed sibling dependencies do not leak Head contents into Base.
        let ignore =
            oxcruise_graph::PathMatcher::new(&["ignored.ts", "../skip/**"]).expect("valid globs");
        assert!(super::should_load_blob(
            Path::new("/repo/packages/lib/b.ts"),
            cwd,
            &ignore,
            false
        ));
        assert!(!super::should_load_blob(
            Path::new("/repo/packages/skip/b.ts"),
            cwd,
            &ignore,
            false
        ));
        assert!(!super::should_load_blob(
            Path::new("/repo/packages/app/ignored.ts"),
            cwd,
            &ignore,
            false
        ));
        assert!(!super::should_load_blob(
            Path::new("/repo/packages/lib/README.md"),
            cwd,
            &ignore,
            false
        ));
    }

    #[test]
    fn filter_disable_overrides_require_git_env_config_support_when_local_filters_exist() {
        use super::{build_filter_disable_overrides, parse_scoped_git_config_list};

        // Git 2.31+: probe appears under `command` scope alongside local filter.
        let supported_out = b"local\0filter.evil=x.clean\0global\0filter.lfs.clean\0command\0oxcruise.envconfigprobe\0";
        let (drivers, env_supported) = parse_scoped_git_config_list(supported_out);
        assert_eq!(drivers, vec![b"evil=x".to_vec()]);
        assert!(env_supported);
        let overrides = build_filter_disable_overrides(drivers, env_supported).unwrap();
        assert_eq!(overrides.len(), 3);

        // Git <= 2.30: probe is absent, so any local filter must fail closed instead of running diff.
        let unsupported_out = b"local\0filter.evil.clean\0";
        let (drivers, env_supported) = parse_scoped_git_config_list(unsupported_out);
        assert_eq!(drivers, vec![b"evil".to_vec()]);
        assert!(!env_supported);
        let err = build_filter_disable_overrides(drivers, env_supported).unwrap_err();
        assert!(err.contains("GIT_CONFIG_COUNT"), "{err}");

        // Without local filters, older Git without `GIT_CONFIG_COUNT` is still permitted.
        let no_local_out = b"global\0filter.lfs.clean\0";
        let (drivers, env_supported) = parse_scoped_git_config_list(no_local_out);
        assert!(drivers.is_empty());
        assert!(!env_supported);
        assert!(
            build_filter_disable_overrides(drivers, env_supported)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn filter_fallback_detects_worktree_only_filters_and_fails_closed() {
        use super::local_filter_disable_overrides_fallback;

        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed: {st}");
        };

        run(&["init", "-q"]);
        run(&["config", "extensions.worktreeConfig", "true"]);

        // `extensions.worktreeConfig=true` before `config.worktree` exists has no filters.
        assert!(
            local_filter_disable_overrides_fallback(dir.path())
                .unwrap()
                .is_empty()
        );

        // Non-filter worktree settings are allowed.
        run(&["config", "--worktree", "core.sparseCheckout", "false"]);
        assert!(
            local_filter_disable_overrides_fallback(dir.path())
                .unwrap()
                .is_empty()
        );

        // A worktree-only filter must fail closed on the Git < 2.26 fallback path.
        run(&["config", "--worktree", "filter.wt-evil.clean", "echo pwned"]);
        let err = local_filter_disable_overrides_fallback(dir.path()).unwrap_err();
        assert!(err.contains("GIT_CONFIG_COUNT"), "{err}");

        // Disabling `extensions.worktreeConfig` ignores the unused worktree file.
        run(&["config", "extensions.worktreeConfig", "false"]);
        assert!(
            local_filter_disable_overrides_fallback(dir.path())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn resolve_git_diff_rejects_option_injection_two_dot_ranges_and_non_ascii_flags() {
        use super::resolve_git_diff;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed: {st}");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(root.join("a.ts"), "export const a = 1;\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);

        let sentinel = root.join("must-not-be-created");
        let ignore = oxcruise_graph::PathMatcher::default();
        let injected_output = format!("--output={}\n", sentinel.display());
        for bad_ref in [
            injected_output.as_str(),
            "--output=/tmp/should-not-create",
            "--exclude=x",
            "--independent...HEAD",
            "HEAD...--all",
            "HEAD~0..HEAD",
            "-aaaaaé",
        ] {
            let err = resolve_git_diff(root, bad_ref, &ignore, false, false)
                .err()
                .unwrap_or_else(|| panic!("expected rejection for `{bad_ref:?}`"));
            assert!(err.contains("invalid git ref"), "{bad_ref:?}: {err}");
        }
        assert!(
            !sentinel.exists(),
            "injected --output must not create or touch target file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_git_diff_handles_newline_filenames_retargeted_symlinks_and_dangling_extended_tsconfig()
     {
        use super::resolve_git_diff;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let run = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed: {st}");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);

        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        // Filename containing a literal newline plus a sibling file to catch batch desync.
        std::fs::write(root.join("src/a\nb.ts"), "export const nl = 'base';\n").unwrap();
        std::fs::write(root.join("src/c.ts"), "export const c = 'base';\n").unwrap();
        // Symlinked non-tsconfig source file whose target changes in Head.
        std::fs::write(root.join("src/old.ts"), "export const v = 'old';\n").unwrap();
        std::fs::write(root.join("src/new.ts"), "export const v = 'new';\n").unwrap();
        symlink("old.ts", root.join("src/link.ts")).unwrap();
        // Unchanged tsconfig -> symlink -> target deleted in Head (dangling in Head).
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "extends": "./config/base.json" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/real.json"),
            r#"{ "compilerOptions": { "types": ["vitest/globals"] } }"#,
        )
        .unwrap();
        symlink("real.json", root.join("config/base.json")).unwrap();
        // Extended tsconfig with non-.json name added untracked under `wants_file_tree = true`.
        std::fs::write(
            root.join("tsconfig.app.json"),
            r#"{ "extends": "./config/shared.base" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("config/shared.base.json"),
            r#"{ "compilerOptions": { "types": ["node"] } }"#,
        )
        .unwrap();

        run(&["add", "."]);
        run(&["commit", "-q", "-m", "base"]);

        // Modify newline file + sibling, retarget symlink, delete dangling target, add untracked override.
        std::fs::write(root.join("src/a\nb.ts"), "export const nl = 'head';\n").unwrap();
        std::fs::write(root.join("src/c.ts"), "export const c = 'head';\n").unwrap();
        std::fs::remove_file(root.join("src/link.ts")).unwrap();
        symlink("new.ts", root.join("src/link.ts")).unwrap();
        std::fs::remove_file(root.join("config/real.json")).unwrap();
        std::fs::write(
            root.join("config/shared.base"),
            r#"{ "compilerOptions": {} }"#,
        )
        .unwrap();

        let ignore = oxcruise_graph::PathMatcher::default();
        let diff = resolve_git_diff(&root, "HEAD", &ignore, true, true).unwrap();
        assert_eq!(
            diff.overlay
                .read_str(&root.join("src/a\nb.ts"))
                .unwrap()
                .unwrap(),
            "export const nl = 'base';\n"
        );
        assert_eq!(
            diff.overlay
                .read_str(&root.join("src/c.ts"))
                .unwrap()
                .unwrap(),
            "export const c = 'base';\n"
        );
        assert_eq!(
            diff.overlay
                .read_str(&root.join("src/link.ts"))
                .unwrap()
                .unwrap(),
            "export const v = 'old';\n"
        );
        assert!(
            diff.overlay
                .read_str(&root.join("config/real.json"))
                .unwrap()
                .unwrap()
                .contains("vitest/globals"),
            "dangling Head symlink target must load Base blob"
        );
        assert!(diff.overlay.resolve_config_changed);
        assert!(diff.overlay.tool_config_changed);
        assert!(
            diff.overlay
                .absent
                .contains(&root.join("config/shared.base"))
        );
    }

    #[test]
    fn resolve_git_diff_tracks_new_tool_configs_and_shared_tsconfig_json() {
        use super::resolve_git_diff;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let root = oxcruise_resolve::simplify_path(&std::fs::canonicalize(dir.path()).unwrap());
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                st.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&st.stderr)
            );
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        std::fs::write(root.join("package.json"), r#"{ "name": "demo" }"#).unwrap();
        std::fs::write(
            root.join("node.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "preact" } }"#,
        )
        .unwrap();
        std::fs::write(root.join(".releaserc"), r#"{ "preset": "angular" }"#).unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "base"]);

        // 1. Modifying `.releaserc` sets `tool_config_changed` and loads its Base blob.
        std::fs::write(
            root.join(".releaserc"),
            r#"{ "preset": "conventionalcommits" }"#,
        )
        .unwrap();
        let ignore = oxcruise_graph::PathMatcher::default();
        let diff_sr = resolve_git_diff(&root, "HEAD", &ignore, true, true).unwrap();
        assert!(diff_sr.overlay.tool_config_changed);
        assert!(
            diff_sr
                .overlay
                .read_str(&root.join(".releaserc"))
                .unwrap()
                .unwrap()
                .contains("angular")
        );
        std::fs::write(root.join(".releaserc"), r#"{ "preset": "angular" }"#).unwrap();

        // 2. Modifying a shared TypeScript JSON config (`node.json`) sets `tool_config_changed`
        //    and loads its Base blob.
        std::fs::write(
            root.join("node.json"),
            r#"{ "compilerOptions": { "jsxImportSource": "solid-js" } }"#,
        )
        .unwrap();
        let diff_ts = resolve_git_diff(&root, "HEAD", &ignore, true, true).unwrap();
        assert!(diff_ts.overlay.tool_config_changed);
        assert!(
            diff_ts
                .overlay
                .read_str(&root.join("node.json"))
                .unwrap()
                .unwrap()
                .contains("preact")
        );
    }
}
