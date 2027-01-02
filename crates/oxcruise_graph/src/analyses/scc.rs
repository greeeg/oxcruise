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
    const UNVISITED: u32 = 0;
    const DONE: u32 = u32::MAX;
    // `index[w] == 0`    -> not visited yet (calloc/zero-page initialized)
    // `0 < index[w] < DONE` -> currently on Tarjan's stack (1-based DFS discovery index)
    // `index[w] == DONE` -> already assigned to a finished SCC
    let mut index = vec![UNVISITED; n];
    let mut comp = vec![0u32; n];
    let mut sizes: Vec<u32> = vec![];
    let mut self_loop_nodes: Vec<u32> = vec![];
    let mut stack: Vec<u32> = Vec::with_capacity(n.min(4096));
    let mut next_index = 1u32;
    // (node, position within its out list, lowlink)
    let mut call: Vec<(u32, u32, u32)> = Vec::with_capacity(n.min(4096));

    for root in 0..n as u32 {
        if index[root as usize] != UNVISITED {
            continue;
        }
        let mut v = root;
        let mut vi = root as usize;
        let mut v_idx = next_index;
        next_index += 1;
        index[vi] = v_idx;
        let mut v_low = v_idx;
        stack.push(v);
        let mut p = 0usize;

        loop {
            let items = out(vi);
            let mut descended = false;
            while p < items.len() {
                let item = &items[p];
                p += 1;
                let Some(w) = to(item) else {
                    continue;
                };
                if w == vi {
                    self_loop_nodes.push(v);
                }
                let w_idx = index[w];
                if w_idx == UNVISITED {
                    call.push((v, p as u32, v_low));
                    v = w as u32;
                    vi = w;
                    v_idx = next_index;
                    next_index += 1;
                    index[vi] = v_idx;
                    v_low = v_idx;
                    stack.push(v);
                    p = 0;
                    descended = true;
                    break;
                } else if w_idx < v_low {
                    v_low = w_idx;
                }
            }
            if descended {
                continue;
            }
            if v_low == v_idx {
                let id = sizes.len() as u32;
                let mut size = 0;
                loop {
                    let w = stack.pop().expect("tarjan stack");
                    index[w as usize] = DONE;
                    comp[w as usize] = id;
                    size += 1;
                    if w == v {
                        break;
                    }
                }
                sizes.push(size);
            }
            let Some((pv, pp, mut p_low)) = call.pop() else {
                break;
            };
            if v_low < p_low {
                p_low = v_low;
            }
            v = pv;
            vi = pv as usize;
            v_idx = index[vi];
            v_low = p_low;
            p = pp as usize;
        }
    }
    let mut self_loops = vec![false; sizes.len()];
    for v in self_loop_nodes {
        self_loops[comp[v as usize] as usize] = true;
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
    const UNVISITED: u32 = 0;
    const DONE: u32 = u32::MAX;
    let mut index = vec![UNVISITED; n];
    let mut comp = vec![0u32; n];
    let mut sizes: Vec<u32> = vec![];
    let mut self_loop_nodes: Vec<u32> = vec![];
    let mut stack: Vec<u32> = Vec::with_capacity(n.min(4096));
    let mut next_index = 1u32;
    let mut call: Vec<(u32, u32, u32)> = Vec::with_capacity(n.min(4096));

    for root in 0..n as u32 {
        if index[root as usize] != UNVISITED {
            continue;
        }
        let mut v = root;
        let mut vi = root as usize;
        let mut v_idx = next_index;
        next_index += 1;
        index[vi] = v_idx;
        let mut v_low = v_idx;
        stack.push(v);
        let mut p = 0usize;

        loop {
            if removed.is_none_or(|r| !r.contains(vi)) {
                let mid = ModuleId(v);
                let targets = g.out_targets(mid);
                let flags = g.out_flags(mid);
                let mut descended = false;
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
                        self_loop_nodes.push(v);
                    }
                    let w_idx = index[w];
                    if w_idx == UNVISITED {
                        call.push((v, p as u32, v_low));
                        v = w as u32;
                        vi = w;
                        v_idx = next_index;
                        next_index += 1;
                        index[vi] = v_idx;
                        v_low = v_idx;
                        stack.push(v);
                        p = 0;
                        descended = true;
                        break;
                    } else if w_idx < v_low {
                        v_low = w_idx;
                    }
                }
                if descended {
                    continue;
                }
            }
            if v_low == v_idx {
                let id = sizes.len() as u32;
                let mut size = 0;
                loop {
                    let w = stack.pop().expect("tarjan stack");
                    index[w as usize] = DONE;
                    comp[w as usize] = id;
                    size += 1;
                    if w == v {
                        break;
                    }
                }
                sizes.push(size);
            }
            let Some((pv, pp, mut p_low)) = call.pop() else {
                break;
            };
            if v_low < p_low {
                p_low = v_low;
            }
            v = pv;
            vi = pv as usize;
            v_idx = index[vi];
            v_low = p_low;
            p = pp as usize;
        }
    }
    let mut self_loops = vec![false; sizes.len()];
    for v in self_loop_nodes {
        self_loops[comp[v as usize] as usize] = true;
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
/// `n`-sized vectors per edge. Forward and backward searches share one packed `(stamp, via)` array
/// (their visited sets are disjoint until meeting, so one cache line holds both stamp and edge).
#[derive(Default)]
struct Scratch {
    stamp: u32,
    state: Vec<(u32, EdgeId)>,
    queue: Vec<ModuleId>,
    fwd_next: Vec<ModuleId>,
    bwd_queue: Vec<ModuleId>,
    bwd_next: Vec<ModuleId>,
    path_buf: Vec<(ModuleId, EdgeId)>,
}

impl Scratch {
    fn begin(&mut self, n: usize) {
        if self.state.len() < n {
            self.state.resize(n, (0, EdgeId(u32::MAX)));
        }
        if self.stamp >= u32::MAX - 2 {
            self.state.iter_mut().for_each(|s| s.0 = 0);
            self.stamp = 0;
        }
        self.stamp += 1;
        self.queue.clear();
    }

    fn begin_bidir(&mut self, n: usize) -> (u32, u32) {
        if self.state.len() < n {
            self.state.resize(n, (0, EdgeId(u32::MAX)));
        }
        if self.stamp >= u32::MAX - 2 {
            self.state.iter_mut().for_each(|s| s.0 = 0);
            self.stamp = 0;
        }
        let fwd_stamp = self.stamp + 1;
        let bwd_stamp = self.stamp + 2;
        self.stamp = bwd_stamp;
        self.queue.clear();
        self.fwd_next.clear();
        self.bwd_queue.clear();
        self.bwd_next.clear();
        (fwd_stamp, bwd_stamp)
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
        sc.state[b.idx()].0 = stamp;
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
                if sc.state[to.idx()].0 == stamp || scc.component(to) != comp {
                    continue;
                }
                if let Some(rem) = removed
                    && rem.contains(to.idx())
                {
                    continue;
                }
                sc.state[to.idx()] = (stamp, EdgeId((range.start + offset) as u32));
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
        sc.path_buf.clear();
        let mut cur = a;
        while cur != b {
            let id = sc.state[cur.idx()].1;
            let from = g.edge(id).from;
            sc.path_buf.push((from, id));
            cur = from;
        }
        let mut steps = Vec::with_capacity(sc.path_buf.len() + 1);
        steps.push(CycleStep {
            module: a,
            edge: Some(edge),
        });
        for &(from, id) in sc.path_buf.iter().rev() {
            steps.push(CycleStep {
                module: from,
                edge: Some(id),
            });
        }
        Some(steps)
    })
}

