use oxcruise_rules::testing::Tester;
use serde_json::json;

fn t(config: serde_json::Value) -> Tester {
    Tester::config(config)
}

#[test]
fn forbid_by_path_with_glob_captures() {
    // features may not import each other
    let tester = t(json!({
        "forbid": [{
            "name": "feature-isolation", "level": "error",
            "from": "src/features/{feature}/**",
            "to": ["src/features/**", "!src/features/{feature}/**"]
        }]
    }));
    tester.pass(&[
        "src/features/a/x.ts -> src/features/a/y.ts",
        "src/features/a/x.ts -> src/shared/z.ts",
        "src/other/x.ts -> src/features/a/y.ts",
    ]);
    insta::assert_snapshot!(
        "forbid_feature_isolation",
        tester.fail(&[
            "src/features/a/x.ts -> src/features/b/y.ts",
            "src/features/a/x.ts -> src/features/a/ok.ts"
        ])
    );
}

#[test]
fn the_message_replaces_the_generic_text() {
    let tester = t(json!({
        "forbid": [{ "name": "no-bad", "message": "bad.ts is going away", "to": "bad.ts" }]
    }));
    let out = tester.fail(&["a.ts -> bad.ts"]);
    assert!(out.ends_with(": bad.ts is going away"), "{out}");
}

#[test]
fn a_list_of_only_negations_means_everything_except() {
    let tester = t(json!({
        "forbid": [{ "name": "prod-only", "from": ["!**/*.spec.ts"], "to": "lib/**" }]
    }));
    tester.pass(&["src/a.spec.ts -> lib/x.ts"]);
    tester.fail(&["src/a.ts -> lib/x.ts"]);

    // ... on the `to` side too: anything but the allowed folders
    let to = t(json!({
        "forbid": [{ "name": "only-shared", "from": "src/**", "to": ["!src/shared/**", "!lib/**"] }]
    }));
    to.pass(&["src/a.ts -> src/shared/x.ts", "src/a.ts -> lib/y.ts"]);
    to.fail(&["src/a.ts -> src/b.ts"]);
}

#[test]
fn relation_conditions() {
    let sib = t(json!({
        "forbid": [{ "name": "no-siblings", "to": { "relation": ["sibling", "same-package"] } }]
    }))
    .with_package("pkg", 0);
    // outside the package, in the same folder: neither relation holds
    sib.pass(&["a/x.ts -> a/y.ts"]);
    insta::assert_snapshot!(
        "relation_sibling",
        sib.fail(&["a/x.ts -> b/y.ts", "pkg/x.ts -> pkg/y.ts"])
    );

    // a single relation may be written without a list
    let one = t(json!({ "forbid": [{ "name": "r", "to": { "relation": "sibling" } }] }));
    one.pass(&["src/a/x.ts -> src/a/y.ts"]);
    one.fail(&["src/a/x.ts -> src/b/y.ts"]);
}

#[test]
fn kind_and_edge_conditions() {
    let tester = t(json!({
        "forbid": [
            { "name": "no-builtin-in-web", "from": "web/**", "to": { "kind": "builtin" } },
            { "name": "no-unresolved", "to": { "kind": "unresolved" } },
            { "name": "no-dynamic", "to": { "dynamic": true } },
            { "name": "no-type-only-packages", "to": { "kind": ["package"], "typeOnly": true } },
        ]
    }));
    tester.pass(&[
        "web/a.ts -> web/b.ts",
        "server/a.ts -> fs [core]",
        "a.ts -> x [npm]",
    ]);
    insta::assert_snapshot!(
        "kind_conditions",
        tester.fail(&[
            "web/a.ts -> fs [core]",
            "a.ts -> ./nope [unknown]",
            "a.ts -> b.ts [dynamic-import]",
            "a.ts -> types-pkg [npm type-only]",
        ])
    );
}

#[test]
fn kind_local_matches_project_files_only() {
    let tester = t(json!({
        "forbid": [{ "name": "no-local-from-scripts", "from": "scripts/**", "to": { "kind": "local" } }]
    }));
    tester.pass(&["scripts/a.ts -> fs [core]", "scripts/a.ts -> x [npm]"]);
    tester.fail(&["scripts/a.ts -> src/b.ts"]);
}

