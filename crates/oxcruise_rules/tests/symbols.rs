//! `unused-exports` and `unused-packages`, on graphs with exports, used names and manifests.

use oxcruise_rules::testing::Tester;
use serde_json::{Value, json};

fn exports(options: Value) -> Tester {
    Tester::rule("unused-exports", options)
}

fn deps(options: Value) -> Tester {
    Tester::rule("unused-packages", options)
}

#[test]
fn unused_exports_are_reported_and_used_ones_are_not() {
    insta::assert_snapshot!(
        "unused_exports_basic",
        exports(Value::Null).fail(&[
            "main.ts -> lib.ts [names=used,Used]",
            "main.ts [exports=run]",
            "lib.ts [exports=used,unused,T:type,default]",
        ])
    );
}

#[test]
fn an_import_that_cannot_be_narrowed_uses_everything() {
    exports(Value::Null).pass(&[
        "main.ts -> lib.ts",
        "main.ts [exports=run]",
        "lib.ts [exports=a,b,default]",
    ]);
}

#[test]
fn exports_travel_through_barrels() {
    let t = exports(Value::Null);
    insta::assert_snapshot!(
        "unused_exports_barrel",
        t.fail(&[
            "app.ts -> index.ts [names=y]",
            "index.ts -> impl.ts [reexport=x:y names=]",
            "index.ts -> other.ts [star names=]",
            "impl.ts [exports=x,z]",
            "other.ts [exports=o]",
            "app.ts [exports=main]",
        ])
    );
    // `export * as ns` and `ns.a`
    insta::assert_snapshot!(
        "unused_exports_namespace",
        t.fail(&[
            "app.ts -> index.ts [names=ns.a]",
            "index.ts -> impl.ts [ns=ns names=]",
            "impl.ts [exports=a,b]",
            "app.ts [exports=main]",
        ])
    );
}

#[test]
fn entry_points_keep_their_exports() {
    // `api.ts` is imported inside the project, but declared public by an option
    let lines = [
        "app.ts -> api.ts [names=a]",
        "app.ts [exports=main]",
        "api.ts [exports=a,b]",
    ];
    insta::assert_snapshot!("unused_exports_inner", exports(Value::Null).fail(&lines));
    exports(json!({ "entries": ["api.ts"] })).pass(&lines);
    // checking entry points against their importers only
    insta::assert_snapshot!(
        "unused_exports_entry_exports",
        exports(json!({ "includeEntryExports": true })).fail(&lines)
    );
}

#[test]
fn options_narrow_the_report() {
    let lines = [
        "main.ts -> lib.ts [names=a]",
        "main.ts [exports=run]",
        "lib.ts [exports=a,T:type,inFile^,b]",
    ];
    insta::assert_snapshot!("unused_exports_default", exports(Value::Null).fail(&lines));
    insta::assert_snapshot!(
        "unused_exports_no_types",
        exports(json!({ "types": false })).fail(&lines)
    );
    insta::assert_snapshot!(
        "unused_exports_in_file",
        exports(json!({ "ignoreExportsUsedInFile": true, "types": false })).fail(&lines)
    );
    exports(json!({ "ignore": ["lib.ts"] })).pass(&lines);
}

#[test]
fn unused_members_of_a_used_enum_are_reported() {
    let t = exports(Value::Null);
    insta::assert_snapshot!(
        "unused_exports_members",
        t.fail(&[
            "main.ts -> lib.ts [names=E.A,Whole,Ns.f]",
            "main.ts [exports=run]",
            "lib.ts [exports=E{A+B+C},Whole{X+Y},Ns{f+g},Dead{Q}]",
        ])
    );
    exports(json!({ "members": false })).fail(&[
        "main.ts -> lib.ts [names=E.A]",
        "main.ts [exports=run]",
        "lib.ts [exports=E{A+B},Other]",
    ]);
}

#[test]
fn a_comment_silences_one_export() {
    insta::assert_snapshot!(
        "unused_exports_suppressed",
        exports(Value::Null).fail(&[
            "main.ts -> lib.ts [names=a]",
            "main.ts [exports=run]",
            "lib.ts [exports=a,quiet~unused-exports,loud~other-rule,all~*]",
        ])
    );
}

#[test]
fn one_binding_exported_twice_is_reported() {
    insta::assert_snapshot!(
        "unused_exports_duplicates",
        exports(Value::Null).fail(&[
            "main.ts -> lib.ts [names=Foo,default]",
            "main.ts [exports=run]",
            "lib.ts [exports=default,Foo@default]",
        ])
    );
}

#[test]
fn unused_packages_are_reported_at_their_line_in_package_json() {
    let t = deps(Value::Null).with_manifest(
        "",
        &[
            ("dependencies", "used"),
            ("dependencies", "unused"),
            ("dependencies", "@scope/pkg"),
            ("devDependencies", "tool"),
            ("peerDependencies", "peer"),
        ],
    );
    insta::assert_snapshot!(
        "unused_packages_basic",
        t.fail(&[
            "src/a.ts -> used/sub/path as used/sub/path [npm]",
            "src/a.ts -> @scope/pkg/x as @scope/pkg/x [npm]",
        ])
    );
}

#[test]
fn types_node_and_peers_follow_what_is_used() {
    let t = deps(json!({ "sections": ["dependencies", "devDependencies", "peerDependencies"] }))
        .with_manifest(
            "",
            &[
                ("dependencies", "react-dom>react"),
                ("peerDependencies", "react"),
                ("devDependencies", "@types/node"),
                ("devDependencies", "@types/lodash"),
                ("dependencies", "lodash"),
                ("devDependencies", "@types/unrelated"),
                ("devDependencies", "@types/scope__pkg"),
                ("dependencies", "@scope/pkg"),
            ],
        );
    insta::assert_snapshot!(
        "unused_packages_follow",
        t.fail(&[
            "src/a.ts -> react-dom [npm]",
            "src/a.ts -> lodash [npm]",
            "src/a.ts -> fs [core]",
            "src/a.ts -> @scope/pkg [npm]",
        ])
    );
}

#[test]
fn each_package_json_checks_its_own_modules() {
    let t = deps(Value::Null)
        .with_manifest(
            "",
            &[("dependencies", "root-only"), ("dependencies", "shared")],
        )
        .with_manifest(
            "packages/a",
            &[("dependencies", "shared"), ("dependencies", "a-only")],
        )
        .with_manifest("packages/empty", &[("dependencies", "never-checked")]);
    insta::assert_snapshot!(
        "unused_packages_workspaces",
        t.fail(&[
            "src/x.ts -> root-only [npm]",
            "packages/a/src/y.ts -> shared [npm]",
            "packages/a/src/y.ts -> ./z.ts",
        ])
    );
}

#[test]
fn whole_graph_rules_survive_overrides() {
    let lines = [
        "packages/a/src/x.ts -> ./y.ts",
        "packages/b/src/x.ts -> ./y.ts",
    ];
    let with = |overrides: Value| {
        Tester::config(json!({
            "rules": { "unused-packages": "error" },
            "overrides": overrides,
        }))
        .with_manifest("packages/a", &[("dependencies", "a-dep")])
        .with_manifest("packages/b", &[("dependencies", "b-dep")])
    };
    let count = |t: &Tester| t.run(&lines).violations.len();

    // an override that matches nothing must not hide the rule
    assert_eq!(
        count(&with(
            json!([{ "files": ["nothing/**"], "rules": { "unused-packages": "warn" } }])
        )),
        2
    );
    // turning it off for one package hides only that package's finding
    let t = with(json!([{ "files": ["packages/a/**"], "rules": { "unused-packages": "off" } }]));
    let result = t.run(&lines);
    assert_eq!(result.violations.len(), 1);
    assert!(
        result.violations[0].message.contains("b-dep"),
        "{:?}",
        result.violations
    );
}

#[test]
fn unused_packages_options() {
    let lines = ["src/a.ts -> used [npm]"];
    let manifest = [
        ("dependencies", "used"),
        ("dependencies", "ignored-one"),
        ("devDependencies", "dev"),
    ];
    deps(json!({ "ignore": ["ignored-*"] }))
        .with_manifest("", &manifest)
        .pass(&lines);
    insta::assert_snapshot!(
        "unused_packages_sections",
        deps(json!({ "sections": ["devDependencies"] }))
            .with_manifest("", &manifest)
            .fail(&lines)
    );
}

fn files(options: Value) -> Tester {
    Tester::rule("unused-modules", options)
}

#[test]
fn files_not_reachable_from_an_entry_are_reported() {
    let t = files(Value::Null)
        .with_manifest("", &[("dependencies", "x")])
        .with_entry_files("", &["dist/cli.js"], (Some("dist"), Some("src")));
    insta::assert_snapshot!(
        "unused_modules_basic",
        t.fail(&[
            "src/cli.ts -> src/used.ts",
            "src/used.ts -> src/deeper.ts",
            "src/dead.ts -> src/dead2.ts",
            "src/dead2.ts -> src/dead.ts",
            "src/types.d.ts",
            "vite.config.ts",
        ])
    );
}

#[test]
fn without_entries_nothing_is_reported() {
    files(Value::Null)
        .with_manifest("", &[])
        .pass(&["src/a.ts -> src/b.ts", "src/c.ts"]);
}

#[test]
fn index_files_and_the_entries_option_are_entries() {
    let t = files(json!({ "entries": ["scripts/*.ts"] })).with_manifest("", &[]);
    insta::assert_snapshot!(
        "unused_modules_entries",
        t.fail(&[
            "src/index.ts -> src/a.ts",
            "scripts/build.ts -> scripts/lib.ts",
            "src/orphan.ts",
        ])
    );
}

