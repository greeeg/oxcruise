//! Compiles `forbid` rules from config into checks over the graph.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use oxcruise_config::{ForbidRule, Kind, OneOrMany, Relation, ToCondition, ToSpec};
use oxcruise_core::{DepKinds, EdgeId, Graph, Module, ModuleId, ModuleKind};
use oxcruise_graph::analyses::{BitSet, Reach, can_reach, can_reach_runtime};

use crate::meta::{Analyses, Hooks, RuleCtx};
use crate::pattern::{Captures, PathPatterns, Role};

/// A `forbid` rule as configured: immutable, so an engine can run it on any number of graphs.
#[derive(Debug)]
pub struct ForbidSpec {
    pub name: String,
    message: Option<String>,
    from: Option<PathPatterns>,
    to: To,
}

/// One run of a [`ForbidSpec`]: what the run has seen, for the warnings about dead rules and
/// the reachability shortcut.
#[derive(Debug)]
pub struct CompiledRule {
    spec: Arc<ForbidSpec>,
    from_hits: AtomicBool,
    /// For `reachable` rules whose `to` does not refer to `from` captures: `(can_reach_target,
    /// targets)` computed once and reused for every `from`. Filled on first use.
    can_reach_target: OnceLock<Option<(BitSet, BitSet)>>,
}

thread_local! {
    /// Buffers of the reachability walks of this thread, reused from one module to the next.
    static REACH: RefCell<Option<Reach>> = const { RefCell::new(None) };
}

#[derive(Debug, Default)]
struct To {
    path: Option<PathPatterns>,
    kinds: Option<Vec<Kind>>,
    type_only: Option<bool>,
    dynamic: Option<bool>,
    relation: Option<Vec<Relation>>,
    reachable: bool,
}

fn many<T: Clone>(v: &OneOrMany<T>) -> Vec<T> {
    v.to_vec()
}

fn compile_to(spec: &Option<ToSpec>, rule: &str) -> Result<To, String> {
    let c = match spec {
        None => ToCondition::default(),
        Some(ToSpec::Paths(p)) => ToCondition {
            path: Some(p.clone()),
            ..Default::default()
        },
        Some(ToSpec::Cond(c)) => c.clone(),
    };
    let reachable = match c.reachable {
        Some(true) => true,
        Some(false) => {
            return Err(format!(
                "rule `{rule}`: `reachable: false` is not supported yet"
            ));
        }
        None => false,
    };
    if reachable && (c.type_only == Some(true) || c.dynamic.is_some() || c.relation.is_some()) {
        return Err(format!(
            "rule `{rule}`: `reachable` can only be combined with `path`, `kind`, and `typeOnly: false`"
        ));
    }
    if let Some(p) = &c.path {
        let globs = many(p);
        if globs.is_empty() {
            return Err(format!("rule `{rule}`: `to.path` needs at least one glob"));
        }
    }
    Ok(To {
        path: c
            .path
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Referencing))
            .transpose()?,
        kinds: c.kind.as_ref().map(many),
        type_only: c.type_only,
        dynamic: c.dynamic,
        relation: c.relation.as_ref().map(many),
        reachable,
    })
}

impl ForbidSpec {
    pub fn forbid(r: &ForbidRule) -> Result<Self, String> {
        let err = |e: String| {
            if e.starts_with("rule `") {
                e
            } else {
                format!("rule `{}`: {e}", r.name)
            }
        };
        if let Some(p) = &r.from
            && many(p).is_empty()
        {
            return Err(err("`from` needs at least one glob".to_string()));
        }
        let from = r
            .from
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Capturing))
            .transpose()
            .map_err(err)?;
        let to = compile_to(&r.to, &r.name).map_err(err)?;

        // Validate that every `{name}` placeholder in `to.path` is captured by a positive glob in `from`.
        let to_globs = match &r.to {
            Some(ToSpec::Paths(p)) => Some(many(p)),
            Some(ToSpec::Cond(c)) => c.path.as_ref().map(many),
            None => None,
        };
        if let Some(globs) = to_globs {
            let from_globs = r.from.as_ref().map(many).unwrap_or_default();
            let captured: Vec<&str> = from_globs
                .iter()
                .filter(|g| !g.starts_with('!'))
                .flat_map(|g| crate::pattern::placeholder_names(g.strip_prefix("./").unwrap_or(g)))
                .collect();
            let mut ref_errors = vec![];
            for glob in &globs {
                for name in
                    crate::pattern::placeholder_names(glob.strip_prefix('!').unwrap_or(glob))
                {
                    if !captured.contains(&name) {
                        ref_errors.push(format!(
                            "rule `{}`: `to.path`: `{{{name}}}` in `{glob}` is not captured by `from`",
                            r.name
                        ));
                    }
                }
            }
            if !ref_errors.is_empty() {
                return Err(ref_errors.join("\n"));
            }
        }

        Ok(Self {
            name: r.name.clone(),
            message: r.message.clone(),
            from,
            to,
        })
    }
}

