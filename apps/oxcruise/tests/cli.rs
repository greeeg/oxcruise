use std::path::{Path, PathBuf};

use oxcruise::{CliRunResult, CliRunner};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/monorepo")
        .canonicalize()
        .unwrap()
}

struct Out {
    result: CliRunResult,
    stdout: String,
    stderr: String,
}

fn run_in(cwd: &Path, args: &[&str]) -> Out {
    let (mut out, mut err) = (vec![], vec![]);
    let result = CliRunner::new(args.iter().map(|s| s.to_string()).collect())
        .with_cwd(cwd.to_path_buf())
        .run(&mut out, &mut err);
    // Replace the canonical path first: on macOS the raw temp dir (`/var/...`) is a
    // suffix of the canonical one (`/private/var/...`), and output may use either.
    let canonical = cwd.canonicalize().unwrap();
    let scrub = |b: Vec<u8>| {
        String::from_utf8(b)
            .unwrap()
            .replace(canonical.to_str().unwrap(), "<cwd>")
            .replace(cwd.to_str().unwrap(), "<cwd>")
            // Windows joins with `\`; snapshots are recorded with `/`.
            .replace("<cwd>\\", "<cwd>/")
            .lines()
            .filter(|l| !l.starts_with("finished in"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    Out {
        result,
        stdout: scrub(out),
        stderr: scrub(err),
    }
}

fn run(args: &[&str]) -> Out {
    run_in(&fixture(), args)
}

/// Snapshot name derived from the arguments, e.g. `packages_-f_github`.
fn name(args: &[&str]) -> String {
    args.join("_").replace(['/', '*', ' '], "-")
}

fn snap(args: &[&str]) -> Out {
    let o = run(args);
    insta::assert_snapshot!(
        name(args),
        format!(
            "exit: {}\n--- stdout\n{}\n--- stderr\n{}",
            o.result.code(),
            o.stdout,
            o.stderr
        )
    );
    o
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for (p, c) in files {
        let path = d.path().join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, c).unwrap();
    }
    d
}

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
fn subcommand_names_are_just_paths() {
    // there are no subcommands: `check` and `migrate` are paths that do not exist
    for word in ["check", "migrate"] {
        let o = run(&[word]);
        assert_eq!(o.result, CliRunResult::InvalidOptions, "{word}");
    }
}

#[test]
fn filter_flags() {
    let o = run(&["packages", "-f", "text", "--ignore-pattern", "packages/lib"]);
    assert!(!o.stdout.contains("packages/lib"), "{}", o.stdout);
    let shallow = run(&[
        "packages/app/src/index.ts",
        "-f",
        "text",
        "--max-depth",
        "1",
    ]);
    assert!(
        shallow
            .stdout
            .contains("index.ts -> packages/app/src/cycle-a.ts")
    );
    assert!(
        !shallow.stdout.contains("cycle-a.ts -> "),
        "{}",
        shallow.stdout
    );
}

#[test]
fn do_not_follow_keeps_the_module_but_not_its_imports() {
    let d = project(&[
        ("src/a.ts", "import './gen';\n"),
        ("src/gen.ts", "import './b';\n"),
        ("src/b.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src/a.ts"], "doNotFollow": ["src/gen.ts"] }"#,
        ),
    ]);
    let o = run_in(d.path(), &["-f", "text"]);
    assert!(o.stdout.contains("src/a.ts -> src/gen.ts"), "{}", o.stdout);
    assert!(!o.stdout.contains("gen.ts -> "), "{}", o.stdout);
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
fn removed_flags_and_formats_are_rejected() {
    for args in [
        &["--compat"][..],
        &["--include-only", "src"],
        &["--do-not-follow", "src"],
        &["--exclude", "src"],
        &["fmt", "result.json"],
        &["-f", "err"],
        &["-f", "err-long"],
        &["-f", "json-depcruise"],
        &["-o", "result.json"],
        &["--output", "result.json"],
        &["--color", "never"],
        &["--no-config"],
        &["--force"],
        &["migrate", "--json"],
    ] {
        assert_eq!(run(args).result, CliRunResult::InvalidOptions, "{args:?}");
    }
}

#[test]
fn config_discovery() {
    let d = project(&[
        ("src/a.ts", "import './a';\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "rules": { "circular-dependencies": "off" } }"#,
        ),
    ]);
    assert_eq!(run_in(d.path(), &[]).result, CliRunResult::Success);
    let explicit = run_in(d.path(), &["--config", ".oxcruiserc.json"]);
    assert_eq!(explicit.result, CliRunResult::Success);
    let missing = run_in(d.path(), &["--config", "nope.json"]);
    assert_eq!(missing.result, CliRunResult::InvalidOptions);
    assert!(
        missing.stderr.contains("does not exist"),
        "{}",
        missing.stderr
    );
}

#[test]
fn config_errors_are_reported_together() {
    let d = project(&[
        ("src/a.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "rules": { "circular-dependancies": "error", "layers": { "level": "error", "allow": { "x": [] } } } }"#,
        ),
    ]);
    let o = run_in(d.path(), &[]);
    assert_eq!(o.result, CliRunResult::InvalidOptions);
    insta::assert_snapshot!("config_errors", o.stderr);
}

#[test]
fn dependency_cruiser_config_is_not_discovered() {
    // only `oxcruise --migrate` reads these; a check runs with the defaults and says nothing
    let d = project(&[
        ("src/a.ts", "import './b';\n"),
        ("src/b.ts", "export {};\n"),
        ("package.json", r#"{ "main": "src/a.ts" }"#),
        (
            ".dependency-cruiser.json",
            r#"{ "forbidden": [{ "name": "no-b", "severity": "error", "from": {}, "to": { "path": "b" } }] }"#,
        ),
    ]);
    let o = run_in(d.path(), &["src", "-f", "text"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    assert!(o.stderr.is_empty(), "{}", o.stderr);
    // ... and an explicit --config still goes through the oxcruise loader
    let explicit = run_in(d.path(), &["src", "-c", ".dependency-cruiser.json"]);
    assert_eq!(explicit.result, CliRunResult::InvalidOptions);
    assert!(
        explicit.stderr.contains("unknown field"),
        "{}",
        explicit.stderr
    );
}

#[test]
fn dead_forbid_rules_warn_on_stderr() {
    let d = project(&[
        ("src/a.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "forbid": [{ "name": "typo", "from": "scr/**", "to": "x" }] }"#,
        ),
    ]);
    let o = run_in(d.path(), &[]);
    assert_eq!(o.result, CliRunResult::Success);
    assert!(
        o.stderr
            .contains("warning: rule `typo`: its `from` matched no module"),
        "{}",
        o.stderr
    );
    assert!(!o.stdout.contains("typo"), "{}", o.stdout);
}

#[test]
fn typescript_config_is_evaluated_by_node() {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let d = project(&[
        ("src/a.ts", "import './a';\n"),
        (
            "oxcruise.config.ts",
            "const entries: string[] = ['src'];\nexport default { entries, rules: { 'circular-dependencies': 'warn' as const } };\n",
        ),
    ]);
    let o = run_in(d.path(), &[]);
    assert_eq!(
        o.result,
        CliRunResult::Success,
        "{}\n{}",
        o.stdout,
        o.stderr
    );
    assert!(
        o.stdout.contains("warn[circular-dependencies]"),
        "{}",
        o.stdout
    );
}

#[test]
fn js_plugins_need_the_npm_package() {
    let d = project(&[
        ("src/a.ts", "export {};\n"),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "jsPlugins": ["./plugin.ts"] }"#,
        ),
    ]);
    let o = run_in(d.path(), &[]);
    assert_eq!(o.result, CliRunResult::InvalidOptions);
    assert!(o.stderr.contains("need the npm package"), "{}", o.stderr);
}

#[test]
fn migrate_writes_a_typescript_config() {
    let d = project(&[(
        ".dependency-cruiser.json",
        r#"{
            "forbidden": [
              { "name": "no-circular", "severity": "warn", "from": {}, "to": { "circular": true } },
              { "name": "needs-license", "severity": "error", "from": {}, "to": { "license": "GPL" } },
              { "name": "feature-isolation", "severity": "error", "comment": "features stay apart",
                "from": { "path": "^src/features/([^/]+)/" },
                "to": { "path": "^src/features/", "pathNot": "^src/features/$1/" } },
              { "name": "not-in-prod", "severity": "info", "from": { "path": "^src" }, "to": { "path": "[.]spec[.]ts$" } }
            ],
            "options": { "doNotFollow": { "path": "node_modules" }, "webpackConfig": { "fileName": "webpack.config.js" } }
          }"#,
    )]);
    let p = d.path();
    let o = run_in(p, &["--migrate"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    let written = std::fs::read_to_string(p.join("oxcruise.config.ts")).unwrap();
    insta::assert_snapshot!("migrate_ts", written);
    insta::assert_snapshot!("migrate_stderr", o.stderr);

    // refuses to clobber; -c with a .json name writes JSON with a $schema
    let again = run_in(p, &["--migrate"]);
    assert_eq!(again.result, CliRunResult::InvalidOptions);
    assert!(again.stderr.contains("already exists"), "{}", again.stderr);
    assert_eq!(
        run_in(p, &["--migrate", "-c", ".oxcruiserc.json"]).result,
        CliRunResult::Success
    );
    let json = std::fs::read_to_string(p.join(".oxcruiserc.json")).unwrap();
    assert!(json.contains("\"$schema\""), "{json}");
    // the migrated JSON config loads and runs
    std::fs::remove_file(p.join("oxcruise.config.ts")).unwrap();
    std::fs::remove_file(p.join(".dependency-cruiser.json")).unwrap();
    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::write(p.join("src/a.ts"), "export {};\n").unwrap();
    let again = run_in(p, &["src"]);
    assert!(
        matches!(
            again.result,
            CliRunResult::Success | CliRunResult::FoundErrors { .. }
        ),
        "{}",
        again.stderr
    );

    let none = run_in(tempfile::tempdir().unwrap().path(), &["--migrate"]);
    assert_eq!(none.result, CliRunResult::InvalidOptions);
    assert!(none.stderr.contains("--migrate=FILE"), "{}", none.stderr);

    // an explicit source, anywhere
    let q = project(&[(
        "legacy/dc.json",
        r#"{ "forbidden": [{ "name": "no-b", "severity": "error", "from": {}, "to": { "path": "b" } }] }"#,
    )]);
    let o = run_in(q.path(), &["--migrate=legacy/dc.json"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    assert!(q.path().join("oxcruise.config.ts").is_file());
}

#[test]
fn init_writes_a_config_that_loads() {
    let d = project(&[("src/a.ts", "export {};\n")]);
    let p = d.path();
    let o = run_in(p, &["--init"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    assert!(o.stdout.starts_with("wrote "), "{}", o.stdout);
    let ts = std::fs::read_to_string(p.join("oxcruise.config.ts")).unwrap();
    insta::assert_snapshot!("init_ts", ts);

    let again = run_in(p, &["--init"]);
    assert_eq!(again.result, CliRunResult::InvalidOptions);
    assert!(again.stderr.contains("already exists"), "{}", again.stderr);

    let o = run_in(p, &["--init", "-c", ".oxcruiserc.json"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    let json = std::fs::read_to_string(p.join(".oxcruiserc.json")).unwrap();
    insta::assert_snapshot!("init_json", json);

    // the written JSON config is picked up and runs (the .ts one needs Node, so go through -c)
    let ran = run_in(p, &["src", "-c", ".oxcruiserc.json"]);
    assert_eq!(ran.result, CliRunResult::Success, "{}", ran.stderr);
}

#[test]
fn rules_table_and_json() {
    let table = run(&["--rules"]);
    assert_eq!(table.result, CliRunResult::Success);
    insta::assert_snapshot!("rules_table", table.stdout);

    let json = run(&["--rules", "-f", "json"]);
    assert_eq!(json.result, CliRunResult::Success);
    let rules: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert!(
        rules
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "circular-dependencies" && r["category"] == "correctness")
    );

    let bad = run(&["--rules", "-f", "dot"]);
    assert_eq!(bad.result, CliRunResult::InvalidOptions);
}

#[test]
fn print_config_fills_categories() {
    let d = project(&[(
        ".oxcruiserc.json",
        r#"{ "entries": ["src"], "categories": { "style": "warn" } }"#,
    )]);
    let o = run_in(d.path(), &["--print-config"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["entries"], serde_json::json!(["src"]));
    assert_eq!(
        v["categories"],
        serde_json::json!({
            "correctness": "error", "suspicious": "warn", "style": "warn",
            "restriction": "off"
        })
    );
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

#[test]
fn modes_conflict() {
    for args in [
        &["--init", "--rules"][..],
        &["--init", "--migrate"],
        &["--rules", "--print-config"],
        &["--init", "src"],
        &["--migrate", "--quiet"],
        &["--rules", "--fix"],
        &["--rules", "--threads", "2"],
        &["--print-config", "--production"],
        &["--print-config", "--rule", "unused-exports=off"],
        &["--print-config", "src"],
        &["--print-config", "-f", "json"],
    ] {
        let o = run(args);
        assert_eq!(o.result.code(), 2, "{args:?}");
        assert_eq!(o.result, CliRunResult::InvalidOptions, "{args:?}");
    }
}

#[test]
fn help_lists_the_sections() {
    let o = run(&["--help"]);
    insta::assert_snapshot!("help", o.stdout);
}

#[test]
fn help_and_version_succeed() {
    for a in ["--help", "--version"] {
        let o = run(&[a]);
        assert_eq!(o.result, CliRunResult::Success);
        assert!(o.stdout.contains("oxcruise"), "{}", o.stdout);
    }
    assert_eq!(run(&["--nope"]).result, CliRunResult::InvalidOptions);
}

fn unused_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unused")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn report(o: &Out) -> String {
    format!(
        "exit: {}\n--- stdout\n{}\n--- stderr\n{}",
        o.result.code(),
        o.stdout,
        o.stderr
    )
}

#[test]
fn unused_rules_report_exports_dependencies_and_files() {
    let o = run_in(&unused_fixture(), &["-f", "github"]);
    insta::assert_snapshot!("unused_github", report(&o));
}

#[test]
fn production_leaves_tests_out() {
    let o = run_in(&unused_fixture(), &["-f", "github", "--production"]);
    insta::assert_snapshot!("unused_production", report(&o));
}

#[test]
fn fix_removes_unused_exports_and_dependencies() {
    let dir = std::env::temp_dir().join(format!("oxcruise-unused-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&unused_fixture(), &dir);

    let first = run_in(&dir, &["-f", "github", "--fix"]);
    let read = |p: &str| std::fs::read_to_string(dir.join(p)).unwrap();
    insta::assert_snapshot!("unused_fix_report", report(&first));
    insta::assert_snapshot!("unused_fix_util", read("src/util.ts"));
    insta::assert_snapshot!("unused_fix_api", read("src/api.ts"));
    insta::assert_snapshot!("unused_fix_package", read("package.json"));

    // a second pass has nothing left to repair: neighbouring unused dependencies go in one run
    let second = run_in(&dir, &["-f", "github", "--fix"]);
    insta::assert_snapshot!("unused_fix_second", report(&second));
    let third = run_in(&dir, &["-f", "github"]);
    insta::assert_snapshot!("unused_fix_third", report(&third));
    let _ = std::fs::remove_dir_all(&dir);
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
fn type_only_dependencies_reports_runtime_deps_only_imported_for_types() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "demo",
              "main": "src/index.ts",
              "scripts": { "check": "script-pkg run" },
              "dependencies": {
                "type-only-pkg": "^1.0.0",
                "runtime-pkg": "^1.0.0",
                "unused-pkg": "^1.0.0",
                "ignored-type-pkg": "^1.0.0",
                "script-pkg": "^1.0.0"
              },
              "devDependencies": {
                "dev-type-pkg": "^1.0.0"
              }
            }"#,
        ),
        (
            "src/index.ts",
            r#"
            import type { A } from 'type-only-pkg';
            import type { B } from 'runtime-pkg';
            import { bVal } from 'runtime-pkg';
            import type { C } from 'dev-type-pkg';
            import type { D } from 'ignored-type-pkg';
            import type { E } from 'script-pkg';
            export type All = [A, B, C, D, E];
            export const val = bVal;
            "#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "type-only-dependencies": { "level": "error", "ignore": ["ignored-*"] }
              }
            }"#,
        ),
    ]);

    let o = run_in(d.path(), &["-f", "json"]);
    assert_eq!(o.result.code(), 1, "{}\n{}", o.stdout, o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert_eq!(viols[0]["rule"], "type-only-dependencies");
    assert_eq!(viols[0]["from"], "package.json");
    assert!(
        viols[0]["message"]
            .as_str()
            .unwrap()
            .contains("type-only-pkg"),
        "{viols:#?}"
    );
}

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
fn barrel_files_flags_pure_reexport_barrels_and_respects_entries() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "demo", "main": "src/index.ts" }"#,
        ),
        ("src/index.ts", "export * from './components/index';\n"),
        (
            "src/components/index.ts",
            "export { Button } from './Button';\nexport { Input } from './Input';\n",
        ),
        ("src/components/star.ts", "export * from './Button';\n"),
        (
            "src/components/mixed.ts",
            "export { Button } from './Button';\nexport const localVal = 1;\n",
        ),
        ("src/components/Button.ts", "export const Button = 'btn';\n"),
        ("src/components/Input.ts", "export const Input = 'inp';\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "barrel-files": { "level": "error", "minReexports": 2 }
              }
            }"#,
        ),
    ]);

    let o = run_in(d.path(), &["-f", "json"]);
    assert_eq!(o.result.code(), 1, "{}\n{}", o.stdout, o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    let paths: Vec<&str> = viols.iter().map(|x| x["from"].as_str().unwrap()).collect();
    // src/index.ts is skipped (package entry), mixed.ts has a local export,
    // components/index.ts has 2 re-export sources, components/star.ts has `export *`.
    assert_eq!(
        paths,
        vec!["src/components/index.ts", "src/components/star.ts"],
        "{viols:#?}"
    );
}

#[test]
fn unused_exports_ignore_tagged_supports_extended_and_custom_jsdoc_tags() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "demo", "main": "src/index.ts" }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        (
            "src/lib.ts",
            r#"
export const used = 1;

/** @alpha */
export const alphaApi = 2;

/** @beta */
export const betaApi = 3;

/** @deprecated */
export const oldApi = 4;

/** @expected-unused */
export const customTagged = 5;

/** @other-tag */
export const stillUnused = 6;
"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-exports": {
                  "level": "error",
                  "ignoreTagged": ["@alpha", "@beta", "@deprecated", "@expected-unused"]
                }
              }
            }"#,
        ),
    ]);

    let o = run_in(d.path(), &["-f", "json"]);
    assert_eq!(o.result.code(), 1, "{}\n{}", o.stdout, o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert!(
        viols[0]["message"]
            .as_str()
            .unwrap()
            .contains("stillUnused"),
        "{viols:#?}"
    );

    // Invalid tag syntax exits 2.
    let bad = run_in(
        d.path(),
        &["--rule", r#"unused-exports:ignoreTagged=["@123bad"]"#],
    );
    assert_eq!(bad.result, CliRunResult::InvalidOptions);
}

#[test]
fn framework_convention_exports_are_recognized_under_include_entry_exports() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "next-app", "dependencies": { "next": "^15.0.0" } }"#,
        ),
        (
            "app/page.tsx",
            r#"
export const metadata = { title: 'Home' };
export function generateMetadata() { return { title: 'Home' }; }
export const strayHelper = 42;
export default function Page() { return null; }
"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["app"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-exports": { "level": "error", "includeEntryExports": true }
              }
            }"#,
        ),
    ]);

    let o = run_in(d.path(), &["-f", "json"]);
    assert_eq!(o.result.code(), 1, "{}\n{}", o.stdout, o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    // `default`, `metadata`, and `generateMetadata` are recognized Next.js exports;
    // only `strayHelper` is reported.
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert!(
        viols[0]["message"]
            .as_str()
            .unwrap()
            .contains("strayHelper"),
        "{viols:#?}"
    );
}

