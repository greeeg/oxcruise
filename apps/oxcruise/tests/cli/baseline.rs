use oxcruise::CliRunResult;

use super::common::*;

#[test]
fn baseline_workflow_ratcheting_and_line_invariance() {
    let d = project(&[
        (
            "package.json",
            r#"{"name":"base-demo","main":"src/index.ts","dependencies":{"used-pkg":"1.0.0","unused-pkg":"1.0.0"}}"#,
        ),
        (
            "node_modules/used-pkg/package.json",
            r#"{"name":"used-pkg","main":"index.js"}"#,
        ),
        ("node_modules/used-pkg/index.js", "export const u = 1;\n"),
        (
            "node_modules/unused-pkg/package.json",
            r#"{"name":"unused-pkg","main":"index.js"}"#,
        ),
        ("node_modules/unused-pkg/index.js", "export const z = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "circular-dependencies": "error",
                "unresolved-dependencies": "error",
                "unused-modules": "error",
                "unused-exports": "warn",
                "unused-packages": "error",
                "folder-structure": {
                  "level": "error",
                  "folders": [{ "path": "src/ui", "case": "kebab-case" }]
                }
              },
              "forbid": [
                { "name": "no-ui-to-db", "from": "src/ui/**", "to": "src/db/**" }
              ]
            }"#,
        ),
        (
            "src/index.ts",
            "import { u } from 'used-pkg';\nimport { page } from './ui/BadPage';\nimport { a } from './cyc-a';\nimport { used, Status, foo } from './lib';\nconsole.log(u, page, a, used, Status.Active, foo);\n",
        ),
        (
            "src/ui/BadPage.ts",
            "import { q } from '../db/client';\nimport './missing';\nexport const page = q;\n",
        ),
        ("src/db/client.ts", "export const q = 1;\n"),
        (
            "src/cyc-a.ts",
            "import { b } from './cyc-b';\nexport const a = b;\n",
        ),
        (
            "src/cyc-b.ts",
            "import { a } from './cyc-a';\nexport const b = a;\n",
        ),
        (
            "src/lib.ts",
            "export const used = 1;\nexport const deadExport = 2;\nexport enum Status { Active, Pending }\nexport const foo = 3;\nexport { foo as bar };\n",
        ),
        ("src/orphan.ts", "export const x = 1;\n"),
    ]);

    // 1. Write baseline
    let written = run_in(d.path(), &["--write-baseline", "oxcruise-baseline.json"]);
    assert_eq!(written.result, CliRunResult::Success, "{}", written.stderr);
    assert!(
        written
            .stdout
            .contains("wrote <cwd>/oxcruise-baseline.json"),
        "{}",
        written.stdout
    );

    let baseline_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(d.path().join("oxcruise-baseline.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(baseline_json["version"], 1);
    let keys: Vec<&str> = baseline_json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        vec![
            "circular-dependencies:src/cyc-a.ts->src/cyc-b.ts->src/cyc-a.ts",
            "folder-structure:src/ui/BadPage.ts:case",
            "no-ui-to-db:src/ui/BadPage.ts->src/db/client.ts",
            "unresolved-dependencies:src/ui/BadPage.ts->./missing",
            "unused-exports:src/lib.ts:Status.Pending",
            "unused-exports:src/lib.ts:bar",
            "unused-exports:src/lib.ts:bar=foo",
            "unused-exports:src/lib.ts:deadExport",
            "unused-modules:src/orphan.ts",
            "unused-packages:package.json:dependencies:unused-pkg",
        ]
    );

    // 2. Check against baseline passes with exit 0 (even with --max-warnings 0 and --fail-on-stale-baseline)
    let pass = run_in(
        d.path(),
        &[
            "--baseline",
            "oxcruise-baseline.json",
            "--fail-on-stale-baseline",
            "--max-warnings",
            "0",
        ],
    );
    assert_eq!(pass.result, CliRunResult::Success, "{}", pass.stderr);
    assert!(
        pass.stdout.contains("10 hidden by baseline"),
        "{}",
        pass.stdout
    );

    // 3. Shifting line/column numbers does not break baseline matching
    std::fs::write(
        d.path().join("src/ui/BadPage.ts"),
        "\n\n\n// shifted down\nimport { q } from '../db/client';\n\nimport './missing';\nexport const page = q;\n",
    )
    .unwrap();
    std::fs::write(
        d.path().join("src/lib.ts"),
        "\n\nexport const used = 1;\n\nexport const deadExport = 2;\nexport enum Status {\n  Active,\n  Pending,\n}\nexport const foo = 3;\nexport { foo as bar };\n",
    )
    .unwrap();
    let shifted = run_in(
        d.path(),
        &[
            "--baseline",
            "oxcruise-baseline.json",
            "--fail-on-stale-baseline",
        ],
    );
    assert_eq!(shifted.result, CliRunResult::Success, "{}", shifted.stderr);

    // 4. Adding a new violation fails with exit 1 and reports only the new violation
    std::fs::write(d.path().join("src/new-orphan.ts"), "export const n = 1;\n").unwrap();
    let with_new = run_in(
        d.path(),
        &["--baseline", "oxcruise-baseline.json", "-f", "json"],
    );
    assert_eq!(with_new.result.code(), 1);
    assert_eq!(with_new.stderr, "");
    let parsed: serde_json::Value = serde_json::from_str(&with_new.stdout).unwrap();
    assert_eq!(parsed["version"], 6);
    assert_eq!(parsed["summary"]["error"], 1);
    assert_eq!(parsed["summary"]["warn"], 0);
    let reported_froms: Vec<&str> = parsed["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["from"].as_str().unwrap())
        .collect();
    assert_eq!(reported_froms, vec!["src/new-orphan.ts"]);

    // 5. Fix a baselined violation (remove src/orphan.ts) while keeping the new violation
    std::fs::remove_file(d.path().join("src/orphan.ts")).unwrap();

    // Without --fail-on-stale-baseline (and without new violation): exits 0, notes stale entries
    std::fs::remove_file(d.path().join("src/new-orphan.ts")).unwrap();
    let stale_ok = run_in(d.path(), &["--baseline", "oxcruise-baseline.json"]);
    assert_eq!(stale_ok.result, CliRunResult::Success);
    assert!(
        stale_ok.stderr.contains(
            "1 stale baseline entry; run `--write-baseline oxcruise-baseline.json` to update"
        ),
        "{}",
        stale_ok.stderr
    );

    // With --fail-on-stale-baseline: exits 1, lists stale keys on stderr, and exposes them in JSON
    let stale_fail = run_in(
        d.path(),
        &[
            "--baseline",
            "oxcruise-baseline.json",
            "--fail-on-stale-baseline",
            "-f",
            "json",
        ],
    );
    assert_eq!(stale_fail.result, CliRunResult::StaleBaseline { stale: 1 });
    assert_eq!(stale_fail.result.code(), 1);
    assert!(
        stale_fail.stderr.contains("unused-modules:src/orphan.ts"),
        "{}",
        stale_fail.stderr
    );
    let stale_json: serde_json::Value = serde_json::from_str(&stale_fail.stdout).unwrap();
    assert_eq!(stale_json["summary"]["baselined"], 9);
    assert_eq!(
        stale_json["staleBaseline"],
        serde_json::json!(["unused-modules:src/orphan.ts"])
    );

    // With BOTH a new violation AND stale entries under --fail-on-stale-baseline: both reported
    std::fs::write(d.path().join("src/new-orphan.ts"), "export const n = 1;\n").unwrap();
    let both = run_in(
        d.path(),
        &[
            "--baseline",
            "oxcruise-baseline.json",
            "--fail-on-stale-baseline",
            "-f",
            "github",
        ],
    );
    assert_eq!(both.result.code(), 1);
    assert!(both.stdout.contains("src/new-orphan.ts"), "{}", both.stdout);
    assert!(
        both.stderr.contains("error: 1 stale baseline entry"),
        "{}",
        both.stderr
    );

    // 6. Update baseline via --write-baseline -> removes stale entries and passes --fail-on-stale-baseline
    let updated = run_in(d.path(), &["--write-baseline", "oxcruise-baseline.json"]);
    assert_eq!(updated.result, CliRunResult::Success);
    let clean = run_in(
        d.path(),
        &[
            "--baseline",
            "oxcruise-baseline.json",
            "--fail-on-stale-baseline",
        ],
    );
    assert_eq!(clean.result, CliRunResult::Success, "{}", clean.stderr);

    // 7. JSON output on clean pass has no stderr noise
    let clean_json = run_in(
        d.path(),
        &["--baseline", "oxcruise-baseline.json", "-f", "json"],
    );
    assert_eq!(clean_json.result, CliRunResult::Success);
    assert_eq!(clean_json.stderr, "");
    let parsed: serde_json::Value = serde_json::from_str(&clean_json.stdout).unwrap();
    assert_eq!(parsed["version"], 6);
    assert_eq!(parsed["summary"]["error"], 0);
    assert_eq!(parsed["summary"]["warn"], 0);
    assert!(parsed["violations"].as_array().unwrap().is_empty());
}

#[test]
fn baseline_interacts_cleanly_with_quiet_and_warning_limits() {
    let d = project(&[
        ("package.json", r#"{"name":"w","main":"src/index.ts"}"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": "warn" }
            }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        (
            "src/lib.ts",
            "export const used = 1;\nexport const legacyWarn = 2;\n",
        ),
    ]);

    assert_eq!(
        run_in(d.path(), &["--write-baseline", "base.json"]).result,
        CliRunResult::Success
    );

    // Baselined warning does not trip --max-warnings 0,
    // and --quiet does not mark baselined warnings as stale.
    let o = run_in(
        d.path(),
        &[
            "--baseline",
            "base.json",
            "--quiet",
            "--max-warnings",
            "0",
            "--fail-on-stale-baseline",
        ],
    );
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);

    // Adding a second warning trips --max-warnings 0
    std::fs::write(
        d.path().join("src/lib.ts"),
        "export const used = 1;\nexport const legacyWarn = 2;\nexport const newWarn = 3;\n",
    )
    .unwrap();
    let denied = run_in(
        d.path(),
        &["--baseline", "base.json", "--max-warnings", "0"],
    );
    assert_eq!(
        denied.result,
        CliRunResult::MaxWarningsExceeded {
            warnings: 1,
            max: 0
        }
    );
}

