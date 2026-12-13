use oxcruise_core::{CycleStep, EDGE_FLAG_TYPE_ONLY, Edge, EdgeId, Graph, ModuleId};

use super::BitSet;

/// Strongly connected components, computed once for the whole graph.
#[derive(Debug, Clone)]
pub struct Scc {
    comp: Vec<u32>,
    sizes: Vec<u32>,
    /// Components of size one that contain a self-edge.
    self_loops: Vec<bool>,
}

impl Scc {
    pub fn component(&self, m: ModuleId) -> u32 {
        self.comp[m.idx()]
    }

    pub fn component_size(&self, m: ModuleId) -> u32 {
        self.sizes[self.comp[m.idx()] as usize]
    }

    /// Whether the component of `m` has a self-edge (relevant for size-1 components).
    pub fn has_self_loop(&self, m: ModuleId) -> bool {
        self.self_loops[self.comp[m.idx()] as usize]
    }

    /// Both ends in the same component (a self-edge counts): the edge lies on a cycle.
    pub fn is_cyclic_pair(&self, from: ModuleId, to: ModuleId) -> bool {
        let c = self.comp[from.idx()];
        c == self.comp[to.idx()] && (self.sizes[c as usize] > 1 || self.self_loops[c as usize])
    }

    /// Both ends in the same component (a self-edge counts): the edge lies on a cycle.
    pub fn is_cyclic_edge(&self, g: &Graph, e: EdgeId) -> bool {
        let edge = g.edge(e);
        self.is_cyclic_pair(edge.from, edge.to)
    }

    pub fn component_count(&self) -> usize {
        self.sizes.len()
    }
}

/// The strongly connected components of a directed graph: the component of each node, and the
/// size of each component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Components {
    pub comp: Vec<u32>,
    pub sizes: Vec<u32>,
}

/// Iterative Tarjan. `out(v)` lists the outgoing items of node `v`, and `to(item)` is the node an
/// item leads to, or `None` to skip the item. Both the module graph and the graph of folders run
/// through this one implementation.
fn tarjan<'a, T: 'a>(
    n: usize,
    out: impl Fn(usize) -> &'a [T],
    to: impl Fn(&T) -> Option<usize>,
) -> (Components, Vec<bool>) {
    const UNVISITED: u32 = u32::MAX;
    let mut index = vec![UNVISITED; n];
    let mut low = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut node_self_loop = vec![false; n];
    let mut comp = vec![UNVISITED; n];
    let mut sizes: Vec<u32> = vec![];
    let mut self_loops: Vec<bool> = vec![];
    let mut stack: Vec<u32> = vec![];
    let mut next_index = 0u32;
    // (node, position within its out list)
    let mut call: Vec<(u32, usize)> = vec![];

    for root in 0..n as u32 {
        if index[root as usize] != UNVISITED {
            continue;
        }
        call.push((root, 0));
        while let Some(&(v, pos)) = call.last() {
            let vi = v as usize;
            if pos == 0 && index[vi] == UNVISITED {
                index[vi] = next_index;
                low[vi] = next_index;
                next_index += 1;
                stack.push(v);
                on_stack[vi] = true;
            }
            let items = out(vi);
            let mut advanced = false;
            let mut p = pos;
            while p < items.len() {
                let item = &items[p];
                p += 1;
                let Some(w) = to(item) else {
                    continue;
                };
                if w == vi {
                    node_self_loop[vi] = true;
                }
                if index[w] == UNVISITED {
                    call.last_mut().unwrap().1 = p;
                    call.push((w as u32, 0));
                    advanced = true;
                    break;
                } else if on_stack[w] {
                    low[vi] = low[vi].min(index[w]);
                }
            }
            if advanced {
                continue;
            }
            call.pop();
            if let Some(&(parent, _)) = call.last() {
                let pi = parent as usize;
                low[pi] = low[pi].min(low[vi]);
            }
            if low[vi] == index[vi] {
                let id = sizes.len() as u32;
                let mut size = 0;
                let mut has_loop = false;
                loop {
                    let w = stack.pop().expect("tarjan stack");
                    on_stack[w as usize] = false;
                    comp[w as usize] = id;
                    has_loop |= node_self_loop[w as usize];
                    size += 1;
                    if w == v {
                        break;
                    }
                }
                sizes.push(size);
                self_loops.push(has_loop);
            }
        }
    }
    (Components { comp, sizes }, self_loops)
}

