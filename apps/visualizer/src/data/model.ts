import type { VizData, VizPackageChange } from "./types";
import {
  DIFF_ADDED,
  DIFF_IMPACTED,
  DIFF_MODIFIED,
  DIFF_REMOVED,
  DIFF_UNCHANGED,
  EDGE_DIFF_ADDED,
  EDGE_DIFF_REMOVED,
  EDGE_TYPE_ONLY,
  KIND_ALIASED,
  KIND_CALL,
  KIND_DYNAMIC,
  KIND_EXPORT,
  KIND_JSDOC,
  KIND_REQUIRE,
  KIND_TYPE_ONLY,
  KIND_URL,
  KIND_WORKER,
  MOD_DEV_ENTRY,
  MOD_ENTRY,
  VIOL_DIFF_ADDED,
  VIOL_DIFF_RESOLVED,
} from "./types";

export interface ExportImporter {
  from: number;
  edge: number;
  viaStar: boolean;
}

/**
 * The decoded payload. Folders and modules share one id space ("nodes"): folder `d` is node `d`,
 * module `m` is node `nDirs + m`. Edges are in CSR form so a walk allocates nothing.
 */
export class Model {
  readonly nDirs: number;
  readonly nMods: number;
  readonly dirParent: Int32Array;
  readonly modDir: Int32Array;
  readonly modFlags: Uint8Array;
  readonly modKind: Uint8Array;
  readonly modPackage: Int32Array;
  readonly dirPaths: string[];
  readonly modPaths: string[];
  readonly childDirs: number[][];
  readonly childMods: number[][];
  /** Pre-order index of each folder, and the last pre-order index in its subtree. */
  readonly dirPre: Int32Array;
  readonly dirPost: Int32Array;
  /** Folders between a folder and the root; the root is 0. */
  readonly dirDepth: Int32Array;
  /** Rolled up over the whole subtree of each folder. */
  readonly dirModules: Int32Array;
  readonly dirViolations: Int32Array;
  readonly dirErrors: Int32Array;
  readonly dirWarnings: Int32Array;
  readonly dirEntries: Int32Array;
  /** Decoded diff arrays (`null` when `data.diff` is absent — zero allocation on non-diff runs). */
  readonly modDiffStatus: Uint8Array | null;
  readonly modBlastDepth: Int16Array | null;
  readonly edgeDiffStatus: Uint8Array | null;
  readonly violDiffStatus: Uint8Array | null;
  readonly dirAdded: Int32Array | null;
  readonly dirRemoved: Int32Array | null;
  readonly dirModified: Int32Array | null;
  readonly dirImpacted: Int32Array | null;
  readonly dirMinBlastDepth: Int16Array | null;
  private readonly pkgChangeByName: Map<string, VizPackageChange> | null;
  /** Index into `data.workspacePackages` if `dir` is inside one, or -1. */
  readonly dirWorkspacePkg: Int32Array;
  readonly modViolations: Int32Array;
  readonly modErrors: Int32Array;
  readonly modWarnings: Int32Array;
  /** Coupling metrics per module (all edges, distinct modules, self-imports excluded). */
  readonly modCa: Int32Array;
  readonly modCe: Int32Array;
  readonly modInstability: Float32Array;
  /** Edge ids that leave / enter each module, `outStart[m]..outStart[m + 1]`. */
  readonly outStart: Int32Array;
  readonly outEdge: Int32Array;
  readonly inStart: Int32Array;
  readonly inEdge: Int32Array;
  readonly edgeFrom: Int32Array;
  readonly edgeTo: Int32Array;
  readonly edgeFlags: Uint8Array;
  readonly edgeKinds: Uint16Array;
  readonly edgeLine: Int32Array;
  readonly violationsOf: Map<number, number[]>;
  /** Violation indices associated with each edge id (dependency, cycle hops, reachability hops). */
  readonly edgeViolations: Map<number, number[]>;
  /** `file`-kind violations anchored to their nearest folder id. */
  readonly dirFileViolations: Map<number, number[]>;
  private readonly dirByPath: Map<string, number>;
  private readonly modByPath: Map<string, number>;
  readonly lowerPaths: string[];
  private readonly dirLayerCache: Int32Array | null;

