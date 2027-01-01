use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{DepKinds, Export, Loc, ModuleSystem, UsedNames};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModuleId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EdgeId(pub u32);

impl ModuleId {
    pub fn idx(self) -> usize {
        self.0 as usize
    }
}
impl EdgeId {
    pub fn idx(self) -> usize {
        self.0 as usize
    }
}

/// What a module is. The names are the ones the config (`to.kind`), the JSON and plugins use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ModuleKind {
    /// A file of the project, parsed.
    Local,
    /// A file inside `node_modules`: resolved, not parsed.
    Package,
    /// A Node.js built-in module.
    Builtin,
    /// An import that oxcruise cannot resolve.
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Module {
    /// Posix path relative to the cruise root; for non-source modules the
    /// specifier or package name.
    pub path: String,
    pub kind: ModuleKind,
    /// Index into the workspace package table, if any.
    pub package: Option<u32>,
    /// Modules matched by `doNotFollow`/depth limit: present but not expanded.
    pub not_followed: bool,
    pub parse_error: Option<String>,
    /// Rules silenced for the whole file by `oxcruise-ignore-file`; `"*"` means all.
    pub suppressed: Vec<String>,
    /// What the module exports, sorted by name. Empty unless symbols were extracted.
    pub exports: Vec<Export>,
    /// Index into the declared manifests of the run: the nearest `package.json`.
    pub manifest: Option<u32>,
}

impl Module {
    pub fn new(path: impl Into<String>, kind: ModuleKind) -> Self {
        Self {
            path: path.into(),
            kind,
            package: None,
            not_followed: false,
            parse_error: None,
            suppressed: vec![],
            exports: vec![],
            manifest: None,
        }
    }

    /// The exports named `name`.
    pub fn exports_named(&self, name: &str) -> &[Export] {
        let start = self.exports.partition_point(|e| e.name.as_str() < name);
        let len = self.exports[start..]
            .iter()
            .take_while(|e| e.name == name)
            .count();
        &self.exports[start..start + len]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub from: ModuleId,
    pub to: ModuleId,
    pub specifier: String,
    pub kinds: DepKinds,
    pub module_system: ModuleSystem,
    pub loc: Option<Loc>,
    /// Rule names suppressed on this edge by an inline comment.
    pub suppressed: Vec<String>,
    /// Names the importer uses from `to`. `All` unless symbols were extracted.
    pub used: UsedNames,
}

impl Edge {
    pub fn is_type_only(&self) -> bool {
        self.kinds.contains(DepKinds::TYPE_ONLY)
    }
}

/// Hot flag bit on [`Graph::out_flags`]: the edge is type-only.
pub const EDGE_FLAG_TYPE_ONLY: u8 = 1;

/// Immutable module graph with forward and reverse CSR adjacency.
///
/// Modules are sorted by path and edges by `(from, to, specifier)`, so the
/// frozen graph is identical regardless of how it was discovered.
#[derive(Debug, Clone)]
pub struct Graph {
    modules: Vec<Module>,
    edges: Vec<Edge>,
    /// `out_off[m]..out_off[m+1]` is the range of `edges` leaving `m`.
    out_off: Vec<u32>,
    /// Hot target ids parallel to `edges` (4 bytes/edge vs full `Edge` metadata).
    out_to: Vec<ModuleId>,
    /// Hot per-edge flags parallel to `edges` (bit 0: `EDGE_FLAG_TYPE_ONLY`).
    out_flags: Vec<u8>,
    in_off: Vec<u32>,
    in_edges: Vec<EdgeId>,
    /// Hot source ids parallel to `in_edges`, avoiding random chases into `edges`.
    in_from: Vec<ModuleId>,
    /// Hot per-edge flags parallel to `in_edges` (bit 0: `EDGE_FLAG_TYPE_ONLY`).
    in_flags: Vec<u8>,
    /// True if at least one edge has `EDGE_FLAG_TYPE_ONLY` set.
    has_type_only_edges: bool,
}

/// Reorder `data` in place so that the new `data[i]` is the old `data[perm[i]]`.
fn permute_in_place<T>(data: &mut [T], perm: &mut [u32]) {
    for i in 0..data.len() {
        let mut current = i;
        while perm[current] as usize != i {
            let next = perm[current] as usize;
            data.swap(current, next);
            perm[current] = current as u32;
            current = next;
        }
        perm[current] = current as u32;
    }
}

#[inline]
fn cmp_edge(a: &Edge, b: &Edge) -> std::cmp::Ordering {
    a.to.cmp(&b.to)
        .then_with(|| a.specifier.as_str().cmp(b.specifier.as_str()))
        .then_with(|| (a.module_system as u8).cmp(&(b.module_system as u8)))
        .then_with(|| a.is_type_only().cmp(&b.is_type_only()))
}

impl Graph {
    /// Sort a single module's outgoing edges in canonical graph order.
    pub fn sort_out_edges(edges: &mut [Edge]) {
        if edges.len() > 1
            && (edges.len() <= 16 || !edges.windows(2).all(|w| cmp_edge(&w[0], &w[1]).is_le()))
        {
            edges.sort_unstable_by(cmp_edge);
        }
    }

