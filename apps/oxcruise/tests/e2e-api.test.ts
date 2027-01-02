import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { cruise, OxcruiseError } from "../src-js/cruise.ts";
import { defineRule } from "../src-js/package/define.ts";
import { layeredPreset } from "../src-js/presets.ts";
import { fixtures, initGitRepo, project, runCli } from "./helpers.ts";

const pluginProject = join(fixtures, "plugin-project");

describe("cruise() programmatic API", () => {
  test("answers architecture questions about a result", async () => {
    const g = await cruise({
      cwd: pluginProject,
      entries: ["src"],
    });
    expect(g.summary.totalModules).toBeGreaterThan(5);

    const page = g.module("src/ui/page.ts")!;
    expect(page.dependsOn("src/db/**")).toBe(true);
    expect(page.dependsOn("src/db/query.ts")).toBe(true);
    expect(page.dependsOn("src/ui/**")).toBe(false);
    expect(g.module("src/index.ts")!.dependsOn("src/db/**")).toBe(false);
    expect(g.module("src/index.ts")!.dependsOnTransitively("src/db/**")).toBe(false);
    expect(g.module("src/missing.ts")).toBeUndefined();

    expect(g.modulesMatching("src/db/*.ts").map((m) => m.path)).toEqual([
      "src/db/allowed.ts",
      "src/db/query.ts",
    ]);
    expect(g.module("src/db/query.ts")!.dependents.map((m) => m.path)).toEqual(["src/ui/page.ts"]);
  });

  test("module handles are built once and share the plugin graph", async () => {
    const g = await cruise({
      cwd: pluginProject,
      entries: ["src"],
    });
    expect(g.modules).toBe(g.modules);
    const page = g.module("src/ui/page.ts")!;
    expect(g.module("src/ui/page.ts")).toBe(page);
    expect(g.modules).toContain(page);
    expect(page.module).toBe(g.graph.module("src/ui/page.ts"));
    expect(g.modules.every((m) => m.kind !== "unresolved")).toBe(true);
  });

  test("transitive dependencies follow the graph", async () => {
    const dir = project({
      "src/ui.ts": "import './domain';\n",
      "src/domain.ts": "import './db';\n",
      "src/db.ts": "export {};\n",
    });
    const g = await cruise({ cwd: dir, entries: ["src"] });
    expect(g.module("src/ui.ts")!.dependsOn("src/db.ts")).toBe(false);
    expect(g.module("src/ui.ts")!.dependsOnTransitively("src/db.ts")).toBe(true);
  });

  test("a result with errors is still a result; a failing run throws", async () => {
    const dir = project({ "src/a.ts": "import './a';\n" });
    const g = await cruise({ cwd: dir, entries: ["src"] });
    expect(g.violations.map((v) => v.rule)).toContain("circular-dependencies");
    expect(g.module("src/a.ts")!.violations).toHaveLength(1);
    await expect(cruise({ cwd: dir, config: "nope.json" })).rejects.toThrow(/does not exist/);
  });

  test("plugins run through cruise() too", async () => {
    const g = await cruise({ cwd: pluginProject });
    expect(g.violations.map((v) => v.rule).sort()).toEqual([
      "acme/max-fan-out",
      "acme/no-direct-db",
    ]);
  });

  test("cruise() options: config false, in-memory config with preset, ignorePatterns, maxDepth, threads, and affected", async () => {
    const dir = project({
      "package.json": '{ "name": "opts-demo" }',
      // On-disk config turns circular-dependencies off; `config: false` ignores it.
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        rules: { "circular-dependencies": "off" },
      }),
      "src/ui/app.ts": 'import "../core/mid";\n',
      "src/core/mid.ts": 'import "./leaf";\nimport "../ui/app";\n',
      "src/core/leaf.ts": "export const leaf = 1;\n",
      "src/ignored.ts": 'import "./ignored";\n',
    });

    // `config: false` ignores `.oxcruiserc.json` so circular-dependencies fires.
    const noCfg = await cruise({
      cwd: dir,
      entries: ["src"],
      config: false,
      ignorePatterns: ["src/ignored.ts"],
      threads: 2,
    });
    expect(noCfg.violations.some((v) => v.rule === "circular-dependencies")).toBe(true);
    expect(noCfg.module("src/ignored.ts")).toBeUndefined();

    // `maxDepth: 1` stops after 1 hop from `src/ui/app.ts` (`src/core/leaf.ts` is excluded).
    const shallow = await cruise({
      cwd: dir,
      entries: ["src/ui/app.ts"],
      config: false,
      maxDepth: 1,
    });
    expect(shallow.module("src/core/mid.ts")).toBeDefined();
    expect(shallow.module("src/core/leaf.ts")).toBeUndefined();

    // In-memory `config` object with `extends: [layeredPreset(...)]`.
    const inMem = await cruise({
      cwd: dir,
      config: {
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        extends: [
          layeredPreset({
            layers: { ui: "src/ui/**", core: "src/core/**" },
            allow: { ui: ["core"], core: [] },
          }),
        ],
      },
    });
    expect(inMem.violations).toEqual([
      expect.objectContaining({
        rule: "layers",
        from: "src/core/mid.ts",
        to: "src/ui/app.ts",
      }),
    ]);

    // `affected` as explicit file list and as git ref.
    const affList = await cruise({
      cwd: dir,
      config: {
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: { "circular-dependencies": "error" },
      },
      affected: ["src/core/leaf.ts"],
    });
    expect(affList.violations.some((v) => v.rule === "circular-dependencies")).toBe(true);

    initGitRepo(dir);
    writeFileSync(join(dir, "src/core/leaf.ts"), "export const leaf = 2;\n");
    const affGit = await cruise({
      cwd: dir,
      config: {
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: { "circular-dependencies": "error" },
      },
      affected: "HEAD",
    });
    expect(affGit.violations.some((v) => v.rule === "circular-dependencies")).toBe(true);
  });

  test("CruiseResult and ModuleHandle query methods: cycles, shortestPath, affectedBy, orphans, unusedModules, entryPoints, metrics, format", async () => {
    const dir = project({
      "package.json": '{ "name": "query-demo", "main": "src/entry.ts" }',
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: {
          "circular-dependencies": "warn",
          "unused-modules": "warn",
          "orphan-modules": "warn",
          coupling: { level: "warn", maxFanOut: 10 },
        },
        settings: {
          devEntries: ["src/dev-script.ts"],
        },
      }),
      "src/entry.ts": 'import "./mid";\nexport const main = 1;\n',
      "src/mid.ts": 'import "./leaf";\nexport const mid = 1;\n',
      "src/leaf.ts": "export const leaf = 1;\n",
      "src/cyc-a.ts": 'import "./cyc-b";\n',
      "src/cyc-b.ts": 'import "./cyc-a";\n',
      "src/lonely.ts": "export const alone = 1;\n",
      "src/dev-script.ts": "export const dev = 1;\n",
    });

    const g = await cruise({ cwd: dir });

    // cycles()
    const cycles = g.cycles();
    expect(cycles).toHaveLength(1);
    expect(cycles[0]!.map((m) => m.path).sort()).toEqual(["src/cyc-a.ts", "src/cyc-b.ts"]);

    // shortestPath() on CruiseResult and ModuleHandle
    expect(g.shortestPath("src/entry.ts", "src/leaf.ts")?.map((m) => m.path)).toEqual([
      "src/entry.ts",
      "src/mid.ts",
      "src/leaf.ts",
    ]);
    expect(
      g
        .module("src/entry.ts")!
        .shortestPath("src/leaf.ts")
        ?.map((m) => m.path),
    ).toEqual(["src/entry.ts", "src/mid.ts", "src/leaf.ts"]);
    expect(g.shortestPath("src/leaf.ts", "src/entry.ts")).toBeUndefined();

    // affectedBy() and dependentsTransitively()
    expect(
      g
        .affectedBy("src/leaf.ts")
        .map((m) => m.path)
        .sort(),
    ).toEqual(["src/entry.ts", "src/leaf.ts", "src/mid.ts"]);
    expect(
      g
        .module("src/leaf.ts")!
        .dependentsTransitively()
        .map((m) => m.path)
        .sort(),
    ).toEqual(["src/entry.ts", "src/mid.ts"]);

    // orphans(), unusedModules(), entryPoints(), isEntry, isDevEntry
    expect(g.orphans().map((m) => m.path)).toContain("src/lonely.ts");
    expect(g.unusedModules().map((m) => m.path)).toContain("src/lonely.ts");
    expect(g.entryPoints().map((m) => m.path)).toContain("src/entry.ts");
    expect(g.module("src/entry.ts")!.isEntry).toBe(true);
    expect(g.module("src/dev-script.ts")!.isDevEntry).toBe(true);
    expect(g.module("src/leaf.ts")!.isEntry).toBe(false);

    // metrics
    expect(g.module("src/mid.ts")!.metrics).toMatchObject({ ca: 1, ce: 1, instability: 0.5 });

    // format()
    const formatted = await g.format((res) => `total=${res.summary.totalModules}`);
    expect(formatted).toBe(`total=${g.summary.totalModules}`);
  });

  test("cruise({ rules }) overrides rule levels and options on top of the config", async () => {
    const dir = project({
      "package.json": JSON.stringify({ name: "rules-api", main: "src/index.ts" }),
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: { "unused-exports": "error" },
      }),
      "src/index.ts": 'import { used } from "./lib";\nexport const main = used;\n',
      "src/lib.test.ts": 'import { testOnly } from "./lib";\nconsole.log(testOnly);\n',
      "src/lib.ts":
        "export const used = 1;\nexport const testOnly = 2;\nexport type UnusedType = string;\n",
    });

    const prodNoTypes = await cruise({
      cwd: dir,
      production: true,
      rules: { "unused-exports": { types: false } },
    });
    expect(prodNoTypes.violations.some((v) => v.message.includes("UnusedType"))).toBe(false);
    expect(prodNoTypes.violations.some((v) => v.message.includes("testOnly"))).toBe(true);

    const off = await cruise({
      cwd: dir,
      rules: { "unused-exports": "off" },
    });
    expect(off.violations).toEqual([]);

    await expect(
      cruise({
        cwd: dir,
        // @ts-expect-error testing runtime rejection of an unknown rule name
        rules: { "no-such-rule": {} },
      }),
    ).rejects.toThrow(/empty rule override for `no-such-rule`/);
  });

  test("cruise() forwards empty strings and hyphen-prefixed values and rejects null rule entries", async () => {
    const dir = project({ "src/index.ts": "export const x = 1;\n" });
    await expect(cruise({ cwd: dir, config: "" })).rejects.toThrow();
    await expect(cruise({ cwd: dir, baseline: "-bad.json" })).rejects.toThrow(/does not exist/);
    await expect(
      cruise({
        cwd: dir,
        // @ts-expect-error runtime guard for null rule override
        rules: { "unused-exports": null },
      }),
    ).rejects.toThrow(/invalid rule override/);
  });

  test("CruiseResult.module() excludes unresolved specifiers and exposes warnings", async () => {
    const dir = project({
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        forbid: [{ name: "never-matches", from: "src/nonexistent/**", to: "src/db/**" }],
      }),
      "src/index.ts": 'import "./missing";\n',
    });
    const res = await cruise({ cwd: dir, entries: "src" });
    expect(res.module("./missing")).toBeUndefined();
    expect(res.graph.module("./missing")?.kind).toBe("unresolved");
    expect(res.warnings.some((w) => w.includes("never-matches"))).toBe(true);
  });

  test("ModuleHandle exposes orphan, parseError, and ModuleHandle dependents", async () => {
    const dir = project({
      "src/a.ts": 'import "./b";\n',
      "src/b.ts": "export const b = 1;\n",
      "src/orphan.ts": "export const alone = 1;\n",
      "src/broken.ts": "export const = ;\n",
    });
    const res = await cruise({ cwd: dir, entries: "src" });
    expect(res.module("src/orphan.ts")?.orphan).toBe(true);
    expect(res.module("src/a.ts")?.orphan).toBe(false);
    expect(res.module("src/broken.ts")?.parseError).toBeTruthy();
    const deps = res.module("src/b.ts")!.dependents;
    expect(deps).toHaveLength(1);
    expect(deps[0]!.path).toBe("src/a.ts");
    expect(deps[0]!.dependsOn("src/b.ts")).toBe(true);
  });

  test("cruise() supports diff, workspace, and Export.tags in graph buffer", async () => {
    const dir = project({
      "package.json": '{ "name": "root", "private": true, "workspaces": ["packages/*"] }',
      "packages/a/package.json": '{ "name": "@acme/a", "main": "src/index.ts" }',
      "packages/a/src/index.ts":
        '/** @public @deprecated @keep-me */\nexport const api = 1;\nimport "./x";\n',
      "packages/a/src/x.ts": 'import "./y";\n',
      "packages/a/src/y.ts": 'import "./x";\n',
      "packages/b/package.json": '{ "name": "@acme/b", "main": "src/index.ts" }',
      "packages/b/src/index.ts": "export const clean = 1;\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["packages"],
        categories: { correctness: "error", suspicious: "off" },
        rules: {
          "unused-exports": { level: "warn", ignoreTagged: ["@public", "@keep-me"] },
        },
      }),
    });

    const scoped = await cruise({ cwd: dir, workspace: "@acme/b", symbols: true });
    expect(scoped.violations).toEqual([]);
    const apiExport = scoped
      .module("packages/a/src/index.ts")!
      .exports.find((e) => e.name === "api");
    expect(apiExport?.tags).toEqual(["public", "deprecated", "keep-me"]);

    initGitRepo(dir);

    const cleanDiff = await cruise({ cwd: dir, diff: true });
    expect(cleanDiff.violations).toEqual([]);

    writeFileSync(join(dir, "packages/b/src/c1.ts"), 'import "./c2";\n');
    writeFileSync(join(dir, "packages/b/src/c2.ts"), 'import "./c1";\n');
    writeFileSync(
      join(dir, "packages/b/src/index.ts"),
      'import "./c1";\nexport const clean = 1;\n',
    );

    const addedDiff = await cruise({ cwd: dir, diff: "HEAD" });
    expect(addedDiff.violations.some((v) => v.rule === "circular-dependencies")).toBe(true);
    expect(addedDiff.violations.every((v) => v.from.startsWith("packages/b/"))).toBe(true);
  });
});

