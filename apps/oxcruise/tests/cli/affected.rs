use oxcruise::CliRunResult;

use super::common::*;

#[test]
fn affected_filters_to_changed_files_and_transitive_dependents() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": { "level": "error", "includeEntryExports": true } }
            }"#,
        ),
        (
            "src/app.ts",
            "import { mid } from './mid';\nexport const deadApp = mid;\n",
        ),
        (
            "src/mid.ts",
            "import { leaf } from './leaf';\nexport const mid = leaf;\nexport const deadMid = 1;\n",
        ),
        (
            "src/leaf.ts",
            "export const leaf = 1;\nexport const deadLeaf = 2;\n",
        ),
        ("src/other.ts", "export const deadOther = 3;\n"),
    ]);
    init_git_repo(d.path());

    // Modify leaf.ts -> app.ts -> mid.ts -> leaf.ts are affected; other.ts is excluded.
    std::fs::write(
        d.path().join("src/leaf.ts"),
        "export const leaf = 42;\nexport const deadLeaf = 2;\n",
    )
    .unwrap();

    let out = run_in(d.path(), &["--affected", "-f", "json", "--threads", "1"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let files: Vec<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["from"].as_str().unwrap())
        .collect();
    assert!(files.contains(&"src/leaf.ts"), "{files:?}");
    assert!(files.contains(&"src/mid.ts"), "{files:?}");
    assert!(files.contains(&"src/app.ts"), "{files:?}");
    assert!(!files.contains(&"src/other.ts"), "{files:?}");

    // Determinism across thread counts.
    for t in ["2", "8"] {
        let many = run_in(d.path(), &["--affected", "-f", "json", "--threads", t]);
        assert_eq!(many.stdout, out.stdout, "threads={t}");
    }

    // Commit the change and verify `--affected HEAD~1` still finds the same set.
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-q", "-m", "edit leaf"]);
    let head1 = run_in(d.path(), &["--affected", "HEAD~1", "-f", "json"]);
    assert_eq!(head1.stdout, out.stdout);

    // Untracked file is included.
    std::fs::write(
        d.path().join("src/untracked.ts"),
        "export const deadNew = 1;\n",
    )
    .unwrap();
    let untracked = run_in(d.path(), &["--affected", "-f", "json"]);
    assert_eq!(untracked.result.code(), 1);
    let uv: serde_json::Value = serde_json::from_str(&untracked.stdout).unwrap();
    let ufiles: Vec<&str> = uv["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["from"].as_str().unwrap())
        .collect();
    assert_eq!(ufiles, vec!["src/untracked.ts"]);

    // Clean up untracked file and test git rename (`git mv`).
    std::fs::remove_file(d.path().join("src/untracked.ts")).unwrap();
    git(d.path(), &["mv", "src/other.ts", "src/renamed.ts"]);
    let renamed = run_in(d.path(), &["--affected", "-f", "json"]);
    assert_eq!(
        renamed.result.code(),
        1,
        "{}\n{}",
        renamed.stdout,
        renamed.stderr
    );
    let rv: serde_json::Value = serde_json::from_str(&renamed.stdout).unwrap();
    let rfiles: Vec<&str> = rv["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["from"].as_str().unwrap())
        .collect();
    assert_eq!(rfiles, vec!["src/renamed.ts"]);
}

#[test]
fn affected_strips_git_prefix_when_run_in_subdirectory() {
    let d = project(&[
        ("packages/app/package.json", r#"{ "name": "app" }"#),
        (
            "packages/app/.oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": { "level": "error", "includeEntryExports": true } }
            }"#,
        ),
        (
            "packages/app/src/a.ts",
            "import { b } from './b';\nexport const deadA = b;\n",
        ),
        (
            "packages/app/src/b.ts",
            "export const b = 1;\nexport const deadB = 2;\n",
        ),
        ("packages/app/src/other.ts", "export const deadOther = 3;\n"),
    ]);
    init_git_repo(d.path());

    std::fs::write(
        d.path().join("packages/app/src/b.ts"),
        "export const b = 9;\nexport const deadB = 2;\n",
    )
    .unwrap();

    let sub = d.path().join("packages/app");
    let out = run_in(&sub, &["--affected", "-f", "json"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let files: Vec<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["from"].as_str().unwrap())
        .collect();
    assert!(files.contains(&"src/a.ts"), "{files:?}");
    assert!(files.contains(&"src/b.ts"), "{files:?}");
    assert!(!files.contains(&"src/other.ts"), "{files:?}");
}

#[test]
fn affected_files_supports_repeatable_flags_and_dot_slash_normalization() {
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": { "level": "error", "includeEntryExports": true } }
            }"#,
        ),
        ("src/a.ts", "export const deadA = 1;\n"),
        ("src/b.ts", "export const deadB = 2;\n"),
        ("src/c.ts", "export const deadC = 3;\n"),
    ]);

    let out = run_in(
        d.path(),
        &[
            "--affected-files",
            "./src/a.ts",
            "--affected-files",
            "src/c.ts",
            "-f",
            "json",
        ],
    );
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let files: Vec<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["from"].as_str().unwrap())
        .collect();
    assert_eq!(files, vec!["src/a.ts", "src/c.ts"]);
}

#[test]
fn affected_exits_2_outside_git_or_on_invalid_ref() {
    let non_git = project(&[("src/a.ts", "export const x = 1;\n")]);
    let o = run_in(non_git.path(), &["--affected"]);
    assert_eq!(o.result, CliRunResult::InvalidOptions, "{}", o.stderr);

    init_git_repo(non_git.path());
    let bad_ref = run_in(non_git.path(), &["--affected", "nonexistent-ref-xyz"]);
    assert_eq!(
        bad_ref.result,
        CliRunResult::InvalidOptions,
        "{}",
        bad_ref.stderr
    );
}
