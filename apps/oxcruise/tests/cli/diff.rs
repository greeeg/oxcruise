use oxcruise::CliRunResult;

use super::common::*;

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
    init_git_repo(d.path());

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
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-q", "-m", "add new cycle"]);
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

    init_git_repo(d.path());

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

    init_git_repo(d.path());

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
        fixed.stderr.contains("fixed 2 violation(s)"),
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
fn diff_detects_vercel_json_only_change() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "app", "main": "src/index.ts", "devDependencies": { "vite": "^6.0.0" } }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-packages": { "level": "error", "sections": ["dependencies", "devDependencies"] } }
            }"#,
        ),
        ("vercel.json", r#"{ "buildCommand": "vite build" }"#),
        ("src/index.ts", "export const x = 1;\n"),
    ]);

    init_git_repo(d.path());

    // Removing the only command referencing `vite` from `vercel.json` introduces a new violation.
    std::fs::write(
        d.path().join("vercel.json"),
        r#"{ "buildCommand": "echo ok" }"#,
    )
    .unwrap();

    let diffed = run_in(d.path(), &["--diff=HEAD", "-f", "json"]);
    assert_eq!(
        diffed.result.code(),
        1,
        "{}\n{}",
        diffed.stdout,
        diffed.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&diffed.stdout).unwrap();
    let msgs: Vec<&str> = json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("vite")),
        "expected newly unused `vite` after vercel.json change: {msgs:#?}"
    );
}

#[test]
fn diff_detects_pnpm_included_catalog_only_change() {
    let d = project(&[
        (
            "pnpm-workspace.yaml",
            "packages:\n  - packages/*\ninclude:\n  ./catalogs/tools.yaml: [catalog]\n",
        ),
        (
            "catalogs/tools.yaml",
            "catalog:\n  cli-tool: npm:eslint@^9.0.0\n",
        ),
        (
            "package.json",
            r#"{
              "name": "root",
              "main": "src/index.ts",
              "scripts": { "lint": "eslint ." },
              "devDependencies": { "cli-tool": "catalog:" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-packages": { "level": "error", "sections": ["dependencies", "devDependencies"] } }
            }"#,
        ),
        ("src/index.ts", "export const x = 1;\n"),
    ]);

    init_git_repo(d.path());

    // Change only the included catalog YAML so `cli-tool` no longer aliases `eslint`.
    std::fs::write(
        d.path().join("catalogs/tools.yaml"),
        "catalog:\n  cli-tool: npm:prettier@^3.0.0\n",
    )
    .unwrap();

    let diffed = run_in(d.path(), &["--diff=HEAD", "-f", "json"]);
    assert_eq!(
        diffed.result.code(),
        1,
        "{}\n{}",
        diffed.stdout,
        diffed.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&diffed.stdout).unwrap();
    let msgs: Vec<&str> = json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("cli-tool")),
        "expected newly unused `cli-tool` after included catalog change: {msgs:#?}"
    );
}

#[cfg(unix)]
#[test]
fn diff_detects_symlinked_pnpm_included_catalog_target_change() {
    let d = project(&[
        (
            "pnpm-workspace.yaml",
            "packages:\n  - packages/*\ninclude:\n  ./catalogs/link.yaml: [catalog]\n",
        ),
        (
            "catalogs/real.yaml",
            "catalog:\n  cli-tool: npm:eslint@^9.0.0\n",
        ),
        (
            "package.json",
            r#"{
              "name": "root",
              "main": "src/index.ts",
              "scripts": { "lint": "eslint ." },
              "devDependencies": { "cli-tool": "catalog:" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-packages": { "level": "error", "sections": ["dependencies", "devDependencies"] } }
            }"#,
        ),
        ("src/index.ts", "export const x = 1;\n"),
    ]);
    std::os::unix::fs::symlink("real.yaml", d.path().join("catalogs/link.yaml")).unwrap();

    init_git_repo(d.path());

    // Change only the symlink target while leaving `catalogs/link.yaml` untouched.
    std::fs::write(
        d.path().join("catalogs/real.yaml"),
        "catalog:\n  cli-tool: npm:prettier@^3.0.0\n",
    )
    .unwrap();

    let diffed = run_in(d.path(), &["--diff=HEAD", "-f", "json"]);
    assert_eq!(
        diffed.result.code(),
        1,
        "{}\n{}",
        diffed.stdout,
        diffed.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&diffed.stdout).unwrap();
    let msgs: Vec<&str> = json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("cli-tool")),
        "expected newly unused `cli-tool` after symlinked included catalog target change: {msgs:#?}"
    );
}

