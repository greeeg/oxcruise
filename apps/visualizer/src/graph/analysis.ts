import type { Model } from "../data/model";
import {
  DIFF_REMOVED,
  EDGE_DIFF_REMOVED,
  EDGE_ERROR,
  EDGE_TYPE_ONLY,
  EDGE_WARN,
  MOD_DEV_ENTRY,
  MOD_ENTRY,
  MOD_ORPHAN,
} from "../data/types";
import { formatNumber } from "../ui/format";

export interface TraversalOpts {
  /** Include type-only edges (default: true). */
  types?: boolean;
  /** Restrict traversal to local modules (default: false). */
  localOnly?: boolean;
}

export interface ShortestPathResult {
  modules: number[];
  edges: number[];
}

/** Shortest dependency path from `fromMod` to `toMod` via BFS over CSR. */
export function shortestPath(
  model: Model,
  fromMod: number,
  toMod: number,
  opts: TraversalOpts = {},
): ShortestPathResult | null {
  if (fromMod < 0 || toMod < 0 || fromMod >= model.nMods || toMod >= model.nMods) return null;
  if (fromMod === toMod) return { modules: [fromMod], edges: [] };
  const types = opts.types ?? true;
  const localOnly = opts.localOnly ?? false;
  const parentMod = new Int32Array(model.nMods).fill(-1);
  const parentEdge = new Int32Array(model.nMods).fill(-1);
  parentMod[fromMod] = fromMod;
  const queue = new Int32Array(model.nMods);
  let head = 0;
  let tail = 0;
  queue[tail++] = fromMod;

  while (head < tail) {
    const cur = queue[head++];
    for (let i = model.outStart[cur]; i < model.outStart[cur + 1]; i++) {
      const e = model.outEdge[i];
      if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
      if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
      const next = model.edgeTo[e];
      if (model.modDiff(next) === DIFF_REMOVED) continue;
      if (localOnly && model.modKind[next] !== 0) continue;
      if (parentMod[next] !== -1) continue;
      parentMod[next] = cur;
      parentEdge[next] = e;
      if (next === toMod) {
        const modules: number[] = [];
        const edges: number[] = [];
        let m = toMod;
        while (m !== fromMod) {
          modules.push(m);
          edges.push(parentEdge[m]);
          m = parentMod[m];
        }
        modules.push(fromMod);
        modules.reverse();
        edges.reverse();
        return { modules, edges };
      }
      queue[tail++] = next;
    }
  }
  return null;
}

export interface BlastRadiusResult {
  /** Total transitive dependents (excluding seed modules themselves). */
  total: number;
  /** Direct importers (depth === 1). */
  direct: number;
  maxDepth: number;
  /** Count of impacted modules at each depth >= 1 (`byDepth[0]` = depth 1). */
  byDepth: number[];
  /** Top impacted folders, largest first. */
  topFolders: { dir: number; count: number }[];
  /** Distinct workspace package names impacted. */
  affectedPackages: string[];
  /** All impacted module ids (depth >= 1). */
  modules: number[];
}

/** Reverse BFS from `seedMods` over `inEdge`: measures transitive blast radius. */
export function blastRadius(
  model: Model,
  seedMods: readonly number[],
  opts: TraversalOpts = {},
): BlastRadiusResult {
  const types = opts.types ?? true;
  const dist = new Int32Array(model.nMods).fill(-1);
  const queue = new Int32Array(model.nMods);
  let head = 0;
  let tail = 0;
  for (const m of seedMods) {
    if (m >= 0 && m < model.nMods && dist[m] === -1) {
      dist[m] = 0;
      queue[tail++] = m;
    }
  }

  let maxDepth = 0;
  const byDepth: number[] = [];
  const folderCounts = new Map<number, number>();
  const pkgSet = new Set<string>();
  const impacted: number[] = [];

  while (head < tail) {
    const cur = queue[head++];
    const nextDist = dist[cur] + 1;
    for (let i = model.inStart[cur]; i < model.inStart[cur + 1]; i++) {
      const e = model.inEdge[i];
      if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
      if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
      const from = model.edgeFrom[e];
      if (model.modDiff(from) === DIFF_REMOVED) continue;
      if (model.modKind[from] !== 0) continue;
      if (dist[from] !== -1) continue;
      dist[from] = nextDist;
      queue[tail++] = from;
      impacted.push(from);
      if (nextDist > maxDepth) maxDepth = nextDist;
      byDepth[nextDist - 1] = (byDepth[nextDist - 1] ?? 0) + 1;
      const d = model.modDir[from];
      folderCounts.set(d, (folderCounts.get(d) ?? 0) + 1);
      const pkg = model.workspacePkgOfNode(model.nodeOfMod(from));
      if (pkg) pkgSet.add(pkg);
    }
  }

  const topFolders = [...folderCounts]
    .map(([dir, count]) => ({ dir, count }))
    .sort((a, b) => b.count - a.count || a.dir - b.dir)
    .slice(0, 8);

  return {
    total: impacted.length,
    direct: byDepth[0] ?? 0,
    maxDepth,
    byDepth,
    topFolders,
    affectedPackages: [...pkgSet].sort(),
    modules: impacted,
  };
}

