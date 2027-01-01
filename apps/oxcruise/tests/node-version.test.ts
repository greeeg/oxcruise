import { describe, expect, it } from "vitest";
import { isNodeBelow, tsImportHint } from "../src-js/import.ts";

describe("Node version helpers", () => {
  it("compares major and minor versions", () => {
    expect(isNodeBelow(22, 18, "20.19.0")).toBe(true);
    expect(isNodeBelow(22, 18, "22.17.1")).toBe(true);
    expect(isNodeBelow(22, 18, "22.18.0")).toBe(false);
    expect(isNodeBelow(22, 18, "24.0.0")).toBe(false);
  });

  it("includes an actionable hint only for TypeScript files on Node < 22.18", () => {
    const cfgHint = tsImportHint("oxcruise.config.ts", "config", "20.19.0");
    expect(cfgHint).toContain("Node v20.19.0");
    expect(cfgHint).toContain("Node >= 22.18");
    expect(cfgHint).toContain(".oxcruiserc.json");

    const pluginHint = tsImportHint("plugin.mts", "plugin", "22.10.0");
    expect(pluginHint).toContain("Node v22.10.0");
    expect(pluginHint).toContain("TypeScript plugins require Node >= 22.18");

    expect(tsImportHint("oxcruise.config.ts", "config", "22.18.0")).toBe("");
    expect(tsImportHint("oxcruise.config.mjs", "config", "20.19.0")).toBe("");
  });
});
