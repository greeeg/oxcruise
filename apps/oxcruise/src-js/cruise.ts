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

import { existsSync, mkdtempSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import { runCaptured, runCruise } from "./bindings.js";
import { flattenConfigExtends } from "./config.ts";
import type { Rules } from "./config.generated.ts";
import { compilePathFilter } from "./glob.ts";
import { createHost } from "./host.ts";
import type { OxcruiseConfigInput } from "./package/define.ts";
import { GraphFacade } from "./plugins/graph.ts";
import type {
  CruiseResultJson,
  Dependency,
  Export,
  GlobPaths,
  Graph,
  Module,
  ModuleKind,
  ModuleMetrics,
  ReporterFunction,
  TraversalOptions,
  ViolationJson,
} from "./plugins/types.ts";

/** Structured error thrown by `cruise()` and `visualize()` when configuration, CLI options, or plugins fail. */
export class OxcruiseError extends Error {
  readonly exitCode: number;
  readonly errors: readonly string[];

  constructor(message: string, exitCode = 2, errors?: readonly string[]) {
    super(message);
    this.name = "OxcruiseError";
    this.exitCode = exitCode;
    this.errors =
      errors ??
      message
        .split("\n")
        .map((l) => l.replace(/^error:\s*/, "").trim())
        .filter(Boolean);
  }
}

const compilePaths = compilePathFilter;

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
  /** Config file path, `false` to disable auto-discovery, or an in-memory config object. */
  config?: string | false | OxcruiseConfigInput;
  /** Restrict reported violations to files changed since a git ref (`string`) or an explicit list of changed files (`string[]`). */
  affected?: string | readonly string[];
  /** Compare against a git ref (`true` defaults to `"HEAD"`; resolves the merge base with `HEAD` for any branch, tag, or commit SHA other than `HEAD`) and report only newly introduced violations (the CLI's `--diff`). */
  diff?: string | true;
  /** Only report violations in matching workspace packages, by package name or directory glob (the CLI's `--workspace`). */
  workspace?: string | readonly string[];
  /** Path to a baseline file (the CLI's `--baseline`). Violations listed in it are left out of `violations` and counted in `summary.baselined`. */
  baseline?: string;
  /** Globs of modules to leave out of the graph, on top of the config's `ignorePatterns`. */
  ignorePatterns?: string | readonly string[];
  /** Follow dependencies at most this many hops from the entries. Deeper modules are not in the graph, so no rule sees them either. */
  maxDepth?: number;
  threads?: number;
  /**
   * Production mode for `unused-exports`, `unused-packages`, `unused-modules` and
   * `type-only-dependencies`: tests and dev entries are left out, and `devDependencies` are not
   * checked (the CLI's `--production`).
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
   * every file). Needed for `ModuleHandle.exports`, `unusedExports()`, `importersOf()`, `isUsed()`,
   * `CruiseResult.whoImports()`, and symbol inspection in `visualize()`. Rules that read symbols,
   * and plugins that declare `needs: ["symbols"]`, turn it on anyway.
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
  get metrics(): ModuleMetrics {
    return this.module.metrics;
  }
  get isEntry(): boolean {
    return this.module.isEntry;
  }
  get isDevEntry(): boolean {
    return this.module.isDevEntry;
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

  /** Does this module import a module whose path matches `target` (a glob or list of globs, `!` negates)? */
  dependsOn(target: GlobPaths): boolean {
    const match = compilePaths(target);
    return this.module.dependencies.some((d) => match(d.to.path));
  }

  /** Does anything matching `target` get imported by this module, directly or through other modules? */
  dependsOnTransitively(target: GlobPaths, opts?: TraversalOptions): boolean {
    const match = compilePaths(target);
    return this.result.graph.reach(this.module, opts).some((m) => match(m.path));
  }

  /** Shortest dependency path from this module to `target`, or `undefined` if unreachable. */
  shortestPath(target: string | ModuleHandle, opts?: TraversalOptions): ModuleHandle[] | undefined {
    const to = typeof target === "string" ? this.result.graph.module(target) : target.module;
    if (!to) return undefined;
    return this.result.graph
      .shortestPath(this.module, to, opts)
      ?.map((m) => this.result.handleOf(m));
  }

  /** All modules that transitively depend on this module. */
  dependentsTransitively(opts?: TraversalOptions): ModuleHandle[] {
    return this.result.graph
      .dependentsTransitively(this.module, opts)
      .map((m) => this.result.handleOf(m));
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

  /** Source modules whose path matches `glob` (a glob or list of globs, `!` negates). */
  modulesMatching(glob: GlobPaths): ModuleHandle[] {
    const match = compilePaths(glob);
    return this.modules.filter((m) => m.kind === "local" && match(m.path));
  }

  /** Strongly connected components with more than one module (or a self-import). */
  cycles(opts?: TraversalOptions): ModuleHandle[][] {
    return this.graph.cycles(opts).map((c) => c.map((m) => this.handle(m)));
  }

  /** Shortest dependency path from `from` to `to`, or `undefined` if unreachable. */
  shortestPath(
    from: string | ModuleHandle,
    to: string | ModuleHandle,
    opts?: TraversalOptions,
  ): ModuleHandle[] | undefined {
    const a = typeof from === "string" ? this.graph.module(from) : from.module;
    const b = typeof to === "string" ? this.graph.module(to) : to.module;
    if (!a || !b) return undefined;
    return this.graph.shortestPath(a, b, opts)?.map((m) => this.handle(m));
  }

  /** Changed modules matching `paths` plus all their transitive dependents. */
  affectedBy(paths: GlobPaths, opts?: TraversalOptions): ModuleHandle[] {
    return this.graph.affectedBy(paths, opts).map((m) => this.handle(m));
  }

  /** Local modules with no incoming and no outgoing dependencies. */
  orphans(): ModuleHandle[] {
    return this.modules.filter((m) => m.orphan);
  }

  /** Local modules reported by `unused-modules`. */
  unusedModules(): ModuleHandle[] {
    const paths = new Set(
      this.violations.filter((v) => v.rule === "unused-modules").map((v) => v.from),
    );
    return this.modules.filter((m) => paths.has(m.path));
  }

  /** Local modules marked as entry points. */
  entryPoints(): ModuleHandle[] {
    return this.modules.filter((m) => m.isEntry);
  }

  /** Format this result using a custom reporter function. */
  async format(reporter: ReporterFunction): Promise<string> {
    const edgeRules = new Map<string, { name: string; level: "error" | "warn" }[]>();
    const edgeCycles = new Map<string, ViolationJson["path"]>();
    for (const v of this.violations) {
      if (v.to !== undefined) {
        const key = `${v.from}\0${v.to}`;
        const list = edgeRules.get(key) ?? [];
        if (!list.some((r) => r.name === v.rule)) {
          list.push({ name: v.rule, level: v.level });
          edgeRules.set(key, list);
        }
        if (v.kind === "cycle" && v.path?.length && !edgeCycles.has(key)) {
          edgeCycles.set(key, v.path);
        }
      }
    }
    const resultJson: CruiseResultJson = {
      version: 6,
      modules: this.modules.map((m) => ({
        path: m.path,
        kind: m.kind,
        ...(m.package !== undefined ? { package: m.package } : {}),
        notFollowed: m.notFollowed,
        orphan: m.orphan,
        dependencies: m.dependencies.map((d) => {
          const key = `${m.path}\0${d.to.path}`;
          const rules = edgeRules.get(key);
          const cycle = edgeCycles.get(key);
          const names = this.graph.symbols
            ? d.names === "*"
              ? ("*" as const)
              : [...d.names]
            : undefined;
          return {
            to: d.to.path,
            toKind: d.to.kind,
            specifier: d.specifier,
            kinds: [...d.kinds],
            moduleSystem: d.moduleSystem,
            ...(d.loc ? { line: d.loc.line, col: d.loc.col } : {}),
            circular: d.circular,
            ...(cycle ? { cycle } : {}),
            ...(rules ? { rules } : {}),
            ...(names !== undefined ? { names } : {}),
          };
        }),
        dependents: m.dependents.map((d) => d.path),
        ...(m.parseError !== undefined ? { parseError: m.parseError } : {}),
        ...(this.graph.symbols && m.exports.length > 0
          ? {
              exports: m.exports.map((ex) => ({
                name: ex.name,
                kind: ex.kind,
                ...(ex.isType ? { isType: true } : {}),
                ...(ex.loc ? { line: ex.loc.line, col: ex.loc.col } : {}),
                ...(ex.from ? { from: ex.from.path } : {}),
                ...(ex.imported !== undefined ? { imported: ex.imported } : {}),
                used: ex.used,
              })),
            }
          : {}),
        metrics: m.metrics,
      })),
      violations: [...this.violations],
      summary: this.summary,
      warnings: [...this.warnings],
      ...(this.staleBaseline.length ? { staleBaseline: [...this.staleBaseline] } : {}),
    };
    return await reporter(resultJson, { graph: this.graph, cwd: this.graph.cwd, color: false });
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

export interface VisualizeOptions extends Omit<CruiseOptions, "affected" | "workspace" | "diff"> {
  /** Output HTML file path (default: `"oxcruise-report.html"` relative to `cwd`). */
  outFile?: string;
  /** Compare the current git state against a git ref (`true` defaults to `"HEAD"`; resolves the merge base with `HEAD` for any branch, tag, or commit SHA other than `HEAD`) and highlight the diff and blast radius. */
  diff?: string | true;
  /** Open the generated HTML report in the default browser (default: `false`). */
  open?: boolean;
}

export interface VisualizeResult {
  /** Absolute path to the generated self-contained HTML report. */
  outFile: string;
  /** Non-fatal warnings printed during the run. */
  warnings: readonly string[];
}

function buildCliArgs(
  options: CruiseOptions,
  extraFlags: readonly string[] = [],
): { args: string[]; tempDir: string | undefined } {
  const args: string[] = [...extraFlags];
  const flag = (name: string, values: readonly string[] | undefined) =>
    values?.forEach((v) => args.push(`${name}=${v}`));
  let tempDir: string | undefined;
  try {
    if (options.cwd !== undefined) args.push(`--cwd=${options.cwd}`);
    if (options.config === false) {
      tempDir = mkdtempSync(join(tmpdir(), "oxcruise-cfg-"));
      const cfgPath = join(tempDir, ".oxcruiserc.json");
      writeFileSync(cfgPath, "{}");
      args.push(`--config=${cfgPath}`, "--disable-nested-config");
    } else if (typeof options.config === "string") {
      args.push(`--config=${options.config}`);
    } else if (options.config && typeof options.config === "object") {
      tempDir = mkdtempSync(join(tmpdir(), "oxcruise-cfg-"));
      const cfgPath = join(tempDir, ".oxcruiserc.json");
      writeFileSync(cfgPath, JSON.stringify(flattenConfigExtends(options.config)));
      args.push(`--config=${cfgPath}`);
    }
    if (typeof options.affected === "string") {
      args.push(`--affected=${options.affected}`);
    } else if (Array.isArray(options.affected)) {
      for (const f of options.affected) args.push(`--affected-files=${f}`);
    }
    if (options.diff === true) args.push("--diff");
    else if (typeof options.diff === "string") args.push(`--diff=${options.diff}`);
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
        throw new OxcruiseError(ruleErrors.join("\n"), 2, ruleErrors);
      }
    }
    const toList = (v: string | readonly string[] | undefined): readonly string[] | undefined =>
      typeof v === "string" ? [v] : v;
    flag("--workspace", toList(options.workspace));
    flag("--ignore-pattern", toList(options.ignorePatterns));
    // after `--`, so that a path starting with a dash is not taken for a flag
    const entries = toList(options.entries);
    if (entries?.length) args.push("--", ...entries);
    return { args, tempDir };
  } catch (e) {
    if (tempDir) rmSync(tempDir, { recursive: true, force: true });
    throw e;
  }
}

export async function cruise(options: CruiseOptions = {}): Promise<CruiseResult> {
  const { args, tempDir } = buildCliArgs(options);

  try {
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
      throw new OxcruiseError(
        outcome.stderr.trim() || `oxcruise exited with code ${outcome.exitCode}`,
        outcome.exitCode,
      );
    }
    return new CruiseResult(new GraphFacade(outcome.graph), JSON.parse(outcome.report) as Report);
  } finally {
    if (tempDir) rmSync(tempDir, { recursive: true, force: true });
  }
}

