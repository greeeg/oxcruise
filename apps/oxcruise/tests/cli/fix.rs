use oxcruise::CliRunResult;

use super::common::*;

#[test]
fn fix_removes_unused_exports_and_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    copy_dir(&unused_fixture(), dir);

    let first = run_in(dir, &["-f", "github", "--fix"]);
    let read = |p: &str| std::fs::read_to_string(dir.join(p)).unwrap();
    assert_cli_snapshot("unused_fix_report", report(&first));
    assert_cli_snapshot("unused_fix_util", read("src/util.ts"));
    assert_cli_snapshot("unused_fix_api", read("src/api.ts"));
    assert_cli_snapshot("unused_fix_package", read("package.json"));

    // a second pass has nothing left to repair: neighbouring unused dependencies go in one run
    let second = run_in(dir, &["-f", "github", "--fix"]);
    assert_cli_snapshot("unused_fix_second", report(&second));
    let third = run_in(dir, &["-f", "github"]);
    assert_cli_snapshot("unused_fix_third", report(&third));
}

#[test]
fn fix_refuses_the_file_writing_modes() {
    let o = run_in(&unused_fixture(), &["--init", "--fix"]);
    assert_eq!(o.result.code(), 2, "{}", o.stderr);
    let o = run_in(&unused_fixture(), &["--init", "--fix-dry-run"]);
    assert_eq!(o.result.code(), 2, "{}", o.stderr);
    let o = run_in(&unused_fixture(), &["--init", "--fix-dangerously"]);
    assert_eq!(o.result.code(), 2, "{}", o.stderr);
    let o = run_in(
        &unused_fixture(),
        &["--write-baseline", "b.json", "--fix-dry-run"],
    );
    assert_eq!(o.result.code(), 2, "{}", o.stderr);
}

#[test]
fn fix_dry_run_does_not_modify_files_and_fix_dangerously_deletes_unused_modules() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "demo", "main": "src/index.ts", "dependencies": { "dead-pkg": "1.0.0" } }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        (
            "src/lib.ts",
            "export const used = 1;\nexport const unusedExport = 2;\n",
        ),
        (
            "src/dead.ts",
            "import './dead-leaf';\nexport const dead = 1;\n",
        ),
        ("src/dead-leaf.ts", "export const leaf = 2;\n"),
        (
            "oxcruise.config.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "error" }
            }"#,
        ),
    ]);

    // 1. `--fix-dry-run` with `-f json` reports valid JSON and does not touch disk.
    let dry = run_in(d.path(), &["--fix-dry-run", "-f", "json"]);
    assert!(dry.stderr.contains("would fix"), "{}", dry.stderr);
    assert!(dry.stderr.contains("edit src/lib.ts"), "{}", dry.stderr);
    let dry_json: serde_json::Value = serde_json::from_str(&dry.stdout).expect("valid JSON");
    // Safe fixes (unused-exports, unused-packages) are excluded from remaining; unused-modules stay.
    assert!(
        dry_json["violations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["rule"] == "unused-modules")
    );
    assert!(
        std::fs::read_to_string(d.path().join("src/lib.ts"))
            .unwrap()
            .contains("export const unusedExport")
    );
    assert!(d.path().join("src/dead.ts").exists());

    // 2. `--fix-dry-run --fix-dangerously` previews deleting unused-modules too, still no writes.
    let dry_dang = run_in(
        d.path(),
        &["--fix-dry-run", "--fix-dangerously", "-f", "json"],
    );
    assert!(dry_dang.stderr.contains("would fix"), "{}", dry_dang.stderr);
    assert!(
        dry_dang.stderr.contains("delete src/dead.ts"),
        "{}",
        dry_dang.stderr
    );
    let dry_dang_json: serde_json::Value = serde_json::from_str(&dry_dang.stdout).unwrap();
    assert_eq!(dry_dang_json["violations"].as_array().unwrap().len(), 0);
    assert!(d.path().join("src/dead.ts").exists());
    assert!(d.path().join("src/dead-leaf.ts").exists());

    // 3. Plain `--fix` removes unused export and unused package, but NEVER deletes unused modules.
    let safe = run_in(d.path(), &["--fix", "-f", "json"]);
    assert!(safe.stderr.contains("fixed"), "{}", safe.stderr);
    assert!(
        !std::fs::read_to_string(d.path().join("src/lib.ts"))
            .unwrap()
            .contains("export const unusedExport")
    );
    assert!(d.path().join("src/dead.ts").exists());
    assert!(d.path().join("src/dead-leaf.ts").exists());

    // 4. `--fix-dangerously` deletes unused modules and converges to 0 violations.
    let dang = run_in(d.path(), &["--fix-dangerously", "-f", "json"]);
    assert_eq!(dang.result, CliRunResult::Success, "{}", dang.stderr);
    assert!(!d.path().join("src/dead.ts").exists());
    assert!(!d.path().join("src/dead-leaf.ts").exists());
}

