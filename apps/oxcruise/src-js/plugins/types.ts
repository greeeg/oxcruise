// Public types of the plugin API (`oxcruise/plugin`). Written by hand; the DepKind union is generated.

import type { DepKind } from "./kinds.generated.ts";

export type { DepKind };

/**
 * What a module is, with the names the config's `to.kind` uses: `local` is a file of the project,
 * `package` a file inside `node_modules` (resolved, not parsed), `builtin` a Node.js built-in and
 * `unresolved` an import that could not be resolved.
 */
export type ModuleKind = "local" | "package" | "builtin" | "unresolved";

export interface Loc {
  /** 1-based. */
  line: number;
  /** 1-based, in Unicode code points. */
  col: number;
}

/** Robert Martin's coupling metrics for one module. */
export interface ModuleMetrics {
  /** Afferent coupling: distinct modules depending on this one. */
  readonly ca: number;
  /** Efferent coupling: distinct modules this one depends on. */
  readonly ce: number;
  /** `ce / (ca + ce)`, or `0` for isolated modules. */
  readonly instability: number;
}

/** A workspace package in a monorepo. */
export interface WorkspacePackage {
  readonly name: string;
  /** Directory relative to the cruise root, `/`-separated (`""` for the root package). */
  readonly dir: string;
}

/** Edge filtering options for graph traversals (`cycles`, `reach`, `shortestPath`, `dependentsTransitively`, `affectedBy`). */
export interface TraversalOptions {
  /** Include `import type` / `export type` edges (default: `true`). */
  includeTypeOnly?: boolean;
  /** Include dynamic `import()` edges (default: `true`). */
  includeDynamic?: boolean;
}

/** A single glob or list of globs (`!` negates). */
export type GlobPaths = string | readonly string[];

/** A node of the module graph: a project file, an installed package file, a built-in or an unresolved specifier. */
export interface Module {
  /** Index in `graph.modules`. */
  readonly index: number;
  /** Path relative to the cruise root, `/`-separated. For builtin and unresolved modules, the specifier. */
  readonly path: string;
  readonly kind: ModuleKind;
  /** Workspace package this module belongs to. */
  readonly package: string | undefined;
  /** Kept in the graph but its dependencies were not explored (`doNotFollow`, depth limit, node_modules). */
  readonly notFollowed: boolean;
  /** Local module with no incoming and no outgoing dependencies. */
  readonly orphan: boolean;
  /** Parse error message if the module could not be parsed. */
  readonly parseError: string | undefined;
  /** Dependencies of this module, sorted by target path, then specifier. */
  readonly dependencies: readonly Dependency[];
  /** Distinct modules that depend on this one. */
  readonly dependents: readonly Module[];
  readonly dependentCount: number;
  /** Robert Martin's coupling metrics (`ca`, `ce`, `instability`) in O(1). */
  readonly metrics: ModuleMetrics;
  /** Whether this module is a production entry point (when entry analysis ran). */
  readonly isEntry: boolean;
  /** Whether this module is a dev/support entry point (when entry analysis ran). */
  readonly isDevEntry: boolean;
  /** What the module exports, sorted by name. Empty when exports were not extracted (see `Graph.symbols`). */
  readonly exports: readonly Export[];
  is(kind: ModuleKind): boolean;
}

export type ExportKind = "local" | "reexport" | "star" | "namespace";

/** One export of a module. */
export interface Export {
  /** The module that declares it. */
  readonly module: Module;
  /** The name importers use: `default` for the default export, `*` for `export *`. */
  readonly name: string;
  readonly kind: ExportKind;
  /** A type or interface. */
  readonly isType: boolean;
  /**
   * Some module imports it, or it is part of an entry point's interface. Entry points are the
   * modules nothing imports, the files `package.json` publishes, the files the tools in
   * `package.json` load by convention, and plugin `entries` / `devEntries`. It is computed with
   * the default options of `unused-exports` (it does not look at enum members, duplicate exports
   * or a rule's `entries`, `devEntries`, `production` and `conventions`), so the rule is the
   * authoritative report.
   */
  readonly used: boolean;
  /**
   * The members read as `Export.member` (`E.A` for an enum, `ns.a` for a namespace): `"*"` when the
   * export is used whole or by an entry point, so any member may be read; otherwise the names, sorted
   * (empty when nothing uses it).
   */
  readonly usedMembers: "*" | readonly string[];
  readonly loc: Loc | undefined;
  /** Module a re-export reads from. */
  readonly from: Module | undefined;
  /** Name read from `from`: `a` in `export { a as b } from "x"`. */
  readonly imported: string | undefined;
  /**
   * JSDoc tags attached to this export (without leading `@`). Built-in tags (`"public"`,
   * `"internal"`, `"ignore"`, `"alpha"`, `"beta"`, `"deprecated"`) are always extracted when
   * `symbols` is enabled; custom tags are populated when declared in a plugin's `jsdocTags` or
   * configured in an active `unused-exports.ignoreTagged` rule. (Not serialized in `ExportJson`.)
   */
  readonly tags: readonly string[];
}