/// The strongly connected components of a graph in CSR form: the targets of node `v` are
/// `targets[offsets[v]..offsets[v + 1]]`.
pub fn components_csr(offsets: &[u32], targets: &[u32]) -> Components {
    let n = offsets.len().saturating_sub(1);
    tarjan(
        n,
        |v| &targets[offsets[v] as usize..offsets[v + 1] as usize],
        |&t| Some(t as usize),
    )
    .0
}

/// Tarjan over all edges of `g`, scanning the compact 4-byte `out_targets` CSR array.
pub fn strongly_connected_all(g: &Graph) -> Scc {
    let n = g.module_count();
    let (Components { comp, sizes }, self_loops) = tarjan(
        n,
        |v| g.out_targets(ModuleId(v as u32)),
        |&to| Some(to.idx()),
    );
    Scc {
        comp,
        sizes,
        self_loops,
    }
}

/// Tarjan over compact CSR arrays (`out_targets`/`out_flags`), optionally dropping type-only
/// edges and/or modules in `removed`.
pub fn strongly_connected_compact(g: &Graph, runtime_only: bool, removed: Option<&BitSet>) -> Scc {
    if !runtime_only && removed.is_none() {
        return strongly_connected_all(g);
    }
    let (Components { comp, sizes }, self_loops) = tarjan_compact(g, runtime_only, removed);
    Scc {
        comp,
        sizes,
        self_loops,
    }
}

/// Tarjan over non-type-only (runtime) edges of `g`, scanning compact CSR arrays.
pub fn strongly_connected_runtime(g: &Graph) -> Scc {
    strongly_connected_compact(g, true, None)
}

fn tarjan_compact(
    g: &Graph,
    runtime_only: bool,
    removed: Option<&BitSet>,
) -> (Components, Vec<bool>) {
    let n = g.module_count();
    const UNVISITED: u32 = u32::MAX;
    let mut index = vec![UNVISITED; n];
    let mut low = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut node_self_loop = vec![false; n];
    let mut comp = vec![UNVISITED; n];
    let mut sizes: Vec<u32> = vec![];
    let mut self_loops: Vec<bool> = vec![];
    let mut stack: Vec<u32> = vec![];
    let mut next_index = 0u32;
    let mut call: Vec<(u32, usize)> = vec![];

    for root in 0..n as u32 {
        if index[root as usize] != UNVISITED {
            continue;
        }
        call.push((root, 0));
        while let Some(&(v, pos)) = call.last() {
            let vi = v as usize;
            if pos == 0 && index[vi] == UNVISITED {
                index[vi] = next_index;
                low[vi] = next_index;
                next_index += 1;
                stack.push(v);
                on_stack[vi] = true;
            }
            if removed.is_none_or(|r| !r.contains(vi)) {
                let mid = ModuleId(v);
                let targets = g.out_targets(mid);
                let flags = g.out_flags(mid);
                let mut advanced = false;
                let mut p = pos;
                while p < targets.len() {
                    let flag = flags[p];
                    let w = targets[p].idx();
                    p += 1;
                    if (runtime_only && (flag & EDGE_FLAG_TYPE_ONLY) != 0)
                        || removed.is_some_and(|r| r.contains(w))
                    {
                        continue;
                    }
                    if w == vi {
                        node_self_loop[vi] = true;
                    }
                    if index[w] == UNVISITED {
                        call.last_mut().unwrap().1 = p;
                        call.push((w as u32, 0));
                        advanced = true;
                        break;
                    } else if on_stack[w] {
                        low[vi] = low[vi].min(index[w]);
                    }
                }
                if advanced {
                    continue;
                }
            }
            call.pop();
            if let Some(&(parent, _)) = call.last() {
                let pi = parent as usize;
                low[pi] = low[pi].min(low[vi]);
            }
            if low[vi] == index[vi] {
                let id = sizes.len() as u32;
                let mut size = 0;
                let mut has_loop = false;
                loop {
                    let w = stack.pop().expect("tarjan stack");
                    on_stack[w as usize] = false;
                    comp[w as usize] = id;
                    has_loop |= node_self_loop[w as usize];
                    size += 1;
                    if w == v {
                        break;
                    }
                }
                sizes.push(size);
                self_loops.push(has_loop);
            }
        }
    }
    (Components { comp, sizes }, self_loops)
}

