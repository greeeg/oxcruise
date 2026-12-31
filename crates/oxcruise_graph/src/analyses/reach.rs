use oxcruise_core::{CycleStep, EDGE_FLAG_TYPE_ONLY, Edge, EdgeId, Graph, ModuleId};

use super::BitSet;

const NO_PRED: u32 = u32::MAX;

/// Everything reachable from a set of start modules, with the edge that
/// first reached each module (so a path can be reported).
#[derive(Debug, Clone)]
pub struct Reach {
    pub reached: BitSet,
    /// `NO_PRED` means start/none; otherwise the incoming `EdgeId.0` (4 bytes/node).
    pred: Vec<u32>,
    /// Modules reached by the last search, in visiting order.
    visited: Vec<ModuleId>,
}

impl Reach {
    pub fn contains(&self, m: ModuleId) -> bool {
        self.reached.contains(m.idx())
    }

    /// Path from a start module to `target`, or `None` if unreachable (or `target` is a start).
    pub fn path_to(&self, g: &Graph, target: ModuleId) -> Option<Vec<CycleStep>> {
        if !self.contains(target) {
            return None;
        }
        let mut edges = vec![];
        let mut cur = target;
        while self.pred[cur.idx()] != NO_PRED {
            let id = EdgeId(self.pred[cur.idx()]);
            edges.push(id);
            cur = g.edge(id).from;
        }
        edges.reverse();
        let mut steps: Vec<CycleStep> = edges
            .iter()
            .map(|&id| CycleStep {
                module: g.edge(id).from,
                edge: Some(id),
            })
            .collect();
        if steps.is_empty() {
            return None;
        }
        steps.push(CycleStep {
            module: target,
            edge: None,
        });
        Some(steps)
    }
}

/// Breadth-first search over edges accepted by `keep`. Start modules are reached at depth zero.
pub fn reach_from(g: &Graph, starts: &[ModuleId], keep: &dyn Fn(&Edge) -> bool) -> Reach {
    let mut reach = Reach::new(g.module_count());
    reach.run(g, starts, keep);
    reach
}

impl Reach {
    /// An empty result for a graph of `n` modules, to be filled by [`Reach::run`].
    pub fn new(n: usize) -> Self {
        Self {
            reached: BitSet::new(n),
            pred: vec![NO_PRED; n],
            visited: Vec::with_capacity(n),
        }
    }

    /// Search again into the same buffers. Only what the previous search touched is cleared, so
    /// many searches from different starts cost what they visit, not the size of the graph.
    pub fn run(&mut self, g: &Graph, starts: &[ModuleId], keep: &dyn Fn(&Edge) -> bool) {
        self.reset_state(g.module_count());
        for &s in starts {
            if self.reached.insert(s.idx()) {
                self.pred[s.idx()] = NO_PRED;
                self.visited.push(s);
            }
        }
        // `visited` doubles as the queue: it only grows, and `head` walks it
        let mut head = 0;
        while head < self.visited.len() {
            let m = self.visited[head];
            head += 1;
            for id in g.out_edge_ids(m) {
                let e = g.edge(id);
                if keep(e) && self.reached.insert(e.to.idx()) {
                    self.pred[e.to.idx()] = id.0;
                    self.visited.push(e.to);
                }
            }
        }
    }

    /// Like [`Reach::run`], following all edges using the compact CSR `out_targets` array.
    pub fn run_all(&mut self, g: &Graph, starts: &[ModuleId]) {
        self.reset_state(g.module_count());
        for &s in starts {
            if self.reached.insert(s.idx()) {
                self.pred[s.idx()] = NO_PRED;
                self.visited.push(s);
            }
        }
        let mut head = 0;
        while head < self.visited.len() {
            let m = self.visited[head];
            head += 1;
            let range_start = g.out_edge_range(m).start;
            let targets = g.out_targets(m);
            for (offset, &to) in targets.iter().enumerate() {
                if self.reached.insert(to.idx()) {
                    self.pred[to.idx()] = (range_start + offset) as u32;
                    self.visited.push(to);
                }
            }
        }
    }