#[test]
fn ignore_file_keeps_a_module_and_what_it_imports() {
    let t = files(Value::Null).with_manifest("", &[]);
    t.pass(&[
        "src/index.ts",
        "src/kept.ts -> src/dep.ts [ignore-file=unused-modules]",
        "src/kept.ts [ignore-file=unused-modules]",
    ]);
}

#[test]
fn tool_conventions_make_entries() {
    let manifest = [("devDependencies", "vitest"), ("dependencies", "next")];
    let lines = [
        "app/page.tsx -> components/button.tsx",
        "app/helpers.ts",
        "src/x.test.ts -> src/x.ts",
        "next.config.ts",
        "src/unused.ts",
    ];
    insta::assert_snapshot!(
        "unused_modules_conventions",
        files(Value::Null).with_manifest("", &manifest).fail(&lines)
    );
    insta::assert_snapshot!(
        "unused_modules_conventions_off",
        files(json!({ "conventions": ["vitest"] }))
            .with_manifest("", &manifest)
            .fail(&lines)
    );
}

#[test]
fn conventions_make_exports_public_and_packages_used() {
    // an export of a route file is public, and `@vitest/coverage-v8` is loaded by vitest
    exports(Value::Null)
        .with_manifest("", &[("devDependencies", "next")])
        .pass(&[
            "app/page.tsx -> lib.ts [names=a]",
            "app/page.tsx [exports=default]",
            "lib.ts [exports=a]",
        ]);
    deps(json!({ "sections": ["devDependencies"] }))
        .with_manifest(
            "",
            &[
                ("devDependencies", "vitest"),
                ("devDependencies", "@vitest/coverage-v8"),
            ],
        )
        .pass(&["src/a.ts -> vitest [npm-dev]"]);
    insta::assert_snapshot!(
        "unused_packages_conventions_off",
        deps(json!({ "sections": ["devDependencies"], "conventions": false }))
            .with_manifest(
                "",
                &[
                    ("devDependencies", "vitest"),
                    ("devDependencies", "@vitest/coverage-v8"),
                ],
            )
            .fail(&["src/a.ts -> vitest [npm-dev]"])
    );
}

#[test]
fn unknown_conventions_are_rejected() {
    let cfg: oxcruise_config::OxcruiseConfig = serde_json::from_value(json!({
        "rules": { "unused-modules": { "level": "error", "conventions": ["nope"] } }
    }))
    .unwrap();
    let err = oxcruise_rules::Engine::new(&cfg, None).err().unwrap();
    assert!(
        err.iter().any(|e| e.contains("unknown convention `nope`")),
        "{err:?}"
    );
}

#[test]
fn production_mode_leaves_tests_out() {
    let lines = [
        "src/a.ts -> src/lib.ts [names=used]",
        "src/a.ts [exports=run]",
        "src/lib.test.ts -> src/lib.ts [names=testOnly]",
        "src/lib.test.ts [exports=helper]",
        "src/lib.ts [exports=used,testOnly]",
    ];
    exports(Value::Null).pass(&lines);
    insta::assert_snapshot!(
        "unused_exports_production",
        exports(json!({ "production": true })).fail(&lines)
    );

    // files only tests reach, and dev dependencies
    let t = files(json!({ "production": true })).with_manifest("", &[]);
    insta::assert_snapshot!(
        "unused_modules_production",
        t.fail(&[
            "src/index.ts -> src/a.ts",
            "src/lib.test.ts -> src/helper.ts",
        ])
    );
    deps(json!({ "production": true, "sections": ["dependencies", "devDependencies"] }))
        .with_manifest("", &[("devDependencies", "tool"), ("dependencies", "used")])
        .pass(&["src/a.ts -> used [npm]", "src/a.test.ts -> tool [npm-dev]"]);
    insta::assert_snapshot!(
        "unused_packages_production",
        deps(json!({ "production": true }))
            .with_manifest("", &[("dependencies", "only-tests")])
            .fail(&["src/a.test.ts -> only-tests [npm]", "src/a.ts"])
    );
}

#[test]
fn set_option_overrides_the_config() {
    let cfg: oxcruise_config::OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": { "level": "error", "types": false } }
    }))
    .unwrap();
    let mut engine = oxcruise_rules::Engine::new(&cfg, None).unwrap();
    engine.set_option("unused-exports", "production", &json!(true));
    engine.set_option("unused-packages", "production", &json!(true));
    assert!(engine.wants_symbols());
}

#[test]
fn unused_modules_dev_entries_and_precedence() {
    let dev = json!({
        "devEntries": [
            "scripts/**",
            "ui/.storybook/**",
            "spec/setupTests.ts",
            "redocly-plugins/**"
        ]
    });
    // Normal run: dev entries and modules they import pass; truly unreached module fails.
    files(dev.clone()).with_manifest("", &[]).pass(&[
        "src/index.ts -> src/app.ts",
        "scripts/gen.ts -> src/legacy.ts",
        "ui/.storybook/main.ts",
        "spec/setupTests.ts",
        "redocly-plugins/custom.mjs",
    ]);
    let normal_fail = files(dev).with_manifest("", &[]).fail(&[
        "src/index.ts -> src/app.ts",
        "scripts/gen.ts -> src/legacy.ts",
        "src/dead.ts",
    ]);
    assert!(normal_fail.contains("src/dead.ts"), "{normal_fail}");
    assert!(!normal_fail.contains("src/legacy.ts"), "{normal_fail}");
    assert!(!normal_fail.contains("scripts/gen.ts"), "{normal_fail}");

    // Production run: dev entries are not reported, while src/legacy.ts imported only by them is.
    let prod = json!({
        "production": true,
        "devEntries": ["scripts/**", "ui/.storybook/**", "spec/setupTests.ts"]
    });
    let prod_fail = files(prod).with_manifest("", &[]).fail(&[
        "src/index.ts -> src/app.ts",
        "scripts/gen.ts -> src/legacy.ts",
        "ui/.storybook/main.ts",
        "spec/setupTests.ts",
    ]);
    assert!(prod_fail.contains("src/legacy.ts"), "{prod_fail}");
    assert!(!prod_fail.contains("scripts/gen.ts"), "{prod_fail}");
    assert!(!prod_fail.contains("ui/.storybook/main.ts"), "{prod_fail}");
    assert!(!prod_fail.contains("spec/setupTests.ts"), "{prod_fail}");
    assert!(!prod_fail.contains("src/app.ts"), "{prod_fail}");

    // Precedence 1: devEntries overrides auto-discovered `index.ts`.
    let e2e_fail = files(json!({
        "production": true,
        "devEntries": ["packages/e2e/**"]
    }))
    .with_manifest("", &[])
    .with_manifest("packages/e2e", &[])
    .fail(&[
        "src/index.ts -> src/prod.ts",
        "packages/e2e/src/index.ts -> src/e2e-helper.ts",
    ]);
    assert!(e2e_fail.contains("src/e2e-helper.ts"), "{e2e_fail}");
    assert!(
        !e2e_fail.contains("packages/e2e/src/index.ts"),
        "{e2e_fail}"
    );
    assert!(!e2e_fail.contains("src/prod.ts"), "{e2e_fail}");

    // Precedence 2: test / devEntries overrides broad `entries` in production mode.
    let pages_fail = files(json!({
        "production": true,
        "entries": ["src/pages/**"],
        "devEntries": ["src/pages/**/*.stories.ts"]
    }))
    .with_manifest("", &[])
    .fail(&[
        "src/pages/home.ts -> src/real.ts",
        "src/pages/home.test.ts -> src/test-only.ts",
        "src/pages/home.stories.ts -> src/story-only.ts",
    ]);
    assert!(pages_fail.contains("src/test-only.ts"), "{pages_fail}");
    assert!(pages_fail.contains("src/story-only.ts"), "{pages_fail}");
    assert!(!pages_fail.contains("src/real.ts"), "{pages_fail}");
    assert!(!pages_fail.contains("home.test.ts"), "{pages_fail}");
    assert!(!pages_fail.contains("home.stories.ts"), "{pages_fail}");
}

#[test]
fn unused_exports_dev_entries() {
    let lines = [
        "src/index.ts -> src/lib.ts [names=prodUsed]",
        "src/index.ts [exports=main]",
        "scripts/gen.ts -> src/lib.ts [names=devUsed]",
        "scripts/gen.ts [exports=runScript]",
        "src/lib.ts [exports=prodUsed,devUsed]",
    ];
    // Normal run: dev entry's exports are public and exports it imports are used.
    exports(json!({ "devEntries": ["scripts/**"] }))
        .with_manifest("", &[])
        .pass(&lines);

    // Production run: dev entry's own exports are skipped, and its imports do not keep src/ exports alive.
    let prod_fail = exports(json!({
        "production": true,
        "devEntries": ["scripts/**"]
    }))
    .with_manifest("", &[])
    .fail(&lines);
    assert!(prod_fail.contains("devUsed"), "{prod_fail}");
    assert!(!prod_fail.contains("prodUsed"), "{prod_fail}");
    assert!(!prod_fail.contains("runScript"), "{prod_fail}");
}

