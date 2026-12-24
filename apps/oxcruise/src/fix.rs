//! `--fix`, `--fix-dry-run`, and `--fix-dangerously`: apply the repairs that rules attach to their violations.

use std::path::Path;

use oxcruise_core::{DepSection, FixKind, Violation};
use rustc_hash::{FxHashMap, FxHashSet};

/// Maximum number of analyze + fix passes before stopping.
pub const MAX_FIX_PASSES: usize = 5;

/// Controls how fixes are selected and applied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixOptions {
    /// Compute fixes in memory without modifying or deleting any files on disk.
    pub dry_run: bool,
    /// Allow `FixKind::Dangerous` fixes (such as deleting files reported by `unused-modules`).
    pub dangerous: bool,
}

/// A violation list split into what was repaired and what is left.
pub struct Applied {
    pub remaining: Vec<Violation>,
    pub fixed: Vec<Violation>,
    /// Normalized relative paths of files modified (or planned for editing in dry-run mode).
    pub modified_files: FxHashSet<String>,
    /// Normalized relative paths of files deleted (or planned for deletion in dry-run mode).
    pub deleted_files: FxHashSet<String>,
}

/// Normalize a project-relative fix target path, rejecting absolute paths, drive prefixes, and
/// `..` segments that escape the project root.
pub(crate) fn normalize_rel_target(file: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in file.split(['/', '\\']) {
        match seg {
            "" | "." => {
                if parts.is_empty() && (file.starts_with('/') || file.starts_with('\\')) {
                    return None;
                }
            }
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() || parts[0].ends_with(':') {
        return None;
    }
    Some(parts.join("/"))
}

type Edits = Vec<(u32, u32, String)>;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
}

/// Recompute non-overlapping JSON comma-removal byte ranges for a subset of `unused-packages`
/// entries in `package.json`, so `--baseline --fix` produces valid JSON even when a subset of
/// unused entries in a section is baselined.
fn recompute_package_json_edits(text: &str, details: &[&str]) -> Option<Edits> {
    let targets: FxHashSet<&str> = details.iter().copied().collect();
    let members = oxcruise_resolve::scan_dependency_members(text);
    if members.is_empty() {
        return None;
    }
    let unused: Vec<bool> = members
        .iter()
        .map(|(sec, name, _, _)| {
            let key = format!("{}:{name}", sec.as_str());
            targets.contains(key.as_str())
        })
        .collect();
    if !unused.iter().any(|&u| u) {
        return None;
    }
    let mut edits: Edits = vec![];
    for section in DepSection::ALL {
        let idxs: Vec<usize> = (0..members.len())
            .filter(|&i| members[i].0 == section)
            .collect();
        let last_kept = idxs.iter().rposition(|&i| !unused[i]);
        for (pos, &i) in idxs.iter().enumerate() {
            if !unused[i] {
                continue;
            }
            let (s, e) = match (last_kept, pos.checked_sub(1)) {
                (Some(kept), _) if pos < kept => (members[i].2, members[idxs[pos + 1]].2),
                (_, Some(prev)) => (members[idxs[prev]].3, members[i].3),
                (_, None) => (members[i].2, members[i].3),
            };
            if e > s {
                edits.push((s as u32, e as u32, String::new()));
            }
        }
    }
    edits.sort_unstable_by_key(|&(s, _, _)| s);
    Some(edits)
}

fn apply_edits(bytes: &[u8], file: &str, edits: &[(u32, u32, String)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut cursor = 0usize;
    for (s, e, replacement) in edits {
        let (s, e) = (*s as usize, *e as usize);
        if s > e {
            return Err(format!(
                "invalid fix edit on {file}: start offset {s} exceeds end offset {e}"
            ));
        }
        if s < cursor {
            return Err(format!(
                "invalid fix edit on {file}: overlapping or out-of-order range {s}..{e}"
            ));
        }
        if e > bytes.len() {
            return Err(format!("{file} changed since it was read; run again"));
        }
        out.extend_from_slice(&bytes[cursor..s]);
        out.extend_from_slice(replacement.as_bytes());
        cursor = e;
    }
    out.extend_from_slice(&bytes[cursor..]);
    Ok(out)
}

/// Apply the eligible fixes of `violations`, in order. A fix is applied whole or not at all: when
/// one of its edits overlaps an edit already accepted, its violation stays and the next pass
/// repairs it. Each file is written (or deleted) at most once.
#[cfg(test)]
pub fn apply(root: &Path, violations: Vec<Violation>, opts: FixOptions) -> Result<Applied, String> {
    apply_where(root, violations, opts, |_| true)
}

/// Like [`apply`], but only applies fixes whose target file satisfies `allow_file`.
pub fn apply_where(
    root: &Path,
    violations: Vec<Violation>,
    opts: FixOptions,
    mut allow_file: impl FnMut(&str) -> bool,
) -> Result<Applied, String> {
    // Accepted edits per normalized file path, kept sorted by start offset and non-overlapping.
    let mut accepted: FxHashMap<String, Edits> = FxHashMap::default();
    let mut planned_deletes: FxHashSet<String> = FxHashSet::default();
    let mut eligible: Vec<(usize, Violation, String)> = Vec::new();
    let (mut remaining, mut fixed) = (vec![], vec![]);
    for (idx, v) in violations.into_iter().enumerate() {
        let Some(fix) = &v.fix else {
            remaining.push((idx, v));
            continue;
        };
        if fix.kind == FixKind::Dangerous && !opts.dangerous {
            remaining.push((idx, v));
            continue;
        }
        if !fix.delete_file && fix.edits.is_empty() {
            remaining.push((idx, v));
            continue;
        }
        let Some(norm) = normalize_rel_target(&fix.file) else {
            return Err(format!(
                "refusing to fix path outside project root: {}",
                fix.file
            ));
        };
        if !allow_file(&norm) {
            remaining.push((idx, v));
            continue;
        }
        if fix.delete_file {
            planned_deletes.insert(norm.clone());
        }
        eligible.push((idx, v, norm));
    }

    let mut deleted: FxHashSet<String> = FxHashSet::default();
    for (idx, v, norm) in eligible {
        let fix = v.fix.as_ref().expect("eligible violation has a fix");
        if fix.delete_file {
            if deleted.insert(norm) {
                fixed.push((idx, v));
            } else {
                remaining.push((idx, v));
            }
            continue;
        }
        // Skip text edits to files scheduled for deletion in this pass.
        if planned_deletes.contains(&norm) {
            remaining.push((idx, v));
            continue;
        }
        let taken = accepted.get(&norm);
        let clashes = fix.edits.iter().enumerate().any(|(i, &(s, e, _))| {
            let overlaps_taken = taken.is_some_and(|t| {
                let pos = t.partition_point(|&(s2, _, _)| s2 < e);
                pos > 0 && s < t[pos - 1].1
            });
            overlaps_taken
                || fix
                    .edits
                    .iter()
                    .enumerate()
                    .any(|(j, &(s2, e2, _))| i != j && s < e2 && s2 < e)
        });
        if clashes {
            remaining.push((idx, v));
        } else {
            let entry = accepted.entry(norm).or_default();
            for edit in &fix.edits {
                let pos = entry.partition_point(|&(s2, _, _)| s2 < edit.0);
                entry.insert(pos, edit.clone());
            }
            fixed.push((idx, v));
        }
    }

    let mut files: Vec<_> = accepted.into_iter().collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut modified_files: FxHashSet<String> = FxHashSet::default();
    let mut skipped_files: FxHashSet<String> = FxHashSet::default();
    for (file, edits) in files {
        let path = root.join(&file);
        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {file}: {e}"))?;
        let has_bom = bytes.starts_with(UTF8_BOM);
        let mut out = apply_edits(&bytes, &file, &edits)?;
        if has_bom && !out.starts_with(UTF8_BOM) {
            let mut with_bom = Vec::with_capacity(UTF8_BOM.len() + out.len());
            with_bom.extend_from_slice(UTF8_BOM);
            with_bom.extend_from_slice(&out);
            out = with_bom;
        }
        // When `--baseline --fix` filters out a subset of `unused-packages` edits in a section
        // where every dependency was unused, applying only a subset can leave a stray/missing
        // comma. Recompute comma-removal ranges from the post-baseline violation subset.
        if Path::new(&file)
            .file_name()
            .is_some_and(|n| n == "package.json")
            && serde_json::from_slice::<serde::de::IgnoredAny>(strip_bom(&out)).is_err()
        {
            let pkg_details: Vec<&str> = fixed
                .iter()
                .filter(|(_, v)| {
                    v.rule == "unused-packages"
                        && v.fix
                            .as_ref()
                            .and_then(|f| normalize_rel_target(&f.file))
                            .is_some_and(|n| n == file)
                })
                .filter_map(|(_, v)| v.detail.as_deref())
                .collect();
            let recomputed = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| recompute_package_json_edits(text, &pkg_details))
                .and_then(|new_edits| apply_edits(&bytes, &file, &new_edits).ok())
                .map(|mut new_out| {
                    if has_bom && !new_out.starts_with(UTF8_BOM) {
                        let mut with_bom = Vec::with_capacity(UTF8_BOM.len() + new_out.len());
                        with_bom.extend_from_slice(UTF8_BOM);
                        with_bom.extend_from_slice(&new_out);
                        new_out = with_bom;
                    }
                    new_out
                })
                .filter(|new_out| {
                    serde_json::from_slice::<serde::de::IgnoredAny>(strip_bom(new_out)).is_ok()
                });
            if let Some(new_out) = recomputed {
                out = new_out;
            } else {
                skipped_files.insert(file);
                continue;
            }
        }
        if !opts.dry_run {
            std::fs::write(&path, out).map_err(|e| format!("cannot write {file}: {e}"))?;
        }
        modified_files.insert(file);
    }
    if !opts.dry_run {
        let mut to_delete: Vec<&String> = deleted.iter().collect();
        to_delete.sort();
        for file in to_delete {
            let path = root.join(file);
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| format!("cannot remove {file}: {e}"))?;
            }
        }
    }
    if !skipped_files.is_empty() {
        let mut kept_fixed = Vec::with_capacity(fixed.len());
        for (idx, v) in fixed {
            if v.fix
                .as_ref()
                .and_then(|f| normalize_rel_target(&f.file))
                .is_some_and(|n| skipped_files.contains(&n))
            {
                remaining.push((idx, v));
            } else {
                kept_fixed.push((idx, v));
            }
        }
        fixed = kept_fixed;
    }
    remaining.sort_unstable_by_key(|(idx, _)| *idx);
    Ok(Applied {
        remaining: remaining.into_iter().map(|(_, v)| v).collect(),
        fixed: fixed.into_iter().map(|(_, v)| v).collect(),
        modified_files,
        deleted_files: deleted,
    })
}

