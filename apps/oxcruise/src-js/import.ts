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