#[test]
fn unused_packages_dev_entries_and_validation() {
    let manifest = [
        ("dependencies", "prod-pkg"),
        ("dependencies", "dev-only-pkg"),
    ];
    let lines = [
        "src/index.ts -> prod-pkg [npm]",
        "scripts/gen.ts -> dev-only-pkg [npm]",
    ];
    // Normal run: package imported by dev entry counts as used.
    deps(json!({ "devEntries": ["scripts/**"] }))
        .with_manifest("", &manifest)
        .pass(&lines);

    // Production run: package imported only by dev entry is reported as unused.
    let prod_fail = deps(json!({
        "production": true,
        "devEntries": ["scripts/**"]
    }))
    .with_manifest("", &manifest)
    .fail(&lines);
    assert!(prod_fail.contains("dev-only-pkg"), "{prod_fail}");
    assert!(!prod_fail.contains("prod-pkg"), "{prod_fail}");

    // Invalid `devEntries` option fails config validation even when production is false.
    let cfg: oxcruise_config::OxcruiseConfig = serde_json::from_value(json!({
        "rules": { "unused-packages": { "level": "error", "devEntries": 123 } }
    }))
    .unwrap();
    assert!(oxcruise_rules::Engine::new(&cfg, None).is_err());
}

#[test]
fn conventions_split_production_and_dev_entries() {
    // Storybook: story keeps Button alive in normal run, but not in production mode.
    let sb_manifest = [
        ("devDependencies", "@storybook/react"),
        ("dependencies", "story-only-dep"),
        ("dependencies", "prod-dep"),
    ];
    let sb_modules = [
        "src/index.ts -> src/App.tsx",
        "src/Button.stories.tsx -> src/Button.tsx",
    ];
    files(Value::Null)
        .with_manifest("", &sb_manifest)
        .pass(&sb_modules);
    let sb_prod_modules = files(json!({ "production": true }))
        .with_manifest("", &sb_manifest)
        .fail(&sb_modules);
    assert!(
        sb_prod_modules.contains("src/Button.tsx"),
        "{sb_prod_modules}"
    );
    assert!(
        !sb_prod_modules.contains("src/Button.stories.tsx"),
        "{sb_prod_modules}"
    );
    assert!(
        !sb_prod_modules.contains("src/App.tsx"),
        "{sb_prod_modules}"
    );

    let sb_exports = [
        "src/index.ts -> src/Button.tsx [names=Button]",
        "src/Button.stories.tsx -> src/Button.tsx [names=StoryHelper]",
        "src/Button.stories.tsx [exports=Default]",
        "src/Button.tsx [exports=Button,StoryHelper]",
    ];
    exports(Value::Null)
        .with_manifest("", &sb_manifest)
        .pass(&sb_exports);
    let sb_prod_exports = exports(json!({ "production": true }))
        .with_manifest("", &sb_manifest)
        .fail(&sb_exports);
    assert!(sb_prod_exports.contains("StoryHelper"), "{sb_prod_exports}");
    assert!(!sb_prod_exports.contains("Default"), "{sb_prod_exports}");

    let sb_deps = [
        "src/index.ts -> prod-dep [npm]",
        ".storybook/main.ts -> story-only-dep [npm]",
    ];
    deps(Value::Null)
        .with_manifest("", &sb_manifest)
        .pass(&sb_deps);
    let sb_prod_deps = deps(json!({ "production": true }))
        .with_manifest("", &sb_manifest)
        .fail(&sb_deps);
    assert!(sb_prod_deps.contains("story-only-dep"), "{sb_prod_deps}");
    assert!(!sb_prod_deps.contains("prod-dep"), "{sb_prod_deps}");

    // Next.js + Storybook: pages/index.tsx stays a production entry; next.config.ts and
    // pages/index.stories.tsx do not.
    let next_manifest = [
        ("dependencies", "next"),
        ("devDependencies", "@storybook/react"),
    ];
    let next_prod = files(json!({ "production": true }))
        .with_manifest("", &next_manifest)
        .fail(&[
            "pages/index.tsx -> src/home.ts",
            "next.config.ts -> src/config-helper.ts",
            "pages/index.stories.tsx -> src/story-helper.ts",
        ]);
    assert!(next_prod.contains("src/config-helper.ts"), "{next_prod}");
    assert!(next_prod.contains("src/story-helper.ts"), "{next_prod}");
    assert!(!next_prod.contains("src/home.ts"), "{next_prod}");
    assert!(!next_prod.contains("pages/index.tsx"), "{next_prod}");
    assert!(!next_prod.contains("next.config.ts"), "{next_prod}");
    assert!(
        !next_prod.contains("pages/index.stories.tsx"),
        "{next_prod}"
    );

    // Docusaurus + Storybook: docs/intro.mdx stays a production entry in `--production`, while
    // `*.stories.mdx` and `docusaurus.config.ts` are dev entries.
    let docs_manifest = [
        ("dependencies", "@docusaurus/core"),
        ("devDependencies", "@storybook/react"),
    ];
    let docs_prod = files(json!({ "production": true }))
        .with_manifest("", &docs_manifest)
        .fail(&[
            "docs/intro.mdx -> src/DocCard.tsx",
            "src/Button.stories.mdx -> src/StoryOnly.tsx",
            "docusaurus.config.ts -> src/ConfigOnly.ts",
        ]);
    assert!(!docs_prod.contains("src/DocCard.tsx"), "{docs_prod}");
    assert!(docs_prod.contains("src/StoryOnly.tsx"), "{docs_prod}");
    assert!(docs_prod.contains("src/ConfigOnly.ts"), "{docs_prod}");
    assert!(!docs_prod.contains("Button.stories.mdx"), "{docs_prod}");

    // Vocs: docs/pages/** is a production entry, vocs.config.* is a dev entry.
    let vocs_manifest = [("dependencies", "vocs")];
    let vocs_prod = files(json!({ "production": true }))
        .with_manifest("", &vocs_manifest)
        .fail(&[
            "docs/pages/index.mdx -> src/PageComp.tsx",
            "vocs.config.ts -> src/VocsHelper.ts",
        ]);
    assert!(!vocs_prod.contains("src/PageComp.tsx"), "{vocs_prod}");
    assert!(vocs_prod.contains("src/VocsHelper.ts"), "{vocs_prod}");
    assert!(!vocs_prod.contains("vocs.config.ts"), "{vocs_prod}");
}

#[test]
fn unused_packages_respects_script_bins_preloads_peers_types_and_hoisting() {
    let sections = json!({ "sections": ["dependencies", "devDependencies"] });

    // Script binaries mark packages (plus their peers and @types/*); installed package with no
    // `bin` does not match by name, whereas an uninstalled unscoped package falls back to its name.
    let fail = deps(sections.clone())
        .with_manifest(
            "",
            &[
                ("devDependencies", "typescript>tslib"),
                ("devDependencies", "tslib"),
                ("devDependencies", "dotenv"),
                ("devDependencies", "@types/dotenv"),
                ("devDependencies", "no-bin-pkg"),
                ("devDependencies", "uninstalled-cli"),
                ("devDependencies", "really-unused"),
            ],
        )
        .with_bins("", "typescript", &["tsc", "tsserver"])
        .with_bins("", "no-bin-pkg", &[])
        .with_scripts(
            "",
            &[
                ("build", "tsc --noEmit && uninstalled-cli run"),
                ("dev", "node -r dotenv/config src/index.ts && no-bin-pkg"),
            ],
        )
        .fail(&["src/index.ts"]);
    assert!(
        fail.contains("`no-bin-pkg` is in `devDependencies` but nothing uses it"),
        "{fail}"
    );
    assert!(
        fail.contains("`really-unused` is in `devDependencies` but nothing uses it"),
        "{fail}"
    );
    assert!(!fail.contains("typescript"), "{fail}");
    assert!(!fail.contains("tslib"), "{fail}");
    assert!(!fail.contains("dotenv"), "{fail}");
    assert!(!fail.contains("uninstalled-cli"), "{fail}");

    // Monorepo ancestor hoisting: workspace script marks hoisted root dep, while a dep declared
    // directly in the workspace only marks the workspace's own manifest.
    let mono_fail = deps(sections)
        .with_manifest(
            "",
            &[
                ("devDependencies", "typescript"),
                ("devDependencies", "vitest"),
            ],
        )
        .with_bins("", "typescript", &["tsc"])
        .with_bins("", "vitest", &["vitest"])
        .with_manifest("packages/a", &[("devDependencies", "vitest")])
        .with_bins("packages/a", "vitest", &["vitest"])
        .with_scripts("packages/a", &[("check", "tsc --noEmit && vitest run")])
        .fail(&["src/root.ts", "packages/a/src/a.ts"]);
    // `typescript` in root is used by `packages/a`'s script; `vitest` in root is NOT used because
    // `packages/a` declares its own `vitest`.
    assert!(
        mono_fail.contains("package.json:3:5: `vitest`"),
        "{mono_fail}"
    );
    assert!(!mono_fail.contains("typescript"), "{mono_fail}");
    assert!(
        !mono_fail.contains("packages/a/package.json"),
        "{mono_fail}"
    );
}

