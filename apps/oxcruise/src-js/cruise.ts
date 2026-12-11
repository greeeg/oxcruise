// Programmatic API: run a cruise and ask questions about the result, e.g. in an architecture test.
//
//   const g = await cruise({ cwd, entries: ["src"] });
//   expect(g.module("src/ui/x.ts")?.dependsOn("src/db/**")).toBe(false);
//
// With `symbols: true` it also answers questions about exports:
//
//   const g = await cruise({ cwd, symbols: true });
//   expect(g.module("packages/core/src/index.ts")!.unusedExports()).toEqual([]);
//   expect(g.whoImports("src/db/client.ts", "query").every((m) => m.path.startsWith("src/repo/"))).toBe(true);

import { runCruise } from "./bindings.js";
import type { Rules } from "./config.generated.ts";
import { matchesGlob } from "./glob.ts";
import { createHost } from "./host.ts";
import { GraphFacade } from "./plugins/graph.ts";
import type {
  CruiseResultJson,
  Dependency,
  Export,
  Graph,
  Module,
  ModuleKind,
  ViolationJson,
} from "./plugins/types.ts";

type AtLeastOne<T> = { [K in keyof T]-?: Pick<T, K> & Partial<Omit<T, K>> }[keyof T];
type NonEmptyRuleOverride<V> = V extends string
  ? V
  : V extends Record<string, unknown>
    ? keyof V extends never
      ? never
      : string extends keyof V
        ? V
        : AtLeastOne<V>
    : V;

/**
 * Rule level or option overrides for `cruise()`. Like `Rules`, but rejects empty `{}` objects
 * at compile time because `cruise()` requires a level or at least one option per entry.
 */
export type CruiseRules = {
  [K in keyof Rules]?: NonEmptyRuleOverride<Exclude<Rules[K], undefined>>;
};

export interface CruiseOptions {
  /** Directory to run in (default: the current directory). */
  cwd?: string;
  /** Entries; default: the config's `entries`, or `.` */
  entries?: string | readonly string[];
  /** Config file; default: discovered in `cwd`. */
  config?: string;
  /** Path to a baseline file (the CLI's `--baseline`). Violations listed in it are left out of `violations` and counted in `summary.baselined`. */
  baseline?: string;
  /** Globs of modules to leave out of the graph, on top of the config's `ignorePatterns`. */
  ignorePatterns?: string | readonly string[];
  /** Follow dependencies at most this many hops from the entries. Deeper modules are not in the graph, so no rule sees them either. */
  maxDepth?: number;
  threads?: number;
  /**
   * Production mode for `unused-exports`, `unused-packages` and `unused-modules`: tests and dev
   * entries are left out, and `devDependencies` are not checked (the CLI's `--production`).
   */
  production?: boolean;
  /**
   * Rule level and option overrides, on top of the config file (the CLI's `--rule`).
   * For example `{ "unused-exports": { types: false } }` or `{ "unused-modules": "off" }`.
   * Unlike `rules` in a config file, an object without `level` keeps the rule's configured level
   * (rules that are `off` stay `off`), and passing a `level` overrides per-file `overrides` too.
   */
  rules?: CruiseRules;
  /**
   * Also extract exports and the names each import uses (default `false`: costs an extra walk over
   * every file). Needed for `ModuleHandle.exports`, `unusedExports()`, `importersOf()`, `isUsed()`
   * and `CruiseResult.whoImports()`. Rules that read symbols, and plugins that
   * declare `needs: ["symbols"]`, turn it on anyway.
   */
  symbols?: boolean;
}

/** What `runCruise` returns next to the graph buffer. */
interface Report {
  violations: ViolationJson[];
  summary: CruiseResultJson["summary"];
  staleBaseline?: string[];
  warnings?: string[];
}

export class ModuleHandle {
  private readonly result: CruiseResult;
  /** The module in the graph, the same object plugin rules get. */
  readonly module: Module;
  constructor(result: CruiseResult, module: Module) {
    this.result = result;
    this.module = module;
  }

