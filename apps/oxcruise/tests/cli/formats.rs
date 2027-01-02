use std::path::PathBuf;

use oxcruise::CliRunResult;

use super::common::*;

#[test]
fn default_check_on_the_monorepo() {
    let o = snap(&["packages"]);
    assert_eq!(o.result.code(), 1, "errors exit 1");
}

#[test]
fn formats() {
    for f in ["github", "text"] {
        snap(&["packages", "-f", f]);
    }
    let gl = run(&["packages", "-f", "gitlab"]);
    assert_eq!(gl.result.code(), 1, "{}", gl.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&gl.stdout).expect("valid gitlab JSON");
    let issues = parsed.as_array().unwrap();
    assert!(!issues.is_empty());
    assert!(issues[0]["fingerprint"].as_str().unwrap().len() == 16);

    let md = run(&["packages", "-f", "markdown"]);
    assert_eq!(md.result.code(), 1, "{}", md.stderr);
    assert!(md.stdout.contains("### Oxcruise:"), "{}", md.stdout);
    assert!(md.stdout.contains("| Level | Rule | Location | Message |"));
}

#[test]
fn exit_codes() {
    let warn_only = project(&[
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "export {};\n"),
        ("src/lonely.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "rules": { "orphan-modules": "warn" } }"#,
        ),
    ]);
    let p = warn_only.path();
    assert_eq!(
        run_in(p, &[]).result,
        CliRunResult::Success,
        "warnings alone pass"
    );
    assert!(matches!(
        run_in(p, &["--max-warnings", "0"]).result,
        CliRunResult::MaxWarningsExceeded {
            warnings: 1,
            max: 0
        }
    ));
    assert_eq!(
        run_in(p, &["--max-warnings", "1"]).result,
        CliRunResult::Success
    );

    let errors = project(&[
        ("src/a.ts", "import './a';\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "rules": { "circular-dependencies": "error" } }"#,
        ),
    ]);
    let plain = run_in(errors.path(), &[]);
    assert_eq!(plain.result.code(), 1);
    assert_eq!(plain.result, CliRunResult::FoundErrors { errors: 1 });
}

#[test]
fn quiet_hides_warnings_but_keeps_limits() {
    let d = project(&[
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "export {};\n"),
        ("src/lonely.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "rules": { "orphan-modules": "warn" } }"#,
        ),
    ]);
    let p = d.path();
    let loud = run_in(p, &[]);
    assert!(loud.stdout.contains("orphan-modules"), "{}", loud.stdout);
    let quiet = run_in(p, &["--quiet"]);
    assert_eq!(quiet.result, CliRunResult::Success);
    assert!(!quiet.stdout.contains("orphan-modules"), "{}", quiet.stdout);
    // the warning is still counted
    assert!(matches!(
        run_in(p, &["--quiet", "--max-warnings", "0"]).result,
        CliRunResult::MaxWarningsExceeded {
            warnings: 1,
            max: 0
        }
    ));
    // `--quiet` hides warnings from the report summary so summary.warn matches emitted violations
    let json = |args: &[&str]| -> serde_json::Value {
        serde_json::from_str(&run_in(p, args).stdout).unwrap()
    };
    let hidden = json(&["--quiet", "-f", "json"]);
    assert_eq!(hidden["violations"], serde_json::json!([]));
    assert_eq!(hidden["summary"]["warn"], 0);
    assert_eq!(json(&["-f", "json"])["summary"]["warn"], 1);
}