    /// Build a graph from already-sorted modules and forward CSR adjacency.
    ///
    /// Caller invariants (checked in debug builds):
    /// - `modules` is sorted by `path`, and each module's `exports` is sorted by `name`.
    /// - `out_off.len() == modules.len() + 1`, `out_off[0] == 0`, and
    ///   `out_off[modules.len()] as usize == edges.len()`.
    /// - `out_to.len() == edges.len()` and `out_flags.len() == edges.len()`.
    /// - For each module `m`, `edges[out_off[m]..out_off[m + 1]]` all have `from == ModuleId(m)`
    ///   and are sorted in [`Graph::sort_out_edges`] order, matching `out_to` and `out_flags`.
    pub fn from_ordered_parts(
        modules: Vec<Module>,
        edges: Vec<Edge>,
        out_off: Vec<u32>,
        out_to: Vec<ModuleId>,
        out_flags: Vec<u8>,
    ) -> Graph {
        let n = modules.len();
        let e_len = edges.len();
        debug_assert!(modules.windows(2).all(|w| w[0].path <= w[1].path));
        debug_assert!(
            modules
                .iter()
                .all(|m| m.exports.windows(2).all(|w| w[0].name <= w[1].name))
        );
        debug_assert_eq!(out_off.len(), n + 1);
        debug_assert_eq!(out_off[0], 0);
        debug_assert_eq!(out_off[n] as usize, e_len);
        debug_assert_eq!(out_to.len(), e_len);
        debug_assert_eq!(out_flags.len(), e_len);
        #[cfg(debug_assertions)]
        for m in 0..n {
            let s = out_off[m] as usize;
            let e = out_off[m + 1] as usize;
            debug_assert!(s <= e);
            let slice = &edges[s..e];
            for (offset, edge) in slice.iter().enumerate() {
                debug_assert_eq!(edge.from, ModuleId(m as u32));
                debug_assert_eq!(out_to[s + offset], edge.to);
                debug_assert_eq!(out_flags[s + offset], u8::from(edge.is_type_only()));
            }
            debug_assert!(slice.windows(2).all(|w| cmp_edge(&w[0], &w[1]).is_le()));
        }

        // Pass 1: count incoming edges per target using hot `out_to` only.
        let mut in_off = vec![0u32; n + 1];
        for &to in &out_to {
            in_off[to.idx() + 1] += 1;
        }
        for i in 0..n {
            in_off[i + 1] += in_off[i];
        }

        // Pass 2: scatter reverse CSR from hot `out_off` + `out_to` + `out_flags`.
        let mut cursor = in_off.clone();
        let mut in_edges = vec![EdgeId(0); e_len];
        let mut in_from = vec![ModuleId(0); e_len];
        let mut in_flags = vec![0u8; e_len];
        let mut flags_or = 0u8;
        for m in 0..n {
            let s = out_off[m] as usize;
            let e = out_off[m + 1] as usize;
            let from = ModuleId(m as u32);
            for idx in s..e {
                let to = out_to[idx];
                let flag = out_flags[idx];
                flags_or |= flag;
                let slot = &mut cursor[to.idx()];
                let pos = *slot as usize;
                in_edges[pos] = EdgeId(idx as u32);
                in_from[pos] = from;
                in_flags[pos] = flag;
                *slot += 1;
            }
        }

        Graph {
            modules,
            edges,
            out_off,
            out_to,
            out_flags,
            in_off,
            in_edges,
            in_from,
            in_flags,
            has_type_only_edges: (flags_or & EDGE_FLAG_TYPE_ONLY) != 0,
        }
    }

