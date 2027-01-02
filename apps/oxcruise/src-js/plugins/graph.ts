// Lazy facades over the flat graph buffer written by `graph_buffer.rs` (layout documented there).
// Sections are `Uint32Array` views over the buffer itself, so nothing is copied or decoded
// until a rule asks for it; strings are decoded on demand and memoised.

import { compilePathFilter } from "../glob.ts";
import { DEP_KINDS, type DepKind } from "./kinds.generated.ts";
import type {
  Dependency,
  Export,
  ExportKind,
  GlobPaths,
  Graph,
  Loc,
  Module,
  ModuleKind,
  ModuleMetrics,
  ModuleSystem,
  TraversalOptions,
  WorkspacePackage,
} from "./types.ts";

const MAGIC = 0x5247584f;
const VERSION = 7;
const NO_PACKAGE = 0xffffffff;
const MODULE_KINDS: ModuleKind[] = ["local", "package", "builtin", "unresolved"];
const MODULE_SYSTEMS: ModuleSystem[] = ["esm", "cjs", "amd", "tsd"];
const HEADER_WORDS = 31;
const MODULE_STRIDE = 6;
const NO_REF = 0xffffffff;
const EXPORT_KINDS: ExportKind[] = ["local", "reexport", "star", "namespace"];
export const BUILTIN_EXPORT_TAGS = [
  "public",
  "internal",
  "ignore",
  "alpha",
  "beta",
  "deprecated",
] as const;
const EMPTY_STRINGS: readonly string[] = Object.freeze([]);
const DYNAMIC_IMPORT_BIT = DEP_KINDS.indexOf("dynamic-import");

/** Typed views over the buffer. */
export class GraphBuffer {
  readonly moduleCount: number;
  readonly edgeCount: number;
  private readonly words: Uint32Array;
  private readonly bytes: Buffer;
  private readonly stringOffsets: Uint32Array;
  private readonly stringBase: number;
  private readonly modules: Uint32Array;
  private readonly edges: Uint32Array;
  readonly outOffsets: Uint32Array;
  readonly inOffsets: Uint32Array;
  readonly inEdges: Uint32Array;
  readonly scc: Uint32Array;
  readonly sccRuntime: Uint32Array;
  private readonly packageStrings: Uint32Array;
  private readonly packageDirStrings: Uint32Array;
  private readonly cwdStr: number;
  private readonly exportOffsets: Uint32Array;
  private readonly exports: Uint32Array;
  private readonly nameOffsets: Uint32Array;
  private readonly names: Uint32Array;
  private readonly memberOffsets: Uint32Array;
  private readonly members: Uint32Array;
  private readonly tagOffsets: Uint32Array;
  private readonly tags: Uint32Array;
  /** Exports and used names were extracted (`cruise({ symbols: true })`, or a symbol rule/plugin). */
  readonly symbols: boolean;
  private readonly strings: (string | undefined)[];
  private readonly nameLists: (string[] | undefined)[];

  constructor(source: Uint8Array) {
    // A Node Buffer can start at any byte of a pooled ArrayBuffer; Uint32Array needs 4-byte alignment.
    const aligned = source.byteOffset % 4 === 0 ? source : Uint8Array.from(source);
    this.bytes = Buffer.from(aligned.buffer, aligned.byteOffset, aligned.byteLength);
    this.words = new Uint32Array(
      aligned.buffer,
      aligned.byteOffset,
      Math.floor(aligned.byteLength / 4),
    );
    const h = this.words;
    if (h.length < HEADER_WORDS || h[0] !== MAGIC) throw new Error("not an oxcruise graph buffer");
    if (h[1] !== VERSION)
      throw new Error(`unsupported graph buffer version ${h[1]} (expected ${VERSION})`);
    if (h[15]! > aligned.byteLength)
      throw new Error(
        `truncated oxcruise graph buffer (${aligned.byteLength} bytes, header declares ${h[15]})`,
      );
    this.moduleCount = h[2]!;
    this.edgeCount = h[3]!;
    const stringCount = h[4]!;
    const packageCount = h[5]!;
    const view = (byteOffset: number, length: number) =>
      this.words.subarray(byteOffset / 4, byteOffset / 4 + length);
    this.stringOffsets = view(h[6]!, stringCount + 1);
    this.stringBase = h[7]!;
    this.modules = view(h[8]!, this.moduleCount * MODULE_STRIDE);
    this.edges = view(h[9]!, this.edgeCount * 8);
    this.outOffsets = view(h[10]!, this.moduleCount + 1);
    this.inOffsets = view(h[11]!, this.moduleCount + 1);
    this.inEdges = view(h[12]!, this.edgeCount);
    this.scc = view(h[13]!, this.moduleCount);
    this.packageStrings = view(h[14]!, packageCount);
    this.exportOffsets = view(h[18]!, this.moduleCount + 1);
    this.exports = view(h[19]!, h[16]! * 6);
    this.nameOffsets = view(h[20]!, this.edgeCount + 1);
    this.names = view(h[21]!, h[17]!);
    this.symbols = h[22] === 1;
    this.memberOffsets = view(h[23]!, h[16]! + 1);
    this.members = view(h[24]!, this.memberOffsets[h[16]!]!);
    this.cwdStr = h[25]!;
    this.sccRuntime = view(h[26]!, this.moduleCount);
    this.packageDirStrings = view(h[27]!, packageCount);
    this.tagOffsets = view(h[29]!, h[16]! + 1);
    this.tags = view(h[30]!, this.tagOffsets[h[16]!]!);
    this.strings = new Array<string | undefined>(stringCount).fill(undefined);
    this.nameLists = new Array<string[] | undefined>(this.edgeCount).fill(undefined);
  }