#[test]
fn unused_modules_warns_when_it_finds_no_entry_point() {
    let d = project(&[
        ("package.json", r#"{ "name": "p" }"#),
        ("src/a.ts", "import \"./b\";\n"),
        ("src/b.ts", "export const b = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{ "categories": { "correctness": "off", "suspicious": "off" }, "rules": { "unused-modules": "error" } }"#,
        ),
    ]);
    let o = run_in(d.path(), &["-f", "github", "src"]);
    insta::assert_snapshot!("unused_modules_without_entry", report(&o));
    // an entry point makes the warning go away
    std::fs::write(
        d.path().join("package.json"),
        r#"{ "name": "p", "main": "src/a.ts" }"#,
    )
    .unwrap();
    let o = run_in(d.path(), &["-f", "github", "src"]);
    assert!(!o.stderr.contains("no entry point"), "{}", o.stderr);
}

fn extract_viz_data(html: &str) -> serde_json::Value {
    let prefix = "globalThis.OXCRUISE_DATA = JSON.parse('";
    let start = html.find(prefix).expect("inline OXCRUISE_DATA") + prefix.len();
    let end = html[start..]
        .find("');</script>")
        .expect("end of OXCRUISE_DATA");
    let raw = &html[start..start + end];
    let unescaped = raw
        .replace("\\u2028", "\u{2028}")
        .replace("\\u2029", "\u{2029}")
        .replace("\\u003c", "<")
        .replace("\\'", "'")
        .replace("\\\\", "\\");
    serde_json::from_str(&unescaped).expect("valid VizData JSON")
}

#[test]
fn visualize_writes_the_site_and_does_not_gate() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("report.html");
    let arg = format!("--visualize={}", target.display());
    let o = run(&["packages", &arg]);
    // the monorepo has errors, but the mode shows the graph and exits 0
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    assert!(o.stderr.contains("wrote "), "{}", o.stderr);
    assert!(o.stdout.is_empty(), "{}", o.stdout);
    assert!(target.is_file());
    let html = std::fs::read_to_string(&target).unwrap();
    assert!(html.contains("<style>"));
    assert!(!html.contains("src=\"app.js\""));
    let v = extract_viz_data(&html);
    assert_eq!(v["version"], 4);
    assert!(v["modules"]["name"].as_array().unwrap().len() > 5);
    assert!(
        v["workspacePackages"]
            .as_array()
            .is_some_and(|w| !w.is_empty())
    );

    // Passing an existing directory writes `<dir>/index.html` as a single self-contained file.
    let existing_dir = dir.path().join("existing-dir");
    std::fs::create_dir_all(&existing_dir).unwrap();
    let dir_arg = format!("--visualize={}", existing_dir.display());
    let o2 = run(&["packages", &dir_arg]);
    assert_eq!(o2.result, CliRunResult::Success, "{}", o2.stderr);
    assert!(existing_dir.join("index.html").is_file());
    assert!(!existing_dir.join("data.js").exists());
}

