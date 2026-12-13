//! `oxcruise migrate`: convert a `.dependency-cruiser.*` configuration.
//!
//! oxcruise's rule language is much smaller than dependency-cruiser's, so the conversion is
//! conservative: path regexes become globs when they have a common shape, and everything else
//! is reported as a named warning. A rule that uses a condition oxcruise does not have, or a
//! regex that does not convert, is dropped entirely, because dropping just the condition would
//! silently widen the rule.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::regex_glob::{placeholders, regex_to_globs, regex_to_path_globs};
use crate::{
    Category, ForbidRule, FromSpec, Kind, Level, OneOrMany, OxcruiseConfig, ToCondition, ToSpec,
};

/// dependency-cruiser's recommended rule names and the oxcruise built-in that does the same job.
const BUILTIN_EQUIVALENTS: &[(&str, &str)] = &[
    ("no-circular", "circular-dependencies"),
    ("no-orphans", "orphan-modules"),
    ("no-deprecated-core", "deprecated-dependencies"),
    ("no-deprecated-npm", "deprecated-dependencies"),
    ("no-non-package-json", "undeclared-packages"),
    ("not-to-unresolvable", "unresolved-dependencies"),
    ("no-duplicate-dep-types", "duplicate-packages"),
    ("not-to-test", "dependencies-on-tests"),
    ("not-to-spec", "dependencies-on-tests"),
    ("not-to-dev-dep", "dev-dependencies-in-production"),
    ("optional-deps-used", "optional-dependencies"),
    ("peer-deps-used", "peer-dependencies"),
];

/// Convert a depcruise config object. Returns the config and one warning per
/// thing that did not map.
pub fn import(v: &Value) -> (OxcruiseConfig, Vec<String>) {
    let mut cx = Importer { warnings: vec![] };
    let mut cfg = OxcruiseConfig::default();
    let Some(obj) = v.as_object() else {
        cx.warn("config is not an object");
        return (cfg, cx.warnings);
    };

    for (key, val) in obj {
        match key.as_str() {
            "forbidden" => {
                for r in val.as_array().into_iter().flatten() {
                    if let Some(rule) = cx.rule(r) {
                        cfg.forbid.push(rule);
                    }
                }
            }
            "allowed" => {
                if val.as_array().is_some_and(|a| !a.is_empty()) {
                    cx.warn(
                        "`allowed` rules were dropped: oxcruise has no allow-lists. \
                         Describe the architecture with the `layers` rule, or add `forbid` rules",
                    );
                }
            }
            "allowedSeverity" => {}
            "required" => {
                if val.as_array().is_some_and(|a| !a.is_empty()) {
                    cx.warn(
                        "`required` rules were dropped: oxcruise does not convert them. \
                         For a file that a folder must have, use the `require` option of `folder-structure`; \
                         for anything else, write a JS plugin rule",
                    );
                }
            }
            "options" => cx.options(val, &mut cfg),
            "extends" => cx.extends(val, &mut cfg),
            "$schema" => {}
            other => cx.warn(format!(
                "top-level key `{other}` is not supported and was ignored"
            )),
        }
    }
    (cfg, cx.warnings)
}

fn level(s: &str) -> Option<Level> {
    match s {
        "error" => Some(Level::Error),
        "warn" => Some(Level::Warn),
        "info" => Some(Level::Warn),
        "ignore" | "off" => Some(Level::Off),
        _ => None,
    }
}

struct Importer {
    warnings: Vec<String>,
}

impl Importer {
    fn warn(&mut self, m: impl Into<String>) {
        let m = m.into();
        if !self.warnings.contains(&m) {
            self.warnings.push(m);
        }
    }

    fn severity(&mut self, r: &Value, rule: &str) -> Level {
        match r.get("severity").and_then(Value::as_str) {
            Some("info") => {
                self.warn(format!(
                    "rule `{rule}`: severity `info` does not exist in oxcruise and was mapped to `warn`"
                ));
                Level::Warn
            }
            Some(s) => level(s).unwrap_or(Level::Warn),
            None => Level::Warn,
        }
    }

    /// Regexes to globs. `None` (after a warning) when one does not convert.
    fn globs(&mut self, v: &Value, rule: &str, allow_neg_lookahead: bool) -> Option<Vec<String>> {
        let mut out = vec![];
        for re in strings(v) {
            let res = if allow_neg_lookahead {
                regex_to_path_globs(&re)
            } else {
                regex_to_globs(&re)
            };
            match res {
                Ok(globs) => out.extend(globs),
                Err(e) => {
                    self.warn(format!(
                        "rule `{rule}` was dropped: the regex {e} does not convert to a glob. \
                         Rewrite it by hand, or write a JS plugin rule"
                    ));
                    return None;
                }
            }
        }
        Some(out)
    }

