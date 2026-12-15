import { describe, expect, it } from "vitest";
import { Model } from "./model";
import { EDGE_TYPE_ONLY, EXP_USED, KIND_IMPORT, KIND_TYPE_ONLY } from "./types";
import type { VizData } from "./types";
import { smallData } from "../testing/fixture";
import { formatHash, parseHash, DEFAULT_STATE } from "../state/state";

describe("Model v3", () => {
  it("computes coupling metrics, multi-edge lookup, and nearestDirOfPath", () => {
    const base = smallData();
    const data: VizData = {
      ...base,
      symbols: true,
      symbolNames: ["alpha", "beta"],
      edges: {
        from: [0, 0, 1],
        to: [1, 1, 2],
        kinds: [KIND_IMPORT, KIND_TYPE_ONLY, KIND_IMPORT],
        flags: [0, EDGE_TYPE_ONLY, 0],
        line: [3, 4, 8],
        names: [[0], [1], [-1]],
      },
      exports: [[], [["alpha", EXP_USED, 1]], []],
    };
    const m = new Model(data);
    // Multi-edge lookup finds both runtime & type-only edge
    expect(m.findEdges(0, 1)).toEqual([0, 1]);
    // Coupling counts distinct modules (not duplicate edges)
    expect(m.moduleMetrics(0, true)).toEqual({ ca: 0, ce: 1, instability: 1 });
    expect(m.moduleMetrics(1, true)).toEqual({ ca: 1, ce: 1, instability: 0.5 });
    // Export importers
    expect(m.importersOfExport(1, "alpha")).toEqual([{ from: 0, edge: 0, viaStar: false }]);
    expect(m.importersOfExport(2, "anything")).toEqual([{ from: 1, edge: 2, viaStar: true }]);
    // Nearest directory fallback for file-kind violations
    expect(m.nearestDirOfPath("src/ui/package.json")).toBe(4);
    expect(m.nearestDirOfPath("unknown/nested/file.json")).toBe(0);
  });

  it("round-trips v3 hash state and supports legacy cycle=N hashes", () => {
    const legacy = parseHash("#view=graph&focus=src/a.ts&cycle=2");
    expect(legacy.vidx).toBe(2);
    const s = {
      ...DEFAULT_STATE,
      view: "insights" as const,
      color: "layer" as const,
      onlyAffected: true,
      vidx: 3,
      group: "folder" as const,
      fixable: true,
    };
    const hash = formatHash(s);
    expect(parseHash(hash)).toMatchObject(s);
  });
});