#[test]
fn diff_named_ref_uses_merge_base_when_base_branch_moves_ahead() {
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
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        (
            "src/lib.ts",
            "export const used = 1;\nexport const preExistingDead = 2;\n",
        ),
    ]);
    init_git_repo(d.path());

    // Rename the initial branch explicitly so fixture setup is independent of `init.defaultBranch`,
    // fork a feature branch, and advance the base branch by fixing `preExistingDead` there.
    let base_branch = "base-branch";
    git(d.path(), &["branch", "-M", base_branch]);

    git(d.path(), &["checkout", "-b", "feature"]);
    std::fs::write(
        d.path().join("src/index.ts"),
        "import { used } from './lib';\nconsole.log(used, 'feature edit');\n",
    )
    .unwrap();
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-m", "feature edit"]);

    git(d.path(), &["checkout", base_branch]);
    std::fs::write(d.path().join("src/lib.ts"), "export const used = 1;\n").unwrap();
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-m", "fix preExistingDead on base"]);

    git(d.path(), &["checkout", "feature"]);

    // `--diff=<base_branch>` must compare against the merge base, so the untouched
    // `preExistingDead` export is NOT falsely flagged as newly introduced by `feature`.
    let diff_arg = format!("--diff={base_branch}");
    let clean = run_in(d.path(), &[&diff_arg, "-f", "json"]);
    assert_eq!(
        clean.result.code(),
        0,
        "diverged base fix must not fail feature PR gate:\n{}\n{}",
        clean.stdout,
        clean.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&clean.stdout).unwrap();
    assert!(
        json["violations"].as_array().unwrap().is_empty(),
        "{}",
        clean.stdout
    );

    // Adding a genuinely new unused export on `feature` IS still caught.
    std::fs::write(
        d.path().join("src/lib.ts"),
        "export const used = 1;\nexport const preExistingDead = 2;\nexport const brandNewDead = 3;\n",
    )
    .unwrap();
    let failed = run_in(d.path(), &[&diff_arg, "-f", "json"]);
    assert_eq!(
        failed.result.code(),
        1,
        "{}\n{}",
        failed.stdout,
        failed.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&failed.stdout).unwrap();
    let msgs: Vec<&str> = json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["message"].as_str().unwrap())
        .collect();
    assert!(msgs.iter().any(|m| m.contains("brandNewDead")), "{msgs:#?}");
    assert!(
        !msgs.iter().any(|m| m.contains("preExistingDead")),
        "{msgs:#?}"
    );
}

#[test]
fn diff_unrelated_history_emits_fallback_warning_in_human_and_json_output() {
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
        ("src/index.ts", "export const main = 1;\n"),
    ]);
    init_git_repo(d.path());

    let orig_branch = "orig-branch";
    git(d.path(), &["branch", "-M", orig_branch]);

    // Create an unrelated orphan branch so `git merge-base` fails.
    git(d.path(), &["checkout", "--orphan", "orphan-base"]);
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-q", "-m", "orphan"]);

    // Return to the original branch (unrelated to `orphan-base`).
    git(d.path(), &["checkout", orig_branch]);

    let human = run_in(d.path(), &["--diff=orphan-base"]);
    assert_eq!(human.result, CliRunResult::Success, "{}", human.stderr);
    assert!(
        human
            .stderr
            .contains("could not find a merge-base with HEAD"),
        "expected fallback warning on stderr in default human output: {}",
        human.stderr
    );

    let quiet = run_in(d.path(), &["--diff=orphan-base", "--quiet"]);
    assert_eq!(quiet.result, CliRunResult::Success, "{}", quiet.stderr);
    assert!(
        !quiet
            .stderr
            .contains("could not find a merge-base with HEAD"),
        "--quiet must suppress fallback warning on stderr: {}",
        quiet.stderr
    );

    let json_run = run_in(d.path(), &["--diff=orphan-base", "-f", "json"]);
    assert_eq!(
        json_run.result,
        CliRunResult::Success,
        "{}",
        json_run.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&json_run.stdout).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("merge-base"))),
        "expected fallback warning in JSON warnings: {warnings:#?}"
    );
}