#[test]
fn json_circular_does_not_depend_on_the_rule() {
    let d = project(&[
        ("src/a.ts", "import './b';\nimport './c';\n"),
        ("src/b.ts", "import './a';\n"),
        ("src/c.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "rules": { "circular-dependencies": "off" } }"#,
        ),
    ]);
    let json: serde_json::Value =
        serde_json::from_str(&run_in(d.path(), &["-f", "json"]).stdout).unwrap();
    let circular = |module: &str, to: &str| {
        let m = json["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["path"] == module)
            .unwrap();
        let dep = m["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["to"] == to)
            .unwrap();
        (
            dep["circular"].as_bool().unwrap(),
            dep.get("cycle").is_none(),
        )
    };
    // on a cycle although no rule reports it, so there is no `cycle` to show
    assert_eq!(circular("src/a.ts", "src/b.ts"), (true, true));
    assert_eq!(circular("src/b.ts", "src/a.ts"), (true, true));
    assert_eq!(circular("src/a.ts", "src/c.ts"), (false, true));
    // module kinds use the names of the config
    let kinds: Vec<&str> = json["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.iter().all(|k| *k == "local"), "{kinds:?}");
}

/// `used` of every export of the json report, as `module:name -> used`.
fn used_exports(json: &str) -> Vec<(String, bool)> {
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    let mut out = vec![];
    for m in v["modules"].as_array().unwrap() {
        for x in m["exports"].as_array().into_iter().flatten() {
            out.push((
                format!(
                    "{}:{}",
                    m["path"].as_str().unwrap(),
                    x["name"].as_str().unwrap()
                ),
                x["used"].as_bool().unwrap(),
            ));
        }
    }
    out
}

#[test]
fn export_usage_does_not_depend_on_the_rules_that_are_on() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unused-entry");
    let without = run_in(&dir, &["--format", "json", "--symbols", "src"]);
    let with = run_in(
        &dir,
        &[
            "--format",
            "json",
            "--symbols",
            "--config",
            "with-rule.json",
            "src",
        ],
    );
    let (a, b) = (used_exports(&without.stdout), used_exports(&with.stdout));
    assert!(!a.is_empty(), "{}", without.stdout);
    // `main` makes the index public, so `b` is used though only a test imports `a`
    assert!(a.iter().all(|(_, used)| *used), "{a:?}");
    assert_eq!(a, b);
}

#[test]
fn symbols_are_in_the_json_only_when_asked_for() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unused-entry");
    let plain = run_in(&dir, &["--format", "json", "src"]);
    assert!(!plain.stdout.contains("\"exports\""), "{}", plain.stdout);
    assert!(!plain.stdout.contains("\"names\""), "{}", plain.stdout);
    let asked = run_in(&dir, &["--format", "json", "--symbols", "src"]);
    assert!(asked.stdout.contains("\"exports\""), "{}", asked.stdout);
    assert!(asked.stdout.contains("\"names\""), "{}", asked.stdout);
}

#[test]
fn the_symbols_key_of_the_config_turns_them_on() {
    let d = project(&[
        ("src/a.ts", "export const a = 1;\n"),
        (".oxcruiserc.json", r#"{ "symbols": true }"#),
    ]);
    let o = run_in(d.path(), &["--format", "json", "src"]);
    assert!(o.stdout.contains("\"exports\""), "{}", o.stdout);
}

#[test]
fn json_emits_metrics_when_coupling_enabled() {
    let met = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "export const b = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "coupling": { "level": "warn", "maxFanOut": 10 } }
            }"#,
        ),
    ]);
    let mo = run_in(met.path(), &["-f", "json"]);
    assert_eq!(mo.result.code(), 0, "{}\n{}", mo.stdout, mo.stderr);
    let mv: serde_json::Value = serde_json::from_str(&mo.stdout).unwrap();
    let mod_a = mv["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"] == "src/a.ts")
        .unwrap();
    assert_eq!(mod_a["metrics"]["ca"], 0);
    assert_eq!(mod_a["metrics"]["ce"], 1);
    assert_eq!(mod_a["metrics"]["instability"], 1.0);
}