#[test]
fn baseline_with_fix_only_fixes_new_violations_and_protects_package_json() {
    let d = project(&[
        (
            "package.json",
            "{\n  \"name\": \"fix-base\",\n  \"main\": \"src/index.ts\",\n  \"dependencies\": {\n    \"unused-a\": \"1.0.0\",\n    \"unused-b\": \"1.0.0\"\n  }\n}\n",
        ),
        (
            "node_modules/unused-a/package.json",
            r#"{"name":"unused-a","main":"index.js"}"#,
        ),
        ("node_modules/unused-a/index.js", "export {};\n"),
        (
            "node_modules/unused-b/package.json",
            r#"{"name":"unused-b","main":"index.js"}"#,
        ),
        ("node_modules/unused-b/index.js", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-exports": "error",
                "unused-packages": "error"
              }
            }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        (
            "src/lib.ts",
            "export const used = 1;\nexport const legacyUnused = 2;\n",
        ),
    ]);

    // Baseline only `legacyUnused` and `unused-b` (so `unused-a`, the first of an all-unused
    // section, is NOT baselined, testing the package.json safety check).
    std::fs::write(
        d.path().join("base.json"),
        serde_json::json!({
            "version": 1,
            "violations": [
                "unused-exports:src/lib.ts:legacyUnused",
                "unused-packages:package.json:dependencies:unused-b"
            ]
        })
        .to_string(),
    )
    .unwrap();

    // Add a new fixable unused export in src/lib.ts
    std::fs::write(
        d.path().join("src/lib.ts"),
        "export const used = 1;\nexport const legacyUnused = 2;\nexport const freshUnused = 3;\n",
    )
    .unwrap();

    let o = run_in(d.path(), &["--baseline", "base.json", "--fix"]);
    // `freshUnused` is fixed, `legacyUnused` is untouched, and `package.json` stays valid JSON.
    let lib = std::fs::read_to_string(d.path().join("src/lib.ts")).unwrap();
    assert!(lib.contains("export const legacyUnused = 2;"), "{lib}");
    assert!(!lib.contains("export const freshUnused = 3;"), "{lib}");
    let pkg = std::fs::read_to_string(d.path().join("package.json")).unwrap();
    assert!(
        serde_json::from_str::<serde_json::Value>(&pkg).is_ok(),
        "package.json must remain valid JSON: {pkg}"
    );
    // `unused-a` was either fixed cleanly or left in remaining without corrupting package.json
    let _ = o;

    // `--write-baseline --fix` fixes fixable violations first and records only remaining ones
    let d2 = project(&[
        ("package.json", r#"{"name":"wb-fix","main":"src/index.ts"}"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-exports": "error",
                "unused-modules": "error"
              }
            }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        (
            "src/lib.ts",
            "export const used = 1;\nexport const dead = 2;\n",
        ),
        ("src/orphan.ts", "const x = 1;\nconsole.log(x);\n"),
    ]);
    let wb = run_in(d2.path(), &["--write-baseline", "base.json", "--fix"]);
    assert_eq!(wb.result, CliRunResult::Success, "{}", wb.stderr);
    assert!(wb.stderr.contains("fixed 1 violation(s)"), "{}", wb.stderr);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d2.path().join("base.json")).unwrap())
            .unwrap();
    assert_eq!(
        written["violations"],
        serde_json::json!(["unused-modules:src/orphan.ts"])
    );
}