#[test]
fn reachable() {
    let tester = t(json!({
        "forbid": [{ "name": "ui-must-not-reach-db", "from": "src/ui/**", "to": { "path": "src/db/**", "reachable": true } }]
    }));
    tester.pass(&[
        "src/ui/a.ts -> src/domain/b.ts",
        "src/domain/b.ts -> src/other/c.ts",
        "src/db/q.ts",
    ]);
    insta::assert_snapshot!(
        "reachable",
        tester.fail(&[
            "src/ui/a.ts -> src/domain/b.ts",
            "src/domain/b.ts -> src/db/q.ts",
            "src/db/q.ts -> src/db/conn.ts"
        ])
    );

    // `kind` narrows what counts: here only packages
    let pkgs = t(json!({
        "forbid": [{ "name": "ui-no-pg", "from": "src/ui/**", "to": { "path": "pg", "kind": "package", "reachable": true } }]
    }));
    pkgs.pass(&["src/ui/a.ts -> src/db.ts"]);
    pkgs.fail(&["src/ui/a.ts -> src/db.ts", "src/db.ts -> pg [npm]"]);
}

#[test]
fn reachable_with_no_target_reachable() {
    // the targets exist, but nothing from `from` leads to them (the walk is skipped for those)
    let tester = t(json!({
        "forbid": [{ "name": "ui-must-not-reach-db", "from": "src/ui/**", "to": { "path": "src/db/**", "reachable": true } }]
    }));
    tester.pass(&[
        "src/ui/a.ts -> src/domain/b.ts",
        "src/ui/b.ts -> src/ui/a.ts",
        "src/db/q.ts -> src/ui/a.ts",
        "src/db/conn.ts -> src/db/q.ts",
    ]);
    // a cycle through the target does not make it reachable from itself by mistake
    tester.pass(&[
        "src/db/q.ts -> src/db/q.ts",
        "src/ui/a.ts -> src/domain/b.ts",
    ]);
    // only one of several `from` modules reaches the target
    let r = tester.fail(&[
        "src/ui/a.ts -> src/domain/b.ts",
        "src/ui/c.ts -> src/domain/d.ts",
        "src/domain/d.ts -> src/db/q.ts",
    ]);
    assert!(
        r.contains("src/ui/c.ts") && !r.contains("src/ui/a.ts ->"),
        "{r}"
    );
}

#[test]
fn unsupported_combinations_are_errors() {
    for (to, needle) in [
        (json!({ "via": "src/mid/**" }), "`via` and `viaNot` require"),
        (json!({ "depKinds": "bogus-kind" }), "unknown `to.depKinds`"),
    ] {
        let err = oxcruise_rules::Engine::new(
            &serde_json::from_value(json!({ "forbid": [{ "name": "r", "to": to }] })).unwrap(),
            None,
        )
        .err()
        .unwrap();
        assert!(err[0].contains("`r`") && err[0].contains(needle), "{err:?}");
    }
    // `reachable: false` is now accepted and means direct edges only.
    assert!(
        oxcruise_rules::Engine::new(
            &serde_json::from_value(
                json!({ "forbid": [{ "name": "r", "to": { "reachable": false, "path": "b.ts" } }] })
            )
            .unwrap(),
            None,
        )
        .is_ok()
    );
}

#[test]
fn a_forbid_rule_takes_its_level_from_level_only() {
    let forbid = json!([{ "name": "r", "level": "warn", "to": "bad.ts" }]);
    let out = t(json!({ "forbid": forbid })).fail(&["a.ts -> bad.ts"]);
    assert!(out.starts_with("warn r"), "{out}");

    // `rules` can adjust a forbid rule's level, but cannot pass options to it
    t(json!({ "forbid": forbid, "rules": { "r": "off" } })).pass(&["a.ts -> bad.ts"]);
    let err = oxcruise_rules::Engine::new(
        &serde_json::from_value(
            json!({ "forbid": forbid, "rules": { "r": { "level": "warn", "extra": true } } }),
        )
        .unwrap(),
        None,
    )
    .err()
    .unwrap();
    assert!(err[0].contains("does not take options"), "{err:?}");

    // a forbid rule may not reuse a built-in name
    let err = oxcruise_rules::Engine::new(
        &serde_json::from_value(json!({ "forbid": [{ "name": "circular-dependencies" }] }))
            .unwrap(),
        None,
    )
    .err()
    .unwrap();
    assert!(err[0].contains("already used"), "{err:?}");
}

#[test]
fn overrides_can_change_a_forbid_rule_per_file() {
    let tester = t(json!({
        "forbid": [{ "name": "no-bad", "to": "bad.ts" }],
        "overrides": [
            { "files": ["scripts/**"], "rules": { "no-bad": "off" } },
            { "files": ["legacy/**"], "rules": { "no-bad": "warn" } },
        ]
    }));
    tester.pass(&["scripts/a.ts -> bad.ts"]);
    let out = tester.fail(&["src/a.ts -> bad.ts", "legacy/a.ts -> bad.ts"]);
    insta::assert_snapshot!("forbid_overrides", out);
}

