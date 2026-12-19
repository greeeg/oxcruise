use std::io::{self, Write};

use oxcruise_core::ViolationLevel;
use serde::Serialize;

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
fn fingerprint(v: &ViolationOut) -> String {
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
    feed(&v.line.unwrap_or(0).to_le_bytes());
    feed(&v.col.unwrap_or(0).to_le_bytes());
    feed(v.message.as_bytes());
    format!("{hash:016x}")
}

/// GitLab Code Quality JSON report.
pub fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    render_violations(&result.violations, out)
}

pub fn render_violations(violations: &[ViolationOut], out: &mut dyn Write) -> io::Result<()> {
    let issues: Vec<GitLabIssue<'_>> = violations
        .iter()
        .map(|v| GitLabIssue {
            description: &v.message,
            check_name: &v.rule,
            fingerprint: fingerprint(v),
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
        })
        .collect();
    serde_json::to_writer_pretty(&mut *out, &issues).map_err(io::Error::other)?;
    writeln!(out)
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
    }
}
