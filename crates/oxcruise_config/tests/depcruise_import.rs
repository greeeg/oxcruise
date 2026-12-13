use oxcruise_config::{ConfigLoader, JsConfigLoader, NodeSubprocessLoader, depcruise};

const SAMPLE: &str = r#"{
  "forbidden": [
    {
      "name": "no-circular",
      "severity": "warn",
      "comment": "cycles are bad",
      "from": {},
      "to": { "circular": true }
    },
    {
      "name": "no-orphans",
      "severity": "info",
      "from": { "orphan": true, "pathNot": ["(^|/)[.][^/]+[.](js|cjs|mjs|ts|json)$", "[.]d[.]ts$"] },
      "to": {}
    },
    {
      "name": "not-to-dev-dep",
      "severity": "error",
      "from": { "path": "^src", "pathNot": "[.]test[.]ts$" },
      "to": { "dependencyTypes": ["npm-dev"], "dependencyTypesNot": ["type-only"] }
    },
    {
      "name": "only-via-index",
      "severity": "error",
      "from": { "path": "^src/([^/]+)/" },
      "to": { "path": "^src/$1/", "circular": true, "viaOnly": { "pathNot": "^src/shared" } }
    },
    {
      "name": "feature-isolation",
      "severity": "error",
      "comment": "features must not import each other",
      "from": { "path": "^src/features/([^/]+)/" },
      "to": { "path": "^src/features/", "pathNot": "^src/features/$1/" }
    },
    {
      "name": "no-spec-in-src",
      "severity": "error",
      "from": { "path": "^src", "pathNot": "[.]spec[.]ts$" },
      "to": { "path": "[.]spec[.]ts$" }
    },
    {
      "name": "no-lazy-node-in-web",
      "severity": "error",
      "from": { "path": "(^|/)web/" },
      "to": { "path": "^(fs|path)$", "dynamic": true }
    },
    { "name": "no-unresolvable", "severity": "error", "from": {}, "to": { "couldNotResolve": true } },
    {
      "name": "ui-never-reaches-db",
      "severity": "error",
      "from": { "path": "^src/ui/" },
      "to": { "path": "^src/db/", "reachable": true }
    },
    { "name": "uses-license", "severity": "error", "from": {}, "to": { "license": "GPL" } },
    { "name": "lookahead", "severity": "error", "from": { "path": "^(?!src)" }, "to": {} },
    { "name": "capture-not-defined", "severity": "error", "from": { "path": "^src/" }, "to": { "path": "^lib/$1/" } },
    { "name": "folder-rule", "scope": "folder", "severity": "warn", "from": {}, "to": { "path": "x" } }
  ],
  "allowed": [{ "from": {}, "to": {} }],
  "allowedSeverity": "error",
  "required": [
    { "name": "pages-use-layout", "severity": "error", "module": { "path": "^src/pages/" }, "to": { "path": "^src/layout/" } }
  ],
  "options": {
    "doNotFollow": { "path": "node_modules|[.]generated[.]ts$", "dependencyTypes": ["npm"] },
    "exclude": { "path": ["^dist", "[.]stories[.]tsx$"] },
    "includeOnly": "^src",
    "maxDepth": 3,
    "tsConfig": { "fileName": "tsconfig.app.json" },
    "enhancedResolveOptions": {
      "conditionNames": ["import", "require", "node", "default", "source"],
      "exportsFields": ["exports"],
      "extensions": [".ts"],
      "mainFields": ["main"]
    },
    "exoticRequireStrings": ["need"],
    "detectJSDocImports": true,
    "reporterOptions": { "dot": {} },
    "webpackConfig": { "fileName": "webpack.config.js" },
    "progress": { "type": "performance-log" }
  },
  "extends": ["dependency-cruiser/configs/recommended-strict"]
}"#;

#[test]
fn maps_a_realistic_config() {
    let v: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
    let (cfg, warnings) = depcruise::import(&v);

    insta::assert_json_snapshot!("config", cfg);
    insta::assert_json_snapshot!("warnings", warnings);
}

#[test]
fn only_convertible_rules_survive() {
    let v: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
    let (cfg, _) = depcruise::import(&v);
    assert_eq!(
        cfg.forbid
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>(),
        [
            "feature-isolation",
            "no-spec-in-src",
            "no-lazy-node-in-web",
            "no-unresolvable",
            "ui-never-reaches-db",
            "lookahead",
        ]
    );
    // `recommended-strict` is the default categories with suspicious turned up
    assert_eq!(
        cfg.categories[&oxcruise_config::Category::Suspicious],
        oxcruise_config::Level::Error
    );
    assert!(cfg.extends.is_empty());
}

#[test]
fn the_recommended_presets_map_to_categories() {
    let import = |e: &str| {
        depcruise::import(&serde_json::json!({ "extends": [e] }))
            .0
            .categories
    };
    assert!(import("dependency-cruiser/configs/recommended").is_empty());
    assert_eq!(
        import("dependency-cruiser/configs/recommended-warn-only")
            [&oxcruise_config::Category::Correctness],
        oxcruise_config::Level::Warn
    );
}