  /** Compare UTF-8 bytes of `target` against string `i` in the buffer (no string decode). */
  compareStringBytes(i: number, target: Buffer): number {
    const start = this.stringBase + this.stringOffsets[i]!;
    const end = this.stringBase + this.stringOffsets[i + 1]!;
    return this.bytes.compare(target, 0, target.length, start, end);
  }

  /** Binary-search module index by exact path directly over the UTF-8 string table. */
  findModuleIndex(path: string): number {
    const target = Buffer.from(path, "utf8");
    let lo = 0;
    let hi = this.moduleCount;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      const cmp = this.compareStringBytes(this.modules[mid * MODULE_STRIDE]!, target);
      if (cmp < 0) lo = mid + 1;
      else if (cmp > 0) hi = mid;
      else return mid;
    }
    return -1;
  }

  /** Range of export numbers of module `m`. */
  exportRange(m: number): [start: number, end: number] {
    return [this.exportOffsets[m]!, this.exportOffsets[m + 1]!];
  }
  exportName(x: number): string {
    return this.string(this.exports[x * 6]!);
  }
  exportFlags(x: number): number {
    return this.exports[x * 6 + 1]!;
  }
  exportLine(x: number): number {
    return this.exports[x * 6 + 2]!;
  }
  exportCol(x: number): number {
    return this.exports[x * 6 + 3]!;
  }
  /** Every member of the export is used (`E.A` for any `A`); `exportMembers` is then empty. */
  exportUsesAllMembers(x: number): boolean {
    return (this.exportFlags(x) & 16) !== 0;
  }
  /** The members of the export that are read, sorted; empty when it is unused or used whole. */
  exportMembers(x: number): string[] {
    const out: string[] = [];
    for (let i = this.memberOffsets[x]!; i < this.memberOffsets[x + 1]!; i++)
      out.push(this.string(this.members[i]!));
    return out;
  }
  /** JSDoc tags attached to export `x` (without leading `@`). */
  exportTags(x: number): readonly string[] {
    const tagBits = (this.exportFlags(x) >>> 5) & 0x3f;
    const tStart = this.tagOffsets[x]!;
    const tEnd = this.tagOffsets[x + 1]!;
    if (tagBits === 0 && tStart === tEnd) return EMPTY_STRINGS;
    const out: string[] = [];
    for (let b = 0; b < BUILTIN_EXPORT_TAGS.length; b++) {
      if ((tagBits & (1 << b)) !== 0) out.push(BUILTIN_EXPORT_TAGS[b]!);
    }
    for (let i = tStart; i < tEnd; i++) out.push(this.string(this.tags[i]!));
    return out;
  }
  /** Module a re-export reads from, or undefined. */
  exportFrom(x: number): number | undefined {
    const m = this.exports[x * 6 + 4]!;
    return m === NO_REF ? undefined : m;
  }
  exportImported(x: number): string | undefined {
    const s = this.exports[x * 6 + 5]!;
    return s === NO_REF ? undefined : this.string(s);
  }
  /** Names edge `e` uses; empty when it uses anything (see `edgeUsesAll`) or nothing. Decoded once. */
  edgeNames(e: number): readonly string[] {
    let out = this.nameLists[e];
    if (out === undefined) {
      out = [];
      for (let i = this.nameOffsets[e]!; i < this.nameOffsets[e + 1]!; i++)
        out.push(this.string(this.names[i]!));
      this.nameLists[e] = out;
    }
    return out;
  }
  edgeUsesAll(e: number): boolean {
    return (this.edgeFlags(e) & 8) !== 0;
  }

  string(i: number): string {
    let s = this.strings[i];
    if (s === undefined) {
      const start = this.stringBase + this.stringOffsets[i]!;
      const end = this.stringBase + this.stringOffsets[i + 1]!;
      s = this.bytes.toString("utf8", start, end);
      this.strings[i] = s;
    }
    return s;
  }

  get cwd(): string {
    return this.cwdStr === NO_REF ? "" : this.string(this.cwdStr);
  }
  get packageCount(): number {
    return this.packageStrings.length;
  }
  packageName(i: number): string {
    return this.string(this.packageStrings[i]!);
  }
  packageDir(i: number): string {
    return this.string(this.packageDirStrings[i]!);
  }

  modulePath(m: number): string {
    return this.string(this.modules[m * MODULE_STRIDE]!);
  }
  moduleFlags(m: number): number {
    return this.modules[m * MODULE_STRIDE + 1]!;
  }
  modulePackage(m: number): number {
    return this.modules[m * MODULE_STRIDE + 2]!;
  }
  moduleDependents(m: number): number {
    return this.modules[m * MODULE_STRIDE + 3]!;
  }
  moduleParseError(m: number): string | undefined {
    const s = this.modules[m * MODULE_STRIDE + 4]!;
    return s === NO_REF ? undefined : this.string(s);
  }
  moduleDependenciesCount(m: number): number {
    return this.modules[m * MODULE_STRIDE + 5]!;
  }
  edgeIsDynamic(e: number): boolean {
    const word = DYNAMIC_IMPORT_BIT < 32 ? this.edgeKindsLo(e) : this.edgeKindsHi(e);
    return ((word >>> (DYNAMIC_IMPORT_BIT & 31)) & 1) !== 0;
  }

  edgeFrom(e: number): number {
    return this.edges[e * 8]!;
  }
  edgeTo(e: number): number {
    return this.edges[e * 8 + 1]!;
  }
  edgeSpecifier(e: number): string {
    return this.string(this.edges[e * 8 + 2]!);
  }
  /** Kinds as two 32-bit halves of the 64-bit value. */
  edgeKindsLo(e: number): number {
    return this.edges[e * 8 + 3]!;
  }
  edgeKindsHi(e: number): number {
    return this.edges[e * 8 + 4]!;
  }
  edgeLine(e: number): number {
    return this.edges[e * 8 + 5]!;
  }
  edgeCol(e: number): number {
    return this.edges[e * 8 + 6]!;
  }
  edgeFlags(e: number): number {
    return this.edges[e * 8 + 7]!;
  }
}