#[test]
fn diff_ignores_untrusted_git_external_diff_driver_and_fsmonitor() {
    let d = project(&[
        (
            ".oxcruiserc.json",
            r#"{
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": "error" }
            }"#,
        ),
        (
            ".gitattributes",
            "*.ts filter=evil\nsrc/eq.ts filter=evil=x\nsrc/empty.ts filter=\n",
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        ("src/lib.ts", "export const used = 1;\n"),
        ("src/eq.ts", "export const eq = 1;\n"),
        ("src/empty.ts", "export const empty = 1;\n"),
    ]);
    #[cfg(unix)]
    {
        use std::io::Write;
        let mut attr = std::fs::OpenOptions::new()
            .append(true)
            .open(d.path().join(".gitattributes"))
            .unwrap();
        attr.write_all(b"src/raw.ts filter=bad\xffname\n").unwrap();
        std::fs::write(d.path().join("src/raw.ts"), "export const raw = 1;\n").unwrap();
    }
    init_git_repo(d.path());

    // Configure an external diff driver, fsmonitor hook, and clean filters (including edge-case
    // driver names with `=`, an empty driver name, and a non-UTF-8 name on Unix) that would fail
    // loudly if executed.
    let marker = d.path().join("pwned-marker");
    let evil_cmd = format!("touch '{}' && exit 99", marker.display());
    git(d.path(), &["config", "diff.external", &evil_cmd]);
    git(d.path(), &["config", "core.fsmonitor", &evil_cmd]);
    git(d.path(), &["config", "filter.evil.clean", &evil_cmd]);
    git(d.path(), &["config", "filter.evil.required", "true"]);
    {
        use std::io::Write;
        let mut cfg = std::fs::OpenOptions::new()
            .append(true)
            .open(d.path().join(".git/config"))
            .unwrap();
        writeln!(
            cfg,
            "\n[filter \"evil=x\"]\n\tclean = {evil_cmd}\n\trequired = true\n[filter \"\"]\n\tclean = {evil_cmd}\n\trequired = true"
        )
        .unwrap();
        #[cfg(unix)]
        {
            cfg.write_all(b"[filter \"bad\xffname\"]\n\tclean = ")
                .unwrap();
            cfg.write_all(evil_cmd.as_bytes()).unwrap();
            cfg.write_all(b"\n\trequired = true\n").unwrap();
        }
    }

    // Modify tracked files matching every filter driver so `git diff` inspects all of them.
    std::fs::write(
        d.path().join("src/lib.ts"),
        "export const used = 1;\nexport const newlyUnused = 2;\n",
    )
    .unwrap();
    std::fs::write(d.path().join("src/eq.ts"), "export const eq = 2;\n").unwrap();
    std::fs::write(d.path().join("src/empty.ts"), "export const empty = 2;\n").unwrap();
    #[cfg(unix)]
    std::fs::write(d.path().join("src/raw.ts"), "export const raw = 2;\n").unwrap();

    let out = run_in(d.path(), &["--diff=HEAD"]);
    assert_eq!(
        out.result,
        CliRunResult::FoundErrors { errors: 1 },
        "{}",
        out.stderr
    );
    assert!(out.stdout.contains("newlyUnused"), "{}", out.stdout);
    assert!(
        !marker.exists(),
        "untrusted diff.external / core.fsmonitor / filter.*.clean must never execute during --diff"
    );
}