describe("cruise() with symbols", () => {
  const symbolProject = () =>
    project({
      "package.json": '{ "name": "p", "main": "src/index.ts" }',
      "src/index.ts": 'export { api } from "./api";\nexport * as util from "./util";\n',
      "src/api.ts":
        'import { helper, Color } from "./repo/db";\nexport const api = helper() + Color.Red;\nexport const unusedApi = 1;\n',
      "src/util.ts": "export const u = 1;\n",
      "src/repo/db.ts":
        "export const helper = () => 1;\nexport const dead = 2;\nexport enum Color { Red, Green }\n",
      "src/repo/other.ts": 'import * as db from "./db";\nconsole.log(db.helper);\n',
      ".oxcruiserc.json": '{ "entries": ["src"], "rules": { "unused-exports": "off" } }',
    });

  test("exports, usage and importers", async () => {
    const g = await cruise({ cwd: symbolProject(), entries: ["src"], symbols: true });
    const db = g.module("src/repo/db.ts")!;
    expect(db.exports.map((x) => [x.name, x.used])).toEqual([
      ["Color", true],
      ["dead", false],
      ["helper", true],
    ]);
    expect(db.unusedExports().map((x) => x.name)).toEqual(["dead"]);
    expect(db.isUsed("helper")).toBe(true);
    expect(db.isUsed("dead")).toBe(false);
    expect(db.exports.find((x) => x.name === "Color")!.usedMembers).toEqual(["Red"]);
    expect(db.exports.find((x) => x.name === "helper")!.usedMembers).toBe("*");
    expect(db.isUsed("Color.Red")).toBe(true);
    expect(db.isUsed("Color.Green")).toBe(false);
    expect(db.isUsed("dead.x")).toBe(false);
    expect(db.importersOf("helper").map((m) => m.path)).toEqual([
      "src/api.ts",
      "src/repo/other.ts",
    ]);
    expect(db.importersOf("Color").map((m) => m.path)).toEqual(["src/api.ts"]);
    expect(g.whoImports("src/repo/db.ts", "dead")).toEqual([]);
    expect(g.whoImports("src/missing.ts", "x")).toEqual([]);
    expect(g.whoImports("src/api.ts", "api").map((m) => m.path)).toEqual(["src/index.ts"]);
    const dep = g.module("src/api.ts")!.dependencies.find((d) => d.specifier === "./repo/db")!;
    expect(dep.names).toEqual(["Color.Red", "helper"]);
    const ns = g.module("src/repo/other.ts")!.dependencies[0]!;
    expect(ns.names).toEqual(["helper"]);
    expect(g.module("src/index.ts")!.unusedExports()).toEqual([]);
  });

  test("production leaves tests out, as --production does", async () => {
    const dir = project({
      "package.json": '{ "name": "p", "main": "src/index.ts" }',
      "src/index.ts": 'import { used } from "./lib";\nconsole.log(used);\n',
      "src/lib.ts": "export const used = 1;\nexport const onlyTested = 2;\n",
      "src/lib.test.ts": 'import { onlyTested } from "./lib";\nconsole.log(onlyTested);\n',
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: { "unused-exports": "error" },
      }),
    });
    const unused = (g: Awaited<ReturnType<typeof cruise>>) =>
      g.violations.filter((v) => v.rule === "unused-exports").map((v) => v.message);
    expect(unused(await cruise({ cwd: dir }))).toEqual([]);
    expect(unused(await cruise({ cwd: dir, production: true })).join("\n")).toContain("onlyTested");
  });

  test("importersOf agrees with a hand-computed answer on the unused fixture", async () => {
    const g = await cruise({ cwd: join(fixtures, "unused"), entries: ["src"], symbols: true });
    const who = (path: string, name: string) =>
      g
        .module(path)!
        .importersOf(name)
        .map((m) => m.path);
    expect(who("src/util.ts", "helper")).toEqual(["src/api.ts"]);
    expect(who("src/util.ts", "testOnly")).toEqual(["src/util.test.ts"]);
    expect(who("src/util.ts", "Color")).toEqual(["src/api.ts"]);
    expect(who("src/util.ts", "dead")).toEqual([]);
    expect(who("src/api.ts", "api")).toEqual(["src/index.ts"]);
    expect(who("src/api.ts", "apiExtra")).toEqual(["src/index.ts"]);
    expect(who("src/api.ts", "renamed")).toEqual([]);
  });

  test("an export of a module hides what its `export *` would supply under that name", async () => {
    const dir = project({
      "package.json": '{ "name": "p" }',
      "src/a.ts": "export const x = 1;\nexport const y = 2;\n",
      "src/b.ts": 'export const x = "own";\nexport * from "./a";\n',
      "src/c.ts": 'import { x, y } from "./b";\nconsole.log(x, y);\n',
      ".oxcruiserc.json": '{ "entries": ["src"] }',
    });
    const g = await cruise({ cwd: dir, entries: ["src"], symbols: true });
    const who = (name: string) =>
      g
        .module("src/a.ts")!
        .importersOf(name)
        .map((m) => m.path);
    expect(who("x")).toEqual([]);
    expect(who("y")).toEqual(["src/b.ts", "src/c.ts"]);
    expect(g.module("src/a.ts")!.isUsed("x")).toBe(false);
    expect(g.module("src/a.ts")!.isUsed("y")).toBe(true);
  });

  test("without symbols the questions throw instead of answering nothing", async () => {
    const g = await cruise({ cwd: symbolProject(), entries: ["src"] });
    const db = g.module("src/repo/db.ts")!;
    expect(() => db.exports).toThrow(/symbols: true/);
    expect(() => db.unusedExports()).toThrow(/symbols: true/);
    expect(() => db.importersOf("helper")).toThrow(/symbols: true/);
    expect(() => g.whoImports("src/repo/db.ts", "helper")).toThrow(/symbols: true/);
  });

  test("the json result lists exports and names only when asked", async () => {
    const plain = await runCli(symbolProject(), ["-f", "json"]);
    expect(plain.stdout).not.toContain('"exports"');
    expect(plain.stdout).not.toContain('"names"');
    const o = await runCli(symbolProject(), ["-f", "json", "--symbols"]);
    const result = JSON.parse(o.stdout) as {
      modules: {
        path: string;
        exports?: { name: string; used: boolean }[];
        dependencies: { names?: unknown }[];
      }[];
    };
    const db = result.modules.find((m) => m.path === "src/repo/db.ts")!;
    expect(db.exports!.find((x) => x.name === "dead")!.used).toBe(false);
    const api = result.modules.find((m) => m.path === "src/api.ts")!;
    expect(api.dependencies[0]!.names).toEqual(["Color.Red", "helper"]);
  });

  test("parity fixes: cycles(includeDynamic: false), empty glob lists, OxcruiseError, defineRule fixKind", async () => {
    const dir = project({
      "src/a.ts": "import './b';\nexport const a = 1;\n",
      "src/b.ts": "export async function load() { return import('./a'); }\n",
      "src/c.ts": "import './d';\n",
      "src/d.ts": "import './c';\n",
    });
    const g = await cruise({ cwd: dir, entries: ["src"], config: false });

    // cycles({ includeDynamic: false }) excludes the a <-> b dynamic cycle, keeps c <-> d.
    expect(g.cycles()).toHaveLength(2);
    const noDyn = g.cycles({ includeDynamic: false });
    expect(noDyn).toHaveLength(1);
    expect(noDyn[0]!.map((m) => m.path).sort()).toEqual(["src/c.ts", "src/d.ts"]);

    // Empty glob list matches nothing (parity with Rust PathPatterns).
    expect(g.modulesMatching([])).toEqual([]);
    expect(g.affectedBy([])).toEqual([]);
    expect(g.module("src/a.ts")!.dependsOn([])).toBe(false);
    expect(g.module("src/a.ts")!.dependsOnTransitively([])).toBe(false);

    // Invalid rule override throws OxcruiseError.
    await expect(
      cruise({ cwd: dir, entries: ["src"], rules: { "orphan-modules": {} as never } }),
    ).rejects.toThrow(OxcruiseError);

    // defineRule accepts meta.fixKind.
    const rule = defineRule({
      meta: { docs: "test", fixKind: "dangerous" },
      create() {
        return {};
      },
    });
    expect(rule.meta?.fixKind).toBe("dangerous");
  });

  test("format() keeps annotations edge-specific and annotates every hop of a cycle", async () => {
    const dir = project({
      "src/a.ts": 'import "./b";\nexport function load() { return import("./b.ts"); }\n',
      "src/b.ts": 'import "./a";\nexport const b = 1;\n',
    });
    const g = await cruise({
      cwd: dir,
      entries: ["src"],
      config: {
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: { "circular-dependencies": "error" },
        forbid: [
          {
            name: "no-dynamic-b",
            level: "warn",
            from: "src/a.ts",
            to: { path: "src/b.ts", depKinds: ["dynamic-import"] },
          },
        ],
      },
    });

    const rendered = JSON.parse(await g.format((res) => JSON.stringify(res))) as {
      modules: {
        path: string;
        dependencies: {
          to: string;
          specifier: string;
          rules?: { name: string; level: string }[];
          cycle?: { module: string }[];
        }[];
      }[];
    };
    const modA = rendered.modules.find((m) => m.path === "src/a.ts")!;
    const staticDep = modA.dependencies.find((d) => d.specifier === "./b")!;
    const dynamicDep = modA.dependencies.find((d) => d.specifier === "./b.ts")!;
    // Only the dynamic edge gets `no-dynamic-b`; the static edge only gets `circular-dependencies`.
    expect(staticDep.rules?.map((r) => r.name)).toEqual(["circular-dependencies"]);
    expect(dynamicDep.rules?.map((r) => r.name)).toEqual(["no-dynamic-b"]);
    expect(staticDep.cycle?.map((h) => h.module)).toEqual(["src/a.ts", "src/b.ts"]);
    expect(dynamicDep.cycle).toBeUndefined();

    // The return hop b.ts -> a.ts also carries both the rule and its rotated cycle starting at b.ts.
    const modB = rendered.modules.find((m) => m.path === "src/b.ts")!;
    const returnDep = modB.dependencies.find((d) => d.to === "src/a.ts")!;
    expect(returnDep.rules?.map((r) => r.name)).toEqual(["circular-dependencies"]);
    expect(returnDep.cycle?.map((h) => h.module)).toEqual(["src/b.ts", "src/a.ts"]);

    // Without `coupling` enabled, `format()` omits `metrics` just like Rust JSON output.
    const parsedNoMetrics = JSON.parse(await g.format((res) => JSON.stringify(res))) as {
      modules: { metrics?: unknown }[];
    };
    expect(parsedNoMetrics.modules.every((m) => m.metrics === undefined)).toBe(true);

    // With `coupling` enabled, `format()` includes `metrics`.
    const gWithMetrics = await cruise({
      cwd: dir,
      entries: ["src"],
      config: {
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        rules: { coupling: { level: "warn", maxFanOut: 10 } },
      },
    });
    const parsedWithMetrics = JSON.parse(
      await gWithMetrics.format((res) => JSON.stringify(res)),
    ) as { modules: { metrics?: { ca: number; ce: number; instability: number } }[] };
    expect(parsedWithMetrics.modules.every((m) => m.metrics !== undefined)).toBe(true);
  });
});