#[test]
fn baseline_errors_exit_2() {
    let d = project(&[("src/a.ts", "export const a = 1;\n")]);

    let missing = run_in(d.path(), &["--baseline", "nope.json"]);
    assert_eq!(missing.result, CliRunResult::InvalidOptions);
    assert!(
        missing.stderr.contains("does not exist"),
        "{}",
        missing.stderr
    );

    std::fs::write(d.path().join("bad.json"), "{broken").unwrap();
    let corrupt = run_in(d.path(), &["--baseline", "bad.json"]);
    assert_eq!(corrupt.result, CliRunResult::InvalidOptions);
    assert!(
        corrupt.stderr.contains("invalid baseline file"),
        "{}",
        corrupt.stderr
    );

    std::fs::write(
        d.path().join("extra.json"),
        r#"{"version":1,"violations":[],"nope":true}"#,
    )
    .unwrap();
    let unknown = run_in(d.path(), &["--baseline", "extra.json"]);
    assert_eq!(unknown.result, CliRunResult::InvalidOptions);
    assert!(
        unknown.stderr.contains("unknown field"),
        "{}",
        unknown.stderr
    );

    std::fs::write(d.path().join("v9.json"), r#"{"version":9,"violations":[]}"#).unwrap();
    let wrong_ver = run_in(d.path(), &["--baseline", "v9.json"]);
    assert_eq!(wrong_ver.result, CliRunResult::InvalidOptions);
    assert!(
        wrong_ver.stderr.contains("unsupported baseline version 9"),
        "{}",
        wrong_ver.stderr
    );

    let stale_no_base = run_in(d.path(), &["--fail-on-stale-baseline"]);
    assert_eq!(stale_no_base.result, CliRunResult::InvalidOptions);

    let both_flags = run_in(
        d.path(),
        &["--baseline", "a.json", "--write-baseline", "b.json"],
    );
    assert_eq!(both_flags.result, CliRunResult::InvalidOptions);

    let wb_json = run_in(d.path(), &["--write-baseline", "b.json", "-f", "json"]);
    assert_eq!(wb_json.result, CliRunResult::InvalidOptions);
}

#[test]
fn write_baseline_is_deterministic_across_thread_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let outputs: Vec<String> = [1, 2, 8]
        .iter()
        .map(|t| {
            let target = tmp.path().join(format!("base-{t}.json"));
            let o = run(&[
                "packages",
                "--threads",
                &t.to_string(),
                "--write-baseline",
                target.to_str().unwrap(),
            ]);
            assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
            std::fs::read_to_string(&target).unwrap()
        })
        .collect();
    assert_eq!(outputs[0], outputs[1]);
    assert_eq!(outputs[0], outputs[2]);
}