  constructor(readonly data: VizData) {
    const { dirs, modules, edges } = data;
    const nDirs = (this.nDirs = dirs.name.length);
    const nMods = (this.nMods = modules.name.length);
    this.dirParent = Int32Array.from(dirs.parent);
    this.modDir = Int32Array.from(modules.dir);
    this.modFlags = Uint8Array.from(modules.flags);
    this.modKind = Uint8Array.from(modules.kind);
    this.modPackage = Int32Array.from(modules.package);

    this.dirPaths = new Array(nDirs);
    this.childDirs = Array.from({ length: nDirs }, () => []);
    this.childMods = Array.from({ length: nDirs }, () => []);
    this.dirPaths[0] = "";
    for (let d = 1; d < nDirs; d++) {
      const p = dirs.parent[d];
      this.dirPaths[d] = p === 0 ? dirs.name[d] : `${this.dirPaths[p]}/${dirs.name[d]}`;
      this.childDirs[p].push(d);
    }
    this.modPaths = new Array(nMods);
    for (let m = 0; m < nMods; m++) {
      const d = modules.dir[m];
      this.modPaths[m] = d === 0 ? modules.name[m] : `${this.dirPaths[d]}/${modules.name[m]}`;
      this.childMods[d].push(m);
    }
    if (data.diff && data.diff.removedModules > 0) {
      const dirtyDirs = new Set<number>();
      for (let m = data.diff.removedModStart; m < nMods; m++) {
        dirtyDirs.add(modules.dir[m]);
      }
      for (const d of dirtyDirs) {
        if (this.childMods[d].length > 1) {
          this.childMods[d].sort((a, b) => modules.name[a].localeCompare(modules.name[b]));
        }
      }
    }

    // pre-order ranges: a folder holds exactly the folders whose index lies in [pre, post]
    this.dirPre = new Int32Array(nDirs);
    this.dirPost = new Int32Array(nDirs);
    this.dirDepth = new Int32Array(nDirs);
    let counter = 0;
    const stack: [number, number][] = [[0, 0]];
    while (stack.length > 0) {
      const top = stack[stack.length - 1];
      const [d, next] = top;
      if (next === 0) this.dirPre[d] = counter++;
      if (next < this.childDirs[d].length) {
        top[1]++;
        const c = this.childDirs[d][next];
        this.dirDepth[c] = this.dirDepth[d] + 1;
        stack.push([c, 0]);
      } else {
        this.dirPost[d] = counter - 1;
        stack.pop();
      }
    }
    this.dirByPath = new Map(this.dirPaths.map((p, i) => [p, i]));
    this.modByPath = new Map(this.modPaths.map((p, i) => [p, i]));
    this.lowerPaths = [...this.dirPaths, ...this.modPaths].map((p) => p.toLowerCase());

    // CSR adjacency
    const nEdges = edges.from.length;
    this.edgeFrom = Int32Array.from(edges.from);
    this.edgeTo = Int32Array.from(edges.to);
    this.edgeFlags = Uint8Array.from(edges.flags);
    this.edgeKinds = Uint16Array.from(edges.kinds);
    this.edgeLine = edges.line ? Int32Array.from(edges.line) : new Int32Array(nEdges);
    this.outStart = new Int32Array(nMods + 1);
    this.inStart = new Int32Array(nMods + 1);
    for (let e = 0; e < nEdges; e++) {
      this.outStart[this.edgeFrom[e] + 1]++;
      this.inStart[this.edgeTo[e] + 1]++;
    }
    for (let m = 0; m < nMods; m++) {
      this.outStart[m + 1] += this.outStart[m];
      this.inStart[m + 1] += this.inStart[m];
    }
    this.outEdge = new Int32Array(nEdges);
    this.inEdge = new Int32Array(nEdges);
    const outAt = this.outStart.slice(0, nMods);
    const inAt = this.inStart.slice(0, nMods);
    for (let e = 0; e < nEdges; e++) {
      this.outEdge[outAt[this.edgeFrom[e]]++] = e;
      this.inEdge[inAt[this.edgeTo[e]]++] = e;
    }

    // Decode sparse diff payload into compact typed arrays before metrics and violation rollups
    // so ghost modules, removed edges, and resolved violations do not corrupt live Head counts.
    const diff = data.diff;
    if (diff) {
      const modStatus = new Uint8Array(nMods);
      const modDepth = new Int16Array(nMods).fill(-1);
      for (let m = diff.removedModStart; m < nMods; m++) modStatus[m] = DIFF_REMOVED;
      for (const id of diff.addedModIds ?? []) {
        modStatus[id] = DIFF_ADDED;
        modDepth[id] = 0;
      }
      for (const id of diff.modifiedModIds ?? []) {
        modStatus[id] = DIFF_MODIFIED;
        modDepth[id] = 0;
      }
      const impIds = diff.impactedModIds ?? [];
      const impDepths = diff.impactedModDepths ?? [];
      for (let i = 0; i < impIds.length; i++) {
        const id = impIds[i];
        modStatus[id] = DIFF_IMPACTED;
        modDepth[id] = impDepths[i] ?? 1;
      }
      this.modDiffStatus = modStatus;
      this.modBlastDepth = modDepth;

      const edgeStatus = new Uint8Array(nEdges);
      for (let e = diff.removedEdgeStart; e < nEdges; e++) edgeStatus[e] = EDGE_DIFF_REMOVED;
      for (const id of diff.addedEdgeIds ?? []) edgeStatus[id] = EDGE_DIFF_ADDED;
      this.edgeDiffStatus = edgeStatus;

      const violStatus = new Uint8Array(data.violations.length);
      for (let v = diff.resolvedViolationStart; v < data.violations.length; v++) {
        violStatus[v] = VIOL_DIFF_RESOLVED;
      }
      for (const id of diff.addedViolationIds ?? []) violStatus[id] = VIOL_DIFF_ADDED;
      this.violDiffStatus = violStatus;

      this.dirAdded = new Int32Array(nDirs);
      this.dirRemoved = new Int32Array(nDirs);
      this.dirModified = new Int32Array(nDirs);
      this.dirImpacted = new Int32Array(nDirs);
      this.dirMinBlastDepth = new Int16Array(nDirs).fill(-1);

      this.pkgChangeByName = new Map();
      for (const pc of diff.packageChanges ?? []) {
        this.pkgChangeByName.set(pc.name, pc);
      }
    } else {
      this.modDiffStatus = null;
      this.modBlastDepth = null;
      this.edgeDiffStatus = null;
      this.violDiffStatus = null;
      this.dirAdded = null;
      this.dirRemoved = null;
      this.dirModified = null;
      this.dirImpacted = null;
      this.dirMinBlastDepth = null;
      this.pkgChangeByName = null;
    }

    // Coupling metrics (Ca, Ce, Instability) matching crates/oxcruise_graph/src/analyses/metrics.rs
    // Excludes removed ghost edges so live Head metrics remain exact in `--diff` mode.
    this.modCa = new Int32Array(nMods);
    this.modCe = new Int32Array(nMods);
    this.modInstability = new Float32Array(nMods);
    const seen = new Int32Array(nMods).fill(-1);
    for (let m = 0; m < nMods; m++) {
      let ce = 0;
      const markOut = m * 2;
      for (let i = this.outStart[m]; i < this.outStart[m + 1]; i++) {
        const e = this.outEdge[i];
        if (this.edgeDiffStatus && this.edgeDiffStatus[e] === EDGE_DIFF_REMOVED) continue;
        const to = this.edgeTo[e];
        if (to !== m && seen[to] !== markOut) {
          seen[to] = markOut;
          ce++;
        }
      }
      let ca = 0;
      const markIn = m * 2 + 1;
      for (let i = this.inStart[m]; i < this.inStart[m + 1]; i++) {
        const e = this.inEdge[i];
        if (this.edgeDiffStatus && this.edgeDiffStatus[e] === EDGE_DIFF_REMOVED) continue;
        const from = this.edgeFrom[e];
        if (from !== m && seen[from] !== markIn) {
          seen[from] = markIn;
          ca++;
        }
      }
      this.modCa[m] = ca;
      this.modCe[m] = ce;
      this.modInstability[m] = ca + ce === 0 ? 0 : ce / (ca + ce);
    }

    // Violations indexing (modules, edges, file-anchored folders)
    this.modViolations = new Int32Array(nMods);
    this.modErrors = new Int32Array(nMods);
    this.modWarnings = new Int32Array(nMods);
    this.violationsOf = new Map();
    this.edgeViolations = new Map();
    this.dirFileViolations = new Map();
    const addEdgeViol = (e: number, vi: number) => {
      const list = this.edgeViolations.get(e);
      if (list) {
        if (!list.includes(vi)) list.push(vi);
      } else {
        this.edgeViolations.set(e, [vi]);
      }
    };

    data.violations.forEach((v, i) => {
      const isResolved =
        this.violDiffStatus !== null && this.violDiffStatus[i] === VIOL_DIFF_RESOLVED;
      if (v.from !== undefined) {
        if (!isResolved) {
          this.modViolations[v.from]++;
          if (v.level === "error") this.modErrors[v.from]++;
          else this.modWarnings[v.from]++;
        }
        const list = this.violationsOf.get(v.from);
        if (list) list.push(i);
        else this.violationsOf.set(v.from, [i]);

        if (v.to !== undefined) {
          for (const e of this.findEdges(v.from, v.to)) {
            if (v.line && this.edgeLine[e] && this.edgeLine[e] !== v.line) continue;
            addEdgeViol(e, i);
          }
        }
      } else if (v.file) {
        const d = this.nearestDirOfPath(v.file);
        const list = this.dirFileViolations.get(d);
        if (list) list.push(i);
        else this.dirFileViolations.set(d, [i]);
      }

      if (v.path && v.path.length > 1) {
        const isCycle = v.kind === "cycle";
        const hops = isCycle ? v.path.length : v.path.length - 1;
        for (let k = 0; k < hops; k++) {
          const a = v.path[k];
          const b = v.path[(k + 1) % v.path.length];
          for (const e of this.findEdges(a, b)) addEdgeViol(e, i);
        }
      }
    });

    // Rolled-up folder counts (bottom-up: a folder always has a smaller index than its children)
    this.dirModules = new Int32Array(nDirs);
    this.dirViolations = new Int32Array(nDirs);
    this.dirErrors = new Int32Array(nDirs);
    this.dirWarnings = new Int32Array(nDirs);
    this.dirEntries = new Int32Array(nDirs);
    for (let m = 0; m < nMods; m++) {
      const d = modules.dir[m];
      const f = this.modFlags[m];
      const st = this.modDiffStatus ? this.modDiffStatus[m] : DIFF_UNCHANGED;
      if (st !== DIFF_REMOVED) {
        this.dirModules[d]++;
        if (f & (MOD_ENTRY | MOD_DEV_ENTRY)) this.dirEntries[d]++;
      }
      this.dirViolations[d] += this.modViolations[m];
      this.dirErrors[d] += this.modErrors[m];
      this.dirWarnings[d] += this.modWarnings[m];
      if (
        this.dirAdded &&
        this.dirRemoved &&
        this.dirModified &&
        this.dirImpacted &&
        this.dirMinBlastDepth
      ) {
        if (st === DIFF_ADDED) this.dirAdded[d]++;
        else if (st === DIFF_REMOVED) this.dirRemoved[d]++;
        else if (st === DIFF_MODIFIED) this.dirModified[d]++;
        else if (st === DIFF_IMPACTED) this.dirImpacted[d]++;
        const depth = this.modBlastDepth![m];
        if (depth >= 0 && (this.dirMinBlastDepth[d] < 0 || depth < this.dirMinBlastDepth[d])) {
          this.dirMinBlastDepth[d] = depth;
        }
      }
    }
    for (const [d, list] of this.dirFileViolations) {
      for (const vi of list) {
        if (this.violDiffStatus !== null && this.violDiffStatus[vi] === VIOL_DIFF_RESOLVED)
          continue;
        this.dirViolations[d]++;
        if (data.violations[vi].level === "error") this.dirErrors[d]++;
        else this.dirWarnings[d]++;
      }
    }
    for (let d = nDirs - 1; d > 0; d--) {
      const p = dirs.parent[d];
      this.dirModules[p] += this.dirModules[d];
      this.dirViolations[p] += this.dirViolations[d];
      this.dirErrors[p] += this.dirErrors[d];
      this.dirWarnings[p] += this.dirWarnings[d];
      this.dirEntries[p] += this.dirEntries[d];
      if (
        this.dirAdded &&
        this.dirRemoved &&
        this.dirModified &&
        this.dirImpacted &&
        this.dirMinBlastDepth
      ) {
        this.dirAdded[p] += this.dirAdded[d];
        this.dirRemoved[p] += this.dirRemoved[d];
        this.dirModified[p] += this.dirModified[d];
        this.dirImpacted[p] += this.dirImpacted[d];
        const cd = this.dirMinBlastDepth[d];
        if (cd >= 0 && (this.dirMinBlastDepth[p] < 0 || cd < this.dirMinBlastDepth[p])) {
          this.dirMinBlastDepth[p] = cd;
        }
      }
    }

    // Workspace packages per directory
    this.dirWorkspacePkg = new Int32Array(nDirs).fill(-1);
    if (data.workspacePackages?.length) {
      for (let i = 0; i < data.workspacePackages.length; i++) {
        const pkgDir = this.dirByPath.get(data.workspacePackages[i].dir);
        if (pkgDir === undefined) continue;
        const st = [pkgDir];
        while (st.length > 0) {
          const cur = st.pop()!;
          this.dirWorkspacePkg[cur] = i;
          for (const c of this.childDirs[cur]) st.push(c);
        }
      }
    }

    // Dominant layer per directory (if layers configured)
    if (data.layers && data.layers.names.length > 0) {
      const nLayers = data.layers.names.length;
      const counts = Array.from({ length: nDirs }, () => new Int32Array(nLayers));
      for (let m = 0; m < nMods; m++) {
        const l = data.layers.moduleLayer[m] ?? -1;
        if (l >= 0 && l < nLayers) counts[modules.dir[m]][l]++;
      }
      for (let d = nDirs - 1; d > 0; d--) {
        const p = dirs.parent[d];
        const cd = counts[d];
        const cp = counts[p];
        for (let l = 0; l < nLayers; l++) cp[l] += cd[l];
      }
      this.dirLayerCache = new Int32Array(nDirs).fill(-1);
      for (let d = 0; d < nDirs; d++) {
        let best = -1;
        let bestCount = 0;
        const cd = counts[d];
        for (let l = 0; l < nLayers; l++) {
          if (cd[l] > bestCount) {
            bestCount = cd[l];
            best = l;
          }
        }
        this.dirLayerCache[d] = best;
      }
    } else {
      this.dirLayerCache = null;
    }
  }