#[test]
fn every_dropped_rule_is_named_in_a_warning() {
    let v: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
    let (_, warnings) = depcruise::import(&v);
    for dropped in [
        "no-circular",
        "no-orphans",
        "not-to-dev-dep",
        "only-via-index",
        "uses-license",
        "capture-not-defined",
        "folder-rule",
    ] {
        assert!(
            warnings
                .iter()
                .any(|w| w.contains(&format!("rule `{dropped}` was dropped"))),
            "no warning for {dropped}: {warnings:#?}"
        );
    }
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("`allowed`") && w.contains("layers"))
    );
    assert!(warnings.iter().any(|w| w.contains("`required`")));
}

#[test]
fn loads_dependency_cruiser_js_through_the_importer() {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join(".dependency-cruiser.cjs");
    std::fs::write(
        &p,
        "/** @type {import('dependency-cruiser').IConfiguration} */\n\
         module.exports = {\n  forbidden: [{ name: 'no-src-to-lib', severity: 'error', from: { path: '^src' }, to: { path: '^lib' } }],\n  options: { doNotFollow: { path: 'node_modules' } },\n};\n",
    )
    .unwrap();
    let loaded = ConfigLoader::new(&NodeSubprocessLoader as &dyn JsConfigLoader)
        .import_depcruise(&p)
        .unwrap();
    assert_eq!(loaded.config.forbid.len(), 1);
    assert_eq!(loaded.config.forbid[0].name, "no-src-to-lib");
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
}

#[test]
fn relative_extends_are_imported_and_layered() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("base.json"),
        r#"{ "forbidden": [{ "name": "base-rule", "severity": "error", "from": { "path": "^a" }, "to": { "path": "^b" } }] }"#,
    )
    .unwrap();
    std::fs::write(
        d.path().join(".dependency-cruiser.json"),
        r#"{ "extends": "./base.json", "forbidden": [{ "name": "own", "severity": "warn", "from": { "path": "^c" }, "to": { "path": "^d" } }] }"#,
    )
    .unwrap();
    let loaded = ConfigLoader::new(&NodeSubprocessLoader as &dyn JsConfigLoader)
        .import_depcruise(&d.path().join(".dependency-cruiser.json"))
        .unwrap();
    let names: Vec<_> = loaded
        .config
        .forbid
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, ["base-rule", "own"]);
}

#[test]
fn dependency_types_and_path_not_are_converted_without_silent_overwrites() {
    let v = serde_json::json!({
        "forbidden": [
            {
                "name": "no-type-only-from-a",
                "severity": "error",
                "from": { "path": "(^src/|^lib/)" },
                "to": { "path": "^src/(?!legacy/|shared/)", "dependencyTypes": ["type-only"] }
            },
            {
                "name": "no-runtime-npm",
                "severity": "warn",
                "from": { "path": r"\.[tj]s$" },
                "to": { "dependencyTypes": ["npm", "local"], "dependencyTypesNot": ["type-only", "local"] }
            },
            {
                "name": "finer-dep-type-dropped",
                "severity": "error",
                "from": {},
                "to": { "dependencyTypes": ["npm-dev"] }
            },
            {
                "name": "conflicting-kinds-dropped",
                "severity": "error",
                "from": {},
                "to": { "dependencyTypes": ["local"], "dependencyTypesNot": ["local"] }
            },
            {
                "name": "reachable-type-only-dropped",
                "severity": "error",
                "from": { "path": "^src/ui/" },
                "to": { "path": "^src/db/", "reachable": true, "dependencyTypes": ["type-only"] }
            }
        ],
        "options": {
            "doNotFollow": { "path": "node_modules", "pathNot": "^node_modules/@myorg/" }
        }
    });
    let (cfg, warnings) = depcruise::import(&v);
    assert_eq!(
        cfg.do_not_follow,
        ["**/*node_modules**", "!node_modules/@myorg/**"]
    );
    assert_eq!(cfg.forbid.len(), 2);
    assert_eq!(cfg.forbid[0].name, "no-type-only-from-a");
    assert_eq!(
        cfg.forbid[0].from,
        Some(oxcruise_config::FromSpec::Paths(
            oxcruise_config::OneOrMany::Many(vec!["src/**".into(), "lib/**".into()])
        ))
    );
    assert_eq!(
        cfg.forbid[0].to,
        Some(oxcruise_config::ToSpec::Cond(
            oxcruise_config::ToCondition {
                path: Some(oxcruise_config::OneOrMany::Many(vec![
                    "src/**".into(),
                    "!src/legacy/**".into(),
                    "!src/shared/**".into()
                ])),
                type_only: Some(true),
                ..Default::default()
            }
        ))
    );
    assert_eq!(cfg.forbid[1].name, "no-runtime-npm");
    assert_eq!(
        cfg.forbid[1].to,
        Some(oxcruise_config::ToSpec::Cond(
            oxcruise_config::ToCondition {
                kind: Some(oxcruise_config::OneOrMany::One(
                    oxcruise_config::Kind::Package
                )),
                type_only: Some(false),
                ..Default::default()
            }
        ))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("finer-dep-type-dropped") && w.contains("to.dependencyTypes")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("conflicting-kinds-dropped")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("reachable-type-only-dropped")),
        "{warnings:?}"
    );
}