#[test]
fn visualize_supports_symbols_and_production() {
    let d = project(&[
        ("package.json", r#"{ "name": "p", "main": "src/a.ts" }"#),
        (
            "src/a.ts",
            "import { x } from './b';\nexport const a = x;\n",
        ),
        (
            "src/b.ts",
            "export const x = 1;\nexport const unused = 2;\n",
        ),
    ]);
    let out = d.path().join("report.html");
    let vis_arg = format!("--visualize={}", out.display());
    let o = run_in(d.path(), &["src", &vis_arg, "--symbols", "--production"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    let html = std::fs::read_to_string(&out).unwrap();
    let v = extract_viz_data(&html);
    assert_eq!(v["version"], 4);
    assert_eq!(v["symbols"], true);
    assert_eq!(v["production"], true);
}

#[test]
fn open_flag_requires_visualize() {
    assert_eq!(run(&["--open"]).result, CliRunResult::InvalidOptions);
}

#[test]
fn visualize_defaults_to_oxcruise_report_in_the_cwd() {
    let d = project(&[("src/a.ts", "import './b'\n"), ("src/b.ts", "export {}\n")]);
    let o = run_in(d.path(), &["src", "--visualize"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    assert!(d.path().join("oxcruise-report.html").is_file());
}

#[test]
fn visualize_refuses_check_only_flags() {
    for flag in [
        &["-f", "json"][..],
        &["--fix"],
        &["--quiet"],
        &["--max-warnings", "0"],
        &["--affected"],
        &["--affected-files", "src/a.ts"],
    ] {
        let mut args = vec!["--visualize"];
        args.extend_from_slice(flag);
        assert_eq!(run(&args).result, CliRunResult::InvalidOptions, "{flag:?}");
    }
    for f in ["dot", "mermaid"] {
        assert_eq!(
            run(&["packages", "-f", f]).result,
            CliRunResult::InvalidOptions,
            "{f}"
        );
    }
}

#[test]
fn visualize_diff_computes_structural_diff_blast_radius_and_is_deterministic() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "demo", "version": "1.0.0", "dependencies": { "foo": "^1.0.0" } }"#,
        ),
        ("src/app.ts", "import './mid';\n"),
        ("src/mid.ts", "import './leaf';\n"),
        ("src/leaf.ts", "export const x = 1;\n"),
        ("src/removed.ts", "export const old = 1;\n"),
        ("src/unchanged.ts", "export const u = 1;\n"),
    ]);

    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(d.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);

    // Mutate working tree:
    // - modify leaf.ts and mid.ts (add import to added.ts)
    // - add added.ts
    // - delete removed.ts
    // - bump package.json version and foo dependency
    std::fs::write(
        d.path().join("package.json"),
        r#"{ "name": "demo", "version": "1.1.0", "dependencies": { "foo": "^1.2.0" } }"#,
    )
    .unwrap();
    std::fs::write(d.path().join("src/leaf.ts"), "export const x = 2;\n").unwrap();
    std::fs::write(d.path().join("src/added.ts"), "export const a = 1;\n").unwrap();
    std::fs::write(
        d.path().join("src/mid.ts"),
        "import './leaf';\nimport './added';\n",
    )
    .unwrap();
    std::fs::remove_file(d.path().join("src/removed.ts")).unwrap();

    // Invalid ref exits 2.
    let bad = run_in(
        d.path(),
        &["src", "--visualize=bad.html", "--diff=nonexistent-ref"],
    );
    assert_eq!(bad.result, CliRunResult::InvalidOptions, "{}", bad.stderr);

    // Run across 1, 2, and 8 threads and verify identical VizData.
    let mut reference: Option<serde_json::Value> = None;
    for threads in ["1", "2", "8"] {
        let out = d.path().join(format!("diff-{threads}.html"));
        let vis_arg = format!("--visualize={}", out.display());
        let o = run_in(
            d.path(),
            &["src", &vis_arg, "--diff=HEAD", "--threads", threads],
        );
        assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
        let html = std::fs::read_to_string(&out).unwrap();
        let mut v = extract_viz_data(&html);
        v["generatedAt"] = serde_json::json!(0);
        if let Some(ref expected) = reference {
            assert_eq!(
                &v, expected,
                "diff output must match across threads={threads}"
            );
        } else {
            let diff = &v["diff"];
            assert_eq!(diff["baseRef"], "HEAD");
            assert_eq!(diff["addedModules"], 1);
            assert_eq!(diff["removedModules"], 1);
            assert_eq!(diff["modifiedModules"], 2); // leaf.ts + mid.ts
            assert_eq!(diff["impactedModules"], 1); // app.ts (depth 1)
            assert_eq!(diff["addedEdges"], 1); // mid.ts -> added.ts
            assert_eq!(diff["maxBlastDepth"], 1);
            let pkg_changes = diff["packageChanges"].as_array().unwrap();
            assert_eq!(pkg_changes.len(), 2);
            reference = Some(v);
        }
    }

    // `--visualize --diff src` treats `src` as a positional entry path (not `--diff`'s GIT_REF).
    let pos_out = d.path().join("pos.html");
    let pos_arg = format!("--visualize={}", pos_out.display());
    let pos = run_in(d.path(), &[&pos_arg, "--diff", "src"]);
    assert_eq!(pos.result, CliRunResult::Success, "{}", pos.stderr);

    // Commit changes to verify clean-branch `headLabel` (no "(working tree)") and zero-diff fast path.
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "second"]);

    let clean_prev = d.path().join("clean-prev.html");
    let prev_arg = format!("--visualize={}", clean_prev.display());
    let prev = run_in(d.path(), &["src", &prev_arg, "--diff=HEAD~1"]);
    assert_eq!(prev.result, CliRunResult::Success, "{}", prev.stderr);
    let prev_v = extract_viz_data(&std::fs::read_to_string(&clean_prev).unwrap());
    assert!(
        !prev_v["diff"]["headLabel"]
            .as_str()
            .unwrap()
            .contains("(working tree)"),
        "clean branch must not be labeled as working tree: {}",
        prev_v["diff"]["headLabel"]
    );

    let clean_head = d.path().join("clean-head.html");
    let head_arg = format!("--visualize={}", clean_head.display());
    let head = run_in(d.path(), &["src", &head_arg, "--diff=HEAD"]);
    assert_eq!(head.result, CliRunResult::Success, "{}", head.stderr);
    let head_v = extract_viz_data(&std::fs::read_to_string(&clean_head).unwrap());
    assert_eq!(head_v["diff"]["addedModules"], 0);
    assert_eq!(head_v["diff"]["removedModules"], 0);
    assert_eq!(head_v["diff"]["modifiedModules"], 0);
}