/// Tarjan over the edges accepted by `keep`.
///
/// Rules such as `circular-dependencies` (by default) pass a filter that drops
/// type-only edges *before* the search, so the result is exact.
pub fn strongly_connected(g: &Graph, keep: &(dyn Fn(&Edge) -> bool + Sync)) -> Scc {
    let (Components { comp, sizes }, self_loops) = tarjan(
        g.module_count(),
        |v| g.out_edges(ModuleId(v as u32)),
        |e: &Edge| keep(e).then(|| e.to.idx()),
    );
    Scc {
        comp,
        sizes,
        self_loops,
    }
}

/// Reusable BFS state, so finding the shortest cycle of every edge does not allocate and clear
/// two `n`-sized vectors per edge. A slot is "set" when its stamp equals the current one.
#[derive(Default)]
struct Scratch {
    stamp: u32,
    seen: Vec<u32>,
    via: Vec<EdgeId>,
    queue: Vec<ModuleId>,
    // Bidirectional BFS state (only grown when a large SCC is searched).
    bwd_seen: Vec<u32>,
    bwd_via: Vec<EdgeId>,
    fwd_next: Vec<ModuleId>,
    bwd_queue: Vec<ModuleId>,
    bwd_next: Vec<ModuleId>,
}

impl Scratch {
    fn begin(&mut self, n: usize) {
        if self.seen.len() < n {
            self.seen.resize(n, 0);
            self.via.resize(n, EdgeId(u32::MAX));
        }
        if self.stamp == u32::MAX {
            self.seen.iter_mut().for_each(|s| *s = 0);
            self.bwd_seen.iter_mut().for_each(|s| *s = 0);
            self.stamp = 0;
        }
        self.stamp += 1;
        self.queue.clear();
    }

    fn begin_bidir(&mut self, n: usize) {
        self.begin(n);
        if self.bwd_seen.len() < n {
            self.bwd_seen.resize(n, 0);
            self.bwd_via.resize(n, EdgeId(u32::MAX));
        }
        self.fwd_next.clear();
        self.bwd_queue.clear();
        self.bwd_next.clear();
    }
}

thread_local! {
    static SCRATCH: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::default());
}