class ModuleFacade implements Module {
  private deps: Dependency[] | undefined;
  private dependentList: Module[] | undefined;
  private exportList: Export[] | undefined;
  private readonly g: GraphFacade;
  readonly index: number;
  constructor(g: GraphFacade, index: number) {
    this.g = g;
    this.index = index;
  }

  get path(): string {
    return this.g.buf.modulePath(this.index);
  }
  get kind(): ModuleKind {
    return MODULE_KINDS[this.g.buf.moduleFlags(this.index) & 0xf] ?? "local";
  }
  get package(): string | undefined {
    const p = this.g.buf.modulePackage(this.index);
    return p === NO_PACKAGE ? undefined : this.g.buf.packageName(p);
  }
  get notFollowed(): boolean {
    return (this.g.buf.moduleFlags(this.index) & (1 << 4)) !== 0;
  }
  get orphan(): boolean {
    const { inOffsets, outOffsets } = this.g.buf;
    return (
      this.kind === "local" &&
      inOffsets[this.index] === inOffsets[this.index + 1] &&
      outOffsets[this.index] === outOffsets[this.index + 1]
    );
  }
  get parseError(): string | undefined {
    return this.g.buf.moduleParseError(this.index);
  }
  get dependencies(): readonly Dependency[] {
    if (!this.deps) {
      const { outOffsets } = this.g.buf;
      const start = outOffsets[this.index]!;
      const end = outOffsets[this.index + 1]!;
      this.deps = Array.from({ length: end - start }, (_, i) => this.g.edge(start + i));
    }
    return this.deps;
  }
  get dependents(): readonly Module[] {
    if (!this.dependentList) {
      const { inOffsets, inEdges } = this.g.buf;
      const out: Module[] = [];
      let last = -1;
      for (let i = inOffsets[this.index]!; i < inOffsets[this.index + 1]!; i++) {
        const from = this.g.buf.edgeFrom(inEdges[i]!);
        if (from !== this.index && from !== last) {
          last = from;
          out.push(this.g.module_(from));
        }
      }
      this.dependentList = out;
    }
    return this.dependentList;
  }
  get dependentCount(): number {
    return this.g.buf.moduleDependents(this.index);
  }
  get metrics(): ModuleMetrics {
    const ca = this.g.buf.moduleDependents(this.index);
    const ce = this.g.buf.moduleDependenciesCount(this.index);
    return { ca, ce, instability: ca + ce === 0 ? 0 : ce / (ca + ce) };
  }
  get isEntry(): boolean {
    return (this.g.buf.moduleFlags(this.index) & (1 << 6)) !== 0;
  }
  get isDevEntry(): boolean {
    return (this.g.buf.moduleFlags(this.index) & (1 << 7)) !== 0;
  }
  get exports(): readonly Export[] {
    if (!this.exportList) {
      const { buf } = this.g;
      const [start, end] = buf.exportRange(this.index);
      this.exportList = Array.from({ length: end - start }, (_, i) => {
        const x = start + i;
        const flags = buf.exportFlags(x);
        const from = buf.exportFrom(x);
        const line = buf.exportLine(x);
        return {
          module: this,
          name: buf.exportName(x),
          kind: EXPORT_KINDS[flags & 3]!,
          isType: (flags & 4) !== 0,
          used: (flags & 8) !== 0,
          usedMembers: (flags & 16) !== 0 ? "*" : buf.exportMembers(x),
          loc: line === 0 ? undefined : { line, col: buf.exportCol(x) },
          from: from === undefined ? undefined : this.g.module_(from),
          imported: buf.exportImported(x),
          tags: buf.exportTags(x),
        };
      });
    }
    return this.exportList;
  }
  is(kind: ModuleKind): boolean {
    return this.kind === kind;
  }
}

