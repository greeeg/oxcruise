use oxcruise::CliRunResult;

use super::common::*;

#[test]
fn workspace_flag_scopes_violations_and_fixes_while_preserving_cross_package_resolution() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            "tsconfig.json",
            r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@acme/b": ["./packages/b/src/index.ts"] } } }"#,
        ),
        (
            "packages/a/package.json",
            r#"{ "name": "@acme/a", "main": "src/index.ts", "dependencies": { "@acme/b": "workspace:*" } }"#,
        ),
        (
            "packages/a/src/index.ts",
            "import { used } from '@acme/b';\nexport const a = used;\nexport const aUnused = 1;\n",
        ),
        (
            "packages/b/package.json",
            r#"{ "name": "@acme/b", "main": "src/index.ts" }"#,
        ),
        (
            "packages/b/src/index.ts",
            "export const used = 1;\nexport const bUnused = 2;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-exports": { "level": "error", "includeEntryExports": true }
              }
            }"#,
        ),
    ]);

    // Unscoped: both @acme/a and @acme/b report their unused exports; `used` in @acme/b is kept alive by @acme/a.
    let all = run_in(d.path(), &["-f", "json"]);
    assert_eq!(all.result.code(), 1, "{}", all.stderr);
    let all_json: serde_json::Value = serde_json::from_str(&all.stdout).unwrap();
    let all_viols = all_json["violations"].as_array().unwrap();
    assert_eq!(all_viols.len(), 3, "{all_viols:#?}"); // a, aUnused, bUnused

    // Scoped by package name `@acme/b`: only bUnused is reported, and `used` is STILL considered used!
    let b_only = run_in(d.path(), &["--workspace", "@acme/b", "-f", "json"]);
    assert_eq!(b_only.result.code(), 1, "{}", b_only.stderr);
    let b_json: serde_json::Value = serde_json::from_str(&b_only.stdout).unwrap();
    let b_viols = b_json["violations"].as_array().unwrap();
    assert_eq!(b_viols.len(), 1, "{b_viols:#?}");
    assert_eq!(b_viols[0]["from"], "packages/b/src/index.ts");

    // Scoped by directory glob `packages/a`: only @acme/a violations are reported.
    let a_only = run_in(d.path(), &["--workspace", "packages/a", "-f", "json"]);
    assert_eq!(a_only.result.code(), 1, "{}", a_only.stderr);
    let a_json: serde_json::Value = serde_json::from_str(&a_only.stdout).unwrap();
    let a_viols = a_json["violations"].as_array().unwrap();
    assert_eq!(a_viols.len(), 2, "{a_viols:#?}");
    assert!(
        a_viols
            .iter()
            .all(|v| v["from"].as_str().unwrap().starts_with("packages/a/"))
    );

    // Negated `--workspace` excludes matching packages across both name and directory identifiers.
    let excl_b = run_in(d.path(), &["--workspace", "!@acme/b", "-f", "json"]);
    assert_eq!(excl_b.result.code(), 1, "{}", excl_b.stderr);
    let excl_b_json: serde_json::Value = serde_json::from_str(&excl_b.stdout).unwrap();
    let excl_b_viols = excl_b_json["violations"].as_array().unwrap();
    assert_eq!(excl_b_viols.len(), 2, "{excl_b_viols:#?}");
    assert!(
        excl_b_viols
            .iter()
            .all(|v| v["from"].as_str().unwrap().starts_with("packages/a/"))
    );

    let excl_mixed = run_in(
        d.path(),
        &[
            "--workspace",
            "packages/*",
            "--workspace",
            "!@acme/b",
            "-f",
            "json",
        ],
    );
    assert_eq!(excl_mixed.result.code(), 1, "{}", excl_mixed.stderr);
    let excl_mixed_json: serde_json::Value = serde_json::from_str(&excl_mixed.stdout).unwrap();
    let excl_mixed_viols = excl_mixed_json["violations"].as_array().unwrap();
    assert_eq!(excl_mixed_viols.len(), 2, "{excl_mixed_viols:#?}");
    assert!(
        excl_mixed_viols
            .iter()
            .all(|v| v["from"].as_str().unwrap().starts_with("packages/a/"))
    );

    // `--workspace` with `--fix` only modifies @acme/b, leaving @acme/a untouched.
    let fix_b = run_in(d.path(), &["--workspace", "@acme/b", "--fix", "-f", "json"]);
    assert_eq!(fix_b.result, CliRunResult::Success, "{}", fix_b.stderr);
    assert!(
        !std::fs::read_to_string(d.path().join("packages/b/src/index.ts"))
            .unwrap()
            .contains("export const bUnused")
    );
    assert!(
        std::fs::read_to_string(d.path().join("packages/a/src/index.ts"))
            .unwrap()
            .contains("export const aUnused")
    );

    // Non-matching workspace warns on stderr and reports 0 violations.
    let none = run_in(
        d.path(),
        &["--workspace", "@acme/nonexistent", "-f", "json"],
    );
    assert_eq!(none.result, CliRunResult::Success);
    assert!(
        none.stderr.contains("matched no workspace packages"),
        "{}",
        none.stderr
    );
}

#[test]
fn workspace_warns_in_single_package_repo() {
    let single = project(&[
        (
            "package.json",
            r#"{ "name": "single", "main": "src/index.ts" }"#,
        ),
        ("src/index.ts", "import './a';\n"),
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "import './a';\n"),
    ]);
    let single_ws = run_in(single.path(), &["--workspace", "single", "-f", "json"]);
    assert_eq!(single_ws.result, CliRunResult::Success);
    assert!(
        single_ws.stderr.contains("matched no workspace packages"),
        "{}",
        single_ws.stderr
    );
}

#[test]
fn workspace_reports_cross_workspace_cycles_from_either_participant() {
    let ws = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            "tsconfig.json",
            r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@acme/a": ["./packages/a/src/index.ts"], "@acme/b": ["./packages/b/src/index.ts"] } } }"#,
        ),
        (
            "packages/a/package.json",
            r#"{ "name": "@acme/a", "main": "src/index.ts" }"#,
        ),
        (
            "packages/b/package.json",
            r#"{ "name": "@acme/b", "main": "src/index.ts" }"#,
        ),
        (
            "packages/a/src/index.ts",
            "import { b } from '@acme/b';\nexport const a = b;\n",
        ),
        (
            "packages/b/src/index.ts",
            "import { a } from '@acme/a';\nexport const b = a;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "circular-dependencies": "error" }
            }"#,
        ),
    ]);
    let ws_b = run_in(ws.path(), &["--workspace", "@acme/b", "-f", "json"]);
    assert_eq!(ws_b.result.code(), 1, "{}\n{}", ws_b.stdout, ws_b.stderr);
    let ws_b_v: serde_json::Value = serde_json::from_str(&ws_b.stdout).unwrap();
    assert_eq!(ws_b_v["violations"].as_array().unwrap().len(), 1);
    assert_eq!(ws_b_v["violations"][0]["rule"], "circular-dependencies");
}