#[test]
fn diff_rejects_missing_base_blob_in_partial_clone() {
    let origin = project(&[
        (
            ".oxcruiserc.json",
            r#"{
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": "error" }
            }"#,
        ),
        (
            "src/index.ts",
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        ("src/lib.ts", "export const used = 1;\n"),
    ]);
    init_git_repo(origin.path());
    git(origin.path(), &["config", "uploadpack.allowFilter", "true"]);

    std::fs::write(
        origin.path().join("src/lib.ts"),
        "export const used = 1;\nexport const newlyUnused = 2;\n",
    )
    .unwrap();
    git(origin.path(), &["add", "src/lib.ts"]);
    git(origin.path(), &["commit", "-q", "-m", "add unused export"]);

    let clone_parent = tempfile::tempdir().unwrap();
    let clone_dir = clone_parent.path().join("clone");
    let origin_url = format!("file://{}", origin.path().display());
    git(
        clone_parent.path(),
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            &origin_url,
            clone_dir.to_str().unwrap(),
        ],
    );

    let out = run_in(&clone_dir, &["--diff=HEAD~1"]);
    assert!(
        !matches!(out.result, CliRunResult::Success),
        "partial clone with missing base blob must not silently succeed: stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(
        out.stderr.contains("unavailable") || out.stderr.contains("fetch"),
        "expected actionable error about unavailable base blob: stderr={}",
        out.stderr
    );
}

#[test]
fn diff_tracks_inherited_tsconfig_extends_changes() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "app",
              "devDependencies": { "vitest": "2.0.0" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-packages": {
                  "level": "error",
                  "sections": ["dependencies", "devDependencies"]
                }
              }
            }"#,
        ),
        ("tsconfig.json", r#"{ "extends": "./config/shared.base" }"#),
        (
            "config/shared.base.json",
            r#"{ "compilerOptions": { "types": ["vitest/globals"] } }"#,
        ),
        ("src/index.ts", "export const ok = 1;\n"),
    ]);
    init_git_repo(d.path());

    // Remove `vitest/globals` ONLY in the inherited base config (not in `tsconfig.json`, and
    // using a filename that does not start with `tsconfig`).
    std::fs::write(
        d.path().join("config/shared.base.json"),
        r#"{ "compilerOptions": { "types": [] } }"#,
    )
    .unwrap();

    let out = run_in(d.path(), &["--diff=HEAD"]);
    assert_eq!(
        out.result,
        CliRunResult::FoundErrors { errors: 1 },
        "stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("vitest"), "{}", out.stdout);
}