impl CompiledRule {
    /// A fresh run of `spec`, with nothing seen yet.
    pub fn new(spec: &Arc<ForbidSpec>) -> Self {
        Self {
            spec: spec.clone(),
            from_hits: AtomicBool::new(false),
            can_reach_target: OnceLock::new(),
        }
    }

    pub fn requirements(&self) -> Analyses {
        Analyses::empty()
    }

    /// Every rule works module by module: `from` is matched once per module, and only the
    /// modules that match look at their dependencies.
    pub fn hooks(&self) -> Hooks {
        Hooks::MODULE
    }

    // ---- from side -------------------------------------------------------------------------

    /// The captures of `from` on `m`, or `None` if `m` is not a source of this rule.
    fn match_from(&self, m: ModuleId, cx: &RuleCtx<'_>) -> Option<Captures> {
        match &self.spec.from {
            Some(p) => p.capture(&cx.module(m).path),
            None => Some(Captures::default()),
        }
    }

    /// Set a hit flag without writing to a cache line that is already set: every worker
    /// thread reads these, and only the first hit needs a store.
    fn hit(flag: &AtomicBool) {
        if !flag.load(Ordering::Relaxed) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    // ---- to side ---------------------------------------------------------------------------

    fn match_to(&self, e: EdgeId, caps: &Captures, cx: &RuleCtx<'_>) -> bool {
        let edge = cx.edge(e);
        let to = cx.module(edge.to);
        let from = cx.module(edge.from);
        let t = &self.spec.to;

        let cheap_matches = t
            .dynamic
            .is_none_or(|b| edge.kinds.contains(DepKinds::DYNAMIC_IMPORT) == b)
            && t.type_only.is_none_or(|b| edge.is_type_only() == b)
            && t.kinds
                .as_ref()
                .is_none_or(|kinds| kinds.contains(&to.kind))
            && t.relation
                .as_ref()
                .is_none_or(|any| any.iter().any(|r| relation_holds(*r, from, to)));

        cheap_matches && t.path.as_ref().is_none_or(|p| p.is_match(&to.path, caps))
    }

    // ---- entry points used by the engine ---------------------------------------------------

    pub fn prepare(&self, cx: &RuleCtx<'_>) {
        if self.spec.to.reachable {
            let _ = self.can_reach_target(cx);
        }
    }

    pub fn check_module(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        if self.spec.to.reachable {
            if cx.module(m).kind == ModuleKind::Local {
                self.check_reachable(m, cx);
            }
            return;
        }
        let edges = cx.graph().out_edge_ids(m);
        if edges.len() == 0 && self.from_hits.load(Ordering::Relaxed) {
            return;
        }
        let Some(caps) = self.match_from(m, cx) else {
            return;
        };
        Self::hit(&self.from_hits);
        if edges.len() == 0 {
            return;
        }
        for e in edges {
            if self.match_to(e, &caps, cx) {
                cx.report_edge(e, self.message("forbidden dependency"));
            }
        }
    }

    /// Does `t` count as a target of a `reachable` rule, given the captures of `from`?
    fn is_target(&self, t: &Module, caps: &Captures) -> bool {
        let kind = t.kind;
        let wanted = match &self.spec.to.kinds {
            Some(kinds) => kinds.contains(&kind),
            // like a plain dependency target: project files and packages, not built-ins
            None => matches!(kind, Kind::Local | Kind::Package),
        };
        wanted
            && self
                .spec
                .to
                .path
                .as_ref()
                .is_none_or(|p| p.is_match(&t.path, caps))
    }

    /// `(can_reach_target, targets)`. Only when the targets do not depend on `from`.
    fn can_reach_target(&self, cx: &RuleCtx<'_>) -> Option<&(BitSet, BitSet)> {
        self.can_reach_target
            .get_or_init(|| {
                if self
                    .spec
                    .to
                    .path
                    .as_ref()
                    .is_some_and(|p| p.refers_to_captures())
                {
                    return None;
                }
                let g = cx.graph();
                let none = Captures::default();
                let mut targets = BitSet::new(g.module_count());
                for (i, t) in g.modules().iter().enumerate() {
                    if self.is_target(t, &none) {
                        targets.insert(i);
                    }
                }
                let reached = if self.spec.to.type_only == Some(false) {
                    can_reach_runtime(g, &targets)
                } else {
                    can_reach(g, &targets)
                };
                Some((reached, targets))
            })
            .as_ref()
    }

    fn check_reachable(&self, m: ModuleId, cx: &RuleCtx<'_>) {
        let Some(caps) = self.match_from(m, cx) else {
            return;
        };
        Self::hit(&self.from_hits);
        let precomputed = self.can_reach_target(cx);
        // most modules reach no target: skip the walk for them
        if precomputed.is_some_and(|(can_reach, _)| !can_reach.contains(m.idx())) {
            return;
        }
        let static_targets = precomputed.map(|(_, targets)| targets);
        let g = cx.graph();
        REACH.with_borrow_mut(|slot| {
            let reach = match slot {
                Some(r) if r.reached.len() == g.module_count() => r,
                _ => slot.insert(Reach::new(g.module_count())),
            };
            if self.spec.to.type_only == Some(false) {
                reach.run_runtime(g, &[m]);
            } else {
                reach.run_all(g, &[m]);
            }
            for t in reach
                .reached
                .iter()
                .map(|i| ModuleId(i as u32))
                .filter(|&t| t != m)
            {
                let hit = match static_targets {
                    Some(targets) => targets.contains(t.idx()),
                    None => self.is_target(cx.module(t), &caps),
                };
                if !hit {
                    continue;
                }
                let to = cx.module(t);
                let msg = self
                    .spec
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("`{}` is reachable from here", to.path));
                let mut v = oxcruise_core::Violation::module(cx.rule, cx.level, m, msg);
                v.to = Some(t);
                v.path = reach.path_to(g, t).unwrap_or_default();
                cx.push(v);
            }
        });
    }

