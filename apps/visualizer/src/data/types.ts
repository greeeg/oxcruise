/** The payload that `oxcruise --visualize` writes into `data.js`. Columns, not objects. */
export interface VizData {
  version: number;
  root: string;
  generatedAt: number;
  summary: {
    error: number;
    warn: number;
    suppressed: number;
    baselined: number;
    totalModules: number;
    totalDependencies: number;
  };
  symbols: boolean;
  dirs: { parent: number[]; name: string[] };
  modules: {
    dir: number[];
    name: string[];
    /** 0 local, 1 package, 2 builtin */
    kind: number[];
    /** Bitmask of MOD_* flags */
    flags: number[];
    package: number[];
  };
  packages: string[];
  rules: string[];
  edges: {
    from: number[];
    to: number[];
    /** Bitmask of KIND_* flags */
    kinds: number[];
    /** Bitmask of EDGE_* flags */
    flags: number[];
    /** Source line of the import, or 0 when unknown */
    line: number[];
    /** Imported symbol indices into `symbolNames` (`[-1]` = `*`, `[]` = side-effect); omitted unless `symbols` */
    names?: number[][];
  };
  violations: VizViolation[];
  /** Per module, `[name, flags, line]`; omitted unless `symbols` */
  exports?: [string, number, number][][];
  /** Deduplicated sorted symbol names referenced by `edges.names` */
  symbolNames?: string[];
  workspacePackages?: VizWorkspacePackage[];
  layers?: VizLayers;
  affected?: VizAffected;
  production?: boolean;
  warnings?: string[];
  staleBaseline?: string[];
}

export interface VizWorkspacePackage {
  name: string;
  dir: string;
}

export interface VizLayers {
  names: string[];
  allow: (number[] | null)[];
  defaultAllow: boolean;
  moduleLayer: number[];
}

export interface VizAffected {
  gitRef?: string;
  changed: number;
  affected: number;
}

export interface VizViolation {
  rule: number;
  level: "error" | "warn";
  kind: "dependency" | "module" | "cycle" | "reachability" | "export" | "file";
  from?: number;
  file?: string;
  to?: number;
  toName?: string;
  line?: number;
  col?: number;
  message: string;
  /** Modules of the cycle or reachability path, in order. */
  path?: number[];
  /** Directory ids of a folder cycle, in order. */
  dirs?: number[];
  /** True when `oxcruise --fix` can automatically fix this violation. */
  fixable?: boolean;
}

export const MODULE_KIND_NAMES = ["local", "package", "builtin"] as const;

/** `modules.flags` */
export const MOD_NOT_FOLLOWED = 1;
export const MOD_ORPHAN = 2;
export const MOD_PARSE_ERROR = 4;
export const MOD_ENTRY = 8;
export const MOD_DEV_ENTRY = 16;
export const MOD_CHANGED = 32;
export const MOD_AFFECTED = 64;

/** `edges.kinds` */
export const KIND_TYPE_ONLY = 1;
export const KIND_DYNAMIC = 2;
export const KIND_REQUIRE = 4;
export const KIND_EXPORT = 8;
export const KIND_IMPORT = 16;
export const KIND_ALIASED = 32;
export const KIND_URL = 64;
export const KIND_WORKER = 128;
export const KIND_JSDOC = 256;
export const KIND_CALL = 512;

/** `edges.flags` */
export const EDGE_CIRCULAR = 1;
export const EDGE_TYPE_ONLY = 2;
export const EDGE_ERROR = 4;
export const EDGE_WARN = 8;

/** `exports` flags (`[name, flags, line]`) */
export const EXP_USED = 1;
export const EXP_TYPE = 2;
export const EXP_REEXPORT = 4;
export const EXP_STAR = 8;
export const EXP_NAMESPACE = 16;
export const EXP_JSDOC_PUBLIC = 32;
export const EXP_JSDOC_INTERNAL = 64;
export const EXP_JSDOC_IGNORE = 128;
