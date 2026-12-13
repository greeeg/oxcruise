use std::collections::BTreeSet;
use std::io::{self, Write};

use oxcruise_core::ViolationLevel;
use serde_json::{Value, json};

use crate::{CruiseResult, ViolationOut};

const SARIF_SCHEMA: &str = "https://json.schemastore.org/sarif-2.1.0.json";
const SARIF_VERSION: &str = "2.1.0";

pub(crate) fn render(result: &CruiseResult, out: &mut dyn Write) -> io::Result<()> {
    render_violations(&result.violations, out)
}

pub(crate) fn render_violations(
    violations: &[ViolationOut],
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut rule_ids: BTreeSet<&str> = BTreeSet::new();
    for v in violations {
        rule_ids.insert(v.rule.as_str());
    }

    let rules: Vec<Value> = rule_ids
        .iter()
        .map(|id| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), json!(id));
            if !id.contains('/') {
                obj.insert(
                    "helpUri".into(),
                    json!(format!("https://oxcruise.dev/reference/rules/{id}")),
                );
            }
            Value::Object(obj)
        })
        .collect();

    let results: Vec<Value> = violations.iter().map(violation_to_sarif).collect();

    let doc = json!({
        "$schema": SARIF_SCHEMA,
        "version": SARIF_VERSION,
        "runs": [
            {
                "tool": {
                    "driver": {
                        "name": "oxcruise",
                        "version": env!("CARGO_PKG_VERSION"),
                        "informationUri": "https://oxcruise.dev",
                        "rules": rules,
                    }
                },
                "results": results,
            }
        ]
    });

    serde_json::to_writer_pretty(&mut *out, &doc).map_err(io::Error::other)?;
    out.write_all(b"\n")
}

fn violation_to_sarif(v: &ViolationOut) -> Value {
    let level = match v.level {
        ViolationLevel::Error => "error",
        ViolationLevel::Warn => "warning",
    };

    let mut region = serde_json::Map::new();
    if let Some(line) = v.line {
        region.insert("startLine".into(), json!(line));
        if let Some(col) = v.col {
            region.insert("startColumn".into(), json!(col));
        }
    }

    let mut physical = serde_json::Map::new();
    physical.insert("artifactLocation".into(), json!({ "uri": v.from }));
    if !region.is_empty() {
        physical.insert("region".into(), Value::Object(region));
    }

    let mut result = serde_json::Map::new();
    result.insert("ruleId".into(), json!(v.rule));
    result.insert("level".into(), json!(level));
    result.insert("message".into(), json!({ "text": v.message }));
    result.insert(
        "locations".into(),
        json!([{ "physicalLocation": Value::Object(physical) }]),
    );

    if !v.path.is_empty() {
        let related: Vec<Value> = v
            .path
            .iter()
            .enumerate()
            .map(|(idx, hop)| {
                json!({
                    "id": idx + 1,
                    "physicalLocation": {
                        "artifactLocation": { "uri": hop.module }
                    },
                    "message": { "text": format!("step {}: {}", idx + 1, hop.module) },
                })
            })
            .collect();
        result.insert("relatedLocations".into(), Value::Array(related));
    }

    Value::Object(result)
}

#[cfg(test)]
mod tests {
    use oxcruise_core::DepKinds;

    use super::*;
    use crate::{CycleHop, ViolationKind};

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
        render_violations(&[v], &mut buf).unwrap();
        let parsed: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed["version"], "2.1.0");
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
}