#[test]
fn visualize_diff_with_folder_structure_does_not_panic_and_diffs_violations() {
    let d = project(&[
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "folder-structure": {
                  "level": "error",
                  "folders": [{ "path": "src", "case": "kebab-case" }]
                }
              }
            }"#,
        ),
        ("src/good-file.ts", "export const a = 1;\n"),
        ("src/BadOld.ts", "export const b = 2;\n"),
    ]);
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(d.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);

    // Resolve old BadOld.ts violation and introduce BadNew.ts violation.
    std::fs::remove_file(d.path().join("src/BadOld.ts")).unwrap();
    std::fs::write(d.path().join("src/BadNew.ts"), "export const c = 3;\n").unwrap();

    let out = d.path().join("fs-diff.html");
    let vis_arg = format!("--visualize={}", out.display());
    let o = run_in(d.path(), &["src", &vis_arg, "--diff=HEAD"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    let v = extract_viz_data(&std::fs::read_to_string(&out).unwrap());
    assert_eq!(v["diff"]["addedViolations"], 1);
    assert_eq!(v["diff"]["resolvedViolations"], 1);
}

#[test]
fn check_diff_gates_only_newly_introduced_violations() {
    let d = project(&[
        (
            "oxcruise.config.json",
            r#"{
              "entries": ["src/index.ts"],
              "categories": { "correctness": "error", "suspicious": "error" },
              "rules": {
                "circular-dependencies": "error",
                "unused-exports": "warn"
              }
            }"#,
        ),
        ("src/index.ts", "import './old-a';\n"),
        (
            "src/old-a.ts",
            "import './old-b';\nexport const oldUnused = 1;\n",
        ),
        ("src/old-b.ts", "import './old-a';\n"),
    ]);
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(d.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);

    // Baseline check (without --diff) fails on the pre-existing cycle.
    let full = run_in(d.path(), &["-f", "json"]);
    assert_eq!(full.result.code(), 1, "{}", full.stderr);
    let full_json: serde_json::Value = serde_json::from_str(&full.stdout).unwrap();
    assert!(full_json["summary"]["error"].as_u64().unwrap() >= 1);

    // Zero-diff fast path: working tree == HEAD -> 0 newly introduced violations, exits 0.
    let clean = run_in(d.path(), &["--diff", "-f", "json"]);
    assert_eq!(clean.result, CliRunResult::Success, "{}", clean.stderr);
    let clean_json: serde_json::Value = serde_json::from_str(&clean.stdout).unwrap();
    assert_eq!(clean_json["violations"].as_array().unwrap().len(), 0);
    assert_eq!(clean_json["summary"]["error"], 0);
    assert_eq!(clean_json["summary"]["warn"], 0);

    // Invalid ref exits 2.
    assert_eq!(
        run_in(d.path(), &["--diff=nonexistent-ref"]).result,
        CliRunResult::InvalidOptions
    );

    // Introduce a new cycle and a new unused export in working tree while old ones remain.
    std::fs::write(
        d.path().join("src/index.ts"),
        "import './old-a';\nimport './new-a';\n",
    )
    .unwrap();
    std::fs::write(
        d.path().join("src/new-a.ts"),
        "import './new-b';\nexport const newUnused = 2;\n",
    )
    .unwrap();
    std::fs::write(d.path().join("src/new-b.ts"), "import './new-a';\n").unwrap();

    // Check mode `--diff=HEAD` reports ONLY the newly introduced cycle and unused export,
    // and is deterministic across 1, 2, and 8 threads.
    let mut first_stdout = String::new();
    for threads in ["1", "2", "8"] {
        let o = run_in(
            d.path(),
            &["--diff=HEAD", "-f", "json", "--threads", threads],
        );
        assert_eq!(o.result.code(), 1, "{}", o.stderr);
        if first_stdout.is_empty() {
            first_stdout = o.stdout.clone();
        } else {
            assert_eq!(
                o.stdout, first_stdout,
                "diff output differed on threads={threads}"
            );
        }
        let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
        let viols = v["violations"].as_array().unwrap();
        assert_eq!(viols.len(), 2, "expected only 2 new violations: {viols:#?}");
        assert!(
            viols
                .iter()
                .all(|x| !x["from"].as_str().unwrap().contains("old-"))
        );
        assert!(viols.iter().any(|x| x["rule"] == "circular-dependencies"));
        assert!(viols.iter().any(|x| x["rule"] == "unused-exports"));
    }

    // Bare `--diff` with positional path treats `src/index.ts` as path, not GIT_REF.
    let bare = run_in(d.path(), &["--diff", "src/index.ts", "-f", "json"]);
    assert_eq!(bare.result.code(), 1, "{}", bare.stderr);

    // `--quiet` hides warnings while still failing on errors; `--max-warnings=0` works.
    let quiet = run_in(d.path(), &["--diff=HEAD", "--quiet", "-f", "json"]);
    assert_eq!(quiet.result.code(), 1, "{}", quiet.stderr);
    let quiet_json: serde_json::Value = serde_json::from_str(&quiet.stdout).unwrap();
    assert_eq!(quiet_json["violations"].as_array().unwrap().len(), 1);
    assert_eq!(quiet_json["violations"][0]["rule"], "circular-dependencies");

    // Commit and test merge-base range `--diff=HEAD~1...HEAD`.
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "add new cycle"]);
    let range = run_in(d.path(), &["--diff=HEAD~1...HEAD", "-f", "json"]);
    assert_eq!(range.result.code(), 1, "{}", range.stderr);
    let range_json: serde_json::Value = serde_json::from_str(&range.stdout).unwrap();
    assert_eq!(range_json["violations"].as_array().unwrap().len(), 2);

    // Conflicts with incompatible flags.
    for args in [
        &["--diff", "--affected"][..],
        &["--diff", "--affected-files", "src/index.ts"],
        &["--diff", "--write-baseline", "base.json"],
        &["--diff", "--prune-baseline", "base.json"],
        &["--diff", "--init"],
        &["--diff", "--rules"],
    ] {
        assert_eq!(
            run_in(d.path(), args).result,
            CliRunResult::InvalidOptions,
            "{args:?}"
        );
    }
}