#[cfg(test)]
mod tests {
    use oxcruise_core::{Fix, ModuleId, ViolationLevel};

    use super::*;

    fn violation(file: &str, edits: &[(u32, u32)]) -> Violation {
        let mut v = Violation::module("r", ViolationLevel::Error, ModuleId(0), "m".into());
        v.fix = Some(Fix::safe(
            file.into(),
            edits.iter().map(|&(s, e)| (s, e, String::new())).collect(),
        ));
        v
    }

    #[test]
    fn edits_apply_back_to_front_and_overlaps_wait_for_the_next_run() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "0123456789").unwrap();
        std::fs::write(dir.join("b.ts"), "abcdef").unwrap();
        let mut plain = Violation::module("r", ViolationLevel::Warn, ModuleId(0), "no fix".into());
        plain.fix = None;
        let applied = apply(
            &dir,
            vec![
                violation("a.ts", &[(6, 8)]),
                violation("a.ts", &[(1, 3)]),
                violation("a.ts", &[(2, 4)]), // overlaps the previous one
                violation("b.ts", &[(0, 1), (4, 6)]),
                plain,
            ],
            FixOptions::default(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.ts")).unwrap(), "034589");
        assert_eq!(std::fs::read_to_string(dir.join("b.ts")).unwrap(), "bcd");
        assert_eq!(applied.fixed.len(), 3);
        assert_eq!(applied.remaining.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dry_run_and_dangerous_flags_gate_writes_and_deletions() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-opts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(dir.join("dead.ts"), "export const y = 2;\n").unwrap();

        let mut del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(1),
            "unused".into(),
        );
        del.fix = Some(Fix::delete_file("dead.ts".into()));

        // Plain --fix: skips dangerous delete, applies safe edit? Test dry_run first:
        let dry = apply(
            &dir,
            vec![violation("a.ts", &[(0, 7)]), del.clone()],
            FixOptions {
                dry_run: true,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(dry.fixed.len(), 2);
        assert_eq!(dry.remaining.len(), 0);
        // Nothing touched on disk.
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ts")).unwrap(),
            "export const x = 1;\n"
        );
        assert!(dir.join("dead.ts").exists());

        // Safe --fix: skips dangerous delete.
        let safe = apply(&dir, vec![del.clone()], FixOptions::default()).unwrap();
        assert_eq!(safe.fixed.len(), 0);
        assert_eq!(safe.remaining.len(), 1);
        assert!(dir.join("dead.ts").exists());

        // --fix-dangerously: deletes dead.ts.
        let dang = apply(
            &dir,
            vec![del],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(dang.fixed.len(), 1);
        assert!(!dir.join("dead.ts").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_non_deletion_fixes_and_disallowed_targets_stay_remaining() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-filter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(dir.join("b.ts"), "export const y = 2;\n").unwrap();

        let empty_fix = violation("a.ts", &[]);
        let mut disallowed_del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(1),
            "unused".into(),
        );
        disallowed_del.fix = Some(Fix::delete_file("b.ts".into()));

        let applied = apply_where(
            &dir,
            vec![
                empty_fix,
                violation("b.ts", &[(0, 7)]),
                disallowed_del,
                violation("a.ts", &[(0, 7)]),
            ],
            FixOptions {
                dry_run: false,
                dangerous: true,
            },
            |file| file == "a.ts",
        )
        .unwrap();

        assert_eq!(applied.fixed.len(), 1);
        assert_eq!(applied.remaining.len(), 3);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.ts")).unwrap(),
            "const x = 1;\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("b.ts")).unwrap(),
            "export const y = 2;\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_paths_outside_project_root_and_prioritizes_deletes() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-safety-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dead.ts"), "export const y = 2;\n").unwrap();

        // Traversal and absolute paths are rejected for both edits and deletions.
        for bad in ["../escape.ts", "/tmp/abs-escape.ts"] {
            let err_edit = apply(&dir, vec![violation(bad, &[(0, 1)])], FixOptions::default())
                .err()
                .expect("must reject edit outside root");
            assert!(err_edit.contains("outside project root"), "{err_edit}");

            let mut bad_del =
                Violation::module("acme/del", ViolationLevel::Error, ModuleId(0), "bad".into());
            bad_del.fix = Some(Fix::delete_file(bad.into()));
            let err_del = apply(
                &dir,
                vec![bad_del],
                FixOptions {
                    dry_run: true,
                    dangerous: true,
                },
            )
            .err()
            .expect("must reject delete outside root");
            assert!(err_del.contains("outside project root"), "{err_del}");
        }

        // Delete takes priority even when an edit on the same file appears earlier.
        let mut del = Violation::module(
            "unused-modules",
            ViolationLevel::Warn,
            ModuleId(0),
            "unused".into(),
        );
        del.fix = Some(Fix::delete_file("dead.ts".into()));
        let applied = apply(
            &dir,
            vec![violation("./dead.ts", &[(0, 7)]), del],
            FixOptions {
                dry_run: true,
                dangerous: true,
            },
        )
        .unwrap();
        assert_eq!(applied.fixed.len(), 1);
        assert_eq!(applied.fixed[0].rule, "unused-modules");
        assert!(applied.deleted_files.contains("dead.ts"));

        // Inverted edit ranges (`start > end`) return an error instead of panicking.
        let inv = apply(
            &dir,
            vec![violation("dead.ts", &[(5, 2)])],
            FixOptions::default(),
        )
        .err()
        .expect("must reject inverted edit");
        assert!(inv.contains("start offset 5 exceeds end offset 2"), "{inv}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preserves_utf8_bom_on_package_json_and_source_fixes() {
        let dir = std::env::temp_dir().join(format!("oxcruise-fix-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pkg_text = "\u{FEFF}{\n  \"dependencies\": {\n    \"keep\": \"^1\",\n    \"dead\": \"^1\"\n  }\n}\n";
        std::fs::write(dir.join("package.json"), pkg_text).unwrap();
        let members = oxcruise_resolve::scan_dependency_members(pkg_text);
        assert_eq!(members.len(), 2);
        let keep_end = members[0].3 as u32;
        let dead_end = members[1].3 as u32;

        let mut pkg_v = Violation::module(
            "unused-packages",
            ViolationLevel::Error,
            ModuleId(0),
            "unused".into(),
        );
        pkg_v.detail = Some(std::borrow::Cow::Borrowed("dependencies:dead"));
        pkg_v.fix = Some(Fix::safe(
            "package.json".into(),
            vec![(keep_end, dead_end, String::new())],
        ));

        let ts_text = "\u{FEFF}export const x = 1;\n";
        std::fs::write(dir.join("a.ts"), ts_text).unwrap();
        let ts_v = violation("a.ts", &[(3, 10)]);

        let applied = apply(&dir, vec![pkg_v, ts_v], FixOptions::default()).unwrap();
        assert_eq!(applied.fixed.len(), 2);
        assert!(applied.remaining.is_empty());

        let pkg_after = std::fs::read(dir.join("package.json")).unwrap();
        assert!(pkg_after.starts_with(UTF8_BOM));
        let parsed: serde_json::Value =
            serde_json::from_slice(strip_bom(&pkg_after)).expect("valid JSON");
        assert!(parsed["dependencies"].get("keep").is_some());
        assert!(parsed["dependencies"].get("dead").is_none());

        let ts_after = std::fs::read(dir.join("a.ts")).unwrap();
        assert_eq!(ts_after, b"\xEF\xBB\xBFconst x = 1;\n");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
