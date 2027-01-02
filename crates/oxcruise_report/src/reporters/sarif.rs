use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::{self, Write};

use oxcruise_core::ViolationLevel;
use serde::Serialize;

use super::ChunkedWriter;
use crate::{CruiseResult, CycleHop, ViolationOut};

const SARIF_SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";
const SARIF_VERSION: &str = "2.1.0";

/// RFC 3986 percent-encoding for SARIF `artifactLocation.uri` relative file paths.
/// Zero-allocation fast path when every byte is unreserved (`A-Za-z0-9-._~`) or `/`.
fn encode_sarif_uri(path: &str) -> Cow<'_, str> {
    #[inline]
    fn is_safe(b: u8) -> bool {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
    }
    if path.bytes().all(is_safe) {
        return Cow::Borrowed(path);
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len() + 8);
    for b in path.bytes() {
        if is_safe(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    Cow::Owned(out)
}

#[derive(Serialize)]
struct SarifDoc<'a> {
    #[serde(rename = "$schema")]
    schema: &'static str,
    version: &'static str,
    runs: [SarifRun<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRun<'a> {
    tool: SarifTool<'a>,
    column_kind: &'static str,
    results: SarifResults<'a>,
}

#[derive(Serialize)]
struct SarifTool<'a> {
    driver: SarifDriver<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifDriver<'a> {
    name: &'static str,
    version: &'static str,
    information_uri: &'static str,
    rules: SarifRules<'a>,
}

struct SarifRules<'a> {
    ids: &'a BTreeSet<&'a str>,
    known_builtins: &'a [String],
}

impl Serialize for SarifRules<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.ids.len()))?;
        for &id in self.ids {
            let is_builtin = self.known_builtins.iter().any(|name| name == id);
            let help_uri = is_builtin.then(|| format!("https://oxcruise.dev/reference/rules/{id}"));
            seq.serialize_element(&SarifRule { id, help_uri })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRule<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    help_uri: Option<String>,
}

struct SarifResults<'a>(&'a [ViolationOut]);

impl Serialize for SarifResults<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for v in self.0 {
            seq.serialize_element(&SarifResult::from_violation(v))?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifResult<'a> {
    rule_id: &'a str,
    level: &'static str,
    message: SarifMessage<'a>,
    locations: [SarifLocation<'a>; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    related_locations: Option<SarifRelatedLocations<'a>>,
}

impl<'a> SarifResult<'a> {
    fn from_violation(v: &'a ViolationOut) -> Self {
        let level = match v.level {
            ViolationLevel::Error => "error",
            ViolationLevel::Warn => "warning",
        };
        let region = v.line.filter(|&l| l >= 1).map(|start_line| {
            let start_column = v.col.filter(|&c| c >= 1);
            let end_line = v.end_line.filter(|&el| el >= start_line);
            let end_column = v.end_col.filter(|&ec| {
                ec >= 1 && (end_line != Some(start_line) || start_column.is_none_or(|sc| ec >= sc))
            });
            SarifRegion {
                start_line,
                start_column,
                end_line,
                end_column,
            }
        });
        Self {
            rule_id: &v.rule,
            level,
            message: SarifMessage {
                text: Cow::Borrowed(&v.message),
            },
            locations: [SarifLocation {
                physical_location: SarifPhysicalLocation {
                    artifact_location: SarifArtifactLocation {
                        uri: encode_sarif_uri(&v.from),
                    },
                    region,
                },
            }],
            related_locations: (!v.path.is_empty()).then_some(SarifRelatedLocations(&v.path)),
        }
    }
}

#[derive(Serialize)]
struct SarifMessage<'a> {
    text: Cow<'a, str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifLocation<'a> {
    physical_location: SarifPhysicalLocation<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifPhysicalLocation<'a> {
    artifact_location: SarifArtifactLocation<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<SarifRegion>,
}

#[derive(Serialize)]
struct SarifArtifactLocation<'a> {
    uri: Cow<'a, str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRegion {
    start_line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_column: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_column: Option<u32>,
}

struct SarifRelatedLocations<'a>(&'a [CycleHop]);

impl Serialize for SarifRelatedLocations<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for (idx, hop) in self.0.iter().enumerate() {
            seq.serialize_element(&SarifRelatedLocation {
                id: idx + 1,
                physical_location: SarifPhysicalLocation {
                    artifact_location: SarifArtifactLocation {
                        uri: encode_sarif_uri(&hop.module),
                    },
                    region: None,
                },
                message: SarifMessage {
                    text: Cow::Owned(format!("step {}: {}", idx + 1, hop.module)),
                },
            })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifRelatedLocation<'a> {
    id: usize,
    physical_location: SarifPhysicalLocation<'a>,
    message: SarifMessage<'a>,
}

pub(crate) fn render(
    result: &CruiseResult,
    known_builtins: &[String],
    out: &mut dyn Write,
) -> io::Result<()> {
    render_violations(&result.violations, known_builtins, out)
}