#[test]
fn unused_packages_respects_tool_config_packages_and_conventions_filter() {
    let base = |opts: Value| {
        deps(opts)
            .with_manifest(
                "",
                &[
                    ("devDependencies", "jest-environment-jsdom"),
                    ("devDependencies", "@babel/preset-env"),
                ],
            )
            .with_tool_config("", "jest", &[], &["jest-environment-jsdom"])
            .with_tool_config("", "babel", &[], &["@babel/preset-env"])
    };

    // Default conventions: true -> both packages count as used.
    base(json!({ "sections": ["devDependencies"] })).pass(&["src/index.ts"]);

    // conventions: ["jest"] -> only jest-environment-jsdom counts as used.
    let only_jest = base(json!({
        "sections": ["devDependencies"],
        "conventions": ["jest"]
    }))
    .fail(&["src/index.ts"]);
    assert!(only_jest.contains("@babel/preset-env"), "{only_jest}");
    assert!(!only_jest.contains("jest-environment-jsdom"), "{only_jest}");

    // conventions: false -> neither counts as used.
    let off = base(json!({
        "sections": ["devDependencies"],
        "conventions": false
    }))
    .fail(&["src/index.ts"]);
    assert!(off.contains("jest-environment-jsdom"), "{off}");
    assert!(off.contains("@babel/preset-env"), "{off}");
}

#[test]
fn tool_config_entries_feed_unused_modules_and_unused_exports() {
    let setup = |tester: Tester| {
        tester
            .with_manifest("", &[("devDependencies", "jest")])
            .with_tool_config(
                "",
                "jest",
                &[
                    "src/exact.ts",
                    "src/setupTests",
                    "src/setupDir",
                    "e2e/**/*.e2e.ts",
                ],
                &[],
            )
    };

    let graph_lines = [
        "src/index.ts",
        "src/exact.ts -> src/from-exact.ts",
        "src/setupTests.ts -> src/from-extless.ts",
        "src/setupDir/index.ts -> src/from-dir.ts",
        "e2e/login.e2e.ts -> src/from-glob.ts",
        "src/dead.ts",
    ];

    // All 4 entry forms (exact, extensionless, directory index, glob) keep their reachable
    // modules alive; `src/dead.ts` is still reported.
    let mod_fail = setup(files(Value::Null)).fail(&graph_lines);
    assert!(mod_fail.contains("src/dead.ts"), "{mod_fail}");
    for alive in [
        "src/exact.ts",
        "src/from-exact.ts",
        "src/setupTests.ts",
        "src/from-extless.ts",
        "src/setupDir/index.ts",
        "src/from-dir.ts",
        "e2e/login.e2e.ts",
        "src/from-glob.ts",
    ] {
        assert!(
            !mod_fail.contains(alive),
            "should be alive: {alive}\n{mod_fail}"
        );
    }

    // With `conventions: false`, tool config entries are ignored.
    let mod_off = setup(files(json!({ "conventions": false }))).fail(&graph_lines);
    assert!(mod_off.contains("src/exact.ts"), "{mod_off}");
    assert!(mod_off.contains("src/setupTests.ts"), "{mod_off}");

    // `unused-exports`: exports on tool-config entry points are public API (even when imported).
    let exp_lines = [
        "src/index.ts -> src/exact.ts [names=used]",
        "src/exact.ts [exports=used,publicApi]",
    ];
    setup(exports(Value::Null)).pass(&exp_lines);
    let exp_off = setup(exports(json!({ "conventions": false }))).fail(&exp_lines);
    assert!(exp_off.contains("publicApi"), "{exp_off}");
}

#[test]
fn tool_config_entries_and_packages_respect_production_mode() {
    // Vite entries are production entries; Jest/Storybook/etc. entries are dev entries skipped
    // in `--production`.
    let graph_lines = [
        "src/app.ts -> src/prod-helper.ts",
        "src/setupTests.ts -> src/test-only-helper.ts",
        "src/Button.stories.tsx -> src/story-only-helper.ts",
    ];
    let with_configs = |tester: Tester| {
        tester
            .with_manifest("", &[("dependencies", "allure-playwright")])
            .with_tool_config("", "vite", &["src/app.ts"], &[])
            .with_tool_config("", "jest", &["src/setupTests.ts"], &[])
            .with_tool_config("", "storybook", &["src/**/*.stories.tsx"], &[])
            .with_tool_config("", "playwright", &[], &["allure-playwright"])
    };

    // Normal mode: everything is reachable from vite + jest + storybook entries.
    with_configs(files(Value::Null)).pass(&graph_lines);

    // Production mode: vite entry + prod-helper stay alive; test-only-helper and
    // story-only-helper are reported as unused modules (while dev entries themselves are skipped).
    let prod_mod = with_configs(files(json!({ "production": true }))).fail(&graph_lines);
    assert!(prod_mod.contains("src/test-only-helper.ts"), "{prod_mod}");
    assert!(prod_mod.contains("src/story-only-helper.ts"), "{prod_mod}");
    assert!(!prod_mod.contains("src/app.ts"), "{prod_mod}");
    assert!(!prod_mod.contains("src/prod-helper.ts"), "{prod_mod}");
    assert!(!prod_mod.contains("src/setupTests.ts"), "{prod_mod}");
    assert!(!prod_mod.contains("src/Button.stories.tsx"), "{prod_mod}");

    // Production mode in unused-packages: a dev-tool config package listed in `dependencies` is
    // reported as unused in production.
    let prod_pkg = with_configs(deps(json!({ "production": true }))).fail(&["src/app.ts"]);
    assert!(prod_pkg.contains("allure-playwright"), "{prod_pkg}");
}

#[test]
fn members_option_can_configure_enum_and_namespace_independently() {
    let lines = [
        "main.ts -> lib.ts [names=E.A,Ns.f]",
        "main.ts [exports=run]",
        "lib.ts [exports=E{A+B},Ns:ns{f+g}]",
    ];

    // Default (`members: true`): reports both enum and namespace unused members.
    let all = exports(json!({ "members": true })).fail(&lines);
    assert!(all.contains("unused member `E.B`"), "{all}");
    assert!(all.contains("unused member `Ns.g`"), "{all}");

    // `members: false`: skips both.
    exports(json!({ "members": false })).pass(&lines);

    // `members: { enum: false }`: skips enum members, reports namespace members.
    let no_enum = exports(json!({ "members": { "enum": false } })).fail(&lines);
    assert!(!no_enum.contains("E.B"), "{no_enum}");
    assert!(no_enum.contains("unused member `Ns.g`"), "{no_enum}");

    // `members: { namespace: false }`: reports enum members, skips namespace members.
    let no_ns = exports(json!({ "members": { "namespace": false } })).fail(&lines);
    assert!(no_ns.contains("unused member `E.B`"), "{no_ns}");
    assert!(!no_ns.contains("Ns.g"), "{no_ns}");

    // `members: { enum: false, namespace: false }`: skips both.
    exports(json!({ "members": { "enum": false, "namespace": false } })).pass(&lines);

    // Unknown key in `members` object fails with a clear `unknown field` error.
    let cfg: oxcruise_config::OxcruiseConfig = serde_json::from_value(json!({
        "rules": { "unused-exports": { "level": "error", "members": { "enums": false } } }
    }))
    .unwrap();
    let err = oxcruise_rules::Engine::new(&cfg, None).err().unwrap();
    assert!(
        err.iter().any(|e| e.contains("unknown field `enums`")),
        "{err:?}"
    );
}

#[test]
fn duplicates_option_controls_duplicate_export_reporting() {
    // Default + named pair + second named alias (`Foo` duplicates `default`, `Bar` duplicates `Foo`).
    let lines = [
        "main.ts -> lib.ts [names=default,Foo,Bar,a,b]",
        "main.ts [exports=run]",
        "lib.ts [exports=default,Foo@default,Bar@Foo,a,b@a]",
    ];

    // `"all"` (default): reports `default`/`Foo`, `Foo`/`Bar`, and `a`/`b`.
    let all = exports(Value::Null).fail(&lines);
    assert!(
        all.contains("`default` and `Foo` export the same binding"),
        "{all}"
    );
    assert!(
        all.contains("`Foo` and `Bar` export the same binding"),
        "{all}"
    );
    assert!(all.contains("`a` and `b` export the same binding"), "{all}");

    // `"aliases"`: skips `default`+`Foo`, reports `Foo`+`Bar` and `a`+`b`.
    let aliases = exports(json!({ "duplicates": "aliases" })).fail(&lines);
    assert!(!aliases.contains("`default` and `Foo`"), "{aliases}");
    assert!(
        aliases.contains("`Foo` and `Bar` export the same binding"),
        "{aliases}"
    );
    assert!(
        aliases.contains("`a` and `b` export the same binding"),
        "{aliases}"
    );

    // `"aliases"` passes when the only duplicate is `default` + one named export (in either order).
    exports(json!({ "duplicates": "aliases" })).pass(&[
        "main.ts -> lib.ts [names=default,Foo]",
        "main.ts [exports=run]",
        "lib.ts [exports=default,Foo@default]",
    ]);
    exports(json!({ "duplicates": "aliases" })).pass(&[
        "main.ts -> lib.ts [names=default,Foo]",
        "main.ts [exports=run]",
        "lib.ts [exports=Foo,default@Foo]",
    ]);

    // `"off"`: reports no duplicate exports.
    exports(json!({ "duplicates": "off" })).pass(&lines);

    // Invalid `duplicates` values are rejected cleanly.
    for bad in [json!(false), json!("nope")] {
        let cfg: oxcruise_config::OxcruiseConfig = serde_json::from_value(json!({
            "rules": { "unused-exports": { "level": "error", "duplicates": bad } }
        }))
        .unwrap();
        assert!(oxcruise_rules::Engine::new(&cfg, None).is_err());
    }
}

