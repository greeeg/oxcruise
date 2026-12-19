//! Which exports of which modules are used: one forward worklist over `(module, name)` marks.
//!
//! Knip walks up the importers once per export. Here every importing edge marks the names it
//! uses once, and a mark travels through re-exports to the module that really defines the
//! name. Each mark is set once, so the work is linear in marks and re-export cycles end.

use std::hash::Hasher as _;

use oxcruise_core::{ExportKind, Graph, ModuleId, ModuleKind, UsedNames};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use super::BitSet;

/// How the importers use one export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use<'a> {
    /// The export itself: any member may be read.
    Whole,
    /// Only these interned member ids are read (`E.A`, `ns.a`).
    Members(&'a [u32]),
}

/// Internal per-export usage storage: avoids allocating a `Vec` for single-member reads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotUse {
    Whole,
    Single(u32),
    Many(Vec<u32>),
}

impl SlotUse {
    #[inline]
    fn as_use(&self) -> Use<'_> {
        match self {
            SlotUse::Whole => Use::Whole,
            SlotUse::Single(id) => Use::Members(std::slice::from_ref(id)),
            SlotUse::Many(ids) => Use::Members(ids.as_slice()),
        }
    }

    #[inline]
    fn add_member(&mut self, member_id: u32, has_nested: bool) -> bool {
        match self {
            SlotUse::Whole => false,
            SlotUse::Single(existing) => {
                if *existing == member_id {
                    has_nested
                } else {
                    *self = SlotUse::Many(vec![*existing, member_id]);
                    true
                }
            }
            SlotUse::Many(set) => {
                if !set.contains(&member_id) {
                    set.push(member_id);
                    true
                } else {
                    has_nested
                }
            }
        }
    }
}

/// Compact per-module export usage: avoids allocating for modules with 0 or 1 used exports,
/// and avoids hash map overhead for small modules.
#[derive(Debug, Clone, Default)]
enum ModuleUse {
    #[default]
    Empty,
    One(u32, SlotUse),
    Small(Vec<(u32, SlotUse)>),
    Large(FxHashMap<u32, SlotUse>),
}

impl ModuleUse {
    const PROMOTE_AT: usize = 12;

    #[inline]
    fn get(&self, id: u32) -> Option<&SlotUse> {
        match self {
            ModuleUse::Empty => None,
            ModuleUse::One(k, v) => (*k == id).then_some(v),
            ModuleUse::Small(entries) => entries.iter().find(|(k, _)| *k == id).map(|(_, v)| v),
            ModuleUse::Large(map) => map.get(&id),
        }
    }

    #[inline]
    fn get_mut(&mut self, id: u32) -> Option<&mut SlotUse> {
        match self {
            ModuleUse::Empty => None,
            ModuleUse::One(k, v) => (*k == id).then_some(v),
            ModuleUse::Small(entries) => entries.iter_mut().find(|(k, _)| *k == id).map(|(_, v)| v),
            ModuleUse::Large(map) => map.get_mut(&id),
        }
    }