    /// `path` plus `pathNot` as one list: negations get a leading `!`.
    fn path_list(&mut self, o: &serde_json::Map<String, Value>, rule: &str) -> Option<Vec<String>> {
        let mut list = vec![];
        if let Some(p) = o.get("path") {
            list.extend(self.globs(p, rule, true)?);
        }
        if let Some(p) = o.get("pathNot") {
            list.extend(
                self.globs(p, rule, false)?
                    .into_iter()
                    .map(|g| format!("!{g}")),
            );
        }
        Some(list)
    }

    fn rule(&mut self, r: &Value) -> Option<ForbidRule> {
        let name = r
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unnamed")
            .to_string();
        if r.get("scope").and_then(Value::as_str) == Some("folder") {
            self.warn(format!(
                "rule `{name}` was dropped: folder-scope rules are not converted \
                 (for cycles between folders, use `circular-dependencies` with `folders`; \
                 for the visibility of a folder, use `visibility`)"
            ));
            return None;
        }

        let mut unsupported: Vec<String> = vec![];
        let mut cond = ToCondition::default();

        let from_obj = r.get("from").and_then(Value::as_object);
        let mut from = vec![];
        if let Some(o) = from_obj {
            for k in o.keys() {
                if !matches!(k.as_str(), "path" | "pathNot") {
                    unsupported.push(format!("from.{k}"));
                }
            }
            from = self.path_list(o, &name)?;
        }

        let to_obj = r.get("to").and_then(Value::as_object);
        let mut to_paths = vec![];
        if let Some(o) = to_obj {
            to_paths = self.path_list(o, &name)?;
            for (k, v) in o {
                match k.as_str() {
                    "path" | "pathNot" => {}
                    "dynamic" => cond.dynamic = v.as_bool(),
                    "preCompilationOnly" => {
                        if let Some(b) = v.as_bool() {
                            if !merge_type_only(&mut cond.type_only, b) {
                                unsupported.push("to.preCompilationOnly".into());
                            } else {
                                self.warn(format!(
                                    "rule `{name}`: `preCompilationOnly` was mapped to `typeOnly` \
                                     (type-only imports; oxcruise has exact type-only information)"
                                ));
                            }
                        }
                    }
                    "couldNotResolve" if v.as_bool() == Some(true) => {
                        if !merge_kind(&mut cond.kind, vec![Kind::Unresolved]) {
                            unsupported.push("to.couldNotResolve".into());
                        }
                    }
                    "reachable" if v.as_bool() == Some(true) => cond.reachable = true,
                    "dependencyTypes" => {
                        let types = strings(v);
                        let mut kinds = vec![];
                        let mut has_type_only = false;
                        let mut ok = !types.is_empty();
                        for t in &types {
                            match t.as_str() {
                                "type-only" => has_type_only = true,
                                "local" => push_unique(&mut kinds, Kind::Local),
                                "npm" => push_unique(&mut kinds, Kind::Package),
                                "core" => push_unique(&mut kinds, Kind::Builtin),
                                "unknown" => push_unique(&mut kinds, Kind::Unresolved),
                                _ => ok = false,
                            }
                        }
                        if !ok || (has_type_only && !kinds.is_empty()) {
                            unsupported.push("to.dependencyTypes".into());
                        } else {
                            if has_type_only && !merge_type_only(&mut cond.type_only, true) {
                                unsupported.push("to.dependencyTypes".into());
                            }
                            if !kinds.is_empty() && !merge_kind(&mut cond.kind, kinds) {
                                unsupported.push("to.dependencyTypes".into());
                            }
                        }
                    }
                    "dependencyTypesNot" => {
                        let types = strings(v);
                        let mut excluded_kinds = vec![];
                        let mut not_type_only = false;
                        let mut ok = !types.is_empty();
                        for t in &types {
                            match t.as_str() {
                                "type-only" => not_type_only = true,
                                "local" => push_unique(&mut excluded_kinds, Kind::Local),
                                "npm" => push_unique(&mut excluded_kinds, Kind::Package),
                                "core" => push_unique(&mut excluded_kinds, Kind::Builtin),
                                "unknown" => push_unique(&mut excluded_kinds, Kind::Unresolved),
                                _ => ok = false,
                            }
                        }
                        if !ok {
                            unsupported.push("to.dependencyTypesNot".into());
                        } else {
                            if not_type_only && !merge_type_only(&mut cond.type_only, false) {
                                unsupported.push("to.dependencyTypesNot".into());
                            }
                            if !excluded_kinds.is_empty() {
                                let complement: Vec<Kind> =
                                    [Kind::Local, Kind::Package, Kind::Builtin, Kind::Unresolved]
                                        .into_iter()
                                        .filter(|k| !excluded_kinds.contains(k))
                                        .collect();
                                if complement.is_empty() || !merge_kind(&mut cond.kind, complement)
                                {
                                    unsupported.push("to.dependencyTypesNot".into());
                                }
                            }
                        }
                    }
                    other => unsupported.push(format!("to.{other}")),
                }
            }
        }

        if cond.reachable {
            if cond.type_only == Some(true) {
                unsupported.push("to.reachable with type-only".into());
            }
            if cond.dynamic.is_some() {
                unsupported.push("to.reachable with dynamic".into());
            }
        }

        if !unsupported.is_empty() {
            let conditions = unsupported
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let hint = match BUILTIN_EQUIVALENTS.iter().find(|(n, _)| *n == name) {
                Some((_, builtin)) => format!("the built-in rule `{builtin}` covers this"),
                None => "write a JS plugin rule for it".into(),
            };
            self.warn(format!(
                "rule `{name}` was dropped: {conditions} {} not supported ({hint})",
                if unsupported.len() == 1 { "is" } else { "are" }
            ));
            return None;
        }

        // `$1` on the `to` side must refer to a capture the `from` side defines.
        let defined: BTreeSet<String> = from.iter().flat_map(|g| placeholders(g)).collect();
        if let Some(missing) = to_paths
            .iter()
            .flat_map(|g| placeholders(g))
            .find(|p| !defined.contains(p))
        {
            self.warn(format!(
                "rule `{name}` was dropped: `to` refers to capture group `{}` that `from` does not define as `([^/]+)`",
                missing.trim_start_matches('c')
            ));
            return None;
        }

        let paths = |list: Vec<String>| match list.len() {
            0 => None,
            1 => Some(OneOrMany::One(list.into_iter().next().expect("one"))),
            _ => Some(OneOrMany::Many(list)),
        };
        let to = {
            let has_cond = cond != ToCondition::default();
            match (paths(to_paths), has_cond) {
                (None, false) => None,
                (Some(p), false) => Some(ToSpec::Paths(p)),
                (p, true) => {
                    cond.path = p;
                    Some(ToSpec::Cond(cond))
                }
            }
        };
        Some(ForbidRule {
            level: self.severity(r, &name),
            name,
            message: r.get("comment").and_then(Value::as_str).map(str::to_string),
            from: paths(from).map(FromSpec::Paths),
            to,
        })
    }

