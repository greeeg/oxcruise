#![expect(clippy::unwrap_used)]

//! What a configuration makes `cruise` collect.

use oxcruise_config::OxcruiseConfig;
use oxcruise_rules::Engine;
use serde_json::{Value, json};

#[expect(clippy::needless_pass_by_value)]
fn engine(rules: Value) -> Engine {
    let config: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": rules,
    }))
    .unwrap();
    Engine::new(&config, None).unwrap()
}

#[test]
fn unused_modules_needs_manifests_but_not_symbols() {
    let e = engine(json!({ "unused-modules": "error" }));
    assert!(!e.wants_symbols());
    assert!(e.wants_manifests());
}

#[test]
fn unused_exports_needs_symbols_and_manifests() {
    let e = engine(json!({ "unused-exports": "warn" }));
    assert!(e.wants_symbols());
    assert!(e.wants_manifests());
}

#[test]
fn unused_packages_needs_manifests_only() {
    let e = engine(json!({ "unused-packages": "error" }));
    assert!(!e.wants_symbols());
    assert!(e.wants_manifests());
    let prod = engine(json!({ "unused-packages": { "level": "error", "production": true } }));
    assert!(!prod.wants_symbols());
    assert!(prod.wants_manifests());
}

#[test]
fn no_rules_need_nothing() {
    let none = engine(json!({}));
    assert!(!none.wants_symbols());
    assert!(!none.wants_manifests());
    assert!(!none.wants_peers());
    assert!(!none.wants_tool_configs());
}

#[test]
fn tool_configs_follow_conventions_option() {
    let on = engine(json!({ "unused-modules": "error" }));
    assert!(on.wants_tool_configs());
    assert!(on.wants_tool_config_entries());

    let pkgs = engine(json!({ "unused-packages": "error" }));
    assert!(pkgs.wants_tool_configs());
    assert!(!pkgs.wants_tool_config_entries());

    let pkgs_prod = engine(json!({ "unused-packages": { "level": "error", "production": true } }));
    assert!(pkgs_prod.wants_tool_configs());
    assert!(!pkgs_prod.wants_tool_config_entries());

    let pkgs_prod_off = engine(
        json!({ "unused-packages": { "level": "error", "production": true, "conventions": false } }),
    );
    assert!(!pkgs_prod_off.wants_tool_configs());

    let off = engine(json!({
        "unused-modules": { "level": "error", "conventions": false },
        "unused-packages": { "level": "error", "conventions": false },
    }));
    assert!(!off.wants_tool_configs());

    let empty = engine(json!({
        "unused-exports": { "level": "error", "conventions": [] },
    }));
    assert!(!empty.wants_tool_configs());
}

#[test]
fn forbid_override_options_are_rejected_and_rule_globs_accept_single_string() {
    let bad: OxcruiseConfig = serde_json::from_value(json!({
        "forbid": [{ "name": "no-ui", "from": "src/**", "to": "ui/**" }],
        "overrides": [{ "files": "src/**", "rules": { "no-ui": { "level": "warn", "extra": true } } }],
    }))
    .unwrap();
    let errs = Engine::new(&bad, None).err().unwrap();
    assert!(
        errs.iter()
            .any(|e| e.contains("forbid rule `no-ui` does not take options")),
        "{errs:?}"
    );

    // Single-string globs are accepted on rule-level glob list fields.
    let single: OxcruiseConfig = serde_json::from_value(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": {
            "unused-exports": {
                "entries": "src/main.ts",
                "devEntries": "scripts/*.ts",
                "ignore": "**/*.gen.ts",
                "test": "**/*.spec.ts"
            },
            "unused-modules": {
                "entries": "src/main.ts",
                "devEntries": "scripts/*.ts",
                "ignore": "**/*.gen.ts",
                "test": "**/*.spec.ts"
            },
            "unused-packages": {
                "ignore": "lodash",
                "devEntries": "scripts/*.ts",
                "test": "**/*.spec.ts"
            },
            "dev-dependencies-in-production": {
                "prod": "src/**",
                "test": "**/*.spec.ts"
            },
            "circular-dependencies": { "ignore": "**/*.gen.ts" },
            "orphan-modules": { "ignore": "**/*.gen.ts" },
            "unresolved-dependencies": { "ignore": "virtual:*" }
        }
    }))
    .unwrap();
    assert!(Engine::new(&single, None).is_ok());
}

#[test]
fn export_reporting_with_zero_line_omits_loc_instead_of_panicking() {
    use oxcruise_core::{Export, ExportKind, Graph, Loc, Module, ModuleKind};

    let mut m = Module::new("src/a.ts", ModuleKind::Local);
    m.exports.push(Export {
        name: "dead".into(),
        kind: ExportKind::Local,
        is_type: false,
        from: None,
        imported: None,
        loc: Loc { line: 0, col: 0 },
        suppressed: vec![],
        members: vec![],
        used_in_file: false,
        duplicate_of: None,
        fix: None,
        flags: oxcruise_core::ExportFlags::empty(),
        tags: None,
    });
    let g = Graph::build(vec![m], vec![]);
    let e = engine(json!({
        "unused-exports": { "level": "error", "includeEntryExports": true }
    }));
    let res = e.run(&g, std::path::Path::new("/"), &[], &[], None, true);
    assert_eq!(res.violations.len(), 1);
    assert_eq!(res.violations[0].loc, None);
}

