use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ignore::{WalkBuilder, WalkState};
use rayon::prelude::*;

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
    /// Entry directories whose full source set was added to `sources`.
    pub walked_dirs: Vec<PathBuf>,
    /// Non-source regular files seen while walking `walked_dirs`.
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
pub fn expand_entries(opts: &CruiseOptions) -> Result<Expanded, String> {
    let mut out = Expanded::default();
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
            out.sources.extend(w.sources);
            out.files.extend(w.files);
            out.non_source_files.extend(w.non_source_files);
            out.pkg_json_dirs.extend(w.pkg_json_dirs);
            out.walked_dirs.push(abs);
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
    if out.sources.len() >= 1024 && rayon::current_thread_index().is_some() {
        out.sources
            .par_sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    } else {
        out.sources
            .sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    }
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
pub fn patch_expanded_for_overlay(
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
        walked_dirs: vec![],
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
            if ignore.is_empty() {
                return true;
            }
            #[cfg(not(windows))]
            if let Ok(stripped) = e.path().strip_prefix(&root)
                && let Some(rel) = stripped.to_str()
            {
                return if e.file_type().is_some_and(|t| t.is_dir()) {
                    !ignore.prunes_dir(rel)
                } else {
                    !ignore.is_match(rel)
                };
            }
            let rel = oxcruise_resolve::relative_to(&root, e.path());
            if e.file_type().is_some_and(|t| t.is_dir()) {
                !ignore.prunes_dir(&rel)
            } else {
                !ignore.is_match(&rel)
            }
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

struct WalkDirResult {
    sources: Vec<PathBuf>,
    files: Vec<PathBuf>,
    non_source_files: Vec<PathBuf>,
    pkg_json_dirs: Vec<PathBuf>,
    saw_tsconfig: bool,
    saw_symlink: bool,
    saw_gitignore: bool,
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
    let tree = opts.file_tree;
    let in_git = has_git_ancestor(dir);
    let walker = walk_builder_with_git(dir, opts, in_git).build_parallel();
    let saw_tsconfig = AtomicBool::new(false);
    let saw_symlink = AtomicBool::new(false);
    let saw_gitignore = AtomicBool::new(in_git || has_gitignore_ancestor(dir));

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
        saw_tsconfig: saw_tsconfig.load(Ordering::Relaxed),
        saw_symlink: saw_symlink.load(Ordering::Relaxed),
        saw_gitignore: saw_gitignore.load(Ordering::Relaxed),
    }
}
