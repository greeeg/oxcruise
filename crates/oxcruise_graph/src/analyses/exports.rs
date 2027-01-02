//! Which exports of which modules are used: one forward worklist over `(module, export)` marks.
//!
//! Knip walks up the importers once per export. Here every importing edge marks the names it
//! uses once, and a mark travels through re-exports to the module that really defines the
//! name. Each mark is set once, so the work is linear in marks and re-export cycles end.

use std::hash::Hasher as _;
use std::sync::atomic::{AtomicU64, Ordering};

use oxcruise_core::{Export, ExportKind, Graph, ModuleId, ModuleKind, UsedNames};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use super::BitSet;

const FLAG_REEXPORT: u8 = 1;
const FLAG_STAR: u8 = 2;

/// How the importers use one export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use<'a> {
    /// The export itself: any member may be read.
    Whole,
    /// Only these interned member ids are read (`E.A`, `ns.a`).
    Members(&'a [u32]),
}

/// Internal per-export partial member usage storage (only populated when NOT `Whole`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotMembers {
    Single(u32),
    Many(Vec<u32>),
}

impl SlotMembers {
    #[inline]
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Single(id) => std::slice::from_ref(id),
            Self::Many(ids) => ids.as_slice(),
        }
    }

    #[inline]
    fn add_member(&mut self, member_id: u32, has_nested: bool) -> bool {
        match self {
            Self::Single(existing) => {
                if *existing == member_id {
                    has_nested
                } else {
                    *self = Self::Many(vec![*existing, member_id]);
                    true
                }
            }
            Self::Many(set) => {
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

/// Interned names stored in one contiguous UTF-8 buffer with open-addressed linear-probing lookup.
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
    #[cfg(test)]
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

/// Find the contiguous index range `start..end` of exports matching `name` in a sorted
/// `Module::exports` slice, trimming any `ExportKind::Star` entries at the ends and returning
/// `None` if no non-star export matches.
/// Whether `path` is a single-file component or MDX page that implicitly exports a component as
/// `default` even when its script block has no `export default`.
#[inline]
fn is_implicit_default_component(path: &str) -> bool {
    matches!(
        path.rsplit_once('.').map(|(_, ext)| ext),
        Some("vue" | "svelte" | "astro" | "mdx")
    )
}

#[inline]
fn find_export_range(exports: &[Export], name: &str) -> Option<(usize, usize)> {
    if exports.is_empty() {
        return None;
    }
    let mut start = if exports.len() <= 4 {
        exports.iter().position(|e| e.name.as_str() >= name)?
    } else {
        exports.partition_point(|e| e.name.as_str() < name)
    };
    if start >= exports.len() || exports[start].name.as_str() != name {
        return None;
    }
    let mut end = start + 1;
    while end < exports.len() && exports[end].name.as_str() == name {
        end += 1;
    }
    if name == "*" {
        while start < end && exports[start].kind == ExportKind::Star {
            start += 1;
        }
        while end > start && exports[end - 1].kind == ExportKind::Star {
            end -= 1;
        }
        if start == end {
            return None;
        }
    }
    Some((start, end))
}

#[inline]
fn split_dot(s: &str) -> Option<(&str, &str)> {
    let pos = s.as_bytes().iter().position(|&b| b == b'.')?;
    Some((&s[..pos], &s[pos + 1..]))
}

#[inline]
fn name_slot_32(s: &str) -> usize {
    let b = s.as_bytes();
    let len = b.len();
    if len == 0 {
        return 0;
    }
    let h = len.wrapping_mul(31)
        ^ (b[0] as usize)
        ^ ((b[len - 1] as usize) << 2)
        ^ ((b[len >> 1] as usize) << 4);
    (h ^ (h >> 5)) & 31
}

#[inline]
fn atomic_bit_set(words: &[AtomicU64], idx: usize) -> bool {
    let word = &words[idx / 64];
    let mask = 1u64 << (idx % 64);
    if (word.load(Ordering::Relaxed) & mask) != 0 {
        return false;
    }
    (word.fetch_or(mask, Ordering::Relaxed) & mask) == 0
}

#[derive(Debug, Clone)]
pub struct ExportUsage {
    /// Modules every export of which is used (entry points and `import *` users).
    pub all: BitSet,
    /// CSR offsets into `used_whole`: module `m` owns global export indices
    /// `export_offsets[m.idx()]..export_offsets[m.idx() + 1]`.
    export_offsets: Vec<u32>,
    /// Bit `e_idx` is set if export `e_idx` is used as a whole (`Use::Whole`).
    used_whole: BitSet,
    /// Sparse partial member reads (`Use::Members`), keyed by global export index `e_idx`.
    /// Populated only for exports with partial member reads, never for `Whole`.
    members: FxHashMap<u32, SlotMembers>,
    /// Interned member names after `.` (e.g., `"A"` from `E.A`), never top-level export names.
    member_names: NameTable,
}

impl ExportUsage {
    /// Nothing is used (for graphs without symbols that still need an answer).
    pub fn empty(modules: usize) -> Self {
        Self {
            all: BitSet::new(modules),
            export_offsets: vec![0; modules + 1],
            used_whole: BitSet::new(0),
            members: FxHashMap::default(),
            member_names: NameTable::default(),
        }
    }

    /// O(1) check whether export `export_idx` of module `m` is used (whole or any member).
    #[inline]
    pub fn is_export_used(&self, m: ModuleId, export_idx: usize) -> bool {
        if self.all.contains(m.idx()) {
            return true;
        }
        let start = self.export_offsets[m.idx()];
        let end = self.export_offsets[m.idx() + 1];
        let Some(e_idx) = start.checked_add(export_idx as u32).filter(|&i| i < end) else {
            return false;
        };
        self.used_whole.contains(e_idx as usize)
            || (!self.members.is_empty() && self.members.contains_key(&e_idx))
    }

    /// O(1) lookup of how export `export_idx` of module `m` is used, or `None` if unused.
    #[inline]
    pub fn export_use(&self, m: ModuleId, export_idx: usize) -> Option<Use<'_>> {
        if self.all.contains(m.idx()) {
            return Some(Use::Whole);
        }
        let start = self.export_offsets[m.idx()];
        let end = self.export_offsets[m.idx() + 1];
        let e_idx = start.checked_add(export_idx as u32).filter(|&i| i < end)?;
        if self.used_whole.contains(e_idx as usize) {
            Some(Use::Whole)
        } else if !self.members.is_empty() {
            self.members.get(&e_idx).map(|s| Use::Members(s.as_slice()))
        } else {
            None
        }
    }

    /// Whether export `name` of module `m` is used (looks up `name` in `g.module(m).exports`).
    pub fn is_used(&self, g: &Graph, m: ModuleId, name: &str) -> bool {
        if self.all.contains(m.idx()) {
            return true;
        }
        let Some((start, _end)) = find_export_range(&g.module(m).exports, name) else {
            return false;
        };
        self.is_export_used(m, start)
    }

    /// How export `name` of module `m` is used, or `None` if unused.
    pub fn used_state(&self, g: &Graph, m: ModuleId, name: &str) -> Option<Use<'_>> {
        if self.all.contains(m.idx()) {
            return Some(Use::Whole);
        }
        let (start, _end) = find_export_range(&g.module(m).exports, name)?;
        self.export_use(m, start)
    }

    /// Resolve an interned member id from [`Use::Members`] back to its string name.
    pub fn member_name(&self, id: u32) -> &str {
        self.member_names.resolve(id)
    }

    /// Whether `member` is present in an interned [`Use::Members`] slice.
    pub fn contains_member(&self, members: &[u32], member: &str) -> bool {
        self.member_names
            .get(member)
            .is_some_and(|id| members.contains(&id))
    }

    /// Whether member `member` of export `name` is read. Members of an export that is used as a
    /// whole count as read.
    pub fn is_member_used(&self, g: &Graph, m: ModuleId, name: &str, member: &str) -> bool {
        self.all.contains(m.idx())
            || match self.used_state(g, m, name) {
                Some(Use::Whole) => true,
                Some(Use::Members(ids)) => self.contains_member(ids, member),
                None => false,
            }
    }
}

#[derive(Clone, Copy)]
enum Mark {
    All(ModuleId),
    /// Expand a single declared export `export_idx` of `m` (whose `from.is_some()`).
    ExpandExport(ModuleId, u32),
    /// Forward a non-dotted name (interned in `Walk::forward_names`) through `m`'s `export *`.
    StarSimple(ModuleId, u32),
    /// Forward a dotted name (interned in `Walk::forward_names`) through `m`'s re-exports / `export *`.
    Dotted(ModuleId, u32),
}

enum PendingMark<'g> {
    /// Mark `all(t)` in Pass 2.
    All(ModuleId),
    /// Module `m` is `all` and has re-exports: expand its re-exports in Pass 2.
    ExpandAll(ModuleId),
    /// Expand declared export `ei` of `m` (whose `from.is_some()`) in Pass 2.
    ExpandExport(ModuleId, u32),
    /// Forward non-dotted `head` through `m`'s `export *` in Pass 2.
    StarSimple(ModuleId, &'g str),
    /// Process dotted `name` on `m` in Pass 2 (member tracking + optional forwarding).
    Dotted(ModuleId, &'g str),
}

struct Walk<'g> {
    g: &'g Graph,
    out: ExportUsage,
    mod_flags: Vec<u8>,
    /// Temporary interner for `export *` and dotted re-export cycle tracking (dropped after walk).
    forward_names: NameTable,
    seen_forward: FxHashSet<(u32, u32)>,
    queue: Vec<Mark>,
    /// Reusable buffers for `Mark::StarSimple` / `Mark::Dotted` stepping and `{imported}.{rest}` formatting.
    scratch: String,
    reexport_buf: String,
}

impl Walk<'_> {
    fn all(&mut self, m: ModuleId) {
        if self.g.module(m).kind == ModuleKind::Local
            && self.out.all.insert(m.idx())
            && (self.mod_flags[m.idx()] & FLAG_REEXPORT) != 0
        {
            self.queue.push(Mark::All(m));
        }
    }

    /// Mark a known non-dotted export `head` of `m` as used.
    fn mark_simple(&mut self, m: ModuleId, head: &str) {
        let module = self.g.module(m);
        if module.kind != ModuleKind::Local || self.out.all.contains(m.idx()) {
            return;
        }
        let flags = self.mod_flags[m.idx()];
        if let Some((start, end)) = find_export_range(&module.exports, head) {
            let base = self.out.export_offsets[m.idx()] as usize;
            let is_reexport = (flags & FLAG_REEXPORT) != 0;
            for (offset, x) in module.exports[start..end].iter().enumerate() {
                if x.kind == ExportKind::Star {
                    continue;
                }
                let ei = start + offset;
                let e_idx = base + ei;
                if self.out.used_whole.insert(e_idx) {
                    if !self.out.members.is_empty() {
                        self.out.members.remove(&(e_idx as u32));
                    }
                    if is_reexport && x.from.is_some() {
                        self.queue.push(Mark::ExpandExport(m, ei as u32));
                    }
                }
            }
        } else if head != "default" && (flags & FLAG_STAR) != 0 {
            let id = self.forward_names.intern(head);
            if self.seen_forward.insert((m.0, id)) {
                self.queue.push(Mark::StarSimple(m, id));
            }
        }
    }

    /// Mark a dotted name (`export.member...`) of `m` as used.
    fn mark_dotted(&mut self, m: ModuleId, full: &str, head: &str, rest: &str) {
        let module = self.g.module(m);
        if module.kind != ModuleKind::Local || self.out.all.contains(m.idx()) {
            return;
        }
        let flags = self.mod_flags[m.idx()];
        if let Some((start, end)) = find_export_range(&module.exports, head) {
            let (member, has_nested) = match split_dot(rest) {
                Some((mem, _)) => (mem, true),
                None => (rest, false),
            };
            let base = self.out.export_offsets[m.idx()] as usize;
            let is_reexport = (flags & FLAG_REEXPORT) != 0;
            let mut any_changed = false;
            let mut any_reexport = false;
            let mut member_id: Option<u32> = None;
            for (offset, x) in module.exports[start..end].iter().enumerate() {
                if x.kind == ExportKind::Star {
                    continue;
                }
                let ei = start + offset;
                let e_idx = base + ei;
                if self.out.used_whole.contains(e_idx) {
                    continue;
                }
                let mid = *member_id.get_or_insert_with(|| self.out.member_names.intern(member));
                let changed = match self.out.members.entry(e_idx as u32) {
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        o.get_mut().add_member(mid, has_nested)
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(SlotMembers::Single(mid));
                        true
                    }
                };
                if changed {
                    any_changed = true;
                    if is_reexport && x.from.is_some() {
                        any_reexport = true;
                    }
                }
            }
            if any_changed && any_reexport {
                let id = self.forward_names.intern(full);
                if self.seen_forward.insert((m.0, id)) {
                    self.queue.push(Mark::Dotted(m, id));
                }
            }
        } else if head == "default" {
            // Default import of a module without a default export (e.g. CJS interop
            // `import lib from './lib.cjs'; lib.foo()`): credit the accessed member directly.
            if !is_implicit_default_component(&module.path) {
                self.mark_name(m, rest);
            }
        } else if (flags & FLAG_STAR) != 0 {
            let id = self.forward_names.intern(full);
            if self.seen_forward.insert((m.0, id)) {
                self.queue.push(Mark::Dotted(m, id));
            }
        }
    }

    /// Mark `name` (`export` or `export.member`) of `m` as used.
    #[inline]
    fn mark_name(&mut self, m: ModuleId, name: &str) {
        match split_dot(name) {
            None => self.mark_simple(m, name),
            Some((head, rest)) => self.mark_dotted(m, name, head, rest),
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
                            self.mark_simple(t, imported);
                        }
                        ExportKind::Namespace | ExportKind::Star => self.all(t),
                        ExportKind::Local => {}
                    }
                }
            }
            Mark::ExpandExport(m, ei) => {
                let x = &g.module(m).exports[ei as usize];
                let Some(t) = x.from else { return };
                match x.kind {
                    ExportKind::Reexport => {
                        let imported = x.imported.as_deref().unwrap_or(&x.name);
                        self.mark_simple(t, imported);
                    }
                    ExportKind::Namespace => self.all(t),
                    ExportKind::Local | ExportKind::Star => {}
                }
            }
            Mark::StarSimple(m, id) => {
                let mut scratch = std::mem::take(&mut self.scratch);
                scratch.clear();
                scratch.push_str(self.forward_names.resolve(id));
                for star in g.module(m).exports_named("*") {
                    if star.kind == ExportKind::Star
                        && let Some(t) = star.from
                    {
                        self.mark_simple(t, &scratch);
                    }
                }
                self.scratch = scratch;
            }
            Mark::Dotted(m, id) => {
                let mut scratch = std::mem::take(&mut self.scratch);
                scratch.clear();
                scratch.push_str(self.forward_names.resolve(id));
                let (head, rest) = split_dot(&scratch).unwrap_or((&scratch, ""));
                let module = g.module(m);
                let Some((start, end)) = find_export_range(&module.exports, head) else {
                    // not declared here: `export *` may supply it, except `default`
                    if head != "default" {
                        for star in module.exports_named("*") {
                            if star.kind == ExportKind::Star
                                && let Some(t) = star.from
                            {
                                self.mark_name(t, &scratch);
                            }
                        }
                    }
                    self.scratch = scratch;
                    return;
                };
                for x in &module.exports[start..end] {
                    let Some(t) = x.from else { continue };
                    match x.kind {
                        ExportKind::Reexport => {
                            let imported = x.imported.as_deref().unwrap_or(head);
                            // ES2022 string-literal export names containing `.` (e.g. `"x.y"`)
                            // cannot be joined with `.rest` without mis-splitting or growing
                            // unboundedly across cyclic re-exports; mark the whole export used.
                            if rest.is_empty()
                                || imported.contains('.')
                                || rest.bytes().filter(|&b| b == b'.').count() >= 8
                            {
                                self.mark_simple(t, imported);
                            } else {
                                let mut buf = std::mem::take(&mut self.reexport_buf);
                                buf.clear();
                                buf.push_str(imported);
                                buf.push('.');
                                buf.push_str(rest);
                                self.mark_name(t, &buf);
                                self.reexport_buf = buf;
                            }
                        }
                        ExportKind::Namespace if rest.is_empty() => self.all(t),
                        ExportKind::Namespace => self.mark_name(t, rest),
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
    let mut export_offsets = Vec::with_capacity(n + 1);
    let mut total_exports: u32 = 0;
    export_offsets.push(0);
    for m in g.modules() {
        total_exports += m.exports.len() as u32;
        export_offsets.push(total_exports);
    }

    let compute_mod_flag = |m: &oxcruise_core::Module| -> u8 {
        if m.kind != ModuleKind::Local {
            return 0;
        }
        let mut f = 0u8;
        for x in &m.exports {
            if x.from.is_some() {
                f |= FLAG_REEXPORT;
                if x.kind == ExportKind::Star {
                    f |= FLAG_STAR;
                    break;
                }
            }
        }
        f
    };

    // Small graphs run sequentially with zero rayon overhead.
    if n < parallel_threshold {
        let mod_flags: Vec<u8> = g.modules().iter().map(compute_mod_flag).collect();
        let mut w = Walk {
            g,
            out: ExportUsage {
                all: BitSet::new(n),
                export_offsets,
                used_whole: BitSet::new(total_exports as usize),
                members: FxHashMap::default(),
                member_names: NameTable::default(),
            },
            mod_flags,
            forward_names: NameTable::default(),
            seen_forward: FxHashSet::default(),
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
                        w.mark_name(e.to, name);
                    }
                }
            }
        }
        while let Some(mark) = w.queue.pop() {
            w.step(mark);
        }
        return w.out;
    }

    // Compute per-module re-export/star flags in parallel so we don't scan all `Export` buffers
    // single-threaded on large graphs.
    let mod_flags: Vec<u8> = g.modules().par_iter().map(compute_mod_flag).collect();

    struct Phase1Chunk<'g> {
        all: Vec<u32>,
        /// Deduplicated `(global_export_idx, member_name)` pairs for local (non-reexport) dotted
        /// reads, avoiding re-splitting and re-searching `module.exports` single-threaded in Pass 2.
        local_members: Vec<(u32, &'g str)>,
        marks: Vec<PendingMark<'g>>,
    }

    // Pass 1 (parallel per target `ModuleId`): scan `g.in_edge_ids(m)` and set bits directly in
    // the L1-sized `AtomicU64` bitset, resolving 1st-hop simple re-exports and deduplicating local
    // dotted member reads in parallel.
    let word_count = (total_exports as usize).div_ceil(64);
    let used_whole_atomic: Vec<AtomicU64> = (0..word_count).map(|_| AtomicU64::new(0)).collect();

    const CHUNK: usize = 512;
    let num_chunks = n.div_ceil(CHUNK);
    let phase1_results: Vec<Phase1Chunk<'_>> = (0..num_chunks)
        .into_par_iter()
        .map(|chunk_idx| {
            let start_m = chunk_idx * CHUNK;
            let end_m = (start_m + CHUNK).min(n);
            let mut local_all: Vec<u32> = vec![];
            let mut local_members: Vec<(u32, &str)> = vec![];
            let mut local_marks: Vec<PendingMark<'_>> = vec![];
            let mut mod_members: Vec<(u32, &str)> = vec![];
            let mut mod_members_set: FxHashSet<(u32, &str)> = FxHashSet::default();
            let mut seen_names: [&str; 32] = [""; 32];
            for idx in start_m..end_m {
                let m = ModuleId(idx as u32);
                let module = g.module(m);
                if module.kind != ModuleKind::Local {
                    continue;
                }
                let flags = mod_flags[idx];
                let is_reexport = (flags & FLAG_REEXPORT) != 0;
                if entries.contains(idx) {
                    local_all.push(m.0);
                    if is_reexport {
                        local_marks.push(PendingMark::ExpandAll(m));
                    }
                    continue;
                }
                let base = export_offsets[idx] as usize;
                let in_eids = g.in_edge_ids(m);
                let in_srcs = g.in_sources(m);
                let use_seen = in_eids.len() >= 2;
                let mut seen_mask = 0u32;
                let mut is_all = false;
                mod_members.clear();
                if !mod_members_set.is_empty() {
                    mod_members_set.clear();
                }
                for (&eid, &from) in in_eids.iter().zip(in_srcs) {
                    if ignore_importer(from) {
                        continue;
                    }
                    let e = g.edge(eid);
                    match &e.used {
                        UsedNames::All => {
                            is_all = true;
                            break;
                        }
                        UsedNames::Names(used_names) => {
                            for raw in used_names.iter() {
                                let name: &str = raw;
                                if use_seen {
                                    let slot = name_slot_32(name);
                                    let bit = 1u32 << slot;
                                    if (seen_mask & bit) != 0 && seen_names[slot] == name {
                                        continue;
                                    }
                                    seen_mask |= bit;
                                    seen_names[slot] = name;
                                }
                                match split_dot(name) {
                                    None => {
                                        if let Some((start, end)) =
                                            find_export_range(&module.exports, name)
                                        {
                                            for (offset, x) in
                                                module.exports[start..end].iter().enumerate()
                                            {
                                                if x.kind == ExportKind::Star {
                                                    continue;
                                                }
                                                let ei = start + offset;
                                                if atomic_bit_set(&used_whole_atomic, base + ei)
                                                    && is_reexport
                                                    && let Some(t) = x.from
                                                {
                                                    match x.kind {
                                                        ExportKind::Reexport => {
                                                            let imp = x
                                                                .imported
                                                                .as_deref()
                                                                .unwrap_or(&x.name);
                                                            if !imp.as_bytes().contains(&b'.') {
                                                                let tm = g.module(t);
                                                                if tm.kind == ModuleKind::Local {
                                                                    if let Some((ts, te)) =
                                                                        find_export_range(
                                                                            &tm.exports,
                                                                            imp,
                                                                        )
                                                                    {
                                                                        let tbase = export_offsets
                                                                            [t.idx()]
                                                                            as usize;
                                                                        let t_reexport =
                                                                            (mod_flags[t.idx()]
                                                                                & FLAG_REEXPORT)
                                                                                != 0;
                                                                        for (toff, tx) in tm.exports
                                                                            [ts..te]
                                                                            .iter()
                                                                            .enumerate()
                                                                        {
                                                                            if tx.kind
                                                                                == ExportKind::Star
                                                                            {
                                                                                continue;
                                                                            }
                                                                            let tei = ts + toff;
                                                                            if atomic_bit_set(
                                                                                &used_whole_atomic,
                                                                                tbase + tei,
                                                                            ) && t_reexport
                                                                                && tx
                                                                                    .from
                                                                                    .is_some()
                                                                            {
                                                                                local_marks.push(
                                                                                    PendingMark::ExpandExport(
                                                                                        t,
                                                                                        tei as u32,
                                                                                    ),
                                                                                );
                                                                            }
                                                                        }
                                                                    } else if imp != "default"
                                                                        && (mod_flags[t.idx()]
                                                                            & FLAG_STAR)
                                                                            != 0
                                                                    {
                                                                        local_marks.push(
                                                                            PendingMark::StarSimple(
                                                                                t, imp,
                                                                            ),
                                                                        );
                                                                    }
                                                                }
                                                            } else {
                                                                local_marks.push(
                                                                    PendingMark::Dotted(t, imp),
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
                                        } else if name != "default" && (flags & FLAG_STAR) != 0 {
                                            local_marks.push(PendingMark::StarSimple(m, name));
                                        }
                                    }
                                    Some((head, rest)) => {
                                        if let Some((start, end)) =
                                            find_export_range(&module.exports, head)
                                        {
                                            let member =
                                                split_dot(rest).map_or(rest, |(mem, _)| mem);
                                            let mut needs_reexport_forward = false;
                                            for (offset, x) in
                                                module.exports[start..end].iter().enumerate()
                                            {
                                                if x.kind == ExportKind::Star {
                                                    continue;
                                                }
                                                let e_idx = base + start + offset;
                                                if (used_whole_atomic[e_idx / 64]
                                                    .load(Ordering::Relaxed)
                                                    & (1u64 << (e_idx % 64)))
                                                    != 0
                                                {
                                                    continue;
                                                }
                                                if is_reexport && x.from.is_some() {
                                                    needs_reexport_forward = true;
                                                } else {
                                                    let key = (e_idx as u32, member);
                                                    let is_new = if !mod_members_set.is_empty() {
                                                        mod_members_set.insert(key)
                                                    } else if mod_members.len() >= 16 {
                                                        mod_members_set
                                                            .extend(mod_members.iter().copied());
                                                        mod_members_set.insert(key)
                                                    } else {
                                                        !mod_members.contains(&key)
                                                    };
                                                    if is_new {
                                                        mod_members.push(key);
                                                    }
                                                }
                                            }
                                            if needs_reexport_forward {
                                                local_marks.push(PendingMark::Dotted(m, name));
                                            }
                                        } else if head == "default" {
                                            if !is_implicit_default_component(&module.path) {
                                                local_marks.push(PendingMark::Dotted(m, rest));
                                            }
                                        } else if (flags & FLAG_STAR) != 0 {
                                            local_marks.push(PendingMark::Dotted(m, name));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if is_all {
                    local_all.push(m.0);
                    if is_reexport {
                        local_marks.push(PendingMark::ExpandAll(m));
                    }
                } else if !mod_members.is_empty() {
                    local_members.extend_from_slice(&mod_members);
                }
            }
            Phase1Chunk {
                all: local_all,
                local_members,
                marks: local_marks,
            }
        })
        .collect();

    let used_whole_words: Vec<u64> = used_whole_atomic
        .into_iter()
        .map(AtomicU64::into_inner)
        .collect();
    let used_whole = BitSet::from_words(total_exports as usize, used_whole_words);
    let mut all = BitSet::new(n);
    let mut total_local_members = 0usize;
    for chunk in &phase1_results {
        total_local_members += chunk.local_members.len();
        for &m in &chunk.all {
            all.insert(m as usize);
        }
    }

    // Pass 2 (sequential worklist over deferred re-exports, `export *`, and sparse member reads).
    let mut w = Walk {
        g,
        out: ExportUsage {
            all,
            export_offsets,
            used_whole,
            members: FxHashMap::with_capacity_and_hasher(total_local_members, Default::default()),
            member_names: NameTable::default(),
        },
        mod_flags,
        forward_names: NameTable::default(),
        seen_forward: FxHashSet::default(),
        queue: Vec::new(),
        scratch: String::new(),
        reexport_buf: String::new(),
    };
    let mut last_member: Option<(&str, u32)> = None;
    for chunk in phase1_results {
        for (e_idx, member) in chunk.local_members {
            if w.out.used_whole.contains(e_idx as usize) {
                continue;
            }
            let mid = match last_member {
                Some((prev, id)) if prev == member => id,
                _ => {
                    let id = w.out.member_names.intern(member);
                    last_member = Some((member, id));
                    id
                }
            };
            match w.out.members.entry(e_idx) {
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    o.get_mut().add_member(mid, false);
                }
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(SlotMembers::Single(mid));
                }
            }
        }
        for pending in chunk.marks {
            match pending {
                PendingMark::All(t) => w.all(t),
                PendingMark::ExpandAll(m) => w.queue.push(Mark::All(m)),
                PendingMark::ExpandExport(m, ei) => w.queue.push(Mark::ExpandExport(m, ei)),
                PendingMark::StarSimple(m, head) => {
                    if !w.out.all.contains(m.idx()) {
                        let id = w.forward_names.intern(head);
                        if w.seen_forward.insert((m.0, id)) {
                            w.queue.push(Mark::StarSimple(m, id));
                        }
                    }
                }
                PendingMark::Dotted(m, full) => w.mark_name(m, full),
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
            tags: None,
        }
    }

    impl Fixture {
        fn new(paths: &[&str]) -> Self {
            Self {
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

    fn used(g: &Graph, u: &ExportUsage, m: u32, name: &str) -> bool {
        u.is_used(g, ModuleId(m), name)
    }

    #[test]
    fn a_direct_import_uses_only_what_it_names() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(
                1,
                vec![
                    export("a", ExportKind::Local, None, None),
                    export("b", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["a"])
            .usage(&[]);
        assert!(used(&g, &u, 1, "a"));
        assert!(!used(&g, &u, 1, "b"));
    }

    #[test]
    fn a_barrel_passes_use_to_the_defining_module() {
        // 0 imports `y` from barrel 1, which has `export { x as y } from 2`
        let (g, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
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
        assert!(used(&g, &u, 2, "x"));
        assert!(!used(&g, &u, 2, "z"));
        assert!(used(&g, &u, 1, "y"));
    }

    #[test]
    fn star_exports_forward_names_but_not_default() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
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
        assert!(used(&g, &u, 2, "a"));
        assert!(!used(&g, &u, 2, "default"));
    }

    #[test]
    fn a_local_export_shadows_a_star() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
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
        assert!(!used(&g, &u, 2, "a"));
    }

    #[test]
    fn a_namespace_reexport_forwards_member_reads() {
        // 0: `import { ns } from 1; ns.a`   1: `export * as ns from 2`
        let (g, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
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
        assert!(used(&g, &u, 2, "a"));
        assert!(!used(&g, &u, 2, "b"));
    }

    #[test]
    fn a_namespace_reexport_used_whole_uses_everything() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(1, vec![export("ns", ExportKind::Namespace, Some(2), None)])
            .exports(2, vec![export("b", ExportKind::Local, None, None)])
            .import(0, 1, &["ns"])
            .usage(&[]);
        assert!(used(&g, &u, 2, "b"));
    }

    #[test]
    fn enum_members_are_tracked_apart_from_the_enum() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![export("E", ExportKind::Local, None, None)])
            .import(0, 1, &["E.A"])
            .usage(&[]);
        let e = ModuleId(1);
        assert!(u.is_used(&g, e, "E"));
        assert!(u.is_member_used(&g, e, "E", "A"));
        assert!(!u.is_member_used(&g, e, "E", "B"));

        let (g, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![export("E", ExportKind::Local, None, None)])
            .import(0, 1, &["E.A", "E"])
            .usage(&[]);
        assert!(u.is_member_used(&g, e, "E", "B"));
    }

    #[test]
    fn entry_modules_are_used_and_pass_it_on() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts"])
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
        assert!(used(&g, &u, 0, "anything"));
        assert!(used(&g, &u, 1, "a"));
        assert!(!used(&g, &u, 1, "b"));
    }

    #[test]
    fn reexport_cycles_end() {
        let (g, u) = Fixture::new(&["0.ts", "1.ts", "2.ts"])
            .exports(1, vec![export("*", ExportKind::Star, Some(2), None)])
            .exports(
                2,
                vec![
                    export("*", ExportKind::Star, Some(1), None),
                    export("a", ExportKind::Local, None, None),
                ],
            )
            .import(0, 1, &["a", "missing", "missing.A"])
            .usage(&[]);
        assert!(used(&g, &u, 2, "a"));
    }

    #[test]
    fn ignored_importers_use_nothing() {
        let f = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![export("a", ExportKind::Local, None, None)])
            .import(0, 1, &["a"]);
        let g = Graph::build(f.modules, f.edges);
        let u = export_usage(&g, &BitSet::new(2), &|m| m == ModuleId(0));
        assert!(!used(&g, &u, 1, "a"));
    }

    #[test]
    fn declaration_merging_marks_all_same_named_exports() {
        let mut type_exp = export("Foo", ExportKind::Local, None, None);
        type_exp.is_type = true;
        let val_exp = export("Foo", ExportKind::Local, None, None);
        let (_g, u) = Fixture::new(&["0.ts", "1.ts"])
            .exports(1, vec![type_exp, val_exp])
            .import(0, 1, &["Foo"])
            .usage(&[]);
        assert!(u.is_export_used(ModuleId(1), 0));
        assert!(u.is_export_used(ModuleId(1), 1));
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
    fn slot_members_transitions() {
        let mut slot = SlotMembers::Single(10);
        assert_eq!(slot.as_slice(), &[10]);
        assert!(!slot.add_member(10, false));
        assert!(slot.add_member(10, true));
        assert_eq!(slot.as_slice(), &[10]);
        assert!(slot.add_member(20, false));
        assert_eq!(slot.as_slice(), &[10, 20]);
        assert!(!slot.add_member(20, false));
        assert!(slot.add_member(30, false));
        assert_eq!(slot.as_slice(), &[10, 20, 30]);
    }

    #[test]
    fn parallel_path_matches_sequential_on_large_graph() {
        // 640 modules (>= 512) exercising parallel Pass 1 and Pass 2.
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
            UsedNames::Names(["cyclicOk".into(), "nope".into(), "nope.X".into()].into()),
        );

        // 13: module with > 12 used exports + enum members (Single & Many & Whole)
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
            for (ei, x) in g.module(m).exports.iter().enumerate() {
                if x.kind == ExportKind::Star {
                    continue;
                }
                assert_eq!(
                    seq.is_export_used(m, ei),
                    par.is_export_used(m, ei),
                    "is_export_used mismatch for {}::{}",
                    g.module(m).path,
                    x.name
                );
                assert_eq!(
                    seq.is_used(&g, m, &x.name),
                    par.is_used(&g, m, &x.name),
                    "is_used mismatch for {}::{}",
                    g.module(m).path,
                    x.name
                );
                let norm = |u: &ExportUsage| -> Option<Vec<String>> {
                    match u.export_use(m, ei) {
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
                    "export_use mismatch for {}::{}",
                    g.module(m).path,
                    x.name
                );
            }
        }

        // Spot-check key semantics on `par`.
        assert!(par.is_used(&g, ModuleId(1), "internalFn"));
        assert!(!par.is_used(&g, ModuleId(1), "unusedFn"));
        assert!(par.is_used(&g, ModuleId(2), "starFromEntry"));
        assert!(par.is_used(&g, ModuleId(6), "leafA"));
        assert!(par.is_used(&g, ModuleId(6), "sameName"));
        assert!(!par.is_used(&g, ModuleId(6), "deadLeaf"));
        assert!(par.is_used(&g, ModuleId(7), "nsAll1"));
        assert!(par.is_used(&g, ModuleId(7), "nsAll2"));
        assert!(par.is_used(&g, ModuleId(8), "picked"));
        assert!(!par.is_used(&g, ModuleId(8), "skipped"));
        assert!(par.is_member_used(&g, ModuleId(8), "E", "One"));
        assert!(!par.is_member_used(&g, ModuleId(8), "E", "Two"));
        assert!(par.is_used(&g, ModuleId(9), "viaStar"));
        assert!(!par.is_used(&g, ModuleId(9), "shadowed"));
        assert!(!par.is_used(&g, ModuleId(9), "default"));
        assert!(par.is_used(&g, ModuleId(11), "cyclicOk"));
        assert!(par.is_member_used(&g, ModuleId(13), "EnumSingle", "A"));
        assert!(!par.is_member_used(&g, ModuleId(13), "EnumSingle", "B"));
        assert!(par.is_member_used(&g, ModuleId(13), "EnumMany", "A"));
        assert!(par.is_member_used(&g, ModuleId(13), "EnumMany", "B"));
        assert!(!par.is_member_used(&g, ModuleId(13), "EnumMany", "C"));
        assert!(par.is_member_used(&g, ModuleId(13), "EnumWhole", "Any"));
        assert!(!par.is_used(&g, ModuleId(16), "onlyTestUses"));
        assert!(par.is_used(&g, ModuleId(21), "g"));
        assert!(par.is_member_used(&g, ModuleId(21), "E", "Used"));
        assert!(!par.is_member_used(&g, ModuleId(21), "E", "Other"));
        assert!(!par.is_used(&g, ModuleId(21), "unused"));
    }

    #[test]
    fn literal_star_named_export_is_marked_used_in_seq_and_par() {
        // 0: entry imports `named` from 1 (barrel)
        // 1: barrel re-exports `"*" as named` from 2 (leaf)
        // 2: leaf exports local `"*"` (ES2022 string export name) and also `export * from "./3"`
        // 3: other exports `otherUnused`
        let f = Fixture::new(&["0.js", "1.js", "2.js", "3.js"])
            .import(0, 1, &["named"])
            .import(1, 2, &[])
            .exports(
                1,
                vec![export("named", ExportKind::Reexport, Some(2), Some("*"))],
            )
            .exports(
                2,
                vec![
                    export("*", ExportKind::Star, Some(3), None),
                    export("*", ExportKind::Local, None, None),
                ],
            )
            .exports(
                3,
                vec![export("otherUnused", ExportKind::Local, None, None)],
            );
        let g = Graph::build(f.modules, f.edges);

        let entries = BitSet::new(g.module_count());
        let ignore = |_: ModuleId| false;
        let seq = export_usage_with_threshold(&g, &entries, &ignore, usize::MAX);
        let par = export_usage_with_threshold(&g, &entries, &ignore, 0);

        for usage in [&seq, &par] {
            assert!(usage.is_used(&g, ModuleId(1), "named"));
            assert!(usage.is_used(&g, ModuleId(2), "*"));
            let local_star_idx = g
                .module(ModuleId(2))
                .exports
                .iter()
                .position(|e| e.name == "*" && e.kind == ExportKind::Local)
                .expect("local * export");
            assert!(usage.is_export_used(ModuleId(2), local_star_idx));
            assert!(!usage.is_used(&g, ModuleId(3), "otherUnused"));
        }
    }

    #[test]
    fn cyclic_dotted_es2022_reexport_terminates_without_infinite_loop() {
        // 0: entry imports `x` and accesses `x.z`
        // 1: cyclic re-export `export { "x.y" as "x" } from "./1.js"` plus `export { foo as "a.b" } from "./2.js"`
        let f = Fixture::new(&["0.js", "1.js", "2.js"])
            .import(0, 1, &["x.z"])
            .import(1, 1, &[])
            .exports(
                1,
                vec![
                    export("x", ExportKind::Reexport, Some(1), Some("x.y")),
                    export("x.y", ExportKind::Local, None, None),
                ],
            );
        let g = Graph::build(f.modules, f.edges);
        let entries = BitSet::new(g.module_count());
        let ignore = |_: ModuleId| false;
        let seq = export_usage_with_threshold(&g, &entries, &ignore, usize::MAX);
        let par = export_usage_with_threshold(&g, &entries, &ignore, 0);
        for usage in [&seq, &par] {
            assert!(usage.is_used(&g, ModuleId(1), "x"));
            assert!(usage.is_used(&g, ModuleId(1), "x.y"));
        }
    }
}
