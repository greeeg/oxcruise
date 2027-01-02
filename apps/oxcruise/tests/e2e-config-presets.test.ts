import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { flattenConfigExtends } from "../src-js/config.ts";
import { defineConfig } from "../src-js/package/define.ts";
import { project, root, runCli } from "./helpers.ts";

const defineUrl = join(root, "src-js/package/define.ts");
const presetsUrl = join(root, "src-js/presets.ts");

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

  test("as const configs accept readonly arrays", () => {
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

  test("a dependency-cruiser config is ignored by discovery and rejected by -c", async () => {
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
  });
});

describe("presets and flattenConfigExtends E2E", () => {
  test("layeredPreset enforces layers, default strict, ignore, and mixed extends flattening", async () => {
    const dir = project({
      "base.json": JSON.stringify({
        entries: ["src"],
        categories: { correctness: "off", suspicious: "off" },
      }),
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        import { layeredPreset } from ${JSON.stringify(presetsUrl)};
        export default defineConfig({
          extends: [
            "./base.json",
            layeredPreset({
              layers: { ui: "src/ui/**", core: "src/core/**" },
              allow: { ui: ["core"], core: [] },
              default: "strict",
              ignore: ["src/boot.ts"],
            }),
          ],
          rules: { "circular-dependencies": "off" },
        });
      `,
      "src/boot.ts": 'import "./ui/page";\n',
      "src/ui/page.ts": 'import "../core/calc";\n',
      "src/core/calc.ts": 'import "../ui/page";\n',
      "src/unlayered.ts": "export const u = 1;\n",
    });
    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const violations = JSON.parse(out.stdout).violations as {
      rule: string;
      from: string;
      to?: string;
    }[];
    // core -> ui violates layers; unlayered.ts violates default: "strict"; boot.ts is ignored.
    expect(
      violations.some(
        (v) => v.rule === "layers" && v.from === "src/core/calc.ts" && v.to === "src/ui/page.ts",
      ),
    ).toBe(true);
    expect(violations.some((v) => v.rule === "layers" && v.from === "src/unlayered.ts")).toBe(true);
    expect(violations.some((v) => v.from === "src/boot.ts")).toBe(false);
  });

  test("featureSlicedPreset enforces layer hierarchy and cross-slice isolation", async () => {
    const dir = project({
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        import { featureSlicedPreset } from ${JSON.stringify(presetsUrl)};
        export default defineConfig({
          entries: ["src"],
          categories: { correctness: "off", suspicious: "off" },
          extends: [featureSlicedPreset()],
        });
      `,
      "src/features/auth/index.ts": 'import "../cart/index";\nimport "../../shared/util";\n',
      "src/features/cart/index.ts": "export const cart = 1;\n",
      "src/entities/user/index.ts": 'import "../order/index";\n',
      "src/entities/order/index.ts": "export const order = 1;\n",
      "src/shared/util.ts": 'import "../features/cart/index";\n',
    });
    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const rules = (JSON.parse(out.stdout).violations as { rule: string }[]).map((v) => v.rule);
    expect(rules).toContain("layers");
    expect(rules).toContain("fsd-isolate-features");
    expect(rules).toContain("fsd-isolate-entities");
  });

  test("hexagonalPreset prevents domain from importing adapters", async () => {
    const dir = project({
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        import { hexagonalPreset } from ${JSON.stringify(presetsUrl)};
        export default defineConfig({
          entries: ["src"],
          categories: { correctness: "off", suspicious: "off" },
          extends: [hexagonalPreset()],
        });
      `,
      "src/adapters/http.ts": 'import "../application/usecase";\n',
      "src/application/usecase.ts": 'import "../domain/model";\n',
      "src/domain/model.ts": 'import "../adapters/http";\n',
    });
    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const violations = JSON.parse(out.stdout).violations as {
      rule: string;
      from: string;
      to?: string;
    }[];
    expect(violations).toHaveLength(1);
    expect(violations[0]).toMatchObject({
      rule: "layers",
      from: "src/domain/model.ts",
      to: "src/adapters/http.ts",
    });
  });

  test("monorepoStrictPreset enforces package-exports and circular-dependencies", async () => {
    const dir = project({
      "package.json": '{ "name": "root", "private": true, "workspaces": ["packages/*"] }',
      "tsconfig.json": JSON.stringify({
        compilerOptions: {
          baseUrl: ".",
          paths: { "@m/lib/*": ["./packages/lib/src/*"] },
        },
      }),
      "packages/lib/package.json": '{ "name": "@m/lib", "main": "src/index.ts" }',
      "packages/lib/src/index.ts": "export const pub = 1;\n",
      "packages/lib/src/secret.ts": "export const secret = 2;\n",
      "packages/app/package.json": '{ "name": "@m/app", "main": "src/index.ts" }',
      "packages/app/src/index.ts": 'import "@m/lib/secret";\nimport "./a";\n',
      "packages/app/src/a.ts": 'import "./b";\n',
      "packages/app/src/b.ts": 'import "./a";\n',
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        import { monorepoStrictPreset } from ${JSON.stringify(presetsUrl)};
        export default defineConfig({
          entries: ["packages"],
          extends: [monorepoStrictPreset()],
        });
      `,
    });
    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const rules = (JSON.parse(out.stdout).violations as { rule: string }[]).map((v) => v.rule);
    expect(rules).toContain("package-exports");
    expect(rules).toContain("circular-dependencies");
  });

  test("bulletproofPreset isolates features and prevents shared from importing features", async () => {
    const dir = project({
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        import { bulletproofPreset } from ${JSON.stringify(presetsUrl)};
        export default defineConfig({
          entries: ["src"],
          categories: { correctness: "off", suspicious: "off" },
          extends: [bulletproofPreset()],
        });
      `,
      "src/app/main.ts": 'import "../features/a/view";\nimport "../utils/fmt";\n',
      "src/features/a/view.ts": 'import "../b/view";\n',
      "src/features/b/view.ts": "export const b = 1;\n",
      "src/utils/fmt.ts": 'import "../features/b/view";\n',
    });
    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const violations = JSON.parse(out.stdout).violations as { from: string; to?: string }[];
    expect(
      violations.some(
        (v) => v.from === "src/features/a/view.ts" && v.to === "src/features/b/view.ts",
      ),
    ).toBe(true);
    expect(
      violations.some((v) => v.from === "src/utils/fmt.ts" && v.to === "src/features/b/view.ts"),
    ).toBe(true);
  });

  test("deepModulesPreset flags barrel files and high fan-out hubs", async () => {
    const dir = project({
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        import { deepModulesPreset } from ${JSON.stringify(presetsUrl)};
        export default defineConfig({
          entries: ["src"],
          categories: { correctness: "off", suspicious: "off" },
          extends: [deepModulesPreset({ level: "error", maxFanOut: 2 })],
        });
      `,
      "src/a.ts": "export const a = 1;\n",
      "src/b.ts": "export const b = 2;\n",
      "src/c.ts": "export const c = 3;\n",
      "src/barrel.ts": 'export { a } from "./a";\nexport { b } from "./b";\n',
      "src/hub.ts": 'import "./a";\nimport "./b";\nimport "./c";\n',
    });
    const out = await runCli(dir, ["-f", "json"]);
    expect(out.code).toBe(1);
    const rules = (JSON.parse(out.stdout).violations as { rule: string }[]).map((v) => v.rule);
    expect(rules).toContain("barrel-files");
    expect(rules).toContain("coupling");
  });

  test("nested monorepo TS configs rebase relative jsPlugins and honor --disable-nested-config", async () => {
    const dir = project({
      "package.json": '{ "name": "root", "private": true, "workspaces": ["packages/*"] }',
      "oxcruise.config.ts": `
        import { defineConfig } from ${JSON.stringify(defineUrl)};
        export default defineConfig({
          entries: ["packages"],
          categories: { correctness: "off", suspicious: "off" },
        });
      `,
      "packages/pkg-a/package.json": '{ "name": "@m/a", "main": "src/index.ts" }',
      "packages/pkg-a/local-plugin.mjs": `export default {
        meta: { name: "locala" },
        rules: {
          flag: {
            create(ctx) {
              return {
                module(m) {
                  if (m.path.endsWith("src/index.ts")) {
                    ctx.report({ module: m, message: "from nested plugin" });
                  }
                },
              };
            },
          },
        },
      };\n`,
      "packages/pkg-a/oxcruise.config.ts": `
        export default {
          jsPlugins: ["./local-plugin.mjs"],
          rules: { "locala/flag": "error" },
        };
      `,
      "packages/pkg-a/src/index.ts": "export const a = 1;\n",
      "packages/pkg-b/package.json": '{ "name": "@m/b", "main": "src/index.ts" }',
      "packages/pkg-b/src/index.ts": "export const b = 1;\n",
    });

    const nested = await runCli(dir, ["-f", "json"]);
    expect(nested.code).toBe(1);
    const viols = JSON.parse(nested.stdout).violations as { rule: string; from: string }[];
    expect(viols).toEqual([
      expect.objectContaining({ rule: "locala/flag", from: "packages/pkg-a/src/index.ts" }),
    ]);

    const disabled = await runCli(dir, ["--disable-nested-config", "-f", "json"]);
    expect(disabled.code).toBe(0);
    expect(JSON.parse(disabled.stdout).violations).toEqual([]);
  });

  test("flattenConfigExtends preserves __proto__ keys in resolve.alias", () => {
    const flattened = flattenConfigExtends({
      extends: [{}],
      resolve: { alias: { ["__proto__"]: ["./proto.ts"] } },
    }) as { resolve?: { alias?: Record<string, string[]> } };
    expect(Object.hasOwn(flattened.resolve?.alias ?? {}, "__proto__")).toBe(true);
    expect(flattened.resolve?.alias?.["__proto__"]).toEqual(["./proto.ts"]);
  });

  test("defineConfig accepts readonly depKinds array literals", () => {
    const cfg = defineConfig({
      forbid: [{ name: "no-req", to: { depKinds: ["require", "call"] } }],
    });
    expect(cfg.forbid[0].name).toBe("no-req");
  });
});