#[test]
fn apply_cli_overrides_handles_levels_options_production_and_errors() {
    use oxcruise_config::{Level, OxcruiseConfig};
    use oxcruise_rules::{Engine, RuleOverride};

    let make_engine = |cfg_json: Value| {
        let cfg: OxcruiseConfig = serde_json::from_value(cfg_json).unwrap();
        Engine::new(&cfg, None).unwrap()
    };

    let graph = Tester::config(json!({})).graph(&[
        "src/app.ts -> src/lib.ts [names=used]",
        "src/app.ts [exports=run]",
        "src/lib.test.ts -> src/lib.ts [names=testOnly]",
        "src/lib.test.ts [exports=helper]",
        "src/lib.ts [exports=used,testOnly,T:type]",
        "src/ignored.ts -> src/lib.ts [names=used]",
        "src/ignored.ts [exports=deadIgnored]",
    ]);

    // 1. Option override patches base and config overrides while preserving override `level: "off"`.
    let mut engine = make_engine(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": { "level": "error", "includeEntryExports": true } },
        "overrides": [
            { "files": ["src/ignored.ts"], "rules": { "unused-exports": "off" } }
        ]
    }));
    engine
        .apply_cli_overrides(
            false,
            &[RuleOverride::Option {
                rule: "unused-exports".into(),
                key: "types".into(),
                value: json!(false),
            }],
        )
        .unwrap();
    let res = engine.run(&graph, std::path::Path::new("/"), &[], &[], None, true);
    let msgs: Vec<&str> = res.violations.iter().map(|v| v.message.as_str()).collect();
    assert!(!msgs.iter().any(|m| m.contains("`T`")), "{msgs:?}");
    assert!(!msgs.iter().any(|m| m.contains("deadIgnored")), "{msgs:?}");

    // 2. Order independence: [Option, Level] behaves identically to [Level, Option].
    let base_cfg = json!({
        "categories": { "correctness": "off", "suspicious": "off" }
    });
    let ov_level = RuleOverride::Level {
        rule: "unused-exports".into(),
        level: Level::Error,
    };
    let ov_opt = RuleOverride::Option {
        rule: "unused-exports".into(),
        key: "types".into(),
        value: json!(false),
    };
    let mut e1 = make_engine(base_cfg.clone());
    e1.apply_cli_overrides(false, &[ov_level.clone(), ov_opt.clone()])
        .unwrap();
    let mut e2 = make_engine(base_cfg.clone());
    e2.apply_cli_overrides(false, &[ov_opt, ov_level]).unwrap();
    let r1 = e1.run(&graph, std::path::Path::new("/"), &[], &[], None, true);
    let r2 = e2.run(&graph, std::path::Path::new("/"), &[], &[], None, true);
    assert_eq!(r1.violations, r2.violations);

    // 3. `--production` + `--rule unused-exports=error` sets `production: true` on `unused-exports`.
    let mut e_prod = make_engine(base_cfg.clone());
    e_prod
        .apply_cli_overrides(
            true,
            &[RuleOverride::Level {
                rule: "unused-exports".into(),
                level: Level::Error,
            }],
        )
        .unwrap();
    let r_prod = e_prod.run(&graph, std::path::Path::new("/"), &[], &[], None, true);
    assert!(
        r_prod
            .violations
            .iter()
            .any(|v| v.message.contains("testOnly")),
        "{:?}",
        r_prod.violations
    );

    // 4. `--production` + `--rule unused-exports:production=false` keeps `production: false`.
    let mut e_no_prod = make_engine(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": "error" }
    }));
    e_no_prod
        .apply_cli_overrides(
            true,
            &[RuleOverride::Option {
                rule: "unused-exports".into(),
                key: "production".into(),
                value: json!(false),
            }],
        )
        .unwrap();
    let r_no_prod = e_no_prod.run(&graph, std::path::Path::new("/"), &[], &[], None, true);
    assert!(
        !r_no_prod
            .violations
            .iter()
            .any(|v| v.message.contains("testOnly")),
        "{:?}",
        r_no_prod.violations
    );

    // 5. All errors collected and returned together (unknown rule, unknown option on active and
    //    inactive rules, wrong type, and forbid rule option).
    let mut e_err = make_engine(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": "error" },
        "forbid": [{ "name": "no-foo", "to": { "path": "foo" } }]
    }));
    let errs = e_err
        .apply_cli_overrides(
            false,
            &[
                RuleOverride::Level {
                    rule: "no-such-rule".into(),
                    level: Level::Error,
                },
                RuleOverride::Option {
                    rule: "unused-exports".into(),
                    key: "types".into(),
                    value: json!("not-a-bool"),
                },
                RuleOverride::Option {
                    rule: "unused-modules".into(),
                    key: "bogus".into(),
                    value: json!(true),
                },
                RuleOverride::Option {
                    rule: "no-foo".into(),
                    key: "anything".into(),
                    value: json!(true),
                },
            ],
        )
        .unwrap_err();
    assert_eq!(errs.len(), 4, "{errs:?}");
    assert!(errs.iter().any(|e| e.contains("no-such-rule")), "{errs:?}");
    assert!(
        errs.iter().any(|e| e.contains("unused-exports")),
        "{errs:?}"
    );
    assert!(errs.iter().any(|e| e.contains("bogus")), "{errs:?}");
    assert!(
        errs.iter()
            .any(|e| e.contains("forbid rule `no-foo` does not take options")),
        "{errs:?}"
    );

    // 6. Interdependent options on an inactive rule are validated together, and a bad CLI option on
    //    a rule with config overrides is reported once rather than once per override.
    let mut e_inactive = make_engine(base_cfg);
    e_inactive
        .apply_cli_overrides(
            false,
            &[
                RuleOverride::Option {
                    rule: "layers".into(),
                    key: "allow".into(),
                    value: json!({ "a": ["b"] }),
                },
                RuleOverride::Option {
                    rule: "layers".into(),
                    key: "layers".into(),
                    value: json!({ "a": ["src/a/**"], "b": ["src/b/**"] }),
                },
            ],
        )
        .unwrap();

    let mut e_dedup = make_engine(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": "error" },
        "overrides": [
            { "files": ["src/a.ts"], "rules": { "unused-exports": "off" } },
            { "files": ["src/b.ts"], "rules": { "unused-exports": { "types": true } } }
        ]
    }));
    let dedup_errs = e_dedup
        .apply_cli_overrides(
            false,
            &[RuleOverride::Option {
                rule: "unused-exports".into(),
                key: "types".into(),
                value: json!("not-a-bool"),
            }],
        )
        .unwrap_err();
    assert_eq!(dedup_errs.len(), 1, "{dedup_errs:?}");
    assert!(!dedup_errs[0].starts_with("overrides["), "{dedup_errs:?}");
}

#[test]
fn unused_exports_ignores_unreachable_consumers_and_modules() {
    let lines = [
        "src/index.ts -> src/lib.ts [names=live]",
        "src/index.ts [exports=main]",
        "src/lib.ts [exports=live,onlyUsedByDead]",
        "src/dead.ts -> src/lib.ts [names=onlyUsedByDead]",
        "src/dead.ts [exports=deadExport]",
    ];
    let fail = exports(json!({})).with_manifest("", &[]).fail(&lines);
    assert!(fail.contains("onlyUsedByDead"), "{fail}");
    assert!(!fail.contains("live"), "{fail}");
    // Unreachable module's own exports are skipped (unused-modules's job).
    assert!(!fail.contains("deadExport"), "{fail}");
}

#[test]
fn wxt_convention_marks_entrypoints_and_config() {
    let wxt_manifest = [
        ("devDependencies", "wxt"),
        ("dependencies", "@wxt-dev/auto-icons"),
    ];
    files(json!({ "production": true }))
        .with_manifest("", &wxt_manifest)
        .pass(&[
            "entrypoints/popup/main.ts -> src/shared.ts",
            "src/entrypoints/background.ts -> src/shared.ts",
            "wxt.config.ts",
        ]);
    deps(json!({}))
        .with_manifest("", &wxt_manifest)
        .pass(&["entrypoints/popup/main.ts", "wxt.config.ts -> wxt [npm]"]);
}

#[test]
fn type_only_dependencies_seeds_peer_closure_from_convention_used_packages() {
    // `@storybook/react` is exempted by the active `storybook` convention and declares `react` as
    // a peer dependency, so `react` is kept alive at runtime even when source code only imports it
    // via `import type`.
    Tester::rule("type-only-dependencies", json!({}))
        .with_manifest(
            "",
            &[
                ("dependencies", "react"),
                ("devDependencies", "storybook"),
                ("devDependencies", "@storybook/react"),
            ],
        )
        .with_peers("", "@storybook/react", &["react"])
        .pass(&["src/index.ts -> react [npm type-only]"]);

    // With conventions disabled, `@storybook/react` does not seed runtime usage and `react` is reported.
    let fail = Tester::rule("type-only-dependencies", json!({ "conventions": false }))
        .with_manifest(
            "",
            &[
                ("dependencies", "react"),
                ("devDependencies", "storybook"),
                ("devDependencies", "@storybook/react"),
            ],
        )
        .with_peers("", "@storybook/react", &["react"])
        .fail(&["src/index.ts -> react [npm type-only]"]);
    assert!(fail.contains("`react`"), "{fail}");
}

