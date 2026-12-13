//! Which exports of which modules are used: one forward worklist over `(module, name)` marks.
//!
//! Knip walks up the importers once per export. Here every importing edge marks the names it
//! uses once, and a mark travels through re-exports to the module that really defines the
//! name. Each mark is set once, so the work is linear in marks and re-export cycles end.

use std::sync::Arc;

use oxcruise_core::{ExportKind, Graph, ModuleId, ModuleKind, UsedNames};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use super::BitSet;

/// How the importers use one export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Use {
    /// The export itself: any member may be read.
    Whole,
    /// Only these interned member ids are read (`E.A`, `ns.a`).
    Members(Vec<u32>),
}

/// Compact per-module export usage: avoids allocating a hash map for empty or small modules.
#[derive(Debug, Clone, Default)]
enum ModuleUse {
    #[default]
    Empty,
    Small(Vec<(u32, Use)>),
    Large(FxHashMap<u32, Use>),
}

impl ModuleUse {
    const PROMOTE_AT: usize = 12;

    fn get(&self, id: u32) -> Option<&Use> {
        match self {
            ModuleUse::Empty => None,
            ModuleUse::Small(entries) => entries.iter().find(|(k, _)| *k == id).map(|(_, v)| v),
            ModuleUse::Large(map) => map.get(&id),
        }
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut Use> {
        match self {
            ModuleUse::Empty => None,
            ModuleUse::Small(entries) => entries.iter_mut().find(|(k, _)| *k == id).map(|(_, v)| v),
            ModuleUse::Large(map) => map.get_mut(&id),
        }
    }

    fn insert(&mut self, id: u32, val: Use) {
        match self {
            ModuleUse::Empty => *self = ModuleUse::Small(vec![(id, val)]),
            ModuleUse::Small(entries) => {
                if entries.len() >= Self::PROMOTE_AT {
                    let mut map: FxHashMap<u32, Use> =
                        FxHashMap::with_capacity_and_hasher(entries.len() + 4, Default::default());
                    for (k, v) in entries.drain(..) {
                        map.insert(k, v);
                    }
                    map.insert(id, val);
                    *self = ModuleUse::Large(map);
                } else {
                    entries.push((id, val));
                }
            }
            ModuleUse::Large(map) => {
                map.insert(id, val);
            }
        }
    }
}

/// Interned export and member names, stored once across the whole graph (single `Arc<str>` alloc).
#[derive(Debug, Clone, Default)]
struct NameTable {
    ids: FxHashMap<Arc<str>, u32>,
    names: Vec<Arc<str>>,
}

impl NameTable {
    fn with_capacity(cap: usize) -> Self {
        Self {
            ids: FxHashMap::with_capacity_and_hasher(cap, Default::default()),
            names: Vec::with_capacity(cap),
        }
    }

    #[inline]
    fn get(&self, name: &str) -> Option<u32> {
        self.ids.get(name).copied()
    }

    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let id = self.names.len() as u32;
        let arc: Arc<str> = Arc::from(name);
        self.names.push(arc.clone());
        self.ids.insert(arc, id);
        id
    }

    #[inline]
    fn resolve(&self, id: u32) -> &str {
        &self.names[id as usize]
    }
}

#[derive(Debug, Clone)]
pub struct ExportUsage {
    /// Modules every export of which is used (entry points and `import *` users).
    pub all: BitSet,
    /// Interned export/member names shared across all modules.
    names: NameTable,
    /// Per module, the exports that are used and how, keyed by interned name id.
    used: Vec<ModuleUse>,
}

impl ExportUsage {
    /// Nothing is used (for graphs without symbols that still need an answer).
    pub fn empty(modules: usize) -> Self {
        ExportUsage {
            all: BitSet::new(modules),
            names: NameTable::default(),
            used: vec![ModuleUse::Empty; modules],
        }
    }

    pub fn is_used(&self, m: ModuleId, name: &str) -> bool {
        self.all.contains(m.idx())
            || self
                .names
                .get(name)
                .is_some_and(|id| self.used[m.idx()].get(id).is_some())
    }