/** Bit of each dependency kind in the graph buffer. */
const DEP_KIND_BIT = new Map<DepKind, number>(DEP_KINDS.map((kind, bit) => [kind, bit]));

class DependencyFacade implements Dependency {
  private cycleCache: readonly Module[] | undefined | null = null;
  private kindsCache: readonly DepKind[] | null = null;
  private readonly g: GraphFacade;
  readonly index: number;
  constructor(g: GraphFacade, index: number) {
    this.g = g;
    this.index = index;
  }

  get from(): Module {
    return this.g.module_(this.g.buf.edgeFrom(this.index));
  }
  get to(): Module {
    return this.g.module_(this.g.buf.edgeTo(this.index));
  }
  get specifier(): string {
    return this.g.buf.edgeSpecifier(this.index);
  }
  get kinds(): readonly DepKind[] {
    if (this.kindsCache === null) {
      const out: DepKind[] = [];
      let w = this.g.buf.edgeKindsLo(this.index) >>> 0;
      while (w !== 0) {
        const bit = 31 - Math.clz32(w & -w);
        if (bit < DEP_KINDS.length) out.push(DEP_KINDS[bit]!);
        w = (w & (w - 1)) >>> 0;
      }
      w = this.g.buf.edgeKindsHi(this.index) >>> 0;
      while (w !== 0) {
        const bit = 32 + (31 - Math.clz32(w & -w));
        if (bit < DEP_KINDS.length) out.push(DEP_KINDS[bit]!);
        w = (w & (w - 1)) >>> 0;
      }
      this.kindsCache = out;
    }
    return this.kindsCache;
  }
  get moduleSystem(): ModuleSystem {
    return MODULE_SYSTEMS[(this.g.buf.edgeFlags(this.index) >>> 4) & 3] ?? "esm";
  }
  get names(): "*" | readonly string[] {
    return this.g.buf.edgeUsesAll(this.index) ? "*" : this.g.buf.edgeNames(this.index);
  }
  get loc(): Loc | undefined {
    const line = this.g.buf.edgeLine(this.index);
    return line === 0 ? undefined : { line, col: this.g.buf.edgeCol(this.index) };
  }
  get typeOnly(): boolean {
    return (this.g.buf.edgeFlags(this.index) & 1) !== 0;
  }
  get circular(): boolean {
    return (this.g.buf.edgeFlags(this.index) & 2) !== 0;
  }
  get unresolved(): boolean {
    return (this.g.buf.edgeFlags(this.index) & 4) !== 0;
  }
  get cycle(): readonly Module[] | undefined {
    if (this.cycleCache === null)
      this.cycleCache = this.circular ? this.g.shortestCycle(this.index) : undefined;
    return this.cycleCache;
  }
  is(kind: DepKind): boolean {
    const bit = DEP_KIND_BIT.get(kind);
    if (bit === undefined) throw new Error(`unknown dependency kind \`${kind}\``);
    const word = bit < 32 ? this.g.buf.edgeKindsLo(this.index) : this.g.buf.edgeKindsHi(this.index);
    return ((word >>> (bit & 31)) & 1) !== 0;
  }
}

