import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { describe, expect, test } from "vitest";
import { cruise, OxcruiseError, visualize } from "../src-js/cruise.ts";
import { defineConfig } from "../src-js/package/define.ts";
import { deepModulesPreset, monorepoStrictPreset } from "../src-js/presets.ts";
import { fixtures, project, root, runCli } from "./helpers.ts";

const pluginProject = join(fixtures, "plugin-project");
const defineUrl = join(root, "src-js/package/define.ts");

describe("plugin rules through the CLI", () => {
  test("module, dependency and options-driven rules report with locations", async () => {
    const out = await runCli(pluginProject, []);
    expect(out.code).toBe(1);
    expect(out.stderr).toBe("");
    expect(out.stdout).toMatchSnapshot();
  });

  test("rule options come from the config; defaults from meta.schema fill the rest", async () => {
    // max defaults to 15 when no options are given: nothing exceeds it
    const dir = project({
      "src/index.ts": 'import "./a"; import "./b";\n',
      "src/a.ts": "export {};\n",
      "src/b.ts": "export {};\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: [join(fixtures, "plugins/acme.ts")],
        rules: { "acme/max-fan-out": "warn" },
      }),
    });
    expect((await runCli(dir, [])).code).toBe(0);
    const strict = project({
      "src/index.ts": 'import "./a"; import "./b";\n',
      "src/a.ts": "export {};\n",
      "src/b.ts": "export {};\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: [join(fixtures, "plugins/acme.ts")],
        rules: { "acme/max-fan-out": { level: "error", max: 1 } },
      }),
    });
    const o = await runCli(strict, []);
    expect(o.code).toBe(1);
    expect(o.stdout).toContain("fan-out 2 is greater than 1");
  });

  test("a graph-level rule sees the cycles", async () => {
    const dir = project({
      "src/a.ts": 'import "./b";\n',
      "src/b.ts": 'import "./a";\n',
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: [join(fixtures, "plugins/acme.ts")],
        rules: { "acme/cycle-budget": { level: "error", max: 0 } },
      }),
    });
    const o = await runCli(dir, []);
    expect(o.code).toBe(1);
    expect(o.stdout).toContain("1 cycle(s) exceed the budget of 0");
  });

  test("inline suppression comments apply to plugin rules, edge-level and file-level", async () => {
    // the fixture already suppresses one edge; assert it did not leak into the report
    const o = await runCli(pluginProject, ["-f", "json"]);
    const result = JSON.parse(o.stdout);
    const direct = result.violations.filter(
      (v: { rule: string }) => v.rule === "acme/no-direct-db",
    );
    expect(direct).toHaveLength(1);
    expect(direct[0].message).toContain("src/db/query.ts");
    expect(result.summary.suppressed).toBe(1);

    const file = project({
      "src/index.ts": "// oxcruise-ignore-file acme/max-fan-out\nimport './a'; import './b';\n",
      "src/a.ts": "export {};\n",
      "src/b.ts": "export {};\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: [join(fixtures, "plugins/acme.ts")],
        rules: { "acme/max-fan-out": { level: "error", max: 1 } },
      }),
    });
    expect((await runCli(file, [])).code).toBe(0);
  });

  test('only plugins that declare `needs: ["symbols"]` get symbols', async () => {
    const rule = (name: string, needs: string) =>
      `export default { meta: { name: "${name}" }, ${needs} rules: { r: { create(ctx) { return { graph(g) { ctx.report({ module: g.modules[0], message: "symbols=" + g.symbols }); } }; } } } };\n`;
    const files = (needs: string) => ({
      "src/a.ts": "export const a = 1;\n",
      "plugin.mjs": rule("p", needs),
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./plugin.mjs"],
        rules: { "p/r": "warn" },
      }),
    });
    const without = await runCli(project(files("")), ["-f", "github"]);
    expect(without.stdout).toContain("symbols=false");
    const withNeeds = await runCli(project(files('needs: ["symbols"],')), ["-f", "github"]);
    expect(withNeeds.stdout).toContain("symbols=true");
  });

  test("a plugin rule can report an export, and sees its own level", async () => {
    const dir = project({
      "src/a.ts": "export const a = 1;\nexport const b = 2;\n",
      "plugin.mjs":
        'export default { meta: { name: "p" }, needs: ["symbols"], rules: { r: { create(ctx) { return { module(m) { for (const x of m.exports) if (x.name === "b") ctx.report({ export: x, message: "no b (" + ctx.level + ")" }); } }; } } } };\n',
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./plugin.mjs"],
        rules: { "p/r": "warn" },
      }),
    });
    const o = await runCli(dir, ["-f", "json"]);
    const v = JSON.parse(o.stdout).violations;
    expect(v).toHaveLength(1);
    expect(v[0]).toMatchObject({
      rule: "p/r",
      kind: "export",
      from: "src/a.ts",
      line: 2,
      message: "no b (warn)",
    });
  });

  test("a plugin that throws fails the run instead of passing silently", async () => {
    const dir = project({
      "src/a.ts": "export {};\n",
      "plugin.mjs":
        'export default { meta: { name: "boom" }, rules: { explode: { create() { return { module() { throw new Error("kaboom"); } }; } } } };\n',
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: ["./plugin.mjs"],
        rules: { "boom/explode": "error" },
      }),
    });
    const o = await runCli(dir, []);
    expect(o.code).toBe(2);
    expect(o.stderr).toContain("plugin rule `boom/explode` threw: kaboom");
  });

  test("configuring a rule the plugin does not have is a clear error", async () => {
    const dir = project({
      "src/a.ts": "export {};\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: [join(fixtures, "plugins/acme.ts")],
        rules: { "acme/nope": "error" },
      }),
    });
    const o = await runCli(dir, []);
    expect(o.code).toBe(2);
    expect(o.stderr).toMatch(/unknown rule `acme\/nope`/);
  });

  test("an alias in jsPlugins renames the rules", async () => {
    const dir = project({
      "src/index.ts": "import './a'; import './b';\n",
      "src/a.ts": "export {};\n",
      "src/b.ts": "export {};\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: [{ name: "team", specifier: join(fixtures, "plugins/acme.ts") }],
        rules: { "team/max-fan-out": { level: "error", max: 1 } },
      }),
    });
    const o = await runCli(dir, []);
    expect(o.code).toBe(1);
    expect(o.stdout).toContain("team/max-fan-out");
  });
});

