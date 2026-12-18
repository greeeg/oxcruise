import { aggregate, boundaryDeps, modulesUnder } from "./logic";
import type { Link } from "./logic";
import type { Model } from "../data/model";
import type { VizPackageChange } from "../data/types";
import {
  DIFF_ADDED,
  DIFF_IMPACTED,
  DIFF_MODIFIED,
  DIFF_REMOVED,
  DIFF_UNCHANGED,
  EDGE_TYPE_ONLY,
  MOD_DEV_ENTRY,
  MOD_ENTRY,
} from "../data/types";
import { formatNumber } from "../ui/format";

/** A map never draws more boxes than this: the rest is merged into a pseudo-box. */
export const MAX_BOXES = 40;
/** Ports shown on each side of the frame; the rest folds into `+N`. */
export const PORT_LIMIT = 8;
/** Packages named in the lane; the rest folds into `+N`. */
export const PACKAGE_LIMIT = 14;

export interface MapOptions {
  /** Folders and modules (node ids) that are not drawn. */
  hidden?: ReadonlySet<number>;
  /** Count the type-only imports. */
  types?: boolean;
  /** Fill the packages lane. */
  pkgs?: boolean;
  /** When `model.hasDiff`, focus on changed & blast-radius boxes and fold unchanged siblings. */
  diffFocus?: boolean;
}

export type BoxKind = "dir" | "mod" | "files" | "folders" | "unchanged";

export interface MapBox {
  kind: BoxKind;
  /** The folder or module (a node id); -1 for a pseudo-box. */
  node: number;
  label: string;
  modules: number;
  errors: number;
  warnings: number;
  violations: number;
  /** Coupling instability (0..1) of the module or folder boundary. */
  instability: number;
  /** Dominant layer index, or -1. */
  layer: number;
  /** Workspace package name if this box is a workspace package root. */
  workspacePkg?: string;
  diffStatus: number;
  added: number;
  removed: number;
  modified: number;
  impacted: number;
  minBlastDepth: number;
  pkgChange?: VizPackageChange;
  isEntry: boolean;
  isDevEntry: boolean;
  /** The nodes the box stands for: itself, or the many that a pseudo-box merges. */
  members: number[];
}

export interface MapPort {
  /** The folder or module outside the scope; -1 for the folded `+N` port. */
  node: number;
  label: string;
  /** Imports across the frame. */
  count: number;
  /** Which boxes the imports touch, and how many each. */
  boxes: { box: number; count: number }[];
  /** For the folded port: what it stands for. */
  nodes?: number[];
}

export interface PackageChip {
  name: string;
  count: number;
  /** A module of the package, to select. */
  module: number;
  /** The files of the package that are imported, most imported first. */
  files: string[];
  diffStatus: number;
  pkgChange?: VizPackageChange;
}

export interface MapScope {
  /** The folder the map shows, after skipping folders that hold only one folder. */
  folder: number;
  boxes: MapBox[];
  links: Link[];
  /** What the scope uses, and what uses it, outside of it. */
  portsOut: MapPort[];
  portsIn: MapPort[];
  packages: PackageChip[];
  /** Overflow packages beyond `PACKAGE_LIMIT`. */
  morePackages: PackageChip[];
  /** Unchanged packages collapsed in `diffFocus` mode. */
  unchangedPackages: PackageChip[];
  /** Packages in total, and imports of them. */
  packageTotal: number;
  packageImports: number;
}

/** The `(external)` folder, or -1. */
export function externalDir(model: Model): number {
  for (const d of model.childDirs[0]) if (model.data.dirs.name[d] === "(external)") return d;
  return -1;
}

function hiddenModules(model: Model, hidden: ReadonlySet<number> | undefined): Uint8Array | null {
  if (!hidden || hidden.size === 0) return null;
  const out = new Uint8Array(model.nMods);
  for (const n of hidden) {
    if (model.isDir(n)) for (const m of modulesUnder(model, n)) out[m] = 1;
    else out[model.modOf(n)] = 1;
  }
  return out;
}