/** An export of module `from` that reads from another module (`export { a } from`, `export *`, `export * as ns`). */
interface Reexporter {
  from: number;
  kind: ExportKind;
  /** The name `from` exports it under. */
  name: string;
  /** The name it reads (`a` in `export { a as b } from`). */
  imported: string | undefined;
}

export class GraphFacade implements Graph {
  readonly buf: GraphBuffer;
  private moduleCache: (ModuleFacade | undefined)[];
  private edgeCache: (DependencyFacade | undefined)[];
  private reexporterIndex: Map<number, Reexporter[]> | undefined;
  private declared: (Set<string> | undefined)[] = [];
  private allModules: Module[] | undefined;
  private allEdges: Dependency[] | undefined;
  private allPackages: string[] | undefined;
  private allWorkspacePackages: WorkspacePackage[] | undefined;
  private allFolders: string[] | undefined;

  constructor(source: Uint8Array) {
    this.buf = new GraphBuffer(source);
    this.moduleCache = new Array<ModuleFacade | undefined>(this.buf.moduleCount).fill(undefined);
    this.edgeCache = new Array<DependencyFacade | undefined>(this.buf.edgeCount).fill(undefined);
  }

  /** Module facade by index (cached, so identity comparisons work). */
  module_(i: number): Module {
    return (this.moduleCache[i] ??= new ModuleFacade(this, i));
  }
  edge(i: number): Dependency {
    return (this.edgeCache[i] ??= new DependencyFacade(this, i));
  }

  get moduleCount(): number {
    return this.buf.moduleCount;
  }
  get modules(): readonly Module[] {
    return (this.allModules ??= Array.from({ length: this.buf.moduleCount }, (_, i) =>
      this.module_(i),
    ));
  }
  get dependencies(): readonly Dependency[] {
    return (this.allEdges ??= Array.from({ length: this.buf.edgeCount }, (_, i) => this.edge(i)));
  }
  get cwd(): string {
    return this.buf.cwd;
  }
  get packages(): readonly string[] {
    return (this.allPackages ??= Array.from({ length: this.buf.packageCount }, (_, i) =>
      this.buf.packageName(i),
    ));
  }
  get workspacePackages(): readonly WorkspacePackage[] {
    return (this.allWorkspacePackages ??= Array.from({ length: this.buf.packageCount }, (_, i) => ({
      name: this.buf.packageName(i),
      dir: this.buf.packageDir(i),
    })));
  }
  get folders(): readonly string[] {
    if (this.allFolders) return this.allFolders;
    const folders = new Set<string>();
    for (const m of this.modules) {
      if (m.kind !== "local") continue;
      const slash = m.path.lastIndexOf("/");
      folders.add(slash < 0 ? "" : m.path.slice(0, slash));
    }
    return (this.allFolders = [...folders].sort());
  }

  module(path: string): Module | undefined {
    const i = this.buf.findModuleIndex(path);
    return i < 0 ? undefined : this.module_(i);
  }

  get symbols(): boolean {
    return this.buf.symbols;
  }