  get hasDiff(): boolean {
    return this.data.diff !== undefined;
  }
  modDiff(m: number): number {
    return this.modDiffStatus ? this.modDiffStatus[m] : DIFF_UNCHANGED;
  }
  modDepth(m: number): number {
    return this.modBlastDepth ? this.modBlastDepth[m] : -1;
  }
  edgeDiff(e: number): number {
    return this.edgeDiffStatus ? this.edgeDiffStatus[e] : 0;
  }
  violDiff(vi: number): number {
    return this.violDiffStatus ? this.violDiffStatus[vi] : 0;
  }
  dirDiffStatus(d: number): number {
    if (!this.dirAdded || !this.dirRemoved || !this.dirModified || !this.dirImpacted) {
      return DIFF_UNCHANGED;
    }
    const added = this.dirAdded[d];
    const removed = this.dirRemoved[d];
    const modified = this.dirModified[d];
    const impacted = this.dirImpacted[d];
    const live = this.dirModules[d];
    if (live === 0 && removed > 0) return DIFF_REMOVED;
    if (live > 0 && added === live && removed === 0 && modified === 0) return DIFF_ADDED;
    if (added > 0 || removed > 0 || modified > 0) return DIFF_MODIFIED;
    if (impacted > 0) return DIFF_IMPACTED;
    return DIFF_UNCHANGED;
  }
  packageChangeOf(name: string | undefined): VizPackageChange | undefined {
    return name && this.pkgChangeByName ? this.pkgChangeByName.get(name) : undefined;
  }
  get nodeCount(): number {
    return this.nDirs + this.nMods;
  }
  isDir(node: number): boolean {
    return node < this.nDirs;
  }
  nodeOfMod(m: number): number {
    return this.nDirs + m;
  }
  modOf(node: number): number {
    return node - this.nDirs;
  }
  /** The parent folder of a node; -1 for the root. */
  parent(node: number): number {
    if (node < this.nDirs) return node === 0 ? -1 : this.dirParent[node];
    return this.modDir[node - this.nDirs];
  }
  /** True when `node` is the folder `dir` or lies inside it. O(1). */
  isUnder(node: number, dir: number): boolean {
    const d = node < this.nDirs ? node : this.modDir[node - this.nDirs];
    const pre = this.dirPre[d];
    return pre >= this.dirPre[dir] && pre <= this.dirPost[dir];
  }
  /** The folders that hold `node`, nearest first, ending with the root. Empty for the root. */
  ancestors(node: number): number[] {
    const out: number[] = [];
    for (let p = this.parent(node); p >= 0; p = this.parent(p)) out.push(p);
    return out;
  }
  path(node: number): string {
    return node < this.nDirs ? this.dirPaths[node] : this.modPaths[node - this.nDirs];
  }
  name(node: number): string {
    return node < this.nDirs
      ? this.data.dirs.name[node]
      : this.data.modules.name[node - this.nDirs];
  }
  /** The child of the root that holds `node`, or -1 for the root. Gives the colour. */
  topLevel(node: number): number {
    let n = node;
    let p = this.parent(n);
    if (p < 0) return -1;
    while (p > 0) {
      n = p;
      p = this.parent(n);
    }
    return n;
  }
  nodeByPath(path: string): number {
    const d = this.dirByPath.get(path);
    if (d !== undefined) return d;
    const m = this.modByPath.get(path);
    return m === undefined ? -1 : this.nDirs + m;
  }
  moduleByPath(path: string): number {
    return this.modByPath.get(path) ?? -1;
  }
  dirByPathOrRoot(path: string | undefined): number {
    return (path && this.dirByPath.get(path)) || 0;
  }
  /** Nearest existing directory in the tree for any relative path (e.g. `packages/a/package.json`). */
  nearestDirOfPath(filePath: string): number {
    const norm = filePath.replace(/^\/+|\/+$/g, "");
    const direct = this.dirByPath.get(norm);
    if (direct !== undefined) return direct;
    let cur = norm;
    while (cur.includes("/")) {
      cur = cur.slice(0, cur.lastIndexOf("/"));
      const hit = this.dirByPath.get(cur);
      if (hit !== undefined) return hit;
    }
    return 0;
  }
  findEdge(from: number, to: number): number {
    for (let i = this.outStart[from]; i < this.outStart[from + 1]; i++) {
      if (this.edgeTo[this.outEdge[i]] === to) return this.outEdge[i];
    }
    return -1;
  }
  /** All edges between `from` and `to` (handles multi-edge pairs like runtime + type-only imports). */
  findEdges(from: number, to: number): number[] {
    const out: number[] = [];
    for (let i = this.outStart[from]; i < this.outStart[from + 1]; i++) {
      const e = this.outEdge[i];
      if (this.edgeTo[e] === to) out.push(e);
    }
    return out;
  }
  modLayer(m: number): number {
    return this.data.layers?.moduleLayer[m] ?? -1;
  }
  dirDominantLayer(d: number): number {
    return this.dirLayerCache ? this.dirLayerCache[d] : -1;
  }
  workspacePkgOfNode(node: number): string | undefined {
    const d = this.isDir(node) ? node : this.modDir[this.modOf(node)];
    const idx = this.dirWorkspacePkg[d];
    return idx >= 0 ? this.data.workspacePackages?.[idx]?.name : undefined;
  }
  /** Coupling metrics for a module, optionally excluding type-only edges. */
  moduleMetrics(m: number, types = true): { ca: number; ce: number; instability: number } {
    if (types) {
      return {
        ca: this.modCa[m],
        ce: this.modCe[m],
        instability: this.modInstability[m],
      };
    }
    const outSet = new Set<number>();
    for (let i = this.outStart[m]; i < this.outStart[m + 1]; i++) {
      const e = this.outEdge[i];
      if (this.edgeDiffStatus && this.edgeDiffStatus[e] === EDGE_DIFF_REMOVED) continue;
      if (this.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
      const to = this.edgeTo[e];
      if (to !== m) outSet.add(to);
    }
    const inSet = new Set<number>();
    for (let i = this.inStart[m]; i < this.inStart[m + 1]; i++) {
      const e = this.inEdge[i];
      if (this.edgeDiffStatus && this.edgeDiffStatus[e] === EDGE_DIFF_REMOVED) continue;
      if (this.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
      const from = this.edgeFrom[e];
      if (from !== m) inSet.add(from);
    }
    const ca = inSet.size;
    const ce = outSet.size;
    return { ca, ce, instability: ca + ce === 0 ? 0 : ce / (ca + ce) };
  }
  /** All violation indices inside folder `dir` (including `file`-kind violations under `dir`). */
  dirViolationList(dir: number): number[] {
    const out: number[] = [];
    const stack = [dir];
    while (stack.length > 0) {
      const cur = stack.pop()!;
      const fileVs = this.dirFileViolations.get(cur);
      if (fileVs) out.push(...fileVs);
      for (const m of this.childMods[cur]) {
        const vs = this.violationsOf.get(m);
        if (vs) out.push(...vs);
      }
      for (const c of this.childDirs[cur]) stack.push(c);
    }
    out.sort((a, b) => a - b);
    return out;
  }
  /** Violation indices attached to any edge in `edges`. */
  violationsOnEdges(edges: readonly number[]): number[] {
    const seen = new Set<number>();
    for (const e of edges) {
      const list = this.edgeViolations.get(e);
      if (list) for (const vi of list) seen.add(vi);
    }
    return [...seen].sort((a, b) => a - b);
  }
  /** Decoded imported symbol names for edge `e`: `"*"` for namespace/all, `string[]` for named, `null` when symbols unavailable. */
  edgeSymbolNames(e: number): "*" | string[] | null {
    const names = this.data.edges.names;
    const table = this.data.symbolNames;
    if (!names || !names[e]) return null;
    const ids = names[e];
    if (ids.length === 1 && ids[0] === -1) return "*";
    if (!table) return [];
    return ids.map((id) => table[id]).filter((s): s is string => s !== undefined);
  }
  /** Modules that import `exportName` from module `m` (when `symbols` is enabled). */
  importersOfExport(m: number, exportName: string): ExportImporter[] {
    if (!this.data.symbols || !this.data.edges.names) return [];
    const out: ExportImporter[] = [];
    for (let i = this.inStart[m]; i < this.inStart[m + 1]; i++) {
      const e = this.inEdge[i];
      if (this.edgeDiffStatus && this.edgeDiffStatus[e] === EDGE_DIFF_REMOVED) continue;
      const decoded = this.edgeSymbolNames(e);
      if (decoded === null) continue;
      if (decoded === "*") {
        out.push({ from: this.edgeFrom[e], edge: e, viaStar: true });
      } else if (decoded.some((n) => n === exportName || n.startsWith(`${exportName}.`))) {
        out.push({ from: this.edgeFrom[e], edge: e, viaStar: false });
      }
    }
    out.sort(
      (a, b) => this.modPaths[a.from].localeCompare(this.modPaths[b.from]) || a.edge - b.edge,
    );
    return out;
  }
  /** Human-readable badges for `edgeKinds[e]`. */
  edgeKindLabels(kinds: number): string[] {
    const labels: string[] = [];
    if (kinds & KIND_TYPE_ONLY) labels.push("type");
    if (kinds & KIND_DYNAMIC) labels.push("dynamic");
    if (kinds & KIND_REQUIRE) labels.push("require");
    if (kinds & KIND_EXPORT) labels.push("re-export");
    if (kinds & KIND_ALIASED) labels.push("aliased");
    if (kinds & KIND_URL) labels.push("url");
    if (kinds & KIND_WORKER) labels.push("worker");
    if (kinds & KIND_JSDOC) labels.push("jsdoc");
    if (kinds & KIND_CALL) labels.push("call");
    return labels;
  }
  /**
   * Folders and modules whose path contains every word of `query`, best first.
   */
  searchNodes(query: string, limit = 50): number[] {
    const parts = query.toLowerCase().split(/\s+/).filter(Boolean);
    if (parts.length === 0) return [];
    const hits: { node: number; score: number }[] = [];
    for (let node = 1; node < this.nodeCount; node++) {
      const p = this.lowerPaths[node];
      const nameAt = p.lastIndexOf("/") + 1;
      let score = 0;
      for (const part of parts) {
        const i = p.indexOf(part);
        if (i < 0) {
          score = -1;
          break;
        }
        const inName = p.indexOf(part, nameAt);
        if (inName < 0) score += 4;
        else if (inName === nameAt) score += part.length === p.length - nameAt ? 0 : 1;
        else score += 2;
      }
      if (score >= 0) hits.push({ node, score: score * 10_000 + p.length });
    }
    hits.sort((a, b) => a.score - b.score || a.node - b.node);
    return hits.slice(0, limit).map((h) => h.node);
  }
}
