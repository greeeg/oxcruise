// Runs every active plugin rule over the graph in one pass.

import { GraphFacade } from "./graph.ts";
import type { PluginRegistry } from "./load.ts";
import type {
  Dependency,
  Graph,
  Loc,
  Module,
  OptionPropertySchema,
  OptionsSchema,
  PluginFix,
  Report,
  RuleContext,
  RuleVisitors,
} from "./types.ts";

export interface RuleSpec {
  id: number;
  name: string;
  level: "error" | "warn";
  options: unknown;
}

interface Violation {
  id: number;
  module?: number;
  /** With `module`: the position of the export in `module.exports`. */
  export?: number;
  edge?: number;
  file?: string;
  pathTarget?: string;
  message: string;
  detail?: string;
  loc?: Loc;
  hops?: { module: number; edge?: number }[];
  fix?: PluginFix;
}

function typeOf(value: unknown): string {
  return Array.isArray(value) ? "array" : value === null ? "null" : typeof value;
}

function validateValue(
  rule: string,
  path: string,
  value: unknown,
  def: OptionPropertySchema,
): void {
  if (def.type !== undefined && typeOf(value) !== def.type) {
    throw new Error(
      `invalid options for \`${rule}\`: option \`${path}\` must be of type ${def.type}, got ${typeOf(value)}`,
    );
  }
  if (def.enum !== undefined && !def.enum.includes(value as string | number | boolean)) {
    throw new Error(
      `invalid options for \`${rule}\`: option \`${path}\` must be one of ${def.enum.map((v) => JSON.stringify(v)).join(", ")}`,
    );
  }
  if (def.items !== undefined && Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      validateValue(rule, `${path}[${i}]`, value[i], def.items);
    }
  }
  if (def.properties !== undefined && value && typeof value === "object" && !Array.isArray(value)) {
    const obj = value as Record<string, unknown>;
    for (const req of def.required ?? []) {
      if (!(req in obj)) {
        throw new Error(`invalid options for \`${rule}\`: option \`${path}.${req}\` is required`);
      }
    }
    for (const [k, v] of Object.entries(obj)) {
      const propDef = def.properties[k];
      if (propDef) validateValue(rule, `${path}.${k}`, v, propDef);
    }
  }
}

/**
 * Options with the defaults from `meta.schema` filled in. With a schema, like for built-in rules,
 * an unknown key or a value of the wrong `type` is an error that names the rule.
 */