  get path(): string {
    return this.module.path;
  }
  get kind(): ModuleKind {
    return this.module.kind;
  }
  get package(): string | undefined {
    return this.module.package;
  }
  get notFollowed(): boolean {
    return this.module.notFollowed;
  }
  get orphan(): boolean {
    return this.module.orphan;
  }
  get parseError(): string | undefined {
    return this.module.parseError;
  }
  get dependentCount(): number {
    return this.module.dependentCount;
  }
  is(kind: ModuleKind): boolean {
    return this.module.is(kind);
  }
  get dependencies(): readonly Dependency[] {
    return this.module.dependencies;
  }
  get dependents(): readonly ModuleHandle[] {
    return this.module.dependents.map((m) => this.result.handleOf(m));
  }
  get violations(): readonly ViolationJson[] {
    return this.result.violationsOf(this.path);
  }

  /** What the module exports. Needs `cruise({ symbols: true })`. */
  get exports(): readonly Export[] {
    this.result.requireSymbols();
    return this.module.exports;
  }

  /**
   * Exports that no module uses (`export *` aside); entry points are not reported. Needs `symbols: true`.
   * It answers with the default options of `unused-exports`, and knows nothing of enum members or
   * duplicate exports: the rule is the authoritative report.
   */
  unusedExports(): readonly Export[] {
    return this.exports.filter((x) => !x.used && x.kind !== "star");
  }

  /**
   * Is export `name` used by some module, or part of an entry point's interface? A dotted name
   * `E.A` asks about a member: `E` is used and `A` is read, or `E` is used whole (like
   * `unused-exports` does for enum members). Needs `symbols: true`.
   */
  isUsed(name: string): boolean {
    const dot = name.indexOf(".");
    if (dot <= 0) return this.exports.some((x) => x.name === name && x.used);
    const [exportName, member] = [name.slice(0, dot), name.slice(dot + 1)];
    return this.exports.some(
      (x) =>
        x.name === exportName &&
        x.used &&
        (x.usedMembers === "*" || x.usedMembers.includes(member)),
    );
  }

  /** Modules that use export `name`, directly or through re-exports. Needs `symbols: true`. */
  importersOf(name: string): ModuleHandle[] {
    this.result.requireSymbols();
    return this.result.graph.importersOf(this.module, name).map((m) => this.result.handleOf(m));
  }

  /** Does this module import a module whose path matches `target` (a path or glob)? */
  dependsOn(target: string): boolean {
    return this.module.dependencies.some((d) => matchesGlob(target, d.to.path));
  }

  /** Does anything matching `target` get imported by this module, directly or through other modules? */
  dependsOnTransitively(target: string): boolean {
    const seen = new Set<number>([this.module.index]);
    const queue = [this.module];
    for (let head = 0; head < queue.length; head++) {
      for (const d of queue[head]!.dependencies) {
        if (matchesGlob(target, d.to.path)) return true;
        if (!seen.has(d.to.index)) {
          seen.add(d.to.index);
          queue.push(d.to);
        }
      }
    }
    return false;
  }
}

export class CruiseResult {
  /** The whole graph, as plugin rules see it. */
  readonly graph: Graph;
  readonly violations: readonly ViolationJson[];
  readonly summary: CruiseResultJson["summary"];
  /** Sorted `baseline` entries that matched no violation in this run. */
  readonly staleBaseline: readonly string[];
  /** Config and engine warnings (dead `forbid` rules, no-entry warnings, etc.). */
  readonly warnings: readonly string[];
  private readonly handles: (ModuleHandle | undefined)[];
  private all: readonly ModuleHandle[] | undefined;
  private byModule: Map<string, ViolationJson[]> | undefined;

  constructor(graph: Graph, report: Report) {
    this.graph = graph;
    this.violations = report.violations;
    this.summary = report.summary;
    this.staleBaseline = report.staleBaseline ?? [];
    this.warnings = report.warnings ?? [];
    this.handles = new Array(graph.moduleCount);
  }

  /** Every module except unresolved specifiers; the handles are built once. */
  get modules(): readonly ModuleHandle[] {
    return (this.all ??= this.graph.modules
      .filter((m) => m.kind !== "unresolved")
      .map((m) => this.handle(m)));
  }