#[test]
fn suppression_comments() {
    let tester =
        t(json!({ "rules": { "circular-dependencies": "error", "orphan-modules": "error" } }));
    // a cycle is reported once; annotating any one of its imports accepts the whole cycle
    tester.pass(&[
        "a.ts -> b.ts [ignore=circular-dependencies]",
        "b.ts -> a.ts",
    ]);
    tester.pass(&[
        "a.ts -> b.ts",
        "b.ts -> a.ts [ignore=circular-dependencies]",
    ]);
    // ... but an independent cycle next to it is still reported
    let out = tester.fail(&[
        "a.ts -> b.ts [ignore=circular-dependencies]",
        "b.ts -> a.ts",
        "c.ts -> d.ts",
        "d.ts -> c.ts",
    ]);
    insta::assert_snapshot!("suppression_cycle", out);
    // a different rule name does not suppress it
    tester.fail(&["a.ts -> b.ts [ignore=orphan-modules]", "b.ts -> a.ts"]);
    // `*` silences every rule on that edge
    tester.pass(&["a.ts -> b.ts [ignore=*]", "b.ts -> a.ts"]);
    // file-level suppression silences the module-level orphan rule
    tester.pass(&["lonely.ts [ignore-file=orphan-modules]"]);
    tester.fail(&["lonely.ts [ignore-file=circular-dependencies]"]);
    let r = tester.run(&[
        "a.ts -> b.ts [ignore=circular-dependencies]",
        "b.ts -> a.ts",
    ]);
    assert_eq!(r.violations.len(), 0);
    assert_eq!(r.suppressed, 1, "one cycle, not one per edge");
}

#[test]
fn every_edge_of_a_cycle_is_one_violation_total() {
    let tester = t(json!({ "rules": { "circular-dependencies": "error" } }));
    let r = tester.run(&["a.ts -> b.ts", "b.ts -> c.ts", "c.ts -> a.ts"]);
    assert_eq!(r.violations.len(), 1);
    assert_eq!(r.violations[0].path.len(), 3);
    // two cycles that share a module are two violations
    let two = tester.run(&[
        "a.ts -> b.ts",
        "b.ts -> a.ts",
        "a.ts -> c.ts",
        "c.ts -> a.ts",
    ]);
    assert_eq!(two.violations.len(), 2);
}

#[test]
fn overrides_change_severity_and_options_per_file() {
    let tester = t(json!({
        "rules": { "circular-dependencies": "error" },
        "overrides": [
            { "files": ["legacy/**"], "rules": { "circular-dependencies": "warn" } },
            { "files": ["generated/**"], "rules": { "circular-dependencies": "off" } }
        ]
    }));
    let out = tester.fail(&[
        "src/a.ts -> src/b.ts",
        "src/b.ts -> src/a.ts",
        "legacy/a.ts -> legacy/b.ts",
        "legacy/b.ts -> legacy/a.ts",
        "generated/a.ts -> generated/b.ts",
        "generated/b.ts -> generated/a.ts",
    ]);
    insta::assert_snapshot!("overrides", out);

    // an override can enable a rule that is off, with its own options
    let enable = t(
        json!({ "overrides": [{ "files": ["strict/**"], "rules": { "orphan-modules": "error" } }] }),
    );
    enable.pass(&["loose/lonely.ts"]);
    enable.fail(&["strict/lonely.ts"]);
}

#[test]
fn an_object_entry_without_a_level_means_error() {
    let tester = t(json!({ "rules": { "orphan-modules": { "ignore": ["skip/**"] } } }));
    tester.pass(&["skip/lonely.ts"]);
    let out = tester.fail(&["src/lonely.ts"]);
    assert!(out.starts_with("error "), "{out}");
}

#[test]
fn an_override_without_a_level_keeps_the_level_and_changes_the_options() {
    let tester = t(json!({
        "rules": { "orphan-modules": "warn" },
        "overrides": [
            { "files": ["loose/**"], "rules": { "orphan-modules": { "ignore": ["loose/**"] } } },
            { "files": ["strict/**"], "rules": { "orphan-modules": { "level": "error" } } }
        ]
    }));
    tester.pass(&["loose/lonely.ts"]);
    let out = tester.fail(&["src/lonely.ts", "strict/lonely.ts"]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("warn ") && l.contains("src/lonely.ts")),
        "{out}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("error ") && l.contains("strict/lonely.ts")),
        "{out}"
    );

    // a rule that is off stays off for an override that sets no level
    let off = t(json!({
        "categories": { "suspicious": "off" },
        "overrides": [{ "files": ["src/**"], "rules": { "orphan-modules": { "ignore": ["x"] } } }]
    }));
    off.pass(&["src/lonely.ts"]);
}