/// Shortest cycle through `edge` scanning compact CSR arrays (`out_targets`/`out_flags` and
/// `in_sources`/`in_flags`), using bidirectional BFS for large SCCs.
pub fn shortest_cycle_compact(
    g: &Graph,
    scc: &Scc,
    edge: EdgeId,
    runtime_only: bool,
    removed: Option<&BitSet>,
) -> Option<Vec<CycleStep>> {
    let e = g.edge(edge);
    if (runtime_only && e.is_type_only())
        || removed.is_some_and(|r| r.contains(e.from.idx()) || r.contains(e.to.idx()))
        || !scc.is_cyclic_pair(e.from, e.to)
    {
        return None;
    }
    let (a, b) = (e.from, e.to);
    if a == b {
        return Some(vec![CycleStep {
            module: a,
            edge: Some(edge),
        }]);
    }
    let comp = scc.component(a);
    let comp_size = scc.component_size(a);
    SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        if comp_size > 64 {
            return shortest_cycle_bidir(g, scc, &mut sc, edge, a, b, comp, runtime_only, removed);
        }
        sc.begin(g.module_count());
        let stamp = sc.stamp;
        sc.seen[b.idx()] = stamp;
        sc.queue.push(b);
        let mut head = 0;
        let mut found = false;
        'bfs: while head < sc.queue.len() {
            let m = sc.queue[head];
            head += 1;
            let range = g.out_edge_range(m);
            let targets = g.out_targets(m);
            let flags = g.out_flags(m);
            for (offset, &to) in targets.iter().enumerate() {
                if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                    continue;
                }
                if sc.seen[to.idx()] == stamp || scc.component(to) != comp {
                    continue;
                }
                if let Some(rem) = removed
                    && rem.contains(to.idx())
                {
                    continue;
                }
                sc.seen[to.idx()] = stamp;
                sc.via[to.idx()] = EdgeId((range.start + offset) as u32);
                if to == a {
                    found = true;
                    break 'bfs;
                }
                sc.queue.push(to);
            }
        }
        if !found {
            return None;
        }
        let mut back: Vec<EdgeId> = vec![];
        let mut cur = a;
        while cur != b {
            let id = sc.via[cur.idx()];
            back.push(id);
            cur = g.edge(id).from;
        }
        back.reverse();
        let mut steps = vec![CycleStep {
            module: a,
            edge: Some(edge),
        }];
        for id in back {
            steps.push(CycleStep {
                module: g.edge(id).from,
                edge: Some(id),
            });
        }
        Some(steps)
    })
}

#[allow(clippy::too_many_arguments)]
fn shortest_cycle_bidir(
    g: &Graph,
    scc: &Scc,
    sc: &mut Scratch,
    edge: EdgeId,
    a: ModuleId,
    b: ModuleId,
    comp: u32,
    runtime_only: bool,
    removed: Option<&BitSet>,
) -> Option<Vec<CycleStep>> {
    sc.begin_bidir(g.module_count());
    let stamp = sc.stamp;
    sc.seen[b.idx()] = stamp;
    sc.bwd_seen[a.idx()] = stamp;
    sc.queue.push(b);
    sc.bwd_queue.push(a);

    let mut meeting: Option<(ModuleId, EdgeId, ModuleId)> = None;

    while !sc.queue.is_empty() && !sc.bwd_queue.is_empty() {
        if sc.queue.len() <= sc.bwd_queue.len() {
            sc.fwd_next.clear();
            for i in 0..sc.queue.len() {
                let u = sc.queue[i];
                let range = g.out_edge_range(u);
                let targets = g.out_targets(u);
                let flags = g.out_flags(u);
                for (offset, &to) in targets.iter().enumerate() {
                    if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                        continue;
                    }
                    if scc.component(to) != comp {
                        continue;
                    }
                    if let Some(rem) = removed
                        && rem.contains(to.idx())
                    {
                        continue;
                    }
                    let eid = EdgeId((range.start + offset) as u32);
                    if sc.bwd_seen[to.idx()] == stamp {
                        meeting = Some((u, eid, to));
                        break;
                    }
                    if sc.seen[to.idx()] != stamp {
                        sc.seen[to.idx()] = stamp;
                        sc.via[to.idx()] = eid;
                        sc.fwd_next.push(to);
                    }
                }
                if meeting.is_some() {
                    break;
                }
            }
            if meeting.is_some() {
                break;
            }
            std::mem::swap(&mut sc.queue, &mut sc.fwd_next);
        } else {
            sc.bwd_next.clear();
            for i in 0..sc.bwd_queue.len() {
                let v = sc.bwd_queue[i];
                let sources = g.in_sources(v);
                let flags = g.in_flags(v);
                let in_eids = g.in_edge_ids(v);
                for (offset, &from) in sources.iter().enumerate() {
                    if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                        continue;
                    }
                    if scc.component(from) != comp {
                        continue;
                    }
                    if let Some(rem) = removed
                        && rem.contains(from.idx())
                    {
                        continue;
                    }
                    let eid = in_eids[offset];
                    if sc.seen[from.idx()] == stamp {
                        meeting = Some((from, eid, v));
                        break;
                    }
                    if sc.bwd_seen[from.idx()] != stamp {
                        sc.bwd_seen[from.idx()] = stamp;
                        sc.bwd_via[from.idx()] = eid;
                        sc.bwd_next.push(from);
                    }
                }
                if meeting.is_some() {
                    break;
                }
            }
            if meeting.is_some() {
                break;
            }
            std::mem::swap(&mut sc.bwd_queue, &mut sc.bwd_next);
        }
    }

    let (meet_u, meet_eid, meet_v) = meeting?;
    let mut fwd_edges: Vec<EdgeId> = vec![];
    let mut cur = meet_u;
    while cur != b {
        let id = sc.via[cur.idx()];
        fwd_edges.push(id);
        cur = g.edge(id).from;
    }
    fwd_edges.reverse();

    let mut steps = Vec::with_capacity(fwd_edges.len() + 4);
    steps.push(CycleStep {
        module: a,
        edge: Some(edge),
    });
    for id in fwd_edges {
        steps.push(CycleStep {
            module: g.edge(id).from,
            edge: Some(id),
        });
    }
    steps.push(CycleStep {
        module: meet_u,
        edge: Some(meet_eid),
    });
    let mut cur = meet_v;
    while cur != a {
        let id = sc.bwd_via[cur.idx()];
        steps.push(CycleStep {
            module: cur,
            edge: Some(id),
        });
        cur = g.edge(id).to;
    }
    Some(steps)
}

