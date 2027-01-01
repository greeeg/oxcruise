// Evaluates a JS/TS config inside this Node process and hands it to Rust as JSON.

import { importModule, tsImportHint } from "./import.ts";

type ConfigObj = Record<string, unknown>;

function toArr(v: unknown): unknown[] {
  if (v == null) return [];
  return Array.isArray(v) ? v : [v];
}

function pickArr(base: unknown[], child: unknown[]): unknown[] {
  return child.length ? child : base;
}

function concatUniq(base: unknown[], child: unknown[]): unknown[] {
  const out = [...base];
  for (const x of child) {
    const s = JSON.stringify(x);
    if (!out.some((y) => JSON.stringify(y) === s)) out.push(x);
  }
  return out;
}

function omitUndefined(obj: ConfigObj | undefined): ConfigObj {
  if (!obj) return {};
  const out: ConfigObj = {};
  for (const [k, v] of Object.entries(obj)) {
    if (v !== undefined) out[k] = v;
  }
  return out;
}

function layerConfig(base: ConfigObj, child: ConfigObj): ConfigObj {
  const out: ConfigObj = { ...omitUndefined(base), ...omitUndefined(child) };
  if (base.entries !== undefined || child.entries !== undefined) {
    out.entries = pickArr(toArr(base.entries), toArr(child.entries));
  }
  if (base.ignorePatterns !== undefined || child.ignorePatterns !== undefined) {
    out.ignorePatterns = pickArr(toArr(base.ignorePatterns), toArr(child.ignorePatterns));
  }
  if (base.doNotFollow !== undefined || child.doNotFollow !== undefined) {
    out.doNotFollow = pickArr(toArr(base.doNotFollow), toArr(child.doNotFollow));
  }
  if (base.categories !== undefined || child.categories !== undefined) {
    out.categories = {
      ...omitUndefined(base.categories as ConfigObj | undefined),
      ...omitUndefined(child.categories as ConfigObj | undefined),
    };
  }
  if (base.settings !== undefined || child.settings !== undefined) {
    out.settings = {
      ...omitUndefined(base.settings as ConfigObj | undefined),
      ...omitUndefined(child.settings as ConfigObj | undefined),
    };
  }
  if (base.rules !== undefined || child.rules !== undefined) {
    out.rules = {
      ...omitUndefined(base.rules as ConfigObj | undefined),
      ...omitUndefined(child.rules as ConfigObj | undefined),
    };
  }
  if (base.forbid !== undefined || child.forbid !== undefined) {
    const forbid = [...((base.forbid as Array<{ name?: string }> | undefined) ?? [])];
    for (const c of (child.forbid as Array<{ name?: string }> | undefined) ?? []) {
      const i = c.name !== undefined ? forbid.findIndex((r) => r.name === c.name) : -1;
      if (i >= 0) forbid[i] = c;
      else forbid.push(c);
    }
    out.forbid = forbid;
  }
  if (base.overrides !== undefined || child.overrides !== undefined) {
    out.overrides = concatUniq(toArr(base.overrides), toArr(child.overrides));
  }
  if (base.resolve !== undefined || child.resolve !== undefined) {
    const br = omitUndefined(base.resolve as ConfigObj | undefined);
    const cr = omitUndefined(child.resolve as ConfigObj | undefined);
    out.resolve = {
      ...br,
      ...cr,
      conditions: pickArr(toArr(br.conditions), toArr(cr.conditions)),
      alias: {
        ...omitUndefined(br.alias as ConfigObj | undefined),
        ...omitUndefined(cr.alias as ConfigObj | undefined),
      },
    };
  }
  if (base.calls !== undefined || child.calls !== undefined) {
    out.calls = concatUniq(toArr(base.calls), toArr(child.calls));
  }
  if (base.jsPlugins !== undefined || child.jsPlugins !== undefined) {
    out.jsPlugins = concatUniq(toArr(base.jsPlugins), toArr(child.jsPlugins));
  }
  if (child.symbols !== undefined) out.symbols = child.symbols;
  else if (base.symbols !== undefined) out.symbols = base.symbols;
  return out;
}

/** Flatten inline config objects in `extends` while preserving string specifiers for Rust. */
export function flattenConfigExtends(config: unknown): unknown {
  if (!config || typeof config !== "object" || Array.isArray(config)) return config ?? {};
  const obj = config as ConfigObj;
  const rawExt = obj.extends;
  if (!rawExt) return obj;
  const list = Array.isArray(rawExt) ? rawExt : [rawExt];
  const hasObjects = list.some((e) => e && typeof e === "object");
  if (!hasObjects) return obj;

  const strExtends: string[] = [];
  let acc: ConfigObj = {};
  for (const item of list) {
    if (typeof item === "string") {
      strExtends.push(item);
    } else if (item && typeof item === "object") {
      const flat = flattenConfigExtends(item) as ConfigObj;
      for (const s of toArr(flat.extends)) {
        if (typeof s === "string") strExtends.push(s);
      }
      const { extends: _, ...rest } = flat;
      acc = layerConfig(acc, rest);
    }
  }
  const { extends: _, ...own } = obj;
  const merged = layerConfig(acc, own);
  if (strExtends.length) merged.extends = strExtends;
  else delete merged.extends;
  return merged;
}

export async function loadJsConfig(path: string): Promise<string> {
  let mod: { default?: unknown };
  try {
    mod = (await importModule(path)) as { default?: unknown };
  } catch (e) {
    const hint = tsImportHint(path, "config");
    throw new Error(
      `cannot evaluate ${path}: ${e instanceof Error ? e.message : String(e)}${hint}`,
      { cause: e },
    );
  }
  let config: unknown = mod.default ?? mod;
  if (typeof config === "function") config = (config as () => unknown)();
  config = await config;
  // CJS interop: `module.exports = {...}` imported as `{ default: {...} }`
  if (
    config &&
    typeof config === "object" &&
    "default" in config &&
    Object.keys(config).length === 1
  ) {
    config = (config as { default: unknown }).default;
  }
  return JSON.stringify(flattenConfigExtends(config ?? {}));
}