export interface CycleScc {
  /** Modules in the strongly connected component, sorted by module id. */
  modules: number[];
  /** Number of edges whose endpoints are both inside this SCC. */
  internalEdges: number;
  /** Distinct folders spanned by this SCC. */
  folders: number;
}

/** Iterative Tarjan SCC over local modules. Returns SCCs of size >= 2 (or self-loops), largest first. */
export function allCycles(model: Model, opts: { types?: boolean } = {}): CycleScc[] {
  const types = opts.types ?? true;
  const n = model.nMods;
  const index = new Int32Array(n).fill(-1);
  const lowlink = new Int32Array(n);
  const onStack = new Uint8Array(n);
  const stack: number[] = [];
  let curIndex = 0;
  const rawSccs: number[][] = [];

  // Iterative DFS frames: [node, nextOutOffset]
  const callNode = new Int32Array(n);
  const callEdge = new Int32Array(n);

  for (let start = 0; start < n; start++) {
    if (model.modKind[start] !== 0 || model.modDiff(start) === DIFF_REMOVED || index[start] !== -1)
      continue;
    let sp = 0;
    callNode[0] = start;
    callEdge[0] = model.outStart[start];
    index[start] = lowlink[start] = curIndex++;
    stack.push(start);
    onStack[start] = 1;

    while (sp >= 0) {
      const v = callNode[sp];
      const end = model.outStart[v + 1];
      let ei = callEdge[sp];
      let descended = false;
      while (ei < end) {
        const e = model.outEdge[ei++];
        if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
        if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
        const w = model.edgeTo[e];
        if (model.modKind[w] !== 0 || model.modDiff(w) === DIFF_REMOVED) continue;
        if (index[w] === -1) {
          callEdge[sp] = ei;
          sp++;
          callNode[sp] = w;
          callEdge[sp] = model.outStart[w];
          index[w] = lowlink[w] = curIndex++;
          stack.push(w);
          onStack[w] = 1;
          descended = true;
          break;
        } else if (onStack[w]) {
          if (index[w] < lowlink[v]) lowlink[v] = index[w];
        }
      }
      if (descended) continue;

      if (lowlink[v] === index[v]) {
        const comp: number[] = [];
        for (;;) {
          const w = stack.pop()!;
          onStack[w] = 0;
          comp.push(w);
          if (w === v) break;
        }
        if (comp.length > 1) {
          comp.sort((a, b) => a - b);
          rawSccs.push(comp);
        } else {
          // Check self-loop
          const m = comp[0];
          for (let i = model.outStart[m]; i < model.outStart[m + 1]; i++) {
            const e = model.outEdge[i];
            if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
            if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
            if (model.edgeTo[e] === m) {
              rawSccs.push(comp);
              break;
            }
          }
        }
      }
      sp--;
      if (sp >= 0) {
        const parent = callNode[sp];
        if (lowlink[v] < lowlink[parent]) lowlink[parent] = lowlink[v];
      }
    }
  }

  const out: CycleScc[] = rawSccs.map((modules) => {
    const set = new Set(modules);
    let internalEdges = 0;
    const dirs = new Set<number>();
    for (const m of modules) {
      dirs.add(model.modDir[m]);
      for (let i = model.outStart[m]; i < model.outStart[m + 1]; i++) {
        const e = model.outEdge[i];
        if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
        if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
        if (set.has(model.edgeTo[e])) internalEdges++;
      }
    }
    return { modules, internalEdges, folders: dirs.size };
  });

  out.sort(
    (a, b) =>
      b.modules.length - a.modules.length ||
      b.internalEdges - a.internalEdges ||
      a.modules[0] - b.modules[0],
  );
  return out;
}

export interface CycleCutCandidate {
  from: number;
  to: number;
  edge: number;
  /** Lower score = easier to break. */
  score: number;
  typeOnly: boolean;
  symbolCount: number | null;
  reason: string;
}