    fn extends(&mut self, v: &Value, cfg: &mut OxcruiseConfig) {
        for e in strings(v) {
            let file = e.rsplit('/').next().unwrap_or(&e);
            let name = file
                .strip_suffix(".js")
                .or_else(|| file.strip_suffix(".cjs"));
            match name.unwrap_or(file) {
                // the default categories are what `recommended` stands for
                "recommended" => {}
                "recommended-strict" => {
                    cfg.categories.insert(Category::Suspicious, Level::Error);
                }
                "recommended-warn-only" => {
                    cfg.categories.insert(Category::Correctness, Level::Warn);
                }
                _ if e.starts_with('.') => cfg.extends.push(e),
                _ => self.warn(format!(
                    "`extends: {e}` is not a known preset or relative path and was ignored"
                )),
            }
        }
    }

    fn options(&mut self, o: &Value, cfg: &mut OxcruiseConfig) {
        let Some(o) = o.as_object() else { return };
        for (k, v) in o {
            match k.as_str() {
                "doNotFollow" => {
                    cfg.do_not_follow.extend(self.option_globs(k, v));
                    for t in v.get("dependencyTypes").map(strings).unwrap_or_default() {
                        // node_modules are always leaves in oxcruise
                        if t != "npm" {
                            self.warn(format!(
                                "`options.doNotFollow.dependencyTypes` entry `{t}` is not supported"
                            ));
                        }
                    }
                }
                "exclude" => cfg.ignore_patterns.extend(self.option_globs(k, v)),
                "includeOnly" => self.warn(
                    "`options.includeOnly` was dropped: oxcruise has no include list. \
                     Start from the right `entries` and list what to leave out in `ignorePatterns`",
                ),
                "maxDepth" => {
                    if num(v).is_some_and(|n| n > 0) {
                        self.warn("`options.maxDepth` was dropped: use the `--max-depth` flag");
                    }
                }
                "tsConfig" => {
                    if let Some(f) = v.get("fileName").and_then(Value::as_str) {
                        cfg.resolve.tsconfig = Some(f.to_string());
                    }
                }
                "enhancedResolveOptions" => {
                    let Some(oo) = v.as_object() else { continue };
                    for (ek, ev) in oo {
                        match ek.as_str() {
                            // oxcruise always tries import|require, node and default
                            "conditionNames" => {
                                cfg.resolve.conditions = strings(ev)
                                    .into_iter()
                                    .filter(|c| {
                                        !matches!(c.as_str(), "import" | "require" | "node" | "default")
                                    })
                                    .collect();
                            }
                            "exportsFields" => {}
                            "extensions" | "mainFields" => self.warn(format!(
                                "`options.enhancedResolveOptions.{ek}` was dropped: oxcruise uses the resolver defaults"
                            )),
                            other => self.warn(format!(
                                "`options.enhancedResolveOptions.{other}` is not supported and was ignored"
                            )),
                        }
                    }
                }
                "exoticRequireStrings" => cfg.calls.extend(strings(v)),
                "detectJSDocImports" => {
                    // always on in oxcruise
                    if v.as_bool() == Some(false) {
                        self.warn("`options.detectJSDocImports: false` is not supported: JSDoc imports are always detected");
                    }
                }
                "tsPreCompilationDeps" => {
                    if v.as_bool() == Some(false) {
                        self.warn("`options.tsPreCompilationDeps: false` is not supported: oxcruise always sees type-only imports");
                    }
                }
                "webpackConfig" | "babelConfig" => {
                    self.warn(format!(
                        "`options.{k}` is not supported; use `resolve.alias` for webpack aliases"
                    ));
                }
                "combinedDependencies"
                | "cache"
                | "moduleSystems"
                | "externalModuleResolutionStrategy"
                | "knownViolations" => {
                    self.warn(format!("`options.{k}` is not supported and was ignored"));
                }
                // output-only or implementation details of depcruise
                "outputType"
                | "prefix"
                | "reporterOptions"
                | "progress"
                | "skipAnalysisNotInRules"
                | "baseDir"
                | "builtInModules"
                | "metrics"
                | "forceDeriveDependents"
                | "parser"
                | "focus"
                | "reaches"
                | "highlight"
                | "collapse"
                | "affected"
                | "mono"
                | "enhancedResolveOptionsCache"
                | "extraExtensionsToScan" => {}
                other => self.warn(format!(
                    "`options.{other}` is not supported and was ignored"
                )),
            }
        }
    }