    /// Build a graph from unordered parts. `edges` reference `modules` by the
    /// index they have in the input; this function sorts both and remaps.
    pub fn build(mut modules: Vec<Module>, mut edges: Vec<Edge>) -> Graph {
        let n = modules.len();
        fn mod_key(m: &Module) -> (&str, u8) {
            (m.path.as_str(), m.kind as u8)
        }
        let modules_sorted = modules.windows(2).all(|w| mod_key(&w[0]) <= mod_key(&w[1]));
        let remap = if modules_sorted {
            None
        } else {
            let mut order: Vec<u32> = (0..n as u32).collect();
            // Adaptive driftsort is O(N) on nearly-sorted module lists.
            order.sort_by(|&a, &b| {
                mod_key(&modules[a as usize]).cmp(&mod_key(&modules[b as usize]))
            });
            let mut remap = vec![0u32; n];
            for (new, &old) in order.iter().enumerate() {
                remap[old as usize] = new as u32;
            }
            permute_in_place(&mut modules, &mut order);
            Some(remap)
        };

        for m in &mut modules {
            if let Some(ref remap) = remap {
                for x in &mut m.exports {
                    x.from = x.from.map(|f| ModuleId(remap[f.idx()]));
                }
            }
            // stable, so exports of one name keep their source order
            if m.exports.len() > 1 && !m.exports.windows(2).all(|w| w[0].name <= w[1].name) {
                m.exports.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }

        let mut out_off = vec![0u32; n + 1];
        let mut in_count = vec![0u32; n + 1];
        let mut edges_grouped = true;
        let mut prev_from = 0u32;
        if let Some(ref remap) = remap {
            for e in &mut edges {
                e.from = ModuleId(remap[e.from.idx()]);
                e.to = ModuleId(remap[e.to.idx()]);
                if e.from.0 < prev_from {
                    edges_grouped = false;
                }
                prev_from = e.from.0;
                out_off[e.from.idx() + 1] += 1;
                in_count[e.to.idx() + 1] += 1;
            }
        } else {
            for e in &edges {
                if e.from.0 < prev_from {
                    edges_grouped = false;
                }
                prev_from = e.from.0;
                out_off[e.from.idx() + 1] += 1;
                in_count[e.to.idx() + 1] += 1;
            }
        }
        for i in 0..n {
            out_off[i + 1] += out_off[i];
            in_count[i + 1] += in_count[i];
        }

        if !edges_grouped {
            // O(E) counting-sort scatter into CSR buckets by `from`
            let mut out_cursor = out_off.clone();
            let mut edge_perm = vec![0u32; edges.len()];
            for (old_i, e) in edges.iter().enumerate() {
                let slot = &mut out_cursor[e.from.idx()];
                edge_perm[*slot as usize] = old_i as u32;
                *slot += 1;
            }
            permute_in_place(&mut edges, &mut edge_perm);
        }

        // Sort each module's outgoing edges and extract compact `out_to`/`out_flags` while
        // `edges[s..e]` is hot in L1 cache, avoiding a third full pass over `Edge` structs.
        let mut out_to = Vec::with_capacity(edges.len());
        let mut out_flags = Vec::with_capacity(edges.len());
        let mut flags_or = 0u8;
        for m in 0..n {
            let (s, e) = (out_off[m] as usize, out_off[m + 1] as usize);
            let slice = &mut edges[s..e];
            Self::sort_out_edges(slice);
            for edge in slice.iter() {
                let flag = u8::from(edge.is_type_only());
                flags_or |= flag;
                out_to.push(edge.to);
                out_flags.push(flag);
            }
        }

        // Scatter reverse CSR from compact `out_off` + `out_to` + `out_flags`.
        let in_off = in_count.clone();
        let mut cursor = in_count;
        let mut in_edges = vec![EdgeId(0); edges.len()];
        let mut in_from = vec![ModuleId(0); edges.len()];
        let mut in_flags = vec![0u8; edges.len()];
        for m in 0..n {
            let s = out_off[m] as usize;
            let e = out_off[m + 1] as usize;
            let from = ModuleId(m as u32);
            for idx in s..e {
                let to = out_to[idx];
                let flag = out_flags[idx];
                let slot = &mut cursor[to.idx()];
                let pos = *slot as usize;
                in_edges[pos] = EdgeId(idx as u32);
                in_from[pos] = from;
                in_flags[pos] = flag;
                *slot += 1;
            }
        }
        Graph {
            modules,
            edges,
            out_off,
            out_to,
            out_flags,
            in_off,
            in_edges,
            in_from,
            in_flags,
            has_type_only_edges: (flags_or & EDGE_FLAG_TYPE_ONLY) != 0,
        }
    }

    pub fn module_count(&self) -> usize {
        self.modules.len()
    }
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }
    /// Whether the graph contains at least one type-only edge.
    pub fn has_type_only_edges(&self) -> bool {
        self.has_type_only_edges
    }
    pub fn modules(&self) -> &[Module] {
        &self.modules
    }
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }
    pub fn module(&self, id: ModuleId) -> &Module {
        &self.modules[id.idx()]
    }
    pub fn edge(&self, id: EdgeId) -> &Edge {
        &self.edges[id.idx()]
    }
    /// Target module of `id` from the compact 4-byte CSR table (avoids loading the full `Edge`).
    #[inline]
    pub fn edge_target(&self, id: EdgeId) -> ModuleId {
        self.out_to[id.idx()]
    }
    pub fn module_ids(&self) -> impl Iterator<Item = ModuleId> + use<> {
        (0..self.modules.len() as u32).map(ModuleId)
    }

