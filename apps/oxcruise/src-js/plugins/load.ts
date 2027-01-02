// Resolving, importing and validating plugin modules.

import { createRequire } from "node:module";
import { isAbsolute, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { importModule, tsImportHint } from "../import.ts";
import { BUILTIN_EXPORT_TAGS } from "./graph.ts";
import type { PluginDefinition } from "./types.ts";

export interface LoadedPlugin {
  /** Name its rules are registered under: the alias, else `meta.name`. */
  name: string;
  def: PluginDefinition;
  /** Absolute path (or package entry) it was loaded from. */
  source: string;
}

export class PluginRegistry {
  readonly plugins = new Map<string, LoadedPlugin>();

  /** `acme/max-fan-out` -> rule. */
  rule(fullName: string) {
    for (const p of this.plugins.values()) {
      const prefix = `${p.name}/`;
      if (fullName.startsWith(prefix)) {
        const rule = p.def.rules?.[fullName.slice(prefix.length)];
        if (rule) return { plugin: p, rule };
      }
    }
    throw new Error(`no loaded plugin provides the rule \`${fullName}\``);
  }

  reporter(fullName: string) {
    for (const p of this.plugins.values()) {
      const prefix = `${p.name}/`;
      if (fullName.startsWith(prefix)) {
        const fn = p.def.reporters?.[fullName.slice(prefix.length)];
        if (fn) return fn;
      }
    }
    throw new Error(`no loaded plugin provides the reporter \`${fullName}\``);
  }
}

/** Candidate package names for a bare specifier: `acme` -> `oxcruise-plugin-acme`, then `acme`. */
export function packageCandidates(specifier: string): string[] {
  if (specifier.startsWith("@")) {
    const [scope, name, ...rest] = specifier.split("/");
    if (name && !name.startsWith("oxcruise-plugin")) {
      return [[scope, `oxcruise-plugin-${name}`, ...rest].join("/"), specifier];
    }
    return [specifier];
  }
  return specifier.startsWith("oxcruise-plugin-")
    ? [specifier]
    : [`oxcruise-plugin-${specifier}`, specifier];
}

export function resolveSpecifier(specifier: string, cwd: string): string {
  if (specifier.startsWith(".") || isAbsolute(specifier)) return resolve(cwd, specifier);
  const baseUrl = pathToFileURL(resolve(cwd, "noop.js")).href;
  const require = createRequire(baseUrl);
  const tried: string[] = [];
  for (const candidate of packageCandidates(specifier)) {
    try {
      return fileURLToPath(import.meta.resolve(candidate, baseUrl));
    } catch {
      // fall back to CJS resolution (handles CJS-only exports and NODE_PATH)
    }
    try {
      return require.resolve(candidate);
    } catch {
      tried.push(candidate);
    }
  }
  throw new Error(`cannot find plugin \`${specifier}\` from ${cwd} (tried ${tried.join(", ")})`);
}

const NAME = /^[a-z0-9][a-z0-9._-]*$/;
const JSDOC_TAG = /^@?[a-zA-Z][a-zA-Z0-9_-]*$/;
const BUILTIN_JSDOC_TAGS: ReadonlySet<string> = new Set(BUILTIN_EXPORT_TAGS);

/** Throws with a message naming the plugin and exactly what is wrong. */
export function validatePlugin(value: unknown, source: string): PluginDefinition {
  const where = `plugin ${source}`;
  if (typeof value !== "object" || value === null) {
    throw new Error(`${where}: the default export must be an object created with definePlugin()`);
  }
  const p = value as Record<string, unknown>;
  const meta = p.meta as Record<string, unknown> | undefined;
  if (typeof meta?.name !== "string" || !NAME.test(meta.name)) {
    throw new Error(`${where}: \`meta.name\` must be a lowercase string like "acme"`);
  }
  for (const key of Object.keys(p)) {
    if (
      !["meta", "rules", "reporters", "entries", "devEntries", "needs", "jsdocTags"].includes(key)
    ) {
      throw new Error(
        `${where}: unknown property \`${key}\` (expected meta, rules, reporters, entries, devEntries, needs, jsdocTags)`,
      );
    }
  }
  const isGlobList = (v: unknown) =>
    typeof v === "string" || (Array.isArray(v) && v.every((e) => typeof e === "string"));
  if (p.entries !== undefined && !isGlobList(p.entries)) {
    throw new Error(`${where}: \`entries\` must be a glob string or an array of glob strings`);
  }
  if (p.devEntries !== undefined && !isGlobList(p.devEntries)) {
    throw new Error(`${where}: \`devEntries\` must be a glob string or an array of glob strings`);
  }
  if (p.needs !== undefined && !(Array.isArray(p.needs) && p.needs.every((n) => n === "symbols"))) {
    throw new Error(`${where}: \`needs\` must be an array of "symbols"`);
  }
  if (p.jsdocTags !== undefined) {
    if (
      !Array.isArray(p.jsdocTags) ||
      !p.jsdocTags.every((t) => typeof t === "string" && JSDOC_TAG.test(t))
    ) {
      throw new Error(`${where}: \`jsdocTags\` must be an array of valid JSDoc tag names`);
    }
  }
  if (
    p.rules !== undefined &&
    (typeof p.rules !== "object" || p.rules === null || Array.isArray(p.rules))
  ) {
    throw new Error(`${where}: \`rules\` must be an object mapping rule names to rule definitions`);
  }
  for (const [name, rule] of Object.entries((p.rules ?? {}) as Record<string, unknown>)) {
    if (!NAME.test(name)) throw new Error(`${where}: invalid rule name \`${name}\``);
    if (typeof (rule as { create?: unknown } | null)?.create !== "function") {
      throw new Error(`${where}: rule \`${name}\` must have a \`create(context)\` function`);
    }
    const ruleMeta = (
      rule as { meta?: { fixable?: unknown; fixKind?: unknown; schema?: Record<string, unknown> } }
    ).meta;
    if (
      ruleMeta?.fixKind !== undefined &&
      ruleMeta.fixKind !== "safe" &&
      ruleMeta.fixKind !== "dangerous"
    ) {
      throw new Error(
        `${where}: rule \`${name}\` has invalid \`meta.fixKind\` (expected "safe" or "dangerous")`,
      );
    }
    const schema = ruleMeta?.schema;
    if (schema && "level" in schema) {
      throw new Error(
        `${where}: rule \`${name}\` declares the option \`level\` in \`meta.schema\`; \`level\` is the level of the rule`,
      );
    }
  }
  if (
    p.reporters !== undefined &&
    (typeof p.reporters !== "object" || p.reporters === null || Array.isArray(p.reporters))
  ) {
    throw new Error(
      `${where}: \`reporters\` must be an object mapping reporter names to reporter functions`,
    );
  }
  for (const [name, fn] of Object.entries((p.reporters ?? {}) as Record<string, unknown>)) {
    if (!NAME.test(name)) throw new Error(`${where}: invalid reporter name \`${name}\``);
    if (typeof fn !== "function")
      throw new Error(`${where}: reporter \`${name}\` must be a function`);
  }
  return value as PluginDefinition;
}

export interface LoadRequest {
  specifier: string;
  alias?: string | null;
  cwd: string;
}

/** What Rust gets back: the fully qualified names it may configure. */
export interface LoadedMetadata {
  name: string;
  rules: string[];
  reporters: string[];
  /** Globs of modules the plugin declares as entry points. */
  entries: string[];
  /** Globs of modules the plugin declares as dev entry points. */
  devEntries: string[];
  /** The plugin reads exports and used names (`needs: ["symbols"]`). */
  symbols: boolean;
  /** Custom JSDoc tag names (without leading `@`) requested by the plugin (`jsdocTags`). */
  jsdocTags: string[];
  /** Per-rule fix kind (`"safe"` or `"dangerous"`), populated from `meta.fixable` / `meta.fixKind`. */
  ruleFixKinds: Record<string, "safe" | "dangerous">;
  /** Per-rule docs string from `meta.docs`. */
  ruleDocs: Record<string, string>;
}

export async function loadPlugin(
  request: LoadRequest,
  registry: PluginRegistry,
): Promise<LoadedMetadata> {
  const source = resolveSpecifier(request.specifier, request.cwd);
  let mod: { default?: unknown };
  try {
    mod = (await importModule(source)) as { default?: unknown };
  } catch (e) {
    const hint = tsImportHint(source, "plugin");
    throw new Error(
      `failed to import ${source}: ${e instanceof Error ? e.message : String(e)}${hint}`,
      { cause: e },
    );
  }
  const def = validatePlugin(mod.default, source);
  if (request.alias != null && !NAME.test(request.alias)) {
    throw new Error(
      `invalid plugin alias \`${request.alias}\` in \`jsPlugins\`: must match ${NAME}`,
    );
  }
  const name = request.alias ?? def.meta.name;
  const existing = registry.plugins.get(name);
  if (existing && existing.source !== source) {
    throw new Error(
      `two plugins are named \`${name}\` (${existing.source} and ${source}); give one an alias in \`jsPlugins\``,
    );
  }
  registry.plugins.set(name, { name, def, source });
  const toList = (v: string | readonly string[] | undefined): string[] =>
    v === undefined ? [] : typeof v === "string" ? [v] : [...v];
  const jsdocTags = [
    ...new Set(
      (def.jsdocTags ?? [])
        .map((t) => t.replace(/^@+/, ""))
        .filter((t) => t.length > 0 && !BUILTIN_JSDOC_TAGS.has(t)),
    ),
  ].sort();
  const ruleFixKinds: Record<string, "safe" | "dangerous"> = {};
  const ruleDocs: Record<string, string> = {};
  for (const [ruleName, rule] of Object.entries(def.rules ?? {})) {
    if (rule.meta?.fixKind) ruleFixKinds[ruleName] = rule.meta.fixKind;
    else if (rule.meta?.fixable) ruleFixKinds[ruleName] = "safe";
    if (typeof rule.meta?.docs === "string" && rule.meta.docs.length > 0) {
      ruleDocs[ruleName] = rule.meta.docs;
    }
  }
  return {
    name,
    rules: Object.keys(def.rules ?? {}),
    reporters: Object.keys(def.reporters ?? {}),
    entries: toList(def.entries),
    devEntries: toList(def.devEntries),
    symbols: (def.needs ?? []).includes("symbols"),
    jsdocTags,
    ruleFixKinds,
    ruleDocs,
  };
}
