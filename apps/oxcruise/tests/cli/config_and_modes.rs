use oxcruise::CliRunResult;

use super::common::*;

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
    assert_cli_snapshot("config_errors", o.stderr);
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
    assert_cli_snapshot("migrate_ts", written);
    assert_cli_snapshot("migrate_stderr", o.stderr);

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
    assert_cli_snapshot("init_ts", ts);

    let again = run_in(p, &["--init"]);
    assert_eq!(again.result, CliRunResult::InvalidOptions);
    assert!(again.stderr.contains("already exists"), "{}", again.stderr);

    let o = run_in(p, &["--init", "-c", ".oxcruiserc.json"]);
    assert_eq!(o.result, CliRunResult::Success, "{}", o.stderr);
    let json = std::fs::read_to_string(p.join(".oxcruiserc.json")).unwrap();
    assert_cli_snapshot("init_json", json);

    // the written JSON config is picked up and runs (the .ts one needs Node, so go through -c)
    let ran = run_in(p, &["src", "-c", ".oxcruiserc.json"]);
    assert_eq!(ran.result, CliRunResult::Success, "{}", ran.stderr);
}

#[test]
fn rules_table_and_json() {
    let table = run(&["--rules"]);
    assert_eq!(table.result, CliRunResult::Success);
    assert_cli_snapshot("rules_table", table.stdout);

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
    assert_cli_snapshot("help", o.stdout);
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
fn rules_json_marks_unused_modules_as_fixable() {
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
fn nested_configs_scope_rules_forbid_ignores_overrides_and_calls() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "circular-dependencies": "error" },
              "forbid": [
                {
                  "name": "no-secret",
                  "from": "packages/a/**",
                  "to": "**/root-secret.ts"
                }
              ]
            }"#,
        ),
        // Package A: nested config adds scoped ignorePattern, colliding forbid name `no-secret`,
        // turns off circular-dependencies for itself, adds an override, and adds a custom call.
        (
            "packages/a/package.json",
            r#"{ "name": "@acme/a", "main": "src/index.ts" }"#,
        ),
        (
            "packages/a/.oxcruiserc.json",
            r#"{
              "ignorePatterns": ["src/ignored.ts"],
              "rules": { "circular-dependencies": "off" },
              "forbid": [
                {
                  "name": "no-secret",
                  "from": "src/**",
                  "to": "**/pkg-secret.ts"
                }
              ],
              "overrides": [
                {
                  "files": ["src/special/**"],
                  "rules": { "circular-dependencies": "error" }
                }
              ],
              "calls": ["customLoad"]
            }"#,
        ),
        (
            "packages/a/src/index.ts",
            "import './cyc1';\nimport './pkg-secret';\n",
        ),
        ("packages/a/src/cyc1.ts", "import './cyc2';\n"),
        ("packages/a/src/cyc2.ts", "import './cyc1';\n"),
        ("packages/a/src/pkg-secret.ts", "export const s = 1;\n"),
        ("packages/a/src/ignored.ts", "import './ignored';\n"),
        ("packages/a/src/special/s1.ts", "import './s2';\n"),
        ("packages/a/src/special/s2.ts", "import './s1';\n"),
        // Package B: no nested config -> root circular-dependencies stays active.
        (
            "packages/b/package.json",
            r#"{ "name": "@acme/b", "main": "src/index.ts" }"#,
        ),
        (
            "packages/b/src/index.ts",
            "import './b1';\nimport './pkg-secret';\n",
        ),
        ("packages/b/src/b1.ts", "import './b2';\n"),
        ("packages/b/src/b2.ts", "import './b1';\n"),
        ("packages/b/src/pkg-secret.ts", "export const s = 2;\n"),
    ]);

    // Check `--print-config` reflects nested config merging and collision renaming.
    let printed = run_in(d.path(), &["--print-config"]);
    assert_eq!(printed.result, CliRunResult::Success, "{}", printed.stderr);
    let pc: serde_json::Value = serde_json::from_str(&printed.stdout).unwrap();
    let forbids = pc["forbid"].as_array().unwrap();
    assert!(
        forbids.iter().any(|f| f["name"] == "packages/a:no-secret"),
        "expected colliding forbid rule to be renamed: {forbids:#?}"
    );
    assert!(
        pc["calls"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "customLoad"),
        "{}",
        printed.stdout
    );

    // Run with nested configs enabled.
    let out = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    let pairs: Vec<(&str, &str)> = viols
        .iter()
        .map(|x| (x["rule"].as_str().unwrap(), x["from"].as_str().unwrap()))
        .collect();
    // Package A's `cyc1`/`cyc2` is silenced by nested config; `ignored.ts` is ignored;
    // `special/s1.ts` is re-enabled by nested override; `packages/a:no-secret` fires only in A;
    // Package B's `b1`/`b2` still fires from root config.
    assert!(
        pairs.contains(&("packages/a:no-secret", "packages/a/src/index.ts")),
        "{pairs:?}"
    );
    assert!(
        !pairs
            .iter()
            .any(|(r, f)| *r == "packages/a:no-secret" && f.starts_with("packages/b/")),
        "nested forbid must not leak to package B: {pairs:?}"
    );
    assert!(
        !pairs
            .iter()
            .any(|(_, f)| *f == "packages/a/src/cyc1.ts" || *f == "packages/a/src/ignored.ts"),
        "{pairs:?}"
    );
    assert!(
        pairs.contains(&("circular-dependencies", "packages/a/src/special/s1.ts")),
        "{pairs:?}"
    );
    assert!(
        pairs.contains(&("circular-dependencies", "packages/b/src/b1.ts")),
        "{pairs:?}"
    );

    // Determinism across thread counts.
    for t in ["2", "8"] {
        let many = run_in(d.path(), &["-f", "json", "--threads", t]);
        assert_eq!(many.stdout, out.stdout, "threads={t}");
    }

    // `--disable-nested-config` ignores package A's config.
    let disabled = run_in(d.path(), &["--disable-nested-config", "-f", "json"]);
    assert_eq!(disabled.result.code(), 1);
    let dv: serde_json::Value = serde_json::from_str(&disabled.stdout).unwrap();
    let dpairs: Vec<(&str, &str)> = dv["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["rule"].as_str().unwrap(), x["from"].as_str().unwrap()))
        .collect();
    assert!(
        dpairs.contains(&("circular-dependencies", "packages/a/src/cyc1.ts")),
        "{dpairs:?}"
    );
    assert!(
        !dpairs.iter().any(|(r, _)| *r == "packages/a:no-secret"),
        "{dpairs:?}"
    );

    // `--print-config --disable-nested-config` omits nested forbid/calls.
    let printed_disabled = run_in(d.path(), &["--print-config", "--disable-nested-config"]);
    assert_eq!(printed_disabled.result, CliRunResult::Success);
    assert!(!printed_disabled.stdout.contains("packages/a:no-secret"));

    // Explicit `-c` skips nested discovery as well.
    let explicit = run_in(d.path(), &["-c", ".oxcruiserc.json", "-f", "json"]);
    assert_eq!(explicit.stdout, disabled.stdout);
}