#[test]
fn sarif_format_emits_valid_schema_on_monorepo_and_clean_project() {
    let o = run(&["packages", "-f", "sarif"]);
    assert_eq!(o.result.code(), 1, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).expect("valid SARIF JSON");
    assert_eq!(v["version"], "2.1.0");
    assert!(
        v["$schema"].as_str().unwrap().contains("sarif-2.1.0"),
        "{}",
        v["$schema"]
    );
    let run0 = &v["runs"][0];
    let rules = run0["tool"]["driver"]["rules"].as_array().unwrap();
    assert!(!rules.is_empty());
    assert!(
        rules
            .iter()
            .any(|r| r["id"] == "circular-dependencies" && r["helpUri"].as_str().is_some()),
        "{rules:#?}"
    );
    let results = run0["results"].as_array().unwrap();
    assert!(!results.is_empty());
    let cycle = results
        .iter()
        .find(|r| r["ruleId"] == "circular-dependencies")
        .expect("monorepo has circular-dependencies");
    assert!(
        !cycle["locations"].as_array().unwrap().is_empty(),
        "{cycle:#?}"
    );
    assert!(
        !cycle["relatedLocations"].as_array().unwrap().is_empty(),
        "cycle should include relatedLocations: {cycle:#?}"
    );

    // Clean project emits empty results array and exits 0.
    let clean = project(&[
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "export const b = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "categories": { "correctness": "error", "suspicious": "off" } }"#,
        ),
    ]);
    let co = run_in(clean.path(), &["-f", "sarif"]);
    assert_eq!(co.result, CliRunResult::Success, "{}", co.stderr);
    let cv: serde_json::Value = serde_json::from_str(&co.stdout).unwrap();
    assert_eq!(cv["version"], "2.1.0");
    assert_eq!(cv["runs"][0]["results"].as_array().unwrap().len(), 0);
}

#[test]
fn sarif_columns_use_unicode_code_points_with_non_ascii_prefixes() {
    let d = project(&[
        (
            "src/a.ts",
            "/* é */ import './é';\n/* 🚀 */ import './b';\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "categories": { "correctness": "off", "suspicious": "off" }, "rules": { "unresolved-dependencies": "error" } }"#,
        ),
    ]);
    let o = run_in(d.path(), &["-f", "sarif"]);
    assert_eq!(o.result.code(), 1, "{}", o.stderr);
    let sarif: serde_json::Value = serde_json::from_str(&o.stdout).expect("valid SARIF JSON");
    let run0 = &sarif["runs"][0];
    assert_eq!(run0["columnKind"], "unicodeCodePoints");
    let results = run0["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{results:#?}");
    // Line 1: `/* é */ import ` is 15 code points -> opening `'` at col 16; `'./é'` is 5 code points -> exclusive end 21.
    let r1 = &results[0]["locations"][0]["physicalLocation"]["region"];
    assert_eq!(r1["startLine"], 1);
    assert_eq!(r1["startColumn"], 16);
    assert_eq!(r1["endLine"], 1);
    assert_eq!(r1["endColumn"], 21);
    // Line 2: `/* 🚀 */ import ` is 15 code points -> opening `'` at col 16; `'./b'` is 5 code points -> exclusive end 21.
    let r2 = &results[1]["locations"][0]["physicalLocation"]["region"];
    assert_eq!(r2["startLine"], 2);
    assert_eq!(r2["startColumn"], 16);
    assert_eq!(r2["endLine"], 2);
    assert_eq!(r2["endColumn"], 21);
}

#[test]
fn long_format_includes_builtin_rule_documentation() {
    let default_out = run(&["packages"]);
    let long_out = run(&["packages", "-f", "long"]);
    assert_eq!(long_out.result.code(), 1, "{}", long_out.stderr);
    assert!(
        long_out.stdout.contains("About `circular-dependencies`"),
        "{}",
        long_out.stdout
    );
    assert!(
        !default_out.stdout.contains("About `circular-dependencies`"),
        "{}",
        default_out.stdout
    );
}

#[test]
fn gitlab_and_markdown_formats_handle_clean_projects() {
    let clean = project(&[
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "export const b = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "categories": { "correctness": "error", "suspicious": "off" } }"#,
        ),
    ]);
    let gl = run_in(clean.path(), &["-f", "gitlab"]);
    assert_eq!(gl.result, CliRunResult::Success, "{}", gl.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&gl.stdout).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 0);

    let md = run_in(clean.path(), &["-f", "markdown"]);
    assert_eq!(md.result, CliRunResult::Success, "{}", md.stderr);
    assert!(md.stdout.contains("no violations found"), "{}", md.stdout);
}