/** The folders (not `(external)`, not hidden) and modules (not hidden) directly in `d`. */
function children(model: Model, d: number, hidden: ReadonlySet<number> | undefined) {
  const external = d === 0 ? externalDir(model) : -1;
  const keep = (n: number) => !hidden?.has(n);
  return {
    dirs: model.childDirs[d].filter((c) => c !== external && keep(c)),
    mods: model.childMods[d].filter((m) => keep(model.nodeOfMod(m))),
  };
}

/** The folder a map of `folder` shows: it skips a folder that holds one folder and no files. */
export function resolveFolder(model: Model, folder: number, hidden?: ReadonlySet<number>): number {
  let d = folder;
  for (;;) {
    const c = children(model, d, hidden);
    if (c.dirs.length !== 1 || c.mods.length > 0) return d;
    d = c.dirs[0];
  }
}

/** `a/b/c` for a folder that holds only one folder, down to the end of the chain. Gives the box its label. */
function chainLabel(model: Model, d: number, hidden: ReadonlySet<number> | undefined): string {
  const names = [model.name(d)];
  for (let x = d; ;) {
    const c = children(model, x, hidden);
    if (c.dirs.length !== 1 || c.mods.length > 0) break;
    x = c.dirs[0];
    names.push(model.name(x));
  }
  return names.join("/");
}

function nodeBox(model: Model, node: number, label: string): MapBox {
  if (model.isDir(node)) {
    const wpIdx = model.dirWorkspacePkg[node];
    const wp = wpIdx >= 0 ? model.data.workspacePackages?.[wpIdx] : undefined;
    const isWpRoot = wp && model.dirPaths[node] === wp.dir;
    const workspacePkg = isWpRoot ? wp.name : undefined;
    const pkgChange = workspacePkg ? model.packageChangeOf(workspacePkg) : undefined;
    let diffStatus = model.dirDiffStatus(node);
    if (diffStatus === DIFF_UNCHANGED && pkgChange) {
      diffStatus =
        pkgChange.change === "added"
          ? DIFF_ADDED
          : pkgChange.change === "removed"
            ? DIFF_REMOVED
            : DIFF_MODIFIED;
    }
    return {
      kind: "dir",
      node,
      label,
      modules: model.dirModules[node],
      errors: model.dirErrors[node],
      warnings: model.dirWarnings[node],
      violations: model.dirViolations[node],
      instability: 0,
      layer: model.dirDominantLayer(node),
      workspacePkg,
      diffStatus,
      added: model.dirAdded ? model.dirAdded[node] : 0,
      removed: model.dirRemoved ? model.dirRemoved[node] : 0,
      modified: model.dirModified ? model.dirModified[node] : 0,
      impacted: model.dirImpacted ? model.dirImpacted[node] : 0,
      minBlastDepth: model.dirMinBlastDepth ? model.dirMinBlastDepth[node] : -1,
      pkgChange,
      isEntry: model.dirEntries[node] > 0,
      isDevEntry: false,
      members: [node],
    };
  }
  const m = model.modOf(node);
  const f = model.modFlags[m];
  const st = model.modDiff(m);
  return {
    kind: "mod",
    node,
    label,
    modules: 1,
    errors: model.modErrors[m],
    warnings: model.modWarnings[m],
    violations: model.modViolations[m],
    instability: model.modInstability[m],
    layer: model.modLayer(m),
    diffStatus: st,
    added: st === DIFF_ADDED ? 1 : 0,
    removed: st === DIFF_REMOVED ? 1 : 0,
    modified: st === DIFF_MODIFIED ? 1 : 0,
    impacted: st === DIFF_IMPACTED ? 1 : 0,
    minBlastDepth: model.modDepth(m),
    isEntry: (f & MOD_ENTRY) !== 0,
    isDevEntry: (f & MOD_DEV_ENTRY) !== 0,
    members: [node],
  };
}

