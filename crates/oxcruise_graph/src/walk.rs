use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{WalkBuilder, WalkState};
use rayon::prelude::*;

use crate::PathMatcher;
use crate::options::CruiseOptions;

/// What the walk of the entries found.
#[derive(Debug, Default, Clone)]
pub struct Expanded {
    /// Absolute, sorted, deduplicated source files: where the graph starts.
    pub sources: Vec<PathBuf>,
    /// With `CruiseOptions::file_tree`: every file the walk saw, source or not, absolute. Not
    /// sorted, and a file can be in it twice. Empty otherwise.
    pub files: Vec<PathBuf>,
    /// With `CruiseOptions::file_tree`: folders that exist but whose content is not in `files`,
    /// absolute. These are the folders next to an entry folder and above it.
    pub unlisted: Vec<PathBuf>,
    /// Whether the walk (or an ancestor up to root) saw any `tsconfig*.json` or `jsconfig*.json`.
    pub has_tsconfig: bool,
    /// Whether any entry or walked path was a symlink.
    pub has_symlinks: bool,
    /// Whether `.gitignore` or git exclude rules could have hidden files during the walk.
    pub has_gitignore: bool,
    /// Whether every walked entry directory was traversed with complete directory visibility
    /// (recording all walked dirs, pruned dirs, `node_modules` parents, `package.json` dirs,
    /// non-source files, and ignored source files) so `LocalIndex` is sound even with `.gitignore`
    /// or `ignorePatterns`.
    pub has_complete_walk: bool,
    /// Entry directories whose full source set was added to `sources`.
    pub walked_dirs: Vec<PathBuf>,
    /// Every directory actually read during `walked_dirs` traversal.
    pub walked_dirs_exact: Vec<PathBuf>,
    /// Subdirectories skipped (due to `ignorePatterns`, `.gitignore`, or `node_modules`/`.git`).
    pub pruned_dirs: Vec<PathBuf>,
    /// Directories that contain a `node_modules` child entry.
    pub nm_dirs: Vec<PathBuf>,
    /// Source files inside `walked_dirs_exact` that were excluded by `ignorePatterns` or `.gitignore`.
    pub ignored_source_files: Vec<PathBuf>,
    /// Non-source regular files seen while walking `walked_dirs` (including ignored ones when
    /// `has_complete_walk` is true).
    pub non_source_files: Vec<PathBuf>,
    /// Directories containing a `package.json` seen while walking `walked_dirs`.
    pub pkg_json_dirs: Vec<PathBuf>,
}

/// Expand `opts.entries` into source files, and with `opts.file_tree` into every file below them.
///
/// `ignore` is applied while walking, so ignored directories are never entered. There is one walk
/// per entry folder. If no entry is a folder, or an entry is a glob, the tree comes from one walk
/// of the root. Otherwise the folders above the entry folders are listed one level deep: their
/// own files are in the tree, and their other folders are `unlisted`.
pub(crate) fn expand_entries(opts: &CruiseOptions) -> Result<Expanded, String> {
    let mut out = Expanded {
        has_complete_walk: true,
        ..Expanded::default()
    };
    let mut glob_patterns = vec![];
    let mut walked_root = false;
    let mut entry_files = vec![];
    let mut entry_dirs = vec![];
    let mut source_inputs = 0usize;
    let mut errors = vec![];
    for e in &opts.entries {
        if e.starts_with('!') || e.contains(['*', '?', '[', '{']) {
            glob_patterns.push(e.clone());
            continue;
        }
        let abs = clean_join(&opts.root, e);
        if has_symlink_component(&opts.root, &abs) {
            out.has_symlinks = true;
        }
        if abs.is_file() {
            let ignored = !opts.ignore.is_empty() && {
                let rel = oxcruise_resolve::relative_to(&opts.root, &abs);
                opts.ignore.is_match(&rel)
            };
            if !ignored {
                out.sources.push(abs.clone());
                source_inputs += 1;
            }
            if opts.file_tree {
                out.files.push(abs.clone());
                entry_files.push(abs);
            }
        } else if abs.is_dir() {
            walked_root |= abs == opts.root;
            entry_dirs.push(abs.clone());
            source_inputs += 1;
            let w = walk_dir(&abs, opts);
            out.has_tsconfig |= w.saw_tsconfig;
            out.has_symlinks |= w.saw_symlink;
            out.has_gitignore |= w.saw_gitignore;
            out.has_complete_walk &= w.complete_walk;
            out.sources.extend(w.sources);
            out.files.extend(w.files);
            out.non_source_files.extend(w.non_source_files);
            out.pkg_json_dirs.extend(w.pkg_json_dirs);
            out.walked_dirs_exact.extend(w.walked_dirs_exact);
            out.pruned_dirs.extend(w.pruned_dirs);
            out.nm_dirs.extend(w.nm_dirs);
            out.ignored_source_files.extend(w.ignored_source_files);
            out.walked_dirs.push(abs);
        } else if std::fs::symlink_metadata(&abs).is_ok() {
            errors.push(format!("entry `{e}` is not a regular file or directory"));
        } else {
            errors.push(format!("entry `{e}` does not exist"));
        }
    }
    let glob_matcher = if glob_patterns.is_empty() {
        None
    } else {
        match crate::PathMatcher::new(&glob_patterns) {
            Ok(m) => Some(m),
            Err(err) => {
                errors.push(format!("invalid entry glob: {err}"));
                None
            }
        }
    };
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let whole_root = glob_matcher.is_some() || (opts.file_tree && entry_dirs.is_empty());
    if whole_root {
        let w = walk_dir(&opts.root, opts);
        out.has_tsconfig |= w.saw_tsconfig;
        out.has_symlinks |= w.saw_symlink;
        out.has_gitignore |= w.saw_gitignore;
        if let Some(matcher) = &glob_matcher {
            source_inputs += 1;
            out.sources.extend(w.sources.into_iter().filter(|p| {
                let rel = oxcruise_resolve::relative_to(&opts.root, p);
                matcher.is_match(&rel)
            }));
        }
        // an entry that is the root has walked it already
        if !walked_root {
            out.files.extend(w.files);
        }
    }
    sort_sources(&mut out.sources, &opts.root);
    if source_inputs > 1 {
        out.sources.dedup_by(|a, b| a.as_os_str() == b.as_os_str());
    }
    if !out.has_tsconfig {
        // Check root (and ancestors of entry dirs/files up to root) in case entries were a subfolder like `src`.
        out.has_tsconfig = dir_has_tsconfig(&opts.root)
            || entry_dirs.iter().any(|d| {
                d.ancestors()
                    .take_while(|a| a.starts_with(&opts.root))
                    .any(dir_has_tsconfig)
            })
            || entry_files.iter().any(|f| {
                f.ancestors()
                    .skip(1)
                    .take_while(|a| a.starts_with(&opts.root))
                    .any(dir_has_tsconfig)
            });
    }
    if opts.file_tree && !whole_root && !walked_root {
        list_above(&entry_dirs, &entry_files, opts, &mut out);
    }
    Ok(out)
}