    fn insert(&mut self, id: u32, val: SlotUse) {
        match self {
            ModuleUse::Empty => *self = ModuleUse::One(id, val),
            ModuleUse::One(_, _) => {
                let ModuleUse::One(k, v) = std::mem::take(self) else {
                    unreachable!();
                };
                *self = ModuleUse::Small(vec![(k, v), (id, val)]);
            }
            ModuleUse::Small(entries) => {
                if entries.len() >= Self::PROMOTE_AT {
                    let mut map: FxHashMap<u32, SlotUse> =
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

/// Interned export and member names stored in one contiguous UTF-8 buffer with open-addressed
/// linear-probing lookup.
#[derive(Debug, Clone)]
struct NameTable {
    data: String,
    /// Byte offsets into `data`: `offsets[id]..offsets[id + 1]` is the UTF-8 slice for `id`.
    offsets: Vec<u32>,
    /// Open-addressed hash table storing `id + 1` (`0` = empty), power-of-two capacity.
    buckets: Vec<u32>,
}

impl Default for NameTable {
    fn default() -> Self {
        Self {
            data: String::new(),
            offsets: vec![0],
            buckets: Vec::new(),
        }
    }
}

impl NameTable {
    fn with_capacity(cap: usize) -> Self {
        if cap == 0 {
            return Self::default();
        }
        let bucket_cap = cap
            .saturating_mul(10)
            .div_ceil(7)
            .next_power_of_two()
            .max(16);
        let mut offsets = Vec::with_capacity(cap + 1);
        offsets.push(0);
        Self {
            data: String::with_capacity(cap.saturating_mul(16)),
            offsets,
            buckets: vec![0; bucket_cap],
        }
    }

    #[inline]
    fn hash_str(name: &str) -> usize {
        let mut h = FxHasher::default();
        h.write(name.as_bytes());
        h.finish() as usize
    }

    #[inline]
    fn get(&self, name: &str) -> Option<u32> {
        let len = self.buckets.len();
        if len == 0 {
            return None;
        }
        let mask = len - 1;
        let mut slot = Self::hash_str(name) & mask;
        loop {
            let entry = self.buckets[slot];
            if entry == 0 {
                return None;
            }
            let id = entry - 1;
            if self.resolve(id) == name {
                return Some(id);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let new_cap = (self.buckets.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut new_buckets = vec![0u32; new_cap];
        let count = self.offsets.len() - 1;
        for id in 0..count {
            let start = self.offsets[id] as usize;
            let end = self.offsets[id + 1] as usize;
            let mut slot = Self::hash_str(&self.data[start..end]) & mask;
            while new_buckets[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            new_buckets[slot] = (id as u32) + 1;
        }
        self.buckets = new_buckets;
    }

    fn intern(&mut self, name: &str) -> u32 {
        let hash = Self::hash_str(name);
        if !self.buckets.is_empty() {
            let mask = self.buckets.len() - 1;
            let mut slot = hash & mask;
            loop {
                let entry = self.buckets[slot];
                if entry == 0 {
                    let count = self.offsets.len() - 1;
                    if (count + 1) * 10 < self.buckets.len() * 7 {
                        let id = count as u32;
                        self.data.push_str(name);
                        self.offsets.push(self.data.len() as u32);
                        self.buckets[slot] = id + 1;
                        return id;
                    }
                    break;
                }
                let id = entry - 1;
                if self.resolve(id) == name {
                    return id;
                }
                slot = (slot + 1) & mask;
            }
        }
        self.grow();
        let count = self.offsets.len() - 1;
        let id = count as u32;
        self.data.push_str(name);
        self.offsets.push(self.data.len() as u32);
        let mask = self.buckets.len() - 1;
        let mut slot = hash & mask;
        while self.buckets[slot] != 0 {
            slot = (slot + 1) & mask;
        }
        self.buckets[slot] = id + 1;
        id
    }

    #[inline]
    fn resolve(&self, id: u32) -> &str {
        let i = id as usize;
        let start = self.offsets[i] as usize;
        let end = self.offsets[i + 1] as usize;
        &self.data[start..end]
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
    pub fn used_state(&self, m: ModuleId, name: &str) -> Option<Use<'_>> {
        if self.all.contains(m.idx()) {
            Some(Use::Whole)
        } else {
            let id = self.names.get(name)?;
            self.used[m.idx()].get(id).map(SlotUse::as_use)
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
    /// Known non-dotted export name id (no `split_once('.')` needed).
    SimpleName(ModuleId, u32),
    /// Dotted export name id (`E.A`, `ns.a`, etc.).
    DottedName(ModuleId, u32),
}

enum PendingMark {
    /// 1st hop already resolved in parallel: mark non-dotted `head_id` of target module `t`.
    DirectSimple(ModuleId, u32),
    /// 1st hop already resolved in parallel: mark all exports of target module `t`.
    All(ModuleId),
    /// Module `m` is `all` and has re-exports: expand its re-exports in Pass 2.
    ExpandAll(ModuleId),
    /// Fallback: expand non-dotted `head_id` of re-exporting module `m` in Pass 2.
    ExpandSimple(ModuleId, u32),
    /// Dotted name `full_id` of re-exporting module `m`: expand in Pass 2.
    ExpandDotted(ModuleId, u32),
}

struct Walk<'g> {
    g: &'g Graph,
    out: ExportUsage,
    has_reexports: BitSet,
    has_star: BitSet,
    seen: FxHashSet<(u32, u32)>,
    queue: Vec<Mark>,
    /// Reusable buffers for `Mark::DottedName` stepping and `{imported}.{rest}` formatting.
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

    /// Mark a known non-dotted export `head_id` of `m` as used.
    fn mark_simple_id(&mut self, m: ModuleId, head_id: u32) {
        let module = self.g.module(m);
        if module.kind != ModuleKind::Local || self.out.all.contains(m.idx()) {
            return;
        }
        let slot = &mut self.out.used[m.idx()];
        match slot.get_mut(head_id) {
            Some(SlotUse::Whole) => return,
            Some(used) => *used = SlotUse::Whole,
            None => slot.insert(head_id, SlotUse::Whole),
        }
        if !self.has_reexports.contains(m.idx()) {
            return;
        }
        let head = self.out.names.resolve(head_id);
        let declared = module.exports_named(head);
        let propagates = if declared.is_empty() {
            head != "default" && self.has_star.contains(m.idx())
        } else {
            declared.iter().any(|x| x.from.is_some())
        };
        if propagates {
            self.queue.push(Mark::SimpleName(m, head_id));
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
                Some(SlotUse::Whole) => return,
                Some(used) => *used = SlotUse::Whole,
                None => slot.insert(head_id, SlotUse::Whole),
            }
        } else {
            let (member, has_nested) = match rest.split_once('.') {
                Some((m, _)) => (m, true),
                None => (rest, false),
            };
            let member_id = self.out.names.intern(member);
            let slot = &mut self.out.used[m.idx()];
            match slot.get_mut(head_id) {
                Some(used) => {
                    if !used.add_member(member_id, has_nested) {
                        return;
                    }
                }
                None => {
                    slot.insert(head_id, SlotUse::Single(member_id));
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
            // `self.out.used[m]` already short-circuited duplicate `SlotUse::Whole` marks above,
            // so `self.seen` is only needed when the same name can arrive again before becoming Whole.
            self.queue.push(Mark::SimpleName(m, head_id));
        } else {
            let id = self.out.names.intern(name);
            if self.seen.insert((m.0, id)) {
                self.queue.push(Mark::DottedName(m, id));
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
            Mark::SimpleName(m, head_id) => {
                let module = g.module(m);
                let (is_default, declared) = {
                    let head = self.out.names.resolve(head_id);
                    (head == "default", module.exports_named(head))
                };
                if declared.is_empty() {
                    // not declared here: `export *` may supply it, except `default`
                    if !is_default {
                        for star in module.exports_named("*") {
                            if let Some(t) = star.from {
                                self.mark_simple_id(t, head_id);
                            }
                        }
                    }
                    return;
                }
                for x in declared {
                    let Some(t) = x.from else { continue };
                    match x.kind {
                        ExportKind::Reexport => match x.imported.as_deref() {
                            None => self.mark_simple_id(t, head_id),
                            Some(imp) if !imp.contains('.') => {
                                let tid = self.out.names.intern(imp);
                                self.mark_simple_id(t, tid);
                            }
                            Some(imp) => self.name(t, imp),
                        },
                        ExportKind::Namespace => self.all(t),
                        ExportKind::Local | ExportKind::Star => {}
                    }
                }
            }
            Mark::DottedName(m, id) => {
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
    export_usage_with_threshold(g, entries, ignore_importer, 512)
}

fn export_usage_with_threshold(
    g: &Graph,
    entries: &BitSet,
    ignore_importer: &(dyn Fn(ModuleId) -> bool + Sync),
    parallel_threshold: usize,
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
    if n < parallel_threshold {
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
    // Also intern 1st-hop re-export target names so Pass 1 can resolve them lock-free in parallel.
    for idx in has_reexports.iter() {
        for x in &g.module(ModuleId(idx as u32)).exports {
            if x.kind == ExportKind::Reexport
                && let Some(imported) = x.imported.as_deref()
            {
                names.intern(imported);
            }
        }
    }

    struct Phase1Chunk {
        all: Vec<u32>,
        marks: Vec<PendingMark>,
        seen: Vec<(u32, u32)>,
    }

    // Pass 1 (parallel per target `ModuleId`): scan `g.in_edge_ids(m)` with full L1 cache
    // locality, building each module's `ModuleUse` and resolving 1st-hop re-exports without
    // contention.
    let mut used: Vec<ModuleUse> = vec![ModuleUse::Empty; n];
    const CHUNK: usize = 512;
    let phase1_results: Vec<Phase1Chunk> = used
        .par_chunks_mut(CHUNK)
        .enumerate()
        .map(|(chunk_idx, used_slice)| {
            let base = chunk_idx * CHUNK;
            let mut local_all: Vec<u32> = vec![];
            let mut local_marks: Vec<PendingMark> = vec![];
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
                        local_marks.push(PendingMark::ExpandAll(m));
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
                                        Some(SlotUse::Whole) => false,
                                        Some(u) => {
                                            *u = SlotUse::Whole;
                                            true
                                        }
                                        None => {
                                            slot.insert(head_id, SlotUse::Whole);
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
                                        Some(u) => u.add_member(member_id, has_nested),
                                        None => {
                                            slot.insert(head_id, SlotUse::Single(member_id));
                                            true
                                        }
                                    }
                                };
                                if changed && is_reexport {
                                    let declared = module.exports_named(head);
                                    if rest.is_empty() {
                                        if declared.is_empty() {
                                            if head != "default" && has_star.contains(idx) {
                                                for star in module.exports_named("*") {
                                                    if let Some(t) = star.from {
                                                        local_marks.push(
                                                            PendingMark::DirectSimple(t, head_id),
                                                        );
                                                    }
                                                }
                                            }
                                        } else {
                                            for x in declared {
                                                let Some(t) = x.from else { continue };
                                                match x.kind {
                                                    ExportKind::Reexport => {
                                                        let target_id = match x.imported.as_deref()
                                                        {
                                                            None => Some(head_id),
                                                            Some(imp) if !imp.contains('.') => {
                                                                names.get(imp)
                                                            }
                                                            Some(_) => None,
                                                        };
                                                        if let Some(tid) = target_id {
                                                            local_marks.push(
                                                                PendingMark::DirectSimple(t, tid),
                                                            );
                                                        } else {
                                                            local_marks.push(
                                                                PendingMark::ExpandSimple(
                                                                    m, head_id,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                    ExportKind::Namespace => {
                                                        local_marks.push(PendingMark::All(t));
                                                    }
                                                    ExportKind::Local | ExportKind::Star => {}
                                                }
                                            }
                                        }
                                    } else {
                                        let propagates = if declared.is_empty() {
                                            head != "default" && has_star.contains(idx)
                                        } else {
                                            declared.iter().any(|x| x.from.is_some())
                                        };
                                        if propagates && let Some(full_id) = names.get(name) {
                                            local_seen.push((m.0, full_id));
                                            local_marks.push(PendingMark::ExpandDotted(m, full_id));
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
                        local_marks.push(PendingMark::ExpandAll(m));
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
    let mut seen: FxHashSet<(u32, u32)> = FxHashSet::default();
    for chunk in &phase1_results {
        for &m in &chunk.all {
            all.insert(m as usize);
        }
        for &pair in &chunk.seen {
            seen.insert(pair);
        }
    }

    // Pass 2 (sequential worklist over re-exporting modules only).
    let mut w = Walk {
        g,
        out: ExportUsage { all, names, used },
        has_reexports,
        has_star,
        seen,
        queue: Vec::new(),
        scratch: String::new(),
        reexport_buf: String::new(),
    };
    for chunk in phase1_results {
        for pending in chunk.marks {
            match pending {
                PendingMark::DirectSimple(t, tid) => w.mark_simple_id(t, tid),
                PendingMark::All(t) => w.all(t),
                PendingMark::ExpandAll(m) => w.queue.push(Mark::All(m)),
                PendingMark::ExpandSimple(m, head_id) => w.queue.push(Mark::SimpleName(m, head_id)),
                PendingMark::ExpandDotted(m, full_id) => w.queue.push(Mark::DottedName(m, full_id)),
            }
        }
    }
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
            tags: vec![],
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

    #[test]
    fn name_table_arena_growth_rehash_and_lookup() {
        let mut table = NameTable::default();
        assert_eq!(table.get("missing"), None);

        let mut expected: Vec<(String, u32)> = Vec::with_capacity(1505);
        for name in ["", "default", "αβγ", "ns.member.deep", "E.A"] {
            let id = table.intern(name);
            expected.push((name.to_string(), id));
        }
        for i in 0..1500 {
            let name = format!("export_symbol_{i:04}");
            let id = table.intern(&name);
            assert_eq!(id as usize, expected.len());
            expected.push((name, id));
        }
        // Re-interning every name must return the exact same id without growing.
        let count_before = table.offsets.len();
        for (name, id) in &expected {
            assert_eq!(table.get(name), Some(*id));
            assert_eq!(table.intern(name), *id);
            assert_eq!(table.resolve(*id), name.as_str());
        }
        assert_eq!(table.offsets.len(), count_before);
        assert_eq!(table.get("never_interned"), None);

        // Also check pre-sized table.
        let mut sized = NameTable::with_capacity(200);
        for i in 0..1200 {
            let name = format!("sym_{i}");
            let id = sized.intern(&name);
            assert_eq!(id, i as u32);
        }
        for i in 0..1200 {
            let name = format!("sym_{i}");
            assert_eq!(sized.get(&name), Some(i as u32));
            assert_eq!(sized.resolve(i as u32), name.as_str());
        }
    }

    #[test]
    fn slot_use_and_module_use_transitions() {
        let mut slot = SlotUse::Single(10);
        assert_eq!(slot.as_use(), Use::Members(&[10]));
        assert!(!slot.add_member(10, false));
        assert!(slot.add_member(10, true));
        assert_eq!(slot.as_use(), Use::Members(&[10]));
        assert!(slot.add_member(20, false));
        assert_eq!(slot.as_use(), Use::Members(&[10, 20]));
        assert!(!slot.add_member(20, false));
        assert!(slot.add_member(30, false));
        assert_eq!(slot.as_use(), Use::Members(&[10, 20, 30]));
        slot = SlotUse::Whole;
        assert!(!slot.add_member(40, true));
        assert_eq!(slot.as_use(), Use::Whole);

        let mut mu = ModuleUse::Empty;
        assert!(mu.get(0).is_none());
        mu.insert(0, SlotUse::Single(100));
        assert!(matches!(mu, ModuleUse::One(0, SlotUse::Single(100))));
        assert_eq!(mu.get(0), Some(&SlotUse::Single(100)));
        assert!(mu.get(1).is_none());

        mu.insert(1, SlotUse::Whole);
        assert!(matches!(mu, ModuleUse::Small(_)));
        assert_eq!(mu.get(0), Some(&SlotUse::Single(100)));
        assert_eq!(mu.get(1), Some(&SlotUse::Whole));

        for k in 2..20u32 {
            mu.insert(k, SlotUse::Single(k + 100));
        }
        assert!(matches!(mu, ModuleUse::Large(_)));
        assert_eq!(mu.get(0), Some(&SlotUse::Single(100)));
        assert_eq!(mu.get(1), Some(&SlotUse::Whole));
        for k in 2..20u32 {
            assert_eq!(mu.get(k), Some(&SlotUse::Single(k + 100)));
        }
        if let Some(v) = mu.get_mut(5) {
            *v = SlotUse::Whole;
        }
        assert_eq!(mu.get(5), Some(&SlotUse::Whole));
    }

    #[test]
    fn parallel_path_matches_sequential_on_large_graph() {
        // 640 modules (>= 512) exercising Pass 0, parallel 1st-hop Pass 1, and Pass 2.
        const N: usize = 640;
        let mut modules: Vec<Module> = (0..N)
            .map(|i| Module::new(format!("m{i:04}.ts"), ModuleKind::Local))
            .collect();
        let mut edges: Vec<Edge> = Vec::new();
        let mut add_edge = |from: usize, to: usize, used: UsedNames| {
            edges.push(Edge {
                from: ModuleId(from as u32),
                to: ModuleId(to as u32),
                specifier: format!("./m{to:04}"),
                kinds: DepKinds::IMPORT | DepKinds::LOCAL,
                module_system: ModuleSystem::Esm,
                loc: None,
                suppressed: vec![],
                used,
            });
        };

        // 0: entry point re-exporting from 1 (renamed) and 2 (star)
        modules[0].exports = vec![
            export("pubFn", ExportKind::Reexport, Some(1), Some("internalFn")),
            export("*", ExportKind::Star, Some(2), None),
        ];
        modules[1].exports = vec![
            export("internalFn", ExportKind::Local, None, None),
            export("unusedFn", ExportKind::Local, None, None),
        ];
        modules[2].exports = vec![export("starFromEntry", ExportKind::Local, None, None)];

        // 3..6: 3-hop re-export chain (3 -> 4 -> 5 -> 6) with rename + same-name + star
        modules[4].exports = vec![
            export("aliasA", ExportKind::Reexport, Some(5), Some("midA")),
            export("sameName", ExportKind::Reexport, Some(5), None),
            export("nsWhole", ExportKind::Namespace, Some(7), None),
            export("nsPart", ExportKind::Namespace, Some(8), None),
            export("*", ExportKind::Star, Some(9), None),
            export("shadowed", ExportKind::Local, None, None),
        ];
        modules[5].exports = vec![
            export("midA", ExportKind::Reexport, Some(6), Some("leafA")),
            export("sameName", ExportKind::Reexport, Some(6), None),
        ];
        modules[6].exports = vec![
            export("leafA", ExportKind::Local, None, None),
            export("sameName", ExportKind::Local, None, None),
            export("deadLeaf", ExportKind::Local, None, None),
        ];
        modules[7].exports = vec![
            export("nsAll1", ExportKind::Local, None, None),
            export("nsAll2", ExportKind::Local, None, None),
        ];
        modules[8].exports = vec![
            export("picked", ExportKind::Local, None, None),
            export("skipped", ExportKind::Local, None, None),
            export("E", ExportKind::Local, None, None),
        ];
        modules[9].exports = vec![
            export("viaStar", ExportKind::Local, None, None),
            export("shadowed", ExportKind::Local, None, None),
            export("default", ExportKind::Local, None, None),
        ];
        add_edge(
            3,
            4,
            UsedNames::Names(
                [
                    "aliasA".into(),
                    "sameName".into(),
                    "nsWhole".into(),
                    "nsPart.picked".into(),
                    "nsPart.E.One".into(),
                    "viaStar".into(),
                    "shadowed".into(),
                    "default".into(),
                ]
                .into(),
            ),
        );

        // 10 <-> 11 re-export cycle
        modules[10].exports = vec![export("*", ExportKind::Star, Some(11), None)];
        modules[11].exports = vec![
            export("*", ExportKind::Star, Some(10), None),
            export("cyclicOk", ExportKind::Local, None, None),
        ];
        add_edge(
            12,
            10,
            UsedNames::Names(["cyclicOk".into(), "nope".into()].into()),
        );

        // 13: module with > 12 used exports (ModuleUse::Large) + enum members (Single & Many & Whole)
        modules[13].exports = (0..18)
            .map(|k| export(&format!("e{k}"), ExportKind::Local, None, None))
            .chain([
                export("EnumSingle", ExportKind::Local, None, None),
                export("EnumMany", ExportKind::Local, None, None),
                export("EnumWhole", ExportKind::Local, None, None),
            ])
            .collect();
        let mut names13: Vec<_> = (0..16).map(|k| format!("e{k}").into()).collect();
        names13.extend([
            "EnumSingle.A".into(),
            "EnumMany.A".into(),
            "EnumMany.B".into(),
            "EnumWhole.A".into(),
            "EnumWhole".into(),
        ]);
        add_edge(14, 13, UsedNames::Names(names13.into()));

        // 15: ignored importer should contribute nothing to 16
        modules[16].exports = vec![export("onlyTestUses", ExportKind::Local, None, None)];
        add_edge(15, 16, UsedNames::Names(["onlyTestUses".into()].into()));

        // 20..640: fan-out barrels and leaves to exercise parallel chunks
        for i in (20..N).step_by(2) {
            let leaf = i + 1;
            modules[i].exports = vec![
                export("f", ExportKind::Reexport, Some(leaf as u32), Some("g")),
                export("E", ExportKind::Reexport, Some(leaf as u32), None),
            ];
            modules[leaf].exports = vec![
                export("g", ExportKind::Local, None, None),
                export("E", ExportKind::Local, None, None),
                export("unused", ExportKind::Local, None, None),
            ];
            add_edge(0, i, UsedNames::Names(["f".into(), "E.Used".into()].into()));
        }

        let g = Graph::build(modules, edges);
        let mut entries = BitSet::new(g.module_count());
        entries.insert(0);
        let ignore = |m: ModuleId| m == ModuleId(15);

        let seq = export_usage_with_threshold(&g, &entries, &ignore, usize::MAX);
        let par = export_usage_with_threshold(&g, &entries, &ignore, 512);

        // Verify exact equivalence across every module, export, and member.
        for m in g.module_ids() {
            assert_eq!(
                seq.all.contains(m.idx()),
                par.all.contains(m.idx()),
                "all mismatch for module {}",
                g.module(m).path
            );
            for x in &g.module(m).exports {
                if x.kind == ExportKind::Star {
                    continue;
                }
                assert_eq!(
                    seq.is_used(m, &x.name),
                    par.is_used(m, &x.name),
                    "is_used mismatch for {}::{}",
                    g.module(m).path,
                    x.name
                );
                let norm = |u: &ExportUsage| -> Option<Vec<String>> {
                    match u.used_state(m, &x.name) {
                        None => None,
                        Some(Use::Whole) => Some(vec!["*".into()]),
                        Some(Use::Members(ids)) => {
                            let mut v: Vec<String> = ids
                                .iter()
                                .map(|&id| u.member_name(id).to_string())
                                .collect();
                            v.sort();
                            Some(v)
                        }
                    }
                };
                assert_eq!(
                    norm(&seq),
                    norm(&par),
                    "used_state mismatch for {}::{}",
                    g.module(m).path,
                    x.name
                );
            }
        }

        // Spot-check key semantics on `par`.
        assert!(par.is_used(ModuleId(1), "internalFn"));
        assert!(!par.is_used(ModuleId(1), "unusedFn"));
        assert!(par.is_used(ModuleId(2), "starFromEntry"));
        assert!(par.is_used(ModuleId(6), "leafA"));
        assert!(par.is_used(ModuleId(6), "sameName"));
        assert!(!par.is_used(ModuleId(6), "deadLeaf"));
        assert!(par.is_used(ModuleId(7), "nsAll1"));
        assert!(par.is_used(ModuleId(7), "nsAll2"));
        assert!(par.is_used(ModuleId(8), "picked"));
        assert!(!par.is_used(ModuleId(8), "skipped"));
        assert!(par.is_member_used(ModuleId(8), "E", "One"));
        assert!(!par.is_member_used(ModuleId(8), "E", "Two"));
        assert!(par.is_used(ModuleId(9), "viaStar"));
        assert!(!par.is_used(ModuleId(9), "shadowed"));
        assert!(!par.is_used(ModuleId(9), "default"));
        assert!(par.is_used(ModuleId(11), "cyclicOk"));
        assert!(par.is_member_used(ModuleId(13), "EnumSingle", "A"));
        assert!(!par.is_member_used(ModuleId(13), "EnumSingle", "B"));
        assert!(par.is_member_used(ModuleId(13), "EnumMany", "A"));
        assert!(par.is_member_used(ModuleId(13), "EnumMany", "B"));
        assert!(!par.is_member_used(ModuleId(13), "EnumMany", "C"));
        assert!(par.is_member_used(ModuleId(13), "EnumWhole", "Any"));
        assert!(!par.is_used(ModuleId(16), "onlyTestUses"));
        assert!(par.is_used(ModuleId(21), "g"));
        assert!(par.is_member_used(ModuleId(21), "E", "Used"));
        assert!(!par.is_member_used(ModuleId(21), "E", "Other"));
        assert!(!par.is_used(ModuleId(21), "unused"));
    }
}
