import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { describe, expect, test } from "vitest";
import { cruise } from "../src-js/cruise.ts";
import { fixtures, initGitRepo, project, runCli } from "./helpers.ts";

const pluginProject = join(fixtures, "plugin-project");

describe("plugin rules through the CLI", () => {
  test("module, dependency and options-driven rules report with locations", async () => {
    const out = await runCli(pluginProject, []);
    expect(out.code).toBe(1);
    expect(out.stderr).toBe("");
    expect(out.stdout).toMatchSnapshot();
  });

  test("rule options come from the config; defaults from meta.schema fill the rest", async () => {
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

  test("the host never loads the plugin runtime for runs without plugins and keeps paths relative", async () => {
    const dir = project({
      "src/a.ts": "export {};\n",
      ".oxcruiserc.json": '{ "entries": ["src"] }',
    });
    expect((await runCli(dir, [])).code).toBe(0);

    const o = await runCli(pluginProject, ["-f", "text"]);
    expect(o.stdout).not.toContain(dirname(pluginProject));
  });
});

describe("plugin reporters and SARIF integration", () => {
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

  test("-f sarif omits helpUri for JS plugin rules", async () => {
    const o = await runCli(pluginProject, ["-f", "sarif"]);
    expect(o.code).toBe(1);
    const sarif = JSON.parse(o.stdout) as {
      runs: { tool: { driver: { rules: { id: string; helpUri?: string }[] } } }[];
    };
    const pluginRule = sarif.runs[0]!.tool.driver.rules.find((r) => r.id === "acme/no-direct-db");
    expect(pluginRule).toBeDefined();
    expect(pluginRule?.helpUri).toBeUndefined();
  });
});

describe("plugin entries, devEntries, baselines, jsdocTags, and fixes", () => {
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
    expect(o.stdout).toContain("unused export `extra`");
    expect(o.stdout).not.toContain("unused export `story`");

    const g = await cruise({ cwd: project(files), entries: ["src"] });
    expect(g.module("src/stories/a.stories.ts")!.exports.map((x) => x.used)).toEqual([true]);
    expect(
      g
        .module("src/shared.ts")!
        .unusedExports()
        .map((x) => x.name),
    ).toEqual(["extra"]);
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

    const raw = await cruise({ cwd: dir });
    expect(raw.violations).toHaveLength(3);
    expect(raw.summary.error).toBe(3);

    const filtered = await cruise({ cwd: dir, baseline: "oxcruise-baseline.json" });
    expect(filtered.violations).toEqual([]);
    expect(filtered.summary.error).toBe(0);
    expect(filtered.summary.baselined).toBe(3);
    expect(filtered.staleBaseline).toEqual([]);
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

    writeFileSync(
      join(dir, ".oxcruiserc.json"),
      JSON.stringify({
        entries: ["packages"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./sym-diff-plugin.mjs"],
        rules: { "symdiff/check": "error" },
      }),
    );
    initGitRepo(dir);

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

    const tagRes = await runCli(dir, ["-f", "json"]);
    expect(tagRes.code).toBe(1);
    const tagJson = JSON.parse(tagRes.stdout) as { violations: { message: string }[] };
    expect(tagJson.violations[0]!.message).toBe("tags=api-keep");

    const rulesRes = await runCli(dir, ["--rules", "-c", ".oxcruiserc.json", "-f", "json"]);
    expect(rulesRes.code).toBe(0);
    const rulesList = JSON.parse(rulesRes.stdout) as {
      name: string;
      fixable: boolean;
      fixKind?: string;
    }[];
    const metaRule = rulesList.find((r) => r.name === "meta/tags");
    expect(metaRule).toMatchObject({ name: "meta/tags", fixable: true, fixKind: "dangerous" });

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
  });

  test("custom plugin reporter receives the head graph (not base) under --diff", async () => {
    const dir = project({
      "plugin.mjs": `export default {
        meta: { name: "diffrep" },
        rules: {
          flag: {
            create(ctx) {
              return {
                module(m) {
                  if (m.path === "src/new.ts") {
                    ctx.report({ module: m, message: "flagged new" });
                  }
                },
              };
            },
          },
        },
        reporters: {
          dump(result, ctx) {
            return JSON.stringify({
              reportModules: result.modules.map((m) => m.path).sort(),
              graphModules: ctx?.graph?.modules.map((m) => m.path).sort() ?? null,
            });
          },
        },
      };\n`,
      ".oxcruiserc.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
        jsPlugins: ["./plugin.mjs"],
        rules: { "diffrep/flag": "error" },
      }),
      "src/base.ts": "export const base = 1;\n",
    });
    initGitRepo(dir);
    writeFileSync(join(dir, "src/new.ts"), 'import "./base";\nexport const added = 2;\n');

    const out = await runCli(dir, ["--diff=HEAD", "-f", "diffrep/dump"]);
    expect(out.code).toBe(1);
    const parsed = JSON.parse(out.stdout) as {
      reportModules: string[];
      graphModules: string[] | null;
    };
    expect(parsed.reportModules).toContain("src/new.ts");
    expect(parsed.graphModules).toEqual(parsed.reportModules);
  });

  test("settings.devEntries sets isDevEntry in JS plugins and --rules table shows plugin docs", async () => {
    const dir = project({
      "plugin.mjs": `export default {
        meta: { name: "devcheck" },
        rules: {
          "report-dev": {
            meta: { docs: "Flags dev entry modules for testing." },
            create(ctx) {
              return {
                module(m) {
                  if (m.isDevEntry) {
                    ctx.report({ module: m, message: "seen dev entry" });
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
        settings: { devEntries: ["src/dev-script.ts"] },
        jsPlugins: ["./plugin.mjs"],
        rules: {
          "unused-modules": "warn",
          "devcheck/report-dev": "error",
        },
      }),
      "src/dev-script.ts": "export const run = () => {};\n",
      "src/leaf.ts": "export const leaf = 1;\n",
    });

    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const parsed = JSON.parse(out.stdout) as { violations: { rule: string; from: string }[] };
    expect(parsed.violations.filter((v) => v.rule === "devcheck/report-dev")).toEqual([
      expect.objectContaining({ from: "src/dev-script.ts" }),
    ]);

    const rulesOut = await runCli(dir, ["--rules", "-c", ".oxcruiserc.json"]);
    expect(rulesOut.code).toBe(0);
    expect(rulesOut.stdout).toContain("Flags dev entry modules for testing.");
  });

  test("--fix stops before subsequent passes if a plugin fix introduces a parse error", async () => {
    const dir = project({
      "package.json": '{ "name": "parse-abort", "main": "src/index.ts" }',
      "src/index.ts": "import { used } from './lib';\nconsole.log(used);\n",
      "src/lib.ts": "export const used = 1;\n",
      "corrupt-plugin.mjs": `export default {
        meta: { name: "corrupt" },
        rules: {
          "break-syntax": {
            create(ctx) {
              return {
                module(m) {
                  if (m.path === "src/index.ts") {
                    ctx.report({
                      module: m,
                      message: "corrupt entry",
                      fix: {
                        file: m.path,
                        edits: [{ start: 0, end: 49, text: "export const broken = (;\\n" }],
                      },
                    });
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
        jsPlugins: ["./corrupt-plugin.mjs"],
        rules: {
          "unused-exports": "error",
          "corrupt/break-syntax": "error",
        },
      }),
    });

    const res = await runCli(dir, ["--fix", "-f", "json"]);
    expect(res.stderr).toContain("stopping --fix because 1 file(s) failed to parse");
    expect(res.stderr).toContain("fixed 1 violation(s); run again");
    expect(readFileSync(join(dir, "src/lib.ts"), "utf8")).toBe("export const used = 1;\n");
  });
});