#[expect(clippy::too_many_arguments)]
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
    let (fwd_stamp, bwd_stamp) = sc.begin_bidir(g.module_count());
    let single_comp = scc.component_count() == 1;
    let unfiltered = !runtime_only && removed.is_none();
    sc.state[b.idx()].0 = fwd_stamp;
    sc.state[a.idx()].0 = bwd_stamp;
    sc.queue.push(b);
    sc.bwd_queue.push(a);

    let mut meeting: Option<(ModuleId, EdgeId, ModuleId)> = None;

    while !sc.queue.is_empty() && !sc.bwd_queue.is_empty() {
        if sc.queue.len() <= sc.bwd_queue.len() {
            sc.fwd_next.clear();
            if unfiltered {
                for i in 0..sc.queue.len() {
                    let u = sc.queue[i];
                    let range_start = g.out_edge_range(u).start;
                    let targets = g.out_targets(u);
                    for (offset, &to) in targets.iter().enumerate() {
                        let slot = &mut sc.state[to.idx()];
                        let s = slot.0;
                        if s == fwd_stamp {
                            continue;
                        }
                        if s == bwd_stamp {
                            meeting = Some((u, EdgeId((range_start + offset) as u32), to));
                            break;
                        }
                        if !single_comp && scc.component(to) != comp {
                            continue;
                        }
                        *slot = (fwd_stamp, EdgeId((range_start + offset) as u32));
                        sc.fwd_next.push(to);
                    }
                    if meeting.is_some() {
                        break;
                    }
                }
            } else {
                for i in 0..sc.queue.len() {
                    let u = sc.queue[i];
                    let range_start = g.out_edge_range(u).start;
                    let targets = g.out_targets(u);
                    let flags = g.out_flags(u);
                    for (offset, &to) in targets.iter().enumerate() {
                        if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                            continue;
                        }
                        let slot = &mut sc.state[to.idx()];
                        let s = slot.0;
                        if s == fwd_stamp {
                            continue;
                        }
                        if s == bwd_stamp {
                            meeting = Some((u, EdgeId((range_start + offset) as u32), to));
                            break;
                        }
                        if (!single_comp && scc.component(to) != comp)
                            || removed.is_some_and(|rem| rem.contains(to.idx()))
                        {
                            continue;
                        }
                        *slot = (fwd_stamp, EdgeId((range_start + offset) as u32));
                        sc.fwd_next.push(to);
                    }
                    if meeting.is_some() {
                        break;
                    }
                }
            }
            if meeting.is_some() {
                break;
            }
            std::mem::swap(&mut sc.queue, &mut sc.fwd_next);
        } else {
            sc.bwd_next.clear();
            if unfiltered {
                for i in 0..sc.bwd_queue.len() {
                    let v = sc.bwd_queue[i];
                    let sources = g.in_sources(v);
                    let in_eids = g.in_edge_ids(v);
                    for (offset, &from) in sources.iter().enumerate() {
                        let slot = &mut sc.state[from.idx()];
                        let s = slot.0;
                        if s == bwd_stamp {
                            continue;
                        }
                        if s == fwd_stamp {
                            meeting = Some((from, in_eids[offset], v));
                            break;
                        }
                        if !single_comp && scc.component(from) != comp {
                            continue;
                        }
                        *slot = (bwd_stamp, in_eids[offset]);
                        sc.bwd_next.push(from);
                    }
                    if meeting.is_some() {
                        break;
                    }
                }
            } else {
                for i in 0..sc.bwd_queue.len() {
                    let v = sc.bwd_queue[i];
                    let sources = g.in_sources(v);
                    let flags = g.in_flags(v);
                    let in_eids = g.in_edge_ids(v);
                    for (offset, &from) in sources.iter().enumerate() {
                        if runtime_only && (flags[offset] & EDGE_FLAG_TYPE_ONLY) != 0 {
                            continue;
                        }
                        let slot = &mut sc.state[from.idx()];
                        let s = slot.0;
                        if s == bwd_stamp {
                            continue;
                        }
                        if s == fwd_stamp {
                            meeting = Some((from, in_eids[offset], v));
                            break;
                        }
                        if (!single_comp && scc.component(from) != comp)
                            || removed.is_some_and(|rem| rem.contains(from.idx()))
                        {
                            continue;
                        }
                        *slot = (bwd_stamp, in_eids[offset]);
                        sc.bwd_next.push(from);
                    }
                    if meeting.is_some() {
                        break;
                    }
                }
            }
            if meeting.is_some() {
                break;
            }
            std::mem::swap(&mut sc.bwd_queue, &mut sc.bwd_next);
        }
    }

    let (meet_u, meet_eid, meet_v) = meeting?;
    sc.path_buf.clear();
    let mut cur = meet_u;
    while cur != b {
        let id = sc.state[cur.idx()].1;
        let from = g.edge(id).from;
        sc.path_buf.push((from, id));
        cur = from;
    }

    let mut steps = Vec::with_capacity(sc.path_buf.len() + 4);
    steps.push(CycleStep {
        module: a,
        edge: Some(edge),
    });
    for &(from, id) in sc.path_buf.iter().rev() {
        steps.push(CycleStep {
            module: from,
            edge: Some(id),
        });
    }
    steps.push(CycleStep {
        module: meet_u,
        edge: Some(meet_eid),
    });
    let mut cur = meet_v;
    while cur != a {
        let id = sc.state[cur.idx()].1;
        steps.push(CycleStep {
            module: cur,
            edge: Some(id),
        });
        cur = g.edge_target(id);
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
        let mut sc_guard = cell.borrow_mut();
        let sc = &mut *sc_guard;
        sc.begin(g.module_count());
        let stamp = sc.stamp;
        sc.state[b.idx()].0 = stamp;
        sc.queue.push(b);
        let mut head = 0;
        let mut found = false;
        'bfs: while head < sc.queue.len() {
            let m = sc.queue[head];
            head += 1;
            for id in g.out_edge_ids(m) {
                let ed = g.edge(id);
                if !keep(ed) || sc.state[ed.to.idx()].0 == stamp || scc.component(ed.to) != comp {
                    continue;
                }
                sc.state[ed.to.idx()] = (stamp, id);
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
        sc.path_buf.clear();
        let mut cur = a;
        while cur != b {
            let id = sc.state[cur.idx()].1;
            let from = g.edge(id).from;
            sc.path_buf.push((from, id));
            cur = from;
        }
        let mut steps = Vec::with_capacity(sc.path_buf.len() + 1);
        steps.push(CycleStep {
            module: a,
            edge: Some(edge),
        });
        for &(from, id) in sc.path_buf.iter().rev() {
            steps.push(CycleStep {
                module: from,
                edge: Some(id),
            });
        }
        Some(steps)
    })
}
