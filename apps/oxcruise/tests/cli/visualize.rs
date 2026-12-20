use oxcruise::CliRunResult;

use super::common::*;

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

    init_git_repo(d.path());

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
    git(d.path(), &["add", "-A"]);
    git(d.path(), &["commit", "-q", "-m", "second"]);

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
    init_git_repo(d.path());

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