fn folder_structure_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/folder-structure")
}

#[test]
fn folder_structure_reports_the_seeded_violations() {
    let cwd = folder_structure_fixture();
    let text = run_in(&cwd, &[]);
    assert_eq!(text.result.code(), 1, "{}", report(&text));
    insta::assert_snapshot!("folder_structure_text", report(&text));
    let json = run_in(&cwd, &["-f", "json"]);
    assert_eq!(json.result.code(), 1);
    insta::assert_snapshot!("folder_structure_json", json.stdout);
}

#[test]
fn folder_structure_is_the_same_at_any_thread_count() {
    let cwd = folder_structure_fixture();
    let one = run_in(&cwd, &["-f", "json", "--threads", "1"]);
    for n in ["2", "8"] {
        let many = run_in(&cwd, &["-f", "json", "--threads", n]);
        assert_eq!(one.stdout, many.stdout, "{n} threads");
    }
}

#[test]
fn folder_structure_follows_overrides_by_path() {
    let d = tempfile::tempdir().unwrap();
    copy_dir(&folder_structure_fixture(), d.path());
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.path().join(".oxcruiserc.json")).unwrap())
            .unwrap();
    config["overrides"] = serde_json::json!([
        // a missing file is scoped by its own path
        { "files": "src/pages/about/**", "rules": { "folder-structure": "off" } },
        // an override without a level changes the options and keeps the level
        { "files": "src/modules/**", "rules": { "folder-structure": { "folders": [
            { "path": "src/modules/{m}", "allow": "!helpers" }
        ] } } }
    ]);
    std::fs::write(
        d.path().join(".oxcruiserc.json"),
        serde_json::to_string(&config).unwrap(),
    )
    .unwrap();
    let o = run_in(d.path(), &["-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let froms: Vec<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["from"].as_str().unwrap())
        .collect();
    assert!(
        !froms.iter().any(|f| f.starts_with("src/pages/about")),
        "{froms:?}"
    );
    // `utils` is allowed by the override's options, and the components are in no override
    assert!(!froms.contains(&"src/modules/cart/utils"), "{froms:?}");
    assert!(
        froms.contains(&"src/components/Card/Card.test.tsx"),
        "{froms:?}"
    );
}

fn folder_dependencies_project() -> tempfile::TempDir {
    project(&[
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "visibility": { "level": "error", "folders": [
                  { "path": "src/features/{f}", "public": "index.ts", "message": "Import a feature through its index.ts." },
                  { "path": "**", "private": "internal" }
                ] },
                "circular-dependencies": { "level": "error", "folders": [{ "path": "src/features/{f}" }] }
              }
            }"#,
        ),
        // a deep dependency into a feature
        (
            "src/app.ts",
            "import './features/cart/model';\nimport './features/cart';\nimport './lib/internal/secret';\n",
        ),
        ("src/features/cart/index.ts", "export {};\n"),
        (
            "src/features/cart/model.ts",
            "import '../pay';\nexport {};\n",
        ),
        // an `internal/` folder of another folder, and a cycle between two features
        ("src/lib/internal/secret.ts", "export {};\n"),
        (
            "src/features/pay/index.ts",
            "import '../cart';\nexport {};\n",
        ),
    ])
}

#[test]
fn visibility_and_folder_cycles_report_the_seeded_violations() {
    let d = folder_dependencies_project();
    let o = run_in(d.path(), &[]);
    assert_eq!(o.result.code(), 1, "{}", report(&o));
    insta::assert_snapshot!("folder_dependencies_text", report(&o));
}

#[test]
fn folder_cycles_are_the_same_at_any_thread_count() {
    let d = folder_dependencies_project();
    let one = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    for n in ["2", "8"] {
        let many = run_in(d.path(), &["-f", "json", "--threads", n]);
        assert_eq!(one.stdout, many.stdout, "{n} threads");
    }
}

