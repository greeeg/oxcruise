use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ignore::{WalkBuilder, WalkState};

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
    let mut errors = vec![];
    for e in &opts.entries {
        if e.starts_with('!') || e.contains(['*', '?', '[', '{']) {
            glob_patterns.push(e.clone());
            continue;
        }
        let abs = opts.root.join(e);
        if abs.is_file() {
            let ignored = !opts.ignore.is_empty() && {
                let rel = oxcruise_resolve::relative_to(&opts.root, &abs);
                opts.ignore.is_match(&rel)
            };
            if !ignored {
                out.sources.push(abs.clone());
            }
            if opts.file_tree {
                out.files.push(abs.clone());
                entry_files.push(abs);
            }
        } else if abs.is_dir() {
            walked_root |= abs == opts.root;
            entry_dirs.push(abs.clone());
            let (sources, files, saw_ts) = walk_dir(&abs, opts);
            out.has_tsconfig |= saw_ts;
            out.sources.extend(sources);
            out.files.extend(files);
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
        let (sources, files, saw_ts) = walk_dir(&opts.root, opts);
        out.has_tsconfig |= saw_ts;
        if let Some(matcher) = &glob_matcher {
            out.sources.extend(sources.into_iter().filter(|p| {
                let rel = oxcruise_resolve::relative_to(&opts.root, p);
                matcher.is_match(&rel)
            }));
        }
        // an entry that is the root has walked it already
        if !walked_root {
            out.files.extend(files);
        }
    }
    out.sources.sort();
    out.sources.dedup();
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

fn has_git_ancestor(dir: &Path) -> bool {
    dir.ancestors().any(|a| a.join(".git").exists())
}

fn walk_builder(dir: &Path, opts: &CruiseOptions) -> WalkBuilder {
    let root = opts.root.clone();
    let ignore = opts.ignore.clone();
    let in_git = has_git_ancestor(dir);
    let mut builder = WalkBuilder::new(dir);
    builder
        .standard_filters(false)
        .git_ignore(true)
        .git_exclude(in_git)
        .parents(true)
        .require_git(in_git)
        .threads(opts.threads.unwrap_or(0))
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

/// `(source files, all files, saw_tsconfig)` below `dir`. The second list is empty without `opts.file_tree`.
fn walk_dir(dir: &Path, opts: &CruiseOptions) -> (Vec<PathBuf>, Vec<PathBuf>, bool) {
    let tree = opts.file_tree;
    let walker = walk_builder(dir, opts).build_parallel();
    let saw_tsconfig = AtomicBool::new(false);

    struct LocalCollector<'a> {
        tree: bool,
        sources: Vec<PathBuf>,
        files: Vec<PathBuf>,
        saw_tsconfig: &'a AtomicBool,
        shared: &'a Mutex<(Vec<PathBuf>, Vec<PathBuf>)>,
    }

    impl Drop for LocalCollector<'_> {
        fn drop(&mut self) {
            if self.sources.is_empty() && self.files.is_empty() {
                return;
            }
            let mut guard = self.shared.lock().expect("poisoned");
            guard.0.append(&mut self.sources);
            guard.1.append(&mut self.files);
        }
    }

    let shared = Mutex::new((Vec::new(), Vec::new()));
    walker.run(|| {
        let mut local = LocalCollector {
            tree,
            sources: Vec::new(),
            files: Vec::new(),
            saw_tsconfig: &saw_tsconfig,
            shared: &shared,
        };
        Box::new(move |entry| {
            if let Ok(e) = entry
                && e.file_type().is_some_and(|t| t.is_file())
            {
                if !local.saw_tsconfig.load(Ordering::Relaxed) && is_tsconfig_name(e.file_name()) {
                    local.saw_tsconfig.store(true, Ordering::Relaxed);
                }
                let source = oxcruise_extract::is_source_path(e.path());
                if source && local.tree {
                    let p = e.into_path();
                    local.files.push(p.clone());
                    local.sources.push(p);
                } else if source {
                    local.sources.push(e.into_path());
                } else if local.tree {
                    local.files.push(e.into_path());
                }
            }
            WalkState::Continue
        })
    });
    let (sources, files) = shared.into_inner().expect("poisoned");
    (sources, files, saw_tsconfig.load(Ordering::Relaxed))
}
