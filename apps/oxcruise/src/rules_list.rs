//! `--rules`: the built-in (and configured forbid/plugin) rules, as a table by category or as JSON.

use std::collections::BTreeMap;
use std::io::Write;

use oxcruise_config::{Category, Level, OxcruiseConfig};
use oxcruise_rules::{ExternalRules, RuleEnum, builtin_rules};

fn level_str(l: Level) -> &'static str {
    match l {
        Level::Off => "off",
        Level::Warn => "warn",
        Level::Error => "error",
    }
}

fn effective_builtin_levels(config: Option<&OxcruiseConfig>) -> BTreeMap<&'static str, Level> {
    let mut cat_levels: BTreeMap<Category, Level> = Category::ALL
        .into_iter()
        .map(|c| (c, c.default_level()))
        .collect();
    if let Some(cfg) = config {
        cat_levels.extend(cfg.categories.clone());
    }
    let mut out = BTreeMap::new();
    for r in builtin_rules() {
        let mut level = cat_levels[&r.category];
        if let Some(cfg) = config
            && let Some(entry) = cfg.rules.get(r.name)
        {
            level = entry.parts().0.unwrap_or(Level::Error);
        }
        out.insert(r.name, level);
    }
    out
}

pub(crate) fn json(
    out: &mut dyn Write,
    config: Option<&OxcruiseConfig>,
    external_rules: Option<&dyn ExternalRules>,
) {
    let eff = effective_builtin_levels(config);
    let mut list: Vec<serde_json::Value> = builtin_rules()
        .into_iter()
        .map(|r| {
            let default_level = level_str(r.category.default_level());
            let fix_kind = RuleEnum::fix_kind(r.name);
            let mut obj = serde_json::json!({
                "name": r.name,
                "category": r.category.as_str(),
                "version": r.version,
                "defaultLevel": default_level,
                "fixable": fix_kind.is_some(),
                "hasProductionOption": RuleEnum::has_production_option(r.name),
                "docs": r.docs,
            });
            if let Some(kind) = fix_kind
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("fixKind".into(), serde_json::json!(kind));
            }
            if config.is_some()
                && let Some(map) = obj.as_object_mut()
            {
                map.insert(
                    "effectiveLevel".into(),
                    serde_json::json!(level_str(eff[r.name])),
                );
            }
            obj
        })
        .collect();

    if let Some(cfg) = config {
        for f in &cfg.forbid {
            let level = cfg
                .rules
                .get(&f.name)
                .and_then(|e| e.parts().0)
                .unwrap_or(f.level);
            list.push(serde_json::json!({
                "name": f.name,
                "category": "forbid",
                "version": "1",
                "defaultLevel": level_str(f.level),
                "effectiveLevel": level_str(level),
                "fixable": false,
                "hasProductionOption": false,
                "docs": f.message.as_deref().unwrap_or(""),
            }));
        }
        for (name, entry) in &cfg.rules {
            if name.contains('/') {
                let level = entry.parts().0.unwrap_or(Level::Error);
                let fix_kind = external_rules.and_then(|e| e.rule_fix_kind(name));
                let docs = external_rules
                    .and_then(|e| e.rule_docs(name))
                    .unwrap_or_default();
                let mut obj = serde_json::json!({
                    "name": name,
                    "category": "plugin",
                    "version": "1",
                    "defaultLevel": "off",
                    "effectiveLevel": level_str(level),
                    "fixable": fix_kind.is_some(),
                    "hasProductionOption": false,
                    "docs": docs,
                });
                if let Some(kind) = fix_kind
                    && let Some(map) = obj.as_object_mut()
                {
                    map.insert("fixKind".into(), serde_json::json!(kind));
                }
                list.push(obj);
            }
        }
    }

    let _ = writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(&list).expect("json")
    );
}

pub(crate) fn table(
    out: &mut dyn Write,
    config: Option<&OxcruiseConfig>,
    external_rules: Option<&dyn ExternalRules>,
) {
    let rules = builtin_rules();
    let eff = effective_builtin_levels(config);
    let mut width = rules.iter().map(|r| r.name.len()).max().unwrap_or(0);
    if let Some(cfg) = config {
        for f in &cfg.forbid {
            width = width.max(f.name.len());
        }
        for name in cfg.rules.keys().filter(|k| k.contains('/')) {
            width = width.max(name.len());
        }
    }
    let mut total = rules.len();
    for category in Category::ALL {
        let level = level_str(category.default_level());
        let _ = writeln!(out, "{} (default: {level})", category.as_str());
        for r in rules.iter().filter(|r| r.category == category) {
            if config.is_some() {
                let _ = writeln!(
                    out,
                    "  {:width$}  [{:5}]  {}",
                    r.name,
                    level_str(eff[r.name]),
                    summary(r.docs)
                );
            } else {
                let _ = writeln!(out, "  {:width$}  {}", r.name, summary(r.docs));
            }
        }
        let _ = writeln!(out);
    }
    if let Some(cfg) = config {
        if !cfg.forbid.is_empty() {
            let _ = writeln!(out, "forbid");
            for f in &cfg.forbid {
                let level = cfg
                    .rules
                    .get(&f.name)
                    .and_then(|e| e.parts().0)
                    .unwrap_or(f.level);
                let desc = f.message.as_deref().unwrap_or("declarative forbid rule");
                let _ = writeln!(out, "  {:width$}  [{:5}]  {desc}", f.name, level_str(level));
                total += 1;
            }
            let _ = writeln!(out);
        }
        let plugin_rules: Vec<_> = cfg.rules.iter().filter(|(k, _)| k.contains('/')).collect();
        if !plugin_rules.is_empty() {
            let _ = writeln!(out, "plugin");
            for (name, entry) in plugin_rules {
                let level = entry.parts().0.unwrap_or(Level::Error);
                let docs = external_rules
                    .and_then(|e| e.rule_docs(name))
                    .map(|d| plugin_summary(&d))
                    .filter(|s| !s.is_empty());
                let desc = docs.as_deref().unwrap_or("plugin rule");
                let _ = writeln!(out, "  {:width$}  [{:5}]  {desc}", name, level_str(level));
                total += 1;
            }
            let _ = writeln!(out);
        }
    }
    let _ = writeln!(out, "{total} rules");
}

/// First sentence or first non-empty line of a plugin rule's `meta.docs`.
fn plugin_summary(docs: &str) -> String {
    let s = summary(docs);
    if !s.is_empty() {
        return s;
    }
    docs.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The first sentence of the "What it does" paragraph.
fn summary(docs: &str) -> String {
    let mut paragraph = Vec::new();
    let mut lines = docs.lines().skip_while(|l| l.trim() != "### What it does");
    lines.next();
    for line in lines.skip_while(|l| l.trim().is_empty()) {
        if line.trim().is_empty() || line.starts_with('#') {
            break;
        }
        paragraph.push(line.trim());
    }
    let text = paragraph.join(" ");
    let bytes = text.as_bytes();
    let mut in_code = false;
    for i in 0..bytes.len() {
        if bytes[i] == b'`' {
            in_code = !in_code;
        } else if !in_code && bytes[i] == b'.' && bytes.get(i + 1) == Some(&b' ') {
            return text[..=i].to_string();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_is_the_first_sentence() {
        let docs = "### What it does\n\nReports a thing, such as `a`.\nThen more. And more.\n\n### Why\n\nx";
        assert_eq!(summary(docs), "Reports a thing, such as `a`.");
    }
}