#[test]
fn unused_exports_sveltekit_restricts_route_exports_to_plus_files() {
    let fail = exports(json!({ "includeEntryExports": true }))
        .with_manifest("", &[("devDependencies", "@sveltejs/kit")])
        .fail(&[
            "src/routes/+page.ts [exports=load]",
            "src/routes/helpers.ts [exports=load]",
            "src/hooks.server.ts [exports=handle]",
            "src/params/integer.ts [exports=match]",
        ]);
    // `+page.ts`, `hooks.server.ts`, and `params/integer.ts` have framework-consumed exports.
    assert!(!fail.contains("+page.ts"), "{fail}");
    assert!(!fail.contains("hooks.server.ts"), "{fail}");
    assert!(!fail.contains("params/integer.ts"), "{fail}");
    // Colocated helper under `src/routes/` without `+` prefix is NOT a SvelteKit route file.
    assert!(fail.contains("src/routes/helpers.ts"), "{fail}");
    assert!(fail.contains("`load`"), "{fail}");
}

#[test]
fn production_fix_protects_exports_imported_by_tests() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_rules::Engine;

    let mut graph = Tester::config(json!({})).graph(&[
        "src/index.ts -> src/lib.ts [names=prodUsed]",
        "src/index.ts [exports=main]",
        "src/lib.test.ts -> src/lib.ts [names=testOnly]",
        "src/lib.ts [exports=prodUsed,testOnly,trulyDead]",
    ]);
    // Attach safe fix ranges to every export on `src/lib.ts` as extraction would.
    let lib_id = graph.find("src/lib.ts").unwrap();
    let mut modules = graph.modules().to_vec();
    for (idx, exp) in modules[lib_id.idx()].exports.iter_mut().enumerate() {
        let start = (idx as u32) * 10;
        exp.fix = Some((start, start + 7));
    }
    let edges = graph.edges().to_vec();
    graph = oxcruise_core::Graph::build(modules, edges);

    let cfg: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": { "level": "error", "production": true } }
    }))
    .unwrap();
    let engine = Engine::new(&cfg, None).unwrap();
    let res = engine.run(&graph, std::path::Path::new("/"), &[], &[], None, true);

    let test_only = res
        .violations
        .iter()
        .find(|v| v.message.contains("`testOnly`"))
        .expect("testOnly should still be reported under --production");
    assert!(
        test_only.fix.is_none(),
        "testOnly must NOT receive a fix under --production --fix"
    );

    let truly_dead = res
        .violations
        .iter()
        .find(|v| v.message.contains("`trulyDead`"))
        .expect("trulyDead should be reported under --production");
    assert!(
        truly_dead.fix.is_some(),
        "trulyDead should still receive a safe fix under --production --fix"
    );
}

#[test]
fn next_nitro_and_prisma_conventions_cover_entries_and_packages() {
    // Next.js credits `client-only` and `server-only`.
    deps(json!({}))
        .with_manifest(
            "",
            &[
                ("dependencies", "next"),
                ("dependencies", "client-only"),
                ("dependencies", "server-only"),
            ],
        )
        .pass(&["app/page.tsx -> next [npm]"]);

    // Nitro 3 supports root `server.ts`, `server/{routes,api,...,modules,...}/**`, and credits `rolldown`.
    let nitro_manifest = [("dependencies", "nitro"), ("devDependencies", "rolldown")];
    files(json!({ "production": true }))
        .with_manifest("", &nitro_manifest)
        .pass(&[
            "server.ts -> src/shared.ts",
            "server/routes/health.ts -> src/shared.ts",
            "server/modules/register.ts",
            "server/utils/db.ts",
        ]);
    let nitro_dead = files(json!({ "production": true }))
        .with_manifest("", &nitro_manifest)
        .fail(&["server.ts", "server/unused-helper.ts"]);
    assert!(
        nitro_dead.contains("server/unused-helper.ts"),
        "{nitro_dead}"
    );
    deps(json!({ "sections": ["dependencies", "devDependencies"] }))
        .with_manifest("", &nitro_manifest)
        .pass(&["server.ts -> nitro [npm]"]);

    // Prisma credits `@prisma/client` when `prisma` is active.
    deps(json!({}))
        .with_manifest(
            "",
            &[
                ("devDependencies", "prisma"),
                ("dependencies", "@prisma/client"),
            ],
        )
        .pass(&["src/index.ts"]);
}

#[test]
fn unused_exports_production_fix_protects_test_imports_without_test_runner_convention() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_rules::Engine;

    // Plain project with NO vitest/jest in package.json: `src/util.test.ts` is matched only by
    // the default test heuristic (and similarly for custom `test` globs). Under `--production --fix`,
    // `testOnly` must still be reported without attaching a removal fix.
    let mut graph = Tester::config(json!({})).graph(&[
        "src/index.ts -> src/util.ts [names=prodFn]",
        "src/util.test.ts -> src/util.ts [names=testOnly]",
        "__specs__/extra.ts -> src/util.ts [names=customTestOnly]",
        "src/util.ts [exports=prodFn,testOnly,customTestOnly,trulyDead]",
    ]);
    let util_id = graph.find("src/util.ts").unwrap();
    let mut modules = graph.modules().to_vec();
    for (i, exp) in modules[util_id.idx()].exports.iter_mut().enumerate() {
        let start = (i * 20) as u32;
        exp.fix = Some((start, start + 7));
    }
    let edges = graph.edges().to_vec();
    graph = oxcruise_core::Graph::build(modules, edges);

    let manifests = vec![oxcruise_core::DeclaredManifest {
        rel_path: "package.json".to_string(),
        rel_dir: String::new(),
        name: Some("app".to_string()),
        deps: vec![],
        declared: vec![],
        entry_files: vec!["src/index.ts".to_string()],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    }];

    // Case 1: plain `--production` (default test heuristic only, no vitest/jest).
    let cfg_plain: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": { "level": "error", "production": true } }
    }))
    .unwrap();
    let res_plain = Engine::new(&cfg_plain, None).unwrap().run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &manifests,
        None,
        true,
    );
    let test_only = res_plain
        .violations
        .iter()
        .find(|v| v.message.contains("`testOnly`"))
        .expect("testOnly reported under --production");
    assert!(
        test_only.fix.is_none(),
        "default-heuristic test import must block --fix"
    );
    let truly_dead = res_plain
        .violations
        .iter()
        .find(|v| v.message.contains("`trulyDead`"))
        .expect("trulyDead reported");
    assert!(truly_dead.fix.is_some());

    // Case 2: configured `test` glob (`__specs__/**`).
    let cfg_custom: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": {
            "unused-exports": {
                "level": "error",
                "production": true,
                "test": ["__specs__/**"]
            }
        }
    }))
    .unwrap();
    let res_custom = Engine::new(&cfg_custom, None).unwrap().run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &manifests,
        None,
        true,
    );
    let custom_only = res_custom
        .violations
        .iter()
        .find(|v| v.message.contains("`customTestOnly`"))
        .expect("customTestOnly reported under --production");
    assert!(
        custom_only.fix.is_none(),
        "configured `test` glob import must block --fix"
    );
}

#[test]
fn wrangler_main_modules_are_production_entries() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_rules::Engine;

    let mut graph = Tester::config(json!({})).graph(&["src/worker.ts -> hono [npm]"]);
    let mut modules = graph.modules().to_vec();
    for m in &mut modules {
        if m.kind == oxcruise_core::ModuleKind::Local {
            m.manifest = Some(0);
        }
    }
    let edges = graph.edges().to_vec();
    graph = oxcruise_core::Graph::build(modules, edges);

    let manifests = vec![oxcruise_core::DeclaredManifest {
        rel_path: "package.json".to_string(),
        rel_dir: String::new(),
        name: Some("worker".to_string()),
        deps: vec![oxcruise_core::DeclaredDep {
            name: "hono".to_string(),
            section: oxcruise_core::DepSection::Dependencies,
            range: (0, 0),
            loc: oxcruise_core::Loc::default(),
            bins: vec![],
            peers: vec![],
            installed: true,
        }],
        declared: vec!["hono".to_string()],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![oxcruise_core::ToolConfigFact {
            convention: "wrangler".to_string(),
            entries: vec!["src/worker.ts".to_string()],
            packages: vec![],
            bins: vec![],
        }],
    }];
    let cfg: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": {
            "unused-packages": { "level": "error", "production": true },
            "unused-modules": { "level": "error", "production": true }
        }
    }))
    .unwrap();
    let res = Engine::new(&cfg, None).unwrap().run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &manifests,
        None,
        false,
    );
    assert!(
        res.violations.is_empty(),
        "wrangler main should be a production entry; got: {:?}",
        res.violations
    );
}

#[test]
fn vercel_tool_config_respects_unused_packages_conventions_false() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_core::{
        DeclaredDep, DeclaredManifest, DepSection, Graph, Loc, Module, ModuleKind,
    };
    use oxcruise_rules::Engine;

    let mut m = Module::new("src/index.ts", ModuleKind::Local);
    m.manifest = Some(0);
    let graph = Graph::build(vec![m], vec![]);
    let manifests = vec![DeclaredManifest {
        rel_path: "package.json".to_string(),
        rel_dir: String::new(),
        name: Some("app".to_string()),
        deps: vec![
            DeclaredDep {
                name: "dotenv".to_string(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: (0, 0),
                peers: vec![],
                bins: vec![],
                installed: true,
            },
            DeclaredDep {
                name: "vite".to_string(),
                section: DepSection::DevDependencies,
                loc: Loc { line: 2, col: 1 },
                range: (0, 0),
                peers: vec![],
                bins: vec!["vite".to_string()],
                installed: true,
            },
        ],
        declared: vec!["dotenv".to_string(), "vite".to_string()],
        entry_files: vec!["src/index.ts".to_string()],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![oxcruise_core::ToolConfigFact {
            convention: "vercel".to_string(),
            entries: vec![],
            packages: vec!["dotenv".to_string()],
            bins: vec!["vite".to_string()],
        }],
    }];

    // With conventions enabled (default), Vercel command packages and bins count as used.
    let cfg_on: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": {
            "unused-packages": {
                "level": "error",
                "sections": ["dependencies", "devDependencies"]
            }
        }
    }))
    .unwrap();
    let res_on = Engine::new(&cfg_on, None).unwrap().run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &manifests,
        None,
        false,
    );
    assert!(res_on.violations.is_empty(), "{:?}", res_on.violations);

    // With conventions disabled on unused-packages, Vercel command references do NOT count as used.
    let cfg_off: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": {
            "unused-packages": {
                "level": "error",
                "conventions": false,
                "sections": ["dependencies", "devDependencies"]
            }
        }
    }))
    .unwrap();
    let res_off = Engine::new(&cfg_off, None).unwrap().run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &manifests,
        None,
        false,
    );
    let msgs: Vec<&str> = res_off
        .violations
        .iter()
        .map(|v| v.message.as_str())
        .collect();
    assert!(msgs.iter().any(|m| m.contains("dotenv")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("vite")), "{msgs:?}");
}