/** One import, export, require... of `from` pointing at `to`. */
export interface Dependency {
  /** Index in `graph.dependencies`; stable within a run. */
  readonly index: number;
  readonly from: Module;
  readonly to: Module;
  /** The specifier as written in the source. */
  readonly specifier: string;
  readonly kinds: readonly DepKind[];
  readonly moduleSystem: ModuleSystem;
  readonly loc: Loc | undefined;
  readonly typeOnly: boolean;
  /**
   * On a cycle of the whole graph, type-only edges included; `circular-dependencies` ignores type-only
   * edges by default (`includeTypeOnly`).
   */
  readonly circular: boolean;
  readonly unresolved: boolean;
  /**
   * What `from` uses of `to`: `"*"` for anything (a `require`, a dynamic `import()`, a namespace
   * passed around), otherwise export names. `E.A` is the member `A` of export `E`; `ns.a` the
   * export `a` read through the namespace import `ns`. Empty for a bare `import "x"`.
   */
  readonly names: "*" | readonly string[];
  /** Shortest cycle through this dependency, starting at `from`; undefined if not circular. */
  readonly cycle: readonly Module[] | undefined;
  is(kind: DepKind): boolean;
}

export interface Graph {
  /** Number of modules in the graph, without materializing the `modules` array. */
  readonly moduleCount: number;
  readonly modules: readonly Module[];
  readonly dependencies: readonly Dependency[];
  /** Exports and used names were extracted, so `Module.exports`, `Dependency.names` and `importersOf` are meaningful. */
  readonly symbols: boolean;
  /**
   * Modules that use export `name` of `module`, directly or through `export { name } from`,
   * `export *` and `export * as ns`. Throws when exports were not extracted.
   */
  importersOf(module: Module, name: string): Module[];
  /** Project root directory (`cwd`), if available. */
  readonly cwd: string;
  /** Workspace package names. */
  readonly packages: readonly string[];
  /** Workspace packages with their relative directories. */
  readonly workspacePackages: readonly WorkspacePackage[];
  /** Distinct folders that contain at least one source module. */
  readonly folders: readonly string[];
  module(path: string): Module | undefined;
  /** Strongly connected components with more than one module (or a self-import). */
  cycles(opts?: TraversalOptions): Module[][];
  /** Everything reachable from `from` through dependencies, `from` excluded. */
  reach(from: Module | readonly Module[], opts?: TraversalOptions): Module[];
  /** Shortest dependency path from `from` to `to`, or `undefined` if unreachable. */
  shortestPath(from: Module, to: Module, opts?: TraversalOptions): Module[] | undefined;
  /** All modules that transitively depend on `target`, `target` excluded. */
  dependentsTransitively(target: Module | readonly Module[], opts?: TraversalOptions): Module[];
  /** Changed modules matching `paths` plus all their transitive dependents. */
  affectedBy(paths: GlobPaths, opts?: TraversalOptions): Module[];
}

/** A byte-range text replacement for `--fix`. */
export interface TextEdit {
  /** Start byte offset in the file (inclusive). */
  readonly start: number;
  /** End byte offset in the file (exclusive). */
  readonly end: number;
  /** Replacement text. */
  readonly text: string;
}

/** Whether an automatic fix is safe for `--fix` or requires `--fix-dangerously`. */
export type FixKind = "safe" | "dangerous";