#[test]
fn an_override_that_switches_visibility_off_keeps_folder_structure() {
    let d = folder_dependencies_project();
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.path().join(".oxcruiserc.json")).unwrap())
            .unwrap();
    config["rules"]["folder-structure"] = serde_json::json!({
        "folders": [{ "path": "src/features/{f}", "require": "README.md" }]
    });
    config["overrides"] = serde_json::json!([
        { "files": "src/**", "rules": { "visibility": "off" } }
    ]);
    std::fs::write(
        d.path().join(".oxcruiserc.json"),
        serde_json::to_string(&config).unwrap(),
    )
    .unwrap();
    let o = run_in(d.path(), &["-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let rules: Vec<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["rule"].as_str().unwrap())
        .collect();
    assert!(!rules.contains(&"visibility"), "{rules:?}");
    assert!(rules.contains(&"folder-structure"), "{rules:?}");
    assert!(rules.contains(&"circular-dependencies"), "{rules:?}");
}

#[test]
fn mdx_entries_keep_components_alive_and_overrides_silence_mdx_exports() {
    let d = project(&[
        ("package.json", r#"{"name": "docs-site"}"#),
        (
            ".oxcruiserc.json",
            r#"{
                "entries": ["src", "docs/articles/**/article.mdx"],
                "rules": {
                    "unused-modules": {
                        "level": "error",
                        "entries": ["docs/articles/**/article.mdx"]
                    },
                    "unused-exports": "error"
                },
                "overrides": [
                    {
                        "files": "**/*.mdx",
                        "rules": { "unused-exports": "off" }
                    }
                ]
            }"#,
        ),
        (
            "src/components/FeatureTable.tsx",
            "export function FeatureTable() { return null; }\n",
        ),
        (
            "src/components/Unused.tsx",
            "export function Unused() { return null; }\n",
        ),
        (
            "docs/articles/intro/article.mdx",
            "---\ntitle: Intro\n---\n\nimport { FeatureTable } from '../../../src/components/FeatureTable'\nexport const meta = { title: 'Intro' }\n# Intro\n\n<FeatureTable />\n",
        ),
    ]);

    let o = run_in(d.path(), &["-f", "json"]);
    assert_eq!(o.result.code(), 1, "{}", o.stdout);
    assert!(
        !o.stderr.contains("could not parse"),
        "unexpected parse warning: {}",
        o.stderr
    );
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    let violations = v["violations"].as_array().unwrap();
    let summary: Vec<(&str, &str)> = violations
        .iter()
        .map(|x| (x["rule"].as_str().unwrap(), x["from"].as_str().unwrap()))
        .collect();
    assert!(
        summary.contains(&("unused-modules", "src/components/Unused.tsx")),
        "{summary:?}"
    );
    assert!(
        !summary
            .iter()
            .any(|(_, from)| *from == "src/components/FeatureTable.tsx"),
        "{summary:?}"
    );
    assert!(
        !summary
            .iter()
            .any(|(_, from)| *from == "docs/articles/intro/article.mdx"),
        "{summary:?}"
    );
}

#[test]
fn scripts_and_tool_configs_prevent_false_positives_and_are_deterministic() {
    let d = project(&[
        (
            "package.json",
            r#"{
                "name": "app",
                "scripts": {
                    "build": "cross-env NODE_ENV=production tsc --noEmit && vite build",
                    "start": "node -r dotenv/config src/main.ts"
                },
                "dependencies": {
                    "dotenv": "16.0.0"
                },
                "devDependencies": {
                    "cross-env": "7.0.0",
                    "typescript": "5.0.0",
                    "vite": "6.0.0",
                    "@vitejs/plugin-react": "4.0.0",
                    "jest-environment-jsdom": "29.0.0",
                    "ts-jest": "29.0.0",
                    "allure-playwright": "3.0.0",
                    "@storybook/addon-essentials": "8.0.0",
                    "@storybook/react-vite": "8.0.0",
                    "@babel/preset-env": "7.0.0",
                    "unused-dev-pkg": "1.0.0"
                }
            }"#,
        ),
        (
            "node_modules/typescript/package.json",
            r#"{ "name": "typescript", "bin": { "tsc": "./bin/tsc" } }"#,
        ),
        (
            "node_modules/cross-env/package.json",
            r#"{ "name": "cross-env", "bin": "./src/bin/cross-env.js" }"#,
        ),
        (
            "node_modules/vite/package.json",
            r#"{ "name": "vite", "bin": "./bin/vite.js" }"#,
        ),
        (
            "node_modules/unused-dev-pkg/package.json",
            r#"{ "name": "unused-dev-pkg" }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
                "categories": { "correctness": "off", "suspicious": "off" },
                "entries": ["src", "e2e"],
                "rules": {
                    "unused-packages": {
                        "level": "error",
                        "sections": ["dependencies", "devDependencies"]
                    },
                    "unused-modules": "error",
                    "unused-exports": "error"
                }
            }"#,
        ),
        (
            "index.html",
            r#"<!doctype html><html><body><script type="module" src="/src/app.tsx"></script></body></html>"#,
        ),
        (
            "vite.config.ts",
            r#"import { defineConfig } from 'vite';
               import react from '@vitejs/plugin-react';
               export default defineConfig({ plugins: [react()] });"#,
        ),
        (
            "jest.config.ts",
            r#"export default {
                   testEnvironment: 'jsdom',
                   setupFilesAfterEnv: ['<rootDir>/src/setupTests'],
                   transform: { '^.+\\.tsx?$': 'ts-jest' }
               };"#,
        ),
        (
            "playwright.config.ts",
            r#"export default {
                   testDir: './e2e',
                   globalSetup: './e2e/global-setup.ts',
                   reporter: [['html'], ['allure-playwright']]
               };"#,
        ),
        (
            ".storybook/main.ts",
            r#"export default {
                   stories: ['../src/**/*.stories.@(ts|tsx)'],
                   addons: ['@storybook/addon-essentials'],
                   framework: '@storybook/react-vite'
               };"#,
        ),
        (
            "babel.config.js",
            r#"module.exports = { presets: ['@babel/env'] };"#,
        ),
        (
            "src/app.tsx",
            "import { helper } from './helper';\nexport const App = () => helper();\n",
        ),
        ("src/helper.ts", "export const helper = () => 42;\n"),
        ("src/setupTests.ts", "export const setupDone = true;\n"),
        (
            "src/Button.stories.tsx",
            "export const Primary = () => null;\n",
        ),
        (
            "e2e/global-setup.ts",
            "export default function setup() {}\n",
        ),
        ("e2e/home.spec.ts", "export const testCase = 1;\n"),
        ("src/dead.ts", "export const dead = 1;\n"),
    ]);

    let run1 = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    let run2 = run_in(d.path(), &["-f", "json", "--threads", "2"]);
    let run8 = run_in(d.path(), &["-f", "json", "--threads", "8"]);
    assert_eq!(run1.result.code(), 1, "{}", run1.stdout);
    assert_eq!(run1.stdout, run2.stdout, "1 vs 2 threads differed");
    assert_eq!(run1.stdout, run8.stdout, "1 vs 8 threads differed");

    let json: serde_json::Value = serde_json::from_str(&run1.stdout).unwrap();
    let violations: Vec<(&str, &str)> = json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| (v["rule"].as_str().unwrap(), v["message"].as_str().unwrap()))
        .collect();

    // Only `unused-dev-pkg` and `src/dead.ts` should be reported!
    assert_eq!(
        violations,
        [
            (
                "unused-packages",
                "`unused-dev-pkg` is in `devDependencies` but nothing uses it"
            ),
            (
                "unused-modules",
                "this module cannot be reached from any entry point"
            ),
        ],
        "unexpected violations: {violations:?}"
    );
}