    /// `exclude` and `doNotFollow` take a regex, an array, or `{ path, pathNot }`.
    fn option_globs(&mut self, key: &str, v: &Value) -> Vec<String> {
        let mut out = vec![];
        for re in strings(v.get("path").unwrap_or(v)) {
            match regex_to_path_globs(&re) {
                Ok(globs) => out.extend(globs),
                Err(e) => self.warn(format!(
                    "`options.{key}` entry dropped: the regex {e} does not convert to a glob. Add it by hand"
                )),
            }
        }
        if let Some(not) = v.get("pathNot") {
            for re in strings(not) {
                match regex_to_globs(&re) {
                    Ok(globs) => out.extend(globs.into_iter().map(|g| format!("!{g}"))),
                    Err(e) => self.warn(format!(
                        "`options.{key}.pathNot` entry dropped: the regex {e} does not convert to a glob. Add it by hand"
                    )),
                }
            }
        }
        out
    }
}

fn merge_kind(slot: &mut Option<OneOrMany<Kind>>, next: Vec<Kind>) -> bool {
    match slot.take() {
        None => {
            *slot = Some(one_or_many(next));
            true
        }
        Some(existing) => {
            let cur: Vec<Kind> = match existing {
                OneOrMany::One(k) => vec![k],
                OneOrMany::Many(v) => v,
            };
            let inter: Vec<Kind> = cur.into_iter().filter(|k| next.contains(k)).collect();
            if inter.is_empty() {
                false
            } else {
                *slot = Some(one_or_many(inter));
                true
            }
        }
    }
}

fn merge_type_only(slot: &mut Option<bool>, next: bool) -> bool {
    match *slot {
        None => {
            *slot = Some(next);
            true
        }
        Some(cur) => cur == next,
    }
}

fn push_unique<T: PartialEq>(v: &mut Vec<T>, item: T) {
    if !v.contains(&item) {
        v.push(item);
    }
}

fn one_or_many<T>(mut v: Vec<T>) -> OneOrMany<T> {
    if v.len() == 1 {
        OneOrMany::One(v.remove(0))
    } else {
        OneOrMany::Many(v)
    }
}

fn num(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        _ => vec![],
    }
}
