//! `--fix`: apply the repairs that rules attach to their violations.

use std::path::Path;

use oxcruise_core::Violation;
use rustc_hash::{FxHashMap, FxHashSet};

/// A violation list split into what was repaired and what is left.
pub struct Applied {
    pub remaining: Vec<Violation>,
    pub fixed: Vec<Violation>,
}

type Edits = Vec<(u32, u32, String)>;

/// Apply the fixes of `violations`, in order. A fix is applied whole or not at all: when one of
/// its edits overlaps an edit already accepted, its violation stays and a second run repairs it.
/// Each file is written once.
pub fn apply(root: &Path, violations: Vec<Violation>) -> Result<Applied, String> {
    // Accepted edits per file, kept sorted by start offset and non-overlapping.
    let mut accepted: FxHashMap<String, Edits> = FxHashMap::default();
    let (mut remaining, mut fixed) = (vec![], vec![]);
    for (idx, v) in violations.into_iter().enumerate() {
        let Some(fix) = &v.fix else {
            remaining.push((idx, v));
            continue;
        };
        let taken = accepted.get(&fix.file);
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
            let entry = accepted.entry(fix.file.clone()).or_default();
            for edit in &fix.edits {
                let pos = entry.partition_point(|&(s2, _, _)| s2 < edit.0);
                entry.insert(pos, edit.clone());
            }
            fixed.push((idx, v));
        }
    }

    let mut files: Vec<_> = accepted.into_iter().collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut skipped_files: FxHashSet<String> = FxHashSet::default();
    for (file, edits) in files {
        let path = root.join(&file);
        let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {file}: {e}"))?;
        // Single forward pass over sorted, non-overlapping edits (O(S) instead of repeated splices).
        let mut out = Vec::with_capacity(bytes.len());
        let mut cursor = 0usize;
        for (s, e, replacement) in edits {
            let (s, e) = (s as usize, e as usize);
            if e > bytes.len() {
                return Err(format!("{file} changed since it was read; run again"));
            }
            out.extend_from_slice(&bytes[cursor..s]);
            out.extend_from_slice(replacement.as_bytes());
            cursor = e;
        }
        out.extend_from_slice(&bytes[cursor..]);
        // When `--baseline --fix` filters out a subset of `unused-packages` edits in a section
        // where every dependency was unused, applying only a subset can leave a stray/missing
        // comma. Verify the edited `package.json` still parses before writing it.
        if Path::new(&file)
            .file_name()
            .is_some_and(|n| n == "package.json")
            && serde_json::from_slice::<serde::de::IgnoredAny>(&out).is_err()
        {
            skipped_files.insert(file);
            continue;
        }
        std::fs::write(&path, out).map_err(|e| format!("cannot write {file}: {e}"))?;
    }
    if !skipped_files.is_empty() {
        let mut kept_fixed = Vec::with_capacity(fixed.len());
        for (idx, v) in fixed {
            if v.fix
                .as_ref()
                .is_some_and(|f| skipped_files.contains(&f.file))
            {
                remaining.push((idx, v));
            } else {
                kept_fixed.push((idx, v));
            }
        }
        remaining.sort_unstable_by_key(|(idx, _)| *idx);
        fixed = kept_fixed;
    }
    Ok(Applied {
        remaining: remaining.into_iter().map(|(_, v)| v).collect(),
        fixed: fixed.into_iter().map(|(_, v)| v).collect(),
    })
}

#[cfg(test)]
mod tests {
    use oxcruise_core::{Fix, ModuleId, ViolationLevel};

    use super::*;

    fn violation(file: &str, edits: &[(u32, u32)]) -> Violation {
        let mut v = Violation::module("r", ViolationLevel::Error, ModuleId(0), "m".into());
        v.fix = Some(Fix {
            file: file.into(),
            edits: edits.iter().map(|&(s, e)| (s, e, String::new())).collect(),
        });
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
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.ts")).unwrap(), "034589");
        assert_eq!(std::fs::read_to_string(dir.join("b.ts")).unwrap(), "bcd");
        assert_eq!(applied.fixed.len(), 3);
        assert_eq!(applied.remaining.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
