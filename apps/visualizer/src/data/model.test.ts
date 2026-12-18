import { describe, expect, it } from "vitest";
import { Model } from "./model";
import {
  DIFF_ADDED,
  DIFF_IMPACTED,
  DIFF_MODIFIED,
  DIFF_REMOVED,
  EDGE_TYPE_ONLY,
  EXP_USED,
  KIND_IMPORT,
  KIND_TYPE_ONLY,
} from "./types";
import type { VizData } from "./types";
import { smallData } from "../testing/fixture";
import { formatHash, parseHash, DEFAULT_STATE } from "../state/state";

describe("Model v4", () => {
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

  it("round-trips v4 hash state and supports legacy cycle=N hashes", () => {
    const legacy = parseHash("#view=graph&focus=src/a.ts&cycle=2");
    expect(legacy.vidx).toBe(2);
    const s = {
      ...DEFAULT_STATE,
      view: "insights" as const,
      diffFocus: false,
      vdiff: "added" as const,
      vidx: 3,
      group: "folder" as const,
      fixable: true,
    };
    const hash = formatHash(s);
    expect(parseHash(hash)).toMatchObject(s);
  });

  it("decodes sparse VizDiff into typed arrays and folder rollups", () => {
    const base = smallData();
    const data: VizData = {
      ...base,
      version: 4,
      diff: {
        baseRef: "HEAD~1",
        baseSha: "abc1234",
        headLabel: "main",
        addedModules: 1,
        removedModules: 1,
        modifiedModules: 1,
        impactedModules: 1,
        unchangedModules: 1,
        addedEdges: 1,
        removedEdges: 0,
        addedViolations: 0,
        resolvedViolations: 0,
        maxBlastDepth: 2,
        removedModStart: base.modules.name.length - 1,
        removedEdgeStart: base.edges.from.length,
        resolvedViolationStart: base.violations.length,
        addedModIds: [0],
        modifiedModIds: [1],
        impactedModIds: [2],
        impactedModDepths: [2],
        addedEdgeIds: [0],
      },
    };
    const m = new Model(data);
    expect(m.hasDiff).toBe(true);
    expect(m.modDiff(0)).toBe(DIFF_ADDED);
    expect(m.modDiff(1)).toBe(DIFF_MODIFIED);
    expect(m.modDiff(2)).toBe(DIFF_IMPACTED);
    expect(m.modDepth(2)).toBe(2);
    expect(m.modDiff(base.modules.name.length - 1)).toBe(DIFF_REMOVED);
    expect(m.dirDiffStatus(3)).toBe(DIFF_MODIFIED);
  });
});