/** Rank each hop of a cycle by how easy it is to break. Best (lowest score) first. */
export function adviseCycleCut(model: Model, cycleModules: readonly number[]): CycleCutCandidate[] {
  if (cycleModules.length < 2) return [];
  const candidates: CycleCutCandidate[] = [];
  for (let i = 0; i < cycleModules.length; i++) {
    const from = cycleModules[i];
    const to = cycleModules[(i + 1) % cycleModules.length];
    const edges = model.findEdges(from, to);
    if (edges.length === 0) continue;
    const edge = edges[0];
    const allTypeOnly = edges.every((e) => (model.edgeFlags[e] & EDGE_TYPE_ONLY) !== 0);
    const syms = model.edgeSymbolNames(edge);
    const symbolCount = Array.isArray(syms) ? syms.length : null;
    const sameFolder = model.modDir[from] === model.modDir[to];
    const fanIn = model.modCa[to];

    let score = 100;
    const reasons: string[] = [];
    if (allTypeOnly) {
      score -= 60;
      reasons.push("type-only import");
    }
    if (symbolCount !== null) {
      if (symbolCount === 0) {
        score -= 25;
        reasons.push("side-effect import");
      } else if (symbolCount === 1) {
        score -= 30;
        reasons.push("1 symbol imported");
      } else if (symbolCount <= 3) {
        score -= 15;
        reasons.push(`${formatNumber(symbolCount)} symbols imported`);
      } else {
        score += Math.min(20, symbolCount);
        reasons.push(`${formatNumber(symbolCount)} symbols imported`);
      }
    } else if (syms === "*") {
      score += 20;
      reasons.push("namespace / star import");
    }
    if (!sameFolder) {
      score -= 8;
      reasons.push("cross-folder edge");
    }
    score += Math.min(30, fanIn);
    if (reasons.length === 0) {
      reasons.push(`${formatNumber(fanIn)} incoming dependent${fanIn === 1 ? "" : "s"}`);
    }

    candidates.push({
      from,
      to,
      edge,
      score,
      typeOnly: allTypeOnly,
      symbolCount,
      reason: reasons.join(" · "),
    });
  }
  candidates.sort((a, b) => a.score - b.score || a.edge - b.edge);
  return candidates;
}

export interface CouplingHotspots {
  /** Highest afferent coupling (Ca): core hubs depended on by many modules. */
  coreHubs: number[];
  /** Highest efferent coupling (Ce): god modules importing many modules. */
  highFanOut: number[];
  /** High instability with meaningful dependents (Ca >= 3 && I >= 0.7). */
  instabilityRisk: number[];
  /** Declared production + dev entry points. */
  entries: number[];
  /** Orphan local modules. */
  orphans: number[];
}

export function couplingHotspots(
  model: Model,
  opts: { types?: boolean; limit?: number } = {},
): CouplingHotspots {
  const types = opts.types ?? true;
  const limit = opts.limit ?? 20;
  const locals: number[] = [];
  const entries: number[] = [];
  const orphans: number[] = [];
  const ca = new Int32Array(model.nMods);
  const ce = new Int32Array(model.nMods);
  const inst = new Float32Array(model.nMods);

  for (let m = 0; m < model.nMods; m++) {
    if (model.modKind[m] !== 0 || model.modDiff(m) === DIFF_REMOVED) continue;
    locals.push(m);
    const f = model.modFlags[m];
    if (f & (MOD_ENTRY | MOD_DEV_ENTRY)) entries.push(m);
    if (f & MOD_ORPHAN) orphans.push(m);
    const met = model.moduleMetrics(m, types);
    ca[m] = met.ca;
    ce[m] = met.ce;
    inst[m] = met.instability;
  }

  const topBy = (
    list: number[],
    filter: (m: number) => boolean,
    cmp: (a: number, b: number) => number,
  ) =>
    list
      .filter(filter)
      .sort((a, b) => cmp(a, b) || a - b)
      .slice(0, limit);

  const byPath = (a: number, b: number) => {
    const pa = model.modPaths[a];
    const pb = model.modPaths[b];
    return pa < pb ? -1 : pa > pb ? 1 : 0;
  };

  return {
    coreHubs: topBy(
      locals,
      (m) => ca[m] > 0,
      (a, b) => ca[b] - ca[a],
    ),
    highFanOut: topBy(
      locals,
      (m) => ce[m] > 0,
      (a, b) => ce[b] - ce[a],
    ),
    instabilityRisk: topBy(
      locals,
      (m) => ca[m] >= 3 && inst[m] >= 0.7,
      (a, b) => inst[b] - inst[a] || ca[b] - ca[a],
    ),
    entries: entries.sort(byPath),
    orphans: orphans.sort(byPath),
  };
}

export interface LayerCell {
  from: number;
  to: number;
  count: number;
  typeOnly: number;
  allowed: boolean;
  violations: number;
}

export interface LayerMatrixResult {
  names: string[];
  cells: LayerCell[][];
  moduleCounts: number[];
}