pub(crate) fn render_violations(
    violations: &[ViolationOut],
    known_builtins: &[String],
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut rule_ids: BTreeSet<&str> = BTreeSet::new();
    for v in violations {
        rule_ids.insert(v.rule.as_str());
    }

    let doc = SarifDoc {
        schema: SARIF_SCHEMA,
        version: SARIF_VERSION,
        runs: [SarifRun {
            tool: SarifTool {
                driver: SarifDriver {
                    name: "oxcruise",
                    version: env!("CARGO_PKG_VERSION"),
                    information_uri: "https://oxcruise.dev",
                    rules: SarifRules {
                        ids: &rule_ids,
                        known_builtins,
                    },
                },
            },
            column_kind: "unicodeCodePoints",
            results: SarifResults(violations),
        }],
    };

    let mut w = ChunkedWriter::new(out);
    serde_json::to_writer_pretty(&mut w, &doc).map_err(io::Error::from)?;
    w.write_all(b"\n")?;
    w.finish()
}

#[cfg(test)]
mod tests {
    use oxcruise_core::DepKinds;
    use serde_json::Value;

    use super::*;
    use crate::ViolationKind;

    #[test]
    fn emits_valid_sarif_2_1_0() {
        let v = ViolationOut {
            kind: ViolationKind::Cycle,
            rule: "circular-dependencies".into(),
            level: ViolationLevel::Error,
            from: "src/a.ts".into(),
            to: Some("src/b.ts".into()),
            message: "circular dependency: src/a.ts -> src/b.ts -> src/a.ts".into(),
            line: Some(1),
            col: Some(8),
            end_line: Some(1),
            end_col: Some(13),
            path: vec![
                CycleHop {
                    module: "src/a.ts".into(),
                    kinds: DepKinds::IMPORT,
                },
                CycleHop {
                    module: "src/b.ts".into(),
                    kinds: DepKinds::IMPORT,
                },
            ],
        };
        let mut buf = Vec::new();
        render_violations(&[v], &[], &mut buf).unwrap();
        let parsed: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["version"], "2.1.0");
        assert_eq!(parsed["runs"][0]["columnKind"], "unicodeCodePoints");
        assert_eq!(parsed["runs"][0]["tool"]["driver"]["name"], "oxcruise");
        assert_eq!(
            parsed["runs"][0]["tool"]["driver"]["rules"][0]["id"],
            "circular-dependencies"
        );
        assert_eq!(
            parsed["runs"][0]["results"][0]["relatedLocations"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn percent_encodes_sarif_artifact_uris() {
        assert!(matches!(
            encode_sarif_uri("src/app/index.ts"),
            Cow::Borrowed("src/app/index.ts")
        ));
        assert_eq!(
            encode_sarif_uri("app/blog/[slug]/page.tsx"),
            "app/blog/%5Bslug%5D/page.tsx"
        );
        assert_eq!(
            encode_sarif_uri("src/my file#1?a=100%.ts"),
            "src/my%20file%231%3Fa%3D100%25.ts"
        );

        let v = ViolationOut {
            kind: ViolationKind::Module,
            rule: "unused-modules".into(),
            level: ViolationLevel::Warn,
            from: "app/blog/[slug]/page.tsx".into(),
            to: None,
            message: "unused module".into(),
            line: None,
            col: None,
            end_line: None,
            end_col: None,
            path: vec![CycleHop {
                module: "app/[...rest]/x y.ts".into(),
                kinds: DepKinds::IMPORT,
            }],
        };
        let mut buf = Vec::new();
        render_violations(&[v], &[], &mut buf).unwrap();
        let parsed: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(
            parsed["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "app/blog/%5Bslug%5D/page.tsx"
        );
        assert_eq!(
            parsed["runs"][0]["results"][0]["relatedLocations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "app/%5B...rest%5D/x%20y.ts"
        );
    }

    #[test]
    fn omits_invalid_zero_regions_and_unknown_rule_help_uris() {
        let zero_line = ViolationOut {
            kind: ViolationKind::Module,
            rule: "no-app-to-db".into(),
            level: ViolationLevel::Error,
            from: "src/a.ts".into(),
            to: None,
            message: "forbidden".into(),
            line: Some(0),
            col: Some(0),
            end_line: Some(0),
            end_col: Some(0),
            path: vec![],
        };
        let zero_col = ViolationOut {
            kind: ViolationKind::Module,
            rule: "circular-dependencies".into(),
            level: ViolationLevel::Error,
            from: "src/b.ts".into(),
            to: None,
            message: "cycle".into(),
            line: Some(5),
            col: Some(0),
            end_line: Some(5),
            end_col: Some(0),
            path: vec![],
        };
        let builtins = vec!["circular-dependencies".to_string()];
        let mut buf = Vec::new();
        render_violations(&[zero_line, zero_col], &builtins, &mut buf).unwrap();
        let parsed: Value = serde_json::from_slice(&buf).unwrap();
        let rules = parsed["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .unwrap();
        let builtin = rules
            .iter()
            .find(|r| r["id"] == "circular-dependencies")
            .unwrap();
        let custom = rules.iter().find(|r| r["id"] == "no-app-to-db").unwrap();
        assert!(builtin["helpUri"].as_str().is_some());
        assert!(custom.get("helpUri").is_none());

        let results = parsed["runs"][0]["results"].as_array().unwrap();
        assert!(
            results[0]["locations"][0]["physicalLocation"]
                .get("region")
                .is_none()
        );
        let region1 = &results[1]["locations"][0]["physicalLocation"]["region"];
        assert_eq!(region1["startLine"], 5);
        assert!(region1.get("startColumn").is_none());
        assert_eq!(region1["endLine"], 5);
        assert!(region1.get("endColumn").is_none());
    }
}
