//! Compiles `forbid` rules from config into checks over the graph.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use oxcruise_config::{
    ForbidRule, FromCondition, FromSpec, Kind, ModuleSystem, OneOrMany, Relation, ToCondition,
    ToSpec,
};
use oxcruise_core::{DepKinds, EdgeId, Graph, Module, ModuleId, ModuleKind};
use oxcruise_graph::analyses::{BitSet, Reach, can_reach, can_reach_runtime};

use crate::meta::{Analyses, Hooks, RuleCtx};
use crate::pattern::{Captures, PathPatterns, Role, fill_captures};

/// A `forbid` rule as configured: immutable, so an engine can run it on any number of graphs.
#[derive(Debug)]
pub struct ForbidSpec {
    pub name: String,
    message: Option<String>,
    from: From,
    to: To,
    has_to: bool,
}

#[derive(Debug, Default)]
struct From {
    path: Option<PathPatterns>,
    package: Option<PathPatterns>,
    kinds: Option<Vec<Kind>>,
    orphan: Option<bool>,
    not_followed: Option<bool>,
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
    package: Option<PathPatterns>,
    specifier: Option<PathPatterns>,
    kinds: Option<Vec<Kind>>,
    dep_kinds: Option<DepKinds>,
    module_systems: Option<Vec<ModuleSystem>>,
    not_followed: Option<bool>,
    type_only: Option<bool>,
    dynamic: Option<bool>,
    relation: Option<Vec<Relation>>,
    reachable: bool,
    via: Option<PathPatterns>,
    via_not: Option<PathPatterns>,
}

fn many<T: Clone>(v: &OneOrMany<T>) -> Vec<T> {
    v.to_vec()
}