  module(path: string): ModuleHandle | undefined {
    const m = this.graph.module(path);
    return m && m.kind !== "unresolved" ? this.handle(m) : undefined;
  }

  /** Source modules whose path matches the glob. */
  modulesMatching(glob: string): ModuleHandle[] {
    return this.modules.filter((m) => m.kind === "local" && matchesGlob(glob, m.path));
  }

  /** Violations reported on `path`. */
  violationsOf(path: string): readonly ViolationJson[] {
    if (!this.byModule) {
      this.byModule = new Map();
      for (const v of this.violations) {
        const list = this.byModule.get(v.from);
        if (list) list.push(v);
        else this.byModule.set(v.from, [v]);
      }
    }
    return this.byModule.get(path) ?? [];
  }

  /** Throws unless the run extracted exports and used names. */
  requireSymbols(): void {
    if (!this.graph.symbols)
      throw new Error("exports were not extracted; run cruise() with `symbols: true`");
  }

  /** Modules that use export `name` of the module at `path`; `[]` if there is no such module. */
  whoImports(path: string, name: string): ModuleHandle[] {
    this.requireSymbols();
    return this.module(path)?.importersOf(name) ?? [];
  }

  handleOf(m: Module): ModuleHandle {
    return this.handle(m);
  }

  private handle(m: Module): ModuleHandle {
    return (this.handles[m.index] ??= new ModuleHandle(this, m));
  }
}

export async function cruise(options: CruiseOptions = {}): Promise<CruiseResult> {
  const args: string[] = [];
  const flag = (name: string, values: readonly string[] | undefined) =>
    values?.forEach((v) => args.push(`${name}=${v}`));
  if (options.cwd !== undefined) args.push(`--cwd=${options.cwd}`);
  if (options.config !== undefined) args.push(`--config=${options.config}`);
  if (options.baseline !== undefined) args.push(`--baseline=${options.baseline}`);
  if (options.maxDepth !== undefined) args.push(`--max-depth=${options.maxDepth}`);
  if (options.threads !== undefined) args.push(`--threads=${options.threads}`);
  if (options.symbols) args.push("--symbols");
  if (options.production) args.push("--production");
  if (options.rules) {
    const ruleErrors: string[] = [];
    for (const [name, entry] of Object.entries(options.rules)) {
      if (entry === undefined) continue;
      if (typeof entry === "string") {
        args.push(`--rule=${name}=${entry}`);
      } else if (entry === null || typeof entry !== "object" || Array.isArray(entry)) {
        ruleErrors.push(
          `invalid rule override for \`${name}\`: expected a level (\`off\`, \`warn\`, \`error\`) or an options object`,
        );
      } else {
        const entries = Object.entries(entry).filter(([, value]) => value !== undefined);
        if (entries.length === 0) {
          ruleErrors.push(
            `empty rule override for \`${name}\`: pass a level (\`off\`, \`warn\`, \`error\`) or at least one option`,
          );
          continue;
        }
        for (const [key, value] of entries) {
          if (key === "level") args.push(`--rule=${name}=${String(value)}`);
          else args.push(`--rule=${name}:${key}=${JSON.stringify(value)}`);
        }
      }
    }
    if (ruleErrors.length > 0) {
      throw new Error(ruleErrors.join("\n"));
    }
  }
  const toList = (v: string | readonly string[] | undefined): readonly string[] | undefined =>
    typeof v === "string" ? [v] : v;
  flag("--ignore-pattern", toList(options.ignorePatterns));
  // after `--`, so that a path starting with a dash is not taken for a flag
  const entries = toList(options.entries);
  if (entries?.length) args.push("--", ...entries);

  const host = createHost();
  const outcome = await runCruise(
    args,
    (r) => host.loadPlugin(r),
    (r) => host.runRules(r),
    (r) => host.renderReport(r),
    (p) => host.loadJsConfig(p),
  );
  // Findings are a result; a run that could not produce a graph is an error.
  if (!outcome.graph || !outcome.report) {
    throw new Error(outcome.stderr.trim() || `oxcruise exited with code ${outcome.exitCode}`);
  }
  return new CruiseResult(new GraphFacade(outcome.graph), JSON.parse(outcome.report) as Report);
}