    /// How export `name` of module `m` is used, or `None` if unused.
    pub fn used_state(&self, m: ModuleId, name: &str) -> Option<&Use> {
        if self.all.contains(m.idx()) {
            Some(&Use::Whole)
        } else {
            let id = self.names.get(name)?;
            self.used[m.idx()].get(id)
        }
    }

    /// Resolve an interned member id from [`Use::Members`] back to its string name.
    pub fn member_name(&self, id: u32) -> &str {
        self.names.resolve(id)
    }

    /// Whether `member` is present in an interned [`Use::Members`] slice.
    pub fn contains_member(&self, members: &[u32], member: &str) -> bool {
        self.names
            .get(member)
            .is_some_and(|id| members.contains(&id))
    }

    /// Whether member `member` of export `name` is read. Members of an export that is used as a
    /// whole count as read.
    pub fn is_member_used(&self, m: ModuleId, name: &str, member: &str) -> bool {
        self.all.contains(m.idx())
            || match self.used_state(m, name) {
                Some(Use::Whole) => true,
                Some(Use::Members(ids)) => self.contains_member(ids, member),
                None => false,
            }
    }
}

enum Mark {
    All(ModuleId),
    Name(ModuleId, u32),
}

struct Walk<'g> {
    g: &'g Graph,
    out: ExportUsage,
    has_reexports: BitSet,
    has_star: BitSet,
    seen: FxHashSet<(u32, u32)>,
    queue: Vec<Mark>,
    /// Reusable buffer for `Mark::Name` stepping and `{imported}.{rest}` formatting.
    scratch: String,
    reexport_buf: String,
}

impl Walk<'_> {
    fn all(&mut self, m: ModuleId) {
        if self.g.module(m).kind == ModuleKind::Local
            && self.out.all.insert(m.idx())
            && self.has_reexports.contains(m.idx())
        {
            self.queue.push(Mark::All(m));
        }
    }

    /// Mark `name` (`export` or `export.member`) of `m` as used.
    fn name(&mut self, m: ModuleId, name: &str) {
        let module = self.g.module(m);
        if module.kind != ModuleKind::Local || self.out.all.contains(m.idx()) {
            return;
        }
        let (head, rest) = name.split_once('.').unwrap_or((name, ""));
        let head_id = self.out.names.intern(head);
        if rest.is_empty() {
            let slot = &mut self.out.used[m.idx()];
            match slot.get_mut(head_id) {
                Some(Use::Whole) => return,
                Some(used) => *used = Use::Whole,
                None => slot.insert(head_id, Use::Whole),
            }
        } else {
            let (member, has_nested) = match rest.split_once('.') {
                Some((m, _)) => (m, true),
                None => (rest, false),
            };
            let member_id = self.out.names.intern(member);
            let slot = &mut self.out.used[m.idx()];
            match slot.get_mut(head_id) {
                Some(Use::Whole) => return,
                Some(Use::Members(set)) => {
                    if !set.contains(&member_id) {
                        set.push(member_id);
                    } else if !has_nested {
                        return;
                    }
                }
                None => {
                    slot.insert(head_id, Use::Members(vec![member_id]));
                }
            }
        }
        // Only propagate (intern + seen + queue) if `m` can actually forward this name.
        if !self.has_reexports.contains(m.idx()) {
            return;
        }
        let declared = module.exports_named(head);
        let propagates = if declared.is_empty() {
            head != "default" && self.has_star.contains(m.idx())
        } else {
            declared.iter().any(|x| x.from.is_some())
        };
        if !propagates {
            return;
        }
        if rest.is_empty() {
            // `self.out.used[m]` already short-circuited duplicate `Use::Whole` marks above,
            // so `self.seen` is only needed when the same name can arrive again before becoming Whole.
            self.queue.push(Mark::Name(m, head_id));
        } else {
            let id = self.out.names.intern(name);
            if self.seen.insert((m.0, id)) {
                self.queue.push(Mark::Name(m, id));
            }
        }
    }

    fn step(&mut self, mark: Mark) {
        let g = self.g;
        match mark {
            Mark::All(m) => {
                for x in &g.module(m).exports {
                    let Some(t) = x.from else { continue };
                    match x.kind {
                        ExportKind::Reexport => {
                            let imported = x.imported.as_deref().unwrap_or(&x.name);
                            self.name(t, imported);
                        }
                        ExportKind::Namespace | ExportKind::Star => self.all(t),
                        ExportKind::Local => {}
                    }
                }
            }
            Mark::Name(m, id) => {
                let mut scratch = std::mem::take(&mut self.scratch);
                scratch.clear();
                scratch.push_str(self.out.names.resolve(id));
                let (head, rest) = scratch.split_once('.').unwrap_or((&scratch, ""));
                let module = g.module(m);
                let declared = module.exports_named(head);
                if declared.is_empty() {
                    // not declared here: `export *` may supply it, except `default`
                    if head != "default" {
                        for star in module.exports_named("*") {
                            if let Some(t) = star.from {
                                self.name(t, &scratch);
                            }
                        }
                    }
                    self.scratch = scratch;
                    return;
                }
                for x in declared {
                    let Some(t) = x.from else { continue };
                    match x.kind {
                        ExportKind::Reexport => {
                            let imported = x.imported.as_deref().unwrap_or(head);
                            if rest.is_empty() {
                                self.name(t, imported);
                            } else {
                                let mut buf = std::mem::take(&mut self.reexport_buf);
                                buf.clear();
                                buf.push_str(imported);
                                buf.push('.');
                                buf.push_str(rest);
                                self.name(t, &buf);
                                self.reexport_buf = buf;
                            }
                        }
                        ExportKind::Namespace if rest.is_empty() => self.all(t),
                        ExportKind::Namespace => self.name(t, rest),
                        ExportKind::Local | ExportKind::Star => {}
                    }
                }
                self.scratch = scratch;
            }
        }
    }
}