describe("plugin reporters", () => {
  test("-f plugin/reporter renders through the plugin", async () => {
    const o = await runCli(pluginProject, ["-f", "acme/json-lines"]);
    expect(o.code).toBe(1);
    const lines = o.stdout
      .trim()
      .split("\n")
      .map((l) => JSON.parse(l));
    expect(lines.map((l) => l.rule).sort()).toEqual(["acme/max-fan-out", "acme/no-direct-db"]);
    expect(lines.find((l) => l.rule === "acme/no-direct-db")).toMatchObject({
      level: "error",
      file: "src/ui/page.ts",
      line: 3,
    });
  });

  test("an unknown reporter says which plugin should provide it", async () => {
    const o = await runCli(pluginProject, ["-f", "acme/nope"]);
    expect(o.code).toBe(2);
    expect(o.stderr).toMatch(/no loaded plugin provides the reporter `acme\/nope`/);
  });
});

describe("configs evaluated by the host Node", () => {
  test("a TypeScript config using defineConfig", async () => {
    const dir = project({
      "package.json": '{ "main": "src/a.ts" }',
      "src/a.ts": "import './b';\n",
      "src/b.ts": "import './a';\n",
      "oxcruise.config.ts": `import { defineConfig } from ${JSON.stringify(defineUrl)};\n\nexport default defineConfig({\n  entries: ["src"],\n  rules: { "circular-dependencies": "warn" },\n});\n`,
    });
    const o = await runCli(dir, []);
    expect(o.stderr).toBe("");
    expect(o.code).toBe(0);
    expect(o.stdout).toContain("warn[circular-dependencies]");
  });

  test("a function config and an async one", async () => {
    const dir = project({
      "src/a.ts": "import './a';\n",
      "oxcruise.config.ts":
        'export default async () => ({ entries: ["src"], rules: { "circular-dependencies": "error" } });\n',
    });
    expect((await runCli(dir, [])).code).toBe(1);
  });

  test("a config that throws names the file", async () => {
    const dir = project({
      "oxcruise.config.ts": "throw new Error('bad config');\n",
      "src/a.ts": "",
    });
    const o = await runCli(dir, []);
    expect(o.code).toBe(2);
    expect(o.stderr).toMatch(/cannot evaluate .*oxcruise\.config\.ts: bad config/);
  });

  test("a dependency-cruiser config is only read by `migrate`", async () => {
    const dir = project({
      "package.json": '{ "main": "src/a.ts" }',
      "src/a.ts": "export {};\n",
      ".dependency-cruiser.cjs":
        "module.exports = { forbidden: [{ name: 'no-lib', severity: 'error', from: { path: '^src' }, to: { path: '^lib' } }] };\n",
    });
    // a check never looks at it ...
    const check = await runCli(dir, ["src"]);
    expect(check.code).toBe(0);
    expect(check.stderr).toBe("");
    // ... and refuses it when asked for explicitly
    const explicit = await runCli(dir, ["src", "-c", ".dependency-cruiser.cjs"]);
    expect(explicit.code).toBe(2);
    expect(explicit.stderr).toContain("unknown field");
    // `--migrate` evaluates the CJS file in the host Node and writes the new shape
    const migrate = await runCli(dir, ["--migrate"]);
    expect(migrate.stderr).toBe("");
    expect(migrate.code).toBe(0);
    const written = readFileSync(join(dir, "oxcruise.config.ts"), "utf8");
    expect(written).toContain('"name": "no-lib"');
    expect(written).toContain('"from": "src**"');
    expect(written).toContain('"to": "lib**"');
  });
});

