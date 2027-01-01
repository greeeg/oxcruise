//! Reading, writing and applying violation baselines (`--baseline` / `--write-baseline`).

use std::path::{Path, PathBuf};

use oxcruise_core::{Graph, Violation};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

pub(crate) const BASELINE_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineFile {
    version: u32,
    violations: Vec<String>,
}

/// Loaded baseline keys, sorted and indexed for zero-clone reuse across passes.
#[derive(Debug, Clone, Default)]
pub(crate) struct Baseline {
    sorted_keys: Vec<String>,
    index: FxHashMap<String, usize>,
}

/// Result of filtering a run's violations against a [`Baseline`].
pub(crate) struct Applied {
    /// Violations not present in the baseline (in their original sorted order).
    pub remaining: Vec<Violation>,
    /// How many violations matched a baseline entry and were hidden.
    pub baselined: usize,
    /// Sorted baseline keys that matched no violation in this run.
    pub stale: Vec<String>,
}

/// Resolve a baseline file path against `cwd`.
pub(crate) fn resolve_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

impl Baseline {
    /// Read and validate a baseline file.
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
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
    pub(crate) fn write(
        path: &Path,
        graph: &Graph,
        violations: &[Violation],
    ) -> Result<usize, String> {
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
        crate::fix::write_atomic(path, json.as_bytes())
            .map_err(|e| format!("cannot write baseline file {}: {e}", path.display()))?;
        Ok(count)
    }

    /// Match `v` against this baseline, falling back to the legacy (pre-discriminator) v1 key
    /// when a `Subject::Module` violation carries a `:detail` suffix.
    fn lookup(&self, graph: &Graph, v: &Violation, key_buf: &mut String) -> Option<usize> {
        let legacy_len = v.write_baseline_key_with_legacy(graph, key_buf);
        self.index
            .get(key_buf.as_str())
            .copied()
            .or_else(|| legacy_len.and_then(|n| self.index.get(&key_buf[..n]).copied()))
    }

    /// Filter `violations` against this baseline without cloning the loaded key map.
    pub(crate) fn apply(&self, graph: &Graph, violations: Vec<Violation>) -> Applied {
        let mut remaining = Vec::with_capacity(violations.len());
        let mut baselined = 0;
        let mut matched = vec![false; self.sorted_keys.len()];
        let mut key_buf = String::new();
        for v in violations {
            if let Some(idx) = self.lookup(graph, &v, &mut key_buf) {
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
    pub(crate) fn prune(
        path: &Path,
        graph: &Graph,
        violations: &[Violation],
    ) -> Result<(usize, usize), String> {
        let loaded = Self::load(path)?;
        let total = loaded.sorted_keys.len();
        let mut matched = vec![false; total];
        let mut key_buf = String::new();
        for v in violations {
            if let Some(idx) = loaded.lookup(graph, v, &mut key_buf) {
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
        crate::fix::write_atomic(path, json.as_bytes())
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

    #[test]
    fn legacy_v1_keys_match_during_apply_and_prune() {
        let dir = tempdir().unwrap();
        let g = sample_graph();
        let ma = g.find("src/a.ts").unwrap();
        let mb = g.find("src/b.ts").unwrap();

        let path = dir.path().join("legacy-v1.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "violations": [
                    "coupling:src/a.ts",
                    "coupling:src/b.ts:max-fan-out",
                    "coupling:src/c.ts"
                ]
            })
            .to_string(),
        )
        .unwrap();

        let mut a_fan_out = v_mod("coupling", ma);
        a_fan_out.detail = Some("max-fan-out".into());
        let mut b_fan_out = v_mod("coupling", mb);
        b_fan_out.detail = Some("max-fan-out".into());
        let mut b_fan_in = v_mod("coupling", mb);
        b_fan_in.detail = Some("max-fan-in".into());

        let loaded = Baseline::load(&path).unwrap();
        let applied = loaded.apply(
            &g,
            vec![a_fan_out.clone(), b_fan_out.clone(), b_fan_in.clone()],
        );
        // `coupling:src/a.ts` matches `a_fan_out` via legacy fallback;
        // `coupling:src/b.ts:max-fan-out` matches `b_fan_out` but NOT `b_fan_in`;
        // `coupling:src/c.ts` matches nothing and is stale.
        assert_eq!(applied.baselined, 2);
        assert_eq!(applied.remaining.len(), 1);
        assert_eq!(applied.remaining[0].from, mb);
        assert_eq!(applied.remaining[0].detail.as_deref(), Some("max-fan-in"));
        assert_eq!(applied.stale, vec!["coupling:src/c.ts"]);

        let (kept, removed) =
            Baseline::prune(&path, &g, &[a_fan_out, b_fan_out, b_fan_in]).unwrap();
        assert_eq!((kept, removed), (2, 1));
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            after["violations"],
            serde_json::json!(["coupling:src/a.ts", "coupling:src/b.ts:max-fan-out"])
        );
    }
}