    /// What is wrong, in words. The reporter already prints `from -> to`, so the
    /// message is the rule's own `message` when it has one.
    fn message(&self, what: &str) -> String {
        self.spec
            .message
            .clone()
            .unwrap_or_else(|| what.to_string())
    }

    /// Reasons this rule can never fire: a typo in a glob, or a path that does not exist.
    pub fn dead_reasons(&self, graph: &Graph) -> Vec<String> {
        let mut out = vec![];
        if self.spec.from.is_some() && !self.from_hits.load(Ordering::Relaxed) {
            out.push(format!(
                "rule `{}`: its `from` matched no module",
                self.spec.name
            ));
        } else if let Some(p) = &self.spec.to.path
            && !p.refers_to_captures()
        {
            let none = Captures::default();
            let matched = graph.modules().iter().any(|m| p.is_match(&m.path, &none));
            if !matched {
                out.push(format!(
                    "rule `{}`: its `to.path` matched no module",
                    self.spec.name
                ));
            }
        }
        out
    }
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

fn parent_of(dir: &str) -> &str {
    dir.rsplit_once('/').map_or("", |(d, _)| d)
}

pub(crate) fn relation_holds(r: Relation, from: &Module, to: &Module) -> bool {
    let both_local = from.kind == ModuleKind::Local && to.kind == ModuleKind::Local;
    let (fd, td) = (dir_of(&from.path), dir_of(&to.path));
    let below = |dir: &str, base: &str| {
        base.is_empty()
            || dir == base
            || dir
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    match r {
        Relation::SameFolder => both_local && fd == td,
        Relation::DescendantOfFrom => {
            both_local
                && (!fd.is_empty() && td != fd && below(td, fd) || fd.is_empty() && !td.is_empty())
        }
        Relation::DescendantOfFromParent => both_local && below(td, parent_of(fd)),
        Relation::Sibling => both_local && td != fd && parent_of(td) == parent_of(fd),
        Relation::SamePackage => from.package.is_some() && from.package == to.package,
        Relation::CrossPackage => {
            from.package.is_some() && to.package.is_some() && from.package != to.package
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(path: &str, pkg: Option<u32>) -> Module {
        let mut m = Module::new(path, ModuleKind::Local);
        m.package = pkg;
        m
    }

    #[test]
    fn relations() {
        let from = m("src/features/a/x.ts", Some(0));
        let cases = [
            (Relation::SameFolder, "src/features/a/y.ts", true),
            (Relation::SameFolder, "src/features/a/deep/y.ts", false),
            (Relation::DescendantOfFrom, "src/features/a/deep/y.ts", true),
            (Relation::DescendantOfFrom, "src/features/a/y.ts", false),
            (
                Relation::DescendantOfFromParent,
                "src/features/b/y.ts",
                true,
            ),
            (Relation::DescendantOfFromParent, "src/other/y.ts", false),
            (Relation::Sibling, "src/features/b/y.ts", true),
            (Relation::Sibling, "src/features/a/y.ts", false),
            (Relation::Sibling, "src/features/b/deep/y.ts", false),
        ];
        for (rel, to, want) in cases {
            assert_eq!(
                relation_holds(rel, &from, &m(to, Some(0))),
                want,
                "{rel:?} {to}"
            );
        }
        assert!(relation_holds(
            Relation::SamePackage,
            &from,
            &m("a.ts", Some(0))
        ));
        assert!(relation_holds(
            Relation::CrossPackage,
            &from,
            &m("a.ts", Some(1))
        ));
        assert!(!relation_holds(
            Relation::CrossPackage,
            &from,
            &m("a.ts", None)
        ));
        // root-level files: everything is below the (empty) parent
        assert!(relation_holds(
            Relation::DescendantOfFromParent,
            &m("a.ts", None),
            &m("x/b.ts", None)
        ));
    }
}