/// Patch Head's [`Expanded`] walk result for a base-commit [`oxcruise_resolve::OverlayFs`],
/// avoiding a second filesystem traversal.
pub(crate) fn patch_expanded_for_overlay(
    head: &Expanded,
    opts: &CruiseOptions,
    overlay: &oxcruise_resolve::OverlayFs,
) -> Expanded {
    let mut sources: Vec<PathBuf> = head
        .sources
        .iter()
        .filter(|p| !overlay.absent.contains(p.as_path()))
        .cloned()
        .collect();

    let mut files = if opts.file_tree {
        head.files
            .iter()
            .filter(|p| !overlay.absent.contains(p.as_path()))
            .cloned()
            .collect()
    } else {
        vec![]
    };
    let unlisted = if opts.file_tree {
        head.unlisted
            .iter()
            .filter(|p| !overlay.absent.contains(p.as_path()))
            .cloned()
            .collect()
    } else {
        vec![]
    };

    if !overlay.deleted.is_empty() || (opts.file_tree && !overlay.deleted_paths.is_empty()) {
        let mut entry_dirs = Vec::new();
        let mut entry_files = Vec::new();
        let mut glob_patterns = Vec::new();
        for e in &opts.entries {
            if e.starts_with('!') || e.contains(['*', '?', '[', '{']) {
                glob_patterns.push(e.clone());
            } else {
                let abs = opts.root.join(e);
                if abs.is_dir() || overlay.dirs.contains(&abs) {
                    entry_dirs.push(abs);
                } else {
                    entry_files.push(abs);
                }
            }
        }
        let glob_matcher = if glob_patterns.is_empty() {
            None
        } else {
            crate::PathMatcher::new(&glob_patterns).ok()
        };

        for p in &overlay.deleted {
            if !oxcruise_extract::is_source_path(p) {
                continue;
            }
            if !p.starts_with(&opts.root) {
                continue;
            }
            let rel = oxcruise_resolve::relative_to(&opts.root, p);
            if !opts.ignore.is_empty() && opts.ignore.is_match(&rel) {
                continue;
            }
            let matches_entry = entry_dirs.iter().any(|d| p.starts_with(d))
                || entry_files.iter().any(|f| p == f)
                || glob_matcher.as_ref().is_some_and(|m| m.is_match(&rel));
            if matches_entry {
                sources.push(p.clone());
            }
        }
        sources.sort();
        sources.dedup();

        if opts.file_tree {
            let whole_root = glob_matcher.is_some() || entry_dirs.is_empty();
            for p in overlay.deleted_paths.iter().chain(overlay.deleted.iter()) {
                if !p.starts_with(&opts.root) {
                    continue;
                }
                let rel = oxcruise_resolve::relative_to(&opts.root, p);
                if !opts.ignore.is_empty() && opts.ignore.is_match(&rel) {
                    continue;
                }
                let in_scope = whole_root
                    || entry_dirs.iter().any(|d| p.starts_with(d))
                    || entry_files.iter().any(|f| p == f);
                if in_scope {
                    files.push(p.clone());
                }
            }
        }
    }

    let has_tsconfig = head.has_tsconfig
        || overlay.resolve_config_changed
        || overlay
            .files
            .keys()
            .any(|p| p.file_name().is_some_and(is_tsconfig_name));

    Expanded {
        sources,
        files,
        unlisted,
        has_tsconfig,
        has_symlinks: head.has_symlinks,
        has_gitignore: head.has_gitignore,
        has_complete_walk: false,
        walked_dirs: vec![],
        walked_dirs_exact: vec![],
        pruned_dirs: vec![],
        nm_dirs: vec![],
        ignored_source_files: vec![],
        non_source_files: vec![],
        pkg_json_dirs: vec![],
    }
}

/// The folders above the entries, one level deep: their files go to `out.files`, and their folders
/// that no entry covers to `out.unlisted`. A folder with an entry folder in it, or an entry file,
/// is listed; one below an entry folder is already walked.
fn list_above(
    entry_dirs: &[PathBuf],
    entry_files: &[PathBuf],
    opts: &CruiseOptions,
    out: &mut Expanded,
) {
    let mut above: BTreeSet<&Path> = BTreeSet::new();
    let strict = entry_dirs.iter().flat_map(|d| d.ancestors().skip(1));
    let parents = entry_files.iter().flat_map(|f| f.ancestors().skip(1));
    for a in strict.chain(parents) {
        if a.starts_with(&opts.root) && !entry_dirs.iter().any(|d| a.starts_with(d)) {
            above.insert(a);
        }
    }
    for dir in &above {
        let (files, dirs) = list_dir(dir, opts);
        out.files.extend(files);
        out.unlisted.extend(dirs.into_iter().filter(|d| {
            !above.contains(d.as_path())
                && !entry_dirs
                    .iter()
                    .any(|e| d.starts_with(e) || e.starts_with(d))
        }));
    }
}

/// The files and folders directly in `dir`, with the same filters as the walk.
fn list_dir(dir: &Path, opts: &CruiseOptions) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut files, mut dirs) = (vec![], vec![]);
    for entry in walk_builder(dir, opts).max_depth(Some(1)).build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        match entry.file_type() {
            Some(t) if t.is_file() => files.push(entry.into_path()),
            Some(t) if t.is_dir() => dirs.push(entry.into_path()),
            _ => {}
        }
    }
    (files, dirs)
}

fn clean_join(root: &Path, entry: &str) -> PathBuf {
    let joined = root.join(entry);
    if entry == "."
        || entry.starts_with("./")
        || entry.ends_with('/')
        || entry.contains("/./")
        || entry.contains("//")
    {
        joined.components().collect()
    } else {
        joined
    }
}

fn has_git_ancestor(dir: &Path) -> bool {
    dir.ancestors().any(|a| a.join(".git").exists())
}

fn has_gitignore_ancestor(dir: &Path) -> bool {
    dir.ancestors().any(|a| a.join(".gitignore").exists())
}

fn has_symlink_component(root: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|a| *a != root && a.starts_with(root))
        .any(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()))
}

fn walk_builder(dir: &Path, opts: &CruiseOptions) -> WalkBuilder {
    walk_builder_with_git(dir, opts, has_git_ancestor(dir))
}