#[test]
fn rule_flag_overrides_unused_exports_options_and_levels() {
    // `--production --rule unused-exports:types=false` skips unused type exports while still
    // reporting unused value exports and test-only exports.
    let prod_no_types = run_in(
        &unused_fixture(),
        &[
            "-f",
            "github",
            "--production",
            "--rule",
            "unused-exports:types=false",
        ],
    );
    assert_eq!(prod_no_types.result.code(), 1, "{}", prod_no_types.stdout);
    assert!(
        !prod_no_types.stdout.contains("UnusedType"),
        "{}",
        prod_no_types.stdout
    );
    assert!(
        prod_no_types.stdout.contains("unused export `dead`"),
        "{}",
        prod_no_types.stdout
    );
    assert!(
        prod_no_types.stdout.contains("unused export `testOnly`"),
        "{}",
        prod_no_types.stdout
    );

    // `--rule unused-exports=off` disables `unused-exports`.
    let off = run_in(
        &unused_fixture(),
        &["-f", "github", "--rule", "unused-exports=off"],
    );
    assert!(!off.stdout.contains("unused-exports"), "{}", off.stdout);

    // `--rule 'unused-exports:members={"enum":false}'` skips enum members while reporting
    // namespace members; `--rule unused-exports:duplicates=aliases` and `off` filter duplicates.
    let d = project(&[
        ("package.json", r#"{ "name": "p", "main": "src/index.ts" }"#),
        (
            ".oxcruiserc.json",
            r#"{ "entries": ["src"], "categories": { "correctness": "off", "suspicious": "off" }, "rules": { "unused-exports": "error" } }"#,
        ),
        (
            "src/index.ts",
            "import { Color, Ns, Foo, Bar } from './lib';\nimport def from './lib';\nexport const x = [Color.Red, Ns.used, def, Foo, Bar];\n",
        ),
        (
            "src/lib.ts",
            "export enum Color { Red, Green }\nexport namespace Ns { export const used = 1; export const dead = 2; }\nconst Foo = 1;\nexport default Foo;\nexport { Foo };\nexport { Foo as Bar };\n",
        ),
    ]);

    let no_enum = run_in(
        d.path(),
        &[
            "-f",
            "github",
            "--rule",
            r#"unused-exports:members={"enum":false}"#,
        ],
    );
    assert_eq!(no_enum.result.code(), 1, "{}", no_enum.stdout);
    assert!(
        !no_enum.stdout.contains("Color.Green"),
        "{}",
        no_enum.stdout
    );
    assert!(no_enum.stdout.contains("Ns.dead"), "{}", no_enum.stdout);

    let aliases = run_in(
        d.path(),
        &[
            "-f",
            "github",
            "--rule",
            "unused-exports:members=false",
            "--rule",
            "unused-exports:duplicates=aliases",
        ],
    );
    assert_eq!(aliases.result.code(), 1, "{}", aliases.stdout);
    assert!(
        !aliases.stdout.contains("`default` and `Foo`"),
        "{}",
        aliases.stdout
    );
    assert!(
        aliases
            .stdout
            .contains("`Foo` and `Bar` export the same binding"),
        "{}",
        aliases.stdout
    );

    let dups_off = run_in(
        d.path(),
        &[
            "-f",
            "github",
            "--rule",
            "unused-exports:members=false",
            "--rule",
            "unused-exports:duplicates=off",
        ],
    );
    assert_eq!(dups_off.result.code(), 0, "{}", dups_off.stdout);
}

#[test]
fn bad_rule_flags_exit_2_with_all_errors() {
    let syntax = run_in(
        &unused_fixture(),
        &[
            "--rule",
            "bad-spec",
            "--rule",
            "unused-exports=bogus",
            "--rule",
            "unused-exports:members={enum:false}",
        ],
    );
    assert_eq!(syntax.result, CliRunResult::InvalidOptions);
    assert_eq!(syntax.result.code(), 2);
    assert!(syntax.stderr.contains("bad-spec"), "{}", syntax.stderr);
    assert!(
        syntax.stderr.contains("invalid level `bogus`"),
        "{}",
        syntax.stderr
    );
    assert!(
        syntax.stderr.contains("invalid JSON value"),
        "{}",
        syntax.stderr
    );

    let semantic = run_in(
        &unused_fixture(),
        &[
            "--rule",
            "no-such-rule=error",
            "--rule",
            "unused-exports:types=nope",
            "--rule",
            "unused-modules:unknownOpt=true",
        ],
    );
    assert_eq!(semantic.result, CliRunResult::InvalidOptions);
    assert_eq!(semantic.result.code(), 2);
    assert!(
        semantic.stderr.contains("no-such-rule"),
        "{}",
        semantic.stderr
    );
    assert!(
        semantic.stderr.contains("unused-exports"),
        "{}",
        semantic.stderr
    );
    assert!(
        semantic.stderr.contains("unknownOpt"),
        "{}",
        semantic.stderr
    );
}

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
    assert!(wb.stderr.contains("fixed 1 problem(s)"), "{}", wb.stderr);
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
fn review_fixes_workspace_hoisting_barrels_dry_run_and_prod_tool_configs() {
    // 1. `--workspace` in a single-package repo warns instead of silently exiting 0.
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

    // 2. `--prune-baseline` rejects `--fix`, `--fix-dangerously`, and `--workspace`.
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

    // 3. `type-only-dependencies` respects monorepo hoisted dependencies across ancestor manifests.
    let mono = project(&[
        (
            "package.json",
            r#"{
              "name": "root",
              "private": true,
              "workspaces": ["packages/*"],
              "dependencies": {
                "hoisted-runtime": "^1.0.0",
                "hoisted-type-only": "^1.0.0"
              }
            }"#,
        ),
        (
            "src/root.ts",
            "import type { R } from 'hoisted-runtime';\nexport type RootT = R;\n",
        ),
        (
            "packages/app/package.json",
            r#"{ "name": "@acme/app", "main": "src/index.ts" }"#,
        ),
        (
            "packages/app/src/index.ts",
            "import { run } from 'hoisted-runtime';\nimport type { T } from 'hoisted-type-only';\nexport const x = run;\nexport type AppT = T;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src", "packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "type-only-dependencies": "error" }
            }"#,
        ),
    ]);
    let mono_out = run_in(mono.path(), &["-f", "json"]);
    assert_eq!(
        mono_out.result.code(),
        1,
        "{}\n{}",
        mono_out.stdout,
        mono_out.stderr
    );
    let mono_json: serde_json::Value = serde_json::from_str(&mono_out.stdout).unwrap();
    let mono_viols = mono_json["violations"].as_array().unwrap();
    assert_eq!(mono_viols.len(), 1, "{mono_viols:#?}");
    assert!(
        mono_viols[0]["message"]
            .as_str()
            .unwrap()
            .contains("hoisted-type-only"),
        "{mono_viols:#?}"
    );

    // 4. `--baseline` + `--workspace` does not mark unselected workspace entries as stale.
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

    // 5. `barrel-files` rejects `minReexports: 0` with exit 2 and ignores `unused-modules` file suppressions.
    let barrel = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            "src/index.ts",
            "// oxcruise-ignore-file unused-modules\nexport * from './a';\n",
        ),
        ("src/a.ts", "export const a = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "barrel-files": "error" }
            }"#,
        ),
    ]);
    assert_eq!(
        run_in(barrel.path(), &["--rule", "barrel-files:minReexports=0"]).result,
        CliRunResult::InvalidOptions
    );
    let barrel_out = run_in(barrel.path(), &["-f", "json"]);
    assert_eq!(barrel_out.result.code(), 1, "{}", barrel_out.stdout);

    // 6. `webpack.config.js` entry files stay production entries under `--production`.
    let wp = project(&[
        ("package.json", r#"{ "name": "wp-app" }"#),
        (
            "webpack.config.js",
            "module.exports = { entry: './src/app.ts' };\n",
        ),
        ("src/app.ts", "export const boot = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-modules": "error" }
            }"#,
        ),
    ]);
    let wp_prod = run_in(wp.path(), &["--production", "-f", "json"]);
    assert_eq!(
        wp_prod.result,
        CliRunResult::Success,
        "{}\n{}",
        wp_prod.stdout,
        wp_prod.stderr
    );

    // 7. `--rules -f json` reports `unused-modules` as fixable.
    let rules_json = run(&["--rules", "-f", "json"]);
    assert_eq!(rules_json.result, CliRunResult::Success);
    let list: serde_json::Value = serde_json::from_str(&rules_json.stdout).unwrap();
    let unused_mods = list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "unused-modules")
        .unwrap();
    assert_eq!(unused_mods["fixable"], true);
}

#[test]
fn diff_reads_tool_configs_from_base_overlay_and_supports_extensionless_commitlintrc() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "tool-diff",
              "main": "src/index.ts",
              "dependencies": {
                "@acme/format-plugin": "^1.0.0",
                "@acme/commit-config": "^1.0.0"
              }
            }"#,
        ),
        (".prettierrc", r#"{ "plugins": ["@acme/format-plugin"] }"#),
        (".commitlintrc", r#"{ "extends": ["@acme/commit-config"] }"#),
        ("src/index.ts", "export const ok = 1;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-packages": "error" }
            }"#,
        ),
    ]);

    // Both `.prettierrc` and extensionless `.commitlintrc` mark their packages as used.
    let clean = run_in(d.path(), &["-f", "json"]);
    assert_eq!(clean.result, CliRunResult::Success, "{}", clean.stdout);

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(d.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    // Removing `@acme/format-plugin` from `.prettierrc` and deleting `.commitlintrc`
    // must both be detected as newly unused under `--diff=HEAD`.
    std::fs::write(d.path().join(".prettierrc"), r#"{ "plugins": [] }"#).unwrap();
    std::fs::remove_file(d.path().join(".commitlintrc")).unwrap();
    let diff = run_in(d.path(), &["--diff=HEAD", "-f", "json"]);
    assert_eq!(diff.result.code(), 1, "{}\n{}", diff.stdout, diff.stderr);
    let diff_json: serde_json::Value = serde_json::from_str(&diff.stdout).unwrap();
    let viols = diff_json["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 2, "{viols:#?}");
    let msgs: Vec<&str> = viols
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("@acme/format-plugin"))
            && msgs.iter().any(|m| m.contains("@acme/commit-config")),
        "{msgs:#?}"
    );
}

#[test]
fn type_only_dependencies_attributes_child_runtime_peers_to_root_manifest() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "root",
              "private": true,
              "workspaces": ["packages/*"],
              "dependencies": {
                "peer-host": "^1.0.0",
                "type-only-pkg": "^1.0.0"
              }
            }"#,
        ),
        (
            "src/root.ts",
            "import type { H } from 'peer-host';\nimport type { T } from 'type-only-pkg';\nexport type Pair = [H, T];\n",
        ),
        (
            "packages/app/package.json",
            r#"{
              "name": "@acme/app",
              "main": "src/index.ts",
              "dependencies": {
                "renderer-pkg": "^1.0.0"
              }
            }"#,
        ),
        (
            "packages/app/node_modules/renderer-pkg/package.json",
            r#"{
              "name": "renderer-pkg",
              "version": "1.0.0",
              "main": "index.js",
              "peerDependencies": { "peer-host": "^1.0.0" }
            }"#,
        ),
        (
            "packages/app/node_modules/renderer-pkg/index.js",
            "module.exports = { render() {} };\n",
        ),
        (
            "packages/app/src/index.ts",
            "import { render } from 'renderer-pkg';\nexport const run = render;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src", "packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "type-only-dependencies": "error" }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let viols = json["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert!(
        viols[0]["message"]
            .as_str()
            .unwrap()
            .contains("type-only-pkg"),
        "{viols:#?}"
    );
}