    /// Like [`Reach::run_all`], skipping targets in `excluded` (compact CSR scan).
    pub fn run_excluding_targets(&mut self, g: &Graph, starts: &[ModuleId], excluded: &BitSet) {
        self.reset_state(g.module_count());
        for &s in starts {
            if self.reached.insert(s.idx()) {
                self.pred[s.idx()] = NO_PRED;
                self.visited.push(s);
            }
        }
        let mut head = 0;
        while head < self.visited.len() {
            let m = self.visited[head];
            head += 1;
            let range_start = g.out_edge_range(m).start;
            let targets = g.out_targets(m);
            for (offset, &to) in targets.iter().enumerate() {
                if !excluded.contains(to.idx()) && self.reached.insert(to.idx()) {
                    self.pred[to.idx()] = (range_start + offset) as u32;
                    self.visited.push(to);
                }
            }
        }
    }

    /// Like [`Reach::run_all`], not traversing outgoing edges of modules in `excluded` (compact CSR scan).
    pub fn run_excluding_sources(&mut self, g: &Graph, starts: &[ModuleId], excluded: &BitSet) {
        self.reset_state(g.module_count());
        for &s in starts {
            if self.reached.insert(s.idx()) {
                self.pred[s.idx()] = NO_PRED;
                self.visited.push(s);
            }
        }
        let mut head = 0;
        while head < self.visited.len() {
            let m = self.visited[head];
            head += 1;
            if excluded.contains(m.idx()) {
                continue;
            }
            let range_start = g.out_edge_range(m).start;
            let targets = g.out_targets(m);
            for (offset, &to) in targets.iter().enumerate() {
                if self.reached.insert(to.idx()) {
                    self.pred[to.idx()] = (range_start + offset) as u32;
                    self.visited.push(to);
                }
            }
        }
    }

    /// Like [`Reach::run_all`], skipping `import type` / `export type` edges.
    pub fn run_runtime(&mut self, g: &Graph, starts: &[ModuleId]) {
        self.reset_state(g.module_count());
        for &s in starts {
            if self.reached.insert(s.idx()) {
                self.pred[s.idx()] = NO_PRED;
                self.visited.push(s);
            }
        }
        let mut head = 0;
        while head < self.visited.len() {
            let m = self.visited[head];
            head += 1;
            let range_start = g.out_edge_range(m).start;
            let targets = g.out_targets(m);
            let flags = g.out_flags(m);
            for (offset, (&to, &flag)) in targets.iter().zip(flags).enumerate() {
                if flag & EDGE_FLAG_TYPE_ONLY == 0 && self.reached.insert(to.idx()) {
                    self.pred[to.idx()] = (range_start + offset) as u32;
                    self.visited.push(to);
                }
            }
        }
    }

    fn reset_state(&mut self, n: usize) {
        assert_eq!(self.pred.len(), n, "graph size changed");
        if self.visited.len() < n / 64 {
            for m in self.visited.drain(..) {
                self.reached.remove(m.idx());
            }
        } else {
            self.visited.clear();
            self.reached.clear();
        }
    }
}

/// The modules with a path of at least one edge to some module of `targets`.
pub fn can_reach(g: &Graph, targets: &BitSet) -> BitSet {
    let mut found = BitSet::new(g.module_count());
    let mut queue: Vec<ModuleId> = vec![];
    let visit_dependents = |m: ModuleId, found: &mut BitSet, queue: &mut Vec<ModuleId>| {
        for &from in g.in_sources(m) {
            if found.insert(from.idx()) {
                queue.push(from);
            }
        }
    };
    for t in targets.iter() {
        visit_dependents(ModuleId(t as u32), &mut found, &mut queue);
    }
    while let Some(m) = queue.pop() {
        visit_dependents(m, &mut found, &mut queue);
    }
    found
}

/// The modules with a path of at least one non-type-only edge to some module of `targets`.
pub fn can_reach_runtime(g: &Graph, targets: &BitSet) -> BitSet {
    let mut found = BitSet::new(g.module_count());
    let mut queue: Vec<ModuleId> = vec![];
    let visit_dependents = |m: ModuleId, found: &mut BitSet, queue: &mut Vec<ModuleId>| {
        for (&from, &flag) in g.in_sources(m).iter().zip(g.in_flags(m)) {
            if flag & EDGE_FLAG_TYPE_ONLY == 0 && found.insert(from.idx()) {
                queue.push(from);
            }
        }
    };
    for t in targets.iter() {
        visit_dependents(ModuleId(t as u32), &mut found, &mut queue);
    }
    while let Some(m) = queue.pop() {
        visit_dependents(m, &mut found, &mut queue);
    }
    found
}