fn default_walk_threads(explicit: Option<usize>) -> usize {
    if let Some(t) = explicit {
        return t;
    }
    #[cfg(target_os = "macos")]
    {
        std::thread::available_parallelism().map_or(4, |n| n.get().min(4))
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

fn is_path_allowed(path: &Path, is_dir: bool, root: &Path, ignore: &PathMatcher) -> bool {
    if ignore.is_empty() {
        return true;
    }
    #[cfg(unix)]
    {
        let root_bytes = root.as_os_str().as_encoded_bytes();
        let root_trimmed = if root_bytes.len() > 1 {
            root_bytes.strip_suffix(b"/").unwrap_or(root_bytes)
        } else {
            root_bytes
        };
        let path_bytes = path.as_os_str().as_encoded_bytes();
        if let Some(rest) = path_bytes.strip_prefix(root_trimmed) {
            let rel_bytes = if root_trimmed == b"/" || rest.is_empty() {
                Some(rest)
            } else {
                rest.strip_prefix(b"/")
            };
            if let Some(rel_bytes) = rel_bytes
                && !rel_bytes.starts_with(b"/")
                && rel_bytes != b"."
                && !rel_bytes.starts_with(b"./")
                && let Ok(rel) = std::str::from_utf8(rel_bytes)
            {
                return if is_dir {
                    !ignore.prunes_dir(rel)
                } else {
                    !ignore.is_match(rel)
                };
            }
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    if let Ok(stripped) = path.strip_prefix(root)
        && let Some(rel) = stripped.to_str()
    {
        return if is_dir {
            !ignore.prunes_dir(rel)
        } else {
            !ignore.is_match(rel)
        };
    }
    let rel = oxcruise_resolve::relative_to(root, path);
    if is_dir {
        !ignore.prunes_dir(&rel)
    } else {
        !ignore.is_match(&rel)
    }
}

fn sort_sources(sources: &mut [PathBuf], root: &Path) {
    #[cfg(unix)]
    {
        let prefix = root.as_os_str().as_encoded_bytes();
        let common_prefix_len = if !prefix.is_empty()
            && sources
                .iter()
                .all(|p| p.as_os_str().as_encoded_bytes().starts_with(prefix))
        {
            prefix.len()
        } else {
            0
        };
        let cmp = |a: &PathBuf, b: &PathBuf| {
            a.as_os_str().as_encoded_bytes()[common_prefix_len..]
                .cmp(&b.as_os_str().as_encoded_bytes()[common_prefix_len..])
        };
        if sources.len() >= 1024 && rayon::current_thread_index().is_some() {
            sources.par_sort_unstable_by(cmp);
        } else {
            sources.sort_unstable_by(cmp);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        if sources.len() >= 1024 && rayon::current_thread_index().is_some() {
            sources.par_sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        } else {
            sources.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        }
    }
}

fn fast_walk_threads(explicit: Option<usize>) -> usize {
    let t = default_walk_threads(explicit);
    if t == 0 {
        std::thread::available_parallelism().map_or(4, |n| n.get().min(8))
    } else {
        t
    }
}

fn walk_builder_with_git(dir: &Path, opts: &CruiseOptions, in_git: bool) -> WalkBuilder {
    let root = opts.root.clone();
    let ignore = opts.ignore.clone();
    let mut builder = WalkBuilder::new(dir);
    builder
        .standard_filters(false)
        .git_ignore(true)
        .git_exclude(in_git)
        .parents(true)
        .require_git(in_git)
        .threads(default_walk_threads(opts.threads))
        .filter_entry(move |e| {
            let name = e.file_name();
            if name == "node_modules" || name == ".git" {
                return false;
            }
            is_path_allowed(
                e.path(),
                e.file_type().is_some_and(|t| t.is_dir()),
                &root,
                &ignore,
            )
        });
    builder
}

fn is_tsconfig_name(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    s.ends_with(".json") && (s.starts_with("tsconfig") || s.starts_with("jsconfig"))
}

fn dir_has_tsconfig(dir: &Path) -> bool {
    dir.join("tsconfig.json").is_file() || dir.join("jsconfig.json").is_file()
}

#[derive(Default)]
struct WalkDirResult {
    sources: Vec<PathBuf>,
    files: Vec<PathBuf>,
    non_source_files: Vec<PathBuf>,
    pkg_json_dirs: Vec<PathBuf>,
    walked_dirs_exact: Vec<PathBuf>,
    pruned_dirs: Vec<PathBuf>,
    nm_dirs: Vec<PathBuf>,
    ignored_source_files: Vec<PathBuf>,
    saw_tsconfig: bool,
    saw_symlink: bool,
    saw_gitignore: bool,
    complete_walk: bool,
}

#[derive(Default)]
struct SharedWalkLists {
    sources: Vec<PathBuf>,
    files: Vec<PathBuf>,
    non_source_files: Vec<PathBuf>,
    pkg_json_dirs: Vec<PathBuf>,
}

/// Walk `dir` in parallel, collecting source files, optional full file list, and resolution metadata.
fn walk_dir(dir: &Path, opts: &CruiseOptions) -> WalkDirResult {
    let in_git = has_git_ancestor(dir);
    let has_gi_ancestor = has_gitignore_ancestor(dir);
    if !in_git
        && !has_gi_ancestor
        && let Some(fast) = fast_walk_dir(dir, opts)
    {
        return fast;
    }
    if let Some(fast_git) = fast_walk_dir_with_gitignore(dir, opts, in_git) {
        return fast_git;
    }
    walk_dir_ignore(dir, opts, in_git, in_git || has_gi_ancestor)
}

struct GitignoreChain {
    /// Deepest `.gitignore` first, up to shallowest `.gitignore`.
    files: Vec<Arc<Gitignore>>,
    /// `.git/info/exclude`, checked after all `.gitignore` files.
    exclude: Option<Arc<Gitignore>>,
}

impl GitignoreChain {
    #[inline]
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if self.files.is_empty() && self.exclude.is_none() {
            return false;
        }
        for gi in &self.files {
            match gi.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        if let Some(ex) = &self.exclude {
            match ex.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        false
    }

    fn with_dir_gitignore(self: &Arc<Self>, dir: &Path) -> Arc<Self> {
        let mut builder = GitignoreBuilder::new(dir);
        let _ = builder.add(dir.join(".gitignore"));
        let Ok(gi) = builder.build() else {
            return Arc::clone(self);
        };
        if gi.is_empty() {
            return Arc::clone(self);
        }
        let mut files = Vec::with_capacity(self.files.len() + 1);
        files.push(Arc::new(gi));
        files.extend(self.files.iter().cloned());
        Arc::new(Self {
            files,
            exclude: self.exclude.clone(),
        })
    }

    /// Start a fresh ignore chain at a nested repository boundary (`dir/.git` directory),
    /// dropping outer repository `.gitignore` and `.git/info/exclude` rules.
    fn for_nested_repo(dir: &Path, has_local_gitignore: bool) -> Arc<Self> {
        let mut files = Vec::new();
        if has_local_gitignore {
            let mut builder = GitignoreBuilder::new(dir);
            let _ = builder.add(dir.join(".gitignore"));
            if let Ok(gi) = builder.build()
                && !gi.is_empty()
            {
                files.push(Arc::new(gi));
            }
        }
        let ex_path = dir.join(".git").join("info").join("exclude");
        let exclude = if ex_path.is_file() {
            let mut b = GitignoreBuilder::new(dir);
            let _ = b.add(&ex_path);
            b.build().ok().filter(|gi| !gi.is_empty()).map(Arc::new)
        } else {
            None
        };
        Arc::new(Self { files, exclude })
    }
}

/// Build the initial `.gitignore` + `.git/info/exclude` chain from ancestors of `dir`.
/// Returns `None` if `.git` is a file (submodule/worktree) so the caller falls back to `WalkBuilder`.
fn build_initial_gitignore_chain(dir: &Path, in_git: bool) -> Option<Arc<GitignoreChain>> {
    let mut files = Vec::new();
    let mut exclude = None;
    for ancestor in dir.ancestors() {
        if ancestor != dir {
            let gi_path = ancestor.join(".gitignore");
            if gi_path.is_file() {
                let mut b = GitignoreBuilder::new(ancestor);
                let _ = b.add(&gi_path);
                if let Ok(gi) = b.build()
                    && !gi.is_empty()
                {
                    files.push(Arc::new(gi));
                }
            }
        }
        if in_git {
            let git_path = ancestor.join(".git");
            if let Ok(meta) = std::fs::symlink_metadata(&git_path) {
                if !meta.is_dir() {
                    // Worktree or submodule `.git` file: fall back to `ignore::WalkBuilder`.
                    return None;
                }
                let ex_path = git_path.join("info").join("exclude");
                if ex_path.is_file() {
                    let mut b = GitignoreBuilder::new(ancestor);
                    let _ = b.add(&ex_path);
                    if let Ok(gi) = b.build()
                        && !gi.is_empty()
                    {
                        exclude = Some(Arc::new(gi));
                    }
                }
                break;
            }
        }
    }
    Some(Arc::new(GitignoreChain { files, exclude }))
}

#[expect(clippy::too_many_arguments)]
fn read_fast_dir(
    cur_dir: &Path,
    opts: &CruiseOptions,
    sources: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
    non_source_files: &mut Vec<PathBuf>,
    pkg_json_dirs: &mut Vec<PathBuf>,
    walked_dirs_exact: &mut Vec<PathBuf>,
    pruned_dirs: &mut Vec<PathBuf>,
    nm_dirs: &mut Vec<PathBuf>,
    ignored_source_files: &mut Vec<PathBuf>,
    saw_tsconfig: &mut bool,
    saw_symlink: &mut bool,
    saw_read_error: &mut bool,
    subdirs: &mut Vec<PathBuf>,
) -> bool {
    let Ok(rd) = std::fs::read_dir(cur_dir) else {
        *saw_read_error = true;
        return true;
    };
    walked_dirs_exact.push(cur_dir.to_path_buf());
    let has_ignore = !opts.ignore.is_empty();
    let check_file_ignore = has_ignore && !opts.ignore.only_dir_globstars();
    let tree = opts.file_tree;
    for entry in rd {
        let Ok(entry) = entry else {
            *saw_read_error = true;
            continue;
        };
        let path = entry.path();
        let Some(name) = path.file_name() else {
            continue;
        };
        if name == ".gitignore" || name == ".git" {
            return false;
        }
        let Ok(ft) = entry.file_type() else {
            *saw_read_error = true;
            continue;
        };
        if ft.is_symlink() {
            *saw_symlink = true;
            continue;
        }
        let is_dir = ft.is_dir();
        if name == "node_modules" {
            if is_dir {
                nm_dirs.push(cur_dir.to_path_buf());
                pruned_dirs.push(path);
            }
            continue;
        }
        if is_dir {
            if has_ignore && !is_path_allowed(&path, true, &opts.root, &opts.ignore) {
                pruned_dirs.push(path);
                continue;
            }
            subdirs.push(path);
        } else if ft.is_file() {
            if !*saw_tsconfig && is_tsconfig_name(name) {
                *saw_tsconfig = true;
            }
            if name == "package.json" {
                pkg_json_dirs.push(cur_dir.to_path_buf());
            }
            let source = oxcruise_extract::is_source_path(&path);
            if !source && !tree {
                non_source_files.push(path);
                continue;
            }
            let ignored =
                check_file_ignore && !is_path_allowed(&path, false, &opts.root, &opts.ignore);
            if ignored {
                if source {
                    ignored_source_files.push(path);
                } else {
                    non_source_files.push(path);
                }
            } else if source && tree {
                files.push(path.clone());
                sources.push(path);
            } else if source {
                sources.push(path);
            } else {
                non_source_files.push(path.clone());
                files.push(path);
            }
        }
    }
    true
}

#[expect(clippy::too_many_arguments)]
fn read_git_dir(
    cur_dir: &Path,
    walk_root: &Path,
    chain: &Arc<GitignoreChain>,
    opts: &CruiseOptions,
    raw_entries: &mut Vec<(PathBuf, std::fs::FileType)>,
    sources: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
    non_source_files: &mut Vec<PathBuf>,
    pkg_json_dirs: &mut Vec<PathBuf>,
    walked_dirs_exact: &mut Vec<PathBuf>,
    pruned_dirs: &mut Vec<PathBuf>,
    nm_dirs: &mut Vec<PathBuf>,
    ignored_source_files: &mut Vec<PathBuf>,
    saw_tsconfig: &mut bool,
    saw_symlink: &mut bool,
    saw_read_error: &mut bool,
    subdirs: &mut Vec<(PathBuf, Arc<GitignoreChain>)>,
) -> bool {
    let Ok(rd) = std::fs::read_dir(cur_dir) else {
        *saw_read_error = true;
        return true;
    };
    walked_dirs_exact.push(cur_dir.to_path_buf());
    raw_entries.clear();
    let mut has_local_gitignore = false;
    let mut has_nested_git_dir = false;
    for entry in rd {
        let Ok(entry) = entry else {
            *saw_read_error = true;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            *saw_read_error = true;
            continue;
        };
        let path = entry.path();
        if let Some(name) = path.file_name() {
            if !has_local_gitignore && name == ".gitignore" {
                if ft.is_file() {
                    has_local_gitignore = true;
                } else if ft.is_symlink() {
                    // Symlinked `.gitignore`: fall back to `WalkBuilder`, which resolves symlinks.
                    return false;
                }
            } else if cur_dir != walk_root && name == ".git" {
                if ft.is_dir() {
                    has_nested_git_dir = true;
                } else {
                    // Nested submodule/worktree `.git` file or symlink: fall back to `WalkBuilder`.
                    return false;
                }
            }
        }
        raw_entries.push((path, ft));
    }

    let owned_chain = if has_nested_git_dir {
        Some(GitignoreChain::for_nested_repo(
            cur_dir,
            has_local_gitignore,
        ))
    } else if has_local_gitignore {
        Some(chain.with_dir_gitignore(cur_dir))
    } else {
        None
    };
    let active_chain: &Arc<GitignoreChain> = owned_chain.as_ref().unwrap_or(chain);

    let has_ignore = !opts.ignore.is_empty();
    let check_file_ignore = has_ignore && !opts.ignore.only_dir_globstars();
    let tree = opts.file_tree;
    for (path, ft) in raw_entries.drain(..) {
        let Some(name) = path.file_name() else {
            continue;
        };
        if ft.is_symlink() {
            *saw_symlink = true;
            continue;
        }
        let is_dir = ft.is_dir();
        if name == "node_modules" {
            if is_dir {
                nm_dirs.push(cur_dir.to_path_buf());
                pruned_dirs.push(path);
            }
            continue;
        }
        if name == ".git" {
            if is_dir {
                pruned_dirs.push(path);
            }
            continue;
        }
        if is_dir {
            if (has_ignore && !is_path_allowed(&path, true, &opts.root, &opts.ignore))
                || active_chain.is_ignored(&path, true)
            {
                pruned_dirs.push(path);
                continue;
            }
            subdirs.push((path, Arc::clone(active_chain)));
        } else if ft.is_file() {
            if !*saw_tsconfig && is_tsconfig_name(name) {
                *saw_tsconfig = true;
            }
            if name == "package.json" {
                pkg_json_dirs.push(cur_dir.to_path_buf());
            }
            let source = oxcruise_extract::is_source_path(&path);
            if !source && !tree {
                non_source_files.push(path);
                continue;
            }
            let ignored = (check_file_ignore
                && !is_path_allowed(&path, false, &opts.root, &opts.ignore))
                || active_chain.is_ignored(&path, false);
            if ignored {
                if source {
                    ignored_source_files.push(path);
                } else {
                    non_source_files.push(path);
                }
            } else if source && tree {
                files.push(path.clone());
                sources.push(path);
            } else if source {
                sources.push(path);
            } else {
                non_source_files.push(path.clone());
                files.push(path);
            }
        }
    }
    true
}

/// Fast parallel `std::fs::read_dir` walk with `.gitignore` and `.git/info/exclude` matching.
/// Records complete directory visibility (`walked_dirs_exact`, `pruned_dirs`, `nm_dirs`,
/// `ignored_source_files`, `non_source_files`, `pkg_json_dirs`) so `LocalIndex` and manifest
/// attachment stay sound without extra syscalls.
fn fast_walk_dir_with_gitignore(
    dir: &Path,
    opts: &CruiseOptions,
    in_git: bool,
) -> Option<WalkDirResult> {
    if let Some(name) = dir.file_name()
        && (name == "node_modules" || name == ".git")
    {
        return Some(WalkDirResult {
            saw_gitignore: true,
            complete_walk: true,
            pruned_dirs: vec![dir.to_path_buf()],
            ..WalkDirResult::default()
        });
    }
    if !opts.ignore.is_empty() && !is_path_allowed(dir, true, &opts.root, &opts.ignore) {
        return Some(WalkDirResult {
            saw_gitignore: true,
            complete_walk: true,
            pruned_dirs: vec![dir.to_path_buf()],
            ..WalkDirResult::default()
        });
    }
    let root_chain = build_initial_gitignore_chain(dir, in_git)?;

    let in_rayon = rayon::current_thread_index().is_some();
    let worker_count = fast_walk_threads(opts.threads);
    let effective_workers = if in_rayon {
        worker_count.min(rayon::current_num_threads())
    } else {
        worker_count
    };

    if effective_workers <= 1 {
        let mut stack = vec![(dir.to_path_buf(), root_chain)];
        let mut out = WalkDirResult {
            saw_gitignore: true,
            complete_walk: true,
            ..WalkDirResult::default()
        };
        let mut raw_entries = Vec::new();
        let mut subdirs = Vec::new();
        let mut saw_read_error = false;
        while let Some((cur_dir, chain)) = stack.pop() {
            subdirs.clear();
            if !read_git_dir(
                &cur_dir,
                dir,
                &chain,
                opts,
                &mut raw_entries,
                &mut out.sources,
                &mut out.files,
                &mut out.non_source_files,
                &mut out.pkg_json_dirs,
                &mut out.walked_dirs_exact,
                &mut out.pruned_dirs,
                &mut out.nm_dirs,
                &mut out.ignored_source_files,
                &mut out.saw_tsconfig,
                &mut out.saw_symlink,
                &mut saw_read_error,
                &mut subdirs,
            ) {
                return None;
            }
            stack.append(&mut subdirs);
        }
        out.complete_walk = !saw_read_error;
        return Some(out);
    }

    struct GitQueueState {
        dirs: Vec<(PathBuf, Arc<GitignoreChain>)>,
        active: usize,
        done: bool,
    }

    struct GitQueue {
        state: Mutex<GitQueueState>,
        cond: Condvar,
    }

    let queue = GitQueue {
        state: Mutex::new(GitQueueState {
            dirs: vec![(dir.to_path_buf(), root_chain)],
            active: 0,
            done: false,
        }),
        cond: Condvar::new(),
    };
    let waiting = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let shared = Mutex::new(WalkDirResult {
        saw_gitignore: true,
        complete_walk: true,
        ..WalkDirResult::default()
    });

    let run_worker = || {
        let mut local_sources = Vec::new();
        let mut local_files = Vec::new();
        let mut local_non_source = Vec::new();
        let mut local_pkg_json_dirs = Vec::new();
        let mut local_walked_dirs_exact = Vec::new();
        let mut local_pruned_dirs = Vec::new();
        let mut local_nm_dirs = Vec::new();
        let mut local_ignored_source = Vec::new();
        let mut local_saw_tsconfig = false;
        let mut local_saw_symlink = false;
        let mut local_saw_read_error = false;
        let mut raw_entries = Vec::new();
        let mut local_stack: Vec<(PathBuf, Arc<GitignoreChain>)> = Vec::new();
        let mut is_active = false;

        'outer: loop {
            if abort.load(Ordering::Relaxed) {
                if is_active {
                    let mut st = queue.state.lock().expect("poisoned");
                    st.active -= 1;
                    if st.active == 0 {
                        st.done = true;
                        queue.cond.notify_all();
                    }
                }
                break 'outer;
            }
            if local_stack.len() > 1 && waiting.load(Ordering::Acquire) > 0 {
                let donate = local_stack.len() / 2;
                let mut st = queue.state.lock().expect("poisoned");
                st.dirs.extend(local_stack.drain(..donate));
                if donate == 1 {
                    queue.cond.notify_one();
                } else {
                    queue.cond.notify_all();
                }
            }
            let (cur_dir, chain) = match local_stack.pop() {
                Some(item) => item,
                None => {
                    let mut st = queue.state.lock().expect("poisoned");
                    if is_active {
                        st.active -= 1;
                    }
                    loop {
                        if st.done || abort.load(Ordering::Relaxed) {
                            if st.active == 0 {
                                st.done = true;
                                queue.cond.notify_all();
                            }
                            break 'outer;
                        }
                        if let Some(item) = st.dirs.pop() {
                            st.active += 1;
                            is_active = true;
                            break item;
                        }
                        if st.active == 0 {
                            st.done = true;
                            queue.cond.notify_all();
                            break 'outer;
                        }
                        waiting.fetch_add(1, Ordering::Release);
                        st = queue.cond.wait(st).expect("poisoned");
                        waiting.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            };

            if !read_git_dir(
                &cur_dir,
                dir,
                &chain,
                opts,
                &mut raw_entries,
                &mut local_sources,
                &mut local_files,
                &mut local_non_source,
                &mut local_pkg_json_dirs,
                &mut local_walked_dirs_exact,
                &mut local_pruned_dirs,
                &mut local_nm_dirs,
                &mut local_ignored_source,
                &mut local_saw_tsconfig,
                &mut local_saw_symlink,
                &mut local_saw_read_error,
                &mut local_stack,
            ) {
                abort.store(true, Ordering::Relaxed);
                let mut st = queue.state.lock().expect("poisoned");
                if is_active {
                    st.active -= 1;
                }
                st.done = true;
                queue.cond.notify_all();
                return;
            }
        }

        if abort.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = shared.lock().expect("poisoned");
        guard.sources.append(&mut local_sources);
        guard.files.append(&mut local_files);
        guard.non_source_files.append(&mut local_non_source);
        guard.pkg_json_dirs.append(&mut local_pkg_json_dirs);
        guard.walked_dirs_exact.append(&mut local_walked_dirs_exact);
        guard.pruned_dirs.append(&mut local_pruned_dirs);
        guard.nm_dirs.append(&mut local_nm_dirs);
        guard.ignored_source_files.append(&mut local_ignored_source);
        guard.saw_tsconfig |= local_saw_tsconfig;
        guard.saw_symlink |= local_saw_symlink;
        guard.complete_walk &= !local_saw_read_error;
    };

    if in_rayon {
        rayon::scope(|s| {
            for _ in 1..effective_workers {
                s.spawn(|_| run_worker());
            }
            run_worker();
        });
    } else {
        std::thread::scope(|s| {
            for _ in 1..effective_workers {
                s.spawn(run_worker);
            }
            run_worker();
        });
    }

    if abort.load(Ordering::Relaxed) {
        return None;
    }
    Some(shared.into_inner().expect("poisoned"))
}

/// Fast parallel `std::fs::read_dir` walk when no `.git` or `.gitignore` ancestor exists.
/// Aborts and returns `None` if any nested `.gitignore` is encountered, falling back to
/// `ignore::WalkBuilder`.
fn fast_walk_dir(dir: &Path, opts: &CruiseOptions) -> Option<WalkDirResult> {
    if let Some(name) = dir.file_name()
        && (name == "node_modules" || name == ".git")
    {
        return Some(WalkDirResult {
            complete_walk: true,
            pruned_dirs: vec![dir.to_path_buf()],
            ..WalkDirResult::default()
        });
    }
    if !opts.ignore.is_empty() && !is_path_allowed(dir, true, &opts.root, &opts.ignore) {
        return Some(WalkDirResult {
            complete_walk: true,
            pruned_dirs: vec![dir.to_path_buf()],
            ..WalkDirResult::default()
        });
    }

    let in_rayon = rayon::current_thread_index().is_some();
    let worker_count = fast_walk_threads(opts.threads);
    let effective_workers = if in_rayon {
        worker_count.min(rayon::current_num_threads())
    } else {
        worker_count
    };

    if effective_workers <= 1 {
        let mut stack = vec![dir.to_path_buf()];
        let mut out = WalkDirResult {
            complete_walk: true,
            ..WalkDirResult::default()
        };
        let mut subdirs = Vec::new();
        let mut saw_read_error = false;
        while let Some(cur_dir) = stack.pop() {
            subdirs.clear();
            if !read_fast_dir(
                &cur_dir,
                opts,
                &mut out.sources,
                &mut out.files,
                &mut out.non_source_files,
                &mut out.pkg_json_dirs,
                &mut out.walked_dirs_exact,
                &mut out.pruned_dirs,
                &mut out.nm_dirs,
                &mut out.ignored_source_files,
                &mut out.saw_tsconfig,
                &mut out.saw_symlink,
                &mut saw_read_error,
                &mut subdirs,
            ) {
                return None;
            }
            stack.append(&mut subdirs);
        }
        out.complete_walk = !saw_read_error;
        return Some(out);
    }

    struct FastQueueState {
        dirs: Vec<PathBuf>,
        active: usize,
        done: bool,
    }

    struct FastQueue {
        state: Mutex<FastQueueState>,
        cond: Condvar,
    }

    let queue = FastQueue {
        state: Mutex::new(FastQueueState {
            dirs: vec![dir.to_path_buf()],
            active: 0,
            done: false,
        }),
        cond: Condvar::new(),
    };
    let waiting = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let shared = Mutex::new(WalkDirResult {
        complete_walk: true,
        ..WalkDirResult::default()
    });

    let run_worker = || {
        let mut local_sources = Vec::new();
        let mut local_files = Vec::new();
        let mut local_non_source = Vec::new();
        let mut local_pkg_json_dirs = Vec::new();
        let mut local_walked_dirs_exact = Vec::new();
        let mut local_pruned_dirs = Vec::new();
        let mut local_nm_dirs = Vec::new();
        let mut local_ignored_source = Vec::new();
        let mut local_saw_tsconfig = false;
        let mut local_saw_symlink = false;
        let mut local_saw_read_error = false;
        let mut local_stack: Vec<PathBuf> = Vec::new();
        let mut is_active = false;

        'outer: loop {
            if abort.load(Ordering::Relaxed) {
                if is_active {
                    let mut st = queue.state.lock().expect("poisoned");
                    st.active -= 1;
                    if st.active == 0 {
                        st.done = true;
                        queue.cond.notify_all();
                    }
                }
                break 'outer;
            }
            if local_stack.len() > 1 && waiting.load(Ordering::Acquire) > 0 {
                let donate = local_stack.len() / 2;
                let mut st = queue.state.lock().expect("poisoned");
                st.dirs.extend(local_stack.drain(..donate));
                if donate == 1 {
                    queue.cond.notify_one();
                } else {
                    queue.cond.notify_all();
                }
            }
            let cur_dir = match local_stack.pop() {
                Some(d) => d,
                None => {
                    let mut st = queue.state.lock().expect("poisoned");
                    if is_active {
                        st.active -= 1;
                    }
                    loop {
                        if st.done || abort.load(Ordering::Relaxed) {
                            if st.active == 0 {
                                st.done = true;
                                queue.cond.notify_all();
                            }
                            break 'outer;
                        }
                        if let Some(d) = st.dirs.pop() {
                            st.active += 1;
                            is_active = true;
                            break d;
                        }
                        if st.active == 0 {
                            st.done = true;
                            queue.cond.notify_all();
                            break 'outer;
                        }
                        waiting.fetch_add(1, Ordering::Release);
                        st = queue.cond.wait(st).expect("poisoned");
                        waiting.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            };

            if !read_fast_dir(
                &cur_dir,
                opts,
                &mut local_sources,
                &mut local_files,
                &mut local_non_source,
                &mut local_pkg_json_dirs,
                &mut local_walked_dirs_exact,
                &mut local_pruned_dirs,
                &mut local_nm_dirs,
                &mut local_ignored_source,
                &mut local_saw_tsconfig,
                &mut local_saw_symlink,
                &mut local_saw_read_error,
                &mut local_stack,
            ) {
                abort.store(true, Ordering::Relaxed);
                let mut st = queue.state.lock().expect("poisoned");
                if is_active {
                    st.active -= 1;
                }
                st.done = true;
                queue.cond.notify_all();
                return;
            }
        }

        if abort.load(Ordering::Relaxed) {
            return;
        }
        if local_sources.is_empty()
            && local_files.is_empty()
            && local_non_source.is_empty()
            && local_pkg_json_dirs.is_empty()
            && local_walked_dirs_exact.is_empty()
            && !local_saw_tsconfig
            && !local_saw_symlink
            && !local_saw_read_error
        {
            return;
        }
        let mut guard = shared.lock().expect("poisoned");
        guard.sources.append(&mut local_sources);
        guard.files.append(&mut local_files);
        guard.non_source_files.append(&mut local_non_source);
        guard.pkg_json_dirs.append(&mut local_pkg_json_dirs);
        guard.walked_dirs_exact.append(&mut local_walked_dirs_exact);
        guard.pruned_dirs.append(&mut local_pruned_dirs);
        guard.nm_dirs.append(&mut local_nm_dirs);
        guard.ignored_source_files.append(&mut local_ignored_source);
        guard.saw_tsconfig |= local_saw_tsconfig;
        guard.saw_symlink |= local_saw_symlink;
        guard.complete_walk &= !local_saw_read_error;
    };

    if in_rayon {
        rayon::scope(|s| {
            for _ in 1..effective_workers {
                s.spawn(|_| run_worker());
            }
            run_worker();
        });
    } else {
        std::thread::scope(|s| {
            for _ in 1..effective_workers {
                s.spawn(run_worker);
            }
            run_worker();
        });
    }

    if abort.load(Ordering::Relaxed) {
        return None;
    }
    Some(shared.into_inner().expect("poisoned"))
}

fn walk_dir_ignore(
    dir: &Path,
    opts: &CruiseOptions,
    in_git: bool,
    initial_gitignore: bool,
) -> WalkDirResult {
    let tree = opts.file_tree;
    let walker = walk_builder_with_git(dir, opts, in_git).build_parallel();
    let saw_tsconfig = AtomicBool::new(false);
    let saw_symlink = AtomicBool::new(false);
    let saw_gitignore = AtomicBool::new(initial_gitignore);

    struct LocalCollector<'a> {
        tree: bool,
        sources: Vec<PathBuf>,
        files: Vec<PathBuf>,
        non_source_files: Vec<PathBuf>,
        pkg_json_dirs: Vec<PathBuf>,
        saw_tsconfig: &'a AtomicBool,
        saw_symlink: &'a AtomicBool,
        saw_gitignore: &'a AtomicBool,
        shared: &'a Mutex<SharedWalkLists>,
    }

    impl Drop for LocalCollector<'_> {
        fn drop(&mut self) {
            if self.sources.is_empty()
                && self.files.is_empty()
                && self.non_source_files.is_empty()
                && self.pkg_json_dirs.is_empty()
            {
                return;
            }
            let mut guard = self.shared.lock().expect("poisoned");
            guard.sources.append(&mut self.sources);
            guard.files.append(&mut self.files);
            guard.non_source_files.append(&mut self.non_source_files);
            guard.pkg_json_dirs.append(&mut self.pkg_json_dirs);
        }
    }

    let shared = Mutex::new(SharedWalkLists::default());
    walker.run(|| {
        let mut local = LocalCollector {
            tree,
            sources: Vec::new(),
            files: Vec::new(),
            non_source_files: Vec::new(),
            pkg_json_dirs: Vec::new(),
            saw_tsconfig: &saw_tsconfig,
            saw_symlink: &saw_symlink,
            saw_gitignore: &saw_gitignore,
            shared: &shared,
        };
        Box::new(move |entry| {
            if let Ok(e) = entry {
                if e.path_is_symlink() {
                    local.saw_symlink.store(true, Ordering::Relaxed);
                }
                if e.file_type().is_some_and(|t| t.is_file()) {
                    let name = e.file_name();
                    if !local.saw_tsconfig.load(Ordering::Relaxed) && is_tsconfig_name(name) {
                        local.saw_tsconfig.store(true, Ordering::Relaxed);
                    }
                    if !local.saw_gitignore.load(Ordering::Relaxed) && name == ".gitignore" {
                        local.saw_gitignore.store(true, Ordering::Relaxed);
                    }
                    if name == "package.json"
                        && let Some(parent) = e.path().parent()
                    {
                        local.pkg_json_dirs.push(parent.to_path_buf());
                    }
                    let source = oxcruise_extract::is_source_path(e.path());
                    if source && local.tree {
                        let p = e.into_path();
                        local.files.push(p.clone());
                        local.sources.push(p);
                    } else if source {
                        local.sources.push(e.into_path());
                    } else if local.tree {
                        let p = e.into_path();
                        local.non_source_files.push(p.clone());
                        local.files.push(p);
                    } else {
                        local.non_source_files.push(e.into_path());
                    }
                }
            }
            WalkState::Continue
        })
    });
    let lists = shared.into_inner().expect("poisoned");
    WalkDirResult {
        sources: lists.sources,
        files: lists.files,
        non_source_files: lists.non_source_files,
        pkg_json_dirs: lists.pkg_json_dirs,
        walked_dirs_exact: vec![],
        pruned_dirs: vec![],
        nm_dirs: vec![],
        ignored_source_files: vec![],
        saw_tsconfig: saw_tsconfig.load(Ordering::Relaxed),
        saw_symlink: saw_symlink.load(Ordering::Relaxed),
        saw_gitignore: saw_gitignore.load(Ordering::Relaxed),
        complete_walk: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oxcruise_walk_test_{label}_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn normalize_result(
        mut r: WalkDirResult,
    ) -> (
        Vec<PathBuf>,
        Vec<PathBuf>,
        Vec<PathBuf>,
        Vec<PathBuf>,
        bool,
        bool,
    ) {
        r.sources.sort();
        r.files.sort();
        r.non_source_files.sort();
        r.pkg_json_dirs.sort();
        (
            r.sources,
            r.files,
            r.non_source_files,
            r.pkg_json_dirs,
            r.saw_tsconfig,
            r.saw_symlink,
        )
    }

    #[test]
    fn fast_walk_matches_ignore_walk_across_thread_counts() {
        let root = mk_temp_dir("parity");
        for pkg in ["a", "b", "c", "d"] {
            let dir = root.join("packages").join(pkg).join("src");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(root.join("packages").join(pkg).join("package.json"), "{}").unwrap();
            for i in 0..10 {
                std::fs::write(dir.join(format!("m{i}.ts")), "export const x = 1;\n").unwrap();
            }
            std::fs::write(dir.join("readme.md"), "hi\n").unwrap();
        }
        std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("node_modules/dep")).unwrap();
        std::fs::write(root.join("node_modules/dep/index.js"), "").unwrap();
        std::fs::create_dir_all(root.join("ignored_dir")).unwrap();
        std::fs::write(root.join("ignored_dir/skip.ts"), "").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                root.join("packages/a/src/m0.ts"),
                root.join("packages/a/src/link.ts"),
            )
            .unwrap();
        }

        for tree in [false, true] {
            let mut opts = CruiseOptions::new(root.clone(), vec![".".to_string()]);
            opts.file_tree = tree;
            opts.ignore = PathMatcher::new(&["ignored_dir/**".to_string()]).unwrap();

            let expected = normalize_result(walk_dir_ignore(&root, &opts, false, false));
            for threads in [1usize, 2, 4, 8] {
                opts.threads = Some(threads);
                let fast = fast_walk_dir(&root, &opts).expect("no .gitignore present");
                assert_eq!(
                    normalize_result(fast),
                    expected,
                    "mismatch outside rayon (tree={tree}, threads={threads})"
                );

                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                let fast_in_pool = pool.install(|| fast_walk_dir(&root, &opts).unwrap());
                assert_eq!(
                    normalize_result(fast_in_pool),
                    expected,
                    "mismatch inside rayon (tree={tree}, threads={threads})"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fast_walk_aborts_and_falls_back_on_nested_gitignore() {
        let root = mk_temp_dir("nested_gitignore");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("keep.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(sub.join(".gitignore"), "secret.ts\n").unwrap();
        std::fs::write(sub.join("secret.ts"), "export const s = 1;\n").unwrap();
        std::fs::write(sub.join("public.ts"), "export const p = 1;\n").unwrap();

        let opts = CruiseOptions::new(root.clone(), vec![".".to_string()]);
        assert!(fast_walk_dir(&root, &opts).is_none());

        let expanded = expand_entries(&opts).unwrap();
        assert!(expanded.has_gitignore);
        assert!(expanded.sources.contains(&root.join("keep.ts")));
        assert!(expanded.sources.contains(&sub.join("public.ts")));
        assert!(!expanded.sources.contains(&sub.join("secret.ts")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fast_walk_with_gitignore_matches_ignore_walk_across_thread_counts() {
        let root = mk_temp_dir("git_walk_parity");
        let git_info = root.join(".git/info");
        let sub = root.join("src/nested");
        let kept_dir = root.join("src/kept");
        let nm = root.join("src/node_modules/pkg");
        std::fs::create_dir_all(&git_info).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&kept_dir).unwrap();
        std::fs::create_dir_all(&nm).unwrap();

        std::fs::write(root.join(".gitignore"), "*.gen.ts\nignored_dir/\n").unwrap();
        std::fs::write(git_info.join("exclude"), "excluded.ts\n").unwrap();
        std::fs::write(sub.join(".gitignore"), "local_secret.ts\n!keep.gen.ts\n").unwrap();
        std::fs::write(root.join("package.json"), r#"{"name":"root"}"#).unwrap();
        std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
        std::fs::write(root.join("excluded.ts"), "export const e = 1;\n").unwrap();
        std::fs::write(kept_dir.join("app.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(kept_dir.join("foo.gen.ts"), "export const g = 1;\n").unwrap();
        std::fs::write(kept_dir.join("logo.png"), "png").unwrap();
        std::fs::write(sub.join("local_secret.ts"), "export const s = 1;\n").unwrap();
        std::fs::write(sub.join("keep.gen.ts"), "export const k = 1;\n").unwrap();
        std::fs::write(sub.join("ok.ts"), "export const o = 1;\n").unwrap();
        std::fs::write(nm.join("index.js"), "module.exports = {};\n").unwrap();

        for tree in [false, true] {
            let mut opts = CruiseOptions::new(root.clone(), vec![".".to_string()]);
            opts.file_tree = tree;
            opts.ignore = PathMatcher::new(&["src/kept/foo.gen.ts".to_string()]).unwrap();

            let expected = normalize_result(walk_dir_ignore(&root, &opts, true, true));
            for threads in [1usize, 2, 4] {
                opts.threads = Some(threads);
                let fast =
                    fast_walk_dir_with_gitignore(&root, &opts, true).expect("standard .git dir");
                assert!(fast.complete_walk);
                assert!(fast.nm_dirs.contains(&root.join("src")));
                assert!(fast.pkg_json_dirs.contains(&root));
                assert!(
                    fast.ignored_source_files
                        .contains(&sub.join("local_secret.ts"))
                );
                assert!(fast.non_source_files.contains(&kept_dir.join("logo.png")));
                assert_eq!(
                    normalize_result(fast),
                    expected,
                    "git walk mismatch (tree={tree}, threads={threads})"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn is_path_allowed_handles_double_slash_root() {
        let ignore = PathMatcher::new(&["tmp".to_string()]).unwrap();
        assert!(!is_path_allowed(
            Path::new("//tmp"),
            true,
            Path::new("//"),
            &ignore
        ));
        assert!(!is_path_allowed(
            Path::new("/tmp"),
            true,
            Path::new("/"),
            &ignore
        ));
        assert!(is_path_allowed(
            Path::new("//src"),
            true,
            Path::new("//"),
            &ignore
        ));
    }

    #[test]
    fn fast_walk_with_gitignore_resets_rules_at_nested_git_repo_and_records_pruned_entry() {
        let root = mk_temp_dir("nested_git_and_pruned");
        let outer_git = root.join(".git/info");
        let nested_git = root.join("nested/.git/info");
        let hidden = root.join("hidden");
        let src = root.join("src");
        std::fs::create_dir_all(&outer_git).unwrap();
        std::fs::create_dir_all(&nested_git).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::create_dir_all(&src).unwrap();

        std::fs::write(root.join(".gitignore"), "*.generated.ts\n").unwrap();
        std::fs::write(nested_git.join("exclude"), "inner_excluded.ts\n").unwrap();
        std::fs::write(root.join("src/outer.generated.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(
            root.join("nested/keep.generated.ts"),
            "export const b = 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("nested/inner_excluded.ts"),
            "export const c = 1;\n",
        )
        .unwrap();
        std::fs::write(hidden.join("value.ts"), "export const h = 1;\n").unwrap();

        let mut opts = CruiseOptions::new(root.clone(), vec![".".to_string()]);
        for threads in [1usize, 2] {
            opts.threads = Some(threads);
            let fast = fast_walk_dir_with_gitignore(&root, &opts, true).expect("nested .git dir");
            assert!(
                !fast.sources.contains(&root.join("src/outer.generated.ts")),
                "outer gitignore must still ignore outer files"
            );
            assert!(
                fast.sources
                    .contains(&root.join("nested/keep.generated.ts")),
                "outer gitignore must not ignore files inside nested git repo (threads={threads})"
            );
            assert!(
                !fast
                    .sources
                    .contains(&root.join("nested/inner_excluded.ts")),
                "nested .git/info/exclude must be applied inside nested git repo (threads={threads})"
            );
        }

        // Ignored entry directory must be recorded in `pruned_dirs`.
        let mut ignored_opts =
            CruiseOptions::new(root.clone(), vec!["hidden".to_string(), "src".to_string()]);
        ignored_opts.ignore = PathMatcher::new(&["hidden/**".to_string()]).unwrap();
        let skipped = fast_walk_dir_with_gitignore(&hidden, &ignored_opts, true).unwrap();
        assert!(
            skipped.pruned_dirs.contains(&hidden),
            "skipped ignored entry dir must be recorded as pruned: {:?}",
            skipped.pruned_dirs
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_disables_complete_walk() {
        use std::os::unix::fs::PermissionsExt;

        let root = mk_temp_dir("unreadable_dir");
        let git_dir = root.join(".git");
        let locked = root.join("locked");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("a.ts"), "export const a = 1;\n").unwrap();

        // Execute-only directory: `read_dir` fails while direct file access still works.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o111)).unwrap();

        let mut opts = CruiseOptions::new(root.clone(), vec![".".to_string()]);
        for threads in [1usize, 2] {
            opts.threads = Some(threads);
            let res = fast_walk_dir_with_gitignore(&root, &opts, true).unwrap();
            // Root users can still read mode 0111 directories; only assert when `read_dir` failed.
            if std::fs::read_dir(&locked).is_err() {
                assert!(
                    !res.complete_walk,
                    "read_dir failure must invalidate complete_walk (threads={threads})"
                );
            }
        }

        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_gitignore_is_respected() {
        let root = mk_temp_dir("symlink_gitignore");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("config/shared.gitignore"), "secret.ts\n").unwrap();
        std::os::unix::fs::symlink(
            root.join("config/shared.gitignore"),
            root.join(".gitignore"),
        )
        .unwrap();
        std::fs::write(root.join("src/keep.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(root.join("src/secret.ts"), "export const s = 2;\n").unwrap();

        let opts = CruiseOptions::new(root.clone(), vec![".".to_string()]);
        let expanded = expand_entries(&opts).unwrap();
        assert!(expanded.sources.contains(&root.join("src/keep.ts")));
        assert!(
            !expanded.sources.contains(&root.join("src/secret.ts")),
            "symlinked .gitignore must exclude secret.ts: {:?}",
            expanded.sources
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