    pub fn find(&self, path: &str) -> Option<ModuleId> {
        self.modules
            .binary_search_by(|m| m.path.as_str().cmp(path))
            .ok()
            .map(|i| ModuleId(i as u32))
    }

    /// Edge ids leaving `m`, sorted by `(to, specifier)`.
    pub fn out_edge_ids(&self, m: ModuleId) -> impl ExactSizeIterator<Item = EdgeId> + use<> {
        let (s, e) = (self.out_off[m.idx()], self.out_off[m.idx() + 1]);
        (s..e).map(EdgeId)
    }
    pub fn out_edges(&self, m: ModuleId) -> &[Edge] {
        &self.edges[self.out_off[m.idx()] as usize..self.out_off[m.idx() + 1] as usize]
    }
    /// Compact target ids of edges leaving `m` (same order as [`Graph::out_edges`]).
    pub fn out_targets(&self, m: ModuleId) -> &[ModuleId] {
        &self.out_to[self.out_off[m.idx()] as usize..self.out_off[m.idx() + 1] as usize]
    }
    /// Compact flags of edges leaving `m` (bit 0 = [`EDGE_FLAG_TYPE_ONLY`]).
    pub fn out_flags(&self, m: ModuleId) -> &[u8] {
        &self.out_flags[self.out_off[m.idx()] as usize..self.out_off[m.idx() + 1] as usize]
    }
    /// Raw edge index range leaving `m` (`start..end` indexes `edges`, `out_to`, `out_flags`).
    pub fn out_edge_range(&self, m: ModuleId) -> std::ops::Range<usize> {
        self.out_off[m.idx()] as usize..self.out_off[m.idx() + 1] as usize
    }
    pub fn in_edge_ids(&self, m: ModuleId) -> &[EdgeId] {
        &self.in_edges[self.in_off[m.idx()] as usize..self.in_off[m.idx() + 1] as usize]
    }
    /// Compact source ids of edges entering `m` (same order as [`Graph::in_edge_ids`]).
    pub fn in_sources(&self, m: ModuleId) -> &[ModuleId] {
        &self.in_from[self.in_off[m.idx()] as usize..self.in_off[m.idx() + 1] as usize]
    }
    /// Compact flags of edges entering `m` (bit 0 = [`EDGE_FLAG_TYPE_ONLY`]).
    pub fn in_flags(&self, m: ModuleId) -> &[u8] {
        &self.in_flags[self.in_off[m.idx()] as usize..self.in_off[m.idx() + 1] as usize]
    }
    pub fn out_degree(&self, m: ModuleId) -> usize {
        (self.out_off[m.idx() + 1] - self.out_off[m.idx()]) as usize
    }
    pub fn in_degree(&self, m: ModuleId) -> usize {
        (self.in_off[m.idx() + 1] - self.in_off[m.idx()]) as usize
    }
    /// Raw CSR offsets, for serialisation to the JS plugin host.
    pub fn out_offsets(&self) -> &[u32] {
        &self.out_off
    }
    pub fn in_offsets(&self) -> &[u32] {
        &self.in_off
    }
    pub fn in_edge_table(&self) -> &[EdgeId] {
        &self.in_edges
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(from: u32, to: u32, spec: &str) -> Edge {
        Edge {
            from: ModuleId(from),
            to: ModuleId(to),
            specifier: spec.into(),
            kinds: DepKinds::LOCAL | DepKinds::IMPORT,
            module_system: ModuleSystem::Esm,
            loc: None,
            suppressed: vec![],
            used: UsedNames::All,
        }
    }

    #[test]
    fn sorts_and_builds_csr() {
        // input order: c, a, b  -> sorted: a, b, c
        let modules = vec![
            Module::new("c.ts", ModuleKind::Local),
            Module::new("a.ts", ModuleKind::Local),
            Module::new("b.ts", ModuleKind::Local),
        ];
        let edges = vec![edge(1, 2, "./b"), edge(1, 0, "./c"), edge(2, 0, "./c")];
        let g = Graph::build(modules, edges);
        let a = g.find("a.ts").unwrap();
        let b = g.find("b.ts").unwrap();
        let c = g.find("c.ts").unwrap();
        assert_eq!((a.0, b.0, c.0), (0, 1, 2));
        assert_eq!(g.out_degree(a), 2);
        assert_eq!(
            g.out_edges(a).iter().map(|e| e.to).collect::<Vec<_>>(),
            vec![b, c]
        );
        assert_eq!(g.in_degree(c), 2);
        let from_c: Vec<_> = g.in_edge_ids(c).iter().map(|&e| g.edge(e).from).collect();
        assert_eq!(from_c, vec![a, b]);
        assert_eq!(g.in_degree(a), 0);
        assert_eq!(g.find("zzz"), None);
    }

    #[test]
    fn build_is_independent_of_input_order() {
        let mk = |order: [usize; 3]| {
            let names = ["a.ts", "b.ts", "c.ts"];
            let modules: Vec<_> = order
                .iter()
                .map(|&i| Module::new(names[i], ModuleKind::Local))
                .collect();
            let pos = |n: usize| order.iter().position(|&o| o == n).unwrap() as u32;
            let edges = vec![
                edge(pos(0), pos(1), "./b"),
                edge(pos(1), pos(2), "./c"),
                edge(pos(2), pos(0), "./a"),
            ];
            Graph::build(modules, edges)
        };
        let g1 = mk([0, 1, 2]);
        let g2 = mk([2, 0, 1]);
        assert_eq!(g1.edges(), g2.edges());
        assert_eq!(g1.modules(), g2.modules());
    }

    #[test]
    fn build_fast_paths_produce_identical_csr() {
        let assert_csr_eq = |a: &Graph, b: &Graph| {
            assert_eq!(a.modules(), b.modules());
            assert_eq!(a.edges(), b.edges());
            assert_eq!(a.out_offsets(), b.out_offsets());
            assert_eq!(a.in_offsets(), b.in_offsets());
            assert_eq!(a.in_edge_table(), b.in_edge_table());
            for id in a.module_ids() {
                assert_eq!(a.out_targets(id), b.out_targets(id));
                assert_eq!(a.out_flags(id), b.out_flags(id));
                assert_eq!(a.in_sources(id), b.in_sources(id));
                assert_eq!(a.in_flags(id), b.in_flags(id));
            }
        };

        // Case 1: already-sorted modules + already-grouped & sorted edges
        let g_sorted_grouped = Graph::build(
            vec![
                Module::new("a.ts", ModuleKind::Local),
                Module::new("b.ts", ModuleKind::Local),
                Module::new("c.ts", ModuleKind::Local),
                Module::new("d.ts", ModuleKind::Local),
            ],
            vec![
                edge(0, 1, "./b"),
                edge(0, 2, "./c"),
                edge(1, 2, "./c"),
                edge(1, 3, "./d"),
                edge(3, 0, "./a"),
            ],
        );

        // Case 2: already-sorted modules + ungrouped edges
        let g_sorted_ungrouped = Graph::build(
            vec![
                Module::new("a.ts", ModuleKind::Local),
                Module::new("b.ts", ModuleKind::Local),
                Module::new("c.ts", ModuleKind::Local),
                Module::new("d.ts", ModuleKind::Local),
            ],
            vec![
                edge(3, 0, "./a"),
                edge(0, 2, "./c"),
                edge(1, 3, "./d"),
                edge(0, 1, "./b"),
                edge(1, 2, "./c"),
            ],
        );

        // Case 3: unsorted modules + grouped edges (in remapped order)
        let g_unsorted_grouped = Graph::build(
            vec![
                Module::new("d.ts", ModuleKind::Local), // 0 -> 3
                Module::new("b.ts", ModuleKind::Local), // 1 -> 1
                Module::new("a.ts", ModuleKind::Local), // 2 -> 0
                Module::new("c.ts", ModuleKind::Local), // 3 -> 2
            ],
            vec![
                edge(2, 1, "./b"),
                edge(2, 3, "./c"),
                edge(1, 3, "./c"),
                edge(1, 0, "./d"),
                edge(0, 2, "./a"),
            ],
        );

        // Case 4: unsorted modules + ungrouped edges
        let g_unsorted_ungrouped = Graph::build(
            vec![
                Module::new("c.ts", ModuleKind::Local), // 0 -> 2
                Module::new("d.ts", ModuleKind::Local), // 1 -> 3
                Module::new("b.ts", ModuleKind::Local), // 2 -> 1
                Module::new("a.ts", ModuleKind::Local), // 3 -> 0
            ],
            vec![
                edge(2, 1, "./d"),
                edge(1, 3, "./a"),
                edge(3, 0, "./c"),
                edge(2, 0, "./c"),
                edge(3, 2, "./b"),
            ],
        );

        assert_csr_eq(&g_sorted_grouped, &g_sorted_ungrouped);
        assert_csr_eq(&g_sorted_grouped, &g_unsorted_grouped);
        assert_csr_eq(&g_sorted_grouped, &g_unsorted_ungrouped);
    }

    #[test]
    fn from_ordered_parts_matches_build() {
        let modules = vec![
            Module::new("a.ts", ModuleKind::Local),
            Module::new("b.ts", ModuleKind::Local),
            Module::new("c.ts", ModuleKind::Local),
            Module::new("d.ts", ModuleKind::Local),
        ];
        let mut type_edge = edge(1, 2, "./c");
        type_edge.kinds |= DepKinds::TYPE_ONLY;
        let mut edges = vec![
            edge(0, 2, "./c"),
            edge(0, 1, "./b"),
            type_edge,
            edge(1, 3, "./d"),
            edge(3, 0, "./a"),
        ];
        let expected = Graph::build(modules.clone(), edges.clone());

        let out_off = vec![0, 2, 4, 4, 5];
        for m in 0..modules.len() {
            Graph::sort_out_edges(&mut edges[out_off[m] as usize..out_off[m + 1] as usize]);
        }
        let out_to: Vec<ModuleId> = edges.iter().map(|e| e.to).collect();
        let out_flags: Vec<u8> = edges.iter().map(|e| u8::from(e.is_type_only())).collect();
        let actual = Graph::from_ordered_parts(modules, edges, out_off, out_to, out_flags);

        assert_eq!(actual.modules(), expected.modules());
        assert_eq!(actual.edges(), expected.edges());
        assert_eq!(actual.out_offsets(), expected.out_offsets());
        assert_eq!(actual.in_offsets(), expected.in_offsets());
        assert_eq!(actual.in_edge_table(), expected.in_edge_table());
        assert!(actual.has_type_only_edges());
        assert!(expected.has_type_only_edges());
        for id in actual.module_ids() {
            assert_eq!(actual.out_targets(id), expected.out_targets(id));
            assert_eq!(actual.out_flags(id), expected.out_flags(id));
            assert_eq!(actual.in_sources(id), expected.in_sources(id));
            assert_eq!(actual.in_flags(id), expected.in_flags(id));
        }

        let no_type_graph = Graph::build(
            vec![
                Module::new("a.ts", ModuleKind::Local),
                Module::new("b.ts", ModuleKind::Local),
            ],
            vec![edge(0, 1, "./b")],
        );
        assert!(!no_type_graph.has_type_only_edges());
    }
}
