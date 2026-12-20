//! Reading, writing and applying violation baselines (`--baseline` / `--write-baseline`).

use std::path::{Path, PathBuf};

use oxcruise_core::{Graph, Violation};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

pub const BASELINE_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineFile {
    version: u32,
    violations: Vec<String>,
}

/// Loaded baseline keys, sorted and indexed for zero-clone reuse across passes.
#[derive(Debug, Clone, Default)]
pub struct Baseline {
    sorted_keys: Vec<String>,
    index: FxHashMap<String, usize>,
}

/// Result of filtering a run's violations against a [`Baseline`].
pub struct Applied {
    /// Violations not present in the baseline (in their original sorted order).
    pub remaining: Vec<Violation>,
    /// How many violations matched a baseline entry and were hidden.
    pub baselined: usize,
    /// Sorted baseline keys that matched no violation in this run.
    pub stale: Vec<String>,
}

/// Resolve a baseline file path against `cwd`.
pub fn resolve_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

impl Baseline {
    /// Read and validate a baseline file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                return Err(match e.kind() {
                    std::io::ErrorKind::NotFound => {
                        format!("baseline file {} does not exist", path.display())
                    }
                    std::io::ErrorKind::IsADirectory => {
                        format!("baseline path {} is not a file", path.display())
                    }
                    _ if path.is_dir() => {
                        format!("baseline path {} is not a file", path.display())
                    }
                    _ => format!("cannot read baseline file {}: {e}", path.display()),
                });
            }
        };
        let file: BaselineFile = serde_json::from_str(&text)
            .map_err(|e| format!("invalid baseline file {}: {e}", path.display()))?;
        if file.version != BASELINE_VERSION {
            return Err(format!(
                "unsupported baseline version {} in {} (expected {BASELINE_VERSION})",
                file.version,
                path.display()
            ));
        }
        let mut sorted_keys = file.violations;
        sorted_keys.sort_unstable();
        sorted_keys.dedup();
        let mut index = FxHashMap::with_capacity_and_hasher(sorted_keys.len(), Default::default());
        for (i, key) in sorted_keys.iter().enumerate() {
            index.insert(key.clone(), i);
        }
        Ok(Self { sorted_keys, index })
    }

    /// Write a sorted, deduplicated baseline file from `violations`. Returns the number of
    /// unique entries written.
    pub fn write(path: &Path, graph: &Graph, violations: &[Violation]) -> Result<usize, String> {
        let mut keys: Vec<String> = Vec::with_capacity(violations.len());
        keys.extend(violations.iter().map(|v| v.baseline_key(graph)));
        keys.sort_unstable();
        keys.dedup();
        let count = keys.len();
        let file = BaselineFile {
            version: BASELINE_VERSION,
            violations: keys,
        };
        let mut json = serde_json::to_string_pretty(&file)
            .map_err(|e| format!("cannot serialize baseline: {e}"))?;
        json.push('\n');
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "cannot create directory for baseline {}: {e}",
                    path.display()
                )
            })?;
        }
        std::fs::write(path, json)
            .map_err(|e| format!("cannot write baseline file {}: {e}", path.display()))?;
        Ok(count)
    }

    /// Filter `violations` against this baseline without cloning the loaded key map.
    pub fn apply(&self, graph: &Graph, violations: Vec<Violation>) -> Applied {
        let mut remaining = Vec::with_capacity(violations.len());
        let mut baselined = 0;
        let mut matched = vec![false; self.sorted_keys.len()];
        let mut key_buf = String::new();
        for v in violations {
            v.write_baseline_key(graph, &mut key_buf);
            if let Some(&idx) = self.index.get(key_buf.as_str()) {
                matched[idx] = true;
                baselined += 1;
            } else {
                remaining.push(v);
            }
        }
        let stale: Vec<String> = self
            .sorted_keys
            .iter()
            .zip(matched)
            .filter(|&(_, seen)| !seen)
            .map(|(k, _)| k.clone())
            .collect();
        Applied {
            remaining,
            baselined,
            stale,
        }
    }

    /// Remove stale entries from an existing baseline file without adding any new violations.
    /// Returns `(kept, removed)`.
    pub fn prune(
        path: &Path,
        graph: &Graph,
        violations: &[Violation],
    ) -> Result<(usize, usize), String> {
        let loaded = Self::load(path)?;
        let total = loaded.sorted_keys.len();
        let mut matched = vec![false; total];
        let mut key_buf = String::new();
        for v in violations {
            v.write_baseline_key(graph, &mut key_buf);
            if let Some(&idx) = loaded.index.get(key_buf.as_str()) {
                matched[idx] = true;
            }
        }
        let kept: Vec<String> = loaded
            .sorted_keys
            .into_iter()
            .zip(matched)
            .filter_map(|(k, seen)| seen.then_some(k))
            .collect();
        let kept_count = kept.len();
        let removed = total - kept_count;
        let file = BaselineFile {
            version: BASELINE_VERSION,
            violations: kept,
        };
        let mut json = serde_json::to_string_pretty(&file)
            .map_err(|e| format!("cannot serialize baseline: {e}"))?;
        json.push('\n');
        std::fs::write(path, json)
            .map_err(|e| format!("cannot write baseline file {}: {e}", path.display()))?;
        Ok((kept_count, removed))
    }
}

