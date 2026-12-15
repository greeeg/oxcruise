import { describe, expect, it } from "vitest";
import { Model } from "../data/model";
import { EDGE_TYPE_ONLY, KIND_IMPORT, KIND_TYPE_ONLY, MOD_ENTRY } from "../data/types";
import type { VizData } from "../data/types";
import { smallData } from "../testing/fixture";
import {
  adviseCycleCut,
  allCycles,
  blastRadius,
  couplingHotspots,
  layerMatrix,
  shortestPath,
  workspacePackageMatrix,
} from "./analysis";
import { layoutChain } from "./neighbourhood";

describe("graph analysis engine", () => {
  const model = new Model(smallData());

  it("finds shortest dependency paths and respects type-only toggle", () => {
    // lib/d.ts (3) -type-> src/ui/c.ts (2) -> src/a.ts (0) -> src/b.ts (1)
    const p = shortestPath(model, 3, 1, { types: true });
    expect(p?.modules).toEqual([3, 2, 0, 1]);
    expect(p?.edges.length).toBe(3);

    // Excluding type-only breaks 3 -> 2
    expect(shortestPath(model, 3, 1, { types: false })).toBeNull();
    expect(shortestPath(model, 0, 0)?.modules).toEqual([0]);
  });

  it("computes reverse-BFS blast radius", () => {
    // a(0) <- c(2) <- b(1) and c(2) <- d(3)
    const br = blastRadius(model, [0], { types: true });
    expect(br.direct).toBe(1); // c
    expect(br.total).toBe(3); // c, b, d
    expect(br.maxDepth).toBe(2);
    expect(br.byDepth).toEqual([1, 2]);
  });

  it("detects Tarjan SCC cycles deterministically", () => {
    const sccs = allCycles(model, { types: true });
    expect(sccs).toHaveLength(1);
    expect(sccs[0].modules).toEqual([0, 1, 2]);
    expect(sccs[0].internalEdges).toBe(3);
    expect(sccs[0].folders).toBe(2);
  });

  it("advises the easiest cycle cut (prefers type-only and fewer symbols)", () => {
    const data: VizData = {
      ...smallData(),
      symbols: true,
      symbolNames: ["Foo", "bar", "baz"],
      edges: {
        from: [0, 1, 2],
        to: [1, 2, 0],
        kinds: [KIND_IMPORT, KIND_TYPE_ONLY, KIND_IMPORT],
        flags: [1, 1 | EDGE_TYPE_ONLY, 1],
        line: [1, 2, 3],
        names: [[0, 1, 2], [0], [-1]],
      },
    };
    const m = new Model(data);
    const cuts = adviseCycleCut(m, [0, 1, 2]);
    expect(cuts[0].from).toBe(1);
    expect(cuts[0].to).toBe(2);
    expect(cuts[0].typeOnly).toBe(true);
    expect(cuts[0].reason).toContain("type-only");
  });

  it("computes coupling hotspots", () => {
    const data: VizData = {
      ...smallData(),
      modules: {
        ...smallData().modules,
        flags: [MOD_ENTRY, 0, 0, 2, 0],
      },
    };
    const m = new Model(data);
    const hs = couplingHotspots(m);
    expect(hs.coreHubs[0]).toBe(2); // c.ts has Ca=2 (b and d)
    expect(hs.entries).toEqual([0]);
    expect(hs.orphans).toEqual([3]);
  });

  it("computes layer matrix and workspace package matrix", () => {
    const data: VizData = {
      ...smallData(),
      layers: {
        names: ["app", "ui"],
        allow: [[1], []],
        defaultAllow: false,
        moduleLayer: [0, 0, 1, -1, -1],
      },
      workspacePackages: [
        { name: "@repo/src", dir: "src" },
        { name: "@repo/lib", dir: "lib" },
      ],
    };
    const m = new Model(data);
    const lm = layerMatrix(m);
    expect(lm).not.toBeNull();
    expect(lm!.cells[0][1].allowed).toBe(true);
    expect(lm!.cells[0][1].count).toBe(1); // b -> c
    expect(lm!.cells[1][0].allowed).toBe(false);
    expect(lm!.cells[1][0].count).toBe(1); // c -> a (forbidden!)

    const wm = workspacePackageMatrix(m);
    expect(wm).not.toBeNull();
    expect(wm!.packages.map((p) => p.name)).toEqual(["@repo/src", "@repo/lib"]);
    expect(wm!.edges[1][0]).toBe(1); // lib/d.ts -> src/ui/c.ts
  });

  it("lays out non-cyclic horizontal chains without a closing loop", () => {
    const nb = layoutChain(model, [3, 2, 0]);
    expect(nb.columns.map((c) => c.col)).toEqual([0, 1, 2]);
    expect(nb.edges).toHaveLength(2);
    expect(nb.edges.every((e) => !e.back)).toBe(true);
  });
});