#[test]
fn unused_packages_credits_less_and_stylus_from_stylesheet_modules() {
    let report = deps(json!({ "sections": ["dependencies", "devDependencies"] }))
        .with_manifest(
            "",
            &[
                ("devDependencies", "less"),
                ("devDependencies", "stylus"),
                ("devDependencies", "unused-pkg"),
            ],
        )
        .fail(&["src/index.ts", "src/theme.less", "src/extra.styl"]);
    assert!(report.contains("unused-pkg"), "{report}");
    assert!(!report.contains("`less`"), "{report}");
    assert!(!report.contains("`stylus`"), "{report}");

    deps(json!({ "sections": ["dependencies", "devDependencies"] }))
        .with_manifest("", &[("devDependencies", "less")])
        .pass(&["src/index.ts", "src/theme.less"]);

    // Hoisted preprocessors declared in the root manifest are credited by child workspace stylesheets.
    let hoisted = deps(json!({ "sections": ["dependencies", "devDependencies"] }))
        .with_manifest(
            "",
            &[
                ("devDependencies", "less"),
                ("devDependencies", "stylus"),
                ("devDependencies", "unused-root"),
            ],
        )
        .with_manifest("packages/web", &[])
        .fail(&[
            "src/index.ts",
            "packages/web/src/theme.less",
            "packages/web/src/extra.stylus",
        ]);
    assert!(hoisted.contains("unused-root"), "{hoisted}");
    assert!(!hoisted.contains("`less`"), "{hoisted}");
    assert!(!hoisted.contains("`stylus`"), "{hoisted}");
}

#[test]
fn unused_packages_production_fix_withholds_test_used_dependencies_with_valid_json() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_core::{DeclaredDep, DeclaredManifest, DepSection, Loc};
    use oxcruise_rules::Engine;

    let pkg_json =
        r#"{"dependencies":{"prod-pkg":"1.0.0","test-only-pkg":"1.0.0","dead-pkg":"1.0.0"}}"#;
    let dep_range = |name: &str| {
        let needle = format!("\"{name}\":\"1.0.0\"");
        let start = pkg_json.find(&needle).unwrap() as u32;
        (start, start + needle.len() as u32)
    };
    let manifest = DeclaredManifest {
        rel_path: "package.json".into(),
        rel_dir: String::new(),
        name: Some("app".into()),
        deps: vec![
            DeclaredDep {
                name: "prod-pkg".into(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: dep_range("prod-pkg"),
                peers: vec![],
                bins: vec![],
                installed: true,
            },
            DeclaredDep {
                name: "test-only-pkg".into(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: dep_range("test-only-pkg"),
                peers: vec![],
                bins: vec![],
                installed: true,
            },
            DeclaredDep {
                name: "dead-pkg".into(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: dep_range("dead-pkg"),
                peers: vec![],
                bins: vec![],
                installed: true,
            },
        ],
        declared: vec!["dead-pkg".into(), "prod-pkg".into(), "test-only-pkg".into()],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    };

    let mut graph = Tester::config(json!({})).graph(&[
        "src/index.ts -> prod-pkg [npm]",
        "src/index.test.ts -> test-only-pkg [npm]",
    ]);
    let mut modules = graph.modules().to_vec();
    for m in &mut modules {
        if m.kind == oxcruise_core::ModuleKind::Local {
            m.manifest = Some(0);
        }
    }
    graph = oxcruise_core::Graph::build(modules, graph.edges().to_vec());

    let cfg: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-packages": { "level": "error", "production": true } }
    }))
    .unwrap();
    let engine = Engine::new(&cfg, None).unwrap();
    let res = engine.run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &[manifest],
        None,
        true,
    );

    assert!(
        !res.violations
            .iter()
            .any(|v| v.message.contains("`prod-pkg`")),
        "prod-pkg must not be reported"
    );
    let test_only = res
        .violations
        .iter()
        .find(|v| v.message.contains("`test-only-pkg`"))
        .expect("test-only-pkg should be reported under --production");
    assert!(
        test_only.fix.is_none(),
        "test-only-pkg must not be auto-removed under --production --fix"
    );

    let dead = res
        .violations
        .iter()
        .find(|v| v.message.contains("`dead-pkg`"))
        .expect("dead-pkg should be reported under --production");
    let fix = dead
        .fix
        .as_ref()
        .expect("dead-pkg should still receive a safe fix");
    let mut patched = pkg_json.to_string();
    for &(s, e, ref repl) in fix.edits.iter().rev() {
        patched.replace_range(s as usize..e as usize, repl);
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&patched).expect("patched package.json must stay valid JSON");
    assert!(parsed["dependencies"].get("prod-pkg").is_some());
    assert!(parsed["dependencies"].get("test-only-pkg").is_some());
    assert!(parsed["dependencies"].get("dead-pkg").is_none());
}

#[test]
fn unused_exports_skips_duplicate_exports_consumed_by_framework_conventions() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_core::{DeclaredDep, DeclaredManifest, DepSection, Export, ExportKind, Loc};
    use oxcruise_rules::Engine;

    let make_export = |name: &str, dup: Option<&str>| Export {
        name: name.into(),
        kind: ExportKind::Local,
        is_type: false,
        from: None,
        imported: None,
        loc: Loc { line: 1, col: 1 },
        suppressed: vec![],
        members: vec![],
        used_in_file: false,
        duplicate_of: dup.map(str::to_string),
        fix: None,
        flags: oxcruise_core::ExportFlags::empty(),
        tags: None,
    };

    let manifest = DeclaredManifest {
        rel_path: "package.json".into(),
        rel_dir: String::new(),
        name: Some("web".into()),
        deps: vec![DeclaredDep {
            name: "next".into(),
            section: DepSection::Dependencies,
            loc: Loc { line: 1, col: 1 },
            range: (0, 0),
            peers: vec![],
            bins: vec![],
            installed: true,
        }],
        declared: vec!["next".into()],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    };

    let mut graph = Tester::config(json!({})).graph(&[
        "app/api/health/route.ts -> src/util.ts [names=GET,HEAD]",
        "src/util.ts",
    ]);
    let mut modules = graph.modules().to_vec();
    for m in &mut modules {
        m.manifest = Some(0);
        if m.path == "app/api/health/route.ts" {
            m.exports = vec![
                make_export("GET", None),
                make_export("HEAD", Some("GET")),
                make_export("customAlias", Some("GET")),
            ];
        } else if m.path == "src/util.ts" {
            m.exports = vec![make_export("GET", None), make_export("HEAD", Some("GET"))];
        }
    }
    graph = oxcruise_core::Graph::build(modules, graph.edges().to_vec());

    let cfg: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": "error" }
    }))
    .unwrap();
    let engine = Engine::new(&cfg, None).unwrap();
    let res = engine.run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &[manifest],
        None,
        false,
    );

    let route_id = graph.find("app/api/health/route.ts").unwrap();
    let util_id = graph.find("src/util.ts").unwrap();
    let route_dups: Vec<&str> = res
        .violations
        .iter()
        .filter(|v| v.message.contains("export the same binding"))
        .map(|v| v.message.as_str())
        .collect();
    // On `app/api/health/route.ts`, `GET`+`HEAD` are both Next.js route exports -> skipped,
    // while `GET`+`customAlias` is NOT a framework pair -> reported.
    // On `src/util.ts` (not a route file), `GET`+`HEAD` is still reported.
    assert!(
        res.violations
            .iter()
            .any(|v| v.from == route_id && v.message.contains("`GET` and `customAlias`")),
        "non-framework duplicate alias on route file must still be reported: {route_dups:?}"
    );
    assert!(
        !res.violations
            .iter()
            .any(|v| v.from == route_id && v.message.contains("`GET` and `HEAD`")),
        "framework-consumed GET/HEAD pair on route file must be skipped: {route_dups:?}"
    );
    assert!(
        res.violations
            .iter()
            .any(|v| v.from == util_id && v.message.contains("`GET` and `HEAD`")),
        "non-route file must still report GET/HEAD duplicate export: {route_dups:?}"
    );

    // When a route star-re-exports `src/helper.ts` (`export * from "../../src/helper"`) AND
    // shadows `GET` with its own explicit `export const GET = ...`, the helper's `GET` is NOT
    // forwarded by the route, so the helper's duplicate-export violation must still be reported.
    let mut star_graph = Tester::config(json!({})).graph(&[
        "app/api/shadow/route.ts -> src/helper.ts [names=*]",
        "src/helper.ts",
    ]);
    let helper_id = star_graph.find("src/helper.ts").unwrap();
    let mut star_modules = star_graph.modules().to_vec();
    for m in &mut star_modules {
        m.manifest = Some(0);
        if m.path == "app/api/shadow/route.ts" {
            m.exports = vec![
                Export {
                    name: "*".into(),
                    kind: ExportKind::Star,
                    is_type: false,
                    from: Some(helper_id),
                    imported: None,
                    loc: Loc { line: 1, col: 1 },
                    suppressed: vec![],
                    members: vec![],
                    used_in_file: false,
                    duplicate_of: None,
                    fix: None,
                    flags: oxcruise_core::ExportFlags::empty(),
                    tags: None,
                },
                make_export("GET", None),
            ];
        } else if m.path == "src/helper.ts" {
            m.exports = vec![make_export("GET", None), make_export("HEAD", Some("GET"))];
        }
    }
    star_graph = oxcruise_core::Graph::build(star_modules, star_graph.edges().to_vec());
    let star_res = engine.run(
        &star_graph,
        std::path::Path::new("/"),
        &[],
        &[DeclaredManifest {
            rel_path: "package.json".into(),
            rel_dir: String::new(),
            name: Some("web".into()),
            deps: vec![DeclaredDep {
                name: "next".into(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: (0, 0),
                peers: vec![],
                bins: vec![],
                installed: true,
            }],
            declared: vec!["next".into()],
            entry_files: vec![],
            browser_entries: vec![],
            has_ts_runtime_entry: false,
            out_dir: None,
            root_dir: None,
            script_bins: vec![],
            script_packages: vec![],
            tool_configs: vec![],
        }],
        None,
        false,
    );
    assert!(
        star_res
            .violations
            .iter()
            .any(|v| v.from == helper_id && v.message.contains("`GET` and `HEAD`")),
        "shadowed GET must not let star re-export suppress helper's duplicate export: {:?}",
        star_res.violations
    );
}