#[test]
fn prune_baseline_rejects_conflicting_flags() {
    let single = project(&[
        ("package.json", r#"{ "name": "single" }"#),
        ("src/index.ts", "export const x = 1;\n"),
    ]);
    for bad in [
        &["--prune-baseline", "base.json", "--fix"][..],
        &["--prune-baseline", "base.json", "--fix-dangerously"],
        &["--prune-baseline", "base.json", "--workspace", "pkg"],
    ] {
        assert_eq!(
            run_in(single.path(), bad).result,
            CliRunResult::InvalidOptions,
            "{bad:?}"
        );
    }
}

#[test]
fn baseline_with_workspace_does_not_mark_unselected_entries_stale() {
    let ws_base = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            "packages/a/package.json",
            r#"{ "name": "@acme/a", "main": "src/index.ts" }"#,
        ),
        ("packages/a/src/index.ts", "import './x';\n"),
        ("packages/a/src/x.ts", "import './y';\n"),
        ("packages/a/src/y.ts", "import './x';\n"),
        (
            "packages/b/package.json",
            r#"{ "name": "@acme/b", "main": "src/index.ts" }"#,
        ),
        ("packages/b/src/index.ts", "export const ok = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["packages"], "categories": { "correctness": "error", "suspicious": "off" } }"#,
        ),
    ]);
    let wb = run_in(ws_base.path(), &["--write-baseline", "base.json"]);
    assert_eq!(wb.result, CliRunResult::Success, "{}", wb.stderr);
    let scoped = run_in(
        ws_base.path(),
        &[
            "--baseline",
            "base.json",
            "--fail-on-stale-baseline",
            "--workspace",
            "@acme/b",
        ],
    );
    assert_eq!(scoped.result, CliRunResult::Success, "{}", scoped.stderr);
}