export function layerMatrix(
  model: Model,
  opts: { types?: boolean } = {},
): LayerMatrixResult | null {
  const layers = model.data.layers;
  if (!layers || layers.names.length === 0) return null;
  const types = opts.types ?? true;
  const n = layers.names.length;
  const moduleCounts = new Array<number>(n).fill(0);
  for (let m = 0; m < model.nMods; m++) {
    if (model.modDiff(m) === DIFF_REMOVED) continue;
    const l = layers.moduleLayer[m] ?? -1;
    if (l >= 0 && l < n) moduleCounts[l]++;
  }

  const cells: LayerCell[][] = Array.from({ length: n }, (_row, from) =>
    Array.from({ length: n }, (_col, to) => {
      const rule = layers.allow[from];
      const allowed = from === to ? true : rule === null ? layers.defaultAllow : rule.includes(to);
      return { from, to, count: 0, typeOnly: 0, allowed, violations: 0 };
    }),
  );

  for (let e = 0; e < model.edgeFrom.length; e++) {
    if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
    const f = model.edgeFlags[e];
    if (!types && f & EDGE_TYPE_ONLY) continue;
    const fromL = layers.moduleLayer[model.edgeFrom[e]] ?? -1;
    const toL = layers.moduleLayer[model.edgeTo[e]] ?? -1;
    if (fromL < 0 || toL < 0 || fromL >= n || toL >= n) continue;
    const cell = cells[fromL][toL];
    cell.count++;
    if (f & EDGE_TYPE_ONLY) cell.typeOnly++;
    if (f & (EDGE_ERROR | EDGE_WARN)) cell.violations++;
  }

  return { names: layers.names, cells, moduleCounts };
}

export interface WorkspacePkgRow {
  index: number;
  name: string;
  dir: string;
  dirId: number;
  modules: number;
  errors: number;
  warnings: number;
  /** Number of distinct workspace packages that depend on this package. */
  ca: number;
  /** Number of distinct workspace packages this package depends on. */
  ce: number;
  instability: number;
}

export interface WorkspacePackageMatrixResult {
  packages: WorkspacePkgRow[];
  /** Cross-package edge counts: `edges[fromPkg][toPkg]`. */
  edges: number[][];
  /** Pairs `[a, b]` with mutual cross-package dependencies (`edges[a][b] > 0 && edges[b][a] > 0`). */
  mutualCycles: [number, number][];
}

export function workspacePackageMatrix(
  model: Model,
  opts: { types?: boolean } = {},
): WorkspacePackageMatrixResult | null {
  const wps = model.data.workspacePackages;
  if (!wps || wps.length === 0) return null;
  const types = opts.types ?? true;
  const n = wps.length;
  const edges: number[][] = Array.from({ length: n }, () => new Array<number>(n).fill(0));
  const modCounts = new Array<number>(n).fill(0);
  const errCounts = new Array<number>(n).fill(0);
  const warnCounts = new Array<number>(n).fill(0);

  for (let m = 0; m < model.nMods; m++) {
    if (model.modKind[m] !== 0 || model.modDiff(m) === DIFF_REMOVED) continue;
    const pkg = model.dirWorkspacePkg[model.modDir[m]];
    if (pkg < 0 || pkg >= n) continue;
    modCounts[pkg]++;
    errCounts[pkg] += model.modErrors[m];
    warnCounts[pkg] += model.modWarnings[m];
  }

  for (let e = 0; e < model.edgeFrom.length; e++) {
    if (model.edgeDiff(e) === EDGE_DIFF_REMOVED) continue;
    if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
    const a = model.dirWorkspacePkg[model.modDir[model.edgeFrom[e]]];
    const b = model.dirWorkspacePkg[model.modDir[model.edgeTo[e]]];
    if (a >= 0 && b >= 0 && a !== b) edges[a][b]++;
  }

  const packages: WorkspacePkgRow[] = wps.map((wp, i) => {
    let ca = 0;
    let ce = 0;
    for (let j = 0; j < n; j++) {
      if (j === i) continue;
      if (edges[j][i] > 0) ca++;
      if (edges[i][j] > 0) ce++;
    }
    return {
      index: i,
      name: wp.name,
      dir: wp.dir,
      dirId: model.dirByPathOrRoot(wp.dir),
      modules: modCounts[i],
      errors: errCounts[i],
      warnings: warnCounts[i],
      ca,
      ce,
      instability: ca + ce === 0 ? 0 : ce / (ca + ce),
    };
  });

  const mutualCycles: [number, number][] = [];
  for (let i = 0; i < n; i++) {
    for (let j = i + 1; j < n; j++) {
      if (edges[i][j] > 0 && edges[j][i] > 0) mutualCycles.push([i, j]);
    }
  }

  return { packages, edges, mutualCycles };
}