#[test]
fn unused_packages_fix_withholds_root_dep_imported_by_workspace_tests() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_core::{DeclaredDep, DeclaredManifest, DepSection, Loc};
    use oxcruise_rules::Engine;

    let root_pkg = r#"{"dependencies":{"vitest":"2.0.0","dead-pkg":"1.0.0"}}"#;
    let dep_range = |name: &str| {
        let needle = format!("\"{name}\":\"");
        let start = root_pkg.find(&needle).unwrap();
        let end = start
            + root_pkg[start..]
                .find("\",\"")
                .map_or_else(|| root_pkg[start..].find("\"}}").unwrap() + 1, |i| i + 1);
        (start as u32, end as u32)
    };
    let root_manifest = DeclaredManifest {
        rel_path: "package.json".into(),
        rel_dir: String::new(),
        name: Some("root".into()),
        deps: vec![
            DeclaredDep {
                name: "vitest".into(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: dep_range("vitest"),
                peers: vec![],
                bins: vec![],
                installed: true,
            },
            DeclaredDep {
                name: "dead-pkg".into(),
                section: DepSection::Dependencies,
                loc: Loc { line: 1, col: 1 },
                range: dep_range("dead-pkg"),
                peers: vec![],
                bins: vec![],
                installed: true,
            },
        ],
        declared: vec!["dead-pkg".into(), "vitest".into()],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    };
    let pkg_a_manifest = DeclaredManifest {
        rel_path: "packages/a/package.json".into(),
        rel_dir: "packages/a".into(),
        name: Some("pkg-a".into()),
        deps: vec![],
        declared: vec![],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    };

    let mut graph = Tester::config(json!({})).graph(&[
        "scripts/x.ts",
        "packages/a/src/a.test.ts -> vitest [npm-no-pkg]",
    ]);
    let mut modules = graph.modules().to_vec();
    for m in &mut modules {
        if m.path == "scripts/x.ts" {
            m.manifest = Some(0);
        } else if m.path == "packages/a/src/a.test.ts" {
            m.manifest = Some(1);
        }
    }
    graph = oxcruise_core::Graph::build(modules, graph.edges().to_vec());

    for production in [false, true] {
        let cfg: OxcruiseConfig = serde_json::from_value(json!({
            "categories": { "correctness": "off", "suspicious": "off" },
            "rules": { "unused-packages": { "level": "error", "production": production } }
        }))
        .unwrap();
        let engine = Engine::new(&cfg, None).unwrap();
        let res = engine.run(
            &graph,
            std::path::Path::new("/"),
            &[],
            &[root_manifest.clone(), pkg_a_manifest.clone()],
            None,
            true,
        );

        let vitest = res
            .violations
            .iter()
            .find(|v| v.message.contains("`vitest`"))
            .expect("vitest should still be reported on root package.json");
        assert!(
            vitest.fix.is_none(),
            "production={production}: root vitest imported by workspace test must not be auto-removed"
        );

        let dead = res
            .violations
            .iter()
            .find(|v| v.message.contains("`dead-pkg`"))
            .expect("dead-pkg should be reported");
        let fix = dead
            .fix
            .as_ref()
            .expect("dead-pkg should still receive a safe fix");
        let mut patched = root_pkg.to_string();
        for &(s, e, ref repl) in fix.edits.iter().rev() {
            patched.replace_range(s as usize..e as usize, repl);
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&patched).expect("patched package.json must stay valid JSON");
        assert!(parsed["dependencies"].get("vitest").is_some());
        assert!(parsed["dependencies"].get("dead-pkg").is_none());
    }
}

#[test]
fn unused_packages_fix_protects_hoisted_types_and_hoisted_peers_in_root_manifest() {
    use oxcruise_config::OxcruiseConfig;
    use oxcruise_core::{DeclaredDep, DeclaredManifest, Loc};
    use oxcruise_rules::Engine;

    let root_pkg = r#"{
  "name": "monorepo",
  "dependencies": {
    "@types/lodash": "^4.14.0",
    "react": "^18.0.0",
    "truly-dead": "^1.0.0"
  }
}
"#;
    let pkg_a_json = r#"{
  "name": "pkg-a",
  "dependencies": {
    "lodash": "^4.17.21",
    "react-dom": "^18.0.0"
  }
}
"#;

    let root_deps = oxcruise_resolve::scan_dependency_members(root_pkg)
        .into_iter()
        .map(|(section, name, start, end)| DeclaredDep {
            name,
            section,
            loc: Loc { line: 1, col: 1 },
            range: (start as u32, end as u32),
            peers: vec![],
            bins: vec![],
            installed: true,
        })
        .collect();
    let root_manifest = DeclaredManifest {
        rel_path: "package.json".into(),
        rel_dir: String::new(),
        name: Some("monorepo".into()),
        deps: root_deps,
        declared: vec!["@types/lodash".into(), "react".into(), "truly-dead".into()],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    };

    let pkg_a_deps = oxcruise_resolve::scan_dependency_members(pkg_a_json)
        .into_iter()
        .map(|(section, name, start, end)| DeclaredDep {
            peers: if name == "react-dom" {
                vec!["react".into()]
            } else {
                vec![]
            },
            name,
            section,
            loc: Loc { line: 1, col: 1 },
            range: (start as u32, end as u32),
            bins: vec![],
            installed: true,
        })
        .collect();
    let pkg_a_manifest = DeclaredManifest {
        rel_path: "packages/a/package.json".into(),
        rel_dir: "packages/a".into(),
        name: Some("pkg-a".into()),
        deps: pkg_a_deps,
        declared: vec!["lodash".into(), "react-dom".into()],
        entry_files: vec![],
        browser_entries: vec![],
        has_ts_runtime_entry: false,
        out_dir: None,
        root_dir: None,
        script_bins: vec![],
        script_packages: vec![],
        tool_configs: vec![],
    };

    let mut graph = Tester::config(json!({})).graph(&[
        "scripts/x.ts",
        "packages/a/src/index.ts -> lodash [npm-no-pkg]",
        "packages/a/src/index.ts -> react-dom [npm-no-pkg]",
    ]);
    let mut modules = graph.modules().to_vec();
    for m in &mut modules {
        if m.path == "scripts/x.ts" {
            m.manifest = Some(0);
        } else if m.path == "packages/a/src/index.ts" {
            m.manifest = Some(1);
        }
    }
    graph = oxcruise_core::Graph::build(modules, graph.edges().to_vec());

    let cfg: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-packages": "error" }
    }))
    .unwrap();
    let engine = Engine::new(&cfg, None).unwrap();
    let res = engine.run(
        &graph,
        std::path::Path::new("/"),
        &[],
        &[root_manifest, pkg_a_manifest],
        None,
        true,
    );

    let types_v = res
        .violations
        .iter()
        .find(|v| v.message.contains("`@types/lodash`"))
        .expect("@types/lodash reported");
    assert!(
        types_v.fix.is_none(),
        "hoisted @types/lodash must not be auto-removed"
    );

    let react_v = res
        .violations
        .iter()
        .find(|v| v.message.contains("`react`"))
        .expect("react reported");
    assert!(
        react_v.fix.is_none(),
        "hoisted peer dependency react must not be auto-removed"
    );

    let dead_v = res
        .violations
        .iter()
        .find(|v| v.message.contains("`truly-dead`"))
        .expect("truly-dead reported");
    assert!(
        dead_v.fix.is_some(),
        "truly-dead must still receive a safe fix"
    );
}