  /** The re-exports that read from each module, built once from the exports of every module. */
  private reexporters(source: number): readonly Reexporter[] {
    if (!this.reexporterIndex) {
      const index = new Map<number, Reexporter[]>();
      const { buf } = this;
      for (let m = 0; m < buf.moduleCount; m++) {
        const [start, end] = buf.exportRange(m);
        for (let x = start; x < end; x++) {
          const target = buf.exportFrom(x);
          if (target === undefined) continue;
          const entry: Reexporter = {
            from: m,
            kind: EXPORT_KINDS[buf.exportFlags(x) & 3]!,
            name: buf.exportName(x),
            imported: buf.exportImported(x),
          };
          const list = index.get(target);
          if (list) list.push(entry);
          else index.set(target, [entry]);
        }
      }
      this.reexporterIndex = index;
    }
    return this.reexporterIndex.get(source) ?? [];
  }

  /** Does module `m` export something called `name` itself? That hides what `export *` would supply. */
  private declares(m: number, name: string): boolean {
    let names = this.declared[m];
    if (!names) {
      names = new Set();
      const [start, end] = this.buf.exportRange(m);
      for (let x = start; x < end; x++) names.add(this.buf.exportName(x));
      this.declared[m] = names;
    }
    return names.has(name);
  }

  /**
   * Modules that import export `name` of `module`: those that use it, and those that re-export
   * it (`export { name } from`, `export *`), followed through the re-exports to their users.
   * A module that exports `name` itself hides the `export *` of another one, as in the
   * `unused-exports` rule. `name` may be `Export.member`.
   */
  importersOf(module: Module, name: string): Module[] {
    if (!this.buf.symbols)
      throw new Error(
        'exports were not extracted; declare `needs: ["symbols"]` on the plugin or pass `symbols: true` to `cruise()`',
      );
    const { buf } = this;
    const found = new Set<number>();
    const seen = new Set<string>();
    // `whole`: only a use of the name itself counts, not of its members (`ns` but not `ns.a`)
    const visit = (m: number, n: string, whole: boolean) => {
      const key = `${m}\0${n}\0${whole}`;
      if (seen.has(key)) return;
      seen.add(key);
      const prefix = n + ".";
      for (let i = buf.inOffsets[m]!; i < buf.inOffsets[m + 1]!; i++) {
        const e = buf.inEdges[i]!;
        if (
          buf.edgeUsesAll(e) ||
          buf.edgeNames(e).some((x) => x === n || (!whole && x.startsWith(prefix)))
        )
          found.add(buf.edgeFrom(e));
      }
      // a module that re-exports `n` from `m` hands the question on
      const dot = n.indexOf(".");
      const head = dot < 0 ? n : n.slice(0, dot);
      const rest = dot < 0 ? "" : n.slice(dot + 1);
      for (const r of this.reexporters(m)) {
        if (r.kind === "reexport") {
          if ((r.imported ?? r.name) !== head) continue;
          found.add(r.from);
          visit(r.from, rest === "" ? r.name : `${r.name}.${rest}`, whole);
        } else if (r.kind === "star") {
          if (head === "default" || this.declares(r.from, head)) continue;
          found.add(r.from);
          visit(r.from, n, whole);
        } else if (r.kind === "namespace") {
          found.add(r.from);
          visit(r.from, `${r.name}.${n}`, whole);
          visit(r.from, r.name, true);
        }
      }
    };
    visit(module.index, name, false);
    found.delete(module.index);
    return [...found].sort((a, b) => a - b).map((m) => this.module_(m));
  }

  private edgeAllowed(e: number, opts?: TraversalOptions): boolean {
    if (opts?.includeTypeOnly === false && (this.buf.edgeFlags(e) & 1) !== 0) return false;
    if (opts?.includeDynamic === false && this.buf.edgeIsDynamic(e)) return false;
    return true;
  }

  /** An edge from `m` to itself that lies on a cycle, read from the buffer without facades. */
  private hasSelfLoop(m: number, opts?: TraversalOptions): boolean {
    for (let e = this.buf.outOffsets[m]!; e < this.buf.outOffsets[m + 1]!; e++) {
      if (this.buf.edgeTo(e) === m && this.edgeAllowed(e, opts)) return true;
    }
    return false;
  }