#[test]
fn report_unused_disable_directives_levels_and_active_suppressions() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "circular-dependencies": "error",
                "unused-exports": "error"
              }
            }"#,
        ),
        // Active next-line suppression (must NOT be reported as unused).
        (
            "src/active.ts",
            "// oxcruise-ignore-next-line circular-dependencies\nimport './active';\n",
        ),
        // Unused next-line on import, unused file, unused next-line on export, and unknown rule name.
        (
            "src/unused.ts",
            "// oxcruise-ignore-file circular-dependencies\n// oxcruise-ignore-next-line circular-dependencies\nimport './leaf';\n// oxcruise-ignore-next-line unused-exports\nexport const usedVal = 1;\n// oxcruise-ignore-next-line nonexistent-rule\nexport const alsoUsed = 2;\n",
        ),
        ("src/leaf.ts", "export {};\n"),
        (
            "src/consumer.ts",
            "import { usedVal, alsoUsed } from './unused';\nconsole.log(usedVal, alsoUsed);\n",
        ),
    ]);

    // Default (off): no unused directive diagnostics.
    let off_default = run_in(d.path(), &["-f", "json"]);
    assert_eq!(
        off_default.result,
        CliRunResult::Success,
        "{}",
        off_default.stdout
    );

    // Explicit `=off`: still clean.
    let off_explicit = run_in(
        d.path(),
        &["--report-unused-disable-directives=off", "-f", "json"],
    );
    assert_eq!(off_explicit.result, CliRunResult::Success);

    // Bare flag defaults to `warn`: exits 0, fails `--max-warnings 0`, hidden by `--quiet`.
    let warn = run_in(
        d.path(),
        &["--report-unused-disable-directives", "-f", "json"],
    );
    assert_eq!(
        warn.result,
        CliRunResult::Success,
        "{}\n{}",
        warn.stdout,
        warn.stderr
    );
    let wv: serde_json::Value = serde_json::from_str(&warn.stdout).unwrap();
    let viols = wv["violations"].as_array().unwrap();
    assert!(
        viols.len() >= 3,
        "expected unused directives to be reported: {viols:#?}"
    );
    assert!(
        viols
            .iter()
            .all(|v| v["from"] == "src/unused.ts" && v["level"] == "warn"),
        "active.ts directive must not be flagged: {viols:#?}"
    );

    assert!(matches!(
        run_in(
            d.path(),
            &["--report-unused-disable-directives", "--max-warnings", "0"]
        )
        .result,
        CliRunResult::MaxWarningsExceeded { .. }
    ));

    let quiet = run_in(
        d.path(),
        &[
            "--report-unused-disable-directives",
            "--quiet",
            "-f",
            "json",
        ],
    );
    assert_eq!(quiet.result, CliRunResult::Success);
    let qv: serde_json::Value = serde_json::from_str(&quiet.stdout).unwrap();
    assert_eq!(qv["violations"].as_array().unwrap().len(), 0);

    // `=error`: exits 1.
    let err = run_in(
        d.path(),
        &["--report-unused-disable-directives=error", "-f", "json"],
    );
    assert_eq!(err.result.code(), 1, "{}\n{}", err.stdout, err.stderr);
}

