//! `--affected [GIT_REF]` and `--affected-files`: restrict reported violations to changed files
//! and their transitive dependents using linear-time reverse BFS over `Graph::in_sources`.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;

use oxcruise_core::{Graph, Subject, Violation};
use oxcruise_graph::analyses::BitSet;

/// Query changed and untracked files relative to `cwd` from git (`git diff --name-only <git_ref>`
/// + `git status --porcelain`).
pub(crate) fn changed_files_from_git(cwd: &Path, git_ref: &str) -> Result<Vec<String>, String> {
    // Prefix of `cwd` inside the git repo (e.g. `packages/app/` or empty at repo root).
    let prefix_out = Command::new("git")
        .args(["rev-parse", "--show-prefix"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run git for `--affected`: {e}"))?;
    if !prefix_out.status.success() {
        let stderr = String::from_utf8_lossy(&prefix_out.stderr)
            .trim()
            .to_string();
        return Err(format!("`--affected` requires a git repository: {stderr}"));
    }
    let prefix = String::from_utf8_lossy(&prefix_out.stdout)
        .trim()
        .replace('\\', "/");

    let diff_out = Command::new("git")
        .args(["diff", "--name-only", git_ref])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run `git diff`: {e}"))?;
    if !diff_out.status.success() {
        let stderr = String::from_utf8_lossy(&diff_out.stderr).trim().to_string();
        return Err(format!("`git diff --name-only {git_ref}` failed: {stderr}"));
    }

    let status_out = Command::new("git")
        .args(["status", "--porcelain", "-uall"])
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run `git status`: {e}"))?;

    let mut files: Vec<String> = vec![];
    let mut push_repo_path = |raw: &str| {
        let normalized = raw.trim().replace('\\', "/");
        if normalized.is_empty() {
            return;
        }
        let rel = if prefix.is_empty() {
            normalized
        } else if let Some(stripped) = normalized.strip_prefix(&prefix) {
            stripped.to_string()
        } else {
            return;
        };
        if !rel.is_empty() {
            files.push(rel);
        }
    };

    for line in String::from_utf8_lossy(&diff_out.stdout).lines() {
        push_repo_path(line);
    }
    if status_out.status.success() {
        for line in String::from_utf8_lossy(&status_out.stdout).lines() {
            if line.len() > 3 {
                let path = line[3..].trim();
                // Rename lines look like `old -> new`; take the new path.
                let path = path.rsplit_once(" -> ").map_or(path, |(_, new)| new);
                let path = path.trim_matches('"');
                push_repo_path(path);
            }
        }
    }

    files.sort_unstable();
    files.dedup();
    Ok(files)
}

/// Compute both the directly changed modules and the full affected module set (changed plus all
/// transitive dependents via reverse BFS).
pub(crate) fn changed_and_affected_modules(
    graph: &Graph,
    changed_paths: &[String],
) -> (BitSet, BitSet) {
    let n = graph.module_count();
    let mut changed = BitSet::new(n);
    let mut affected = BitSet::new(n);
    let mut queue = VecDeque::new();

    for raw in changed_paths {
        let normalized = raw.trim().trim_start_matches("./").replace('\\', "/");
        if let Some(id) = graph.find(&normalized) {
            changed.insert(id.idx());
            if affected.insert(id.idx()) {
                queue.push_back(id);
            }
        }
    }

    while let Some(m) = queue.pop_front() {
        for &dep in graph.in_sources(m) {
            if affected.insert(dep.idx()) {
                queue.push_back(dep);
            }
        }
    }

    (changed, affected)
}

/// Compute the affected module set: changed files plus all transitive dependents (reverse BFS).
#[cfg(test)]
pub(crate) fn affected_modules(graph: &Graph, changed_paths: &[String]) -> BitSet {
    changed_and_affected_modules(graph, changed_paths).1
}

/// Filter `violations` down to those belonging to modules in `affected`.
pub(crate) fn filter_violations(
    graph: &Graph,
    affected: &BitSet,
    violations: Vec<Violation>,
) -> Vec<Violation> {
    violations
        .into_iter()
        .filter(|v| match &v.subject {
            Subject::Path(path) | Subject::File(path) => graph
                .find(path)
                .map_or(affected.contains(v.from.idx()), |m| {
                    affected.contains(m.idx())
                }),
            _ => affected.contains(v.from.idx()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use oxcruise_core::{
        DepKinds, Edge, Module, ModuleId, ModuleKind, ModuleSystem, ViolationLevel,
    };

    use super::*;

    fn mk_edge(from: u32, to: u32, specifier: &str) -> Edge {
        Edge {
            from: ModuleId(from),
            to: ModuleId(to),
            specifier: specifier.into(),
            kinds: DepKinds::IMPORT,
            module_system: ModuleSystem::Esm,
            loc: None,
            used: Default::default(),
            suppressed: vec![],
        }
    }

    #[test]
    fn reverse_bfs_marks_changed_and_transitive_dependents() {
        // c -> b -> a, d (unrelated)
        let g = Graph::build(
            vec![
                Module::new("src/a.ts", ModuleKind::Local),
                Module::new("src/b.ts", ModuleKind::Local),
                Module::new("src/c.ts", ModuleKind::Local),
                Module::new("src/d.ts", ModuleKind::Local),
            ],
            vec![mk_edge(1, 0, "./a"), mk_edge(2, 1, "./b")],
        );
        let set = affected_modules(&g, &["src/a.ts".into()]);
        assert!(set.contains(g.find("src/a.ts").unwrap().idx()));
        assert!(set.contains(g.find("src/b.ts").unwrap().idx()));
        assert!(set.contains(g.find("src/c.ts").unwrap().idx()));
        assert!(!set.contains(g.find("src/d.ts").unwrap().idx()));

        let vs = vec![
            Violation::module(
                "r",
                ViolationLevel::Error,
                g.find("src/c.ts").unwrap(),
                "m".into(),
            ),
            Violation::module(
                "r",
                ViolationLevel::Error,
                g.find("src/d.ts").unwrap(),
                "m".into(),
            ),
        ];
        let filtered = filter_violations(&g, &set, vs);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].from, g.find("src/c.ts").unwrap());
    }
}