/// Shortest cycle through `edge`: `edge.from -> edge.to -> ... -> edge.from`.
///
/// Steps list each module with the edge that leaves it; the last step's edge
/// returns to the first module. `None` if the edge is not on a cycle.
pub fn shortest_cycle(
    g: &Graph,
    scc: &Scc,
    edge: EdgeId,
    keep: &dyn Fn(&Edge) -> bool,
) -> Option<Vec<CycleStep>> {
    let e = g.edge(edge);
    if !keep(e) || !scc.is_cyclic_edge(g, edge) {
        return None;
    }
    let (a, b) = (e.from, e.to);
    if a == b {
        return Some(vec![CycleStep {
            module: a,
            edge: Some(edge),
        }]);
    }
    // BFS b -> a, staying inside the component.
    let comp = scc.component(a);
    SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        sc.begin(g.module_count());
        let stamp = sc.stamp;
        sc.seen[b.idx()] = stamp;
        sc.queue.push(b);
        let mut head = 0;
        let mut found = false;
        'bfs: while head < sc.queue.len() {
            let m = sc.queue[head];
            head += 1;
            for id in g.out_edge_ids(m) {
                let ed = g.edge(id);
                if !keep(ed) || sc.seen[ed.to.idx()] == stamp || scc.component(ed.to) != comp {
                    continue;
                }
                sc.seen[ed.to.idx()] = stamp;
                sc.via[ed.to.idx()] = id;
                if ed.to == a {
                    found = true;
                    break 'bfs;
                }
                sc.queue.push(ed.to);
            }
        }
        if !found {
            return None;
        }
        // Walk back from a to b.
        let mut back: Vec<EdgeId> = vec![];
        let mut cur = a;
        while cur != b {
            let id = sc.via[cur.idx()];
            back.push(id);
            cur = g.edge(id).from;
        }
        back.reverse();
        let mut steps = vec![CycleStep {
            module: a,
            edge: Some(edge),
        }];
        for id in back {
            steps.push(CycleStep {
                module: g.edge(id).from,
                edge: Some(id),
            });
        }
        Some(steps)
    })
}