#[test]
fn config_keys_extends_resolve_calls_ignore_settings_cwd_and_rules_with_config() {
    // 1. `extends`, `resolve` (alias/conditions/tsconfig), `calls`, `ignorePatterns`, `settings.test`, `settings.devEntries`.
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            "tsconfig.custom.json",
            r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@ts/*": ["./src/*"] } } }"#,
        ),
        (
            "node_modules/cond-pkg/package.json",
            r#"{
              "name": "cond-pkg",
              "exports": {
                ".": {
                  "custom-cond": "./custom.js",
                  "default": "./default.js"
                }
              }
            }"#,
        ),
        ("node_modules/cond-pkg/custom.js", "export const c = 1;\n"),
        ("node_modules/cond-pkg/default.js", "export const c = 0;\n"),
        (
            "base.oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "circular-dependencies": "error" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "extends": ["./base.oxcruiserc.json"],
              "rules": {
                "circular-dependencies": "warn",
                "unresolved-dependencies": "error",
                "unused-modules": "error"
              },
              "forbid": [
                { "name": "no-legacy", "from": "src/**", "to": "src/legacy.ts" }
              ],
              "resolve": {
                "tsconfig": "tsconfig.custom.json",
                "alias": { "@alias/*": ["./src/*"] },
                "conditions": ["custom-cond"]
              },
              "calls": ["jest.mock"],
              "ignorePatterns": ["src/ignored-by-config.ts"],
              "settings": {
                "test": ["src/custom-spec/**"],
                "devEntries": ["src/dev-tool.ts"]
              }
            }"#,
        ),
        (
            "src/index.ts",
            "import '@alias/aliased';\nimport '@ts/ts-target';\nimport 'cond-pkg';\njest.mock('./mocked');\n",
        ),
        ("src/aliased.ts", "export const a = 1;\n"),
        ("src/ts-target.ts", "export const t = 1;\n"),
        ("src/mocked.ts", "export const m = 1;\n"),
        ("src/ignored-by-config.ts", "import './does-not-exist';\n"),
        ("src/ignored-by-flag.ts", "import './does-not-exist-2';\n"),
        ("src/dev-tool.ts", "export const dev = 1;\n"),
        ("src/custom-spec/check.ts", "export const spec = 1;\n"),
    ]);

    // Check with `--ignore-pattern` for `src/ignored-by-flag.ts` and `src/index.ts` as entry:
    // alias, tsconfig, conditions, calls, ignorePatterns, devEntries, and custom test files all resolve cleanly.
    let ok = run_in(
        d.path(),
        &[
            "src/index.ts",
            "--ignore-pattern",
            "src/ignored-by-flag.ts",
            "-f",
            "json",
        ],
    );
    assert_eq!(
        ok.result,
        CliRunResult::Success,
        "{}\n{}",
        ok.stdout,
        ok.stderr
    );
    let v: serde_json::Value = serde_json::from_str(&ok.stdout).unwrap();
    let paths: Vec<&str> = v["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"src/aliased.ts"), "{paths:?}");
    assert!(paths.contains(&"src/ts-target.ts"), "{paths:?}");
    assert!(paths.contains(&"src/mocked.ts"), "{paths:?}");
    assert!(
        paths.iter().any(|p| p.ends_with("cond-pkg/custom.js")),
        "expected custom-cond resolution: {paths:?}"
    );

    // `--rules -c .oxcruiserc.json` shows overridden built-in level (`warn` from child overriding `error` from base)
    // and includes the custom `forbid` rule `no-legacy`.
    let rules = run_in(
        d.path(),
        &["--rules", "-c", ".oxcruiserc.json", "-f", "json"],
    );
    assert_eq!(rules.result, CliRunResult::Success, "{}", rules.stderr);
    let rl: serde_json::Value = serde_json::from_str(&rules.stdout).unwrap();
    let arr = rl.as_array().unwrap();
    let circ = arr
        .iter()
        .find(|r| r["name"] == "circular-dependencies")
        .unwrap();
    assert_eq!(circ["effectiveLevel"], "warn", "{circ:#?}");
    assert!(
        arr.iter().any(|r| r["name"] == "no-legacy"),
        "expected forbid rule in --rules -c output: {arr:#?}"
    );

    // 2. `--cwd` (relative subdirectory & missing directory exit 2).
    let sub = project(&[
        ("sub/src/a.ts", "export const a = 1;\n"),
        (
            "sub/.oxcruiserc.json",
            r#"{ "entries": ["src"], "categories": { "correctness": "error", "suspicious": "off" } }"#,
        ),
    ]);
    let rel_cwd = run_in(sub.path(), &["--cwd", "sub", "-f", "json"]);
    assert_eq!(rel_cwd.result, CliRunResult::Success, "{}", rel_cwd.stderr);
    let missing_cwd = run_in(sub.path(), &["--cwd", "does-not-exist"]);
    assert_eq!(missing_cwd.result, CliRunResult::InvalidOptions);
}