function merged(kind: "files" | "folders" | "unchanged", boxes: MapBox[]): MapBox {
  const sum = (f: (b: MapBox) => number) => boxes.reduce((s, b) => s + f(b), 0);
  const modules = sum((b) => b.modules);
  const avgInst =
    boxes.length === 0 ? 0 : boxes.reduce((s, b) => s + b.instability, 0) / boxes.length;
  const added = sum((b) => b.added);
  const removed = sum((b) => b.removed);
  const modified = sum((b) => b.modified);
  const impacted = sum((b) => b.impacted);
  let minBlastDepth = -1;
  for (const b of boxes) {
    if (b.minBlastDepth >= 0 && (minBlastDepth < 0 || b.minBlastDepth < minBlastDepth)) {
      minBlastDepth = b.minBlastDepth;
    }
  }
  const diffStatus =
    kind === "unchanged"
      ? DIFF_UNCHANGED
      : added > 0 || removed > 0 || modified > 0
        ? DIFF_MODIFIED
        : impacted > 0
          ? DIFF_IMPACTED
          : DIFF_UNCHANGED;
  let label: string;
  if (kind === "files") {
    label = `files (${formatNumber(modules)})`;
  } else if (kind === "folders") {
    label = `+${formatNumber(boxes.length)} folders (${formatNumber(modules)} modules)`;
  } else {
    const dirCount = boxes.filter((b) => b.kind === "dir").length;
    const modCount = boxes.length - dirCount;
    const what =
      dirCount > 0 && modCount === 0
        ? dirCount === 1
          ? "folder"
          : "folders"
        : modCount > 0 && dirCount === 0
          ? modCount === 1
            ? "module"
            : "modules"
          : "items";
    label = `${formatNumber(boxes.length)} unchanged ${what}`;
  }
  return {
    kind,
    node: -1,
    label,
    modules,
    errors: sum((b) => b.errors),
    warnings: sum((b) => b.warnings),
    violations: sum((b) => b.violations),
    instability: avgInst,
    layer: -1,
    diffStatus,
    added,
    removed,
    modified,
    impacted,
    minBlastDepth,
    isEntry: boxes.some((b) => b.isEntry),
    isDevEntry: boxes.some((b) => b.isDevEntry),
    members: boxes.flatMap((b) => b.members),
  };
}

/** The boxes of a folder: its folders and modules, merged into pseudo-boxes when there are too many. */
export function mapBoxes(
  model: Model,
  folder: number,
  hidden?: ReadonlySet<number>,
  max = MAX_BOXES,
  diffFocus = false,
): MapBox[] {
  const c = children(model, folder, hidden);
  const allDirs = c.dirs
    .map((d) => nodeBox(model, d, chainLabel(model, d, hidden)))
    .sort((a, b) => (a.label < b.label ? -1 : a.label > b.label ? 1 : 0));
  const allMods = c.mods
    .map((m) => nodeBox(model, model.nodeOfMod(m), model.data.modules.name[m]))
    .sort((a, b) => (a.label < b.label ? -1 : a.label > b.label ? 1 : 0));

  let dirs = allDirs;
  let mods = allMods;
  const extra: MapBox[] = [];

  if (diffFocus && model.hasDiff) {
    const unchanged: MapBox[] = [];
    const activeDirs: MapBox[] = [];
    const activeMods: MapBox[] = [];
    for (const b of allDirs) {
      if (b.diffStatus === DIFF_UNCHANGED) unchanged.push(b);
      else activeDirs.push(b);
    }
    for (const b of allMods) {
      if (b.diffStatus === DIFF_UNCHANGED) unchanged.push(b);
      else activeMods.push(b);
    }
    if (activeDirs.length > 0 || activeMods.length > 0) {
      dirs = activeDirs;
      mods = activeMods;
      if (unchanged.length > 0) {
        extra.push(merged("unchanged", unchanged));
      }
    }
  }

  let folders = dirs;
  if (folders.length + mods.length + extra.length > max && mods.length >= 2) {
    extra.push(merged("files", mods));
    mods = [];
  }
  const room = Math.max(1, max - mods.length - extra.length - 1);
  if (folders.length + mods.length + extra.length > max) {
    const bySize = [...folders].sort(
      (a, b) => b.modules - a.modules || (a.label < b.label ? -1 : a.label > b.label ? 1 : 0),
    );
    const keep = new Set(bySize.slice(0, room));
    extra.push(merged("folders", bySize.slice(room)));
    folders = folders.filter((b) => keep.has(b));
  }
  return [...folders, ...mods, ...extra];
}