export function withDefaults(
  schema: OptionsSchema | undefined,
  options: unknown,
  rule = "plugin rule",
): Record<string, unknown> {
  const given =
    options && typeof options === "object" && !Array.isArray(options)
      ? (options as Record<string, unknown>)
      : {};
  if (schema) {
    for (const [key, value] of Object.entries(given)) {
      const def = schema[key];
      if (!def) {
        const known = Object.keys(schema);
        throw new Error(
          `invalid options for \`${rule}\`: unknown option \`${key}\`` +
            (known.length
              ? ` (known: ${known.map((k) => `\`${k}\``).join(", ")})`
              : " (it takes none)"),
        );
      }
      validateValue(rule, key, value, def);
    }
  }
  const out: Record<string, unknown> = {};
  for (const [key, def] of Object.entries(schema ?? {})) {
    if ("default" in def) out[key] = def.default;
  }
  return { ...out, ...given };
}

interface Active {
  spec: RuleSpec;
  visitors: RuleVisitors;
}

/**
 * Returns JSON: `{ violations, warnings }` (or `null` when both are empty).
 * One call per run, with the finished graph.
 */
export function runRules(
  buffer: Uint8Array,
  specsJson: string,
  registry: PluginRegistry,
  onGraph?: (graph: Graph) => void,
): string {
  const graph: Graph = new GraphFacade(buffer);
  onGraph?.(graph);
  const specs = JSON.parse(specsJson) as RuleSpec[];
  const violations: Violation[] = [];
  const warnings: string[] = [];

  const active: Active[] = specs.map((spec) => {
    const { rule } = registry.rule(spec.name);
    const context: RuleContext = {
      options: withDefaults(rule.meta?.schema, spec.options, spec.name),
      graph,
      cwd: graph.cwd,
      ruleName: spec.name,
      level: spec.level,
      warn(message: string) {
        warnings.push(`${spec.name}: ${message}`);
      },
      report(report: Report) {
        const r = report as {
          module?: Module;
          dependency?: Dependency;
          export?: unknown;
          file?: string;
          path?: unknown;
        };
        const hasPathTarget = typeof r.path === "string";
        const targetCount =
          Number(r.module !== undefined) +
          Number(r.dependency !== undefined) +
          Number(r.export !== undefined) +
          Number(r.file !== undefined) +
          Number(hasPathTarget);
        if (targetCount !== 1) {
          throw new Error(
            `rule \`${spec.name}\`: report() needs exactly one of \`module\`, \`dependency\`, \`export\`, \`file\` or \`path\``,
          );
        }
        if (typeof report.message !== "string" || report.message === "") {
          throw new Error(`rule \`${spec.name}\`: report() needs a message`);
        }
        const extra: Partial<Violation> = {};
        if (report.detail !== undefined) extra.detail = report.detail;
        if (report.loc !== undefined) extra.loc = report.loc;
        if (report.fix !== undefined) extra.fix = report.fix;
        if (Array.isArray(report.path) && report.path.length > 0) {
          extra.hops = report.path.map((hop) =>
            "module" in hop
              ? {
                  module: hop.module.index,
                  ...(hop.dependency !== undefined ? { edge: hop.dependency.index } : {}),
                }
              : { module: hop.index },
          );
        }

        const { message } = report;
        if ("dependency" in report && report.dependency !== undefined) {
          violations.push({ id: spec.id, edge: report.dependency.index, message, ...extra });
        } else if ("export" in report && report.export !== undefined) {
          const { module } = report.export;
          const index = module.exports.indexOf(report.export);
          if (index < 0) {
            throw new Error(`rule \`${spec.name}\`: report() got an export of another graph`);
          }
          violations.push({
            id: spec.id,
            module: module.index,
            export: index,
            message,
            ...extra,
          });
        } else if ("file" in report && report.file !== undefined) {
          violations.push({ id: spec.id, file: report.file, message, ...extra });
        } else if (hasPathTarget) {
          violations.push({ id: spec.id, pathTarget: r.path as string, message, ...extra });
        } else {
          violations.push({
            id: spec.id,
            module: (report as { module: Module }).module.index,
            message,
            ...extra,
          });
        }
      },
    };
    return { spec, visitors: guard(spec.name, () => rule.create(context)) };
  });

  const each = <K extends keyof RuleVisitors>(hook: K) =>
    active.filter((a) => typeof a.visitors[hook] === "function");

  // one `try` per rule rather than per call; a rule's own visits keep their order
  for (const a of each("module")) {
    guard(a.spec.name, () => {
      for (const m of graph.modules) a.visitors.module!(m);
    });
  }
  for (const a of each("dependency")) {
    guard(a.spec.name, () => {
      for (const d of graph.dependencies) a.visitors.dependency!(d);
    });
  }
  for (const a of each("export")) {
    guard(a.spec.name, () => {
      for (const m of graph.modules) {
        for (const exp of m.exports) a.visitors.export!(exp);
      }
    });
  }
  for (const a of each("package")) {
    guard(a.spec.name, () => {
      for (const pkg of graph.workspacePackages) a.visitors.package!(pkg);
    });
  }
  for (const a of each("graph")) guard(a.spec.name, () => a.visitors.graph!(graph));

  if (violations.length === 0 && warnings.length === 0) return "null";
  return JSON.stringify({ violations, warnings });
}

function guard<T>(rule: string, fn: () => T): T {
  try {
    return fn();
  } catch (e) {
    throw new Error(
      `plugin rule \`${rule}\` threw: ${e instanceof Error ? e.message : String(e)}`,
      { cause: e },
    );
  }
}