#[test]
fn fix_removes_neighbouring_unused_dependencies_in_one_run() {
    let d = project(&[
        ("src/index.ts", "import \"used\";\n"),
        (
            "package.json",
            "{\n  \"name\": \"p\",\n  \"main\": \"src/index.ts\",\n  \"dependencies\": {\n    \"used\": \"1\",\n    \"x\": \"1\",\n    \"y\": \"1\",\n    \"z\": \"1\"\n  }\n}\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{ "categories": { "correctness": "off", "suspicious": "off" }, "rules": { "unused-packages": "error" } }"#,
        ),
    ]);
    let first = run_in(d.path(), &["-f", "github", "--fix", "src"]);
    assert_eq!(first.result.code(), 0, "{}\n{}", first.stdout, first.stderr);
    let text = std::fs::read_to_string(d.path().join("package.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON after --fix");
    assert_eq!(
        json["dependencies"],
        serde_json::json!({ "used": "1" }),
        "{text}"
    );
    // nothing is left for a second run
    let second = run_in(d.path(), &["-f", "github", "src"]);
    assert_eq!(second.result.code(), 0, "{}", second.stdout);
    assert!(
        !second.stdout.contains("unused-packages"),
        "{}",
        second.stdout
    );
}

#[test]
fn fix_dry_run_dangerously_omits_violations_inside_deleted_files() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "app", "main": "src/index.ts" }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-modules": "error",
                "unused-exports": "error"
              }
            }"#,
        ),
        ("src/index.ts", "export const alive = 1;\n"),
        ("src/dead.ts", "export const deadExport = 2;\n"),
    ]);

    let dry = run_in(
        d.path(),
        &["--fix-dry-run", "--fix-dangerously", "-f", "json"],
    );
    assert_eq!(dry.result.code(), 0, "{}\n{}", dry.stdout, dry.stderr);
    assert!(
        dry.stderr.contains("delete src/dead.ts (unused-modules)"),
        "{}",
        dry.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&dry.stdout).unwrap();
    assert_eq!(json["violations"].as_array().unwrap().len(), 0, "{json}");
    assert_eq!(json["summary"]["error"], 0);
    // Dry run must leave disk untouched.
    assert!(d.path().join("src/dead.ts").exists());
}

#[test]
fn fix_dangerously_prunes_deleted_explicit_entries_on_reanalysis() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "app", "main": "src/index.ts" }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-modules": "error" }
            }"#,
        ),
        ("src/index.ts", "export const alive = 1;\n"),
        ("src/dead.ts", "import './dead2';\nexport const dead = 2;\n"),
        ("src/dead2.ts", "export const dead2 = 3;\n"),
    ]);

    // Missing explicit input still fails initial validation.
    let missing = run_in(d.path(), &["--fix-dangerously", "src/does-not-exist.ts"]);
    assert_eq!(missing.result, CliRunResult::InvalidOptions);
    assert!(
        missing.stderr.contains("does not exist"),
        "{}",
        missing.stderr
    );

    // Explicit inputs deleted across cascading passes (`./` relative and absolute paths) do not
    // fail re-analysis with `entry ... does not exist`.
    let abs_dead2 = std::fs::canonicalize(d.path())
        .unwrap()
        .join("src/dead2.ts")
        .to_string_lossy()
        .into_owned();
    let multi = run_in(
        d.path(),
        &[
            "--fix-dangerously",
            "-f",
            "json",
            "src/index.ts",
            "./src/dead.ts",
            &abs_dead2,
        ],
    );
    assert_eq!(multi.result.code(), 0, "{}\n{}", multi.stdout, multi.stderr);
    assert!(
        multi.stderr.contains("fixed 2 violation(s)"),
        "{}",
        multi.stderr
    );
    assert!(!d.path().join("src/dead.ts").exists());
    assert!(!d.path().join("src/dead2.ts").exists());
    assert!(d.path().join("src/index.ts").exists());
    let json: serde_json::Value = serde_json::from_str(&multi.stdout).unwrap();
    assert_eq!(json["summary"]["error"], 0, "{json}");
}

#[test]
fn fix_keeps_export_named_type_and_skips_when_graph_has_parse_error() {
    // 1. Removing the specifier after an export literally named `type` preserves valid syntax.
    let d = project(&[
        ("package.json", r#"{ "main": "src/index.ts" }"#),
        (
            ".oxcruiserc.json",
            r#"{ "categories": { "correctness": "off", "suspicious": "off" }, "rules": { "unused-exports": "error" } }"#,
        ),
        (
            "src/index.ts",
            "import { type as t } from './lib';\nconsole.log(t);\n",
        ),
        (
            "src/lib.ts",
            "const type = 1;\nconst dead = 2;\nexport { type, dead };\n",
        ),
    ]);
    let r = run_in(d.path(), &["--fix", "src"]);
    assert_eq!(r.result.code(), 0, "{}\n{}", r.stdout, r.stderr);
    let fixed = std::fs::read_to_string(d.path().join("src/lib.ts")).unwrap();
    assert_eq!(
        fixed,
        "const type = 1;\nconst dead = 2;\nexport { type };\n"
    );

    // 2. When any local file has a fatal parse error, `--fix` refuses to edit/delete other files.
    let broken = project(&[
        ("package.json", r#"{ "main": "src/index.ts" }"#),
        (
            ".oxcruiserc.json",
            r#"{ "categories": { "correctness": "off", "suspicious": "off" }, "rules": { "unused-exports": "error" } }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nexport const broken = (;\n",
        ),
        ("src/lib.ts", "export const used = 1;\n"),
    ]);
    let r2 = run_in(broken.path(), &["--fix", "src"]);
    assert!(
        r2.stderr
            .contains("skipping --fix because 1 file(s) failed to parse"),
        "{}",
        r2.stderr
    );
    assert_eq!(
        std::fs::read_to_string(broken.path().join("src/lib.ts")).unwrap(),
        "export const used = 1;\n",
        "must not strip `export` from lib.ts while index.ts fails to parse"
    );

    // 3. Deferred pass warnings (e.g. unmatched `--workspace`) are still emitted when `--fix`
    // skips due to a parse error.
    let r3 = run_in(
        broken.path(),
        &["--fix", "--workspace", "no-such-ws", "src"],
    );
    assert!(
        r3.stderr
            .contains("skipping --fix because 1 file(s) failed to parse"),
        "{}",
        r3.stderr
    );
    assert!(
        r3.stderr.contains("warning:"),
        "deferred pass warnings must still be printed when --fix skips on parse error: {}",
        r3.stderr
    );
}