/// Which exports are used, given the modules whose exports are public (`entries`). Importers
/// for which `ignore_importer` holds contribute nothing, which is how production mode leaves
/// tests out.
pub fn export_usage(
    g: &Graph,
    entries: &BitSet,
    ignore_importer: &(dyn Fn(ModuleId) -> bool + Sync),
) -> ExportUsage {
    let n = g.module_count();
    let mut has_reexports = BitSet::new(n);
    let mut has_star = BitSet::new(n);
    for (i, m) in g.modules().iter().enumerate() {
        if m.kind != ModuleKind::Local {
            continue;
        }
        for x in &m.exports {
            if x.from.is_some() {
                has_reexports.insert(i);
                if x.kind == ExportKind::Star {
                    has_star.insert(i);
                }
            }
        }
    }

    // Small graphs run sequentially with zero rayon overhead.
    if n < 512 {
        let mut w = Walk {
            g,
            out: ExportUsage::empty(n),
            has_reexports,
            has_star,
            seen: FxHashSet::default(),
            queue: vec![],
            scratch: String::new(),
            reexport_buf: String::new(),
        };
        for m in entries.iter() {
            w.all(ModuleId(m as u32));
        }
        for e in g.edges() {
            if ignore_importer(e.from) {
                continue;
            }
            match &e.used {
                UsedNames::All => w.all(e.to),
                UsedNames::Names(names) => {
                    for name in names.iter() {
                        w.name(e.to, name);
                    }
                }
            }
        }
        while let Some(mark) = w.queue.pop() {
            w.step(mark);
        }
        return w.out;
    }

    // Pass 0 (parallel): collect unique used name parts (heads, members, and dotted re-export
    // names) across edges so we can build a read-only `NameTable` before Phase 1.
    let edges = g.edges();
    let chunk_sets: Vec<FxHashSet<&str>> = edges
        .par_chunks(4096)
        .map(|chunk| {
            let mut set: FxHashSet<&str> = FxHashSet::default();
            for e in chunk {
                if let UsedNames::Names(names) = &e.used {
                    if ignore_importer(e.from) {
                        continue;
                    }
                    let target_reexports = has_reexports.contains(e.to.idx());
                    for raw in names.iter() {
                        let s: &str = raw;
                        match s.split_once('.') {
                            None => {
                                set.insert(s);
                            }
                            Some((head, rest)) => {
                                set.insert(head);
                                let member = rest.split_once('.').map_or(rest, |(m, _)| m);
                                set.insert(member);
                                if target_reexports {
                                    set.insert(s);
                                }
                            }
                        }
                    }
                }
            }
            set
        })
        .collect();
    let est_names: usize = chunk_sets.iter().map(FxHashSet::len).max().unwrap_or(64);
    let mut names = NameTable::with_capacity(est_names.saturating_mul(2));
    for set in chunk_sets {
        for s in set {
            names.intern(s);
        }
    }

    struct Phase1Chunk {
        all: Vec<u32>,
        marks: Vec<Mark>,
        seen: Vec<(u32, u32)>,
    }

    // Pass 1 (parallel per target `ModuleId`): scan `g.in_edge_ids(m)` with full L1 cache
    // locality, building each module's `ModuleUse` directly without contention.
    let mut used: Vec<ModuleUse> = vec![ModuleUse::Empty; n];
    const CHUNK: usize = 512;
    let phase1_results: Vec<Phase1Chunk> = used
        .par_chunks_mut(CHUNK)
        .enumerate()
        .map(|(chunk_idx, used_slice)| {
            let base = chunk_idx * CHUNK;
            let mut local_all: Vec<u32> = vec![];
            let mut local_marks: Vec<Mark> = vec![];
            let mut local_seen: Vec<(u32, u32)> = vec![];
            for (offset, slot) in used_slice.iter_mut().enumerate() {
                let idx = base + offset;
                let m = ModuleId(idx as u32);
                let module = g.module(m);
                if module.kind != ModuleKind::Local {
                    continue;
                }
                let is_reexport = has_reexports.contains(idx);
                if entries.contains(idx) {
                    local_all.push(m.0);
                    if is_reexport {
                        local_marks.push(Mark::All(m));
                    }
                    continue;
                }
                let mut is_all = false;
                for &eid in g.in_edge_ids(m) {
                    let e = g.edge(eid);
                    if ignore_importer(e.from) {
                        continue;
                    }
                    match &e.used {
                        UsedNames::All => {
                            is_all = true;
                            break;
                        }
                        UsedNames::Names(used_names) => {
                            for raw in used_names.iter() {
                                let name: &str = raw;
                                let (head, rest) = name.split_once('.').unwrap_or((name, ""));
                                let Some(head_id) = names.get(head) else {
                                    continue;
                                };
                                let changed = if rest.is_empty() {
                                    match slot.get_mut(head_id) {
                                        Some(Use::Whole) => false,
                                        Some(u) => {
                                            *u = Use::Whole;
                                            true
                                        }
                                        None => {
                                            slot.insert(head_id, Use::Whole);
                                            true
                                        }
                                    }
                                } else {
                                    let (member, has_nested) = match rest.split_once('.') {
                                        Some((mem, _)) => (mem, true),
                                        None => (rest, false),
                                    };
                                    let Some(member_id) = names.get(member) else {
                                        continue;
                                    };
                                    match slot.get_mut(head_id) {
                                        Some(Use::Whole) => false,
                                        Some(Use::Members(set)) => {
                                            if !set.contains(&member_id) {
                                                set.push(member_id);
                                                true
                                            } else {
                                                has_nested
                                            }
                                        }
                                        None => {
                                            slot.insert(head_id, Use::Members(vec![member_id]));
                                            true
                                        }
                                    }
                                };
                                if changed && is_reexport {
                                    let declared = module.exports_named(head);
                                    let propagates = if declared.is_empty() {
                                        head != "default" && has_star.contains(idx)
                                    } else {
                                        declared.iter().any(|x| x.from.is_some())
                                    };
                                    if propagates {
                                        if rest.is_empty() {
                                            local_marks.push(Mark::Name(m, head_id));
                                        } else if let Some(full_id) = names.get(name) {
                                            local_seen.push((m.0, full_id));
                                            local_marks.push(Mark::Name(m, full_id));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if is_all {
                    *slot = ModuleUse::Empty;
                    local_all.push(m.0);
                    if is_reexport {
                        local_marks.push(Mark::All(m));
                    }
                }
            }
            Phase1Chunk {
                all: local_all,
                marks: local_marks,
                seen: local_seen,
            }
        })
        .collect();

    let mut all = BitSet::new(n);
    let mut queue: Vec<Mark> = vec![];
    let mut seen: FxHashSet<(u32, u32)> = FxHashSet::default();
    for chunk in phase1_results {
        for m in chunk.all {
            all.insert(m as usize);
        }
        for pair in chunk.seen {
            seen.insert(pair);
        }
        queue.extend(chunk.marks);
    }

    // Pass 2 (sequential worklist over re-exporting modules only).
    let mut w = Walk {
        g,
        out: ExportUsage { all, names, used },
        has_reexports,
        has_star,
        seen,
        queue,
        scratch: String::new(),
        reexport_buf: String::new(),
    };
    while let Some(mark) = w.queue.pop() {
        w.step(mark);
    }
    w.out
}

#[cfg(test)]
mod tests {
    use oxcruise_core::{DepKinds, Edge, Export, Loc, Module, ModuleSystem};

    use super::*;

    /// `a.ts: a, export { x as y } from b.ts, export * from c.ts, export * as ns from d.ts`
    struct Fixture {
        modules: Vec<Module>,
        edges: Vec<Edge>,
    }

    fn export(name: &str, kind: ExportKind, from: Option<u32>, imported: Option<&str>) -> Export {
        Export {
            name: name.into(),
            kind,
            is_type: false,
            from: from.map(ModuleId),
            imported: imported.map(Into::into),
            loc: Loc::default(),
            suppressed: vec![],
            members: vec![],
            used_in_file: false,
            duplicate_of: None,
            fix: None,
            flags: oxcruise_core::ExportFlags::empty(),
        }
    }

    impl Fixture {
        fn new(paths: &[&str]) -> Self {
            Fixture {
                modules: paths
                    .iter()
                    .map(|p| Module::new(*p, ModuleKind::Local))
                    .collect(),
                edges: vec![],
            }
        }
        fn exports(mut self, module: u32, list: Vec<Export>) -> Self {
            self.modules[module as usize].exports = list;
            self
        }
        /// `from` imports `names` of `to` (`*` = everything).
        fn import(mut self, from: u32, to: u32, names: &[&str]) -> Self {
            self.edges.push(Edge {
                from: ModuleId(from),
                to: ModuleId(to),
                specifier: format!("./{to}"),
                kinds: DepKinds::IMPORT | DepKinds::LOCAL,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used: if names == ["*"] {
                    UsedNames::All
                } else {
                    UsedNames::Names(names.iter().map(|n| (*n).into()).collect())
                },
            });
            self
        }
        /// Paths are given in sorted order, so module ids equal indices.
        fn usage(self, entries: &[u32]) -> (Graph, ExportUsage) {
            let g = Graph::build(self.modules, self.edges);
            let mut set = BitSet::new(g.module_count());
            for &e in entries {
                set.insert(e as usize);
            }
            let u = export_usage(&g, &set, &|_| false);
            (g, u)
        }
    }

    fn used(u: &ExportUsage, m: u32, name: &str) -> bool {
        u.is_used(ModuleId(m), name)
    }

    #[test]
    fn a_direct_import_uses_only_what_it_names() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(
                1,
                vec![
                    export("a", ExportKind::Local, None, None),
                    export("b", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["a"])
            .usage(&[]);
        assert!(used(&u, 1, "a"));
        assert!(!used(&u, 1, "b"));
    }

    #[test]
    fn a_barrel_passes_use_to_the_defining_module() {
        // 0 imports `y` from barrel 1, which has `export { x as y } from 2`
        let (_, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(
                1,
                vec![export("y", ExportKind::Reexport, Some(2), Some("x"))],
            )
            .exports(
                2,
                vec![
                    export("x", ExportKind::Local, None, None),
                    export("z", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["y"])
            .import(1, 2, &[])
            .usage(&[]);
        assert!(used(&u, 2, "x"));
        assert!(!used(&u, 2, "z"));
        assert!(used(&u, 1, "y"));
    }

    #[test]
    fn star_exports_forward_names_but_not_default() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(1, vec![export("*", ExportKind::Star, Some(2), None)])
            .exports(
                2,
                vec![
                    export("a", ExportKind::Local, None, None),
                    export("default", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["a", "default"])
            .usage(&[]);
        assert!(used(&u, 2, "a"));
        assert!(!used(&u, 2, "default"));
    }

    #[test]
    fn a_local_export_shadows_a_star() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(
                1,
                vec![
                    export("*", ExportKind::Star, Some(2), None),
                    export("a", ExportKind::Local, None, None),
                ],
            )
            .exports(2, vec![export("a", ExportKind::Local, None, None)])
            .import(0, 1, &["a"])
            .usage(&[]);
        assert!(!used(&u, 2, "a"));
    }

    #[test]
    fn a_namespace_reexport_forwards_member_reads() {
        // 0: `import { ns } from 1; ns.a`   1: `export * as ns from 2`
        let (_, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(1, vec![export("ns", ExportKind::Namespace, Some(2), None)])
            .exports(
                2,
                vec![
                    export("a", ExportKind::Local, None, None),
                    export("b", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["ns.a"])
            .usage(&[]);
        assert!(used(&u, 2, "a"));
        assert!(!used(&u, 2, "b"));
    }

    #[test]
    fn a_namespace_reexport_used_whole_uses_everything() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(1, vec![export("ns", ExportKind::Namespace, Some(2), None)])
            .exports(2, vec![export("b", ExportKind::Local, None, None)])
            .import(0, 1, &["ns"])
            .usage(&[]);
        assert!(used(&u, 2, "b"));
    }

    #[test]
    fn enum_members_are_tracked_apart_from_the_enum() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![export("E", ExportKind::Local, None, None)])
            .import(0, 1, &["E.A"])
            .usage(&[]);
        let e = ModuleId(1);
        assert!(u.is_used(e, "E"));
        assert!(u.is_member_used(e, "E", "A"));
        assert!(!u.is_member_used(e, "E", "B"));

        let (_, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![export("E", ExportKind::Local, None, None)])
            .import(0, 1, &["E.A", "E"])
            .usage(&[]);
        assert!(u.is_member_used(e, "E", "B"));
    }

    #[test]
    fn entry_modules_are_used_and_pass_it_on() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(
                0,
                vec![export("a", ExportKind::Reexport, Some(1), Some("a"))],
            )
            .exports(
                1,
                vec![
                    export("a", ExportKind::Local, None, None),
                    export("b", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &[])
            .usage(&[0]);
        assert!(used(&u, 0, "anything"));
        assert!(used(&u, 1, "a"));
        assert!(!used(&u, 1, "b"));
    }

    #[test]
    fn reexport_cycles_end() {
        let (_, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(1, vec![export("*", ExportKind::Star, Some(2), None)])
            .exports(
                2,
                vec![
                    export("*", ExportKind::Star, Some(1), None),
                    export("a", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["a", "missing"])
            .usage(&[]);
        assert!(used(&u, 2, "a"));
    }

    #[test]
    fn ignored_importers_use_nothing() {
        let f = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![export("a", ExportKind::Local, None, None)])
            .import(0, 1, &["a"]);
        let g = Graph::build(f.modules, f.edges);
        let u = export_usage(&g, &BitSet::new(2), &|m| m == ModuleId(0));
        assert!(!used(&u, 1, "a"));
    }
}
