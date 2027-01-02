// Dynamic import() helper that suppresses Node's MODULE_TYPELESS_PACKAGE_JSON warning
// when loading .ts configs or plugins in projects without `"type": "module"` in package.json.

import { pathToFileURL } from "node:url";

let active = 0;
let originalEmitWarning: typeof process.emitWarning | undefined;

function isTypelessPackageJsonWarning(args: readonly unknown[]): boolean {
  const first = args[0];
  if (typeof first === "object" && first !== null && "code" in first) {
    if ((first as { code?: unknown }).code === "MODULE_TYPELESS_PACKAGE_JSON") return true;
  }
  const second = args[1];
  if (typeof second === "object" && second !== null && "code" in second) {
    return (second as { code?: unknown }).code === "MODULE_TYPELESS_PACKAGE_JSON";
  }
  return args[2] === "MODULE_TYPELESS_PACKAGE_JSON";
}

const MIN_TS_NODE = [22, 22, 2] as const;

export function isNodeBelow(
  minMajor: number,
  minMinor: number,
  minPatch: number,
  version: string = process.versions.node,
): boolean {
  const [major = 0, minor = 0, patch = 0] = version.split(".").map(Number);
  return (
    major < minMajor ||
    (major === minMajor && (minor < minMinor || (minor === minMinor && patch < minPatch)))
  );
}

export function tsImportHint(
  filePath: string,
  kind: "config" | "plugin",
  version: string = process.versions.node,
): string {
  if (
    !/\.[cm]?ts$/.test(filePath) ||
    !isNodeBelow(MIN_TS_NODE[0], MIN_TS_NODE[1], MIN_TS_NODE[2], version)
  ) {
    return "";
  }
  if (kind === "config") {
    return ` (detected Node v${version}; TypeScript configs require Node >= 22.22.2 — upgrade Node, use .oxcruiserc.json via \`npx oxcruise --init -c .oxcruiserc.json\`, or set NODE_OPTIONS=--experimental-strip-types on Node 22.6+)`;
  }
  return ` (detected Node v${version}; TypeScript plugins require Node >= 22.22.2 — upgrade Node, compile the plugin to .js/.mjs, or set NODE_OPTIONS=--experimental-strip-types on Node 22.6+)`;
}

export async function importModule(filePath: string): Promise<unknown> {
  if (active === 0) {
    const orig = process.emitWarning;
    originalEmitWarning = orig;
    process.emitWarning = ((...args: unknown[]) => {
      if (isTypelessPackageJsonWarning(args)) return;
      return (orig as (...a: unknown[]) => void).apply(process, args);
    }) as typeof process.emitWarning;
  }
  active += 1;
  try {
    return await import(pathToFileURL(filePath).href);
  } finally {
    active -= 1;
    if (active === 0 && originalEmitWarning) {
      process.emitWarning = originalEmitWarning;
      originalEmitWarning = undefined;
    }
  }
}
