use oxcruise::CliRunResult;

use super::common::*;

#[test]
fn unused_rules_report_exports_dependencies_and_files() {
    let o = run_in(&unused_fixture(), &["-f", "github"]);
    assert_cli_snapshot("unused_github", report(&o));
}

#[test]
fn production_leaves_tests_out() {
    let o = run_in(&unused_fixture(), &["-f", "github", "--production"]);
    assert_cli_snapshot("unused_production", report(&o));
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
    assert_cli_snapshot("unused_modules_without_entry", report(&o));
    // an entry point makes the warning go away
    std::fs::write(
        d.path().join("package.json"),
        r#"{ "name": "p", "main": "src/a.ts" }"#,
    )
    .unwrap();
    let o = run_in(d.path(), &["-f", "github", "src"]);
    assert!(!o.stderr.contains("no entry point"), "{}", o.stderr);
}

#[test]
fn folder_structure_reports_the_seeded_violations() {
    let cwd = folder_structure_fixture();
    let text = run_in(&cwd, &[]);
    assert_eq!(text.result.code(), 1, "{}", report(&text));
    assert_cli_snapshot("folder_structure_text", report(&text));
    let json = run_in(&cwd, &["-f", "json"]);
    assert_eq!(json.result.code(), 1);
    assert_cli_snapshot("folder_structure_json", json.stdout);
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
    assert_cli_snapshot("folder_dependencies_text", report(&o));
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
fn type_only_dependencies_respects_monorepo_hoisted_deps() {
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
}

#[test]
fn barrel_files_rejects_zero_min_reexports_and_ignores_unused_modules_suppression() {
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
}

#[test]
fn webpack_config_entry_stays_production_entry() {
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
}

#[test]
fn barrel_files_ignore_type_only_skips_type_only_barrels() {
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
}

#[test]
fn type_only_dependencies_handles_reference_types_and_production() {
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
}

#[test]
fn coupling_rule_enforces_fan_out_fan_in_stable_dependencies_and_validation() {
    // Stable module `core.ts` (ca=3, ce=1 -> I=0.25) depends on volatile `volatile.ts` (ca=1, ce=2 -> I=0.67).
    // `hub.ts` has ce=3 (violates maxFanOut=2). `core.ts` has ca=3 (violates maxFanIn=2).
    let d = project(&[
        ("package.json", r#"{ "name": "demo" }"#),
        ("src/c1.ts", "import './core';\n"),
        ("src/c2.ts", "import './core';\n"),
        ("src/c3.ts", "import './core';\n"),
        (
            "src/core.ts",
            "import './volatile';\nimport type { T } from './type-volatile';\nexport type CoreT = T;\n",
        ),
        ("src/volatile.ts", "import './v1';\nimport './v2';\n"),
        (
            "src/type-volatile.ts",
            "import './v1';\nimport './v2';\nexport type T = number;\n",
        ),
        (
            "src/hub.ts",
            "import './v1';\nimport './v2';\nimport './v3';\n",
        ),
        (
            "src/ignored-hub.ts",
            "import './v1';\nimport './v2';\nimport './v3';\n",
        ),
        ("src/v1.ts", "export const v1 = 1;\n"),
        ("src/v2.ts", "export const v2 = 2;\n"),
        ("src/v3.ts", "export const v3 = 3;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "coupling": {
                  "level": "error",
                  "maxFanOut": 2,
                  "maxFanIn": 2,
                  "stableDependencies": true,
                  "ignoreTypeOnly": true,
                  "ignore": ["src/ignored-hub.ts"]
                }
              }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    let msgs: Vec<(&str, &str)> = viols
        .iter()
        .map(|x| (x["from"].as_str().unwrap(), x["message"].as_str().unwrap()))
        .collect();
    assert!(
        msgs.iter()
            .any(|(f, m)| *f == "src/hub.ts" && m.contains("max fan-out")),
        "{msgs:#?}"
    );
    assert!(
        !msgs.iter().any(|(f, _)| *f == "src/ignored-hub.ts"),
        "ignored module must be exempt: {msgs:#?}"
    );
    assert!(
        msgs.iter()
            .any(|(f, m)| *f == "src/core.ts" && m.contains("max fan-in")),
        "{msgs:#?}"
    );
    assert!(
        msgs.iter()
            .any(|(f, m)| *f == "src/core.ts" && m.contains("less stable")),
        "stableDependencies should flag core -> volatile: {msgs:#?}"
    );
    // `type-volatile.ts` edge must be skipped because `ignoreTypeOnly: true`.
    assert!(
        !viols.iter().any(|x| x["to"] == "src/type-volatile.ts"),
        "{viols:#?}"
    );

    // Determinism across thread counts.
    for t in ["2", "8"] {
        let many = run_in(d.path(), &["-f", "json", "--threads", t]);
        assert_eq!(many.stdout, out.stdout, "threads={t}");
    }

    // `stableDependencies: { minDelta: 0.9 }` suppresses the core -> volatile violation (delta < 0.9).
    std::fs::write(
        d.path().join(".oxcruiserc.json"),
        r#"{
          "entries": ["src"],
          "categories": { "correctness": "off", "suspicious": "off" },
          "rules": {
            "coupling": {
              "level": "error",
              "stableDependencies": { "minDelta": 0.9 },
              "ignoreTypeOnly": true
            }
          }
        }"#,
    )
    .unwrap();
    let high_delta = run_in(d.path(), &["-f", "json"]);
    assert_eq!(
        high_delta.result,
        CliRunResult::Success,
        "{}",
        high_delta.stdout
    );

    // Invalid minDelta (-0.1, 1.5) exits 2.
    for bad in ["-0.1", "1.5"] {
        std::fs::write(
            d.path().join(".oxcruiserc.json"),
            format!(
                r#"{{ "entries": ["src"], "rules": {{ "coupling": {{ "level": "error", "stableDependencies": {{ "minDelta": {bad} }} }} }} }}"#
            ),
        )
        .unwrap();
        assert_eq!(
            run_in(d.path(), &[]).result,
            CliRunResult::InvalidOptions,
            "minDelta={bad}"
        );
    }
}

#[test]
fn package_exports_enforces_workspace_public_api_boundaries() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            "tsconfig.json",
            r#"{
              "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                  "@acme/lib": ["./packages/lib/src/index.ts"],
                  "@acme/lib/*": ["./packages/lib/src/*"],
                  "@acme/open/*": ["./packages/open/src/*"]
                }
              }
            }"#,
        ),
        // Constrained package: `main: "./dist/index.js"` with tsconfig outDir/rootDir mapping to `src/index.ts`.
        (
            "packages/lib/package.json",
            r#"{ "name": "@acme/lib", "main": "./dist/index.js" }"#,
        ),
        (
            "packages/lib/tsconfig.json",
            r#"{ "compilerOptions": { "outDir": "dist", "rootDir": "src" } }"#,
        ),
        ("packages/lib/src/index.ts", "export const pub = 1;\n"),
        (
            "packages/lib/src/internal.ts",
            "export const secret = 2;\nexport type SecretT = string;\n",
        ),
        // Unconstrained package (no exports/main/module/types/bin): any import is allowed.
        ("packages/open/package.json", r#"{ "name": "@acme/open" }"#),
        ("packages/open/src/deep.ts", "export const openVal = 3;\n"),
        // Consumer package.
        (
            "packages/app/package.json",
            r#"{ "name": "@acme/app", "main": "src/index.ts" }"#,
        ),
        (
            "packages/app/src/index.ts",
            "import { pub } from '@acme/lib';\nimport { secret } from '@acme/lib/internal';\nimport type { SecretT } from '@acme/lib/internal';\nimport { openVal } from '@acme/open/deep';\nexport type Out = SecretT;\nexport const x = pub + secret + openVal;\n",
        ),
        (
            "packages/app/src/exempt.ts",
            "import { secret } from '@acme/lib/internal';\nexport const y = secret;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "package-exports": {
                  "level": "error",
                  "ignoreTypeOnly": true,
                  "ignore": ["packages/app/src/exempt.ts"]
                }
              }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    // Only the runtime import of `@acme/lib/internal` from `packages/app/src/index.ts` should fail.
    // `pub` (mapped from dist/index.js -> src/index.ts), `SecretT` (ignoreTypeOnly), `open/deep` (unconstrained),
    // and `exempt.ts` (ignore) must all pass.
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert_eq!(viols[0]["rule"], "package-exports");
    assert_eq!(viols[0]["from"], "packages/app/src/index.ts");
    assert_eq!(viols[0]["to"], "packages/lib/src/internal.ts");

    // Determinism across thread counts.
    for t in ["2", "8"] {
        let many = run_in(d.path(), &["-f", "json", "--threads", t]);
        assert_eq!(many.stdout, out.stdout, "threads={t}");
    }
}