#[test]
fn prune_baseline_removes_stale_preserves_active_and_ignores_new_violations() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "circular-dependencies": "error" }
            }"#,
        ),
        ("src/active-a.ts", "import './active-b';\n"),
        ("src/active-b.ts", "import './active-a';\n"),
        ("src/stale-a.ts", "import './stale-b';\n"),
        ("src/stale-b.ts", "import './stale-a';\n"),
    ]);
    let base_path = d.path().join("base.json");

    // Record baseline with 2 cycles (active + stale).
    let wb = run_in(d.path(), &["--write-baseline", "base.json"]);
    assert_eq!(wb.result, CliRunResult::Success, "{}", wb.stderr);
    let before: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&base_path).unwrap()).unwrap();
    assert_eq!(before["violations"].as_array().unwrap().len(), 2);

    // Fix stale cycle and introduce a brand-new cycle.
    std::fs::write(d.path().join("src/stale-b.ts"), "export const fixed = 1;\n").unwrap();
    std::fs::write(d.path().join("src/new-a.ts"), "import './new-b';\n").unwrap();
    std::fs::write(d.path().join("src/new-b.ts"), "import './new-a';\n").unwrap();

    // Prune baseline: removes 1 stale, keeps 1 active, does NOT add the new cycle.
    let pruned = run_in(d.path(), &["--prune-baseline", "base.json"]);
    assert_eq!(pruned.result, CliRunResult::Success, "{}", pruned.stderr);
    assert!(
        pruned.stderr.contains("1") || pruned.stdout.contains("1"),
        "expected prune summary counts:\nstdout: {}\nstderr: {}",
        pruned.stdout,
        pruned.stderr
    );
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&base_path).unwrap()).unwrap();
    let kept = after["violations"].as_array().unwrap();
    assert_eq!(kept.len(), 1, "{kept:#?}");
    assert!(kept[0].as_str().unwrap().contains("active-a.ts"));

    // Running against the pruned baseline now reports only the new cycle and 0 stale entries.
    let check = run_in(
        d.path(),
        &[
            "--baseline",
            "base.json",
            "--fail-on-stale-baseline",
            "-f",
            "json",
        ],
    );
    assert_eq!(check.result.code(), 1, "{}\n{}", check.stdout, check.stderr);
    let cv: serde_json::Value = serde_json::from_str(&check.stdout).unwrap();
    let viols = cv["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1);
    assert!(viols[0]["from"].as_str().unwrap().contains("new-a.ts"));

    // Missing or corrupt baseline exits 2.
    assert_eq!(
        run_in(d.path(), &["--prune-baseline", "missing.json"]).result,
        CliRunResult::InvalidOptions
    );
    std::fs::write(d.path().join("corrupt.json"), "{ not valid json").unwrap();
    assert_eq!(
        run_in(d.path(), &["--prune-baseline", "corrupt.json"]).result,
        CliRunResult::InvalidOptions
    );
}

#[test]
fn baseline_rejects_directory_path_and_deduplicates_entries() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "circular-dependencies": "error" }
            }"#,
        ),
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "import './a';\n"),
    ]);

    // Passing a directory as `--baseline` exits 2.
    std::fs::create_dir_all(d.path().join("base-dir")).unwrap();
    let dir_err = run_in(d.path(), &["--baseline", "base-dir"]);
    assert_eq!(dir_err.result, CliRunResult::InvalidOptions);

    // Write valid baseline, then duplicate its entry and verify it is accepted and deduplicated.
    assert_eq!(
        run_in(d.path(), &["--write-baseline", "base.json"]).result,
        CliRunResult::Success
    );
    let mut file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.path().join("base.json")).unwrap())
            .unwrap();
    let first = file["violations"][0].clone();
    file["violations"].as_array_mut().unwrap().push(first);
    std::fs::write(
        d.path().join("base.json"),
        serde_json::to_string_pretty(&file).unwrap(),
    )
    .unwrap();

    let dedup = run_in(
        d.path(),
        &["--baseline", "base.json", "--fail-on-stale-baseline"],
    );
    assert_eq!(dedup.result, CliRunResult::Success, "{}", dedup.stderr);
}

