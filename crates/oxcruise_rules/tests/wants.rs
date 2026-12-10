//! What a configuration makes `cruise` collect.

use oxcruise_config::OxcruiseConfig;
use oxcruise_rules::Engine;
use serde_json::{Value, json};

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
fn only_the_unused_rules_have_a_production_option() {
    let with: Vec<_> = oxcruise_rules::builtin_rules()
        .into_iter()
        .filter(|r| oxcruise_rules::RuleEnum::has_production_option(r.name))
        .map(|r| r.name)
        .collect();
    assert_eq!(
        with,
        ["unused-exports", "unused-modules", "unused-packages"]
    );
    assert!(!oxcruise_rules::RuleEnum::has_production_option("nope"));
}

#[test]
fn cli_level_overrides_update_wanted_analyses() {
    use oxcruise_config::Level;
    use oxcruise_rules::RuleOverride;

    let mut e = engine(json!({}));
    assert!(!e.wants_symbols());
    assert!(!e.wants_file_tree());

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