/** Automatic fix attached to a plugin violation. */
export interface PluginFix {
  /** File path relative to `cwd` (defaults to the reported module/file). */
  readonly file?: string;
  /** Byte-range text edits to apply; required unless `deleteFile` is `true`, and cannot be combined with `deleteFile: true`. */
  readonly edits?: readonly TextEdit[];
  /** Delete `file` from disk instead of editing it (always treated as `"dangerous"` and requires `--fix-dangerously`; cannot be combined with `edits` or `kind: "safe"`). */
  readonly deleteFile?: boolean;
  /** Whether `--fix` (`"safe"`, default) or `--fix-dangerously` (`"dangerous"`) applies this fix. */
  readonly kind?: FixKind;
}

export type ReportPathHop = Module | { readonly module: Module; readonly dependency?: Dependency };

/** Report on a module, dependency, export, or non-module file/path. */
export type Report = {
  message: string;
  detail?: string;
  loc?: Loc;
  fix?: PluginFix;
} & (
  | { module: Module; path?: readonly ReportPathHop[] }
  | { dependency: Dependency; path?: readonly ReportPathHop[] }
  | { export: Export; path?: readonly ReportPathHop[] }
  | { file: string; path?: readonly ReportPathHop[] }
  | { path: string }
);

export interface RuleContext<Options = Record<string, unknown>> {
  /** Configured options with the defaults from `meta.schema` applied. */
  readonly options: Options;
  readonly graph: Graph;
  /** Project root directory. */
  readonly cwd: string;
  /** Fully qualified rule name, e.g. `acme/max-fan-out`. */
  readonly ruleName: string;
  /** The level the rule is configured with; what it reports gets this level. */
  readonly level: "error" | "warn";
  report(report: Report): void;
  /** Emit a non-fatal warning message for this run. */
  warn(message: string): void;
}

export interface RuleVisitors {
  module?(module: Module): void;
  dependency?(dependency: Dependency): void;
  export?(exp: Export): void;
  package?(pkg: WorkspacePackage): void;
  graph?(graph: Graph): void;
}

export interface OptionPropertySchema {
  type?: "string" | "number" | "boolean" | "array" | "object";
  enum?: readonly (string | number | boolean)[];
  items?: OptionPropertySchema;
  properties?: Record<string, OptionPropertySchema>;
  required?: readonly string[];
  default?: unknown;
  description?: string;
}

/**
 * `{ max: { type: "number", default: 15 } }`: the options a rule takes, their types and defaults.
 * Options that are not listed, or of another type, are an error.
 */
export type OptionsSchema = Record<string, OptionPropertySchema>;

type RequiredKeys<P> = P extends { required: readonly (infer R extends string)[] }
  ? string extends R
    ? never
    : R
  : never;

type InferSchemaType<P extends OptionPropertySchema> = P extends { enum: readonly (infer E)[] }
  ? E
  : P["type"] extends "string"
    ? string
    : P["type"] extends "number"
      ? number
      : P["type"] extends "boolean"
        ? boolean
        : P["type"] extends "array"
          ? P["items"] extends OptionPropertySchema
            ? readonly InferSchemaType<P["items"]>[]
            : readonly unknown[]
          : P["type"] extends "object"
            ? P["properties"] extends Record<string, OptionPropertySchema>
              ? {
                  [K in Extract<keyof P["properties"], RequiredKeys<P>>]: InferSchemaType<
                    P["properties"][K]
                  >;
                } & {
                  [K in Exclude<keyof P["properties"], RequiredKeys<P>>]?: InferSchemaType<
                    P["properties"][K]
                  >;
                }
              : Record<string, unknown>
            : unknown;

/** Infer strongly-typed `ctx.options` from a rule's `meta.schema`. */
export type InferOptions<S extends OptionsSchema> = {
  [K in keyof S]: S[K] extends { default: unknown }
    ? InferSchemaType<S[K]>
    : InferSchemaType<S[K]> | undefined;
};

export interface RuleDefinition<Options = Record<string, unknown>> {
  meta?: { docs?: string; fixable?: boolean; fixKind?: FixKind; schema?: OptionsSchema };
  create(context: RuleContext<Options>): RuleVisitors;
}