describe("cruise() programmatic API", () => {
  test("answers architecture questions about a result", async () => {
    const g = await cruise({
      cwd: join(fixtures, "plugin-project"),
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
      cwd: join(fixtures, "plugin-project"),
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
    // members: `Color.Red` is read, `Color.Green` is not, and `helper` is used whole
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
    // through a re-export
    expect(g.whoImports("src/api.ts", "api").map((m) => m.path)).toEqual(["src/index.ts"]);
    // the dependency lists the names it uses
    const dep = g.module("src/api.ts")!.dependencies.find((d) => d.specifier === "./repo/db")!;
    expect(dep.names).toEqual(["Color.Red", "helper"]);
    const ns = g.module("src/repo/other.ts")!.dependencies[0]!;
    expect(ns.names).toEqual(["helper"]);
    // the package entry point keeps its exports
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

  test("plugin entries are entry points for the unused rules and for `used`", async () => {
    const files = {
      "package.json": '{ "name": "p" }',
      "plugin.mjs": 'export default { meta: { name: "acme" }, entries: ["src/stories/**"] };\n',
      "src/index.ts": 'import "./live";\n',
      "src/live.ts": "export const live = 1;\n",
      "src/stories/a.stories.ts":
        'import { shared } from "../shared";\nexport const story = shared;\n',
      "src/shared.ts": "export const shared = 1;\nexport const extra = 2;\n",
      "src/dead.ts": "export const dead = 1;\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: ["./plugin.mjs"],
        rules: { "unused-modules": "error", "unused-exports": "warn" },
      }),
    };
    const o = await runCli(project(files), ["-f", "github"]);
    expect(o.stdout).toContain("src/dead.ts,title=unused-modules");
    expect(o.stdout).not.toContain("src/stories/a.stories.ts");
    expect(o.stdout).not.toContain("file=src/shared.ts,title=unused-modules");
    // the story's export is public; the shared module's unused export is not
    expect(o.stdout).toContain("unused export `extra`");
    expect(o.stdout).not.toContain("unused export `story`");

    // plugins also see which exports are used
    const g = await cruise({ cwd: project(files), entries: ["src"] });
    expect(g.module("src/stories/a.stories.ts")!.exports.map((x) => x.used)).toEqual([true]);
    expect(
      g
        .module("src/shared.ts")!
        .unusedExports()
        .map((x) => x.name),
    ).toEqual(["extra"]);
  });

  test("importersOf agrees with a hand-computed answer on the unused fixture", async () => {
    const g = await cruise({ cwd: join(fixtures, "unused"), entries: ["src"], symbols: true });
    const who = (path: string, name: string) =>
      g
        .module(path)!
        .importersOf(name)
        .map((m) => m.path);
    // `helper` is read by api.ts, which also exports it as `renamed`, which nobody imports
    expect(who("src/util.ts", "helper")).toEqual(["src/api.ts"]);
    expect(who("src/util.ts", "testOnly")).toEqual(["src/util.test.ts"]);
    // `Color.Red` is a use of `Color`
    expect(who("src/util.ts", "Color")).toEqual(["src/api.ts"]);
    expect(who("src/util.ts", "dead")).toEqual([]);
    // index.ts re-exports both, and nothing imports index.ts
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
    // b's own `x` is what c reads, so c does not import a's
    expect(who("x")).toEqual([]);
    expect(who("y")).toEqual(["src/b.ts", "src/c.ts"]);
    // ... which is also what the rule says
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
});

describe("misc", () => {
  test("the host never loads the plugin runtime for runs without plugins", async () => {
    const dir = project({
      "src/a.ts": "export {};\n",
      ".oxcruiserc.json": '{ "entries": ["src"] }',
    });
    expect((await runCli(dir, [])).code).toBe(0);
  });

  test("paths in output are relative to the cwd", async () => {
    const o = await runCli(pluginProject, ["-f", "text"]);
    expect(o.stdout).not.toContain(dirname(pluginProject));
  });

  test("plugin devEntries keep modules, exports and deps alive in normal runs and skip them in --production", async () => {
    const dir = project({
      "package.json": JSON.stringify({
        name: "dev-entries-e2e",
        dependencies: { "story-pkg": "1.0.0", "prod-pkg": "1.0.0" },
      }),
      "node_modules/story-pkg/package.json": '{"name":"story-pkg","main":"index.js"}',
      "node_modules/story-pkg/index.js": "export const s = 1;\n",
      "node_modules/prod-pkg/package.json": '{"name":"prod-pkg","main":"index.js"}',
      "node_modules/prod-pkg/index.js": "export const p = 1;\n",
      "plugin.mjs": `export default { meta: { name: "stories" }, devEntries: ["src/stories/**"] };\n`,
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: ["./plugin.mjs"],
        categories: { correctness: "off", suspicious: "off" },
        rules: {
          "unused-modules": "error",
          "unused-exports": "error",
          "unused-packages": "error",
        },
      }),
      "src/index.ts": `import { p } from "prod-pkg";\nimport { prodHelper } from "./lib";\nexport const main = p + prodHelper;\n`,
      "src/lib.ts": `export const prodHelper = 1;\nexport const storyHelper = 2;\n`,
      "src/shared.ts": `export const helper = 1;\n`,
      "src/stories/demo.ts": `import { helper } from "../shared";\nimport { storyHelper } from "../lib";\nimport { s } from "story-pkg";\nexport const story = helper + storyHelper + s;\n`,
    });

    const normal = await runCli(dir, ["-f", "json"]);
    expect(normal.code).toBe(0);
    expect(JSON.parse(normal.stdout).violations).toEqual([]);

    const prod = await runCli(dir, ["-f", "json", "--production"]);
    expect(prod.code).toBe(1);
    const prodViolations = JSON.parse(prod.stdout).violations as {
      rule: string;
      from: string;
      message: string;
    }[];
    expect(
      prodViolations.some((v) => v.rule === "unused-modules" && v.from === "src/shared.ts"),
    ).toBe(true);
    expect(
      prodViolations.some(
        (v) =>
          v.rule === "unused-exports" &&
          v.from === "src/lib.ts" &&
          v.message.includes("storyHelper"),
      ),
    ).toBe(true);
    // Unreachable module's exports are skipped by unused-exports (unused-modules reports the file).
    expect(
      prodViolations.some((v) => v.rule === "unused-exports" && v.from === "src/shared.ts"),
    ).toBe(false);
    expect(
      prodViolations.some((v) => v.rule === "unused-packages" && v.message.includes("story-pkg")),
    ).toBe(true);
    expect(prodViolations.some((v) => v.from === "src/stories/demo.ts")).toBe(false);

    const apiProd = await cruise({ cwd: dir, production: true });
    expect(apiProd.violations).toEqual(prodViolations);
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

  test("baselines work with JS plugin rules (module, edge, export) and cruise({ baseline })", async () => {
    const dir = project({
      "src/a.ts": 'import { b } from "./b";\nexport const a = b;\nexport const badExport = 1;\n',
      "src/b.ts": "export const b = 2;\n",
      "plugin.mjs": `export default {
        meta: { name: "p" },
        needs: ["symbols"],
        rules: {
          "no-bad": {
            create(ctx) {
              return {
                module(m) {
                  if (m.path === "src/a.ts") {
                    ctx.report({ module: m, message: "bad module" });
                    for (const x of m.exports) {
                      if (x.name === "badExport") ctx.report({ export: x, message: "bad export" });
                    }
                  }
                },
                dependency(d) {
                  if (d.from.path === "src/a.ts" && d.to.path === "src/b.ts") {
                    ctx.report({ dependency: d, message: "bad edge" });
                  }
                },
              };
            },
          },
        },
      };\n`,
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./plugin.mjs"],
        rules: { "p/no-bad": "error" },
      }),
    });

    const wb = await runCli(dir, ["--write-baseline", "oxcruise-baseline.json"]);
    expect(wb.code).toBe(0);
    const written = JSON.parse(readFileSync(join(dir, "oxcruise-baseline.json"), "utf8")) as {
      version: number;
      violations: string[];
    };
    expect(written).toEqual({
      version: 1,
      violations: [
        "p/no-bad:src/a.ts",
        "p/no-bad:src/a.ts->src/b.ts",
        "p/no-bad:src/a.ts:badExport",
      ],
    });

    const checked = await runCli(dir, [
      "--baseline",
      "oxcruise-baseline.json",
      "--fail-on-stale-baseline",
    ]);
    expect(checked.code).toBe(0);

    // Programmatic cruise({ baseline }) filters baselined violations and updates summary
    const raw = await cruise({ cwd: dir });
    expect(raw.violations).toHaveLength(3);
    expect(raw.summary.error).toBe(3);

    const filtered = await cruise({ cwd: dir, baseline: "oxcruise-baseline.json" });
    expect(filtered.violations).toEqual([]);
    expect(filtered.summary.error).toBe(0);
    expect(filtered.summary.baselined).toBe(3);
    expect(filtered.staleBaseline).toEqual([]);
  });

  test("invalid plugin entries/devEntries globs exit 2 with a clear error", async () => {
    const dir = project({
      "package.json": '{ "name": "p" }',
      "plugin.mjs": 'export default { meta: { name: "acme" }, entries: ["src/[z-a]"] };\n',
      "src/index.ts": "export const x = 1;\n",
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        jsPlugins: ["./plugin.mjs"],
      }),
    });
    const r = await runCli(dir, []);
    expect(r.code).toBe(2);
    expect(r.stderr).toContain("invalid `entries` glob");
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

  test("as const configs and CruiseOptions accept readonly arrays", () => {
    const cfg = defineConfig({
      entries: ["src"] as const,
      ignorePatterns: ["dist/**"] as const,
      forbid: [
        {
          name: "no-ui-db",
          from: ["src/ui/**"] as const,
          to: { path: ["src/db/**"] as const, kind: ["local"] as const },
        },
      ] as const,
    } as const);
    expect(cfg.entries).toEqual(["src"]);
  });

  test("loading a .ts config without type: module emits no MODULE_TYPELESS_PACKAGE_JSON warning", async () => {
    const dir = project({
      "package.json": '{ "name": "typeless-ts-config" }',
      "oxcruise.config.ts": 'export default { entries: ["src"] };\n',
      "src/index.ts": "export const x = 1;\n",
    });
    const r = await runCli(dir, []);
    expect(r.code).toBe(0);
    expect(r.stderr).not.toContain("MODULE_TYPELESS_PACKAGE_JSON");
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

  test("visualize() writes a single-file HTML report with custom outFile, in-memory config, and symbols", async () => {
    const dir = project({
      "package.json": '{ "name": "viz-test", "main": "src/index.ts" }',
      "src/index.ts": 'import { greet } from "./util";\nconsole.log(greet);\n',
      "src/util.ts": "export const greet = 'hi';\nexport const dead = 1;\n",
    });
    const res = await visualize({
      cwd: dir,
      entries: ["src"],
      outFile: "custom-report.html",
      symbols: true,
      config: {
        entries: ["src"],
        rules: { "unused-exports": "warn" },
      },
    });
    expect(res.outFile).toBe(join(dir, "custom-report.html"));
    expect(existsSync(res.outFile)).toBe(true);
    const html = readFileSync(res.outFile, "utf8");
    const match = html.match(/globalThis\.OXCRUISE_DATA = JSON\.parse\('([^']+)'\);<\/script>/);
    expect(match).not.toBeNull();
    const unescaped = match![1]!
      .replace(/\\u003c/g, "<")
      .replace(/\\'/g, "'")
      .replace(/\\\\/g, "\\");
    const data = JSON.parse(unescaped) as { version: number; symbols: boolean };
    expect(data.version).toBe(4);
    expect(data.symbols).toBe(true);

    // Passing an existing directory writes <dir>/index.html and returns that file path.
    const existingDir = join(dir, "existing-out");
    mkdirSync(existingDir, { recursive: true });
    const dirRes = await visualize({ cwd: dir, entries: ["src"], outFile: "existing-out" });
    expect(dirRes.outFile).toBe(join(existingDir, "index.html"));
    expect(existsSync(dirRes.outFile)).toBe(true);
  });

  test("visualize({ diff }) embeds git diff and blast-radius data", async () => {
    const dir = project({
      "package.json": '{ "name": "viz-diff", "version": "1.0.0" }',
      "src/app.ts": 'import "./leaf";\n',
      "src/leaf.ts": "export const x = 1;\n",
    });
    const gitEnv = {
      ...process.env,
      GIT_AUTHOR_NAME: "test",
      GIT_AUTHOR_EMAIL: "test@example.com",
      GIT_COMMITTER_NAME: "test",
      GIT_COMMITTER_EMAIL: "test@example.com",
    };
    execFileSync("git", ["init", "-q"], { cwd: dir, env: gitEnv });
    execFileSync("git", ["add", "."], { cwd: dir, env: gitEnv });
    execFileSync("git", ["commit", "-q", "-m", "init"], { cwd: dir, env: gitEnv });

    writeFileSync(join(dir, "src/leaf.ts"), "export const x = 2;\n");
    writeFileSync(join(dir, "src/added.ts"), "export const y = 3;\n");

    const res = await visualize({
      cwd: dir,
      entries: ["src"],
      outFile: "pr-diff.html",
      diff: "HEAD",
    });
    const html = readFileSync(res.outFile, "utf8");
    const match = html.match(/globalThis\.OXCRUISE_DATA = JSON\.parse\('([^']+)'\);<\/script>/);
    expect(match).not.toBeNull();
    const unescaped = match![1]!
      .replace(/\\u003c/g, "<")
      .replace(/\\'/g, "'")
      .replace(/\\\\/g, "\\");
    const data = JSON.parse(unescaped) as {
      version: number;
      diff?: { addedModules: number; modifiedModules: number; impactedModules: number };
    };
    expect(data.version).toBe(4);
    expect(data.diff?.addedModules).toBe(1);
    expect(data.diff?.modifiedModules).toBe(1);
    expect(data.diff?.impactedModules).toBe(1);
  });

  test("visualize() rejects invalid options with OxcruiseError", async () => {
    const dir = project({ "src/a.ts": "export const a = 1;\n" });
    await expect(
      visualize({ cwd: dir, entries: ["src"], rules: { "no-such-rule": "error" } as never }),
    ).rejects.toBeInstanceOf(OxcruiseError);
  });

  test("cruise() supports diff, workspace, and Export.tags in graph buffer v7", async () => {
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

    // `workspace` scopes violations while preserving symbols and Export.tags.
    const scoped = await cruise({ cwd: dir, workspace: "@acme/b", symbols: true });
    expect(scoped.violations).toEqual([]);
    const apiExport = scoped
      .module("packages/a/src/index.ts")!
      .exports.find((e) => e.name === "api");
    expect(apiExport?.tags).toEqual(["public", "deprecated", "keep-me"]);

    // `diff` reports only newly introduced violations against git HEAD.
    const gitEnv = {
      ...process.env,
      GIT_AUTHOR_NAME: "test",
      GIT_AUTHOR_EMAIL: "test@example.com",
      GIT_COMMITTER_NAME: "test",
      GIT_COMMITTER_EMAIL: "test@example.com",
    };
    execFileSync("git", ["init", "-q"], { cwd: dir, env: gitEnv });
    execFileSync("git", ["add", "."], { cwd: dir, env: gitEnv });
    execFileSync("git", ["commit", "-q", "-m", "init"], { cwd: dir, env: gitEnv });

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

  test("plugin empty fixes are rejected, --workspace scopes fix targets, and cruise({ diff }) keeps Head graph", async () => {
    const dir = project({
      "package.json": '{ "name": "root", "private": true, "workspaces": ["packages/*"] }',
      "packages/a/package.json": '{ "name": "@acme/a", "main": "src/index.ts" }',
      "packages/a/src/index.ts": "export const oldName = 1;\n",
      "packages/b/package.json": '{ "name": "@acme/b", "main": "src/index.ts" }',
      "packages/b/src/index.ts": "export const untouched = 1;\n",
      "empty-fix-plugin.mjs": `export default {
        meta: { name: "emptyfix" },
        rules: {
          bad: {
            create(ctx) {
              return {
                module(m) {
                  if (m.path === "packages/a/src/index.ts") {
                    ctx.report({ module: m, message: "empty fix", fix: {} });
                  }
                },
              };
            },
          },
        },
      };`,
      "cross-ws-plugin.mjs": `export default {
        meta: { name: "crossws" },
        rules: {
          editb: {
            create(ctx) {
              return {
                module(m) {
                  if (m.path === "packages/a/src/index.ts") {
                    ctx.report({
                      module: m,
                      message: "targets b",
                      fix: { file: "packages/b/src/index.ts", edits: [{ start: 0, end: 6, text: "" }] },
                    });
                  }
                },
              };
            },
          },
        },
      };`,
      "sym-diff-plugin.mjs": `export default {
        meta: { name: "symdiff" },
        needs: ["symbols"],
        rules: {
          check: {
            create(ctx) {
              return {
                module(m) {
                  for (const exp of m.exports) {
                    if (exp.name === "newName") {
                      ctx.report({ export: exp, message: "new export" });
                    }
                  }
                },
              };
            },
          },
        },
      };`,
    });

    // 1. Empty non-deletion fix is rejected with exit code 2.
    writeFileSync(
      join(dir, ".oxcruiserc.json"),
      JSON.stringify({
        entries: ["packages"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./empty-fix-plugin.mjs"],
        rules: { "emptyfix/bad": "error" },
      }),
    );
    const emptyRes = await runCli(dir, ["--fix-dry-run", "-f", "json"]);
    expect(emptyRes.code).toBe(2);
    expect(emptyRes.stderr).toContain("deleteFile");

    // 2. `--workspace @acme/a --fix` does not edit `packages/b/src/index.ts` and retains the violation on A.
    writeFileSync(
      join(dir, ".oxcruiserc.json"),
      JSON.stringify({
        entries: ["packages"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./cross-ws-plugin.mjs"],
        rules: { "crossws/editb": "error" },
      }),
    );
    const crossRes = await runCli(dir, ["--workspace", "@acme/a", "--fix", "-f", "json"]);
    expect(crossRes.code).toBe(1);
    expect(readFileSync(join(dir, "packages/b/src/index.ts"), "utf8")).toBe(
      "export const untouched = 1;\n",
    );
    const crossJson = JSON.parse(crossRes.stdout) as { violations: { from: string }[] };
    expect(crossJson.violations).toHaveLength(1);
    expect(crossJson.violations[0]!.from).toBe("packages/a/src/index.ts");

    // 3. `cruise({ diff: "HEAD" })` preserves Head's encoded graph when module/edge counts match Base.
    writeFileSync(
      join(dir, ".oxcruiserc.json"),
      JSON.stringify({
        entries: ["packages"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./sym-diff-plugin.mjs"],
        rules: { "symdiff/check": "error" },
      }),
    );
    const gitEnv = {
      ...process.env,
      GIT_AUTHOR_NAME: "test",
      GIT_AUTHOR_EMAIL: "test@example.com",
      GIT_COMMITTER_NAME: "test",
      GIT_COMMITTER_EMAIL: "test@example.com",
    };
    execFileSync("git", ["init", "-q"], { cwd: dir, env: gitEnv });
    execFileSync("git", ["add", "."], { cwd: dir, env: gitEnv });
    execFileSync("git", ["commit", "-q", "-m", "init"], { cwd: dir, env: gitEnv });

    // Rename export without changing module or edge count.
    writeFileSync(join(dir, "packages/a/src/index.ts"), "export const newName = 1;\n");
    const diffRes = await cruise({ cwd: dir, diff: "HEAD" });
    expect(diffRes.violations).toHaveLength(1);
    expect(diffRes.violations[0]!.message).toBe("new export");
    const headExports = diffRes.module("packages/a/src/index.ts")!.exports.map((e) => e.name);
    expect(headExports).toEqual(["newName"]);
  });

  test("--fix re-analyzes after MAX_FIX_PASSES so newly unlocked errors are reported", async () => {
    const dir = project({
      "package.json": '{ "name": "cascade", "main": "src/a.ts" }',
      "src/a.ts": "export const step0 = 1;\n",
      "cascade-plugin.mjs": `export default {
        meta: { name: "cascade" },
        needs: ["symbols"],
        rules: {
          step: {
            create(ctx) {
              return {
                module(m) {
                  for (const exp of m.exports) {
                    const match = /^step(\\d+)$/.exec(exp.name);
                    if (match && Number(match[1]) < 6) {
                      const next = Number(match[1]) + 1;
                      ctx.report({
                        export: exp,
                        message: \`still at \${exp.name}\`,
                        fix: {
                          file: m.path,
                          edits: [{ start: 13, end: 13 + exp.name.length, text: \`step\${next}\` }],
                        },
                      });
                    }
                  }
                },
              };
            },
          },
        },
      };`,
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./cascade-plugin.mjs"],
        rules: { "cascade/step": "error" },
      }),
    });

    const res = await runCli(dir, ["--fix", "-f", "json"]);
    expect(res.code).toBe(1);
    expect(res.stderr).toContain("run again");
    expect(readFileSync(join(dir, "src/a.ts"), "utf8")).toBe("export const step5 = 1;\n");
    const json = JSON.parse(res.stdout) as { violations: { message: string }[] };
    expect(json.violations).toHaveLength(1);
    expect(json.violations[0]!.message).toBe("still at step5");
  });

  test("plugin jsdocTags, meta.fixKind in --rules -f json, and fix validation", async () => {
    const dir = project({
      "package.json": '{ "name": "demo", "main": "src/a.ts" }',
      "src/a.ts": "/** @api-keep */\nexport const kept = 1;\n",
      "meta-plugin.mjs": `export default {
        meta: { name: "meta" },
        needs: ["symbols"],
        jsdocTags: ["@api-keep"],
        rules: {
          tags: {
            meta: { fixable: true, fixKind: "dangerous" },
            create(ctx) {
              return {
                export(exp) {
                  ctx.report({ export: exp, message: "tags=" + exp.tags.join(",") });
                },
              };
            },
          },
          badedit: {
            create(ctx) {
              return {
                module(m) {
                  ctx.report({
                    module: m,
                    message: "bad",
                    fix: { edits: [{ start: 10, end: 2, text: "" }] },
                  });
                },
              };
            },
          },
          baddel: {
            create(ctx) {
              return {
                module(m) {
                  ctx.report({
                    module: m,
                    message: "bad",
                    fix: { deleteFile: true, kind: "safe" },
                  });
                },
              };
            },
          },
        },
      };`,
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./meta-plugin.mjs"],
        rules: { "meta/tags": "error" },
      }),
    });

    // 1. Plugin `jsdocTags` populates `Export.tags` even when `unused-exports` is off.
    const tagRes = await runCli(dir, ["-f", "json"]);
    expect(tagRes.code).toBe(1);
    const tagJson = JSON.parse(tagRes.stdout) as { violations: { message: string }[] };
    expect(tagJson.violations[0]!.message).toBe("tags=api-keep");

    // 2. `--rules -c ... -f json` reports plugin `fixable` and `fixKind`.
    const rulesRes = await runCli(dir, ["--rules", "-c", ".oxcruiserc.json", "-f", "json"]);
    expect(rulesRes.code).toBe(0);
    const rulesList = JSON.parse(rulesRes.stdout) as {
      name: string;
      fixable: boolean;
      fixKind?: string;
    }[];
    const metaRule = rulesList.find((r) => r.name === "meta/tags");
    expect(metaRule).toMatchObject({ name: "meta/tags", fixable: true, fixKind: "dangerous" });

    // 3. Inverted edit range and `{ deleteFile: true, kind: "safe" }` both fail cleanly with exit 2.
    writeFileSync(
      join(dir, ".oxcruiserc.json"),
      JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./meta-plugin.mjs"],
        rules: { "meta/badedit": "error" },
      }),
    );
    const invRes = await runCli(dir, ["--fix-dry-run"]);
    expect(invRes.code).toBe(2);
    expect(invRes.stderr).toContain("start offset 10 greater than end offset 2");

    writeFileSync(
      join(dir, ".oxcruiserc.json"),
      JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./meta-plugin.mjs"],
        rules: { "meta/baddel": "error" },
      }),
    );
    const delRes = await runCli(dir, ["--fix-dry-run", "--fix-dangerously"]);
    expect(delRes.code).toBe(2);
    expect(delRes.stderr).toContain("deleteFile");

    // 4. Presets use `barrel-files` and `package-exports`.
    expect(deepModulesPreset().rules).toHaveProperty("barrel-files");
    expect(monorepoStrictPreset().rules).toHaveProperty("package-exports", "error");
  });
});