  cycles(opts?: TraversalOptions): Module[][] {
    const n = this.buf.moduleCount;
    if (n === 0) return [];
    if (opts?.includeDynamic === false) {
      return this.cyclesFiltered(opts);
    }
    const scc = opts?.includeTypeOnly === false ? this.buf.sccRuntime : this.buf.scc;
    let maxId = 0;
    for (let m = 0; m < n; m++) {
      const id = scc[m]!;
      if (id > maxId) maxId = id;
    }
    const counts = new Uint32Array(maxId + 1);
    for (let m = 0; m < n; m++) counts[scc[m]!]! += 1;

    const out: Module[][] = [];
    const slot = new Int32Array(maxId + 1).fill(-1);
    for (let m = 0; m < n; m++) {
      const id = scc[m]!;
      const c = counts[id]!;
      if (c > 1) {
        let s = slot[id]!;
        if (s < 0) {
          s = out.length;
          slot[id] = s;
          out.push([]);
        }
        out[s]!.push(this.module_(m));
      } else if (c === 1 && this.hasSelfLoop(m, opts)) {
        out.push([this.module_(m)]);
      }
    }
    return out;
  }

  /** Iterative Tarjan SCC over edges allowed by `opts` (used when `includeDynamic: false`). */
  private cyclesFiltered(opts: TraversalOptions): Module[][] {
    const n = this.buf.moduleCount;
    const { outOffsets } = this.buf;
    const index = new Int32Array(n).fill(-1);
    const lowlink = new Int32Array(n);
    const onStack = new Uint8Array(n);
    const tarjanStack = new Int32Array(n);
    let tsTop = 0;
    let nextIndex = 0;

    // Iterative DFS call stack: node and its current edge cursor.
    const callNode = new Int32Array(n);
    const callEdge = new Int32Array(n);
    const out: Module[][] = [];

    for (let start = 0; start < n; start++) {
      if (index[start] !== -1) continue;
      let depth = 0;
      callNode[0] = start;
      callEdge[0] = outOffsets[start]!;
      index[start] = lowlink[start] = nextIndex++;
      tarjanStack[tsTop++] = start;
      onStack[start] = 1;

      while (depth >= 0) {
        const v = callNode[depth]!;
        const end = outOffsets[v + 1]!;
        let advanced = false;
        while (callEdge[depth]! < end) {
          const e = callEdge[depth]!;
          callEdge[depth] = e + 1;
          if (!this.edgeAllowed(e, opts)) continue;
          const w = this.buf.edgeTo(e);
          if (index[w] === -1) {
            depth++;
            callNode[depth] = w;
            callEdge[depth] = outOffsets[w]!;
            index[w] = lowlink[w] = nextIndex++;
            tarjanStack[tsTop++] = w;
            onStack[w] = 1;
            advanced = true;
            break;
          } else if (onStack[w] === 1 && index[w]! < lowlink[v]!) {
            lowlink[v] = index[w]!;
          }
        }
        if (advanced) continue;

        if (lowlink[v] === index[v]) {
          const comp: number[] = [];
          while (true) {
            const w = tarjanStack[--tsTop]!;
            onStack[w] = 0;
            comp.push(w);
            if (w === v) break;
          }
          if (comp.length > 1) {
            comp.sort((a, b) => a - b);
            out.push(comp.map((m) => this.module_(m)));
          } else if (this.hasSelfLoop(v, opts)) {
            out.push([this.module_(v)]);
          }
        }
        depth--;
        if (depth >= 0) {
          const parent = callNode[depth]!;
          if (lowlink[v]! < lowlink[parent]!) lowlink[parent] = lowlink[v]!;
        }
      }
    }
    out.sort((a, b) => a[0]!.index - b[0]!.index);
    return out;
  }

  reach(from: Module | readonly Module[], opts?: TraversalOptions): Module[] {
    const n = this.buf.moduleCount;
    const starts = Array.isArray(from) ? from : [from as Module];
    const seen = new Uint8Array(n);
    const queue = new Int32Array(n);
    let tail = 0;
    for (let i = 0; i < starts.length; i++) {
      const idx = starts[i]!.index;
      if (seen[idx] === 0) {
        seen[idx] = 1;
        queue[tail++] = idx;
      }
    }
    const out: Module[] = [];
    const { outOffsets } = this.buf;
    const filter = opts?.includeTypeOnly === false || opts?.includeDynamic === false;
    for (let head = 0; head < tail; head++) {
      const m = queue[head]!;
      for (let e = outOffsets[m]!; e < outOffsets[m + 1]!; e++) {
        if (filter && !this.edgeAllowed(e, opts)) continue;
        const to = this.buf.edgeTo(e);
        if (seen[to] === 0) {
          seen[to] = 1;
          queue[tail++] = to;
          out.push(this.module_(to));
        }
      }
    }
    return out;
  }