#[test]
fn baseline_for_unused_directive_is_scoped_per_file() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "circular-dependencies": "error" }
            }"#,
        ),
        (
            "src/a.ts",
            "// oxcruise-ignore-file circular-dependencies\nexport const a = 1;\n",
        ),
    ]);

    let wb = run_in(
        d.path(),
        &[
            "--report-unused-disable-directives=error",
            "--write-baseline",
            "base.json",
        ],
    );
    assert_eq!(wb.result, CliRunResult::Success, "{}", wb.stderr);
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.path().join("base.json")).unwrap())
            .unwrap();
    assert_eq!(
        written["violations"],
        serde_json::json!(["unused-disable-directive:src/a.ts:file:circular-dependencies"])
    );

    // Adding an identical unused directive in a second file must NOT be suppressed by src/a.ts's baseline.
    std::fs::write(
        d.path().join("src/b.ts"),
        "// oxcruise-ignore-file circular-dependencies\nexport const b = 2;\n",
    )
    .unwrap();
    let check = run_in(
        d.path(),
        &[
            "--report-unused-disable-directives=error",
            "--baseline",
            "base.json",
            "-f",
            "json",
        ],
    );
    assert_eq!(check.result.code(), 1, "{}\n{}", check.stdout, check.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&check.stdout).unwrap();
    assert_eq!(parsed["summary"]["baselined"], 1);
    let viols = parsed["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1);
    assert_eq!(viols[0]["rule"], "unused-disable-directive");
    assert_eq!(viols[0]["from"], "src/b.ts");
}

#[test]
fn legacy_v1_baseline_keys_match_and_survive_prune() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "coupling": { "level": "error", "maxFanOut": 1 },
                "visibility": {
                  "level": "error",
                  "folders": [{ "path": "src/priv", "private": ["**"] }]
                }
              }
            }"#,
        ),
        (
            "src/a.ts",
            "// oxcruise-ignore-file circular-dependencies\nimport './priv/secret';\n",
        ),
        ("src/b.ts", "import './other';\nimport './c';\n"),
        ("src/priv/secret.ts", "export const s = 1;\n"),
        ("src/other.ts", "export const o = 1;\n"),
        ("src/c.ts", "export const c = 1;\n"),
    ]);

    // Pre-discriminator version 1 baseline keys (from oxcruise 0.11.0).
    let base_path = d.path().join("base.json");
    std::fs::write(
        &base_path,
        serde_json::json!({
            "version": 1,
            "violations": [
                "coupling:src/b.ts",
                "coupling:src/fixed.ts",
                "unused-disable-directive:src/a.ts",
                "visibility:src/a.ts->src/priv/secret.ts"
            ]
        })
        .to_string(),
    )
    .unwrap();

    let check = run_in(
        d.path(),
        &[
            "--report-unused-disable-directives=error",
            "--baseline",
            "base.json",
            "-f",
            "json",
        ],
    );
    assert_eq!(check.result, CliRunResult::Success, "{}", check.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&check.stdout).unwrap();
    assert_eq!(parsed["summary"]["baselined"], 3);
    assert_eq!(
        parsed["staleBaseline"],
        serde_json::json!(["coupling:src/fixed.ts"])
    );

    // Pruning keeps all three active legacy entries and removes only the stale entry.
    let pruned = run_in(
        d.path(),
        &[
            "--report-unused-disable-directives=error",
            "--prune-baseline",
            "base.json",
        ],
    );
    assert_eq!(pruned.result, CliRunResult::Success, "{}", pruned.stderr);
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&base_path).unwrap()).unwrap();
    assert_eq!(
        after["violations"],
        serde_json::json!([
            "coupling:src/b.ts",
            "unused-disable-directive:src/a.ts",
            "visibility:src/a.ts->src/priv/secret.ts"
        ])
    );

    let clean = run_in(
        d.path(),
        &[
            "--report-unused-disable-directives=error",
            "--baseline",
            "base.json",
            "--fail-on-stale-baseline",
        ],
    );
    assert_eq!(clean.result, CliRunResult::Success, "{}", clean.stderr);
}
