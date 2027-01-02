import { describe, expect, it } from "vitest";
import { isNodeBelow, tsImportHint } from "../src-js/import.ts";

describe("Node version helpers", () => {
  it("compares major, minor, and patch versions", () => {
    expect(isNodeBelow(22, 22, 2, "20.19.0")).toBe(true);
    expect(isNodeBelow(22, 22, 2, "22.21.9")).toBe(true);
    expect(isNodeBelow(22, 22, 2, "22.22.1")).toBe(true);
    expect(isNodeBelow(22, 22, 2, "22.22.2")).toBe(false);
    expect(isNodeBelow(22, 22, 2, "22.23.0")).toBe(false);
    expect(isNodeBelow(22, 22, 2, "24.0.0")).toBe(false);
  });

  it("includes an actionable hint only for TypeScript files on Node < 22.22.2", () => {
    const cfgHint = tsImportHint("oxcruise.config.ts", "config", "20.19.0");
    expect(cfgHint).toContain("Node v20.19.0");
    expect(cfgHint).toContain("Node >= 22.22.2");
    expect(cfgHint).toContain(".oxcruiserc.json");

    const pluginHint = tsImportHint("plugin.mts", "plugin", "22.22.1");
    expect(pluginHint).toContain("Node v22.22.1");
    expect(pluginHint).toContain("TypeScript plugins require Node >= 22.22.2");

    expect(tsImportHint("oxcruise.config.ts", "config", "22.22.2")).toBe("");
    expect(tsImportHint("oxcruise.config.mjs", "config", "20.19.0")).toBe("");
  });
});