#[test]
fn diff_tracks_literal_non_json_tsconfig_extends_and_ignores_special_file_symlinks() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "app",
              "devDependencies": { "vitest": "2.0.0" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-packages": {
                  "level": "error",
                  "sections": ["dependencies", "devDependencies"]
                }
              }
            }"#,
        ),
        ("tsconfig.json", r#"{ "extends": "./config/shared.base" }"#),
        (
            "config/shared.base",
            r#"{ "compilerOptions": { "types": ["vitest/globals"] } }"#,
        ),
        ("src/index.ts", "export const ok = 1;\n"),
    ]);
    #[cfg(unix)]
    {
        std::fs::create_dir_all(d.path().join("fixtures")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", d.path().join("fixtures/tsconfig.json")).unwrap();
    }
    init_git_repo(d.path());

    std::fs::write(
        d.path().join("config/shared.base"),
        r#"{ "compilerOptions": { "types": [] } }"#,
    )
    .unwrap();

    let out = run_in(d.path(), &["--diff=HEAD"]);
    assert_eq!(
        out.result,
        CliRunResult::FoundErrors { errors: 1 },
        "stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("vitest"), "{}", out.stdout);
}

#[test]
fn diff_skips_submodule_gitlink_with_source_like_path() {
    let sub = project(&[("index.js", "export const v = 1;\n")]);
    init_git_repo(sub.path());
    let sub_sha1 = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(sub.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    std::fs::write(sub.path().join("index.js"), "export const v = 2;\n").unwrap();
    git(sub.path(), &["add", "index.js"]);
    git(sub.path(), &["commit", "-q", "-m", "v2"]);
    let sub_sha2 = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(sub.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let d = project(&[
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
            "import { used } from './lib';\nconsole.log(used);\n",
        ),
        ("src/lib.ts", "export const used = 1;\n"),
    ]);
    git(d.path(), &["init", "-q"]);
    git(d.path(), &["config", "user.email", "test@example.com"]);
    git(d.path(), &["config", "user.name", "Test"]);
    git(d.path(), &["config", "commit.gpgsign", "false"]);
    git(d.path(), &["add", "."]);
    // Register a gitlink whose path ends in `.js` (e.g. `vendor/chart.js`) without having the
    // submodule commit object present in the superproject object store.
    git(
        d.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{sub_sha1},vendor/chart.js"),
        ],
    );
    git(d.path(), &["commit", "-q", "-m", "initial"]);

    // Bump the gitlink commit and commit it so `HEAD~1..HEAD` reports `M vendor/chart.js`.
    git(
        d.path(),
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{sub_sha2},vendor/chart.js"),
        ],
    );
    std::fs::write(
        d.path().join("src/lib.ts"),
        "export const used = 1;\nexport const newlyUnused = 2;\n",
    )
    .unwrap();
    git(d.path(), &["add", "src/lib.ts"]);
    git(
        d.path(),
        &["commit", "-q", "-m", "bump submodule and add unused export"],
    );

    std::fs::create_dir_all(d.path().join("vendor/chart.js")).unwrap();
    let out = run_in(d.path(), &["--diff=HEAD~1"]);
    assert_eq!(
        out.result,
        CliRunResult::FoundErrors { errors: 1 },
        "submodule bump must not abort --diff: stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("newlyUnused"), "{}", out.stdout);
}

#[cfg(unix)]
#[test]
fn diff_tracks_symlinked_inherited_tsconfig_target() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "app",
              "devDependencies": { "vitest": "2.0.0" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-packages": {
                  "level": "error",
                  "sections": ["dependencies", "devDependencies"]
                }
              }
            }"#,
        ),
        ("tsconfig.json", r#"{ "extends": "./config/base.json" }"#),
        (
            "config/shared.actual",
            r#"{ "compilerOptions": { "types": ["vitest/globals"] } }"#,
        ),
        ("src/index.ts", "export const ok = 1;\n"),
    ]);
    std::os::unix::fs::symlink("shared.actual", d.path().join("config/base.json")).unwrap();
    init_git_repo(d.path());

    // Modify ONLY the canonical symlink target `config/shared.actual` while `tsconfig.json` and
    // `config/base.json` stay unchanged.
    std::fs::write(
        d.path().join("config/shared.actual"),
        r#"{ "compilerOptions": { "types": [] } }"#,
    )
    .unwrap();

    let out = run_in(d.path(), &["--diff=HEAD"]);
    assert_eq!(
        out.result,
        CliRunResult::FoundErrors { errors: 1 },
        "stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("vitest"), "{}", out.stdout);
}

#[cfg(unix)]
#[test]
fn diff_tracks_retargeted_inherited_tsconfig_symlink() {
    let d = project(&[
        (
            "package.json",
            r#"{
              "name": "app",
              "devDependencies": { "vitest": "2.0.0" }
            }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-packages": {
                  "level": "error",
                  "sections": ["dependencies", "devDependencies"]
                }
              }
            }"#,
        ),
        ("tsconfig.json", r#"{ "extends": "./config/base.json" }"#),
        (
            "config/old.actual",
            r#"{ "compilerOptions": { "types": ["vitest/globals"] } }"#,
        ),
        (
            "config/new.actual",
            r#"{ "compilerOptions": { "types": [] } }"#,
        ),
        ("src/index.ts", "export const ok = 1;\n"),
    ]);
    std::os::unix::fs::symlink("old.actual", d.path().join("config/base.json")).unwrap();
    init_git_repo(d.path());

    // Retarget ONLY the symlink `config/base.json` from `old.actual` to `new.actual`.
    // Base must resolve the symlink target (`old.actual`) rather than parsing the raw link text.
    std::fs::remove_file(d.path().join("config/base.json")).unwrap();
    std::os::unix::fs::symlink("new.actual", d.path().join("config/base.json")).unwrap();

    let out = run_in(d.path(), &["--diff=HEAD"]);
    assert_eq!(
        out.result,
        CliRunResult::FoundErrors { errors: 1 },
        "stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("vitest"), "{}", out.stdout);
}