/** The native `json` result, as passed to plugin reporters. */
export interface CruiseResultJson {
  version: number;
  modules: ModuleJson[];
  violations: ViolationJson[];
  summary: {
    error: number;
    warn: number;
    suppressed: number;
    baselined: number;
    /** The entries of `modules`; unresolved specifiers are not counted. */
    totalModules: number;
    totalDependencies: number;
  };
  warnings: string[];
  /** Sorted `--baseline` entries that matched no violation in this run. Present when non-empty. */
  staleBaseline?: string[];
}

export interface ModuleJson {
  path: string;
  kind: ModuleKind;
  package?: string;
  notFollowed: boolean;
  orphan: boolean;
  dependencies: DependencyJson[];
  /** Modules that import this one; a module that imports itself is left out. */
  dependents: string[];
  parseError?: string;
  /** Present when exports were extracted. */
  exports?: ExportJson[];
  /** Present when coupling metrics were computed. */
  metrics?: ModuleMetrics;
}

export type ModuleSystem = "esm" | "cjs" | "amd" | "tsd";

export interface ExportJson {
  name: string;
  kind: ExportKind;
  isType?: boolean;
  line?: number;
  col?: number;
  from?: string;
  imported?: string;
  used: boolean;
}

export interface DependencyJson {
  to: string;
  toKind: ModuleKind;
  specifier: string;
  kinds: DepKind[];
  moduleSystem: ModuleSystem;
  line?: number;
  col?: number;
  /**
   * On a cycle of the whole graph, type-only edges included; `circular-dependencies` ignores type-only
   * edges by default (`includeTypeOnly`).
   */
  circular: boolean;
  /** The cycle a rule reported through this dependency, starting here; omitted when no rule reported a cycle on it. */
  cycle?: CycleHopJson[];
  /** The rules that reported this dependency. */
  rules?: RuleRefJson[];
  /** Present when exports were extracted: `"*"` or the names used. */
  names?: "*" | string[];
}

export interface CycleHopJson {
  module: string;
  /** Kinds of the dependency that leaves this module towards the next hop. */
  kinds: DepKind[];
}

export interface RuleRefJson {
  name: string;
  level: "error" | "warn";
}

export interface ViolationJson {
  rule: string;
  level: "error" | "warn";
  /**
   * `export`: an export of the module `from`. `file`: a non-module file (such as `package.json`),
   * or a folder / missing file reported by `folder-structure`, and `from` is its path.
   */
  kind: "dependency" | "module" | "cycle" | "reachability" | "export" | "file";
  from: string;
  to?: string;
  line?: number;
  col?: number;
  endLine?: number;
  endCol?: number;
  message: string;
  /** The modules of the cycle (`cycle`) or of the path to the target (`reachability`). */
  path?: CycleHopJson[];
}

export interface ReporterContext {
  readonly graph?: Graph;
  readonly cwd?: string;
  readonly color?: boolean;
}

export type ReporterFunction = (
  result: CruiseResultJson,
  context?: ReporterContext,
) => string | Promise<string>;

export interface PluginDefinition {
  meta: { name: string };
  // oxlint-disable-next-line typescript/no-explicit-any -- RuleContext<Options> is contravariant in Options
  rules?: Record<string, RuleDefinition<any>>;
  reporters?: Record<string, ReporterFunction>;
  /**
   * Globs (relative to the cruise root) of modules the tools you use load without anyone importing
   * them, e.g. `["app/routes/**"]`. They are entry points for `unused-exports`, `unused-modules`
   * and `Export.used`.
   */
  entries?: string | readonly string[];
  /**
   * Globs (relative to the cruise root) of dev entry points that tools load during development or
   * CI, e.g. `["**\/*.stories.tsx", ".storybook/**"]`. `Export.used`, `unused-exports` and
   * `unused-modules` treat them as entry points in a normal run; in `production` mode
   * (`--production`), `unused-exports`, `unused-modules` and `unused-packages` skip them.
   */
  devEntries?: string | readonly string[];
  /**
   * What the plugin reads beyond the module graph. `"symbols"` extracts the exports of every module
   * and the names each import uses (`Module.exports`, `Dependency.names`, `Graph.importersOf`),
   * which costs an extra walk over every file.
   */
  needs?: "symbols"[];
  /**
   * Custom JSDoc tag names (with or without leading `@`, e.g. `["@api-public"]`) to collect on
   * exports into `Export.tags` when symbols are extracted.
   */
  jsdocTags?: readonly string[];
}