#[test]
fn settings_conventions_false_applies_to_type_only_dependencies() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "app",
              "main": "src/index.ts",
              "dependencies": {
                "next": "^15.0.0",
                "eslint-config-next": "^15.0.0"
              }
            }"#,
        ),
        (
            "src/index.ts",
            "import type { Config } from 'eslint-config-next';\nexport type C = Config;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "settings": { "conventions": false },
              "rules": { "type-only-dependencies": "error" }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let viols = json["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert!(
        viols[0]["message"]
            .as_str()
            .unwrap()
            .contains("eslint-config-next"),
        "{viols:#?}"
    );
}

#[test]
fn diff_with_multipass_fix_converges_and_keeps_preexisting_untouched() {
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
              "rules": { "unused-exports": "error" }
            }"#,
        ),
        (
            "src/index.ts",
            "import { keep } from './pre';\nexport const main = keep;\n",
        ),
        (
            "src/pre.ts",
            "export const keep = 1;\nexport const legacyDead = 2;\n",
        ),
    ]);

    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(d.path())
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    // Add a new chain of unused exports (`outer` uses `inner` from another module).
    // Pass 1 strips `export` from `outer` (not `legacyDead`), unlocking `inner` for pass 2?
    // Even simpler: `outer` is unused export in `src/new_a.ts` which only exists to re-export
    // `inner` from `src/new_b.ts`. Pass 1 removes `export { inner } from './new_b'` -> pass 2
    // removes `export` on `inner` in `src/new_b.ts`!
    std::fs::write(
        d.path().join("src/index.ts"),
        "import { keep } from './pre';\nimport './new_a';\nexport const main = keep;\n",
    )
    .unwrap();
    std::fs::write(
        d.path().join("src/new_a.ts"),
        "export { inner } from './new_b';\n",
    )
    .unwrap();
    std::fs::write(d.path().join("src/new_b.ts"), "export const inner = 42;\n").unwrap();

    let fixed = run_in(d.path(), &["--diff=HEAD", "--fix", "-f", "json"]);
    assert_eq!(fixed.result.code(), 0, "{}\n{}", fixed.stdout, fixed.stderr);
    assert!(
        fixed.stderr.contains("fixed 2 problem(s)"),
        "expected 2-pass convergence: {}",
        fixed.stderr
    );
    // Pre-existing unused export in `src/pre.ts` must remain untouched.
    assert!(
        std::fs::read_to_string(d.path().join("src/pre.ts"))
            .unwrap()
            .contains("export const legacyDead = 2;"),
        "pre-existing violation must not be modified"
    );
    assert_eq!(
        std::fs::read_to_string(d.path().join("src/new_b.ts")).unwrap(),
        "const inner = 42;\n"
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
fn rules_json_reports_fix_kind() {
    let out = run(&["--rules", "-f", "json"]);
    assert_eq!(out.result.code(), 0, "{}", out.stderr);
    let list: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let arr = list.as_array().unwrap();
    let find = |name: &str| arr.iter().find(|r| r["name"] == name).unwrap();
    assert_eq!(find("unused-exports")["fixable"], true);
    assert_eq!(find("unused-exports")["fixKind"], "safe");
    assert_eq!(find("unused-packages")["fixable"], true);
    assert_eq!(find("unused-packages")["fixKind"], "safe");
    assert_eq!(find("unused-modules")["fixable"], true);
    assert_eq!(find("unused-modules")["fixKind"], "dangerous");
    assert_eq!(find("layers")["fixable"], false);
    assert!(find("layers").get("fixKind").is_none());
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
        multi.stderr.contains("fixed 2 problem(s)"),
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
fn review_batch2_barrel_ignore_type_only_type_only_prod_workspace_cycles_and_json_metrics() {
    // 1. `barrel-files` with `ignoreTypeOnly: true` skips pure type-only barrels.
    let barrel = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        ("src/a.ts", "export type A = string;\nexport const a = 1;\n"),
        ("src/b.ts", "export type B = number;\nexport const b = 2;\n"),
        (
            "src/types-barrel.ts",
            "export type { A } from './a';\nexport type { B } from './b';\n",
        ),
        (
            "src/runtime-barrel.ts",
            "export { a } from './a';\nexport { b } from './b';\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "barrel-files": { "level": "error", "ignoreTypeOnly": true }
              }
            }"#,
        ),
    ]);
    let bo = run_in(barrel.path(), &["-f", "json"]);
    assert_eq!(bo.result.code(), 1, "{}\n{}", bo.stdout, bo.stderr);
    let bv: serde_json::Value = serde_json::from_str(&bo.stdout).unwrap();
    let b_froms: Vec<&str> = bv["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["from"].as_str().unwrap())
        .collect();
    assert_eq!(b_froms, vec!["src/runtime-barrel.ts"]);

    // 2. `type-only-dependencies` treats `/// <reference types>` as type-only and honors `--production`.
    let tod = project(&[
        (
            "package.json",
            r#"{
              "name": "demo",
              "main": "src/index.ts",
              "dependencies": {
                "ref-pkg": "1.0.0",
                "test-only-rt": "1.0.0"
              }
            }"#,
        ),
        (
            "node_modules/ref-pkg/package.json",
            r#"{ "name": "ref-pkg", "main": "index.js" }"#,
        ),
        ("node_modules/ref-pkg/index.js", "module.exports = {};\n"),
        (
            "node_modules/test-only-rt/package.json",
            r#"{ "name": "test-only-rt", "main": "index.js" }"#,
        ),
        (
            "node_modules/test-only-rt/index.js",
            "module.exports = { x: 1 };\n",
        ),
        (
            "src/index.ts",
            "/// <reference types=\"ref-pkg\" />\nimport type { X } from 'test-only-rt';\nexport type Out = X;\n",
        ),
        (
            "src/index.test.ts",
            "import { x } from 'test-only-rt';\nconsole.log(x);\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "type-only-dependencies": "error" }
            }"#,
        ),
    ]);
    let tod_dev = run_in(tod.path(), &["-f", "json"]);
    assert_eq!(
        tod_dev.result.code(),
        1,
        "{}\n{}",
        tod_dev.stdout,
        tod_dev.stderr
    );
    let tod_dev_v: serde_json::Value = serde_json::from_str(&tod_dev.stdout).unwrap();
    let dev_msgs: Vec<&str> = tod_dev_v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert_eq!(dev_msgs.len(), 1, "{dev_msgs:?}");
    assert!(dev_msgs[0].contains("`ref-pkg`"), "{dev_msgs:?}");

    let tod_prod = run_in(tod.path(), &["--production", "-f", "json"]);
    assert_eq!(
        tod_prod.result.code(),
        1,
        "{}\n{}",
        tod_prod.stdout,
        tod_prod.stderr
    );
    let tod_prod_v: serde_json::Value = serde_json::from_str(&tod_prod.stdout).unwrap();
    let prod_msgs: Vec<&str> = tod_prod_v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert_eq!(prod_msgs.len(), 2, "{prod_msgs:?}");
    assert!(prod_msgs.iter().any(|m| m.contains("`ref-pkg`")));
    assert!(prod_msgs.iter().any(|m| m.contains("`test-only-rt`")));

    // 3. `--workspace` reports cross-workspace cycles even when scoping to the second participant.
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

    // 4. `-f json` emits `metrics` on modules when `coupling` (`Analyses::METRICS`) is enabled.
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