fn compile_from(spec: &Option<FromSpec>, rule: &str) -> Result<(From, Vec<String>), String> {
    let c = match spec {
        None => FromCondition::default(),
        Some(FromSpec::Paths(p)) => FromCondition {
            path: Some(p.clone()),
            ..Default::default()
        },
        Some(FromSpec::Cond(c)) => c.clone(),
    };
    let from_globs = c.path.as_ref().map(many).unwrap_or_default();
    if c.path.is_some() && from_globs.is_empty() {
        return Err(format!("rule `{rule}`: `from` needs at least one glob"));
    }
    let path = c
        .path
        .as_ref()
        .map(|p| PathPatterns::new(&many(p), Role::Capturing))
        .transpose()?;
    let package = c
        .package
        .as_ref()
        .map(|p| PathPatterns::new(&many(p), Role::Referencing))
        .transpose()?;
    Ok((
        From {
            path,
            package,
            kinds: c.kind.as_ref().map(many),
            orphan: c.orphan,
            not_followed: c.not_followed,
        },
        from_globs,
    ))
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
    let reachable = c.reachable;
    if !reachable && (c.via.is_some() || c.via_not.is_some()) {
        return Err(format!(
            "rule `{rule}`: `via` and `viaNot` require `reachable: true`"
        ));
    }
    if reachable && (c.dep_kinds.is_some() || c.module_system.is_some() || c.specifier.is_some()) {
        return Err(format!(
            "rule `{rule}`: `depKinds`, `moduleSystem` and `specifier` cannot be combined with `reachable: true`"
        ));
    }
    if let Some(p) = &c.path {
        let globs = many(p);
        if globs.is_empty() {
            return Err(format!("rule `{rule}`: `to.path` needs at least one glob"));
        }
    }
    let dep_kinds = match &c.dep_kinds {
        Some(list) => {
            let mut flags = DepKinds::empty();
            for name in many(list) {
                let flag = DepKinds::from_depcruise_name(&name).ok_or_else(|| {
                    format!("rule `{rule}`: unknown `to.depKinds` value `{name}`")
                })?;
                flags |= flag;
            }
            Some(flags)
        }
        None => None,
    };
    Ok(To {
        path: c
            .path
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Referencing))
            .transpose()?,
        package: c
            .package
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Referencing))
            .transpose()?,
        specifier: c
            .specifier
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Referencing))
            .transpose()?,
        kinds: c.kind.as_ref().map(many),
        dep_kinds,
        module_systems: c.module_system.as_ref().map(many),
        not_followed: c.not_followed,
        type_only: c.type_only,
        dynamic: c.dynamic,
        relation: c.relation.as_ref().map(many),
        reachable,
        via: c
            .via
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Referencing))
            .transpose()?,
        via_not: c
            .via_not
            .as_ref()
            .map(|p| PathPatterns::new(&many(p), Role::Referencing))
            .transpose()?,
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
        let (from, from_globs) = compile_from(&r.from, &r.name).map_err(err)?;
        let to = compile_to(&r.to, &r.name).map_err(err)?;

        // Validate that every `{name}` placeholder in `to` fields and `message` is captured by a positive glob in `from`.
        let captured: Vec<&str> = from_globs
            .iter()
            .filter(|g| !g.starts_with('!'))
            .flat_map(|g| crate::pattern::placeholder_names(g.strip_prefix("./").unwrap_or(g)))
            .collect();
        let mut ref_errors = vec![];
        let mut check_globs = |field: &str, globs: Vec<String>| {
            for glob in globs {
                for name in
                    crate::pattern::placeholder_names(glob.strip_prefix('!').unwrap_or(&glob))
                {
                    if !captured.contains(&name) {
                        ref_errors.push(format!(
                            "rule `{}`: `{field}`: `{{{name}}}` in `{glob}` is not captured by `from`",
                            r.name
                        ));
                    }
                }
            }
        };
        match &r.to {
            Some(ToSpec::Paths(p)) => check_globs("to.path", many(p)),
            Some(ToSpec::Cond(c)) => {
                if let Some(p) = &c.path {
                    check_globs("to.path", many(p));
                }
                if let Some(p) = &c.package {
                    check_globs("to.package", many(p));
                }
                if let Some(p) = &c.specifier {
                    check_globs("to.specifier", many(p));
                }
                if let Some(p) = &c.via {
                    check_globs("to.via", many(p));
                }
                if let Some(p) = &c.via_not {
                    check_globs("to.viaNot", many(p));
                }
            }
            None => {}
        }
        if let Some(msg) = &r.message {
            for name in crate::pattern::placeholder_names(msg) {
                if !captured.contains(&name) {
                    ref_errors.push(format!(
                        "rule `{}`: `message`: `{{{name}}}` is not captured by `from`",
                        r.name
                    ));
                }
            }
        }
        if !ref_errors.is_empty() {
            return Err(ref_errors.join("\n"));
        }

        Ok(Self {
            name: r.name.clone(),
            message: r.message.clone(),
            from,
            to,
            has_to: r.to.is_some(),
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
        let f = &self.spec.from;
        let module = cx.module(m);
        if let Some(kinds) = &f.kinds
            && !kinds.contains(&module.kind)
        {
            return None;
        }
        if let Some(nf) = f.not_followed
            && module.not_followed != nf
        {
            return None;
        }
        if let Some(orphan) = f.orphan {
            let g = cx.graph();
            let is_orphan = g.in_sources(m).is_empty() && g.out_targets(m).is_empty();
            if is_orphan != orphan {
                return None;
            }
        }
        if let Some(pkg_pat) = &f.package {
            let pkg = cx.package_name(module)?;
            if !pkg_pat.is_match(pkg, &Captures::default()) {
                return None;
            }
        }
        match &f.path {
            Some(p) => p.capture(&module.path),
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
            && t.dep_kinds.is_none_or(|dk| edge.kinds.intersects(dk))
            && t.module_systems
                .as_ref()
                .is_none_or(|ms| ms.contains(&edge.module_system))
            && t.not_followed.is_none_or(|b| to.not_followed == b)
            && t.relation
                .as_ref()
                .is_none_or(|any| any.iter().any(|r| relation_holds(*r, from, to)));

        cheap_matches
            && t.path.as_ref().is_none_or(|p| p.is_match(&to.path, caps))
            && t.package
                .as_ref()
                .is_none_or(|p| cx.package_name(to).is_some_and(|pkg| p.is_match(pkg, caps)))
            && t.specifier
                .as_ref()
                .is_none_or(|p| p.is_match(&edge.specifier, caps))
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
        let module_only = !self.spec.has_to && self.spec.from.orphan == Some(true);
        let edges = cx.graph().out_edge_ids(m);
        if !module_only && edges.len() == 0 && self.from_hits.load(Ordering::Relaxed) {
            return;
        }
        let Some(caps) = self.match_from(m, cx) else {
            return;
        };
        Self::hit(&self.from_hits);
        if module_only {
            cx.report_module(m, self.message("forbidden module", &caps));
            return;
        }
        if edges.len() == 0 {
            return;
        }
        for e in edges {
            if self.match_to(e, &caps, cx) {
                cx.report_edge(e, self.message("forbidden dependency", &caps));
            }
        }
    }

    /// Does `t` count as a target of a `reachable` rule, given the captures of `from`?
    fn is_target(&self, t: &Module, caps: &Captures, cx: &RuleCtx<'_>) -> bool {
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
                .not_followed
                .is_none_or(|b| t.not_followed == b)
            && self
                .spec
                .to
                .path
                .as_ref()
                .is_none_or(|p| p.is_match(&t.path, caps))
            && self
                .spec
                .to
                .package
                .as_ref()
                .is_none_or(|p| cx.package_name(t).is_some_and(|pkg| p.is_match(pkg, caps)))
    }

    /// `(can_reach_target, targets)`. Only when the targets do not depend on `from` and no
    /// custom edge filter (`dynamic`, `typeOnly: true`, `via`, `viaNot`) alters reachability.
    fn can_reach_target(&self, cx: &RuleCtx<'_>) -> Option<&(BitSet, BitSet)> {
        self.can_reach_target
            .get_or_init(|| {
                let t = &self.spec.to;
                if t.path
                    .as_ref()
                    .is_some_and(super::pattern::PathPatterns::refers_to_captures)
                    || t.package
                        .as_ref()
                        .is_some_and(super::pattern::PathPatterns::refers_to_captures)
                    || t.dynamic.is_some()
                    || t.type_only == Some(true)
                    || t.via.is_some()
                    || t.via_not.is_some()
                {
                    return None;
                }
                let g = cx.graph();
                let none = Captures::default();
                let mut targets = BitSet::new(g.module_count());
                for (i, m) in g.modules().iter().enumerate() {
                    if self.is_target(m, &none, cx) {
                        targets.insert(i);
                    }
                }
                let reached = if t.type_only == Some(false) {
                    can_reach_runtime(g, &targets)
                } else {
                    can_reach(g, &targets)
                };
                Some((reached, targets))
            })
            .as_ref()
    }

    fn edge_allowed_for_reach(&self, e: &oxcruise_core::Edge) -> bool {
        let t = &self.spec.to;
        if let Some(to_only) = t.type_only
            && e.is_type_only() != to_only
        {
            return false;
        }
        if let Some(dyn_only) = t.dynamic
            && e.kinds.contains(DepKinds::DYNAMIC_IMPORT) != dyn_only
        {
            return false;
        }
        true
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
        let from_mod = cx.module(m);
        let t_spec = &self.spec.to;
        let needs_custom_bfs = t_spec.dynamic.is_some()
            || t_spec.type_only == Some(true)
            || t_spec.via.is_some()
            || t_spec.via_not.is_some();

        if let Some(via_pat) = &t_spec.via {
            // 2-state BFS: (module, passed_via) so we only report targets reached *through* `via`.
            let n = g.module_count();
            let mut visited = [BitSet::new(n), BitSet::new(n)];
            let mut pred: [Vec<Option<(oxcruise_core::EdgeId, bool)>>; 2] =
                [vec![None; n], vec![None; n]];
            let mut queue = std::collections::VecDeque::new();
            visited[0].insert(m.idx());
            queue.push_back((m, false));
            while let Some((cur, seen_via)) = queue.pop_front() {
                for eid in g.out_edge_ids(cur) {
                    let edge = g.edge(eid);
                    if !self.edge_allowed_for_reach(edge) {
                        continue;
                    }
                    let next = edge.to;
                    let next_path = &g.module(next).path;
                    if let Some(vn) = &t_spec.via_not
                        && next != m
                        && vn.is_match(next_path, &caps)
                    {
                        continue;
                    }
                    let next_via =
                        seen_via || (cur != m && via_pat.is_match(&g.module(cur).path, &caps));
                    let state = usize::from(next_via);
                    if visited[state].insert(next.idx()) {
                        pred[state][next.idx()] = Some((eid, seen_via));
                        queue.push_back((next, next_via));
                    }
                }
            }
            for t in visited[1]
                .iter()
                .map(|i| ModuleId(i as u32))
                .filter(|&t| t != m)
            {
                let to = cx.module(t);
                if !self.is_target(to, &caps, cx) {
                    continue;
                }
                if let Some(rels) = &t_spec.relation
                    && !rels.iter().any(|r| relation_holds(*r, from_mod, to))
                {
                    continue;
                }
                let mut edges = vec![];
                let mut cur = t;
                let mut state = 1usize;
                while let Some((eid, prev_via)) = pred[state][cur.idx()] {
                    edges.push(eid);
                    cur = g.edge(eid).from;
                    state = usize::from(prev_via);
                }
                edges.reverse();
                let mut path: Vec<oxcruise_core::CycleStep> = edges
                    .into_iter()
                    .map(|eid| oxcruise_core::CycleStep {
                        module: g.edge(eid).from,
                        edge: Some(eid),
                    })
                    .collect();
                if !path.is_empty() {
                    path.push(oxcruise_core::CycleStep {
                        module: t,
                        edge: None,
                    });
                }
                let msg = self.message(&format!("`{}` is reachable from here", to.path), &caps);
                let mut v = oxcruise_core::Violation::module(cx.rule, cx.level, m, msg);
                v.to = Some(t);
                v.path = path;
                cx.push(v);
            }
            return;
        }

        REACH.with_borrow_mut(|slot| {
            let reach = match slot {
                Some(r) if r.reached.len() == g.module_count() => r,
                _ => slot.insert(Reach::new(g.module_count())),
            };
            if needs_custom_bfs {
                let via_not = t_spec.via_not.as_ref();
                reach.run(g, &[m], &|edge| {
                    if !self.edge_allowed_for_reach(edge) {
                        return false;
                    }
                    if let Some(vn) = via_not
                        && edge.from != m
                        && vn.is_match(&g.module(edge.from).path, &caps)
                    {
                        return false;
                    }
                    true
                });
            } else if t_spec.type_only == Some(false) {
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
                    None => self.is_target(cx.module(t), &caps, cx),
                };
                if !hit {
                    continue;
                }
                let to = cx.module(t);
                if let Some(rels) = &t_spec.relation
                    && !rels.iter().any(|r| relation_holds(*r, from_mod, to))
                {
                    continue;
                }
                let msg = self.message(&format!("`{}` is reachable from here", to.path), &caps);
                let mut v = oxcruise_core::Violation::module(cx.rule, cx.level, m, msg);
                v.to = Some(t);
                v.path = reach.path_to(g, t).unwrap_or_default();
                cx.push(v);
            }
        });
    }

    /// What is wrong, in words. The reporter already prints `from -> to`, so the
    /// message is the rule's own `message` when it has one (with `{capture}` interpolated).
    fn message(&self, what: &str, caps: &Captures) -> String {
        match &self.spec.message {
            Some(m) if caps.is_empty() && !m.contains("\\{") => m.clone(),
            Some(m) => fill_captures(m, caps),
            None => what.to_string(),
        }
    }

    /// Reasons this rule can never fire: a typo in a glob, or a path that does not exist.
    pub fn dead_reasons(&self, graph: &Graph) -> Vec<String> {
        let mut out = vec![];
        let has_from = self.spec.from.path.is_some()
            || self.spec.from.package.is_some()
            || self.spec.from.kinds.is_some()
            || self.spec.from.orphan.is_some()
            || self.spec.from.not_followed.is_some();
        if has_from && !self.from_hits.load(Ordering::Relaxed) {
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