/** Generate a self-contained single-file HTML architecture report. */
export async function visualize(options: VisualizeOptions = {}): Promise<VisualizeResult> {
  const baseCwd = options.cwd ? resolve(options.cwd) : process.cwd();
  const rawTarget = resolve(baseCwd, options.outFile ?? "oxcruise-report.html");
  const outFile =
    existsSync(rawTarget) && statSync(rawTarget).isDirectory()
      ? join(rawTarget, "index.html")
      : rawTarget;
  const extraFlags = [`--visualize=${rawTarget}`];
  if (options.open) extraFlags.push("--open");
  const { args, tempDir } = buildCliArgs(options, extraFlags);

  try {
    const host = createHost();
    const outcome = await runCaptured(
      args,
      (r) => host.loadPlugin(r),
      (r) => host.runRules(r),
      (r) => host.renderReport(r),
      (p) => host.loadJsConfig(p),
    );
    if (outcome.exitCode !== 0) {
      throw new OxcruiseError(
        outcome.stderr.trim() || `oxcruise exited with code ${outcome.exitCode}`,
        outcome.exitCode,
      );
    }
    const warnings = outcome.stderr
      .split("\n")
      .map((l) => l.trim())
      .filter((l) => l.startsWith("warning:"))
      .map((l) => l.replace(/^warning:\s*/, ""));
    return {
      outFile,
      warnings,
    };
  } finally {
    if (tempDir) rmSync(tempDir, { recursive: true, force: true });
  }
}