  shortestPath(from: Module, to: Module, opts?: TraversalOptions): Module[] | undefined {
    const a = from.index;
    const b = to.index;
    if (a === b) return [from];
    const n = this.buf.moduleCount;
    const seen = new Uint8Array(n);
    const pred = new Int32Array(n).fill(-1);
    const queue = new Int32Array(n);
    seen[a] = 1;
    let tail = 0;
    queue[tail++] = a;
    const { outOffsets } = this.buf;
    const filter = opts?.includeTypeOnly === false || opts?.includeDynamic === false;
    let found = false;
    bfs: for (let head = 0; head < tail; head++) {
      const m = queue[head]!;
      for (let e = outOffsets[m]!; e < outOffsets[m + 1]!; e++) {
        if (filter && !this.edgeAllowed(e, opts)) continue;
        const next = this.buf.edgeTo(e);
        if (seen[next] !== 0) continue;
        seen[next] = 1;
        pred[next] = m;
        if (next === b) {
          found = true;
          break bfs;
        }
        queue[tail++] = next;
      }
    }
    if (!found) return undefined;
    const path: Module[] = [];
    for (let cur = b; cur !== -1; cur = pred[cur]!) {
      path.push(this.module_(cur));
      if (cur === a) break;
    }
    return path.reverse();
  }

  dependentsTransitively(target: Module | readonly Module[], opts?: TraversalOptions): Module[] {
    const n = this.buf.moduleCount;
    const starts = Array.isArray(target) ? target : [target as Module];
    const seen = new Uint8Array(n);
    const queue = new Int32Array(n);
    let tail = 0;
    for (let i = 0; i < starts.length; i++) {
      const idx = starts[i]!.index;
      if (seen[idx] === 0) {
        seen[idx] = 1;
        queue[tail++] = idx;
      }
    }
    const out: Module[] = [];
    const { inOffsets, inEdges } = this.buf;
    const filter = opts?.includeTypeOnly === false || opts?.includeDynamic === false;
    for (let head = 0; head < tail; head++) {
      const m = queue[head]!;
      for (let i = inOffsets[m]!; i < inOffsets[m + 1]!; i++) {
        const e = inEdges[i]!;
        if (filter && !this.edgeAllowed(e, opts)) continue;
        const from = this.buf.edgeFrom(e);
        if (seen[from] === 0) {
          seen[from] = 1;
          queue[tail++] = from;
          out.push(this.module_(from));
        }
      }
    }
    return out;
  }

  affectedBy(paths: GlobPaths, opts?: TraversalOptions): Module[] {
    const matches = compilePathFilter(paths);
    const seeds: Module[] = [];
    for (let i = 0; i < this.buf.moduleCount; i++) {
      if (matches(this.buf.modulePath(i))) seeds.push(this.module_(i));
    }
    if (seeds.length === 0) return [];
    const dependents = this.dependentsTransitively(seeds, opts);
    const all = [...seeds, ...dependents];
    all.sort((a, b) => a.index - b.index);
    return all;
  }

  /** BFS from `to` back to `from` inside the component, as in the Rust analysis. */
  shortestCycle(edge: number): Module[] | undefined {
    const a = this.buf.edgeFrom(edge);
    const b = this.buf.edgeTo(edge);
    if (a === b) return [this.module_(a)];
    const n = this.buf.moduleCount;
    const component = this.buf.scc[a]!;
    const seen = new Uint8Array(n);
    const via = new Int32Array(n);
    const queue = new Int32Array(n);
    seen[b] = 1;
    let tail = 0;
    queue[tail++] = b;
    let found = false;
    const { outOffsets, scc } = this.buf;
    bfs: for (let head = 0; head < tail; head++) {
      const m = queue[head]!;
      for (let e = outOffsets[m]!; e < outOffsets[m + 1]!; e++) {
        const to = this.buf.edgeTo(e);
        if (seen[to] !== 0 || scc[to] !== component) continue;
        seen[to] = 1;
        via[to] = e;
        if (to === a) {
          found = true;
          break bfs;
        }
        queue[tail++] = to;
      }
    }
    if (!found) return undefined;
    const back: number[] = [];
    for (let cur = a; cur !== b;) {
      const e = via[cur]!;
      const from = this.buf.edgeFrom(e);
      back.push(from);
      cur = from;
    }
    return [this.module_(a), ...back.reverse().map((m) => this.module_(m))];
  }
}