#[test]
fn browser_map_target_stays_reachable_without_bypassing_package_exports() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            "tsconfig.json",
            r#"{
              "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                  "@acme/lib": ["./packages/lib/src/index.ts"],
                  "@acme/lib/*": ["./packages/lib/src/*"]
                }
              }
            }"#,
        ),
        (
            "packages/lib/package.json",
            r#"{
              "name": "@acme/lib",
              "exports": "./src/index.ts",
              "browser": {
                "./src/node-internal.ts": "./src/browser-internal.ts"
              }
            }"#,
        ),
        (
            "packages/lib/src/index.ts",
            "export { impl } from './node-internal';\n",
        ),
        (
            "packages/lib/src/node-internal.ts",
            "export const impl = 'node';\n",
        ),
        (
            "packages/lib/src/browser-internal.ts",
            "export const impl = 'browser';\n",
        ),
        (
            "packages/app/package.json",
            r#"{ "name": "@acme/app", "main": "src/index.ts" }"#,
        ),
        (
            "packages/app/src/index.ts",
            "import { impl } from '@acme/lib';\nexport const out = impl;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unused-modules": "error",
                "package-exports": "error"
              }
            }"#,
        ),
    ]);

    // 1. Importing only the public `@acme/lib` entry leaves `browser-internal.ts` with no direct
    // importer, yet `browser` reachability keeps `unused-modules` quiet.
    let public_out = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    assert_eq!(
        public_out.result.code(),
        0,
        "{}\n{}",
        public_out.stdout,
        public_out.stderr
    );
    let public_v: serde_json::Value = serde_json::from_str(&public_out.stdout).unwrap();
    let public_viols = public_v["violations"].as_array().unwrap();
    assert!(public_viols.is_empty(), "{public_viols:#?}");

    // 2. Deep-importing `browser-internal.ts` across packages must still violate `package-exports`.
    std::fs::write(
        d.path().join("packages/app/src/index.ts"),
        "import { impl } from '@acme/lib';\nimport { impl as browserImpl } from '@acme/lib/browser-internal';\nexport const out = impl + browserImpl;\n",
    )
    .unwrap();
    let out = run_in(d.path(), &["-f", "json", "--threads", "1"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let viols = v["violations"].as_array().unwrap();
    assert_eq!(viols.len(), 1, "{viols:#?}");
    assert_eq!(viols[0]["rule"], "package-exports");
    assert_eq!(viols[0]["from"], "packages/app/src/index.ts");
    assert_eq!(viols[0]["to"], "packages/lib/src/browser-internal.ts");
}

#[test]
fn remaining_builtin_package_and_dependency_rules_smoke_e2e() {
    let d = project(&[
        (
            "package.json",
            r#"{ "name": "root", "private": true, "workspaces": ["packages/*"] }"#,
        ),
        (
            "packages/app/package.json",
            r#"{
              "name": "@acme/app",
              "main": "src/index.ts",
              "dependencies": {
                "dep-deprecated": "1.0.0",
                "dup-pkg": "1.0.0"
              },
              "devDependencies": {
                "dev-only": "1.0.0",
                "dup-pkg": "1.0.0"
              },
              "optionalDependencies": {
                "opt-pkg": "1.0.0"
              },
              "peerDependencies": {
                "peer-pkg": "1.0.0"
              }
            }"#,
        ),
        (
            "packages/lib/package.json",
            r#"{ "name": "@acme/lib", "main": "src/index.ts" }"#,
        ),
        ("packages/lib/src/index.ts", "export const lib = 1;\n"),
        // Deprecated package
        (
            "node_modules/dep-deprecated/package.json",
            r#"{ "name": "dep-deprecated", "version": "1.0.0", "deprecated": "use something else", "main": "index.js" }"#,
        ),
        (
            "node_modules/dep-deprecated/index.js",
            "module.exports = 1;\n",
        ),
        // Dev-only package
        (
            "node_modules/dev-only/package.json",
            r#"{ "name": "dev-only", "version": "1.0.0", "main": "index.js" }"#,
        ),
        ("node_modules/dev-only/index.js", "module.exports = 1;\n"),
        // Optional package
        (
            "node_modules/opt-pkg/package.json",
            r#"{ "name": "opt-pkg", "version": "1.0.0", "main": "index.js" }"#,
        ),
        ("node_modules/opt-pkg/index.js", "module.exports = 1;\n"),
        // Peer package
        (
            "node_modules/peer-pkg/package.json",
            r#"{ "name": "peer-pkg", "version": "1.0.0", "main": "index.js" }"#,
        ),
        ("node_modules/peer-pkg/index.js", "module.exports = 1;\n"),
        // Undeclared package
        (
            "node_modules/ghost-pkg/package.json",
            r#"{ "name": "ghost-pkg", "version": "1.0.0", "main": "index.js" }"#,
        ),
        ("node_modules/ghost-pkg/index.js", "module.exports = 1;\n"),
        // Duplicate package: hoisted 1.0.0 and nested 2.0.0
        (
            "node_modules/dup-pkg/package.json",
            r#"{ "name": "dup-pkg", "version": "1.0.0", "main": "index.js" }"#,
        ),
        ("node_modules/dup-pkg/index.js", "module.exports = 1;\n"),
        (
            "packages/app/node_modules/dup-pkg/package.json",
            r#"{ "name": "dup-pkg", "version": "2.0.0", "main": "index.js" }"#,
        ),
        (
            "packages/app/node_modules/dup-pkg/index.js",
            "module.exports = 2;\n",
        ),
        // Test file imported by production source
        ("packages/app/src/helper.test.ts", "export const t = 1;\n"),
        (
            "packages/app/src/index.ts",
            concat!(
                "import 'ghost-pkg';\n",
                "import 'dev-only';\n",
                "import './helper.test';\n",
                "import '../../lib/src/index';\n",
                "import 'dep-deprecated';\n",
                "import 'dup-pkg';\n",
                "import 'opt-pkg';\n",
                "import 'peer-pkg';\n",
            ),
        ),
        ("packages/lib/src/use-dup.ts", "import 'dup-pkg';\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["packages"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "undeclared-packages": "error",
                "dev-dependencies-in-production": "error",
                "dependencies-on-tests": "error",
                "cross-package-relative-dependencies": "error",
                "deprecated-dependencies": "error",
                "duplicate-packages": "error",
                "optional-dependencies": "error",
                "peer-dependencies": "error"
              }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json"]);
    assert_eq!(out.result.code(), 1, "{}\n{}", out.stdout, out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let rules: std::collections::BTreeSet<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["rule"].as_str().unwrap())
        .collect();
    for expected in [
        "undeclared-packages",
        "dev-dependencies-in-production",
        "dependencies-on-tests",
        "cross-package-relative-dependencies",
        "deprecated-dependencies",
        "duplicate-packages",
        "optional-dependencies",
        "peer-dependencies",
    ] {
        assert!(
            rules.contains(expected),
            "missing `{expected}` in {rules:?}"
        );
    }
}

#[test]
fn jsdoc_only_packages_are_not_undeclared_and_pnpapi_is_core() {
    let d = project(&[
        (
            "node_modules/jsdoc-only/package.json",
            r#"{ "name": "jsdoc-only", "main": "index.js" }"#,
        ),
        ("node_modules/jsdoc-only/index.js", "module.exports = {};\n"),
        (
            "package.json",
            r#"{ "name": "app", "main": "src/index.js" }"#,
        ),
        (
            "src/index.js",
            "/** @type {import('jsdoc-only').Thing} */\nimport pnp from 'pnpapi';\nexport const x = pnp;\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "error", "suspicious": "off" },
              "rules": {
                "undeclared-packages": "error",
                "unresolved-dependencies": "error"
              }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json"]);
    assert_eq!(out.result.code(), 0, "{}\n{}", out.stdout, out.stderr);
}

#[test]
fn default_import_interop_sfc_default_reexported_framework_dups_and_public_assets() {
    let d = project(&[
        ("public/logo.svg", "<svg/>"),
        (
            "package.json",
            r#"{
              "name": "app",
              "main": "src/index.ts",
              "dependencies": { "next": "15.0.0" }
            }"#,
        ),
        (
            "src/lib.ts",
            "export const usedFn = 1;\nexport const deadFn = 2;\n",
        ),
        (
            "src/Comp.vue",
            "<script setup lang=\"ts\">\nexport interface DeadProps { x: number }\n</script>\n<template><div/></template>\n",
        ),
        (
            "src/handlers.ts",
            "const handler = () => {};\nexport { handler as GET, handler as POST };\n",
        ),
        (
            "src/app/api/route.ts",
            "export { GET, POST } from '../../handlers';\n",
        ),
        ("src/sibling.mjs", "export const s = 1;\n"),
        ("src/sibling.d.mts", "export declare const s: number;\n"),
        (
            "src/index.ts",
            "import lib from './lib';\nimport Comp from './Comp.vue';\nimport logo from '/logo.svg?url';\nimport { s } from './sibling.mjs';\nconsole.log(lib.usedFn, Comp, logo, s);\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "error", "suspicious": "off" },
              "rules": {
                "unused-exports": "error",
                "unused-modules": { "level": "error", "ignore": ["!src/sibling.d.mts"] },
                "unresolved-dependencies": "error"
              }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let msgs: Vec<(&str, &str)> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["rule"].as_str().unwrap(), x["message"].as_str().unwrap()))
        .collect();
    assert!(
        msgs.iter()
            .any(|&(r, m)| r == "unused-exports" && m.contains("`deadFn`")),
        "deadFn should be reported: {msgs:?}"
    );
    assert!(
        !msgs
            .iter()
            .any(|&(r, m)| r == "unused-exports" && m.contains("`usedFn`")),
        "usedFn must be credited via default-import interop: {msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|&(r, m)| r == "unused-exports" && m.contains("`DeadProps`")),
        "SFC implied default must not mark unrelated DeadProps used: {msgs:?}"
    );
    assert!(
        !msgs
            .iter()
            .any(|&(r, m)| r == "unused-exports" && m.contains("same binding")),
        "re-exported Next.js GET/POST duplicate pair must be suppressed on helper: {msgs:?}"
    );
    assert!(
        !msgs.iter().any(|&(r, _)| r == "unused-modules"),
        "companion .d.mts beside reached .mjs must not be reported: {msgs:?}"
    );
    assert!(
        !msgs.iter().any(|&(r, _)| r == "unresolved-dependencies"),
        "public/logo.svg?url must resolve: {msgs:?}"
    );
}

#[test]
fn source_only_ts_workspace_sibling_and_leading_slash_alias() {
    let d = project(&[
        (
            "node_modules/clsx/package.json",
            r#"{ "name": "clsx", "main": "index.js" }"#,
        ),
        (
            "node_modules/clsx/index.js",
            "export const clsx = () => '';\n",
        ),
        (
            "package.json",
            r#"{ "name": "mono", "workspaces": ["apps/*", "packages/*"] }"#,
        ),
        (
            "packages/ui/package.json",
            r#"{ "name": "@mono/ui", "main": "./src/index.ts" }"#,
        ),
        (
            "packages/ui/src/index.ts",
            "import { clsx } from 'clsx';\nexport const btn = () => clsx();\n",
        ),
        (
            "apps/web/package.json",
            r#"{ "name": "@mono/web", "main": "src/index.ts", "dependencies": { "@mono/ui": "workspace:*", "clsx": "^2.0.0", "unused-dep": "^1.0.0" } }"#,
        ),
        ("apps/web/src/util.ts", "export const hi = 1;\n"),
        (
            "apps/web/src/index.ts",
            "import { btn } from '@mono/ui';\nimport { hi } from '/@/util';\nconsole.log(btn(), hi);\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["apps", "packages"],
              "resolve": { "alias": { "/@": "./apps/web/src" } },
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-packages": "error" }
            }"#,
        ),
    ]);

    let out = run_in(d.path(), &["-f", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let pkgs: Vec<&str> = v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["message"].as_str().unwrap())
        .collect();
    assert!(
        !pkgs.iter().any(|m| m.contains("`clsx`")),
        "clsx used by source-only TS workspace @mono/ui must be credited on app: {pkgs:?}"
    );
    assert!(
        pkgs.iter().any(|m| m.contains("`unused-dep`")),
        "truly unused dep must still be reported: {pkgs:?}"
    );
    // Verify leading-slash alias `/@/util` is tagged with `aliased-config`.
    let web_index = v["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"].as_str() == Some("apps/web/src/index.ts"))
        .unwrap();
    let alias_dep = web_index["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dep| dep["specifier"].as_str() == Some("/@/util"))
        .unwrap();
    let kinds: Vec<&str> = alias_dep["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k.as_str().unwrap())
        .collect();
    assert!(
        kinds.contains(&"aliased-config"),
        "leading-slash alias must be tagged aliased-config: {kinds:?}"
    );
}

#[test]
fn review_regressions_jsx_pragma_prod_configs_framework_reexports_and_workspace_credits() {
    // 1. `@jsxImportSource` resolves the implicit `/jsx-runtime` subpath as runtime usage:
    //    not flagged by `unresolved-dependencies` (even when the package only exports
    //    `./jsx-runtime` without a root `.` export) or `type-only-dependencies`, and flagged
    //    by `undeclared-packages` when undeclared.
    let jsx_proj = project(&[
        (
            "package.json",
            r#"{ "main": "src/index.tsx", "dependencies": { "only-runtime": "^1.0.0" } }"#,
        ),
        (
            "node_modules/only-runtime/package.json",
            r#"{ "name": "only-runtime", "exports": { "./jsx-runtime": "./jsx-runtime.js" } }"#,
        ),
        (
            "node_modules/only-runtime/jsx-runtime.js",
            "export const jsx = () => {};\n",
        ),
        (
            "node_modules/unlisted-jsx/package.json",
            r#"{ "name": "unlisted-jsx", "exports": { "./jsx-runtime": "./jsx-runtime.js" } }"#,
        ),
        (
            "node_modules/unlisted-jsx/jsx-runtime.js",
            "export const jsx = () => {};\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": {
                "unresolved-dependencies": "error",
                "type-only-dependencies": "error",
                "undeclared-packages": "error"
              }
            }"#,
        ),
        (
            "src/index.tsx",
            "/** @jsxImportSource only-runtime */\nimport './other';\nexport const A = () => <div />;\n",
        ),
        (
            "src/other.tsx",
            "/** @jsxImportSource unlisted-jsx */\nexport const B = () => <span />;\n",
        ),
    ]);
    let jsx_out = run_in(jsx_proj.path(), &["-f", "json"]);
    let jsx_json: serde_json::Value = serde_json::from_str(&jsx_out.stdout).unwrap();
    let jsx_viols: Vec<(&str, &str)> = jsx_json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["rule"].as_str().unwrap(), x["message"].as_str().unwrap()))
        .collect();
    assert!(
        !jsx_viols
            .iter()
            .any(|(r, _)| *r == "unresolved-dependencies"),
        "@jsxImportSource must resolve /jsx-runtime without false unresolved errors: {jsx_viols:?}"
    );
    assert!(
        !jsx_viols
            .iter()
            .any(|(r, m)| *r == "type-only-dependencies" && m.contains("only-runtime")),
        "only-runtime from @jsxImportSource is runtime usage: {jsx_viols:?}"
    );
    assert!(
        jsx_viols
            .iter()
            .any(|(r, m)| *r == "undeclared-packages" && m.contains("unlisted-jsx")),
        "undeclared @jsxImportSource package must be flagged: {jsx_viols:?}"
    );

    // 2. `esbuild.config.*` entries stay production entries under `--production`.
    let esbuild_proj = project(&[
        (
            "package.json",
            r#"{ "name": "esbuild-app", "main": "src/server.ts", "devDependencies": { "esbuild": "^0.24.0" } }"#,
        ),
        (
            "esbuild.config.mjs",
            r#"export default { entryPoints: ["src/client.ts"] };"#,
        ),
        ("src/server.ts", "export const s = 1;\n"),
        (
            "src/client.ts",
            "import { helper } from './client-helper';\nconsole.log(helper);\n",
        ),
        ("src/client-helper.ts", "export const helper = 2;\n"),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["src"],
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-modules": "error" }
            }"#,
        ),
    ]);
    let esbuild_out = run_in(esbuild_proj.path(), &["--production", "-f", "json"]);
    let esbuild_json: serde_json::Value = serde_json::from_str(&esbuild_out.stdout).unwrap();
    assert_eq!(
        esbuild_json["violations"].as_array().unwrap().len(),
        0,
        "esbuild entryPoints must stay production entries: {esbuild_json}"
    );

    // 3. `unused-exports` duplicate suppression ignores type-only re-exports and `export *`
    //    forwarding of `default`.
    let next_proj = project(&[
        (
            "package.json",
            r#"{ "dependencies": { "next": "^15.0.0" } }"#,
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-exports": "error" }
            }"#,
        ),
        (
            "app/type-route/route.ts",
            "export type { A as GET, B as POST } from './helper';\nexport const PUT = () => {};\n",
        ),
        (
            "app/type-route/helper.ts",
            "const fn = () => {};\nexport { fn as A, fn as B };\n",
        ),
        ("app/star-route/route.ts", "export * from './helper';\n"),
        (
            "app/star-route/helper.ts",
            "const handler = () => {};\nexport default handler;\nexport { handler as GET };\n",
        ),
    ]);
    let next_out = run_in(next_proj.path(), &["-f", "json"]);
    let next_json: serde_json::Value = serde_json::from_str(&next_out.stdout).unwrap();
    let dup_msgs: Vec<(&str, &str)> = next_json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["from"].as_str().unwrap(), x["message"].as_str().unwrap()))
        .collect();
    assert!(
        dup_msgs
            .iter()
            .any(|(f, m)| *f == "app/type-route/helper.ts"
                && m.contains("export the same binding")),
        "type-only re-export must not suppress duplicate export: {dup_msgs:?}"
    );
    assert!(
        dup_msgs
            .iter()
            .any(|(f, m)| *f == "app/star-route/helper.ts"
                && m.contains("export the same binding")),
        "`export *` must not suppress duplicate `default` export: {dup_msgs:?}"
    );

    // 4. `unused-packages` does not credit workspace deps when an alias resolves `@mono/ui` to an
    //    app-local file, nor when the workspace's runtime entry is JS (`source` is TS only).
    let ws_proj = project(&[
        (
            "node_modules/clsx/package.json",
            r#"{ "name": "clsx", "main": "index.js" }"#,
        ),
        (
            "node_modules/clsx/index.js",
            "export const clsx = () => '';\n",
        ),
        (
            "package.json",
            r#"{ "name": "mono", "workspaces": ["apps/*", "packages/*"] }"#,
        ),
        (
            "packages/ui/package.json",
            r#"{ "name": "@mono/ui", "main": "./src/index.ts" }"#,
        ),
        (
            "packages/ui/src/index.ts",
            "import { clsx } from 'clsx';\nexport const ui = () => clsx();\n",
        ),
        (
            "packages/built/package.json",
            r#"{ "name": "@mono/built", "main": "./index.js", "source": "./src/index.ts" }"#,
        ),
        ("packages/built/index.js", "export const b = () => '';\n"),
        (
            "packages/built/src/index.ts",
            "import { clsx } from 'clsx';\nexport const b = () => clsx();\n",
        ),
        (
            "apps/web/package.json",
            r#"{ "name": "@mono/web", "main": "src/index.ts", "dependencies": { "@mono/ui": "workspace:*", "@mono/built": "workspace:*", "clsx": "^2.0.0" } }"#,
        ),
        ("apps/web/src/local-ui.ts", "export const ui = () => '';\n"),
        (
            "apps/web/src/index.ts",
            "import { ui } from '@mono/ui';\nimport { b } from '@mono/built';\nconsole.log(ui(), b());\n",
        ),
        (
            ".oxcruiserc.json",
            r#"{
              "entries": ["apps", "packages"],
              "resolve": { "alias": { "@mono/ui": "./apps/web/src/local-ui.ts" } },
              "categories": { "correctness": "off", "suspicious": "off" },
              "rules": { "unused-packages": "error" }
            }"#,
        ),
    ]);
    let ws_out = run_in(ws_proj.path(), &["-f", "json"]);
    let ws_json: serde_json::Value = serde_json::from_str(&ws_out.stdout).unwrap();
    let ws_viols: Vec<&str> = ws_json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["message"].as_str().unwrap())
        .collect();
    assert!(
        ws_viols.iter().any(|m| m.contains("`clsx`")),
        "clsx must remain unused on app when @mono/ui is aliased locally and @mono/built has JS main: {ws_viols:?}"
    );
}
