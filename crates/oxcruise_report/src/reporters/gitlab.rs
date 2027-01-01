use std::io::{self, Write};

use oxcruise_core::ViolationLevel;
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde::ser::{SerializeSeq, Serializer as _};

use super::ChunkedWriter;
use crate::{CruiseResult, ViolationOut};

#[derive(Serialize)]
struct GitLabIssue<'a> {
    description: &'a str,
    check_name: &'a str,
    fingerprint: String,
    severity: &'static str,
    location: GitLabLocation<'a>,
}

#[derive(Serialize)]
struct GitLabLocation<'a> {
    path: &'a str,
    lines: GitLabLines,
}

#[derive(Serialize)]
struct GitLabLines {
    begin: u32,
}

/// Deterministic 64-bit FNV-1a fingerprint (16 lowercase hex chars).
/// Intentionally omits `line` and `col` so line shifts do not churn fingerprints across commits;
/// duplicate violations in the same report are disambiguated by `occurrence`.
fn fingerprint(v: &ViolationOut, occurrence: u32) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(PRIME);
    };
    feed(v.rule.as_bytes());
    feed(v.from.as_bytes());
    if let Some(to) = &v.to {
        feed(to.as_bytes());
    }
    feed(v.message.as_bytes());
    if occurrence > 0 {
        feed(&occurrence.to_le_bytes());
    }
    format!("{hash:016x}")
}

/// GitLab Code Quality JSON report.
pub(super) fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    render_violations(&result.violations, out)
}

pub(super) fn render_violations(
    violations: &[ViolationOut],
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut seen: FxHashMap<(&str, &str, Option<&str>, &str), u32> =
        FxHashMap::with_capacity_and_hasher(violations.len(), Default::default());
    let mut w = ChunkedWriter::new(out);
    let mut ser = serde_json::Serializer::pretty(&mut w);
    let mut seq = ser
        .serialize_seq(Some(violations.len()))
        .map_err(io::Error::from)?;
    for v in violations {
        let key = (
            v.rule.as_str(),
            v.from.as_str(),
            v.to.as_deref(),
            v.message.as_str(),
        );
        let occ = *seen.entry(key).and_modify(|c| *c += 1).or_insert(0);
        let issue = GitLabIssue {
            description: &v.message,
            check_name: &v.rule,
            fingerprint: fingerprint(v, occ),
            severity: match v.level {
                ViolationLevel::Error => "major",
                ViolationLevel::Warn => "minor",
            },
            location: GitLabLocation {
                path: &v.from,
                lines: GitLabLines {
                    begin: v.line.unwrap_or(1).max(1),
                },
            },
        };
        seq.serialize_element(&issue).map_err(io::Error::from)?;
    }
    seq.end().map_err(io::Error::from)?;
    w.write_all(b"\n")?;
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ViolationKind;

    #[test]
    fn renders_valid_gitlab_codequality_json() {
        let vs = vec![ViolationOut {
            rule: "circular-dependencies".into(),
            level: ViolationLevel::Error,
            kind: ViolationKind::Cycle,
            from: "src/a.ts".into(),
            to: Some("src/b.ts".into()),
            line: Some(3),
            col: Some(1),
            end_line: None,
            end_col: None,
            message: "circular dependency".into(),
            path: vec![],
        }];
        let mut buf = vec![];
        render_violations(&vs, &mut buf).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["check_name"], "circular-dependencies");
        assert_eq!(arr[0]["severity"], "major");
        assert_eq!(arr[0]["location"]["path"], "src/a.ts");
        assert_eq!(arr[0]["location"]["lines"]["begin"], 3);
        assert_eq!(arr[0]["fingerprint"].as_str().unwrap().len(), 16);

        // Shifting line/col preserves the fingerprint; duplicate violations get distinct fingerprints.
        let mut shifted = vs[0].clone();
        shifted.line = Some(42);
        shifted.col = Some(9);
        let mut dup_buf = vec![];
        render_violations(&[vs[0].clone(), shifted], &mut dup_buf).unwrap();
        let dup_parsed: serde_json::Value = serde_json::from_slice(&dup_buf).unwrap();
        let dup_arr = dup_parsed.as_array().unwrap();
        assert_eq!(dup_arr[0]["fingerprint"], arr[0]["fingerprint"]);
        assert_ne!(dup_arr[0]["fingerprint"], dup_arr[1]["fingerprint"]);

        let mut single_shifted_buf = vec![];
        render_violations(
            &[ViolationOut {
                line: Some(99),
                col: Some(5),
                ..vs[0].clone()
            }],
            &mut single_shifted_buf,
        )
        .unwrap();
        let shifted_parsed: serde_json::Value =
            serde_json::from_slice(&single_shifted_buf).unwrap();
        assert_eq!(
            shifted_parsed[0]["fingerprint"], arr[0]["fingerprint"],
            "line shift must keep fingerprint stable"
        );
    }
}