#[cfg(test)]
mod tests {
    use oxcruise_core::{Module, ModuleId, ModuleKind, ViolationLevel};
    use tempfile::tempdir;

    use super::*;

    fn sample_graph() -> Graph {
        Graph::build(
            vec![
                Module::new("src/a.ts", ModuleKind::Local),
                Module::new("src/b.ts", ModuleKind::Local),
                Module::new("src/c.ts", ModuleKind::Local),
            ],
            vec![],
        )
    }

    fn v_mod(rule: &str, m: ModuleId) -> Violation {
        Violation::module(rule, ViolationLevel::Error, m, "msg".into())
    }

    #[test]
    fn load_rejects_missing_invalid_unknown_field_and_wrong_version() {
        let dir = tempdir().unwrap();

        let err = Baseline::load(&dir.path().join("missing.json")).unwrap_err();
        assert!(err.contains("does not exist"), "{err}");

        let err = Baseline::load(dir.path()).unwrap_err();
        assert!(err.contains("is not a file"), "{err}");

        let bad_json = dir.path().join("bad.json");
        std::fs::write(&bad_json, "{ not json").unwrap();
        let err = Baseline::load(&bad_json).unwrap_err();
        assert!(err.contains("invalid baseline file"), "{err}");

        let unknown_field = dir.path().join("unknown.json");
        std::fs::write(
            &unknown_field,
            r#"{"version": 1, "violations": [], "extra": true}"#,
        )
        .unwrap();
        let err = Baseline::load(&unknown_field).unwrap_err();
        assert!(err.contains("unknown field"), "{err}");

        let wrong_ver = dir.path().join("v2.json");
        std::fs::write(&wrong_ver, r#"{"version": 2, "violations": []}"#).unwrap();
        let err = Baseline::load(&wrong_ver).unwrap_err();
        assert!(err.contains("unsupported baseline version 2"), "{err}");

        // Duplicates from a git merge load cleanly and deduplicate.
        let dupes = dir.path().join("dupes.json");
        std::fs::write(
            &dupes,
            r#"{"version": 1, "violations": ["unused-modules:src/b.ts", "unused-modules:src/a.ts", "unused-modules:src/b.ts"]}"#,
        )
        .unwrap();
        let b = Baseline::load(&dupes).unwrap();
        assert_eq!(b.sorted_keys.len(), 2);
    }

    #[test]
    fn write_creates_parent_dirs_sorts_deduplicates_and_round_trips() {
        let dir = tempdir().unwrap();
        let g = sample_graph();
        let ma = g.find("src/a.ts").unwrap();
        let mb = g.find("src/b.ts").unwrap();

        let target = dir.path().join("nested/dir/oxcruise-baseline.json");
        let count = Baseline::write(
            &target,
            &g,
            &[
                v_mod("unused-modules", mb),
                v_mod("unused-modules", ma),
                v_mod("unused-modules", mb),
            ],
        )
        .unwrap();
        assert_eq!(count, 2);

        let raw = std::fs::read_to_string(&target).unwrap();
        assert!(raw.ends_with('\n'));
        assert_eq!(
            raw,
            "{\n  \"version\": 1,\n  \"violations\": [\n    \"unused-modules:src/a.ts\",\n    \"unused-modules:src/b.ts\"\n  ]\n}\n"
        );

        let loaded = Baseline::load(&target).unwrap();
        let applied = loaded.apply(&g, vec![v_mod("unused-modules", ma)]);
        assert!(applied.remaining.is_empty());
        assert_eq!(applied.baselined, 1);
        assert_eq!(applied.stale, vec!["unused-modules:src/b.ts"]);
    }

    #[test]
    fn apply_splits_new_matched_duplicate_and_stale() {
        let g = sample_graph();
        let ma = g.find("src/a.ts").unwrap();
        let mb = g.find("src/b.ts").unwrap();

        let sorted_keys = vec![
            "unused-modules:src/a.ts".to_string(),
            "unused-modules:src/c.ts".to_string(),
        ];
        let index = sorted_keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect();
        let baseline = Baseline { sorted_keys, index };

        let applied = baseline.apply(
            &g,
            vec![
                v_mod("unused-modules", ma),
                v_mod("unused-modules", ma),
                v_mod("unused-modules", mb),
            ],
        );
        assert_eq!(applied.baselined, 2);
        assert_eq!(applied.remaining.len(), 1);
        assert_eq!(applied.remaining[0].from, mb);
        assert_eq!(applied.stale, vec!["unused-modules:src/c.ts"]);
    }
}