#[test]
fn dead_rules_are_always_reported() {
    let tester = t(json!({
        "forbid": [
            { "name": "typo-path", "from": "scr/**", "to": "x.ts" },
            { "name": "never-targets", "from": "src/**", "to": "nothing/**" },
            { "name": "alive", "from": "src/**", "to": "src/b.ts" },
        ]
    }));
    let r = tester.run(&["src/a.ts -> src/b.ts"]);
    insta::assert_snapshot!("dead_rules", r.warnings.join("\n"));
}

#[test]
fn an_engine_keeps_nothing_from_one_run_to_the_next() {
    let config = || {
        json!({
            "categories": { "correctness": "off", "suspicious": "off" },
            "forbid": [{
                "name": "ui-must-not-reach-db", "from": "src/ui/**",
                "to": { "path": "src/db/**", "reachable": true }
            }]
        })
    };
    let new_engine =
        || oxcruise_rules::Engine::new(&serde_json::from_value(config()).unwrap(), None).unwrap();
    let engine = new_engine();
    let tester = t(config());
    let run = |e: &oxcruise_rules::Engine, lines: &[&str]| {
        let r = e.run(
            &tester.graph(lines),
            std::path::Path::new("/"),
            &[],
            &[],
            None,
            false,
        );
        (r.violations.len(), r.warnings)
    };

    let a = ["src/ui/a.ts -> src/mid.ts", "src/mid.ts -> src/db/x.ts"];
    // the rule has nothing to match here: `from` hits and the reachability shortcut of graph A
    // must not leak into this run
    let b = [
        "src/other/b.ts -> src/db/x.ts",
        "src/db/y.ts",
        "src/z.ts",
        "src/w.ts",
    ];
    assert_eq!(run(&engine, &a).0, 1);
    let second = run(&engine, &b);
    let fresh = run(&new_engine(), &b);
    assert_eq!(second, fresh);
    assert_eq!(second.0, 0);
    assert_eq!(second.1.len(), 1, "{:?}", second.1);
}

#[test]
fn bad_glob_names_the_rule() {
    let err = oxcruise_rules::Engine::new(
        &serde_json::from_value(json!({ "forbid": [{ "name": "broken", "from": "src/{a,/**" }] }))
            .unwrap(),
        None,
    );
    // an unterminated brace is taken literally, so the rule compiles; nothing may panic
    assert!(err.is_ok() || err.err().unwrap()[0].contains("broken"));
}

#[test]
fn output_is_sorted_errors_first() {
    let tester =
        t(json!({ "rules": { "orphan-modules": "warn", "unresolved-dependencies": "error" } }));
    let out = tester.fail(&["z.ts -> ./nope [unknown]", "a.ts"]);
    insta::assert_snapshot!("sorted", out);
}

#[test]
fn reachable_with_type_only_false_skips_type_only_edges() {
    let tester = t(json!({
        "forbid": [{
            "name": "no-runtime-db",
            "from": "src/ui/**",
            "to": { "path": "src/db/**", "reachable": true, "typeOnly": false }
        }]
    }));
    // Purely type-only bridge: allowed.
    tester.pass(&[
        "src/ui/page.ts -> src/mid.ts [type-only]",
        "src/mid.ts -> src/db/client.ts",
    ]);
    // Runtime path: reported.
    let out = tester.fail(&[
        "src/ui/page.ts -> src/mid.ts",
        "src/mid.ts -> src/db/client.ts",
    ]);
    assert!(out.contains("no-runtime-db"), "{out}");

    // reachable: true + typeOnly: true follows only type-only paths.
    let type_only_tester = t(json!({
        "forbid": [{
            "name": "type-only-db",
            "from": "src/ui/**",
            "to": { "path": "src/db/**", "reachable": true, "typeOnly": true }
        }]
    }));
    type_only_tester.pass(&[
        "src/ui/page.ts -> src/mid.ts",
        "src/mid.ts -> src/db/client.ts",
    ]);
    let out = type_only_tester.fail(&[
        "src/ui/page.ts -> src/mid.ts [type-only]",
        "src/mid.ts -> src/db/client.ts [type-only]",
    ]);
    assert!(out.contains("type-only-db"), "{out}");
}

#[test]
fn passing_forbid_rules_zero_edge_from_and_off_rules_emit_no_dead_warnings() {
    let tester = t(json!({
        "forbid": [
            // Passing rule: `from` exists (even with 0 edges) and `to.path` exists in the graph.
            { "name": "no-ui-to-db", "from": "src/ui/**", "to": "src/db/**" },
            // Off rule with typos: must not warn.
            { "name": "disabled-typo", "level": "off", "from": "nope/**", "to": "also-nope/**" }
        ]
    }));
    let r = tester.run(&["src/ui/leaf.ts", "src/db/client.ts"]);
    assert!(r.violations.is_empty(), "{:?}", r.violations);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}