/** Links with fewer imports than the returned number are weak. `limit` links are kept at most (ties stay). */
export function weakThreshold(links: readonly Link[], limit = 150): number {
  if (links.length <= limit) return 1;
  const counts = links.map((l) => l.count).sort((a, b) => b - a);
  return counts[limit - 1];
}

export function mapScope(model: Model, requested: number, opts: MapOptions = {}): MapScope {
  const { hidden, types = true, pkgs = true, diffFocus = false } = opts;
  const folder = resolveFolder(model, requested, hidden);
  const boxes = mapBoxes(model, folder, hidden, MAX_BOXES, diffFocus);
  const hiddenMod = hiddenModules(model, hidden);

  // module -> box in O(folders + modules): walk each box's subtree once
  const dirBox = new Int32Array(model.nDirs).fill(-1);
  const modBox = new Int32Array(model.nMods).fill(-1);
  boxes.forEach((box, i) => {
    for (const n of box.members) {
      if (!model.isDir(n)) {
        modBox[model.modOf(n)] = i;
        continue;
      }
      const stack = [n];
      while (stack.length > 0) {
        const d = stack.pop()!;
        dirBox[d] = i;
        stack.push(...model.childDirs[d]);
      }
    }
  });
  const boxOf = (m: number): number => {
    if (hiddenMod?.[m]) return -1;
    const d = model.modDir[m];
    return d === folder ? modBox[m] : dirBox[d];
  };

  const { kind, package: pkgOf, name } = model.data.modules;
  const inner: number[] = [];
  const pkgByName = new Map<string, PackageChip>();
  const fileCounts = new Map<string, Map<string, number>>();
  const boxOut = new Int32Array(boxes.length);
  const boxIn = new Int32Array(boxes.length);
  let packageImports = 0;
  for (const m of modulesUnder(model, folder)) {
    if (kind[m] !== 0) continue;
    const sBox = boxOf(m);
    if (sBox < 0) continue;
    for (let i = model.outStart[m]; i < model.outStart[m + 1]; i++) {
      const e = model.outEdge[i];
      if (!types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
      const t = model.edgeTo[e];
      if (kind[t] === 0) {
        inner.push(e);
        const tBox = boxOf(t);
        if (tBox !== sBox) {
          boxOut[sBox]++;
          if (tBox >= 0) boxIn[tBox]++;
        }
        continue;
      }
      if (!pkgs || hiddenMod?.[t]) continue;
      boxOut[sBox]++;
      const label = pkgOf[t] >= 0 ? model.data.packages[pkgOf[t]] : name[t];
      const chip = pkgByName.get(label);
      const tDiff = model.modDiff(t);
      if (chip) {
        chip.count++;
        if (chip.diffStatus === DIFF_UNCHANGED && tDiff !== DIFF_UNCHANGED) {
          chip.diffStatus = tDiff;
        }
      } else {
        const pkgChange = model.packageChangeOf(label);
        const diffStatus =
          tDiff !== DIFF_UNCHANGED
            ? tDiff
            : pkgChange
              ? pkgChange.change === "added"
                ? DIFF_ADDED
                : pkgChange.change === "removed"
                  ? DIFF_REMOVED
                  : DIFF_MODIFIED
              : DIFF_UNCHANGED;
        pkgByName.set(label, {
          name: label,
          count: 1,
          module: t,
          files: [],
          diffStatus,
          pkgChange,
        });
      }
      const file = model.path(model.nodeOfMod(t));
      const files = fileCounts.get(label) ?? new Map<string, number>();
      files.set(file, (files.get(file) ?? 0) + 1);
      fileCounts.set(label, files);
      packageImports++;
    }
  }
  const links = aggregate(model, inner, boxOf);
  for (const chip of pkgByName.values()) {
    chip.files = [...fileCounts.get(chip.name)!]
      .sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1))
      .map(([file]) => file);
  }
  const allPackages = [...pkgByName.values()].sort(
    (a, b) =>
      (b.diffStatus !== DIFF_UNCHANGED ? 1 : 0) - (a.diffStatus !== DIFF_UNCHANGED ? 1 : 0) ||
      b.count - a.count ||
      (a.name < b.name ? -1 : a.name > b.name ? 1 : 0),
  );
  let visiblePackages = allPackages;
  let unchangedPackages: PackageChip[] = [];
  if (diffFocus && model.hasDiff) {
    const active = allPackages.filter((p) => p.diffStatus !== DIFF_UNCHANGED);
    const quiet = allPackages.filter((p) => p.diffStatus === DIFF_UNCHANGED);
    if (active.length > 0 && quiet.length > 0) {
      visiblePackages = active;
      unchangedPackages = quiet;
    }
  }

  const portsOut: MapPort[] = [];
  const portsIn: MapPort[] = [];
  if (folder > 0) {
    const external = externalDir(model);
    const nodeHidden = (n: number) => {
      if (!hidden || hidden.size === 0) return false;
      if (hidden.has(n)) return true;
      return model.ancestors(n).some((a) => hidden.has(a));
    };
    const deps = boundaryDeps(model, folder);
    const build = (
      groups: typeof deps.out,
      end: (e: number) => number,
      target: MapPort[],
      countIn?: boolean,
    ): void => {
      const ports: MapPort[] = [];
      for (const g of groups) {
        const isPackage =
          g.node === external || (!model.isDir(g.node) && kind[model.modOf(g.node)] !== 0);
        if (isPackage || nodeHidden(g.node)) continue;
        const edges = types
          ? g.edges
          : g.edges.filter((e) => !(model.edgeFlags[e] & EDGE_TYPE_ONLY));
        if (edges.length === 0) continue;
        const byBox = new Map<number, number>();
        for (const e of edges) {
          const b = boxOf(end(e));
          if (b >= 0) {
            byBox.set(b, (byBox.get(b) ?? 0) + 1);
            if (countIn) boxIn[b]++;
          }
        }
        ports.push({
          node: g.node,
          label: model.path(g.node),
          count: edges.length,
          boxes: [...byBox].map(([box, count]) => ({ box, count })).sort((a, b) => a.box - b.box),
        });
      }
      ports.sort((a, b) => b.count - a.count || a.node - b.node);
      target.push(...ports.slice(0, PORT_LIMIT));
      const rest = ports.slice(PORT_LIMIT);
      if (rest.length > 0) {
        const byBox = new Map<number, number>();
        for (const p of rest)
          for (const b of p.boxes) byBox.set(b.box, (byBox.get(b.box) ?? 0) + b.count);
        target.push({
          node: -1,
          label: `+${formatNumber(rest.length)}`,
          count: rest.reduce((s, p) => s + p.count, 0),
          boxes: [...byBox].map(([box, count]) => ({ box, count })).sort((a, b) => a.box - b.box),
          nodes: rest.map((p) => p.node),
        });
      }
    };
    build(deps.out, (e) => model.edgeFrom[e], portsOut);
    build(deps.in, (e) => model.edgeTo[e], portsIn, true);
  }

  for (let i = 0; i < boxes.length; i++) {
    const out = boxOut[i];
    const into = boxIn[i];
    boxes[i].instability = out + into === 0 ? 0 : out / (out + into);
  }

  return {
    folder,
    boxes,
    links,
    portsOut,
    portsIn,
    packages: visiblePackages.slice(0, PACKAGE_LIMIT),
    morePackages: visiblePackages.slice(PACKAGE_LIMIT),
    unchangedPackages,
    packageTotal: allPackages.length,
    packageImports,
  };
}