#[test]
fn only_the_unused_rules_have_a_production_option() {
    let with: Vec<_> = oxcruise_rules::builtin_rules()
        .into_iter()
        .filter(|r| oxcruise_rules::RuleEnum::has_production_option(r.name))
        .map(|r| r.name)
        .collect();
    assert_eq!(
        with,
        [
            "type-only-dependencies",
            "unused-exports",
            "unused-modules",
            "unused-packages"
        ]
    );
    assert!(!oxcruise_rules::RuleEnum::has_production_option("nope"));
}

#[test]
fn cli_level_overrides_update_wanted_analyses() {
    use oxcruise_config::Level;
    use oxcruise_rules::RuleOverride;

    let mut e = engine(json!({
        "folder-structure": {
            "level": "off",
            "folders": [{ "path": "src", "case": "kebab-case" }]
        }
    }));
    assert!(!e.wants_symbols());
    assert!(!e.wants_file_tree());

    // Empty `folder-structure` does not request FILE_TREE.
    let empty_fs = engine(json!({ "folder-structure": "warn" }));
    assert!(!empty_fs.wants_file_tree());

    e.apply_cli_overrides(
        false,
        &[
            RuleOverride::Level {
                rule: "unused-exports".into(),
                level: Level::Error,
            },
            RuleOverride::Level {
                rule: "folder-structure".into(),
                level: Level::Warn,
            },
        ],
    )
    .unwrap();
    assert!(e.wants_symbols());
    assert!(e.wants_file_tree());

    e.apply_cli_overrides(
        false,
        &[
            RuleOverride::Level {
                rule: "unused-exports".into(),
                level: Level::Off,
            },
            RuleOverride::Level {
                rule: "folder-structure".into(),
                level: Level::Off,
            },
        ],
    )
    .unwrap();
    assert!(!e.wants_symbols());
    assert!(!e.wants_file_tree());
}

#[test]
fn custom_jsdoc_tags_include_off_slots_reactivated_by_level_only_override() {
    let from_cfg = |val: Value| {
        let config: OxcruiseConfig = serde_json::from_value(val).unwrap();
        Engine::new(&config, None).unwrap()
    };

    // 1. An `off` override with options retained by a later level-only `"error"` override.
    let e = from_cfg(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": "warn" },
        "overrides": [
            {
                "files": ["src/**"],
                "rules": { "unused-exports": { "level": "off", "ignoreTagged": ["@custom"] } }
            },
            {
                "files": ["src/api/**"],
                "rules": { "unused-exports": "error" }
            }
        ]
    }));
    assert_eq!(e.custom_jsdoc_tags(), vec!["custom"]);

    // 2. An `off` base with options retained by a later level-only `"error"` override.
    let e_base = from_cfg(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": { "level": "off", "ignoreTagged": ["@from-base"] } },
        "overrides": [
            {
                "files": ["src/**"],
                "rules": { "unused-exports": "error" }
            }
        ]
    }));
    assert_eq!(e_base.custom_jsdoc_tags(), vec!["from-base"]);

    // 3. An `off` override with no later level-only override stays excluded.
    let e_dead = from_cfg(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "rules": { "unused-exports": "warn" },
        "overrides": [
            {
                "files": ["src/**"],
                "rules": { "unused-exports": { "level": "off", "ignoreTagged": ["@dead"] } }
            }
        ]
    }));
    assert!(e_dead.custom_jsdoc_tags().is_empty());
}

#[test]
fn settings_conventions_applies_to_type_only_dependencies() {
    let from_cfg = |val: Value| {
        let config: OxcruiseConfig = serde_json::from_value(val).unwrap();
        Engine::new(&config, None).unwrap()
    };

    let disabled = from_cfg(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "settings": { "conventions": false },
        "rules": { "type-only-dependencies": "error" }
    }));
    assert!(!disabled.wants_tool_configs());

    // Explicit per-rule `conventions: true` still overrides `settings.conventions: false`.
    let overridden = from_cfg(json!({
        "categories": { "correctness": "off", "suspicious": "off" },
        "settings": { "conventions": false },
        "rules": { "type-only-dependencies": { "level": "error", "conventions": true } }
    }));
    assert!(overridden.wants_tool_configs());
}

#[test]
fn barrel_files_does_not_request_entries_or_tool_configs() {
    let e = engine(json!({ "barrel-files": "error" }));
    assert!(e.wants_symbols());
    assert!(e.wants_manifests());
    assert!(!e.wants_tool_configs());
    assert!(!e.wants_tool_config_entries());

    let no_entries = engine(json!({
        "barrel-files": { "level": "error", "ignoreEntries": false }
    }));
    assert!(no_entries.wants_symbols());
    assert!(!no_entries.wants_manifests());
}

#[test]
fn rule_fix_kind_distinguishes_safe_and_dangerous() {
    use oxcruise_core::FixKind;
    assert_eq!(
        oxcruise_rules::RuleEnum::fix_kind("unused-exports"),
        Some(FixKind::Safe)
    );
    assert_eq!(
        oxcruise_rules::RuleEnum::fix_kind("unused-packages"),
        Some(FixKind::Safe)
    );
    assert_eq!(
        oxcruise_rules::RuleEnum::fix_kind("unused-modules"),
        Some(FixKind::Dangerous)
    );
    assert_eq!(oxcruise_rules::RuleEnum::fix_kind("layers"), None);
}
